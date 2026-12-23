//! Pre-lowering IR static analyses and closure optimization.
//!
//! Closure optimization (`closure_opt`) runs first, followed by per-function
//! static scans (`scans`, `nonneg`) over the tokenized function body.

pub(super) mod closure_opt;
pub(super) mod map_rows;
pub(crate) mod nonneg;
pub(super) mod scans;
