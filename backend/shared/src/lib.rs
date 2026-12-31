//! What the backends and the command line tool both need: the options of a build, and what
//! the compiler knows about the functions of the runtime. Nothing here reads IR or depends on
//! a code generator.
//!
//! # Runtime ABI Contract
//!
//! - `runtime_table`: generated from `runtime/abi/runtime_functions.txt` (sorted SSOT).
//! - `count_facts`: `runtime/abi/runtime_ownership.txt` as the count checker reads it, which
//!   is a Pith program (`backend/shared/pith`).
//! - `loop_calls`: what the runtime calls a loop makes do to its handles.
//! - `pith_runtime::abi`: shared heap object offsets, magic words, trap codes, and `child_kind` tags.

pub mod count_facts;
pub mod loop_calls;
pub mod options;
pub mod runtime_table;

#[derive(Debug)]
pub enum CompileError {
    ModuleError(String),
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CompileError::ModuleError(e) => write!(f, "Module error: {}", e),
        }
    }
}

impl std::error::Error for CompileError {}
