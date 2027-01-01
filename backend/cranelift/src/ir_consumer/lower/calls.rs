//! Call, closure-call (`callc`), struct-allocation (`salloc`), indirect-call
//! (`calli`), register-pair (`rcall`), and string-join lowering.

use super::FuncLowerer;
use crate::ir::externs::ExternFunction;
use crate::ir::{parse_call_shape, parse_reg, retkind_expects_a_value};
use crate::ir_consumer::arith::iconst_of;
use crate::ir_consumer::externs::{variadic_padding, word_of};
use crate::ir_consumer::fast_paths::{
    checked_store_branch, emit_closure_call, inline_cstring_eq_literal, inline_list_get_opt,
    inline_list_set_value_branch, inline_runtime_call, inline_struct_new, is_noop_count_call,
    is_null_safe_release,
};
use crate::ir_consumer::instrumentation::{cached_func_ref, coerce_call_args, runtime_func_ref};
use crate::ir_consumer::ir_values::{get_label, get_reg};
use crate::CompileError;
use cranelift::prelude::*;
use cranelift_module::{FuncId, Module};
use pith_runtime::abi::{APPEND_MANY_MAX, CONCAT_MANY_MAX};

/// The Int bits of a `concatn` or `appendn` count word, already shifted into
/// place for the runtime call. The self-host emitter chunks joins to at most
/// `max` parts, so a longer join's word is a plain part count.
pub(in crate::ir_consumer) fn join_int_bits(count_word: &str, parts: usize, max: usize) -> i64 {
    if parts > max {
        return 0;
    }
    let word = count_word.parse::<i64>().unwrap_or(0);
    word >> pith_runtime::JOIN_INT_SHIFT << pith_runtime::JOIN_INT_SHIFT
}

/// Count consecutive `sstore REG 0 .. k-1` lines immediately following `line_idx`.
fn fields_stored_after(tokenized: &[Vec<&str>], line_idx: usize, reg_tok: &str) -> usize {
    let mut count = 0usize;
    while let Some(tokens) = tokenized.get(line_idx + 1 + count) {
        if tokens.len() >= 4
            && tokens[0] == "sstore"
            && tokens[1] == reg_tok
            && tokens[2].parse::<usize>().ok() == Some(count)
        {
            count += 1;
        } else {
            break;
        }
    }
    count
}

impl FuncLowerer<'_, '_, '_, '_, '_> {
    /// Emit a direct call to a statically known closure target when `fast_paths`
    /// is enabled and the target's signature matches `(closure, args...) -> i64`;
    /// otherwise fall back to `emit_closure_call`.
    fn emit_closure_call_or_direct(
        &mut self,
        known_target: Option<&str>,
        closure_handle: Value,
        args: &[Value],
    ) -> Value {
        if self.mctx.fast_paths {
            if let Some(target_name) = known_target {
                if let Some(&fid) = self.mctx.declared_funcs.get(target_name) {
                    let fref = cached_func_ref(
                        self.codegen,
                        &mut self.builder,
                        &mut self.func_ref_cache,
                        fid,
                    );
                    let sig_ref = self.builder.func.dfg.ext_funcs[fref].signature;
                    let sig = &self.builder.func.dfg.signatures[sig_ref];
                    let sig_matches = sig.params.len() == 1 + args.len()
                        && sig.returns.len() == 1
                        && sig.params.iter().all(|p| p.value_type == types::I64)
                        && sig.returns[0].value_type == types::I64;
                    if sig_matches {
                        let mut direct_args = Vec::with_capacity(1 + args.len());
                        direct_args.push(closure_handle);
                        direct_args.extend_from_slice(args);
                        let call = self.builder.ins().call(fref, &direct_args);
                        return self.builder.func.dfg.first_result(call);
                    }
                }
            }
        }
        emit_closure_call(
            self.codegen,
            &mut self.builder,
            &mut self.func_ref_cache,
            self.mctx.runtime_funcs,
            &mut self.tested_closures,
            closure_handle,
            args,
            self.mctx.fast_paths,
        )
    }
    /// Join two strings with `text_join_2`.
    pub(super) fn emit_concat_cstr(&mut self, a: Value, b: Value) -> Value {
        if let Some(&concat_id) = self.mctx.declared_funcs.get("text_join_2") {
            let concat_ref = cached_func_ref(
                self.codegen,
                &mut self.builder,
                &mut self.func_ref_cache,
                concat_id,
            );
            let call = self.builder.ins().call(concat_ref, &[a, b]);
            if !self.builder.func.dfg.inst_results(call).is_empty() {
                return self.builder.func.dfg.first_result(call);
            }
        }
        a
    }

    pub(super) fn lower_concatn(&mut self, line: &str, parts: &[&str]) -> Result<(), CompileError> {
        let reg = parse_reg(parts[1], line, self.func_name)?;
        let ints = join_int_bits(parts[2], parts.len() - 3, CONCAT_MANY_MAX);
        let mut values = Vec::with_capacity(parts.len() - 3);
        for t in &parts[3..] {
            values.push(get_reg(&self.regs, t)?);
        }
        if values.len() <= CONCAT_MANY_MAX {
            let mask = ((ints as u64) >> pith_runtime::JOIN_INT_SHIFT) & ((1u64 << values.len()) - 1);
            let specialized = match (values.len(), mask) {
                (2, 0) => Some("text_join_2"),
                (2, 1) => Some("text_join_int_str"),
                (2, 2) => Some("text_join_str_int"),
                (3, 0) => Some("text_join_3"),
                (3, 2) => Some("text_join_str_int_str"),
                (4, 0) => Some("text_join_4"),
                (4, 2) => Some("text_join_str_int_str_str"),
                _ => None,
            };
            if let Some(name) = specialized {
                if let Some(&func_id) = self.mctx.declared_funcs.get(name) {
                    let func_ref = cached_func_ref(
                        self.codegen,
                        &mut self.builder,
                        &mut self.func_ref_cache,
                        func_id,
                    );
                    let call = self.builder.ins().call(func_ref, &values);
                    let joined = self.builder.func.dfg.first_result(call);
                    self.regs.insert(reg, joined);
                    return Ok(());
                }
            }
        }
        let &many_id = self.mctx.declared_funcs.get("text_join_many").ok_or_else(|| {
            CompileError::ModuleError(format!(
                "ir consumer: missing text_join_many in {}",
                self.func_name
            ))
        })?;
        let many = cached_func_ref(
            self.codegen,
            &mut self.builder,
            &mut self.func_ref_cache,
            many_id,
        );
        let release = runtime_func_ref(
            self.codegen,
            &mut self.builder,
            &mut self.func_ref_cache,
            self.mctx.runtime_funcs,
            "pith_cstring_release",
        )?;
        let max = CONCAT_MANY_MAX;
        let mut acc: Option<Value> = None;
        let mut rest = &values[..];
        let joined = loop {
            let room = if acc.is_some() { max - 1 } else { max };
            let take = rest.len().min(room);
            let mut group: Vec<Value> = acc.into_iter().collect();
            group.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            let count = self.builder.ins().iconst(types::I64, group.len() as i64 | ints);
            let mut args = vec![count];
            args.extend_from_slice(&group);
            while args.len() < max + 1 {
                args.push(self.builder.ins().iconst(types::I64, 0));
            }
            let call = self.builder.ins().call(many, &args);
            let joined = self.builder.func.dfg.first_result(call);
            if let Some(previous) = acc {
                self.builder.ins().call(release, &[previous]);
            }
            if rest.is_empty() {
                break joined;
            }
            acc = Some(joined);
        };
        self.regs.insert(reg, joined);
        Ok(())
    }

    pub(super) fn lower_appendn(&mut self, line: &str, parts: &[&str]) -> Result<(), CompileError> {
        let reg = parse_reg(parts[1], line, self.func_name)?;
        let ints = join_int_bits(parts[2], parts.len() - 4, APPEND_MANY_MAX);
        let mut acc = get_reg(&self.regs, parts[3])?;
        let mut values = Vec::with_capacity(parts.len() - 4);
        for t in &parts[4..] {
            values.push(get_reg(&self.regs, t)?);
        }
        if values.len() <= APPEND_MANY_MAX {
            let mask = ((ints as u64) >> pith_runtime::JOIN_INT_SHIFT) & ((1u64 << values.len()) - 1);
            let specialized = match (values.len(), mask) {
                (1, 0) => Some("text_append_1"),
                (2, 0) => Some("text_append_2"),
                (3, 0) => Some("text_append_3"),
                (3, 2) => Some("text_append_str_int_str"),
                _ => None,
            };
            if let Some(name) = specialized {
                if let Some(&func_id) = self.mctx.declared_funcs.get(name) {
                    let func_ref = cached_func_ref(
                        self.codegen,
                        &mut self.builder,
                        &mut self.func_ref_cache,
                        func_id,
                    );
                    let mut args = Vec::with_capacity(values.len() + 1);
                    args.push(acc);
                    args.extend_from_slice(&values);
                    let call = self.builder.ins().call(func_ref, &args);
                    let joined = self.builder.func.dfg.first_result(call);
                    self.regs.insert(reg, joined);
                    return Ok(());
                }
            }
        }
        let &append_id = self.mctx.declared_funcs.get("text_append_many").ok_or_else(|| {
            CompileError::ModuleError(format!(
                "ir consumer: missing text_append_many in {}",
                self.func_name
            ))
        })?;
        let append = cached_func_ref(
            self.codegen,
            &mut self.builder,
            &mut self.func_ref_cache,
            append_id,
        );
        let max = APPEND_MANY_MAX;
        for group in values.chunks(max) {
            let count = self.builder.ins().iconst(types::I64, group.len() as i64 | ints);
            let mut args = vec![count, acc];
            args.extend_from_slice(group);
            while args.len() < max + 2 {
                args.push(self.builder.ins().iconst(types::I64, 0));
            }
            let call = self.builder.ins().call(append, &args);
            acc = self.builder.func.dfg.first_result(call);
        }
        self.regs.insert(reg, acc);
        Ok(())
    }

    pub(super) fn lower_concat(&mut self, line: &str, parts: &[&str]) -> Result<(), CompileError> {
        let reg = parse_reg(parts[1], line, self.func_name)?;
        let a = get_reg(&self.regs, parts[2])?;
        let b = get_reg(&self.regs, parts[3])?;
        let joined = self.emit_concat_cstr(a, b);
        self.regs.insert(reg, joined);
        Ok(())
    }

    /// Collect `nargs` register operands starting at `arg_start`, rejecting
    /// truncated instructions loudly instead of silently dropping arguments.
    fn collect_call_args(
        &self,
        op: &str,
        line: &str,
        parts: &[&str],
        arg_start: usize,
        nargs: usize,
    ) -> Result<Vec<Value>, CompileError> {
        let Some(end) = arg_start.checked_add(nargs) else {
            return Err(CompileError::ModuleError(format!(
                "ir consumer: {op} argument count overflow in {}: {}",
                self.func_name, line
            )));
        };
        if parts.len() < end {
            return Err(CompileError::ModuleError(format!(
                "ir consumer: {op} is missing arguments in {}: {}",
                self.func_name, line
            )));
        }
        // the callee's name in a `call` or an `rcall`. only the program's own functions
        // take arrays
        let is_own = self.mctx.declared_funcs.contains_key(parts[arg_start - 3]);
        let mut args = Vec::with_capacity(nargs);
        for token in &parts[arg_start..end] {
            args.push(match self.array_address(token) {
                Some(address) if is_own => address,
                _ => get_reg(&self.regs, token)?,
            });
        }
        Ok(args)
    }

    /// Allocate a struct with `args.len()` fields and store each field at `0, 8, ...`.
    fn lower_struct_alloc_values(&mut self, reg: usize, args: &[Value]) -> Result<(), CompileError> {
        if self.mctx.fast_paths && !args.is_empty() {
            let ptr = inline_struct_new(
                self.codegen,
                &mut self.builder,
                &mut self.func_ref_cache,
                &mut self.data_gv_cache,
                args.len() as i64,
            )?;
            for (i, arg) in args.iter().enumerate() {
                let offset = (i * 8) as i32;
                self.builder.ins().store(MemFlags::new(), *arg, ptr, offset);
            }
            self.new_structs.insert(ptr);
            self.regs.insert(reg, ptr);
            return Ok(());
        }
        if let Some(&alloc_id) = self.mctx.runtime_funcs.get("pith_struct_alloc") {
            let alloc_ref = cached_func_ref(
                self.codegen,
                &mut self.builder,
                &mut self.func_ref_cache,
                alloc_id,
            );
            let nfields = self.builder.ins().iconst(types::I64, args.len() as i64);
            let alloc_call = self.builder.ins().call(alloc_ref, &[nfields]);
            let ptr = self.builder.func.dfg.first_result(alloc_call);
            for (i, arg) in args.iter().enumerate() {
                let offset = (i * 8) as i32;
                self.builder.ins().store(MemFlags::new(), *arg, ptr, offset);
            }
            self.regs.insert(reg, ptr);
        } else {
            let zero = self.builder.ins().iconst(types::I64, 0);
            self.regs.insert(reg, zero);
        }
        Ok(())
    }

    /// Explicit struct allocation: `salloc REG TYPE NARGS ARG0 ...`
    pub(super) fn lower_salloc(&mut self, line: &str, parts: &[&str]) -> Result<(), CompileError> {
        let reg = parse_reg(parts[1], line, self.func_name)?;
        let nargs: usize = parts[3].parse().map_err(|_| {
            CompileError::ModuleError(format!(
                "ir consumer: malformed salloc in {}: {}",
                self.func_name, line
            ))
        })?;
        let args = self.collect_call_args("salloc", line, parts, 4, nargs)?;
        self.lower_struct_alloc_values(reg, &args)
    }

    /// Explicit closure call: `callc REG CLOSURE_REG RETKIND NARGS ARG0 ...`
    pub(super) fn lower_callc(&mut self, line: &str, parts: &[&str]) -> Result<(), CompileError> {
        let reg = parse_reg(parts[1], line, self.func_name)?;
        let closure_reg = parse_reg(parts[2], line, self.func_name)?;
        let closure_handle = get_reg(&self.regs, parts[2])?;
        let nargs: usize = parts[4].parse().map_err(|_| {
            CompileError::ModuleError(format!(
                "ir consumer: malformed callc in {}: {}",
                self.func_name, line
            ))
        })?;
        let args = self.collect_call_args("callc", line, parts, 5, nargs)?;
        let known_target = self.known_closure_regs.get(&closure_reg).copied();
        let result = self.emit_closure_call_or_direct(known_target, closure_handle, &args);
        self.regs.insert(reg, result);
        Ok(())
    }

    /// Register result ABI call: `rcall flag_reg val_reg fname payload_kind nargs args...`
    pub(super) fn lower_rcall(&mut self, line: &str, parts: &[&str]) -> Result<(), CompileError> {
        let flag_reg = parse_reg(parts[1], line, self.func_name)?;
        let val_reg = parse_reg(parts[2], line, self.func_name)?;
        let fname = parts[3];
        let nargs: usize = parts[5].parse().map_err(|_| {
            CompileError::ModuleError(format!(
                "ir consumer: malformed rcall instruction in {}: {}",
                self.func_name, line
            ))
        })?;
        let mut args = self.collect_call_args("rcall", line, parts, 6, nargs)?;
        if fname == "pith_list_get_opt_pair"
            && self.mctx.fast_paths
            && args.len() == 2
            && !self.mctx.declared_funcs.contains_key(fname)
        {
            if let Some(sentinel) = self.mctx.invalid_sentinel {
                let (flag_v, payload_v) = inline_list_get_opt(
                    self.codegen,
                    &mut self.builder,
                    &mut self.data_gv_cache,
                    sentinel,
                    args[0],
                    args[1],
                );
                self.regs.insert(flag_reg, flag_v);
                self.regs.insert(val_reg, payload_v);
                return Ok(());
            }
        }
        let fid = self
            .mctx
            .declared_funcs
            .get(fname)
            .or_else(|| self.mctx.runtime_funcs.get(fname))
            .copied()
            .ok_or_else(|| {
                CompileError::ModuleError(format!(
                    "ir consumer: rcall to unknown function {} in {}",
                    fname, self.func_name
                ))
            })?;
        let fref = cached_func_ref(
            self.codegen,
            &mut self.builder,
            &mut self.func_ref_cache,
            fid,
        );
        let expected_params = self.builder.func.dfg.signatures
            [self.builder.func.dfg.ext_funcs[fref].signature]
            .params
            .len();
        if args.len() != expected_params {
            return Err(CompileError::ModuleError(format!(
                "ir consumer: rcall to '{}' in {} passes {} args, expected {}",
                fname,
                self.func_name,
                args.len(),
                expected_params
            )));
        }
        coerce_call_args(&mut self.builder, fref, &mut args);
        let call = self.builder.ins().call(fref, &args);
        let results = self.builder.func.dfg.inst_results(call);
        let &[flag_v, payload_v] = results else {
            return Err(CompileError::ModuleError(format!(
                "ir consumer: rcall to {} in {}, which does not return a register pair",
                fname, self.func_name
            )));
        };
        self.regs.insert(flag_reg, flag_v);
        // Inspect the actual Cranelift payload type so `result_reg_f` bitcasts
        // F64 -> I64 even when the IR payload_kind is not literally `"float"`.
        let payload_is_f64 = self.builder.func.dfg.value_type(payload_v) == types::F64;
        if payload_is_f64 {
            let cast = self
                .builder
                .ins()
                .bitcast(types::I64, MemFlags::new(), payload_v);
            self.regs.insert(val_reg, cast);
        } else {
            self.regs.insert(val_reg, payload_v);
        }
        Ok(())
    }

    /// Lower a direct call to a user function (`runtime_call = false`) or
    /// runtime import (`runtime_call = true`).
    fn lower_direct_call(
        &mut self,
        reg: usize,
        fname: &str,
        retkind: &str,
        fid: FuncId,
        runtime_call: bool,
        mut args: Vec<Value>,
    ) -> Result<(), CompileError> {
        let fref = cached_func_ref(
            self.codegen,
            &mut self.builder,
            &mut self.func_ref_cache,
            fid,
        );
        let sig_ref = self.builder.func.dfg.ext_funcs[fref].signature;
        let sig = &self.builder.func.dfg.signatures[sig_ref];
        if sig.returns.len() > 1 {
            return Err(CompileError::ModuleError(format!(
                "ir consumer: call to '{}' in {} must be an rcall: it returns a register pair",
                fname, self.func_name
            )));
        }
        if args.len() != sig.params.len() {
            return Err(CompileError::ModuleError(format!(
                "ir consumer: call to '{}' in {} passes {} args, expected {}",
                fname,
                self.func_name,
                args.len(),
                sig.params.len()
            )));
        }
        coerce_call_args(&mut self.builder, fref, &mut args);
        let guard_null = runtime_call && args.len() == 1 && is_null_safe_release(fname);
        let done_block = if guard_null {
            let call_block = self.builder.create_block();
            let done_block = self.builder.create_block();
            self.builder
                .ins()
                .brif(args[0], call_block, &[], done_block, &[]);
            self.builder.switch_to_block(call_block);
            self.builder.seal_block(call_block);
            Some(done_block)
        } else {
            None
        };
        let call = self.builder.ins().call(fref, &args);
        if let Some(done_block) = done_block {
            self.builder.ins().jump(done_block, &[]);
            self.builder.switch_to_block(done_block);
            self.builder.seal_block(done_block);
        }
        if !self.builder.func.dfg.inst_results(call).is_empty() {
            let result = self.builder.func.dfg.first_result(call);
            let result_ty = self.builder.func.dfg.value_type(result);
            if result_ty == types::F64 {
                let cast = self
                    .builder
                    .ins()
                    .bitcast(types::I64, MemFlags::new(), result);
                self.regs.insert(reg, cast);
            } else {
                self.regs.insert(reg, result);
            }
        } else {
            if retkind_expects_a_value(retkind) {
                return Err(CompileError::ModuleError(format!(
                    "ir consumer: call to '{}' in {} asks for a {} result, but the function returns nothing",
                    fname, self.func_name, retkind
                )));
            }
            let zero = self.builder.ins().iconst(types::I64, 0);
            self.regs.insert(reg, zero);
        }
        Ok(())
    }

    pub(super) fn lower_call(
        &mut self,
        line_idx: usize,
        line: &str,
        parts: &[&str],
    ) -> Result<(), CompileError> {
        let reg = parse_reg(parts[1], line, self.func_name)?;
        let (fname, retkind, nargs, arg_start) = parse_call_shape(parts).ok_or_else(|| {
            CompileError::ModuleError(format!(
                "ir consumer: malformed call instruction in {}: {}",
                self.func_name, line
            ))
        })?;

        let is_own = self.mctx.declared_funcs.contains_key(fname);
        let args = self.collect_call_args("call", line, parts, arg_start, nargs)?;

        if !is_own
            && args.len() == 1
            && is_noop_count_call(fname, args[0], &self.literal_values, self.builder.func)
        {
            let zero = self.builder.ins().iconst(types::I64, 0);
            self.regs.insert(reg, zero);
            return Ok(());
        }

        // `s == "literal"`: settle the common mismatch on the first bytes.
        if self.mctx.fast_paths && is_own && fname == "string_eq" && args.len() == 2 {
            let literal = match (
                self.literal_prefixes.get(&args[0]),
                self.literal_prefixes.get(&args[1]),
            ) {
                (_, Some(&prefix)) => Some((args[0], args[1], prefix)),
                (Some(&prefix), None) => Some((args[1], args[0], prefix)),
                (None, None) => None,
            };
            if let Some((s, lit, prefix)) = literal {
                let func_id = self.mctx.declared_funcs[fname];
                let fallback = cached_func_ref(
                    self.codegen,
                    &mut self.builder,
                    &mut self.func_ref_cache,
                    func_id,
                );
                let value =
                    inline_cstring_eq_literal(&mut self.builder, s, lit, prefix, fallback);
                self.regs.insert(reg, value);
                return Ok(());
            }
        }

        // Fused checked list store + immediately following `brif`.
        // Only fuse when neither target is a back-edge (preserving preemption
        // safepoints) and `reg` is not read after the `brif`.
        if self.mctx.fast_paths && !is_own && args.len() == 3 {
            let next_tokens = self.tokenized.get(line_idx + 1).map(Vec::as_slice);
            if let Some((stored, missed)) = checked_store_branch(fname, reg, next_tokens) {
                let has_back_edge = self.defined_labels.contains(stored)
                    || self.defined_labels.contains(missed);
                let reg_tok = parts[1];
                let reg_used_later = self
                    .tokenized
                    .get(line_idx + 2..)
                    .is_some_and(|rest| {
                        rest.iter()
                            .any(|t| t.iter().skip(1).any(|&tok| tok == reg_tok))
                    });
                if !has_back_edge && !reg_used_later {
                    if let Some(sentinel) = self.mctx.invalid_sentinel {
                        let fallback = runtime_func_ref(
                            self.codegen,
                            &mut self.builder,
                            &mut self.func_ref_cache,
                            self.mctx.runtime_funcs,
                            fname,
                        )?;
                        inline_list_set_value_branch(
                            self.codegen,
                            &mut self.builder,
                            &mut self.data_gv_cache,
                            sentinel,
                            [args[0], args[1], args[2]],
                            fallback,
                            get_label(&self.labels, stored, self.func_name)?,
                            get_label(&self.labels, missed, self.func_name)?,
                        );
                        self.terminated = true;
                        return Ok(());
                    }
                }
            }
        }

        if self.mctx.fast_paths && !is_own && fname == "pith_known_length" && args.len() == 1 {
            if let Some(&len) = self.literal_lengths.get(&args[0]) {
                if len <= 16 {
                    let known = self.builder.ins().iconst(types::I64, len as i64);
                    self.regs.insert(reg, known);
                    return Ok(());
                }
            }
        }

        if self.mctx.fast_paths && !is_own && fname == "pith_struct_alloc" && args.len() == 1 {
            if let Some(fields) = iconst_of(self.builder.func, args[0]) {
                if fields > 0 && fields_stored_after(self.tokenized, line_idx, parts[1]) == fields as usize {
                    let ptr = inline_struct_new(
                        self.codegen,
                        &mut self.builder,
                        &mut self.func_ref_cache,
                        &mut self.data_gv_cache,
                        fields,
                    )?;
                    self.new_structs.insert(ptr);
                    self.regs.insert(reg, ptr);
                    return Ok(());
                }
            }
        }

        if let Some(value) = inline_runtime_call(
            self.codegen,
            &mut self.builder,
            &mut self.func_ref_cache,
            &mut self.data_gv_cache,
            self.mctx.runtime_funcs,
            self.mctx.runtime_switches,
            self.mctx.invalid_sentinel,
            self.first_param_is_closure,
            &self.new_structs,
            fname,
            &args,
            is_own || !self.mctx.fast_paths,
        )? {
            self.regs.insert(reg, value);
            return Ok(());
        }

        let runtime_key = match fname {
            "pith_load_elem_u8" => "pith_load_u8",
            "pith_load_elem_u16" => "pith_load_u16",
            "pith_load_elem_u32" => "pith_load_u32",
            "pith_load_elem_u64" => "pith_load_u64",
            "pith_store_field_u64" => "pith_store_u64",
            _ => fname,
        };
        if let Some(&fid) = self.mctx.declared_funcs.get(fname) {
            self.lower_direct_call(reg, fname, retkind, fid, false, args)
        } else if let Some(&fid) = self.mctx.runtime_funcs.get(runtime_key) {
            self.lower_direct_call(reg, runtime_key, retkind, fid, true, args)
        } else if let Some((fid, function)) = self.mctx.c_functions.externs.get(fname) {
            self.lower_extern_call(reg, *fid, function, args)
        } else {
            Err(CompileError::ModuleError(format!(
                "ir consumer: call to unknown function '{}' in {}",
                fname, self.func_name
            )))
        }
    }

    /// Call a C function, whose arguments and result can be narrower than a word. A struct
    /// that comes back in parts goes to the address that the first argument has.
    fn lower_extern_call(
        &mut self,
        reg: usize,
        fid: FuncId,
        function: &ExternFunction<'_>,
        mut args: Vec<Value>,
    ) -> Result<(), CompileError> {
        let parts_go_to = (function.results.len() > 1 && !args.is_empty()).then(|| args.remove(0));
        if args.len() != function.params.len() {
            return Err(CompileError::ModuleError(format!(
                "{} takes {} arguments, not {}",
                function.name,
                function.params.len(),
                args.len()
            )));
        }
        let fref = cached_func_ref(
            self.codegen,
            &mut self.builder,
            &mut self.func_ref_cache,
            fid,
        );
        if let Some(fixed) = function.fixed {
            for _ in 0..variadic_padding(function) {
                args.insert(fixed, self.builder.ins().iconst(types::I64, 0));
            }
        }
        coerce_call_args(&mut self.builder, fref, &mut args);
        let call = self.builder.ins().call(fref, &args);
        let results = self.builder.func.dfg.inst_results(call).to_vec();
        let word = match (parts_go_to, results.first()) {
            (None, Some(&value)) => word_of(&mut self.builder, value, function.results[0]),
            _ => self.builder.ins().iconst(types::I64, 0),
        };
        if let Some(address) = parts_go_to {
            for (part, at) in results.into_iter().zip(0..) {
                self.builder.ins().store(MemFlags::trusted(), part, address, at * 8);
            }
        }
        self.regs.insert(reg, word);
        Ok(())
    }

    pub(super) fn lower_calli(&mut self, line: &str, parts: &[&str]) -> Result<(), CompileError> {
        let reg = parse_reg(parts[1], line, self.func_name)?;
        let fn_ptr = get_reg(&self.regs, parts[2])?;
        let nargs = parts[4].parse::<usize>().map_err(|_| {
            CompileError::ModuleError(format!(
                "ir consumer: malformed calli in {}: {}",
                self.func_name, line
            ))
        })?;
        let args = self.collect_call_args("calli", line, parts, 5, nargs)?;
        let mut sig = self.codegen.module.make_signature();
        for _ in 0..nargs {
            sig.params.push(AbiParam::new(types::I64));
        }
        sig.returns.push(AbiParam::new(types::I64));
        let sig_ref = self.builder.import_signature(sig);
        let call = self.builder.ins().call_indirect(sig_ref, fn_ptr, &args);
        self.regs
            .insert(reg, self.builder.func.dfg.first_result(call));
        Ok(())
    }
}
