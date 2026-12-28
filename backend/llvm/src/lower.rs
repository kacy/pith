//! One function's IR as LLVM text.
//!
//! A variable is a stack slot named `x.<name>`, a register is the LLVM value that
//! computed it, and a label `a` is the block `L.a`. A counted loop gets more blocks:
//! `O.a` polls and sizes a batch, `T.a` tests what the batch needs, and `F.a` and
//! `V.a` are copies of the loop without the checks that the test covers.

use crate::forks::{forks, Fork, Way};
use crate::loops::{calls_out, counted_loops, definitions, Bound, Counted, Jumps};
use crate::program::{locals, Forward, Program};
use crate::runtime_info::{
    element_call, llvm_type, machine_type, read_kind, runtime_call, runtime_ret, Kind, KEEPS_HEADERS, KEEPS_LISTS, LIST_STORES, TRAP,
};
use crate::sizes::{Access, Copied, Size, Sizes, BATCH};
use crate::{err, traces};
use pith_backend_shared::closure_opt::{build_closure_opt_ctx, optimize_closures};
use pith_backend_shared::dce::filter_tracer_reg_body;
use pith_backend_shared::externs::{ExternFunction, MachineType};
use pith_backend_shared::ir::{parse_i64_operand, IrFunction};
use pith_backend_shared::ir_symbols::CC_REGISTER_TRACERS;
use pith_backend_shared::runtime_table::{runtime_decl, RuntimeDecl};
use pith_backend_shared::CompileError;
use pith_runtime::abi::*;
use pith_runtime::backtrace::unpack_loc;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write;

pub(crate) fn sym(name: &str) -> String {
    if name == "main" { "@main".into() } else { format!("@\"p.{name}\"") }
}

pub(crate) fn ret_type(retkind: &str) -> &'static str {
    match retkind {
        "result_reg" => "{i64, i64}",
        "result_reg_f" => "{i64, double}",
        _ => "i64",
    }
}

/// The variables every store gives a float. Assume that all are, and drop one at
/// a store of anything else until no more go.
fn float_vars(toks: &[Vec<&str>], vars: &HashSet<String>) -> HashSet<String> {
    let mut defs: HashMap<&str, &Vec<&str>> = HashMap::new();
    let mut stores: Vec<(&str, &str)> = Vec::new();
    for t in toks.iter().filter(|t| t.len() > 2) {
        match t[0] {
            "store" => stores.push((t[1], t[2])),
            "label" | "jmp" | "brif" | "loc" | "sstore" => {}
            _ => drop(defs.insert(t[1], t)),
        }
    }
    let mut floats: HashSet<String> = stores.iter().filter(|(v, _)| vars.contains(*v)).map(|(v, _)| v.to_string()).collect();
    loop {
        let before = floats.len();
        for (v, r) in &stores {
            let float = defs.get(r).is_some_and(|d| match d[0] {
                "fadd" | "fsub" | "fmul" | "fdiv" | "fconst" => true,
                "load" => floats.contains(d[2]),
                "field" => d.get(4) == Some(&"float"),
                "call" => d.get(3) == Some(&"float"),
                _ => false,
            });
            if !float {
                floats.remove(*v);
            }
        }
        if floats.len() == before {
            return floats;
        }
    }
}

pub(crate) struct Func<'a> {
    pub(crate) program: &'a Program<'a>,
    pub(crate) f: &'a IrFunction<'a>,
    /// the function's number in the sources, and the metadata number of the
    /// source line being lowered
    pub(crate) number: usize,
    pub(crate) place: usize,
    /// the calls, by index, that became the runtime call they forward to
    forwarded: HashMap<usize, Forward<'a>>,
    regs: HashMap<usize, String>,
    /// the float form of registers that have one
    floats: HashMap<usize, String>,
    /// variables that only ever hold floats, kept as such so that a loop's
    /// running values stay in float registers
    float_vars: HashSet<String>,
    /// registers that hold a literal's address, for `s == "literal"`
    pub(crate) literals: HashMap<usize, [u8; 2]>,
    pub(crate) vars: HashSet<String>,
    pub(crate) allocas: String,
    pub(crate) out: String,
    pub(crate) next: usize,
    seen_labels: HashSet<String>,
    terminated: bool,
    /// loops that poll once per batch, by header
    pub(crate) counted: HashMap<&'a str, Counted<'a>>,
    /// while lowering a loop's unchecked copy: its labels, and the checked
    /// operations a batch's size test covers, by result register
    pub(crate) copy: Option<Copied<'a>>,
    /// the line being lowered
    pub(crate) line: usize,
    /// what the current batch's scans found, by list variable and offset
    pub(crate) scanned: HashMap<(String, i64), String>,
    /// values that hold a live closure or a new struct for certain
    vouched: HashSet<String>,
    /// see `filled_structs`
    pub(crate) filled: HashMap<usize, usize>,
    /// the branches to run both ways of, by line
    pub(crate) forks: HashMap<usize, Fork<'a>>,
    /// labels on rare paths
    pub(crate) cold: HashSet<&'a str>,
    /// what to read the headers of ahead of the loop that starts at each line
    touches: HashMap<usize, Vec<&'a str>>,
    /// the variables with a view of their text or bytes kept next to them
    views: BTreeMap<&'a str, Kind>,
    /// that view, for a value loaded from such a variable
    viewed: HashMap<String, (Kind, String)>,
    /// the header of the counted loop each line tests for
    pub(crate) tests: HashMap<usize, &'a str>,
    /// the loops that have to know about the call on a line, by header label
    noted: HashMap<usize, Vec<&'a str>>,
    /// variables whose only value is a string literal, and its first two bytes
    literal_vars: HashMap<&'a str, [u8; 2]>,
}

/// Fewest passes in a batch worth reading the elements for first.
const SCAN_PASSES: usize = 32;

/// A loop that can leave early makes checked passes until its counter reaches a
/// multiple of this, a power of two, and only then gets a batch.
const EARLY_PASSES: usize = 16;

/// How many fields the lines after each struct allocation store, from the first
/// one on and with nothing between them, by the line of the allocation.
fn filled_structs(toks: &[Vec<&str>]) -> HashMap<usize, usize> {
    let allocs = toks.iter().enumerate().filter(|(_, t)| t.len() > 5 && t[0] == "call" && t[2] == "pith_struct_alloc");
    allocs
        .map(|(line, alloc)| {
            let stores = toks[line + 1..].iter().zip(0usize..);
            (line, stores.take_while(|(t, i)| t.len() == 4 && t[0] == "sstore" && t[1] == alloc[1] && t[2] == i.to_string()).count())
        })
        .filter(|(_, fields)| *fields > 0)
        .collect()
}

/// One batch of a counted loop: where its counter starts and stops, and where
/// the elements it accesses begin, by variable.
struct Batch<'a> {
    header: &'a str,
    counter: String,
    stop: String,
    elements: BTreeMap<(&'a str, Kind), String>,
}

impl<'a> Func<'a> {
    pub(crate) fn new(program: &'a Program<'a>, f: &'a IrFunction<'a>, number: usize) -> Self {
        let mut sources = program.sources.borrow_mut();
        let line = unpack_loc(sources.functions[number].defined).1;
        Func {
            program, f, number,
            place: sources.place(number, line, 0),
            forwarded: HashMap::new(),
            regs: HashMap::new(),
            floats: HashMap::new(),
            float_vars: HashSet::new(),
            literals: HashMap::new(),
            vars: HashSet::new(),
            allocas: String::new(),
            out: String::new(),
            next: 0,
            seen_labels: HashSet::new(),
            terminated: false,
            counted: HashMap::new(),
            copy: None,
            line: 0,
            scanned: HashMap::new(),
            vouched: HashSet::new(),
            filled: HashMap::new(),
            forks: HashMap::new(),
            cold: HashSet::new(),
            touches: HashMap::new(),
            views: BTreeMap::new(),
            viewed: HashMap::new(),
            tests: HashMap::new(),
            noted: HashMap::new(),
            literal_vars: HashMap::new(),
        }
    }

    /// Emit `%vN = <text>` and return `%vN`.
    fn ins(&mut self, text: &str) -> String {
        let v = format!("%v{}", self.next);
        self.next += 1;
        self.stmt(&format!("{v} = {text}"));
        v
    }

    /// Emit one instruction. A call says which source line it is on, for stack
    /// traces.
    fn stmt(&mut self, text: &str) {
        let _ = write!(self.out, "  {text}");
        if text.starts_with("call ") || text.contains(" = call ") {
            let _ = write!(self.out, ", !dbg !{}", self.place);
        }
        self.out.push('\n');
    }

    pub(crate) fn reg(&self, token: &str) -> Result<String, CompileError> {
        match token.parse::<usize>().ok().and_then(|r| self.regs.get(&r)) {
            Some(v) => Ok(v.clone()),
            None => err(format!("missing register {token} in {}", self.f.name)),
        }
    }

    fn set(&mut self, token: &str, value: String) -> Result<(), CompileError> {
        let Ok(r) = token.parse::<usize>() else {
            return err(format!("bad register {token} in {}", self.f.name));
        };
        self.literals.remove(&r);
        self.floats.remove(&r);
        self.regs.insert(r, value);
        Ok(())
    }

    fn double(&mut self, token: &str) -> Result<String, CompileError> {
        let v = self.reg(token)?;
        if let Some(f) = token.parse().ok().and_then(|r: usize| self.floats.get(&r)) {
            return Ok(f.clone());
        }
        Ok(self.ins(&format!("bitcast i64 {v} to double")))
    }

    fn set_double(&mut self, token: &str, value: &str) -> Result<(), CompileError> {
        let v = self.ins(&format!("bitcast double {value} to i64"));
        self.set(token, v)?;
        if let Ok(r) = token.parse() {
            self.floats.insert(r, value.to_string());
        }
        Ok(())
    }

    fn set_bool(&mut self, token: &str, value: &str) -> Result<(), CompileError> {
        let v = self.ins(&format!("zext i1 {value} to i64"));
        self.set(token, v)
    }

    pub(crate) fn lower(mut self, body: &[&'a str], out: &mut String) -> Result<(), CompileError> {
        let name = self.f.name;
        let params: Vec<String> = (0..self.f.params.len()).map(|i| format!("i64 %a{i}")).collect();
        for (i, p) in self.f.params.iter().enumerate() {
            let _ = writeln!(self.allocas, "  %\"x.{p}\" = alloca i64, align 8");
            let _ = writeln!(self.out, "  store i64 %a{i}, ptr %\"x.{p}\", align 8");
            self.vars.insert(p.clone());
            self.regs.insert(i, format!("%a{i}"));
        }
        let own_closure = self.f.params.first().is_some_and(|p| p == "__closure")
            && !body.iter().any(|l| l.trim_start().starts_with("store __closure "));
        if own_closure {
            self.vouched.insert("%a0".into());
        }
        let mut toks: Vec<Vec<&str>> = body.iter().map(|l| l.split_whitespace().collect()).collect();
        let locals = locals(self.f);
        for (i, t) in toks.iter_mut().enumerate().filter(|(_, t)| t.first() == Some(&"call") && !locals.contains(t[2])) {
            if let Some(to) = self.program.forwards.get(t[2]).filter(|to| !locals.contains(to.name)) {
                (t[2], t[3]) = (to.name, to.kind);
                self.forwarded.insert(i, *to);
            }
        }
        for t in &toks {
            if t.len() >= 3 && t[0] == "store" && !self.program.globals.contains_key(t[1]) && !self.vars.contains(t[1]) {
                let _ = writeln!(self.allocas, "  %\"x.{}\" = alloca i64, align 8", t[1]);
                let _ = writeln!(self.out, "  store i64 0, ptr %\"x.{}\", align 8", t[1]);
                self.vars.insert(t[1].to_string());
            }
        }
        self.float_vars = float_vars(&toks, &self.vars);
        self.cold = toks.iter().filter(|t| t.len() == 3 && t[0] == "label" && t[2] == "cold").map(|t| t[1]).collect();
        let mut stores: HashMap<&'a str, usize> = HashMap::new();
        for t in toks.iter().filter(|t| t.len() >= 3 && t[0] == "store") {
            *stores.entry(t[1]).or_default() += 1;
        }
        for pair in toks.windows(2) {
            let (Some(&"strref"), Some(&"store")) = (pair[0].first(), pair[1].first()) else { continue };
            let (literal, store) = (&pair[0], &pair[1]);
            let once = stores.get(store[1]) == Some(&1) && !self.f.params.iter().any(|p| p == store[1]);
            if store[2] == literal[1] && once && self.vars.contains(store[1]) {
                if let Some((_, prefix)) = self.program.strings.get(literal[2]) {
                    self.literal_vars.insert(store[1], *prefix);
                }
            }
        }
        self.filled = filled_structs(&toks);
        let jumps = Jumps::new(&toks);
        self.forks = forks(&toks, &jumps, &self.vars);
        if self.program.preempt && !self.program.quarantine {
            self.counted = counted_loops(&toks, &jumps, self.program, &self.vars);
            self.touches = self.touches(&toks, &jumps, &stores);
            self.tests = self.counted.iter().map(|(header, c)| (c.test, *header)).collect();
            let mut headers: Vec<(usize, &str)> = self.counted.iter().map(|(header, c)| (c.lines.start, *header)).collect();
            headers.sort_unstable();
            for (_, header) in headers {
                let _ = writeln!(self.allocas, "  %\"n.{header}\" = alloca i64, align 8");
                let c = &self.counted[header];
                if c.calls {
                    let _ = writeln!(self.allocas, "  %\"c.{header}\" = alloca i1, align 1");
                    for line in c.lines.clone().filter(|&l| calls_out(&toks[l], self.program, &self.vars)) {
                        self.noted.entry(line).or_default().push(header);
                    }
                }
            }
        }
        if !self.program.quarantine {
            self.views = self.views(&toks, &jumps);
        }
        for (var, kind) in self.views.clone() {
            let _ = writeln!(self.allocas, "  %\"w.{var}\" = alloca {{ptr, i64}}, align 8");
            let set = self.ins(&format!("load i64, ptr %\"x.{var}\", align 8"));
            self.keep_view(var, kind, &set);
        }
        if name == "main" {
            self.main_prologue(&toks);
        }
        self.lines(&toks, body, 0..toks.len())?;
        if !self.terminated {
            let ty = ret_type(self.f.retkind);
            self.stmt(&format!("ret {ty} {}", if ty == "i64" { "0" } else { "zeroinitializer" }));
        }
        let _ = writeln!(
            out,
            "define {{LINKAGE}} {} {}({}) #0 align 64 !dbg !{} {{\nentry:\n{}{}}}\n",
            ret_type(self.f.retkind), sym(name), params.join(", "), self.program.sources.borrow().scope(self.number), self.allocas, self.out
        );
        Ok(())
    }

    /// The variables whose text or bytes a loop reads and never sets. A view of
    /// what they hold, taken when they are set, saves the loop from looking at
    /// the header again after every call that could have written to memory.
    fn views(&self, toks: &[Vec<&'a str>], jumps: &Jumps<'a>) -> BTreeMap<&'a str, Kind> {
        let mut found = BTreeMap::new();
        for (&start, &end) in &jumps.back {
            let region = &toks[start..=end];
            let set: HashSet<&str> = region.iter().filter(|t| t.first() == Some(&"store")).map(|t| t[1]).collect();
            for (var, kind) in self.reads(region) {
                if kind != Kind::List && !set.contains(var) {
                    found.entry(var).or_insert(kind);
                }
            }
        }
        found
    }

    /// The variables whose elements or length a loop reads.
    fn reads(&self, region: &[Vec<&'a str>]) -> Vec<(&'a str, Kind)> {
        let defs = definitions(region);
        let mut found = Vec::new();
        for t in region {
            let Some((name, args)) = runtime_call(t).filter(|(name, _)| self.program.is_builtin(name, &self.vars)) else { continue };
            let Some(kind) = read_kind(name) else { continue };
            let from = defs.get(args[0]).copied().flatten().map(|l| &region[l]).filter(|d| d[0] == "load" && self.vars.contains(d[2]));
            if let Some(d) = from.filter(|d| !found.contains(&(d[2], kind))) {
                found.push((d[2], kind));
            }
        }
        found
    }

    /// Take a view of the value a variable was just set to.
    fn keep_view(&mut self, var: &str, kind: Kind, value: &str) {
        let view = self.ins(&format!("call {{ptr, i64}} @pith.{}(i64 {value})", kind.view()));
        self.stmt(&format!("store {{ptr, i64}} {view}, ptr %\"w.{var}\", align 8"));
    }

    /// A view of a value: the one kept with the variable it came from, or a new one.
    fn view(&mut self, kind: Kind, value: &str) -> String {
        match self.viewed.get(value) {
            Some((of, view)) if *of == kind => view.clone(),
            _ => self.ins(&format!("call {{ptr, i64}} @pith.{}(i64 {value})", kind.view())),
        }
    }

    /// Load a variable, and the view kept with it.
    fn load(&mut self, var: &str) -> String {
        let value = self.ins(&format!("load i64, ptr %\"x.{var}\", align 8"));
        if let Some(&kind) = self.views.get(var) {
            let view = self.ins(&format!("load {{ptr, i64}}, ptr %\"w.{var}\", align 8"));
            self.viewed.insert(value.clone(), (kind, view));
        }
        value
    }

    /// The lists whose headers are worth reading ahead of each loop: those it
    /// can't change or free, held in a variable set once, before it. Such a
    /// variable is live when the loop starts, since the loop reads it.
    fn touches(&self, toks: &[Vec<&'a str>], jumps: &Jumps<'a>, stores: &HashMap<&'a str, usize>) -> HashMap<usize, Vec<&'a str>> {
        let mut found = HashMap::new();
        let mut done = 0;
        for (&start, &end) in jumps.back.iter() {
            let region = &toks[start..=end];
            let steady = region.iter().all(|t| match t.first().copied() {
                Some("call" | "rcall") => {
                    let name = if t[0] == "call" { t[2] } else { t[3] };
                    let builtin = self.program.is_builtin(name, &self.vars);
                    !self.vars.contains(name) && (!self.program.keeps(name).is_empty() || builtin && self.program.keeps_lists(name))
                }
                Some("calli" | "callc" | "salloc" | "closure_ref") => false,
                _ => true,
            });
            if start < done || !steady || self.counted.get(toks[start][1]).is_some_and(|c| c.copied) {
                continue;
            }
            let set_before = |v: &str| {
                let param = self.f.params.iter().any(|p| p == v);
                let set = |t: &Vec<&str>| t.first() == Some(&"store") && t[1] == v;
                let once = stores.get(v).copied().unwrap_or(0) + usize::from(param) == 1;
                self.vars.contains(v) && once && (param || toks[..start].iter().any(set))
            };
            let lists = self.reads(region).into_iter().filter(|(v, kind)| *kind == Kind::List && set_before(v)).map(|(v, _)| v).collect();
            done = end;
            found.insert(start, lists);
        }
        found
    }

    pub(crate) fn lines(&mut self, toks: &[Vec<&'a str>], body: &[&'a str], range: std::ops::Range<usize>) -> Result<(), CompileError> {
        let mut next = range.start;
        for i in range {
            let t = &toks[i];
            if i < next {
                continue;
            }
            if let ["loc", line, ..] = t[..] {
                self.place = self.program.sources.borrow_mut().place(self.number, line.parse().unwrap_or(0), 0);
                continue;
            }
            if t.is_empty() || t[0].starts_with([';', '#']) || t[0] == "loc" {
                continue;
            }
            if self.terminated && t[0] != "label" {
                continue;
            }
            if !self.terminated && self.copy.is_none() {
                for var in self.touches.get(&i).cloned().unwrap_or_default() {
                    let h = self.ins(&format!("load i64, ptr %\"x.{var}\", align 8"));
                    self.stmt(&format!("call void @pith.touch_list(i64 {h})"));
                }
            }
            self.line = i;
            if t[0] == "label" && self.copy.is_none() && self.counted.contains_key(t[1]) {
                self.outer_loop(t[1], toks, body)?;
            }
            // the outer loop has made this test already, except for a loop that
            // starts with a few passes of its own
            let test = self.tests.get(&i).map(|h| &self.counted[h]);
            if let Some(c) = test.filter(|c| c.exit.is_some() && !c.early || self.copy.is_some()) {
                let to = self.block(c.stay);
                self.stmt(&format!("br label %{to}"));
                self.terminated = true;
                continue;
            }
            if let Some(fork) = self.forks.get(&i).filter(|f| f.ways.iter().all(|w| self.can_run(w, toks))).cloned() {
                self.run_both(t[1], &fork, toks, body)?;
                next = fork.after;
                continue;
            }
            let place = self.place;
            if let Some(to) = self.forwarded.get(&i) {
                self.place = self.program.sources.borrow_mut().place(to.number, to.line, place);
            }
            self.inst(t, body[i])?;
            self.place = place;
            if t[0] == "label" && self.counted.get(t[1]).is_some_and(|c| c.calls) {
                self.stmt(&format!("store i1 false, ptr %\"c.{}\", align 1", t[1]));
            }
            for header in self.noted.get(&i).cloned().unwrap_or_default() {
                self.stmt(&format!("store i1 true, ptr %\"c.{header}\", align 1"));
            }
        }
        Ok(())
    }

    /// Whether no line of a way can stop the program.
    fn can_run(&self, way: &Way, toks: &[Vec<&'a str>]) -> bool {
        let fits = |register: &str| self.copy.as_ref().is_some_and(|c| c.fits.contains(register));
        way.lines.iter().all(|&i| !matches!(toks[i][0], "addc" | "subc") || fits(toks[i][1]))
    }

    /// Run both ways of a fork, and keep what the one it takes would set.
    fn run_both(&mut self, condition: &str, fork: &Fork<'a>, toks: &[Vec<&'a str>], body: &[&'a str]) -> Result<(), CompileError> {
        for &i in fork.ways.iter().flat_map(|w| &w.lines) {
            self.inst(&toks[i], body[i])?;
        }
        let c = self.reg(condition)?;
        let c = self.ins(&format!("icmp ne i64 {c}, 0"));
        let mut names: Vec<&str> = fork.ways.iter().filter_map(|w| Some(w.set?.0)).collect();
        names.dedup();
        for name in names {
            let mut set_by = |way: &Way| match way.set {
                Some((set, register)) if set == name => self.reg(register),
                _ => Ok(self.ins(&format!("load i64, ptr %\"x.{name}\", align 8"))),
            };
            let (a, b) = (set_by(&fork.ways[0])?, set_by(&fork.ways[1])?);
            let v = self.ins(&format!("select i1 {c}, i64 {a}, i64 {b}"));
            self.stmt(&format!("store i64 {v}, ptr %\"x.{name}\", align 8"));
        }
        self.inst(&["jmp", fork.end], "")
    }

    /// The block a jump to `label` goes to.
    fn block(&self, label: &str) -> String {
        let first = match (&self.copy, self.counted.get(label)) {
            (Some(c), _) if c.labels.contains(label) => c.kind,
            (_, Some(c)) if c.early && !c.lines.contains(&self.line) => "L",
            (_, Some(_)) => "O",
            _ => "L",
        };
        format!("\"{first}.{label}\"")
    }

    /// The outer loop around a counted loop: poll, then run a batch up to
    /// min(counter + BATCH, bound), in the unchecked copy when nothing in the
    /// batch can overflow.
    fn outer_loop(&mut self, header: &'a str, toks: &[Vec<&'a str>], body: &[&'a str]) -> Result<(), CompileError> {
        let c = self.counted[header].clone();
        if !self.terminated {
            // most scans for the end of something find it at once, and a batch
            // takes longer to set up than a few passes take to run
            let entry = if c.early { "L" } else { "O" };
            self.stmt(&format!("br label %\"{entry}.{header}\""));
        }
        let _ = writeln!(self.out, "\"O.{header}\":");
        self.stmt("call void @pith.safepoint()");
        let i = self.ins(&format!("load i64, ptr %\"x.{}\", align 8", c.iv));
        let n = self.bound(&c.bound);
        // a pass where the counter equals the bound is left to the checked copy
        let far = self.ins(&format!("call i64 @llvm.sadd.sat.i64(i64 {i}, i64 {BATCH})"));
        let stop = self.ins(&format!("call i64 @llvm.smin.i64(i64 {far}, i64 {n})"));
        self.stmt(&format!("store i64 {stop}, ptr %\"n.{header}\", align 8"));
        let go = self.ins(&format!("icmp {} i64 {i}, {n}", if c.last { "sle" } else { "slt" }));
        self.terminated = true;

        let exit = c.exit.map(|exit| self.block(exit));
        let start = |first: &str| match &exit {
            Some(exit) => format!("br i1 {go}, label %\"{first}.{header}\", label %{exit}"),
            None => format!("br label %\"{first}.{header}\""),
        };
        if !c.copied {
            self.stmt(&start("L"));
            return Ok(());
        }
        let region = &toks[c.lines.clone()];
        let (vars, program) = (self.vars.clone(), self.program);
        let mut sizes = Sizes::new(region, &c, &vars, program);
        let (mut fits, tests) = sizes.covered();
        let accesses = sizes.accesses();
        let short = matches!(c.bound, Bound::Const(k) if k.parse::<usize>().is_ok_and(|k| k < SCAN_PASSES));
        let apart = if short { None } else { sizes.scan(&accesses) };
        fits.extend(&c.steps);
        let tested = !fits.is_empty() || !accesses.is_empty();
        self.stmt(&start(if tested { "T" } else { "L" }));
        if !tested {
            return Ok(());
        }
        let mut batch = Batch { header, counter: i, stop, elements: BTreeMap::new() };
        self.test_batch(&mut batch, &accesses, &tests, if apart.is_some() { "S" } else { "F" });

        let labels: HashSet<&'a str> = region.iter().filter(|t| t.first() == Some(&"label")).map(|t| t[1]).collect();
        let inside: HashMap<usize, String> =
            accesses.iter().map(|a| (c.lines.start + a.line, batch.elements[&(a.var, a.kind)].clone())).collect();
        let mut copies = vec![Copied { kind: "F", labels: labels.clone(), fits, inside: inside.clone() }];
        if let Some(apart) = apart {
            let (mut fits, tests) = sizes.covered();
            fits.extend(&c.steps);
            self.scan_batch(&batch, &apart, &tests);
            copies.push(Copied { kind: "V", labels, fits, inside });
        }
        let place = self.place;
        for copy in copies {
            self.place = place;
            let saved = (self.regs.clone(), self.literals.clone(), self.floats.clone());
            self.copy = Some(copy);
            self.terminated = true;
            self.lines(toks, body, c.lines.clone())?;
            self.copy = None;
            (self.regs, self.literals, self.floats) = saved;
        }
        self.place = place;
        self.terminated = true;
        Ok(())
    }

    /// The test ahead of a batch: whether every access is in bounds and every
    /// value fits.
    fn test_batch(&mut self, batch: &mut Batch<'a>, accesses: &[Access<'a>], tests: &[Size], first: &str) {
        let header = batch.header;
        let _ = writeln!(self.out, "\"T.{header}\":");
        // every access is in bounds when the first pass is and the last is, so
        // the batch ends where the shortest list does. that is found on its own,
        // so it can move out of any loop around this one.
        let mut shortest: Option<String> = None;
        for (var, kind) in accesses.iter().map(|a| (a.var, a.kind)).collect::<BTreeSet<_>>() {
            let len = self.element_view(batch, accesses, var, kind);
            shortest = match shortest {
                Some(least) => Some(self.ins(&format!("call i64 @llvm.smin.i64(i64 {least}, i64 {len})"))),
                None => Some(len),
            };
        }
        if let Some(least) = shortest {
            batch.stop = self.ins(&format!("call i64 @llvm.smin.i64(i64 {}, i64 {least})", batch.stop));
        }
        let (i, stop) = (&batch.counter, &batch.stop);
        let mut fits = self.ins(&format!("icmp slt i64 {i}, {stop}"));
        if let Some(first) = accesses.iter().map(|a| -a.offset).max() {
            let above = self.ins(&format!("icmp sge i64 {i}, {first}"));
            fits = self.ins(&format!("and i1 {fits}, {above}"));
        }
        let small = self.all_fit(tests, batch);
        fits = self.ins(&format!("and i1 {fits}, {small}"));
        if !accesses.is_empty() {
            let whole = self.ins(&format!("load i64, ptr %\"n.{header}\", align 8"));
            let end = self.ins(&format!("select i1 {fits}, i64 {stop}, i64 {whole}"));
            self.stmt(&format!("store i64 {end}, ptr %\"n.{header}\", align 8"));
        }
        self.stmt(&format!("br i1 {fits}, label %\"{first}.{header}\", label %\"L.{header}\", !prof !9"));
    }

    /// Read the elements' address and the count for one variable that a batch
    /// accesses. The result is how far the counter can go.
    fn element_view(&mut self, batch: &mut Batch<'a>, accesses: &[Access<'a>], var: &'a str, kind: Kind) -> String {
        let mine = || accesses.iter().filter(|a| (a.var, a.kind) == (var, kind));
        let handle = self.load(var);
        let (elements, len) = match kind {
            Kind::List => {
                let base = self.ins(&format!("call ptr @pith.list_base(i64 {handle})"));
                let len = self.ins(&format!("call i64 @pith.list_len8(ptr {base})"));
                let elements = self.ins(&format!("call ptr @pith.list_data(ptr {base})"));
                if mine().any(|a| a.store) {
                    let plain = self.ins(&format!("call i1 @pith.list_plain(ptr {base})"));
                    (elements, self.ins(&format!("select i1 {plain}, i64 {len}, i64 0")))
                } else {
                    (elements, len)
                }
            }
            Kind::Bytes | Kind::Text => {
                let view = self.view(kind, &handle);
                (self.ins(&format!("extractvalue {{ptr, i64}} {view}, 0")), self.ins(&format!("extractvalue {{ptr, i64}} {view}, 1")))
            }
        };
        batch.elements.insert((var, kind), elements);
        match mine().map(|a| a.offset).max().unwrap_or(0).max(0) {
            0 => len,
            last => self.ins(&format!("sub nsw i64 {len}, {last}")),
        }
    }

    /// Read the elements of a batch ahead of it, for the copy without any check.
    /// Only a batch long enough repays that, and once a scan finds a value too
    /// large this loop gives up on it.
    fn scan_batch(&mut self, batch: &Batch<'a>, apart: &[(&'a str, &'a str)], tests: &[Size]) {
        let Batch { header, counter: i, stop, elements } = batch;
        let _ = writeln!(self.allocas, "  %\"b.{header}\" = alloca i1, align 1");
        let _ = writeln!(self.allocas, "  store i1 true, ptr %\"b.{header}\", align 1");
        let _ = writeln!(self.out, "\"S.{header}\":");
        let try_it = self.ins(&format!("load i1, ptr %\"b.{header}\", align 1"));
        let passes = self.ins(&format!("sub i64 {stop}, {i}"));
        let long = self.ins(&format!("icmp sge i64 {passes}, {SCAN_PASSES}"));
        let mut go = self.ins(&format!("and i1 {try_it}, {long}"));
        for &(read, stored) in apart {
            let (a, b) = (&elements[&(read, Kind::List)], &elements[&(stored, Kind::List)]);
            let differ = self.ins(&format!("icmp ne ptr {a}, {b}"));
            go = self.ins(&format!("and i1 {go}, {differ}"));
        }
        self.stmt(&format!("br i1 {go}, label %\"R.{header}\", label %\"F.{header}\""));
        let _ = writeln!(self.out, "\"R.{header}\":");
        let mut needed = BTreeSet::new();
        tests.iter().for_each(|t| t.scans(&mut needed));
        self.scanned.clear();
        for (var, offset) in needed {
            let at = self.ins(&format!("getelementptr i64, ptr {}, i64 {offset}", elements[&(var, Kind::List)]));
            let v = self.ins(&format!("call i64 @pith.largest(ptr {at}, i64 {i}, i64 {stop})"));
            self.scanned.insert((var.to_string(), offset), v);
        }
        let small = self.all_fit(tests, batch);
        self.stmt(&format!("store i1 {small}, ptr %\"b.{header}\", align 1"));
        self.stmt(&format!("br i1 {small}, label %\"V.{header}\", label %\"F.{header}\", !prof !9"));
    }

    /// The value of a loop's bound.
    fn bound(&mut self, bound: &Bound<'a>) -> String {
        match *bound {
            Bound::Var(v) => self.ins(&format!("load i64, ptr %\"x.{v}\", align 8")),
            Bound::Const(k) => k.to_string(),
            Bound::Len(kind, v, more) => {
                let of = self.load(v);
                let len = match kind {
                    Kind::List => self.ins(&format!("call i64 @pith.list_len(i64 {of})")),
                    Kind::Bytes | Kind::Text => {
                        let view = self.view(kind, &of);
                        self.ins(&format!("extractvalue {{ptr, i64}} {view}, 1"))
                    }
                };
                self.ins(&format!("add nsw i64 {len}, {more}"))
            }
        }
    }

    /// Whether no value named by `tests` can pass the top of the signed range.
    fn all_fit(&mut self, tests: &[Size], batch: &Batch<'a>) -> String {
        let mut worst = "0".to_string();
        for test in tests {
            let v = self.size(test, batch);
            worst = self.ins(&format!("call i64 @llvm.umax.i64(i64 {worst}, i64 {v})"));
        }
        self.ins(&format!("icmp sge i64 {worst}, 0"))
    }

    /// Emit a size recipe, saturating at the top of the unsigned range.
    fn size(&mut self, size: &Size, batch: &Batch<'a>) -> String {
        match size {
            Size::Const(k) => (*k as i64).to_string(),
            Size::Now(v) => {
                let v = self.ins(&format!("load i64, ptr %\"x.{v}\", align 8"));
                self.magnitude(&v)
            }
            Size::Scan(var, offset) => self.scanned[&(var.clone(), *offset)].clone(),
            Size::Counter => {
                let (a, b) = (self.magnitude(&batch.counter), self.magnitude(&batch.stop));
                self.ins(&format!("call i64 @llvm.umax.i64(i64 {a}, i64 {b})"))
            }
            Size::Add(a, b) => self.combined("uadd.sat", a, b, batch),
            Size::Max(a, b) => self.combined("umax", a, b, batch),
            Size::Mul(a, b) => {
                let (a, b) = (self.size(a, batch), self.size(b, batch));
                let pair = self.ins(&format!("call {{i64, i1}} @llvm.umul.with.overflow.i64(i64 {a}, i64 {b})"));
                let v = self.ins(&format!("extractvalue {{i64, i1}} {pair}, 0"));
                let over = self.ins(&format!("extractvalue {{i64, i1}} {pair}, 1"));
                self.ins(&format!("select i1 {over}, i64 -1, i64 {v}"))
            }
        }
    }

    fn combined(&mut self, op: &str, a: &Size, b: &Size, batch: &Batch<'a>) -> String {
        let (a, b) = (self.size(a, batch), self.size(b, batch));
        self.ins(&format!("call i64 @llvm.{op}.i64(i64 {a}, i64 {b})"))
    }

    fn magnitude(&mut self, value: &str) -> String {
        self.ins(&format!("call i64 @llvm.abs.i64(i64 {value}, i1 false)"))
    }

    fn main_prologue(&mut self, toks: &[Vec<&str>]) {
        self.stmt("call void @pith_runtime_start()");
        self.stmt(&format!("call void @pith_register_symtab(i64 ptrtoint (ptr @{} to i64))", traces::descriptor(0)));
        for (g, s) in &self.program.str_globals {
            if let (true, Some((lit, _))) = (self.program.globals.contains_key(g), self.program.strings.get(s)) {
                let addr = literal_addr(lit);
                self.stmt(&format!("store i64 {addr}, ptr @\"g.{g}\", align 8"));
            }
        }
        let called: HashSet<&str> = toks.iter().filter(|t| t.first() == Some(&"call")).filter_map(|t| t.get(2).copied()).collect();
        for init in &self.program.entry_inits {
            if !called.contains(init.as_str()) && self.program.funcs[init.as_str()].0 == 0 {
                self.stmt(&format!("call i64 {}()", sym(init)));
            }
        }
    }

    pub(crate) fn safepoint(&mut self, targets: &[&str]) {
        if self.program.preempt && targets.iter().any(|t| self.seen_labels.contains(*t)) {
            self.stmt("call void @pith.safepoint()");
        }
    }

    fn checked(&mut self, t: &[&str], intrinsic: &str) -> Result<(), CompileError> {
        let (a, b) = (self.reg(t[2])?, self.reg(t[3])?);
        // the batch's size test showed that this one fits
        if let Some(c) = self.copy.as_ref().filter(|c| c.fits.contains(t[1])) {
            // a scan reads the elements a moment before the loop does, so its
            // promise is not one to build undefined behaviour on
            let nsw = if c.kind == "V" { "" } else { " nsw" };
            let v = self.ins(&format!("{}{nsw} i64 {a}, {b}", &intrinsic[1..]));
            return self.set(t[1], v);
        }
        let pair = self.ins(&format!("call {{i64, i1}} @llvm.{intrinsic}.with.overflow.i64(i64 {a}, i64 {b})"));
        let value = self.ins(&format!("extractvalue {{i64, i1}} {pair}, 0"));
        let over = self.ins(&format!("extractvalue {{i64, i1}} {pair}, 1"));
        let n = self.next;
        self.next += 1;
        let _ = write!(self.out, "  br i1 {over}, label %of{n}, label %ok{n}, !prof !0\nof{n}:\n");
        self.stmt(&format!("call void {TRAP}"));
        let _ = write!(self.out, "  unreachable\nok{n}:\n");
        self.set(t[1], value)
    }

    fn inst(&mut self, t: &[&str], line: &str) -> Result<(), CompileError> {
        match t[0] {
            "iconst" => {
                let v = parse_i64_operand(t[2], "integer constant", line, self.f.name)?;
                self.set(t[1], v.to_string())
            }
            "fconst" => {
                let v: f64 = t[2].parse().map_err(|_| CompileError::ModuleError(format!("llvm: bad float {line}")))?;
                self.set(t[1], (v.to_bits() as i64).to_string())
            }
            "strref" => {
                let Some((text, prefix)) = self.program.strings.get(t[2]) else {
                    return Err(CompileError::ModuleError(format!("llvm: no string {} for {}", t[2], self.f.name)));
                };
                let (address, prefix) = (literal_addr(text), *prefix);
                self.set(t[1], address)?;
                if let Ok(register) = t[1].parse() {
                    self.literals.insert(register, prefix);
                }
                Ok(())
            }
            "add" | "sub" | "mul" | "band" | "bor" | "bxor" | "and" | "or" | "addnsw" => {
                let op = match t[0] {
                    "band" | "and" => "and",
                    "bor" | "or" => "or",
                    "bxor" => "xor",
                    "addnsw" => "add nsw",
                    other => other,
                };
                let (a, b) = (self.reg(t[2])?, self.reg(t[3])?);
                let v = self.ins(&format!("{op} i64 {a}, {b}"));
                self.set(t[1], v)
            }
            "bnot" => {
                let a = self.reg(t[2])?;
                let v = self.ins(&format!("xor i64 {a}, -1"));
                self.set(t[1], v)
            }
            "shl" | "shr" => {
                let (a, b) = (self.reg(t[2])?, self.reg(t[3])?);
                let n = self.ins(&format!("call i64 @pith.fit(i64 {b}, i64 0, i64 63)"));
                let op = if t[0] == "shl" { "shl" } else { "lshr" };
                let v = self.ins(&format!("{op} i64 {a}, {n}"));
                self.set(t[1], v)
            }
            "rotl32" | "rotr32" => {
                let (a, b) = (self.reg(t[2])?, self.reg(t[3])?);
                let a = self.ins(&format!("trunc i64 {a} to i32"));
                let b = self.ins(&format!("trunc i64 {b} to i32"));
                let f = if t[0] == "rotl32" { "fshl" } else { "fshr" };
                let v = self.ins(&format!("call i32 @llvm.{f}.i32(i32 {a}, i32 {a}, i32 {b})"));
                let v = self.ins(&format!("zext i32 {v} to i64"));
                self.set(t[1], v)
            }
            "rotl64" | "rotr64" => {
                let (a, b) = (self.reg(t[2])?, self.reg(t[3])?);
                let f = if t[0] == "rotl64" { "fshl" } else { "fshr" };
                let v = self.ins(&format!("call i64 @llvm.{f}.i64(i64 {a}, i64 {a}, i64 {b})"));
                self.set(t[1], v)
            }
            "addc" => self.checked(t, "sadd"),
            "subc" => self.checked(t, "ssub"),
            "mulc" => self.checked(t, "smul"),
            "uaddc" => self.checked(t, "uadd"),
            "usubc" => self.checked(t, "usub"),
            "umulc" => self.checked(t, "umul"),
            "div" | "mod" | "udiv" | "urem" => {
                let (a, b) = (self.reg(t[2])?, self.reg(t[3])?);
                let v = self.ins(&format!("call i64 @pith.{}(i64 {a}, i64 {b})", t[0]));
                self.set(t[1], v)
            }
            "eq" | "neq" | "lt" | "gt" | "lte" | "gte" | "ult" | "ugt" | "ulte" | "ugte" => {
                let cc = match t[0] {
                    "eq" => "eq", "neq" => "ne", "lt" => "slt", "gt" => "sgt", "lte" => "sle",
                    "gte" => "sge", "ult" => "ult", "ugt" => "ugt", "ulte" => "ule", _ => "uge",
                };
                let (a, b) = (self.reg(t[2])?, self.reg(t[3])?);
                let c = self.ins(&format!("icmp {cc} i64 {a}, {b}"));
                self.set_bool(t[1], &c)
            }
            "fadd" | "fsub" | "fmul" | "fdiv" => {
                let (a, b) = (self.double(t[2])?, self.double(t[3])?);
                let v = self.ins(&format!("{} double {a}, {b}", t[0]));
                self.set_double(t[1], &v)
            }
            "feq" | "fneq" | "flt" | "fgt" | "flte" | "fgte" => {
                let cc = match t[0] {
                    "feq" => "oeq", "fneq" => "une", "flt" => "olt", "fgt" => "ogt", "flte" => "ole", _ => "oge",
                };
                let (a, b) = (self.double(t[2])?, self.double(t[3])?);
                let c = self.ins(&format!("fcmp {cc} double {a}, {b}"));
                self.set_bool(t[1], &c)
            }
            "store" if self.float_vars.contains(t[1]) => {
                let v = self.double(t[2])?;
                self.stmt(&format!("store double {v}, ptr %\"x.{}\", align 8", t[1]));
                Ok(())
            }
            "store" => {
                let v = self.reg(t[2])?;
                let to = self.place(t[1]);
                self.stmt(&format!("store i64 {v}, ptr {to}, align 8{}", self.tag(t[1])));
                if let Some(&kind) = self.views.get(t[1]) {
                    self.keep_view(t[1], kind, &v);
                }
                Ok(())
            }
            "load" => self.load_name(t),
            "optflag" => {
                let o = self.reg(t[2])?;
                let c = self.ins(&format!("icmp ne i64 {o}, 0"));
                self.set_bool(t[1], &c)
            }
            "optval" => {
                let o = self.reg(t[2])?;
                if self.program.quarantine {
                    let v = self.ins(&format!("call i64 @pith.optval_checked(i64 {o})"));
                    return self.set(t[1], v);
                }
                let v = self.ins(&format!("call i64 @pith.optval(i64 {o})"));
                self.set(t[1], v)
            }
            "field" => {
                let o = self.reg(t[2])?;
                let offset = t[3].parse::<i64>().unwrap_or(0) * if t.len() >= 6 { 1 } else { 8 };
                let at = self.field_at(&o, offset);
                let v = self.ins(&format!("load i64, ptr {at}, align 8, !tbaa !3"));
                self.set(t[1], v)
            }
            "sstore" => {
                let (o, v) = (self.reg(t[1])?, self.reg(t[3])?);
                let at = self.field_at(&o, t[2].parse::<i64>().unwrap_or(0) * 8);
                self.stmt(&format!("store i64 {v}, ptr {at}, align 8, !tbaa !3"));
                Ok(())
            }
            "funcref" => self.set(t[1], format!("ptrtoint (ptr {} to i64)", self.function(t[2])?)),
            "closure_ref" => {
                let v = self.ins(&format!("call i64 @pith_closure_new(i64 ptrtoint (ptr {} to i64))", self.function(t[2])?));
                self.set(t[1], v)
            }
            "closure_stack" => self.stack_closure(t),
            "tuple_stack" => self.stack_tuple(t),
            "ret" => {
                let v = if self.f.name == "main" && self.f.retkind != "int" { "0".into() } else { self.reg(t[1])? };
                self.stmt(&format!("ret i64 {v}"));
                self.terminated = true;
                Ok(())
            }
            "ret2" => self.ret_pair(t),
            "brif" => self.branch(t),
            "jmp" if self.counted.contains_key(t[1]) && (self.copy.is_some() || self.seen_labels.contains(t[1])) => self.next_pass(t[1]),
            "jmp" => {
                self.safepoint(&t[1..2]);
                let to = self.block(t[1]);
                self.stmt(&format!("br label %{to}"));
                self.terminated = true;
                Ok(())
            }
            "label" => self.label(t[1]),
            "concat" => {
                let (a, b) = (self.reg(t[2])?, self.reg(t[3])?);
                let v = self.ins(&format!("call i64 @pith_concat_cstr(i64 {a}, i64 {b}){KEEPS_HEADERS}"));
                self.set(t[1], v)
            }
            "concatn" => self.join(t, "pith_concat_cstr_many", CONCAT_MANY_MAX, None),
            "appendn" => {
                let base = self.reg(t[3])?;
                self.join(t, "pith_cstring_append_many", APPEND_MANY_MAX, Some(base))
            }
            "salloc" => {
                let args = self.args(&t[4..])?;
                self.alloc_struct(t[1], &args)
            }
            "calli" => {
                let args = self.args(&t[5..])?;
                let f = self.reg(t[2])?;
                let f = self.ins(&format!("inttoptr i64 {f} to ptr"));
                let v = self.ins(&format!("call i64 {f}({})", words(&args)));
                self.set(t[1], v)
            }
            "callc" => {
                let n: usize = t[4].parse().unwrap_or(0);
                let args = self.args(&t[5..5 + n])?;
                let c = self.reg(t[2])?;
                self.call_closure(t[1], &c, &args)
            }
            "rcall" => self.rcall(t),
            "call" => self.call(t),
            _ => err(format!("unknown instruction in {}: {line}", self.f.name)),
        }
    }

    /// The symbol of a function that a value refers to.
    fn function(&self, name: &str) -> Result<String, CompileError> {
        if !self.program.funcs.contains_key(name) {
            return err(format!("reference to unknown function {name} in {}", self.f.name));
        }
        Ok(sym(name))
    }

    /// Read a variable or a global into a register.
    fn load_name(&mut self, t: &[&str]) -> Result<(), CompileError> {
        if !self.vars.contains(t[2]) && !self.program.globals.contains_key(t[2]) {
            if self.program.structs.contains(t[2]) {
                return self.set(t[1], "0".into());
            }
            return err(format!("unknown load source {} in {}", t[2], self.f.name));
        }
        let from = self.place(t[2]);
        if self.float_vars.contains(t[2]) {
            let v = self.ins(&format!("load double, ptr {from}, align 8"));
            return self.set_double(t[1], &v);
        }
        let v = if self.vars.contains(t[2]) {
            self.load(t[2])
        } else {
            self.ins(&format!("load i64, ptr {from}, align 8{}", self.tag(t[2])))
        };
        if t[2] == "__closure" && self.vouched.contains("%a0") {
            self.vouched.insert(v.clone());
        }
        self.set(t[1], v)?;
        if let (Some(&prefix), Ok(r)) = (self.literal_vars.get(t[2]), t[1].parse()) {
            self.literals.insert(r, prefix);
        }
        Ok(())
    }

    /// A closure that never leaves the function.
    fn stack_closure(&mut self, t: &[&str]) -> Result<(), CompileError> {
        let slot = self.slot(CLOSURE_SIZE as i64);
        for (ty, value, off) in [
            ("i32", (CLOSURE_MAGIC as i32).to_string(), CLOSURE_MAGIC_OFFSET),
            ("ptr", self.function(t[2])?, CLOSURE_FUNC_PTR_OFFSET),
            ("i64", "1".into(), CLOSURE_REF_COUNT_OFFSET),
            ("i64", "0".into(), CLOSURE_ENV_TAGS_OFFSET),
            ("i64", "0".into(), CLOSURE_ENV_TAGS_OFFSET + 8),
            ("i8", "0".into(), CLOSURE_CYCLE_FLAGS_OFFSET),
            ("i64", "0".into(), CLOSURE_OVERFLOW_OFFSET),
        ] {
            let at = self.ins(&format!("getelementptr inbounds i8, ptr {slot}, i64 {off}"));
            self.stmt(&format!("store {ty} {value}, ptr {at}, !tbaa !6"));
        }
        let v = self.ins(&format!("ptrtoint ptr {slot} to i64"));
        self.set(t[1], v)
    }

    /// A tuple that never leaves the function.
    fn stack_tuple(&mut self, t: &[&str]) -> Result<(), CompileError> {
        let bytes = t[2].parse::<i64>().unwrap_or(0) * 8;
        let slot = self.slot(STRUCT_HEADER as i64 + bytes);
        for (ty, value, off, tag) in [
            ("i32", STRUCT_MAGIC as i64, 0, 4),
            ("i32", 1, STRUCT_STRONG_OFFSET, 5),
            ("i32", 1, STRUCT_WEAK_OFFSET, 4),
            ("i32", 0, STRUCT_DEAD_OFFSET, 4),
            ("i64", bytes, STRUCT_SIZE_OFFSET, 4),
            ("i64", 0, STRUCT_DTOR_OFFSET, 4),
        ] {
            let at = self.ins(&format!("getelementptr inbounds i8, ptr {slot}, i64 {off}"));
            self.stmt(&format!("store {ty} {value}, ptr {at}, !tbaa !{tag}"));
        }
        let at = self.ins(&format!("getelementptr inbounds i8, ptr {slot}, i64 {STRUCT_HEADER}"));
        let v = self.ins(&format!("ptrtoint ptr {at} to i64"));
        self.set(t[1], v)
    }

    /// Return a flag and a value.
    fn ret_pair(&mut self, t: &[&str]) -> Result<(), CompileError> {
        let flag = self.reg(t[1])?;
        let ty = ret_type(self.f.retkind);
        let (value, vty) = if ty == "{i64, double}" { (self.double(t[2])?, "double") } else { (self.reg(t[2])?, "i64") };
        let a = self.ins(&format!("insertvalue {ty} undef, i64 {flag}, 0"));
        let b = self.ins(&format!("insertvalue {ty} {a}, {vty} {value}, 1"));
        self.stmt(&format!("ret {ty} {b}"));
        self.terminated = true;
        Ok(())
    }

    /// Go one of two ways.
    fn branch(&mut self, t: &[&str]) -> Result<(), CompileError> {
        self.safepoint(&t[2..4]);
        let c = self.reg(t[1])?;
        let c = self.ins(&format!("icmp ne i64 {c}, 0"));
        let (yes, no) = (self.block(t[2]), self.block(t[3]));
        let odds = match (self.cold.contains(t[2]), self.cold.contains(t[3])) {
            (true, false) => ", !prof !0",
            (false, true) => ", !prof !9",
            _ => "",
        };
        self.stmt(&format!("br i1 {c}, label %{yes}, label %{no}{odds}"));
        self.terminated = true;
        Ok(())
    }

    /// The jump back in a counted loop, which goes on with the batch or starts a new one.
    fn next_pass(&mut self, header: &str) -> Result<(), CompileError> {
        if self.counted[header].calls {
            let called = self.ins(&format!("load i1, ptr %\"c.{}\", align 1", header));
            self.stmt(&format!("call void @pith.safepoint_if(i1 {called})"));
        }
        let i = self.ins(&format!("load i64, ptr %\"x.{}\", align 8", self.counted[header].iv));
        let c = if self.counted[header].early && self.copy.is_none() {
            let past = self.ins(&format!("and i64 {i}, {}", EARLY_PASSES - 1));
            self.ins(&format!("icmp ne i64 {past}, 0"))
        } else {
            let n = self.ins(&format!("load i64, ptr %\"n.{}\", align 8", header));
            self.ins(&format!("icmp slt i64 {i}, {n}"))
        };
        let first = self.copy.as_ref().map_or("L", |c| c.kind);
        self.stmt(&format!("br i1 {c}, label %\"{first}.{0}\", label %\"O.{0}\", !prof !24", header));
        self.terminated = true;
        Ok(())
    }

    /// Start a block.
    fn label(&mut self, label: &str) -> Result<(), CompileError> {
        let first = self.copy.as_ref().map_or("L", |c| c.kind);
        if !self.terminated {
            self.stmt(&format!("br label %\"{first}.{}\"", label));
        }
        let _ = writeln!(self.out, "\"{first}.{}\":", label);
        if self.copy.is_none() {
            self.seen_labels.insert(label.to_string());
        }
        self.terminated = false;
        Ok(())
    }

    fn place(&self, name: &str) -> String {
        if self.vars.contains(name) { format!("%\"x.{name}\"") } else { format!("@\"g.{name}\"") }
    }

    /// Marks an access to a global as one that no header shares.
    fn tag(&self, name: &str) -> &'static str {
        if self.vars.contains(name) { "" } else { ", !tbaa !25" }
    }

    /// The address of a struct's field, tested first in a quarantine build.
    fn field_at(&mut self, base: &str, offset: i64) -> String {
        if self.program.quarantine {
            self.stmt(&format!("call void @pith.quarantine(i64 {base})"));
        }
        self.at(base, offset)
    }

    fn at(&mut self, base: &str, offset: i64) -> String {
        let p = self.ins(&format!("inttoptr i64 {base} to ptr"));
        self.ins(&format!("getelementptr inbounds i8, ptr {p}, i64 {offset}"))
    }

    fn slot(&mut self, bytes: i64) -> String {
        let v = format!("%slot{}", self.next);
        self.next += 1;
        let _ = writeln!(self.allocas, "  {v} = alloca [{bytes} x i8], align 8");
        v
    }

    fn args(&self, tokens: &[&str]) -> Result<Vec<String>, CompileError> {
        tokens.iter().map(|t| self.reg(t)).collect()
    }

    /// A new struct whose fields the caller stores next, all of them.
    fn new_struct(&mut self, fields: usize) -> String {
        let p = self.ins(&format!("call ptr @pith_struct_alloc_unset(i64 {fields})"));
        let v = self.ins(&format!("ptrtoint ptr {p} to i64"));
        self.vouched.insert(v.clone());
        v
    }

    fn alloc_struct(&mut self, dst: &str, args: &[String]) -> Result<(), CompileError> {
        let v = if args.is_empty() { "0".into() } else { self.new_struct(args.len()) };
        for (i, a) in args.iter().enumerate() {
            let at = self.at(&v, i as i64 * 8);
            self.stmt(&format!("store i64 {a}, ptr {at}, align 8, !tbaa !3"));
        }
        self.set(dst, v)
    }

    pub(crate) fn join(&mut self, t: &[&str], f: &str, max: usize, base: Option<String>) -> Result<(), CompileError> {
        let first = if base.is_some() { 4 } else { 3 };
        let parts = self.args(&t[first..])?;
        let bits = if parts.len() > max { 0 } else { t[2].parse::<i64>().unwrap_or(0) >> JOIN_INT_SHIFT << JOIN_INT_SHIFT };
        let appending = base.is_some();
        let mut acc = base;
        let mut rest = &parts[..];
        while !rest.is_empty() {
            let mut group: Vec<String> = Vec::new();
            let carried = if appending { None } else { acc.clone() };
            group.extend(carried.clone());
            let take = rest.len().min(max - group.len());
            group.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            let mut args = vec![(group.len() as i64 | bits).to_string()];
            if appending {
                args.extend(acc.clone());
            }
            let width = args.len() + max;
            args.extend(group);
            args.resize(width, "0".into());
            let v = self.ins(&format!("call i64 @{f}({}){KEEPS_LISTS}", words(&args)));
            if let Some(old) = carried {
                self.stmt(&format!("call void @pith_cstring_release(i64 {old}){KEEPS_LISTS}"));
            }
            acc = Some(v);
        }
        self.set(t[1], acc.unwrap_or_else(|| "0".into()))
    }

    fn call_closure(&mut self, dst: &str, closure: &str, args: &[String]) -> Result<(), CompileError> {
        let known = self.vouched.contains(closure);
        let f = if self.program.quarantine {
            let f = self.ins(&format!("call i64 @pith_closure_get_fn(i64 {closure})"));
            self.ins(&format!("inttoptr i64 {f} to ptr"))
        } else {
            self.ins(&format!("call ptr @pith.closure_fn(i64 {closure}, i1 {known})"))
        };
        let mut all = vec![closure.to_string()];
        all.extend_from_slice(args);
        let v = self.ins(&format!("call i64 {f}({})", words(&all)));
        self.set(dst, v)
    }

    fn runtime_args(&mut self, decl: &RuntimeDecl, args: &[String]) -> Result<String, CompileError> {
        if decl.params.len() != args.len() {
            return err(format!("{} takes {} arguments, not {}", decl.symbol, decl.params.len(), args.len()));
        }
        let mut out = Vec::new();
        for (ty, a) in decl.params.iter().zip(args) {
            let ty = llvm_type(*ty);
            let v = match ty {
                "i64" => a.clone(),
                "double" => self.ins(&format!("bitcast i64 {a} to double")),
                _ => self.ins(&format!("trunc i64 {a} to {ty}")),
            };
            out.push(format!("{ty} {v}"));
        }
        Ok(out.join(", "))
    }

    fn rcall(&mut self, t: &[&str]) -> Result<(), CompileError> {
        let n: usize = t[5].parse().unwrap_or(0);
        let args = self.args(&t[6..6 + n])?;
        if let Some(data) = self.covered() {
            let e = self.ins(&format!("getelementptr inbounds i64, ptr {data}, i64 {}", args[1]));
            let v = self.ins(&format!("load i64, ptr {e}, align 8, !tbaa !2"));
            self.set(t[1], "1".into())?;
            return self.set(t[2], v);
        }
        let (pair, ty) = if t[3] == "pith_list_get_opt_pair" && n == 2 && !self.program.quarantine {
            (self.ins(&format!("call {{i64, i64}} @pith.list_get_opt({})", words(&args))), "{i64, i64}")
        } else if let Some((_, retkind)) = self.program.funcs.get(t[3]) {
            let ty = ret_type(retkind);
            let keeps = self.program.keeps(t[3]);
            (self.ins(&format!("call {ty} {}({}){keeps}", sym(t[3]), words(&args))), ty)
        } else if let Some(decl) = runtime_decl(t[3]) {
            let args = self.runtime_args(decl, &args)?;
            let keeps = self.program.keeps(t[3]);
            (self.ins(&format!("call {{i64, i64}} @{}({args}){keeps}", decl.symbol)), "{i64, i64}")
        } else {
            return err(format!("rcall to unknown function {}", t[3]));
        };
        let flag = self.ins(&format!("extractvalue {ty} {pair}, 0"));
        let value = self.ins(&format!("extractvalue {ty} {pair}, 1"));
        self.set(t[1], flag)?;
        if ty == "{i64, double}" { self.set_double(t[2], &value) } else { self.set(t[2], value) }
    }

    fn call(&mut self, t: &[&str]) -> Result<(), CompileError> {
        let (dst, name, retkind) = (t[1], t[2], t[3]);
        let n: usize = t[4].parse().unwrap_or(0);
        let args = self.args(&t[5..5 + n])?;
        if self.program.structs.contains(name) {
            return self.alloc_struct(dst, &args);
        }
        let shadowed = self.program.funcs.contains_key(name) || self.vars.contains(name) || self.program.globals.contains_key(name);
        if !shadowed {
            if let Some(v) = self.fast(t, name, &args)? {
                return self.finish(dst, v, retkind);
            }
        }
        if self.vars.contains(name) || (!self.program.funcs.contains_key(name) && self.program.globals.contains_key(name)) {
            let from = self.place(name);
            let c = self.ins(&format!("load i64, ptr {from}, align 8"));
            return self.call_closure(dst, &c, &args);
        }
        if let Some((arity, returns)) = self.program.funcs.get(name) {
            if *arity != n {
                return err(format!("{name} takes {arity} arguments, not {n}"));
            }
            if ret_type(returns) != "i64" {
                return err(format!("call to {name} in {} must be an rcall: it returns a pair", self.f.name));
            }
            let keeps = self.program.keeps(name);
            let v = self.ins(&format!("call i64 {}({}){keeps}", sym(name), words(&args)));
            return self.set(dst, v);
        }
        if let Some(function) = self.program.externs.get(name) {
            return self.call_extern(dst, function, &args);
        }
        let Some(decl) = runtime_decl(name) else {
            return err(format!("call to unknown function {name} in {}", self.f.name));
        };
        let ret = runtime_ret(decl);
        let list = self.runtime_args(decl, &args)?;
        let keeps = self.program.keeps(name);
        let text = format!("call {ret} @{}({list}){keeps}", decl.symbol);
        match ret {
            "void" => {
                self.stmt(&text);
                self.set(dst, "0".into())
            }
            "double" => {
                let v = self.ins(&text);
                self.set_double(dst, &v)
            }
            _ => {
                let v = self.ins(&text);
                self.finish(dst, v, retkind)
            }
        }
    }

    /// Call a C function, whose arguments and result can be narrower than a word.
    fn call_extern(&mut self, dst: &str, function: &ExternFunction, args: &[String]) -> Result<(), CompileError> {
        if function.params.len() != args.len() {
            return err(format!("{} takes {} arguments, not {}", function.name, function.params.len(), args.len()));
        }
        let mut list = Vec::new();
        for (ty, arg) in function.params.iter().zip(args) {
            let (name, attribute) = machine_type(*ty);
            let value = match name {
                "i64" => arg.clone(),
                "double" => self.ins(&format!("bitcast i64 {arg} to double")),
                _ => self.ins(&format!("trunc i64 {arg} to {name}")),
            };
            list.push(format!("{name}{attribute} {value}"));
        }
        let ret = machine_type(function.result).0;
        let text = format!("call {ret} @{}({})", function.name, list.join(", "));
        if ret == "void" {
            self.stmt(&text);
            return self.set(dst, "0".into());
        }
        let v = self.ins(&text);
        match function.result {
            MachineType::Float => self.set_double(dst, &v),
            MachineType::Int { bits: 64, .. } => self.set(dst, v),
            MachineType::Int { signed: true, .. } => {
                let word = self.ins(&format!("sext {ret} {v} to i64"));
                self.set(dst, word)
            }
            _ => {
                let word = self.ins(&format!("zext {ret} {v} to i64"));
                self.set(dst, word)
            }
        }
    }

    fn finish(&mut self, dst: &str, v: String, retkind: &str) -> Result<(), CompileError> {
        if retkind != "result_int" && retkind != "result_bool" {
            return self.set(dst, v);
        }
        let z = self.ins(&format!("icmp eq i64 {v}, 0"));
        let e = self.ins(&format!("add i64 {v}, 1"));
        let r = self.ins(&format!("select i1 {z}, i64 0, i64 {e}"));
        self.set(dst, r)
    }

    /// The inline form of a runtime call, when it has one.
    fn fast(&mut self, t: &[&str], name: &str, args: &[String]) -> Result<Option<String>, CompileError> {
        if self.program.quarantine {
            return Ok(None);
        }
        if let Some(data) = self.covered() {
            return Ok(Some(self.covered_access(&data, t, name, args)));
        }
        if let Some(v) = self.inline_release(t, name, args) {
            return Ok(Some(v));
        }
        if name == "pith_struct_alloc" && args.len() == 1 {
            if let Some(&fields) = self.filled.get(&self.line).filter(|n| n.to_string() == args[0]) {
                return Ok(Some(self.new_struct(fields)));
            }
        }
        if name == "pith_cstring_eq" && args.len() == 2 {
            if let Some(v) = self.compare_literal(t, args) {
                return Ok(Some(v));
            }
        }
        if name == "pith_list_get_value_strict" && args.len() == 2 && t[3] == "float" {
            let v = self.ins(&format!("call double @pith.list_get_strict_float({})", words(args)));
            return Ok(Some(self.ins(&format!("bitcast double {v} to i64"))));
        }
        let value = |f: &str| Some((format!("call i64 @pith.{f}({})", words(args)), true));
        let view = match (read_kind(name), args.first()) {
            (Some(kind @ (Kind::Bytes | Kind::Text)), Some(value)) => self.view(kind, value),
            _ => String::new(),
        };
        let read = |f: &str| Some((format!("call i64 @pith.{f}({{ptr, i64}} {view}, {})", words(args)), true));
        let void = |f: &str| Some((format!("call void @pith.{f}({})", words(args)), false));
        let known = args.first().is_some_and(|a| self.vouched.contains(a));
        let vouched = |ty: &str, f: &str| Some((format!("call {ty} @pith.{f}({}, i1 {known})", words(args)), ty != "void"));
        let fit = |lo: i64, hi: i64| Some((format!("call i64 @pith.fit(i64 {}, i64 {lo}, i64 {})", args[0], hi.wrapping_sub(lo)), true));
        let hit = match (name, args.len()) {
            ("pith_list_get_value_strict", 2) => value("list_get_strict"),
            ("pith_list_get_value" | "pith_list_get_value_unchecked", 2) => value("list_get"),
            ("pith_list_len", 1) => value("list_len"),
            ("bytes_len" | "string_len" | "pith_cstring_len", 1) => Some((format!("extractvalue {{ptr, i64}} {view}, 1"), true)),
            ("pith_bytes_data_ptr", 1) => {
                let start = self.ins(&format!("extractvalue {{ptr, i64}} {view}, 0"));
                Some((format!("ptrtoint ptr {start} to i64"), true))
            }
            ("bytes_get", 2) => read("bytes_get"),
            ("bytes_get_strict", 2) => read("bytes_get_strict"),
            ("bytes_read_word", 3) => read("bytes_read_word"),
            ("bytes_mask_eq16", 3) => read("bytes_mask_eq16"),
            ("bytes_mask_lt16", 3) => read("bytes_mask_lt16"),
            ("bytes_mask_any4_16", 6) => read("bytes_mask_any4_16"),
            ("byte_buffer_len" | "pith_byte_buffer_len", 1) => value("buffer_len"),
            ("byte_buffer_write_byte" | "pith_byte_buffer_write_byte", 2) => value("buffer_write_byte"),
            ("byte_buffer_write_word" | "pith_byte_buffer_write_word", 3) => value("buffer_write_word"),
            ("byte_at" | "pith_cstring_byte_at" | "pith_cstring_byte_at_strict", 2) => {
                let slow = if name == "pith_cstring_byte_at_strict" { name } else { "pith_cstring_byte_at" };
                Some((format!("call i64 @pith.str_byte({{ptr, i64}} {view}, {}, ptr @{slow})", words(args)), true))
            }
            ("pith_list_push_value", 2) => void("list_push"),
            ("pith_unit_variant", 1) => value("unit_variant"),
            ("pith_struct_retain", 1) => void("struct_retain"),
            ("pith_cstring_retain", 1) => void("str_retain"),
            ("pith_struct_release", 1) => void("struct_release"),
            ("pith_struct_set_dtor", 2) => vouched("void", "struct_set_dtor"),
            ("pith_struct_weak_load_field", 2) => value("weak_load"),
            ("pith_struct_weak_store_field", 3) => void("weak_store"),
            ("pith_share_into", 3) => void("share_into"),
            ("pith_closure_get_env", 2) => vouched("i64", "closure_get_env"),
            ("pith_closure_set_env", 3) => vouched("void", "closure_set_env"),
            ("abs" | "pith_abs", 1) => value("abs"),
            ("clamp" | "pith_clamp", 3) => value("clamp"),
            ("min" | "pith_min", 2) => Some((format!("call i64 @llvm.smin.i64({})", words(args)), true)),
            ("max" | "pith_max", 2) => Some((format!("call i64 @llvm.smax.i64({})", words(args)), true)),
            ("pith_int_trailing_zeros", 1) => Some((format!("call i64 @llvm.cttz.i64(i64 {}, i1 false)", args[0]), true)),
            ("pith_int_leading_zeros", 1) => Some((format!("call i64 @llvm.ctlz.i64(i64 {}, i1 false)", args[0]), true)),
            ("Int8", 1) => fit(i8::MIN as i64, i8::MAX as i64),
            ("Int16", 1) => fit(i16::MIN as i64, i16::MAX as i64),
            ("Int32", 1) => fit(i32::MIN as i64, i32::MAX as i64),
            ("UInt8", 1) => fit(0, u8::MAX as i64),
            ("UInt16", 1) => fit(0, u16::MAX as i64),
            ("UInt32", 1) => fit(0, u32::MAX as i64),
            ("UInt" | "UInt64", 1) => fit(0, i64::MAX),
            _ => None,
        };
        if let Some((text, has_value)) = hit {
            if has_value {
                return Ok(Some(self.ins(&text)));
            }
            self.stmt(&text);
            return Ok(Some("0".into()));
        }
        Ok(self.inline_conversion(name, args))
    }

    /// Where the elements start, when the current batch's test covers this access.
    fn covered(&self) -> Option<String> {
        self.copy.as_ref()?.inside.get(&self.line).cloned()
    }

    /// An element access without its check.
    fn covered_access(&mut self, data: &str, t: &[&str], name: &str, args: &[String]) -> String {
        if element_call(name).is_some_and(|(kind, _)| kind != Kind::List) {
            let e = self.ins(&format!("getelementptr inbounds i8, ptr {data}, i64 {}", args[1]));
            let v = self.ins(&format!("load i8, ptr {e}, align 1, !tbaa !2"));
            return self.ins(&format!("zext i8 {v} to i64"));
        }
        let e = self.ins(&format!("getelementptr inbounds i64, ptr {data}, i64 {}", args[1]));
        if args.len() == 2 {
            if t[3] == "float" {
                let v = self.ins(&format!("load double, ptr {e}, align 8, !tbaa !2"));
                return self.ins(&format!("bitcast double {v} to i64"));
            }
            return self.ins(&format!("load i64, ptr {e}, align 8, !tbaa !2"));
        }
        self.stmt(&format!("store i64 {}, ptr {e}, align 8, !tbaa !2", args[2]));
        if name.ends_with("_checked") { "1" } else { "0" }.into()
    }

    /// The first two bytes of the literal that an argument of a call holds.
    fn literal_arg(&self, t: &[&str], i: usize) -> Option<[u8; 2]> {
        self.literals.get(&t[5 + i].parse().ok()?).copied()
    }

    /// A release, or a string's retain, when this call is one. A null and a
    /// literal have nothing to count.
    fn inline_release(&mut self, t: &[&str], name: &str, args: &[String]) -> Option<String> {
        let [value] = args else { return None };
        let is_text = matches!(name, "pith_cstring_retain" | "pith_cstring_release");
        // a variable without a value yet holds null
        let guard = match name {
            "pith_list_release_handle" | "pith_map_release_handle" | "pith_set_release_handle" | "pith_bytes_release" => Some("release"),
            "pith_closure_release" => Some("release_const"),
            _ => None,
        };
        let is_nothing = value == "0" && (is_text || guard.is_some() || name == "pith_struct_release");
        if is_nothing || is_text && self.literal_arg(t, 0).is_some() {
            return Some("0".into());
        }
        if let (Some(guard), Some(decl)) = (guard, runtime_decl(name)) {
            self.stmt(&format!("call void @pith.{guard}(i64 {value}, ptr @{})", decl.symbol));
        } else if name == "pith_cstring_release" {
            self.stmt(&format!("call void @pith.str_release(i64 {value})"));
        } else {
            return None;
        }
        Some("0".into())
    }

    /// `s == "literal"`, which can look at the first two bytes right away.
    fn compare_literal(&mut self, t: &[&str], args: &[String]) -> Option<String> {
        let (s, l, p) = match self.literal_arg(t, 1) {
            Some(p) => (&args[0], &args[1], p),
            None => (&args[1], &args[0], self.literal_arg(t, 0)?),
        };
        Some(self.ins(&format!("call i64 @pith.str_eq_lit(i64 {s}, i64 {l}, i8 {}, i8 {})", p[0] as i8, p[1] as i8)))
    }

    /// A conversion between numbers, an access to raw memory, or a list store.
    fn inline_conversion(&mut self, name: &str, args: &[String]) -> Option<String> {
        match (name, args.len()) {
            ("Int64" | "pith_wrapping_uint64", 1) => Some(args[0].clone()),
            ("pith_wrapping_int8" | "pith_wrapping_int16" | "pith_wrapping_int32" | "pith_wrapping_uint8"
                | "pith_wrapping_uint16" | "pith_wrapping_uint32", 1) => {
                let bits = name.trim_start_matches(|c: char| !c.is_ascii_digit());
                let ext = if name.contains("uint") { "zext" } else { "sext" };
                let low = self.ins(&format!("trunc i64 {} to i{bits}", args[0]));
                Some(self.ins(&format!("{ext} i{bits} {low} to i64")))
            }
            ("pith_int_to_float" | "to_float", 1) => {
                let f = self.ins(&format!("sitofp i64 {} to double", args[0]));
                Some(self.ins(&format!("bitcast double {f} to i64")))
            }
            ("pith_float_to_int" | "to_int", 1) => {
                let f = self.ins(&format!("bitcast i64 {} to double", args[0]));
                Some(self.ins(&format!("call i64 @pith.float_to_int(double {f})")))
            }
            ("pith_sqrt" | "sqrt", 1) => {
                let f = self.ins(&format!("bitcast i64 {} to double", args[0]));
                let r = self.ins(&format!("call double @llvm.sqrt.f64(double {f})"));
                Some(self.ins(&format!("bitcast double {r} to i64")))
            }
            ("pith_load_u8" | "pith_load_u16" | "pith_load_u32" | "pith_load_u64", 2) => {
                let bits = &name["pith_load_u".len()..];
                let at = self.ins(&format!("add i64 {}, {}", args[0], args[1]));
                let p = self.ins(&format!("inttoptr i64 {at} to ptr"));
                let v = self.ins(&format!("load i{bits}, ptr {p}, align 1, !tbaa !2"));
                Some(if bits == "64" { v } else { self.ins(&format!("zext i{bits} {v} to i64")) })
            }
            ("pith_store_u8" | "pith_store_u16" | "pith_store_u32" | "pith_store_u64", 3) => {
                let bits = &name["pith_store_u".len()..];
                let v = if bits == "64" { args[2].clone() } else { self.ins(&format!("trunc i64 {} to i{bits}", args[2])) };
                let at = self.ins(&format!("add i64 {}, {}", args[0], args[1]));
                let p = self.ins(&format!("inttoptr i64 {at} to ptr"));
                self.stmt(&format!("store i{bits} {v}, ptr {p}, align 1, !tbaa !2"));
                Some("0".into())
            }
            (_, 3) if LIST_STORES.contains(&name) => Some(self.store_element(name, args)),
            _ => None,
        }
    }

    /// `xs[i] = v`.
    fn store_element(&mut self, name: &str, args: &[String]) -> String {
        let checked = name.ends_with("_checked");
        let n = self.next;
        self.next += 1;
        let b = self.ins(&format!("call ptr @pith.list_base(i64 {})", args[0]));
        let d = self.ins(&format!("call ptr @pith.list_data(ptr {b})"));
        let ok = self.ins(&format!("call i1 @pith.list_settable(ptr {b}, i64 {})", args[1]));
        let _ = write!(self.out, "  br i1 {ok}, label %sf{n}, label %ss{n}, !prof !9\nsf{n}:\n");
        let e = self.ins(&format!("getelementptr inbounds i64, ptr {d}, i64 {}", args[1]));
        let _ = write!(self.out, "  store i64 {}, ptr {e}, align 8, !tbaa !2\n  br label %sd{n}\nss{n}:\n", args[2]);
        let keeps = self.program.keeps(name);
        let args = words(args);
        if checked {
            let stored = self.ins(&format!("call preserve_allcc i64 @cold.{name}({args}) cold{keeps}"));
            let _ = write!(self.out, "  br label %sd{n}\nsd{n}:\n");
            self.ins(&format!("phi i64 [1, %sf{n}], [{stored}, %ss{n}]"))
        } else {
            self.stmt(&format!("call preserve_allcc void @cold.{name}({args}) cold{keeps}"));
            let _ = write!(self.out, "  br label %sd{n}\nsd{n}:\n");
            "0".into()
        }
    }
}

fn literal_addr(symbol: &str) -> String {
    format!("ptrtoint (ptr getelementptr inbounds (i8, ptr {symbol}, i64 {CSTRING_HEADER_SIZE}) to i64)")
}

pub(crate) fn words(args: &[String]) -> String {
    args.iter().map(|a| format!("i64 {a}")).collect::<Vec<_>>().join(", ")
}

/// The text of each function in `program.order`.
pub(crate) fn lower_all(program: &Program<'_>) -> Result<Vec<String>, CompileError> {
    // the closure pass only asks whether a name is declared
    let funcs: HashSet<&str> = program.funcs.keys().copied().collect();
    let globals: HashSet<&str> = program.globals.keys().map(String::as_str).collect();
    let closures = build_closure_opt_ctx(program.functions, &funcs, &globals, &program.structs);
    let lower = |(at, f): (usize, &&IrFunction<'_>)| {
        let body = match &program.live {
            Some(live) if f.name.contains(CC_REGISTER_TRACERS) => Cow::Owned(filter_tracer_reg_body(&f.body, live)),
            _ => Cow::Borrowed(&f.body),
        };
        let rewritten = optimize_closures(&body, f.name, &f.params, &closures, &funcs, &globals, &program.structs);
        let body = rewritten.as_ref().map_or(body, |r| Cow::Owned(r.iter().map(String::as_str).collect()));
        let mut text = String::new();
        Func::new(program, f, at).lower(&body, &mut text)?;
        Ok(text)
    };
    program.order.iter().enumerate().map(lower).collect()
}
