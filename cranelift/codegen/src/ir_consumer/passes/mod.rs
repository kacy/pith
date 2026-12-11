//! Pre-lowering IR text rewrite passes and static analyses.
//!
//! Closure optimization (`closure_opt`) runs first, followed by map/buffer
//! fusions (`string_fusion`) and per-function static scans (`scans`, `nonneg`)
//! over the tokenized function body.

pub(super) mod closure_opt;
pub(crate) mod nonneg;
pub(super) mod scans;
pub(crate) mod string_fusion;
