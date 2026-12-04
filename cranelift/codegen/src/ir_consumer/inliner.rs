//! Post-lowering small-function inlining, post-inline cleanup, function
//! compilation, and verifier diagnostics.

use super::arith::OVERFLOW_TRAP_CODE;
use super::post_passes::{loop_hoist, stack_slot_elim};
use super::symtab::{collect_compiled_sym, CompiledSym};
use crate::ir_symbols::INIT_GLOBALS;
use crate::{CodeGen, CompileError};
use cranelift::codegen::ir::{
    ExternalName, FuncRef, Function, GlobalValue, GlobalValueData, Inst, RelSourceLoc, TrapCode,
    UserExternalName,
};
use cranelift::prelude::*;
use cranelift_module::{FuncId, Module};
use std::collections::HashMap;

/// Callees with more instructions than this keep their call.
/// Sized to keep one-line std wrappers around magic-checked fast paths
/// (such as `std.bytes.read_word`) eligible for inlining.
const INLINE_MAX_INSTS: usize = 36;

/// Runtime functions a loop may call and still have its list header reads hoisted.
pub(crate) const LOOP_KEEP_CALLS: &[&str] = &[
    "pith_green_maybe_yield",
    "pith_list_get_value_strict",
    "pith_list_len",
    "pith_list_set_scalar",
    "pith_list_set_scalar_strict",
    "pith_list_set_scalar_checked",
    "bytes_read_word",
    "bytes_get_strict",
    "bytes_len",
    "pith_bytes_data_ptr",
    "byte_at",
    "string_len",
    "pith_cstring_eq",
    "pith_cstring_compare",
    "pith_cstring_lt",
    "pith_cstring_gt",
    "pith_cstring_lte",
    "pith_cstring_gte",
];

pub(super) struct BuiltFunc {
    pub(super) func_id: FuncId,
    pub(super) func_name: String,
    pub(super) display_name: String,
    pub(super) def_loc: u32,
    pub(super) func: Function,
}

pub(super) struct CompiledMetadata {
    pub(super) overflow_traps: Vec<(FuncId, u32)>,
    pub(super) syms: Vec<CompiledSym>,
}

type InlineBodies = HashMap<FuncId, (Function, Vec<Option<UserExternalName>>)>;

/// Define every built function, first inlining the small functions it calls,
/// then hoisting loop-invariant list header reads. Returns overflow trap sites
/// and per-function symbol/line metadata collected from Cranelift's output.
pub(super) fn define_with_inlining(
    codegen: &mut CodeGen,
    built: Vec<BuiltFunc>,
    keep_calls: &[u32],
    enabled: bool,
) -> Result<CompiledMetadata, CompileError> {
    let bodies = if enabled {
        collect_inline_bodies(codegen, &built)
    } else {
        HashMap::new()
    };
    let overflow_code = TrapCode::unwrap_user(OVERFLOW_TRAP_CODE);
    let mut overflow_traps: Vec<(FuncId, u32)> = Vec::new();
    let mut syms: Vec<CompiledSym> = Vec::with_capacity(built.len());

    for BuiltFunc {
        func_id,
        func_name,
        display_name,
        def_loc,
        func,
    } in built
    {
        let mut ctx = codegen.module.make_context();
        ctx.func = func;
        let did_inline =
            inline_small_callees(&mut ctx, func_id, &func_name, &bodies, enabled)?;

        // After inlining, collapse straight-line single-predecessor jump chains
        // left by Cranelift's inliner, eliminate dead header/env stores on
        // non-escaping stack closures/tuples, and hoist loop-invariant list
        // header reads.
        if did_inline {
            stack_slot_elim::merge_single_pred_jumps(&mut ctx.func);
        }
        stack_slot_elim::elim_dead_stack_slots(&mut ctx.func);
        loop_hoist::hoist_list_headers(&mut ctx.func, keep_calls);
        define_built_function(codegen, func_id, &func_name, &mut ctx)?;

        if let Some(code) = ctx.compiled_code() {
            for trap in code.buffer.traps() {
                if trap.code == overflow_code {
                    overflow_traps.push((func_id, trap.offset));
                }
            }
            if let Some(sym) =
                collect_compiled_sym(func_id, &func_name, display_name, def_loc, code)
            {
                syms.push(sym);
            }
        }
    }
    Ok(CompiledMetadata {
        overflow_traps,
        syms,
    })
}

fn collect_inline_bodies(codegen: &mut CodeGen, built: &[BuiltFunc]) -> InlineBodies {
    let mut bodies: InlineBodies = HashMap::new();
    for item in built {
        if !is_inline_candidate(&item.func_name, &item.func) {
            continue;
        }
        let mut ctx = codegen.module.make_context();
        ctx.func = item.func.clone();
        if ctx.legalize(codegen.module.isa()).is_ok() {
            let gv_names: Vec<Option<UserExternalName>> = ctx
                .func
                .global_values
                .values()
                .map(|gv| match gv {
                    GlobalValueData::Symbol {
                        name: ExternalName::User(uref),
                        ..
                    } => Some(ctx.func.params.user_named_funcs()[*uref].clone()),
                    _ => None,
                })
                .collect();
            bodies.insert(item.func_id, (ctx.func, gv_names));
        }
    }
    bodies
}

fn inline_small_callees(
    ctx: &mut cranelift::codegen::Context,
    func_id: FuncId,
    func_name: &str,
    bodies: &InlineBodies,
    enabled: bool,
) -> Result<bool, CompileError> {
    if !enabled || bodies.is_empty() || !calls_any_inline_candidate(&ctx.func, func_id, bodies) {
        return Ok(false);
    }
    let gv_len_before = ctx.func.global_values.len();
    let mut inlined_gvs: Vec<Option<UserExternalName>> = Vec::new();
    let mut inlined_locs: Vec<(usize, RelSourceLoc)> = Vec::new();
    let inliner = SmallFnInliner {
        caller: func_id,
        bodies,
        inlined_gvs: &mut inlined_gvs,
        inlined_locs: &mut inlined_locs,
    };
    ctx.inline(inliner).map_err(|e| {
        CompileError::ModuleError(format!("IR consumer: inlining into {func_name}: {e}"))
    })?;
    fixup_inlined_srclocs(&mut ctx.func, &inlined_locs);
    fixup_inlined_global_values(&mut ctx.func, func_name, gv_len_before, inlined_gvs)?;
    Ok(true)
}

/// Cranelift's inliner leaves `srclocs` at default on cloned callee
/// instructions; attribute each inlined range to its call site's source
/// location so caller frames report the exact call line.
fn fixup_inlined_srclocs(func: &mut Function, inlined_locs: &[(usize, RelSourceLoc)]) {
    if inlined_locs.is_empty() {
        return;
    }
    let total_insts = func.dfg.num_insts();
    for (idx, &(start, call_loc)) in inlined_locs.iter().enumerate() {
        if call_loc.is_default() {
            continue;
        }
        let end = inlined_locs
            .get(idx + 1)
            .map_or(total_insts, |&(next_start, _)| next_start)
            .min(total_insts);
        for raw in start..end {
            let inst = Inst::from_u32(raw as u32);
            if func.srclocs[inst].is_default() {
                func.srclocs[inst] = call_loc;
            }
        }
    }
}

/// Cranelift's inliner clones `GlobalValueData::Symbol` verbatim without
/// remapping `ExternalName::User` into the caller's user name table; fix up
/// every newly appended symbol global in order.
fn fixup_inlined_global_values(
    func: &mut Function,
    func_name: &str,
    gv_len_before: usize,
    inlined_gvs: Vec<Option<UserExternalName>>,
) -> Result<(), CompileError> {
    if inlined_gvs.is_empty() {
        return Ok(());
    }
    let added = func.global_values.len().saturating_sub(gv_len_before);
    if added != inlined_gvs.len() {
        return Err(CompileError::ModuleError(format!(
            "IR consumer: inlined global value count mismatch in {func_name} ({added} != {})",
            inlined_gvs.len()
        )));
    }
    for (offset, maybe_uname) in inlined_gvs.into_iter().enumerate() {
        if let Some(uname) = maybe_uname {
            let gv = GlobalValue::from_u32((gv_len_before + offset) as u32);
            let caller_ref = func.declare_imported_user_function(uname);
            if let GlobalValueData::Symbol { name, .. } = &mut func.global_values[gv] {
                *name = ExternalName::User(caller_ref);
            }
        }
    }
    Ok(())
}

/// Fast check before invoking Cranelift's inliner: skip functions that declare
/// no external references to any inlineable candidate body.
fn calls_any_inline_candidate(func: &Function, caller: FuncId, bodies: &InlineBodies) -> bool {
    for ext in func.dfg.ext_funcs.values() {
        let ExternalName::User(name_ref) = ext.name else {
            continue;
        };
        let name = &func.params.user_named_funcs()[name_ref];
        if name.namespace != 0 {
            continue;
        }
        let id = FuncId::from_u32(name.index);
        if id != caller && bodies.contains_key(&id) {
            return true;
        }
    }
    false
}

/// Whether calls to this function may be inlined: small, and not one of the
/// entry points the runtime calls by name.
pub(super) fn is_inline_candidate(name: &str, func: &Function) -> bool {
    if name == "main" || name.starts_with(INIT_GLOBALS) {
        return false;
    }
    let mut insts = 0usize;
    for block in func.layout.blocks() {
        insts += func.layout.block_insts(block).count();
        if insts > INLINE_MAX_INSTS {
            return false;
        }
    }
    true
}

/// Directs Cranelift's inliner: a direct call to a small Pith function is
/// inlined, everything else keeps its call.
struct SmallFnInliner<'a> {
    caller: FuncId,
    bodies: &'a InlineBodies,
    inlined_gvs: &'a mut Vec<Option<UserExternalName>>,
    inlined_locs: &'a mut Vec<(usize, RelSourceLoc)>,
}

impl cranelift::codegen::inline::Inline for SmallFnInliner<'_> {
    fn inline(
        &mut self,
        caller: &Function,
        call_inst: Inst,
        _call_opcode: cranelift::codegen::ir::Opcode,
        callee: FuncRef,
        _call_args: &[Value],
    ) -> cranelift::codegen::inline::InlineCommand<'_> {
        use cranelift::codegen::inline::InlineCommand;
        let ExternalName::User(name_ref) = caller.dfg.ext_funcs[callee].name else {
            return InlineCommand::KeepCall;
        };
        let name = &caller.params.user_named_funcs()[name_ref];
        if name.namespace != 0 {
            return InlineCommand::KeepCall;
        }
        let id = FuncId::from_u32(name.index);
        if id == self.caller {
            return InlineCommand::KeepCall;
        }
        match self.bodies.get(&id) {
            Some((body, gv_names)) => {
                self.inlined_gvs.extend(gv_names.iter().cloned());
                self.inlined_locs
                    .push((caller.dfg.num_insts(), caller.srclocs[call_inst]));
                InlineCommand::Inline {
                    callee: std::borrow::Cow::Borrowed(body),
                    visit_callee: false,
                }
            }
            None => InlineCommand::KeepCall,
        }
    }
}

/// Define one built function, naming the failing instruction when the
/// verifier rejects it.
fn define_built_function(
    codegen: &mut CodeGen,
    func_id: FuncId,
    func_name: &str,
    ctx: &mut cranelift::codegen::Context,
) -> Result<(), CompileError> {
    codegen
        .module
        .define_function(func_id, ctx)
        .map_err(|e| {
            let detail = match &e {
                cranelift_module::ModuleError::Compilation(
                    cranelift::codegen::CodegenError::Verifier(errors),
                ) => errors
                    .0
                    .iter()
                    .map(|err| format!("  {}", err))
                    .collect::<Vec<_>>()
                    .join("\n"),
                other => format!("  {}", other),
            };
            eprintln!(
                "IR consumer verifier error in '{}':\n{}\nIR:\n{}",
                func_name,
                detail,
                ctx.func.display()
            );
            CompileError::ModuleError(format!("IR consumer: {}\n{}", e, detail))
        })?;

    Ok(())
}
