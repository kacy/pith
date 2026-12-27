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
use cranelift::codegen::ir::{
    Block, Function, Inst, InstBuilder, InstructionData, Opcode, TrapCode, Value, ValueDef, types,
};
use cranelift::codegen::loop_analysis::{Loop, LoopAnalysis};
use std::collections::{HashMap, HashSet};

use super::counted_loop::{Counter, Dropped, Entry, Escapes, Flow, copy_blocks, value_def_block};
use super::loop_hoist::{const_i64, function_trivial_copies, resolve_copy};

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
    MonotonicAccum { acc_init: Value, step: NonnegBound },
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
    flow: Flow<'_>,
    lp: Loop,
    blocks: &[Block],
    trivial_copies: &HashMap<Value, Value>,
    overflow_code: TrapCode,
) -> bool {
    let copies = flow.copies(func, blocks, trivial_copies);
    let (Some(entry), Some(counter)) = (
        Entry::find(func, flow, lp),
        Counter::find(func, flow, lp, &copies),
    ) else {
        return false;
    };
    let Counter {
        header,
        value: iv,
        bound,
        inclusive,
        ..
    } = counter;
    if !flow.is_outside(func, lp, bound) {
        return false;
    }
    let start = entry.args[counter.index];
    let Flow { cfg, loops, .. } = flow;

    let accums = collect_monotonic_accums(
        func,
        cfg,
        loops,
        lp,
        header,
        &entry.args,
        counter.index,
        &copies,
    );

    // Scan blocks dominated by the body for eliminable overflow `trapnz` insts.
    let mut elim_traps: HashSet<Inst> = HashSet::new();
    let mut guards: Vec<OverflowGuard> = Vec::new();
    for &b in blocks {
        if !flow.dominates(func, counter.body, b) {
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

    let Some(escapes) = Escapes::find(func, flow, blocks, blocks) else {
        return false;
    };

    // The copy has none of the traps. It is entered when all overflow safety
    // conditions hold, and the loop as it was otherwise.
    escapes.pass_on(func, cfg);
    let (guard_entry, guard_term) = entry.split(func, header);
    let dropped = Dropped {
        insts: elim_traps,
        ..Dropped::default()
    };
    let fast_header = copy_blocks(func, blocks, header, guard_entry, &dropped);
    let entry_args = entry.block_args();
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
            .brif(all_ok, fast_header, &entry_args, header, &entry_args);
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
        let mut candidates: Vec<Loop> =
            loops.loops().filter(|lp| !has_child.contains(lp)).collect();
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
            let flow = Flow {
                cfg: &cfg,
                domtree: &domtree,
                loops: &loops,
            };
            if try_version_overflow_loop(func, flow, lp, &blocks, &trivial_copies, overflow_code) {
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
    use cranelift::codegen::ir::BlockArg;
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
        b.ins().brif(cond, body, &[], exit, &[BlockArg::Value(sum)]);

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
        assert!(
            clif.contains("umulhi"),
            "expected exact umulhi guard:\n{clif}"
        );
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
        b.ins().brif(cond, body, &[], exit, &[BlockArg::Value(sum)]);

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
