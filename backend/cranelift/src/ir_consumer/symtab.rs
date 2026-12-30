//! Backtrace symbol/line/file tables and overflow trap table `.rodata` emission.
//!
//! Layout matches `pith_runtime::backtrace::{SymEntry, LineEntry, FileEntry, SymtabDesc}`.

use crate::{CodeGen, CompileError};
use cranelift::codegen::CompiledCode;
use cranelift_module::{DataDescription, DataId, FuncId, Linkage, Module};
use pith_backend_shared::ir_symbols::has_frame;
use std::collections::HashMap;

pub(super) struct CompiledSym {
    pub(super) func_id: FuncId,
    pub(super) display_name: String,
    pub(super) code_len: u32,
    pub(super) def_loc: u32,
    pub(super) lines: Vec<(u32, u32)>,
}

/// Remap only file IDs referenced by live functions into a dense 1-based table.
pub(super) fn build_dense_file_table(
    func_meta: &HashMap<String, (u32, u32, String)>,
    declared_funcs: &HashMap<String, FuncId>,
    ir_files: &HashMap<u32, String>,
) -> (Vec<String>, HashMap<u32, u32>) {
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
    (live_files, ir_to_dense_file)
}

/// Extract per-function deduplicated `(pc_offset, packed_loc)` entries for
/// functions that have a frame in a stack trace.
pub(super) fn collect_compiled_sym(
    func_id: FuncId,
    func_name: &str,
    display_name: String,
    def_loc: u32,
    code: &CompiledCode,
) -> Option<CompiledSym> {
    if !has_frame(func_name, &display_name) {
        return None;
    }
    let code_len = code.buffer.total_size();
    let mut lines: Vec<(u32, u32)> = Vec::new();
    for sl in code.buffer.get_srclocs_sorted() {
        if sl.loc.is_default() {
            continue;
        }
        let packed = sl.loc.bits();
        if packed == 0 {
            continue;
        }
        if lines.last().is_some_and(|&(_, prev)| prev == packed) {
            continue;
        }
        if lines.last().is_some_and(|&(prev_off, _)| prev_off == sl.start) {
            if let Some(last) = lines.last_mut() {
                last.1 = packed;
            }
            continue;
        }
        lines.push((sl.start, packed));
    }
    Some(CompiledSym {
        func_id,
        display_name,
        code_len,
        def_loc,
        lines,
    })
}

/// Emit `__pith_overflow_traps` and `__pith_overflow_traps_len`.
pub(super) fn emit_overflow_trap_table(
    codegen: &mut CodeGen,
    table_id: DataId,
    len_id: DataId,
    overflow_traps: &[(FuncId, u32)],
) -> Result<(), CompileError> {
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
    len_desc.define(
        (overflow_traps.len() as u64)
            .to_le_bytes()
            .to_vec()
            .into_boxed_slice(),
    );
    codegen
        .module
        .define_data(len_id, &len_desc)
        .map_err(|e| CompileError::ModuleError(format!("overflow trap len: {e}")))?;
    Ok(())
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
/// and the root `__pith_symtab_desc` descriptor.
pub(super) fn emit_symtab_data(
    codegen: &mut CodeGen,
    desc_id: DataId,
    syms: &[CompiledSym],
    files: &[String],
) -> Result<(), CompileError> {
    let mut strtab: Vec<u8> = Vec::new();
    let mut str_dedup: HashMap<&str, (u32, u32)> = HashMap::new();

    // FileEntry { path_off: u32, path_len: u32 }
    let mut file_buf: Vec<u8> = Vec::with_capacity(files.len() * 8);
    for path in files {
        let (off, len) = intern_str(&mut strtab, &mut str_dedup, path.as_str());
        file_buf.extend_from_slice(&off.to_le_bytes());
        file_buf.extend_from_slice(&len.to_le_bytes());
    }

    // SymEntry (32 bytes) + LineEntry (8 bytes)
    let mut line_buf: Vec<u8> = Vec::new();
    let mut line_total: usize = 0;
    let mut sym_buf: Vec<u8> = vec![0u8; syms.len() * 32];
    for (i, sym) in syms.iter().enumerate() {
        let (name_off, name_len) =
            intern_str(&mut strtab, &mut str_dedup, sym.display_name.as_str());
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

    let lines_data_id = define_ro_table(codegen, "__pith_linetab", 4, line_buf)?;
    let files_data_id = define_ro_table(codegen, "__pith_filetab", 4, file_buf)?;
    let strs_len = strtab.len();
    let strs_data_id = define_ro_table(codegen, "__pith_strtab", 1, strtab)?;

    // SymtabDesc (11 words, align 8). the last three stay zero: no place table,
    // because an inlined call keeps its caller's line, and no next descriptor
    let mut desc_buf = vec![0u8; 88];
    desc_buf[8..16].copy_from_slice(&(syms.len() as u64).to_le_bytes());
    desc_buf[24..32].copy_from_slice(&(line_total as u64).to_le_bytes());
    desc_buf[40..48].copy_from_slice(&(files.len() as u64).to_le_bytes());
    desc_buf[56..64].copy_from_slice(&(strs_len as u64).to_le_bytes());
    let mut desc_dd = DataDescription::new();
    desc_dd.set_align(8);
    desc_dd.define(desc_buf.into_boxed_slice());
    for (offset, maybe_id) in [
        (0u32, syms_data_id),
        (16, lines_data_id),
        (32, files_data_id),
        (48, strs_data_id),
    ] {
        if let Some(id) = maybe_id {
            let gv = codegen.module.declare_data_in_data(id, &mut desc_dd);
            desc_dd.write_data_addr(offset, gv, 0);
        }
    }
    codegen
        .module
        .define_data(desc_id, &desc_dd)
        .map_err(|e| CompileError::ModuleError(format!("symtab desc define: {e}")))?;
    Ok(())
}

fn define_ro_table(
    codegen: &mut CodeGen,
    name: &str,
    align: u64,
    bytes: Vec<u8>,
) -> Result<Option<DataId>, CompileError> {
    if bytes.is_empty() {
        return Ok(None);
    }
    let id = codegen
        .module
        .declare_data(name, Linkage::Local, false, false)
        .map_err(|e| CompileError::ModuleError(format!("{name} declare: {e}")))?;
    let mut dd = DataDescription::new();
    dd.set_align(align);
    dd.define(bytes.into_boxed_slice());
    codegen
        .module
        .define_data(id, &dd)
        .map_err(|e| CompileError::ModuleError(format!("{name} define: {e}")))?;
    Ok(Some(id))
}
