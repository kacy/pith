//! Collection types: List, Map, Set, plus shared RC/cycle-GC lifecycle and
//! store-barrier helpers.

/// A counting allocator for the key-path allocation tests; test builds only.
#[cfg(test)]
pub mod alloc_probe;
pub mod key;
pub mod list;
pub mod map;
pub mod set;

use crate::handle_registry::{self, MagicHandle};
use list::{release_element, retain_element, ListTypeTag};
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};

/// A magic-validated heap collection with an atomic strong reference count.
pub(crate) trait RefCountedHandle: MagicHandle {
    const QUARANTINE_KIND: crate::quarantine::Kind;
    fn rc(&self) -> &AtomicU32;
}

/// A refcounted collection that also participates in cycle-GC suspect tracking
/// and cross-task sharing marks via `cycle_flags`.
pub(crate) trait CycleTrackedHandle: RefCountedHandle {
    const CYCLE_KIND: u8;
    fn cycle_flags(&self) -> &AtomicU8;
}

/// Retain a magic-validated collection handle by one strong count.
#[inline(always)]
pub(crate) unsafe fn retain_rc_handle<T: RefCountedHandle>(handle: i64) {
    // SAFETY: `magic_ok_for` validates alignment and magic before atomic increment.
    if unsafe { handle_registry::magic_ok_for::<T>(handle as *const (), crate::quarantine::Op::Retain) } {
        unsafe { &*(handle as *const T) }
            .rc()
            .fetch_add(1, Ordering::Relaxed);
    }
}

/// Mark a cycle-tracked collection as a suspect. Outlined and cold so the
/// release fast path stays frameless when cycle GC is disabled.
#[cold]
#[inline(never)]
unsafe fn maybe_suspect_cycle<T: CycleTrackedHandle>(obj: &T, ptr: usize) {
    if obj.cycle_flags().fetch_or(1, Ordering::Relaxed) & 1 != 0 {
        return;
    }
    // SAFETY: Caller still holds a strong count on `ptr` across `cycle_suspect`.
    unsafe { crate::cycle::cycle_suspect(ptr, T::CYCLE_KIND) };
}

/// Decrement a non-cycle-tracked collection's refcount on release. Returns
/// `true` iff this release observed the final strong count (with acquire
/// synchronization) and the caller must tear down and free `ptr`.
#[inline(always)]
pub(crate) unsafe fn dec_rc_for_release<T: RefCountedHandle>(ptr: *const ()) -> bool {
    // SAFETY: `magic_ok_for` validates alignment and magic word.
    if !unsafe { handle_registry::magic_ok_for::<T>(ptr, crate::quarantine::Op::Release) } {
        return false;
    }
    // SAFETY: Magic validated; only the atomic refcount is accessed while shared.
    let obj = unsafe { &*(ptr as *const T) };
    let prev = crate::runtime_core::count_release(obj.rc());
    if prev > 1 {
        return false;
    }
    if prev == 0 {
        crate::quarantine::over_release(T::QUARANTINE_KIND);
        obj.rc().store(0, Ordering::Relaxed);
        return false;
    }
    acquire_last_count!(obj.rc());
    true
}

/// Decrement a cycle-tracked collection's refcount on release, running the
/// suspect hook before releasing our count if cycle GC is enabled. Returns
/// `Some(buffered)` iff this release observed the final strong count and the
/// caller must tear down and free (or graveyard-defer when `buffered`) `ptr`.
#[inline(always)]
pub(crate) unsafe fn dec_cycle_rc_for_release<T: CycleTrackedHandle>(
    ptr: *const (),
) -> Option<bool> {
    // SAFETY: `magic_ok_for` validates alignment and magic word.
    if !unsafe { handle_registry::magic_ok_for::<T>(ptr, crate::quarantine::Op::Release) } {
        return None;
    }
    // SAFETY: Magic validated; only atomic fields are accessed while shared.
    let obj = unsafe { &*(ptr as *const T) };
    if crate::cycle::cycle_gc_enabled() && obj.rc().load(Ordering::Relaxed) > 1 {
        // SAFETY: Caller still holds a strong count so `ptr` stays live across the hook.
        unsafe { maybe_suspect_cycle(obj, ptr as usize) };
    }
    let prev = crate::runtime_core::count_release(obj.rc());
    if prev > 1 {
        return None;
    }
    if prev == 0 {
        crate::quarantine::over_release(T::QUARANTINE_KIND);
        obj.rc().store(0, Ordering::Relaxed);
        return None;
    }
    acquire_last_count!(obj.rc());
    let buffered =
        crate::cycle::cycle_gc_enabled() && (obj.cycle_flags().load(Ordering::Relaxed) & 1) != 0;
    Some(buffered)
}

/// Current strong reference count of `handle`, or `None` if invalid.
pub(crate) unsafe fn cycle_strong_count<T: RefCountedHandle>(handle: i64) -> Option<u32> {
    // SAFETY: `with_handle_ref` validates `handle` before reading its refcount.
    unsafe { handle_registry::with_handle_ref::<T, _>(handle as *const (), |o| o.rc().load(Ordering::Relaxed)) }
}

/// Add `delta` to `handle`'s strong count (collector teardown guard).
pub(crate) unsafe fn cycle_guard_strong<T: RefCountedHandle>(handle: i64, delta: u32) {
    // SAFETY: `with_handle_ref` validates `handle` before updating its refcount.
    unsafe {
        handle_registry::with_handle_ref::<T, _>(handle as *const (), |o| {
            o.rc().fetch_add(delta, Ordering::Relaxed);
        });
    }
}

/// Clear the cycle-GC buffered bit on `handle` (no-op if already freed).
pub(crate) unsafe fn cycle_clear_buffered<T: CycleTrackedHandle>(handle: i64) {
    // SAFETY: `with_handle_ref` validates `handle` before clearing its buffered bit.
    unsafe {
        handle_registry::with_handle_ref::<T, _>(handle as *const (), |o| {
            o.cycle_flags().fetch_and(!1, Ordering::Relaxed);
        });
    }
}

/// Mark `handle` shared across tasks; returns `true` if this call set the bit.
pub(crate) unsafe fn cycle_mark_shared<T: CycleTrackedHandle>(handle: i64) -> bool {
    // SAFETY: `with_handle_ref` validates `handle` before setting its shared bit.
    unsafe {
        handle_registry::with_handle_ref::<T, _>(handle as *const (), |o| {
            o.cycle_flags()
                .fetch_or(crate::share::CONTAINER_SHARED_FLAG, Ordering::Release)
                & crate::share::CONTAINER_SHARED_FLAG
                == 0
        })
    }
    .unwrap_or(false)
}

/// Allocate an empty 8-byte primitive list handle (fallback for invalid views).
#[inline]
pub(crate) fn empty_list_handle() -> i64 {
    // SAFETY: `pith_list_new(8, 0)` always returns a valid empty primitive list.
    unsafe { list::pith_list_new(8, 0) }.ptr as i64
}

/// Descriptor for the retain + cross-task share store barrier executed while
/// no `&mut` borrow of the target container is live (preventing aliasing UB
/// when a container stores itself, e.g. `xs.push(xs)` or `m.insert(k, m)`).
#[derive(Clone, Copy)]
pub(crate) struct StoreBarrier {
    pub tag: ListTypeTag,
    pub extra: ListTypeTag,
    pub is_shared: bool,
    pub takes_caller_count: bool,
}

impl StoreBarrier {
    #[inline(always)]
    pub(crate) fn new(
        tag: ListTypeTag,
        extra: ListTypeTag,
        is_shared: bool,
        takes_caller_count: bool,
    ) -> Self {
        Self {
            tag,
            extra,
            is_shared,
            takes_caller_count,
        }
    }

    #[inline(always)]
    pub(crate) unsafe fn run(self, value: i64) {
        for t in [self.tag, self.extra] {
            if t != ListTypeTag::Primitive {
                if !self.takes_caller_count {
                    // SAFETY: `value` matches `t` per caller contract.
                    unsafe { retain_element(t, value) };
                }
                if self.is_shared {
                    // SAFETY: `value` matches `t` per caller contract.
                    unsafe { crate::share::share_value(value, t) };
                }
            }
        }
    }
}

/// Execute the anti-aliasing 3-phase container mutation protocol:
/// 1. Validate `ptr` once, run `prepare(&mut T)` to adopt tags / bounds-check
///    and capture a [`StoreBarrier`], then drop `&mut T`.
/// 2. Run `barrier.run(value)` with no `&mut T` live.
/// 3. Re-borrow `&mut T` to run `commit(&mut T)` returning `(result, displaced)`,
///    drop `&mut T`, and release any displaced element outside the borrow.
#[inline(always)]
pub(crate) unsafe fn store_with_barrier<T: MagicHandle, R>(
    ptr: *const (),
    value: i64,
    prepare: impl FnOnce(&mut T) -> Option<StoreBarrier>,
    commit: impl FnOnce(&mut T) -> (R, Option<(ListTypeTag, i64)>),
) -> Option<R> {
    // SAFETY: `magic_ok` validates alignment and magic once up front.
    if !unsafe { handle_registry::magic_ok::<T>(ptr) } {
        return None;
    }
    let barrier = {
        // SAFETY: Validated above; `&mut T` ends before `barrier.run`.
        let obj = unsafe { &mut *(ptr as *mut T) };
        prepare(obj)?
    };
    // SAFETY: No `&mut T` is live; `value` matches `barrier`'s tags.
    unsafe { barrier.run(value) };
    let (res, displaced) = {
        // SAFETY: `ptr` remains live and uniquely borrowed across `barrier.run`.
        let obj = unsafe { &mut *(ptr as *mut T) };
        commit(obj)
    };
    if let Some((dtag, raw)) = displaced {
        // SAFETY: `raw` was owned by the container under `dtag`.
        unsafe { release_element(dtag, raw) };
    }
    Some(res)
}
