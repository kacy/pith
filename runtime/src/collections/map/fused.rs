//! Fused integer arithmetic map updates (`upsert_add`, `try_upsert_add`, `add_or_insert`).
//!
//! An update that finds a short key in a map of plain words is done by
//! `add_to_held`, which is inlined into each entry point, or into its `_short` twin for
//! a C string, and contains no call. Everything else ends in a call of the `_slow` twin,
//! which makes all the checks and reports what is wrong.

use super::ops::{invalid_map_handle_exit, null_map_key_exit, strict_miss};
use super::{
    require_key_flavor, with_bytes_key, with_map_mut_handle, KeyRef, KeyType, MapImpl, MapVal,
};
use crate::collections::key::INLINE_KEY_MAX;
use crate::handle_registry::magic_ok_mode;
use crate::quarantine::Op;
use std::hint::cold_path;

#[cold]
#[inline(never)]
fn int_overflow_error() -> i64 {
    // SAFETY: `pith_runtime_error` with `ERR_INT_OVERFLOW` fails the call/process with no pointer args.
    unsafe {
        crate::runtime_core::pith_runtime_error(crate::runtime_core::ERR_INT_OVERFLOW);
    }
    0
}

#[cold]
#[inline(never)]
fn fused_heap_value_exit() -> ! {
    runtime_fatal!("map update on a map whose values are reference-counted");
}

impl MapImpl {
    /// `word + delta`, or the integer-overflow runtime error when the sum does
    /// not fit. The fused update stands in for `m[k] + d` on an Int value,
    /// which traps on overflow like any other Int `+`.
    #[inline(always)]
    fn checked_word_add(word: i64, delta: i64) -> i64 {
        match word.checked_add(delta) {
            Some(sum) => sum,
            None => int_overflow_error(),
        }
    }

    /// Add `delta` to the word stored under `key` and return the new word, or
    /// `None` when the map does not hold the key.
    ///
    /// One probe does the read and the write. The shape the emitter fuses into
    /// this, `m.insert(k, m[k] + d)`, hashed the key three times and probed
    /// three times for the one slot; the fused form hashes and probes once.
    /// Ownership does not enter into it: the fused path is only taken for a
    /// map of integer values, on which the map holds no counts.
    #[inline(always)]
    fn upsert_add(&mut self, key: &KeyRef<'_>, delta: i64) -> Option<i64> {
        let word = match (key, &mut self.int_values8) {
            (KeyRef::Int(n), Some(data)) => data.get_mut(*n)?,
            _ => self.data.get_mut(key)?.word_mut(),
        };
        *word = Self::checked_word_add(*word, delta);
        Some(*word)
    }

    /// Add `delta` to the word under `key` when the map holds it, or store
    /// `init` there when it does not, and return the word now stored. This is
    /// the counting shape `if m.contains_key(k): m[k] += d else: m[k] = e` in
    /// one hash and one probe, where the unfused form paid two calls and two
    /// probes. Like `upsert_add`, it is only reached for integer values.
    #[inline(always)]
    fn add_or_insert(&mut self, key: &KeyRef<'_>, delta: i64, init: i64) -> i64 {
        // `add_to_held` has not looked for a long key yet. `get_or_insert` would find it
        // too, but it makes a full table grow even for a key that is there
        if key.is_long() {
            if let Some(sum) = self.upsert_add(key, delta) {
                return sum;
            }
        }
        let (word, held) = match (key, &mut self.int_values8) {
            (KeyRef::Int(n), Some(data)) => data.get_or_insert(*n, init),
            _ => {
                let (value, held) = self.data.get_or_insert(key, MapVal::Word(init));
                (value.word_mut(), held)
            }
        };
        if held {
            *word = Self::checked_word_add(*word, delta);
        }
        *word
    }
}

/// Add `delta` to the word that a map of plain words holds under `key`, and
/// return the sum.
///
/// The answer is `None`, before anything has changed, when the key is missing, long
/// or the first one that is hashed, the sum does not fit, the handle or the map is
/// of another kind, or statistics are on. The entry point then ends in a call of its
/// `_slow` twin, so it keeps nothing across a call and needs no stack frame. Without
/// the `cold_path` hints the compiler takes the search, which follows all of the
/// checks, for code that rarely runs and does not inline it.
///
/// # Safety
/// `map_handle` must be a live map or fail the magic check.
#[inline(always)]
unsafe fn add_to_held(map_handle: i64, key: KeyRef<'_>, delta: i64) -> Option<i64> {
    let map = map_handle as *mut MapImpl;
    // SAFETY: Preconditions forwarded from caller.
    let live = || unsafe { magic_ok_mode::<MapImpl, false>(map as *const (), Op::Use) };
    // `held` rejects a long key too, but only after the other checks
    if key.is_long() || crate::perf_stats_enabled() || !live() {
        cold_path();
        return None;
    }
    // SAFETY: Magic validated above; nothing else borrows the map during the update.
    let map = unsafe { &mut *map };
    if map.key_type != key.flavor() || map.val_is_heap() {
        cold_path();
        return None;
    }
    let word = match (key, &mut map.int_values8) {
        (KeyRef::Int(n), Some(data)) => data.held(n),
        _ => map.data.held(&key).map(MapVal::word_mut),
    };
    let Some(word) = word else {
        cold_path();
        return None;
    };
    let Some(sum) = word.checked_add(delta) else {
        cold_path();
        return None;
    };
    *word = sum;
    Some(sum)
}

/// What `cstr_key_len` says of a key without a header.
const NO_HEADER: i64 = -1;

/// The length that the header of a C-string key gives, or `NO_HEADER`.
///
/// An entry point for C strings reads this and jumps to its `_short` twin, which ends in
/// a jump to the `_slow` one, or straight to that. If it had the search in it, it would
/// save registers for a long key too, and the `_slow` twin would save them again. The
/// twins are `extern "C"` because a call of a function that can unwind is no jump.
///
/// # Safety
/// `key` must be null or a valid null-terminated C string.
#[inline(always)]
unsafe fn cstr_key_len(key: *const i8) -> i64 {
    // SAFETY: The header lookup rejects null.
    unsafe { crate::cstring_header_len(key) }.unwrap_or(NO_HEADER)
}

/// Whether a key of `len` bytes, or `NO_HEADER`, is one that `add_to_held` can take.
#[inline(always)]
fn is_short(len: i64) -> bool {
    len as u64 <= INLINE_KEY_MAX as u64
}

/// `add_to_held` for a C-string key of `len` bytes.
///
/// # Safety
/// `key` must point to `len` bytes that stay as they are for the length of the call;
/// see `add_to_held`.
#[inline(always)]
unsafe fn add_to_held_cstr(map_handle: i64, key: *const i8, len: i64, delta: i64) -> Option<i64> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        let bytes = std::slice::from_raw_parts(key as *const u8, len as usize);
        add_to_held(map_handle, KeyRef::Str(bytes), delta)
    }
}

/// A non-null C-string key, for a `_slow` twin. `len` spares it a second look at the
/// header of a long key.
///
/// # Safety
/// `len` must be what `cstr_key_len` returned for `key`, and `key` a valid
/// null-terminated C string that stays as it is while the slice is in use.
#[inline(always)]
unsafe fn cstr_key<'a>(key: *const i8, len: i64) -> KeyRef<'a> {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        let len = if len == NO_HEADER { crate::strings::cstr_len_fast(key) } else { len as usize };
        KeyRef::Str(std::slice::from_raw_parts(key as *const u8, len))
    }
}

/// `add_to_held` for a bytes key. The empty value of a null handle, and a handle
/// of another kind, are left to the `_slow` twin.
///
/// # Safety
/// See `add_to_held`; `key` must be a live bytes handle or fail the magic check.
#[inline(always)]
unsafe fn add_to_held_bkey(map_handle: i64, key: i64, delta: i64) -> Option<i64> {
    // SAFETY: Preconditions forwarded from caller; the key stays as it is for the length
    // of the call.
    unsafe {
        let Some(bytes) = crate::bytes::bytes_if_live(key) else {
            cold_path();
            return None;
        };
        add_to_held(map_handle, KeyRef::Bytes(bytes), delta)
    }
}

/// Body of the fused update: add `delta` to the value under a borrowed key and
/// hand back the new value. A key the map does not hold takes the same exit
/// `m[k]` takes, because the strict get this replaces is what would have run.
#[inline(always)]
fn upsert_add_keyed(impl_ref: &mut MapImpl, map_key: &KeyRef<'_>, delta: i64) -> i64 {
    if impl_ref.val_is_heap() {
        fused_heap_value_exit();
    }
    match impl_ref.upsert_add(map_key, delta) {
        Some(v) => v,
        None => strict_miss(map_key.display()),
    }
}

/// Add `delta` to the value under a C-string key, returning the new value.
///
/// The emitter calls this for `m.insert(k, m[k] + d)` and `m[k] = m[k] + d`
/// when both key expressions are the same side-effect-free expression and the
/// map's values are integers. The unfused shape hashes the key twice here,
/// once for the strict get and once for the store; this hashes it once. The
/// store counter is the one that moves, because one call is one store.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `key` must be a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_map_upsert_add_cstr(
    map_handle: i64,
    key: *const i8,
    delta: i64,
) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        let len = cstr_key_len(key);
        if is_short(len) {
            return upsert_add_cstr_short(map_handle, key, len, delta);
        }
        upsert_add_cstr_slow(map_handle, key, len, delta)
    }
}

#[inline(never)]
unsafe extern "C" fn upsert_add_cstr_short(
    map_handle: i64,
    key: *const i8,
    len: i64,
    delta: i64,
) -> i64 {
    // SAFETY: Preconditions forwarded from caller, which has read `len` from the header.
    unsafe {
        if let Some(sum) = add_to_held_cstr(map_handle, key, len, delta) {
            return sum;
        }
        upsert_add_cstr_slow(map_handle, key, len, delta)
    }
}

#[cold]
#[inline(never)]
unsafe extern "C" fn upsert_add_cstr_slow(
    map_handle: i64,
    key: *const i8,
    len: i64,
    delta: i64,
) -> i64 {
    if key.is_null() {
        null_map_key_exit();
    }
    let run = |impl_ref: &mut MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::String, "map_upsert_add");
        crate::perf_stats!(PERF_MAP_STRING_INSERTS += 1);
        // SAFETY: `key` is non-null and a valid C string per caller contract.
        upsert_add_keyed(impl_ref, &unsafe { cstr_key(key, len) }, delta)
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle` before mutating it.
    match unsafe { with_map_mut_handle(map_handle, run) } {
        Some(v) => v,
        None => invalid_map_handle_exit(),
    }
}

/// Add `delta` to the value under an integer key, returning the new value.
/// The int-keyed twin of `pith_map_upsert_add_cstr`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_upsert_add_ikey(map_handle: i64, key: i64, delta: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        if let Some(sum) = add_to_held(map_handle, KeyRef::Int(key), delta) {
            return sum;
        }
        upsert_add_ikey_slow(map_handle, key, delta)
    }
}

/// `pith_map_upsert_add_ikey` for a map with unsigned keys: the diagnostic for a missing
/// key shows it as the program does.
///
/// # Safety
/// See `pith_map_upsert_add_ikey`.
#[no_mangle]
pub unsafe extern "C" fn pith_map_upsert_add_ukey(map_handle: i64, key: i64, delta: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        if let Some(sum) = add_to_held(map_handle, KeyRef::Int(key), delta) {
            return sum;
        }
        upsert_add_ukey_slow(map_handle, key, delta)
    }
}

#[cold]
#[inline(never)]
unsafe extern "C" fn upsert_add_ukey_slow(map_handle: i64, key: i64, delta: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        // a missing key ends the program here, with its unsigned text
        super::ops_int::pith_map_get_ukey_strict(map_handle, key);
        upsert_add_ikey_slow(map_handle, key, delta)
    }
}

#[cold]
#[inline(never)]
unsafe extern "C" fn upsert_add_ikey_slow(map_handle: i64, key: i64, delta: i64) -> i64 {
    let run = |impl_ref: &mut MapImpl| {
        impl_ref.require_key_flavor_read(KeyType::Int, "map_upsert_add_ikey");
        crate::perf_stats!(PERF_MAP_INT_INSERTS += 1);
        upsert_add_keyed(impl_ref, &KeyRef::Int(key), delta)
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle` before mutating it.
    match unsafe { with_map_mut_handle(map_handle, run) } {
        Some(v) => v,
        None => invalid_map_handle_exit(),
    }
}

/// Add `delta` to the value under a bytes key, returning the new value. The
/// bytes-keyed twin of `pith_map_upsert_add_cstr`; the key is borrowed from
/// the caller's bytes object for the length of the call, the way every other
/// bytes entry point borrows it.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_upsert_add_bkey(map_handle: i64, key: i64, delta: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        if let Some(sum) = add_to_held_bkey(map_handle, key, delta) {
            return sum;
        }
        upsert_add_bkey_slow(map_handle, key, delta)
    }
}

#[cold]
#[inline(never)]
unsafe extern "C" fn upsert_add_bkey_slow(map_handle: i64, key: i64, delta: i64) -> i64 {
    let run = |impl_ref: &mut MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::Bytes, "map_upsert_add_bkey");
        // SAFETY: `with_bytes_key` validates `key` and scopes its borrowed slice.
        match unsafe { with_bytes_key(key, |map_key| upsert_add_keyed(impl_ref, map_key, delta)) } {
            Some(v) => v,
            None => strict_miss(String::from("<not a bytes value>")),
        }
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle` before mutating it.
    match unsafe { with_map_mut_handle(map_handle, run) } {
        Some(v) => v,
        None => invalid_map_handle_exit(),
    }
}

/// Body of the propagating fused update: add `delta` to the value under a
/// borrowed key and return 1 when the map held the key, or 0 without modifying
/// the map when the key is absent. Used inside `-> T!` functions so an
/// unguarded `m[k] = m[k] + d` / `m[k] += d` hashes and probes once on a hit
/// and still propagates a miss as an error instead of aborting.
#[inline(always)]
fn try_upsert_add_keyed(impl_ref: &mut MapImpl, map_key: &KeyRef<'_>, delta: i64) -> i64 {
    if impl_ref.val_is_heap() {
        fused_heap_value_exit();
    }
    i64::from(impl_ref.upsert_add(map_key, delta).is_some())
}

/// Add `delta` to the value under a C-string key when present, returning 1 on
/// hit and 0 on miss without modifying the map.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `key` must be a valid null-terminated C string (or null, which returns 0).
#[no_mangle]
pub unsafe extern "C" fn pith_map_try_upsert_add_cstr(
    map_handle: i64,
    key: *const i8,
    delta: i64,
) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        let len = cstr_key_len(key);
        if is_short(len) {
            return try_upsert_add_cstr_short(map_handle, key, len, delta);
        }
        try_upsert_add_cstr_slow(map_handle, key, len, delta)
    }
}

#[inline(never)]
unsafe extern "C" fn try_upsert_add_cstr_short(
    map_handle: i64,
    key: *const i8,
    len: i64,
    delta: i64,
) -> i64 {
    // SAFETY: Preconditions forwarded from caller, which has read `len` from the header.
    unsafe {
        if add_to_held_cstr(map_handle, key, len, delta).is_some() {
            return 1;
        }
        try_upsert_add_cstr_slow(map_handle, key, len, delta)
    }
}

#[cold]
#[inline(never)]
unsafe extern "C" fn try_upsert_add_cstr_slow(
    map_handle: i64,
    key: *const i8,
    len: i64,
    delta: i64,
) -> i64 {
    if key.is_null() {
        return 0;
    }
    let run = |impl_ref: &mut MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::String, "map_try_upsert_add");
        crate::perf_stats!(PERF_MAP_STRING_INSERTS += 1);
        // SAFETY: `key` is non-null and a valid C string per caller contract.
        try_upsert_add_keyed(impl_ref, &unsafe { cstr_key(key, len) }, delta)
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle` before mutating it.
    unsafe { with_map_mut_handle(map_handle, run) }.unwrap_or(0)
}

/// Add `delta` to the value under an integer key when present, returning 1 on
/// hit and 0 on miss without modifying the map.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_try_upsert_add_ikey(
    map_handle: i64,
    key: i64,
    delta: i64,
) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        if add_to_held(map_handle, KeyRef::Int(key), delta).is_some() {
            return 1;
        }
        try_upsert_add_ikey_slow(map_handle, key, delta)
    }
}

#[cold]
#[inline(never)]
unsafe extern "C" fn try_upsert_add_ikey_slow(map_handle: i64, key: i64, delta: i64) -> i64 {
    let run = |impl_ref: &mut MapImpl| {
        impl_ref.require_key_flavor_read(KeyType::Int, "map_try_upsert_add_ikey");
        crate::perf_stats!(PERF_MAP_INT_INSERTS += 1);
        try_upsert_add_keyed(impl_ref, &KeyRef::Int(key), delta)
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle` before mutating it.
    unsafe { with_map_mut_handle(map_handle, run) }.unwrap_or(0)
}

/// Add `delta` to the value under a bytes key when present, returning 1 on
/// hit and 0 on miss without modifying the map.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_try_upsert_add_bkey(
    map_handle: i64,
    key: i64,
    delta: i64,
) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        if add_to_held_bkey(map_handle, key, delta).is_some() {
            return 1;
        }
        try_upsert_add_bkey_slow(map_handle, key, delta)
    }
}

#[cold]
#[inline(never)]
unsafe extern "C" fn try_upsert_add_bkey_slow(map_handle: i64, key: i64, delta: i64) -> i64 {
    let run = |impl_ref: &mut MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::Bytes, "map_try_upsert_add_bkey");
        // SAFETY: `with_bytes_key` validates `key` and scopes its borrowed slice.
        unsafe { with_bytes_key(key, |map_key| try_upsert_add_keyed(impl_ref, map_key, delta)) }
            .unwrap_or(0)
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle` before mutating it.
    unsafe { with_map_mut_handle(map_handle, run) }.unwrap_or(0)
}

#[inline(always)]
fn add_or_insert_keyed(impl_ref: &mut MapImpl, map_key: &KeyRef<'_>, delta: i64, init: i64) -> i64 {
    if impl_ref.val_is_heap() {
        fused_heap_value_exit();
    }
    impl_ref.add_or_insert(map_key, delta, init)
}

/// Add `delta` to the value under a C-string key, or store `init` when the
/// map does not hold the key, returning the value now stored.
///
/// The emitter calls this for `if m.contains_key(k): m[k] += d else: m[k] = e`
/// (and the `insert` and `m[k] = m[k] + d` spellings of either arm) when the
/// map, key, delta and initial value are side-effect-free reads and the
/// map's values are integers.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * `key` must be a valid null-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn pith_map_add_or_insert_cstr(
    map_handle: i64,
    key: *const i8,
    delta: i64,
    init: i64,
) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        let len = cstr_key_len(key);
        if is_short(len) {
            return add_or_insert_cstr_short(map_handle, key, len, delta, init);
        }
        add_or_insert_cstr_slow(map_handle, key, len, delta, init)
    }
}

#[inline(never)]
unsafe extern "C" fn add_or_insert_cstr_short(
    map_handle: i64,
    key: *const i8,
    len: i64,
    delta: i64,
    init: i64,
) -> i64 {
    // SAFETY: Preconditions forwarded from caller, which has read `len` from the header.
    unsafe {
        if let Some(sum) = add_to_held_cstr(map_handle, key, len, delta) {
            return sum;
        }
        add_or_insert_cstr_slow(map_handle, key, len, delta, init)
    }
}

#[cold]
#[inline(never)]
unsafe extern "C" fn add_or_insert_cstr_slow(
    map_handle: i64,
    key: *const i8,
    len: i64,
    delta: i64,
    init: i64,
) -> i64 {
    if key.is_null() {
        null_map_key_exit();
    }
    let run = |impl_ref: &mut MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::String, "map_add_or_insert");
        crate::perf_stats!(PERF_MAP_STRING_INSERTS += 1);
        // SAFETY: `key` is non-null and a valid C string per caller contract.
        add_or_insert_keyed(impl_ref, &unsafe { cstr_key(key, len) }, delta, init)
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle` before mutating it.
    match unsafe { with_map_mut_handle(map_handle, run) } {
        Some(v) => v,
        None => invalid_map_handle_exit(),
    }
}

/// The int-keyed twin of `pith_map_add_or_insert_cstr`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_add_or_insert_ikey(
    map_handle: i64,
    key: i64,
    delta: i64,
    init: i64,
) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        if let Some(sum) = add_to_held(map_handle, KeyRef::Int(key), delta) {
            return sum;
        }
        add_or_insert_ikey_slow(map_handle, key, delta, init)
    }
}

#[cold]
#[inline(never)]
unsafe extern "C" fn add_or_insert_ikey_slow(
    map_handle: i64,
    key: i64,
    delta: i64,
    init: i64,
) -> i64 {
    let run = |impl_ref: &mut MapImpl| {
        impl_ref.adopt_or_require_key_flavor(KeyType::Int, "map_add_or_insert_ikey");
        crate::perf_stats!(PERF_MAP_INT_INSERTS += 1);
        add_or_insert_keyed(impl_ref, &KeyRef::Int(key), delta, init)
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle` before mutating it.
    match unsafe { with_map_mut_handle(map_handle, run) } {
        Some(v) => v,
        None => invalid_map_handle_exit(),
    }
}

/// The bytes-keyed twin of `pith_map_add_or_insert_cstr`. The key is borrowed
/// for the call and copied only when it is inserted.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_add_or_insert_bkey(
    map_handle: i64,
    key: i64,
    delta: i64,
    init: i64,
) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe {
        if let Some(sum) = add_to_held_bkey(map_handle, key, delta) {
            return sum;
        }
        add_or_insert_bkey_slow(map_handle, key, delta, init)
    }
}

#[cold]
#[inline(never)]
unsafe extern "C" fn add_or_insert_bkey_slow(
    map_handle: i64,
    key: i64,
    delta: i64,
    init: i64,
) -> i64 {
    let run = |impl_ref: &mut MapImpl| {
        require_key_flavor(impl_ref.key_type, KeyType::Bytes, "map_add_or_insert_bkey");
        // SAFETY: `with_bytes_key` validates `key` and scopes its borrowed slice.
        match unsafe {
            with_bytes_key(key, |map_key| {
                add_or_insert_keyed(impl_ref, map_key, delta, init)
            })
        } {
            Some(v) => v,
            None => strict_miss(String::from("<not a bytes value>")),
        }
    };
    // SAFETY: `with_map_mut_handle` validates `map_handle` before mutating it.
    match unsafe { with_map_mut_handle(map_handle, run) } {
        Some(v) => v,
        None => invalid_map_handle_exit(),
    }
}
