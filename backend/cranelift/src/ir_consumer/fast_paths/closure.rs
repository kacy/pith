//! Inline fast paths for closure environment capture reads/writes and
//! indirect closure calls with per-block handle-validation caching.

use super::cfg::{
    branch_if_not_magic_handle, branch_if_not_magic_handle_1, brif_with_two_i64_args,
    finish_strict_fast_path, join_with_fallback_call, jump_with_i64_arg, strict_path_blocks,
    strict_path_blocks_1,
};
use crate::ir_consumer::arith::iconst_of;
use crate::ir_consumer::instrumentation::cached_func_ref;
use crate::CodeGen;
use cranelift::codegen::ir::FuncRef;
use cranelift::prelude::*;
use cranelift_module::{FuncId, Module};
use pith_runtime::abi::{
    CLOSURE_ENV_OFFSET, CLOSURE_FUNC_PTR_OFFSET, CLOSURE_HANDLE_ALIGN, CLOSURE_MAGIC,
    CLOSURE_MAGIC_OFFSET, PITH_CLOSURE_ENV_SLOTS,
};
use std::collections::HashMap;

/// Inline a closure body's read of one of its captures (`pith_closure_get_env`).
/// When reading the current closure function's own `__closure` entry parameter
/// at a constant inline slot, reduces to a single load with no handle test.
pub(super) fn inline_closure_get_env(
    builder: &mut FunctionBuilder<'_>,
    closure: Value,
    slot: Value,
    fallback: FuncRef,
    first_param_is_closure: bool,
) -> Value {
    if let Some(slot_index) = iconst_of(builder.func, slot) {
        let own_env = first_param_is_closure
            && builder.func.layout.entry_block().is_some_and(|entry| {
                matches!(
                    builder.func.dfg.value_def(closure),
                    cranelift::codegen::ir::ValueDef::Param(block, 0) if block == entry
                )
            });
        if (own_env || is_stack_built(builder.func, closure))
            && (0..PITH_CLOSURE_ENV_SLOTS as i64).contains(&slot_index)
        {
            return builder.ins().load(
                types::I64,
                MemFlags::new(),
                closure,
                CLOSURE_ENV_OFFSET + (slot_index as i32) * 8,
            );
        }
    }
    let (done, slow) = strict_path_blocks(builder);

    branch_if_not_magic_handle(
        builder,
        closure,
        slot,
        CLOSURE_HANDLE_ALIGN,
        CLOSURE_MAGIC_OFFSET,
        CLOSURE_MAGIC,
        slow,
    );
    let spilled = builder.ins().icmp_imm(
        IntCC::UnsignedGreaterThanOrEqual,
        slot,
        PITH_CLOSURE_ENV_SLOTS as i64,
    );
    let read = builder.create_block();
    brif_with_two_i64_args(builder, spilled, slow, closure, slot, read);
    builder.switch_to_block(read);

    let offset = builder.ins().ishl_imm(slot, 3);
    let addr = builder.ins().iadd(closure, offset);
    let value = builder
        .ins()
        .load(types::I64, MemFlags::new(), addr, CLOSURE_ENV_OFFSET);
    jump_with_i64_arg(builder, done, value);

    finish_strict_fast_path(builder, slow, done, fallback)
}

/// Look up or validate the function pointer of a closure handle, caching
/// validated closures in `tested_closures` (keyed by Cranelift SSA `Value`)
/// until the next IR label.
#[allow(clippy::too_many_arguments)]
pub(super) fn closure_fn_ptr(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    func_ref_cache: &mut HashMap<FuncId, FuncRef>,
    runtime_funcs: &HashMap<String, FuncId>,
    tested_closures: &mut HashMap<Value, Value>,
    closure: Value,
    fast_paths: bool,
) -> Value {
    if !fast_paths {
        let Some(&fid) = runtime_funcs.get("pith_closure_get_fn") else {
            return closure;
        };
        let fref = cached_func_ref(codegen, builder, func_ref_cache, fid);
        let call = builder.ins().call(fref, &[closure]);
        return builder.func.dfg.first_result(call);
    }
    if let Some(&fn_ptr) = tested_closures.get(&closure) {
        return fn_ptr;
    }
    let fn_ptr = if is_stack_built(builder.func, closure) {
        builder
            .ins()
            .load(types::I64, MemFlags::trusted(), closure, CLOSURE_FUNC_PTR_OFFSET)
    } else {
        closure_fn_ptr_tested(codegen, builder, func_ref_cache, runtime_funcs, closure)
    };
    tested_closures.insert(closure, fn_ptr);
    fn_ptr
}

/// Load `func_ptr` from a magic-validated closure handle, falling back to
/// `pith_closure_get_fn` on an invalid handle.
fn closure_fn_ptr_tested(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    func_ref_cache: &mut HashMap<FuncId, FuncRef>,
    runtime_funcs: &HashMap<String, FuncId>,
    closure: Value,
) -> Value {
    let Some(&fid) = runtime_funcs.get("pith_closure_get_fn") else {
        return closure;
    };
    let fallback = cached_func_ref(codegen, builder, func_ref_cache, fid);
    let (done, slow) = strict_path_blocks_1(builder);

    branch_if_not_magic_handle_1(
        builder,
        closure,
        CLOSURE_HANDLE_ALIGN,
        CLOSURE_MAGIC_OFFSET,
        CLOSURE_MAGIC,
        slow,
    );
    let fn_ptr = builder
        .ins()
        .load(types::I64, MemFlags::new(), closure, CLOSURE_FUNC_PTR_OFFSET);
    jump_with_i64_arg(builder, done, fn_ptr);

    let handle = builder.block_params(slow)[0];
    join_with_fallback_call(builder, slow, done, fallback, &[handle])
}

/// Call the closure `closure` with `args`: its function takes the closure
/// itself first, for its captures, then the arguments, all as `i64`, and
/// returns one `i64`.
#[allow(clippy::too_many_arguments)]
pub(in crate::ir_consumer) fn emit_closure_call(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    func_ref_cache: &mut HashMap<FuncId, FuncRef>,
    runtime_funcs: &HashMap<String, FuncId>,
    tested_closures: &mut HashMap<Value, Value>,
    closure: Value,
    args: &[Value],
    fast_paths: bool,
) -> Value {
    let fn_ptr = closure_fn_ptr(
        codegen,
        builder,
        func_ref_cache,
        runtime_funcs,
        tested_closures,
        closure,
        fast_paths,
    );
    let mut sig = codegen.module.make_signature();
    sig.params.push(AbiParam::new(types::I64));
    for _ in args {
        sig.params.push(AbiParam::new(types::I64));
    }
    sig.returns.push(AbiParam::new(types::I64));
    let sig_ref = builder.import_signature(sig);
    let mut indirect_args = vec![closure];
    indirect_args.extend_from_slice(args);
    builder.ins().trapz(fn_ptr, TrapCode::unwrap_user(1));
    let call = builder.ins().call_indirect(sig_ref, fn_ptr, &indirect_args);
    builder.func.dfg.first_result(call)
}

/// Whether `v` is the address of a closure this function built on its own
/// stack (`StackAddr`): such a handle is always valid for the whole function.
fn is_stack_built(func: &cranelift::codegen::ir::Function, v: Value) -> bool {
    let cranelift::codegen::ir::ValueDef::Result(inst, _) = func.dfg.value_def(v) else {
        return false;
    };
    func.dfg.insts[inst].opcode() == cranelift::codegen::ir::Opcode::StackAddr
}

/// Inline the store of one capture (`pith_closure_set_env`), eliding the handle
/// test entirely for stack-built closures at constant inline slots.
pub(super) fn inline_closure_set_env(
    builder: &mut FunctionBuilder<'_>,
    closure: Value,
    slot: Value,
    value: Value,
    fallback: FuncRef,
) {
    if is_stack_built(builder.func, closure) {
        if let Some(slot_index) = iconst_of(builder.func, slot) {
            if (0..PITH_CLOSURE_ENV_SLOTS as i64).contains(&slot_index) {
                builder.ins().store(
                    MemFlags::new(),
                    value,
                    closure,
                    CLOSURE_ENV_OFFSET + (slot_index as i32) * 8,
                );
                return;
            }
        }
    }
    let done = builder.create_block();
    let slow = builder.create_block();
    builder.append_block_param(slow, types::I64);
    builder.append_block_param(slow, types::I64);
    builder.set_cold_block(slow);

    branch_if_not_magic_handle(
        builder,
        closure,
        slot,
        CLOSURE_HANDLE_ALIGN,
        CLOSURE_MAGIC_OFFSET,
        CLOSURE_MAGIC,
        slow,
    );
    let spilled = builder.ins().icmp_imm(
        IntCC::UnsignedGreaterThanOrEqual,
        slot,
        PITH_CLOSURE_ENV_SLOTS as i64,
    );
    let write = builder.create_block();
    brif_with_two_i64_args(builder, spilled, slow, closure, slot, write);
    builder.switch_to_block(write);
    let offset = builder.ins().ishl_imm(slot, 3);
    let addr = builder.ins().iadd(closure, offset);
    builder
        .ins()
        .store(MemFlags::new(), value, addr, CLOSURE_ENV_OFFSET);
    builder.ins().jump(done, &[]);

    builder.switch_to_block(slow);
    let params = builder.block_params(slow);
    let (handle, index) = (params[0], params[1]);
    builder.ins().call(fallback, &[handle, index, value]);
    builder.ins().jump(done, &[]);

    builder.switch_to_block(done);
}
