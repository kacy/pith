//! IR consumer: translates Pith text IR to Cranelift native code.
//!
//! Pipeline: Pith text IR → DCE and closure optimization
//! (`pith_backend_shared`) → static scans (`passes`) → function lowering
//! (`lower`, `fast_paths`, `arith`, `instrumentation`) → post-lowering inlining
//! & loop header hoisting (`module`, `post_passes`) → native object code.
//!
//! The IR grammar, type/retkind vocabulary, and ABI conventions are specified
//! in `docs/ir-contract.md`.

mod arith;
mod externs;
mod fast_paths;
mod inliner;
pub(crate) mod instrumentation;
mod ir_values;
mod lower;
pub(crate) mod module;
pub(crate) mod passes;
pub(crate) mod post_passes;
mod symtab;

#[cfg(test)]
mod tests;

pub use module::{compile_from_ir, compile_from_ir_with_options};
