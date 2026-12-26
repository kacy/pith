//! IR consumer: translates Pith text IR to Cranelift native code.
//!
//! Pipeline: Pith text IR → contract validation (`ir`) → DCE (`dce`) →
//! string fusion & static scans (`passes`) → function lowering (`lower`,
//! `fast_paths`, `arith`, `instrumentation`) → post-lowering inlining & loop
//! header hoisting (`module`, `post_passes`) → native object code.
//!
//! The IR grammar, type/retkind vocabulary, and ABI conventions are specified
//! in `docs/ir-contract.md`.

mod arith;
pub(crate) mod dce;
mod fast_paths;
pub(crate) mod inliner;
pub(crate) mod instrumentation;
pub(crate) mod ir;
mod lower;
pub(crate) mod module;
pub(crate) mod passes;
pub(crate) mod post_passes;
mod symtab;

#[cfg(test)]
mod tests;

pub use ir::validate_combined_ir_contract;
pub use module::{compile_from_ir, compile_from_ir_with_options};
