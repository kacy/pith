//! An experimental second consumer of the Pith IR: the same text that
//! `ir_consumer` lowers to Cranelift, lowered to LLVM IR text instead.
//!
//! Each IR line becomes a few LLVM instructions. Locals are entry-block
//! allocas, which LLVM promotes to registers, and the inline fast paths are
//! always-inlined functions in `prelude.ll`, so none of the loop passes in
//! `ir_consumer/post_passes` have a twin here.

use crate::ir_consumer::passes::closure_opt::{build_closure_opt_ctx, optimize_closures};
use crate::ir_consumer::ir::{
    decode_string_literal, ir_functions, is_count_mark, parse_i64_operand, IrFunction,
};
use crate::ir_consumer::dce::{
    collect_live_globals_and_strings, filter_tracer_reg_body, live_functions,
};
use crate::ir_consumer::inliner::{
    LOOP_ALLOC_BYTES_CALLS, LOOP_ALLOC_CSTRING_CALLS, LOOP_ALLOC_LIST_CALLS, LOOP_KEEP_CALLS,
    LOOP_RETAIN_BYTES_CALLS, LOOP_RETAIN_CSTRING_CALLS, LOOP_RETAIN_LIST_CALLS,
};
use crate::ir_symbols::{CC_REGISTER_TRACERS, INIT_GLOBALS, INIT_GLOBALS_PREFIX};
use crate::runtime_imports::{runtime_decl, runtime_function_keys, RuntimeDecl};
use crate::options::CompileOptions;
use crate::CompileError;
use cranelift::prelude::types;
use cranelift_module::{DataId, FuncId};
use pith_runtime::abi::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;

const PRELUDE: &str = include_str!("prelude.ll");
/// The trap an overflow raises, which the runtime's signal handler knows by its
/// bytes. It is inline assembly that may read memory, where `llvm.trap` claims
/// to read none: a program can catch the overflow and look at what was stored
/// before it.
#[cfg(target_arch = "aarch64")]
const TRAP: &str = "asm sideeffect \"udf #7\", \"~{memory}\"() cold noreturn nounwind";
#[cfg(not(target_arch = "aarch64"))]
const TRAP: &str = "asm sideeffect \"ud2\", \"~{memory}\"() cold noreturn nounwind";

/// Marks a call that can't change a list, bytes or string header.
const KEEPS_HEADERS: &str = ", !tbaa !21";

/// Every spelling of `xs[i] = v`.
const LIST_STORES: &[&str] = &[
    "pith_list_set_value", "pith_list_set_value_owned", "pith_list_set_scalar",
    "pith_list_set_value_strict", "pith_list_set_value_owned_strict", "pith_list_set_scalar_strict",
    "pith_list_set_value_checked", "pith_list_set_value_owned_checked", "pith_list_set_scalar_checked",
];

fn err<T>(text: String) -> Result<T, CompileError> {
    Err(CompileError::ModuleError(format!("llvm: {text}")))
}

pub struct LlvmModule {
    pub shards: Vec<Shard>,
    pub functions: usize,
}

/// One LLVM module's text.
pub struct Shard {
    pub text: String,
    /// holds one huge function, which is worth only the cheap passes
    pub cheap: bool,
}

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
const COPIED_LINES: usize = 40;

/// The names spelled `@"<kind>.<name>"` in some LLVM text.
fn names<'t>(text: &'t str, kind: &str) -> HashSet<&'t str> {
    text.split(&format!("@\"{kind}.")).skip(1).filter_map(|p| p.split('"').next()).collect()
}

struct Ctx<'a> {
    funcs: BTreeMap<&'a str, (usize, &'a str)>,
    globals: BTreeMap<String, i64>,
    structs: HashSet<String>,
    /// literal id -> (symbol, first two bytes)
    strings: HashMap<String, (String, [u8; 2])>,
    str_globals: Vec<(String, String)>,
    keeps: HashSet<&'static str>,
    preempt: bool,
    /// a `PITH_QUARANTINE` build: every access goes through a runtime call that
    /// can tell a freed object
    quarantine: bool,
    unchecked: bool,
    entry_inits: Vec<String>,
    /// short functions with no loop that call nothing but these and inline
    /// runtime calls. a loop that calls one still counts as calling nothing.
    leaves: HashSet<&'a str>,
    /// functions that can't change a list, bytes or string header
    keepers: HashSet<&'a str>,
}

fn sym(name: &str) -> String {
    if name == "main" { "@main".into() } else { format!("@\"p.{name}\"") }
}

fn ret_type(retkind: &str) -> &'static str {
    match retkind {
        "result_reg" => "{i64, i64}",
        "result_reg_f" => "{i64, double}",
        _ => "i64",
    }
}

fn llvm_type(ty: types::Type) -> &'static str {
    match ty {
        t if t == types::F64 => "double",
        t if t == types::I32 => "i32",
        t if t == types::I16 => "i16",
        t if t == types::I8 => "i8",
        _ => "i64",
    }
}

fn runtime_ret(decl: &RuntimeDecl) -> &'static str {
    match decl.returns {
        [] => "void",
        [one] => llvm_type(*one),
        _ => "{i64, i64}",
    }
}

fn prelude() -> String {
    let mut text = PRELUDE.replace("{TRAP}", TRAP);
    let values: &[(&str, i64)] = &[
        ("ERR_DIV_ZERO", ERR_DIV_ZERO),
        ("ERR_DIV_OVERFLOW", ERR_DIV_OVERFLOW),
        ("LIST_HANDLE_ALIGN", LIST_HANDLE_ALIGN),
        ("LIST_MAGIC", LIST_MAGIC as i64),
        ("LIST_LEN", LIST_IMPL_VALUES8_LEN_OFFSET as i64),
        ("LIST_PTR", LIST_IMPL_VALUES8_PTR_OFFSET as i64),
        ("LIST_ELEM_SIZE", LIST_IMPL_ELEM_SIZE_OFFSET as i64),
        ("LIST_TAG", LIST_IMPL_TYPE_TAG_OFFSET as i64),
        ("LIST_TAG_PRIMITIVE", LIST_TYPE_TAG_PRIMITIVE as i64),
        ("BYTES_HANDLE_ALIGN", BYTES_HANDLE_ALIGN),
        ("BYTES_MAGIC_OFFSET", BYTES_MAGIC_OFFSET as i64),
        ("BYTES_MAGIC", BYTES_MAGIC as i64),
        ("BYTES_LEN", BYTES_DATA_LEN_OFFSET as i64),
        ("BYTES_PTR", BYTES_DATA_PTR_OFFSET as i64),
        ("BUF_HANDLE_ALIGN", BYTE_BUFFER_HANDLE_ALIGN),
        ("BUF_MAGIC_OFFSET", BYTE_BUFFER_MAGIC_OFFSET as i64),
        ("BUF_MAGIC", BYTE_BUFFER_MAGIC as i64),
        ("BUF_LEN", BYTE_BUFFER_DATA_LEN_OFFSET as i64),
        ("BUF_CAP", BYTE_BUFFER_DATA_CAP_OFFSET as i64),
        ("BUF_PTR", BYTE_BUFFER_DATA_PTR_OFFSET as i64),
        ("CSTRING_STATIC_MAGIC", CSTRING_STATIC_MAGIC as i64),
        ("LOCAL_COUNTS", SWITCH_LOCAL_COUNTS as i64),
        ("RETAIN_MASK", SWITCH_STRUCT_RETAIN_FAST_MASK as i64),
        ("RELEASE_MASK", SWITCH_STRUCT_RELEASE_FAST_MASK as i64),
        ("STRUCT_MAGIC_FROM_DATA", STRUCT_MAGIC_FROM_DATA as i64),
        ("STRUCT_FLAGS_FROM_DATA", STRUCT_FLAGS_FROM_DATA as i64),
        ("STRUCT_STRONG_FROM_DATA", STRUCT_STRONG_FROM_DATA as i64),
        ("STRUCT_DTOR_FROM_DATA", STRUCT_DTOR_FROM_DATA as i64),
        ("STRUCT_MAGIC", STRUCT_MAGIC as i64),
        ("STRUCT_BAD_FLAGS", (STRUCT_DEAD_MASK | STRUCT_SHARED_MASK) as i64),
        ("STRUCT_SHARED_MASK", STRUCT_SHARED_MASK as i64),
        ("STRUCT_DEAD_MASK", STRUCT_DEAD_MASK as i64),
        ("CLOSURE_HANDLE_ALIGN", CLOSURE_HANDLE_ALIGN),
        ("CLOSURE_MAGIC_OFFSET", CLOSURE_MAGIC_OFFSET as i64),
        ("CLOSURE_MAGIC", CLOSURE_MAGIC as i64),
        ("CLOSURE_FUNC_PTR_OFFSET", CLOSURE_FUNC_PTR_OFFSET as i64),
        ("CLOSURE_ENV_OFFSET", CLOSURE_ENV_OFFSET as i64),
        ("CLOSURE_ENV_SLOTS", PITH_CLOSURE_ENV_SLOTS as i64),
    ];
    for (name, value) in values {
        text = text.replace(&format!("{{{name}}}"), &value.to_string());
    }
    for name in LIST_STORES {
        let (ty, bind, value) = if name.ends_with("_checked") { ("i64", "%r = ", " %r") } else { ("void", "", "") };
        let _ = writeln!(
            text,
            "define internal preserve_allcc {ty} @cold.{name}(i64 %a, i64 %b, i64 %c) noinline cold nounwind \"frame-pointer\"=\"all\" {{\n  {bind}call {ty} @{name}(i64 %a, i64 %b, i64 %c)\n  ret {ty}{value}\n}}"
        );
    }
    text
}

/// Lower IR text to LLVM modules: `shards` of them, or as many as the size asks
/// for when that is 0.
pub fn emit(ir_text: &str, shards: usize) -> Result<LlvmModule, CompileError> {
    let options = CompileOptions::from_env()?;
    if options.sanitize_hooks.is_some() || options.count_check.is_enabled() {
        return err("PITH_SANITIZE and PITH_CHECK_COUNTS need the cranelift backend".into());
    }
    let lines: Vec<&str> = ir_text.lines().filter(|l| !is_count_mark(l)).collect();
    let functions = ir_functions(&lines);
    let live = live_functions(&functions);
    let (live_globals, live_strings) = collect_live_globals_and_strings(&functions, live.as_ref());
    let mut ctx = Ctx {
        funcs: BTreeMap::new(),
        globals: BTreeMap::new(),
        structs: HashSet::new(),
        strings: HashMap::new(),
        str_globals: Vec::new(),
        keeps: [
            LOOP_KEEP_CALLS,
            LOOP_ALLOC_LIST_CALLS,
            LOOP_ALLOC_BYTES_CALLS,
            LOOP_ALLOC_CSTRING_CALLS,
            LOOP_RETAIN_LIST_CALLS,
            LOOP_RETAIN_BYTES_CALLS,
            LOOP_RETAIN_CSTRING_CALLS,
        ]
        .into_iter()
        .flatten()
        .copied()
        .collect(),
        preempt: options.green_preempt,
        quarantine: options.quarantine,
        unchecked: std::env::var("PITH_LLVM_UNCHECKED").is_ok(),
        entry_inits: Vec::new(),
        leaves: HashSet::new(),
        keepers: HashSet::new(),
    };
    let mut order: Vec<&IrFunction> = Vec::new();
    for f in &functions {
        if live.as_ref().is_none_or(|s| s.contains(f.name)) && !ctx.funcs.contains_key(f.name) {
            ctx.funcs.insert(f.name, (f.params.len(), f.retkind));
            order.push(f);
        }
    }

    let mut literals: Vec<(String, String)> = Vec::new();
    let mut in_func = false;
    for line in &lines {
        let mut parts = line.split_whitespace();
        let Some(op) = parts.next() else { continue };
        if in_func {
            in_func = op != "endfunc";
            continue;
        }
        let rest: Vec<&str> = parts.collect();
        match op {
            "func" => in_func = true,
            "string" => literals.push((rest[0].to_string(), decode_string_literal(line))),
            "struct" => {
                ctx.structs.insert(rest[0].to_string());
            }
            "struct_alias" if ctx.structs.contains(rest[1]) => {
                ctx.structs.insert(rest[0].to_string());
            }
            "global" if live_globals.as_ref().is_none_or(|s| s.contains(rest[0])) => {
                let init = match rest[1] {
                    "list" | "map" | "set" | "set_int" => 0,
                    s if s.starts_with("str:") => {
                        ctx.str_globals.push((rest[0].to_string(), s[4..].to_string()));
                        0
                    }
                    s => parse_i64_operand(s, "global initializer", line, rest[0])?,
                };
                ctx.globals.entry(rest[0].to_string()).or_insert(init);
            }
            _ => {}
        }
    }
    let needed: HashSet<&String> = ctx.str_globals.iter().map(|(_, s)| s).collect();
    let mut by_text: HashMap<&str, String> = HashMap::new();
    let total: usize = order.iter().map(|f| f.body.len() + 20).sum();
    let shards = if shards == 0 { total.div_ceil(SHARD_LINES) } else { shards };
    let split = shards > 1;
    let mut data = String::new();
    let mut data_decls: BTreeMap<String, String> = BTreeMap::new();
    let linkage = if split { "hidden" } else { "internal" };
    for (id, content) in &literals {
        if live_strings.as_ref().is_some_and(|s| !s.contains(id)) && !needed.contains(id) {
            continue;
        }
        let name = by_text.entry(content.as_str()).or_insert_with(|| {
            let name = format!("@\"s.{id}\"");
            let mut bytes = String::new();
            for b in content.bytes().chain([0]) {
                if b.is_ascii_alphanumeric() || b == b' ' {
                    bytes.push(b as char);
                } else {
                    let _ = write!(bytes, "\\{b:02X}");
                }
            }
            let n = content.len();
            let _ = writeln!(
                data,
                "{name} = {linkage} constant {{ i32, i32, i64, [{} x i8] }} {{ i32 {}, i32 0, i64 {n}, [{} x i8] c\"{bytes}\" }}, align {CSTRING_ALIGN}",
                n + 1, CSTRING_STATIC_MAGIC, n + 1
            );
            data_decls.insert(
                format!("s.{id}"),
                format!("{name} = external hidden constant {{ i32, i32, i64, [{} x i8] }}, align {CSTRING_ALIGN}\n", n + 1),
            );
            name
        });
        let mut b = content.bytes();
        let prefix = [b.next().unwrap_or(0), b.next().unwrap_or(0)];
        ctx.strings.insert(id.clone(), (name.clone(), prefix));
    }
    for (name, init) in &ctx.globals {
        let _ = writeln!(data, "@\"g.{name}\" = {linkage} global i64 {init}, align 8");
        data_decls.insert(format!("g.{name}"), format!("@\"g.{name}\" = external hidden global i64, align 8\n"));
    }

    let mut inits: Vec<&str> = ctx.funcs.keys().copied().filter(|n| n.contains(CC_REGISTER_TRACERS)).collect();
    inits.sort_by_key(|n| (n.len(), *n));
    let mut globals: Vec<&str> = ctx.funcs.keys().copied().filter(|n| n.starts_with(INIT_GLOBALS_PREFIX)).collect();
    globals.sort_by_key(|n| (n.len(), *n));
    inits.extend(globals);
    inits.extend(ctx.funcs.contains_key(INIT_GLOBALS).then_some(INIT_GLOBALS));
    ctx.entry_inits = inits.into_iter().map(str::to_string).collect();

    let mut runtime = String::new();
    let mut declared: HashSet<&str> = HashSet::new();
    for key in runtime_function_keys() {
        let Some(decl) = runtime_decl(key) else { continue };
        if declared.insert(decl.symbol) {
            let params: Vec<&str> = decl.params.iter().map(|t| llvm_type(*t)).collect();
            let _ = writeln!(runtime, "declare {} @{}({}) nounwind", runtime_ret(decl), decl.symbol, params.join(", "));
        }
    }

    // the closure pass only asks whether a name is declared, so any id will do
    let func_ids: HashMap<String, FuncId> =
        ctx.funcs.keys().map(|n| (n.to_string(), FuncId::from_u32(0))).collect();
    let global_ids: HashMap<String, DataId> =
        ctx.globals.keys().map(|n| (n.clone(), DataId::from_u32(0))).collect();
    let closures = build_closure_opt_ctx(&functions, &func_ids, &global_ids, &ctx.structs);

    // a leaf may call an earlier-found leaf, so look until nothing is added
    loop {
        let found: Vec<&str> = order
            .iter()
            .filter(|f| f.body.len() <= COPIED_LINES && !ctx.leaves.contains(f.name) && is_leaf(f, &ctx))
            .map(|f| f.name)
            .collect();
        if found.is_empty() {
            break;
        }
        ctx.leaves.extend(found);
    }
    ctx.keepers = header_keepers(&order, &ctx);

    let mut bodies: Vec<String> = Vec::with_capacity(order.len());
    for f in &order {
        let filtered;
        let body: &[&str] = match &live {
            Some(set) if f.name.contains(CC_REGISTER_TRACERS) => {
                filtered = filter_tracer_reg_body(&f.body, set);
                &filtered
            }
            _ => &f.body,
        };
        let rewritten = optimize_closures(body, f.name, &f.params, &closures, &func_ids, &global_ids, &ctx.structs);
        let lines: Vec<&str>;
        let body = match &rewritten {
            Some(r) => {
                lines = r.iter().map(String::as_str).collect();
                &lines[..]
            }
            None => body,
        };
        let mut text = String::new();
        Func::new(&ctx, f).lower(body, &mut text)?;
        bodies.push(text);
    }

    // functions stay in source order, cut into runs of about equal size. a huge
    // one stands alone.
    let huge = |i: usize| split && order[i].body.len() > HUGE_LINES;
    let target = total.div_ceil(shards.max(1));
    let mut plan: Vec<(Vec<usize>, bool)> = Vec::new();
    let mut run: Vec<usize> = Vec::new();
    let mut size = 0;
    for i in 0..order.len() {
        if huge(i) {
            plan.push((vec![i], true));
            continue;
        }
        run.push(i);
        size += order[i].body.len() + 20;
        if split && size >= target {
            plan.push((std::mem::take(&mut run), false));
            size = 0;
        }
    }
    if !run.is_empty() {
        plan.push((run, false));
    }

    let index: HashMap<&str, usize> = order.iter().enumerate().map(|(i, f)| (f.name, i)).collect();
    let calls: Vec<Vec<usize>> =
        bodies.iter().map(|b| names(b, "p").into_iter().filter_map(|n| index.get(n).copied()).collect()).collect();
    let mut home = vec![0; order.len()];
    for (at, (members, _)) in plan.iter().enumerate() {
        members.iter().for_each(|&i| home[i] = at);
    }
    let mut shared = vec![false; order.len()];
    for (i, callees) in calls.iter().enumerate() {
        callees.iter().filter(|&&c| home[c] != home[i]).for_each(|&c| shared[c] = true);
    }

    let mut out: Vec<Shard> = Vec::new();
    for (at, (members, cheap)) in plan.iter().enumerate() {
        // small callees from other shards, two calls deep
        let mut copied: BTreeMap<usize, ()> = BTreeMap::new();
        let mut edge: Vec<usize> = members.clone();
        for _ in 0..if *cheap { 0 } else { 2 } {
            let next: Vec<usize> = edge
                .iter()
                .flat_map(|&i| calls[i].iter().copied())
                .filter(|&c| home[c] != at && order[c].body.len() <= COPIED_LINES && order[c].name != "main")
                .filter(|&c| copied.insert(c, ()).is_none())
                .collect();
            edge = next;
        }
        copied.keys().for_each(|&c| shared[c] = true);
        let mut code = String::new();
        for &i in members {
            // a copy in another shard may call it, so only a function nobody
            // else names is private
            code.push_str(&bodies[i].replacen("{LINKAGE}", if order[i].name == "main" { "" } else { "{OWN}" }, 1));
        }
        for &i in copied.keys() {
            code.push_str(&bodies[i].replacen("{LINKAGE}", "available_externally hidden", 1));
        }
        let mut text = prelude();
        text.push_str(&runtime);
        if at == 0 {
            text.push_str(&data);
        } else {
            for kind in ["s", "g"] {
                let mut used: Vec<&str> = names(&code, kind).into_iter().collect();
                used.sort_unstable();
                used.iter().filter_map(|n| data_decls.get(&format!("{kind}.{n}"))).for_each(|d| text.push_str(d));
            }
        }
        let mut callees: Vec<usize> = names(&code, "p").into_iter().filter_map(|n| index.get(n).copied()).collect();
        callees.sort_unstable();
        for c in callees {
            if home[c] != at {
                shared[c] = true;
                if !copied.contains_key(&c) {
                    let f = order[c];
                    let params = vec!["i64"; f.params.len()].join(", ");
                    let _ = writeln!(text, "declare hidden {} {}({params}) nounwind", ret_type(f.retkind), sym(f.name));
                }
            }
        }
        text.push_str(&code);
        // no tail calls: runaway recursion has to run out of stack, not loop, and
        // a stack trace names every caller
        text.push_str("attributes #0 = { nounwind null_pointer_is_valid \"frame-pointer\"=\"all\" \"probe-stack\"=\"inline-asm\" \"disable-tail-calls\"=\"true\" }\n");
        out.push(Shard { text, cheap: *cheap });
    }
    // only now is it known which functions another shard names
    for (shard, (members, _)) in out.iter_mut().zip(&plan) {
        let mut text = String::with_capacity(shard.text.len());
        let mut parts = shard.text.split("{OWN}");
        text.push_str(parts.next().unwrap_or(""));
        for (part, &i) in parts.zip(members.iter().filter(|&&i| order[i].name != "main")) {
            text.push_str(if shared[i] { "hidden" } else { "internal" });
            text.push_str(part);
        }
        shard.text = text;
    }
    Ok(LlvmModule { shards: out, functions: order.len() })
}

/// The variables that hold floats: some store gives one a float, and every other
/// gives it a float or a struct field, whose type the text leaves out. Assume
/// that all do, and drop one at a store of anything else until no more go.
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
    // whether a register holds a float, when only a field leaves that open
    let float = |r: &str, floats: &HashSet<String>, field: bool| {
        defs.get(r).is_some_and(|d| match d[0] {
            "fadd" | "fsub" | "fmul" | "fdiv" | "fconst" => true,
            "field" => field,
            "load" => floats.contains(d[2]),
            "call" => d.get(3) == Some(&"float"),
            _ => false,
        })
    };
    let mut floats: HashSet<String> = HashSet::new();
    loop {
        let more: Vec<&str> =
            stores.iter().filter(|(v, r)| vars.contains(*v) && !floats.contains(*v) && float(r, &floats, false)).map(|s| s.0).collect();
        if more.is_empty() {
            break;
        }
        floats.extend(more.into_iter().map(str::to_string));
    }
    loop {
        let before = floats.len();
        for (v, r) in &stores {
            if !float(r, &floats, true) {
                floats.remove(*v);
            }
        }
        if floats.len() == before {
            return floats;
        }
    }
}

/// A function's variables. A call to one of these names is a call to the closure
/// it holds, whatever function has the same name.
fn locals<'f>(f: &'f IrFunction<'_>) -> HashSet<&'f str> {
    let stored = f.body.iter().filter_map(|line| line.trim_start().strip_prefix("store ")?.split_whitespace().next());
    f.params.iter().map(String::as_str).chain(stored).collect()
}

/// Whether a function runs a few instructions and returns: no jump back, and no
/// call but inline ones and other leaves.
fn is_leaf(f: &IrFunction<'_>, ctx: &Ctx<'_>) -> bool {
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
            Some("call") => ctx.steady_call(t[2]) && !locals.contains(t[2]),
            Some("rcall" | "calli" | "callc" | "concat" | "concatn" | "appendn" | "salloc" | "closure_ref") => false,
            _ => true,
        }
    })
}

/// The functions that can't change a list, bytes or string header: all they call
/// are runtime functions that don't, and each other.
fn header_keepers<'a>(order: &[&IrFunction<'a>], ctx: &Ctx<'_>) -> HashSet<&'a str> {
    let mut calls: Vec<(&'a str, Vec<&'a str>)> = Vec::new();
    for f in order {
        let mut own = Vec::new();
        let locals = locals(f);
        let ok = f.body.iter().all(|line| {
            let mut t = line.split_whitespace();
            let callee = match t.next() {
                Some("call") => t.nth(1),
                Some("rcall") => t.nth(2),
                Some("calli" | "callc" | "concat" | "concatn" | "appendn" | "salloc" | "closure_ref") => return false,
                _ => return true,
            };
            let Some(callee) = callee.filter(|c| !locals.contains(c)) else { return false };
            if ctx.funcs.contains_key(callee) {
                own.push(callee);
                return true;
            }
            let frees = LIST_STORES.contains(&callee) && !callee.contains("scalar");
            !ctx.globals.contains_key(callee) && (ctx.keeps.contains(callee) || is_inline_call(callee) && !frees)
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

impl Ctx<'_> {
    /// The mark for a call to `name`, if it leaves headers alone.
    fn keeps(&self, name: &str) -> &'static str {
        let known = if self.funcs.contains_key(name) { self.keepers.contains(name) } else { self.keeps.contains(name) };
        if known { KEEPS_HEADERS } else { "" }
    }

    /// A call that takes a few instructions and frees nothing.
    fn steady_call(&self, name: &str) -> bool {
        if self.funcs.contains_key(name) {
            return self.leaves.contains(name);
        }
        is_inline_call(name) && !self.globals.contains_key(name)
    }
}

struct Func<'a> {
    ctx: &'a Ctx<'a>,
    f: &'a IrFunction<'a>,
    regs: HashMap<usize, String>,
    /// the float form of registers that have one
    floats: HashMap<usize, String>,
    /// variables that only ever hold floats, kept as such so that a loop's
    /// running values stay in float registers
    float_vars: HashSet<String>,
    /// registers that hold a literal's address, for `s == "literal"`
    literals: HashMap<usize, [u8; 2]>,
    vars: HashSet<String>,
    allocas: String,
    out: String,
    next: usize,
    seen_labels: HashSet<String>,
    terminated: bool,
    /// small loops that call nothing, which poll once per batch, by header
    counted: HashMap<&'a str, Counted<'a>>,
    /// while lowering a loop's unchecked copy: its labels, and the checked
    /// operations a batch's size test covers, by result register
    copy: Option<Copied<'a>>,
    /// the line being lowered
    line: usize,
    /// what the current batch's scans found, by list variable and offset
    scanned: HashMap<(String, i64), String>,
    /// values that hold a live closure or a new struct for certain
    vouched: HashSet<String>,
    /// labels on rare paths
    cold: HashSet<&'a str>,
    /// variables whose only value is a string literal, and its first two bytes
    literal_vars: HashMap<&'a str, [u8; 2]>,
}

/// Passes between two polls in a loop that calls nothing.
const BATCH: usize = 512;
/// Fewest passes in a batch worth reading the elements for first.
const SCAN_PASSES: usize = 32;
/// Longest such loop, in IR lines.
const MAX_BATCHED_LINES: usize = 256;

/// `while iv < bound` counting up by one, where nothing in the loop writes the
/// bound and nothing but the last step writes the counter.
struct Counted<'a> {
    iv: &'a str,
    /// a variable, or a constant in decimal
    bound: Result<&'a str, &'a str>,
    exit: &'a str,
    test: usize,
    /// lines of the loop, header label to the jump back
    lines: std::ops::Range<usize>,
}

/// How large a value can get during one batch, as a recipe the outer loop
/// evaluates on the values it holds when the batch starts.
#[derive(Clone, Debug)]
enum Size {
    Const(u64),
    /// a variable's size now
    Now(String),
    /// the larger of the counter now and the batch's stop
    Counter,
    /// the largest element this batch reads at counter + offset in a list
    /// variable, found by reading them all first
    Scan(String, i64),
    Add(Box<Size>, Box<Size>),
    Mul(Box<Size>, Box<Size>),
    Max(Box<Size>, Box<Size>),
}

impl Size {
    /// The scans this recipe reads.
    fn scans<'s>(&'s self, found: &mut std::collections::BTreeSet<(&'s str, i64)>) {
        match self {
            Size::Scan(var, offset) => drop(found.insert((var, *offset))),
            Size::Add(a, b) | Size::Mul(a, b) | Size::Max(a, b) => {
                a.scans(found);
                b.scans(found);
            }
            Size::Const(_) | Size::Now(_) | Size::Counter => {}
        }
    }
}

/// What a counted loop's unchecked copy may leave out.
struct Copied<'a> {
    /// what its labels start with: "F" when some operations keep their checks,
    /// "V" when a scan of the elements showed that none needs one
    kind: &'static str,
    labels: HashSet<&'a str>,
    /// checked operations that fit, by result register
    fits: HashSet<&'a str>,
    /// element reads and stores that are in bounds, by line: the elements' address
    inside: HashMap<usize, String>,
}

/// An element read or store at `counter + offset` in a list or bytes variable
/// the loop does not reassign.
struct Access<'a> {
    line: usize,
    var: &'a str,
    offset: i64,
    bytes: bool,
    store: bool,
}

/// Bounds the values in one counted loop. A value with no bound has none
/// (`None`), and an operation that needs it keeps its check.
struct Sizes<'t, 'a> {
    region: &'t [Vec<&'a str>],
    iv: &'a str,
    /// what each register holds; `None` for one written twice
    defs: HashMap<&'a str, Option<&'t Vec<&'a str>>>,
    /// this function's variables. another task may write a global mid-batch.
    vars: &'t HashSet<String>,
    busy: Vec<&'a str>,
    /// element reads whose size a scan can find: the list variable and offset
    scans: HashMap<&'a str, (&'a str, i64)>,
}

impl<'t, 'a> Sizes<'t, 'a> {
    fn new(region: &'t [Vec<&'a str>], iv: &'a str, vars: &'t HashSet<String>) -> Self {
        let mut defs = HashMap::new();
        for t in region {
            if t.len() > 1 && !matches!(t[0], "store" | "label" | "jmp" | "brif" | "loc" | "sstore") {
                defs.entry(t[1]).and_modify(|d| *d = None).or_insert(Some(t));
            }
        }
        Sizes { region, iv, defs, vars, busy: Vec::new(), scans: HashMap::new() }
    }

    fn join(a: Size, b: Size, how: fn(Box<Size>, Box<Size>) -> Size) -> Size {
        how(Box::new(a), Box::new(b))
    }

    fn def(&self, r: &str) -> Option<&'t Vec<&'a str>> {
        self.defs.get(r).copied().flatten()
    }

    fn reg(&mut self, r: &str) -> Option<Size> {
        let t = self.def(r)?;
        match t[0] {
            "iconst" => Some(Size::Const(t[2].parse::<i64>().ok()?.unsigned_abs())),
            "load" => self.var(t[2]),
            "addc" | "subc" | "addnsw" => Some(Self::join(self.reg(t[2])?, self.reg(t[3])?, Size::Add)),
            "mulc" => Some(Self::join(self.reg(t[2])?, self.reg(t[3])?, Size::Mul)),
            "div" => self.reg(t[2]),
            "mod" => self.reg(t[3]),
            "band" | "and" => {
                // a mask that is a constant with a clear sign bit
                let mask = [t[2], t[3]].iter().find_map(|r| {
                    let d = self.def(r)?;
                    let k = if d[0] == "iconst" { d[2].parse::<i64>().ok()? } else { -1 };
                    (k >= 0).then_some(k as u64)
                })?;
                Some(Size::Const(mask))
            }
            "eq" | "neq" | "lt" | "gt" | "lte" | "gte" | "ult" | "ugt" | "ulte" | "ugte" => Some(Size::Const(1)),
            "call" if self.scans.contains_key(r) => {
                let (var, offset) = self.scans[r];
                Some(Size::Scan(var.to_string(), offset))
            }
            "call" => match t[2] {
                "bytes_get" | "bytes_get_strict" | "byte_at" | "pith_cstring_byte_at" | "pith_cstring_byte_at_strict" => {
                    Some(Size::Const(256))
                }
                "min" | "max" => Some(Self::join(self.reg(t[5])?, self.reg(t[6])?, Size::Max)),
                _ => None,
            },
            _ => None,
        }
    }

    fn stores(&self, v: &str) -> impl Iterator<Item = (usize, &'t Vec<&'a str>)> + use<'t, 'a, '_> {
        let v = v.to_string();
        self.region.iter().enumerate().filter(move |(_, t)| t.first() == Some(&"store") && t[1] == v)
    }

    /// `k` when the register holds counter + k at line `at` of the region.
    fn offset(&self, r: &str, at: usize) -> Option<i64> {
        let t = self.def(r)?;
        let constant = |r: &str| self.def(r).filter(|d| d[0] == "iconst").and_then(|d| d[2].parse::<i64>().ok());
        let k = match t[0] {
            "load" if t[2] == self.iv => 0,
            "load" if self.vars.contains(t[2]) => {
                // a copy of the counter, made on every pass ahead of this read
                let mut stores = self.stores(t[2]);
                let (line, store) = stores.next()?;
                let straight = self.region[1..line].iter().filter(|t| t.first() == Some(&"label")).count() == 1;
                if stores.next().is_some() || !straight || line > at {
                    return None;
                }
                self.offset(store[2], line)?
            }
            "addc" | "add" | "addnsw" => self.offset(t[2], at)?.checked_add(constant(t[3])?)?,
            "subc" | "sub" => self.offset(t[2], at)?.checked_sub(constant(t[3])?)?,
            _ => return None,
        };
        (k.unsigned_abs() < 1 << 20).then_some(k)
    }

    /// The accesses one test per batch can cover.
    fn accesses(&self) -> Vec<Access<'a>> {
        let mut found = Vec::new();
        for (line, t) in self.region.iter().enumerate().filter(|(_, t)| t.first() == Some(&"call")) {
            let (bytes, store) = match t[2] {
                "pith_list_get_value_strict" | "pith_list_get_value" | "pith_list_get_value_unchecked" => (false, false),
                "bytes_get_strict" | "bytes_get" => (true, false),
                name if LIST_STORES.contains(&name) => (false, true),
                _ => continue,
            };
            let Some(from) = self.def(t[5]).filter(|d| d[0] == "load" && self.vars.contains(d[2])) else { continue };
            if self.stores(from[2]).next().is_some() {
                continue;
            }
            if let Some(offset) = self.offset(t[6], line) {
                found.push(Access { line, var: from[2], offset, bytes, store });
            }
        }
        // a store that may release the old element could free a list this loop
        // only borrows, unless the test above shows that it holds plain words
        let releases = self.region.iter().enumerate().any(|(line, t)| {
            t.first() == Some(&"call") && LIST_STORES.contains(&t[2]) && !t[2].contains("scalar")
                && !found.iter().any(|a| a.line == line)
        });
        if releases { Vec::new() } else { found }
    }

    /// The checked operations with a bound, and the bounds.
    fn covered(&mut self) -> (HashSet<&'a str>, Vec<Size>) {
        let region = self.region;
        let checked = region.iter().filter(|t| matches!(t.first(), Some(&("addc" | "subc" | "mulc"))));
        checked.filter_map(|t| Some((t[1], self.reg(t[1])?))).unzip()
    }

    /// Whether reading a batch's integers first could leave the loop with no
    /// check at all, so that it can run as vector code. If so, `scans` is
    /// filled in and the result names the lists scanned and the lists stored to,
    /// which must differ. A list both read and stored to keeps its scanned
    /// values only when each pass reads an element before it stores the same one.
    fn scan(&mut self, accesses: &[Access<'a>]) -> Option<Vec<(&'a str, &'a str)>> {
        let covers = |line: usize| accesses.iter().any(|a| a.line == line);
        let simple = self.region.iter().enumerate().all(|(line, t)| match t.first().copied() {
            Some("call") => covers(line) || matches!(t[2], "min" | "max"),
            Some("sstore" | "div" | "mod") => false,
            _ => true,
        });
        let region = self.region;
        let ints: Vec<&Access<'a>> =
            accesses.iter().filter(|a| !a.bytes && !a.store && region[a.line][3] != "float").collect();
        let stores = || accesses.iter().filter(|a| a.store);
        let kept = |a: &Access<'a>| stores().filter(|s| s.var == a.var).all(|s| s.offset == a.offset && s.line > a.line);
        if !simple || ints.is_empty() || !ints.iter().all(|a| kept(a)) {
            return None;
        }
        let checks = region.iter().filter(|t| matches!(t.first(), Some(&("addc" | "subc" | "mulc")))).count();
        if self.covered().0.len() == checks {
            return None;
        }
        self.scans = ints.iter().map(|a| (region[a.line][1], (a.var, a.offset))).collect();
        if self.covered().0.len() != checks {
            self.scans.clear();
            return None;
        }
        Some(ints.iter().flat_map(|a| stores().filter(|s| s.var != a.var).map(|s| (a.var, s.var))).collect())
    }

    fn var(&mut self, v: &'a str) -> Option<Size> {
        if v == self.iv {
            return Some(Size::Counter);
        }
        if self.busy.contains(&v) || !self.vars.contains(v) {
            return None;
        }
        let region = self.region;
        let mut held = Size::Now(v.to_string());
        let mut grows: Option<Size> = None;
        self.busy.push(v);
        for t in region.iter().filter(|t| t.first() == Some(&"store") && t[1] == v) {
            let d = self.def(t[2]);
            // `v = v + step`, once a pass, moves v by at most BATCH steps
            let step = d.filter(|d| matches!(d[0], "addc" | "subc")).and_then(|d| {
                let own = |r: &str| self.def(r).is_some_and(|l| l[0] == "load" && l[2] == v);
                if own(d[2]) { Some(d[3]) } else if d[0] == "addc" && own(d[3]) { Some(d[2]) } else { None }
            });
            let size = self.reg(step.unwrap_or(t[2]));
            let Some(size) = size else {
                self.busy.pop();
                return None;
            };
            if step.is_some() {
                let all = Self::join(size, Size::Const(BATCH as u64), Size::Mul);
                grows = Some(match grows { Some(g) => Self::join(g, all, Size::Add), None => all });
            } else {
                held = Self::join(held, size, Size::Max);
            }
        }
        self.busy.pop();
        Some(match grows { Some(g) => Self::join(held, g, Size::Add), None => held })
    }
}

/// The innermost counted loops short enough, and free enough of calls, to run
/// a batch of passes unpolled, by header label. A loop is the run of lines
/// from a label to the one jump back to it.
fn counted_loops<'a>(
    toks: &[Vec<&'a str>],
    inline: impl Fn(&str) -> bool,
    local: impl Fn(&str) -> bool,
) -> HashMap<&'a str, Counted<'a>> {
    let mut at: HashMap<&str, usize> = HashMap::new();
    let mut back: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (i, t) in toks.iter().enumerate() {
        let targets = match t.first().copied() {
            Some("label") => {
                at.insert(t[1], i);
                continue;
            }
            Some("jmp") => &t[1..2],
            Some("brif") => &t[2..4],
            _ => continue,
        };
        for target in targets {
            if let Some(&start) = at.get(*target) {
                back.entry(start).or_default().push(i);
            }
        }
    }
    let mut found = HashMap::new();
    for (&start, jumps) in &back {
        let &[end] = &jumps[..] else { continue };
        let region = &toks[start..end];
        let calls = region.iter().any(|t| match t.first().copied() {
            Some("call") => !inline(t[2]),
            Some("rcall") => t[3] != "pith_list_get_opt_pair",
            Some("calli" | "callc" | "concat" | "concatn" | "appendn" | "salloc" | "closure_ref") => true,
            _ => false,
        });
        let innermost = back.range(start + 1..=end).next().is_none();
        if calls || !innermost || toks[end][0] != "jmp" || region.len() > MAX_BATCHED_LINES {
            continue;
        }
        let code = |range: std::ops::Range<usize>| range.filter(|&i| toks[i].first().is_some_and(|o| *o != "loc"));
        let head: Vec<usize> = code(start + 1..end).take(4).collect();
        let tail: Vec<usize> = code(start + 1..end).rev().take(4).collect();
        let (&[a, b, lt, br], &[store, add, one, load]) = (&head[..], &tail[..]) else { continue };
        let (a, b, lt, br) = (&toks[a], &toks[b], &toks[lt], (&toks[br], br));
        let (store, add, one, load) = (&toks[store], &toks[add], &toks[one], &toks[load]);
        let iv = a.get(2).copied().unwrap_or("");
        let writes = |v: &str| region.iter().filter(|t| t.first() == Some(&"store") && t[1] == v).count();
        let bound = match b[0] {
            "load" if local(b[2]) && writes(b[2]) == 0 => Ok(b[2]),
            "iconst" => Err(b[2]),
            _ => continue,
        };
        if a[0] == "load" && local(iv) && writes(iv) == 1
            && lt[0] == "lt" && lt[2] == a[1] && lt[3] == b[1]
            && br.0[0] == "brif" && br.0[1] == lt[1]
            && load[0] == "load" && load[2] == iv
            && one[0] == "iconst" && one[2] == "1"
            && add[0] == "addnsw" && add[2] == load[1] && add[3] == one[1]
            && store[0] == "store" && store[1] == iv && store[2] == add[1]
        {
            found.insert(toks[start][1], Counted { iv, bound, exit: br.0[3], test: br.1, lines: start..end + 1 });
        }
    }
    found
}

/// Runtime calls that are a few inline instructions, or a scan that is short
/// next to a time slice.
fn is_inline_call(name: &str) -> bool {
    LIST_STORES.contains(&name)
        || matches!(name, "pith_list_get_value_strict" | "pith_list_get_value" | "pith_list_get_value_unchecked"
            | "pith_list_len" | "bytes_len" | "pith_bytes_data_ptr" | "bytes_get" | "bytes_get_strict"
            | "bytes_read_word" | "bytes_mask_eq16" | "bytes_mask_lt16" | "bytes_mask_any4_16"
            | "byte_buffer_len" | "byte_buffer_write_byte" | "byte_buffer_write_word" | "string_len" | "byte_at" | "pith_cstring_byte_at"
            | "pith_cstring_byte_at_strict" | "min" | "max" | "pith_min" | "pith_max" | "abs" | "pith_abs" | "clamp" | "pith_clamp"
            | "pith_cstring_len" | "pith_byte_buffer_len" | "pith_closure_get_env" | "pith_int_trailing_zeros" | "pith_int_leading_zeros"
            | "pith_load_u8" | "pith_load_u16" | "pith_load_u32" | "pith_load_u64" | "pith_store_u64"
            | "pith_int_to_float" | "to_float" | "pith_float_to_int" | "to_int" | "pith_sqrt" | "sqrt" | "Int64")
        || name.starts_with("pith_wrapping_")
        || name.starts_with("Int") && name.len() < 6
        || name.starts_with("UInt") && name.len() < 7
}

impl<'a> Func<'a> {
    fn new(ctx: &'a Ctx<'a>, f: &'a IrFunction<'a>) -> Self {
        Func {
            ctx, f,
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
            cold: HashSet::new(),
            literal_vars: HashMap::new(),
        }
    }

    /// Emit `%vN = <text>` and return `%vN`.
    fn ins(&mut self, text: &str) -> String {
        let v = format!("%v{}", self.next);
        self.next += 1;
        let _ = writeln!(self.out, "  {v} = {text}");
        v
    }

    fn stmt(&mut self, text: &str) {
        let _ = writeln!(self.out, "  {text}");
    }

    fn reg(&self, token: &str) -> Result<String, CompileError> {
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

    fn lower(mut self, body: &[&'a str], out: &mut String) -> Result<(), CompileError> {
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
        let toks: Vec<Vec<&str>> = body.iter().map(|l| l.split_whitespace().collect()).collect();
        for t in &toks {
            if t.len() >= 3 && t[0] == "store" && !self.ctx.globals.contains_key(t[1]) && !self.vars.contains(t[1]) {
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
                if let Some((_, prefix)) = self.ctx.strings.get(literal[2]) {
                    self.literal_vars.insert(store[1], *prefix);
                }
            }
        }
        if self.ctx.preempt && !self.ctx.quarantine {
            let ctx = self.ctx;
            let vars = &self.vars;
            self.counted = counted_loops(
                &toks,
                |n| ctx.steady_call(n) && !vars.contains(n),
                |v| vars.contains(v),
            );
            for header in self.counted.keys() {
                let _ = writeln!(self.allocas, "  %\"n.{header}\" = alloca i64, align 8");
            }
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
            "define {{LINKAGE}} {} {}({}) #0 align 64 {{\nentry:\n{}{}}}\n",
            ret_type(self.f.retkind), sym(name), params.join(", "), self.allocas, self.out
        );
        Ok(())
    }

    fn lines(&mut self, toks: &[Vec<&'a str>], body: &[&'a str], range: std::ops::Range<usize>) -> Result<(), CompileError> {
        for i in range {
            let t = &toks[i];
            if t.is_empty() || t[0].starts_with([';', '#']) || t[0] == "loc" {
                continue;
            }
            if self.terminated && t[0] != "label" {
                continue;
            }
            if t[0] == "label" && self.copy.is_none() && self.counted.contains_key(t[1]) {
                self.outer_loop(t[1], toks, body)?;
            }
            // the outer loop has made this test already
            if t[0] == "brif" && self.counted.values().any(|c| c.test == i) {
                let to = self.block(t[2]);
                self.stmt(&format!("br label %{to}"));
                self.terminated = true;
                continue;
            }
            self.line = i;
            self.inst(t, body[i])?;
        }
        Ok(())
    }

    /// The block a jump to `label` goes to.
    fn block(&self, label: &str) -> String {
        let first = match &self.copy {
            Some(c) if c.labels.contains(label) => c.kind,
            _ if self.counted.contains_key(label) => "O",
            _ => "L",
        };
        format!("\"{first}.{label}\"")
    }

    /// The outer loop around a counted loop: poll, then run a batch up to
    /// min(counter + BATCH, bound), in the unchecked copy when nothing in the
    /// batch can overflow.
    fn outer_loop(&mut self, header: &'a str, toks: &[Vec<&'a str>], body: &[&'a str]) -> Result<(), CompileError> {
        let c = &self.counted[header];
        let (iv, exit, bound, range) = (c.iv, c.exit, c.bound, c.lines.clone());
        if !self.terminated {
            self.stmt(&format!("br label %\"O.{header}\""));
        }
        let _ = writeln!(self.out, "\"O.{header}\":");
        self.stmt("call void @pith.safepoint()");
        let i = self.ins(&format!("load i64, ptr %\"x.{iv}\", align 8"));
        let n = match bound {
            Ok(v) => self.ins(&format!("load i64, ptr %\"x.{v}\", align 8")),
            Err(k) => k.to_string(),
        };
        let far = self.ins(&format!("call i64 @llvm.sadd.sat.i64(i64 {i}, i64 {BATCH})"));
        let stop = self.ins(&format!("call i64 @llvm.smin.i64(i64 {far}, i64 {n})"));
        self.stmt(&format!("store i64 {stop}, ptr %\"n.{header}\", align 8"));
        let go = self.ins(&format!("icmp slt i64 {i}, {n}"));
        self.terminated = true;

        let region = &toks[range.clone()];
        let vars = self.vars.clone();
        let mut sizes = Sizes::new(region, iv, &vars);
        let (covered, tests) = sizes.covered();
        let accesses = sizes.accesses();
        let apart = sizes.scan(&accesses);
        let escapes = || {
            let made: HashSet<&str> = sizes.defs.keys().copied().collect();
            let outside = toks[..range.start].iter().chain(&toks[range.end..]);
            outside.filter(|t| !t.is_empty()).any(|t| uses(t).iter().any(|r| made.contains(r)))
        };
        if covered.is_empty() && accesses.is_empty() || escapes() {
            self.stmt(&format!("br i1 {go}, label %\"L.{header}\", label %\"L.{exit}\""));
            return Ok(());
        }
        self.stmt(&format!("br i1 {go}, label %\"T.{header}\", label %\"L.{exit}\""));
        let _ = writeln!(self.out, "\"T.{header}\":");
        let mut worst = "0".to_string();
        for test in &tests {
            let v = self.size(test, &i, &stop);
            worst = self.ins(&format!("call i64 @llvm.umax.i64(i64 {worst}, i64 {v})"));
        }
        let mut fits = self.ins(&format!("icmp sge i64 {worst}, 0"));
        let mut inside: HashMap<usize, String> = HashMap::new();
        let mut data: BTreeMap<(&str, bool), String> = BTreeMap::new();
        if !accesses.is_empty() {
            // every access is in bounds when the first pass is and the last is.
            // the shortest list is found once, outside any loop around this one.
            let mut end = i64::MAX.to_string();
            for var in accesses.iter().map(|a| (a.var, a.bytes)).collect::<std::collections::BTreeSet<_>>() {
                let mine = || accesses.iter().filter(|a| (a.var, a.bytes) == var);
                let handle = self.ins(&format!("load i64, ptr %\"x.{}\", align 8", var.0));
                let (elements, mut len) = if var.1 {
                    let view = self.ins(&format!("call {{ptr, i64}} @pith.bytes_view(i64 {handle})"));
                    (self.ins(&format!("extractvalue {{ptr, i64}} {view}, 0")), self.ins(&format!("extractvalue {{ptr, i64}} {view}, 1")))
                } else {
                    let base = self.ins(&format!("call ptr @pith.list_base(i64 {handle})"));
                    let len = self.ins(&format!("call i64 @pith.list_len8(ptr {base})"));
                    let elements = self.ins(&format!("call ptr @pith.list_data(ptr {base})"));
                    if mine().any(|a| a.store) {
                        let plain = self.ins(&format!("call i1 @pith.list_plain(ptr {base})"));
                        (elements, self.ins(&format!("select i1 {plain}, i64 {len}, i64 0")))
                    } else {
                        (elements, len)
                    }
                };
                let last = mine().map(|a| a.offset).max().unwrap_or(0).max(0);
                if last != 0 {
                    len = self.ins(&format!("sub nsw i64 {len}, {last}"));
                }
                end = self.ins(&format!("call i64 @llvm.smin.i64(i64 {end}, i64 {len})"));
                data.insert(var, elements);
            }
            let first = accesses.iter().map(|a| -a.offset).max().unwrap_or(0).max(0);
            let above = self.ins(&format!("icmp sge i64 {i}, {first}"));
            let below = self.ins(&format!("icmp sle i64 {stop}, {end}"));
            let both = self.ins(&format!("and i1 {above}, {below}"));
            fits = self.ins(&format!("and i1 {fits}, {both}"));
            inside = accesses.iter().map(|a| (range.start + a.line, data[&(a.var, a.bytes)].clone())).collect();
        }
        let first = if apart.is_some() { "S" } else { "F" };
        self.stmt(&format!("br i1 {fits}, label %\"{first}.{header}\", label %\"L.{header}\", !prof !9"));

        let labels: HashSet<&'a str> = region.iter().filter(|t| t.first() == Some(&"label")).map(|t| t[1]).collect();
        let mut copies = vec![Copied { kind: "F", labels: labels.clone(), fits: covered, inside: inside.clone() }];
        if let Some(apart) = apart {
            // scan only a batch long enough to repay it, and give up on this
            // loop once a scan finds a value too large
            let _ = writeln!(self.allocas, "  %\"b.{header}\" = alloca i1, align 1");
            let _ = writeln!(self.allocas, "  store i1 true, ptr %\"b.{header}\", align 1");
            let _ = writeln!(self.out, "\"S.{header}\":");
            let try_it = self.ins(&format!("load i1, ptr %\"b.{header}\", align 1"));
            let passes = self.ins(&format!("sub i64 {stop}, {i}"));
            let long = self.ins(&format!("icmp sge i64 {passes}, {SCAN_PASSES}"));
            let mut go = self.ins(&format!("and i1 {try_it}, {long}"));
            for (read, stored) in apart {
                let (a, b) = (&data[&(read, false)], &data[&(stored, false)]);
                let differ = self.ins(&format!("icmp ne ptr {a}, {b}"));
                go = self.ins(&format!("and i1 {go}, {differ}"));
            }
            self.stmt(&format!("br i1 {go}, label %\"R.{header}\", label %\"F.{header}\""));
            let _ = writeln!(self.out, "\"R.{header}\":");
            let (covered, tests) = sizes.covered();
            let mut found: HashMap<(String, i64), String> = HashMap::new();
            let mut needed = std::collections::BTreeSet::new();
            tests.iter().for_each(|t| t.scans(&mut needed));
            for (var, offset) in needed {
                let at = self.ins(&format!("getelementptr i64, ptr {}, i64 {offset}", data[&(var, false)]));
                let v = self.ins(&format!("call i64 @pith.largest(ptr {at}, i64 {i}, i64 {stop})"));
                found.insert((var.to_string(), offset), v);
            }
            self.scanned = found;
            let mut worst = "0".to_string();
            for test in &tests {
                let v = self.size(test, &i, &stop);
                worst = self.ins(&format!("call i64 @llvm.umax.i64(i64 {worst}, i64 {v})"));
            }
            let small = self.ins(&format!("icmp sge i64 {worst}, 0"));
            self.stmt(&format!("store i1 {small}, ptr %\"b.{header}\", align 1"));
            self.stmt(&format!("br i1 {small}, label %\"V.{header}\", label %\"F.{header}\", !prof !9"));
            copies.push(Copied { kind: "V", labels, fits: covered, inside });
        }
        for copy in copies {
            let saved = (self.regs.clone(), self.literals.clone(), self.floats.clone());
            self.copy = Some(copy);
            self.terminated = true;
            self.lines(toks, body, range.clone())?;
            self.copy = None;
            (self.regs, self.literals, self.floats) = saved;
        }
        self.terminated = true;
        Ok(())
    }

    /// Emit a size recipe, saturating at the top of the unsigned range.
    fn size(&mut self, size: &Size, counter: &str, stop: &str) -> String {
        let abs = |f: &mut Self, v: &str| f.ins(&format!("call i64 @llvm.abs.i64(i64 {v}, i1 false)"));
        match size {
            Size::Const(k) => (*k as i64).to_string(),
            Size::Now(v) => {
                let v = self.ins(&format!("load i64, ptr %\"x.{v}\", align 8"));
                abs(self, &v)
            }
            Size::Scan(var, offset) => self.scanned[&(var.clone(), *offset)].clone(),
            Size::Counter => {
                let (a, b) = (abs(self, counter), abs(self, stop));
                self.ins(&format!("call i64 @llvm.umax.i64(i64 {a}, i64 {b})"))
            }
            Size::Add(a, b) => {
                let (a, b) = (self.size(a, counter, stop), self.size(b, counter, stop));
                self.ins(&format!("call i64 @llvm.uadd.sat.i64(i64 {a}, i64 {b})"))
            }
            Size::Max(a, b) => {
                let (a, b) = (self.size(a, counter, stop), self.size(b, counter, stop));
                self.ins(&format!("call i64 @llvm.umax.i64(i64 {a}, i64 {b})"))
            }
            Size::Mul(a, b) => {
                let (a, b) = (self.size(a, counter, stop), self.size(b, counter, stop));
                let pair = self.ins(&format!("call {{i64, i1}} @llvm.umul.with.overflow.i64(i64 {a}, i64 {b})"));
                let v = self.ins(&format!("extractvalue {{i64, i1}} {pair}, 0"));
                let over = self.ins(&format!("extractvalue {{i64, i1}} {pair}, 1"));
                self.ins(&format!("select i1 {over}, i64 -1, i64 {v}"))
            }
        }
    }

    fn main_prologue(&mut self, toks: &[Vec<&str>]) {
        self.stmt("call void @pith_runtime_start()");
        for (g, s) in &self.ctx.str_globals {
            if let (true, Some((lit, _))) = (self.ctx.globals.contains_key(g), self.ctx.strings.get(s)) {
                let addr = literal_addr(lit);
                self.stmt(&format!("store i64 {addr}, ptr @\"g.{g}\", align 8"));
            }
        }
        let called: HashSet<&str> = toks.iter().filter(|t| t.first() == Some(&"call")).filter_map(|t| t.get(2).copied()).collect();
        for init in &self.ctx.entry_inits {
            if !called.contains(init.as_str()) && self.ctx.funcs[init.as_str()].0 == 0 {
                self.stmt(&format!("call i64 {}()", sym(init)));
            }
        }
    }

    fn safepoint(&mut self, targets: &[&str]) {
        if self.ctx.preempt && targets.iter().any(|t| self.seen_labels.contains(*t)) {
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
        // for measuring what the checks cost; never for real builds
        if self.ctx.unchecked {
            let v = self.ins(&format!("{} i64 {a}, {b}", &intrinsic[1..]));
            return self.set(t[1], v);
        }
        let pair = self.ins(&format!("call {{i64, i1}} @llvm.{intrinsic}.with.overflow.i64(i64 {a}, i64 {b})"));
        let value = self.ins(&format!("extractvalue {{i64, i1}} {pair}, 0"));
        let over = self.ins(&format!("extractvalue {{i64, i1}} {pair}, 1"));
        let n = self.next;
        self.next += 1;
        let _ = write!(
            self.out,
            "  br i1 {over}, label %of{n}, label %ok{n}, !prof !0\nof{n}:\n  call void {TRAP}\n  unreachable\nok{n}:\n"
        );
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
                let v = self.ctx.strings.get(t[2]).cloned();
                let addr = v.as_ref().map_or("0".to_string(), |(s, _)| literal_addr(s));
                self.set(t[1], addr)?;
                if let (Some((_, prefix)), Ok(r)) = (v, t[1].parse()) {
                    self.literals.insert(r, prefix);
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
                Ok(())
            }
            "load" => {
                if !self.vars.contains(t[2]) && !self.ctx.globals.contains_key(t[2]) {
                    if self.ctx.structs.contains(t[2]) {
                        return self.set(t[1], "0".into());
                    }
                    return err(format!("unknown load source {} in {}", t[2], self.f.name));
                }
                let from = self.place(t[2]);
                if self.float_vars.contains(t[2]) {
                    let v = self.ins(&format!("load double, ptr {from}, align 8"));
                    return self.set_double(t[1], &v);
                }
                let v = self.ins(&format!("load i64, ptr {from}, align 8{}", self.tag(t[2])));
                if t[2] == "__closure" && self.vouched.contains("%a0") {
                    self.vouched.insert(v.clone());
                }
                self.set(t[1], v)?;
                if let (Some(&prefix), Ok(r)) = (self.literal_vars.get(t[2]), t[1].parse()) {
                    self.literals.insert(r, prefix);
                }
                Ok(())
            }
            "optflag" => {
                let o = self.reg(t[2])?;
                let c = self.ins(&format!("icmp ne i64 {o}, 0"));
                self.set_bool(t[1], &c)
            }
            "optval" => {
                let o = self.reg(t[2])?;
                if self.ctx.quarantine {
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
            "funcref" => self.set(t[1], format!("ptrtoint (ptr {} to i64)", sym(t[2]))),
            "closure_ref" => {
                let v = self.ins(&format!("call i64 @pith_closure_new(i64 ptrtoint (ptr {} to i64))", sym(t[2])));
                self.set(t[1], v)
            }
            "closure_stack" => {
                let slot = self.slot(CLOSURE_SIZE as i64);
                for (ty, value, off) in [
                    ("i32", (CLOSURE_MAGIC as i32).to_string(), CLOSURE_MAGIC_OFFSET),
                    ("ptr", sym(t[2]), CLOSURE_FUNC_PTR_OFFSET),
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
            "tuple_stack" => {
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
            "ret" => {
                let v = if self.f.name == "main" && self.f.retkind != "int" { "0".into() } else { self.reg(t[1])? };
                self.stmt(&format!("ret i64 {v}"));
                self.terminated = true;
                Ok(())
            }
            "ret2" => {
                let flag = self.reg(t[1])?;
                let ty = ret_type(self.f.retkind);
                let (value, vty) = if ty == "{i64, double}" { (self.double(t[2])?, "double") } else { (self.reg(t[2])?, "i64") };
                let a = self.ins(&format!("insertvalue {ty} undef, i64 {flag}, 0"));
                let b = self.ins(&format!("insertvalue {ty} {a}, {vty} {value}, 1"));
                self.stmt(&format!("ret {ty} {b}"));
                self.terminated = true;
                Ok(())
            }
            "brif" => {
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
            "jmp" if self.counted.contains_key(t[1]) && (self.copy.is_some() || self.seen_labels.contains(t[1])) => {
                let i = self.ins(&format!("load i64, ptr %\"x.{}\", align 8", self.counted[t[1]].iv));
                let n = self.ins(&format!("load i64, ptr %\"n.{}\", align 8", t[1]));
                let c = self.ins(&format!("icmp slt i64 {i}, {n}"));
                let first = self.copy.as_ref().map_or("L", |c| c.kind);
                self.stmt(&format!("br i1 {c}, label %\"{first}.{0}\", label %\"O.{0}\", !prof !24", t[1]));
                self.terminated = true;
                Ok(())
            }
            "jmp" => {
                self.safepoint(&t[1..2]);
                let to = self.block(t[1]);
                self.stmt(&format!("br label %{to}"));
                self.terminated = true;
                Ok(())
            }
            "label" => {
                let first = self.copy.as_ref().map_or("L", |c| c.kind);
                if !self.terminated {
                    self.stmt(&format!("br label %\"{first}.{}\"", t[1]));
                }
                let _ = writeln!(self.out, "\"{first}.{}\":", t[1]);
                if self.copy.is_none() {
                    self.seen_labels.insert(t[1].to_string());
                }
                self.terminated = false;
                Ok(())
            }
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

    fn place(&self, name: &str) -> String {
        if self.vars.contains(name) { format!("%\"x.{name}\"") } else { format!("@\"g.{name}\"") }
    }

    /// Marks an access to a global as one that no header shares.
    fn tag(&self, name: &str) -> &'static str {
        if self.vars.contains(name) { "" } else { ", !tbaa !25" }
    }

    /// The address of a struct's field, tested first in a quarantine build.
    fn field_at(&mut self, base: &str, offset: i64) -> String {
        if self.ctx.quarantine {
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

    fn alloc_struct(&mut self, dst: &str, args: &[String]) -> Result<(), CompileError> {
        let v = self.ins(&format!("call i64 @pith_struct_alloc(i64 {})", args.len()));
        if !args.is_empty() {
            self.vouched.insert(v.clone());
        }
        for (i, a) in args.iter().enumerate() {
            let at = self.at(&v, i as i64 * 8);
            self.stmt(&format!("store i64 {a}, ptr {at}, align 8, !tbaa !3"));
        }
        self.set(dst, v)
    }

    fn join(&mut self, t: &[&str], f: &str, max: usize, base: Option<String>) -> Result<(), CompileError> {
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
            let v = self.ins(&format!("call i64 @{f}({})", words(&args)));
            if let Some(old) = carried {
                self.stmt(&format!("call void @pith_cstring_release(i64 {old})"));
            }
            acc = Some(v);
        }
        self.set(t[1], acc.unwrap_or_else(|| "0".into()))
    }

    fn call_closure(&mut self, dst: &str, closure: &str, args: &[String]) -> Result<(), CompileError> {
        let known = self.vouched.contains(closure);
        let f = if self.ctx.quarantine {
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
        let (pair, ty) = if t[3] == "pith_list_get_opt_pair" && n == 2 && !self.ctx.quarantine {
            (self.ins(&format!("call {{i64, i64}} @pith.list_get_opt({})", words(&args))), "{i64, i64}")
        } else if let Some((_, retkind)) = self.ctx.funcs.get(t[3]) {
            let ty = ret_type(retkind);
            let keeps = self.ctx.keeps(t[3]);
            (self.ins(&format!("call {ty} {}({}){keeps}", sym(t[3]), words(&args))), ty)
        } else if let Some(decl) = runtime_decl(t[3]) {
            let args = self.runtime_args(decl, &args)?;
            let keeps = self.ctx.keeps(t[3]);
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
        if self.ctx.structs.contains(name) {
            return self.alloc_struct(dst, &args);
        }
        let shadowed = self.ctx.funcs.contains_key(name) || self.vars.contains(name) || self.ctx.globals.contains_key(name);
        if !shadowed {
            if let Some(v) = self.fast(t, name, &args)? {
                return self.finish(dst, v, retkind);
            }
        }
        if self.vars.contains(name) || (!self.ctx.funcs.contains_key(name) && self.ctx.globals.contains_key(name)) {
            let from = self.place(name);
            let c = self.ins(&format!("load i64, ptr {from}, align 8"));
            return self.call_closure(dst, &c, &args);
        }
        if let Some((arity, _)) = self.ctx.funcs.get(name) {
            if *arity != n {
                return err(format!("{name} takes {arity} arguments, not {n}"));
            }
            let keeps = self.ctx.keeps(name);
            let v = self.ins(&format!("call i64 {}({}){keeps}", sym(name), words(&args)));
            return self.set(dst, v);
        }
        let Some(decl) = runtime_decl(name) else {
            return err(format!("call to unknown function {name} in {}", self.f.name));
        };
        let ret = runtime_ret(decl);
        let list = self.runtime_args(decl, &args)?;
        let keeps = self.ctx.keeps(name);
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
        if self.ctx.quarantine {
            return Ok(None);
        }
        if let Some(data) = self.copy.as_ref().and_then(|c| c.inside.get(&self.line)).cloned() {
            if name.starts_with("bytes_get") {
                let e = self.ins(&format!("getelementptr inbounds i8, ptr {data}, i64 {}", args[1]));
                let v = self.ins(&format!("load i8, ptr {e}, align 1, !tbaa !2"));
                return Ok(Some(self.ins(&format!("zext i8 {v} to i64"))));
            }
            let e = self.ins(&format!("getelementptr inbounds i64, ptr {data}, i64 {}", args[1]));
            if args.len() == 2 {
                if t[3] == "float" {
                    let v = self.ins(&format!("load double, ptr {e}, align 8, !tbaa !2"));
                    return Ok(Some(self.ins(&format!("bitcast double {v} to i64"))));
                }
                return Ok(Some(self.ins(&format!("load i64, ptr {e}, align 8, !tbaa !2"))));
            }
            self.stmt(&format!("store i64 {}, ptr {e}, align 8, !tbaa !2", args[2]));
            return Ok(Some(if name.ends_with("_checked") { "1" } else { "0" }.into()));
        }
        let literal = |i: usize| t[5 + i].parse::<usize>().ok().and_then(|r| self.literals.get(&r).copied());
        let one = args.len() == 1;
        if one && args[0] == "0" && matches!(name, "pith_list_release_handle" | "pith_map_release_handle"
            | "pith_set_release_handle" | "pith_struct_release" | "pith_closure_release" | "pith_bytes_release"
            | "pith_cstring_release" | "pith_cstring_retain")
            || one && matches!(name, "pith_cstring_retain" | "pith_cstring_release") && literal(0).is_some()
        {
            return Ok(Some("0".into()));
        }
        // a null handle has nothing to release, and a variable without a value
        // yet holds null
        let guard = match name {
            "pith_list_release_handle" | "pith_map_release_handle" | "pith_set_release_handle" | "pith_bytes_release" => Some("release"),
            "pith_closure_release" | "pith_cstring_release" => Some("release_const"),
            _ => None,
        };
        if let (Some(guard), true, Some(decl)) = (guard, one, runtime_decl(name)) {
            self.stmt(&format!("call void @pith.{guard}(i64 {}, ptr @{})", args[0], decl.symbol));
            return Ok(Some("0".into()));
        }
        if name == "pith_cstring_eq" && args.len() == 2 {
            let hit = literal(1).map(|p| (0, 1, p)).or_else(|| literal(0).map(|p| (1, 0, p)));
            if let Some((s, l, p)) = hit {
                return Ok(Some(self.ins(&format!(
                    "call i64 @pith.str_eq_lit(i64 {}, i64 {}, i8 {}, i8 {})", args[s], args[l], p[0] as i8, p[1] as i8
                ))));
            }
        }
        let value = |f: &str| Some((format!("call i64 @pith.{f}({})", words(args)), true));
        let void = |f: &str| Some((format!("call void @pith.{f}({})", words(args)), false));
        let known = args.first().is_some_and(|a| self.vouched.contains(a));
        let vouched = |ty: &str, f: &str| Some((format!("call {ty} @pith.{f}({}, i1 {known})", words(args)), ty != "void"));
        let fit = |lo: i64, hi: i64| Some((format!("call i64 @pith.fit(i64 {}, i64 {lo}, i64 {})", args[0], hi.wrapping_sub(lo)), true));
        let hit = match (name, args.len()) {
            ("pith_list_get_value_strict", 2) => value("list_get_strict"),
            ("pith_list_get_value" | "pith_list_get_value_unchecked", 2) => value("list_get"),
            ("pith_list_len", 1) => value("list_len"),
            ("bytes_len", 1) => value("bytes_len"),
            ("pith_bytes_data_ptr", 1) => value("bytes_data"),
            ("bytes_get", 2) => value("bytes_get"),
            ("bytes_get_strict", 2) => value("bytes_get_strict"),
            ("bytes_read_word", 3) => value("bytes_read_word"),
            ("bytes_mask_eq16", 3) => value("bytes_mask_eq16"),
            ("bytes_mask_lt16", 3) => value("bytes_mask_lt16"),
            ("bytes_mask_any4_16", 6) => value("bytes_mask_any4_16"),
            ("byte_buffer_len" | "pith_byte_buffer_len", 1) => value("buffer_len"),
            ("byte_buffer_write_byte" | "pith_byte_buffer_write_byte", 2) => value("buffer_write_byte"),
            ("byte_buffer_write_word" | "pith_byte_buffer_write_word", 3) => value("buffer_write_word"),
            ("string_len" | "pith_cstring_len", 1) => value("str_len"),
            ("byte_at" | "pith_cstring_byte_at" | "pith_cstring_byte_at_strict", 2) => {
                let slow = if name == "pith_cstring_byte_at_strict" { name } else { "pith_cstring_byte_at" };
                Some((format!("call i64 @pith.str_byte({}, ptr @{slow})", words(args)), true))
            }
            ("pith_struct_retain", 1) => void("struct_retain"),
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
        Ok(match (name, args.len()) {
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
            ("pith_store_u64", 3) => {
                let at = self.ins(&format!("add i64 {}, {}", args[0], args[1]));
                let p = self.ins(&format!("inttoptr i64 {at} to ptr"));
                self.stmt(&format!("store i64 {}, ptr {p}, align 1, !tbaa !2", args[2]));
                Some("0".into())
            }
            (_, 3) if LIST_STORES.contains(&name) => {
                let checked = name.ends_with("_checked");
                let n = self.next;
                self.next += 1;
                let b = self.ins(&format!("call ptr @pith.list_base(i64 {})", args[0]));
                let d = self.ins(&format!("call ptr @pith.list_data(ptr {b})"));
                let ok = self.ins(&format!("call i1 @pith.list_settable(ptr {b}, i64 {})", args[1]));
                let _ = write!(self.out, "  br i1 {ok}, label %sf{n}, label %ss{n}, !prof !9\nsf{n}:\n");
                let e = self.ins(&format!("getelementptr inbounds i64, ptr {d}, i64 {}", args[1]));
                let _ = write!(self.out, "  store i64 {}, ptr {e}, align 8, !tbaa !2\n  br label %sd{n}\nss{n}:\n", args[2]);
                let keeps = self.ctx.keeps(name);
                if checked {
                    let _ = write!(
                        self.out,
                        "  %sr{n} = call preserve_allcc i64 @cold.{name}({}) cold{keeps}\n  br label %sd{n}\nsd{n}:\n  %sv{n} = phi i64 [1, %sf{n}], [%sr{n}, %ss{n}]\n",
                        words(args)
                    );
                    Some(format!("%sv{n}"))
                } else {
                    let _ = write!(self.out, "  call preserve_allcc void @cold.{name}({}) cold{keeps}\n  br label %sd{n}\nsd{n}:\n", words(args));
                    Some("0".into())
                }
            }
            _ => None,
        })
    }
}

/// Every operand of a line that could name a register.
fn uses<'a>(t: &[&'a str]) -> Vec<&'a str> {
    match t[0] {
        "iconst" | "fconst" | "strref" | "funcref" | "load" | "label" | "jmp" | "loc" | "param" => Vec::new(),
        "store" => vec![t[2]],
        "brif" | "ret" => vec![t[1]],
        "ret2" | "sstore" => t[1..].to_vec(),
        _ => t[2..].to_vec(),
    }
}

fn literal_addr(symbol: &str) -> String {
    format!("ptrtoint (ptr getelementptr inbounds (i8, ptr {symbol}, i64 {CSTRING_HEADER_SIZE}) to i64)")
}

fn words(args: &[String]) -> String {
    args.iter().map(|a| format!("i64 {a}")).collect::<Vec<_>>().join(", ")
}
