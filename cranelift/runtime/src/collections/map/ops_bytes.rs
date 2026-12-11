//! Bytes-keyed map CRUD operations (content-hashed `Bytes` keys).
//!
//! A `Bytes` key is stored the way a string key is: as the map's own copy of
//! the content. The handle the caller passes is only read, never retained, so
//! the caller keeps whatever count it holds on it, and a map releases nothing
//! key-wise when it frees.

use super::ops::{
    get_keyed, get_keyed_strict, get_or_insert_keyed_handle, insert_keyed_raw,
    invalid_map_handle_exit, prepare_kind_barrier_in, remove_keyed, strict_miss,
};
use super::{
    map_magic_ok, require_key_flavor, with_bytes_key, with_map_mut_handle, with_map_ref_handle,
    KeyRef, KeyType, MapImpl,
};
use crate::collections::list::{
    element_tag_from_code, release_element, run_store_barrier, ListTypeTag,
};
use crate::ffi_util::ResultPair;
use crate::runtime_core::{optional_from, optional_pair};

/// Insert a value under a bytes key.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `key` must be a bytes handle or null.
#[no_mangle]
pub unsafe extern "C" fn pith_map_insert_bkey(map_handle: i64, key: i64, value: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { insert_bkey_inner(map_handle, key, value, false) };
}

/// Insert a value the caller owns under a bytes key; see
/// `pith_map_insert_cstr_owned`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `key` must be a bytes handle or null.
#[no_mangle]
pub unsafe extern "C" fn pith_map_insert_bkey_owned(map_handle: i64, key: i64, value: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { insert_bkey_inner(map_handle, key, value, true) };
}

/// Insert a borrowed value of a named heap kind under a bytes key; see
/// `pith_map_insert_cstr_kind`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `key` must be a bytes handle or null.
#[no_mangle]
pub unsafe extern "C" fn pith_map_insert_bkey_kind(
    map_handle: i64,
    key: i64,
    value: i64,
    val_tag: i64,
) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { insert_bkey_kind_inner(map_handle, key, value, val_tag, false) };
}

/// Insert an owned value of a named heap kind under a bytes key; see
/// `pith_map_insert_cstr_owned_kind`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `key` must be a bytes handle or null.
#[no_mangle]
pub unsafe extern "C" fn pith_map_insert_bkey_owned_kind(
    map_handle: i64,
    key: i64,
    value: i64,
    val_tag: i64,
) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { insert_bkey_kind_inner(map_handle, key, value, val_tag, true) };
}

#[inline(always)]
unsafe fn insert_bkey_kind_inner(
    map_handle: i64,
    key: i64,
    value: i64,
    val_tag: i64,
    takes_caller_count: bool,
) {
    // SAFETY: Magic check validates `map_handle` before inspecting/mutating it.
    if !unsafe { map_magic_ok(map_handle as *const ()) } {
        return;
    }
    {
        // SAFETY: Magic validated above; check key flavor before borrowing `key`.
        let impl_ref = unsafe { &*(map_handle as *const MapImpl) };
        require_key_flavor(impl_ref.key_type, KeyType::Bytes, "map_insert_bkey");
    }
    let do_insert = |map_key: &KeyRef<'_>| {
        let (tag, extra, is_shared) = {
            // SAFETY: `map_handle` validated above; borrow ends before `run_store_barrier`.
            let impl_mut = unsafe { &mut *(map_handle as *mut MapImpl) };
            prepare_kind_barrier_in(impl_mut, val_tag)
        };
        // SAFETY: No `&mut MapImpl` is live; `value` matches `val_tag`.
        unsafe { run_store_barrier(tag, extra, is_shared, takes_caller_count, value) };
        // SAFETY: `map_handle` remains valid across `run_store_barrier`.
        let impl_mut = unsafe { &mut *(map_handle as *mut MapImpl) };
        insert_keyed_raw(impl_mut, map_key, value)
    };
    // SAFETY: `with_bytes_key` validates `key` and scopes its borrowed slice.
    let displaced = unsafe { with_bytes_key(key, do_insert) }.flatten();
    if let Some((tag, raw)) = displaced {
        // SAFETY: `raw` was owned by `map_handle` under `tag`.
        unsafe { release_element(tag, raw) };
    }
}

#[inline(always)]
unsafe fn insert_bkey_inner(map_handle: i64, key: i64, value: i64, takes_caller_count: bool) {
    // SAFETY: Magic check validates `map_handle` before inspecting/mutating it.
    if !unsafe { map_magic_ok(map_handle as *const ()) } {
        return;
    }
    let (val_tag, is_shared) = {
        // SAFETY: Magic validated above; check key flavor and read tag before borrowing `key`.
        let impl_ref = unsafe { &*(map_handle as *const MapImpl) };
        require_key_flavor(impl_ref.key_type, KeyType::Bytes, "map_insert_bkey");
        (impl_ref.val_tag, impl_ref.is_shared())
    };
    let do_insert = |map_key: &KeyRef<'_>| {
        // SAFETY: No `&mut MapImpl` is live; `value` matches `val_tag`.
        unsafe {
            run_store_barrier(
                val_tag,
                ListTypeTag::Primitive,
                is_shared,
                takes_caller_count,
                value,
            );
        }
        // SAFETY: `map_handle` remains valid across `run_store_barrier`.
        let impl_mut = unsafe { &mut *(map_handle as *mut MapImpl) };
        insert_keyed_raw(impl_mut, map_key, value)
    };
    // SAFETY: `with_bytes_key` validates `key` and scopes its borrowed slice.
    let displaced = unsafe { with_bytes_key(key, do_insert) }.flatten();
    if let Some((tag, raw)) = displaced {
        // SAFETY: `raw` was owned by `map_handle` under `tag`.
        unsafe { release_element(tag, raw) };
    }
}

/// Get a value by bytes key (test-only legacy helper; compiled code uses `pith_map_get_bkey_opt*`).
#[cfg(test)]
pub(super) unsafe fn pith_map_get_bkey(map_handle: i64, key: i64) -> i64 {
    let run = |impl_ref: &MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::Bytes, "map_get_bkey");
        // SAFETY: `with_bytes_key` validates `key` and scopes its borrowed slice.
        unsafe { with_bytes_key(key, |map_key| get_keyed(impl_ref, map_key)) }.flatten()
    };
    // SAFETY: `with_map_ref_handle` validates `map_handle` before reading from it.
    unsafe { with_map_ref_handle(map_handle, run) }
        .flatten()
        .unwrap_or(0)
}

/// Get a value by bytes key, wrapped in an Optional tuple; see
/// `pith_map_get_cstr_opt`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
unsafe fn map_get_bkey(map_handle: i64, key: i64) -> Option<i64> {
    let run = |impl_ref: &MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::Bytes, "map_get_bkey_opt");
        // SAFETY: `with_bytes_key` validates `key` and scopes its borrowed slice.
        unsafe { with_bytes_key(key, |map_key| get_keyed(impl_ref, map_key)) }.flatten()
    };
    // SAFETY: `with_map_ref_handle` validates `map_handle` before reading from it.
    unsafe { with_map_ref_handle(map_handle, run) }.flatten()
}

#[no_mangle]
pub unsafe extern "C" fn pith_map_get_bkey_opt(map_handle: i64, key: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    optional_from(unsafe { map_get_bkey(map_handle, key) })
}

/// `pith_map_get_bkey_opt` as a register pair; see `optional_pair`.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_bkey_opt_pair(map_handle: i64, key: i64) -> ResultPair {
    // SAFETY: Preconditions forwarded from caller.
    optional_pair(unsafe { map_get_bkey(map_handle, key) })
}

#[inline(always)]
unsafe fn with_bytes_slice_range<R>(
    bytes_handle: i64,
    start: i64,
    end: i64,
    f: impl FnOnce(&[u8]) -> R,
) -> Option<R> {
    // SAFETY: `with_bytes` validates `bytes_handle` before borrowing its slice.
    unsafe {
        crate::bytes::with_bytes(bytes_handle, |data| {
            let len = data.len() as i64;
            // Identical clamping to `pith_bytes_slice` (`bytes_slice_impl`): an inverted
            // range clamps `end` up to `start` (empty slice).
            let start_idx = start.max(0).min(len);
            let end_idx = end.max(start_idx).min(len);
            f(&data[start_idx as usize..end_idx as usize])
        })
    }
}

#[inline(always)]
unsafe fn map_get_bkey_slice(
    map_handle: i64,
    bytes_handle: i64,
    start: i64,
    end: i64,
) -> Option<i64> {
    let run = |impl_ref: &MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::Bytes, "map_get_bkey_opt");
        // SAFETY: `with_bytes_slice_range` validates `bytes_handle` and bounds-clamps `[start..end)`.
        unsafe {
            with_bytes_slice_range(bytes_handle, start, end, |slice| {
                get_keyed(impl_ref, &KeyRef::Bytes(slice))
            })
        }
        .flatten()
    };
    // SAFETY: `with_map_ref_handle` validates `map_handle` before reading from it.
    unsafe { with_map_ref_handle(map_handle, run) }.flatten()
}

/// Zero-copy `map.get(bytes.slice(buf, start, end))`: validates `buf`, clamps
/// `[start..end)` identically to `pith_bytes_slice`, and probes `map_handle`
/// directly on the borrowed byte slice without allocating a `PithBytes`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `bytes_handle` must be a valid `PithBytes` handle or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_bkey_slice_opt(
    map_handle: i64,
    bytes_handle: i64,
    start: i64,
    end: i64,
) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    optional_from(unsafe { map_get_bkey_slice(map_handle, bytes_handle, start, end) })
}

/// `pith_map_get_bkey_slice_opt` as a register pair; see `optional_pair`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `bytes_handle` must be a valid `PithBytes` handle or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_bkey_slice_opt_pair(
    map_handle: i64,
    bytes_handle: i64,
    start: i64,
    end: i64,
) -> ResultPair {
    // SAFETY: Preconditions forwarded from caller.
    optional_pair(unsafe { map_get_bkey_slice(map_handle, bytes_handle, start, end) })
}

/// Zero-copy `map.contains_key(bytes.slice(buf, start, end))`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `bytes_handle` must be a valid `PithBytes` handle or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_map_contains_bkey_slice(
    map_handle: i64,
    bytes_handle: i64,
    start: i64,
    end: i64,
) -> i64 {
    let run = |impl_ref: &MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::Bytes, "map_contains_bkey");
        // SAFETY: `with_bytes_slice_range` validates `bytes_handle` and bounds-clamps `[start..end)`.
        let found = unsafe {
            with_bytes_slice_range(bytes_handle, start, end, |slice| {
                impl_ref.contains_key(&KeyRef::Bytes(slice))
            })
        }
        .unwrap_or(false);
        i64::from(found)
    };
    // SAFETY: `with_map_ref_handle` validates `map_handle` before probing it.
    unsafe { with_map_ref_handle(map_handle, run) }.unwrap_or(0)
}

/// Get a value by bytes key, exiting with a diagnostic on a miss: the
/// strict path for `m[k]`, see `pith_map_get_cstr_strict`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_bkey_strict(map_handle: i64, key: i64) -> i64 {
    let run = |impl_ref: &MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::Bytes, "map_get_bkey_strict");
        // SAFETY: `with_bytes_key` validates `key` and scopes its borrowed slice.
        match unsafe { with_bytes_key(key, |map_key| get_keyed_strict(impl_ref, map_key)) } {
            Some(v) => v,
            None => strict_miss(String::from("<not a bytes value>")),
        }
    };
    // SAFETY: `with_map_ref_handle` validates `map_handle` before reading from it.
    match unsafe { with_map_ref_handle(map_handle, run) } {
        Some(v) => v,
        None => invalid_map_handle_exit(),
    }
}

/// Check if a bytes key exists in the map. Returns 1 if present, 0 otherwise.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_contains_bkey(map_handle: i64, key: i64) -> i64 {
    let run = |impl_ref: &MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::Bytes, "map_contains_bkey");
        // SAFETY: `with_bytes_key` validates `key` and scopes its borrowed slice.
        let found = unsafe { with_bytes_key(key, |map_key| impl_ref.contains_key(map_key)) }
            .unwrap_or(false);
        i64::from(found)
    };
    // SAFETY: `with_map_ref_handle` validates `map_handle` before probing it.
    unsafe { with_map_ref_handle(map_handle, run) }.unwrap_or(0)
}

/// Get value by bytes key with a default if not found.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_default_bkey(map_handle: i64, key: i64, default: i64) -> i64 {
    let run = |impl_ref: &MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::Bytes, "map_get_default_bkey");
        // SAFETY: `with_bytes_key` validates `key` and scopes its borrowed slice.
        unsafe { with_bytes_key(key, |map_key| get_keyed(impl_ref, map_key)) }.flatten()
    };
    // SAFETY: `with_map_ref_handle` validates `map_handle` before reading from it.
    unsafe { with_map_ref_handle(map_handle, run) }
        .flatten()
        .unwrap_or(default)
}

#[inline(always)]
unsafe fn get_or_insert_bkey_inner(
    map_handle: i64,
    key: i64,
    default: i64,
    val_tag: Option<i64>,
) -> i64 {
    // SAFETY: Magic check validates `map_handle` before inspecting/mutating it.
    if !unsafe { map_magic_ok(map_handle as *const ()) } {
        return default;
    }
    {
        // SAFETY: Magic validated above; check key flavor before borrowing `key`.
        let impl_ref = unsafe { &*(map_handle as *const MapImpl) };
        require_key_flavor(impl_ref.key_type, KeyType::Bytes, "map_get_or_insert_bkey");
    }
    let kind_tag = val_tag.map(|code| element_tag_from_code(code as i32));
    // SAFETY: `with_bytes_key` validates `key` and scopes its borrowed slice.
    unsafe {
        with_bytes_key(key, |map_key| {
            get_or_insert_keyed_handle(map_handle, map_key, default, kind_tag)
        })
    }
    .unwrap_or(default)
}

/// Return the existing value under bytes `key`, or insert `default` and return
/// it; see `pith_map_get_or_insert_cstr`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `key` must be a bytes handle or null.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_or_insert_bkey(
    map_handle: i64,
    key: i64,
    default: i64,
) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { get_or_insert_bkey_inner(map_handle, key, default, None) }
}

/// Kind-carrying `get_or_insert` for bytes keys; see
/// `pith_map_get_or_insert_cstr_kind`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `key` must be a bytes handle or null.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_or_insert_bkey_kind(
    map_handle: i64,
    key: i64,
    default: i64,
    val_tag: i64,
) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { get_or_insert_bkey_inner(map_handle, key, default, Some(val_tag)) }
}

/// Remove an entry by bytes key.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_remove_bkey(map_handle: i64, key: i64) {
    let run = |impl_ref: &mut MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::Bytes, "map_remove_bkey");
        let do_remove = |map_key: &KeyRef<'_>| remove_keyed(impl_ref, map_key);
        // SAFETY: `with_bytes_key` validates `key` and scopes its borrowed slice.
        unsafe { with_bytes_key(key, do_remove) }.flatten()
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle`; release displaced value after borrow ends.
    let displaced = unsafe { with_map_mut_handle(map_handle, run) }.flatten();
    if let Some((tag, raw)) = displaced {
        // SAFETY: `raw` was owned by `map_handle` under `tag`.
        unsafe { release_element(tag, raw) };
    }
}

/// Zero-copy `map.remove(bytes.slice(buf, start, end))`: validates `buf`,
/// clamps `[start..end)` identically to `pith_bytes_slice`, and removes the
/// entry directly without allocating a `PithBytes`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `bytes_handle` must be a valid `PithBytes` handle or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_map_remove_bkey_slice(
    map_handle: i64,
    bytes_handle: i64,
    start: i64,
    end: i64,
) {
    let run = |impl_ref: &mut MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::Bytes, "map_remove_bkey");
        // SAFETY: `with_bytes_slice_range` validates `bytes_handle` and bounds-clamps `[start..end)`.
        unsafe {
            with_bytes_slice_range(bytes_handle, start, end, |slice| {
                remove_keyed(impl_ref, &KeyRef::Bytes(slice))
            })
        }
        .flatten()
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle`; release displaced value after borrow ends.
    let displaced = unsafe { with_map_mut_handle(map_handle, run) }.flatten();
    if let Some((tag, raw)) = displaced {
        // SAFETY: `raw` was owned by `map_handle` under `tag`.
        unsafe { release_element(tag, raw) };
    }
}
