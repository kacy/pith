//! Keeps floats in float registers.
//!
//! The IR contract gives every value one I64 word, so a float travels between
//! operations as its bits: each `fadd` casts its operands to F64 and its result
//! back. Cranelift's optimizer has no rule for `bitcast`, so every one of those
//! casts became a move between the integer and the float register files, a few
//! cycles each, in the middle of the dependency chain. This pass removes the
//! ones that undo each other:
//!
//! - a cast to F64 of a word that was cast from an F64 is that F64;
//! - a word loaded only to be cast is loaded as an F64;
//! - a word stored right after being cast from an F64 is stored as the F64;
//! - a loop variable (any block parameter) that only ever carries float bits
//!   to float uses becomes an F64 parameter.
//!
//! Cold blocks don't count. The fallback behind a list access hands the word
//! to a runtime call, which would otherwise keep a float that lives across
//! that access in an integer register for good. The cast it needs is made in
//! the cold block.
//!
//! Every rewrite keeps the exact bits, NaN payloads included: `bitcast` and a
//! move, load or store of an F64 never canonicalize.

use cranelift::codegen::cursor::{Cursor, FuncCursor};
use cranelift::codegen::ir::instructions::BlockArg;
use cranelift::codegen::ir::{
    types, Block, Function, Inst, InstBuilder, InstructionData, MemFlags, Opcode, Value, ValueDef,
};
use std::collections::{HashMap, HashSet};

/// Whether `inst` is a `bitcast`; if so, its operand and result.
fn as_cast(func: &Function, inst: Inst) -> Option<(Value, Value)> {
    match func.dfg.insts[inst] {
        InstructionData::LoadNoOffset {
            opcode: Opcode::Bitcast,
            arg,
            ..
        } => Some((func.dfg.resolve_aliases(arg), func.dfg.first_result(inst))),
        _ => None,
    }
}

fn is_type(func: &Function, v: Value, ty: types::Type) -> bool {
    func.dfg.value_type(v) == ty
}

fn defining(func: &Function, v: Value) -> Option<Inst> {
    match func.dfg.value_def(func.dfg.resolve_aliases(v)) {
        ValueDef::Result(inst, _) => Some(inst),
        _ => None,
    }
}

/// The F64 whose bits the word `v` holds, when `v` is a cast of one.
fn float_behind(func: &Function, v: Value) -> Option<Value> {
    let (arg, _) = as_cast(func, defining(func, v)?)?;
    (is_type(func, v, types::I64) && is_type(func, arg, types::F64)).then_some(arg)
}

/// Constant I64 bits behind `v`, when `v` is defined by an `iconst`.
fn iconst_bits(func: &Function, v: Value) -> Option<u64> {
    let def = defining(func, v)?;
    match func.dfg.insts[def] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } if is_type(func, v, types::I64) => Some(imm.bits() as u64),
        _ => None,
    }
}

/// Rewrite the casts in `func`. Runs after the passes that match on I64 words.
pub(crate) fn keep_floats_in_registers(func: &mut Function) {
    let blocks: Vec<Block> = func.layout.blocks().collect();
    let any = blocks.iter().any(|&b| {
        func.layout
            .block_insts(b)
            .any(|i| as_cast(func, i).is_some_and(|(_, r)| is_type(func, r, types::F64)))
    });
    if !any {
        return;
    }
    retype_params(func, &blocks);
    fold_casts(func, &blocks);
}

/// An edge into a block that has parameters.
struct Edge {
    branch: Inst,
    from: Block,
    target: Block,
    args: Vec<Option<Value>>,
}

fn edges(func: &Function, blocks: &[Block]) -> Vec<Edge> {
    let mut out = Vec::new();
    for &b in blocks {
        for inst in func.layout.block_insts(b) {
            for dest in func.dfg.insts[inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                let target = dest.block(&func.dfg.value_lists);
                let args: Vec<Option<Value>> = dest
                    .args(&func.dfg.value_lists)
                    .map(|a| a.as_value().map(|v| func.dfg.resolve_aliases(v)))
                    .collect();
                if !args.is_empty() {
                    out.push(Edge {
                        branch: inst,
                        from: b,
                        target,
                        args,
                    });
                }
            }
        }
    }
    out
}

/// Turn I64 block parameters that only carry float bits into F64 parameters.
fn retype_params(func: &mut Function, blocks: &[Block]) {
    let Some(&entry) = blocks.first() else { return };
    let mut chosen: HashSet<Value> = HashSet::new();
    for &b in blocks {
        if b != entry {
            chosen.extend(
                func.dfg
                    .block_params(b)
                    .iter()
                    .copied()
                    .filter(|&p| is_type(func, p, types::I64)),
            );
        }
    }
    // a parameter used by anything but a cast to F64, a store of its word or
    // another parameter would need its word back, so it stays as it is
    let mut cast_to_float: HashSet<Value> = HashSet::new();
    for &b in blocks {
        if func.layout.is_cold(b) {
            continue;
        }
        for inst in func.layout.block_insts(b) {
            if let Some((arg, result)) = as_cast(func, inst) {
                if is_type(func, result, types::F64) {
                    cast_to_float.insert(arg);
                    continue;
                }
            }
            let stored = match func.dfg.insts[inst] {
                InstructionData::Store {
                    opcode: Opcode::Store,
                    args,
                    ..
                } => Some(func.dfg.resolve_aliases(args[0])),
                _ => None,
            };
            for (i, &arg) in func.dfg.inst_args(inst).iter().enumerate() {
                let arg = func.dfg.resolve_aliases(arg);
                if !(i == 0 && stored == Some(arg)) {
                    chosen.remove(&arg);
                }
            }
        }
    }
    let edges = edges(func, blocks);
    loop {
        let before = chosen.len();
        for Edge { from, target, args, .. } in &edges {
            let params = func.dfg.block_params(*target);
            for (i, arg) in args.iter().enumerate() {
                let Some(&param) = params.get(i) else { continue };
                let Some(arg) = *arg else {
                    chosen.remove(&param);
                    continue;
                };
                let from_cold = func.layout.is_cold(*from);
                let carries_float = from_cold
                    || chosen.contains(&arg)
                    || float_behind(func, arg).is_some()
                    || defining(func, arg).is_some_and(|d| {
                        matches!(
                            func.dfg.insts[d].opcode(),
                            Opcode::Iconst | Opcode::Load
                        )
                    });
                if !carries_float {
                    chosen.remove(&param);
                }
                // and the other way: a parameter handed to one that keeps
                // its word would have to be cast back on that edge
                if !chosen.contains(&param) && !from_cold && !func.layout.is_cold(*target) {
                    chosen.remove(&arg);
                }
            }
        }
        if chosen.len() == before {
            break;
        }
    }
    // keep only groups where a float operation really reads the value: walk
    // back from the parameters that are cast
    let mut wanted: HashSet<Value> = chosen
        .iter()
        .copied()
        .filter(|p| cast_to_float.contains(p))
        .collect();
    loop {
        let before = wanted.len();
        for Edge { target, args, .. } in &edges {
            let params = func.dfg.block_params(*target);
            for (i, arg) in args.iter().enumerate() {
                let (Some(&param), Some(arg)) = (params.get(i), *arg) else {
                    continue;
                };
                if !(chosen.contains(&param)) {
                    continue;
                }
                // connected parameters change type together or not at all
                if wanted.contains(&param) && chosen.contains(&arg) {
                    wanted.insert(arg);
                }
                if wanted.contains(&arg) {
                    wanted.insert(param);
                }
            }
        }
        if wanted.len() == before {
            break;
        }
    }
    if wanted.is_empty() {
        return;
    }

    let positions: HashMap<(Block, usize), Value> = blocks
        .iter()
        .flat_map(|&b| {
            func.dfg
                .block_params(b)
                .iter()
                .enumerate()
                .filter(|(_, p)| wanted.contains(p))
                .map(move |(i, &p)| ((b, i), p))
        })
        .collect();
    // cast each incoming word before its branch, then the parameter back at
    // the top of its block; `fold_casts` removes the pairs this makes
    let mut branches: Vec<Inst> = edges.iter().map(|e| e.branch).collect();
    branches.dedup();
    for inst in branches {
        let mut calls: Vec<(usize, usize, Value)> = Vec::new();
        for (d, dest) in func.dfg.insts[inst]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            .iter()
            .enumerate()
        {
            let target = dest.block(&func.dfg.value_lists);
            for (i, arg) in dest.args(&func.dfg.value_lists).enumerate() {
                if positions.contains_key(&(target, i)) {
                    if let Some(v) = arg.as_value() {
                        calls.push((d, i, v));
                    }
                }
            }
        }
        let mut casts: HashMap<(usize, usize), Value> = HashMap::new();
        for (d, i, v) in calls {
            let mut cur = FuncCursor::new(func).at_inst(inst);
            cur.use_srcloc(inst);
            let f = cur.ins().bitcast(types::F64, MemFlags::new(), v);
            casts.insert((d, i), f);
        }
        let dfg = &mut func.dfg;
        for (d, dest) in dfg.insts[inst]
            .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)
            .iter_mut()
            .enumerate()
        {
            let mut i = 0;
            dest.update_args(&mut dfg.value_lists, |arg| {
                let new = casts.get(&(d, i)).map_or(arg, |&f| BlockArg::Value(f));
                i += 1;
                new
            });
        }
    }
    for (&(block, _), &old) in &positions {
        let new = func.dfg.replace_block_param(old, types::F64);
        let mut cur = FuncCursor::new(func).at_first_insertion_point(block);
        let word = cur.ins().bitcast(types::I64, MemFlags::new(), new);
        func.dfg.change_to_alias(old, word);
    }
}

fn fold_casts(func: &mut Function, blocks: &[Block]) {
    let mut uses: HashMap<Value, usize> = HashMap::new();
    for &b in blocks {
        for inst in func.layout.block_insts(b) {
            for v in func.dfg.inst_values(inst) {
                *uses.entry(func.dfg.resolve_aliases(v)).or_insert(0) += 1;
            }
        }
    }
    for &b in blocks {
        let insts: Vec<Inst> = func.layout.block_insts(b).collect();
        for inst in insts {
            if let Some((word, result)) = as_cast(func, inst) {
                if !is_type(func, result, types::F64) || !is_type(func, word, types::I64) {
                    continue;
                }
                if let Some(float) = float_behind(func, word) {
                    func.dfg.clear_results(inst);
                    func.dfg.change_to_alias(result, float);
                    func.layout.remove_inst(inst);
                    continue;
                }
                if let Some(bits) = iconst_bits(func, word) {
                    let f = cranelift::codegen::ir::immediates::Ieee64::with_bits(bits);
                    func.dfg.clear_results(inst);
                    func.dfg.replace(inst).f64const(f);
                    let loaded = func.dfg.first_result(inst);
                    func.dfg.change_to_alias(result, loaded);
                    continue;
                }
                // a load or select whose word nothing else reads
                let Some(def) = defining(func, word) else { continue };
                if uses.get(&word) != Some(&1) {
                    continue;
                }
                if let InstructionData::Ternary {
                    opcode: Opcode::Select,
                    args: [cond, a, b],
                } = func.dfg.insts[def]
                {
                    enum FloatOrConst {
                        Float(Value),
                        Const(u64),
                    }
                    let arm_a = float_behind(func, a)
                        .map(FloatOrConst::Float)
                        .or_else(|| iconst_bits(func, a).map(FloatOrConst::Const));
                    let arm_b = float_behind(func, b)
                        .map(FloatOrConst::Float)
                        .or_else(|| iconst_bits(func, b).map(FloatOrConst::Const));
                    if let (Some(arm_a), Some(arm_b)) = (arm_a, arm_b) {
                        let fa = match arm_a {
                            FloatOrConst::Float(f) => f,
                            FloatOrConst::Const(bits) => {
                                let mut cur = FuncCursor::new(func).at_inst(def);
                                cur.use_srcloc(def);
                                cur.ins().f64const(
                                    cranelift::codegen::ir::immediates::Ieee64::with_bits(bits),
                                )
                            }
                        };
                        let fb = match arm_b {
                            FloatOrConst::Float(f) => f,
                            FloatOrConst::Const(bits) => {
                                let mut cur = FuncCursor::new(func).at_inst(def);
                                cur.use_srcloc(def);
                                cur.ins().f64const(
                                    cranelift::codegen::ir::immediates::Ieee64::with_bits(bits),
                                )
                            }
                        };
                        func.dfg.clear_results(inst);
                        func.layout.remove_inst(inst);
                        func.dfg.clear_results(def);
                        func.dfg.replace(def).select(cond, fa, fb);
                        let selected = func.dfg.first_result(def);
                        func.dfg.change_to_alias(result, selected);
                        continue;
                    }
                }
                if let InstructionData::Load {
                    opcode: Opcode::Load,
                    arg,
                    flags,
                    offset,
                } = func.dfg.insts[def]
                {
                    func.dfg.clear_results(inst);
                    func.layout.remove_inst(inst);
                    func.dfg.clear_results(def);
                    func.dfg
                        .replace(def)
                        .load(types::F64, flags, arg, offset);
                    let loaded = func.dfg.first_result(def);
                    func.dfg.change_to_alias(result, loaded);
                }
                continue;
            }
            if let InstructionData::Store {
                opcode: Opcode::Store,
                args,
                ..
            } = func.dfg.insts[inst]
            {
                if let Some(float) = float_behind(func, args[0]) {
                    func.dfg.inst_args_mut(inst)[0] = float;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift::codegen::settings;
    use cranelift::codegen::verify_function;
    use cranelift::prelude::*;

    fn verify(func: &Function) {
        let flags = settings::Flags::new(settings::builder());
        verify_function(func, &flags)
            .unwrap_or_else(|err| panic!("CLIF verification failed:\n{}\n{err}", func.display()));
    }

    /// `acc` goes round a loop as a word: `acc = bits(float(acc) + float(*p))`,
    /// and the exit returns the word. With `word_use`, the loop also adds one
    /// to the word itself and stores that.
    fn sum_loop(word_use: bool) -> (Function, Block) {
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.returns.push(AbiParam::new(types::F64));
        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let (entry, header, body, exit) = (
            b.create_block(),
            b.create_block(),
            b.create_block(),
            b.create_block(),
        );
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let (p, n) = (b.block_params(entry)[0], b.block_params(entry)[1]);
        let zero = b.ins().iconst(types::I64, 0);
        b.ins().jump(header, &[zero.into(), zero.into()]);
        let i = b.append_block_param(header, types::I64);
        let acc = b.append_block_param(header, types::I64);
        b.switch_to_block(header);
        let more = b.ins().icmp(IntCC::SignedLessThan, i, n);
        b.ins().brif(more, body, &[], exit, &[]);
        b.switch_to_block(body);
        let word = b.ins().load(types::I64, MemFlags::new(), p, 0);
        let x = b.ins().bitcast(types::F64, MemFlags::new(), word);
        let a = b.ins().bitcast(types::F64, MemFlags::new(), acc);
        let sum = b.ins().fadd(a, x);
        let next = b.ins().bitcast(types::I64, MemFlags::new(), sum);
        if word_use {
            let bumped = b.ins().iadd_imm(acc, 1);
            b.ins().store(MemFlags::new(), bumped, p, 8);
        }
        let i2 = b.ins().iadd_imm(i, 1);
        b.ins().jump(header, &[i2.into(), next.into()]);
        b.switch_to_block(exit);
        let out = b.ins().bitcast(types::F64, MemFlags::new(), acc);
        b.ins().return_(&[out]);
        b.seal_all_blocks();
        b.finalize();
        (func, header)
    }

    fn casts(func: &Function) -> usize {
        func.layout
            .blocks()
            .flat_map(|b| func.layout.block_insts(b))
            .filter(|&i| as_cast(func, i).is_some())
            .count()
    }

    #[test]
    fn a_loop_total_stays_a_float() {
        let (mut func, header) = sum_loop(false);
        verify(&func);
        keep_floats_in_registers(&mut func);
        verify(&func);
        let params = func.dfg.block_params(header);
        assert_eq!(func.dfg.value_type(params[0]), types::I64, "the counter");
        assert_eq!(func.dfg.value_type(params[1]), types::F64, "the total");
        let loads: Vec<_> = func
            .layout
            .blocks()
            .flat_map(|b| func.layout.block_insts(b))
            .filter(|&i| func.dfg.insts[i].opcode() == Opcode::Load)
            .map(|i| func.dfg.value_type(func.dfg.first_result(i)))
            .collect();
        assert_eq!(loads, [types::F64]);
    }

    #[test]
    fn a_word_that_is_also_read_as_one_keeps_its_type() {
        let (mut func, header) = sum_loop(true);
        let before = casts(&func);
        keep_floats_in_registers(&mut func);
        verify(&func);
        let total = func.dfg.block_params(header)[1];
        assert_eq!(func.dfg.value_type(total), types::I64);
        assert!(casts(&func) <= before);
    }

    #[test]
    fn folds_bitcast_of_iconst_and_select_to_float_ops() {
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::F64));
        func.signature.returns.push(AbiParam::new(types::F64));

        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);

        let x = b.block_params(entry)[0];
        let zero_bits = b.ins().iconst(types::I64, 0);
        let zero_f = b.ins().bitcast(types::F64, MemFlags::new(), zero_bits);
        let nonneg = b.ins().fcmp(FloatCC::GreaterThanOrEqual, x, zero_f);
        let sq = b.ins().sqrt(x);
        let sq_bits = b.ins().bitcast(types::I64, MemFlags::new(), sq);
        let nan_bits = b.ins().iconst(types::I64, 0x7ff8_0000_0000_0000_u64 as i64);
        let sel_bits = b.ins().select(nonneg, sq_bits, nan_bits);
        let out = b.ins().bitcast(types::F64, MemFlags::new(), sel_bits);
        b.ins().return_(&[out]);
        b.seal_all_blocks();
        b.finalize();

        verify(&func);
        keep_floats_in_registers(&mut func);
        verify(&func);

        let clif = format!("{}", func.display());
        assert!(
            clif.contains("select.f64") || clif.contains("f64const"),
            "expected float const/select in:\n{clif}"
        );
        // The return value should come directly from a float `select` without
        // a trailing `bitcast.f64`.
        let ret_inst = func.layout.last_inst(entry).unwrap();
        let ret_val = func.dfg.resolve_aliases(func.dfg.inst_args(ret_inst)[0]);
        let ret_def = defining(&func, ret_val).expect("return value defined by inst");
        assert_eq!(func.dfg.insts[ret_def].opcode(), Opcode::Select);
        assert_eq!(func.dfg.value_type(ret_val), types::F64);
    }
}
