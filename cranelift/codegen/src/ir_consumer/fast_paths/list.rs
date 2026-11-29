//! Inline fast paths for `List[T]` indexing, mutation, and length queries.

use super::cfg::{
    brif_with_two_i64_args, exit_if, exit_unless, finish_strict_fast_path, handle_is_addressable,
    join_with_fallback_call, jump_with_i64_arg, jump_with_two_i64_args, strict_path_blocks,
};
use crate::ir_consumer::post_passes::loop_hoist;
use cranelift::codegen::ir::{AliasRegion, FuncRef};
use cranelift::prelude::*;

/// Element loads/stores live in `AliasRegion::Heap` so Cranelift knows they
/// never alias `loop_hoist::HEADER_FLAGS` (`AliasRegion::Table`).
const ELEM_FLAGS: MemFlags = MemFlags::new().with_alias_region(Some(AliasRegion::Heap));
use pith_runtime::abi::{
    LIST_HANDLE_ALIGN, LIST_IMPL_ELEM_SIZE_OFFSET, LIST_IMPL_TYPE_TAG_OFFSET,
    LIST_IMPL_VALUES8_LEN_OFFSET, LIST_IMPL_VALUES8_PTR_OFFSET, LIST_MAGIC,
    LIST_TYPE_TAG_PRIMITIVE,
};

pub(super) fn inline_list_get_value(
    builder: &mut FunctionBuilder<'_>,
    list: Value,
    index: Value,
    checked: bool,
) -> Value {
    let zero = builder.ins().iconst(types::I64, 0);
    let done = builder.create_block();
    builder.append_block_param(done, types::I64);

    let addressable = handle_is_addressable(builder, list, LIST_HANDLE_ALIGN);
    exit_unless(builder, addressable, done, [zero]);

    let magic = builder.ins().load(types::I32, MemFlags::new(), list, 0);
    let magic_bad = builder
        .ins()
        .icmp_imm(IntCC::NotEqual, magic, LIST_MAGIC as i64);
    exit_if(builder, magic_bad, done, [zero]);

    let index_is_negative = builder.ins().icmp_imm(IntCC::SignedLessThan, index, 0);
    exit_if(builder, index_is_negative, done, [zero]);

    let elem_size = builder.ins().load(
        types::I64,
        MemFlags::new(),
        list,
        LIST_IMPL_ELEM_SIZE_OFFSET,
    );
    let is_eight = builder.ins().icmp_imm(IntCC::Equal, elem_size, 8);
    exit_unless(builder, is_eight, done, [zero]);

    if checked {
        let len = builder.ins().load(
            types::I64,
            MemFlags::new(),
            list,
            LIST_IMPL_VALUES8_LEN_OFFSET,
        );
        let out_of_bounds = builder
            .ins()
            .icmp(IntCC::UnsignedGreaterThanOrEqual, index, len);
        exit_if(builder, out_of_bounds, done, [zero]);
    }

    let data_ptr = builder.ins().load(
        types::I64,
        MemFlags::new(),
        list,
        LIST_IMPL_VALUES8_PTR_OFFSET,
    );
    let data_is_null = builder.ins().icmp_imm(IntCC::Equal, data_ptr, 0);
    exit_if(builder, data_is_null, done, [zero]);

    let byte_offset = builder.ins().ishl_imm(index, 3);
    let elem_addr = builder.ins().iadd(data_ptr, byte_offset);
    let value = builder.ins().load(types::I64, ELEM_FLAGS, elem_addr, 0);
    jump_with_i64_arg(builder, done, value);

    builder.switch_to_block(done);
    builder.block_params(done)[0]
}

/// Inline a non-escaping `pith_list_get_opt` directly to `(is_some, value)`.
/// Mirrors `list_ref` and bounds checks in the runtime so failure behavior is identical.
pub(in crate::ir_consumer) fn inline_list_get_opt(
    builder: &mut FunctionBuilder<'_>,
    list: Value,
    index: Value,
) -> (Value, Value) {
    let zero = builder.ins().iconst(types::I64, 0);
    let done = builder.create_block();
    builder.append_block_param(done, types::I64); // is_some
    builder.append_block_param(done, types::I64); // value

    let addressable = handle_is_addressable(builder, list, LIST_HANDLE_ALIGN);
    exit_unless(builder, addressable, done, [zero, zero]);

    let magic = builder.ins().load(types::I32, MemFlags::new(), list, 0);
    let magic_bad = builder
        .ins()
        .icmp_imm(IntCC::NotEqual, magic, LIST_MAGIC as i64);
    exit_if(builder, magic_bad, done, [zero, zero]);

    let elem_size = builder.ins().load(
        types::I64,
        MemFlags::new(),
        list,
        LIST_IMPL_ELEM_SIZE_OFFSET,
    );
    let is_eight = builder.ins().icmp_imm(IntCC::Equal, elem_size, 8);
    exit_unless(builder, is_eight, done, [zero, zero]);

    let len = builder.ins().load(
        types::I64,
        MemFlags::new(),
        list,
        LIST_IMPL_VALUES8_LEN_OFFSET,
    );
    let out_of_bounds = builder
        .ins()
        .icmp(IntCC::UnsignedGreaterThanOrEqual, index, len);
    exit_if(builder, out_of_bounds, done, [zero, zero]);

    let data_ptr = builder.ins().load(
        types::I64,
        MemFlags::new(),
        list,
        LIST_IMPL_VALUES8_PTR_OFFSET,
    );
    let data_is_null = builder.ins().icmp_imm(IntCC::Equal, data_ptr, 0);
    exit_if(builder, data_is_null, done, [zero, zero]);

    let byte_offset = builder.ins().ishl_imm(index, 3);
    let elem_addr = builder.ins().iadd(data_ptr, byte_offset);
    let value = builder
        .ins()
        .load(types::I64, MemFlags::new(), elem_addr, 0);
    let one = builder.ins().iconst(types::I64, 1);
    jump_with_two_i64_args(builder, done, one, value);

    builder.switch_to_block(done);
    let params = builder.block_params(done);
    (params[0], params[1])
}

/// Inline `xs[i] = v` on a primitive-element list, falling back to `fallback`
/// for tagged lists, out-of-bounds indices, or invalid handles.
pub(super) fn inline_list_set_value(
    builder: &mut FunctionBuilder<'_>,
    list: Value,
    index: Value,
    value: Value,
    fallback: FuncRef,
    anchor: FuncRef,
) {
    let done = builder.create_block();
    let slow = inline_list_set_fast_path(builder, list, index, value, anchor, done);
    builder.switch_to_block(slow);
    builder.ins().call(fallback, &[list, index, value]);
    builder.ins().jump(done, &[]);
    builder.switch_to_block(done);
}

/// Lower a `_checked` store and its immediately following `brif` as one branch.
/// Leaves the current block terminated.
pub(in crate::ir_consumer) fn inline_list_set_value_branch(
    builder: &mut FunctionBuilder<'_>,
    args: [Value; 3],
    fallback: FuncRef,
    anchor: FuncRef,
    stored: Block,
    missed: Block,
) {
    let [list, index, value] = args;
    let slow = inline_list_set_fast_path(builder, list, index, value, anchor, stored);
    builder.switch_to_block(slow);
    let call = builder.ins().call(fallback, &[list, index, value]);
    let did_store = builder.inst_results(call)[0];
    builder.ins().brif(did_store, stored, &[], missed, &[]);
}

fn inline_list_set_fast_path(
    builder: &mut FunctionBuilder<'_>,
    list: Value,
    index: Value,
    value: Value,
    anchor: FuncRef,
    done: Block,
) -> Block {
    let (live, base) = list_header(builder, list, anchor);
    let tag = builder.ins().load(
        types::I32,
        loop_hoist::HEADER_FLAGS,
        base,
        LIST_IMPL_TYPE_TAG_OFFSET,
    );
    let primitive = builder
        .ins()
        .icmp_imm(IntCC::Equal, tag, LIST_TYPE_TAG_PRIMITIVE as i64);
    let writable = builder.ins().band(live, primitive);
    let (in_bounds, data_ptr) = list_index_in_bounds(builder, writable, base, index);

    let store_block = builder.create_block();
    let slow = builder.create_block();
    builder.set_cold_block(slow);
    builder.ins().brif(in_bounds, store_block, &[], slow, &[]);

    builder.switch_to_block(store_block);
    let byte_offset = builder.ins().ishl_imm(index, 3);
    let elem_addr = builder.ins().iadd(data_ptr, byte_offset);
    builder.ins().store(ELEM_FLAGS, value, elem_addr, 0);
    builder.ins().jump(done, &[]);
    slow
}

/// The `(stored, missed)` labels when `fname` is a `_checked` list store into
/// register `reg` and `next` is the `brif` on that register.
pub(in crate::ir_consumer) fn checked_store_branch<'a>(
    fname: &str,
    reg: usize,
    next: Option<&[&'a str]>,
) -> Option<(&'a str, &'a str)> {
    if !matches!(
        fname,
        "pith_list_set_value_checked"
            | "pith_list_set_value_owned_checked"
            | "pith_list_set_scalar_checked"
    ) {
        return None;
    }
    match next? {
        ["brif", cond, stored, missed] if cond.parse::<usize>() == Ok(reg) => Some((stored, missed)),
        _ => None,
    }
}

/// Read a list's header without a branch, using `loop_hoist::HEADER_FLAGS` so
/// call-free loops hoist the header loads to the preheader.
fn list_header(builder: &mut FunctionBuilder<'_>, list: Value, anchor: FuncRef) -> (Value, Value) {
    let addressable = handle_is_addressable(builder, list, LIST_HANDLE_ALIGN);
    let anchor_code = builder.ins().func_addr(types::I64, anchor);
    let base = builder.ins().select(addressable, list, anchor_code);
    let magic = builder
        .ins()
        .load(types::I32, loop_hoist::HEADER_FLAGS, base, 0);
    let magic_ok = builder
        .ins()
        .icmp_imm(IntCC::Equal, magic, LIST_MAGIC as i64);
    (builder.ins().band(addressable, magic_ok), base)
}

fn list_index_in_bounds(
    builder: &mut FunctionBuilder<'_>,
    usable: Value,
    base: Value,
    index: Value,
) -> (Value, Value) {
    let flags = loop_hoist::HEADER_FLAGS;
    let len = builder
        .ins()
        .load(types::I64, flags, base, LIST_IMPL_VALUES8_LEN_OFFSET);
    let zero = builder.ins().iconst(types::I64, 0);
    let limit = builder.ins().select(usable, len, zero);
    let in_bounds = builder.ins().icmp(IntCC::UnsignedLessThan, index, limit);
    let data_ptr = builder
        .ins()
        .load(types::I64, flags, base, LIST_IMPL_VALUES8_PTR_OFFSET);
    (in_bounds, data_ptr)
}

/// Inline strict `xs[i]` (`pith_list_get_value_strict`), falling back to the
/// runtime on any invalid handle, non-8-byte list, or out-of-bounds index.
pub(super) fn inline_list_get_value_strict(
    builder: &mut FunctionBuilder<'_>,
    list: Value,
    index: Value,
    fallback: FuncRef,
    anchor: FuncRef,
) -> Value {
    let (live, base) = list_header(builder, list, anchor);
    let (in_bounds, data_ptr) = list_index_in_bounds(builder, live, base, index);

    let (done, slow) = strict_path_blocks(builder);
    let out_of_bounds = builder.ins().icmp_imm(IntCC::Equal, in_bounds, 0);
    let read = builder.create_block();
    brif_with_two_i64_args(builder, out_of_bounds, slow, list, index, read);
    builder.switch_to_block(read);

    let byte_offset = builder.ins().ishl_imm(index, 3);
    let elem_addr = builder.ins().iadd(data_ptr, byte_offset);
    let value = builder.ins().load(types::I64, ELEM_FLAGS, elem_addr, 0);
    jump_with_i64_arg(builder, done, value);

    finish_strict_fast_path(builder, slow, done, fallback)
}

/// Inline `xs.len()` (`pith_list_len`) via the hoistable list header read.
pub(super) fn inline_list_len(
    builder: &mut FunctionBuilder<'_>,
    list: Value,
    fallback: FuncRef,
) -> Value {
    let (live, base) = list_header(builder, list, fallback);
    let elem_size = builder.ins().load(
        types::I64,
        loop_hoist::HEADER_FLAGS,
        base,
        LIST_IMPL_ELEM_SIZE_OFFSET,
    );
    let eight = builder.ins().icmp_imm(IntCC::Equal, elem_size, 8);
    let values8 = builder.ins().band(live, eight);
    let len = builder.ins().load(
        types::I64,
        loop_hoist::HEADER_FLAGS,
        base,
        LIST_IMPL_VALUES8_LEN_OFFSET,
    );
    let done = builder.create_block();
    builder.append_block_param(done, types::I64);
    let fast = builder.create_block();
    let slow = builder.create_block();
    builder.set_cold_block(slow);
    builder.ins().brif(values8, fast, &[], slow, &[]);

    builder.switch_to_block(fast);
    jump_with_i64_arg(builder, done, len);

    join_with_fallback_call(builder, slow, done, fallback, &[list])
}
