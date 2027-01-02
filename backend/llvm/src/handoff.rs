//! What the Pith program works from besides the IR: the options, and what only the
//! runtime crate knows.

use crate::runtime_info::{llvm_type, prelude, runtime_ret, LAYOUT, TRAP};
use pith_backend_shared::loop_calls::KEEPING_CALLS;
use pith_backend_shared::options::{CompileOptions, TargetCpu};
use pith_backend_shared::runtime_table::runtime_decls;
use pith_backend_shared::CompileError;
use std::fmt::Write;
use std::path::Path;

/// The files the Pith program reads beside `program.ir`.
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

pub fn handoff() -> Result<Handoff, CompileError> {
    let options = CompileOptions::from_env()?;
    let checks = |kind: &str| options.sanitize_hooks.is_some_and(|(load, _)| load.starts_with(kind));
    let is_native = TargetCpu::from_env()? == TargetCpu::Native;
    #[cfg(target_arch = "x86_64")]
    let has_wide_vectors = std::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    let has_wide_vectors = false;
    let mut runtime = String::new();
    for (name, on) in [
        ("quarantine", options.quarantine),
        ("preempt", options.green_preempt),
        ("wide", is_native && has_wide_vectors),
        ("address", checks("__asan")),
        ("thread", checks("__tsan")),
        ("native", is_native),
        ("x86_64", cfg!(target_arch = "x86_64")),
        ("debug_info", options.debug_info),
        // a sanitizer and a quarantine have to see every allocation
        (
            "inline_alloc",
            cfg!(all(target_os = "linux", target_arch = "x86_64")) && options.fast_paths(),
        ),
    ] {
        let _ = writeln!(runtime, "option {name} {}", usize::from(on));
    }
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let _ = writeln!(runtime, "option cores {cores}\ntrap {TRAP}");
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
