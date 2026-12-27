//! An experimental second backend: the Pith IR that `backend/cranelift` lowers
//! to Cranelift, lowered to LLVM IR text instead.
//!
//! Each IR line becomes a few LLVM instructions. Locals are entry-block
//! allocas, which LLVM promotes to registers, and the inline fast paths are
//! always-inlined functions in `prelude.ll`, so none of the loop passes in
//! the Cranelift backend have a twin here.

use pith_backend_shared::closure_opt::{build_closure_opt_ctx, optimize_closures};
use pith_backend_shared::dce::{
    collect_live_globals_and_strings, filter_tracer_reg_body, live_functions,
};
use pith_backend_shared::ir::{
    decode_string_literal, ir_functions, is_count_mark, parse_i64_operand, IrFunction,
};
use pith_backend_shared::ir_symbols::{is_thunk, CC_REGISTER_TRACERS, INIT_GLOBALS, INIT_GLOBALS_PREFIX};
use pith_backend_shared::loop_calls::KEEPING_CALLS;
use pith_backend_shared::options::{CompileOptions, TargetCpu};
use pith_backend_shared::runtime_table::{
    runtime_decl, runtime_function_keys, AbiType, RuntimeDecl,
};
use pith_backend_shared::CompileError;
use pith_runtime::abi::*;
use pith_runtime::backtrace::{pack_loc, unpack_loc};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;

mod forks;
mod handoff;
mod tools;
mod traces;
use forks::{forks, Fork, Way};
pub use handoff::{handoff, Handoff};
pub use tools::build;
pub use traces::Sources;

const PRELUDE: &str = include_str!("prelude.ll");
/// The trap an overflow raises, which the runtime's signal handler knows by its
/// bytes. It is inline assembly that may read memory, where `llvm.trap` claims
/// to read none: a program can catch the overflow and look at what was stored
/// before it.
#[cfg(target_arch = "aarch64")]
const TRAP: &str = "asm sideeffect \"udf #7\", \"~{memory}\"() cold noreturn nounwind nomerge";
#[cfg(not(target_arch = "aarch64"))]
const TRAP: &str = "asm sideeffect \"ud2\", \"~{memory}\"() cold noreturn nounwind nomerge";

/// Marks a call that can't change a list, bytes or string header.
const KEEPS_HEADERS: &str = ", !tbaa !21";
/// Marks one that can change a string's header, by freeing it, but no other.
const KEEPS_LISTS: &str = ", !tbaa !27";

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
    /// what stack traces call the functions and lines in the shards
    pub sources: Sources,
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
    /// whether vectors hold four words, so that most loops repay a scan
    wide: bool,
    entry_inits: Vec<String>,
    /// short functions with no loop that call nothing but these and inline
    /// runtime calls. a loop that calls one still counts as calling nothing.
    leaves: HashSet<&'a str>,
    /// functions that can't change some headers, and the mark that says which
    keepers: HashMap<&'a str, &'static str>,
    forwards: HashMap<&'a str, Forward<'a>>,
    sources: RefCell<Sources>,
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

fn llvm_type(ty: AbiType) -> &'static str {
    match ty {
        AbiType::I64 => "i64",
        AbiType::I32 => "i32",
        AbiType::F64 => "double",
    }
}

fn runtime_ret(decl: &RuntimeDecl) -> &'static str {
    match decl.returns {
        [] => "void",
        [one] => llvm_type(*one),
        _ => "{i64, i64}",
    }
}

/// The numbers of the runtime's layout that generated code is built on, by the
/// name `prelude.ll` and the Pith version of this backend know them under.
const LAYOUT: &[(&str, i64)] = &[
    ("ERR_DIV_ZERO", ERR_DIV_ZERO),
    ("ERR_DIV_OVERFLOW", ERR_DIV_OVERFLOW),
    ("LIST_HANDLE_ALIGN", LIST_HANDLE_ALIGN),
    ("LIST_MAGIC", LIST_MAGIC as i64),
    ("LIST_LEN", LIST_IMPL_VALUES8_LEN_OFFSET as i64),
    ("LIST_PTR", LIST_IMPL_VALUES8_PTR_OFFSET as i64),
    ("LIST_CAP", LIST_IMPL_VALUES8_CAP_OFFSET as i64),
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
    ("CSTRING_MAGIC", CSTRING_MAGIC as i64),
    ("STRING_HOOKS", SWITCH_CSTRING_HOOKS as i64),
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
    ("CSTRING_ALIGN", CSTRING_ALIGN as i64),
    ("CSTRING_HEADER_SIZE", CSTRING_HEADER_SIZE as i64),
    ("CONCAT_MANY_MAX", CONCAT_MANY_MAX as i64),
    ("APPEND_MANY_MAX", APPEND_MANY_MAX as i64),
    ("JOIN_INT_SHIFT", JOIN_INT_SHIFT as i64),
    ("CLOSURE_SIZE", CLOSURE_SIZE as i64),
    ("CLOSURE_REF_COUNT_OFFSET", CLOSURE_REF_COUNT_OFFSET as i64),
    ("CLOSURE_ENV_TAGS_OFFSET", CLOSURE_ENV_TAGS_OFFSET as i64),
    ("CLOSURE_CYCLE_FLAGS_OFFSET", CLOSURE_CYCLE_FLAGS_OFFSET as i64),
    ("CLOSURE_OVERFLOW_OFFSET", CLOSURE_OVERFLOW_OFFSET as i64),
    ("STRUCT_HEADER", STRUCT_HEADER as i64),
    ("STRUCT_STRONG_OFFSET", STRUCT_STRONG_OFFSET as i64),
    ("STRUCT_WEAK_OFFSET", STRUCT_WEAK_OFFSET as i64),
    ("STRUCT_DEAD_OFFSET", STRUCT_DEAD_OFFSET as i64),
    ("STRUCT_SIZE_OFFSET", STRUCT_SIZE_OFFSET as i64),
    ("STRUCT_DTOR_OFFSET", STRUCT_DTOR_OFFSET as i64),
];

fn prelude() -> String {
    let mut text = PRELUDE.replace("{TRAP}", TRAP);
    for (name, value) in LAYOUT {
        text = text.replace(&format!("{{{name}}}"), &value.to_string());
    }
    for name in LIST_STORES {
        let (ty, bind, value) = if name.ends_with("_checked") { ("i64", "%r = ", " %r") } else { ("void", "", "") };
        let _ = writeln!(
            text,
            "define internal preserve_allcc {ty} @cold.{name}(i64 %a, i64 %b, i64 %c) noinline cold nounwind nomerge \"frame-pointer\"=\"all\" {{\n  {bind}call {ty} @{name}(i64 %a, i64 %b, i64 %c)\n  ret {ty}{value}\n}}"
        );
    }
    text
}

fn wide_vectors() -> bool {
    #[cfg(target_arch = "x86_64")]
    return matches!(TargetCpu::from_env(), Ok(TargetCpu::Native)) && std::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    false
}

/// Lower IR text to LLVM modules: `shards` of them, or as many as the size asks
/// for when that is 0.
pub fn emit(ir_text: &str, shards: usize) -> Result<LlvmModule, CompileError> {
    emit_with(ir_text, shards, CompileOptions::from_env()?)
}

/// Whether the build wants the address sanitizer's checks. An error for a kind
/// of build only the other backend can make.
fn emits_for(options: &CompileOptions) -> Result<bool, CompileError> {
    let address = matches!(options.sanitize_hooks, Some((load, _)) if load.starts_with("__asan"));
    if options.sanitize_hooks.is_some() && !address || options.count_check.is_enabled() {
        return err("PITH_SANITIZE=thread and PITH_CHECK_COUNTS need the cranelift backend".into());
    }
    Ok(address)
}

fn emit_with(ir_text: &str, shards: usize, options: CompileOptions) -> Result<LlvmModule, CompileError> {
    let address = emits_for(&options)?;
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
        keeps: KEEPING_CALLS.iter().copied().flatten().copied().collect(),
        preempt: options.green_preempt,
        quarantine: options.quarantine,
        wide: wide_vectors(),
        entry_inits: Vec::new(),
        leaves: HashSet::new(),
        keepers: HashMap::new(),
        forwards: HashMap::new(),
        sources: RefCell::default(),
    };
    let mut order: Vec<&IrFunction> = Vec::new();
    for f in &functions {
        if live.as_ref().is_none_or(|s| s.contains(f.name)) && !ctx.funcs.contains_key(f.name) {
            ctx.funcs.insert(f.name, (f.params.len(), f.retkind));
            order.push(f);
        }
    }

    let Declarations { literals, files, described, structs, globals, str_globals } = declarations(&lines, live_globals.as_ref())?;
    (ctx.structs, ctx.globals, ctx.str_globals) = (structs, globals, str_globals);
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
            let _ = writeln!(runtime, "declare {} @{}({}) nounwind nomerge", runtime_ret(decl), decl.symbol, params.join(", "));
        }
    }

    // the closure pass only asks whether a name is declared, so any id will do
    let func_names: HashSet<&str> = ctx.funcs.keys().copied().collect();
    let global_names: HashSet<&str> = ctx.globals.keys().map(String::as_str).collect();
    let closures = build_closure_opt_ctx(&functions, &func_names, &global_names, &ctx.structs);

    ctx.forwards = order.iter().enumerate().filter_map(|(i, f)| Some((f.name, forward(f, i, &ctx)?))).collect();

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
    for mark in [KEEPS_LISTS, KEEPS_HEADERS] {
        let found = header_keepers(&order, &ctx, mark);
        ctx.keepers.extend(found.into_iter().map(|name| (name, mark)));
    }

    ctx.sources = RefCell::new(sources(&order, &files, &described));
    let mut bodies: Vec<String> = Vec::with_capacity(order.len());
    for (at, f) in order.iter().enumerate() {
        let filtered;
        let body: &[&str] = match &live {
            Some(set) if f.name.contains(CC_REGISTER_TRACERS) => {
                filtered = filter_tracer_reg_body(&f.body, set);
                &filtered
            }
            _ => &f.body,
        };
        let rewritten = optimize_closures(body, f.name, &f.params, &closures, &func_names, &global_names, &ctx.structs);
        let lines: Vec<&str>;
        let body = match &rewritten {
            Some(r) => {
                lines = r.iter().map(String::as_str).collect();
                &lines[..]
            }
            None => body,
        };
        let mut text = String::new();
        Func::new(&ctx, f, at).lower(body, &mut text)?;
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
                    let _ = writeln!(text, "declare hidden {} {}({params}) nounwind nomerge", ret_type(f.retkind), sym(f.name));
                }
            }
        }
        if code.contains(&traces::descriptor(0)) {
            let _ = writeln!(text, "@{} = external hidden constant i8", traces::descriptor(0));
        }
        text.push_str(&code);
        let here: Vec<usize> = members.iter().chain(copied.keys()).copied().collect();
        text.push_str(&ctx.sources.borrow().metadata(&here));
        // no tail calls: runaway recursion has to run out of stack, not loop, and
        // a stack trace names every caller
        text.push_str("attributes #0 = { nounwind nomerge null_pointer_is_valid \"frame-pointer\"=\"all\" \"probe-stack\"=\"inline-asm\" \"disable-tail-calls\"=\"true\" }\n");
        out.push(Shard { text, cheap: *cheap });
    }
    if address {
        // clang then checks every load and store in the code, inline paths included
        for shard in &mut out {
            shard.text = shard.text.replace("alwaysinline nounwind {", "alwaysinline nounwind sanitize_address {");
            shard.text = shard.text.replace("attributes #0 = {", "attributes #0 = { sanitize_address");
        }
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
    Ok(LlvmModule { shards: out, functions: order.len(), sources: ctx.sources.into_inner() })
}

/// What the lines outside functions declare.
#[derive(Default)]
struct Declarations<'a> {
    /// id and text
    literals: Vec<(String, String)>,
    files: HashMap<&'a str, String>,
    /// file id, line and name of each function, by symbol
    described: HashMap<&'a str, (&'a str, u32, String)>,
    structs: HashSet<String>,
    globals: BTreeMap<String, i64>,
    /// globals that start as a literal, and its id
    str_globals: Vec<(String, String)>,
}

fn declarations<'a>(lines: &[&'a str], live_globals: Option<&HashSet<String>>) -> Result<Declarations<'a>, CompileError> {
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

/// What stack traces call each function in `order`, and the files they are in.
fn sources(order: &[&IrFunction], files: &HashMap<&str, String>, described: &HashMap<&str, (&str, u32, String)>) -> Sources {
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

/// A function's variables. A call to one of these names is a call to the closure
/// it holds, whatever function has the same name.
fn locals<'f>(f: &'f IrFunction<'_>) -> HashSet<&'f str> {
    let stored = f.body.iter().filter_map(|line| line.trim_start().strip_prefix("store ")?.split_whitespace().next());
    f.params.iter().map(String::as_str).chain(stored).collect()
}

/// A function that only passes its arguments to a runtime call, so that a call
/// to it can be that runtime call.
#[derive(Clone, Copy)]
struct Forward<'a> {
    name: &'a str,
    /// the kind of the result
    kind: &'a str,
    /// the function's number and the line of its call, for stack traces
    number: usize,
    line: u32,
}

/// What a function forwards to, when that is all it does.
fn forward<'a>(f: &IrFunction<'a>, number: usize, ctx: &Ctx<'_>) -> Option<Forward<'a>> {
    let all: Vec<Vec<&str>> = f.body.iter().map(|l| l.split_whitespace().collect()).collect();
    let locs = all.iter().take_while(|t| t.first() != Some(&"call")).filter(|t| t.first() == Some(&"loc"));
    let line = locs.last().and_then(|t| t.get(1)?.parse().ok()).unwrap_or(0);
    let code: Vec<&Vec<&str>> = all.iter().filter(|t| !matches!(t.first(), None | Some(&("loc" | "param")))).collect();
    let n = f.params.len();
    let (loads, rest) = code.split_at_checked(n)?;
    let [call, ret, ..] = rest else { return None };
    let passes = loads.iter().zip(&f.params).all(|(t, p)| t[0] == "load" && t[2] == p);
    let is_call = call[0] == "call" && call[4].parse() == Ok(n) && call[5..].iter().eq(loads.iter().map(|t| &t[1]));
    let known = !ctx.funcs.contains_key(call.get(2)?) && !ctx.globals.contains_key(call[2]) && runtime_decl(call[2]).is_some();
    let forwards = passes && is_call && known && ret[0] == "ret" && ret[1] == call[1] && !f.params.iter().any(|p| p == call[2]);
    forwards.then(|| Forward { name: call[2], kind: call[3], number, line })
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

/// The functions `mark` is true of: all they call are runtime functions it is
/// true of, and each other.
fn header_keepers<'a>(order: &[&IrFunction<'a>], ctx: &Ctx<'_>, mark: &str) -> HashSet<&'a str> {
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
            if ctx.funcs.contains_key(callee) {
                own.push(callee);
                return true;
            }
            !ctx.globals.contains_key(callee) && (ctx.keeps_lists(callee) && (strings || callee != "pith_cstring_release"))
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
    /// Whether a call to `name` reaches the runtime, not a function or a closure
    /// of the program's own.
    fn is_builtin(&self, name: &str, vars: &HashSet<String>) -> bool {
        !self.funcs.contains_key(name) && !self.globals.contains_key(name) && !vars.contains(name)
    }

    /// The mark for a call to `name`, if it leaves headers alone.
    fn keeps(&self, name: &str) -> &'static str {
        match self.keepers.get(name) {
            Some(mark) => mark,
            None if self.keeps.contains(name) && !self.funcs.contains_key(name) => KEEPS_HEADERS,
            None => "",
        }
    }

    /// Whether a runtime call leaves the headers of every list and bytes alone.
    fn keeps_lists(&self, name: &str) -> bool {
        let frees = LIST_STORES.contains(&name) && !name.contains("scalar");
        name == "pith_cstring_release" || self.keeps.contains(name) || is_inline_call(name) && !frees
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
    /// the function's number in the sources, and the metadata number of the
    /// source line being lowered
    number: usize,
    place: usize,
    /// the calls, by index, that became the runtime call they forward to
    forwarded: HashMap<usize, Forward<'a>>,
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
    /// loops that poll once per batch, by header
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
    /// see `filled_structs`
    filled: HashMap<usize, usize>,
    /// the branches to run both ways of, by line
    forks: HashMap<usize, Fork<'a>>,
    /// labels on rare paths
    cold: HashSet<&'a str>,
    /// what to read the headers of ahead of the loop that starts at each line
    touches: HashMap<usize, Vec<&'a str>>,
    /// the variables with a view of their text or bytes kept next to them
    views: BTreeMap<&'a str, Kind>,
    /// that view, for a value loaded from such a variable
    viewed: HashMap<String, (Kind, String)>,
    /// the header of the counted loop each line tests for
    tests: HashMap<usize, &'a str>,
    /// the loops that have to know about the call on a line, by header label
    noted: HashMap<usize, Vec<&'a str>>,
    /// variables whose only value is a string literal, and its first two bytes
    literal_vars: HashMap<&'a str, [u8; 2]>,
}

/// Most passes between two polls. After a pass that calls something there is
/// always one.
const BATCH: usize = 512;
/// Fewest passes in a batch worth reading the elements for first.
const SCAN_PASSES: usize = 32;
/// A loop that can leave early makes checked passes until its counter reaches a
/// multiple of this, a power of two, and only then gets a batch.
const EARLY_PASSES: usize = 16;
/// Longest loop worth another copy, in IR lines.
const MAX_BATCHED_LINES: usize = 256;

/// A loop whose counter goes up by one on every pass, tested against a bound
/// that nothing in the loop changes.
#[derive(Clone)]
struct Counted<'a> {
    iv: &'a str,
    bound: Bound<'a>,
    /// whether the pass where the counter equals the bound runs too
    last: bool,
    /// the line of the test and the label it goes to while the loop lasts
    test: usize,
    stay: &'a str,
    /// where a failed test goes, for a loop that tests before each pass. a
    /// `None` tests after one, and always runs the first.
    exit: Option<&'a str>,
    /// registers that hold the next pass's counter
    steps: Vec<&'a str>,
    /// how far each line finds the counter from where the pass began it
    moved: Vec<Option<i64>>,
    /// whether a pass can leave by another way than the test
    early: bool,
    /// whether a pass can call something, and so has to note that it did
    calls: bool,
    /// whether a batch may run in a copy without checks: a loop that is short,
    /// and calls nothing that could change what the checks are about
    copied: bool,
    /// lines of the loop, header label to the last jump back
    lines: std::ops::Range<usize>,
}

#[derive(Clone, Copy)]
enum Bound<'a> {
    Var(&'a str),
    Const(&'a str),
    /// the length of what a variable holds, by the prelude function that reads
    /// it, plus a constant
    Len(Kind, &'a str, i64),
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

/// An element read or store at `counter + offset` in a list, bytes or string
/// variable the loop does not reassign.
struct Access<'a> {
    line: usize,
    var: &'a str,
    offset: i64,
    kind: Kind,
    store: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    List,
    Bytes,
    Text,
}

impl Kind {
    /// The prelude function that gives the elements' address and count.
    fn view(self) -> &'static str {
        if self == Kind::Bytes { "bytes_view" } else { "str_view" }
    }
}

/// What a runtime call reads the elements or the length of, in its first argument.
fn read_kind(name: &str) -> Option<Kind> {
    match name {
        "pith_bytes_data_ptr" | "bytes_read_word" | "bytes_mask_eq16" | "bytes_mask_lt16" | "bytes_mask_any4_16" => Some(Kind::Bytes),
        _ => element_call(name).map(|e| e.0).or(length_call(name)),
    }
}

/// What a runtime call reads or stores one element of.
fn element_call(name: &str) -> Option<(Kind, bool)> {
    match name {
        "pith_list_get_value_strict" | "pith_list_get_value" | "pith_list_get_value_unchecked"
        | "pith_list_get_opt_pair" => Some((Kind::List, false)),
        "bytes_get_strict" | "bytes_get" => Some((Kind::Bytes, false)),
        "byte_at" | "pith_cstring_byte_at" | "pith_cstring_byte_at_strict" => Some((Kind::Text, false)),
        _ => LIST_STORES.contains(&name).then_some((Kind::List, true)),
    }
}

/// The prelude function that inlines a length call, and what it measures.
fn length_call(name: &str) -> Option<Kind> {
    match name {
        "pith_list_len" => Some(Kind::List),
        "bytes_len" => Some(Kind::Bytes),
        "string_len" | "pith_cstring_len" => Some(Kind::Text),
        _ => None,
    }
}

/// A runtime call's name and arguments.
fn runtime_call<'t, 'a>(t: &'t [&'a str]) -> Option<(&'a str, &'t [&'a str])> {
    match t.first() {
        Some(&"call") => Some((t[2], &t[5..])),
        Some(&"rcall") => Some((t[3], &t[6..])),
        _ => None,
    }
}

/// Bounds the values in one counted loop. A value with no bound has none
/// (`None`), and an operation that needs it keeps its check.
struct Sizes<'t, 'a> {
    region: &'t [Vec<&'a str>],
    counted: &'t Counted<'a>,
    defs: Defs<'a>,
    /// this function's variables. another task may write a global mid-batch.
    vars: &'t HashSet<String>,
    ctx: &'t Ctx<'t>,
    busy: Vec<&'a str>,
    /// element reads whose size a scan can find: the list variable and offset
    scans: HashMap<&'a str, (&'a str, i64)>,
}

/// The line that writes each register; `None` for one written twice.
type Defs<'a> = HashMap<&'a str, Option<usize>>;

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

fn definitions<'a>(region: &[Vec<&'a str>]) -> Defs<'a> {
    let mut defs = HashMap::new();
    for (line, t) in region.iter().enumerate() {
        if t.len() > 1 && !matches!(t[0], "store" | "label" | "jmp" | "brif" | "loc" | "sstore" | "ret" | "ret2") {
            let pair = (t[0] == "rcall").then(|| t[2]);
            for r in std::iter::once(t[1]).chain(pair) {
                defs.entry(r).and_modify(|d| *d = None).or_insert(Some(line));
            }
        }
    }
    defs
}

impl<'t, 'a> Sizes<'t, 'a> {
    fn new(region: &'t [Vec<&'a str>], counted: &'t Counted<'a>, vars: &'t HashSet<String>, ctx: &'t Ctx<'t>) -> Self {
        Sizes { region, counted, defs: definitions(region), vars, ctx, busy: Vec::new(), scans: HashMap::new() }
    }

    fn join(a: Size, b: Size, how: fn(Box<Size>, Box<Size>) -> Size) -> Size {
        how(Box::new(a), Box::new(b))
    }

    fn def(&self, r: &str) -> Option<&'t Vec<&'a str>> {
        self.region.get(self.defs.get(r).copied().flatten()?)
    }

    fn constant(&self, r: &str) -> Option<i64> {
        self.def(r).filter(|d| d[0] == "iconst").and_then(|d| d[2].parse().ok())
    }

    fn reg(&mut self, r: &str) -> Option<Size> {
        let t = self.def(r)?;
        match t[0] {
            "iconst" => Some(Size::Const(t[2].parse::<i64>().ok()?.unsigned_abs())),
            "load" => self.var(t[2]),
            "shl" => {
                let by = self.constant(t[3]).filter(|k| (0..63).contains(k))?;
                Some(Self::join(self.reg(t[2])?, Size::Const(1 << by), Size::Mul))
            }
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
            "call" if !self.ctx.is_builtin(t[2], self.vars) => None,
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

    /// `k` when the register holds counter + k at line `at` of the region, for
    /// the counter the pass began with.
    fn offset(&self, r: &str, at: usize) -> Option<i64> {
        let t = self.def(r)?;
        let k = match t[0] {
            "load" if t[2] == self.counted.iv => self.counted.moved[self.defs[r]?]?,
            "load" if self.vars.contains(t[2]) => {
                // a copy of the counter, made on every pass ahead of this read. a
                // store of the variable to itself is not one.
                let mut stores = self.stores(t[2]);
                let (line, store) = stores.next()?;
                let entry = self.region.iter().position(|t| t.first() == Some(&"label") && t[1] == self.counted.stay)?;
                let entry = if self.counted.exit.is_some() { entry } else { 0 };
                let straight = line > entry && !self.region[entry + 1..line].iter().any(|t| t.first() == Some(&"label"));
                if stores.next().is_some() || !straight || line >= at {
                    return None;
                }
                self.offset(store[2], line)?
            }
            "addc" | "add" | "addnsw" => self.offset(t[2], at)?.checked_add(self.constant(t[3])?)?,
            "subc" | "sub" => self.offset(t[2], at)?.checked_sub(self.constant(t[3])?)?,
            _ => return None,
        };
        (k.unsigned_abs() < 1 << 20).then_some(k)
    }

    /// The accesses one test per batch can cover.
    fn accesses(&self) -> Vec<Access<'a>> {
        let mut found = Vec::new();
        let mut releases = false;
        for (line, t) in self.region.iter().enumerate() {
            let Some((name, args)) = runtime_call(t) else { continue };
            let Some((kind, store)) = element_call(name).filter(|_| self.ctx.is_builtin(name, self.vars)) else { continue };
            let from = self.def(args[0]).filter(|d| d[0] == "load" && self.vars.contains(d[2]) && self.stores(d[2]).next().is_none());
            match from.and_then(|d| Some((d[2], self.offset(args[1], line)?))) {
                Some((var, offset)) => found.push(Access { line, var, offset, kind, store }),
                // a store that may release the old element could free a list this
                // loop only borrows, unless the test shows that it holds plain words
                None => releases |= store && !name.contains("scalar"),
            }
        }
        if releases { Vec::new() } else { found }
    }

    /// The checked operations with a bound, and the bounds.
    fn covered(&mut self) -> (HashSet<&'a str>, Vec<Size>) {
        let region = self.region;
        let steps = self.counted.steps.clone();
        let checked = region.iter().filter(|t| matches!(t.first(), Some(&("addc" | "subc" | "mulc"))) && !steps.contains(&t[1]));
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
            Some("call") => covers(line) || matches!(t[2], "min" | "max") || length_call(t[2]).is_some(),
            Some("rcall") => covers(line),
            Some("sstore" | "div" | "mod") => false,
            _ => true,
        });
        let region = self.region;
        let ints: Vec<&Access<'a>> =
            accesses.iter().filter(|a| a.kind == Kind::List && !a.store && region[a.line][3] != "float" && region[a.line][0] == "call").collect();
        let stores = || accesses.iter().filter(|a| a.store);
        let kept = |a: &Access<'a>| stores().filter(|s| s.var == a.var).all(|s| s.offset == a.offset && s.line > a.line);
        if !simple || ints.is_empty() || !ints.iter().all(|a| kept(a)) {
            return None;
        }
        let steps = &self.counted.steps;
        let checks = region.iter().filter(|t| matches!(t.first(), Some(&("addc" | "subc" | "mulc"))) && !steps.contains(&t[1])).count();
        if self.covered().0.len() == checks {
            return None;
        }
        self.scans = ints.iter().map(|a| (region[a.line][1], (a.var, a.offset))).collect();
        let (covered, tests) = self.covered();
        let mut needed = std::collections::BTreeSet::new();
        tests.iter().for_each(|t| t.scans(&mut needed));
        // two words at a time, only a straight loop from one list into another
        // makes up for reading the list twice
        let straight = region.iter().filter(|t| t.first() == Some(&"brif")).count() == 1;
        let worth = self.ctx.wide || needed.len() == 1 && straight && stores().next().is_some();
        if covered.len() != checks || !worth {
            self.scans.clear();
            return None;
        }
        Some(ints.iter().flat_map(|a| stores().filter(|s| s.var != a.var).map(|s| (a.var, s.var))).collect())
    }

    fn var(&mut self, v: &'a str) -> Option<Size> {
        if v == self.counted.iv {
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

/// Where the jumps of a function go.
struct Jumps<'a> {
    /// first and last line that jumps to each label
    from: HashMap<&'a str, (usize, usize)>,
    /// each loop: the header's line and the line of the last jump back
    back: BTreeMap<usize, usize>,
}

impl<'a> Jumps<'a> {
    fn new(toks: &[Vec<&'a str>]) -> Self {
        let mut label = HashMap::new();
        for (i, t) in toks.iter().enumerate().filter(|(_, t)| t.first() == Some(&"label")) {
            label.insert(t[1], i);
        }
        let mut from: HashMap<&str, (usize, usize)> = HashMap::new();
        let mut back = BTreeMap::new();
        for (i, t) in toks.iter().enumerate() {
            for target in targets(t) {
                from.entry(target).and_modify(|f| f.1 = i).or_insert((i, i));
                if let Some(&start) = label.get(target).filter(|&&start| start < i) {
                    back.insert(start, i);
                }
            }
        }
        Jumps { from, back }
    }
}

/// The labels a line can jump to.
fn targets<'t, 'a>(t: &'t [&'a str]) -> &'t [&'a str] {
    match t.first() {
        Some(&"jmp") => &t[1..2],
        Some(&"brif") => &t[2..4],
        _ => &[],
    }
}

/// Follow a loop body from line `from` to the jumps back to its header. Gives
/// how far each line finds `iv` from where the pass began it and the registers
/// that step it, or `None` when some pass does not step it by exactly one. The
/// flag tells whether any jump back was reached.
fn follow<'a>(region: &[Vec<&'a str>], defs: &Defs<'a>, iv: &str, from: usize) -> Option<(Vec<Option<i64>>, Vec<&'a str>, bool)> {
    const UNKNOWN: i64 = -1;
    let mut moved = vec![None; region.len()];
    let mut steps = Vec::new();
    let mut at: HashMap<&str, i64> = HashMap::new();
    let (mut now, mut loops) = (None, false);
    for (line, t) in region.iter().enumerate().skip(from) {
        let Some(&op) = t.first() else { continue };
        if op == "label" {
            now = match (now, at.get(t[1]).copied()) {
                (Some(a), Some(b)) if a != b => Some(UNKNOWN),
                (a, b) => a.or(b),
            };
        }
        if line == from {
            now = Some(0);
        }
        moved[line] = now.filter(|&k| k != UNKNOWN);
        let Some(k) = now else { continue };
        for target in targets(t) {
            if *target == region[0][1] {
                if op != "jmp" || k != 1 {
                    return None;
                }
                loops = true;
            }
            at.entry(target).and_modify(|b| if *b != k { *b = UNKNOWN }).or_insert(k);
        }
        if matches!(op, "jmp" | "brif" | "ret" | "ret2") {
            now = None;
        }
        if op == "store" && t[1] == iv {
            let find = |r: &str| defs.get(r).copied().flatten();
            let step = &region[find(t[2])?];
            let own = |r: &str| find(r).is_some_and(|l| region[l][0] == "load" && region[l][2] == iv && moved[l] == Some(0));
            let one = |r: &str| find(r).is_some_and(|l| region[l][0] == "iconst" && region[l][2] == "1");
            let adds = matches!(step[0], "add" | "addc" | "addnsw");
            if k != 0 || !adds || !(own(step[2]) && one(step[3]) || one(step[2]) && own(step[3])) {
                return None;
            }
            steps.push(step[1]);
            now = Some(1);
        }
    }
    Some((moved, steps, loops))
}

/// The line of a loop's first test: past loads and compares only, through jumps
/// that are always taken, as in `while true: if i >= n: break`.
fn first_test(region: &[Vec<&str>], defs: &Defs<'_>, builtin: &impl Fn(&str) -> bool) -> Option<usize> {
    let label = |name: &str| region.iter().position(|t| t.first() == Some(&"label") && t[1] == name);
    let mut line = 1;
    while line < region.len() {
        let t = &region[line];
        line = match t.first().copied() {
            None | Some("loc" | "load" | "iconst" | "label" | "lt" | "gt" | "lte" | "gte" | "subc" | "sub") => line + 1,
            Some("call") if length_call(t[2]).is_some() && builtin(t[2]) => line + 1,
            Some("jmp") => label(t[1]).filter(|&to| to > line)?,
            Some("brif") => {
                let always = defs.get(t[1]).copied().flatten().is_some_and(|d| region[d][0] == "iconst" && region[d][2] != "0");
                if !always {
                    return Some(line);
                }
                label(t[2]).filter(|&to| to > line)?
            }
            _ => return None,
        };
    }
    None
}

/// Whether a line calls something that is not a few inline instructions.
fn calls_out(t: &[&str], ctx: &Ctx<'_>, vars: &HashSet<String>) -> bool {
    match t.first().copied() {
        Some("call") => !ctx.steady_call(t[2]) || vars.contains(t[2]),
        Some("rcall") => t[3] != "pith_list_get_opt_pair" || !ctx.is_builtin(t[3], vars),
        Some("calli" | "callc" | "concat" | "concatn" | "appendn" | "salloc" | "closure_ref") => true,
        _ => false,
    }
}

/// Whether a pass can get from the start of a loop back to it without a call
/// or an inner loop on the way.
fn quiet_pass(region: &[Vec<&str>], inner: &[std::ops::Range<usize>], ctx: &Ctx<'_>, vars: &HashSet<String>) -> bool {
    let mut reached = HashSet::from([region[0][1]]);
    let mut quiet = false;
    for (i, t) in region.iter().enumerate().filter(|(_, t)| !t.is_empty()) {
        if inner.iter().any(|l| l.contains(&i)) {
            quiet = false;
            continue;
        }
        match t[0] {
            "label" => quiet |= reached.contains(t[1]),
            "jmp" | "brif" if quiet => {
                let to = if t[0] == "jmp" { &t[1..2] } else { &t[2..4] };
                if i > 0 && to.contains(&region[0][1]) {
                    return true;
                }
                reached.extend(to);
                quiet = false;
            }
            "ret" | "ret2" => quiet = false,
            _ => quiet &= !calls_out(t, ctx, vars),
        }
    }
    false
}

/// The counted loops that can run a batch of passes unpolled, by header label:
/// the innermost ones, and those with calls. A loop is the run of lines from
/// a label to the last jump back to it.
fn counted_loops<'a>(toks: &[Vec<&'a str>], jumps: &Jumps<'a>, ctx: &Ctx<'_>, vars: &HashSet<String>) -> HashMap<&'a str, Counted<'a>> {
    let mut used: HashMap<&str, (usize, usize)> = HashMap::new();
    for (i, t) in toks.iter().enumerate().filter(|(_, t)| !t.is_empty()) {
        for r in uses(t) {
            used.entry(r).and_modify(|u| u.1 = i).or_insert((i, i));
        }
    }
    let within = |span: Option<&(usize, usize)>, start: usize, end: usize| span.is_none_or(|s| s.0 >= start && s.1 <= end);
    let mut found = HashMap::new();
    for (&start, &end) in &jumps.back {
        let region = &toks[start..=end];
        let calls = region.iter().any(|t| calls_out(t, ctx, vars));
        // next to an inner loop a poll costs nothing, unless a pass can go by it
        let inner: Vec<_> = jumps.back.range(start + 1..=end).map(|(&from, &to)| from - start..to - start + 1).collect();
        let worth = if calls { quiet_pass(region, &inner, ctx, vars) } else { inner.is_empty() };
        if !worth {
            continue;
        }
        // one way in, and nothing computed in the loop used after it
        let closed = region[1..].iter().filter(|t| t.first() == Some(&"label")).all(|t| within(jumps.from.get(t[1]), start, end));
        let defs = definitions(region);
        if !closed || !defs.keys().all(|r| within(used.get(r), start, end)) {
            continue;
        }
        let bound_moves = |c: &Counted<'_>| calls && matches!(c.bound, Bound::Len(Kind::List, ..));
        let steps_inside = |c: &Counted<'_>| inner.iter().any(|l| region[l.clone()].iter().any(|t| t.first() == Some(&"store") && t[1] == c.iv));
        if let Some(mut c) = counted(region, &defs, ctx, vars).filter(|c| !bound_moves(c) && !steps_inside(c)) {
            c.calls = calls;
            c.copied = !calls && region.len() <= MAX_BATCHED_LINES;
            c.early &= c.copied;
            c.test += start;
            c.lines = start..end + 1;
            found.insert(toks[start][1], c);
        }
    }
    found
}

fn counted<'a>(region: &[Vec<&'a str>], defs: &Defs<'a>, ctx: &Ctx<'_>, vars: &HashSet<String>) -> Option<Counted<'a>> {
    let builtin = |name: &str| ctx.is_builtin(name, vars);
    let def = |r: &str| Some(&region[defs.get(r).copied().flatten()?]);
    let label = |name: &str| region.iter().position(|t| t.first() == Some(&"label") && t[1] == name);
    let fixed = |v: &str| vars.contains(v) && !region.iter().any(|t| t.first() == Some(&"store") && t[1] == v);
    // a store that releases an element could free the list being measured
    let frees = || region.iter().any(|t| t.first() == Some(&"call") && LIST_STORES.contains(&t[2]) && !t[2].contains("scalar"));
    let length = |r: &str, more: i64| {
        let t = def(r).filter(|t| t[0] == "call" && builtin(t[2]) && !frees())?;
        let kind = length_call(t[2])?;
        let of = def(t[5]).filter(|d| d[0] == "load" && fixed(d[2]))?;
        Some(Bound::Len(kind, of[2], more))
    };
    let bound = |r: &str| {
        let t = def(r)?;
        match t[0] {
            "load" if fixed(t[2]) => Some(Bound::Var(t[2])),
            "iconst" => Some(Bound::Const(t[2])),
            "call" => length(r, 0),
            // a length is never negative, so taking a little off can't overflow
            "subc" | "sub" => {
                let less = def(t[3]).filter(|d| d[0] == "iconst")?[2].parse::<i64>().ok()?;
                length(t[2], -less).filter(|_| (0..1 << 20).contains(&less))
            }
            _ => None,
        }
    };
    let counter = |r: &str| def(r).filter(|t| t[0] == "load" && vars.contains(t[2]) && !fixed(t[2])).map(|t| t[2]);
    // a compare as (counter, operator, bound)
    let compare = |r: &str| {
        let t = def(r)?;
        let turned = match t[0] { "lt" => "gt", "gt" => "lt", "lte" => "gte", "gte" => "lte", _ => return None };
        match (counter(t[2]), bound(t[3])) {
            (Some(iv), Some(n)) => Some((iv, t[0], n)),
            _ => Some((counter(t[3])?, turned, bound(t[2])?)),
        }
    };
    let leaves = |to: &str, iv: &str| label(to).is_none_or(|l| follow(region, defs, iv, l).is_some_and(|f| !f.2));
    let build = |test: usize, iv, bound, last, stay, exit| {
        let from = if exit { label(stay)? } else { 0 };
        let (mut moved, steps, loops) = follow(region, defs, iv, from)?;
        // the lines up to the test run before any step
        moved[..from].fill(Some(0));
        let out = targets(&region[test]).iter().copied().find(|to| *to != stay)?;
        let exit = exit.then_some(out);
        let early = region.iter().enumerate().any(|(i, t)| {
            i != test && (t.first() == Some(&"ret") || targets(t).iter().any(|to| label(to).is_none()))
        });
        (loops && leaves(out, iv)).then_some(Counted { iv, bound, last, test, stay, exit, steps, moved, early, calls: false, copied: false, lines: 0..0 })
    };
    let first = first_test(region, defs, &builtin).and_then(|test| {
        let t = &region[test];
        let (iv, op, n) = compare(t[1])?;
        // the exit skips whatever the header computes, so that can only be the bound
        let sums = region[..test].iter().filter(|t| matches!(t.first(), Some(&("subc" | "sub")))).count();
        if sums > usize::from(matches!(n, Bound::Len(_, _, more) if more != 0)) {
            return None;
        }
        let (stay, last) = match op { "lt" => (t[2], false), "lte" => (t[2], true), "gte" => (t[3], false), _ => (t[3], true) };
        build(test, iv, n, last, stay, true)
    });
    first.or_else(|| {
        // `for i in a..=b` tests for the last pass just ahead of its one step
        let code: Vec<usize> = (0..region.len()).rev().filter(|&i| region[i].first().is_some_and(|o| *o != "loc")).take(6).collect();
        let &[_, store, _, _, step, test] = &code[..] else { return None };
        let (store, step, t) = (&region[store], &region[step], &region[test]);
        if store[0] != "store" || step[0] != "label" || t[0] != "brif" || t[2] != step[1] {
            return None;
        }
        let (iv, op, n) = compare(t[1])?;
        if op != "lt" || iv != store[1] { None } else { build(test, iv, n, false, t[2], false) }
    })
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
    fn new(ctx: &'a Ctx<'a>, f: &'a IrFunction<'a>, number: usize) -> Self {
        let mut sources = ctx.sources.borrow_mut();
        let line = unpack_loc(sources.functions[number].defined).1;
        Func {
            ctx, f, number,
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
        let mut toks: Vec<Vec<&str>> = body.iter().map(|l| l.split_whitespace().collect()).collect();
        let locals = locals(self.f);
        for (i, t) in toks.iter_mut().enumerate().filter(|(_, t)| t.first() == Some(&"call") && !locals.contains(t[2])) {
            if let Some(to) = self.ctx.forwards.get(t[2]).filter(|to| !locals.contains(to.name)) {
                (t[2], t[3]) = (to.name, to.kind);
                self.forwarded.insert(i, *to);
            }
        }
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
        self.filled = filled_structs(&toks);
        let jumps = Jumps::new(&toks);
        self.forks = forks(&toks, &jumps, &self.vars);
        if self.ctx.preempt && !self.ctx.quarantine {
            self.counted = counted_loops(&toks, &jumps, self.ctx, &self.vars);
            self.touches = self.touches(&toks, &jumps, &stores);
            self.tests = self.counted.iter().map(|(header, c)| (c.test, *header)).collect();
            let mut headers: Vec<(usize, &str)> = self.counted.iter().map(|(header, c)| (c.lines.start, *header)).collect();
            headers.sort_unstable();
            for (_, header) in headers {
                let _ = writeln!(self.allocas, "  %\"n.{header}\" = alloca i64, align 8");
                let c = &self.counted[header];
                if c.calls {
                    let _ = writeln!(self.allocas, "  %\"c.{header}\" = alloca i1, align 1");
                    for line in c.lines.clone().filter(|&l| calls_out(&toks[l], self.ctx, &self.vars)) {
                        self.noted.entry(line).or_default().push(header);
                    }
                }
            }
        }
        if !self.ctx.quarantine {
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
            ret_type(self.f.retkind), sym(name), params.join(", "), self.ctx.sources.borrow().scope(self.number), self.allocas, self.out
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
            let Some((name, args)) = runtime_call(t).filter(|(name, _)| self.ctx.is_builtin(name, &self.vars)) else { continue };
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
                    let builtin = self.ctx.is_builtin(name, &self.vars);
                    !self.vars.contains(name) && (!self.ctx.keeps(name).is_empty() || builtin && self.ctx.keeps_lists(name))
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

    fn lines(&mut self, toks: &[Vec<&'a str>], body: &[&'a str], range: std::ops::Range<usize>) -> Result<(), CompileError> {
        let mut next = range.start;
        for i in range {
            let t = &toks[i];
            if i < next {
                continue;
            }
            if let ["loc", line, ..] = t[..] {
                self.place = self.ctx.sources.borrow_mut().place(self.number, line.parse().unwrap_or(0), 0);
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
                self.place = self.ctx.sources.borrow_mut().place(to.number, to.line, place);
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
        let range = c.lines.clone();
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
        let mut stop = self.ins(&format!("call i64 @llvm.smin.i64(i64 {far}, i64 {n})"));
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
        let region = &toks[range.clone()];
        let (vars, ctx) = (self.vars.clone(), self.ctx);
        let mut sizes = Sizes::new(region, &c, &vars, ctx);
        let (mut covered, tests) = sizes.covered();
        let accesses = sizes.accesses();
        let short = matches!(c.bound, Bound::Const(k) if k.parse::<usize>().is_ok_and(|k| k < SCAN_PASSES));
        let apart = if short { None } else { sizes.scan(&accesses) };
        covered.extend(&c.steps);
        let first = if covered.is_empty() && accesses.is_empty() { "L" } else { "T" };
        self.stmt(&start(first));
        if first == "L" {
            return Ok(());
        }
        let _ = writeln!(self.out, "\"T.{header}\":");
        // every access is in bounds when the first pass is and the last is, so
        // the batch ends where the shortest list does. that is found on its own,
        // so it can move out of any loop around this one.
        let mut shortest: Option<String> = None;
        let mut inside: HashMap<usize, String> = HashMap::new();
        let mut data: BTreeMap<(&str, Kind), String> = BTreeMap::new();
        for (var, kind) in accesses.iter().map(|a| (a.var, a.kind)).collect::<std::collections::BTreeSet<_>>() {
            let mine = || accesses.iter().filter(|a| (a.var, a.kind) == (var, kind));
            let handle = self.load(var);
            let (elements, mut len) = match kind {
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
            let last = mine().map(|a| a.offset).max().unwrap_or(0).max(0);
            if last != 0 {
                len = self.ins(&format!("sub nsw i64 {len}, {last}"));
            }
            shortest = match shortest {
                Some(least) => Some(self.ins(&format!("call i64 @llvm.smin.i64(i64 {least}, i64 {len})"))),
                None => Some(len),
            };
            data.insert((var, kind), elements);
        }
        if let Some(least) = shortest {
            stop = self.ins(&format!("call i64 @llvm.smin.i64(i64 {stop}, i64 {least})"));
        }
        inside.extend(accesses.iter().map(|a| (range.start + a.line, data[&(a.var, a.kind)].clone())));
        let mut fits = self.ins(&format!("icmp slt i64 {i}, {stop}"));
        if let Some(first) = accesses.iter().map(|a| -a.offset).max() {
            let above = self.ins(&format!("icmp sge i64 {i}, {first}"));
            fits = self.ins(&format!("and i1 {fits}, {above}"));
        }
        let small = self.all_fit(&tests, &i, &stop);
        fits = self.ins(&format!("and i1 {fits}, {small}"));
        if !accesses.is_empty() {
            let whole = self.ins(&format!("load i64, ptr %\"n.{header}\", align 8"));
            let end = self.ins(&format!("select i1 {fits}, i64 {stop}, i64 {whole}"));
            self.stmt(&format!("store i64 {end}, ptr %\"n.{header}\", align 8"));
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
                let (a, b) = (&data[&(read, Kind::List)], &data[&(stored, Kind::List)]);
                let differ = self.ins(&format!("icmp ne ptr {a}, {b}"));
                go = self.ins(&format!("and i1 {go}, {differ}"));
            }
            self.stmt(&format!("br i1 {go}, label %\"R.{header}\", label %\"F.{header}\""));
            let _ = writeln!(self.out, "\"R.{header}\":");
            let (mut covered, tests) = sizes.covered();
            covered.extend(&c.steps);
            let mut found: HashMap<(String, i64), String> = HashMap::new();
            let mut needed = std::collections::BTreeSet::new();
            tests.iter().for_each(|t| t.scans(&mut needed));
            for (var, offset) in needed {
                let at = self.ins(&format!("getelementptr i64, ptr {}, i64 {offset}", data[&(var, Kind::List)]));
                let v = self.ins(&format!("call i64 @pith.largest(ptr {at}, i64 {i}, i64 {stop})"));
                found.insert((var.to_string(), offset), v);
            }
            self.scanned = found;
            let small = self.all_fit(&tests, &i, &stop);
            self.stmt(&format!("store i1 {small}, ptr %\"b.{header}\", align 1"));
            self.stmt(&format!("br i1 {small}, label %\"V.{header}\", label %\"F.{header}\", !prof !9"));
            copies.push(Copied { kind: "V", labels, fits: covered, inside });
        }
        let place = self.place;
        for copy in copies {
            self.place = place;
            let saved = (self.regs.clone(), self.literals.clone(), self.floats.clone());
            self.copy = Some(copy);
            self.terminated = true;
            self.lines(toks, body, range.clone())?;
            self.copy = None;
            (self.regs, self.literals, self.floats) = saved;
        }
        self.place = place;
        self.terminated = true;
        Ok(())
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
    fn all_fit(&mut self, tests: &[Size], counter: &str, stop: &str) -> String {
        let mut worst = "0".to_string();
        for test in tests {
            let v = self.size(test, counter, stop);
            worst = self.ins(&format!("call i64 @llvm.umax.i64(i64 {worst}, i64 {v})"));
        }
        self.ins(&format!("icmp sge i64 {worst}, 0"))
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
        self.stmt(&format!("call void @pith_register_symtab(i64 ptrtoint (ptr @{} to i64))", traces::descriptor(0)));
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
                if let Some(&kind) = self.views.get(t[1]) {
                    self.keep_view(t[1], kind, &v);
                }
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
                if self.counted[t[1]].calls {
                    let called = self.ins(&format!("load i1, ptr %\"c.{}\", align 1", t[1]));
                    self.stmt(&format!("call void @pith.safepoint_if(i1 {called})"));
                }
                let i = self.ins(&format!("load i64, ptr %\"x.{}\", align 8", self.counted[t[1]].iv));
                let c = if self.counted[t[1]].early && self.copy.is_none() {
                    let past = self.ins(&format!("and i64 {i}, {}", EARLY_PASSES - 1));
                    self.ins(&format!("icmp ne i64 {past}, 0"))
                } else {
                    let n = self.ins(&format!("load i64, ptr %\"n.{}\", align 8", t[1]));
                    self.ins(&format!("icmp slt i64 {i}, {n}"))
                };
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
        if let Some(data) = self.copy.as_ref().and_then(|c| c.inside.get(&self.line)).cloned() {
            let e = self.ins(&format!("getelementptr inbounds i64, ptr {data}, i64 {}", args[1]));
            let v = self.ins(&format!("load i64, ptr {e}, align 8, !tbaa !2"));
            self.set(t[1], "1".into())?;
            return self.set(t[2], v);
        }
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
            if element_call(name).is_some_and(|(kind, _)| kind != Kind::List) {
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
            "pith_closure_release" => Some("release_const"),
            _ => None,
        };
        if let (Some(guard), true, Some(decl)) = (guard, one, runtime_decl(name)) {
            self.stmt(&format!("call void @pith.{guard}(i64 {}, ptr @{})", args[0], decl.symbol));
            return Ok(Some("0".into()));
        }
        if one && name == "pith_struct_alloc" {
            if let Some(&fields) = self.filled.get(&self.line).filter(|n| n.to_string() == args[0]) {
                return Ok(Some(self.new_struct(fields)));
            }
        }
        if one && name == "pith_cstring_release" {
            self.stmt(&format!("call void @pith.str_release(i64 {})", args[0]));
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
                let args = words(args);
                if checked {
                    let stored = self.ins(&format!("call preserve_allcc i64 @cold.{name}({args}) cold{keeps}"));
                    let _ = write!(self.out, "  br label %sd{n}\nsd{n}:\n");
                    Some(self.ins(&format!("phi i64 [1, %sf{n}], [{stored}, %ss{n}]")))
                } else {
                    self.stmt(&format!("call preserve_allcc void @cold.{name}({args}) cold{keeps}"));
                    let _ = write!(self.out, "  br label %sd{n}\nsd{n}:\n");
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

#[cfg(test)]
mod tests;
