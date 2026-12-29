//! Turns handle checks that stayed in place into branches.
//!
//! An inlined list, bytes or string read first checks its handle: that it is an
//! address, and that the magic word there is right. The fast paths write that
//! without a branch, by reading a zeroed stand-in when the handle is bad, so
//! that `loop_hoist` can lift the reads out of a loop:
//!
//! ```text
//! magic = load select(addressable, h, stand_in)
//! live  = addressable & (magic == LIST)
//! base  = select(live, h, stand_in)
//! brif index < select(live, load base+len, 0), read, slow
//! ```
//!
//! In a loop that is done once, and several accesses to one handle share it.
//! For an access on its own it is some twelve instructions, and the element
//! cannot be read until the selects before it have been worked out. A bad
//! handle always ends in the slow path, so a check that was neither hoisted nor
//! shared says the same thing with two branches that are never taken:
//!
//! ```text
//! brif addressable, a, slow
//! a: brif (load h) == LIST, b, slow
//! b: brif index < load h+len, read, slow
//! ```

use super::loop_hoist::{is_header_read, is_pure};
use cranelift::codegen::cursor::{Cursor, FuncCursor};
use cranelift::codegen::dominator_tree::DominatorTree;
use cranelift::codegen::flowgraph::ControlFlowGraph;
use cranelift::codegen::ir::{
    condcodes::IntCC, instructions::BlockArg, types, Block, Function, GlobalValue, Inst,
    InstBuilder, InstructionData, Opcode, Value, ValueDef,
};
use std::collections::{HashMap, HashSet};

/// A block that ends by testing something about one handle.
struct Check {
    block: Block,
    branch: Inst,
    /// The handle, and whether it could be an address.
    handle: Value,
    addressable: Value,
    /// `select(addressable, handle, stand_in)`, the address of the magic word.
    magic_addr: Inst,
    /// Whether the magic word is right, and that and `addressable`.
    magic_ok: Value,
    live: Inst,
    /// What computes `magic_ok` from the magic word, in order.
    magic_insts: Vec<Inst>,
    /// Everything else in the block that depends on the handle, in order.
    rest: Vec<Inst>,
    /// Which side of `branch` a bad handle takes: 0 or 1.
    slow_side: usize,
}

/// Rewrite the checks described above. `cfg` and `domtree` describe `func` as
/// it is, and no longer do afterwards.
pub(crate) fn branch_on_handles(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    domtree: &DominatorTree,
) {
    func.dfg.resolve_all_aliases();
    let blocks: Vec<Block> = func.layout.blocks().collect();
    let mut checks: Vec<Check> = blocks
        .into_iter()
        .filter(|&block| domtree.is_reachable(block))
        .filter_map(|block| find_check(func, block))
        .collect();
    if checks.is_empty() {
        return;
    }

    // a value worked out after the check exists only where the check passed
    let mut owner: HashMap<Value, usize> = HashMap::new();
    for (i, check) in checks.iter().enumerate() {
        for &inst in check.magic_insts.iter().chain(&check.rest).chain([&check.live]) {
            owner.insert(func.dfg.inst_results(inst)[0], i);
        }
        owner.insert(func.dfg.inst_results(check.magic_addr)[0], i);
    }
    let mut escapes: HashSet<usize> = HashSet::new();
    for block in func.layout.blocks() {
        for inst in func.layout.block_insts(block) {
            for value in func.dfg.inst_values(inst) {
                let Some(&i) = owner.get(&func.dfg.resolve_aliases(value)) else {
                    continue;
                };
                if block != checks[i].block && !passed_before(func, cfg, domtree, &checks[i], block)
                {
                    escapes.insert(i);
                }
            }
        }
    }
    let mut index = 0;
    checks.retain(|check| {
        index += 1;
        !escapes.contains(&(index - 1)) && !slow_edge_needs_check(func, check, &owner, index - 1)
    });
    for check in &checks {
        rewrite(func, check);
    }
    func.dfg.resolve_all_aliases();
}

fn edge(func: &Function, branch: Inst, side: usize) -> (Block, Vec<BlockArg>) {
    let dest = func.dfg.insts[branch]
        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[side];
    (
        dest.block(&func.dfg.value_lists),
        dest.args(&func.dfg.value_lists).collect(),
    )
}

/// Whether `check` has passed whenever control reaches `block`.
fn passed_before(
    func: &Function,
    cfg: &ControlFlowGraph,
    domtree: &DominatorTree,
    check: &Check,
    block: Block,
) -> bool {
    let (fast, _) = edge(func, check.branch, 1 - check.slow_side);
    let (slow, _) = edge(func, check.branch, check.slow_side);
    fast != slow
        && cfg.pred_iter(fast).count() == 1
        && domtree.dominates(fast, block, &func.layout)
}

/// Whether the slow edge passes on a value that needs a good handle.
fn slow_edge_needs_check(
    func: &Function,
    check: &Check,
    owner: &HashMap<Value, usize>,
    index: usize,
) -> bool {
    edge(func, check.branch, check.slow_side).1.iter().any(|arg| {
        arg.as_value()
            .is_none_or(|v| owner.get(&func.dfg.resolve_aliases(v)) == Some(&index))
    })
}

fn def_in(func: &Function, block: Block, value: Value) -> Option<Inst> {
    match func.dfg.value_def(func.dfg.resolve_aliases(value)) {
        ValueDef::Result(inst, _) if func.layout.inst_block(inst) == Some(block) => Some(inst),
        _ => None,
    }
}

fn find_check(func: &Function, block: Block) -> Option<Check> {
    let branch = func.layout.last_inst(block)?;
    let InstructionData::Brif { arg: cond, .. } = func.dfg.insts[branch] else {
        return None;
    };
    let insts: Vec<Inst> = func.layout.block_insts(block).collect();
    insts.iter().find_map(|&live| {
        let InstructionData::Binary {
            opcode: Opcode::Band,
            args: [addressable, magic_ok],
        } = func.dfg.insts[live]
        else {
            return None;
        };
        let live_val = func.dfg.inst_results(live)[0];
        if func.dfg.value_type(live_val) != types::I8
            || !is_flag(func, addressable)
            || !is_flag(func, magic_ok)
        {
            return None;
        }
        // walk back from the magic compare to the address it was read at
        let mut at = def_in(func, block, magic_ok)?;
        let magic_addr = loop {
            let mut args = func.dfg.inst_values(at);
            let arg = args.next()?;
            if is_header_read(func, at) {
                break def_in(func, block, arg)?;
            }
            // a compare with, or an `or` of, a constant
            if !is_pure(func, at) || args.any(|v| !is_const(func, v)) {
                return None;
            }
            at = def_in(func, block, arg)?;
        };
        let InstructionData::Ternary {
            opcode: Opcode::Select,
            args: [guard, handle, stand_in_val],
        } = func.dfg.insts[magic_addr]
        else {
            return None;
        };
        if guard != addressable {
            return None;
        }
        let stand_in = stand_in_global(func, stand_in_val)?;

        // everything in the block that uses the magic word's address, however
        // indirectly, has to wait for the checks
        let mut waits: HashSet<Value> = [func.dfg.inst_results(magic_addr)[0]].into();
        let mut magic_insts = Vec::new();
        let mut rest = Vec::new();
        let after = insts.iter().position(|&inst| inst == magic_addr)? + 1;
        for &inst in &insts[after..insts.len() - 1] {
            if !func.dfg.inst_values(inst).any(|v| waits.contains(&v)) {
                // the reads move to the end of the block, so nothing they
                // would pass may write
                let op = func.dfg.insts[inst].opcode();
                if op.is_call() || op.can_store() {
                    return None;
                }
                continue;
            }
            if !is_pure(func, inst) && !is_header_read(func, inst) {
                return None;
            }
            waits.insert(func.dfg.inst_results(inst)[0]);
            if inst != live {
                rest.push(inst);
            }
        }
        // of that, what the magic compare itself needs
        let mut needed: HashSet<Value> = [magic_ok].into();
        for &inst in rest.iter().rev() {
            if needed.contains(&func.dfg.inst_results(inst)[0]) {
                needed.extend(func.dfg.inst_values(inst));
                magic_insts.push(inst);
            }
        }
        magic_insts.reverse();
        rest.retain(|inst| !magic_insts.contains(inst));

        let bad = BadHandle {
            func,
            block,
            live: live_val,
            stand_in,
        };
        let slow_side = match bad.eval(cond, 0) {
            Known::Const(0) => 1,
            Known::Const(_) => 0,
            Known::StandIn | Known::No => return None,
        };
        Some(Check {
            block,
            branch,
            handle,
            addressable,
            magic_addr,
            magic_ok,
            live,
            magic_insts,
            rest,
            slow_side,
        })
    })
}

fn is_const(func: &Function, value: Value) -> bool {
    matches!(
        func.dfg.value_def(value),
        ValueDef::Result(inst, _) if func.dfg.insts[inst].opcode() == Opcode::Iconst
    )
}

/// The value that `inst` adds a constant to. The optimizer writes `iadd_imm` as
/// an `iadd` with an `iconst`.
fn constant_added_to(func: &Function, inst: Inst) -> Option<Value> {
    match func.dfg.insts[inst] {
        InstructionData::BinaryImm64 {
            opcode: Opcode::IaddImm,
            arg,
            ..
        } => Some(arg),
        InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [a, b],
        } if is_const(func, a) != is_const(func, b) => Some(if is_const(func, a) { b } else { a }),
        _ => None,
    }
}

/// Extract the underlying `GlobalValue` of the zeroed stand-in header
/// (either a direct `global_value`/`symbol_value` or a constant offset
/// inside it, as emitted by the cstring fast path).
fn stand_in_global(func: &Function, value: Value) -> Option<GlobalValue> {
    let def = |value: Value| match func.dfg.value_def(func.dfg.resolve_aliases(value)) {
        ValueDef::Result(inst, _) => Some(inst),
        _ => None,
    };
    let inst = def(value)?;
    let base = constant_added_to(func, inst).map_or(Some(inst), def)?;
    match func.dfg.insts[base] {
        InstructionData::UnaryGlobalValue {
            opcode: Opcode::GlobalValue | Opcode::SymbolValue,
            global_value,
        } => Some(global_value),
        _ => None,
    }
}

/// Whether `value` is a scalar `i8` 0-or-1 boolean flag (a compare, or a
/// bitwise `and`/`or` of boolean flags).
fn is_flag(func: &Function, value: Value) -> bool {
    is_flag_rec(func, value, 0)
}

fn is_flag_rec(func: &Function, value: Value, depth: usize) -> bool {
    if depth > 4 {
        return false;
    }
    let value = func.dfg.resolve_aliases(value);
    if func.dfg.value_type(value) != types::I8 {
        return false;
    }
    let ValueDef::Result(inst, _) = func.dfg.value_def(value) else {
        return false;
    };
    match func.dfg.insts[inst] {
        InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            ..
        }
        | InstructionData::IntCompareImm {
            opcode: Opcode::IcmpImm,
            ..
        } => true,
        InstructionData::Binary {
            opcode: Opcode::Band | Opcode::Bor,
            args: [a, b],
        } => is_flag_rec(func, a, depth + 1) && is_flag_rec(func, b, depth + 1),
        _ => false,
    }
}

/// Works out what a block computes when its handle is bad.
struct BadHandle<'a> {
    func: &'a Function,
    block: Block,
    live: Value,
    stand_in: GlobalValue,
}

#[derive(Clone, Copy, PartialEq)]
enum Known {
    Const(i64),
    /// The address of the zeroed stand-in header.
    StandIn,
    No,
}

impl BadHandle<'_> {
    fn eval(&self, value: Value, depth: usize) -> Known {
        let value = self.func.dfg.resolve_aliases(value);
        if value == self.live {
            return Known::Const(0);
        }
        let ValueDef::Result(inst, _) = self.func.dfg.value_def(value) else {
            return Known::No;
        };
        if depth > 16 {
            return Known::No;
        }
        let eval = |v: Value| self.eval(v, depth + 1);
        let flag = |b: bool| Known::Const(i64::from(b));
        match self.func.dfg.insts[inst] {
            InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm,
            } => Known::Const(i64::from(imm)),
            InstructionData::UnaryGlobalValue { global_value, .. }
                if global_value == self.stand_in =>
            {
                Known::StandIn
            }
            // the only address the fast paths make this way is inside the stand-in
            _ if constant_added_to(self.func, inst)
                .is_some_and(|base| eval(base) == Known::StandIn) =>
            {
                Known::StandIn
            }
            _ if self.func.layout.inst_block(inst) != Some(self.block) => Known::No,
            InstructionData::Load { arg, .. }
                if is_header_read(self.func, inst) && eval(arg) == Known::StandIn =>
            {
                Known::Const(0)
            }
            InstructionData::Ternary {
                opcode: Opcode::Select,
                args: [cond, yes, no],
            } => match eval(cond) {
                Known::Const(0) => eval(no),
                Known::Const(_) => eval(yes),
                _ => Known::No,
            },
            InstructionData::Binary {
                opcode: Opcode::Band,
                args: [a, b],
            } => match (eval(a), eval(b)) {
                (Known::Const(0), _) | (_, Known::Const(0)) => Known::Const(0),
                (Known::Const(a), Known::Const(b)) => Known::Const(a & b),
                _ => Known::No,
            },
            InstructionData::Unary {
                opcode: Opcode::Uextend,
                arg,
            } => match eval(arg) {
                Known::Const(v) if v == 0 || v == 1 => Known::Const(v),
                _ => Known::No,
            },
            InstructionData::IntCompareImm {
                opcode: Opcode::IcmpImm,
                cond: cond @ (IntCC::Equal | IntCC::NotEqual),
                arg,
                imm,
            } => match eval(arg) {
                Known::Const(v) => flag((v == i64::from(imm)) == (cond == IntCC::Equal)),
                _ => Known::No,
            },
            InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                cond,
                args: [a, b],
            } => match (cond, eval(a), eval(b)) {
                // nothing is below zero, whatever the index is
                (IntCC::UnsignedLessThan, _, Known::Const(0)) => flag(false),
                (IntCC::UnsignedGreaterThanOrEqual, _, Known::Const(0)) => flag(true),
                (IntCC::Equal, Known::Const(a), Known::Const(b)) => flag(a == b),
                (IntCC::NotEqual, Known::Const(a), Known::Const(b)) => flag(a != b),
                _ => Known::No,
            },
            _ => Known::No,
        }
    }
}

fn rewrite(func: &mut Function, check: &Check) {
    let result = |func: &Function, inst: Inst| func.dfg.inst_results(inst)[0];
    let replace = |func: &mut Function, inst: Inst, with: Value| {
        let old = result(func, inst);
        let with = func.dfg.resolve_aliases(with);
        func.layout.remove_inst(inst);
        func.dfg.detach_inst_results(inst);
        func.dfg.change_to_alias(old, with);
    };
    let (slow, slow_args) = edge(func, check.branch, check.slow_side);
    let loc = func.srclocs[check.branch].expand(func.params.base_srcloc());
    let if_addressable = func.dfg.make_block();
    let if_live = func.dfg.make_block();
    func.layout.insert_block_after(if_addressable, check.block);
    func.layout.insert_block_after(if_live, if_addressable);

    let live = result(func, check.live);
    for &inst in check.magic_insts.iter().chain(&check.rest).chain([&check.live, &check.branch]) {
        func.layout.remove_inst(inst);
    }
    replace(func, check.magic_addr, check.handle);
    let mut cursor = FuncCursor::new(func).at_bottom(check.block);
    cursor.set_srcloc(loc);
    cursor
        .ins()
        .brif(check.addressable, if_addressable, &[], slow, &slow_args);

    cursor.goto_bottom(if_addressable);
    for &inst in &check.magic_insts {
        cursor.insert_inst(inst);
    }
    cursor.set_srcloc(loc);
    cursor.ins().brif(check.magic_ok, if_live, &[], slow, &slow_args);

    cursor.goto_bottom(if_live);
    let yes = cursor.ins().iconst(types::I8, 1);
    for &inst in &check.rest {
        cursor.insert_inst(inst);
    }
    cursor.insert_inst(check.branch);
    func.dfg.detach_inst_results(check.live);
    func.dfg.change_to_alias(live, yes);

    // the selects on `live` have made their choice, and `live & x` is `x`
    for &inst in &check.rest {
        let chosen = match func.dfg.insts[inst] {
            InstructionData::Ternary {
                opcode: Opcode::Select,
                args: [cond, value, _],
            } if func.dfg.resolve_aliases(cond) == yes => Some(value),
            InstructionData::Binary {
                opcode: Opcode::Band,
                args: [a, b],
            } if func.dfg.resolve_aliases(a) == yes && is_flag(func, b) => Some(b),
            _ => None,
        };
        if let Some(value) = chosen {
            replace(func, inst, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::loop_hoist::{hoist_list_headers, HEADER_FLAGS};
    use super::*;
    use cranelift::codegen::ir::{ExternalName, GlobalValueData, UserExternalName};
    use cranelift::prelude::*;

    const MAGIC: i64 = 0x464f_5247;

    /// `list[index]` the way the fast path writes it, giving the element or -1.
    fn read(b: &mut FunctionBuilder<'_>, list: Value, index: Value, store_first: bool) -> Value {
        let name = b
            .func
            .declare_imported_user_function(UserExternalName::new(1, 0));
        let symbol = b.func.create_global_value(GlobalValueData::Symbol {
            name: ExternalName::User(name),
            offset: 0.into(),
            colocated: false,
            tls: false,
        });
        let turned = b.ins().rotr_imm(list, 3);
        let moved = b.ins().iadd_imm(turned, -512);
        let addressable = b.ins().icmp_imm(IntCC::UnsignedLessThan, moved, 1 << 60);
        let stand_in = b.ins().global_value(types::I64, symbol);
        let at = b.ins().select(addressable, list, stand_in);
        let magic = b.ins().load(types::I32, HEADER_FLAGS, at, 0);
        let magic_ok = b.ins().icmp_imm(IntCC::Equal, magic, MAGIC);
        let live = b.ins().band(addressable, magic_ok);
        let base = b.ins().select(live, list, stand_in);
        let len = b.ins().load(types::I64, HEADER_FLAGS, base, 40);
        let zero = b.ins().iconst(types::I64, 0);
        let limit = b.ins().select(live, len, zero);
        let inside = b.ins().icmp(IntCC::UnsignedLessThan, index, limit);
        let data = b.ins().load(types::I64, HEADER_FLAGS, base, 32);
        if store_first {
            b.ins().store(MemFlags::new(), index, index, 0);
        }
        let (read, slow, done) = (b.create_block(), b.create_block(), b.create_block());
        b.append_block_param(done, types::I64);
        let outside = b.ins().icmp_imm(IntCC::Equal, inside, 0);
        b.ins().brif(outside, slow, &[], read, &[]);
        b.switch_to_block(slow);
        let miss = b.ins().iconst(types::I64, -1);
        b.ins().jump(done, &[miss.into()]);
        b.switch_to_block(read);
        let offset = b.ins().ishl_imm(index, 3);
        let addr = b.ins().iadd(data, offset);
        let value = b.ins().load(types::I64, MemFlags::new(), addr, 0);
        b.ins().jump(done, &[value.into()]);
        b.switch_to_block(done);
        b.block_params(done)[0]
    }

    /// Count the selects and branches a function of `(list, index)` has after
    /// the hoisting pass, which ends with this one.
    fn shape_after(build: impl FnOnce(&mut FunctionBuilder<'_>, Value, Value)) -> (usize, usize) {
        let mut func = Function::new();
        for _ in 0..2 {
            func.signature.params.push(AbiParam::new(types::I64));
        }
        func.signature.returns.push(AbiParam::new(types::I64));
        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let params = b.block_params(entry).to_vec();
        build(&mut b, params[0], params[1]);
        b.seal_all_blocks();
        b.finalize();
        hoist_list_headers(&mut func, &[]);
        let flags = settings::Flags::new(settings::builder());
        cranelift::codegen::verify_function(&func, &flags).expect("the pass left valid code");
        let count = |op: Opcode| {
            func.layout
                .blocks()
                .flat_map(|block| func.layout.block_insts(block))
                .filter(|&inst| func.dfg.insts[inst].opcode() == op)
                .count()
        };
        (count(Opcode::Select), count(Opcode::Brif))
    }

    #[test]
    fn a_read_on_its_own_checks_with_branches() {
        let shape = shape_after(|b, list, index| {
            let value = read(b, list, index, false);
            b.ins().return_(&[value]);
        });
        assert_eq!(shape, (0, 3));
    }

    #[test]
    fn a_string_length_on_its_own_checks_with_branches() {
        // the header of a string is before its text, so the stand-in is an
        // offset into a global, which the optimizer writes as an `iadd`
        let shape = shape_after(|b, text, _| {
            let name = b
                .func
                .declare_imported_user_function(UserExternalName::new(1, 0));
            let symbol = b.func.create_global_value(GlobalValueData::Symbol {
                name: ExternalName::User(name),
                offset: 0.into(),
                colocated: false,
                tls: false,
            });
            let addressable = b
                .ins()
                .icmp_imm(IntCC::UnsignedGreaterThanOrEqual, text, 4096);
            let start = b.ins().global_value(types::I64, symbol);
            let header_size = b.ins().iconst(types::I64, 16);
            let stand_in = b.ins().iadd(start, header_size);
            let at = b.ins().select(addressable, text, stand_in);
            let magic = b.ins().load(types::I32, HEADER_FLAGS, at, -16);
            let magic_ok = b.ins().icmp_imm(IntCC::Equal, magic, MAGIC);
            let live = b.ins().band(addressable, magic_ok);
            let base = b.ins().select(live, text, stand_in);
            let len = b.ins().load(types::I64, HEADER_FLAGS, base, -8);
            let (fast, slow) = (b.create_block(), b.create_block());
            b.ins().brif(live, fast, &[], slow, &[]);
            b.switch_to_block(fast);
            b.ins().return_(&[len]);
            b.switch_to_block(slow);
            b.ins().return_(&[text]);
        });
        assert_eq!(shape, (0, 3));
    }

    #[test]
    fn reads_that_share_a_check_keep_it_as_it_is() {
        let shape = shape_after(|b, list, index| {
            let first = read(b, list, index, false);
            let second = read(b, list, first, false);
            b.ins().return_(&[second]);
        });
        assert_eq!(shape.1, 2);
        assert!(shape.0 > 0);
    }

    #[test]
    fn a_check_with_a_write_in_the_way_stays() {
        let shape = shape_after(|b, list, index| {
            let value = read(b, list, index, true);
            b.ins().return_(&[value]);
        });
        assert_eq!(shape, (3, 1));
    }

    #[test]
    fn unrelated_global_is_not_treated_as_stand_in() {
        let shape = shape_after(|b, list, index| {
            let name_a = b
                .func
                .declare_imported_user_function(UserExternalName::new(1, 0));
            let sym_a = b.func.create_global_value(GlobalValueData::Symbol {
                name: ExternalName::User(name_a),
                offset: 0.into(),
                colocated: false,
                tls: false,
            });
            let name_b = b
                .func
                .declare_imported_user_function(UserExternalName::new(1, 1));
            let sym_b = b.func.create_global_value(GlobalValueData::Symbol {
                name: ExternalName::User(name_b),
                offset: 0.into(),
                colocated: false,
                tls: false,
            });
            let turned = b.ins().rotr_imm(list, 3);
            let moved = b.ins().iadd_imm(turned, -512);
            let addressable = b.ins().icmp_imm(IntCC::UnsignedLessThan, moved, 1 << 60);
            let stand_in = b.ins().global_value(types::I64, sym_a);
            let other = b.ins().global_value(types::I64, sym_b);
            let at = b.ins().select(addressable, list, stand_in);
            let magic = b.ins().load(types::I32, HEADER_FLAGS, at, 0);
            let magic_ok = b.ins().icmp_imm(IntCC::Equal, magic, MAGIC);
            let live = b.ins().band(addressable, magic_ok);
            // Reading through an unrelated global cannot be assumed to yield 0.
            let base = b.ins().select(live, list, other);
            let len = b.ins().load(types::I64, HEADER_FLAGS, base, 40);
            let inside = b.ins().icmp(IntCC::UnsignedLessThan, index, len);
            let outside = b.ins().icmp_imm(IntCC::Equal, inside, 0);
            let (read_blk, slow, done) = (b.create_block(), b.create_block(), b.create_block());
            b.append_block_param(done, types::I64);
            b.ins().brif(outside, slow, &[], read_blk, &[]);
            b.switch_to_block(slow);
            let miss = b.ins().iconst(types::I64, -1);
            b.ins().jump(done, &[miss.into()]);
            b.switch_to_block(read_blk);
            b.ins().jump(done, &[len.into()]);
            b.switch_to_block(done);
            let out = b.block_params(done)[0];
            b.ins().return_(&[out]);
        });
        assert_eq!(shape, (2, 1));
    }
}
