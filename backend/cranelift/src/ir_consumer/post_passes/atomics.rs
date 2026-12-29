//! The runtime's atomic operations (`runtime/src/atomics.rs`), as instructions.
//!
//! For the passes before this one each is a call that can change anything, and so
//! they leave a list header where the program reads it, after the operation that makes
//! another task's changes visible.

use cranelift::codegen::cursor::{Cursor, FuncCursor};
use cranelift::codegen::ir::{
    types, AtomicRmwOp, ExternalName, Function, Inst, InstBuilder, InstructionData, MemFlags,
    StackSlotData, StackSlotKind,
};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Atomic {
    Load,
    Store,
    StoreRelaxed,
    CompareSet,
    Add,
    Fence,
}

impl Atomic {
    /// The operation that a runtime function does.
    pub(crate) fn of(symbol: &str) -> Option<Atomic> {
        Some(match symbol.strip_prefix("pith_atomic_")? {
            // Cranelift has only the one kind of load
            "load" | "load_relaxed" => Atomic::Load,
            "store" => Atomic::Store,
            "store_relaxed" => Atomic::StoreRelaxed,
            "compare_set" => Atomic::CompareSet,
            "add" => Atomic::Add,
            "fence" => Atomic::Fence,
            _ => return None,
        })
    }
}

/// Replace the calls of these functions, by module index.
pub(crate) fn inline_atomics(func: &mut Function, atomics: &HashMap<u32, Atomic>) {
    if atomics.is_empty() {
        return;
    }
    let mut cursor = FuncCursor::new(func);
    while cursor.next_block().is_some() {
        while let Some(inst) = cursor.next_inst() {
            if let Some(&atomic) = callee(cursor.func, inst).and_then(|index| atomics.get(&index)) {
                replace_call(cursor.func, inst, atomic);
            }
        }
    }
}

fn callee(func: &Function, inst: Inst) -> Option<u32> {
    let InstructionData::Call { func_ref, .. } = func.dfg.insts[inst] else {
        return None;
    };
    let ExternalName::User(name) = func.dfg.ext_funcs[func_ref].name else {
        return None;
    };
    Some(func.params.user_named_funcs()[name].index)
}

fn replace_call(func: &mut Function, call: Inst, atomic: Atomic) {
    let args = func.dfg.inst_args(call).to_vec();
    let flags = MemFlags::trusted();
    let new = func.dfg.replace(call);
    match (atomic, args[..].as_ref()) {
        (Atomic::Load, &[word]) => {
            new.atomic_load(types::I64, flags, word);
        }
        // x86-64 keeps the order of stores by itself, and Cranelift's atomic store
        // would add a fence. Cranelift moves no store past another access.
        (Atomic::Store, &[word, value]) if cfg!(not(target_arch = "x86_64")) => {
            new.atomic_store(flags, value, word);
        }
        (Atomic::Store | Atomic::StoreRelaxed, &[word, value]) => {
            new.store(flags, value, word, 0);
        }
        (Atomic::CompareSet, &[word, old, to]) => {
            new.atomic_cas(flags, word, old, to);
        }
        (Atomic::Add, &[word, delta]) => {
            new.atomic_rmw(types::I64, flags, AtomicRmwOp::Add, word, delta);
        }
        (Atomic::Fence, &[]) if cfg!(target_arch = "x86_64") => {
            // Cranelift has `mfence` for a fence. any locked instruction is one too, and takes
            // a third of the time
            let slot = StackSlotData::new(StackSlotKind::ExplicitSlot, 8, 3);
            let slot = func.create_sized_stack_slot(slot);
            let mut cursor = FuncCursor::new(func).at_inst(call);
            let word = cursor.ins().stack_addr(types::I64, slot, 0);
            let zero = cursor.ins().iconst(types::I64, 0);
            func.dfg.replace(call).atomic_rmw(types::I64, flags, AtomicRmwOp::Add, word, zero);
        }
        (Atomic::Fence, &[]) => {
            new.fence();
        }
        // a call with other arguments stays, and the linker finds the function
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift::codegen::ir::{ExtFuncData, UserExternalName};
    use cranelift::codegen::isa::CallConv;
    use cranelift::prelude::*;

    /// A function that calls the runtime function `symbol`, which has the module index 7,
    /// and what it is after the pass.
    fn inlined(symbol: &str, params: usize, has_result: bool) -> String {
        let mut func = Function::new();
        let mut signature = Signature::new(CallConv::SystemV);
        signature.params = vec![AbiParam::new(types::I64); params];
        signature.returns = vec![AbiParam::new(types::I64); usize::from(has_result)];
        func.signature = signature.clone();
        let mut ctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut ctx);
        let name = b.func.declare_imported_user_function(UserExternalName { namespace: 0, index: 7 });
        let signature = b.import_signature(signature);
        let callee = b.import_function(ExtFuncData {
            name: ExternalName::User(name),
            signature,
            colocated: false,
            patchable: false,
        });
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let args = b.block_params(entry).to_vec();
        let call = b.ins().call(callee, &args);
        let results = b.inst_results(call).to_vec();
        b.ins().return_(&results);
        b.seal_all_blocks();
        b.finalize();
        inline_atomics(&mut func, &Atomic::of(symbol).map(|atomic| (7, atomic)).into_iter().collect());
        cranelift::codegen::verify_function(&func, &settings::Flags::new(settings::builder())).expect("valid");
        func.display().to_string()
    }

    #[test]
    fn each_operation_becomes_an_instruction() {
        let is_x86 = cfg!(target_arch = "x86_64");
        let release = if is_x86 { " store " } else { " atomic_store " };
        let fence = if is_x86 { " = atomic_rmw.i64 " } else { " fence " };
        for (symbol, params, has_result, instruction) in [
            ("pith_atomic_load", 1, true, " = atomic_load.i64 "),
            ("pith_atomic_load_relaxed", 1, true, " = atomic_load.i64 "),
            ("pith_atomic_store", 2, false, release),
            ("pith_atomic_store_relaxed", 2, false, " store "),
            ("pith_atomic_compare_set", 3, true, " = atomic_cas "),
            ("pith_atomic_add", 2, true, " = atomic_rmw.i64 "),
            ("pith_atomic_fence", 0, false, fence),
        ] {
            let clif = inlined(symbol, params, has_result);
            assert!(clif.contains(instruction) && !clif.contains("call "), "{symbol}: {clif}");
        }
        assert!(inlined("pith_channel_len", 1, true).contains("call "));
    }
}
