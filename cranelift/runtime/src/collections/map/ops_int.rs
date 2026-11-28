//! Integer-keyed map CRUD operations (handle-based API with specialized
//! inline `int_values8` fast path for scalar-valued maps).

use super::ops::{
    get_keyed, get_or_insert_keyed, invalid_map_handle_exit, map_adopt_value_tag, strict_miss,
};
use super::{with_map_mut_handle, with_map_ref_handle, KeyRef, MapImpl, MapVal};
use crate::collections::list::{
    element_tag_from_code, release_element, retain_element, ListTypeTag,
};
use crate::ffi_util::ResultPair;
use crate::runtime_core::{optional_from, optional_pair};

/// Insert an i64 value with an integer key (handle-based API).
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_insert_ikey(map_handle: i64, key: i64, value: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { insert_ikey_inner(map_handle, key, value, false) };
}

/// Insert a value the caller owns under an integer key. The map takes the
/// caller's count instead of adding one of its own; see
/// `pith_map_insert_cstr_owned`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_insert_ikey_owned(map_handle: i64, key: i64, value: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { insert_ikey_inner(map_handle, key, value, true) };
}

/// Int-keyed borrowed store of a named heap kind; see
/// `pith_map_insert_cstr_kind`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_insert_ikey_kind(
    map_handle: i64,
    key: i64,
    value: i64,
    val_tag: i64,
) {
    // SAFETY: `map_adopt_value_tag` validates `map_handle`.
    let Some(owns) = (unsafe { map_adopt_value_tag(map_handle, val_tag) }) else {
        return;
    };
    if !owns {
        // SAFETY: Caller passes a value matching `val_tag`.
        unsafe { retain_element(element_tag_from_code(val_tag as i32), value) };
    }
    // SAFETY: Preconditions forwarded from caller.
    unsafe { insert_ikey_inner(map_handle, key, value, false) };
}

/// Int-keyed owned store of a named heap kind; see
/// `pith_map_insert_cstr_owned_kind`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_insert_ikey_owned_kind(
    map_handle: i64,
    key: i64,
    value: i64,
    val_tag: i64,
) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        map_adopt_value_tag(map_handle, val_tag);
        insert_ikey_inner(map_handle, key, value, true);
    }
}

#[must_use]
#[inline(always)]
unsafe fn insert_ikey_impl(
    impl_ref: &mut MapImpl,
    key: i64,
    value: i64,
    takes_caller_count: bool,
) -> Option<(ListTypeTag, i64)> {
    crate::perf_stats!(PERF_MAP_INT_INSERTS += 1);
    if impl_ref.uses_int_values8() {
        crate::perf_count(&crate::PERF_MAP_INT_FAST_INSERTS, 1);
        impl_ref.insert_int_value(key, value);
        None
    } else {
        crate::perf_count(&crate::PERF_MAP_INT_FALLBACK_INSERTS, 1);
        if !takes_caller_count {
            // SAFETY: Caller passes a handle matching `impl_ref.val_tag`.
            unsafe { impl_ref.retain_value(value) };
        }
        impl_ref
            .insert(&KeyRef::Int(key), MapVal::Word(value))
            .and_then(|old| impl_ref.displaced_value_handle(old))
    }
}

#[inline(always)]
unsafe fn insert_ikey_inner(map_handle: i64, key: i64, value: i64, takes_caller_count: bool) {
    // SAFETY: `with_map_mut_handle` validates `map_handle`; release displaced value after borrow ends.
    let displaced = unsafe {
        with_map_mut_handle(map_handle, |impl_ref| {
            insert_ikey_impl(impl_ref, key, value, takes_caller_count)
        })
    }
    .flatten();
    if let Some((tag, raw)) = displaced {
        // SAFETY: `raw` was owned by `map_handle` under `tag`.
        unsafe { release_element(tag, raw) };
    }
}

#[inline(always)]
fn map_get_ikey_impl(impl_ref: &MapImpl, key: i64) -> Option<i64> {
    crate::perf_stats!(PERF_MAP_INT_GETS += 1);
    if impl_ref.uses_int_values8() {
        crate::perf_count(&crate::PERF_MAP_INT_FAST_GETS, 1);
        impl_ref.get_int_value(key)
    } else {
        crate::perf_count(&crate::PERF_MAP_INT_FALLBACK_GETS, 1);
        get_keyed(impl_ref, &KeyRef::Int(key))
    }
}

/// Get value by integer key with a default if not found.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_default_ikey(map_handle: i64, key: i64, default: i64) -> i64 {
    // SAFETY: `with_map_ref_handle` validates `map_handle` before reading from it.
    unsafe { with_map_ref_handle(map_handle, |impl_ref| map_get_ikey_impl(impl_ref, key)) }
        .flatten()
        .unwrap_or(default)
}

#[inline(always)]
unsafe fn get_or_insert_ikey_inner(
    map_handle: i64,
    key: i64,
    default: i64,
    val_tag: Option<i64>,
) -> i64 {
    let kind_tag = val_tag.map(|code| element_tag_from_code(code as i32));
    let run = |impl_ref: &mut MapImpl| {
        crate::perf_stats!(PERF_MAP_INT_GETS += 1);
        if let Some(tag) = kind_tag {
            impl_ref.adopt_value_tag(tag);
        }
        if let Some(fast) = &mut impl_ref.int_values8 {
            crate::perf_count(&crate::PERF_MAP_INT_FAST_GETS, 1);
            return *fast.entry(key).or_insert(default);
        }
        crate::perf_count(&crate::PERF_MAP_INT_FALLBACK_GETS, 1);
        // SAFETY: Caller passes a value matching `kind_tag` / `impl_ref.val_tag`.
        unsafe { get_or_insert_keyed(impl_ref, &KeyRef::Int(key), default, kind_tag) }
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle` before mutating it.
    unsafe { with_map_mut_handle(map_handle, run) }.unwrap_or(default)
}

/// Return the existing value under integer `key`, or insert `default` and
/// return it; see `pith_map_get_or_insert_cstr`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_or_insert_ikey(
    map_handle: i64,
    key: i64,
    default: i64,
) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { get_or_insert_ikey_inner(map_handle, key, default, None) }
}

/// Kind-carrying `get_or_insert` for integer keys; see
/// `pith_map_get_or_insert_cstr_kind`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_or_insert_ikey_kind(
    map_handle: i64,
    key: i64,
    default: i64,
    val_tag: i64,
) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { get_or_insert_ikey_inner(map_handle, key, default, Some(val_tag)) }
}

/// Get an i64 value by integer key (test-only legacy helper; compiled code uses `pith_map_get_ikey_opt*`).
#[cfg(test)]
pub(super) unsafe fn pith_map_get_ikey(map_handle: i64, key: i64) -> i64 {
    // SAFETY: `with_map_ref_handle` validates `map_handle` before reading from it.
    unsafe { with_map_ref_handle(map_handle, |impl_ref| map_get_ikey_impl(impl_ref, key)) }
        .flatten()
        .unwrap_or(0)
}

/// Get an i64 value by integer key, wrapped in an Optional tuple. Returns
/// `Some(value)` when the key is present and `None` otherwise.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
unsafe fn map_get_ikey(map_handle: i64, key: i64) -> Option<i64> {
    // SAFETY: `with_map_ref_handle` validates `map_handle` before reading from it.
    unsafe { with_map_ref_handle(map_handle, |impl_ref| map_get_ikey_impl(impl_ref, key)) }
        .flatten()
}

#[no_mangle]
pub unsafe extern "C" fn pith_map_get_ikey_opt(map_handle: i64, key: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    optional_from(unsafe { map_get_ikey(map_handle, key) })
}

/// `pith_map_get_ikey_opt` as a register pair; see `optional_pair`.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_ikey_opt_pair(map_handle: i64, key: i64) -> ResultPair {
    // SAFETY: Preconditions forwarded from caller.
    optional_pair(unsafe { map_get_ikey(map_handle, key) })
}

/// Strict integer-key lookup for `map[k]`. Aborts with a structured
/// diagnostic on miss instead of returning a silent zero.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_ikey_strict(map_handle: i64, key: i64) -> i64 {
    // SAFETY: `with_map_ref_handle` validates `map_handle` before reading from it.
    let Some(found) = (unsafe {
        with_map_ref_handle(map_handle, |impl_ref| map_get_ikey_impl(impl_ref, key))
    }) else {
        invalid_map_handle_exit();
    };
    match found {
        Some(v) => v,
        None => strict_miss(key.to_string()),
    }
}

#[inline(always)]
fn map_contains_ikey_impl(impl_ref: &MapImpl, key: i64) -> i64 {
    crate::perf_stats!(PERF_MAP_INT_CONTAINS += 1);

    let contains = if impl_ref.uses_int_values8() {
        crate::perf_count(&crate::PERF_MAP_INT_FAST_CONTAINS, 1);
        impl_ref.contains_int_key(key)
    } else {
        crate::perf_count(&crate::PERF_MAP_INT_FALLBACK_CONTAINS, 1);
        impl_ref.contains_key(&KeyRef::Int(key))
    };

    i64::from(contains)
}

/// Check if an integer key exists in the map. Returns 1 if present, 0 otherwise.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_contains_ikey(map_handle: i64, key: i64) -> i64 {
    // SAFETY: `with_map_ref_handle` validates `map_handle` before probing it.
    unsafe { with_map_ref_handle(map_handle, |impl_ref| map_contains_ikey_impl(impl_ref, key)) }
        .unwrap_or(0)
}

#[must_use]
#[inline(always)]
fn map_remove_ikey_impl(impl_ref: &mut MapImpl, key: i64) -> Option<(ListTypeTag, i64)> {
    crate::perf_stats!(PERF_MAP_INT_REMOVES += 1);
    if impl_ref.uses_int_values8() {
        crate::perf_count(&crate::PERF_MAP_INT_FAST_REMOVES, 1);
        impl_ref.remove_int_value(key);
        None
    } else {
        crate::perf_count(&crate::PERF_MAP_INT_FALLBACK_REMOVES, 1);
        impl_ref
            .remove(&KeyRef::Int(key))
            .and_then(|old| impl_ref.displaced_value_handle(old))
    }
}

/// Remove an entry by integer key (handle-based API).
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_remove_ikey(map_handle: i64, key: i64) {
    // SAFETY: `with_map_mut_handle` validates `map_handle`; release displaced value after borrow ends.
    let displaced =
        unsafe { with_map_mut_handle(map_handle, |impl_ref| map_remove_ikey_impl(impl_ref, key)) }
            .flatten();
    if let Some((tag, raw)) = displaced {
        // SAFETY: `raw` was owned by `map_handle` under `tag`.
        unsafe { release_element(tag, raw) };
    }
}
