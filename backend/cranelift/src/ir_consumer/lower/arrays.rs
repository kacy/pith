//! Arrays whose length is part of their type: `array`, `array_addr`, `array_field`,
//! `array_at`, `array_load`, `array_store` and `array_copy`.
//!
//! A register with an array's address is not a word: it is in `array_addresses`
//! alone, so an instruction that takes a word can't use it.

use super::FuncLowerer;
use crate::ir_consumer::instrumentation::{
    cached_data_gv, emit_sanitize_check, emit_struct_access_checks, runtime_func_ref,
};
use crate::ir_consumer::ir_values::{get_label, get_reg};
use crate::CompileError;
use cranelift::codegen::ir::{StackSlot, TrapCode};
use cranelift::prelude::*;
use cranelift_module::{DataDescription, Module};
use pith_backend_shared::ir::{parse_i64_operand, parse_reg};

/// Where an array that a function can name is.
#[derive(Clone, Copy)]
pub(in crate::ir_consumer) enum ArrayPlace {
    Frame(StackSlot),
    /// The address that the caller passed.
    Parameter(Value),
}

/// The code of a trap behind a call that never returns.
const NEVER_REACHED: u8 = 1;

/// The most words that `array_copy` moves without a call.
const MAX_COPIED_WORDS: i64 = 16;

/// The type of an element in memory, and whether a narrow one has a sign.
fn element_type(kind: &str) -> Option<(Type, bool)> {
    Some(match kind {
        "f64" => (types::F64, false),
        "i64" => (types::I64, false),
        "i32" => (types::I32, true),
        "u32" => (types::I32, false),
        "i16" => (types::I16, true),
        "u16" => (types::I16, false),
        "i8" => (types::I8, true),
        "u8" | "bool" => (types::I8, false),
        _ => return None,
    })
}

/// Give a global array its first bytes: zeros for `24`, and the elements for
/// `24:i64:1,2,3`. None when the text is malformed.
pub(in crate::ir_consumer) fn define_global_array(data: &mut DataDescription, text: &str) -> Option<()> {
    data.set_align(16);
    let mut parts = text.splitn(3, ':');
    let size: usize = parts.next()?.parse().ok()?;
    let (Some(kind), Some(numbers)) = (parts.next(), parts.next()) else {
        data.define_zeroinit(size);
        return Some(());
    };
    let width = element_type(kind)?.0.bytes() as usize;
    let mut bytes = Vec::with_capacity(size);
    for number in numbers.split(',') {
        let word = match kind {
            "f64" => number.parse::<f64>().ok()?.to_le_bytes(),
            _ => number.parse::<i64>().ok()?.to_le_bytes(),
        };
        bytes.extend_from_slice(&word[..width]);
    }
    data.define(bytes.into_boxed_slice());
    Some(())
}

impl FuncLowerer<'_, '_, '_, '_, '_> {
    fn array_error(&self, problem: &str, line: &str) -> CompileError {
        CompileError::ModuleError(format!("ir consumer: {problem} in {}: {line}", self.func_name))
    }

    /// The address in a register that has one.
    pub(super) fn array_address(&self, token: &str) -> Option<Value> {
        self.array_addresses.get(&token.parse::<usize>().ok()?).copied()
    }

    fn array_operand(&self, token: &str, line: &str) -> Result<Value, CompileError> {
        self.array_address(token).ok_or_else(|| self.array_error("a register without an array", line))
    }

    pub(super) fn lower_array(&mut self, line: &str, parts: &[&str]) -> Result<(), CompileError> {
        match *parts {
            ["array", name, size] => {
                let size = size.parse().map_err(|_| self.array_error("a bad size", line))?;
                let data = StackSlotData::new(StackSlotKind::ExplicitSlot, size, 4);
                let slot = self.builder.create_sized_stack_slot(data);
                self.arrays.insert(name.to_string(), ArrayPlace::Frame(slot));
            }
            ["array_addr", reg, name] => {
                let address = match (self.arrays.get(name), self.mctx.global_data.get(name)) {
                    (Some(&ArrayPlace::Frame(slot)), _) => self.builder.ins().stack_addr(types::I64, slot, 0),
                    (Some(&ArrayPlace::Parameter(address)), _) => address,
                    (None, Some(global)) => {
                        let gv = cached_data_gv(self.codegen, &mut self.builder, &mut self.data_gv_cache, global.data);
                        self.builder.ins().global_value(types::I64, gv)
                    }
                    (None, None) => return Err(self.array_error("an unknown array", line)),
                };
                self.array_addresses.insert(parse_reg(reg, line, self.func_name)?, address);
            }
            ["array_field", reg, object, offset, _] => {
                let object = get_reg(&self.regs, object)?;
                let offset = offset.parse().map_err(|_| self.array_error("a bad offset", line))?;
                emit_struct_access_checks(
                    self.codegen,
                    &mut self.builder,
                    &mut self.func_ref_cache,
                    self.mctx.runtime_funcs,
                    self.mctx.quarantine,
                    self.mctx.sanitize,
                    false,
                    object,
                    offset,
                )?;
                let address = self.builder.ins().iadd_imm(object, i64::from(offset));
                self.array_addresses.insert(parse_reg(reg, line, self.func_name)?, address);
            }
            ["array_at", reg, size, array, index, count, miss] => {
                let size = parse_i64_operand(size, "array size", line, self.func_name)?;
                let address = self.element_address(size, array, index, count, miss, line)?;
                self.array_addresses.insert(parse_reg(reg, line, self.func_name)?, address);
            }
            ["array_load", reg, kind, array, index, count, miss] => {
                let (ty, signed) = element_type(kind).ok_or_else(|| self.array_error("a bad element kind", line))?;
                let address = self.element_address(ty.bytes().into(), array, index, count, miss, line)?;
                self.report_access(false, ty, address);
                let element = self.builder.ins().load(ty, MemFlags::trusted(), address, 0);
                let word = match ty {
                    types::I64 => element,
                    types::F64 => self.builder.ins().bitcast(types::I64, MemFlags::new(), element),
                    _ if signed => self.builder.ins().sextend(types::I64, element),
                    _ => self.builder.ins().uextend(types::I64, element),
                };
                self.regs.insert(parse_reg(reg, line, self.func_name)?, word);
            }
            ["array_store", value, kind, array, index, count, miss] => {
                let (ty, _) = element_type(kind).ok_or_else(|| self.array_error("a bad element kind", line))?;
                let word = get_reg(&self.regs, value)?;
                let address = self.element_address(ty.bytes().into(), array, index, count, miss, line)?;
                let element = match ty {
                    types::I64 => word,
                    types::F64 => self.builder.ins().bitcast(types::F64, MemFlags::new(), word),
                    _ => self.builder.ins().ireduce(ty, word),
                };
                self.report_access(true, ty, address);
                self.builder.ins().store(MemFlags::trusted(), element, address, 0);
            }
            ["array_copy", to, from, size] => {
                let to = self.array_operand(to, line)?;
                let from = self.array_operand(from, line)?;
                let size = parse_i64_operand(size, "array size", line, self.func_name)?;
                self.copy_array(to, from, size);
            }
            _ => return Err(self.array_error("a malformed array instruction", line)),
        }
        Ok(())
    }

    /// Tell the sanitizer of an access, when the build has one. Its hooks are for words.
    fn report_access(&mut self, write: bool, ty: Type, address: Value) {
        if ty.bytes() == 8 {
            let hooks = self.mctx.sanitize;
            emit_sanitize_check(self.codegen, &mut self.builder, &mut self.func_ref_cache, hooks, write, address, 0);
        }
    }

    /// The address of an element, after the test that its index is one of the array's.
    fn element_address(
        &mut self,
        size: i64,
        array: &str,
        index: &str,
        count: &str,
        miss: &str,
        line: &str,
    ) -> Result<Value, CompileError> {
        let array = self.array_operand(array, line)?;
        let index = get_reg(&self.regs, index)?;
        if miss != "-" {
            let count = parse_i64_operand(count, "array length", line, self.func_name)?;
            self.check_index(index, count, miss)?;
        }
        let offset = if size.count_ones() == 1 {
            self.builder.ins().ishl_imm(index, i64::from(size.trailing_zeros()))
        } else {
            self.builder.ins().imul_imm(index, size)
        };
        Ok(self.builder.ins().iadd(array, offset))
    }

    fn check_index(&mut self, index: Value, count: i64, miss: &str) -> Result<(), CompileError> {
        let is_inside = self.builder.ins().icmp_imm(IntCC::UnsignedLessThan, index, count);
        let inside = self.builder.create_block();
        if miss != "trap" {
            let outside = get_label(&self.labels, miss, self.func_name)?;
            self.builder.ins().brif(is_inside, inside, &[], outside, &[]);
            self.builder.switch_to_block(inside);
            return Ok(());
        }
        let outside = self.builder.create_block();
        self.builder.set_cold_block(outside);
        self.builder.ins().brif(is_inside, inside, &[], outside, &[]);
        self.builder.switch_to_block(outside);
        let error = runtime_func_ref(
            self.codegen,
            &mut self.builder,
            &mut self.func_ref_cache,
            self.mctx.runtime_funcs,
            "pith_array_index_error",
        )?;
        let count = self.builder.ins().iconst(types::I64, count);
        self.builder.ins().call(error, &[index, count]);
        self.builder.ins().trap(TrapCode::unwrap_user(NEVER_REACHED));
        self.builder.switch_to_block(inside);
        Ok(())
    }

    /// Copy a whole array. The two are the same or have no byte in common, so all of a
    /// word is read before it is written.
    fn copy_array(&mut self, to: Value, from: Value, size: i64) {
        if size > MAX_COPIED_WORDS * 8 {
            let size = self.builder.ins().iconst(types::I64, size);
            self.builder.call_memcpy(self.codegen.module.target_config(), to, from, size);
            return;
        }
        let mut done = 0;
        for ty in [types::I64, types::I32, types::I16, types::I8] {
            while size - done >= i64::from(ty.bytes()) {
                let part = self.builder.ins().load(ty, MemFlags::new(), from, done as i32);
                self.builder.ins().store(MemFlags::new(), part, to, done as i32);
                done += i64::from(ty.bytes());
            }
        }
    }
}
