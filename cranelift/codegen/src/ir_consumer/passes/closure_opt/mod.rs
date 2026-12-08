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
//! 4. Inline direct calls to tiny straight-line env-only lambdas whose closure
//!    argument is a local `closure_stack`.
//! 5. Scalar-replace dead `closure_stack` slots into private local variables.

mod devirt;
mod inline;
mod ir_cfg;
mod scalar_replace;
mod stack_promote;
#[cfg(test)]
mod tests;

use self::devirt::devirtualize_known_callc;
use self::inline::{
    analyze_inline_candidate, inline_closure_calls, inline_stack_lambda_calls, is_env_only_lambda,
    is_single_i64_retkind, InlineClosureCallee,
};
use self::scalar_replace::forward_and_elim_stack_closures;
use self::stack_promote::promote_nonescaping_closures;
use crate::ir_consumer::ir::IrFunction;
use cranelift_module::{DataId, FuncId};
use std::collections::{HashMap, HashSet};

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
    string_global_names: &HashSet<String>,
) -> ClosureOptCtx {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut env_only_lambdas: HashSet<String> = HashSet::new();
    let mut direct_call_targets: HashMap<String, usize> = HashMap::new();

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
        if let Some((callee, has_closure_op, called_user_fns)) = analyze_inline_candidate(
            f,
            declared_funcs,
            global_data,
            struct_names,
            string_global_names,
        ) {
            raw_candidates.push(RawCandidate {
                name: f.name,
                callee,
                has_closure_op,
                called_user_fns,
            });
        }
    }

    // 3-round propagation so wrapper combinators like `apply_twice -> apply`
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

/// Run one optional sub-pass over the current body (either the borrowed slice
/// or the already-owned rewritten lines) only when `trigger_prefix` appears.
fn apply_step_if(
    body: &[&str],
    owned: &mut Option<Vec<String>>,
    trigger_prefix: Option<&str>,
    pass: impl FnOnce(&[&str]) -> Option<Vec<String>>,
) {
    let should_run = match trigger_prefix {
        None => true,
        Some(prefix) => match owned.as_deref() {
            Some(lines) => lines.iter().any(|l| l.trim_start().starts_with(prefix)),
            None => body.iter().any(|l| l.trim_start().starts_with(prefix)),
        },
    };
    if !should_run {
        return;
    }
    let next = match owned.as_deref() {
        Some(lines) => {
            let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
            pass(&refs)
        }
        None => pass(body),
    };
    if let Some(rewritten) = next {
        *owned = Some(rewritten);
    }
}

/// Optimize closures in one function body.
///
/// Returns `None` when the body is unchanged (zero allocations on unaffected
/// functions).
#[allow(clippy::too_many_arguments)]
pub(in crate::ir_consumer) fn optimize_closures(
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
    if ctx.is_empty() {
        return None;
    }

    let mut owned: Option<Vec<String>> = None;

    // Step 1: Inline closure factories & higher-order combinators.
    if !ctx.inline_callees.is_empty() {
        apply_step_if(body, &mut owned, None, |b| {
            inline_closure_calls(
                b,
                func_name,
                param_names,
                param_kinds,
                ctx,
                declared_funcs,
                global_data,
                struct_names,
                string_global_names,
            )
        });
    }

    // Step 2: Promote non-escaping uncounted `closure_ref` -> `closure_stack`.
    apply_step_if(body, &mut owned, Some("closure_ref "), |b| {
        promote_nonescaping_closures(b, param_names, ctx, global_data, struct_names)
    });

    // Step 3: Devirtualize provably monomorphic non-null `callc` -> direct `call`.
    apply_step_if(body, &mut owned, Some("callc "), |b| {
        devirtualize_known_callc(b, param_names, ctx, declared_funcs, global_data, struct_names)
    });

    // Step 4: Inline direct calls to tiny straight-line lambdas whose arg 0 is
    // a local `closure_stack`.
    if !ctx.inline_lambdas.is_empty() {
        apply_step_if(body, &mut owned, Some("closure_stack "), |b| {
            inline_stack_lambda_calls(
                b,
                func_name,
                param_names,
                param_kinds,
                ctx,
                declared_funcs,
                global_data,
                struct_names,
                string_global_names,
            )
        });
    }

    // Step 5: Scalar-replace dead `closure_stack` slots whose calls were inlined.
    apply_step_if(body, &mut owned, Some("closure_stack "), |b| {
        forward_and_elim_stack_closures(
            b,
            param_names,
            param_kinds,
            declared_funcs,
            global_data,
            struct_names,
            string_global_names,
        )
    });

    owned
}
