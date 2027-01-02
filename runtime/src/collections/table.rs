//! What `std/runtime/table.pith` and the modules for sets and maps need of the runtime.

use super::list::{
    element_tag_from_code, list_from_words, release_element, release_elements, retain_element, retain_elements, ListTypeTag, PithList,
};
use std::hash::{BuildHasher, Hasher};
use std::sync::OnceLock;

static HASH_KEYS: OnceLock<ahash::RandomState> = OnceLock::new();

/// The keys of the hash functions, picked at random once per process.
///
/// ahash has built-in keys too, but with those every pith program hashed alike.
/// strings chosen once to share a hash then did so everywhere, and a 1.4 MB form
/// of them held a server's core for twelve seconds. all of the keys have to be
/// secret: ahash multiplies string data by two of them, so changing only the
/// state a hash starts from leaves those strings equal.
#[inline(always)]
fn hash_keys() -> &'static ahash::RandomState {
    HASH_KEYS.get().unwrap_or_else(|| pick_hash_keys())
}

/// pick the keys from the randomness std keys its own maps with, or from the
/// value of `PITH_HASH_SEED`, which makes a run's map order repeatable. the
/// `pith` command sets it for the compiler: that input is the user's own code,
/// and the same code should build the same way every time.
#[cold]
#[inline(never)]
fn pick_hash_keys() -> &'static ahash::RandomState {
    HASH_KEYS.get_or_init(|| {
        // a value that is not a number is a fixed seed all the same
        let fixed = std::env::var("PITH_HASH_SEED").ok().map(|text| text.parse::<u64>().unwrap_or(0));
        let key = |n: u64| match fixed {
            Some(seed) => seed.wrapping_add(n),
            None => std::collections::hash_map::RandomState::new().hash_one(n),
        };
        ahash::RandomState::with_seeds(key(0), key(1), key(2), key(3))
    })
}

/// A number that only this process knows, or that `PITH_HASH_SEED` gives.
#[no_mangle]
pub extern "C" fn pith_hash_key(which: i64) -> i64 {
    hash_keys().hash_one(which) as i64
}

/// The hash of a long text.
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

/// A list of the `count` values at `words`. The counts that they have are for the list.
///
/// # Safety
/// `words` must be memory of `count` words from `malloc`, each of them 0 or a live value of the
/// kind, or any number for the kind 0. The memory belongs to the list then. For no words it is
/// ignored, and nothing is freed.
#[no_mangle]
pub unsafe extern "C" fn pith_value_list(words: *mut i64, count: i64, kind: i64) -> PithList {
    let words = match count {
        0 => Vec::new(),
        // SAFETY: forwarded from the caller. Rust's allocator is `malloc`.
        _ => unsafe { Vec::from_raw_parts(words, count as usize, count as usize) },
    };
    list_from_words(words, element_tag_from_code(kind as u8))
}

/// The same for strings.
///
/// # Safety
/// As for `pith_value_list`.
#[no_mangle]
pub unsafe extern "C" fn pith_text_list(words: *mut i64, count: i64) -> PithList {
    // SAFETY: forwarded from the caller.
    unsafe { pith_value_list(words, count, ListTypeTag::String as i64) }
}

/// Take a count of each of the `count` values at `words`.
///
/// # Safety
/// `words` must have `count` words, each of them 0 or a live value of the kind.
#[no_mangle]
pub unsafe extern "C" fn pith_retain_values(words: *const i64, count: i64, kind: i64) {
    // SAFETY: forwarded from the caller. The memory of an empty list has an address too.
    unsafe {
        retain_elements(element_tag_from_code(kind as u8), std::slice::from_raw_parts(words, count as usize));
    }
}

/// Take a count of a map's value.
///
/// # Safety
/// `value` must be 0 or a live value of the kind.
#[no_mangle]
pub unsafe extern "C" fn pith_retain_value(value: i64, kind: i64) {
    if value != 0 {
        // SAFETY: forwarded from the caller.
        unsafe { retain_element(element_tag_from_code(kind as u8), value) };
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
        unsafe { release_element(element_tag_from_code(kind as u8), value) };
    }
}

/// Give up a count of each of the `count` values at `words`, in the order of their addresses.
///
/// # Safety
/// As for `pith_value_list`, and `pith_release_value` for each word. This frees the memory.
#[no_mangle]
pub unsafe extern "C" fn pith_release_values(words: *mut i64, count: i64, kind: i64) {
    // SAFETY: forwarded from the caller.
    let words = unsafe { Vec::from_raw_parts(words, count as usize, count as usize) };
    // SAFETY: forwarded from the caller.
    unsafe { release_elements(element_tag_from_code(kind as u8), &in_memory_order(words)) };
}

/// Put handles in memory order, highest first.
///
/// The values of a map can be anywhere in the heap. Releasing them in the map's
/// order visits the heap at random, and it leaves the struct pool's free list in
/// that order too, so whatever the program builds next is scattered as well. The
/// free list hands out the last block it was given, so the highest block goes
/// first and the next structs are laid out upwards.
///
/// This is one counting pass with a bucket for every few handles. Handles that
/// share a bucket are close together and keep the order they came in.
fn in_memory_order(handles: Vec<i64>) -> Vec<i64> {
    let bounds = |(low, high): (i64, i64), &at: &i64| (low.min(at), high.max(at));
    let (low, high) = handles.iter().fold((i64::MAX, i64::MIN), bounds);
    // two at least, so that `shift` stays below the width of the span
    let buckets = (handles.len() / 4).next_power_of_two().max(2);
    let span_bits = u64::BITS - (high.wrapping_sub(low) as u64).leading_zeros();
    let shift = span_bits.saturating_sub(buckets.trailing_zeros());
    let bucket = |at: i64| (high.wrapping_sub(at) as u64 >> shift) as usize;

    let mut next = vec![0usize; buckets];
    for &at in &handles {
        next[bucket(at)] += 1;
    }
    // turn each count into the place of the bucket's first handle
    let mut start = 0;
    for slot in &mut next {
        start += std::mem::replace(slot, start);
    }
    let mut ordered = vec![0; handles.len()];
    for &at in &handles {
        let slot = &mut next[bucket(at)];
        ordered[*slot] = at;
        *slot += 1;
    }
    ordered
}

/// Stop the program because a map doesn't have the key with the text `key`.
///
/// The caller passes the text by value: `fail` skips the caller's frame, so a string
/// that the caller still owned would never be freed.
fn strict_miss(key: String) -> ! {
    let message = format!(
        "map key not found: {key} (use .contains_key first, .get(k) for Optional, or .get_default(k, d) for a fallback)"
    );
    drop(key);
    crate::failure::fail(message)
}

/// Stop the program because a map has no such key.
#[no_mangle]
pub extern "C" fn pith_map_has_no_number(key: i64) {
    strict_miss(key.to_string())
}

/// The same for a number without a sign.
#[no_mangle]
pub extern "C" fn pith_map_has_no_unsigned(key: i64) {
    strict_miss((key as u64).to_string())
}

/// The same for a text.
///
/// # Safety
/// `key` must be null or a string.
#[no_mangle]
pub unsafe extern "C" fn pith_map_has_no_text(key: *const i8) {
    // SAFETY: forwarded from the caller.
    let text = unsafe { crate::ffi_util::with_cstr_bytes(key, |key| format!("{:?}", String::from_utf8_lossy(key))) };
    strict_miss(text.unwrap_or_else(|| "<null>".to_string()))
}

/// The same for Bytes.
///
/// # Safety
/// `count` bytes can be read from `start` on.
#[no_mangle]
pub unsafe extern "C" fn pith_map_has_no_bytes(start: *const u8, count: i64) {
    // SAFETY: forwarded from the caller.
    let key = unsafe { std::slice::from_raw_parts(start, count as usize) };
    strict_miss(format!("bytes{key:?}"))
}

/// Stop the program because a map with struct or enum keys has no such key.
#[no_mangle]
pub extern "C" fn pith_map_has_no_struct_key() {
    strict_miss("<key>".to_string())
}

/// Invoke a compiler-synthesized structural equality function `fn(i64, i64) -> i64`
/// for a struct or payload-carrying enum key stored in `std/runtime/table.pith`.
///
/// # Safety
/// `eq_fn` must be a valid compiled `extern "C" fn(i64, i64) -> i64` matching `a` and `b`.
#[no_mangle]
pub unsafe extern "C" fn pith_call_eq_fn(eq_fn: i64, a: i64, b: i64) -> i64 {
    // SAFETY: Caller passes a compiler-emitted structural equality pointer for this table's key type.
    // panic-guard: calling a compiler-emitted structural equality helper for struct/enum table keys.
    let f: unsafe extern "C" fn(i64, i64) -> i64 = unsafe { std::mem::transmute(eq_fn as usize) };
    // SAFETY: `a` and `b` are live handles of the table's key type.
    unsafe { f(a, b) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// these strings end in one of ahash's built-in keys, which cancels the rest
    /// of the string out of the hash. with those keys all of them hash alike, on
    /// every machine. an attacker sends them as form fields.
    #[test]
    fn strings_built_against_the_default_keys_do_not_collide() {
        let flood: Vec<Vec<u8>> = (0..64u64)
            .map(|n| [&n.to_le_bytes()[..], b"\x89lN\xec\x98\xfa.\x08"].concat())
            .collect();
        let distinct = |hash: &dyn Fn(&[u8]) -> i64| {
            flood.iter().map(|text| hash(text)).collect::<std::collections::HashSet<_>>().len()
        };
        let with_built_in_keys = |text: &[u8]| {
            let mut hasher = ahash::AHasher::default();
            hasher.write(text);
            hasher.finish() as i64
        };
        assert_eq!(distinct(&with_built_in_keys), 1);
        // SAFETY: the text is as long as this says.
        assert_eq!(distinct(&|text| unsafe { pith_hash_text(text.as_ptr(), text.len() as i64) }), flood.len());
    }

    #[test]
    fn handles_are_put_in_memory_order() {
        let scattered = |count: i64, step: i64| (0..count).map(move |i| 0x5555_0000_0000 + (i * 7919) % count * step);
        for (count, step) in [(1, 64), (2, 64), (1024, 48), (5000, 80), (5000, 1 << 30)] {
            let handles: Vec<i64> = scattered(count, step).collect();
            let ordered = in_memory_order(handles.clone());
            let near = step * 16;
            assert!(ordered.windows(2).all(|pair| pair[1] < pair[0] + near), "{count} by {step}");
            let sorted = |mut list: Vec<i64>| {
                list.sort_unstable();
                list
            };
            assert_eq!(sorted(ordered), sorted(handles));
        }
        assert_eq!(in_memory_order(vec![]), []);
        assert_eq!(in_memory_order(vec![4096; 3]), [4096; 3]);
        assert_eq!(in_memory_order(vec![i64::MIN, i64::MAX, 0]), [i64::MAX, 0, i64::MIN]);
    }
}
