//! Module-level IR compilation driver: Pass 1/2 orchestration and `main`
//! startup prologue.

use super::externs::{declare_c_functions, CFunctions};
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
use crate::ir::symbols::{
    registers_tracers, GLOBAL_SHADOW_PREFIX, INIT_GLOBALS, INIT_GLOBALS_PREFIX, LIBRARY_START,
};
use crate::ir::{decode_string_literal, ir_functions, parse_i64_operand};
use crate::{CodeGen, CompileError};
use cranelift::prelude::*;
use cranelift_module::{DataDescription, DataId, FuncId, Linkage, Module};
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

    let declared = Declarations::read(codegen, &lines, &func_names, &c_functions)?;
    let string_lits = declare_strings(codegen, &declared.string_data)?;
    let module_ctx = ModuleCtx {
        runtime_funcs,
        declared_funcs: &declared.funcs,
        c_functions: &c_functions,
        string_lits: &string_lits,
        struct_names: &declared.struct_names,
        global_data: &declared.globals,
        str_globals: &declared.str_globals,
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
        build_dense_file_table(&declared.func_meta, &declared.funcs, &declared.files);

    // compile the bodies of the functions. of two with one name, the first one counts
    let mut compiled_funcs: HashSet<&str> = HashSet::with_capacity(declared.funcs.len());
    let mut built: Vec<BuiltFunc> = Vec::with_capacity(declared.funcs.len());
    for function in &functions {
        let Some(&func_id) = declared.funcs.get(function.name) else {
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
        let (dense_file_id, def_line, display_name) = match declared.func_meta.get(function.name) {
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
    keep_calls.extend(
        LOOP_LIBRARY_CALLS
            .iter()
            .filter_map(|name| declared.funcs.get(*name))
            .map(|id| id.as_u32()),
    );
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
        options,
    )?;
    if let Some((table_id, len_id)) = overflow_traps_data {
        emit_overflow_trap_table(codegen, table_id, len_id, &compiled_meta.overflow_traps)?;
    }
    if let Some(desc_id) = symtab_desc_data {
        emit_symtab_data(codegen, desc_id, &compiled_meta.syms, &live_files)?;
    }
    Ok(declared.funcs)
}

/// What the lines outside the functions declare.
#[derive(Default)]
struct Declarations {
    /// The functions of the program, and those of the library that it calls.
    funcs: HashMap<String, FuncId>,
    globals: HashMap<String, Global>,
    /// Each global that starts with a literal, and the literal's number.
    str_globals: Vec<(String, String)>,
    /// The number and the text of each literal.
    string_data: Vec<(String, String)>,
    /// The structs and their aliases. A load of one is a zero.
    struct_names: HashSet<String>,
    /// The source files by number.
    files: HashMap<u32, String>,
    /// The file, the line and the name of a function in a stack trace.
    func_meta: HashMap<String, (u32, u32, String)>,
}

impl Declarations {
    /// Read the declarations, and declare the functions and the globals to Cranelift.
    fn read(
        codegen: &mut CodeGen,
        lines: &[&str],
        func_names: &HashSet<&str>,
        c_functions: &CFunctions<'_>,
    ) -> Result<Self, CompileError> {
        let mut declared = Self::default();
        let extern_symbols: HashSet<&str> =
            c_functions.externs.values().map(|(_, function)| function.symbol()).collect();
        let mut exports: HashSet<&str> = HashSet::new();
        let mut in_func = false;
        for line in lines {
            let parts: Vec<&str> = line.split_whitespace().collect();
            let Some(&directive) = parts.first() else {
                continue;
            };
            if in_func {
                in_func = directive != "endfunc";
                continue;
            }
            match directive {
                "runtime_abi" | "extern" | "callback" | "link" => {}
                _ if [";", "#", "//"].iter().any(|comment| directive.starts_with(comment)) => {}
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
                    declared.funcs.insert(parts[1].to_string(), func_id);
                }
                "file" if parts.len() >= 3 => {
                    if let Some(file_id) = parts[1].parse::<u32>().ok().filter(|&id| id > 0) {
                        declared.files.entry(file_id).or_insert_with(|| decode_string_literal(line));
                    }
                }
                "func_meta" if parts.len() >= 5 => {
                    let file_id = parts[2].parse().unwrap_or(0);
                    let def_line = parts[3].parse().unwrap_or(0);
                    let place = (file_id, def_line, decode_string_literal(line));
                    declared.func_meta.entry(parts[1].to_string()).or_insert(place);
                }
                "string" if parts.len() >= 3 => {
                    declared.string_data.push((parts[1].to_string(), decode_string_literal(line)));
                }
                "struct" if parts.len() >= 2 => {
                    declared.struct_names.insert(parts[1].to_string());
                }
                "struct_alias" if parts.len() >= 3 => {
                    if declared.struct_names.contains(parts[2]) {
                        declared.struct_names.insert(parts[1].to_string());
                    }
                }
                "global" if parts.len() >= 3 => declared.add_global(codegen, &parts, line, func_names)?,
                "func" if parts.len() >= 4 => {
                    in_func = true;
                    let is_export = exports.contains(parts[1]);
                    declared.add_function(codegen, &parts, c_functions, &extern_symbols, is_export)?;
                }
                other => {
                    return Err(CompileError::ModuleError(format!(
                        "IR consumer: unknown or malformed top-level directive '{other}': {line}"
                    )));
                }
            }
        }
        Ok(declared)
    }

    /// `global NAME VALUE [lasts]`. VALUE is a number, `str:N` for a literal, `array:...`, or
    /// what kind of container the start of the program puts there.
    fn add_global(
        &mut self,
        codegen: &mut CodeGen,
        parts: &[&str],
        line: &str,
        func_names: &HashSet<&str>,
    ) -> Result<(), CompileError> {
        let (name, value) = (parts[1], parts[2]);
        if self.globals.contains_key(name) {
            return Ok(());
        }
        // a function or another symbol can have the name already
        let is_taken = func_names.contains(name) || codegen.module.get_name(name).is_some();
        let symbol = if is_taken { format!("{GLOBAL_SHADOW_PREFIX}{name}") } else { name.to_string() };
        let array = value.strip_prefix("array:");
        let lasts = parts.get(3) == Some(&"lasts");
        // An array that starts with elements and lasts is never written.
        let writable = !lasts || !array.is_some_and(|text| text.contains(':'));
        let data_id = codegen
            .module
            .declare_data(&symbol, Linkage::Local, writable, false)
            .map_err(|e| CompileError::ModuleError(e.to_string()))?;
        let mut desc = DataDescription::new();
        desc.set_align(8);
        if let Some(text) = array {
            define_global_array(&mut desc, text)
                .ok_or_else(|| CompileError::ModuleError(format!("IR consumer: a bad array: {line}")))?;
        } else {
            // the start of the program fills in a container or a literal
            let is_set_later = matches!(value, "list" | "map" | "set" | "set_int") || value.starts_with("str:");
            let word = if is_set_later { 0 } else { parse_i64_operand(value, "global initializer", line, name)? };
            desc.define(word.to_le_bytes().into());
        }
        codegen
            .module
            .define_data(data_id, &desc)
            .map_err(|e| CompileError::ModuleError(e.to_string()))?;
        let flags = if lasts { LASTING_FLAGS } else { MemFlags::new() };
        self.globals.insert(name.to_string(), Global { data: data_id, flags });
        if let Some(literal) = value.strip_prefix("str:") {
            self.str_globals.push((name.to_string(), literal.to_string()));
        }
        Ok(())
    }

    /// `func NAME PARAMS RESULT`. The first one of a name counts.
    fn add_function(
        &mut self,
        codegen: &mut CodeGen,
        parts: &[&str],
        c_functions: &CFunctions<'_>,
        extern_symbols: &HashSet<&str>,
        is_export: bool,
    ) -> Result<(), CompileError> {
        let name = parts[1];
        if self.funcs.contains_key(name) {
            return Ok(());
        }
        let nparam = parameter_count(parts[2], name)?;
        let sig = c_functions.signature(codegen, name, nparam, parts[3])?;
        let linkage = if name == "main" || is_export { Linkage::Export } else { Linkage::Local };
        let symbol = if is_export {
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
        self.funcs.insert(name.to_string(), func_id);
        Ok(())
    }
}

/// Declare the data of the literals. Two with one text share it, since a literal never
/// changes.
fn declare_strings(
    codegen: &mut CodeGen,
    string_data: &[(String, String)],
) -> Result<HashMap<String, DataId>, CompileError> {
    let mut string_lits: HashMap<String, DataId> = HashMap::new();
    let mut data_of_text: HashMap<&str, DataId> = HashMap::new();
    for (number, text) in string_data {
        if string_lits.contains_key(number) {
            continue;
        }
        let data_id = match data_of_text.get(text.as_str()) {
            Some(&data_id) => data_id,
            None => {
                let data_id = crate::declare_string_data(&mut codegen.module, &format!("__irstr_{number}"), text)
                    .map_err(|e| CompileError::ModuleError(format!("string data: {e:?}")))?;
                let mut bytes = text.bytes();
                let prefix = [bytes.next().unwrap_or(0), bytes.next().unwrap_or(0)];
                codegen.literal_prefixes.insert(data_id, prefix);
                data_of_text.insert(text, data_id);
                data_id
            }
        };
        string_lits.insert(number.clone(), data_id);
    }
    Ok(string_lits)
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
/// survives), then any module tracer registration or `__init_globals*` not
/// already invoked explicitly by `main`. `startup_functions` in
/// `backend/llvm/pith/program.pith` has the same order.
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
