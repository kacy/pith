//! the run queues a worker drains: `PinnedQueue` for woken tasks, and
//! `StealQueue` for fresh tasks any idle worker may take.

use super::*;

/// how many times running the affinity slot (`WorkerCache::runnext`) can win
/// over the shared fifo (`PinnedQueue`) before the fifo gets a turn. high
/// enough that an ordinary handoff never notices it, low enough that a task
/// queued behind a busy pair waits a bounded number of exchanges rather than
/// an unbounded one.
pub(super) const MAX_AFFINITY_STREAK: u8 = 32;

/// a worker's shared woken-task fifo: cross-worker/non-worker wakes, displaced
/// same-worker wakes, and test-thread wakes without a `WorkerCache`. the
/// single-slot same-worker affinity slot (`runnext`) and its streak counter
/// live lock-free in the owner's `WorkerCache`.
#[derive(Default)]
pub(super) struct PinnedQueue {
    pub(super) queue: VecDeque<TaskId>,
}

impl PinnedQueue {
    /// take the oldest woken task from the shared fifo.
    pub(super) fn pop(&mut self) -> Option<TaskId> {
        self.queue.pop_front()
    }

    /// push a woken task onto the back of the shared fifo.
    pub(super) fn push(&mut self, id: TaskId) {
        self.queue.push_back(id);
    }

    #[inline(always)]
    pub(super) fn total_len(&self) -> usize {
        self.queue.len()
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}

/// a queue of fresh, stealable tasks: a worker's `local` queue or the injector.
/// the length is mirrored in an atomic so an idle worker can tell an empty queue
/// from a full one without taking its lock. before the mirror, every idle probe
/// locked every worker's queue in turn, so the cost of looking for work grew
/// with the pool and a 32-worker pool spent most of its time in those locks.
///
/// the mirror is updated under the queue lock, so it is exact whenever the lock
/// is free. a reader that sees zero may miss a push in flight; that push wakes a
/// worker itself (see `wake_searcher`), so a stale zero costs nothing.
#[derive(Default)]
pub(super) struct StealQueue {
    pub(super) queue: Mutex<VecDeque<TaskId>>,
    pub(super) len: AtomicUsize,
}

/// the most tasks one steal moves, besides the one the thief runs.
pub(super) const STEAL_MAX: usize = 32;

impl StealQueue {
    pub(super) fn lock(&self) -> MutexGuard<'_, VecDeque<TaskId>> {
        crate::sync::lock(&self.queue)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len.load(AtomicOrdering::Acquire) == 0
    }

    /// Relaxed emptiness hint for `spin_for_work`; never used for Dekker
    /// park/searcher handshakes.
    #[inline(always)]
    pub(super) fn is_empty_relaxed(&self) -> bool {
        self.len.load(AtomicOrdering::Relaxed) == 0
    }

    /// Sequentially consistent emptiness check for Dekker park/searcher
    /// handshakes (`has_any_work`, `stop_searching`), pairing with the
    /// `SeqCst` stores in `push` and `steal_half`.
    pub(super) fn is_empty_seqcst(&self) -> bool {
        self.len.load(AtomicOrdering::SeqCst) == 0
    }

    pub(super) fn push(&self, id: TaskId) {
        let mut q = self.lock();
        q.push_back(id);
        self.len.store(q.len(), AtomicOrdering::SeqCst);
    }

    pub(super) fn pop(&self) -> Option<TaskId> {
        if self.is_empty() {
            return None;
        }
        let mut q = self.lock();
        let id = q.pop_front();
        self.len.store(q.len(), AtomicOrdering::Release);
        id
    }

    /// Pop the front task and transfer `remaining / divisor` (capped by
    /// `STEAL_MAX`) additional tasks onto `into`. Skips a contended queue.
    fn try_pop_divided(&self, into: &StealQueue, divisor: usize) -> Option<TaskId> {
        if self.is_empty() {
            return None;
        }
        let mut batch = [0; STEAL_MAX];
        let (id, taken) = {
            let mut q = self.queue.try_lock().ok()?;
            let id = q.pop_front()?;
            let taken = (q.len() / divisor.max(1)).min(STEAL_MAX);
            for (slot, task) in batch.iter_mut().zip(q.drain(..taken)) {
                *slot = task;
            }
            self.len.store(q.len(), AtomicOrdering::Release);
            (id, taken)
        };
        if taken > 0 {
            let mut q = into.lock();
            q.extend(&batch[..taken]);
            into.len.store(q.len(), AtomicOrdering::SeqCst);
        }
        Some(id)
    }

    /// pop the front task from the injector and, when a backlog larger than the
    /// worker pool is queued, pull a fair share (`remaining / num_workers`,
    /// capped by `STEAL_MAX`) into `into` so large off-worker fan-outs amortize
    /// the injector lock while small bursts (`len < num_workers`, e.g. channel
    /// pipelines) still take one task per worker without packing.
    pub(super) fn try_pop_fair_batch(&self, into: &StealQueue, num_workers: usize) -> Option<TaskId> {
        self.try_pop_divided(into, num_workers)
    }

    /// take the front task to run and move up to half of the rest onto
    /// `into`, so a thief that found a backlog does not have to come back for
    /// each task. like `try_pop`, a thief skips a queue another thread holds.
    pub(super) fn steal_half(&self, into: &StealQueue) -> Option<TaskId> {
        self.try_pop_divided(into, 2)
    }
}

