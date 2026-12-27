//! Loops that count up by one, and copies of them that leave checks out.
//!
//! `loop_bce` and `loop_overflow` each look for checks in such a loop that one test
//! ahead of it can stand in for. Both then copy the loop without those checks, and
//! enter the copy when the test holds and the loop as it was when it doesn't. This
//! has what they share: finding the counter, and making the copy.

use cranelift::codegen::cursor::{Cursor, FuncCursor};
use cranelift::codegen::dominator_tree::DominatorTree;
use cranelift::codegen::flowgraph::ControlFlowGraph;
use cranelift::codegen::ir::condcodes::{CondCode, IntCC};
use cranelift::codegen::ir::instructions::BlockArg;
use cranelift::codegen::ir::{
    Block, BlockCall, Function, Inst, InstBuilder, InstructionData, Opcode, Type, Value, ValueDef,
    types,
};
use cranelift::codegen::loop_analysis::{Loop, LoopAnalysis};
use std::collections::{HashMap, HashSet};

use super::loop_hoist::{const_i64, loop_copies, resolve_copy};

/// The control flow of a function, from before any of its loops is copied.
#[derive(Clone, Copy)]
pub(super) struct Flow<'a> {
    pub cfg: &'a ControlFlowGraph,
    pub domtree: &'a DominatorTree,
    pub loops: &'a LoopAnalysis,
}

impl Flow<'_> {
    pub fn dominates(&self, func: &Function, a: Block, b: Block) -> bool {
        self.domtree.dominates(a, b, &func.layout)
    }

    /// Whether `v` is defined ahead of `lp`.
    pub fn is_outside(&self, func: &Function, lp: Loop, v: Value) -> bool {
        value_def_block(func, v).is_some_and(|block| !self.loops.is_in_loop(block, lp))
    }

    /// The values that are only another name for one in `blocks`, or in the whole
    /// function, each with the value it stands for.
    pub fn copies(
        &self,
        func: &Function,
        blocks: &[Block],
        in_function: &HashMap<Value, Value>,
    ) -> HashMap<Value, Value> {
        let mut copies = loop_copies(func, self.cfg, self.domtree, blocks);
        for (&copy, &of) in in_function {
            copies.entry(copy).or_insert(of);
        }
        let names = copies.keys();
        names
            .map(|&copy| (copy, resolve_copy(func, &copies, copy)))
            .collect()
    }
}

/// The only way into a loop.
pub(super) struct Entry {
    pub block: Block,
    branch: Inst,
    /// The arm of a `brif` that enters the loop, or `None` for a jump.
    arm: Option<usize>,
    /// What the header's parameters start with.
    pub args: Vec<Value>,
}

impl Entry {
    pub fn find(func: &Function, flow: Flow<'_>, lp: Loop) -> Option<Self> {
        let block = single_entry_block(func, flow.cfg, flow.loops, lp)?;
        let branch = func.layout.last_inst(block)?;
        let header = flow.loops.loop_header(lp);
        let pool = &func.dfg.value_lists;
        let (arm, call) = match func.dfg.insts[branch] {
            InstructionData::Jump { destination, .. } => (None, destination),
            InstructionData::Brif { blocks: arms, .. } => {
                let enters = arms.map(|arm| arm.block(pool) == header);
                if enters[0] == enters[1] {
                    return None;
                }
                let arm = usize::from(enters[1]);
                (Some(arm), arms[arm])
            }
            _ => return None,
        };
        let args = call
            .args(pool)
            .map(|arg| Some(func.dfg.resolve_aliases(arg.as_value()?)));
        let args = args.collect::<Option<Vec<Value>>>()?;
        Some(Entry {
            block,
            branch,
            arm,
            args,
        })
    }

    /// Whether the block does nothing after it but enter the loop.
    pub fn is_jump(&self) -> bool {
        self.arm.is_none()
    }

    /// The arguments of a branch to the header.
    pub fn block_args(&self) -> Vec<BlockArg> {
        self.args.iter().map(|&v| BlockArg::Value(v)).collect()
    }

    /// The block that enters the loop and does nothing else after it, with the jump
    /// that does so. One arm of a `brif` gets a block of its own for that.
    pub fn split(&self, func: &mut Function, header: Block) -> (Block, Inst) {
        let Some(arm) = self.arm else {
            return (self.block, self.branch);
        };
        let ahead = func.dfg.make_block();
        func.layout.insert_block_after(ahead, self.block);
        let call = BlockCall::new(ahead, [], &mut func.dfg.value_lists);
        if let InstructionData::Brif { blocks: arms, .. } = &mut func.dfg.insts[self.branch] {
            arms[arm] = call;
        }
        let place = func.srclocs[self.branch].expand(func.params.base_srcloc());
        let mut cur = FuncCursor::new(func).at_bottom(ahead);
        cur.set_srcloc(place);
        let jump = cur.ins().jump(header, &self.block_args());
        (ahead, jump)
    }
}

/// The counter of a loop that goes on while it is below `bound`.
pub(super) struct Counter {
    pub header: Block,
    /// The first block that only runs for a counter inside the bound.
    pub body: Block,
    pub value: Value,
    /// Its place among the header's parameters.
    pub index: usize,
    pub bound: Value,
    /// Whether the loop also runs with the counter at the bound.
    pub inclusive: bool,
}

impl Counter {
    pub fn find(
        func: &Function,
        flow: Flow<'_>,
        lp: Loop,
        copies: &HashMap<Value, Value>,
    ) -> Option<Self> {
        let header = flow.loops.loop_header(lp);
        let (cond_block, cond, if_true, if_false, stays_if_true) =
            find_loop_exit_brif(func, flow.loops, flow.domtree, lp, header)?;
        let body = if stays_if_true { if_true } else { if_false };
        if body == header || !flow.dominates(func, cond_block, body) {
            return None;
        }
        let (cc, lhs, rhs) = decode_bool_cmp(func, copies, cond, stays_if_true)?;
        let (value, bound, inclusive) = match cc {
            IntCC::SignedLessThan => (lhs, rhs, false),
            IntCC::SignedLessThanOrEqual => (lhs, rhs, true),
            IntCC::SignedGreaterThan => (rhs, lhs, false),
            IntCC::SignedGreaterThanOrEqual => (rhs, lhs, true),
            _ => return None,
        };
        let ValueDef::Param(block, index) = func.dfg.value_def(value) else {
            return None;
        };
        let is_word = |v: Value| func.dfg.value_type(v) == types::I64;
        if block != header || !is_word(value) || !is_word(bound) {
            return None;
        }

        // every way back to the header has been through the body and moves the
        // counter by one, so the counter can neither step past the bound nor wrap
        for pred in flow.cfg.pred_iter(header) {
            if !flow.loops.is_in_loop(pred.block, lp) {
                continue;
            }
            if !flow.dominates(func, body, pred.block) {
                return None;
            }
            for call in destinations(func, pred.inst) {
                if call.block(&func.dfg.value_lists) != header {
                    continue;
                }
                let next = call.args(&func.dfg.value_lists).nth(index)?.as_value()?;
                if match_affine_iv(func, copies, next, value) != Some(1) {
                    return None;
                }
            }
        }
        Some(Counter {
            header,
            body,
            value,
            index,
            bound,
            inclusive,
        })
    }
}

fn destinations(func: &Function, inst: Inst) -> &[BlockCall] {
    func.dfg.insts[inst].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
}

/// Whether `block` can run in the copy, which has only `copied` of a loop's blocks:
/// each instruction can be copied, and reads nothing that `left_out` defines.
fn can_copy_block(func: &Function, block: Block, left_out: &HashSet<Value>) -> bool {
    let last = func.layout.last_inst(block);
    func.layout.block_insts(block).all(|inst| {
        let pool = &func.dfg.value_lists;
        can_clone_inst(func, inst, Some(inst) == last)
            && !func
                .dfg
                .inst_values(inst)
                .any(|v| left_out.contains(&func.dfg.resolve_aliases(v)))
            && destinations(func, inst)
                .iter()
                .all(|call| call.args(pool).all(|arg| arg.as_value().is_some()))
    })
}

fn defined_in(func: &Function, blocks: impl Iterator<Item = Block>) -> HashSet<Value> {
    let mut values = HashSet::new();
    for block in blocks {
        values.extend(func.dfg.block_params(block));
        for inst in func.layout.block_insts(block) {
            values.extend(func.dfg.inst_results(inst));
        }
    }
    values
}

/// The values of a loop that code after it reads. Once there are two copies of the
/// loop, that code gets them as parameters of the one block the loop leaves to.
pub(super) struct Escapes {
    values: Vec<Value>,
    readers: Vec<Block>,
    exit: Option<Block>,
}

impl Escapes {
    /// `None` when a copy with only the blocks in `copied` could not take the place of
    /// the loop made of `blocks`.
    pub fn find(
        func: &Function,
        flow: Flow<'_>,
        blocks: &[Block],
        copied: &[Block],
    ) -> Option<Self> {
        let kept: HashSet<Block> = copied.iter().copied().collect();
        let left_out = defined_in(func, blocks.iter().copied().filter(|b| !kept.contains(b)));
        if !copied
            .iter()
            .all(|&block| can_copy_block(func, block, &left_out))
        {
            return None;
        }

        let inside: HashSet<Block> = blocks.iter().copied().collect();
        let defined = defined_in(func, blocks.iter().copied());
        let mut escapes = Escapes {
            values: Vec::new(),
            readers: Vec::new(),
            exit: None,
        };
        for block in func.layout.blocks().filter(|b| !inside.contains(b)) {
            for inst in func.layout.block_insts(block) {
                for v in func
                    .dfg
                    .inst_values(inst)
                    .map(|v| func.dfg.resolve_aliases(v))
                {
                    if !defined.contains(&v) {
                        continue;
                    }
                    if !escapes.values.contains(&v) {
                        escapes.values.push(v);
                    }
                    if escapes.readers.last() != Some(&block) {
                        escapes.readers.push(block);
                    }
                }
            }
        }
        if escapes.values.is_empty() {
            return Some(escapes);
        }

        // all ways out have to go to one block that nothing else goes to, ahead of
        // every reader, and to have each value by then
        let ways_out = blocks
            .iter()
            .flat_map(|&block| func.layout.block_insts(block))
            .flat_map(|inst| destinations(func, inst))
            .map(|call| call.block(&func.dfg.value_lists))
            .filter(|block| !inside.contains(block));
        let ways_out: HashSet<Block> = ways_out.collect();
        let mut ways_out = ways_out.into_iter();
        let (Some(exit), None) = (ways_out.next(), ways_out.next()) else {
            return None;
        };
        let is_ready = |&v: &Value| {
            !left_out.contains(&v)
                && value_def_block(func, v).is_some_and(|block| flow.dominates(func, block, exit))
        };
        let fits = flow
            .cfg
            .pred_iter(exit)
            .all(|pred| inside.contains(&pred.block))
            && escapes
                .readers
                .iter()
                .all(|&reader| flow.dominates(func, exit, reader))
            && escapes.values.iter().all(is_ready);
        escapes.exit = Some(exit);
        fits.then_some(escapes)
    }

    /// Hand the values over as parameters of the exit.
    pub fn pass_on(&self, func: &mut Function, cfg: &ControlFlowGraph) {
        // from here on every read names the value itself
        func.dfg.resolve_all_aliases();
        let Some(exit) = self.exit else {
            return;
        };
        let mut params: HashMap<Value, Value> = HashMap::new();
        for &v in &self.values {
            let ty = func.dfg.value_type(v);
            params.insert(v, func.dfg.append_block_param(exit, ty));
        }
        let ways_out: HashSet<Inst> = cfg.pred_iter(exit).map(|pred| pred.inst).collect();
        let dfg = &mut func.dfg;
        for inst in ways_out {
            let calls = dfg.insts[inst]
                .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables);
            for call in calls {
                if call.block(&dfg.value_lists) == exit {
                    for &v in &self.values {
                        call.append_argument(BlockArg::Value(v), &mut dfg.value_lists);
                    }
                }
            }
        }
        for &reader in &self.readers {
            let mut next = func.layout.first_inst(reader);
            while let Some(inst) = next {
                func.dfg
                    .map_inst_values(inst, |v| params.get(&v).copied().unwrap_or(v));
                next = func.layout.next_inst(inst);
            }
        }
    }
}

/// What a copy of a loop leaves out.
#[derive(Default)]
pub(super) struct Dropped {
    /// Instructions that do nothing in the copy.
    pub insts: HashSet<Inst>,
    /// Blocks whose `brif` goes one way in the copy, and whether that is the way it
    /// goes when its condition is true.
    pub branches: HashMap<Block, bool>,
}

impl Dropped {
    /// Where a block's branch can go in the copy.
    pub fn successors(&self, func: &Function, block: Block) -> Vec<Block> {
        let Some(last) = func.layout.last_inst(block) else {
            return Vec::new();
        };
        let calls = destinations(func, last);
        let calls = match self.branches.get(&block) {
            Some(&if_true) => &calls[usize::from(!if_true)..][..1],
            None => calls,
        };
        calls
            .iter()
            .map(|call| call.block(&func.dfg.value_lists))
            .collect()
    }
}

/// The copies of blocks and of the values they define.
struct Copies {
    blocks: HashMap<Block, Block>,
    values: HashMap<Value, Value>,
}

impl Copies {
    fn value(&self, func: &Function, v: Value) -> Value {
        let v = func.dfg.resolve_aliases(v);
        self.values.get(&v).copied().unwrap_or(v)
    }

    fn target(&self, func: &Function, call: BlockCall) -> (Block, Vec<BlockArg>) {
        let pool = &func.dfg.value_lists;
        let block = call.block(pool);
        let args = call.args(pool).map(|arg| match arg {
            BlockArg::Value(v) => BlockArg::Value(self.value(func, v)),
            other => other,
        });
        (
            self.blocks.get(&block).copied().unwrap_or(block),
            args.collect(),
        )
    }
}

/// Append a copy of `inst`, which reads the same values.
fn append_same(func: &mut Function, inst: Inst, block: Block) -> Inst {
    let place = func.srclocs[inst];
    if let InstructionData::Call { func_ref, .. } = func.dfg.insts[inst] {
        // the arguments of a call are in a list that a plain copy would share
        let args = func.dfg.inst_args(inst).to_vec();
        let place = place.expand(func.params.base_srcloc());
        let mut cur = FuncCursor::new(func).at_bottom(block);
        cur.set_srcloc(place);
        return cur.ins().call(func_ref, &args);
    }
    let data = func.dfg.insts[inst];
    let ty = func.dfg.ctrl_typevar(inst);
    let copy = func.dfg.make_inst(data);
    func.dfg.make_inst_results(copy, ty);
    func.srclocs[copy] = place;
    func.layout.append_inst(copy, block);
    copy
}

/// Copy `blocks` to the place behind `after`, without what is `dropped`, and answer
/// the copy of `header`.
pub(super) fn copy_blocks(
    func: &mut Function,
    blocks: &[Block],
    header: Block,
    after: Block,
    dropped: &Dropped,
) -> Block {
    let mut copies = Copies {
        blocks: HashMap::new(),
        values: HashMap::new(),
    };
    let mut last = after;
    for &block in blocks {
        let copy = func.dfg.make_block();
        func.layout.insert_block_after(copy, last);
        if func.layout.is_cold(block) {
            func.layout.set_cold(copy);
        }
        last = copy;
        copies.blocks.insert(block, copy);
        for param in func.dfg.block_params(block).to_vec() {
            let ty: Type = func.dfg.value_type(param);
            copies
                .values
                .insert(param, func.dfg.append_block_param(copy, ty));
        }
    }

    // a block can come ahead of one whose values it reads, so what the copies read
    // is only filled in once all of them are there
    let mut made: Vec<Inst> = Vec::new();
    for &block in blocks {
        let insts: Vec<Inst> = func.layout.block_insts(block).collect();
        let Some((_, body)) = insts.split_last() else {
            continue;
        };
        for &inst in body.iter().filter(|inst| !dropped.insts.contains(inst)) {
            let copy = append_same(func, inst, copies.blocks[&block]);
            let results = func
                .dfg
                .inst_results(inst)
                .iter()
                .zip(func.dfg.inst_results(copy));
            copies
                .values
                .extend(results.map(|(&of, &result)| (of, result)));
            made.push(copy);
        }
    }
    for inst in made {
        func.dfg
            .map_inst_values(inst, |v| copies.values.get(&v).copied().unwrap_or(v));
    }

    for &block in blocks {
        if let Some(branch) = func.layout.last_inst(block) {
            copy_branch(
                func,
                &copies,
                branch,
                copies.blocks[&block],
                dropped.branches.get(&block),
            );
        }
    }
    copies.blocks[&header]
}

/// End `block` with a copy of `branch`. `goes` is set for one that goes one way.
fn copy_branch(
    func: &mut Function,
    copies: &Copies,
    branch: Inst,
    block: Block,
    goes: Option<&bool>,
) {
    let data = func.dfg.insts[branch];
    let place = func.srclocs[branch].expand(func.params.base_srcloc());
    let jump = match (data, goes) {
        (InstructionData::Jump { destination, .. }, _) => Some(destination),
        (InstructionData::Brif { blocks: arms, .. }, Some(&if_true)) => {
            Some(arms[usize::from(!if_true)])
        }
        _ => None,
    };
    if let Some(call) = jump {
        let (target, args) = copies.target(func, call);
        let mut cur = FuncCursor::new(func).at_bottom(block);
        cur.set_srcloc(place);
        cur.ins().jump(target, &args);
        return;
    }
    match data {
        InstructionData::Brif {
            arg,
            blocks: [if_true, if_false],
            ..
        } => {
            let cond = copies.value(func, arg);
            let (true_block, true_args) = copies.target(func, if_true);
            let (false_block, false_args) = copies.target(func, if_false);
            let mut cur = FuncCursor::new(func).at_bottom(block);
            cur.set_srcloc(place);
            cur.ins()
                .brif(cond, true_block, &true_args, false_block, &false_args);
        }
        InstructionData::MultiAry {
            opcode: Opcode::Return,
            ..
        } => {
            let results = func.dfg.inst_args(branch).iter();
            let results: Vec<Value> = results.map(|&v| copies.value(func, v)).collect();
            let mut cur = FuncCursor::new(func).at_bottom(block);
            cur.set_srcloc(place);
            cur.ins().return_(&results);
        }
        // what is left of `can_clone_inst` is a trap, which reads nothing
        _ => {
            append_same(func, branch, block);
        }
    }
}

/// Whether `v` is the 0 or 1 of a compare, widened to a word.
fn is_widened_flag(func: &Function, copies: &HashMap<Value, Value>, v: Value) -> bool {
    let inst_of = |v: Value| match func.dfg.value_def(resolve_copy(func, copies, v)) {
        ValueDef::Result(inst, _) => Some(func.dfg.insts[inst]),
        ValueDef::Param(..) | ValueDef::Union(..) => None,
    };
    let Some(InstructionData::Unary {
        opcode: Opcode::Uextend,
        arg,
    }) = inst_of(v)
    else {
        return false;
    };
    matches!(
        inst_of(arg),
        Some(InstructionData::IntCompare { .. } | InstructionData::IntCompareImm { .. })
    )
}

/// Unwrap boolean comparisons produced by lowering (`icmp`, optional `uextend`,
/// optional `icmp_imm eq/ne ..., 0`) into `(cc, lhs, rhs)` representing the
/// predicate that evaluates to true when `cond != 0` (if `want_true`) or when
/// `cond == 0` (if `!want_true`).
pub(super) fn decode_bool_cmp(
    func: &Function,
    copies: &HashMap<Value, Value>,
    mut cond: Value,
    mut want_true: bool,
) -> Option<(IntCC, Value, Value)> {
    for _ in 0..4 {
        cond = resolve_copy(func, copies, cond);
        let ValueDef::Result(inst, _) = func.dfg.value_def(cond) else {
            return None;
        };
        match func.dfg.insts[inst] {
            InstructionData::IntCompareImm {
                opcode: Opcode::IcmpImm,
                cond: IntCC::Equal,
                arg,
                imm,
            } if i64::from(imm) == 0 => {
                cond = arg;
                want_true = !want_true;
            }
            InstructionData::IntCompareImm {
                opcode: Opcode::IcmpImm,
                cond: IntCC::NotEqual,
                arg,
                imm,
            } if i64::from(imm) == 0 => {
                cond = arg;
            }
            InstructionData::Unary {
                opcode: Opcode::Uextend | Opcode::Sextend,
                arg,
            } => {
                cond = arg;
            }
            // `icmp_imm eq/ne flag, 0` as an inlined body spells it: its CLIF
            // is kept after legalization, which has no compare with an
            // immediate
            InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond: cc @ (IntCC::Equal | IntCC::NotEqual),
                args: [flag, zero],
            } if is_widened_flag(func, copies, flag)
                && const_i64(func, copies, zero) == Some(0) =>
            {
                cond = flag;
                want_true ^= cc == IntCC::Equal;
            }
            InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond: cc,
                args: [lhs, rhs],
            } => {
                let effective = if want_true { cc } else { cc.complement() };
                return Some((
                    effective,
                    resolve_copy(func, copies, lhs),
                    resolve_copy(func, copies, rhs),
                ));
            }
            InstructionData::IntCompareImm {
                opcode: Opcode::IcmpImm,
                ..
            } => return None,
            _ => return None,
        }
    }
    None
}

/// Return `Some(d)` if `v` equals `iv + d` (for constant `d: i64`).
pub(super) fn match_affine_iv(
    func: &Function,
    copies: &HashMap<Value, Value>,
    v: Value,
    iv: Value,
) -> Option<i64> {
    let v = resolve_copy(func, copies, v);
    if v == iv {
        return Some(0);
    }
    let ValueDef::Result(inst, res_idx) = func.dfg.value_def(v) else {
        return None;
    };
    if res_idx != 0 {
        return None;
    }
    match func.dfg.insts[inst] {
        InstructionData::BinaryImm64 {
            opcode: Opcode::IaddImm,
            arg,
            imm,
        } => (resolve_copy(func, copies, arg) == iv).then_some(i64::from(imm)),
        InstructionData::Binary {
            opcode: Opcode::Iadd | Opcode::SaddOverflow,
            args: [a, b],
        } => {
            if resolve_copy(func, copies, a) == iv {
                const_i64(func, copies, b)
            } else if resolve_copy(func, copies, b) == iv {
                const_i64(func, copies, a)
            } else {
                None
            }
        }
        InstructionData::Binary {
            opcode: Opcode::Isub | Opcode::SsubOverflow,
            args: [a, b],
        } => {
            if resolve_copy(func, copies, a) == iv {
                let c = const_i64(func, copies, b)?;
                c.checked_neg()
            } else {
                None
            }
        }
        _ => None,
    }
}

pub(super) fn value_def_block(func: &Function, v: Value) -> Option<Block> {
    match func.dfg.value_def(func.dfg.resolve_aliases(v)) {
        ValueDef::Result(inst, _) => func.layout.inst_block(inst),
        ValueDef::Param(block, _) => Some(block),
        _ => None,
    }
}

/// Single outside predecessor block of `lp` whose terminator is `jump` or `brif`.
pub(super) fn single_entry_block(
    func: &Function,
    cfg: &ControlFlowGraph,
    loops: &LoopAnalysis,
    lp: Loop,
) -> Option<Block> {
    let header = loops.loop_header(lp);
    let mut outside = cfg
        .pred_iter(header)
        .filter(|pred| !loops.is_in_loop(pred.block, lp));
    let pred = outside.next()?;
    if outside.next().is_some() {
        return None;
    }
    match func.dfg.insts[pred.inst].opcode() {
        Opcode::Jump | Opcode::Brif => Some(pred.block),
        _ => None,
    }
}

fn can_clone_inst(func: &Function, inst: Inst, is_terminator: bool) -> bool {
    if is_terminator {
        return matches!(
            func.dfg.insts[inst],
            InstructionData::Jump {
                opcode: Opcode::Jump,
                ..
            } | InstructionData::Brif {
                opcode: Opcode::Brif,
                ..
            } | InstructionData::MultiAry {
                opcode: Opcode::Return,
                ..
            } | InstructionData::Trap { .. }
        );
    }
    match func.dfg.insts[inst] {
        InstructionData::Call { opcode, .. } => opcode == Opcode::Call,
        InstructionData::CallIndirect { .. }
        | InstructionData::BranchTable { .. }
        | InstructionData::TryCall { .. }
        | InstructionData::TryCallIndirect { .. }
        | InstructionData::ExceptionHandlerAddress { .. }
        | InstructionData::MultiAry { .. } => false,
        _ => true,
    }
}

/// Walk from a loop header through unconditional jumps or small in-loop guard
/// diamonds (such as an inlined `len()` fast-path check) to locate the loop's
/// exit `Brif` block `(cond_blk, cond_val, true_blk, false_blk, body_on_true)`.
fn find_loop_exit_brif(
    func: &Function,
    loops: &LoopAnalysis,
    domtree: &DominatorTree,
    lp: Loop,
    header: Block,
) -> Option<(Block, Value, Block, Block, bool)> {
    let mut cur = header;
    for _ in 0..6 {
        let term = func.layout.last_inst(cur)?;
        match func.dfg.insts[term] {
            InstructionData::Jump { destination, .. } => {
                let target = destination.block(&func.dfg.value_lists);
                if target == header || !loops.is_in_loop(target, lp) {
                    return None;
                }
                cur = target;
            }
            InstructionData::Brif {
                opcode: Opcode::Brif,
                arg: cond,
                blocks: [h_true, h_false],
            } => {
                let ht_blk = h_true.block(&func.dfg.value_lists);
                let hf_blk = h_false.block(&func.dfg.value_lists);
                if ht_blk == hf_blk {
                    return None;
                }
                let ht_in = loops.is_in_loop(ht_blk, lp);
                let hf_in = loops.is_in_loop(hf_blk, lp);
                if ht_in != hf_in {
                    return Some((cur, cond, ht_blk, hf_blk, ht_in));
                }
                if !ht_in {
                    return None;
                }
                let join = find_diamond_join(func, loops, domtree, lp, header, ht_blk, hf_blk)?;
                cur = join;
            }
            _ => return None,
        }
    }
    None
}

fn find_diamond_join(
    func: &Function,
    loops: &LoopAnalysis,
    domtree: &DominatorTree,
    lp: Loop,
    header: Block,
    a: Block,
    b: Block,
) -> Option<Block> {
    let mut reach_a = Vec::new();
    let mut stack = vec![(a, 0u8)];
    while let Some((blk, depth)) = stack.pop() {
        if blk == header {
            return None;
        }
        if !loops.is_in_loop(blk, lp) || reach_a.contains(&blk) {
            continue;
        }
        reach_a.push(blk);
        if depth >= 3 {
            continue;
        }
        if let Some(term) = func.layout.last_inst(blk) {
            for dest in func.dfg.insts[term]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                stack.push((dest.block(&func.dfg.value_lists), depth + 1));
            }
        }
    }
    let mut stack_b = vec![(b, 0u8)];
    let mut visited_b = Vec::new();
    while let Some((blk, depth)) = stack_b.pop() {
        if blk == header {
            return None;
        }
        if !loops.is_in_loop(blk, lp) || visited_b.contains(&blk) {
            continue;
        }
        visited_b.push(blk);
        if reach_a.contains(&blk) && domtree.dominates(header, blk, &func.layout) {
            return Some(blk);
        }
        if depth >= 3 {
            continue;
        }
        if let Some(term) = func.layout.last_inst(blk) {
            for dest in func.dfg.insts[term]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                stack_b.push((dest.block(&func.dfg.value_lists), depth + 1));
            }
        }
    }
    None
}
