//! Inline Cranelift fast paths for struct RC, write-barrier, and weak-field
//! operations (`pith_struct_set_dtor`, `pith_struct_retain`,
//! `pith_struct_release`, `pith_share_into`, `pith_struct_weak_load_field`,
//! `pith_struct_weak_store_field`), and for enum variants without fields
//! (`pith_unit_variant`).
//!
//! All fast paths mirror `runtime_core::struct_rc` exactly. Local-count paths
//! check `PITH_RUNTIME_SWITCHES` (settled once before `main`) so any
//! diagnostic/GC hook (`PERF_STATS`, `RC_CHECK`, `CYCLE_GC`, `QUARANTINE`) or
//! `PITH_LOCAL_COUNTS=0` transparently falls back to the runtime extern.

use super::cfg::{join_with_fallback_call, jump_with_i64_arg, struct_shared_mark};
use crate::ir_consumer::arith::iconst_of;
use crate::ir_consumer::instrumentation::{cached_data_gv, cached_func_ref};
use crate::{CodeGen, CompileError};
use cranelift::codegen::ir::{FuncRef, Function, GlobalValue, InstructionData, ValueDef};
use cranelift::prelude::*;
use cranelift_module::{DataId, FuncId, Linkage, Module};
use pith_runtime::abi::{
    STRUCT_DEAD_MASK, STRUCT_DTOR_FROM_DATA, STRUCT_DTOR_GUARD, STRUCT_DTOR_OFFSET,
    STRUCT_FLAGS_FROM_DATA, STRUCT_HEADER, STRUCT_MAGIC, STRUCT_MAGIC_FROM_DATA,
    STRUCT_POOL_BYTES_OFFSET, STRUCT_POOL_HEADS_OFFSET, STRUCT_POOL_MAX_FIELDS,
    STRUCT_POOL_NEXT_OFFSET, STRUCT_SHARED_MASK, STRUCT_SIZE_OFFSET, STRUCT_STRONG_FROM_DATA,
    STRUCT_WEAK_OFFSET, SWITCH_LOCAL_COUNTS, SWITCH_STRUCT_RELEASE_FAST_MASK,
    SWITCH_STRUCT_RETAIN_FAST_MASK, UNIT_VARIANTS, UNIT_VARIANT_SIZE,
};
use std::collections::HashMap;

const STRUCT_STATIC_MAGIC: u32 = STRUCT_MAGIC | 1;

fn ptr_is_struct_addressable(builder: &mut FunctionBuilder<'_>, ptr: Value) -> Value {
    let min_addr = (STRUCT_HEADER as i64).max(4096);
    let big_enough =
        builder
            .ins()
            .icmp_imm(IntCC::UnsignedGreaterThanOrEqual, ptr, min_addr);
    let low_bits = builder.ins().band_imm(ptr, 7);
    let aligned = builder.ins().icmp_imm(IntCC::Equal, low_bits, 0);
    builder.ins().band(big_enough, aligned)
}

fn switches_allow_local_fast(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    switches_data: DataId,
    mask: u8,
) -> Value {
    let gv = cached_data_gv(codegen, builder, data_gv_cache, switches_data);
    let addr = builder.ins().global_value(types::I64, gv);
    // Settled once in `.init_array` before `main`, so readonly+can_move lets
    // Cranelift hoist and deduplicate the load across loops and functions.
    let byte = builder.ins().load(
        types::I8,
        MemFlags::trusted().with_readonly().with_can_move(),
        addr,
        0,
    );
    let masked = builder.ins().band_imm(byte, mask as i64);
    builder
        .ins()
        .icmp_imm(IntCC::Equal, masked, SWITCH_LOCAL_COUNTS as i64)
}

/// Emit `magic == STRUCT_MAGIC && (flags & (DEAD | SHARED)) == 0` for an
/// already-verified addressable struct pointer.
fn emit_local_alive_struct_header_ok(builder: &mut FunctionBuilder<'_>, ptr: Value) -> Value {
    let magic = builder
        .ins()
        .load(types::I32, MemFlags::trusted(), ptr, STRUCT_MAGIC_FROM_DATA);
    let magic_ok = builder
        .ins()
        .icmp_imm(IntCC::Equal, magic, STRUCT_MAGIC as i64);
    let flags = builder
        .ins()
        .load(types::I32, MemFlags::trusted(), ptr, STRUCT_FLAGS_FROM_DATA);
    let bad_flags = builder
        .ins()
        .band_imm(flags, (STRUCT_DEAD_MASK | STRUCT_SHARED_MASK) as i64);
    let local_alive = builder.ins().icmp_imm(IntCC::Equal, bad_flags, 0);
    builder.ins().band(magic_ok, local_alive)
}

/// Emit the two-stage `addressable & switches_ok` -> `local_alive_header_ok`
/// guard shared by local weak-field operations, leaving `builder` positioned at
/// `local`.
#[allow(clippy::too_many_arguments)]
fn enter_local_struct_fast_path(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    switches_data: DataId,
    mask: u8,
    ptr: Value,
    local: Block,
    slow: Block,
) {
    let addressable = ptr_is_struct_addressable(builder, ptr);
    let switches_ok =
        switches_allow_local_fast(codegen, builder, data_gv_cache, switches_data, mask);
    let pre_ok = builder.ins().band(addressable, switches_ok);
    let check_hdr = builder.create_block();
    builder.ins().brif(pre_ok, check_hdr, &[], slow, &[]);
    builder.switch_to_block(check_hdr);
    let hdr_ok = emit_local_alive_struct_header_ok(builder, ptr);
    builder.ins().brif(hdr_ok, local, &[], slow, &[]);
    builder.switch_to_block(local);
}

/// The value of an enum variant without fields: the address of the tag's constant
/// in the runtime's table. `None` for a tag that is not known here or has none.
pub(super) fn inline_unit_variant(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    tag: Value,
) -> Result<Option<Value>, CompileError> {
    let Some(tag) = iconst_of(builder.func, tag).filter(|&t| (0..UNIT_VARIANTS as i64).contains(&t)) else {
        return Ok(None);
    };
    let table = codegen
        .module
        .declare_data("PITH_UNIT_VARIANTS", Linkage::Import, false, false)
        .map_err(|e| CompileError::ModuleError(e.to_string()))?;
    let gv = cached_data_gv(codegen, builder, data_gv_cache, table);
    let base = builder.ins().global_value(types::I64, gv);
    let at = tag * UNIT_VARIANT_SIZE as i64 + STRUCT_HEADER as i64;
    Ok(Some(builder.ins().iadd_imm(base, at)))
}

/// Whether `ptr` is the result of a call to `alloc`, `pith_struct_alloc`, for at
/// least one field: a struct whose header the runtime has just written.
fn is_new_struct(func: &Function, ptr: Value, alloc: FuncRef) -> bool {
    let ValueDef::Result(call, _) = func.dfg.value_def(ptr) else {
        return false;
    };
    let InstructionData::Call { func_ref, .. } = func.dfg.insts[call] else {
        return false;
    };
    let fields = func.dfg.inst_args(call).first().and_then(|&n| iconst_of(func, n));
    func_ref == alloc && fields.is_some_and(|n| n > 0)
}

/// Declare `pith_struct_alloc_unset(i64) -> i64` on demand and return its `FuncRef`.
fn struct_alloc_unset_ref(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    func_ref_cache: &mut HashMap<FuncId, FuncRef>,
) -> Result<FuncRef, CompileError> {
    let mut sig = codegen.module.make_signature();
    sig.params.push(AbiParam::new(types::I64));
    sig.returns.push(AbiParam::new(types::I64));
    let fid = codegen
        .module
        .declare_function("pith_struct_alloc_unset", Linkage::Import, &sig)
        .map_err(|e| CompileError::ModuleError(e.to_string()))?;
    Ok(cached_func_ref(codegen, builder, func_ref_cache, fid))
}

/// Allocate a struct whose `fields` words are stored right after, popping from
/// the per-thread `PITH_STRUCT_POOL` freelist when single-threaded (`PITH_ALONE != 0`)
/// on x86-64 Linux, and falling back to `pith_struct_alloc_unset` otherwise.
///
/// Guarding on `PITH_ALONE` guarantees there is only one OS thread, so even if
/// Cranelift's egraph hoists `tls_value`, a green task cannot migrate to another
/// worker thread and observe a stale pool pointer.
pub(in crate::ir_consumer) fn inline_struct_new(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    func_ref_cache: &mut HashMap<FuncId, FuncRef>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    fields: i64,
) -> Result<Value, CompileError> {
    let fallback = struct_alloc_unset_ref(codegen, builder, func_ref_cache)?;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        if (1..=STRUCT_POOL_MAX_FIELDS).contains(&fields) {
            let alone_id = codegen
                .module
                .declare_data("PITH_ALONE", Linkage::Import, true, false)
                .map_err(|e| CompileError::ModuleError(e.to_string()))?;
            let pool_id = codegen
                .module
                .declare_data("PITH_STRUCT_POOL", Linkage::Import, true, true)
                .map_err(|e| CompileError::ModuleError(e.to_string()))?;

            let words = fields * 8;
            let total = words + STRUCT_HEADER as i64;
            let head_offset = (STRUCT_POOL_HEADS_OFFSET as i64 + total) as i32;

            let check_pool = builder.create_block();
            let check_head = builder.create_block();
            let take = builder.create_block();
            let slow = builder.create_block();
            let done = builder.create_block();
            builder.append_block_param(done, types::I64);
            builder.set_cold_block(slow);

            // Non-readonly load so PITH_ALONE is never hoisted across a `spawn` call.
            let alone_gv = cached_data_gv(codegen, builder, data_gv_cache, alone_id);
            let alone_addr = builder.ins().global_value(types::I64, alone_gv);
            let alone = builder
                .ins()
                .load(types::I8, MemFlags::trusted(), alone_addr, 0);
            builder.ins().brif(alone, check_pool, &[], slow, &[]);

            builder.switch_to_block(check_pool);
            let pool_gv = cached_data_gv(codegen, builder, data_gv_cache, pool_id);
            let pool_addr = builder.ins().tls_value(types::I64, pool_gv);
            let pool = builder
                .ins()
                .load(types::I64, MemFlags::trusted(), pool_addr, 0);
            builder.ins().brif(pool, check_head, &[], slow, &[]);

            builder.switch_to_block(check_head);
            let head = builder
                .ins()
                .load(types::I64, MemFlags::trusted(), pool, head_offset);
            builder.ins().brif(head, take, &[], slow, &[]);

            builder.switch_to_block(take);
            let next = builder.ins().load(
                types::I64,
                MemFlags::trusted(),
                head,
                STRUCT_POOL_NEXT_OFFSET as i32,
            );
            builder
                .ins()
                .store(MemFlags::trusted(), next, pool, head_offset);
            let bytes = builder.ins().load(
                types::I64,
                MemFlags::trusted(),
                pool,
                STRUCT_POOL_BYTES_OFFSET as i32,
            );
            let bytes1 = builder.ins().iadd_imm(bytes, -total);
            builder.ins().store(
                MemFlags::trusted(),
                bytes1,
                pool,
                STRUCT_POOL_BYTES_OFFSET as i32,
            );
            // Initialize the 32-byte header: [magic, strong=1], [weak=1, dead=0], size, dtor=0.
            let magic_strong = builder
                .ins()
                .iconst(types::I64, (STRUCT_MAGIC as i64) | (1i64 << 32));
            builder.ins().store(MemFlags::trusted(), magic_strong, head, 0);
            let weak_dead = builder.ins().iconst(types::I64, 1);
            builder
                .ins()
                .store(MemFlags::trusted(), weak_dead, head, STRUCT_WEAK_OFFSET);
            let size_v = builder.ins().iconst(types::I64, words);
            builder
                .ins()
                .store(MemFlags::trusted(), size_v, head, STRUCT_SIZE_OFFSET);
            let zero = builder.ins().iconst(types::I64, 0);
            builder
                .ins()
                .store(MemFlags::trusted(), zero, head, STRUCT_DTOR_OFFSET);
            let data_ptr = builder.ins().iadd_imm(head, STRUCT_HEADER as i64);
            jump_with_i64_arg(builder, done, data_ptr);

            builder.switch_to_block(slow);
            let nfields = builder.ins().iconst(types::I64, fields);
            let call = builder.ins().call(fallback, &[nfields]);
            let ptr = builder.func.dfg.first_result(call);
            jump_with_i64_arg(builder, done, ptr);

            builder.switch_to_block(done);
            let res = builder.block_params(done)[0];
            return Ok(res);
        }
    }
    let _ = data_gv_cache;
    let nfields = builder.ins().iconst(types::I64, fields);
    let call = builder.ins().call(fallback, &[nfields]);
    Ok(builder.func.dfg.first_result(call))
}

/// Inline `pith_struct_set_dtor(ptr, dtor)`: validate alignment and header
/// magic, then store `dtor` directly at `ptr - 8`. Invalid pointers are a no-op,
/// matching `runtime_core::struct_rc::pith_struct_set_dtor`. A struct that
/// allocation has just returned needs no check.
pub(super) fn inline_struct_set_dtor(
    builder: &mut FunctionBuilder<'_>,
    ptr: Value,
    dtor: Value,
    alloc: FuncRef,
    is_fresh: bool,
) {
    if is_fresh || is_new_struct(builder.func, ptr, alloc) {
        builder
            .ins()
            .store(MemFlags::trusted(), dtor, ptr, STRUCT_DTOR_FROM_DATA);
        return;
    }
    let addressable = ptr_is_struct_addressable(builder, ptr);
    let check_magic = builder.create_block();
    let store_dtor = builder.create_block();
    let done = builder.create_block();
    builder.ins().brif(addressable, check_magic, &[], done, &[]);

    builder.switch_to_block(check_magic);
    let magic = builder
        .ins()
        .load(types::I32, MemFlags::trusted(), ptr, STRUCT_MAGIC_FROM_DATA);
    let magic_ok = builder
        .ins()
        .icmp_imm(IntCC::Equal, magic, STRUCT_MAGIC as i64);
    builder.ins().brif(magic_ok, store_dtor, &[], done, &[]);

    builder.switch_to_block(store_dtor);
    builder
        .ins()
        .store(MemFlags::trusted(), dtor, ptr, STRUCT_DTOR_FROM_DATA);
    builder.ins().jump(done, &[]);

    builder.switch_to_block(done);
}

/// Inline local-counted `pith_struct_retain(ptr)`: increment `strong` in place
/// when `ptr` is a live, unshared struct and `PITH_RUNTIME_SWITCHES` has
/// `LOCAL_COUNTS` enabled with no hooks; otherwise call `fallback`.
pub(super) fn inline_struct_retain(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    switches_data: DataId,
    ptr: Value,
    fallback: FuncRef,
) {
    let addressable = ptr_is_struct_addressable(builder, ptr);
    let switches_ok = switches_allow_local_fast(
        codegen,
        builder,
        data_gv_cache,
        switches_data,
        SWITCH_STRUCT_RETAIN_FAST_MASK,
    );
    let pre_ok = builder.ins().band(addressable, switches_ok);

    let check_hdr = builder.create_block();
    let check_static = builder.create_block();
    let check_live = builder.create_block();
    let fast_inc = builder.create_block();
    let slow = builder.create_block();
    let done = builder.create_block();
    builder.set_cold_block(slow);
    builder.ins().brif(pre_ok, check_hdr, &[], slow, &[]);

    builder.switch_to_block(check_hdr);
    let magic = builder
        .ins()
        .load(types::I32, MemFlags::trusted(), ptr, STRUCT_MAGIC_FROM_DATA);
    let magic_ok = builder
        .ins()
        .icmp_imm(IntCC::Equal, magic, STRUCT_MAGIC as i64);
    builder.ins().brif(magic_ok, check_live, &[], check_static, &[]);

    builder.switch_to_block(check_static);
    let is_static = builder
        .ins()
        .icmp_imm(IntCC::Equal, magic, STRUCT_STATIC_MAGIC as i64);
    builder.ins().brif(is_static, done, &[], slow, &[]);

    builder.switch_to_block(check_live);
    let flags = builder
        .ins()
        .load(types::I32, MemFlags::trusted(), ptr, STRUCT_FLAGS_FROM_DATA);
    let bad_flags = builder
        .ins()
        .band_imm(flags, (STRUCT_DEAD_MASK | STRUCT_SHARED_MASK) as i64);
    let local_alive = builder.ins().icmp_imm(IntCC::Equal, bad_flags, 0);
    let strong = builder
        .ins()
        .load(types::I32, MemFlags::trusted(), ptr, STRUCT_STRONG_FROM_DATA);
    // Only fast-increment when `1 <= strong <= STRUCT_DTOR_GUARD - 2`, so zero,
    // mid-destructor (`>= STRUCT_DTOR_GUARD`), and near-overflow counts fall back.
    let strong_m1 = builder.ins().iadd_imm(strong, -1);
    let count_ok = builder.ins().icmp_imm(
        IntCC::UnsignedLessThan,
        strong_m1,
        (STRUCT_DTOR_GUARD - 2) as i64,
    );
    let hdr_ok = builder.ins().band(local_alive, count_ok);
    builder.ins().brif(hdr_ok, fast_inc, &[], slow, &[]);

    builder.switch_to_block(fast_inc);
    let next = builder.ins().iadd_imm(strong, 1);
    builder
        .ins()
        .store(MemFlags::trusted(), next, ptr, STRUCT_STRONG_FROM_DATA);
    builder.ins().jump(done, &[]);

    builder.switch_to_block(slow);
    builder.ins().call(fallback, &[ptr]);
    builder.ins().jump(done, &[]);

    builder.switch_to_block(done);
}

/// Inline local-counted non-final `pith_struct_release(ptr)`: skip null
/// pointers immediately, decrement `strong` in place when `2 <= strong < STRUCT_DTOR_GUARD`
/// on a live unshared struct with no diagnostic/GC hooks, and fall back to
/// `fallback` for final drops, dead/shared structs, mid-dtor guards, or hooked modes.
pub(super) fn inline_struct_release(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    switches_data: DataId,
    ptr: Value,
    fallback: FuncRef,
) {
    let check_pre = builder.create_block();
    let check_hdr = builder.create_block();
    let check_static = builder.create_block();
    let check_live = builder.create_block();
    let fast_dec = builder.create_block();
    let slow = builder.create_block();
    let done = builder.create_block();
    builder.set_cold_block(slow);

    // Null release is a common no-op (uninitialized locals / empty match arms).
    builder.ins().brif(ptr, check_pre, &[], done, &[]);

    builder.switch_to_block(check_pre);
    let addressable = ptr_is_struct_addressable(builder, ptr);
    let switches_ok = switches_allow_local_fast(
        codegen,
        builder,
        data_gv_cache,
        switches_data,
        SWITCH_STRUCT_RELEASE_FAST_MASK,
    );
    let pre_ok = builder.ins().band(addressable, switches_ok);
    builder.ins().brif(pre_ok, check_hdr, &[], slow, &[]);

    builder.switch_to_block(check_hdr);
    let magic = builder
        .ins()
        .load(types::I32, MemFlags::trusted(), ptr, STRUCT_MAGIC_FROM_DATA);
    let magic_ok = builder
        .ins()
        .icmp_imm(IntCC::Equal, magic, STRUCT_MAGIC as i64);
    builder.ins().brif(magic_ok, check_live, &[], check_static, &[]);

    builder.switch_to_block(check_static);
    let is_static = builder
        .ins()
        .icmp_imm(IntCC::Equal, magic, STRUCT_STATIC_MAGIC as i64);
    builder.ins().brif(is_static, done, &[], slow, &[]);

    builder.switch_to_block(check_live);
    let flags = builder
        .ins()
        .load(types::I32, MemFlags::trusted(), ptr, STRUCT_FLAGS_FROM_DATA);
    let bad_flags = builder
        .ins()
        .band_imm(flags, (STRUCT_DEAD_MASK | STRUCT_SHARED_MASK) as i64);
    let local_alive = builder.ins().icmp_imm(IntCC::Equal, bad_flags, 0);
    let strong = builder
        .ins()
        .load(types::I32, MemFlags::trusted(), ptr, STRUCT_STRONG_FROM_DATA);
    // Only fast-decrement when `2 <= strong < STRUCT_DTOR_GUARD`: excludes
    // over-release (0), final drop (1), and mid-destructor guards (>= 0x8000_0000).
    let strong_m2 = builder.ins().iadd_imm(strong, -2);
    let not_last = builder.ins().icmp_imm(
        IntCC::UnsignedLessThan,
        strong_m2,
        (STRUCT_DTOR_GUARD - 2) as i64,
    );
    let hdr_ok = builder.ins().band(local_alive, not_last);
    builder.ins().brif(hdr_ok, fast_dec, &[], slow, &[]);

    builder.switch_to_block(fast_dec);
    let next = builder.ins().iadd_imm(strong, -1);
    builder
        .ins()
        .store(MemFlags::trusted(), next, ptr, STRUCT_STRONG_FROM_DATA);
    builder.ins().jump(done, &[]);

    builder.switch_to_block(slow);
    builder.ins().call(fallback, &[ptr]);
    builder.ins().jump(done, &[]);

    builder.switch_to_block(done);
}

/// Inline field-store write barrier `pith_share_into(holder, val, kind)`:
/// validate handle addressability + magic, and call `fallback` only when the
/// holder is already shared.
pub(super) fn inline_share_into(
    builder: &mut FunctionBuilder<'_>,
    args: &[Value],
    fallback: FuncRef,
) -> Value {
    let addressable = ptr_is_struct_addressable(builder, args[0]);
    let check_hdr = builder.create_block();
    let call_block = builder.create_block();
    let done = builder.create_block();
    builder.set_cold_block(call_block);
    builder.ins().brif(addressable, check_hdr, &[], done, &[]);

    builder.switch_to_block(check_hdr);
    let magic = builder
        .ins()
        .load(types::I32, MemFlags::trusted(), args[0], STRUCT_MAGIC_FROM_DATA);
    let magic_ok = builder
        .ins()
        .icmp_imm(IntCC::Equal, magic, STRUCT_MAGIC as i64);
    let shared = struct_shared_mark(builder, args[0]);
    let is_shared = builder.ins().icmp_imm(IntCC::NotEqual, shared, 0);
    let needs_call = builder.ins().band(magic_ok, is_shared);
    builder.ins().brif(needs_call, call_block, &[], done, &[]);

    builder.switch_to_block(call_block);
    builder.ins().call(fallback, &[args[0], args[1], args[2]]);
    builder.ins().jump(done, &[]);

    builder.switch_to_block(done);
    builder.ins().iconst(types::I64, 0)
}

/// Inline local `pith_struct_weak_load_field(ptr, offset)`: bypass the striped
/// lock when `ptr` is live, unshared, and hooks are off.
#[allow(clippy::too_many_arguments)]
pub(super) fn inline_struct_weak_load_field(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    switches_data: DataId,
    args: &[Value],
    upgrade: FuncRef,
    locked: FuncRef,
) -> Value {
    let local = builder.create_block();
    let slow = builder.create_block();
    let done = builder.create_block();
    builder.append_block_param(done, types::I64);
    enter_local_struct_fast_path(
        codegen,
        builder,
        data_gv_cache,
        switches_data,
        SWITCH_STRUCT_RETAIN_FAST_MASK,
        args[0],
        local,
        slow,
    );
    let slot = builder.ins().iadd(args[0], args[1]);
    let target = builder.ins().load(types::I64, MemFlags::new(), slot, 0);
    let call = builder.ins().call(upgrade, &[target]);
    let upgraded = builder.func.dfg.first_result(call);
    jump_with_i64_arg(builder, done, upgraded);
    join_with_fallback_call(builder, slow, done, locked, &[args[0], args[1]])
}

/// Inline local `pith_struct_weak_store_field(ptr, offset, val)`: bypass the
/// striped lock when `ptr` is live, unshared, and hooks are off.
#[allow(clippy::too_many_arguments)]
pub(super) fn inline_struct_weak_store_field(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    switches_data: DataId,
    args: &[Value],
    release: FuncRef,
    locked: FuncRef,
) -> Value {
    let local = builder.create_block();
    let slow = builder.create_block();
    let done = builder.create_block();
    builder.set_cold_block(slow);
    enter_local_struct_fast_path(
        codegen,
        builder,
        data_gv_cache,
        switches_data,
        SWITCH_STRUCT_RETAIN_FAST_MASK,
        args[0],
        local,
        slow,
    );
    let slot = builder.ins().iadd(args[0], args[1]);
    let old = builder.ins().load(types::I64, MemFlags::new(), slot, 0);
    builder.ins().store(MemFlags::new(), args[2], slot, 0);
    let rel_old = builder.create_block();
    builder.set_cold_block(rel_old);
    let has_old = builder.ins().icmp_imm(IntCC::NotEqual, old, 0);
    builder.ins().brif(has_old, rel_old, &[], done, &[]);

    builder.switch_to_block(rel_old);
    builder.ins().call(release, &[old]);
    builder.ins().jump(done, &[]);

    builder.switch_to_block(slow);
    builder.ins().call(locked, &[args[0], args[1], args[2]]);
    builder.ins().jump(done, &[]);

    builder.switch_to_block(done);
    builder.ins().iconst(types::I64, 0)
}
