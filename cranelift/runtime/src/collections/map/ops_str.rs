//! C-string-keyed map CRUD operations.

use super::ops::{
    get_keyed, get_keyed_strict, get_or_insert_keyed_handle, insert_keyed_raw,
    invalid_map_handle_exit, map_trace_enabled, null_map_key_exit, release_displaced, remove_keyed,
};
use super::{
    map_magic_ok, require_key_flavor, with_cstr_key, with_map_mut_handle, with_map_ref_handle,
    KeyRef, KeyType, MapImpl, MapVal,
};
use crate::collections::list::{element_tag_from_code, release_element, ListTypeTag};
use crate::collections::{store_with_barrier, StoreBarrier};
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

#[cold]
#[inline(never)]
unsafe fn insert_cstr_barrier_slow(
    map_handle: i64,
    key: *const i8,
    value: i64,
    barrier: StoreBarrier,
) {
    // SAFETY: No `&mut MapImpl` is live; `value` matches `barrier`'s tags.
    unsafe { barrier.run(value) };
    let displaced = {
        // SAFETY: `map_handle` remains valid across `barrier.run`.
        let impl_mut = unsafe { &mut *(map_handle as *mut MapImpl) };
        crate::perf_stats!(PERF_MAP_STRING_INSERTS += 1);
        // SAFETY: `key` is non-null and a valid C string per caller contract.
        unsafe { with_cstr_key(key, |map_key| insert_keyed_raw(impl_mut, map_key, value)) }
            .flatten()
    };
    if let Some((dtag, raw)) = displaced {
        // SAFETY: `raw` was owned by `map_handle` under `dtag`; `&mut MapImpl` borrow has ended.
        unsafe { release_displaced(dtag, raw) };
    }
}

#[inline(always)]
unsafe fn insert_cstr_kind_inner(
    map_handle: i64,
    key: *const i8,
    value: i64,
    val_tag: i64,
    takes_caller_count: bool,
) {
    if key.is_null() {
        return;
    }
    // SAFETY: Magic check validates `map_handle` once up front.
    if !unsafe { map_magic_ok(map_handle as *const ()) } {
        return;
    }
    let tag = element_tag_from_code(val_tag as i32);
    // Single-borrow fast path when the store barrier is a no-op (owned value on
    // an unshared map whose tag matches or is adopted on empty, or a primitive
    // store): keeps a single `with_cstr_key` in the hot path so LLVM inlines it.
    let fast_or_barrier = {
        // SAFETY: Magic validated above; `&mut MapImpl` ends before any barrier/release.
        let impl_mut = unsafe { &mut *(map_handle as *mut MapImpl) };
        require_key_flavor(impl_mut.key_type, KeyType::String, "map_insert");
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
            crate::perf_stats!(PERF_MAP_STRING_INSERTS += 1);
            // SAFETY: `key` is non-null and a valid C string per caller contract.
            Ok(
                unsafe { with_cstr_key(key, |map_key| insert_keyed_raw(impl_mut, map_key, value)) }
                    .flatten(),
            )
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
            unsafe { insert_cstr_barrier_slow(map_handle, key, value, barrier) };
        }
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
    // a map of ints, floats or bools holds no counts, so there is nothing to
    // take, mark shared or release around the store
    // SAFETY: `with_map_mut_handle` validates `map_handle`, and `key` is a valid C string.
    let plain = unsafe {
        with_map_mut_handle(map_handle, |impl_mut| {
            if impl_mut.key_type != KeyType::String || impl_mut.val_is_heap() {
                return false;
            }
            crate::perf_stats!(PERF_MAP_STRING_INSERTS += 1);
            with_cstr_key(key, |map_key| {
                impl_mut.insert(map_key, MapVal::Word(value));
            });
            true
        })
    };
    if plain == Some(true) {
        return;
    }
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
            |impl_mut| {
                crate::perf_stats!(PERF_MAP_STRING_INSERTS += 1);
                // SAFETY: `key` is non-null and a valid C string per caller contract.
                let displaced = with_cstr_key(key, |map_key| insert_keyed_raw(impl_mut, map_key, value))
                    .flatten();
                ((), displaced)
            },
        );
    }
}

#[cold]
#[inline(never)]
fn trace_map_get(map_key: &KeyRef<'_>, v: i64) {
    if map_trace_enabled() {
        eprintln!("map_get {} -> {:p}", map_key.display(), v as *const i8);
    }
}

#[inline(always)]
fn map_get_cstr_traced(impl_ref: &MapImpl, map_key: &KeyRef<'_>) -> i64 {
    let Some(v) = get_keyed(impl_ref, map_key) else {
        return 0;
    };
    if crate::switches::any(crate::switches::MAP_TRACE) && impl_ref.val_is_heap() {
        trace_map_get(map_key, v);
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
#[inline(always)]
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

#[inline(always)]
unsafe fn map_get_str_slice(map_handle: i64, bytes: &[u8]) -> Option<i64> {
    let run = |impl_ref: &MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::String, "map_get_opt");
        crate::perf_stats!(PERF_MAP_STRING_GETS += 1);
        get_keyed(impl_ref, &KeyRef::Str(bytes))
    };
    // SAFETY: `with_map_ref_handle` validates `map_handle` before reading from it.
    unsafe { with_map_ref_handle(map_handle, run) }.flatten()
}

#[inline(always)]
unsafe fn map_contains_str_slice(map_handle: i64, bytes: &[u8]) -> i64 {
    let run = |impl_ref: &MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::String, "map_contains_key");
        crate::perf_stats!(PERF_MAP_STRING_CONTAINS += 1);
        i64::from(impl_ref.contains_key(&KeyRef::Str(bytes)))
    };
    // SAFETY: `with_map_ref_handle` validates `map_handle` before probing it.
    unsafe { with_map_ref_handle(map_handle, run) }.unwrap_or(0)
}

/// Zero-copy `map.get(s.substring(start, end))`: validates `s[start..end]` with
/// identical clamping and UTF-8 split traps as `pith_cstring_substring`, then
/// probes `map_handle` directly on the borrowed slice without allocating.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `s` must be null or a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_cstr_substr_opt(
    map_handle: i64,
    s: *const i8,
    start: i64,
    end: i64,
) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    let found = unsafe {
        crate::strings::with_cstr_substring_bytes(s, start, end, |slice| {
            map_get_str_slice(map_handle, slice)
        })
    }
    .flatten();
    optional_from(found)
}

/// `pith_map_get_cstr_substr_opt` as a register pair; see `optional_pair`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `s` must be null or a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_cstr_substr_opt_pair(
    map_handle: i64,
    s: *const i8,
    start: i64,
    end: i64,
) -> ResultPair {
    // SAFETY: Preconditions forwarded from caller.
    let found = unsafe {
        crate::strings::with_cstr_substring_bytes(s, start, end, |slice| {
            map_get_str_slice(map_handle, slice)
        })
    }
    .flatten();
    optional_pair(found)
}

/// Zero-copy `map.contains_key(s.substring(start, end))` with identical UTF-8
/// split validation to `pith_cstring_substring`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `s` must be null or a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_map_contains_cstr_substr(
    map_handle: i64,
    s: *const i8,
    start: i64,
    end: i64,
) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        crate::strings::with_cstr_substring_bytes(s, start, end, |slice| {
            map_contains_str_slice(map_handle, slice)
        })
    }
    .unwrap_or(0)
}

/// Zero-copy `map.get(buf.string())`: borrows the `ByteBuffer` bytes directly
/// without allocating a temporary `CString`. Invalid `buf_handle` probes `""`,
/// matching `pith_byte_buffer_string`'s empty-string fallback.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `buf_handle` must be a valid `PithByteBuffer` handle or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_cstr_buf_opt(map_handle: i64, buf_handle: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    let found = unsafe {
        crate::bytes::with_byte_buffer_slice(buf_handle, |slice| {
            map_get_str_slice(map_handle, slice)
        })
        .unwrap_or_else(|| map_get_str_slice(map_handle, b""))
    };
    optional_from(found)
}

/// `pith_map_get_cstr_buf_opt` as a register pair; see `optional_pair`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `buf_handle` must be a valid `PithByteBuffer` handle or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_map_get_cstr_buf_opt_pair(
    map_handle: i64,
    buf_handle: i64,
) -> ResultPair {
    // SAFETY: Preconditions forwarded from caller.
    let found = unsafe {
        crate::bytes::with_byte_buffer_slice(buf_handle, |slice| {
            map_get_str_slice(map_handle, slice)
        })
        .unwrap_or_else(|| map_get_str_slice(map_handle, b""))
    };
    optional_pair(found)
}

/// Zero-copy `map.contains_key(buf.string())`. Invalid `buf_handle` probes
/// `""`, matching `pith_byte_buffer_string`'s empty-string fallback.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `buf_handle` must be a valid `PithByteBuffer` handle or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_map_contains_cstr_buf(map_handle: i64, buf_handle: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        crate::bytes::with_byte_buffer_slice(buf_handle, |slice| {
            map_contains_str_slice(map_handle, slice)
        })
        .unwrap_or_else(|| map_contains_str_slice(map_handle, b""))
    }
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
    // SAFETY: Magic check validates `map_handle` before inspecting/mutating it.
    if !unsafe { map_magic_ok(map_handle as *const ()) } {
        return default;
    }
    {
        // SAFETY: Magic validated above; check key flavor before borrowing `key`.
        let impl_ref = unsafe { &*(map_handle as *const MapImpl) };
        require_key_flavor(impl_ref.key_type, KeyType::String, "map_get_or_insert");
    }
    crate::perf_stats!(PERF_MAP_STRING_GETS += 1);
    let kind_tag = val_tag.map(|code| element_tag_from_code(code as i32));
    // SAFETY: `key` is non-null and a valid C string; `map_handle` validated above.
    unsafe {
        with_cstr_key(key, |map_key| {
            get_or_insert_keyed_handle(map_handle, map_key, default, kind_tag)
        })
    }
    .unwrap_or(default)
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
        unsafe { release_displaced(tag, raw) };
    }
}

#[inline(always)]
unsafe fn map_remove_str_slice_displaced(
    map_handle: i64,
    bytes: &[u8],
) -> Option<(crate::collections::list::ListTypeTag, i64)> {
    let run = |impl_ref: &mut MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::String, "map_remove");
        crate::perf_stats!(PERF_MAP_STRING_REMOVES += 1);
        remove_keyed(impl_ref, &KeyRef::Str(bytes))
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle`; caller releases displaced value after borrows end.
    unsafe { with_map_mut_handle(map_handle, run) }.flatten()
}

/// Zero-copy `map.remove(s.substring(start, end))`: validates `s[start..end]`
/// with identical clamping and UTF-8 split traps as `pith_cstring_substring`,
/// then removes the entry directly without allocating a temporary key string.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `s` must be null or a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_map_remove_cstr_substr(
    map_handle: i64,
    s: *const i8,
    start: i64,
    end: i64,
) {
    // SAFETY: Preconditions forwarded from caller; displaced value is released after `slice` borrow ends.
    let displaced = unsafe {
        crate::strings::with_cstr_substring_bytes(s, start, end, |slice| {
            map_remove_str_slice_displaced(map_handle, slice)
        })
    }
    .flatten();
    if let Some((tag, raw)) = displaced {
        // SAFETY: `raw` was owned by `map_handle` under `tag`, and all borrows of `s` have ended.
        unsafe { release_element(tag, raw) };
    }
}

/// Zero-copy `map.remove(buf.string())`. Invalid `buf_handle` removes `""`,
/// matching `pith_byte_buffer_string`'s empty-string fallback.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `buf_handle` must be a valid `PithByteBuffer` handle or garbage.
#[no_mangle]
pub unsafe extern "C" fn pith_map_remove_cstr_buf(map_handle: i64, buf_handle: i64) {
    // SAFETY: Preconditions forwarded from caller; displaced value is released after `slice` borrow ends.
    let displaced = match unsafe {
        crate::bytes::with_byte_buffer_slice(buf_handle, |slice| {
            map_remove_str_slice_displaced(map_handle, slice)
        })
    } {
        Some(d) => d,
        // SAFETY: `map_handle` is validated inside `map_remove_str_slice_displaced`.
        None => unsafe { map_remove_str_slice_displaced(map_handle, b"") },
    };
    if let Some((tag, raw)) = displaced {
        // SAFETY: `raw` was owned by `map_handle` under `tag`, and all borrows of `buf_handle` have ended.
        unsafe { release_element(tag, raw) };
    }
}
