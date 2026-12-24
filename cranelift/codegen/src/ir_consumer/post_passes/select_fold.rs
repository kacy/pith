//! Folds small pure control-flow diamonds and triangles into branchless CLIF
//! `select` instructions.
//!
//! Pith `if cond: a else: b` expressions (and short one-armed `if cond: x = v`
//! updates) lower to a `brif` feeding one or two tiny blocks that evaluate pure
//! values and jump to a merge block with block parameters. Folding these into
//! `select` removes unpredictable branches from inner loops and collapses the
//! loop body into fewer basic blocks, unlocking better CSE and register
//! allocation.

use cranelift::codegen::cursor::{Cursor, FuncCursor};
use cranelift::codegen::ir::instructions::BlockArg;
use cranelift::codegen::ir::{
    Block, Function, Inst, InstBuilder, InstructionData, Opcode, Value, types,
};
use std::collections::HashMap;

use super::stack_slot_elim;

/// Maximum number of pure non-terminator instructions allowed in each arm block.
const MAX_ARM_INSTS: usize = 3;

/// Maximum number of differing merge block parameters folded into `select`s.
const MAX_SELECTS: usize = 2;

/// Maximum fixpoint rounds (handles nested diamonds like `if a: 0 else: if b: 1 else: 2`).
const MAX_ROUNDS: usize = 4;

/// Strictly pure, non-trapping, cheap scalar opcodes safe to speculate into a
/// `select`. Excludes all memory operations, calls, divisions/remainders,
/// branches, and instructions with side effects.
fn is_select_safe_pure(func: &Function, inst: Inst) -> bool {
    let data = &func.dfg.insts[inst];
    let op = data.opcode();
    if op.can_load()
        || op.can_store()
        || op.is_call()
        || op.is_branch()
        || op.is_terminator()
        || op.can_trap()
        || op.other_side_effects()
    {
        return false;
    }
    matches!(
        op,
        Opcode::Iconst
            | Opcode::F32const
            | Opcode::F64const
            | Opcode::Iadd
            | Opcode::IaddImm
            | Opcode::Isub
            | Opcode::Imul
            | Opcode::ImulImm
            | Opcode::Ineg
            | Opcode::Iabs
            | Opcode::Smin
            | Opcode::Smax
            | Opcode::Umin
            | Opcode::Umax
            | Opcode::Band
            | Opcode::BandImm
            | Opcode::Bor
            | Opcode::BorImm
            | Opcode::Bxor
            | Opcode::BxorImm
            | Opcode::Bnot
            | Opcode::Ishl
            | Opcode::IshlImm
            | Opcode::Ushr
            | Opcode::UshrImm
            | Opcode::Sshr
            | Opcode::SshrImm
            | Opcode::Icmp
            | Opcode::IcmpImm
            | Opcode::Select
            | Opcode::Fadd
            | Opcode::Fsub
            | Opcode::Fmul
            | Opcode::Fneg
            | Opcode::Fabs
            | Opcode::Sqrt
            | Opcode::Fcmp
            | Opcode::Uextend
            | Opcode::Sextend
            | Opcode::Ireduce
            | Opcode::Bitcast
    )
}

fn count_pred_edges(func: &Function) -> HashMap<Block, usize> {
    let mut pred_edges: HashMap<Block, usize> = HashMap::new();
    for block in func.layout.blocks() {
        for inst in func.layout.block_insts(block) {
            let dests = func.dfg.insts[inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
            for dest in dests {
                let target = dest.block(&func.dfg.value_lists);
                *pred_edges.entry(target).or_insert(0) += 1;
            }
        }
    }
    pred_edges
}

/// Inspect a candidate arm block `arm`. If it has a single predecessor edge,
/// is not cold, has no block parameters, contains at most `MAX_ARM_INSTS`
/// strictly pure non-trapping instructions, and terminates in `jump target(args)`,
/// return `(pure_insts, term, target, args)`.
fn inspect_pure_arm(
    func: &Function,
    entry: Block,
    pred_edges: &HashMap<Block, usize>,
    arm: Block,
) -> Option<(Vec<Inst>, Inst, Block, Vec<Value>)> {
    if arm == entry
        || !func.layout.is_block_inserted(arm)
        || func.layout.is_cold(arm)
        || pred_edges.get(&arm).copied() != Some(1)
        || !func.dfg.block_params(arm).is_empty()
    {
        return None;
    }
    let insts: Vec<Inst> = func.layout.block_insts(arm).collect();
    let (&term, body) = insts.split_last()?;
    if body.len() > MAX_ARM_INSTS {
        return None;
    }
    let InstructionData::Jump {
        opcode: Opcode::Jump,
        destination,
    } = func.dfg.insts[term]
    else {
        return None;
    };
    let target = destination.block(&func.dfg.value_lists);
    if target == arm {
        return None;
    }
    for &inst in body {
        if !is_select_safe_pure(func, inst) {
            return None;
        }
    }
    let args: Option<Vec<Value>> = destination
        .args(&func.dfg.value_lists)
        .map(|arg| arg.as_value().map(|v| func.dfg.resolve_aliases(v)))
        .collect();
    Some((body.to_vec(), term, target, args?))
}

fn can_select_args(func: &Function, args_t: &[Value], args_f: &[Value]) -> bool {
    if args_t.len() != args_f.len() {
        return false;
    }
    let mut diffs = 0usize;
    for (&at, &af) in args_t.iter().zip(args_f.iter()) {
        if at == af {
            continue;
        }
        diffs += 1;
        if diffs > MAX_SELECTS {
            return false;
        }
        let ty_t = func.dfg.value_type(at);
        let ty_f = func.dfg.value_type(af);
        if ty_t != ty_f
            || !matches!(
                ty_t,
                types::I8 | types::I16 | types::I32 | types::I64 | types::F32 | types::F64
            )
        {
            return false;
        }
    }
    true
}

fn fold_round(func: &mut Function) -> bool {
    let Some(entry) = func.layout.entry_block() else {
        return false;
    };
    let pred_edges = count_pred_edges(func);
    let blocks: Vec<Block> = func.layout.blocks().collect();
    let mut folded_any = false;

    for head in blocks {
        if !func.layout.is_block_inserted(head) {
            continue;
        }
        let Some(brif_inst) = func.layout.last_inst(head) else {
            continue;
        };
        let InstructionData::Brif {
            opcode: Opcode::Brif,
            arg: cond,
            blocks: [dest_t, dest_f],
        } = func.dfg.insts[brif_inst]
        else {
            continue;
        };
        let cond = func.dfg.resolve_aliases(cond);
        if !func.dfg.value_type(cond).is_int() || func.dfg.value_type(cond).is_vector() {
            continue;
        }
        let b_t = dest_t.block(&func.dfg.value_lists);
        let b_f = dest_f.block(&func.dfg.value_lists);
        if b_t == b_f || b_t == head || b_f == head {
            continue;
        }
        let dest_t_args: Option<Vec<Value>> = dest_t
            .args(&func.dfg.value_lists)
            .map(|a| a.as_value().map(|v| func.dfg.resolve_aliases(v)))
            .collect();
        let dest_f_args: Option<Vec<Value>> = dest_f
            .args(&func.dfg.value_lists)
            .map(|a| a.as_value().map(|v| func.dfg.resolve_aliases(v)))
            .collect();
        let (Some(dest_t_args), Some(dest_f_args)) = (dest_t_args, dest_f_args) else {
            continue;
        };

        let arm_t = if dest_t_args.is_empty() {
            inspect_pure_arm(func, entry, &pred_edges, b_t)
        } else {
            None
        };
        let arm_f = if dest_f_args.is_empty() {
            inspect_pure_arm(func, entry, &pred_edges, b_f)
        } else {
            None
        };

        // Match either a pure two-arm diamond or a pure one-arm triangle.
        let plan = match (arm_t, arm_f) {
            (
                Some((t_body, t_term, t_merge, t_args)),
                Some((f_body, f_term, f_merge, f_args)),
            ) if t_merge == f_merge
                && t_merge != head
                && t_merge != b_t
                && t_merge != b_f
                && can_select_args(func, &t_args, &f_args) =>
            {
                Some((
                    t_merge,
                    t_args,
                    f_args,
                    vec![(b_t, t_body, t_term), (b_f, f_body, f_term)],
                ))
            }
            (Some((t_body, t_term, t_merge, t_args)), _)
                if t_merge == b_f
                    && t_merge != head
                    && t_merge != b_t
                    && can_select_args(func, &t_args, &dest_f_args) =>
            {
                Some((t_merge, t_args, dest_f_args, vec![(b_t, t_body, t_term)]))
            }
            (_, Some((f_body, f_term, f_merge, f_args)))
                if f_merge == b_t
                    && f_merge != head
                    && f_merge != b_f
                    && can_select_args(func, &dest_t_args, &f_args) =>
            {
                Some((f_merge, dest_t_args, f_args, vec![(b_f, f_body, f_term)]))
            }
            _ => None,
        };

        let Some((merge, args_t, args_f, arms_to_remove)) = plan else {
            continue;
        };
        // Guard against an arm block having been removed earlier in this round.
        if arms_to_remove
            .iter()
            .any(|(b, _, _)| !func.layout.is_block_inserted(*b))
            || !func.layout.is_block_inserted(merge)
        {
            continue;
        }

        // Hoist pure instructions from the folded arm(s) right before `brif_inst`.
        for (arm_block, arm_body, arm_term) in arms_to_remove {
            for inst in arm_body {
                func.layout.remove_inst(inst);
                func.layout.insert_inst(inst, brif_inst);
            }
            func.layout.remove_inst(arm_term);
            func.layout.remove_block(arm_block);
        }

        // Emit `select` for each differing merge argument and replace `brif`
        // with an unconditional `jump merge(selected...)`.
        let srcloc = func.srclocs[brif_inst].expand(func.params.base_srcloc());
        let mut cursor = FuncCursor::new(func).at_inst(brif_inst);
        cursor.set_srcloc(srcloc);
        let mut jump_args: Vec<BlockArg> = Vec::with_capacity(args_t.len());
        for (at, af) in args_t.into_iter().zip(args_f.into_iter()) {
            let chosen = if at == af {
                at
            } else {
                cursor.ins().select(cond, at, af)
            };
            jump_args.push(BlockArg::Value(chosen));
        }
        cursor.ins().jump(merge, &jump_args);
        func.layout.remove_inst(brif_inst);
        folded_any = true;
    }

    if folded_any {
        stack_slot_elim::merge_single_pred_jumps(func);
    }
    folded_any
}

/// Fold small pure CFG diamonds and triangles in `func` into `select`s and
/// collapse any newly single-predecessor merge blocks.
pub(crate) fn fold_pure_diamonds(func: &mut Function) -> bool {
    let mut changed = false;
    for _ in 0..MAX_ROUNDS {
        if !fold_round(func) {
            break;
        }
        changed = true;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift::codegen::settings;
    use cranelift::codegen::verify_function;
    use cranelift::prelude::*;

    fn verify(func: &Function) {
        let flags = settings::Flags::new(settings::builder());
        verify_function(func, &flags).unwrap_or_else(|err| {
            panic!("CLIF verification failed:\n{}\n{}", func.display(), err);
        });
    }

    #[test]
    fn folds_pure_constant_diamond_into_select() {
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.returns.push(AbiParam::new(types::I64));

        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let entry = b.create_block();
        let then_b = b.create_block();
        let else_b = b.create_block();
        let merge = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.append_block_param(merge, types::I64);

        b.switch_to_block(entry);
        let a = b.block_params(entry)[0];
        let c = b.block_params(entry)[1];
        let eq = b.ins().icmp(IntCC::Equal, a, c);
        b.ins().brif(eq, then_b, &[], else_b, &[]);

        b.switch_to_block(then_b);
        let zero = b.ins().iconst(types::I64, 0);
        b.ins().jump(merge, &[BlockArg::Value(zero)]);

        b.switch_to_block(else_b);
        let one = b.ins().iconst(types::I64, 1);
        b.ins().jump(merge, &[BlockArg::Value(one)]);

        b.switch_to_block(merge);
        let res = b.block_params(merge)[0];
        b.ins().return_(&[res]);
        b.seal_all_blocks();
        b.finalize();

        assert!(fold_pure_diamonds(&mut func));
        verify(&func);
        assert_eq!(func.layout.blocks().count(), 1);
        let clif = format!("{}", func.display());
        assert!(clif.contains("select"), "expected select in:\n{clif}");
        assert!(!clif.contains("brif"), "expected no brif in:\n{clif}");
    }

    #[test]
    fn folds_pure_triangle_into_select() {
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.returns.push(AbiParam::new(types::I64));

        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let entry = b.create_block();
        let arm = b.create_block();
        let merge = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.append_block_param(merge, types::I64);

        b.switch_to_block(entry);
        let x = b.block_params(entry)[0];
        let neg = b.ins().icmp_imm(IntCC::SignedLessThan, x, 0);
        b.ins().brif(neg, arm, &[], merge, &[BlockArg::Value(x)]);

        b.switch_to_block(arm);
        let nx = b.ins().ineg(x);
        b.ins().jump(merge, &[BlockArg::Value(nx)]);

        b.switch_to_block(merge);
        let res = b.block_params(merge)[0];
        b.ins().return_(&[res]);
        b.seal_all_blocks();
        b.finalize();

        assert!(fold_pure_diamonds(&mut func));
        verify(&func);
        assert_eq!(func.layout.blocks().count(), 1);
        let clif = format!("{}", func.display());
        assert!(clif.contains("select"), "expected select in:\n{clif}");
    }

    #[test]
    fn refuses_trapping_div_and_cold_arm() {
        // 1. Trapping sdiv must never be speculated.
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.returns.push(AbiParam::new(types::I64));

        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let entry = b.create_block();
        let then_b = b.create_block();
        let else_b = b.create_block();
        let merge = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.append_block_param(merge, types::I64);

        b.switch_to_block(entry);
        let x = b.block_params(entry)[0];
        let y = b.block_params(entry)[1];
        let nz = b.ins().icmp_imm(IntCC::NotEqual, y, 0);
        b.ins().brif(nz, then_b, &[], else_b, &[]);

        b.switch_to_block(then_b);
        let q = b.ins().sdiv(x, y);
        b.ins().jump(merge, &[BlockArg::Value(q)]);

        b.switch_to_block(else_b);
        let zero = b.ins().iconst(types::I64, 0);
        b.ins().jump(merge, &[BlockArg::Value(zero)]);

        b.switch_to_block(merge);
        let res = b.block_params(merge)[0];
        b.ins().return_(&[res]);
        b.seal_all_blocks();
        b.finalize();

        assert!(!fold_pure_diamonds(&mut func));
        verify(&func);

        // 2. Cold arm must not be folded into hot path.
        let mut func2 = Function::new();
        func2.signature.params.push(AbiParam::new(types::I64));
        func2.signature.returns.push(AbiParam::new(types::I64));

        let mut ctx2 = FunctionBuilderContext::new();
        let mut b2 = FunctionBuilder::new(&mut func2, &mut ctx2);
        let entry2 = b2.create_block();
        let hot = b2.create_block();
        let cold = b2.create_block();
        let merge2 = b2.create_block();
        b2.set_cold_block(cold);
        b2.append_block_params_for_function_params(entry2);
        b2.append_block_param(merge2, types::I64);

        b2.switch_to_block(entry2);
        let x2 = b2.block_params(entry2)[0];
        let cond = b2.ins().icmp_imm(IntCC::NotEqual, x2, 0);
        b2.ins().brif(cond, hot, &[], cold, &[]);

        b2.switch_to_block(hot);
        let v1 = b2.ins().iconst(types::I64, 1);
        b2.ins().jump(merge2, &[BlockArg::Value(v1)]);

        b2.switch_to_block(cold);
        let v0 = b2.ins().iconst(types::I64, 0);
        b2.ins().jump(merge2, &[BlockArg::Value(v0)]);

        b2.switch_to_block(merge2);
        let r2 = b2.block_params(merge2)[0];
        b2.ins().return_(&[r2]);
        b2.seal_all_blocks();
        b2.finalize();

        assert!(!fold_pure_diamonds(&mut func2));
        verify(&func2);
    }

    #[test]
    fn folds_pure_sqrt_diamond_into_select() {
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::F64));
        func.signature.returns.push(AbiParam::new(types::I64));

        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let entry = b.create_block();
        let then_b = b.create_block();
        let else_b = b.create_block();
        let merge = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.append_block_param(merge, types::I64);

        b.switch_to_block(entry);
        let x = b.block_params(entry)[0];
        let zero_f = b.ins().f64const(0.0);
        let nonneg = b.ins().fcmp(FloatCC::GreaterThanOrEqual, x, zero_f);
        b.ins().brif(nonneg, then_b, &[], else_b, &[]);

        b.switch_to_block(then_b);
        let sq = b.ins().sqrt(x);
        let sq_bits = b.ins().bitcast(types::I64, MemFlags::new(), sq);
        b.ins().jump(merge, &[BlockArg::Value(sq_bits)]);

        b.switch_to_block(else_b);
        let nan_bits = b.ins().iconst(types::I64, 0x7ff8_0000_0000_0000_u64 as i64);
        b.ins().jump(merge, &[BlockArg::Value(nan_bits)]);

        b.switch_to_block(merge);
        let res = b.block_params(merge)[0];
        b.ins().return_(&[res]);
        b.seal_all_blocks();
        b.finalize();

        assert!(fold_pure_diamonds(&mut func));
        verify(&func);
        assert_eq!(func.layout.blocks().count(), 1);
        let clif = format!("{}", func.display());
        assert!(clif.contains("sqrt"), "expected sqrt in:\n{clif}");
        assert!(clif.contains("select"), "expected select in:\n{clif}");
        assert!(!clif.contains("brif"), "expected no brif in:\n{clif}");
    }
}
