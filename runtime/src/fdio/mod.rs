//! waiting for a file without parking a green worker.
//!
//! a call on a non-blocking file that would have to wait says so, and the green
//! task then hands itself to the reactor (`netpoll`) instead of sleeping the
//! worker OS thread on it. the task resumes when the file is ready and calls
//! again; the worker ran everything else in the meantime. off a green task there
//! is no coroutine to suspend, so the wait is a `poll`.
//!
//! sockets and the pipes to other programs use this through `std.runtime.handle`,
//! which also keeps their time limits. a regular file cannot: epoll always
//! reports one ready no matter how slow its device is, which is why file i/o
//! goes to a thread pool (`blocking`) instead.

use std::os::unix::io::RawFd;
use std::time::{Duration, Instant};

/// the current errno as a plain int.
pub(crate) fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// make this the errno that the next `errno` on this thread reads.
pub(crate) fn set_errno(code: i32) {
    // SAFETY: the location is this thread's own.
    unsafe { *errno_location() = code };
}

#[cfg(target_os = "linux")]
pub(crate) fn errno_location() -> *mut libc::c_int {
    // SAFETY: `__errno_location` returns the calling thread's errno pointer and is async-signal-safe.
    unsafe { libc::__errno_location() }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn errno_location() -> *mut libc::c_int {
    // SAFETY: `__error` returns the calling thread's errno pointer and is async-signal-safe.
    unsafe { libc::__error() }
}

/// the errno that the last C call on this thread left behind.
#[no_mangle]
pub extern "C" fn pith_errno() -> i64 {
    errno().into()
}

/// would this syscall have blocked? (EAGAIN and EWOULDBLOCK are the same value on
/// linux, but check both for portability of intent.)
pub(crate) fn is_would_block(err: i32) -> bool {
    err == libc::EAGAIN || err == libc::EWOULDBLOCK
}

/// set `O_NONBLOCK` on a raw fd. a failure leaves the fd blocking, which is
/// still safe: the caller then blocks in the syscall rather than yielding.
pub(crate) fn set_nonblocking(fd: RawFd) {
    // SAFETY: plain fcntl on a valid fd we just created or accepted.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags >= 0 {
        // SAFETY: setting O_NONBLOCK on the same valid fd.
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    }
}

/// the longest wait anything here asks for, in milliseconds: a shade under 25
/// days.
///
/// `poll` takes its timeout as an `int`, and the reactor turns its timeout
/// into an `Instant` deadline, where a duration past what the clock can
/// represent overflows the addition rather than expressing anything a caller
/// meant. clamping is the right reading either way: at this length a wait and
/// a wait that never ends are the same wait.
pub(crate) const MAX_WAIT_MS: i64 = i32::MAX as i64;

/// compute `Instant::now() + ms` without panicking when `ms` is huge.
/// returns `None` for `ms <= 0` or if `Instant` overflows even after clamping.
pub(crate) fn deadline_after_ms(ms: i64) -> Option<Instant> {
    if ms <= 0 {
        return None;
    }
    let clamped = ms.min(MAX_WAIT_MS) as u64;
    Instant::now().checked_add(Duration::from_millis(clamped))
}

pub(crate) mod handle;
mod pipe;
mod wait;
#[cfg(test)]
mod tests;

pub(crate) use wait::{signal_wake_fd, wait_ready};
#[cfg(any(
    not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd",
        target_os = "netbsd",
    )),
    test
))]
pub(crate) use wait::poll_wait_any_fd;
