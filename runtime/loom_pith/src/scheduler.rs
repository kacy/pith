//! Stand-ins for the functions of the runtime that let a task wait: a lock, a sleep, a wake
//! and the time. Those of the runtime have models of their own in `runtime/src/loom_models`.

use crate::sync::AtomicI64;
use loom::thread::{self, Thread};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::Ordering::*;

#[derive(Default)]
struct Scheduler {
    /// The threads that wait for a lock.
    locked_out: Vec<Thread>,
    /// The threads that have asked for words to sleep with, and these.
    sleepers: Vec<(Thread, Rc<[Cell<i64>; 8]>)>,
    /// How often somebody asked what time it is.
    looks_at_the_clock: i64,
}

std::thread_local! {
    /// All of loom's threads run on one thread of the system, so they share it.
    static SCHEDULER: RefCell<Scheduler> = RefCell::default();
}

/// Forget the threads of an order that is over.
pub fn end_order() {
    SCHEDULER.take();
}

/// `pith_word_lock`.
///
/// # Safety
/// `word` must be the address of a word.
#[no_mangle]
pub unsafe extern "C" fn pith_loom_word_lock(word: *const AtomicI64) {
    // SAFETY: the caller's, as above.
    let word = unsafe { &*word };
    while word.compare_exchange(0, 1, Acquire, Relaxed).is_err() {
        // no other thread runs between these two
        SCHEDULER.with_borrow_mut(|scheduler| scheduler.locked_out.push(thread::current()));
        thread::park();
    }
}

/// `pith_word_unlock`.
///
/// # Safety
/// `word` must be the address of a word.
#[no_mangle]
pub unsafe extern "C" fn pith_loom_word_unlock(word: *const AtomicI64) {
    // SAFETY: the caller's, as above.
    unsafe { (*word).store(0, Release) };
    for waiter in SCHEDULER.with_borrow_mut(|scheduler| std::mem::take(&mut scheduler.locked_out)) {
        waiter.unpark();
    }
}

/// `pith_sleeper`. An id is odd, as a task's is, and counts the threads.
#[no_mangle]
pub extern "C" fn pith_loom_sleeper() -> *const Cell<i64> {
    let this = thread::current();
    SCHEDULER.with_borrow_mut(|Scheduler { sleepers, .. }| {
        let at = sleepers.iter().position(|(thread, _)| thread.id() == this.id()).unwrap_or_else(|| {
            sleepers.push((this, Rc::default()));
            sleepers.len() - 1
        });
        let words = &sleepers[at].1;
        words[1].set(at as i64 * 2 + 1);
        words.as_ptr()
    })
}

/// `pith_sleep_while_zero`. When there is a limit, the time is up at once, or as soon as the
/// other threads have done something. A sleep that nobody ends is a deadlock for loom.
///
/// # Safety
/// `word` must be the address of a word.
#[no_mangle]
pub unsafe extern "C" fn pith_loom_sleep_while_zero(word: *const AtomicI64, end: i64) {
    // SAFETY: the caller's, as above.
    while unsafe { (*word).load(Acquire) } == 0 && end == i64::MAX {
        thread::park();
    }
}

/// `pith_wake`.
#[no_mangle]
pub extern "C" fn pith_loom_wake(id: i64) {
    SCHEDULER.with_borrow(|scheduler| scheduler.sleepers[id as usize / 2].0.clone()).unpark();
}

/// `pith_pause`.
#[no_mangle]
pub extern "C" fn pith_loom_pause() {
    thread::yield_now();
}

/// `pith_time_nanos`, where every limit is over by the second look at the clock.
#[no_mangle]
pub extern "C" fn pith_loom_time_nanos() -> i64 {
    SCHEDULER.with_borrow_mut(|scheduler| {
        scheduler.looks_at_the_clock += 1;
        if scheduler.looks_at_the_clock == 1 { 0 } else { 1 << 62 }
    })
}
