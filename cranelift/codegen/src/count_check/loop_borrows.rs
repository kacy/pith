//! Borrowed loop-variable safety analysis.

use super::ir::{Func, ParsedIr};
use super::{is_emitted_release, is_emitted_unshare};
use crate::ir_symbols::{FOR_IDX_PREFIX, LOOPVAR_PREFIX, TUPLE_STACK_CASCADE};
use crate::runtime_ownership::runtime_ownership;
use std::collections::{HashMap, HashSet};

// ---- the borrow rule, first part: loop variables ----
//
// a list loop's variable borrows its element (`mark borrow V FROM`) only when
// the emitter proved the body can't drop the element (ir_subtree_keeps_storage),
// which is the claim #1270 found wrong. this pass makes the same judgement from
// the IR alone: a function can drop a stored element when it writes a field or
// a global, changes a container, calls something the checker can't see, or
// calls a function that does. a borrowed variable read after such an
// instruction in its loop body may read an element that is gone.

/// runtime calls that can drop a value a container holds: they evict an
/// element, overwrite a slot, or store a raw word over one. a push or an
/// insert of a new key only adds, so a borrowed element stays alive
const EVICTING_NAME_PARTS: &[&str] = &[
    "clear",
    "remove",
    "pop",
    "set_value",
    "set_scalar",
    "set_kind",
    "map_insert",
    "take",
    "truncate",
    "drain",
    "store_u64",
    "tls_set",
    "set_env",
];

#[cfg(test)]
pub(super) fn runtime_call_writes(callee: &str) -> bool {
    runtime_call_writes_with_drop(
        callee,
        false,
        None,
        &HashMap::new(),
        &HashSet::new(),
        &HashSet::new(),
    )
}

/// Struct destructors registered in the module via `funcref` + `pith_struct_set_dtor`,
/// indexed both as a set and by bare struct type name (`...___dtor_<Type>`).
struct DtorIndex<'a> {
    all: HashSet<&'a str>,
    by_struct: HashMap<&'a str, Vec<&'a str>>,
}

fn collect_dtors<'a>(funcs: &[Func<'a>]) -> DtorIndex<'a> {
    let mut all: HashSet<&'a str> = HashSet::new();
    let mut by_struct: HashMap<&'a str, Vec<&'a str>> = HashMap::new();
    for f in funcs {
        let mut fnrefs: HashMap<&'a str, &'a str> = HashMap::new();
        for ins in &f.body {
            if ins[0] == "funcref" && ins.len() >= 3 {
                fnrefs.insert(ins[1], ins[2]);
            } else if ins[0] == "call"
                && ins.len() >= 7
                && ins[2] == "pith_struct_set_dtor"
            {
                if let Some(&dtor) = fnrefs.get(ins[6]) {
                    all.insert(dtor);
                    let suffix = dtor
                        .rsplit_once("___dtor_")
                        .map(|(_, ty)| ty)
                        .or_else(|| dtor.strip_prefix("__dtor_"));
                    if let Some(ty) = suffix {
                        let list = by_struct.entry(ty).or_default();
                        if !list.contains(&dtor) {
                            list.push(dtor);
                        }
                        if let Some((base, _)) = ty.split_once("__") {
                            let base_list = by_struct.entry(base).or_default();
                            if !base_list.contains(&dtor) {
                                base_list.push(dtor);
                            }
                        }
                    }
                }
            }
        }
    }
    DtorIndex { all, by_struct }
}

fn is_pod_kind(k: &str) -> bool {
    matches!(k, "int" | "float" | "bool" | "string" | "bytes")
}

/// Best-effort raw type/kind of each register in a function, used to prove that
/// releasing a `list_string`, `list_pod`, `set_int`, `map_int`, `opt_pod`,
/// `map_entries_pod`, or struct without a writing destructor cannot invoke a
/// storage-mutating `Drop.drop()`.
fn register_raw_kinds<'a>(f: &Func<'a>) -> HashMap<&'a str, &'a str> {
    let mut slot_kinds: HashMap<&'a str, &'a str> = f.raw_kinds.clone();
    let mut zero_regs: HashSet<&'a str> = HashSet::new();
    let mut map_entries_regs: HashSet<&'a str> = HashSet::new();
    let mut map_get_opt_regs: HashSet<&'a str> = HashSet::new();

    let mut kinds: HashMap<&'a str, &'a str> = HashMap::new();
    for ins in &f.body {
        match ins[0] {
            "iconst" if ins.len() >= 3 && ins[2] == "0" => {
                zero_regs.insert(ins[1]);
            }
            "load" if ins.len() >= 3 => {
                if let Some(&k) = slot_kinds.get(ins[2]) {
                    kinds.insert(ins[1], k);
                }
            }
            "call" if ins.len() >= 4 => {
                let callee = ins[2];
                if callee == "pith_map_entries" {
                    map_entries_regs.insert(ins[1]);
                } else if callee == "map_get_opt" {
                    map_get_opt_regs.insert(ins[1]);
                }
                let rk = match callee {
                    "pith_list_new_cstr" => "list_string",
                    "pith_list_new_i64"
                    | "pith_list_new_f64"
                    | "pith_list_new_int"
                    | "pith_list_new_bool" => "list_pod",
                    "pith_map_new_i64" | "pith_map_new_int" => "map_int",
                    "pith_set_new_i64" | "pith_set_new_int" => "set_int",
                    "pith_cstring_split_once" => "opt_pod",
                    _ => ins[3].strip_prefix("struct:").unwrap_or(ins[3]),
                };
                if rk != "void" && rk != "unknown" {
                    kinds.insert(ins[1], rk);
                }
            }
            "rcall" if ins.len() >= 5 => {
                let rk = ins[4].strip_prefix("struct:").unwrap_or(ins[4]);
                if rk != "void" && rk != "unknown" {
                    kinds.insert(ins[2], rk);
                }
            }
            "field" if ins.len() >= 5 => {
                let fk = ins[4].strip_prefix("struct:").unwrap_or(ins[4]);
                if fk != "unknown" {
                    kinds.insert(ins[1], fk);
                }
            }
            _ => {}
        }
    }

    // Refine `map_get_opt` tuple boxes whose value field (offset 8) is a POD kind.
    if !map_get_opt_regs.is_empty() {
        let mut opt_val_pod: HashMap<&'a str, bool> = HashMap::new();
        for ins in &f.body {
            if ins[0] == "field" && ins.len() >= 5 && ins[3] == "8" && map_get_opt_regs.contains(ins[2]) {
                let fk = ins[4].strip_prefix("struct:").unwrap_or(ins[4]);
                let ok = is_pod_kind(fk);
                opt_val_pod
                    .entry(ins[2])
                    .and_modify(|prev| *prev = *prev && ok)
                    .or_insert(ok);
            }
        }
        for (r, ok) in opt_val_pod {
            if ok {
                kinds.insert(r, "opt_pod");
            }
        }
    }

    // Refine `__for_iter_<fid>` slots whose loop variables are all POD kinds.
    let mut pod_for_iters: HashSet<&'a str> = HashSet::new();
    for (&slot, &rk) in &f.raw_kinds {
        if let Some(fid) = slot.strip_prefix("__for_iter_") {
            let prefix = format!("{LOOPVAR_PREFIX}{fid}_");
            let mut found = false;
            let mut all_pod = true;
            for (&lv, &lvk) in &f.raw_kinds {
                if lv.starts_with(&prefix) {
                    found = true;
                    if !is_pod_kind(lvk) {
                        all_pod = false;
                        break;
                    }
                }
            }
            if found && all_pod {
                if rk == "list" {
                    slot_kinds.insert(slot, "list_pod");
                    pod_for_iters.insert(slot);
                } else if rk == "struct" {
                    pod_for_iters.insert(slot);
                }
            }
        }
    }

    // Propagate refined container kinds from stores into generic slots.
    let mut stored_kinds: HashMap<&'a str, Option<&'a str>> = HashMap::new();
    for ins in &f.body {
        if ins[0] == "store" && ins.len() >= 3 {
            let slot = ins[1];
            let reg = ins[2];
            if zero_regs.contains(reg) {
                continue;
            }
            let rk = if map_entries_regs.contains(reg) && pod_for_iters.contains(slot) {
                Some("map_entries_pod")
            } else {
                kinds.get(reg).copied().filter(|k| {
                    matches!(
                        *k,
                        "list_string" | "list_pod" | "set_int" | "map_int" | "map_string" | "map_entries_pod" | "opt_pod"
                    )
                })
            };
            match stored_kinds.get_mut(slot) {
                None => {
                    stored_kinds.insert(slot, rk);
                }
                Some(prev) => {
                    if *prev != rk {
                        *prev = None;
                    }
                }
            }
        }
    }
    for (slot, rk_opt) in stored_kinds {
        if let Some(rk) = rk_opt {
            let cur = slot_kinds.get(slot).copied().unwrap_or("unknown");
            if matches!(cur, "unknown" | "list" | "map" | "set" | "struct" | "tuple") {
                slot_kinds.insert(slot, rk);
            }
        }
    }

    // Refine generic `map` slots whose values are observed by `map_get*` to be a POD kind
    // (maps in Pith are statically homogeneous, so a POD read proves all map values are POD).
    let mut reg_source_slot: HashMap<&'a str, &'a str> = HashMap::new();
    for ins in &f.body {
        if ins[0] == "load" && ins.len() >= 3 {
            reg_source_slot.insert(ins[1], ins[2]);
        }
    }
    let mut map_slot_pod: HashMap<&'a str, bool> = HashMap::new();
    for ins in &f.body {
        if ins[0] == "call" && ins.len() >= 6 && matches!(ins[2], "map_get" | "map_get_strict") {
            if let Some(&slot) = reg_source_slot.get(ins[5]) {
                if slot_kinds.get(slot).copied() == Some("map") {
                    let ok = is_pod_kind(ins[3]);
                    map_slot_pod
                        .entry(slot)
                        .and_modify(|prev| *prev = *prev && ok)
                        .or_insert(ok);
                }
            }
        }
    }
    for (slot, ok) in map_slot_pod {
        if ok {
            slot_kinds.insert(slot, "map_string");
        }
    }

    // Re-populate `load` register kinds using the refined `slot_kinds`.
    for ins in &f.body {
        if ins[0] == "load" && ins.len() >= 3 {
            if let Some(&k) = slot_kinds.get(ins[2]) {
                kinds.insert(ins[1], k);
            }
        }
    }
    kinds
}

fn is_concrete_struct_name(raw_kind: &str) -> bool {
    !matches!(
        raw_kind,
        "" | "unknown"
            | "void"
            | "int"
            | "float"
            | "bool"
            | "string"
            | "bytes"
            | "list"
            | "list_string"
            | "list_pod"
            | "map"
            | "map_int"
            | "map_string"
            | "map_entries_pod"
            | "opt_pod"
            | "set"
            | "set_int"
            | "struct"
            | "tuple"
            | "closure"
            | "optional"
            | "result"
            | "result_reg"
            | "channel"
            | "task"
    )
}

fn runtime_call_writes_with_drop(
    callee: &str,
    has_writing_drop: bool,
    arg_raw_kind: Option<&str>,
    dtors_by_struct: &HashMap<&str, Vec<&str>>,
    struct_decls: &HashSet<&str>,
    writers: &HashSet<String>,
) -> bool {
    if callee.contains("retain") {
        return false;
    }
    if callee.contains("release") {
        if !has_writing_drop || callee.contains("cstring") || callee.contains("bytes") {
            return false;
        }
        // Releasing a list/set/map whose elements are POD scalars/strings/bytes
        // can never run a Drop destructor.
        if callee.contains("list_release")
            || callee.contains("set_release")
            || callee.contains("map_release")
        {
            if matches!(
                arg_raw_kind,
                Some("list_string" | "list_pod" | "set_int" | "map_int" | "map_string")
            ) {
                return false;
            }
        }
        // Releasing a POD map_entries/optional box or a concrete struct type whose
        // registered destructor(s) do not write storage cannot drop a borrowed element.
        if callee == "pith_struct_release" {
            if matches!(arg_raw_kind, Some("map_entries_pod" | "opt_pod")) {
                return false;
            }
            if let Some(ty) = arg_raw_kind.filter(|k| is_concrete_struct_name(k)) {
                let ty_base = ty.split('[').next().unwrap_or(ty);
                let ty_bare = ty_base.rsplit('.').next().unwrap_or(ty_base);
                let dtors = dtors_by_struct
                    .get(ty)
                    .or_else(|| dtors_by_struct.get(ty_base))
                    .or_else(|| dtors_by_struct.get(ty_bare));
                if let Some(ds) = dtors {
                    return ds.iter().any(|d| writers.contains(*d));
                }
                // Interface values have no `struct` declaration and no statically
                // named destructor, so releasing one can invoke any concrete
                // implementor's writing Drop.
                if !struct_decls.is_empty()
                    && !struct_decls.contains(ty_base)
                    && !struct_decls.contains(ty_bare)
                {
                    return true;
                }
                return false;
            }
        }
        return true;
    }
    // a byte buffer holds raw bytes and no counted value, so nothing done to
    // one can drop a stored value
    if callee.starts_with("byte_buffer_") {
        return false;
    }
    EVICTING_NAME_PARTS.iter().any(|p| callee.contains(p))
}

/// the functions that can drop a stored value, by name, worked out to a fixed
/// point over the calls between them
fn storage_writers<'a>(
    funcs: &[Func<'a>],
    globals: &HashSet<&str>,
    struct_decls: &HashSet<&str>,
    dtors: &DtorIndex<'a>,
) -> (HashSet<String>, bool) {
    let user: HashSet<&str> = funcs.iter().map(|f| f.name).collect();
    let reg_kinds: Vec<HashMap<&str, &str>> = funcs.iter().map(register_raw_kinds).collect();
    let fresh_per_fn: Vec<HashSet<&str>> = funcs.iter().map(|f| fresh_allocations(&f.body)).collect();
    let mut writers: HashSet<String> = HashSet::new();
    let mut has_writing_drop = false;
    loop {
        let mut changed = false;
        for (fi, f) in funcs.iter().enumerate() {
            let (name, body) = (f.name, &f.body);
            if writers.contains(name) {
                continue;
            }
            if body.iter().any(|ins| {
                instruction_writes(
                    ins,
                    globals,
                    struct_decls,
                    &user,
                    &writers,
                    &fresh_per_fn[fi],
                    &reg_kinds[fi],
                    dtors,
                    has_writing_drop,
                )
            }) {
                writers.insert(name.to_string());
                if dtors.all.contains(name) {
                    has_writing_drop = true;
                }
                changed = true;
            }
        }
        if !changed {
            return (writers, has_writing_drop);
        }
    }
}

/// the registers a function's own allocations land in: a field store into one
/// fills a fresh struct and can't drop anything
fn fresh_allocations<'a>(body: &[Vec<&'a str>]) -> HashSet<&'a str> {
    body.iter()
        .filter(|ins| {
            (ins[0] == "call" && ins.len() > 2 && ins[2] == "pith_struct_alloc")
                || (ins[0] == "tuple_stack" && ins.len() > 1)
        })
        .map(|ins| ins[1])
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn instruction_writes(
    ins: &[&str],
    globals: &HashSet<&str>,
    struct_decls: &HashSet<&str>,
    user: &HashSet<&str>,
    writers: &HashSet<String>,
    fresh: &HashSet<&str>,
    reg_kinds: &HashMap<&str, &str>,
    dtors: &DtorIndex<'_>,
    has_writing_drop: bool,
) -> bool {
    match ins[0] {
        "sstore" => ins.len() < 2 || !fresh.contains(ins[1]),
        "store" if ins.len() >= 2 => globals.contains(ins[1]),
        // a call through a function pointer or closure may run anything
        "calli" | "callc" => true,
        "call" | "rcall" => {
            let (callee, first_arg) = if ins[0] == "call" {
                (ins.get(2), ins.get(5).copied())
            } else {
                (ins.get(3), ins.get(6).copied())
            };
            let Some(callee) = callee else { return true };
            // an emitted release helper drops only its own argument unless a
            // registered destructor in this program writes storage
            if is_emitted_unshare(callee) || callee.contains(TUPLE_STACK_CASCADE) {
                return false;
            }
            if is_emitted_release(callee) {
                return has_writing_drop;
            }
            if user.contains(callee) {
                writers.contains(*callee)
            } else if runtime_ownership(callee).is_some() {
                let arg_kind = first_arg.and_then(|r| reg_kinds.get(r).copied());
                runtime_call_writes_with_drop(
                    callee,
                    has_writing_drop,
                    arg_kind,
                    &dtors.by_struct,
                    struct_decls,
                    writers,
                )
            } else {
                // a call the checker can't see into may do anything
                true
            }
        }
        _ => false,
    }
}

/// every borrowed loop variable read after an instruction in its loop body
/// that can drop the element it borrows
pub fn check_loop_borrows(lines: &[&str]) -> Vec<String> {
    let parsed = ParsedIr::parse(lines);
    check_loop_borrows_parsed(&parsed)
}

pub(super) fn check_loop_borrows_parsed(parsed: &ParsedIr<'_>) -> Vec<String> {
    let globals = &parsed.global_decls;
    let struct_decls = &parsed.struct_decls;
    let funcs = &parsed.funcs;
    let dtors = collect_dtors(funcs);
    let (writers, has_writing_drop) = storage_writers(funcs, globals, struct_decls, &dtors);
    let user: HashSet<&str> = funcs.iter().map(|f| f.name).collect();
    let mut problems = Vec::new();
    for f in funcs {
        let (name, body) = (f.name, &f.body);
        if f.borrows.is_empty() {
            continue;
        }
        let fresh = fresh_allocations(body);
        let reg_kinds = register_raw_kinds(f);
        for &(var, from) in &f.borrows {
            let Some(start) = body
                .iter()
                .position(|ins| ins[0] == "store" && ins.get(1) == Some(&var))
            else {
                continue;
            };
            // the loop's head is the label before the first read of its index;
            // the body runs from the variable's store to the jmp back there
            let fid = var
                .trim_start_matches(LOOPVAR_PREFIX)
                .split('_')
                .next()
                .unwrap_or("");
            let idx_slot = format!("{FOR_IDX_PREFIX}{fid}");
            let Some(head) = body
                .iter()
                .position(|ins| ins[0] == "load" && ins.get(2) == Some(&idx_slot.as_str()))
                .and_then(|i| body[..i].iter().rposition(|ins| ins[0] == "label"))
                .and_then(|i| body[i].get(1).copied())
            else {
                continue;
            };
            let Some(end) = body
                .iter()
                .rposition(|ins| ins[0] == "jmp" && ins.get(1) == Some(&head))
            else {
                continue;
            };
            if end <= start {
                continue;
            }
            let region = &body[start + 1..end];
            // Collect registers loaded from `var` anywhere in `region` (SSA
            // register names are unique per function, so a reg loaded from `var`
            // always holds the borrowed value).
            let loaded_regs: HashSet<&str> = region
                .iter()
                .filter(|ins| ins[0] == "load" && ins.len() >= 3 && ins[2] == var)
                .map(|ins| ins[1])
                .collect();
            let uses_borrowed_var_or_reg = |ins: &[&str], retained: &HashSet<&str>| -> bool {
                if ins[0] == "load" && ins.get(2) == Some(&var) {
                    return true;
                }
                if loaded_regs.is_empty() {
                    return false;
                }
                let is_borrowed = |op: &str| loaded_regs.contains(op) && !retained.contains(op);
                let operands: &[&str] = match ins[0] {
                    "call" | "calli" if ins.len() > 5 => &ins[5..],
                    "callc" if ins.len() >= 5 => {
                        return is_borrowed(ins[2])
                            || ins[5..].iter().any(|op| is_borrowed(op));
                    }
                    "salloc" if ins.len() > 4 => &ins[4..],
                    "rcall" if ins.len() > 6 => &ins[6..],
                    "store" if ins.len() >= 3 => &ins[2..3],
                    "sstore" if ins.len() >= 4 => &[ins[1], ins[3]],
                    "field" if ins.len() >= 3 => &ins[2..3],
                    "optval" if ins.len() >= 3 => &ins[2..3],
                    "concat" | "eq" | "neq" | "lt" | "gt" | "lte" | "gte" | "add" | "sub"
                    | "mul" | "div"
                        if ins.len() >= 4 =>
                    {
                        &ins[2..4]
                    }
                    "concatn" if ins.len() >= 4 => &ins[3..],
                    "appendn" if ins.len() >= 4 => &ins[3..],
                    "ret" if ins.len() >= 2 => &ins[1..2],
                    "ret2" if ins.len() >= 3 => &ins[2..3],
                    "brif" if ins.len() >= 2 => &ins[1..2],
                    _ => &[],
                };
                operands.iter().any(|op| is_borrowed(op))
            };
            // Forward dataflow over `region`'s CFG: propagate the index of a
            // reaching storage-writing instruction (`Option<usize>`), and also
            // compute must-retained loaded registers (registers retained BEFORE
            // any writer reaches them, which therefore hold their own count and
            // cannot dangle after a subsequent release/write).
            let mut label_pos: HashMap<&str, usize> = HashMap::new();
            for (idx, ins) in region.iter().enumerate() {
                if ins[0] == "label" && ins.len() >= 2 {
                    label_pos.insert(ins[1], idx);
                }
            }
            let rlen = region.len();
            let mut in_writer: Vec<Option<usize>> = vec![None; rlen];
            let mut reachable: Vec<bool> = vec![false; rlen];
            let mut must_retained: Vec<Option<HashSet<&str>>> = vec![None; rlen];
            if rlen > 0 {
                reachable[0] = true;
                must_retained[0] = Some(HashSet::new());
            }
            let mut changed = true;
            while changed {
                changed = false;
                for i in 0..rlen {
                    if !reachable[i] {
                        continue;
                    }
                    let ins = &region[i];
                    let out_w = in_writer[i].or_else(|| {
                        if instruction_writes(
                            ins,
                            globals,
                            struct_decls,
                            &user,
                            &writers,
                            &fresh,
                            &reg_kinds,
                            &dtors,
                            has_writing_drop,
                        ) {
                            Some(i)
                        } else {
                            None
                        }
                    });
                    let mut out_ret = must_retained[i].clone().unwrap_or_default();
                    if in_writer[i].is_none()
                        && ins[0] == "call"
                        && ins.len() >= 6
                        && ins[2].contains("retain")
                        && loaded_regs.contains(ins[5])
                    {
                        out_ret.insert(ins[5]);
                    }
                    let mut succs: [Option<usize>; 2] = [None, None];
                    match ins[0] {
                        "ret" | "ret2" => {}
                        "jmp" => {
                            if let Some(&t) = ins.get(1).and_then(|l| label_pos.get(l)) {
                                succs[0] = Some(t);
                            }
                        }
                        "brif" => {
                            if let Some(&t) = ins.get(2).and_then(|l| label_pos.get(l)) {
                                succs[0] = Some(t);
                            }
                            if let Some(&t) = ins.get(3).and_then(|l| label_pos.get(l)) {
                                succs[1] = Some(t);
                            }
                        }
                        _ => {
                            if i + 1 < rlen {
                                succs[0] = Some(i + 1);
                            }
                        }
                    }
                    for s in succs.into_iter().flatten() {
                        if !reachable[s] {
                            reachable[s] = true;
                            changed = true;
                        }
                        if in_writer[s].is_none() && out_w.is_some() {
                            in_writer[s] = out_w;
                            changed = true;
                        }
                        match &mut must_retained[s] {
                            None => {
                                must_retained[s] = Some(out_ret.clone());
                                changed = true;
                            }
                            Some(existing) => {
                                let before = existing.len();
                                existing.retain(|r| out_ret.contains(r));
                                if existing.len() != before {
                                    changed = true;
                                }
                            }
                        }
                    }
                }
            }
            let empty_set: HashSet<&str> = HashSet::new();
            for i in 0..rlen {
                if !reachable[i] {
                    continue;
                }
                if let Some(w) = in_writer[i] {
                    let retained = must_retained[i].as_ref().unwrap_or(&empty_set);
                    if uses_borrowed_var_or_reg(&region[i], retained) {
                        problems.push(format!(
                            "{name}: {var} borrows from {from}, and `{}` can drop the element before a later read",
                            region[w].join(" ")
                        ));
                        break;
                    }
                }
            }
        }
    }
    problems
}
