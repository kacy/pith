//! Core Pith runtime primitives: allocator helpers, refcounted C strings,
//! closures, structs & weak references, per-thread object pools, TLS globals,
//! and scalar/display builtins.

use std::alloc::{alloc, Layout};
use std::sync::atomic::AtomicU32;

pub(crate) mod closure;
pub(crate) mod cstring;
pub(crate) mod cstring_ops;
pub(crate) mod pool;
pub(crate) mod primitives;
pub(crate) mod struct_rc;
pub(crate) mod struct_weak;
pub(crate) mod tls;
pub(crate) mod unit_variant;
pub(crate) mod vec_parts;
#[cfg(test)]
mod tests;

pub use closure::*;
pub use cstring::*;
pub use cstring_ops::*;
pub use pool::{STRUCT_POOL_BYTES_OFFSET, STRUCT_POOL_HEADS_OFFSET, STRUCT_POOL_NEXT_OFFSET};
pub use primitives::*;
pub use struct_rc::*;
pub use struct_weak::*;
pub use tls::*;
pub use unit_variant::*;
pub(crate) use vec_parts::VecParts;

/// Runtime error trap codes the backends emit into `pith_runtime_error`.
pub const ERR_DIV_ZERO: i64 = 1;
pub const ERR_DIV_OVERFLOW: i64 = 2;
pub const ERR_ALLOC_FAILED: i64 = 3;
pub const ERR_INVALID_LAYOUT: i64 = 4;
pub const ERR_UNRESOLVED_CALL: i64 = 5;
pub const ERR_VALUE_ON_NONE: i64 = 6;
pub const ERR_INT_OVERFLOW: i64 = 7;
pub const ERR_OK_OF_FAILED: i64 = 8;
pub const ERR_ERR_OF_OK: i64 = 9;
pub const ERR_BUFFER_TOO_LARGE: i64 = 10;
pub const ERR_EQ_DEPTH: i64 = 11;

#[no_mangle]
pub unsafe extern "C" fn pith_runtime_error(code: i64) -> i64 {
    let message = match code {
        ERR_DIV_ZERO => "division by zero",
        ERR_DIV_OVERFLOW => "integer division overflow",
        ERR_ALLOC_FAILED => "allocation failed",
        ERR_INVALID_LAYOUT => "invalid allocation layout",
        ERR_UNRESOLVED_CALL => {
            "call to a function the compiler could not resolve — a compiler bug, not a problem in your program"
        }
        ERR_VALUE_ON_NONE => "value() on none",
        ERR_INT_OVERFLOW => "integer overflow",
        ERR_OK_OF_FAILED => "ok of a failed result",
        ERR_ERR_OF_OK => "err of a result that did not fail",
        ERR_BUFFER_TOO_LARGE => "byte buffer allocation failed",
        ERR_EQ_DEPTH => "equality depth limit exceeded (possible reference cycle)",
        _ => "runtime error",
    };
    // a compiler bug stops the program wherever it happens. allocation
    // failures and program errors go through `failure::fail_static` (zero
    // heap allocation), so an isolated server handler fails only that
    // request while unisolated code prints the error and exits with status 1.
    if code == ERR_UNRESOLVED_CALL {
        runtime_fatal!("{message}");
    }
    crate::failure::fail_static(message)
}

/// What compiled code calls for an index that is outside an array.
#[no_mangle]
#[cold]
pub extern "C" fn pith_array_index_error(index: i64, count: i64) {
    crate::failure::fail(format!(
        "array index out of bounds: {index} for array of length {count}"
    ))
}

pub(crate) fn pith_layout(size: usize, align: usize) -> Layout {
    match Layout::from_size_align(size, align) {
        Ok(layout) => layout,
        Err(_) => crate::failure::fail_static("invalid allocation layout"),
    }
}

pub(crate) unsafe fn pith_alloc(layout: Layout) -> *mut u8 {
    // SAFETY: Caller guarantees `layout` has non-zero size.
    let ptr = unsafe { alloc(layout) };
    if ptr.is_null() {
        crate::failure::fail_static("allocation failed");
    }
    ptr
}

/// Add one count and return the count before, like `fetch_add(1, Relaxed)`,
/// without the locked instruction while the program has a single thread.
#[inline(always)]
pub(crate) fn count_retain(count: &AtomicU32) -> u32 {
    use std::sync::atomic::Ordering;
    if crate::threads::alone() {
        let held = count.load(Ordering::Relaxed);
        count.store(held.wrapping_add(1), Ordering::Relaxed);
        return held;
    }
    count.fetch_add(1, Ordering::Relaxed)
}

/// Drop one count and return the count before, like `fetch_sub(1, Release)`.
/// A count of one belongs to the caller alone: no other owner is left to
/// retain or release concurrently, and the acquire load orders every earlier
/// owner's release before it. So the last release, the common case for a
/// temporary, is a load and a plain store instead of a locked
/// read-modify-write, and so is every release while the program has a single
/// thread.
#[inline(always)]
pub(crate) fn count_release(count: &AtomicU32) -> u32 {
    use std::sync::atomic::Ordering;
    let held = count.load(Ordering::Acquire);
    if held == 1 || crate::threads::alone() {
        count.store(held.wrapping_sub(1), Ordering::Relaxed);
        return held;
    }
    count.fetch_sub(1, Ordering::Release)
}

#[no_mangle]
pub extern "C" fn pith_second(_a: i64, b: i64) -> i64 {
    b
}
/// Build a pith `T?` optional value in the layout the codegen expects: none
/// is the null pointer, and Some is a two-slot struct with 1 in field 0 and
/// the payload in field 1. Used by runtime accessors that want to hand back
/// "not present" without collapsing it to a zero/empty sentinel.
pub(crate) fn optional_tuple(is_some: bool, value: i64) -> i64 {
    if !is_some {
        return 0;
    }
    // SAFETY: `pith_struct_alloc(2)` allocates a fresh 2-field struct.
    let tuple = unsafe { pith_struct_alloc(2) };
    if tuple == 0 {
        return 0;
    }
    // SAFETY: `tuple` points to 2 newly allocated writable `i64` field slots.
    unsafe {
        let ptr = tuple as *mut i64;
        *ptr = 1;
        *ptr.add(1) = value;
    }
    tuple
}

/// An optional getter's answer as a `T?`: see `optional_tuple`.
pub(crate) fn optional_from(found: Option<i64>) -> i64 {
    match found {
        Some(value) => optional_tuple(true, value),
        None => 0,
    }
}

/// An optional getter's answer as two registers, for a compiled caller that
/// unpacks it on the spot and never needs the Some shell: (1, value) for
/// Some and (0, 0) for none.
pub(crate) fn optional_pair(found: Option<i64>) -> crate::ffi_util::ResultPair {
    match found {
        Some(value) => crate::ffi_util::ResultPair {
            is_ok: 1,
            payload: value,
        },
        None => crate::ffi_util::ResultPair {
            is_ok: 0,
            payload: 0,
        },
    }
}
