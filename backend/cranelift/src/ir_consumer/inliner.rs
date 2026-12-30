//! Post-lowering small-function inlining, post-inline cleanup, function
//! compilation, and verifier diagnostics.

use super::arith::OVERFLOW_TRAP_CODE;
use super::instrumentation::{declare_preempt_yield_stub, define_preempt_yield_stub};
use super::post_passes::{
    atomics::{self, Atomic},
    float_regs, loop_bce, loop_hoist, loop_overflow, loop_poll, range_check,
    select_fold, stack_slot_elim,
};
use super::symtab::{collect_compiled_sym, CompiledSym, InlinedLine};
use pith_backend_shared::ir_symbols::INIT_GLOBALS;
use crate::{CodeGen, CompileError};
use cranelift::codegen::dominator_tree::DominatorTree;
use cranelift::codegen::flowgraph::ControlFlowGraph;
use cranelift::codegen::ir::{
    AliasRegion, ExtFuncData, ExternalName, FuncRef, Function, GlobalValue, GlobalValueData, Inst,
    InstructionData, SourceLoc, TrapCode, UserExternalName,
};
use cranelift::codegen::loop_analysis::{Loop, LoopAnalysis};
use cranelift::codegen::traversals::Dfs;
use cranelift::prelude::*;
use cranelift_module::{FuncId, Module, ModuleReloc};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Callees with more hot (non-cold) instructions than this keep their call.
/// Sized to keep small std wrappers around magic-checked fast paths and
/// 1-2 line arithmetic helpers eligible for inlining while excluding cold
/// fallback/trap blocks from the budget.
const INLINE_MAX_INSTS: usize = 48;

/// Callees with more bytes of stack slots than this keep their call, because the
/// caller's frame gets a copy of the slots for each call.
const INLINE_MAX_SLOT_BYTES: u32 = 256;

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

/// A small function whose calls may be replaced by copies of its code.
pub(super) struct InlineBody {
    func: Function,
    global_names: Vec<Option<UserExternalName>>,
    /// The line of each instruction, in the order Cranelift's inliner copies them.
    lines: Vec<u32>,
}

pub(super) type InlineBodies = HashMap<FuncId, InlineBody>;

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

/// Run all post-inlining CLIF optimization passes in canonical order so parallel
/// and sequential compilation execute the exact same pipeline.
fn run_post_inline_passes(
    func: &mut Function,
    did_inline: bool,
    effective_hoist_calls: &loop_hoist::HoistCallSets<'_>,
    overflow_code: TrapCode,
    preempt_yield_id: Option<FuncId>,
    atomic_calls: &HashMap<u32, Atomic>,
) {
    // After inlining, collapse straight-line single-predecessor jump chains
    // left by Cranelift's inliner, eliminate dead header/env stores on
    // non-escaping stack closures/tuples, and hoist loop-invariant list
    // header reads.
    if did_inline {
        stack_slot_elim::merge_single_pred_jumps(func);
    }
    stack_slot_elim::elim_dead_stack_slots(func);
    select_fold::fold_pure_diamonds(func);
    range_check::fuse_range_checks(func);
    loop_hoist::hoist_list_headers_with_calls(func, effective_hoist_calls);
    loop_bce::eliminate_counted_loop_bounds_checks(func, effective_hoist_calls);
    loop_overflow::hoist_counted_loop_overflow_checks(func, overflow_code);
    if let Some(yield_id) = preempt_yield_id {
        loop_poll::batch_loop_polls(func, yield_id.as_u32());
    }
    float_regs::keep_floats_in_registers(func);
    atomics::inline_atomics(func, atomic_calls);
}

#[allow(clippy::too_many_arguments)]
fn compile_one_built_function(
    item: BuiltFunc,
    isa: &dyn cranelift::codegen::isa::TargetIsa,
    bodies: &InlineBodies,
    effective_hoist_calls: &loop_hoist::HoistCallSets<'_>,
    preempt_yield_id: Option<FuncId>,
    atomic_calls: &HashMap<u32, Atomic>,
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
    let inlined = inline_small_callees(&mut ctx, func_id, &func_name, bodies, enabled)?;
    run_post_inline_passes(
        &mut ctx.func,
        inlined.is_some(),
        effective_hoist_calls,
        overflow_code,
        preempt_yield_id,
        atomic_calls,
    );
    if let (Some(yield_id), Some(stub_id)) = (preempt_yield_id, preempt_stub_id) {
        if promote_call_free_loop_safepoints(&mut ctx.func, yield_id, |func: &mut Function| {
            let sig_ref = func.import_signature(Signature::new(
                cranelift::codegen::isa::CallConv::PreserveAll,
            ));
            let name_ref = func.declare_imported_user_function(UserExternalName {
                namespace: 0,
                index: stub_id.as_u32(),
            });
            Ok(func.import_function(ExtFuncData {
                name: ExternalName::User(name_ref),
                signature: sig_ref,
                colocated: true,
                patchable: false,
            }))
        })? {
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
    let sym = collect_compiled_sym(func_id, &func_name, display_name, def_loc, inlined, code);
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
    atomic_calls: &HashMap<u32, Atomic>,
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
                                atomic_calls,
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
        let inlined = inline_small_callees(&mut ctx, func_id, &func_name, &bodies, enabled)?;
        run_post_inline_passes(
            &mut ctx.func,
            inlined.is_some(),
            &effective_hoist_calls,
            overflow_code,
            preempt_yield_id,
            atomic_calls,
        );
        if let Some(yield_id) = preempt_yield_id {
            promote_call_free_loop_safepoints(&mut ctx.func, yield_id, |func: &mut Function| {
                let stub_id = match preempt_yield_stub {
                    Some(id) => id,
                    None => {
                        let id = declare_preempt_yield_stub(codegen)?;
                        preempt_yield_stub = Some(id);
                        id
                    }
                };
                let stub_ref = codegen.module.declare_func_in_func(stub_id, func);
                func.dfg.ext_funcs[stub_ref].colocated = true;
                Ok(stub_ref)
            })?;
        }
        define_built_function(codegen, func_id, &func_name, &mut ctx)?;

        if let Some(code) = ctx.compiled_code() {
            for trap in code.buffer.traps() {
                if trap.code == overflow_code {
                    overflow_traps.push((func_id, trap.offset));
                }
            }
            if let Some(sym) =
                collect_compiled_sym(func_id, &func_name, display_name, def_loc, inlined, code)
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
///
/// `resolve_stub` is invoked only when at least one safepoint is promoted, so
/// sequential compilation can declare the stub lazily while parallel workers
/// import a pre-declared `FuncId` directly without touching `ObjectModule`.
fn promote_call_free_loop_safepoints(
    func: &mut Function,
    yield_id: FuncId,
    resolve_stub: impl FnOnce(&mut Function) -> Result<FuncRef, CompileError>,
) -> Result<bool, CompileError> {
    let yield_idx = yield_id.as_u32();
    let is_yield_fref = |func: &Function, fref: FuncRef| -> bool {
        let ExternalName::User(name) = func.dfg.ext_funcs[fref].name else {
            return false;
        };
        let u = &func.params.user_named_funcs()[name];
        u.namespace == 0 && u.index == yield_idx
    };

    if !func.dfg.ext_funcs.keys().any(|fref| is_yield_fref(func, fref)) {
        return Ok(false);
    }
    // on aarch64 the trampoline keeps only the lower half of a vector register
    if cfg!(target_arch = "aarch64") && func.dfg.values().any(|value| func.dfg.value_type(value).is_vector()) {
        return Ok(false);
    }

    let cfg = ControlFlowGraph::with_function(func);
    let domtree = DominatorTree::with_function(func, &cfg);
    let mut loops = LoopAnalysis::new();
    loops.compute(func, &cfg, &domtree);
    if loops.loops().next().is_none() {
        return Ok(false);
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
        return Ok(false);
    }

    let stub_ref = resolve_stub(func)?;
    for inst in to_promote {
        if let InstructionData::Call {
            ref mut func_ref, ..
        } = func.dfg.insts[inst]
        {
            *func_ref = stub_ref;
        }
    }
    Ok(true)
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

pub(super) fn collect_inline_bodies(codegen: &mut CodeGen, built: &[BuiltFunc]) -> InlineBodies {
    let mut bodies: InlineBodies = HashMap::new();
    for item in built {
        if !is_inline_candidate(&item.func_name, &item.func) {
            continue;
        }
        let mut ctx = codegen.module.make_context();
        ctx.func = item.func.clone();
        if ctx.legalize(codegen.module.isa()).is_ok() {
            let global_names: Vec<Option<UserExternalName>> = ctx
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
            let lines = Dfs::new()
                .pre_order_iter(&ctx.func)
                .flat_map(|block| ctx.func.layout.block_insts(block))
                .map(|inst| line_of(&ctx.func, inst))
                .collect();
            bodies.insert(item.func_id, InlineBody { func: ctx.func, global_names, lines });
        }
    }
    bodies
}

/// The packed source line of an instruction, or 0.
fn line_of(func: &Function, inst: Inst) -> u32 {
    let loc = func.srcloc(inst);
    if loc.is_default() { 0 } else { loc.bits() }
}

/// Replace calls of small functions by copies of their code. Returns the lines the
/// copies stand for, or none when there is no such call.
pub(super) fn inline_small_callees(
    ctx: &mut cranelift::codegen::Context,
    func_id: FuncId,
    func_name: &str,
    bodies: &InlineBodies,
    enabled: bool,
) -> Result<Option<Vec<InlinedLine>>, CompileError> {
    if !enabled || bodies.is_empty() || !calls_any_inline_candidate(&ctx.func, func_id, bodies) {
        return Ok(None);
    }
    let gv_len_before = ctx.func.global_values.len();
    let caller_is_recursive = is_self_recursive(&ctx.func, func_id);
    let mut calls: Vec<InlinedCall> = Vec::new();
    let inliner = SmallFnInliner {
        caller: func_id,
        caller_is_recursive,
        bodies,
        calls: &mut calls,
    };
    ctx.inline(inliner).map_err(|e| {
        CompileError::ModuleError(format!("IR consumer: inlining into {func_name}: {e}"))
    })?;
    let inlined = locate_inlined_code(&mut ctx.func, func_name, &calls, bodies)?;
    fixup_inlined_global_values(&mut ctx.func, func_name, gv_len_before, &calls, bodies)?;
    Ok(Some(inlined))
}

/// Cranelift's inliner leaves the copied instructions without a source location. Give each
/// the line of its original, together with the line of the call.
fn locate_inlined_code(
    func: &mut Function,
    func_name: &str,
    calls: &[InlinedCall],
    bodies: &InlineBodies,
) -> Result<Vec<InlinedLine>, CompileError> {
    let mut inlined: Vec<InlinedLine> = Vec::new();
    for (i, call) in calls.iter().enumerate() {
        let lines = &bodies[&call.callee].lines;
        let end = calls.get(i + 1).map_or(func.dfg.num_insts(), |next| next.first_inst);
        if end - call.first_inst != lines.len() {
            return Err(CompileError::ModuleError(format!(
                "IR consumer: inlined instruction count mismatch in {func_name} ({} != {})",
                end - call.first_inst,
                lines.len()
            )));
        }
        for (copy, &line) in (call.first_inst..end).zip(lines) {
            let place = InlinedLine { callee: call.callee, line, call_line: call.line };
            if inlined.last() != Some(&place) {
                inlined.push(place);
            }
            // past the last index, a trace lacks the frame of the callee
            let location = InlinedLine::location(inlined.len() - 1).unwrap_or(SourceLoc::new(call.line));
            func.set_srcloc(Inst::from_u32(copy as u32), location);
        }
    }
    Ok(inlined)
}

/// Cranelift's inliner clones `GlobalValueData::Symbol` verbatim without
/// remapping `ExternalName::User` into the caller's user name table; fix up
/// every newly appended symbol global in order.
fn fixup_inlined_global_values(
    func: &mut Function,
    func_name: &str,
    gv_len_before: usize,
    calls: &[InlinedCall],
    bodies: &InlineBodies,
) -> Result<(), CompileError> {
    let inlined_gvs: Vec<&Option<UserExternalName>> =
        calls.iter().flat_map(|call| &bodies[&call.callee].global_names).collect();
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
            let caller_ref = func.declare_imported_user_function(uname.clone());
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

/// Whether calls to this function may be inlined: small, in its code and in its
/// frame, and not one of the entry points the runtime calls by name.
pub(super) fn is_inline_candidate(name: &str, func: &Function) -> bool {
    if name == "main" || name.starts_with(INIT_GLOBALS) {
        return false;
    }
    if func.sized_stack_slots.values().map(|slot| slot.size).sum::<u32>() > INLINE_MAX_SLOT_BYTES {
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

/// A call that was replaced by a copy of the callee's code.
struct InlinedCall {
    callee: FuncId,
    /// The number of the first copied instruction. The others follow it.
    first_inst: usize,
    /// The packed source line of the call.
    line: u32,
}

/// Directs Cranelift's inliner: a direct call to a small Pith function is
/// inlined, everything else keeps its call.
struct SmallFnInliner<'a> {
    caller: FuncId,
    caller_is_recursive: bool,
    bodies: &'a InlineBodies,
    calls: &'a mut Vec<InlinedCall>,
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
            Some(body) => {
                if self.caller_is_recursive {
                    return InlineCommand::KeepCall;
                }
                self.calls.push(InlinedCall {
                    callee: id,
                    first_inst: caller.dfg.num_insts(),
                    line: line_of(caller, call_inst),
                });
                InlineCommand::Inline {
                    callee: std::borrow::Cow::Borrowed(&body.func),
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
