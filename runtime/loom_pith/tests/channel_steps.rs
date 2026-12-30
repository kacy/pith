//! The protocol of `std/runtime/channel.pith` as a machine whose steps are its accesses to
//! shared memory, run in every order for up to six tasks. Loom runs the module itself, but takes
//! minutes for four tasks. Change this with the module.
//!
//! What it looks for is a lost wake. Once no task can go on, nobody may sleep who could:
//!
//! - no receiver while there is a value in the buffer
//! - no sender while there is a free slot
//! - no sender and receiver of the same channel, which could trade
//! - nobody whose channel is closed
//!
//! A step sees what all steps before it wrote, so an error that needs a weaker order of memory
//! is for loom to find. Values have no identity here, for the same reason.
#![cfg(loom)]

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};

const TASKS: usize = 6;
const CHANNELS: usize = 2;
const SLOTS: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
enum Side {
    Receivers,
    Senders,
}
use Side::*;

/// One thing that a task does: a send, a receive, a select with several arms or a limit, or a
/// close.
#[derive(Clone, PartialEq, Debug)]
struct Call {
    arms: &'static [(usize, Side)],
    has_limit: bool,
}

const fn call(arms: &'static [(usize, Side)]) -> Call {
    Call { arms, has_limit: false }
}

const SEND: Call = call(&[(0, Senders)]);
const RECEIVE: Call = call(&[(0, Receivers)]);
const CLOSE: Call = call(&[]);
const SEND_OTHER: Call = call(&[(1, Senders)]);
const EITHER: Call = call(&[(0, Receivers), (1, Receivers)]);
const SEND_OR_RECEIVE: Call = call(&[(0, Senders), (1, Receivers)]);
const SEND_SOON: Call = Call { arms: &[(0, Senders)], has_limit: true };
const RECEIVE_SOON: Call = Call { arms: &[(0, Receivers)], has_limit: true };

impl Call {
    fn is_select(&self) -> bool {
        self.arms.len() > 1 || self.has_limit
    }
}

/// A rule of the module that a check takes away, to see that it finds the error.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Without {
    Nothing,
    /// Who was told of a free slot and hands its value to a receiver tells the next.
    PassOnAfterTrade,
    /// A select that was told of one arm and takes another one tells the next.
    PassOnAfterOtherArm,
    /// Who takes a value tells the next receiver too, and not only a sender.
    TellBothSides,
    /// Who goes on a list looks at the buffer once more.
    LookAgain,
    /// ... and at the other list.
    LookForTrade,
}

/// What a task does next. The names follow the functions of the module.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
enum Step {
    Begin,
    TryArm,
    PutLook,
    TakeLook,
    TradeLock,
    TradeSent,
    TradeReceived,
    TradeRemove,
    TradeEnd,
    EnqueueSent,
    EnqueueTurn,
    EnqueueRoom,
    EnqueueTake,
    EnqueueFill,
    DequeueReceived,
    DequeueTurn,
    DequeueTake,
    DequeueFree,
    DequeueSent,
    LookForReceivers,
    LookForSenders,
    TellReceived,
    TellValue,
    TellSent,
    TellSlot,
    TellRoom,
    TellRemove(Side),
    TellEnd(Side),
    WaitShut,
    WaitPush,
    WaitClosed,
    WaitSome,
    WaitTurn,
    WaitRoom,
    WaitTradeSent,
    WaitTradeReceived,
    WaitUnlock,
    Sleep,
    Leave,
    CloseSet,
    CloseRemove(Side),
    CloseEnd(Side),
    Done,
}
use Step::*;

/// The word that a waiter sleeps on. `Told` has the number of an arm.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
enum State {
    Waiting,
    Told(usize),
    Traded,
}
use State::*;

#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
struct Task {
    next: Step,
    /// How many of its calls are over.
    calls: usize,
    /// The arm that it tries or waits with, and the first one that it tried.
    arm: usize,
    first: usize,
    /// The arm that went on.
    picked: Option<usize>,
    state: State,
    /// The arm it was told of, from the end of a wait until this is used or passed on.
    told: Option<usize>,
    /// Whether it has waited, and whether this is its last try.
    has_waited: bool,
    is_last: bool,
    must_wait: bool,
    /// Whether a select saw that the channel of its arm is closed.
    saw_close: bool,
    /// The channel that it tells somebody about.
    tells: usize,
    /// What it read, and whom it took off a list.
    position: i8,
    turn: i8,
    waiter: (usize, usize),
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Channel {
    sent: i8,
    received: i8,
    is_closed: bool,
    turns: [i8; SLOTS],
    is_locked: bool,
    /// The task and the arm of each waiter, for each side.
    lists: [Vec<(usize, usize)>; 2],
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Memory {
    channels: [Channel; CHANNELS],
    tasks: Vec<Task>,
}

struct Model {
    capacity: i8,
    calls: Vec<Vec<Call>>,
    without: Without,
}

impl Side {
    fn other(self) -> Side {
        if self == Receivers { Senders } else { Receivers }
    }
}

impl Channel {
    fn new(capacity: i8) -> Channel {
        // the turn before the first never comes
        let first = if capacity == 0 { -1 } else { 0 };
        let turns = std::array::from_fn(|at| first + at as i8);
        Channel { sent: 0, received: 0, is_closed: false, turns, is_locked: false, lists: Default::default() }
    }

    fn turn(&self, position: i8) -> i8 {
        self.turns[position as usize % SLOTS]
    }

    fn list(&mut self, side: Side) -> &mut Vec<(usize, usize)> {
        &mut self.lists[side as usize]
    }

    fn has_waiters(&self, side: Side) -> bool {
        !self.lists[side as usize].is_empty()
    }
}

impl Task {
    fn new() -> Task {
        Task {
            next: Begin,
            calls: 0,
            arm: 0,
            first: 0,
            picked: None,
            state: Waiting,
            told: None,
            has_waited: false,
            is_last: false,
            must_wait: true,
            saw_close: false,
            tells: 0,
            position: 0,
            turn: 0,
            waiter: (0, 0),
        }
    }
}

/// The step of one task. `memory` is what it leaves behind.
struct Turn<'a> {
    model: &'a Model,
    memory: Memory,
    at: usize,
}

impl Turn<'_> {
    fn task(&mut self) -> &mut Task {
        &mut self.memory.tasks[self.at]
    }

    fn call(&self) -> &Call {
        &self.model.calls[self.at][self.memory.tasks[self.at].calls]
    }

    /// The channel and the side of the arm that the task is busy with.
    fn arm(&self) -> (usize, Side) {
        self.call().arms[self.memory.tasks[self.at].arm]
    }

    fn channel(&mut self) -> &mut Channel {
        let (channel, _) = self.arm();
        &mut self.memory.channels[channel]
    }

    /// Forget what the task has read, so that this doesn't make two states of one.
    fn go(&mut self, next: Step) {
        let task = self.task();
        (task.position, task.turn, task.waiter) = (0, 0, (0, 0));
        task.next = next;
    }

    fn end_call(&mut self) {
        let calls = self.memory.tasks[self.at].calls + 1;
        let next = if calls == self.model.calls[self.at].len() { Done } else { Begin };
        *self.task() = Task { calls, next, ..Task::new() };
    }

    /// `try_arm`, or `put` or `take` for one that is no select.
    fn try_arm(&mut self) {
        let next = match self.arm() {
            _ if self.call().is_select() => TryArm,
            (_, Senders) => PutLook,
            (_, Receivers) => DequeueReceived,
        };
        self.go(next);
    }

    fn fail(&mut self) {
        let arms = self.call().arms.len();
        if self.task().saw_close {
            return self.go_on(false);
        }
        self.task().arm = (self.task().arm + 1) % arms;
        if self.task().arm != self.task().first {
            return self.try_arm();
        }
        match self.task().told.take() {
            // the channel of the arm, whoever may want to know of it
            Some(arm) if self.call().is_select() && self.model.without != Without::PassOnAfterOtherArm => self.tell(arm),
            _ => self.has_told(),
        }
    }

    /// The arm has sent or received.
    fn go_on(&mut self, has_traded: bool) {
        let (channel, side) = self.arm();
        self.task().picked = Some(self.task().arm);
        // a send that is no select doesn't remember whether it was told
        let was_told = if self.call().is_select() { self.task().told.is_some() } else { self.task().has_waited };
        let keeps_wake = self.model.without == Without::PassOnAfterTrade;
        if has_traded && side == Senders && was_told && !keeps_wake {
            self.task().tells = channel;
            return self.go(LookForReceivers);
        }
        self.has_told();
    }

    /// `tell_next` for the channel of an arm.
    fn tell(&mut self, arm: usize) {
        self.task().tells = self.call().arms[arm].0;
        self.go(TellReceived);
    }

    /// What comes after a change of the buffer, or after a try that failed.
    fn has_told(&mut self) {
        let keeps_wake = self.model.without == Without::PassOnAfterOtherArm;
        let task = self.task();
        task.tells = 0;
        match (task.picked, task.told.take(), task.is_last) {
            (Some(picked), Some(arm), _) if arm != picked && !keeps_wake => self.tell(arm),
            (Some(_), ..) | (None, _, true) => self.end_call(),
            _ => self.wait(0),
        }
    }

    /// `wait_on` for this arm and the next ones.
    fn wait(&mut self, arm: usize) {
        if arm == 0 {
            let task = self.task();
            (task.has_waited, task.must_wait, task.state) = (true, true, Waiting);
        }
        self.task().arm = arm;
        let looks = !self.call().is_select() || self.arm().1 == Senders;
        self.go(if looks { WaitShut } else { WaitPush });
    }

    fn has_waited_on_arm(&mut self) {
        let next = self.task().arm + 1;
        let must_wait = self.task().must_wait;
        if must_wait && next < self.call().arms.len() {
            return self.wait(next);
        }
        self.task().arm = 0;
        match (must_wait, self.call().is_select()) {
            (true, _) => self.go(Sleep),
            (false, true) => self.go(Leave),
            (false, false) => self.try_arm(),
        }
    }

    fn end_trade(&mut self) {
        self.channel().is_locked = false;
        match self.arm().1 {
            Senders => self.go(EnqueueSent),
            Receivers => self.fail(),
        }
    }

    fn has_free_slot(&mut self) {
        let is_free = self.task().turn == self.task().position;
        self.task().next = if is_free { EnqueueTake } else { EnqueueSent };
    }

    fn end_tell(&mut self, tells: usize) {
        self.memory.channels[tells].is_locked = false;
        self.has_told();
    }

    /// `end`: whether the wait of this waiter is over because of this.
    fn end(&mut self, waiter: (usize, usize), how: State) -> bool {
        let state = &mut self.memory.tasks[waiter.0].state;
        let is_waiting = *state == Waiting;
        if is_waiting {
            *state = how;
        }
        is_waiting
    }

    /// Whether the next step neither reads what others write nor writes what they read.
    fn is_alone(&mut self) -> bool {
        match self.task().next {
            Begin => !self.call().is_select(),
            TryArm | WaitShut | WaitClosed => !self.model.has_close(),
            _ => false,
        }
    }

    /// Take the next step. False when the task can't, because it sleeps or a lock is taken.
    fn step(&mut self) -> bool {
        let capacity = self.model.capacity;
        let without = self.model.without;
        let next = self.task().next;
        match next {
            Done => return false,
            Begin if self.call().arms.is_empty() => self.go(CloseSet),
            Begin => self.try_arm(),
            TryArm => {
                let is_closed = self.channel().is_closed;
                match self.arm().1 {
                    Senders if is_closed => self.fail(),
                    Senders => self.go(PutLook),
                    Receivers => {
                        self.task().saw_close = is_closed;
                        self.go(DequeueReceived);
                    }
                }
            }

            PutLook => {
                let has_receivers = self.channel().has_waiters(Receivers);
                self.go(if has_receivers { TradeLock } else { EnqueueSent });
            }
            TakeLook => {
                if self.channel().has_waiters(Senders) { self.go(TradeLock) } else { self.fail() }
            }

            TradeLock if self.channel().is_locked => return false,
            TradeLock | TradeSent => {
                let list = self.arm().1.other();
                let channel = self.channel();
                channel.is_locked = true;
                let sent = channel.sent;
                if channel.has_waiters(list) && !channel.is_closed {
                    self.task().position = sent;
                    self.task().next = TradeReceived;
                } else {
                    self.end_trade();
                }
            }
            TradeReceived => {
                if self.channel().received == self.task().position { self.go(TradeRemove) } else { self.end_trade() }
            }
            TradeRemove => {
                let list = self.arm().1.other();
                let waiter = self.channel().list(list).remove(0);
                self.task().waiter = waiter;
                self.task().next = TradeEnd;
            }
            TradeEnd => {
                let waiter = self.task().waiter;
                if self.end(waiter, Traded) {
                    self.channel().is_locked = false;
                    self.go_on(true);
                } else {
                    self.go(TradeSent);
                }
            }

            EnqueueSent => {
                let sent = self.channel().sent;
                if self.channel().is_closed {
                    self.fail();
                } else {
                    self.task().position = sent;
                    self.task().next = EnqueueTurn;
                }
            }
            EnqueueTurn => {
                let position = self.task().position;
                let turn = self.channel().turn(position);
                self.task().turn = turn;
                if turn < position {
                    self.fail();
                } else if (capacity as usize) < SLOTS {
                    self.task().next = EnqueueRoom;
                } else {
                    self.has_free_slot();
                }
            }
            EnqueueRoom => {
                if self.task().position - self.channel().received < capacity { self.has_free_slot() } else { self.fail() }
            }
            EnqueueTake => {
                let position = self.task().position;
                let channel = self.channel();
                if channel.is_closed {
                    self.fail();
                } else if channel.sent == position {
                    channel.sent += 1;
                    self.task().turn = 0;
                    self.task().next = EnqueueFill;
                } else {
                    let sent = channel.sent;
                    self.task().position = sent;
                    self.task().next = EnqueueTurn;
                }
            }
            EnqueueFill => {
                let position = self.task().position;
                self.channel().turns[position as usize % SLOTS] = position + 1;
                self.task().tells = self.arm().0;
                self.task().picked = Some(self.task().arm);
                self.go(LookForReceivers);
            }

            DequeueReceived => {
                let received = self.channel().received;
                self.task().position = received;
                self.task().next = DequeueTurn;
            }
            DequeueTurn => {
                let after = self.task().position + 1;
                self.task().next = match self.channel().turn(after - 1) {
                    turn if turn == after => DequeueTake,
                    turn if turn < after => DequeueSent,
                    _ => DequeueReceived,
                };
            }
            DequeueTake => {
                let position = self.task().position;
                let received = self.channel().received;
                if received == position {
                    self.channel().received += 1;
                    self.task().next = DequeueFree;
                } else {
                    self.task().position = received;
                    self.task().next = DequeueTurn;
                }
            }
            DequeueFree => {
                let position = self.task().position;
                self.channel().turns[position as usize % SLOTS] = position + SLOTS as i8;
                self.task().tells = self.arm().0;
                self.task().picked = Some(self.task().arm);
                self.go(LookForReceivers);
            }
            DequeueSent => {
                let position = self.task().position;
                let channel = self.channel();
                let is_empty = !channel.is_closed || channel.sent == position;
                self.go(if is_empty { TakeLook } else { DequeueReceived });
            }

            LookForReceivers | LookForSenders => {
                let side = if next == LookForReceivers { Receivers } else { Senders };
                let tells = self.task().tells;
                match self.memory.channels[tells].has_waiters(side) {
                    true => self.go(TellReceived),
                    false if side == Receivers => self.go(LookForSenders),
                    false => self.has_told(),
                }
            }
            TellReceived | TellValue | TellSent | TellSlot | TellRoom | TellRemove(_) | TellEnd(_) => {
                return self.tell_step(next);
            }

            WaitShut => {
                let is_closed = self.channel().is_closed;
                match (is_closed, self.arm().1) {
                    (false, _) => self.go(WaitPush),
                    (true, _) if self.call().is_select() => self.has_waited_on_arm(),
                    (true, Senders) => self.end_call(),
                    (true, Receivers) => {
                        self.task().is_last = true;
                        self.try_arm();
                    }
                }
            }
            WaitPush if self.channel().is_locked => return false,
            WaitPush => {
                let waiter = (self.at, self.task().arm);
                let side = self.arm().1;
                self.channel().is_locked = true;
                self.channel().list(side).push(waiter);
                self.go(WaitClosed);
            }
            WaitClosed => {
                if self.channel().is_closed { self.try_again() } else { self.go(WaitSome) }
            }
            WaitSome if without == Without::LookAgain => self.go(WaitUnlock),
            WaitSome => {
                let position = if self.arm().1 == Receivers { self.channel().received } else { self.channel().sent };
                self.task().position = position;
                self.task().next = WaitTurn;
            }
            WaitTurn => {
                let position = self.task().position;
                let turn = self.channel().turn(position);
                match self.arm().1 {
                    Receivers if turn > position => self.try_again(),
                    Senders if turn >= position => self.task().next = WaitRoom,
                    _ => self.go(WaitTradeSent),
                }
            }
            WaitRoom => {
                let has_room = self.task().position - self.channel().received < capacity;
                if has_room { self.try_again() } else { self.go(WaitTradeSent) }
            }
            WaitTradeSent => {
                let others = self.arm().1.other();
                let channel = self.channel();
                let sent = channel.sent;
                if channel.has_waiters(others) && !channel.is_closed && without != Without::LookForTrade {
                    self.task().position = sent;
                    self.task().next = WaitTradeReceived;
                } else {
                    self.go(WaitUnlock);
                }
            }
            WaitTradeReceived => {
                let is_empty = self.task().position == self.channel().received;
                let others = self.arm().1.other();
                let at = self.at;
                let others = self.channel().list(others).clone();
                let mut others = others.iter();
                if is_empty && others.any(|&(task, _)| task != at && self.memory.tasks[task].state == Waiting) {
                    self.try_again();
                } else {
                    self.go(WaitUnlock);
                }
            }
            WaitUnlock => {
                if !self.task().must_wait {
                    self.leave();
                }
                self.channel().is_locked = false;
                self.has_waited_on_arm();
            }

            Sleep => match self.memory.tasks[self.at].state {
                Waiting if !self.call().has_limit => return false,
                _ if self.call().is_select() => self.go(Leave),
                Traded => self.end_call(),
                state => {
                    self.has_slept(state);
                    self.try_arm();
                }
            },
            Leave if self.channel().is_locked => return false,
            Leave => {
                self.leave();
                self.task().arm += 1;
                if self.task().arm == self.call().arms.len() {
                    match self.task().state {
                        Traded => self.end_call(),
                        state => {
                            self.has_slept(state);
                            self.go(Begin);
                        }
                    }
                }
            }

            CloseSet if self.memory.channels[0].is_locked => return false,
            CloseSet => {
                let channel = &mut self.memory.channels[0];
                (channel.is_closed, channel.is_locked) = (true, true);
                self.go(CloseRemove(Receivers));
            }
            CloseRemove(side) => match self.memory.channels[0].list(side).first() {
                Some(&waiter) => {
                    self.memory.channels[0].list(side).remove(0);
                    self.task().waiter = waiter;
                    self.task().next = CloseEnd(side);
                }
                None if side == Receivers => self.go(CloseRemove(Senders)),
                None => {
                    self.memory.channels[0].is_locked = false;
                    self.end_call();
                }
            },
            CloseEnd(side) => {
                let waiter = self.task().waiter;
                self.end(waiter, Told(waiter.1));
                self.go(CloseRemove(side));
            }
        }
        true
    }

    fn try_again(&mut self) {
        self.task().must_wait = false;
        self.go(WaitUnlock);
    }

    /// Take the arm off its list, if it is still there.
    fn leave(&mut self) {
        let waiter = (self.at, self.task().arm);
        let side = self.arm().1;
        self.channel().list(side).retain(|&each| each != waiter);
    }

    fn has_slept(&mut self, state: State) {
        let task = self.task();
        task.told = if let Told(arm) = state { Some(arm) } else { None };
        (task.state, task.must_wait, task.arm, task.first) = (Waiting, true, 0, 0);
    }

    /// The steps of `tell_next`.
    fn tell_step(&mut self, next: Step) -> bool {
        let Model { capacity, without, .. } = *self.model;
        let tells = self.task().tells;
        let channel = &mut self.memory.channels[tells];
        let task = &mut self.memory.tasks[self.at];
        match next {
            TellReceived if channel.is_locked => return false,
            TellReceived => {
                channel.is_locked = true;
                task.position = channel.received;
                task.next = TellValue;
            }
            TellValue => {
                let has_value = channel.turn(task.position) > task.position;
                let is_own_side = without == Without::TellBothSides && self.arm().1 == Receivers;
                self.go(if has_value && !is_own_side { TellRemove(Receivers) } else { TellSent });
            }
            TellSent if channel.is_closed => self.end_tell(tells),
            TellSent => {
                task.position = channel.sent;
                task.next = TellSlot;
            }
            TellSlot if channel.turn(task.position) >= task.position => task.next = TellRoom,
            TellRoom if task.position - channel.received < capacity => self.go(TellRemove(Senders)),
            TellSlot | TellRoom => self.end_tell(tells),
            TellRemove(side) if channel.has_waiters(side) => {
                task.waiter = channel.list(side).remove(0);
                task.next = TellEnd(side);
            }
            TellEnd(side) => {
                let waiter = task.waiter;
                if !self.end(waiter, Told(waiter.1)) {
                    self.go(TellRemove(side));
                } else if side == Receivers {
                    self.go(TellSent);
                } else {
                    self.end_tell(tells);
                }
            }
            TellRemove(Receivers) => self.go(TellSent),
            _ => self.end_tell(tells),
        }
        true
    }
}

impl Memory {
    /// What this can become with a step of one task. A select can start with any arm, and its
    /// time can be up after any wait.
    fn after(&self, model: &Model, at: usize) -> Vec<Memory> {
        let mut turn = Turn { model, memory: self.clone(), at };
        if !turn.step() {
            return Vec::new();
        }
        // go on while the others can't tell the difference
        while turn.is_alone() {
            turn.step();
        }
        if turn.task().next != Begin {
            return vec![turn.memory];
        }
        let call = turn.call().clone();
        let mut all = Vec::new();
        for first in 0..call.arms.len() {
            for is_last in [false, true] {
                if !is_last || (call.has_limit && turn.memory.tasks[at].has_waited) {
                    let mut memory = turn.memory.clone();
                    let task = &mut memory.tasks[at];
                    (task.arm, task.first, task.is_last) = (first, first, is_last);
                    all.push(memory);
                }
            }
        }
        all
    }

    /// Give tasks with the same calls an order that doesn't depend on who is who, because it
    /// makes no difference which of them did what.
    fn sorted(mut self, model: &Model) -> Memory {
        let places = |at: usize| {
            let lists = self.channels.iter().flat_map(|channel| &channel.lists);
            lists.map(|list| list.iter().position(|waiter| waiter.0 == at)).collect::<Vec<_>>()
        };
        let mut order: Vec<usize> = (0..self.tasks.len()).collect();
        order.sort_by_cached_key(|&at| {
            let group = model.calls.iter().position(|calls| *calls == model.calls[at]);
            (group, Task { waiter: (0, 0), ..self.tasks[at].clone() }, places(at))
        });
        let mut number = [0; TASKS];
        for (new, &old) in order.iter().enumerate() {
            number[old] = new;
        }
        self.tasks = order.iter().map(|&at| self.tasks[at].clone()).collect();
        for task in &mut self.tasks {
            if matches!(task.next, TradeEnd | TellEnd(_) | CloseEnd(_)) {
                task.waiter.0 = number[task.waiter.0];
            }
        }
        for list in self.channels.iter_mut().flat_map(|channel| &mut channel.lists) {
            list.iter_mut().for_each(|waiter| waiter.0 = number[waiter.0]);
        }
        self
    }

    /// Who sleeps although there is something to do, once no task can go on.
    fn lost_wake(&self, model: &Model) -> Option<String> {
        let asleep = |task: &Task| task.next == Sleep && task.state == Waiting;
        let mut waits: Vec<(usize, usize, Side)> = Vec::new();
        for (at, task) in self.tasks.iter().enumerate() {
            if !asleep(task) && task.next != Done {
                return None;
            }
            if asleep(task) {
                waits.extend(model.calls[at][task.calls].arms.iter().map(|&(channel, side)| (at, channel, side)));
            }
        }
        for &(at, number, side) in &waits {
            let channel = &self.channels[number];
            let values = channel.sent - channel.received;
            let could_trade = waits.iter().any(|&other| other.0 != at && (other.1, other.2) == (number, side.other()));
            let why = match side {
                Receivers if values > 0 => "a receiver sleeps with a value in the buffer",
                Senders if !channel.is_closed && values < model.capacity => "a sender sleeps with a free slot",
                _ if could_trade && values == 0 => "a sender and a receiver sleep",
                Receivers if channel.is_closed => "a receiver sleeps on a closed channel",
                Senders if channel.is_closed && !model.calls[at][self.tasks[at].calls].is_select() => {
                    "a sender sleeps on a closed channel"
                }
                _ => continue,
            };
            return Some(format!("{why}: {waits:?}"));
        }
        None
    }
}

impl Model {
    fn has_close(&self) -> bool {
        self.calls.iter().any(|calls| calls.contains(&CLOSE))
    }

    /// Take every step in every order. Returns how many states there are, or the shortest way to
    /// a lost wake.
    fn run(&self) -> Result<usize, String> {
        let channels = std::array::from_fn(|_| Channel::new(self.capacity));
        let start = Memory { channels, tasks: vec![Task::new(); self.calls.len()] };
        // where each state came from: the one before it, the task and its step
        let mut trail: Vec<(u32, u8, Step)> = vec![(0, 0, Begin)];
        let mut seen: HashSet<u64> = HashSet::new();
        let mut states = vec![(start, 0)];
        while !states.is_empty() {
            let mut next_states = Vec::new();
            for (memory, from) in &states {
                if let Some(error) = memory.lost_wake(self) {
                    return Err(format!("{error}\n{}", steps_to(&trail, *from)));
                }
                for at in 0..self.calls.len() {
                    for after in memory.after(self, at) {
                        let after = after.sorted(self);
                        let mut hasher = DefaultHasher::new();
                        after.hash(&mut hasher);
                        if seen.insert(hasher.finish()) {
                            trail.push((*from as u32, at as u8, memory.tasks[at].next));
                            next_states.push((after, trail.len() - 1));
                        }
                    }
                }
            }
            states = next_states;
        }
        Ok(trail.len())
    }
}

fn steps_to(trail: &[(u32, u8, Step)], mut at: usize) -> String {
    let mut steps = Vec::new();
    while at != 0 {
        let (before, task, step) = trail[at];
        steps.push(format!("{task} {step:?}"));
        at = before as usize;
    }
    steps.reverse();
    steps.join(", ")
}

/// Run these tasks on channels of this capacity.
fn run(capacity: i8, tasks: &[&[Call]], without: Without) -> Result<usize, String> {
    let calls = tasks.iter().map(|calls| calls.to_vec()).collect();
    let result = Model { capacity, calls, without }.run();
    println!("capacity {capacity}, {without:?} missing, {} tasks: {result:?}", tasks.len());
    result
}

/// No order of the steps loses a wake.
fn is_right(tasks: &[&[Call]]) {
    for capacity in 0..=2 {
        run(capacity, tasks, Without::Nothing).unwrap_or_else(|error| panic!("{error}"));
    }
}

/// Without this rule some order does.
fn is_wrong(without: Without, capacity: i8, tasks: &[&[Call]]) {
    run(capacity, tasks, without).expect_err("the check should find an error");
}

#[test]
fn sends_and_receives() {
    is_right(&[&[SEND], &[SEND], &[SEND], &[RECEIVE], &[RECEIVE]]);
    is_right(&[&[SEND], &[SEND], &[RECEIVE], &[RECEIVE], &[RECEIVE]]);
}

#[test]
fn limits() {
    is_right(&[&[SEND], &[SEND_SOON], &[RECEIVE], &[RECEIVE_SOON]]);
}

#[test]
fn selects() {
    is_right(&[&[SEND], &[SEND], &[SEND_OTHER], &[EITHER], &[RECEIVE]]);
    is_right(&[&[SEND], &[SEND_OTHER], &[SEND_OR_RECEIVE], &[RECEIVE], &[RECEIVE]]);
    is_right(&[&[SEND], &[SEND_OR_RECEIVE], &[SEND_OR_RECEIVE], &[RECEIVE]]);
}

#[test]
fn a_close() {
    is_right(&[&[SEND], &[SEND], &[RECEIVE], &[RECEIVE], &[CLOSE]]);
    is_right(&[&[SEND], &[SEND_OR_RECEIVE], &[RECEIVE], &[EITHER], &[CLOSE]]);
}

/// This takes minutes and some gigabytes: `cargo test ... -- --ignored`.
#[test]
#[ignore]
fn six_tasks() {
    is_right(&[&[SEND], &[SEND], &[SEND], &[RECEIVE], &[RECEIVE], &[RECEIVE]]);
}

#[test]
fn missing_rules() {
    is_wrong(Without::LookAgain, 1, &[&[SEND], &[RECEIVE]]);
    is_wrong(Without::LookForTrade, 0, &[&[SEND], &[RECEIVE]]);
    is_wrong(Without::TellBothSides, 2, &[&[SEND], &[SEND], &[RECEIVE], &[RECEIVE]]);
    is_wrong(Without::PassOnAfterOtherArm, 1, &[&[SEND], &[SEND_OTHER], &[EITHER], &[RECEIVE]]);
    // two values and a slot between three senders, who need all of these tasks for it
    is_wrong(Without::PassOnAfterTrade, 1, &[&[SEND, SEND], &[SEND], &[RECEIVE], &[RECEIVE]]);
    is_wrong(Without::PassOnAfterTrade, 1, &[&[SEND], &[SEND_OR_RECEIVE], &[SEND_OR_RECEIVE], &[RECEIVE], &[RECEIVE]]);
}
