use super::*;
use crate::ir_consumer::ir::ir_functions;

fn build_ctx_and_opt(
    ir: &str,
    target_fn: &str,
    struct_list: &[&str],
) -> (ClosureOptCtx, Option<Vec<String>>) {
    let lines: Vec<&str> = ir.lines().collect();
    let funcs = ir_functions(&lines);
    let declared: HashMap<String, FuncId> = funcs
        .iter()
        .enumerate()
        .map(|(idx, f)| (f.name.to_string(), FuncId::from_u32(idx as u32)))
        .collect();
    let globals: HashMap<String, DataId> = HashMap::new();
    let structs: HashSet<String> = struct_list.iter().map(|s| (*s).to_string()).collect();
    let str_globals: HashSet<String> = HashSet::new();
    let ctx = build_closure_opt_ctx(&funcs, &declared, &globals, &structs, &str_globals);
    let target = funcs.iter().find(|f| f.name == target_fn).unwrap();
    let opt = optimize_closures(
        &target.body,
        target.name,
        &target.params,
        &target.param_kinds,
        &ctx,
        &declared,
        &globals,
        &structs,
        &str_globals,
    );
    (ctx, opt)
}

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
    let (ctx, opt) = build_ctx_and_opt(ir, "bench", &[]);
    assert!(ctx.inline_callees.contains_key("make_adder"));
    assert!(ctx.inline_callees.contains_key("apply_twice"));
    assert!(ctx.env_only_lambdas.contains("__lambda_0"));

    let joined = opt.expect("expected bench to be optimized").join("\n");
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
    let (_, opt) = build_ctx_and_opt(ir, "caller", &[]);
    let joined = opt.expect("expected optimization").join("\n");
    assert!(joined.contains("closure_ref 3 __lambda_0"), "{joined}");
    assert!(joined.contains("pith_closure_release"), "{joined}");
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
    let (_, opt) = build_ctx_and_opt(ir, "caller", &[]);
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
    let (_, opt) = build_ctx_and_opt(ir, "caller", &[]);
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
    let (_, opt) = build_ctx_and_opt(ir, "caller", &["Item"]);
    let joined = opt.expect("expected inlining").join("\n");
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
    let (_, opt) = build_ctx_and_opt(ir, "caller", &[]);
    let joined = opt
        .expect("expected devirt/stack promotion without inlining")
        .join("\n");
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
    let (ctx, _) = build_ctx_and_opt(ir, "caller", &[]);
    assert!(
        !ctx.inline_callees.contains_key("__lambda_f"),
        "float-returning closure must not be inlined"
    );
    assert!(
        !ctx.inline_callees.contains_key("__lambda_s"),
        "string-returning closure must not be inlined"
    );
}

#[test]
fn stack_promote_refuses_deleting_post_def_zero_store() {
    let ir = "\
func __lambda_0 2 int
param __closure word
param x int
load 1 x
ret 1
endfunc
func caller 2 int
param cond int
param x int
iconst 0 0
store f 0
closure_ref 1 __lambda_0
store f 1
load 2 cond
brif 2 Lclear Lafter
label Lclear
iconst 3 0
store f 3
jmp Lafter
label Lafter
load 4 f
load 5 x
callc 6 4 int 1 5
ret 6
endfunc";
    let (_, opt) = build_ctx_and_opt(ir, "caller", &[]);
    let joined = opt
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !joined.contains("closure_stack"),
        "must NOT promote closure or delete post-def `store f 0`:\n{joined}"
    );
}

#[test]
fn inline_rejects_mutated_implicit_param_return_and_typed_arg_leakage() {
    // CG-C2: callee mutates `p` and returns implicit param reg `0` directly.
    let ir = "\
func bad_ret 1 int
param p word
iconst 1 10
store p 1
ret 0
endfunc
func __lambda_0 2 int
param __closure word
param x word
iconst 1 1
call 2 bad_ret int 1 1
ret 2
endfunc
func caller 1 int
param a word
closure_ref 1 __lambda_0
store f 1
load 2 f
load 3 a
callc 4 2 int 1 3
load 5 f
call 6 pith_closure_release void 1 5
ret 4
endfunc";
    let (ctx, _) = build_ctx_and_opt(ir, "caller", &[]);
    assert!(
        !ctx.inline_callees.contains_key("bad_ret"),
        "must not inline callee that returns implicit reg of mutated param"
    );
}

#[test]
fn devirt_counts_implicit_param_register_as_existing_def() {
    // CG-C3: reg 0 is an implicit parameter; a `closure_ref 0 __lambda_0` in
    // one branch does not make reg 0 single-def across the CFG.
    let ir = "\
func __lambda_0 2 int
param __closure word
param x word
load 1 x
ret 1
endfunc
func caller 2 int
param f word
param cond word
load 2 cond
brif 2 Lset Luse
label Lset
closure_ref 0 __lambda_0
jmp Luse
label Luse
iconst 3 7
callc 4 0 int 1 3
ret 4
endfunc";
    let (_, opt) = build_ctx_and_opt(ir, "caller", &[]);
    if let Some(lines) = opt {
        let joined = lines.join("\n");
        assert!(
            joined.contains("callc 4 0 int 1 3"),
            "must NOT devirtualize multi-def implicit param reg 0:\n{joined}"
        );
    }
}

#[test]
fn scalar_replace_skips_float_and_string_get_env() {
    let ir = "\
func caller 1 int
param x word
closure_stack 1 __lambda_0
iconst 2 0
call 3 pith_closure_set_env void 3 1 2 0
call 4 pith_closure_get_env string 2 1 2
ret 4
endfunc";
    let lines: Vec<&str> = ir.lines().collect();
    let funcs = ir_functions(&lines);
    let target = &funcs[0];
    let globals = HashMap::new();
    let res = forward_and_elim_stack_closures(
        &target.body,
        &target.params,
        &target.param_kinds,
        &HashMap::new(),
        &globals,
        &HashSet::new(),
        &HashSet::new(),
    );
    assert!(
        res.is_none(),
        "scalar replacement must skip string/float-typed pith_closure_get_env"
    );
}

#[test]
fn inline_emits_prologue_store_for_multidef_readonly_param() {
    // CG-C4(a): read-only param `p` loaded into multi-def register `1` (reg_defs[1] == 2)
    // cannot elide `load 1 p`, so expand_inline_callee MUST emit the prologue store.
    let ir = "\
func __lambda_0 2 int
param __closure word
param p word
load 1 p
iconst 2 10
add 3 1 2
iconst 1 99
add 4 3 1
ret 4
endfunc
func caller 1 int
param a word
closure_ref 1 __lambda_0
store f 1
load 2 f
load 3 a
callc 4 2 int 1 3
load 5 f
call 6 pith_closure_release void 1 5
ret 4
endfunc";
    let (_, opt) = build_ctx_and_opt(ir, "caller", &[]);
    let joined = opt.expect("expected inlining").join("\n");
    assert!(
        joined.contains("store __inl_1000_p 3"),
        "must emit prologue store for read-only param with multi-def load:\n{joined}"
    );
    // Verify the whole module compiles cleanly through Cranelift.
    let full_ir = format!("{ir}\nfunc main 0 int\niconst 1 5\ncall 2 caller int 1 1\nret 2\nendfunc\n");
    let mut codegen = crate::create_codegen().expect("codegen");
    let runtime = crate::declare_runtime_functions(&mut codegen.module).expect("runtime");
    crate::ir_consumer::compile_from_ir(&mut codegen, &full_ir, &runtime)
        .expect("inlined multi-def read-only param must compile cleanly");
}

#[test]
fn inline_rejects_local_shadowed_call_even_when_declared_func_exists() {
    // CG-C4(b): callee defines local `helper` and calls `helper`, while top-level
    // `func helper` also exists. `lower_call` resolves `named_vars` before `declared_funcs`,
    // so inlining must be rejected.
    let ir = "\
func helper 1 int
param x word
load 1 x
ret 1
endfunc
func __lambda_0 2 int
param __closure word
param f word
load 1 f
store helper 1
iconst 2 7
call 3 helper int 1 2
ret 3
endfunc
func caller 1 int
param g word
closure_ref 1 __lambda_0
store c 1
load 2 c
load 3 g
callc 4 2 int 1 3
load 5 c
call 6 pith_closure_release void 1 5
ret 4
endfunc";
    let (ctx, _) = build_ctx_and_opt(ir, "caller", &[]);
    assert!(
        !ctx.inline_callees.contains_key("__lambda_0")
            && !ctx.inline_lambdas.contains_key("__lambda_0"),
        "must reject callee whose `call helper` is shadowed by callee local `helper`"
    );
}

#[test]
fn inline_blocks_regkinds_leaks_across_string_globals_deep_chains_float_arith_and_unannotated_params()
{
    // CG-C4(c):
    // 1. Callee using `runtime_param_is_float` (`to_int`) on unannotated param `x` is rejected.
    let unann_callee_ir = "\
func __lambda_ti 2 int
param __closure word
param x
load 1 x
call 2 to_int int 1 1
ret 2
endfunc
func caller 1 int
param x word
closure_ref 1 __lambda_ti
store c 1
load 2 c
load 3 x
callc 4 2 int 1 3
load 5 c
call 6 pith_closure_release void 1 5
ret 4
endfunc";
    let (ctx, _) = build_ctx_and_opt(unann_callee_ir, "caller", &[]);
    assert!(
        !ctx.inline_callees.contains_key("__lambda_ti")
            && !ctx.inline_lambdas.contains_key("__lambda_ti"),
        "callee calling runtime_param_is_float on unannotated param must not be inlined"
    );

    // 2. Caller passing a register derived from >3 hops of float-promoted `add`
    //    or from a `string_global_names` global must NOT inline into untyped callee.
    let caller_leak_ir = "\
func __lambda_id 2 int
param __closure word
param x word
load 1 x
iconst 2 1
add 3 1 2
ret 3
endfunc
func caller_float 0 int
fconst 1 1.5
iconst 2 0
add 3 1 2
store v1 3
load 4 v1
store v2 4
load 5 v2
store v3 5
load 6 v3
store v4 6
load 7 v4
closure_ref 8 __lambda_id
store c 8
load 9 c
callc 10 9 int 1 7
load 11 c
call 12 pith_closure_release void 1 11
ret 10
endfunc
func caller_str_global 0 int
load 1 g_str
closure_ref 2 __lambda_id
store c 2
load 3 c
callc 4 3 int 1 1
load 5 c
call 6 pith_closure_release void 1 5
ret 4
endfunc";
    let lines: Vec<&str> = caller_leak_ir.lines().collect();
    let funcs = ir_functions(&lines);
    let declared: HashMap<String, FuncId> = funcs
        .iter()
        .enumerate()
        .map(|(i, f)| (f.name.to_string(), FuncId::from_u32(i as u32)))
        .collect();
    let mut globals = HashMap::new();
    globals.insert("g_str".to_string(), DataId::from_u32(1));
    let mut str_globals = HashSet::new();
    str_globals.insert("g_str".to_string());
    let structs = HashSet::new();
    let ctx = build_closure_opt_ctx(&funcs, &declared, &globals, &structs, &str_globals);
    assert!(ctx.inline_lambdas.contains_key("__lambda_id"));

    let cf = funcs.iter().find(|f| f.name == "caller_float").unwrap();
    let opt_f = optimize_closures(
        &cf.body,
        cf.name,
        &cf.params,
        &cf.param_kinds,
        &ctx,
        &declared,
        &globals,
        &structs,
        &str_globals,
    )
    .expect("devirt/stack promote runs")
    .join("\n");
    assert!(
        opt_f.contains("call 10 __lambda_id"),
        "deep float-promoted arg must block lambda inlining:\n{opt_f}"
    );

    let cs = funcs.iter().find(|f| f.name == "caller_str_global").unwrap();
    let opt_s = optimize_closures(
        &cs.body,
        cs.name,
        &cs.params,
        &cs.param_kinds,
        &ctx,
        &declared,
        &globals,
        &structs,
        &str_globals,
    )
    .expect("devirt/stack promote runs")
    .join("\n");
    assert!(
        opt_s.contains("call 4 __lambda_id"),
        "string global arg must block lambda inlining:\n{opt_s}"
    );
}

#[test]
fn closure_opt_handles_nargs_overflow_without_panicking() {
    // CG-H1: huge `nargs = usize::MAX` must not panic in `ir_cfg`, `inline`, `devirt`, `stack_promote`.
    let ir = "\
func __lambda_0 2 int
param __closure word
param x word
load 1 x
ret 1
endfunc
func caller 1 int
param x word
closure_ref 1 __lambda_0
callc 2 1 int 18446744073709551615 0
call 3 __lambda_0 int 18446744073709551615 1
ret 2
endfunc";
    let _ = build_ctx_and_opt(ir, "caller", &[]);
}

#[test]
fn scalar_replace_checks_set_env_dst_unused_store_dominance_and_reverse_regkinds() {
    // CG-H5(1): `set_env` dst reg 3 is read by `ret 3` -> must skip scalar replacement.
    let used_set_env_dst = "\
func caller 1 int
param x word
closure_stack 1 __lambda_0
iconst 2 0
call 3 pith_closure_set_env void 3 1 2 0
call 4 pith_closure_get_env int 2 1 2
ret 3
endfunc";
    let lines: Vec<&str> = used_set_env_dst.lines().collect();
    let funcs = ir_functions(&lines);
    let res = forward_and_elim_stack_closures(
        &funcs[0].body,
        &funcs[0].params,
        &funcs[0].param_kinds,
        &HashMap::new(),
        &HashMap::new(),
        &HashSet::new(),
        &HashSet::new(),
    );
    assert!(
        res.is_none(),
        "must skip scalar replacement when set_env dst register has a use"
    );

    // CG-H5(2): `load 4 f` feeding `get_env` occurs BEFORE `store f 1` (not dominated by store).
    let undominated_load = "\
func caller 1 int
param x word
closure_stack 1 __lambda_0
iconst 2 0
call 3 pith_closure_set_env void 3 1 2 0
load 4 f
call 5 pith_closure_get_env int 2 4 2
store f 1
ret 5
endfunc";
    let lines: Vec<&str> = undominated_load.lines().collect();
    let funcs = ir_functions(&lines);
    let res = forward_and_elim_stack_closures(
        &funcs[0].body,
        &funcs[0].params,
        &funcs[0].param_kinds,
        &HashMap::new(),
        &HashMap::new(),
        &HashSet::new(),
        &HashSet::new(),
    );
    assert!(
        res.is_none(),
        "must skip scalar replacement when store sole_var does not dominate load feeding get_env"
    );

    // CG-H5(3): reverse RegKinds leak: `val_r` carries `float` or `string` kind while
    // `get_env` has untyped (`int`/`unknown`) retkind -> must skip scalar replacement.
    let reverse_float_leak = "\
func caller 0 int
fconst 5 2.5
closure_stack 1 __lambda_0
iconst 2 0
call 3 pith_closure_set_env void 3 1 2 5
call 4 pith_closure_get_env int 2 1 2
ret 4
endfunc";
    let lines: Vec<&str> = reverse_float_leak.lines().collect();
    let funcs = ir_functions(&lines);
    let res = forward_and_elim_stack_closures(
        &funcs[0].body,
        &funcs[0].params,
        &funcs[0].param_kinds,
        &HashMap::new(),
        &HashMap::new(),
        &HashSet::new(),
        &HashSet::new(),
    );
    assert!(
        res.is_none(),
        "must skip scalar replacement when float val_r flows into untyped get_env"
    );

    let reverse_string_leak = "\
func caller 0 int
strref 5 m0s0
closure_stack 1 __lambda_0
iconst 2 0
call 3 pith_closure_set_env void 3 1 2 5
call 4 pith_closure_get_env unknown 2 1 2
ret 4
endfunc";
    let lines: Vec<&str> = reverse_string_leak.lines().collect();
    let funcs = ir_functions(&lines);
    let res = forward_and_elim_stack_closures(
        &funcs[0].body,
        &funcs[0].params,
        &funcs[0].param_kinds,
        &HashMap::new(),
        &HashMap::new(),
        &HashSet::new(),
        &HashSet::new(),
    );
    assert!(
        res.is_none(),
        "must skip scalar replacement when string val_r flows into untyped get_env"
    );
}
