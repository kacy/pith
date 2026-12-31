//! What `std.runtime.handle` needs for the files that tasks share and wait for: sockets, and
//! pipes to other programs.
//!
//! The handles are in Pith, and so are reading, writing, closing and time limits. What is
//! here depends on the reactor. It takes the number of a file, which its caller holds.

use super::state::HandleState;
use super::wait::{wait_for_handle, wait_for_handle_level, wake_threads};
use crate::netpoll;
use crate::sync::AtomicI64;
use std::os::unix::io::RawFd;

/// Wait until a file that a call just found not to be ready can be read or written, but for
/// at most `timeout_ms`, or for as long as it takes when that is negative. Returns 1 when
/// the call can go on, which it can too once the socket is shut down, 0 when the time is up,
/// and -1 when the handle is closed or the system can't wait for the file.
///
/// # Safety
/// `state` is the state of a handle in `std.runtime.handle_table`. The caller holds the
/// handle, and `number` is its file's.
#[no_mangle]
pub unsafe extern "C" fn pith_file_wait(
    number: i64,
    to_read: i64,
    timeout_ms: i64,
    state: *const AtomicI64,
) -> i64 {
    // SAFETY: Guaranteed by the caller.
    let state = HandleState(unsafe { &*state });
    wait_for_handle(number, state, to_read != 0, timeout_ms)
}

/// The same for a file that no call has asked yet.
///
/// # Safety
/// As for `pith_file_wait`.
#[no_mangle]
pub unsafe extern "C" fn pith_file_ready(
    number: i64,
    to_read: i64,
    timeout_ms: i64,
    state: *const AtomicI64,
) -> i64 {
    // SAFETY: Guaranteed by the caller.
    let state = HandleState(unsafe { &*state });
    wait_for_handle_level(number, state, to_read != 0, timeout_ms)
}

/// End the waits for a file, whose handle was just closed or shut down. The caller holds the
/// handle, or the number could be another file's by now. For a socket it has called
/// `shutdown` first, which is what wakes the threads on Linux (see `shutdown_wakes`).
#[no_mangle]
pub extern "C" fn pith_file_ended(number: i64) {
    netpoll::on_close(number as RawFd);
    wake_threads(number as RawFd);
}

/// Forget a file that nobody uses any more, right before it's closed.
#[no_mangle]
pub extern "C" fn pith_file_forget(number: i64) {
    netpoll::forget(number as RawFd);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::Shutdown;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    /// a file with the state of a handle, and the other end of the file.
    struct Held {
        file: UnixStream,
        state: AtomicI64,
    }

    impl Held {
        fn pair() -> (Arc<Held>, UnixStream) {
            let (file, theirs) = UnixStream::pair().expect("a pair of sockets");
            (Arc::new(Held { file, state: AtomicI64::new(HandleState::LIVE) }), theirs)
        }

        fn number(&self) -> i64 {
            self.file.as_raw_fd().into()
        }

        fn wait(&self, to_read: bool, timeout_ms: i64) -> i64 {
            // SAFETY: the state lives as long as the file.
            unsafe { pith_file_wait(self.number(), to_read.into(), timeout_ms, &self.state) }
        }

        fn ready(&self, to_read: bool, timeout_ms: i64) -> i64 {
            // SAFETY: As above.
            unsafe { pith_file_ready(self.number(), to_read.into(), timeout_ms, &self.state) }
        }

        /// change the state while a thread waits, and return what the wait does.
        fn wait_until(self: Arc<Held>, state: i64) -> i64 {
            let waiting = Arc::clone(&self);
            let waiter = thread::spawn(move || waiting.wait(true, -1));
            thread::sleep(Duration::from_millis(30));
            self.state.store(state, Ordering::SeqCst);
            self.file.shutdown(Shutdown::Both).expect("shut down");
            pith_file_ended(self.number());
            waiter.join().expect("the waiter panicked")
        }
    }

    #[test]
    fn a_close_ends_a_wait() {
        let (held, _theirs) = Held::pair();
        assert_eq!(Arc::clone(&held).wait_until(0), -1);
        assert_eq!(held.wait(false, -1), -1);
        assert_eq!(held.ready(false, -1), -1);
        assert_eq!(held.ready(false, 0), -1);
    }

    #[test]
    fn a_close_ends_a_wait_on_unconnected_udp() {
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind udp");
        sock.set_nonblocking(true).expect("nonblocking");
        let fd = sock.as_raw_fd();
        let state = Arc::new(AtomicI64::new(HandleState::LIVE));
        let waiter_state = Arc::clone(&state);
        let waiter = thread::spawn(move || unsafe {
            pith_file_wait(i64::from(fd), 1, 5_000, Arc::as_ptr(&waiter_state))
        });
        thread::sleep(Duration::from_millis(30));
        state.store(0, Ordering::SeqCst);
        unsafe {
            let _ = libc::shutdown(fd, libc::SHUT_RDWR);
        }
        pith_file_ended(i64::from(fd));
        let result = waiter.join().expect("the waiter panicked");
        drop(sock);
        assert_eq!(result, -1);
    }

    #[test]
    fn a_shutdown_ends_a_wait_as_if_the_file_was_ready() {
        let (held, _theirs) = Held::pair();
        let shut_down = HandleState::LIVE | HandleState::SHUT_DOWN;
        assert_eq!(Arc::clone(&held).wait_until(shut_down), 1);
        assert_eq!(held.wait(true, -1), 1);
    }

    #[test]
    fn a_wait_ends_when_the_other_end_writes_or_closes() {
        let (held, mut theirs) = Held::pair();
        theirs.write_all(b"x").expect("written");
        assert_eq!(held.wait(true, -1), 1);
        assert_eq!(held.ready(true, 0), 1);
        drop(theirs);
        assert_eq!(held.ready(true, i64::MAX), 1);
    }

    #[test]
    fn a_wait_has_a_limit() {
        let (held, _theirs) = Held::pair();
        let start = Instant::now();
        assert_eq!(held.ready(true, 0), 0);
        assert_eq!(held.wait(true, 40), 0);
        assert_eq!(held.ready(true, 40), 0);
        assert!(start.elapsed() >= Duration::from_millis(80));
        // there is room for more at once
        assert_eq!(held.ready(false, 0), 1);
    }
}
