//! Post-lowering Cranelift IR optimization passes.
//!
//! Currently houses `loop_hoist` (hoisting loop-invariant list header reads
//! out of loops that do not call list-mutating functions).

pub(crate) mod loop_hoist;
