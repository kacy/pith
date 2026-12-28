//! The borrow rule: a function doesn't use a value that it has no count of after
//! something that can have dropped it.
//!
//! A value read from a field, an element or a global has its owner's count and none of
//! the function's. The emitter takes a count where the value could go while the function
//! needs it, and leaves it out where it found that nothing can drop the value. This
//! makes the same judgement from the IR alone. It follows each register and each slot,
//! and knows where something can take the value out of (`Places`) and whose counts keep
//! it there (`roots`). The value may be gone after an instruction that takes values out
//! of one of those places, such as a call to a function that writes a field, and after
//! a release of a root. A retain ends both.
//!
//! What a tuple, an enum or a closure holds never changes, so only a release of the
//! whole takes it away. The same goes for a copy that a loop made for itself.

use super::cfg::build_block_ranges;
use super::ir::{Func, ParsedIr, operands};
use super::writes::{FIELD, LIST, MAP, Places, WriteAnalysis, evicts_from, is_helper, is_release};
use super::{PLAIN_OPS, RETAINS, SCALAR_KINDS};
use crate::ir_symbols::INIT_GLOBALS;
use crate::runtime_ownership::{ArgOwnership, ResultValue, runtime_ownership};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// Runtime calls that copy what a container holds into a new one, for a loop to walk.
pub(super) const COPYING_NAME_PARTS: &[&str] = &[
    "map_entries",
    "map_values",
    "set_to_list",
    "list_slice_copy",
];

/// Stands for the thread-local storage as a root.
const THREADLOCALS: &str = "threadlocals";

/// What a register or a slot refers to.
#[derive(Clone, PartialEq)]
struct View<'a> {
    /// Where something can take the value out of.
    places: Places,
    /// The fields it was read through.
    fields: Vec<&'a str>,
    /// The slots and registers whose counts keep it alive.
    roots: Vec<&'a str>,
    /// Those that have another value now. Their counts of the old one still keep it.
    old_roots: Vec<&'a str>,
    /// Whether it is the value of its root, not one inside that.
    is_root: bool,
    /// The counts that were taken through this name.
    counts: usize,
    /// The first instruction that can have dropped the value.
    dropped: Option<usize>,
}

/// Add what `from` has and `to` doesn't, and say whether there was any.
fn add_all<'a>(to: &mut Vec<&'a str>, from: &[&'a str]) -> bool {
    let before = to.len();
    for item in from {
        if !to.contains(item) {
            to.push(*item);
        }
    }
    to.len() > before
}

impl<'a> View<'a> {
    fn of_root(name: &'a str) -> Self {
        View {
            places: 0,
            fields: Vec::new(),
            roots: vec![name],
            old_roots: Vec::new(),
            is_root: true,
            counts: 0,
            dropped: None,
        }
    }

    /// Whether only the owner's count keeps the value.
    fn is_borrowed(&self) -> bool {
        self.counts == 0
    }

    fn drop_at(&mut self, at: usize) {
        self.dropped = Some(self.dropped.map_or(at, |dropped| dropped.min(at)));
    }

    /// Take in what another path says, and say whether that changed anything.
    fn join(&mut self, other: &View<'a>) -> bool {
        let before = (self.places, self.is_root, self.counts, self.dropped);
        self.places |= other.places;
        self.is_root &= other.is_root;
        self.counts = self.counts.min(other.counts);
        if let Some(at) = other.dropped {
            self.drop_at(at);
        }
        let has_more = add_all(&mut self.fields, &other.fields)
            | add_all(&mut self.roots, &other.roots)
            | add_all(&mut self.old_roots, &other.old_roots);
        has_more || before != (self.places, self.is_root, self.counts, self.dropped)
    }
}

/// The registers and slots that the function reached so far. One that isn't here has a
/// count of its own, or needs none.
type State<'a> = HashMap<&'a str, Rc<View<'a>>>;

/// Every use of a value that can be gone, as "function: problem".
pub(super) fn check_borrows(parsed: &ParsedIr<'_>) -> Vec<String> {
    let writes = WriteAnalysis::build(parsed);
    let module = Module::new(&writes);
    let mut problems = Vec::new();
    for (fi, f) in parsed.funcs.iter().enumerate() {
        // code generation relies on this word (docs/ir-contract.md)
        for ins in f
            .body
            .iter()
            .filter(|ins| ins[0] == "field" && ins.get(6) == Some(&"lasts"))
        {
            if !writes.field_lasts(f, ins) {
                problems.push(format!(
                    "{}: `{}` claims a value that may not last the call",
                    f.name,
                    ins.join(" ")
                ));
            }
        }
        // these take their own argument apart, which the balance rule checks
        if is_helper(f.name) {
            continue;
        }
        for Late { at, dropper, name } in Walk::new(&module, fi).run() {
            let user = f.body[at].join(" ");
            problems.push(if at == dropper {
                format!(
                    "{}: `{user}` can drop {name} while it still uses it",
                    f.name
                )
            } else {
                format!(
                    "{}: `{user}` uses {name}, which `{}` can have dropped",
                    f.name,
                    f.body[dropper].join(" ")
                )
            });
        }
    }
    problems
}

/// A use of a value that can be gone.
#[derive(Clone)]
struct Late<'a> {
    at: usize,
    /// The instruction that can have dropped the value.
    dropper: usize,
    name: &'a str,
}

/// What the walk through a function has to know about the module.
struct Module<'a, 'm> {
    writes: &'m WriteAnalysis<'a, 'm>,
    /// The globals that something other than their initializer stores to.
    written_globals: HashSet<&'a str>,
    /// The enums that have a payload.
    enums: HashSet<&'a str>,
}

impl<'a, 'm> Module<'a, 'm> {
    fn new(writes: &'m WriteAnalysis<'a, 'm>) -> Self {
        let mut written_globals = HashSet::new();
        let mut enums = HashSet::new();
        for (f, kinds) in writes.parsed.funcs.iter().zip(&writes.reg_kinds) {
            for ins in &f.body {
                match ins[0] {
                    "store" if ins.len() > 2 && !f.name.contains(INIT_GLOBALS) => {
                        if writes.parsed.global_decls.contains(ins[1]) {
                            written_globals.insert(ins[1]);
                        }
                    }
                    "field" if ins.get(5) == Some(&"__enum_tag") => enums.extend(kinds.get(ins[2])),
                    _ => {}
                }
            }
        }
        Module {
            writes,
            written_globals,
            enums,
        }
    }
}

/// The registers that an instruction gives a value.
fn results<'i, 'a>(ins: &'i [&'a str]) -> &'i [&'a str] {
    match ins[0] {
        "store" | "sstore" | "label" | "jmp" | "brif" | "ret" | "ret2" | "param" => &[],
        "rcall" => ins.get(1..3).unwrap_or(&[]),
        _ => ins.get(1..2).unwrap_or(&[]),
    }
}

/// The registers that an instruction reads, with the function that it calls.
fn reads<'a>(ins: &[&'a str]) -> Vec<&'a str> {
    let mut read = operands(ins);
    if ins[0] == "calli" && ins.len() > 2 {
        read.push(ins[2]);
    }
    read
}

/// One function, block by block.
struct Walk<'a, 'm> {
    module: &'m Module<'a, 'm>,
    f: &'m Func<'a>,
    fi: usize,
    /// The registers that hold a number or a literal.
    plain: HashSet<&'a str>,
    /// The number in each register that holds a constant.
    consts: HashMap<&'a str, &'a str>,
    /// The registers and slots with a copy that only this function can reach, each with
    /// the register of the map whose counts the copy goes by, if it has none itself.
    private: HashMap<&'a str, Option<&'a str>>,
    /// The last instruction that reads each register, where that is in the block that
    /// makes it.
    last_reads: HashMap<&'a str, usize>,
    /// What the present block uses too late.
    found: Vec<Late<'a>>,
}

impl<'a, 'm> Walk<'a, 'm> {
    fn new(module: &'m Module<'a, 'm>, fi: usize) -> Self {
        let parsed = module.writes.parsed;
        let f = &parsed.funcs[fi];
        let is_plain = |ins: &Vec<&str>| match ins[0] {
            "load" => ins.len() > 2 && holds_number(parsed, f, ins[2]),
            "call" | "calli" | "callc" | "optval" => {
                ins.get(3).is_some_and(|kind| SCALAR_KINDS.contains(kind))
            }
            "field" | "rcall" => ins.get(4).is_some_and(|kind| SCALAR_KINDS.contains(kind)),
            op => PLAIN_OPS.contains(&op),
        };
        Walk {
            module,
            f,
            fi,
            plain: f
                .body
                .iter()
                .filter(|ins| is_plain(ins))
                .filter_map(|ins| results(ins).last().copied())
                .collect(),
            consts: f
                .body
                .iter()
                .filter(|ins| ins[0] == "iconst" && ins.len() > 2)
                .map(|ins| (ins[1], ins[2]))
                .collect(),
            private: private_copies(parsed, f),
            last_reads: HashMap::new(),
            found: Vec::new(),
        }
    }

    fn run(mut self) -> Vec<Late<'a>> {
        let (blocks, next) = build_block_ranges(&self.f.body);
        let mut made_in: Vec<HashSet<&'a str>> = Vec::new();
        for &(start, end) in &blocks {
            let made: HashSet<&str> = self.f.body[start..end]
                .iter()
                .flat_map(|ins| results(ins))
                .copied()
                .collect();
            made_in.push(made);
        }
        let mut crossing: HashSet<&'a str> = HashSet::new();
        for (&(start, end), made) in blocks.iter().zip(&made_in) {
            for at in start..end {
                for reg in reads(&self.f.body[at]) {
                    if made.contains(reg) {
                        self.last_reads.insert(reg, at);
                    } else {
                        crossing.insert(reg);
                    }
                }
            }
        }
        crossing.extend(self.private.values().flatten());
        self.last_reads.retain(|reg, _| !crossing.contains(reg));

        let mut starts: Vec<Option<State<'a>>> = vec![None; blocks.len()];
        starts[0] = Some(State::new());
        let mut is_due = vec![false; blocks.len()];
        is_due[0] = true;
        let mut found = vec![Vec::new(); blocks.len()];
        while is_due.contains(&true) {
            for b in 0..blocks.len() {
                if !std::mem::take(&mut is_due[b]) {
                    continue;
                }
                let mut st = starts[b].clone().unwrap_or_default();
                // a register that this block makes again had another value before
                rename_roots(&mut st, |name| made_in[b].contains(name));
                for at in blocks[b].0..blocks[b].1 {
                    self.step(&mut st, at);
                }
                found[b] = std::mem::take(&mut self.found);
                st.retain(|name, _| !made_in[b].contains(name) || crossing.contains(name));
                for &n in &next[b] {
                    is_due[n] |= arrive(&mut starts[n], &st);
                }
            }
        }
        found.into_iter().flatten().collect()
    }

    fn view_of(&self, st: &State<'a>, name: &'a str) -> View<'a> {
        st.get(name)
            .map_or_else(|| View::of_root(name), |view| (**view).clone())
    }

    /// A value inside that of the register `base`, in `place`.
    fn inside(&self, st: &State<'a>, base: &'a str, place: Places) -> View<'a> {
        let mut view = self.view_of(st, base);
        if !view.is_borrowed() {
            view = View::of_root(base);
        }
        add_all(&mut view.roots, &[base]);
        view.is_root = false;
        view.places |= place;
        view
    }

    fn step(&mut self, st: &mut State<'a>, at: usize) {
        let f = self.f;
        let ins = &f.body[at];
        let count = ins.len();
        let read = reads(ins);
        for &reg in &read {
            self.use_name(st, at, reg);
        }
        for &reg in results(ins) {
            st.remove(reg);
        }
        match ins[0] {
            "load" if count > 2 => {
                self.use_name(st, at, ins[2]);
                if !self.plain.contains(ins[1]) {
                    let mut view = self.view_of(st, ins[2]);
                    if self.module.written_globals.contains(ins[2]) {
                        view.places |= FIELD;
                    }
                    st.insert(ins[1], Rc::new(view));
                }
            }
            "store" if count > 2 => self.store(st, ins[1], ins[2]),
            // the caller keeps one that lasts the call
            "field"
                if count > 5 && ins.get(6) != Some(&"lasts") && !self.plain.contains(ins[1]) =>
            {
                let mut view = self.inside(st, ins[2], self.place_of_fields(ins[2]));
                add_all(&mut view.fields, &[ins[5]]);
                st.insert(ins[1], Rc::new(view));
            }
            "optval" if count > 2 && !self.plain.contains(ins[1]) => {
                let view = self.inside(st, ins[2], 0);
                st.insert(ins[1], Rc::new(view));
            }
            "call" if count > 3 => self.call(st, at, ins[1], ins[2], &ins[5.min(count)..]),
            "rcall" if count > 4 => self.call(st, at, ins[2], ins[3], &ins[6.min(count)..]),
            "calli" | "callc" if count > 3 => self.call_program(st, at, &read),
            "sstore" if count > 3 => self.give(st, ins[3], ins[1], FIELD),
            "salloc" if count > 4 => {
                for arg in &ins[4..] {
                    self.give(st, arg, ins[1], FIELD);
                }
            }
            _ => {}
        }
        for reg in read {
            if self.last_reads.get(reg) == Some(&at) {
                st.remove(reg);
            }
        }
    }

    /// Report a name whose value can be gone, once on each path.
    fn use_name(&mut self, st: &mut State<'a>, at: usize, name: &'a str) {
        let Some(view) = st.get_mut(name) else {
            return;
        };
        if let (Some(dropper), true) = (view.dropped, view.is_borrowed()) {
            self.found.push(Late { at, dropper, name });
            Rc::make_mut(view).dropped = None;
        }
    }

    /// Where something can take the fields of the value in `reg` out of. Nothing writes
    /// to a tuple or to the payload of an enum.
    fn place_of_fields(&self, reg: &str) -> Places {
        let kind = self.module.writes.reg_kinds[self.fi].get(reg);
        let is_fixed =
            kind.is_some_and(|kind| *kind == "tuple" || self.module.enums.contains(kind));
        if is_fixed || self.private.contains_key(reg) {
            0
        } else {
            FIELD
        }
    }

    fn store(&self, st: &mut State<'a>, slot: &'a str, reg: &'a str) {
        // what the slot held may live on in the registers that read it before
        rename_roots(st, |name| name == slot);
        st.remove(slot);
        if self.plain.contains(reg) || holds_number(self.module.writes.parsed, self.f, slot) {
            return;
        }
        let mut view = self.view_of(st, reg);
        let is_counted = !view.is_borrowed();
        if self.f.owns.contains(slot) || self.module.writes.parsed.global_decls.contains(slot) {
            // the slot has a count, which it can also get after this
            if is_counted || view.is_root && view.places == 0 {
                st.insert(reg, Rc::new(View::of_root(slot)));
            }
            return;
        }
        if is_counted {
            view = View::of_root(reg);
        }
        st.insert(slot, Rc::new(view));
    }

    /// Put the value of `reg` in that of `into`, with one of its counts.
    fn give(&self, st: &mut State<'a>, reg: &'a str, into: &'a str, place: Places) {
        if self.plain.contains(reg) {
            return;
        }
        let Some(view) = st.get(reg).cloned() else {
            let view = self.inside(st, into, place);
            st.insert(reg, Rc::new(view));
            return;
        };
        if !view.is_borrowed() {
            st.insert(
                reg,
                Rc::new(View {
                    counts: view.counts - 1,
                    ..(*view).clone()
                }),
            );
        } else if !view.is_root && !view.roots.contains(&into) {
            // `into` now needs what this value needs
            let mut holder = self.view_of(st, into);
            holder.join(&view);
            st.insert(into, Rc::new(holder));
        }
    }

    /// A call of a function in the module, or of one that isn't known.
    fn call_program(&mut self, st: &mut State<'a>, at: usize, read: &[&'a str]) {
        let places = self.module.writes.writes_at(self.fi, at);
        for reg in read {
            if st
                .get(reg)
                .is_some_and(|view| view.is_borrowed() && view.places & places != 0)
            {
                self.found.push(Late {
                    at,
                    dropper: at,
                    name: reg,
                });
            }
        }
        drop_from(st, at, places);
    }

    fn call(
        &mut self,
        st: &mut State<'a>,
        at: usize,
        result: &'a str,
        callee: &'a str,
        args: &[&'a str],
    ) {
        let writes = self.module.writes;
        let is_release = is_release(callee);
        if writes.parsed.user_funcs.contains(callee) && !is_release {
            return self.call_program(st, at, args);
        }
        match args {
            // these leave the old value to whoever read it
            [_, value, ..] if callee.starts_with("pith_tls_set") => {
                return self.give(st, value, THREADLOCALS, FIELD);
            }
            [closure, _, value, ..] if callee.starts_with("pith_closure_set_env") => {
                return self.give(st, value, closure, 0);
            }
            [reg, ..] if RETAINS.contains(&callee) || callee == "pith_struct_weak_retain" => {
                let view = self.view_of(st, reg);
                st.insert(
                    reg,
                    Rc::new(View {
                        counts: view.counts + 1,
                        ..view
                    }),
                );
            }
            [reg, ..] if is_release => self.release(st, at, reg, callee),
            _ => {}
        }
        // the runtime is done with its arguments before it runs a destructor
        drop_from(st, at, writes.writes_at(self.fi, at));
        let Some(row) = runtime_ownership(callee).filter(|_| !is_release) else {
            return;
        };
        for (arg, ownership) in args.iter().zip(row.args) {
            if *ownership == ArgOwnership::Consume {
                self.give(st, arg, args[0], LIST | MAP);
            }
        }
        if let Some(view) = self
            .result_of(st, callee, args, row.result.value)
            .filter(|_| !self.plain.contains(result))
        {
            st.insert(result, Rc::new(view));
        }
    }

    /// What the result of a runtime call refers to, unless that has a count.
    fn result_of(
        &self,
        st: &State<'a>,
        callee: &str,
        args: &[&'a str],
        value: ResultValue,
    ) -> Option<View<'a>> {
        if callee.starts_with("pith_tls_get") {
            let slot = args.first().and_then(|reg| self.consts.get(reg));
            let fields = slot.into_iter().copied().collect();
            return Some(View {
                places: FIELD,
                fields,
                is_root: false,
                ..View::of_root(THREADLOCALS)
            });
        }
        let ResultValue::Borrow(from) = value else {
            return None;
        };
        let from = *args.get(from)?;
        let place = if self.private.contains_key(from)
            || callee == "second"
            || callee == "pith_closure_get_env"
        {
            0
        } else if callee.contains("list_") {
            LIST
        } else {
            MAP
        };
        let mut view = self.inside(st, from, place);
        if let Some(Some(map)) = self.private.get(from) {
            view.join(&self.inside(st, map, MAP));
        }
        Some(view)
    }

    /// Give up a count of the value in `reg`.
    fn release(&self, st: &mut State<'a>, at: usize, reg: &'a str, callee: &str) {
        let mut view = self.view_of(st, reg);
        if !view.is_borrowed() {
            view.counts -= 1;
            if view.is_borrowed() {
                drop_where(st, at, |v| v.roots.contains(&reg));
            }
            st.insert(reg, Rc::new(view));
            return;
        }
        // a value goes with all that it holds, and for all the names it has
        let mut gone = vec![reg];
        let mut old_gone: &[&str] = &[];
        if view.is_root {
            add_all(&mut gone, &view.roots);
            old_gone = &view.old_roots;
        }
        let is_gone = |v: &View<'a>| {
            v.roots.iter().any(|root| gone.contains(root))
                || v.old_roots.iter().any(|root| old_gone.contains(root))
        };
        if callee == "pith_struct_release"
            && self.module.writes.reg_kinds[self.fi].get(reg) == Some(&"tuple")
        {
            // a result box leaves its payload to whoever read it
            for v in st.values_mut().filter(|v| v.is_borrowed() && is_gone(v)) {
                if v.fields
                    .iter()
                    .any(|field| *field == "ok" || *field == "err")
                {
                    let payload = Rc::make_mut(v);
                    payload.counts = 1;
                    payload.roots.retain(|root| !gone.contains(root));
                    payload.old_roots.retain(|root| !old_gone.contains(root));
                }
            }
        }
        let same_field =
            |v: &View<'a>| !v.is_root && v.fields.iter().any(|field| view.fields.contains(field));
        let was_field = !view.is_root && view.places & FIELD != 0;
        drop_where(st, at, |v| is_gone(v) || was_field && same_field(v));
        view.drop_at(at);
        st.insert(reg, Rc::new(view));
    }
}

/// Whether a slot or a global never has a value with a count.
fn holds_number(parsed: &ParsedIr<'_>, f: &Func<'_>, slot: &str) -> bool {
    f.kinds
        .get(slot)
        .or_else(|| parsed.globals.get(slot))
        .is_some_and(|kind| SCALAR_KINDS.contains(kind))
}

/// The names of `is_renamed` have another value from here on.
fn rename_roots<'a>(st: &mut State<'a>, is_renamed: impl Fn(&str) -> bool) {
    for view in st.values_mut() {
        if view.roots.iter().any(|root| is_renamed(root)) {
            let view = Rc::make_mut(view);
            let (old, roots): (Vec<&str>, Vec<&str>) =
                view.roots.iter().partition(|root| is_renamed(root));
            view.roots = roots;
            add_all(&mut view.old_roots, &old);
        }
    }
}

/// The values that `is_gone` picks can be gone after the instruction at `at`, but for
/// those with a count of their own.
fn drop_where<'a>(st: &mut State<'a>, at: usize, is_gone: impl Fn(&View<'a>) -> bool) {
    for view in st.values_mut() {
        if view.is_borrowed() && is_gone(view) {
            Rc::make_mut(view).drop_at(at);
        }
    }
}

/// The values in `places` can be gone after the instruction at `at`. One with a count of
/// its own needs it from here on.
fn drop_from(st: &mut State<'_>, at: usize, places: Places) {
    for view in st.values_mut().filter(|view| view.places & places != 0) {
        Rc::make_mut(view).drop_at(at);
    }
}

/// Bring the end of one block to the start of another, and say whether that changed
/// anything there.
fn arrive<'a>(start: &mut Option<State<'a>>, end: &State<'a>) -> bool {
    let Some(start) = start else {
        *start = Some(end.clone());
        return true;
    };
    let mut has_changed = false;
    for (name, view) in end {
        match start.get_mut(name) {
            Some(known) if known == view => {}
            Some(known) => has_changed |= Rc::make_mut(known).join(view),
            None => {
                start.insert(name, view.clone());
                has_changed = true;
            }
        }
    }
    has_changed
}

/// The registers and slots with a copy that the runtime made for a loop of `f` and that
/// goes nowhere else: `f` reads and releases it, and that is all.
fn private_copies<'a>(parsed: &ParsedIr<'a>, f: &Func<'a>) -> HashMap<&'a str, Option<&'a str>> {
    let mut copies: HashMap<&str, Option<&str>> = HashMap::new();
    let mut shared: HashSet<&str> = HashSet::new();
    let mut same: Vec<(&str, &str)> = Vec::new();
    for ins in &f.body {
        match ins[0] {
            "call" if ins.len() > 5 && !parsed.user_funcs.contains(ins[2]) => {
                if COPYING_NAME_PARTS.iter().any(|part| ins[2].contains(part)) {
                    copies.insert(ins[1], ins[2].ends_with("_borrowed").then_some(ins[5]));
                }
                let args = &ins[5..];
                let row = runtime_ownership(ins[2]).filter(|_| evicts_from(ins[2]) == 0);
                let is_kept = |i: usize| {
                    row.is_none_or(|row| row.args.get(i) == Some(&ArgOwnership::Consume))
                };
                if !is_release(ins[2]) {
                    shared.extend(
                        args.iter()
                            .enumerate()
                            .filter(|(i, _)| is_kept(*i))
                            .map(|(_, arg)| *arg),
                    );
                }
            }
            "load" | "field" | "store" if ins.len() > 2 => {
                if let Some(&map) = copies.get(ins[2]) {
                    copies.insert(ins[1], map);
                    same.push((ins[1], ins[2]));
                } else if ins[0] == "store" {
                    shared.insert(ins[1]);
                }
            }
            _ => shared.extend(reads(ins)),
        }
    }
    if copies.is_empty() {
        return copies;
    }
    // a name that shares its value shares it for the others
    loop {
        let before = shared.len();
        for (a, b) in &same {
            if shared.contains(a) || shared.contains(b) || parsed.global_decls.contains(a) {
                shared.extend([a, b]);
            }
        }
        if shared.len() == before {
            break;
        }
    }
    copies.retain(|name, _| !shared.contains(name));
    copies
}
