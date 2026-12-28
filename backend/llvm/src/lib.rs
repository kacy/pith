//! The Rust side of the LLVM backend, which is the Pith program in
//! `backend/llvm/pith`.
//!
//! That program works from files. `handoff` writes what only the runtime crate
//! knows, and `tools` finds LLVM, writes down the commands to run, and starts it.

mod handoff;
mod runtime_info;
mod tools;

pub use handoff::{handoff, Handoff};
pub use tools::{build, check_tools};

use pith_backend_shared::CompileError;

fn err<T>(text: String) -> Result<T, CompileError> {
    Err(CompileError::ModuleError(format!("llvm: {text}")))
}
