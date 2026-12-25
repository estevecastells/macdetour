//! The control socket: permissions, requests and malformed input.

use detour_core::protocol::{Request, Response, Status};
use detourd::engine::{Command, Handle};
use detourd::server::Limits;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

fn socket_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("macdetour-{name}-{}.sock", std::process::id()))
}

/// A fake engine that flips `enabled` and answers with the status.
fn fake_engine() -> Handle {
    let status = Arc::new(Mutex::new(Status::off("tunnel@example")));
    let (tx, mut rx) = mpsc::channel::<Command>(4);
    let cell = status.clone();
    tokio::spawn(async move {
        while let Some(cmd) = rx.recv().await {
            match cmd {
                Command::SetEnabled { enabled, reply } => {
                    cell.lock().unwrap().enabled = enabled;
                    let _ = reply.send(Ok(cell.lock().unwrap().clone()));
                }
                Command::Refresh { reply } => {
                    let _ = reply.send(Err("the detour is off".into()));
                }
            }
        }
    });
    Handle::from_parts(tx, status)
}

fn ask(path: &PathBuf, line: &str) -> Response {
    let mut stream = UnixStream::connect(path).unwrap();
    // The server may answer and hang up before an oversized request is fully
    // written, so a failed write is fine as long as the reply arrives.
    let _ = stream.write_all(line.as_bytes()).and_then(|_| stream.write_all(b"\n"));
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).unwrap();
    serde_json::from_str(&reply).unwrap()
}

fn req(r: &Request) -> String {
    serde_json::to_string(r).unwrap()
}

fn my_uid() -> u32 {
    unsafe { libc::getuid() }
}

#[tokio::test(flavor = "multi_thread")]
async fn anyone_can_read_status_but_only_allowed_users_switch() {
    let path = socket_path("perm");
    detourd::server::spawn(fake_engine(), &path, vec![]).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o666);

    let p = path.clone();
    let (pong, status, denied) = tokio::task::spawn_blocking(move || {
        (
            ask(&p, &req(&Request::Ping)),
            ask(&p, &req(&Request::Status)),
            ask(&p, &req(&Request::SetEnabled { enabled: true })),
        )
    })
    .await
    .unwrap();
    assert!(matches!(pong, Response::Pong { protocol: 1, .. }));
    assert!(matches!(status, Response::Status { status } if !status.enabled));
    if my_uid() != 0 {
        assert!(matches!(denied, Response::Error { message } if message.contains("permission denied")));
    }
    let _ = std::fs::remove_file(path);
}

#[tokio::test(flavor = "multi_thread")]
async fn allowed_users_switch_and_see_engine_errors() {
    let path = socket_path("allowed");
    detourd::server::spawn(fake_engine(), &path, vec![my_uid()]).unwrap();
    let p = path.clone();
    let (on, refresh) = tokio::task::spawn_blocking(move || {
        (ask(&p, &req(&Request::SetEnabled { enabled: true })), ask(&p, &req(&Request::Refresh)))
    })
    .await
    .unwrap();
    assert!(matches!(on, Response::Status { status } if status.enabled));
    assert!(matches!(refresh, Response::Error { message } if message.contains("off")));
    let _ = std::fs::remove_file(path);
}

#[tokio::test(flavor = "multi_thread")]
async fn malformed_and_oversized_requests_are_rejected() {
    let path = socket_path("bad");
    detourd::server::spawn(fake_engine(), &path, vec![]).unwrap();
    let p = path.clone();
    let (garbage, unknown, huge) = tokio::task::spawn_blocking(move || {
        (ask(&p, "not json"), ask(&p, r#"{"type":"self_destruct"}"#), ask(&p, &"x".repeat(70 * 1024)))
    })
    .await
    .unwrap();
    assert!(matches!(garbage, Response::Error { message } if message.starts_with("bad request")));
    assert!(matches!(unknown, Response::Error { .. }));
    assert!(matches!(huge, Response::Error { message } if message.contains("too large")));
    let _ = std::fs::remove_file(path);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_socket_file_is_replaced() {
    let path = socket_path("stale");
    std::fs::write(&path, b"stale").unwrap();
    detourd::server::spawn(fake_engine(), &path, vec![]).unwrap();
    let p = path.clone();
    let pong = tokio::task::spawn_blocking(move || ask(&p, &req(&Request::Ping))).await.unwrap();
    assert!(matches!(pong, Response::Pong { .. }));
    let _ = std::fs::remove_file(path);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dangling_symlink_at_socket_path_is_replaced() {
    let target = socket_path("dangling-target");
    let path = socket_path("dangling");
    let _ = std::fs::remove_file(&target);
    let _ = std::fs::remove_file(&path);
    std::os::unix::fs::symlink(&target, &path).unwrap();
    let res = detourd::server::spawn(fake_engine(), &path, vec![]);
    let target_exists = target.exists();
    let is_socket = std::fs::symlink_metadata(&path).map(|m| m.file_type().is_socket()).unwrap_or(false);
    let pong = if res.is_ok() {
        let p = path.clone();
        Some(tokio::task::spawn_blocking(move || ask(&p, &req(&Request::Ping))).await.unwrap())
    } else {
        None
    };
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&target);
    res.unwrap();
    assert!(!target_exists, "spawn followed dangling symlink and created target");
    assert!(is_socket, "path must be a real socket, not a symlink");
    assert!(matches!(pong, Some(Response::Pong { .. })));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_live_symlink_at_socket_path_is_replaced_without_chmodding_target() {
    let target = socket_path("live-target");
    let path = socket_path("live-link");
    let _ = std::fs::remove_file(&target);
    let _ = std::fs::remove_file(&path);
    std::fs::write(&target, b"keep-private").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();

    detourd::server::spawn(fake_engine(), &path, vec![]).unwrap();
    let target_mode = std::fs::symlink_metadata(&target).unwrap().permissions().mode() & 0o777;
    let is_socket = std::fs::symlink_metadata(&path).unwrap().file_type().is_socket();
    let p = path.clone();
    let pong = tokio::task::spawn_blocking(move || ask(&p, &req(&Request::Ping))).await.unwrap();
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&target);

    assert_eq!(target_mode, 0o600, "symlink target permissions must not be changed");
    assert!(is_socket, "path must be replaced with a real socket");
    assert!(matches!(pong, Response::Pong { .. }));
}

#[tokio::test(flavor = "multi_thread")]
async fn connection_limit_bounds_concurrent_clients_and_releases_slots() {
    let path = socket_path("limit");
    let limits =
        Limits { max_connections: 2, read_timeout: Duration::from_secs(10), write_timeout: Duration::from_secs(5) };
    detourd::server::spawn_with_limits(fake_engine(), &path, vec![], limits).unwrap();
    let p = path.clone();
    tokio::task::spawn_blocking(move || {
        let ping = format!("{}\n", req(&Request::Ping));
        // Establish 2 live connections and confirm both have been accepted by
        // exchanging a Ping/Pong on each while keeping them open.
        let open_and_ping = || {
            let mut s = UnixStream::connect(&p).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            s.write_all(ping.as_bytes()).unwrap();
            let mut reader = BufReader::new(s.try_clone().unwrap());
            let mut reply = String::new();
            reader.read_line(&mut reply).unwrap();
            assert!(matches!(serde_json::from_str::<Response>(&reply).unwrap(), Response::Pong { .. }));
            s
        };
        let c1 = open_and_ping();
        let _c2 = open_and_ping();

        // A third client must not be served while both slots are occupied.
        let mut c3 = UnixStream::connect(&p).unwrap();
        c3.set_read_timeout(Some(Duration::from_millis(150))).unwrap();
        c3.write_all(ping.as_bytes()).unwrap();
        let mut reader3 = BufReader::new(c3.try_clone().unwrap());
        let mut reply3 = String::new();
        let err = reader3.read_line(&mut reply3).unwrap_err();
        assert!(
            matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
            "expected third client to wait while at connection cap, got {err}"
        );

        // Dropping one held connection frees a slot and unblocks c3.
        drop(c1);
        c3.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        reply3.clear();
        reader3.read_line(&mut reply3).unwrap();
        assert!(matches!(serde_json::from_str::<Response>(&reply3).unwrap(), Response::Pong { .. }));
    })
    .await
    .unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test(flavor = "multi_thread")]
async fn stalled_writer_times_out_and_releases_connection_slot() {
    let path = socket_path("write-timeout");
    let limits =
        Limits { max_connections: 1, read_timeout: Duration::from_secs(60), write_timeout: Duration::from_millis(150) };
    detourd::server::spawn_with_limits(fake_engine(), &path, vec![], limits).unwrap();
    let p = path.clone();
    tokio::task::spawn_blocking(move || {
        // Pipeline enough Status requests without reading any responses so the
        // server fills the Unix socket buffer (~8 KiB on macOS) and blocks in
        // write_all. Because read_timeout is 60s, only write_timeout can close
        // this stalled client and free the single connection slot.
        let mut stalled = UnixStream::connect(&p).unwrap();
        stalled.set_write_timeout(Some(Duration::from_secs(1))).unwrap();
        let burst = format!("{}\n", req(&Request::Status)).repeat(200);
        stalled.write_all(burst.as_bytes()).unwrap();

        let mut next = UnixStream::connect(&p).unwrap();
        next.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        next.write_all(format!("{}\n", req(&Request::Ping)).as_bytes()).unwrap();
        let mut reply = String::new();
        BufReader::new(next).read_line(&mut reply).unwrap();
        assert!(matches!(serde_json::from_str::<Response>(&reply).unwrap(), Response::Pong { .. }));
        drop(stalled);
    })
    .await
    .unwrap();
    let _ = std::fs::remove_file(path);
}
