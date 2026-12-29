//! What `std/runtime/table.pith` and `std/runtime/sets.pith` need of the runtime.

use super::key::SeededState;
use super::list::{list_from_words, ListImpl, ListTypeTag, PithList};
use std::hash::{BuildHasher, Hasher};

/// A number that only this process knows, or that `PITH_HASH_SEED` gives.
#[no_mangle]
pub extern "C" fn pith_hash_key(which: i64) -> i64 {
    SeededState.hash_one(which) as i64
}

/// The hash of a long text, which is that of a map's long key too.
///
/// # Safety
/// `count` bytes can be read from `start` on.
#[no_mangle]
pub unsafe extern "C" fn pith_hash_text(start: *const u8, count: i64) -> i64 {
    let mut hasher = SeededState.build_hasher();
    // SAFETY: forwarded from the caller.
    hasher.write(unsafe { std::slice::from_raw_parts(start, count as usize) });
    hasher.finish() as i64
}

/// A list of `count` zeros.
#[no_mangle]
pub extern "C" fn pith_number_list(count: i64) -> PithList {
    // SAFETY: a list of numbers holds no counts.
    unsafe { list_from_words(vec![0; count as usize], ListTypeTag::Primitive, false) }
}

/// A list of `count` strings that are still to be stored, each of them null.
#[no_mangle]
pub extern "C" fn pith_text_list(count: i64) -> PithList {
    // SAFETY: the list has no count of a null string.
    unsafe { list_from_words(vec![0; count as usize], ListTypeTag::String, false) }
}

/// Where the elements of a list are.
///
/// # Safety
/// `list` must be a live list whose elements take a word each.
#[no_mangle]
pub unsafe extern "C" fn pith_list_words(list: *const ListImpl) -> *const i64 {
    // SAFETY: forwarded from the caller.
    unsafe { (*list).values8.as_ptr() }
}
