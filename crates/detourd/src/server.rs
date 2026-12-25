//! Unix-socket server: newline-delimited JSON requests and responses.
//!
//! The socket is world-connectable so the menu bar app can read the status,
//! but switching the detour on or off is limited to root and `allowed_uids`.

use crate::engine::Handle;
use detour_core::protocol::{Request, Response, PROTOCOL_VERSION};
use std::ffi::CString;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Semaphore;

const MAX_LINE: u64 = 64 * 1024;
const MAX_CONNECTIONS: usize = 32;
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// Resource limits for the control socket server.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_connections: usize,
    pub read_timeout: Duration,
    pub write_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { max_connections: MAX_CONNECTIONS, read_timeout: READ_TIMEOUT, write_timeout: WRITE_TIMEOUT }
    }
}

pub async fn handle(handle: &Handle, req: Request, peer_uid: u32, allowed_uids: &[u32]) -> Response {
    if req.is_mutation() && peer_uid != 0 && !allowed_uids.contains(&peer_uid) {
        return Response::Error { message: format!("permission denied for uid {peer_uid}") };
    }
    let result = match req {
        Request::Ping => {
            return Response::Pong { version: env!("CARGO_PKG_VERSION").into(), protocol: PROTOCOL_VERSION }
        }
        Request::Status => Ok(handle.status()),
        Request::SetEnabled { enabled } => handle.set_enabled(enabled).await,
        Request::Refresh => handle.refresh().await,
    };
    match result {
        Ok(status) => Response::Status { status },
        Err(message) => Response::Error { message },
    }
}

async fn write_response(write: &mut OwnedWriteHalf, resp: &Response, timeout: Duration) -> bool {
    let encoded = encode(resp);
    matches!(tokio::time::timeout(timeout, write.write_all(encoded.as_bytes())).await, Ok(Ok(())))
}

async fn serve_connection(handle: Handle, stream: UnixStream, allowed_uids: Arc<[u32]>, limits: Limits) {
    let Ok(cred) = stream.peer_cred() else { return };
    let uid = cred.uid();
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    let mut line = String::new();
    loop {
        line.clear();
        let mut limited = (&mut reader).take(MAX_LINE);
        match tokio::time::timeout(limits.read_timeout, limited.read_line(&mut line)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return,
            Ok(Ok(_)) => {}
        }
        if !line.ends_with('\n') && line.len() as u64 >= MAX_LINE {
            let _ = write_response(
                &mut write,
                &Response::Error { message: "request too large".into() },
                limits.write_timeout,
            )
            .await;
            return;
        }
        let resp = match serde_json::from_str::<Request>(line.trim()) {
            Ok(req) => self::handle(&handle, req, uid, &allowed_uids).await,
            Err(e) => Response::Error { message: format!("bad request: {e}") },
        };
        if !write_response(&mut write, &resp, limits.write_timeout).await {
            return;
        }
    }
}

fn encode(r: &Response) -> String {
    let mut s = serde_json::to_string(r).unwrap_or_else(|e| format!(r#"{{"type":"error","message":"{e}"}}"#));
    s.push('\n');
    s
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AcceptAction {
    Retry,
    Backoff,
    Stop,
}

fn classify_accept_error(err: &std::io::Error) -> AcceptAction {
    match err.kind() {
        ErrorKind::Interrupted | ErrorKind::ConnectionAborted | ErrorKind::WouldBlock => AcceptAction::Retry,
        _ => match err.raw_os_error() {
            Some(libc::EBADF | libc::EINVAL) => AcceptAction::Stop,
            _ => AcceptAction::Backoff,
        },
    }
}

/// Remove any pre-existing file or symlink (including a dangling symlink, which
/// `Path::exists()` misses) so `UnixListener::bind` never follows a symlink.
fn remove_existing_entry(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Set permissions on the newly bound Unix socket without ever following symlinks.
fn set_socket_permissions(path: &Path, mode: libc::mode_t) -> std::io::Result<()> {
    if !std::fs::symlink_metadata(path)?.file_type().is_socket() {
        return Err(std::io::Error::new(ErrorKind::InvalidInput, "socket path is not a Unix domain socket"));
    }
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(ErrorKind::InvalidInput, "socket path contains NUL byte"))?;
    // SAFETY: `c_path` is a valid NUL-terminated path; `AT_SYMLINK_NOFOLLOW`
    // prevents the kernel from following a symlink to chmod another file.
    let rc = unsafe { libc::fchmodat(libc::AT_FDCWD, c_path.as_ptr(), mode, libc::AT_SYMLINK_NOFOLLOW) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if !std::fs::symlink_metadata(path)?.file_type().is_socket() {
        return Err(std::io::Error::new(ErrorKind::InvalidInput, "socket path was replaced while setting permissions"));
    }
    Ok(())
}

/// Bind the socket (replacing a stale one) and serve until the runtime stops.
pub fn spawn(handle: Handle, path: &Path, allowed_uids: Vec<u32>) -> std::io::Result<()> {
    spawn_with_limits(handle, path, allowed_uids, Limits::default())
}

/// Bind the socket with explicit connection and I/O limits.
pub fn spawn_with_limits(handle: Handle, path: &Path, allowed_uids: Vec<u32>, limits: Limits) -> std::io::Result<()> {
    remove_existing_entry(path)?;
    let listener = UnixListener::bind(path)?;
    set_socket_permissions(path, 0o666)?;
    let allowed: Arc<[u32]> = allowed_uids.into();
    let permits = Arc::new(Semaphore::new(limits.max_connections.max(1)));
    tokio::spawn(async move {
        loop {
            let Ok(permit) = Arc::clone(&permits).acquire_owned().await else { return };
            match listener.accept().await {
                Ok((stream, _)) => {
                    let handle = handle.clone();
                    let allowed = Arc::clone(&allowed);
                    tokio::spawn(async move {
                        let _permit = permit;
                        serve_connection(handle, stream, allowed, limits).await;
                    });
                }
                Err(e) => {
                    drop(permit);
                    match classify_accept_error(&e) {
                        AcceptAction::Retry => continue,
                        AcceptAction::Backoff => {
                            log::warn!("control socket accept failed: {e}");
                            tokio::time::sleep(ACCEPT_BACKOFF).await;
                        }
                        AcceptAction::Stop => {
                            log::error!("control socket listener failed permanently: {e}");
                            return;
                        }
                    }
                }
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn accept_errors_back_off_on_fd_exhaustion_and_stop_on_bad_listener() {
        assert_eq!(classify_accept_error(&std::io::Error::from_raw_os_error(libc::EMFILE)), AcceptAction::Backoff);
        assert_eq!(classify_accept_error(&std::io::Error::from_raw_os_error(libc::ENFILE)), AcceptAction::Backoff);
        assert_eq!(classify_accept_error(&std::io::Error::from_raw_os_error(libc::ENOMEM)), AcceptAction::Backoff);
        assert_eq!(classify_accept_error(&std::io::Error::from_raw_os_error(libc::ENOBUFS)), AcceptAction::Backoff);
        assert_eq!(classify_accept_error(&std::io::Error::from_raw_os_error(libc::EINTR)), AcceptAction::Retry);
        assert_eq!(classify_accept_error(&std::io::Error::from_raw_os_error(libc::ECONNABORTED)), AcceptAction::Retry);
        assert_eq!(classify_accept_error(&std::io::Error::from_raw_os_error(libc::EBADF)), AcceptAction::Stop);
        assert_eq!(classify_accept_error(&std::io::Error::from_raw_os_error(libc::EINVAL)), AcceptAction::Stop);
    }

    #[test]
    fn set_socket_permissions_refuses_symlinks_without_touching_target() {
        let dir = std::env::temp_dir().join(format!("macdetour-chmod-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("secret");
        let link = dir.join("sock");
        std::fs::write(&target, b"secret").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(set_socket_permissions(&link, 0o666).is_err());
        let target_mode = std::fs::symlink_metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(target_mode, 0o600, "target permissions must never be widened through a symlink");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
