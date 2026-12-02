//! Inline Cranelift fast paths for lists, bytes, cstrings, closures, narrow
//! integer casts, and struct write/weak-field barriers.
//!
//! All fast paths step aside when a user function/local/global shadows the
//! runtime key or when quarantine/sanitizers are active (`disabled == true`),
//! preserving byte-identical runtime semantics on every failure path.

mod bytes;
mod cfg;
mod closure;
mod cstring;
mod list;
mod structs;

use self::bytes::{
    inline_byte_buffer_write_word, inline_bytes_field, inline_bytes_get, inline_bytes_get_strict,
    inline_bytes_read_word,
};
use self::cfg::{join_with_fallback_call, struct_shared_mark};
use self::closure::{inline_closure_get_env, inline_closure_set_env};
use self::cstring::{inline_cstring_byte_at, inline_cstring_len};
use self::list::{
    inline_list_get_value, inline_list_get_value_strict, inline_list_len, inline_list_set_value,
};
use self::structs::{
    inline_struct_release, inline_struct_retain, inline_struct_set_dtor, ptr_is_struct_addressable,
    switches_allow_local_fast,
};
use super::arith::{emit_int_fit, iconst_of};
use super::instrumentation::runtime_func_ref;
use crate::{CodeGen, CompileError};
use cranelift::codegen::ir::{Endianness, FuncRef, Function};
use cranelift::prelude::*;
use cranelift_module::{DataId, FuncId, Module};
use pith_runtime::abi::{
    CSTRING_HEADER_SIZE, STRUCT_DEAD_MASK, STRUCT_FLAGS_FROM_DATA, STRUCT_MAGIC,
    STRUCT_MAGIC_FROM_DATA, STRUCT_SHARED_MASK, SWITCH_STRUCT_RETAIN_FAST_MASK,
};
use std::collections::{HashMap, HashSet};

pub(super) use self::cfg::jump_with_i64_arg;
pub(super) use self::closure::emit_closure_call;
pub(super) use self::list::{
    checked_store_branch, inline_list_get_opt, inline_list_set_value_branch,
};

/// Runtime releases that return immediately for a zero handle and return
/// nothing, so a call site may test for zero and skip the call.
pub(super) fn is_null_safe_release(name: &str) -> bool {
    matches!(
        name,
        "pith_struct_release"
            | "pith_list_release_handle"
            | "pith_map_release_handle"
            | "pith_set_release_handle"
            | "pith_bytes_release"
    )
}

/// The address of a string literal's characters, just past the header that
/// `declare_string_data` writes in front of them.
pub(super) fn string_lit_addr(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    lit: DataId,
) -> Value {
    let gv = codegen.module.declare_data_in_func(lit, builder.func);
    let base = builder.ins().global_value(types::I64, gv);
    builder.ins().iadd_imm(base, CSTRING_HEADER_SIZE as i64)
}

/// Whether a one-argument call is a retain or release that the runtime would
/// return from without touching anything: any of them on a constant zero
/// (null), and a string retain or release on a literal, which has no count.
pub(super) fn is_noop_count_call(
    fname: &str,
    arg: Value,
    literal_values: &HashSet<Value>,
    func: &Function,
) -> bool {
    let string_count = matches!(fname, "pith_cstring_retain" | "pith_cstring_release");
    let handle_release = matches!(
        fname,
        "pith_list_release_handle"
            | "pith_map_release_handle"
            | "pith_set_release_handle"
            | "pith_struct_release"
            | "pith_closure_release"
            | "pith_bytes_release"
    );
    if !string_count && !handle_release {
        return false;
    }
    if string_count && literal_values.contains(&arg) {
        return true;
    }
    iconst_of(func, arg) == Some(0)
}

/// Lower a call to a runtime builtin that has an inline fast path, or answer
/// `None` and leave the call to the generic call path.
#[allow(clippy::too_many_arguments)]
pub(super) fn inline_runtime_call(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    func_ref_cache: &mut HashMap<FuncId, FuncRef>,
    runtime_funcs: &HashMap<String, FuncId>,
    runtime_switches: Option<DataId>,
    invalid_sentinel: Option<DataId>,
    fname: &str,
    retkind: &str,
    args: &[Value],
    disabled: bool,
) -> Result<Option<Value>, CompileError> {
    if disabled {
        return Ok(None);
    }
    if fname == "pith_struct_set_dtor" && args.len() == 2 {
        inline_struct_set_dtor(builder, args[0], args[1]);
        return Ok(Some(builder.ins().iconst(types::I64, 0)));
    }
    if let Some(switches_data) = runtime_switches {
        if fname == "pith_struct_retain" && args.len() == 1 {
            let fallback =
                runtime_func_ref(codegen, builder, func_ref_cache, runtime_funcs, fname)?;
            inline_struct_retain(codegen, builder, switches_data, args[0], fallback);
            return Ok(Some(builder.ins().iconst(types::I64, 0)));
        }
        if fname == "pith_struct_release" && args.len() == 1 {
            let fallback =
                runtime_func_ref(codegen, builder, func_ref_cache, runtime_funcs, fname)?;
            inline_struct_release(codegen, builder, switches_data, args[0], fallback);
            return Ok(Some(builder.ins().iconst(types::I64, 0)));
        }
    }
    let value = match (fname, args.len()) {
        (
            "pith_list_set_value"
            | "pith_list_set_value_owned"
            | "pith_list_set_scalar"
            | "pith_list_set_value_strict"
            | "pith_list_set_value_owned_strict"
            | "pith_list_set_scalar_strict",
            3,
        ) => {
            let Some(sentinel) = invalid_sentinel else {
                return Ok(None);
            };
            let fallback =
                runtime_func_ref(codegen, builder, func_ref_cache, runtime_funcs, fname)?;
            inline_list_set_value(codegen, builder, sentinel, args[0], args[1], args[2], fallback);
            builder.ins().iconst(types::I64, 0)
        }
        ("pith_list_get_value_strict", 2)
            if retkind != "result_int" && retkind != "result_bool" =>
        {
            let Some(sentinel) = invalid_sentinel else {
                return Ok(None);
            };
            let fallback = runtime_func_ref(
                codegen,
                builder,
                func_ref_cache,
                runtime_funcs,
                "pith_list_get_value_strict",
            )?;
            inline_list_get_value_strict(codegen, builder, sentinel, args[0], args[1], fallback)
        }
        // Field-store write barrier: validate handle addressability + magic,
        // then only call into the runtime when the holder is already shared.
        ("pith_share_into", 3) => {
            let fallback = runtime_func_ref(
                codegen,
                builder,
                func_ref_cache,
                runtime_funcs,
                "pith_share_into",
            )?;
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
        // Weak field load/store take striped locks when shared or when
        // diagnostic/RC_CHECK hooks are enabled via PITH_RUNTIME_SWITCHES.
        ("pith_struct_weak_load_field", 2) => {
            let Some(switches_data) = runtime_switches else {
                return Ok(None);
            };
            let locked =
                runtime_func_ref(codegen, builder, func_ref_cache, runtime_funcs, fname)?;
            let upgrade = runtime_func_ref(
                codegen,
                builder,
                func_ref_cache,
                runtime_funcs,
                "pith_struct_weak_upgrade",
            )?;
            let addressable = ptr_is_struct_addressable(builder, args[0]);
            let switches_ok = switches_allow_local_fast(
                codegen,
                builder,
                switches_data,
                SWITCH_STRUCT_RETAIN_FAST_MASK,
            );
            let pre_ok = builder.ins().band(addressable, switches_ok);
            let check_hdr = builder.create_block();
            let local = builder.create_block();
            let slow = builder.create_block();
            let done = builder.create_block();
            builder.append_block_param(done, types::I64);
            builder.ins().brif(pre_ok, check_hdr, &[], slow, &[]);
            builder.switch_to_block(check_hdr);
            let magic = builder
                .ins()
                .load(types::I32, MemFlags::trusted(), args[0], STRUCT_MAGIC_FROM_DATA);
            let magic_ok = builder
                .ins()
                .icmp_imm(IntCC::Equal, magic, STRUCT_MAGIC as i64);
            let flags = builder
                .ins()
                .load(types::I32, MemFlags::trusted(), args[0], STRUCT_FLAGS_FROM_DATA);
            let bad_flags = builder
                .ins()
                .band_imm(flags, (STRUCT_DEAD_MASK | STRUCT_SHARED_MASK) as i64);
            let local_alive = builder.ins().icmp_imm(IntCC::Equal, bad_flags, 0);
            let hdr_ok = builder.ins().band(magic_ok, local_alive);
            builder.ins().brif(hdr_ok, local, &[], slow, &[]);
            builder.switch_to_block(local);
            let slot = builder.ins().iadd(args[0], args[1]);
            let target = builder.ins().load(types::I64, MemFlags::new(), slot, 0);
            let call = builder.ins().call(upgrade, &[target]);
            let upgraded = builder.func.dfg.first_result(call);
            jump_with_i64_arg(builder, done, upgraded);
            join_with_fallback_call(builder, slow, done, locked, &[args[0], args[1]])
        }
        ("pith_struct_weak_store_field", 3) => {
            let Some(switches_data) = runtime_switches else {
                return Ok(None);
            };
            let locked =
                runtime_func_ref(codegen, builder, func_ref_cache, runtime_funcs, fname)?;
            let release = runtime_func_ref(
                codegen,
                builder,
                func_ref_cache,
                runtime_funcs,
                "pith_struct_weak_release",
            )?;
            let addressable = ptr_is_struct_addressable(builder, args[0]);
            let switches_ok = switches_allow_local_fast(
                codegen,
                builder,
                switches_data,
                SWITCH_STRUCT_RETAIN_FAST_MASK,
            );
            let pre_ok = builder.ins().band(addressable, switches_ok);
            let check_hdr = builder.create_block();
            let local = builder.create_block();
            let slow = builder.create_block();
            let done = builder.create_block();
            builder.set_cold_block(slow);
            builder.ins().brif(pre_ok, check_hdr, &[], slow, &[]);
            builder.switch_to_block(check_hdr);
            let magic = builder
                .ins()
                .load(types::I32, MemFlags::trusted(), args[0], STRUCT_MAGIC_FROM_DATA);
            let magic_ok = builder
                .ins()
                .icmp_imm(IntCC::Equal, magic, STRUCT_MAGIC as i64);
            let flags = builder
                .ins()
                .load(types::I32, MemFlags::trusted(), args[0], STRUCT_FLAGS_FROM_DATA);
            let bad_flags = builder
                .ins()
                .band_imm(flags, (STRUCT_DEAD_MASK | STRUCT_SHARED_MASK) as i64);
            let local_alive = builder.ins().icmp_imm(IntCC::Equal, bad_flags, 0);
            let hdr_ok = builder.ins().band(magic_ok, local_alive);
            builder.ins().brif(hdr_ok, local, &[], slow, &[]);
            builder.switch_to_block(local);
            let slot = builder.ins().iadd(args[0], args[1]);
            let old = builder.ins().load(types::I64, MemFlags::new(), slot, 0);
            builder.ins().store(MemFlags::new(), args[2], slot, 0);
            builder.ins().call(release, &[old]);
            builder.ins().jump(done, &[]);
            builder.switch_to_block(slow);
            builder.ins().call(locked, &[args[0], args[1], args[2]]);
            builder.ins().jump(done, &[]);
            builder.switch_to_block(done);
            builder.ins().iconst(types::I64, 0)
        }
        ("pith_closure_get_env", 2) => {
            let fallback = runtime_func_ref(
                codegen,
                builder,
                func_ref_cache,
                runtime_funcs,
                "pith_closure_get_env",
            )?;
            inline_closure_get_env(builder, args[0], args[1], fallback)
        }
        ("pith_closure_set_env", 3) => {
            let fallback = runtime_func_ref(
                codegen,
                builder,
                func_ref_cache,
                runtime_funcs,
                "pith_closure_set_env",
            )?;
            inline_closure_set_env(builder, args[0], args[1], args[2], fallback);
            builder.ins().iconst(types::I64, 0)
        }
        ("bytes_get", 2) => {
            let Some(sentinel) = invalid_sentinel else {
                return Ok(None);
            };
            inline_bytes_get(codegen, builder, sentinel, args[0], args[1])
        }
        ("bytes_get_strict", 2) => {
            let Some(sentinel) = invalid_sentinel else {
                return Ok(None);
            };
            let fallback = runtime_func_ref(
                codegen,
                builder,
                func_ref_cache,
                runtime_funcs,
                "bytes_get_strict",
            )?;
            inline_bytes_get_strict(codegen, builder, sentinel, args[0], args[1], fallback)
        }
        ("pith_bytes_data_ptr", 1) => {
            let Some(sentinel) = invalid_sentinel else {
                return Ok(None);
            };
            let fallback =
                runtime_func_ref(codegen, builder, func_ref_cache, runtime_funcs, fname)?;
            inline_bytes_field(codegen, builder, sentinel, args[0], false, fallback)
        }
        ("pith_store_u64", 3) => {
            let addr = builder.ins().iadd(args[0], args[1]);
            let flags = MemFlags::new()
                .with_notrap()
                .with_endianness(Endianness::Little);
            builder.ins().store(flags, args[2], addr, 0);
            builder.ins().iconst(types::I64, 0)
        }
        ("pith_load_u8" | "pith_load_u16" | "pith_load_u32" | "pith_load_u64", 2) => {
            let ty = match fname {
                "pith_load_u8" => types::I8,
                "pith_load_u16" => types::I16,
                "pith_load_u32" => types::I32,
                _ => types::I64,
            };
            let addr = builder.ins().iadd(args[0], args[1]);
            let flags = MemFlags::new()
                .with_notrap()
                .with_endianness(Endianness::Little);
            let word = builder.ins().load(ty, flags, addr, 0);
            if ty == types::I64 {
                word
            } else {
                builder.ins().uextend(types::I64, word)
            }
        }
        ("bytes_read_word", 3) => {
            let Some(sentinel) = invalid_sentinel else {
                return Ok(None);
            };
            let fallback = runtime_func_ref(
                codegen,
                builder,
                func_ref_cache,
                runtime_funcs,
                "bytes_read_word",
            )?;
            inline_bytes_read_word(codegen, builder, sentinel, args[0], args[1], args[2], fallback)
        }
        ("byte_buffer_write_word" | "pith_byte_buffer_write_word", 3) => {
            let fallback = runtime_func_ref(
                codegen,
                builder,
                func_ref_cache,
                runtime_funcs,
                "byte_buffer_write_word",
            )?;
            inline_byte_buffer_write_word(builder, args[0], args[1], args[2], fallback)
        }
        ("byte_at" | "pith_cstring_byte_at", 2) => {
            let Some(sentinel) = invalid_sentinel else {
                return Ok(None);
            };
            let fallback =
                runtime_func_ref(codegen, builder, func_ref_cache, runtime_funcs, "byte_at")?;
            inline_cstring_byte_at(codegen, builder, sentinel, args[0], args[1], fallback)
        }
        ("bytes_len", 1) => {
            let Some(sentinel) = invalid_sentinel else {
                return Ok(None);
            };
            let fallback =
                runtime_func_ref(codegen, builder, func_ref_cache, runtime_funcs, fname)?;
            inline_bytes_field(codegen, builder, sentinel, args[0], true, fallback)
        }
        ("pith_list_len", 1) => {
            let Some(sentinel) = invalid_sentinel else {
                return Ok(None);
            };
            let fallback =
                runtime_func_ref(codegen, builder, func_ref_cache, runtime_funcs, fname)?;
            inline_list_len(codegen, builder, sentinel, args[0], fallback)
        }
        ("Int8", 1) => emit_int_fit(builder, args[0], i8::MIN as i64, i8::MAX as i64),
        ("Int16", 1) => emit_int_fit(builder, args[0], i16::MIN as i64, i16::MAX as i64),
        ("Int32", 1) => emit_int_fit(builder, args[0], i32::MIN as i64, i32::MAX as i64),
        ("UInt8", 1) => emit_int_fit(builder, args[0], 0, u8::MAX as i64),
        ("UInt16", 1) => emit_int_fit(builder, args[0], 0, u16::MAX as i64),
        ("UInt32", 1) => emit_int_fit(builder, args[0], 0, u32::MAX as i64),
        ("UInt" | "UInt64", 1) => emit_int_fit(builder, args[0], 0, i64::MAX),
        ("Int64" | "pith_wrapping_uint64", 1) => args[0],
        ("pith_wrapping_int8", 1) => {
            let low = builder.ins().ireduce(types::I8, args[0]);
            builder.ins().sextend(types::I64, low)
        }
        ("pith_wrapping_int16", 1) => {
            let low = builder.ins().ireduce(types::I16, args[0]);
            builder.ins().sextend(types::I64, low)
        }
        ("pith_wrapping_int32", 1) => {
            let low = builder.ins().ireduce(types::I32, args[0]);
            builder.ins().sextend(types::I64, low)
        }
        ("pith_wrapping_uint8", 1) => {
            let low = builder.ins().ireduce(types::I8, args[0]);
            builder.ins().uextend(types::I64, low)
        }
        ("pith_wrapping_uint16", 1) => {
            let low = builder.ins().ireduce(types::I16, args[0]);
            builder.ins().uextend(types::I64, low)
        }
        ("pith_wrapping_uint32", 1) => {
            let low = builder.ins().ireduce(types::I32, args[0]);
            builder.ins().uextend(types::I64, low)
        }
        ("string_len" | "pith_cstring_len", 1) => {
            let Some(sentinel) = invalid_sentinel else {
                return Ok(None);
            };
            let fallback =
                runtime_func_ref(codegen, builder, func_ref_cache, runtime_funcs, "string_len")?;
            inline_cstring_len(codegen, builder, sentinel, args[0], fallback)
        }
        ("pith_list_get_value" | "pith_list_get_value_unchecked", 2) => {
            let Some(sentinel) = invalid_sentinel else {
                return Ok(None);
            };
            inline_list_get_value(
                codegen,
                builder,
                sentinel,
                args[0],
                args[1],
                fname == "pith_list_get_value",
            )
        }
        _ => return Ok(None),
    };
    Ok(Some(value))
}
