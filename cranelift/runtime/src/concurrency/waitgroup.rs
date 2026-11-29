//! WaitGroup synchronization primitive
//!
//! A WaitGroup waits for a collection of tasks to finish.
//!
//! Like [`channel`], a waitgroup serves two kinds of waiter at once. An
//! **os-thread** caller (the main thread, or the whole os-thread task backend)
//! that would block on `wait()` condvar-waits. A **green task** must not park
//! its worker OS thread, so it registers itself on `green_waiters` under the
//! waitgroup lock and suspends its coroutine back to the scheduler, freeing
//! the worker to run other tasks; the `done()` that drains the counter to zero
//! re-enqueues it. `done()` therefore
//! wakes the green waiters alongside its `cvar.notify_all()`, so whichever kind
//! is parked makes progress.
//!
//! The lock order and wake/park race are handled exactly as in [`channel`]: the
//! waiter registers under the waitgroup lock and releases it before suspending,
//! and `wake_green_waiters` runs while holding the lock (waitgroup ->
//! queue). See the channel module header for the full reasoning.
//!
//! [`channel`]: crate::concurrency::channel

use crate::concurrency::green;
use crate::concurrency::sync_handle::{self, BlockCount, SyncHeader, WAITGROUP_MAGIC};
use std::sync::{Condvar, Mutex, MutexGuard};

/// WaitGroup state
pub struct WaitGroupState {
    count: usize,
    /// ids of green tasks suspended in `wait()`. woken when the counter
    /// reaches zero; empty (and free) whenever no green task is waiting, so the
    /// os-thread path is untouched.
    green_waiters: Vec<usize>,
}

/// a waitgroup is one allocation owned by its count (see `sync_handle`),
/// freed at the last release.
#[repr(C)]
pub struct PithWaitGroup {
    header: SyncHeader,
    lock: Mutex<WaitGroupState>,
    cvar: Condvar,
}

/// Opaque handle to a Pith WaitGroup
pub type PithWaitGroupHandle = PithWaitGroup;

/// the last count is gone, so no task waits: a waiter holds a count of its
/// own.
pub(crate) unsafe fn free_waitgroup(p: *mut PithWaitGroup) {
    // SAFETY: Caller guarantees `p` is an unowned `PithWaitGroup` from `Box::into_raw`.
    unsafe { sync_handle::free_box(p) };
}

fn lock_state(lock: &Mutex<WaitGroupState>) -> MutexGuard<'_, WaitGroupState> {
    crate::sync::lock(lock)
}

fn wait_state<'a>(
    cvar: &Condvar,
    state: MutexGuard<'a, WaitGroupState>,
) -> MutexGuard<'a, WaitGroupState> {
    // the wait is a native window for the cycle collector: no heap handle is
    // read until the condvar hands the lock back. the bracket's exit runs
    // holding the re-acquired waitgroup lock, which is safe: a stop that
    // parks us there stops only mutators, and the collection pass itself
    // never takes a waitgroup lock.
    crate::sync::wait_native(cvar, state)
}

/// wake every green task parked in `wait()` so it re-checks the counter. paired
/// with the `cvar.notify_all()` in `done()` so green and os-thread waiters are
/// signaled together. called while holding the waitgroup lock; `green::wake`
/// takes a run-queue lock under it (waitgroup -> queue).
fn wake_green_waiters(state: &mut WaitGroupState) {
    for id in std::mem::take(&mut state.green_waiters) {
        green::wake(id);
    }
}

/// block the current `wait()` caller until the next `done()`. an os-thread
/// caller condvar-waits; a green task registers on `green_waiters` under the
/// lock, releases it, and suspends its coroutine (never holding the lock
/// across the suspend, since the worker may re-enter this waitgroup).
fn block_on_wait<'a>(
    lock: &'a Mutex<WaitGroupState>,
    cvar: &Condvar,
    mut state: MutexGuard<'a, WaitGroupState>,
    green_task: Option<usize>,
) -> MutexGuard<'a, WaitGroupState> {
    match green_task {
        None => wait_state(cvar, state),
        Some(id) => {
            state.green_waiters.push(id);
            drop(state);
            green::park_current(id);
            let mut state = lock_state(lock);
            // the `done()` that meant us drained our entry. one that is still
            // there means this wake came from elsewhere; left behind, the
            // re-park would register the task twice and the drain would wake
            // it twice.
            if let Some(pos) = state.green_waiters.iter().rposition(|&waiter| waiter == id) {
                state.green_waiters.remove(pos);
            }
            state
        }
    }
}

/// Create a new WaitGroup
///
/// Returns an opaque handle to the waitgroup
#[no_mangle]
pub extern "C" fn pith_waitgroup_new() -> *mut PithWaitGroupHandle {
    let state = WaitGroupState {
        count: 0,
        green_waiters: Vec::new(),
    };
    Box::into_raw(Box::new(PithWaitGroup {
        header: SyncHeader::new(WAITGROUP_MAGIC),
        lock: Mutex::new(state),
        cvar: Condvar::new(),
    }))
}

#[inline(always)]
fn add_waitgroup(wg: &PithWaitGroup, delta: i64) {
    let mut state = lock_state(&wg.lock);
    let next = if delta >= 0 {
        match state.count.checked_add(delta as usize) {
            Some(v) if v <= i64::MAX as usize => v,
            _ => {
                drop(state);
                crate::failure::fail_static("waitgroup counter overflow");
            }
        }
    } else {
        state.count.saturating_sub(delta.unsigned_abs() as usize)
    };
    state.count = next;
    if state.count == 0 {
        wg.cvar.notify_all();
        wake_green_waiters(&mut state);
    }
}

#[inline(always)]
fn done_waitgroup(wg: &PithWaitGroup) {
    let mut state = lock_state(&wg.lock);
    if state.count > 0 {
        state.count -= 1;
    }
    if state.count == 0 {
        wg.cvar.notify_all();
        wake_green_waiters(&mut state);
    }
}

#[inline(always)]
unsafe fn wait_waitgroup_ptr(ptr: *const PithWaitGroup) {
    // Declared before any `&PithWaitGroup` borrow so `block` drops after the
    // borrow and guard end, never freeing memory behind a live `&PithWaitGroup`.
    let block = BlockCount::new(ptr as *const SyncHeader);
    {
        // SAFETY: `ptr` was validated by `with_sync_ptr` and is kept alive by the
        // caller's count or `block` for the duration of this inner scope.
        let wg = unsafe { &*ptr };
        // computed once: whether we run inside a green task does not change across a
        // suspend/resume. None means an os-thread caller, which condvar-waits.
        let green_task = green::current_task();
        let mut guard = lock_state(&wg.lock);
        while guard.count > 0 {
            block.take();
            guard = block_on_wait(&wg.lock, &wg.cvar, guard, green_task);
        }
    }
}

/// Add delta to the WaitGroup counter
///
/// # Safety
/// handle must be a valid waitgroup handle
#[no_mangle]
pub unsafe extern "C" fn pith_waitgroup_add(handle: *mut PithWaitGroupHandle, delta: i64) {
    // SAFETY: `handle` is validated by `with_sync_ref` before borrowing `PithWaitGroup`.
    unsafe {
        sync_handle::with_sync_ref(
            handle as *const (),
            WAITGROUP_MAGIC,
            crate::quarantine::Op::Use,
            |wg| add_waitgroup(wg, delta),
        )
    };
}

/// Decrement the WaitGroup counter (Done)
///
/// # Safety
/// handle must be a valid waitgroup handle
#[no_mangle]
pub unsafe extern "C" fn pith_waitgroup_done(handle: *mut PithWaitGroupHandle) {
    // SAFETY: `handle` is validated by `with_sync_ref` before borrowing `PithWaitGroup`.
    unsafe {
        sync_handle::with_sync_ref(
            handle as *const (),
            WAITGROUP_MAGIC,
            crate::quarantine::Op::Use,
            done_waitgroup,
        )
    };
}

/// Wait for the WaitGroup counter to reach zero
///
/// # Safety
/// handle must be a valid waitgroup handle
#[no_mangle]
pub unsafe extern "C" fn pith_waitgroup_wait(handle: *mut PithWaitGroupHandle) {
    // SAFETY: `handle` is validated by `with_sync_ptr`; `wait_waitgroup_ptr`
    // scopes `&PithWaitGroup` strictly inside the lifetime of its `BlockCount`.
    unsafe {
        sync_handle::with_sync_ptr::<PithWaitGroup, _>(
            handle as *const (),
            WAITGROUP_MAGIC,
            crate::quarantine::Op::Use,
            |ptr| wait_waitgroup_ptr(ptr),
        )
    };
}

#[cfg(test)]
fn waitgroup_green_waiters_len(wg: &PithWaitGroup) -> usize {
    lock_state(&wg.lock).green_waiters.len()
}

/// how many green waiter entries the waitgroup lists.
#[cfg(test)]
pub(crate) unsafe fn green_waiters_for_tests(handle: *mut PithWaitGroupHandle) -> usize {
    // SAFETY: `handle` is validated by `with_sync_ref` before borrowing `PithWaitGroup`.
    unsafe {
        sync_handle::with_sync_ref(
            handle as *const (),
            WAITGROUP_MAGIC,
            crate::quarantine::Op::Use,
            waitgroup_green_waiters_len,
        )
    }
    .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_waitgroup_handles_are_ignored() {
        unsafe {
            let handle = 12345usize as *mut PithWaitGroupHandle;
            pith_waitgroup_add(handle, 1);
            pith_waitgroup_done(handle);
            pith_waitgroup_wait(handle);
        }
    }

    #[test]
    fn negative_add_reaching_zero_wakes_waiters() {
        unsafe {
            let wg = pith_waitgroup_new();
            pith_waitgroup_add(wg, 2);
            let wg_addr = wg as usize;
            let (tx, rx) = std::sync::mpsc::channel();
            let waiter = std::thread::spawn(move || {
                pith_waitgroup_wait(wg_addr as *mut PithWaitGroupHandle);
                let _ = tx.send(());
            });
            std::thread::sleep(std::time::Duration::from_millis(20));
            // Decrementing via negative delta must wake waiters just like `done`.
            pith_waitgroup_add(wg, -2);
            assert!(
                rx.recv_timeout(std::time::Duration::from_secs(2)).is_ok(),
                "waitgroup waiter deadlocked after add(-2) reached zero"
            );
            waiter.join().unwrap();
            crate::concurrency::sync_handle::pith_sync_release(wg as i64);
        }
    }
}
