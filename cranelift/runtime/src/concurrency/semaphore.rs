//! Semaphore synchronization primitive
//!
//! A counting semaphore for limiting concurrent access.
//!
//! Like [`channel`], a semaphore serves two kinds of waiter at once. An
//! **os-thread** caller that would block in `acquire()` condvar-waits. A
//! **green task** must not park its worker OS thread, so it registers on
//! `green_waiters` under the semaphore lock and suspends its coroutine back to
//! the scheduler; a later `release()` re-enqueues it.
//!
//! ## one waiter per permit
//!
//! `release()` frees exactly one permit, so it wakes exactly one waiter: the
//! os-thread side does `cvar.notify_one()` and the green side wakes a single
//! parked task (FIFO, hence the `VecDeque`). This deliberately mirrors the
//! condvar `notify_one` rather than the channel's wake-all: a thundering herd of
//! green tasks all re-checking one permit would be wasteful, and semaphore
//! fairness matters. Waking both an os-thread waiter and a green waiter for one
//! permit is possible when both kinds are parked; that is a harmless spurious
//! wakeup; the loser re-checks `count == 0` under the lock and re-parks.
//!
//! The lock order and wake/park race are handled as in [`channel`]: the waiter
//! registers under the semaphore lock and releases it before suspending, and the
//! wake runs while holding the lock (semaphore -> queue).
//!
//! [`channel`]: crate::concurrency::channel

use crate::concurrency::green;
use crate::concurrency::sync_handle::{self, BlockCount, SyncHeader, SEMAPHORE_MAGIC};
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};

/// Semaphore state
pub struct SemaphoreState {
    count: usize,
    max: usize,
    /// ids of green tasks suspended in `acquire()`, in arrival order.
    /// `release()` wakes the front one, one waiter per freed permit. empty (and
    /// free) whenever no green task is waiting, so the os-thread path is
    /// untouched.
    green_waiters: VecDeque<usize>,
}

/// a semaphore is one allocation owned by its count (see `sync_handle`),
/// freed at the last release.
#[repr(C)]
pub struct PithSemaphore {
    header: SyncHeader,
    lock: Mutex<SemaphoreState>,
    cvar: Condvar,
}

/// Opaque handle to a Pith Semaphore
pub type PithSemaphoreHandle = PithSemaphore;

/// the last count is gone, so no task waits: a waiter holds a count of its
/// own.
pub(crate) unsafe fn free_semaphore(p: *mut PithSemaphore) {
    // SAFETY: Caller guarantees `p` is an unowned `PithSemaphore` from `Box::into_raw`.
    unsafe { sync_handle::free_box(p) };
}

fn lock_state(lock: &Mutex<SemaphoreState>) -> MutexGuard<'_, SemaphoreState> {
    crate::sync::lock(lock)
}

fn wait_state<'a>(
    cvar: &Condvar,
    state: MutexGuard<'a, SemaphoreState>,
) -> MutexGuard<'a, SemaphoreState> {
    // the wait is a native window for the cycle collector: no heap handle is
    // read until the condvar hands the lock back. the bracket's exit runs
    // holding the re-acquired semaphore lock, which is safe: a stop that
    // parks us there stops only mutators, and the collection pass itself
    // never takes a semaphore lock.
    crate::sync::wait_native(cvar, state)
}

/// wake a single green task parked in `acquire()` so it re-checks the permit
/// count. paired with the `cvar.notify_one()` in `release()`: one freed permit
/// wakes one waiter. called while holding the semaphore lock; `green::wake`
/// takes a run-queue lock under it (semaphore -> queue).
fn wake_one_green_waiter(state: &mut SemaphoreState) {
    if let Some(id) = state.green_waiters.pop_front() {
        green::wake(id);
    }
}

/// block the current `acquire()` caller until the next `release()`. an os-thread
/// caller condvar-waits; a green task registers on `green_waiters` under the
/// lock, releases it, and suspends its coroutine (never holding the lock
/// across the suspend, since the worker may re-enter this semaphore).
fn block_on_acquire<'a>(
    lock: &'a Mutex<SemaphoreState>,
    cvar: &Condvar,
    mut state: MutexGuard<'a, SemaphoreState>,
    green_task: Option<usize>,
) -> MutexGuard<'a, SemaphoreState> {
    match green_task {
        None => wait_state(cvar, state),
        Some(id) => {
            state.green_waiters.push_back(id);
            drop(state);
            green::park_current(id);
            let mut state = lock_state(lock);
            // a release that meant us popped our entry. one that is still
            // there means this wake came from elsewhere, and the caller is
            // about to re-check and maybe register again. a stale entry would
            // let a later release pop it and wake us instead of a task that
            // is really waiting, which then stays parked with a permit free.
            if let Some(pos) = state.green_waiters.iter().rposition(|&waiter| waiter == id) {
                state.green_waiters.remove(pos);
            }
            state
        }
    }
}

/// Create a new Semaphore
///
/// # Arguments
/// * `initial` - Initial count (number of permits available)
///
/// Returns an opaque handle to the semaphore
#[no_mangle]
pub extern "C" fn pith_semaphore_new(initial: i64) -> *mut PithSemaphoreHandle {
    let state = SemaphoreState {
        count: initial.max(0) as usize,
        max: initial.max(0) as usize,
        green_waiters: VecDeque::new(),
    };
    Box::into_raw(Box::new(PithSemaphore {
        header: SyncHeader::new(SEMAPHORE_MAGIC),
        lock: Mutex::new(state),
        cvar: Condvar::new(),
    }))
}

#[inline(always)]
unsafe fn acquire_semaphore_ptr(ptr: *const PithSemaphore) {
    // Declared before any `&PithSemaphore` borrow so `block` drops after the
    // borrow and guard end, never freeing memory behind a live `&PithSemaphore`.
    let block = BlockCount::new(ptr as *const SyncHeader);
    {
        // SAFETY: `ptr` was validated by `with_sync_ptr` and is kept alive by the
        // caller's count or `block` for the duration of this inner scope.
        let sem = unsafe { &*ptr };
        // computed once: whether we run inside a green task does not change across a
        // suspend/resume. None means an os-thread caller, which condvar-waits.
        let green_task = green::current_task();
        let mut guard = lock_state(&sem.lock);
        while guard.count == 0 {
            block.take();
            guard = block_on_acquire(&sem.lock, &sem.cvar, guard, green_task);
        }
        guard.count -= 1;
    }
}

#[inline(always)]
fn release_semaphore(sem: &PithSemaphore) {
    let mut state = lock_state(&sem.lock);
    if state.count < state.max {
        state.count += 1;
    }
    // one freed permit wakes one waiter: an os-thread waiter via notify_one, and
    // a single parked green task. see the module note on one-waiter-per-permit.
    sem.cvar.notify_one();
    wake_one_green_waiter(&mut state);
}

/// Acquire a permit from the semaphore (decrement counter)
///
/// Blocks until a permit is available.
///
/// # Safety
/// handle must be a valid semaphore handle
#[no_mangle]
pub unsafe extern "C" fn pith_semaphore_acquire(handle: *mut PithSemaphoreHandle) {
    // SAFETY: `handle` is validated by `with_sync_ptr`; `acquire_semaphore_ptr`
    // scopes `&PithSemaphore` strictly inside the lifetime of its `BlockCount`.
    unsafe {
        sync_handle::with_sync_ptr::<PithSemaphore, _>(
            handle as *const (),
            SEMAPHORE_MAGIC,
            crate::quarantine::Op::Use,
            |ptr| acquire_semaphore_ptr(ptr),
        )
    };
}

/// Release a permit to the semaphore (increment counter)
///
/// # Safety
/// handle must be a valid semaphore handle
#[no_mangle]
pub unsafe extern "C" fn pith_semaphore_release(handle: *mut PithSemaphoreHandle) {
    // SAFETY: `handle` is validated by `with_sync_ref` before borrowing `PithSemaphore`.
    unsafe {
        sync_handle::with_sync_ref(
            handle as *const (),
            SEMAPHORE_MAGIC,
            crate::quarantine::Op::Use,
            release_semaphore,
        )
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_semaphore_handles_are_ignored() {
        unsafe {
            let handle = 12345usize as *mut PithSemaphoreHandle;
            pith_semaphore_acquire(handle);
            pith_semaphore_release(handle);
        }
    }
}
