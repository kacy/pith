//! Readiness waiting, deadline budgeting, and socket timeout caching.

use super::transfer::Channel;
use super::{deadline_after_ms, MAX_WAIT_MS};
use crate::concurrency::green;
use crate::fd_handle::{self, Guard};
use crate::netpoll;
use std::os::unix::io::RawFd;
use std::time::{Duration, Instant};

/// Scoped per-wait wakeup descriptor used only when a non-green OS thread
/// (`main` or `PITH_GREEN=0`) blocks in `poll(2)` on a guarded fd.
///
/// Created on entry to `poll_wait_guarded_fd` and closed on Drop so non-green
/// threads never accumulate permanent file descriptors in TLS (which would
/// otherwise grow `/proc/self/fd` on the thread's first `EAGAIN` wait).
/// Uses a single `eventfd(2)` on Linux and a self-pipe on other Unix targets.
#[cfg(target_os = "linux")]
pub(super) struct WakeSignal {
    fd: RawFd,
}

#[cfg(target_os = "linux")]
impl WakeSignal {
    pub(super) fn open() -> Option<Self> {
        // SAFETY: plain `eventfd(2)` with valid flags; return value checked below.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return None;
        }
        Some(Self { fd })
    }

    pub(super) fn read_fd(&self) -> RawFd {
        self.fd
    }

    pub(super) fn write_fd(&self) -> RawFd {
        self.fd
    }

    pub(super) fn drain(&self) {
        let mut count: u64 = 0;
        // SAFETY: non-blocking 8-byte read from our own `eventfd`.
        unsafe {
            let _ = libc::read(
                self.fd,
                (&mut count as *mut u64).cast(),
                std::mem::size_of::<u64>(),
            );
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for WakeSignal {
    fn drop(&mut self) {
        // SAFETY: closing the private `eventfd` owned by this call; the
        // `NonGreenWaitGuard` referencing `self.fd` dropped first.
        unsafe {
            libc::close(self.fd);
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) struct WakeSignal {
    r: RawFd,
    w: RawFd,
}

#[cfg(not(target_os = "linux"))]
impl WakeSignal {
    pub(super) fn open() -> Option<Self> {
        let mut fds = [-1 as libc::c_int; 2];
        // SAFETY: creating an internal self-pipe for cross-thread poll wakeup.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return None;
        }
        for &fd in &fds {
            // SAFETY: setting FD_CLOEXEC and O_NONBLOCK on our newly created pipe.
            unsafe {
                let fd_flags = libc::fcntl(fd, libc::F_GETFD);
                if fd_flags >= 0 {
                    libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
                }
                let fl_flags = libc::fcntl(fd, libc::F_GETFL);
                if fl_flags >= 0 {
                    libc::fcntl(fd, libc::F_SETFL, fl_flags | libc::O_NONBLOCK);
                }
            }
        }
        Some(Self {
            r: fds[0],
            w: fds[1],
        })
    }

    pub(super) fn read_fd(&self) -> RawFd {
        self.r
    }

    pub(super) fn write_fd(&self) -> RawFd {
        self.w
    }

    pub(super) fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: non-blocking read from this call's private wakeup pipe.
            let n = unsafe { libc::read(self.r, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
impl Drop for WakeSignal {
    fn drop(&mut self) {
        // SAFETY: closing the private pipe owned by this call; the
        // `NonGreenWaitGuard` referencing `self.w` dropped first.
        unsafe {
            libc::close(self.r);
            libc::close(self.w);
        }
    }
}

/// Wake a non-green thread parked on a `WakeSignal` descriptor.
/// Caller must hold `NON_GREEN_WAITERS` so `wake_w` cannot be closed concurrently.
pub(crate) fn signal_wake_fd(wake_w: RawFd) {
    #[cfg(target_os = "linux")]
    {
        let one: u64 = 1;
        // SAFETY: `wake_w` is an open `eventfd` kept alive until the waiter's
        // `NonGreenWaitGuard` drops (which acquires `NON_GREEN_WAITERS`).
        unsafe {
            let _ = libc::write(
                wake_w,
                (&one as *const u64).cast(),
                std::mem::size_of::<u64>(),
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let byte = 1u8;
        // SAFETY: `wake_w` is an open pipe write end kept alive until the
        // waiter's `NonGreenWaitGuard` drops (which acquires `NON_GREEN_WAITERS`).
        unsafe {
            let _ = libc::write(wake_w, (&byte as *const u8).cast(), 1);
        }
    }
}

/// Map `poll(2)` `revents` into the runtime's tri-state readiness contract:
/// `1` ready/hangup, `-1` error/invalid.
fn classify_revents(revents: i16, events: i16) -> i64 {
    if (revents & libc::POLLNVAL) != 0 || (revents & libc::POLLERR) != 0 {
        -1
    } else if (revents & events) != 0 || (revents & libc::POLLHUP) != 0 {
        1
    } else {
        -1
    }
}

/// Whole milliseconds remaining until `deadline`, rounded up so a positive
/// remainder never truncates to `0` ("do not wait"). Returns `None` once
/// expired.
fn remaining_wait_ms(deadline: Instant) -> Option<i64> {
    let now = Instant::now();
    if deadline <= now {
        return None;
    }
    let nanos = deadline.duration_since(now).as_nanos();
    Some(nanos.div_ceil(1_000_000).min(i64::MAX as u128) as i64)
}

fn poll_wait_guarded_fd(fd: i64, events: i16, timeout_ms: i64, live: &dyn Fn() -> bool) -> i64 {
    if !live() {
        return -1;
    }
    if timeout_ms == 0 {
        let ready = poll_wait_any_fd(fd, events, 0);
        return if ready == 1 && !live() { -1 } else { ready };
    }
    let Some(wake) = WakeSignal::open() else {
        let ready = poll_wait_any_fd(fd, events, timeout_ms);
        return if ready == 1 && !live() { -1 } else { ready };
    };
    // Drop order matters: `_reg` is declared after `wake` so `_reg` drops
    // first (unlinking `wake.write_fd()` under `NON_GREEN_WAITERS`) before
    // `wake` closes the underlying descriptor(s).
    let _reg = fd_handle::register_non_green_waiter(fd as RawFd, wake.write_fd());
    if !live() {
        return -1;
    }
    let deadline = (timeout_ms > 0)
        .then(|| Instant::now().checked_add(Duration::from_millis(timeout_ms as u64)))
        .flatten();
    let _native = crate::cycle::native_bracket();
    loop {
        let rem_ms = match deadline {
            None => -1,
            Some(dl) => match remaining_wait_ms(dl) {
                None => return 0,
                Some(ms) => ms.min(i32::MAX as i64) as i32,
            },
        };
        let mut pfds = [
            libc::pollfd {
                fd: fd as i32,
                events,
                revents: 0,
            },
            libc::pollfd {
                fd: wake.read_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: polling two `pollfd` entries on this stack frame.
        let status = unsafe { libc::poll(pfds.as_mut_ptr(), 2, rem_ms) };
        if status > 0 {
            if (pfds[1].revents & libc::POLLIN) != 0 {
                wake.drain();
                if !live() {
                    return -1;
                }
            }
            let revents = pfds[0].revents;
            if revents != 0 {
                if !live() {
                    return -1;
                }
                return classify_revents(revents, events);
            }
            continue;
        }
        if status == 0 {
            return if !live() { -1 } else { 0 };
        }
        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            if !live() {
                return -1;
            }
            continue;
        }
        return -1;
    }
}

/// poll a single fd until it is ready, times out, or errors: the blocking wait
/// every non-green caller uses, and the whole story on platforms without the
/// epoll reactor (see `netpoll_fallback`). accepts any non-negative fd,
/// including 0; see `wait_ready_unguarded` for why the guarded and unguarded
/// waits are split.
pub(crate) fn poll_wait_any_fd(fd: i64, events: i16, timeout_ms: i64) -> i64 {
    if fd < 0 {
        return -1;
    }
    let mut poll_fd = libc::pollfd {
        fd: fd as i32,
        events,
        revents: 0,
    };
    let timeout = if timeout_ms < 0 {
        -1
    } else {
        timeout_ms.min(i32::MAX as i64) as i32
    };
    // the wait loop is a native window for the cycle collector: from here to
    // every return the thread reads only this stack frame and errno, never a
    // heap handle, so a stop-the-world counts it as stopped. the bracket
    // drops on return, where its exit side re-checks the stop request.
    let _native = crate::cycle::native_bracket();
    loop {
        // SAFETY: polling one `pollfd` we own for the length of the call.
        let status = unsafe { libc::poll(&mut poll_fd, 1, timeout) };
        if status > 0 {
            return classify_revents(poll_fd.revents, events);
        }
        if status == 0 {
            return 0;
        }
        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return -1;
    }
}

/// wait for `fd` to become readable (`read`) or writable, yielding to the epoll
/// reactor when we are running inside a green task, or blocking on `poll` when we
/// are not (the main thread, or the os-thread backend). returns
/// the tri-state readiness contract: `1` ready, `0` timed out, `-1` error.
///
/// this is the seam: the green branch never parks the worker OS thread; the
/// os-thread branch is an ordinary blocking `poll` and must not spin.
///
/// this is the raw-fd wait, for descriptors that are not handles: a connect in
/// progress, a pidfd, the terminal. a call on a handle waits through
/// `wait_guarded`, which also notices the handle being closed under it.
pub(crate) fn wait_ready(fd: i64, read: bool, timeout_ms: i64) -> i64 {
    if fd <= 0 {
        return -1;
    }
    crate::perf_stats!(PERF_REACTOR_WAITS += 1);
    wait_ready_unguarded(fd, read, timeout_ms)
}

/// What `wait_with` is waiting on, encoding both the descriptor and its
/// liveness predicate without a boolean/closure pair.
#[derive(Clone, Copy)]
enum WaitTarget<'a> {
    Raw(i64),
    Live(&'a Guard),
    Active(&'a Guard),
}

impl WaitTarget<'_> {
    fn fd(self) -> i64 {
        match self {
            WaitTarget::Raw(fd) => fd,
            WaitTarget::Live(g) | WaitTarget::Active(g) => g.fd() as i64,
        }
    }

    fn is_guarded(self) -> bool {
        !matches!(self, WaitTarget::Raw(_))
    }

    fn is_live(self) -> bool {
        match self {
            WaitTarget::Raw(_) => true,
            WaitTarget::Live(g) => g.is_live(),
            WaitTarget::Active(g) => g.is_active(),
        }
    }
}

/// `wait_ready` on a handle's fd. a close that lands while the caller is parked
/// ends the wait with an error rather than a readiness: the reactor resolves a
/// parked waiter that way itself, and the `poll` branch (which the closer
/// wakes by shutting the socket down) asks the handle on the way out.
pub(crate) fn wait_guarded(guard: &Guard, read: bool, timeout_ms: i64) -> i64 {
    crate::perf_stats!(PERF_REACTOR_WAITS += 1);
    wait_with(WaitTarget::Live(guard), read, timeout_ms)
}

/// `wait_guarded` for listener accept loops: also breaks out when
/// `pith_tcp_shutdown` marks the listener shut down (critical on macOS and
/// BSDs where POSIX `shutdown(2)` fails with `ENOTCONN` on passive sockets).
pub(crate) fn wait_guarded_active(guard: &Guard, read: bool, timeout_ms: i64) -> i64 {
    crate::perf_stats!(PERF_REACTOR_WAITS += 1);
    wait_with(WaitTarget::Active(guard), read, timeout_ms)
}

/// `wait_guarded` for a caller that has not just seen its syscall would block,
/// such as `tcp_wait_readable`. the reactor wakes a task when the fd's readiness
/// changes, so a fd that is already ready would never wake it. a green caller
/// therefore asks the fd first and waits only when it is not ready now.
pub(crate) fn wait_guarded_level(guard: &Guard, read: bool, timeout_ms: i64) -> i64 {
    match probe(guard.fd() as i64, read, timeout_ms) {
        Some(1) if !guard.is_live() => -1,
        Some(ready) => ready,
        None => wait_guarded(guard, read, timeout_ms),
    }
}

/// `wait_ready_unguarded` for `std.runtime.standard`, which can't make its files
/// non-blocking and so asks before each read; see `wait_guarded_level`. returns `1` when
/// `file` is ready, `0` once the time is up, and `-1` when it can't be waited for. a
/// negative `timeout_ms` waits for as long as it takes.
#[no_mangle]
pub extern "C" fn pith_wait_ready(file: i64, to_read: i64, timeout_ms: i64) -> i64 {
    let read = to_read != 0;
    probe(file, read, timeout_ms).unwrap_or_else(|| wait_ready_unguarded(file, read, timeout_ms))
}

/// a green task's answer without parking, when `poll` with no timeout gives
/// one: the fd is ready or failed, or it is not ready and the caller asked not
/// to wait. `None` means the caller must wait, which off a green task is
/// always the case, since that wait is a `poll` already.
pub(super) fn probe(fd: i64, read: bool, timeout_ms: i64) -> Option<i64> {
    green::current_task()?;
    let events = if read { libc::POLLIN } else { libc::POLLOUT };
    match poll_wait_any_fd(fd, events, 0) {
        0 if timeout_ms != 0 => None,
        ready => Some(ready),
    }
}

/// `wait_ready` without the `fd <= 0` guard, for the one caller that
/// legitimately waits on fd 0: a read of standard input. `0` is a
/// "no handle" sentinel throughout the socket code, so the guard stays on
/// `wait_ready` itself; this seam exists precisely so it never weakens.
pub(super) fn wait_ready_unguarded(fd: i64, read: bool, timeout_ms: i64) -> i64 {
    wait_with(WaitTarget::Raw(fd), read, timeout_ms)
}

/// the wait all entry points share.
fn wait_with(target: WaitTarget<'_>, read: bool, timeout_ms: i64) -> i64 {
    let fd = target.fd();
    if fd < 0 {
        return -1;
    }
    let timeout_ms = std::cmp::min(timeout_ms, MAX_WAIT_MS);
    let live = || target.is_live();
    match green::current_task() {
        Some(task) => netpoll::wait_io(fd as RawFd, read, timeout_ms, task, &live),
        None => {
            let events = if read { libc::POLLIN } else { libc::POLLOUT };
            if target.is_guarded() {
                poll_wait_guarded_fd(fd, events, timeout_ms, &live)
            } else {
                poll_wait_any_fd(fd, events, timeout_ms)
            }
        }
    }
}

/// Convert a kernel `timeval` returned by `getsockopt(SO_RCVTIMEO/SO_SNDTIMEO)`
/// into milliseconds, returning `-1` when unset (`0, 0`), rounding positive
/// sub-millisecond timeouts up to `1`, and saturating large values to
/// `MAX_WAIT_MS` without signed overflow.
pub(super) fn timeval_to_timeout_ms(tv: libc::timeval) -> i64 {
    if tv.tv_sec == 0 && tv.tv_usec == 0 {
        return -1;
    }
    let ms = (tv.tv_sec as i64)
        .saturating_mul(1000)
        .saturating_add((tv.tv_usec as i64).max(0) / 1000);
    std::cmp::max(1, ms).min(MAX_WAIT_MS)
}

/// read one of the socket timeout options off `fd` as milliseconds, returning
/// `-1` for "no deadline". that covers the option being unset, the fd not
/// being a socket, and the call failing for any other reason. `-1` is the safe
/// answer to all three: it is what every caller that never set a timeout wants.
///
/// a sub-millisecond timeout rounds up to 1 ms rather than down to 0, because
/// `0` means "do not wait" to `wait_ready` and would turn a 500 µs deadline into
/// an instant failure.
pub(super) fn socket_timeout_ms(fd: i64, option: libc::c_int) -> i64 {
    let mut tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut len = std::mem::size_of::<libc::timeval>() as libc::socklen_t;
    // SAFETY: getsockopt writing a `timeval` of exactly the length we declare,
    // on an fd pith owns for the duration of the call.
    let rc = unsafe {
        libc::getsockopt(
            fd as i32,
            libc::SOL_SOCKET,
            option,
            &mut tv as *mut libc::timeval as *mut libc::c_void,
            &mut len,
        )
    };
    if rc != 0 {
        return -1;
    }
    timeval_to_timeout_ms(tv)
}
/// `channel.timeout_ms` for the fd `guard` holds, read from the kernel once
/// per handle and cached after that. `pith_tcp_set_timeout` forgets the cached
/// value, so the next wait reads the new one back.
pub(super) fn cached_timeout_ms(guard: &Guard, read: bool, channel: Channel) -> i64 {
    if !channel.is_socket() {
        return channel.timeout_ms(guard.fd() as i64, read);
    }
    let write = !read;
    if let Some(ms) = crate::fd_handle::cached_timeout(guard, write) {
        return ms;
    }
    let ms = channel.timeout_ms(guard.fd() as i64, read);
    crate::fd_handle::cache_timeout(guard, write, Some(ms));
    ms
}

/// the time one retry loop may spend waiting for its fd: asked for the first
/// time the loop would block, then spent down across the retries after it.
///
/// two properties, both of which the shape exists for.
///
/// the timeout is only ever asked for on the path that is about to park, so a
/// read that finds its bytes already there pays nothing for it. the extra
/// `getsockopt`, made once per handle (see `cached_timeout_ms`), lands exactly
/// where the caller was going to sleep anyway.
///
/// and a wake with nothing behind it cannot restart the clock. the caller asked
/// for one bounded read, not an unbounded series of bounded waits, so a retry
/// gets what is left of the original budget rather than a fresh copy of it,
/// which is also how `SO_RCVTIMEO` bounds the blocking read this mirrors.
#[derive(Clone, Copy)]
pub(super) enum WaitBudget {
    /// the loop has not blocked yet, so nothing has been asked for.
    Unasked,
    /// no deadline. a pipe, or a socket with no timeout set (most of them, and
    /// everything that never calls `set_timeout`).
    Forever,
    /// give up once this instant passes.
    Until(Instant),
}

impl WaitBudget {
    /// wait for `fd` to become ready within what is left of the budget,
    /// resolving the budget from the fd on the first call. returns
    /// `wait_ready`'s tri-state, with `0` also covering a budget already spent.
    pub(super) fn wait(&mut self, guard: &Guard, read: bool, channel: Channel) -> i64 {
        let resolved = match *self {
            WaitBudget::Unasked => {
                let per_call = match cached_timeout_ms(guard, read, channel) {
                    ms if ms > 0 => deadline_after_ms(ms),
                    _ => None,
                };
                // the socket's deadline, when it has one, is a fixed instant,
                // so whichever of it and the per-call timeout comes first wins.
                let deadline = crate::fd_handle::deadline(guard.fd(), !read);
                let budget = match (per_call, deadline) {
                    (Some(a), Some(b)) => WaitBudget::Until(a.min(b)),
                    (Some(at), None) | (None, Some(at)) => WaitBudget::Until(at),
                    (None, None) => WaitBudget::Forever,
                };
                *self = budget;
                budget
            }
            settled => settled,
        };
        let remaining = match resolved {
            WaitBudget::Until(at) => match remaining_wait_ms(at) {
                Some(ms) => ms,
                None => return 0,
            },
            _ => -1,
        };
        wait_guarded(guard, read, remaining)
    }
}
