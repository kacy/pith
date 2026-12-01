//! Inline fast paths for `Bytes` indexing, header fields, and word reads.

use super::cfg::{
    brif_with_i64_arg, brif_with_two_i64_args, exit_unless, finish_strict_fast_path,
    handle_is_addressable, join_with_fallback_call, jump_with_i64_arg, strict_path_blocks,
    strict_path_blocks_1,
};
use crate::ir_consumer::post_passes::loop_hoist;
use cranelift::codegen::ir::{AliasRegion, FuncRef};
use cranelift::prelude::*;
use pith_runtime::abi::{
    BYTES_DATA_LEN_OFFSET, BYTES_DATA_PTR_OFFSET, BYTES_HANDLE_ALIGN, BYTES_MAGIC,
    BYTES_MAGIC_OFFSET, BYTE_BUFFER_DATA_CAP_OFFSET, BYTE_BUFFER_DATA_LEN_OFFSET,
    BYTE_BUFFER_DATA_PTR_OFFSET, BYTE_BUFFER_HANDLE_ALIGN, BYTE_BUFFER_MAGIC,
    BYTE_BUFFER_MAGIC_OFFSET,
};

/// Byte/word payload loads live in `AliasRegion::Heap` so Cranelift knows they
/// never alias `loop_hoist::HEADER_FLAGS` (`AliasRegion::Table`).
const ELEM_FLAGS: MemFlags = MemFlags::new().with_alias_region(Some(AliasRegion::Heap));

/// Read a `PithBytes` header without a branch, returning `(valid, len,
/// data_ptr)`. Uses `anchor`'s mapped code address as a safe stand-in for
/// invalid handles so the loads carry `loop_hoist::HEADER_FLAGS` (`notrap +
/// can_move + AliasRegion::Table`): call-free loops (and `LOOP_KEEP_CALLS`
/// loops) hoist them to the preheader while calls like `pith_bytes_release`
/// still invalidate cached magic words on stale handles.
fn bytes_header(
    builder: &mut FunctionBuilder<'_>,
    bytes: Value,
    anchor: FuncRef,
) -> (Value, Value, Value) {
    let addressable = handle_is_addressable(builder, bytes, BYTES_HANDLE_ALIGN);
    let anchor_code = builder.ins().func_addr(types::I64, anchor);
    let base = builder.ins().select(addressable, bytes, anchor_code);
    let flags = loop_hoist::HEADER_FLAGS;
    let magic = builder
        .ins()
        .load(types::I32, flags, base, BYTES_MAGIC_OFFSET);
    let magic_ok = builder
        .ins()
        .icmp_imm(IntCC::Equal, magic, BYTES_MAGIC as i64);
    let valid = builder.ins().band(addressable, magic_ok);
    let len = builder
        .ins()
        .load(types::I64, flags, base, BYTES_DATA_LEN_OFFSET);
    let data_ptr = builder
        .ins()
        .load(types::I64, flags, base, BYTES_DATA_PTR_OFFSET);
    (valid, len, data_ptr)
}

pub(super) fn inline_bytes_get(
    builder: &mut FunctionBuilder<'_>,
    bytes: Value,
    index: Value,
    anchor: FuncRef,
) -> Value {
    let zero = builder.ins().iconst(types::I64, 0);
    let done = builder.create_block();
    builder.append_block_param(done, types::I64);

    let (valid, len, data_ptr) = bytes_header(builder, bytes, anchor);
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
    builder: &mut FunctionBuilder<'_>,
    bytes: Value,
    index: Value,
    fallback: FuncRef,
    anchor: FuncRef,
) -> Value {
    let (done, slow) = strict_path_blocks(builder);
    let (valid, len, data_ptr) = bytes_header(builder, bytes, anchor);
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
    builder: &mut FunctionBuilder<'_>,
    bytes: Value,
    want_len: bool,
    fallback: FuncRef,
    anchor: FuncRef,
) -> Value {
    let (done, slow) = strict_path_blocks_1(builder);
    let (valid, len, data_ptr) = bytes_header(builder, bytes, anchor);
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
pub(super) fn inline_bytes_read_word(
    builder: &mut FunctionBuilder<'_>,
    bytes: Value,
    off: Value,
    count: Value,
    fallback: FuncRef,
) -> Value {
    let (valid, len, data_ptr) = bytes_header(builder, bytes, fallback);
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
    let word = builder.ins().load(types::I64, ELEM_FLAGS, addr, 0);
    let eight = builder.ins().iconst(types::I64, 8);
    let spare = builder.ins().isub(eight, count);
    let shift_bits = builder.ins().ishl_imm(spare, 3);
    let all_ones = builder.ins().iconst(types::I64, -1);
    let mask = builder.ins().ushr(all_ones, shift_bits);
    let value = builder.ins().band(word, mask);
    jump_with_i64_arg(builder, done, value);

    join_with_fallback_call(builder, slow, done, fallback, &[bytes, off, count])
}

/// Inline `byte_buffer_write_word(handle, word, count)` for the common case
/// (`count` in `1..=8` with `cap - len >= 8`): one unaligned 8-byte store and
/// length increment, falling back to `pith_byte_buffer_write_word` when growth
/// or error reporting is needed. Kept under `INLINE_MAX_INSTS` with no data
/// globals so `std.bytes.ByteBuffer.write_word` inlines into callers.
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
    let check_hdr = builder.create_block();
    let write = builder.create_block();
    let slow = builder.create_block();
    builder.ins().brif(pre_ok, check_hdr, &[], slow, &[]);

    builder.switch_to_block(check_hdr);
    let magic =
        builder
            .ins()
            .load(types::I32, MemFlags::trusted(), handle, BYTE_BUFFER_MAGIC_OFFSET);
    let magic_ok = builder
        .ins()
        .icmp_imm(IntCC::Equal, magic, BYTE_BUFFER_MAGIC as i64);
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
    let fast_ok = builder.ins().band(magic_ok, has_room);
    builder.ins().brif(fast_ok, write, &[], slow, &[]);

    builder.switch_to_block(write);
    let data_ptr = builder.ins().load(
        types::I64,
        MemFlags::trusted(),
        handle,
        BYTE_BUFFER_DATA_PTR_OFFSET,
    );
    let dst = builder.ins().iadd(data_ptr, len);
    builder.ins().store(MemFlags::trusted(), word, dst, 0);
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
