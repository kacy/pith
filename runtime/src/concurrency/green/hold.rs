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
//! - the last worker is held only after many quick calls in a row
//!   (`note_last_call`), so one worker is left to run whatever arrives during
//!   slower ones. a worker that is the only one is never held.
//! - a task woken onto a held worker is offered to the other workers, which
//!   take it as they take any task behind a busy peer (`steal_pinned`). a
//!   worker that stops searching for work checks for one (`any_behind_call`).
//! - a call the monitor sees running for a whole tick is a slow disk or a hung
//!   mount. the tasks waiting behind it go to other workers
//!   (`hand_out_pinned`), and every call goes to a pool thread for a while
//!   (`note_slow_call`).
//!
//! a function that C calls can wait for anything, and its worker can do nothing else
//! until it returns. that is a hold which nobody can refuse, so the worker gives away
//! what is waiting (`leave_pool`), and the monitor polls its sockets and timers. when
//! such calls hold every worker, the monitor starts another one (`start_spare_worker`).

use super::*;
use std::time::Instant;

/// a worker making a system call. the hold ends when this is dropped.
pub(crate) struct HeldWorker {
    calls: &'static AtomicU64,
    /// when the call started, on the last worker.
    started: Option<Instant>,
}

impl Drop for HeldWorker {
    fn drop(&mut self) {
        step(self.calls);
        if let Some(started) = self.started {
            note_last_call(started.elapsed());
        }
    }
}

/// a call that takes no longer than this is quick. a task waits on its worker for about as
/// long when a pool thread makes the call (`blocking::SPIN_BEFORE_PARK`), so the worker is
/// no less free when it makes the call itself.
pub(crate) const QUICK_CALL: Duration = Duration::from_micros(5);

/// how many calls in a row have to be quick before the last worker makes one itself. files
/// on a slow disk don't get there: opening one is quick, but reading it isn't.
const QUICK_IN_A_ROW: u64 = 16;

/// the quick calls in a row that tasks on the last worker made.
static QUICK_CALLS: AtomicU64 = AtomicU64::new(0);

/// is the calling thread the last worker, or one that was started on top?
pub(crate) fn is_last_worker() -> bool {
    cache_owner().is_some_and(|index| index + 1 >= scheduler().size)
}

/// a call that a task on the last worker made has taken this long.
pub(crate) fn note_last_call(took: Duration) {
    if took <= QUICK_CALL {
        QUICK_CALLS.fetch_add(1, AtomicOrdering::Relaxed);
    } else {
        QUICK_CALLS.store(0, AtomicOrdering::Relaxed);
    }
}

/// how many monitor ticks calls stay off the workers after a slow one.
const SLOW_CALL_EPOCHS: u64 = 100;

/// how many workers can start on top of the pool's own.
pub(super) const SPARE_WORKERS: usize = 16;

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

/// may this worker be held, if it has no other work?
fn may_hold(index: usize, is_last: bool, is_quick: bool) -> bool {
    let had_quick_calls =
        || is_quick && index > 0 && QUICK_CALLS.load(AtomicOrdering::Relaxed) >= QUICK_IN_A_ROW;
    (!is_last || had_quick_calls())
        && PREEMPT_EPOCH.load(AtomicOrdering::Relaxed) >= NO_HOLD_BEFORE.load(AtomicOrdering::Relaxed)
        && !crate::netpoll::has_waiters(index)
        && !scheduler().workers[index].search_token.load(AtomicOrdering::Relaxed)
}

/// would `hold_worker` return something now?
pub(crate) fn can_hold_worker(is_quick: bool) -> bool {
    cache_owner().is_some_and(|index| {
        may_hold(index, index + 1 >= scheduler().size, is_quick) && !has_any_work(index)
    })
}

/// hold the calling worker for one system call, or return `None` when the call
/// belongs on a pool thread (see the module comment). `is_quick` says that it
/// is of a kind that the last worker may make after many quick ones in a row.
///
/// the hold is published before the check for waiting tasks, and a wake queues
/// its task before it reads the hold (`enqueue_woken`), so at least one side
/// sees the other.
pub(crate) fn hold_worker(is_quick: bool) -> Option<HeldWorker> {
    let index = cache_owner()?;
    let sched = scheduler();
    let is_last = index + 1 >= sched.size;
    if !may_hold(index, is_last, is_quick) {
        return None;
    }
    let calls = &sched.workers[index].calls;
    step(calls);
    let mut held = HeldWorker { calls, started: None };
    if has_any_work(index) {
        return None;
    }
    held.started = is_last.then(Instant::now);
    Some(held)
}

/// take the calling thread out of the pool while C runs a function on it: its worker is
/// held, and the thread is as good as any other to the code that follows. returns the
/// worker for `rejoin_pool`, or `None` on a thread that isn't one.
pub(super) fn leave_pool() -> Option<usize> {
    let index = cache_owner()?;
    let sched = scheduler();
    let worker = &sched.workers[index];
    step(&worker.calls);
    if worker.search_token.swap(false, AtomicOrdering::SeqCst) {
        stop_searching();
    }
    let next = with_own_cache(|cache| cache.runnext.take()).flatten();
    CACHE_OWNER.with(|c| c.set(None));
    set_current_worker(None);
    let mut waiting = next.or_else(|| pop_deferred(index));
    while let Some(id) = waiting {
        push_pinned_fifo(index, id);
        waiting = pop_deferred(index);
    }
    if worker.pinned_total.load(AtomicOrdering::SeqCst) != 0 {
        sched.behind_call.store(true, AtomicOrdering::SeqCst);
        wake_searcher();
    }
    Some(index)
}

/// undo `leave_pool`, given what it returned.
pub(super) fn rejoin_pool(worker: Option<usize>) {
    if let Some(index) = worker {
        set_current_worker(worker);
        CACHE_OWNER.with(|c| c.set(worker));
        step(&scheduler().workers[index].calls);
    }
}

/// start a worker on top of the `active` ones, which are all stuck in a call. without it
/// a call that waits for a task would wait forever.
pub(super) fn start_spare_worker(active: usize) {
    let sched = scheduler();
    if active < sched.workers.len()
        && sched
            .started_workers
            .compare_exchange(active, active + 1, AtomicOrdering::SeqCst, AtomicOrdering::SeqCst)
            .is_ok()
    {
        spawn_worker_thread(active);
    }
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
        if scheduler().size < 3 {
            return;
        }
        let worker = &scheduler().workers[1];
        worker.pinned_total.store(0, AtomicOrdering::SeqCst);
        CACHE_OWNER.with(|c| c.set(Some(1)));
        body(worker);
        CACHE_OWNER.with(|c| c.set(None));
    }

    /// hold the calling worker if that is possible, which `can_hold_worker` must know.
    fn try_hold(is_quick: bool) -> Option<HeldWorker> {
        let can_hold = can_hold_worker(is_quick);
        let held = hold_worker(is_quick);
        assert_eq!(can_hold, held.is_some());
        held
    }

    #[test]
    fn a_worker_with_nothing_else_to_do_is_held_for_the_call() {
        as_worker_1(|worker| {
            let held = try_hold(true);
            assert!(held.is_some());
            assert!(is_held(worker));
            drop(held);
            assert!(!is_held(worker));
        });
    }

    #[test]
    fn a_task_behind_a_call_is_something_to_search_for() {
        as_worker_1(|worker| {
            let held = try_hold(true);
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
            assert!(try_hold(true).is_none());
            assert!(!is_held(worker), "a refused hold must not stay published");
            worker.pinned_total.store(0, AtomicOrdering::SeqCst);
        });
    }

    #[test]
    fn a_worker_that_owes_a_search_is_not_held() {
        as_worker_1(|worker| {
            worker.search_token.store(true, AtomicOrdering::SeqCst);
            assert!(try_hold(true).is_none());
            worker.search_token.store(false, AtomicOrdering::SeqCst);
            assert!(try_hold(true).is_some());
        });
    }

    #[test]
    fn the_last_worker_is_held_after_quick_calls_only() {
        as_worker_1(|_| {
            CACHE_OWNER.with(|c| c.set(Some(scheduler().size - 1)));
            assert!(is_last_worker());
            note_last_call(QUICK_CALL * 2);
            for _ in 0..QUICK_IN_A_ROW {
                assert!(try_hold(true).is_none());
                note_last_call(QUICK_CALL);
            }
            assert!(try_hold(false).is_none(), "this kind of call can take long");
            let held = try_hold(true);
            assert!(held.is_some());
            std::thread::sleep(QUICK_CALL * 2);
            drop(held);
            assert!(try_hold(true).is_none(), "the last call was slow");
        });
    }

    #[test]
    fn other_threads_are_never_held() {
        as_worker_1(|_| {
            CACHE_OWNER.with(|c| c.set(None));
            assert!(!is_last_worker());
            assert!(try_hold(true).is_none());
        });
    }

    // with a task waiting this would start a worker, which would run the other tests'
    // tasks. tests/cases/test_c_callbacks.pith covers that.
    #[test]
    fn a_worker_that_c_calls_back_on_leaves_the_pool() {
        as_worker_1(|worker| {
            set_current_worker(Some(1));
            let left = leave_pool();
            assert_eq!(left, Some(1));
            assert_eq!((cache_owner(), current_worker()), (None, None));
            assert!(is_held(worker));
            assert_eq!(leave_pool(), None, "it has left already");
            rejoin_pool(None);
            assert!(is_held(worker));
            rejoin_pool(left);
            assert_eq!((cache_owner(), current_worker()), (Some(1), Some(1)));
            assert!(!is_held(worker));
            set_current_worker(None);
        });
    }

    #[test]
    fn a_call_that_outlasts_a_tick_keeps_later_calls_off_the_workers() {
        as_worker_1(|worker| {
            let now = PREEMPT_EPOCH.load(AtomicOrdering::Relaxed);
            let mut seen = 0;
            let held = try_hold(true);
            assert!(!note_slow_call(worker, &mut seen, now), "the first tick only sees it start");
            assert!(note_slow_call(worker, &mut seen, now));
            drop(held);
            assert!(!note_slow_call(worker, &mut seen, now), "the call is over");
            assert!(try_hold(true).is_none());
            NO_HOLD_BEFORE.store(0, AtomicOrdering::Relaxed);
            assert!(try_hold(true).is_some());
        });
    }
}
