//! Waiting until a file is ready.

use super::MAX_WAIT_MS;
use crate::concurrency::green;
use crate::netpoll;
use std::os::unix::io::RawFd;
use std::sync::atomic::{fence, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The state that `std.runtime.handle_table` keeps of a handle. Whoever waits holds the
/// handle, so the state stays that of this handle.
#[derive(Clone, Copy)]
pub(super) struct HandleState<'a>(pub(super) &'a AtomicU64);

impl HandleState<'_> {
    /// these two are the same in `handle_table.pith`.
    pub(super) const LIVE: u64 = 1 << 31;
    pub(super) const SHUT_DOWN: u64 = 1 << 28;

    /// A wait notes first where it is going to wait, and then looks here. A close or a
    /// shutdown changes the state first, and then looks for waits. Both have a fence between
    /// the two steps, so one of them sees the other.
    fn load(self) -> u64 {
        fence(Ordering::SeqCst);
        self.0.load(Ordering::Acquire)
    }

    fn is_live(self) -> bool {
        self.load() & Self::LIVE != 0
    }

    /// whether the handle is open, and not shut down.
    fn is_active(self) -> bool {
        self.load() & (Self::LIVE | Self::SHUT_DOWN) == Self::LIVE
    }
}

/// The threads that wait in `poll` for a file with a handle: the file, and what wakes the
/// thread. `main` waits like this, and every task does with `PITH_GREEN=0`.
static WAITING_THREADS: Mutex<Vec<(RawFd, RawFd)>> = Mutex::new(Vec::new());
/// How many there are, so that a close asks for no lock when there are none.
static WAITING_COUNT: AtomicUsize = AtomicUsize::new(0);

/// One of these threads, for as long as it waits.
struct WaitingThread {
    entry: (RawFd, RawFd),
}

impl WaitingThread {
    fn new(fd: RawFd, wake: RawFd) -> Self {
        let mut threads = crate::sync::lock(&WAITING_THREADS);
        threads.push((fd, wake));
        WAITING_COUNT.fetch_add(1, Ordering::SeqCst);
        Self { entry: (fd, wake) }
    }
}

impl Drop for WaitingThread {
    fn drop(&mut self) {
        let mut threads = crate::sync::lock(&WAITING_THREADS);
        if let Some(at) = threads.iter().position(|entry| *entry == self.entry) {
            threads.swap_remove(at);
        }
        WAITING_COUNT.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Wake the threads that wait for this file.
pub(super) fn wake_threads(fd: RawFd) {
    if WAITING_COUNT.load(Ordering::SeqCst) == 0 {
        return;
    }
    for (file, wake) in crate::sync::lock(&WAITING_THREADS).iter() {
        if *file == fd {
            signal_wake_fd(*wake);
        }
    }
}

/// Scoped per-wait wakeup descriptor used only when a non-green OS thread
/// (`main` or `PITH_GREEN=0`) blocks in `poll(2)` on a file with a handle.
///
/// Created on entry to `poll_for_handle` and closed on Drop so non-green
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
        // `WaitingThread` referencing `self.fd` dropped first.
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
        // `WaitingThread` referencing `self.w` dropped first.
        unsafe {
            libc::close(self.r);
            libc::close(self.w);
        }
    }
}

/// Wake a non-green thread parked on a `WakeSignal` descriptor.
/// Caller must hold `WAITING_THREADS` so `wake_w` cannot be closed concurrently.
pub(super) fn signal_wake_fd(wake_w: RawFd) {
    #[cfg(target_os = "linux")]
    {
        let one: u64 = 1;
        // SAFETY: `wake_w` is an open `eventfd` kept alive until the waiter's
        // `WaitingThread` drops (which acquires `WAITING_THREADS`).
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
        // waiter's `WaitingThread` drops (which acquires `WAITING_THREADS`).
        unsafe {
            let _ = libc::write(wake_w, (&byte as *const u8).cast(), 1);
        }
    }
}

/// What `poll(2)` found about a file: `1` when a call on it returns at once, if only with
/// an error, which then says what is wrong, and `-1` when there is no such file.
fn classify_revents(revents: i16) -> i64 {
    if (revents & libc::POLLNVAL) != 0 {
        -1
    } else {
        1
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

/// whether a shutdown of this file ends a `poll` for it. it does for every linux socket, and
/// closing or shutting down a handle does that first, so such a wait needs no wakeup
/// descriptor, which takes longer than the rest of a short wait.
fn shutdown_wakes(fd: i64) -> bool {
    let mut kind: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    cfg!(target_os = "linux")
        // SAFETY: the system writes at most `size` bytes, into `kind`, and refuses a file
        // that isn't a socket.
        && unsafe {
            libc::getsockopt(
                fd as i32,
                libc::SOL_SOCKET,
                libc::SO_TYPE,
                (&mut kind as *mut libc::c_int).cast(),
                &mut size,
            )
        } == 0
}

fn poll_for_handle(fd: i64, events: i16, timeout_ms: i64, live: &dyn Fn() -> bool) -> i64 {
    if !live() {
        return -1;
    }
    if timeout_ms == 0 {
        let ready = poll_wait_any_fd(fd, events, 0);
        return if ready == 1 && !live() { -1 } else { ready };
    }
    let wake = if shutdown_wakes(fd) { None } else { WakeSignal::open() };
    let Some(wake) = wake else {
        let ready = poll_wait_any_fd(fd, events, timeout_ms);
        return if ready == 1 && !live() { -1 } else { ready };
    };
    // Drop order matters: `_reg` is declared after `wake` so `_reg` drops
    // first (unlinking `wake.write_fd()` under `WAITING_THREADS`) before
    // `wake` closes the underlying descriptor(s).
    let _reg = WaitingThread::new(fd as RawFd, wake.write_fd());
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
                return classify_revents(revents);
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
/// epoll reactor (see `netpoll_fallback`). accepts any non-negative fd, including 0.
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
            return classify_revents(poll_fd.revents);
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

/// `wait_ready` for a file with a handle. a close that lands while the caller is parked
/// ends the wait with an error rather than a readiness: the reactor resolves a
/// parked waiter that way itself, and the `poll` branch asks the handle on the
/// way out. a shutdown ends it too, and with a readiness: the call that waited
/// then finds the end of the stream, or fails. on macOS and BSDs only the handle
/// knows about that for a listener, where `shutdown(2)` fails with `ENOTCONN`.
pub(super) fn wait_for_handle(fd: i64, state: HandleState, read: bool, timeout_ms: i64) -> i64 {
    crate::perf_stats!(PERF_REACTOR_WAITS += 1);
    let waited = wait_with(fd, Some(state), read, timeout_ms);
    if waited < 0 && state.is_live() && !state.is_active() {
        1
    } else {
        waited
    }
}

/// `wait_for_handle` for a caller that has not just seen its syscall would block,
/// such as `pith_file_ready`. the reactor wakes a task when the fd's readiness
/// changes, so a fd that is already ready would never wake it. a green caller
/// therefore asks the fd first and waits only when it is not ready now.
pub(super) fn wait_for_handle_level(fd: i64, state: HandleState, read: bool, timeout_ms: i64) -> i64 {
    match probe(fd, read, timeout_ms) {
        Some(_) if !state.is_live() => -1,
        Some(ready) => ready,
        None => wait_for_handle(fd, state, read, timeout_ms),
    }
}

/// `wait_ready` for `std.runtime.standard`, which can't make its files
/// non-blocking and so asks before each read; see `wait_for_handle_level`. returns `1` when
/// `file` is ready, `0` once the time is up, and `-1` when it can't be waited for. a
/// negative `timeout_ms` waits for as long as it takes.
#[no_mangle]
pub extern "C" fn pith_wait_ready(file: i64, to_read: i64, timeout_ms: i64) -> i64 {
    let read = to_read != 0;
    probe(file, read, timeout_ms).unwrap_or_else(|| wait_ready(file, read, timeout_ms))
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

/// wait for `fd` to become readable (`read`) or writable, yielding to the epoll
/// reactor when we are running inside a green task, or blocking on `poll` when we
/// are not (the main thread, or the os-thread backend). returns
/// the tri-state readiness contract: `1` ready, `0` timed out, `-1` error.
///
/// this is the seam: the green branch never parks the worker OS thread; the
/// os-thread branch is an ordinary blocking `poll` and must not spin.
///
/// this is the raw-fd wait, for a standard stream and for the pipe that tells a program
/// about signals. a call on a handle waits through `wait_for_handle`, which also notices the
/// handle being closed under it.
pub(super) fn wait_ready(fd: i64, read: bool, timeout_ms: i64) -> i64 {
    wait_with(fd, None, read, timeout_ms)
}

/// the wait all entry points share. with the state of a handle, it also ends once that
/// is closed or shut down.
fn wait_with(fd: i64, state: Option<HandleState>, read: bool, timeout_ms: i64) -> i64 {
    if fd < 0 {
        return -1;
    }
    let timeout_ms = std::cmp::min(timeout_ms, MAX_WAIT_MS);
    let live = || state.is_none_or(HandleState::is_active);
    if let Some(task) = green::current_task() {
        return netpoll::wait_io(fd as RawFd, read, timeout_ms, task, &live);
    }
    let events = if read { libc::POLLIN } else { libc::POLLOUT };
    if state.is_some() {
        poll_for_handle(fd, events, timeout_ms, &live)
    } else {
        poll_wait_any_fd(fd, events, timeout_ms)
    }
}
