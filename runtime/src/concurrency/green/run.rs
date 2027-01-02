//! resuming a task, and recording its completion.

use super::*;

/// how `run_task` re-enqueues a task that just suspended, carrying the task's
/// owner worker. `Woken` and `Preempted` differ only in queue priority (see the
/// `Yield` arm of `run_task`); `None` means the task parked and its block site
/// owns waking it.
#[cfg_attr(all(test, loom), derive(Debug, PartialEq))]
pub(crate) enum Requeue {
    Woken(Option<usize>),
    Preempted(Option<usize>),
    None,
}

/// the word a just-suspended task moves to, and how it is re-enqueued. the
/// word must read `Running`:
///   - the preempt flag: overran its quantum -> `deferred` (lowest priority),
///     so it yields to every other ready task on the worker.
///   - the wake flag: a block-site wake landed while we were still Running
///     (the wake/park race) -> `pinned`, resume promptly.
///   - neither: a plain block -> Parked; the block site re-enqueues us.
///
/// pure, so the loom model of the park/wake word runs this same decision.
pub(crate) fn after_yield(word: u64) -> (u64, Requeue) {
    let ready = (word & S_OWNER_MASK) | S_READY;
    if word & S_PREEMPT_PENDING != 0 {
        (ready, Requeue::Preempted(word_owner(word)))
    } else if word & S_WAKE_PENDING != 0 {
        (ready, Requeue::Woken(word_owner(word)))
    } else {
        ((word & S_OWNER_MASK) | S_PARKED, Requeue::None)
    }
}

/// Take all initialized TLS entries from `tls` if any exist, skipping the
/// `take_values()` vector/iterator work when the task never touched any
/// `threadlocal` global while still resetting `isolation` and `last_backtrace`
/// so block reuse always starts clean.
#[inline(always)]
fn take_tls_if_nonempty(tls: &mut TlsMap) -> Vec<(i64, u8)> {
    if !tls.is_empty() {
        return tls.take_values();
    }
    if tls.isolation != 0 {
        tls.isolation = 0;
    }
    if tls.task_isolated {
        tls.task_isolated = false;
    }
    if !tls.last_backtrace.is_empty() {
        tls.last_backtrace.clear();
    }
    Vec::new()
}

/// release the task's owned closure and drain its per-task `TlsMap` while still
/// running on the task's own coroutine stack (`current_task() == Some(id)`,
/// `ACTIVE_TLS` pointing at `block.tls`, `worker.running_task != 0`).
///
/// running teardown here rather than on the worker OS thread in `finish_task`
/// means:
/// - a `Drop` that blocks on a channel, mutex, await, sleep, or socket I/O
///   parks this green task cleanly instead of deadlocking the worker OS thread;
/// - a `Drop` that reads or sets a `threadlocal` global stays isolated to this
///   task's `TlsMap` (and is cleaned up by the re-drain loop) rather than
///   polluting the worker OS thread's `TLS_GLOBALS`;
/// - a panicking `Drop` is caught inside the coroutine so remaining slots still
///   drain and `finish_task` always publishes `J_DONE`.
#[cfg(test)]
pub(super) fn teardown_task_in_coroutine(id: TaskId) {
    let Some(block) = sync_block(id) else {
        return;
    };
    teardown_task_block(block);
}

pub(super) fn teardown_task_block(block: &'static SyncBlock) {
    // SAFETY: this task holds the Running claim on `block` (whose address in
    // the immortal arena never moves). Taking `closure` out first guarantees
    // `finish_task_block` will not double-release it even if teardown parks,
    // migrates to another worker, or panics.
    let closure = unsafe { std::mem::take(&mut *block.closure.get()) };
    if closure != 0 {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // SAFETY: Task owned one reference to `closure` transferred by `spawn`.
            unsafe { crate::runtime_core::release_closure(closure) };
        }));
    }
    // Fast path: most tasks never touch any `threadlocal` global or isolation frame.
    let tls_nonempty = unsafe {
        let tls = &mut *block.tls.get();
        if tls.is_empty() {
            if tls.isolation != 0 {
                tls.isolation = 0;
            }
            if tls.task_isolated {
                tls.task_isolated = false;
            }
            if !tls.last_backtrace.is_empty() {
                tls.last_backtrace.clear();
            }
            false
        } else {
            true
        }
    };
    if !tls_nonempty {
        return;
    }
    // Drain `block.tls` in bounded passes until empty so any `threadlocal`
    // lazily initialized or set by a closure or TLS `Drop` is also released.
    // Re-borrow `block.tls` fresh on each pass so no `&mut TlsMap` borrow lives
    // across a destructor (which may touch TLS re-entrantly or migrate workers).
    for _ in 0..crate::runtime_core::MAX_TLS_TEARDOWN_PASSES {
        // SAFETY: Exclusive access to `block.tls` while this task runs; borrow
        // ends immediately after `take_tls_if_nonempty()`.
        let values = unsafe { take_tls_if_nonempty(&mut *block.tls.get()) };
        if values.is_empty() {
            return;
        }
        crate::runtime_core::release_finished_tls(values);
    }
    // Clear any residual slots after the bounded cap so block reuse always sees
    // an empty `TlsMap` even if a pathological `Drop` kept re-populating it.
    // SAFETY: Exclusive access to `block.tls`.
    let _ = unsafe { take_tls_if_nonempty(&mut *block.tls.get()) };
}

/// record a task's completion and unblock everyone awaiting it.
///
/// both `run_task` completion paths come here, a clean return and the panic
/// boundary, so an awaiter gets the same defined outcome either way. once
/// `done` is set under the join lock, a later `green_await` sees it and
/// returns without registering, so draining `awaiters` here loses no one.
pub(super) fn finish_task_block(id: TaskId, block: &'static SyncBlock, result: i64) {
    // from here on every wake reads Done and no-ops. a plain store is enough:
    // only this worker finishes the task, and a racing flag CAS either lands
    // first (and is overwritten) or fails, reloads and sees Done.
    block.word.store(S_DONE, AtomicOrdering::Release);

    // Fallback cleanup only: normal tasks already released `closure` and
    // drained `block.tls` inside the coroutine via `teardown_task_block`.
    // Check read-only first so normal completion avoids redundant writes and
    // vector drains, while still cleaning up raw coroutines that bypassed
    // in-coroutine teardown and wrapping any residual cleanup in `catch_unwind`
    // so `J_DONE` is ALWAYS published and awaiters never hang.
    //
    // SAFETY: this worker still holds the claim it took to resume the task.
    // nothing else touches these cells until the task is retired below or by
    // its awaiter, which waits for `done`.
    let residual_closure = unsafe { *block.closure.get() };
    if residual_closure != 0 {
        unsafe { *block.closure.get() = 0 };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // SAFETY: Task owned one reference to `residual_closure` transferred by `spawn`.
            unsafe { crate::runtime_core::release_closure(residual_closure) };
        }));
    }
    let tls_nonempty = unsafe {
        let tls = &mut *block.tls.get();
        if tls.is_empty() {
            if tls.isolation != 0 {
                tls.isolation = 0;
            }
            if tls.task_isolated {
                tls.task_isolated = false;
            }
            if !tls.last_backtrace.is_empty() {
                tls.last_backtrace.clear();
            }
            false
        } else {
            true
        }
    };
    if tls_nonempty {
        let tls_values = unsafe { take_tls_if_nonempty(&mut *block.tls.get()) };
        if !tls_values.is_empty() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::runtime_core::release_finished_tls(tls_values);
            }));
        }
    }

    // SAFETY: this worker still holds exclusive ownership of `block` until
    // `J_DONE` (or retirement) is published below.
    let trapped = unsafe { (*block.join_trap.get()).is_some() };
    block.join_result.store(result, AtomicOrdering::Relaxed);
    let mut state = block.join_state.load(AtomicOrdering::Acquire);
    let retired = loop {
        if state & J_LIVE == 0 {
            break false;
        }
        if state & J_WAITERS != 0 {
            let mut waiters = lock_join(&block.join);
            let retired = block.publish_done_under_lock(trapped);
            if waiters.blocked > 0 {
                block.joined.notify_all();
            }
            // `wake` takes only the scheduling word and a run-queue lock, never a
            // join lock, so waking under this one cannot deadlock.
            for waiter in waiters.awaiters.drain(..) {
                wake(waiter);
            }
            break retired;
        }
        let (next, ret) = SyncBlock::next_finish_state(state, false, trapped);
        match block.join_state.compare_exchange_weak(
            state,
            next,
            AtomicOrdering::AcqRel,
            AtomicOrdering::Acquire,
        ) {
            Ok(_) => break ret,
            Err(observed) => state = observed,
        }
    };
    if retired {
        if trapped {
            // SAFETY: this task was detached before finishing, so our retire CAS
            // invalidated all handles and `free_id(id)` has not run yet.
            if let Some(trap) = unsafe { (*block.join_trap.get()).take() } {
                crate::failure::log_detached_task_trap(&trap);
            }
        }
        free_id(id);
    }
}

/// resume one task's coroutine to its next suspension point. the coroutine is
/// taken out of the task's block (or built lazily on first resume from the
/// pending closure handle), resumed, and then either recycled (the body
/// returned) or put back (the task suspended).
pub(super) fn run_task(id: TaskId) {
    // claim the task on its scheduling word: Ready -> Running, pinning it to
    // this worker on first resume (whoever runs it first owns it until a
    // migrating wake or `steal_pinned` moves it, and the owner rides in the
    // word so a waker can read it lock-free). finding it not Ready (someone
    // else already claimed a double-enqueued id, or it is gone) means there is
    // nothing to do.
    let sched = scheduler();
    let Some(block) = sched.sync.get(id) else {
        return;
    };
    let worker_index = current_worker();
    let mut word = block.word.load(AtomicOrdering::Acquire);
    loop {
        if word & S_STATE_MASK != S_READY {
            return;
        }
        let mut next = (word & S_OWNER_MASK) | S_RUNNING;
        if next & S_OWNER_MASK == 0 {
            if let Some(w) = worker_index {
                next |= owner_bits(w);
            }
        }
        match block.word.compare_exchange_weak(
            word,
            next,
            AtomicOrdering::AcqRel,
            AtomicOrdering::Acquire,
        ) {
            Ok(_) => break,
            Err(current) => word = current,
        }
    }

    // the claim above hands this worker the block's cells (see the claim
    // protocol on `SyncBlock`): take the coroutine out, or construct it lazily
    // on this worker's own stack cache on first run.
    //
    // SAFETY: exclusive by the Ready -> Running claim; the previous holder's
    // writes are visible through the word's CAS pairing.
    let mut coro = match unsafe { (*block.coro.get()).take() } {
        Some(coro) => coro,
        None => {
            let closure = unsafe { *block.closure.get() };
            if closure == 0 {
                // a claimed task with neither coroutine nor closure should be
                // impossible; retire cleanly rather than panic or hang awaiters.
                finish_task_block(id, block, 0);
                return;
            }
            let stack = take_stack();
            let bounds = StackBounds::of(&stack);
            block
                .stack_bottom
                .store(bounds.bottom, AtomicOrdering::Relaxed);
            block.stack_top.store(bounds.top, AtomicOrdering::Relaxed);
            block.fiber.arm(bounds);
            SendCoroutine(build_task_coroutine_lazy(block, stack, closure))
        }
    };

    // install this task's identity for the resume: its id (so a blocking
    // primitive knows which task to park) and its threadlocal map, restored
    // afterward. the map lives in the block, which never moves, and only this
    // task touches it, on this thread, while it runs.
    let (prev_task, prev_tls) = swap_task_identity(Some(id), block.tls.get());

    // publish this task as the worker's running task and stamp the epoch, so the
    // monitor thread can detect a quantum overrun and set the preempt flag. only
    // the monitor reads these, and only via atomics, so this never races the
    // coroutine. cleared right after the resume returns.
    if let Some(w) = worker_index {
        let worker = &sched.workers[w];
        let resumes = worker.resumes.load(AtomicOrdering::Relaxed);
        worker.resumes.store(resumes + 1, AtomicOrdering::Relaxed);
        worker.running_since.store(
            PREEMPT_EPOCH.load(AtomicOrdering::Relaxed),
            AtomicOrdering::Relaxed,
        );
        // release pairs with the monitor's acquire load of `running_task`, so
        // any non-zero observation also sees the matching `resumes` and
        // `running_since` for this resume.
        worker
            .running_task
            .store(id + 1, AtomicOrdering::Release);
    }

    // the SAFETY argument for the transmute-and-call lives inside the
    // coroutine body (see green_spawn); here we just drive the coroutine.
    //
    // wrap the resume in `catch_unwind` so a panic raised in pith JIT/FFI code
    // (a trap that surfaces as a Rust panic, an FFI panic) does not unwind
    // through the coroutine into the worker thread and kill it. neither cargo
    // profile sets `panic = "abort"`, so without this a single panicking task
    // would silently retire a worker AND leave its `join.done` unset, hanging
    // every awaiter forever. corosensei re-raises a coroutine panic out of
    // `resume` (it has already unwound the coroutine's own stack, so `coro` is
    // complete and must never be resumed again; the panic arm drops it).
    //
    // AssertUnwindSafe: `coro` (a `SendCoroutine`) is not `UnwindSafe`, but a
    // caught panic here does not observe it in a broken state: we never resume
    // the coroutine after a panic, we drop it. no other captured state crosses
    // the boundary. so asserting unwind-safety is sound.
    let resume = block.fiber.enter();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| coro.0.resume(())));
    block.fiber.back(resume);

    // no task running on this worker until it picks up the next one. clear any
    // armed preemption request for this worker immediately (one relaxed/acquire
    // byte load on the common un-armed path) so a task that parked or returned
    // right as the monitor armed it drops the doorbell right away.
    if let Some(w) = worker_index {
        let worker = &sched.workers[w];
        worker.running_task.store(0, AtomicOrdering::Release);
        clear_worker_preempt(worker);
    }

    swap_task_identity(prev_task, prev_tls);

    match outcome {
        Ok(CoroutineResult::Return(result)) => {
            // clean return: record the result, flip done, wake awaiters of both
            // kinds, and hand the stack back to the pool. see `finish_task_block`
            // for the join-lock / wake ordering.
            block.fiber.retire();
            recycle_stack(coro);
            finish_task_block(id, block, result);
        }
        Err(_panic) => {
            // the coroutine's body panicked. corosensei already unwound the
            // coroutine's own stack, so `coro` is complete; we drop it here and
            // never resume it again. the default panic hook has already printed
            // the message to stderr; our job is to make sure the task's awaiters
            // do not hang. mark the task done with a zero result (a failed task
            // reports 0, matching the os-thread path when a closure lookup fails)
            // and wake every awaiter so they unblock with a defined outcome. the
            // worker itself is unharmed and goes on to run the next task. the
            // unwound coroutine is complete, so its stack is reusable too.
            block.fiber.retire();
            recycle_stack(coro);
            finish_task_block(id, block, 0);
        }
        Ok(CoroutineResult::Yield(())) => {
            // the task suspended: either it parked on a blocking op (a channel,
            // a mutex or other primitive, or an await), or it was preempted at
            // a safe-point.
            //
            // put the coroutine back BEFORE the word transition below makes the
            // task claimable: once the word reads Parked a waker may re-enqueue
            // the task, and its next resume, on whichever worker claims it,
            // must find the coroutine present. the transition CAS
            // releases this write to the next claimant (see the claim protocol
            // on `SyncBlock`). the yielder cell needs no write here: the body
            // published it on its first resume and the `Yielder` lives on the
            // coroutine's own stack, so the pointer is good for the coroutine's
            // whole life.
            //
            // SAFETY: we still hold the claim from Ready -> Running.
            unsafe {
                *block.coro.get() = Some(coro);
            }
            // then decide how to re-enqueue on the scheduling word (see
            // `after_yield`). a wake can land between the load and the CAS;
            // the retry sees its flag, so it is never lost.
            let mut word = block.word.load(AtomicOrdering::Acquire);
            let requeue = loop {
                debug_assert_eq!(
                    word & S_STATE_MASK,
                    S_RUNNING,
                    "a yielded task must still be Running (id {id})"
                );
                let (next, requeue) = after_yield(word);
                match block.word.compare_exchange_weak(
                    word,
                    next,
                    AtomicOrdering::AcqRel,
                    AtomicOrdering::Acquire,
                ) {
                    Ok(_) => break requeue,
                    Err(current) => word = current,
                }
            };
            match requeue {
                Requeue::Woken(Some(w)) => enqueue_woken(w, id),
                Requeue::Preempted(Some(w)) => enqueue_preempted(w, id),
                // a task that yielded must have already run, so `owner` is set; fall
                // back to the fresh path only defensively.
                Requeue::Woken(None) | Requeue::Preempted(None) => enqueue_fresh(id),
                Requeue::None => {}
            }
        }
    }
}

