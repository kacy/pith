//! What every Pith backend needs, whichever code generator it drives.
//!
//! ```text
//!   Pith text IR (`compiler/ir_*.pith`, see `docs/ir-contract.md`)
//!     │
//!     ├──► `count_check`   optional static RC balance, loop-borrow & untagged-store analysis
//!     ├──► `ir`            wire contract validation (`validate_combined_ir_contract`) & parsing
//!     ├──► `dce`           reachability from `main` / startup inits; dead fn/global/string pruning
//!     ├──► `closure_opt`   closure inlining, promotion and devirtualization on the IR text
//!     ├──► a backend       `backend/cranelift` turns the IR into an object
//!     └──► `linker`        links `.o` with `libpith_runtime.a` into a native executable
//! ```
//!
//! Nothing here depends on a code generator, so a backend can be added or
//! removed without touching this crate.
//!
//! # Runtime ABI Contract
//!
//! - `runtime_table`: generated from `runtime/abi/runtime_functions.txt` (sorted SSOT).
//! - `runtime_ownership`: generated from `runtime/abi/runtime_ownership.txt`.
//! - `externs`: the C functions a program calls and the libraries it links.
//! - `loop_calls`: what the runtime calls a loop makes do to its handles.
//! - `pith_runtime::abi`: shared heap object offsets, magic words, trap codes, and `child_kind` tags.
//! - `ir_symbols`: emitter-mangled internal symbol names and prefixes (`__g_`, `__init_globals`, ...).

pub mod closure_opt;
pub mod count_check;
pub mod dce;
pub mod externs;
pub mod ir;
pub mod ir_symbols;
pub mod linker;
pub mod loop_calls;
pub mod options;
pub mod runtime_ownership;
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
