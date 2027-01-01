//! epoll netpoller for the green-thread backend.
//!
//! under the green backend a small pool of worker OS threads runs many pith
//! tasks as stackful coroutines (see `concurrency::green`). every blocking
//! coordination op (channels, mutex, waitgroup, semaphore, await) yields the
//! coroutine back to its worker instead of parking the worker OS thread.
//! without a reactor, socket I/O would be the one hard park: a green task that
//! read from a socket with no data ready would block its whole worker on
//! `poll`, starving every other task queued on that worker.
//!
//! this module closes that gap. every green worker owns a poller: its own epoll
//! instance, eventfd and waiter registry. when a socket would block, the task
//! registers its (fd, interest) with the poller of the worker it is running on
//! and suspends its coroutine; the worker runs other tasks. the worker polls its
//! own epoll when it runs out of work, and parks *in* `epoll_wait`, so readiness
//! on one of its sockets wakes it directly. polling never resumes a coroutine:
//! it only calls `green::wake(task)`, which re-enqueues the task through the
//! scheduler's ordinary wake path.
//!
//! this replaced one shared epoll instance, one registry lock and one dedicated
//! reactor thread. every wait from every worker took that lock and made its
//! `epoll_ctl` call under it, and every readiness crossed from the reactor
//! thread to a worker. with 32 workers the reactor could barely get its own lock
//! back to deliver events, and the workers spent most of their cpu in the
//! kernel. a per-worker poller is the thread-per-core shape seastar and glommio
//! use for i/o: the lock is only ever contended by a close from another thread,
//! and a readiness costs no cross-thread hop.
//!
//! ## epoll mode: edge-triggered, registered once
//!
//! the first wait on an fd adds it to the poller's epoll set for
//! `EPOLLIN | EPOLLOUT | EPOLLRDHUP | EPOLLET`, and it stays there, unchanged,
//! until `on_close` removes it. a wait therefore costs no `epoll_ctl` call. the
//! poller used to arm each fd level-triggered with `EPOLLONESHOT` and re-arm it
//! with an `EPOLL_CTL_MOD` on every wait that parked, which was one syscall per
//! request on a keep-alive connection. go's netpoller has the same shape as this
//! one.
//!
//! an edge is reported once, when the fd's readiness changes. that is enough
//! because a wait follows a syscall that returned `EWOULDBLOCK`: any data that
//! arrives after that syscall is a new edge. the edge either finds the task's
//! waiter and wakes it, or, if it is harvested while no waiter is registered for
//! that direction, sets a readiness bit on the fd (`FdReg::ready`). the next wait
//! in that direction consumes the bit and returns at once instead of parking, so
//! an edge that comes before the task parks is not lost. the first wait on an fd
//! is covered by the `EPOLL_CTL_ADD`, which reports readiness the fd already
//! has. a stale bit costs one spurious retry, which is always safe: the task
//! re-runs its syscall, and the syscall is the source of truth.
//!
//! a caller that waits without first seeing `EWOULDBLOCK` (`tcp_wait_readable`,
//! a terminal read) asks the fd with a zero-timeout `poll` before it waits; see
//! `fdio::wait::wait_for_handle_level`.
//!
//! ## the waiter registry
//!
//! each poller's `Mutex<Inner>` guards everything its worker and a closing thread
//! share:
//!
//! - `waiters`: for each `(fd, interest)`, the list of tasks blocked on it.
//!   multiple tasks may wait on one fd (e.g. several accept loops on a listener),
//!   so on readiness the poller wakes *all* waiters for that (fd, interest) and
//!   clears the list; each retries its syscall, one wins, the losers re-block.
//!   tasks on different workers that wait on one fd register it in each of their
//!   pollers; epoll allows one fd in several instances.
//! - `fds`: each fd in this poller's epoll set, with the readiness bits that
//!   edges left behind while nobody waited. an fd closed without `on_close`
//!   would leave a stale entry here, and a new fd that reused its number would
//!   never be added to the set, so every fd that a task may wait on is a handle,
//!   and `std.runtime.handle` calls `forget` before it closes one.
//! - `deadlines`: a min-heap of timestamped entries for waits that carry a
//!   finite timeout. a parking worker caps its `epoll_wait` timeout at the nearest
//!   deadline and, on expiry, wakes the task with a timeout result. an entry
//!   targets either an fd wait or a pure timer.
//! - `timers`: tasks sleeping with no fd at all (`sleep_task`, behind
//!   `pith_sleep`). a sleep is a deadline wait minus the fd: same heap, same
//!   sweep, nothing armed in epoll.
//!
//! ## the eventfd notify
//!
//! each poller's eventfd is registered in its epoll (level-triggered, no
//! oneshot). it is how the scheduler wakes a parked worker for new work (see
//! `notify`): the write makes the worker's `epoll_wait` return even if it lands
//! before the wait starts. a deadline never needs one, because only the worker
//! itself registers on its poller, and it is running a task when it does. its
//! next park reads the new deadline.
//!
//! ## lock discipline
//!
//! the only lock here is each poller's `Inner` mutex. it is never held across
//! `epoll_wait` (which blocks) and never across `green::wake` (which takes a
//! green run-queue lock). a worker registering a waiter takes its poller's lock,
//! adds the fd to epoll under it if this is the fd's first wait, drops it, then
//! parks. a poll takes it only to drain fired events and expired deadlines into
//! a local list, drops it, then wakes. so this lock never nests inside green's
//! locks nor they inside it, so no cross-module lock cycle is possible.

use crate::concurrency::green;
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering as AtomicOrdering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
#[path = "epoll.rs"]
mod backend;
#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd",
    target_os = "netbsd",
))]
#[path = "kqueue.rs"]
mod backend;
mod pollers;
mod registry;
#[cfg(test)]
mod tests;

use backend::{EventBuf, SysPoller};
use registry::{
    arm_outcome, collect_expired, next_wait_duration, now_ns, pack_outcome, register_timer,
    Deadline, DeadlineTarget, FdReg, Inner, Interest, RegisterOutcome, WakeBuf, Waiter, CLOSED,
    PENDING, READY, SEQ_SHIFT, STATE_MASK, TIMED_OUT,
};

/// whether a task that waits for a socket gives its worker to others.
pub(crate) const HAS_REACTOR: bool = true;

/// one worker's poller: its OS reactor state (`epoll`+`eventfd` on Linux,
/// `kqueue`+`EVFILT_USER` on macOS/BSD), park condvar, and waiter registry.
#[repr(align(64))]
struct Poller {
    /// initialized lazily on first I/O registration or reactor wait so
    /// compute-only programs never open epoll/eventfd descriptors. it stays empty
    /// while the process has no descriptor left; see `wait_by_asking`.
    sys: OnceLock<SysPoller>,
    /// a `notify` the worker has not consumed yet. it outlives a notify that
    /// lands before the worker starts waiting, so none is lost, and a burst of
    /// notifies for one parked worker costs one wake.
    notified: AtomicBool,
    /// how the worker is waiting, so `notify` knows how to wake it: not at
    /// all, on `park_cv`, or in the OS reactor (`epoll_wait` / `kevent`).
    mode: AtomicU8,
    /// the futex park, for a worker with nothing registered with the reactor. a
    /// condvar wake is cheaper than a kernel reactor wakeup, and the channel
    /// fan-out benchmark, which crosses workers on every message and does no
    /// i/o, ran about a third slower with every park in the reactor.
    park: Mutex<()>,
    park_cv: Condvar,
    /// the registry holds a waiter, a deadline or a timer, so a poll can find
    /// something.
    /// set under the lock after every change (`Inner::publish`). an idle worker
    /// checks it before polling, so a worker with no sockets and no sleepers
    /// pays no syscall and no lock on its way to park.
    busy: AtomicBool,
    /// soonest deadline in `inner.deadlines`, encoded as `nanos_since_epoch + 1`
    /// (0 = no deadlines). Updated under `inner` in `Inner::publish` so
    /// `poll_ready` skips locking `inner` when `epoll_wait` returns 0 and no
    /// deadline is due yet, and `next_wait_duration` reads it lock-free.
    nearest_deadline_ns: AtomicU64,
    inner: Mutex<Inner>,
}

impl Poller {
    fn new() -> Self {
        Poller {
            sys: OnceLock::new(),
            notified: AtomicBool::new(false),
            mode: AtomicU8::new(WAIT_NONE),
            park: Mutex::new(()),
            park_cv: Condvar::new(),
            busy: AtomicBool::new(false),
            nearest_deadline_ns: AtomicU64::new(0),
            inner: Mutex::new(Inner::new()),
        }
    }

    /// this poller's OS reactor, opened if it is not open yet, or `None` when the
    /// system has no descriptor for it.
    #[inline]
    fn sys(&self) -> Option<&SysPoller> {
        if self.sys.get().is_none() {
            // one thread at a time, so that none opens descriptors it won't keep
            static OPENING: Mutex<()> = Mutex::new(());
            let _opening = crate::sync::lock(&OPENING);
            if self.sys.get().is_none() {
                let _ = self.sys.set(SysPoller::open()?);
            }
        }
        self.sys.get()
    }
}

/// `Poller::mode` values.
const WAIT_NONE: u8 = 0;
const WAIT_FUTEX: u8 = 1;
const WAIT_REACTOR: u8 = 2;

/// one poller per green worker, built with the worker pool, indexed like it.
static POLLERS: OnceLock<Vec<Poller>> = OnceLock::new();

/// Set once every worker's OS reactor (`epoll`+`eventfd` or `kqueue`) has been
/// initialized. Compute-only and file-I/O programs never trip this, while
/// programs that use timers or sockets open all runtime-owned reactor FDs
/// together on first use so FD counts do not grow later as more workers wake.
/// `green::worker_count` keeps them to a small part of the process's limit.
static REACTORS_READY: OnceLock<()> = OnceLock::new();

fn ensure_all_reactors() {
    if REACTORS_READY.get().is_none() {
        let pool = &pollers()[..green::pool_size()];
        if pool.iter().all(|p| p.sys().is_some()) {
            let _ = REACTORS_READY.set(());
        }
    }
    green::ensure_all_workers(false);
}

fn lock_inner(poller: &Poller) -> std::sync::MutexGuard<'_, Inner> {
    crate::sync::lock(&poller.inner)
}

fn pollers() -> &'static [Poller] {
    POLLERS.get_or_init(|| (0..green::max_workers()).map(|_| Poller::new()).collect())
}

/// the poller of worker `index`.
fn poller(index: usize) -> &'static Poller {
    &pollers()[index]
}

/// wake worker `index` out of `idle_wait`. a no-op when a notify is already
/// pending, so a burst of wakes for one parked worker costs one syscall.
///
/// the flag is stored before the wait mode is read, and `idle_wait` stores the
/// mode before it reads the flag, so either this sees the worker waiting and
/// wakes it, or the worker sees the flag and does not wait.
pub(crate) fn notify(index: usize) {
    let poller = poller(index);
    if poller.notified.swap(true, AtomicOrdering::SeqCst) {
        return;
    }
    match poller.mode.load(AtomicOrdering::SeqCst) {
        WAIT_FUTEX => {
            // taking the lock orders this against the worker's check-then-wait.
            let _g = crate::sync::lock(&poller.park);
            poller.park_cv.notify_one();
        }
        WAIT_REACTOR => {
            if let Some(sys) = poller.sys.get() {
                sys.wake();
            }
        }
        _ => {}
    }
}

/// block the current green task until `fd` is ready for `read`/write, it times
/// out, or an error is detected. returns the tri-state readiness contract:
/// `1` ready, `0` timed out, `-1` error. must be called only from inside a green
/// task (the caller checks `green::current_task`); `task` is that task's id.
///
/// `timeout_ms < 0` means wait forever (no deadline registered).
///
/// `live` says whether the handle behind `fd` is still open. it is asked once
/// the waiter is registered and before the task parks, which closes the last
/// gap in the close teardown: a close that lands before the registration runs
/// `on_close` on an empty list and would leave this task parked with nobody to
/// wake it. a closer marks the handle dead before it calls `on_close`, and the
/// waiter registers before it asks, so one of the two always sees the other:
/// either `on_close` finds the waiter, or the waiter finds the handle dead and
/// resolves itself here. a raw fd, which nothing closes underneath, answers
/// true.
#[inline]
fn map_outcome(state: u64) -> i64 {
    match state {
        READY => 1,
        TIMED_OUT => 0,
        // the fd was closed under us while we were parked: report an error so the
        // caller's read/write returns an error and the task unwinds, rather than
        // retrying a syscall on a dead (or worse, recycled) fd.
        CLOSED => -1,
        // a wake with no terminal outcome should not happen; treat it as ready so
        // the caller re-runs its syscall (the source of truth) rather than
        // mistaking it for a timeout.
        _ => 1,
    }
}

pub(crate) fn wait_io(
    fd: RawFd,
    read: bool,
    timeout_ms: i64,
    task: usize,
    live: &dyn Fn() -> bool,
) -> i64 {
    let interest = if read { Interest::Read } else { Interest::Write };
    // a green task is always on a worker, so this is the poller of the worker
    // the task is running on: the one that will poll for it.
    let Some(index) = green::current_worker() else {
        return -1;
    };
    let Some(outcome) = green::io_outcome_slot(task) else {
        return -1;
    };
    ensure_all_reactors();
    let poller = poller(index);

    let deadline = if timeout_ms < 0 {
        None
    } else if timeout_ms == 0 {
        Some(Instant::now())
    } else {
        crate::fdio::deadline_after_ms(timeout_ms)
    };
    let Some(sys) = poller.sys() else {
        return wait_by_asking(fd, read, deadline, task, live);
    };

    // register under the lock. no notify is needed for the deadline: this
    // worker is the one that polls this registry, and it reads the nearest
    // deadline when it next parks.
    let reg = {
        let mut inner = lock_inner(poller);
        let reg = register_io(sys, index, &mut inner, fd, interest, deadline, task, outcome);
        inner.publish(&poller.busy, &poller.nearest_deadline_ns);
        reg
    };
    let (seq, outcome_seq) = match reg {
        RegisterOutcome::Ready => {
            // an edge came while nobody waited; the caller's retry will see it.
            return if live() { 1 } else { -1 };
        }
        RegisterOutcome::Failed => {
            // epoll_ctl refused this fd; parking would wait forever.
            return -1;
        }
        RegisterOutcome::Parked { seq, outcome_seq } => (seq, outcome_seq),
    };
    if !live() {
        // every waiter on this fd waits on the same dead handle (the number
        // cannot have moved on while this call holds it), so the ordinary close
        // teardown resolves them all, this one included; the wake it queues
        // for us is caught by the park below.
        on_close(fd);
    }

    // suspend the coroutine back to the worker. `green::wake` (from a poll)
    // re-enqueues us; even if that wake lands before we finish suspending,
    // green's `wake_pending` flag re-enqueues us from the park path, so it is
    // never lost. thus when `park_current` returns, `outcome` has been set.
    green::park_current(task);

    let pending = pack_outcome(outcome_seq, PENDING);
    let word = outcome.load(AtomicOrdering::Acquire);
    if word == pending {
        // spurious wake before a terminal outcome: claim our slot with a CAS
        // so any racing readiness/timeout/close either wins (and we honor its
        // terminal state, e.g. CLOSED) or sees our claim and skips waking us;
        // if we win, remove our waiter from the registry.
        let final_state = match outcome.compare_exchange(
            pending,
            pack_outcome(outcome_seq, READY),
            AtomicOrdering::AcqRel,
            AtomicOrdering::Acquire,
        ) {
            Ok(_) => {
                let mut inner = lock_inner(poller);
                inner.remove_waiter(fd, interest, seq);
                inner.publish(&poller.busy, &poller.nearest_deadline_ns);
                READY
            }
            Err(observed) => {
                if (observed >> SEQ_SHIFT) == outcome_seq {
                    observed & STATE_MASK
                } else {
                    READY
                }
            }
        };
        return map_outcome(final_state);
    }
    let state = if (word >> SEQ_SHIFT) == outcome_seq {
        word & STATE_MASK
    } else {
        READY
    };
    map_outcome(state)
}

/// `wait_io` on a worker that has no reactor, because the process had no descriptor
/// left for one: ask the fd again and again, and let other tasks run in between.
fn wait_by_asking(
    fd: RawFd,
    read: bool,
    deadline: Option<Instant>,
    task: usize,
    live: &dyn Fn() -> bool,
) -> i64 {
    const LONGEST_PAUSE: Duration = Duration::from_millis(32);
    let events = if read { libc::POLLIN } else { libc::POLLOUT };
    let mut pause = Duration::from_millis(1);
    loop {
        let ready = crate::fdio::poll_wait_any_fd(fd as i64, events, 0);
        if !live() {
            return -1;
        }
        let now = Instant::now();
        if ready != 0 || deadline.is_some_and(|at| at <= now) {
            return ready;
        }
        let again = now + pause;
        park_until(deadline.map_or(again, |at| at.min(again)), task);
        pause = LONGEST_PAUSE.min(pause * 2);
    }
}

/// park the current green task for `ms` milliseconds without holding its worker.
/// this is `wait_io` minus the fd: register a deadline on this worker's poller
/// and suspend; the deadline sweep wakes us. must be called only from inside a
/// green task (the caller checks `green::current_task`); `task` is that task's
/// id.
///
/// a zero or negative duration returns immediately: there is nothing to wait
/// for, so nothing is registered.
pub(crate) fn sleep_task(ms: i64, task: usize) {
    if ms <= 0 {
        return;
    }
    let (Some(index), Some(outcome)) = (green::current_worker(), green::io_outcome_slot(task)) else {
        let clamped = ms.min(crate::fdio::MAX_WAIT_MS) as u64;
        std::thread::sleep(Duration::from_millis(clamped));
        return;
    };
    let Some(at) = crate::fdio::deadline_after_ms(ms) else {
        return;
    };
    ensure_all_reactors();
    let outcome_seq = arm_outcome(outcome);
    register_timer(poller(index), at, task, outcome_seq, outcome);

    // park until the sweep marks us done. unlike `wait_io`, where a spurious
    // wake is safe because the task re-runs its syscall, a sleep has no
    // syscall to act as the source of truth, so an early resume must go back
    // to sleep: our timer entry is still registered and the sweep will wake us
    // again. once the outcome is terminal the entry is gone and we return.
    let pending = pack_outcome(outcome_seq, PENDING);
    while outcome.load(AtomicOrdering::Acquire) == pending {
        green::park_current(task);
    }
}

/// park the current green task until something wakes it, or until `at`. a task
/// that is woken before its time takes the timer back. called only from inside
/// green task `task`. it may also return early, so the caller checks what it
/// waits for.
pub(crate) fn park_until(at: Instant, task: usize) {
    let (Some(index), Some(outcome)) = (green::current_worker(), green::io_outcome_slot(task)) else {
        return;
    };
    ensure_all_reactors();
    let poller = poller(index);
    let outcome_seq = arm_outcome(outcome);
    let timer = register_timer(poller, at, task, outcome_seq, outcome);
    green::park_current(task);
    let was_pending = outcome.compare_exchange(
        pack_outcome(outcome_seq, PENDING),
        pack_outcome(outcome_seq, READY),
        AtomicOrdering::AcqRel,
        AtomicOrdering::Acquire,
    );
    if was_pending.is_ok() {
        let mut inner = lock_inner(poller);
        inner.timers.remove(&timer);
        inner.publish(&poller.busy, &poller.nearest_deadline_ns);
    }
}

/// poll worker `index`'s sockets without blocking. a busy worker calls this
/// between tasks so the tasks whose sockets became ready get queued even while
/// it always has other work, and the monitor calls it for a worker that a call holds.
/// returns whether any task was woken. free when the worker has nothing registered.
pub(crate) fn poll_ready(index: usize) -> bool {
    has_waiters(index) && poll(index, Duration::ZERO, false)
}

/// is a task waiting on one of worker `index`'s sockets or timers? only that
/// worker polls them while it can.
pub(crate) fn has_waiters(index: usize) -> bool {
    POLLERS
        .get()
        .is_some_and(|pollers| pollers[index].busy.load(AtomicOrdering::Acquire))
}

/// park worker `index` until one of its sockets is ready, a deadline expires,
/// `notify` is called, or `timeout` runs out. returns true when the wait ran
/// out with nothing to do.
///
/// a worker with waiters, deadlines or timers registered waits in
/// `epoll_wait`. one with nothing registered waits on its condvar instead,
/// which is the cheaper wake; nothing can register while it waits, because
/// only the worker itself registers on its poller. so does a worker that could not
/// open a reactor: it has timers at most, and waits until the first is due.
pub(crate) fn idle_wait(index: usize, timeout: Duration) -> bool {
    let poller = poller(index);
    // Initialize the OS reactor BEFORE publishing `WAIT_REACTOR`, so a
    // racing `notify()` always finds `poller.sys.get()` populated.
    let woke = if poller.busy.load(AtomicOrdering::SeqCst) && poller.sys().is_some() {
        poller.mode.store(WAIT_REACTOR, AtomicOrdering::SeqCst);
        !poller.notified.load(AtomicOrdering::SeqCst) && poll(index, timeout, true)
    } else {
        let wait = next_wait_duration(poller, timeout);
        let guard = crate::sync::lock(&poller.park);
        poller.mode.store(WAIT_FUTEX, AtomicOrdering::SeqCst);
        let guard = crate::sync::wait_timeout_while(&poller.park_cv, guard, wait, |_| {
            !poller.notified.load(AtomicOrdering::SeqCst)
        });
        drop(guard);
        poll_ready(index)
    };
    poller.mode.store(WAIT_NONE, AtomicOrdering::SeqCst);
    let notified = poller.notified.swap(false, AtomicOrdering::SeqCst);
    !(woke || notified)
}
/// clean up the waiter registry for `fd` when it is closed, and WAKE any task
/// still parked on it with a closed/error outcome. epoll auto-removes a closed fd,
/// but a still-open dup could keep it alive, so we `EPOLL_CTL_DEL` explicitly
/// (ignoring ENOENT) too.
///
/// waking the parked waiters is the point: the common server teardown pattern is
/// one task closing a connection another task is blocked reading. dropping the
/// reader's registration silently would leave its coroutine parked forever,
/// leaking its stack and task id and hanging anyone awaiting it. instead each
/// parked waiter's outcome is flipped to `CLOSED` and the task is woken, so
/// its `wait_io` returns an error, its read/write unwinds, and its resources are
/// reclaimed. a readiness or timeout that already claimed the waiter still wins
/// (see `Waiter::resolve`): we only close out a truly-pending wait.
pub(crate) fn on_close(fd: RawFd) {
    // only touch the pollers if they were ever built; a process that never ran
    // a green worker has no registry to clean.
    let Some(all) = POLLERS.get() else {
        return;
    };

    // `register_io` marks its poller before `live()` looks at the handle, whose state the
    // closer has changed by now. so either that wait sees the close, or its poller is here.
    let mask = pollers::mask(fd);
    if mask == 0 {
        return;
    }

    // collect the tasks to wake, then wake them AFTER dropping the registry lock:
    // `green::wake` takes a green run-queue lock, and this lock must never nest
    // with it (the module's lock discipline).
    let mut to_wake = WakeBuf::new();
    if (mask & pollers::OVERFLOW) != 0 {
        for (idx, p) in all.iter().enumerate() {
            close_in(p, idx, fd, &mut to_wake);
        }
    } else {
        let mut bits = mask;
        while bits != 0 {
            let idx = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            if let Some(p) = all.get(idx) {
                close_in(p, idx, fd, &mut to_wake);
            }
        }
    }

    to_wake.for_each(green::wake);
}

/// `on_close` for a file that is about to be closed, whose number may be another file's next.
pub(crate) fn forget(fd: RawFd) {
    on_close(fd);
    pollers::forget(fd);
}

/// Register a task's wait on `(fd, interest)` under `inner`, or consume a
/// buffered edge bit if readiness already arrived while nobody waited.
#[allow(clippy::too_many_arguments)]
fn register_io(
    sys: &SysPoller,
    worker_index: usize,
    inner: &mut Inner,
    fd: RawFd,
    interest: Interest,
    deadline: Option<Instant>,
    task: usize,
    outcome: &'static AtomicU64,
) -> RegisterOutcome {
    let bit = interest.ready_bit();
    match inner.fds.get_mut(&fd) {
        Some(reg) => {
            if reg.ready & bit != 0 {
                reg.ready &= !bit;
                pollers::set_last(fd, worker_index);
                return RegisterOutcome::Ready;
            }
            if reg.armed & bit == 0 {
                let Ok(armed) = sys.arm_fd(fd, interest, reg.armed) else {
                    return RegisterOutcome::Failed;
                };
                reg.armed = armed;
            }
        }
        None => {
            let Ok(armed) = sys.arm_fd(fd, interest, 0) else {
                return RegisterOutcome::Failed;
            };
            inner.fds.insert(fd, FdReg { ready: 0, armed });
            // before `wait_io` releases `inner` and asks `live()`; see `on_close`.
            pollers::mark(fd, worker_index);
        }
    }
    pollers::set_last(fd, worker_index);
    let outcome_seq = arm_outcome(outcome);
    let seq = inner.take_seq();
    inner.push_waiter(
        fd,
        interest,
        Waiter {
            task,
            seq,
            outcome_seq,
            outcome,
        },
    );
    if let Some(at) = deadline {
        inner.push_deadline(Deadline {
            at,
            seq,
            target: DeadlineTarget::Io { fd, interest },
        });
    }
    RegisterOutcome::Parked { seq, outcome_seq }
}

/// Run worker `index`'s OS reactor once: wait up to `timeout` (capped at the
/// nearest deadline), harvest ready fds and expired deadlines under the
/// registry lock, then wake tasks after dropping the lock.
fn poll(index: usize, timeout: Duration, clear_mode: bool) -> bool {
    let poller = poller(index);
    let mut events = EventBuf::new();
    let wait = if timeout.is_zero() {
        Duration::ZERO
    } else {
        next_wait_duration(poller, timeout)
    };
    let sys = poller.sys.get();
    let n = sys.map_or(0, |sys| sys.wait(wait, &mut events));
    if clear_mode {
        // the worker is awake from here on and looks at its queues once this
        // returns, so a `notify` now only needs to set the flag. skipped on
        // `poll_ready` where `mode` is already `WAIT_NONE`.
        poller.mode.store(WAIT_NONE, AtomicOrdering::SeqCst);
    }

    // Fast path: nothing arrived from the kernel and no deadline is due yet,
    // so skip locking `poller.inner` completely.
    if n == 0 {
        let nearest = poller.nearest_deadline_ns.load(AtomicOrdering::Acquire);
        if nearest == 0 || now_ns() < nearest {
            return false;
        }
    }

    // collect every task to wake into a stack-backed buffer, then wake them
    // AFTER dropping the registry lock so netpoll never nests inside green's locks.
    let mut to_wake = WakeBuf::new();
    let notified;
    {
        let mut inner = lock_inner(poller);
        notified = sys.is_some_and(|sys| {
            sys.drain_events(index, &events, n, &mut inner, &mut to_wake)
        });
        if !inner.deadlines.is_empty() {
            collect_expired(&mut inner, Instant::now(), &mut to_wake);
        }
        inner.publish(&poller.busy, &poller.nearest_deadline_ns);
    }

    let woke = !to_wake.is_empty();
    to_wake.for_each(green::wake);
    woke || notified
}

/// `on_close` for one poller: resolve its waiters on `fd` as `CLOSED`, queue
/// them to wake, remove `fd` from the OS reactor, and clear this worker's bit
/// in the mask of `fd` under `poller.inner`.
fn close_in(poller: &Poller, worker_index: usize, fd: RawFd, to_wake: &mut WakeBuf) {
    let mut inner = lock_inner(poller);
    for interest in [Interest::Read, Interest::Write] {
        if let Some(waiters) = inner.waiters.remove(&(fd, interest)) {
            inner.waiting -= waiters.len();
            for w in waiters {
                w.resolve(CLOSED, to_wake);
            }
        }
    }
    if let Some(reg) = inner.fds.remove(&fd) {
        if let Some(sys) = poller.sys.get() {
            sys.disarm_fd(fd, reg.armed);
        }
    }
    pollers::unmark(fd, worker_index);
    inner.publish(&poller.busy, &poller.nearest_deadline_ns);
}

/// Non-blocking harvest helper for `netpoll::tests`.
#[cfg(test)]
fn harvest_for_test(poller: &Poller, worker_index: usize, inner: &mut Inner) -> Vec<usize> {
    let mut events = EventBuf::new();
    let sys = poller.sys().expect("a reactor");
    let n = sys.wait(Duration::ZERO, &mut events);
    let mut to_wake = WakeBuf::new();
    let _ = sys.drain_events(worker_index, &events, n, inner, &mut to_wake);
    to_wake.into_vec()
}

// Keep the non-Linux netpoll fallback compiling and tested on Linux CI so
// cross-module re-export regressions cannot slip past PR checks.
#[cfg(test)]
#[allow(dead_code)]
mod fallback;

#[cfg(test)]
mod fallback_tests {
    use super::fallback;
    use std::time::Duration;

    #[test]
    fn fallback_surface_matches_and_handles_basic_calls() {
        assert!(!fallback::poll_ready(0));
        fallback::sleep_task(0, 0);
        fallback::on_close(-1);
        fallback::forget(-1);
        assert_eq!(fallback::wait_io(-1, true, 0, 0, &|| true), -1);
        fallback::notify(0);
        assert!(!fallback::idle_wait(0, Duration::from_millis(5)));
    }
}
