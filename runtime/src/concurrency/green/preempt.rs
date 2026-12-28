//! cooperative preemption. a compute-only task that never blocks would
//! otherwise hold its worker forever and starve every other task there. the
//! backend emits a safe-point at every loop back-edge: one load of
//! `PITH_PREEMPT_REQUESTED` and, only when it is nonzero, a call to
//! `pith_green_maybe_yield`. a monitor thread (`monitor_loop`) arms the
//! overrunning worker's `preempt_state` and increments the global doorbell;
//! the worker clears its own state immediately upon yielding or leaving the
//! task, so the doorbell drops back to zero right away instead of staying set
//! for the rest of the 10 ms monitor interval.

use super::*;

/// bit 31 of `PITH_PREEMPT_REQUESTED`, reserved exclusively for the cycle
/// collector's stop-the-world accelerator. keeping it disjoint from the
/// low 31-bit per-worker counter ensures a worker clearing its own preemption
/// request can never drop a pending GC stop, and releasing a GC stop can never
/// clobber an active worker preemption request.
pub(crate) const PREEMPT_GC_STOP_BIT: u32 = 1 << 31;

/// per-worker preemption state transitions:
/// `IDLE` -> `ARMING` -> `ARMED` -> `IDLE`.
///
/// the monitor transitions `IDLE -> ARMING`, increments `PITH_PREEMPT_REQUESTED`,
/// and then publishes `ARMED`. a clear only transitions `ARMED -> IDLE` and
/// decrements `PITH_PREEMPT_REQUESTED`. because the increment strictly happens
/// before `ARMED` is visible, a decrement can never underflow the counter even
/// when the worker and monitor race.
pub(super) const PREEMPT_IDLE: u8 = 0;
const PREEMPT_ARMING: u8 = 1;
pub(super) const PREEMPT_ARMED: u8 = 2;

/// process-global preemption doorbell polled inline at compiled loop back-edges.
/// low 31 bits count workers with `preempt_state == PREEMPT_ARMED`; bit 31 is
/// `PREEMPT_GC_STOP_BIT`. exported unmangled so the cranelift backend can import
/// it as an external data symbol and load a 32-bit word directly from generated
/// code.
///
/// under the os-thread backend the monitor never starts, so the doorbell stays
/// 0 and the inline safe-point branch is never taken. even if it were,
/// `pith_green_maybe_yield` is a no-op off a green task.
#[no_mangle]
pub static PITH_PREEMPT_REQUESTED: AtomicU32 = AtomicU32::new(0);

/// raise the cycle-collector stop-the-world bit in `PITH_PREEMPT_REQUESTED`.
pub(crate) fn set_gc_preempt() {
    PITH_PREEMPT_REQUESTED.fetch_or(PREEMPT_GC_STOP_BIT, AtomicOrdering::SeqCst);
}

/// clear the cycle-collector stop-the-world bit in `PITH_PREEMPT_REQUESTED`.
pub(crate) fn clear_gc_preempt() {
    PITH_PREEMPT_REQUESTED.fetch_and(!PREEMPT_GC_STOP_BIT, AtomicOrdering::SeqCst);
}

/// arm preemption for one overrunning worker. called only by `monitor_loop`.
/// re-checks `running_task` and `resumes` after publishing `PREEMPT_ARMED` so
/// a request that raced a task finish or task switch is immediately undone.
pub(super) fn arm_worker_preempt(worker: &Worker, observed_resumes: u64) {
    if worker
        .preempt_state
        .compare_exchange(
            PREEMPT_IDLE,
            PREEMPT_ARMING,
            AtomicOrdering::AcqRel,
            AtomicOrdering::Relaxed,
        )
        .is_err()
    {
        return;
    }
    PITH_PREEMPT_REQUESTED.fetch_add(1, AtomicOrdering::AcqRel);
    worker
        .preempt_state
        .store(PREEMPT_ARMED, AtomicOrdering::SeqCst);
    if worker.running_task.load(AtomicOrdering::SeqCst) == 0
        || worker.resumes.load(AtomicOrdering::SeqCst) != observed_resumes
    {
        clear_worker_preempt(worker);
    }
}

/// clear a pending preemption request for `worker`, decrementing the global
/// doorbell if this call won the `PREEMPT_ARMED -> PREEMPT_IDLE` transition.
/// on the hot path (`PREEMPT_IDLE`), this is a single relaxed byte load.
#[inline]
pub(super) fn clear_worker_preempt(worker: &Worker) {
    if worker.preempt_state.load(AtomicOrdering::Relaxed) != PREEMPT_ARMED {
        return;
    }
    if worker
        .preempt_state
        .compare_exchange(
            PREEMPT_ARMED,
            PREEMPT_IDLE,
            AtomicOrdering::AcqRel,
            AtomicOrdering::Relaxed,
        )
        .is_ok()
    {
        PITH_PREEMPT_REQUESTED.fetch_sub(1, AtomicOrdering::AcqRel);
    }
}

/// coarse monotonic tick, bumped once per monitor pass (~10 ms). a worker stamps
/// its `running_since` with this value when it resumes a task; the monitor and
/// `pith_green_maybe_yield` compare against it to decide whether a task has
/// overrun. a tick rather than a wall clock keeps the hot resume path to a single
/// relaxed load instead of a clock syscall.
pub(super) static PREEMPT_EPOCH: AtomicU64 = AtomicU64::new(0);

/// how many monitor epochs a task may run before it is asked to yield. a task
/// stamped with epoch `e` counts as overrun once the epoch reaches
/// `e + QUANTUM_EPOCHS`, so with the ~10 ms monitor pass two epochs is a 10-20 ms
/// slice, the same ballpark as go's 10 ms preemption quantum. small enough to
/// keep a compute task from starving its peers, large enough that ordinary
/// cooperative code (which yields far more often) never trips it.
///
/// one epoch would be a 0-10 ms slice: any task that happened to be running
/// when the tick landed counted as overrun, however briefly it had run. on a
/// busy pool some worker is always mid-task at a tick, so the request flag
/// stayed up nearly all the time, every loop back-edge in every task took the
/// slow path, and short tasks such as a server's per-request work were
/// preempted for no reason.
pub(super) const QUANTUM_EPOCHS: u64 = 2;

/// how often the monitor thread wakes to bump the epoch and scan the workers.
pub(super) const MONITOR_INTERVAL: Duration = Duration::from_millis(10);

/// has the task the given worker is running exceeded its quantum as of `now`?
/// factored out so both the monitor and `pith_green_maybe_yield` share one
/// definition of "overrun", and so the epoch arithmetic is unit-testable.
pub(super) fn task_overrun(running_since: u64, now: u64) -> bool {
    now.saturating_sub(running_since) >= QUANTUM_EPOCHS
}

/// safe-point slow path, called from JIT-emitted code at a loop back-edge only
/// when `PITH_PREEMPT_REQUESTED` is nonzero. three cheap gates, in order:
///
/// 1. not inside a green task (os-thread backend, the main thread, between tasks)
///    → return immediately. this is the hard no-op that makes the flag-off and
///    os-thread paths safe even though the check is emitted into all code.
/// 2. inside a green task but this task has not actually outrun its quantum →
///    clear any stale per-worker flag and return.
/// 3. overrun → clear this worker's request immediately (dropping the doorbell
///    to zero if no other worker is overrunning), set `preempt_pending` so
///    `run_task`'s yield arm puts the task on its owner's `deferred` queue,
///    then `park_current` to suspend the coroutine back to the scheduler.
///
/// # Safety
/// must be called only from generated pith code running on a worker thread, the
/// same contract as any other runtime FFI reached from JIT code.
#[no_mangle]
pub extern "C" fn pith_green_maybe_yield() {
    // gate 0: a stop-the-world request from the cycle collector. checked before
    // the task gates so *any* thread frozen at a compiled safe-point parks for
    // the collector, green task or not: the frame it holds is off-CPU for the
    // whole park, never mutated. an accelerator for the worker-loop gate (which
    // alone is sufficient between tasks), not a replacement for it. one relaxed
    // load when the collector flag is off.
    crate::cycle::mutator_gate();

    // profiling: how often a safe-point took the slow path at all, so a run can
    // be asked what preemption actually cost it rather than what it might. only
    // reached when the doorbell is nonzero, and one relaxed load when the perf
    // counters are off.
    if crate::perf_stats_enabled() {
        crate::perf_record1(&crate::PERF_GREEN_PREEMPT_CHECKS, 1);
    }

    // gate 1: are we inside a green task at all?
    let Some(id) = current_task() else {
        return;
    };
    let Some(worker_index) = current_worker() else {
        return;
    };

    // gate 2: has *this* task actually outrun its quantum? read our worker's
    // running_since and compare to the current epoch; a task that just started
    // (or a spurious flag set) clears any stale per-worker flag and returns.
    let worker = &scheduler().workers[worker_index];
    let now = PREEMPT_EPOCH.load(AtomicOrdering::Relaxed);
    let running_since = worker.running_since.load(AtomicOrdering::Relaxed);
    if !task_overrun(running_since, now) {
        clear_worker_preempt(worker);
        return;
    }

    // gate 3: we are overrunning. clear this worker's request immediately so
    // the doorbell drops back to zero as soon as this task yields, rather than
    // keeping every worker on the slow path until the next 10 ms monitor tick.
    clear_worker_preempt(worker);

    // flag ourselves for re-enqueue *before* parking, so run_task's yield path
    // re-enqueues us instead of leaving us parked with no block site to wake us.
    // the distinct preempt flag (not the channel/await wake-pending flag) makes
    // run_task route us onto our owner's lowest-priority `deferred` queue: a
    // preempted compute task must yield to every other ready task on the worker,
    // or it would simply be re-selected and keep monopolizing the worker
    // (`pinned`/woken work is served first). we are the running task, so our word
    // is `Running` and a fetch_or cannot race the yield arm (which only runs
    // after we suspend); preemption registers no waiter, so there is no
    // wake/park race to close here.
    let Some(block) = sync_block(id) else {
        return;
    };
    block.word.fetch_or(S_PREEMPT_PENDING, AtomicOrdering::AcqRel);
    if crate::perf_stats_enabled() {
        crate::perf_record1(&crate::PERF_GREEN_PREEMPTIONS, 1);
    }
    park_current(id);
}

/// start the preemption monitor (sysmon) thread. it starts only here alongside
/// the green workers, so under the os-thread backend it never runs and the
/// worker counter in `PITH_PREEMPT_REQUESTED` stays 0.
pub(super) fn start_monitor() {
    if let Err(err) = crate::threads::start(Some("pith-green-sysmon".into()), monitor_loop) {
        runtime_fatal!("could not start the green preemption monitor: {err}")
    }
}

/// the monitor loop: every `MONITOR_INTERVAL`, bump the epoch and scan every
/// worker. if a worker's running task has outrun its quantum, arm that worker's
/// preemption state (incrementing `PITH_PREEMPT_REQUESTED`); otherwise clear
/// any stale request on that worker. for that it only reads and writes atomics
/// (each worker's `running_task`/`running_since`/`resumes`/`preempt_state` and
/// the doorbell/epoch). a worker stuck in a system call also has its pinned
/// queue emptied, under that queue's lock (`hand_out_pinned`), and its sockets and timers
/// polled.
pub(super) fn monitor_loop() {
    let sched = scheduler();
    let mut calls_seen = vec![0; sched.workers.len()];
    loop {
        std::thread::sleep(MONITOR_INTERVAL);
        // advance time by one tick. workers stamp `running_since` with the epoch
        // as they resume, so a task that spans a tick boundary shows an overrun.
        let now = PREEMPT_EPOCH.fetch_add(1, AtomicOrdering::Relaxed) + 1;

        let active = sched.started_workers.load(AtomicOrdering::Acquire);
        let mut held = 0;
        for (index, calls_seen) in calls_seen[..active].iter_mut().enumerate() {
            let worker = &sched.workers[index];
            // a task inside a system call cannot yield. leave its request until
            // the call returns, or every worker would check for it meanwhile.
            // the tasks behind it can't wait that long.
            if note_slow_call(worker, calls_seen, now) {
                clear_worker_preempt(worker);
                hand_out_pinned(index, active);
                crate::netpoll::poll_ready(index);
                held += 1;
                continue;
            }
            // a running task shows a nonzero id here; 0 means the worker is idle
            // or between tasks, nothing to preempt.
            if worker.running_task.load(AtomicOrdering::Acquire) == 0 {
                clear_worker_preempt(worker);
                continue;
            }
            let observed_resumes = worker.resumes.load(AtomicOrdering::Acquire);
            let running_since = worker.running_since.load(AtomicOrdering::Relaxed);
            if task_overrun(running_since, now) {
                arm_worker_preempt(worker, observed_resumes);
            } else {
                clear_worker_preempt(worker);
            }
        }
        if held == active && held > 0 {
            start_spare_worker(active);
        }
    }
}

