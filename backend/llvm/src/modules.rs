//! The lowered functions as LLVM modules.
//!
//! LLVM works on one module at a time, so a large program is cut into several that
//! can be compiled side by side. Short functions are copied into the modules that
//! call them, so that LLVM can still inline them there.

use crate::lower::{ret_type, sym};
use crate::program::Program;
use crate::{runtime_info, traces};
use pith_runtime::abi::{CSTRING_ALIGN, CSTRING_STATIC_MAGIC};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write;

/// What a function adds to a module's size besides its lines.
const FUNCTION_COST: usize = 20;
/// IR lines one shard aims for, when the caller names no shard count.
const SHARD_LINES: usize = 6000;

/// A function longer than this gets a shard of its own and the cheap passes,
/// because the full pipeline takes seconds on one. The cheap code can run three
/// times slower, so the limit sits above a decoder for a wide struct (about
/// 3,600 lines) and below the TLS handshakes (6,600 and up), which run once per
/// connection.
const HUGE_LINES: usize = 5000;

/// A function this short is copied into each shard that calls it, so it can
/// still be inlined there.
pub(crate) const COPIED_LINES: usize = 40;

/// One LLVM module's text.
pub struct Shard {
    pub text: String,
    /// holds one huge function, which is worth only the cheap passes
    pub cheap: bool,
}

/// The functions of one module, as positions in the program's order.
struct Plan {
    members: Vec<usize>,
    cheap: bool,
}

/// The program's literals and globals.
struct Data {
    definitions: String,
    /// how another module declares each, by name
    declarations: BTreeMap<String, String>,
}

/// Which functions call which, and which module each is in.
struct Calls<'a> {
    index: HashMap<&'a str, usize>,
    callees: Vec<Vec<usize>>,
    home: Vec<usize>,
}

/// The names spelled `@"<kind>.<name>"` in some LLVM text.
fn names<'t>(text: &'t str, kind: &str) -> HashSet<&'t str> {
    text.split(&format!("@\"{kind}.")).skip(1).filter_map(|p| p.split('"').next()).collect()
}

/// Cut the functions into runs of about equal size, in source order. A huge one
/// stands alone.
fn plan(program: &Program<'_>, total: usize, count: usize) -> Vec<Plan> {
    let split = count > 1;
    let target = total.div_ceil(count.max(1));
    let mut plan = Vec::new();
    let mut run = Vec::new();
    let mut size = 0;
    for (i, f) in program.order.iter().enumerate() {
        if split && f.body.len() > HUGE_LINES {
            plan.push(Plan { members: vec![i], cheap: true });
            continue;
        }
        run.push(i);
        size += f.body.len() + FUNCTION_COST;
        if split && size >= target {
            plan.push(Plan { members: std::mem::take(&mut run), cheap: false });
            size = 0;
        }
    }
    if !run.is_empty() {
        plan.push(Plan { members: run, cheap: false });
    }
    plan
}

/// A literal's bytes as LLVM spells them.
fn escaped(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes().chain([0]) {
        if b.is_ascii_alphanumeric() || b == b' ' {
            out.push(b as char);
        } else {
            let _ = write!(out, "\\{b:02X}");
        }
    }
    out
}

fn data(program: &Program<'_>, linkage: &str) -> Data {
    let mut definitions = String::new();
    let mut declarations = BTreeMap::new();
    for literal in &program.literals {
        let name = &literal.name;
        let n = literal.text.len();
        let ty = format!("{{ i32, i32, i64, [{} x i8] }}", n + 1);
        let _ = writeln!(
            definitions,
            "@\"{name}\" = {linkage} constant {ty} {{ i32 {CSTRING_STATIC_MAGIC}, i32 0, i64 {n}, [{} x i8] c\"{}\" }}, align {CSTRING_ALIGN}",
            n + 1,
            escaped(&literal.text)
        );
        declarations.insert(name.clone(), format!("@\"{name}\" = external hidden constant {ty}, align {CSTRING_ALIGN}\n"));
    }
    for (name, init) in &program.globals {
        let _ = writeln!(definitions, "@\"g.{name}\" = {linkage} global i64 {init}, align 8");
        declarations.insert(format!("g.{name}"), format!("@\"g.{name}\" = external hidden global i64, align 8\n"));
    }
    Data { definitions, declarations }
}

impl<'a> Calls<'a> {
    fn new(program: &Program<'a>, bodies: &[String], plan: &[Plan]) -> Self {
        let index: HashMap<&str, usize> = program.order.iter().enumerate().map(|(i, f)| (f.name, i)).collect();
        let mut home = vec![0; bodies.len()];
        for (at, module) in plan.iter().enumerate() {
            module.members.iter().for_each(|&i| home[i] = at);
        }
        let mut calls = Calls { index, callees: Vec::new(), home };
        calls.callees = bodies.iter().map(|body| calls.named_in(body)).collect();
        calls
    }

    /// The program's functions that some LLVM text names.
    fn named_in(&self, text: &str) -> Vec<usize> {
        names(text, "p").into_iter().filter_map(|name| self.index.get(name).copied()).collect()
    }

    /// The short functions of other modules to copy into module `at`: what its
    /// functions call, two calls deep.
    fn copies_for(&self, program: &Program<'_>, module: &Plan, at: usize) -> BTreeSet<usize> {
        let mut copied = BTreeSet::new();
        if module.cheap {
            return copied;
        }
        let is_short = |i: usize| program.order[i].body.len() <= COPIED_LINES && program.order[i].name != "main";
        let mut edge = module.members.clone();
        for _ in 0..2 {
            let called = edge.iter().flat_map(|&i| self.callees[i].iter().copied());
            edge = called.filter(|&c| self.home[c] != at && is_short(c)).filter(|&c| copied.insert(c)).collect();
        }
        copied
    }
}

/// The program as LLVM modules: `count` of them, or as many as its size asks for
/// when that is 0. `address` adds the address sanitizer's checks.
pub(crate) fn write(program: &Program<'_>, bodies: &[String], count: usize, address: bool) -> Vec<Shard> {
    let total: usize = program.order.iter().map(|f| f.body.len() + FUNCTION_COST).sum();
    let count = if count == 0 { total.div_ceil(SHARD_LINES) } else { count };
    let plan = plan(program, total, count);
    let data = data(program, if count > 1 { "hidden" } else { "internal" });
    let externs: String = program.externs.values().map(runtime_info::extern_declaration).collect();
    let start = runtime_info::prelude() + &runtime_info::declarations() + &externs;
    let calls = Calls::new(program, bodies, &plan);
    let is_main = |i: usize| program.order[i].name == "main";

    // the functions that another module names. the others are private to theirs
    let mut shared = vec![false; bodies.len()];
    for (i, callees) in calls.callees.iter().enumerate() {
        callees.iter().filter(|&&c| calls.home[c] != calls.home[i]).for_each(|&c| shared[c] = true);
    }
    let mut texts: Vec<String> = Vec::new();
    for (at, module) in plan.iter().enumerate() {
        let copied = calls.copies_for(program, module, at);
        copied.iter().for_each(|&c| shared[c] = true);
        let mut code = String::new();
        for &i in &module.members {
            code.push_str(&bodies[i].replacen("{LINKAGE}", if is_main(i) { "" } else { "{OWN}" }, 1));
        }
        for &i in &copied {
            code.push_str(&bodies[i].replacen("{LINKAGE}", "available_externally hidden", 1));
        }
        let mut text = start.clone();
        if at == 0 {
            text.push_str(&data.definitions);
        } else {
            for kind in ["s", "g"] {
                let mut used: Vec<&str> = names(&code, kind).into_iter().collect();
                used.sort_unstable();
                used.iter().filter_map(|n| data.declarations.get(&format!("{kind}.{n}"))).for_each(|d| text.push_str(d));
            }
        }
        let mut callees = calls.named_in(&code);
        callees.sort_unstable();
        for c in callees.into_iter().filter(|&c| calls.home[c] != at) {
            shared[c] = true;
            if !copied.contains(&c) {
                let f = program.order[c];
                let params = vec!["i64"; f.params.len()].join(", ");
                let _ = writeln!(text, "declare hidden {} {}({params}) nounwind nomerge", ret_type(f.retkind), sym(f.name));
            }
        }
        if code.contains(&traces::descriptor(0)) {
            let _ = writeln!(text, "@{} = external hidden constant i8", traces::descriptor(0));
        }
        text.push_str(&code);
        let here: Vec<usize> = module.members.iter().chain(&copied).copied().collect();
        text.push_str(&program.sources.borrow().metadata(&here));
        // no tail calls: runaway recursion has to run out of stack, not loop, and
        // a stack trace names every caller
        text.push_str("attributes #0 = { nounwind nomerge null_pointer_is_valid \"frame-pointer\"=\"all\" \"probe-stack\"=\"inline-asm\" \"disable-tail-calls\"=\"true\" }\n");
        if address {
            // clang then checks every load and store in the code, inline paths included
            text = text.replace("alwaysinline nounwind {", "alwaysinline nounwind sanitize_address {");
            text = text.replace("attributes #0 = {", "attributes #0 = { sanitize_address");
        }
        texts.push(text);
    }
    // only now is it known which functions another module names
    let finish = |(text, module): (String, &Plan)| {
        let mut owned = module.members.iter().filter(|&&i| !is_main(i));
        let mut parts = text.split("{OWN}");
        let mut out = parts.next().unwrap_or("").to_string();
        for (part, &i) in parts.zip(&mut owned) {
            out.push_str(if shared[i] { "hidden" } else { "internal" });
            out.push_str(part);
        }
        Shard { text: out, cheap: module.cheap }
    };
    texts.into_iter().zip(&plan).map(finish).collect()
}
