//! Hoists monotonic signed-integer overflow traps out of small innermost
//! counted loops via guarded loop versioning.
//!
//! Checked arithmetic (`addc`, `mulc`) inside tight compute loops emits
//! per-iteration `trapnz` guards such as `i > MAX / 3` or `sum < 0` on a
//! non-negative accumulator `sum = sum + step(i)`. When the loop counts up by
//! `+1` from `start >= 0` through `max_iv` (`bound - 1` or `bound`), a single
//! preheader guard can prove that:
//! 1. Every bounded affine-in-`iv` expression stays in `[0, limit]`.
//! 2. Every monotonic non-negative accumulator `acc += step(i)` (with
//!    `0 <= step(i) <= coeff * i + const_bias + inv_bias`) satisfies
//!    `acc_init + count * (const_bias + inv_bias) + coeff * sum(start..=max_iv) <= i64::MAX`,
//!    using exact `umulhi` / sign-bit checks with zero risk of wrap-around.
//!
//! When the preheader guard passes, execution enters a cloned fast loop with
//! those proven-dead `trapnz` instructions removed (so `loop_poll` can batch
//! safepoints over a trap-free inner body). When the guard fails, execution
//! falls back to the original unmodified loop, preserving exact trap timing
//! and any side effects prior to overflow.

use cranelift::codegen::cursor::{Cursor, FuncCursor};
use cranelift::codegen::dominator_tree::DominatorTree;
use cranelift::codegen::flowgraph::ControlFlowGraph;
use cranelift::codegen::ir::condcodes::{CondCode, IntCC};
use cranelift::codegen::ir::instructions::BlockArg;
use cranelift::codegen::ir::{
    Block, BlockCall, Function, Inst, InstBuilder, InstructionData, Opcode, TrapCode, Type, Value,
    ValueDef, types,
};
use cranelift::codegen::loop_analysis::{Loop, LoopAnalysis};
use std::collections::{HashMap, HashSet};

use super::loop_bce::{
    can_clone_inst, decode_bool_cmp, find_loop_exit_brif, match_affine_iv, single_entry_block,
    value_def_block,
};
use super::loop_hoist::{const_i64, function_trivial_copies, loop_copies, resolve_copy};

/// Maximum basic blocks in an innermost loop considered for overflow versioning.
const MAX_LOOP_BLOCKS: usize = 24;

/// Maximum instructions in an innermost loop considered for overflow versioning.
const MAX_LOOP_INSTS: usize = 160;

/// Maximum recursion depth for affine upper-bound matching.
const MAX_BOUND_DEPTH: usize = 6;

/// Maximum versioned loops per function.
const MAX_VERSIONED_LOOPS: usize = 8;

/// Sound non-negative upper bound on an `i64` expression inside a counted loop
/// where `iv >= 0`:
///   `0 <= expr <= coeff * iv + const_bias + inv_bias`
/// with `coeff >= 0`, `const_bias >= 0`, and optional loop-invariant `inv_bias >= 0`.
///
/// The preheader guard always verifies `coeff * max_iv + const_bias + inv_bias <= i64::MAX`,
/// which by structural induction guarantees that no intermediate `iadd` or `imul`
/// inside `expr` can wrap signed `i64`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NonnegBound {
    coeff: i64,
    const_bias: i64,
    inv_bias: Option<Value>,
}

impl NonnegBound {
    fn add(self, other: Self) -> Option<Self> {
        let inv_bias = match (self.inv_bias, other.inv_bias) {
            (None, x) | (x, None) => x,
            (Some(_), Some(_)) => return None,
        };
        Some(Self {
            coeff: self.coeff.checked_add(other.coeff)?,
            const_bias: self.const_bias.checked_add(other.const_bias)?,
            inv_bias,
        })
    }

    fn scale(self, c: i64) -> Option<Self> {
        if c < 0 {
            return None;
        }
        if c == 0 {
            return Some(Self {
                coeff: 0,
                const_bias: 0,
                inv_bias: None,
            });
        }
        if c != 1 && self.inv_bias.is_some() {
            return None;
        }
        Some(Self {
            coeff: self.coeff.checked_mul(c)?,
            const_bias: self.const_bias.checked_mul(c)?,
            inv_bias: self.inv_bias,
        })
    }
}

fn nonneg_affine_bound(
    func: &Function,
    loops: &LoopAnalysis,
    lp: Loop,
    copies: &HashMap<Value, Value>,
    iv: Value,
    v: Value,
    depth: usize,
) -> Option<NonnegBound> {
    if depth > MAX_BOUND_DEPTH {
        return None;
    }
    let v = resolve_copy(func, copies, v);
    if func.dfg.value_type(v) != types::I64 {
        return None;
    }
    if v == iv {
        return Some(NonnegBound {
            coeff: 1,
            const_bias: 0,
            inv_bias: None,
        });
    }
    if let Some(k) = const_i64(func, copies, v) {
        return (k >= 0).then_some(NonnegBound {
            coeff: 0,
            const_bias: k,
            inv_bias: None,
        });
    }
    let def_blk = value_def_block(func, v)?;
    if !loops.is_in_loop(def_blk, lp) {
        return Some(NonnegBound {
            coeff: 0,
            const_bias: 0,
            inv_bias: Some(v),
        });
    }
    let ValueDef::Result(inst, 0) = func.dfg.value_def(v) else {
        return None;
    };
    match func.dfg.insts[inst] {
        InstructionData::BinaryImm64 {
            opcode: Opcode::IaddImm,
            arg,
            imm,
        } => {
            let k = i64::from(imm);
            if k < 0 {
                return None;
            }
            let a = nonneg_affine_bound(func, loops, lp, copies, iv, arg, depth + 1)?;
            a.add(NonnegBound {
                coeff: 0,
                const_bias: k,
                inv_bias: None,
            })
        }
        InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [lhs, rhs],
        } => {
            let a = nonneg_affine_bound(func, loops, lp, copies, iv, lhs, depth + 1)?;
            let b = nonneg_affine_bound(func, loops, lp, copies, iv, rhs, depth + 1)?;
            a.add(b)
        }
        InstructionData::BinaryImm64 {
            opcode: Opcode::ImulImm,
            arg,
            imm,
        } => {
            let c = i64::from(imm);
            let a = nonneg_affine_bound(func, loops, lp, copies, iv, arg, depth + 1)?;
            a.scale(c)
        }
        InstructionData::Binary {
            opcode: Opcode::Imul,
            args: [lhs, rhs],
        } => {
            if let Some(c) = const_i64(func, copies, rhs) {
                nonneg_affine_bound(func, loops, lp, copies, iv, lhs, depth + 1)?.scale(c)
            } else if let Some(c) = const_i64(func, copies, lhs) {
                nonneg_affine_bound(func, loops, lp, copies, iv, rhs, depth + 1)?.scale(c)
            } else {
                None
            }
        }
        InstructionData::BinaryImm64 {
            opcode: Opcode::IshlImm,
            arg,
            imm,
        } => {
            let s = i64::from(imm);
            if !(0..=62).contains(&s) {
                return None;
            }
            let a = nonneg_affine_bound(func, loops, lp, copies, iv, arg, depth + 1)?;
            a.scale(1i64 << (s as u32))
        }
        InstructionData::Binary {
            opcode: Opcode::Ishl,
            args: [lhs, rhs],
        } => {
            let s = const_i64(func, copies, rhs)?;
            if !(0..=62).contains(&s) {
                return None;
            }
            let a = nonneg_affine_bound(func, loops, lp, copies, iv, lhs, depth + 1)?;
            a.scale(1i64 << (s as u32))
        }
        InstructionData::Binary {
            opcode: Opcode::Urem,
            args: [_, rhs],
        } => {
            // `urem(x, k)` for `1 <= k <= i64::MAX` always lies in `0..=(k - 1)`.
            let k = const_i64(func, copies, rhs)?;
            (k > 0).then_some(NonnegBound {
                coeff: 0,
                const_bias: k - 1,
                inv_bias: None,
            })
        }
        InstructionData::Binary {
            opcode: Opcode::Srem,
            args: [lhs, rhs],
        } => {
            let k = const_i64(func, copies, rhs)?;
            if k <= 0 {
                return None;
            }
            // The remainder is negative when the dividend is, and the bound returned here
            // no longer mentions the dividend. The preheader therefore checks neither that
            // a loop-invariant part is non-negative nor that the dividend fits in 64 bits,
            // and a shift or a wrapping multiply that does not fit goes negative without a
            // trap. Only a dividend no larger than the counter itself needs neither check.
            let dividend = nonneg_affine_bound(func, loops, lp, copies, iv, lhs, depth + 1)?;
            if dividend.inv_bias.is_some() || dividend.coeff > 1 || dividend.const_bias > 0 {
                return None;
            }
            Some(NonnegBound {
                coeff: 0,
                const_bias: k - 1,
                inv_bias: None,
            })
        }
        InstructionData::BinaryImm64 {
            opcode: Opcode::BandImm,
            imm,
            ..
        } => {
            let mask = i64::from(imm);
            (mask >= 0).then_some(NonnegBound {
                coeff: 0,
                const_bias: mask,
                inv_bias: None,
            })
        }
        InstructionData::Binary {
            opcode: Opcode::Band,
            args: [lhs, rhs],
        } => {
            let mask = const_i64(func, copies, rhs).or_else(|| const_i64(func, copies, lhs))?;
            (mask >= 0).then_some(NonnegBound {
                coeff: 0,
                const_bias: mask,
                inv_bias: None,
            })
        }
        _ => None,
    }
}

/// One preheader safety condition proving an eliminated `trapnz` cannot fire.
enum OverflowGuard {
    /// Prove `0 <= expr <= bound(max_iv) <= limit` (with `limit >= 0`).
    BoundLe { bound: NonnegBound, limit: i64 },
    /// Prove monotonic non-negative accumulator `acc_init + sum(step(iv)) <= i64::MAX`.
    MonotonicAccum {
        acc_init: Value,
        step: NonnegBound,
    },
}

/// Information about a header block parameter updated solely by `acc + step`
/// (or left unchanged) across all loop back-edges.
struct AccumInfo {
    acc_init: Value,
    next_acc: Value,
    step: Value,
}

fn collect_monotonic_accums(
    func: &Function,
    cfg: &ControlFlowGraph,
    loops: &LoopAnalysis,
    lp: Loop,
    header: Block,
    entry_args: &[Value],
    iv_idx: usize,
    copies: &HashMap<Value, Value>,
) -> HashMap<Value, AccumInfo> {
    let header_params: Vec<Value> = func.dfg.block_params(header).to_vec();
    let mut out = HashMap::new();

    for (idx, &param) in header_params.iter().enumerate() {
        if idx == iv_idx || func.dfg.value_type(param) != types::I64 {
            continue;
        }
        let acc_init = entry_args[idx];
        if func.dfg.value_type(acc_init) != types::I64
            || value_def_block(func, acc_init).is_none_or(|b| loops.is_in_loop(b, lp))
        {
            continue;
        }
        let mut update_val: Option<Value> = None;
        let mut valid = true;
        for pred in cfg.pred_iter(header) {
            if !loops.is_in_loop(pred.block, lp) {
                continue;
            }
            for dest in func.dfg.insts[pred.inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                if dest.block(&func.dfg.value_lists) != header {
                    continue;
                }
                let Some(arg) = dest
                    .args(&func.dfg.value_lists)
                    .nth(idx)
                    .and_then(|a| a.as_value())
                    .map(|v| resolve_copy(func, copies, v))
                else {
                    valid = false;
                    break;
                };
                if arg == param {
                    continue;
                }
                match update_val {
                    None => update_val = Some(arg),
                    Some(prev) if prev == arg => {}
                    Some(_) => {
                        valid = false;
                        break;
                    }
                }
            }
            if !valid {
                break;
            }
        }
        if !valid {
            continue;
        }
        let Some(next_acc) = update_val else {
            continue;
        };
        let ValueDef::Result(def_inst, 0) = func.dfg.value_def(next_acc) else {
            continue;
        };
        let step = match func.dfg.insts[def_inst] {
            InstructionData::Binary {
                opcode: Opcode::Iadd,
                args: [a, b],
            } => {
                let ra = resolve_copy(func, copies, a);
                let rb = resolve_copy(func, copies, b);
                if ra == param {
                    rb
                } else if rb == param {
                    ra
                } else {
                    continue;
                }
            }
            _ => continue,
        };
        out.insert(
            next_acc,
            AccumInfo {
                acc_init,
                next_acc,
                step,
            },
        );
    }

    out
}

/// Extract `(cc, lhs, const_rhs)` when `cond` is a direct comparison against a constant.
fn decode_const_cmp(
    func: &Function,
    copies: &HashMap<Value, Value>,
    cond: Value,
) -> Option<(IntCC, Value, i64)> {
    let cond = resolve_copy(func, copies, cond);
    let ValueDef::Result(inst, 0) = func.dfg.value_def(cond) else {
        return None;
    };
    match func.dfg.insts[inst] {
        InstructionData::IntCompareImm {
            opcode: Opcode::IcmpImm,
            cond: cc,
            arg,
            imm,
        } => Some((cc, resolve_copy(func, copies, arg), i64::from(imm))),
        InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            cond: cc,
            args: [a, b],
        } => {
            if let Some(k) = const_i64(func, copies, b) {
                Some((cc, resolve_copy(func, copies, a), k))
            } else if let Some(k) = const_i64(func, copies, a) {
                Some((cc.swap_args(), resolve_copy(func, copies, b), k))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn match_eliminable_overflow_trap(
    func: &Function,
    loops: &LoopAnalysis,
    lp: Loop,
    copies: &HashMap<Value, Value>,
    iv: Value,
    accums: &HashMap<Value, AccumInfo>,
    cond: Value,
) -> Option<OverflowGuard> {
    let cond = resolve_copy(func, copies, cond);

    // 1. Constant-operand comparisons (`x > hi`, `x >= hi + 1`, `x < lo`,
    //    `(x - lo) >u span`, `next_acc < 0`).
    if let Some((cc, lhs, k)) = decode_const_cmp(func, copies, cond) {
        // Rule 4a: `next_acc < 0` on a monotonic accumulator.
        if cc == IntCC::SignedLessThan && k <= 0 {
            if let Some(acc) = accums.get(&lhs) {
                let step = nonneg_affine_bound(func, loops, lp, copies, iv, acc.step, 0)?;
                return Some(OverflowGuard::MonotonicAccum {
                    acc_init: acc.acc_init,
                    step,
                });
            }
        }

        // Rule 1: `expr > hi` or `expr >= limit_plus_one`.
        if let Some(hi) = match cc {
            IntCC::SignedGreaterThan => Some(k),
            IntCC::SignedGreaterThanOrEqual => k.checked_sub(1),
            _ => None,
        } {
            if hi >= 0 {
                if let Some(bound) = nonneg_affine_bound(func, loops, lp, copies, iv, lhs, 0) {
                    return Some(OverflowGuard::BoundLe { bound, limit: hi });
                }
            }
        }

        // Rule 2: `expr < lo` (or `expr <= lo - 1`) with `lo <= 0` -> holds
        // whenever `0 <= expr <= i64::MAX`.
        if matches!(
            (cc, k),
            (IntCC::SignedLessThan, k) if k <= 0
        ) || matches!(
            (cc, k),
            (IntCC::SignedLessThanOrEqual, k) if k < 0
        ) {
            if let Some(bound) = nonneg_affine_bound(func, loops, lp, copies, iv, lhs, 0) {
                return Some(OverflowGuard::BoundLe {
                    bound,
                    limit: i64::MAX,
                });
            }
        }

        // Rule 3: unsigned range guard `(expr - lo) >u span` emitted by
        // `emit_checked_int_arith` for general two-sided constant checks.
        if cc == IntCC::UnsignedGreaterThan {
            if let ValueDef::Result(shift_inst, 0) = func.dfg.value_def(lhs) {
                if let InstructionData::BinaryImm64 {
                    opcode: Opcode::IaddImm,
                    arg: expr,
                    imm: neg_lo,
                } = func.dfg.insts[shift_inst]
                {
                    let lo = i64::from(neg_lo).wrapping_neg();
                    let hi128 = (lo as i128) + (k as u64 as i128);
                    if lo <= 0 && hi128 >= 0 {
                        let hi = hi128.min(i64::MAX as i128) as i64;
                        if let Some(bound) =
                            nonneg_affine_bound(func, loops, lp, copies, iv, expr, 0)
                        {
                            return Some(OverflowGuard::BoundLe { bound, limit: hi });
                        }
                    }
                }
            }
        }
    }

    // Rule 4b: `next_acc < acc` or `next_acc < step` emitted when `acc_init`
    // was not statically proven non-negative before lowering.
    if let ValueDef::Result(inst, 0) = func.dfg.value_def(cond) {
        if let InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            cond: cc,
            args: [a, b],
        } = func.dfg.insts[inst]
        {
            let ra = resolve_copy(func, copies, a);
            let rb = resolve_copy(func, copies, b);
            let (lhs, rhs) = match cc {
                IntCC::SignedLessThan => (ra, rb),
                IntCC::SignedGreaterThan => (rb, ra),
                _ => return None,
            };
            if let Some(acc) = accums.get(&lhs) {
                let ValueDef::Result(add_inst, 0) = func.dfg.value_def(acc.next_acc) else {
                    return None;
                };
                if let InstructionData::Binary {
                    opcode: Opcode::Iadd,
                    args: [aa, ab],
                } = func.dfg.insts[add_inst]
                {
                    let raa = resolve_copy(func, copies, aa);
                    let rab = resolve_copy(func, copies, ab);
                    if rhs == raa || rhs == rab {
                        let step = nonneg_affine_bound(func, loops, lp, copies, iv, acc.step, 0)?;
                        return Some(OverflowGuard::MonotonicAccum {
                            acc_init: acc.acc_init,
                            step,
                        });
                    }
                }
            }
        }
    }

    None
}

/// Multiply two unsigned `u64` values and verify the exact 128-bit product fits
/// in signed `[0, i64::MAX]`.
fn emit_checked_nonneg_mul(cur: &mut FuncCursor<'_>, a: Value, b: Value) -> (Value, Value) {
    let hi = cur.ins().umulhi(a, b);
    let lo = cur.ins().imul(a, b);
    let hi_zero = cur.ins().icmp_imm(IntCC::Equal, hi, 0);
    let lo_nonneg = cur.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, lo, 0);
    let ok = cur.ins().band(hi_zero, lo_nonneg);
    (lo, ok)
}

/// Add two values in `[0, i64::MAX]` and verify their exact sum stays in `[0, i64::MAX]`.
fn emit_checked_nonneg_add(cur: &mut FuncCursor<'_>, a: Value, b: Value) -> (Value, Value) {
    let sum = cur.ins().iadd(a, b);
    let ok = cur.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, sum, 0);
    (sum, ok)
}

/// Emit `bound(max_iv) <= limit` (and non-negativity of any `inv_bias`),
/// ANDing all checks into `acc_ok`.
fn emit_bound_le(
    cur: &mut FuncCursor<'_>,
    bound: &NonnegBound,
    max_iv: Value,
    limit: i64,
    mut acc_ok: Value,
) -> Value {
    let mut cur_sum: Option<Value> = if bound.coeff == 0 {
        None
    } else if bound.coeff == 1 {
        Some(max_iv)
    } else {
        let cv = cur.ins().iconst(types::I64, bound.coeff);
        let (p, ok) = emit_checked_nonneg_mul(cur, max_iv, cv);
        acc_ok = cur.ins().band(acc_ok, ok);
        Some(p)
    };

    if bound.const_bias > 0 {
        let bv = cur.ins().iconst(types::I64, bound.const_bias);
        cur_sum = Some(match cur_sum {
            Some(s) => {
                let (s2, ok) = emit_checked_nonneg_add(cur, s, bv);
                acc_ok = cur.ins().band(acc_ok, ok);
                s2
            }
            None => bv,
        });
    }

    if let Some(inv) = bound.inv_bias {
        let inv_nn = cur.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, inv, 0);
        acc_ok = cur.ins().band(acc_ok, inv_nn);
        cur_sum = Some(match cur_sum {
            Some(s) => {
                let (s2, ok) = emit_checked_nonneg_add(cur, s, inv);
                acc_ok = cur.ins().band(acc_ok, ok);
                s2
            }
            None => inv,
        });
    }

    if limit < i64::MAX {
        if let Some(s) = cur_sum {
            let le = cur.ins().icmp_imm(IntCC::SignedLessThanOrEqual, s, limit);
            acc_ok = cur.ins().band(acc_ok, le);
        }
    }
    acc_ok
}

fn try_version_overflow_loop(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    domtree: &DominatorTree,
    loops: &LoopAnalysis,
    lp: Loop,
    blocks: &[Block],
    trivial_copies: &HashMap<Value, Value>,
    overflow_code: TrapCode,
) -> bool {
    let Some(entry) = single_entry_block(func, cfg, loops, lp) else {
        return false;
    };
    let header = loops.loop_header(lp);
    let Some(entry_term) = func.layout.last_inst(entry) else {
        return false;
    };
    let (entry_brif_arm, entry_args) = match func.dfg.insts[entry_term] {
        InstructionData::Jump {
            opcode: Opcode::Jump,
            destination,
        } if destination.block(&func.dfg.value_lists) == header => {
            let Some(args): Option<Vec<Value>> = destination
                .args(&func.dfg.value_lists)
                .map(|a| a.as_value().map(|v| func.dfg.resolve_aliases(v)))
                .collect()
            else {
                return false;
            };
            (None, args)
        }
        InstructionData::Brif {
            opcode: Opcode::Brif,
            blocks: [b0, b1],
            ..
        } => {
            let m0 = b0.block(&func.dfg.value_lists) == header;
            let m1 = b1.block(&func.dfg.value_lists) == header;
            if m0 == m1 {
                return false;
            }
            let (arm_idx, dest) = if m0 { (0usize, b0) } else { (1usize, b1) };
            let Some(args): Option<Vec<Value>> = dest
                .args(&func.dfg.value_lists)
                .map(|a| a.as_value().map(|v| func.dfg.resolve_aliases(v)))
                .collect()
            else {
                return false;
            };
            (Some(arm_idx), args)
        }
        _ => return false,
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
        || value_def_block(func, bound).is_none_or(|b| loops.is_in_loop(b, lp))
    {
        return false;
    }
    let start = entry_args[iv_idx];
    if func.dfg.value_type(start) != types::I64
        || value_def_block(func, start).is_none_or(|b| loops.is_in_loop(b, lp))
    {
        return false;
    }

    // Verify every back-edge to `header` inside `lp` is dominated by `body_blk`
    // and steps `iv` by exactly +1.
    let mut saw_back_edge = false;
    for pred in cfg.pred_iter(header) {
        if !loops.is_in_loop(pred.block, lp) {
            continue;
        }
        if !domtree.dominates(body_blk, pred.block, &func.layout) {
            return false;
        }
        saw_back_edge = true;
        for dest in func.dfg.insts[pred.inst]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        {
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

    let accums = collect_monotonic_accums(
        func,
        cfg,
        loops,
        lp,
        header,
        &entry_args,
        iv_idx,
        &copies,
    );

    // Scan blocks dominated by `body_blk` for eliminable overflow `trapnz` insts.
    let mut elim_traps: HashSet<Inst> = HashSet::new();
    let mut guards: Vec<OverflowGuard> = Vec::new();
    for &b in blocks {
        if !domtree.dominates(body_blk, b, &func.layout) {
            continue;
        }
        for inst in func.layout.block_insts(b) {
            if let InstructionData::CondTrap {
                opcode: Opcode::Trapnz,
                arg: cond,
                code,
            } = func.dfg.insts[inst]
            {
                if code != overflow_code {
                    continue;
                }
                if let Some(guard) =
                    match_eliminable_overflow_trap(func, loops, lp, &copies, iv, &accums, cond)
                {
                    elim_traps.insert(inst);
                    guards.push(guard);
                }
            }
        }
    }
    if elim_traps.is_empty() {
        return false;
    }

    // Verify all instructions in `blocks` can be cloned cleanly and check for
    // values defined inside `lp` that escape outside `lp`.
    let in_loop: HashSet<Block> = blocks.iter().copied().collect();
    let mut all_loop_defs: HashSet<Value> = HashSet::new();
    for &b in blocks {
        for &p in func.dfg.block_params(b) {
            all_loop_defs.insert(p);
        }
        let last = func.layout.last_inst(b);
        for inst in func.layout.block_insts(b) {
            if !can_clone_inst(func, inst, Some(inst) == last) {
                return false;
            }
            for &r in func.dfg.inst_results(inst) {
                all_loop_defs.insert(r);
            }
            for dest in func.dfg.insts[inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                for arg in dest.args(&func.dfg.value_lists) {
                    if arg.as_value().is_none() {
                        return false;
                    }
                }
            }
        }
    }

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
        let mut exit_targets: HashSet<Block> = HashSet::new();
        for &b in blocks {
            for inst in func.layout.block_insts(b) {
                for dest in func.dfg.insts[inst]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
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
            for dest in dfg.insts[pred_inst]
                .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)
            {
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

    // 1b. Split single-arm `brif` entry edge if needed.
    let (guard_entry, guard_term) = if let Some(arm_idx) = entry_brif_arm {
        let pre = func.dfg.make_block();
        func.layout.insert_block_after(pre, entry);
        let pre_call = BlockCall::new(pre, [], &mut func.dfg.value_lists);
        if let InstructionData::Brif {
            blocks: ref mut br_blocks,
            ..
        } = func.dfg.insts[entry_term]
        {
            br_blocks[arm_idx] = pre_call;
        }
        let args_ba: Vec<BlockArg> = entry_args.iter().map(|&v| BlockArg::Value(v)).collect();
        let loc = func.srclocs[entry_term].expand(func.params.base_srcloc());
        let pre_term = {
            let mut cur = FuncCursor::new(func).at_bottom(pre);
            cur.set_srcloc(loc);
            cur.ins().jump(header, &args_ba)
        };
        (pre, pre_term)
    } else {
        (entry, entry_term)
    };

    // 2. Clone loop blocks and params for the trap-free fast copy.
    let mut block_map: HashMap<Block, Block> = HashMap::with_capacity(blocks.len());
    let mut val_map: HashMap<Value, Value> = HashMap::new();
    let mut prev_blk = guard_entry;
    for &orig_b in blocks {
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

    // 3. Clone instructions, dropping every proven-dead `trapnz` in `elim_traps`.
    let mut cloned_insts: Vec<Inst> = Vec::new();
    let mut block_terms: Vec<(Block, Block, Inst)> = Vec::with_capacity(blocks.len());
    for &orig_b in blocks {
        let new_b = block_map[&orig_b];
        let insts: Vec<Inst> = func.layout.block_insts(orig_b).collect();
        let Some((&term, body)) = insts.split_last() else {
            continue;
        };
        for &orig_inst in body {
            if elim_traps.contains(&orig_inst) {
                continue;
            }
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

    func.dfg.resolve_all_aliases();
    for ni in cloned_insts {
        func.dfg
            .map_inst_values(ni, |v| val_map.get(&v).copied().unwrap_or(v));
    }

    let map_val = |func: &Function, val_map: &HashMap<Value, Value>, v: Value| -> Value {
        let rv = func.dfg.resolve_aliases(v);
        val_map.get(&rv).copied().unwrap_or(rv)
    };
    let map_dest = |func: &Function,
                    block_map: &HashMap<Block, Block>,
                    val_map: &HashMap<Value, Value>,
                    dest: BlockCall|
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

    for (_, new_b, term) in block_terms {
        let loc = func.srclocs[term];
        let expanded_loc = loc.expand(func.params.base_srcloc());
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

    // 4. Emit preheader guard before `guard_term` and branch to `fast_header`
    //    when all overflow safety conditions hold, else fall back to `header`.
    let fast_header = block_map[&header];
    let entry_args_ba: Vec<BlockArg> = entry_args.iter().map(|&v| BlockArg::Value(v)).collect();
    let entry_loc = func.srclocs[guard_term].expand(func.params.base_srcloc());

    let needs_count = guards
        .iter()
        .any(|g| matches!(g, OverflowGuard::MonotonicAccum { .. }));
    let needs_tri = guards.iter().any(|g| {
        matches!(
            g,
            OverflowGuard::MonotonicAccum {
                step: NonnegBound { coeff, .. },
                ..
            } if *coeff > 0
        )
    });

    {
        let mut cur = FuncCursor::new(func).at_inst(guard_term);
        cur.set_srcloc(entry_loc);

        let start_nn = cur
            .ins()
            .icmp_imm(IntCC::SignedGreaterThanOrEqual, start, 0);
        let enters = if inclusive {
            cur.ins().icmp(IntCC::SignedLessThanOrEqual, start, bound)
        } else {
            cur.ins().icmp(IntCC::SignedLessThan, start, bound)
        };
        let mut all_ok = cur.ins().band(start_nn, enters);

        let max_iv = if inclusive {
            let not_max = cur.ins().icmp_imm(IntCC::SignedLessThan, bound, i64::MAX);
            all_ok = cur.ins().band(all_ok, not_max);
            bound
        } else {
            cur.ins().iadd_imm(bound, -1)
        };

        let count_val = if needs_count {
            let diff = cur.ins().isub(bound, start);
            Some(if inclusive {
                cur.ins().iadd_imm(diff, 1)
            } else {
                diff
            })
        } else {
            None
        };

        let tri_val = if needs_tri {
            count_val.map(|count| {
                let sum_ends = cur.ins().iadd(start, max_iv);
                let count_odd = cur.ins().band_imm(count, 1);
                let count_half = cur.ins().ushr_imm(count, 1);
                let sum_half = cur.ins().ushr_imm(sum_ends, 1);
                let tri_a = cur.ins().select(count_odd, count, count_half);
                let tri_b = cur.ins().select(count_odd, sum_half, sum_ends);
                let (tri_sum, tri_ok) = emit_checked_nonneg_mul(&mut cur, tri_a, tri_b);
                all_ok = cur.ins().band(all_ok, tri_ok);
                tri_sum
            })
        } else {
            None
        };

        for guard in &guards {
            match guard {
                OverflowGuard::BoundLe { bound, limit } => {
                    all_ok = emit_bound_le(&mut cur, bound, max_iv, *limit, all_ok);
                }
                OverflowGuard::MonotonicAccum { acc_init, step } => {
                    let Some(count) = count_val else {
                        continue;
                    };
                    let acc_nn = cur
                        .ins()
                        .icmp_imm(IntCC::SignedGreaterThanOrEqual, *acc_init, 0);
                    all_ok = cur.ins().band(all_ok, acc_nn);
                    all_ok = emit_bound_le(&mut cur, step, max_iv, i64::MAX, all_ok);

                    let mut running = *acc_init;
                    if step.coeff > 0 {
                        if let Some(tri_sum) = tri_val {
                            let coeff_term = if step.coeff == 1 {
                                tri_sum
                            } else {
                                let cv = cur.ins().iconst(types::I64, step.coeff);
                                let (p, ok) = emit_checked_nonneg_mul(&mut cur, tri_sum, cv);
                                all_ok = cur.ins().band(all_ok, ok);
                                p
                            };
                            let (r2, ok) = emit_checked_nonneg_add(&mut cur, running, coeff_term);
                            all_ok = cur.ins().band(all_ok, ok);
                            running = r2;
                        }
                    }
                    if step.const_bias > 0 {
                        let bv = cur.ins().iconst(types::I64, step.const_bias);
                        let (bterm, ok1) = emit_checked_nonneg_mul(&mut cur, count, bv);
                        all_ok = cur.ins().band(all_ok, ok1);
                        let (r2, ok2) = emit_checked_nonneg_add(&mut cur, running, bterm);
                        all_ok = cur.ins().band(all_ok, ok2);
                        running = r2;
                    }
                    if let Some(inv) = step.inv_bias {
                        let (iterm, ok1) = emit_checked_nonneg_mul(&mut cur, count, inv);
                        all_ok = cur.ins().band(all_ok, ok1);
                        let (_, ok2) = emit_checked_nonneg_add(&mut cur, running, iterm);
                        all_ok = cur.ins().band(all_ok, ok2);
                    }
                }
            }
        }

        cur.ins()
            .brif(all_ok, fast_header, &entry_args_ba, header, &entry_args_ba);
    }
    func.layout.remove_inst(guard_term);
    for &orig_b in blocks {
        func.layout.set_cold(orig_b);
    }
    true
}

/// Version small innermost counted loops to hoist proven-safe overflow traps
/// (`trapnz` with `overflow_code`) into a single preheader range check.
pub(crate) fn hoist_counted_loop_overflow_checks(
    func: &mut Function,
    overflow_code: TrapCode,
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
            if func.layout.is_cold(header) || !attempted_headers.insert(header) {
                continue;
            }
            let blocks: Vec<Block> = rpo
                .iter()
                .copied()
                .filter(|&b| loops.is_in_loop(b, lp))
                .collect();
            let inst_count: usize = blocks
                .iter()
                .map(|&b| func.layout.block_insts(b).count())
                .sum();
            if blocks.len() > MAX_LOOP_BLOCKS || inst_count > MAX_LOOP_INSTS {
                continue;
            }
            if try_version_overflow_loop(
                func,
                &cfg,
                &domtree,
                &loops,
                lp,
                &blocks,
                &trivial_copies,
                overflow_code,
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
    fn hoists_mul_and_monotonic_accum_overflow_traps() {
        let ov = TrapCode::unwrap_user(1);
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.returns.push(AbiParam::new(types::I64));

        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let entry = b.create_block();
        let header = b.create_block();
        let body = b.create_block();
        let exit = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.append_block_param(header, types::I64); // i
        b.append_block_param(header, types::I64); // sum
        b.append_block_param(exit, types::I64);

        b.switch_to_block(entry);
        let n = b.block_params(entry)[0];
        let zero = b.ins().iconst(types::I64, 0);
        b.ins()
            .jump(header, &[BlockArg::Value(zero), BlockArg::Value(zero)]);

        b.switch_to_block(header);
        let i = b.block_params(header)[0];
        let sum = b.block_params(header)[1];
        let cond = b.ins().icmp(IntCC::SignedLessThan, i, n);
        b.ins()
            .brif(cond, body, &[], exit, &[BlockArg::Value(sum)]);

        b.switch_to_block(body);
        let mul_ov = b.ins().icmp_imm(IntCC::SignedGreaterThan, i, i64::MAX / 3);
        b.ins().trapnz(mul_ov, ov);
        let prod = b.ins().imul_imm(i, 3);
        let next_sum = b.ins().iadd(sum, prod);
        let sum_ov = b.ins().icmp_imm(IntCC::SignedLessThan, next_sum, 0);
        b.ins().trapnz(sum_ov, ov);
        let i_next = b.ins().iadd_imm(i, 1);
        b.ins().jump(
            header,
            &[BlockArg::Value(i_next), BlockArg::Value(next_sum)],
        );

        b.switch_to_block(exit);
        let rv = b.block_params(exit)[0];
        b.ins().return_(&[rv]);
        b.seal_all_blocks();
        b.finalize();

        assert!(hoist_counted_loop_overflow_checks(&mut func, ov));
        verify(&func);

        let clif = format!("{}", func.display());
        assert!(clif.contains("umulhi"), "expected exact umulhi guard:\n{clif}");
        // There should be a cloned loop body with zero `trapnz` instructions.
        let trap_free_mul_body = func.layout.blocks().any(|blk| {
            let has_mul = func
                .layout
                .block_insts(blk)
                .any(|i| func.dfg.insts[i].opcode() == Opcode::ImulImm);
            let has_trap = func
                .layout
                .block_insts(blk)
                .any(|i| func.dfg.insts[i].opcode() == Opcode::Trapnz);
            has_mul && !has_trap
        });
        assert!(
            trap_free_mul_body,
            "expected a trap-free fast loop body with imul_imm:\n{clif}"
        );
        assert!(
            func.layout.is_cold(header) && func.layout.is_cold(body),
            "expected fallback overflow loop blocks to be marked cold:\n{clif}"
        );
    }

    /// `for i in 0..n { trap if (dividend % 10) < 0 }`, where the dividend is
    /// `i`, or `m + i` with `m` a parameter. Returns whether the trap was hoisted.
    enum Dividend {
        Counter,
        CounterPlusInvariant,
        ShiftedCounter,
    }

    fn hoists_remainder_trap(dividend: Dividend) -> bool {
        let ov = TrapCode::unwrap_user(1);
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.params.push(AbiParam::new(types::I64));

        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let entry = b.create_block();
        let header = b.create_block();
        let body = b.create_block();
        let exit = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.append_block_param(header, types::I64);

        b.switch_to_block(entry);
        let (n, m) = (b.block_params(entry)[0], b.block_params(entry)[1]);
        let zero = b.ins().iconst(types::I64, 0);
        b.ins().jump(header, &[BlockArg::Value(zero)]);

        b.switch_to_block(header);
        let i = b.block_params(header)[0];
        let cond = b.ins().icmp(IntCC::SignedLessThan, i, n);
        b.ins().brif(cond, body, &[], exit, &[]);

        b.switch_to_block(body);
        let dividend = match dividend {
            Dividend::Counter => i,
            Dividend::CounterPlusInvariant => b.ins().iadd(m, i),
            Dividend::ShiftedCounter => b.ins().ishl_imm(i, 60),
        };
        let ten = b.ins().iconst(types::I64, 10);
        let rem = b.ins().srem(dividend, ten);
        let negative = b.ins().icmp_imm(IntCC::SignedLessThan, rem, 0);
        b.ins().trapnz(negative, ov);
        let i_next = b.ins().iadd_imm(i, 1);
        b.ins().jump(header, &[BlockArg::Value(i_next)]);

        b.switch_to_block(exit);
        b.ins().return_(&[]);
        b.seal_all_blocks();
        b.finalize();

        let hoisted = hoist_counted_loop_overflow_checks(&mut func, ov);
        verify(&func);
        hoisted
    }

    #[test]
    fn a_remainder_is_only_non_negative_when_its_dividend_is() {
        assert!(hoists_remainder_trap(Dividend::Counter));
        assert!(!hoists_remainder_trap(Dividend::CounterPlusInvariant));
        assert!(!hoists_remainder_trap(Dividend::ShiftedCounter));
    }

    #[test]
    fn ignores_non_overflow_traps_and_non_monotonic_updates() {
        let ov = TrapCode::unwrap_user(1);
        let other = TrapCode::unwrap_user(2);
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.returns.push(AbiParam::new(types::I64));

        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let entry = b.create_block();
        let header = b.create_block();
        let body = b.create_block();
        let exit = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.append_block_param(header, types::I64);
        b.append_block_param(header, types::I64);
        b.append_block_param(exit, types::I64);

        b.switch_to_block(entry);
        let n = b.block_params(entry)[0];
        let zero = b.ins().iconst(types::I64, 0);
        b.ins()
            .jump(header, &[BlockArg::Value(zero), BlockArg::Value(zero)]);

        b.switch_to_block(header);
        let i = b.block_params(header)[0];
        let sum = b.block_params(header)[1];
        let cond = b.ins().icmp(IntCC::SignedLessThan, i, n);
        b.ins()
            .brif(cond, body, &[], exit, &[BlockArg::Value(sum)]);

        b.switch_to_block(body);
        // Different trap code must never be hoisted.
        let t = b.ins().icmp_imm(IntCC::SignedGreaterThan, i, 10);
        b.ins().trapnz(t, other);
        // Non-affine step (`sum * i`) must not be hoisted.
        let next_sum = b.ins().imul(sum, i);
        let ov_chk = b.ins().icmp_imm(IntCC::SignedLessThan, next_sum, 0);
        b.ins().trapnz(ov_chk, ov);
        let i_next = b.ins().iadd_imm(i, 1);
        b.ins().jump(
            header,
            &[BlockArg::Value(i_next), BlockArg::Value(next_sum)],
        );

        b.switch_to_block(exit);
        let rv = b.block_params(exit)[0];
        b.ins().return_(&[rv]);
        b.seal_all_blocks();
        b.finalize();

        assert!(!hoist_counted_loop_overflow_checks(&mut func, ov));
        verify(&func);
    }
}
