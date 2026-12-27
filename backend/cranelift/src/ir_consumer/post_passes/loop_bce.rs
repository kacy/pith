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
use cranelift::codegen::ir::condcodes::IntCC;
use cranelift::codegen::ir::{
    Block, Function, Inst, InstBuilder, InstructionData, Value, ValueDef, types,
};
use cranelift::codegen::loop_analysis::{Loop, LoopAnalysis};
use std::collections::{HashMap, HashSet};

use super::counted_loop::{
    Counter, Dropped, Entry, Escapes, Flow, copy_blocks, decode_bool_cmp, match_affine_iv,
    single_entry_block, value_def_block,
};
use super::loop_hoist::{
    HoistCallSets, calls_out, const_i64, function_trivial_copies, is_pure, releases_something,
    resolve_copy, safe_releases_in,
};
use super::stack_slot_elim;

/// Maximum number of blocks in a loop eligible for fast/slow versioning.
const MAX_LOOP_BLOCKS: usize = 48;

/// Maximum total instructions in a loop eligible for fast/slow versioning.
const MAX_LOOP_INSTS: usize = 320;

/// Larger pre-pruning budget for an outer loop containing innermost child
/// loops: cold fallback blocks from both loops are dropped from the fast copy,
/// which must still fit `MAX_LOOP_BLOCKS` and `MAX_LOOP_INSTS`.
const MAX_NESTED_LOOP_BLOCKS: usize = 128;
const MAX_NESTED_LOOP_INSTS: usize = 640;

/// Most blocks of a loop for each check its copy drops. A check that passes is
/// cheap, and choosing between the two copies costs something on every entry:
/// in a long, branchy body run a few times over it does not pay (protobuf
/// encoding has one of 46 blocks for one check, and lost 4%). A scan that puts
/// each character in one of a few classes is about 20 blocks, and there it does.
const MAX_BLOCKS_PER_CHECK: usize = 24;

/// Maximum recursion depth when hoisting pure loop-invariant limit expressions.
const MAX_PURE_DEPTH: usize = 8;

/// Maximum number of distinct `(offset, limit)` guard predicates per loop.
const MAX_GUARDS: usize = 24;

/// Maximum versioning iterations per function (guards against runaway growth).
const MAX_VERSIONED_LOOPS: usize = 16;

/// A place in a list that a loop reads or stores: the counter plus an offset, and
/// the list's length.
type Access = (i64, Value);

/// Whether `v` has one value while `lp` runs: it is defined ahead of the loop, or
/// worked out from such values by instructions that can move there.
fn is_invariant(
    func: &Function,
    flow: Flow<'_>,
    lp: Loop,
    copies: &HashMap<Value, Value>,
    v: Value,
    depth: usize,
) -> bool {
    if depth > MAX_PURE_DEPTH {
        return false;
    }
    let v = resolve_copy(func, copies, v);
    if flow.is_outside(func, lp, v) {
        return true;
    }
    let ValueDef::Result(inst, _) = func.dfg.value_def(v) else {
        return false;
    };
    is_pure(func, inst)
        && !matches!(func.dfg.insts[inst], InstructionData::MultiAry { .. })
        && func
            .dfg
            .inst_values(inst)
            .all(|arg| is_invariant(func, flow, lp, copies, arg, depth + 1))
}

/// Makes the invariant values of a loop available ahead of it.
struct Ahead<'a> {
    flow: Flow<'a>,
    lp: Loop,
    copies: &'a HashMap<Value, Value>,
    /// The jump into the loop, which the instructions go in front of.
    jump: Inst,
    known: HashMap<Value, Value>,
}

impl Ahead<'_> {
    fn value(&mut self, func: &mut Function, v: Value) -> Value {
        let v = resolve_copy(func, self.copies, v);
        if let Some(&known) = self.known.get(&v) {
            return known;
        }
        let ahead = match func.dfg.value_def(v) {
            ValueDef::Result(inst, _) if !self.flow.is_outside(func, self.lp, v) => {
                self.instruction(func, inst)
            }
            _ => v,
        };
        self.known.insert(v, ahead);
        ahead
    }

    fn instruction(&mut self, func: &mut Function, inst: Inst) -> Value {
        let args: Vec<Value> = func.dfg.inst_values(inst).collect();
        let args: HashMap<Value, Value> = args
            .into_iter()
            .map(|arg| (arg, self.value(func, arg)))
            .collect();
        let data = func.dfg.insts[inst];
        let ty = func.dfg.ctrl_typevar(inst);
        let copy = func.dfg.make_inst(data);
        func.dfg.make_inst_results(copy, ty);
        func.dfg
            .map_inst_values(copy, |v| args.get(&v).copied().unwrap_or(v));
        func.srclocs[copy] = func.srclocs[inst];
        func.layout.insert_inst(copy, self.jump);
        func.dfg.first_result(copy)
    }

    /// The accesses with their lengths ahead of the loop, each of them once.
    fn accesses(&mut self, func: &mut Function, accesses: &[Access]) -> Vec<Access> {
        let mut ahead: Vec<Access> = Vec::with_capacity(accesses.len());
        for &(offset, length) in accesses {
            let access = (offset, self.value(func, length));
            if !ahead.contains(&access) {
                ahead.push(access);
            }
        }
        ahead
    }

    fn end(&mut self, func: &mut Function, end: End) -> End {
        match end {
            End::Invariant(v) => End::Invariant(self.value(func, v)),
            End::Const(_) | End::Outer(_) => end,
        }
    }
}

/// A test that is worked out one condition at a time.
struct Test<'a, 'f> {
    cur: &'a mut FuncCursor<'f>,
    holds: Option<Value>,
}

impl Test<'_, '_> {
    fn and(&mut self, cond: Value) {
        self.holds = Some(match self.holds {
            Some(holds) => self.cur.ins().band(holds, cond),
            None => cond,
        });
    }

    /// The whole test. One without a condition holds.
    fn holds(self) -> Value {
        self.holds
            .unwrap_or_else(|| self.cur.ins().iconst(types::I8, 1))
    }

    /// `v + offset`, and a flag for whether that fits a word.
    fn plus(&mut self, v: Value, offset: i64) -> (Value, Value) {
        let offset = self.cur.ins().iconst(types::I64, offset);
        let (sum, wraps) = self.cur.ins().sadd_overflow(v, offset);
        (sum, self.cur.ins().icmp_imm(IntCC::Equal, wraps, 0))
    }

    /// Every access of a counter that starts at `first` is past the start of its list.
    fn starts_inside(&mut self, first: Value, accesses: &[Access]) {
        let mut offsets: Vec<i64> = Vec::new();
        for &(offset, _) in accesses {
            if offsets.contains(&offset) {
                continue;
            }
            offsets.push(offset);
            let at_least_0 = IntCC::SignedGreaterThanOrEqual;
            let inside = if offset == 0 {
                self.cur.ins().icmp_imm(at_least_0, first, 0)
            } else {
                let (at, fits) = self.plus(first, offset);
                let inside = self.cur.ins().icmp_imm(at_least_0, at, 0);
                self.cur.ins().band(fits, inside)
            };
            self.and(inside);
        }
    }

    /// Every access of a counter that ends at `last` is ahead of the end of its list.
    fn ends_inside(&mut self, last: Value, accesses: &[Access]) {
        for &(offset, length) in accesses {
            let inside = if offset == 0 {
                self.cur.ins().icmp(IntCC::UnsignedLessThan, last, length)
            } else {
                let (at, fits) = self.plus(last, offset);
                let inside = self.cur.ins().icmp(IntCC::UnsignedLessThan, at, length);
                self.cur.ins().band(fits, inside)
            };
            self.and(inside);
        }
    }

    /// The value of an inner loop's end while the outer counter is `outer`.
    fn end(&mut self, end: End, outer: Value) -> Value {
        match end {
            End::Const(k) => self.cur.ins().iconst(types::I64, k),
            End::Invariant(v) => v,
            End::Outer(0) => outer,
            End::Outer(offset) => {
                let (sum, fits) = self.plus(outer, offset);
                self.and(fits);
                sum
            }
        }
    }

    /// The largest value an inner loop's counter has while the outer one is `outer`.
    fn last(&mut self, inner: &InnerLoop, outer: Value) -> Value {
        if let End::Const(bound) = inner.bound {
            let last = if inner.inclusive { bound } else { bound - 1 };
            return self.cur.ins().iconst(types::I64, last);
        }
        let bound = self.end(inner.bound, outer);
        let (cc, limit) = if inner.inclusive {
            (IntCC::SignedLessThan, i64::MAX)
        } else {
            (IntCC::SignedGreaterThan, i64::MIN)
        };
        let fits = self.cur.ins().icmp_imm(cc, bound, limit);
        self.and(fits);
        if inner.inclusive {
            bound
        } else {
            self.cur.ins().iadd_imm(bound, -1)
        }
    }
}

/// Where the counter of an inner loop starts or stops.
#[derive(Clone, Copy)]
enum End {
    Const(i64),
    /// A value that the outer loop does not change.
    Invariant(Value),
    /// The outer loop's counter plus an offset.
    Outer(i64),
}

/// A loop inside the one to copy, with accesses that the same test can cover.
struct InnerLoop {
    start: End,
    bound: End,
    inclusive: bool,
    accesses: Vec<Access>,
}

impl InnerLoop {
    /// Whether it runs the same way for every value of the outer counter.
    fn is_fixed(&self) -> bool {
        !matches!(self.start, End::Outer(_)) && !matches!(self.bound, End::Outer(_))
    }

    fn find(
        func: &Function,
        flow: Flow<'_>,
        outer: Loop,
        counter: &Counter,
        inner: Loop,
        copies: &HashMap<Value, Value>,
    ) -> Option<(Self, Counter)> {
        let entry = Entry::find(func, flow, inner)?;
        if !entry.is_jump()
            || !flow.loops.is_in_loop(entry.block, outer)
            || !flow.dominates(func, counter.body, entry.block)
        {
            return None;
        }
        let own = Counter::find(func, flow, inner, copies)?;
        let end = |v: Value| {
            let v = resolve_copy(func, copies, v);
            if let Some(k) = const_i64(func, copies, v) {
                Some(End::Const(k))
            } else if let Some(offset) = match_affine_iv(func, copies, v, counter.value) {
                Some(End::Outer(offset))
            } else {
                is_invariant(func, flow, outer, copies, v, 0).then_some(End::Invariant(v))
            }
        };
        let (start, bound, inclusive) =
            (end(entry.args[own.index])?, end(own.bound)?, own.inclusive);
        let past_the_end = if inclusive { i64::MAX } else { i64::MIN };
        if matches!(bound, End::Const(k) if k == past_the_end) {
            return None;
        }
        Some((
            InnerLoop {
                start,
                bound,
                inclusive,
                accesses: Vec::new(),
            },
            own,
        ))
    }
}

/// Find the bounds checks that every pass of a loop makes at its counter plus an
/// offset, against a length that `outer` does not change. Answers the blocks that end
/// in one, with whether the check passes when its condition is true, and what they
/// access. `None` if there are none, or too many to test for.
fn bounds_checks(
    func: &Function,
    flow: Flow<'_>,
    outer: Loop,
    (lp, counter): (Loop, &Counter),
    blocks: &[Block],
    copies: &HashMap<Value, Value>,
) -> Option<(HashMap<Block, bool>, Vec<Access>)> {
    let mut checks: HashMap<Block, bool> = HashMap::new();
    let mut accesses: Vec<Access> = Vec::new();
    for &block in blocks {
        if !flow.loops.is_in_loop(block, lp) || !flow.dominates(func, counter.body, block) {
            continue;
        }
        let Some(InstructionData::Brif {
            arg: cond,
            blocks: arms,
            ..
        }) = func
            .layout
            .last_inst(block)
            .map(|last| func.dfg.insts[last])
        else {
            continue;
        };
        let Some((cc, lhs, rhs)) = decode_bool_cmp(func, copies, cond, true) else {
            continue;
        };
        let (passes_if_true, index, length) = match cc {
            IntCC::UnsignedLessThan => (true, lhs, rhs),
            IntCC::UnsignedGreaterThanOrEqual => (false, lhs, rhs),
            IntCC::UnsignedGreaterThan => (true, rhs, lhs),
            IntCC::UnsignedLessThanOrEqual => (false, rhs, lhs),
            _ => continue,
        };
        let inside = arms[usize::from(!passes_if_true)].block(&func.dfg.value_lists);
        if inside == block || !flow.loops.is_in_loop(inside, lp) {
            continue;
        }
        let Some(offset) = match_affine_iv(func, copies, index, counter.value) else {
            continue;
        };
        if func.dfg.value_type(length) != types::I64
            || !is_invariant(func, flow, outer, copies, length, 0)
        {
            continue;
        }
        if !accesses.contains(&(offset, length)) {
            if accesses.len() >= MAX_GUARDS {
                return None;
            }
            accesses.push((offset, length));
        }
        checks.insert(block, passes_if_true);
    }
    (!checks.is_empty()).then_some((checks, accesses))
}

/// A loop whose copy can go without bounds checks.
struct Plan {
    entry: Entry,
    counter: Counter,
    copies: HashMap<Value, Value>,
    accesses: Vec<Access>,
    inner: Vec<InnerLoop>,
    /// The checks, all of which pass in the copy.
    dropped: Dropped,
    /// The blocks that the copy can still get to.
    blocks: Vec<Block>,
    escapes: Escapes,
}

impl Plan {
    /// `inner` are the loops right inside `lp`.
    fn find(
        func: &Function,
        flow: Flow<'_>,
        lp: Loop,
        blocks: &[Block],
        inner: &[Loop],
        copies_in_function: &HashMap<Value, Value>,
    ) -> Option<Self> {
        let entry = Entry::find(func, flow, lp)?;
        let copies = flow.copies(func, blocks, copies_in_function);
        let counter = Counter::find(func, flow, lp, &copies)?;
        if !is_invariant(func, flow, lp, &copies, counter.bound, 0) {
            return None;
        }
        // an outer loop without a check of its own is left alone: the test for the
        // inner loop can move out of it, which needs no copy of both
        let (mut checks, accesses) =
            bounds_checks(func, flow, lp, (lp, &counter), blocks, &copies)?;
        let own_checks = checks.len();
        let mut inner_loops: Vec<InnerLoop> = Vec::new();
        for &inner in inner {
            let Some((mut found, own)) = InnerLoop::find(func, flow, lp, &counter, inner, &copies)
            else {
                continue;
            };
            let left: Vec<Block> = blocks
                .iter()
                .copied()
                .filter(|block| !checks.contains_key(block))
                .collect();
            if let Some((more, accesses)) =
                bounds_checks(func, flow, lp, (inner, &own), &left, &copies)
            {
                checks.extend(more);
                found.accesses = accesses;
                inner_loops.push(found);
            }
        }
        // a copy of both loops is twice the code, and more values to keep in
        // registers. one check in the outer loop is not worth that if the test for
        // each inner loop could move out of the outer one by itself
        if !inner.is_empty() && own_checks < 2 && inner_loops.iter().all(InnerLoop::is_fixed) {
            return None;
        }

        let dropped = Dropped {
            branches: checks,
            ..Dropped::default()
        };
        let copied = reachable(func, counter.header, blocks, &dropped);
        if !is_worth_a_copy(
            func,
            blocks,
            &copied,
            dropped.branches.len(),
            !inner.is_empty(),
        ) {
            return None;
        }
        let escapes = Escapes::find(func, flow, blocks, &copied)?;
        Some(Plan {
            entry,
            counter,
            copies,
            accesses,
            inner: inner_loops,
            dropped,
            blocks: copied,
            escapes,
        })
    }

    /// Copy the loop, and choose between the two with a test ahead of it. As much of
    /// the test as possible goes ahead of the loops around this one too.
    fn carry_out(self, func: &mut Function, flow: Flow<'_>, lp: Loop) {
        self.escapes.pass_on(func, flow.cfg);
        let header = self.counter.header;
        let (ahead, jump) = self.entry.split(func, header);

        let mut values = Ahead {
            flow,
            lp,
            copies: &self.copies,
            jump,
            known: HashMap::new(),
        };
        let bound = values.value(func, self.counter.bound);
        let accesses = values.accesses(func, &self.accesses);
        let mut inner: Vec<InnerLoop> = Vec::with_capacity(self.inner.len());
        for each in &self.inner {
            inner.push(InnerLoop {
                start: values.end(func, each.start),
                bound: values.end(func, each.bound),
                inclusive: each.inclusive,
                accesses: values.accesses(func, &each.accesses),
            });
        }
        let copy = copy_blocks(func, &self.blocks, header, ahead, &self.dropped);

        // the test has two parts, as the start of a loop often changes with the loop
        // around it, and the lists and the bound do not
        let start = self.entry.args[self.counter.index];
        let known_start = const_i64(func, &self.copies, start);
        let mut upper_reads = vec![bound];
        upper_reads.extend(accesses.iter().map(|&(_, length)| length));
        let mut lower_reads = vec![bound];
        lower_reads.extend(known_start.is_none().then_some(start));
        for each in &inner {
            upper_reads.extend(each.accesses.iter().map(|&(_, length)| length));
            if let End::Invariant(v) = each.bound {
                upper_reads.push(v);
            }
            if let End::Invariant(v) = each.start {
                if each.is_fixed() {
                    &mut upper_reads
                } else {
                    &mut lower_reads
                }
                .push(v);
            }
        }
        let place = |func: &Function, reads: &[Value]| {
            let block = outermost_place(func, flow, lp, self.entry.block, ahead, reads);
            let last = func.layout.last_inst(block);
            let before = if block == self.entry.block {
                jump
            } else {
                last.unwrap_or(jump)
            };
            (block, before)
        };
        let (upper_block, upper_at) = place(func, &upper_reads);
        let (lower_block, lower_at) = place(func, &lower_reads);
        let line = func.srclocs[jump].expand(func.params.base_srcloc());

        let mut cur = FuncCursor::new(func).at_inst(upper_at);
        cur.set_srcloc(line);
        let mut test = Test {
            cur: &mut cur,
            holds: None,
        };
        let last = if self.counter.inclusive {
            let fits = test
                .cur
                .ins()
                .icmp_imm(IntCC::SignedLessThan, bound, i64::MAX);
            test.and(fits);
            bound
        } else {
            test.cur.ins().iadd_imm(bound, -1)
        };
        test.ends_inside(last, &accesses);
        for each in &inner {
            let holds = upper_test(&mut test, each, last);
            test.and(holds);
        }
        let upper = test.holds();

        let mut cur = FuncCursor::new(func).at_inst(lower_at);
        cur.set_srcloc(line);
        let start = match known_start {
            Some(k) if lower_block != self.entry.block => cur.ins().iconst(types::I64, k),
            _ => start,
        };
        let below = if self.counter.inclusive {
            IntCC::SignedLessThanOrEqual
        } else {
            IntCC::SignedLessThan
        };
        let enters = cur.ins().icmp(below, start, bound);
        let mut test = Test {
            cur: &mut cur,
            holds: Some(enters),
        };
        test.starts_inside(start, &accesses);
        for each in inner.iter().filter(|each| !each.is_fixed()) {
            let first = test.end(each.start, start);
            if matches!(each.bound, End::Outer(_)) {
                test.end(each.bound, start);
            }
            test.starts_inside(first, &each.accesses);
        }
        let lower = test.holds();

        // the parts are joined at the first place where both are known
        let both_at = if flow.dominates(func, upper_block, lower_block) {
            lower_at
        } else {
            upper_at
        };
        let mut cur = FuncCursor::new(func).at_inst(both_at);
        cur.set_srcloc(line);
        let holds = cur.ins().band(lower, upper);
        let args = self.entry.block_args();
        let mut cur = FuncCursor::new(func).at_inst(jump);
        cur.set_srcloc(line);
        cur.ins().brif(holds, copy, &args, header, &args);
        func.layout.remove_inst(jump);
        stack_slot_elim::merge_single_pred_jumps(func);
    }
}

/// Whether an inner loop stays inside its lists, as far as the largest value of the
/// outer counter, `outer`, decides that.
fn upper_test(test: &mut Test<'_, '_>, inner: &InnerLoop, outer: Value) -> Value {
    let mut own = Test {
        cur: &mut *test.cur,
        holds: None,
    };
    if matches!(inner.start, End::Outer(_)) {
        own.end(inner.start, outer);
    }
    let last = own.last(inner, outer);
    own.ends_inside(last, &inner.accesses);
    if !inner.is_fixed() {
        return own.holds();
    }
    // a loop that runs the same way each time can also be one that never runs
    let (first, bound) = (own.end(inner.start, outer), own.end(inner.bound, outer));
    own.starts_inside(first, &inner.accesses);
    let past = if inner.inclusive {
        IntCC::SignedGreaterThan
    } else {
        IntCC::SignedGreaterThanOrEqual
    };
    let is_empty = own.cur.ins().icmp(past, first, bound);
    let inside = own.holds();
    test.cur.ins().bor(is_empty, inside)
}

/// The blocks of a loop that its copy can get to, from the header on.
fn reachable(func: &Function, header: Block, blocks: &[Block], dropped: &Dropped) -> Vec<Block> {
    let mut left: HashSet<Block> = blocks.iter().copied().filter(|&b| b != header).collect();
    let mut found = vec![header];
    let mut next = 0;
    while next < found.len() {
        for block in dropped.successors(func, found[next]) {
            if left.remove(&block) {
                found.push(block);
            }
        }
        next += 1;
    }
    found
}

/// Whether the checks that a copy drops make up for the code it adds.
fn is_worth_a_copy(
    func: &Function,
    blocks: &[Block],
    copied: &[Block],
    checks: usize,
    has_inner: bool,
) -> bool {
    if !has_inner {
        return checks * MAX_BLOCKS_PER_CHECK >= blocks.len();
    }
    // each check takes its compare, its branch and a block with it
    let insts: usize = copied
        .iter()
        .map(|&block| func.layout.block_insts(block).count())
        .sum();
    let blocks = copied.len().saturating_sub(checks);
    blocks <= MAX_LOOP_BLOCKS
        && insts.saturating_sub(checks * 2) <= MAX_LOOP_INSTS
        && checks * MAX_BLOCKS_PER_CHECK >= blocks
}

/// The block farthest out that comes ahead of `lp` and has all of `reads`: the entry
/// of `lp`, or the one of a loop around it.
fn outermost_place(
    func: &Function,
    flow: Flow<'_>,
    lp: Loop,
    entry: Block,
    ahead: Block,
    reads: &[Value],
) -> Block {
    let mut best = entry;
    let mut around = flow.loops.loop_parent(lp);
    while let Some(outer) = around {
        let Some(place) = single_entry_block(func, flow.cfg, flow.loops, outer) else {
            break;
        };
        let has = |&v: &Value| {
            value_def_block(func, v).is_some_and(|block| {
                (ahead == entry || block != ahead) && flow.dominates(func, block, place)
            })
        };
        if !flow.dominates(func, place, entry) || !reads.iter().all(has) {
            break;
        }
        best = place;
        around = flow.loops.loop_parent(outer);
    }
    best
}

/// Whether a loop is small enough to inspect for versioning.
fn worth_versioning(func: &Function, blocks: &[Block], nested: bool) -> bool {
    let (max_blocks, max_insts) = if nested {
        (MAX_NESTED_LOOP_BLOCKS, MAX_NESTED_LOOP_INSTS)
    } else {
        (MAX_LOOP_BLOCKS, MAX_LOOP_INSTS)
    };
    blocks.len() <= max_blocks
        && blocks
            .iter()
            .map(|&b| func.layout.block_insts(b).count())
            .sum::<usize>()
            <= max_insts
}

/// Eliminate bounds checks inside small counted loops (innermost loops, and
/// outer counted loops whose direct children are innermost) by versioning each
/// eligible loop behind a sound, outer-hoisted preheader range guard.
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

        // Map each loop to its direct child loops.
        let mut children_of: HashMap<Loop, Vec<Loop>> = HashMap::new();
        for lp in loops.loops() {
            if let Some(parent) = loops.loop_parent(lp) {
                children_of.entry(parent).or_default().push(lp);
            }
        }
        for kids in children_of.values_mut() {
            kids.sort_by_key(|&c| loops.loop_header(c));
        }

        // Eligible loops: (1) outer loops whose direct children are all
        // innermost (tried first so outer+inner can share one guard and drop
        // all cold calls from both), then (2) innermost loops.
        let mut outer_candidates: Vec<Loop> = Vec::new();
        let mut inner_candidates: Vec<Loop> = Vec::new();
        for lp in loops.loops() {
            match children_of.get(&lp) {
                None => inner_candidates.push(lp),
                Some(kids) if kids.iter().all(|k| !children_of.contains_key(k)) => {
                    outer_candidates.push(lp);
                }
                Some(_) => {}
            }
        }
        outer_candidates.sort_by_key(|&lp| loops.loop_header(lp));
        inner_candidates.sort_by_key(|&lp| loops.loop_header(lp));
        let candidates: Vec<Loop> = outer_candidates
            .into_iter()
            .chain(inner_candidates)
            .collect();

        let mut did_one = false;
        for lp in candidates {
            let header = loops.loop_header(lp);
            if !attempted_headers.insert(header) {
                continue;
            }
            let direct_children: &[Loop] = children_of.get(&lp).map(Vec::as_slice).unwrap_or(&[]);
            let blocks: Vec<Block> = rpo
                .iter()
                .copied()
                .filter(|&b| loops.is_in_loop(b, lp))
                .collect();
            if !worth_versioning(func, &blocks, !direct_children.is_empty()) {
                continue;
            }
            if safe_releases.is_none() && blocks.iter().any(|&b| releases_something(func, b, calls))
            {
                safe_releases = Some(safe_releases_in(func, &cfg, &rpo, calls, &trivial_copies));
            }
            let harmless = safe_releases.as_ref().unwrap_or(&none);
            if blocks.iter().any(|&b| calls_out(func, b, calls, harmless)) {
                continue;
            }
            let flow = Flow {
                cfg: &cfg,
                domtree: &domtree,
                loops: &loops,
            };
            if let Some(plan) =
                Plan::find(func, flow, lp, &blocks, direct_children, &trivial_copies)
            {
                plan.carry_out(func, flow, lp);
                // Do not wastefully version the cold slow copy's child loops.
                for &child in direct_children {
                    attempted_headers.insert(loops.loop_header(child));
                }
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
    use cranelift::codegen::ir::{BlockArg, Opcode};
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
        let oob2 = b
            .ins()
            .icmp(IntCC::UnsignedGreaterThanOrEqual, jm1, lim_bytes);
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
        b.ins().jump(
            header,
            &[BlockArg::Value(j_next), BlockArg::Value(next_acc)],
        );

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
        b.ins().brif(cond, body, &[], exit, &[BlockArg::Value(acc)]);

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
        b.ins().jump(
            header,
            &[BlockArg::Value(j_next), BlockArg::Value(next_acc)],
        );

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
        b.ins().jump(
            header,
            &[BlockArg::Value(j_next), BlockArg::Value(next_acc)],
        );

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
        b.ins().jump(
            header,
            &[BlockArg::Value(j_next), BlockArg::Value(next_acc)],
        );

        b.switch_to_block(exit);
        b.ins().return_(&[acc]);
        b.seal_all_blocks();
        b.finalize();

        let calls = empty_calls();
        assert!(!eliminate_counted_loop_bounds_checks(&mut func, &calls));
        verify(&func);
    }

    #[test]
    fn versions_nested_outer_and_inner_loops_behind_one_guard() {
        // `for i in 0..n:` (reads arr[i])
        //   `for j in (i+1)..n:` (reads arr[j])
        // Both loops' bounds checks should disappear from the fast copy behind
        // one preheader guard on the outer loop.
        let mut func = Function::new();
        // params: (n, lim, ptr) -> sum
        for _ in 0..3 {
            func.signature.params.push(AbiParam::new(types::I64));
        }
        func.signature.returns.push(AbiParam::new(types::I64));

        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let entry = b.create_block();
        let outer_hdr = b.create_block();
        let outer_body = b.create_block();
        let outer_read = b.create_block();
        let outer_slow = b.create_block();
        let outer_done = b.create_block();
        let inner_hdr = b.create_block();
        let inner_body = b.create_block();
        let inner_read = b.create_block();
        let inner_slow = b.create_block();
        let inner_done = b.create_block();
        let outer_latch = b.create_block();
        let exit = b.create_block();
        b.set_cold_block(outer_slow);
        b.set_cold_block(inner_slow);

        b.append_block_params_for_function_params(entry);
        b.append_block_param(outer_hdr, types::I64); // i
        b.append_block_param(outer_hdr, types::I64); // acc
        b.append_block_param(outer_done, types::I64); // ai
        b.append_block_param(inner_hdr, types::I64); // j
        b.append_block_param(inner_hdr, types::I64); // acc2
        b.append_block_param(inner_done, types::I64); // aj
        b.append_block_param(outer_latch, types::I64); // acc_after
        b.append_block_param(exit, types::I64);

        b.switch_to_block(entry);
        let n = b.block_params(entry)[0];
        let lim = b.block_params(entry)[1];
        let ptr = b.block_params(entry)[2];
        let zero = b.ins().iconst(types::I64, 0);
        b.ins()
            .jump(outer_hdr, &[BlockArg::Value(zero), BlockArg::Value(zero)]);

        b.switch_to_block(outer_hdr);
        let i = b.block_params(outer_hdr)[0];
        let acc = b.block_params(outer_hdr)[1];
        let oc = b.ins().icmp(IntCC::SignedLessThan, i, n);
        b.ins()
            .brif(oc, outer_body, &[], exit, &[BlockArg::Value(acc)]);

        b.switch_to_block(outer_body);
        let oib = b.ins().icmp(IntCC::UnsignedLessThan, i, lim);
        b.ins().brif(oib, outer_read, &[], outer_slow, &[]);

        b.switch_to_block(outer_read);
        let ooff = b.ins().ishl_imm(i, 3);
        let oaddr = b.ins().iadd(ptr, ooff);
        let ov = b.ins().load(types::I64, MemFlags::new(), oaddr, 0);
        b.ins().jump(outer_done, &[BlockArg::Value(ov)]);

        b.switch_to_block(outer_slow);
        let oz = b.ins().iconst(types::I64, 0);
        b.ins().jump(outer_done, &[BlockArg::Value(oz)]);

        b.switch_to_block(outer_done);
        let ai = b.block_params(outer_done)[0];
        let j_start = b.ins().iadd_imm(i, 1);
        b.ins()
            .jump(inner_hdr, &[BlockArg::Value(j_start), BlockArg::Value(acc)]);

        b.switch_to_block(inner_hdr);
        let j = b.block_params(inner_hdr)[0];
        let acc2 = b.block_params(inner_hdr)[1];
        let ic = b.ins().icmp(IntCC::SignedLessThan, j, n);
        b.ins()
            .brif(ic, inner_body, &[], outer_latch, &[BlockArg::Value(acc2)]);

        b.switch_to_block(inner_body);
        let iib = b.ins().icmp(IntCC::UnsignedLessThan, j, lim);
        b.ins().brif(iib, inner_read, &[], inner_slow, &[]);

        b.switch_to_block(inner_read);
        let ioff = b.ins().ishl_imm(j, 3);
        let iaddr = b.ins().iadd(ptr, ioff);
        let iv = b.ins().load(types::I64, MemFlags::new(), iaddr, 0);
        b.ins().jump(inner_done, &[BlockArg::Value(iv)]);

        b.switch_to_block(inner_slow);
        let iz = b.ins().iconst(types::I64, 0);
        b.ins().jump(inner_done, &[BlockArg::Value(iz)]);

        b.switch_to_block(inner_done);
        let aj = b.block_params(inner_done)[0];
        let prod = b.ins().iadd(ai, aj);
        let next_acc2 = b.ins().iadd(acc2, prod);
        let j_next = b.ins().iadd_imm(j, 1);
        b.ins().jump(
            inner_hdr,
            &[BlockArg::Value(j_next), BlockArg::Value(next_acc2)],
        );

        b.switch_to_block(outer_latch);
        let acc_after = b.block_params(outer_latch)[0];
        let i_next = b.ins().iadd_imm(i, 1);
        b.ins().jump(
            outer_hdr,
            &[BlockArg::Value(i_next), BlockArg::Value(acc_after)],
        );

        b.switch_to_block(exit);
        let rv = b.block_params(exit)[0];
        b.ins().return_(&[rv]);
        b.seal_all_blocks();
        b.finalize();

        let calls = empty_calls();
        assert!(eliminate_counted_loop_bounds_checks(&mut func, &calls));
        verify(&func);

        let clif = format!("{}", func.display());
        // Entry should branch directly to the fast outer loop and the fast inner
        // loop body should have no bounds-check branch (no cold block).
        let cfg = ControlFlowGraph::with_function(&func);
        let dom = DominatorTree::with_function(&func, &cfg);
        let mut loops = LoopAnalysis::new();
        loops.compute(&func, &cfg, &dom);
        let fast_inner_exists = loops.loops().any(|lp| {
            loops.loop_parent(lp).is_some()
                && func
                    .layout
                    .blocks()
                    .filter(|&blk| loops.is_in_loop(blk, lp))
                    .all(|blk| !func.layout.is_cold(blk))
        });
        assert!(
            fast_inner_exists,
            "expected a cold-block-free fast inner loop inside the fast outer loop:\n{clif}"
        );
    }

    #[test]
    fn splits_brif_entry_edge_and_hoists_hi_guard_out_of_enclosing_loop() {
        // Outer loop `for s in 0..steps` enters inner loop `for j in 0..n`
        // directly from `outer_hdr`'s `brif` (no separate preheader block).
        // The pass must split the `brif` edge and hoist the start-independent
        // guard (`n - 1 <u lim`) into `entry`, outside `outer_hdr`.
        let mut func = Function::new();
        // params: (steps, n, lim, ptr) -> sum
        for _ in 0..4 {
            func.signature.params.push(AbiParam::new(types::I64));
        }
        func.signature.returns.push(AbiParam::new(types::I64));

        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let entry = b.create_block();
        let outer_hdr = b.create_block();
        let inner_hdr = b.create_block();
        let inner_body = b.create_block();
        let inner_read = b.create_block();
        let inner_slow = b.create_block();
        let inner_done = b.create_block();
        let outer_latch = b.create_block();
        let exit = b.create_block();
        b.set_cold_block(inner_slow);

        b.append_block_params_for_function_params(entry);
        b.append_block_param(outer_hdr, types::I64); // s
        b.append_block_param(outer_hdr, types::I64); // acc
        b.append_block_param(inner_hdr, types::I64); // j
        b.append_block_param(inner_hdr, types::I64); // acc2
        b.append_block_param(inner_done, types::I64); // v
        b.append_block_param(outer_latch, types::I64); // acc_after
        b.append_block_param(exit, types::I64);

        b.switch_to_block(entry);
        let steps = b.block_params(entry)[0];
        let n = b.block_params(entry)[1];
        let lim = b.block_params(entry)[2];
        let ptr = b.block_params(entry)[3];
        let zero = b.ins().iconst(types::I64, 0);
        b.ins()
            .jump(outer_hdr, &[BlockArg::Value(zero), BlockArg::Value(zero)]);

        b.switch_to_block(outer_hdr);
        let s = b.block_params(outer_hdr)[0];
        let acc = b.block_params(outer_hdr)[1];
        let oc = b.ins().icmp(IntCC::SignedLessThan, s, steps);
        // Enter `inner_hdr` directly via `brif`.
        b.ins().brif(
            oc,
            inner_hdr,
            &[BlockArg::Value(zero), BlockArg::Value(acc)],
            exit,
            &[BlockArg::Value(acc)],
        );

        b.switch_to_block(inner_hdr);
        let j = b.block_params(inner_hdr)[0];
        let acc2 = b.block_params(inner_hdr)[1];
        let ic = b.ins().icmp(IntCC::SignedLessThan, j, n);
        b.ins()
            .brif(ic, inner_body, &[], outer_latch, &[BlockArg::Value(acc2)]);

        b.switch_to_block(inner_body);
        let iib = b.ins().icmp(IntCC::UnsignedLessThan, j, lim);
        b.ins().brif(iib, inner_read, &[], inner_slow, &[]);

        b.switch_to_block(inner_read);
        let off = b.ins().ishl_imm(j, 3);
        let addr = b.ins().iadd(ptr, off);
        let v = b.ins().load(types::I64, MemFlags::new(), addr, 0);
        b.ins().jump(inner_done, &[BlockArg::Value(v)]);

        b.switch_to_block(inner_slow);
        let z = b.ins().iconst(types::I64, 0);
        b.ins().jump(inner_done, &[BlockArg::Value(z)]);

        b.switch_to_block(inner_done);
        let u = b.block_params(inner_done)[0];
        let next_acc2 = b.ins().iadd(acc2, u);
        let j_next = b.ins().iadd_imm(j, 1);
        b.ins().jump(
            inner_hdr,
            &[BlockArg::Value(j_next), BlockArg::Value(next_acc2)],
        );

        b.switch_to_block(outer_latch);
        let acc_after = b.block_params(outer_latch)[0];
        let s_next = b.ins().iadd_imm(s, 1);
        b.ins().jump(
            outer_hdr,
            &[BlockArg::Value(s_next), BlockArg::Value(acc_after)],
        );

        b.switch_to_block(exit);
        let rv = b.block_params(exit)[0];
        b.ins().return_(&[rv]);
        b.seal_all_blocks();
        b.finalize();

        let calls = empty_calls();
        assert!(eliminate_counted_loop_bounds_checks(&mut func, &calls));
        verify(&func);

        let clif = format!("{}", func.display());
        // The `ult` upper-bound check (`n - 1 <u lim`) must have been hoisted
        // all the way into `entry` (before the `steps` loop).
        let entry_has_ult = func.layout.block_insts(entry).any(|i| {
            matches!(
                func.dfg.insts[i],
                InstructionData::IntCompare {
                    cond: IntCC::UnsignedLessThan,
                    ..
                }
            )
        });
        assert!(
            entry_has_ult,
            "expected upper-bound `ult` guard hoisted into entry block:\n{clif}"
        );
    }

    #[test]
    fn skips_outer_clone_for_single_outer_check_with_invariant_child() {
        // Outer loop has 1 bounds check (`a[i]`) and an inner loop `for j in 0..n`
        // whose bounds do not depend on `i`. Nested versioning should decline to
        // double the outer+inner nest so inner-only BCE versions the inner loop
        // cleanly and hoists its guard into `entry`.
        let mut func = Function::new();
        for _ in 0..5 {
            func.signature.params.push(AbiParam::new(types::I64));
        }
        func.signature.returns.push(AbiParam::new(types::I64));

        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let entry = b.create_block();
        let outer_hdr = b.create_block();
        let outer_body = b.create_block();
        let outer_read = b.create_block();
        let outer_slow = b.create_block();
        let inner_pre = b.create_block();
        let inner_hdr = b.create_block();
        let inner_body = b.create_block();
        let inner_read = b.create_block();
        let inner_slow = b.create_block();
        let inner_done = b.create_block();
        let outer_latch = b.create_block();
        let exit = b.create_block();
        b.set_cold_block(outer_slow);
        b.set_cold_block(inner_slow);

        b.append_block_params_for_function_params(entry);
        b.append_block_param(outer_hdr, types::I64);
        b.append_block_param(outer_hdr, types::I64);
        b.append_block_param(inner_pre, types::I64);
        b.append_block_param(inner_hdr, types::I64);
        b.append_block_param(inner_hdr, types::I64);
        b.append_block_param(inner_done, types::I64);
        b.append_block_param(outer_latch, types::I64);
        b.append_block_param(exit, types::I64);

        b.switch_to_block(entry);
        let m = b.block_params(entry)[0];
        let n = b.block_params(entry)[1];
        let lim_a = b.block_params(entry)[2];
        let lim_b = b.block_params(entry)[3];
        let ptr = b.block_params(entry)[4];
        let zero = b.ins().iconst(types::I64, 0);
        b.ins()
            .jump(outer_hdr, &[BlockArg::Value(zero), BlockArg::Value(zero)]);

        b.switch_to_block(outer_hdr);
        let i = b.block_params(outer_hdr)[0];
        let acc = b.block_params(outer_hdr)[1];
        let oc = b.ins().icmp(IntCC::SignedLessThan, i, m);
        b.ins()
            .brif(oc, outer_body, &[], exit, &[BlockArg::Value(acc)]);

        b.switch_to_block(outer_body);
        let oib = b.ins().icmp(IntCC::UnsignedLessThan, i, lim_a);
        b.ins().brif(oib, outer_read, &[], outer_slow, &[]);

        b.switch_to_block(outer_read);
        let off_i = b.ins().ishl_imm(i, 3);
        let addr_i = b.ins().iadd(ptr, off_i);
        let vi = b.ins().load(types::I64, MemFlags::new(), addr_i, 0);
        b.ins().jump(inner_pre, &[BlockArg::Value(vi)]);

        b.switch_to_block(outer_slow);
        let z0 = b.ins().iconst(types::I64, 0);
        b.ins().jump(inner_pre, &[BlockArg::Value(z0)]);

        b.switch_to_block(inner_pre);
        let ai = b.block_params(inner_pre)[0];
        b.ins()
            .jump(inner_hdr, &[BlockArg::Value(zero), BlockArg::Value(acc)]);

        b.switch_to_block(inner_hdr);
        let j = b.block_params(inner_hdr)[0];
        let acc2 = b.block_params(inner_hdr)[1];
        let ic = b.ins().icmp(IntCC::SignedLessThan, j, n);
        b.ins()
            .brif(ic, inner_body, &[], outer_latch, &[BlockArg::Value(acc2)]);

        b.switch_to_block(inner_body);
        let iib = b.ins().icmp(IntCC::UnsignedLessThan, j, lim_b);
        b.ins().brif(iib, inner_read, &[], inner_slow, &[]);

        b.switch_to_block(inner_read);
        let off_j = b.ins().ishl_imm(j, 3);
        let addr_j = b.ins().iadd(ptr, off_j);
        let vj = b.ins().load(types::I64, MemFlags::new(), addr_j, 0);
        b.ins().jump(inner_done, &[BlockArg::Value(vj)]);

        b.switch_to_block(inner_slow);
        let z1 = b.ins().iconst(types::I64, 0);
        b.ins().jump(inner_done, &[BlockArg::Value(z1)]);

        b.switch_to_block(inner_done);
        let u = b.block_params(inner_done)[0];
        let step = b.ins().iadd(ai, u);
        let next_acc2 = b.ins().iadd(acc2, step);
        let j_next = b.ins().iadd_imm(j, 1);
        b.ins().jump(
            inner_hdr,
            &[BlockArg::Value(j_next), BlockArg::Value(next_acc2)],
        );

        b.switch_to_block(outer_latch);
        let acc_after = b.block_params(outer_latch)[0];
        let i_next = b.ins().iadd_imm(i, 1);
        b.ins().jump(
            outer_hdr,
            &[BlockArg::Value(i_next), BlockArg::Value(acc_after)],
        );

        b.switch_to_block(exit);
        let rv = b.block_params(exit)[0];
        b.ins().return_(&[rv]);
        b.seal_all_blocks();
        b.finalize();

        let calls = empty_calls();
        assert!(eliminate_counted_loop_bounds_checks(&mut func, &calls));
        verify(&func);

        let clif = format!("{}", func.display());
        let cfg = ControlFlowGraph::with_function(&func);
        let dom = DominatorTree::with_function(&func, &cfg);
        let mut loops = LoopAnalysis::new();
        loops.compute(&func, &cfg, &dom);
        let outer_loops = loops
            .loops()
            .filter(|&lp| loops.loop_parent(lp).is_none())
            .count();
        let inner_loops = loops
            .loops()
            .filter(|&lp| loops.loop_parent(lp).is_some())
            .count();
        assert_eq!(
            outer_loops, 1,
            "expected outer loop not to be duplicated:\n{clif}"
        );
        assert_eq!(
            inner_loops, 2,
            "expected only the inner loop to be versioned:\n{clif}"
        );
    }

    #[test]
    fn nested_child_bound_outer_plus_guards_start_signed_underflow() {
        // Outer loop: `for i in start..bound` checking `(i + i64::MAX) <u lim`
        // Inner loop: `for j in (i64::MIN + 1)..i.wrapping_sub(10)` checking `(j + i64::MAX) <u lim`
        // For `start = i64::MIN + 5`, `bound = i64::MIN + 15`, `lim = 100`:
        // `max_iv - 10 = i64::MIN + 4` does not overflow, so without checking
        // `sadd_overflow(start, -10)` in step 5b, every other preheader guard
        // passes and the first iteration (`i = i64::MIN + 5`) wraps `i - 10` to
        // `i64::MAX - 4` inside the unchecked fast path.
        let mut func = Function::new();
        // params: (start, bound, lim, ptr) -> sum
        for _ in 0..4 {
            func.signature.params.push(AbiParam::new(types::I64));
        }
        func.signature.returns.push(AbiParam::new(types::I64));

        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let entry = b.create_block();
        let outer_hdr = b.create_block();
        let outer_body = b.create_block();
        let outer_read = b.create_block();
        let outer_slow = b.create_block();
        let outer_done = b.create_block();
        let inner_hdr = b.create_block();
        let inner_body = b.create_block();
        let inner_read = b.create_block();
        let inner_slow = b.create_block();
        let inner_done = b.create_block();
        let outer_latch = b.create_block();
        let exit = b.create_block();
        b.set_cold_block(outer_slow);
        b.set_cold_block(inner_slow);

        b.append_block_params_for_function_params(entry);
        b.append_block_param(outer_hdr, types::I64); // i
        b.append_block_param(outer_hdr, types::I64); // acc
        b.append_block_param(outer_done, types::I64); // ai
        b.append_block_param(inner_hdr, types::I64); // j
        b.append_block_param(inner_hdr, types::I64); // acc2
        b.append_block_param(inner_done, types::I64); // aj
        b.append_block_param(outer_latch, types::I64); // acc_after
        b.append_block_param(exit, types::I64);

        b.switch_to_block(entry);
        let start = b.block_params(entry)[0];
        let bound = b.block_params(entry)[1];
        let lim = b.block_params(entry)[2];
        let ptr = b.block_params(entry)[3];
        let zero = b.ins().iconst(types::I64, 0);
        let max_off = b.ins().iconst(types::I64, i64::MAX);
        let j_start = b.ins().iconst(types::I64, i64::MIN + 1);
        b.ins()
            .jump(outer_hdr, &[BlockArg::Value(start), BlockArg::Value(zero)]);

        b.switch_to_block(outer_hdr);
        let i = b.block_params(outer_hdr)[0];
        let acc = b.block_params(outer_hdr)[1];
        let oc = b.ins().icmp(IntCC::SignedLessThan, i, bound);
        b.ins()
            .brif(oc, outer_body, &[], exit, &[BlockArg::Value(acc)]);

        b.switch_to_block(outer_body);
        let idx_i = b.ins().iadd(i, max_off);
        let oib = b.ins().icmp(IntCC::UnsignedLessThan, idx_i, lim);
        b.ins().brif(oib, outer_read, &[], outer_slow, &[]);

        b.switch_to_block(outer_read);
        let ooff = b.ins().ishl_imm(idx_i, 3);
        let oaddr = b.ins().iadd(ptr, ooff);
        let ov = b.ins().load(types::I64, MemFlags::new(), oaddr, 0);
        b.ins().jump(outer_done, &[BlockArg::Value(ov)]);

        b.switch_to_block(outer_slow);
        let oz = b.ins().iconst(types::I64, 0);
        b.ins().jump(outer_done, &[BlockArg::Value(oz)]);

        b.switch_to_block(outer_done);
        let ai = b.block_params(outer_done)[0];
        let j_bound = b.ins().iadd_imm(i, -10);
        b.ins()
            .jump(inner_hdr, &[BlockArg::Value(j_start), BlockArg::Value(acc)]);

        b.switch_to_block(inner_hdr);
        let j = b.block_params(inner_hdr)[0];
        let acc2 = b.block_params(inner_hdr)[1];
        let ic = b.ins().icmp(IntCC::SignedLessThan, j, j_bound);
        b.ins()
            .brif(ic, inner_body, &[], outer_latch, &[BlockArg::Value(acc2)]);

        b.switch_to_block(inner_body);
        let idx_j = b.ins().iadd(j, max_off);
        let iib = b.ins().icmp(IntCC::UnsignedLessThan, idx_j, lim);
        b.ins().brif(iib, inner_read, &[], inner_slow, &[]);

        b.switch_to_block(inner_read);
        let ioff = b.ins().ishl_imm(idx_j, 3);
        let iaddr = b.ins().iadd(ptr, ioff);
        let iv = b.ins().load(types::I64, MemFlags::new(), iaddr, 0);
        b.ins().jump(inner_done, &[BlockArg::Value(iv)]);

        b.switch_to_block(inner_slow);
        let iz = b.ins().iconst(types::I64, 0);
        b.ins().jump(inner_done, &[BlockArg::Value(iz)]);

        b.switch_to_block(inner_done);
        let aj = b.block_params(inner_done)[0];
        let prod = b.ins().iadd(ai, aj);
        let next_acc2 = b.ins().iadd(acc2, prod);
        let j_next = b.ins().iadd_imm(j, 1);
        b.ins().jump(
            inner_hdr,
            &[BlockArg::Value(j_next), BlockArg::Value(next_acc2)],
        );

        b.switch_to_block(outer_latch);
        let acc_after = b.block_params(outer_latch)[0];
        let i_next = b.ins().iadd_imm(i, 1);
        b.ins().jump(
            outer_hdr,
            &[BlockArg::Value(i_next), BlockArg::Value(acc_after)],
        );

        b.switch_to_block(exit);
        let rv = b.block_params(exit)[0];
        b.ins().return_(&[rv]);
        b.seal_all_blocks();
        b.finalize();

        let calls = empty_calls();
        assert!(eliminate_counted_loop_bounds_checks(&mut func, &calls));
        verify(&func);

        let clif = format!("{}", func.display());
        let no_copies: HashMap<Value, Value> = HashMap::new();
        let has_start_bound_ov_check = func.layout.block_insts(entry).any(|inst| {
            matches!(
                func.dfg.insts[inst],
                InstructionData::Binary {
                    opcode: Opcode::SaddOverflow,
                    args: [a, b_arg],
                } if func.dfg.resolve_aliases(a) == start
                    && const_i64(&func, &no_copies, b_arg) == Some(-10)
            )
        });
        assert!(
            has_start_bound_ov_check,
            "expected `sadd_overflow(start, -10)` preheader guard:\n{clif}"
        );

        let eval_entry_guard = |inputs: [i64; 4]| -> i64 {
            let mut vals: HashMap<Value, i64> = func
                .dfg
                .block_params(entry)
                .iter()
                .copied()
                .zip(inputs)
                .collect();
            let cmp = |cond: IntCC, x: i64, y: i64| -> i64 {
                i64::from(match cond {
                    IntCC::Equal => x == y,
                    IntCC::NotEqual => x != y,
                    IntCC::SignedLessThan => x < y,
                    IntCC::SignedLessThanOrEqual => x <= y,
                    IntCC::SignedGreaterThan => x > y,
                    IntCC::SignedGreaterThanOrEqual => x >= y,
                    IntCC::UnsignedLessThan => (x as u64) < (y as u64),
                    IntCC::UnsignedLessThanOrEqual => (x as u64) <= (y as u64),
                    IntCC::UnsignedGreaterThan => (x as u64) > (y as u64),
                    IntCC::UnsignedGreaterThanOrEqual => (x as u64) >= (y as u64),
                })
            };
            for inst in func.layout.block_insts(entry) {
                match func.dfg.insts[inst] {
                    InstructionData::UnaryImm {
                        opcode: Opcode::Iconst,
                        imm,
                    } => {
                        vals.insert(func.dfg.inst_results(inst)[0], i64::from(imm));
                    }
                    InstructionData::BinaryImm64 {
                        opcode: Opcode::IaddImm,
                        arg,
                        imm,
                    } => {
                        let a = vals[&func.dfg.resolve_aliases(arg)];
                        vals.insert(
                            func.dfg.inst_results(inst)[0],
                            a.wrapping_add(i64::from(imm)),
                        );
                    }
                    InstructionData::Binary {
                        opcode: Opcode::SaddOverflow,
                        args: [a, b_arg],
                    } => {
                        let va = vals[&func.dfg.resolve_aliases(a)];
                        let vb = vals[&func.dfg.resolve_aliases(b_arg)];
                        let (sum, ov) = va.overflowing_add(vb);
                        let res = func.dfg.inst_results(inst);
                        vals.insert(res[0], sum);
                        vals.insert(res[1], i64::from(ov));
                    }
                    InstructionData::Binary {
                        opcode: Opcode::Band,
                        args: [a, b_arg],
                    } => {
                        let va = vals[&func.dfg.resolve_aliases(a)];
                        let vb = vals[&func.dfg.resolve_aliases(b_arg)];
                        vals.insert(func.dfg.inst_results(inst)[0], va & vb);
                    }
                    InstructionData::Binary {
                        opcode: Opcode::Bor,
                        args: [a, b_arg],
                    } => {
                        let va = vals[&func.dfg.resolve_aliases(a)];
                        let vb = vals[&func.dfg.resolve_aliases(b_arg)];
                        vals.insert(func.dfg.inst_results(inst)[0], va | vb);
                    }
                    InstructionData::IntCompareImm {
                        opcode: Opcode::IcmpImm,
                        cond,
                        arg,
                        imm,
                    } => {
                        let va = vals[&func.dfg.resolve_aliases(arg)];
                        vals.insert(
                            func.dfg.inst_results(inst)[0],
                            cmp(cond, va, i64::from(imm)),
                        );
                    }
                    InstructionData::IntCompare {
                        opcode: Opcode::Icmp,
                        cond,
                        args: [a, b_arg],
                    } => {
                        let va = vals[&func.dfg.resolve_aliases(a)];
                        let vb = vals[&func.dfg.resolve_aliases(b_arg)];
                        vals.insert(func.dfg.inst_results(inst)[0], cmp(cond, va, vb));
                    }
                    InstructionData::Brif {
                        opcode: Opcode::Brif,
                        arg,
                        ..
                    } => {
                        return vals[&func.dfg.resolve_aliases(arg)];
                    }
                    other => panic!("unexpected instruction in entry guard: {other:?}\n{clif}"),
                }
            }
            panic!("entry block missing guard brif:\n{clif}");
        };

        // Signed underflow at `start = i64::MIN + 5` (`start - 10` wraps) MUST
        // reject the unchecked fast path.
        assert_eq!(
            eval_entry_guard([i64::MIN + 5, i64::MIN + 15, 100, 0]),
            0,
            "preheader guard must reject signed underflow in child bound:\n{clif}"
        );
        // When `start = i64::MIN + 10`, `start - 10 == i64::MIN` does not
        // overflow and all accesses stay in bounds, so fast path is allowed.
        assert_eq!(
            eval_entry_guard([i64::MIN + 10, i64::MIN + 15, 100, 0]),
            1,
            "preheader guard should allow non-overflowing range:\n{clif}"
        );
    }
}
