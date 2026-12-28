//! A whole program, as the lowering of one function sees it.

use crate::modules::COPIED_LINES;
use crate::runtime_info::{is_inline_call, wide_vectors, KEEPS_HEADERS, KEEPS_LISTS, LIST_STORES};
use crate::traces::{self, Sources};
use pith_backend_shared::dce::{collect_live_globals_and_strings, live_functions};
use pith_backend_shared::externs::{extern_functions, ExternFunction};
use pith_backend_shared::ir::{decode_string_literal, parse_i64_operand, IrFunction};
use pith_backend_shared::ir_symbols::{is_thunk, CC_REGISTER_TRACERS, INIT_GLOBALS, INIT_GLOBALS_PREFIX};
use pith_backend_shared::loop_calls::KEEPING_CALLS;
use pith_backend_shared::options::CompileOptions;
use pith_backend_shared::runtime_table::runtime_decl;
use pith_backend_shared::CompileError;
use pith_runtime::backtrace::pack_loc;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};

/// A string literal and the name its bytes go under.
pub(crate) struct Literal {
    pub(crate) name: String,
    pub(crate) text: String,
}

pub(crate) struct Program<'a> {
    /// every function in the IR, and what can be reached from `main`
    pub(crate) functions: &'a [IrFunction<'a>],
    pub(crate) live: Option<HashSet<String>>,
    /// the functions to compile, in source order
    pub(crate) order: Vec<&'a IrFunction<'a>>,
    /// the literals to compile, each text once
    pub(crate) literals: Vec<Literal>,
    pub(crate) funcs: BTreeMap<&'a str, (usize, &'a str)>,
    pub(crate) globals: BTreeMap<String, i64>,
    /// C functions, by what the IR calls them
    pub(crate) externs: BTreeMap<String, ExternFunction<'a>>,
    pub(crate) structs: HashSet<String>,
    /// literal id -> (symbol, first two bytes)
    pub(crate) strings: HashMap<String, (String, [u8; 2])>,
    pub(crate) str_globals: Vec<(String, String)>,
    pub(crate) keeps: HashSet<&'static str>,
    pub(crate) preempt: bool,
    /// a `PITH_QUARANTINE` build: every access goes through a runtime call that
    /// can tell a freed object
    pub(crate) quarantine: bool,
    /// whether vectors hold four words, so that most loops repay a scan
    pub(crate) wide: bool,
    pub(crate) entry_inits: Vec<String>,
    /// short functions with no loop that call nothing but these and inline
    /// runtime calls. a loop that calls one still counts as calling nothing.
    pub(crate) leaves: HashSet<&'a str>,
    /// functions that can't change some headers, and the mark that says which
    pub(crate) keepers: HashMap<&'a str, &'static str>,
    pub(crate) forwards: HashMap<&'a str, Forward<'a>>,
    pub(crate) sources: RefCell<Sources>,
}

/// What the lines outside functions declare.
#[derive(Default)]
pub(crate) struct Declarations<'a> {
    /// id and text
    pub(crate) literals: Vec<(String, String)>,
    pub(crate) files: HashMap<&'a str, String>,
    /// file id, line and name of each function, by symbol
    pub(crate) described: HashMap<&'a str, (&'a str, u32, String)>,
    pub(crate) structs: HashSet<String>,
    pub(crate) globals: BTreeMap<String, i64>,
    /// globals that start as a literal, and its id
    pub(crate) str_globals: Vec<(String, String)>,
}

pub(crate) fn declarations<'a>(lines: &[&'a str], live_globals: Option<&HashSet<String>>) -> Result<Declarations<'a>, CompileError> {
    let mut found = Declarations::default();
    let mut in_func = false;
    for line in lines {
        let mut parts = line.split_whitespace();
        let Some(op) = parts.next() else { continue };
        if in_func {
            in_func = op != "endfunc";
            continue;
        }
        let rest: Vec<&str> = parts.collect();
        match op {
            "func" => in_func = true,
            "string" => found.literals.push((rest[0].to_string(), decode_string_literal(line))),
            "file" if rest.len() > 1 => drop(found.files.insert(rest[0], decode_string_literal(line))),
            "func_meta" if rest.len() > 3 => {
                let about = (rest[1], rest[2].parse().unwrap_or(0), decode_string_literal(line));
                found.described.entry(rest[0]).or_insert(about);
            }
            "struct" => {
                found.structs.insert(rest[0].to_string());
            }
            "struct_alias" if found.structs.contains(rest[1]) => {
                found.structs.insert(rest[0].to_string());
            }
            "global" if live_globals.is_none_or(|s| s.contains(rest[0])) => {
                let init = match rest[1] {
                    "list" | "map" | "set" | "set_int" => 0,
                    s if s.starts_with("str:") => {
                        found.str_globals.push((rest[0].to_string(), s[4..].to_string()));
                        0
                    }
                    s => parse_i64_operand(s, "global initializer", line, rest[0])?,
                };
                found.globals.entry(rest[0].to_string()).or_insert(init);
            }
            _ => {}
        }
    }
    Ok(found)
}

/// What `main` runs first: the tracers, then the globals of each module.
fn startup_functions(funcs: &BTreeMap<&str, (usize, &str)>) -> Vec<String> {
    let named = |wanted: &dyn Fn(&str) -> bool| {
        let mut found: Vec<&str> = funcs.keys().copied().filter(|n| wanted(n)).collect();
        found.sort_by_key(|n| (n.len(), *n));
        found
    };
    let mut startup = named(&|n| n.contains(CC_REGISTER_TRACERS));
    startup.extend(named(&|n| n.starts_with(INIT_GLOBALS_PREFIX)));
    startup.extend(funcs.contains_key(INIT_GLOBALS).then_some(INIT_GLOBALS));
    startup.into_iter().map(str::to_string).collect()
}

/// What stack traces call each function in `order`, and the files they are in.
pub(crate) fn sources(order: &[&IrFunction], files: &HashMap<&str, String>, described: &HashMap<&str, (&str, u32, String)>) -> Sources {
    let mut sources = Sources::default();
    let mut numbers: HashMap<&str, u32> = HashMap::new();
    for f in order {
        let (file, line, name) = described.get(f.name).map_or(("", 0, ""), |(file, line, name)| (*file, *line, name));
        let file = files.get(file).map_or(0, |path| {
            *numbers.entry(file).or_insert_with(|| {
                sources.files.push(path.clone());
                sources.files.len() as u32
            })
        });
        let name = if is_thunk(f.name) { "" } else if name.is_empty() { f.name } else { name };
        sources.functions.push(traces::Function { name: name.to_string(), defined: pack_loc(file, line) });
    }
    sources
}

/// A function's variables. A call to one of these names is a call to the closure
/// it holds, whatever function has the same name.
pub(crate) fn locals<'f>(f: &'f IrFunction<'_>) -> HashSet<&'f str> {
    let stored = f.body.iter().filter_map(|line| line.trim_start().strip_prefix("store ")?.split_whitespace().next());
    f.params.iter().map(String::as_str).chain(stored).collect()
}

/// A function that only passes its arguments to a runtime call, so that a call
/// to it can be that runtime call.
#[derive(Clone, Copy)]
pub(crate) struct Forward<'a> {
    pub(crate) name: &'a str,
    /// the kind of the result
    pub(crate) kind: &'a str,
    /// the function's number and the line of its call, for stack traces
    pub(crate) number: usize,
    pub(crate) line: u32,
}

/// What a function forwards to, when that is all it does.
pub(crate) fn forward<'a>(f: &IrFunction<'a>, number: usize, program: &Program<'_>) -> Option<Forward<'a>> {
    let all: Vec<Vec<&str>> = f.body.iter().map(|l| l.split_whitespace().collect()).collect();
    let locs = all.iter().take_while(|t| t.first() != Some(&"call")).filter(|t| t.first() == Some(&"loc"));
    let line = locs.last().and_then(|t| t.get(1)?.parse().ok()).unwrap_or(0);
    let code: Vec<&Vec<&str>> = all.iter().filter(|t| !matches!(t.first(), None | Some(&("loc" | "param")))).collect();
    let n = f.params.len();
    let (loads, rest) = code.split_at_checked(n)?;
    let [call, ret, ..] = rest else { return None };
    let passes = loads.iter().zip(&f.params).all(|(t, p)| t[0] == "load" && t[2] == p);
    let is_call = call[0] == "call" && call[4].parse() == Ok(n) && call[5..].iter().eq(loads.iter().map(|t| &t[1]));
    let known = !program.funcs.contains_key(call.get(2)?) && !program.globals.contains_key(call[2]) && runtime_decl(call[2]).is_some();
    let forwards = passes && is_call && known && ret[0] == "ret" && ret[1] == call[1] && !f.params.iter().any(|p| p == call[2]);
    forwards.then(|| Forward { name: call[2], kind: call[3], number, line })
}

/// Whether a function runs a few instructions and returns: no jump back, and no
/// call but inline ones and other leaves.
pub(crate) fn is_leaf(f: &IrFunction<'_>, program: &Program<'_>) -> bool {
    let mut seen: HashSet<&str> = HashSet::new();
    let locals = locals(f);
    f.body.iter().all(|line| {
        let t: Vec<&str> = line.split_whitespace().collect();
        match t.first().copied() {
            Some("label") => seen.insert(t[1]),
            Some("jmp") => !seen.contains(t[1]),
            Some("brif") => !seen.contains(t[2]) && !seen.contains(t[3]),
            // a store that releases the old element could free what the caller's
            // loop borrows
            Some("call") if LIST_STORES.contains(&t[2]) && !t[2].contains("scalar") => false,
            Some("call") => program.steady_call(t[2]) && !locals.contains(t[2]),
            Some("rcall" | "calli" | "callc" | "concat" | "concatn" | "appendn" | "salloc" | "closure_ref") => false,
            _ => true,
        }
    })
}

/// The functions `mark` is true of: all they call are runtime functions it is
/// true of, and each other.
pub(crate) fn header_keepers<'a>(order: &[&IrFunction<'a>], program: &Program<'_>, mark: &str) -> HashSet<&'a str> {
    let strings = mark == KEEPS_LISTS;
    let mut calls: Vec<(&'a str, Vec<&'a str>)> = Vec::new();
    for f in order {
        let mut own = Vec::new();
        let locals = locals(f);
        let ok = f.body.iter().all(|line| {
            let mut t = line.split_whitespace();
            let callee = match t.next() {
                Some("call") => t.nth(1),
                Some("rcall") => t.nth(2),
                Some("concat" | "concatn" | "appendn") => return strings,
                Some("calli" | "callc" | "salloc" | "closure_ref") => return false,
                _ => return true,
            };
            let Some(callee) = callee.filter(|c| !locals.contains(c)) else { return false };
            if program.funcs.contains_key(callee) {
                own.push(callee);
                return true;
            }
            !program.globals.contains_key(callee) && (program.keeps_lists(callee) && (strings || callee != "pith_cstring_release"))
        });
        if ok {
            calls.push((f.name, own));
        }
    }
    let mut keepers: HashSet<&'a str> = calls.iter().map(|(name, _)| *name).collect();
    loop {
        let before = keepers.len();
        for (name, own) in &calls {
            if own.iter().any(|c| !keepers.contains(c)) {
                keepers.remove(name);
            }
        }
        if keepers.len() == before {
            return keepers;
        }
    }
}

impl<'a> Program<'a> {
    pub(crate) fn read(lines: &[&'a str], functions: &'a [IrFunction<'a>], options: &CompileOptions) -> Result<Self, CompileError> {
        let live = live_functions(functions);
        let (live_globals, live_strings) = collect_live_globals_and_strings(functions, live.as_ref());
        let mut funcs = BTreeMap::new();
        let mut order: Vec<&IrFunction> = Vec::new();
        for f in functions {
            if live.as_ref().is_none_or(|s| s.contains(f.name)) && !funcs.contains_key(f.name) {
                funcs.insert(f.name, (f.params.len(), f.retkind));
                order.push(f);
            }
        }
        let declared = declarations(lines, live_globals.as_ref())?;
        let externs = extern_functions(lines.iter().copied()).map_err(CompileError::ModuleError)?;
        let mut program = Program {
            functions,
            live,
            literals: Vec::new(),
            entry_inits: startup_functions(&funcs),
            funcs,
            globals: declared.globals,
            externs: externs.into_iter().map(|function| (function.callee(), function)).collect(),
            structs: declared.structs,
            strings: HashMap::new(),
            str_globals: declared.str_globals,
            keeps: KEEPING_CALLS.iter().copied().flatten().copied().collect(),
            preempt: options.green_preempt,
            quarantine: options.quarantine,
            wide: wide_vectors(),
            leaves: HashSet::new(),
            keepers: HashMap::new(),
            forwards: HashMap::new(),
            sources: RefCell::new(sources(&order, &declared.files, &declared.described)),
            order,
        };
        program.keep_literals(declared.literals, live_strings.as_ref());
        program.forwards =
            program.order.iter().enumerate().filter_map(|(i, f)| Some((f.name, forward(f, i, &program)?))).collect();
        program.find_leaves();
        for mark in [KEEPS_LISTS, KEEPS_HEADERS] {
            let found = header_keepers(&program.order, &program, mark);
            program.keepers.extend(found.into_iter().map(|name| (name, mark)));
        }
        Ok(program)
    }

    fn keep_literals(&mut self, literals: Vec<(String, String)>, live: Option<&HashSet<String>>) {
        let needed: HashSet<&String> = self.str_globals.iter().map(|(_, s)| s).collect();
        let mut by_text: HashMap<String, String> = HashMap::new();
        for (id, text) in literals {
            if live.is_some_and(|s| !s.contains(&id)) && !needed.contains(&id) {
                continue;
            }
            let mut bytes = text.bytes();
            let prefix = [bytes.next().unwrap_or(0), bytes.next().unwrap_or(0)];
            let symbol = by_text.entry(text).or_insert_with_key(|text| {
                let name = format!("s.{id}");
                let symbol = format!("@\"{name}\"");
                self.literals.push(Literal { name, text: text.clone() });
                symbol
            });
            self.strings.insert(id, (symbol.clone(), prefix));
        }
    }

    /// A leaf may call one found earlier, so this looks until nothing is added.
    fn find_leaves(&mut self) {
        loop {
            let short = self.order.iter().filter(|f| f.body.len() <= COPIED_LINES);
            let found: Vec<&str> =
                short.filter(|f| !self.leaves.contains(f.name) && is_leaf(f, self)).map(|f| f.name).collect();
            if found.is_empty() {
                return;
            }
            self.leaves.extend(found);
        }
    }

    /// Whether a call to `name` reaches the runtime, not a function or a closure
    /// of the program's own.
    pub(crate) fn is_builtin(&self, name: &str, vars: &HashSet<String>) -> bool {
        !self.funcs.contains_key(name) && !self.globals.contains_key(name) && !vars.contains(name)
    }

    /// The mark for a call to `name`, if it leaves headers alone.
    pub(crate) fn keeps(&self, name: &str) -> &'static str {
        match self.keepers.get(name) {
            Some(mark) => mark,
            None if self.keeps.contains(name) && !self.funcs.contains_key(name) => KEEPS_HEADERS,
            None => "",
        }
    }

    /// Whether a runtime call leaves the headers of every list and bytes alone.
    pub(crate) fn keeps_lists(&self, name: &str) -> bool {
        let frees = LIST_STORES.contains(&name) && !name.contains("scalar");
        name == "pith_cstring_release" || self.keeps.contains(name) || is_inline_call(name) && !frees
    }

    /// A call that takes a few instructions and frees nothing.
    pub(crate) fn steady_call(&self, name: &str) -> bool {
        if self.funcs.contains_key(name) {
            return self.leaves.contains(name);
        }
        is_inline_call(name) && !self.globals.contains_key(name)
    }
}
