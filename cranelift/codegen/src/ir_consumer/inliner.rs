//! Post-lowering small-function inlining, post-inline cleanup, function
//! compilation, and verifier diagnostics.

use super::arith::OVERFLOW_TRAP_CODE;
use super::instrumentation::{declare_preempt_yield_stub, define_preempt_yield_stub};
use super::post_passes::{
    float_regs, loop_bce, loop_cond, loop_hoist, loop_overflow, loop_poll, range_check,
    select_fold, stack_slot_elim,
};
use super::symtab::{collect_compiled_sym, CompiledSym};
use crate::ir_symbols::INIT_GLOBALS;
use crate::{CodeGen, CompileError};
use cranelift::codegen::dominator_tree::DominatorTree;
use cranelift::codegen::flowgraph::ControlFlowGraph;
use cranelift::codegen::ir::{
    AliasRegion, ExtFuncData, ExternalName, FuncRef, Function, GlobalValue, GlobalValueData, Inst,
    InstructionData, RelSourceLoc, TrapCode, UserExternalName,
};
use cranelift::codegen::loop_analysis::{Loop, LoopAnalysis};
use cranelift::prelude::*;
use cranelift_module::{FuncId, Module, ModuleReloc};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Callees with more hot (non-cold) instructions than this keep their call.
/// Sized to keep small std wrappers around magic-checked fast paths and
/// 1-2 line arithmetic helpers eligible for inlining while excluding cold
/// fallback/trap blocks from the budget.
const INLINE_MAX_INSTS: usize = 48;

/// Runtime functions a loop may call and still have its list header reads hoisted.
pub(crate) const LOOP_KEEP_CALLS: &[&str] = &[
    "pith_green_maybe_yield",
    "bit_not",
    "pith_list_get_value_strict",
    "pith_list_len",
    "pith_list_set_scalar",
    "pith_list_set_scalar_strict",
    "pith_list_set_scalar_checked",
    "pith_list_retain_handle",
    "bytes_read_word",
    "bytes_get_strict",
    "bytes_len",
    "bytes_is_empty",
    "bytes_eq",
    "bytes_index_of_from",
    "bytes_index_of_byte_from",
    "bytes_index_of_ascii_case_from",
    "bytes_index_of_any_from",
    "bytes_count_byte_range",
    "bytes_index_of_alt_pair_from",
    "bytes_index_of_multi_from",
    "bytes_mask_eq16",
    "bytes_mask_any4_16",
    "bytes_mask_lt16",
    "pith_bytes_data_ptr",
    "pith_bytes_retain",
    "byte_buffer_len",
    "byte_buffer_write_word",
    "byte_buffer_write_byte",
    "byte_buffer_write_range",
    "byte_buffer_copy_within",
    "pith_byte_buffer_write_int",
    "byte_buffer_write_json_text",
    "byte_at",
    "pith_cstring_byte_at_strict",
    "string_len",
    "pith_cstring_eq",
    "pith_cstring_compare",
    "pith_cstring_lt",
    "pith_cstring_gt",
    "pith_cstring_lte",
    "pith_cstring_gte",
    "pith_cstring_is_empty",
    "pith_cstring_starts_with",
    "pith_cstring_ends_with",
    "pith_cstring_contains",
    "pith_cstring_index_of",
    "pith_cstring_index_of_from",
    "pith_cstring_last_index_of",
    "pith_cstring_index_of_any",
    "pith_cstring_index_of_any_from",
    "pith_cstring_index_of_multi_from",
    "pith_cstring_retain",
    "pith_map_retain_handle",
    "pith_set_retain_handle",
    "pith_struct_retain",
    "pith_closure_retain",
    "pith_sync_retain",
    "pith_int_to_float",
    "pith_float_to_int",
    "pith_int_trailing_zeros",
    "pith_int_leading_zeros",
    "abs",
    "min",
    "max",
    "clamp",
    "pith_list_get_opt_pair",
    "pith_list_first_opt_pair",
    "pith_list_last_opt_pair",
    "pith_map_get_cstr_opt_pair",
    "pith_map_get_cstr_substr_opt_pair",
    "pith_map_get_cstr_buf_opt_pair",
    "pith_map_get_ikey_opt_pair",
    "pith_map_get_bkey_opt_pair",
    "pith_map_get_bkey_slice_opt_pair",
    "pith_map_contains_cstr_substr",
    "pith_map_contains_cstr_buf",
    "pith_map_contains_bkey_slice",
    "contains_key",
    "map_contains_key",
];

/// Non-mutating runtime constructors that return a freshly allocated, live
/// `List` handle (magic at offset 0) without freeing or modifying any other handle.
pub(crate) const LOOP_ALLOC_LIST_CALLS: &[&str] = &[
    "pith_list_new",
    "pith_list_new_default",
    "pith_list_new_cstr",
    "pith_list_new_nested_list",
    "pith_list_new_nested_map",
    "pith_list_new_struct",
    "pith_list_new_bytes",
    "pith_list_new_closure",
    "pith_list_new_set",
    "pith_list_new_channel",
    "pith_list_new_sync",
    "pith_list_of",
    "list_slice_copy",
    "list_copy",
    "list_sort_copy",
    "list_sort_strings_copy",
    "list_sort_floats_copy",
    "list_sort_uints_copy",
];

/// Non-mutating runtime constructors that return a freshly allocated, live
/// `Bytes` handle (magic at `BYTES_MAGIC_OFFSET`) without freeing or modifying
/// any other handle.
pub(crate) const LOOP_ALLOC_BYTES_CALLS: &[&str] = &[
    "bytes_from_string_utf8",
    "bytes_slice",
    "bytes_concat",
];

/// Non-mutating runtime constructors that return a freshly allocated, live
/// `CString` handle (magic at `CSTRING_MAGIC_OFFSET`) without freeing or
/// modifying any other handle.
pub(crate) const LOOP_ALLOC_CSTRING_CALLS: &[&str] = &[
    "pith_cstring_from_raw",
    "pith_cstring_substring",
    "bytes_to_string_utf8",
    "bytes_substring_utf8",
    "int_to_string",
    "float_to_string",
    "list_join",
    "list_join_int",
];

/// Runtime retain calls that validate/dereference their `List` handle argument
/// and bump its refcount without mutating headers or freeing any handle.
pub(crate) const LOOP_RETAIN_LIST_CALLS: &[&str] = &["pith_list_retain_handle"];

/// Runtime retain calls that validate/dereference their `Bytes` handle argument
/// and bump its refcount without mutating headers or freeing any handle.
pub(crate) const LOOP_RETAIN_BYTES_CALLS: &[&str] = &["pith_bytes_retain"];

/// Runtime retain calls that validate/dereference their `CString` handle argument
/// and bump its refcount without mutating headers or freeing any handle.
pub(crate) const LOOP_RETAIN_CSTRING_CALLS: &[&str] = &["pith_cstring_retain"];

/// Runtime release calls for `List` handles (no-op on `0` and non-freeing when
/// this function holds an unmatched retain credit on the handle).
pub(crate) const LOOP_RELEASE_LIST_CALLS: &[&str] = &["pith_list_release_handle"];

/// Runtime release calls for `Bytes` handles.
pub(crate) const LOOP_RELEASE_BYTES_CALLS: &[&str] = &["pith_bytes_release"];

/// Runtime release calls for `CString` handles.
pub(crate) const LOOP_RELEASE_CSTRING_CALLS: &[&str] = &["pith_cstring_release"];

/// Other runtime release calls that are guaranteed no-ops when passed `0`.
pub(crate) const LOOP_RELEASE_OTHER_CALLS: &[&str] = &[
    "pith_map_release_handle",
    "pith_set_release_handle",
    "pith_struct_release",
    "pith_closure_release",
    "pith_sync_release",
];

/// Runtime calls that may grow/mutate a list's length/data pointer (so cached
/// header field values must be invalidated) without freeing any existing handle
/// or consuming any caller-owned reference count.
pub(crate) const LOOP_PRESERVE_LIVE_CALLS: &[&str] = &[
    "pith_list_push_value",
    "list_push_kind",
    "byte_buffer_new",
    "byte_buffer_with_capacity",
    "bytes_scan_json_structural",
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

/// Compiled output of one function ready for sequential emission into `ObjectModule`.
struct CompiledFuncOutput {
    func_id: FuncId,
    func_name: String,
    alignment: u64,
    bytes: Vec<u8>,
    relocs: Vec<ModuleReloc>,
    overflow_traps: Vec<(FuncId, u32)>,
    sym: Option<CompiledSym>,
}

fn compile_one_built_function(
    item: BuiltFunc,
    isa: &dyn cranelift::codegen::isa::TargetIsa,
    bodies: &InlineBodies,
    effective_hoist_calls: &loop_hoist::HoistCallSets<'_>,
    preempt_yield_id: Option<FuncId>,
    preempt_stub_id: Option<FuncId>,
    used_preempt_stub: &AtomicBool,
    overflow_code: TrapCode,
    enabled: bool,
) -> Result<CompiledFuncOutput, CompileError> {
    let BuiltFunc {
        func_id,
        func_name,
        display_name,
        def_loc,
        func,
    } = item;
    let mut ctx = cranelift::codegen::Context::new();
    ctx.func = func;
    let did_inline = inline_small_callees(&mut ctx, func_id, &func_name, bodies, enabled)?;

    if did_inline {
        stack_slot_elim::merge_single_pred_jumps(&mut ctx.func);
    }
    stack_slot_elim::elim_dead_stack_slots(&mut ctx.func);
    select_fold::fold_pure_diamonds(&mut ctx.func);
    range_check::fuse_range_checks(&mut ctx.func);
    if loop_cond::merge_loop_conditions(&mut ctx.func) {
        stack_slot_elim::merge_single_pred_jumps(&mut ctx.func);
    }
    loop_hoist::hoist_list_headers_with_calls(&mut ctx.func, effective_hoist_calls);
    loop_bce::eliminate_counted_loop_bounds_checks(&mut ctx.func, effective_hoist_calls);
    loop_overflow::hoist_counted_loop_overflow_checks(&mut ctx.func, overflow_code);
    if let Some(yield_id) = preempt_yield_id {
        loop_poll::batch_loop_polls(&mut ctx.func, yield_id.as_u32());
    }
    float_regs::keep_floats_in_registers(&mut ctx.func);
    if let (Some(yield_id), Some(stub_id)) = (preempt_yield_id, preempt_stub_id) {
        if promote_call_free_loop_safepoints_with_stub(&mut ctx.func, yield_id, stub_id) {
            used_preempt_stub.store(true, Ordering::Relaxed);
        }
    }

    let mut ctrl_plane = cranelift::codegen::control::ControlPlane::default();
    let compile_err = match ctx.compile(isa, &mut ctrl_plane) {
        Ok(_) => None,
        Err(e) => {
            let detail = match &e.inner {
                cranelift::codegen::CodegenError::Verifier(errors) => errors
                    .0
                    .iter()
                    .map(|err| format!("  {}", err))
                    .collect::<Vec<_>>()
                    .join("\n"),
                other => format!("  {}", other),
            };
            Some((format!("{}", e.inner), detail))
        }
    };
    if let Some((err_msg, detail)) = compile_err {
        eprintln!(
            "IR consumer verifier error in '{}':\n{}\nIR:\n{}",
            func_name,
            detail,
            ctx.func.display()
        );
        return Err(CompileError::ModuleError(format!(
            "IR consumer: {}\n{}",
            err_msg, detail
        )));
    }
    let code = ctx.compiled_code().ok_or_else(|| {
        CompileError::ModuleError(format!(
            "IR consumer: compiled_code missing after compile for '{}'",
            func_name
        ))
    })?;

    let mut overflow_traps = Vec::new();
    for trap in code.buffer.traps() {
        if trap.code == overflow_code {
            overflow_traps.push((func_id, trap.offset));
        }
    }
    let sym = collect_compiled_sym(func_id, &func_name, display_name, def_loc, code);
    let alignment = code.buffer.alignment as u64;
    let bytes = code.buffer.data().to_vec();
    let relocs: Vec<ModuleReloc> = code
        .buffer
        .relocs()
        .iter()
        .map(|r| ModuleReloc::from_mach_reloc(r, &ctx.func, func_id))
        .collect();

    Ok(CompiledFuncOutput {
        func_id,
        func_name,
        alignment,
        bytes,
        relocs,
        overflow_traps,
        sym,
    })
}

/// Define every built function, first inlining the small functions it calls,
/// then hoisting loop-invariant list header reads. Returns overflow trap sites
/// and per-function symbol/line metadata collected from Cranelift's output.
pub(super) fn define_with_inlining(
    codegen: &mut CodeGen,
    built: Vec<BuiltFunc>,
    hoist_calls: &loop_hoist::HoistCallSets<'_>,
    preempt_yield_id: Option<FuncId>,
    enabled: bool,
) -> Result<CompiledMetadata, CompileError> {
    let user_keep_calls = collect_header_preserving_user_funcs(&built, hoist_calls);
    let effective_hoist_calls = loop_hoist::HoistCallSets {
        extra_keep_calls: (!user_keep_calls.is_empty()).then_some(&user_keep_calls),
        ..*hoist_calls
    };
    let bodies = if enabled {
        collect_inline_bodies(codegen, &built)
    } else {
        HashMap::new()
    };
    let overflow_code = TrapCode::unwrap_user(OVERFLOW_TRAP_CODE);
    let total = built.len();
    let num_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(16);

    // Parallel path for multi-function modules: run post-passes and
    // `Context::compile` concurrently across threads, then emit compiled bytes
    // into `ObjectModule` sequentially in deterministic input order.
    if total >= 16 && num_threads > 1 {
        let preempt_stub_id = if preempt_yield_id.is_some() {
            Some(declare_preempt_yield_stub(codegen)?)
        } else {
            None
        };
        let used_preempt_stub = AtomicBool::new(false);
        let isa = codegen.module.isa();
        let workers = num_threads.min((total / 8).max(1));
        let slots: Vec<Option<BuiltFunc>> = built.into_iter().map(Some).collect();
        let mut outputs: Vec<Option<Result<CompiledFuncOutput, CompileError>>> =
            (0..total).map(|_| None).collect();
        let next_idx = AtomicUsize::new(0);

        // SAFETY-free parallel work-stealing via Mutex-free index claiming:
        // each worker pulls an exclusive chunk of indices, takes `slots[i]`
        // (unique per index), and writes to its own `Vec<(usize, Result)>`.
        let slots_mut = std::sync::Mutex::new(slots);
        let worker_results: Result<
            Vec<Vec<(usize, Result<CompiledFuncOutput, CompileError>)>>,
            CompileError,
        > = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                let next_ref = &next_idx;
                let slots_ref = &slots_mut;
                let bodies_ref = &bodies;
                let hoist_ref = &effective_hoist_calls;
                let used_ref = &used_preempt_stub;
                handles.push(scope.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let start = next_ref.fetch_add(4, Ordering::Relaxed);
                        if start >= total {
                            break;
                        }
                        let end = (start + 4).min(total);
                        let batch: Vec<(usize, BuiltFunc)> = {
                            let mut guard = slots_ref
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            (start..end)
                                .filter_map(|i| guard[i].take().map(|b| (i, b)))
                                .collect()
                        };
                        for (i, item) in batch {
                            let res = compile_one_built_function(
                                item,
                                isa,
                                bodies_ref,
                                hoist_ref,
                                preempt_yield_id,
                                preempt_stub_id,
                                used_ref,
                                overflow_code,
                                enabled,
                            );
                            local.push((i, res));
                        }
                    }
                    local
                }));
            }
            let mut all = Vec::with_capacity(handles.len());
            for h in handles {
                let chunk = h.join().map_err(|_| {
                    CompileError::ModuleError("IR consumer: parallel codegen worker panicked".into())
                })?;
                all.push(chunk);
            }
            Ok(all)
        });
        for chunk in worker_results? {
            for (i, res) in chunk {
                outputs[i] = Some(res);
            }
        }

        let mut overflow_traps: Vec<(FuncId, u32)> = Vec::new();
        let mut syms: Vec<CompiledSym> = Vec::with_capacity(total);
        for slot in outputs {
            let compiled = slot.ok_or_else(|| {
                CompileError::ModuleError("IR consumer: missing compiled function output".into())
            })??;
            codegen
                .module
                .define_function_bytes(
                    compiled.func_id,
                    compiled.alignment,
                    &compiled.bytes,
                    &compiled.relocs,
                )
                .map_err(|e| {
                    CompileError::ModuleError(format!(
                        "IR consumer: define_function_bytes '{}': {}",
                        compiled.func_name, e
                    ))
                })?;
            overflow_traps.extend(compiled.overflow_traps);
            if let Some(sym) = compiled.sym {
                syms.push(sym);
            }
        }
        if let (Some(stub_id), Some(yield_id)) = (preempt_stub_id, preempt_yield_id) {
            // Always define the pre-declared local stub if referenced (or even
            // if unused, defining it avoids an undefined local symbol in the object).
            let _ = used_preempt_stub.load(Ordering::Relaxed);
            define_preempt_yield_stub(codegen, stub_id, yield_id)?;
        }
        return Ok(CompiledMetadata {
            overflow_traps,
            syms,
        });
    }

    let mut overflow_traps: Vec<(FuncId, u32)> = Vec::new();
    let mut syms: Vec<CompiledSym> = Vec::with_capacity(total);
    let mut preempt_yield_stub: Option<FuncId> = None;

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
        select_fold::fold_pure_diamonds(&mut ctx.func);
        range_check::fuse_range_checks(&mut ctx.func);
        if loop_cond::merge_loop_conditions(&mut ctx.func) {
            stack_slot_elim::merge_single_pred_jumps(&mut ctx.func);
        }
        loop_hoist::hoist_list_headers_with_calls(&mut ctx.func, &effective_hoist_calls);
        loop_bce::eliminate_counted_loop_bounds_checks(&mut ctx.func, &effective_hoist_calls);
        loop_overflow::hoist_counted_loop_overflow_checks(&mut ctx.func, overflow_code);
        if let Some(yield_id) = preempt_yield_id {
            loop_poll::batch_loop_polls(&mut ctx.func, yield_id.as_u32());
        }
        float_regs::keep_floats_in_registers(&mut ctx.func);
        if let Some(yield_id) = preempt_yield_id {
            promote_call_free_loop_safepoints(
                codegen,
                &mut ctx.func,
                yield_id,
                &mut preempt_yield_stub,
            )?;
        }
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
    if let (Some(stub_id), Some(yield_id)) = (preempt_yield_stub, preempt_yield_id) {
        define_preempt_yield_stub(codegen, stub_id, yield_id)?;
    }
    Ok(CompiledMetadata {
        overflow_traps,
        syms,
    })
}

/// Upgrade `pith_green_maybe_yield` calls to the `CallConv::PreserveAll`
/// trampoline `__pith_safepoint_yield` strictly inside loops where it frees
/// caller-saved registers:
///
/// 1. Loops that contain zero other calls (hot or cold), such as pure scalar
///    loops, DFA scan loops, and BCE-versioned fast loops whose cold fallback
///    calls were dropped.
/// 2. Enclosing outer loops of a loop from (1) that contain no non-cold other
///    calls, so loop-invariant values live across both the inner call-free loop
///    and the outer loop back-edge stay in caller-saved registers instead of
///    spilling inside the inner loop.
///
/// Flat loops that still contain other System V calls (even cold fallback
/// calls) keep direct `pith_green_maybe_yield` calls because those other calls
/// already clobber all caller-saved registers, so promoting the safepoint alone
/// cannot free registers and can only perturb register allocator spill choices.
/// Thread-safe variant of `promote_call_free_loop_safepoints` that imports a
/// pre-declared `stub_id` directly into `func` without touching `ObjectModule`.
fn promote_call_free_loop_safepoints_with_stub(
    func: &mut Function,
    yield_id: FuncId,
    stub_id: FuncId,
) -> bool {
    let yield_idx = yield_id.as_u32();
    let is_yield_fref = |func: &Function, fref: FuncRef| -> bool {
        let ExternalName::User(name) = func.dfg.ext_funcs[fref].name else {
            return false;
        };
        let u = &func.params.user_named_funcs()[name];
        u.namespace == 0 && u.index == yield_idx
    };

    if !func.dfg.ext_funcs.keys().any(|fref| is_yield_fref(func, fref)) {
        return false;
    }

    let cfg = ControlFlowGraph::with_function(func);
    let domtree = DominatorTree::with_function(func, &cfg);
    let mut loops = LoopAnalysis::new();
    loops.compute(func, &cfg, &domtree);
    if loops.loops().next().is_none() {
        return false;
    }

    struct LoopInfo {
        has_any_other_call: bool,
        has_hot_other_call: bool,
        yields: Vec<Inst>,
    }

    let mut info_by_loop: HashMap<Loop, LoopInfo> = HashMap::new();
    for lp in loops.loops() {
        let mut info = LoopInfo {
            has_any_other_call: false,
            has_hot_other_call: false,
            yields: Vec::new(),
        };
        for block in func.layout.blocks() {
            if !loops.is_in_loop(block, lp) {
                continue;
            }
            let is_cold = func.layout.is_cold(block);
            for inst in func.layout.block_insts(block) {
                let data = &func.dfg.insts[inst];
                if !data.opcode().is_call() {
                    continue;
                }
                match *data {
                    InstructionData::Call { func_ref, .. } if is_yield_fref(func, func_ref) => {
                        info.yields.push(inst);
                    }
                    _ => {
                        info.has_any_other_call = true;
                        if !is_cold {
                            info.has_hot_other_call = true;
                        }
                    }
                }
            }
        }
        info_by_loop.insert(lp, info);
    }

    let mut promoted_loops: HashSet<Loop> = info_by_loop
        .iter()
        .filter(|(_, info)| !info.has_any_other_call)
        .map(|(&lp, _)| lp)
        .collect();
    let seeds: Vec<Loop> = promoted_loops.iter().copied().collect();
    for seed in seeds {
        let mut cur = loops.loop_parent(seed);
        while let Some(parent) = cur {
            let allow_parent = info_by_loop
                .get(&parent)
                .is_some_and(|info| !info.has_hot_other_call);
            if !allow_parent {
                break;
            }
            promoted_loops.insert(parent);
            cur = loops.loop_parent(parent);
        }
    }

    let mut to_promote: Vec<Inst> = Vec::new();
    let mut seen: HashSet<Inst> = HashSet::new();
    for lp in loops.loops() {
        if promoted_loops.contains(&lp) {
            if let Some(info) = info_by_loop.get(&lp) {
                for &inst in &info.yields {
                    if seen.insert(inst) {
                        to_promote.push(inst);
                    }
                }
            }
        }
    }

    if to_promote.is_empty() {
        return false;
    }

    let sig_ref = func.import_signature(Signature::new(
        cranelift::codegen::isa::CallConv::PreserveAll,
    ));
    let name_ref = func.declare_imported_user_function(UserExternalName {
        namespace: 0,
        index: stub_id.as_u32(),
    });
    let stub_ref = func.import_function(ExtFuncData {
        name: ExternalName::User(name_ref),
        signature: sig_ref,
        colocated: true,
        patchable: false,
    });

    for inst in to_promote {
        if let InstructionData::Call {
            ref mut func_ref, ..
        } = func.dfg.insts[inst]
        {
            *func_ref = stub_ref;
        }
    }
    true
}

fn promote_call_free_loop_safepoints(
    codegen: &mut CodeGen,
    func: &mut Function,
    yield_id: FuncId,
    preempt_yield_stub: &mut Option<FuncId>,
) -> Result<(), CompileError> {
    let yield_idx = yield_id.as_u32();
    let is_yield_fref = |func: &Function, fref: FuncRef| -> bool {
        let ExternalName::User(name) = func.dfg.ext_funcs[fref].name else {
            return false;
        };
        let u = &func.params.user_named_funcs()[name];
        u.namespace == 0 && u.index == yield_idx
    };

    if !func.dfg.ext_funcs.keys().any(|fref| is_yield_fref(func, fref)) {
        return Ok(());
    }

    let cfg = ControlFlowGraph::with_function(func);
    let domtree = DominatorTree::with_function(func, &cfg);
    let mut loops = LoopAnalysis::new();
    loops.compute(func, &cfg, &domtree);
    if loops.loops().next().is_none() {
        return Ok(());
    }

    struct LoopInfo {
        has_any_other_call: bool,
        has_hot_other_call: bool,
        yields: Vec<Inst>,
    }

    let mut info_by_loop: HashMap<Loop, LoopInfo> = HashMap::new();
    for lp in loops.loops() {
        let mut info = LoopInfo {
            has_any_other_call: false,
            has_hot_other_call: false,
            yields: Vec::new(),
        };
        for block in func.layout.blocks() {
            if !loops.is_in_loop(block, lp) {
                continue;
            }
            let is_cold = func.layout.is_cold(block);
            for inst in func.layout.block_insts(block) {
                let data = &func.dfg.insts[inst];
                if !data.opcode().is_call() {
                    continue;
                }
                match *data {
                    InstructionData::Call { func_ref, .. } if is_yield_fref(func, func_ref) => {
                        info.yields.push(inst);
                    }
                    _ => {
                        info.has_any_other_call = true;
                        if !is_cold {
                            info.has_hot_other_call = true;
                        }
                    }
                }
            }
        }
        info_by_loop.insert(lp, info);
    }

    let mut promoted_loops: HashSet<Loop> = info_by_loop
        .iter()
        .filter(|(_, info)| !info.has_any_other_call)
        .map(|(&lp, _)| lp)
        .collect();
    let seeds: Vec<Loop> = promoted_loops.iter().copied().collect();
    for seed in seeds {
        let mut cur = loops.loop_parent(seed);
        while let Some(parent) = cur {
            let allow_parent = info_by_loop
                .get(&parent)
                .is_some_and(|info| !info.has_hot_other_call);
            if !allow_parent {
                break;
            }
            promoted_loops.insert(parent);
            cur = loops.loop_parent(parent);
        }
    }

    let mut to_promote: Vec<Inst> = Vec::new();
    let mut seen: HashSet<Inst> = HashSet::new();
    for lp in loops.loops() {
        if promoted_loops.contains(&lp) {
            if let Some(info) = info_by_loop.get(&lp) {
                for &inst in &info.yields {
                    if seen.insert(inst) {
                        to_promote.push(inst);
                    }
                }
            }
        }
    }

    if to_promote.is_empty() {
        return Ok(());
    }

    let stub_id = match *preempt_yield_stub {
        Some(id) => id,
        None => {
            let id = declare_preempt_yield_stub(codegen)?;
            *preempt_yield_stub = Some(id);
            id
        }
    };
    let stub_ref = codegen.module.declare_func_in_func(stub_id, func);
    func.dfg.ext_funcs[stub_ref].colocated = true;

    for inst in to_promote {
        if let InstructionData::Call {
            ref mut func_ref, ..
        } = func.dfg.insts[inst]
        {
            *func_ref = stub_ref;
        }
    }
    Ok(())
}

/// Two-phase fixpoint analysis finding module-local user functions that cannot
/// allocate, resize, reallocate, or free any `List`, `Bytes`, or `CString`
/// header (even transitively).
///
/// Phase 1 (greatest fixpoint, release-free):
/// - no indirect calls (`call_indirect`),
/// - no `AliasRegion::Table` or unknown/atomic stores, and
/// - every direct call targets either `hoist_calls.keep_calls` or another
///   qualifying user function in the same module.
///
/// Phase 2 (monotone least fixpoint, proven-safe releases):
/// - extends the Phase 1 set with user functions whose only additional calls
///   are release calls statically proven non-freeing by
///   `loop_hoist::compute_safe_releases` (passing `0` or consuming an unmatched
///   retain credit acquired inside the function) once all of their user callees
///   are already in the proven set.
pub(super) fn collect_header_preserving_user_funcs(
    built: &[BuiltFunc],
    hoist_calls: &loop_hoist::HoistCallSets<'_>,
) -> HashSet<u32> {
    let base_keep: HashSet<u32> = hoist_calls.keep_calls.iter().copied().collect();
    let release_calls: HashSet<u32> = hoist_calls
        .release_list
        .iter()
        .chain(hoist_calls.release_bytes)
        .chain(hoist_calls.release_cstring)
        .chain(hoist_calls.release_other)
        .copied()
        .collect();
    let user_ids: HashSet<u32> = built.iter().map(|b| b.func_id.as_u32()).collect();
    let mut deps: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut candidates: HashSet<u32> = HashSet::new();
    let mut release_candidates: Vec<(usize, Vec<u32>, Vec<Inst>)> = Vec::new();

    'func: for (built_idx, item) in built.iter().enumerate() {
        let uid = item.func_id.as_u32();
        let mut user_callees: Vec<u32> = Vec::new();
        let mut release_insts: Vec<Inst> = Vec::new();
        let Some(entry) = item.func.layout.entry_block() else {
            candidates.insert(uid);
            continue;
        };
        let mut seen: HashSet<Block> = HashSet::new();
        let mut work: Vec<Block> = vec![entry];
        seen.insert(entry);
        while let Some(block) = work.pop() {
            for inst in item.func.layout.block_insts(block) {
                let data = &item.func.dfg.insts[inst];
                let op = data.opcode();
                if op.is_branch() {
                    for dest in data.branch_destination(
                        &item.func.dfg.jump_tables,
                        &item.func.dfg.exception_tables,
                    ) {
                        let succ = dest.block(&item.func.dfg.value_lists);
                        if seen.insert(succ) {
                            work.push(succ);
                        }
                    }
                }
                if op.is_call() {
                    let InstructionData::Call { func_ref, .. } = *data else {
                        continue 'func;
                    };
                    let ExternalName::User(name) = item.func.dfg.ext_funcs[func_ref].name else {
                        continue 'func;
                    };
                    let callee = &item.func.params.user_named_funcs()[name];
                    if callee.namespace != 0 {
                        continue 'func;
                    }
                    if base_keep.contains(&callee.index) {
                        continue;
                    }
                    if release_calls.contains(&callee.index) {
                        release_insts.push(inst);
                        continue;
                    }
                    if user_ids.contains(&callee.index) {
                        user_callees.push(callee.index);
                    } else {
                        continue 'func;
                    }
                } else if op.can_store() {
                    match *data {
                        InstructionData::StackStore { .. } => {}
                        InstructionData::Store { flags, .. }
                        | InstructionData::StoreNoOffset { flags, .. } => {
                            if flags.alias_region() == Some(AliasRegion::Table) {
                                continue 'func;
                            }
                        }
                        _ => continue 'func,
                    }
                }
            }
        }
        if release_insts.is_empty() {
            candidates.insert(uid);
            if !user_callees.is_empty() {
                deps.insert(uid, user_callees);
            }
        } else {
            release_candidates.push((built_idx, user_callees, release_insts));
        }
    }

    loop {
        let drop_ids: Vec<u32> = candidates
            .iter()
            .copied()
            .filter(|uid| {
                deps.get(uid)
                    .is_some_and(|callees| callees.iter().any(|c| !candidates.contains(c)))
            })
            .collect();
        if drop_ids.is_empty() {
            break;
        }
        for uid in drop_ids {
            candidates.remove(&uid);
        }
    }

    // Phase 2: inductively admit functions whose user callees are already in
    // `candidates` and whose every release instruction is statically proven
    // non-freeing.
    if !release_candidates.is_empty() {
        for _ in 0..8 {
            let probe_calls = loop_hoist::HoistCallSets {
                extra_keep_calls: (!candidates.is_empty()).then_some(&candidates),
                ..*hoist_calls
            };
            let mut promoted: Vec<u32> = Vec::new();
            let mut remaining: Vec<(usize, Vec<u32>, Vec<Inst>)> = Vec::new();
            for (built_idx, user_callees, release_insts) in release_candidates {
                if !user_callees.iter().all(|c| candidates.contains(c)) {
                    remaining.push((built_idx, user_callees, release_insts));
                    continue;
                }
                let item = &built[built_idx];
                let safe = loop_hoist::compute_safe_releases(&item.func, &probe_calls);
                if release_insts.iter().all(|inst| safe.contains(inst)) {
                    promoted.push(item.func_id.as_u32());
                }
            }
            release_candidates = remaining;
            if promoted.is_empty() {
                break;
            }
            candidates.extend(promoted);
        }
    }
    candidates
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
    let caller_is_recursive = is_self_recursive(&ctx.func, func_id);
    let mut inlined_gvs: Vec<Option<UserExternalName>> = Vec::new();
    let mut inlined_locs: Vec<(usize, RelSourceLoc)> = Vec::new();
    let inliner = SmallFnInliner {
        caller: func_id,
        caller_is_recursive,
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
    let mut hot_insts = 0usize;
    let mut total_insts = 0usize;
    for block in func.layout.blocks() {
        let n = func.layout.block_insts(block).count();
        total_insts += n;
        if total_insts > INLINE_MAX_INSTS * 3 {
            return false;
        }
        if !func.layout.is_cold(block) {
            hot_insts += n;
            if hot_insts > INLINE_MAX_INSTS {
                return false;
            }
        }
    }
    true
}

/// Whether `func` directly calls itself. Self-recursive callers keep a tighter
/// inlining budget so their stack frame does not grow and shrink max recursion depth.
fn is_self_recursive(func: &Function, caller: FuncId) -> bool {
    for ext in func.dfg.ext_funcs.values() {
        let ExternalName::User(name_ref) = ext.name else {
            continue;
        };
        let name = &func.params.user_named_funcs()[name_ref];
        if name.namespace == 0 && FuncId::from_u32(name.index) == caller {
            return true;
        }
    }
    false
}

/// Directs Cranelift's inliner: a direct call to a small Pith function is
/// inlined, everything else keeps its call.
struct SmallFnInliner<'a> {
    caller: FuncId,
    caller_is_recursive: bool,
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
                if self.caller_is_recursive {
                    return InlineCommand::KeepCall;
                }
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
