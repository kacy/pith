//! Moves list header reads out of loops that cannot change a list.
//!
//! `xs[i]`, `xs[i] = v` and `xs.len()` read the list's header (magic word,
//! element size, length, data pointer) on every use. Cranelift hoists only
//! loads it may treat as constant for the whole function, and a list header
//! is not: a push changes its length and data pointer. Only the runtime
//! changes a header, though, and always inside a call, so in a loop that
//! makes no calls every header read gives the same answer on each pass. This
//! pass moves those reads, and the address arithmetic they need, to the block
//! that enters the loop. Cranelift's own loop-invariant motion then lifts the
//! checks built on them.
//!
//! The header reads are marked with `HEADER_FLAGS`: they cannot trap, because
//! the codegen points them at mapped memory whatever the handle holds, so
//! running one before its guard is safe. Some runtime calls are known to
//! leave every list header alone (see `keep_calls`), and a loop may make
//! those.

use cranelift::codegen::cursor::{Cursor, FuncCursor};
use cranelift::codegen::dominator_tree::DominatorTree;
use cranelift::codegen::flowgraph::ControlFlowGraph;
use cranelift::codegen::ir::{
    AliasRegion, Block, ExternalName, Function, Inst, InstructionData, MemFlags, Opcode,
    UserExternalName, Value, ValueDef,
};
use cranelift::codegen::loop_analysis::{Loop, LoopAnalysis};
use std::collections::{HashMap, HashSet};

/// The flags the codegen puts on a list or bytes header read, and the mark
/// this pass looks for. The table region keeps Cranelift's redundant-load pass
/// from treating element stores as writes to a header while still letting
/// releasing calls (`pith_bytes_release`, etc.) invalidate stale handles.
///
/// Deliberately omits `notrap` and `can_move`: header probes read from handles
/// that may only be valid inside a dominating branch (e.g. `Result[Bytes, String]`
/// `Ok` arm), so Cranelift's e-graph must never speculatively hoist them above
/// dominating guards. Only `hoist_list_headers` moves them, and only from
/// blocks guaranteed to execute unconditionally on every loop entry.
pub(crate) const HEADER_FLAGS: MemFlags =
    MemFlags::new().with_alias_region(Some(AliasRegion::Table));

/// Hoist the list header reads in `func`'s loops that call nothing outside
/// `keep_calls`, the module indexes of runtime functions that never change a
/// list header.
pub(crate) fn hoist_list_headers(func: &mut Function, keep_calls: &[u32]) {
    func.dfg.resolve_all_aliases();
    let cfg = ControlFlowGraph::with_function(func);
    let domtree = DominatorTree::with_function(func, &cfg);
    let mut loops = LoopAnalysis::new();
    loops.compute(func, &cfg, &domtree);
    let rpo: Vec<Block> = domtree.cfg_rpo().copied().collect();
    let body = |lp: Loop| -> Vec<Block> {
        rpo.iter()
            .copied()
            .filter(|&b| loops.is_in_loop(b, lp))
            .collect()
    };

    // inner loops first, so a read lifted out of an inner loop can then be
    // lifted out of the loop around it
    let mut order: Vec<Loop> = loops.loops().collect();
    order.sort_by_key(|&lp| std::cmp::Reverse(loops.loop_level(loops.loop_header(lp)).level()));
    for lp in order {
        let blocks = body(lp);
        let Some(entry) = single_entry(func, &cfg, &loops, lp) else {
            continue;
        };
        if blocks.iter().any(|&b| calls_out(func, b, keep_calls)) {
            continue;
        }
        let Some(at) = func.layout.last_inst(entry) else {
            continue;
        };
        let copies = loop_copies(func, &cfg, &blocks);
        // Only hoist from blocks guaranteed to execute unconditionally on every
        // entry to `lp` (the header and any straight-line unconditional-jump
        // chain inside `lp` starting from it). Never hoist speculatively out of
        // conditionally executed branches or zero-trip loop bodies.
        let guaranteed = guaranteed_entry_blocks(func, &loops, lp);
        let mut hoist = Hoist {
            func: &mut *func,
            loops: &loops,
            lp,
            at,
            copies,
        };
        'blocks: for block in guaranteed {
            let insts: Vec<Inst> = hoist.func.layout.block_insts(block).collect();
            for inst in insts {
                if is_header_read(hoist.func, inst) {
                    if !hoist.try_inst(inst) {
                        // This header read stayed in the block and may trap, so
                        // do not hoist any later header read past it.
                        break 'blocks;
                    }
                    continue;
                }
                let op = hoist.func.dfg.insts[inst].opcode();
                if op == Opcode::Jump {
                    break;
                }
                if op.can_trap() || op.is_call() || op.is_branch() || op.is_terminator() {
                    break 'blocks;
                }
            }
        }
    }
}

/// Blocks inside `lp` that execute unconditionally on every entry to `lp`
/// before any conditional branch or exit.
fn guaranteed_entry_blocks(func: &Function, loops: &LoopAnalysis, lp: Loop) -> Vec<Block> {
    let mut out = Vec::new();
    let mut visited = HashSet::new();
    let mut cur = loops.loop_header(lp);
    while loops.is_in_loop(cur, lp) && visited.insert(cur) {
        out.push(cur);
        // Stop if this block can trap/call before its terminator, or if its
        // terminator is not an unconditional `jump` to a single successor.
        let mut can_fallthrough = true;
        let mut next_block = None;
        for inst in func.layout.block_insts(cur) {
            let data = &func.dfg.insts[inst];
            let op = data.opcode();
            if op == Opcode::Jump {
                let dests = data.branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                if dests.len() == 1 {
                    next_block = Some(dests[0].block(&func.dfg.value_lists));
                }
                break;
            }
            if op.is_branch() || op.is_terminator() || op.can_trap() || op.is_call() {
                can_fallthrough = false;
                break;
            }
        }
        if !can_fallthrough {
            break;
        }
        match next_block {
            Some(nb) => cur = nb,
            None => break,
        }
    }
    out
}

/// Inside a loop, a variable the loop never assigns is still a parameter of
/// the loop's blocks, passed around unchanged. Map each such parameter to
/// the one value it always holds, so the pass sees a list the loop only
/// reads as defined outside it. Cranelift's constant-phi removal does this
/// only for values that never change anywhere in the function, and misses a
/// list an outer loop reassigns. Only the instructions the pass moves are
/// rewritten: rewriting every use stretches live ranges in loops it cannot
/// help, and costs registers there.
fn loop_copies(
    func: &Function,
    cfg: &ControlFlowGraph,
    blocks: &[Block],
) -> HashMap<Value, Value> {
    #[derive(Clone, Copy, PartialEq)]
    enum Seen {
        One(Value),
        Many,
    }
    let in_loop: HashSet<Block> = blocks.iter().copied().collect();
    let params: HashSet<Value> = blocks
        .iter()
        .flat_map(|&b| func.dfg.block_params(b).iter().copied())
        .collect();

    // every edge into a block of the loop, as (parameter, argument) pairs.
    // Walk only predecessor instructions of loop blocks rather than every
    // block in the function.
    let mut edges: Vec<(Value, Option<Value>)> = Vec::new();
    let mut visited_preds: HashSet<Inst> = HashSet::new();
    for &loop_block in blocks {
        for pred in cfg.pred_iter(loop_block) {
            if !visited_preds.insert(pred.inst) {
                continue;
            }
            let dests = func.dfg.insts[pred.inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
            for dest in dests {
                let target = dest.block(&func.dfg.value_lists);
                if !in_loop.contains(&target) {
                    continue;
                }
                let formals = func.dfg.block_params(target);
                for (formal, arg) in formals.iter().zip(dest.args(&func.dfg.value_lists)) {
                    let arg = arg.as_value().map(|v| func.dfg.resolve_aliases(v));
                    edges.push((*formal, arg));
                }
            }
        }
    }

    let mut seen: HashMap<Value, Seen> = HashMap::new();
    loop {
        let mut changed = false;
        for &(formal, arg) in &edges {
            let incoming = match arg {
                Some(arg) if arg == formal => continue,
                Some(arg) if params.contains(&arg) => match seen.get(&arg) {
                    Some(&s) => s,
                    None => continue,
                },
                Some(arg) => Seen::One(arg),
                None => Seen::Many,
            };
            let joined = match seen.get(&formal) {
                None => incoming,
                Some(&old) if old == incoming => old,
                Some(_) => Seen::Many,
            };
            if seen.insert(formal, joined) != Some(joined) {
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    seen.into_iter()
        .filter_map(|(formal, s)| match s {
            Seen::One(value) => Some((formal, value)),
            Seen::Many => None,
        })
        .collect()
}

/// The block outside `lp` that is the only way into it, when that block ends
/// in a plain jump to the header, so code put before the jump runs exactly
/// when the loop is entered.
fn single_entry(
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
    if outside.next().is_some() || func.dfg.insts[pred.inst].opcode() != Opcode::Jump {
        return None;
    }
    Some(pred.block)
}

/// Whether `block` calls anything outside `keep_calls`.
fn calls_out(func: &Function, block: Block, keep_calls: &[u32]) -> bool {
    func.layout.block_insts(block).any(|inst| {
        let data = &func.dfg.insts[inst];
        if !data.opcode().is_call() {
            return false;
        }
        let InstructionData::Call { func_ref, .. } = *data else {
            return true;
        };
        let ExternalName::User(name) = func.dfg.ext_funcs[func_ref].name else {
            return true;
        };
        let callee = &func.params.user_named_funcs()[name];
        !keep_calls
            .iter()
            .any(|&index| *callee == UserExternalName::new(0, index))
    })
}

/// Whether `inst` is a list or bytes header read the codegen marked for this pass.
fn is_header_read(func: &Function, inst: Inst) -> bool {
    matches!(
        func.dfg.insts[inst],
        InstructionData::Load { opcode: Opcode::Load, flags, .. } if flags == HEADER_FLAGS
    )
}

/// Whether `inst` computes its result from its arguments alone, so it can
/// run earlier than written.
fn is_pure(func: &Function, inst: Inst) -> bool {
    let op = func.dfg.insts[inst].opcode();
    !(op.can_load()
        || op.can_store()
        || op.is_call()
        || op.is_branch()
        || op.is_terminator()
        || op.can_trap()
        || op.other_side_effects())
        && func.dfg.inst_results(inst).len() == 1
}

struct Hoist<'a> {
    func: &'a mut Function,
    loops: &'a LoopAnalysis,
    lp: Loop,
    /// The entry block's jump; hoisted code goes in front of it.
    at: Inst,
    /// The loop's parameters that only ever hold one value, and that value.
    copies: HashMap<Value, Value>,
}

impl Hoist<'_> {
    /// Move `inst` in front of the entry jump if its arguments are, or can
    /// be made, available there, and answer whether it moved.
    fn try_inst(&mut self, inst: Inst) -> bool {
        let args: Vec<Value> = self.func.dfg.inst_values(inst).map(|v| self.copy_of(v)).collect();
        if !args.into_iter().all(|arg| self.try_value(arg)) {
            return false;
        }
        let copies = &self.copies;
        self.func
            .dfg
            .map_inst_values(inst, |v| copies.get(&v).copied().unwrap_or(v));
        self.func.layout.remove_inst(inst);
        let mut cursor = FuncCursor::new(self.func).at_inst(self.at);
        cursor.insert_inst(inst);
        true
    }

    /// The value `value` stands for in the loop: the one value it holds when
    /// it is a loop parameter that never changes, or else itself.
    fn copy_of(&self, value: Value) -> Value {
        self.copies.get(&value).copied().unwrap_or(value)
    }

    /// Whether `value` is available in front of the entry jump, moving the
    /// pure instruction that defines it there if that is what it takes.
    fn try_value(&mut self, value: Value) -> bool {
        let value = self.func.dfg.resolve_aliases(value);
        let (block, inst) = match self.func.dfg.value_def(value) {
            ValueDef::Result(inst, _) => (self.func.layout.inst_block(inst), Some(inst)),
            ValueDef::Param(block, _) => (Some(block), None),
            _ => return false,
        };
        let Some(block) = block else {
            return false;
        };
        if !self.loops.is_in_loop(block, self.lp) {
            return true;
        }
        match inst {
            Some(inst) if is_pure(self.func, inst) || is_header_read(self.func, inst) => {
                self.try_inst(inst)
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift::codegen::ir::instructions::BlockArg;
    use cranelift::prelude::*;

    fn build_loop_fn(include_disallowed_call: bool, keep_call_index: Option<u32>) -> (Function, Block, Block) {
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.returns.push(AbiParam::new(types::I64));

        let callee_sig = func.import_signature(Signature::new(cranelift::codegen::isa::CallConv::SystemV));
        let ext = keep_call_index.map(|idx| {
            let uref = func.declare_imported_user_function(UserExternalName::new(0, idx));
            func.import_function(cranelift::codegen::ir::ExtFuncData {
                name: ExternalName::User(uref),
                signature: callee_sig,
                colocated: false,
                patchable: false,
            })
        });

        let mut builder_ctx = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut func, &mut builder_ctx);

        let entry = builder.create_block();
        let header = builder.create_block();
        let exit = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.append_block_param(header, types::I64); // invariant list handle
        builder.append_block_param(header, types::I64); // loop counter

        builder.switch_to_block(entry);
        let list_in = builder.block_params(entry)[0];
        let n_in = builder.block_params(entry)[1];
        builder
            .ins()
            .jump(header, &[BlockArg::Value(list_in), BlockArg::Value(n_in)]);

        builder.switch_to_block(header);
        let list_phi = builder.block_params(header)[0];
        let count_phi = builder.block_params(header)[1];
        // Header load marked with HEADER_FLAGS reading from the invariant phi
        let _len = builder.ins().load(types::I64, HEADER_FLAGS, list_phi, 16);
        if include_disallowed_call {
            if let Some(fref) = ext {
                builder.ins().call(fref, &[]);
            }
        }
        let next = builder.ins().iadd_imm(count_phi, -1);
        let cond = builder.ins().icmp_imm(IntCC::SignedGreaterThan, next, 0);
        builder.ins().brif(
            cond,
            header,
            &[BlockArg::Value(list_phi), BlockArg::Value(next)],
            exit,
            &[],
        );

        builder.switch_to_block(exit);
        let zero = builder.ins().iconst(types::I64, 0);
        builder.ins().return_(&[zero]);
        builder.seal_all_blocks();
        builder.finalize();

        (func, entry, header)
    }

    fn count_header_loads(func: &Function, block: Block) -> usize {
        func.layout
            .block_insts(block)
            .filter(|&inst| is_header_read(func, inst))
            .count()
    }

    #[test]
    fn hoists_header_load_of_invariant_phi_to_preheader() {
        let (mut func, entry, header) = build_loop_fn(false, None);
        assert_eq!(count_header_loads(&func, entry), 0);
        assert_eq!(count_header_loads(&func, header), 1);

        hoist_list_headers(&mut func, &[]);

        assert_eq!(count_header_loads(&func, entry), 1);
        assert_eq!(count_header_loads(&func, header), 0);
    }

    #[test]
    fn refuses_hoist_when_loop_calls_unlisted_function() {
        let (mut func, entry, header) = build_loop_fn(true, Some(42));
        hoist_list_headers(&mut func, &[7]);
        assert_eq!(count_header_loads(&func, entry), 0);
        assert_eq!(count_header_loads(&func, header), 1);
    }

    #[test]
    fn allows_hoist_when_loop_calls_only_keep_calls() {
        let (mut func, entry, header) = build_loop_fn(true, Some(42));
        hoist_list_headers(&mut func, &[42]);
        assert_eq!(count_header_loads(&func, entry), 1);
        assert_eq!(count_header_loads(&func, header), 0);
    }

    #[test]
    fn refuses_speculative_hoist_from_conditional_loop_branch() {
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.returns.push(AbiParam::new(types::I64));

        let mut builder_ctx = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut func, &mut builder_ctx);

        let entry = builder.create_block();
        let header = builder.create_block();
        let guarded = builder.create_block();
        let latch = builder.create_block();
        let exit = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.append_block_param(header, types::I64); // maybe-invalid handle
        builder.append_block_param(header, types::I64); // valid flag
        builder.append_block_param(header, types::I64); // counter

        builder.switch_to_block(entry);
        let h_in = builder.block_params(entry)[0];
        let flag_in = builder.block_params(entry)[1];
        let n_in = builder.block_params(entry)[2];
        builder.ins().jump(
            header,
            &[
                BlockArg::Value(h_in),
                BlockArg::Value(flag_in),
                BlockArg::Value(n_in),
            ],
        );

        builder.switch_to_block(header);
        let h_phi = builder.block_params(header)[0];
        let flag_phi = builder.block_params(header)[1];
        let n_phi = builder.block_params(header)[2];
        builder.ins().brif(flag_phi, guarded, &[], latch, &[]);

        builder.switch_to_block(guarded);
        let _len = builder.ins().load(types::I64, HEADER_FLAGS, h_phi, 16);
        builder.ins().jump(latch, &[]);

        builder.switch_to_block(latch);
        let next = builder.ins().iadd_imm(n_phi, -1);
        let cond = builder.ins().icmp_imm(IntCC::SignedGreaterThan, next, 0);
        builder.ins().brif(
            cond,
            header,
            &[
                BlockArg::Value(h_phi),
                BlockArg::Value(flag_phi),
                BlockArg::Value(next),
            ],
            exit,
            &[],
        );

        builder.switch_to_block(exit);
        let zero = builder.ins().iconst(types::I64, 0);
        builder.ins().return_(&[zero]);
        builder.seal_all_blocks();
        builder.finalize();

        hoist_list_headers(&mut func, &[]);
        assert_eq!(
            count_header_loads(&func, entry),
            0,
            "must never speculatively hoist HEADER_FLAGS load out of conditional loop branch"
        );
        assert_eq!(count_header_loads(&func, guarded), 1);
    }

    #[test]
    fn refuses_hoist_past_trap_or_call_in_header_block() {
        // CG-C5: a HEADER_FLAGS load after a trapping instruction (`trapnz`) or
        // after a `keep_call` inside the loop header block must NEVER be hoisted
        // above it, while a HEADER_FLAGS load before the barrier may still hoist.
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.returns.push(AbiParam::new(types::I64));

        let callee_sig =
            func.import_signature(Signature::new(cranelift::codegen::isa::CallConv::SystemV));
        let uref = func.declare_imported_user_function(UserExternalName::new(0, 42));
        let ext = func.import_function(cranelift::codegen::ir::ExtFuncData {
            name: ExternalName::User(uref),
            signature: callee_sig,
            colocated: false,
            patchable: false,
        });

        let mut builder_ctx = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut func, &mut builder_ctx);

        let entry = builder.create_block();
        let header = builder.create_block();
        let exit = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.append_block_param(header, types::I64);
        builder.append_block_param(header, types::I64);

        builder.switch_to_block(entry);
        let list_in = builder.block_params(entry)[0];
        let n_in = builder.block_params(entry)[1];
        builder
            .ins()
            .jump(header, &[BlockArg::Value(list_in), BlockArg::Value(n_in)]);

        builder.switch_to_block(header);
        let list_phi = builder.block_params(header)[0];
        let count_phi = builder.block_params(header)[1];
        // Load BEFORE the trap/call may hoist.
        let _before = builder.ins().load(types::I64, HEADER_FLAGS, list_phi, 8);
        // Trap check inside the header block.
        let is_zero = builder.ins().icmp_imm(IntCC::Equal, count_phi, 0);
        builder
            .ins()
            .trapnz(is_zero, cranelift::codegen::ir::TrapCode::unwrap_user(1));
        // Load AFTER the trap must NOT hoist.
        let _after_trap = builder.ins().load(types::I64, HEADER_FLAGS, list_phi, 16);
        let next = builder.ins().iadd_imm(count_phi, -1);
        let cond = builder.ins().icmp_imm(IntCC::SignedGreaterThan, next, 0);
        builder.ins().brif(
            cond,
            header,
            &[BlockArg::Value(list_phi), BlockArg::Value(next)],
            exit,
            &[],
        );

        builder.switch_to_block(exit);
        let zero = builder.ins().iconst(types::I64, 0);
        builder.ins().return_(&[zero]);
        builder.seal_all_blocks();
        builder.finalize();

        hoist_list_headers(&mut func, &[42]);
        assert_eq!(count_header_loads(&func, entry), 1);
        assert_eq!(
            count_header_loads(&func, header),
            1,
            "HEADER_FLAGS load after trapnz in header block must not hoist"
        );

        // Now test a HEADER_FLAGS load after a `keep_call` inside the header block.
        let mut func2 = Function::new();
        func2.signature.params.push(AbiParam::new(types::I64));
        func2.signature.params.push(AbiParam::new(types::I64));
        func2.signature.returns.push(AbiParam::new(types::I64));
        let sig2 =
            func2.import_signature(Signature::new(cranelift::codegen::isa::CallConv::SystemV));
        let uref2 = func2.declare_imported_user_function(UserExternalName::new(0, 42));
        let ext2 = func2.import_function(cranelift::codegen::ir::ExtFuncData {
            name: ExternalName::User(uref2),
            signature: sig2,
            colocated: false,
            patchable: false,
        });
        let _ = ext;
        let mut bctx2 = FunctionBuilderContext::new();
        let mut b2 = FunctionBuilder::new(&mut func2, &mut bctx2);
        let entry2 = b2.create_block();
        let header2 = b2.create_block();
        let exit2 = b2.create_block();
        b2.append_block_params_for_function_params(entry2);
        b2.append_block_param(header2, types::I64);
        b2.append_block_param(header2, types::I64);
        b2.switch_to_block(entry2);
        let l2 = b2.block_params(entry2)[0];
        let n2 = b2.block_params(entry2)[1];
        b2.ins()
            .jump(header2, &[BlockArg::Value(l2), BlockArg::Value(n2)]);
        b2.switch_to_block(header2);
        let lp2 = b2.block_params(header2)[0];
        let cp2 = b2.block_params(header2)[1];
        b2.ins().call(ext2, &[]);
        let _after_call = b2.ins().load(types::I64, HEADER_FLAGS, lp2, 16);
        let next2 = b2.ins().iadd_imm(cp2, -1);
        let cond2 = b2.ins().icmp_imm(IntCC::SignedGreaterThan, next2, 0);
        b2.ins().brif(
            cond2,
            header2,
            &[BlockArg::Value(lp2), BlockArg::Value(next2)],
            exit2,
            &[],
        );
        b2.switch_to_block(exit2);
        let z2 = b2.ins().iconst(types::I64, 0);
        b2.ins().return_(&[z2]);
        b2.seal_all_blocks();
        b2.finalize();

        hoist_list_headers(&mut func2, &[42]);
        assert_eq!(
            count_header_loads(&func2, entry2),
            0,
            "HEADER_FLAGS load after call in header block must not hoist"
        );
        assert_eq!(count_header_loads(&func2, header2), 1);
    }
}
