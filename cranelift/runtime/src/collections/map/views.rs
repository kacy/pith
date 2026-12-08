//! Materialized key/value list views and deterministic map display formatting.

use super::{require_key_flavor, with_map_ref_handle, KeyType, MapImpl, MapKey};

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
        .unwrap_or_else(|| unsafe { crate::collections::list::pith_list_new(8, 0) }.ptr as i64)
}
unsafe fn display_map_impl(impl_ref: &MapImpl, key_kind: i64, val_kind: i64, out: &mut String) {
    let mut entries: Vec<(String, i64)> = Vec::new();
    if let Some(fast) = &impl_ref.int_values8 {
        for (k, v) in fast {
            entries.push((k.to_string(), *v));
        }
        entries.sort_by(|a, b| {
            a.0.parse::<i64>()
                .unwrap_or(0)
                .cmp(&b.0.parse::<i64>().unwrap_or(0))
        });
    } else {
        for (k, val) in &impl_ref.data {
            let key_text = match k {
                MapKey::Int(n) => n.to_string(),
                _ if k.as_string_bytes().is_some() => {
                    String::from_utf8_lossy(k.as_string_bytes().unwrap_or(&[])).into_owned()
                }
                _ => k.display(),
            };
            entries.push((key_text, val.word().unwrap_or(0)));
        }
        if key_kind == 0 {
            entries.sort_by_key(|e| e.0.parse::<i64>().unwrap_or(0));
        } else {
            entries.sort();
        }
    }
    for (i, (k, raw)) in entries.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(k);
        out.push_str(": ");
        // SAFETY: Caller guarantees `val_kind` matches the map's stored values.
        unsafe { crate::display_value_for_map(out, *raw, val_kind) };
    }
}

/// Render a map as "{k: v, ...}" with sorted keys, for interpolation.
/// Sorting keeps the output deterministic; hashbrown iteration is not.
/// Kind codes match pith_display_list: 0=int, 1=float, 2=bool, 3=string.
#[no_mangle]
pub unsafe extern "C" fn pith_display_map(handle: i64, key_kind: i64, val_kind: i64) -> i64 {
    let mut out = String::from("{");
    // SAFETY: `with_map_ref_handle` validates `handle`; `val_kind` matches stored values.
    unsafe {
        with_map_ref_handle(handle, |impl_ref| {
            display_map_impl(impl_ref, key_kind, val_kind, &mut out)
        })
    };
    out.push('}');
    crate::pith_copy_bytes_to_cstring(out.as_bytes()) as i64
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
        .unwrap_or_else(|| unsafe { crate::collections::list::pith_list_new(8, 0) }.ptr as i64)
}

fn map_keys_ikey_impl(impl_ref: &MapImpl) -> i64 {
    use crate::collections::list::{list_from_words, ListTypeTag};

    let words: Vec<i64> = match &impl_ref.int_values8 {
        Some(data) => data.keys().copied().collect(),
        None => impl_ref
            .stored_keys()
            .filter_map(|k| match k {
                MapKey::Int(n) => Some(*n),
                _ => None,
            })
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
        .unwrap_or_else(|| unsafe { crate::collections::list::pith_list_new(8, 0) }.ptr as i64)
}
fn map_values_impl(impl_ref: &MapImpl) -> i64 {
    use crate::collections::list::list_from_words;

    // a heap-valued map hands out its stored handles, so the list carries the
    // map's own value tag and retains every element in one contiguous pass.
    let words = impl_ref.value_words();
    // SAFETY: Every word comes from `impl_ref` and matches `impl_ref.val_tag`.
    unsafe { list_from_words(words, impl_ref.val_tag, true) }.ptr as i64
}

/// Return all values as a PithList (handle-based API). The PithList pointer
/// is returned as i64.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_values_handle(map_handle: i64) -> i64 {
    // SAFETY: `with_map_ref_handle` validates `map_handle` before iterating its values.
    unsafe { with_map_ref_handle(map_handle, map_values_impl) }
        .unwrap_or_else(|| unsafe { crate::collections::list::pith_list_new(8, 0) }.ptr as i64)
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

fn map_entries_impl(impl_ref: &MapImpl) -> i64 {
    use crate::collections::list::{pith_list_new, pith_list_push_value, pith_list_push_value_owned};

    if let Some(fast) = &impl_ref.int_values8 {
        // SAFETY: Allocates key list (int) and value list matching `impl_ref.val_tag`.
        let keys = unsafe { pith_list_new(8, 0) };
        let vals = unsafe { pith_list_new(8, impl_ref.val_tag as i32) };
        for (&k, &v) in fast {
            // SAFETY: Both lists are freshly allocated and `vals` retains each heap value.
            unsafe {
                pith_list_push_value(keys, k);
                pith_list_push_value(vals, v);
            }
        }
        return pack_entries_pair(keys.ptr as i64, vals.ptr as i64);
    }

    let key_tag = match impl_ref.key_type {
        KeyType::Int => 0,
        KeyType::String => 1,
        KeyType::Bytes => 5,
    };
    // SAFETY: Allocates key list matching `key_type` and value list matching `val_tag`.
    let keys = unsafe { pith_list_new(8, key_tag) };
    let vals = unsafe { pith_list_new(8, impl_ref.val_tag as i32) };

    for (k, v) in &impl_ref.data {
        match (impl_ref.key_type, k) {
            (KeyType::Int, MapKey::Int(n)) => {
                // SAFETY: `keys` is primitive-tagged.
                unsafe { pith_list_push_value(keys, *n) };
            }
            (KeyType::String, _) if k.as_string_bytes().is_some() => {
                if let Some(bytes) = k.as_string_bytes() {
                    let ptr = crate::pith_copy_bytes_to_cstring(bytes);
                    // SAFETY: `keys` is string-tagged and takes ownership of the fresh string.
                    unsafe { pith_list_push_value_owned(keys, ptr as i64) };
                }
            }
            (KeyType::Bytes, _) if k.as_bytes_slice().is_some() => {
                if let Some(bytes) = k.as_bytes_slice() {
                    let handle = crate::bytes::pith_bytes_from_vec(bytes.to_vec());
                    // SAFETY: `keys` is bytes-tagged and takes ownership of the fresh bytes object.
                    unsafe { pith_list_push_value_owned(keys, handle) };
                }
            }
            _ => {
                crate::collections::key::flavor_mismatch_exit(
                    "map",
                    "keys",
                    impl_ref.key_type,
                    impl_ref.key_type,
                    "pith_map_entries",
                );
            }
        }
        // SAFETY: `vals` carries `impl_ref.val_tag` and retains each heap value.
        unsafe { pith_list_push_value(vals, v.word().unwrap_or(0)) };
    }

    pack_entries_pair(keys.ptr as i64, vals.ptr as i64)
}

/// Snapshot a map's keys and values in a single hash-table traversal for
/// `for k, v in map:`. Returns a 2-slot struct `[keys_list, vals_list]` whose
/// destructor releases both lists.
///
/// # Safety
/// * `map_handle` must be a valid `MapImpl` pointer cast to i64.
#[no_mangle]
pub unsafe extern "C" fn pith_map_entries(map_handle: i64) -> i64 {
    // SAFETY: `with_map_ref_handle` validates `map_handle` before iterating it.
    unsafe { with_map_ref_handle(map_handle, map_entries_impl) }.unwrap_or_else(|| {
        // SAFETY: Allocates two empty primitive lists on invalid handle.
        let k = unsafe { crate::collections::list::pith_list_new(8, 0) };
        let v = unsafe { crate::collections::list::pith_list_new(8, 0) };
        pack_entries_pair(k.ptr as i64, v.ptr as i64)
    })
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
        if let Some(fast) = &cloned.int_values8 {
            for &raw in fast.values() {
                // SAFETY: Cloned map carries `impl_ref.val_tag` and takes its own count per value.
                unsafe { crate::collections::list::retain_element(tag, raw) };
            }
        } else {
            for v in cloned.data.values() {
                if let Some(raw) = v.word() {
                    // SAFETY: Cloned map carries `impl_ref.val_tag` and takes its own count per value.
                    unsafe { crate::collections::list::retain_element(tag, raw) };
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
