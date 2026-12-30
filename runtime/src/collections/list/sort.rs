//! The sorts that `std/runtime/lists.pith` calls for a list of its own.

use super::{with_list_mut, PithList};
use crate::ffi_util::with_cstr_bytes2;
use std::cmp::Ordering;

/// Order two texts by their bytes, and null before all of them.
///
/// The tests for null return early. With them folded into the `None` of
/// `with_cstr_bytes2`, a sort of 40 to 1,000 strings takes 6 to 11% more cycles.
///
/// # Safety
/// Both must be 0 or valid C strings.
#[inline(always)]
unsafe fn compare_texts(a: i64, b: i64) -> Ordering {
    let ap = a as *const i8;
    let bp = b as *const i8;
    if ap.is_null() {
        return if bp.is_null() { Ordering::Equal } else { Ordering::Less };
    }
    if bp.is_null() {
        return Ordering::Greater;
    }
    // SAFETY: Forwarded from the caller.
    unsafe { with_cstr_bytes2(ap, bp, |a, b| a.cmp(b)) }.unwrap_or(Ordering::Equal)
}

/// Order two floats held as raw bits: by value, `-0.0` before `0.0`, and NaN
/// last. The NaN rule is explicit because `0.0 / 0.0` has its sign bit set on
/// x86-64 and clear on ARM64, and `total_cmp` alone would follow the sign.
fn compare_f64_bits(a: i64, b: i64) -> Ordering {
    let (a, b) = (f64::from_bits(a as u64), f64::from_bits(b as u64));
    match (a.is_nan(), b.is_nan()) {
        (false, false) => a.total_cmp(&b),
        (a_nan, b_nan) => a_nan.cmp(&b_nan),
    }
}

/// Sort a list of `Int` where it is.
///
/// # Safety
/// `list` must be a valid list handle of that kind.
#[no_mangle]
pub unsafe extern "C" fn pith_sort_ints(list: PithList) {
    // SAFETY: Forwarded from the caller.
    unsafe { with_list_mut(list, |list| list.values.sort()) };
}

/// The same for `UInt`, whose top bit is part of the number.
///
/// # Safety
/// As for `pith_sort_ints`.
#[no_mangle]
pub unsafe extern "C" fn pith_sort_uints(list: PithList) {
    // SAFETY: Forwarded from the caller.
    unsafe { with_list_mut(list, |list| list.values.sort_by_key(|&word| word as u64)) };
}

/// The same for `Float`, which the words have the bits of.
///
/// # Safety
/// As for `pith_sort_ints`.
#[no_mangle]
pub unsafe extern "C" fn pith_sort_floats(list: PithList) {
    // SAFETY: Forwarded from the caller.
    unsafe { with_list_mut(list, |list| list.values.sort_by(|&a, &b| compare_f64_bits(a, b))) };
}

/// The same for `String`, by bytes.
///
/// # Safety
/// As for `pith_sort_ints`.
#[no_mangle]
pub unsafe extern "C" fn pith_sort_texts(list: PithList) {
    // SAFETY: Forwarded from the caller, and each element is null or a string.
    unsafe { with_list_mut(list, |list| list.values.sort_by(|&a, &b| compare_texts(a, b))) };
}
