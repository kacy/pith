//! Tests a value against two constants with one compare.
//!
//! `c >= 97 and c <= 122` reaches here as two compares joined by a `select`
//! (`select_fold` made it out of the short-circuit's branch). For `lo <= hi`,
//! `x` is between them exactly when `x - lo`, taken as unsigned, is at most
//! `hi - lo`: a smaller `x` wraps around to a huge number. `c < 97 or c > 122`
//! is the same test turned around. Scanners make several of these per byte.

use cranelift::codegen::cursor::{Cursor, FuncCursor};
use cranelift::codegen::ir::condcodes::{CondCode, IntCC};
use cranelift::codegen::ir::{
    Function, Inst, InstBuilder, InstructionData, Opcode, Value, ValueDef, types,
};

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

fn constant(func: &Function, v: Value) -> Option<i64> {
    match def(func, v)? {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(imm.bits()),
        _ => None,
    }
}

/// The compare behind a flag, through the widening and `!= 0` that lowering
/// wraps around it.
fn compare_behind(func: &Function, mut v: Value) -> Option<(IntCC, Value, i64)> {
    for _ in 0..4 {
        let (cc, x, k) = match def(func, v)? {
            InstructionData::Unary {
                opcode: Opcode::Uextend,
                arg,
            } => {
                v = arg;
                continue;
            }
            InstructionData::IntCompareImm { cond, arg, imm, .. } => (cond, arg, imm.bits()),
            InstructionData::IntCompare { cond, args: [a, b], .. } => {
                (cond, a, constant(func, b)?)
            }
            _ => return None,
        };
        // `flag != 0` is the flag again, when `flag` is one
        if cc == IntCC::NotEqual && k == 0 && compare_behind(func, x).is_some() {
            v = x;
            continue;
        }
        return Some((cc, func.dfg.resolve_aliases(x), k));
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
    let sides = if inside {
        (side(cc, k)?, side(other_cc, other_k)?)
    } else {
        (side(cc.complement(), k)?, side(other_cc.complement(), other_k)?)
    };
    let (lo, hi) = match sides {
        (Side::AtLeast(lo), Side::AtMost(hi)) | (Side::AtMost(hi), Side::AtLeast(lo)) => (lo, hi),
        _ => return None,
    };
    (lo <= hi).then_some((x, lo, hi, inside))
}

/// Replace every range check in `func` with its one-compare form.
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
        let above = cur.ins().iadd_imm(x, lo.wrapping_neg());
        let span = hi.wrapping_sub(lo);
        if ty == types::I8 {
            cur.func.dfg.replace(inst).icmp_imm(cc, above, span);
        } else {
            let flag = cur.ins().icmp_imm(cc, above, span);
            cur.func.dfg.replace(inst).uextend(ty, flag);
        }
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
}
