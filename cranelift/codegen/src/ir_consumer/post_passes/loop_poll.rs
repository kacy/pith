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
use std::collections::HashMap;

use super::loop_bce::{decode_bool_cmp, match_affine_iv, value_def_block};
use super::loop_hoist::{function_trivial_copies, is_pure};

/// Passes between two polls.
const BATCH: i64 = 512;

/// Largest loop body, in instructions, that runs a whole batch unpolled.
const MAX_LOOP_INSTS: usize = 256;

/// One safepoint: `brif flag, call_block, cont`.
struct Poll {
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
fn poll_at_end(func: &Function, yield_idx: u32, block: Block) -> Option<Poll> {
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
    if polls.is_empty()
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
fn copy_inst(
    func: &mut Function,
    inst: Inst,
    block: Block,
    map: &HashMap<Value, Value>,
) -> Inst {
    let ctrl_type = func.dfg.ctrl_typevar(inst);
    let data = func.dfg.insts[inst];
    let copy = func.dfg.make_inst(data);
    func.dfg.make_inst_results(copy, ctrl_type);
    func.dfg
        .map_inst_values(copy, |v| map.get(&v).copied().unwrap_or(v));
    func.srclocs[copy] = func.srclocs[inst];
    func.layout.append_inst(copy, block);
    copy
}

fn split(func: &mut Function, lp: &Counted) {
    let as_args = |vs: &[Value]| vs.iter().map(|&v| BlockArg::Value(v)).collect::<Vec<_>>();
    let params = func.dfg.block_params(lp.header).to_vec();
    let (outer, outer_params) = block_like(func, &params);
    let (latch, latch_params) = block_like(func, &params);
    let (batch_done, done_params) = block_like(func, &params);
    let poll = func.dfg.make_block();
    let call_block = func.dfg.make_block();
    let next_batch = func.dfg.make_block();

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
    // `from + BATCH` can wrap, and `from` can already be past the bound: both
    // leave `bound` itself, which the test then handles as it always did
    let ahead = cur.ins().iadd_imm(from, BATCH);
    let no_wrap = cur.ins().icmp(IntCC::SignedGreaterThan, ahead, from);
    let short = cur.ins().icmp(IntCC::SignedLessThan, ahead, lp.bound);
    let both = cur.ins().band(no_wrap, short);
    let stop = cur.ins().select(both, ahead, lp.bound);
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

    let mut last = lp.header;
    for block in [latch, batch_done, poll, next_batch, call_block] {
        func.layout.insert_block_after(block, last);
        last = block;
    }
    func.layout.set_cold(call_block);
    header_test(func, latch, &latch_params);

    // `batch_done` stands in for the header on the way out
    let mut now: HashMap<Value, Value> = params.iter().copied().zip(done_params.clone()).collect();
    let computed: Vec<Inst> = func
        .layout
        .block_insts(lp.header)
        .filter(|&inst| Some(inst) != func.layout.last_inst(lp.header))
        .collect();
    for inst in computed {
        let copy = copy_inst(func, inst, batch_done, &now);
        now.insert(func.dfg.first_result(inst), func.dfg.first_result(copy));
    }
    let new = |v: Value| now.get(&v).copied().unwrap_or(v);
    let exit_args: Vec<BlockArg> = exit_args
        .into_iter()
        .map(|a| a.map_value(new))
        .collect();
    let mut cur = FuncCursor::new(func).at_bottom(batch_done);
    let more = cur.ins().icmp(
        IntCC::SignedLessThan,
        done_params[lp.iv_idx],
        lp.bound,
    );
    cur.ins().brif(more, poll, &[], exit, &exit_args);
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

    // the safepoint itself, moved out here
    let old = &lp.polls[0];
    let none = HashMap::new();
    let addr = copy_inst(func, old.addr, poll, &none);
    let addr = func.dfg.first_result(addr);
    let mut cur = FuncCursor::new(func).at_bottom(poll);
    let flag = cur.ins().load(types::I32, MemFlags::new(), addr, 0);
    let requested = cur.ins().icmp_imm(IntCC::NotEqual, flag, 0);
    cur.ins()
        .brif(requested, call_block, &[], next_batch, &[]);
    copy_inst(func, old.call, call_block, &none);
    FuncCursor::new(func)
        .at_bottom(call_block)
        .ins()
        .jump(next_batch, &[]);
    FuncCursor::new(func)
        .at_bottom(next_batch)
        .ins()
        .jump(outer, &as_args(&done_params));

    for old in &lp.polls {
        FuncCursor::new(func)
            .at_inst(old.branch)
            .ins()
            .jump(old.cont, &[]);
        // a load may trap, so an unused one would still run
        for inst in [old.branch, old.test, old.load] {
            func.layout.remove_inst(inst);
        }
        while let Some(inst) = func.layout.last_inst(old.call_block) {
            func.layout.remove_inst(inst);
        }
        func.layout.remove_block(old.call_block);
    }
}

/// Batch the safepoints of every innermost counted loop in `func` that calls
/// nothing. `yield_idx` is the module index of `pith_green_maybe_yield`.
/// Returns whether anything changed.
pub(crate) fn batch_loop_polls(func: &mut Function, yield_idx: u32) -> bool {
    func.dfg.resolve_all_aliases();
    let cfg = ControlFlowGraph::with_function(func);
    let domtree = DominatorTree::with_function(func, &cfg);
    let mut loops = LoopAnalysis::new();
    loops.compute(func, &cfg, &domtree);
    if loops.loops().next().is_none() {
        return false;
    }
    let rpo: Vec<Block> = domtree.cfg_rpo().copied().collect();
    let copies = function_trivial_copies(func, &cfg, &domtree, &rpo);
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
            let blocks: Vec<Block> = rpo
                .iter()
                .copied()
                .filter(|&b| loops.is_in_loop(b, lp))
                .collect();
            counted(func, &cfg, &domtree, &loops, lp, &blocks, &copies, yield_idx)
        })
        .collect();
    for lp in found.iter().rev() {
        split(func, lp);
    }
    !found.is_empty()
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
}
