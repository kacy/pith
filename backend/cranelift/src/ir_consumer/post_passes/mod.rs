//! Passes over Cranelift IR that run after inlining, in this order:
//!
//! - `stack_slot_elim`: closures and tuples on the stack that no longer need a slot
//! - `select_fold`: small `if`s that only pick a value, as a `select`
//! - `range_check`: two compares against constants, as one
//! - `loop_hoist`: list and bytes headers, read once ahead of a loop. What stays in
//!   place gets a branch from `handle_checks`
//! - `loop_bce`: bounds checks in a loop, as one test ahead of it
//! - `loop_overflow`: overflow checks in a loop, the same way
//! - `small_loops`: preemption polls, left out of loops with a few passes
//! - `loop_poll`: preemption polls, once per batch of passes
//! - `float_regs`: floats kept in float registers between operations
//! - `atomics`: the runtime's atomic operations, as instructions
//!
//! `counted_loop` has what the loop passes share.

pub(crate) mod atomics;
mod counted_loop;
pub(crate) mod float_regs;
pub(crate) mod handle_checks;
pub(crate) mod loop_bce;
pub(crate) mod loop_hoist;
pub(crate) mod loop_overflow;
pub(crate) mod loop_poll;
pub(crate) mod range_check;
pub(crate) mod select_fold;
mod small_loops;
pub(crate) mod stack_slot_elim;
