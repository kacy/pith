//! Shared Cranelift CFG, branch, and magic-handle validation builders used
//! across the inline fast-path modules (`list`, `bytes`, `cstring`, `closure`).

use crate::ir_consumer::instrumentation::cached_data_gv;
use crate::CodeGen;
use cranelift::codegen::ir::{FuncRef, GlobalValue};
use cranelift::prelude::*;
use cranelift_module::DataId;
use pith_runtime::abi::{STRUCT_FLAGS_FROM_DATA, STRUCT_SHARED_MASK};
use std::collections::HashMap;

/// Address of the zeroed `.rodata` `PITH_INVALID_HANDLE_SENTINEL` block.
pub(super) fn sentinel_addr(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    sentinel_data: DataId,
) -> Value {
    let gv = cached_data_gv(codegen, builder, data_gv_cache, sentinel_data);
    builder.ins().global_value(types::I64, gv)
}

/// Block arguments in the form Cranelift's branch builders take.
pub(super) fn block_args<const N: usize>(
    values: [Value; N],
) -> [cranelift::codegen::ir::instructions::BlockArg; N] {
    values.map(cranelift::codegen::ir::instructions::BlockArg::Value)
}

pub(in crate::ir_consumer) fn jump_with_i64_arg(
    builder: &mut FunctionBuilder<'_>,
    block: Block,
    value: Value,
) {
    builder.ins().jump(block, &block_args([value]));
}

pub(super) fn jump_with_two_i64_args(
    builder: &mut FunctionBuilder<'_>,
    block: Block,
    a: Value,
    b: Value,
) {
    builder.ins().jump(block, &block_args([a, b]));
}

/// `brif` carrying one value to `taken` and nothing to `fallthrough`.
pub(super) fn brif_with_i64_arg(
    builder: &mut FunctionBuilder<'_>,
    cond: Value,
    taken: Block,
    a: Value,
    fallthrough: Block,
) {
    builder
        .ins()
        .brif(cond, taken, &block_args([a]), fallthrough, &[]);
}

/// `brif` that carries `a` and `b` to `taken` and nothing to `fallthrough`.
/// Strict-index fast paths route every failed check to one cold slow block
/// that receives the handle and index as block parameters so the fast path
/// stays a single fall-through sequence.
pub(super) fn brif_with_two_i64_args(
    builder: &mut FunctionBuilder<'_>,
    cond: Value,
    taken: Block,
    a: Value,
    b: Value,
    fallthrough: Block,
) {
    builder
        .ins()
        .brif(cond, taken, &block_args([a, b]), fallthrough, &[]);
}

/// Leave for `exit` with `args` when `cond` is set, and otherwise go on in
/// a fresh block, where the builder is left.
pub(super) fn exit_if<const N: usize>(
    builder: &mut FunctionBuilder<'_>,
    cond: Value,
    exit: Block,
    args: [Value; N],
) {
    let edge = builder.create_block();
    let next = builder.create_block();
    builder.ins().brif(cond, edge, &[], next, &[]);
    builder.switch_to_block(edge);
    builder.ins().jump(exit, &block_args(args));
    builder.switch_to_block(next);
}

/// `exit_if` for a condition that is set when the path may go on.
pub(super) fn exit_unless<const N: usize>(
    builder: &mut FunctionBuilder<'_>,
    cond: Value,
    exit: Block,
    args: [Value; N],
) {
    let edge = builder.create_block();
    let next = builder.create_block();
    builder.ins().brif(cond, next, &[], edge, &[]);
    builder.switch_to_block(edge);
    builder.ins().jump(exit, &block_args(args));
    builder.switch_to_block(next);
}

/// The shared mark of the struct `obj` points into: nonzero once another
/// task can reach it. `obj` must be a live struct, never null.
pub(super) fn struct_shared_mark(builder: &mut FunctionBuilder<'_>, obj: Value) -> Value {
    let word = builder
        .ins()
        .load(types::I32, MemFlags::new(), obj, STRUCT_FLAGS_FROM_DATA);
    builder.ins().band_imm(word, STRUCT_SHARED_MASK as i64)
}

/// The slow side of a fast path: fill `slow` with a call to `fallback` on
/// `args` that joins `done` with its result, and leave the builder in
/// `done` on the merged value.
pub(super) fn join_with_fallback_call(
    builder: &mut FunctionBuilder<'_>,
    slow: Block,
    done: Block,
    fallback: FuncRef,
    args: &[Value],
) -> Value {
    builder.set_cold_block(slow);
    builder.switch_to_block(slow);
    let call = builder.ins().call(fallback, args);
    let fallback_result = builder.func.dfg.first_result(call);
    jump_with_i64_arg(builder, done, fallback_result);

    builder.switch_to_block(done);
    builder.block_params(done)[0]
}

/// Join blocks for a 1-argument strict fast path: `done(result)` and cold `slow(handle)`.
pub(super) fn strict_path_blocks_1(builder: &mut FunctionBuilder<'_>) -> (Block, Block) {
    let done = builder.create_block();
    builder.append_block_param(done, types::I64);
    let slow = builder.create_block();
    builder.append_block_param(slow, types::I64);
    builder.set_cold_block(slow);
    (done, slow)
}

/// Join blocks for a 2-argument strict fast path: `done(result)` and cold `slow(handle, index)`.
pub(super) fn strict_path_blocks(builder: &mut FunctionBuilder<'_>) -> (Block, Block) {
    let done = builder.create_block();
    builder.append_block_param(done, types::I64);
    let slow = builder.create_block();
    builder.append_block_param(slow, types::I64);
    builder.append_block_param(slow, types::I64);
    builder.set_cold_block(slow);
    (done, slow)
}

/// Whether `handle` is outside the unmapped null page (`>= 4096`) and
/// `align`-aligned, in one compare: rotating the low s bits to the top
/// (`s = log2 align`) puts aligned handles in `(4096 >> s)..2^(64-s)`,
/// small integers `< 4096` below `4096 >> s`, and misaligned handles with a
/// high bit set. Subtracting `4096 >> s` puts exactly the plausible handles
/// below `2^(64-s) - (4096 >> s)` as unsigned values.
pub(super) fn handle_is_addressable(
    builder: &mut FunctionBuilder<'_>,
    handle: Value,
    align: i64,
) -> Value {
    const MIN_ADDR: u64 = 4096;
    debug_assert!((align as u64).is_power_of_two() && (align as u64) <= MIN_ADDR);
    let shift = align.trailing_zeros() as i64;
    let min_rot = MIN_ADDR >> shift;
    let rotated = builder.ins().rotr_imm(handle, shift);
    let rotated_adj = builder.ins().iadd_imm(rotated, -(min_rot as i64));
    let good_limit = ((1u64 << (64 - shift)) - min_rot) as i64;
    builder
        .ins()
        .icmp_imm(IntCC::UnsignedLessThan, rotated_adj, good_limit)
}

/// Branch to `slow(handle)` unless `handle` is non-null, `align`-aligned, and
/// carries `magic` at `magic_offset`.
pub(super) fn branch_if_not_magic_handle_1(
    builder: &mut FunctionBuilder<'_>,
    handle: Value,
    align: i64,
    magic_offset: i32,
    magic: u32,
    slow: Block,
) {
    let addressable = handle_is_addressable(builder, handle, align);
    let handle_bad = builder.ins().icmp_imm(IntCC::Equal, addressable, 0);
    let check_magic = builder.create_block();
    brif_with_i64_arg(builder, handle_bad, slow, handle, check_magic);
    builder.switch_to_block(check_magic);

    let word = builder
        .ins()
        .load(types::I32, MemFlags::new(), handle, magic_offset);
    let magic_bad = builder
        .ins()
        .icmp_imm(IntCC::NotEqual, word, magic as i64);
    let good = builder.create_block();
    brif_with_i64_arg(builder, magic_bad, slow, handle, good);
    builder.switch_to_block(good);
}

/// Branch to `slow(handle, index)` unless `handle` is non-null, `align`-aligned,
/// and carries `magic` at `magic_offset`.
pub(super) fn branch_if_not_magic_handle(
    builder: &mut FunctionBuilder<'_>,
    handle: Value,
    index: Value,
    align: i64,
    magic_offset: i32,
    magic: u32,
    slow: Block,
) {
    let addressable = handle_is_addressable(builder, handle, align);
    let handle_bad = builder.ins().icmp_imm(IntCC::Equal, addressable, 0);
    let check_magic = builder.create_block();
    brif_with_two_i64_args(builder, handle_bad, slow, handle, index, check_magic);
    builder.switch_to_block(check_magic);

    let word = builder
        .ins()
        .load(types::I32, MemFlags::new(), handle, magic_offset);
    let magic_bad = builder
        .ins()
        .icmp_imm(IntCC::NotEqual, word, magic as i64);
    let good = builder.create_block();
    brif_with_two_i64_args(builder, magic_bad, slow, handle, index, good);
    builder.switch_to_block(good);
}

/// Shared tail of 2-argument strict fast paths: `slow` calls `fallback(handle, index)`
/// and joins `done` with its result.
pub(super) fn finish_strict_fast_path(
    builder: &mut FunctionBuilder<'_>,
    slow: Block,
    done: Block,
    fallback: FuncRef,
) -> Value {
    let params = builder.block_params(slow);
    let (handle, index) = (params[0], params[1]);
    join_with_fallback_call(builder, slow, done, fallback, &[handle, index])
}
