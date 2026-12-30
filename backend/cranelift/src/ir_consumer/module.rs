//! Module-level IR compilation driver: Pass 1/2 orchestration and `main`
//! startup prologue.

use super::externs::declare_c_functions;
use super::fast_paths::string_lit_addr;
#[cfg(test)]
pub(super) use super::inliner::is_inline_candidate;
use super::inliner::{define_with_inlining, BuiltFunc};
use super::instrumentation::{cached_data_gv, declare_sanitize_hooks};
use super::lower::arrays::define_global_array;
use super::lower::{compile_ir_function_with_loc, Global, ModuleCtx};
use super::post_passes::atomics::Atomic;
use super::post_passes::loop_hoist::{HoistCallSets, LASTING_FLAGS};
use super::symtab::{build_dense_file_table, emit_overflow_trap_table, emit_symtab_data};
use crate::{CodeGen, CompileError};
use cranelift::prelude::*;
use cranelift_module::{DataId, FuncId, Linkage, Module};
use pith_backend_shared::ir::{decode_string_literal, ir_functions, parse_i64_operand};
use pith_backend_shared::ir_symbols::{
    registers_tracers, GLOBAL_SHADOW_PREFIX, INIT_GLOBALS, INIT_GLOBALS_PREFIX, LIBRARY_START,
};
use pith_backend_shared::loop_calls::*;
use pith_backend_shared::options::CompileOptions;
use std::collections::{HashMap, HashSet};

/// Compile the text of a program's finished IR to native code via Cranelift, reading
/// build knobs once from the environment via [`CompileOptions::from_env`]. Every
/// function and declaration in it is compiled.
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
    let lines: Vec<&str> = ir_text.lines().collect();
    let functions = ir_functions(&lines);
    let func_names: HashSet<&str> = functions.iter().map(|f| f.name).collect();

    let c_functions = declare_c_functions(codegen, &lines)?;
    let extern_symbols: HashSet<&str> = c_functions.externs.values().map(|(_, function)| function.symbol()).collect();
    let mut declared_funcs: HashMap<String, FuncId> = HashMap::new();
    let mut exports: HashSet<&str> = HashSet::new();
    let mut string_data: Vec<(String, String)> = Vec::new();
    let mut ir_files: HashMap<u32, String> = HashMap::new();
    let mut func_meta: HashMap<String, (u32, u32, String)> = HashMap::new();
    // the struct names (and aliases) the IR declares: a load of one is a zero
    let mut struct_names: HashSet<String> = HashSet::new();
    let mut global_data: HashMap<String, Global> = HashMap::new();
    let mut str_globals: Vec<(String, String)> = Vec::new(); // (global_name, string_id)

    let declare_data_if = |codegen: &mut CodeGen,
                           cond: bool,
                           name: &str,
                           linkage: Linkage|
     -> Result<Option<cranelift_module::DataId>, CompileError> {
        if !cond {
            return Ok(None);
        }
        codegen
            .module
            .declare_data(name, linkage, false, false)
            .map(Some)
            .map_err(|e| CompileError::ModuleError(e.to_string()))
    };

    // green preemption safe-points are emitted by default. `PITH_GREEN_PREEMPT=0`
    // is the opt-out for a build that will never run green.
    let preempt_flag = declare_data_if(
        codegen,
        options.green_preempt,
        "PITH_PREEMPT_REQUESTED",
        Linkage::Import,
    )?;
    let preempt_yield_id = match (preempt_flag, runtime_funcs.get("pith_green_maybe_yield")) {
        (Some(_), Some(&yield_id)) => Some(yield_id),
        _ => None,
    };
    let sanitize = declare_sanitize_hooks(codegen, options.sanitize_hooks)?;
    let quarantine = options.quarantine;
    let fast_paths = options.fast_paths();
    let runtime_switches = declare_data_if(
        codegen,
        fast_paths,
        "PITH_RUNTIME_SWITCHES",
        Linkage::Import,
    )?;
    let invalid_sentinel = declare_data_if(
        codegen,
        fast_paths,
        "PITH_INVALID_HANDLE_SENTINEL",
        Linkage::Import,
    )?;
    // these tables name functions, and the linker keeps every function that has a name there.
    // the library has none, so that a program gets only the functions it calls
    let has_tables = !func_names.contains(LIBRARY_START);
    let has_overflow_traps =
        has_tables && runtime_funcs.contains_key("pith_register_overflow_traps");
    let overflow_traps_data = match (
        declare_data_if(codegen, has_overflow_traps, "__pith_overflow_traps", Linkage::Local)?,
        declare_data_if(
            codegen,
            has_overflow_traps,
            "__pith_overflow_traps_len",
            Linkage::Local,
        )?,
    ) {
        (Some(table_id), Some(len_id)) => Some((table_id, len_id)),
        _ => None,
    };
    let symtab_desc_data = declare_data_if(
        codegen,
        has_tables && runtime_funcs.contains_key("pith_register_symtab"),
        "__pith_symtab_desc",
        Linkage::Local,
    )?;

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
            "runtime_abi" | "extern" | "callback" | "link" => {}
            tok if tok.starts_with(';') || tok.starts_with('#') || tok.starts_with("//") => {}
            "export" if parts.len() == 2 => {
                exports.insert(parts[1]);
            }
            "import" if parts.len() == 4 => {
                let nparam = parameter_count(parts[2], parts[1])?;
                let sig = c_functions.signature(codegen, parts[1], nparam, parts[3])?;
                let func_id = codegen
                    .module
                    .declare_function(&library_symbol(parts[1]), Linkage::Import, &sig)
                    .map_err(|e| CompileError::ModuleError(e.to_string()))?;
                declared_funcs.insert(parts[1].to_string(), func_id);
            }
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
                if !global_data.contains_key(&gname) {
                    let init_kind = parts[2];
                    use cranelift_module::DataDescription;
                    // Rename global if it conflicts with a function name or existing symbol
                    let data_name = if func_names.contains(gname.as_str())
                        || codegen.module.get_name(&gname).is_some()
                    {
                        format!("{GLOBAL_SHADOW_PREFIX}{gname}")
                    } else {
                        gname.clone()
                    };
                    let array = init_kind.strip_prefix("array:");
                    let lasts = parts.get(3) == Some(&"lasts");
                    // An array that starts with elements and lasts is never written.
                    let writable = !lasts || !array.is_some_and(|text| text.contains(':'));
                    let data_id = codegen
                        .module
                        .declare_data(&data_name, Linkage::Local, writable, false)
                        .map_err(|e| CompileError::ModuleError(e.to_string()))?;
                    let mut desc = DataDescription::new();
                    desc.set_align(8);
                    let init_val: i64 = if array.is_some()
                        || init_kind == "list"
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
                    match array {
                        Some(text) => define_global_array(&mut desc, text)
                            .ok_or_else(|| CompileError::ModuleError(format!("IR consumer: a bad array: {line}")))?,
                        None => desc.define(init_val.to_le_bytes().to_vec().into_boxed_slice()),
                    }
                    codegen
                        .module
                        .define_data(data_id, &desc)
                        .map_err(|e| CompileError::ModuleError(e.to_string()))?;
                    let flags = if lasts { LASTING_FLAGS } else { MemFlags::new() };
                    global_data.insert(gname.clone(), Global { data: data_id, flags });
                    if init_kind.starts_with("str:") {
                        let str_id = &init_kind[4..]; // e.g., "m0s0"
                        str_globals.push((gname, str_id.to_string()));
                    }
                }
            }
            "struct_alias" if parts.len() >= 3 => {
                if struct_names.contains(parts[2]) {
                    struct_names.insert(parts[1].to_string());
                }
            }
            "func" if parts.len() >= 4 => {
                in_func = true;
                let name = parts[1];
                if !declared_funcs.contains_key(name) {
                    let nparam = parameter_count(parts[2], name)?;
                    let sig = c_functions.signature(codegen, name, nparam, parts[3])?;
                    let linkage = if name == "main" || exports.contains(name) {
                        Linkage::Export
                    } else {
                        Linkage::Local
                    };
                    let symbol = if exports.contains(name) {
                        library_symbol(name)
                    } else if extern_symbols.contains(name) {
                        format!("{GLOBAL_SHADOW_PREFIX}{name}")
                    } else {
                        name.to_string()
                    };
                    if codegen.module.get_name(&symbol).is_some() {
                        return Err(CompileError::ModuleError(format!(
                            "function '{name}' has the name of a runtime symbol; rename it"
                        )));
                    }
                    let func_id = codegen
                        .module
                        .declare_function(&symbol, linkage, &sig)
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

    // Declare string literal data, deduplicating identical static `.rodata`
    // payloads across modules (literals are immutable with static magic).
    let mut string_lits: HashMap<String, DataId> = HashMap::new();
    let mut content_to_data: HashMap<&str, DataId> = HashMap::new();
    for (idx, content) in &string_data {
        if !string_lits.contains_key(idx) {
            if let Some(&existing_id) = content_to_data.get(content.as_str()) {
                string_lits.insert(idx.clone(), existing_id);
            } else {
                let name = format!("__irstr_{}", idx);
                let data_id = crate::declare_string_data(&mut codegen.module, &name, content)
                    .map_err(|e| CompileError::ModuleError(format!("string data: {:?}", e)))?;
                let mut bytes = content.bytes();
                codegen.literal_prefixes.insert(
                    data_id,
                    [bytes.next().unwrap_or(0), bytes.next().unwrap_or(0)],
                );
                content_to_data.insert(content.as_str(), data_id);
                string_lits.insert(idx.clone(), data_id);
            }
        }
    }

    let module_ctx = ModuleCtx {
        runtime_funcs,
        declared_funcs: &declared_funcs,
        c_functions: &c_functions,
        string_lits: &string_lits,
        struct_names: &struct_names,
        global_data: &global_data,
        str_globals: &str_globals,
        preempt_flag,
        runtime_switches,
        invalid_sentinel,
        overflow_traps_data,
        symtab_desc_data,
        sanitize,
        quarantine,
        fast_paths,
    };

    let (live_files, ir_to_dense_file) =
        build_dense_file_table(&func_meta, &declared_funcs, &ir_files);

    // Pass 2: compile function bodies (first definition wins for duplicates)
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
            &function.arrays,
            &function.body,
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
    let mut keep_calls = resolve_ids(LOOP_KEEP_CALLS);
    let storage_calls = LOOP_STORAGE_CALLS.iter().filter_map(|name| c_functions.externs.get(*name));
    keep_calls.extend(storage_calls.map(|(id, _)| id.as_u32()));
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
    let mut atomic_calls = HashMap::new();
    if fast_paths {
        for (id, function) in c_functions.externs.values() {
            atomic_calls.extend(Atomic::of(function.symbol()).map(|atomic| (id.as_u32(), atomic)));
        }
    }
    let compiled_meta = define_with_inlining(
        codegen,
        built,
        &hoist_calls,
        preempt_yield_id,
        &atomic_calls,
        options.inline_small_fns,
    )?;
    if let Some((table_id, len_id)) = overflow_traps_data {
        emit_overflow_trap_table(codegen, table_id, len_id, &compiled_meta.overflow_traps)?;
    }
    if let Some(desc_id) = symtab_desc_data {
        emit_symtab_data(codegen, desc_id, &compiled_meta.syms, &live_files)?;
    }
    Ok(declared_funcs)
}

fn parameter_count(text: &str, name: &str) -> Result<usize, CompileError> {
    const MAX_IR_PARAMS: usize = 256;
    let count: usize = text.parse().map_err(|_| {
        CompileError::ModuleError(format!(
            "IR consumer: invalid parameter count '{text}' in function '{name}'"
        ))
    })?;
    if count > MAX_IR_PARAMS {
        return Err(CompileError::ModuleError(format!(
            "IR consumer: parameter count {count} exceeds limit {MAX_IR_PARAMS} in function '{name}'"
        )));
    }
    Ok(count)
}

/// What the linker calls a function that the library exports to programs. The LLVM backend
/// uses this name too.
fn library_symbol(name: &str) -> String {
    format!("l.{name}")
}

/// The start of `main`: `pith_runtime_start`, which arms the stack overflow
/// report and which the library leaves to the program, then the static string
/// globals (so any global initializer sees a valid pointer and any `mut` write
/// survives), then any module tracer
/// registration or `__init_globals*` not already invoked explicitly by `main`.
pub(super) fn emit_main_prologue(
    name: &str,
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, cranelift::codegen::ir::GlobalValue>,
    ctx: &ModuleCtx<'_>,
    tokenized: &[Vec<&str>],
) {
    if let Some(&start_id) = ctx.runtime_funcs.get("pith_runtime_start").filter(|_| name == "main") {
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
        if let (Some(&global), Some(&s_data_id)) =
            (ctx.global_data.get(gname), ctx.string_lits.get(str_id))
        {
            let s_addr = string_lit_addr(codegen, builder, data_gv_cache, s_data_id);
            let g_gv = cached_data_gv(codegen, builder, data_gv_cache, global.data);
            let g_addr = builder.ins().global_value(types::I64, g_gv);
            builder.ins().store(global.flags, s_addr, g_addr, 0);
        }
    }
    let body_callees: HashSet<&str> = tokenized
        .iter()
        .filter(|parts| parts.first() == Some(&"call"))
        .filter_map(|parts| parts.get(2).copied())
        .collect();
    emit_matching_startup_calls(
        codegen,
        builder,
        ctx.declared_funcs,
        &body_callees,
        registers_tracers,
    );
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
