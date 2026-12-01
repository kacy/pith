//! Inline Cranelift fast paths for struct RC operations
//! (`pith_struct_set_dtor`, `pith_struct_retain`, `pith_struct_release`).
//!
//! All three mirror `runtime_core::struct_rc` exactly. Retain and release check
//! `PITH_RUNTIME_SWITCHES` (settled once before `main`) so any diagnostic/GC
//! hook (`PERF_STATS`, `RC_CHECK`, `CYCLE_GC`, `QUARANTINE`) or
//! `PITH_LOCAL_COUNTS=0` transparently falls back to the runtime extern.

use crate::CodeGen;
use cranelift::codegen::ir::FuncRef;
use cranelift::prelude::*;
use cranelift_module::{DataId, Module};
use pith_runtime::abi::{
    STRUCT_DEAD_MASK, STRUCT_DTOR_FROM_DATA, STRUCT_FLAGS_FROM_DATA, STRUCT_HEADER, STRUCT_MAGIC,
    STRUCT_MAGIC_FROM_DATA, STRUCT_SHARED_MASK, STRUCT_STRONG_FROM_DATA, SWITCH_LOCAL_COUNTS,
    SWITCH_STRUCT_RELEASE_FAST_MASK, SWITCH_STRUCT_RETAIN_FAST_MASK,
};

fn ptr_is_struct_addressable(builder: &mut FunctionBuilder<'_>, ptr: Value) -> Value {
    let big_enough =
        builder
            .ins()
            .icmp_imm(IntCC::UnsignedGreaterThanOrEqual, ptr, STRUCT_HEADER as i64);
    let low_bits = builder.ins().band_imm(ptr, 7);
    let aligned = builder.ins().icmp_imm(IntCC::Equal, low_bits, 0);
    builder.ins().band(big_enough, aligned)
}

fn switches_allow_local_fast(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    switches_data: DataId,
    mask: u8,
) -> Value {
    let gv = codegen
        .module
        .declare_data_in_func(switches_data, builder.func);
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

/// Inline `pith_struct_set_dtor(ptr, dtor)`: validate alignment and header
/// magic, then store `dtor` directly at `ptr - 8`. Invalid pointers are a no-op,
/// matching `runtime_core::struct_rc::pith_struct_set_dtor`.
pub(super) fn inline_struct_set_dtor(
    builder: &mut FunctionBuilder<'_>,
    ptr: Value,
    dtor: Value,
) {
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
    switches_data: DataId,
    ptr: Value,
    fallback: FuncRef,
) {
    let addressable = ptr_is_struct_addressable(builder, ptr);
    let switches_ok =
        switches_allow_local_fast(codegen, builder, switches_data, SWITCH_STRUCT_RETAIN_FAST_MASK);
    let pre_ok = builder.ins().band(addressable, switches_ok);

    let check_hdr = builder.create_block();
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
    let flags = builder
        .ins()
        .load(types::I32, MemFlags::trusted(), ptr, STRUCT_FLAGS_FROM_DATA);
    let bad_flags = builder
        .ins()
        .band_imm(flags, (STRUCT_DEAD_MASK | STRUCT_SHARED_MASK) as i64);
    let local_alive = builder.ins().icmp_imm(IntCC::Equal, bad_flags, 0);
    let hdr_ok = builder.ins().band(magic_ok, local_alive);
    builder.ins().brif(hdr_ok, fast_inc, &[], slow, &[]);

    builder.switch_to_block(fast_inc);
    let strong = builder
        .ins()
        .load(types::I32, MemFlags::trusted(), ptr, STRUCT_STRONG_FROM_DATA);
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
/// pointers immediately, decrement `strong` in place when `strong > 1` on an
/// unshared struct with no diagnostic/GC hooks, and fall back to `fallback`
/// only for final drops (`strong <= 1`), shared structs, or hooked modes.
pub(super) fn inline_struct_release(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    switches_data: DataId,
    ptr: Value,
    fallback: FuncRef,
) {
    let check_pre = builder.create_block();
    let check_hdr = builder.create_block();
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
    let flags = builder
        .ins()
        .load(types::I32, MemFlags::trusted(), ptr, STRUCT_FLAGS_FROM_DATA);
    let shared = builder.ins().band_imm(flags, STRUCT_SHARED_MASK as i64);
    let is_local = builder.ins().icmp_imm(IntCC::Equal, shared, 0);
    let strong = builder
        .ins()
        .load(types::I32, MemFlags::trusted(), ptr, STRUCT_STRONG_FROM_DATA);
    let not_last = builder.ins().icmp_imm(IntCC::UnsignedGreaterThan, strong, 1);
    let ok0 = builder.ins().band(magic_ok, is_local);
    let hdr_ok = builder.ins().band(ok0, not_last);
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
