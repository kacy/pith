//! Borrowed variable safety analysis: loop variables and element bindings.

use super::ir::{Func, ParsedIr};
use super::{is_emitted_release, is_emitted_unshare, RETAINS};
use crate::ir_symbols::{FOR_IDX_PREFIX, FOR_ITER_PREFIX, LOOPVAR_PREFIX, TUPLE_STACK_CASCADE};
use crate::runtime_ownership::{runtime_ownership, ArgOwnership};
use std::collections::{HashMap, HashSet};

// ---- the borrow rule, first part: loop variables and element bindings ----
//
// a list loop's variable borrows its element (`mark borrow V FROM`) only when
// the emitter proved the body can't drop the element (ir_subtree_keeps_storage),
// which is the claim #1270 found wrong. this pass makes the same judgement from
// the IR alone: a function can drop a stored element when it writes a field or
// a global, changes a container, calls something the checker can't see, or
// calls a function that does. a borrowed variable read after such an
// instruction in its loop body may read an element that is gone.
//
// a binding such as `row := grid[i]` or `data := self.data` borrows the same
// way (ir_borrowed_element_binds) and is held to the same rule, from the
// binding to the end of the function. a list loop holds a count on what it
// walks; a binding, or a loop over a map's values (ir_for_map_borrows_values),
// has only the name it reads from, so giving that name another value, or
// releasing it, ends the borrow too.
//
// one binding needs no such walk (ir_field_lasts_the_call): a field of a
// parameter the function never stores to, when no store in the whole module
// writes a field of that name. the caller's count keeps the struct for the
// call, and the struct keeps the value. a store says which field it writes in
// the `mark sets FIELD` before it; one store without the mark, and no binding
// gets this rule.

/// Runtime calls that can drop a value a container holds: they evict an
/// element, overwrite a slot, or store a raw word over one. A push or an
/// insert of a new key only adds, so a borrowed element stays alive, and
/// `pith_list_set_scalar*` replaces a number or a bool, which nobody counts.
pub(super) const EVICTING_NAME_PARTS: &[&str] = &[
    "clear",
    "remove",
    "pop",
    "set_value",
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
/// indexed both as a set and by bare struct type name (`...___dtor_<Type>` or `__dtor_<Type>`).
struct DtorIndex<'a> {
    all: HashSet<&'a str>,
    by_struct: HashMap<&'a str, Vec<&'a str>>,
}

fn insert_dtor<'a>(
    by_struct: &mut HashMap<&'a str, Vec<&'a str>>,
    key: &'a str,
    dtor: &'a str,
) {
    let list = by_struct.entry(key).or_default();
    if !list.contains(&dtor) {
        list.push(dtor);
    }
}

fn collect_dtors<'a>(funcs: &[Func<'a>]) -> DtorIndex<'a> {
    let mut all: HashSet<&'a str> = HashSet::new();
    let mut by_struct: HashMap<&'a str, Vec<&'a str>> = HashMap::new();
    for f in funcs {
        let mut fnrefs: HashMap<&'a str, &'a str> = HashMap::new();
        for ins in &f.body {
            if ins[0] == "funcref" && ins.len() >= 3 {
                fnrefs.insert(ins[1], ins[2]);
            } else if ins[0] == "call" && ins.len() >= 7 && ins[2] == "pith_struct_set_dtor" {
                if let Some(&dtor) = fnrefs.get(ins[6]) {
                    all.insert(dtor);
                    let suffix = dtor
                        .rsplit_once("___dtor_")
                        .map(|(_, ty)| ty)
                        .or_else(|| dtor.strip_prefix("__dtor_"));
                    if let Some(ty) = suffix {
                        insert_dtor(&mut by_struct, ty, dtor);
                        if let Some((base, _)) = ty.split_once("__") {
                            insert_dtor(&mut by_struct, base, dtor);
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

fn strip_struct_prefix(k: &str) -> &str {
    k.strip_prefix("struct:").unwrap_or(k)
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
    let mut reg_source_slot: HashMap<&'a str, &'a str> = HashMap::new();
    let mut kinds: HashMap<&'a str, &'a str> = HashMap::new();

    for ins in &f.body {
        match ins[0] {
            "iconst" if ins.len() >= 3 && ins[2] == "0" => {
                zero_regs.insert(ins[1]);
            }
            "load" if ins.len() >= 3 => {
                reg_source_slot.insert(ins[1], ins[2]);
                if let Some(&k) = slot_kinds.get(ins[2]) {
                    kinds.insert(ins[1], k);
                }
            }
            "call" if ins.len() >= 4 => {
                let callee = ins[2];
                if matches!(callee, "pith_map_entries" | "pith_map_entries_borrowed") {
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
                    "pith_map_new_cstr_val"
                    | "pith_map_new_int_cstr_val"
                    | "pith_map_new_bytes_cstr_val" => "map_string",
                    "pith_set_new_i64" | "pith_set_new_int" => "set_int",
                    "pith_cstring_split_once" => "opt_pod",
                    _ => strip_struct_prefix(ins[3]),
                };
                if rk != "void" && rk != "unknown" {
                    kinds.insert(ins[1], rk);
                }
            }
            "rcall" if ins.len() >= 5 => {
                let rk = strip_struct_prefix(ins[4]);
                if rk != "void" && rk != "unknown" {
                    kinds.insert(ins[2], rk);
                }
            }
            "field" if ins.len() >= 5 => {
                let fk = strip_struct_prefix(ins[4]);
                if fk != "unknown" {
                    kinds.insert(ins[1], fk);
                }
            }
            _ => {}
        }
    }

    refine_map_get_opt_regs(&f.body, &map_get_opt_regs, &mut kinds);
    let pod_for_iters = collect_pod_for_iters(&f.raw_kinds, &mut slot_kinds);
    propagate_stored_container_kinds(
        &f.body,
        &zero_regs,
        &map_entries_regs,
        &pod_for_iters,
        &kinds,
        &mut slot_kinds,
    );
    refine_pod_map_slots(&f.body, &reg_source_slot, &mut slot_kinds);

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

/// Refine `map_get_opt` tuple boxes whose value field (offset 8) is a POD kind.
fn refine_map_get_opt_regs<'a>(
    body: &[Vec<&'a str>],
    map_get_opt_regs: &HashSet<&'a str>,
    kinds: &mut HashMap<&'a str, &'a str>,
) {
    if map_get_opt_regs.is_empty() {
        return;
    }
    let mut opt_val_pod: HashMap<&'a str, bool> = HashMap::new();
    for ins in body {
        if ins[0] == "field" && ins.len() >= 5 && ins[3] == "8" && map_get_opt_regs.contains(ins[2])
        {
            let ok = is_pod_kind(strip_struct_prefix(ins[4]));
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

/// Refine `__for_iter_<fid>` slots whose loop variables are all POD kinds.
fn collect_pod_for_iters<'a>(
    raw_kinds: &HashMap<&'a str, &'a str>,
    slot_kinds: &mut HashMap<&'a str, &'a str>,
) -> HashSet<&'a str> {
    let mut pod_for_iters: HashSet<&'a str> = HashSet::new();
    for (&slot, &rk) in raw_kinds {
        let Some(fid) = slot.strip_prefix("__for_iter_") else {
            continue;
        };
        let prefix = format!("{LOOPVAR_PREFIX}{fid}_");
        let mut found = false;
        let mut all_pod = true;
        for (&lv, &lvk) in raw_kinds {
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
    pod_for_iters
}

/// Propagate refined container kinds from stores into generic slots.
fn propagate_stored_container_kinds<'a>(
    body: &[Vec<&'a str>],
    zero_regs: &HashSet<&'a str>,
    map_entries_regs: &HashSet<&'a str>,
    pod_for_iters: &HashSet<&'a str>,
    kinds: &HashMap<&'a str, &'a str>,
    slot_kinds: &mut HashMap<&'a str, &'a str>,
) {
    let mut stored_kinds: HashMap<&'a str, Option<&'a str>> = HashMap::new();
    for ins in body {
        if ins[0] != "store" || ins.len() < 3 {
            continue;
        }
        let (slot, reg) = (ins[1], ins[2]);
        if zero_regs.contains(reg) {
            continue;
        }
        let rk = if map_entries_regs.contains(reg) && pod_for_iters.contains(slot) {
            Some("map_entries_pod")
        } else {
            kinds.get(reg).copied().filter(|k| {
                matches!(
                    *k,
                    "list_string"
                        | "list_pod"
                        | "set_int"
                        | "map_string"
                        | "map_entries_pod"
                        | "opt_pod"
                )
            })
        };
        match stored_kinds.get_mut(slot) {
            None => {
                stored_kinds.insert(slot, rk);
            }
            Some(prev) if *prev != rk => *prev = None,
            Some(_) => {}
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
}

/// Refine generic `map` slots whose values are observed by `map_get*` to be a
/// POD kind (maps in Pith are statically homogeneous).
fn refine_pod_map_slots<'a>(
    body: &[Vec<&'a str>],
    reg_source_slot: &HashMap<&'a str, &'a str>,
    slot_kinds: &mut HashMap<&'a str, &'a str>,
) {
    let mut map_slot_pod: HashMap<&'a str, bool> = HashMap::new();
    for ins in body {
        if ins[0] == "call"
            && ins.len() >= 6
            && matches!(
                ins[2],
                "map_get"
                    | "map_get_strict"
                    | "map_get_ikey_strict"
                    | "map_get_bkey_strict"
                    | "map_get_default"
                    | "map_get_default_ikey"
                    | "map_get_default_bkey"
            )
        {
            if let Some(&slot) = reg_source_slot.get(ins[5]) {
                if matches!(slot_kinds.get(slot).copied(), Some("map" | "map_int")) {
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
    writers: &HashSet<&str>,
) -> bool {
    if callee.contains("retain") {
        return false;
    }
    if callee.contains("release") {
        if !has_writing_drop || callee.contains("cstring") || callee.contains("bytes") {
            return false;
        }
        // Releasing a list/set/map whose elements are POD scalars/strings/bytes
        // can never run a Drop destructor. Note: `map_int` denotes integer keys
        // with an arbitrary value type `V`, so it is NOT POD-valued unless
        // refined to `map_string` from its constructor or getters.
        if callee.contains("list_release")
            || callee.contains("set_release")
            || callee.contains("map_release")
        {
            if matches!(
                arg_raw_kind,
                Some("list_string" | "list_pod" | "set_int" | "map_string")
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
    // A byte buffer holds raw bytes and no counted value, so nothing done to
    // one can drop a stored value.
    if callee.starts_with("byte_buffer_") {
        return false;
    }
    EVICTING_NAME_PARTS.iter().any(|p| callee.contains(p))
}

/// The registers a function's own allocations land in: a field store into one
/// fills a fresh struct and can't drop anything.
fn fresh_allocations<'a>(body: &[Vec<&'a str>]) -> HashSet<&'a str> {
    body.iter()
        .filter(|ins| {
            (ins[0] == "call" && ins.len() > 2 && ins[2] == "pith_struct_alloc")
                || (ins[0] == "tuple_stack" && ins.len() > 1)
        })
        .map(|ins| ins[1])
        .collect()
}

/// Whole-module storage-write fixed point, computed once per `ParsedIr` and
/// reused across every loop-borrow check.
struct WriteAnalysis<'a, 'p> {
    parsed: &'p ParsedIr<'a>,
    dtors: DtorIndex<'a>,
    writers: HashSet<&'a str>,
    has_writing_drop: bool,
    reg_kinds: Vec<HashMap<&'a str, &'a str>>,
    fresh_per_fn: Vec<HashSet<&'a str>>,
    /// Every field the module writes in a struct that already exists, or
    /// `None` when a store doesn't say which field it writes.
    written_fields: Option<HashSet<&'a str>>,
}

/// True when `__tuple_stack_cascade_<sig>[_mN]` only releases leaf/non-Drop
/// kinds (`0` scalar, `s` string, `b` bytes, `y` sync). Its body zeroes its
/// own dead stack-tuple slots and cannot invoke any user `Drop`.
fn tuple_stack_cascade_is_pod_only(callee: &str) -> bool {
    let Some(pos) = callee.find(TUPLE_STACK_CASCADE) else {
        return false;
    };
    let rest = &callee[pos + TUPLE_STACK_CASCADE.len()..];
    let sig = rest.split('_').next().unwrap_or("");
    !sig.is_empty() && sig.bytes().all(|b| matches!(b, b'0' | b's' | b'b' | b'y'))
}

impl<'a, 'p> WriteAnalysis<'a, 'p> {
    fn build(parsed: &'p ParsedIr<'a>) -> Self {
        let dtors = collect_dtors(&parsed.funcs);
        let reg_kinds = parsed.funcs.iter().map(register_raw_kinds).collect();
        let fresh_per_fn = parsed
            .funcs
            .iter()
            .map(|f| fresh_allocations(&f.body))
            .collect::<Vec<_>>();
        let written_fields = written_fields(&parsed.funcs, &fresh_per_fn);
        let mut analysis = Self {
            parsed,
            dtors,
            writers: HashSet::new(),
            has_writing_drop: false,
            reg_kinds,
            fresh_per_fn,
            written_fields,
        };
        loop {
            let mut changed = false;
            for (fi, f) in parsed.funcs.iter().enumerate() {
                if analysis.writers.contains(f.name) {
                    continue;
                }
                // Compiler-emitted Result unshare and cascade helpers only zero
                // their own dead tuple slots and release payload fields; they
                // cannot write live storage unless a user `Drop` writes storage
                // (already tracked via `has_writing_drop`).
                if is_emitted_unshare(f.name) {
                    continue;
                }
                if f.name.contains(TUPLE_STACK_CASCADE) {
                    if !tuple_stack_cascade_is_pod_only(f.name) && analysis.has_writing_drop {
                        analysis.writers.insert(f.name);
                        changed = true;
                    }
                    continue;
                }
                if is_emitted_release(f.name) {
                    if analysis.has_writing_drop {
                        analysis.writers.insert(f.name);
                        changed = true;
                    }
                    continue;
                }
                if f.body.iter().any(|ins| analysis.instruction_writes(fi, ins)) {
                    analysis.writers.insert(f.name);
                    if analysis.dtors.all.contains(f.name) {
                        analysis.has_writing_drop = true;
                    }
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        analysis
    }

    fn instruction_writes(&self, fi: usize, ins: &[&str]) -> bool {
        match ins[0] {
            "sstore" => ins.len() < 2 || !self.fresh_per_fn[fi].contains(ins[1]),
            "store" if ins.len() >= 2 => self.parsed.global_decls.contains(ins[1]),
            // A call through a function pointer or closure may run anything.
            "calli" | "callc" => true,
            "call" | "rcall" => {
                let (callee, first_arg) = if ins[0] == "call" {
                    (ins.get(2), ins.get(5).copied())
                } else {
                    (ins.get(3), ins.get(6).copied())
                };
                let Some(&callee) = callee else { return true };
                // An emitted release helper (including stack-allocated result/optional
                // cascades) drops only its own argument unless a registered destructor
                // in this program writes storage.
                if is_emitted_unshare(callee) {
                    return false;
                }
                if callee.contains(TUPLE_STACK_CASCADE) {
                    return !tuple_stack_cascade_is_pod_only(callee) && self.has_writing_drop;
                }
                if is_emitted_release(callee) {
                    return self.has_writing_drop;
                }
                if self.parsed.user_funcs.contains(callee) {
                    self.writers.contains(callee)
                } else if runtime_ownership(callee).is_some() {
                    let arg_kind = first_arg.and_then(|r| self.reg_kinds[fi].get(r).copied());
                    runtime_call_writes_with_drop(
                        callee,
                        self.has_writing_drop,
                        arg_kind,
                        &self.dtors.by_struct,
                        &self.parsed.struct_decls,
                        &self.writers,
                    )
                } else {
                    // A call the checker can't see into may do anything.
                    true
                }
            }
            _ => false,
        }
    }

    /// Whether `var` holds nothing but fields of the parameter `from` that
    /// last the whole call.
    fn lasts_the_call(&self, f: &Func<'a>, var: &str, from: &str) -> bool {
        let mut stored = stores_to(f, var).peekable();
        stored.peek().is_some()
            && stored.all(|value| {
                f.body.iter().any(|ins| {
                    ins[0] == "field" && ins.get(1) == Some(&value) && self.field_lasts(f, ins, Some(from))
                })
            })
    }

    /// Whether the value that `field` reads stays put for the whole call: it is
    /// read from a parameter (`from`, when given) that `f` never stores to,
    /// under a name no store in the module writes.
    fn field_lasts(&self, f: &Func<'a>, field: &[&str], from: Option<&str>) -> bool {
        let (Some(written), Some(obj), Some(name)) = (&self.written_fields, field.get(2), field.get(5)) else {
            return false;
        };
        !written.contains(name)
            && f.body.iter().any(|ins| {
                ins[0] == "load"
                    && ins.len() >= 3
                    && ins[1] == *obj
                    && from.is_none_or(|from| ins[2] == from)
                    && f.params.contains(&ins[2])
                    && stores_to(f, ins[2]).next().is_none()
            })
    }
}

/// The values `f` stores in the slot `slot`.
fn stores_to<'f, 'a>(f: &'f Func<'a>, slot: &'f str) -> impl Iterator<Item = &'a str> + 'f {
    f.body
        .iter()
        .filter(move |ins| ins[0] == "store" && ins.len() >= 3 && ins[1] == slot)
        .map(|ins| ins[2])
}

/// The fields written by the stores of `funcs` into structs that already
/// exist, or `None` when one of them has no `mark sets`. The helpers the
/// emitter makes to take a dead value apart don't count: nothing reads the
/// value after them.
fn written_fields<'a>(
    funcs: &[Func<'a>],
    fresh_per_fn: &[HashSet<&'a str>],
) -> Option<HashSet<&'a str>> {
    let mut written = HashSet::new();
    for (f, fresh) in funcs.iter().zip(fresh_per_fn) {
        if is_emitted_unshare(f.name) || is_emitted_release(f.name) || f.name.contains(TUPLE_STACK_CASCADE) {
            continue;
        }
        for (i, ins) in f.body.iter().enumerate() {
            if ins[0] == "sstore" && !ins.get(1).is_some_and(|obj| fresh.contains(obj)) {
                written.insert(*f.sets.get(&i)?);
            }
        }
    }
    Some(written)
}

/// Every borrowed loop variable read after an instruction in its loop body
/// that can drop the element it borrows.
pub fn check_loop_borrows(lines: &[&str]) -> Vec<String> {
    let parsed = ParsedIr::parse(lines);
    check_loop_borrows_parsed(&parsed)
}

pub(super) fn check_loop_borrows_parsed(parsed: &ParsedIr<'_>) -> Vec<String> {
    let analysis = WriteAnalysis::build(parsed);
    let mut problems = Vec::new();
    for (fi, f) in parsed.funcs.iter().enumerate() {
        // code generation relies on this word (docs/ir-contract.md)
        for ins in f.body.iter().filter(|ins| ins[0] == "field" && ins.get(6) == Some(&"lasts")) {
            if !analysis.field_lasts(f, ins, None) {
                problems.push(format!("{}: `{}` claims a value that may not last the call", f.name, ins.join(" ")));
            }
        }
        if f.borrows.is_empty() {
            continue;
        }
        for &(var, from) in &f.borrows {
            let is_loop_var = var.starts_with(LOOPVAR_PREFIX);
            if !is_loop_var && analysis.lasts_the_call(f, var, from) {
                continue;
            }
            let region = if is_loop_var {
                find_loop_body_region(&f.body, var)
            } else {
                find_binding_region(&f.body, var)
            };
            let Some(region) = region else {
                continue;
            };
            // a list loop holds a count on what it walks, in a slot of its own.
            // any other source is kept alive by its name alone
            let source = (!from.starts_with(FOR_ITER_PREFIX)).then(|| Source {
                name: from,
                in_list_or_field: !is_loop_var && reads_list_or_field(&f.body, var),
            });
            if let Some(w) = find_dropping_writer_before_use(&analysis, fi, region, var, source) {
                problems.push(format!(
                    "{}: {var} borrows from {from}, and `{}` can drop the element before a later read",
                    f.name,
                    region[w].join(" ")
                ));
            }
        }
    }
    problems
}

/// Slice `body` to the loop body instructions strictly between the initial store
/// of borrowed loop variable `var` and the backedge `jmp` to the loop header.
fn find_loop_body_region<'a, 'b>(body: &'b [Vec<&'a str>], var: &str) -> Option<&'b [Vec<&'a str>]> {
    let start = body
        .iter()
        .position(|ins| ins[0] == "store" && ins.get(1) == Some(&var))?;
    // The loop's head is the label before the first read of its index;
    // the body runs from the variable's store to the jmp back there.
    let fid = var
        .trim_start_matches(LOOPVAR_PREFIX)
        .split('_')
        .next()
        .unwrap_or("");
    let idx_slot = format!("{FOR_IDX_PREFIX}{fid}");
    let head = body
        .iter()
        .position(|ins| ins[0] == "load" && ins.get(2) == Some(&idx_slot.as_str()))
        .and_then(|i| body[..i].iter().rposition(|ins| ins[0] == "label"))
        .and_then(|i| body[i].get(1).copied())?;
    let end = body
        .iter()
        .rposition(|ins| ins[0] == "jmp" && ins.get(1) == Some(&head))?;
    (end > start).then_some(&body[start + 1..end])
}

/// What follows the store of a borrowed binding. The name is bound in one
/// place, so a jump back out of this region meets that store again before any
/// other read.
fn find_binding_region<'a, 'b>(body: &'b [Vec<&'a str>], var: &str) -> Option<&'b [Vec<&'a str>]> {
    let bound = body
        .iter()
        .position(|ins| ins[0] == "store" && ins.get(1) == Some(&var))?;
    body.get(bound + 1..)
}

/// Where a borrowed binding's value lives.
#[derive(Clone, Copy)]
struct Source<'a> {
    /// The name it is read from, which alone keeps the holder alive.
    name: &'a str,
    /// Whether the holder is a list or a struct, out of reach of a write to a
    /// map: what a map gives up is a count of its own.
    in_list_or_field: bool,
}

/// Whether the value stored to `var` was read out of a list or a struct field.
fn reads_list_or_field(body: &[Vec<&str>], var: &str) -> bool {
    let stored = body
        .iter()
        .find(|ins| ins[0] == "store" && ins.get(1) == Some(&var))
        .and_then(|ins| ins.get(2));
    body.iter().any(|ins| match ins[0] {
        "field" => ins.get(1) == stored,
        "call" => ins.get(1) == stored && ins.get(2).is_some_and(|c| c.starts_with("pith_list_get")),
        _ => false,
    })
}

/// Whether `ins` is a runtime call on a map.
fn is_map_call(ins: &[&str]) -> bool {
    ins[0] == "call"
        && ins.get(2).is_some_and(|callee| {
            let bare = callee.strip_prefix("pith_").unwrap_or(callee);
            bare.starts_with("map_") && runtime_ownership(callee).is_some()
        })
}

/// Whether `ins` gives up what the name `source` held: a store of another
/// value, or a release of the value loaded from it.
fn gives_up_source(ins: &[&str], source: &str, from_source: &HashSet<&str>) -> bool {
    match ins[0] {
        "store" => ins.get(1) == Some(&source),
        "call" if ins.len() >= 6 => {
            (ins[2].contains("release") || is_emitted_release(ins[2])) && from_source.contains(ins[5])
        }
        _ => false,
    }
}

fn inst_uses_borrowed(
    ins: &[&str],
    borrowed_slots: &HashSet<&str>,
    borrowed_regs: &HashSet<&str>,
    retained: &HashSet<&str>,
) -> bool {
    if ins[0] == "load"
        && ins
            .get(2)
            .is_some_and(|slot| borrowed_slots.contains(slot))
    {
        return true;
    }
    if borrowed_regs.is_empty() {
        return false;
    }
    let is_borrowed = |op: &str| borrowed_regs.contains(op) && !retained.contains(op);
    let operands: &[&str] = match ins[0] {
        "call" | "calli" if ins.len() > 5 => &ins[5..],
        "callc" if ins.len() >= 5 => {
            return is_borrowed(ins[2]) || ins[5..].iter().any(|op| is_borrowed(op));
        }
        "salloc" if ins.len() > 4 => &ins[4..],
        "rcall" if ins.len() > 6 => &ins[6..],
        "store" if ins.len() >= 3 => &ins[2..3],
        "sstore" if ins.len() >= 4 => &[ins[1], ins[3]],
        "field" | "optval" | "optflag" if ins.len() >= 3 => &ins[2..3],
        "concat" | "eq" | "neq" | "lt" | "gt" | "lte" | "gte" | "add" | "sub" | "mul" | "div"
            if ins.len() >= 4 =>
        {
            &ins[2..4]
        }
        "concatn" | "appendn" if ins.len() >= 4 => &ins[3..],
        "ret" | "brif" if ins.len() >= 2 => &ins[1..2],
        "ret2" if ins.len() >= 3 => &ins[2..3],
        _ => &[],
    };
    operands.iter().any(|op| is_borrowed(op))
}

/// Forward CFG dataflow over `region`: returns the index of a reaching
/// storage-writing instruction if any unretained read of `var` (or any local
/// alias / register holding an unretained copy of `var`) is reachable after it.
/// `source` says where a binding's value lives, and is `None` for a loop
/// variable, whose loop holds a count on what it walks.
fn find_dropping_writer_before_use<'a>(
    analysis: &WriteAnalysis<'a, '_>,
    fi: usize,
    region: &[Vec<&'a str>],
    var: &'a str,
    source: Option<Source<'_>>,
) -> Option<usize> {
    let from_source: HashSet<&str> = region
        .iter()
        .filter(|ins| ins[0] == "load" && ins.len() >= 3 && Some(ins[2]) == source.map(|s| s.name))
        .map(|ins| ins[1])
        .collect();
    let drops = |ins: &[&str]| {
        let Some(source) = source else {
            return analysis.instruction_writes(fi, ins);
        };
        // a displaced map value could still run a `Drop` that writes anywhere.
        // every value of a map has the kind of the one going in
        let plain_value = ins
            .get(7)
            .and_then(|value| analysis.reg_kinds[fi].get(value))
            .is_some_and(|kind| is_pod_kind(kind));
        let misses = source.in_list_or_field
            && is_map_call(ins)
            && (plain_value || !analysis.has_writing_drop);
        (analysis.instruction_writes(fi, ins) && !misses)
            || gives_up_source(ins, source.name, &from_source)
    };
    let label_pos: HashMap<&str, usize> = region
        .iter()
        .enumerate()
        .filter(|(_, ins)| ins[0] == "label" && ins.len() >= 2)
        .map(|(idx, ins)| (ins[1], idx))
        .collect();

    let rlen = region.len();
    let mut in_writer: Vec<Option<usize>> = vec![None; rlen];
    let mut reachable: Vec<bool> = vec![false; rlen];
    let mut must_retained: Vec<Option<HashSet<&'a str>>> = vec![None; rlen];
    let mut may_borrowed_slots: Vec<HashSet<&'a str>> = vec![HashSet::new(); rlen];
    let mut may_borrowed_regs: Vec<HashSet<&'a str>> = vec![HashSet::new(); rlen];
    if rlen > 0 {
        reachable[0] = true;
        must_retained[0] = Some(HashSet::new());
        may_borrowed_slots[0].insert(var);
    }

    let mut changed = true;
    while changed {
        changed = false;
        for i in 0..rlen {
            if !reachable[i] {
                continue;
            }
            let ins = &region[i];
            let out_w = in_writer[i].or_else(|| drops(ins).then_some(i));
            let mut out_ret = must_retained[i].clone().unwrap_or_default();
            let mut out_slots = may_borrowed_slots[i].clone();
            let mut out_regs = may_borrowed_regs[i].clone();

            match ins[0] {
                "load" if ins.len() >= 3 => {
                    if out_slots.contains(ins[2]) {
                        out_regs.insert(ins[1]);
                    } else {
                        out_regs.remove(ins[1]);
                    }
                    out_ret.remove(ins[1]);
                }
                "store" if ins.len() >= 3 => {
                    if out_regs.contains(ins[2]) && !out_ret.contains(ins[2]) {
                        out_slots.insert(ins[1]);
                    } else if ins[1] != var {
                        out_slots.remove(ins[1]);
                    }
                }
                "call" if ins.len() >= 5 => {
                    let callee = ins[2];
                    if ins.len() >= 6 && RETAINS.contains(&callee) {
                        if in_writer[i].is_none() {
                            out_ret.insert(ins[5]);
                        }
                    } else if ins.len() >= 6
                        && (callee.contains("release")
                            || is_emitted_release(callee)
                            || is_emitted_unshare(callee)
                            || callee.contains(TUPLE_STACK_CASCADE))
                    {
                        out_ret.remove(ins[5]);
                    } else if !analysis.parsed.user_funcs.contains(callee) {
                        if let Some(row) = runtime_ownership(callee) {
                            let args = &ins[5..];
                            for (idx, arg_own) in row.args.iter().enumerate() {
                                if *arg_own == ArgOwnership::Consume {
                                    if let Some(&arg) = args.get(idx) {
                                        out_ret.remove(arg);
                                    }
                                }
                            }
                        }
                    }
                    out_regs.remove(ins[1]);
                    out_ret.remove(ins[1]);
                }
                "rcall" if ins.len() >= 6 => {
                    let callee = ins[3];
                    if !analysis.parsed.user_funcs.contains(callee) {
                        if let Some(row) = runtime_ownership(callee) {
                            let args = &ins[6..];
                            for (idx, arg_own) in row.args.iter().enumerate() {
                                if *arg_own == ArgOwnership::Consume {
                                    if let Some(&arg) = args.get(idx) {
                                        out_ret.remove(arg);
                                    }
                                }
                            }
                        }
                    }
                    out_regs.remove(ins[1]);
                    out_ret.remove(ins[1]);
                    out_regs.remove(ins[2]);
                    out_ret.remove(ins[2]);
                }
                "sstore" if ins.len() >= 4 => {
                    out_ret.remove(ins[3]);
                }
                "salloc" if ins.len() >= 4 => {
                    for &arg in &ins[4..] {
                        out_ret.remove(arg);
                    }
                    out_regs.remove(ins[1]);
                    out_ret.remove(ins[1]);
                }
                "appendn" if ins.len() >= 4 => {
                    out_ret.remove(ins[3]);
                    out_regs.remove(ins[1]);
                    out_ret.remove(ins[1]);
                }
                "label" | "jmp" | "brif" | "ret" | "ret2" | "mark" | "loc" | "param" => {}
                _ => {
                    if ins.len() >= 2 {
                        out_regs.remove(ins[1]);
                        out_ret.remove(ins[1]);
                    }
                }
            }

            let succs = region_succs(ins, i, rlen, &label_pos);
            for s in succs.into_iter().flatten() {
                if !reachable[s] {
                    reachable[s] = true;
                    changed = true;
                }
                if in_writer[s].is_none() && out_w.is_some() {
                    in_writer[s] = out_w;
                    changed = true;
                }
                for &slot in &out_slots {
                    if may_borrowed_slots[s].insert(slot) {
                        changed = true;
                    }
                }
                for &reg in &out_regs {
                    if may_borrowed_regs[s].insert(reg) {
                        changed = true;
                    }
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
            if inst_uses_borrowed(
                &region[i],
                &may_borrowed_slots[i],
                &may_borrowed_regs[i],
                retained,
            ) {
                return Some(w);
            }
        }
    }
    None
}

fn region_succs(
    ins: &[&str],
    i: usize,
    rlen: usize,
    label_pos: &HashMap<&str, usize>,
) -> [Option<usize>; 2] {
    match ins[0] {
        "ret" | "ret2" => [None, None],
        "jmp" => [ins.get(1).and_then(|l| label_pos.get(l)).copied(), None],
        "brif" => [
            ins.get(2).and_then(|l| label_pos.get(l)).copied(),
            ins.get(3).and_then(|l| label_pos.get(l)).copied(),
        ],
        _ => [(i + 1 < rlen).then_some(i + 1), None],
    }
}
