//! Waiter, deadline heap, and per-poller fd registration state.

use super::backend::SysPoller;
use super::{lock_inner, Poller};
use crate::int_hash::IntMap;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::mem::MaybeUninit;
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Platform-neutral readiness/armed direction bits shared by epoll and kqueue.
pub(super) const READY_READ: u8 = 1 << 0;
pub(super) const READY_WRITE: u8 = 1 << 1;

/// Stack-backed buffer of task IDs to wake after releasing a poller lock,
/// spilling to a heap `Vec` only when more than 128 tasks wake in one batch.
/// Uses `MaybeUninit` for the inline array to avoid zero-filling 1 KiB per poll.
pub(super) const WAKE_BUF_INLINE: usize = 128;

pub(super) struct WakeBuf {
    inline: [MaybeUninit<usize>; WAKE_BUF_INLINE],
    len: usize,
    overflow: Vec<usize>,
}

impl WakeBuf {
    #[inline]
    pub(super) fn new() -> Self {
        Self {
            inline: [const { MaybeUninit::uninit() }; WAKE_BUF_INLINE],
            len: 0,
            overflow: Vec::new(),
        }
    }

    #[inline]
    pub(super) fn push(&mut self, task: usize) {
        if self.len < WAKE_BUF_INLINE {
            self.inline[self.len].write(task);
            self.len += 1;
        } else {
            self.overflow.push(task);
        }
    }

    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub(super) fn for_each(&self, mut f: impl FnMut(usize)) {
        for slot in &self.inline[..self.len] {
            // SAFETY: `self.inline[..self.len]` was initialized by `push`.
            f(unsafe { slot.assume_init() });
        }
        for &task in &self.overflow {
            f(task);
        }
    }

    #[cfg(test)]
    pub(super) fn into_vec(self) -> Vec<usize> {
        let mut out = Vec::with_capacity(self.len + self.overflow.len());
        self.for_each(|task| out.push(task));
        out
    }
}

/// Monotonic epoch for packing `Instant` deadlines into `Poller::nearest_deadline_ns`
/// (`nanos_since_epoch + 1`, with `0` meaning "no deadlines").
fn deadline_epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// Encode `at` as `nanos_since_epoch + 1` (always `>= 1`).
#[inline]
pub(super) fn instant_to_ns(at: Instant) -> u64 {
    let nanos = at.saturating_duration_since(deadline_epoch()).as_nanos();
    nanos.min(u64::MAX as u128 - 1) as u64 + 1
}

/// Current monotonic time encoded in the same `nanos_since_epoch + 1` units.
#[inline]
pub(super) fn now_ns() -> u64 {
    instant_to_ns(Instant::now())
}

/// which readiness a task waits for on an fd. one fd can carry a read waiter and
/// a write waiter at once.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) enum Interest {
    Read,
    Write,
}

impl Interest {
    /// the direction bit for this interest in `FdReg::ready` and `FdReg::armed`.
    pub(super) const fn ready_bit(self) -> u8 {
        match self {
            Interest::Read => READY_READ,
            Interest::Write => READY_WRITE,
        }
    }
}

/// outcome of registering an I/O wait on the reactor backend.
pub(super) enum RegisterOutcome {
    /// A buffered edge already satisfied this wait; caller retries immediately.
    Ready,
    /// Waiter registered with poller sequence `seq` and task outcome sequence
    /// `outcome_seq`; caller must park.
    Parked { seq: u64, outcome_seq: u64 },
    /// The reactor refused the fd (e.g. EBADF/EPERM/EINVAL/ENOMEM); caller must NOT park.
    Failed,
}

// outcome of a wait, stored inside the waiting task's immortal
// `SyncBlock::io_outcome` cell as `(outcome_seq << 2) | state`. it starts
// `PENDING`; whichever poller path handles the waiter first flips it to a
// terminal value with a compare-exchange, so a readiness, a timeout and a
// close racing on the same waiter resolve it once, and a stale waiter from an
// earlier wait (or prior task) can never match a later `outcome_seq`.
pub(super) const PENDING: u64 = 0;
pub(super) const READY: u64 = 1;
pub(super) const TIMED_OUT: u64 = 2;
/// the fd was closed out from under a still-parked waiter (see `on_close`). the
/// woken task reports it as an I/O error so its read/write unwinds cleanly
/// instead of hanging or retrying a syscall on a dead fd.
pub(super) const CLOSED: u64 = 3;
pub(super) const STATE_MASK: u64 = 0b11;
pub(super) const SEQ_SHIFT: u32 = 2;
const OUTCOME_SEQ_MASK: u64 = u64::MAX >> SEQ_SHIFT;

#[inline]
pub(super) const fn pack_outcome(outcome_seq: u64, state: u64) -> u64 {
    (outcome_seq << SEQ_SHIFT) | (state & STATE_MASK)
}

/// Arm `outcome` with the next 62-bit monotonic wait sequence in `PENDING`
/// state, returning that sequence number.
#[inline]
pub(super) fn arm_outcome(outcome: &AtomicU64) -> u64 {
    let prev = outcome.load(AtomicOrdering::Relaxed);
    let next_seq = (prev >> SEQ_SHIFT).wrapping_add(1) & OUTCOME_SEQ_MASK;
    outcome.store(pack_outcome(next_seq, PENDING), AtomicOrdering::Release);
    next_seq
}

/// one blocked task waiting on an (fd, interest).
pub(super) struct Waiter {
    /// green task id, passed straight to `green::wake`.
    pub(super) task: usize,
    /// poller-local registration id, used to match a heap deadline entry or
    /// spurious-wake removal back to the exact waiter.
    pub(super) seq: u64,
    /// 62-bit monotonic wait sequence packed into `outcome`.
    pub(super) outcome_seq: u64,
    /// immortal result cell (`SyncBlock::io_outcome`); the poller CASes
    /// `(outcome_seq, PENDING)` to `READY`, `TIMED_OUT` or `CLOSED` before
    /// waking the task, which reads it back after `park_current` returns.
    pub(super) outcome: &'static AtomicU64,
}

impl Waiter {
    /// flip the outcome from `PENDING` to `result` and queue the task to wake.
    /// a waiter another path already resolved (or whose `outcome_seq` has
    /// moved on) is left alone, so a readiness, a timeout and a close racing
    /// on one waiter resolve it exactly once.
    #[inline]
    pub(super) fn resolve(&self, result: u64, to_wake: &mut WakeBuf) {
        let expected = pack_outcome(self.outcome_seq, PENDING);
        let desired = pack_outcome(self.outcome_seq, result);
        if self
            .outcome
            .compare_exchange(
                expected,
                desired,
                AtomicOrdering::AcqRel,
                AtomicOrdering::Acquire,
            )
            .is_ok()
        {
            to_wake.push(self.task);
        }
    }
}

/// what a heap entry resolves when it expires: an fd wait that carried a
/// timeout, or a pure timer with no fd at all (a green task sleeping). the two
/// are distinct variants, rather than a sentinel fd smuggled through the io
/// shape, so the fd code (`register_io`, `on_close`) can never be handed a
/// value that is not a real fd.
pub(super) enum DeadlineTarget {
    Io { fd: RawFd, interest: Interest },
    Timer,
}

/// a finite-timeout registration, ordered by instant for the min-heap.
pub(super) struct Deadline {
    pub(super) at: Instant,
    pub(super) seq: u64,
    pub(super) target: DeadlineTarget,
}

// order deadlines by time (then seq) so a `BinaryHeap<Reverse<Deadline>>` pops the
// soonest first.
impl PartialEq for Deadline {
    fn eq(&self, other: &Self) -> bool {
        self.at == other.at && self.seq == other.seq
    }
}
impl Eq for Deadline {}
impl Ord for Deadline {
    fn cmp(&self, other: &Self) -> Ordering {
        self.at.cmp(&other.at).then(self.seq.cmp(&other.seq))
    }
}
impl PartialOrd for Deadline {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// one fd in a poller's reactor set. an fd is present in `Inner::fds` while it
/// is armed in the reactor. `ready` holds the direction bits (`READY_READ` /
/// `READY_WRITE`) of edges that arrived while no task waited in that direction;
/// the next wait in that direction consumes its bit instead of parking. `armed`
/// tracks which directions have been added to the kernel reactor (both at once
/// on epoll; lazily per direction on kqueue).
pub(super) struct FdReg {
    pub(super) ready: u8,
    pub(super) armed: u8,
}

/// one poller's registry, behind its mutex. the maps are keyed by fd numbers
/// and sequence numbers, so they use the runtime's integer hasher; siphash
/// would run inside the lock on every park and wake.
pub(super) struct Inner {
    pub(super) waiters: IntMap<(RawFd, Interest), Vec<Waiter>>,
    pub(super) fds: IntMap<RawFd, FdReg>,
    /// how many tasks are in `waiters`. an fd with nobody waiting on it gives a
    /// poll nothing to wake, so only a waiter makes the registry busy; an edge
    /// on an idle fd stays queued in the kernel until a poll collects it.
    pub(super) waiting: usize,
    pub(super) deadlines: BinaryHeap<std::cmp::Reverse<Deadline>>,
    /// sleeping tasks, keyed by the seq of their heap entry. a timer has no
    /// (fd, interest) to key on, and giving it its own map keeps it out of
    /// `waiters`, where everything is fd-shaped.
    pub(super) timers: IntMap<u64, Waiter>,
    pub(super) next_seq: u64,
    /// the heap size at which the next push first drops the entries whose
    /// waits have ended. see `push_deadline`.
    compact_at: usize,
}

/// the smallest heap `push_deadline` compacts: below it the stale entries
/// cost less than the scan that would drop them.
pub(super) const DEADLINE_COMPACT_MIN: usize = 1024;

/// whether a deadline entry still has a wait to time out. a wait that
/// fired ready, or was closed, left its entry behind in the heap.
fn deadline_is_live(
    timers: &IntMap<u64, Waiter>,
    waiters: &IntMap<(RawFd, Interest), Vec<Waiter>>,
    deadline: &Deadline,
) -> bool {
    match deadline.target {
        DeadlineTarget::Timer => timers.contains_key(&deadline.seq),
        DeadlineTarget::Io { fd, interest } => waiters
            .get(&(fd, interest))
            .is_some_and(|list| list.iter().any(|w| w.seq == deadline.seq)),
    }
}

impl Inner {
    pub(super) fn new() -> Self {
        Inner {
            waiters: IntMap::default(),
            fds: IntMap::default(),
            waiting: 0,
            deadlines: BinaryHeap::new(),
            timers: IntMap::default(),
            next_seq: 0,
            compact_at: DEADLINE_COMPACT_MIN,
        }
    }

    /// add a deadline to the heap. a wait that ends before its deadline
    /// leaves its entry in the heap until the deadline passes, so a server
    /// that gives every read a 5 s timeout kept five seconds of requests
    /// there: hundreds of megabytes across the workers, and a pop that walked
    /// a heap far larger than the cache. so once the heap reaches
    /// `compact_at`, the push compacts stale entries in-place with `retain`
    /// (zero heap allocation) and sets the next threshold at twice what is
    /// left, which keeps the heap within a small multiple of the live waits
    /// for a constant amortized cost per push.
    pub(super) fn push_deadline(&mut self, deadline: Deadline) {
        if self.deadlines.len() >= self.compact_at {
            let timers = &self.timers;
            let waiters = &self.waiters;
            self.deadlines
                .retain(|entry| deadline_is_live(timers, waiters, &entry.0));
            self.compact_at = (2 * self.deadlines.len()).max(DEADLINE_COMPACT_MIN);
        }
        self.deadlines.push(std::cmp::Reverse(deadline));
    }

    /// record in `busy` and `nearest_deadline_ns` whether this registry has
    /// anything a poll could find and when its soonest deadline expires.
    /// called at the end of every locked change.
    pub(super) fn publish(&self, busy: &AtomicBool, nearest_deadline_ns: &AtomicU64) {
        let any = self.waiting > 0 || !self.deadlines.is_empty() || !self.timers.is_empty();
        busy.store(any, AtomicOrdering::SeqCst);
        let nearest = match self.deadlines.peek() {
            Some(top) => instant_to_ns(top.0.at),
            None => 0,
        };
        nearest_deadline_ns.store(nearest, AtomicOrdering::Release);
    }

    /// a fresh registration id for a waiter and its heap entry.
    pub(super) fn take_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }

    /// add a waiter for `(fd, interest)`.
    pub(super) fn push_waiter(&mut self, fd: RawFd, interest: Interest, waiter: Waiter) {
        self.waiters.entry((fd, interest)).or_default().push(waiter);
        self.waiting += 1;
    }

    /// remove a specific waiter by `(fd, interest, seq)` if still present
    /// (for cleaning up after a spurious wake so no stale waiter remains).
    pub(super) fn remove_waiter(&mut self, fd: RawFd, interest: Interest, seq: u64) {
        let mut empty = false;
        if let Some(list) = self.waiters.get_mut(&(fd, interest)) {
            if let Some(idx) = list.iter().position(|w| w.seq == seq) {
                list.swap_remove(idx);
                self.waiting -= 1;
            }
            empty = list.is_empty();
        }
        if empty {
            self.waiters.remove(&(fd, interest));
        }
    }
}
/// the registration half of `sleep_task`, split out so it can be exercised
/// without a live coroutine to suspend. pushes a timer deadline and its waiter
/// under the lock, and returns their registration id.
pub(super) fn register_timer(
    poller: &Poller,
    at: Instant,
    task: usize,
    outcome_seq: u64,
    outcome: &'static AtomicU64,
) -> u64 {
    let mut inner = lock_inner(poller);
    let seq = inner.take_seq();
    inner.timers.insert(
        seq,
        Waiter {
            task,
            seq,
            outcome_seq,
            outcome,
        },
    );
    inner.push_deadline(Deadline {
        at,
        seq,
        target: DeadlineTarget::Timer,
    });
    inner.publish(&poller.busy, &poller.nearest_deadline_ns);
    seq
}

/// the reactor wait duration for one blocking poll: `cap`, or less if a
/// deadline is due sooner (`Duration::ZERO` if one is already due).
/// Lock-free: only this worker pushes deadlines onto its own poller.
pub(super) fn next_wait_duration(poller: &Poller, cap: Duration) -> Duration {
    let nearest = poller.nearest_deadline_ns.load(AtomicOrdering::Acquire);
    if nearest == 0 {
        return cap;
    }
    let now = now_ns();
    if nearest <= now {
        return Duration::ZERO;
    }
    cap.min(Duration::from_nanos(nearest - now))
}

/// take all waiters for `(fd, interest)`, mark each ready, and queue it to wake.
/// returns whether there were any. the emptied list stays in the map, so the
/// next wait on the fd, which on a keep-alive connection comes a request later,
/// reuses its allocation; on_close (or orphan self-disarm) removes it.
pub(super) fn take_ready(
    inner: &mut Inner,
    fd: RawFd,
    interest: Interest,
    to_wake: &mut WakeBuf,
) -> bool {
    let Some(waiters) = inner.waiters.get_mut(&(fd, interest)) else {
        return false;
    };
    if waiters.is_empty() {
        return false;
    }
    inner.waiting -= waiters.len();
    for w in waiters.drain(..) {
        w.resolve(READY, to_wake);
    }
    true
}

/// Dispatch platform-neutral readiness bits (`READY_READ` / `READY_WRITE`) for
/// `fd`: wake any parked waiters for each signaled direction, or store the bit
/// in `FdReg::ready` when nobody is currently waiting.
///
/// Orphan self-disarm: if neither direction had a waiter to wake AND both read
/// and write waiter lists on this poller are empty, and `fd_handle::last_poller`
/// reports that another worker now owns `fd`, remove `fd` from this poller's
/// `fds`, disarm it from the OS reactor, and clear this worker's bit in
/// `POLLER_MASK[fd]` — zero cross-worker locking!
pub(super) fn dispatch_ready(
    sys: &SysPoller,
    worker_index: usize,
    inner: &mut Inner,
    fd: RawFd,
    ready_bits: u8,
    to_wake: &mut WakeBuf,
) {
    let mut woke_any = false;
    for interest in [Interest::Read, Interest::Write] {
        let bit = interest.ready_bit();
        if ready_bits & bit == 0 {
            continue;
        }
        if take_ready(inner, fd, interest, to_wake) {
            woke_any = true;
            continue;
        }
        if let Some(reg) = inner.fds.get_mut(&fd) {
            reg.ready |= bit;
        }
    }
    if !woke_any {
        let has_read = inner
            .waiters
            .get(&(fd, Interest::Read))
            .is_some_and(|v| !v.is_empty());
        let has_write = inner
            .waiters
            .get(&(fd, Interest::Write))
            .is_some_and(|v| !v.is_empty());
        if !has_read && !has_write {
            if let Some(other) = crate::fd_handle::last_poller(fd) {
                if other != worker_index {
                    inner.waiters.remove(&(fd, Interest::Read));
                    inner.waiters.remove(&(fd, Interest::Write));
                    if let Some(reg) = inner.fds.remove(&fd) {
                        sys.disarm_fd(fd, reg.armed);
                        crate::fd_handle::clear_poller(fd, worker_index);
                    }
                }
            }
        }
    }
}

/// pop every deadline at or before `now`, mark the matching still-pending waiter
/// timed out, remove it, and queue it to wake. a stale heap entry (its waiter
/// already fired ready and was removed) simply matches nothing. a timer entry
/// has no fd, so it wakes its sleeper directly and never touches epoll.
pub(super) fn collect_expired(inner: &mut Inner, now: Instant, to_wake: &mut WakeBuf) {
    while let Some(top) = inner.deadlines.peek() {
        if top.0.at > now {
            break;
        }
        let Some(std::cmp::Reverse(Deadline { seq, target, .. })) = inner.deadlines.pop() else {
            break;
        };

        match target {
            DeadlineTarget::Timer => {
                // a sleep expiring is its success case; resolving through the
                // same compare-exchange keeps the resolve-once discipline even
                // though nothing else currently races for a timer.
                if let Some(w) = inner.timers.remove(&seq) {
                    w.resolve(TIMED_OUT, to_wake);
                }
            }
            DeadlineTarget::Io { fd, interest } => {
                if let Some(waiters) = inner.waiters.get_mut(&(fd, interest)) {
                    if let Some(pos) = waiters.iter().position(|w| w.seq == seq) {
                        let w = waiters.remove(pos);
                        inner.waiting -= 1;
                        w.resolve(TIMED_OUT, to_wake);
                        if waiters.is_empty() {
                            inner.waiters.remove(&(fd, interest));
                        }
                    }
                }
            }
        }
    }
}
