//! parking a task, waking it, and putting tasks on run queues.

use super::*;

/// suspend the green task `id` back to its worker. must be called only from
/// inside that task (every caller has just gone through a `current_task()`
/// check, and passes the id it got from it), and only *after* releasing its
/// block-site lock: `suspend` returns control to the worker, which may run
/// other pith code that takes the same lock.
///
/// returns when the task is resumed by a later `wake`.
///
/// the id is a parameter rather than a thread-local read because several call
/// sites park inside a loop, and a compiler may hoist a thread-local read out
/// of a loop: a later iteration would then suspend through a value read on the
/// thread an earlier iteration ran on. the id means the same thing on every
/// thread, and the yielder is read from the task's own block, so this path
/// holds no thread-derived value at all (see the accessor notes above
/// `current_task`).
pub(crate) fn park_current(id: TaskId) {
    // SAFETY: the caller is running inside task `id`, which means this worker
    // holds the Running claim on its block (see the claim protocol on
    // `SyncBlock`), so reading the cell is exclusive. the pointer was published
    // by the coroutine body on its first resume and names the `Yielder` living
    // on that coroutine's own stack, which is the stack we are executing on.
    let block = sync_block(id);
    let yielder = match block {
        Some(block) => unsafe { *block.yielder.get() },
        None => ptr::null(),
    };
    // unreachable: a task cannot reach a block site before its body has run and
    // published the yielder. panic rather than dereference null: `run_task`
    // catches it, marks the task done and keeps the worker alive, where a null
    // deref would take the process with it.
    assert!(
        !yielder.is_null(),
        "park_current on a task with no running coroutine (id {id})"
    );
    // SAFETY: as above. the `Yielder` is valid for as long as this coroutine is
    // on-CPU, which is exactly the window in which pith code can reach this
    // call. the suspend is a stack switch back to the worker; nothing retains
    // the pointer across it.
    let fiber = block.map(|block| &block.fiber);
    if let Some(fiber) = fiber {
        fiber.suspend();
    }
    unsafe { &*yielder }.suspend(());
    if let Some(fiber) = fiber {
        fiber.resumed();
    }
}

/// record the running coroutine's `Yielder` in its own sync block, so
/// `park_current` can find it later. called once, at the top of a task body on
/// its first resume, before the task can possibly reach a block site.
///
/// this is a task-entry read of `CURRENT_TASK`, which is the one place the
/// `CURRENT_*` cells may be consulted: `run_task` has just installed them and
/// no suspension has happened yet.
///
/// the body keeps the returned guard alive to its end, which tells the
/// sanitizers the task is leaving its stack (see `fiber`).
pub(super) fn publish_yielder(yielder: *const TaskYielder) -> FinishGuard {
    let Some(id) = current_task() else {
        return FinishGuard(None);
    };
    let Some(block) = sync_block(id) else {
        return FinishGuard(None);
    };
    // SAFETY: this worker holds the Running claim on the block for the whole
    // resume (see the claim protocol on `SyncBlock`), so the write is
    // exclusive. the yield arm of `run_task` releases it to the next
    // claimant through the transition CAS.
    unsafe { *block.yielder.get() = yielder }
    block.fiber.started()
}

/// wake a parked green task: move it back onto its owner worker's queue so it
/// resumes and re-checks the condition it blocked on. block sites call it
/// while holding their own lock (a channel send/recv/close, a mutex unlock, a
/// task finishing); it takes no scheduler lock itself beyond the owner's queue
/// mutex (the state flip is a CAS on the task's scheduling word), so the
/// nesting stays block-site -> queue. safe to call for a task in any state: it
/// acts only when the task is actually parked, and defers via the wake-pending
/// flag if the task is still mid-suspend, so a wake is never lost and never
/// double-enqueued.
pub(crate) fn wake(id: TaskId) {
    wake_placed(id, true);
}

/// `wake`, leaving the task on its owner. for a waker that has no reason to work
/// with the task it wakes, as when a mutex unlock wakes a task that only wants the
/// lock. moving that task to the unlocker's worker gains no shared work, and each
/// contended lock then gathers its users onto fewer workers while the rest idle.
pub(crate) fn wake_in_place(id: TaskId) {
    wake_placed(id, false);
}

fn wake_placed(id: TaskId, may_move: bool) {
    let Some(block) = sync_block(id) else {
        return;
    };
    let Some(owner) = claim_parked(block, may_move) else {
        return;
    };
    // a parked task always ran, so `owner` is set; fall back to the injector
    // only defensively.
    match owner {
        Some(w) => enqueue_woken(w, id),
        None => enqueue_fresh(id),
    }
}

/// the Parked -> Ready claim both wake paths make, deciding in the same CAS
/// which worker will resume the task. returns the worker to enqueue it on
/// (`Some(None)` only in the defensive never-pinned case), or `None` when the
/// task was not parked: still `Running` (the pending flag is set so the yield
/// arm re-enqueues it), already `Ready`, or `Done`.
///
/// with migration on (the default, read once into the scheduler) and `may_move`
/// set, a worker that wakes a task pinned to a different worker takes it: the
/// owner bits are rewritten in the claiming CAS, so from the moment the task
/// is `Ready` every reader of the word (the enqueue below, the resume that
/// follows, the next wake) agrees on the new home. a pair of tasks that talk
/// to each other converge onto one worker after the first exchange, and stay
/// there: a wake from the same worker moves nothing. a waker that is not a
/// worker (`main`, a blocking-pool thread) has nowhere to take the task and
/// leaves the owner alone. with `PITH_GREEN_MIGRATE=0` the task always goes
/// back to its owner.
///
/// this is only sound because nothing on the resumable path derives a value
/// from the thread the task parked on. see the accessor block above
/// `current_task`, and the placement section of the module doc.
#[inline]
pub(super) fn claim_parked(block: &SyncBlock, may_move: bool) -> Option<Option<usize>> {
    let sched = scheduler();
    let home_for = |owner: Option<usize>| {
        if sched.migrate && may_move {
            match (owner, current_worker()) {
                (Some(o), Some(w)) if w != o => Some(w),
                _ => owner,
            }
        } else {
            owner
        }
    };
    let mut word = block.word.load(AtomicOrdering::Acquire);
    loop {
        let (next, claimed) = match wake_step(word, home_for) {
            WakeStep::Claim(next, home) => (next, Some(home)),
            WakeStep::Pend(next) => (next, None),
            WakeStep::Skip => return None,
        };
        match block.word.compare_exchange_weak(
            word,
            next,
            AtomicOrdering::AcqRel,
            AtomicOrdering::Acquire,
        ) {
            Ok(_) => {
                if let Some(home) = claimed {
                    if sched.wake_stats {
                        note_wake(word_owner(word), home);
                    }
                }
                return claimed;
            }
            Err(current) => word = current,
        }
    }
}

/// what a wake does to a task whose word reads `word`.
#[cfg_attr(all(test, loom), derive(Debug))]
pub(crate) enum WakeStep {
    /// parked with its coroutine put back: claim it (CAS to the word given)
    /// and enqueue it on the worker given, its home from then on.
    Claim(u64, Option<usize>),
    /// still resuming or suspending: it has not yet recorded itself as
    /// Parked, so set the pending flag (CAS to the word given); the yield
    /// arm in `run_task` will see it and re-enqueue instead of parking.
    Pend(u64),
    /// already queued to re-check, or finished: nothing to do.
    Skip,
}

/// the transition a wake makes on `word`. `home_for` maps a parked task's
/// owner to the worker that should take it (see `claim_parked`). pure, so the
/// loom model of the park/wake word runs this same decision.
#[inline]
pub(crate) fn wake_step(word: u64, home_for: impl FnOnce(Option<usize>) -> Option<usize>) -> WakeStep {
    match word & S_STATE_MASK {
        S_PARKED => {
            let home = home_for(word_owner(word));
            WakeStep::Claim(home.map_or(S_READY, |w| owner_bits(w) | S_READY), home)
        }
        S_RUNNING => WakeStep::Pend(word | S_WAKE_PENDING),
        _ => WakeStep::Skip,
    }
}

/// wake a parked green task and, if it is truly parked, run `fetch` and hand it
/// the result: a channel send that wakes a parked receiver dequeues on the
/// receiver's behalf, so the receiver resumes with the value in hand instead of
/// re-locking the channel and re-trying the ring. this is go-style direct
/// handoff, but the ring stays the ordering source so fifo holds. `fetch` runs only
/// after the task is claimed (the Parked -> Ready CAS), which is what makes
/// handing over safe: a task that is still `Running` might complete its own
/// attempt, so it gets a plain pending-flag wake and the value stays in the
/// ring. a `fetch` that comes back empty (a racing consumer drained the ring)
/// still wakes the task valueless; it re-checks and re-parks, the usual
/// tolerance.
pub(crate) fn wake_with<F: FnOnce() -> Option<i64>>(id: TaskId, fetch: F) {
    let Some(block) = sync_block(id) else {
        return;
    };
    let Some(owner) = claim_parked(block, true) else {
        return;
    };
    // the claim above made this thread the only one touching the handoff cell
    // until the task is enqueued (below) and resumed: a Parked task is in no
    // queue, and every other waker now reads Ready and no-ops. see the field
    // doc on `SyncBlock::handoff` for the publication argument.
    let value = fetch();
    // SAFETY: exclusive by the claim, as documented on the field.
    unsafe { *block.handoff.get() = value };
    match owner {
        Some(w) => enqueue_woken(w, id),
        None => enqueue_fresh(id),
    }
}

/// take (and clear) the value a waker handed to task `id`, if any. the first
/// thing a resumed channel block site checks.
///
/// the id is a parameter for the same reason `park_current` takes one: the one
/// caller reads it *before* parking and passes it back in afterwards, so the
/// resumed path never re-derives its identity from a thread-local.
pub(crate) fn take_handoff(id: TaskId) -> Option<i64> {
    let block = sync_block(id)?;
    // SAFETY: only the running task itself reads its handoff cell, and a
    // claiming waker only writes it while the task is Parked. the state
    // machine keeps the two disjoint (see `SyncBlock::handoff`).
    unsafe { (*block.handoff.get()).take() }
}

/// push a *fresh* (never-resumed) task onto a stealable queue and wake one idle
/// worker. spawns from a worker go to that worker's local queue (cache-friendly,
/// keeps a task's children near it); spawns from elsewhere go to the injector.
/// only fresh tasks travel this path, so anything a peer steals from a `local`
/// queue is stack-empty and safe to move across threads.
pub(super) fn enqueue_fresh(id: TaskId) {
    let sched = scheduler();
    match current_worker() {
        Some(i) => sched.workers[i].local.push(id),
        None => sched.injector.push(id),
    }
    note_notify();
    wake_searcher();
}

/// make sure some worker is looking for the fresh work just queued. if a worker
/// is already searching it will find the task, so nothing is woken; otherwise
/// one parked worker is woken, already counted as a searcher.
///
/// claiming the single search slot with a CAS is what keeps a burst of spawns
/// from waking the whole pool, where all but one woken worker would find
/// nothing and park again. `stop_searching` passes the slot on when the burst
/// is bigger than one worker can take.
///
/// the pusher stores its task before it reads `searching` here, and a searcher
/// that gives up decrements `searching` before its last look at the queues
/// (`worker_loop`), so one side always sees the other.
pub(super) fn wake_searcher() {
    let sched = scheduler();
    let n = sched.workers.len();
    // Fast-path read-only checks before taking a locked CAS on `searching`:
    // - If all configured workers are already started, we only need to wake a
    //   parked worker when `parked_workers > 0` and no searcher is active.
    // - If fewer than `n` workers have started AND none are parked, allow the
    //   pool to scale up by starting another worker on demand even while an
    //   earlier newly-spawned worker is still booting (otherwise a burst of K
    //   spawns from `main` can all be drained and parked on worker 0 before
    //   worker 1 finishes thread creation).
    let parked = sched.parked_workers.load(AtomicOrdering::SeqCst);
    let started = sched.started_workers.load(AtomicOrdering::SeqCst);
    if parked == 0 && started >= n {
        return;
    }
    if parked > 0 {
        if sched.searching.load(AtomicOrdering::SeqCst) != 0 {
            return;
        }
        if sched
            .searching
            .compare_exchange(0, 1, AtomicOrdering::SeqCst, AtomicOrdering::SeqCst)
            .is_err()
        {
            return;
        }
        let started_now = sched.started_workers.load(AtomicOrdering::SeqCst);
        if started_now > 0 {
            let start = steal_start(started_now);
            for k in 0..started_now {
                let i = (start + k) % started_now;
                let worker = &sched.workers[i];
                if !worker.parked.load(AtomicOrdering::SeqCst) {
                    continue;
                }
                // a token left on a worker by an earlier wake that it has not consumed
                // yet means that worker already holds a search slot; try another.
                if worker.search_token.swap(true, AtomicOrdering::SeqCst) {
                    continue;
                }
                wake_worker(i);
                return;
            }
        }
        // All parked workers woke up concurrently; fall through to scale up if
        // spare capacity remains, otherwise release our search slot.
        let mut cur = sched.started_workers.load(AtomicOrdering::SeqCst);
        while cur < n {
            match sched.started_workers.compare_exchange_weak(
                cur,
                cur + 1,
                AtomicOrdering::SeqCst,
                AtomicOrdering::SeqCst,
            ) {
                Ok(index) => {
                    sched.workers[index]
                        .search_token
                        .store(true, AtomicOrdering::SeqCst);
                    super::spawn_worker_thread(index);
                    return;
                }
                Err(observed) => cur = observed,
            }
        }
        sched.searching.fetch_sub(1, AtomicOrdering::SeqCst);
        return;
    }

    // No worker is parked and `started < n`: claim the next worker index, pair
    // it with a search slot, and start its OS thread.
    let mut cur = started;
    while cur < n {
        match sched.started_workers.compare_exchange_weak(
            cur,
            cur + 1,
            AtomicOrdering::SeqCst,
            AtomicOrdering::SeqCst,
        ) {
            Ok(index) => {
                sched.searching.fetch_add(1, AtomicOrdering::SeqCst);
                sched.workers[index]
                    .search_token
                    .store(true, AtomicOrdering::SeqCst);
                super::spawn_worker_thread(index);
                return;
            }
            Err(observed) => cur = observed,
        }
    }
}

/// a searcher found a task. drop its search slot, and if it was the last
/// searcher and there is still something to search for, wake another worker to
/// do so. that hand-off is how a large fan-out spreads across the pool.
pub(super) fn stop_searching() {
    let sched = scheduler();
    if sched.searching.fetch_sub(1, AtomicOrdering::SeqCst) == 1 && (any_stealable() || any_behind_call()) {
        wake_searcher();
    }
}

/// is a woken task waiting for a worker that a system call holds?
///
/// `enqueue_woken` asks for a searcher then, but gets none while another worker
/// searches. that one may have looked at the held worker already, or may find
/// other work first, so it asks this before it stops. it gives up its slot
/// before the look, and the waker raises `behind_call` before it reads
/// `searching`, so one side always sees the other.
///
/// the flag keeps the common case to one load. it is lowered before the workers
/// are looked at, so one raised meanwhile stays up, and it goes back up for as
/// long as a task is waiting.
pub(super) fn any_behind_call() -> bool {
    let sched = scheduler();
    if !sched.behind_call.load(AtomicOrdering::SeqCst)
        || !sched.behind_call.swap(false, AtomicOrdering::SeqCst)
    {
        return false;
    }
    let waiting = sched
        .workers
        .iter()
        .any(|w| is_held(w) && w.pinned_total.load(AtomicOrdering::SeqCst) != 0);
    if waiting {
        sched.behind_call.store(true, AtomicOrdering::SeqCst);
    }
    waiting
}

/// is there fresh work in the injector or in any started worker's local queue?
/// reads only the queues' atomic lengths.
pub(super) fn any_stealable() -> bool {
    let sched = scheduler();
    if !sched.injector.is_empty_seqcst() {
        return true;
    }
    let active = sched.started_workers.load(AtomicOrdering::SeqCst);
    sched.workers[..active]
        .iter()
        .any(|w| !w.local.is_empty_seqcst())
}

/// relaxed hint counterpart to `any_stealable`, used only by `spin_for_work`
/// before parking. never used for Dekker park/searcher handshakes.
pub(super) fn any_stealable_relaxed() -> bool {
    let sched = scheduler();
    if !sched.injector.is_empty_relaxed() {
        return true;
    }
    let active = sched.started_workers.load(AtomicOrdering::Relaxed);
    sched.workers[..active]
        .iter()
        .any(|w| !w.local.is_empty_relaxed())
}

/// push a woken task onto worker `owner`'s shared `pinned` FIFO and publish
/// its updated lengths (`SeqCst` for `pinned_total`, pairing with `park()`'s
/// `has_any_work`).
pub(super) fn push_pinned_fifo(owner: usize, id: TaskId) {
    let worker = &scheduler().workers[owner];
    let mut pinned = match worker.pinned.try_lock() {
        Ok(g) => g,
        Err(_) => {
            if stats_on() {
                C_PINNED.fetch_add(1, AtomicOrdering::Relaxed);
            }
            crate::sync::lock(&worker.pinned)
        }
    };
    pinned.push(id);
    let len = pinned.total_len();
    worker.pinned_total.store(len, AtomicOrdering::SeqCst);
    worker.pinned_fifo.store(len, AtomicOrdering::Relaxed);
}

/// re-enqueue a *woken started* task onto its owner worker's pinned queue and
/// wake the pool. this is the only path a task that has already resumed takes
/// back into scheduling, and it always targets the owner recorded in the
/// task's word: the worker that first ran it, or a worker that has since
/// taken it over (a migrating wake in `claim_parked`, or `steal_pinned`).
pub(super) fn enqueue_woken(owner: usize, id: TaskId) {
    // wake affinity fast path: when the waker is the owner worker itself (with
    // its real `CACHE_OWNER` set), place `id` directly into its lock-free
    // owner-private `runnext` slot. the woken task is usually the other half
    // of a handoff the current task just completed, so running it next keeps
    // its data cache-hot with zero locks and zero atomics. a second same-worker
    // wake while `runnext` is occupied displaces the previous task to the back
    // of the shared `pinned` FIFO. because the calling thread IS worker `owner`
    // and is actively running, `wake_worker(owner)` is unnecessary — the worker
    // will drain `runnext` before it can ever park.
    if let Some(displaced) = with_worker_cache(owner, |cache| cache.push_runnext(id)) {
        if let Some(prev) = displaced {
            push_pinned_fifo(owner, prev);
        }
        return;
    }

    // cross-worker wake, non-worker wake, or test thread posing as a worker
    // without `CACHE_OWNER`: enqueue onto the owner's shared `pinned` FIFO.
    push_pinned_fifo(owner, id);
    // an owner held by a system call cannot run the task until the call
    // returns, so have a peer look for it.
    if is_held(&scheduler().workers[owner]) {
        scheduler().behind_call.store(true, AtomicOrdering::SeqCst);
        wake_searcher();
    }
    // nudge only the owner. a peer steals from a pinned queue only once the
    // owner has been stuck in one task, so waking a peer here would mostly
    // find nothing to take, and a pipeline whose tasks share one worker leaves
    // the others parked. if the owner is busy the notify is a cheap no-op.
    note_notify();
    wake_worker(owner);
}

/// re-enqueue a *preempted* started task onto its owner worker's `deferred`
/// queue, the lowest-priority spot. like `enqueue_woken` it targets the owner
/// and nudges only the owner; no peer ever takes from a deferred queue. the
/// difference is priority: `find_work` drains this queue last (or on the
/// periodic deferred turn), so a preempted compute task cannot crowd out other
/// ready work. that is what makes preemption relieve starvation rather than
/// re-select the same hog.
pub(super) fn enqueue_preempted(owner: usize, id: TaskId) {
    let sched = scheduler();
    {
        let worker = &sched.workers[owner];
        let mut deferred = crate::sync::lock(&worker.deferred);
        deferred.push_back(id);
        worker
            .deferred_len
            .store(deferred.len(), AtomicOrdering::SeqCst);
    }
    note_notify();
    wake_worker(owner);
}

/// nudge one worker's park spot, its poller. a worker that is not parked needs
/// nothing: it re-runs find_work on its own.
pub(super) fn wake_worker(index: usize) {
    let worker = &scheduler().workers[index];
    // `parked` is published before park's final work re-check, and our caller
    // enqueued before this load, so a worker mid-park either sees the task or
    // is visible here.
    if !worker.parked.load(AtomicOrdering::SeqCst) {
        return;
    }
    crate::netpoll::notify(index);
}

/// nudge every worker. only the cycle collector's stop-the-world uses it, since
/// that needs every parked worker to reach its gate. fresh work wakes a single
/// searcher instead (`wake_searcher`).
pub(crate) fn wake_pool() {
    let sched = scheduler();
    let active = sched.started_workers.load(AtomicOrdering::Acquire);
    for i in 0..active {
        wake_worker(i);
    }
}

