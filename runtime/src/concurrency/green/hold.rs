//! holding a worker for a system call that usually answers at once.
//!
//! handing a call to a pool thread keeps the worker free, but it costs two
//! thread wakeups or a spin on both sides, which is several times the cost of
//! a read the page cache answers. a worker that has nothing else to do gains
//! nothing from staying free, so its task may make the call directly.
//!
//! the rules that keep the other tasks running:
//!
//! - a worker is held only when no task is waiting to run and no socket or
//!   timer is registered with it (`hold_worker`). one that was woken to search
//!   for work searches first, since no other is woken until it has.
//! - the last worker is never held, so one worker is always left to run
//!   whatever arrives during the calls.
//! - a task woken onto a held worker is offered to the other workers, which
//!   take it as they take any task behind a busy peer (`steal_pinned`). a
//!   worker that stops searching for work checks for one (`any_behind_call`).
//! - a call the monitor sees running for a whole tick is a slow disk or a hung
//!   mount. the tasks waiting behind it go to other workers
//!   (`hand_out_pinned`), and every call goes to a pool thread for a while
//!   (`note_slow_call`).

use super::*;

/// a worker making a system call. the hold ends when this is dropped.
pub(crate) struct HeldWorker {
    calls: &'static AtomicU64,
}

impl Drop for HeldWorker {
    fn drop(&mut self) {
        step(self.calls);
    }
}

/// how many monitor ticks calls stay off the workers after a slow one.
const SLOW_CALL_EPOCHS: u64 = 100;

/// the monitor epoch before which no worker may be held.
static NO_HOLD_BEFORE: AtomicU64 = AtomicU64::new(0);

/// is a worker with this call count inside a call? the count goes up by one
/// when a hold starts and when it ends.
fn in_call(calls: u64) -> bool {
    calls & 1 == 1
}

/// is this worker held by a call right now?
pub(super) fn is_held(worker: &Worker) -> bool {
    in_call(worker.calls.load(AtomicOrdering::SeqCst))
}

/// move `calls` on by one. only the worker's own thread writes its count, so
/// this needs no read-modify-write.
fn step(calls: &AtomicU64) {
    calls.store(
        calls.load(AtomicOrdering::Relaxed).wrapping_add(1),
        AtomicOrdering::SeqCst,
    );
}

/// hold the calling worker for one system call, or return `None` when the call
/// belongs on a pool thread (see the module comment).
///
/// the hold is published before the check for waiting tasks, and a wake queues
/// its task before it reads the hold (`enqueue_woken`), so at least one side
/// sees the other.
pub(crate) fn hold_worker() -> Option<HeldWorker> {
    let index = cache_owner()?;
    let sched = scheduler();
    if index + 1 == sched.workers.len()
        || PREEMPT_EPOCH.load(AtomicOrdering::Relaxed) < NO_HOLD_BEFORE.load(AtomicOrdering::Relaxed)
        || crate::netpoll::has_waiters(index)
        || sched.workers[index].search_token.load(AtomicOrdering::Relaxed)
    {
        return None;
    }
    let calls = &sched.workers[index].calls;
    step(calls);
    let held = HeldWorker { calls };
    (!has_any_work(index)).then_some(held)
}

/// the monitor's check of one worker. `seen` is the worker's call count at the
/// last tick. returns true when the worker has been inside one call since then,
/// and keeps new calls off the workers for the next `SLOW_CALL_EPOCHS`.
pub(super) fn note_slow_call(worker: &Worker, seen: &mut u64, now: u64) -> bool {
    let calls = worker.calls.load(AtomicOrdering::Acquire);
    let slow = in_call(calls) && calls == *seen;
    *seen = calls;
    if slow {
        NO_HOLD_BEFORE.store(now + SLOW_CALL_EPOCHS, AtomicOrdering::Relaxed);
    }
    slow
}

#[cfg(test)]
mod tests {
    use super::super::tests::PREEMPT_TEST_LOCK;
    use super::*;

    /// run `body` as worker 1's own thread, with nothing queued there. does
    /// nothing on a machine whose last worker that would be.
    fn as_worker_1(body: impl FnOnce(&'static Worker)) {
        let _guard = PREEMPT_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        if scheduler().workers.len() < 3 {
            return;
        }
        let worker = &scheduler().workers[1];
        worker.pinned_total.store(0, AtomicOrdering::SeqCst);
        CACHE_OWNER.with(|c| c.set(Some(1)));
        body(worker);
        CACHE_OWNER.with(|c| c.set(None));
    }

    #[test]
    fn a_worker_with_nothing_else_to_do_is_held_for_the_call() {
        as_worker_1(|worker| {
            let held = hold_worker();
            assert!(held.is_some());
            assert!(is_held(worker));
            drop(held);
            assert!(!is_held(worker));
        });
    }

    #[test]
    fn a_task_behind_a_call_is_something_to_search_for() {
        as_worker_1(|worker| {
            let held = hold_worker();
            assert!(!any_behind_call(), "the held worker has nothing waiting");
            worker.pinned_total.store(1, AtomicOrdering::SeqCst);
            scheduler().behind_call.store(true, AtomicOrdering::SeqCst);
            assert!(any_behind_call());
            assert!(any_behind_call(), "it still waits, so the next searcher looks too");
            drop(held);
            assert!(!any_behind_call(), "the worker runs its own task again");
            worker.pinned_total.store(0, AtomicOrdering::SeqCst);
        });
    }

    #[test]
    fn a_worker_with_a_task_waiting_is_not_held() {
        as_worker_1(|worker| {
            worker.pinned_total.store(1, AtomicOrdering::SeqCst);
            assert!(hold_worker().is_none());
            assert!(!is_held(worker), "a refused hold must not stay published");
            worker.pinned_total.store(0, AtomicOrdering::SeqCst);
        });
    }

    #[test]
    fn a_worker_that_owes_a_search_is_not_held() {
        as_worker_1(|worker| {
            worker.search_token.store(true, AtomicOrdering::SeqCst);
            assert!(hold_worker().is_none());
            worker.search_token.store(false, AtomicOrdering::SeqCst);
            assert!(hold_worker().is_some());
        });
    }

    #[test]
    fn the_last_worker_and_other_threads_are_never_held() {
        as_worker_1(|_| {
            CACHE_OWNER.with(|c| c.set(Some(scheduler().workers.len() - 1)));
            assert!(hold_worker().is_none());
            CACHE_OWNER.with(|c| c.set(None));
            assert!(hold_worker().is_none());
        });
    }

    #[test]
    fn a_call_that_outlasts_a_tick_keeps_later_calls_off_the_workers() {
        as_worker_1(|worker| {
            let now = PREEMPT_EPOCH.load(AtomicOrdering::Relaxed);
            let mut seen = 0;
            let held = hold_worker();
            assert!(!note_slow_call(worker, &mut seen, now), "the first tick only sees it start");
            assert!(note_slow_call(worker, &mut seen, now));
            drop(held);
            assert!(!note_slow_call(worker, &mut seen, now), "the call is over");
            assert!(hold_worker().is_none());
            NO_HOLD_BEFORE.store(0, AtomicOrdering::Relaxed);
            assert!(hold_worker().is_some());
        });
    }
}
