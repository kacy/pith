//! Lets `Map[Int, S]` keep small structs in its table, not in boxes.
//!
//! The runtime can store a record's fields next to the key (see the runtime's
//! `collections/map/rows.rs`), but then there is no struct for a second name
//! to share. This pass finds the struct types where that cannot matter and
//! rewrites their map code to work on fields:
//!
//! - `m.insert(k, S(..))` builds the fields on the stack and hands them over;
//! - `if let r = m.get(k)`, where `r` is only used field by field, works on the
//!   record where it is when nothing up to the last use can touch a map, and on
//!   a copy of the fields it reads otherwise;
//! - `for _, r in m`, where the body only uses fields and calls nothing that
//!   could change a map, works on the records where they are.
//!
//! Working on a record in place sees and makes every write, so it is always
//! right. A copy can go stale, so it is made only of a type no field assignment
//! in the whole program writes to; the emitter names the type on every such
//! `sstore`. A type is kept in rows when its destructor only releases fields
//! (no `Drop` method sees a record) and every typed read of a map of it is one
//! of the forms above. One that is not would send its map back to boxes, which
//! is correct but a loss.
//!
//! Anything the pass does not recognize keeps calling the ordinary entry
//! points, and those turn a map in rows back into boxes first. So a missed
//! pattern costs time and never changes what a program does.

use crate::ir_consumer::ir::{ir_functions, IrFunction};
use crate::options::MapRows;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;

const PUT: &str = "map_insert_ikey_owned_kind";
const GET: &str = "pith_map_get_ikey_opt_pair";
/// The element tag of a struct, the last argument of a kind-carrying store.
const STRUCT_TAG: &str = "4";
/// Widest record the runtime keeps in a table (`rows::MAX_ROW_WORDS`).
const MAX_FIELDS: usize = 8;

/// Calls that may run while code works on a record in place: none can reach a
/// map, or run code that could.
const CALM: &[&str] = &[
    "pith_list_len",
    "pith_list_get_value_unchecked",
    "pith_list_get_value_strict",
    "pith_list_release_handle",
    "pith_cstring_len",
    "pith_cstring_eq",
    "pith_cstring_retain",
    "pith_cstring_release",
    "parse_int",
    "int_to_string",
    "pith_bool_to_string",
];

type Tokens<'a> = Vec<&'a str>;

/// The struct a kind names: `struct:Point` is `Point`, type arguments dropped.
fn struct_name(kind: &str) -> Option<&str> {
    let name = kind.strip_prefix("struct:")?;
    Some(name.split('[').next().unwrap_or(name))
}

/// One function's lines as tokens, with who defines and reads what.
struct Body<'a> {
    params: HashSet<String>,
    lines: Vec<Tokens<'a>>,
    defs: HashMap<&'a str, usize>,
    uses: HashMap<&'a str, Vec<usize>>,
    /// Lines that store to and load from each named slot.
    stores: HashMap<&'a str, Vec<usize>>,
    loads: HashMap<&'a str, Vec<usize>>,
}

/// The registers a line reads, for the ops this pass looks through. `None`
/// means the op is not known well enough, and every token counts as a read.
fn reads<'t, 'a>(t: &'t Tokens<'a>) -> &'t [&'a str] {
    match t.first().copied() {
        Some("call") => t.get(5..).unwrap_or(&[]),
        Some("rcall") => t.get(6..).unwrap_or(&[]),
        Some("field") => t.get(2..3).unwrap_or(&[]),
        Some("store") => t.get(2..3).unwrap_or(&[]),
        Some("iconst" | "funcref" | "load" | "label" | "jmp" | "loc" | "param" | "strref") => &[],
        Some("brif") => t.get(1..2).unwrap_or(&[]),
        _ => t.get(1..).unwrap_or(&[]),
    }
}

impl<'a> Body<'a> {
    fn new(f: &IrFunction<'a>) -> Self {
        let lines: Vec<Tokens<'a>> = f.body.iter().map(|l| l.split_whitespace().collect()).collect();
        let mut body = Body {
            params: f.params.iter().cloned().collect(),
            lines,
            defs: HashMap::new(),
            uses: HashMap::new(),
            stores: HashMap::new(),
            loads: HashMap::new(),
        };
        for (at, t) in body.lines.iter().enumerate() {
            for reg in reads(t) {
                body.uses.entry(reg).or_default().push(at);
            }
            match t[..] {
                ["store", var, _] => body.stores.entry(var).or_default().push(at),
                ["load", reg, var] => {
                    body.loads.entry(var).or_default().push(at);
                    body.defs.insert(reg, at);
                }
                ["rcall", flag, val, ..] => {
                    body.defs.insert(flag, at);
                    body.defs.insert(val, at);
                }
                ["label" | "jmp" | "brif" | "ret" | "ret2" | "sstore" | "loc" | "param", ..] => {}
                [_, reg, ..] => {
                    body.defs.insert(reg, at);
                }
                _ => {}
            }
        }
        body
    }

    fn def(&self, reg: &str) -> Option<&Tokens<'a>> {
        self.defs.get(reg).map(|&at| &self.lines[at])
    }

    fn uses(&self, reg: &str) -> &[usize] {
        self.uses.get(reg).map_or(&[], Vec::as_slice)
    }

    fn at(slots: &HashMap<&'a str, Vec<usize>>, var: &str) -> Vec<usize> {
        slots.get(var).cloned().unwrap_or_default()
    }

    fn is_const(&self, reg: &str, value: &str) -> bool {
        matches!(self.def(reg).map(Vec::as_slice), Some(["iconst", _, v]) if *v == value)
    }
}

/// `m.insert(k, S(..))` with the struct built for it.
struct Put<'a> {
    alloc: usize,
    set_dtor: Option<usize>,
    insert: usize,
    obj: &'a str,
    width: usize,
    /// Registers of the field count, the destructor and the insert's operands.
    count: &'a str,
    dtor: Option<&'a str>,
    map: &'a str,
    key: &'a str,
}

/// `if let r = m.get(k)`.
struct Get<'a> {
    call: usize,
    flag: &'a str,
    val: &'a str,
    map: &'a str,
    key: &'a str,
    retain: usize,
    store: usize,
}

/// A field some read of a local takes: byte offset, kind and name.
type FieldRef<'a> = (&'a str, &'a str, &'a str);

/// A local that only holds records a [`Get`] found.
struct Local<'a> {
    var: &'a str,
    gets: Vec<Get<'a>>,
    how: Access<'a>,
}

/// How a local gets at its record.
enum Access<'a> {
    /// Through the address the lookup gave.
    InPlace,
    /// Through copies of these fields.
    Copy(Vec<FieldRef<'a>>),
}

#[derive(Default)]
struct Found<'a> {
    puts: Vec<(&'a str, Put<'a>)>,
    locals: Vec<(&'a str, Local<'a>)>,
    /// Loops, as the line that lists the map's values.
    loops: Vec<(&'a str, usize)>,
    /// Types some read of which was not recognized.
    refused: HashSet<&'a str>,
}

fn find_put<'a>(b: &Body<'a>, at: usize, dtors: &HashSet<&str>) -> Option<(&'a str, Put<'a>)> {
    let ["call", obj, "pith_struct_alloc" | "__struct_alloc", kind, "1", count] = b.lines[at][..] else {
        return None;
    };
    let name = struct_name(kind)?;
    let ["iconst", _, width] = b.def(count)?[..] else {
        return None;
    };
    let width = width.parse::<usize>().ok().filter(|w| (1..=MAX_FIELDS).contains(w))?;
    let (mut insert, mut set_dtor, mut dtor) = (None, None, None);
    let mut filled = HashSet::new();
    for &line in b.uses(obj) {
        match b.lines[line][..] {
            ["sstore", o, index, value] if o == obj && value != obj => {
                filled.insert(index.parse::<usize>().ok()?);
            }
            ["call", _, "pith_struct_set_dtor", "void", "2", o, f] if o == obj && set_dtor.is_none() => {
                let ["funcref", _, symbol] = b.def(f)?[..] else {
                    return None;
                };
                if !dtors.contains(symbol) {
                    return None;
                }
                (set_dtor, dtor) = (Some(line), Some(f));
            }
            ["call", _, PUT, "void", "4", map, key, o, tag]
                if o == obj && map != obj && key != obj && insert.is_none() && b.is_const(tag, STRUCT_TAG) =>
            {
                insert = Some((line, map, key));
            }
            _ => return None,
        }
    }
    let (insert, map, key) = insert?;
    // straight-line from the allocation to the insert, every field stored
    let straight = b.lines.get(at..insert)?.iter().all(|t| {
        !matches!(t.first(), Some(&("label" | "jmp" | "brif" | "ret" | "ret2")))
    });
    if !straight || filled.len() != width || filled.iter().any(|&i| i >= width) {
        return None;
    }
    let last_store = b.uses(obj).iter().max().copied()?;
    if last_store != insert {
        return None;
    }
    Some((name, Put { alloc: at, set_dtor, insert, obj, width, count, dtor, map, key }))
}

/// The local a get's value goes to, when nothing between the two can touch the
/// map: the flag's test, a label, and the counts moving.
fn find_get<'a>(b: &Body<'a>, at: usize) -> Option<(&'a str, &'a str, Get<'a>)> {
    let ["rcall", flag, val, GET, kind, "2", map, key] = b.lines[at][..] else {
        return None;
    };
    let name = struct_name(kind)?;
    let (mut retain, mut store) = (None, None);
    for &line in b.uses(val) {
        match b.lines[line][..] {
            ["call", _, "pith_struct_retain", "void", "1", _] if retain.is_none() => retain = Some(line),
            ["store", var, _] if store.is_none() => store = Some((line, var)),
            _ => return None,
        }
    }
    let (retain, (store, var)) = (retain?, store?);
    if !(at < retain && retain < store) {
        return None;
    }
    let harmless = b.lines[at + 1..store].iter().all(|t| match t[..] {
        ["iconst" | "neq" | "brif" | "label" | "loc", ..] => true,
        ["load", _, v] => v == var,
        ["call", _, "pith_struct_retain", ..] => true,
        ["call", _, "pith_struct_release", "void", "1", r] => {
            matches!(b.def(r).map(Vec::as_slice), Some(["load", _, v]) if *v == var)
        }
        _ => false,
    });
    harmless.then_some((name, var, Get { call: at, flag, val, map, key, retain, store }))
}

/// Whether nothing between lines `from` and `to` can touch a map: only calm
/// calls, and no jump back. A loop polls the scheduler on its way round, and
/// where the map is one another task can reach, that task may then run and
/// drop the record.
fn calm(b: &Body, from: usize, to: usize) -> bool {
    b.lines[from..to].iter().enumerate().all(|(i, t)| match t[..] {
        ["jmp", target] => goes_down(b, from + i, target),
        ["brif", _, yes, no] => goes_down(b, from + i, yes) && goes_down(b, from + i, no),
        ["call", _, callee, ..] => CALM.contains(&callee),
        ["rcall" | "callc" | "calli" | "salloc", ..] => false,
        // a struct field takes over what it is given; a record of plain
        // fields has nothing else to run
        _ => true,
    })
}

/// Whether `target` is a label below line `at`.
fn goes_down(b: &Body, at: usize, target: &str) -> bool {
    b.lines[at..].iter().any(|t| matches!(t[..], ["label", l] if l == target))
}

/// The last line that needs the record `obj` points at: its field reads and
/// writes, and every use of a string read out of it, which nothing else keeps
/// alive. `None` when it is used in any other way.
fn last_need(b: &Body, obj: &str) -> Option<usize> {
    let mut last = 0;
    for &line in b.uses(obj) {
        last = last.max(line);
        match b.lines[line][..] {
            ["field", _, _, _, "int" | "bool", _] => {}
            ["field", read, _, _, "string", _] => {
                let uses = b.uses(read);
                let kept = |l: &&usize| matches!(b.lines[**l][..], ["call", _, "pith_cstring_retain", ..]);
                let moved = |l: &&usize| !matches!(b.lines[**l][..], ["call", ..]);
                // stored somewhere it outlives the record, it needs a count
                if uses.iter().any(|l| moved(&l)) && !uses.iter().any(|l| kept(&l)) {
                    return None;
                }
                last = uses.iter().copied().fold(last, usize::max);
            }
            ["sstore", o, index, value, _] if o == obj && value != obj && index != obj => {}
            _ => return None,
        }
    }
    Some(last)
}

/// Whether every use of the records in `var` can go through the address the
/// lookup gave: it follows one of `gets` with only calm code in between.
fn in_place(b: &Body, var: &str, gets: &[Get]) -> bool {
    Body::at(&b.loads, var).into_iter().all(|load| {
        let reg = b.lines[load][1];
        let only_released = b
            .uses(reg)
            .iter()
            .all(|&l| matches!(b.lines[l][..], ["call", _, "pith_struct_release", "void", "1", _]));
        if only_released {
            return true;
        }
        let Some(store) = gets.iter().map(|g| g.store).filter(|&s| s < load).max() else {
            return false;
        };
        last_need(b, reg).is_some_and(|last| calm(b, store + 1, last + 1))
    })
}

/// The fields read through `var`, when that is all it is used for.
fn fields_read<'a>(b: &Body<'a>, var: &str) -> Option<Vec<FieldRef<'a>>> {
    let mut fields: Vec<FieldRef<'a>> = Vec::new();
    for load in Body::at(&b.loads, var) {
        let reg = b.lines[load][1];
        for &line in b.uses(reg) {
            match b.lines[line][..] {
                ["field", _, _, offset, kind @ ("int" | "bool" | "string"), name] => {
                    if !fields.iter().any(|f| f.0 == offset) {
                        fields.push((offset, kind, name));
                    }
                }
                ["call", _, "pith_struct_release", "void", "1", _] => {}
                _ => return None,
            }
        }
    }
    Some(fields)
}

fn find_loop<'a>(b: &Body<'a>, at: usize) -> Result<&'a str, Option<&'a str>> {
    let ["call", list, "map_values", _, "1", _] = b.lines[at][..] else {
        return Err(None);
    };
    let mut iter = None;
    for &line in b.uses(list) {
        match b.lines[line][..] {
            ["call", _, "pith_list_len", ..] => {}
            ["store", var, _] if iter.is_none() => iter = Some(var),
            _ => return Err(None),
        }
    }
    let iter = iter.ok_or(None)?;
    if Body::at(&b.stores, iter).len() != 1 {
        return Err(None);
    }
    // elements first, so a loop that is refused can still say over what
    let mut elems = Vec::new();
    let mut end = at;
    for load in Body::at(&b.loads, iter) {
        for &line in b.uses(b.lines[load][1]) {
            match b.lines[line][..] {
                ["call", elem, "pith_list_get_value_unchecked", kind, "2", ..] => {
                    elems.push((elem, struct_name(kind).ok_or(None)?));
                }
                ["call", _, "pith_list_release_handle", "void", "1", _] => end = end.max(line),
                _ => return Err(None),
            }
        }
    }
    let &[(elem, name)] = elems.as_slice() else {
        return Err(None);
    };
    let refused = Err(Some(name));
    let calls_ok = b.lines[at + 1..end].iter().all(|t| match t[..] {
        ["call", _, callee, ..] => CALM.contains(&callee),
        ["rcall" | "callc" | "calli" | "salloc" | "ret" | "ret2", ..] => false,
        _ => true,
    });
    if !calls_ok {
        return refused;
    }
    let inside = |l: &usize| (at..end).contains(l);
    let used_in_loop = |reg: &str| last_need(b, reg).is_some_and(|last| last < end);
    if !matches!(b.uses(elem), [one] if b.lines[*one][0] == "store") && !used_in_loop(elem) {
        return refused;
    }
    for &line in b.uses(elem) {
        match b.lines[line][..] {
            ["store", var, _] => {
                if b.params.contains(var)
                    || !Body::at(&b.loads, var).iter().all(inside)
                    || !Body::at(&b.stores, var).iter().all(|&l| {
                        inside(&l) || b.is_const(b.lines[l][2], "0")
                    })
                    || !Body::at(&b.loads, var).iter().all(|&l| used_in_loop(b.lines[l][1]))
                {
                    return refused;
                }
            }
            _ => {}
        }
    }
    Ok(name)
}

fn find<'a>(b: &Body<'a>, dtors: &HashSet<&str>, globals: &HashSet<&str>) -> Found<'a> {
    let mut found = Found::default();
    let mut gets: HashMap<&'a str, Vec<(&'a str, Get<'a>)>> = HashMap::new();
    for (at, t) in b.lines.iter().enumerate() {
        match t[..] {
            ["call", _, "pith_struct_alloc" | "__struct_alloc", ..] => found.puts.extend(find_put(b, at, dtors)),
            ["rcall", _, _, GET, kind, ..] => match find_get(b, at) {
                Some((name, var, get)) => gets.entry(var).or_default().push((name, get)),
                None => found.refused.extend(struct_name(kind)),
            },
            ["call", _, "map_values", ..] => match find_loop(b, at) {
                Ok(name) => found.loops.push((name, at)),
                Err(name) => found.refused.extend(name),
            },
            // any other typed read hands out a struct
            ["call", _, callee, kind, ..] if callee.contains("map_") => found.refused.extend(struct_name(kind)),
            _ => {}
        }
    }
    for (var, list) in gets {
        let name = list[0].0;
        let stored: HashSet<usize> = list.iter().map(|(_, g)| g.store).collect();
        let stores = Body::at(&b.stores, var);
        let starts_null = stores.first().is_some_and(|&l| {
            !stored.contains(&l) && b.lines[..l].iter().all(|t| !matches!(t.first(), Some(&("label" | "brif" | "jmp"))))
        });
        let ok = !b.params.contains(var)
            && !globals.contains(var)
            && starts_null
            && list.iter().all(|(n, _)| *n == name)
            && stores.iter().all(|l| stored.contains(l) || b.is_const(b.lines[*l][2], "0"));
        if !ok {
            found.refused.extend(list.iter().map(|(n, _)| *n));
            continue;
        }
        let gets: Vec<Get> = list.into_iter().map(|(_, g)| g).collect();
        let how = if in_place(b, var, &gets) {
            Access::InPlace
        } else if let Some(fields) = fields_read(b, var) {
            Access::Copy(fields)
        } else {
            found.refused.insert(name);
            continue;
        };
        found.locals.push((name, Local { var, gets, how }));
    }
    found
}

/// The struct types the module declares, each under its own name and under
/// every alias, with the name they stand for.
fn declared_types<'a>(lines: &[&'a str]) -> HashMap<&'a str, &'a str> {
    let mut names = HashMap::new();
    for line in lines {
        let mut t = line.split_whitespace();
        match (t.next(), t.next(), t.next()) {
            (Some("struct"), Some(name), _) => {
                names.insert(name, name);
            }
            (Some("struct_alias"), Some(alias), Some(target)) => {
                let target = names.get(target).copied().unwrap_or(target);
                names.insert(alias, target);
            }
            _ => {}
        }
    }
    names
}

/// Types some field assignment writes to, or `None` when one does not say.
fn written_types<'a>(
    functions: &[IrFunction<'a>],
    declared: &HashMap<&'a str, &'a str>,
) -> Option<HashSet<&'a str>> {
    let mut written = HashSet::new();
    let mut fresh: HashSet<&str> = HashSet::new();
    for f in functions {
        fresh.clear();
        for line in &f.body {
            if line.starts_with("call ") || line.starts_with("salloc ") || line.starts_with("tuple_stack ") {
                if line.contains("struct_alloc ") || !line.starts_with("call ") {
                    fresh.extend(line.split(' ').nth(1));
                }
            } else if let Some(rest) = line.strip_prefix("sstore ") {
                let t: Tokens = rest.split_whitespace().collect();
                match t[..] {
                    [_, _, _, name] => {
                        written.insert(*declared.get(struct_name(name)?)?);
                    }
                    [obj, ..] if fresh.contains(obj) => {}
                    // the compiler's own helpers work on optional and result
                    // boxes, which are no declared type
                    _ if f.name.contains("__") => {}
                    _ => return None,
                }
            }
        }
    }
    Some(written)
}

/// Destructors that only release the fields they read.
fn plain_dtors<'a>(functions: &[IrFunction<'a>]) -> HashSet<&'a str> {
    functions
        .iter()
        .filter(|f| f.name.contains("__dtor_"))
        .filter(|f| {
            f.body.iter().all(|line| {
                let t: Tokens = line.split_whitespace().collect();
                match t[..] {
                    ["load" | "field" | "iconst" | "ret" | "param" | "loc", ..] | [] => true,
                    ["call", _, callee, ..] => {
                        callee.starts_with("pith_") && callee.contains("release")
                    }
                    _ => false,
                }
            })
        })
        .map(|f| f.name)
        .collect()
}

struct Regs(usize);

impl Regs {
    fn next(&mut self) -> usize {
        self.0 += 1;
        self.0
    }
}

/// Emit `b` with everything in `found` whose type is in `rows` rewritten.
fn rewrite(b: &Body, found: &Found, rows: &HashSet<&str>) -> HashMap<usize, String> {
    let mut regs = Regs(
        b.defs.keys().filter_map(|r| r.parse::<usize>().ok()).max().unwrap_or(0),
    );
    // each line's replacement; an empty one drops the line
    let mut out: HashMap<usize, String> = HashMap::new();
    for (_, p) in found.puts.iter().filter(|(n, _)| rows.contains(n)) {
        out.insert(p.alloc, format!("tuple_stack {} {}\n", p.obj, p.width));
        if let Some(line) = p.set_dtor {
            out.insert(line, String::new());
        }
        let mut text = String::new();
        let dtor = p.dtor.map_or_else(
            || {
                let zero = regs.next();
                let _ = writeln!(text, "iconst {zero} 0");
                zero.to_string()
            },
            str::to_string,
        );
        let _ = writeln!(
            text,
            "call {} pith_map_row_put_ikey void 5 {} {} {} {} {dtor}",
            regs.next(), p.map, p.key, p.obj, p.count
        );
        out.insert(p.insert, text);
    }
    for (_, at) in found.loops.iter().filter(|(n, _)| rows.contains(n)) {
        out.insert(*at, b.lines[*at].join(" ").replacen("map_values", "pith_map_row_values", 1) + "\n");
    }
    for (_, l) in found.locals.iter().filter(|(n, _)| rows.contains(n)) {
        for g in &l.gets {
            let zero = regs.next();
            out.insert(
                g.call,
                format!(
                    "call {} pith_map_row_get_ikey int 2 {} {}\niconst {zero} 0\nneq {} {} {zero}\n",
                    g.val, g.map, g.key, g.flag, g.val
                ),
            );
            out.insert(g.retain, String::new());
        }
        let Access::Copy(fields) = &l.how else {
            // the local holds an address and no count
            for load in Body::at(&b.loads, l.var) {
                for &line in b.uses(b.lines[load][1]) {
                    if matches!(b.lines[line][..], ["call", _, "pith_struct_release", ..]) {
                        out.insert(line, String::new());
                    }
                }
            }
            continue;
        };
        let slot = |f: &FieldRef| format!("{}__row_{}", l.var, f.0);
        let release_all = |text: &mut String, regs: &mut Regs| {
            for f in fields.iter().filter(|f| f.1 == "string") {
                let (old, none) = (regs.next(), regs.next());
                let _ = writeln!(text, "load {old} {}\ncall {none} pith_cstring_release void 1 {old}", slot(f));
            }
        };
        for load in Body::at(&b.loads, l.var) {
            out.insert(load, String::new());
            for &line in b.uses(b.lines[load][1]) {
                let text = match b.lines[line][..] {
                    ["field", dst, _, offset, kind, name] => {
                        format!("load {dst} {}\n", slot(&(offset, kind, name)))
                    }
                    // the release in front of a new record goes: its own
                    // rewrite drops the old fields once the new ones are read
                    _ if l.gets.iter().any(|g| (g.retain..g.store).contains(&line)) => String::new(),
                    _ => {
                        let mut text = String::new();
                        release_all(&mut text, &mut regs);
                        text
                    }
                };
                out.insert(line, text);
            }
        }
        for store in Body::at(&b.stores, l.var) {
            let value = b.lines[store][2];
            let mut text = String::new();
            if l.gets.iter().any(|g| g.store == store) {
                let mut news = Vec::new();
                for f in fields {
                    let new = regs.next();
                    let _ = writeln!(text, "field {new} {value} {} {} {}", f.0, f.1, f.2);
                    if f.1 == "string" {
                        let _ = writeln!(text, "call {} pith_cstring_retain void 1 {new}", regs.next());
                    }
                    news.push(new);
                }
                release_all(&mut text, &mut regs);
                for (f, new) in fields.iter().zip(news) {
                    let _ = writeln!(text, "store {} {new}", slot(f));
                }
            } else {
                for f in fields {
                    let _ = writeln!(text, "store {} {value}", slot(f));
                }
            }
            out.insert(store, text);
        }
    }
    out
}

fn trace(
    bodies: &HashMap<&str, (Body, Found)>,
    candidates: &HashSet<&str>,
    written: Option<&HashSet<&str>>,
) {
    let mut names: Vec<&str> = candidates.iter().copied().collect();
    names.sort_unstable();
    for name in names {
        let of = |n: &&str| *n == name;
        let (mut puts, mut loops, mut in_place, mut copied) = (0, 0, 0, 0);
        let mut refusing: Vec<&str> = Vec::new();
        for (function, (_, found)) in bodies {
            puts += found.puts.iter().filter(|(n, _)| of(n)).count();
            loops += found.loops.iter().filter(|(n, _)| of(n)).count();
            for (_, local) in found.locals.iter().filter(|(n, _)| of(n)) {
                match local.how {
                    Access::InPlace => in_place += 1,
                    Access::Copy(_) => copied += 1,
                }
            }
            if found.refused.contains(name) {
                refusing.push(function);
            }
        }
        refusing.sort_unstable();
        let state = if written.is_none_or(|w| w.contains(name)) { "written to" } else { "never written to" };
        eprintln!(
            "map rows: {name} ({state}): {puts} inserts, {in_place} in place, {copied} copied, {loops} loops; needs boxes in: {}",
            if refusing.is_empty() { "nothing".to_string() } else { refusing.join(" ") },
        );
    }
}

/// The module with its record maps kept in rows, or `None` when nothing
/// qualifies.
pub(crate) fn keep_records_in_rows(lines: &[&str], mode: MapRows) -> Option<String> {
    if mode == MapRows::Off || !lines.iter().any(|l| l.contains(PUT)) {
        return None;
    }
    let functions = ir_functions(lines);
    let declared = declared_types(lines);
    // `None`: some write does not say to what, so it may be to anything
    let written = written_types(&functions, &declared);
    let dtors = plain_dtors(&functions);
    let globals: HashSet<&str> = lines
        .iter()
        .filter_map(|l| l.strip_prefix("global "))
        .filter_map(|l| l.split(' ').next())
        .collect();
    let mut bodies = HashMap::new();
    for f in &functions {
        if f.body.iter().any(|l| l.contains("map_")) {
            let body = Body::new(f);
            let found = find(&body, &dtors, &globals);
            // a name defined twice compiles once, from its first body
            bodies.entry(f.name).or_insert((body, found));
        }
    }
    let mut rows: HashSet<&str> = HashSet::new();
    let mut read: HashSet<&str> = HashSet::new();
    for (_, found) in bodies.values() {
        rows.extend(found.puts.iter().map(|(n, _)| *n));
        read.extend(found.locals.iter().map(|(n, _)| *n));
        read.extend(found.loops.iter().map(|(n, _)| *n));
    }
    rows.retain(|n| {
        // an alias of the type may be the name a write used
        let own_name = declared.get(n) == Some(n);
        own_name && read.contains(n)
    });
    if matches!(mode, MapRows::Trace | MapRows::Force) {
        trace(&bodies, &rows, written.as_ref());
    }
    for (_, found) in bodies.values() {
        if mode != MapRows::Force {
            rows.retain(|n| !found.refused.contains(n));
        }
        for (name, local) in &found.locals {
            let fixed = written.as_ref().is_some_and(|w| !w.contains(name));
            if matches!(local.how, Access::Copy(_)) && !fixed {
                rows.remove(name);
            }
        }
    }
    if rows.is_empty() {
        return None;
    }

    let mut out = String::with_capacity(lines.iter().map(|l| l.len() + 1).sum::<usize>() + 4096);
    let mut current: Option<(usize, HashMap<usize, String>)> = None;
    for line in lines {
        if let Some(name) = line.strip_prefix("func ").and_then(|l| l.split(' ').next()) {
            current = bodies
                .remove(name)
                .map(|(body, found)| (0, rewrite(&body, &found, &rows)))
                .filter(|(_, edits)| !edits.is_empty());
        } else if line.starts_with("endfunc") {
            current = None;
        } else if let Some((at, edits)) = &mut current {
            // `param` lines are not part of a body
            if !line.starts_with("param ") {
                let edit = edits.get(at);
                *at += 1;
                if let Some(text) = edit {
                    out.push_str(text);
                    continue;
                }
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program that inserts `P(k, s)`, looks one up and runs `body` on it.
    fn program(body: &str, more: &str) -> String {
        format!(
            "struct P id name\n\
             func __dtor_P 1 void\nparam p\nload 1 p\nfield 2 1 8 string name\n\
             call 3 pith_cstring_release void 1 2\niconst 4 0\nret 4\nendfunc\n\
             {more}\
             func f 3 int\nparam m word\nparam k word\nparam s word\n\
             iconst 1 0\nstore r 1\nload 2 m\nload 3 k\nload 4 s\n\
             iconst 5 2\ncall 6 pith_struct_alloc struct:P 1 5\nsstore 6 0 3\nsstore 6 1 4\n\
             funcref 7 __dtor_P\ncall 8 pith_struct_set_dtor void 2 6 7\niconst 9 4\n\
             call 10 map_insert_ikey_owned_kind void 4 2 3 6 9\n\
             load 11 m\nload 12 k\nrcall 13 14 pith_map_get_ikey_opt_pair struct:P 2 11 12\n\
             iconst 15 0\nneq 16 13 15\nbrif 16 L1 L2\nlabel L1\n\
             call 17 pith_struct_retain void 1 14\nload 18 r\n\
             call 19 pith_struct_release void 1 18\nstore r 14\n\
             {body}\
             jmp L2\nlabel L2\nload 30 r\ncall 31 pith_struct_release void 1 30\n\
             iconst 32 0\nret 32\nendfunc\n"
        )
    }

    fn run(text: &str) -> Option<String> {
        keep_records_in_rows(&text.lines().collect::<Vec<_>>(), MapRows::On)
    }

    const READ: &str = "load 20 r\nfield 21 20 0 int id\n";
    const WRITE: &str = "load 20 r\niconst 21 5\nsstore 20 0 21 struct:P\n";
    /// Something that could change the map, between the lookup and a read.
    const CALL_THEN_READ: &str = "call 22 other void 0\nload 20 r\nfield 21 20 0 int id\n";

    #[test]
    fn a_record_read_right_away_is_read_in_place() {
        let out = run(&program(READ, "")).expect("P qualifies");
        assert!(out.contains("tuple_stack 6 2"));
        assert!(out.contains("pith_map_row_put_ikey void 5 2 3 6 5 7"));
        assert!(out.contains("call 14 pith_map_row_get_ikey int 2 11 12"));
        assert!(out.contains("field 21 20 0 int id"));
        assert!(!out.contains("pith_struct_re"), "no counts on a record:\n{out}");
    }

    #[test]
    fn a_record_read_after_a_call_is_copied_first() {
        let out = run(&program(CALL_THEN_READ, "")).expect("P qualifies");
        let copy = out.find(" 14 0 int id").expect("the copy");
        assert!(copy < out.find("call 22 other").expect("the call"));
        assert!(out.contains("load 21 r__row_0"));
    }

    #[test]
    fn a_write_is_made_in_place_and_rules_out_copies() {
        assert!(run(&program(WRITE, "")).is_some());
        // the copy would miss this write
        let both = format!("{WRITE}call 23 other void 0\nload 24 r\nfield 25 24 0 int id\n");
        assert!(run(&program(&both, "")).is_none());
        let elsewhere = "func g 1 int\nparam p word\nload 1 p\niconst 2 9\n\
                         sstore 1 0 2 struct:P\nret 2\nendfunc\n";
        assert!(run(&program(CALL_THEN_READ, elsewhere)).is_none());
        assert!(run(&program(READ, elsewhere)).is_some());
        // a write that does not say to what may be to anything
        let unnamed = elsewhere.replace(" struct:P\n", " unknown\n");
        assert!(run(&program(CALL_THEN_READ, &unnamed)).is_none());
    }

    #[test]
    fn a_record_that_escapes_keeps_its_box() {
        assert!(run(&program("load 20 r\ncall 21 keep void 1 20\n", "")).is_none());
        assert!(run(&program("load 20 r\nstore other 20\n", "")).is_none());
    }

    #[test]
    fn a_string_that_leaves_a_record_needs_its_own_count() {
        let bare = "load 20 r\nfield 21 20 8 string name\nstore kept 21\n";
        let out = run(&program(bare, "")).expect("a copy holds the count");
        assert!(out.contains("r__row_8"));
        let counted = "load 20 r\nfield 21 20 8 string name\n\
                       call 22 pith_cstring_retain void 1 21\nstore kept 21\n";
        assert!(!run(&program(counted, "")).expect("in place").contains("r__row_8"));
    }

    #[test]
    fn a_drop_method_rules_the_type_out() {
        let text = program(READ, "").replace("iconst 4 0\nret 4", "call 4 P_drop void 1 1\nret 4");
        assert!(run(&text).is_none());
    }

    #[test]
    fn a_jump_back_ends_working_in_place() {
        let looped = "label L8\nload 20 r\nfield 21 20 0 int id\nbrif 21 L8 L9\nlabel L9\n\
                      load 23 r\nfield 24 23 0 int id\n";
        assert!(run(&program(looped, "")).expect("copied").contains("r__row_0"));
    }
}
