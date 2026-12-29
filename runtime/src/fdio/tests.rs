use super::wait::*;
use super::*;
use crate::fd_handle;
use std::os::fd::{AsRawFd, IntoRawFd};
use std::os::unix::net::UnixStream;

fn pair() -> (UnixStream, UnixStream) {
    UnixStream::pair().expect("a pair of sockets")
}

#[test]
fn a_bad_fd_reports_an_error_rather_than_eof() {
    assert_eq!(wait_ready(-1, true, 0), -1);
    assert_eq!(wait_ready_unguarded(-1, true, 0), -1);
}

/// a file with an error waiting is ready: the call that waited says which.
#[test]
fn a_pipe_that_nobody_reads_is_ready_to_be_written() {
    let (reader, writer) = std::io::pipe().expect("a pipe");
    drop(reader);
    assert_eq!(wait_ready(writer.as_raw_fd().into(), false, 1000), 1);
}

/// a wait longer than the clock can express is clamped rather than carried
/// into arithmetic that cannot hold it: the reactor turns a timeout into
/// `Instant::now() + d`, and that addition panics on a duration past the
/// clock's range. `tcp_wait_readable` passes its argument straight through, so
/// the value is a caller's to choose.
#[test]
fn an_absurd_wait_is_clamped_rather_than_overflowing_a_deadline() {
    let (ours, theirs) = pair();
    drop(theirs);
    assert_eq!(wait_ready(ours.as_raw_fd().into(), true, i64::MAX), 1);
    assert!(deadline_after_ms(0).is_none());
    assert!(deadline_after_ms(-5).is_none());
    assert!(deadline_after_ms(i64::MAX).is_some());
}

/// A non-green guarded wait must not cache permanent wake descriptors in TLS;
/// `WakeSignal` opens for the duration of the wait, reports readiness when
/// signaled, drains cleanly, and closes its descriptor(s) on Drop.
#[test]
fn wake_signal_signals_drains_and_closes_descriptors_on_drop() {
    let wake = WakeSignal::open().expect("WakeSignal::open");
    let r = wake.read_fd();
    let w = wake.write_fd();
    assert_eq!(poll_wait_any_fd(r as i64, libc::POLLIN, 0), 0);
    signal_wake_fd(w);
    assert_eq!(poll_wait_any_fd(r as i64, libc::POLLIN, 0), 1);
    wake.drain();
    assert_eq!(poll_wait_any_fd(r as i64, libc::POLLIN, 0), 0);
    drop(wake);
    // Repeated blocking waits on a non-green thread that time out or wake on
    // close must complete cleanly without leaving waiters registered.
    let (ours, _theirs) = pair();
    let handle = fd_handle::open(ours.into_raw_fd());
    let guard = fd_handle::acquire(handle).expect("live");
    assert_eq!(wait_guarded(&guard, true, 5), 0);
    let closer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(fd_handle::close(handle));
    });
    assert_eq!(wait_guarded(&guard, true, 5000), -1);
    closer.join().unwrap();
}
