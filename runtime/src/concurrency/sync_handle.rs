//! The owner count shared by the four handle-backed sync primitives: Mutex,
//! WaitGroup, Semaphore and AtomicInt.
//!
//! Each primitive is a cell (see `atomic_int`), a boxed allocation that starts
//! with a `SyncHeader`, and the language counts its handle the way it counts a
//! channel's: retained on every copy, released at every scope exit, freed at
//! the last release. The emitter gives all four one rc kind, so retain and
//! release are one entry point each (`pith_sync_retain` /
//! `pith_sync_release`). The handle a program holds is the allocation's
//! address.
//!
//! As with a channel, a frame that operates on a handle holds a count for it
//! (a binding, a field of a live struct, an element of a live container, a
//! capture of a live closure), so the fast paths take no count of their own.
//! An operation that blocks is the exception: its caller may have borrowed the
//! handle from a holder another task owns, and that task may release the
//! holder while the call sleeps. A mutex therefore takes a count before it
//! waits and gives it back when it returns (`BlockCount`), off the uncontended
//! path. The methods of the others are Pith functions, whose caller holds a
//! count of what it passes.

use crate::handle_registry;
use crate::quarantine::{self, Op};
use crate::concurrency::atomic_int::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

/// "PATM"
pub(crate) const CELL_MAGIC: u32 = 0x5041_544d;

/// the front of a cell. `#[repr(C)]` on the header and on the cell pins the
/// magic word to offset 0.
#[repr(C)]
pub(crate) struct SyncHeader {
    pub(crate) magic: u32,
    /// owners: one per binding, field, element or capture holding the
    /// handle, plus one per blocked operation for the span of its call.
    refs: AtomicUsize,
}

impl SyncHeader {
    /// the header of a new primitive, holding its creator's count.
    pub(crate) fn new() -> SyncHeader {
        SyncHeader {
            magic: CELL_MAGIC,
            refs: AtomicUsize::new(1),
        }
    }

    #[cfg(test)]
    pub(crate) fn refs_for_tests(&self) -> usize {
        self.refs.load(Ordering::Relaxed)
    }
}

/// Validate `handle` as a cell and pass a `*const Cell` to `f`, which may drop
/// the last count and free the cell, so no borrow is held across it.
///
/// # Safety
/// `handle` must be a live cell (kept alive until all borrows inside `f` end)
/// or garbage rejected by alignment/magic.
#[inline(always)]
pub(crate) unsafe fn with_cell_ptr<R>(
    handle: i64,
    op: Op,
    f: impl FnOnce(*const Cell) -> R,
) -> Option<R> {
    let ptr = handle as *const Cell;
    if !handle_registry::plausibly_aligned::<Cell>(ptr as *const ()) {
        return None;
    }
    let header = ptr as *const SyncHeader;
    // SAFETY: Alignment verified; `magic_is` validates the magic word before `f` sees `ptr`.
    if !unsafe { quarantine::magic_is(std::ptr::addr_of!((*header).magic), CELL_MAGIC, op) } {
        return None;
    }
    Some(f(ptr))
}

/// Validate `handle` as a cell and borrow it for the duration of `f`.
///
/// # Safety
/// `handle` must be a live cell (kept alive for `f`) or garbage rejected by
/// alignment/magic.
#[inline(always)]
pub(crate) unsafe fn with_cell<R>(handle: i64, op: Op, f: impl FnOnce(&Cell) -> R) -> Option<R> {
    // SAFETY: `with_cell_ptr` validates alignment and magic; the cell stays live for `f`.
    unsafe { with_cell_ptr(handle, op, |ptr| f(&*ptr)) }
}

#[inline(always)]
fn retain_header(h: &SyncHeader) {
    h.refs.fetch_add(1, Ordering::Relaxed);
}

/// Decrement one owner count. Returns whether that was the last one, and the
/// caller must free the allocation.
#[inline(always)]
fn dec_count(h: &SyncHeader) -> bool {
    let prev = h.refs.fetch_sub(1, Ordering::Release);
    if prev > 1 {
        return false;
    }
    if prev == 0 {
        quarantine::over_release(quarantine::Kind::Sync);
        // an over-release: put the count back rather than wrap, the same
        // guard every other kind's release has.
        h.refs.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    acquire_last_count!(h.refs);
    true
}

/// One more owner of this handle: a binding, a field, an element or a capture
/// took a copy. Garbage handles are ignored, like every other kind.
///
/// # Safety
/// `handle` must be a live sync primitive or garbage (magic-checked).
#[no_mangle]
pub unsafe extern "C" fn pith_sync_retain(handle: i64) {
    // SAFETY: `with_cell` validates `handle`.
    unsafe { with_cell(handle, Op::Retain, |cell| retain_header(cell.header())) };
}

/// One owner fewer; the last owner frees the primitive.
///
/// # Safety
/// `handle` must be a live sync primitive or garbage (magic-checked).
#[no_mangle]
pub unsafe extern "C" fn pith_sync_release(handle: i64) {
    // SAFETY: `with_cell` validates `handle`.
    let last = unsafe { with_cell(handle, Op::Release, |cell| dec_count(cell.header())) };
    if last == Some(true) {
        // SAFETY: `dec_count` released the last count and the borrow of the cell has ended.
        unsafe { free_cell(handle as *mut Cell) };
    }
}

/// free a cell whose last count is gone: scrub the magic so a stale handle
/// fails validation, then drop the box, or keep it poisoned under quarantine.
///
/// # Safety
/// `p` must come from `Box::into_raw` and have no owner left.
#[cold]
#[inline(never)]
unsafe fn free_cell(p: *mut Cell) {
    // SAFETY: Caller guarantees `p` came from `Box::into_raw` and has no
    // remaining owners.
    unsafe {
        let magic = std::ptr::addr_of_mut!((*(p as *mut SyncHeader)).magic);
        *magic = 0;
        quarantine::free_box(p, magic, quarantine::Kind::Sync);
    }
}

/// the count a blocking operation takes for itself before it waits, so the
/// primitive outlives the call even if every language owner releases it
/// meanwhile. declare it before anything that borrows the primitive (a lock
/// guard): rust drops locals in reverse order, so the count goes last.
pub(crate) struct BlockCount {
    h: *const SyncHeader,
    taken: std::cell::Cell<bool>,
}

impl BlockCount {
    pub(crate) fn new(h: *const SyncHeader) -> BlockCount {
        BlockCount {
            h,
            taken: std::cell::Cell::new(false),
        }
    }

    /// idempotent: an operation that waits repeatedly pays one count.
    #[inline]
    pub(crate) fn take(&self) {
        if !self.taken.get() {
            // SAFETY: Caller's handle keeps `self.h` live when `take` is called.
            unsafe { &*self.h }.refs.fetch_add(1, Ordering::Relaxed);
            self.taken.set(true);
        }
    }
}

impl Drop for BlockCount {
    fn drop(&mut self) {
        if self.taken.get() {
            // SAFETY: `BlockCount` holds a refcount keeping `self.h` live through `dec_count`.
            let last = dec_count(unsafe { &*self.h });
            if last {
                // SAFETY: `dec_count` released the last count and no reference to `self.h` remains.
                unsafe { free_cell(self.h as *mut Cell) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn garbage_handles_are_ignored() {
        unsafe {
            pith_sync_retain(0);
            pith_sync_release(0);
            pith_sync_retain(12345);
            pith_sync_release(12345);
            // aligned, readable, and not a sync primitive
            let word: Box<u64> = Box::new(7);
            let p = &*word as *const u64 as i64;
            pith_sync_retain(p);
            pith_sync_release(p);
            assert_eq!(*word, 7);
        }
    }

    #[test]
    fn each_kind_counts_and_frees_at_zero() {
        let handles = [
            super::super::mutex::pith_mutex_new() as i64,
            super::super::atomic_int::pith_waitgroup_new(),
            super::super::atomic_int::pith_semaphore_new(1),
            super::super::atomic_int::pith_atomic_int_new(5),
        ];
        for h in handles {
            unsafe {
                let header = &*(h as *const SyncHeader);
                assert_eq!(header.refs_for_tests(), 1);
                pith_sync_retain(h);
                assert_eq!(header.refs_for_tests(), 2);
                pith_sync_release(h);
                assert_eq!(header.refs_for_tests(), 1);
                // the creator's count: this one frees, which valgrind and
                // the leak cases check
                pith_sync_release(h);
            }
        }
    }

    #[test]
    fn a_blocked_count_keeps_the_primitive_alive() {
        let h = super::super::mutex::pith_mutex_new() as i64;
        unsafe {
            let header = h as *const SyncHeader;
            let block = BlockCount::new(header);
            block.take();
            block.take();
            assert_eq!((*header).refs_for_tests(), 2);
            // the language's last owner goes while the operation is in flight
            pith_sync_release(h);
            assert_eq!((*header).refs_for_tests(), 1);
            assert_eq!((*header).magic, CELL_MAGIC);
            // the operation's own count is the last, and frees
            drop(block);
        }
    }

    #[test]
    fn contended_mutex_lock_survives_concurrent_last_release() {
        let m = super::super::mutex::pith_mutex_new();
        let addr = m as usize;
        unsafe {
            super::super::mutex::pith_mutex_lock(m);
            let waiter = std::thread::spawn(move || {
                super::super::mutex::pith_mutex_lock(addr as *mut super::super::mutex::PithMutexHandle);
            });
            // Wait until the waiter takes its BlockCount (refs goes 1 -> 2).
            let header = m as *const SyncHeader;
            while (*header).refs_for_tests() < 2 {
                std::thread::yield_now();
            }
            // Drop the last language owner before unlocking so BlockCount is
            // the sole remaining count keeping the mutex alive across lock + note_lock.
            pith_sync_release(m as i64);
            super::super::mutex::pith_mutex_unlock(m);
            waiter.join().unwrap();
        }
    }
}
