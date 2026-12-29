//! the mutex, the semaphore and the wait group on the runtime's own queue
//! (`parking::Queue`): a waiter registers under the lock of the queue, looks at
//! the value again, and parks, and the other side changes the value, takes the
//! waiter off the list and wakes it. a lost wake leaves a task parked forever,
//! which loom reports as a deadlock.
//!
//! the methods are mirrors, step for step, of the ones in
//! `std/runtime/sync.pith` and `concurrency/mutex.rs`, with the waiters as
//! `green_word::Task`s. the real ones reach the scheduler through
//! `green::wake` and the task registry, which loom cannot run.

use super::green_word::Task;
use crate::concurrency::parking::{Queue, Sleeper};
use loom::cell::UnsafeCell;
use loom::sync::atomic::{AtomicI64, Ordering};
use loom::sync::Arc;
use loom::thread;

const FREE: i64 = 0;
const LOCKED: i64 = 1;
const CONTENDED: i64 = 2;

/// a cell that tasks wait for.
struct Cell<const N: usize> {
    value: AtomicI64,
    queue: Queue,
    tasks: [Task; N],
}

/// the only word in the queue of a cell.
const WORD: usize = 0;

impl<const N: usize> Cell<N> {
    /// shared through a std `Arc`, whose count is no part of the model: loom's can't be dropped
    /// after a deadlock.
    fn new(value: i64) -> std::sync::Arc<Cell<N>> {
        std::sync::Arc::new(Cell {
            value: AtomicI64::new(value),
            queue: Queue::default(),
            tasks: std::array::from_fn(|_| Task::running()),
        })
    }

    fn load(&self) -> i64 {
        self.value.load(Ordering::Acquire)
    }

    fn compare_set(&self, expected: i64, new: i64) -> bool {
        self.value
            .compare_exchange(expected, new, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    fn wait(&self, id: usize, first: bool, must_wait: impl FnOnce() -> bool) {
        let park = || self.tasks[id].park();
        self.queue.wait(WORD, Sleeper::Task(id), first, must_wait, park);
    }

    fn wake_one(&self) {
        if let Some(sleeper) = self.queue.take(WORD) {
            self.wake(sleeper);
        }
    }

    fn wake(&self, sleeper: Sleeper) {
        let Sleeper::Task(id) = sleeper else {
            unreachable!("only tasks wait in a model");
        };
        self.tasks[id].wake();
    }

    fn acquire(&self, id: usize) {
        loop {
            let seen = self.load();
            if seen > 0 {
                if self.compare_set(seen, seen - 1) {
                    return;
                }
            } else {
                self.wait(id, false, || self.load() == 0);
            }
        }
    }

    fn release(&self, limit: i64) {
        loop {
            let seen = self.load();
            if seen >= limit {
                return;
            }
            if self.compare_set(seen, seen + 1) {
                self.wake_one();
                return;
            }
        }
    }

    fn done(&self) {
        loop {
            let seen = self.load();
            if self.compare_set(seen, seen - 1) {
                if seen == 1 {
                    self.queue.wake_all(WORD, |sleeper| self.wake(sleeper));
                }
                return;
            }
        }
    }

    fn wait_for_all(&self, id: usize) {
        while self.load() > 0 {
            self.wait(id, false, || self.load() != 0);
        }
    }

    /// the spin is one more look at the value, as `taken`, which is all it can change here.
    fn lock(&self, id: usize) {
        if self.compare_set(FREE, LOCKED) {
            return;
        }
        let mut taken = LOCKED;
        loop {
            if self.compare_set(FREE, taken) {
                return;
            }
            if self.value.swap(CONTENDED, Ordering::Acquire) == FREE {
                return;
            }
            self.wait(id, taken == CONTENDED, || self.load() == CONTENDED);
            taken = CONTENDED;
        }
    }

    fn unlock(&self) {
        if !self.compare_set(LOCKED, FREE) && self.compare_set(CONTENDED, FREE) {
            self.wake_one();
        }
    }
}

/// `N` tasks add to what one mutex guards, `rounds` times each.
fn tasks_that_lock<const N: usize>(rounds: u32) {
    let mutex = Cell::<N>::new(FREE);
    let guarded = Arc::new(UnsafeCell::new(0));
    let add = |id: usize| {
        let (mutex, guarded) = (mutex.clone(), guarded.clone());
        move || {
            for _ in 0..rounds {
                mutex.lock(id);
                // SAFETY: only the task with the lock is here.
                guarded.with_mut(|n| unsafe { *n += 1 });
                mutex.unlock();
            }
        }
    };
    let others: Vec<_> = (1..N).map(|id| thread::spawn(add(id))).collect();
    add(0)();
    for other in others {
        other.join().unwrap();
    }
    // SAFETY: the others are done.
    assert_eq!(guarded.with(|n| unsafe { *n }), N as u32 * rounds);
}

#[test]
fn loom_mutex_two_tasks() {
    loom::model(|| tasks_that_lock::<2>(1));
}

#[test]
fn loom_mutex_two_tasks_that_come_back() {
    super::model_bounded(|| tasks_that_lock::<2>(2));
}

#[test]
fn loom_mutex_three_tasks() {
    super::model_bounded(|| tasks_that_lock::<3>(1));
}

#[test]
fn loom_semaphore_release_wakes_each_waiter() {
    super::model_bounded(|| {
        let sem = Cell::<2>::new(0);
        let (second, releaser) = (sem.clone(), sem.clone());
        let t = thread::spawn(move || second.acquire(1));
        let r = thread::spawn(move || {
            releaser.release(2);
            releaser.release(2);
        });
        sem.acquire(0);
        t.join().unwrap();
        r.join().unwrap();
        assert_eq!(sem.load(), 0);
    });
}

/// the permit goes round: each task gives back the one that it took, and that is what the next
/// one waits for. at most one of them has it.
#[test]
fn loom_semaphore_hands_one_permit_round() {
    super::model_bounded(|| {
        let sem = Cell::<3>::new(1);
        let inside = Arc::new(UnsafeCell::new(0));
        let others: Vec<_> = (1..3)
            .map(|id| {
                let (sem, inside) = (sem.clone(), inside.clone());
                thread::spawn(move || {
                    sem.acquire(id);
                    // SAFETY: only the task with the permit is here.
                    inside.with_mut(|n| unsafe { *n += 1 });
                    sem.release(1);
                })
            })
            .collect();
        sem.acquire(0);
        // SAFETY: as above.
        inside.with_mut(|n| unsafe { *n += 1 });
        sem.release(1);
        for other in others {
            other.join().unwrap();
        }
        assert_eq!(sem.load(), 1);
        // SAFETY: the others are done.
        assert_eq!(inside.with(|n| unsafe { *n }), 3);
    });
}

/// a waiter that doesn't look at the word again once it holds the lock of the queue can miss a
/// change, and the wake that came with it.
#[test]
#[should_panic(expected = "deadlock")]
fn loom_wait_without_a_second_look_loses_a_wake() {
    loom::model(|| {
        let sem = Cell::<1>::new(0);
        let releaser = sem.clone();
        let r = thread::spawn(move || releaser.release(1));
        if sem.load() == 0 {
            sem.wait(0, false, || true);
        }
        r.join().unwrap();
    });
}

#[test]
fn loom_waitgroup_last_done_wakes_every_waiter() {
    super::model_bounded(|| {
        let group = Cell::<2>::new(2);
        let (a, b, second) = (group.clone(), group.clone(), group.clone());
        let others = [
            thread::spawn(move || a.done()),
            thread::spawn(move || b.done()),
            thread::spawn(move || second.wait_for_all(1)),
        ];
        group.wait_for_all(0);
        for other in others {
            other.join().unwrap();
        }
    });
}
