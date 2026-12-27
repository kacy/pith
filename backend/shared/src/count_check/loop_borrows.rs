//! Borrowed variable safety analysis: loop variables and element bindings.

use super::ir::{operands, Func, ParsedIr};
use super::{is_emitted_release, is_emitted_unshare, RETAINS};
use crate::ir_symbols::{FOR_IDX_PREFIX, FOR_ITER_PREFIX, LOOPVAR_PREFIX, TUPLE_STACK_CASCADE};
use crate::runtime_ownership::{runtime_ownership, ArgOwnership};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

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
// what counts is where the element lives. a value in a list whose owner this
// function keeps is dropped only when something takes it out of a list, so a
// write to a field or a map can't end that borrow (`Places`).
//
// a binding such as `row := grid[i]` or `data := self.data` borrows the same
// way (ir_borrowed_element_binds) and is held to the same rule, from the
// binding to the end of the function. the names that keep the storage alive end
// the borrow too when they get another value or are released.
//
// one binding needs no such walk (ir_field_lasts_the_call): a field of a
// parameter the function never stores to, when no store in the whole module
// writes a field of that name. the caller's count keeps the struct for the
// call, and the struct keeps the value. a store says which field it writes in
// the `mark sets FIELD KIND` before it; one store without the mark, and no binding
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

/// The places a function can take a stored value out of, as bits.
pub(super) type Places = u8;
/// A field of a struct, a global, a threadlocal, or what a closure captured.
const FIELD: Places = 1;
const LIST: Places = 2;
/// A map or a set.
const MAP: Places = 4;
/// All of them, and whatever else may hold a value.
const ANYWHERE: Places = FIELD | LIST | MAP;

/// Where a runtime call can take a value out of a container, apart from what
/// the destructor of that value does.
pub(super) fn evicts_from(callee: &str) -> Places {
    // a byte buffer holds raw bytes and no counted value
    if callee.starts_with("byte_buffer_") || !EVICTING_NAME_PARTS.iter().any(|p| callee.contains(p)) {
        return 0;
    }
    let name = callee.strip_prefix("pith_").unwrap_or(callee);
    if name.starts_with("list_") {
        LIST
    } else if name.starts_with("map_") || name.starts_with("set_") {
        MAP
    } else if name.starts_with("tls_set") || name.starts_with("closure_set_env") {
        FIELD
    } else {
        ANYWHERE
    }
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

/// The kind of each register in a function, where the IR says it: whether a
/// release of the value can run a destructor depends on it.
fn register_raw_kinds<'a>(f: &Func<'a>) -> HashMap<&'a str, &'a str> {
    let mut kinds: HashMap<&'a str, &'a str> = HashMap::new();
    for ins in &f.body {
        let (reg, kind) = match ins[0] {
            "load" if ins.len() >= 3 => (ins[1], f.raw_kinds.get(ins[2]).copied()),
            "call" if ins.len() >= 4 => (ins[1], Some(ins[3])),
            "rcall" if ins.len() >= 5 => (ins[2], Some(ins[4])),
            "field" if ins.len() >= 5 => (ins[1], Some(ins[4])),
            _ => continue,
        };
        if let Some(kind) = kind.map(strip_struct_prefix).filter(|k| !matches!(*k, "void" | "unknown")) {
            kinds.insert(reg, kind);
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
            | "map"
            | "map_int"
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

/// What each function of a module can take values out of, computed once per
/// `ParsedIr` and reused across every loop-borrow check.
struct WriteAnalysis<'a, 'p> {
    parsed: &'p ParsedIr<'a>,
    dtors: DtorIndex<'a>,
    writes: HashMap<&'a str, Places>,
    /// What the module's destructors can, all together.
    dtor_writes: Places,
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
            writes: HashMap::new(),
            dtor_writes: 0,
            reg_kinds,
            fresh_per_fn,
            written_fields,
        };
        let mut changed = true;
        while changed {
            changed = false;
            for (fi, f) in parsed.funcs.iter().enumerate() {
                let writes = analysis.function_writes(fi, f);
                let known = analysis.writes.entry(f.name).or_default();
                if *known | writes != *known {
                    *known |= writes;
                    changed = true;
                    if analysis.dtors.all.contains(f.name) {
                        analysis.dtor_writes |= writes;
                    }
                }
            }
        }
        analysis
    }

    fn function_writes(&self, fi: usize, f: &Func<'a>) -> Places {
        self.helper_writes(f.name)
            .unwrap_or_else(|| (0..f.body.len()).fold(0, |all, at| all | self.writes_at(fi, at)))
    }

    /// What a helper of the emitter's can, or `None` for any other function. A
    /// helper takes its own argument apart, which only runs destructors.
    fn helper_writes(&self, name: &str) -> Option<Places> {
        if is_emitted_unshare(name) || tuple_stack_cascade_is_pod_only(name) {
            Some(0)
        } else if name.contains(TUPLE_STACK_CASCADE) || is_emitted_release(name) {
            Some(self.dtor_writes)
        } else {
            None
        }
    }

    /// Where the instruction at `at` in function `fi` can take a value out of.
    fn writes_at(&self, fi: usize, at: usize) -> Places {
        let f = &self.parsed.funcs[fi];
        let ins = &f.body[at];
        let is_known = |set: &HashSet<&str>| ins.get(1).is_some_and(|name| set.contains(name));
        match ins[0] {
            // a number over a number drops nothing
            "sstore" if is_known(&self.fresh_per_fn[fi]) || f.plain_sets.contains(&at) => 0,
            "sstore" => FIELD,
            "store" if is_known(&self.parsed.global_decls) => FIELD,
            // a call through a function pointer or a closure may run anything
            "calli" | "callc" => ANYWHERE,
            "call" => self.call_writes(fi, ins.get(2).copied(), ins.get(5..).unwrap_or(&[])),
            "rcall" => self.call_writes(fi, ins.get(3).copied(), ins.get(6..).unwrap_or(&[])),
            _ => 0,
        }
    }

    fn call_writes(&self, fi: usize, callee: Option<&str>, args: &[&str]) -> Places {
        let Some(callee) = callee else {
            return ANYWHERE;
        };
        if let Some(writes) = self.helper_writes(callee) {
            return writes;
        }
        if self.parsed.user_funcs.contains(callee) {
            return self.writes.get(callee).copied().unwrap_or(0);
        }
        // a call the checker can't see into may do anything
        if runtime_ownership(callee).is_none() {
            return ANYWHERE;
        }
        if callee.contains("retain") {
            return 0;
        }
        let kind_of = |at: usize| args.get(at).and_then(|arg| self.reg_kinds[fi].get(arg).copied());
        if callee.contains("release") {
            let elements = args.first().and_then(|arg| self.parsed.funcs[fi].holds.get(arg));
            return match elements {
                Some(kind) if callee.contains("list_release") => self.drop_writes(kind),
                _ => self.release_writes(callee, kind_of(0)),
            };
        }
        match evicts_from(callee) {
            0 => 0,
            // every value of a container has the kind of the one going in
            places if kind_of(2).is_some_and(is_pod_kind) => places,
            places => places | self.dtor_writes,
        }
    }

    /// What the destructors that a release of a value of `kind` can run may do.
    fn release_writes(&self, callee: &str, kind: Option<&str>) -> Places {
        if callee.contains("cstring") || callee.contains("bytes") {
            return 0;
        }
        // strings and numbers have no destructor. the keys of a `map_int` are
        // numbers too, but its values may be anything
        if matches!(kind, Some("list_string" | "set_int")) {
            return 0;
        }
        if callee != "pith_struct_release" {
            return self.dtor_writes;
        }
        kind.map_or(self.dtor_writes, |kind| self.drop_writes(kind))
    }

    /// What dropping a value of `ty` may do.
    fn drop_writes(&self, ty: &str) -> Places {
        if is_pod_kind(ty) {
            return 0;
        }
        if !is_concrete_struct_name(ty) {
            return self.dtor_writes;
        }
        let ty_base = ty.split('[').next().unwrap_or(ty);
        let ty_bare = ty_base.rsplit('.').next().unwrap_or(ty_base);
        if let Some(dtors) = [ty, ty_base, ty_bare].iter().find_map(|name| self.dtors.by_struct.get(name)) {
            return dtors.iter().fold(0, |all, d| all | self.writes.get(d).copied().unwrap_or(0));
        }
        // Interface values have no `struct` declaration and no statically
        // named destructor, so releasing one can invoke any concrete
        // implementor's writing Drop.
        let declared = &self.parsed.struct_decls;
        if declared.is_empty() || declared.contains(ty_base) || declared.contains(ty_bare) {
            0
        } else {
            self.dtor_writes
        }
    }

    /// Where the value that `f` stores in `var` lives, traced back through the
    /// reads it came from.
    fn home_of(&self, f: &Func<'a>, var: &'a str) -> Home<'a> {
        let mut home = Home::default();
        let mut regs: Vec<&'a str> = stores_to(f, var).collect();
        // slots have names and registers have numbers, so one set does for both
        let mut seen = HashSet::from([var]);
        while let Some(reg) = regs.pop() {
            if !seen.insert(reg) {
                continue;
            }
            let mut makers = f.body.iter().filter(|ins| makes(ins, reg)).peekable();
            if makers.peek().is_none() {
                home.places = ANYWHERE;
            }
            for ins in makers {
                match ins[0] {
                    // a null or a literal
                    "iconst" | "strref" => {}
                    "field" if ins.len() > 2 => {
                        home.places |= FIELD;
                        regs.push(ins[2]);
                    }
                    "call" if ins.len() > 5 && ins[2].starts_with("pith_list_get") => {
                        home.places |= LIST;
                        regs.push(ins[5]);
                    }
                    "load" if ins.len() > 2 => {
                        let slot = ins[2];
                        if self.parsed.global_decls.contains(slot) {
                            home.places |= FIELD;
                            home.keepers.insert(slot);
                        } else if f.owns.contains(slot) || f.params.contains(&slot) {
                            home.keepers.insert(slot);
                        } else if seen.insert(slot) {
                            let before = regs.len();
                            regs.extend(stores_to(f, slot));
                            if regs.len() == before {
                                home.places = ANYWHERE;
                            }
                        }
                    }
                    _ => home.places = ANYWHERE,
                }
            }
        }
        home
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

/// Where a borrowed value lives.
#[derive(Default)]
struct Home<'a> {
    places: Places,
    /// The names that keep it alive there: each holds a count, or is a
    /// parameter, whose count is the caller's.
    keepers: HashSet<&'a str>,
}

/// Whether `ins` gives the register `reg` its value.
fn makes(ins: &[&str], reg: &str) -> bool {
    match ins[0] {
        "store" | "sstore" | "label" | "jmp" | "brif" | "ret" | "ret2" | "param" => false,
        "rcall" => ins.get(1) == Some(&reg) || ins.get(2) == Some(&reg),
        _ => ins.get(1) == Some(&reg),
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
            let mut home = analysis.home_of(f, var);
            if !from.starts_with(FOR_ITER_PREFIX) {
                home.keepers.insert(from);
                // the entries that a map's loop walks have no count of the values
                if is_loop_var {
                    home.places = ANYWHERE;
                }
            }
            if let Some(w) = find_dropping_writer_before_use(&analysis, fi, region, var, &home) {
                problems.push(format!(
                    "{}: {var} borrows from {from}, and `{}` can drop the element before a later read",
                    f.name,
                    f.body[w].join(" ")
                ));
            }
        }
    }
    problems
}

/// The loop body instructions strictly between the initial store of borrowed
/// loop variable `var` and the backedge `jmp` to the loop header.
fn find_loop_body_region(body: &[Vec<&str>], var: &str) -> Option<Range<usize>> {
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
    (start < end).then_some(start + 1..end)
}

/// What follows the store of a borrowed binding. The name is bound in one
/// place, so a jump back out of this region meets that store again before any
/// other read.
fn find_binding_region(body: &[Vec<&str>], var: &str) -> Option<Range<usize>> {
    let bound = body
        .iter()
        .position(|ins| ins[0] == "store" && ins.get(1) == Some(&var))?;
    Some(bound + 1..body.len())
}

/// Whether `ins` gives up what one of `keepers` held: a store of another value,
/// or a release of the value loaded from it.
fn gives_up_keeper(ins: &[&str], keepers: &HashSet<&str>, from_keeper: &HashSet<&str>) -> bool {
    match ins[0] {
        "store" => ins.get(1).is_some_and(|slot| keepers.contains(slot)),
        "call" if ins.len() >= 6 => {
            (ins[2].contains("release") || is_emitted_release(ins[2])) && from_keeper.contains(ins[5])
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
    operands(ins).into_iter().any(is_borrowed)
}

/// Forward CFG dataflow over `region`: returns the index of a reaching
/// storage-writing instruction if any unretained read of `var` (or any local
/// alias / register holding an unretained copy of `var`) is reachable after it.
/// `home` says where the value lives.
fn find_dropping_writer_before_use<'a>(
    analysis: &WriteAnalysis<'a, '_>,
    fi: usize,
    range: Range<usize>,
    var: &'a str,
    home: &Home<'_>,
) -> Option<usize> {
    let first = range.start;
    let region: &[Vec<&'a str>] = &analysis.parsed.funcs[fi].body[range];
    let from_keeper: HashSet<&str> = region
        .iter()
        .filter(|ins| ins[0] == "load" && ins.len() >= 3 && home.keepers.contains(ins[2]))
        .map(|ins| ins[1])
        .collect();
    let drops = |at: usize| {
        analysis.writes_at(fi, first + at) & home.places != 0
            || gives_up_keeper(&region[at], &home.keepers, &from_keeper)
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
            let out_w = in_writer[i].or_else(|| drops(i).then_some(i));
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
                return Some(first + w);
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
