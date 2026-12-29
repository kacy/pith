//! Atomic integer cell
//!
//! A single shared integer that any task can read and write safely. Used
//! where a value must cross a task boundary without a lock or a channel
//! (a cancellation code, a shared counter), so the value stays coherent
//! across threads while a plain collection would race.
//!
//! A Semaphore and a WaitGroup are cells too. Their methods are Pith
//! functions in `std.runtime.sync`, which also wait for a cell to change
//! (`pith_cell_wait`).

use crate::concurrency::green;
use crate::concurrency::parking;
use crate::concurrency::sync_handle::{self, SyncHeader, ATOMIC_INT_MAGIC};
use std::sync::atomic::{AtomicI64, Ordering};

/// Cache-line-aligned atomic value so `value` sits on its own 64-byte line,
/// isolated from both `SyncHeader::refs` (avoiding retain/release vs fetch_add
/// bouncing) and adjacent `AtomicInt` allocations (e.g. histogram buckets).
#[repr(C, align(64))]
struct PaddedAtomicI64(AtomicI64);

/// A cell is validated by its magic word, the way lists and maps are, rather
/// than by a registry lookup. The registry took a lock on every load and
/// store, which made the one primitive meant to avoid a lock take one. A
/// cell is owned by its count (see `sync_handle`) and freed at the last
/// release, which scrubs the magic.
#[repr(C, align(64))]
pub struct Cell {
    header: SyncHeader,
    /// how many permits a semaphore has.
    limit: i64,
    value: PaddedAtomicI64,
}

const _: () = {
    assert!(std::mem::offset_of!(Cell, header) == 0);
    assert!(std::mem::offset_of!(Cell, value) == 64);
    assert!(std::mem::size_of::<Cell>() == 128);
    assert!(std::mem::align_of::<Cell>() == 64);
};

#[inline(always)]
unsafe fn with_whole_cell<R>(handle: i64, f: impl FnOnce(&Cell) -> R) -> Option<R> {
    // SAFETY: `Cell` is `#[repr(C, align(64))]` starting with `SyncHeader` tagged `ATOMIC_INT_MAGIC`.
    unsafe {
        sync_handle::with_sync_ref(
            handle as *const (),
            ATOMIC_INT_MAGIC,
            crate::quarantine::Op::Use,
            f,
        )
    }
}

#[inline(always)]
unsafe fn with_cell<R>(handle: i64, f: impl FnOnce(&AtomicI64) -> R) -> Option<R> {
    // SAFETY: the caller's handle, passed on.
    unsafe { with_whole_cell(handle, |cell| f(&cell.value.0)) }
}

/// the last count is gone.
pub(crate) unsafe fn free_cell(p: *mut Cell) {
    // SAFETY: Caller guarantees `p` is an unowned `Cell` from `Box::into_raw`.
    unsafe { sync_handle::free_box(p) };
}

#[inline(always)]
fn cell_get(cell: &AtomicI64) -> i64 {
    cell.load(Ordering::Acquire)
}

#[inline(always)]
fn cell_set(cell: &AtomicI64, value: i64) {
    cell.store(value, Ordering::Release);
}

#[inline(always)]
fn cell_compare_set(cell: &AtomicI64, expected: i64, new: i64) -> i64 {
    match cell.compare_exchange(expected, new, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => 1,
        Err(_) => 0,
    }
}

#[inline(always)]
fn cell_fetch_add(cell: &AtomicI64, delta: i64) -> i64 {
    cell.fetch_add(delta, Ordering::AcqRel)
}

#[inline(always)]
fn cell_fetch_sub(cell: &AtomicI64, delta: i64) -> i64 {
    cell.fetch_sub(delta, Ordering::AcqRel)
}

fn new_cell(initial: i64, limit: i64) -> i64 {
    let ptr = Box::into_raw(Box::new(Cell {
        header: SyncHeader::new(ATOMIC_INT_MAGIC),
        limit,
        value: PaddedAtomicI64(AtomicI64::new(initial)),
    }));
    ptr as i64
}

/// Create an atomic cell holding `initial`.
#[no_mangle]
pub extern "C" fn pith_atomic_int_new(initial: i64) -> i64 {
    new_cell(initial, 0)
}

/// Create a semaphore: a cell with the number of free permits.
#[no_mangle]
pub extern "C" fn pith_semaphore_new(permits: i64) -> i64 {
    new_cell(permits.max(0), permits.max(0))
}

/// Create a wait group: a cell with the number that it waits for.
#[no_mangle]
pub extern "C" fn pith_waitgroup_new() -> i64 {
    new_cell(0, 0)
}

/// How many permits a semaphore has, 0 for another cell, and -1 for a handle that is no cell.
///
/// # Safety
/// handle must be a valid atomic-cell handle or garbage (magic-checked).
#[no_mangle]
pub unsafe extern "C" fn pith_cell_limit(handle: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_whole_cell`.
    unsafe { with_whole_cell(handle, |cell| cell.limit) }.unwrap_or(-1)
}

/// Sleep until a wake of the cell (see `parking`): if it holds 0 for a
/// `while_zero` of 1, and if it holds something else for one of 0.
///
/// # Safety
/// handle must be a valid atomic-cell handle that the caller holds a count of
/// for the whole call, or garbage (magic-checked).
#[no_mangle]
pub unsafe extern "C" fn pith_cell_wait(handle: i64, while_zero: i64) {
    let must_wait = |value: i64| (value == 0) == (while_zero != 0);
    // SAFETY: `handle` is validated by `with_cell`, and the caller's count
    // keeps the cell alive during the sleep.
    unsafe { with_cell(handle, |cell| parking::wait(cell, false, must_wait)) };
}

/// Wake the one that has waited longest for the cell to change, or all.
///
/// # Safety
/// handle must be a valid atomic-cell handle or garbage (magic-checked).
#[no_mangle]
pub unsafe extern "C" fn pith_cell_wake(handle: i64, all: i64) {
    let wake = |cell: &AtomicI64| {
        if all != 0 {
            parking::wake_all(cell);
        } else {
            parking::wake_one(cell, green::wake);
        }
    };
    // SAFETY: `handle` is validated by `with_cell`.
    unsafe { with_cell(handle, wake) };
}

/// Read the current value.
///
/// # Safety
/// handle must be a valid atomic-cell handle or garbage (magic-checked).
#[no_mangle]
pub unsafe extern "C" fn pith_atomic_int_get(handle: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_cell` before borrowing its atomic value.
    unsafe { with_cell(handle, cell_get) }.unwrap_or(0)
}

/// Store a new value.
///
/// # Safety
/// handle must be a valid atomic-cell handle or garbage (magic-checked).
#[no_mangle]
pub unsafe extern "C" fn pith_atomic_int_set(handle: i64, value: i64) {
    // SAFETY: `handle` is validated by `with_cell` before borrowing its atomic value.
    unsafe { with_cell(handle, |cell| cell_set(cell, value)) };
}

/// Store `new` only if the cell currently holds `expected`; returns 1 on
/// success, 0 if another writer got there first. lets one writer claim a
/// cell exactly once (a context is cancelled for a single reason).
///
/// # Safety
/// handle must be a valid atomic-cell handle or garbage (magic-checked).
#[no_mangle]
pub unsafe extern "C" fn pith_atomic_int_compare_set(handle: i64, expected: i64, new: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_cell` before borrowing its atomic value.
    unsafe { with_cell(handle, |cell| cell_compare_set(cell, expected, new)) }.unwrap_or(0)
}

/// Atomically add `delta` to the cell and return its previous value.
///
/// # Safety
/// handle must be a valid atomic-cell handle or garbage (magic-checked).
#[no_mangle]
pub unsafe extern "C" fn pith_atomic_int_fetch_add(handle: i64, delta: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_cell` before borrowing its atomic value.
    unsafe { with_cell(handle, |cell| cell_fetch_add(cell, delta)) }.unwrap_or(0)
}

/// Atomically subtract `delta` from the cell and return its previous value.
///
/// # Safety
/// handle must be a valid atomic-cell handle or garbage (magic-checked).
#[no_mangle]
pub unsafe extern "C" fn pith_atomic_int_fetch_sub(handle: i64, delta: i64) -> i64 {
    // SAFETY: `handle` is validated by `with_cell` before borrowing its atomic value.
    unsafe { with_cell(handle, |cell| cell_fetch_sub(cell, delta)) }.unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::concurrency::sync_handle::pith_sync_release;

    #[test]
    fn fetch_add_and_fetch_sub_return_previous_values() {
        let h = pith_atomic_int_new(10);
        unsafe {
            assert_eq!(pith_atomic_int_fetch_add(h, 5), 10);
            assert_eq!(pith_atomic_int_get(h), 15);
            assert_eq!(pith_atomic_int_fetch_sub(h, 3), 15);
            assert_eq!(pith_atomic_int_get(h), 12);
            assert_eq!(pith_atomic_int_fetch_add(h, -2), 12);
            assert_eq!(pith_atomic_int_get(h), 10);
            pith_sync_release(h);
        }
    }
}
