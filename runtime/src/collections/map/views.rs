//! Materialized key/value list views and deterministic map display formatting.

use super::{require_key_flavor, with_map_ref_handle, KeyType, MapImpl, MapKey};
use crate::collections::empty_list_handle;

fn map_keys_bkey_impl(impl_ref: &MapImpl) -> i64 {
    use crate::collections::list::{list_from_words, ListTypeTag};

    require_key_flavor(impl_ref.key_type, KeyType::Bytes, "map_keys_bkey");
    let mut words = Vec::with_capacity(impl_ref.len());
    for key in impl_ref.stored_keys() {
        if let Some(bytes) = key.as_bytes_slice() {
            words.push(crate::bytes::pith_bytes_from_vec(bytes.to_vec()));
        }
    }
    // SAFETY: Every word is a freshly allocated owned `PithBytes` handle (`retain = false`).
    unsafe { list_from_words(words, ListTypeTag::Bytes, false) }.ptr as i64
}

/// Return all bytes keys as a bytes-tagged list of fresh bytes objects the
/// list owns. The counterpart to `pith_map_keys_cstr`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_keys_bkey(map_handle: i64) -> i64 {
    // SAFETY: `with_map_ref_handle` validates `map_handle` before iterating its keys.
    unsafe { with_map_ref_handle(map_handle, map_keys_bkey_impl) }
        .unwrap_or_else(empty_list_handle)
}
/// The entries of a map as "k: v, k: v", sorted by key. `texts` holds the
/// values' text in the map's own order, for values this side cannot render;
/// without it the values are `val_kind` words.
///
/// # Safety
/// `val_kind` must match the map's stored values, or `texts` hold valid strings.
unsafe fn display_map_impl(impl_ref: &MapImpl, key_kind: i64, val_kind: i64, texts: Option<&[i64]>, out: &mut String) {
    let words = impl_ref.value_words();
    let (words, val_kind) = texts.map_or((&words[..], val_kind), |texts| (texts, 3));
    let mut entries: Vec<(Option<i64>, String, i64)> = Vec::with_capacity(words.len());
    let mut add = |int_key: Option<i64>, text: String, at: usize| {
        entries.push((int_key, text, words.get(at).copied().unwrap_or(0)));
    };
    let int_text = |n: i64| if key_kind == 4 { (n as u64).to_string() } else { n.to_string() };
    match &impl_ref.int_values8 {
        Some(fast) => {
            for (at, &k) in fast.keys().enumerate() {
                add(Some(k), int_text(k), at);
            }
        }
        None => {
            for (at, k) in impl_ref.data.keys().enumerate() {
                match k.as_int() {
                    Some(n) => add(Some(n), int_text(n), at),
                    None => add(None, k.as_string_bytes().map_or_else(|| k.display(), |b| String::from_utf8_lossy(b).into_owned()), at),
                }
            }
        }
    }
    // SAFETY: Caller guarantees `val_kind` matches the values.
    unsafe { display_entries(entries, key_kind, val_kind, out) };
}

/// Write `entries`, each with the number and the text of its key, sorted by key.
///
/// # Safety
/// `val_kind` must match the values.
unsafe fn display_entries(mut entries: Vec<(Option<i64>, String, i64)>, key_kind: i64, val_kind: i64, out: &mut String) {
    entries.sort_by(|a, b| match (a.0, b.0) {
        (Some(x), Some(y)) if key_kind == 4 => (x as u64).cmp(&(y as u64)),
        (Some(x), Some(y)) => x.cmp(&y),
        _ => a.1.cmp(&b.1),
    });
    for (i, (_, k, raw)) in entries.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(k);
        out.push_str(": ");
        // SAFETY: Caller guarantees `val_kind` matches the values.
        unsafe { crate::display_value_for_map(out, *raw, val_kind) };
    }
}

unsafe fn display_map(handle: i64, key_kind: i64, val_kind: i64, texts: Option<&[i64]>) -> i64 {
    let mut out = String::from("{");
    // SAFETY: `with_map_ref_handle` validates `handle`; the caller vouches for the values.
    unsafe {
        with_map_ref_handle(handle, |impl_ref| {
            display_map_impl(impl_ref, key_kind, val_kind, texts, &mut out)
        })
    };
    out.push('}');
    crate::pith_copy_bytes_to_cstring(out.as_bytes()) as i64
}

/// Render a map as "{k: v, ...}" with sorted keys, for interpolation.
/// Sorting keeps the output deterministic; hashbrown iteration is not.
/// Kind codes match pith_display_list.
#[no_mangle]
pub unsafe extern "C" fn pith_display_map(handle: i64, key_kind: i64, val_kind: i64) -> i64 {
    // SAFETY: Caller guarantees `val_kind` matches the map's stored values.
    unsafe { display_map(handle, key_kind, val_kind, None) }
}

/// `pith_display_map` for a map of `std/runtime/maps.pith`, as the lists of its keys and values.
///
/// # Safety
/// `key_kind` and `val_kind` must match the lists. -1 is for keys that are Bytes.
#[no_mangle]
pub unsafe extern "C" fn pith_display_entries(keys: i64, values: i64, key_kind: i64, val_kind: i64) -> i64 {
    let words = |list: i64| {
        // SAFETY: `with_list_ref_handle` validates `list`, which keeps its elements alive.
        unsafe {
            crate::collections::list::with_list_ref_handle(list, |list| {
                (0..list.len()).map(|i| list.get_value(i).unwrap_or(0)).collect::<Vec<i64>>()
            })
        }
        .unwrap_or_default()
    };
    let key_text = |key: i64| match key_kind {
        3 => {
            // SAFETY: Caller guarantees that the key is a string.
            let text = unsafe { crate::ffi_util::with_cstr_bytes(key as *const i8, |b| String::from_utf8_lossy(b).into_owned()) };
            (None, text.unwrap_or_default())
        }
        4 => (Some(key), (key as u64).to_string()),
        // SAFETY: Caller guarantees that the key is Bytes.
        -1 => (None, unsafe { super::with_bytes_key(key, |key| key.display()) }.unwrap_or_default()),
        _ => (Some(key), key.to_string()),
    };
    let entry = |(key, value)| {
        let (number, text) = key_text(key);
        (number, text, value)
    };
    let mut out = String::from("{");
    // SAFETY: Caller guarantees `val_kind` matches the values.
    unsafe { display_entries(words(keys).into_iter().zip(words(values)).map(entry).collect(), key_kind, val_kind, &mut out) };
    out.push('}');
    crate::pith_copy_bytes_to_cstring(out.as_bytes()) as i64
}

/// `pith_display_map` for values only the program can render: `texts` is the
/// list of their texts, in the order `pith_map_values_handle` gives the values.
#[no_mangle]
pub unsafe extern "C" fn pith_display_map_texts(handle: i64, key_kind: i64, texts: i64) -> i64 {
    // SAFETY: `with_list_ref_handle` validates `texts`, whose elements it keeps alive.
    let words = unsafe {
        crate::collections::list::with_list_ref_handle(texts, |list| {
            (0..list.len()).map(|i| list.get_value(i).unwrap_or(0)).collect::<Vec<i64>>()
        })
    }
    .unwrap_or_default();
    // SAFETY: Every word is a valid string, or 0, which displays as nothing.
    unsafe { display_map(handle, key_kind, 3, Some(&words)) }
}

fn map_keys_cstr_impl(impl_ref: &MapImpl) -> i64 {
    use crate::collections::list::{list_from_words, ListTypeTag};

    require_key_flavor(impl_ref.key_type, KeyType::String, "map_keys");
    let mut words = Vec::with_capacity(impl_ref.len());
    for key in impl_ref.stored_keys() {
        if let Some(bytes) = key.as_string_bytes() {
            words.push(crate::pith_copy_bytes_to_cstring(bytes) as i64);
        }
    }
    // SAFETY: Every word is a freshly allocated owned cstring (`retain = false`).
    unsafe { list_from_words(words, ListTypeTag::String, false) }.ptr as i64
}

/// Return all keys as a PithList of C-string pointers (each element is an i64
/// pointer to a newly allocated null-terminated string). The PithList pointer
/// is returned as i64.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_keys_cstr(map_handle: i64) -> i64 {
    // SAFETY: `with_map_ref_handle` validates `map_handle` before iterating its keys.
    unsafe { with_map_ref_handle(map_handle, map_keys_cstr_impl) }
        .unwrap_or_else(empty_list_handle)
}

fn map_keys_ikey_impl(impl_ref: &MapImpl) -> i64 {
    use crate::collections::list::{list_from_words, ListTypeTag};

    let words: Vec<i64> = match &impl_ref.int_values8 {
        Some(data) => data.keys().copied().collect(),
        None => impl_ref
            .stored_keys()
            .filter_map(MapKey::as_int)
            .collect(),
    };
    // SAFETY: Primitive i64 keys need no retain.
    unsafe { list_from_words(words, ListTypeTag::Primitive, false) }.ptr as i64
}

/// Return all int keys as a PithList of i64 values (each element is a raw
/// key). The counterpart to `pith_map_keys_cstr` for integer-keyed maps,
/// whose keys the string variant drops. The PithList pointer is returned as
/// i64.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_keys_ikey(map_handle: i64) -> i64 {
    // SAFETY: `with_map_ref_handle` validates `map_handle` before iterating its keys.
    unsafe { with_map_ref_handle(map_handle, map_keys_ikey_impl) }
        .unwrap_or_else(empty_list_handle)
}
/// How a list made from a map's values holds them.
#[derive(Clone, Copy, PartialEq)]
enum Hold {
    /// The list takes a count on every value, so the map can change or go away.
    Counted,
    /// The list takes none and gives none back. The caller promises that the
    /// map keeps every value for as long as the list is read.
    Borrowed,
}

/// The list of `words`, the values of `impl_ref`.
fn values_list(impl_ref: &MapImpl, words: Vec<i64>, hold: Hold) -> i64 {
    use crate::collections::list::{list_from_words, ListTypeTag};

    let tag = match hold {
        Hold::Counted => impl_ref.val_tag,
        Hold::Borrowed => ListTypeTag::Primitive,
    };
    // SAFETY: Every word comes from `impl_ref` and matches `impl_ref.val_tag`.
    unsafe { list_from_words(words, tag, hold == Hold::Counted) }.ptr as i64
}

/// Return all values as a PithList (handle-based API). The PithList pointer
/// is returned as i64.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_values_handle(map_handle: i64) -> i64 {
    // SAFETY: `with_map_ref_handle` validates `map_handle` before iterating its values.
    unsafe { with_map_ref_handle(map_handle, |m| values_list(m, m.value_words(), Hold::Counted)) }
        .unwrap_or_else(empty_list_handle)
}

/// The values of a map for a loop that can't drop any of them: the list holds
/// them as plain words, without a count.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * Every value must stay in the map until the list is released.
#[no_mangle]
pub unsafe extern "C" fn pith_map_values_borrowed(map_handle: i64) -> i64 {
    // SAFETY: `with_map_ref_handle` validates `map_handle` before iterating its values.
    unsafe { with_map_ref_handle(map_handle, |m| values_list(m, m.value_words(), Hold::Borrowed)) }
        .unwrap_or_else(empty_list_handle)
}

unsafe extern "C" fn pith_map_entries_pair_dtor(ptr: i64) {
    // SAFETY: `ptr` points to a 2-slot struct holding `[keys_list, vals_list]`.
    let fields = ptr as *const i64;
    let keys = unsafe { *fields };
    let vals = unsafe { *fields.add(1) };
    unsafe {
        crate::collections::list::pith_list_release_handle(keys);
        crate::collections::list::pith_list_release_handle(vals);
    }
}

fn pack_entries_pair(keys_ptr: i64, vals_ptr: i64) -> i64 {
    // SAFETY: Allocates a fresh 2-slot struct `[keys_list, vals_list]` with a
    // destructor that releases both lists when the loop exits.
    let pair = unsafe { crate::runtime_core::pith_struct_alloc(2) };
    if pair == 0 {
        unsafe {
            crate::collections::list::pith_list_release_handle(keys_ptr);
            crate::collections::list::pith_list_release_handle(vals_ptr);
        }
        return 0;
    }
    unsafe {
        let fields = pair as *mut i64;
        *fields = keys_ptr;
        *fields.add(1) = vals_ptr;
        crate::runtime_core::pith_struct_set_dtor(
            pair,
            pith_map_entries_pair_dtor as *const () as usize as i64,
        );
    }
    pair
}

fn map_entries_impl(impl_ref: &MapImpl, hold: Hold) -> i64 {
    use crate::collections::list::{list_from_words, ListTypeTag};

    if let Some(fast) = &impl_ref.int_values8 {
        let len = fast.len();
        let mut keys_vec = Vec::with_capacity(len);
        let mut vals_vec = Vec::with_capacity(len);
        for (&k, &v) in fast.iter() {
            keys_vec.push(k);
            vals_vec.push(v);
        }
        // SAFETY: Primitive i64 keys need no retain.
        let keys = unsafe { list_from_words(keys_vec, ListTypeTag::Primitive, false) };
        return pack_entries_pair(keys.ptr as i64, values_list(impl_ref, vals_vec, hold));
    }

    let len = impl_ref.data.len();
    let mut keys_vec = Vec::with_capacity(len);
    let mut vals_vec = Vec::with_capacity(len);
    let key_tag = match impl_ref.key_type {
        KeyType::Int => {
            for (k, v) in impl_ref.data.iter() {
                let Some(n) = k.as_int() else {
                    crate::collections::key::flavor_mismatch_exit(
                        "map",
                        "keys",
                        impl_ref.key_type,
                        impl_ref.key_type,
                        "pith_map_entries",
                    );
                };
                keys_vec.push(n);
                vals_vec.push(v.word().unwrap_or(0));
            }
            ListTypeTag::Primitive
        }
        KeyType::String => {
            for (k, v) in impl_ref.data.iter() {
                let Some(bytes) = k.as_string_bytes() else {
                    crate::collections::key::flavor_mismatch_exit(
                        "map",
                        "keys",
                        impl_ref.key_type,
                        impl_ref.key_type,
                        "pith_map_entries",
                    );
                };
                keys_vec.push(crate::pith_copy_bytes_to_cstring(bytes) as i64);
                vals_vec.push(v.word().unwrap_or(0));
            }
            ListTypeTag::String
        }
        KeyType::Bytes => {
            for (k, v) in impl_ref.data.iter() {
                let Some(bytes) = k.as_bytes_slice() else {
                    crate::collections::key::flavor_mismatch_exit(
                        "map",
                        "keys",
                        impl_ref.key_type,
                        impl_ref.key_type,
                        "pith_map_entries",
                    );
                };
                keys_vec.push(crate::bytes::pith_bytes_from_slice(bytes));
                vals_vec.push(v.word().unwrap_or(0));
            }
            ListTypeTag::Bytes
        }
    };

    // SAFETY: Every key word matches `key_tag` and is either a primitive i64 or a freshly
    // allocated owned cstring/bytes handle (`retain = false`).
    let keys = unsafe { list_from_words(keys_vec, key_tag, false) };
    pack_entries_pair(keys.ptr as i64, values_list(impl_ref, vals_vec, hold))
}

unsafe fn map_entries(map_handle: i64, hold: Hold) -> i64 {
    // SAFETY: `with_map_ref_handle` validates `map_handle` before iterating it.
    unsafe { with_map_ref_handle(map_handle, |m| map_entries_impl(m, hold)) }
        .unwrap_or_else(|| pack_entries_pair(empty_list_handle(), empty_list_handle()))
}

/// Snapshot a map's keys and values in a single hash-table traversal for
/// `for k, v in map:`. Returns a 2-slot struct `[keys_list, vals_list]` whose
/// destructor releases both lists.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_entries(map_handle: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { map_entries(map_handle, Hold::Counted) }
}

/// `pith_map_entries` for a loop that can't drop any of the values; see
/// `pith_map_values_borrowed`. The keys are the pair's own, as before.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
/// * Every value must stay in the map until the pair is released.
#[no_mangle]
pub unsafe extern "C" fn pith_map_entries_borrowed(map_handle: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { map_entries(map_handle, Hold::Borrowed) }
}

fn map_copy_impl(impl_ref: &MapImpl) -> i64 {
    crate::alloc_sites::record("map");
    let cloned = MapImpl {
        magic: super::MAP_MAGIC,
        rc: std::sync::atomic::AtomicU32::new(1),
        data: impl_ref.data.clone(),
        int_values8: impl_ref.int_values8.clone(),
        key_type: impl_ref.key_type,
        val_size: impl_ref.val_size,
        val_tag: impl_ref.val_tag,
        cycle_flags: std::sync::atomic::AtomicU8::new(0),
    };
    if cloned.val_is_heap() {
        let tag = cloned.val_tag;
        let retain_one = |raw: i64, switches: u8| {
            if raw == 0 {
                return;
            }
            match tag {
                crate::collections::list::ListTypeTag::Struct => {
                    // SAFETY: Cloned map carries `impl_ref.val_tag` (`Struct`).
                    unsafe { crate::runtime_core::retain_struct_for(raw, switches) };
                }
                crate::collections::list::ListTypeTag::String => {
                    // SAFETY: Cloned map carries `impl_ref.val_tag` (`String`).
                    unsafe { crate::pith_cstring_retain(raw as *const i8) };
                }
                _ => {
                    // SAFETY: Cloned map carries `impl_ref.val_tag`.
                    unsafe { crate::collections::list::retain_element(tag, raw) };
                }
            }
        };
        let switches = crate::switches::get();
        if let Some(fast) = &cloned.int_values8 {
            for &raw in fast.values() {
                retain_one(raw, switches);
            }
        } else {
            for v in cloned.data.values() {
                if let Some(raw) = v.word() {
                    retain_one(raw, switches);
                }
            }
        }
    }
    Box::into_raw(Box::new(cloned)) as i64
}

/// Shallow-copy a map directly without rehashing its entries. For heap-valued
/// maps, retains every stored value under `val_tag`.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_copy(map_handle: i64) -> i64 {
    // SAFETY: `with_map_ref_handle` validates `map_handle` before cloning it.
    unsafe { with_map_ref_handle(map_handle, map_copy_impl) }
        .unwrap_or_else(|| unsafe { super::pith_map_new_default().ptr as i64 })
}
