//! Shared map operation helpers and ownership-transferring `take` operations.
//! Key-flavor CRUD entry points live in `ops_str.rs`, `ops_bytes.rs`, and
//! `ops_int.rs`.

use super::{
    require_key_flavor, with_bytes_key, with_cstr_key, with_map_mut_handle, KeyRef, KeyType,
    MapImpl, MapVal,
};
#[cfg(test)]
use super::{with_map_mut, PithMap};
use crate::collections::list::{element_tag_from_code, release_element, retain_element, ListTypeTag};
use crate::runtime_core::optional_from;
use hashbrown::hash_map::EntryRef;

/// Store `value` under a key given as bytes, with `pith_map_insert_cstr`'s
/// contract when `takes_caller_count` is false and `pith_map_insert_cstr_owned`'s
/// when it is true: a heap value is retained or its caller's count taken,
/// and whatever the key displaced is released. For a caller holding key
/// bytes that are not a C string, such as the json filler, which reads a
/// key straight out of the document.
///
/// # Safety
/// `map_handle` must be a live string-keyed map; `value` must be of the
/// map's value kind.
pub(crate) unsafe fn insert_bytes_key(
    map_handle: i64,
    key: &[u8],
    value: i64,
    takes_caller_count: bool,
) {
    let run = |impl_ref: &mut MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::String, "map_insert");
        // SAFETY: Caller guarantees `value` matches the map's value kind.
        unsafe { insert_keyed(impl_ref, &KeyRef::Str(key), value, takes_caller_count) }
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle`; release displaced value after borrow ends.
    let displaced = unsafe { with_map_mut_handle(map_handle, run) }.flatten();
    if let Some((tag, raw)) = displaced {
        // SAFETY: `raw` was owned by `map_handle` under `tag`.
        unsafe { release_element(tag, raw) };
    }
}

#[must_use]
#[cfg(test)]
#[inline(always)]
unsafe fn map_insert_int_impl(
    impl_ref: &mut MapImpl,
    key: i64,
    value: *const u8,
    val_size: i64,
) -> Option<(ListTypeTag, i64)> {
    crate::perf_stats!(PERF_MAP_INT_INSERTS += 1);

    // Verify value size matches
    if impl_ref.val_size != val_size as usize {
        eprintln!("pith: map value size mismatch");
        return None;
    }

    // Verify key type
    if !matches!(impl_ref.key_type, KeyType::Int) {
        eprintln!("pith: map key type mismatch (expected int)");
        return None;
    }

    // Copy value data
    // SAFETY: Caller guarantees `value` points to `val_size` readable bytes.
    let val_slice = unsafe { std::slice::from_raw_parts(value, val_size as usize) };
    if impl_ref.uses_int_values8() {
        crate::perf_count(&crate::PERF_MAP_INT_FAST_INSERTS, 1);
        let int_value = i64::from_le_bytes(val_slice[..8].try_into().unwrap_or([0u8; 8]));
        // SAFETY: Caller passes a handle matching `impl_ref.val_tag` when heap-valued.
        unsafe { impl_ref.retain_value(int_value) };
        return impl_ref
            .insert_int_value(key, int_value)
            .and_then(|old| impl_ref.displaced_word_handle(old));
    }
    crate::perf_count(&crate::PERF_MAP_INT_FALLBACK_INSERTS, 1);
    // the only caller that can supply a value that is not one word, so the
    // only place a boxed value is built. A value size of 8 stores inline
    // like every other entry point.
    let stored = MapVal::from_bytes(val_slice);

    // The map owns one count per stored heap value, read out of the same
    // word release_value drops it from.
    // (the retain must stay gated on the value tag: magic-checking an
    // arbitrary integer dereferences value-16, which faults on values
    // that resemble unmapped addresses.)
    if let Some(raw) = stored.word() {
        // SAFETY: Caller passes a handle matching `impl_ref.val_tag` when heap-valued.
        unsafe { impl_ref.retain_value(raw) };
    }

    // Retain before insert, release the displaced value after `&mut MapImpl`
    // ends: `m[k] = m[k]` must not drop the last count before the new one is taken.
    impl_ref
        .insert(&KeyRef::Int(key), stored)
        .and_then(|old| impl_ref.displaced_value_handle(old))
}

/// Insert key-value pair with integer key (test-only wide-value helper).
#[cfg(test)]
pub(super) unsafe fn pith_map_insert_int(
    map: *mut PithMap,
    key: i64,
    value: *const u8,
    val_size: i64,
) {
    if map.is_null() || value.is_null() {
        return;
    }

    // SAFETY: `map` is non-null per caller contract.
    let map_val = unsafe { *map };
    // SAFETY: `with_map_mut` validates `map_val`; `value` is readable for `val_size` bytes.
    let displaced = unsafe {
        with_map_mut(map_val, |impl_ref| {
            map_insert_int_impl(impl_ref, key, value, val_size)
        })
    }
    .flatten();
    if let Some((tag, raw)) = displaced {
        // SAFETY: `raw` was owned by `map_val` under `tag`; `&mut MapImpl` borrow has ended.
        unsafe { release_element(tag, raw) };
    }
}

#[inline(always)]
fn map_take_ikey_impl(impl_ref: &mut MapImpl, key: i64) -> i64 {
    if impl_ref.uses_int_values8() {
        return impl_ref.remove_int_value(key).unwrap_or(0);
    }
    take_keyed(impl_ref, &KeyRef::Int(key))
}

/// Remove an int-keyed entry and hand its value, count included, to the
/// caller. The map neither retains nor releases: ownership transfers, so
/// this is the reclaim-safe way to drop registry entries under the
/// free-only-cascade rule.
///
/// # Safety
/// map_handle must be a valid map handle or garbage (the magic check
/// rejects garbage).
#[no_mangle]
pub unsafe extern "C" fn pith_map_take_ikey(map_handle: i64, key: i64) -> i64 {
    // SAFETY: `with_map_mut_handle` validates `map_handle` before mutating it.
    unsafe { with_map_mut_handle(map_handle, |impl_ref| map_take_ikey_impl(impl_ref, key)) }
        .unwrap_or(0)
}

/// String-keyed take: remove and transfer the value's count to the caller.
///
/// # Safety
/// map_handle must be a valid map handle; key a valid cstring.
#[no_mangle]
pub unsafe extern "C" fn pith_map_take(map_handle: i64, key: *const i8) -> i64 {
    let run = |impl_ref: &mut MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::String, "map_take");
        // SAFETY: `with_cstr_key` rejects null and scopes the borrowed key bytes.
        unsafe { with_cstr_key(key, |map_key| take_keyed(impl_ref, map_key)) }.unwrap_or(0)
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle` before mutating it.
    unsafe { with_map_mut_handle(map_handle, run) }.unwrap_or(0)
}

/// Bytes-keyed take: remove and transfer the value's count to the caller.
///
/// # Safety
/// map_handle must be a valid map handle; key a bytes handle or null.
#[no_mangle]
pub unsafe extern "C" fn pith_map_take_bkey(map_handle: i64, key: i64) -> i64 {
    let run = |impl_ref: &mut MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::Bytes, "map_take_bkey");
        // SAFETY: `with_bytes_key` validates `key` and scopes its borrowed slice.
        unsafe { with_bytes_key(key, |map_key| take_keyed(impl_ref, map_key)) }.unwrap_or(0)
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle` before mutating it.
    unsafe { with_map_mut_handle(map_handle, run) }.unwrap_or(0)
}

/// Remove an entry and hand its value's count to the caller: the map's
/// count leaves with the value instead of being released here.
#[inline(always)]
fn take_keyed_opt(impl_ref: &mut MapImpl, map_key: &KeyRef<'_>) -> Option<i64> {
    impl_ref.remove(map_key).and_then(|val| val.word())
}

#[inline(always)]
fn take_keyed(impl_ref: &mut MapImpl, map_key: &KeyRef<'_>) -> i64 {
    take_keyed_opt(impl_ref, map_key).unwrap_or(0)
}

/// Remove a C-string-keyed entry and return `Some(value)` (transferring the
/// map's ownership count into the optional shell), or `none` (0) when absent.
///
/// # Safety
/// `map_handle` must be a valid map handle; `key` a valid C string or null.
#[no_mangle]
pub unsafe extern "C" fn pith_map_pop_cstr_opt(map_handle: i64, key: *const i8) -> i64 {
    if key.is_null() {
        return 0;
    }
    let run = |impl_ref: &mut MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::String, "map_pop");
        // SAFETY: `with_cstr_key` rejects null and scopes the borrowed key bytes.
        unsafe { with_cstr_key(key, |map_key| take_keyed_opt(impl_ref, map_key)) }.flatten()
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle` before mutating it.
    let found = unsafe { with_map_mut_handle(map_handle, run) }.flatten();
    optional_from(found)
}

/// Remove an integer-keyed entry and return `Some(value)` (transferring the
/// map's ownership count into the optional shell), or `none` (0) when absent.
///
/// # Safety
/// `map_handle` must be a valid map handle or garbage (rejected by magic check).
#[no_mangle]
pub unsafe extern "C" fn pith_map_pop_ikey_opt(map_handle: i64, key: i64) -> i64 {
    let run = |impl_ref: &mut MapImpl| {
        if impl_ref.uses_int_values8() {
            impl_ref.remove_int_value(key)
        } else {
            take_keyed_opt(impl_ref, &KeyRef::Int(key))
        }
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle` before mutating it.
    let found = unsafe { with_map_mut_handle(map_handle, run) }.flatten();
    optional_from(found)
}

/// Remove a bytes-keyed entry and return `Some(value)` (transferring the
/// map's ownership count into the optional shell), or `none` (0) when absent.
///
/// # Safety
/// `map_handle` must be a valid map handle; `key` a bytes handle or null.
#[no_mangle]
pub unsafe extern "C" fn pith_map_pop_bkey_opt(map_handle: i64, key: i64) -> i64 {
    let run = |impl_ref: &mut MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::Bytes, "map_pop_bkey");
        // SAFETY: `with_bytes_key` validates `key` and scopes its borrowed slice.
        unsafe { with_bytes_key(key, |map_key| take_keyed_opt(impl_ref, map_key)) }.flatten()
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle` before mutating it.
    let found = unsafe { with_map_mut_handle(map_handle, run) }.flatten();
    optional_from(found)
}

/// Single-probe lookup-or-insert for `m.get_or_insert(k, default)`.
///
/// On a hit, returns the existing value word without touching `default`. On a
/// miss, adopts `kind_tag` (when supplied), retains `default` for the map's
/// own ownership count, inserts `default`, and returns `default`. The caller
/// retains the returned value (`ir_method_result_retains_over_args`) and drops
/// any temporary count on `default`.
#[inline(always)]
pub(super) unsafe fn get_or_insert_keyed(
    impl_ref: &mut MapImpl,
    map_key: &KeyRef<'_>,
    default: i64,
    kind_tag: Option<ListTypeTag>,
) -> i64 {
    let owns = match kind_tag {
        Some(tag) => impl_ref.adopt_value_tag(tag),
        None => true,
    };
    let val_tag = impl_ref.val_tag;
    let is_shared = impl_ref
        .cycle_flags
        .load(std::sync::atomic::Ordering::Relaxed)
        & crate::share::CONTAINER_SHARED_FLAG
        != 0;
    match impl_ref.data.entry_ref(map_key) {
        EntryRef::Occupied(entry) => entry.get().word().unwrap_or(0),
        EntryRef::Vacant(entry) => {
            if val_tag != ListTypeTag::Primitive {
                // SAFETY: Caller passes a handle matching `val_tag`.
                unsafe { retain_element(val_tag, default) };
                if is_shared {
                    // SAFETY: Non-primitive map values match `val_tag`.
                    unsafe { crate::share::share_value(default, val_tag) };
                }
            }
            if let Some(tag) = kind_tag {
                if !owns && tag != ListTypeTag::Primitive {
                    // Fallback when a non-empty untagged map cannot adopt: retain and
                    // share under `tag` so the stored value never dangles or races
                    // (leak rather than UAF).
                    // SAFETY: Caller passes a handle matching `tag`.
                    unsafe { retain_element(tag, default) };
                    if is_shared {
                        // SAFETY: Caller passes a handle matching `tag`.
                        unsafe { crate::share::share_value(default, tag) };
                    }
                }
            }
            entry.insert(MapVal::Word(default));
            default
        }
    }
}

/// Whether `PITH_MAP_TRACE` is set, read once.
pub(super) fn map_trace_enabled() -> bool {
    static FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FLAG.get_or_init(|| std::env::var("PITH_MAP_TRACE").is_ok())
}

/// In-place kind-tag adoption for an already-validated `&mut MapImpl`.
/// Avoids validating `map_handle` twice on `*_kind` inserts.
#[inline(always)]
pub(super) unsafe fn prepare_kind_store_in(
    impl_ref: &mut MapImpl,
    value: i64,
    val_tag: i64,
    retain_if_unadopted: bool,
) {
    let tag = element_tag_from_code(val_tag as i32);
    if impl_ref.val_tag == tag || tag == ListTypeTag::Primitive {
        return;
    }
    let owns = impl_ref.adopt_value_tag(tag);
    if !owns {
        if retain_if_unadopted {
            // SAFETY: Caller passes a value matching `tag`.
            unsafe { retain_element(tag, value) };
        }
        if impl_ref
            .cycle_flags
            .load(std::sync::atomic::Ordering::Relaxed)
            & crate::share::CONTAINER_SHARED_FLAG
            != 0
        {
            // SAFETY: Caller passes a value matching `tag`.
            unsafe { crate::share::share_value(value, tag) };
        }
    }
}

/// Let a map learn the heap kind of the value being stored into it. When the
/// map cannot adopt the kind (e.g. a non-empty untagged map), retains `value`
/// under `val_tag` (when `retain_if_unadopted`) and runs the shared write
/// barrier if the map is already shared, so the stored value never dangles or
/// races. Returns `None` when `map_handle` is invalid.
pub(super) unsafe fn map_prepare_kind_store(
    map_handle: i64,
    value: i64,
    val_tag: i64,
    retain_if_unadopted: bool,
) -> Option<bool> {
    let tag = element_tag_from_code(val_tag as i32);
    // SAFETY: `with_map_mut_handle` validates `map_handle` before updating its tag.
    unsafe {
        with_map_mut_handle(map_handle, |impl_ref| {
            let owns = impl_ref.adopt_value_tag(tag);
            if !owns && tag != ListTypeTag::Primitive {
                if retain_if_unadopted {
                    // SAFETY: Caller passes a value matching `tag`.
                    retain_element(tag, value);
                }
                if impl_ref
                    .cycle_flags
                    .load(std::sync::atomic::Ordering::Relaxed)
                    & crate::share::CONTAINER_SHARED_FLAG
                    != 0
                {
                    // SAFETY: Caller passes a value matching `tag`.
                    crate::share::share_value(value, tag);
                }
            }
            owns
        })
    }
}

/// Store `value` under `map_key`. The map retains the incoming value when it
/// owns heap values, and returns whatever that displaces for release after the
/// `&mut MapImpl` borrow ends. An owned value arrives with the caller's count,
/// which the map keeps as its own.
#[must_use]
#[inline(always)]
pub(super) unsafe fn insert_keyed(
    impl_ref: &mut MapImpl,
    map_key: &KeyRef<'_>,
    value: i64,
    takes_caller_count: bool,
) -> Option<(ListTypeTag, i64)> {
    if impl_ref.val_is_heap() {
        if !takes_caller_count {
            // SAFETY: Caller passes a handle matching `impl_ref.val_tag`.
            unsafe { impl_ref.retain_value(value) };
        }
        if map_trace_enabled() {
            eprintln!("map_ins {} -> {:p}", map_key.display(), value as *const i8);
        }
    }
    impl_ref
        .insert(map_key, MapVal::Word(value))
        .and_then(|old| impl_ref.displaced_value_handle(old))
}

/// The stored word under `map_key`, or `None` on a miss.
#[inline(always)]
pub(super) fn get_keyed(impl_ref: &MapImpl, map_key: &KeyRef<'_>) -> Option<i64> {
    impl_ref.get(map_key).and_then(|val| val.word())
}

#[inline(always)]
pub(super) fn get_keyed_strict(impl_ref: &MapImpl, map_key: &KeyRef<'_>) -> i64 {
    match get_keyed(impl_ref, map_key) {
        Some(v) => v,
        None => strict_miss(map_key.display()),
    }
}

/// Drop the entry under `map_key`, returning any displaced heap value handle
/// for release after the `&mut MapImpl` borrow ends.
#[must_use]
#[inline(always)]
pub(super) fn remove_keyed(
    impl_ref: &mut MapImpl,
    map_key: &KeyRef<'_>,
) -> Option<(ListTypeTag, i64)> {
    impl_ref
        .remove(map_key)
        .and_then(|old| impl_ref.displaced_value_handle(old))
}

/// Exit with the structured diagnostic for a strict miss: `m[k]` on a key
/// the map does not hold.
///
/// The caller passes the key's text by value: `fail` skips the caller's frame,
/// so a string the caller still owned would never be freed.
pub(super) fn strict_miss(key_display: String) -> ! {
    let message = format!(
        "map key not found: {} (use .contains_key first, .get(k) for Optional, or .get_default(k, d) for a fallback)",
        key_display
    );
    drop(key_display);
    crate::failure::fail(message)
}

#[cold]
#[inline(never)]
pub(super) fn null_map_key_exit() -> ! {
    runtime_fatal!("map key not found: <null>")
}

#[cold]
#[inline(never)]
pub(super) fn invalid_map_handle_exit() -> ! {
    runtime_fatal!("map indexing on invalid map handle")
}
