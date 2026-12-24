//! Shared map operation helpers and ownership-transferring `take` operations.
//! Key-flavor CRUD entry points live in `ops_str.rs`, `ops_bytes.rs`, and
//! `ops_int.rs`.

#[cfg(test)]
use super::map_magic_ok;
use super::{
    require_key_flavor, with_bytes_key, with_cstr_key, with_map_mut_handle, KeyRef, KeyType,
    MapImpl, MapVal,
};
#[cfg(test)]
use super::PithMap;
use crate::collections::list::{
    element_tag_from_code, release_element, run_store_barrier, ListTypeTag,
};
use crate::collections::{store_with_barrier, StoreBarrier};
use crate::runtime_core::optional_from;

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
    // SAFETY: `store_with_barrier` validates magic, runs the barrier outside `&mut`, and releases displaced.
    unsafe {
        store_with_barrier::<MapImpl, ()>(
            map_handle as *const (),
            value,
            |impl_mut| {
                require_key_flavor(impl_mut.key_type, KeyType::String, "map_insert");
                Some(StoreBarrier::new(
                    impl_mut.val_tag,
                    ListTypeTag::Primitive,
                    impl_mut.is_shared(),
                    takes_caller_count,
                ))
            },
            |impl_mut| ((), insert_keyed_raw(impl_mut, &KeyRef::Str(key), value)),
        );
    }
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
    // SAFETY: Magic check validates `map_val.ptr` before inspecting/mutating it.
    if !unsafe { map_magic_ok(map_val.ptr as *const ()) } {
        return;
    }
    let (val_tag, is_shared, uses_int_values8) = {
        // SAFETY: Magic validated above; short shared borrow ends before retain/share.
        let impl_ref = unsafe { &*(map_val.ptr as *const MapImpl) };
        crate::perf_stats!(PERF_MAP_INT_INSERTS += 1);
        if impl_ref.val_size != val_size as usize {
            eprintln!("pith: map value size mismatch");
            return;
        }
        if !matches!(impl_ref.key_type, KeyType::Int) {
            eprintln!("pith: map key type mismatch (expected int)");
            return;
        }
        (impl_ref.val_tag, impl_ref.is_shared(), impl_ref.uses_int_values8())
    };
    // SAFETY: Caller guarantees `value` points to `val_size` readable bytes.
    let val_slice = unsafe { std::slice::from_raw_parts(value, val_size as usize) };
    let displaced = if uses_int_values8 {
        crate::perf_count(&crate::PERF_MAP_INT_FAST_INSERTS, 1);
        let int_value = i64::from_le_bytes(val_slice[..8].try_into().unwrap_or([0u8; 8]));
        // SAFETY: No `&mut MapImpl` is live; `int_value` matches `val_tag`.
        unsafe { run_store_barrier(val_tag, ListTypeTag::Primitive, is_shared, false, int_value) };
        // SAFETY: `map_val.ptr` remains valid across `run_store_barrier`.
        let impl_mut = unsafe { &mut *(map_val.ptr as *mut MapImpl) };
        impl_mut
            .insert_int_value(key, int_value)
            .and_then(|old| impl_mut.displaced_word_handle(old))
    } else {
        crate::perf_count(&crate::PERF_MAP_INT_FALLBACK_INSERTS, 1);
        let stored = MapVal::from_bytes(val_slice);
        if let Some(raw) = stored.word() {
            // SAFETY: No `&mut MapImpl` is live; `raw` matches `val_tag`.
            unsafe { run_store_barrier(val_tag, ListTypeTag::Primitive, is_shared, false, raw) };
        }
        // SAFETY: `map_val.ptr` remains valid across `run_store_barrier`.
        let impl_mut = unsafe { &mut *(map_val.ptr as *mut MapImpl) };
        impl_mut
            .insert(&KeyRef::Int(key), stored)
            .and_then(|old| impl_mut.displaced_value_handle(old))
    };
    if let Some((tag, raw)) = displaced {
        // SAFETY: `raw` was owned by `map_val` under `tag`; `&mut MapImpl` borrow has ended.
        unsafe { release_element(tag, raw) };
    }
}

#[inline(always)]
fn map_take_ikey_impl(impl_ref: &mut MapImpl, key: i64) -> i64 {
    impl_ref.require_key_flavor_read(KeyType::Int, "map_take_ikey");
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
        impl_ref.require_key_flavor_read(KeyType::Int, "map_pop_ikey");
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

/// Lookup-or-insert on an already-validated map handle for `m.get_or_insert(k, default)`.
///
/// On a hit, returns the existing value word without touching `default`. On a
/// miss, adopts `kind_tag` (when supplied), retains and shares `default`
/// strictly outside any `&mut MapImpl` borrow so cyclic values never alias,
/// inserts `default`, and returns `default`.
///
/// # Safety
/// `map_handle` must have already passed `map_magic_ok` and key-flavor checks;
/// `default` must match `kind_tag` / the map's value kind.
#[inline(always)]
pub(super) unsafe fn get_or_insert_keyed_handle(
    map_handle: i64,
    map_key: &KeyRef<'_>,
    default: i64,
    kind_tag: Option<ListTypeTag>,
) -> i64 {
    let barrier = {
        // SAFETY: Caller validated `map_handle`; borrow ends before any retain/share.
        let impl_mut = unsafe { &mut *(map_handle as *mut MapImpl) };
        let owns = match kind_tag {
            Some(tag) => impl_mut.adopt_value_tag(tag),
            None => true,
        };
        let val_tag = impl_mut.val_tag;
        let extra = match kind_tag {
            Some(tag) if !owns && tag != ListTypeTag::Primitive => tag,
            _ => ListTypeTag::Primitive,
        };
        if val_tag == ListTypeTag::Primitive && extra == ListTypeTag::Primitive {
            return impl_mut.data.get_or_insert(map_key, MapVal::Word(default)).0.word().unwrap_or(0);
        }
        if let Some(existing) = get_keyed(impl_mut, map_key) {
            return existing;
        }
        (val_tag, extra, impl_mut.is_shared())
    };
    // SAFETY: No `&mut MapImpl` is live; `default` matches `barrier.0`/`barrier.1`.
    unsafe { run_store_barrier(barrier.0, barrier.1, barrier.2, false, default) };
    let displaced = {
        // SAFETY: `map_handle` remains valid across `run_store_barrier`.
        let impl_mut = unsafe { &mut *(map_handle as *mut MapImpl) };
        impl_mut
            .insert(map_key, MapVal::Word(default))
            .and_then(|old| impl_mut.displaced_value_handle(old))
    };
    if let Some((tag, raw)) = displaced {
        // SAFETY: `raw` was owned by `map_handle` under `tag`.
        unsafe { release_element(tag, raw) };
    }
    default
}

#[cold]
#[inline(never)]
fn map_trace_env_enabled() -> bool {
    static FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FLAG.get_or_init(|| std::env::var("PITH_MAP_TRACE").is_ok())
}

/// Whether `PITH_MAP_TRACE` is set, gated on the pre-main switch byte so
/// normal runs pay one relaxed byte load and never touch the `OnceLock`.
#[inline(always)]
pub(super) fn map_trace_enabled() -> bool {
    crate::switches::any(crate::switches::MAP_TRACE) && map_trace_env_enabled()
}

#[cold]
#[inline(never)]
fn trace_map_insert(map_key: &KeyRef<'_>, value: i64) {
    if map_trace_env_enabled() {
        eprintln!("map_ins {} -> {:p}", map_key.display(), value as *const i8);
    }
}

/// Release a single displaced map value outside `&mut MapImpl`, fast-pathing
/// the common `Struct` and `String` value kinds without an extra 10-way call.
#[inline(always)]
pub(super) unsafe fn release_displaced(tag: ListTypeTag, raw: i64) {
    match tag {
        ListTypeTag::Struct => {
            // SAFETY: Displaced handle was owned by the map as a struct.
            unsafe { crate::runtime_core::release_struct(raw) };
        }
        ListTypeTag::String => {
            // SAFETY: Displaced handle was owned by the map as a cstring.
            unsafe { crate::pith_cstring_release(raw as *const i8) };
        }
        _ => {
            // SAFETY: Displaced handle was owned by the map under `tag`.
            unsafe { release_element(tag, raw) };
        }
    }
}

/// Adopt `val_tag` when the map is empty and untagged, returning a
/// [`StoreBarrier`] so the caller can drop `&mut MapImpl` before running it.
#[inline(always)]
pub(super) fn prepare_kind_barrier_in(
    impl_ref: &mut MapImpl,
    val_tag: i64,
    takes_caller_count: bool,
) -> StoreBarrier {
    let tag = element_tag_from_code(val_tag as i32);
    let extra = if impl_ref.val_tag == tag || tag == ListTypeTag::Primitive {
        ListTypeTag::Primitive
    } else if impl_ref.adopt_value_tag(tag) {
        ListTypeTag::Primitive
    } else {
        tag
    };
    StoreBarrier::new(impl_ref.val_tag, extra, impl_ref.is_shared(), takes_caller_count)
}

/// Store `value` under `map_key` after `run_store_barrier` has already run
/// outside `&mut MapImpl`, returning any displaced heap handle for release
/// after the borrow ends.
#[must_use]
#[inline(always)]
pub(super) fn insert_keyed_raw(
    impl_ref: &mut MapImpl,
    map_key: &KeyRef<'_>,
    value: i64,
) -> Option<(ListTypeTag, i64)> {
    if crate::switches::any(crate::switches::MAP_TRACE) && impl_ref.val_is_heap() {
        trace_map_insert(map_key, value);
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
