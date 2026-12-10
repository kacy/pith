//! Inline fast paths for `List[T]` indexing, mutation, and length queries.

use super::cfg::{
    brif_with_two_i64_args, exit_if, exit_unless, finish_strict_fast_path, handle_is_addressable,
    join_with_fallback_call, jump_with_i64_arg, jump_with_two_i64_args, sentinel_addr,
    strict_path_blocks,
};
use crate::ir_consumer::post_passes::loop_hoist;
use crate::CodeGen;
use cranelift::codegen::ir::{AliasRegion, FuncRef, GlobalValue};
use cranelift::prelude::*;
use cranelift_module::DataId;
use std::collections::HashMap;

/// Element loads/stores live in `AliasRegion::Heap` so Cranelift knows they
/// never alias `loop_hoist::HEADER_FLAGS` (`AliasRegion::Table`).
const ELEM_FLAGS: MemFlags = MemFlags::new().with_alias_region(Some(AliasRegion::Heap));
use pith_runtime::abi::{
    LIST_HANDLE_ALIGN, LIST_IMPL_ELEM_SIZE_OFFSET, LIST_IMPL_TYPE_TAG_OFFSET,
    LIST_IMPL_VALUES8_LEN_OFFSET, LIST_IMPL_VALUES8_PTR_OFFSET, LIST_MAGIC,
    LIST_TYPE_TAG_PRIMITIVE,
};

pub(super) fn inline_list_get_value(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    sentinel_data: DataId,
    list: Value,
    index: Value,
    checked: bool,
) -> Value {
    let zero = builder.ins().iconst(types::I64, 0);
    let done = builder.create_block();
    builder.append_block_param(done, types::I64);

    let (live, base) = list_header(codegen, builder, data_gv_cache, sentinel_data, list);

    let data_ptr = if checked {
        // `ListImpl::sync_value_view` keeps `values8_len == 0` whenever
        // `elem_size != 8`, so `list_index_in_bounds` alone enforces both
        // `elem_size == 8` and `0 <= index < len`.
        let (in_bounds, data_ptr) = list_index_in_bounds(builder, live, base, index);
        exit_unless(builder, in_bounds, done, [zero]);
        data_ptr
    } else {
        let elem_size = builder.ins().load(
            types::I64,
            loop_hoist::HEADER_FLAGS,
            base,
            LIST_IMPL_ELEM_SIZE_OFFSET,
        );
        let is_eight = builder.ins().icmp_imm(IntCC::Equal, elem_size, 8);
        let usable = builder.ins().band(live, is_eight);
        let index_nonneg = builder
            .ins()
            .icmp_imm(IntCC::SignedGreaterThanOrEqual, index, 0);
        let data_ptr = builder.ins().load(
            types::I64,
            loop_hoist::HEADER_FLAGS,
            base,
            LIST_IMPL_VALUES8_PTR_OFFSET,
        );
        let data_nonnull = builder.ins().icmp_imm(IntCC::NotEqual, data_ptr, 0);
        let ok = builder.ins().band(usable, index_nonneg);
        let ok = builder.ins().band(ok, data_nonnull);
        exit_unless(builder, ok, done, [zero]);
        data_ptr
    };

    let byte_offset = builder.ins().ishl_imm(index, 3);
    let elem_addr = builder.ins().iadd(data_ptr, byte_offset);
    let value = builder.ins().load(types::I64, ELEM_FLAGS, elem_addr, 0);
    jump_with_i64_arg(builder, done, value);

    builder.switch_to_block(done);
    builder.block_params(done)[0]
}

/// Inline a non-escaping `pith_list_get_opt` directly to `(is_some, value)`.
/// Mirrors `list_ref` and bounds checks in the runtime so failure behavior is identical.
///
/// When `sentinel_data` is available (normal compilation), probes the list
/// header through `list_header` (`HEADER_FLAGS`) and loads elements with
/// `ELEM_FLAGS`, allowing `loop_hoist` to hoist invariant list headers out of
/// loops inside fallible (`-> T!`) functions.
pub(in crate::ir_consumer) fn inline_list_get_opt(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    sentinel_data: Option<DataId>,
    list: Value,
    index: Value,
) -> (Value, Value) {
    let zero = builder.ins().iconst(types::I64, 0);
    let done = builder.create_block();
    builder.append_block_param(done, types::I64); // is_some
    builder.append_block_param(done, types::I64); // value

    if let Some(sentinel) = sentinel_data {
        // `ListImpl::sync_value_view` keeps `values8_len == 0` for non-8-byte
        // lists and the invalid-handle sentinel is zeroed, so `list_header` +
        // `list_index_in_bounds` enforces addressability, magic, `elem_size == 8`,
        // `0 <= index < len`, and non-null `values8_ptr` without an extra load.
        let (live, base) = list_header(codegen, builder, data_gv_cache, sentinel, list);
        let (in_bounds, data_ptr) = list_index_in_bounds(builder, live, base, index);

        let hit = builder.create_block();
        let miss = builder.create_block();
        builder.set_cold_block(miss);
        builder.ins().brif(in_bounds, hit, &[], miss, &[]);

        builder.switch_to_block(miss);
        jump_with_two_i64_args(builder, done, zero, zero);

        builder.switch_to_block(hit);
        let byte_offset = builder.ins().ishl_imm(index, 3);
        let elem_addr = builder.ins().iadd(data_ptr, byte_offset);
        let value = builder.ins().load(types::I64, ELEM_FLAGS, elem_addr, 0);
        let one = builder.ins().iconst(types::I64, 1);
        jump_with_two_i64_args(builder, done, one, value);

        builder.switch_to_block(done);
        let params = builder.block_params(done);
        return (params[0], params[1]);
    }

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
#[allow(clippy::too_many_arguments)]
pub(super) fn inline_list_set_value(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    sentinel_data: DataId,
    list: Value,
    index: Value,
    value: Value,
    fallback: FuncRef,
) {
    let done = builder.create_block();
    let slow = inline_list_set_fast_path(
        codegen,
        builder,
        data_gv_cache,
        sentinel_data,
        list,
        index,
        value,
        done,
    );
    builder.switch_to_block(slow);
    builder.ins().call(fallback, &[list, index, value]);
    builder.ins().jump(done, &[]);
    builder.switch_to_block(done);
}

/// Lower a `_checked` store and its immediately following `brif` as one branch.
/// Leaves the current block terminated.
#[allow(clippy::too_many_arguments)]
pub(in crate::ir_consumer) fn inline_list_set_value_branch(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    sentinel_data: DataId,
    args: [Value; 3],
    fallback: FuncRef,
    stored: Block,
    missed: Block,
) {
    let [list, index, value] = args;
    let slow = inline_list_set_fast_path(
        codegen,
        builder,
        data_gv_cache,
        sentinel_data,
        list,
        index,
        value,
        stored,
    );
    builder.switch_to_block(slow);
    let call = builder.ins().call(fallback, &[list, index, value]);
    let did_store = builder.inst_results(call)[0];
    builder.ins().brif(did_store, stored, &[], missed, &[]);
}

#[allow(clippy::too_many_arguments)]
fn inline_list_set_fast_path(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    sentinel_data: DataId,
    list: Value,
    index: Value,
    value: Value,
    done: Block,
) -> Block {
    let (live, base) = list_header(codegen, builder, data_gv_cache, sentinel_data, list);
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
/// call-free loops hoist the header loads to the preheader. Uses the zeroed
/// `.rodata` `PITH_INVALID_HANDLE_SENTINEL` stand-in so non-list pointers never
/// touch `.text` or read past offset 0 (`magic`).
fn list_header(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    sentinel_data: DataId,
    list: Value,
) -> (Value, Value) {
    let addressable = handle_is_addressable(builder, list, LIST_HANDLE_ALIGN);
    let sentinel = sentinel_addr(codegen, builder, data_gv_cache, sentinel_data);
    let magic_base = builder.ins().select(addressable, list, sentinel);
    let magic = builder
        .ins()
        .load(types::I32, loop_hoist::HEADER_FLAGS, magic_base, 0);
    let magic_ok = builder
        .ins()
        .icmp_imm(IntCC::Equal, magic, LIST_MAGIC as i64);
    let live = builder.ins().band(addressable, magic_ok);
    let safe_base = builder.ins().select(live, list, sentinel);
    (live, safe_base)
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
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    sentinel_data: DataId,
    list: Value,
    index: Value,
    fallback: FuncRef,
) -> Value {
    let (live, base) = list_header(codegen, builder, data_gv_cache, sentinel_data, list);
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
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    sentinel_data: DataId,
    list: Value,
    fallback: FuncRef,
) -> Value {
    let (live, base) = list_header(codegen, builder, data_gv_cache, sentinel_data, list);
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
