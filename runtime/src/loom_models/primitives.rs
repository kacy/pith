//! the green arms of the mutex, the semaphore and the wait group: each
//! registers its task under a lock, re-checks, and parks, and the other side
//! drains the list and wakes. a lost wake leaves a task parked forever, which
//! loom reports as a deadlock.
//!
//! mirrors of `pith_mutex_lock`/`pith_mutex_unlock` (`lock_green`),
//! `pith_semaphore_acquire`/`pith_semaphore_release` and
//! `pith_waitgroup_wait`/`pith_waitgroup_done`, step for step, with the
//! waiters as `green_word::Task`s. the real types reach the scheduler through
//! `green::wake` and the handle registry, which loom cannot run.

use super::green_word::Task;
use crate::concurrency::parking::{Queue, Sleeper};
use loom::cell::UnsafeCell;
use loom::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use loom::sync::{Arc, Mutex};
use loom::thread;
use std::collections::VecDeque;

const LOCKED: u32 = 1;
const HAS_WAITERS: u32 = 2;

struct PithMutex<const N: usize> {
    state: AtomicU32,
    green_waiters: Mutex<VecDeque<usize>>,
    tasks: [Task; N],
    /// what the lock protects.
    guarded: UnsafeCell<u32>,
}

impl<const N: usize> PithMutex<N> {
    fn lock_green(&self, id: usize) {
        let mut woken = false;
        loop {
            let s = self.state.load(Ordering::Relaxed);
            if s & LOCKED == 0
                && self
                    .state
                    .compare_exchange(s, s | LOCKED, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
            {
                return;
            }
            let mut waiters = self.green_waiters.lock().unwrap();
            loop {
                let s = self.state.load(Ordering::Acquire);
                if s & LOCKED == 0 {
                    if let Some(pos) = waiters.iter().position(|&w| w == id) {
                        waiters.remove(pos);
                    }
                    let next_state = if waiters.is_empty() {
                        LOCKED
                    } else {
                        LOCKED | HAS_WAITERS
                    };
                    if self
                        .state
                        .compare_exchange_weak(s, next_state, Ordering::Acquire, Ordering::Relaxed)
                        .is_ok()
                    {
                        return;
                    }
                    continue;
                }
                if s == LOCKED
                    && self
                        .state
                        .compare_exchange(
                            LOCKED,
                            LOCKED | HAS_WAITERS,
                            Ordering::Acquire,
                            Ordering::Relaxed,
                        )
                        .is_err()
                {
                    continue;
                }
                break;
            }
            if !waiters.contains(&id) {
                if woken {
                    waiters.push_front(id);
                } else {
                    waiters.push_back(id);
                }
            }
            drop(waiters);
            self.tasks[id].park();
            woken = true;
        }
    }

    fn lock_os(&self) {
        loop {
            let s = self.state.load(Ordering::Relaxed);
            if s & LOCKED == 0
                && self
                    .state
                    .compare_exchange_weak(s, s | LOCKED, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
            {
                return;
            }
            thread::yield_now();
        }
    }

    fn unlock(&self) {
        if self
            .state
            .compare_exchange(LOCKED, 0, Ordering::Release, Ordering::Relaxed)
            .is_ok()
        {
            return;
        }
        let mut waiters = self.green_waiters.lock().unwrap();
        if self.state.load(Ordering::Relaxed) & LOCKED == 0 {
            return;
        }
        let next = waiters.pop_front();
        let next_state = if waiters.is_empty() { 0 } else { HAS_WAITERS };
        self.state.store(next_state, Ordering::Release);
        drop(waiters);
        if let Some(id) = next {
            self.tasks[id].wake();
        }
    }
}

#[test]
fn loom_mutex_two_green_tasks() {
    loom::model(|| {
        let m = Arc::new(PithMutex {
            state: AtomicU32::new(0),
            green_waiters: Mutex::new(VecDeque::new()),
            tasks: [Task::running(), Task::running()],
            guarded: UnsafeCell::new(0),
        });
        let other = Arc::clone(&m);
        let t = thread::spawn(move || {
            other.lock_green(1);
            // SAFETY: Protected by `PithMutex::lock_green`.
            other.guarded.with_mut(|n| unsafe { *n += 1 });
            other.unlock();
        });
        m.lock_green(0);
        // SAFETY: Protected by `PithMutex::lock_green`.
        m.guarded.with_mut(|n| unsafe { *n += 1 });
        m.unlock();
        t.join().unwrap();
        // SAFETY: Both threads finished; read of `guarded` is exclusive.
        assert_eq!(m.guarded.with(|n| unsafe { *n }), 2);
    });
}

#[test]
fn loom_mutex_three_green_tasks_wake_one() {
    super::model_bounded(|| {
        let m = Arc::new(PithMutex {
            state: AtomicU32::new(0),
            green_waiters: Mutex::new(VecDeque::new()),
            tasks: [Task::running(), Task::running(), Task::running()],
            guarded: UnsafeCell::new(0),
        });
        let m1 = Arc::clone(&m);
        let m2 = Arc::clone(&m);
        let t1 = thread::spawn(move || {
            m1.lock_green(1);
            // SAFETY: Protected by `PithMutex::lock_green`.
            m1.guarded.with_mut(|n| unsafe { *n += 1 });
            m1.unlock();
        });
        let t2 = thread::spawn(move || {
            m2.lock_green(2);
            // SAFETY: Protected by `PithMutex::lock_green`.
            m2.guarded.with_mut(|n| unsafe { *n += 1 });
            m2.unlock();
        });
        m.lock_green(0);
        // SAFETY: Protected by `PithMutex::lock_green`.
        m.guarded.with_mut(|n| unsafe { *n += 1 });
        m.unlock();
        t1.join().unwrap();
        t2.join().unwrap();
        // SAFETY: All threads finished; read of `guarded` is exclusive.
        assert_eq!(m.guarded.with(|n| unsafe { *n }), 3);
    });
}

#[test]
fn loom_mutex_green_and_os_barging() {
    super::model_bounded(|| {
        let m = Arc::new(PithMutex {
            state: AtomicU32::new(0),
            green_waiters: Mutex::new(VecDeque::new()),
            tasks: [Task::running(), Task::running()],
            guarded: UnsafeCell::new(0),
        });
        let m1 = Arc::clone(&m);
        let m2 = Arc::clone(&m);
        let t1 = thread::spawn(move || {
            m1.lock_green(1);
            // SAFETY: Protected by `PithMutex::lock_green`.
            m1.guarded.with_mut(|n| unsafe { *n += 1 });
            m1.unlock();
        });
        let t2 = thread::spawn(move || {
            m2.lock_os();
            // SAFETY: Protected by `PithMutex::lock_os`.
            m2.guarded.with_mut(|n| unsafe { *n += 1 });
            m2.unlock();
        });
        m.lock_green(0);
        // SAFETY: Protected by `PithMutex::lock_green`.
        m.guarded.with_mut(|n| unsafe { *n += 1 });
        m.unlock();
        t1.join().unwrap();
        t2.join().unwrap();
        // SAFETY: All threads finished; read of `guarded` is exclusive.
        assert_eq!(m.guarded.with(|n| unsafe { *n }), 3);
    });
}

/// a cell that tasks wait for, with the runtime's own queue (`parking::Queue`). the methods of a
/// semaphore are those of `std/runtime/sync.pith`, step for step.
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

    fn wait(&self, id: usize, seen: i64) {
        self.wait_if(id, || self.load() == seen);
    }

    fn wait_if(&self, id: usize, unchanged: impl FnOnce() -> bool) {
        let park = || self.tasks[id].park();
        self.queue.wait(WORD, Sleeper::Task(id), false, unchanged, park);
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
                self.wait(id, seen);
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
                if let Some(sleeper) = self.queue.take(WORD) {
                    self.wake(sleeper);
                }
                return;
            }
        }
    }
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
            sem.wait_if(0, || true);
        }
        r.join().unwrap();
    });
}

struct WaitGroupState {
    count: usize,
    green_waiters: Vec<usize>,
}

struct WaitGroup {
    state: Mutex<WaitGroupState>,
    waiter: Task,
}

impl WaitGroup {
    fn done(&self) {
        let mut state = self.state.lock().unwrap();
        if state.count > 0 {
            state.count -= 1;
        }
        if state.count == 0 {
            for _ in std::mem::take(&mut state.green_waiters) {
                self.waiter.wake();
            }
        }
    }

    fn wait(&self) {
        let mut state = self.state.lock().unwrap();
        while state.count > 0 {
            state.green_waiters.push(0);
            drop(state);
            self.waiter.park();
            state = self.state.lock().unwrap();
        }
    }
}

#[test]
fn loom_waitgroup_last_done_wakes_the_waiter() {
    loom::model(|| {
        let wg = Arc::new(WaitGroup {
            state: Mutex::new(WaitGroupState {
                count: 2,
                green_waiters: Vec::new(),
            }),
            waiter: Task::running(),
        });
        let (a, b) = (Arc::clone(&wg), Arc::clone(&wg));
        let ta = thread::spawn(move || a.done());
        let tb = thread::spawn(move || b.done());
        wg.wait();
        ta.join().unwrap();
        tb.join().unwrap();
    });
}

