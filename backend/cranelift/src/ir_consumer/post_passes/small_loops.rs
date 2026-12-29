//! Takes the preemption polls out of loops that are over before one is due.
//!
//! A loop such as `for i in 0..4` runs a few passes, and a poll in each of them is a
//! large part of its work. A loop is small when it counts up by one from a start that
//! is not negative to a constant, calls nothing, and holds only small loops. It runs
//! at most `MAX_PASSES` passes, and at most `MAX_INSTS` instructions in all.
//!
//! A small loop inside another one relies on the poll of that one. Two kinds get a poll
//! ahead of the loop instead. One is a loop inside no other, since a function that
//! calls itself could run it any number of times. The other is a loop of more than
//! `MAX_LEFT` instructions in one that is not small, since a pass of that one can hold
//! any number of them.

use cranelift::codegen::ir::{Block, Function, Inst, Value};
use cranelift::codegen::loop_analysis::Loop;
use std::collections::{HashMap, HashSet};

use super::counted_loop::{Counter, Entry, Flow, match_affine_iv};
use super::loop_hoist::const_i64;
use super::loop_poll::{Poll, append_poll, poll_at_end, remove_poll};

/// The most passes of a small loop.
const MAX_PASSES: i64 = 64;

/// The most instructions that a small loop runs, with the loops in it. A batch of
/// `loop_poll` can run 16 times as many.
const MAX_INSTS: usize = 8192;

/// The most instructions that a small loop leaves to the poll of a loop around it.
const MAX_LEFT: usize = 512;

/// A loop that counts up to a small constant.
struct Bounded {
    entry: Entry,
    counter: Value,
    start: Value,
    passes: usize,
}

/// What a loop has in its own blocks, without those of the loops in it.
struct Own {
    insts: usize,
    /// `None` when something else than a poll is called.
    polls: Option<Vec<Poll>>,
}

fn bounded(
    func: &Function,
    flow: Flow<'_>,
    lp: Loop,
    copies: &HashMap<Value, Value>,
) -> Option<Bounded> {
    let counter = Counter::find(func, flow, lp, copies)?;
    let bound = const_i64(func, copies, counter.bound)?;
    if bound > MAX_PASSES {
        return None;
    }
    let entry = Entry::find(func, flow, lp)?;
    Some(Bounded {
        start: entry.args[counter.index],
        entry,
        counter: counter.value,
        passes: bound.max(0) as usize + usize::from(counter.inclusive),
    })
}

/// Whether `v` is known not to be negative: a constant, or the counter of a loop that
/// started from such a value, with a constant added.
fn is_from_zero(
    func: &Function,
    bounded: &HashMap<Loop, Bounded>,
    copies: &HashMap<Value, Value>,
    v: Value,
) -> bool {
    const_i64(func, copies, v).map_or_else(
        || {
            bounded.values().any(|lp| {
                match_affine_iv(func, copies, v, lp.counter)
                    .is_some_and(|more| (0..=i64::from(u32::MAX)).contains(&more))
                    && is_from_zero(func, bounded, copies, lp.start)
            })
        },
        |start| start >= 0,
    )
}

fn own_blocks(func: &Function, yield_idx: u32, blocks: &[Block]) -> Own {
    let polls: Vec<Poll> = blocks
        .iter()
        .filter_map(|&block| poll_at_end(func, yield_idx, block))
        .collect();
    let insts: Vec<Inst> = blocks
        .iter()
        .flat_map(|&block| func.layout.block_insts(block))
        .collect();
    let calls = insts
        .iter()
        .filter(|&&inst| func.dfg.insts[inst].opcode().is_call())
        .count();
    Own {
        insts: insts.len(),
        polls: (calls == polls.len()).then_some(polls),
    }
}

/// Take the polls out of the small loops of `func`, and return the headers of these
/// loops.
pub(super) fn drop_polls(
    func: &mut Function,
    flow: Flow<'_>,
    copies: &HashMap<Value, Value>,
    yield_idx: u32,
) -> HashSet<Block> {
    let loops = flow.loops;
    let mut bounded: HashMap<Loop, Bounded> = loops
        .loops()
        .filter_map(|lp| Some((lp, bounded(func, flow, lp, copies)?)))
        .collect();
    if bounded.is_empty() {
        return HashSet::new();
    }
    let mut blocks: HashMap<Loop, Vec<Block>> = HashMap::new();
    for block in func.layout.blocks() {
        if let Some(lp) = loops.innermost_loop(block) {
            blocks.entry(lp).or_default().push(block);
        }
    }

    // the loops in a loop come before it
    let depth = |lp: Loop| std::iter::successors(Some(lp), |&lp| loops.loop_parent(lp)).count();
    let mut order: Vec<Loop> = loops.loops().collect();
    order.sort_by_key(|&lp| std::cmp::Reverse(depth(lp)));
    let mut small: HashMap<Loop, (usize, Vec<Poll>)> = HashMap::new();
    for &lp in &order {
        let Some(found) = bounded.get(&lp) else {
            continue;
        };
        let own = own_blocks(func, yield_idx, &blocks[&lp]);
        let inner = order
            .iter()
            .filter(|&&other| loops.loop_parent(other) == Some(lp))
            .map(|other| small.get(other).map(|&(insts, _)| insts))
            .sum::<Option<usize>>();
        let (Some(inner), Some(polls)) = (inner, own.polls) else {
            continue;
        };
        let insts = found.passes * (own.insts + inner);
        if insts <= MAX_INSTS && is_from_zero(func, &bounded, copies, found.start) {
            small.insert(lp, (insts, polls));
        }
    }

    for lp in order {
        let Some((insts, polls)) = small.get(&lp) else {
            continue;
        };
        let polls_ahead = loops
            .loop_parent(lp)
            .is_none_or(|outer| !small.contains_key(&outer) && *insts > MAX_LEFT);
        if let (true, Some(poll), Some(found)) = (polls_ahead, polls.first(), bounded.remove(&lp)) {
            let (block, jump) = found.entry.split(func, loops.loop_header(lp));
            let next = func.dfg.make_block();
            func.layout.insert_block_after(next, block);
            func.layout.remove_inst(jump);
            func.layout.append_inst(jump, next);
            append_poll(func, poll, block, next);
        }
        for poll in polls {
            remove_poll(func, poll);
        }
    }
    small.keys().map(|&lp| loops.loop_header(lp)).collect()
}
