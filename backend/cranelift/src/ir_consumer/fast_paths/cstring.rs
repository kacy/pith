//! Inline fast paths for C-string header reads (`pith_cstring_len`, `pith_cstring_byte_at`).

use super::cfg::{block_args, join_with_fallback_call, jump_with_i64_arg, sentinel_addr};
use crate::ir_consumer::post_passes::loop_hoist;
use crate::CodeGen;
use cranelift::codegen::ir::{FuncRef, GlobalValue};
use cranelift::prelude::*;
use cranelift_module::DataId;
use pith_runtime::abi::{
    CSTRING_ALIGN, CSTRING_HEADER_SIZE, CSTRING_LEN_OFFSET, CSTRING_MAGIC, CSTRING_MAGIC_OFFSET,
    CSTRING_STATIC_MAGIC,
};
use std::collections::HashMap;

const _: () = assert!(CSTRING_STATIC_MAGIC == CSTRING_MAGIC | 1);

/// Read `s`'s length header without a branch, returning `(has_header, len)`.
/// Mirrors `runtime_core::cstring::cstring_header_len`. Uses the zeroed `.rodata`
/// sentinel (`PITH_INVALID_HANDLE_SENTINEL + CSTRING_HEADER_SIZE`) as the
/// stand-in and `loop_hoist::HEADER_FLAGS` (NOT `readonly`, since
/// `pith_cstring_append_many` mutates `data_len` in place and `pith_cstring_release`
/// scrubs `magic` and recycles the block).
fn cstring_header(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    sentinel_data: DataId,
    s: Value,
) -> (Value, Value) {
    let header_size = CSTRING_HEADER_SIZE as i64;
    let min_addr = header_size.max(4096);
    let align_mask = (CSTRING_ALIGN - 1) as i64;
    let big_enough = builder
        .ins()
        .icmp_imm(IntCC::UnsignedGreaterThanOrEqual, s, min_addr);
    let low_bits = builder.ins().band_imm(s, align_mask);
    let aligned = builder.ins().icmp_imm(IntCC::Equal, low_bits, 0);
    let addressable = builder.ins().band(big_enough, aligned);
    let sentinel = sentinel_addr(codegen, builder, data_gv_cache, sentinel_data);
    let stand_in = builder.ins().iadd_imm(sentinel, header_size);
    let magic_data = builder.ins().select(addressable, s, stand_in);

    // Static literal magic differs from heap magic in bit 0 alone, so setting
    // bit 0 checks both in a single compare.
    let flags = loop_hoist::HEADER_FLAGS;
    let magic = builder
        .ins()
        .load(types::I32, flags, magic_data, CSTRING_MAGIC_OFFSET);
    let folded = builder.ins().bor_imm(magic, 1);
    let magic_ok = builder
        .ins()
        .icmp_imm(IntCC::Equal, folded, CSTRING_STATIC_MAGIC as i64);
    let has_header = builder.ins().band(addressable, magic_ok);
    let safe_data = builder.ins().select(has_header, s, stand_in);
    let len = builder
        .ins()
        .load(types::I64, flags, safe_data, CSTRING_LEN_OFFSET);
    (has_header, len)
}

/// Inline `s.byte_at(i)` against the string header length, falling back to
/// `pith_cstring_byte_at` for headerless pointers or out-of-range indices.
pub(super) fn inline_cstring_byte_at(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    sentinel_data: DataId,
    s: Value,
    index: Value,
    fallback: FuncRef,
) -> Value {
    let (has_header, len) = cstring_header(codegen, builder, data_gv_cache, sentinel_data, s);
    let zero = builder.ins().iconst(types::I64, 0);
    let indexable = builder.ins().select(has_header, len, zero);
    let in_bounds = builder.ins().icmp(IntCC::UnsignedLessThan, index, indexable);

    let done = builder.create_block();
    builder.append_block_param(done, types::I64);
    let read = builder.create_block();
    let slow = builder.create_block();
    builder.ins().brif(in_bounds, read, &[], slow, &[]);

    builder.switch_to_block(read);
    let elem_addr = builder.ins().iadd(s, index);
    let byte = builder
        .ins()
        .load(types::I8, MemFlags::trusted(), elem_addr, 0);
    let value = builder.ins().uextend(types::I64, byte);
    jump_with_i64_arg(builder, done, value);

    join_with_fallback_call(builder, slow, done, fallback, &[s, index])
}

/// Inline `s.len()` against the string header length, falling back to
/// `pith_cstring_len` for headerless pointers.
pub(super) fn inline_cstring_len(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    sentinel_data: DataId,
    s: Value,
    fallback: FuncRef,
) -> Value {
    let (has_header, len) = cstring_header(codegen, builder, data_gv_cache, sentinel_data, s);
    let done = builder.create_block();
    builder.append_block_param(done, types::I64);
    let fast = builder.create_block();
    let slow = builder.create_block();
    builder.ins().brif(has_header, fast, &[], slow, &[]);

    builder.switch_to_block(fast);
    jump_with_i64_arg(builder, done, len);

    join_with_fallback_call(builder, slow, done, fallback, &[s])
}

/// Inline `s == "literal"`. Two different strings nearly always differ in
/// their first two bytes, so those are tested here and only a match that is
/// not the same literal calls `pith_cstring_eq`.
///
/// The reads stay inside `s`: every non-null string has a readable byte 0,
/// its terminator if it is empty, and byte 1 is read only once byte 0 has
/// matched a non-zero literal byte. A string holding a zero byte is compared
/// in full by the call, since a zero in the prefix never answers `true`.
pub(in crate::ir_consumer) fn inline_cstring_eq_literal(
    builder: &mut FunctionBuilder<'_>,
    s: Value,
    literal: Value,
    prefix: [u8; 2],
    fallback: FuncRef,
) -> Value {
    let done = builder.create_block();
    builder.append_block_param(done, types::I64);
    let slow = builder.create_block();

    let zero = builder.ins().iconst(types::I64, 0);
    let one = builder.ins().iconst(types::I64, 1);

    // null never equals a literal
    let non_null = builder.create_block();
    builder
        .ins()
        .brif(s, non_null, &[], done, &block_args([zero]));
    builder.switch_to_block(non_null);

    for (offset, expected) in prefix.into_iter().enumerate() {
        let byte = builder
            .ins()
            .load(types::I8, MemFlags::trusted(), s, offset as i32);
        let matches = builder
            .ins()
            .icmp_imm(IntCC::Equal, byte, i64::from(expected as i8));
        let next = builder.create_block();
        builder
            .ins()
            .brif(matches, next, &[], done, &block_args([zero]));
        builder.switch_to_block(next);
        if expected == 0 {
            break;
        }
    }

    let same = builder.ins().icmp(IntCC::Equal, s, literal);
    builder
        .ins()
        .brif(same, done, &block_args([one]), slow, &[]);

    join_with_fallback_call(builder, slow, done, fallback, &[s, literal])
}
