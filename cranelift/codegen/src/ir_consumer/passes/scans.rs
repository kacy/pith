//! Pre-lowering static scans: bit-wrapper detection, unpackable optional
//! tuple virtualization, and untyped float/string register kind inference.

use super::super::arith::plain_arith_op;
use crate::runtime_imports::{runtime_param_is_float, runtime_returns_float};
use cranelift_module::{DataId, FuncId};
use std::collections::{HashMap, HashSet};

// the native instruction behind a bit builtin, or None for anything else.
// these mirror the runtime externs exactly: pith_bit_shr is a logical shift
// (ushr), a shift count outside 0..63 stops the program on both paths, and
// a rotate takes its amount mod the width.
pub(in crate::ir_consumer) fn bits_builtin_op(builtin: &str) -> Option<&'static str> {
    match builtin {
        "bit_and" => Some("band"),
        "bit_or" => Some("bor"),
        "bit_xor" => Some("bxor"),
        "bit_shl" => Some("shl"),
        "bit_shr" => Some("shr"),
        "bit_rotl32" => Some("rotl32"),
        "bit_rotr32" => Some("rotr32"),
        "bit_rotl64" => Some("rotl64"),
        "bit_rotr64" => Some("rotr64"),
        _ => None,
    }
}

// std.bits wraps the bit builtins in one-line named functions, which made
// every `bits.band` in a hot loop a pith call into an FFI call: two call
// layers for one machine instruction. When a two-parameter function's body is
// verifiably just `return <bit builtin>(p0, p1)`, calls to it lower to that
// single instruction instead. The body is matched structurally against the
// exact shape the emitter produces (two param loads, the builtin call on
// them, the return, and the emitter's dead fallthrough tail), so an edited
// wrapper simply stops matching and keeps its call semantics.
pub(in crate::ir_consumer) fn detect_bits_wrapper(
    param_names: &[String],
    body_lines: &[&str],
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
) -> Option<&'static str> {
    if param_names.len() != 2 {
        return None;
    }
    let insns: Vec<Vec<&str>> = body_lines
        .iter()
        .map(|l| l.split_whitespace().collect::<Vec<&str>>())
        .filter(|p| !p.is_empty() && !p[0].starts_with(';') && p[0] != "loc")
        .collect();
    if insns.len() < 4 {
        return None;
    }
    let (a, b, c, r) = (&insns[0], &insns[1], &insns[2], &insns[3]);
    if a.len() != 3 || a[0] != "load" || a[2] != param_names[0] {
        return None;
    }
    if b.len() != 3 || b[0] != "load" || b[2] != param_names[1] {
        return None;
    }
    if c.len() != 7
        || c[0] != "call"
        || c[3] != "int"
        || c[4] != "2"
        || c[5] != a[1]
        || c[6] != b[1]
    {
        return None;
    }
    // Never alias a builtin name that is shadowed by a user function, parameter,
    // or global closure in this module.
    if declared_funcs.contains_key(c[2])
        || global_data.contains_key(c[2])
        || param_names.iter().any(|n| n == c[2])
    {
        return None;
    }
    let op = bits_builtin_op(c[2])?;
    if r.len() != 2 || r[0] != "ret" || r[1] != c[1] {
        return None;
    }
    // the only thing allowed after the return is the emitter's unreachable
    // `iconst N 0 / ret N` tail.
    for extra in insns.iter().skip(4) {
        let dead_const = extra[0] == "iconst" && extra.len() == 3 && extra[2] == "0";
        let dead_ret = extra[0] == "ret" && extra.len() == 2;
        if !dead_const && !dead_ret {
            return None;
        }
    }
    Some(op)
}

/// Detect a 1-parameter `ByteBuffer` wrapper that loads a `handle` field at
/// `offset` and returns `<builtin>(handle)` (used for `ByteBuffer.string()` and
/// `ByteBuffer.bytes()`).
fn detect_byte_buffer_unary_wrapper(
    param_names: &[String],
    body_lines: &[&str],
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
    builtins: &[&str],
    retkind: &str,
) -> Option<i32> {
    if param_names.len() != 1 {
        return None;
    }
    let insns: Vec<Vec<&str>> = body_lines
        .iter()
        .map(|l| l.split_whitespace().collect::<Vec<&str>>())
        .filter(|p| !p.is_empty() && !p[0].starts_with(';') && p[0] != "loc")
        .collect();
    if insns.len() < 4 {
        return None;
    }
    let (a, f, c, r) = (&insns[0], &insns[1], &insns[2], &insns[3]);
    // load R1 <param0>
    if a.len() != 3 || a[0] != "load" || a[2] != param_names[0] {
        return None;
    }
    // field R2 R1 <offset> int [name]
    if (f.len() != 5 && f.len() != 6) || f[0] != "field" || f[2] != a[1] || f[4] != "int" {
        return None;
    }
    let offset: i32 = f[3].parse().ok()?;
    // call R3 <builtin> <retkind> 1 R2
    if c.len() != 6
        || c[0] != "call"
        || !builtins.contains(&c[2])
        || c[3] != retkind
        || c[4] != "1"
        || c[5] != f[1]
    {
        return None;
    }
    if declared_funcs.contains_key(c[2])
        || global_data.contains_key(c[2])
        || param_names.iter().any(|n| n == c[2])
    {
        return None;
    }
    // ret R3
    if r.len() != 2 || r[0] != "ret" || r[1] != c[1] {
        return None;
    }
    for extra in insns.iter().skip(4) {
        let dead_const = extra[0] == "iconst" && extra.len() == 3 && extra[2] == "0";
        let dead_ret = extra[0] == "ret" && extra.len() == 2;
        if !dead_const && !dead_ret {
            return None;
        }
    }
    Some(offset)
}

/// Detect `std.bytes.ByteBuffer.string()` (or any structurally identical
/// 1-parameter wrapper that loads a `handle` field at `offset` and returns
/// `byte_buffer_string(handle)`). Returns `Some(offset)` so map-key lookup
/// fusion can read the raw buffer handle directly without allocating a string.
pub(in crate::ir_consumer) fn detect_byte_buffer_string_wrapper(
    param_names: &[String],
    body_lines: &[&str],
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
) -> Option<i32> {
    detect_byte_buffer_unary_wrapper(
        param_names,
        body_lines,
        declared_funcs,
        global_data,
        &["byte_buffer_string", "pith_byte_buffer_string"],
        "string",
    )
}

/// Detect `std.bytes.ByteBuffer.bytes()` (or any structurally identical
/// 1-parameter wrapper that loads a `handle` field at `offset` and returns
/// `byte_buffer_bytes(handle)`).
pub(in crate::ir_consumer) fn detect_byte_buffer_bytes_wrapper(
    param_names: &[String],
    body_lines: &[&str],
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
) -> Option<i32> {
    detect_byte_buffer_unary_wrapper(
        param_names,
        body_lines,
        declared_funcs,
        global_data,
        &["byte_buffer_bytes", "pith_byte_buffer_bytes"],
        "bytes",
    )
}

/// Detect `std.bytes.ByteBuffer.write_string_utf8(text)` (2-parameter wrapper
/// loading `self.handle` at `offset` and tail-calling `byte_buffer_write_string_utf8`).
pub(in crate::ir_consumer) fn detect_byte_buffer_write_string_wrapper(
    param_names: &[String],
    body_lines: &[&str],
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
) -> Option<i32> {
    if param_names.len() != 2 {
        return None;
    }
    let insns: Vec<Vec<&str>> = body_lines
        .iter()
        .map(|l| l.split_whitespace().collect::<Vec<&str>>())
        .filter(|p| !p.is_empty() && !p[0].starts_with(';') && p[0] != "loc")
        .collect();
    if insns.len() < 5 {
        return None;
    }
    let (a, f, b, c, r) = (&insns[0], &insns[1], &insns[2], &insns[3], &insns[4]);
    // load R1 <param0>
    if a.len() != 3 || a[0] != "load" || a[2] != param_names[0] {
        return None;
    }
    // field R2 R1 <offset> int [name]
    if (f.len() != 5 && f.len() != 6) || f[0] != "field" || f[2] != a[1] || f[4] != "int" {
        return None;
    }
    let offset: i32 = f[3].parse().ok()?;
    // load R3 <param1>
    if b.len() != 3 || b[0] != "load" || b[2] != param_names[1] {
        return None;
    }
    // rcall R4 R5 byte_buffer_write_string_utf8 int 2 R2 R3
    if c.len() != 8
        || c[0] != "rcall"
        || !matches!(
            c[3],
            "byte_buffer_write_string_utf8" | "pith_byte_buffer_write_string_utf8"
        )
        || c[4] != "int"
        || c[5] != "2"
        || c[6] != f[1]
        || c[7] != b[1]
    {
        return None;
    }
    if declared_funcs.contains_key(c[3])
        || global_data.contains_key(c[3])
        || param_names.iter().any(|n| n == c[3])
    {
        return None;
    }
    // ret2 R4 R5
    if r.len() != 3 || r[0] != "ret2" || r[1] != c[1] || r[2] != c[2] {
        return None;
    }
    for extra in insns.iter().skip(5) {
        let dead_const = extra[0] == "iconst" && extra.len() == 3 && extra[2] == "0";
        let dead_ret = extra[0] == "ret2" && extra.len() == 3;
        if !dead_const && !dead_ret {
            return None;
        }
    }
    Some(offset)
}

/// Detect `std.bytes.slice(data, start, end)` (or any structurally identical
/// 3-parameter wrapper that returns `bytes_slice(p0, p1, p2)`).
pub(in crate::ir_consumer) fn detect_bytes_slice_wrapper(
    param_names: &[String],
    body_lines: &[&str],
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
) -> bool {
    if param_names.len() != 3 {
        return false;
    }
    let insns: Vec<Vec<&str>> = body_lines
        .iter()
        .map(|l| l.split_whitespace().collect::<Vec<&str>>())
        .filter(|p| !p.is_empty() && !p[0].starts_with(';') && p[0] != "loc")
        .collect();
    if insns.len() < 5 {
        return false;
    }
    let (a, b, c, call, r) = (&insns[0], &insns[1], &insns[2], &insns[3], &insns[4]);
    if a.len() != 3 || a[0] != "load" || a[2] != param_names[0] {
        return false;
    }
    if b.len() != 3 || b[0] != "load" || b[2] != param_names[1] {
        return false;
    }
    if c.len() != 3 || c[0] != "load" || c[2] != param_names[2] {
        return false;
    }
    if call.len() != 8
        || call[0] != "call"
        || !matches!(call[2], "bytes_slice" | "pith_bytes_slice")
        || call[3] != "bytes"
        || call[4] != "3"
        || call[5] != a[1]
        || call[6] != b[1]
        || call[7] != c[1]
    {
        return false;
    }
    if declared_funcs.contains_key(call[2])
        || global_data.contains_key(call[2])
        || param_names.iter().any(|n| n == call[2])
    {
        return false;
    }
    if r.len() != 2 || r[0] != "ret" || r[1] != call[1] {
        return false;
    }
    for extra in insns.iter().skip(5) {
        let dead_const = extra[0] == "iconst" && extra.len() == 3 && extra[2] == "0";
        let dead_ret = extra[0] == "ret" && extra.len() == 2;
        if !dead_const && !dead_ret {
            return false;
        }
    }
    true
}

/// Detect `std.net.tcp.write_all_bytes(fd, data)` structurally so a temporary
/// `buf.bytes()` passed directly into it can fuse to `pith_tcp_write_all_buf`.
/// Any modification to `std_net_tcp_write_all_bytes` that introduces extra
/// calls or touches globals causes this check to refuse, preserving semantics.
pub(in crate::ir_consumer) fn detect_tcp_write_all_bytes_wrapper(
    func_name: &str,
    param_names: &[String],
    body_lines: &[&str],
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
) -> bool {
    if func_name != "std_net_tcp_write_all_bytes" || param_names.len() != 2 {
        return false;
    }
    const ALLOWED_CALLS: &[&str] = &[
        "bytes_len",
        "bytes_slice",
        "pith_bytes_retain",
        "pith_bytes_release",
        "tcp_write_bytes",
        "int_to_string",
        "pith_cstring_release",
    ];
    let mut saw_tcp_write = false;
    let mut saw_bytes_len = false;
    let mut saw_bytes_slice = false;
    for line in body_lines {
        let p: Vec<&str> = line.split_whitespace().collect();
        if p.is_empty() || p[0].starts_with(';') || p[0] == "loc" {
            continue;
        }
        match p[0] {
            "calli" | "callc" => return false,
            "call" => {
                let Some(&callee) = p.get(2) else {
                    return false;
                };
                if !ALLOWED_CALLS.contains(&callee)
                    || declared_funcs.contains_key(callee)
                    || global_data.contains_key(callee)
                {
                    return false;
                }
                if callee == "bytes_len" {
                    saw_bytes_len = true;
                } else if callee == "bytes_slice" {
                    saw_bytes_slice = true;
                }
            }
            "rcall" => {
                let Some(&callee) = p.get(3) else {
                    return false;
                };
                if callee != "tcp_write_bytes"
                    || declared_funcs.contains_key(callee)
                    || global_data.contains_key(callee)
                {
                    return false;
                }
                saw_tcp_write = true;
            }
            "load" | "store" => {
                let var = if p[0] == "load" { p.get(2) } else { p.get(1) };
                if let Some(&v) = var {
                    if global_data.contains_key(v) {
                        return false;
                    }
                }
            }
            _ => {}
        }
    }
    saw_tcp_write && saw_bytes_len && saw_bytes_slice
}

// the runtime getters that also come as a register pair returning
// (is_some, value), for an optional the caller unpacks on the spot.
pub(in crate::ir_consumer) fn opt_getter_pair(name: &str) -> Option<&'static str> {
    Some(match name {
        "pith_list_first_opt" => "pith_list_first_opt_pair",
        "pith_list_last_opt" => "pith_list_last_opt_pair",
        "map_get_opt" => "pith_map_get_cstr_opt_pair",
        "pith_map_get_cstr_substr_opt" => "pith_map_get_cstr_substr_opt_pair",
        "pith_map_get_cstr_buf_opt" => "pith_map_get_cstr_buf_opt_pair",
        "map_get_ikey_opt" => "pith_map_get_ikey_opt_pair",
        "map_get_bkey_opt" => "pith_map_get_bkey_opt_pair",
        "pith_map_get_bkey_slice_opt" => "pith_map_get_bkey_slice_opt_pair",
        "pith_channel_recv" => "pith_channel_recv_pair",
        "pith_channel_try_recv" => "pith_channel_try_recv_pair",
        _ => return None,
    })
}

// the defining shape of an optional the consumer can unpack without a shell:
// call R pith_list_get_opt tuple 2 LIST INDEX, which is inlined, or a call to
// a getter with a register-pair form.
pub(in crate::ir_consumer) fn is_unpackable_opt_def(parts: &[&str]) -> bool {
    if parts.len() < 5 || parts[0] != "call" || parts[3] != "tuple" {
        return false;
    }
    let Ok(nargs) = parts[4].parse::<usize>() else {
        return false;
    };
    5usize.checked_add(nargs) == Some(parts.len())
        && ((parts[2] == "pith_list_get_opt" && nargs == 2) || opt_getter_pair(parts[2]).is_some())
}

// a token occurrence (parts[i]) the inline unpack understands: the defining
// call itself, a field read of tuple slot 0 or 8, an optflag or optval read,
// or the release of the throwaway tuple shell. anything else (a store, a
// return, an argument to some other call) means the tuple escapes and must
// really exist.
pub(in crate::ir_consumer) fn is_sanctioned_opt_use(parts: &[&str], i: usize) -> bool {
    if is_unpackable_opt_def(parts) {
        return i == 1;
    }
    if parts.len() == 6 && parts[0] == "field" && (parts[3] == "0" || parts[3] == "8") {
        return i == 2;
    }
    if (parts.len() == 3 && parts[0] == "optflag") || (parts.len() == 5 && parts[0] == "optval") {
        return i == 2;
    }
    if parts.len() == 6
        && parts[0] == "call"
        && parts[2] == "pith_struct_release"
        && parts[4] == "1"
    {
        return i == 5;
    }
    false
}

// registers holding an unpackable optional (see is_unpackable_opt_def) whose
// every textual use is the emitter's own unpack pattern. the scan is deliberately conservative: any
// numeric token equal to a candidate register that sits outside a sanctioned
// position disqualifies it, so an escaping optional (`.get(i)` stored in a
// variable, passed on, returned) always takes the real runtime call.
pub(in crate::ir_consumer) fn scan_unpackable_opt_regs(tokenized: &[Vec<&str>]) -> HashSet<usize> {
    let mut candidates: HashMap<usize, u32> = HashMap::new();
    for parts in tokenized {
        if is_unpackable_opt_def(parts) {
            if let Ok(r) = parts[1].parse::<usize>() {
                *candidates.entry(r).or_insert(0) += 1;
            }
        }
    }
    // a register defined twice is not in SSA shape; leave it alone.
    candidates.retain(|_, count| *count == 1);
    if candidates.is_empty() {
        return HashSet::new();
    }
    for parts in tokenized {
        if parts.is_empty() || parts[0].starts_with(';') || parts[0] == "loc" {
            continue;
        }
        for (i, tok) in parts.iter().enumerate() {
            let Ok(r) = tok.parse::<usize>() else { continue };
            if candidates.contains_key(&r) && !is_sanctioned_opt_use(parts, i) {
                candidates.remove(&r);
            }
        }
    }
    candidates.into_keys().collect()
}

/// Registers and entry-block-initialized local variables whose sole closure
/// target is statically known from `closure_stack` or `closure_ref`, allowing
/// `callc` to devirtualize into a direct call. Only variables unconditionally
/// stored in the entry block (before any `label`/`brif`/`jmp`) with no
/// intervening load and no conflicting store anywhere in the function are
/// tracked; multi-block CFG must-analysis is handled by `devirt.rs`.
pub(in crate::ir_consumer) fn scan_known_closures<'ir>(
    tokenized: &[Vec<&'ir str>],
    param_names: &[String],
    global_data: &HashMap<String, cranelift_module::DataId>,
) -> (HashMap<usize, &'ir str>, HashMap<&'ir str, &'ir str>) {
    let mut reg_defs: HashMap<usize, u32> = HashMap::new();
    // Implicit parameter registers `0..nparams` are defined at entry, so a body
    // def reusing one is never single-def.
    for i in 0..param_names.len() {
        reg_defs.insert(i, 1);
    }
    let mut direct_reg: HashMap<usize, &'ir str> = HashMap::new();

    for parts in tokenized {
        if parts.is_empty() || parts[0].starts_with(';') {
            continue;
        }
        match parts[0] {
            "label" | "jmp" | "brif" | "ret" | "ret2" | "store" | "sstore" | "mark" | "param"
            | "loc" => {}
            "rcall" => {
                if let Some(Ok(r)) = parts.get(1).map(|t| t.parse::<usize>()) {
                    *reg_defs.entry(r).or_insert(0) += 1;
                }
                if let Some(Ok(r)) = parts.get(2).map(|t| t.parse::<usize>()) {
                    *reg_defs.entry(r).or_insert(0) += 1;
                }
            }
            _ => {
                if let Some(Ok(r)) = parts.get(1).map(|t| t.parse::<usize>()) {
                    *reg_defs.entry(r).or_insert(0) += 1;
                    if (parts[0] == "closure_stack" || parts[0] == "closure_ref")
                        && parts.len() == 3
                    {
                        direct_reg.insert(r, parts[2]);
                    }
                }
            }
        }
    }

    direct_reg.retain(|r, _| reg_defs.get(r).copied() == Some(1));
    if direct_reg.is_empty() {
        return (HashMap::new(), HashMap::new());
    }

    let param_set: HashSet<&str> = param_names.iter().map(String::as_str).collect();
    // A local variable qualifies only if its first store happens unconditionally
    // in the entry block (before any `label`/`brif`/`jmp`), no load precedes that
    // store, and every store to it across the whole function writes the same target.
    let mut var_state: HashMap<&'ir str, Option<&'ir str>> = HashMap::new();
    let mut past_entry = false;
    for parts in tokenized {
        if parts.is_empty() || parts[0].starts_with(';') {
            continue;
        }
        if matches!(parts[0], "label" | "jmp" | "brif" | "ret" | "ret2") {
            past_entry = true;
            continue;
        }
        if parts[0] == "load" && parts.len() >= 3 {
            let var = parts[2];
            if !var_state.contains_key(var) {
                var_state.insert(var, None);
            }
        } else if parts[0] == "store" && parts.len() >= 3 {
            let var = parts[1];
            if param_set.contains(var) || global_data.contains_key(var) || var.starts_with("__g_") {
                var_state.insert(var, None);
                continue;
            }
            let src_fn = parts[2]
                .parse::<usize>()
                .ok()
                .and_then(|r| direct_reg.get(&r).copied());
            match (var_state.get(var).copied(), src_fn) {
                (None, Some(f)) if !past_entry => {
                    var_state.insert(var, Some(f));
                }
                (Some(Some(prev)), Some(f)) if prev == f => {}
                _ => {
                    var_state.insert(var, None);
                }
            }
        }
    }

    let known_vars: HashMap<&'ir str, &'ir str> = var_state
        .into_iter()
        .filter_map(|(k, v)| v.map(|f| (k, f)))
        .collect();

    let mut known_regs = direct_reg;
    if !known_vars.is_empty() {
        for parts in tokenized {
            if parts.len() >= 3 && parts[0] == "load" {
                if let Ok(r) = parts[1].parse::<usize>() {
                    if reg_defs.get(&r).copied() == Some(1) {
                        if let Some(&fname) = known_vars.get(parts[2]) {
                            known_regs.insert(r, fname);
                        }
                    }
                }
            }
        }
    }

    (known_regs, known_vars)
}


/// The named variables of a function body that hold a float. The IR does
/// not type its locals, so this infers them: a variable stored from the
/// result of a float instruction is a float. A parameter is a float when its
/// param line says `float`; one whose line names no kind (e.g. a lambda
/// parameter) is inferred as float only when a register loaded from it (or its
/// implicit entry register) is directly consumed by a float operation or an
/// unshadowed float-taking runtime call (queried directly from the ABI table
/// in `runtime_imports`), so an Int parameter in a lambda that also touches
/// Floats is never poisoned.
/// Iterates to a fixed point over the function body, killing redefined
/// registers on non-float definitions in each pass.
pub(in crate::ir_consumer) fn scan_float_vars(
    param_names: &[String],
    param_kinds: &[String],
    tokenized: &[Vec<&str>],
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
    struct_names: &HashSet<String>,
) -> HashSet<String> {
    let mut float_vars: HashSet<String> = HashSet::new();
    let mut unannotated_params: HashSet<&str> = HashSet::new();
    let mut local_vars: HashSet<&str> = HashSet::new();
    for (i, name) in param_names.iter().enumerate() {
        local_vars.insert(name.as_str());
        match param_kinds.get(i).map(String::as_str) {
            Some("float") => {
                float_vars.insert(name.clone());
            }
            Some("word" | "string") => {}
            _ => {
                if name != "__closure" {
                    unannotated_params.insert(name.as_str());
                }
            }
        }
    }
    for p in tokenized {
        if p.len() >= 3 && p[0] == "store" {
            local_vars.insert(p[1]);
        }
    }
    let is_shadowed = |fname: &str| {
        declared_funcs.contains_key(fname)
            || global_data.contains_key(fname)
            || struct_names.contains(fname)
            || local_vars.contains(fname)
    };

    loop {
        let mut changed = false;
        let mut float_regs: HashSet<usize> = HashSet::new();
        let mut reg_from_param: HashMap<usize, &str> = HashMap::new();
        for (i, name) in param_names.iter().enumerate() {
            if float_vars.contains(name) {
                float_regs.insert(i);
            }
            if unannotated_params.contains(name.as_str()) {
                reg_from_param.insert(i, name.as_str());
            }
        }

        for p in tokenized {
            if p.is_empty()
                || p[0].starts_with(';')
                || p[0].starts_with('#')
                || p[0].starts_with("//")
                || matches!(
                    p[0],
                    "loc" | "mark" | "label" | "jmp" | "brif" | "ret" | "ret2" | "sstore" | "param"
                )
            {
                continue;
            }
            match p[0] {
                "store" if p.len() >= 3 => {
                    if let Ok(r) = p[2].parse::<usize>() {
                        if float_regs.contains(&r) && float_vars.insert(p[1].to_string()) {
                            changed = true;
                        }
                    }
                }
                "load" if p.len() >= 3 => {
                    if let Ok(r) = p[1].parse::<usize>() {
                        if float_vars.contains(p[2]) {
                            float_regs.insert(r);
                        } else {
                            float_regs.remove(&r);
                        }
                        if unannotated_params.contains(p[2]) {
                            reg_from_param.insert(r, p[2]);
                        } else {
                            reg_from_param.remove(&r);
                        }
                    }
                }
                "fconst" if p.len() >= 2 => {
                    if let Ok(r) = p[1].parse::<usize>() {
                        float_regs.insert(r);
                        reg_from_param.remove(&r);
                    }
                }
                "fadd" | "fsub" | "fmul" | "fdiv" if p.len() >= 4 => {
                    for tok in [p[2], p[3]] {
                        if let Ok(r) = tok.parse::<usize>() {
                            if let Some(&pname) = reg_from_param.get(&r) {
                                if float_vars.insert(pname.to_string()) {
                                    changed = true;
                                }
                                float_regs.insert(r);
                            }
                        }
                    }
                    if let Ok(r) = p[1].parse::<usize>() {
                        float_regs.insert(r);
                        reg_from_param.remove(&r);
                    }
                }
                op if p.len() >= 4
                    && matches!(
                        plain_arith_op(op),
                        "mul" | "div" | "add" | "sub" | "eq" | "neq" | "lt" | "gt" | "lte" | "gte"
                    ) =>
                {
                    let a_reg = p[2].parse::<usize>().ok();
                    let b_reg = p[3].parse::<usize>().ok();
                    let a_float = a_reg.is_some_and(|r| float_regs.contains(&r));
                    let b_float = b_reg.is_some_and(|r| float_regs.contains(&r));
                    if a_float && !b_float {
                        if let Some(r) = b_reg {
                            if let Some(&pname) = reg_from_param.get(&r) {
                                if float_vars.insert(pname.to_string()) {
                                    changed = true;
                                }
                                float_regs.insert(r);
                            }
                        }
                    } else if b_float && !a_float {
                        if let Some(r) = a_reg {
                            if let Some(&pname) = reg_from_param.get(&r) {
                                if float_vars.insert(pname.to_string()) {
                                    changed = true;
                                }
                                float_regs.insert(r);
                            }
                        }
                    }
                    if let Ok(dst) = p[1].parse::<usize>() {
                        if (a_float || b_float)
                            && matches!(plain_arith_op(op), "mul" | "div" | "add" | "sub")
                        {
                            float_regs.insert(dst);
                        } else {
                            float_regs.remove(&dst);
                        }
                        reg_from_param.remove(&dst);
                    }
                }
                "call" if p.len() >= 5 => {
                    let fname = p[2];
                    let shadowed = is_shadowed(fname);
                    if !shadowed {
                        if let Ok(nargs) = p[4].parse::<usize>() {
                            for (j, tok) in p[5..].iter().take(nargs).enumerate() {
                                if runtime_param_is_float(fname, j) {
                                    if let Ok(r) = tok.parse::<usize>() {
                                        if let Some(&pname) = reg_from_param.get(&r) {
                                            if float_vars.insert(pname.to_string()) {
                                                changed = true;
                                            }
                                            float_regs.insert(r);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if let Ok(dst) = p[1].parse::<usize>() {
                        let returns_float = (!struct_names.contains(fname) && p[3] == "float")
                            || (!shadowed && runtime_returns_float(fname));
                        if returns_float {
                            float_regs.insert(dst);
                        } else {
                            float_regs.remove(&dst);
                        }
                        reg_from_param.remove(&dst);
                    }
                }
                "callc" | "calli" if p.len() >= 5 => {
                    if let Ok(dst) = p[1].parse::<usize>() {
                        if p[3] == "float" {
                            float_regs.insert(dst);
                        } else {
                            float_regs.remove(&dst);
                        }
                        reg_from_param.remove(&dst);
                    }
                }
                "rcall" if p.len() >= 6 => {
                    if let Ok(flag_r) = p[1].parse::<usize>() {
                        float_regs.remove(&flag_r);
                        reg_from_param.remove(&flag_r);
                    }
                    if let Ok(val_r) = p[2].parse::<usize>() {
                        if p[4] == "float" {
                            float_regs.insert(val_r);
                        } else {
                            float_regs.remove(&val_r);
                        }
                        reg_from_param.remove(&val_r);
                    }
                }
                "field" if p.len() >= 6 => {
                    if let Ok(dst) = p[1].parse::<usize>() {
                        if p[4] == "float" {
                            float_regs.insert(dst);
                        } else {
                            float_regs.remove(&dst);
                        }
                        reg_from_param.remove(&dst);
                    }
                }
                "optval" if p.len() >= 4 => {
                    if let Ok(dst) = p[1].parse::<usize>() {
                        if p[3] == "float" {
                            float_regs.insert(dst);
                        } else {
                            float_regs.remove(&dst);
                        }
                        reg_from_param.remove(&dst);
                    }
                }
                _ => {
                    if let Some(Ok(dst)) = p.get(1).map(|t| t.parse::<usize>()) {
                        float_regs.remove(&dst);
                        reg_from_param.remove(&dst);
                    }
                }
            }
        }

        if !changed {
            break;
        }
    }

    float_vars
}

/// The named variables of a function body that hold a string. Mirrors
/// `scan_float_vars` so a string variable initialized after a text-order branch
/// or overwritten with an `unknown`-kind value (such as a prologue zero-init)
/// retains its string kind across the whole function.
/// Iterates to a fixed point and clears redefined registers on non-string
/// definitions in each pass.
pub(in crate::ir_consumer) fn scan_string_vars(
    param_names: &[String],
    param_kinds: &[String],
    tokenized: &[Vec<&str>],
    string_global_names: &HashSet<String>,
) -> HashSet<String> {
    let mut string_vars: HashSet<String> = HashSet::new();
    let param_set: HashSet<&str> = param_names.iter().map(String::as_str).collect();
    for (i, name) in param_names.iter().enumerate() {
        if param_kinds.get(i).map(String::as_str) == Some("string") {
            string_vars.insert(name.clone());
        }
    }

    loop {
        let mut changed = false;
        let mut string_regs: HashSet<usize> = HashSet::new();
        for (i, name) in param_names.iter().enumerate() {
            if string_vars.contains(name) {
                string_regs.insert(i);
            }
        }

        for p in tokenized {
            if p.is_empty()
                || p[0].starts_with(';')
                || p[0].starts_with('#')
                || p[0].starts_with("//")
                || matches!(
                    p[0],
                    "loc" | "mark" | "label" | "jmp" | "brif" | "ret" | "ret2" | "sstore" | "param"
                )
            {
                continue;
            }
            match p[0] {
                "store" if p.len() >= 3 => {
                    if let Ok(r) = p[2].parse::<usize>() {
                        if string_regs.contains(&r) && string_vars.insert(p[1].to_string()) {
                            changed = true;
                        }
                    }
                }
                "load" if p.len() >= 3 => {
                    if let Ok(r) = p[1].parse::<usize>() {
                        let is_str = string_vars.contains(p[2])
                            || (!param_set.contains(p[2]) && string_global_names.contains(p[2]));
                        if is_str {
                            string_regs.insert(r);
                        } else {
                            string_regs.remove(&r);
                        }
                    }
                }
                "strref" | "concat" | "concatn" | "appendn" if p.len() >= 2 => {
                    if let Ok(r) = p[1].parse::<usize>() {
                        string_regs.insert(r);
                    }
                }
                op if p.len() >= 4 && plain_arith_op(op) == "add" => {
                    let both_str = p[2]
                        .parse::<usize>()
                        .ok()
                        .is_some_and(|r| string_regs.contains(&r))
                        && p[3]
                            .parse::<usize>()
                            .ok()
                            .is_some_and(|r| string_regs.contains(&r));
                    if let Ok(dst) = p[1].parse::<usize>() {
                        if both_str {
                            string_regs.insert(dst);
                        } else {
                            string_regs.remove(&dst);
                        }
                    }
                }
                "call" | "callc" | "calli" if p.len() >= 5 => {
                    if let Ok(dst) = p[1].parse::<usize>() {
                        if p[3] == "string" {
                            string_regs.insert(dst);
                        } else {
                            string_regs.remove(&dst);
                        }
                    }
                }
                "rcall" if p.len() >= 6 => {
                    if let Ok(flag_r) = p[1].parse::<usize>() {
                        string_regs.remove(&flag_r);
                    }
                    if let Ok(val_r) = p[2].parse::<usize>() {
                        if p[4] == "string" {
                            string_regs.insert(val_r);
                        } else {
                            string_regs.remove(&val_r);
                        }
                    }
                }
                "field" if p.len() >= 6 => {
                    if let Ok(dst) = p[1].parse::<usize>() {
                        if p[4] == "string" {
                            string_regs.insert(dst);
                        } else {
                            string_regs.remove(&dst);
                        }
                    }
                }
                "optval" if p.len() >= 4 => {
                    if let Ok(dst) = p[1].parse::<usize>() {
                        if p[3] == "string" {
                            string_regs.insert(dst);
                        } else {
                            string_regs.remove(&dst);
                        }
                    }
                }
                _ => {
                    if let Some(Ok(dst)) = p.get(1).map(|t| t.parse::<usize>()) {
                        string_regs.remove(&dst);
                    }
                }
            }
        }

        if !changed {
            break;
        }
    }

    string_vars
}


/// The registers known to hold a string or a float. The IR is untyped, and
/// these two kinds change how an instruction lowers: a string operand turns
/// `add` into a concatenation and an ordered compare into a runtime string
/// compare, and a float operand (held as its i64 bit pattern) turns
/// arithmetic and compares into their float forms. Every other value is a
/// plain i64.
#[derive(Default)]
pub(in crate::ir_consumer) struct RegKinds {
    pub(in crate::ir_consumer) strings: HashSet<usize>,
    pub(in crate::ir_consumer) floats: HashSet<usize>,
}

impl RegKinds {
    /// `reg` now holds a plain i64.
    pub(in crate::ir_consumer) fn clear(&mut self, reg: usize) {
        self.strings.remove(&reg);
        self.floats.remove(&reg);
    }

    /// `reg` now holds a value of `kind`, a retkind or field-kind token such
    /// as `string`, `float` or `struct:Name`; any other token clears it.
    pub(in crate::ir_consumer) fn set(&mut self, reg: usize, kind: &str) {
        self.clear(reg);
        match kind {
            "string" => {
                self.strings.insert(reg);
            }
            "float" => {
                self.floats.insert(reg);
            }
            _ => {}
        }
    }

    /// Whether the register an operand token names holds a string.
    pub(in crate::ir_consumer) fn is_string(&self, operand: &str) -> bool {
        operand
            .parse::<usize>()
            .is_ok_and(|r| self.strings.contains(&r))
    }

    /// Whether the register an operand token names holds a float.
    pub(in crate::ir_consumer) fn is_float(&self, operand: &str) -> bool {
        operand
            .parse::<usize>()
            .is_ok_and(|r| self.floats.contains(&r))
    }
}

