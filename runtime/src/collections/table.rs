//! What `std/runtime/table.pith` and `std/runtime/sets.pith` need of the runtime.

use super::key::hash_keys;
use super::list::{list_from_words, ListTypeTag, PithList};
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
    unsafe { list_of(words, count, ListTypeTag::Primitive) }
}

/// The same for strings. The counts that they have are for the list.
///
/// # Safety
/// As for `pith_number_list`, and each word must be a string.
#[no_mangle]
pub unsafe extern "C" fn pith_text_list(words: *mut i64, count: i64) -> PithList {
    // SAFETY: forwarded from the caller.
    unsafe { list_of(words, count, ListTypeTag::String) }
}

unsafe fn list_of(words: *mut i64, count: i64, tag: ListTypeTag) -> PithList {
    // SAFETY: forwarded from the caller.
    unsafe { list_from_words(Vec::from_raw_parts(words, count as usize, count as usize), tag, false) }
}
