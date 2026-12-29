//! What `std/runtime/table.pith` and the modules for sets and maps need of the runtime.

use super::key::hash_keys;
use super::list::{element_tag_from_code, list_from_words, release_element, retain_element, ListTypeTag, PithList};
use std::hash::{BuildHasher, Hasher};

/// A number that only this process knows, or that `PITH_HASH_SEED` gives.
#[no_mangle]
pub extern "C" fn pith_hash_key(which: i64) -> i64 {
    hash_keys().hash_one(which) as i64
}

/// The hash of a long text, which is that of a map's long key too.
///
/// # Safety
/// `count` bytes can be read from `start` on.
#[no_mangle]
pub unsafe extern "C" fn pith_hash_text(start: *const u8, count: i64) -> i64 {
    let mut hasher = hash_keys().build_hasher();
    // SAFETY: forwarded from the caller.
    hasher.write(unsafe { std::slice::from_raw_parts(start, count as usize) });
    hasher.finish() as i64
}

/// Tell the processor that the memory at `address` is needed soon. The address can be any.
#[no_mangle]
pub extern "C" fn pith_prefetch(address: *const u8) {
    crate::runtime_core::pool::prefetch(address);
}

/// A list of the `count` numbers at `words`.
///
/// # Safety
/// `words` must be initialized memory of `count` words from `malloc`, and `count` more
/// than 0. The memory belongs to the list then.
#[no_mangle]
pub unsafe extern "C" fn pith_number_list(words: *mut i64, count: i64) -> PithList {
    // SAFETY: forwarded from the caller. Rust's allocator is `malloc`.
    unsafe { list_of(words, count, ListTypeTag::Primitive, false) }
}

/// The same for strings. The counts that they have are for the list.
///
/// # Safety
/// As for `pith_number_list`, and each word must be a string.
#[no_mangle]
pub unsafe extern "C" fn pith_text_list(words: *mut i64, count: i64) -> PithList {
    // SAFETY: forwarded from the caller.
    unsafe { list_of(words, count, ListTypeTag::String, false) }
}

/// The same for values of any kind. The list takes a count of each.
///
/// # Safety
/// As for `pith_number_list`, and each word must be 0 or a live value of the kind.
#[no_mangle]
pub unsafe extern "C" fn pith_value_list(words: *mut i64, count: i64, kind: i64) -> PithList {
    // SAFETY: forwarded from the caller.
    unsafe { list_of(words, count, element_tag_from_code(kind as i32), true) }
}

unsafe fn list_of(words: *mut i64, count: i64, tag: ListTypeTag, retain: bool) -> PithList {
    // SAFETY: forwarded from the caller.
    unsafe { list_from_words(Vec::from_raw_parts(words, count as usize, count as usize), tag, retain) }
}

/// Take a count of a map's value.
///
/// # Safety
/// `value` must be 0 or a live value of the kind.
#[no_mangle]
pub unsafe extern "C" fn pith_retain_value(value: i64, kind: i64) {
    if value != 0 {
        // SAFETY: forwarded from the caller.
        unsafe { retain_element(element_tag_from_code(kind as i32), value) };
    }
}

/// Give up a count of a map's value.
///
/// # Safety
/// `value` must be 0, or a value of the kind that the caller has a count of.
#[no_mangle]
pub unsafe extern "C" fn pith_release_value(value: i64, kind: i64) {
    if value != 0 {
        // SAFETY: forwarded from the caller.
        unsafe { release_element(element_tag_from_code(kind as i32), value) };
    }
}

/// Give up a count of each of the `count` values at `words`, in the order of their addresses.
///
/// # Safety
/// As for `pith_number_list`, and `pith_release_value` for each word. This frees the memory.
#[no_mangle]
pub unsafe extern "C" fn pith_release_values(words: *mut i64, count: i64, kind: i64) {
    // SAFETY: forwarded from the caller.
    unsafe {
        let words = Vec::from_raw_parts(words, count as usize, count as usize);
        super::map::release_in_memory_order(element_tag_from_code(kind as i32), words);
    }
}

/// Stop the program because a map has no such key.
#[no_mangle]
pub extern "C" fn pith_map_has_no_number(key: i64) {
    super::map::strict_miss(key.to_string())
}

/// The same for a text.
///
/// # Safety
/// `key` must be null or a string.
#[no_mangle]
pub unsafe extern "C" fn pith_map_has_no_text(key: *const i8) {
    // SAFETY: forwarded from the caller.
    let text = unsafe { super::map::with_cstr_key(key, |key| key.display()) };
    super::map::strict_miss(text.unwrap_or_else(|| "<null>".to_string()))
}

/// The same for Bytes.
///
/// # Safety
/// `key` must be 0 or live Bytes.
#[no_mangle]
pub unsafe extern "C" fn pith_map_has_no_bytes(key: i64) {
    // SAFETY: forwarded from the caller.
    let text = unsafe { super::map::with_bytes_key(key, |key| key.display()) };
    super::map::strict_miss(text.unwrap_or_default());
}
