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
use loom::cell::UnsafeCell;
use loom::sync::atomic::{AtomicU32, Ordering};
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

struct SemaphoreState {
    count: usize,
    max: usize,
    green_waiters: VecDeque<usize>,
}

struct Semaphore {
    state: Mutex<SemaphoreState>,
    tasks: [Task; 2],
}

impl Semaphore {
    fn acquire(&self, id: usize) {
        let mut state = self.state.lock().unwrap();
        while state.count == 0 {
            state.green_waiters.push_back(id);
            drop(state);
            self.tasks[id].park();
            state = self.state.lock().unwrap();
        }
        state.count -= 1;
    }

    fn release(&self) {
        let mut state = self.state.lock().unwrap();
        if state.count < state.max {
            state.count += 1;
        }
        if let Some(id) = state.green_waiters.pop_front() {
            self.tasks[id].wake();
        }
    }
}

#[test]
fn loom_semaphore_release_wakes_each_waiter() {
    super::model_bounded(|| {
        let sem = Arc::new(Semaphore {
            state: Mutex::new(SemaphoreState {
                count: 0,
                max: 2,
                green_waiters: VecDeque::new(),
            }),
            tasks: [Task::running(), Task::running()],
        });
        let (second, releaser) = (Arc::clone(&sem), Arc::clone(&sem));
        let t = thread::spawn(move || second.acquire(1));
        let r = thread::spawn(move || {
            releaser.release();
            releaser.release();
        });
        sem.acquire(0);
        t.join().unwrap();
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

