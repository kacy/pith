//! Mutex synchronization primitive
//!
//! An atomic spin-then-park lock behind a cache-line-aligned, magic-tagged heap
//! handle: the uncontended path is one compare-exchange each way, cheap enough
//! to guard short critical sections (sharded caches, registry map operations)
//! without a syscall. Contended waiters spin briefly when another worker can
//! make progress, then suspend or yield.
//!
//! ## green tasks
//!
//! Unlike the channel/waitgroup/semaphore primitives, this lock is not built on
//! a `Condvar`: an os-thread waiter never blocks, it spins and then yields,
//! whichever backend is active. A **green task** must not spin forever: if it
//! holds the lock and yields elsewhere, another green task hard-spinning to
//! acquire the same lock would peg its worker and could starve the holder
//! that needs that worker to resume and unlock. So on multi-worker runs a
//! contended green task executes a short bounded TTAS spin (skipping the spin
//! entirely when only one worker exists) and, if the lock is still held,
//! registers on the FIFO `green_waiters` queue and suspends its coroutine back
//! to the scheduler; `unlock` pops and wakes a single waiter instead of
//! stampeding the whole queue.
//!
//! ## the 2-bit state protocol (wake-one with zero lost wakes)
//!
//! `state` carries two bits:
//! - `LOCKED` (`1`): the lock is currently held.
//! - `HAS_WAITERS` (`2`): at least one green task is queued in `green_waiters`.
//!
//! Fast paths touch only `state`: uncontended lock is `CAS(0 -> LOCKED)` and
//! uncontended unlock is `CAS(LOCKED -> 0)`. Any acquire from `HAS_WAITERS`
//! (`2 -> 3`) preserves `HAS_WAITERS`, so a later unlock always visits
//! `green_waiters` until the queue drains.
//!
//! A green waiter that falls past the spin takes `green_waiters`, then re-checks
//! `state` under that lock: if `LOCKED` is clear it acquires directly (clearing
//! `HAS_WAITERS` only if the queue is now empty); otherwise it sets `HAS_WAITERS`
//! (`1 -> 3`) before pushing its task id and dropping `green_waiters`.
//! An `unlock` whose `CAS(LOCKED -> 0)` fails takes `green_waiters` (which
//! serializes with any registering waiter), pops one FIFO waiter, stores `0` or
//! `HAS_WAITERS` with `Release` according to whether waiters remain, and wakes
//! that one task in place.
//!
//! ## lock order
//!
//! Neither `lock_green` nor `unlock_slow` holds `green_waiters` across any
//! scheduler operation: a parking task drops `green_waiters` before calling
//! `green::park_current`, and `unlock_slow` publishes the new `state` and drops
//! `green_waiters` before calling `green::wake_in_place`. So `green_waiters`
//! and scheduler queue locks never nest.

use crate::concurrency::green;
use crate::concurrency::sync_handle::{self, BlockCount, SyncHeader, MUTEX_MAGIC};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

const LOCKED: u32 = 1;
const HAS_WAITERS: u32 = 2;
/// Bounded TTAS spin count for green tasks when multiple workers are active.
/// Covers short ~50-250 ns critical sections (sharded map/LRU/metric updates)
/// without parking while staying short enough (~0.3 us) not to stall a worker
/// if the holder yielded.
const GREEN_SPIN_LIMIT: u32 = 32;

/// Hot lock word and waiter queue isolated on their own 64-byte cache line so
/// incoming callers' `SyncHeader.refs` retain/release bounces do not invalidate
/// the lock holder's `state` cache line.
#[repr(C, align(64))]
struct MutexCore {
    state: AtomicU32,
    /// FIFO ids of green tasks parked in `lock` under contention. An os-thread
    /// caller never registers here (it spins and then yields), so this queue
    /// and its lock are touched only when green tasks contend past the spin.
    green_waiters: Mutex<VecDeque<usize>>,
}

/// A mutex is one cache-line-aligned allocation owned by its count (see
/// `sync_handle`), freed at the last release. `SyncHeader` stays pinned at
/// offset 0 and adjacent sharded mutexes never share a 64-byte cache line.
#[repr(C, align(64))]
pub struct PithMutex {
    header: SyncHeader,
    core: MutexCore,
}

pub type PithMutexHandle = PithMutex;

/// the last count is gone: nothing can be parked on the lock, since a parked
/// task holds a count of its own.
pub(crate) unsafe fn free_mutex(p: *mut PithMutex) {
    // SAFETY: Caller guarantees `p` is an unowned `PithMutex` from `Box::into_raw`.
    unsafe { sync_handle::free_box(p) };
}

fn lock_waiters(m: &PithMutex) -> std::sync::MutexGuard<'_, VecDeque<usize>> {
    crate::sync::lock(&m.core.green_waiters)
}

/// Fast uncontended acquire: single CAS `0 -> LOCKED`.
#[inline(always)]
fn try_acquire_uncontended(m: &PithMutex) -> bool {
    m.core
        .state
        .compare_exchange(0, LOCKED, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
}

/// Try to acquire from either `0` or `HAS_WAITERS`, preserving `HAS_WAITERS`.
/// Uses a strong compare-exchange so a green waiter does not park spuriously
/// while the lock is free.
#[inline(always)]
fn try_acquire_any(m: &PithMutex) -> bool {
    let s = m.core.state.load(Ordering::Relaxed);
    if s & LOCKED != 0 {
        return false;
    }
    m.core
        .state
        .compare_exchange(s, s | LOCKED, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
}

/// os-thread lock path: spin briefly, then yield. Preserves `HAS_WAITERS` when
/// acquiring so parked green waiters are still woken on unlock. A waiter that
/// has spun long enough to yield takes a count for the rest of its wait (see
/// `sync_handle`); the spin itself takes none.
fn lock_os(m: &PithMutex, block: &BlockCount) {
    let mut spins = 0u32;
    loop {
        let s = m.core.state.load(Ordering::Relaxed);
        if s & LOCKED == 0
            && m.core
                .state
                .compare_exchange_weak(s, s | LOCKED, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
        {
            return;
        }
        spins += 1;
        if spins < 64 {
            std::hint::spin_loop();
        } else {
            // this lock blocks by spinning, not on a condvar, so the yield arm
            // doubles as the cycle collector's stop gate: a contended waiter
            // touches no reference count while it waits, holds no lock, and
            // its own frames are frozen for the length of the park. one
            // relaxed load when the collector flag is off.
            block.take();
            crate::cycle::mutator_gate();
            std::thread::yield_now();
        }
    }
}

/// green lock path: briefly TTAS-spin when multiple workers are active, then
/// register on the FIFO waiter queue under `green_waiters` and park. Re-woken
/// waiters rejoin at the front so barging newcomers cannot starve them.
fn lock_green(m: &PithMutex, id: usize, block: &BlockCount) {
    let can_spin = green::num_workers() > 1;
    let mut woken = false;
    loop {
        if try_acquire_any(m) {
            return;
        }
        if can_spin {
            for _ in 0..GREEN_SPIN_LIMIT {
                std::hint::spin_loop();
                let s = m.core.state.load(Ordering::Relaxed);
                if s & LOCKED == 0
                    && m.core
                        .state
                        .compare_exchange(s, s | LOCKED, Ordering::Acquire, Ordering::Relaxed)
                        .is_ok()
                {
                    return;
                }
            }
        }
        // Contended past the spin: under the waiter lock, either acquire if the
        // lock freed in between, or set HAS_WAITERS and enqueue before parking.
        let mut waiters = lock_waiters(m);
        loop {
            let s = m.core.state.load(Ordering::Acquire);
            if s & LOCKED == 0 {
                // Drop any stale entry for `id` (possible after a stray wake)
                // before deciding whether other waiters remain.
                if let Some(pos) = waiters.iter().position(|&w| w == id) {
                    waiters.remove(pos);
                }
                let next_state = if waiters.is_empty() {
                    LOCKED
                } else {
                    LOCKED | HAS_WAITERS
                };
                if m.core
                    .state
                    .compare_exchange_weak(s, next_state, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
                {
                    return;
                }
                continue;
            }
            if s == LOCKED
                && m.core
                    .state
                    .compare_exchange(
                        LOCKED,
                        LOCKED | HAS_WAITERS,
                        Ordering::Acquire,
                        Ordering::Relaxed,
                    )
                    .is_err()
            {
                continue;
            }
            break;
        }
        // a wake from elsewhere can bring the task back here while its entry
        // is still listed, since only an unlock removes entries. keep `id`
        // deduplicated; a task already woken once rejoins at the front to
        // prevent starvation under barging.
        if !waiters.contains(&id) {
            if woken {
                waiters.push_front(id);
            } else {
                waiters.push_back(id);
            }
        }
        // Take the waiter hold while still holding `waiters` (matching
        // `semaphore.rs` and `waitgroup.rs`) so an unlock + final release
        // cannot free `PithMutex` between `drop(waiters)` and `block.take()`.
        block.take();
        drop(waiters);
        green::park_current(id);
        woken = true;
        // resumed by an unlock, or by a stray wake; loop and retry the acquire.
    }
}

/// Create a new mutex
///
/// Returns an opaque handle to the mutex
#[no_mangle]
pub extern "C" fn pith_mutex_new() -> *mut PithMutexHandle {
    Box::into_raw(Box::new(PithMutex {
        header: SyncHeader::new(MUTEX_MAGIC),
        core: MutexCore {
            state: AtomicU32::new(0),
            green_waiters: Mutex::new(VecDeque::new()),
        },
    }))
}

#[cold]
#[inline(never)]
fn lock_contended(m: &PithMutex, block: &BlockCount) {
    // inside a green task, spin briefly (when multi-worker) then park on
    // contention. otherwise (main thread, os-thread backend) spin, then yield.
    match green::current_task() {
        Some(id) => lock_green(m, id, block),
        None => lock_os(m, block),
    }
}

#[cold]
#[inline(never)]
fn unlock_slow(m: &PithMutex) {
    let mut waiters = lock_waiters(m);
    // Double-unlock guard: ignore an unlock when LOCKED is already clear.
    if m.core.state.load(Ordering::Relaxed) & LOCKED == 0 {
        return;
    }
    // Pop one FIFO waiter, skipping the unlocking task itself if a stray wake
    // left its own id in the queue.
    let cur = green::current_task();
    let mut next = None;
    while let Some(id) = waiters.pop_front() {
        if Some(id) != cur {
            next = Some(id);
            break;
        }
    }
    let next_state = if waiters.is_empty() { 0 } else { HAS_WAITERS };
    // Publish the unlocked state while still holding `green_waiters` so no
    // concurrent waiter can race HAS_WAITERS, then release `green_waiters`
    // before waking the popped task so scheduler queue ops never contend under
    // the waiter mutex.
    m.core.state.store(next_state, Ordering::Release);
    drop(waiters);
    if let Some(id) = next {
        green::wake_in_place(id);
    }
}

/// Unlock a mutex whose pointer is already validated and kept alive by a
/// retained owner count (used on `pith_isolate_call` unwind and by
/// `unlock_mutex_ptr`).
///
/// # Safety
/// `ptr` must point to a live `PithMutex` kept alive for the duration of this
/// call (for example by the caller's handle count or a live `BlockCount`).
#[inline(always)]
pub(crate) unsafe fn unlock_raw(ptr: *const PithMutex) {
    // SAFETY: Caller guarantees `ptr` is a live `PithMutex`.
    let m = unsafe { &*ptr };
    // Fast path: locked with no waiters -> one atomic CAS to 0.
    if m.core
        .state
        .compare_exchange(LOCKED, 0, Ordering::Release, Ordering::Relaxed)
        .is_ok()
    {
        return;
    }
    unlock_slow(m);
}

#[inline(always)]
unsafe fn lock_mutex_ptr(ptr: *const PithMutex, handle_addr: usize) {
    // Declared outside the `&PithMutex` scope and kept alive across
    // `failure::note_lock` so:
    // 1. no `&PithMutex` borrow is live if `BlockCount::drop` frees the mutex,
    // 2. `failure::note_lock` (which takes a `BlockCount` on `header`) cannot
    //    race against the final release freeing `PithMutex` when
    //    `lock_contended` returns.
    let block = BlockCount::new(ptr as *const SyncHeader);
    {
        // SAFETY: `ptr` was validated by `with_sync_ptr` and is kept alive by the
        // caller's count (uncontended) or `block` (contended) for this inner scope.
        let m = unsafe { &*ptr };
        if !try_acquire_uncontended(m) {
            lock_contended(m, &block);
        }
    }
    // an isolated call that fails while holding the lock gives it back.
    // SAFETY: `ptr` starts with `SyncHeader` and is kept alive by caller/`block`.
    unsafe { crate::failure::note_lock(ptr as *const SyncHeader, handle_addr) };
}

#[inline(always)]
unsafe fn unlock_mutex_ptr(ptr: *const PithMutex, handle_addr: usize) {
    // Pop the catch-frame record before releasing the lock, keeping its
    // retained `BlockCount` alive across `unlock_raw` so `ptr` stays valid
    // even if another task dropped the last language-level owner concurrently.
    let _held = crate::failure::note_unlock(handle_addr);
    // SAFETY: `ptr` was validated by `with_sync_ptr` and is kept alive across
    // this call by the caller's count or `_held`.
    unsafe { unlock_raw(ptr) };
}

/// Lock the mutex
///
/// # Safety
/// handle must be a valid mutex handle obtained from pith_mutex_new
#[no_mangle]
pub unsafe extern "C" fn pith_mutex_lock(handle: *mut PithMutexHandle) {
    let addr = handle as usize;
    // SAFETY: `handle` is validated by `with_sync_ptr`; `lock_mutex_ptr` scopes
    // `&PithMutex` strictly inside the lifetime of its `BlockCount`.
    unsafe {
        sync_handle::with_sync_ptr::<PithMutex, _>(
            handle as *const (),
            MUTEX_MAGIC,
            crate::quarantine::Op::Use,
            |ptr| lock_mutex_ptr(ptr, addr),
        )
    };
}

/// Unlock the mutex
///
/// # Safety
/// handle must be a valid locked mutex handle
#[no_mangle]
pub unsafe extern "C" fn pith_mutex_unlock(handle: *mut PithMutexHandle) {
    let addr = handle as usize;
    // SAFETY: `handle` is validated by `with_sync_ptr`; `unlock_mutex_ptr`
    // keeps any retained `BlockCount` alive across `unlock_raw`.
    unsafe {
        sync_handle::with_sync_ptr::<PithMutex, _>(
            handle as *const (),
            MUTEX_MAGIC,
            crate::quarantine::Op::Use,
            |ptr| unlock_mutex_ptr(ptr, addr),
        )
    };
}

#[cfg(test)]
fn mutex_green_waiters_len(m: &PithMutex) -> usize {
    lock_waiters(m).len()
}

/// how many green waiter entries the mutex lists.
#[cfg(test)]
pub(crate) unsafe fn green_waiters_for_tests(handle: *mut PithMutexHandle) -> usize {
    // SAFETY: `handle` is validated by `with_sync_ref` before borrowing `PithMutex`.
    unsafe {
        sync_handle::with_sync_ref(
            handle as *const (),
            MUTEX_MAGIC,
            crate::quarantine::Op::Use,
            mutex_green_waiters_len,
        )
    }
    .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn invalid_mutex_handles_are_ignored() {
        unsafe {
            let handle = 12345usize as *mut PithMutexHandle;
            pith_mutex_lock(handle);
            pith_mutex_unlock(handle);
        }
    }

    #[test]
    fn mutex_blocks_until_unlocked() {
        let handle = pith_mutex_new();
        unsafe {
            pith_mutex_lock(handle);
        }

        let entered = Arc::new(AtomicBool::new(false));
        let entered_for_thread = entered.clone();
        let handle_addr = handle as usize;
        let waiter = std::thread::spawn(move || {
            let handle = handle_addr as *mut PithMutexHandle;
            unsafe {
                pith_mutex_lock(handle);
            }
            entered_for_thread.store(true, Ordering::SeqCst);
            unsafe {
                pith_mutex_unlock(handle);
            }
        });

        std::thread::sleep(Duration::from_millis(25));
        assert!(!entered.load(Ordering::SeqCst));

        unsafe {
            pith_mutex_unlock(handle);
        }
        assert!(waiter.join().is_ok());
        assert!(entered.load(Ordering::SeqCst));
    }

    #[test]
    fn double_unlock_is_ignored() {
        let handle = pith_mutex_new();
        unsafe {
            pith_mutex_lock(handle);
            pith_mutex_unlock(handle);
            pith_mutex_unlock(handle);
        }
    }

    #[test]
    fn mutex_layout_separates_header_and_core_cache_lines() {
        assert_eq!(std::mem::offset_of!(PithMutex, header), 0);
        assert!(std::mem::align_of::<PithMutex>() >= 64);
        assert!(std::mem::offset_of!(PithMutex, core) >= 64);
        let handle = pith_mutex_new();
        assert_eq!((handle as usize) % 64, 0);
        unsafe {
            sync_handle::pith_sync_release(handle as i64);
        }
    }

    #[test]
    fn mutex_multi_thread_contention_exact_sum() {
        let handle = pith_mutex_new();
        let addr = handle as usize;
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut threads = Vec::new();
        for _ in 0..8 {
            let c = Arc::clone(&counter);
            threads.push(std::thread::spawn(move || {
                let h = addr as *mut PithMutexHandle;
                for _ in 0..2000 {
                    unsafe {
                        pith_mutex_lock(h);
                        let prev = c.load(Ordering::Relaxed);
                        c.store(prev + 1, Ordering::Relaxed);
                        pith_mutex_unlock(h);
                    }
                }
            }));
        }
        for t in threads {
            assert!(t.join().is_ok());
        }
        assert_eq!(counter.load(Ordering::SeqCst), 16_000);
        unsafe {
            sync_handle::pith_sync_release(handle as i64);
        }
    }
}
