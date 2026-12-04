//! Pre-lowering closure optimizations:
//!
//! 1. Inline small, straight-line, single-return closure factories (functions
//!    creating `closure_ref`) and higher-order combinators (functions invoking
//!    `callc` or forwarding to another inlineable closure helper).
//! 2. Promote provably non-escaping, uncounted `closure_ref` instances to
//!    `closure_stack` and remove their redundant `pith_closure_release` calls
//!    and dead prologue zero-stores.
//! 3. Devirtualize `callc` sites whose closure target function is statically
//!    proven by forward must-analysis across the function's CFG into direct
//!    `call` instructions, allowing Cranelift's `SmallFnInliner` and
//!    `stack_slot_elim` to inline the lambda body and remove the closure slot.

use super::super::ir::IrFunction;
use crate::ir_symbols::{CC_REGISTER_TRACERS, INIT_GLOBALS, INIT_GLOBALS_PREFIX};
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

/// Maximum number of inline closure env slots (`PITH_CLOSURE_ENV_SLOTS`).
const MAX_STACK_ENV_SLOTS: i64 = pith_runtime::abi::PITH_CLOSURE_ENV_SLOTS as i64;

/// Maximum basic blocks for full iterative CFG dominator / must-analysis.
const MAX_CFG_BLOCKS: usize = 512;

/// One straight-line single-return function eligible for pre-lowering inlining.
struct InlineClosureCallee {
    params: Vec<String>,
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
}

/// Module-wide analysis results built once in Pass 1.5 and reused for every
/// function in Pass 2.
pub(in crate::ir_consumer) struct ClosureOptCtx {
    inline_callees: HashMap<String, InlineClosureCallee>,
    /// Small straight-line lambdas (`params[0] == "__closure"`) eligible to be
    /// inlined at direct call sites whose closure arg is a local `closure_stack`,
    /// exposing captured values to `nonneg` and eliminating the stack slot
    /// before Cranelift lowering.
    inline_lambdas: HashMap<String, InlineClosureCallee>,
    /// Functions whose first parameter (`__closure`) is used exclusively as
    /// arg 0 of `pith_closure_get_env` (never stored, returned, retained, or
    /// passed elsewhere).
    env_only_lambdas: HashSet<String>,
    /// Declared single-i64-returning user functions (`name -> param_count`)
    /// eligible as direct-call targets when devirtualizing `callc`.
    direct_call_targets: HashMap<String, usize>,
}

impl ClosureOptCtx {
    pub(in crate::ir_consumer) fn empty() -> Self {
        Self {
            inline_callees: HashMap::new(),
            inline_lambdas: HashMap::new(),
            env_only_lambdas: HashSet::new(),
            direct_call_targets: HashMap::new(),
        }
    }

    pub(in crate::ir_consumer) fn is_empty(&self) -> bool {
        self.inline_callees.is_empty()
            && self.inline_lambdas.is_empty()
            && self.direct_call_targets.is_empty()
    }
}

/// Build module-wide closure optimization metadata over the live IR functions.
pub(in crate::ir_consumer) fn build_closure_opt_ctx(
    functions: &[IrFunction<'_>],
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
    struct_names: &HashSet<String>,
) -> ClosureOptCtx {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut env_only_lambdas: HashSet<String> = HashSet::new();
    let mut direct_call_targets: HashMap<String, usize> = HashMap::new();

    // First collect all straight-line candidates, then filter to closure-relevant
    // ones (those containing `closure_ref`/`closure_stack`/`callc`, or calling
    // another closure-relevant candidate).
    struct RawCandidate<'a> {
        name: &'a str,
        callee: InlineClosureCallee,
        has_closure_op: bool,
        called_user_fns: Vec<String>,
    }
    let mut raw_candidates: Vec<RawCandidate<'_>> = Vec::new();

    for f in functions {
        if !declared_funcs.contains_key(f.name) || !seen.insert(f.name) {
            continue;
        }
        if is_single_i64_retkind(f.retkind) {
            direct_call_targets.insert(f.name.to_string(), f.params.len());
        }
        if is_env_only_lambda(f) {
            env_only_lambdas.insert(f.name.to_string());
        }
        if let Some((callee, has_closure_op, called_user_fns)) =
            analyze_inline_candidate(f, declared_funcs, global_data, struct_names)
        {
            raw_candidates.push(RawCandidate {
                name: f.name,
                callee,
                has_closure_op,
                called_user_fns,
            });
        }
    }

    // 2-round propagation so wrapper combinators like `apply_twice -> apply`
    // and `apply_later -> apply_last` are included even if declared out of order.
    let mut relevant: HashSet<&str> = raw_candidates
        .iter()
        .filter(|c| c.has_closure_op)
        .map(|c| c.name)
        .collect();
    for _ in 0..3 {
        let mut added = false;
        for c in &raw_candidates {
            if !relevant.contains(c.name)
                && c.called_user_fns
                    .iter()
                    .any(|callee| relevant.contains(callee.as_str()))
            {
                relevant.insert(c.name);
                added = true;
            }
        }
        if !added {
            break;
        }
    }

    let mut inline_callees: HashMap<String, InlineClosureCallee> = HashMap::new();
    let mut inline_lambdas: HashMap<String, InlineClosureCallee> = HashMap::new();
    for c in raw_candidates {
        if relevant.contains(c.name) {
            inline_callees.insert(c.name.to_string(), c.callee);
        } else if env_only_lambdas.contains(c.name)
            && c.callee.params.first().map(String::as_str) == Some("__closure")
        {
            inline_lambdas.insert(c.name.to_string(), c.callee);
        }
    }

    ClosureOptCtx {
        inline_callees,
        inline_lambdas,
        env_only_lambdas,
        direct_call_targets,
    }
}

/// Optimize closures in one function body:
/// 1. Inline small closure factories and higher-order combinators.
/// 2. Promote provably non-escaping uncounted `closure_ref`s to `closure_stack`.
/// 3. Devirtualize `callc` sites with a statically proven target into direct `call`.
///
/// Returns `None` when the body is unchanged (zero allocations on cold/unaffected
/// functions).
pub(in crate::ir_consumer) fn optimize_closures(
    body: &[&str],
    func_name: &str,
    param_names: &[String],
    ctx: &ClosureOptCtx,
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
    struct_names: &HashSet<String>,
) -> Option<Vec<String>> {
    if ctx.is_empty() {
        return None;
    }

    let mut owned: Option<Vec<String>> = None;

    // Step 1: Inline closure factories & higher-order combinators.
    if !ctx.inline_callees.is_empty() {
        if let Some(inlined) = inline_closure_calls(
            body,
            func_name,
            param_names,
            ctx,
            declared_funcs,
            global_data,
            struct_names,
        ) {
            owned = Some(inlined);
        }
    }

    // Step 2: Promote non-escaping uncounted `closure_ref` -> `closure_stack`.
    {
        let has_ref = match &owned {
            Some(lines) => lines.iter().any(|l| l.trim_start().starts_with("closure_ref ")),
            None => body.iter().any(|l| l.trim_start().starts_with("closure_ref ")),
        };
        if has_ref {
            let promoted = match &owned {
                Some(lines) => {
                    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
                    promote_nonescaping_closures(&refs, param_names, ctx, global_data)
                }
                None => promote_nonescaping_closures(body, param_names, ctx, global_data),
            };
            if let Some(promoted) = promoted {
                owned = Some(promoted);
            }
        }
    }

    // Step 3: Devirtualize provably monomorphic non-null `callc` -> direct `call`.
    {
        let has_callc = match &owned {
            Some(lines) => lines.iter().any(|l| l.trim_start().starts_with("callc ")),
            None => body.iter().any(|l| l.trim_start().starts_with("callc ")),
        };
        if has_callc {
            let devirt = match &owned {
                Some(lines) => {
                    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
                    devirtualize_known_callc(&refs, param_names, ctx, declared_funcs, global_data)
                }
                None => {
                    devirtualize_known_callc(body, param_names, ctx, declared_funcs, global_data)
                }
            };
            if let Some(devirt) = devirt {
                owned = Some(devirt);
            }
        }
    }

    // Step 4: Inline direct calls to tiny straight-line lambdas whose arg 0 is
    // a local `closure_stack`, then forward their captures and eliminate the
    // dead `closure_stack` so `nonneg` and Cranelift CSE see the raw arithmetic.
    if !ctx.inline_lambdas.is_empty() {
        let has_stack = match &owned {
            Some(lines) => lines
                .iter()
                .any(|l| l.trim_start().starts_with("closure_stack ")),
            None => body
                .iter()
                .any(|l| l.trim_start().starts_with("closure_stack ")),
        };
        if has_stack {
            let inlined = match &owned {
                Some(lines) => {
                    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
                    inline_stack_lambda_calls(
                        &refs,
                        func_name,
                        param_names,
                        ctx,
                        declared_funcs,
                        global_data,
                        struct_names,
                    )
                }
                None => inline_stack_lambda_calls(
                    body,
                    func_name,
                    param_names,
                    ctx,
                    declared_funcs,
                    global_data,
                    struct_names,
                ),
            };
            if let Some(inlined) = inlined {
                owned = Some(inlined);
            }
        }
    }

    // Step 5: Forward captures and remove dead `closure_stack` slots whose
    // calls have all been inlined.
    {
        let has_stack = match &owned {
            Some(lines) => lines
                .iter()
                .any(|l| l.trim_start().starts_with("closure_stack ")),
            None => body
                .iter()
                .any(|l| l.trim_start().starts_with("closure_stack ")),
        };
        if has_stack {
            let elided = match &owned {
                Some(lines) => {
                    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
                    forward_and_elim_stack_closures(&refs, param_names, global_data)
                }
                None => forward_and_elim_stack_closures(body, param_names, global_data),
            };
            if let Some(elided) = elided {
                owned = Some(elided);
            }
        }
    }

    owned
}

fn is_single_i64_retkind(retkind: &str) -> bool {
    !matches!(
        retkind,
        "void" | "result_reg" | "result_reg_f" | "tuple_reg"
    )
}

fn is_comment_or_meta(op: &str) -> bool {
    op.starts_with(';') || op.starts_with('#') || op.starts_with("//") || op == "loc" || op == "mark"
}

/// Exact register definition positions (token indices) for a Pith IR instruction.
fn inst_reg_def_indices(parts: &[&str]) -> &'static [usize] {
    let Some(&op) = parts.first() else {
        return &[];
    };
    if is_comment_or_meta(op) {
        return &[];
    }
    match op {
        "label" | "jmp" | "brif" | "ret" | "ret2" | "store" | "sstore" | "param" => &[],
        "rcall" => &[1, 2],
        "iconst" | "fconst" | "strref" | "funcref" | "closure_ref" | "closure_stack"
        | "tuple_stack" | "load" | "bnot" | "optflag" | "optval" | "field" | "band" | "bor"
        | "bxor" | "shl" | "shr" | "and" | "or" | "fadd" | "fsub" | "fmul" | "fdiv" | "add"
        | "sub" | "mul" | "div" | "mod" | "addc" | "subc" | "mulc" | "uaddc" | "usubc"
        | "umulc" | "addnsw" | "udiv" | "urem" | "ult" | "ugt" | "ulte" | "ugte" | "eq" | "neq"
        | "lt" | "gt" | "lte" | "gte" | "concat" | "concatn" | "appendn" | "salloc" | "call"
        | "callc" | "calli" => &[1],
        _ => &[],
    }
}

/// Exact register use positions (token indices) for a Pith IR instruction.
/// Returns `None` if the opcode is unrecognized or malformed.
fn inst_reg_use_indices(parts: &[&str]) -> Option<Vec<usize>> {
    let Some(&op) = parts.first() else {
        return Some(Vec::new());
    };
    if is_comment_or_meta(op) {
        return Some(Vec::new());
    }
    match op {
        "label" | "jmp" | "param" | "iconst" | "fconst" | "strref" | "funcref" | "closure_ref"
        | "closure_stack" | "tuple_stack" | "load" => Some(Vec::new()),
        "brif" if parts.len() >= 4 => Some(vec![1]),
        "ret" if parts.len() >= 2 => Some(vec![1]),
        "ret2" if parts.len() >= 3 => Some(vec![1, 2]),
        "store" if parts.len() >= 3 => Some(vec![2]),
        "sstore" if parts.len() >= 4 => Some(vec![1, 3]),
        "bnot" | "optflag" if parts.len() >= 3 => Some(vec![2]),
        "optval" if parts.len() == 5 => Some(vec![2]),
        "field" if parts.len() >= 4 => Some(vec![2]),
        "band" | "bor" | "bxor" | "shl" | "shr" | "and" | "or" | "fadd" | "fsub" | "fmul"
        | "fdiv" | "add" | "sub" | "mul" | "div" | "mod" | "addc" | "subc" | "mulc" | "uaddc"
        | "usubc" | "umulc" | "addnsw" | "udiv" | "urem" | "ult" | "ugt" | "ulte" | "ugte"
        | "eq" | "neq" | "lt" | "gt" | "lte" | "gte" | "concat"
            if parts.len() >= 4 =>
        {
            Some(vec![2, 3])
        }
        "concatn" if parts.len() >= 4 => Some((3..parts.len()).collect()),
        "appendn" if parts.len() >= 5 => Some((3..parts.len()).collect()),
        "salloc" if parts.len() >= 4 => {
            let nargs: usize = parts[3].parse().ok()?;
            if parts.len() < 4 + nargs {
                return None;
            }
            Some((4..4 + nargs).collect())
        }
        "call" if parts.len() >= 5 => {
            let nargs: usize = parts[4].parse().ok()?;
            if parts.len() < 5 + nargs {
                return None;
            }
            Some((5..5 + nargs).collect())
        }
        "callc" | "calli" if parts.len() >= 5 => {
            let nargs: usize = parts[4].parse().ok()?;
            if parts.len() < 5 + nargs {
                return None;
            }
            let mut out = Vec::with_capacity(1 + nargs);
            out.push(2);
            out.extend(5..5 + nargs);
            Some(out)
        }
        "rcall" if parts.len() >= 6 => {
            let nargs: usize = parts[5].parse().ok()?;
            if parts.len() < 6 + nargs {
                return None;
            }
            Some((6..6 + nargs).collect())
        }
        _ => None,
    }
}

/// True when `f` has at least one parameter (`__closure`) and uses it ONLY as
/// argument 0 of `pith_closure_get_env` (never stores, returns, retains, or
/// forwards the closure pointer anywhere).
fn is_env_only_lambda(f: &IrFunction<'_>) -> bool {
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
            }
        }
        if parts[0] == "load" && parts.len() >= 3 && parts[2] == closure_param {
            let Ok(dst) = parts[1].parse::<usize>() else {
                return false;
            };
            env_regs.insert(dst);
        }
    }

    // Ensure registers in `env_regs` (other than 0) are single-def.
    let mut def_counts: HashMap<usize, usize> = HashMap::new();
    for parts in &parsed {
        for &di in inst_reg_def_indices(parts) {
            if let Some(Ok(r)) = parts.get(di).map(|t| t.parse::<usize>()) {
                *def_counts.entry(r).or_insert(0) += 1;
            }
        }
    }
    for &r in &env_regs {
        if r != 0 && def_counts.get(&r).copied() != Some(1) {
            return false;
        }
    }

    // Pass 2: every use of any register in `env_regs` must be ONLY arg 0 of
    // `call _ pith_closure_get_env _ 2 <env_reg> <slot_reg>`.
    for parts in &parsed {
        if parts.is_empty() || is_comment_or_meta(parts[0]) {
            continue;
        }
        // Reject legacy local call through closure_param.
        if parts[0] == "call" && parts.get(2) == Some(&closure_param) {
            return false;
        }
        let Some(uses) = inst_reg_use_indices(parts) else {
            return false;
        };
        for ui in uses {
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
fn analyze_inline_candidate(
    f: &IrFunction<'_>,
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
    struct_names: &HashSet<String>,
) -> Option<(InlineClosureCallee, bool, Vec<String>)> {
    if f.name == "main"
        || f.name.starts_with(INIT_GLOBALS)
        || f.name.starts_with(INIT_GLOBALS_PREFIX)
        || f.name.contains(CC_REGISTER_TRACERS)
        || !is_single_i64_retkind(f.retkind)
        || f.retkind == "float"
        || f.retkind == "string"
    {
        return None;
    }
    // Skip functions with float parameters so float-kind inference stays exact.
    if f.param_kinds.iter().any(|k| k == "float") {
        return None;
    }
    // Zero-allocation pre-scan: bail out before allocating any `Vec<String>` or
    // `HashMap` on non-straight-line, oversized, or closure-irrelevant functions.
    {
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
                return None;
            }
            match op {
                "label" | "jmp" | "brif" | "ret2" | "fconst" | "fadd" | "fsub" | "fmul"
                | "fdiv" => return None,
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
                            return None;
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
                return None;
            }
        }
        if !saw_ret || !maybe_relevant {
            return None;
        }
    }
    let param_set: HashSet<&str> = f.params.iter().map(String::as_str).collect();
    // Skip if any param duplicates another or shadows a global/struct.
    if param_set.len() != f.params.len() {
        return None;
    }
    for p in &f.params {
        if global_data.contains_key(p) || p.starts_with("__g_") || struct_names.contains(p) {
            return None;
        }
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
            "label" | "jmp" | "brif" | "ret2" => return None,
            "ret" => {
                if parts.len() != 2 {
                    return None;
                }
                ret_reg = Some(parts[1].parse::<usize>().ok()?);
                continue;
            }
            // Reject float-typed instructions to avoid subtle untyped float propagation.
            "fconst" | "fadd" | "fsub" | "fmul" | "fdiv" => return None,
            _ => {}
        }
        // Validate instruction syntax is fully understood by our renamer.
        inst_reg_use_indices(&parts)?;
        if parts[0] == "closure_ref" || parts[0] == "closure_stack" || parts[0] == "callc" {
            has_closure_op = true;
        }
        if parts[0] == "store" && parts.len() >= 3 {
            written_vars.insert(parts[1]);
            local_vars.insert(parts[1]);
        } else if parts[0] == "load" && parts.len() >= 3 {
            local_vars.insert(parts[2]);
        } else if parts[0] == "call" && parts.len() >= 5 {
            let target = parts[2];
            if target == f.name {
                // Direct recursion.
                return None;
            }
            if param_set.contains(target) {
                // Legacy local-slot call through parameter.
                return None;
            }
            if !called_targets.iter().any(|t| t == target) {
                called_targets.push(target.to_string());
            }
            if declared_funcs.contains_key(target) {
                called_user_fns.push(target.to_string());
            }
        } else if parts[0] == "rcall" && parts.len() >= 6 {
            let target = parts[3];
            if target == f.name || param_set.contains(target) {
                return None;
            }
            if !called_targets.iter().any(|t| t == target) {
                called_targets.push(target.to_string());
            }
            if declared_funcs.contains_key(target) {
                called_user_fns.push(target.to_string());
            }
        }
        insts.push(parts.iter().map(|s| (*s).to_string()).collect());
        if insts.len() > MAX_INLINE_BODY_INSTS {
            return None;
        }
    }

    let ret_reg = ret_reg?;

    // Reject if any `call` or `rcall` targets a local variable (legacy local closure call).
    for parts in &insts {
        if parts[0] == "call" && parts.len() >= 5 {
            let target = parts[2].as_str();
            if local_vars.contains(target) && !declared_funcs.contains_key(target) {
                return None;
            }
        } else if parts[0] == "rcall" && parts.len() >= 6 {
            let target = parts[3].as_str();
            if local_vars.contains(target) && !declared_funcs.contains_key(target) {
                return None;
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

    // Ensure no mutated parameter is also read via its implicit parameter
    // register `0..nparams` without being defined inside the body.
    for (pi, &ro) in param_readonly.iter().enumerate() {
        if !ro && !reg_defs.contains_key(&pi) {
            for parts in &insts {
                let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
                if let Some(uses) = inst_reg_use_indices(&refs) {
                    if uses.iter().any(|&ui| refs[ui].parse::<usize>().ok() == Some(pi)) {
                        return None;
                    }
                }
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
        },
        has_closure_op,
        called_user_fns,
    ))
}

/// Step 1: Inline calls to `ctx.inline_callees` inside one caller function.
fn inline_closure_calls(
    body: &[&str],
    func_name: &str,
    param_names: &[String],
    ctx: &ClosureOptCtx,
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
    struct_names: &HashSet<String>,
) -> Option<Vec<String>> {
    // Zero-allocation fast pre-scan: skip cloning/tokenizing the 99%+ of
    // functions that never call any candidate in `ctx.inline_callees`.
    let has_candidate_call = body.iter().any(|line| {
        let mut it = line.split_whitespace();
        if it.next() != Some("call") {
            return false;
        }
        let _dst = it.next();
        match it.next() {
            Some(target) => target != func_name && ctx.inline_callees.contains_key(target),
            None => false,
        }
    });
    if !has_candidate_call {
        return None;
    }

    let mut lines: Vec<String> = body.iter().map(|s| (*s).to_string()).collect();
    let mut changed_any = false;
    let mut site_counter: usize = 0;

    // Collect caller local/param names to prevent accidentally inlining when a
    // local shadows a function name or an inner call target.
    let mut caller_locals: HashSet<String> = param_names.iter().cloned().collect();
    for line in &lines {
        let mut it = line.split_whitespace();
        if it.next() == Some("store") {
            if let Some(v) = it.next() {
                caller_locals.insert(v.to_string());
            }
        }
    }

    let mut next_reg = max_reg_in_lines(&lines).saturating_add(1).max(param_names.len() + 1);

    for _round in 0..MAX_INLINE_ROUNDS {
        if site_counter >= MAX_INLINE_SITES_PER_CALLER {
            break;
        }
        let mut round_changed = false;
        let mut out: Vec<String> = Vec::with_capacity(lines.len());

        for line in &lines {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if site_counter < MAX_INLINE_SITES_PER_CALLER
                && parts.len() >= 5
                && parts[0] == "call"
                && parts[3] != "void"
                && parts[3] != "float"
                && parts[3] != "string"
            {
                let callee_name = parts[2];
                if callee_name != func_name
                    && !caller_locals.contains(callee_name)
                    && !global_data.contains_key(callee_name)
                {
                    if let Some(callee) = ctx.inline_callees.get(callee_name) {
                        if !callee
                            .called_targets
                            .iter()
                            .any(|t| caller_locals.contains(t.as_str()))
                        {
                            if let (Ok(caller_dst), Ok(nargs)) =
                                (parts[1].parse::<usize>(), parts[4].parse::<usize>())
                            {
                                if nargs == callee.params.len() && parts.len() == 5 + nargs {
                                    let call_args: Option<Vec<usize>> = parts[5..5 + nargs]
                                        .iter()
                                        .map(|t| t.parse::<usize>().ok())
                                        .collect();
                                    if let Some(call_args) = call_args {
                                        expand_inline_callee(
                                            callee,
                                            caller_dst,
                                            &call_args,
                                            site_counter,
                                            &mut next_reg,
                                            declared_funcs,
                                            global_data,
                                            struct_names,
                                            &mut out,
                                        );
                                        site_counter += 1;
                                        round_changed = true;
                                        changed_any = true;
                                        continue;
                                    }
                                }
                            }
                        }
                    }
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

#[allow(clippy::too_many_arguments)]
fn expand_inline_callee(
    callee: &InlineClosureCallee,
    caller_dst: usize,
    call_args: &[usize],
    site: usize,
    next_reg: &mut usize,
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
    struct_names: &HashSet<String>,
    out: &mut Vec<String>,
) {
    let mut reg_map: HashMap<usize, usize> = HashMap::new();
    let mut param_index: HashMap<&str, usize> = HashMap::new();
    for (i, pname) in callee.params.iter().enumerate() {
        param_index.insert(pname.as_str(), i);
        if callee.param_readonly[i] {
            // Map implicit parameter register `i` directly to caller arg register.
            if !callee.reg_defs.contains_key(&i) {
                reg_map.insert(i, call_args[i]);
            }
        } else {
            out.push(format!("store __inl_{site}_{pname} {}", call_args[i]));
        }
    }

    // Decide whether `callee.ret_reg` can be remapped directly to `caller_dst`
    // (the common case when `ret_reg` is defined once by a callee instruction
    // and does not collide with any caller arg).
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
        if global_data.contains_key(name) || name.starts_with("__g_") {
            name.to_string()
        } else {
            format!("__inl_{site}_{name}")
        }
    };
    let map_load_var = |name: &str| -> String {
        if global_data.contains_key(name)
            || name.starts_with("__g_")
            || (struct_names.contains(name)
                && !callee.written_vars.contains(name)
                && !param_index.contains_key(name))
        {
            name.to_string()
        } else {
            format!("__inl_{site}_{name}")
        }
    };

    let _ = declared_funcs;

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
        // Remap variable names on `load` / `store`.
        if refs[0] == "load" && refs.len() >= 3 {
            new_parts[2] = map_load_var(refs[2]);
        } else if refs[0] == "store" && refs.len() >= 3 {
            new_parts[1] = map_store_var(refs[1]);
        }

        // Remap register uses FIRST (before allocating fresh defs if any self-ref).
        if let Some(uses) = inst_reg_use_indices(&refs) {
            for ui in uses {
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

        // Remap register definitions.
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
        let final_r = reg_map.get(&callee.ret_reg).copied().unwrap_or(callee.ret_reg);
        if final_r != caller_dst {
            out.push(format!("store __inl_{site}_ret {final_r}"));
            out.push(format!("load {caller_dst} __inl_{site}_ret"));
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
            for ui in uses {
                if let Ok(r) = parts[ui].parse::<usize>() {
                    max_r = max_r.max(r);
                }
            }
        }
    }
    max_r
}

/// Basic-block CFG built over tokenized Pith IR lines.
struct IrCfg {
    /// Block index owning each IR line (`None` for unreachable instructions
    /// sitting between a terminator and the next label).
    line_block: Vec<Option<usize>>,
    /// `(start_line, end_line_exclusive)` of active lines in each block.
    block_lines: Vec<Vec<usize>>,
    preds: Vec<Vec<usize>>,
    succs: Vec<Vec<usize>>,
}

impl IrCfg {
    fn build(parsed: &[Vec<&str>]) -> Option<Self> {
        let mut label_to_block: HashMap<&str, usize> = HashMap::new();
        // Block 0 is the entry block before the first label.
        let mut num_blocks = 1usize;
        for parts in parsed {
            if parts.len() >= 2 && parts[0] == "label" {
                label_to_block.insert(parts[1], num_blocks);
                num_blocks += 1;
                if num_blocks > MAX_CFG_BLOCKS {
                    return None;
                }
            }
        }

        let mut line_block: Vec<Option<usize>> = vec![None; parsed.len()];
        let mut block_lines: Vec<Vec<usize>> = vec![Vec::new(); num_blocks];
        let mut succs: Vec<Vec<usize>> = vec![Vec::new(); num_blocks];
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); num_blocks];

        let mut cur = 0usize;
        let mut terminated = false;

        let add_edge = |from: usize, to: usize, succs: &mut [Vec<usize>], preds: &mut [Vec<usize>]| {
            if !succs[from].contains(&to) {
                succs[from].push(to);
                preds[to].push(from);
            }
        };

        for (i, parts) in parsed.iter().enumerate() {
            if parts.is_empty() || is_comment_or_meta(parts[0]) {
                continue;
            }
            if parts[0] == "label" && parts.len() >= 2 {
                let next = *label_to_block.get(parts[1])?;
                if !terminated {
                    add_edge(cur, next, &mut succs, &mut preds);
                }
                cur = next;
                terminated = false;
                line_block[i] = Some(cur);
                continue;
            }
            if terminated {
                continue;
            }
            line_block[i] = Some(cur);
            block_lines[cur].push(i);
            match parts[0] {
                "jmp" if parts.len() >= 2 => {
                    if let Some(&target) = label_to_block.get(parts[1]) {
                        add_edge(cur, target, &mut succs, &mut preds);
                    }
                    terminated = true;
                }
                "brif" if parts.len() >= 4 => {
                    if let Some(&t) = label_to_block.get(parts[2]) {
                        add_edge(cur, t, &mut succs, &mut preds);
                    }
                    if let Some(&e) = label_to_block.get(parts[3]) {
                        add_edge(cur, e, &mut succs, &mut preds);
                    }
                    terminated = true;
                }
                "ret" | "ret2" => {
                    terminated = true;
                }
                _ => {}
            }
        }

        Some(Self {
            line_block,
            block_lines,
            preds,
            succs,
        })
    }

    /// Compute reachable blocks and dominator bitsets (one `Vec<u64>` per block).
    fn compute_dominators(&self) -> (Vec<bool>, Vec<Vec<u64>>) {
        let n = self.block_lines.len();
        let words = n.div_ceil(64);
        let mut reachable = vec![false; n];
        let mut stack = vec![0usize];
        reachable[0] = true;
        while let Some(b) = stack.pop() {
            for &s in &self.succs[b] {
                if !reachable[s] {
                    reachable[s] = true;
                    stack.push(s);
                }
            }
        }

        let mut all_ones = vec![!0u64; words];
        if n % 64 != 0 {
            all_ones[words - 1] = (1u64 << (n % 64)) - 1;
        }
        let mut dom: Vec<Vec<u64>> = vec![all_ones; n];
        dom[0] = vec![0u64; words];
        dom[0][0] = 1;

        let mut changed = true;
        while changed {
            changed = false;
            for b in 1..n {
                if !reachable[b] {
                    continue;
                }
                let mut new_dom = vec![!0u64; words];
                let mut any_pred = false;
                for &p in &self.preds[b] {
                    if !reachable[p] {
                        continue;
                    }
                    any_pred = true;
                    for w in 0..words {
                        new_dom[w] &= dom[p][w];
                    }
                }
                if !any_pred {
                    continue;
                }
                new_dom[b / 64] |= 1u64 << (b % 64);
                if new_dom != dom[b] {
                    dom[b] = new_dom;
                    changed = true;
                }
            }
        }
        (reachable, dom)
    }

    fn dominates(dom: &[Vec<u64>], a: usize, b: usize) -> bool {
        (dom[b][a / 64] & (1u64 << (a % 64))) != 0
    }
}

/// Step 2: Promote provably non-escaping, uncounted `closure_ref`s to
/// `closure_stack`, removing their redundant `pith_closure_release` calls,
/// release-only loads, and dominated prologue zero-stores.
fn promote_nonescaping_closures(
    body: &[&str],
    param_names: &[String],
    ctx: &ClosureOptCtx,
    global_data: &HashMap<String, DataId>,
) -> Option<Vec<String>> {
    let parsed: Vec<Vec<&str>> = body
        .iter()
        .map(|l| l.split_whitespace().collect())
        .collect();
    let cfg = IrCfg::build(&parsed)?;
    let (reachable, dom) = cfg.compute_dominators();

    let param_set: HashSet<&str> = param_names.iter().map(String::as_str).collect();

    let mut reg_defs: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut reg_uses: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut iconst_vals: HashMap<usize, i64> = HashMap::new();
    let mut var_stores: HashMap<&str, Vec<(usize, Option<usize>)>> = HashMap::new();
    let mut var_loads: HashMap<&str, Vec<(usize, usize)>> = HashMap::new();
    let mut closure_ref_sites: Vec<(usize, usize, &str)> = Vec::new();

    for (i, parts) in parsed.iter().enumerate() {
        if parts.is_empty() || is_comment_or_meta(parts[0]) {
            continue;
        }
        for &di in inst_reg_def_indices(parts) {
            if let Some(Ok(r)) = parts.get(di).map(|t| t.parse::<usize>()) {
                reg_defs.entry(r).or_default().push(i);
            }
        }
        let Some(uses) = inst_reg_use_indices(parts) else {
            return None;
        };
        for ui in uses {
            if let Ok(r) = parts[ui].parse::<usize>() {
                reg_uses.entry(r).or_default().push(i);
            }
        }
        match parts[0] {
            "iconst" if parts.len() >= 3 => {
                if let (Ok(r), Ok(v)) = (parts[1].parse::<usize>(), parts[2].parse::<i64>()) {
                    iconst_vals.insert(r, v);
                }
            }
            "store" if parts.len() >= 3 => {
                var_stores
                    .entry(parts[1])
                    .or_default()
                    .push((i, parts[2].parse::<usize>().ok()));
            }
            "load" if parts.len() >= 3 => {
                if let Ok(dst) = parts[1].parse::<usize>() {
                    var_loads.entry(parts[2]).or_default().push((i, dst));
                }
            }
            "closure_ref" if parts.len() == 3 => {
                if let Ok(dst) = parts[1].parse::<usize>() {
                    closure_ref_sites.push((i, dst, parts[2]));
                }
            }
            _ => {}
        }
    }

    // Keep only single-def `iconst` registers.
    iconst_vals.retain(|r, _| reg_defs.get(r).is_some_and(|d| d.len() == 1));

    let mut promote_lines: HashMap<usize, String> = HashMap::new();
    let mut delete_lines: HashSet<usize> = HashSet::new();

    'candidate: for (def_line, r_def, target_fn) in closure_ref_sites {
        let Some(def_block) = cfg.line_block[def_line] else {
            continue;
        };
        if !reachable[def_block] {
            continue;
        }
        if reg_defs.get(&r_def).is_none_or(|d| d.len() != 1) {
            continue;
        }
        if !ctx.env_only_lambdas.contains(target_fn) {
            continue;
        }

        // Expand closed value group `(group_regs, group_vars)`.
        let mut group_regs: HashSet<usize> = HashSet::new();
        let mut group_vars: HashSet<&str> = HashSet::new();
        group_regs.insert(r_def);
        loop {
            let mut grew = false;
            let regs_snapshot: Vec<usize> = group_regs.iter().copied().collect();
            for r in regs_snapshot {
                if let Some(use_lines) = reg_uses.get(&r) {
                    for &ul in use_lines {
                        let p = &parsed[ul];
                        if p[0] == "store" && p.len() >= 3 && p[2].parse::<usize>().ok() == Some(r)
                        {
                            if group_vars.insert(p[1]) {
                                grew = true;
                            }
                        }
                    }
                }
            }
            let vars_snapshot: Vec<&str> = group_vars.iter().copied().collect();
            for v in vars_snapshot {
                if let Some(loads) = var_loads.get(v) {
                    for &(_, dst) in loads {
                        if group_regs.insert(dst) {
                            grew = true;
                        }
                    }
                }
            }
            if !grew {
                break;
            }
        }

        // Enforce at most one local variable so two distinct live instances
        // from the same stack slot can never coexist (e.g., `prev = cur`).
        if group_vars.len() > 1 {
            continue;
        }
        let sole_var: Option<&str> = group_vars.iter().copied().next();

        // Every register in the group must be single-def.
        for &r in &group_regs {
            if reg_defs.get(&r).is_none_or(|d| d.len() != 1) {
                continue 'candidate;
            }
        }

        // If stored in a local variable `v`, verify `v` is private and every
        // store to `v` stores either `r_def` or `iconst 0` (prologue zero-init).
        let mut zero_store_lines: Vec<usize> = Vec::new();
        let mut def_store_line: Option<usize> = None;
        if let Some(v) = sole_var {
            if param_set.contains(v) || global_data.contains_key(v) || v.starts_with("__g_") {
                continue;
            }
            let Some(stores) = var_stores.get(v) else {
                continue;
            };
            for &(sl, src_opt) in stores {
                let Some(src) = src_opt else {
                    continue 'candidate;
                };
                if src == r_def {
                    if def_store_line.is_some() {
                        // Multiple stores of `r_def`: bail conservatively.
                        continue 'candidate;
                    }
                    def_store_line = Some(sl);
                } else if iconst_vals.get(&src) == Some(&0) {
                    zero_store_lines.push(sl);
                } else {
                    // `v` may receive a heap/unknown closure on another path.
                    continue 'candidate;
                }
            }
            let Some(sl) = def_store_line else {
                continue;
            };
            // `store v r_def` must sit in the same basic block after `def_line`.
            if cfg.line_block[sl] != Some(def_block) || sl <= def_line {
                continue;
            }
        }

        // Verify every use of every register in `group_regs` is non-escaping
        // and carries no counted captures (`pith_closure_set_env_rc` fails here).
        let mut release_lines: Vec<usize> = Vec::new();
        for &r in &group_regs {
            let Some(uses) = reg_uses.get(&r) else {
                continue;
            };
            for &ul in uses {
                let p = &parsed[ul];
                let ok = match p[0] {
                    "store" if p.len() >= 3 => {
                        p[2].parse::<usize>().ok() == Some(r) && sole_var == Some(p[1])
                    }
                    "call" if p.len() == 8 && p[2] == "pith_closure_set_env" && p[4] == "3" => {
                        let c_arg = p[5].parse::<usize>().ok();
                        let slot_r = p[6].parse::<usize>().ok();
                        let val_arg = p[7].parse::<usize>().ok();
                        c_arg == Some(r)
                            && slot_r != Some(r)
                            && val_arg != Some(r)
                            && slot_r
                                .and_then(|sr| iconst_vals.get(&sr).copied())
                                .is_some_and(|s| (0..MAX_STACK_ENV_SLOTS).contains(&s))
                    }
                    "call" if p.len() == 7 && p[2] == "pith_closure_get_env" && p[4] == "2" => {
                        p[5].parse::<usize>().ok() == Some(r)
                            && p[6].parse::<usize>().ok() != Some(r)
                    }
                    "call" if p.len() == 6 && p[2] == "pith_closure_release" && p[4] == "1" => {
                        let dst_unused = p[1]
                            .parse::<usize>()
                            .ok()
                            .is_some_and(|d| reg_uses.get(&d).is_none_or(Vec::is_empty));
                        if p[5].parse::<usize>().ok() == Some(r) && dst_unused {
                            release_lines.push(ul);
                            true
                        } else {
                            false
                        }
                    }
                    "call" if p.len() >= 6 && p[2] == target_fn => {
                        let nargs_ok = p[4].parse::<usize>().is_ok_and(|n| n >= 1 && p.len() == 5 + n);
                        nargs_ok
                            && p[5].parse::<usize>().ok() == Some(r)
                            && p[6..].iter().all(|a| a.parse::<usize>().ok() != Some(r))
                    }
                    "callc" if p.len() >= 5 => {
                        p[2].parse::<usize>().ok() == Some(r)
                            && p[5..].iter().all(|a| a.parse::<usize>().ok() != Some(r))
                    }
                    _ => false,
                };
                if !ok {
                    continue 'candidate;
                }
            }
        }

        let release_set: HashSet<usize> = release_lines.iter().copied().collect();

        // Identify release-only loads (`load r v` whose ONLY use is a deleted
        // `pith_closure_release`).
        let mut dead_load_lines: Vec<usize> = Vec::new();
        let mut dead_regs: HashSet<usize> = HashSet::new();
        if let Some(v) = sole_var {
            let Some(store_line) = def_store_line else {
                continue 'candidate;
            };
            if let Some(loads) = var_loads.get(v) {
                for &(ll, dst) in loads {
                    let uses = reg_uses.get(&dst);
                    let only_release = uses.is_none_or(|u| u.iter().all(|l| release_set.contains(l)));
                    if only_release {
                        dead_load_lines.push(ll);
                        dead_regs.insert(dst);
                        continue;
                    }
                    // Non-dead load: must be strictly dominated by `store_line`
                    // so `v` is never read as `0` or from a previous loop pass.
                    let Some(lb) = cfg.line_block[ll] else {
                        // Unreachable non-release load: leave unpromoted.
                        continue 'candidate;
                    };
                    if !reachable[lb] {
                        continue;
                    }
                    let dominated = if lb == def_block {
                        ll > store_line
                    } else {
                        IrCfg::dominates(&dom, def_block, lb)
                    };
                    if !dominated {
                        continue 'candidate;
                    }
                    // Every live use of `dst` must stay within the same block
                    // (never crossing a re-execution of `def_line`).
                    if let Some(u_lines) = uses {
                        for &ul in u_lines {
                            if release_set.contains(&ul) {
                                continue;
                            }
                            if cfg.line_block[ul] != Some(lb) || ul <= ll {
                                continue 'candidate;
                            }
                        }
                    }
                }
            }
        } else {
            // Register-only closure (no local variable): ensure every live use
            // is in the same block or a block dominated by `def_block` without
            // re-entering `def_block` (single-def SSA in `def_block` guarantees
            // `r_def` is never used before `def_line` within `def_block`).
            if let Some(uses) = reg_uses.get(&r_def) {
                for &ul in uses {
                    if release_set.contains(&ul) {
                        continue;
                    }
                    let Some(ub) = cfg.line_block[ul] else {
                        continue 'candidate;
                    };
                    if !reachable[ub] {
                        continue;
                    }
                    let dominated = if ub == def_block {
                        ul > def_line
                    } else {
                        IrCfg::dominates(&dom, def_block, ub)
                    };
                    if !dominated {
                        continue 'candidate;
                    }
                }
            }
        }

        // All soundness checks passed! Schedule rewrites.
        promote_lines.insert(def_line, format!("closure_stack {r_def} {target_fn}"));
        for l in release_lines {
            delete_lines.insert(l);
        }
        for l in dead_load_lines {
            delete_lines.insert(l);
        }
        for l in zero_store_lines {
            delete_lines.insert(l);
        }
        let _ = dead_regs;
    }

    if promote_lines.is_empty() {
        return None;
    }

    let mut out = Vec::with_capacity(body.len());
    for (i, &line) in body.iter().enumerate() {
        if delete_lines.contains(&i) {
            continue;
        }
        if let Some(replacement) = promote_lines.get(&i) {
            out.push(replacement.clone());
        } else {
            out.push(line.to_string());
        }
    }
    Some(out)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClosureFact<'a> {
    Known(&'a str),
    Bottom,
}

/// Step 3: Forward CFG must-analysis to devirtualize `callc` sites whose
/// closure register is proven to hold a single non-null target function.
fn devirtualize_known_callc<'a>(
    body: &[&'a str],
    param_names: &[String],
    ctx: &ClosureOptCtx,
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
) -> Option<Vec<String>> {
    let parsed: Vec<Vec<&'a str>> = body
        .iter()
        .map(|l| l.split_whitespace().collect())
        .collect();
    let cfg = IrCfg::build(&parsed)?;

    let mut reg_def_counts: HashMap<usize, usize> = HashMap::new();
    let mut single_def_closures: HashMap<usize, &str> = HashMap::new();
    let mut local_vars: HashSet<&str> = param_names.iter().map(String::as_str).collect();

    for parts in &parsed {
        if parts.is_empty() || is_comment_or_meta(parts[0]) {
            continue;
        }
        for &di in inst_reg_def_indices(parts) {
            if let Some(Ok(r)) = parts.get(di).map(|t| t.parse::<usize>()) {
                *reg_def_counts.entry(r).or_insert(0) += 1;
            }
        }
        if (parts[0] == "closure_ref" || parts[0] == "closure_stack") && parts.len() == 3 {
            if let Ok(r) = parts[1].parse::<usize>() {
                single_def_closures.insert(r, parts[2]);
            }
        } else if parts[0] == "store" && parts.len() >= 3 {
            local_vars.insert(parts[1]);
        }
    }
    single_def_closures.retain(|r, _| reg_def_counts.get(r).copied() == Some(1));
    if single_def_closures.is_empty() {
        return None;
    }

    let n = cfg.block_lines.len();
    let mut reachable = vec![false; n];
    let mut stack = vec![0usize];
    reachable[0] = true;
    while let Some(b) = stack.pop() {
        for &s in &cfg.succs[b] {
            if !reachable[s] {
                reachable[s] = true;
                stack.push(s);
            }
        }
    }

    // Per-block incoming and outgoing variable maps (`None` = Top / unvisited;
    // missing key inside `Some(map)` = Bottom).
    let mut block_in: Vec<Option<HashMap<&'a str, ClosureFact<'a>>>> = vec![None; n];
    let mut block_out: Vec<Option<HashMap<&'a str, ClosureFact<'a>>>> = vec![None; n];
    block_in[0] = Some(HashMap::new());

    let transfer = |block: usize,
                    in_vars: &HashMap<&'a str, ClosureFact<'a>>,
                    rewrites: Option<&mut HashMap<usize, String>>|
     -> HashMap<&'a str, ClosureFact<'a>> {
        let mut vars = in_vars.clone();
        let mut regs: HashMap<usize, ClosureFact<'a>> = single_def_closures
            .iter()
            .map(|(&r, &f)| (r, ClosureFact::Known(f)))
            .collect();
        let mut rewrites = rewrites;
        for &line_idx in &cfg.block_lines[block] {
            let p = &parsed[line_idx];
            match p[0] {
                "closure_ref" | "closure_stack" if p.len() == 3 => {
                    if let Ok(r) = p[1].parse::<usize>() {
                        regs.insert(r, ClosureFact::Known(p[2]));
                    }
                }
                "load" if p.len() >= 3 => {
                    if let Ok(r) = p[1].parse::<usize>() {
                        let fact = vars.get(p[2]).copied().unwrap_or(ClosureFact::Bottom);
                        regs.insert(r, fact);
                    }
                }
                "store" if p.len() >= 3 => {
                    let var = p[1];
                    if !global_data.contains_key(var) && !var.starts_with("__g_") {
                        let fact = p[2]
                            .parse::<usize>()
                            .ok()
                            .and_then(|r| regs.get(&r).copied())
                            .unwrap_or(ClosureFact::Bottom);
                        if fact == ClosureFact::Bottom {
                            vars.remove(var);
                        } else {
                            vars.insert(var, fact);
                        }
                    }
                }
                "callc" if p.len() >= 5 => {
                    if let Some(ref mut rw) = rewrites {
                        if let (Ok(cls_r), Ok(nargs)) =
                            (p[2].parse::<usize>(), p[4].parse::<usize>())
                        {
                            let retkind = p[3];
                            if retkind != "void" && p.len() == 5 + nargs {
                                if let Some(ClosureFact::Known(target)) = regs.get(&cls_r).copied()
                                {
                                    if ctx.direct_call_targets.get(target).copied()
                                        == Some(1 + nargs)
                                        && declared_funcs.contains_key(target)
                                        && !local_vars.contains(target)
                                        && !global_data.contains_key(target)
                                    {
                                        let mut direct = format!(
                                            "call {} {} {} {} {}",
                                            p[1],
                                            target,
                                            retkind,
                                            1 + nargs,
                                            p[2]
                                        );
                                        for arg in &p[5..5 + nargs] {
                                            direct.push(' ');
                                            direct.push_str(arg);
                                        }
                                        rw.insert(line_idx, direct);
                                    }
                                }
                            }
                        }
                    }
                    if let Ok(dst) = p[1].parse::<usize>() {
                        regs.insert(dst, ClosureFact::Bottom);
                    }
                }
                _ => {
                    for &di in inst_reg_def_indices(p) {
                        if let Some(Ok(r)) = p.get(di).map(|t| t.parse::<usize>()) {
                            regs.insert(r, ClosureFact::Bottom);
                        }
                    }
                }
            }
        }
        vars
    };

    // Kildall fixed-point iteration over reachable blocks.
    let mut changed = true;
    while changed {
        changed = false;
        for b in 0..n {
            if !reachable[b] {
                continue;
            }
            if b > 0 {
                let mut merged: Option<HashMap<&str, ClosureFact<'_>>> = None;
                for &p in &cfg.preds[b] {
                    if !reachable[p] {
                        continue;
                    }
                    let Some(ref pout) = block_out[p] else {
                        continue;
                    };
                    match &mut merged {
                        None => merged = Some(pout.clone()),
                        Some(acc) => {
                            acc.retain(|k, v| pout.get(k) == Some(v));
                        }
                    }
                }
                if let Some(m) = merged {
                    if block_in[b].as_ref() != Some(&m) {
                        block_in[b] = Some(m);
                    }
                }
            }
            if let Some(ref inv) = block_in[b] {
                let outv = transfer(b, inv, None);
                if block_out[b].as_ref() != Some(&outv) {
                    block_out[b] = Some(outv);
                    changed = true;
                }
            }
        }
    }

    let mut rewrites: HashMap<usize, String> = HashMap::new();
    for b in 0..n {
        if !reachable[b] {
            continue;
        }
        if let Some(ref inv) = block_in[b] {
            let _ = transfer(b, inv, Some(&mut rewrites));
        }
    }

    if rewrites.is_empty() {
        return None;
    }

    let mut out = Vec::with_capacity(body.len());
    for (i, &line) in body.iter().enumerate() {
        if let Some(replacement) = rewrites.remove(&i) {
            out.push(replacement);
        } else {
            out.push(line.to_string());
        }
    }
    Some(out)
}

/// Step 4: Inline direct calls `call dst __lambda_K retkind nargs cls_reg args...`
/// when `cls_reg` comes from a `closure_stack` in this function and `__lambda_K`
/// is a tiny straight-line env-only lambda.
fn inline_stack_lambda_calls(
    body: &[&str],
    func_name: &str,
    param_names: &[String],
    ctx: &ClosureOptCtx,
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
    struct_names: &HashSet<String>,
) -> Option<Vec<String>> {
    let parsed: Vec<Vec<&str>> = body
        .iter()
        .map(|l| l.split_whitespace().collect())
        .collect();

    // Find registers/vars originating from `closure_stack` in this function.
    let mut stack_regs: HashSet<usize> = HashSet::new();
    let mut stack_vars: HashSet<&str> = HashSet::new();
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
        return None;
    }
    // Single-source locals bound exclusively to a `closure_stack` register.
    let mut var_state: HashMap<&str, bool> = HashMap::new();
    for p in &parsed {
        if p.len() >= 3 && p[0] == "store" {
            let var = p[1];
            let is_stack = p[2]
                .parse::<usize>()
                .ok()
                .is_some_and(|r| stack_regs.contains(&r));
            let entry = var_state.entry(var).or_insert(true);
            if !is_stack {
                *entry = false;
            }
        }
    }
    for (v, ok) in var_state {
        if ok && !global_data.contains_key(v) && !v.starts_with("__g_") {
            stack_vars.insert(v);
        }
    }
    for p in &parsed {
        if p.len() >= 3 && p[0] == "load" && stack_vars.contains(p[2]) {
            if let Ok(r) = p[1].parse::<usize>() {
                stack_regs.insert(r);
            }
        }
    }

    let lines: Vec<String> = body.iter().map(|s| (*s).to_string()).collect();
    let mut next_reg = max_reg_in_lines(&lines)
        .saturating_add(1)
        .max(param_names.len() + 1);
    let mut site_counter: usize = 0;
    let mut changed = false;
    let mut out: Vec<String> = Vec::with_capacity(lines.len());

    for line in &lines {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if site_counter < MAX_INLINE_SITES_PER_CALLER
            && parts.len() >= 6
            && parts[0] == "call"
            && parts[3] != "void"
            && parts[3] != "float"
            && parts[3] != "string"
        {
            let callee_name = parts[2];
            if callee_name != func_name
                && !caller_locals.contains(callee_name)
                && !global_data.contains_key(callee_name)
            {
                if let Some(callee) = ctx.inline_lambdas.get(callee_name) {
                    if !callee
                        .called_targets
                        .iter()
                        .any(|t| caller_locals.contains(t.as_str()))
                    {
                        if let (Ok(caller_dst), Ok(nargs)) =
                            (parts[1].parse::<usize>(), parts[4].parse::<usize>())
                        {
                            if nargs == callee.params.len()
                                && nargs >= 1
                                && parts.len() == 5 + nargs
                                && parts[5]
                                    .parse::<usize>()
                                    .ok()
                                    .is_some_and(|cls_r| stack_regs.contains(&cls_r))
                            {
                                let call_args: Option<Vec<usize>> = parts[5..5 + nargs]
                                    .iter()
                                    .map(|t| t.parse::<usize>().ok())
                                    .collect();
                                if let Some(call_args) = call_args {
                                    expand_inline_callee(
                                        callee,
                                        caller_dst,
                                        &call_args,
                                        1000 + site_counter,
                                        &mut next_reg,
                                        declared_funcs,
                                        global_data,
                                        struct_names,
                                        &mut out,
                                    );
                                    site_counter += 1;
                                    changed = true;
                                    continue;
                                }
                            }
                        }
                    }
                }
            }
        }
        out.push(line.clone());
    }

    changed.then_some(out)
}

/// Step 5: Scalar-replace `closure_stack` instances whose only remaining uses
/// are `pith_closure_set_env` and dominated `pith_closure_get_env` (after all
/// calls to their lambda have been inlined), replacing each capture slot with
/// a private local variable `__cap_{def_line}_{slot}` and deleting the
/// `closure_stack` and its local binding completely.
fn forward_and_elim_stack_closures(
    body: &[&str],
    param_names: &[String],
    global_data: &HashMap<String, DataId>,
) -> Option<Vec<String>> {
    let parsed: Vec<Vec<&str>> = body
        .iter()
        .map(|l| l.split_whitespace().collect())
        .collect();
    let cfg = IrCfg::build(&parsed)?;
    let (reachable, dom) = cfg.compute_dominators();
    let param_set: HashSet<&str> = param_names.iter().map(String::as_str).collect();

    let mut reg_defs: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut reg_uses: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut iconst_vals: HashMap<usize, i64> = HashMap::new();
    let mut var_stores: HashMap<&str, Vec<(usize, Option<usize>)>> = HashMap::new();
    let mut var_loads: HashMap<&str, Vec<(usize, usize)>> = HashMap::new();
    let mut stack_sites: Vec<(usize, usize)> = Vec::new();

    for (i, parts) in parsed.iter().enumerate() {
        if parts.is_empty() || is_comment_or_meta(parts[0]) {
            continue;
        }
        for &di in inst_reg_def_indices(parts) {
            if let Some(Ok(r)) = parts.get(di).map(|t| t.parse::<usize>()) {
                reg_defs.entry(r).or_default().push(i);
            }
        }
        let Some(uses) = inst_reg_use_indices(parts) else {
            return None;
        };
        for ui in uses {
            if let Ok(r) = parts[ui].parse::<usize>() {
                reg_uses.entry(r).or_default().push(i);
            }
        }
        match parts[0] {
            "iconst" if parts.len() >= 3 => {
                if let (Ok(r), Ok(v)) = (parts[1].parse::<usize>(), parts[2].parse::<i64>()) {
                    iconst_vals.insert(r, v);
                }
            }
            "store" if parts.len() >= 3 => {
                var_stores
                    .entry(parts[1])
                    .or_default()
                    .push((i, parts[2].parse::<usize>().ok()));
            }
            "load" if parts.len() >= 3 => {
                if let Ok(dst) = parts[1].parse::<usize>() {
                    var_loads.entry(parts[2]).or_default().push((i, dst));
                }
            }
            "closure_stack" if parts.len() == 3 => {
                if let Ok(dst) = parts[1].parse::<usize>() {
                    stack_sites.push((i, dst));
                }
            }
            _ => {}
        }
    }
    iconst_vals.retain(|r, _| reg_defs.get(r).is_some_and(|d| d.len() == 1));

    let mut rewrites: HashMap<usize, String> = HashMap::new();
    let mut deletes: HashSet<usize> = HashSet::new();

    'site: for (def_line, r_def) in stack_sites {
        let Some(def_block) = cfg.line_block[def_line] else {
            continue;
        };
        if !reachable[def_block] || reg_defs.get(&r_def).is_none_or(|d| d.len() != 1) {
            continue;
        }

        let mut group_regs: HashSet<usize> = HashSet::new();
        let mut group_vars: HashSet<&str> = HashSet::new();
        group_regs.insert(r_def);
        loop {
            let mut grew = false;
            let snap: Vec<usize> = group_regs.iter().copied().collect();
            for r in snap {
                if let Some(uses) = reg_uses.get(&r) {
                    for &ul in uses {
                        let p = &parsed[ul];
                        if p[0] == "store" && p.len() >= 3 && p[2].parse::<usize>().ok() == Some(r)
                        {
                            if group_vars.insert(p[1]) {
                                grew = true;
                            }
                        }
                    }
                }
            }
            let vsnap: Vec<&str> = group_vars.iter().copied().collect();
            for v in vsnap {
                if let Some(loads) = var_loads.get(v) {
                    for &(_, dst) in loads {
                        if group_regs.insert(dst) {
                            grew = true;
                        }
                    }
                }
            }
            if !grew {
                break;
            }
        }

        if group_vars.len() > 1 {
            continue;
        }
        let sole_var = group_vars.iter().copied().next();
        for &r in &group_regs {
            if reg_defs.get(&r).is_none_or(|d| d.len() != 1) {
                continue 'site;
            }
        }

        let mut store_lines: Vec<usize> = Vec::new();
        let mut load_lines: Vec<usize> = Vec::new();
        if let Some(v) = sole_var {
            if param_set.contains(v) || global_data.contains_key(v) || v.starts_with("__g_") {
                continue;
            }
            let Some(stores) = var_stores.get(v) else {
                continue;
            };
            for &(sl, src_opt) in stores {
                if src_opt != Some(r_def) {
                    continue 'site;
                }
                store_lines.push(sl);
            }
            if store_lines.len() != 1 || cfg.line_block[store_lines[0]] != Some(def_block) {
                continue;
            }
            if let Some(loads) = var_loads.get(v) {
                for &(ll, _) in loads {
                    load_lines.push(ll);
                }
            }
        }

        // Collect all `set_env` (must be in `def_block`, at most one per slot)
        // and all `get_env` (must be dominated by that slot's `set_env`).
        let mut slot_set_line: HashMap<i64, (usize, usize)> = HashMap::new(); // slot -> (line, val_reg)
        let mut get_sites: Vec<(usize, usize, i64)> = Vec::new(); // (line, dst_reg, slot)

        for &r in &group_regs {
            let Some(uses) = reg_uses.get(&r) else {
                continue;
            };
            for &ul in uses {
                let p = &parsed[ul];
                match p[0] {
                    "store" if p.len() >= 3 && p[2].parse::<usize>().ok() == Some(r) => {
                        if sole_var != Some(p[1]) {
                            continue 'site;
                        }
                    }
                    "call" if p.len() == 8 && p[2] == "pith_closure_set_env" && p[4] == "3" => {
                        if r != r_def
                            || p[5].parse::<usize>().ok() != Some(r)
                            || cfg.line_block[ul] != Some(def_block)
                            || ul <= def_line
                        {
                            continue 'site;
                        }
                        let Some(slot) = p[6]
                            .parse::<usize>()
                            .ok()
                            .and_then(|sr| iconst_vals.get(&sr).copied())
                        else {
                            continue 'site;
                        };
                        let Some(val_r) = p[7].parse::<usize>().ok() else {
                            continue 'site;
                        };
                        if val_r == r || !(0..MAX_STACK_ENV_SLOTS).contains(&slot) {
                            continue 'site;
                        }
                        if slot_set_line.insert(slot, (ul, val_r)).is_some() {
                            continue 'site;
                        }
                    }
                    "call" if p.len() == 7 && p[2] == "pith_closure_get_env" && p[4] == "2" => {
                        if p[5].parse::<usize>().ok() != Some(r) {
                            continue 'site;
                        }
                        let Some(dst_r) = p[1].parse::<usize>().ok() else {
                            continue 'site;
                        };
                        let Some(slot) = p[6]
                            .parse::<usize>()
                            .ok()
                            .and_then(|sr| iconst_vals.get(&sr).copied())
                        else {
                            continue 'site;
                        };
                        get_sites.push((ul, dst_r, slot));
                    }
                    _ => {
                        // Any remaining call, callc, ret, etc. still needs the closure slot.
                        continue 'site;
                    }
                }
            }
        }

        // Verify every `get_env` reads a slot written in `def_block` and is
        // strictly dominated by its `set_env`.
        for &(gl, _, slot) in &get_sites {
            let Some(&(set_l, _)) = slot_set_line.get(&slot) else {
                continue 'site;
            };
            let Some(gb) = cfg.line_block[gl] else {
                continue 'site;
            };
            if !reachable[gb] {
                continue;
            }
            let dominated = if gb == def_block {
                gl > set_l
            } else {
                IrCfg::dominates(&dom, def_block, gb)
            };
            if !dominated {
                continue 'site;
            }
        }

        // Rewrite `set_env` -> `store __cap_{def_line}_{slot} val_r`,
        // `get_env` -> `load dst_r __cap_{def_line}_{slot}`, and remove the
        // `closure_stack` plus its local variable stores/loads!
        deletes.insert(def_line);
        for sl in store_lines {
            deletes.insert(sl);
        }
        for ll in load_lines {
            deletes.insert(ll);
        }
        for (&slot, &(set_l, val_r)) in &slot_set_line {
            rewrites.insert(set_l, format!("store __cap_{def_line}_{slot} {val_r}"));
        }
        for (gl, dst_r, slot) in get_sites {
            rewrites.insert(gl, format!("load {dst_r} __cap_{def_line}_{slot}"));
        }
    }

    if deletes.is_empty() && rewrites.is_empty() {
        return None;
    }

    let mut out = Vec::with_capacity(body.len());
    for (i, &line) in body.iter().enumerate() {
        if deletes.contains(&i) {
            continue;
        }
        if let Some(rep) = rewrites.remove(&i) {
            out.push(rep);
        } else {
            out.push(line.to_string());
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inlines_factory_and_hof_promotes_to_stack_and_devirtualizes() {
        let ir = "\
func __lambda_0 2 unknown
param __closure word
param x word
iconst 3 0
call 2 pith_closure_get_env unknown 2 0 3
store base 2
load 4 base
load 5 x
addc 6 4 5
ret 6
iconst 7 0
ret 7
endfunc
func make_adder 1 closure
param base word
closure_ref 1 __lambda_0
load 2 base
iconst 3 0
call 4 pith_closure_set_env void 3 1 3 2
ret 1
iconst 5 0
ret 5
endfunc
func apply_twice 2 int
param f word
param x word
load 2 x
load 4 f
callc 3 4 int 1 2
load 6 f
callc 5 6 int 1 3
ret 5
iconst 7 0
ret 7
endfunc
func bench 1 int
param n word
iconst 1 0
store add 1
iconst 2 0
store total 2
iconst 3 0
store i 3
label L0
load 4 i
load 5 n
lt 6 4 5
brif 6 L1 L2
label L1
load 7 add
load 8 i
call 9 make_adder closure 1 8
store add 9
call 10 pith_closure_release void 1 7
load 27 add
callc 26 27 int 1 8
load 33 add
call 35 apply_twice int 2 33 8
addc 36 26 35
store total 36
jmp L0
label L2
load 43 total
load 44 add
call 45 pith_closure_release void 1 44
ret 43
endfunc";
        let lines: Vec<&str> = ir.lines().collect();
        let funcs = super::super::super::ir::ir_functions(&lines);
        let mut declared: HashMap<String, FuncId> = HashMap::new();
        for (idx, f) in funcs.iter().enumerate() {
            declared.insert(f.name.to_string(), FuncId::from_u32(idx as u32));
        }
        let globals: HashMap<String, DataId> = HashMap::new();
        let structs: HashSet<String> = HashSet::new();
        let ctx = build_closure_opt_ctx(&funcs, &declared, &globals, &structs);

        assert!(ctx.inline_callees.contains_key("make_adder"));
        assert!(ctx.inline_callees.contains_key("apply_twice"));
        assert!(ctx.env_only_lambdas.contains("__lambda_0"));

        let bench = funcs.iter().find(|f| f.name == "bench").unwrap();
        let opt = optimize_closures(
            &bench.body,
            bench.name,
            &bench.params,
            &ctx,
            &declared,
            &globals,
            &structs,
        )
        .expect("expected bench to be optimized");
        let joined = opt.join("\n");
        assert!(!joined.contains("closure_ref"), "{joined}");
        assert!(!joined.contains("closure_stack"), "{joined}");
        assert!(!joined.contains("make_adder"), "{joined}");
        assert!(!joined.contains("apply_twice"), "{joined}");
        assert!(!joined.contains("__lambda_0"), "{joined}");
        assert!(!joined.contains("pith_closure_"), "{joined}");
        assert!(!joined.contains("callc "), "{joined}");
        assert_eq!(joined.matches("addc ").count(), 4, "{joined}");
    }

    #[test]
    fn keeps_heap_closure_when_capturing_counted_value_but_still_devirtualizes() {
        let ir = "\
func __lambda_0 2 unknown
param __closure word
param x word
iconst 3 0
call 2 pith_closure_get_env unknown 2 0 3
store tag 2
load 4 x
ret 4
endfunc
func make_tagged 1 closure
param s word
closure_ref 1 __lambda_0
load 2 s
iconst 3 0
iconst 4 1
call 5 pith_closure_set_env_rc void 4 1 3 2 4
ret 1
endfunc
func caller 1 int
param s word
iconst 1 0
store f 1
load 2 s
call 3 make_tagged closure 1 2
store f 3
iconst 4 7
load 5 f
callc 6 5 int 1 4
load 7 f
call 8 pith_closure_release void 1 7
ret 6
endfunc";
        let lines: Vec<&str> = ir.lines().collect();
        let funcs = super::super::super::ir::ir_functions(&lines);
        let mut declared: HashMap<String, FuncId> = HashMap::new();
        for (idx, f) in funcs.iter().enumerate() {
            declared.insert(f.name.to_string(), FuncId::from_u32(idx as u32));
        }
        let globals = HashMap::new();
        let structs = HashSet::new();
        let ctx = build_closure_opt_ctx(&funcs, &declared, &globals, &structs);
        let caller = funcs.iter().find(|f| f.name == "caller").unwrap();
        let opt = optimize_closures(
            &caller.body,
            caller.name,
            &caller.params,
            &ctx,
            &declared,
            &globals,
            &structs,
        )
        .expect("expected optimization");
        let joined = opt.join("\n");
        // Must stay on heap with release intact (counted capture).
        assert!(joined.contains("closure_ref 3 __lambda_0"), "{joined}");
        assert!(joined.contains("pith_closure_release"), "{joined}");
        // Still devirtualized to a direct call.
        assert!(!joined.contains("callc "), "{joined}");
        assert!(joined.contains("call 6 __lambda_0 int 2 5 4"), "{joined}");
    }

    #[test]
    fn refuses_stack_promotion_when_two_loop_instances_coexist() {
        let ir = "\
func __lambda_0 2 unknown
param __closure word
param x word
iconst 3 0
call 2 pith_closure_get_env unknown 2 0 3
store base 2
load 4 base
load 5 x
addc 6 4 5
ret 6
endfunc
func caller 1 int
param n word
iconst 1 0
store prev 1
iconst 2 0
store cur 2
label L0
closure_ref 3 __lambda_0
iconst 4 0
call 5 pith_closure_set_env void 3 3 4 0
store cur 3
load 6 prev
load 7 cur
callc 8 6 int 1 0
callc 9 7 int 1 0
store prev 7
jmp L0
endfunc";
        let lines: Vec<&str> = ir.lines().collect();
        let funcs = super::super::super::ir::ir_functions(&lines);
        let mut declared: HashMap<String, FuncId> = HashMap::new();
        for (idx, f) in funcs.iter().enumerate() {
            declared.insert(f.name.to_string(), FuncId::from_u32(idx as u32));
        }
        let globals = HashMap::new();
        let structs = HashSet::new();
        let ctx = build_closure_opt_ctx(&funcs, &declared, &globals, &structs);
        let caller = funcs.iter().find(|f| f.name == "caller").unwrap();
        let opt = optimize_closures(
            &caller.body,
            caller.name,
            &caller.params,
            &ctx,
            &declared,
            &globals,
            &structs,
        );
        if let Some(lines) = opt {
            let joined = lines.join("\n");
            assert!(
                !joined.contains("closure_stack"),
                "must not stack-promote overlapping loop instances:\n{joined}"
            );
        }
    }

    #[test]
    fn refuses_devirt_when_closure_maybe_uninitialized_on_branch() {
        let ir = "\
func __lambda_0 2 unknown
param __closure word
param x word
load 1 x
ret 1
endfunc
func caller 1 int
param flag word
iconst 1 0
store f 1
load 2 flag
brif 2 L1 L2
label L1
closure_ref 3 __lambda_0
store f 3
jmp L2
label L2
load 4 f
iconst 5 1
callc 6 4 int 1 5
ret 6
endfunc";
        let lines: Vec<&str> = ir.lines().collect();
        let funcs = super::super::super::ir::ir_functions(&lines);
        let mut declared: HashMap<String, FuncId> = HashMap::new();
        for (idx, f) in funcs.iter().enumerate() {
            declared.insert(f.name.to_string(), FuncId::from_u32(idx as u32));
        }
        let globals = HashMap::new();
        let structs = HashSet::new();
        let ctx = build_closure_opt_ctx(&funcs, &declared, &globals, &structs);
        let caller = funcs.iter().find(|f| f.name == "caller").unwrap();
        let opt = optimize_closures(
            &caller.body,
            caller.name,
            &caller.params,
            &ctx,
            &declared,
            &globals,
            &structs,
        );
        if let Some(lines) = opt {
            let joined = lines.join("\n");
            assert!(
                joined.contains("callc 6 4 int 1 5"),
                "must not devirtualize possibly-null closure:\n{joined}"
            );
            assert!(
                !joined.contains("closure_stack"),
                "must not delete zero store for conditionally-initialized closure:\n{joined}"
            );
        }
    }

    #[test]
    fn inlined_closure_remaps_locals_matching_function_and_struct_names() {
        let ir = "\
func target 1 int
param x word
load 1 x
ret 1
endfunc
func __lambda_0 2 int
param __closure word
param x word
load 1 x
store target 1
load 2 target
store Item 2
load 3 Item
ret 3
endfunc
func caller 1 int
param x word
closure_ref 1 __lambda_0
store f 1
load 2 f
load 3 x
callc 4 2 int 1 3
load 5 f
call 6 pith_closure_release void 1 5
ret 4
endfunc";
        let lines: Vec<&str> = ir.lines().collect();
        let funcs = super::super::super::ir::ir_functions(&lines);
        let mut declared: HashMap<String, FuncId> = HashMap::new();
        for (idx, f) in funcs.iter().enumerate() {
            declared.insert(f.name.to_string(), FuncId::from_u32(idx as u32));
        }
        let globals = HashMap::new();
        let mut structs = HashSet::new();
        structs.insert("Item".to_string());
        let ctx = build_closure_opt_ctx(&funcs, &declared, &globals, &structs);
        let caller = funcs.iter().find(|f| f.name == "caller").unwrap();
        let opt = optimize_closures(
            &caller.body,
            caller.name,
            &caller.params,
            &ctx,
            &declared,
            &globals,
            &structs,
        )
        .expect("expected inlining");
        let joined = opt.join("\n");
        assert!(
            !joined.contains("load 2 target") && !joined.contains("store target "),
            "local matching function name must be alpha-renamed:\n{joined}"
        );
        assert!(
            !joined.contains("store Item ") && !joined.contains("load 3 Item"),
            "local matching struct name must be alpha-renamed:\n{joined}"
        );
        assert!(joined.contains("__inl_"), "{joined}");
    }

    #[test]
    fn refuses_inlining_when_callee_calls_function_shadowed_by_caller_local() {
        let ir = "\
func helper 1 int
param x word
load 1 x
ret 1
endfunc
func __lambda_0 2 int
param __closure word
param x word
load 1 x
call 2 helper int 1 1
ret 2
endfunc
func caller 1 int
param x word
iconst 1 42
store helper 1
closure_ref 2 __lambda_0
store f 2
load 3 f
load 4 x
callc 5 3 int 1 4
load 6 f
call 7 pith_closure_release void 1 6
ret 5
endfunc";
        let lines: Vec<&str> = ir.lines().collect();
        let funcs = super::super::super::ir::ir_functions(&lines);
        let mut declared: HashMap<String, FuncId> = HashMap::new();
        for (idx, f) in funcs.iter().enumerate() {
            declared.insert(f.name.to_string(), FuncId::from_u32(idx as u32));
        }
        let globals = HashMap::new();
        let structs = HashSet::new();
        let ctx = build_closure_opt_ctx(&funcs, &declared, &globals, &structs);
        let caller = funcs.iter().find(|f| f.name == "caller").unwrap();
        let opt = optimize_closures(
            &caller.body,
            caller.name,
            &caller.params,
            &ctx,
            &declared,
            &globals,
            &structs,
        )
        .expect("expected devirt/stack promotion without inlining");
        let joined = opt.join("\n");
        assert!(
            joined.contains("call 5 __lambda_0 int 2 3 4"),
            "must NOT inline callee whose inner call `helper` collides with caller local:\n{joined}"
        );
    }

    #[test]
    fn refuses_inlining_float_and_string_returning_closures() {
        let ir = "\
func __lambda_f 2 float
param __closure word
param x float
load 1 x
ret 1
endfunc
func __lambda_s 2 string
param __closure word
param s word
load 1 s
ret 1
endfunc
func caller 2 int
param x float
param s word
closure_ref 1 __lambda_f
store ff 1
load 2 ff
load 3 x
callc 4 2 float 1 3
load 5 ff
call 6 pith_closure_release void 1 5
closure_ref 7 __lambda_s
store fs 7
load 8 fs
load 9 s
callc 10 8 string 1 9
load 11 fs
call 12 pith_closure_release void 1 11
iconst 13 0
ret 13
endfunc";
        let lines: Vec<&str> = ir.lines().collect();
        let funcs = super::super::super::ir::ir_functions(&lines);
        let mut declared: HashMap<String, FuncId> = HashMap::new();
        for (idx, f) in funcs.iter().enumerate() {
            declared.insert(f.name.to_string(), FuncId::from_u32(idx as u32));
        }
        let globals = HashMap::new();
        let structs = HashSet::new();
        let ctx = build_closure_opt_ctx(&funcs, &declared, &globals, &structs);
        assert!(
            !ctx.inline_callees.contains_key("__lambda_f"),
            "float-returning closure must not be inlined"
        );
        assert!(
            !ctx.inline_callees.contains_key("__lambda_s"),
            "string-returning closure must not be inlined"
        );
    }
}
