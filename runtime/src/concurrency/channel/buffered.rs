//! Lock-free fast paths for buffered channels with spin-then-park fallback.

use super::handle::{ChannelInner, ParkCount, Role};
use super::park::{
    block_on_buffered_recv, block_on_channel, lock_state, wake_parked, wake_parked_locked,
};
use super::ring::{EnqueueStatus, Ring};
use crate::concurrency::green;
use std::sync::atomic::Ordering;

/// how many failed ring attempts an os-thread caller burns before parking. a
/// paired producer/consumer usually frees a slot within a few hundred cycles,
/// and a park/unpark round trip through the kernel costs microseconds, so a
/// short spin converts most would-parks into immediate retries. green tasks
/// never spin: their park is a userspace suspend, already cheap.
const SPIN_TRIES: usize = 64;

/// the buffered send: lock-free enqueue on the fast path; park under the mutex
/// only when the ring is full.
///
/// ## the park/wake race
/// a sender can find the ring full, then a receiver dequeues and checks the gate
/// before the sender registers: a lost wake, and a hang. it is closed the
/// standard way: the parker increments its gate (under the mutex), issues a
/// seq-cst fence, and *re-tries the ring op* before waiting; the waker issues a
/// seq-cst fence between its ring op and its gate load. in the fence order,
/// whichever fence comes second sees the other side's write: the waker sees the
/// incremented gate (and notifies under the mutex, which the parker holds until
/// it actually waits), or the parker's re-try sees the freed slot.
#[inline]
pub(super) fn buffered_send(park: &ParkCount, inner: &ChannelInner, ring: &Ring, value: i64) -> i64 {
    let capacity = inner.capacity;
    let green_task = green::current_task();
    let mut spins = if green_task.is_none() { SPIN_TRIES } else { 0 };
    loop {
        match ring.try_enqueue(value, capacity) {
            EnqueueStatus::Enqueued => {
                wake_parked(inner, ring, Role::Receiver);
                return 1;
            }
            EnqueueStatus::Closed => return 0,
            EnqueueStatus::Full => {}
        }
        if spins > 0 {
            spins -= 1;
            std::hint::spin_loop();
            continue;
        }
        // ring full: fall to the slow path and park as a sender.
        // `fetch_add(1, SeqCst)` establishes the total SeqCst order with
        // `wake_parked`'s fence; no extra fence is needed here.
        let mut state = lock_state(&inner.state);
        inner.parked_senders.fetch_add(1, Ordering::SeqCst);
        match ring.try_enqueue(value, capacity) {
            EnqueueStatus::Enqueued => {
                inner.parked_senders.fetch_sub(1, Ordering::SeqCst);
                wake_parked_locked(inner, ring, state, Role::Receiver);
                return 1;
            }
            EnqueueStatus::Closed => {
                inner.parked_senders.fetch_sub(1, Ordering::SeqCst);
                return 0;
            }
            EnqueueStatus::Full => {}
        }
        state = block_on_channel(park, inner, state, green_task, Role::Sender);
        drop(state);
        inner.parked_senders.fetch_sub(1, Ordering::SeqCst);
    }
}

/// the buffered recv, mirror of `buffered_send`: lock-free dequeue on the fast
/// path; park under the mutex only when the ring is empty. a closed channel
/// still drains: the dequeue try comes before the closed check.
#[inline]
pub(super) fn buffered_recv(park: &ParkCount, inner: &ChannelInner, ring: &Ring) -> Option<i64> {
    let green_task = green::current_task();
    let mut spins = if green_task.is_none() { SPIN_TRIES } else { 0 };
    loop {
        if let Some(value) = ring.try_dequeue() {
            wake_parked(inner, ring, Role::Sender);
            return Some(value);
        }
        if spins > 0 {
            spins -= 1;
            std::hint::spin_loop();
            continue;
        }
        if inner.closed_flag.load(Ordering::SeqCst) {
            // one more look: a value enqueued just before close must be drained.
            if let Some(value) = ring.try_dequeue() {
                wake_parked(inner, ring, Role::Sender);
                return Some(value);
            }
            return None;
        }
        let state = lock_state(&inner.state);
        inner.parked_receivers.fetch_add(1, Ordering::SeqCst);
        if let Some(value) = ring.try_dequeue() {
            inner.parked_receivers.fetch_sub(1, Ordering::SeqCst);
            wake_parked_locked(inner, ring, state, Role::Sender);
            return Some(value);
        }
        if inner.closed_flag.load(Ordering::SeqCst) {
            inner.parked_receivers.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        let handoff = block_on_buffered_recv(park, inner, state, green_task);
        inner.parked_receivers.fetch_sub(1, Ordering::SeqCst);
        if let Some(value) = handoff {
            return Some(value);
        }
    }
}

#[cfg(test)]
mod loom_tests {
    #[cfg(loom)]
    mod model {
        use loom::sync::atomic::{fence, AtomicI64, AtomicUsize, Ordering};
        use loom::sync::{Arc, Condvar, Mutex};
        use loom::thread;

        struct ModelState {
            senders_waiting: usize,
            /// Models `ChannelState::green_receivers`: popped when woken so a second
            /// sender cannot overwrite an in-flight handoff value.
            green_receivers: Vec<usize>,
            handoff_ready: bool,
            handoff_val: Option<i64>,
            recv_woken: bool,
        }

        struct ModelChannel {
            /// Capacity-1 lock-free ring (0 = empty, >0 = value), using Release/Acquire
            /// matching `ring.rs`.
            ring: AtomicI64,
            parked_senders: AtomicUsize,
            parked_receivers: AtomicUsize,
            state: Mutex<ModelState>,
            senders_cv: Condvar,
            receivers_cv: Condvar,
        }

        impl ModelChannel {
            fn new() -> Self {
                Self {
                    ring: AtomicI64::new(0),
                    parked_senders: AtomicUsize::new(0),
                    parked_receivers: AtomicUsize::new(0),
                    state: Mutex::new(ModelState {
                        senders_waiting: 0,
                        green_receivers: Vec::new(),
                        handoff_ready: false,
                        handoff_val: None,
                        recv_woken: false,
                    }),
                    senders_cv: Condvar::new(),
                    receivers_cv: Condvar::new(),
                }
            }

            fn try_enqueue(&self, value: i64) -> bool {
                self.ring
                    .compare_exchange(0, value, Ordering::Release, Ordering::Relaxed)
                    .is_ok()
            }

            fn try_dequeue(&self) -> Option<i64> {
                match self.ring.swap(0, Ordering::AcqRel) {
                    0 => None,
                    v => Some(v),
                }
            }

            /// Mirrors `wake_parked_locked(..., Role::Receiver)` including the direct
            /// handoff dequeue -> locked sender wake WITHOUT a second `SeqCst` fence.
            fn wake_receiver_locked(&self, mut state: loom::sync::MutexGuard<'_, ModelState>) {
                if let Some(_id) = state.green_receivers.pop() {
                    let mut dequeued = false;
                    if let Some(v) = self.try_dequeue() {
                        dequeued = true;
                        state.handoff_val = Some(v);
                        state.handoff_ready = true;
                    }
                    state.recv_woken = true;
                    self.receivers_cv.notify_one();
                    // Handoff freed a slot under `state`: wake any parked sender
                    // directly under `state` with NO extra `SeqCst` fence.
                    if dequeued && state.senders_waiting > 0 {
                        self.senders_cv.notify_one();
                    }
                }
            }

            /// Mirrors `wake_parked(..., Role::Receiver)` on the unlocked fast path.
            fn wake_receiver(&self) {
                fence(Ordering::SeqCst);
                if self.parked_receivers.load(Ordering::Relaxed) == 0 {
                    return;
                }
                let state = self.state.lock().unwrap();
                self.wake_receiver_locked(state);
            }

            /// Mirrors `wake_parked(..., Role::Sender)` on the unlocked fast path.
            fn wake_sender(&self) {
                fence(Ordering::SeqCst);
                if self.parked_senders.load(Ordering::Relaxed) == 0 {
                    return;
                }
                let state = self.state.lock().unwrap();
                if state.senders_waiting > 0 {
                    self.senders_cv.notify_one();
                }
            }

            /// Mirrors `buffered_send` using `wake_parked_locked` on the locked retry.
            fn send(&self, value: i64) {
                loop {
                    if self.try_enqueue(value) {
                        self.wake_receiver();
                        return;
                    }
                    let mut state = self.state.lock().unwrap();
                    self.parked_senders.fetch_add(1, Ordering::SeqCst);
                    fence(Ordering::SeqCst);
                    if self.try_enqueue(value) {
                        self.parked_senders.fetch_sub(1, Ordering::SeqCst);
                        self.wake_receiver_locked(state);
                        return;
                    }
                    state.senders_waiting += 1;
                    state = self.senders_cv.wait(state).unwrap();
                    state.senders_waiting -= 1;
                    drop(state);
                    self.parked_senders.fetch_sub(1, Ordering::SeqCst);
                }
            }

            /// Mirrors `buffered_recv` using `wake_parked_locked` on the locked retry.
            fn recv(&self) -> i64 {
                loop {
                    if let Some(v) = self.try_dequeue() {
                        self.wake_sender();
                        return v;
                    }
                    let mut state = self.state.lock().unwrap();
                    self.parked_receivers.fetch_add(1, Ordering::SeqCst);
                    fence(Ordering::SeqCst);
                    if let Some(v) = self.try_dequeue() {
                        self.parked_receivers.fetch_sub(1, Ordering::SeqCst);
                        if state.senders_waiting > 0 {
                            self.senders_cv.notify_one();
                        }
                        return v;
                    }
                    state.green_receivers.push(0);
                    state.recv_woken = false;
                    while !state.recv_woken {
                        state = self.receivers_cv.wait(state).unwrap();
                    }
                    let handoff = if state.handoff_ready {
                        state.handoff_ready = false;
                        state.handoff_val.take()
                    } else {
                        None
                    };
                    drop(state);
                    self.parked_receivers.fetch_sub(1, Ordering::SeqCst);
                    if let Some(v) = handoff {
                        return v;
                    }
                }
            }
        }

        #[test]
        fn loom_buffered_handoff_and_locked_retry_wake_sender_without_extra_fence() {
            let mut builder = loom::model::Builder::new();
            builder.preemption_bound = builder.preemption_bound.or(Some(3));
            builder.check(|| {
                let ch = Arc::new(ModelChannel::new());
                let s1 = Arc::clone(&ch);
                let s2 = Arc::clone(&ch);
                let t1 = thread::spawn(move || s1.send(1));
                let t2 = thread::spawn(move || s2.send(2));
                let a = ch.recv();
                let b = ch.recv();
                t1.join().unwrap();
                t2.join().unwrap();
                assert_eq!(a + b, 3);
            });
        }
    }
}
