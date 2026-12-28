//! `select`: one task that waits on several channels.
//!
//! A select first tries its arms in turn. When none can go on, it leaves an
//! entry on each of its channels and parks. How another task ends the wait
//! depends on the channel:
//!
//! - An unbuffered channel has no place for a value, so the other side
//!   completes the waiting arm itself. It puts its value into the select, or
//!   takes the value that the arm sends.
//! - A buffered channel keeps its values in the ring, so the select is only
//!   told to try again. Every select on the channel is told, because one of
//!   them may go on with another arm and leave the value where it is.
//!
//! ## Two selects that meet
//!
//! Only a select that waits can be completed. When two arrive at the same time,
//! neither finds the other in the first try, and both register. A select looks
//! for the other side under the lock of each channel, so the second one to
//! register on a shared channel sees the first. It leaves and tries its arms
//! again, which completes the first. Selects register in the order of the
//! channels' addresses, so there is no ring of selects that each leave because
//! of the next one.
//!
//! ## Lock ordering
//!
//! A waiter's outcome is locked under a channel's state, never the other way
//! around. No task holds the state of two channels or the outcome of two
//! waiters.

use super::handle::{release_channel, with_channel_ptr, ChannelState, Role, TaggedChannel};
use super::park::lock_state;
use super::{channel_try_recv_impl, channel_try_send_impl};
use crate::collections::list::{element_tag_from_code, release_element};
use crate::concurrency::green;
use crate::runtime_core::optional_from;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Instant;

/// where the next select starts its tries, so that several ready channels take
/// turns.
static NEXT_START: AtomicUsize = AtomicUsize::new(0);

/// the timeout of a select that has no `timeout` or `default` arm.
const FOREVER: i64 = i64::MAX;

/// the answer of `pith_select_wait` when no arm with a channel went on.
const NO_ARM: i64 = -1;

enum Outcome {
    Waiting,
    /// a buffered channel changed, or a channel was closed
    Changed,
    /// another task completed this arm, with the value for an arm that receives
    Completed(usize, Option<i64>),
    /// the select has stopped waiting
    Left,
}

/// one wait of a select. each of its channels has an entry with it.
struct Waiter {
    outcome: Mutex<Outcome>,
    /// signals an os thread. a green task is woken through its scheduler.
    ended: Condvar,
    task: Option<usize>,
}

impl Waiter {
    fn new(task: Option<usize>) -> Waiter {
        Waiter {
            outcome: Mutex::new(Outcome::Waiting),
            ended: Condvar::new(),
            task,
        }
    }

    /// whether another task can still complete an arm.
    fn is_open(&self) -> bool {
        matches!(
            *crate::sync::lock(&self.outcome),
            Outcome::Waiting | Outcome::Changed
        )
    }

    /// complete an arm for the select, unless it has left or has another one.
    fn complete(&self, arm: usize, received: Option<i64>) -> bool {
        let outcome = crate::sync::lock(&self.outcome);
        let is_open = matches!(*outcome, Outcome::Waiting | Outcome::Changed);
        if is_open {
            self.end(outcome, Outcome::Completed(arm, received));
        }
        is_open
    }

    /// make the select try its arms again.
    fn notify(&self) {
        let outcome = crate::sync::lock(&self.outcome);
        if matches!(*outcome, Outcome::Waiting) {
            self.end(outcome, Outcome::Changed);
        }
    }

    /// the caller holds the lock of the channel where it found this waiter, and
    /// the select takes that lock before it returns. so the task id is still
    /// the select's when it is woken here.
    fn end(&self, mut outcome: MutexGuard<'_, Outcome>, how: Outcome) {
        *outcome = how;
        drop(outcome);
        match self.task {
            Some(id) => green::wake(id),
            None => self.ended.notify_one(),
        }
    }

    /// stop waiting. the arm that another task completed, if one did.
    fn leave(&self) -> Option<(usize, Option<i64>)> {
        let mut outcome = crate::sync::lock(&self.outcome);
        match std::mem::replace(&mut *outcome, Outcome::Left) {
            Outcome::Completed(arm, received) => Some((arm, received)),
            _ => None,
        }
    }

    /// park until another task ends the wait, or until the deadline.
    fn park(&self, deadline: Option<Instant>) {
        let Some(task) = self.task else {
            self.block_thread(deadline);
            return;
        };
        while matches!(*crate::sync::lock(&self.outcome), Outcome::Waiting) {
            match deadline {
                None => green::park_current(task),
                Some(at) if Instant::now() >= at => return,
                Some(at) => crate::netpoll::park_until(at, task),
            }
        }
    }

    fn block_thread(&self, deadline: Option<Instant>) {
        // declared first, so the thread has let go of the outcome when it
        // leaves the native window, where a collection can stop it
        let _native = crate::cycle::native_bracket();
        let mut outcome = crate::sync::lock(&self.outcome);
        while matches!(*outcome, Outcome::Waiting) {
            outcome = match deadline {
                None => crate::sync::wait(&self.ended, outcome),
                Some(at) => {
                    let left = at.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return;
                    }
                    crate::sync::wait_timeout(&self.ended, outcome, left).0
                }
            };
        }
    }
}

/// an arm of a waiting select, on the channel that it waits for.
pub(super) struct Entry {
    waiter: Arc<Waiter>,
    arm: usize,
    /// what the arm sends. an arm that receives has none.
    value: Option<i64>,
}

fn role_of(value: Option<i64>) -> Role {
    if value.is_some() {
        Role::Sender
    } else {
        Role::Receiver
    }
}

/// complete the longest waiting arm of this role, and take its entry away.
fn complete_one(state: &mut ChannelState, role: Role, received: Option<i64>) -> Option<Entry> {
    let at = state.selects.iter().position(|entry| {
        role_of(entry.value) == role && entry.waiter.complete(entry.arm, received)
    })?;
    Some(state.selects.remove(at))
}

/// give a value to a select that waits to receive from an unbuffered channel.
pub(super) fn give_to_select(state: &mut ChannelState, value: i64) -> bool {
    complete_one(state, Role::Receiver, Some(value)).is_some()
}

/// take the value of a select that waits to send to an unbuffered channel.
pub(super) fn take_from_select(state: &mut ChannelState) -> Option<i64> {
    complete_one(state, Role::Sender, None)?.value
}

/// make every select that waits in this role try its arms again.
pub(super) fn notify_selects(state: &ChannelState, role: Role) {
    for entry in &state.selects {
        if role_of(entry.value) == role {
            entry.waiter.notify();
        }
    }
}

/// one arm of a select, with a count of its channel and of the value it sends.
struct Case {
    arm: usize,
    /// null for a handle that is no channel. such an arm never goes on.
    channel: *const TaggedChannel,
    value: Option<i64>,
}

impl Case {
    fn channel(&self) -> Option<&TaggedChannel> {
        // SAFETY: a non-null pointer was validated when the arm was added, and
        // the case holds a count of the channel.
        unsafe { self.channel.as_ref() }
    }

    /// go on with the arm if it doesn't have to wait. the answer has what it
    /// received, which is nothing for a send and for a closed, empty channel.
    fn try_now(&self) -> Option<Option<i64>> {
        let channel = self.channel()?;
        if let Some(value) = self.value {
            return (channel_try_send_impl(channel, value) == 1).then_some(None);
        }
        // nothing is sent after a close, so closed and then empty means empty
        // for good. the other order could miss a value sent between the two.
        let closed = channel.inner.closed_flag.load(Ordering::SeqCst);
        let received = channel_try_recv_impl(channel);
        (received.is_some() || closed).then_some(received)
    }

    /// leave an entry on the channel. true when the arm may be able to go on
    /// after all, because the channel changed since the try.
    fn register(&self, waiter: &Arc<Waiter>) -> bool {
        let Some(channel) = self.channel() else {
            return false;
        };
        let inner = &channel.inner;
        let role = role_of(self.value);
        let mut state = lock_state(&inner.state);
        let is_ready = if let Some(ring) = &inner.ring {
            // the gate goes up before the look at the ring, as for any task
            // that parks on a buffered channel (see `buffered_send`)
            inner.parked(role).fetch_add(1, Ordering::SeqCst);
            match role {
                Role::Receiver => ring.has_value(),
                Role::Sender => ring.has_room(inner.capacity),
            }
        } else {
            let is_offered = match role {
                Role::Receiver => state.pending_value.is_some(),
                Role::Sender => state.receiver_waiting > 0 && state.pending_value.is_none(),
            };
            is_offered
                || state.selects.iter().any(|entry| {
                    role_of(entry.value) != role
                        && !Arc::ptr_eq(&entry.waiter, waiter)
                        && entry.waiter.is_open()
                })
        };
        state.selects.push(Entry {
            waiter: Arc::clone(waiter),
            arm: self.arm,
            value: self.value,
        });
        match role {
            Role::Receiver => is_ready || state.closed,
            Role::Sender => is_ready && !state.closed,
        }
    }

    fn unregister(&self, waiter: &Arc<Waiter>) {
        let Some(channel) = self.channel() else {
            return;
        };
        let inner = &channel.inner;
        let mut state = lock_state(&inner.state);
        if inner.ring.is_some() {
            inner
                .parked(role_of(self.value))
                .fetch_sub(1, Ordering::SeqCst);
        }
        state
            .selects
            .retain(|entry| entry.arm != self.arm || !Arc::ptr_eq(&entry.waiter, waiter));
    }

    /// give back the counts, except the one of a value that was sent.
    fn release(self, was_sent: bool) {
        let Some(channel) = self.channel() else {
            return;
        };
        let tag = element_tag_from_code(channel.payload_tag as i32);
        if let Some(value) = self.value.filter(|_| !was_sent) {
            // SAFETY: the case owns a count of the value, whose kind is the
            // channel's payload tag.
            unsafe { release_element(tag, value) };
        }
        // SAFETY: the case owns a count of the channel.
        unsafe { release_channel(self.channel as i64) };
    }
}

#[derive(Default)]
struct Select {
    cases: Vec<Case>,
    received: Option<i64>,
}

impl Select {
    fn add(&mut self, channel: i64, value: Option<i64>) {
        // SAFETY: the caller hands over a count of the channel, so it stays
        // live until `Case::release`.
        let channel = unsafe { with_channel_ptr(channel, |channel| channel) };
        self.cases.push(Case {
            arm: self.cases.len(),
            channel: channel.unwrap_or(std::ptr::null()),
            value,
        });
    }

    /// go on with an arm that doesn't have to wait.
    fn try_all(&self) -> Option<(usize, Option<i64>)> {
        let count = self.cases.len();
        let start = if count > 1 {
            NEXT_START.fetch_add(1, Ordering::Relaxed)
        } else {
            0
        };
        (0..count)
            .map(|step| &self.cases[start.wrapping_add(step) % count])
            .find_map(|case| Some((case.arm, case.try_now()?)))
    }

    /// wait until another task completes an arm, or until an arm can go on.
    /// none when the time is up.
    fn wait_for_arm(&mut self, deadline: Option<Instant>) -> Option<(usize, Option<i64>)> {
        let task = green::current_task();
        self.cases.sort_by_key(|case| case.channel as usize);
        loop {
            let waiter = Arc::new(Waiter::new(task));
            let ready_at = self.cases.iter().position(|case| case.register(&waiter));
            if ready_at.is_none() {
                waiter.park(deadline);
            }
            let completed = waiter.leave();
            let registered = ready_at.map_or(self.cases.len(), |at| at + 1);
            for case in &self.cases[..registered] {
                case.unregister(&waiter);
            }
            let done = completed.or_else(|| self.try_all());
            if done.is_some() || deadline.is_some_and(|at| Instant::now() >= at) {
                return done;
            }
        }
    }

    /// run the select, and give back what its arms hold.
    fn run(&mut self, timeout_ms: i64) -> i64 {
        let mut done = self.try_all();
        if done.is_none() && timeout_ms > 0 {
            let deadline = if timeout_ms == FOREVER {
                None
            } else {
                crate::fdio::deadline_after_ms(timeout_ms)
            };
            done = self.wait_for_arm(deadline);
        }
        let arm = done.map(|(arm, _)| arm);
        self.received = done.and_then(|(_, received)| received);
        for case in self.cases.drain(..) {
            let was_sent = arm == Some(case.arm);
            case.release(was_sent);
        }
        arm.map_or(NO_ARM, |arm| arm as i64)
    }
}

/// a select without arms. add them in order, wait, and end it with
/// `pith_select_received` or `pith_select_end`.
#[no_mangle]
pub extern "C" fn pith_select_new() -> i64 {
    Box::into_raw(Box::<Select>::default()) as i64
}

/// add an arm that receives. takes over the caller's count of the channel.
///
/// # Safety
/// `select` comes from `pith_select_new` and has not ended.
#[no_mangle]
pub unsafe extern "C" fn pith_select_recv(select: i64, channel: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { &mut *(select as *mut Select) }.add(channel, None);
}

/// add an arm that sends. takes over the caller's counts of the channel and the
/// value.
///
/// # Safety
/// `select` comes from `pith_select_new` and has not ended.
#[no_mangle]
pub unsafe extern "C" fn pith_select_send(select: i64, channel: i64, value: i64) {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { &mut *(select as *mut Select) }.add(channel, Some(value));
}

/// go on with one arm and return its position, or -1 when none could within
/// `timeout_ms`. a timeout of zero or less only tries, and the largest one waits
/// without end.
///
/// # Safety
/// `select` comes from `pith_select_new` and has not ended.
#[no_mangle]
pub unsafe extern "C" fn pith_select_wait(select: i64, timeout_ms: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    unsafe { &mut *(select as *mut Select) }.run(timeout_ms)
}

/// end a select whose arm received, and return the optional with the value.
///
/// # Safety
/// `select` comes from `pith_select_new` and has not ended.
#[no_mangle]
pub unsafe extern "C" fn pith_select_received(select: i64) -> i64 {
    // SAFETY: Preconditions forwarded from caller.
    optional_from(unsafe { Box::from_raw(select as *mut Select) }.received)
}

/// end a select that went on with any other arm.
///
/// # Safety
/// `select` comes from `pith_select_new` and has not ended.
#[no_mangle]
pub unsafe extern "C" fn pith_select_end(select: i64) {
    // SAFETY: Preconditions forwarded from caller.
    drop(unsafe { Box::from_raw(select as *mut Select) });
}
