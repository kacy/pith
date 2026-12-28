//! Stack trace tables for code that LLVM has optimized.
//!
//! LLVM inlines most functions that have one caller, so one address often
//! stands for several source functions. [`Sources::metadata`] describes each
//! function and line as debug info, which LLVM keeps up to date as it moves and
//! inlines code. [`Sources::tables`] then reads the outcome from the assembly,
//! where a `.loc` line ends in a comment such as `# 4:9 @[ 2:20 ]`: line 9 of
//! function 4, inlined at line 20 of function 2. It writes the tables that
//! `pith_runtime::backtrace` reads, and leaves the debug info itself out.
//!
//! The comment names functions by number because every function gets a "file" of
//! its own, named after its place in [`Sources::functions`]. LLVM prints the
//! `@[` part since version 21; from an older one, a trace lacks the callers of
//! inlined functions.

use pith_runtime::backtrace::{pack_loc, unpack_loc};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write;

/// The first metadata number used here: the prelude's stay below it. Two flags
/// and a type follow it, then a scope for each function, then the places.
const UNIT: usize = 1000;
const SCOPES: usize = UNIT + 4;

/// What the traces say about one function.
pub(crate) struct Function {
    /// empty for a thunk, which gets no frame
    pub name: String,
    /// file and line of the definition, packed as the runtime wants it
    pub defined: u32,
}

/// The source functions and files of a program, for its traces.
#[derive(Default)]
pub struct Sources {
    pub(crate) files: Vec<String>,
    pub(crate) functions: Vec<Function>,
    /// the function and line of each location, and the metadata number of the
    /// one it was inlined at or 0. they are numbered in this order.
    places: Vec<(usize, u32, usize)>,
    numbers: HashMap<(usize, u32, usize), usize>,
}

/// The descriptor of module `at`.
pub(crate) fn descriptor(at: usize) -> String {
    format!("\"pith.traces.{at}\"")
}

impl Sources {
    /// The metadata number of a line in a function, which was inlined at the
    /// place numbered `caller` unless that is 0.
    pub(crate) fn place(&mut self, function: usize, line: u32, caller: usize) -> usize {
        let next = SCOPES + self.functions.len() + self.places.len();
        *self.numbers.entry((function, line, caller)).or_insert_with_key(|key| {
            self.places.push(*key);
            next
        })
    }

    /// The metadata number of a function's scope.
    pub(crate) fn scope(&self, function: usize) -> usize {
        SCOPES + function
    }

    /// The debug info for the functions in one module.
    pub(crate) fn metadata(&self, functions: &[usize]) -> String {
        let mut text = format!(
            "!llvm.dbg.cu = !{{!{UNIT}}}\n\
             !llvm.module.flags = !{{!{0}, !{1}}}\n\
             !{UNIT} = distinct !DICompileUnit(language: DW_LANG_C, file: !DIFile(filename: \"pith\", directory: \"\"), emissionKind: LineTablesOnly)\n\
             !{0} = !{{i32 2, !\"Debug Info Version\", i32 3}}\n\
             !{1} = !{{i32 7, !\"Dwarf Version\", i32 4}}\n\
             !{2} = !DISubroutineType(types: !{{}})\n",
            UNIT + 1, UNIT + 2, UNIT + 3
        );
        let first = SCOPES + self.functions.len();
        let mut mine = vec![false; self.functions.len()];
        functions.iter().for_each(|f| mine[*f] = true);
        // whether each place is in one of these functions, or inlined there
        let mut here: Vec<bool> = Vec::with_capacity(self.places.len());
        let mut scopes = mine.clone();
        for &(f, _, caller) in &self.places {
            let is_here = if caller == 0 { mine[f] } else { here[caller - first] };
            here.push(is_here);
            scopes[f] |= is_here;
        }
        for f in (0..scopes.len()).filter(|f| scopes[*f]) {
            let line = unpack_loc(self.functions[f].defined).1;
            let _ = writeln!(
                text,
                "!{} = distinct !DISubprogram(name: \"{f}\", file: !DIFile(filename: \"{f}\", directory: \"\"), line: {line}, scopeLine: {line}, type: !{}, spFlags: DISPFlagDefinition, unit: !{UNIT})",
                self.scope(f), UNIT + 3
            );
        }
        for (i, &(f, line, caller)) in self.places.iter().enumerate().filter(|(i, _)| here[*i]) {
            let at = if caller == 0 { String::new() } else { format!(", inlinedAt: !{caller}") };
            let _ = writeln!(text, "!{} = !DILocation(line: {line}, scope: !{}{at})", first + i, self.scope(f));
        }
        text
    }

    /// The assembly of module `at` of `modules`, with trace tables in place of
    /// debug info.
    pub fn tables(&self, assembly: &str, at: usize, modules: usize) -> String {
        let mut out = String::with_capacity(assembly.len());
        let format = Format::of(assembly);
        let (begins, ends) = (format!("{}func_begin", format.label), format!("{}func_end", format.label));
        let mut tables = Tables::new(self, format);
        // the comment of the last `.loc`, until some code needs it
        let mut pending = "";
        let mut debug = false;
        for line in assembly.lines() {
            let code = line.trim_start();
            if code.starts_with('.') {
                if code.starts_with(".section") {
                    debug = code.contains(".debug_") || code.contains("__DWARF,");
                } else if matches!(code, ".text" | ".data" | ".bss") {
                    debug = false;
                }
            }
            if debug || code.starts_with(".cfi_") {
                continue;
            }
            if code.starts_with(".loc") {
                pending = ["# ", "// ", "; "].iter().find_map(|sign| code.split_once(sign)).map_or("", |(_, comment)| comment);
                continue;
            }
            if code.starts_with(".file") && code[5..].trim_start().starts_with(|c: char| c.is_ascii_digit()) {
                continue;
            }
            if let Some(n) = code.strip_prefix(&begins).and_then(|n| n.strip_suffix(':')) {
                tables.begin(n);
                pending = "";
            } else if code.starts_with(&ends) {
                tables.end();
            } else if !pending.is_empty() && stops(code) {
                if let Some(label) = tables.mark(pending) {
                    let _ = writeln!(out, "{label}:");
                }
                pending = "";
            }
            out.push_str(line);
            out.push('\n');
        }
        tables.write(&mut out, at, modules);
        out
    }
}

/// Whether a trace can name the address of this instruction: that of a call,
/// or of a trap.
fn stops(code: &str) -> bool {
    let op = code.split_ascii_whitespace().next().unwrap_or("");
    op.starts_with("call") || matches!(op, "bl" | "blr" | "ud2" | "udf")
}

/// The names an object format has for what the tables need.
struct Format {
    /// what starts a label that stays out of the object
    label: &'static str,
    /// what the assembler has before the name of an LLVM global
    global: &'static str,
    hidden: &'static str,
    /// the section for data with addresses in it, and the one for other constants
    addresses: &'static str,
    constants: &'static str,
}

const ELF: Format = Format {
    label: ".L",
    global: "",
    hidden: ".hidden",
    addresses: ".data.rel.ro,\"aw\",@progbits",
    constants: ".rodata,\"a\",@progbits",
};

const MACH_O: Format =
    Format { label: "L", global: "_", hidden: ".private_extern", addresses: "__DATA,__const", constants: "__TEXT,__const" };

impl Format {
    /// The format of some assembly, which its first section shows.
    fn of(assembly: &str) -> &'static Format {
        let first = assembly.lines().find(|line| line.starts_with("\t.section") || line.starts_with("\t.text"));
        if first.is_some_and(|line| line.contains("__TEXT,")) { &MACH_O } else { &ELF }
    }

    /// The assembler's name for the descriptor of module `at`.
    fn descriptor(&self, at: usize) -> String {
        descriptor(at).replacen('"', &format!("\"{}", self.global), 1)
    }
}

/// The number a `.loc` comment starts with, and what follows it.
fn number(text: &str) -> Option<(u32, &str)> {
    let end = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    Some((text[..end].parse().ok()?, &text[end..]))
}

/// One function's code.
struct Symbol {
    /// the number in its begin and end labels
    label: String,
    source: Option<usize>,
    lines: std::ops::Range<usize>,
}

struct Tables<'a> {
    sources: &'a Sources,
    format: &'static Format,
    symbols: Vec<Symbol>,
    open: bool,
    /// for each entry, the place at its label
    lines: Vec<usize>,
    /// function, line and the 1-based place it was inlined at
    places: Vec<(usize, u32, usize)>,
    numbers: HashMap<(usize, u32, usize), usize>,
}

impl<'a> Tables<'a> {
    fn new(sources: &'a Sources, format: &'static Format) -> Self {
        Tables { sources, format, symbols: Vec::new(), open: false, lines: Vec::new(), places: Vec::new(), numbers: HashMap::new() }
    }

    fn begin(&mut self, label: &str) {
        let start = self.lines.len();
        self.symbols.push(Symbol { label: label.to_string(), source: None, lines: start..start });
        self.open = true;
    }

    fn end(&mut self) {
        if let Some(symbol) = self.symbols.last_mut().filter(|_| self.open) {
            symbol.lines.end = self.lines.len();
        }
        self.open = false;
    }

    /// Record that the code from here on is at the place a comment describes,
    /// and return the label to put there. `None` when it still is.
    fn mark(&mut self, comment: &str) -> Option<String> {
        let symbol = self.symbols.last_mut().filter(|_| self.open)?;
        let mut chain: Vec<(usize, u32)> = Vec::new();
        for part in comment.split("@[") {
            let (function, rest) = number(part.trim_start())?;
            let (line, _) = number(rest.strip_prefix(':')?)?;
            chain.push((function as usize, line));
        }
        symbol.source = chain.last().map(|(function, _)| *function);
        let mut place = 0;
        for &(function, line) in chain.iter().rev() {
            place = *self.numbers.entry((function, line, place)).or_insert_with_key(|key| {
                self.places.push(*key);
                self.places.len()
            });
        }
        if self.lines.len() > symbol.lines.start && self.lines.last() == Some(&place) {
            return None;
        }
        self.lines.push(place);
        Some(format!("{}pith_at{}", self.format.label, self.lines.len() - 1))
    }

    fn write(&self, out: &mut String, at: usize, modules: usize) {
        let mut strings = Strings::default();
        let sources = self.sources;
        let named: Vec<(u32, u32, u32)> = {
            let mut used: BTreeMap<usize, (u32, u32, u32)> = BTreeMap::new();
            let all = self.places.iter().map(|p| p.0).chain(self.symbols.iter().filter_map(|s| s.source));
            for f in all.filter(|f| *f < sources.functions.len()) {
                used.entry(f).or_insert_with(|| {
                    let (offset, len) = strings.add(&sources.functions[f].name);
                    (offset, len, sources.functions[f].defined)
                });
            }
            (0..sources.functions.len()).map(|f| used.get(&f).copied().unwrap_or_default()).collect()
        };
        let of = |f: usize| named.get(f).copied().unwrap_or_default();
        let Format { label: l, hidden, addresses, constants, .. } = self.format;

        let _ = writeln!(out, "\t.section\t{addresses}\n\t.p2align\t3\n{l}pith_symbols:");
        let known: Vec<&Symbol> = self.symbols.iter().filter(|s| s.source.is_some()).collect();
        for s in &known {
            let (name, len, defined) = of(s.source.unwrap_or(usize::MAX));
            let _ = writeln!(
                out,
                "\t.quad\t{l}func_begin{0}\n\t.long\t{l}func_end{0}-{l}func_begin{0},{name},{len},{defined},{1},{2}",
                s.label, s.lines.start, s.lines.len()
            );
        }
        // read before it is written, so the lengths below are final
        let files: Vec<(u32, u32)> = sources.files.iter().map(|f| strings.add(f)).collect();
        let next = if at + 1 < modules { self.format.descriptor(at + 1) } else { "0".into() };
        let name = self.format.descriptor(at);
        let _ = writeln!(
            out,
            "\t.globl\t{name}\n\t{hidden}\t{name}\n{name}:\n\
             \t.quad\t{l}pith_symbols,{},{l}pith_lines,{},{l}pith_files,{}\n\
             \t.quad\t{l}pith_strings,{},{l}pith_places,{},{next}",
            known.len(), self.lines.len(), files.len(), strings.text.len(), self.places.len()
        );

        let _ = writeln!(out, "\t.section\t{constants}\n\t.p2align\t2\n{l}pith_lines:");
        for s in &self.symbols {
            for line in s.lines.clone() {
                let _ = writeln!(out, "\t.long\t{l}pith_at{line}-{l}func_begin{},{}", s.label, self.lines[line]);
            }
        }
        let _ = writeln!(out, "{l}pith_places:");
        for &(f, line, caller) in &self.places {
            let (name, len, defined) = of(f);
            // LLVM gives code it merged from several lines the line 0
            let at = if line == 0 { defined } else { pack_loc(unpack_loc(defined).0, line) };
            let _ = writeln!(out, "\t.long\t{name},{len},{at},{caller}");
        }
        let _ = writeln!(out, "{l}pith_files:");
        for (offset, len) in files {
            let _ = writeln!(out, "\t.long\t{offset},{len}");
        }
        let _ = writeln!(out, "{l}pith_strings:");
        for chunk in strings.text.as_bytes().chunks(32) {
            let bytes: Vec<String> = chunk.iter().map(u8::to_string).collect();
            let _ = writeln!(out, "\t.byte\t{}", bytes.join(","));
        }
    }
}

/// The text all names and paths are slices of.
#[derive(Default)]
struct Strings {
    text: String,
    known: HashMap<String, (u32, u32)>,
}

impl Strings {
    fn add(&mut self, s: &str) -> (u32, u32) {
        if s.is_empty() {
            return (0, 0);
        }
        *self.known.entry(s.to_string()).or_insert_with(|| {
            let offset = self.text.len();
            self.text.push_str(s);
            (offset as u32, s.len() as u32)
        })
    }
}
