//! Pre-lowering inlining for small straight-line closure factories,
//! higher-order combinators, and env-only stack lambdas.

use super::ir_cfg::{
    inst_reg_def_indices, inst_reg_use_indices, is_comment_or_meta, is_global_var,
};
use super::ClosureOptCtx;
use crate::ir_consumer::arith::plain_arith_op;
use crate::ir_consumer::ir::IrFunction;
use crate::ir_consumer::passes::scans::{scan_float_vars, scan_string_vars};
use crate::ir_symbols::{CC_REGISTER_TRACERS, INIT_GLOBALS, INIT_GLOBALS_PREFIX};
use crate::runtime_imports::{runtime_param_is_float, runtime_returns_float};
use cranelift_module::{DataId, FuncId};
use std::collections::{HashMap, HashSet};

/// Maximum number of non-`loc` body instructions (excluding the final `ret` and
/// unreachable fallthrough tail) for an IR-level closure-helper inline candidate.
const MAX_INLINE_BODY_INSTS: usize = 24;

/// Maximum inlining rounds per caller (handles chained combinators such as
/// `apply_twice(make_adder(i), x)` or `apply_later -> apply_last`).
const MAX_INLINE_ROUNDS: usize = 3;

/// Per-caller cap on total expanded inline sites to bound code growth.
const MAX_INLINE_SITES_PER_CALLER: usize = 64;

/// One straight-line single-return function eligible for pre-lowering inlining.
pub(super) struct InlineClosureCallee {
    pub(super) params: Vec<String>,
    /// True when parameter `i` is never written via `store` inside the callee
    /// and is not shadowed by a global.
    param_readonly: Vec<bool>,
    /// Body lines before the single `ret` (already filtered of `loc`/comments).
    insts: Vec<Vec<String>>,
    /// Register returned by the single `ret`.
    ret_reg: usize,
    /// Number of times each numeric register is defined inside `insts`.
    reg_defs: HashMap<usize, usize>,
    /// Variable names written via `store` inside the callee (used so a local
    /// whose name matches a struct declaration is still renamed on `load`).
    written_vars: HashSet<String>,
    /// Every `call` / `rcall` target name invoked inside `insts`. Inlining is
    /// skipped if any caller local/param shadows one of these targets, because
    /// `lower_call` resolves `named_vars` ahead of `declared_funcs`/`runtime_funcs`.
    called_targets: Vec<String>,
    /// Struct placeholder names read via `load` without being alpha-renamed.
    /// Inlining is skipped if any caller local/param has the same name.
    unrenamed_struct_loads: Vec<String>,
}

pub(super) fn is_single_i64_retkind(retkind: &str) -> bool {
    !matches!(
        retkind,
        "void" | "result_reg" | "result_reg_f" | "tuple_reg"
    )
}

/// True when `f` has at least one parameter (`__closure`) and uses it ONLY as
/// argument 0 of `pith_closure_get_env` (never stores, returns, retains, or
/// forwards the closure pointer anywhere).
pub(super) fn is_env_only_lambda(f: &IrFunction<'_>) -> bool {
    let Some(closure_param) = f.params.first().map(String::as_str) else {
        return false;
    };
    if closure_param != "__closure" {
        return false;
    }
    let mut env_regs: HashSet<usize> = HashSet::new();
    env_regs.insert(0);

    let parsed: Vec<Vec<&str>> = f
        .body
        .iter()
        .map(|l| l.split_whitespace().collect())
        .collect();

    // Pass 1: collect any register loaded from `closure_param` and ensure
    // `closure_param` is never stored to and reg 0 is never redefined.
    let mut def_counts: HashMap<usize, usize> = HashMap::new();
    for parts in &parsed {
        if parts.is_empty() || is_comment_or_meta(parts[0]) {
            continue;
        }
        if parts[0] == "store" && parts.get(1) == Some(&closure_param) {
            return false;
        }
        for &di in inst_reg_def_indices(parts) {
            if let Some(Ok(r)) = parts.get(di).map(|t| t.parse::<usize>()) {
                if r == 0 {
                    return false;
                }
                *def_counts.entry(r).or_insert(0) += 1;
            }
        }
        if parts[0] == "load" && parts.len() >= 3 && parts[2] == closure_param {
            let Ok(dst) = parts[1].parse::<usize>() else {
                return false;
            };
            env_regs.insert(dst);
        }
    }

    if env_regs
        .iter()
        .any(|&r| r != 0 && def_counts.get(&r).copied() != Some(1))
    {
        return false;
    }

    // Pass 2: every use of any register in `env_regs` must be ONLY arg 0 of
    // `call _ pith_closure_get_env _ 2 <env_reg> <slot_reg>`.
    for parts in &parsed {
        if parts.is_empty() || is_comment_or_meta(parts[0]) {
            continue;
        }
        if parts[0] == "call" && parts.get(2) == Some(&closure_param) {
            return false;
        }
        let Some(uses) = inst_reg_use_indices(parts) else {
            return false;
        };
        for ui in uses.iter() {
            let Ok(r) = parts[ui].parse::<usize>() else {
                continue;
            };
            if !env_regs.contains(&r) {
                continue;
            }
            let valid_get_env = parts[0] == "call"
                && parts.len() == 7
                && parts[2] == "pith_closure_get_env"
                && parts[4] == "2"
                && ui == 5;
            if !valid_get_env {
                return false;
            }
        }
    }

    true
}

/// Analyze whether `f` is a small, straight-line, single-return function
/// eligible for pre-lowering closure-helper inlining.
pub(super) fn analyze_inline_candidate(
    f: &IrFunction<'_>,
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
    struct_names: &HashSet<String>,
    string_global_names: &HashSet<String>,
) -> Option<(InlineClosureCallee, bool, Vec<String>)> {
    if f.name == "main"
        || f.name.starts_with(INIT_GLOBALS)
        || f.name.starts_with(INIT_GLOBALS_PREFIX)
        || f.name.contains(CC_REGISTER_TRACERS)
        || !is_single_i64_retkind(f.retkind)
        || f.retkind == "float"
        || f.retkind == "string"
        || f.param_kinds.iter().any(|k| k == "float" || k == "string")
    {
        return None;
    }

    // Zero-allocation pre-scan: bail out before allocating any `Vec<String>` or
    // `HashMap` on non-straight-line, oversized, or closure-irrelevant functions.
    if !prescan_inline_candidate(f, declared_funcs) {
        return None;
    }

    let param_set: HashSet<&str> = f.params.iter().map(String::as_str).collect();
    if param_set.len() != f.params.len() {
        return None;
    }
    if f.params
        .iter()
        .any(|p| is_global_var(p, global_data) || struct_names.contains(p))
    {
        return None;
    }

    let mut insts: Vec<Vec<String>> = Vec::new();
    let mut ret_reg: Option<usize> = None;
    let mut has_closure_op = false;
    let mut called_user_fns: Vec<String> = Vec::new();
    let mut called_targets: Vec<String> = Vec::new();
    let mut written_vars: HashSet<&str> = HashSet::new();
    let mut local_vars: HashSet<&str> = HashSet::new();

    for &raw_line in &f.body {
        let parts: Vec<&str> = raw_line.split_whitespace().collect();
        if parts.is_empty() || is_comment_or_meta(parts[0]) {
            continue;
        }
        // After the single `ret`, allow only the emitter's unreachable
        // `iconst N 0` / `ret N` tail.
        if ret_reg.is_some() {
            let dead_const = parts[0] == "iconst" && parts.len() == 3 && parts[2] == "0";
            let dead_ret = parts[0] == "ret" && parts.len() == 2;
            if dead_const || dead_ret {
                continue;
            }
            return None;
        }
        match parts[0] {
            "label" | "jmp" | "brif" | "ret2" | "fconst" | "fadd" | "fsub" | "fmul" | "fdiv"
            | "strref" | "concat" | "concatn" | "appendn" => {
                return None;
            }
            "ret" => {
                if parts.len() != 2 {
                    return None;
                }
                ret_reg = Some(parts[1].parse::<usize>().ok()?);
                continue;
            }
            _ => {}
        }
        inst_reg_use_indices(&parts)?;
        // Reject callees that produce float/string-kinded values so inlining
        // cannot leak or drop `RegKinds` across call boundaries.
        match parts[0] {
            "call" if parts.len() >= 5 => {
                if !struct_names.contains(parts[2]) && matches!(parts[3], "float" | "string") {
                    return None;
                }
            }
            "callc" | "calli" if parts.len() >= 5 => {
                if matches!(parts[3], "float" | "string") {
                    return None;
                }
            }
            "rcall" if parts.len() >= 6 => {
                if matches!(parts[4], "float" | "string") {
                    return None;
                }
            }
            "field" if parts.len() >= 6 => {
                if matches!(parts[4], "float" | "string") {
                    return None;
                }
            }
            "optval" if parts.len() >= 4 => {
                if matches!(parts[3], "float" | "string") {
                    return None;
                }
            }
            "load" if parts.len() >= 3 => {
                if string_global_names.contains(parts[2]) {
                    return None;
                }
            }
            _ => {}
        }
        if matches!(parts[0], "closure_ref" | "closure_stack" | "callc") {
            has_closure_op = true;
        }
        match parts[0] {
            "store" if parts.len() >= 3 => {
                written_vars.insert(parts[1]);
                local_vars.insert(parts[1]);
            }
            "load" if parts.len() >= 3 => {
                local_vars.insert(parts[2]);
            }
            "call" if parts.len() >= 5 => {
                record_call_target(
                    parts[2],
                    f.name,
                    &param_set,
                    declared_funcs,
                    &mut called_targets,
                    &mut called_user_fns,
                )?;
            }
            "rcall" if parts.len() >= 6 => {
                record_call_target(
                    parts[3],
                    f.name,
                    &param_set,
                    declared_funcs,
                    &mut called_targets,
                    &mut called_user_fns,
                )?;
            }
            _ => {}
        }
        insts.push(parts.iter().map(|s| (*s).to_string()).collect());
        if insts.len() > MAX_INLINE_BODY_INSTS {
            return None;
        }
    }

    let ret_reg = ret_reg?;

    // Reject if any `call` or `rcall` targets a local variable (legacy local closure call).
    // `lower_call` resolves `named_vars` before `declared_funcs`, so any collision
    // with `local_vars` must block inlining even when `declared_funcs` also has `target`.
    for parts in &insts {
        let target = match parts[0].as_str() {
            "call" if parts.len() >= 5 => Some(parts[2].as_str()),
            "rcall" if parts.len() >= 6 => Some(parts[3].as_str()),
            _ => None,
        };
        if let Some(target) = target {
            if local_vars.contains(target) {
                return None;
            }
        }
    }

    // Reject callees that invoke unshadowed float-returning runtime calls, or
    // pass an unannotated parameter to an unshadowed `runtime_param_is_float`
    // call (which would cause `scan_float_vars` to infer the parameter as float
    // in the standalone callee but not after inlining).
    let callee_is_shadowed = |fname: &str| {
        declared_funcs.contains_key(fname)
            || global_data.contains_key(fname)
            || struct_names.contains(fname)
            || param_set.contains(fname)
            || local_vars.contains(fname)
    };
    let unannotated_params: HashSet<&str> = f
        .params
        .iter()
        .enumerate()
        .filter_map(|(i, name)| {
            let kind = f.param_kinds.get(i).map(String::as_str).unwrap_or("");
            (kind.is_empty() && name != "__closure").then_some(name.as_str())
        })
        .collect();
    let mut reg_from_unannotated: HashMap<usize, &str> = HashMap::new();
    for (i, name) in f.params.iter().enumerate() {
        if unannotated_params.contains(name.as_str()) {
            reg_from_unannotated.insert(i, name.as_str());
        }
    }
    for parts in &insts {
        let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
        if refs[0] == "call" && refs.len() >= 5 {
            let fname = refs[2];
            if !callee_is_shadowed(fname) {
                if runtime_returns_float(fname) {
                    return None;
                }
                if let Ok(nargs) = refs[4].parse::<usize>() {
                    for (j, tok) in refs[5..].iter().take(nargs).enumerate() {
                        if runtime_param_is_float(fname, j)
                            && tok
                                .parse::<usize>()
                                .ok()
                                .is_some_and(|r| reg_from_unannotated.contains_key(&r))
                        {
                            return None;
                        }
                    }
                }
            }
        }
        if refs[0] == "load" && refs.len() >= 3 {
            if let Ok(r) = refs[1].parse::<usize>() {
                if unannotated_params.contains(refs[2]) {
                    reg_from_unannotated.insert(r, refs[2]);
                } else {
                    reg_from_unannotated.remove(&r);
                }
            }
        } else {
            for &di in inst_reg_def_indices(&refs) {
                if let Some(Ok(r)) = refs.get(di).map(|t| t.parse::<usize>()) {
                    reg_from_unannotated.remove(&r);
                }
            }
        }
    }

    let mut reg_defs: HashMap<usize, usize> = HashMap::new();
    for parts in &insts {
        let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
        for &di in inst_reg_def_indices(&refs) {
            if let Some(Ok(r)) = refs.get(di).map(|t| t.parse::<usize>()) {
                *reg_defs.entry(r).or_insert(0) += 1;
            }
        }
    }

    let param_readonly: Vec<bool> = f
        .params
        .iter()
        .map(|p| !written_vars.contains(p.as_str()))
        .collect();

    // Walk the straight-line body in order to verify every register use (and
    // `ret_reg`) is either already defined earlier in `insts` or is an
    // unmodified, un-redefined read-only implicit parameter register `0..nparams`.
    let mut defined_in_body: HashSet<usize> = HashSet::new();
    for parts in &insts {
        let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
        if let Some(uses) = inst_reg_use_indices(&refs) {
            for ui in uses.iter() {
                if let Ok(r) = refs[ui].parse::<usize>() {
                    if !defined_in_body.contains(&r)
                        && !(r < f.params.len()
                            && param_readonly[r]
                            && !reg_defs.contains_key(&r))
                    {
                        return None;
                    }
                }
            }
        }
        for &di in inst_reg_def_indices(&refs) {
            if let Some(Ok(r)) = refs.get(di).map(|t| t.parse::<usize>()) {
                defined_in_body.insert(r);
            }
        }
    }
    if !defined_in_body.contains(&ret_reg)
        && !(ret_reg < f.params.len()
            && param_readonly[ret_reg]
            && !reg_defs.contains_key(&ret_reg))
    {
        return None;
    }

    let mut unrenamed_struct_loads: Vec<String> = Vec::new();
    for parts in &insts {
        if parts[0] == "load" && parts.len() >= 3 {
            let name = parts[2].as_str();
            if struct_names.contains(name)
                && !written_vars.contains(name)
                && !param_set.contains(name)
                && !is_global_var(name, global_data)
                && !unrenamed_struct_loads.iter().any(|s| s == name)
            {
                unrenamed_struct_loads.push(name.to_string());
            }
        }
    }

    let written_vars_owned: HashSet<String> = written_vars.into_iter().map(str::to_string).collect();

    Some((
        InlineClosureCallee {
            params: f.params.clone(),
            param_readonly,
            insts,
            ret_reg,
            reg_defs,
            written_vars: written_vars_owned,
            called_targets,
            unrenamed_struct_loads,
        },
        has_closure_op,
        called_user_fns,
    ))
}

fn prescan_inline_candidate(f: &IrFunction<'_>, declared_funcs: &HashMap<String, FuncId>) -> bool {
    let is_lambda = f.params.first().map(String::as_str) == Some("__closure");
    let mut count = 0usize;
    let mut saw_ret = false;
    let mut maybe_relevant = is_lambda;
    for &raw_line in &f.body {
        let mut it = raw_line.split_whitespace();
        let Some(op) = it.next() else { continue };
        if is_comment_or_meta(op) {
            continue;
        }
        if saw_ret {
            if op == "iconst" || op == "ret" {
                continue;
            }
            return false;
        }
        match op {
            "label" | "jmp" | "brif" | "ret2" | "fconst" | "fadd" | "fsub" | "fmul" | "fdiv"
            | "strref" | "concat" | "concatn" | "appendn" => {
                return false;
            }
            "ret" => {
                saw_ret = true;
                continue;
            }
            "closure_ref" | "closure_stack" | "callc" => {
                maybe_relevant = true;
            }
            "call" => {
                let _dst = it.next();
                if let Some(target) = it.next() {
                    if target == f.name {
                        return false;
                    }
                    if !maybe_relevant && declared_funcs.contains_key(target) {
                        maybe_relevant = true;
                    }
                }
            }
            _ => {}
        }
        count += 1;
        if count > MAX_INLINE_BODY_INSTS {
            return false;
        }
    }
    saw_ret && maybe_relevant
}

fn record_call_target(
    target: &str,
    self_name: &str,
    param_set: &HashSet<&str>,
    declared_funcs: &HashMap<String, FuncId>,
    called_targets: &mut Vec<String>,
    called_user_fns: &mut Vec<String>,
) -> Option<()> {
    if target == self_name || param_set.contains(target) {
        return None;
    }
    if !called_targets.iter().any(|t| t == target) {
        called_targets.push(target.to_string());
    }
    if declared_funcs.contains_key(target) {
        called_user_fns.push(target.to_string());
    }
    Some(())
}

/// Shared read-only module context needed when expanding an inlined callee.
struct InlineEnv<'a> {
    declared_funcs: &'a HashMap<String, FuncId>,
    global_data: &'a HashMap<String, DataId>,
    struct_names: &'a HashSet<String>,
    string_global_names: &'a HashSet<String>,
}

struct InlineSite<'a> {
    callee: &'a InlineClosureCallee,
    caller_dst: usize,
    call_args: Vec<usize>,
}

/// Flat matcher for an inlineable `call` instruction.
#[allow(clippy::too_many_arguments)]
fn match_inline_site<'a>(
    parts: &[&str],
    func_name: &str,
    caller_locals: &HashSet<String>,
    caller_typed_regs: &HashSet<usize>,
    callees: &'a HashMap<String, InlineClosureCallee>,
    env: &InlineEnv<'_>,
    required_first_arg: Option<&HashSet<usize>>,
) -> Option<InlineSite<'a>> {
    if parts.len() < 5
        || parts[0] != "call"
        || matches!(parts[3], "void" | "float" | "string")
    {
        return None;
    }
    let callee_name = parts[2];
    if callee_name == func_name
        || caller_locals.contains(callee_name)
        || env.global_data.contains_key(callee_name)
        || env.struct_names.contains(callee_name)
    {
        return None;
    }
    let callee = callees.get(callee_name)?;
    if callee
        .called_targets
        .iter()
        .any(|t| caller_locals.contains(t.as_str()))
        || callee
            .unrenamed_struct_loads
            .iter()
            .any(|s| caller_locals.contains(s.as_str()))
    {
        return None;
    }
    let caller_dst = parts[1].parse::<usize>().ok()?;
    let nargs = parts[4].parse::<usize>().ok()?;
    let end = 5usize.checked_add(nargs)?;
    if nargs != callee.params.len() || parts.len() != end {
        return None;
    }
    if let Some(allowed_first) = required_first_arg {
        let first = parts.get(5)?.parse::<usize>().ok()?;
        if !allowed_first.contains(&first) {
            return None;
        }
    }
    let call_args: Vec<usize> = parts[5..end]
        .iter()
        .map(|t| t.parse::<usize>().ok())
        .collect::<Option<Vec<_>>>()?;
    // Passing a float- or string-kinded caller register into an inlined callee
    // would leak `RegKinds` across the call boundary (changing how untyped ops
    // inside the callee lower).
    if call_args.iter().any(|r| caller_typed_regs.contains(r)) {
        return None;
    }
    Some(InlineSite {
        callee,
        caller_dst,
        call_args,
    })
}

/// Conservatively collect registers in a tokenized function body that may carry
/// `float` or `string` `RegKinds` so call sites or scalar replacements cannot
/// leak `RegKinds` across call/closure boundaries.
pub(super) fn collect_typed_regs_parsed(
    parsed: &[Vec<&str>],
    param_names: &[String],
    param_kinds: &[String],
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
    struct_names: &HashSet<String>,
    string_global_names: &HashSet<String>,
) -> HashSet<usize> {
    let mut float_vars = scan_float_vars(
        param_names,
        param_kinds,
        parsed,
        declared_funcs,
        global_data,
        struct_names,
    );
    let mut string_vars = scan_string_vars(param_names, param_kinds, parsed, string_global_names);
    let param_set: HashSet<&str> = param_names.iter().map(String::as_str).collect();
    let mut local_vars: HashSet<&str> = param_set.clone();
    for p in parsed {
        if p.len() >= 3 && p[0] == "store" {
            local_vars.insert(p[1]);
        }
    }
    let is_shadowed = |fname: &str| {
        declared_funcs.contains_key(fname)
            || global_data.contains_key(fname)
            || struct_names.contains(fname)
            || local_vars.contains(fname)
    };

    let mut float_regs: HashSet<usize> = HashSet::new();
    let mut string_regs: HashSet<usize> = HashSet::new();
    for (i, name) in param_names.iter().enumerate() {
        if float_vars.contains(name) {
            float_regs.insert(i);
        }
        if string_vars.contains(name) {
            string_regs.insert(i);
        }
    }

    loop {
        let mut changed = false;
        for p in parsed {
            if p.is_empty() || is_comment_or_meta(p[0]) {
                continue;
            }
            match p[0] {
                "fconst" | "fadd" | "fsub" | "fmul" | "fdiv" if p.len() >= 2 => {
                    if let Ok(r) = p[1].parse::<usize>() {
                        if float_regs.insert(r) {
                            changed = true;
                        }
                    }
                }
                "strref" | "concat" | "concatn" | "appendn" if p.len() >= 2 => {
                    if let Ok(r) = p[1].parse::<usize>() {
                        if string_regs.insert(r) {
                            changed = true;
                        }
                    }
                }
                "call" if p.len() >= 5 => {
                    let fname = p[2];
                    if !struct_names.contains(fname) {
                        if let Ok(r) = p[1].parse::<usize>() {
                            if (p[3] == "float"
                                || (!is_shadowed(fname) && runtime_returns_float(fname)))
                                && float_regs.insert(r)
                            {
                                changed = true;
                            }
                            if p[3] == "string" && string_regs.insert(r) {
                                changed = true;
                            }
                        }
                    }
                }
                "callc" | "calli" if p.len() >= 5 => {
                    if let Ok(r) = p[1].parse::<usize>() {
                        if p[3] == "float" && float_regs.insert(r) {
                            changed = true;
                        }
                        if p[3] == "string" && string_regs.insert(r) {
                            changed = true;
                        }
                    }
                }
                "rcall" if p.len() >= 6 => {
                    if let Ok(r) = p[2].parse::<usize>() {
                        if p[4] == "float" && float_regs.insert(r) {
                            changed = true;
                        }
                        if p[4] == "string" && string_regs.insert(r) {
                            changed = true;
                        }
                    }
                }
                "field" if p.len() >= 6 => {
                    if let Ok(r) = p[1].parse::<usize>() {
                        if p[4] == "float" && float_regs.insert(r) {
                            changed = true;
                        }
                        if p[4] == "string" && string_regs.insert(r) {
                            changed = true;
                        }
                    }
                }
                "optval" if p.len() >= 4 => {
                    if let Ok(r) = p[1].parse::<usize>() {
                        if p[3] == "float" && float_regs.insert(r) {
                            changed = true;
                        }
                        if p[3] == "string" && string_regs.insert(r) {
                            changed = true;
                        }
                    }
                }
                "load" if p.len() >= 3 => {
                    if let Ok(r) = p[1].parse::<usize>() {
                        if float_vars.contains(p[2]) && float_regs.insert(r) {
                            changed = true;
                        }
                        if (string_vars.contains(p[2])
                            || (!param_set.contains(p[2]) && string_global_names.contains(p[2])))
                            && string_regs.insert(r)
                        {
                            changed = true;
                        }
                    }
                }
                "store" if p.len() >= 3 => {
                    if let Ok(r) = p[2].parse::<usize>() {
                        if float_regs.contains(&r) && float_vars.insert(p[1].to_string()) {
                            changed = true;
                        }
                        if string_regs.contains(&r) && string_vars.insert(p[1].to_string()) {
                            changed = true;
                        }
                    }
                }
                "neg" if p.len() >= 3 => {
                    if p[2]
                        .parse::<usize>()
                        .ok()
                        .is_some_and(|r| float_regs.contains(&r))
                    {
                        if let Ok(dst) = p[1].parse::<usize>() {
                            if float_regs.insert(dst) {
                                changed = true;
                            }
                        }
                    }
                }
                op if p.len() >= 4
                    && matches!(plain_arith_op(op), "add" | "sub" | "mul" | "div") =>
                {
                    let a_reg = p[2].parse::<usize>().ok();
                    let b_reg = p[3].parse::<usize>().ok();
                    if let Ok(dst) = p[1].parse::<usize>() {
                        let a_str = a_reg.is_some_and(|r| string_regs.contains(&r));
                        let b_str = b_reg.is_some_and(|r| string_regs.contains(&r));
                        let a_flt = a_reg.is_some_and(|r| float_regs.contains(&r));
                        let b_flt = b_reg.is_some_and(|r| float_regs.contains(&r));
                        if plain_arith_op(op) == "add" && a_str && b_str {
                            if string_regs.insert(dst) {
                                changed = true;
                            }
                        } else if (a_flt || b_flt) && float_regs.insert(dst) {
                            changed = true;
                        }
                    }
                }
                _ => {}
            }
        }
        if !changed {
            break;
        }
    }

    float_regs.union(&string_regs).copied().collect()
}

/// Conservatively collect caller registers that may carry `float` or `string`
/// `RegKinds` so call sites passing them are not inlined into untyped callees.
fn collect_caller_typed_regs(
    lines: &[String],
    param_names: &[String],
    param_kinds: &[String],
    env: &InlineEnv<'_>,
) -> HashSet<usize> {
    let parsed: Vec<Vec<&str>> = lines.iter().map(|l| l.split_whitespace().collect()).collect();
    collect_typed_regs_parsed(
        &parsed,
        param_names,
        param_kinds,
        env.declared_funcs,
        env.global_data,
        env.struct_names,
        env.string_global_names,
    )
}

fn has_candidate_call(
    body: &[&str],
    func_name: &str,
    callees: &HashMap<String, InlineClosureCallee>,
) -> bool {
    body.iter().any(|line| {
        let mut it = line.split_whitespace();
        if it.next() != Some("call") {
            return false;
        }
        let _dst = it.next();
        it.next()
            .is_some_and(|target| target != func_name && callees.contains_key(target))
    })
}

/// Step 1: Inline calls to `ctx.inline_callees` inside one caller function.
#[allow(clippy::too_many_arguments)]
pub(super) fn inline_closure_calls(
    body: &[&str],
    func_name: &str,
    param_names: &[String],
    param_kinds: &[String],
    ctx: &ClosureOptCtx,
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
    struct_names: &HashSet<String>,
    string_global_names: &HashSet<String>,
) -> Option<Vec<String>> {
    if !has_candidate_call(body, func_name, &ctx.inline_callees) {
        return None;
    }
    let caller_locals = collect_caller_locals(body, param_names);
    let env = InlineEnv {
        declared_funcs,
        global_data,
        struct_names,
        string_global_names,
    };
    inline_matching_calls(
        body,
        func_name,
        param_names,
        param_kinds,
        &caller_locals,
        &ctx.inline_callees,
        &env,
        None,
        0,
        MAX_INLINE_ROUNDS,
    )
}

/// Step 4: Inline direct calls `call dst __lambda_K retkind nargs cls_reg args...`
/// when `cls_reg` comes from a `closure_stack` in this function and `__lambda_K`
/// is a tiny straight-line env-only lambda.
#[allow(clippy::too_many_arguments)]
pub(super) fn inline_stack_lambda_calls(
    body: &[&str],
    func_name: &str,
    param_names: &[String],
    param_kinds: &[String],
    ctx: &ClosureOptCtx,
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
    struct_names: &HashSet<String>,
    string_global_names: &HashSet<String>,
) -> Option<Vec<String>> {
    if !has_candidate_call(body, func_name, &ctx.inline_lambdas) {
        return None;
    }
    let (stack_regs, caller_locals) = collect_stack_closure_regs(body, param_names, global_data);
    if stack_regs.is_empty() {
        return None;
    }
    let env = InlineEnv {
        declared_funcs,
        global_data,
        struct_names,
        string_global_names,
    };
    inline_matching_calls(
        body,
        func_name,
        param_names,
        param_kinds,
        &caller_locals,
        &ctx.inline_lambdas,
        &env,
        Some(&stack_regs),
        1000,
        1,
    )
}

#[allow(clippy::too_many_arguments)]
fn inline_matching_calls(
    body: &[&str],
    func_name: &str,
    param_names: &[String],
    param_kinds: &[String],
    caller_locals: &HashSet<String>,
    callees: &HashMap<String, InlineClosureCallee>,
    env: &InlineEnv<'_>,
    required_first_arg: Option<&HashSet<usize>>,
    site_base: usize,
    max_rounds: usize,
) -> Option<Vec<String>> {
    let mut lines: Vec<String> = body.iter().map(|s| (*s).to_string()).collect();
    let mut next_reg = max_reg_in_lines(&lines)
        .saturating_add(1)
        .max(param_names.len() + 1);
    let mut site_counter: usize = 0;
    let mut changed_any = false;

    for _round in 0..max_rounds {
        if site_counter >= MAX_INLINE_SITES_PER_CALLER {
            break;
        }
        let caller_typed_regs = collect_caller_typed_regs(&lines, param_names, param_kinds, env);
        let mut round_changed = false;
        let mut out: Vec<String> = Vec::with_capacity(lines.len());

        for line in &lines {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if site_counter < MAX_INLINE_SITES_PER_CALLER {
                if let Some(site) = match_inline_site(
                    &parts,
                    func_name,
                    caller_locals,
                    &caller_typed_regs,
                    callees,
                    env,
                    required_first_arg,
                ) {
                    expand_inline_callee(
                        &site,
                        site_base + site_counter,
                        &mut next_reg,
                        env,
                        &mut out,
                    );
                    site_counter += 1;
                    round_changed = true;
                    changed_any = true;
                    continue;
                }
            }
            out.push(line.clone());
        }

        lines = out;
        if !round_changed {
            break;
        }
    }

    changed_any.then_some(lines)
}

fn collect_caller_locals(body: &[&str], param_names: &[String]) -> HashSet<String> {
    let mut caller_locals: HashSet<String> = param_names.iter().cloned().collect();
    for &line in body {
        let mut it = line.split_whitespace();
        if it.next() == Some("store") {
            if let Some(v) = it.next() {
                caller_locals.insert(v.to_string());
            }
        }
    }
    caller_locals
}

/// Find registers originating from `closure_stack` in `body` (directly or
/// through a single-source local variable) alongside caller local names.
fn collect_stack_closure_regs(
    body: &[&str],
    param_names: &[String],
    global_data: &HashMap<String, DataId>,
) -> (HashSet<usize>, HashSet<String>) {
    let parsed: Vec<Vec<&str>> = body.iter().map(|l| l.split_whitespace().collect()).collect();
    let mut stack_regs: HashSet<usize> = HashSet::new();
    let mut caller_locals: HashSet<String> = param_names.iter().cloned().collect();
    for p in &parsed {
        if p.is_empty() || is_comment_or_meta(p[0]) {
            continue;
        }
        if p[0] == "closure_stack" && p.len() == 3 {
            if let Ok(r) = p[1].parse::<usize>() {
                stack_regs.insert(r);
            }
        } else if p[0] == "store" && p.len() >= 3 {
            caller_locals.insert(p[1].to_string());
        }
    }
    if stack_regs.is_empty() {
        return (stack_regs, caller_locals);
    }

    let mut var_state: HashMap<&str, bool> = HashMap::new();
    for p in &parsed {
        if p.len() >= 3 && p[0] == "store" {
            let is_stack = p[2]
                .parse::<usize>()
                .ok()
                .is_some_and(|r| stack_regs.contains(&r));
            let entry = var_state.entry(p[1]).or_insert(true);
            if !is_stack {
                *entry = false;
            }
        }
    }
    let stack_vars: HashSet<&str> = var_state
        .into_iter()
        .filter_map(|(v, ok)| (ok && !is_global_var(v, global_data)).then_some(v))
        .collect();
    for p in &parsed {
        if p.len() >= 3 && p[0] == "load" && stack_vars.contains(p[2]) {
            if let Ok(r) = p[1].parse::<usize>() {
                stack_regs.insert(r);
            }
        }
    }
    (stack_regs, caller_locals)
}

fn expand_inline_callee(
    site: &InlineSite<'_>,
    site_id: usize,
    next_reg: &mut usize,
    env: &InlineEnv<'_>,
    out: &mut Vec<String>,
) {
    let callee = site.callee;
    let caller_dst = site.caller_dst;
    let call_args = &site.call_args;

    let mut reg_map: HashMap<usize, usize> = HashMap::new();
    let mut param_index: HashMap<&str, usize> = HashMap::new();
    for (i, pname) in callee.params.iter().enumerate() {
        param_index.insert(pname.as_str(), i);
        let all_loads_single_def = callee.insts.iter().all(|p| {
            if p.len() >= 3 && p[0] == "load" && p[2] == *pname {
                p[1].parse::<usize>()
                    .ok()
                    .is_some_and(|dst_r| callee.reg_defs.get(&dst_r).copied() == Some(1))
            } else {
                true
            }
        });
        if callee.param_readonly[i] {
            if !callee.reg_defs.contains_key(&i) {
                reg_map.insert(i, call_args[i]);
            }
            if !all_loads_single_def {
                out.push(format!("store __inl_{site_id}_{pname} {}", call_args[i]));
            }
        } else {
            out.push(format!("store __inl_{site_id}_{pname} {}", call_args[i]));
        }
    }

    // Decide whether `callee.ret_reg` can be remapped directly to `caller_dst`.
    let ret_is_def_in_callee = callee.reg_defs.get(&callee.ret_reg).copied() == Some(1);
    let can_map_ret_direct = ret_is_def_in_callee
        && !call_args.contains(&caller_dst)
        && !callee.insts.iter().any(|p| {
            p.len() >= 3
                && p[0] == "load"
                && p[1].parse::<usize>().ok() == Some(callee.ret_reg)
                && param_index
                    .get(p[2].as_str())
                    .is_some_and(|&pi| callee.param_readonly[pi])
        });
    if can_map_ret_direct {
        reg_map.insert(callee.ret_reg, caller_dst);
    }

    let map_store_var = |name: &str| -> String {
        if is_global_var(name, env.global_data) {
            name.to_string()
        } else {
            format!("__inl_{site_id}_{name}")
        }
    };
    let map_load_var = |name: &str| -> String {
        if is_global_var(name, env.global_data)
            || (env.struct_names.contains(name)
                && !callee.written_vars.contains(name)
                && !param_index.contains_key(name))
        {
            name.to_string()
        } else {
            format!("__inl_{site_id}_{name}")
        }
    };

    for parts in &callee.insts {
        let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
        // Elide `load r p` for read-only parameters by aliasing `r -> call_args[pi]`.
        if refs[0] == "load" && refs.len() >= 3 {
            if let Some(&pi) = param_index.get(refs[2]) {
                if callee.param_readonly[pi] {
                    if let Ok(dst_r) = refs[1].parse::<usize>() {
                        if callee.reg_defs.get(&dst_r).copied() == Some(1) {
                            reg_map.insert(dst_r, call_args[pi]);
                            continue;
                        }
                    }
                }
            }
        }

        let mut new_parts: Vec<String> = parts.clone();
        if refs[0] == "load" && refs.len() >= 3 {
            new_parts[2] = map_load_var(refs[2]);
        } else if refs[0] == "store" && refs.len() >= 3 {
            new_parts[1] = map_store_var(refs[1]);
        }

        // Remap register uses FIRST (before allocating fresh defs if any self-ref).
        if let Some(uses) = inst_reg_use_indices(&refs) {
            for ui in uses.iter() {
                if let Ok(r) = refs[ui].parse::<usize>() {
                    let mapped = *reg_map.entry(r).or_insert_with(|| {
                        let fresh = *next_reg;
                        *next_reg += 1;
                        fresh
                    });
                    new_parts[ui] = mapped.to_string();
                }
            }
        }

        for &di in inst_reg_def_indices(&refs) {
            if let Ok(r) = refs[di].parse::<usize>() {
                let mapped = *reg_map.entry(r).or_insert_with(|| {
                    let fresh = *next_reg;
                    *next_reg += 1;
                    fresh
                });
                new_parts[di] = mapped.to_string();
            }
        }

        out.push(new_parts.join(" "));
    }

    if !can_map_ret_direct {
        if let Some(&final_r) = reg_map.get(&callee.ret_reg) {
            if final_r != caller_dst {
                out.push(format!("store __inl_{site_id}_ret {final_r}"));
                out.push(format!("load {caller_dst} __inl_{site_id}_ret"));
            }
        }
    }
}

fn max_reg_in_lines(lines: &[String]) -> usize {
    let mut max_r = 0usize;
    for line in lines {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.is_empty() || is_comment_or_meta(parts[0]) {
            continue;
        }
        for &di in inst_reg_def_indices(&parts) {
            if let Some(Ok(r)) = parts.get(di).map(|t| t.parse::<usize>()) {
                max_r = max_r.max(r);
            }
        }
        if let Some(uses) = inst_reg_use_indices(&parts) {
            for ui in uses.iter() {
                if let Ok(r) = parts[ui].parse::<usize>() {
                    max_r = max_r.max(r);
                }
            }
        }
    }
    max_r
}
