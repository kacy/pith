//! Atomic operations on 64-bit words in raw memory, for the modules of the standard library
//! that share such words between tasks (`std/runtime/handle_table.pith`).
//!
//! There is no operation with an order of `SeqCst`. A side that writes one word and then
//! reads another, which the other side writes, needs `pith_atomic_fence` in between. Loom
//! can check a fence, but it takes a `SeqCst` load or store for a weaker one
//! (`runtime/loom_pith`). Its models use this file, with loom's words, and there the functions
//! have other names for the linker.
//!
//! # Safety
//! Each `word` must be the address of 8 bytes that stay allocated, at a multiple of 8. While
//! tasks share the word, they must use it through these functions only.

use crate::sync::{fence, AtomicI64};
use std::sync::atomic::Ordering;

/// Read a word, and see everything that was written before the `pith_atomic_store`,
/// `pith_atomic_compare_set` or `pith_atomic_add` that wrote it.
#[cfg_attr(not(loom), no_mangle)]
pub unsafe extern "C" fn pith_atomic_load(word: *const AtomicI64) -> i64 {
    // SAFETY: the caller's, as above.
    unsafe { (*word).load(Ordering::Acquire) }
}

/// Read a word, and nothing else.
#[cfg_attr(not(loom), no_mangle)]
pub unsafe extern "C" fn pith_atomic_load_relaxed(word: *const AtomicI64) -> i64 {
    // SAFETY: the caller's, as above.
    unsafe { (*word).load(Ordering::Relaxed) }
}

/// Write a word, for a `pith_atomic_load` to see with everything that was written before.
#[cfg_attr(not(loom), no_mangle)]
pub unsafe extern "C" fn pith_atomic_store(word: *const AtomicI64, value: i64) {
    // SAFETY: the caller's, as above.
    unsafe { (*word).store(value, Ordering::Release) }
}

/// Write a word, and nothing else.
#[cfg_attr(not(loom), no_mangle)]
pub unsafe extern "C" fn pith_atomic_store_relaxed(word: *const AtomicI64, value: i64) {
    // SAFETY: the caller's, as above.
    unsafe { (*word).store(value, Ordering::Relaxed) }
}

/// Write `new` if the word is `old`. Returns what the word was, which is `old` when it was
/// written. This is a load and a store as above.
#[cfg_attr(not(loom), no_mangle)]
pub unsafe extern "C" fn pith_atomic_compare_set(word: *const AtomicI64, old: i64, new: i64) -> i64 {
    // SAFETY: the caller's, as above.
    unsafe { (*word).compare_exchange(old, new, Ordering::AcqRel, Ordering::Acquire) }
        .unwrap_or_else(|seen| seen)
}

/// Add to a word, which wraps. Returns what the word was. This is a load and a store as above.
#[cfg_attr(not(loom), no_mangle)]
pub unsafe extern "C" fn pith_atomic_add(word: *const AtomicI64, delta: i64) -> i64 {
    // SAFETY: the caller's, as above.
    unsafe { (*word).fetch_add(delta, Ordering::AcqRel) }
}

/// When two sides each write a word, call this and read the word of the other, at least one
/// of them sees what the other wrote.
#[cfg_attr(not(loom), no_mangle)]
pub extern "C" fn pith_atomic_fence() {
    fence(Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_operation_returns_what_the_word_was() {
        let word = AtomicI64::new(5);
        // SAFETY: the word outlives the calls.
        unsafe {
            assert_eq!(pith_atomic_add(&word, i64::MAX), 5);
            assert_eq!(pith_atomic_load(&word), i64::MIN + 4);
            pith_atomic_store(&word, 1);
            assert_eq!(pith_atomic_compare_set(&word, 2, 3), 1);
            assert_eq!(pith_atomic_compare_set(&word, 1, 3), 1);
            assert_eq!(pith_atomic_load_relaxed(&word), 3);
            pith_atomic_store_relaxed(&word, 4);
            pith_atomic_fence();
            assert_eq!(pith_atomic_load(&word), 4);
        }
    }
}
