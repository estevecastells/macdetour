//! Network change notifications from the kernel routing socket (`PF_ROUTE`).
//!
//! Instead of asking `route` for the default route every few seconds, the
//! daemon sleeps until the kernel reports a route, address or interface
//! change. Each event carries the interface index it concerns, so the engine
//! can ignore the flood of events caused by its own detour routes.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc;

/// Interface index a routing message refers to, if it is a kind of change
/// that can move the default route: routes added, deleted or changed,
/// addresses added or removed, and interfaces going up or down.
pub fn relevant_index(msg: &[u8]) -> Option<u16> {
    if msg.len() < 4 || msg[2] != libc::RTM_VERSION as u8 {
        return None;
    }
    let kind = i32::from(msg[3]);
    match kind {
        libc::RTM_ADD | libc::RTM_DELETE | libc::RTM_CHANGE => {
            if msg.len() < std::mem::size_of::<libc::rt_msghdr>() {
                return None;
            }
            // SAFETY: length checked above; read_unaligned copes with any alignment.
            let hdr = unsafe { std::ptr::read_unaligned(msg.as_ptr().cast::<libc::rt_msghdr>()) };
            Some(hdr.rtm_index)
        }
        libc::RTM_NEWADDR | libc::RTM_DELADDR | libc::RTM_IFINFO => {
            if msg.len() < std::mem::size_of::<libc::ifa_msghdr>() {
                return None;
            }
            // SAFETY: as above. if_msghdr and ifa_msghdr share this prefix layout.
            let hdr = unsafe { std::ptr::read_unaligned(msg.as_ptr().cast::<libc::ifa_msghdr>()) };
            Some(hdr.ifam_index)
        }
        _ => None,
    }
}

fn open_route_socket() -> std::io::Result<OwnedFd> {
    let fd = unsafe { libc::socket(libc::PF_ROUTE, libc::SOCK_RAW, libc::AF_UNSPEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fd is a freshly created socket we own.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    // Never leak the root-owned PF_ROUTE raw socket across exec into children
    // (ssh, curl, route, ifconfig).
    let fd_flags = unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_GETFD) };
    if fd_flags < 0 || unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let fl_flags = unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_GETFL) };
    if fl_flags < 0 || unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_SETFL, fl_flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(owned)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrainStatus {
    /// Drained until `WouldBlock`; clear readiness and wait for the next event.
    WouldBlock,
    /// Socket hit EOF, fatal error, or receiver closed; exit the watcher task.
    Stop,
}

fn drain_readable<F>(mut read_once: F, buf: &mut [u8], tx: &mpsc::Sender<u16>) -> DrainStatus
where
    F: FnMut(&mut [u8]) -> std::io::Result<usize>,
{
    loop {
        match read_once(buf) {
            Ok(0) => return DrainStatus::Stop,
            Ok(n) => {
                if let Some(index) = relevant_index(&buf[..n]) {
                    // A full queue already guarantees a pending check: drop extras.
                    if tx.try_send(index).is_err() && tx.is_closed() {
                        return DrainStatus::Stop;
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return DrainStatus::WouldBlock,
            Err(e) => {
                log::warn!("routing socket read failed: {e}");
                return DrainStatus::Stop;
            }
        }
    }
}

fn read_fd(fd: RawFd, buf: &mut [u8]) -> std::io::Result<usize> {
    // SAFETY: `buf` is valid for `buf.len()` writable bytes.
    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

fn spawn_fd(owned: OwnedFd) -> Option<mpsc::Receiver<u16>> {
    // SAFETY: OwnedFd keeps the same descriptor open until AsyncFd drops it;
    // we never replace or close the descriptor while it is registered.
    let async_fd = unsafe { AsyncFd::register(owned) }.ok()?;
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        loop {
            let mut guard = tokio::select! {
                _ = tx.closed() => return,
                res = async_fd.readable() => match res {
                    Ok(guard) => guard,
                    Err(_) => return,
                }
            };
            match drain_readable(|b| read_fd(async_fd.as_raw_fd(), b), &mut buf, &tx) {
                DrainStatus::WouldBlock => guard.clear_ready(),
                DrainStatus::Stop => return,
            }
        }
    });
    Some(rx)
}

/// Open the routing socket and forward the interface index of every relevant
/// message. Returns `None` when the socket cannot be opened (the engine then
/// falls back to polling).
pub fn spawn() -> Option<mpsc::Receiver<u16>> {
    let owned = match open_route_socket() {
        Ok(fd) => fd,
        Err(e) => {
            log::warn!("routing socket unavailable ({e}); polling for network changes");
            return None;
        }
    };
    spawn_fd(owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    fn rt_message(kind: i32, index: u16) -> Vec<u8> {
        let mut hdr: libc::rt_msghdr = unsafe { std::mem::zeroed() };
        hdr.rtm_msglen = std::mem::size_of::<libc::rt_msghdr>() as u16;
        hdr.rtm_version = libc::RTM_VERSION as u8;
        hdr.rtm_type = kind as u8;
        hdr.rtm_index = index;
        let bytes = unsafe {
            std::slice::from_raw_parts((&hdr as *const libc::rt_msghdr).cast::<u8>(), std::mem::size_of_val(&hdr))
        };
        bytes.to_vec()
    }

    fn ifa_message(kind: i32, index: u16) -> Vec<u8> {
        let mut hdr: libc::ifa_msghdr = unsafe { std::mem::zeroed() };
        hdr.ifam_msglen = std::mem::size_of::<libc::ifa_msghdr>() as u16;
        hdr.ifam_version = libc::RTM_VERSION as u8;
        hdr.ifam_type = kind as u8;
        hdr.ifam_index = index;
        let bytes = unsafe {
            std::slice::from_raw_parts((&hdr as *const libc::ifa_msghdr).cast::<u8>(), std::mem::size_of_val(&hdr))
        };
        bytes.to_vec()
    }

    #[test]
    fn reports_route_and_interface_changes_with_their_index() {
        assert_eq!(relevant_index(&rt_message(libc::RTM_ADD, 7)), Some(7));
        assert_eq!(relevant_index(&rt_message(libc::RTM_DELETE, 4)), Some(4));
        assert_eq!(relevant_index(&rt_message(libc::RTM_CHANGE, 4)), Some(4));
        assert_eq!(relevant_index(&ifa_message(libc::RTM_NEWADDR, 11)), Some(11));
        assert_eq!(relevant_index(&ifa_message(libc::RTM_IFINFO, 12)), Some(12));
    }

    #[test]
    fn ignores_lookups_truncated_and_foreign_messages() {
        assert_eq!(relevant_index(&rt_message(libc::RTM_GET, 7)), None);
        assert_eq!(relevant_index(&rt_message(libc::RTM_MISS, 7)), None);
        assert_eq!(relevant_index(&rt_message(libc::RTM_ADD, 7)[..10]), None);
        assert_eq!(relevant_index(&[]), None);
        let mut wrong_version = rt_message(libc::RTM_ADD, 7);
        wrong_version[2] = 99;
        assert_eq!(relevant_index(&wrong_version), None);
    }

    #[test]
    fn open_route_socket_sets_cloexec_and_nonblock() {
        let fd = open_route_socket().expect("routing socket");
        let fd_flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
        let fl_flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
        assert_ne!(fd_flags & libc::FD_CLOEXEC, 0, "PF_ROUTE fd must set FD_CLOEXEC");
        assert_ne!(fl_flags & libc::O_NONBLOCK, 0, "PF_ROUTE fd must set O_NONBLOCK");
    }

    #[test]
    fn drain_retries_on_eintr_and_stops_on_eof() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut buf = [0u8; 256];
        let mut responses: VecDeque<std::io::Result<Vec<u8>>> = VecDeque::from([
            Err(std::io::Error::from(std::io::ErrorKind::Interrupted)),
            Ok(rt_message(libc::RTM_ADD, 9)),
            Err(std::io::Error::from(std::io::ErrorKind::Interrupted)),
            Ok(ifa_message(libc::RTM_IFINFO, 12)),
            Err(std::io::Error::from(std::io::ErrorKind::WouldBlock)),
        ]);

        let status = drain_readable(
            |dst| match responses.pop_front().unwrap() {
                Ok(bytes) => {
                    dst[..bytes.len()].copy_from_slice(&bytes);
                    Ok(bytes.len())
                }
                Err(e) => Err(e),
            },
            &mut buf,
            &tx,
        );
        assert_eq!(status, DrainStatus::WouldBlock);
        assert_eq!(rx.try_recv().ok(), Some(9));
        assert_eq!(rx.try_recv().ok(), Some(12));
        assert!(rx.try_recv().is_err());

        // n == 0 (EOF) must terminate the watcher rather than busy-spinning.
        let mut calls = 0;
        let eof = drain_readable(
            |_| {
                calls += 1;
                Ok(0)
            },
            &mut buf,
            &tx,
        );
        assert_eq!(eof, DrainStatus::Stop);
        assert_eq!(calls, 1);
    }

    #[tokio::test]
    async fn watcher_exits_cleanly_on_eof_without_spinning() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let mut rx = spawn_fd(OwnedFd::from(reader)).expect("register reader");

        writer.write_all(&rt_message(libc::RTM_ADD, 7)).unwrap();
        let got = tokio::time::timeout(Duration::from_secs(1), rx.recv()).await.unwrap();
        assert_eq!(got, Some(7));

        drop(writer);
        let closed = tokio::time::timeout(Duration::from_secs(1), rx.recv()).await.unwrap();
        assert_eq!(closed, None, "EOF must close the watcher task instead of spinning");
    }

    #[tokio::test]
    async fn the_routing_socket_opens_without_root() {
        // Reading routing messages needs no privileges; only writing does.
        assert!(spawn().is_some());
    }
}
