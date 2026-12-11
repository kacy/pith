//! Module-level IR compilation driver: Pass 1/1.5/2 orchestration and `main`
//! startup prologue.

use super::dce::{collect_live_globals_and_strings, filter_tracer_reg_body, live_functions};
use super::fast_paths::string_lit_addr;
#[cfg(test)]
pub(super) use super::inliner::is_inline_candidate;
pub(crate) use super::inliner::{
    LOOP_ALLOC_BYTES_CALLS, LOOP_ALLOC_CSTRING_CALLS, LOOP_ALLOC_LIST_CALLS, LOOP_KEEP_CALLS,
    LOOP_PRESERVE_LIVE_CALLS, LOOP_RELEASE_BYTES_CALLS, LOOP_RELEASE_CSTRING_CALLS,
    LOOP_RELEASE_LIST_CALLS, LOOP_RELEASE_OTHER_CALLS, LOOP_RETAIN_BYTES_CALLS,
    LOOP_RETAIN_CSTRING_CALLS, LOOP_RETAIN_LIST_CALLS,
};
use super::inliner::{define_with_inlining, BuiltFunc};
use super::post_passes::loop_hoist::HoistCallSets;
use super::instrumentation::{cached_data_gv, declare_sanitize_hooks};
use super::ir::{
    decode_string_literal, ir_functions, is_count_mark, parse_i64_operand, push_return_types,
};
use super::lower::{compile_ir_function_with_loc, ModuleCtx};
use super::passes::closure_opt::{build_closure_opt_ctx, optimize_closures, ClosureOptCtx};
use super::passes::scans::{
    detect_bits_wrapper, detect_byte_buffer_bytes_wrapper, detect_byte_buffer_string_wrapper,
    detect_byte_buffer_write_string_wrapper, detect_bytes_slice_wrapper,
    detect_tcp_write_all_bytes_wrapper,
};
use super::passes::string_fusion::{
    fuse_buffer_io, fuse_concat_chains, fuse_int_parts, fuse_map_key_lookups, fuse_self_appends,
};
use super::symtab::{build_dense_file_table, emit_overflow_trap_table, emit_symtab_data};
use crate::ir_symbols::{
    CC_REGISTER_TRACERS, GLOBAL_SHADOW_PREFIX, INIT_GLOBALS, INIT_GLOBALS_PREFIX,
};
use crate::options::{CompileOptions, CountCheckMode};
use crate::{CodeGen, CompileError};
use cranelift::prelude::*;
use cranelift_module::{DataId, FuncId, Linkage, Module};
use std::collections::{HashMap, HashSet};

// the count checker's findings on stderr. the compiler only reports them;
// a test or a tooling pass reads the lines and decides whether to fail.
fn report_counts(report: &crate::count_check::CountReport, verbose: bool) {
    eprintln!("{}", report.summary());
    for p in &report.problems {
        eprintln!("  unbalanced: {p}");
    }
    if !report.undecided_reasons.is_empty() {
        let reasons: Vec<String> = report
            .undecided_reasons
            .iter()
            .map(|(r, n)| format!("{n} {r}"))
            .collect();
        eprintln!("  undecided: {}", reasons.join(", "));
    }
    if verbose {
        for d in &report.join_details {
            eprintln!("  join: {d}");
        }
        for u in &report.undecided_names {
            eprintln!("  undecided fn: {u}");
        }
    }
}

/// Compile IR text to native code via Cranelift, reading build knobs once from
/// the environment via [`CompileOptions::from_env`].
pub fn compile_from_ir(
    codegen: &mut CodeGen,
    ir_text: &str,
    runtime_funcs: &HashMap<String, FuncId>,
) -> Result<HashMap<String, FuncId>, CompileError> {
    let options = CompileOptions::from_env()?;
    compile_from_ir_with_options(codegen, ir_text, runtime_funcs, &options)
}

/// Compile IR text to native code using explicit [`CompileOptions`].
pub fn compile_from_ir_with_options(
    codegen: &mut CodeGen,
    ir_text: &str,
    runtime_funcs: &HashMap<String, FuncId>,
    options: &CompileOptions,
) -> Result<HashMap<String, FuncId>, CompileError> {
    // the count checker reads the marks, so it runs before they are dropped
    if options.count_check.is_enabled() {
        let raw: Vec<&str> = ir_text.lines().collect();
        let (report, loop_problems, untagged_problems) = crate::count_check::check_all(&raw);
        report_counts(&report, options.count_check == CountCheckMode::Verbose);
        for p in loop_problems {
            eprintln!("  borrow: {p}");
        }
        for p in untagged_problems {
            eprintln!("  borrow: {p}");
        }
        // `only` is for tools that want the report and nothing else, such as
        // the mutation run that checks the checker
        if options.count_check == CountCheckMode::Only {
            return Err(CompileError::ModuleError(
                "stopped after the count check (PITH_CHECK_COUNTS=only)".into(),
            ));
        }
    }
    // `mark` lines are notes for the count checker and generate nothing. they
    // go before any pass reads the text, so they can't split a pattern the
    // rewrites below look for and change the code (see docs/ir-contract.md).
    let lines: Vec<&str> = ir_text.lines().filter(|line| !is_count_mark(line)).collect();
    let functions = ir_functions(&lines);
    let live = live_functions(&functions);
    let is_live = |name: &str| live.as_ref().map_or(true, |set| set.contains(name));
    let live_func_names: HashSet<&str> = functions
        .iter()
        .filter(|f| is_live(f.name))
        .map(|f| f.name)
        .collect();
    let (live_globals, mut live_strings) =
        collect_live_globals_and_strings(&functions, live.as_ref());

    let mut declared_funcs: HashMap<String, FuncId> = HashMap::new();
    let mut string_data: Vec<(String, String)> = Vec::new();
    let mut ir_files: HashMap<u32, String> = HashMap::new();
    let mut func_meta: HashMap<String, (u32, u32, String)> = HashMap::new();
    // the struct names (and aliases) the IR declares: a legacy call to one is
    // its constructor, and a load of one is a zero
    let mut struct_names: HashSet<String> = HashSet::new();
    let mut global_data: HashMap<String, DataId> = HashMap::new();
    let mut str_globals: Vec<(String, String)> = Vec::new(); // (global_name, string_id)
    let mut string_global_names: HashSet<String> = HashSet::new();

    // green preemption safe-points are emitted by default. `PITH_GREEN_PREEMPT=0`
    // is the opt-out for a build that will never run green.
    let preempt_flag = if options.green_preempt {
        Some(
            codegen
                .module
                .declare_data("PITH_PREEMPT_REQUESTED", Linkage::Import, false, false)
                .map_err(|e| CompileError::ModuleError(e.to_string()))?,
        )
    } else {
        None
    };
    let sanitize = declare_sanitize_hooks(codegen, options.sanitize_hooks)?;
    let quarantine = options.quarantine;
    let fast_paths = options.fast_paths();
    let runtime_switches = if fast_paths {
        Some(
            codegen
                .module
                .declare_data("PITH_RUNTIME_SWITCHES", Linkage::Import, false, false)
                .map_err(|e| CompileError::ModuleError(e.to_string()))?,
        )
    } else {
        None
    };
    let invalid_sentinel = if fast_paths {
        Some(
            codegen
                .module
                .declare_data(
                    "PITH_INVALID_HANDLE_SENTINEL",
                    Linkage::Import,
                    false,
                    false,
                )
                .map_err(|e| CompileError::ModuleError(e.to_string()))?,
        )
    } else {
        None
    };
    let overflow_traps_data = if runtime_funcs.contains_key("pith_register_overflow_traps") {
        let table_id = codegen
            .module
            .declare_data("__pith_overflow_traps", Linkage::Local, false, false)
            .map_err(|e| CompileError::ModuleError(e.to_string()))?;
        let len_id = codegen
            .module
            .declare_data("__pith_overflow_traps_len", Linkage::Local, false, false)
            .map_err(|e| CompileError::ModuleError(e.to_string()))?;
        Some((table_id, len_id))
    } else {
        None
    };
    let symtab_desc_data = if runtime_funcs.contains_key("pith_register_symtab") {
        let desc_id = codegen
            .module
            .declare_data("__pith_symtab_desc", Linkage::Local, false, false)
            .map_err(|e| CompileError::ModuleError(e.to_string()))?;
        Some(desc_id)
    } else {
        None
    };

    // Pass 1: collect string data and declare globals & functions
    let mut in_func = false;
    for line in &lines {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.is_empty() {
            continue;
        }
        if in_func {
            if parts[0] == "endfunc" {
                in_func = false;
            }
            continue;
        }
        match parts[0] {
            "runtime_abi" => {}
            tok if tok.starts_with(';') || tok.starts_with('#') || tok.starts_with("//") => {}
            "file" if parts.len() >= 3 => {
                if let Ok(file_id) = parts[1].parse::<u32>() {
                    if file_id > 0 {
                        ir_files
                            .entry(file_id)
                            .or_insert_with(|| decode_string_literal(line));
                    }
                }
            }
            "func_meta" if parts.len() >= 5 => {
                let sym = parts[1];
                let file_id = parts[2].parse::<u32>().unwrap_or(0);
                let def_line = parts[3].parse::<u32>().unwrap_or(0);
                let display_name = decode_string_literal(line);
                func_meta
                    .entry(sym.to_string())
                    .or_insert((file_id, def_line, display_name));
            }
            "string" if parts.len() >= 3 => {
                string_data.push((parts[1].to_string(), decode_string_literal(line)));
            }
            "struct" if parts.len() >= 2 => {
                struct_names.insert(parts[1].to_string());
            }
            "global" if parts.len() >= 3 => {
                let gname = parts[1].to_string();
                let global_is_live = live_globals
                    .as_ref()
                    .map_or(true, |set| set.contains(&gname));
                if global_is_live && !global_data.contains_key(&gname) {
                    let init_kind = parts[2];
                    use cranelift_module::DataDescription;
                    // Rename global if it conflicts with a function name or existing symbol
                    let data_name = if declared_funcs.contains_key(&gname)
                        || live_func_names.contains(gname.as_str())
                        || codegen.module.get_name(&gname).is_some()
                    {
                        format!("{GLOBAL_SHADOW_PREFIX}{gname}")
                    } else {
                        gname.clone()
                    };
                    let data_id = codegen
                        .module
                        .declare_data(&data_name, Linkage::Local, true, false)
                        .map_err(|e| CompileError::ModuleError(e.to_string()))?;
                    let mut desc = DataDescription::new();
                    desc.set_align(8);
                    let init_val: i64 = if init_kind == "list"
                        || init_kind == "map"
                        || init_kind == "set"
                        || init_kind == "set_int"
                    {
                        0
                    } else if init_kind.starts_with("str:") {
                        0 // will be patched in __init_globals
                    } else {
                        parse_i64_operand(init_kind, "global initializer", line, &gname)?
                    };
                    desc.define(init_val.to_le_bytes().to_vec().into_boxed_slice());
                    codegen
                        .module
                        .define_data(data_id, &desc)
                        .map_err(|e| CompileError::ModuleError(e.to_string()))?;
                    global_data.insert(gname.clone(), data_id);
                    if init_kind.starts_with("str:") {
                        let str_id = &init_kind[4..]; // e.g., "m0s0"
                        if let Some(ref mut s_used) = live_strings {
                            s_used.insert(str_id.to_string());
                        }
                        str_globals.push((gname.clone(), str_id.to_string()));
                        string_global_names.insert(gname);
                    }
                }
            }
            "struct_alias" if parts.len() >= 3 => {
                if struct_names.contains(parts[2]) {
                    struct_names.insert(parts[1].to_string());
                }
            }
            "func" if parts.len() >= 4 => {
                const MAX_IR_PARAMS: usize = 256;
                in_func = true;
                let name = parts[1];
                if !declared_funcs.contains_key(name) && is_live(name) {
                    let nparam: usize = parts[2].parse().map_err(|_| {
                        CompileError::ModuleError(format!(
                            "IR consumer: invalid parameter count '{}' in function '{}'",
                            parts[2], name
                        ))
                    })?;
                    if nparam > MAX_IR_PARAMS {
                        return Err(CompileError::ModuleError(format!(
                            "IR consumer: parameter count {} exceeds limit {} in function '{}'",
                            nparam, MAX_IR_PARAMS, name
                        )));
                    }
                    let mut sig = codegen.module.make_signature();
                    for _ in 0..nparam {
                        sig.params.push(AbiParam::new(types::I64));
                    }
                    push_return_types(&mut sig.returns, parts.get(3).copied().unwrap_or(""));
                    let linkage = if name == "main" {
                        Linkage::Export
                    } else {
                        Linkage::Local
                    };
                    if codegen.module.get_name(name).is_some() {
                        return Err(CompileError::ModuleError(format!(
                            "function '{name}' has the name of a runtime symbol; rename it"
                        )));
                    }
                    let func_id = codegen
                        .module
                        .declare_function(name, linkage, &sig)
                        .map_err(|e| CompileError::ModuleError(e.to_string()))?;
                    declared_funcs.insert(name.to_string(), func_id);
                }
            }
            other => {
                return Err(CompileError::ModuleError(format!(
                    "IR consumer: unknown or malformed top-level directive '{other}': {line}"
                )));
            }
        }
    }

    // Declare live string literal data, deduplicating identical static `.rodata`
    // payloads across modules (literals are immutable with static magic).
    let mut string_lits: HashMap<String, DataId> = HashMap::new();
    let mut content_to_data: HashMap<&str, DataId> = HashMap::new();
    for (idx, content) in &string_data {
        if let Some(ref s_used) = live_strings {
            if !s_used.contains(idx.as_str()) {
                continue;
            }
        }
        if !string_lits.contains_key(idx) {
            if let Some(&existing_id) = content_to_data.get(content.as_str()) {
                string_lits.insert(idx.clone(), existing_id);
            } else {
                let name = format!("__irstr_{}", idx);
                let data_id = crate::declare_string_data(&mut codegen.module, &name, content)
                    .map_err(|e| CompileError::ModuleError(format!("string data: {:?}", e)))?;
                content_to_data.insert(content.as_str(), data_id);
                string_lits.insert(idx.clone(), data_id);
            }
        }
    }

    // Pass 1.5: find bit-wrapper functions (std.bits and anything shaped like
    // it) whose calls can lower to a single native instruction. This must see
    // every function before any body compiles, since callers usually precede
    // the wrappers in the stream.
    let mut bits_aliases: HashMap<String, &'static str> = HashMap::new();
    let mut buf_string_aliases: HashMap<String, i32> = HashMap::new();
    let mut buf_bytes_aliases: HashMap<String, i32> = HashMap::new();
    let mut buf_write_str_aliases: HashMap<String, i32> = HashMap::new();
    let mut bytes_slice_aliases: HashSet<String> = HashSet::new();
    let mut tcp_write_all_aliases: HashSet<String> = HashSet::new();
    let mut seen_bits_names: HashSet<&str> = HashSet::new();
    for function in &functions {
        // Match Pass 2's first-definition-wins rule if duplicate function names appear.
        if !seen_bits_names.insert(function.name) {
            continue;
        }
        if let Some(op) = detect_bits_wrapper(
            &function.params,
            &function.body,
            &declared_funcs,
            &global_data,
        ) {
            bits_aliases.insert(function.name.to_string(), op);
        } else if let Some(offset) = detect_byte_buffer_string_wrapper(
            &function.params,
            &function.body,
            &declared_funcs,
            &global_data,
        ) {
            buf_string_aliases.insert(function.name.to_string(), offset);
        } else if let Some(offset) = detect_byte_buffer_bytes_wrapper(
            &function.params,
            &function.body,
            &declared_funcs,
            &global_data,
        ) {
            buf_bytes_aliases.insert(function.name.to_string(), offset);
        } else if let Some(offset) = detect_byte_buffer_write_string_wrapper(
            &function.params,
            &function.body,
            &declared_funcs,
            &global_data,
        ) {
            buf_write_str_aliases.insert(function.name.to_string(), offset);
        } else if detect_bytes_slice_wrapper(
            &function.params,
            &function.body,
            &declared_funcs,
            &global_data,
        ) {
            bytes_slice_aliases.insert(function.name.to_string());
        } else if detect_tcp_write_all_bytes_wrapper(
            function.name,
            &function.params,
            &function.body,
            &declared_funcs,
            &global_data,
        ) {
            tcp_write_all_aliases.insert(function.name.to_string());
        }
    }
    let closure_opt_ctx = if options.inline_small_fns && fast_paths {
        build_closure_opt_ctx(
            &functions,
            &declared_funcs,
            &global_data,
            &struct_names,
            &string_global_names,
        )
    } else {
        ClosureOptCtx::empty()
    };

    let module_ctx = ModuleCtx {
        runtime_funcs,
        declared_funcs: &declared_funcs,
        string_lits: &string_lits,
        struct_names: &struct_names,
        global_data: &global_data,
        str_globals: &str_globals,
        string_global_names: &string_global_names,
        preempt_flag,
        runtime_switches,
        invalid_sentinel,
        overflow_traps_data,
        symtab_desc_data,
        sanitize,
        quarantine,
        fast_paths,
        bits_aliases: &bits_aliases,
    };

    let (live_files, ir_to_dense_file) =
        build_dense_file_table(&func_meta, &declared_funcs, &ir_files);

    // Pass 2: compile live function bodies (first definition wins for duplicates)
    let mut compiled_funcs: HashSet<&str> = HashSet::with_capacity(declared_funcs.len());
    let mut built: Vec<BuiltFunc> = Vec::with_capacity(declared_funcs.len());
    for function in &functions {
        let Some(&func_id) = declared_funcs.get(function.name) else {
            continue;
        };
        if !compiled_funcs.insert(function.name) {
            continue;
        }
        if let Some(declared_nparam) = function.declared_nparam {
            if function.params.len() != declared_nparam {
                return Err(CompileError::ModuleError(format!(
                    "IR consumer: function '{}' declares {} parameters, but has {} param directives",
                    function.name,
                    declared_nparam,
                    function.params.len()
                )));
            }
        }
        let param_names = &function.params;
        let param_kinds = &function.param_kinds;
        let filtered_body: Option<Vec<&str>> = match &live {
            Some(live_set) if function.name.contains(CC_REGISTER_TRACERS) => {
                Some(filter_tracer_reg_body(&function.body, live_set))
            }
            _ => None,
        };
        let initial_body: &[&str] = filtered_body.as_deref().unwrap_or(&function.body);

        // Pre-lowering fusion order MUST stay:
        // optimize_closures -> fuse_concat_chains -> fuse_self_appends -> fuse_int_parts.
        let mut owned_body: Option<Vec<String>> = optimize_closures(
            initial_body,
            function.name,
            param_names,
            &function.param_kinds,
            &closure_opt_ctx,
            &declared_funcs,
            &global_data,
            &struct_names,
            &string_global_names,
        );
        apply_text_pass(&mut owned_body, initial_body, |lines| {
            fuse_concat_chains(lines, param_names, &declared_funcs, &global_data)
        });
        apply_text_pass(&mut owned_body, initial_body, |lines| {
            fuse_self_appends(lines, &global_data)
        });
        apply_text_pass(&mut owned_body, initial_body, |lines| {
            fuse_int_parts(lines, param_names, &declared_funcs, &global_data)
        });
        apply_text_pass(&mut owned_body, initial_body, |lines| {
            fuse_map_key_lookups(
                lines,
                param_names,
                &declared_funcs,
                &global_data,
                &buf_string_aliases,
                &bytes_slice_aliases,
            )
        });
        apply_text_pass(&mut owned_body, initial_body, |lines| {
            fuse_buffer_io(
                lines,
                param_names,
                &declared_funcs,
                &global_data,
                &buf_write_str_aliases,
                &buf_bytes_aliases,
                &tcp_write_all_aliases,
            )
        });

        let owned_refs: Vec<&str>;
        let final_body: &[&str] = match &owned_body {
            Some(lines) => {
                owned_refs = lines.iter().map(String::as_str).collect();
                &owned_refs
            }
            None => initial_body,
        };
        let (dense_file_id, def_line, display_name) = match func_meta.get(function.name) {
            Some((ir_fid, ln, disp)) => (
                ir_to_dense_file.get(ir_fid).copied().unwrap_or(0),
                *ln,
                if disp.is_empty() {
                    function.name.to_string()
                } else {
                    disp.clone()
                },
            ),
            None => (0, 0, function.name.to_string()),
        };
        let func = compile_ir_function_with_loc(
            codegen,
            &module_ctx,
            function.name,
            function.retkind,
            param_names,
            param_kinds,
            final_body,
            dense_file_id,
            def_line,
        )?;
        let def_loc = pith_runtime::backtrace::pack_loc(dense_file_id, def_line);
        built.push(BuiltFunc {
            func_id,
            func_name: function.name.to_string(),
            display_name,
            def_loc,
            func,
        });
    }

    let resolve_ids = |names: &[&str]| -> Vec<u32> {
        names
            .iter()
            .filter_map(|name| runtime_funcs.get(*name))
            .map(|id| id.as_u32())
            .collect()
    };
    let keep_calls = resolve_ids(LOOP_KEEP_CALLS);
    let alloc_list = resolve_ids(LOOP_ALLOC_LIST_CALLS);
    let alloc_bytes = resolve_ids(LOOP_ALLOC_BYTES_CALLS);
    let alloc_cstring = resolve_ids(LOOP_ALLOC_CSTRING_CALLS);
    let retain_list = resolve_ids(LOOP_RETAIN_LIST_CALLS);
    let retain_bytes = resolve_ids(LOOP_RETAIN_BYTES_CALLS);
    let retain_cstring = resolve_ids(LOOP_RETAIN_CSTRING_CALLS);
    let release_list = resolve_ids(LOOP_RELEASE_LIST_CALLS);
    let release_bytes = resolve_ids(LOOP_RELEASE_BYTES_CALLS);
    let release_cstring = resolve_ids(LOOP_RELEASE_CSTRING_CALLS);
    let release_other = resolve_ids(LOOP_RELEASE_OTHER_CALLS);
    let preserve_live = resolve_ids(LOOP_PRESERVE_LIVE_CALLS);
    let hoist_calls = HoistCallSets {
        keep_calls: &keep_calls,
        extra_keep_calls: None,
        alloc_list: &alloc_list,
        alloc_bytes: &alloc_bytes,
        alloc_cstring: &alloc_cstring,
        retain_list: &retain_list,
        retain_bytes: &retain_bytes,
        retain_cstring: &retain_cstring,
        release_list: &release_list,
        release_bytes: &release_bytes,
        release_cstring: &release_cstring,
        release_other: &release_other,
        preserve_live: &preserve_live,
    };
    let compiled_meta =
        define_with_inlining(codegen, built, &hoist_calls, options.inline_small_fns)?;
    if let Some((table_id, len_id)) = overflow_traps_data {
        emit_overflow_trap_table(codegen, table_id, len_id, &compiled_meta.overflow_traps)?;
    }
    if let Some(desc_id) = symtab_desc_data {
        emit_symtab_data(codegen, desc_id, &compiled_meta.syms, &live_files)?;
    }
    Ok(declared_funcs)
}

fn apply_text_pass(
    owned: &mut Option<Vec<String>>,
    initial: &[&str],
    pass: impl FnOnce(&[&str]) -> Option<Vec<String>>,
) {
    let next = match owned.as_ref() {
        Some(lines) => {
            let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
            pass(&refs)
        }
        None => pass(initial),
    };
    if let Some(lines) = next {
        *owned = Some(lines);
    }
}

/// The start of `main`: `pith_runtime_start`, which arms the stack overflow
/// report, then the static string globals (so any global initializer sees a
/// valid pointer and any `mut` write survives), then any module tracer
/// registration or `__init_globals*` not already invoked explicitly by `main`.
pub(super) fn emit_main_prologue(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, cranelift::codegen::ir::GlobalValue>,
    ctx: &ModuleCtx<'_>,
    tokenized: &[Vec<&str>],
) {
    if let Some(&start_id) = ctx.runtime_funcs.get("pith_runtime_start") {
        let start_ref = codegen
            .module
            .declare_func_in_func(start_id, builder.func);
        builder.ins().call(start_ref, &[]);
    }
    if let (Some((table_id, len_id)), Some(&reg_id)) = (
        ctx.overflow_traps_data,
        ctx.runtime_funcs.get("pith_register_overflow_traps"),
    ) {
        let table_gv = cached_data_gv(codegen, builder, data_gv_cache, table_id);
        let table_addr = builder.ins().global_value(types::I64, table_gv);
        let len_gv = cached_data_gv(codegen, builder, data_gv_cache, len_id);
        let len_addr = builder.ins().global_value(types::I64, len_gv);
        let count = builder.ins().load(types::I64, MemFlags::trusted(), len_addr, 0);
        let reg_ref = codegen.module.declare_func_in_func(reg_id, builder.func);
        builder.ins().call(reg_ref, &[table_addr, count]);
    }
    if let (Some(desc_id), Some(&reg_id)) = (
        ctx.symtab_desc_data,
        ctx.runtime_funcs.get("pith_register_symtab"),
    ) {
        let desc_gv = cached_data_gv(codegen, builder, data_gv_cache, desc_id);
        let desc_addr = builder.ins().global_value(types::I64, desc_gv);
        let reg_ref = codegen.module.declare_func_in_func(reg_id, builder.func);
        builder.ins().call(reg_ref, &[desc_addr]);
    }
    // Initialize static str: globals FIRST so any global initializer reading
    // them sees a valid pointer and any `mut` string global keeps writes made
    // during `__init_globals`.
    for (gname, str_id) in ctx.str_globals {
        if let (Some(&g_data_id), Some(&s_data_id)) =
            (ctx.global_data.get(gname), ctx.string_lits.get(str_id))
        {
            let s_addr = string_lit_addr(codegen, builder, data_gv_cache, s_data_id);
            let g_gv = cached_data_gv(codegen, builder, data_gv_cache, g_data_id);
            let g_addr = builder.ins().global_value(types::I64, g_gv);
            builder.ins().store(MemFlags::new(), s_addr, g_addr, 0);
        }
    }
    let body_callees: HashSet<&str> = tokenized
        .iter()
        .filter(|parts| parts.first() == Some(&"call"))
        .filter_map(|parts| parts.get(2).copied())
        .collect();
    emit_matching_startup_calls(codegen, builder, ctx.declared_funcs, &body_callees, |n| {
        n.contains(CC_REGISTER_TRACERS)
    });
    emit_matching_startup_calls(codegen, builder, ctx.declared_funcs, &body_callees, |n| {
        n.starts_with(INIT_GLOBALS_PREFIX)
    });
    if !body_callees.contains(INIT_GLOBALS) {
        if let Some(&init_id) = ctx.declared_funcs.get(INIT_GLOBALS) {
            emit_zero_arg_startup_call(codegen, builder, init_id);
        }
    }
}

fn emit_zero_arg_startup_call(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    fid: FuncId,
) {
    if !codegen
        .module
        .declarations()
        .get_function_decl(fid)
        .signature
        .params
        .is_empty()
    {
        return;
    }
    let fref = codegen.module.declare_func_in_func(fid, builder.func);
    builder.ins().call(fref, &[]);
}

fn emit_matching_startup_calls(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    declared_funcs: &HashMap<String, FuncId>,
    body_callees: &HashSet<&str>,
    pred: impl Fn(&str) -> bool,
) {
    let mut matching: Vec<(&str, FuncId)> = declared_funcs
        .iter()
        .filter(|(name, _)| pred(name.as_str()) && !body_callees.contains(name.as_str()))
        .map(|(name, &id)| (name.as_str(), id))
        .collect();
    matching.sort_by_key(|(name, _)| (name.len(), *name));
    for (_, fid) in matching {
        emit_zero_arg_startup_call(codegen, builder, fid);
    }
}
