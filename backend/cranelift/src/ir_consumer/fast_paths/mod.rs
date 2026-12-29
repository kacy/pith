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
    inline_byte_buffer_len, inline_byte_buffer_write_byte, inline_byte_buffer_write_word,
    inline_bytes_field, inline_bytes_get, inline_bytes_get_strict, inline_bytes_mask_any4_16,
    inline_bytes_mask_eq16, inline_bytes_mask_lt16, inline_bytes_read_word,
};
use self::closure::{inline_closure_get_env, inline_closure_set_env};
use self::cstring::{inline_cstring_byte_at, inline_cstring_len};
use self::list::{
    inline_list_get_value, inline_list_get_value_strict, inline_list_len, inline_list_set_value,
};
use self::structs::{
    inline_share_into, inline_struct_release, inline_struct_retain, inline_struct_set_dtor,
    inline_struct_weak_load_field, inline_struct_weak_store_field, inline_unit_variant,
};
use super::arith::{emit_int_fit, iconst_of};
use super::instrumentation::{cached_data_gv, runtime_func_ref};
use crate::{CodeGen, CompileError};
use cranelift::codegen::ir::{Endianness, FuncRef, Function, GlobalValue};
use cranelift::prelude::*;
use cranelift_module::{DataId, FuncId};
use pith_runtime::abi::CSTRING_HEADER_SIZE;
use std::collections::{HashMap, HashSet};

pub(super) use self::cstring::inline_cstring_eq_literal;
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
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    lit: DataId,
) -> Value {
    let gv = cached_data_gv(codegen, builder, data_gv_cache, lit);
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
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    runtime_funcs: &HashMap<String, FuncId>,
    runtime_switches: Option<DataId>,
    invalid_sentinel: Option<DataId>,
    first_param_is_closure: bool,
    fname: &str,
    retkind: &str,
    args: &[Value],
    disabled: bool,
) -> Result<Option<Value>, CompileError> {
    if disabled {
        return Ok(None);
    }
    if fname == "pith_struct_set_dtor" && args.len() == 2 {
        let alloc = runtime_func_ref(codegen, builder, func_ref_cache, runtime_funcs, "pith_struct_alloc")?;
        inline_struct_set_dtor(builder, args[0], args[1], alloc);
        return Ok(Some(builder.ins().iconst(types::I64, 0)));
    }
    if fname == "pith_unit_variant" && args.len() == 1 {
        return inline_unit_variant(codegen, builder, data_gv_cache, args[0]);
    }
    if let Some(switches_data) = runtime_switches {
        if fname == "pith_struct_retain" && args.len() == 1 {
            let fallback =
                runtime_func_ref(codegen, builder, func_ref_cache, runtime_funcs, fname)?;
            inline_struct_retain(
                codegen,
                builder,
                data_gv_cache,
                switches_data,
                args[0],
                fallback,
            );
            return Ok(Some(builder.ins().iconst(types::I64, 0)));
        }
        if fname == "pith_struct_release" && args.len() == 1 {
            let fallback =
                runtime_func_ref(codegen, builder, func_ref_cache, runtime_funcs, fname)?;
            inline_struct_release(
                codegen,
                builder,
                data_gv_cache,
                switches_data,
                args[0],
                fallback,
            );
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
            inline_list_set_value(
                codegen,
                builder,
                data_gv_cache,
                sentinel,
                args[0],
                args[1],
                args[2],
                fallback,
            );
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
            inline_list_get_value_strict(
                codegen,
                builder,
                data_gv_cache,
                sentinel,
                args[0],
                args[1],
                fallback,
            )
        }
        ("pith_share_into", 3) => {
            let fallback = runtime_func_ref(
                codegen,
                builder,
                func_ref_cache,
                runtime_funcs,
                "pith_share_into",
            )?;
            inline_share_into(builder, args, fallback)
        }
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
            inline_struct_weak_load_field(
                codegen,
                builder,
                data_gv_cache,
                switches_data,
                args,
                upgrade,
                locked,
            )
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
            inline_struct_weak_store_field(
                codegen,
                builder,
                data_gv_cache,
                switches_data,
                args,
                release,
                locked,
            )
        }
        ("pith_closure_get_env", 2) => {
            let fallback = runtime_func_ref(
                codegen,
                builder,
                func_ref_cache,
                runtime_funcs,
                "pith_closure_get_env",
            )?;
            inline_closure_get_env(builder, args[0], args[1], fallback, first_param_is_closure)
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
            inline_bytes_get(codegen, builder, data_gv_cache, sentinel, args[0], args[1])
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
            inline_bytes_get_strict(
                codegen,
                builder,
                data_gv_cache,
                sentinel,
                args[0],
                args[1],
                fallback,
            )
        }
        ("pith_bytes_data_ptr", 1) => {
            let Some(sentinel) = invalid_sentinel else {
                return Ok(None);
            };
            let fallback =
                runtime_func_ref(codegen, builder, func_ref_cache, runtime_funcs, fname)?;
            inline_bytes_field(
                codegen,
                builder,
                data_gv_cache,
                sentinel,
                args[0],
                false,
                fallback,
            )
        }
        ("pith_store_u8" | "pith_store_u16" | "pith_store_u32" | "pith_store_u64", 3) => {
            let addr = builder.ins().iadd(args[0], args[1]);
            let flags = MemFlags::new()
                .with_notrap()
                .with_endianness(Endianness::Little);
            match fname {
                "pith_store_u8" => builder.ins().istore8(flags, args[2], addr, 0),
                "pith_store_u16" => builder.ins().istore16(flags, args[2], addr, 0),
                "pith_store_u32" => builder.ins().istore32(flags, args[2], addr, 0),
                _ => builder.ins().store(flags, args[2], addr, 0),
            };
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
            inline_bytes_read_word(
                codegen,
                builder,
                data_gv_cache,
                sentinel,
                args[0],
                args[1],
                args[2],
                fallback,
            )
        }
        ("bytes_mask_eq16", 3) => {
            let Some(sentinel) = invalid_sentinel else {
                return Ok(None);
            };
            let fallback = runtime_func_ref(
                codegen,
                builder,
                func_ref_cache,
                runtime_funcs,
                "bytes_mask_eq16",
            )?;
            inline_bytes_mask_eq16(
                codegen,
                builder,
                data_gv_cache,
                sentinel,
                args[0],
                args[1],
                args[2],
                fallback,
            )
        }
        ("bytes_mask_any4_16", 6) => {
            let Some(sentinel) = invalid_sentinel else {
                return Ok(None);
            };
            let fallback = runtime_func_ref(
                codegen,
                builder,
                func_ref_cache,
                runtime_funcs,
                "bytes_mask_any4_16",
            )?;
            inline_bytes_mask_any4_16(
                codegen,
                builder,
                data_gv_cache,
                sentinel,
                args[0],
                args[1],
                args[2],
                args[3],
                args[4],
                args[5],
                fallback,
            )
        }
        ("bytes_mask_lt16", 3) => {
            let Some(sentinel) = invalid_sentinel else {
                return Ok(None);
            };
            let fallback = runtime_func_ref(
                codegen,
                builder,
                func_ref_cache,
                runtime_funcs,
                "bytes_mask_lt16",
            )?;
            inline_bytes_mask_lt16(
                codegen,
                builder,
                data_gv_cache,
                sentinel,
                args[0],
                args[1],
                args[2],
                fallback,
            )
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
        ("byte_buffer_len" | "pith_byte_buffer_len", 1) => {
            let fallback = runtime_func_ref(
                codegen,
                builder,
                func_ref_cache,
                runtime_funcs,
                "byte_buffer_len",
            )?;
            inline_byte_buffer_len(builder, args[0], fallback)
        }
        ("byte_buffer_write_byte" | "pith_byte_buffer_write_byte", 2) => {
            let fallback = runtime_func_ref(
                codegen,
                builder,
                func_ref_cache,
                runtime_funcs,
                "byte_buffer_write_byte",
            )?;
            inline_byte_buffer_write_byte(builder, args[0], args[1], fallback)
        }
        ("pith_cstring_byte_at" | "pith_cstring_byte_at_strict", 2) => {
            let Some(sentinel) = invalid_sentinel else {
                return Ok(None);
            };
            // the fallback is what an index out of range reaches: -1 from the
            // first two, a runtime error from the strict one.
            let fallback =
                runtime_func_ref(codegen, builder, func_ref_cache, runtime_funcs, fname)?;
            inline_cstring_byte_at(
                codegen,
                builder,
                data_gv_cache,
                sentinel,
                args[0],
                args[1],
                fallback,
            )
        }
        ("bytes_len", 1) => {
            let Some(sentinel) = invalid_sentinel else {
                return Ok(None);
            };
            let fallback =
                runtime_func_ref(codegen, builder, func_ref_cache, runtime_funcs, fname)?;
            inline_bytes_field(
                codegen,
                builder,
                data_gv_cache,
                sentinel,
                args[0],
                true,
                fallback,
            )
        }
        ("pith_list_len", 1) => {
            let Some(sentinel) = invalid_sentinel else {
                return Ok(None);
            };
            let fallback =
                runtime_func_ref(codegen, builder, func_ref_cache, runtime_funcs, fname)?;
            inline_list_len(codegen, builder, data_gv_cache, sentinel, args[0], fallback)
        }
        ("pith_int_to_float", 1) => {
            let f = builder.ins().fcvt_from_sint(types::F64, args[0]);
            builder.ins().bitcast(types::I64, MemFlags::new(), f)
        }
        // a register holds a float as its bits already
        ("float_from_bits" | "float_to_bits", 1) => float_word(builder, args[0]),
        ("pith_float_from_bits32", 1) => {
            let bits = builder.ins().ireduce(types::I32, args[0]);
            let single = builder.ins().bitcast(types::F32, MemFlags::new(), bits);
            let f = builder.ins().fpromote(types::F64, single);
            builder.ins().bitcast(types::I64, MemFlags::new(), f)
        }
        ("pith_float_to_bits32", 1) => {
            let f = word_float(builder, args[0]);
            let single = builder.ins().fdemote(types::F32, f);
            let bits = builder.ins().bitcast(types::I32, MemFlags::new(), single);
            builder.ins().uextend(types::I64, bits)
        }
        ("pith_int_trailing_zeros", 1) => builder.ins().ctz(args[0]),
        ("pith_int_leading_zeros", 1) => builder.ins().clz(args[0]),
        ("pith_sqrt" | "sqrt", 1) => {
            // one correctly rounded instruction, the same answer as the call
            let f = word_float(builder, args[0]);
            let root = builder.ins().sqrt(f);
            builder.ins().bitcast(types::I64, MemFlags::new(), root)
        }
        ("pith_float_to_int", 1) => {
            let fallback = runtime_func_ref(
                codegen,
                builder,
                func_ref_cache,
                runtime_funcs,
                "pith_float_to_int",
            )?;
            inline_float_to_int(builder, args[0], fallback)
        }
        ("min" | "pith_min", 2) => builder.ins().smin(args[0], args[1]),
        ("max" | "pith_max", 2) => builder.ins().smax(args[0], args[1]),
        ("clamp" | "pith_clamp", 3) => {
            // Preserve `pith_clamp`'s exact check order (`if n < lo { lo } else if n > hi { hi } else { n }`)
            // so degenerate `lo > hi` ranges stay bit-identical to the runtime.
            let (n, lo, hi) = (args[0], args[1], args[2]);
            let lt_min = builder.ins().icmp(IntCC::SignedLessThan, n, lo);
            let gt_max = builder.ins().icmp(IntCC::SignedGreaterThan, n, hi);
            let upper = builder.ins().select(gt_max, hi, n);
            builder.ins().select(lt_min, lo, upper)
        }
        ("abs" | "pith_abs", 1) => {
            let fallback =
                runtime_func_ref(codegen, builder, func_ref_cache, runtime_funcs, "abs")?;
            inline_int_abs(builder, args[0], fallback)
        }
        ("Int8", 1) => emit_int_fit(builder, args[0], i8::MIN as i64, i8::MAX as i64),
        ("Int16", 1) => emit_int_fit(builder, args[0], i16::MIN as i64, i16::MAX as i64),
        ("Int32", 1) => emit_int_fit(builder, args[0], i32::MIN as i64, i32::MAX as i64),
        ("UInt8", 1) => emit_int_fit(builder, args[0], 0, u8::MAX as i64),
        ("UInt16", 1) => emit_int_fit(builder, args[0], 0, u16::MAX as i64),
        ("UInt32", 1) => emit_int_fit(builder, args[0], 0, u32::MAX as i64),
        ("UInt" | "UInt64", 1) => emit_int_fit(builder, args[0], 0, i64::MAX),
        ("Int64" | "pith_wrapping_uint64", 1) => args[0],
        (
            "pith_wrapping_int8"
            | "pith_wrapping_int16"
            | "pith_wrapping_int32"
            | "pith_wrapping_uint8"
            | "pith_wrapping_uint16"
            | "pith_wrapping_uint32",
            1,
        ) => {
            let (ty, signed) = match fname {
                "pith_wrapping_int8" => (types::I8, true),
                "pith_wrapping_int16" => (types::I16, true),
                "pith_wrapping_int32" => (types::I32, true),
                "pith_wrapping_uint8" => (types::I8, false),
                "pith_wrapping_uint16" => (types::I16, false),
                _ => (types::I32, false),
            };
            let low = builder.ins().ireduce(ty, args[0]);
            if signed {
                builder.ins().sextend(types::I64, low)
            } else {
                builder.ins().uextend(types::I64, low)
            }
        }
        ("pith_cstring_len", 1) => {
            let Some(sentinel) = invalid_sentinel else {
                return Ok(None);
            };
            let fallback =
                runtime_func_ref(codegen, builder, func_ref_cache, runtime_funcs, "pith_cstring_len")?;
            inline_cstring_len(codegen, builder, data_gv_cache, sentinel, args[0], fallback)
        }
        ("pith_list_get_value" | "pith_list_get_value_unchecked", 2) => {
            let Some(sentinel) = invalid_sentinel else {
                return Ok(None);
            };
            inline_list_get_value(
                codegen,
                builder,
                data_gv_cache,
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

/// A float argument as an F64, whichever of its two forms it comes in.
fn word_float(builder: &mut FunctionBuilder<'_>, arg: Value) -> Value {
    if builder.func.dfg.value_type(arg) == types::F64 {
        arg
    } else {
        builder.ins().bitcast(types::F64, MemFlags::new(), arg)
    }
}

/// A float argument as the word with its bits.
fn float_word(builder: &mut FunctionBuilder<'_>, arg: Value) -> Value {
    if builder.func.dfg.value_type(arg) == types::F64 {
        builder.ins().bitcast(types::I64, MemFlags::new(), arg)
    } else {
        arg
    }
}

/// Inline `Float.to_int()` (`pith_float_to_int`): truncates finite floats in
/// `[-2^63, 2^63)` directly with `fcvt_to_sint`, falling back to the runtime on
/// `NaN`, `±inf`, or out-of-range values so error messages and traps stay exact.
fn inline_float_to_int(builder: &mut FunctionBuilder<'_>, raw: Value, fallback: FuncRef) -> Value {
    let f = word_float(builder, raw);
    let lo = builder.ins().f64const(-9_223_372_036_854_775_808.0_f64);
    let hi = builder.ins().f64const(9_223_372_036_854_775_808.0_f64);
    let ge_lo = builder.ins().fcmp(FloatCC::GreaterThanOrEqual, f, lo);
    let lt_hi = builder.ins().fcmp(FloatCC::LessThan, f, hi);
    let in_range = builder.ins().band(ge_lo, lt_hi);

    let done = builder.create_block();
    builder.append_block_param(done, types::I64);
    let fast = builder.create_block();
    let slow = builder.create_block();
    builder.set_cold_block(slow);
    builder.ins().brif(in_range, fast, &[], slow, &[]);

    builder.switch_to_block(fast);
    let converted = builder.ins().fcvt_to_sint(types::I64, f);
    cfg::jump_with_i64_arg(builder, done, converted);

    cfg::join_with_fallback_call(builder, slow, done, fallback, &[f])
}

/// Inline `abs(n)` (`pith_abs`): computes `iabs` directly for every `i64`
/// except `i64::MIN`, which takes the cold runtime fallback so the structured
/// integer-overflow diagnostic stays identical.
fn inline_int_abs(builder: &mut FunctionBuilder<'_>, n: Value, fallback: FuncRef) -> Value {
    let is_min = builder.ins().icmp_imm(IntCC::Equal, n, i64::MIN);
    let done = builder.create_block();
    builder.append_block_param(done, types::I64);
    let fast = builder.create_block();
    let slow = builder.create_block();
    builder.set_cold_block(slow);
    builder.ins().brif(is_min, slow, &[], fast, &[]);

    builder.switch_to_block(fast);
    let val = builder.ins().iabs(n);
    cfg::jump_with_i64_arg(builder, done, val);

    cfg::join_with_fallback_call(builder, slow, done, fallback, &[n])
}
