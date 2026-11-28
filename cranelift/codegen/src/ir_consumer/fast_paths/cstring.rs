//! Inline fast paths for C-string header reads (`string_len`, `byte_at`).

use super::cfg::{join_with_fallback_call, jump_with_i64_arg};
use cranelift::codegen::ir::FuncRef;
use cranelift::prelude::*;
use pith_runtime::abi::{
    CSTRING_ALIGN, CSTRING_HEADER_SIZE, CSTRING_LEN_OFFSET, CSTRING_MAGIC, CSTRING_MAGIC_OFFSET,
    CSTRING_STATIC_MAGIC,
};

const _: () = assert!(CSTRING_STATIC_MAGIC == CSTRING_MAGIC | 1);

/// Read `s`'s length header without a branch, returning `(has_header, len)`.
/// Mirrors `runtime_core::cstring::cstring_header_len` and marks loads
/// readonly+can_move so Cranelift hoists repeated checks out of loops.
fn cstring_header(builder: &mut FunctionBuilder<'_>, s: Value, anchor: FuncRef) -> (Value, Value) {
    let header_size = CSTRING_HEADER_SIZE as i64;
    let align_mask = (CSTRING_ALIGN - 1) as i64;
    let big_enough = builder
        .ins()
        .icmp_imm(IntCC::UnsignedGreaterThanOrEqual, s, header_size);
    let low_bits = builder.ins().band_imm(s, align_mask);
    let aligned = builder.ins().icmp_imm(IntCC::Equal, low_bits, 0);
    let addressable = builder.ins().band(big_enough, aligned);
    let anchor_code = builder.ins().func_addr(types::I64, anchor);
    let stand_in = builder.ins().iadd_imm(anchor_code, header_size);
    let data = builder.ins().select(addressable, s, stand_in);

    // Static literal magic differs from heap magic in bit 0 alone, so setting
    // bit 0 checks both in a single compare.
    let flags = MemFlags::trusted().with_readonly().with_can_move();
    let magic = builder
        .ins()
        .load(types::I32, flags, data, CSTRING_MAGIC_OFFSET);
    let folded = builder.ins().bor_imm(magic, 1);
    let magic_ok = builder
        .ins()
        .icmp_imm(IntCC::Equal, folded, CSTRING_STATIC_MAGIC as i64);
    let has_header = builder.ins().band(addressable, magic_ok);
    let len = builder
        .ins()
        .load(types::I64, flags, data, CSTRING_LEN_OFFSET);
    (has_header, len)
}

/// Inline `s.byte_at(i)` against the string header length, falling back to
/// `pith_cstring_byte_at` for headerless pointers or out-of-range indices.
pub(super) fn inline_cstring_byte_at(
    builder: &mut FunctionBuilder<'_>,
    s: Value,
    index: Value,
    fallback: FuncRef,
    anchor: FuncRef,
) -> Value {
    let (has_header, len) = cstring_header(builder, s, anchor);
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
    builder: &mut FunctionBuilder<'_>,
    s: Value,
    fallback: FuncRef,
) -> Value {
    let (has_header, len) = cstring_header(builder, s, fallback);
    let done = builder.create_block();
    builder.append_block_param(done, types::I64);
    let fast = builder.create_block();
    let slow = builder.create_block();
    builder.ins().brif(has_header, fast, &[], slow, &[]);

    builder.switch_to_block(fast);
    jump_with_i64_arg(builder, done, len);

    join_with_fallback_call(builder, slow, done, fallback, &[s])
}
