//! Pre-lowering IR text rewrite passes and static analyses.
//!
//! Closure optimization (`closure_opt`) runs first, followed by string fusion
//! in strict order (`fuse_concat_chains` -> `fuse_self_appends` ->
//! `fuse_int_parts`), followed by per-function static scans (`scans`, `nonneg`)
//! over the tokenized function body.

pub(super) mod closure_opt;
pub(crate) mod nonneg;
pub(super) mod scans;
pub(crate) mod string_fusion;
