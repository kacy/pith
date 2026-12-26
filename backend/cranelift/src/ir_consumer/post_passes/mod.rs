//! Post-lowering Cranelift IR optimization passes.
//!
//! Houses `stack_slot_elim` (same-block store-to-load forwarding and dead-store
//! elimination for non-escaping stack slots after inlining) and `loop_hoist`
//! (hoisting loop-invariant list header reads out of loops that do not call
//! list-mutating functions).

pub(crate) mod float_regs;
pub(crate) mod handle_checks;
pub(crate) mod loop_bce;
pub(crate) mod loop_cond;
pub(crate) mod loop_hoist;
pub(crate) mod loop_overflow;
pub(crate) mod loop_poll;
pub(crate) mod range_check;
pub(crate) mod select_fold;
pub(crate) mod stack_slot_elim;
