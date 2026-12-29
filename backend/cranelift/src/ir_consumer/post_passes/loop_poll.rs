//! Polls the preemption doorbell once per batch of passes in small counted
//! loops.
//!
//! A safepoint is one load and one branch, which is nothing next to a call and
//! about a fifth of a loop body made of a handful of instructions. It also
//! holds the doorbell's address in a register for the whole loop. When a loop
//! counts up by one to a bound it cannot change and calls nothing, split it in
//! two: an inner loop that runs at most `BATCH` passes without polling, and an
//! outer one that polls between batches.
//!
//! ```text
//! outer(i, ..):      stop = min(i + BATCH, bound)
//!                    brif i >= stop, batch_done(i, ..), header(i, ..)
//! header(i, ..):     the body, then jump latch(i + 1, ..)
//! latch(i, ..):      brif i >= stop, batch_done(i, ..), header(i, ..)
//! batch_done(i, ..): brif i < bound, poll, exit
//! poll:              the safepoint, then jump outer(i, ..)
//! ```
//!
//! The test moves to the bottom of the inner loop, so a pass takes one jump
//! and not two. That is worth as much again as the poll, and it is worth
//! nothing while the poll is there: its branch is then what limits the loop.
//!
//! The loop still answers the doorbell: at most `BATCH` passes of at most
//! `MAX_LOOP_INSTS` instructions run between two polls, well under a tenth of
//! a millisecond against a time slice of ten. A loop that calls anything keeps
//! its poll on every pass, because one pass can then take any amount of time.
//!
//! A loop that `small_loops` took the polls from gets its test moved in the same way.
//! It runs as one batch, and leaves from `batch_done` without a poll.

use cranelift::codegen::cursor::{Cursor, FuncCursor};
use cranelift::codegen::dominator_tree::DominatorTree;
use cranelift::codegen::flowgraph::ControlFlowGraph;
use cranelift::codegen::ir::condcodes::IntCC;
use cranelift::codegen::ir::instructions::BlockArg;
use cranelift::codegen::ir::{
    Block, ExternalName, Function, Inst, InstBuilder, InstructionData, MemFlags, Opcode, Value,
    ValueDef, types,
};
use cranelift::codegen::loop_analysis::{Loop, LoopAnalysis};
use std::collections::{BTreeMap, HashMap, HashSet};

use super::counted_loop::{Flow, copy_inst, decode_bool_cmp, match_affine_iv, value_def_block};
use super::loop_hoist::{function_trivial_copies, is_pure};
use super::range_check::constant;
use super::{small_loops, stack_slot_elim};

/// Passes between two polls.
const BATCH: i64 = 512;

/// Largest loop body, in instructions, that runs a whole batch unpolled.
const MAX_LOOP_INSTS: usize = 256;

/// Largest single-block pure body (in instructions) eligible for 4x unrolling
/// inside a batched poll-free inner loop.
const MAX_UNROLL4_BODY_INSTS: usize = 16;

/// One safepoint: `brif flag, call_block, cont`.
pub(super) struct Poll {
    branch: Inst,
    /// The doorbell's address, the `global_value` the flag was loaded from.
    addr: Inst,
    /// The flag's load and test. Nothing else reads them.
    load: Inst,
    test: Inst,
    call_block: Block,
    call: Inst,
    cont: Block,
}

/// The safepoint `block` ends in, in the shape `emit_preempt_safepoint` gives
/// it.
pub(super) fn poll_at_end(func: &Function, yield_idx: u32, block: Block) -> Option<Poll> {
    let branch = func.layout.last_inst(block)?;
    let InstructionData::Brif { blocks, .. } = func.dfg.insts[branch] else {
        return None;
    };
    let pool = &func.dfg.value_lists;
    let (call_block, cont) = (blocks[0].block(pool), blocks[1].block(pool));
    if blocks[0].args(pool).next().is_some() || blocks[1].args(pool).next().is_some() {
        return None;
    }
    let mut insts = func.layout.block_insts(call_block);
    let (call, jump) = (insts.next()?, insts.next()?);
    if insts.next().is_some() || !is_yield_call(func, yield_idx, call) {
        return None;
    }
    let InstructionData::Jump { destination, .. } = func.dfg.insts[jump] else {
        return None;
    };
    if destination.block(pool) != cont || destination.args(pool).next().is_some() {
        return None;
    }
    // flag != 0, flag loaded from the doorbell
    let of = |v: Value| match func.dfg.value_def(func.dfg.resolve_aliases(v)) {
        ValueDef::Result(inst, 0) => Some(inst),
        _ => None,
    };
    let test = of(func.dfg.insts[branch].arguments(pool)[0])?;
    let load = of(*func.dfg.insts[test].arguments(pool).first()?)?;
    // an inlined body compares with a constant of its own in between
    let between = |a: Inst| {
        let next = func.layout.next_inst(a)?;
        if func.dfg.insts[next].opcode() == Opcode::Iconst {
            func.layout.next_inst(next)
        } else {
            Some(next)
        }
    };
    if func.dfg.insts[load].opcode() != Opcode::Load
        || between(load) != Some(test)
        || func.layout.next_inst(test) != Some(branch)
    {
        return None;
    }
    let addr = of(*func.dfg.insts[load].arguments(pool).first()?)?;
    if !matches!(
        func.dfg.insts[addr].opcode(),
        Opcode::GlobalValue | Opcode::SymbolValue
    ) {
        return None;
    }
    Some(Poll {
        branch,
        addr,
        load,
        test,
        call_block,
        call,
        cont,
    })
}

/// End `block` with a copy of a safepoint, which goes on to `next`.
pub(super) fn append_poll(func: &mut Function, of: &Poll, block: Block, next: Block) {
    let call_block = func.dfg.make_block();
    func.layout.insert_block_after(call_block, next);
    func.layout.set_cold(call_block);
    let none = HashMap::new();
    let addr = append_copy(func, of.addr, block, &none);
    let addr = func.dfg.first_result(addr);
    let mut cur = FuncCursor::new(func).at_bottom(block);
    let flag = cur.ins().load(types::I32, MemFlags::new(), addr, 0);
    let requested = cur.ins().icmp_imm(IntCC::NotEqual, flag, 0);
    cur.ins().brif(requested, call_block, &[], next, &[]);
    append_copy(func, of.call, call_block, &none);
    FuncCursor::new(func)
        .at_bottom(call_block)
        .ins()
        .jump(next, &[]);
}

/// Let the block that ends in a safepoint go straight on.
pub(super) fn remove_poll(func: &mut Function, poll: &Poll) {
    FuncCursor::new(func)
        .at_inst(poll.branch)
        .ins()
        .jump(poll.cont, &[]);
    // a load may trap, so an unused one would still run
    for inst in [poll.branch, poll.test, poll.load] {
        func.layout.remove_inst(inst);
    }
    while let Some(inst) = func.layout.last_inst(poll.call_block) {
        func.layout.remove_inst(inst);
    }
    func.layout.remove_block(poll.call_block);
}

fn is_yield_call(func: &Function, yield_idx: u32, inst: Inst) -> bool {
    let InstructionData::Call { func_ref, .. } = func.dfg.insts[inst] else {
        return false;
    };
    let ExternalName::User(name) = func.dfg.ext_funcs[func_ref].name else {
        return false;
    };
    let callee = &func.params.user_named_funcs()[name];
    callee.namespace == 0 && callee.index == yield_idx
}

/// What `split` needs to know about a loop that qualifies.
struct Counted {
    /// The one branch from outside that enters the loop, and which arm does.
    entry: (Inst, usize),
    header: Block,
    branch: Inst,
    /// Position of the counter among the header's parameters.
    iv_idx: usize,
    bound: Value,
    /// Which arm of the header's branch leaves the loop.
    leave_arm: usize,
    blocks: Vec<Block>,
    /// None for a small loop.
    polls: Vec<Poll>,
}

/// The one edge into `lp` from outside, as a branch and the arm that enters.
/// `loop_bce` enters its unchecked copy of a loop through one arm of a `brif`.
fn entry_edge(
    func: &Function,
    cfg: &ControlFlowGraph,
    loops: &LoopAnalysis,
    lp: Loop,
) -> Option<(Inst, usize)> {
    let header = loops.loop_header(lp);
    let pool = &func.dfg.value_lists;
    let mut found = None;
    for pred in cfg.pred_iter(header) {
        if loops.is_in_loop(pred.block, lp) {
            continue;
        }
        if !matches!(
            func.dfg.insts[pred.inst],
            InstructionData::Jump { .. } | InstructionData::Brif { .. }
        ) {
            return None;
        }
        let arms = func.dfg.insts[pred.inst]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
        for (i, arm) in arms.iter().enumerate() {
            if arm.block(pool) == header && found.replace((pred.inst, i)).is_some() {
                return None;
            }
        }
    }
    found
}

/// The values `header` defines.
fn defined_in(func: &Function, header: Block) -> Vec<Value> {
    let mut values = func.dfg.block_params(header).to_vec();
    for inst in func.layout.block_insts(header) {
        values.extend_from_slice(func.dfg.inst_results(inst));
    }
    values
}

/// Whether what `header` defines is read outside the loop only behind its own
/// way out, `exit`. The header stops being on that way, and `batch_done`,
/// which takes its place, has to be able to stand in for it everywhere.
fn read_only_past(
    func: &Function,
    cfg: &ControlFlowGraph,
    domtree: &DominatorTree,
    header: Block,
    exit: Block,
    blocks: &[Block],
) -> bool {
    let defs = defined_in(func, header);
    let sole = cfg.pred_iter(exit).all(|pred| pred.block == header);
    func.layout
        .blocks()
        .filter(|b| !blocks.contains(b))
        .filter(|&b| !sole || !domtree.dominates(exit, b, &func.layout))
        .flat_map(|b| func.layout.block_insts(b))
        .all(|inst| !func.dfg.inst_values(inst).any(|v| defs.contains(&v)))
}

fn counted(
    func: &Function,
    cfg: &ControlFlowGraph,
    domtree: &DominatorTree,
    loops: &LoopAnalysis,
    lp: Loop,
    blocks: &[Block],
    copies: &HashMap<Value, Value>,
    yield_idx: u32,
    small: &HashSet<Block>,
) -> Option<Counted> {
    let header = loops.loop_header(lp);
    let entry = entry_edge(func, cfg, loops, lp)?;
    let branch = func.layout.last_inst(header)?;
    let InstructionData::Brif {
        arg: cond,
        blocks: arms,
        ..
    } = func.dfg.insts[branch]
    else {
        return None;
    };
    let pool = &func.dfg.value_lists;
    let inside = arms.map(|arm| loops.is_in_loop(arm.block(pool), lp));
    if inside[0] == inside[1] {
        return None;
    }
    let (cc, lhs, rhs) = decode_bool_cmp(func, copies, cond, inside[0])?;
    let (iv, bound) = match cc {
        IntCC::SignedLessThan => (lhs, rhs),
        IntCC::SignedGreaterThan => (rhs, lhs),
        _ => return None,
    };
    let ValueDef::Param(iv_block, iv_idx) = func.dfg.value_def(iv) else {
        return None;
    };
    if iv_block != header
        || func.dfg.value_type(iv) != types::I64
        || value_def_block(func, bound).is_none_or(|b| loops.is_in_loop(b, lp))
    {
        return None;
    }
    // `batch_done` works out what the header computes once more
    if !func
        .layout
        .block_insts(header)
        .all(|inst| inst == branch || is_pure(func, inst))
    {
        return None;
    }
    let exit = arms[usize::from(inside[0])].block(pool);
    if !read_only_past(func, cfg, domtree, header, exit, blocks) {
        return None;
    }

    // every pass moves the counter by one, so a batch ends
    for pred in cfg.pred_iter(header) {
        if !loops.is_in_loop(pred.block, lp) {
            continue;
        }
        for dest in func.dfg.insts[pred.inst]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        {
            if dest.block(pool) != header {
                continue;
            }
            let next = dest.args(pool).nth(iv_idx)?.as_value()?;
            if match_affine_iv(func, copies, next, iv) != Some(1) {
                return None;
            }
        }
    }

    let mut polls = Vec::new();
    let mut insts = 0;
    for &block in blocks {
        insts += func.layout.block_insts(block).count();
        polls.extend(poll_at_end(func, yield_idx, block));
    }
    let calls = blocks
        .iter()
        .flat_map(|&b| func.layout.block_insts(b))
        .filter(|&inst| func.dfg.insts[inst].opcode().is_call());
    if (polls.is_empty() && !small.contains(&header))
        || insts > MAX_LOOP_INSTS
        || !calls
            .into_iter()
            .all(|call| polls.iter().any(|p| p.call == call))
    {
        return None;
    }
    Some(Counted {
        entry,
        header,
        branch,
        iv_idx,
        bound,
        leave_arm: usize::from(inside[0]),
        blocks: blocks.to_vec(),
        polls,
    })
}

/// A new block with one parameter for each of `like`.
fn block_like(func: &mut Function, like: &[Value]) -> (Block, Vec<Value>) {
    let block = func.dfg.make_block();
    let params = like
        .iter()
        .map(|&v| {
            let ty = func.dfg.value_type(v);
            func.dfg.append_block_param(block, ty)
        })
        .collect();
    (block, params)
}

/// Append a copy of `inst` to `block`, reading its values through `map`.
fn append_copy(func: &mut Function, inst: Inst, block: Block, map: &HashMap<Value, Value>) -> Inst {
    let copy = copy_inst(func, inst, map);
    func.layout.append_inst(copy, block);
    copy
}

struct SplitBatch {
    outer: Block,
    inner: Block,
    batch_done: Block,
    iv_idx: usize,
    from: Value,
    stop: Value,
}

fn split(func: &mut Function, lp: &Counted) -> SplitBatch {
    let as_args = |vs: &[Value]| vs.iter().map(|&v| BlockArg::Value(v)).collect::<Vec<_>>();
    let params = func.dfg.block_params(lp.header).to_vec();
    let (outer, outer_params) = block_like(func, &params);
    let (latch, latch_params) = block_like(func, &params);
    let (batch_done, done_params) = block_like(func, &params);

    // every way into the header now goes through `outer` or `latch`
    let retarget = |func: &mut Function, branch: Inst, arm: usize, to: Block| {
        let dfg = &mut func.dfg;
        dfg.insts[branch]
            .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[arm]
            .set_block(to, &mut dfg.value_lists);
    };
    retarget(func, lp.entry.0, lp.entry.1, outer);
    for &block in &lp.blocks {
        let Some(branch) = func.layout.last_inst(block) else {
            continue;
        };
        let pool = &func.dfg.value_lists;
        let back: Vec<usize> = func.dfg.insts[branch]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            .iter()
            .enumerate()
            .filter(|(_, arm)| arm.block(pool) == lp.header)
            .map(|(i, _)| i)
            .collect();
        for arm in back {
            retarget(func, branch, arm, latch);
        }
    }

    func.layout.insert_block(outer, lp.header);
    let mut cur = FuncCursor::new(func).at_bottom(outer);
    let from = outer_params[lp.iv_idx];
    let stop = if lp.polls.is_empty() {
        lp.bound
    } else {
        // `from + BATCH` can wrap, and `from` can already be past the bound: both
        // leave `bound` itself, which the test then handles as it always did
        let ahead = cur.ins().iadd_imm(from, BATCH);
        let no_wrap = cur.ins().icmp(IntCC::SignedGreaterThan, ahead, from);
        let short = cur.ins().icmp(IntCC::SignedLessThan, ahead, lp.bound);
        let both = cur.ins().band(no_wrap, short);
        cur.ins().select(both, ahead, lp.bound)
    };
    let header_test = |func: &mut Function, block: Block, now: &[Value]| {
        let mut cur = FuncCursor::new(func).at_bottom(block);
        let done = cur
            .ins()
            .icmp(IntCC::SignedGreaterThanOrEqual, now[lp.iv_idx], stop);
        cur.ins()
            .brif(done, batch_done, &as_args(now), lp.header, &as_args(now));
    };
    header_test(func, outer, &outer_params);

    // the header runs only for a pass that is really taken
    let InstructionData::Brif { blocks: arms, .. } = func.dfg.insts[lp.branch] else {
        // panic-guard: `counted` matched this instruction as a brif, and nothing has replaced it since
        unreachable!("`counted` matched a brif");
    };
    let arm = |i: usize| -> (Block, Vec<BlockArg>) {
        let pool = &func.dfg.value_lists;
        (arms[i].block(pool), arms[i].args(pool).collect())
    };
    let (exit, exit_args) = arm(lp.leave_arm);
    let (body, body_args) = arm(1 - lp.leave_arm);
    FuncCursor::new(func)
        .at_inst(lp.branch)
        .ins()
        .jump(body, &body_args);
    func.layout.remove_inst(lp.branch);

    func.layout.insert_block_after(latch, lp.header);
    func.layout.insert_block_after(batch_done, latch);
    header_test(func, latch, &latch_params);

    // `batch_done` stands in for the header on the way out
    let mut now: HashMap<Value, Value> = params.iter().copied().zip(done_params.clone()).collect();
    let computed: Vec<Inst> = func
        .layout
        .block_insts(lp.header)
        .filter(|&inst| Some(inst) != func.layout.last_inst(lp.header))
        .collect();
    for inst in computed {
        let copy = append_copy(func, inst, batch_done, &now);
        now.insert(func.dfg.first_result(inst), func.dfg.first_result(copy));
    }
    let new = |v: Value| now.get(&v).copied().unwrap_or(v);
    let exit_args: Vec<BlockArg> = exit_args
        .into_iter()
        .map(|a| a.map_value(new))
        .collect();
    let mut cur = FuncCursor::new(func).at_bottom(batch_done);
    if let Some(old) = lp.polls.first() {
        // the safepoint, moved out here
        let more = cur.ins().icmp(
            IntCC::SignedLessThan,
            done_params[lp.iv_idx],
            lp.bound,
        );
        let poll = cur.func.dfg.make_block();
        let next_batch = cur.func.dfg.make_block();
        cur.ins().brif(more, poll, &[], exit, &exit_args);
        func.layout.insert_block_after(poll, batch_done);
        func.layout.insert_block_after(next_batch, poll);
        append_poll(func, old, poll, next_batch);
        FuncCursor::new(func)
            .at_bottom(next_batch)
            .ins()
            .jump(outer, &as_args(&done_params));
    } else {
        cur.ins().jump(exit, &exit_args);
    }
    // the rest is ours, or holds no value of the header
    let ours = [outer, latch, batch_done];
    let outside: Vec<Block> = func
        .layout
        .blocks()
        .filter(|b| !lp.blocks.contains(b) && !ours.contains(b))
        .collect();
    for block in outside {
        let insts: Vec<Inst> = func.layout.block_insts(block).collect();
        for inst in insts {
            func.dfg.map_inst_values(inst, new);
        }
    }

    for old in &lp.polls {
        remove_poll(func, old);
    }
    SplitBatch {
        outer,
        inner: lp.header,
        batch_done,
        iv_idx: lp.iv_idx,
        from,
        stop,
    }
}

/// Unroll a tiny, single-block, trap/store/call-free batched inner loop 4x,
/// tree-reducing pure `iadd` accumulators `p + ((d0 + d1) + (d2 + d3))` and
/// falling back to the original 1x loop for the trailing `0..3` passes.
fn unroll4_pure_inner(func: &mut Function, batch: &SplitBatch) {
    let SplitBatch {
        outer,
        inner,
        batch_done,
        iv_idx,
        from,
        stop,
    } = *batch;
    if !func.layout.is_block_inserted(outer)
        || !func.layout.is_block_inserted(inner)
        || !func.layout.is_block_inserted(batch_done)
    {
        return;
    }

    // Verify `inner` has exactly 2 predecessor edges (`outer` and `inner` itself).
    let mut inner_preds = 0usize;
    for b in func.layout.blocks() {
        for inst in func.layout.block_insts(b) {
            for dest in func.dfg.insts[inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                if dest.block(&func.dfg.value_lists) == inner {
                    if b != outer && b != inner {
                        return;
                    }
                    inner_preds += 1;
                }
            }
        }
    }
    if inner_preds != 2 {
        return;
    }

    let Some(inner_term) = func.layout.last_inst(inner) else {
        return;
    };
    let InstructionData::Brif {
        opcode: Opcode::Brif,
        arg: done_val,
        blocks: [d_done, d_back],
    } = func.dfg.insts[inner_term]
    else {
        return;
    };
    if d_done.block(&func.dfg.value_lists) != batch_done
        || d_back.block(&func.dfg.value_lists) != inner
    {
        return;
    }
    let Some(back_args): Option<Vec<Value>> = d_back
        .args(&func.dfg.value_lists)
        .map(|a| a.as_value().map(|v| func.dfg.resolve_aliases(v)))
        .collect()
    else {
        return;
    };
    let Some(done_args): Option<Vec<Value>> = d_done
        .args(&func.dfg.value_lists)
        .map(|a| a.as_value().map(|v| func.dfg.resolve_aliases(v)))
        .collect()
    else {
        return;
    };
    let inner_params: Vec<Value> = func.dfg.block_params(inner).to_vec();
    if back_args.len() != inner_params.len() || back_args != done_args {
        return;
    }

    let Some(outer_term) = func.layout.last_inst(outer) else {
        return;
    };
    let InstructionData::Brif {
        opcode: Opcode::Brif,
        blocks: [od_done, od_inner],
        ..
    } = func.dfg.insts[outer_term]
    else {
        return;
    };
    if od_done.block(&func.dfg.value_lists) != batch_done
        || od_inner.block(&func.dfg.value_lists) != inner
    {
        return;
    }
    let Some(outer_args): Option<Vec<Value>> = od_inner
        .args(&func.dfg.value_lists)
        .map(|a| a.as_value().map(|v| func.dfg.resolve_aliases(v)))
        .collect()
    else {
        return;
    };
    if outer_args.len() != inner_params.len() {
        return;
    }

    let done_val = func.dfg.resolve_aliases(done_val);
    let ValueDef::Result(done_inst, 0) = func.dfg.value_def(done_val) else {
        return;
    };
    if func.layout.inst_block(done_inst) != Some(inner) {
        return;
    }

    let all_insts: Vec<Inst> = func.layout.block_insts(inner).collect();
    let raw_body: Vec<Inst> = all_insts
        .into_iter()
        .filter(|&i| i != inner_term && i != done_inst)
        .collect();
    if raw_body.is_empty() {
        return;
    }

    let is_const_nonzero = |v: Value| -> bool {
        let v = func.dfg.resolve_aliases(v);
        matches!(
            func.dfg.value_def(v),
            ValueDef::Result(di, 0)
                if matches!(
                    func.dfg.insts[di],
                    InstructionData::UnaryImm {
                        opcode: Opcode::Iconst,
                        imm,
                    } if i64::from(imm) != 0
                )
        )
    };
    let is_unroll_safe = |inst: Inst| -> bool {
        let data = &func.dfg.insts[inst];
        let op = data.opcode();
        if op.can_store()
            || op.is_call()
            || op.is_branch()
            || op.is_terminator()
            || op.other_side_effects()
            || matches!(
                data,
                InstructionData::MultiAry { .. }
                    | InstructionData::CallIndirect { .. }
                    | InstructionData::BranchTable { .. }
            )
        {
            return false;
        }
        if !op.can_trap() {
            return true;
        }
        // `udiv`/`urem` with a non-zero constant divisor cannot trap.
        matches!(
            *data,
            InstructionData::Binary {
                opcode: Opcode::Udiv | Opcode::Urem,
                args: [_, rhs],
            } if is_const_nonzero(rhs)
        )
    };

    let mut inner_defs: HashSet<Value> = inner_params.iter().copied().collect();
    for &inst in &raw_body {
        if !is_unroll_safe(inst) {
            return;
        }
        inner_defs.extend(func.dfg.inst_results(inst).iter().copied());
    }
    inner_defs.extend(func.dfg.inst_results(done_inst).iter().copied());

    // Ensure no value defined inside `inner` escapes directly to another block.
    for b in func.layout.blocks() {
        if b == inner {
            continue;
        }
        for inst in func.layout.block_insts(b) {
            if func
                .dfg
                .inst_values(inst)
                .any(|v| inner_defs.contains(&func.dfg.resolve_aliases(v)))
            {
                return;
            }
        }
    }

    // Filter out dead pure instructions (e.g. `icmp`s whose `trapnz` was removed
    // by `loop_overflow`) so we neither clone dead code 4x nor let dead uses
    // block pure `iadd` accumulator tree-reduction.
    let mut live_insts: HashSet<Inst> = HashSet::new();
    let mut work: Vec<Value> = back_args.clone();
    work.extend(
        func.dfg
            .inst_values(done_inst)
            .map(|v| func.dfg.resolve_aliases(v)),
    );
    while let Some(v) = work.pop() {
        if let ValueDef::Result(di, _) = func.dfg.value_def(v) {
            if func.layout.inst_block(di) == Some(inner) && di != done_inst && live_insts.insert(di)
            {
                work.extend(
                    func.dfg
                        .inst_values(di)
                        .map(|a| func.dfg.resolve_aliases(a)),
                );
            }
        }
    }
    let body_insts: Vec<Inst> = raw_body
        .into_iter()
        .filter(|i| live_insts.contains(i))
        .collect();
    if body_insts.is_empty() || body_insts.len() > MAX_UNROLL4_BODY_INSTS {
        return;
    }

    // Identify pure `iadd` accumulators `p_j' = iadd(p_j, delta)` where `p_j`
    // is read only by that `iadd` and `p_j'` is used only as `back_args[j]`,
    // so the 4 unrolled additions can be tree-reduced as `p + ((d0+d1)+(d2+d3))`.
    let mut use_counts: HashMap<Value, usize> = HashMap::new();
    for &inst in &body_insts {
        for v in func.dfg.inst_values(inst) {
            *use_counts
                .entry(func.dfg.resolve_aliases(v))
                .or_insert(0) += 1;
        }
    }
    for &v in &back_args {
        *use_counts.entry(v).or_insert(0) += 1;
    }
    // `done_inst` may also use `back_args[iv_idx]` (and must not block non-iv accums).
    for v in func.dfg.inst_values(done_inst) {
        *use_counts
            .entry(func.dfg.resolve_aliases(v))
            .or_insert(0) += 1;
    }

    // Map `accum_inst -> (param_idx, delta_val)`.
    let mut accum_insts: HashMap<Inst, (usize, Value)> = HashMap::new();
    let mut accum_by_param: HashMap<usize, Value> = HashMap::new();
    for (j, &p) in inner_params.iter().enumerate() {
        if j == iv_idx || func.dfg.value_type(p) != types::I64 {
            continue;
        }
        let next_v = back_args[j];
        if next_v == p {
            continue;
        }
        let ValueDef::Result(add_inst, 0) = func.dfg.value_def(next_v) else {
            continue;
        };
        if !body_insts.contains(&add_inst) {
            continue;
        }
        if use_counts.get(&p).copied() != Some(1) || use_counts.get(&next_v).copied() != Some(1) {
            continue;
        }
        if let InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [a, b],
        } = func.dfg.insts[add_inst]
        {
            let ra = func.dfg.resolve_aliases(a);
            let rb = func.dfg.resolve_aliases(b);
            let delta = if ra == p && rb != p {
                rb
            } else if rb == p && ra != p {
                ra
            } else {
                continue;
            };
            accum_insts.insert(add_inst, (j, delta));
            accum_by_param.insert(j, delta);
        }
    }

    // With one load, the unrolled loop adds up from zero, and the sum so far is
    // added after it. The register allocator then gives the inner sum one
    // register, also when the function returns the total. With more loads there
    // is no register left for this, and without one it gains nothing.
    let loads = body_insts
        .iter()
        .filter(|&&inst| func.dfg.insts[inst].opcode() == Opcode::Load)
        .count();
    let own_sums: Vec<usize> = if loads == 1 {
        accum_by_param.keys().copied().collect()
    } else {
        Vec::new()
    };

    // Commit: create `check4`, `inner4`, `after4` right before `inner`.
    let check4 = func.dfg.make_block();
    let (inner4, p4) = block_like(func, &inner_params);
    let (after4, pa) = block_like(func, &inner_params);
    func.layout.insert_block(check4, inner);
    func.layout.insert_block(inner4, inner);
    func.layout.insert_block(after4, inner);

    let as_args = |vs: &[Value]| vs.iter().map(|&v| BlockArg::Value(v)).collect::<Vec<_>>();
    let outer_args_ba = as_args(&outer_args);

    // Compute `stop4 = stop - ((stop - from) & 3)` in `outer` before its `brif`
    // and route `outer`'s loop-entry arm to `check4`.
    let stop4 = {
        let mut cur = FuncCursor::new(func).at_inst(outer_term);
        let span = cur.ins().isub(stop, from);
        let rem = cur.ins().band_imm(span, 3);
        cur.ins().isub(stop, rem)
    };
    {
        let dfg = &mut func.dfg;
        let dest = &mut dfg.insts[outer_term]
            .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[1];
        dest.set_block(check4, &mut dfg.value_lists);
        dest.clear(&mut dfg.value_lists);
    }

    // `check4`: enter `inner4` if `from < stop4`, else go directly to 1x `inner`.
    {
        let mut cur = FuncCursor::new(func).at_bottom(check4);
        let skip4 = cur
            .ins()
            .icmp(IntCC::SignedGreaterThanOrEqual, from, stop4);
        let mut first = outer_args.clone();
        for &j in &own_sums {
            first[j] = cur.ins().iconst(types::I64, 0);
        }
        let first_ba = as_args(&first);
        cur.ins()
            .brif(skip4, inner, &outer_args_ba, inner4, &first_ba);
    }

    // `inner4`: clone `body_insts` 4 times, tree-reducing pure `iadd` accums.
    let mut cur_state: Vec<Value> = p4.clone();
    let mut accum_deltas: BTreeMap<usize, Vec<Value>> = BTreeMap::new();
    for _pass in 0..4 {
        let mut val_map: HashMap<Value, Value> = inner_params
            .iter()
            .copied()
            .zip(cur_state.iter().copied())
            .collect();
        for &orig_inst in &body_insts {
            if let Some(&(param_idx, delta)) = accum_insts.get(&orig_inst) {
                let mapped_delta = val_map.get(&delta).copied().unwrap_or(delta);
                accum_deltas.entry(param_idx).or_default().push(mapped_delta);
                continue;
            }
            let copy = append_copy(func, orig_inst, inner4, &val_map);
            let orig_res: Vec<Value> = func.dfg.inst_results(orig_inst).to_vec();
            let new_res: Vec<Value> = func.dfg.inst_results(copy).to_vec();
            for (or, nr) in orig_res.into_iter().zip(new_res.into_iter()) {
                val_map.insert(or, nr);
            }
        }
        cur_state = back_args
            .iter()
            .enumerate()
            .map(|(j, &ba)| {
                if accum_by_param.contains_key(&j) {
                    p4[j]
                } else {
                    val_map.get(&ba).copied().unwrap_or(ba)
                }
            })
            .collect();
    }

    share_element_addresses(func, inner4);

    // Emit tree-reduced `p + ((d0 + d1) + (d2 + d3))` for each pure `iadd` accum.
    {
        let mut cur = FuncCursor::new(func).at_bottom(inner4);
        for (j, deltas) in accum_deltas {
            if let [d0, d1, d2, d3] = deltas.as_slice() {
                let d01 = cur.ins().iadd(*d0, *d1);
                let d23 = cur.ins().iadd(*d2, *d3);
                let d0123 = cur.ins().iadd(d01, d23);
                cur_state[j] = cur.ins().iadd(p4[j], d0123);
            }
        }
        let done4 = cur
            .ins()
            .icmp(IntCC::SignedGreaterThanOrEqual, cur_state[iv_idx], stop4);
        let next_ba = as_args(&cur_state);
        cur.ins()
            .brif(done4, after4, &next_ba, inner4, &next_ba);
    }

    // `after4`: if `iv >= stop` go to `batch_done`, else run 1x `inner` tail.
    {
        let mut cur = FuncCursor::new(func).at_bottom(after4);
        let done_all = cur
            .ins()
            .icmp(IntCC::SignedGreaterThanOrEqual, pa[iv_idx], stop);
        let mut after = pa.clone();
        for &j in &own_sums {
            after[j] = cur.ins().iadd(outer_args[j], pa[j]);
        }
        let pa_ba = as_args(&after);
        cur.ins()
            .brif(done_all, batch_done, &pa_ba, inner, &pa_ba);
    }
}

/// `value` as a sum: the part that is no constant, and the constants added to it.
fn split_constants(func: &Function, value: Value) -> (Value, i64) {
    let value = func.dfg.resolve_aliases(value);
    let ValueDef::Result(add, 0) = func.dfg.value_def(value) else {
        return (value, 0);
    };
    let InstructionData::Binary {
        opcode: Opcode::Iadd,
        args: [left, right],
    } = func.dfg.insts[add]
    else {
        return (value, 0);
    };
    let Some(added) = constant(func, right) else {
        return (value, 0);
    };
    let (rest, sum) = split_constants(func, left);
    (rest, sum.wrapping_add(added))
}

/// Load the elements `a[i]`, `a[i + 1]`, ... in `block` from one address with an
/// offset each. Four separate addresses need four index registers.
fn share_element_addresses(func: &mut Function, block: Block) {
    let insts: Vec<Inst> = func.layout.block_insts(block).collect();
    for inst in insts {
        let InstructionData::Load { arg, offset, .. } = func.dfg.insts[inst] else {
            continue;
        };
        let ValueDef::Result(add, 0) = func.dfg.value_def(func.dfg.resolve_aliases(arg)) else {
            continue;
        };
        let InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [base, scaled],
        } = func.dfg.insts[add]
        else {
            continue;
        };
        let ValueDef::Result(shift, 0) = func.dfg.value_def(func.dfg.resolve_aliases(scaled))
        else {
            continue;
        };
        // a function that was copied into its caller still has the shift by a register
        let (index, by) = match func.dfg.insts[shift] {
            InstructionData::BinaryImm64 {
                opcode: Opcode::IshlImm,
                arg,
                imm,
            } => (arg, imm.bits()),
            InstructionData::Binary {
                opcode: Opcode::Ishl,
                args: [arg, by],
            } => match constant(func, by) {
                Some(by @ 0..=3) => (arg, by),
                _ => continue,
            },
            _ => continue,
        };
        let (index, steps) = split_constants(func, index);
        let bytes = i64::from(i32::from(offset)).wrapping_add(steps << by);
        let Ok(bytes) = i32::try_from(bytes) else {
            continue;
        };
        if steps == 0 {
            continue;
        }
        let mut cur = FuncCursor::new(func).at_inst(inst);
        let scaled = cur.ins().ishl_imm(index, by);
        let address = cur.ins().iadd(base, scaled);
        if let InstructionData::Load { arg, offset, .. } = &mut func.dfg.insts[inst] {
            *arg = address;
            *offset = bytes.into();
        }
    }
}

/// Drop the safepoints of small loops, and batch those of every innermost counted loop
/// in `func` that calls nothing. `yield_idx` is the module index of
/// `pith_green_maybe_yield`. Returns whether anything changed.
pub(crate) fn batch_loop_polls(func: &mut Function, yield_idx: u32) -> bool {
    func.dfg.resolve_all_aliases();
    let mut cfg = ControlFlowGraph::with_function(func);
    let mut domtree = DominatorTree::with_function(func, &cfg);
    let mut loops = LoopAnalysis::new();
    loops.compute(func, &cfg, &domtree);
    if loops.loops().next().is_none() {
        return false;
    }
    let mut rpo: Vec<Block> = domtree.cfg_rpo().copied().collect();
    let mut copies = function_trivial_copies(func, &cfg, &domtree, &rpo);
    let flow = Flow {
        cfg: &cfg,
        domtree: &domtree,
        loops: &loops,
    };
    let small = small_loops::drop_polls(func, flow, &copies, yield_idx);
    if !small.is_empty() {
        cfg.compute(func);
        domtree.compute(func, &cfg);
        loops.compute(func, &cfg, &domtree);
        rpo = domtree.cfg_rpo().copied().collect();
        copies = function_trivial_copies(func, &cfg, &domtree, &rpo);
    }
    // loops that hold no other loop share no block, so each split leaves what
    // the analysis says about the rest right. The last loop goes first: a split
    // renames what the code after it reads, the bound of a later loop included,
    // and by then that loop's own blocks are all in place.
    let innermost: Vec<Loop> = loops
        .loops()
        .filter(|&lp| loops.loops().all(|other| loops.loop_parent(other) != Some(lp)))
        .collect();
    let mut in_order = innermost;
    in_order.sort_by_key(|&lp| rpo.iter().position(|&b| b == loops.loop_header(lp)));
    let found: Vec<Counted> = in_order
        .into_iter()
        .filter_map(|lp| {
            if func.layout.is_cold(loops.loop_header(lp)) {
                return None;
            }
            let blocks: Vec<Block> = rpo
                .iter()
                .copied()
                .filter(|&b| loops.is_in_loop(b, lp))
                .collect();
            counted(func, &cfg, &domtree, &loops, lp, &blocks, &copies, yield_idx, &small)
        })
        .collect();
    let mut batches: Vec<SplitBatch> = Vec::with_capacity(found.len());
    for lp in found.iter().rev() {
        batches.push(split(func, lp));
    }
    let is_changed = !batches.is_empty() || !small.is_empty();
    if is_changed {
        stack_slot_elim::merge_single_pred_jumps(func);
        for batch in &batches {
            unroll4_pure_inner(func, batch);
        }
    }
    is_changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift::codegen::ir::{GlobalValueData, UserExternalName, immediates::Imm64};
    use cranelift::codegen::settings;
    use cranelift::codegen::verify_function;
    use cranelift::prelude::*;

    const YIELD: u32 = 7;

    /// `while i < n: i = i + step` with a safepoint on every pass, returning
    /// `i`. With `calls`, a pass also calls something else.
    fn counted_loop(step: i64, calls: bool) -> Function {
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.returns.push(AbiParam::new(types::I64));
        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let import = |b: &mut FunctionBuilder, index: u32| {
            let name = b.func.declare_imported_user_function(UserExternalName {
                namespace: 0,
                index,
            });
            let signature =
                b.import_signature(Signature::new(cranelift::codegen::isa::CallConv::SystemV));
            b.import_function(ExtFuncData {
                name: ExternalName::User(name),
                signature,
                colocated: false,
                patchable: false,
            })
        };
        let yield_ref = import(&mut b, YIELD);
        let other = import(&mut b, YIELD + 1);
        let flag = b.create_global_value(GlobalValueData::Symbol {
            name: ExternalName::testcase("doorbell"),
            offset: Imm64::new(0),
            colocated: false,
            tls: false,
        });
        let blocks: Vec<Block> = (0..6).map(|_| b.create_block()).collect();
        let [entry, header, body, call, cont, exit] = blocks[..] else {
            unreachable!()
        };
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let n = b.block_params(entry)[0];
        let zero = b.ins().iconst(types::I64, 0);
        b.ins().jump(header, &[zero.into()]);
        let i = b.append_block_param(header, types::I64);
        b.switch_to_block(header);
        let more = b.ins().icmp(IntCC::SignedLessThan, i, n);
        b.ins().brif(more, body, &[], exit, &[]);
        b.switch_to_block(body);
        if calls {
            b.ins().call(other, &[]);
        }
        let next = b.ins().iadd_imm(i, step);
        let addr = b.ins().global_value(types::I64, flag);
        let word = b.ins().load(types::I32, MemFlags::new(), addr, 0);
        let set = b.ins().icmp_imm(IntCC::NotEqual, word, 0);
        b.set_cold_block(call);
        b.ins().brif(set, call, &[], cont, &[]);
        b.switch_to_block(call);
        b.ins().call(yield_ref, &[]);
        b.ins().jump(cont, &[]);
        b.switch_to_block(cont);
        b.ins().jump(header, &[next.into()]);
        b.switch_to_block(exit);
        b.ins().return_(&[i]);
        b.seal_all_blocks();
        b.finalize();
        verify(&func);
        func
    }

    fn verify(func: &Function) {
        let flags = settings::Flags::new(settings::builder());
        verify_function(func, &flags)
            .unwrap_or_else(|err| panic!("CLIF verification failed:\n{}\n{err}", func.display()));
    }

    /// How deep in loops each doorbell load sits, and how deep the loops go.
    fn poll_depths(func: &Function) -> (Vec<usize>, usize) {
        let cfg = ControlFlowGraph::with_function(func);
        let domtree = DominatorTree::with_function(func, &cfg);
        let mut loops = LoopAnalysis::new();
        loops.compute(func, &cfg, &domtree);
        let depth = |b: Block| {
            let mut n = 0;
            let mut lp = loops.innermost_loop(b);
            while let Some(l) = lp {
                n += 1;
                lp = loops.loop_parent(l);
            }
            n
        };
        let polls = func
            .layout
            .blocks()
            .flat_map(|b| func.layout.block_insts(b).map(move |i| (b, i)))
            .filter(|&(_, i)| func.dfg.insts[i].opcode() == Opcode::Load)
            .map(|(b, _)| depth(b))
            .collect();
        let deepest = func.layout.blocks().map(depth).max().unwrap_or(0);
        (polls, deepest)
    }

    #[test]
    fn the_poll_moves_out_of_the_inner_loop() {
        let mut func = counted_loop(1, false);
        assert_eq!(poll_depths(&func), (vec![1], 1));
        assert!(batch_loop_polls(&mut func, YIELD));
        verify(&func);
        // one poll left, in the outer of two loops
        assert_eq!(poll_depths(&func), (vec![1], 2));
    }

    #[test]
    fn a_loop_that_calls_out_polls_on_every_pass() {
        let mut func = counted_loop(1, true);
        assert!(!batch_loop_polls(&mut func, YIELD));
    }

    #[test]
    fn a_counter_that_does_not_move_by_one_polls_on_every_pass() {
        // a step of zero never ends a batch
        for step in [0, -1, 2] {
            assert!(!batch_loop_polls(&mut counted_loop(step, false), YIELD));
        }
    }

    #[test]
    fn unrolls_pure_inner_loop_4x_with_tree_reduced_iadd_accum() {
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.returns.push(AbiParam::new(types::I64));
        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let name = b.func.declare_imported_user_function(UserExternalName {
            namespace: 0,
            index: YIELD,
        });
        let sig = b.import_signature(Signature::new(cranelift::codegen::isa::CallConv::SystemV));
        let yield_ref = b.import_function(ExtFuncData {
            name: ExternalName::User(name),
            signature: sig,
            colocated: false,
            patchable: false,
        });
        let flag = b.create_global_value(GlobalValueData::Symbol {
            name: ExternalName::testcase("doorbell"),
            offset: Imm64::new(0),
            colocated: false,
            tls: false,
        });
        let blocks: Vec<Block> = (0..6).map(|_| b.create_block()).collect();
        let [entry, header, body, call, cont, exit] = blocks[..] else {
            unreachable!()
        };
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let n = b.block_params(entry)[0];
        let zero = b.ins().iconst(types::I64, 0);
        b.ins().jump(header, &[zero.into(), zero.into()]);

        let i = b.append_block_param(header, types::I64);
        let sum = b.append_block_param(header, types::I64);
        b.switch_to_block(header);
        let more = b.ins().icmp(IntCC::SignedLessThan, i, n);
        b.ins().brif(more, body, &[], exit, &[sum.into()]);

        b.switch_to_block(body);
        let prod = b.ins().imul_imm(i, 3);
        let next_sum = b.ins().iadd(sum, prod);
        let next_i = b.ins().iadd_imm(i, 1);
        let addr = b.ins().global_value(types::I64, flag);
        let word = b.ins().load(types::I32, MemFlags::new(), addr, 0);
        let set = b.ins().icmp_imm(IntCC::NotEqual, word, 0);
        b.set_cold_block(call);
        b.ins().brif(set, call, &[], cont, &[]);

        b.switch_to_block(call);
        b.ins().call(yield_ref, &[]);
        b.ins().jump(cont, &[]);

        b.switch_to_block(cont);
        b.ins().jump(header, &[next_i.into(), next_sum.into()]);

        let ret = b.append_block_param(exit, types::I64);
        b.switch_to_block(exit);
        b.ins().return_(&[ret]);
        b.seal_all_blocks();
        b.finalize();
        verify(&func);

        assert!(batch_loop_polls(&mut func, YIELD));
        verify(&func);

        // Expect a 4x-unrolled inner loop block containing 4 `imul_imm` instructions.
        let has_unrolled4 = func.layout.blocks().any(|blk| {
            func.layout
                .block_insts(blk)
                .filter(|&inst| func.dfg.insts[inst].opcode() == Opcode::ImulImm)
                .count()
                == 4
        });
        assert!(
            has_unrolled4,
            "expected 4x unrolled inner loop:\n{}",
            func.display()
        );
    }

    /// The offsets of the loads of `base[i + step]` after they share an address.
    fn shared_offsets(steps: &[i64], shift_by_register: bool) -> Vec<i32> {
        let mut func = Function::new();
        func.signature.params.extend([AbiParam::new(types::I64); 2]);
        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let block = b.create_block();
        b.append_block_params_for_function_params(block);
        b.switch_to_block(block);
        let [base, i] = b.block_params(block)[..] else {
            unreachable!()
        };
        for &step in steps {
            let step = b.ins().iconst(types::I64, step);
            let index = b.ins().iadd(i, step);
            let scaled = if shift_by_register {
                let three = b.ins().iconst(types::I64, 3);
                b.ins().ishl(index, three)
            } else {
                b.ins().ishl_imm(index, 3)
            };
            let address = b.ins().iadd(base, scaled);
            b.ins().load(types::I64, MemFlags::trusted(), address, 0);
        }
        b.ins().return_(&[]);
        b.seal_all_blocks();
        b.finalize();
        share_element_addresses(&mut func, block);
        verify(&func);
        func.layout
            .block_insts(block)
            .filter_map(|inst| func.dfg.insts[inst].load_store_offset())
            .collect()
    }

    #[test]
    fn neighbours_in_an_array_share_an_address() {
        for by_register in [false, true] {
            assert_eq!(shared_offsets(&[0, 1, 2, 3], by_register), [0, 8, 16, 24]);
        }
        // too far for the offset of a load
        assert_eq!(shared_offsets(&[1 << 28], false), [0]);
    }
}
