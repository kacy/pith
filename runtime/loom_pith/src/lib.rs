//! Loom's memory model behind the atomic operations of Pith code.
//!
//! A module of the standard library that shares words between tasks uses the operations in
//! `runtime/src/atomics.rs`. `tests/models.rs` builds such a module with the names of these
//! operations changed to the ones here, together with a model from `models/`. The model
//! gives `pith_loom_check` up to three functions, which run side by side in every order that
//! the memory model allows. `make loom-check` does all of this.
//!
//! The operations here are those of the runtime. This library compiles the same file, and the
//! one that reads the state of a handle before a wait, with the types in `sync.rs`. What lets
//! a task sleep, wakes it or locks a word has a stand-in in `scheduler.rs`.
//!
//! # To add a model
//!
//! 1. Write `models/NAME.pith`. It calls `check` in `models/loom_check.pith` with functions
//!    that use the module itself, never a copy of it, and with one that says after each order
//!    whether the result is right.
//! 2. Add it to `tests/models.rs`, with wrong versions of the module. Each is an edit of its
//!    source that one of the checks has to find. A check that finds nothing is no use, and
//!    this is how one knows. Take away each order and each step that the module depends on.
//!    The wrong orders in the files of the runtime need no build: see `sync.rs`.
//!
//! # What a model can't see
//!
//! - Only words that go through the atomic operations are in the model. A value in plain
//!   memory looks right in every order. A module that hands such a value to another task has to
//!   use the relaxed operations for it.
//! - A word has the value that its memory had before the check. Fresh memory from `calloc` is
//!   zero for everyone, so a model can't tell that its address was given away too early.
//!   Memory that is freed and allocated again during one order keeps the words it had.
//! - The two files of the runtime are all of it that a model runs. A model of files stands in
//!   for the reactor with words of its own. And no check needs the `Acquire` in `fdio/state.rs`,
//!   because a wait that ends reads nothing that the close wrote.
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
//! - A task that sleeps for ever is a deadlock for loom, and a loop without an end is too long
//!   for it. Both are errors of the check, like a wrong result.
#![cfg(loom)]

#[path = "../../src/atomics.rs"]
mod atomics;
mod scheduler;
#[path = "../../src/fdio/state.rs"]
#[allow(dead_code)]
mod state;
mod sync;

use state::HandleState;
use std::sync::atomic::Ordering::*;
use std::sync::Arc;
use sync::AtomicI64;

/// Gives a function another name for the linker, the one that `tests/models.rs` puts in the
/// calls of Pith code. The program has the runtime's functions under their own names.
macro_rules! name_for_pith {
    ($($name:ident = $function:path, ($($argument:ident: $type:ty),*) $(-> $result:ty)?;)*) => {$(
        /// # Safety
        /// As for the function of the runtime.
        #[no_mangle]
        pub unsafe extern "C" fn $name($($argument: $type),*) $(-> $result)? {
            $function($($argument),*)
        }
    )*};
}

name_for_pith! {
    pith_loom_load = atomics::pith_atomic_load, (word: *const AtomicI64) -> i64;
    pith_loom_load_relaxed = atomics::pith_atomic_load_relaxed, (word: *const AtomicI64) -> i64;
    pith_loom_store = atomics::pith_atomic_store, (word: *const AtomicI64, value: i64);
    pith_loom_store_relaxed = atomics::pith_atomic_store_relaxed, (word: *const AtomicI64, value: i64);
    pith_loom_compare_set = atomics::pith_atomic_compare_set, (word: *const AtomicI64, old: i64, new: i64) -> i64;
    pith_loom_add = atomics::pith_atomic_add, (word: *const AtomicI64, delta: i64) -> i64;
    pith_loom_fence = atomics::pith_atomic_fence, ();
}

/// Whether a wait may go on, which the runtime asks once it has noted where it waits. `state`
/// is the state of a handle.
///
/// # Safety
/// It must be the address of a word.
#[no_mangle]
pub unsafe extern "C" fn pith_loom_may_wait(state: *const AtomicI64) -> i64 {
    // SAFETY: the caller's, as above.
    HandleState(unsafe { &*state }).is_active().into()
}

/// Add to a word that the model itself counts with, which no wrong order of the runtime
/// changes.
///
/// # Safety
/// `word` must be the address of a word.
#[no_mangle]
pub unsafe extern "C" fn pith_loom_note(word: *const AtomicI64, count: i64) {
    // SAFETY: the caller's, as above.
    unsafe { (*word).fetch_add(count, AcqRel) };
}

/// Read such a word.
///
/// # Safety
/// `word` must be the address of a word.
#[no_mangle]
pub unsafe extern "C" fn pith_loom_noted(word: *const AtomicI64) -> i64 {
    // SAFETY: the caller's, as above.
    unsafe { (*word).load(Acquire) }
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
/// many orders there are.
#[no_mangle]
pub extern "C" fn pith_loom_check(first: i64, second: i64, third: i64, is_right: i64) -> i64 {
    check([first, second], third, is_right, 3)
}

/// The same for four functions. That is too much for loom unless a thread can lose its turn
/// only once before it has to wait.
#[no_mangle]
pub extern "C" fn pith_loom_check_four(first: i64, second: i64, third: i64, fourth: i64, is_right: i64) -> i64 {
    check([first, second, third], fourth, is_right, 1)
}

/// `last` runs on the thread that starts the others. An error ends the program, because a
/// panic can't pass through Pith code.
fn check<const OTHERS: usize>(others: [i64; OTHERS], last: i64, is_right: i64, preemptions: usize) -> i64 {
    std::panic::set_hook(Box::new(|error| {
        // loom's own use of a panic, to end a thread that is left over, has no text
        if error.payload_as_str().is_some() {
            eprintln!("{error}");
            std::process::exit(1);
        }
    }));
    let orders = Arc::new(std::sync::atomic::AtomicI64::new(0));
    let count = Arc::clone(&orders);
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = builder.preemption_bound.or(Some(preemptions));
    builder.check(move || {
        sync::begin_order();
        let others = others.map(|body| loom::thread::spawn(move || call(body)));
        call(last);
        for other in others {
            other.join().expect("a panic can't get here");
        }
        assert!(call(is_right) != 0, "the result is wrong");
        count.fetch_add(1, Relaxed);
        sync::end_order();
        scheduler::end_order();
    });
    orders.load(Relaxed)
}

/// Does nothing. A model calls it in a block for this library, so that the linker adds it.
#[no_mangle]
pub extern "C" fn loom_link() {}
