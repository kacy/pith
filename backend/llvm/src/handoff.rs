//! What the Pith version of this backend, `backend/llvm/pith`, works from
//! besides the IR: the options, and what only the runtime crate knows.

use crate::emits_for;
use crate::runtime_info::{llvm_type, prelude, runtime_ret, wide_vectors, LAYOUT, TRAP};
use pith_backend_shared::loop_calls::KEEPING_CALLS;
use pith_backend_shared::options::CompileOptions;
use pith_backend_shared::runtime_table::runtime_decls;
use pith_backend_shared::CompileError;
use std::fmt::Write;
use std::path::Path;

/// The files the Pith program reads next to `program.ir`.
pub struct Handoff {
    /// options, layout numbers and runtime functions, a line each
    pub runtime: String,
    /// `prelude.ll` with its blanks filled in
    pub prelude: String,
}

impl Handoff {
    pub fn write(&self, ir_text: &str, dir: &Path) -> std::io::Result<()> {
        let files = [("program.ir", ir_text), ("runtime.txt", &self.runtime), ("prelude.ll", &self.prelude)];
        files.iter().try_for_each(|(name, text)| std::fs::write(dir.join(name), text))
    }
}

pub fn handoff(shards: usize) -> Result<Handoff, CompileError> {
    let options = CompileOptions::from_env()?;
    let address = emits_for(&options)?;
    let mut runtime = String::new();
    let flags = [("quarantine", options.quarantine), ("preempt", options.green_preempt), ("wide", wide_vectors()), ("address", address)];
    for (name, on) in flags {
        let _ = writeln!(runtime, "option {name} {}", usize::from(on));
    }
    let _ = writeln!(runtime, "option shards {shards}");
    let _ = writeln!(runtime, "trap {TRAP}");
    for (name, value) in LAYOUT {
        let _ = writeln!(runtime, "const {name} {value}");
    }
    for name in KEEPING_CALLS.iter().copied().flatten() {
        let _ = writeln!(runtime, "keeps {name}");
    }
    for decl in runtime_decls() {
        let ret = runtime_ret(decl).replace(' ', "");
        let params: Vec<&str> = decl.params.iter().map(|t| llvm_type(*t)).collect();
        let _ = writeln!(runtime, "runtime {} {} {ret} {}", decl.key, decl.symbol, params.join(" "));
    }
    Ok(Handoff { runtime, prelude: prelude() })
}
