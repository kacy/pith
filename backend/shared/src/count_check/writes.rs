//! Where each function of a module can take a stored value out of.
//!
//! A function can when it writes a field or a global, changes a container, calls
//! something the checker can't see, or calls a function that can. A release can only
//! through a destructor of the program's.
//!
//! The place matters: what a list holds stays when a field or a map is written.

use super::ir::{Func, ParsedIr};
use super::{is_emitted_release, is_emitted_unshare, RELEASES};
use crate::ir_symbols::TUPLE_STACK_CASCADE;
use crate::runtime_ownership::runtime_ownership;
use std::collections::{HashMap, HashSet};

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
];

/// The places a function can take a stored value out of, as bits.
pub(super) type Places = u8;
/// A field of a struct, a global or a threadlocal.
pub(super) const FIELD: Places = 1;
pub(super) const LIST: Places = 2;
/// A map or a set.
pub(super) const MAP: Places = 4;
/// All of them, and whatever else may hold a value.
pub(super) const ANYWHERE: Places = FIELD | LIST | MAP;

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
    } else if name.starts_with("tls_set") {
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
    matches!(k, "int" | "float" | "bool" | "string" | "bytes" | "AtomicInt" | "Mutex" | "Semaphore" | "WaitGroup")
}

fn strip_struct_prefix(k: &str) -> &str {
    k.strip_prefix("struct:").unwrap_or(k)
}

/// The kind of each register in a function, where the IR says it: whether a
/// release of the value can run a destructor depends on it.
fn register_raw_kinds<'a>(f: &Func<'a>, globals: &HashMap<&'a str, &'a str>) -> HashMap<&'a str, &'a str> {
    let mut kinds: HashMap<&'a str, &'a str> = HashMap::new();
    for ins in &f.body {
        let (reg, kind) = match ins[0] {
            "load" if ins.len() >= 3 => (ins[1], f.raw_kinds.get(ins[2]).or_else(|| globals.get(ins[2])).copied()),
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
/// `ParsedIr`.
pub(super) struct WriteAnalysis<'a, 'p> {
    pub(super) parsed: &'p ParsedIr<'a>,
    dtors: DtorIndex<'a>,
    writes: HashMap<&'a str, Places>,
    /// What the module's destructors can, all together.
    dtor_writes: Places,
    pub(super) reg_kinds: Vec<HashMap<&'a str, &'a str>>,
    fresh_per_fn: Vec<HashSet<&'a str>>,
    /// The function in each register that holds a closure or a function made here.
    made: Vec<HashMap<&'a str, &'a str>>,
    /// The kinds of the values inside the container in a register or a slot.
    holds: Vec<HashMap<&'a str, Vec<&'a str>>>,
    /// Every field the module writes in a struct that already exists, or
    /// `None` when a store doesn't say which field it writes.
    written_fields: Option<HashSet<&'a str>>,
}

/// Whether the emitter wrote this function to take a value apart: a release, or the
/// helper that hands back a result box the caller owns alone.
pub(super) fn is_helper(name: &str) -> bool {
    is_emitted_release(name) || is_emitted_unshare(name) || name.contains(TUPLE_STACK_CASCADE)
}

/// Whether a call gives up a count of its first argument.
pub(super) fn is_release(callee: &str) -> bool {
    is_helper(callee) || RELEASES.contains(&callee) || callee == "pith_struct_weak_release"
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
    pub(super) fn build(parsed: &'p ParsedIr<'a>) -> Self {
        let dtors = collect_dtors(&parsed.funcs);
        let reg_kinds = parsed.funcs.iter().map(|f| register_raw_kinds(f, &parsed.globals)).collect();
        let fresh_per_fn = parsed
            .funcs
            .iter()
            .map(|f| fresh_allocations(&f.body))
            .collect::<Vec<_>>();
        let written_fields = written_fields(&parsed.funcs, &fresh_per_fn);
        let mut analysis = Self {
            holds: parsed.funcs.iter().map(held_kinds).collect(),
            made: parsed.funcs.iter().map(made_functions).collect(),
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
    pub(super) fn writes_at(&self, fi: usize, at: usize) -> Places {
        let f = &self.parsed.funcs[fi];
        let ins = &f.body[at];
        let is_known = |set: &HashSet<&str>| ins.get(1).is_some_and(|name| set.contains(name));
        match ins[0] {
            // a number over a number drops nothing
            "sstore" if is_known(&self.fresh_per_fn[fi]) || f.plain_sets.contains(&at) => 0,
            "sstore" => FIELD,
            "store" if is_known(&self.parsed.global_decls) => FIELD,
            "calli" | "callc" => self.writes_through(fi, ins.get(2)),
            "call" => self.call_writes(fi, ins.get(2).copied(), ins.get(5..).unwrap_or(&[])),
            "rcall" => self.call_writes(fi, ins.get(3).copied(), ins.get(6..).unwrap_or(&[])),
            _ => 0,
        }
    }

    /// Where the function or closure in a register can. One that wasn't made here may do
    /// anything.
    fn writes_through(&self, fi: usize, reg: Option<&&str>) -> Places {
        reg.and_then(|reg| self.made[fi].get(reg))
            .map_or(ANYWHERE, |target| self.writes.get(target).copied().unwrap_or(0))
    }

    fn call_writes(&self, fi: usize, callee: Option<&str>, args: &[&str]) -> Places {
        let Some(callee) = callee else {
            return ANYWHERE;
        };
        let kind_of = |at: usize| args.get(at).and_then(|arg| self.reg_kinds[fi].get(arg).copied());
        let held_by = |at: usize| args.get(at).and_then(|arg| self.holds[fi].get(arg)).map(|kinds| self.drop_all_writes(kinds));
        if is_release(callee) {
            return held_by(0)
                .or_else(|| self.helper_writes(callee))
                .unwrap_or_else(|| self.release_writes(callee, kind_of(0)));
        }
        if self.parsed.user_funcs.contains(callee) {
            return self.writes.get(callee).copied().unwrap_or(0);
        }
        // the first read of a thread-local runs its initializer
        if callee.starts_with("pith_tls_get_or_init") {
            return self.writes_through(fi, args.get(1));
        }
        // a call the checker can't see into may do anything
        if runtime_ownership(callee).is_none() {
            return ANYWHERE;
        }
        let places = evicts_from(callee);
        // a pop hands the value to its caller, and runs no destructor
        if places == 0 || callee.contains("pop") {
            return places;
        }
        // every value of a container has the kind of the one going in
        let dropped = held_by(0).or_else(|| held_by(2)).or_else(|| kind_of(2).map(|kind| self.drop_writes(kind)));
        places | dropped.unwrap_or(self.dtor_writes)
    }

    /// What the destructors that a release of a value of `kind` can run may do.
    fn release_writes(&self, callee: &str, kind: Option<&str>) -> Places {
        if ["cstring", "bytes", "sync"].iter().any(|part| callee.contains(part)) {
            return 0;
        }
        // strings and numbers have no destructor, and a set has only those. the keys of
        // a `map_int` are numbers too, but its values may be anything
        if matches!(kind, Some("list_string")) || callee.contains("set_release") {
            return 0;
        }
        if callee != "pith_struct_release" {
            return self.dtor_writes;
        }
        kind.map_or(self.dtor_writes, |kind| self.drop_writes(kind))
    }

    fn drop_all_writes(&self, kinds: &[&str]) -> Places {
        kinds.iter().fold(0, |all, kind| all | self.drop_writes(kind))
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

    /// Whether the value that `field` reads stays put for the whole call: it is
    /// read from a parameter that `f` never stores to, under a name no store in the
    /// module writes. The caller's count keeps the struct, and the struct the value.
    pub(super) fn field_lasts(&self, f: &Func<'a>, field: &[&str]) -> bool {
        let (Some(written), Some(obj), Some(name)) = (&self.written_fields, field.get(2), field.get(5)) else {
            return false;
        };
        !written.contains(name)
            && f.body.iter().any(|ins| {
                ins[0] == "load"
                    && ins.len() >= 3
                    && ins[1] == *obj
                    && f.params.contains(&ins[2])
                    && !f.body.iter().any(|other| other[0] == "store" && other.get(1) == Some(&ins[2]))
            })
    }
}

/// The function in each register that holds a closure or a function made in `f`,
/// also one read back from a slot that never holds another.
fn made_functions<'a>(f: &Func<'a>) -> HashMap<&'a str, &'a str> {
    let mut made: HashMap<&str, &str> = f
        .body
        .iter()
        .filter(|i| i.len() > 2 && matches!(i[0], "funcref" | "closure" | "closure_stack" | "closure_ref"))
        .map(|i| (i[1], i[2]))
        .collect();
    if made.is_empty() {
        return made;
    }
    let mut slots: HashMap<&str, Option<&str>> = HashMap::new();
    for ins in f.body.iter().filter(|i| i[0] == "store" && i.len() > 2) {
        let stored = made.get(ins[2]).copied();
        slots.entry(ins[1]).and_modify(|slot| if *slot != stored { *slot = None }).or_insert(stored);
    }
    for ins in f.body.iter().filter(|i| i[0] == "load" && i.len() > 2 && !f.params.contains(&i[2])) {
        if let Some(Some(target)) = slots.get(ins[2]) {
            made.insert(ins[1], target);
        }
    }
    made
}

/// The kinds of the values inside the container in each register: what a mark
/// says, or what every store to the slot it came from says.
fn held_kinds<'a>(f: &Func<'a>) -> HashMap<&'a str, Vec<&'a str>> {
    let mut holds = f.holds.clone();
    let nulls: HashSet<&str> = f.body.iter().filter(|i| i[0] == "iconst" && i.get(2) == Some(&"0")).map(|i| i[1]).collect();
    loop {
        let mut slots: HashMap<&str, Option<Vec<&str>>> = HashMap::new();
        for ins in f.body.iter().filter(|i| i[0] == "store" && i.len() > 2 && !nulls.contains(i[2])) {
            let stored = holds.get(ins[2]);
            let slot = slots.entry(ins[1]).or_insert_with(|| Some(Vec::new()));
            match (slot.as_mut(), stored) {
                (Some(all), Some(kinds)) => {
                    for kind in kinds {
                        if !all.contains(kind) {
                            all.push(kind);
                        }
                    }
                }
                _ => *slot = None,
            }
        }
        let before = holds.len();
        for ins in f.body.iter().filter(|i| i[0] == "load" && i.len() > 2) {
            if let Some(Some(kinds)) = slots.get(ins[2]) {
                if !kinds.is_empty() && !f.params.contains(&ins[2]) {
                    holds.entry(ins[1]).or_insert_with(|| kinds.clone());
                }
            }
        }
        if holds.len() == before {
            return holds;
        }
    }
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
        if is_helper(f.name) {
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

