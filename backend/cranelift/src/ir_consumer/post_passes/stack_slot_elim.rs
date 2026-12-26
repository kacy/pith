//! Eliminates dead stores and forwards same-block loads on non-escaping stack
//! slots (`closure_stack`, `tuple_stack`) after small-function inlining.
//!
//! When a `closure_stack` is created inside a loop and its lambda body is
//! inlined into the same function, the stack slot's address no longer escapes
//! to any call. The lambda's capture load (`CLOSURE_ENV_OFFSET + slot * 8`) can
//! be forwarded directly from the preceding store in the same block, and the
//! seven header-initialization stores (`magic`, `func_ptr`, `ref_count`,
//! `env_tags`, `cycle_flags`, `overflow`) that nothing reads become provably
//! dead and are removed.

use cranelift::codegen::dominator_tree::DominatorTree;
use cranelift::codegen::flowgraph::ControlFlowGraph;
use cranelift::codegen::ir::{Block, Function, Inst, InstructionData, Opcode, StackSlot, Type, Value};
use std::collections::{HashMap, HashSet};

fn load_width(opcode: Opcode, ty: Type) -> Option<u32> {
    match opcode {
        Opcode::Load => Some(ty.bytes()),
        Opcode::Uload8 | Opcode::Sload8 => Some(1),
        Opcode::Uload16 | Opcode::Sload16 => Some(2),
        Opcode::Uload32 | Opcode::Sload32 => Some(4),
        _ => None,
    }
}

fn store_width(opcode: Opcode, ty: Type) -> Option<u32> {
    match opcode {
        Opcode::Store => Some(ty.bytes()),
        Opcode::Istore8 => Some(1),
        Opcode::Istore16 => Some(2),
        Opcode::Istore32 => Some(4),
        _ => None,
    }
}

#[inline]
fn ranges_overlap(a_off: i32, a_len: u32, b_off: i32, b_len: u32) -> bool {
    let a_start = i64::from(a_off);
    let a_end = a_start + i64::from(a_len);
    let b_start = i64::from(b_off);
    let b_end = b_start + i64::from(b_len);
    a_start < b_end && b_start < a_end
}

/// Merge straight-line single-predecessor `jump B(args...)` blocks created by
/// Cranelift's inliner back into their predecessor block so e-graph CSE and
/// register allocation see one contiguous loop body instead of a chain of
/// pass-through blocks.
pub(crate) fn merge_single_pred_jumps(func: &mut Function) {
    let Some(entry) = func.layout.entry_block() else {
        return;
    };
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

    let mut merged_any = false;
    let blocks: Vec<Block> = func.layout.blocks().collect();
    for a in blocks {
        if !func.layout.is_block_inserted(a) {
            continue;
        }
        loop {
            let Some(term) = func.layout.last_inst(a) else {
                break;
            };
            let InstructionData::Jump {
                opcode: Opcode::Jump,
                destination,
            } = func.dfg.insts[term]
            else {
                break;
            };
            let b = destination.block(&func.dfg.value_lists);
            if b == a || b == entry || !func.layout.is_block_inserted(b) {
                break;
            }
            if pred_edges.get(&b).copied() != Some(1) {
                break;
            }
            let args: Option<Vec<Value>> = destination
                .args(&func.dfg.value_lists)
                .map(|arg| arg.as_value().map(|v| func.dfg.resolve_aliases(v)))
                .collect();
            let Some(args) = args else {
                break;
            };
            let params: Vec<Value> = func.dfg.block_params(b).to_vec();
            if params.len() != args.len() {
                break;
            }
            if params.iter().zip(&args).any(|(p, a_val)| p == a_val) {
                break;
            }

            func.layout.remove_inst(term);
            for (p, a_val) in params.into_iter().zip(args) {
                func.dfg.remove_block_param(p);
                func.dfg.change_to_alias(p, a_val);
            }
            while let Some(inst) = func.layout.first_inst(b) {
                func.layout.remove_inst(inst);
                func.layout.append_inst(inst, a);
            }
            func.layout.remove_block(b);
            merged_any = true;
        }
    }
    if merged_any {
        func.dfg.resolve_all_aliases();
    }
}

#[derive(Clone, Copy)]
struct SlotStore {
    slot: StackSlot,
    opcode: Opcode,
    offset: i32,
    width: u32,
    val: Value,
    val_ty: Type,
}

#[derive(Clone, Copy)]
struct SlotLoad {
    slot: StackSlot,
    opcode: Opcode,
    offset: i32,
    width: u32,
    res: Value,
    res_ty: Type,
}

fn decode_non_escaped_store(
    func: &Function,
    inst: Inst,
    addr_slot: &HashMap<Value, StackSlot>,
    non_escaped: &HashSet<StackSlot>,
) -> Option<SlotStore> {
    let InstructionData::Store { opcode, offset, .. } = func.dfg.insts[inst] else {
        return None;
    };
    let args = func.dfg.inst_args(inst);
    let val = func.dfg.resolve_aliases(args[0]);
    let addr = func.dfg.resolve_aliases(args[1]);
    let &slot = addr_slot.get(&addr)?;
    if !non_escaped.contains(&slot) {
        return None;
    }
    let val_ty = func.dfg.value_type(val);
    let width = store_width(opcode, val_ty)?;
    Some(SlotStore {
        slot,
        opcode,
        offset: i32::from(offset),
        width,
        val,
        val_ty,
    })
}

fn decode_non_escaped_load(
    func: &Function,
    inst: Inst,
    addr_slot: &HashMap<Value, StackSlot>,
    non_escaped: &HashSet<StackSlot>,
) -> Option<SlotLoad> {
    let InstructionData::Load { opcode, offset, .. } = func.dfg.insts[inst] else {
        return None;
    };
    let addr = func.dfg.resolve_aliases(func.dfg.inst_args(inst)[0]);
    let &slot = addr_slot.get(&addr)?;
    if !non_escaped.contains(&slot) {
        return None;
    }
    let res = func.dfg.inst_results(inst)[0];
    let res_ty = func.dfg.value_type(res);
    let width = load_width(opcode, res_ty)?;
    Some(SlotLoad {
        slot,
        opcode,
        offset: i32::from(offset),
        width,
        res,
        res_ty,
    })
}

fn forward_load(func: &mut Function, inst: Inst, res: Value, stored_val: Value) {
    let resolved = func.dfg.resolve_aliases(stored_val);
    func.dfg.clear_results(inst);
    func.dfg.change_to_alias(res, resolved);
    func.layout.remove_inst(inst);
}

struct StackAddrInfo {
    addr_slot: HashMap<Value, StackSlot>,
    addr_def_block: HashMap<Value, Block>,
    addr_insts: HashMap<StackSlot, Vec<Inst>>,
    escaped: HashSet<StackSlot>,
}

fn collect_stack_addrs(func: &Function) -> StackAddrInfo {
    let mut addr_slot: HashMap<Value, StackSlot> = HashMap::new();
    let mut addr_def_block: HashMap<Value, Block> = HashMap::new();
    let mut addr_insts: HashMap<StackSlot, Vec<Inst>> = HashMap::new();
    let mut escaped: HashSet<StackSlot> = HashSet::new();

    for block in func.layout.blocks() {
        for inst in func.layout.block_insts(block) {
            match func.dfg.insts[inst] {
                InstructionData::StackLoad {
                    opcode: Opcode::StackAddr,
                    stack_slot,
                    offset,
                } => {
                    let results = func.dfg.inst_results(inst);
                    if i32::from(offset) == 0 && results.len() == 1 {
                        addr_slot.insert(results[0], stack_slot);
                        addr_def_block.insert(results[0], block);
                        addr_insts.entry(stack_slot).or_default().push(inst);
                    } else {
                        escaped.insert(stack_slot);
                    }
                }
                InstructionData::StackLoad { stack_slot, .. }
                | InstructionData::StackStore { stack_slot, .. } => {
                    escaped.insert(stack_slot);
                }
                _ => {}
            }
        }
    }
    StackAddrInfo {
        addr_slot,
        addr_def_block,
        addr_insts,
        escaped,
    }
}

/// Mark any slot whose address is passed to a call, non-trivial branch/jump
/// block parameter, return, arithmetic, or stored as a value into memory.
fn find_non_escaped_slots(func: &Function, info: &mut StackAddrInfo) -> HashSet<StackSlot> {
    let mark_if_addr = |val: Value, escaped: &mut HashSet<StackSlot>| {
        let v = func.dfg.resolve_aliases(val);
        if let Some(&ss) = info.addr_slot.get(&v) {
            escaped.insert(ss);
        }
    };
    for block in func.layout.blocks() {
        for inst in func.layout.block_insts(block) {
            let dests = func.dfg.insts[inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
            for dest in dests {
                for arg in dest.args(&func.dfg.value_lists) {
                    if let Some(v) = arg.as_value() {
                        mark_if_addr(v, &mut info.escaped);
                    }
                }
            }

            let data = func.dfg.insts[inst];
            let args = func.dfg.inst_args(inst);
            match data {
                InstructionData::Load {
                    opcode, offset, ..
                } if args.len() == 1 => {
                    let addr = func.dfg.resolve_aliases(args[0]);
                    if let Some(&ss) = info.addr_slot.get(&addr) {
                        let res_ty = func.dfg.value_type(func.dfg.inst_results(inst)[0]);
                        if i32::from(offset) < 0 || load_width(opcode, res_ty).is_none() {
                            info.escaped.insert(ss);
                        }
                    }
                }
                InstructionData::Store { opcode, offset, .. } if args.len() == 2 => {
                    let val = func.dfg.resolve_aliases(args[0]);
                    let addr = func.dfg.resolve_aliases(args[1]);
                    // Storing the stack address itself escapes it.
                    if let Some(&ss) = info.addr_slot.get(&val) {
                        info.escaped.insert(ss);
                    }
                    if let Some(&ss) = info.addr_slot.get(&addr) {
                        let val_ty = func.dfg.value_type(val);
                        if i32::from(offset) < 0 || store_width(opcode, val_ty).is_none() {
                            info.escaped.insert(ss);
                        }
                    }
                }
                _ => {
                    for &arg in args {
                        mark_if_addr(arg, &mut info.escaped);
                    }
                }
            }
        }
    }

    info.addr_insts
        .keys()
        .copied()
        .filter(|ss| !info.escaped.contains(ss))
        .collect()
}

/// Pass 1: store-to-load forwarding within a basic block and across
/// single-predecessor CFG edges.
fn forward_local_and_single_pred_stores(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    domtree: &DominatorTree,
    addr_slot: &HashMap<Value, StackSlot>,
    non_escaped: &HashSet<StackSlot>,
) -> bool {
    let rpo: Vec<Block> = domtree.cfg_rpo().copied().collect();
    type StoreMap = HashMap<(StackSlot, i32, u32), (Value, Type)>;
    let mut exit_stores: HashMap<Block, StoreMap> = HashMap::new();
    let mut forwarded = false;

    for block in rpo {
        let mut preds = cfg.pred_iter(block);
        let mut last_store: StoreMap = match (preds.next(), preds.next()) {
            (Some(only_pred), None) if only_pred.block != block => {
                exit_stores.get(&only_pred.block).cloned().unwrap_or_default()
            }
            _ => HashMap::new(),
        };
        let insts: Vec<Inst> = func.layout.block_insts(block).collect();
        for inst in insts {
            if let Some(st) = decode_non_escaped_store(func, inst, addr_slot, non_escaped) {
                last_store.retain(|&(s2, off2, sz2), _| {
                    s2 != st.slot || !ranges_overlap(st.offset, st.width, off2, sz2)
                });
                if st.opcode == Opcode::Store {
                    last_store.insert((st.slot, st.offset, st.width), (st.val, st.val_ty));
                }
            } else if let Some(ld) = decode_non_escaped_load(func, inst, addr_slot, non_escaped) {
                if ld.opcode == Opcode::Load {
                    if let Some(&(stored_val, stored_ty)) =
                        last_store.get(&(ld.slot, ld.offset, ld.width))
                    {
                        if stored_ty == ld.res_ty {
                            forward_load(func, inst, ld.res, stored_val);
                            forwarded = true;
                        }
                    }
                }
            }
        }
        exit_stores.insert(block, last_store);
    }
    forwarded
}

/// Pass 1b: single-dominating-store forwarding across blocks (e.g., a
/// `closure_stack` built once before a loop and read inside the loop).
fn forward_single_dominating_stores(
    func: &mut Function,
    domtree: &DominatorTree,
    addr_slot: &HashMap<Value, StackSlot>,
    non_escaped: &HashSet<StackSlot>,
) -> bool {
    let mut slot_stores: HashMap<StackSlot, Vec<(Block, SlotStore)>> = HashMap::new();
    for block in func.layout.blocks() {
        for inst in func.layout.block_insts(block) {
            if let Some(st) = decode_non_escaped_store(func, inst, addr_slot, non_escaped) {
                slot_stores.entry(st.slot).or_default().push((block, st));
            }
        }
    }
    if slot_stores.is_empty() {
        return false;
    }

    let mut forwarded = false;
    let blocks: Vec<Block> = func.layout.blocks().collect();
    for block in blocks {
        let insts: Vec<Inst> = func.layout.block_insts(block).collect();
        for inst in insts {
            let Some(ld) = decode_non_escaped_load(func, inst, addr_slot, non_escaped) else {
                continue;
            };
            if ld.opcode != Opcode::Load {
                continue;
            }
            let Some(stores) = slot_stores.get(&ld.slot) else {
                continue;
            };
            let mut overlapping = stores
                .iter()
                .filter(|&&(_, st)| ranges_overlap(ld.offset, ld.width, st.offset, st.width));
            let Some(&(s_block, st)) = overlapping.next() else {
                continue;
            };
            if overlapping.next().is_some() {
                continue;
            }
            if st.opcode == Opcode::Store
                && st.offset == ld.offset
                && st.width == ld.width
                && st.val_ty == ld.res_ty
                && s_block != block
                && domtree.dominates(s_block, block, &func.layout)
            {
                forward_load(func, inst, ld.res, st.val);
                forwarded = true;
            }
        }
    }
    forwarded
}

/// Pass 2 & 3: remove stores whose written range is never loaded, then remove
/// unused `stack_addr` instructions for slots with no remaining loads/stores.
fn remove_dead_stores_and_addrs(
    func: &mut Function,
    addr_slot: &HashMap<Value, StackSlot>,
    addr_insts: &HashMap<StackSlot, Vec<Inst>>,
    non_escaped: &HashSet<StackSlot>,
) {
    let mut loaded_ranges: HashMap<StackSlot, Vec<(i32, u32)>> = HashMap::new();
    for block in func.layout.blocks() {
        for inst in func.layout.block_insts(block) {
            if let Some(ld) = decode_non_escaped_load(func, inst, addr_slot, non_escaped) {
                loaded_ranges
                    .entry(ld.slot)
                    .or_default()
                    .push((ld.offset, ld.width));
            }
        }
    }

    let mut live_stores: HashSet<StackSlot> = HashSet::new();
    let mut dead_insts: Vec<Inst> = Vec::new();
    for block in func.layout.blocks() {
        for inst in func.layout.block_insts(block) {
            if let Some(st) = decode_non_escaped_store(func, inst, addr_slot, non_escaped) {
                let read = loaded_ranges.get(&st.slot).is_some_and(|ranges| {
                    ranges
                        .iter()
                        .any(|&(l_off, l_sz)| ranges_overlap(st.offset, st.width, l_off, l_sz))
                });
                if read {
                    live_stores.insert(st.slot);
                } else {
                    dead_insts.push(inst);
                }
            }
        }
    }

    for inst in dead_insts {
        func.layout.remove_inst(inst);
    }
    for &ss in non_escaped {
        if !loaded_ranges.contains_key(&ss) && !live_stores.contains(&ss) {
            if let Some(insts) = addr_insts.get(&ss) {
                for &inst in insts {
                    func.layout.remove_inst(inst);
                }
            }
        }
    }
}

/// Forward same-block stores to loads and eliminate unread stores on stack
/// slots whose addresses never escape this function.
pub(crate) fn elim_dead_stack_slots(func: &mut Function) {
    if func.sized_stack_slots.is_empty() {
        return;
    }
    func.dfg.resolve_all_aliases();

    let mut info = collect_stack_addrs(func);
    if info.addr_slot.is_empty() {
        return;
    }

    let cfg = ControlFlowGraph::with_function(func);
    let domtree = DominatorTree::with_function(func, &cfg);

    // Fold trivial / loop-invariant block parameters whose sole non-self
    // incoming value is a dominating `StackAddr`.
    fold_trivial_stack_addr_block_params(func, &domtree, &info.addr_slot, &info.addr_def_block);

    let non_escaped = find_non_escaped_slots(func, &mut info);
    if non_escaped.is_empty() {
        return;
    }

    let mut forwarded = forward_local_and_single_pred_stores(
        func,
        &cfg,
        &domtree,
        &info.addr_slot,
        &non_escaped,
    );
    forwarded |= forward_single_dominating_stores(func, &domtree, &info.addr_slot, &non_escaped);
    if forwarded {
        func.dfg.resolve_all_aliases();
    }

    remove_dead_stores_and_addrs(func, &info.addr_slot, &info.addr_insts, &non_escaped);
}

/// Replace any non-entry block parameter whose every non-self incoming argument
/// is the same dominating `StackAddr` value, removing the redundant parameter
/// and its corresponding branch arguments across all predecessors.
fn fold_trivial_stack_addr_block_params(
    func: &mut Function,
    domtree: &DominatorTree,
    addr_slot: &HashMap<Value, StackSlot>,
    addr_def_block: &HashMap<Value, Block>,
) {
    let Some(entry) = func.layout.entry_block() else {
        return;
    };
    // CFG edges do not change when removing block parameters, so collect
    // incoming branch instructions once before the fixed-point loop.
    let mut incoming_insts: HashMap<Block, Vec<Inst>> = HashMap::new();
    for block in func.layout.blocks() {
        for inst in func.layout.block_insts(block) {
            let dests = func.dfg.insts[inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
            for dest in dests {
                let target = dest.block(&func.dfg.value_lists);
                let list = incoming_insts.entry(target).or_default();
                if list.last().copied() != Some(inst) {
                    list.push(inst);
                }
            }
        }
    }
    let blocks: Vec<Block> = func.layout.blocks().collect();

    loop {
        let mut changed = false;
        for &block in &blocks {
            if block == entry || !domtree.is_reachable(block) {
                continue;
            }
            let num_params = func.dfg.num_block_params(block);
            if num_params == 0 {
                continue;
            }
            let Some(pred_insts) = incoming_insts.get(&block) else {
                continue;
            };
            if pred_insts.is_empty() {
                continue;
            }

            // Walk indices in reverse so removing a parameter does not shift
            // lower indices on the same block.
            for ix in (0..num_params).rev() {
                let bp = func.dfg.block_params(block)[ix];
                let mut sole_src: Option<Value> = None;
                let mut uniform = true;
                for &pinst in pred_insts {
                    let dests = func.dfg.insts[pinst]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                    for dest in dests {
                        if dest.block(&func.dfg.value_lists) != block {
                            continue;
                        }
                        let Some(arg_val) = dest
                            .args(&func.dfg.value_lists)
                            .nth(ix)
                            .and_then(|a| a.as_value())
                        else {
                            uniform = false;
                            break;
                        };
                        let resolved = func.dfg.resolve_aliases(arg_val);
                        if resolved == bp {
                            continue;
                        }
                        match sole_src {
                            None => sole_src = Some(resolved),
                            Some(prev) if prev == resolved => {}
                            Some(_) => {
                                uniform = false;
                                break;
                            }
                        }
                    }
                    if !uniform {
                        break;
                    }
                }
                if !uniform {
                    continue;
                }
                let Some(src) = sole_src else {
                    continue;
                };
                if !addr_slot.contains_key(&src) {
                    continue;
                }
                let Some(&src_block) = addr_def_block.get(&src) else {
                    continue;
                };
                if !domtree.dominates(src_block, block, &func.layout) {
                    continue;
                }

                // Remove argument `ix` from every predecessor edge targeting `block`.
                let dfg = &mut func.dfg;
                for &pinst in pred_insts {
                    let dests = dfg.insts[pinst].branch_destination_mut(
                        &mut dfg.jump_tables,
                        &mut dfg.exception_tables,
                    );
                    for dest in dests {
                        if dest.block(&dfg.value_lists) == block {
                            dest.remove(ix, &mut dfg.value_lists);
                        }
                    }
                }
                dfg.remove_block_param(bp);
                dfg.change_to_alias(bp, src);
                changed = true;
            }
        }

        if changed {
            func.dfg.resolve_all_aliases();
        } else {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift::prelude::*;

    fn count_op(func: &Function, op: Opcode) -> usize {
        let mut n = 0;
        for b in func.layout.blocks() {
            for inst in func.layout.block_insts(b) {
                if func.dfg.insts[inst].opcode() == op {
                    n += 1;
                }
            }
        }
        n
    }

    #[test]
    fn forwards_and_removes_non_escaping_stack_slot() {
        let mut sig = Signature::new(isa::CallConv::SystemV);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(
            cranelift::codegen::ir::UserFuncName::user(0, 0),
            sig,
        );
        let mut fb_ctx = FunctionBuilderContext::new();
        {
            let mut b = FunctionBuilder::new(&mut func, &mut fb_ctx);
            let entry = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.switch_to_block(entry);
            b.seal_block(entry);
            let x = b.block_params(entry)[0];
            let ss = b.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                64,
                3,
            ));
            let addr = b.ins().stack_addr(types::I64, ss, 0);
            let magic = b.ins().iconst(types::I32, 0x5043_4c53);
            b.ins().store(MemFlags::trusted(), magic, addr, 0);
            b.ins().store(MemFlags::new(), x, addr, 24);
            let loaded = b.ins().load(types::I64, MemFlags::new(), addr, 24);
            let sum = b.ins().iadd(loaded, x);
            b.ins().return_(&[sum]);
            b.finalize();
        }
        assert_eq!(count_op(&func, Opcode::Store), 2);
        assert_eq!(count_op(&func, Opcode::Load), 1);
        assert_eq!(count_op(&func, Opcode::StackAddr), 1);

        elim_dead_stack_slots(&mut func);

        assert_eq!(count_op(&func, Opcode::Store), 0);
        assert_eq!(count_op(&func, Opcode::Load), 0);
        assert_eq!(count_op(&func, Opcode::StackAddr), 0);
    }

    #[test]
    fn preserves_escaped_stack_slot_passed_as_branch_arg() {
        let mut sig = Signature::new(isa::CallConv::SystemV);
        sig.params.push(AbiParam::new(types::I64));
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(
            cranelift::codegen::ir::UserFuncName::user(0, 1),
            sig,
        );
        let mut fb_ctx = FunctionBuilderContext::new();
        {
            let mut b = FunctionBuilder::new(&mut func, &mut fb_ctx);
            let entry = b.create_block();
            let left = b.create_block();
            let right = b.create_block();
            let next = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.append_block_param(next, types::I64);
            b.switch_to_block(entry);
            let cond = b.block_params(entry)[0];
            let other_ptr = b.block_params(entry)[1];
            let ss = b.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                32,
                3,
            ));
            let addr = b.ins().stack_addr(types::I64, ss, 0);
            b.ins().store(MemFlags::trusted(), cond, addr, 0);
            b.ins().brif(cond, left, &[], right, &[]);
            b.switch_to_block(left);
            b.ins()
                .jump(next, &[cranelift::codegen::ir::BlockArg::Value(addr)]);
            b.switch_to_block(right);
            b.ins()
                .jump(next, &[cranelift::codegen::ir::BlockArg::Value(other_ptr)]);
            b.switch_to_block(next);
            let p = b.block_params(next)[0];
            let v = b.ins().load(types::I64, MemFlags::trusted(), p, 0);
            b.ins().return_(&[v]);
            b.seal_all_blocks();
            b.finalize();
        }
        elim_dead_stack_slots(&mut func);
        assert_eq!(count_op(&func, Opcode::Store), 1);
        assert_eq!(count_op(&func, Opcode::Load), 1);
    }

    #[test]
    fn folds_trivial_loop_invariant_stack_addr_block_param() {
        let mut sig = Signature::new(isa::CallConv::SystemV);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(
            cranelift::codegen::ir::UserFuncName::user(0, 2),
            sig,
        );
        let mut fb_ctx = FunctionBuilderContext::new();
        {
            let mut b = FunctionBuilder::new(&mut func, &mut fb_ctx);
            let entry = b.create_block();
            let loop_hdr = b.create_block();
            let loop_body = b.create_block();
            let exit = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.append_block_param(loop_hdr, types::I64);
            b.append_block_param(loop_hdr, types::I64);
            b.switch_to_block(entry);
            let x = b.block_params(entry)[0];
            let ss = b.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                64,
                3,
            ));
            let addr = b.ins().stack_addr(types::I64, ss, 0);
            let magic = b.ins().iconst(types::I32, 0x5043_4c53);
            b.ins().store(MemFlags::trusted(), magic, addr, 0);
            b.ins().store(MemFlags::new(), x, addr, 24);
            let zero = b.ins().iconst(types::I64, 0);
            b.ins().jump(
                loop_hdr,
                &[
                    cranelift::codegen::ir::BlockArg::Value(zero),
                    cranelift::codegen::ir::BlockArg::Value(addr),
                ],
            );
            b.switch_to_block(loop_hdr);
            let acc = b.block_params(loop_hdr)[0];
            let hdr_addr = b.block_params(loop_hdr)[1];
            let cmp = b.ins().icmp_imm(IntCC::SignedLessThan, acc, 8);
            b.ins().brif(cmp, loop_body, &[], exit, &[]);
            b.switch_to_block(loop_body);
            let cap = b.ins().load(types::I64, MemFlags::new(), hdr_addr, 24);
            let next_acc = b.ins().iadd(acc, cap);
            b.ins().jump(
                loop_hdr,
                &[
                    cranelift::codegen::ir::BlockArg::Value(next_acc),
                    cranelift::codegen::ir::BlockArg::Value(hdr_addr),
                ],
            );
            b.switch_to_block(exit);
            b.ins().return_(&[acc]);
            b.seal_all_blocks();
            b.finalize();
        }
        elim_dead_stack_slots(&mut func);
        assert_eq!(count_op(&func, Opcode::Store), 0);
        assert_eq!(count_op(&func, Opcode::Load), 0);
        assert_eq!(count_op(&func, Opcode::StackAddr), 0);
    }

    #[test]
    fn merges_single_predecessor_jump_chain_with_block_params() {
        let mut sig = Signature::new(isa::CallConv::SystemV);
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(
            cranelift::codegen::ir::UserFuncName::user(0, 3),
            sig,
        );
        let mut fb_ctx = FunctionBuilderContext::new();
        {
            let mut b = FunctionBuilder::new(&mut func, &mut fb_ctx);
            let entry = b.create_block();
            let mid = b.create_block();
            let tail = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.append_block_param(mid, types::I64);
            b.append_block_param(tail, types::I64);
            b.switch_to_block(entry);
            let x = b.block_params(entry)[0];
            let a = b.ins().iadd_imm(x, 1);
            b.ins()
                .jump(mid, &[cranelift::codegen::ir::BlockArg::Value(a)]);
            b.switch_to_block(mid);
            let p1 = b.block_params(mid)[0];
            let c = b.ins().iadd_imm(p1, 2);
            b.ins()
                .jump(tail, &[cranelift::codegen::ir::BlockArg::Value(c)]);
            b.switch_to_block(tail);
            let p2 = b.block_params(tail)[0];
            b.ins().return_(&[p2]);
            b.seal_all_blocks();
            b.finalize();
        }
        assert_eq!(func.layout.blocks().count(), 3);
        merge_single_pred_jumps(&mut func);
        assert_eq!(func.layout.blocks().count(), 1);
        assert_eq!(count_op(&func, Opcode::Jump), 0);
    }
}
