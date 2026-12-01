//! C-string-keyed map CRUD operations.

use super::ops::{
    get_keyed, get_keyed_strict, get_or_insert_keyed, insert_keyed, invalid_map_handle_exit,
    map_trace_enabled, null_map_key_exit, prepare_kind_store_in, remove_keyed,
};
use super::{
    require_key_flavor, with_cstr_key, with_map_mut_handle, with_map_ref_handle, KeyRef, KeyType,
    MapImpl,
};
use crate::collections::list::{element_tag_from_code, release_element};
use crate::ffi_util::ResultPair;
use crate::runtime_core::{optional_from, optional_pair};

/// Insert an i64 value with a C-string key.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `key` must be a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_map_insert_cstr(map_handle: i64, key: *const i8, value: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { insert_cstr_inner(map_handle, key, value, false) };
}

/// Insert a value the caller owns under a C-string key. The map takes the
/// caller's count instead of adding one of its own, so a value built
/// straight into the store ends up with exactly one owner. A map that owns
/// no value counts has nothing to take, and the caller's count stays
/// outstanding there; see `pith_list_push_value_owned`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `key` must be a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_map_insert_cstr_owned(map_handle: i64, key: *const i8, value: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { insert_cstr_inner(map_handle, key, value, true) };
}

/// Insert a borrowed value of a named heap kind. The map learns the kind
/// here when its constructor could not supply one (see
/// `MapImpl::adopt_value_tag`), which is what lets a container stored into a
/// map be owned by it. When the map cannot own the kind, the count the
/// emitter would once have added at the call site is added here instead, so
/// the value still outlives the caller's local: a leak, never a freed value.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `key` must be a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_map_insert_cstr_kind(
    map_handle: i64,
    key: *const i8,
    value: i64,
    val_tag: i64,
) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { insert_cstr_kind_inner(map_handle, key, value, val_tag, false) };
}

/// Insert an owned value of a named heap kind: the map takes the caller's
/// count, adopting the kind first when it has none. A map that cannot own
/// the kind takes nothing and the caller's count stays outstanding.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `key` must be a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_map_insert_cstr_owned_kind(
    map_handle: i64,
    key: *const i8,
    value: i64,
    val_tag: i64,
) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { insert_cstr_kind_inner(map_handle, key, value, val_tag, true) };
}

#[inline(always)]
unsafe fn insert_cstr_kind_inner(
    map_handle: i64,
    key: *const i8,
    value: i64,
    val_tag: i64,
    takes_caller_count: bool,
) {
    let run = |impl_ref: &mut MapImpl| {
        // SAFETY: Caller passes a value matching `val_tag`.
        unsafe { prepare_kind_store_in(impl_ref, value, val_tag, !takes_caller_count) };
        if key.is_null() {
            return None;
        }
        require_key_flavor(impl_ref.key_type, KeyType::String, "map_insert");
        crate::perf_stats!(PERF_MAP_STRING_INSERTS += 1);
        let do_insert = |map_key: &KeyRef<'_>| {
            // SAFETY: Caller passes a value matching the map's value kind.
            unsafe { insert_keyed(impl_ref, map_key, value, takes_caller_count) }
        };
        // SAFETY: `key` is non-null and a valid C string per caller contract.
        unsafe { with_cstr_key(key, do_insert) }.flatten()
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle`; release displaced value after borrow ends.
    let displaced = unsafe { with_map_mut_handle(map_handle, run) }.flatten();
    if let Some((tag, raw)) = displaced {
        // SAFETY: `raw` was owned by `map_handle` under `tag`.
        unsafe { release_element(tag, raw) };
    }
}

#[inline(always)]
unsafe fn insert_cstr_inner(
    map_handle: i64,
    key: *const i8,
    value: i64,
    takes_caller_count: bool,
) {
    if key.is_null() {
        return;
    }

    let run = |impl_ref: &mut MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::String, "map_insert");
        crate::perf_stats!(PERF_MAP_STRING_INSERTS += 1);
        let do_insert = |map_key: &KeyRef<'_>| {
            // SAFETY: Caller passes a value matching the map's value kind.
            unsafe { insert_keyed(impl_ref, map_key, value, takes_caller_count) }
        };
        // SAFETY: `key` is non-null and a valid C string per caller contract.
        unsafe { with_cstr_key(key, do_insert) }.flatten()
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle`; release displaced value after borrow ends.
    let displaced = unsafe { with_map_mut_handle(map_handle, run) }.flatten();
    if let Some((tag, raw)) = displaced {
        // SAFETY: `raw` was owned by `map_handle` under `tag`.
        unsafe { release_element(tag, raw) };
    }
}

#[inline(always)]
fn map_get_cstr_traced(impl_ref: &MapImpl, map_key: &KeyRef<'_>) -> i64 {
    let Some(v) = get_keyed(impl_ref, map_key) else {
        return 0;
    };
    if impl_ref.val_is_heap() && map_trace_enabled() {
        eprintln!("map_get {} -> {:p}", map_key.display(), v as *const i8);
    }
    v
}

/// Get an i64 value by C-string key. Returns 0 if the key is not found.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `key` must be a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_cstr(map_handle: i64, key: *const i8) -> i64 {
    if key.is_null() {
        return 0;
    }

    let run = |impl_ref: &MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::String, "map_get");
        crate::perf_stats!(PERF_MAP_STRING_GETS += 1);
        // SAFETY: `key` is non-null and a valid C string per caller contract.
        unsafe { with_cstr_key(key, |map_key| map_get_cstr_traced(impl_ref, map_key)) }.unwrap_or(0)
    };
    // SAFETY: `with_map_ref_handle` validates `map_handle` before reading from it.
    unsafe { with_map_ref_handle(map_handle, run) }.unwrap_or(0)
}

/// Get an i64 value by C-string key, wrapped in an Optional tuple. Returns
/// `Some(value)` when the key is present and `None` otherwise, so callers
/// can distinguish "not present" from a legitimately-stored `0`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `key` must be a valid null-terminated C string.
unsafe fn map_get_cstr(map_handle: i64, key: *const i8) -> Option<i64> {
    if key.is_null() {
        return None;
    }
    let run = |impl_ref: &MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::String, "map_get_opt");
        crate::perf_stats!(PERF_MAP_STRING_GETS += 1);
        // SAFETY: `key` is non-null and a valid C string per caller contract.
        unsafe { with_cstr_key(key, |map_key| get_keyed(impl_ref, map_key)) }.flatten()
    };
    // SAFETY: `with_map_ref_handle` validates `map_handle` before reading from it.
    unsafe { with_map_ref_handle(map_handle, run) }.flatten()
}

#[no_mangle]
pub unsafe extern "C" fn pith_map_get_cstr_opt(map_handle: i64, key: *const i8) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    optional_from(unsafe { map_get_cstr(map_handle, key) })
}

/// `pith_map_get_cstr_opt` as a register pair; see `optional_pair`.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_cstr_opt_pair(map_handle: i64, key: *const i8) -> ResultPair {
    // SAFETY: Preconditions forwarded from caller.
    optional_pair(unsafe { map_get_cstr(map_handle, key) })
}

/// Get an i64 value by C-string key. If the key is not present, prints a
/// structured diagnostic to stderr and exits non-zero: the strict path
/// for `map[k]`, replacing the old silent-zero behavior. Callers that
/// want fallback behavior have `.get_default(k, d)` and `.get(k)`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `key` must be a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_cstr_strict(map_handle: i64, key: *const i8) -> i64 {
    if key.is_null() {
        null_map_key_exit();
    }
    let run = |impl_ref: &MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::String, "map_get_strict");
        crate::perf_stats!(PERF_MAP_STRING_GETS += 1);
        // SAFETY: `key` is non-null and a valid C string per caller contract.
        unsafe { with_cstr_key(key, |map_key| get_keyed_strict(impl_ref, map_key)) }.unwrap_or(0)
    };
    // SAFETY: `with_map_ref_handle` validates `map_handle` before reading from it.
    match unsafe { with_map_ref_handle(map_handle, run) } {
        Some(v) => v,
        None => invalid_map_handle_exit(),
    }
}

/// Check if a C-string key exists in the map. Returns 1 if present, 0 otherwise.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `key` must be a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_map_contains_cstr(map_handle: i64, key: *const i8) -> i64 {
    if key.is_null() {
        return 0;
    }

    let run = |impl_ref: &MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::String, "map_contains_key");
        crate::perf_stats!(PERF_MAP_STRING_CONTAINS += 1);
        // SAFETY: `key` is non-null and a valid C string per caller contract.
        let found = unsafe { with_cstr_key(key, |map_key| impl_ref.contains_key(map_key)) }
            .unwrap_or(false);
        i64::from(found)
    };
    // SAFETY: `with_map_ref_handle` validates `map_handle` before probing it.
    unsafe { with_map_ref_handle(map_handle, run) }.unwrap_or(0)
}

/// Get value by C-string key with a default if not found.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_default_cstr(
    map_handle: i64,
    key: *const i8,
    default: i64,
) -> i64 {
    if key.is_null() {
        return default;
    }
    let run = |impl_ref: &MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::String, "map_get_default");
        crate::perf_stats!(PERF_MAP_STRING_GETS += 1);
        // SAFETY: `key` is non-null and a valid C string per caller contract.
        unsafe { with_cstr_key(key, |map_key| get_keyed(impl_ref, map_key)) }.flatten()
    };
    // SAFETY: `with_map_ref_handle` validates `map_handle` before reading from it.
    unsafe { with_map_ref_handle(map_handle, run) }
        .flatten()
        .unwrap_or(default)
}

#[inline(always)]
unsafe fn get_or_insert_cstr_inner(
    map_handle: i64,
    key: *const i8,
    default: i64,
    val_tag: Option<i64>,
) -> i64 {
    if key.is_null() {
        return default;
    }
    let kind_tag = val_tag.map(|code| element_tag_from_code(code as i32));
    let run = |impl_ref: &mut MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::String, "map_get_or_insert");
        crate::perf_stats!(PERF_MAP_STRING_GETS += 1);
        // SAFETY: `key` is non-null and a valid C string per caller contract.
        unsafe {
            with_cstr_key(key, |map_key| {
                get_or_insert_keyed(impl_ref, map_key, default, kind_tag)
            })
        }
        .unwrap_or(default)
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle` before mutating it.
    unsafe { with_map_mut_handle(map_handle, run) }.unwrap_or(default)
}

/// Return the existing value under C-string `key`, or insert `default` and
/// return it. Both `key` and `default` are borrowed; the map retains `default`
/// on insertion when heap-valued.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `key` must be a valid null-terminated C string or null.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_or_insert_cstr(
    map_handle: i64,
    key: *const i8,
    default: i64,
) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { get_or_insert_cstr_inner(map_handle, key, default, None) }
}

/// Kind-carrying `get_or_insert` for C-string keys: adopts `val_tag` when the
/// map is empty and untagged, matching `pith_map_insert_cstr_kind`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `key` must be a valid null-terminated C string or null.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_or_insert_cstr_kind(
    map_handle: i64,
    key: *const i8,
    default: i64,
    val_tag: i64,
) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { get_or_insert_cstr_inner(map_handle, key, default, Some(val_tag)) }
}

/// Remove an entry by C-string key.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `key` must be a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_map_remove_cstr(map_handle: i64, key: *const i8) {
    if key.is_null() {
        return;
    }

    let run = |impl_ref: &mut MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::String, "map_remove");
        crate::perf_stats!(PERF_MAP_STRING_REMOVES += 1);
        let do_remove = |map_key: &KeyRef<'_>| remove_keyed(impl_ref, map_key);
        // SAFETY: `key` is non-null and a valid C string per caller contract.
        unsafe { with_cstr_key(key, do_remove) }.flatten()
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle`; release displaced value after borrow ends.
    let displaced = unsafe { with_map_mut_handle(map_handle, run) }.flatten();
    if let Some((tag, raw)) = displaced {
        // SAFETY: `raw` was owned by `map_handle` under `tag`.
        unsafe { release_element(tag, raw) };
    }
}
