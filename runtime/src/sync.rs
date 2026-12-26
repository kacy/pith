//! the synchronization types behind the protocols `make loom-check` explores.
//!
//! a normal build gets std's types. under `--cfg loom` the same names are
//! loom's, so a protocol written against this module (the blocking pool's
//! slot) runs unchanged inside a loom model, which tries every interleaving
//! and every weak-memory outcome it allows. code that is not model-checked
//! keeps importing std directly.

use std::sync::atomic::Ordering;

/// lock a std mutex through poisoning. a panic on another thread must not
/// wedge the runtime's bookkeeping, and none of the state behind these locks
/// has an invariant a panic could break.
#[inline]
pub(crate) fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// read-lock a std RwLock through poisoning.
#[inline]
pub(crate) fn read_lock<T>(rw: &std::sync::RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    rw.read().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// write-lock a std RwLock through poisoning.
#[inline]
pub(crate) fn write_lock<T>(rw: &std::sync::RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    rw.write().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// wait on a std condvar through poisoning.
#[inline]
pub(crate) fn wait<'a, T>(
    cvar: &std::sync::Condvar,
    guard: std::sync::MutexGuard<'a, T>,
) -> std::sync::MutexGuard<'a, T> {
    cvar.wait(guard)
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// timed wait on a std condvar through poisoning.
#[inline]
pub(crate) fn wait_timeout<'a, T>(
    cvar: &std::sync::Condvar,
    guard: std::sync::MutexGuard<'a, T>,
    dur: std::time::Duration,
) -> (std::sync::MutexGuard<'a, T>, std::sync::WaitTimeoutResult) {
    cvar.wait_timeout(guard, dur)
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// timed conditional wait on a std condvar through poisoning.
#[inline]
pub(crate) fn wait_timeout_while<'a, T, F>(
    cvar: &std::sync::Condvar,
    guard: std::sync::MutexGuard<'a, T>,
    dur: std::time::Duration,
    condition: F,
) -> (std::sync::MutexGuard<'a, T>, std::sync::WaitTimeoutResult)
where
    F: FnMut(&mut T) -> bool,
{
    cvar.wait_timeout_while(guard, dur, condition)
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// wait on a std condvar inside a cycle-collector native window: an OS-thread
/// waiter touches no heap handle while parked in the kernel, so a stop-the-world
/// GC rendezvous must not wait for it to wake.
///
/// The re-acquired mutex guard is dropped *before* exiting the native window so
/// that `exit_native()` never parks for GC while still holding `lock` (which
/// would block another mutator trying to acquire `lock` and stall STW until
/// timeout). The lock is re-acquired once back in the mutator state.
#[inline]
pub(crate) fn wait_native<'a, T>(
    lock: &'a std::sync::Mutex<T>,
    cvar: &std::sync::Condvar,
    guard: std::sync::MutexGuard<'a, T>,
) -> std::sync::MutexGuard<'a, T> {
    {
        let _native = crate::cycle::native_bracket();
        let reacquired = wait(cvar, guard);
        drop(reacquired);
    }
    self::lock(lock)
}

#[cfg(not(all(test, loom)))]
pub(crate) use std::sync::{atomic::AtomicU8, Mutex, MutexGuard};

#[cfg(all(test, loom))]
pub(crate) use loom::sync::{atomic::AtomicU8, Mutex, MutexGuard};

/// Lock a loom-abstracted `sync::Mutex` through poisoning.
#[inline]
pub(crate) fn lock_sync<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// a 32-bit atomic count, for a protocol that runs on words it does not own.
/// a struct's counts live in its raw header, so they are always std atomics
/// in the runtime; a model hands loom's atomic to the same function instead.
pub(crate) trait Count32 {
    fn load(&self, order: Ordering) -> u32;
    fn compare_exchange_weak(&self, current: u32, new: u32, success: Ordering, failure: Ordering)
        -> Result<u32, u32>;
}

macro_rules! impl_count32 {
    ($atomic:ty) => {
        impl Count32 for $atomic {
            #[inline(always)]
            fn load(&self, order: Ordering) -> u32 {
                <$atomic>::load(self, order)
            }
            #[inline(always)]
            fn compare_exchange_weak(
                &self,
                current: u32,
                new: u32,
                success: Ordering,
                failure: Ordering,
            ) -> Result<u32, u32> {
                <$atomic>::compare_exchange_weak(self, current, new, success, failure)
            }
        }
    };
}

impl_count32!(std::sync::atomic::AtomicU32);
#[cfg(all(test, loom))]
impl_count32!(loom::sync::atomic::AtomicU32);
