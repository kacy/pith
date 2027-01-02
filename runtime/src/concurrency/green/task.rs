//! per-task state: task ids and handles, the scheduling word, the
//! `SyncBlock` each task lives in, and where ids come from.

use super::*;
use crate::concurrency::parking::SleeperWords;

/// a task's index into the sync arena.
///
/// the pith-facing task *handle* packs the index together with a generation
/// (see `make_handle`). inside the scheduler a bare index is enough: a task's
/// index stays valid while it is queued or running, and it is only reused
/// after the task is retired. only the handle boundary (`green_await`,
/// `green_is_done`, `green_detach`) needs the generation check.
pub(super) type TaskId = usize;

pub(super) use crate::concurrency::scheduler::{make_handle, split_handle, GEN_MASK};

// ---------------------------------------------------------------------------
// the scheduling word
//
// a wake is the hottest thing the scheduler does (two per channel message at
// saturation), so a task's run state is one AtomicU64 in its `SyncBlock` and
// every transition is a single CAS, with no lock:
//
//   bits 0..2   run state: Ready / Running / Parked / Done
//   bit  2      wake_pending: a wake landed while the task was still Running
//   bit  3      preempt_pending: the task overran its quantum
//   bits 32..   owner worker + 1 (0 = not yet pinned)
//
// the transitions:
//
//   wake         Parked -> Ready (claim + enqueue) | Running -> set wake_pending
//                | Ready / Done -> no-op
//   run_task     Ready -> Running (claim; pins the owner on first resume)
//   yield arm    Running -> Ready (a pending flag was set; re-enqueue)
//                | Running -> Parked (the block site owns the wake)
//   finish_task  -> Done (plain store; every later wake is a no-op)
//
// block reuse and stale wakes: a retired task's block is reused by a later
// spawn, and a wake against a stale id must stay harmless. between retirement
// and re-arming the word reads Done (no-op), and after re-arming it reads
// Ready (no-op). a stale wake that catches the new task genuinely Parked
// wakes it spuriously; it re-checks its block condition and re-parks, which
// every block site tolerates. in practice stale wakes do not occur: a parked
// task's id lives in exactly one waiter list, and every list removes the id
// at wake time.
// ---------------------------------------------------------------------------

/// run states of the scheduling word (bits 0..2).
///
/// - `S_READY`: sitting in a run queue with its coroutine present.
/// - `S_RUNNING`: coroutine taken out and being resumed on some worker.
/// - `S_PARKED`: suspended on a blocking op; coroutine back in its block, the
///   task in no queue, and the block site it parked on owns re-enqueueing it.
/// - `S_DONE`: coroutine returned, or the block holds no task at all (a fresh
///   arena chunk reads `Done`, so a wake against a never-used index no-ops).
pub(crate) const S_STATE_MASK: u64 = 0b11;
pub(crate) const S_READY: u64 = 0;
pub(crate) const S_RUNNING: u64 = 1;
pub(crate) const S_PARKED: u64 = 2;
pub(crate) const S_DONE: u64 = 3;
/// a wake landed while the task was still `Running` (mid-suspend, before the
/// yield arm recorded it as `Parked`): the yield arm re-enqueues instead of
/// parking, closing the wake/park race so a wake in that window is never lost.
pub(crate) const S_WAKE_PENDING: u64 = 1 << 2;
/// set by `pith_green_maybe_yield` right before it parks a task that overran
/// its quantum: the yield arm routes it onto the owner's lowest-priority
/// `deferred` queue instead of the prompt `pinned` queue.
pub(super) const S_PREEMPT_PENDING: u64 = 1 << 3;
pub(super) const S_OWNER_SHIFT: u32 = 32;
pub(super) const S_OWNER_MASK: u64 = !0u64 << S_OWNER_SHIFT;

/// the owner worker packed in a scheduling word, if the task has been pinned.
pub(super) fn word_owner(word: u64) -> Option<usize> {
    match word >> S_OWNER_SHIFT {
        0 => None,
        w => Some(w as usize - 1),
    }
}

/// the owner bits for a worker index (stored as `worker + 1`, 0 = unpinned).
pub(crate) fn owner_bits(worker: usize) -> u64 {
    ((worker as u64) + 1) << S_OWNER_SHIFT
}

/// one task's lock-free scheduling state: the word above plus the cells the
/// hot resume path needs. cache-line aligned so two tasks' wake CASes never
/// false-share a line.
///
/// ## the claim protocol (what makes the cells safe without a lock)
///
/// the word is a claim ticket. exactly one thread holds the claim at a time:
///
/// - the spawn path initializes the cells *before* the word first reads
///   `Ready` and before the task is enqueued anywhere.
/// - a worker that wins the `Ready -> Running` CAS owns the cells for the
///   whole resume: it takes the coroutine out, and (on a yield) writes it back
///   before the `Running -> Parked/Ready` CAS republishes the task.
/// - a waker that wins the `Parked -> Ready` CAS owns the cells until its
///   enqueue makes the task claimable again.
///
/// every hand-over goes through a CAS on `word` (release on publish, acquire
/// on claim), so the cell writes of the previous holder are visible to the
/// next; the run-queue mutex between an enqueue and the owner's dequeue adds
/// its own ordering on top.
/// join-state bit layout in `SyncBlock::join_state`:
/// - bits 32..63: generation (`u32 & GEN_MASK`)
/// - bit 0 (`J_LIVE`): a live task currently owns this block
/// - bit 1 (`J_DONE`): `finish_task` has published `join_result`
/// - bit 2 (`J_DETACHED`): detached; `finish_task` retires on completion
/// - bit 3 (`J_WAITERS`): slow-path waiters are registered/entering under `join`
/// - bit 4 (`J_TRAPPED`): an isolated task trapped and stored its error in `join_trap`
pub(super) const J_LIVE: u64 = 1 << 0;
pub(super) const J_DONE: u64 = 1 << 1;
pub(super) const J_DETACHED: u64 = 1 << 2;
pub(super) const J_WAITERS: u64 = 1 << 3;
pub(super) const J_TRAPPED: u64 = 1 << 4;
pub(super) const J_GEN_MASK: u64 = (GEN_MASK as u64) << 32;

#[inline(always)]
pub(super) fn join_gen_bits(generation: u32) -> u64 {
    ((generation & GEN_MASK) as u64) << 32
}

#[inline(always)]
pub(super) fn next_join_gen_bits(state: u64) -> u64 {
    let next = (((state >> 32) as u32).wrapping_add(1)) & GEN_MASK;
    (next as u64) << 32
}

#[repr(align(64))]
pub(super) struct SyncBlock {
    pub(super) word: AtomicU64,
    /// the task's coroutine, present exactly while the word reads `Ready` or
    /// `Parked`; taken out by the claiming worker for the duration of a
    /// resume, gone for good once the task is `Done`.
    pub(super) coro: UnsafeCell<Option<SendCoroutine>>,
    /// raw pointer to the coroutine's `Yielder`, captured on the body's first
    /// run (see `green_spawn`) and re-installed before every later resume.
    /// null until the body has run once; only ever dereferenced on the owner
    /// worker while this task is the one running.
    pub(super) yielder: UnsafeCell<*const TaskYielder>,
    /// this task's own `threadlocal` storage. one worker thread runs many
    /// tasks, so a per-thread map would let task B see task A's values. the
    /// block never moves, so the pointer `run_task` installs for the resume
    /// stays valid.
    pub(super) tls: UnsafeCell<TlsMap>,
    /// the closure the task runs. set at spawn and released by `finish_task`
    /// once the body returns, which is when the captured arguments die.
    pub(super) closure: UnsafeCell<i64>,
    /// what the task leaves for whoever ends its wait for a channel.
    pub(super) sleeper: SleeperWords,
    /// lock-free completion state word (generation + live/done/detached/waiters).
    /// uncontended arm, finish, await, is_done, and detach never lock `join`.
    pub(super) join_state: AtomicU64,
    /// task return value, written relaxed before `J_DONE` is published with
    /// release and read relaxed after `J_DONE` is observed with acquire.
    /// atomic so a racing stale-handle awaiter's discarded read cannot race a
    /// subsequent `arm()` under TSan.
    pub(super) join_result: AtomicI64,
    /// captured runtime error when an isolated task trapped instead of returning
    /// normally. written before `J_DONE | J_TRAPPED` is published with release
    /// and taken only by the sole winner of the retire `AcqRel` CAS (await,
    /// detach, or `finish_task_block` when already detached) before `free_id`.
    pub(super) join_trap: UnsafeCell<Option<Box<crate::failure::TaskTrap>>>,
    /// slow-path waiter lists, touched only when a green or OS awaiter blocks.
    pub(super) join: Mutex<JoinWaiters>,
    /// os-thread awaiters wait here for `finish_task` to record the result.
    pub(super) joined: Condvar,
    /// what the sanitizers need to follow the task's stack switches; empty
    /// in a build without one.
    pub(super) fiber: Fiber,
    /// the lowest address of the task's stack mapping, where its guard page
    /// starts, and the highest usable address (`base`). written at spawn and
    /// read by the stack overflow and backtrace handlers on the thread running
    /// the task, which the claim protocol already orders.
    pub(super) stack_bottom: AtomicUsize,
    pub(super) stack_top: AtomicUsize,
    /// embedded wait outcome cell for `netpoll::wait_io` and `netpoll::sleep_task`,
    /// packing `(wait_seq << 2) | state` (62-bit monotonic wait sequence + 2-bit
    /// `PENDING`/`READY`/`TIMED_OUT`/`CLOSED`) so I/O and timer parks never
    /// heap-allocate an `Arc`. never reset in `arm()` so a stale waiter from a
    /// prior task can never collide with a new task reusing this block.
    pub(super) io_outcome: AtomicU64,
}

// SAFETY: `word` is an atomic; the cells are guarded by the claim protocol
// documented on the type (a single holder at a time, hand-overs ordered by
// the word's CAS pairs and the run-queue mutex). the coroutine cell only ever
// crosses threads under the pinning discipline `SendCoroutine` documents.
unsafe impl Sync for SyncBlock {}

impl SyncBlock {
    /// an inert block: `Done` reads as "no task here", so a wake against an
    /// index whose slot has never held a task is a no-op.
    pub(super) fn new() -> SyncBlock {
        SyncBlock {
            word: AtomicU64::new(S_DONE),
            coro: UnsafeCell::new(None),
            yielder: UnsafeCell::new(ptr::null()),
            tls: UnsafeCell::new(TlsMap::new()),
            closure: UnsafeCell::new(0),
            sleeper: SleeperWords::default(),
            join_state: AtomicU64::new(0),
            join_result: AtomicI64::new(0),
            join_trap: UnsafeCell::new(None),
            join: Mutex::new(JoinWaiters::default()),
            joined: Condvar::new(),
            fiber: Fiber::new(),
            stack_bottom: AtomicUsize::new(0),
            stack_top: AtomicUsize::new(0),
            io_outcome: AtomicU64::new(0),
        }
    }

    /// arm the block for a freshly spawned task and return the generation its
    /// handle carries. the word reads `Ready` only once the cells are set, and
    /// the caller enqueues the task after that, so nothing sees a half-armed
    /// block. the previous task was retired, so a wake aimed at it reads
    /// `Done` until the store below and no-ops.
    pub(super) fn arm(&self, coro: SendCoroutine, stack: StackBounds, closure: i64) -> u32 {
        self.arm_with_isolation(coro, stack, closure, false)
    }

    pub(super) fn arm_with_isolation(
        &self,
        coro: SendCoroutine,
        stack: StackBounds,
        closure: i64,
        isolated: bool,
    ) -> u32 {
        // SAFETY: the id came off a free pool, so no task owns this block and
        // no thread touches its cells until the task is enqueued below.
        unsafe {
            *self.coro.get() = Some(coro);
            *self.yielder.get() = ptr::null();
            *self.closure.get() = closure;
            let tls = &mut *self.tls.get();
            tls.isolation = 0;
            tls.task_isolated = isolated;
            debug_assert!(tls.is_empty(), "a retired task left threadlocals");
            debug_assert!((*self.join_trap.get()).is_none(), "a retired task left trap state");
        }
        self.stack_bottom.store(stack.bottom, AtomicOrdering::Relaxed);
        self.stack_top.store(stack.top, AtomicOrdering::Relaxed);
        self.fiber.arm(stack);
        // The block was retired before its id returned to the free pool, so
        // `J_LIVE` is clear and no live handle matches `generation`.
        let prev = self.join_state.load(AtomicOrdering::Relaxed);
        debug_assert_eq!(prev & J_LIVE, 0, "armed a sync block still marked live");
        let generation = ((prev >> 32) as u32) & GEN_MASK;
        self.join_result.store(0, AtomicOrdering::Relaxed);
        self.join_state
            .store(join_gen_bits(generation) | J_LIVE, AtomicOrdering::Release);
        self.word.store(S_READY, AtomicOrdering::Release);
        generation
    }

    /// arm the block for a freshly spawned pith task whose coroutine stack and
    /// frame are set up lazily on the worker that claims and runs it. keeping
    /// stack pop, coroutine build, and stack recycle on the same worker keeps
    /// the stack L1-hot and avoids cross-thread `STACK_POOL` traffic.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn arm_lazy(&self, closure: i64) -> u32 {
        self.arm_lazy_with_isolation(closure, false)
    }

    pub(super) fn arm_lazy_with_isolation(&self, closure: i64, isolated: bool) -> u32 {
        // SAFETY: the id came off a free pool, so no task owns this block and
        // no thread touches its cells until the task is enqueued below.
        unsafe {
            *self.coro.get() = None;
            *self.yielder.get() = ptr::null();
            *self.closure.get() = closure;
            let tls = &mut *self.tls.get();
            tls.isolation = 0;
            tls.task_isolated = isolated;
            debug_assert!(tls.is_empty(), "a retired task left threadlocals");
            debug_assert!((*self.join_trap.get()).is_none(), "a retired task left trap state");
        }
        self.stack_bottom.store(0, AtomicOrdering::Relaxed);
        self.stack_top.store(0, AtomicOrdering::Relaxed);
        // The block was retired before its id returned to the free pool, so
        // `J_LIVE` is clear and no live handle matches `generation`.
        let prev = self.join_state.load(AtomicOrdering::Relaxed);
        debug_assert_eq!(prev & J_LIVE, 0, "armed a sync block still marked live");
        let generation = ((prev >> 32) as u32) & GEN_MASK;
        self.join_result.store(0, AtomicOrdering::Relaxed);
        self.join_state
            .store(join_gen_bits(generation) | J_LIVE, AtomicOrdering::Release);
        self.word.store(S_READY, AtomicOrdering::Release);
        generation
    }

    #[cfg(test)]
    pub(super) fn is_live(&self) -> bool {
        self.join_state.load(AtomicOrdering::Acquire) & J_LIVE != 0
    }

    pub(super) fn is_done_with_result(&self) -> Option<i64> {
        let state = self.join_state.load(AtomicOrdering::Acquire);
        if state & (J_LIVE | J_DONE) == (J_LIVE | J_DONE) {
            Some(self.join_result.load(AtomicOrdering::Relaxed))
        } else {
            None
        }
    }

    #[cfg(test)]
    pub(super) fn generation(&self) -> u32 {
        ((self.join_state.load(AtomicOrdering::Acquire) >> 32) as u32) & GEN_MASK
    }

    /// Lock-free fast-path claim for an already-completed task matching `expected_gen`.
    #[inline]
    pub(super) fn try_claim_done(&self, expected_gen: u64) -> ClaimOutcome {
        let mut state = self.join_state.load(AtomicOrdering::Acquire);
        loop {
            if (state & (J_GEN_MASK | J_LIVE)) != (expected_gen | J_LIVE) {
                return ClaimOutcome::Stale;
            }
            if state & J_DONE == 0 {
                return ClaimOutcome::Pending;
            }
            let result = self.join_result.load(AtomicOrdering::Relaxed);
            let next = next_join_gen_bits(state);
            match self.join_state.compare_exchange_weak(
                state,
                next,
                AtomicOrdering::AcqRel,
                AtomicOrdering::Acquire,
            ) {
                Ok(_) => {
                    if state & J_TRAPPED != 0 {
                        // SAFETY: we won the sole AcqRel retire CAS after `J_DONE | J_TRAPPED`
                        // was published with Release, and `free_id` has not run yet.
                        if let Some(trap) = unsafe { (*self.join_trap.get()).take() } {
                            return ClaimOutcome::Trapped(trap);
                        }
                    }
                    return ClaimOutcome::Done(result);
                }
                Err(observed) => state = observed,
            }
        }
    }

    /// Called while holding `self.join`: either claim a finished result, report
    /// a stale handle, or publish `J_WAITERS` so `finish_task` must acquire
    /// `self.join` before completing.
    pub(super) fn claim_or_mark_waiters(&self, expected_gen: u64) -> ClaimOutcome {
        let mut state = self.join_state.load(AtomicOrdering::Acquire);
        loop {
            if (state & (J_GEN_MASK | J_LIVE)) != (expected_gen | J_LIVE) {
                return ClaimOutcome::Stale;
            }
            if state & J_DONE != 0 {
                let result = self.join_result.load(AtomicOrdering::Relaxed);
                let next = next_join_gen_bits(state);
                match self.join_state.compare_exchange_weak(
                    state,
                    next,
                    AtomicOrdering::AcqRel,
                    AtomicOrdering::Acquire,
                ) {
                    Ok(_) => {
                        if state & J_TRAPPED != 0 {
                            // SAFETY: sole AcqRel retire CAS winner before `free_id`.
                            if let Some(trap) = unsafe { (*self.join_trap.get()).take() } {
                                return ClaimOutcome::Trapped(trap);
                            }
                        }
                        return ClaimOutcome::Done(result);
                    }
                    Err(observed) => state = observed,
                }
            } else if state & J_WAITERS != 0 {
                return ClaimOutcome::Pending;
            } else {
                match self.join_state.compare_exchange_weak(
                    state,
                    state | J_WAITERS,
                    AtomicOrdering::AcqRel,
                    AtomicOrdering::Acquire,
                ) {
                    Ok(_) => return ClaimOutcome::Pending,
                    Err(observed) => state = observed,
                }
            }
        }
    }

    /// Compute `(next_join_state, retired)` when transitioning a live task to done.
    #[inline]
    pub(super) fn next_finish_state(state: u64, clear_waiters: bool, trapped: bool) -> (u64, bool) {
        if state & J_DETACHED != 0 {
            (next_join_gen_bits(state), true)
        } else {
            let done_bits = if trapped { J_DONE | J_TRAPPED } else { J_DONE };
            if clear_waiters {
                ((state & !J_WAITERS) | done_bits, false)
            } else {
                (state | done_bits, false)
            }
        }
    }

    /// Publish completion while holding `self.join`, clearing `J_WAITERS` or
    /// retiring immediately if detached. Returns `true` when the block retired.
    pub(super) fn publish_done_under_lock(&self, trapped: bool) -> bool {
        let mut cur = self.join_state.load(AtomicOrdering::Acquire);
        loop {
            if cur & J_LIVE == 0 {
                return false;
            }
            let (next, retired) = Self::next_finish_state(cur, true, trapped);
            match self.join_state.compare_exchange_weak(
                cur,
                next,
                AtomicOrdering::AcqRel,
                AtomicOrdering::Acquire,
            ) {
                Ok(_) => return retired,
                Err(observed) => cur = observed,
            }
        }
    }

    /// Mark a live task detached, or retire it immediately if already done.
    /// Returns `true` when the caller should return the task id to the free pool.
    pub(super) fn try_detach(&self, expected_gen: u64) -> bool {
        let mut state = self.join_state.load(AtomicOrdering::Acquire);
        loop {
            if (state & (J_GEN_MASK | J_LIVE)) != (expected_gen | J_LIVE) {
                return false;
            }
            if state & J_DONE != 0 {
                let next = next_join_gen_bits(state);
                match self.join_state.compare_exchange_weak(
                    state,
                    next,
                    AtomicOrdering::AcqRel,
                    AtomicOrdering::Acquire,
                ) {
                    Ok(_) => {
                        if state & J_TRAPPED != 0 {
                            // SAFETY: sole AcqRel retire CAS winner before `free_id`.
                            if let Some(trap) = unsafe { (*self.join_trap.get()).take() } {
                                crate::failure::log_detached_task_trap(&trap);
                            }
                        }
                        return true;
                    }
                    Err(observed) => state = observed,
                }
                continue;
            }
            if state & J_DETACHED != 0 {
                return false;
            }
            match self.join_state.compare_exchange_weak(
                state,
                state | J_DETACHED,
                AtomicOrdering::AcqRel,
                AtomicOrdering::Acquire,
            ) {
                Ok(_) => return false,
                Err(observed) => state = observed,
            }
        }
    }
}

pub(super) enum ClaimOutcome {
    Done(i64),
    Trapped(Box<crate::failure::TaskTrap>),
    Stale,
    Pending,
}

/// arena geometry: chunks of `ARENA_CHUNK` blocks hang off a fixed spine of
/// `ARENA_SPINE` chunk pointers. chunks are allocated on demand and never
/// freed or moved, which is what lets `wake` reach a block with index math
/// and no lock. the spine bounds the live task count at 2M; every live green
/// task also owns a 1 MiB coroutine stack, so real programs exhaust address
/// space long before this bound, and hitting it is a fatal runtime error
/// rather than a silent corruption.
pub(super) const ARENA_CHUNK: usize = 256;
pub(super) const ARENA_SPINE: usize = 8192;

/// the arena of per-task sync blocks, indexed by task id.
pub(super) struct SyncArena {
    /// chunk pointers, null until a task id in that chunk's range first exists.
    pub(super) spine: Box<[AtomicPtr<SyncBlock>]>,
}

impl SyncArena {
    pub(super) fn new() -> SyncArena {
        SyncArena {
            spine: (0..ARENA_SPINE)
                .map(|_| AtomicPtr::new(ptr::null_mut()))
                .collect(),
        }
    }

    /// the sync block for `id`, or `None` when no task with that index has
    /// ever existed. a garbage id (the reactor probing an id far beyond any
    /// real task, say) must read as "no task", never allocate.
    pub(super) fn get(&self, id: TaskId) -> Option<&SyncBlock> {
        let chunk = self.spine.get(id / ARENA_CHUNK)?.load(AtomicOrdering::Acquire);
        if chunk.is_null() {
            return None;
        }
        // SAFETY: a non-null chunk pointer is an immortal allocation of
        // ARENA_CHUNK blocks (see `ensure`), and the offset is in range.
        Some(unsafe { &*chunk.add(id % ARENA_CHUNK) })
    }

    /// the sync block for `id`, allocating its chunk on first use. spawn-path
    /// only; the hot paths use `get`.
    pub(super) fn ensure(&self, id: TaskId) -> &SyncBlock {
        let Some(slot) = self.spine.get(id / ARENA_CHUNK) else {
            runtime_fatal!(
                "green task index {id} exceeds the sync arena bound of {}",
                ARENA_CHUNK * ARENA_SPINE
            )
        };
        let mut chunk = slot.load(AtomicOrdering::Acquire);
        if chunk.is_null() {
            let fresh: Box<[SyncBlock]> = (0..ARENA_CHUNK).map(|_| SyncBlock::new()).collect();
            let fresh = Box::into_raw(fresh) as *mut SyncBlock;
            match slot.compare_exchange(
                ptr::null_mut(),
                fresh,
                AtomicOrdering::AcqRel,
                AtomicOrdering::Acquire,
            ) {
                // installed: the chunk is now immortal (never freed or moved).
                Ok(_) => chunk = fresh,
                // a racing spawner installed the chunk first; free ours.
                Err(existing) => {
                    // SAFETY: `fresh` came from Box::into_raw above and was
                    // never shared.
                    let unused = unsafe {
                        Box::from_raw(std::ptr::slice_from_raw_parts_mut(fresh, ARENA_CHUNK))
                    };
                    drop(unused);
                    chunk = existing;
                }
            }
        }
        // SAFETY: as in `get`.
        unsafe { &*chunk.add(id % ARENA_CHUNK) }
    }
}

/// the sync block for `id`, or `None` for an index that has never held a task.
pub(super) fn sync_block(id: TaskId) -> Option<&'static SyncBlock> {
    scheduler().sync.get(id)
}

/// the immortal `io_outcome` cell inside task `id`'s `SyncBlock`, or `None`
/// for an index that has never held a task.
pub(crate) fn io_outcome_slot(id: TaskId) -> Option<&'static AtomicU64> {
    sync_block(id).map(|block| &block.io_outcome)
}

/// the same for the words of a wait that `parking` hands out.
pub(crate) fn sleeper_words(id: TaskId) -> Option<&'static SleeperWords> {
    sync_block(id).map(|block| &block.sleeper)
}

/// where task ids come from. an id names one block of the sync arena for as
/// long as a task holds it; retiring the task returns the id to a pool for the
/// next spawn. a worker keeps a pool of its own (`WorkerCache::ids`), so a
/// spawn and the await that retires the task usually touch no shared state;
/// a thread that is not a worker, or a worker whose pool ran dry or filled
/// up, uses the shared pool here. when both are empty a spawn claims a fresh
/// run of `ARENA_CHUNK` ids.
pub(super) static SHARED_IDS: CacheLine<Mutex<Vec<TaskId>>> = CacheLine(Mutex::new(Vec::new()));
static SHARED_IDS_LEN: CacheLine<AtomicUsize> = CacheLine(AtomicUsize::new(0));
pub(super) static NEXT_ID_CHUNK: AtomicUsize = AtomicUsize::new(0);

/// how many free ids a worker keeps before it hands the rest to the shared
/// pool. a worker that retires more tasks than it spawns (a consumer of
/// detached tasks) would otherwise hold ids its peers need.
pub(super) const WORKER_IDS_MAX: usize = 2 * ARENA_CHUNK;
const SHARED_IDS_LOW_WATER: usize = 64;
const WORKER_IDS_REFILL: usize = 32;

const OS_IDS_MAX: usize = 128;

#[inline]
fn is_os_thread_cache_eligible() -> bool {
    cache_owner().is_none() && current_worker().is_none()
}

/// an id for a new task.
pub(super) fn alloc_id() -> TaskId {
    if let Some(Some(id)) = with_own_cache(|cache| cache.ids.pop()) {
        return id;
    }
    let os_eligible = is_os_thread_cache_eligible();
    if os_eligible {
        if let Some(Some(id)) =
            crate::runtime_core::pool::with_os_green_cache(|ids, _| ids.pop())
        {
            return id;
        }
    }
    if SHARED_IDS_LEN.load(AtomicOrdering::Relaxed) > 0 {
        let mut extra = [0usize; WORKER_IDS_REFILL];
        let mut extra_len = 0usize;
        let can_cache = cache_owner().is_some() || os_eligible;
        let taken = {
            let mut shared = lock_ids();
            let first = shared.pop();
            if first.is_some() && can_cache {
                let want = (WORKER_IDS_REFILL - 1).min(shared.len());
                if want > 0 {
                    let split_at = shared.len() - want;
                    for id in shared.drain(split_at..) {
                        extra[extra_len] = id;
                        extra_len += 1;
                    }
                }
            }
            SHARED_IDS_LEN.store(shared.len(), AtomicOrdering::Relaxed);
            first
        };
        if extra_len > 0 {
            let slice = &extra[..extra_len];
            let cached = with_own_cache(|cache| cache.ids.extend_from_slice(slice)).is_some()
                || (os_eligible
                    && crate::runtime_core::pool::with_os_green_cache(|ids, _| {
                        ids.extend_from_slice(slice);
                    })
                    .is_some());
            if !cached {
                return_ids_to_shared(slice.iter().copied());
            }
        }
        if let Some(id) = taken {
            return id;
        }
    }
    let chunk = NEXT_ID_CHUNK.fetch_add(1, AtomicOrdering::Relaxed);
    let first = chunk * ARENA_CHUNK;
    // allocate the chunk's blocks before any of its ids is handed out.
    scheduler().sync.ensure(first);
    // reversed, so the lowest id is handed out first.
    let rest = (first + 1..first + ARENA_CHUNK).rev();
    if with_own_cache(|cache| cache.ids.extend(rest.clone())).is_none() {
        let mut shared = lock_ids();
        shared.extend(rest);
        SHARED_IDS_LEN.store(shared.len(), AtomicOrdering::Relaxed);
    }
    first
}

/// give a retired task's id back for reuse.
///
/// the fast path pushes onto this worker's (or non-worker OS thread's) local
/// freelist without touching `SHARED_IDS` or zeroing a spill buffer on the
/// stack; batch spills are outlined to cold helpers using `MaybeUninit`.
pub(super) fn free_id(id: TaskId) {
    let worker_kept = with_own_cache(|cache| {
        let len = cache.ids.len();
        if len < 16
            || (len < WORKER_IDS_MAX
                && SHARED_IDS_LEN.load(AtomicOrdering::Relaxed) >= SHARED_IDS_LOW_WATER)
        {
            cache.ids.push(id);
            true
        } else {
            false
        }
    });
    match worker_kept {
        Some(true) => return,
        Some(false) => {
            free_id_worker_spill(id);
            return;
        }
        None => {}
    }
    if is_os_thread_cache_eligible() {
        match crate::runtime_core::pool::with_os_green_cache(|ids, _| {
            if ids.len() < OS_IDS_MAX {
                ids.push(id);
                true
            } else {
                false
            }
        }) {
            Some(true) => return,
            Some(false) => {
                free_id_os_spill(id);
                return;
            }
            None => {}
        }
    }
    free_id_shared_slow(id);
}

#[cold]
#[inline(never)]
fn free_id_worker_spill(id: TaskId) {
    let mut spill_buf = [std::mem::MaybeUninit::<TaskId>::uninit(); WORKER_IDS_MAX + 1];
    if let Some(spilled_len) = with_own_cache(|cache| {
        if SHARED_IDS_LEN.load(AtomicOrdering::Relaxed) < SHARED_IDS_LOW_WATER
            && cache.ids.len() >= 16
        {
            let split_at = cache.ids.len() / 2;
            let mut n = 0usize;
            for x in cache.ids.drain(split_at..) {
                spill_buf[n].write(x);
                n += 1;
            }
            spill_buf[n].write(id);
            n + 1
        } else if cache.ids.len() < WORKER_IDS_MAX {
            cache.ids.push(id);
            0
        } else {
            let split_at = cache.ids.len().saturating_sub(ARENA_CHUNK);
            let mut n = 0usize;
            for x in cache.ids.drain(split_at..) {
                spill_buf[n].write(x);
                n += 1;
            }
            cache.ids.push(id);
            n
        }
    }) {
        if spilled_len > 0 {
            // SAFETY: `spill_buf[..spilled_len]` was initialized in the drain loop above.
            return_ids_to_shared(
                spill_buf[..spilled_len]
                    .iter()
                    .map(|slot| unsafe { slot.assume_init() }),
            );
        }
        return;
    }
    free_id_shared_slow(id);
}

#[cold]
#[inline(never)]
fn free_id_os_spill(id: TaskId) {
    let mut spill_buf = [std::mem::MaybeUninit::<TaskId>::uninit(); OS_IDS_MAX + 1];
    if let Some(spilled_len) = crate::runtime_core::pool::with_os_green_cache(|ids, _| {
        if ids.len() < OS_IDS_MAX {
            ids.push(id);
            0
        } else {
            let split_at = ids.len() / 2;
            let mut n = 0usize;
            for x in ids.drain(split_at..) {
                spill_buf[n].write(x);
                n += 1;
            }
            ids.push(id);
            n
        }
    }) {
        if spilled_len > 0 {
            // SAFETY: `spill_buf[..spilled_len]` was initialized in the drain loop above.
            return_ids_to_shared(
                spill_buf[..spilled_len]
                    .iter()
                    .map(|slot| unsafe { slot.assume_init() }),
            );
        }
        return;
    }
    free_id_shared_slow(id);
}

#[cold]
#[inline(never)]
fn free_id_shared_slow(id: TaskId) {
    let mut shared = lock_ids();
    shared.push(id);
    SHARED_IDS_LEN.store(shared.len(), AtomicOrdering::Relaxed);
}

pub(super) fn return_ids_to_shared(ids: impl IntoIterator<Item = TaskId>) {
    let mut shared = lock_ids();
    shared.extend(ids);
    SHARED_IDS_LEN.store(shared.len(), AtomicOrdering::Relaxed);
}

pub(super) fn lock_ids() -> MutexGuard<'static, Vec<TaskId>> {
    crate::sync::lock(&SHARED_IDS)
}

/// the coroutine type every task runs: no input/yield, returns the pith result
/// as an `i64`.
pub(super) type TaskCoroutine = Coroutine<(), (), i64>;

/// the yielder handed to a task's coroutine body. a green task suspends itself
/// through this (see `park_current`); `Coroutine<(), (), i64>` yields `()`.
pub(super) type TaskYielder = Yielder<(), ()>;

/// a coroutine wrapped so it can move between the spawning thread and the worker
/// that runs it. corosensei makes `Coroutine` `!Send` because, in general,
/// arbitrary data may live on a *suspended* coroutine's stack and it cannot
/// prove that data is `Send`.
///
/// a task suspends mid-run with live pith stack, so the manual `Send` rests on
/// the hand-over discipline in the placement section of the module doc: a
/// coroutine crosses threads only while it is off-CPU and held by exactly one
/// thread, and nothing it holds is tied to the thread it last ran on.
///
/// - a *fresh* task's coroutine has never resumed; it captures only the
///   closure handle, an `i64`. fresh tasks are stealable.
/// - a *parked* task's coroutine sits in its block, in no queue, and the
///   waker that wins the Parked -> Ready CAS is its only holder until it is
///   enqueued.
/// - a *ready* task popped off a pinned queue by a thief is held by that
///   thief alone (see `steal_pinned`).
///
/// what the stack holds across a park is pith handles and runtime values,
/// none of them derived from the parking thread. the accessor notes above
/// `current_task` are the rule that keeps it so, and
/// `tooling/check_tls_barriers.sh` checks the built archive for it.
///
/// the invariant is enforced by the scheduler's claim protocol, not the type
/// system.
pub(super) struct SendCoroutine(pub(super) TaskCoroutine);

// SAFETY: a coroutine only ever changes threads while off-CPU and held by one
// thread (fresh and stealable, Parked and claimed by its waker through the
// scheduling word's CAS, or Ready and popped off a pinned queue by a thief),
// and nothing on a suspended stack is derived from the thread it last ran on
// (see the type doc and the accessor block above `current_task`).
unsafe impl Send for SendCoroutine {}

/// slow-path join waiter queues: touched only when a green awaiter must park
/// or an OS-thread awaiter must block on `joined`. completion metadata
/// (`generation`, `live`, `done`, `detached`, `result`) lives lock-free on
/// `SyncBlock::join_state` and `SyncBlock::join_result`.
#[derive(Default)]
pub(super) struct JoinWaiters {
    /// green tasks parked in `green_await` on this one.
    pub(super) awaiters: Vec<TaskId>,
    /// os-thread awaiters blocked on `joined`. completion signals the condvar
    /// only when this is non-zero.
    pub(super) blocked: u32,
}

pub(super) fn lock_join(lock: &Mutex<JoinWaiters>) -> MutexGuard<'_, JoinWaiters> {
    crate::sync::lock(lock)
}

