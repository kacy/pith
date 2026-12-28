//! What the Pith program works from besides the IR: the options, and what only the
//! runtime crate knows.

use crate::err;
use crate::runtime_info::{llvm_type, prelude, runtime_ret, wide_vectors, LAYOUT, TRAP};
use pith_backend_shared::loop_calls::KEEPING_CALLS;
use pith_backend_shared::options::CompileOptions;
use pith_backend_shared::runtime_table::runtime_decls;
use pith_backend_shared::CompileError;
use std::fmt::Write;
use std::path::Path;

/// The files the Pith program reads beside `program.ir` and `tools.txt`.
pub struct Handoff {
    /// options, layout numbers and runtime functions, a line each
    pub runtime: String,
    /// `prelude.ll` with its blanks filled in
    pub prelude: String,
}

impl Handoff {
    pub fn write(&self, dir: &Path) -> std::io::Result<()> {
        std::fs::write(dir.join("runtime.txt"), &self.runtime)?;
        std::fs::write(dir.join("prelude.ll"), &self.prelude)
    }
}

/// Whether the build wants the address sanitizer's checks. An error for a kind
/// of build only the other backend can make.
fn wants_address_checks(options: &CompileOptions) -> Result<bool, CompileError> {
    let address = matches!(options.sanitize_hooks, Some((load, _)) if load.starts_with("__asan"));
    if options.sanitize_hooks.is_some() && !address {
        return err("PITH_SANITIZE=thread needs the cranelift backend".into());
    }
    Ok(address)
}

pub fn handoff(shards: usize) -> Result<Handoff, CompileError> {
    handoff_for(shards, &CompileOptions::from_env()?)
}

fn handoff_for(shards: usize, options: &CompileOptions) -> Result<Handoff, CompileError> {
    let address = wants_address_checks(options)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_address_sanitizer_is_handed_on() {
        let with = |sanitize_hooks| {
            let options = CompileOptions { green_preempt: true, quarantine: false, sanitize_hooks, inline_small_fns: true };
            handoff_for(1, &options).map(|h| h.runtime.lines().find(|l| l.starts_with("option address")).unwrap().to_string())
        };
        assert_eq!(with(None).unwrap(), "option address 0");
        assert_eq!(with(Some(("__asan_load8", "__asan_store8"))).unwrap(), "option address 1");
        assert!(with(Some(("__tsan_read8", "__tsan_write8"))).is_err());
    }
}
