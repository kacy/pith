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

use super::counted_loop::{
    Counter, Dropped, Entry, Escapes, Flow, Test, copy_blocks, value_def_block,
};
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
    flow: Flow<'_>,
    lp: Loop,
    counter: &Counter,
    entry_args: &[Value],
    copies: &HashMap<Value, Value>,
) -> HashMap<Value, AccumInfo> {
    let Flow { cfg, loops, .. } = flow;
    let (header, iv_idx) = (counter.header, counter.index);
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

/// Arithmetic on values from 0 up, in a test that only holds when nothing wraps.
impl Test<'_, '_> {
    fn at_least_0(&mut self, v: Value) {
        let at_least_0 = IntCC::SignedGreaterThanOrEqual;
        let holds = self.cur.ins().icmp_imm(at_least_0, v, 0);
        self.and(holds);
    }

    fn mul(&mut self, a: Value, b: Value) -> Value {
        let high = self.cur.ins().umulhi(a, b);
        let product = self.cur.ins().imul(a, b);
        let no_high = self.cur.ins().icmp_imm(IntCC::Equal, high, 0);
        let at_least_0 = IntCC::SignedGreaterThanOrEqual;
        let no_sign = self.cur.ins().icmp_imm(at_least_0, product, 0);
        let fits = self.cur.ins().band(no_high, no_sign);
        self.and(fits);
        product
    }

    fn mul_const(&mut self, a: Value, by: i64) -> Value {
        let by = self.cur.ins().iconst(types::I64, by);
        self.mul(a, by)
    }

    fn add(&mut self, a: Value, b: Value) -> Value {
        let sum = self.cur.ins().iadd(a, b);
        self.at_least_0(sum);
        sum
    }

    /// `a + b`, or just `b` when there is no `a`.
    fn add_to(&mut self, a: Option<Value>, b: Value) -> Value {
        match a {
            Some(a) => self.add(a, b),
            None => b,
        }
    }

    /// `bound` is at most `limit` for a counter of `last`, and so for any before it.
    fn stays_below(&mut self, bound: &NonnegBound, last: Value, limit: i64) {
        let mut sum = match bound.coeff {
            0 => None,
            1 => Some(last),
            coeff => Some(self.mul_const(last, coeff)),
        };
        if bound.const_bias > 0 {
            let bias = self.cur.ins().iconst(types::I64, bound.const_bias);
            sum = Some(self.add_to(sum, bias));
        }
        if let Some(bias) = bound.inv_bias {
            self.at_least_0(bias);
            sum = Some(self.add_to(sum, bias));
        }
        if let (Some(sum), true) = (sum, limit < i64::MAX) {
            let at_most = IntCC::SignedLessThanOrEqual;
            let fits = self.cur.ins().icmp_imm(at_most, sum, limit);
            self.and(fits);
        }
    }

    /// What starts as `from` and grows by at most `step` on every pass fits a word at
    /// the end. `counters` is the sum of the counter over all passes.
    fn sum_fits(
        &mut self,
        (from, step): (Value, &NonnegBound),
        last: Value,
        passes: Value,
        counters: Option<Value>,
    ) {
        self.at_least_0(from);
        self.stays_below(step, last, i64::MAX);
        let mut sum = from;
        if let (Some(counters), true) = (counters, step.coeff > 0) {
            let part = match step.coeff {
                1 => counters,
                coeff => self.mul_const(counters, coeff),
            };
            sum = self.add(sum, part);
        }
        if step.const_bias > 0 {
            let part = self.mul_const(passes, step.const_bias);
            sum = self.add(sum, part);
        }
        if let Some(bias) = step.inv_bias {
            let part = self.mul(passes, bias);
            self.add(sum, part);
        }
    }

    /// The sum of the counter over all passes: `passes * (start + last) / 2`, with the
    /// even one of the two halved ahead of the product.
    fn sum_of_counters(&mut self, start: Value, last: Value, passes: Value) -> Value {
        let ends = self.cur.ins().iadd(start, last);
        let is_odd = self.cur.ins().band_imm(passes, 1);
        let half_passes = self.cur.ins().ushr_imm(passes, 1);
        let half_ends = self.cur.ins().ushr_imm(ends, 1);
        let a = self.cur.ins().select(is_odd, passes, half_passes);
        let b = self.cur.ins().select(is_odd, half_ends, ends);
        self.mul(a, b)
    }
}

/// Whether `lp` stays free of overflow, as a test at `cur`: it runs at least once,
/// from a counter of 0 or more, and every one of `guards` holds.
fn overflow_test(
    cur: &mut FuncCursor<'_>,
    counter: &Counter,
    start: Value,
    guards: &[OverflowGuard],
) -> Value {
    let bound = counter.bound;
    let mut test = Test::new(cur);
    test.at_least_0(start);
    let below = if counter.inclusive {
        IntCC::SignedLessThanOrEqual
    } else {
        IntCC::SignedLessThan
    };
    let enters = test.cur.ins().icmp(below, start, bound);
    test.and(enters);
    let last = if counter.inclusive {
        let below = IntCC::SignedLessThan;
        let fits = test.cur.ins().icmp_imm(below, bound, i64::MAX);
        test.and(fits);
        bound
    } else {
        test.cur.ins().iadd_imm(bound, -1)
    };

    // what a sum needs is worked out once, and not at all when there is no sum
    let steps = || {
        guards.iter().filter_map(|guard| match guard {
            OverflowGuard::MonotonicAccum { step, .. } => Some(step),
            OverflowGuard::BoundLe { .. } => None,
        })
    };
    let passes = steps().next().map(|_| {
        let passes = test.cur.ins().isub(bound, start);
        if counter.inclusive {
            test.cur.ins().iadd_imm(passes, 1)
        } else {
            passes
        }
    });
    let counters = passes
        .filter(|_| steps().any(|step| step.coeff > 0))
        .map(|passes| test.sum_of_counters(start, last, passes));
    for guard in guards {
        match (guard, passes) {
            (OverflowGuard::BoundLe { bound, limit }, _) => test.stays_below(bound, last, *limit),
            (OverflowGuard::MonotonicAccum { acc_init, step }, Some(passes)) => {
                test.sum_fits((*acc_init, step), last, passes, counters);
            }
            // `passes` is there for any sum, and without it the checks have to stay
            (OverflowGuard::MonotonicAccum { .. }, None) => {
                let never = test.cur.ins().iconst(types::I8, 0);
                test.and(never);
            }
        }
    }
    test.holds()
}

/// Copy a loop without the overflow checks that a test ahead of it can stand in for,
/// and enter the copy when the test holds.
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
    if !flow.is_outside(func, lp, counter.bound) {
        return false;
    }
    let accums = collect_monotonic_accums(func, flow, lp, &counter, &entry.args, &copies);

    let mut traps: HashSet<Inst> = HashSet::new();
    let mut guards: Vec<OverflowGuard> = Vec::new();
    for &block in blocks {
        if !flow.dominates(func, counter.body, block) {
            continue;
        }
        for inst in func.layout.block_insts(block) {
            let InstructionData::CondTrap { opcode, arg, code } = func.dfg.insts[inst] else {
                continue;
            };
            if opcode != Opcode::Trapnz || code != overflow_code {
                continue;
            }
            let iv = counter.value;
            if let Some(guard) =
                match_eliminable_overflow_trap(func, flow.loops, lp, &copies, iv, &accums, arg)
            {
                traps.insert(inst);
                guards.push(guard);
            }
        }
    }
    if traps.is_empty() {
        return false;
    }
    let Some(escapes) = Escapes::find(func, flow, blocks, blocks) else {
        return false;
    };

    escapes.pass_on(func, flow.cfg);
    let header = counter.header;
    let (ahead, jump) = entry.split(func, header);
    let dropped = Dropped {
        insts: traps,
        ..Dropped::default()
    };
    let copy = copy_blocks(func, blocks, header, ahead, &dropped);

    let line = func.srclocs[jump].expand(func.params.base_srcloc());
    let mut cur = FuncCursor::new(func).at_inst(jump);
    cur.set_srcloc(line);
    let holds = overflow_test(&mut cur, &counter, entry.args[counter.index], &guards);
    let args = entry.block_args();
    cur.ins().brif(holds, copy, &args, header, &args);
    func.layout.remove_inst(jump);
    for &block in blocks {
        func.layout.set_cold(block);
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
