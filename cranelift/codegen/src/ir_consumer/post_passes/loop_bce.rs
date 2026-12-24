//! Counted-loop bounds check elimination (BCE) via guarded loop versioning.
//!
//! After `loop_hoist` hoists list and bytes header loads into the preheader of
//! a header-preserving inner loop, every inline `list[i]`, `list[i] = v`, and
//! `bytes[i]` still performs an unsigned bounds compare (`icmp ult idx, limit`
//! or `icmp uge idx, limit`) branching to a cold fallback call on every
//! iteration.
//!
//! For small innermost counted loops (`iv` starting at `start`, stepping by
//! `+1` on every back-edge, bounded by loop-invariant `bound` via `iv < bound`
//! or `iv <= bound`), this pass:
//! 1. Finds all unsigned bounds checks against a loop-invariant `limit` where
//!    `idx = iv + d` for a constant offset `d`.
//! 2. Emits a preheader guard checking once that the loop enters, `iv + 1`
//!    cannot wrap, `start + d` and `max_iv + d` do not signed-overflow,
//!    `start + d >= 0`, and `(max_iv + d) <u limit` for every check.
//! 3. Clones the reachable fast path of the loop with those bounds checks
//!    replaced by unconditional jumps (dropping the cold slow blocks from the
//!    fast loop and collapsing the fast body via `merge_single_pred_jumps`).
//! 4. Routes to the original unmodified loop whenever the preheader guard
//!    fails, preserving exact iteration side effects and trap behavior on any
//!    out-of-bounds access, invalid handle, or tagged-list fallback.

use cranelift::codegen::cursor::{Cursor, FuncCursor};
use cranelift::codegen::dominator_tree::DominatorTree;
use cranelift::codegen::flowgraph::ControlFlowGraph;
use cranelift::codegen::ir::condcodes::{CondCode, IntCC};
use cranelift::codegen::ir::instructions::BlockArg;
use cranelift::codegen::ir::{
    Block, Function, Inst, InstBuilder, InstructionData, Opcode, Type, Value, ValueDef, types,
};
use cranelift::codegen::loop_analysis::{Loop, LoopAnalysis};
use std::collections::{HashMap, HashSet, VecDeque};

use super::loop_hoist::{
    HoistCallSets, calls_out, const_i64, function_trivial_copies, is_pure, loop_copies,
    releases_something, resolve_copy, safe_releases_in, single_entry,
};
use super::stack_slot_elim;

/// Maximum number of blocks in a loop eligible for fast/slow versioning.
const MAX_LOOP_BLOCKS: usize = 48;

/// Maximum total instructions in a loop eligible for fast/slow versioning.
const MAX_LOOP_INSTS: usize = 320;

/// Most blocks of a loop for each check its copy drops. A check that passes is
/// cheap, and choosing between the two copies costs something on every entry:
/// in a long, branchy body run a few times over it does not pay (protobuf
/// encoding has one of 46 blocks for one check, and lost 4%). A scan that puts
/// each character in one of a few classes is about 20 blocks, and there it does.
const MAX_BLOCKS_PER_CHECK: usize = 24;

/// Maximum recursion depth when hoisting pure loop-invariant limit expressions.
const MAX_PURE_DEPTH: usize = 8;

/// Maximum number of distinct `(offset, limit)` guard predicates per loop.
const MAX_GUARDS: usize = 16;

/// Maximum versioning iterations per function (guards against runaway growth).
const MAX_VERSIONED_LOOPS: usize = 16;

/// Whether `v` is the 0 or 1 of a compare, widened to a word.
fn is_widened_flag(func: &Function, copies: &HashMap<Value, Value>, v: Value) -> bool {
    let inst_of = |v: Value| match func.dfg.value_def(resolve_copy(func, copies, v)) {
        ValueDef::Result(inst, _) => Some(func.dfg.insts[inst]),
        ValueDef::Param(..) | ValueDef::Union(..) => None,
    };
    let Some(InstructionData::Unary {
        opcode: Opcode::Uextend,
        arg,
    }) = inst_of(v)
    else {
        return false;
    };
    matches!(
        inst_of(arg),
        Some(InstructionData::IntCompare { .. } | InstructionData::IntCompareImm { .. })
    )
}

/// Unwrap boolean comparisons produced by lowering (`icmp`, optional `uextend`,
/// optional `icmp_imm eq/ne ..., 0`) into `(cc, lhs, rhs)` representing the
/// predicate that evaluates to true when `cond != 0` (if `want_true`) or when
/// `cond == 0` (if `!want_true`).
pub(super) fn decode_bool_cmp(
    func: &Function,
    copies: &HashMap<Value, Value>,
    mut cond: Value,
    mut want_true: bool,
) -> Option<(IntCC, Value, Value)> {
    for _ in 0..4 {
        cond = resolve_copy(func, copies, cond);
        let ValueDef::Result(inst, _) = func.dfg.value_def(cond) else {
            return None;
        };
        match func.dfg.insts[inst] {
            InstructionData::IntCompareImm {
                opcode: Opcode::IcmpImm,
                cond: IntCC::Equal,
                arg,
                imm,
            } if i64::from(imm) == 0 => {
                cond = arg;
                want_true = !want_true;
            }
            InstructionData::IntCompareImm {
                opcode: Opcode::IcmpImm,
                cond: IntCC::NotEqual,
                arg,
                imm,
            } if i64::from(imm) == 0 => {
                cond = arg;
            }
            InstructionData::Unary {
                opcode: Opcode::Uextend | Opcode::Sextend,
                arg,
            } => {
                cond = arg;
            }
            // `icmp_imm eq/ne flag, 0` as an inlined body spells it: its CLIF
            // is kept after legalization, which has no compare with an
            // immediate
            InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond: cc @ (IntCC::Equal | IntCC::NotEqual),
                args: [flag, zero],
            } if is_widened_flag(func, copies, flag)
                && const_i64(func, copies, zero) == Some(0) =>
            {
                cond = flag;
                want_true ^= cc == IntCC::Equal;
            }
            InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond: cc,
                args: [lhs, rhs],
            } => {
                let effective = if want_true { cc } else { cc.complement() };
                return Some((
                    effective,
                    resolve_copy(func, copies, lhs),
                    resolve_copy(func, copies, rhs),
                ));
            }
            InstructionData::IntCompareImm {
                opcode: Opcode::IcmpImm,
                ..
            } => return None,
            _ => return None,
        }
    }
    None
}

/// Return `Some(d)` if `v` equals `iv + d` (for constant `d: i64`).
pub(super) fn match_affine_iv(
    func: &Function,
    copies: &HashMap<Value, Value>,
    v: Value,
    iv: Value,
) -> Option<i64> {
    let v = resolve_copy(func, copies, v);
    if v == iv {
        return Some(0);
    }
    let ValueDef::Result(inst, res_idx) = func.dfg.value_def(v) else {
        return None;
    };
    if res_idx != 0 {
        return None;
    }
    match func.dfg.insts[inst] {
        InstructionData::BinaryImm64 {
            opcode: Opcode::IaddImm,
            arg,
            imm,
        } => (resolve_copy(func, copies, arg) == iv).then_some(i64::from(imm)),
        InstructionData::Binary {
            opcode: Opcode::Iadd | Opcode::SaddOverflow,
            args: [a, b],
        } => {
            if resolve_copy(func, copies, a) == iv {
                const_i64(func, copies, b)
            } else if resolve_copy(func, copies, b) == iv {
                const_i64(func, copies, a)
            } else {
                None
            }
        }
        InstructionData::Binary {
            opcode: Opcode::Isub | Opcode::SsubOverflow,
            args: [a, b],
        } => {
            if resolve_copy(func, copies, a) == iv {
                let c = const_i64(func, copies, b)?;
                c.checked_neg()
            } else {
                None
            }
        }
        _ => None,
    }
}

pub(super) fn value_def_block(func: &Function, v: Value) -> Option<Block> {
    match func.dfg.value_def(func.dfg.resolve_aliases(v)) {
        ValueDef::Result(inst, _) => func.layout.inst_block(inst),
        ValueDef::Param(block, _) => Some(block),
        _ => None,
    }
}

/// Whether `v` is defined outside `lp` or can be cloned as a pure tree of
/// single-result instructions into the loop preheader without side effects.
fn is_pure_loop_invariant(
    func: &Function,
    loops: &LoopAnalysis,
    lp: Loop,
    copies: &HashMap<Value, Value>,
    v: Value,
    depth: usize,
) -> bool {
    if depth > MAX_PURE_DEPTH {
        return false;
    }
    let v = resolve_copy(func, copies, v);
    let Some(blk) = value_def_block(func, v) else {
        return false;
    };
    if !loops.is_in_loop(blk, lp) {
        return true;
    }
    let ValueDef::Result(inst, _) = func.dfg.value_def(v) else {
        return false;
    };
    if !is_pure(func, inst) || matches!(func.dfg.insts[inst], InstructionData::MultiAry { .. }) {
        return false;
    }
    func.dfg
        .inst_values(inst)
        .all(|arg| is_pure_loop_invariant(func, loops, lp, copies, arg, depth + 1))
}

/// Ensure a verified pure loop-invariant value is available before `entry_term`
/// by cloning any in-loop pure defining instructions right before `entry_term`.
fn materialize_in_entry(
    func: &mut Function,
    loops: &LoopAnalysis,
    lp: Loop,
    copies: &HashMap<Value, Value>,
    entry_term: Inst,
    v: Value,
    cache: &mut HashMap<Value, Value>,
) -> Value {
    let v = resolve_copy(func, copies, v);
    if let Some(&mapped) = cache.get(&v) {
        return mapped;
    }
    let Some(blk) = value_def_block(func, v) else {
        return v;
    };
    if !loops.is_in_loop(blk, lp) {
        cache.insert(v, v);
        return v;
    }
    let ValueDef::Result(orig_inst, _) = func.dfg.value_def(v) else {
        return v;
    };
    let raw_args: Vec<Value> = func.dfg.inst_values(orig_inst).collect();
    let mut arg_map: HashMap<Value, Value> = HashMap::new();
    for raw in raw_args {
        let m = materialize_in_entry(func, loops, lp, copies, entry_term, raw, cache);
        arg_map.insert(raw, m);
    }
    let data = func.dfg.insts[orig_inst].clone();
    let ctrl_ty = func.dfg.ctrl_typevar(orig_inst);
    let loc = func.srclocs[orig_inst];
    let new_inst = func.dfg.make_inst(data);
    func.dfg.make_inst_results(new_inst, ctrl_ty);
    func.dfg
        .map_inst_values(new_inst, |x| arg_map.get(&x).copied().unwrap_or(x));
    func.srclocs[new_inst] = loc;
    func.layout.insert_inst(new_inst, entry_term);
    let new_res = func.dfg.inst_results(new_inst)[0];
    cache.insert(v, new_res);
    new_res
}

struct ElimCheck {
    in_bounds_on_true: bool,
}

fn can_clone_inst(func: &Function, inst: Inst, is_terminator: bool) -> bool {
    if is_terminator {
        return matches!(
            func.dfg.insts[inst],
            InstructionData::Jump {
                opcode: Opcode::Jump,
                ..
            } | InstructionData::Brif {
                opcode: Opcode::Brif,
                ..
            } | InstructionData::MultiAry {
                opcode: Opcode::Return,
                ..
            } | InstructionData::Trap { .. }
        );
    }
    match func.dfg.insts[inst] {
        InstructionData::Call { opcode, .. } => opcode == Opcode::Call,
        InstructionData::CallIndirect { .. }
        | InstructionData::BranchTable { .. }
        | InstructionData::TryCall { .. }
        | InstructionData::TryCallIndirect { .. }
        | InstructionData::ExceptionHandlerAddress { .. }
        | InstructionData::MultiAry { .. } => false,
        _ => true,
    }
}

/// Walk from a loop header through unconditional jumps or small in-loop guard
/// diamonds (such as an inlined `len()` fast-path check) to locate the loop's
/// exit `Brif` block `(cond_blk, cond_val, true_blk, false_blk, body_on_true)`.
fn find_loop_exit_brif(
    func: &Function,
    loops: &LoopAnalysis,
    domtree: &DominatorTree,
    lp: Loop,
    header: Block,
) -> Option<(Block, Value, Block, Block, bool)> {
    let mut cur = header;
    for _ in 0..6 {
        let term = func.layout.last_inst(cur)?;
        match func.dfg.insts[term] {
            InstructionData::Jump { destination, .. } => {
                let target = destination.block(&func.dfg.value_lists);
                if target == header || !loops.is_in_loop(target, lp) {
                    return None;
                }
                cur = target;
            }
            InstructionData::Brif {
                opcode: Opcode::Brif,
                arg: cond,
                blocks: [h_true, h_false],
            } => {
                let ht_blk = h_true.block(&func.dfg.value_lists);
                let hf_blk = h_false.block(&func.dfg.value_lists);
                if ht_blk == hf_blk {
                    return None;
                }
                let ht_in = loops.is_in_loop(ht_blk, lp);
                let hf_in = loops.is_in_loop(hf_blk, lp);
                if ht_in != hf_in {
                    return Some((cur, cond, ht_blk, hf_blk, ht_in));
                }
                if !ht_in {
                    return None;
                }
                let join = find_diamond_join(func, loops, domtree, lp, header, ht_blk, hf_blk)?;
                cur = join;
            }
            _ => return None,
        }
    }
    None
}

fn find_diamond_join(
    func: &Function,
    loops: &LoopAnalysis,
    domtree: &DominatorTree,
    lp: Loop,
    header: Block,
    a: Block,
    b: Block,
) -> Option<Block> {
    let mut reach_a = Vec::new();
    let mut stack = vec![(a, 0u8)];
    while let Some((blk, depth)) = stack.pop() {
        if blk == header {
            return None;
        }
        if !loops.is_in_loop(blk, lp) || reach_a.contains(&blk) {
            continue;
        }
        reach_a.push(blk);
        if depth >= 3 {
            continue;
        }
        if let Some(term) = func.layout.last_inst(blk) {
            for dest in func.dfg.insts[term]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                stack.push((dest.block(&func.dfg.value_lists), depth + 1));
            }
        }
    }
    let mut stack_b = vec![(b, 0u8)];
    let mut visited_b = Vec::new();
    while let Some((blk, depth)) = stack_b.pop() {
        if blk == header {
            return None;
        }
        if !loops.is_in_loop(blk, lp) || visited_b.contains(&blk) {
            continue;
        }
        visited_b.push(blk);
        if reach_a.contains(&blk) && domtree.dominates(header, blk, &func.layout) {
            return Some(blk);
        }
        if depth >= 3 {
            continue;
        }
        if let Some(term) = func.layout.last_inst(blk) {
            for dest in func.dfg.insts[term]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                stack_b.push((dest.block(&func.dfg.value_lists), depth + 1));
            }
        }
    }
    None
}

/// Try to version one innermost counted loop `lp`, returning `true` if `func`
/// was modified.
#[allow(clippy::too_many_arguments)]
fn try_version_loop(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    domtree: &DominatorTree,
    loops: &LoopAnalysis,
    lp: Loop,
    blocks: &[Block],
    calls: &HoistCallSets<'_>,
    safe_releases: &HashSet<Inst>,
    trivial_copies: &HashMap<Value, Value>,
) -> bool {
    if blocks
        .iter()
        .any(|&b| calls_out(func, b, calls, safe_releases))
    {
        return false;
    }
    let Some(entry) = single_entry(func, cfg, loops, lp) else {
        return false;
    };
    let header = loops.loop_header(lp);
    let Some(entry_term) = func.layout.last_inst(entry) else {
        return false;
    };
    let InstructionData::Jump {
        opcode: Opcode::Jump,
        destination: entry_dest,
    } = func.dfg.insts[entry_term]
    else {
        return false;
    };
    if entry_dest.block(&func.dfg.value_lists) != header {
        return false;
    }
    let Some(entry_args): Option<Vec<Value>> = entry_dest
        .args(&func.dfg.value_lists)
        .map(|a| a.as_value().map(|v| func.dfg.resolve_aliases(v)))
        .collect()
    else {
        return false;
    };
    let header_params: Vec<Value> = func.dfg.block_params(header).to_vec();
    if entry_args.len() != header_params.len() {
        return false;
    }

    let Some((cond_blk, header_cond, ht_blk, hf_blk, body_on_true)) =
        find_loop_exit_brif(func, loops, domtree, lp, header)
    else {
        return false;
    };
    let body_blk = if body_on_true { ht_blk } else { hf_blk };
    if body_blk == header || !domtree.dominates(cond_blk, body_blk, &func.layout) {
        return false;
    }

    let mut copies = loop_copies(func, cfg, domtree, blocks);
    for (&k, &v) in trivial_copies {
        copies.entry(k).or_insert(v);
    }
    let copies: HashMap<Value, Value> = copies
        .keys()
        .map(|&k| (k, resolve_copy(func, &copies, k)))
        .collect();

    // Decode header condition for entering `body_blk`: `iv < bound` or `iv <= bound`.
    let Some((cc, lhs, rhs)) = decode_bool_cmp(func, &copies, header_cond, body_on_true) else {
        return false;
    };
    let (iv_cand, bound_cand, inclusive) = match cc {
        IntCC::SignedLessThan => (lhs, rhs, false),
        IntCC::SignedLessThanOrEqual => (lhs, rhs, true),
        IntCC::SignedGreaterThan => (rhs, lhs, false),
        IntCC::SignedGreaterThanOrEqual => (rhs, lhs, true),
        _ => return false,
    };
    let ValueDef::Param(iv_blk, iv_idx) = func.dfg.value_def(iv_cand) else {
        return false;
    };
    if iv_blk != header || func.dfg.value_type(iv_cand) != types::I64 {
        return false;
    }
    let iv = iv_cand;
    let bound = resolve_copy(func, &copies, bound_cand);
    if func.dfg.value_type(bound) != types::I64
        || !is_pure_loop_invariant(func, loops, lp, &copies, bound, 0)
    {
        return false;
    }
    let start = entry_args[iv_idx];
    if func.dfg.value_type(start) != types::I64 {
        return false;
    }
    if value_def_block(func, start).is_none_or(|b| loops.is_in_loop(b, lp)) {
        return false;
    }

    // Verify every back-edge to `header` inside `lp` is dominated by `body_blk`
    // (so `iv` cannot step past `bound` or wrap via a pre-exit back-edge) and
    // steps `iv` by exactly +1.
    let mut saw_back_edge = false;
    for pred in cfg.pred_iter(header) {
        if !loops.is_in_loop(pred.block, lp) {
            continue;
        }
        if !domtree.dominates(body_blk, pred.block, &func.layout) {
            return false;
        }
        saw_back_edge = true;
        let dests = func.dfg.insts[pred.inst]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
        for dest in dests {
            if dest.block(&func.dfg.value_lists) != header {
                continue;
            }
            let Some(arg) = dest
                .args(&func.dfg.value_lists)
                .nth(iv_idx)
                .and_then(|a| a.as_value())
            else {
                return false;
            };
            if match_affine_iv(func, &copies, arg, iv) != Some(1) {
                return false;
            }
        }
    }
    if !saw_back_edge {
        return false;
    }

    // Scan loop body blocks (strictly dominated by `body_blk`, so `iv` has
    // already passed the exit condition `iv < bound` / `iv <= bound`) for
    // affine unsigned bounds checks.
    let mut checks: HashMap<Block, ElimCheck> = HashMap::new();
    let mut guard_keys: Vec<(i64, Value)> = Vec::new();
    let mut guard_seen: HashSet<(i64, Value)> = HashSet::new();
    for &b in blocks {
        if !domtree.dominates(body_blk, b, &func.layout) {
            continue;
        }
        let Some(term) = func.layout.last_inst(b) else {
            continue;
        };
        let InstructionData::Brif {
            opcode: Opcode::Brif,
            arg: cond,
            blocks: [dt, df],
        } = func.dfg.insts[term]
        else {
            continue;
        };
        let Some((bcc, blhs, brhs)) = decode_bool_cmp(func, &copies, cond, true) else {
            continue;
        };
        let (in_bounds_on_true, idx_val, limit_val) = match bcc {
            IntCC::UnsignedLessThan => (true, blhs, brhs),
            IntCC::UnsignedGreaterThanOrEqual => (false, blhs, brhs),
            IntCC::UnsignedGreaterThan => (true, brhs, blhs),
            IntCC::UnsignedLessThanOrEqual => (false, brhs, blhs),
            _ => continue,
        };
        let ib_dest = if in_bounds_on_true { dt } else { df };
        let ib_blk = ib_dest.block(&func.dfg.value_lists);
        if ib_blk == b || !loops.is_in_loop(ib_blk, lp) {
            continue;
        }
        let Some(offset) = match_affine_iv(func, &copies, idx_val, iv) else {
            continue;
        };
        let limit = resolve_copy(func, &copies, limit_val);
        if func.dfg.value_type(limit) != types::I64
            || !is_pure_loop_invariant(func, loops, lp, &copies, limit, 0)
        {
            continue;
        }
        if guard_seen.insert((offset, limit)) {
            if guard_keys.len() >= MAX_GUARDS {
                return false;
            }
            guard_keys.push((offset, limit));
        }
        checks.insert(
            b,
            ElimCheck {
                in_bounds_on_true,
            },
        );
    }
    if checks.len() * MAX_BLOCKS_PER_CHECK < blocks.len() {
        return false;
    }

    // Determine the exact subset of loop blocks reachable in the fast loop once
    // eliminated bounds checks jump unconditionally to their in-bounds target.
    let in_loop: HashSet<Block> = blocks.iter().copied().collect();
    let mut fast_set: HashSet<Block> = HashSet::new();
    let mut fast_blocks: Vec<Block> = Vec::new();
    let mut queue: VecDeque<Block> = VecDeque::new();
    fast_set.insert(header);
    queue.push_back(header);
    while let Some(b) = queue.pop_front() {
        fast_blocks.push(b);
        let Some(term) = func.layout.last_inst(b) else {
            continue;
        };
        if let Some(chk) = checks.get(&b) {
            let InstructionData::Brif {
                blocks: [dt, df], ..
            } = func.dfg.insts[term]
            else {
                return false;
            };
            let target = if chk.in_bounds_on_true {
                dt.block(&func.dfg.value_lists)
            } else {
                df.block(&func.dfg.value_lists)
            };
            if in_loop.contains(&target) && fast_set.insert(target) {
                queue.push_back(target);
            }
        } else {
            let dests = func.dfg.insts[term]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
            for dest in dests {
                let target = dest.block(&func.dfg.value_lists);
                if in_loop.contains(&target) && fast_set.insert(target) {
                    queue.push_back(target);
                }
            }
        }
    }

    // Verify all instructions in `fast_blocks` can be cleanly cloned and all
    // operands used inside `fast_blocks` are defined either outside `lp` or in
    // `fast_blocks`.
    let mut fast_def_values: HashSet<Value> = HashSet::new();
    let mut all_loop_defs: HashSet<Value> = HashSet::new();
    for &b in blocks {
        for &p in func.dfg.block_params(b) {
            all_loop_defs.insert(p);
            if fast_set.contains(&b) {
                fast_def_values.insert(p);
            }
        }
        let last = func.layout.last_inst(b);
        for inst in func.layout.block_insts(b) {
            if fast_set.contains(&b) && !can_clone_inst(func, inst, Some(inst) == last) {
                return false;
            }
            for &r in func.dfg.inst_results(inst) {
                all_loop_defs.insert(r);
                if fast_set.contains(&b) {
                    fast_def_values.insert(r);
                }
            }
        }
    }
    for &b in &fast_blocks {
        for inst in func.layout.block_insts(b) {
            for raw in func.dfg.inst_values(inst) {
                let v = func.dfg.resolve_aliases(raw);
                if all_loop_defs.contains(&v) && !fast_def_values.contains(&v) {
                    return false;
                }
            }
            // Also verify branch/jump arguments are all plain `BlockArg::Value`.
            let dests = func.dfg.insts[inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
            for dest in dests {
                for arg in dest.args(&func.dfg.value_lists) {
                    if arg.as_value().is_none() {
                        return false;
                    }
                }
            }
        }
    }

    // Check for values defined inside `lp` that are referenced outside `lp`.
    let mut escaped_defs: Vec<Value> = Vec::new();
    let mut escaped_seen: HashSet<Value> = HashSet::new();
    let mut outside_use_blocks: Vec<Block> = Vec::new();
    let mut outside_block_seen: HashSet<Block> = HashSet::new();
    for b in func.layout.blocks() {
        if in_loop.contains(&b) {
            continue;
        }
        for inst in func.layout.block_insts(b) {
            for raw in func.dfg.inst_values(inst) {
                let v = func.dfg.resolve_aliases(raw);
                if all_loop_defs.contains(&v) {
                    if escaped_seen.insert(v) {
                        escaped_defs.push(v);
                    }
                    if outside_block_seen.insert(b) {
                        outside_use_blocks.push(b);
                    }
                }
            }
        }
    }

    let mut single_exit: Option<Block> = None;
    if !escaped_defs.is_empty() {
        // Every escaped value must be defined in `fast_blocks`, all loop exits
        // must converge at a single `exit_block` reachable only from `lp`, and
        // `exit_block` must dominate every outside use block.
        if escaped_defs.iter().any(|v| !fast_def_values.contains(v)) {
            return false;
        }
        let mut exit_targets: HashSet<Block> = HashSet::new();
        for &b in blocks {
            for inst in func.layout.block_insts(b) {
                let dests = func.dfg.insts[inst]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                for dest in dests {
                    let t = dest.block(&func.dfg.value_lists);
                    if !in_loop.contains(&t) {
                        exit_targets.insert(t);
                    }
                }
            }
        }
        if exit_targets.len() != 1 {
            return false;
        }
        let Some(&ex) = exit_targets.iter().next() else {
            return false;
        };
        if !cfg.pred_iter(ex).all(|p| in_loop.contains(&p.block)) {
            return false;
        }
        if !outside_use_blocks
            .iter()
            .all(|&ub| domtree.dominates(ex, ub, &func.layout))
        {
            return false;
        }
        // Every escaped value must dominate `ex` so every exit edge can pass it.
        for &v in &escaped_defs {
            let Some(def_b) = value_def_block(func, v) else {
                return false;
            };
            if !domtree.dominates(def_b, ex, &func.layout) {
                return false;
            }
        }
        single_exit = Some(ex);
    }

    // Commit phase!
    // Resolve all existing DFG aliases first so `exit_remap`, `val_map`, and
    // cloned operands operate exclusively on canonical SSA values.
    func.dfg.resolve_all_aliases();

    // 1. Thread any escaped loop definitions through new block params on `single_exit`.
    if let Some(ex) = single_exit {
        let mut pred_seen: HashSet<Inst> = HashSet::new();
        let exit_pred_insts: Vec<Inst> = cfg
            .pred_iter(ex)
            .map(|p| p.inst)
            .filter(|i| pred_seen.insert(*i))
            .collect();
        let mut exit_remap: HashMap<Value, Value> = HashMap::new();
        for &v in &escaped_defs {
            let ty = func.dfg.value_type(v);
            let p = func.dfg.append_block_param(ex, ty);
            exit_remap.insert(v, p);
        }
        let dfg = &mut func.dfg;
        for pred_inst in exit_pred_insts {
            let dests = dfg.insts[pred_inst]
                .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables);
            for dest in dests {
                if dest.block(&dfg.value_lists) == ex {
                    for &v in &escaped_defs {
                        dest.append_argument(BlockArg::Value(v), &mut dfg.value_lists);
                    }
                }
            }
        }
        for ub in outside_use_blocks {
            let insts: Vec<Inst> = func.layout.block_insts(ub).collect();
            for inst in insts {
                func.dfg
                    .map_inst_values(inst, |val| exit_remap.get(&val).copied().unwrap_or(val));
            }
        }
    }

    // 2. Materialize `bound` and each guard `limit` in `entry` before `entry_term`.
    let mut entry_cache: HashMap<Value, Value> = HashMap::new();
    let bound_in_entry =
        materialize_in_entry(func, loops, lp, &copies, entry_term, bound, &mut entry_cache);
    let mut resolved_guards: Vec<(i64, Value)> = Vec::with_capacity(guard_keys.len());
    let mut resolved_guard_seen: HashSet<(i64, Value)> = HashSet::new();
    for (offset, limit) in guard_keys {
        let lim_val =
            materialize_in_entry(func, loops, lp, &copies, entry_term, limit, &mut entry_cache);
        if resolved_guard_seen.insert((offset, lim_val)) {
            resolved_guards.push((offset, lim_val));
        }
    }

    // 3. Create cloned blocks and block parameters for `fast_blocks`.
    let mut block_map: HashMap<Block, Block> = HashMap::with_capacity(fast_blocks.len());
    let mut val_map: HashMap<Value, Value> = HashMap::new();
    let mut prev_blk = entry;
    for &orig_b in &fast_blocks {
        let new_b = func.dfg.make_block();
        func.layout.insert_block_after(new_b, prev_blk);
        if func.layout.is_cold(orig_b) {
            func.layout.set_cold(new_b);
        }
        prev_blk = new_b;
        block_map.insert(orig_b, new_b);
        let orig_params: Vec<(Value, Type)> = func
            .dfg
            .block_params(orig_b)
            .iter()
            .map(|&p| (p, func.dfg.value_type(p)))
            .collect();
        for (op, ty) in orig_params {
            let np = func.dfg.append_block_param(new_b, ty);
            val_map.insert(op, np);
        }
    }

    // 4. Clone instructions for each block in `fast_blocks`, replacing eliminated
    //    bounds checks with unconditional jumps to their in-bounds target.
    //    Because `fast_blocks` is in BFS order (not necessarily strict RPO),
    //    do a two-pass clone: first create all non-terminator insts and map
    //    their results, then remap all operands and emit terminators.
    let mut cloned_insts: Vec<Inst> = Vec::new();
    let mut block_terms: Vec<(Block, Block, Inst)> = Vec::with_capacity(fast_blocks.len());
    for &orig_b in &fast_blocks {
        let new_b = block_map[&orig_b];
        let insts: Vec<Inst> = func.layout.block_insts(orig_b).collect();
        let Some((&term, body)) = insts.split_last() else {
            continue;
        };
        for &orig_inst in body {
            let loc = func.srclocs[orig_inst];
            let expanded_loc = loc.expand(func.params.base_srcloc());
            let new_inst = match func.dfg.insts[orig_inst] {
                InstructionData::Call {
                    opcode: Opcode::Call,
                    func_ref,
                    ..
                } => {
                    let args: Vec<Value> = func
                        .dfg
                        .inst_args(orig_inst)
                        .iter()
                        .map(|&v| func.dfg.resolve_aliases(v))
                        .collect();
                    let mut cur = FuncCursor::new(func).at_bottom(new_b);
                    cur.set_srcloc(expanded_loc);
                    cur.ins().call(func_ref, &args)
                }
                _ => {
                    let data = func.dfg.insts[orig_inst].clone();
                    let ctrl_ty = func.dfg.ctrl_typevar(orig_inst);
                    let ni = func.dfg.make_inst(data);
                    func.dfg.make_inst_results(ni, ctrl_ty);
                    func.srclocs[ni] = loc;
                    func.layout.append_inst(ni, new_b);
                    ni
                }
            };
            let orig_res: Vec<Value> = func.dfg.inst_results(orig_inst).to_vec();
            let new_res: Vec<Value> = func.dfg.inst_results(new_inst).to_vec();
            for (or, nr) in orig_res.into_iter().zip(new_res.into_iter()) {
                val_map.insert(or, nr);
            }
            cloned_insts.push(new_inst);
        }
        block_terms.push((orig_b, new_b, term));
    }

    // Remap all value operands of cloned non-terminator instructions now that
    // every cloned definition is in `val_map`.
    func.dfg.resolve_all_aliases();
    for ni in cloned_insts {
        func.dfg
            .map_inst_values(ni, |v| val_map.get(&v).copied().unwrap_or(v));
    }

    // Emit remapped terminators for each cloned block.
    let map_val = |func: &Function, val_map: &HashMap<Value, Value>, v: Value| -> Value {
        let rv = func.dfg.resolve_aliases(v);
        val_map.get(&rv).copied().unwrap_or(rv)
    };
    let map_dest = |func: &Function,
                    block_map: &HashMap<Block, Block>,
                    val_map: &HashMap<Value, Value>,
                    dest: cranelift::codegen::ir::BlockCall|
     -> (Block, Vec<BlockArg>) {
        let orig_t = dest.block(&func.dfg.value_lists);
        let mapped_t = block_map.get(&orig_t).copied().unwrap_or(orig_t);
        let mapped_args: Vec<BlockArg> = dest
            .args(&func.dfg.value_lists)
            .map(|a| {
                a.as_value()
                    .map(|v| BlockArg::Value(map_val(func, val_map, v)))
                    .unwrap_or(a)
            })
            .collect();
        (mapped_t, mapped_args)
    };

    for (orig_b, new_b, term) in block_terms {
        let loc = func.srclocs[term];
        let expanded_loc = loc.expand(func.params.base_srcloc());
        if let (
            Some(chk),
            InstructionData::Brif {
                blocks: [dt, df], ..
            },
        ) = (checks.get(&orig_b), func.dfg.insts[term])
        {
            let ib_dest = if chk.in_bounds_on_true { dt } else { df };
            let (t_blk, t_args) = map_dest(func, &block_map, &val_map, ib_dest);
            let mut cur = FuncCursor::new(func).at_bottom(new_b);
            cur.set_srcloc(expanded_loc);
            cur.ins().jump(t_blk, &t_args);
            continue;
        }
        match func.dfg.insts[term] {
            InstructionData::Jump {
                opcode: Opcode::Jump,
                destination,
            } => {
                let (t_blk, t_args) = map_dest(func, &block_map, &val_map, destination);
                let mut cur = FuncCursor::new(func).at_bottom(new_b);
                cur.set_srcloc(expanded_loc);
                cur.ins().jump(t_blk, &t_args);
            }
            InstructionData::Brif {
                opcode: Opcode::Brif,
                arg,
                blocks: [dt, df],
            } => {
                let mapped_arg = map_val(func, &val_map, arg);
                let (tb, ta) = map_dest(func, &block_map, &val_map, dt);
                let (fb, fa) = map_dest(func, &block_map, &val_map, df);
                let mut cur = FuncCursor::new(func).at_bottom(new_b);
                cur.set_srcloc(expanded_loc);
                cur.ins().brif(mapped_arg, tb, &ta, fb, &fa);
            }
            InstructionData::MultiAry {
                opcode: Opcode::Return,
                ..
            } => {
                let mapped_args: Vec<Value> = func
                    .dfg
                    .inst_args(term)
                    .iter()
                    .map(|&v| map_val(func, &val_map, v))
                    .collect();
                let mut cur = FuncCursor::new(func).at_bottom(new_b);
                cur.set_srcloc(expanded_loc);
                cur.ins().return_(&mapped_args);
            }
            _ => {
                let data = func.dfg.insts[term].clone();
                let ctrl_ty = func.dfg.ctrl_typevar(term);
                let ni = func.dfg.make_inst(data);
                func.dfg.make_inst_results(ni, ctrl_ty);
                func.dfg
                    .map_inst_values(ni, |v| val_map.get(&v).copied().unwrap_or(v));
                func.srclocs[ni] = loc;
                func.layout.append_inst(ni, new_b);
            }
        }
    }

    // 5. Emit preheader guard before `entry_term` and replace `jump header(...)`
    //    with `brif all_ok, fast_header(entry_args...), header(entry_args...)`.
    let fast_header = block_map[&header];
    let entry_args_ba: Vec<BlockArg> = entry_args.iter().map(|&v| BlockArg::Value(v)).collect();
    let entry_loc = func.srclocs[entry_term].expand(func.params.base_srcloc());
    {
        let mut cur = FuncCursor::new(func).at_inst(entry_term);
        cur.set_srcloc(entry_loc);

        let mut all_ok = if inclusive {
            let enters = cur
                .ins()
                .icmp(IntCC::SignedLessThanOrEqual, start, bound_in_entry);
            let no_max = cur
                .ins()
                .icmp_imm(IntCC::SignedLessThan, bound_in_entry, i64::MAX);
            cur.ins().band(enters, no_max)
        } else {
            cur.ins()
                .icmp(IntCC::SignedLessThan, start, bound_in_entry)
        };
        let max_iv = if inclusive {
            bound_in_entry
        } else {
            cur.ins().iadd_imm(bound_in_entry, -1)
        };

        for (offset, lim_val) in resolved_guards {
            let check_ok = if offset == 0 {
                let lo_nonneg = cur
                    .ins()
                    .icmp_imm(IntCC::SignedGreaterThanOrEqual, start, 0);
                let hi_lt = cur.ins().icmp(IntCC::UnsignedLessThan, max_iv, lim_val);
                cur.ins().band(lo_nonneg, hi_lt)
            } else {
                let off_v = cur.ins().iconst(types::I64, offset);
                let (lo, ov_lo) = cur.ins().sadd_overflow(start, off_v);
                let no_ov_lo = cur.ins().icmp_imm(IntCC::Equal, ov_lo, 0);
                let lo_nonneg = cur.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, lo, 0);
                let (hi, ov_hi) = cur.ins().sadd_overflow(max_iv, off_v);
                let no_ov_hi = cur.ins().icmp_imm(IntCC::Equal, ov_hi, 0);
                let hi_lt = cur.ins().icmp(IntCC::UnsignedLessThan, hi, lim_val);
                let ok1 = cur.ins().band(no_ov_lo, lo_nonneg);
                let ok2 = cur.ins().band(no_ov_hi, hi_lt);
                cur.ins().band(ok1, ok2)
            };
            all_ok = cur.ins().band(all_ok, check_ok);
        }

        cur.ins()
            .brif(all_ok, fast_header, &entry_args_ba, header, &entry_args_ba);
    }
    func.layout.remove_inst(entry_term);

    // Collapse newly single-predecessor blocks inside the fast loop body.
    stack_slot_elim::merge_single_pred_jumps(func);
    true
}

/// Whether a loop is small enough to version.
fn worth_versioning(func: &Function, blocks: &[Block]) -> bool {
    blocks.len() <= MAX_LOOP_BLOCKS
        && blocks
            .iter()
            .map(|&b| func.layout.block_insts(b).count())
            .sum::<usize>()
            <= MAX_LOOP_INSTS
}

/// Eliminate bounds checks inside small innermost counted loops by versioning
/// each eligible loop behind a sound preheader range guard.
pub(crate) fn eliminate_counted_loop_bounds_checks(
    func: &mut Function,
    calls: &HoistCallSets<'_>,
) -> bool {
    let mut attempted_headers: HashSet<Block> = HashSet::new();
    let mut versioned = 0usize;

    while versioned < MAX_VERSIONED_LOOPS {
        let cfg = ControlFlowGraph::with_function(func);
        let domtree = DominatorTree::with_function(func, &cfg);
        let mut loops = LoopAnalysis::new();
        loops.compute(func, &cfg, &domtree);
        if loops.loops().next().is_none() {
            break;
        }
        let rpo: Vec<Block> = domtree.cfg_rpo().copied().collect();
        if rpo.is_empty() {
            break;
        }
        let trivial_copies = function_trivial_copies(func, &cfg, &domtree, &rpo);
        // only a loop that releases something needs to know which releases are
        // harmless, and few of the loops small enough to version do
        let mut safe_releases: Option<HashSet<Inst>> = None;
        let none = HashSet::new();

        // Identify innermost loops only (no child loops).
        let mut has_child: HashSet<Loop> = HashSet::new();
        for lp in loops.loops() {
            if let Some(parent) = loops.loop_parent(lp) {
                has_child.insert(parent);
            }
        }
        let mut candidates: Vec<Loop> = loops
            .loops()
            .filter(|lp| !has_child.contains(lp))
            .collect();
        candidates.sort_by_key(|&lp| loops.loop_header(lp));

        let mut did_one = false;
        for lp in candidates {
            let header = loops.loop_header(lp);
            if !attempted_headers.insert(header) {
                continue;
            }
            let blocks: Vec<Block> = rpo
                .iter()
                .copied()
                .filter(|&b| loops.is_in_loop(b, lp))
                .collect();
            if !worth_versioning(func, &blocks) {
                continue;
            }
            if safe_releases.is_none() && blocks.iter().any(|&b| releases_something(func, b, calls))
            {
                safe_releases = Some(safe_releases_in(func, &cfg, &rpo, calls, &trivial_copies));
            }
            if try_version_loop(
                func,
                &cfg,
                &domtree,
                &loops,
                lp,
                &blocks,
                calls,
                safe_releases.as_ref().unwrap_or(&none),
                &trivial_copies,
            ) {
                versioned += 1;
                did_one = true;
                break;
            }
        }
        if !did_one {
            break;
        }
    }

    versioned > 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift::codegen::ir::{ExternalName, UserExternalName};
    use cranelift::codegen::settings;
    use cranelift::codegen::verify_function;
    use cranelift::prelude::*;

    fn verify(func: &Function) {
        let flags = settings::Flags::new(settings::builder());
        verify_function(func, &flags).unwrap_or_else(|err| {
            panic!("CLIF verification failed:\n{}\n{}", func.display(), err);
        });
    }

    fn empty_calls() -> HoistCallSets<'static> {
        HoistCallSets {
            keep_calls: &[],
            extra_keep_calls: None,
            preserve_live: &[],
            alloc_list: &[],
            alloc_bytes: &[],
            alloc_cstring: &[],
            retain_list: &[],
            retain_bytes: &[],
            retain_cstring: &[],
            release_list: &[],
            release_bytes: &[],
            release_cstring: &[],
            release_other: &[],
        }
    }

    /// Build a counted loop `for j in start..bound` checking `j <u lim_row`
    /// and `(j - 1) <u lim_bytes`, with cold fallback calls on OOB.
    fn build_counted_loop(keep_fallback: bool) -> (Function, Vec<u32>) {
        let mut func = Function::new();
        // params: (start, bound, lim_row, lim_bytes, ptr) -> sum
        for _ in 0..5 {
            func.signature.params.push(AbiParam::new(types::I64));
        }
        func.signature.returns.push(AbiParam::new(types::I64));

        let mut sig = Signature::new(cranelift::codegen::isa::CallConv::SystemV);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let sig_ref = func.import_signature(sig);
        let uref = func.declare_imported_user_function(UserExternalName::new(0, 42));
        let fallback_ref = func.import_function(cranelift::codegen::ir::ExtFuncData {
            name: ExternalName::User(uref),
            signature: sig_ref,
            colocated: false,
            patchable: false,
        });

        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let entry = b.create_block();
        let header = b.create_block();
        let body = b.create_block();
        let read1 = b.create_block();
        let slow1 = b.create_block();
        let done1 = b.create_block();
        let read2 = b.create_block();
        let slow2 = b.create_block();
        let done2 = b.create_block();
        let exit = b.create_block();
        b.set_cold_block(slow1);
        b.set_cold_block(slow2);

        b.append_block_params_for_function_params(entry);
        b.append_block_param(header, types::I64); // j
        b.append_block_param(header, types::I64); // acc
        b.append_block_param(done1, types::I64);
        b.append_block_param(done2, types::I64);
        b.append_block_param(exit, types::I64);

        b.switch_to_block(entry);
        let start = b.block_params(entry)[0];
        let bound = b.block_params(entry)[1];
        let lim_row = b.block_params(entry)[2];
        let lim_bytes = b.block_params(entry)[3];
        let ptr = b.block_params(entry)[4];
        let zero = b.ins().iconst(types::I64, 0);
        b.ins()
            .jump(header, &[BlockArg::Value(start), BlockArg::Value(zero)]);

        b.switch_to_block(header);
        let j = b.block_params(header)[0];
        let acc = b.block_params(header)[1];
        let cond = b.ins().icmp(IntCC::SignedLessThan, j, bound);
        let cond_ext = b.ins().uextend(types::I64, cond);
        let done_cmp = b.ins().icmp_imm(IntCC::Equal, cond_ext, 0);
        b.ins()
            .brif(done_cmp, exit, &[BlockArg::Value(acc)], body, &[]);

        b.switch_to_block(body);
        // Check 1: j <u lim_row
        let ib1 = b.ins().icmp(IntCC::UnsignedLessThan, j, lim_row);
        let oob1 = b.ins().icmp_imm(IntCC::Equal, ib1, 0);
        b.ins().brif(oob1, slow1, &[], read1, &[]);

        b.switch_to_block(read1);
        let off1 = b.ins().ishl_imm(j, 3);
        let addr1 = b.ins().iadd(ptr, off1);
        let v1 = b.ins().load(types::I64, MemFlags::new(), addr1, 0);
        b.ins().jump(done1, &[BlockArg::Value(v1)]);

        b.switch_to_block(slow1);
        let c1 = b.ins().call(fallback_ref, &[j]);
        let r1 = b.inst_results(c1)[0];
        b.ins().jump(done1, &[BlockArg::Value(r1)]);

        b.switch_to_block(done1);
        let u1 = b.block_params(done1)[0];
        // Check 2: (j - 1) <u lim_bytes
        let one = b.ins().iconst(types::I64, 1);
        let jm1 = b.ins().isub(j, one);
        let oob2 = b.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, jm1, lim_bytes);
        b.ins().brif(oob2, slow2, &[], read2, &[]);

        b.switch_to_block(read2);
        let addr2 = b.ins().iadd(ptr, jm1);
        let v2 = b.ins().load(types::I64, MemFlags::new(), addr2, 0);
        b.ins().jump(done2, &[BlockArg::Value(v2)]);

        b.switch_to_block(slow2);
        let c2 = b.ins().call(fallback_ref, &[jm1]);
        let r2 = b.inst_results(c2)[0];
        b.ins().jump(done2, &[BlockArg::Value(r2)]);

        b.switch_to_block(done2);
        let u2 = b.block_params(done2)[0];
        let sum = b.ins().iadd(u1, u2);
        let next_acc = b.ins().iadd(acc, sum);
        let j_next = b.ins().iadd_imm(j, 1);
        b.ins()
            .jump(header, &[BlockArg::Value(j_next), BlockArg::Value(next_acc)]);

        b.switch_to_block(exit);
        let ret_val = b.block_params(exit)[0];
        b.ins().return_(&[ret_val]);
        b.seal_all_blocks();
        b.finalize();

        let mut keep = Vec::new();
        if keep_fallback {
            keep.push(42);
        }
        (func, keep)
    }

    #[test]
    fn versions_counted_loop_and_eliminates_both_bounds_checks_in_fast_loop() {
        let (mut func, keep) = build_counted_loop(true);
        let base = empty_calls();
        let calls = HoistCallSets {
            keep_calls: &keep,
            ..base
        };

        assert!(eliminate_counted_loop_bounds_checks(&mut func, &calls));
        verify(&func);

        let clif = format!("{}", func.display());
        // Preheader must check `sadd_overflow` for the `j - 1` offset.
        assert!(
            clif.contains("sadd_overflow"),
            "expected checked overflow guard in preheader:\n{clif}"
        );
        // Fast loop body (single merged block) should have both loads without
        // either slow fallback call.
        let fast_body_count = func
            .layout
            .blocks()
            .filter(|&blk| {
                let loads = func
                    .layout
                    .block_insts(blk)
                    .filter(|&i| func.dfg.insts[i].opcode() == Opcode::Load)
                    .count();
                let calls_in_blk = func
                    .layout
                    .block_insts(blk)
                    .filter(|&i| func.dfg.insts[i].opcode().is_call())
                    .count();
                loads == 2 && calls_in_blk == 0
            })
            .count();
        assert_eq!(
            fast_body_count, 1,
            "expected one merged bounds-check-free fast loop body with 2 loads:\n{clif}"
        );
    }

    #[test]
    fn skips_loop_with_unknown_mutating_call() {
        let (mut func, keep) = build_counted_loop(false);
        let base = empty_calls();
        let calls = HoistCallSets {
            keep_calls: &keep,
            ..base
        };

        assert!(!eliminate_counted_loop_bounds_checks(&mut func, &calls));
        verify(&func);
    }

    #[test]
    fn inclusive_loop_guards_against_i64_max_wrap() {
        let mut func = Function::new();
        for _ in 0..4 {
            func.signature.params.push(AbiParam::new(types::I64));
        }
        func.signature.returns.push(AbiParam::new(types::I64));

        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let entry = b.create_block();
        let header = b.create_block();
        let body = b.create_block();
        let read = b.create_block();
        let slow = b.create_block();
        let done = b.create_block();
        let exit = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.append_block_param(header, types::I64);
        b.append_block_param(header, types::I64);
        b.append_block_param(done, types::I64);
        b.append_block_param(exit, types::I64);

        b.switch_to_block(entry);
        let start = b.block_params(entry)[0];
        let bound = b.block_params(entry)[1];
        let lim = b.block_params(entry)[2];
        let ptr = b.block_params(entry)[3];
        let zero = b.ins().iconst(types::I64, 0);
        b.ins()
            .jump(header, &[BlockArg::Value(start), BlockArg::Value(zero)]);

        b.switch_to_block(header);
        let j = b.block_params(header)[0];
        let acc = b.block_params(header)[1];
        let cond = b.ins().icmp(IntCC::SignedLessThanOrEqual, j, bound);
        b.ins()
            .brif(cond, body, &[], exit, &[BlockArg::Value(acc)]);

        b.switch_to_block(body);
        let ib = b.ins().icmp(IntCC::UnsignedLessThan, j, lim);
        b.ins().brif(ib, read, &[], slow, &[]);

        b.switch_to_block(read);
        let addr = b.ins().iadd(ptr, j);
        let v = b.ins().load(types::I64, MemFlags::new(), addr, 0);
        b.ins().jump(done, &[BlockArg::Value(v)]);

        b.switch_to_block(slow);
        let z = b.ins().iconst(types::I64, 0);
        b.ins().jump(done, &[BlockArg::Value(z)]);

        b.switch_to_block(done);
        let u = b.block_params(done)[0];
        let next_acc = b.ins().iadd(acc, u);
        let j_next = b.ins().iadd_imm(j, 1);
        b.ins()
            .jump(header, &[BlockArg::Value(j_next), BlockArg::Value(next_acc)]);

        b.switch_to_block(exit);
        let rv = b.block_params(exit)[0];
        b.ins().return_(&[rv]);
        b.seal_all_blocks();
        b.finalize();

        let calls = empty_calls();
        assert!(eliminate_counted_loop_bounds_checks(&mut func, &calls));
        verify(&func);
        let clif = format!("{}", func.display());
        assert!(
            clif.contains("9223372036854775807") || clif.contains("0x7fff_ffff_ffff_ffff"),
            "expected i64::MAX wrap guard for inclusive loop:\n{clif}"
        );
    }

    #[test]
    fn threads_escaped_header_value_through_exit_block_param() {
        let mut func = Function::new();
        for _ in 0..4 {
            func.signature.params.push(AbiParam::new(types::I64));
        }
        func.signature.returns.push(AbiParam::new(types::I64));

        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let entry = b.create_block();
        let header = b.create_block();
        let body = b.create_block();
        let read = b.create_block();
        let slow = b.create_block();
        let done = b.create_block();
        let exit = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.append_block_param(header, types::I64); // j
        b.append_block_param(header, types::I64); // acc
        b.append_block_param(done, types::I64);

        b.switch_to_block(entry);
        let start = b.block_params(entry)[0];
        let bound = b.block_params(entry)[1];
        let lim = b.block_params(entry)[2];
        let ptr = b.block_params(entry)[3];
        let zero = b.ins().iconst(types::I64, 0);
        b.ins()
            .jump(header, &[BlockArg::Value(start), BlockArg::Value(zero)]);

        b.switch_to_block(header);
        let j = b.block_params(header)[0];
        let acc = b.block_params(header)[1];
        let cond = b.ins().icmp(IntCC::SignedLessThan, j, bound);
        // Exit uses `acc` directly without passing it as a block param on `exit`.
        b.ins().brif(cond, body, &[], exit, &[]);

        b.switch_to_block(body);
        let ib = b.ins().icmp(IntCC::UnsignedLessThan, j, lim);
        b.ins().brif(ib, read, &[], slow, &[]);

        b.switch_to_block(read);
        let addr = b.ins().iadd(ptr, j);
        let v = b.ins().load(types::I64, MemFlags::new(), addr, 0);
        b.ins().jump(done, &[BlockArg::Value(v)]);

        b.switch_to_block(slow);
        let z = b.ins().iconst(types::I64, 0);
        b.ins().jump(done, &[BlockArg::Value(z)]);

        b.switch_to_block(done);
        let u = b.block_params(done)[0];
        let next_acc = b.ins().iadd(acc, u);
        let j_next = b.ins().iadd_imm(j, 1);
        b.ins()
            .jump(header, &[BlockArg::Value(j_next), BlockArg::Value(next_acc)]);

        b.switch_to_block(exit);
        b.ins().return_(&[acc]);
        b.seal_all_blocks();
        b.finalize();

        let calls = empty_calls();
        assert!(eliminate_counted_loop_bounds_checks(&mut func, &calls));
        verify(&func);
        assert_eq!(func.dfg.block_params(exit).len(), 1);
    }

    #[test]
    fn does_not_eliminate_bounds_check_before_loop_exit_cond() {
        // Bounds check evaluated in a diamond between `header` and `cond_blk`
        // executes when `j == bound` (before the loop exit check), so it must
        // never be eliminated by `loop_bce`.
        let mut func = Function::new();
        for _ in 0..4 {
            func.signature.params.push(AbiParam::new(types::I64));
        }
        func.signature.returns.push(AbiParam::new(types::I64));

        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let entry = b.create_block();
        let header = b.create_block();
        let pre_ok = b.create_block();
        let pre_oob = b.create_block();
        let cond_blk = b.create_block();
        let body = b.create_block();
        let exit = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.append_block_param(header, types::I64); // j
        b.append_block_param(header, types::I64); // acc
        b.append_block_param(cond_blk, types::I64); // loaded

        b.switch_to_block(entry);
        let start = b.block_params(entry)[0];
        let bound = b.block_params(entry)[1];
        let lim = b.block_params(entry)[2];
        let ptr = b.block_params(entry)[3];
        let zero = b.ins().iconst(types::I64, 0);
        b.ins()
            .jump(header, &[BlockArg::Value(start), BlockArg::Value(zero)]);

        b.switch_to_block(header);
        let j = b.block_params(header)[0];
        let acc = b.block_params(header)[1];
        let ib = b.ins().icmp(IntCC::UnsignedLessThan, j, lim);
        b.ins().brif(ib, pre_ok, &[], pre_oob, &[]);

        b.switch_to_block(pre_ok);
        let addr = b.ins().iadd(ptr, j);
        let v = b.ins().load(types::I64, MemFlags::new(), addr, 0);
        b.ins().jump(cond_blk, &[BlockArg::Value(v)]);

        b.switch_to_block(pre_oob);
        let z = b.ins().iconst(types::I64, 0);
        b.ins().jump(cond_blk, &[BlockArg::Value(z)]);

        b.switch_to_block(cond_blk);
        let loaded = b.block_params(cond_blk)[0];
        let cond = b.ins().icmp(IntCC::SignedLessThan, j, bound);
        b.ins().brif(cond, body, &[], exit, &[]);

        b.switch_to_block(body);
        let next_acc = b.ins().iadd(acc, loaded);
        let j_next = b.ins().iadd_imm(j, 1);
        b.ins()
            .jump(header, &[BlockArg::Value(j_next), BlockArg::Value(next_acc)]);

        b.switch_to_block(exit);
        b.ins().return_(&[acc]);
        b.seal_all_blocks();
        b.finalize();

        let calls = empty_calls();
        assert!(!eliminate_counted_loop_bounds_checks(&mut func, &calls));
        verify(&func);
    }
}
