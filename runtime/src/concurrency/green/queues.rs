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

/// capacity of the lock-free Vyukov MPMC ring backing the global injector.
/// must be a power of two. spawns beyond this in-flight depth spill to the
/// unbounded `overflow` queue so `push` never blocks or fails.
const INJECTOR_CAP: usize = 1024;
const INJECTOR_MASK: usize = INJECTOR_CAP - 1;

const _: () = assert!(INJECTOR_CAP.is_power_of_two());

/// Cache-line padded slot so concurrent producers pushing `pos + 1` do not
/// false-share with workers popping `pos` from the preceding slot.
#[repr(align(64))]
struct MpmcSlot {
    seq: AtomicUsize,
    val: UnsafeCell<TaskId>,
}

/// lock-free MPMC global injector with an unbounded overflow fallback.
///
/// keeping `tail` (producers such as `main`) and `head` (worker consumers) on
/// separate cache lines lets off-worker fan-outs enqueue tasks without
/// contending on a shared injector mutex with workers popping from the front.
pub(super) struct InjectorQueue {
    head: CacheLine<AtomicUsize>,
    tail: CacheLine<AtomicUsize>,
    ring: Box<[MpmcSlot]>,
    overflow: CacheLine<StealQueue>,
}

// SAFETY: Each `MpmcSlot` is exclusively written by the producer that wins the
// `tail` CAS when `seq == pos` (paired via Acquire/Release on `seq`) and read
// by the consumer that wins the `head` CAS when `seq == pos + 1`.
unsafe impl Sync for InjectorQueue {}

impl InjectorQueue {
    pub(super) fn new() -> Self {
        let ring = (0..INJECTOR_CAP)
            .map(|i| MpmcSlot {
                seq: AtomicUsize::new(i),
                val: UnsafeCell::new(0),
            })
            .collect();
        InjectorQueue {
            head: CacheLine(AtomicUsize::new(0)),
            tail: CacheLine(AtomicUsize::new(0)),
            ring,
            overflow: CacheLine::default(),
        }
    }

    /// Relaxed readiness hint that inspects only the consumer's `head` slot
    /// without touching `tail`, avoiding cache-line invalidation on hot producers.
    #[inline(always)]
    pub(super) fn has_ready_relaxed(&self) -> bool {
        let h = self.head.load(AtomicOrdering::Relaxed);
        let seq = self.ring[h & INJECTOR_MASK]
            .seq
            .load(AtomicOrdering::Relaxed);
        seq == h.wrapping_add(1) || !self.overflow.is_empty_relaxed()
    }

    /// Sequentially consistent emptiness check for Dekker park/searcher
    /// handshakes (`has_any_work`, `any_stealable`), pairing with the `SeqCst`
    /// `tail` CAS and `slot.seq` store in `push` and `overflow.push`.
    #[inline]
    pub(super) fn is_empty_seqcst(&self) -> bool {
        let h = self.head.load(AtomicOrdering::SeqCst);
        let t = self.tail.load(AtomicOrdering::SeqCst);
        h == t && self.overflow.is_empty_seqcst()
    }

    /// Enqueue a fresh task from off-worker threads. Publishes with `SeqCst`
    /// so `wake_searcher`'s subsequent `parked_workers` load forms a Dekker
    /// pair with `park()`'s `has_any_work()`.
    pub(super) fn push(&self, id: TaskId) {
        let mut pos = self.tail.load(AtomicOrdering::Relaxed);
        loop {
            let slot = &self.ring[pos & INJECTOR_MASK];
            let seq = slot.seq.load(AtomicOrdering::Acquire);
            let diff = seq.wrapping_sub(pos) as isize;
            if diff == 0 {
                match self.tail.compare_exchange_weak(
                    pos,
                    pos.wrapping_add(1),
                    AtomicOrdering::SeqCst,
                    AtomicOrdering::Relaxed,
                ) {
                    Ok(_) => {
                        // SAFETY: Exclusive producer ownership of `pos`; prior
                        // consumer's Release store to `seq` paired with our Acquire load.
                        unsafe { *slot.val.get() = id };
                        slot.seq
                            .store(pos.wrapping_add(1), AtomicOrdering::Release);
                        return;
                    }
                    Err(observed) => pos = observed,
                }
            } else if diff < 0 {
                // Ring is full (or its oldest consumer has not yet released the
                // wrapped slot): spill to the unbounded overflow queue.
                self.overflow.push(id);
                return;
            } else {
                pos = self.tail.load(AtomicOrdering::Relaxed);
            }
        }
    }

    fn pop_ring(&self) -> Option<TaskId> {
        let mut pos = self.head.load(AtomicOrdering::Relaxed);
        loop {
            let slot = &self.ring[pos & INJECTOR_MASK];
            let seq = slot.seq.load(AtomicOrdering::Acquire);
            let diff = seq.wrapping_sub(pos.wrapping_add(1)) as isize;
            if diff == 0 {
                match self.head.compare_exchange_weak(
                    pos,
                    pos.wrapping_add(1),
                    AtomicOrdering::Relaxed,
                    AtomicOrdering::Relaxed,
                ) {
                    Ok(_) => {
                        // SAFETY: Exclusive consumer ownership of `pos`; producer's
                        // Release store to `seq` paired with our Acquire load.
                        let id = unsafe { *slot.val.get() };
                        slot.seq
                            .store(pos.wrapping_add(INJECTOR_CAP), AtomicOrdering::Release);
                        return Some(id);
                    }
                    Err(observed) => pos = observed,
                }
            } else if diff < 0 {
                // Empty (or a producer is mid-write on `pos`; `is_empty_seqcst`
                // checks `head == tail` before any worker can park, so returning
                // here avoids pulling the hot `tail` cache line onto idle workers).
                return None;
            } else {
                pos = self.head.load(AtomicOrdering::Relaxed);
            }
        }
    }

    /// Pop the front task and, when a backlog larger than `num_workers` sits
    /// queued, move a fair share (`remaining / num_workers`, capped at
    /// `STEAL_MAX`) into `into` so large fan-outs amortize consumer CAS traffic
    /// while small bursts still spread one task per worker.
    pub(super) fn try_pop_fair_batch(
        &self,
        into: &StealQueue,
        num_workers: usize,
    ) -> Option<TaskId> {
        if !self.overflow.is_empty() {
            if let Some(id) = self.overflow.try_pop_fair_batch(into, num_workers) {
                return Some(id);
            }
        }
        let first = self.pop_ring()?;
        let t = self.tail.load(AtomicOrdering::Relaxed);
        let h = self.head.load(AtomicOrdering::Relaxed);
        let backlog = t.wrapping_sub(h);
        if backlog <= INJECTOR_CAP {
            let want = (backlog / num_workers.max(1)).min(STEAL_MAX);
            if want > 0 {
                let mut batch = [0usize; STEAL_MAX];
                let mut taken = 0usize;
                while taken < want {
                    let Some(id) = self.pop_ring() else {
                        break;
                    };
                    batch[taken] = id;
                    taken += 1;
                }
                if taken > 0 {
                    let mut q = into.lock();
                    q.extend(&batch[..taken]);
                    into.len.store(q.len(), AtomicOrdering::SeqCst);
                }
            }
        }
        Some(first)
    }
}

#[cfg(test)]
mod injector_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn injector_mpmc_preserves_all_items_including_overflow() {
        let q = Arc::new(InjectorQueue::new());
        // Push past INJECTOR_CAP to exercise the overflow fallback.
        let total = INJECTOR_CAP + 512;
        for i in 0..total {
            q.push(i);
        }
        assert!(!q.is_empty_seqcst());

        let seen = Arc::new(Mutex::new(vec![false; total]));
        let consumers: Vec<_> = (0..4)
            .map(|_| {
                let q = Arc::clone(&q);
                let seen = Arc::clone(&seen);
                std::thread::spawn(move || {
                    let local = StealQueue::default();
                    let mut mine = Vec::new();
                    while let Some(id) = q.try_pop_fair_batch(&local, 4) {
                        mine.push(id);
                        while let Some(extra) = local.pop() {
                            mine.push(extra);
                        }
                    }
                    let mut guard = seen.lock().unwrap();
                    for id in mine {
                        assert!(!guard[id], "duplicate pop of {id}");
                        guard[id] = true;
                    }
                })
            })
            .collect();
        for c in consumers {
            c.join().unwrap();
        }
        assert!(q.is_empty_seqcst());
        assert!(seen.lock().unwrap().iter().all(|&v| v));
    }

    #[test]
    fn injector_concurrent_producers_and_consumers() {
        let q = Arc::new(InjectorQueue::new());
        let producers_n = 4usize;
        let per_producer = 2000usize;
        let total = producers_n * per_producer;
        let popped = Arc::new(AtomicUsize::new(0));
        let sum = Arc::new(AtomicUsize::new(0));

        let mut threads = Vec::new();
        for p in 0..producers_n {
            let q = Arc::clone(&q);
            threads.push(std::thread::spawn(move || {
                let base = p * per_producer;
                for i in 0..per_producer {
                    q.push(base + i);
                }
            }));
        }
        for _ in 0..4 {
            let q = Arc::clone(&q);
            let popped = Arc::clone(&popped);
            let sum = Arc::clone(&sum);
            threads.push(std::thread::spawn(move || {
                let local = StealQueue::default();
                while popped.load(AtomicOrdering::Acquire) < total {
                    if let Some(id) = q.try_pop_fair_batch(&local, 4) {
                        sum.fetch_add(id, AtomicOrdering::Relaxed);
                        popped.fetch_add(1, AtomicOrdering::Release);
                        while let Some(extra) = local.pop() {
                            sum.fetch_add(extra, AtomicOrdering::Relaxed);
                            popped.fetch_add(1, AtomicOrdering::Release);
                        }
                    } else {
                        std::thread::yield_now();
                    }
                }
            }));
        }
        for t in threads {
            t.join().unwrap();
        }
        assert!(q.is_empty_seqcst());
        assert_eq!(popped.load(AtomicOrdering::SeqCst), total);
        assert_eq!(sum.load(AtomicOrdering::SeqCst), total * (total - 1) / 2);
    }
}

