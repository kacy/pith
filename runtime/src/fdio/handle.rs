//! What `std.runtime.handle` needs for the files that tasks share and wait for: sockets, and
//! pipes to other programs.
//!
//! Reading, writing and time limits are in Pith. What is here depends on the table of
//! handles (`fd_handle`) or on the reactor.

use super::wait::{wait_guarded, wait_guarded_level};
use crate::fd_handle;
use std::io;
use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd};

/// A handle for a new descriptor, which closes it.
pub(crate) fn register(file: OwnedFd) -> io::Result<i64> {
    match fd_handle::open(file.as_raw_fd()) {
        0 => Err(io::Error::from_raw_os_error(libc::EMFILE)),
        handle => {
            let _ = file.into_raw_fd();
            Ok(handle)
        }
    }
}

/// The number behind a handle, which stays the file's until `pith_handle_release`. -1 when
/// the handle is closed.
#[no_mangle]
pub extern "C" fn pith_handle_hold(handle: i64) -> i64 {
    fd_handle::acquire(handle).map_or(-1, |guard| guard.keep().into())
}

/// End one `pith_handle_hold`. Returns 0 when the handle was closed during it.
#[no_mangle]
pub extern "C" fn pith_handle_release(handle: i64) -> i64 {
    fd_handle::release(handle).into()
}

/// Wait until a file that a call just found not to be ready can be read or written, but for
/// at most `timeout_ms`, or for as long as it takes when that is negative. Returns 1 when
/// the call can go on, which it can too once the socket is shut down, 0 when the time is up,
/// and -1 when the handle is closed or the system can't wait for the file.
#[no_mangle]
pub extern "C" fn pith_handle_wait(handle: i64, to_read: i64, timeout_ms: i64) -> i64 {
    fd_handle::acquire(handle)
        .map_or(-1, |guard| wait_guarded(&guard, to_read != 0, timeout_ms))
}

/// The same for a file that no call has asked yet.
#[no_mangle]
pub extern "C" fn pith_handle_ready(handle: i64, to_read: i64, timeout_ms: i64) -> i64 {
    fd_handle::acquire(handle)
        .map_or(-1, |guard| wait_guarded_level(&guard, to_read != 0, timeout_ms))
}

/// Close a handle, and end the calls that wait for it. Returns 0 when it was closed already.
#[no_mangle]
pub extern "C" fn pith_handle_close(handle: i64) -> i64 {
    fd_handle::close(handle).into()
}

/// Shut a socket down in both directions, which ends the calls that wait for it. The handle
/// stays open. Returns 0 when it is closed or the system refuses.
#[no_mangle]
pub extern "C" fn pith_handle_shut_down(handle: i64) -> i64 {
    let Some(guard) = fd_handle::acquire(handle) else {
        return 0;
    };
    // SAFETY: the guard keeps the descriptor open.
    let refused = unsafe { libc::shutdown(guard.fd(), libc::SHUT_RDWR) } != 0;
    // macOS says ENOTCONN for a listener and wakes nobody, so the handle remembers it, and
    // wakes the tasks itself
    let ok = !refused || super::errno() == libc::ENOTCONN;
    fd_handle::mark_shutdown(&guard);
    ok.into()
}

/// One of the three numbers that `std.runtime.handle` keeps with a handle, which are 0 at
/// first. 0 when the handle is closed.
#[no_mangle]
pub extern "C" fn pith_handle_limit(handle: i64, which: i64) -> i64 {
    fd_handle::acquire(handle).map_or(0, |guard| fd_handle::limit(&guard, which as usize))
}

/// Change one of these numbers. Nothing happens when the handle is closed.
#[no_mangle]
pub extern "C" fn pith_handle_set_limit(handle: i64, which: i64, value: i64) {
    if let Some(guard) = fd_handle::acquire(handle) {
        fd_handle::set_limit(&guard, which as usize, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    /// a handle for one end of a pair of sockets, and the other end.
    fn open_pair() -> (i64, UnixStream) {
        let (ours, theirs) = UnixStream::pair().expect("a pair of sockets");
        ours.set_nonblocking(true).expect("non-blocking");
        (register(ours.into()).expect("a handle"), theirs)
    }

    fn is_open(fd: i32) -> bool {
        // SAFETY: asks for the flags of a descriptor, whether or not it's open.
        unsafe { libc::fcntl(fd, libc::F_GETFD) >= 0 }
    }

    #[test]
    fn a_closed_handle_keeps_its_number_until_the_last_release() {
        let (handle, _theirs) = open_pair();
        let fd = pith_handle_hold(handle) as i32;
        assert_eq!(pith_handle_close(handle), 1);
        assert_eq!(pith_handle_close(handle), 0);
        assert_eq!(pith_handle_hold(handle), -1);
        assert_eq!(pith_handle_wait(handle, 0, -1), -1);
        assert_eq!(pith_handle_ready(handle, 0, -1), -1);
        assert!(is_open(fd), "the number is still the socket's");
        assert_eq!(pith_handle_release(handle), 0);
    }

    #[test]
    fn a_release_says_whether_the_handle_is_open() {
        let (handle, _theirs) = open_pair();
        assert!(pith_handle_hold(handle) >= 0);
        assert_eq!(pith_handle_release(handle), 1);
        assert_eq!(pith_handle_close(handle), 1);
    }

    #[test]
    fn a_close_ends_a_wait() {
        let (handle, _theirs) = open_pair();
        let waiter = std::thread::spawn(move || pith_handle_wait(handle, 1, -1));
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(pith_handle_close(handle), 1);
        assert_eq!(waiter.join().expect("the waiter panicked"), -1);
    }

    #[test]
    fn a_shutdown_ends_a_wait_and_leaves_the_handle_open() {
        let (handle, _theirs) = open_pair();
        let waiter = std::thread::spawn(move || pith_handle_wait(handle, 1, -1));
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(pith_handle_shut_down(handle), 1);
        assert_eq!(waiter.join().expect("the waiter panicked"), 1);
        assert_eq!(pith_handle_wait(handle, 1, -1), 1);
        assert_eq!(pith_handle_close(handle), 1);
        assert_eq!(pith_handle_shut_down(handle), 0);
    }

    #[test]
    fn a_wait_ends_when_the_other_end_writes_or_closes() {
        let (handle, mut theirs) = open_pair();
        theirs.write_all(b"x").expect("written");
        assert_eq!(pith_handle_wait(handle, 1, -1), 1);
        assert_eq!(pith_handle_ready(handle, 1, 0), 1);
        drop(theirs);
        assert_eq!(pith_handle_ready(handle, 1, i64::MAX), 1);
        assert_eq!(pith_handle_close(handle), 1);
    }

    #[test]
    fn a_wait_has_a_limit() {
        let (handle, _theirs) = open_pair();
        let start = Instant::now();
        assert_eq!(pith_handle_ready(handle, 1, 0), 0);
        assert_eq!(pith_handle_wait(handle, 1, 40), 0);
        assert_eq!(pith_handle_ready(handle, 1, 40), 0);
        assert!(start.elapsed() >= Duration::from_millis(80));
        // there is room for more at once
        assert_eq!(pith_handle_ready(handle, 0, 0), 1);
        assert_eq!(pith_handle_close(handle), 1);
    }

    #[test]
    fn limits_go_with_the_handle() {
        let (handle, _theirs) = open_pair();
        assert_eq!(pith_handle_limit(handle, 0), 0);
        pith_handle_set_limit(handle, 0, 250);
        pith_handle_set_limit(handle, 2, 7);
        let limits = [0, 1, 2].map(|which| pith_handle_limit(handle, which));
        assert_eq!(limits, [250, 0, 7]);
        assert_eq!(pith_handle_close(handle), 1);
        assert_eq!(pith_handle_limit(handle, 0), 0);
        pith_handle_set_limit(handle, 0, 9);
        assert_eq!(pith_handle_limit(handle, 0), 0);
    }
}
