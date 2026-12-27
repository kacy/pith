//! What the Pith version of this backend, `backend/llvm/pith`, works from
//! besides the IR: what only the runtime crate knows, and the function bodies
//! that the closure passes rewrote, which have no Pith version yet.

use crate::{
    declarations, emits_for, llvm_type, prelude, runtime_ret, wide_vectors, CompileError, LAYOUT, TRAP,
};
use pith_backend_shared::closure_opt::{build_closure_opt_ctx, optimize_closures};
use pith_backend_shared::dce::{collect_live_globals_and_strings, filter_tracer_reg_body, live_functions};
use pith_backend_shared::ir::{ir_functions, is_count_mark};
use pith_backend_shared::ir_symbols::CC_REGISTER_TRACERS;
use pith_backend_shared::loop_calls::KEEPING_CALLS;
use pith_backend_shared::options::CompileOptions;
use pith_backend_shared::runtime_table::runtime_decls;
use std::collections::HashSet;
use std::fmt::Write;
use std::path::Path;

/// The files the Pith program reads next to `program.ir`.
pub struct Handoff {
    /// options, layout numbers and runtime functions, a line each
    pub runtime: String,
    /// `prelude.ll` with its blanks filled in
    pub prelude: String,
    /// the functions whose bodies the closure passes changed
    pub rewrites: String,
}

impl Handoff {
    pub fn write(&self, ir_text: &str, dir: &Path) -> std::io::Result<()> {
        let files = [("program.ir", ir_text), ("rewrites.ir", &self.rewrites), ("runtime.txt", &self.runtime), ("prelude.ll", &self.prelude)];
        files.iter().try_for_each(|(name, text)| std::fs::write(dir.join(name), text))
    }
}

pub fn handoff(ir_text: &str, shards: usize) -> Result<Handoff, CompileError> {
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
    Ok(Handoff { runtime, prelude: prelude(), rewrites: rewrites(ir_text)? })
}

/// The live functions whose bodies the closure passes change, as they leave
/// them.
fn rewrites(ir_text: &str) -> Result<String, CompileError> {
    let lines: Vec<&str> = ir_text.lines().filter(|l| !is_count_mark(l)).collect();
    let functions = ir_functions(&lines);
    let live = live_functions(&functions);
    let (live_globals, _) = collect_live_globals_and_strings(&functions, live.as_ref());
    let declared = declarations(&lines, live_globals.as_ref())?;
    let is_live = |name: &str| live.as_ref().is_none_or(|s| s.contains(name));
    let names: HashSet<&str> = functions.iter().map(|f| f.name).filter(|name| is_live(name)).collect();
    let globals: HashSet<&str> = declared.globals.keys().map(String::as_str).collect();
    let closures = build_closure_opt_ctx(&functions, &names, &globals, &declared.structs);

    let mut out = String::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for f in functions.iter().filter(|f| names.contains(f.name)) {
        if !seen.insert(f.name) {
            continue;
        }
        let body = match &live {
            Some(live) if f.name.contains(CC_REGISTER_TRACERS) => &filter_tracer_reg_body(&f.body, live),
            _ => &f.body,
        };
        if let Some(body) = optimize_closures(body, f.name, &f.params, &closures, &names, &globals, &declared.structs) {
            let _ = writeln!(out, "func {}\n{}\nendfunc", f.name, body.join("\n"));
        }
    }
    Ok(out)
}
