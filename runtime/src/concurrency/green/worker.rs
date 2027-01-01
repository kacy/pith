//! the worker threads: what each one owns, how it finds work, and how it
//! parks when there is none.

use super::*;

/// the park timeout a worker starts from, and the ceiling it backs off to
/// while it keeps finding no work. the minimum is the latency bound that
/// matters: it only covers the sliver where an enqueue's notify races our
/// decision to sleep, and any enqueue that loses that race still wakes us
/// through `wake_worker`. the maximum only bounds how long a worker can
/// sleep through a wake that never arrives. nothing depends on it for
/// correctness, since both the enqueue path and the collector's stop
/// request notify the pool explicitly.
pub(super) const PARK_TIMEOUT_MIN: Duration = Duration::from_millis(1);
pub(super) const PARK_TIMEOUT_MAX: Duration = Duration::from_millis(32);

/// what a worker keeps for itself: free coroutine stacks, free task ids, and
/// its lock-free single-slot wake-affinity task (`runnext`). only the worker's
/// own thread touches it (see `with_own_cache` / `with_worker_cache`), so it
/// needs no lock and no atomics.
#[derive(Default)]
pub(super) struct WorkerCache {
    pub(super) stacks: Vec<corosensei::stack::DefaultStack>,
    pub(super) ids: Vec<TaskId>,
    /// single-slot same-worker wake-affinity task, run before the shared
    /// `pinned` fifo while `affinity_streak < MAX_AFFINITY_STREAK`.
    pub(super) runnext: Option<TaskId>,
    /// consecutive `pop_pinned` calls served from `runnext`, reset whenever
    /// the shared fifo gets a turn or `runnext` is empty.
    pub(super) affinity_streak: u8,
}

impl WorkerCache {
    /// place `id` in this worker's lock-free `runnext` slot, returning any
    /// previous occupant to displace to the back of the shared `pinned` fifo.
    #[inline(always)]
    pub(super) fn push_runnext(&mut self, id: TaskId) -> Option<TaskId> {
        self.runnext.replace(id)
    }

    /// attempt to pop from `runnext` respecting `MAX_AFFINITY_STREAK`.
    ///
    /// - `Ok(Some(id))`: run `id` immediately with zero locks (and zero
    ///   atomics while `affinity_streak < MAX_AFFINITY_STREAK`).
    /// - `Ok(None)`: `runnext` is empty; caller should check the shared fifo.
    /// - `Err(())`: hit `MAX_AFFINITY_STREAK` while `fifo_has_work()` reported
    ///   a waiting task; caller should pop from the shared fifo first, falling
    ///   back to `cache.runnext.take()` if a thief emptied the fifo in the meantime.
    #[inline(always)]
    pub(super) fn try_pop_runnext(
        &mut self,
        fifo_has_work: impl FnOnce() -> bool,
    ) -> Result<Option<TaskId>, ()> {
        if self.runnext.is_some() {
            if self.affinity_streak < MAX_AFFINITY_STREAK {
                self.affinity_streak += 1;
                return Ok(self.runnext.take());
            }
            self.affinity_streak = 0;
            if !fifo_has_work() {
                return Ok(self.runnext.take());
            }
            return Err(());
        }
        self.affinity_streak = 0;
        Ok(None)
    }
}

/// a value that only one thread ever touches. `Sync` so it can sit in the
/// shared `Worker`; the accessor is what keeps other threads out.
#[derive(Default)]
pub(super) struct OwnerOnly<T>(pub(super) UnsafeCell<T>);

// SAFETY: see `with_own_cache` / `with_worker_cache`, the only places the cell is reached.
unsafe impl<T: Send> Sync for OwnerOnly<T> {}

/// run `f` on the calling worker thread's own cache, or return `None` on any
/// other thread. keyed by `CACHE_OWNER`, which only `worker_loop` sets, so a
/// test or probe that poses as a worker with `set_current_worker` uses the
/// shared pools instead of racing the real worker. `f` must not call back in.
pub(super) fn with_own_cache<R>(f: impl FnOnce(&mut WorkerCache) -> R) -> Option<R> {
    let w = cache_owner()?;
    // SAFETY: worker `w`'s cache is reached only from worker `w`'s own thread
    // (the one that set `CACHE_OWNER`), and `f` does not re-enter, so this is
    // the only reference.
    let cache = unsafe { &mut *scheduler().workers[w].cache.0.get() };
    Some(f(cache))
}

/// run `f` on worker `owner`'s cache if and only if the calling thread IS
/// worker `owner` (`cache_owner() == Some(owner)`), else return `None`.
#[inline]
pub(super) fn with_worker_cache<R>(
    owner: usize,
    f: impl FnOnce(&mut WorkerCache) -> R,
) -> Option<R> {
    if cache_owner() != Some(owner) {
        return None;
    }
    // SAFETY: `cache_owner() == Some(owner)` guarantees this thread is worker
    // `owner`'s own OS thread, and `f` does not re-enter.
    let cache = unsafe { &mut *scheduler().workers[owner].cache.0.get() };
    Some(f(cache))
}

/// one worker's run queues, its park spot, and what the monitor reads about
/// it. workers are created once and live for the process.
///
/// aligned so that two workers never share a cache line: peers lock a
/// worker's queues to steal from it, and without the alignment each of those
/// locks evicted the neighbouring worker's queues as well.
#[repr(align(64))]
pub(super) struct Worker {
    /// fresh, never-resumed tasks. stealable by peers because a fresh coroutine
    /// carries no live stack (see the placement note in the module doc).
    pub(super) local: StealQueue,
    /// woken started tasks owned by this worker that were queued via cross-worker
    /// wakes, displaced same-worker wakes, or non-worker threads. this worker
    /// drains it (giving it a turn after `MAX_AFFINITY_STREAK` hits on the
    /// lock-free `WorkerCache::runnext` slot); a peer takes from the fifo only
    /// once this worker has been stuck in one task for a while (`steal_pinned`),
    /// and then becomes the task's owner.
    pub(super) pinned: Mutex<PinnedQueue>,
    /// length of `pinned`'s shared fifo, mirrored with `SeqCst` on enqueue so
    /// `find_work` and `has_any_work` skip locking `pinned` when it is empty.
    pub(super) pinned_total: AtomicUsize,
    /// the length of `pinned`'s fifo, mirrored so an idle peer can pass over a
    /// worker with nothing to steal without taking its lock.
    pub(super) pinned_fifo: AtomicUsize,
    /// preempted started tasks pinned to this worker, drained at the *lowest*
    /// priority (after pinned, local, injector, and stealing). a compute task that
    /// overran its quantum lands here so it yields to every other ready task on the
    /// worker; without this it would sit at the front of `pinned` and simply be
    /// re-selected, right back into the loop that got it preempted. only the
    /// owner drains it; `steal_pinned` never looks here.
    pub(super) deferred: Mutex<VecDeque<TaskId>>,
    /// length of `deferred`, mirrored so `pop_deferred` and `has_any_work`
    /// skip locking `deferred` when it is empty.
    pub(super) deferred_len: AtomicUsize,
    /// free stacks and task ids for this worker's own use (see
    /// `with_own_cache`).
    pub(super) cache: OwnerOnly<WorkerCache>,
    /// whether this worker is currently parked in its poller (`netpoll::
    /// idle_wait`). each worker parks on its own spot, so a wake can target
    /// exactly the worker that is able to run the task. crucially, a *pinned*
    /// wake nudges only the task's owner instead of a pool-wide notify that also
    /// wakes idle peers which have nothing to run. the flag lets `wake_worker`
    /// skip the notify entirely when the target is busy running tasks, the
    /// common case on a hot pipeline. the Dekker pairing is in `park`: it
    /// publishes the flag before its final work re-check, and enqueuers publish
    /// their work before reading the flag, so at least one side always sees the
    /// other. a notify that lands before the wait starts is kept by the poller
    /// (a pending eventfd, or the fallback's flag), so it is never lost.
    pub(super) parked: AtomicBool,
    /// set by `wake_searcher` when it wakes this worker to look for fresh work.
    /// the waker has already counted the worker in `Scheduler::searching`, so
    /// the worker takes over that count when it sees the flag (see
    /// `worker_loop`) instead of adding its own.
    pub(super) search_token: AtomicBool,
    /// the id (`id + 1`, 0 = none) of the task this worker is currently
    /// resuming. written right before `resume` and cleared right after, so the
    /// monitor thread can spot a task that has been on-CPU too long. the monitor
    /// only ever reads this (and `running_since`) via atomics and never touches
    /// a queue or coroutine, so it cannot race the worker over shared structure.
    pub(super) running_task: AtomicUsize,
    /// the epoch (`PREEMPT_EPOCH`) at which this worker began resuming its current
    /// task. the monitor and `pith_green_maybe_yield` compare it against the
    /// current epoch to detect a quantum overrun.
    pub(super) running_since: AtomicU64,
    /// how many tasks this worker has resumed. only the worker writes it; a
    /// peer that sees it stand still knows the worker is inside one long task.
    pub(super) resumes: AtomicU64,
    /// per-worker preemption arming state (`PREEMPT_IDLE`, `PREEMPT_ARMING`,
    /// `PREEMPT_ARMED`). the monitor sets it for this worker alone when its
    /// running task overruns, and the worker clears it immediately upon yield
    /// or task exit so `PITH_PREEMPT_REQUESTED` drops back to zero without
    /// waiting for the next 10 ms monitor tick.
    pub(super) preempt_state: AtomicU8,
    /// odd while the worker is held by a system call (see `hold`). written only
    /// by the worker, once when a hold starts and once when it ends.
    pub(super) calls: AtomicU64,
}

/// debug-only invariant guard for a task pulled from a *stealable* source: a
/// worker's own `local` queue, the global injector, or a peer's `local` on a
/// steal. only fresh, never-resumed tasks travel those queues: a fresh task
/// has no `owner` yet and sits `Ready`. if either were false here, a started
/// task's coroutine would be about to resume from a queue that is not its
/// owner's, outside the claim protocol that hands a suspended coroutine
/// between threads (a wake's Parked -> Ready CAS, see `claim_parked`). cheap,
/// and compiled out in release.
#[cfg(debug_assertions)]
pub(super) fn debug_assert_stealable(id: TaskId) {
    if let Some(block) = sync_block(id) {
        let word = block.word.load(AtomicOrdering::Acquire);
        debug_assert!(
            word_owner(word).is_none(),
            "stole/ran-fresh a task already pinned to a worker (id {id})"
        );
        debug_assert!(
            word & S_STATE_MASK == S_READY,
            "a stealable task must be Ready, never mid-run (id {id})"
        );
    }
}
#[cfg(not(debug_assertions))]
#[inline(always)]
pub(super) fn debug_assert_stealable(_id: TaskId) {}

/// which waiting work goes first on a periodic turn. they alternate because a
/// preempted task usually goes straight back on the deferred queue, so a turn that
/// always preferred that queue would never reach a fresh task behind a cpu hog.
#[derive(Clone, Copy)]
pub(super) enum WaitingTurn {
    Deferred,
    Fresh,
}

/// find the next ready task for worker `index`: its pinned queue first (resume
/// suspended work it owns), then its own local queue, then the injector, then a
/// steal from a random peer's local queue, and only then its deferred queue.
/// with a `WaitingTurn` the deferred queue or the fresh tasks go first instead;
/// the worker loop asks for one every `POLL_EVERY` tasks, alternating which goes
/// first. a preempted task and a task that has never run then wait a bounded
/// number of turns, even on a worker whose pinned queue never empties. returns
/// `None` if the whole pool is momentarily empty.
fn find_work(
    index: usize,
    turn: Option<WaitingTurn>,
    watch: &mut PinWatch,
) -> Option<(TaskId, bool)> {
    let sched = scheduler();

    let waiting = match turn {
        Some(WaitingTurn::Deferred) => pop_deferred(index).or_else(|| pop_fresh(index)),
        Some(WaitingTurn::Fresh) => pop_fresh(index).or_else(|| pop_deferred(index)),
        None => None,
    };
    if let Some(id) = waiting {
        return Some((id, false));
    }

    // pinned first: these are woken tasks this worker must resume itself.
    // check the owner-private lock-free `runnext` slot first, then the shared
    // `pinned` fifo (respecting `MAX_AFFINITY_STREAK`).
    if let Some(id) = pop_pinned(index) {
        return Some((id, true));
    }

    if let Some(id) = pop_fresh(index) {
        return Some((id, false));
    }

    // steal from a started peer. start at a pseudo-random offset so workers do
    // not all hammer worker 0. an empty victim is skipped on its atomic length,
    // so the scan takes a lock only where there is something to take, and a hit
    // takes half the victim's backlog along with it.
    let own = &sched.workers[index].local;
    let active = sched.started_workers.load(AtomicOrdering::Acquire);
    if active > 1 {
        let start = steal_start(active);
        for k in 0..active {
            let victim = (start + k) % active;
            if victim == index {
                continue;
            }
            if let Some(id) = sched.workers[victim].local.steal_half(own) {
                debug_assert_stealable(id);
                return Some((id, false));
            }
        }

        // then a started task waiting behind a peer that is busy with another.
        watch.watching = false;
        for k in 0..active {
            let victim = (start + k) % active;
            if victim != index {
                if let Some(id) = steal_pinned(victim, index, watch) {
                    return Some((id, true));
                }
            }
        }
    } else {
        watch.watching = false;
    }

    // deferred last: only resume a preempted compute task once there is
    // nothing else: no owned woken work, no fresh work anywhere to run or steal.
    // this is what lets the other tasks on this worker make progress before the
    // hog runs again.
    pop_deferred(index).map(|id| (id, false))
}

/// take a woken task owned by worker `index`: its lock-free owner-private
/// `runnext` slot first (bounded by `MAX_AFFINITY_STREAK` when the shared
/// `pinned` fifo has waiters), then its shared `pinned` fifo.
pub(super) fn pop_pinned(index: usize) -> Option<TaskId> {
    let worker = &scheduler().workers[index];
    let mut deferred_runnext = false;

    if let Some(res) = with_worker_cache(index, |cache| {
        cache.try_pop_runnext(|| worker.pinned_total.load(AtomicOrdering::Acquire) != 0)
    }) {
        match res {
            Ok(Some(id)) => return Some(id),
            Ok(None) => {}
            Err(()) => deferred_runnext = true,
        }
    }

    if let Some(id) = pop_pinned_fifo(worker) {
        return Some(id);
    }

    if deferred_runnext {
        return with_worker_cache(index, |cache| cache.runnext.take()).flatten();
    }
    None
}

/// pop the oldest woken task off `worker`'s shared `pinned` fifo.
fn pop_pinned_fifo(worker: &Worker) -> Option<TaskId> {
    if worker.pinned_total.load(AtomicOrdering::Acquire) == 0 {
        return None;
    }
    let mut pinned = crate::sync::lock(&worker.pinned);
    let popped = pinned.pop();
    let len = pinned.total_len();
    worker.pinned_total.store(len, AtomicOrdering::Release);
    worker.pinned_fifo.store(len, AtomicOrdering::Relaxed);
    popped
}

/// take a task that has never run: from this worker's local queue, then the
/// injector.
fn pop_fresh(index: usize) -> Option<TaskId> {
    let sched = scheduler();
    // pop into a local so the queue lock is released before the debug
    // invariant check reads the task's word.
    if let Some(id) = sched.workers[index].local.pop() {
        debug_assert_stealable(id);
        return Some(id);
    }
    // proportional batch from the injector: when fewer than `size`
    // tasks wait (e.g. channel pipelines), this takes exactly 1 task so tasks
    // spread evenly; when a large fan-out sits queued, each worker takes a
    // fair share `remaining / size` into its stealable `local` queue,
    // amortizing the injector lock without starving peers.
    let id = sched
        .injector
        .try_pop_fair_batch(&sched.workers[index].local, sched.size)?;
    debug_assert_stealable(id);
    Some(id)
}

/// how long a peer must stay inside one task before a thief takes a task off
/// its pinned fifo. a peer that resumes anything in this window is getting
/// through its queue, and taking from it would split a pipeline that runs
/// best on one worker.
pub(super) const PIN_STEAL_WAIT: Duration = Duration::from_micros(20);

/// what a worker saw of each peer's pinned fifo the last time it looked: the
/// peer's resume count and when it read it. `steal_pinned` compares against
/// this record instead of spinning on the peer. a thief that spun up to
/// `PIN_STEAL_WAIT` on every busy peer each time it ran out of work kept the
/// idle workers of a loaded server spinning, and cost the http server about a
/// quarter of its throughput. the worker loop owns it as a local, since a
/// thread-local's address may not be held in a frame that resumes tasks.
pub(super) struct PinWatch {
    seen: Vec<(u64, Instant)>,
    /// set when the last `find_work` passed over a busy peer with a non-empty
    /// pinned fifo that it did not take from yet.
    pub(super) watching: bool,
}

impl PinWatch {
    pub(super) fn new() -> PinWatch {
        PinWatch {
            seen: Vec::new(),
            watching: false,
        }
    }
}

/// take the oldest task off `victim`'s pinned fifo and make worker `thief` its
/// owner, if the victim is running a task and has resumed nothing since this
/// thief read its resume count at least `PIN_STEAL_WAIT` ago. the first pass
/// over a busy victim only records the count. the affinity slot is left
/// alone: it holds the other half of a handoff the victim resumes next.
///
/// a task in a pinned queue is `Ready` and held by that queue alone (a waker
/// that reads `Ready` changes nothing), so popping it under the victim's lock
/// gives this thread the only right to rewrite its owner. that is the same
/// hand-over a migrating wake makes in `claim_parked`.
pub(super) fn steal_pinned(victim: usize, thief: usize, watch: &mut PinWatch) -> Option<TaskId> {
    let sched = scheduler();
    let worker = &sched.workers[victim];
    if worker.pinned_fifo.load(AtomicOrdering::Relaxed) == 0
        || worker.running_task.load(AtomicOrdering::Relaxed) == 0
    {
        return None;
    }
    let resumes = worker.resumes.load(AtomicOrdering::Relaxed);
    let now = Instant::now();
    if watch.seen.len() < sched.workers.len() {
        watch.seen.resize(sched.workers.len(), (u64::MAX, now));
    }
    let (seen, since) = watch.seen[victim];
    if seen != resumes {
        watch.seen[victim] = (resumes, now);
        watch.watching = true;
        return None;
    }
    if now.duration_since(since) < PIN_STEAL_WAIT {
        watch.watching = true;
        return None;
    }
    let id = {
        let mut pinned = crate::sync::lock(&worker.pinned);
        let id = pinned.queue.pop_front()?;
        worker
            .pinned_total
            .store(pinned.total_len(), AtomicOrdering::Release);
        worker
            .pinned_fifo
            .store(pinned.queue.len(), AtomicOrdering::Relaxed);
        id
    };
    take_over(id, thief);
    Some(id)
}

/// make worker `to` the owner of a task just popped off a pinned queue.
fn take_over(id: TaskId, to: usize) {
    let Some(block) = sync_block(id) else {
        return;
    };
    let mut word = block.word.load(AtomicOrdering::Acquire);
    while word & S_STATE_MASK == S_READY {
        let next = (word & !S_OWNER_MASK) | owner_bits(to);
        match block.word.compare_exchange_weak(
            word,
            next,
            AtomicOrdering::AcqRel,
            AtomicOrdering::Acquire,
        ) {
            Ok(_) => return,
            Err(current) => word = current,
        }
    }
}

/// share out the tasks waiting on worker `index`, whose system call may never
/// return, among the first `active` workers, leaving out the ones in a call of
/// their own. a peer takes such a task only once it has nothing else to do
/// (`steal_pinned`), and a busy one may never come to that.
pub(super) fn hand_out_pinned(index: usize, active: usize) {
    let sched = scheduler();
    let free: Vec<usize> = (0..active)
        .filter(|&w| w != index && !is_held(&sched.workers[w]))
        .collect();
    for &to in free.iter().cycle() {
        let Some(id) = pop_pinned_fifo(&sched.workers[index]) else {
            return;
        };
        take_over(id, to);
        push_pinned_fifo(to, id);
        wake_worker(to);
    }
}

/// take the oldest preempted task off worker `index`'s deferred queue.
pub(super) fn pop_deferred(index: usize) -> Option<TaskId> {
    let worker = &scheduler().workers[index];
    if worker.deferred_len.load(AtomicOrdering::Acquire) == 0 {
        return None;
    }
    let mut deferred = crate::sync::lock(&worker.deferred);
    let id = deferred.pop_front();
    worker
        .deferred_len
        .store(deferred.len(), AtomicOrdering::Release);
    id
}

/// cheap per-thread rotating start index for steal victim selection. it needs
/// no real randomness, only to keep every worker from probing the same victim
/// first.
pub(super) fn steal_start(n: usize) -> usize {
    thread_local! {
        static COUNTER: Cell<usize> = const { Cell::new(0) };
    }
    COUNTER.with(|c| {
        let v = c.get().wrapping_add(1);
        c.set(v);
        v % n.max(1)
    })
}

/// park an idle worker until work likely exists. it waits in its poller
/// (`netpoll::idle_wait`), so a readiness on one of its sockets, a socket or
/// sleep deadline, or a notify from `wake_worker` ends the wait. the timeout
/// is a backstop, so a missed wakeup costs latency, never a hang.
///
/// the timeout is the caller's: `worker_loop` starts at 1ms and doubles it
/// on each consecutive timed-out park (capped), so a busy pool keeps the
/// tight bound while an idle one stops ticking the clock ~1000 times a
/// second per worker. before the backoff, an idle two-worker process made
/// ~2,000 failing futex calls per second doing nothing. returns whether
/// the wait timed out (true) or was cut short by a notify (false).
pub(super) fn park(index: usize, timeout: Duration) -> bool {
    let sched = scheduler();
    let worker = &sched.workers[index];
    // publish `parked` and increment `parked_workers` BEFORE the final work
    // re-check. an enqueuer publishes its work (`SeqCst`) before reading
    // `parked_workers` / `worker.parked` (`SeqCst`), so either it sees us
    // parked and pays the notify, or our re-check below sees its task and we
    // never sleep.
    worker.parked.store(true, AtomicOrdering::SeqCst);
    sched.parked_workers.fetch_add(1, AtomicOrdering::SeqCst);
    if index < 64 {
        sched
            .parked_mask
            .fetch_or(1u64 << index, AtomicOrdering::Release);
    }
    // one last check: if work appeared or a cycle-GC stop is pending, don't sleep.
    if has_any_work(index) || crate::cycle::stop_requested() {
        if index < 64 {
            sched
                .parked_mask
                .fetch_and(!(1u64 << index), AtomicOrdering::Relaxed);
        }
        sched.parked_workers.fetch_sub(1, AtomicOrdering::SeqCst);
        worker.parked.store(false, AtomicOrdering::SeqCst);
        return false;
    }
    // profiling: mark ourselves parked so a concurrent wake can be attributed as
    // a real futex wake vs one absorbed by a busy pool.
    if stats_on() {
        PARKED_WORKERS.fetch_add(1, AtomicOrdering::Relaxed);
        C_PARKS.fetch_add(1, AtomicOrdering::Relaxed);
    }
    // Mark the idle wait as a native bracket so STW counts this parked worker as
    // stopped immediately even if `wake_pool()` raced past `worker.parked = true`.
    let timed_out = {
        let _native = crate::cycle::native_bracket();
        crate::netpoll::idle_wait(index, timeout)
    };
    if index < 64 {
        sched
            .parked_mask
            .fetch_and(!(1u64 << index), AtomicOrdering::Relaxed);
    }
    sched.parked_workers.fetch_sub(1, AtomicOrdering::SeqCst);
    worker.parked.store(false, AtomicOrdering::SeqCst);
    if stats_on() {
        PARKED_WORKERS.fetch_sub(1, AtomicOrdering::Relaxed);
    }
    timed_out
}

/// how long a worker keeps looking for work before it parks. this is the cost
/// of a *split* pipeline: when the two halves of a request/response pair pin to
/// different workers, each message hands off across threads, and without this
/// the receiving worker parks and must be futex-woken every single time. a
/// two-task ping-pong that lands split measured ~19us per round against ~0.2us
/// colocated, a 90x cliff that a bounded spin closes, because the partner's
/// reply is on its way already.
///
/// it is only paid when the worker found work recently (`idle_timeout` still at
/// its floor). an idle pool spins once on the way down and then backs off, so
/// this does not undo the idle-syscall work: a worker that is genuinely out of
/// work parks as before.
pub(super) const PARK_SPIN: Duration = Duration::from_micros(10);

/// how many tasks a busy worker runs between non-blocking polls of its
/// sockets and serves its deferred and fresh tasks first. go checks its global
/// queue on the same kind of count (61); this only bounds how long a ready
/// socket's task, a preempted one, or one that has never run can wait behind
/// queued work.
pub(super) const POLL_EVERY: u32 = 61;

/// look for work for up to `PARK_SPIN` before parking. probes are spaced by a
/// short pause burst and use relaxed atomic loads (`has_any_work_hint`) so
/// spinning neither pays `SeqCst` barriers nor hammers queue locks on the peer
/// this worker is waiting on; `Instant::now()` is sampled every 256 pauses (4
/// probe rounds) instead of every 64.
pub(super) fn spin_for_work(index: usize, check_stealable: bool) -> bool {
    let deadline = Instant::now() + PARK_SPIN;
    let mut rounds: u32 = 0;
    loop {
        for _ in 0..64 {
            std::hint::spin_loop();
        }
        if has_any_work_hint(index, check_stealable) {
            return true;
        }
        rounds = rounds.wrapping_add(1);
        if rounds & 3 == 0 && Instant::now() >= deadline {
            return false;
        }
    }
}

/// relaxed work-availability hint for `spin_for_work`. correctness of parking
/// does not depend on this; `park()` runs the authoritative `SeqCst` Dekker
/// check via `has_any_work`.
pub(super) fn has_any_work_hint(index: usize, check_stealable: bool) -> bool {
    if with_worker_cache(index, |cache| cache.runnext.is_some()).unwrap_or(false) {
        return true;
    }
    let sched = scheduler();
    let worker = &sched.workers[index];
    if worker.pinned_total.load(AtomicOrdering::Relaxed) != 0 {
        return true;
    }
    if check_stealable && any_stealable_relaxed() {
        return true;
    }
    worker.deferred_len.load(AtomicOrdering::Relaxed) != 0
}

/// is there any work *this* worker could actually take? used in `park()`'s
/// `SeqCst` Dekker handshake to avoid parking on a false-empty; the
/// authoritative pop is still `find_work`, and it must consider the same
/// sources: this worker's own lock-free `runnext` slot, its shared `pinned`
/// and `deferred` queues, its own local queue, the injector, and any peer's
/// *local* (stealable) queue.
///
/// it must NOT count a *peer's pinned* queue. `find_work` can steal from one,
/// but only from a peer stuck in one long task; counting the queue here kept
/// every idle worker spinning beside a busy pipeline instead of parking. on
/// the channel fan-out benchmark that took 20 times the CPU for the same
/// wall time. an idle worker still looks at peers' pinned queues on each
/// pass through `find_work` before it parks.
pub(super) fn has_any_work(index: usize) -> bool {
    if with_worker_cache(index, |cache| cache.runnext.is_some()).unwrap_or(false) {
        return true;
    }
    let sched = scheduler();
    let worker = &sched.workers[index];
    // own pinned first: the woken work this worker must resume itself.
    if worker.pinned_total.load(AtomicOrdering::SeqCst) != 0 {
        return true;
    }
    // the injector and any worker's local queue are stealable (own or a
    // peer's). their atomic lengths answer this without a lock.
    if any_stealable() {
        return true;
    }
    // own deferred (preempted) work is reachable only by this worker, so like the
    // pinned queue it must count here or the worker would park on a task it owns.
    worker.deferred_len.load(AtomicOrdering::SeqCst) != 0
}

/// the worker thread body: take work, run it, park when there is none.
pub(super) fn worker_loop(index: usize, cycle_slot: Option<Arc<crate::cycle::MutatorSlot>>) {
    crate::stack_guard::enter_thread();
    set_current_worker(Some(index));
    CACHE_OWNER.with(|c| c.set(Some(index)));
    // a worker moves reference counts, so it is a mutator the cycle collector
    // must be able to stop. the slot was registered by the spawning thread
    // (see `spawn_worker_thread`); adopting it makes it this thread's own.
    crate::cycle::adopt_mutator_slot(cycle_slot);
    // the park timeout backs off while this worker keeps finding nothing:
    // the tight bound only earns its keep when a wake is imminent, and an
    // idle pool paying it forever is pure syscall noise (measured: ~1,000
    // failing futex waits per second per worker, and the runtime's own
    // futex traffic scaled linearly with worker count on an idle pool).
    // any work at all resets it, so a busy pool never sees the long tail.
    let mut idle_timeout = PARK_TIMEOUT_MIN;
    // whether this worker holds one of the `searching` slots. it takes one
    // when it runs out of work, or inherits one from the `wake_searcher` that
    // woke it, and gives it up when it finds a task or parks.
    let mut searching = false;
    let sched = scheduler();
    let worker = &sched.workers[index];
    let max_searchers = (sched.size / 2).clamp(1, 4);
    let mut since_poll: u32 = 0;
    // set on the same count as the socket poll: the next `find_work` serves
    // one preempted or fresh task ahead of everything else.
    let mut waiting_turn = None;
    let mut last_turn = WaitingTurn::Fresh;
    let mut had_pinned = false;
    let mut watch = PinWatch::new();
    loop {
        if worker.search_token.load(AtomicOrdering::Acquire)
            && worker.search_token.swap(false, AtomicOrdering::SeqCst)
        {
            if searching {
                // already counted: the slot the waker took is one too many.
                sched.searching.fetch_sub(1, AtomicOrdering::SeqCst);
            }
            searching = true;
        }
        match find_work(index, waiting_turn.take(), &mut watch) {
            Some((id, from_pinned)) => {
                idle_timeout = PARK_TIMEOUT_MIN;
                had_pinned = from_pinned;
                if searching {
                    searching = false;
                    stop_searching();
                }
                // between tasks is the worker's stop point: the previous
                // coroutine is off-CPU and the next has not started, so a
                // worker parked here holds no pith frame at all.
                crate::cycle::mutator_gate();
                run_task(id);
                // a worker that always has work never parks, so it never
                // waits in its poller: look at its sockets every so often, or
                // the tasks whose data has arrived would wait behind all of
                // its queued work. the same count gives preempted and fresh
                // tasks a turn, or they would wait for the worker to run dry,
                // which a server under steady load may not do at all. a fresh
                // task is often a new connection's handler, and one left
                // waiting here is a client that connected and hears nothing.
                since_poll += 1;
                if since_poll >= POLL_EVERY {
                    since_poll = 0;
                    last_turn = match last_turn {
                        WaitingTurn::Deferred => WaitingTurn::Fresh,
                        WaitingTurn::Fresh => WaitingTurn::Deferred,
                    };
                    waiting_turn = Some(last_turn);
                    crate::netpoll::poll_ready(index);
                }
            }
            None => {
                // the idle path passes this gate once per park timeout, so an
                // idle worker answers a stop request within that bound. the
                // collector raises the preemption flag and notifies the pool
                // when it wants the world stopped, which cuts a long park
                // short. the bound below is the fallback, not the mechanism.
                crate::cycle::mutator_gate();
                // out of queued work: pick up whatever this worker's sockets
                // have ready before searching or parking.
                since_poll = 0;
                if crate::netpoll::poll_ready(index) {
                    continue;
                }
                // Cap concurrent stealable-queue searchers so many idle cores
                // do not storm `sched.searching` and `injector.head` during
                // short bursts; workers that were running pinned tasks still
                // spin on their own local pinned queue for split-pipeline latency.
                if !searching && sched.searching.load(AtomicOrdering::Relaxed) < max_searchers {
                    searching = true;
                    sched.searching.fetch_add(1, AtomicOrdering::SeqCst);
                }
                if idle_timeout == PARK_TIMEOUT_MIN {
                    if searching {
                        if spin_for_work(index, true) {
                            continue;
                        }
                    } else if had_pinned && spin_for_work(index, false) {
                        continue;
                    }
                }
                if searching {
                    // give the slot up before the last look at the queues, so a
                    // spawn racing with this either sees no searcher and wakes a
                    // worker, or lands before the look below and is seen by it.
                    searching = false;
                    sched.searching.fetch_sub(1, AtomicOrdering::SeqCst);
                    // a task behind a call needs no look when this worker watches a
                    // peer already: it takes another one shortly, below.
                    if any_stealable() || (!watch.watching && any_behind_call()) {
                        continue;
                    }
                }
                had_pinned = false;
                // a peer this worker is watching for a stuck task needs a
                // second look once `PIN_STEAL_WAIT` has passed, so the worker
                // sleeps for that long instead of its backed-off timeout. a
                // worker that waits in epoll rounds it up to a millisecond.
                if watch.watching {
                    idle_timeout = PARK_TIMEOUT_MIN;
                    park(index, PIN_STEAL_WAIT);
                    continue;
                }
                if park(index, idle_timeout) {
                    idle_timeout = (idle_timeout * 2).min(PARK_TIMEOUT_MAX);
                } else {
                    idle_timeout = PARK_TIMEOUT_MIN;
                }
            }
        }
    }
}

#[cfg(test)]
mod loom_tests {
    #[cfg(loom)]
    mod model {
        use super::super::MAX_AFFINITY_STREAK;
        use loom::sync::atomic::{fence, AtomicBool, AtomicUsize, Ordering};
        use loom::sync::{Arc, Condvar, Mutex};
        use loom::thread;
        use std::collections::VecDeque;

        struct ModelWorker {
            pinned: Mutex<VecDeque<usize>>,
            pinned_total: AtomicUsize,
            parked: AtomicBool,
            parked_workers: AtomicUsize,
            searching: AtomicUsize,
            search_token: AtomicBool,
            /// Models netpoll's sticky notify flag (eventfd/fallback): a notify
            /// arriving before `idle_wait` consumes it immediately.
            notify_lock: Mutex<bool>,
            notify_cv: Condvar,
        }

        impl ModelWorker {
            fn new() -> Self {
                Self {
                    pinned: Mutex::new(VecDeque::new()),
                    pinned_total: AtomicUsize::new(0),
                    parked: AtomicBool::new(false),
                    parked_workers: AtomicUsize::new(0),
                    searching: AtomicUsize::new(0),
                    search_token: AtomicBool::new(false),
                    notify_lock: Mutex::new(false),
                    notify_cv: Condvar::new(),
                }
            }

            fn notify(&self) {
                let mut flag = self.notify_lock.lock().unwrap();
                *flag = true;
                self.notify_cv.notify_one();
            }

            fn idle_wait(&self) {
                let mut flag = self.notify_lock.lock().unwrap();
                while !*flag {
                    flag = self.notify_cv.wait(flag).unwrap();
                }
                *flag = false;
            }

            fn wake_worker(&self) {
                // Note: loom 0.7 only enforces the C11 SeqCst total order across
                // distinct atomics via `fence(SeqCst)` (tokio-rs/loom#181); the
                // production code uses paired `SeqCst` stores/loads on `parked`
                // and `pinned_total`.
                fence(Ordering::SeqCst);
                if !self.parked.load(Ordering::SeqCst) {
                    return;
                }
                self.notify();
            }

            /// Cross-worker `enqueue_woken`: pushes to shared `pinned` FIFO with
            /// `SeqCst` length publication, then `wake_worker`.
            fn cross_enqueue(&self, id: usize) {
                {
                    let mut q = self.pinned.lock().unwrap();
                    q.push_back(id);
                    self.pinned_total.store(q.len(), Ordering::SeqCst);
                }
                self.wake_worker();
            }

            fn pop_fifo(&self) -> Option<usize> {
                if self.pinned_total.load(Ordering::Acquire) == 0 {
                    return None;
                }
                let mut q = self.pinned.lock().unwrap();
                let id = q.pop_front();
                self.pinned_total.store(q.len(), Ordering::Release);
                id
            }

            /// Models `park()`'s Dekker check with owner-private `runnext` + shared
            /// `pinned_total` (`SeqCst`).
            fn park_if_empty(&self, runnext: &Option<usize>) {
                self.parked.store(true, Ordering::SeqCst);
                self.parked_workers.fetch_add(1, Ordering::SeqCst);
                fence(Ordering::SeqCst);
                if runnext.is_some() || self.pinned_total.load(Ordering::SeqCst) != 0 {
                    self.parked_workers.fetch_sub(1, Ordering::SeqCst);
                    self.parked.store(false, Ordering::SeqCst);
                    return;
                }
                self.idle_wait();
                self.parked_workers.fetch_sub(1, Ordering::SeqCst);
                self.parked.store(false, Ordering::SeqCst);
            }

            /// Models `wake_searcher()` targeting this single worker.
            fn wake_searcher(&self) {
                fence(Ordering::SeqCst);
                if self.parked_workers.load(Ordering::SeqCst) == 0
                    || self.searching.load(Ordering::SeqCst) != 0
                {
                    return;
                }
                if self
                    .searching
                    .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    return;
                }
                if !self.parked.load(Ordering::SeqCst) {
                    self.searching.fetch_sub(1, Ordering::SeqCst);
                    return;
                }
                if self.search_token.swap(true, Ordering::SeqCst) {
                    self.searching.fetch_sub(1, Ordering::SeqCst);
                    return;
                }
                self.wake_worker();
            }
        }

        #[test]
        fn loom_worker_runnext_and_cross_pinned_dekker_no_lost_wake() {
            loom::model(|| {
                let w = Arc::new(ModelWorker::new());
                let w_peer = Arc::clone(&w);
                let peer = thread::spawn(move || {
                    w_peer.cross_enqueue(2);
                });

                // Owner worker has a self-woken task in private `runnext` (no lock,
                // no `wake_worker`), drains both task 1 (self) and task 2 (peer).
                let mut runnext: Option<usize> = Some(1);
                let mut streak: u8 = 0;
                let mut seen = 0u8;
                while seen != 0b11 {
                    let mut deferred_runnext = false;
                    let popped = if runnext.is_some() {
                        if streak < MAX_AFFINITY_STREAK {
                            streak += 1;
                            runnext.take()
                        } else {
                            streak = 0;
                            if w.pinned_total.load(Ordering::Acquire) == 0 {
                                runnext.take()
                            } else {
                                deferred_runnext = true;
                                None
                            }
                        }
                    } else {
                        streak = 0;
                        None
                    };
                    let task = popped
                        .or_else(|| w.pop_fifo())
                        .or_else(|| if deferred_runnext { runnext.take() } else { None });
                    if let Some(id) = task {
                        seen |= 1 << (id - 1);
                    } else {
                        w.park_if_empty(&runnext);
                    }
                }
                peer.join().unwrap();
                assert_eq!(seen, 0b11);
            });
        }

        #[test]
        fn loom_worker_search_token_acquire_guard_releases_slot() {
            loom::model(|| {
                let w = Arc::new(ModelWorker::new());
                let w_spawner = Arc::clone(&w);
                let spawner = thread::spawn(move || {
                    w_spawner.cross_enqueue(1);
                    w_spawner.wake_searcher();
                });

                let mut searching = false;
                let mut got_task = false;
                while !got_task {
                    if w.search_token.load(Ordering::Acquire)
                        && w.search_token.swap(false, Ordering::SeqCst)
                    {
                        if searching {
                            w.searching.fetch_sub(1, Ordering::SeqCst);
                        }
                        searching = true;
                    }
                    if let Some(id) = w.pop_fifo() {
                        assert_eq!(id, 1);
                        if searching {
                            searching = false;
                            w.searching.fetch_sub(1, Ordering::SeqCst);
                        }
                        got_task = true;
                    } else {
                        if !searching {
                            w.searching.fetch_add(1, Ordering::SeqCst);
                        }
                        searching = false;
                        w.searching.fetch_sub(1, Ordering::SeqCst);
                        w.park_if_empty(&None);
                    }
                }
                spawner.join().unwrap();
                // After spawner completes, consume any token that raced past the
                // last loop iteration before task pickup (in real `worker_loop`
                // the next iteration consumes it).
                if w.search_token.load(Ordering::Acquire)
                    && w.search_token.swap(false, Ordering::SeqCst)
                {
                    w.searching.fetch_sub(1, Ordering::SeqCst);
                }
                assert_eq!(w.searching.load(Ordering::SeqCst), 0);
            });
        }
    }
}

