//! Inline fast paths for `Bytes` indexing, header fields, and word reads.

use super::cfg::{
    branch_if_not_magic_handle, branch_if_not_magic_handle_1, brif_with_two_i64_args, exit_if,
    exit_unless, finish_strict_fast_path, handle_is_addressable, join_with_fallback_call,
    jump_with_i64_arg, strict_path_blocks, strict_path_blocks_1,
};
use cranelift::codegen::ir::FuncRef;
use cranelift::prelude::*;
use pith_runtime::abi::{
    BYTES_DATA_LEN_OFFSET, BYTES_DATA_PTR_OFFSET, BYTES_HANDLE_ALIGN, BYTES_MAGIC,
    BYTES_MAGIC_OFFSET,
};

pub(super) fn inline_bytes_get(
    builder: &mut FunctionBuilder<'_>,
    bytes: Value,
    index: Value,
) -> Value {
    let zero = builder.ins().iconst(types::I64, 0);
    let done = builder.create_block();
    builder.append_block_param(done, types::I64);

    let addressable = handle_is_addressable(builder, bytes, BYTES_HANDLE_ALIGN);
    exit_unless(builder, addressable, done, [zero]);

    let magic = builder
        .ins()
        .load(types::I32, MemFlags::new(), bytes, BYTES_MAGIC_OFFSET);
    let magic_bad = builder
        .ins()
        .icmp_imm(IntCC::NotEqual, magic, BYTES_MAGIC as i64);
    exit_if(builder, magic_bad, done, [zero]);

    let index_is_negative = builder.ins().icmp_imm(IntCC::SignedLessThan, index, 0);
    exit_if(builder, index_is_negative, done, [zero]);

    let data_ptr = builder
        .ins()
        .load(types::I64, MemFlags::new(), bytes, BYTES_DATA_PTR_OFFSET);
    let len = builder
        .ins()
        .load(types::I64, MemFlags::new(), bytes, BYTES_DATA_LEN_OFFSET);
    let out_of_bounds = builder
        .ins()
        .icmp(IntCC::UnsignedGreaterThanOrEqual, index, len);
    exit_if(builder, out_of_bounds, done, [zero]);

    let elem_addr = builder.ins().iadd(data_ptr, index);
    let byte = builder.ins().load(types::I8, MemFlags::new(), elem_addr, 0);
    let value = builder.ins().uextend(types::I64, byte);
    jump_with_i64_arg(builder, done, value);

    builder.switch_to_block(done);
    builder.block_params(done)[0]
}

/// Inline strict `bytes[i]` (`pith_bytes_get_strict`) with magic validation
/// and a single unsigned bounds compare.
pub(super) fn inline_bytes_get_strict(
    builder: &mut FunctionBuilder<'_>,
    bytes: Value,
    index: Value,
    fallback: FuncRef,
) -> Value {
    let (done, slow) = strict_path_blocks(builder);

    branch_if_not_magic_handle(
        builder,
        bytes,
        index,
        BYTES_HANDLE_ALIGN,
        BYTES_MAGIC_OFFSET,
        BYTES_MAGIC,
        slow,
    );

    let len = builder
        .ins()
        .load(types::I64, MemFlags::new(), bytes, BYTES_DATA_LEN_OFFSET);
    let out_of_bounds = builder
        .ins()
        .icmp(IntCC::UnsignedGreaterThanOrEqual, index, len);
    let read = builder.create_block();
    brif_with_two_i64_args(builder, out_of_bounds, slow, bytes, index, read);
    builder.switch_to_block(read);

    let data_ptr = builder
        .ins()
        .load(types::I64, MemFlags::new(), bytes, BYTES_DATA_PTR_OFFSET);
    let elem_addr = builder.ins().iadd(data_ptr, index);
    let byte = builder.ins().load(types::I8, MemFlags::new(), elem_addr, 0);
    let value = builder.ins().uextend(types::I64, byte);
    jump_with_i64_arg(builder, done, value);

    finish_strict_fast_path(builder, slow, done, fallback)
}

/// Inline a one-word field read off a magic-checked handle (`bytes.len()`, `bytes_data_ptr`).
#[allow(clippy::too_many_arguments)]
pub(super) fn inline_handle_field(
    builder: &mut FunctionBuilder<'_>,
    handle: Value,
    align: i64,
    magic_offset: i32,
    magic: u32,
    field_offset: i32,
    fallback: FuncRef,
) -> Value {
    let (done, slow) = strict_path_blocks_1(builder);

    branch_if_not_magic_handle_1(builder, handle, align, magic_offset, magic, slow);
    let field = builder
        .ins()
        .load(types::I64, MemFlags::new(), handle, field_offset);
    jump_with_i64_arg(builder, done, field);

    let handle = builder.block_params(slow)[0];
    join_with_fallback_call(builder, slow, done, fallback, &[handle])
}

/// Inline `bytes.read_word` for the common case (`count` in `1..=8` with
/// `off + 8 <= len`) as one 8-byte load and mask.
pub(super) fn inline_bytes_read_word(
    builder: &mut FunctionBuilder<'_>,
    bytes: Value,
    off: Value,
    count: Value,
    fallback: FuncRef,
) -> Value {
    let done = builder.create_block();
    builder.append_block_param(done, types::I64);
    let slow = builder.create_block();

    let addressable = handle_is_addressable(builder, bytes, BYTES_HANDLE_ALIGN);
    let after_align = builder.create_block();
    builder.ins().brif(addressable, after_align, &[], slow, &[]);
    builder.switch_to_block(after_align);

    let magic = builder
        .ins()
        .load(types::I32, MemFlags::new(), bytes, BYTES_MAGIC_OFFSET);
    let magic_bad = builder
        .ins()
        .icmp_imm(IntCC::NotEqual, magic, BYTES_MAGIC as i64);
    let after_magic = builder.create_block();
    builder.ins().brif(magic_bad, slow, &[], after_magic, &[]);
    builder.switch_to_block(after_magic);

    let count_m1 = builder.ins().iadd_imm(count, -1);
    let count_bad = builder
        .ins()
        .icmp_imm(IntCC::UnsignedGreaterThanOrEqual, count_m1, 8);
    let after_count = builder.create_block();
    builder.ins().brif(count_bad, slow, &[], after_count, &[]);
    builder.switch_to_block(after_count);

    let off_neg = builder.ins().icmp_imm(IntCC::SignedLessThan, off, 0);
    let after_neg = builder.create_block();
    builder.ins().brif(off_neg, slow, &[], after_neg, &[]);
    builder.switch_to_block(after_neg);

    let len = builder
        .ins()
        .load(types::I64, MemFlags::new(), bytes, BYTES_DATA_LEN_OFFSET);
    let off_p8 = builder.ins().iadd_imm(off, 8);
    let no_room = builder.ins().icmp(IntCC::UnsignedGreaterThan, off_p8, len);
    let read = builder.create_block();
    builder.ins().brif(no_room, slow, &[], read, &[]);
    builder.switch_to_block(read);

    let data_ptr = builder
        .ins()
        .load(types::I64, MemFlags::new(), bytes, BYTES_DATA_PTR_OFFSET);
    let addr = builder.ins().iadd(data_ptr, off);
    let word = builder.ins().load(types::I64, MemFlags::new(), addr, 0);
    let eight = builder.ins().iconst(types::I64, 8);
    let spare = builder.ins().isub(eight, count);
    let shift_bits = builder.ins().ishl_imm(spare, 3);
    let all_ones = builder.ins().iconst(types::I64, -1);
    let mask = builder.ins().ushr(all_ones, shift_bits);
    let value = builder.ins().band(word, mask);
    jump_with_i64_arg(builder, done, value);

    join_with_fallback_call(builder, slow, done, fallback, &[bytes, off, count])
}
