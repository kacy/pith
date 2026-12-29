//! Integer-keyed map CRUD operations (handle-based API with specialized
//! inline `int_values8` fast path for scalar-valued maps).

use super::ops::{
    get_keyed, get_or_insert_keyed_handle, invalid_map_handle_exit, release_displaced, strict_miss,
};
use super::{
    map_magic_ok, with_map_mut_handle, with_map_ref_handle, KeyRef, KeyType, MapImpl, MapVal,
};
use crate::collections::list::{
    element_tag_from_code, release_element, run_store_barrier, ListTypeTag,
};
use crate::collections::StoreBarrier;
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
    // SAFETY: Preconditions forwarded from caller.
    unsafe { insert_ikey_kind_inner(map_handle, key, value, val_tag, false) };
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
    unsafe { insert_ikey_kind_inner(map_handle, key, value, val_tag, true) };
}

#[cold]
#[inline(never)]
unsafe fn insert_ikey_barrier_slow(
    map_handle: i64,
    key: i64,
    value: i64,
    barrier: StoreBarrier,
) {
    // SAFETY: No `&mut MapImpl` is live; `value` matches `barrier`'s tags.
    unsafe { barrier.run(value) };
    let displaced = {
        // SAFETY: `map_handle` remains valid across `barrier.run`.
        let impl_mut = unsafe { &mut *(map_handle as *mut MapImpl) };
        insert_ikey_raw(impl_mut, key, value)
    };
    if let Some((dtag, raw)) = displaced {
        // SAFETY: `raw` was owned by `map_handle` under `dtag`; `&mut MapImpl` borrow has ended.
        unsafe { release_displaced(dtag, raw) };
    }
}

#[inline(always)]
unsafe fn insert_ikey_kind_inner(
    map_handle: i64,
    key: i64,
    value: i64,
    val_tag: i64,
    takes_caller_count: bool,
) {
    // SAFETY: Magic check validates `map_handle` once up front.
    if !unsafe { map_magic_ok(map_handle as *const ()) } {
        return;
    }
    let tag = element_tag_from_code(val_tag as i32);
    // Single-borrow fast path when the store barrier is a no-op (owned value on
    // an unshared map whose tag matches or is adopted on empty, or a primitive
    // store): inserts directly and releases any displaced handle after `&mut` ends.
    let fast_or_barrier = {
        // SAFETY: Magic validated above; `&mut MapImpl` ends before any barrier/release.
        let impl_mut = unsafe { &mut *(map_handle as *mut MapImpl) };
        impl_mut.adopt_or_require_key_flavor(KeyType::Int, "map_insert_ikey");
        let extra = if impl_mut.val_tag == tag || tag == ListTypeTag::Primitive {
            ListTypeTag::Primitive
        } else if impl_mut.adopt_value_tag(tag) {
            ListTypeTag::Primitive
        } else {
            tag
        };
        let is_shared = impl_mut.is_shared();
        let noop_barrier = !is_shared
            && extra == ListTypeTag::Primitive
            && (takes_caller_count || impl_mut.val_tag == ListTypeTag::Primitive);
        if noop_barrier {
            Ok(insert_ikey_raw(impl_mut, key, value))
        } else {
            Err(StoreBarrier::new(
                impl_mut.val_tag,
                extra,
                is_shared,
                takes_caller_count,
            ))
        }
    };
    match fast_or_barrier {
        Ok(Some((dtag, raw))) => {
            // SAFETY: `raw` was owned by `map_handle` under `dtag`; `&mut MapImpl` borrow has ended.
            unsafe { release_displaced(dtag, raw) };
        }
        Ok(None) => {}
        Err(barrier) => {
            // SAFETY: Preconditions forwarded from caller; `&mut MapImpl` borrow has ended.
            unsafe { insert_ikey_barrier_slow(map_handle, key, value, barrier) };
        }
    }
}

#[must_use]
#[inline(always)]
fn insert_ikey_raw(impl_ref: &mut MapImpl, key: i64, value: i64) -> Option<(ListTypeTag, i64)> {
    crate::perf_stats!(PERF_MAP_INT_INSERTS += 1);
    if impl_ref.uses_int_values8() {
        crate::perf_count(&crate::PERF_MAP_INT_FAST_INSERTS, 1);
        impl_ref
            .insert_int_value(key, value)
            .and_then(|old| impl_ref.displaced_word_handle(old))
    } else {
        crate::perf_count(&crate::PERF_MAP_INT_FALLBACK_INSERTS, 1);
        impl_ref
            .insert(&KeyRef::Int(key), MapVal::Word(value))
            .and_then(|old| impl_ref.displaced_value_handle(old))
    }
}

#[inline(always)]
unsafe fn insert_ikey_inner(map_handle: i64, key: i64, value: i64, takes_caller_count: bool) {
    // SAFETY: Magic check validates `map_handle` once up front.
    if !unsafe { map_magic_ok(map_handle as *const ()) } {
        return;
    }
    let fast_or_barrier = {
        // SAFETY: Magic validated above; `&mut MapImpl` ends before any barrier/release.
        let impl_mut = unsafe { &mut *(map_handle as *mut MapImpl) };
        impl_mut.adopt_or_require_key_flavor(KeyType::Int, "map_insert_ikey");
        let is_shared = impl_mut.is_shared();
        let noop_barrier =
            !is_shared && (takes_caller_count || impl_mut.val_tag == ListTypeTag::Primitive);
        if noop_barrier {
            Ok(insert_ikey_raw(impl_mut, key, value))
        } else {
            Err(StoreBarrier::new(
                impl_mut.val_tag,
                ListTypeTag::Primitive,
                is_shared,
                takes_caller_count,
            ))
        }
    };
    match fast_or_barrier {
        Ok(Some((dtag, raw))) => {
            // SAFETY: `raw` was owned by `map_handle` under `dtag`; `&mut MapImpl` borrow has ended.
            unsafe { release_displaced(dtag, raw) };
        }
        Ok(None) => {}
        Err(barrier) => {
            // SAFETY: Preconditions forwarded from caller; `&mut MapImpl` borrow has ended.
            unsafe { insert_ikey_barrier_slow(map_handle, key, value, barrier) };
        }
    }
}

#[inline(always)]
fn map_get_ikey_impl(impl_ref: &MapImpl, key: i64) -> Option<i64> {
    impl_ref.require_key_flavor_read(KeyType::Int, "map_get_ikey");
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
    // SAFETY: Magic check validates `map_handle` before inspecting/mutating it.
    if !unsafe { map_magic_ok(map_handle as *const ()) } {
        return default;
    }
    let kind_tag = val_tag.map(|code| element_tag_from_code(code as i32));
    let prep = {
        // SAFETY: Magic validated above; borrow ends before any retain/share.
        let impl_mut = unsafe { &mut *(map_handle as *mut MapImpl) };
        impl_mut.adopt_or_require_key_flavor(KeyType::Int, "map_get_or_insert_ikey");
        crate::perf_stats!(PERF_MAP_INT_GETS += 1);
        let owns = match kind_tag {
            Some(tag) => impl_mut.adopt_value_tag(tag),
            None => true,
        };
        let map_val_tag = impl_mut.val_tag;
        let extra = match kind_tag {
            Some(tag) if !owns && tag != ListTypeTag::Primitive => tag,
            _ => ListTypeTag::Primitive,
        };
        let is_shared = impl_mut.is_shared();
        if let Some(fast) = &mut impl_mut.int_values8 {
            crate::perf_count(&crate::PERF_MAP_INT_FAST_GETS, 1);
            if map_val_tag == ListTypeTag::Primitive && extra == ListTypeTag::Primitive {
                return *fast.get_or_insert(key, default).0;
            }
            if let Some(existing) = fast.get(key) {
                return existing;
            }
            Some((map_val_tag, extra, is_shared))
        } else {
            None
        }
    };
    let Some((map_val_tag, extra, is_shared)) = prep else {
        crate::perf_count(&crate::PERF_MAP_INT_FALLBACK_GETS, 1);
        // SAFETY: `map_handle` validated above; `default` matches `kind_tag` / `val_tag`.
        return unsafe { get_or_insert_keyed_handle(map_handle, &KeyRef::Int(key), default, kind_tag) };
    };
    // SAFETY: No `&mut MapImpl` is live; `default` matches `map_val_tag` / `extra`.
    unsafe { run_store_barrier(map_val_tag, extra, is_shared, false, default) };
    let displaced = {
        // SAFETY: `map_handle` remains valid across `run_store_barrier`.
        let impl_mut = unsafe { &mut *(map_handle as *mut MapImpl) };
        impl_mut
            .insert_int_value(key, default)
            .and_then(|old| impl_mut.displaced_word_handle(old))
    };
    if let Some((tag, raw)) = displaced {
        // SAFETY: `raw` was owned by `map_handle` under `tag`.
        unsafe { release_element(tag, raw) };
    }
    default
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
#[inline(always)]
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
    // SAFETY: Preconditions forwarded from caller.
    unsafe { get_ikey_strict(map_handle, key, || key.to_string()) }
}

/// `pith_map_get_ikey_strict` for a map with unsigned keys: the diagnostic shows the key
/// as the program does.
///
/// # Safety
/// See `pith_map_get_ikey_strict`.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_ukey_strict(map_handle: i64, key: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { get_ikey_strict(map_handle, key, || (key as u64).to_string()) }
}

/// # Safety
/// See `pith_map_get_ikey_strict`.
#[inline(always)]
unsafe fn get_ikey_strict(map_handle: i64, key: i64, key_text: impl FnOnce() -> String) -> i64 {
    // SAFETY: `with_map_ref_handle` validates `map_handle` before reading from it.
    let Some(found) = (unsafe {
        with_map_ref_handle(map_handle, |impl_ref| map_get_ikey_impl(impl_ref, key))
    }) else {
        invalid_map_handle_exit();
    };
    match found {
        Some(v) => v,
        None => strict_miss(key_text()),
    }
}

#[inline(always)]
fn map_contains_ikey_impl(impl_ref: &MapImpl, key: i64) -> i64 {
    impl_ref.require_key_flavor_read(KeyType::Int, "map_contains_ikey");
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
    impl_ref.require_key_flavor_read(KeyType::Int, "map_remove_ikey");
    crate::perf_stats!(PERF_MAP_INT_REMOVES += 1);
    if impl_ref.uses_int_values8() {
        crate::perf_count(&crate::PERF_MAP_INT_FAST_REMOVES, 1);
        impl_ref
            .remove_int_value(key)
            .and_then(|old| impl_ref.displaced_word_handle(old))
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
        unsafe { release_displaced(tag, raw) };
    }
}
