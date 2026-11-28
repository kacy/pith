//! Pre-lowering IR text rewrite passes and static analyses.
//!
//! String fusion runs first in strict order (`fuse_concat_chains` ->
//! `fuse_self_appends` -> `fuse_int_parts`), followed by per-function static
//! scans (`scans`, `nonneg`) over the tokenized function body.

pub(crate) mod nonneg;
pub(super) mod scans;
pub(crate) mod string_fusion;
