//! tasks and threads that wait for a word to change. a mutex, a semaphore and a wait group are
//! each a word that says who may go on, and whoever may not waits here. the methods of the
//! semaphore and the wait group are in Pith, in `std.runtime.sync`.
//!
//! `wait(word, must_wait)` sleeps when the word has a value that says so. whoever changes it
//! to one that doesn't calls `wake_one` or `wake_all` afterwards. the waiter looks at the word
//! under the lock of its queue, and goes on the queue before it lets go of that. the waker
//! takes the lock after its change. so either the waiter finds the new value, or the waker
//! finds the waiter.
//!
//! `wait` returns when there was no need to sleep, or after a wake of this word. another task
//! can have changed the word again by then, so the caller looks at it once more, in a loop. a
//! task that something else wakes, such as a channel it waited for earlier, goes back to sleep
//! in here.
//!
//! a **green task** gives its worker to other tasks while it waits. any other thread sleeps.
//! the lock of a queue is never held while a task sleeps, and never while one is put on a run
//! queue.

use crate::concurrency::green;
use crate::sync::{self, fence, AtomicBool, AtomicUsize, Mutex};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, Ordering};
use std::thread::{self, Thread};

/// who sleeps, and how to wake them.
pub(crate) enum Sleeper {
    Task(usize),
    Thread(Thread),
}

struct Waiter {
    /// the address of the word.
    word: usize,
    /// a flag in the frame of `Queue::wait`, which doesn't return while its waiter is listed.
    woken: *const AtomicBool,
    sleeper: Sleeper,
}

// SAFETY: `woken` points at an atomic that outlives the waiter's place in the queue.
unsafe impl Send for Waiter {}

/// the waiters of some words, with those of one word in the order they came.
#[repr(align(64))]
#[derive(Default)]
pub(crate) struct Queue {
    /// how many are listed, or are about to be. a wake that reads 0 takes no lock.
    waiting: AtomicUsize,
    waiters: Mutex<VecDeque<Waiter>>,
}

impl Queue {
    /// list `sleeper` as the last waiter of `word`, or as the first, if it must wait. then
    /// call `park` until a wake has taken it off the list.
    pub(crate) fn wait(
        &self,
        word: usize,
        sleeper: Sleeper,
        first: bool,
        must_wait: impl FnOnce() -> bool,
        mut park: impl FnMut(),
    ) {
        // pairs with the fence in `take`: a waker that still reads 0 changed the word before
        // `must_wait` reads it
        self.waiting.fetch_add(1, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        let woken = AtomicBool::new(false);
        {
            let mut waiters = sync::lock_sync(&self.waiters);
            if !must_wait() {
                self.waiting.fetch_sub(1, Ordering::Relaxed);
                return;
            }
            let waiter = Waiter { word, woken: &woken, sleeper };
            if first {
                waiters.push_front(waiter);
            } else {
                waiters.push_back(waiter);
            }
        }
        // the wake that sets the flag also ends one `park`, so there is at least one
        loop {
            park();
            if woken.load(Ordering::Acquire) {
                return;
            }
        }
    }

    /// take the first waiter of `word` off the list. the caller wakes it.
    pub(crate) fn take(&self, word: usize) -> Option<Sleeper> {
        fence(Ordering::SeqCst);
        if self.waiting.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let mut waiters = sync::lock_sync(&self.waiters);
        let at = waiters.iter().position(|waiter| waiter.word == word)?;
        let waiter = waiters.remove(at)?;
        self.waiting.fetch_sub(1, Ordering::Relaxed);
        // SAFETY: the waiter was listed until now, so its frame is there. it can return as
        // soon as it sees the flag, and nothing reads the frame after this.
        unsafe { &*waiter.woken }.store(true, Ordering::Release);
        Some(waiter.sleeper)
    }

    /// take all that wait for `word` now, but not one that comes back to wait again meanwhile.
    pub(crate) fn wake_all(&self, word: usize, wake: impl Fn(Sleeper)) {
        fence(Ordering::SeqCst);
        for _ in 0..self.waiting.load(Ordering::Relaxed) {
            match self.take(word) {
                Some(sleeper) => wake(sleeper),
                None => return,
            }
        }
    }
}

#[cfg(not(all(test, loom)))]
fn queue_of(word: usize) -> &'static Queue {
    /// more than the words that a program is likely to wait for at once.
    const QUEUES: usize = 256;
    static TABLE: [Queue; QUEUES] = [const {
        Queue {
            waiting: AtomicUsize::new(0),
            waiters: Mutex::new(VecDeque::new()),
        }
    }; QUEUES];
    // the words are 64 bytes apart or more. the top bits of the product depend on all of the
    // address
    let mixed = (word as u64 >> 6).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    &TABLE[(mixed >> 32) as usize % QUEUES]
}

/// the models have queues of their own.
#[cfg(all(test, loom))]
fn queue_of(_word: usize) -> &'static Queue {
    // panic-guard: only in the build of the loom models, none of which calls this
    unreachable!("a model waits in its own queue")
}

fn address(word: &AtomicI64) -> usize {
    word as *const AtomicI64 as usize
}

/// sleep until a wake of `word`, if `must_wait` says so for its value. `first` puts the
/// caller before the others that wait. something has to keep the word alive for the whole
/// call.
pub(crate) fn wait(word: &AtomicI64, first: bool, must_wait: impl FnOnce(i64) -> bool) {
    let queue = queue_of(address(word));
    let must_wait = || must_wait(word.load(Ordering::Acquire));
    // read once, before the sleep: a task can wake up on another thread
    match green::current_task() {
        Some(id) => {
            let park = || green::park_current(id);
            queue.wait(address(word), Sleeper::Task(id), first, must_wait, park);
        }
        None => {
            let _native = crate::cycle::native_bracket();
            let sleeper = Sleeper::Thread(thread::current());
            queue.wait(address(word), sleeper, first, must_wait, thread::park);
        }
    }
}

impl Sleeper {
    /// `wake_task` is `green::wake`, or `green::wake_in_place` for a waker that has no reason
    /// to work with the task.
    fn wake(self, wake_task: fn(usize)) {
        match self {
            Sleeper::Task(id) => wake_task(id),
            Sleeper::Thread(thread) => thread.unpark(),
        }
    }
}

/// wake the one that has waited longest (see `Sleeper::wake`).
pub(crate) fn wake_one(word: &AtomicI64, wake_task: fn(usize)) {
    if let Some(sleeper) = queue_of(address(word)).take(address(word)) {
        sleeper.wake(wake_task);
    }
}

/// wake all that wait.
pub(crate) fn wake_all(word: &AtomicI64) {
    queue_of(address(word)).wake_all(address(word), |sleeper| sleeper.wake(green::wake));
}
