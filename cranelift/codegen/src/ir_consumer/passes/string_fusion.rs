//! Pre-lowering map-key and ByteBuffer I/O fusion passes.

use cranelift_module::{DataId, FuncId};
use std::collections::{HashMap, HashSet};

/// Count textual numeric register mentions across tokenized IR instructions and
/// collect locally stored variable names (used to reject shadowed builtins).
fn collect_locals_and_mentions<'a>(
    parsed: &[Vec<&'a str>],
    param_names: &'a [String],
) -> (HashSet<&'a str>, HashMap<&'a str, usize>) {
    let mut local_vars: HashSet<&'a str> = param_names.iter().map(String::as_str).collect();
    let mut mentions: HashMap<&'a str, usize> = HashMap::new();
    fn count_reg<'a>(mentions: &mut HashMap<&'a str, usize>, tok: &'a str) {
        if !tok.is_empty() && tok.bytes().all(|b| b.is_ascii_digit()) {
            *mentions.entry(tok).or_insert(0) += 1;
        }
    }
    for p in parsed {
        if p.is_empty() || p[0].starts_with(';') || p[0].starts_with('#') || p[0] == "loc" {
            continue;
        }
        if p.len() >= 3 && p[0] == "store" {
            local_vars.insert(p[1]);
        }
        match p[0] {
            "iconst" | "fconst" | "sconst" | "load" | "salloc" | "brif" => {
                if let Some(&t) = p.get(1) {
                    count_reg(&mut mentions, t);
                }
            }
            "store" => {
                if let Some(&t) = p.get(2) {
                    count_reg(&mut mentions, t);
                }
            }
            "field" => {
                if let Some(&t) = p.get(1) {
                    count_reg(&mut mentions, t);
                }
                if let Some(&t) = p.get(2) {
                    count_reg(&mut mentions, t);
                }
            }
            "sstore" => {
                if let Some(&t) = p.get(1) {
                    count_reg(&mut mentions, t);
                }
                if let Some(&t) = p.get(3) {
                    count_reg(&mut mentions, t);
                }
            }
            "call" => {
                if let Some(&t) = p.get(1) {
                    count_reg(&mut mentions, t);
                }
                if p.len() > 5 {
                    for &t in &p[5..] {
                        count_reg(&mut mentions, t);
                    }
                }
            }
            "rcall" => {
                if let Some(&t) = p.get(1) {
                    count_reg(&mut mentions, t);
                }
                if let Some(&t) = p.get(2) {
                    count_reg(&mut mentions, t);
                }
                if p.len() > 6 {
                    for &t in &p[6..] {
                        count_reg(&mut mentions, t);
                    }
                }
            }
            "callc" => {
                if let Some(&t) = p.get(1) {
                    count_reg(&mut mentions, t);
                }
                if let Some(&t) = p.get(2) {
                    count_reg(&mut mentions, t);
                }
                if p.len() > 5 {
                    for &t in &p[5..] {
                        count_reg(&mut mentions, t);
                    }
                }
            }
            "label" | "jmp" => {}
            _ => {
                for &t in p.iter().skip(1) {
                    count_reg(&mut mentions, t);
                }
            }
        }
    }
    (local_vars, mentions)
}

fn next_real_insn(parsed: &[Vec<&str>], mut idx: usize) -> Option<usize> {
    while idx < parsed.len() {
        let p = &parsed[idx];
        if !p.is_empty() && !p[0].starts_with(';') && !p[0].starts_with('#') && p[0] != "loc" {
            return Some(idx);
        }
        idx += 1;
    }
    None
}

/// Fuse temporary `s.substring(a, b)`, `buf.string()`, or `bytes.slice(b, a, e)`
/// allocations passed immediately into a map lookup/contains/remove and released
/// on the very next instruction.
///
/// Rewrites:
/// - `pith_cstring_substring(s, a, b)` + `map_get_opt`/`contains_key`/`map_remove` + `pith_cstring_release(k)`
///   -> `pith_map_{get_cstr_substr_opt,contains_cstr_substr,remove_cstr_substr}(m, s, a, b)`
/// - `byte_buffer_string(h)` (or `ByteBuffer.string(buf)`) + `map_get_opt`/`contains_key`/`map_remove` + `pith_cstring_release(k)`
///   -> `[field k buf off int handle;]` `pith_map_{get_cstr_buf_opt,contains_cstr_buf,remove_cstr_buf}(m, h)`
/// - `bytes_slice(b, a, e)` (or `bytes.slice(b, a, e)`) + `map_get_bkey_opt`/`map_contains_bkey`/`map_remove_bkey` + `pith_bytes_release(k)`
///   -> `pith_map_{get_bkey_slice_opt,contains_bkey_slice,remove_bkey_slice}(m, b, a, e)`
///
/// Preserves exact UTF-8 split validation, clamping, key-flavor checks,
/// displaced-value releases, and optional-tuple virtualization (`opt_getter_pair`).
pub(in crate::ir_consumer) fn fuse_map_key_lookups(
    body: &[&str],
    param_names: &[String],
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
    buf_string_aliases: &HashMap<String, i32>,
    bytes_slice_aliases: &HashSet<String>,
) -> Option<Vec<String>> {
    if !body.iter().any(|l| {
        l.contains("map_get_opt")
            || l.contains("contains_key")
            || l.contains("map_remove")
            || l.contains("map_get_bkey_opt")
            || l.contains("map_contains_bkey")
    }) {
        return None;
    }
    let parsed: Vec<Vec<&str>> = body.iter().map(|l| l.split_whitespace().collect()).collect();
    let (local_vars, mentions) = collect_locals_and_mentions(&parsed, param_names);
    let unshadowed = |name: &str| {
        !declared_funcs.contains_key(name)
            && !global_data.contains_key(name)
            && !local_vars.contains(name)
    };
    let can_fuse_cstr = unshadowed("pith_cstring_release");
    let can_fuse_bytes = unshadowed("pith_bytes_release");
    if !can_fuse_cstr && !can_fuse_bytes {
        return None;
    }

    enum KeyProducer<'a> {
        Substr { s: &'a str, a: &'a str, b: &'a str },
        BufDirect { h: &'a str },
        BufWrapper { buf: &'a str, offset: i32 },
        BytesSlice { b: &'a str, a: &'a str, e: &'a str },
    }

    let mut dropped = vec![false; body.len()];
    let mut replaced: HashMap<usize, String> = HashMap::new();

    for i in 0..parsed.len() {
        if dropped[i] || replaced.contains_key(&i) {
            continue;
        }
        let p = &parsed[i];
        if p.len() < 6 || p[0] != "call" || !p[1].bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let key_reg = p[1];
        let producer = if can_fuse_cstr
            && p.len() == 8
            && p[2] == "pith_cstring_substring"
            && p[4] == "3"
            && unshadowed("pith_cstring_substring")
        {
            if p[5] == key_reg || p[6] == key_reg || p[7] == key_reg {
                continue;
            }
            KeyProducer::Substr {
                s: p[5],
                a: p[6],
                b: p[7],
            }
        } else if can_fuse_cstr
            && p.len() == 6
            && matches!(p[2], "byte_buffer_string" | "pith_byte_buffer_string")
            && p[4] == "1"
            && unshadowed(p[2])
        {
            if p[5] == key_reg {
                continue;
            }
            KeyProducer::BufDirect { h: p[5] }
        } else if can_fuse_cstr && p.len() == 6 && p[4] == "1" {
            let Some(&offset) = buf_string_aliases.get(p[2]) else {
                continue;
            };
            if local_vars.contains(p[2]) || global_data.contains_key(p[2]) || p[5] == key_reg {
                continue;
            }
            KeyProducer::BufWrapper {
                buf: p[5],
                offset,
            }
        } else if can_fuse_bytes
            && p.len() == 8
            && p[4] == "3"
            && ((matches!(p[2], "bytes_slice" | "pith_bytes_slice") && unshadowed(p[2]))
                || (bytes_slice_aliases.contains(p[2])
                    && !local_vars.contains(p[2])
                    && !global_data.contains_key(p[2])))
        {
            if p[5] == key_reg || p[6] == key_reg || p[7] == key_reg {
                continue;
            }
            KeyProducer::BytesSlice {
                b: p[5],
                a: p[6],
                e: p[7],
            }
        } else {
            continue;
        };

        let Some(j) = next_real_insn(&parsed, i + 1) else {
            continue;
        };
        let q = &parsed[j];
        if q.len() != 7 || q[0] != "call" || q[4] != "2" || q[6] != key_reg {
            continue;
        }
        let lookup_fn = q[2];
        if !unshadowed(lookup_fn) {
            continue;
        }
        let res_reg = q[1];
        let retkind = q[3];
        let map_reg = q[5];
        if map_reg == key_reg || res_reg == key_reg {
            continue;
        }

        let is_bytes_producer = matches!(producer, KeyProducer::BytesSlice { .. });
        let expected_release = if is_bytes_producer {
            if !matches!(
                lookup_fn,
                "map_get_bkey_opt" | "map_contains_bkey" | "map_remove_bkey"
            ) {
                continue;
            }
            "pith_bytes_release"
        } else {
            if !matches!(
                lookup_fn,
                "map_get_opt" | "contains_key" | "map_contains_key" | "map_remove"
            ) {
                continue;
            }
            "pith_cstring_release"
        };

        let Some(k) = next_real_insn(&parsed, j + 1) else {
            continue;
        };
        let r = &parsed[k];
        if r.len() != 6
            || r[0] != "call"
            || r[2] != expected_release
            || r[4] != "1"
            || r[5] != key_reg
        {
            continue;
        }
        let rel_reg = r[1];
        if rel_reg == key_reg || rel_reg == res_reg {
            continue;
        }
        if mentions.get(key_reg).copied() != Some(3) || mentions.get(rel_reg).copied() != Some(1) {
            continue;
        }

        match producer {
            KeyProducer::Substr { s, a, b } => {
                let fused = match lookup_fn {
                    "map_get_opt" => "pith_map_get_cstr_substr_opt",
                    "map_remove" => "pith_map_remove_cstr_substr",
                    _ => "pith_map_contains_cstr_substr",
                };
                dropped[i] = true;
                dropped[k] = true;
                replaced.insert(
                    j,
                    format!("call {res_reg} {fused} {retkind} 4 {map_reg} {s} {a} {b}"),
                );
            }
            KeyProducer::BufDirect { h } => {
                let fused = match lookup_fn {
                    "map_get_opt" => "pith_map_get_cstr_buf_opt",
                    "map_remove" => "pith_map_remove_cstr_buf",
                    _ => "pith_map_contains_cstr_buf",
                };
                dropped[i] = true;
                dropped[k] = true;
                replaced.insert(
                    j,
                    format!("call {res_reg} {fused} {retkind} 2 {map_reg} {h}"),
                );
            }
            KeyProducer::BufWrapper { buf, offset } => {
                let fused = match lookup_fn {
                    "map_get_opt" => "pith_map_get_cstr_buf_opt",
                    "map_remove" => "pith_map_remove_cstr_buf",
                    _ => "pith_map_contains_cstr_buf",
                };
                replaced.insert(i, format!("field {key_reg} {buf} {offset} int handle"));
                dropped[k] = true;
                replaced.insert(
                    j,
                    format!("call {res_reg} {fused} {retkind} 2 {map_reg} {key_reg}"),
                );
            }
            KeyProducer::BytesSlice { b, a, e } => {
                let fused = match lookup_fn {
                    "map_get_bkey_opt" => "pith_map_get_bkey_slice_opt",
                    "map_remove_bkey" => "pith_map_remove_bkey_slice",
                    _ => "pith_map_contains_bkey_slice",
                };
                dropped[i] = true;
                dropped[k] = true;
                replaced.insert(
                    j,
                    format!("call {res_reg} {fused} {retkind} 4 {map_reg} {b} {a} {e}"),
                );
            }
        }
    }

    if replaced.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(body.len());
    for (i, line) in body.iter().enumerate() {
        if let Some(rewritten) = replaced.get(&i) {
            out.push(rewritten.clone());
        } else if !dropped[i] {
            out.push(line.to_string());
        }
    }
    Some(out)
}

/// Fuse temporary allocations around `ByteBuffer` I/O:
///
/// 1. `out.write_string_utf8(n.to_string())` (or direct `byte_buffer_write_string_utf8`)
///    with single-use `int_to_string(n)` immediately released afterward:
///    -> `[field tmp out off int handle;]` `rcall ok val pith_byte_buffer_write_int int 2 h n`
/// 2. `tcp.write_all_bytes(fd, out.bytes())` (with single-use `out.bytes()`
///    immediately released afterward):
///    -> `[field tmp out off int handle;]` `rcall ok val pith_tcp_write_all_buf int 2 fd h`
pub(in crate::ir_consumer) fn fuse_buffer_io(
    body: &[&str],
    param_names: &[String],
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
    buf_write_str_aliases: &HashMap<String, i32>,
    buf_bytes_aliases: &HashMap<String, i32>,
    tcp_write_all_aliases: &HashSet<String>,
) -> Option<Vec<String>> {
    let has_int_write = body.iter().any(|l| l.contains("int_to_string"));
    let has_tcp_buf = !tcp_write_all_aliases.is_empty()
        && body
            .iter()
            .any(|l| tcp_write_all_aliases.iter().any(|name| l.contains(name.as_str())));
    if !has_int_write && !has_tcp_buf {
        return None;
    }

    let parsed: Vec<Vec<&str>> = body.iter().map(|l| l.split_whitespace().collect()).collect();
    let (local_vars, mentions) = collect_locals_and_mentions(&parsed, param_names);
    let unshadowed = |name: &str| {
        !declared_funcs.contains_key(name)
            && !global_data.contains_key(name)
            && !local_vars.contains(name)
    };
    let can_fuse_int = has_int_write
        && unshadowed("int_to_string")
        && unshadowed("pith_cstring_release")
        && unshadowed("pith_byte_buffer_write_int");
    let can_fuse_tcp = has_tcp_buf
        && unshadowed("pith_bytes_release")
        && unshadowed("pith_tcp_write_all_buf");
    if !can_fuse_int && !can_fuse_tcp {
        return None;
    }

    let mut dropped = vec![false; body.len()];
    let mut replaced: HashMap<usize, String> = HashMap::new();

    for i in 0..parsed.len() {
        if dropped[i] || replaced.contains_key(&i) {
            continue;
        }
        let p = &parsed[i];
        if p.len() != 6 || p[0] != "call" || p[4] != "1" || !p[1].bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let tmp_reg = p[1];
        let src_reg = p[5];
        if src_reg == tmp_reg {
            continue;
        }

        // Pattern 1: int_to_string(n) -> ByteBuffer.write_string_utf8(out, tmp) -> pith_cstring_release(tmp)
        if can_fuse_int && p[2] == "int_to_string" {
            let Some(j) = next_real_insn(&parsed, i + 1) else {
                continue;
            };
            let q = &parsed[j];
            if q.len() != 8 || q[0] != "rcall" || q[5] != "2" || q[7] != tmp_reg {
                continue;
            }
            let ok_reg = q[1];
            let val_reg = q[2];
            let callee = q[3];
            let retkind = q[4];
            let target_reg = q[6];
            if target_reg == tmp_reg || ok_reg == tmp_reg || val_reg == tmp_reg {
                continue;
            }
            let wrapper_off = if matches!(
                callee,
                "byte_buffer_write_string_utf8" | "pith_byte_buffer_write_string_utf8"
            ) && unshadowed(callee)
            {
                None
            } else if let Some(&off) = buf_write_str_aliases.get(callee) {
                if local_vars.contains(callee) || global_data.contains_key(callee) {
                    continue;
                }
                Some(off)
            } else {
                continue;
            };

            let Some(k) = next_real_insn(&parsed, j + 1) else {
                continue;
            };
            let r = &parsed[k];
            if r.len() != 6
                || r[0] != "call"
                || r[2] != "pith_cstring_release"
                || r[4] != "1"
                || r[5] != tmp_reg
            {
                continue;
            }
            let rel_reg = r[1];
            if rel_reg == tmp_reg || rel_reg == ok_reg || rel_reg == val_reg {
                continue;
            }
            if mentions.get(tmp_reg).copied() != Some(3)
                || mentions.get(rel_reg).copied() != Some(1)
            {
                continue;
            }

            if let Some(off) = wrapper_off {
                replaced.insert(i, format!("field {tmp_reg} {target_reg} {off} int handle"));
                replaced.insert(
                    j,
                    format!("rcall {ok_reg} {val_reg} pith_byte_buffer_write_int {retkind} 2 {tmp_reg} {src_reg}"),
                );
            } else {
                dropped[i] = true;
                replaced.insert(
                    j,
                    format!("rcall {ok_reg} {val_reg} pith_byte_buffer_write_int {retkind} 2 {target_reg} {src_reg}"),
                );
            }
            dropped[k] = true;
            continue;
        }

        // Pattern 2: buf.bytes() -> tcp.write_all_bytes(fd, tmp) -> pith_bytes_release(tmp)
        if can_fuse_tcp {
            let wrapper_off = if matches!(p[2], "byte_buffer_bytes" | "pith_byte_buffer_bytes")
                && unshadowed(p[2])
            {
                None
            } else if let Some(&off) = buf_bytes_aliases.get(p[2]) {
                if local_vars.contains(p[2]) || global_data.contains_key(p[2]) {
                    continue;
                }
                Some(off)
            } else {
                continue;
            };

            let Some(j) = next_real_insn(&parsed, i + 1) else {
                continue;
            };
            let q = &parsed[j];
            if q.len() != 8 || q[0] != "rcall" || q[5] != "2" || q[7] != tmp_reg {
                continue;
            }
            let ok_reg = q[1];
            let val_reg = q[2];
            let callee = q[3];
            let retkind = q[4];
            let fd_reg = q[6];
            if !tcp_write_all_aliases.contains(callee)
                || local_vars.contains(callee)
                || global_data.contains_key(callee)
            {
                continue;
            }
            if fd_reg == tmp_reg || ok_reg == tmp_reg || val_reg == tmp_reg {
                continue;
            }

            let Some(k) = next_real_insn(&parsed, j + 1) else {
                continue;
            };
            let r = &parsed[k];
            if r.len() != 6
                || r[0] != "call"
                || r[2] != "pith_bytes_release"
                || r[4] != "1"
                || r[5] != tmp_reg
            {
                continue;
            }
            let rel_reg = r[1];
            if rel_reg == tmp_reg || rel_reg == ok_reg || rel_reg == val_reg {
                continue;
            }
            if mentions.get(tmp_reg).copied() != Some(3)
                || mentions.get(rel_reg).copied() != Some(1)
            {
                continue;
            }

            if let Some(off) = wrapper_off {
                replaced.insert(i, format!("field {tmp_reg} {src_reg} {off} int handle"));
                replaced.insert(
                    j,
                    format!("rcall {ok_reg} {val_reg} pith_tcp_write_all_buf {retkind} 2 {fd_reg} {tmp_reg}"),
                );
            } else {
                dropped[i] = true;
                replaced.insert(
                    j,
                    format!("rcall {ok_reg} {val_reg} pith_tcp_write_all_buf {retkind} 2 {fd_reg} {src_reg}"),
                );
            }
            dropped[k] = true;
        }
    }

    if replaced.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(body.len());
    for (i, line) in body.iter().enumerate() {
        if let Some(rewritten) = replaced.get(&i) {
            out.push(rewritten.clone());
        } else if !dropped[i] {
            out.push(line.to_string());
        }
    }
    Some(out)
}

