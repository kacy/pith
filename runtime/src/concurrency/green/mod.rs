//! green-thread backend (see `scheduler` for where it is the default).
//!
//! many pith tasks run as stackful coroutines on a fixed pool of worker
//! threads. spawning a task is a userspace enqueue, and switching between two
//! tasks on one worker is a stack swap, so a fan-out of thousands of tasks
//! costs a handful of kernel threads.
//!
//! a task that blocks (on a channel, mutex, waitgroup, semaphore or `await`)
//! suspends its coroutine instead of blocking its worker: the block site
//! registers the task as a waiter under its own lock and calls
//! `park_current`, and whoever unblocks it calls `wake`. an os thread that
//! blocks on the same primitive (the main thread, or any thread off the green
//! backend) sleeps instead.
//!
//! ## where things live
//!
//! - `task`: per-task state. a task id names a `SyncBlock` in an arena whose
//!   chunks never move. it holds the scheduling word, the coroutine, the
//!   task's threadlocals and closure, and its join, so a wake finds the task
//!   by index and flips the word with one CAS.
//! - `queues` and `worker`: each worker has a `local` queue of fresh tasks
//!   that peers may steal, a `pinned` queue of woken tasks it resumes itself,
//!   and a `deferred` queue of preempted tasks it runs last. spawns from
//!   outside the pool go to the `injector`.
//! - `wake`: parking, waking and enqueueing. `run`: resuming a task and
//!   recording its completion.
//! - `preempt`: the loop back-edge safe-points and the monitor thread that
//!   asks an overrunning task to yield.
//! - `stack`: the coroutine stack pool. `stats`: `PITH_GREEN_STATS` counters.
//!
//! ## placement
//!
//! a suspended coroutine holds handles and plain values, never a value derived
//! from the thread it ran on (see the accessor notes above `current_task`), so
//! it may resume on any worker. the first worker to run a task becomes its
//! owner, and a wake enqueues it on the owner's pinned queue. two rules move
//! it: a worker that wakes a task parked on another worker takes it, unless the
//! wake is a mutex unlock (`claim_parked`; `PITH_GREEN_MIGRATE=0` turns this off),
//! and an idle worker takes a queued task off a peer that has been inside one
//! long task for a while (`steal_pinned`). a coroutine changes threads only
//! while it is off-CPU and held by exactly one thread, which is what makes
//! `SendCoroutine` sound.
//!
//! ## lock order
//!
//! a block-site lock (a channel lock, or a task's join lock) is always taken
//! before a scheduler queue lock, never after. `wake` takes only the
//! scheduling word and one queue lock, and a parking task releases its
//! block-site lock before it suspends.

use crate::runtime_core::TlsMap;
use corosensei::{Coroutine, CoroutineResult, Yielder};
use std::cell::{Cell, UnsafeCell};
use std::collections::VecDeque;
use std::ptr;
use std::sync::atomic::{
    AtomicBool, AtomicI64, AtomicPtr, AtomicU32, AtomicU64, AtomicU8, AtomicUsize,
    Ordering as AtomicOrdering,
};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once, OnceLock};
use std::time::{Duration, Instant};

mod fiber;
mod hold;
mod preempt;
mod probe;
mod queues;
mod run;
mod stack;
mod stats;
mod task;
#[cfg(test)]
mod tests;
mod wake;
mod worker;

use fiber::*;
use hold::{is_held, leave_pool, note_slow_call, rejoin_pool, start_spare_worker, SPARE_WORKERS};
use preempt::*;
use queues::*;
use run::*;
use stack::*;
use stats::*;
use task::*;
use wake::*;
use worker::*;

pub(crate) use hold::{can_hold_worker, hold_worker, is_last_worker, note_last_call, HeldWorker, QUICK_CALL};
pub use preempt::{pith_green_maybe_yield, PITH_PREEMPT_REQUESTED};
pub(crate) use preempt::{clear_gc_preempt, set_gc_preempt};
pub use probe::{encode_probe, pith_green_cross_thread_probe};
pub use stats::note_channel_wake;
pub(crate) use task::{io_outcome_slot, sleeper_words};
pub(crate) use wake::{park_current, wake, wake_in_place, wake_pool};

/// the pieces of the scheduling word the loom models drive: its states and
/// flags, and the pure transitions a wake and a suspend make on it.
#[cfg(all(test, loom))]
pub(crate) mod word {
    pub(crate) use super::run::{after_yield, Requeue};
    pub(crate) use super::task::{
        owner_bits, S_READY, S_RUNNING, S_STATE_MASK, S_WAKE_PENDING,
    };
    pub(crate) use super::wake::{wake_step, WakeStep};
}

/// the whole green runtime: the per-task sync blocks, the per-worker queues
/// and park spots, and the injector for off-worker spawns.
struct Scheduler {
    /// every task's `SyncBlock`, indexed by task id.
    sync: SyncArena,
    /// how many workers the pool runs. `workers` has `SPARE_WORKERS` more, and one of
    /// those starts when every other is stuck in a call (see `hold`).
    size: usize,
    workers: Vec<Worker>,
    injector: CacheLine<InjectorQueue>,
    /// workers looking for fresh work in other workers' queues. a fresh spawn
    /// wakes a parked worker only while this is zero, and the woken worker
    /// starts out counted here, so a burst of spawns wakes one worker rather
    /// than the pool. a searcher that finds work hands the search on to one
    /// more worker if work is left (see `stop_searching`), which spreads a
    /// fan-out across the pool one worker at a time. this is go's spinning-M
    /// protocol.
    searching: CacheLine<AtomicUsize>,
    /// number of workers currently parked (or in the Dekker park check before
    /// `idle_wait`). checked with `SeqCst` in `wake_searcher` so spawns skip
    /// the `searching` CAS and worker scan whenever every worker is already awake.
    parked_workers: CacheLine<AtomicUsize>,
    /// bitmask hint of parked workers with index < 64 so `wake_searcher` jumps
    /// straight to a parked worker in O(1) instead of scanning up to `size`
    /// worker cache lines. correctness rests on `parked_workers` + `worker.parked`.
    parked_mask: CacheLine<AtomicU64>,
    /// number of OS worker threads started so far (`0..=size`, plus the spares).
    /// workers start lazily on demand in `wake_searcher` so short-lived
    /// programs do not spawn and tear down `nproc` OS threads for 1 task.
    started_workers: CacheLine<AtomicUsize>,
    /// total green tasks spawned; used to start `pith-green-sysmon` lazily on
    /// the second spawn (a single task has no sibling green task to starve).
    total_spawns: CacheLine<AtomicUsize>,
    /// a woken task may be waiting for a worker that a system call holds, so a
    /// worker that stops searching looks for one (`any_behind_call`).
    behind_call: AtomicBool,
    /// a worker that wakes a task parked on another worker takes it over (see
    /// `claim_parked`); `PITH_GREEN_MIGRATE=0` turns that off. read once,
    /// here, so the wake path pays one load to consult it.
    migrate: bool,
    /// either stats switch is on, so a claimed wake is categorized
    /// (`note_wake`). folded into one flag here for the same reason.
    wake_stats: bool,
}

/// the scheduler is built lazily on the first green spawn so a process that
/// never spawns pays nothing (and, importantly, does not start worker threads).
static SCHEDULER: CacheLine<OnceLock<Scheduler>> = CacheLine(OnceLock::new());

/// a static on a cache line of its own. the linker packs statics together, so
/// without this a lock taken on every few spawns can share a line with a value
/// every worker reads, and each lock then evicts that line from every core.
#[repr(align(64))]
#[derive(Default)]
struct CacheLine<T>(T);

impl<T> std::ops::Deref for CacheLine<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

thread_local! {
    /// set to `Some(i)` on worker thread `i`; `None` on any other thread. green
    /// spawn uses it to route a new task to the current worker's local queue
    /// (spawned from inside a task) versus the global injector (spawned from
    /// `main`). a `Cell` because it is written once at worker startup.
    static CURRENT_WORKER: Cell<Option<usize>> = const { Cell::new(None) };

    /// the worker whose `WorkerCache` this thread owns. set once by
    /// `worker_loop` and never by a thread that only poses as a worker.
    static CACHE_OWNER: Cell<Option<usize>> = const { Cell::new(None) };

    /// the id of the green task running on this thread, or `None` between
    /// tasks and on any other thread. installed around `resume` in
    /// `run_task`. a blocking primitive reads it (via `current_task`) to
    /// choose between parking the task and waiting on a condvar, which is
    /// what lets one channel serve both kinds of waiter.
    static CURRENT_TASK: Cell<Option<TaskId>> = const { Cell::new(None) };

    /// the task that C called back from (see `callback.rs`). `CURRENT_TASK` is `None`
    /// for that long.
    static SUSPENDED_TASK: Cell<Option<TaskId>> = const { Cell::new(None) };
    /// the task that waits while this pool thread runs a part of it (see `Errand`).
    static AWAY_TASK: Cell<Option<TaskId>> = const { Cell::new(None) };
}

// ---------------------------------------------------------------------------
// the thread-local accessors, and the rule they enforce.
//
// a coroutine that parks on one worker may be resumed on another (that is
// what task migration is), so no frame that can be on the stack across a park
// may hold the *address* of a thread-local cell. the compiler is the threat,
// not the source. compiled as an ordinary library, a function that touches a
// thread-local fetches the thread's tls base once (`__tls_get_addr`, which
// the linker relaxes to a `%fs:0` load) and adds offsets to it for every
// access in the frame, so a read after a suspend goes through the base of the
// thread that ran the read before it. that was observed when migration was
// first tried: one os thread reporting two different values of
// `CURRENT_WORKER`, and a resumed receiver reading the previous thread's
// handoff and dropping a message.
//
// two things close it, and both are checked on the built archive by
// `tooling/check_tls_barriers.sh`:
//
// 1. the workspace is compiled with `-C relocation-model=pie`
//    (`.cargo/config.toml`). the runtime is only ever linked into an
//    executable, and telling the compiler so switches its thread-local model
//    to local-exec: a plain cell read or write becomes one `%fs:`-relative
//    instruction, the hardware applies the running thread's base on every
//    access, and there is no base register for a frame to keep. every
//    `CURRENT_*` access, the pool's fast-path slot and the collector's flag
//    compile to that shape, which is why the accessors below are ordinary
//    inlinable functions and cost nothing on the hot path.
//
//    only x86-64 linux has such an instruction. arm reads the base into a
//    register (`mrs x8, tpidr_el0`) in this model too, and a loop that parks
//    then keeps the base of the thread it began on. `build.rs` sets
//    `pith_direct_tls` where the one instruction exists. everywhere else the
//    accessors are not inlined, as in rule 2.
//
// 2. a cell whose *address* has to exist as a value (the lazily initialized
//    handle behind the pool slot, the `RefCell` maps `TLS_GLOBALS` and
//    `MY_MUTATOR`) is touched only inside a `#[inline(never)]` function that
//    returns before anything can suspend. the optimizer may fold identical
//    address computations within one function; it may not fold them across
//    a call it cannot inline.
//
// what a frame that spans a park holds is then only values. of those, a task
// id and the tls map pointer belong to the task and stay right across a
// migration; a worker index belongs to the thread and must be re-read (call
// the accessor again) after any park.
// ---------------------------------------------------------------------------

/// the id of the green task running on this worker thread, or `None` when
/// no green task is active here (the main thread, a non-worker thread, or the
/// os-thread backend, where nothing ever sets this). every blocking primitive
/// uses it to choose between parking the task and condvar-waiting.
///
/// a task id is task-owned: reading it once at the top of a block site and
/// carrying it across a park is right, and every block site does exactly that.
#[cfg_attr(not(pith_direct_tls), inline(never))]
#[cfg_attr(pith_direct_tls, inline)]
pub(crate) fn current_task() -> Option<TaskId> {
    CURRENT_TASK.with(|c| c.get())
}

/// the green task whose stack this thread is on: `current_task()`, or the one that C
/// called back from, which can't park.
#[inline(never)]
pub(crate) fn running_task() -> Option<TaskId> {
    current_task().or_else(|| SUSPENDED_TASK.with(|c| c.get()))
}

/// the green task whose code this thread runs: `running_task()`, or the one that a pool
/// thread has an errand for. what the code makes and its thread-locals are that task's.
#[inline(never)]
pub(crate) fn task_of_code() -> Option<TaskId> {
    running_task().or_else(|| AWAY_TASK.with(|c| c.get()))
}

/// a part of a task that a pool thread runs, while the task waits for it.
pub(crate) struct Errand {
    task: TaskId,
    tls: *mut TlsMap,
}

// SAFETY: the map belongs to the task, which touches nothing before the errand is done.
unsafe impl Send for Errand {}

impl Errand {
    /// for the calling task.
    pub(crate) fn new(task: TaskId) -> Self {
        Errand {
            task,
            tls: current_task_tls().unwrap_or(std::ptr::null_mut()),
        }
    }

    /// run it on this thread. what waits in it blocks the thread, as in a callback.
    #[inline(never)]
    pub(crate) fn run(self, work: impl FnOnce()) {
        let (task, tls) = swap_task_identity(None, self.tls);
        AWAY_TASK.with(|c| c.set(Some(self.task)));
        work();
        AWAY_TASK.with(|c| c.set(None));
        swap_task_identity(task, tls);
    }
}

/// what this thread was doing when C called a function of the program.
#[derive(Clone, Copy)]
pub(crate) struct Suspended {
    task: Option<TaskId>,
    worker: Option<usize>,
}

/// put the running task aside until `resume`, and leave the pool with it. a thread that
/// has done so already has nothing more to put aside.
#[inline(never)]
pub(crate) fn suspend() -> Suspended {
    let task = CURRENT_TASK.with(|c| c.take());
    if task.is_some() {
        SUSPENDED_TASK.with(|c| c.set(task));
    }
    Suspended { task, worker: leave_pool() }
}

/// undo `suspend`, given what it returned.
#[inline(never)]
pub(crate) fn resume(suspended: Suspended) {
    rejoin_pool(suspended.worker);
    if suspended.task.is_some() {
        SUSPENDED_TASK.with(|c| c.set(None));
        CURRENT_TASK.with(|c| c.set(suspended.task));
    }
}

/// the green task running on this thread and the `(bottom, top)` bounds of its
/// stack mapping (including the `PROT_NONE` guard page at `[bottom, bottom + page)`),
/// or `None` when no task runs here. async-signal-safe: only reads a thread-local
/// cell, the scheduler's `OnceLock` and the lock-free arena.
pub(crate) fn running_task_stack_bounds() -> Option<(TaskId, usize, usize)> {
    let id = running_task()?;
    let block = SCHEDULER.get()?.sync.get(id)?;
    let bottom = block.stack_bottom.load(AtomicOrdering::Relaxed);
    let top = block.stack_top.load(AtomicOrdering::Relaxed);
    Some((id, bottom, top))
}

/// Usable (mapped `PROT_READ | PROT_WRITE`) `[low, high)` stack bounds for the
/// currently executing green task, excluding the `PROT_NONE` guard page at the
/// bottom of `corosensei::stack::DefaultStack`. Async-signal-safe.
pub(crate) fn running_task_usable_stack_bounds() -> Option<(TaskId, usize, usize)> {
    let (id, bottom, top) = running_task_stack_bounds()?;
    if bottom == 0 {
        return None;
    }
    let low = bottom.saturating_add(stack::guard_page_size());
    if low < top {
        Some((id, low, top))
    } else {
        None
    }
}

/// the size of every green task's stack, in bytes.
#[cfg(not(any(pith_asan, pith_tsan)))]
pub(crate) fn task_stack_size() -> usize {
    stack::stack_size()
}

/// the index of the worker this os thread is, or `None` off the pool. the
/// netpoller keys its per-worker pollers by it. a worker index is
/// thread-owned: it must not be carried across a park, and a caller that
/// needs it after one calls this again.
#[cfg_attr(not(pith_direct_tls), inline(never))]
#[cfg_attr(pith_direct_tls, inline)]
pub(crate) fn current_worker() -> Option<usize> {
    CURRENT_WORKER.with(|c| c.get())
}

/// the worker whose `WorkerCache` this os thread owns, or `None` off the real
/// worker pool. thread-owned like `current_worker`.
#[cfg_attr(not(pith_direct_tls), inline(never))]
#[cfg_attr(pith_direct_tls, inline)]
pub(super) fn cache_owner() -> Option<usize> {
    CACHE_OWNER.with(|c| c.get())
}

/// how many green workers the pool runs. builds the scheduler if needed, but
/// does not start its threads.
pub(crate) fn pool_size() -> usize {
    scheduler().size
}

/// how many workers there can be, spares included.
pub(crate) fn max_workers() -> usize {
    scheduler().workers.len()
}

/// stamp (or clear) this os thread's worker index. worker startup and the
/// tests that pose as a worker.
#[inline]
fn set_current_worker(index: Option<usize>) {
    CURRENT_WORKER.with(|c| c.set(index));
}

/// install a task's identity on this thread for the duration of a resume,
/// returning what was there before. `CURRENT_TASK` and `ACTIVE_TLS` are always
/// swapped together so `pith_tls_get_or_init*` reads the active map in a single
/// TLS load while `current_task_tls` distinguishes a green task's map from an
/// OS thread's `TLS_GLOBALS`.
#[inline]
pub(super) fn swap_task_identity(
    task: Option<TaskId>,
    tls: *mut TlsMap,
) -> (Option<TaskId>, *mut TlsMap) {
    let prev_task = CURRENT_TASK.with(|c| c.replace(task));
    let prev_tls = crate::runtime_core::tls::swap_active_tls(tls);
    (prev_task, prev_tls)
}

/// the `tls` map of the green task currently running on this thread, or `None`
/// when no green task is active here. the runtime's `threadlocal` slow path
/// and failure isolation consult this so that, under the green backend, each
/// task uses its own storage rather than sharing the worker OS thread's map.
///
/// the returned pointer is task-owned: it targets the map in the task's
/// `SyncBlock`, which never moves and which only the running task touches.
/// so it stays right across a park, even when the task resumes on another
/// thread, and the `threadlocal` initializer thunk (pith code, which can
/// park) may run between a read of this and the map insert that follows.
#[cfg_attr(not(pith_direct_tls), inline(never))]
#[cfg_attr(pith_direct_tls, inline)]
pub(crate) fn current_task_tls() -> Option<*mut TlsMap> {
    task_of_code()?;
    let ptr = crate::runtime_core::tls::active_tls_map();
    if ptr.is_null() {
        None
    } else {
        Some(ptr)
    }
}

/// build (once) and return the scheduler struct. this only allocates the
/// queues. it does NOT start worker threads (that would need a reentrant init,
/// since workers call back into `scheduler()`). workers start lazily on demand
/// in `wake_searcher`. `available_parallelism` picks the worker cap, with a
/// floor of 1.
fn scheduler() -> &'static Scheduler {
    SCHEDULER.get_or_init(|| {
        // register the profiling dump once, at first scheduler build, so the
        // breakdown prints as the process exits. no-op when stats are off.
        if stats_on() {
            // SAFETY: `dump_stats` is a plain `extern "C"` fn that only reads
            // atomics and writes to stderr; libc atexit accepts exactly this.
            unsafe {
                libc::atexit(dump_stats);
            }
        }
        let size = worker_count();
        let workers = (0..size + SPARE_WORKERS)
            .map(|_| Worker {
                local: StealQueue::default(),
                pinned: Mutex::new(PinnedQueue::default()),
                pinned_total: AtomicUsize::new(0),
                pinned_fifo: AtomicUsize::new(0),
                deferred: Mutex::new(VecDeque::new()),
                deferred_len: AtomicUsize::new(0),
                cache: OwnerOnly::default(),
                parked: AtomicBool::new(false),
                search_token: AtomicBool::new(false),
                running_task: AtomicUsize::new(0),
                running_since: AtomicU64::new(0),
                resumes: AtomicU64::new(0),
                preempt_state: AtomicU8::new(PREEMPT_IDLE),
                calls: AtomicU64::new(0),
            })
            .collect();
        Scheduler {
            sync: SyncArena::new(),
            size,
            workers,
            injector: CacheLine(InjectorQueue::new()),
            searching: CacheLine(AtomicUsize::new(0)),
            behind_call: AtomicBool::new(false),
            parked_workers: CacheLine(AtomicUsize::new(0)),
            parked_mask: CacheLine(AtomicU64::new(0)),
            started_workers: CacheLine(AtomicUsize::new(0)),
            total_spawns: CacheLine(AtomicUsize::new(0)),
            migrate: migration_on(),
            wake_stats: stats_on() || crate::perf_stats_enabled(),
        }
    })
}

/// whether a parked task moves to the worker that wakes it instead of going
/// back to the worker that first ran it. on unless `PITH_GREEN_MIGRATE` is
/// `0` or `false`; see the placement note in `docs/concurrency.md`.
fn migration_on() -> bool {
    std::env::var("PITH_GREEN_MIGRATE")
        .map(|v| v != "0" && v != "false")
        .unwrap_or(true)
}

/// Number of configured green workers once the scheduler is initialized, or 1
/// if called before the scheduler starts. Used by contention fast paths to
/// avoid spinning when only a single worker exists.
#[inline(always)]
pub(crate) fn num_workers() -> usize {
    SCHEDULER.get().map_or(1, |s| s.size)
}

/// how many worker threads to run: `available_parallelism`, at least 1.
/// `PITH_GREEN_WORKERS` overrides it with a positive count. the tests and
/// benchmarks use it to put many tasks on one worker.
///
/// a worker's poller holds two descriptors, so a process that may open only a few
/// gets fewer workers, and at least three quarters of them stay the program's own.
fn worker_count() -> usize {
    let wanted = std::env::var("PITH_GREEN_WORKERS")
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .filter(|&n| n >= 1)
        .or_else(|| std::thread::available_parallelism().ok().map(|n| n.get()))
        .unwrap_or(1);
    wanted.min(descriptor_limit() / 8).max(1)
}

/// how many descriptors this process may have open.
fn descriptor_limit() -> usize {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: `getrlimit` fills a local.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return usize::MAX;
    }
    usize::try_from(limit.rlim_cur).unwrap_or(usize::MAX)
}

/// start worker thread `index` on demand. the cycle-collector slot is created
/// and registered on the spawning thread before `spawn`, so a stop-the-world
/// rendezvous can never scan the gap between the thread starting and
/// registering itself.
pub(super) fn spawn_worker_thread(index: usize) {
    let n = scheduler().size;
    let cycle_slot = crate::cycle::mutator_slot_for_spawn();
    let name = format!("pith-green-{index}");
    if let Err(err) = crate::threads::start(Some(name), move || worker_loop(index, cycle_slot)) {
        runtime_fatal!("could not start green worker {index} of {n}: {err}")
    }
}

/// start all configured worker threads up to `size`, provided at least
/// one real worker has already been started (or `force` is true).
///
/// short-lived programs with 0-3 spawns stay lazy (starting workers on demand
/// in `wake_searcher`), while concurrent fan-outs and async I/O servers call
/// this once to bring the full pool online so long-lived tasks spread across
/// every core instead of piling onto the first few workers that parked.
///
/// callers outside `green_spawn` (such as `netpoll::ensure_all_reactors`) pass
/// `force = false` so unit tests that drive `run_task` directly without ever
/// spawning a real worker thread (`started_workers == 0`) do not get background
/// workers started behind their back.
pub(crate) fn ensure_all_workers(force: bool) {
    let Some(sched) = SCHEDULER.get() else {
        return;
    };
    let n = sched.size;
    let mut cur = sched.started_workers.load(AtomicOrdering::Acquire);
    if !force && cur == 0 {
        return;
    }
    while cur < n {
        match sched.started_workers.compare_exchange_weak(
            cur,
            cur + 1,
            AtomicOrdering::AcqRel,
            AtomicOrdering::Acquire,
        ) {
            Ok(index) => {
                spawn_worker_thread(index);
                cur = index + 1;
            }
            Err(observed) => cur = observed,
        }
    }
}

/// start the preemption monitor (`pith-green-sysmon`) once, when concurrency
/// rises above a single green task.
fn ensure_monitor_started() {
    static MONITOR_STARTED: Once = Once::new();
    MONITOR_STARTED.call_once(start_monitor);
}

#[cfg(test)]
pub(super) fn build_task_coroutine(
    stack: corosensei::stack::DefaultStack,
    body: impl FnOnce() -> i64 + 'static,
) -> TaskCoroutine {
    TaskCoroutine::with_stack(
        stack,
        move |yielder: &TaskYielder, _input: ()| -> i64 {
            // publish this coroutine's yielder into the task's own sync block so
            // pith code running on this stack can suspend the task (via
            // park_current). this runs once, on the first resume (the body's
            // top does not run again after a suspend), and the pointer stays
            // valid for the whole life of the body, so once is enough.
            let _finish = publish_yielder(yielder as *const TaskYielder);
            let id = current_task();
            // Run `body` inside `catch_unwind` so that even on panic, unwinding
            // finishes (resetting this thread's panic count to 0) BEFORE
            // `teardown_task_in_coroutine` runs destructors that may park and
            // migrate across workers.
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
            if let Some(id) = id {
                teardown_task_in_coroutine(id);
            }
            match outcome {
                Ok(result) => result,
                Err(payload) => {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        drop(payload);
                    }));
                    0
                }
            }
        },
    )
}

/// Build a coroutine for a lazily-armed pith task directly on the worker that
/// runs it, passing its immortal `SyncBlock` so entry and teardown avoid
/// redundant `current_task()` and `sync_block(id)` lookups.
fn build_task_coroutine_lazy(
    block: &'static SyncBlock,
    stack: corosensei::stack::DefaultStack,
    closure_handle: i64,
) -> TaskCoroutine {
    TaskCoroutine::with_stack(
        stack,
        move |yielder: &TaskYielder, _input: ()| -> i64 {
            // SAFETY: this worker holds the Running claim on `block` (whose
            // address in the immortal arena never moves), so the write is
            // exclusive.
            unsafe { *block.yielder.get() = yielder as *const TaskYielder };
            let _finish = block.fiber.started();
            // SAFETY: `task_isolated` was written before `S_READY` was published.
            let isolated = unsafe { (*block.tls.get()).task_isolated };
            // Run the pith closure inside `catch_unwind` so unwinding finishes
            // before `teardown_task_block` runs destructors that may park and
            // migrate across workers.
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                if isolated {
                    // SAFETY: Caller transferred ownership of `closure_handle` to
                    // this task until `teardown_task_block` releases it.
                    unsafe { crate::failure::run_isolated_closure(closure_handle) }
                } else {
                    // SAFETY: Caller transferred ownership of `closure_handle` to
                    // this task until `teardown_task_block` releases it.
                    Ok(unsafe { super::scheduler::invoke_closure(closure_handle) })
                }
            }));
            let result = match outcome {
                Ok(Ok(val)) => val,
                Ok(Err(trap)) => {
                    // SAFETY: this worker holds the Running claim on `block`;
                    // `J_DONE | J_TRAPPED` is published later in `finish_task_block`.
                    unsafe { *block.join_trap.get() = Some(Box::new(trap)) };
                    0
                }
                Err(payload) => {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        drop(payload);
                    }));
                    0
                }
            };
            teardown_task_block(block);
            result
        },
    )
}

#[cfg(test)]
fn green_spawn_with(closure_handle: i64, body: impl FnOnce() -> i64 + 'static) -> i64 {
    let stack = take_stack();
    let bounds = StackBounds::of(&stack);
    let coro = build_task_coroutine(stack, body);

    let sched = scheduler();
    if sched.total_spawns.load(AtomicOrdering::Relaxed) < 4 {
        let prev = sched.total_spawns.fetch_add(1, AtomicOrdering::Relaxed);
        if prev == 1 {
            ensure_monitor_started();
        } else if prev == 3 {
            ensure_all_workers(true);
        }
    }

    let id = alloc_id();
    let generation = sched.sync.ensure(id).arm(SendCoroutine(coro), bounds, closure_handle);
    enqueue_fresh(id);
    make_handle(id, generation)
}

/// start a task running the pith closure and return its handle (see
/// `make_handle`). the handle is never 0, matching `os_thread_spawn`.
///
/// defers stack allocation and coroutine setup to the worker that pops the
/// task so each worker reuses its own L1-hot stack in `WorkerCache::stacks`
/// without cross-thread `STACK_POOL` traffic.
///
/// # Safety
/// `closure_handle` must be a valid pith closure handle or 0.
pub(crate) unsafe fn green_spawn(closure_handle: i64) -> i64 {
    if closure_handle == 0 {
        return 0;
    }
    let sched = scheduler();
    if sched.total_spawns.load(AtomicOrdering::Relaxed) < 4 {
        let prev = sched.total_spawns.fetch_add(1, AtomicOrdering::Relaxed);
        if prev == 1 {
            ensure_monitor_started();
        } else if prev == 3 {
            ensure_all_workers(true);
        }
    }

    let isolated = crate::failure::is_isolated();
    let id = alloc_id();
    let generation = sched
        .sync
        .ensure(id)
        .arm_lazy_with_isolation(closure_handle, isolated);
    enqueue_fresh(id);
    make_handle(id, generation)
}

/// green await: return the target task's result, blocking until it completes.
///
/// how it blocks depends on the caller. an os-thread caller (the main thread,
/// or code off the green backend, where `current_task()` is `None`) waits on
/// the block's condvar. a green task must not block its worker, so it adds
/// itself to the join's `awaiters` and parks; the worker is then free to run
/// the very task being awaited, which is what lets a single worker await its
/// own children. `finish_task` wakes both kinds.
///
/// registering happens under the join lock, which `finish_task` also holds to
/// set `done` and drain the list, so the completion either sees the awaiter or
/// has already set `done`. a wake that lands while the awaiter is still
/// `Running` sets the pending flag and is not lost.
///
/// await consumes the handle: the first awaiter to see the result retires the
/// task, and any later await of the same handle returns 0. garbage handles
/// resolve to no task and return 0.
/// Return a non-worker OS thread's cached task ids and coroutine stacks to
/// the shared pools when that thread exits (`PoolHandle::drop`).
pub(crate) fn flush_os_cache(
    ids: &mut Vec<usize>,
    stacks: &mut Vec<corosensei::stack::DefaultStack>,
) {
    if !ids.is_empty() {
        return_ids_to_shared(ids.drain(..));
    }
    return_stacks_to_shared(stacks);
}

/// Short spin before an OS-thread awaiter falls back to `block.joined`, avoiding
/// a condvar/futex round-trip (and vDSO `clock_gettime` on sub-us tasks).
fn spin_claim_done(block: &SyncBlock, expected_gen: u64) -> ClaimOutcome {
    for _ in 0..2 {
        for _ in 0..16 {
            std::hint::spin_loop();
        }
        match block.try_claim_done(expected_gen) {
            ClaimOutcome::Pending => {}
            settled => return settled,
        }
    }
    let deadline = Instant::now() + PARK_SPIN;
    let mut rounds: u32 = 0;
    loop {
        for _ in 0..32 {
            std::hint::spin_loop();
        }
        let state = block.join_state.load(AtomicOrdering::Acquire);
        if (state & (J_GEN_MASK | J_LIVE)) != (expected_gen | J_LIVE) || (state & J_DONE) != 0 {
            match block.try_claim_done(expected_gen) {
                ClaimOutcome::Pending => {}
                settled => return settled,
            }
        }
        rounds = rounds.wrapping_add(1);
        if rounds & 3 == 0 && Instant::now() >= deadline {
            return ClaimOutcome::Pending;
        }
    }
}

/// wait for a green task and take its result, or `None` when there is none to
/// take: an earlier await has it, or the task was detached. if an isolated child
/// task trapped, re-raises its error on the caller via `failure::fail_propagated`.
pub(crate) fn green_await(task_handle: i64) -> Option<i64> {
    match green_await_outcome(task_handle) {
        super::scheduler::AwaitOutcome::Value(v) => Some(v),
        super::scheduler::AwaitOutcome::Unavailable => None,
        super::scheduler::AwaitOutcome::Trapped(trap) => crate::failure::fail_propagated(trap),
    }
}

fn green_await_outcome(task_handle: i64) -> super::scheduler::AwaitOutcome {
    use super::scheduler::AwaitOutcome;

    let Some((id, generation)) = split_handle(task_handle) else {
        return AwaitOutcome::Unavailable;
    };
    let Some(block) = sync_block(id) else {
        return AwaitOutcome::Unavailable;
    };
    let expected_gen = join_gen_bits(generation);
    match block.try_claim_done(expected_gen) {
        ClaimOutcome::Done(result) => {
            free_id(id);
            return AwaitOutcome::Value(result);
        }
        ClaimOutcome::Trapped(trap) => {
            free_id(id);
            return AwaitOutcome::Trapped(*trap);
        }
        ClaimOutcome::Stale => return AwaitOutcome::Unavailable,
        ClaimOutcome::Pending => {}
    }

    let me = current_task();
    if me.is_none() {
        match spin_claim_done(block, expected_gen) {
            ClaimOutcome::Done(result) => {
                free_id(id);
                return AwaitOutcome::Value(result);
            }
            ClaimOutcome::Trapped(trap) => {
                free_id(id);
                return AwaitOutcome::Trapped(*trap);
            }
            ClaimOutcome::Stale => return AwaitOutcome::Unavailable,
            ClaimOutcome::Pending => {}
        }
    }

    let mut waiters = lock_join(&block.join);
    loop {
        match block.claim_or_mark_waiters(expected_gen) {
            ClaimOutcome::Stale => return AwaitOutcome::Unavailable,
            ClaimOutcome::Done(result) => {
                drop(waiters);
                free_id(id);
                return AwaitOutcome::Value(result);
            }
            ClaimOutcome::Trapped(trap) => {
                drop(waiters);
                free_id(id);
                return AwaitOutcome::Trapped(*trap);
            }
            ClaimOutcome::Pending => {}
        }
        match me {
            None => {
                waiters.blocked += 1;
                // the wait is a native window for the cycle collector: an
                // os-thread awaiter reads no heap handle until the condvar
                // hands the join lock back.
                waiters = crate::sync::wait_native(&block.join, &block.joined, waiters);
                waiters.blocked -= 1;
            }
            Some(me) => {
                waiters.awaiters.push(me);
                drop(waiters);
                park_current(me);
                waiters = lock_join(&block.join);
                if block.join_state.load(AtomicOrdering::Acquire) & J_DONE == 0 {
                    if let Some(pos) = waiters.awaiters.iter().rposition(|&w| w == me) {
                        waiters.awaiters.swap_remove(pos);
                    }
                }
            }
        }
    }
}

/// is this green task finished? mirrors the os-thread `pith_task_is_done`.
pub(crate) fn green_is_done(task_handle: i64) -> i64 {
    let Some((id, generation)) = split_handle(task_handle) else {
        return 0;
    };
    let Some(block) = sync_block(id) else {
        return 0;
    };
    let expected = join_gen_bits(generation) | J_LIVE | J_DONE;
    let state = block.join_state.load(AtomicOrdering::Acquire);
    i64::from((state & (J_GEN_MASK | J_LIVE | J_DONE)) == expected)
}

/// detach a green task: a promise that no one will await it, so it is retired
/// the moment it finishes instead of holding its block forever. a fire-and-
/// forget server (`spawn handle_conn(...)` in an accept loop) depends on this.
/// a stale or invalid handle is a no-op.
pub(crate) fn green_detach(task_handle: i64) {
    let Some((id, generation)) = split_handle(task_handle) else {
        return;
    };
    let Some(block) = sync_block(id) else {
        return;
    };
    if block.try_detach(join_gen_bits(generation)) {
        free_id(id);
    }
}

#[cfg(test)]
mod isolation_tests {
    use super::*;
    use std::sync::atomic::AtomicI64;

    /// Arm a lazy task capturing `crate::failure::is_isolated()` from the
    /// caller without calling `enqueue_fresh`, so unit tests can drive
    /// `run_task` deterministically without starting real pool worker threads
    /// that would interfere with fake-worker tests in `green::tests`.
    fn arm_inheriting_for_test(closure: i64) -> (TaskId, i64) {
        let isolated = crate::failure::is_isolated();
        let id = alloc_id();
        let generation = scheduler()
            .sync
            .ensure(id)
            .arm_lazy_with_isolation(closure, isolated);
        (id, make_handle(id, generation))
    }

    extern "C" fn green_cleanup_cb(closure: i64) -> i64 {
        let flag = unsafe { crate::pith_closure_get_env(closure, 0) } as *const AtomicI64;
        unsafe { (*flag).fetch_add(1, AtomicOrdering::SeqCst) };
        0
    }

    extern "C" fn green_child_traps_with_lock_and_cleanup(closure: i64) -> i64 {
        let mu = unsafe { crate::pith_closure_get_env(closure, 0) }
            as *mut crate::concurrency::mutex::PithMutexHandle;
        let flag = unsafe { crate::pith_closure_get_env(closure, 1) };
        assert_eq!(crate::failure::pith_is_isolated(), 1);
        unsafe { crate::concurrency::mutex::pith_mutex_lock(mu) };
        let hook = crate::pith_closure_new(green_cleanup_cb as *const () as usize as i64);
        unsafe {
            crate::pith_closure_set_env(hook, 0, flag);
            let tok = crate::failure::pith_isolate_push_cleanup(hook);
            assert!(tok > 0);
            crate::pith_closure_release(hook);
        }
        crate::failure::fail(String::from("green-child-boom"))
    }

    #[test]
    fn isolated_green_child_trap_reraises_on_await_and_runs_recovery() {
        use crate::concurrency::mutex::{pith_mutex_lock, pith_mutex_new, pith_mutex_unlock};
        use crate::concurrency::sync_handle::pith_sync_release;

        let _guard = tests::PREEMPT_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        set_current_worker(None);

        let mu = pith_mutex_new();
        let cleanup_hits = AtomicI64::new(0);

        extern "C" fn parent(closure: i64) -> i64 {
            let mu_addr = unsafe { crate::pith_closure_get_env(closure, 0) };
            let flag_addr = unsafe { crate::pith_closure_get_env(closure, 1) };
            let child_closure = crate::pith_closure_new(
                green_child_traps_with_lock_and_cleanup as *const () as usize as i64,
            );
            unsafe {
                crate::pith_closure_set_env(child_closure, 0, mu_addr);
                crate::pith_closure_set_env(child_closure, 1, flag_addr);
            }
            let (child_id, child_handle) = arm_inheriting_for_test(child_closure);
            assert_ne!(child_handle, 0);
            run_task(child_id);
            green_await(child_handle).unwrap_or(0)
        }

        let parent_closure = crate::pith_closure_new(parent as *const () as usize as i64);
        unsafe {
            crate::pith_closure_set_env(parent_closure, 0, mu as i64);
            crate::pith_closure_set_env(
                parent_closure,
                1,
                (&cleanup_hits as *const AtomicI64) as i64,
            );
        }
        let err = unsafe { crate::failure::run_isolated_closure(parent_closure) }.unwrap_err();
        unsafe { crate::pith_closure_release(parent_closure) };
        assert_eq!(err.message, "green-child-boom");
        assert_eq!(cleanup_hits.load(AtomicOrdering::SeqCst), 1);

        // Mutex held by the trapped green child must already be unlocked.
        unsafe {
            pith_mutex_lock(mu);
            pith_mutex_unlock(mu);
            pith_sync_release(mu as i64);
        }
    }

    extern "C" fn green_grandchild_traps(_closure: i64) -> i64 {
        assert_eq!(crate::failure::pith_is_isolated(), 1);
        crate::failure::fail(String::from("green-grandchild-boom"))
    }

    extern "C" fn green_middle_awaits_grandchild(_closure: i64) -> i64 {
        assert_eq!(crate::failure::pith_is_isolated(), 1);
        let gc_closure = crate::pith_closure_new(green_grandchild_traps as *const () as usize as i64);
        let (gc_id, gc_handle) = arm_inheriting_for_test(gc_closure);
        assert_ne!(gc_handle, 0);
        run_task(gc_id);
        green_await(gc_handle).unwrap_or(0)
    }

    #[test]
    fn isolated_green_grandchild_inherits_isolation_and_propagates() {
        let _guard = tests::PREEMPT_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        set_current_worker(None);

        extern "C" fn parent(_closure: i64) -> i64 {
            let mid_closure =
                crate::pith_closure_new(green_middle_awaits_grandchild as *const () as usize as i64);
            let (mid_id, mid_handle) = arm_inheriting_for_test(mid_closure);
            assert_ne!(mid_handle, 0);
            run_task(mid_id);
            green_await(mid_handle).unwrap_or(0)
        }

        let parent_closure = crate::pith_closure_new(parent as *const () as usize as i64);
        let err = unsafe { crate::failure::run_isolated_closure(parent_closure) }.unwrap_err();
        unsafe { crate::pith_closure_release(parent_closure) };
        assert_eq!(err.message, "green-grandchild-boom");
    }

    extern "C" fn green_detached_trapper(_closure: i64) -> i64 {
        crate::failure::fail(String::from("green-detached-boom"))
    }

    #[test]
    fn isolated_green_detached_before_and_after_trap_does_not_crash() {
        let _guard = tests::PREEMPT_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        set_current_worker(None);

        // Case 1: detach before running, then child traps and retires cleanly.
        extern "C" fn arm_for_detach(closure: i64) -> i64 {
            let id_out = unsafe { crate::pith_closure_get_env(closure, 0) } as *mut usize;
            let c = crate::pith_closure_new(green_detached_trapper as *const () as usize as i64);
            let (id, handle) = arm_inheriting_for_test(c);
            unsafe { *id_out = id };
            handle
        }

        let mut id1: usize = 0;
        let c1 = crate::pith_closure_new(arm_for_detach as *const () as usize as i64);
        unsafe { crate::pith_closure_set_env(c1, 0, (&mut id1 as *mut usize) as i64) };
        let h1 = unsafe { crate::failure::run_isolated_closure(c1) }.unwrap();
        unsafe { crate::pith_closure_release(c1) };
        green_detach(h1);
        run_task(id1);
        assert_eq!(green_await(h1), None);

        // Case 2: child traps first, then caller detaches afterwards.
        let mut id2: usize = 0;
        let c2 = crate::pith_closure_new(arm_for_detach as *const () as usize as i64);
        unsafe { crate::pith_closure_set_env(c2, 0, (&mut id2 as *mut usize) as i64) };
        let h2 = unsafe { crate::failure::run_isolated_closure(c2) }.unwrap();
        unsafe { crate::pith_closure_release(c2) };
        run_task(id2);
        assert_eq!(green_is_done(h2), 1);
        green_detach(h2);
        assert_eq!(green_await(h2), None);
    }

    extern "C" fn green_reports_isolated(_closure: i64) -> i64 {
        crate::failure::pith_is_isolated()
    }

    #[test]
    fn unisolated_green_child_stays_unisolated() {
        let _guard = tests::PREEMPT_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        set_current_worker(None);

        assert_eq!(crate::failure::pith_is_isolated(), 0);
        let c = crate::pith_closure_new(green_reports_isolated as *const () as usize as i64);
        let (id, h) = arm_inheriting_for_test(c);
        run_task(id);
        assert_eq!(green_await(h), Some(0));
    }

    #[cfg(all(
        not(any(pith_asan, pith_tsan)),
        any(
            all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")),
            all(target_os = "macos", any(target_arch = "x86_64", target_arch = "aarch64"))
        )
    ))]
    #[test]
    fn isolated_green_child_stack_overflow_recovers_repeatedly() {
        let _guard = tests::PREEMPT_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        set_current_worker(None);
        crate::stack_guard::enter_thread();

        #[inline(never)]
        fn burn_stack(depth: usize) -> usize {
            if depth == 0 {
                return 0;
            }
            let mut buf = [0u8; 4096];
            std::hint::black_box(&mut buf);
            let sum = buf[0] as usize + depth;
            std::hint::black_box(burn_stack(sum + 1)) + 1
        }

        extern "C" fn overflow_child(_closure: i64) -> i64 {
            burn_stack(1) as i64
        }

        extern "C" fn parent_body(_closure: i64) -> i64 {
            let child = crate::pith_closure_new(overflow_child as *const () as usize as i64);
            let (child_id, child_handle) = arm_inheriting_for_test(child);
            assert_ne!(child_handle, 0);
            run_task(child_id);
            green_await(child_handle).unwrap_or(0)
        }

        for _ in 0..4 {
            let c = crate::pith_closure_new(parent_body as *const () as usize as i64);
            let err = unsafe { crate::failure::run_isolated_closure(c) }.unwrap_err();
            unsafe { crate::pith_closure_release(c) };
            assert_eq!(err.message, "stack overflow");
        }
    }
}

