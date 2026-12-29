//! The types behind `crate::sync` for the files of the runtime that this library compiles.
//!
//! `PITH_LOOM_WRONG_ORDER` changes one order in these files, such as `atomics.rs:22 Acquire
//! Relaxed` for the file, the line, the order there and the one to use.

use loom::sync::atomic::AtomicI64 as LoomI64;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::panic::Location;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::OnceLock;

/// How many words a model can use.
const WORDS: usize = 32;

/// A word of the program, as loom has it. Loom wants its words made before the threads start,
/// and which addresses the program uses is known only later. So each starts at 0, and counts
/// from what the memory held.
struct Word {
    change: LoomI64,
    start: Cell<i64>,
}

/// The words of the order that is running. All of loom's threads run on one thread of the
/// system, so they share it.
struct Words {
    unused: Vec<Rc<Word>>,
    by_address: HashMap<usize, Rc<Word>>,
}

std::thread_local! {
    static WORDS_IN_USE: RefCell<Option<Words>> = const { RefCell::new(None) };
}

/// Start an order, in which the program's words are loom's.
pub fn begin_order() {
    let unused = || Rc::new(Word { change: LoomI64::new(0), start: Cell::new(0) });
    let words = Words { unused: (0..WORDS).map(|_| unused()).collect(), by_address: HashMap::new() };
    WORDS_IN_USE.set(Some(words));
}

pub fn end_order() {
    WORDS_IN_USE.set(None);
}

/// A word in the memory of the program, with the operations of std's type. During a check
/// they use loom's word for this address, and the memory stays as it is.
#[repr(transparent)]
pub struct AtomicI64(Cell<i64>);

impl AtomicI64 {
    #[cfg(test)]
    pub fn new(value: i64) -> Self {
        Self(Cell::new(value))
    }

    fn in_loom(&self) -> Option<Rc<Word>> {
        WORDS_IN_USE.with_borrow_mut(|words| {
            let Words { unused, by_address } = words.as_mut()?;
            let word = by_address.entry(self.0.as_ptr() as usize).or_insert_with(|| {
                let word = unused.pop().expect("a model with more words than WORDS");
                word.start.set(self.0.get());
                word
            });
            Some(word.clone())
        })
    }

    #[track_caller]
    pub fn load(&self, order: Ordering) -> i64 {
        let order = order_here(order);
        match self.in_loom() {
            Some(word) => word.change.load(order).wrapping_add(word.start.get()),
            None => self.0.get(),
        }
    }

    #[track_caller]
    pub fn store(&self, value: i64, order: Ordering) {
        let order = order_here(order);
        match self.in_loom() {
            Some(word) => word.change.store(value.wrapping_sub(word.start.get()), order),
            None => self.0.set(value),
        }
    }

    #[track_caller]
    pub fn compare_exchange(&self, old: i64, new: i64, success: Ordering, failure: Ordering) -> Result<i64, i64> {
        let (success, failure) = (order_here(success), order_here(failure));
        let Some(word) = self.in_loom() else {
            let seen = self.0.get();
            if seen != old {
                return Err(seen);
            }
            self.0.set(new);
            return Ok(seen);
        };
        let start = word.start.get();
        word.change
            .compare_exchange(old.wrapping_sub(start), new.wrapping_sub(start), success, failure)
            .map(|seen| seen.wrapping_add(start))
            .map_err(|seen| seen.wrapping_add(start))
    }

    #[track_caller]
    pub fn fetch_add(&self, delta: i64, order: Ordering) -> i64 {
        let order = order_here(order);
        match self.in_loom() {
            Some(word) => word.change.fetch_add(delta, order).wrapping_add(word.start.get()),
            None => self.0.replace(self.0.get().wrapping_add(delta)),
        }
    }
}

#[track_caller]
pub fn fence(order: Ordering) {
    if WORDS_IN_USE.with_borrow(Option::is_some) {
        loom::sync::atomic::fence(order_here(order));
    }
}

struct WrongOrder {
    file: String,
    line: u32,
    order: Ordering,
    instead: Ordering,
}

/// The order that an operation has, unless `PITH_LOOM_WRONG_ORDER` is about its place.
#[track_caller]
fn order_here(order: Ordering) -> Ordering {
    static WRONG: OnceLock<Option<WrongOrder>> = OnceLock::new();
    let place = Location::caller();
    match WRONG.get_or_init(wrong_order) {
        Some(wrong) if wrong.line == place.line() && wrong.order == order && place.file().ends_with(&wrong.file) => {
            wrong.instead
        }
        _ => order,
    }
}

fn wrong_order() -> Option<WrongOrder> {
    let text = std::env::var("PITH_LOOM_WRONG_ORDER").ok()?;
    let parsed = || {
        let mut words = text.split(' ');
        let (file, line) = words.next()?.split_once(':')?;
        let (file, line) = (format!("/{file}"), line.parse().ok()?);
        Some(WrongOrder { file, line, order: order_named(words.next()?)?, instead: order_named(words.next()?)? })
    };
    Some(parsed().unwrap_or_else(|| panic!("PITH_LOOM_WRONG_ORDER can't be {text}")))
}

fn order_named(name: &str) -> Option<Ordering> {
    use Ordering::*;
    [Relaxed, Acquire, Release, AcqRel, SeqCst].into_iter().find(|order| format!("{order:?}") == name)
}
