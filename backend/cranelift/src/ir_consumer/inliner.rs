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
use crate::ir::symbols::INIT_GLOBALS;
use crate::{CodeGen, CompileError};
use cranelift::codegen::control::ControlPlane;
use cranelift::codegen::dominator_tree::DominatorTree;
use cranelift::codegen::flowgraph::ControlFlowGraph;
use cranelift::codegen::ir::{
    AliasRegion, ExtFuncData, ExternalName, FuncRef, Function, GlobalValue, GlobalValueData, Inst,
    InstructionData, SourceLoc, TrapCode, UserExternalName,
};
use cranelift::codegen::isa::{CallConv, TargetIsa};
use cranelift::codegen::loop_analysis::{Loop, LoopAnalysis};
use cranelift::codegen::traversals::Dfs;
use cranelift::codegen::{CodegenError, Context};
use cranelift::prelude::*;
use cranelift_module::{FuncId, Module, ModuleReloc};
use pith_backend_shared::options::CompileOptions;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};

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
struct InlineBody {
    func: Function,
    global_names: Vec<Option<UserExternalName>>,
    /// The line of each instruction, in the order Cranelift's inliner copies them.
    lines: Vec<u32>,
}

type InlineBodies = HashMap<FuncId, InlineBody>;

/// The machine code of a function, and what goes with it into the object.
struct CompiledFunc {
    func_id: FuncId,
    func_name: String,
    alignment: u64,
    bytes: Vec<u8>,
    relocs: Vec<ModuleReloc>,
    overflow_traps: Vec<(FuncId, u32)>,
    sym: Option<CompiledSym>,
}

/// The way of a function from its CLIF to machine code, and what the way needs that is the
/// same for all functions of the module.
struct Pipeline<'a> {
    bodies: InlineBodies,
    hoist_calls: loop_hoist::HoistCallSets<'a>,
    atomic_calls: &'a HashMap<u32, Atomic>,
    preempt_yield_id: Option<FuncId>,
}

/// A function that is ready to become machine code.
struct Optimized {
    func_id: FuncId,
    func_name: String,
    display_name: String,
    def_loc: u32,
    ctx: Context,
    inlined: Option<Vec<InlinedLine>>,
}

impl Pipeline<'_> {
    /// Inline the small functions that a function calls, and run every pass that follows.
    /// `yield_stub` says which function `__pith_safepoint_yield` is, for a loop that calls it.
    fn optimize(
        &self,
        built: BuiltFunc,
        yield_stub: impl FnOnce() -> Result<FuncId, CompileError>,
    ) -> Result<Optimized, CompileError> {
        let BuiltFunc { func_id, func_name, display_name, def_loc, func } = built;
        let mut ctx = Context::for_function(func);
        let inlined = inline_small_callees(&mut ctx, func_id, &func_name, &self.bodies)?;
        let func = &mut ctx.func;
        // Cranelift's inliner leaves chains of jumps, and the passes see through straight
        // code only.
        if inlined.is_some() {
            stack_slot_elim::merge_single_pred_jumps(func);
        }
        stack_slot_elim::elim_dead_stack_slots(func);
        select_fold::fold_pure_diamonds(func);
        range_check::fuse_range_checks(func);
        loop_hoist::hoist_list_headers_with_calls(func, &self.hoist_calls);
        loop_bce::eliminate_counted_loop_bounds_checks(func, &self.hoist_calls);
        loop_overflow::hoist_counted_loop_overflow_checks(func, TrapCode::unwrap_user(OVERFLOW_TRAP_CODE));
        if let Some(yield_id) = self.preempt_yield_id {
            loop_poll::batch_loop_polls(func, yield_id.as_u32());
        }
        float_regs::keep_floats_in_registers(func);
        atomics::inline_atomics(func, self.atomic_calls);
        if let Some(yield_id) = self.preempt_yield_id {
            promote_call_free_loop_safepoints(func, yield_id, yield_stub)?;
        }
        Ok(Optimized { func_id, func_name, display_name, def_loc, ctx, inlined })
    }
}

impl Optimized {
    /// Compile the function. An error names the instructions that the verifier rejects.
    fn compile(mut self, isa: &dyn TargetIsa) -> Result<CompiledFunc, CompileError> {
        if let Err(e) = self.ctx.compile(isa, &mut ControlPlane::default()) {
            let message = e.inner.to_string();
            let detail = match &e.inner {
                CodegenError::Verifier(errors) => {
                    errors.0.iter().map(|err| format!("  {err}")).collect::<Vec<_>>().join("\n")
                }
                other => format!("  {other}"),
            };
            let (name, ir) = (&self.func_name, self.ctx.func.display());
            eprintln!("IR consumer verifier error in '{name}':\n{detail}\nIR:\n{ir}");
            return Err(CompileError::ModuleError(format!("IR consumer: {message}\n{detail}")));
        }
        let code = self.ctx.compiled_code().ok_or_else(|| {
            CompileError::ModuleError(format!("IR consumer: no code after compiling '{}'", self.func_name))
        })?;
        let overflows = code.buffer.traps().iter().filter(|trap| trap.code == TrapCode::unwrap_user(OVERFLOW_TRAP_CODE));
        let relocs = code.buffer.relocs().iter();
        Ok(CompiledFunc {
            func_id: self.func_id,
            alignment: code.buffer.alignment as u64,
            bytes: code.buffer.data().to_vec(),
            relocs: relocs.map(|reloc| ModuleReloc::from_mach_reloc(reloc, &self.ctx.func, self.func_id)).collect(),
            overflow_traps: overflows.map(|trap| (self.func_id, trap.offset)).collect(),
            sym: collect_compiled_sym(self.func_id, &self.func_name, self.display_name, self.def_loc, self.inlined, code),
            func_name: self.func_name,
        })
    }
}

/// How many functions a module needs for each thread that compiles them.
const FUNCS_PER_THREAD: usize = 8;

/// Most threads that compile the functions of a module.
const MAX_THREADS: usize = 16;

/// How many functions a thread takes at a time.
const FUNCS_PER_TURN: usize = 4;

/// Define every built function: inline the small functions it calls, run the other passes
/// and compile it. Returns the overflow trap sites, and the symbol and the lines of each
/// function.
///
/// A module of some size is compiled on several threads. The functions go into the object in
/// the order of `built` either way.
pub(super) fn define_with_inlining(
    codegen: &mut CodeGen,
    built: Vec<BuiltFunc>,
    hoist_calls: &loop_hoist::HoistCallSets<'_>,
    preempt_yield_id: Option<FuncId>,
    atomic_calls: &HashMap<u32, Atomic>,
    options: &CompileOptions,
) -> Result<CompiledMetadata, CompileError> {
    let user_keep_calls = collect_header_preserving_user_funcs(&built, hoist_calls);
    let pipeline = Pipeline {
        bodies: if options.inline_small_fns { collect_inline_bodies(codegen, &built) } else { HashMap::new() },
        hoist_calls: loop_hoist::HoistCallSets {
            extra_keep_calls: (!user_keep_calls.is_empty()).then_some(&user_keep_calls),
            ..*hoist_calls
        },
        atomic_calls,
        preempt_yield_id,
    };
    let most_threads = MAX_THREADS.min(built.len() / FUNCS_PER_THREAD);
    let threads = most_threads.min(options.cores);

    // threads can't declare the stub, so a module that is large enough for them always has it,
    // also on one core. a small module has it only when a loop calls it.
    let mut yield_stub = None;
    if most_threads > 1 && preempt_yield_id.is_some() {
        yield_stub = Some(declare_preempt_yield_stub(codegen)?);
    }
    let compiled = if threads > 1 {
        let stub = || yield_stub.ok_or_else(|| CompileError::ModuleError("IR consumer: no stub to yield with".into()));
        let isa = codegen.module.isa();
        in_parallel(built, threads, |function| pipeline.optimize(function, stub)?.compile(isa))?
    } else {
        let mut compiled = Vec::with_capacity(built.len());
        for function in built {
            let optimized = pipeline.optimize(function, || match yield_stub {
                Some(id) => Ok(id),
                None => Ok(*yield_stub.insert(declare_preempt_yield_stub(codegen)?)),
            })?;
            compiled.push(optimized.compile(codegen.module.isa()));
        }
        compiled
    };

    let mut overflow_traps: Vec<(FuncId, u32)> = Vec::new();
    let mut syms: Vec<CompiledSym> = Vec::with_capacity(compiled.len());
    for function in compiled {
        let function = function?;
        codegen
            .module
            .define_function_bytes(function.func_id, function.alignment, &function.bytes, &function.relocs)
            .map_err(|e| CompileError::ModuleError(format!("IR consumer: cannot define '{}': {e}", function.func_name)))?;
        overflow_traps.extend(function.overflow_traps);
        syms.extend(function.sym);
    }
    if let (Some(stub_id), Some(yield_id)) = (yield_stub, preempt_yield_id) {
        define_preempt_yield_stub(codegen, stub_id, yield_id)?;
    }
    Ok(CompiledMetadata { overflow_traps, syms })
}

/// Do `work` for every item on several threads. The results are in the order of the items.
fn in_parallel<T: Send, R: Send>(
    items: Vec<T>,
    threads: usize,
    work: impl Fn(T) -> R + Sync,
) -> Result<Vec<R>, CompileError> {
    let queue = Mutex::new(items.into_iter().enumerate());
    let take_turns = || {
        let mut done = Vec::new();
        loop {
            let turn: Vec<(usize, T)> =
                queue.lock().unwrap_or_else(PoisonError::into_inner).by_ref().take(FUNCS_PER_TURN).collect();
            if turn.is_empty() {
                return done;
            }
            done.extend(turn.into_iter().map(|(at, item)| (at, work(item))));
        }
    };
    let done = std::thread::scope(|scope| {
        let running: Vec<_> = (0..threads).map(|_| scope.spawn(take_turns)).collect();
        running.into_iter().map(|thread| thread.join()).collect::<Result<Vec<_>, _>>()
    });
    let done = done.map_err(|_| CompileError::ModuleError("IR consumer: a thread that compiles functions panicked".into()))?;
    let mut done: Vec<(usize, R)> = done.into_iter().flatten().collect();
    done.sort_unstable_by_key(|&(at, _)| at);
    Ok(done.into_iter().map(|(_, result)| result).collect())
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
/// `yield_stub` is asked for the trampoline only when there is a loop to upgrade.
fn promote_call_free_loop_safepoints(
    func: &mut Function,
    yield_id: FuncId,
    yield_stub: impl FnOnce() -> Result<FuncId, CompileError>,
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
    // on aarch64 the trampoline keeps only the lower half of a vector register
    if cfg!(target_arch = "aarch64") && func.dfg.values().any(|value| func.dfg.value_type(value).is_vector()) {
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

    let signature = func.import_signature(Signature::new(CallConv::PreserveAll));
    let stub = UserExternalName { namespace: 0, index: yield_stub()?.as_u32() };
    let name = ExternalName::User(func.declare_imported_user_function(stub));
    let stub_ref = func.import_function(ExtFuncData { name, signature, colocated: true, patchable: false });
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
fn inline_small_callees(
    ctx: &mut Context,
    func_id: FuncId,
    func_name: &str,
    bodies: &InlineBodies,
) -> Result<Option<Vec<InlinedLine>>, CompileError> {
    if bodies.is_empty() || !calls_any_inline_candidate(&ctx.func, func_id, bodies) {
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
