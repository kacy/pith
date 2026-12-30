//! List sorting and slicing entrypoints (`pith_list_sort*`, `pith_list_slice*`).

use super::{
    ctor::new_list, pith_list_push_value, with_list_mut, with_list_mut_handle, with_list_ref_handle, ListImpl,
    ListTypeTag, PithList,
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
    impl_ref.values.sort_by(|&a, &b| {
        // SAFETY: Caller guarantees every element is null or a valid C string.
        unsafe { compare_cstr_handles(a, b) }
    });
}

fn sort_i64_impl(impl_ref: &mut ListImpl) {
    impl_ref.values.sort();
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
    impl_ref.values.sort_by(|&a, &b| compare_f64_bits(a, b));
}

/// Sort 64-bit unsigned values, whose top bit is part of the number.
fn sort_u64_impl(impl_ref: &mut ListImpl) {
    impl_ref.values.sort_by_key(|&value| value as u64);
}

fn list_slice_impl(impl_ref: &ListImpl, start: i64, end: i64) -> PithList {
    let new_list = new_list(impl_ref.type_tag);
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
    let new_list = new_list(impl_ref.type_tag);
    if impl_ref.values.is_empty() {
        return new_list;
    }
    // SAFETY: `new_list` was just freshly allocated with exclusive access.
    let dst = unsafe { &mut *(new_list.ptr as *mut ListImpl) };
    let tag = impl_ref.type_tag;
    if tag != ListTypeTag::Primitive {
        for &val in impl_ref.values.iter() {
            // SAFETY: Elements in `impl_ref` match `tag`.
            unsafe { super::retain_element(tag, val) };
        }
    }
    dst.values = impl_ref.values.to_vec().into();
    new_list
}

/// Return a shallow copy of a list, preserving its element tag and retaining
/// every counted element.
#[no_mangle]
pub unsafe extern "C" fn pith_list_copy(list_ptr: i64) -> i64 {
    // SAFETY: `list_ptr` is validated by `with_list_ref_handle` before reading.
    let new_list = unsafe { with_list_ref_handle(list_ptr, clone_list_elements) }
        .unwrap_or_else(|| new_list(ListTypeTag::Primitive));
    new_list.ptr as i64
}

/// Return a freshly allocated sub-slice of a list (Rust-callable backing for `pith_list_slice_copy`).
pub unsafe fn pith_list_slice(list_ptr: i64, start: i64, end: i64) -> i64 {
    // SAFETY: `list_ptr` is validated by `with_list_ref_handle` before reading.
    let new_list =
        unsafe { with_list_ref_handle(list_ptr, |impl_ref| list_slice_impl(impl_ref, start, end)) }
            .unwrap_or_else(|| new_list(ListTypeTag::Primitive));
    new_list.ptr as i64
}

#[no_mangle]
pub unsafe extern "C" fn pith_list_sort_copy(list_ptr: i64) -> i64 {
    // SAFETY: `list_ptr` is validated by `with_list_ref_handle` before reading.
    let new_list = unsafe { with_list_ref_handle(list_ptr, clone_list_elements) }
        .unwrap_or_else(|| new_list(ListTypeTag::Primitive));
    // SAFETY: `new_list` is a freshly allocated valid list.
    unsafe { with_list_mut_handle(new_list.ptr as i64, sort_i64_impl) };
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
        .unwrap_or_else(|| new_list(ListTypeTag::Primitive));
    // SAFETY: `new_list` is a fresh list with the strings of the first one, or empty.
    unsafe { with_list_mut_handle(new_list.ptr as i64, |list| sort_strings_impl(list)) };
    new_list.ptr as i64
}

#[no_mangle]
pub unsafe extern "C" fn pith_list_slice_copy(list_ptr: i64, start: i64, end: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { pith_list_slice(list_ptr, start, end) }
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
    unsafe { with_list_mut(list, |list| list.values.sort_by(|&a, &b| compare_cstr_handles(a, b))) };
}
