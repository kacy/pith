//! Module-level IR compilation driver: Pass 1/1.5/2 orchestration, `main`
//! startup prologue, post-lowering small-function inlining, loop header
//! hoisting, and verifier error formatting.

use super::arith::OVERFLOW_TRAP_CODE;
use super::dce::{collect_live_globals_and_strings, filter_tracer_reg_body, live_functions};
use super::fast_paths::string_lit_addr;
use super::instrumentation::declare_sanitize_hooks;
use super::ir::{
    decode_string_literal, ir_functions, is_count_mark, parse_i64_operand, push_return_types,
};
use super::lower::{compile_ir_function_with_loc, ModuleCtx};
use super::passes::scans::detect_bits_wrapper;
use super::passes::string_fusion::{fuse_concat_chains, fuse_int_parts, fuse_self_appends};
use super::post_passes::{loop_hoist, stack_slot_elim};
use crate::ir_symbols::{
    CC_REGISTER_TRACERS, GLOBAL_SHADOW_PREFIX, INIT_GLOBALS, INIT_GLOBALS_PREFIX,
};
use crate::options::{CompileOptions, CountCheckMode};
use crate::{CodeGen, CompileError};
use cranelift::codegen::ir::{
    ExternalName, FuncRef, Function, GlobalValue, GlobalValueData, TrapCode, UserExternalName,
};
use cranelift::prelude::*;
use cranelift_module::{DataDescription, DataId, FuncId, Linkage, Module};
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
                    // Rename global if it conflicts with a function name
                    let data_name = if declared_funcs.contains_key(&gname) {
                        format!("{GLOBAL_SHADOW_PREFIX}{gname}")
                    } else {
                        gname.clone()
                    };
                    let data_id = codegen
                        .module
                        .declare_data(&data_name, Linkage::Local, true, false)
                        .map_err(|e| CompileError::ModuleError(e.to_string()))?;
                    let mut desc = DataDescription::new();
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
    for function in &functions {
        if let Some(op) = detect_bits_wrapper(
            &function.params,
            &function.body,
            &declared_funcs,
            &global_data,
        ) {
            bits_aliases.entry(function.name.to_string()).or_insert(op);
        }
    }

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

    // Remap only file IDs referenced by live functions into a dense 1-based table.
    let mut live_ir_file_ids: Vec<u32> = func_meta
        .iter()
        .filter(|(sym, _)| declared_funcs.contains_key(sym.as_str()))
        .map(|(_, (fid, _, _))| *fid)
        .filter(|&fid| fid > 0 && ir_files.contains_key(&fid))
        .collect();
    live_ir_file_ids.sort_unstable();
    live_ir_file_ids.dedup();
    let mut live_files: Vec<String> = Vec::with_capacity(live_ir_file_ids.len());
    let mut ir_to_dense_file: HashMap<u32, u32> = HashMap::with_capacity(live_ir_file_ids.len());
    for ir_fid in live_ir_file_ids {
        if let Some(path) = ir_files.get(&ir_fid) {
            if let Ok(dense) = u32::try_from(live_files.len() + 1) {
                live_files.push(path.clone());
                ir_to_dense_file.insert(ir_fid, dense);
            }
        }
    }

    // Pass 2: compile function bodies (first definition wins for duplicates)
    let mut compiled_funcs: HashSet<String> = HashSet::new();
    let mut built: Vec<BuiltFunc> = Vec::new();
    for function in &functions {
        let func_name = function.name.to_string();
        let func_retkind = function.retkind.to_string();
        let param_names = &function.params;
        let param_kinds = &function.param_kinds;
        let body_lines: Vec<&str> = match &live {
            Some(live_set) if func_name.contains(CC_REGISTER_TRACERS) => {
                filter_tracer_reg_body(&function.body, live_set)
            }
            _ => function.body.clone(),
        };

        // Compile this function (skip if already compiled from an earlier module)
        if compiled_funcs.contains(&func_name) {
            continue;
        }
        compiled_funcs.insert(func_name.clone());
        // Pre-lowering fusion order MUST stay:
        // fuse_concat_chains -> fuse_self_appends -> fuse_int_parts.
        let fused = fuse_concat_chains(&body_lines, param_names, &declared_funcs, &global_data);
        let body_lines: Vec<&str> = match &fused {
            Some(lines) => lines.iter().map(String::as_str).collect(),
            None => body_lines,
        };
        let appended = fuse_self_appends(&body_lines, &global_data);
        let body_lines: Vec<&str> = match &appended {
            Some(lines) => lines.iter().map(String::as_str).collect(),
            None => body_lines,
        };
        let with_ints = fuse_int_parts(&body_lines, param_names, &declared_funcs, &global_data);
        let body_lines: Vec<&str> = match &with_ints {
            Some(lines) => lines.iter().map(String::as_str).collect(),
            None => body_lines,
        };
        if let Some(&func_id) = declared_funcs.get(&func_name) {
            let (dense_file_id, def_line, display_name) = match func_meta.get(&func_name) {
                Some((ir_fid, ln, disp)) => (
                    ir_to_dense_file.get(ir_fid).copied().unwrap_or(0),
                    *ln,
                    if disp.is_empty() {
                        func_name.clone()
                    } else {
                        disp.clone()
                    },
                ),
                None => (0, 0, func_name.clone()),
            };
            let func = compile_ir_function_with_loc(
                codegen,
                &module_ctx,
                &func_name,
                &func_retkind,
                param_names,
                param_kinds,
                &body_lines,
                dense_file_id,
                def_line,
            )?;
            let def_loc = pith_runtime::backtrace::pack_loc(dense_file_id, def_line);
            built.push(BuiltFunc {
                func_id,
                func_name,
                display_name,
                def_loc,
                func,
            });
        }
    }

    let keep_calls: Vec<u32> = LOOP_KEEP_CALLS
        .iter()
        .filter_map(|name| runtime_funcs.get(*name))
        .map(|id| id.as_u32())
        .collect();
    let compiled_meta =
        define_with_inlining(codegen, built, &keep_calls, options.inline_small_fns)?;
    let overflow_traps = compiled_meta.overflow_traps;
    if let Some((table_id, len_id)) = overflow_traps_data {
        let mut table_desc = DataDescription::new();
        table_desc.set_align(8);
        if overflow_traps.is_empty() {
            table_desc.define_zeroinit(16);
        } else {
            let mut buf = vec![0u8; overflow_traps.len() * 16];
            for (i, &(_, offset)) in overflow_traps.iter().enumerate() {
                buf[i * 16 + 8..i * 16 + 16].copy_from_slice(&(offset as u64).to_le_bytes());
            }
            table_desc.define(buf.into_boxed_slice());
            for (i, &(func_id, _)) in overflow_traps.iter().enumerate() {
                let fref = codegen.module.declare_func_in_data(func_id, &mut table_desc);
                table_desc.write_function_addr((i * 16) as u32, fref);
            }
        }
        codegen
            .module
            .define_data(table_id, &table_desc)
            .map_err(|e| CompileError::ModuleError(format!("overflow trap table: {e}")))?;

        let mut len_desc = DataDescription::new();
        len_desc.set_align(8);
        len_desc.define((overflow_traps.len() as u64).to_le_bytes().to_vec().into_boxed_slice());
        codegen
            .module
            .define_data(len_id, &len_desc)
            .map_err(|e| CompileError::ModuleError(format!("overflow trap len: {e}")))?;
    }
    if let Some(desc_id) = symtab_desc_data {
        emit_symtab_data(codegen, desc_id, &compiled_meta.syms, &live_files)?;
    }
    Ok(declared_funcs)
}

fn intern_str<'a>(
    strtab: &mut Vec<u8>,
    str_dedup: &mut HashMap<&'a str, (u32, u32)>,
    s: &'a str,
) -> (u32, u32) {
    if s.is_empty() {
        return (0, 0);
    }
    if let Some(&existing) = str_dedup.get(s) {
        return existing;
    }
    let off = strtab.len();
    let len = s.len();
    if let (Ok(off32), Ok(len32)) = (u32::try_from(off), u32::try_from(len)) {
        strtab.extend_from_slice(s.as_bytes());
        str_dedup.insert(s, (off32, len32));
        (off32, len32)
    } else {
        (0, 0)
    }
}

/// Emit `__pith_strtab`, `__pith_filetab`, `__pith_linetab`, `__pith_symtab`,
/// and the root `__pith_symtab_desc` descriptor matching
/// `pith_runtime::backtrace::{SymEntry, LineEntry, FileEntry, SymtabDesc}`.
fn emit_symtab_data(
    codegen: &mut CodeGen,
    desc_id: DataId,
    syms: &[CompiledSym],
    files: &[String],
) -> Result<(), CompileError> {
    let mut strtab: Vec<u8> = Vec::new();
    let mut str_dedup: HashMap<&str, (u32, u32)> = HashMap::new();

    // File table: FileEntry { path_off: u32, path_len: u32 }
    let mut file_buf: Vec<u8> = Vec::with_capacity(files.len() * 8);
    for path in files {
        let (off, len) = intern_str(&mut strtab, &mut str_dedup, path.as_str());
        file_buf.extend_from_slice(&off.to_le_bytes());
        file_buf.extend_from_slice(&len.to_le_bytes());
    }

    // Line table + Symbol table
    // SymEntry { func_addr: usize, code_len: u32, name_off: u32, name_len: u32,
    //            def_loc: u32, line_start: u32, line_count: u32 } (32 bytes)
    // LineEntry { pc_offset: u32, packed_loc: u32 } (8 bytes)
    let mut line_buf: Vec<u8> = Vec::new();
    let mut line_total: usize = 0;
    let mut sym_buf: Vec<u8> = vec![0u8; syms.len() * 32];
    for (i, sym) in syms.iter().enumerate() {
        let (name_off, name_len) = intern_str(&mut strtab, &mut str_dedup, sym.display_name.as_str());
        let (line_start, line_count) = if sym.lines.is_empty() {
            (0u32, 0u32)
        } else if let (Ok(start32), Ok(count32)) =
            (u32::try_from(line_total), u32::try_from(sym.lines.len()))
        {
            for &(pc_off, packed_loc) in &sym.lines {
                line_buf.extend_from_slice(&pc_off.to_le_bytes());
                line_buf.extend_from_slice(&packed_loc.to_le_bytes());
            }
            line_total += sym.lines.len();
            (start32, count32)
        } else {
            (0u32, 0u32)
        };
        let base = i * 32;
        sym_buf[base + 8..base + 12].copy_from_slice(&sym.code_len.to_le_bytes());
        sym_buf[base + 12..base + 16].copy_from_slice(&name_off.to_le_bytes());
        sym_buf[base + 16..base + 20].copy_from_slice(&name_len.to_le_bytes());
        sym_buf[base + 20..base + 24].copy_from_slice(&sym.def_loc.to_le_bytes());
        sym_buf[base + 24..base + 28].copy_from_slice(&line_start.to_le_bytes());
        sym_buf[base + 28..base + 32].copy_from_slice(&line_count.to_le_bytes());
    }

    let syms_data_id = if !syms.is_empty() {
        let id = codegen
            .module
            .declare_data("__pith_symtab", Linkage::Local, false, false)
            .map_err(|e| CompileError::ModuleError(format!("symtab declare: {e}")))?;
        let mut dd = DataDescription::new();
        dd.set_align(8);
        dd.define(sym_buf.into_boxed_slice());
        for (i, sym) in syms.iter().enumerate() {
            let fref = codegen.module.declare_func_in_data(sym.func_id, &mut dd);
            dd.write_function_addr((i * 32) as u32, fref);
        }
        codegen
            .module
            .define_data(id, &dd)
            .map_err(|e| CompileError::ModuleError(format!("symtab define: {e}")))?;
        Some(id)
    } else {
        None
    };

    let lines_data_id = if line_total > 0 {
        let id = codegen
            .module
            .declare_data("__pith_linetab", Linkage::Local, false, false)
            .map_err(|e| CompileError::ModuleError(format!("linetab declare: {e}")))?;
        let mut dd = DataDescription::new();
        dd.set_align(4);
        dd.define(line_buf.into_boxed_slice());
        codegen
            .module
            .define_data(id, &dd)
            .map_err(|e| CompileError::ModuleError(format!("linetab define: {e}")))?;
        Some(id)
    } else {
        None
    };

    let files_data_id = if !files.is_empty() {
        let id = codegen
            .module
            .declare_data("__pith_filetab", Linkage::Local, false, false)
            .map_err(|e| CompileError::ModuleError(format!("filetab declare: {e}")))?;
        let mut dd = DataDescription::new();
        dd.set_align(4);
        dd.define(file_buf.into_boxed_slice());
        codegen
            .module
            .define_data(id, &dd)
            .map_err(|e| CompileError::ModuleError(format!("filetab define: {e}")))?;
        Some(id)
    } else {
        None
    };

    let strs_len = strtab.len();
    let strs_data_id = if strs_len > 0 {
        let id = codegen
            .module
            .declare_data("__pith_strtab", Linkage::Local, false, false)
            .map_err(|e| CompileError::ModuleError(format!("strtab declare: {e}")))?;
        let mut dd = DataDescription::new();
        dd.set_align(1);
        dd.define(strtab.into_boxed_slice());
        codegen
            .module
            .define_data(id, &dd)
            .map_err(|e| CompileError::ModuleError(format!("strtab define: {e}")))?;
        Some(id)
    } else {
        None
    };

    // SymtabDesc (8 * 8 = 64 bytes, align 8)
    let mut desc_buf = vec![0u8; 64];
    desc_buf[8..16].copy_from_slice(&(syms.len() as u64).to_le_bytes());
    desc_buf[24..32].copy_from_slice(&(line_total as u64).to_le_bytes());
    desc_buf[40..48].copy_from_slice(&(files.len() as u64).to_le_bytes());
    desc_buf[56..64].copy_from_slice(&(strs_len as u64).to_le_bytes());
    let mut desc_dd = DataDescription::new();
    desc_dd.set_align(8);
    desc_dd.define(desc_buf.into_boxed_slice());
    if let Some(id) = syms_data_id {
        let gv = codegen.module.declare_data_in_data(id, &mut desc_dd);
        desc_dd.write_data_addr(0, gv, 0);
    }
    if let Some(id) = lines_data_id {
        let gv = codegen.module.declare_data_in_data(id, &mut desc_dd);
        desc_dd.write_data_addr(16, gv, 0);
    }
    if let Some(id) = files_data_id {
        let gv = codegen.module.declare_data_in_data(id, &mut desc_dd);
        desc_dd.write_data_addr(32, gv, 0);
    }
    if let Some(id) = strs_data_id {
        let gv = codegen.module.declare_data_in_data(id, &mut desc_dd);
        desc_dd.write_data_addr(48, gv, 0);
    }
    codegen
        .module
        .define_data(desc_id, &desc_dd)
        .map_err(|e| CompileError::ModuleError(format!("symtab desc define: {e}")))?;
    Ok(())
}

/// The start of `main`: `pith_runtime_start`, which arms the stack overflow
/// report, then the static string globals (so any global initializer sees a
/// valid pointer and any `mut` write survives), then any module tracer
/// registration or `__init_globals*` not already invoked explicitly by `main`.
pub(super) fn emit_main_prologue(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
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
        let table_gv = codegen
            .module
            .declare_data_in_func(table_id, builder.func);
        let table_addr = builder.ins().global_value(types::I64, table_gv);
        let len_gv = codegen.module.declare_data_in_func(len_id, builder.func);
        let len_addr = builder.ins().global_value(types::I64, len_gv);
        let count = builder.ins().load(types::I64, MemFlags::trusted(), len_addr, 0);
        let reg_ref = codegen.module.declare_func_in_func(reg_id, builder.func);
        builder.ins().call(reg_ref, &[table_addr, count]);
    }
    if let (Some(desc_id), Some(&reg_id)) = (
        ctx.symtab_desc_data,
        ctx.runtime_funcs.get("pith_register_symtab"),
    ) {
        let desc_gv = codegen.module.declare_data_in_func(desc_id, builder.func);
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
            let s_addr = string_lit_addr(codegen, builder, s_data_id);
            let g_gv = codegen
                .module
                .declare_data_in_func(g_data_id, builder.func);
            let g_addr = builder.ins().global_value(types::I64, g_gv);
            builder.ins().store(MemFlags::new(), s_addr, g_addr, 0);
        }
    }
    let body_callees: HashSet<&str> = tokenized
        .iter()
        .filter(|parts| parts.first() == Some(&"call"))
        .filter_map(|parts| parts.get(2).copied())
        .collect();
    let mut tracer_regs: Vec<(&str, FuncId)> = ctx
        .declared_funcs
        .iter()
        .filter(|(name, _)| {
            name.contains(CC_REGISTER_TRACERS) && !body_callees.contains(name.as_str())
        })
        .map(|(name, &id)| (name.as_str(), id))
        .collect();
    tracer_regs.sort_by_key(|(name, _)| (name.len(), *name));
    for (_, fid) in tracer_regs {
        let fref = codegen.module.declare_func_in_func(fid, builder.func);
        builder.ins().call(fref, &[]);
    }
    let mut init_funcs: Vec<(&str, FuncId)> = ctx
        .declared_funcs
        .iter()
        .filter(|(name, _)| {
            name.starts_with(INIT_GLOBALS_PREFIX) && !body_callees.contains(name.as_str())
        })
        .map(|(name, &id)| (name.as_str(), id))
        .collect();
    init_funcs.sort_by_key(|(name, _)| (name.len(), *name));
    for (_, fid) in init_funcs {
        let fref = codegen.module.declare_func_in_func(fid, builder.func);
        builder.ins().call(fref, &[]);
    }
    if !body_callees.contains(INIT_GLOBALS) {
        if let Some(&init_id) = ctx.declared_funcs.get(INIT_GLOBALS) {
            let init_ref = codegen.module.declare_func_in_func(init_id, builder.func);
            builder.ins().call(init_ref, &[]);
        }
    }
}

/// Callees with more instructions than this keep their call.
/// Sized to keep one-line std wrappers around magic-checked fast paths
/// (such as `std.bytes.read_word`) eligible for inlining.
const INLINE_MAX_INSTS: usize = 36;

/// Runtime functions a loop may call and still have its list header reads hoisted.
pub(crate) const LOOP_KEEP_CALLS: &[&str] = &[
    "pith_green_maybe_yield",
    "pith_list_get_value_strict",
    "pith_list_len",
    "pith_list_set_scalar",
    "pith_list_set_scalar_strict",
    "pith_list_set_scalar_checked",
    "bytes_read_word",
    "bytes_get_strict",
    "bytes_len",
    "pith_bytes_data_ptr",
    "byte_at",
    "string_len",
    "pith_cstring_eq",
    "pith_cstring_compare",
    "pith_cstring_lt",
    "pith_cstring_gt",
    "pith_cstring_lte",
    "pith_cstring_gte",
];

struct BuiltFunc {
    func_id: FuncId,
    func_name: String,
    display_name: String,
    def_loc: u32,
    func: Function,
}

struct CompiledSym {
    func_id: FuncId,
    display_name: String,
    code_len: u32,
    def_loc: u32,
    lines: Vec<(u32, u32)>,
}

struct CompiledMetadata {
    overflow_traps: Vec<(FuncId, u32)>,
    syms: Vec<CompiledSym>,
}

/// Define every built function, first inlining the small functions it calls,
/// then hoisting loop-invariant list header reads. Returns overflow trap sites
/// and per-function symbol/line metadata collected from Cranelift's output.
fn define_with_inlining(
    codegen: &mut CodeGen,
    built: Vec<BuiltFunc>,
    keep_calls: &[u32],
    enabled: bool,
) -> Result<CompiledMetadata, CompileError> {
    let mut bodies: HashMap<FuncId, (Function, Vec<Option<UserExternalName>>)> = HashMap::new();
    if enabled {
        for item in &built {
            if is_inline_candidate(&item.func_name, &item.func) {
                let mut ctx = codegen.module.make_context();
                ctx.func = item.func.clone();
                if ctx.legalize(codegen.module.isa()).is_ok() {
                    let gv_names: Vec<Option<UserExternalName>> = ctx
                        .func
                        .global_values
                        .values()
                        .map(|gv| match gv {
                            GlobalValueData::Symbol {
                                name: ExternalName::User(uref),
                                ..
                            } => Some(ctx.func.params.user_named_funcs()[*uref].clone()),
                            _ => None,
                        })
                        .collect();
                    bodies.insert(item.func_id, (ctx.func, gv_names));
                }
            }
        }
    }
    let overflow_code = TrapCode::unwrap_user(OVERFLOW_TRAP_CODE);
    let mut overflow_traps: Vec<(FuncId, u32)> = Vec::new();
    let mut syms: Vec<CompiledSym> = Vec::with_capacity(built.len());
    for BuiltFunc {
        func_id,
        func_name,
        display_name,
        def_loc,
        func,
    } in built
    {
        let mut ctx = codegen.module.make_context();
        ctx.func = func;
        if enabled && !bodies.is_empty() && calls_any_inline_candidate(&ctx.func, func_id, &bodies)
        {
            let gv_len_before = ctx.func.global_values.len();
            let mut inlined_gvs: Vec<Option<UserExternalName>> = Vec::new();
            let mut inlined_locs: Vec<(usize, cranelift::codegen::ir::RelSourceLoc)> = Vec::new();
            let inliner = SmallFnInliner {
                caller: func_id,
                bodies: &bodies,
                inlined_gvs: &mut inlined_gvs,
                inlined_locs: &mut inlined_locs,
            };
            ctx.inline(inliner).map_err(|e| {
                CompileError::ModuleError(format!("IR consumer: inlining into {func_name}: {e}"))
            })?;
            // Cranelift's inliner leaves `srclocs` at default on cloned callee
            // instructions; attribute each inlined range to its call site's
            // source location so caller frames report the exact call line.
            if !inlined_locs.is_empty() {
                let total_insts = ctx.func.dfg.num_insts();
                for (idx, &(start, call_loc)) in inlined_locs.iter().enumerate() {
                    if call_loc.is_default() {
                        continue;
                    }
                    let end = inlined_locs
                        .get(idx + 1)
                        .map_or(total_insts, |&(next_start, _)| next_start)
                        .min(total_insts);
                    for raw in start..end {
                        let inst = cranelift::codegen::ir::Inst::from_u32(raw as u32);
                        if ctx.func.srclocs[inst].is_default() {
                            ctx.func.srclocs[inst] = call_loc;
                        }
                    }
                }
            }
            // Cranelift's inliner clones `GlobalValueData::Symbol` verbatim
            // without remapping `ExternalName::User` into the caller's user
            // name table; fix up every newly appended symbol global in order.
            if !inlined_gvs.is_empty() {
                let added = ctx.func.global_values.len().saturating_sub(gv_len_before);
                if added != inlined_gvs.len() {
                    return Err(CompileError::ModuleError(format!(
                        "IR consumer: inlined global value count mismatch in {func_name} ({added} != {})",
                        inlined_gvs.len()
                    )));
                }
                for (offset, maybe_uname) in inlined_gvs.into_iter().enumerate() {
                    if let Some(uname) = maybe_uname {
                        let gv = GlobalValue::from_u32((gv_len_before + offset) as u32);
                        let caller_ref = ctx.func.declare_imported_user_function(uname);
                        if let GlobalValueData::Symbol { name, .. } =
                            &mut ctx.func.global_values[gv]
                        {
                            *name = ExternalName::User(caller_ref);
                        }
                    }
                }
            }
        }
        // after inlining, eliminate dead header/env stores on non-escaping
        // stack closures/tuples and hoist loop-invariant list header reads
        stack_slot_elim::elim_dead_stack_slots(&mut ctx.func);
        loop_hoist::hoist_list_headers(&mut ctx.func, keep_calls);
        define_built_function(codegen, func_id, &func_name, &mut ctx)?;
        if let Some(code) = ctx.compiled_code() {
            for trap in code.buffer.traps() {
                if trap.code == overflow_code {
                    overflow_traps.push((func_id, trap.offset));
                }
            }
            let code_len = code.buffer.total_size();
            let mut func_lines: Vec<(u32, u32)> = Vec::new();
            for sl in code.buffer.get_srclocs_sorted() {
                if sl.loc.is_default() {
                    continue;
                }
                let packed = sl.loc.bits();
                if packed == 0 {
                    continue;
                }
                if func_lines.last().is_some_and(|&(_, prev)| prev == packed) {
                    continue;
                }
                if func_lines
                    .last()
                    .is_some_and(|&(prev_off, _)| prev_off == sl.start)
                {
                    if let Some(last) = func_lines.last_mut() {
                        last.1 = packed;
                    }
                    continue;
                }
                func_lines.push((sl.start, packed));
            }
            let is_synthetic_thunk = func_name.starts_with("__fnval_")
                || func_name.contains("___fnval_")
                || func_name.starts_with("__iface_")
                || func_name.contains("___iface_");
            if !is_synthetic_thunk {
                syms.push(CompiledSym {
                    func_id,
                    display_name,
                    code_len,
                    def_loc,
                    lines: func_lines,
                });
            }
        }
    }
    Ok(CompiledMetadata {
        overflow_traps,
        syms,
    })
}

/// Fast check before invoking Cranelift's inliner: skip functions that declare
/// no external references to any inlineable candidate body.
fn calls_any_inline_candidate(
    func: &Function,
    caller: FuncId,
    bodies: &HashMap<FuncId, (Function, Vec<Option<UserExternalName>>)>,
) -> bool {
    for ext in func.dfg.ext_funcs.values() {
        let ExternalName::User(name_ref) = ext.name else {
            continue;
        };
        let name = &func.params.user_named_funcs()[name_ref];
        if name.namespace != 0 {
            continue;
        }
        let id = FuncId::from_u32(name.index);
        if id != caller && bodies.contains_key(&id) {
            return true;
        }
    }
    false
}

/// Whether calls to this function may be inlined: small, and not one of the
/// entry points the runtime calls by name.
pub(super) fn is_inline_candidate(name: &str, func: &Function) -> bool {
    if name == "main" || name.starts_with(INIT_GLOBALS) {
        return false;
    }
    let mut insts = 0usize;
    for block in func.layout.blocks() {
        insts += func.layout.block_insts(block).count();
        if insts > INLINE_MAX_INSTS {
            return false;
        }
    }
    true
}

/// Directs Cranelift's inliner: a direct call to a small Pith function is
/// inlined, everything else keeps its call.
struct SmallFnInliner<'a> {
    caller: FuncId,
    bodies: &'a HashMap<FuncId, (Function, Vec<Option<UserExternalName>>)>,
    inlined_gvs: &'a mut Vec<Option<UserExternalName>>,
    inlined_locs: &'a mut Vec<(usize, cranelift::codegen::ir::RelSourceLoc)>,
}

impl cranelift::codegen::inline::Inline for SmallFnInliner<'_> {
    fn inline(
        &mut self,
        caller: &Function,
        call_inst: cranelift::codegen::ir::Inst,
        _call_opcode: cranelift::codegen::ir::Opcode,
        callee: FuncRef,
        _call_args: &[Value],
    ) -> cranelift::codegen::inline::InlineCommand<'_> {
        use cranelift::codegen::inline::InlineCommand;
        let ExternalName::User(name_ref) = caller.dfg.ext_funcs[callee].name else {
            return InlineCommand::KeepCall;
        };
        let name = &caller.params.user_named_funcs()[name_ref];
        if name.namespace != 0 {
            return InlineCommand::KeepCall;
        }
        let id = FuncId::from_u32(name.index);
        if id == self.caller {
            return InlineCommand::KeepCall;
        }
        match self.bodies.get(&id) {
            Some((body, gv_names)) => {
                self.inlined_gvs.extend(gv_names.iter().cloned());
                self.inlined_locs
                    .push((caller.dfg.num_insts(), caller.srclocs[call_inst]));
                InlineCommand::Inline {
                    callee: std::borrow::Cow::Borrowed(body),
                    visit_callee: false,
                }
            }
            None => InlineCommand::KeepCall,
        }
    }
}

/// Define one built function, naming the failing instruction when the
/// verifier rejects it.
fn define_built_function(
    codegen: &mut CodeGen,
    func_id: FuncId,
    func_name: &str,
    ctx: &mut cranelift::codegen::Context,
) -> Result<(), CompileError> {
    codegen
        .module
        .define_function(func_id, ctx)
        .map_err(|e| {
            let detail = match &e {
                cranelift_module::ModuleError::Compilation(
                    cranelift::codegen::CodegenError::Verifier(errors),
                ) => errors
                    .0
                    .iter()
                    .map(|err| format!("  {}", err))
                    .collect::<Vec<_>>()
                    .join("\n"),
                other => format!("  {}", other),
            };
            eprintln!(
                "IR consumer verifier error in '{}':\n{}\nIR:\n{}",
                func_name,
                detail,
                ctx.func.display()
            );
            CompileError::ModuleError(format!("IR consumer: {}\n{}", e, detail))
        })?;

    Ok(())
}
