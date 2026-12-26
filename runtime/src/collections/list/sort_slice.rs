//! List sorting and slicing entrypoints (`pith_list_sort*`, `pith_list_slice*`).

use super::{
    pith_list_new, pith_list_push_value, with_list_mut_handle, with_list_ref_handle, ListImpl,
    PithList,
};
use crate::ffi_util::with_cstr_bytes2;

/// Compare two nullable C-string pointers lexicographically by raw bytes.
///
/// # Safety
/// Both `a` and `b` must be 0 or valid pointers to null-terminated C strings.
#[inline(always)]
unsafe fn compare_cstr_handles(a: i64, b: i64) -> std::cmp::Ordering {
    let ap = a as *const i8;
    let bp = b as *const i8;
    if ap.is_null() {
        return if bp.is_null() {
            std::cmp::Ordering::Equal
        } else {
            std::cmp::Ordering::Less
        };
    }
    if bp.is_null() {
        return std::cmp::Ordering::Greater;
    }
    // SAFETY: Caller guarantees both non-null pointers are valid C strings.
    unsafe { with_cstr_bytes2(ap, bp, |ab, bb| ab.cmp(bb)) }.unwrap_or(std::cmp::Ordering::Equal)
}

unsafe fn sort_strings_impl(impl_ref: &mut ListImpl) {
    if impl_ref.elem_size != 8 {
        return;
    }
    impl_ref.values8.sort_by(|&a, &b| {
        // SAFETY: Caller guarantees every 8-byte element is null or a valid C string.
        unsafe { compare_cstr_handles(a, b) }
    });
    impl_ref.sync_value_view();
}

/// Sort a list of C-string pointers in-place (lexicographic order).
///
/// # Safety
/// `list_ptr` is `i64` carrying the `PithList`'s internal ptr value;
/// each 8-byte element is a `*const i8` pointer to a null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_list_sort_strings(list_ptr: i64) {
    // SAFETY: `list_ptr` is validated by `with_list_mut_handle` and caller guarantees
    // every element is null or a valid C string.
    unsafe { with_list_mut_handle(list_ptr, |list| sort_strings_impl(list)) };
}

fn sort_i64_impl(impl_ref: &mut ListImpl) {
    if impl_ref.elem_size != 8 {
        return;
    }
    impl_ref.values8.sort();
    impl_ref.sync_value_view();
}

/// Order two floats held as raw bits: by value, `-0.0` before `0.0`, and NaN
/// last. The NaN rule is explicit because `0.0 / 0.0` has its sign bit set on
/// x86-64 and clear on ARM64, and `total_cmp` alone would follow the sign.
fn compare_f64_bits(a: i64, b: i64) -> std::cmp::Ordering {
    let (a, b) = (f64::from_bits(a as u64), f64::from_bits(b as u64));
    match (a.is_nan(), b.is_nan()) {
        (false, false) => a.total_cmp(&b),
        (a_nan, b_nan) => a_nan.cmp(&b_nan),
    }
}

/// Sort a list of `f64` values, stored as their bits, in numeric order.
fn sort_f64_impl(impl_ref: &mut ListImpl) {
    if impl_ref.elem_size != 8 {
        return;
    }
    impl_ref.values8.sort_by(|&a, &b| compare_f64_bits(a, b));
    impl_ref.sync_value_view();
}

/// Sort 64-bit unsigned values, whose top bit is part of the number.
fn sort_u64_impl(impl_ref: &mut ListImpl) {
    if impl_ref.elem_size != 8 {
        return;
    }
    impl_ref.values8.sort_by_key(|&value| value as u64);
    impl_ref.sync_value_view();
}

/// Sort a list of `i64` values in-place.
#[no_mangle]
pub unsafe extern "C" fn pith_list_sort(list_ptr: i64) {
    // SAFETY: `list_ptr` is validated by `with_list_mut_handle` before mutating.
    unsafe { with_list_mut_handle(list_ptr, sort_i64_impl) };
}

fn list_slice_impl(impl_ref: &ListImpl, start: i64, end: i64) -> PithList {
    // SAFETY: Allocates a fresh list with the source list's element tag.
    let new_list = unsafe { pith_list_new(8, impl_ref.type_tag as i32) };
    let len = impl_ref.len() as i64;
    let s = start.max(0).min(len) as usize;
    let e = end.max(0).min(len) as usize;
    for i in s..e {
        if let Some(val) = impl_ref.get_value(i) {
            // SAFETY: `new_list` is freshly allocated and `val` matches its element tag.
            unsafe { pith_list_push_value(new_list, val) };
        }
    }
    new_list
}

fn clone_list_elements(impl_ref: &ListImpl) -> PithList {
    // SAFETY: Allocates a fresh list with the source list's element tag.
    let new_list = unsafe { pith_list_new(8, impl_ref.type_tag as i32) };
    if impl_ref.uses_value_storage() && !impl_ref.values8.is_empty() {
        // SAFETY: `new_list` was just freshly allocated with exclusive access.
        let dst = unsafe { &mut *(new_list.ptr as *mut ListImpl) };
        let tag = impl_ref.type_tag;
        dst.values8.reserve(impl_ref.values8.len());
        for &val in &impl_ref.values8 {
            if tag != super::ListTypeTag::Primitive {
                // SAFETY: Elements in `impl_ref` match `tag`.
                unsafe { super::retain_element(tag, val) };
            }
            dst.values8.push(val);
        }
        dst.sync_value_view();
        return new_list;
    }
    for i in 0..impl_ref.len() {
        if let Some(val) = impl_ref.get_value(i) {
            // SAFETY: `new_list` is freshly allocated and `val` matches its element tag.
            unsafe { pith_list_push_value(new_list, val) };
        }
    }
    new_list
}

/// Return a shallow copy of a list, preserving its element tag and retaining
/// every counted element.
#[no_mangle]
pub unsafe extern "C" fn pith_list_copy(list_ptr: i64) -> i64 {
    // SAFETY: `list_ptr` is validated by `with_list_ref_handle` before reading.
    let new_list = unsafe { with_list_ref_handle(list_ptr, clone_list_elements) }
        // SAFETY: Allocates an empty primitive list when `list_ptr` is invalid.
        .unwrap_or_else(|| unsafe { pith_list_new(8, 0) });
    new_list.ptr as i64
}

/// Return a freshly allocated sub-slice of a list (Rust-callable backing for `pith_list_slice_copy`).
pub unsafe fn pith_list_slice(list_ptr: i64, start: i64, end: i64) -> i64 {
    // SAFETY: `list_ptr` is validated by `with_list_ref_handle` before reading.
    let new_list =
        unsafe { with_list_ref_handle(list_ptr, |impl_ref| list_slice_impl(impl_ref, start, end)) }
            // SAFETY: Allocates an empty primitive list when `list_ptr` is invalid.
            .unwrap_or_else(|| unsafe { pith_list_new(8, 0) });
    new_list.ptr as i64
}

#[no_mangle]
pub unsafe extern "C" fn pith_list_sort_copy(list_ptr: i64) -> i64 {
    // SAFETY: `list_ptr` is validated by `with_list_ref_handle` before reading.
    let new_list = unsafe { with_list_ref_handle(list_ptr, clone_list_elements) }
        // SAFETY: Allocates an empty primitive list when `list_ptr` is invalid.
        .unwrap_or_else(|| unsafe { pith_list_new(8, 0) });
    // SAFETY: `new_list` is a freshly allocated valid list.
    unsafe { pith_list_sort(new_list.ptr as i64) };
    new_list.ptr as i64
}

/// Return a copy of a `List[Float]` in numeric order.
#[no_mangle]
pub unsafe extern "C" fn pith_list_sort_floats_copy(list_ptr: i64) -> i64 {
    // SAFETY: `pith_list_copy` validates `list_ptr` and returns a fresh list.
    let copy = unsafe { pith_list_copy(list_ptr) };
    // SAFETY: `copy` is a freshly allocated valid list.
    unsafe { with_list_mut_handle(copy, sort_f64_impl) };
    copy
}

/// Return a copy of a `List[UInt]` or `List[UInt64]` in numeric order.
#[no_mangle]
pub unsafe extern "C" fn pith_list_sort_uints_copy(list_ptr: i64) -> i64 {
    // SAFETY: `pith_list_copy` validates `list_ptr` and returns a fresh list.
    let copy = unsafe { pith_list_copy(list_ptr) };
    // SAFETY: `copy` is a freshly allocated valid list.
    unsafe { with_list_mut_handle(copy, sort_u64_impl) };
    copy
}

#[no_mangle]
pub unsafe extern "C" fn pith_list_sort_strings_copy(list_ptr: i64) -> i64 {
    // SAFETY: `list_ptr` is validated by `with_list_ref_handle` before reading.
    let new_list = unsafe { with_list_ref_handle(list_ptr, clone_list_elements) }
        // SAFETY: Allocates an empty primitive list when `list_ptr` is invalid.
        .unwrap_or_else(|| unsafe { pith_list_new(8, 0) });
    // SAFETY: `new_list` is a freshly allocated valid string list.
    unsafe { pith_list_sort_strings(new_list.ptr as i64) };
    new_list.ptr as i64
}

#[no_mangle]
pub unsafe extern "C" fn pith_list_slice_copy(list_ptr: i64, start: i64, end: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { pith_list_slice(list_ptr, start, end) }
}
