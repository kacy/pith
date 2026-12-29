//! Loom's memory model behind the atomic operations of Pith code.
//!
//! A module of the standard library that shares words between tasks uses the operations in
//! `runtime/src/atomics.rs`. `tests/models.rs` builds such a module with the names of these
//! operations changed to the ones here, together with a model from `models/`. The model
//! gives `pith_loom_check` up to three functions, which run side by side in every order that
//! the memory model allows. `make loom-check` does all of this.
//!
//! # To add a model
//!
//! 1. Write `models/NAME.pith`. It calls the functions of the module itself, never a copy of
//!    them, and says after each order whether the result is right.
//! 2. Add it to `tests/models.rs`, with wrong versions of the module. Each is an edit of its
//!    source that one of the checks has to find. A check that finds nothing is no use, and
//!    this is how one knows. Take away each order and each step that the module depends on.
//!
//! # What a model can't see
//!
//! - Only words that go through the atomic operations are in the model. A value in plain
//!   memory looks right in every order. A module that hands such a value to another task has to
//!   use the relaxed operations for it, which cost no more once they are inline.
//! - A word has the value that its memory had before the check. Fresh memory from `calloc` is
//!   zero for everyone, so a model can't tell that its address was given away too early.
//!   Memory that is freed and allocated again during one order keeps the words it had.
//! - Loom takes `SeqCst` on a load, a store or an exchange for `AcqRel`, and reports errors
//!   that can't happen. It does know a `SeqCst` fence, which is why there is no `SeqCst`
//!   operation to call.
//! - Loom doesn't try load buffering, where two threads each see a write that the other makes
//!   later. So it can miss an error on ARM that needs this. Tests on ARM Linux and the
//!   thread sanitizer stay necessary. The sanitizer doesn't know fences.
//! - With three functions, loom switches between threads at most three times where it doesn't
//!   have to. `LOOM_MAX_PREEMPTIONS` changes that.
//!
//! # Rules for a model
//!
//! - A loop that waits for another thread never ends for loom. A loop around `compare_set`
//!   is fine, because each round needs a change by somebody else.
//! - A function captures numbers only. The compiler's passes don't know that
//!   `pith_loom_check` calls it.
//! - An error inside loom, such as a deadlock, ends the program with loom's message, because
//!   a panic can't pass through Pith code.
#![cfg(loom)]

use loom::sync::atomic::{fence, AtomicI64, Ordering::*};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

/// How many words a model can use.
const WORDS: usize = 32;

/// A word of the program, as loom has it. Loom wants its words made before the threads start,
/// and which addresses the program uses is known only later. So each starts at 0, and counts
/// from what the memory held.
struct Word {
    change: AtomicI64,
    start: Cell<i64>,
}

/// The words of the order that is running. All of loom's threads run on one thread of the
/// system, so they share it.
#[derive(Default)]
struct Words {
    unused: Vec<Rc<Word>>,
    by_address: HashMap<i64, Rc<Word>>,
}

std::thread_local! {
    static WORDS_IN_USE: RefCell<Option<Words>> = const { RefCell::new(None) };
}

/// The word at an address, or none outside of a check, where the memory itself is used.
fn word_at(address: i64) -> Option<Rc<Word>> {
    WORDS_IN_USE.with_borrow_mut(|words| {
        let Words { unused, by_address } = words.as_mut()?;
        let word = by_address.entry(address).or_insert_with(|| {
            let word = unused.pop().expect("a model with more words than WORDS");
            // SAFETY: as in the runtime, this is the address of a word. No check writes to it.
            word.start.set(unsafe { *(address as *const i64) });
            word
        });
        Some(word.clone())
    })
}

fn load(address: i64, order: std::sync::atomic::Ordering) -> i64 {
    match word_at(address) {
        Some(word) => word.change.load(order).wrapping_add(word.start.get()),
        // SAFETY: as in the runtime, this is the address of a word.
        None => unsafe { *(address as *const i64) },
    }
}

fn store(address: i64, value: i64, order: std::sync::atomic::Ordering) {
    match word_at(address) {
        Some(word) => word.change.store(value.wrapping_sub(word.start.get()), order),
        // SAFETY: as in the runtime, this is the address of a word.
        None => unsafe { *(address as *mut i64) = value },
    }
}

#[no_mangle]
pub extern "C" fn pith_loom_load(word: i64) -> i64 {
    load(word, Acquire)
}

#[no_mangle]
pub extern "C" fn pith_loom_load_relaxed(word: i64) -> i64 {
    load(word, Relaxed)
}

#[no_mangle]
pub extern "C" fn pith_loom_store(word: i64, value: i64) {
    store(word, value, Release);
}

#[no_mangle]
pub extern "C" fn pith_loom_store_relaxed(word: i64, value: i64) {
    store(word, value, Relaxed);
}

#[no_mangle]
pub extern "C" fn pith_loom_compare_set(address: i64, old: i64, new: i64) -> i64 {
    let Some(word) = word_at(address) else {
        let seen = load(address, Relaxed);
        if seen == old {
            store(address, new, Relaxed);
        }
        return seen;
    };
    let start = word.start.get();
    let (old, new) = (old.wrapping_sub(start), new.wrapping_sub(start));
    let seen = word.change.compare_exchange(old, new, AcqRel, Acquire);
    seen.unwrap_or_else(|seen| seen).wrapping_add(start)
}

#[no_mangle]
pub extern "C" fn pith_loom_add(address: i64, delta: i64) -> i64 {
    let Some(word) = word_at(address) else {
        let seen = load(address, Relaxed);
        store(address, seen.wrapping_add(delta), Relaxed);
        return seen;
    };
    word.change.fetch_add(delta, AcqRel).wrapping_add(word.start.get())
}

#[no_mangle]
pub extern "C" fn pith_loom_fence() {
    if WORDS_IN_USE.with_borrow(Option::is_some) {
        fence(SeqCst);
    }
}

/// Call a Pith function by its closure, whose second word is the address of the code.
fn call(closure: i64) -> i64 {
    // SAFETY: the compiler checked that the model passes functions with no parameter.
    unsafe {
        let code = *((closure + 8) as *const usize);
        std::mem::transmute::<usize, extern "C" fn(i64) -> i64>(code)(closure)
    }
}

/// Run three functions side by side in every order, and `is_right` after each. Returns how
/// many orders there are, or, as a negative number, how many went wrong.
#[no_mangle]
pub extern "C" fn pith_loom_check(first: i64, second: i64, third: i64, is_right: i64) -> i64 {
    let counts = Arc::new((std::sync::atomic::AtomicI64::new(0), std::sync::atomic::AtomicI64::new(0)));
    let result = Arc::clone(&counts);
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = builder.preemption_bound.or(Some(3));
    builder.check(move || {
        let unused = || Rc::new(Word { change: AtomicI64::new(0), start: Cell::new(0) });
        let words = Words { unused: (0..WORDS).map(|_| unused()).collect(), ..Words::default() };
        WORDS_IN_USE.set(Some(words));
        let others = [first, second].map(|body| loom::thread::spawn(move || call(body)));
        call(third);
        for other in others {
            other.join().expect("a panic can't get here");
        }
        let (orders, wrong) = &*counts;
        orders.fetch_add(1, Relaxed);
        wrong.fetch_add(i64::from(call(is_right) == 0), Relaxed);
        WORDS_IN_USE.set(None);
    });
    match result.1.load(Relaxed) {
        0 => result.0.load(Relaxed),
        wrong => -wrong,
    }
}

/// Does nothing. A model calls it in a block for this library, so that the linker adds it.
#[no_mangle]
pub extern "C" fn loom_link() {}
