//! Call, closure-call (`callc`), struct-allocation (`salloc`), indirect-call
//! (`calli`), register-pair (`rcall`), and string-join lowering.

use super::FuncLowerer;
use crate::ir_consumer::arith::emit_bits_op;
use crate::ir_consumer::fast_paths::{
    checked_store_branch, emit_closure_call, inline_list_get_opt, inline_list_set_value_branch,
    inline_runtime_call, is_noop_count_call, is_null_safe_release,
};
use crate::ir_consumer::instrumentation::{cached_func_ref, coerce_call_args, runtime_func_ref};
use crate::ir_consumer::ir::{
    get_label, get_reg, normalize_runtime_result, parse_call_shape, parse_reg,
    retkind_expects_a_value,
};
use crate::ir_consumer::passes::scans::{bits_builtin_op, opt_getter_pair};
use crate::ir_consumer::passes::string_fusion::join_int_bits;
use crate::CompileError;
use cranelift::prelude::*;
use cranelift_module::{FuncId, Module};
use pith_runtime::abi::{APPEND_MANY_MAX, CONCAT_MANY_MAX};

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
    /// Shared helper for `pith_concat_cstr(a, b)` used by both `concat` and
    /// legacy string-typed `add`.
    pub(super) fn emit_concat_cstr(&mut self, a: Value, b: Value) -> Value {
        if let Some(&concat_id) = self.mctx.runtime_funcs.get("pith_concat_cstr") {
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
        let many = runtime_func_ref(
            self.codegen,
            &mut self.builder,
            &mut self.func_ref_cache,
            self.mctx.runtime_funcs,
            "pith_concat_cstr_many",
        )?;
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
        self.kinds.set(reg, "string");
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
        let append = runtime_func_ref(
            self.codegen,
            &mut self.builder,
            &mut self.func_ref_cache,
            self.mctx.runtime_funcs,
            "pith_cstring_append_many",
        )?;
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
        self.kinds.set(reg, "string");
        Ok(())
    }

    pub(super) fn lower_concat(&mut self, line: &str, parts: &[&str]) -> Result<(), CompileError> {
        let reg = parse_reg(parts[1], line, self.func_name)?;
        let a = get_reg(&self.regs, parts[2])?;
        let b = get_reg(&self.regs, parts[3])?;
        let joined = self.emit_concat_cstr(a, b);
        self.regs.insert(reg, joined);
        self.kinds.set(reg, "string");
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
        let mut args = Vec::with_capacity(nargs);
        for j in 0..nargs {
            args.push(get_reg(&self.regs, parts[arg_start + j])?);
        }
        Ok(args)
    }

    /// Allocate a struct with `args.len()` fields and store each field at `0, 8, ...`.
    fn lower_struct_alloc_values(&mut self, reg: usize, args: &[Value]) {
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
        self.kinds.clear(reg);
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
        self.lower_struct_alloc_values(reg, &args);
        Ok(())
    }

    /// Explicit closure call: `callc REG CLOSURE_REG RETKIND NARGS ARG0 ...`
    pub(super) fn lower_callc(&mut self, line: &str, parts: &[&str]) -> Result<(), CompileError> {
        let reg = parse_reg(parts[1], line, self.func_name)?;
        let closure_reg = parse_reg(parts[2], line, self.func_name)?;
        let closure_handle = get_reg(&self.regs, parts[2])?;
        let retkind = parts[3];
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
        self.kinds.set(reg, retkind);
        Ok(())
    }

    /// Register result ABI call: `rcall flag_reg val_reg fname payload_kind nargs args...`
    pub(super) fn lower_rcall(&mut self, line: &str, parts: &[&str]) -> Result<(), CompileError> {
        let flag_reg = parse_reg(parts[1], line, self.func_name)?;
        let val_reg = parse_reg(parts[2], line, self.func_name)?;
        let fname = parts[3];
        let payload_kind = parts[4];
        let nargs: usize = parts[5].parse().map_err(|_| {
            CompileError::ModuleError(format!(
                "ir consumer: malformed rcall instruction in {}: {}",
                self.func_name, line
            ))
        })?;
        let mut args = self.collect_call_args("rcall", line, parts, 6, nargs)?;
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
        self.kinds.clear(flag_reg);
        self.kinds.set(val_reg, payload_kind);
        Ok(())
    }

    /// Try lowering a non-escaping optional getter (`pith_list_get_opt` or a
    /// register-pair getter) or its paired virtual-shell release.
    #[allow(clippy::too_many_arguments)]
    fn try_lower_virtual_opt(
        &mut self,
        line: &str,
        reg: usize,
        fname: &str,
        nargs: usize,
        parts: &[&str],
        arg_start: usize,
        name_is_shadowed: bool,
    ) -> Result<bool, CompileError> {
        if fname == "pith_list_get_opt"
            && nargs == 2
            && !name_is_shadowed
            && self.inline_opt_regs.contains(&reg)
        {
            let args = self.collect_call_args("call", line, parts, arg_start, 2)?;
            let pair = inline_list_get_opt(
                self.codegen,
                &mut self.builder,
                &mut self.data_gv_cache,
                self.mctx.invalid_sentinel,
                args[0],
                args[1],
            );
            self.virtual_opts.insert(reg, pair);
            self.regs.remove(&reg);
            self.kinds.clear(reg);
            return Ok(true);
        }

        if let Some(pair_name) = opt_getter_pair(fname)
            .filter(|_| !name_is_shadowed && self.inline_opt_regs.contains(&reg))
        {
            if let Some(&fid) = self.mctx.runtime_funcs.get(pair_name) {
                let args = self.collect_call_args("call", line, parts, arg_start, nargs)?;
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
                        "ir consumer: call to '{}' in {} passes {} args, expected {}",
                        fname,
                        self.func_name,
                        args.len(),
                        expected_params
                    )));
                }
                let call = self.builder.ins().call(fref, &args);
                let &[flag, value] = self.builder.func.dfg.inst_results(call) else {
                    return Err(CompileError::ModuleError(format!(
                        "ir consumer: {} does not return a register pair",
                        pair_name
                    )));
                };
                self.virtual_opts.insert(reg, (flag, value));
                self.regs.remove(&reg);
                self.kinds.clear(reg);
                return Ok(true);
            }
        }

        // Release of a virtualized tuple is a no-op.
        if !name_is_shadowed
            && fname == "pith_struct_release"
            && nargs == 1
            && parts.len() > arg_start
        {
            if let Ok(arg_reg) = parts[arg_start].parse::<usize>() {
                if self.virtual_opts.contains_key(&arg_reg) {
                    let zero = self.builder.ins().iconst(types::I64, 0);
                    self.regs.insert(reg, zero);
                    self.kinds.clear(reg);
                    self.virtual_opts.remove(&reg);
                    return Ok(true);
                }
            }
        }

        Ok(false)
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
        let mut returns_float = false;
        if !self.builder.func.dfg.inst_results(call).is_empty() {
            let result = self.builder.func.dfg.first_result(call);
            let result_ty = self.builder.func.dfg.value_type(result);
            if result_ty == types::F64 {
                let cast = self
                    .builder
                    .ins()
                    .bitcast(types::I64, MemFlags::new(), result);
                self.regs.insert(reg, cast);
                returns_float = true;
            } else {
                let normalized = if runtime_call {
                    normalize_runtime_result(&mut self.builder, result, retkind)
                } else {
                    result
                };
                self.regs.insert(reg, normalized);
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
        self.kinds.set(reg, retkind);
        if returns_float {
            self.kinds.floats.insert(reg);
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
        let (mut fname, retkind, nargs, arg_start) = parse_call_shape(parts).ok_or_else(|| {
            CompileError::ModuleError(format!(
                "ir consumer: malformed call instruction in {}: {}",
                self.func_name, line
            ))
        })?;

        // Legacy struct constructor: `call REG StructName KIND N args...`
        if self.mctx.struct_names.contains(fname) {
            let args = self.collect_call_args("call", line, parts, arg_start, nargs)?;
            self.lower_struct_alloc_values(reg, &args);
            return Ok(());
        }

        // Legacy `__list_get` / `__index` on a string -> `char_at`
        if (fname == "__list_get" || fname == "__index") && nargs >= 1 && parts.len() > arg_start {
            if let Ok(arg_reg) = parts[arg_start].parse::<usize>() {
                if self.kinds.strings.contains(&arg_reg) {
                    fname = "char_at";
                }
            }
        }

        let name_is_shadowed = self.mctx.declared_funcs.contains_key(fname)
            || self.named_vars.contains_key(fname)
            || self.mctx.global_data.contains_key(fname);

        if self.try_lower_virtual_opt(line, reg, fname, nargs, parts, arg_start, name_is_shadowed)?
        {
            return Ok(());
        }

        let args = self.collect_call_args("call", line, parts, arg_start, nargs)?;

        if !name_is_shadowed
            && args.len() == 1
            && is_noop_count_call(fname, args[0], &self.literal_values, self.builder.func)
        {
            let zero = self.builder.ins().iconst(types::I64, 0);
            self.regs.insert(reg, zero);
            self.kinds.clear(reg);
            return Ok(());
        }

        // Inline 2-arg bitwise wrappers and bit builtins.
        if args.len() == 2 && !self.named_vars.contains_key(fname) {
            let alias_op = self.mctx.bits_aliases.get(fname).copied().or_else(|| {
                if name_is_shadowed {
                    None
                } else {
                    bits_builtin_op(fname)
                }
            });
            if let Some(op) = alias_op {
                let shift_range = self.range_of_value(args[1]);
                let v = emit_bits_op(&mut self.builder, op, args[0], args[1], shift_range);
                self.regs.insert(reg, v);
                self.kinds.clear(reg);
                return Ok(());
            }
        }

        // Fused checked list store + immediately following `brif`.
        // Only fuse when neither target is a back-edge (preserving preemption
        // safepoints) and `reg` is not read after the `brif`.
        if self.mctx.fast_paths && !name_is_shadowed && args.len() == 3 {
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

        if let Some(value) = inline_runtime_call(
            self.codegen,
            &mut self.builder,
            &mut self.func_ref_cache,
            &mut self.data_gv_cache,
            self.mctx.runtime_funcs,
            self.mctx.runtime_switches,
            self.mctx.invalid_sentinel,
            self.first_param_is_closure,
            fname,
            retkind,
            &args,
            name_is_shadowed || !self.mctx.fast_paths,
        )? {
            self.regs.insert(reg, value);
            self.kinds.set(reg, retkind);
            if crate::runtime_imports::runtime_returns_float(fname) {
                self.kinds.floats.insert(reg);
            }
            return Ok(());
        }

        let mut runtime_call = false;
        let fid = if self.named_vars.contains_key(fname) {
            None
        } else if let Some(&fid) = self.mctx.declared_funcs.get(fname) {
            Some(fid)
        } else if self.mctx.global_data.contains_key(fname) {
            None
        } else if let Some(&fid) = self.mctx.runtime_funcs.get(fname) {
            runtime_call = true;
            Some(fid)
        } else {
            None
        };

        if let Some(fid) = fid {
            self.lower_direct_call(reg, fname, retkind, fid, runtime_call, args)
        } else if let Some(&var) = self.named_vars.get(fname) {
            // Legacy local-slot closure call (superseded by explicit `callc`).
            let closure_handle = self.builder.use_var(var);
            let known_target = self.known_closure_vars.get(fname).copied();
            let result = self.emit_closure_call_or_direct(known_target, closure_handle, &args);
            self.regs.insert(reg, result);
            self.kinds.set(reg, retkind);
            Ok(())
        } else if let Some(&data_id) = self.mctx.global_data.get(fname) {
            // Legacy global-slot closure call (superseded by explicit `callc`).
            let closure_handle = self.load_global_value(data_id);
            let result = emit_closure_call(
                self.codegen,
                &mut self.builder,
                &mut self.func_ref_cache,
                self.mctx.runtime_funcs,
                &mut self.tested_closures,
                closure_handle,
                &args,
                self.mctx.fast_paths,
            );
            self.regs.insert(reg, result);
            self.kinds.set(reg, retkind);
            Ok(())
        } else {
            Err(CompileError::ModuleError(format!(
                "ir consumer: call to unknown function '{}' in {}",
                fname, self.func_name
            )))
        }
    }

    pub(super) fn lower_calli(&mut self, line: &str, parts: &[&str]) -> Result<(), CompileError> {
        let reg = parse_reg(parts[1], line, self.func_name)?;
        let fn_ptr = get_reg(&self.regs, parts[2])?;
        let retkind = parts[3];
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
        self.kinds.set(reg, retkind);
        Ok(())
    }
}
