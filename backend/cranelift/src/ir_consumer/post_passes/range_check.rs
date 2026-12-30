//! Tests a value against two constants with one compare.
//!
//! `c >= 97 and c <= 122` reaches here either as two compares joined by a
//! `select` (`select_fold` made it out of a value-producing short-circuit) or
//! as a two-block short-circuit `brif` chain (`if c >= 97 and c <= 122:` /
//! `elif ...` / `if c < 97 or c > 122:`). For `lo <= hi`, `x` is between them
//! exactly when `x - lo`, taken as unsigned, is at most `hi - lo`: a smaller
//! `x` wraps around to a huge number. `c < 97 or c > 122` is the same test
//! turned around. Scanners make several of these per byte.

use cranelift::codegen::cursor::{Cursor, FuncCursor};
use cranelift::codegen::ir::condcodes::{CondCode, IntCC};
use cranelift::codegen::ir::instructions::{BlockArg, BlockCall};
use cranelift::codegen::ir::{
    Block, Function, Inst, InstBuilder, InstructionData, Opcode, Value, ValueDef, types,
};
use std::collections::{HashMap, HashSet};

use super::stack_slot_elim;

/// One side of a range: `x >= bound` or `x <= bound`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    AtLeast(i64),
    AtMost(i64),
}

fn def(func: &Function, v: Value) -> Option<InstructionData> {
    match func.dfg.value_def(func.dfg.resolve_aliases(v)) {
        ValueDef::Result(inst, _) => Some(func.dfg.insts[inst]),
        _ => None,
    }
}

pub(super) fn constant(func: &Function, v: Value) -> Option<i64> {
    match def(func, v)? {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(imm.bits()),
        _ => None,
    }
}

/// The compare behind a flag, through the widening and `!= 0` / `== 0` that
/// lowering wraps around it.
fn compare_behind(func: &Function, mut v: Value) -> Option<(IntCC, Value, i64)> {
    let mut invert = false;
    for _ in 0..6 {
        let (cc, x, k) = match def(func, v)? {
            InstructionData::Unary {
                opcode: Opcode::Uextend | Opcode::Sextend,
                arg,
            } => {
                v = arg;
                continue;
            }
            InstructionData::IntCompareImm { cond, arg, imm, .. } => (cond, arg, imm.bits()),
            InstructionData::IntCompare {
                cond,
                args: [a, b],
                ..
            } => {
                if let Some(k) = constant(func, b) {
                    (cond, a, k)
                } else if let Some(k) = constant(func, a) {
                    (cond.swap_args(), b, k)
                } else {
                    return None;
                }
            }
            _ => return None,
        };
        // `flag != 0` is the flag again, and `flag == 0` is its complement
        if (cc == IntCC::NotEqual || cc == IntCC::Equal)
            && k == 0
            && compare_behind(func, x).is_some()
        {
            if cc == IntCC::Equal {
                invert = !invert;
            }
            v = x;
            continue;
        }
        let eff = if invert { cc.complement() } else { cc };
        return Some((eff, func.dfg.resolve_aliases(x), k));
    }
    None
}

/// A signed compare with a constant as a side of a range.
fn side(cc: IntCC, k: i64) -> Option<Side> {
    match cc {
        IntCC::SignedGreaterThanOrEqual => Some(Side::AtLeast(k)),
        IntCC::SignedGreaterThan => k.checked_add(1).map(Side::AtLeast),
        IntCC::SignedLessThanOrEqual => Some(Side::AtMost(k)),
        IntCC::SignedLessThan => k.checked_sub(1).map(Side::AtMost),
        _ => None,
    }
}

/// Combine two signed comparisons on the same `i64` into `(lo, hi)` when their
/// conjunction is `lo <= x <= hi`.
fn combine_and_sides(cc1: IntCC, k1: i64, cc2: IntCC, k2: i64) -> Option<(i64, i64)> {
    let (lo, hi) = match (side(cc1, k1)?, side(cc2, k2)?) {
        (Side::AtLeast(lo), Side::AtMost(hi)) | (Side::AtMost(hi), Side::AtLeast(lo)) => (lo, hi),
        _ => return None,
    };
    (lo <= hi).then_some((lo, hi))
}

/// `(x, lo, hi, inside)` when `inst` selects a flag that says whether `x` is in
/// `lo..=hi` (`inside`) or out of it.
fn match_range(func: &Function, inst: Inst) -> Option<(Value, i64, i64, bool)> {
    let InstructionData::Ternary {
        opcode: Opcode::Select,
        args: [cond, on_true, on_false],
    } = func.dfg.insts[inst]
    else {
        return None;
    };
    let (cc, x, k) = compare_behind(func, cond)?;
    let same_as_cond = |v: Value| compare_behind(func, v) == Some((cc, x, k));
    // `a and b` is b where a holds, else a's own 0; `a or b` is a's own 1
    // where it holds, else b
    let (other, inside) = if same_as_cond(on_false) || constant(func, on_false) == Some(0) {
        (on_true, true)
    } else if same_as_cond(on_true) || constant(func, on_true) == Some(1) {
        (on_false, false)
    } else {
        return None;
    };
    let (other_cc, other_x, other_k) = compare_behind(func, other)?;
    if other_x != x || func.dfg.value_type(x) != types::I64 {
        return None;
    }
    // outside a range is not inside it: turn both compares of an `or` around
    let (lo, hi) = if inside {
        combine_and_sides(cc, k, other_cc, other_k)?
    } else {
        combine_and_sides(cc.complement(), k, other_cc.complement(), other_k)?
    };
    Some((x, lo, hi, inside))
}

fn is_pure_compare_chain_op(op: Opcode) -> bool {
    matches!(
        op,
        Opcode::Iconst
            | Opcode::Icmp
            | Opcode::IcmpImm
            | Opcode::Uextend
            | Opcode::Sextend
            | Opcode::BandImm
            | Opcode::BxorImm
    )
}

fn same_dest(func: &Function, a: BlockCall, b: BlockCall) -> bool {
    if a.block(&func.dfg.value_lists) != b.block(&func.dfg.value_lists) {
        return false;
    }
    let aa: Vec<BlockArg> = a.args(&func.dfg.value_lists).collect();
    let ba: Vec<BlockArg> = b.args(&func.dfg.value_lists).collect();
    if aa.len() != ba.len() {
        return false;
    }
    aa.into_iter().zip(ba).all(|(x, y)| match (x.as_value(), y.as_value()) {
        (Some(vx), Some(vy)) => func.dfg.resolve_aliases(vx) == func.dfg.resolve_aliases(vy),
        (None, None) => x == y,
        _ => false,
    })
}

fn dest_parts(func: &Function, dest: BlockCall) -> (Block, Vec<BlockArg>) {
    let blk = dest.block(&func.dfg.value_lists);
    let args = dest
        .args(&func.dfg.value_lists)
        .map(|a| {
            a.as_value()
                .map(|v| BlockArg::Value(func.dfg.resolve_aliases(v)))
                .unwrap_or(a)
        })
        .collect();
    (blk, args)
}

fn count_pred_edges(func: &Function) -> HashMap<Block, usize> {
    let mut pred_edges: HashMap<Block, usize> = HashMap::new();
    for b in func.layout.blocks() {
        for inst in func.layout.block_insts(b) {
            for dest in func.dfg.insts[inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                let target = dest.block(&func.dfg.value_lists);
                *pred_edges.entry(target).or_insert(0) += 1;
            }
        }
    }
    pred_edges
}

/// Blocks that define at least one SSA value referenced in a different block.
fn blocks_with_escaping_defs(func: &Function) -> HashSet<Block> {
    let mut escaped = HashSet::new();
    for b in func.layout.blocks() {
        for inst in func.layout.block_insts(b) {
            for v in func.dfg.inst_values(inst) {
                if let ValueDef::Result(def_inst, _) = func.dfg.value_def(func.dfg.resolve_aliases(v))
                {
                    if let Some(def_blk) = func.layout.inst_block(def_inst) {
                        if def_blk != b {
                            escaped.insert(def_blk);
                        }
                    }
                }
            }
        }
    }
    escaped
}

struct BrifRangeMatch {
    b2: Block,
    x: Value,
    lo: i64,
    hi: i64,
    /// True when `shared_dest` was `b1`'s true arm (typical `or` chain),
    /// so we emit `(x - lo) >u (hi - lo)` to preserve the true/false polarity.
    shared_on_true: bool,
    shared_dest: BlockCall,
    other_dest: BlockCall,
    b2_targets: [Block; 2],
}

fn match_brif_range_arm(
    func: &Function,
    entry: Block,
    escaped_blocks: &HashSet<Block>,
    b1: Block,
    cc1: IntCC,
    x1: Value,
    k1: i64,
    b2_dest: BlockCall,
    shared_dest: BlockCall,
    b2_on_true: bool,
) -> Option<BrifRangeMatch> {
    let b2 = b2_dest.block(&func.dfg.value_lists);
    if b2 == entry
        || b2 == b1
        || !func.layout.is_block_inserted(b2)
        || func.layout.is_cold(b2)
        || !func.dfg.block_params(b2).is_empty()
        || escaped_blocks.contains(&b2)
    {
        return None;
    }
    let b2_insts: Vec<Inst> = func.layout.block_insts(b2).collect();
    let (&brif2, b2_body) = b2_insts.split_last()?;
    if b2_body.len() > 8 || !b2_body.iter().all(|&i| is_pure_compare_chain_op(func.dfg.insts[i].opcode()))
    {
        return None;
    }
    let InstructionData::Brif {
        opcode: Opcode::Brif,
        arg: cond2,
        blocks: [d2_t, d2_f],
    } = func.dfg.insts[brif2]
    else {
        return None;
    };
    let (cc2, x2, k2) = compare_behind(func, cond2)?;
    if x2 != x1 {
        return None;
    }
    let (other_dest, eff_cc2) = if same_dest(func, d2_f, shared_dest) {
        (d2_t, cc2)
    } else if same_dest(func, d2_t, shared_dest) {
        (d2_f, cc2.complement())
    } else {
        return None;
    };
    if same_dest(func, other_dest, shared_dest) {
        return None;
    }
    // Make sure `other_dest`'s branch arguments do not reference anything defined in `b2`.
    for arg in other_dest.args(&func.dfg.value_lists) {
        if let Some(v) = arg.as_value() {
            if let ValueDef::Result(di, _) = func.dfg.value_def(func.dfg.resolve_aliases(v)) {
                if func.layout.inst_block(di) == Some(b2) {
                    return None;
                }
            }
        }
    }
    let eff_cc1 = if b2_on_true { cc1 } else { cc1.complement() };
    let (lo, hi) = combine_and_sides(eff_cc1, k1, eff_cc2, k2)?;
    Some(BrifRangeMatch {
        b2,
        x: x1,
        lo,
        hi,
        shared_on_true: !b2_on_true,
        shared_dest,
        other_dest,
        b2_targets: [
            d2_t.block(&func.dfg.value_lists),
            d2_f.block(&func.dfg.value_lists),
        ],
    })
}

fn fuse_brif_round(func: &mut Function) -> bool {
    let Some(entry) = func.layout.entry_block() else {
        return false;
    };
    let mut pred_edges = count_pred_edges(func);
    let escaped_blocks = blocks_with_escaping_defs(func);
    let blocks: Vec<Block> = func.layout.blocks().collect();
    let mut changed = false;

    for b1 in blocks {
        if !func.layout.is_block_inserted(b1) {
            continue;
        }
        let Some(brif1) = func.layout.last_inst(b1) else {
            continue;
        };
        let InstructionData::Brif {
            opcode: Opcode::Brif,
            arg: cond1,
            blocks: [d1_t, d1_f],
        } = func.dfg.insts[brif1]
        else {
            continue;
        };
        let Some((cc1, x1, k1)) = compare_behind(func, cond1) else {
            continue;
        };
        if func.dfg.value_type(x1) != types::I64 {
            continue;
        }
        let matched = match_brif_range_arm(
            func,
            entry,
            &escaped_blocks,
            b1,
            cc1,
            x1,
            k1,
            d1_t,
            d1_f,
            true,
        )
        .or_else(|| {
            match_brif_range_arm(
                func,
                entry,
                &escaped_blocks,
                b1,
                cc1,
                x1,
                k1,
                d1_f,
                d1_t,
                false,
            )
        });
        let Some(m) = matched else {
            continue;
        };

        let (other_blk, other_args) = dest_parts(func, m.other_dest);
        let (shared_blk, shared_args) = dest_parts(func, m.shared_dest);
        let (cc, t_blk, t_args, f_blk, f_args) = if m.shared_on_true {
            (
                IntCC::UnsignedGreaterThan,
                shared_blk,
                shared_args,
                other_blk,
                other_args,
            )
        } else {
            (
                IntCC::UnsignedLessThanOrEqual,
                other_blk,
                other_args,
                shared_blk,
                shared_args,
            )
        };

        {
            let mut cur = FuncCursor::new(func).at_inst(brif1);
            cur.use_srcloc(brif1);
            let above = if m.lo == 0 {
                m.x
            } else {
                cur.ins().iadd_imm(m.x, m.lo.wrapping_neg())
            };
            let span = m.hi.wrapping_sub(m.lo);
            let flag = cur.ins().icmp_imm(cc, above, span);
            cur.ins().brif(flag, t_blk, &t_args, f_blk, &f_args);
        }
        func.layout.remove_inst(brif1);

        // Keep predecessor counts accurate so `b2` is only deleted when it is
        // now completely unreachable.
        *pred_edges.entry(other_blk).or_insert(0) += 1;
        if let Some(c) = pred_edges.get_mut(&m.b2) {
            *c = c.saturating_sub(1);
            if *c == 0 {
                for tgt in m.b2_targets {
                    if let Some(tc) = pred_edges.get_mut(&tgt) {
                        *tc = tc.saturating_sub(1);
                    }
                }
                let dead_insts: Vec<Inst> = func.layout.block_insts(m.b2).collect();
                for di in dead_insts {
                    func.layout.remove_inst(di);
                }
                func.layout.remove_block(m.b2);
            }
        }
        changed = true;
    }

    changed
}

/// Replace every range check in `func` (both `select` and short-circuit `brif`
/// chains) with its one-compare form.
pub(crate) fn fuse_range_checks(func: &mut Function) {
    let selects: Vec<Inst> = func
        .layout
        .blocks()
        .flat_map(|b| func.layout.block_insts(b))
        .filter(|&i| func.dfg.insts[i].opcode() == Opcode::Select)
        .collect();
    for inst in selects {
        let Some((x, lo, hi, inside)) = match_range(func, inst) else {
            continue;
        };
        let ty = func.dfg.value_type(func.dfg.first_result(inst));
        if !ty.is_int() {
            continue;
        }
        let cc = if inside {
            IntCC::UnsignedLessThanOrEqual
        } else {
            IntCC::UnsignedGreaterThan
        };
        let mut cur = FuncCursor::new(func).at_inst(inst);
        let above = if lo == 0 {
            x
        } else {
            cur.ins().iadd_imm(x, lo.wrapping_neg())
        };
        let span = hi.wrapping_sub(lo);
        if ty == types::I8 {
            cur.func.dfg.replace(inst).icmp_imm(cc, above, span);
        } else {
            let flag = cur.ins().icmp_imm(cc, above, span);
            cur.func.dfg.replace(inst).uextend(ty, flag);
        }
    }

    let mut fused_brif = false;
    for _ in 0..4 {
        if !fuse_brif_round(func) {
            break;
        }
        fused_brif = true;
    }
    if fused_brif {
        stack_slot_elim::merge_single_pred_jumps(func);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift::codegen::settings;
    use cranelift::codegen::verify_function;
    use cranelift::prelude::{AbiParam, FunctionBuilder, FunctionBuilderContext};

    /// `select(x a ka, uextend(x b kb), uextend(x a ka))` for `and`, with the
    /// arms swapped for `or`, as the short-circuit lowers. Returns how many
    /// compares are left that something uses.
    fn compares_after(a: (IntCC, i64), b: (IntCC, i64), and: bool) -> usize {
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.returns.push(AbiParam::new(types::I64));
        let mut ctx = FunctionBuilderContext::new();
        let mut fb = FunctionBuilder::new(&mut func, &mut ctx);
        let entry = fb.create_block();
        fb.append_block_params_for_function_params(entry);
        fb.switch_to_block(entry);
        let x = fb.block_params(entry)[0];
        let ka = fb.ins().iconst(types::I64, a.1);
        let first = fb.ins().icmp(a.0, x, ka);
        let first = fb.ins().uextend(types::I64, first);
        let cond = fb.ins().icmp_imm(IntCC::NotEqual, first, 0);
        let second = fb.ins().icmp_imm(b.0, x, b.1);
        let second = fb.ins().uextend(types::I64, second);
        let both = if and {
            fb.ins().select(cond, second, first)
        } else {
            fb.ins().select(cond, first, second)
        };
        fb.ins().return_(&[both]);
        fb.seal_all_blocks();
        fb.finalize();
        fuse_range_checks(&mut func);
        verify_function(&func, &settings::Flags::new(settings::builder()))
            .unwrap_or_else(|e| panic!("{}\n{e}", func.display()));
        // walk back from the return
        let last = func.layout.last_inst(entry).expect("return");
        let mut todo: Vec<Value> = func.dfg.inst_values(last).collect();
        let mut seen = std::collections::HashSet::new();
        while let Some(v) = todo.pop() {
            if let ValueDef::Result(i, _) = func.dfg.value_def(func.dfg.resolve_aliases(v)) {
                if seen.insert(i) {
                    todo.extend(func.dfg.inst_values(i));
                }
            }
        }
        seen.iter()
            .filter(|&&i| matches!(func.dfg.insts[i].opcode(), Opcode::Icmp | Opcode::IcmpImm))
            .count()
    }

    #[test]
    fn a_range_takes_one_compare() {
        use IntCC::*;
        let (ge, gt) = (SignedGreaterThanOrEqual, SignedGreaterThan);
        let (le, lt) = (SignedLessThanOrEqual, SignedLessThan);
        assert_eq!(compares_after((ge, 97), (le, 122), true), 1);
        assert_eq!(compares_after((le, 122), (ge, 97), true), 1);
        assert_eq!(compares_after((gt, 96), (lt, 123), true), 1);
        assert_eq!(compares_after((lt, 97), (gt, 122), false), 1);
        assert_eq!(compares_after((ge, i64::MIN), (le, i64::MAX), true), 1);
    }

    #[test]
    fn what_is_not_a_range_is_left_alone() {
        use IntCC::*;
        let (ge, gt) = (SignedGreaterThanOrEqual, SignedGreaterThan);
        let (le, lt) = (SignedLessThanOrEqual, SignedLessThan);
        // empty: nothing is at least 5 and at most 4
        assert!(compares_after((ge, 5), (le, 4), true) > 1);
        // both sides point the same way
        assert!(compares_after((ge, 5), (gt, 9), true) > 1);
        // everything is below 10 or above 5
        assert!(compares_after((lt, 10), (gt, 5), false) > 1);
        // `x > MAX` and `x < MIN` have no closed form
        assert!(compares_after((gt, i64::MAX), (le, 9), true) > 1);
        assert!(compares_after((ge, 5), (lt, i64::MIN), true) > 1);
        assert!(compares_after((Equal, 5), (le, 9), true) > 1);
        assert!(compares_after((UnsignedGreaterThan, 5), (le, 9), true) > 1);
    }

    fn build_brif_chain(a: (IntCC, i64), b: (IntCC, i64), and: bool) -> Function {
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.returns.push(AbiParam::new(types::I64));
        let mut ctx = FunctionBuilderContext::new();
        let mut fb = FunctionBuilder::new(&mut func, &mut ctx);
        let entry = fb.create_block();
        let second = fb.create_block();
        let hit = fb.create_block();
        let miss = fb.create_block();
        fb.append_block_params_for_function_params(entry);

        fb.switch_to_block(entry);
        let x = fb.block_params(entry)[0];
        let ka = fb.ins().iconst(types::I64, a.1);
        let c1 = fb.ins().icmp(a.0, x, ka);
        let c1e = fb.ins().uextend(types::I64, c1);
        let c1f = fb.ins().icmp_imm(IntCC::NotEqual, c1e, 0);
        if and {
            fb.ins().brif(c1f, second, &[], miss, &[]);
        } else {
            fb.ins().brif(c1f, hit, &[], second, &[]);
        }

        fb.switch_to_block(second);
        let kb = fb.ins().iconst(types::I64, b.1);
        let c2 = fb.ins().icmp(b.0, x, kb);
        let c2e = fb.ins().uextend(types::I64, c2);
        let c2f = fb.ins().icmp_imm(IntCC::NotEqual, c2e, 0);
        fb.ins().brif(c2f, hit, &[], miss, &[]);

        fb.switch_to_block(hit);
        let one = fb.ins().iconst(types::I64, 1);
        fb.ins().return_(&[one]);

        fb.switch_to_block(miss);
        let zero = fb.ins().iconst(types::I64, 0);
        fb.ins().return_(&[zero]);

        fb.seal_all_blocks();
        fb.finalize();
        func
    }

    #[test]
    fn fuses_brif_and_and_or_range_chains() {
        use IntCC::*;
        let mut f_and = build_brif_chain(
            (SignedGreaterThanOrEqual, 48),
            (SignedLessThanOrEqual, 57),
            true,
        );
        fuse_range_checks(&mut f_and);
        verify_function(&f_and, &settings::Flags::new(settings::builder()))
            .unwrap_or_else(|e| panic!("{}\n{e}", f_and.display()));
        // Middle short-circuit block deleted: entry + hit + miss = 3 blocks.
        assert_eq!(f_and.layout.blocks().count(), 3, "{}", f_and.display());
        let clif_and = format!("{}", f_and.display());
        assert!(clif_and.contains("ule"), "expected ule in:\n{clif_and}");

        let mut f_or = build_brif_chain((SignedLessThan, 48), (SignedGreaterThan, 57), false);
        fuse_range_checks(&mut f_or);
        verify_function(&f_or, &settings::Flags::new(settings::builder()))
            .unwrap_or_else(|e| panic!("{}\n{e}", f_or.display()));
        assert_eq!(f_or.layout.blocks().count(), 3, "{}", f_or.display());
        let clif_or = format!("{}", f_or.display());
        assert!(clif_or.contains("ugt"), "expected ugt in:\n{clif_or}");

        // Invalid range (5..=4) must stay untouched (4 blocks).
        let mut f_bad = build_brif_chain(
            (SignedGreaterThanOrEqual, 5),
            (SignedLessThanOrEqual, 4),
            true,
        );
        fuse_range_checks(&mut f_bad);
        verify_function(&f_bad, &settings::Flags::new(settings::builder()))
            .unwrap_or_else(|e| panic!("{}\n{e}", f_bad.display()));
        assert_eq!(f_bad.layout.blocks().count(), 4, "{}", f_bad.display());
    }

    #[test]
    fn brif_fusion_skips_when_second_block_has_escaping_value() {
        use IntCC::*;
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.returns.push(AbiParam::new(types::I64));
        let mut ctx = FunctionBuilderContext::new();
        let mut fb = FunctionBuilder::new(&mut func, &mut ctx);
        let entry = fb.create_block();
        let second = fb.create_block();
        let hit = fb.create_block();
        let miss = fb.create_block();
        fb.append_block_params_for_function_params(entry);

        fb.switch_to_block(entry);
        let x = fb.block_params(entry)[0];
        let c1 = fb.ins().icmp_imm(SignedGreaterThanOrEqual, x, 48);
        fb.ins().brif(c1, second, &[], miss, &[]);

        fb.switch_to_block(second);
        let kb = fb.ins().iconst(types::I64, 57);
        let c2 = fb.ins().icmp(SignedLessThanOrEqual, x, kb);
        fb.ins().brif(c2, hit, &[], miss, &[]);

        fb.switch_to_block(hit);
        // Uses `kb` defined in `second`, so `second` cannot be bypassed.
        fb.ins().return_(&[kb]);

        fb.switch_to_block(miss);
        let zero = fb.ins().iconst(types::I64, 0);
        fb.ins().return_(&[zero]);

        fb.seal_all_blocks();
        fb.finalize();

        fuse_range_checks(&mut func);
        verify_function(&func, &settings::Flags::new(settings::builder()))
            .unwrap_or_else(|e| panic!("{}\n{e}", func.display()));
        assert_eq!(func.layout.blocks().count(), 4);
    }
}
