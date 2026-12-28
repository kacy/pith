//! fd-backed handles that carry liveness.
//!
//! a raw descriptor number is not safe to hand to the language as a socket or
//! pipe handle. the kernel hands a closed fd's number to the very next `open`,
//! `accept` or `pipe` anywhere in the process, so a task still holding the old
//! number talks to whatever took it: it reads another connection's bytes, or
//! writes over them, with nothing to object. a close racing a read on the same
//! connection is the ordinary way to get there, and without this module every
//! std type that wraps a socket would have to coordinate around it by hand
//! (`shutdown` first, wait for the reader, then close).
//!
//! the handle the language holds is `(generation << 32) | fd`: the number
//! plus a per-number generation that changes every time the number is opened,
//! the same shape task handles have. a stale handle names a generation that is
//! gone, so a call on it fails with an ordinary error instead of reaching the
//! syscall. that alone leaves a window between the check and the syscall, so
//! the handle also counts its users: a call holds a `Guard` for the whole of
//! its syscall, including any park in the reactor, and a close that finds
//! users still inside marks the handle dead, wakes them, and leaves the
//! `close(2)` itself to the last one out. the number therefore cannot be
//! recycled while any syscall is in flight on it, and a syscall never lands on
//! an fd the handle did not name.
//!
//! ## the slot
//!
//! one `AtomicU64` per fd number, allocated in chunks on first use, holds the
//! number's whole state:
//!
//! ```text
//!   bits 62..32  generation of the most recent open on this number
//!   bit  31      live: the handle for that generation has not been closed
//!   bit  30      kind: 0 a socket, 1 a pipe
//!   bit  29      opened: the number has had a handle at some point
//!   bit  28      shutdown: `pith_tcp_shutdown` has been called on this handle
//!   bits 27..0   users: calls currently holding a guard
//! ```
//!
//! every transition is one atomic operation on that word, which is what keeps
//! a close and a release racing on the same number to exactly one `close(2)`.
//! the check on the hot path is one load and one compare-exchange to take the
//! guard, and one `fetch_sub` to drop it.
//!
//! a handle's generation starts at zero, so the first handle on a number is
//! the number itself (the encoding task handles use for the same reason),
//! except on fd 0, whose handle would be the "no handle" value and so starts
//! at one. generations wrap at 2^31 and never collide in practice: a number
//! would have to be opened two billion times while one stale handle was kept.
//!
//! ## deadlines
//!
//! a socket can also carry a read deadline and a write deadline: an instant
//! after which a call that would wait gives up instead (see
//! `fdio::WaitBudget`). they live in two more tables of the same shape, one
//! word per number, allocated only when a deadline is first set near that
//! number. `open` clears both, so a new connection never inherits the
//! deadline of the one that held its number before, and a deadline is set
//! through a guard, so the number cannot be recycled between the generation
//! check and the store.
//!
//! regular files are not here. `host_fs` keys them by a counter that never
//! recycles and holds the `File` itself, so a stale file handle already fails
//! to resolve; and fd 0, 1 and 2 belong to the process for its whole life and
//! are never closed, so the terminal reads them raw.

use crate::netpoll;
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// what an fd is, which is to say which syscalls are allowed on it. a handle
/// of one kind handed to the other kind's entry point is refused as stale
/// rather than reaching a syscall that would report `ENOTSOCK` or worse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FdKind {
    Socket,
    Pipe,
}

const GEN_SHIFT: u32 = 32;
/// 31 bits of generation keep the handle's sign bit clear: every handle is a
/// positive `i64`, and 0 stays "no handle".
const GEN_MASK: u64 = 0x7fff_ffff;
const LIVE: u64 = 1 << 31;
const PIPE: u64 = 1 << 30;
/// set by the first open on a number and never cleared, so a closed
/// generation-zero slot is not mistaken for a number that was never opened
/// (both would otherwise be all zeros) and the next open bumps the generation.
const OPENED: u64 = 1 << 29;
/// set by `mark_shutdown` (`pith_tcp_shutdown`), so passive listening sockets
/// on macOS/BSDs (where POSIX `shutdown(2)` fails with `ENOTCONN`) still wake
/// accept loops and report shutdown cleanly.
const SHUTDOWN: u64 = 1 << 28;
const USERS_MASK: u64 = (1 << 28) - 1;
/// the fd half of a handle. a descriptor is a non-negative `int`.
const FD_MASK: u64 = 0x7fff_ffff;

/// Non-green threads (`main` or `PITH_GREEN=0`) currently parked in `poll(2)` on
/// a guarded fd handle. Each entry pairs the guarded `RawFd` with the thread's
/// private wakeup pipe write end. Fast-pathed by `NON_GREEN_WAITERS_COUNT` so
/// green-thread servers pay zero locks or syscalls on close/shutdown.
static NON_GREEN_WAITERS_COUNT: AtomicUsize = AtomicUsize::new(0);
static NON_GREEN_WAITERS: Mutex<Vec<(RawFd, RawFd)>> = Mutex::new(Vec::new());

pub(crate) struct NonGreenWaitGuard {
    fd: RawFd,
    wake_w: RawFd,
}

impl Drop for NonGreenWaitGuard {
    fn drop(&mut self) {
        let mut list = crate::sync::lock(&NON_GREEN_WAITERS);
        if let Some(pos) = list
            .iter()
            .position(|&(f, w)| f == self.fd && w == self.wake_w)
        {
            list.swap_remove(pos);
        }
        NON_GREEN_WAITERS_COUNT.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(crate) fn register_non_green_waiter(fd: RawFd, wake_w: RawFd) -> NonGreenWaitGuard {
    let mut list = crate::sync::lock(&NON_GREEN_WAITERS);
    list.push((fd, wake_w));
    NON_GREEN_WAITERS_COUNT.fetch_add(1, Ordering::SeqCst);
    NonGreenWaitGuard { fd, wake_w }
}

pub(crate) fn wake_non_green_waiters(fd: RawFd) {
    if NON_GREEN_WAITERS_COUNT.load(Ordering::SeqCst) == 0 {
        return;
    }
    let list = crate::sync::lock(&NON_GREEN_WAITERS);
    for &(entry_fd, wake_w) in list.iter() {
        if entry_fd == fd {
            crate::fdio::signal_wake_fd(wake_w);
        }
    }
}

/// Wake every green reactor waiter and non-green `poll(2)` waiter parked on `fd`.
fn wake_waiters(fd: RawFd) {
    netpoll::on_close(fd);
    wake_non_green_waiters(fd);
}

/// slots are allocated in chunks of this many fd numbers, on the first open of
/// a number in the chunk.
const CHUNK: usize = 4096;
/// the table covers this many chunks: 16 million fd numbers, past any
/// `RLIMIT_NOFILE` a process here will see. an fd beyond it is refused at open.
const CHUNKS: usize = 4096;

type Table = [AtomicPtr<AtomicU64>; CHUNKS];

static TABLE: Table = [const { AtomicPtr::new(std::ptr::null_mut()) }; CHUNKS];
static READ_DEADLINES: Table = [const { AtomicPtr::new(std::ptr::null_mut()) }; CHUNKS];
static WRITE_DEADLINES: Table = [const { AtomicPtr::new(std::ptr::null_mut()) }; CHUNKS];
/// the socket's `SO_RCVTIMEO` and `SO_SNDTIMEO` as last read from the kernel,
/// so that a wait does not ask with a `getsockopt` each time. a word holds the
/// generation of the handle it was read through in its high half, so a value
/// is never taken for a later handle on the same number, and in its low half
/// 0 when nothing is cached, 1 for no timeout, or the milliseconds plus one.
static READ_TIMEOUTS: Table = [const { AtomicPtr::new(std::ptr::null_mut()) }; CHUNKS];
static WRITE_TIMEOUTS: Table = [const { AtomicPtr::new(std::ptr::null_mut()) }; CHUNKS];
/// bitmask of netpoll worker pollers that currently hold `fd` armed:
/// bits `0..62` map directly to worker indices `0..62`, and bit `63`
/// (`POLLER_OVERFLOW_BIT`) is set when any worker `>= 63` registers `fd` (so
/// `netpoll::on_close` falls back to scanning all pollers only when needed).
static POLLER_MASK: Table = [const { AtomicPtr::new(std::ptr::null_mut()) }; CHUNKS];
/// most recent poller worker that registered a wait on `fd`:
/// `(generation << 32) | (worker_idx + 1)`, or `0` when unset. Read by
/// `netpoll::registry::dispatch_ready` so an orphaned poller can self-disarm
/// `fd` without taking any cross-worker lock.
static LAST_POLLER: Table = [const { AtomicPtr::new(std::ptr::null_mut()) }; CHUNKS];

/// Overflow bit in `POLLER_MASK` for worker indices `>= 63`.
pub(crate) const POLLER_OVERFLOW_BIT: u64 = 1u64 << 63;

#[inline]
fn poller_bit(worker_idx: usize) -> u64 {
    if worker_idx < 63 {
        1u64 << worker_idx
    } else {
        POLLER_OVERFLOW_BIT
    }
}

#[inline]
fn current_gen(fd: usize) -> u64 {
    slot(fd).map_or(0, |s| generation(s.load(Ordering::Acquire)))
}

/// Record that worker `worker_idx`'s poller now holds `fd` armed.
///
/// Uses `Ordering::SeqCst` to complete the Dekker handshake with
/// `close`/`mark_shutdown` + `netpoll::on_close`: `register_io` sets the bit
/// (`SeqCst`) before `wait_io` checks `live()` (`SeqCst`), while a closer
/// clears `LIVE` / sets `SHUTDOWN` (`SeqCst`) before `on_close` reads
/// `poller_mask(fd)` (`SeqCst`).
pub(crate) fn mark_poller(fd: RawFd, worker_idx: usize) {
    if fd < 0 {
        return;
    }
    if let Some(slot) = slot_or_allocate_in(&POLLER_MASK, fd as usize) {
        slot.fetch_or(poller_bit(worker_idx), Ordering::SeqCst);
    }
}

/// Clear worker `worker_idx`'s bit in `POLLER_MASK[fd]` after removing `fd`
/// from `poller(worker_idx).inner.fds` (must be called while holding that
/// poller's `inner` lock). Workers `>= 63` share `POLLER_OVERFLOW_BIT`, so
/// their bit is only cleared in `finish_close` once no guards remain.
pub(crate) fn clear_poller(fd: RawFd, worker_idx: usize) {
    if fd < 0 || worker_idx >= 63 {
        return;
    }
    if let Some(slot) = slot_in(&POLLER_MASK, fd as usize) {
        slot.fetch_and(!(1u64 << worker_idx), Ordering::SeqCst);
    }
}

/// Read the bitmask of pollers holding `fd` (`SeqCst`, pairing with
/// `mark_poller` and `slot_or_allocate_in`'s `SeqCst` chunk publish).
pub(crate) fn poller_mask(fd: RawFd) -> u64 {
    if fd < 0 {
        return 0;
    }
    let fd = fd as usize;
    let Some(head) = POLLER_MASK.get(fd / CHUNK) else {
        return POLLER_OVERFLOW_BIT;
    };
    let chunk = head.load(Ordering::SeqCst);
    if chunk.is_null() {
        return 0;
    }
    // SAFETY: a non-null chunk pointer is a leaked `Box<[AtomicU64; CHUNK]>`
    // published with `SeqCst`; `fd % CHUNK` is in bounds.
    unsafe { &*chunk.add(fd % CHUNK) }.load(Ordering::SeqCst)
}

/// Record `worker_idx` as the most recent poller that registered a wait on `fd`.
pub(crate) fn set_last_poller(fd: RawFd, worker_idx: usize) {
    if fd < 0 || worker_idx >= u32::MAX as usize {
        return;
    }
    let fd = fd as usize;
    let desired = (current_gen(fd) << GEN_SHIFT) | ((worker_idx as u64) + 1);
    if let Some(slot) = slot_or_allocate_in(&LAST_POLLER, fd) {
        if slot.load(Ordering::Relaxed) != desired {
            slot.store(desired, Ordering::Release);
        }
    }
}

/// Return the worker index that most recently registered a wait on `fd` for
/// its current handle generation, if any.
pub(crate) fn last_poller(fd: RawFd) -> Option<usize> {
    if fd < 0 {
        return None;
    }
    let fd = fd as usize;
    let word = slot_in(&LAST_POLLER, fd)?.load(Ordering::Acquire);
    if word == 0 || (word >> GEN_SHIFT) != current_gen(fd) {
        return None;
    }
    let low = word & 0xffff_ffff;
    if low == 0 {
        None
    } else {
        Some((low - 1) as usize)
    }
}

fn clear_poller_state(fd: RawFd) {
    if fd < 0 {
        return;
    }
    let fd = fd as usize;
    if let Some(slot) = slot_in(&POLLER_MASK, fd) {
        slot.store(0, Ordering::Release);
    }
    if let Some(slot) = slot_in(&LAST_POLLER, fd) {
        slot.store(0, Ordering::Release);
    }
}

/// the slot for `fd`, or `None` when it was never opened (a lookup does not
/// allocate: a handle on a number that never had a chunk is stale by
/// definition).
fn slot(fd: usize) -> Option<&'static AtomicU64> {
    slot_in(&TABLE, fd)
}

/// the slot for `fd`, allocating its chunk if this is the first open there.
/// `None` only for a number past the table.
fn slot_or_allocate(fd: usize) -> Option<&'static AtomicU64> {
    slot_or_allocate_in(&TABLE, fd)
}

/// `fd`'s word in `table`, or `None` when its chunk was never allocated.
fn slot_in(table: &'static Table, fd: usize) -> Option<&'static AtomicU64> {
    let chunk = table.get(fd / CHUNK)?.load(Ordering::Acquire);
    if chunk.is_null() {
        return None;
    }
    // SAFETY: a chunk pointer, once published, is a leaked `Box<[AtomicU64; CHUNK]>`
    // that lives for the rest of the process; `fd % CHUNK` is in bounds.
    Some(unsafe { &*chunk.add(fd % CHUNK) })
}

/// `fd`'s word in `table`, allocating its chunk on first use. `None` only for
/// a number past the table.
fn slot_or_allocate_in(table: &'static Table, fd: usize) -> Option<&'static AtomicU64> {
    let head = table.get(fd / CHUNK)?;
    let mut chunk = head.load(Ordering::Acquire);
    if chunk.is_null() {
        let fresh: Box<[AtomicU64]> = (0..CHUNK).map(|_| AtomicU64::new(0)).collect();
        let fresh = Box::into_raw(fresh) as *mut AtomicU64;
        match head.compare_exchange(
            std::ptr::null_mut(),
            fresh,
            Ordering::SeqCst,
            Ordering::Acquire,
        ) {
            Ok(_) => chunk = fresh,
            Err(published) => {
                // another opener published a chunk first; ours is not needed.
                // SAFETY: `fresh` came from `Box::into_raw` above and was never shared.
                drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(fresh, CHUNK)) });
                chunk = published;
            }
        }
    }
    // SAFETY: as in `slot`.
    Some(unsafe { &*chunk.add(fd % CHUNK) })
}

fn generation(word: u64) -> u64 {
    (word >> GEN_SHIFT) & GEN_MASK
}

fn users(word: u64) -> u64 {
    word & USERS_MASK
}

fn kind_bit(kind: FdKind) -> u64 {
    match kind {
        FdKind::Socket => 0,
        FdKind::Pipe => PIPE,
    }
}

/// split a handle into its fd and generation. `None` for zero, a negative
/// value, or anything with the sign bit set, none of which name a descriptor.
fn split(handle: i64) -> Option<(usize, u64)> {
    if handle <= 0 {
        return None;
    }
    let bits = handle as u64;
    Some(((bits & FD_MASK) as usize, (bits >> GEN_SHIFT) & GEN_MASK))
}

fn make_handle(fd: usize, generation: u64) -> i64 {
    ((generation << GEN_SHIFT) | fd as u64) as i64
}

/// register a descriptor pith just opened and return its handle: the fd
/// stamped with the next generation for that number. `0` (no handle) when the
/// fd is out of range, in which case the caller still owns it and closes it.
///
/// the number's previous handle, if it had one, is necessarily dead by now:
/// the kernel only reuses a number after its `close(2)`, and the only
/// `close(2)` on a registered number is the one this module runs when its
/// handle retires. an os-thread reader still blocked on the old description
/// keeps that description alive in the kernel, not the number.
pub(crate) fn open(fd: RawFd, kind: FdKind) -> i64 {
    if fd < 0 {
        return 0;
    }
    let fd = fd as usize;
    let Some(slot) = slot_or_allocate(fd) else {
        return 0;
    };
    // the previous handle on this number is dead, so nothing can set a
    // deadline or last-poller entry for the new generation until this handle
    // is returned. Note: `POLLER_MASK` is NOT cleared here because
    // `finish_nonblocking_connect` may arm `fd` in a poller before `open()`.
    for table in [&READ_DEADLINES, &WRITE_DEADLINES, &LAST_POLLER] {
        if let Some(word) = slot_in(table, fd) {
            word.store(0, Ordering::Release);
        }
    }
    let mut word = slot.load(Ordering::Acquire);
    loop {
        let mut generation = if word & OPENED == 0 {
            0
        } else {
            (generation(word) + 1) & GEN_MASK
        };
        if make_handle(fd, generation) == 0 {
            // fd 0 at generation 0 would be the "no handle" value: a process
            // that closed its stdin and then opened a socket gets it. skip to
            // the first generation that names it.
            generation = 1;
        }
        let fresh = (generation << GEN_SHIFT) | LIVE | OPENED | kind_bit(kind);
        match slot.compare_exchange_weak(word, fresh, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return make_handle(fd, generation),
            Err(current) => word = current,
        }
    }
}

/// a call's hold on a live handle: the fd it resolved to, valid for exactly as
/// long as the guard lives. dropping it releases the hold and, if the handle
/// was closed meanwhile and this was the last user, runs the `close(2)` the
/// closer deferred.
pub(crate) struct Guard {
    fd: RawFd,
    handle: i64,
    slot: &'static AtomicU64,
}

impl Guard {
    /// the descriptor. the guard being alive is what makes it the right one.
    pub(crate) fn fd(&self) -> RawFd {
        self.fd
    }

    /// keep the hold without the guard, until `release` ends it.
    pub(crate) fn keep(self) -> RawFd {
        let guard = std::mem::ManuallyDrop::new(self);
        guard.fd
    }

    /// has the handle been closed since the guard was taken? a call that wakes
    /// from a park asks this before retrying its syscall, so a close that
    /// landed while it slept ends the call with an error rather than a read
    /// of a socket that has been shut down.
    pub(crate) fn is_live(&self) -> bool {
        // SeqCst completes the Dekker handshake with `wake_non_green_waiters`
        // and `netpoll::on_close`: waiters publish their registration (`SeqCst`)
        // before checking liveness here, while closers/shutdowns update `slot`
        // (`SeqCst`) before reading waiter state (`SeqCst`). While `self` is
        // alive, `users >= 1` prevents `finish_close` / `open` from changing
        // the slot's generation.
        (self.slot.load(Ordering::SeqCst) & LIVE) != 0
    }

    /// is the handle both open and not shut down via `pith_tcp_shutdown`?
    /// used by accept loops so graceful shutdown breaks out immediately on
    /// macOS and BSDs where `shutdown(2)` on a listening socket fails with
    /// `ENOTCONN`.
    pub(crate) fn is_active(&self) -> bool {
        (self.slot.load(Ordering::SeqCst) & (LIVE | SHUTDOWN)) == LIVE
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        release_slot(self.fd, self.slot);
    }
}

fn resolve_slot(handle: i64) -> Option<(usize, u64, &'static AtomicU64)> {
    let (fd, generation) = split(handle)?;
    let slot = slot(fd)?;
    Some((fd, generation, slot))
}

#[cfg(test)]
fn is_live(handle: i64) -> bool {
    let Some((_, generation, slot)) = resolve_slot(handle) else {
        return false;
    };
    let word = slot.load(Ordering::SeqCst);
    generation == self::generation(word) && (word & LIVE) != 0
}

/// take a hold on `handle` for a syscall of `kind`. `None` when the handle is
/// stale (closed, never opened, of the other kind, or not a handle at all),
/// which the caller reports as an ordinary failed call.
pub(crate) fn acquire(handle: i64, kind: FdKind) -> Option<Guard> {
    let (fd, generation, slot) = resolve_slot(handle)?;
    let mut word = slot.load(Ordering::Acquire);
    loop {
        if generation != self::generation(word)
            || word & LIVE == 0
            || word & PIPE != kind_bit(kind)
            || users(word) == USERS_MASK
        {
            return None;
        }
        match slot.compare_exchange_weak(word, word + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                return Some(Guard {
                    fd: fd as RawFd,
                    handle,
                    slot,
                })
            }
            Err(current) => word = current,
        }
    }
}

/// mark the socket `guard` holds as shut down and wake every green reactor
/// waiter and non-green `poll` waiter parked on its fd.
pub(crate) fn mark_shutdown(guard: &Guard) {
    let slot = guard.slot;
    let mut word = slot.load(Ordering::Acquire);
    loop {
        if (word & LIVE) == 0 || (word & SHUTDOWN) != 0 {
            break;
        }
        match slot.compare_exchange_weak(word, word | SHUTDOWN, Ordering::SeqCst, Ordering::Acquire)
        {
            Ok(_) => break,
            Err(current) => word = current,
        }
    }
    wake_waiters(guard.fd());
}

/// end the hold that `Guard::keep` left on `handle`.
pub(crate) fn release(handle: i64) {
    if let Some((fd, _, slot)) = resolve_slot(handle) {
        release_slot(fd as RawFd, slot);
    }
}

/// drop one hold on `slot`. the user count reaching zero on a handle that has
/// been closed is the deferred close: this user was the one keeping the number
/// reserved, so it runs the `close(2)`.
///
/// While any hold is active `users` (bits 27..0) is `>= 1` and the generation
/// cannot advance, so a single `fetch_sub(1, AcqRel)` can never borrow into
/// `SHUTDOWN` / `OPENED` / `PIPE` / `LIVE` / `generation` and synchronizes
/// every prior guard holder's syscall with `finish_close`.
#[inline]
fn release_slot(fd: RawFd, slot: &'static AtomicU64) {
    let prev = slot.fetch_sub(1, Ordering::AcqRel);
    debug_assert!(users(prev) > 0, "fd_handle user count underflow");
    if (prev & LIVE) == 0 && users(prev) == 1 {
        finish_close(fd);
    }
}

/// the `close(2)` itself, run exactly once per handle, by whichever of the
/// closer and the last user is the one to find the count at zero with the
/// handle dead. the reactor registration goes first, so a parked waiter is
/// never left on a number the kernel is about to hand out again.
fn finish_close(fd: RawFd) {
    netpoll::on_close(fd);
    clear_poller_state(fd);
    // SAFETY: closing the fd this handle owned; no guard is alive on it, so no
    // syscall is in flight, and its slot is dead, so none can start.
    unsafe {
        libc::close(fd);
    }
}

/// the instant deadlines are stored relative to. a stored word is the
/// nanoseconds since it plus one, so zero can mean no deadline.
fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

fn deadline_table(write: bool) -> &'static Table {
    if write {
        &WRITE_DEADLINES
    } else {
        &READ_DEADLINES
    }
}

/// set or clear the read or write deadline of the socket `guard` holds.
pub(crate) fn set_deadline(guard: &Guard, write: bool, at: Option<Instant>) {
    let fd = guard.fd() as usize;
    let table = deadline_table(write);
    let Some(at) = at else {
        if let Some(slot) = slot_in(table, fd) {
            slot.store(0, Ordering::Release);
        }
        return;
    };
    let since = at.saturating_duration_since(epoch()).as_nanos();
    let word = since.min(u64::MAX as u128 - 1) as u64 + 1;
    if let Some(slot) = slot_or_allocate_in(table, fd) {
        slot.store(word, Ordering::Release);
    }
}

fn timeout_table(write: bool) -> &'static Table {
    if write {
        &WRITE_TIMEOUTS
    } else {
        &READ_TIMEOUTS
    }
}

/// the read or write timeout of the socket `guard` holds as cached, in
/// milliseconds or -1 for none, or `None` when nothing is cached for it.
pub(crate) fn cached_timeout(guard: &Guard, write: bool) -> Option<i64> {
    let (fd, generation) = split(guard.handle)?;
    let word = slot_in(timeout_table(write), fd)?.load(Ordering::Acquire);
    if word >> 32 != generation {
        return None;
    }
    match word & 0xffff_ffff {
        0 => None,
        1 => Some(-1),
        code => Some(code as i64 - 1),
    }
}

/// cache the read or write timeout of the socket `guard` holds: milliseconds,
/// -1 for none, or `None` to forget it, so the next wait asks the kernel.
pub(crate) fn cache_timeout(guard: &Guard, write: bool, ms: Option<i64>) {
    let Some((fd, generation)) = split(guard.handle) else {
        return;
    };
    let code = match ms {
        None => 0,
        Some(ms) if ms <= 0 => 1,
        Some(ms) => (ms as u64).min(u32::MAX as u64 - 1) + 1,
    };
    if let Some(slot) = slot_or_allocate_in(timeout_table(write), fd) {
        slot.store((generation << 32) | code, Ordering::Release);
    }
}

/// the read or write deadline set on `fd`, if there is one: one load when no
/// deadline was ever set near this number.
pub(crate) fn deadline(fd: RawFd, write: bool) -> Option<Instant> {
    let word = slot_in(deadline_table(write), fd as usize)?.load(Ordering::Acquire);
    if word == 0 {
        return None;
    }
    Some(epoch() + Duration::from_nanos(word - 1))
}

/// close `handle`. returns true when this call retired it; false for a handle
/// that is stale (already closed, or never a handle), which makes a second
/// close a no-op rather than a `close(2)` on whatever now holds the number.
///
/// with no call in flight the fd is closed here. with users inside, the handle
/// is marked dead (no new call can take a hold) and the users are woken: a
/// socket is shut down in both directions, which returns a blocked `recv`,
/// `send`, `accept` or `poll` on it with nothing, and the reactor resolves
/// every parked waiter with a closed outcome. each of those calls then sees the
/// handle is dead, fails, and drops its guard; the last one runs the close.
/// a pipe has no shutdown: an os-thread reader blocked on one keeps the number
/// reserved until its writer speaks or exits, the same time it would have
/// stayed blocked with the fd closed underneath it.
pub(crate) fn close(handle: i64) -> bool {
    let Some((fd, generation, slot)) = resolve_slot(handle) else {
        return false;
    };
    let mut word = slot.load(Ordering::Acquire);
    loop {
        if generation != self::generation(word) || word & LIVE == 0 {
            return false;
        }
        let current_users = users(word);
        if current_users == 0 {
            let next = word & !LIVE;
            match slot.compare_exchange_weak(word, next, Ordering::SeqCst, Ordering::Acquire) {
                Ok(_) => {
                    finish_close(fd as RawFd);
                    return true;
                }
                Err(current) => word = current,
            }
        } else if current_users < USERS_MASK {
            // Take a temporary user hold while clearing LIVE so no concurrent
            // Guard::drop can run finish_close(fd) and let the kernel recycle
            // the fd number before our shutdown + netpoll::on_close finish.
            let next = (word & !LIVE) + 1;
            match slot.compare_exchange_weak(word, next, Ordering::SeqCst, Ordering::Acquire) {
                Ok(_) => {
                    let raw_fd = fd as RawFd;
                    if next & PIPE == 0 {
                        // SAFETY: shutdown on an fd we hold a temporary user count on;
                        // finish_close cannot run until release_slot() drops our hold below.
                        unsafe {
                            libc::shutdown(raw_fd, libc::SHUT_RDWR);
                        }
                    }
                    wake_waiters(raw_fd);
                    release_slot(raw_fd, slot);
                    return true;
                }
                Err(current) => word = current,
            }
        } else {
            std::hint::spin_loop();
            word = slot.load(Ordering::Acquire);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// a fresh descriptor whose number the kernel will reuse: one end of a
    /// socket pair, the other end closed at once.
    fn socket_fd() -> RawFd {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: socketpair(2) fills the two-element array we pass it.
        let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
        assert_eq!(rc, 0);
        // SAFETY: closing an fd this test owns.
        unsafe { libc::close(fds[1]) };
        fds[0]
    }

    /// is `fd` open in the kernel?
    fn fd_is_open(fd: RawFd) -> bool {
        // SAFETY: fcntl F_GETFD on any int is safe; a closed fd answers EBADF.
        unsafe { libc::fcntl(fd, libc::F_GETFD) >= 0 }
    }

    /// pin a socket onto a high fd number that no parallel test will take,
    /// so the number can be watched across a close and a reopen.
    fn socket_on(number: RawFd) -> RawFd {
        let fd = socket_fd();
        // SAFETY: dup2 onto a number this test reserves for itself.
        assert_eq!(unsafe { libc::dup2(fd, number) }, number);
        // SAFETY: closing the original; the dup keeps the socket open.
        unsafe { libc::close(fd) };
        number
    }

    #[test]
    fn the_first_handle_on_a_number_is_the_number_itself() {
        let fd = socket_on(1201);
        let handle = open(fd, FdKind::Socket);
        assert_eq!(handle, fd as i64);
        assert!(is_live(handle));
        assert!(close(handle));
        assert!(!fd_is_open(fd));
    }

    #[test]
    fn a_cached_timeout_belongs_to_the_handle_it_was_read_through() {
        let fd = socket_on(1207);
        let first = open(fd, FdKind::Socket);
        {
            let guard = acquire(first, FdKind::Socket).expect("live handle");
            assert_eq!(cached_timeout(&guard, false), None);
            cache_timeout(&guard, false, Some(250));
            assert_eq!(cached_timeout(&guard, false), Some(250));
            assert_eq!(cached_timeout(&guard, true), None);
            cache_timeout(&guard, true, Some(-1));
            assert_eq!(cached_timeout(&guard, true), Some(-1));
            cache_timeout(&guard, false, None);
            assert_eq!(cached_timeout(&guard, false), None);
            cache_timeout(&guard, false, Some(5000));
        }
        assert!(close(first));
        // the next handle on the number does not see the old socket's values.
        let fd = socket_on(1207);
        let second = open(fd, FdKind::Socket);
        {
            let guard = acquire(second, FdKind::Socket).expect("live handle");
            assert_eq!(cached_timeout(&guard, false), None);
            assert_eq!(cached_timeout(&guard, true), None);
        }
        assert!(close(second));
    }

    #[test]
    fn a_live_handle_is_accepted_and_a_closed_one_refused() {
        let fd = socket_on(1202);
        let handle = open(fd, FdKind::Socket);
        assert_eq!(acquire(handle, FdKind::Socket).map(|g| g.fd()), Some(fd));
        assert!(close(handle));
        assert!(acquire(handle, FdKind::Socket).is_none());
        assert!(!is_live(handle));
        // a second close is a no-op, not a second close(2).
        assert!(!close(handle));
    }

    #[test]
    fn a_recycled_number_gets_a_new_generation_and_the_old_handle_is_refused() {
        let fd = socket_on(1203);
        let old = open(fd, FdKind::Socket);
        assert!(close(old));
        // the kernel hands the number out again; the new handle differs.
        let again = socket_on(1203);
        assert_eq!(again, fd);
        let new = open(again, FdKind::Socket);
        assert_ne!(new, old);
        assert_eq!(new & FD_MASK as i64, fd as i64);
        assert!(acquire(old, FdKind::Socket).is_none());
        assert!(!is_live(old));
        assert!(!close(old), "a stale close must not touch the new handle");
        assert!(is_live(new));
        assert_eq!(acquire(new, FdKind::Socket).map(|g| g.fd()), Some(fd));
        assert!(close(new));
    }

    #[test]
    fn a_close_with_a_user_inside_is_deferred_to_that_user() {
        let fd = socket_on(1204);
        let handle = open(fd, FdKind::Socket);
        let guard = acquire(handle, FdKind::Socket).expect("live");
        assert!(close(handle));
        // dead to new callers, and the guard sees it, but the number is still
        // reserved: the kernel has not been told.
        assert!(acquire(handle, FdKind::Socket).is_none());
        assert!(!guard.is_live());
        assert!(fd_is_open(fd));
        drop(guard);
        assert!(!fd_is_open(fd));
        // and the number, once reopened, is a fresh generation.
        let again = socket_on(1204);
        let new = open(again, FdKind::Socket);
        assert_ne!(new, handle);
        assert!(close(new));
    }

    #[test]
    fn fd_zero_gets_a_handle_that_is_not_the_no_handle_value() {
        // stdin is closed in this test binary's children only, so stand in
        // for it with a dup onto 0 here; nothing in cargo's test harness
        // reads it.
        let fd = socket_fd();
        // SAFETY: dup2 onto stdin, which this test process does not read.
        assert_eq!(unsafe { libc::dup2(fd, 0) }, 0);
        // SAFETY: closing the original; the dup keeps the socket open.
        unsafe { libc::close(fd) };
        let handle = open(0, FdKind::Socket);
        assert_ne!(handle, 0);
        assert_eq!(handle & FD_MASK as i64, 0);
        assert_eq!(acquire(handle, FdKind::Socket).map(|g| g.fd()), Some(0));
        assert!(is_live(handle));
        // the socket stays on fd 0 for the rest of the process rather than
        // being closed: a freed 0 would be handed to another test's socket
        // pair, and `fdio::wait_ready` treats 0 as "no fd".
    }

    #[test]
    fn a_handle_of_one_kind_is_refused_by_the_other() {
        let fd = socket_on(1205);
        let handle = open(fd, FdKind::Pipe);
        assert!(acquire(handle, FdKind::Socket).is_none());
        assert!(acquire(handle, FdKind::Pipe).is_some());
        assert!(close(handle));
    }

    #[test]
    fn a_deadline_is_kept_until_cleared_and_a_reopen_drops_it() {
        let fd = socket_on(1206);
        let handle = open(fd, FdKind::Socket);
        assert_eq!(deadline(fd, false), None);
        let at = Instant::now() + Duration::from_millis(500);
        {
            let guard = acquire(handle, FdKind::Socket).expect("live");
            set_deadline(&guard, false, Some(at));
            assert_eq!(deadline(fd, true), None);
            let got = deadline(fd, false).expect("set");
            assert!(got <= at && at.duration_since(got) < Duration::from_micros(1));
            set_deadline(&guard, true, Some(at));
            set_deadline(&guard, false, None);
            assert_eq!(deadline(fd, false), None);
            assert!(deadline(fd, true).is_some());
        }
        assert!(close(handle));
        let again = socket_on(1206);
        let new = open(again, FdKind::Socket);
        assert_eq!(deadline(fd, true), None, "a new handle starts with no deadline");
        assert!(close(new));
    }

    #[test]
    fn values_that_are_not_handles_are_refused() {
        assert!(acquire(0, FdKind::Socket).is_none());
        assert!(acquire(-1, FdKind::Socket).is_none());
        assert!(acquire(i64::MAX, FdKind::Socket).is_none());
        assert!(!is_live(0));
        assert!(!close(0));
        assert!(!close(-1));
        // a number nothing was ever opened on has no slot, and no chunk is
        // allocated to find out.
        assert!(acquire((CHUNKS * CHUNK - 1) as i64, FdKind::Socket).is_none());
        assert_eq!(open(-1, FdKind::Socket), 0);
    }

    #[test]
    fn poller_mask_tracks_workers_and_overflow() {
        let fd: RawFd = 1208;
        clear_poller_state(fd);
        assert_eq!(poller_mask(fd), 0);
        mark_poller(fd, 0);
        mark_poller(fd, 5);
        mark_poller(fd, 62);
        assert_eq!(poller_mask(fd), (1u64 << 0) | (1u64 << 5) | (1u64 << 62));
        clear_poller(fd, 5);
        assert_eq!(poller_mask(fd), (1u64 << 0) | (1u64 << 62));
        // Workers >= 63 set the shared overflow bit; clear_poller must not
        // clear bit 63 while another >= 63 worker may still hold the fd.
        mark_poller(fd, 63);
        mark_poller(fd, 128);
        assert_ne!(poller_mask(fd) & POLLER_OVERFLOW_BIT, 0);
        clear_poller(fd, 63);
        assert_ne!(poller_mask(fd) & POLLER_OVERFLOW_BIT, 0);
        clear_poller_state(fd);
        assert_eq!(poller_mask(fd), 0);
    }

    #[test]
    fn last_poller_tracks_worker_and_invalidates_on_reopen() {
        let fd = socket_on(1209);
        let first = open(fd, FdKind::Socket);
        assert_eq!(last_poller(fd), None);
        set_last_poller(fd, 3);
        assert_eq!(last_poller(fd), Some(3));
        set_last_poller(fd, 7);
        assert_eq!(last_poller(fd), Some(7));
        assert!(close(first));
        assert_eq!(last_poller(fd), None);

        let again = socket_on(1209);
        let second = open(again, FdKind::Socket);
        assert_eq!(last_poller(fd), None);
        set_last_poller(fd, 1);
        assert_eq!(last_poller(fd), Some(1));
        assert!(close(second));
    }

    #[test]
    fn guard_fetch_sub_close_race_closes_fd_once() {
        for _ in 0..64 {
            let fd = socket_on(1210);
            let handle = open(fd, FdKind::Socket);
            let g1 = acquire(handle, FdKind::Socket).expect("live");
            let g2 = acquire(handle, FdKind::Socket).expect("live");
            assert!(g1.is_live() && g1.is_active());
            let closer = std::thread::spawn(move || close(handle));
            let dropper = std::thread::spawn(move || drop(g2));
            drop(g1);
            assert!(closer.join().expect("closer"));
            dropper.join().expect("dropper");
            assert!(!fd_is_open(fd));
        }
    }
}
