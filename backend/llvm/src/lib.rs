//! An experimental second backend: the Pith IR that `backend/cranelift` lowers
//! to Cranelift, lowered to LLVM IR text instead.
//!
//! Each IR line becomes a few LLVM instructions. Locals are entry-block
//! allocas, which LLVM promotes to registers, and the inline fast paths are
//! always-inlined functions in `prelude.ll`, so none of the loop passes in
//! the Cranelift backend have a twin here.
//!
//! `program` reads the IR, `lower` writes the text of one function, with `loops`,
//! `sizes` and `forks` to say what it can leave out, and `modules` cuts the
//! functions into LLVM modules. `backend/llvm/pith` has a file of the same name
//! for each, which has to write the same text.

mod forks;
mod handoff;
mod loops;
mod lower;
mod modules;
mod program;
mod runtime_info;
mod sizes;
mod tools;
mod traces;

pub use handoff::{handoff, Handoff};
pub use modules::Shard;
pub use tools::build;
pub use traces::Sources;

use pith_backend_shared::ir::{ir_functions, is_count_mark};
use pith_backend_shared::options::CompileOptions;
use pith_backend_shared::CompileError;
use program::Program;

fn err<T>(text: String) -> Result<T, CompileError> {
    Err(CompileError::ModuleError(format!("llvm: {text}")))
}

pub struct LlvmModule {
    pub shards: Vec<Shard>,
    pub functions: usize,
    /// what stack traces call the functions and lines in the shards
    pub sources: Sources,
}

/// Lower IR text to LLVM modules: `shards` of them, or as many as the size asks
/// for when that is 0.
pub fn emit(ir_text: &str, shards: usize) -> Result<LlvmModule, CompileError> {
    emit_with(ir_text, shards, CompileOptions::from_env()?)
}

/// Whether the build wants the address sanitizer's checks. An error for a kind
/// of build only the other backend can make.
fn emits_for(options: &CompileOptions) -> Result<bool, CompileError> {
    let address = matches!(options.sanitize_hooks, Some((load, _)) if load.starts_with("__asan"));
    if options.sanitize_hooks.is_some() && !address || options.count_check.is_enabled() {
        return err("PITH_SANITIZE=thread and PITH_CHECK_COUNTS need the cranelift backend".into());
    }
    Ok(address)
}

fn emit_with(ir_text: &str, shards: usize, options: CompileOptions) -> Result<LlvmModule, CompileError> {
    let address = emits_for(&options)?;
    let lines: Vec<&str> = ir_text.lines().filter(|l| !is_count_mark(l)).collect();
    let functions = ir_functions(&lines);
    let program = Program::read(&lines, &functions, &options)?;
    let bodies = lower::lower_all(&program)?;
    let shards = modules::write(&program, &bodies, shards, address);
    Ok(LlvmModule { shards, functions: program.order.len(), sources: program.sources.into_inner() })
}

#[cfg(test)]
mod tests;
