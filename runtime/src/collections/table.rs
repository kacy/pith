//! What `std/runtime/table.pith` and `std/runtime/sets.pith` need of the runtime.

use super::key::SeededState;
use super::list::{list_from_words, ListImpl, ListTypeTag, PithList};
use std::hash::BuildHasher;

/// A number that only this process knows, or that `PITH_HASH_SEED` gives.
#[no_mangle]
pub extern "C" fn pith_hash_key(which: i64) -> i64 {
    SeededState.hash_one(which) as i64
}

/// The string at `text`, with one more count.
///
/// # Safety
/// `text` must be a live string.
#[no_mangle]
pub unsafe extern "C" fn pith_string_share(text: *const i8) -> *const i8 {
    // SAFETY: forwarded from the caller.
    unsafe { crate::pith_cstring_retain(text) };
    text
}

/// A list of `count` zeros.
#[no_mangle]
pub extern "C" fn pith_number_list(count: i64) -> PithList {
    // SAFETY: a list of numbers holds no counts.
    unsafe { list_from_words(vec![0; count as usize], ListTypeTag::Primitive, false) }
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
