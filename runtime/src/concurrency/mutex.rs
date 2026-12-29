//! Mutex
//!
//! a mutex is a cell (see `atomic_int`) with one of three values: `FREE`,
//! `LOCKED`, or `CONTENDED`, which is locked while others may wait. taking a
//! free lock and giving it back are one compare-exchange each. a caller that
//! finds the lock taken spins for a short time if the holder can run
//! meanwhile, then sets the value to `CONTENDED` and waits in `parking`.
//!
//! an unlock from `CONTENDED` frees the lock and wakes the one that has waited
//! longest. another caller can take the lock first. the woken one then waits
//! again, before the others. it takes the lock as `CONTENDED`, since it doesn't
//! know who else waits, so its unlock wakes the next one.
//!
//! the code is in Rust because an isolated call that fails unlocks what it
//! holds (`failure.rs`), so each lock and unlock is noted in the state of the
//! running task.

use crate::concurrency::atomic_int::{self, Cell};
use crate::concurrency::sync_handle::{self, BlockCount, SyncHeader};
use crate::concurrency::{green, parking};
use crate::quarantine::Op;
use std::sync::atomic::{AtomicI64, Ordering};

const FREE: i64 = 0;
const LOCKED: i64 = 1;
const CONTENDED: i64 = 2;

/// how often to look at a taken lock before waiting. this covers a critical
/// section of 50 to 250 ns, and costs a worker about 0.3 us if the holder
/// isn't running.
const SPIN_LIMIT: u32 = 32;

pub type PithMutexHandle = Cell;

#[inline(always)]
fn try_change(state: &AtomicI64, from: i64, to: i64) -> bool {
    state
        .compare_exchange(from, to, Ordering::AcqRel, Ordering::Relaxed)
        .is_ok()
}

/// calls `before_sleep` each time before it waits.
#[cold]
#[inline(never)]
fn lock_contended(state: &AtomicI64, before_sleep: impl Fn()) {
    // with one worker, a holder that is a task can't run while this task spins
    let can_spin = green::num_workers() > 1 || green::current_task().is_none();
    let mut taken = LOCKED;
    loop {
        if can_spin {
            for _ in 0..SPIN_LIMIT {
                std::hint::spin_loop();
                if state.load(Ordering::Relaxed) == FREE && try_change(state, FREE, taken) {
                    return;
                }
            }
        }
        if state.swap(CONTENDED, Ordering::Acquire) == FREE {
            return;
        }
        before_sleep();
        let waited = taken == CONTENDED;
        parking::wait(state, waited, |value| value == CONTENDED);
        taken = CONTENDED;
    }
}

/// Create a new mutex
///
/// Returns an opaque handle to the mutex
#[no_mangle]
pub extern "C" fn pith_mutex_new() -> *mut PithMutexHandle {
    atomic_int::new_cell(FREE, 0) as *mut PithMutexHandle
}

/// Unlock a mutex that the caller holds a count of. An unlock of a free one is
/// ignored.
///
/// # Safety
/// `ptr` must point to a live mutex, kept alive for the duration of this call.
#[inline(always)]
pub(crate) unsafe fn unlock_raw(ptr: *const Cell) {
    // SAFETY: Caller guarantees `ptr` is a live mutex.
    unlock_word(unsafe { (*ptr).value() });
}

#[inline(always)]
fn unlock_word(state: &AtomicI64) {
    if !try_change(state, LOCKED, FREE) && try_change(state, CONTENDED, FREE) {
        // the waiter stays on its worker: the task that unlocks has no reason to work with it
        parking::wake_one(state, green::wake_in_place);
    }
}

/// Lock a word of memory that is 0 at first, for code of the standard library that keeps it
/// for a short time and can't fail meanwhile.
///
/// # Safety
/// `word` must be the address of 8 bytes that stay allocated until the unlock, at a multiple
/// of 8.
#[no_mangle]
pub unsafe extern "C" fn pith_word_lock(word: *const AtomicI64) {
    // SAFETY: the caller's, as above.
    let state = unsafe { &*word };
    if !try_change(state, FREE, LOCKED) {
        lock_contended(state, || ());
    }
}

/// End a `pith_word_lock`.
///
/// # Safety
/// As for `pith_word_lock`, and the caller has the lock.
#[no_mangle]
pub unsafe extern "C" fn pith_word_unlock(word: *const AtomicI64) {
    // SAFETY: the caller's, as above.
    unlock_word(unsafe { &*word });
}

#[inline(always)]
unsafe fn lock_mutex_ptr(ptr: *const Cell, handle_addr: usize) {
    // Kept alive across `failure::note_lock`, which reads the header, and until
    // no borrow of the mutex is left: its drop can free the mutex.
    let block = BlockCount::new(ptr as *const SyncHeader);
    {
        // SAFETY: `ptr` was validated by `with_cell_ptr` and is kept alive by the
        // caller's count (uncontended) or `block` (contended) for this inner scope.
        let state = unsafe { (*ptr).value() };
        if !try_change(state, FREE, LOCKED) {
            // the caller may only borrow the handle (see `sync_handle`)
            lock_contended(state, || block.take());
        }
    }
    // an isolated call that fails while holding the lock gives it back.
    // SAFETY: `ptr` starts with `SyncHeader` and is kept alive by caller/`block`.
    unsafe { crate::failure::note_lock(ptr as *const SyncHeader, handle_addr) };
}

#[inline(always)]
unsafe fn unlock_mutex_ptr(ptr: *const Cell, handle_addr: usize) {
    // Pop the catch-frame record before releasing the lock, keeping its
    // retained `BlockCount` alive across `unlock_raw` so `ptr` stays valid
    // even if another task dropped the last language-level owner concurrently.
    let _held = crate::failure::note_unlock(handle_addr);
    // SAFETY: `ptr` was validated by `with_cell_ptr` and is kept alive across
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
    // SAFETY: `with_cell_ptr` validates `handle`.
    unsafe { sync_handle::with_cell_ptr(handle as i64, Op::Use, |ptr| lock_mutex_ptr(ptr, addr)) };
}

/// Unlock the mutex
///
/// # Safety
/// handle must be a valid locked mutex handle
#[no_mangle]
pub unsafe extern "C" fn pith_mutex_unlock(handle: *mut PithMutexHandle) {
    let addr = handle as usize;
    // SAFETY: `with_cell_ptr` validates `handle`.
    unsafe { sync_handle::with_cell_ptr(handle as i64, Op::Use, |ptr| unlock_mutex_ptr(ptr, addr)) };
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
