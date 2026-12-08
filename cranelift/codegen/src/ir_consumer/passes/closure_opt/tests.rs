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
    let ctx = build_closure_opt_ctx(&funcs, &declared, &globals, &structs);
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
    let res = forward_and_elim_stack_closures(&target.body, &target.params, &globals);
    assert!(
        res.is_none(),
        "scalar replacement must skip string/float-typed pith_closure_get_env"
    );
}
