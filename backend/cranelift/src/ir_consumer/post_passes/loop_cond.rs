//! Tests a loop's `a and b` condition with one branch.
//!
//! `while i < n and j < m:` lowers to a branch on `i < n` in the loop header
//! and a second block that branches on `j < m`. The body then sits behind two
//! branches, and `loop_hoist` only builds a guarded preheader for a header
//! that decides the whole condition by itself, so every list the body reads
//! was checked again on each pass. When the second block only computes its
//! condition, with nothing that can trap, load or call, running it early
//! changes nothing: move it into the header and branch once on both.

use cranelift::codegen::cursor::{Cursor, FuncCursor};
use cranelift::codegen::dominator_tree::DominatorTree;
use cranelift::codegen::flowgraph::ControlFlowGraph;
use cranelift::codegen::ir::instructions::BlockArg;
use cranelift::codegen::ir::{
    Block, Function, Inst, InstBuilder, InstructionData, Opcode, Value, ValueDef,
};
use cranelift::codegen::loop_analysis::{Loop, LoopAnalysis};

use super::loop_hoist::is_pure;

/// Most instructions a second condition may compute, its compare included.
/// They now run on the pass that ends the loop as well.
const MAX_CONDITION_INSTS: usize = 4;

/// A block's `brif`, with the edge that stays in the loop and the one that
/// leaves it, each as its target and arguments.
struct Branch {
    inst: Inst,
    cond: Value,
    /// Whether a true condition leaves. `while a and b:` lowers to branches
    /// that leave on `not a` and on `not b`.
    leaves_if_true: bool,
    stay: (Block, Vec<Value>),
    leave: (Block, Vec<Value>),
}

fn branch(func: &Function, loops: &LoopAnalysis, lp: Loop, block: Block) -> Option<Branch> {
    let inst = func.layout.last_inst(block)?;
    let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[inst] else {
        return None;
    };
    let edge = |i: usize| -> Option<(Block, Vec<Value>)> {
        let call = &blocks[i];
        let args = call
            .args(&func.dfg.value_lists)
            .map(|a| a.as_value().map(|v| func.dfg.resolve_aliases(v)))
            .collect::<Option<Vec<Value>>>()?;
        Some((call.block(&func.dfg.value_lists), args))
    };
    let (taken, other) = (edge(0)?, edge(1)?);
    let leaves_if_true = match (
        loops.is_in_loop(taken.0, lp),
        loops.is_in_loop(other.0, lp),
    ) {
        (true, false) => false,
        (false, true) => true,
        _ => return None,
    };
    let (stay, leave) = if leaves_if_true {
        (other, taken)
    } else {
        (taken, other)
    };
    Some(Branch {
        inst,
        cond: func.dfg.resolve_aliases(arg),
        leaves_if_true,
        stay,
        leave,
    })
}

/// Whether `v` is the 0 or 1 of a compare, so `band` and `bor` of two of them
/// are the `and` and the `or` of the conditions.
fn is_flag(func: &Function, v: Value) -> bool {
    match func.dfg.value_def(v) {
        ValueDef::Result(inst, _) => match func.dfg.insts[inst] {
            InstructionData::IntCompare { .. }
            | InstructionData::IntCompareImm { .. }
            | InstructionData::FloatCompare { .. } => true,
            InstructionData::Binary {
                opcode: Opcode::Band | Opcode::Bor,
                args,
            } => args
                .iter()
                .all(|&a| is_flag(func, func.dfg.resolve_aliases(a))),
            _ => false,
        },
        _ => false,
    }
}

/// Collapse the `and` chains in every loop header. Returns whether anything
/// changed; a collapsed block is left as a plain jump for
/// `merge_single_pred_jumps`.
pub(crate) fn merge_loop_conditions(func: &mut Function) -> bool {
    let cfg = ControlFlowGraph::with_function(func);
    let domtree = DominatorTree::with_function(func, &cfg);
    let mut loops = LoopAnalysis::new();
    loops.compute(func, &cfg, &domtree);
    let headers: Vec<_> = loops
        .loops()
        .map(|lp| (lp, loops.loop_header(lp)))
        .collect();
    let mut changed = false;
    for (lp, header) in headers {
        // the edges only change inside the chain, so the loop analysis stays
        // right: `next` walks from condition to condition
        let mut next = branch(func, &loops, lp, header).map(|b| b.stay.0);
        while let Some(second) = next {
            let (Some(first), Some(tail)) = (
                branch(func, &loops, lp, header),
                branch(func, &loops, lp, second),
            ) else {
                break;
            };
            // the graph was built before this chain was touched: a third
            // condition's one way in was the second, which is gone by now
            let sole_entry = cfg.pred_iter(second).count() == 1
                && cfg
                    .pred_iter(second)
                    .all(|p| p.block == header || !func.layout.is_block_inserted(p.block));
            let insts: Vec<Inst> = func
                .layout
                .block_insts(second)
                .filter(|&i| i != tail.inst)
                .collect();
            if second == header
                || !sole_entry
                || first.leaves_if_true != tail.leaves_if_true
                || first.leave != tail.leave
                || !func.dfg.block_params(second).is_empty()
                || insts.len() > MAX_CONDITION_INSTS
                || !insts.iter().all(|&i| is_pure(func, i))
                || !is_flag(func, first.cond)
                || !is_flag(func, tail.cond)
            {
                break;
            }
            for inst in insts {
                func.layout.remove_inst(inst);
                func.layout.insert_inst(inst, first.inst);
            }
            let mut cur = FuncCursor::new(func).at_inst(first.inst);
            let both = if first.leaves_if_true {
                cur.ins().bor(first.cond, tail.cond)
            } else {
                cur.ins().band(first.cond, tail.cond)
            };
            func.dfg.inst_args_mut(first.inst)[0] = both;
            let stay: Vec<BlockArg> = tail.stay.1.iter().map(|&v| BlockArg::Value(v)).collect();
            FuncCursor::new(func)
                .at_inst(tail.inst)
                .ins()
                .jump(tail.stay.0, &stay);
            func.layout.remove_inst(tail.inst);
            changed = true;
            // a third condition: point the header straight at it
            next = None;
            if tail.stay.1.is_empty() {
                let dfg = &mut func.dfg;
                if let InstructionData::Brif { blocks, .. } = &mut dfg.insts[first.inst] {
                    blocks[usize::from(first.leaves_if_true)].set_block(tail.stay.0, &mut dfg.value_lists);
                    next = Some(tail.stay.0);
                }
                if let Some(jump) = func.layout.last_inst(second) {
                    func.layout.remove_inst(jump);
                }
                func.layout.remove_block(second);
            }
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift::codegen::settings;
    use cranelift::codegen::verify_function;
    use cranelift::prelude::*;

    /// `while i < n and <second>: i = i + 1`, spelled as lowering does: each
    /// condition is a block of its own that leaves when it is false. The second
    /// condition is `i < m`, or `*i < m` when `loads`.
    fn two_conditions(loads: bool) -> (Function, Block) {
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.returns.push(AbiParam::new(types::I64));
        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let blocks: Vec<Block> = (0..5).map(|_| b.create_block()).collect();
        let [entry, header, second, body, exit] = blocks[..] else {
            unreachable!()
        };
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let (n, m) = (b.block_params(entry)[0], b.block_params(entry)[1]);
        let zero = b.ins().iconst(types::I64, 0);
        b.ins().jump(header, &[zero.into()]);
        let i = b.append_block_param(header, types::I64);
        b.switch_to_block(header);
        let past = b.ins().icmp(IntCC::SignedGreaterThanOrEqual, i, n);
        b.ins().brif(past, exit, &[], second, &[]);
        b.switch_to_block(second);
        let lhs = if loads {
            b.ins().load(types::I64, MemFlags::new(), i, 0)
        } else {
            i
        };
        let past = b.ins().icmp(IntCC::SignedGreaterThanOrEqual, lhs, m);
        b.ins().brif(past, exit, &[], body, &[]);
        b.switch_to_block(body);
        let next = b.ins().iadd_imm(i, 1);
        b.ins().jump(header, &[next.into()]);
        b.switch_to_block(exit);
        b.ins().return_(&[i]);
        b.seal_all_blocks();
        b.finalize();
        (func, header)
    }

    fn branches(func: &Function) -> usize {
        func.layout
            .blocks()
            .filter_map(|b| func.layout.last_inst(b))
            .filter(|&i| func.dfg.insts[i].opcode() == Opcode::Brif)
            .count()
    }

    #[test]
    fn two_pure_conditions_take_one_branch() {
        let (mut func, header) = two_conditions(false);
        assert_eq!(branches(&func), 2);
        assert!(merge_loop_conditions(&mut func));
        verify_function(&func, &settings::Flags::new(settings::builder())).unwrap();
        assert_eq!(branches(&func), 1);
        let has_or = func
            .layout
            .block_insts(header)
            .any(|i| func.dfg.insts[i].opcode() == Opcode::Bor);
        assert!(has_or, "either condition failing has to leave the loop");
    }

    #[test]
    fn a_condition_that_loads_waits_for_the_first() {
        let (mut func, _) = two_conditions(true);
        assert!(!merge_loop_conditions(&mut func));
        assert_eq!(branches(&func), 2);
    }
}
