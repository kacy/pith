//! Inline fast paths for `Bytes` indexing, header fields, and word reads.

use super::cfg::{
    brif_with_i64_arg, brif_with_two_i64_args, exit_unless, finish_strict_fast_path,
    handle_is_addressable, join_with_fallback_call, jump_with_i64_arg, sentinel_addr,
    strict_path_blocks, strict_path_blocks_1,
};
use crate::ir_consumer::arith::iconst_of;
use crate::ir_consumer::post_passes::loop_hoist;
use crate::CodeGen;
use cranelift::codegen::ir::{AliasRegion, Endianness, FuncRef, GlobalValue};
use cranelift::prelude::*;
use cranelift_module::DataId;
use pith_runtime::abi::{
    BYTES_DATA_LEN_OFFSET, BYTES_DATA_PTR_OFFSET, BYTES_HANDLE_ALIGN, BYTES_MAGIC,
    BYTES_MAGIC_OFFSET, BYTE_BUFFER_DATA_CAP_OFFSET, BYTE_BUFFER_DATA_LEN_OFFSET,
    BYTE_BUFFER_DATA_PTR_OFFSET, BYTE_BUFFER_HANDLE_ALIGN, BYTE_BUFFER_MAGIC,
    BYTE_BUFFER_MAGIC_OFFSET,
};
use std::collections::HashMap;

/// Byte/word payload loads live in `AliasRegion::Heap` so Cranelift knows they
/// never alias `loop_hoist::HEADER_FLAGS` (`AliasRegion::Table`).
const ELEM_FLAGS: MemFlags = MemFlags::new().with_alias_region(Some(AliasRegion::Heap));
const ELEM_LE_FLAGS: MemFlags = ELEM_FLAGS.with_endianness(Endianness::Little);

/// Read a `PithBytes` header without a branch, returning `(valid, len,
/// data_ptr)`. Uses the zeroed `.rodata` `PITH_INVALID_HANDLE_SENTINEL` as a
/// guaranteed-readable stand-in for invalid handles so the loads carry
/// `loop_hoist::HEADER_FLAGS` (`notrap + can_move + AliasRegion::Table`) without
/// ever touching `.text` or reading past `magic` on non-`PithBytes` pointers.
fn bytes_header(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    sentinel_data: DataId,
    bytes: Value,
) -> (Value, Value, Value) {
    let addressable = handle_is_addressable(builder, bytes, BYTES_HANDLE_ALIGN);
    let sentinel = sentinel_addr(codegen, builder, data_gv_cache, sentinel_data);
    let magic_base = builder.ins().select(addressable, bytes, sentinel);
    let flags = loop_hoist::HEADER_FLAGS;
    let magic = builder
        .ins()
        .load(types::I32, flags, magic_base, BYTES_MAGIC_OFFSET);
    let magic_ok = builder
        .ins()
        .icmp_imm(IntCC::Equal, magic, BYTES_MAGIC as i64);
    let valid = builder.ins().band(addressable, magic_ok);
    let safe_base = builder.ins().select(valid, bytes, sentinel);
    let len = builder
        .ins()
        .load(types::I64, flags, safe_base, BYTES_DATA_LEN_OFFSET);
    let data_ptr = builder
        .ins()
        .load(types::I64, flags, safe_base, BYTES_DATA_PTR_OFFSET);
    (valid, len, data_ptr)
}

pub(super) fn inline_bytes_get(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    sentinel_data: DataId,
    bytes: Value,
    index: Value,
) -> Value {
    let zero = builder.ins().iconst(types::I64, 0);
    let done = builder.create_block();
    builder.append_block_param(done, types::I64);

    let (valid, len, data_ptr) =
        bytes_header(codegen, builder, data_gv_cache, sentinel_data, bytes);
    let limit = builder.ins().select(valid, len, zero);
    let in_bounds = builder.ins().icmp(IntCC::UnsignedLessThan, index, limit);
    exit_unless(builder, in_bounds, done, [zero]);

    let elem_addr = builder.ins().iadd(data_ptr, index);
    let byte = builder.ins().load(types::I8, ELEM_FLAGS, elem_addr, 0);
    let value = builder.ins().uextend(types::I64, byte);
    jump_with_i64_arg(builder, done, value);

    builder.switch_to_block(done);
    builder.block_params(done)[0]
}

/// Inline strict `bytes[i]` (`pith_bytes_get_strict`) with hoistable header
/// validation and a single unsigned bounds compare.
pub(super) fn inline_bytes_get_strict(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    sentinel_data: DataId,
    bytes: Value,
    index: Value,
    fallback: FuncRef,
) -> Value {
    let (done, slow) = strict_path_blocks(builder);
    let (valid, len, data_ptr) =
        bytes_header(codegen, builder, data_gv_cache, sentinel_data, bytes);
    let zero = builder.ins().iconst(types::I64, 0);
    let limit = builder.ins().select(valid, len, zero);
    let out_of_bounds = builder
        .ins()
        .icmp(IntCC::UnsignedGreaterThanOrEqual, index, limit);
    let read = builder.create_block();
    brif_with_two_i64_args(builder, out_of_bounds, slow, bytes, index, read);
    builder.switch_to_block(read);

    let elem_addr = builder.ins().iadd(data_ptr, index);
    let byte = builder.ins().load(types::I8, ELEM_FLAGS, elem_addr, 0);
    let value = builder.ins().uextend(types::I64, byte);
    jump_with_i64_arg(builder, done, value);

    finish_strict_fast_path(builder, slow, done, fallback)
}

/// Inline `bytes.len()` or `pith_bytes_data_ptr()` via the hoistable `Bytes` header read.
pub(super) fn inline_bytes_field(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    sentinel_data: DataId,
    bytes: Value,
    want_len: bool,
    fallback: FuncRef,
) -> Value {
    let (done, slow) = strict_path_blocks_1(builder);
    let (valid, len, data_ptr) =
        bytes_header(codegen, builder, data_gv_cache, sentinel_data, bytes);
    let invalid = builder.ins().icmp_imm(IntCC::Equal, valid, 0);
    let fast = builder.create_block();
    brif_with_i64_arg(builder, invalid, slow, bytes, fast);

    builder.switch_to_block(fast);
    jump_with_i64_arg(builder, done, if want_len { len } else { data_ptr });

    let handle = builder.block_params(slow)[0];
    join_with_fallback_call(builder, slow, done, fallback, &[handle])
}

/// Inline `bytes.read_word` for the common case (`count` in `1..=8` with
/// `off + 8 <= len`) as one 8-byte load and mask, with hoistable header checks
/// and a single unsigned range test on `off`.
#[allow(clippy::too_many_arguments)]
pub(super) fn inline_bytes_read_word(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    sentinel_data: DataId,
    bytes: Value,
    off: Value,
    count: Value,
    fallback: FuncRef,
) -> Value {
    let (valid, len, data_ptr) =
        bytes_header(codegen, builder, data_gv_cache, sentinel_data, bytes);
    let zero = builder.ins().iconst(types::I64, 0);
    let limit = builder.ins().select(valid, len, zero);
    // Valid offsets satisfy 0 <= off <= limit - 8 (i.e. off <u limit - 7 when
    // limit >= 8, and never when limit < 8). All inputs here are loop-invariant.
    let has_eight = builder
        .ins()
        .icmp_imm(IntCC::UnsignedGreaterThanOrEqual, limit, 8);
    let limit_m7 = builder.ins().iadd_imm(limit, -7);
    let max_off_excl = builder.ins().select(has_eight, limit_m7, zero);
    let off_ok = builder.ins().icmp(IntCC::UnsignedLessThan, off, max_off_excl);

    let count_m1 = builder.ins().iadd_imm(count, -1);
    let count_ok = builder
        .ins()
        .icmp_imm(IntCC::UnsignedLessThan, count_m1, 8);
    let fast_ok = builder.ins().band(count_ok, off_ok);

    let done = builder.create_block();
    builder.append_block_param(done, types::I64);
    let read = builder.create_block();
    let slow = builder.create_block();
    builder.ins().brif(fast_ok, read, &[], slow, &[]);

    builder.switch_to_block(read);
    let addr = builder.ins().iadd(data_ptr, off);
    let word = builder.ins().load(types::I64, ELEM_LE_FLAGS, addr, 0);
    let eight = builder.ins().iconst(types::I64, 8);
    let spare = builder.ins().isub(eight, count);
    let shift_bits = builder.ins().ishl_imm(spare, 3);
    let all_ones = builder.ins().iconst(types::I64, -1);
    let mask = builder.ins().ushr(all_ones, shift_bits);
    let value = builder.ins().band(word, mask);
    jump_with_i64_arg(builder, done, value);

    join_with_fallback_call(builder, slow, done, fallback, &[bytes, off, count])
}

/// Shared header validation and loop-invariant upper bound for 16-byte vector
/// mask intrinsics (`off <u (has_16 && extra_ok ? limit - 15 : 0)`).
/// Folding `extra_ok` into `max_off_excl` keeps the fast-path branch a single
/// unsigned compare on `off`, letting `loop_hoist` and `loop_bce` hoist/elide it.
#[allow(clippy::too_many_arguments)]
fn bytes_mask16_guard(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    sentinel_data: DataId,
    bytes: Value,
    off: Value,
    extra_ok: Option<Value>,
) -> (Value, Value) {
    let (valid, len, data_ptr) =
        bytes_header(codegen, builder, data_gv_cache, sentinel_data, bytes);
    let zero = builder.ins().iconst(types::I64, 0);
    let limit = builder.ins().select(valid, len, zero);
    let has_16 = builder
        .ins()
        .icmp_imm(IntCC::UnsignedGreaterThanOrEqual, limit, 16);
    let ok = match extra_ok {
        Some(cond) => builder.ins().band(has_16, cond),
        None => has_16,
    };
    let limit_m15 = builder.ins().iadd_imm(limit, -15);
    let max_off_excl = builder.ins().select(ok, limit_m15, zero);
    let fast_ok = builder.ins().icmp(IntCC::UnsignedLessThan, off, max_off_excl);
    (data_ptr, fast_ok)
}

/// Inline `bytes_mask_eq16(bytes, off, byte)`: 16-byte unaligned vector load
/// (`ELEM_FLAGS`), lane-wise byte equality against `splat(byte)`, and
/// `vhigh_bits` into a 16-bit `i64` mask.
#[allow(clippy::too_many_arguments)]
pub(super) fn inline_bytes_mask_eq16(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    sentinel_data: DataId,
    bytes: Value,
    off: Value,
    byte: Value,
    fallback: FuncRef,
) -> Value {
    let byte_ok = if iconst_of(builder.func, byte).is_some_and(|c| (0..=255).contains(&c)) {
        None
    } else {
        Some(
            builder
                .ins()
                .icmp_imm(IntCC::UnsignedLessThanOrEqual, byte, 255),
        )
    };
    let (data_ptr, fast_ok) = bytes_mask16_guard(
        codegen,
        builder,
        data_gv_cache,
        sentinel_data,
        bytes,
        off,
        byte_ok,
    );

    let done = builder.create_block();
    builder.append_block_param(done, types::I64);
    let read = builder.create_block();
    let slow = builder.create_block();
    builder.set_cold_block(slow);
    builder.ins().brif(fast_ok, read, &[], slow, &[]);

    builder.switch_to_block(read);
    let addr = builder.ins().iadd(data_ptr, off);
    let chunk = builder.ins().load(types::I8X16, ELEM_FLAGS, addr, 0);
    let b_i8 = builder.ins().ireduce(types::I8, byte);
    let sv = builder.ins().splat(types::I8X16, b_i8);
    let cmp = builder.ins().icmp(IntCC::Equal, chunk, sv);
    let mask = builder.ins().vhigh_bits(types::I64, cmp);
    jump_with_i64_arg(builder, done, mask);

    join_with_fallback_call(builder, slow, done, fallback, &[bytes, off, byte])
}

/// Inline `bytes_mask_any4_16(bytes, off, b0, b1, b2, b3)`: 16-byte unaligned
/// vector load (`ELEM_FLAGS`), 4-way byte equality `bor` tree, and `vhigh_bits`
/// into a 16-bit `i64` mask.
#[allow(clippy::too_many_arguments)]
pub(super) fn inline_bytes_mask_any4_16(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    sentinel_data: DataId,
    bytes: Value,
    off: Value,
    b0: Value,
    b1: Value,
    b2: Value,
    b3: Value,
    fallback: FuncRef,
) -> Value {
    let all_in_u8 = [b0, b1, b2, b3]
        .into_iter()
        .all(|v| iconst_of(builder.func, v).is_some_and(|c| (0..=255).contains(&c)));
    let bytes_ok = if all_in_u8 {
        None
    } else {
        let or01 = builder.ins().bor(b0, b1);
        let or23 = builder.ins().bor(b2, b3);
        let or_all = builder.ins().bor(or01, or23);
        Some(
            builder
                .ins()
                .icmp_imm(IntCC::UnsignedLessThanOrEqual, or_all, 255),
        )
    };
    let (data_ptr, fast_ok) = bytes_mask16_guard(
        codegen,
        builder,
        data_gv_cache,
        sentinel_data,
        bytes,
        off,
        bytes_ok,
    );

    let done = builder.create_block();
    builder.append_block_param(done, types::I64);
    let read = builder.create_block();
    let slow = builder.create_block();
    builder.set_cold_block(slow);
    builder.ins().brif(fast_ok, read, &[], slow, &[]);

    builder.switch_to_block(read);
    let addr = builder.ins().iadd(data_ptr, off);
    let chunk = builder.ins().load(types::I8X16, ELEM_FLAGS, addr, 0);
    let b0_i8 = builder.ins().ireduce(types::I8, b0);
    let s0 = builder.ins().splat(types::I8X16, b0_i8);
    let c0 = builder.ins().icmp(IntCC::Equal, chunk, s0);
    let b1_i8 = builder.ins().ireduce(types::I8, b1);
    let s1 = builder.ins().splat(types::I8X16, b1_i8);
    let c1 = builder.ins().icmp(IntCC::Equal, chunk, s1);
    let b2_i8 = builder.ins().ireduce(types::I8, b2);
    let s2 = builder.ins().splat(types::I8X16, b2_i8);
    let c2 = builder.ins().icmp(IntCC::Equal, chunk, s2);
    let b3_i8 = builder.ins().ireduce(types::I8, b3);
    let s3 = builder.ins().splat(types::I8X16, b3_i8);
    let c3 = builder.ins().icmp(IntCC::Equal, chunk, s3);
    let m01 = builder.ins().bor(c0, c1);
    let m23 = builder.ins().bor(c2, c3);
    let m = builder.ins().bor(m01, m23);
    let mask = builder.ins().vhigh_bits(types::I64, m);
    jump_with_i64_arg(builder, done, mask);

    join_with_fallback_call(builder, slow, done, fallback, &[bytes, off, b0, b1, b2, b3])
}

/// Inline `bytes_mask_lt16(bytes, off, bound)`: 16-byte unaligned vector load
/// (`ELEM_FLAGS`), lane-wise unsigned less-than against `splat(bound)` for
/// `bound in 1..=255`, and `vhigh_bits` into a 16-bit `i64` mask.
#[allow(clippy::too_many_arguments)]
pub(super) fn inline_bytes_mask_lt16(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    sentinel_data: DataId,
    bytes: Value,
    off: Value,
    bound: Value,
    fallback: FuncRef,
) -> Value {
    let bound_ok = if iconst_of(builder.func, bound).is_some_and(|c| (1..=255).contains(&c)) {
        None
    } else {
        let bound_m1 = builder.ins().iadd_imm(bound, -1);
        Some(
            builder
                .ins()
                .icmp_imm(IntCC::UnsignedLessThan, bound_m1, 255),
        )
    };
    let (data_ptr, fast_ok) = bytes_mask16_guard(
        codegen,
        builder,
        data_gv_cache,
        sentinel_data,
        bytes,
        off,
        bound_ok,
    );

    let done = builder.create_block();
    builder.append_block_param(done, types::I64);
    let read = builder.create_block();
    let slow = builder.create_block();
    builder.set_cold_block(slow);
    builder.ins().brif(fast_ok, read, &[], slow, &[]);

    builder.switch_to_block(read);
    let addr = builder.ins().iadd(data_ptr, off);
    let chunk = builder.ins().load(types::I8X16, ELEM_FLAGS, addr, 0);
    let b_i8 = builder.ins().ireduce(types::I8, bound);
    let sv = builder.ins().splat(types::I8X16, b_i8);
    let cmp = builder.ins().icmp(IntCC::UnsignedLessThan, chunk, sv);
    let mask = builder.ins().vhigh_bits(types::I64, cmp);
    jump_with_i64_arg(builder, done, mask);

    join_with_fallback_call(builder, slow, done, fallback, &[bytes, off, bound])
}

/// Inline `byte_buffer_write_word(handle, word, count)` for the common case
/// (`count` in `1..=8` with `cap - len >= 8`): one unaligned 8-byte little-endian
/// store and length increment, falling back to `pith_byte_buffer_write_word` when
/// growth or error reporting is needed.
pub(super) fn inline_byte_buffer_write_word(
    builder: &mut FunctionBuilder<'_>,
    handle: Value,
    word: Value,
    count: Value,
    fallback: FuncRef,
) -> Value {
    let addressable = handle_is_addressable(builder, handle, BYTE_BUFFER_HANDLE_ALIGN);
    let count_m1 = builder.ins().iadd_imm(count, -1);
    let count_ok = builder
        .ins()
        .icmp_imm(IntCC::UnsignedLessThan, count_m1, 8);
    let pre_ok = builder.ins().band(addressable, count_ok);

    let done = builder.create_block();
    builder.append_block_param(done, types::I64);
    let check_magic = builder.create_block();
    let check_cap = builder.create_block();
    let write = builder.create_block();
    let slow = builder.create_block();
    builder.ins().brif(pre_ok, check_magic, &[], slow, &[]);

    builder.switch_to_block(check_magic);
    let magic =
        builder
            .ins()
            .load(types::I32, MemFlags::trusted(), handle, BYTE_BUFFER_MAGIC_OFFSET);
    let magic_ok = builder
        .ins()
        .icmp_imm(IntCC::Equal, magic, BYTE_BUFFER_MAGIC as i64);
    builder.ins().brif(magic_ok, check_cap, &[], slow, &[]);

    builder.switch_to_block(check_cap);
    let len = builder.ins().load(
        types::I64,
        MemFlags::trusted(),
        handle,
        BYTE_BUFFER_DATA_LEN_OFFSET,
    );
    let cap = builder.ins().load(
        types::I64,
        MemFlags::trusted(),
        handle,
        BYTE_BUFFER_DATA_CAP_OFFSET,
    );
    let spare = builder.ins().isub(cap, len);
    let has_room = builder
        .ins()
        .icmp_imm(IntCC::UnsignedGreaterThanOrEqual, spare, 8);
    builder.ins().brif(has_room, write, &[], slow, &[]);

    builder.switch_to_block(write);
    let data_ptr = builder.ins().load(
        types::I64,
        MemFlags::trusted(),
        handle,
        BYTE_BUFFER_DATA_PTR_OFFSET,
    );
    let dst = builder.ins().iadd(data_ptr, len);
    // `dst` can be at any byte alignment; do not assert alignment via `MemFlags::trusted()`.
    let unaligned_le = MemFlags::new()
        .with_notrap()
        .with_endianness(Endianness::Little);
    builder.ins().store(unaligned_le, word, dst, 0);
    let new_len = builder.ins().iadd(len, count);
    builder.ins().store(
        MemFlags::trusted(),
        new_len,
        handle,
        BYTE_BUFFER_DATA_LEN_OFFSET,
    );
    let one = builder.ins().iconst(types::I64, 1);
    jump_with_i64_arg(builder, done, one);

    join_with_fallback_call(builder, slow, done, fallback, &[handle, word, count])
}

/// Inline fast path for `byte_buffer_len(handle) -> i64`.
pub(super) fn inline_byte_buffer_len(
    builder: &mut FunctionBuilder<'_>,
    handle: Value,
    fallback: FuncRef,
) -> Value {
    let done = builder.create_block();
    builder.append_block_param(done, types::I64);

    let pre_ok = handle_is_addressable(builder, handle, BYTE_BUFFER_HANDLE_ALIGN);

    let check_magic = builder.create_block();
    let read_len = builder.create_block();
    let slow = builder.create_block();
    builder.set_cold_block(slow);
    builder.ins().brif(pre_ok, check_magic, &[], slow, &[]);

    builder.switch_to_block(check_magic);
    let magic =
        builder
            .ins()
            .load(types::I32, MemFlags::trusted(), handle, BYTE_BUFFER_MAGIC_OFFSET);
    let magic_ok = builder
        .ins()
        .icmp_imm(IntCC::Equal, magic, BYTE_BUFFER_MAGIC as i64);
    builder.ins().brif(magic_ok, read_len, &[], slow, &[]);

    builder.switch_to_block(read_len);
    let len = builder.ins().load(
        types::I64,
        MemFlags::trusted(),
        handle,
        BYTE_BUFFER_DATA_LEN_OFFSET,
    );
    jump_with_i64_arg(builder, done, len);

    join_with_fallback_call(builder, slow, done, fallback, &[handle])
}

/// Inline fast path for `byte_buffer_write_byte(handle, value) -> i64`.
/// Handles the common in-capacity single-byte write without an FFI call;
/// out-of-range bytes, growth, and invalid handles fall back to the runtime.
pub(super) fn inline_byte_buffer_write_byte(
    builder: &mut FunctionBuilder<'_>,
    handle: Value,
    value: Value,
    fallback: FuncRef,
) -> Value {
    let done = builder.create_block();
    builder.append_block_param(done, types::I64);

    let addressable = handle_is_addressable(builder, handle, BYTE_BUFFER_HANDLE_ALIGN);
    let val_ok = builder
        .ins()
        .icmp_imm(IntCC::UnsignedLessThanOrEqual, value, 255);
    let pre_ok = builder.ins().band(addressable, val_ok);

    let check_magic = builder.create_block();
    let check_cap = builder.create_block();
    let write = builder.create_block();
    let slow = builder.create_block();
    builder.set_cold_block(slow);
    builder.ins().brif(pre_ok, check_magic, &[], slow, &[]);

    builder.switch_to_block(check_magic);
    let magic =
        builder
            .ins()
            .load(types::I32, MemFlags::trusted(), handle, BYTE_BUFFER_MAGIC_OFFSET);
    let magic_ok = builder
        .ins()
        .icmp_imm(IntCC::Equal, magic, BYTE_BUFFER_MAGIC as i64);
    builder.ins().brif(magic_ok, check_cap, &[], slow, &[]);

    builder.switch_to_block(check_cap);
    let len = builder.ins().load(
        types::I64,
        MemFlags::trusted(),
        handle,
        BYTE_BUFFER_DATA_LEN_OFFSET,
    );
    let cap = builder.ins().load(
        types::I64,
        MemFlags::trusted(),
        handle,
        BYTE_BUFFER_DATA_CAP_OFFSET,
    );
    let has_room = builder.ins().icmp(IntCC::UnsignedLessThan, len, cap);
    builder.ins().brif(has_room, write, &[], slow, &[]);

    builder.switch_to_block(write);
    let data_ptr = builder.ins().load(
        types::I64,
        MemFlags::trusted(),
        handle,
        BYTE_BUFFER_DATA_PTR_OFFSET,
    );
    let dst = builder.ins().iadd(data_ptr, len);
    let byte = builder.ins().ireduce(types::I8, value);
    builder
        .ins()
        .store(MemFlags::new().with_notrap(), byte, dst, 0);
    let new_len = builder.ins().iadd_imm(len, 1);
    builder.ins().store(
        MemFlags::trusted(),
        new_len,
        handle,
        BYTE_BUFFER_DATA_LEN_OFFSET,
    );
    let one = builder.ins().iconst(types::I64, 1);
    jump_with_i64_arg(builder, done, one);

    join_with_fallback_call(builder, slow, done, fallback, &[handle, value])
}
