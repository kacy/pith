use super::fast_paths::*;
use super::instrumentation::*;
use super::ir_values::*;
use super::lower::{compile_ir_function, create_label_blocks, join_int_bits, Global, ModuleCtx};
use super::module::*;
use cranelift::prelude::*;
use cranelift_module::{FuncId, Linkage, Module};
use pith_runtime::runtime_core::STRUCT_SHARED_MASK;
use std::collections::{HashMap, HashSet};

#[test]
fn a_long_join_count_carries_no_int_bits() {
    let shift = pith_runtime::JOIN_INT_SHIFT;
    let max = pith_runtime::CONCAT_MANY_MAX;
    // 514 is two parts with part 1 an Int
    assert_eq!(join_int_bits("514", 2, max), 2 << shift);
    // 256 and 300 parts: the count spills past the low byte
    assert_eq!(join_int_bits("256", 256, max), 0);
    assert_eq!(join_int_bits("300", 300, max), 0);
    assert_eq!(join_int_bits("256", 256, pith_runtime::APPEND_MANY_MAX), 0);
}

/// Compile the one function in `ir`, `main`, and display its CLIF, with
/// the thread sanitizer's hooks when `sanitize`. Also answers the runtime
/// functions it was compiled against, by name.
fn compile_main(ir: &str, sanitize: bool) -> (String, HashMap<String, FuncId>) {
    let mut codegen = crate::create_codegen().expect("create codegen");
    let runtime_funcs = crate::runtime_imports::declare_runtime_functions(&mut codegen.module)
        .expect("declare runtime functions");
    let hooks = if sanitize {
        let mut sig = codegen.module.make_signature();
        sig.params.push(AbiParam::new(types::I64));
        let mut declare = |name: &str| {
            codegen.module.declare_function(name, Linkage::Import, &sig).expect("declare")
        };
        Some(SanitizeHooks { read: declare("__tsan_read8"), write: declare("__tsan_write8") })
    } else {
        None
    };
    let lines: Vec<&str> = ir.lines().skip(1).take_while(|l| *l != "endfunc").collect();
    let empty_funcs = HashMap::new();
    let empty_lits = HashMap::new();
    let empty_structs = HashSet::new();
    let empty_globals = HashMap::new();
    let fast_paths = hooks.is_none();
    let runtime_switches = fast_paths.then(|| {
        codegen
            .module
            .declare_data("PITH_RUNTIME_SWITCHES", Linkage::Import, false, false)
            .expect("declare PITH_RUNTIME_SWITCHES")
    });
    let invalid_sentinel = fast_paths.then(|| {
        codegen
            .module
            .declare_data(
                "PITH_INVALID_HANDLE_SENTINEL",
                Linkage::Import,
                false,
                false,
            )
            .expect("declare PITH_INVALID_HANDLE_SENTINEL")
    });
    let mctx = ModuleCtx {
        runtime_funcs: &runtime_funcs,
        declared_funcs: &empty_funcs,
        c_functions: &Default::default(),
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &empty_globals,
        str_globals: &[],
        preempt_flag: None,
        runtime_switches,
        invalid_sentinel,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: hooks,
        quarantine: false,
        fast_paths,
    };
    let func = compile_ir_function(&mut codegen, &mctx, "main", "int", &[], &lines)
        .expect("compile");
    (func.display().to_string(), runtime_funcs)
}

// with a sanitizer named, field reads and writes report to its checks
// and the inline fast paths give way to their runtime calls.
#[test]
fn sanitized_build_checks_fields_and_calls_the_runtime() {
    let ir = "func main 0 int\niconst 1 0\ncall 2 pith_struct_alloc int 1 1\n\
              sstore 2 0 1\nfield 3 2 0 int value\ncall 4 pith_list_len int 1 1\nret 3\nendfunc\n";
    let plain = compile_main(ir, false).0;
    let sanitized = compile_main(ir, true).0;
    let calls = |text: &str| text.matches(" call ").count();
    // after main's pith_runtime_start: the alloc and the fast path's
    // cold fallback, against the alloc, the two checks and a plain
    // list_len call
    assert_eq!(calls(&plain), 3, "{plain}");
    assert_eq!(calls(&sanitized), 5, "{sanitized}");
    assert!(!sanitized.contains("can_move"), "{sanitized}");
}

/// Each branch `clif` takes on a struct's shared/dead mark, in order: the body
/// of the block it goes to when the mark is set (slow/locked path), and of the
/// one it goes to when it is clear (local fast path).
fn shared_mark_branches(clif: &str) -> Vec<(String, String)> {
    let mut blocks: HashMap<String, String> = HashMap::new();
    let mut current = String::new();
    // Value -> true when truthy means "shared/slow", false when truthy means "local/fast".
    let mut marks: HashMap<String, bool> = HashMap::new();
    let mut branches = Vec::new();
    let shared_mask = format!(", {STRUCT_SHARED_MASK}");
    let bad_mask = format!(", {}", pith_runtime::abi::STRUCT_DEAD_MASK | STRUCT_SHARED_MASK);
    for line in clif.lines().map(str::trim) {
        if line.starts_with("block") && line.ends_with(':') {
            current = line.split(['(', ' ', ':']).next().unwrap_or_default().to_string();
            continue;
        }
        blocks.entry(current.clone()).or_default().push_str(&format!("{line}\n"));
        if let Some((value, op)) = line.split_once(" = ") {
            if op.starts_with("band_imm") && (op.ends_with(&shared_mask) || op.ends_with(&bad_mask)) {
                marks.insert(value.to_string(), true);
            } else if let Some(rest) = op.strip_prefix("icmp_imm eq ") {
                if let Some((lhs, rhs)) = rest.split_once(", ") {
                    if rhs == "0" && marks.get(lhs) == Some(&true) {
                        marks.insert(value.to_string(), false);
                    }
                }
            } else if let Some(rest) = op.strip_prefix("band ") {
                if let Some((a, b)) = rest.split_once(", ") {
                    if let Some(&polarity) = marks.get(a).or_else(|| marks.get(b)) {
                        marks.insert(value.to_string(), polarity);
                    }
                }
            }
        }
        let parts: Vec<&str> = line.split([' ', ',']).filter(|p| !p.is_empty()).collect();
        if let ["brif", cond, taken, fallthrough] = parts[..] {
            if let Some(&truthy_is_slow) = marks.get(cond) {
                if truthy_is_slow {
                    branches.push((taken.to_string(), fallthrough.to_string()));
                } else {
                    branches.push((fallthrough.to_string(), taken.to_string()));
                }
            }
        }
    }
    branches
        .into_iter()
        .map(|(set, clear)| (blocks[&set].clone(), blocks[&clear].clone()))
        .collect()
}

/// The `call` of the runtime function `name` as `clif` writes it, up to
/// its arguments: `call fn2(`.
fn clif_call(clif: &str, funcs: &HashMap<String, FuncId>, name: &str) -> String {
    let declared = format!(" u0:{} ", funcs[name].as_u32());
    let fn_ref = clif
        .lines()
        .map(str::trim)
        .find_map(|line| {
            (line.starts_with("fn") && line.contains(&declared))
                .then(|| line.split(' ').next().unwrap_or_default())
        })
        .unwrap_or_else(|| panic!("{name} is never declared in\n{clif}"));
    format!("call {fn_ref}(")
}

// a weak field read or store takes the runtime's locked call when its
// holder is marked shared, and only then: the lock is what keeps a store
// in another task from freeing the old target's header between a read's
// load and its upgrade. a local holder's field is read and upgraded, or
// swapped and its old target's weak count dropped, without the call.
#[test]
fn weak_field_calls_take_the_lock_on_a_shared_holder() {
    let ir = "func main 0 int\niconst 1 2\ncall 2 pith_struct_alloc int 1 1\n\
              iconst 3 8\ncall 4 pith_struct_weak_store_field void 3 2 3 2\n\
              call 5 pith_struct_weak_load_field int 2 2 3\nret 5\nendfunc\n";
    let (clif, funcs) = compile_main(ir, false);
    let call = |name: &str| clif_call(&clif, &funcs, name);
    let branches = shared_mark_branches(&clif);
    assert_eq!(branches.len(), 2, "{clif}");
    let (shared_store, local_store) = &branches[0];
    assert!(shared_store.contains(&call("pith_struct_weak_store_field")), "{clif}");
    assert!(!local_store.contains(&call("pith_struct_weak_store_field")), "{clif}");
    assert!(local_store.contains("icmp_imm ne"), "{clif}");
    assert!(clif.contains(&call("pith_struct_weak_release")), "{clif}");
    let (shared_load, local_load) = &branches[1];
    assert!(shared_load.contains(&call("pith_struct_weak_load_field")), "{clif}");
    assert!(!local_load.contains(&call("pith_struct_weak_load_field")), "{clif}");
    assert!(local_load.contains(&call("pith_struct_weak_upgrade")), "{clif}");

    // a build without the fast paths makes the runtime calls, which
    // test the mark themselves
    let (sanitized, funcs) = compile_main(ir, true);
    assert!(shared_mark_branches(&sanitized).is_empty(), "{sanitized}");
    assert!(sanitized.contains(&clif_call(&sanitized, &funcs, "pith_struct_weak_store_field")), "{sanitized}");
    assert!(sanitized.contains(&clif_call(&sanitized, &funcs, "pith_struct_weak_load_field")), "{sanitized}");
}

#[test]
fn explicit_float_cmp_and_rotate_opcodes_lower_natively() {
    let ir = "\
func main 0 int
fconst 1 1.5
fconst 2 2.5
feq 3 1 2
fneq 4 1 2
flt 5 1 2
fgt 6 1 2
flte 7 1 2
fgte 8 1 2
iconst 9 42
iconst 10 5
rotl32 11 9 10
rotr32 12 11 10
rotl64 13 12 10
rotr64 14 13 10
add 15 3 4
add 16 5 6
add 17 7 8
add 18 15 16
add 19 17 18
add 20 19 14
ret 20
endfunc
";
    let (clif, _) = compile_main(ir, false);
    assert!(clif.contains("fcmp eq"), "{clif}");
    assert!(clif.contains("fcmp ne"), "{clif}");
    assert!(clif.contains("fcmp lt"), "{clif}");
    assert!(clif.contains("fcmp gt"), "{clif}");
    assert!(clif.contains("fcmp le"), "{clif}");
    assert!(clif.contains("fcmp ge"), "{clif}");
    assert!(clif.contains("ireduce.i32"), "{clif}");
    assert_eq!(clif.matches(" = rotl ").count(), 2, "{clif}");
    assert_eq!(clif.matches(" = rotr ").count(), 2, "{clif}");
}

fn compile_err_for_ir(ir: &str) -> String {
    let mut codegen = crate::create_codegen().expect("create codegen");
    let runtime_funcs = HashMap::new();
    let result = compile_from_ir(&mut codegen, ir, &runtime_funcs);
    assert!(result.is_err(), "expected malformed IR to fail");
    result.err().expect("compile error").to_string()
}

#[test]
fn a_reference_to_a_string_that_is_not_there_is_an_error() {
    let error = compile_err_for_ir("func main 0 int\nstrref 1 nowhere\nret 1\nendfunc\n");
    assert!(error.contains("no string nowhere for main"), "{error}");
}

fn compile_ok_for_ir(ir: &str) {
    let mut codegen = crate::create_codegen().expect("create codegen");
    let runtime_funcs = HashMap::new();
    let result = compile_from_ir(&mut codegen, ir, &runtime_funcs);
    assert!(result.is_ok(), "expected IR to compile, got {:?}", result.err());
}

// the same, with the runtime table declared, for ir that calls builtins.
fn compile_with_runtime_for_ir(ir: &str) -> Result<(), String> {
    let mut codegen = crate::create_codegen().expect("create codegen");
    let runtime_funcs = crate::runtime_imports::declare_runtime_functions(&mut codegen.module)
        .expect("declare runtime functions");
    compile_from_ir(&mut codegen, ir, &runtime_funcs)
        .map(|_| ())
        .map_err(|err| err.to_string())
}

#[test]
fn push_return_types_uses_two_returns_for_result_abi() {
    let mut r = Vec::new();
    push_return_types(&mut r, "int");
    assert_eq!(r.len(), 1);

    let mut r = Vec::new();
    push_return_types(&mut r, "result_reg");
    assert_eq!(r.len(), 2);
    assert_eq!(r[0].value_type, types::I64);
    assert_eq!(r[1].value_type, types::I64);

    let mut r = Vec::new();
    push_return_types(&mut r, "result_reg_f");
    assert_eq!(r.len(), 2);
    assert_eq!(r[1].value_type, types::F64);
}

#[test]
fn result_abi_ret2_and_rcall_compile() {
    // A result-abi function returns (is_ok, payload) via ret2; a caller
    // binds both with rcall. Arity mismatches would trip the verifier, so
    // a clean compile validates the two-return plumbing end to end.
    let ir = "func const_ok 0 result_reg\n\
              iconst 1 1\n\
              iconst 2 42\n\
              ret2 1 2\n\
              endfunc\n\
              func main 0 int\n\
              rcall 3 4 const_ok int 0\n\
              ret 4\n\
              endfunc\n";
    compile_ok_for_ir(ir);
}

#[test]
fn result_abi_float_payload_compiles() {
    let ir = "func const_okf 0 result_reg_f\n\
              iconst 1 1\n\
              fconst 2 2.5\n\
              ret2 1 2\n\
              endfunc\n\
              func main 0 int\n\
              rcall 3 4 const_okf float 0\n\
              ret 3\n\
              endfunc\n";
    compile_ok_for_ir(ir);
}

#[test]
fn a_cold_label_marks_its_block_cold() {
    use cranelift::codegen::ir::{Function, UserFuncName};
    let sig = Signature::new(cranelift::codegen::isa::CallConv::SystemV);
    let mut func = Function::with_name_signature(UserFuncName::default(), sig);
    let mut fb_ctx = FunctionBuilderContext::new();
    let mut builder = FunctionBuilder::new(&mut func, &mut fb_ctx);
    let body = ["brif 1 L1 L2", "label L1", "ret 0", "label L2 cold", "ret 0"];
    let tokenized: Vec<Vec<&str>> = body.iter().map(|l| l.split_whitespace().collect()).collect();
    let (labels, _) = create_label_blocks(&mut builder, &tokenized, "test").unwrap();
    assert!(!builder.func.layout.is_cold(labels["L1"]));
    assert!(builder.func.layout.is_cold(labels["L2"]));
}

#[test]
fn a_label_takes_cold_and_nothing_else() {
    let ir = |flag: &str| {
        format!("func main 0 int\niconst 1 1\nbrif 1 L1 L2\nlabel L1\nret 1\nlabel L2{flag}\niconst 2 0\nret 2\nendfunc\n")
    };
    compile_ok_for_ir(&ir(" cold"));
    let err = compile_err_for_ir(&ir(" hot"));
    assert!(err.contains("a label takes only its name"), "{err}");
}

#[test]
fn count_calls_on_null_and_literals_are_noops() {
    use cranelift::codegen::ir::{Function, UserFuncName};
    let sig = Signature::new(cranelift::codegen::isa::CallConv::SystemV);
    let mut func = Function::with_name_signature(UserFuncName::default(), sig);
    let mut fb_ctx = FunctionBuilderContext::new();
    let mut builder = FunctionBuilder::new(&mut func, &mut fb_ctx);
    let block = builder.create_block();
    builder.switch_to_block(block);
    let null = builder.ins().iconst(types::I64, 0);
    let five = builder.ins().iconst(types::I64, 5);
    let literal = builder.ins().iadd_imm(five, 16);
    let literals: HashSet<Value> = [literal].into_iter().collect();
    let f = &*builder.func;
    assert!(is_noop_count_call("pith_cstring_release", null, &literals, f));
    assert!(is_noop_count_call("pith_list_release_handle", null, &literals, f));
    assert!(is_noop_count_call("pith_cstring_retain", literal, &literals, f));
    // a literal is not a list, and a nonzero constant is not null
    assert!(!is_noop_count_call("pith_list_release_handle", literal, &literals, f));
    assert!(!is_noop_count_call("pith_cstring_release", five, &literals, f));
    assert!(!is_noop_count_call("pith_list_retain", null, &literals, f));
}

#[test]
fn rcall_reaches_a_runtime_pair_function() {
    // both functions return a flag and a payload in two registers;
    // rcall resolves them from the runtime table, the float payload arriving
    // as bits in an integer word.
    let ir = "string 0 \"12\"\n\
              func main 0 int\n\
              strref 1 0\n\
              rcall 2 3 pith_list_get_opt_pair int 2 1 1\n\
              rcall 4 5 parse_float float 1 1\n\
              ret 3\n\
              endfunc\n";
    let result = compile_with_runtime_for_ir(ir);
    assert!(result.is_ok(), "expected IR to compile, got {result:?}");
}

#[test]
fn a_plain_call_to_a_runtime_pair_builtin_is_an_error() {
    let err = compile_with_runtime_for_ir(
        "string 0 \"12\"\nfunc main 0 int\nstrref 1 0\ncall 2 parse_float tuple 1 1\nret 2\nendfunc\n",
    )
    .expect_err("a plain call to a pair builtin must not compile");
    assert!(err.contains("must be an rcall"), "{err}");
}

#[test]
fn rcall_to_a_single_return_function_is_an_error() {
    let err = compile_with_runtime_for_ir(
        "string 0 \"12\"\nfunc main 0 int\nstrref 1 0\nrcall 2 3 pith_cstring_len int 1 1\nret 2\nendfunc\n",
    )
    .expect_err("an rcall to a single-return builtin must not compile");
    assert!(err.contains("does not return a register pair"), "{err}");
}

#[test]
fn a_function_named_after_a_runtime_symbol_is_an_error() {
    // one signature matches the runtime's and one does not. without the
    // check the first replaces the runtime function and the second is
    // dropped in favour of it.
    for decl in ["func pith_list_get_value 2 int", "func pith_list_set_value_strict 3 int"] {
        let err = compile_with_runtime_for_ir(&format!("{decl}\niconst 1 0\nret 1\nendfunc\n"))
            .expect_err("a function named after a runtime symbol must not compile");
        assert!(err.contains("has the name of a runtime symbol"), "{err}");
    }
}

#[test]
fn invalid_register_reference_returns_compile_error() {
    let err = compile_err_for_ir("func main 0 int\niconst 1 1\nadd 2 nope 1\nendfunc\n");
    assert!(err.contains("invalid register reference 'nope'"));
}

#[test]
fn missing_register_reference_returns_compile_error() {
    let err = compile_err_for_ir("func main 0 int\niconst 1 1\nadd 2 1 99\nendfunc\n");
    assert!(err.contains("missing register 99"));
}

#[test]
fn invalid_destination_register_returns_compile_error() {
    let err = compile_err_for_ir("func main 0 int\niconst nope 1\nendfunc\n");
    assert!(err.contains("invalid destination register 'nope'"));
}

#[test]
fn unknown_instruction_returns_compile_error() {
    let err = compile_err_for_ir("func main 0 int\nsurprise 1 2 3\nendfunc\n");
    assert!(err.contains("unknown or malformed instruction"));
}

#[test]
fn mismatched_nparam_and_param_directives_returns_compile_error() {
    let err = compile_err_for_ir(
        "func helper 2 int\nparam a\niconst 1 0\nret 1\nendfunc\nfunc main 0 int\niconst 0 1\niconst 1 2\ncall 2 helper int 2 0 1\nret 2\nendfunc\n",
    );
    assert!(
        err.contains("declares 2 parameters, but has 1 param directives"),
        "unexpected error: {err}"
    );
}

#[test]
fn closure_get_env_only_skips_validation_for_closure_param() {
    let mut codegen = crate::create_codegen().expect("create codegen");
    let runtime_funcs = crate::runtime_imports::declare_runtime_functions(&mut codegen.module)
        .expect("declare runtime functions");
    let declared_funcs = HashMap::new();
    let string_lits = HashMap::new();
    let struct_names = HashSet::new();
    let global_data = HashMap::new();
    let str_globals = Vec::new();
    let mctx = ModuleCtx {
        runtime_funcs: &runtime_funcs,
        declared_funcs: &declared_funcs,
        c_functions: &Default::default(),
        string_lits: &string_lits,
        struct_names: &struct_names,
        global_data: &global_data,
        str_globals: &str_globals,
        preempt_flag: None,
        runtime_switches: None,
        invalid_sentinel: None,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: true,
    };
    let body = ["iconst 1 0", "call 2 pith_closure_get_env int 2 0 1", "ret 2"];
    let closure_fn = compile_ir_function(
        &mut codegen,
        &mctx,
        "lam",
        "int",
        &["__closure".to_string()],
        &body,
    )
    .expect("compile closure body");
    let regular_fn = compile_ir_function(
        &mut codegen,
        &mctx,
        "not_a_closure",
        "int",
        &["user_val".to_string()],
        &body,
    )
    .expect("compile regular body");
    let closure_clif = closure_fn.display().to_string();
    let regular_clif = regular_fn.display().to_string();
    assert!(
        !closure_clif.contains("call "),
        "closure body should inline own __closure env load without fallback call:\n{closure_clif}"
    );
    assert!(
        regular_clif.contains("call "),
        "non-closure function must validate handle and keep fallback call:\n{regular_clif}"
    );
}

#[test]
fn malformed_store_returns_compile_error() {
    let err = compile_err_for_ir("func main 0 int\niconst 17 1\nstore  17\nendfunc\n");
    assert!(err.contains("unknown or malformed instruction"));
}

#[test]
fn malformed_field_returns_compile_error() {
    for (line, problem) in [
        ("field 2 1 0", "unknown or malformed instruction"),
        ("field 2 1 x int value", "field instruction without an offset"),
        ("field 2 1 -8 int value", "field instruction without an offset"),
    ] {
        let err = compile_err_for_ir(&format!("func main 0 int\niconst 1 0\n{line}\nret 2\nendfunc\n"));
        assert!(err.contains(problem), "{line}: {err}");
    }
}

#[test]
fn call_to_unknown_function_returns_compile_error() {
    // a variable, a global or a struct of that name is not what a call names
    for (ahead, store) in [
        ("", ""),
        ("", "store vanished 0\n"),
        ("global vanished 0 int\n", ""),
        ("struct vanished x\n", ""),
    ] {
        let ir = format!("{ahead}func main 0 int\niconst 0 7\n{store}call 1 vanished int 0\nendfunc\n");
        let err = compile_err_for_ir(&ir);
        assert!(err.contains("call to unknown function 'vanished'"), "{ir}{err}");
    }
}

// with the runtime declared, a call nothing resolves used to compile to
// a runtime error trap. a function main reaches fails the build, naming
// the callee and the caller.
#[test]
fn live_unknown_call_with_runtime_is_a_compile_error() {
    let err = compile_with_runtime_for_ir(
        "func main 0 int\ncall 1 helper int 0\nret 1\nendfunc\n\
         func helper 0 int\ncall 1 pith_no_such_runtime_fn int 0\nret 1\nendfunc\n",
    )
    .expect_err("a live unknown call must not build");
    assert!(
        err.contains("call to unknown function 'pith_no_such_runtime_fn' in helper"),
        "{err}"
    );
}

// every IR-declared function returns i64, so only the runtime table can
// supply a callee that returns nothing, which is exactly where the
// emitter's idea of a call's result and the runtime's can drift apart.
#[test]
fn call_asking_a_value_of_a_void_runtime_function_returns_compile_error() {
    let mut codegen = crate::create_codegen().expect("create codegen");
    let mut sig = codegen.module.make_signature();
    sig.params.push(AbiParam::new(types::I64));
    let func_id = codegen
        .module
        .declare_function("pith_test_void_sink", Linkage::Import, &sig)
        .expect("declare void runtime function");
    let mut runtime_funcs = HashMap::new();
    runtime_funcs.insert("void_sink".to_string(), func_id);

    let result = compile_from_ir(
        &mut codegen,
        "func main 0 int\niconst 1 0\ncall 2 void_sink int 1 1\nret 2\nendfunc\n",
        &runtime_funcs,
    );
    let err = result
        .err()
        .expect("expected a value-returning call to a void runtime function to fail")
        .to_string();
    assert!(err.contains("asks for a int result, but the function returns nothing"));
}

#[test]
fn unknown_branch_label_returns_compile_error() {
    let err =
        compile_err_for_ir("func main 0 int\niconst 1 1\nbrif 1 then_l else_l\nendfunc\n");
    assert!(err.contains("unknown label 'then_l'"));
}

#[test]
fn unknown_jump_label_returns_compile_error() {
    let err = compile_err_for_ir("func main 0 int\njmp missing_l\nendfunc\n");
    assert!(err.contains("unknown label 'missing_l'"));
}

#[test]
fn malformed_integer_constant_returns_compile_error() {
    let err = compile_err_for_ir("func main 0 int\niconst 1 notanumber\nendfunc\n");
    assert!(err.contains("invalid integer constant 'notanumber'"));
}

#[test]
fn malformed_float_constant_returns_compile_error() {
    let err = compile_err_for_ir("func main 0 int\nfconst 1 notafloat\nendfunc\n");
    assert!(err.contains("invalid float constant 'notafloat'"));
}

#[test]
fn invalid_parameter_count_returns_compile_error() {
    let err = compile_err_for_ir("func main x int\nendfunc\n");
    assert!(err.contains("invalid parameter count 'x'"));
}

#[test]
fn rcall_float_abi_with_non_float_payload_kind_compiles() {
    // M-12: rcall on a result_reg_f callee when the IR's payload kind is non-float
    // must bitcast F64 -> I64 instead of passing an F64 to integer consumers.
    let ir = "\
func make_f 0 result_reg_f
fconst 1 1.5
iconst 2 1
ret2 2 1
endfunc
func main 0 int
rcall 1 2 make_f int 0
iconst 3 1
add 4 2 3
ret 4
endfunc
";
    compile_ok_for_ir(ir);
}

#[test]
fn malformed_offsets_and_tuple_stack_sizes_return_compile_error() {
    let neg_tuple = "func main 0 int\ntuple_stack 1 -1\niconst 2 0\nret 2\nendfunc\n";
    let huge_tuple = "func main 0 int\ntuple_stack 1 1000000000\niconst 2 0\nret 2\nendfunc\n";
    let neg_sstore = "func main 0 int\niconst 1 0\niconst 2 0\nsstore 1 -1 2\nret 2\nendfunc\n";
    let huge_sstore = "func main 0 int\niconst 1 0\niconst 2 0\nsstore 1 536870912 2\nret 2\nendfunc\n";
    let neg_field = "func main 0 int\niconst 1 0\nfield 2 1 -8 int x\nret 2\nendfunc\n";
    let huge_field = "func main 0 int\niconst 1 0\nfield 2 1 3000000000 int x\nret 2\nendfunc\n";
    for ir in [neg_tuple, huge_tuple, neg_sstore, huge_sstore, neg_field, huge_field] {
        let _ = compile_err_for_ir(ir);
    }
}

#[test]
fn closure_call_respects_fast_paths_and_sanitizes_global_closure() {
    let mut codegen = crate::create_codegen().expect("create codegen");
    let runtime_funcs =
        crate::runtime_imports::declare_runtime_functions(&mut codegen.module)
            .expect("declare runtime functions");
    let mut declare = |name: &str| {
        let mut sig = codegen.module.make_signature();
        sig.params.push(AbiParam::new(types::I64));
        codegen
            .module
            .declare_function(name, Linkage::Import, &sig)
            .expect("declare sanitizer hook")
    };
    let tsan_read = declare("__tsan_read8");
    let tsan_write = declare("__tsan_write8");
    let hooks = Some(SanitizeHooks {
        read: tsan_read,
        write: tsan_write,
    });
    let g_id = codegen
        .module
        .declare_data("__g_cb", Linkage::Local, true, false)
        .expect("declare global");
    let mut globals = HashMap::new();
    globals.insert("__g_cb".to_string(), Global { data: g_id, flags: MemFlags::new() });
    let lines = vec!["load 1 __g_cb", "callc 2 1 int 0", "ret 2"];
    let empty_funcs = HashMap::new();
    let empty_lits = HashMap::new();
    let empty_structs = HashSet::new();
    let mctx = ModuleCtx {
        runtime_funcs: &runtime_funcs,
        declared_funcs: &empty_funcs,
        c_functions: &Default::default(),
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &globals,
        str_globals: &[],
        preempt_flag: None,
        runtime_switches: None,
        invalid_sentinel: None,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: hooks,
        quarantine: false,
        fast_paths: hooks.is_none(),
    };
    let func = compile_ir_function(&mut codegen, &mctx, "main", "int", &[], &lines)
        .expect("compile");
    let sanitized = func.display().to_string();
    assert!(
        sanitized.contains(&clif_call(&sanitized, &runtime_funcs, "pith_closure_get_fn")),
        "expected runtime pith_closure_get_fn when fast_paths=false:\n{sanitized}"
    );
    let read_decl = format!(" u0:{} ", tsan_read.as_u32());
    assert!(
        sanitized
            .lines()
            .map(str::trim)
            .any(|l| l.starts_with("fn") && l.contains(&read_decl)),
        "expected __tsan_read8 hook on global closure load:\n{sanitized}"
    );
}

#[test]
fn malformed_rcall_missing_args_returns_compile_error() {
    let ir = "
func callee 2 result_reg
param a
param b
iconst 1 1
iconst 2 42
ret2 1 2
endfunc
func main 0 int
iconst 1 7
rcall 2 3 callee int 2 1
ret 3
endfunc
";
    let mut codegen = crate::create_codegen().expect("codegen");
    let runtime = crate::declare_runtime_functions(&mut codegen.module).expect("runtime");
    let err = compile_from_ir(&mut codegen, ir, &runtime)
        .expect_err("rcall with fewer args than nargs must return an error, not panic");
    assert!(err.to_string().contains("rcall"), "{err}");
}

#[test]
fn explicit_callc_and_salloc_compile_and_validate() {
    let ir = "
func closure_body 2 int
param __closure word
param x word
load 1 x
ret 1
endfunc
func main 0 int
closure_ref 1 closure_body
store f 1
load 2 f
iconst 3 42
callc 4 2 int 1 3
salloc 5 struct:Point 2 3 4
field 6 5 8 int y
ret 6
endfunc
";
    compile_with_runtime_for_ir(ir).expect("callc and salloc must compile cleanly");
}

#[test]
fn unknown_top_level_directive_and_truncated_call_are_rejected() {
    let bad_top = "bogus_directive foo bar\nfunc main 0 int\niconst 1 0\nret 1\nendfunc\n";
    let err = compile_err_for_ir(bad_top);
    assert!(err.contains("bogus_directive"), "{err}");

    let bad_call = "func f 2 int\nparam a\nparam b\nload 1 a\nret 1\nendfunc\nfunc main 0 int\niconst 1 7\ncall 2 f int 2 1\nret 2\nendfunc\n";
    let err = compile_err_for_ir(bad_call);
    assert!(err.contains("missing arguments"), "{err}");
}

#[test]
fn malformed_ir_bounds_duplicate_labels_and_arity_return_compile_error() {
    let dup_label = "func main 0 int\nlabel L1\nlabel L1\niconst 1 0\nret 1\nendfunc\n";
    assert!(compile_err_for_ir(dup_label).contains("duplicate label"));

    let huge_nparam = "func main 99999999999 int\niconst 1 0\nret 1\nendfunc\n";
    assert!(compile_err_for_ir(huge_nparam).contains("exceeds limit"));

    let huge_tuple = "func main 0 int\ntuple_stack 1 999999\niconst 2 0\nret 2\nendfunc\n";
    assert!(compile_err_for_ir(huge_tuple).contains("exceeds limit"));

    let bad_arity = "func f 2 int\nparam a\nparam b\nload 1 a\nret 1\nendfunc\nfunc main 0 int\niconst 1 7\ncall 2 f int 1 1\nret 2\nendfunc\n";
    assert!(compile_err_for_ir(bad_arity).contains("passes 1 args, expected 2"));

    let bad_ret2 = "func main 0 int\niconst 1 1\niconst 2 2\nret2 1 2\nendfunc\n";
    assert!(compile_err_for_ir(bad_ret2).contains("requires 2 return values"));

    let overflow_nargs = "func main 0 int\nsalloc 1 Point 18446744073709551615\niconst 2 0\nret 2\nendfunc\n";
    assert!(compile_err_for_ir(overflow_nargs).contains("overflow"));
}

#[test]
fn a_length_call_is_nonneg_unless_a_function_has_its_name() {
    use crate::ir_consumer::passes::nonneg::var_ranges;
    let body = vec![
        vec!["iconst", "1", "0"],
        vec!["store", "bytes_len", "1"],
        vec!["call", "2", "bytes_len", "int", "1", "1"],
        vec!["store", "x", "2"],
    ];
    let is_nonneg = |is_own: fn(&str) -> bool| {
        var_ranges(&body, &[], |_| false, is_own)
            .get("x")
            .is_some_and(|r| r.is_nonneg())
    };
    assert!(is_nonneg(|_| false), "a variable called bytes_len is not what the call names");
    assert!(!is_nonneg(|name| name == "bytes_len"));
}

#[test]
fn stale_closure_local_reassignment_does_not_reuse_cached_fn_ptr() {
    // C-05: loading `old_f` from `f`, reassigning `f = g`, calling `g`, then
    // calling `old_f` must validate and load distinct fn pointers by SSA Value.
    let mut codegen = crate::create_codegen().expect("create codegen");
    let runtime_funcs =
        crate::runtime_imports::declare_runtime_functions(&mut codegen.module)
            .expect("declare runtime functions");
    let mut sig = codegen.module.make_signature();
    sig.params.push(AbiParam::new(types::I64));
    sig.returns.push(AbiParam::new(types::I64));
    let f_id = codegen
        .module
        .declare_function("f_body", Linkage::Local, &sig)
        .expect("declare f_body");
    let g_id = codegen
        .module
        .declare_function("g_body", Linkage::Local, &sig)
        .expect("declare g_body");
    let mut declared_funcs = HashMap::new();
    declared_funcs.insert("f_body".to_string(), f_id);
    declared_funcs.insert("g_body".to_string(), g_id);
    let empty_lits = HashMap::new();
    let empty_structs = HashSet::new();
    let empty_globals = HashMap::new();
    let mctx = ModuleCtx {
        runtime_funcs: &runtime_funcs,
        declared_funcs: &declared_funcs,
        c_functions: &Default::default(),
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &empty_globals,
        str_globals: &[],
        preempt_flag: None,
        runtime_switches: None,
        invalid_sentinel: None,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: true,
    };
    let lines = vec![
        "closure_ref 1 f_body",
        "store f 1",
        "closure_ref 2 g_body",
        "load 3 f",
        "store f 2",
        "load 4 f",
        "callc 5 4 int 0",
        "callc 6 3 int 0",
        "add 7 5 6",
        "ret 7",
    ];
    let func = compile_ir_function(&mut codegen, &mctx, "main", "int", &[], &lines)
        .expect("closure reassignment IR must compile");
    let clif = func.display().to_string();
    assert_eq!(clif.matches("call_indirect").count(), 2, "{clif}");
    let fallback = clif_call(&clif, &runtime_funcs, "pith_closure_get_fn");
    assert_eq!(
        clif.matches(&fallback).count(),
        2,
        "expected distinct handle validation for both SSA closure values:\n{clif}"
    );
}

#[test]
fn single_def_closure_callc_devirtualizes_to_direct_call() {
    let mut codegen = crate::create_codegen().expect("create codegen");
    let runtime_funcs =
        crate::runtime_imports::declare_runtime_functions(&mut codegen.module)
            .expect("declare runtime functions");
    let mut sig = codegen.module.make_signature();
    sig.params.push(AbiParam::new(types::I64));
    sig.params.push(AbiParam::new(types::I64));
    sig.returns.push(AbiParam::new(types::I64));
    let f_id = codegen
        .module
        .declare_function("f_body", Linkage::Local, &sig)
        .expect("declare f_body");
    let mut declared_funcs = HashMap::new();
    declared_funcs.insert("f_body".to_string(), f_id);
    let empty_lits = HashMap::new();
    let empty_structs = HashSet::new();
    let empty_globals = HashMap::new();
    let mctx = ModuleCtx {
        runtime_funcs: &runtime_funcs,
        declared_funcs: &declared_funcs,
        c_functions: &Default::default(),
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &empty_globals,
        str_globals: &[],
        preempt_flag: None,
        runtime_switches: None,
        invalid_sentinel: None,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: true,
    };
    let lines = vec![
        "closure_stack 1 f_body",
        "store f 1",
        "iconst 2 41",
        "load 3 f",
        "callc 4 3 int 1 2",
        "ret 4",
    ];
    let func = compile_ir_function(&mut codegen, &mctx, "main", "int", &[], &lines)
        .expect("single-def closure IR must compile");
    let clif = func.display().to_string();
    assert!(
        !clif.contains("call_indirect"),
        "expected direct call devirtualization for single-def closure:\n{clif}"
    );
    assert!(
        clif.contains(&format!("u0:{} ", f_id.as_u32())),
        "expected direct call to f_body:\n{clif}"
    );
    assert!(
        clif.contains(" = call fn"),
        "expected direct call instruction:\n{clif}"
    );
}

#[test]
fn bytes_read_word_wrapper_remains_inline_candidate_with_hoistable_header() {
    let mut codegen = crate::create_codegen().expect("create codegen");
    let runtime_funcs =
        crate::runtime_imports::declare_runtime_functions(&mut codegen.module)
            .expect("declare runtime functions");
    let empty_funcs = HashMap::new();
    let empty_lits = HashMap::new();
    let empty_structs = HashSet::new();
    let empty_globals = HashMap::new();
    let sentinel_id = codegen
        .module
        .declare_data(
            "PITH_INVALID_HANDLE_SENTINEL",
            Linkage::Import,
            false,
            false,
        )
        .expect("declare sentinel");
    let mctx = ModuleCtx {
        runtime_funcs: &runtime_funcs,
        declared_funcs: &empty_funcs,
        c_functions: &Default::default(),
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &empty_globals,
        str_globals: &[],
        preempt_flag: None,
        runtime_switches: None,
        invalid_sentinel: Some(sentinel_id),
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: true,
    };
    let lines = vec![
        "load 1 data",
        "load 2 off",
        "load 3 count",
        "call 4 bytes_read_word int 3 1 2 3",
        "ret 4",
    ];
    let params = vec!["data".to_string(), "off".to_string(), "count".to_string()];
    let func = compile_ir_function(
        &mut codegen,
        &mctx,
        "std_bytes_read_word",
        "int",
        &params,
        &lines,
    )
    .expect("bytes_read_word wrapper must compile");
    let clif = func.display().to_string();
    assert!(
        is_inline_candidate("std_bytes_read_word", &func),
        "bytes_read_word wrapper must remain under INLINE_MAX_INSTS:\n{clif}"
    );
    assert!(
        clif.contains(" table"),
        "bytes_read_word header loads must carry HEADER_FLAGS (table, not readonly):\n{clif}"
    );
    assert!(
        !clif.contains("can_move") && !clif.contains("notrap"),
        "bytes_read_word header loads must not carry speculative notrap/can_move flags:\n{clif}"
    );
    assert!(
        !clif.contains("readonly"),
        "bytes_read_word header loads must not be readonly (stale handles must re-check magic after release):\n{clif}"
    );
}

#[test]
fn source_location_directives_compile() {
    let ir = "\
file 1 \"app.pith\"
func_meta main 1 1 \"main\"
func main 0 int
loc 2
iconst 1 7
loc 3
ret 1
endfunc
";
    let mut codegen = crate::create_codegen().expect("codegen");
    let no_runtime = HashMap::new();
    let funcs =
        super::compile_from_ir(&mut codegen, ir, &no_runtime).expect("loc directives must compile");
    assert!(funcs.contains_key("main"));
}

#[test]
fn scan_known_closures_ignores_branch_only_local_closure_store() {
    // CG-H3: a closure stored only inside a branch (after `brif`/`label`) must
    // not be marked unconditionally known by `scan_known_closures`.
    let lines = vec![
        "load 1 cond",
        "brif 1 Lset Lafter",
        "label Lset",
        "closure_ref 2 __lambda_0",
        "store f 2",
        "jmp Lafter",
        "label Lafter",
        "load 3 f",
        "callc 4 3 int 0",
        "ret 4",
    ];
    let tokenized: Vec<Vec<&str>> = lines.iter().map(|l| l.split_whitespace().collect()).collect();
    let params = vec!["cond".to_string()];
    let known_regs =
        super::passes::scans::scan_known_closures(&tokenized, &params, &HashMap::new());
    assert!(
        !known_regs.contains_key(&3),
        "load of branch-only local `f` must not mark reg 3 known"
    );
}

#[test]
fn shadowed_short_runtime_name_compiles_with_integer_add() {
    // Calling a user `func pow 2 int` and adding 1 must lower to iadd, not fadd. The call
    // names the function, also beside a variable and a struct called `pow`.
    let ir = "\
func pow 2 int
param x word
param y word
load 1 x
load 2 y
mul 3 1 2
ret 3
endfunc
func main 0 int
iconst 1 3
iconst 2 4
store pow 2
call 3 pow int 2 1 2
store z 3
load 4 z
iconst 5 1
add 6 4 5
ret 6
endfunc
";
    let mut codegen = crate::create_codegen().expect("codegen");
    let runtime = crate::declare_runtime_functions(&mut codegen.module).expect("runtime");
    let mut sig = codegen.module.make_signature();
    sig.params.push(AbiParam::new(types::I64));
    sig.params.push(AbiParam::new(types::I64));
    sig.returns.push(AbiParam::new(types::I64));
    let pow_id = codegen
        .module
        .declare_function("pow_user", Linkage::Local, &sig)
        .expect("declare");
    let mut declared_funcs = HashMap::new();
    declared_funcs.insert("pow".to_string(), pow_id);
    let empty_lits = HashMap::new();
    let structs = HashSet::from(["pow".to_string()]);
    let empty_globals = HashMap::new();
    let mctx = ModuleCtx {
        runtime_funcs: &runtime,
        declared_funcs: &declared_funcs,
        c_functions: &Default::default(),
        string_lits: &empty_lits,
        struct_names: &structs,
        global_data: &empty_globals,
        str_globals: &[],
        preempt_flag: None,
        runtime_switches: None,
        invalid_sentinel: None,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: false,
    };
    let main_lines = vec![
        "iconst 1 3",
        "iconst 2 4",
        "store pow 2",
        "call 3 pow int 2 1 2",
        "store z 3",
        "load 4 z",
        "iconst 5 1",
        "add 6 4 5",
        "ret 6",
    ];
    let func = compile_ir_function(&mut codegen, &mctx, "main", "int", &[], &main_lines)
        .expect("shadowed pow must compile");
    let clif = func.display().to_string();
    assert!(!clif.contains("fadd"), "shadowed pow must not promote to fadd:\n{clif}");
    assert!(clif.contains("iadd"), "expected integer iadd:\n{clif}");
    assert!(!clif.contains("call_indirect"), "a variable took the call:\n{clif}");
    compile_with_runtime_for_ir(ir).expect("full module with shadowed pow compiles");
}

#[test]
fn rcall_opt_pair_validates_arity_and_shadowing() {
    let bad_arity_opt = "\
func main 0 int
rcall 1 2 pith_list_get_opt_pair int 0
ret 1
endfunc
";
    let err = compile_with_runtime_for_ir(bad_arity_opt)
        .expect_err("wrong arity on opt-pair rcall must return CompileError")
        .to_string();
    assert!(
        err.contains("passes 0 args, expected 2"),
        "expected arity error on opt-pair rcall, got: {err}"
    );
}

#[test]
fn struct_fast_path_guards_against_4096_byte_null_page() {
    // CG-H2: `ptr_is_struct_addressable` must check `>= 4096`, not `>= STRUCT_HEADER (32)`.
    let mut codegen = crate::create_codegen().expect("codegen");
    let runtime = crate::declare_runtime_functions(&mut codegen.module).expect("runtime");
    let switches = codegen
        .module
        .declare_data("PITH_RUNTIME_SWITCHES", Linkage::Import, false, false)
        .expect("switches");
    let empty_funcs = HashMap::new();
    let empty_lits = HashMap::new();
    let empty_structs = HashSet::new();
    let empty_globals = HashMap::new();
    let mctx = ModuleCtx {
        runtime_funcs: &runtime,
        declared_funcs: &empty_funcs,
        c_functions: &Default::default(),
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &empty_globals,
        str_globals: &[],
        preempt_flag: None,
        runtime_switches: Some(switches),
        invalid_sentinel: None,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: true,
    };
    let body = vec![
        "load 1 p",
        "call 2 pith_struct_retain void 1 1",
        "iconst 3 0",
        "ret 3",
    ];
    let func = compile_ir_function(
        &mut codegen,
        &mctx,
        "retain_test",
        "int",
        &["p".to_string()],
        &body,
    )
    .expect("struct retain fast path must compile");
    let clif = func.display().to_string();
    assert!(
        clif.contains("icmp_imm uge") && clif.contains("4096"),
        "expected 4096-byte null-page guard in ptr_is_struct_addressable:\n{clif}"
    );
}

#[test]
fn module_handles_global_before_func_nonzero_startup_arity_and_param_shadowing() {
    // CG-H4(a): `global x` declared BEFORE `func x` must rename the global data symbol
    // and compile cleanly without a symbol collision error.
    let global_before_func = "\
global x 42
func x 0 int
load 1 x
ret 1
endfunc
func main 0 int
call 1 x int 0
ret 1
endfunc
";
    compile_with_runtime_for_ir(global_before_func)
        .expect("global declared before function of same name must compile");

    // CG-H4(b): non-0-arg functions matching startup prefixes (`__init_globals*`,
    // `*__cc_register_tracers*`, `__init_globals`) must not get an invalid 0-arg call in main.
    let nonzero_startup = "\
func __init_globals 1 int
param a word
load 1 a
ret 1
endfunc
func __init_globals_mod 1 int
param a word
load 1 a
ret 1
endfunc
func mod$__cc_register_tracers 2 void
param a word
param b word
iconst 1 0
ret 1
endfunc
func main 0 int
iconst 1 7
call 2 __init_globals int 1 1
call 3 __init_globals_mod int 1 2
call 4 mod$__cc_register_tracers void 2 1 2
ret 3
endfunc
";
    compile_with_runtime_for_ir(nonzero_startup)
        .expect("non-0-arg startup-named functions must not break emit_main_prologue");

    // CG-H4(c): parameter `x` shadows `global x` in `lower_load` and `lower_store`,
    // while a function without param `x` still loads/stores the global.
    let mut codegen = crate::create_codegen().expect("codegen");
    let runtime = crate::declare_runtime_functions(&mut codegen.module).expect("runtime");
    let gx = codegen
        .module
        .declare_data("gx_test", Linkage::Local, true, false)
        .expect("declare global");
    let gs = codegen
        .module
        .declare_data("gs_test", Linkage::Local, true, false)
        .expect("declare str global");
    let mut globals = HashMap::new();
    globals.insert("x".to_string(), Global { data: gx, flags: MemFlags::new() });
    globals.insert("s".to_string(), Global { data: gs, flags: MemFlags::new() });
    let empty_funcs = HashMap::new();
    let empty_lits = HashMap::new();
    let empty_structs = HashSet::new();
    let mctx = ModuleCtx {
        runtime_funcs: &runtime,
        declared_funcs: &empty_funcs,
        c_functions: &Default::default(),
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &globals,
        str_globals: &[],
        preempt_flag: None,
        runtime_switches: None,
        invalid_sentinel: None,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: false,
    };
    let shadowed_body = vec![
        "load 1 x",
        "iconst 2 1",
        "add 3 1 2",
        "store x 3",
        "load 4 x",
        "load 5 s",
        "add 6 4 5",
        "ret 6",
    ];
    let shadowed_fn = compile_ir_function(
        &mut codegen,
        &mctx,
        "uses_params",
        "int",
        &["x".to_string(), "s".to_string()],
        &shadowed_body,
    )
    .expect("param-shadowed global must compile");
    let shadowed_clif = shadowed_fn.display().to_string();
    assert!(
        !shadowed_clif.contains("global_value"),
        "param `x` and `s` must shadow globals instead of loading/storing global_value:\n{shadowed_clif}"
    );
    assert!(
        !shadowed_clif.contains("text_join_2"),
        "word param `s` shadowing string global must not tag load as string:\n{shadowed_clif}"
    );

    let unshadowed_body = vec!["load 1 x", "iconst 2 5", "store x 2", "ret 1"];
    let global_fn = compile_ir_function(
        &mut codegen,
        &mctx,
        "uses_global",
        "int",
        &[],
        &unshadowed_body,
    )
    .expect("unshadowed global load/store must compile");
    let global_clif = global_fn.display().to_string();
    assert!(
        global_clif.contains("global_value") && global_clif.contains("store"),
        "unshadowed global must still load/store global_value:\n{global_clif}"
    );
}

fn compile_test_fn(params: &[&str], body: &[&str]) -> cranelift::codegen::ir::Function {
    compile_test_fn_with(params, body, false).0
}

/// Also gives the number of the function that a poll calls.
fn compile_test_fn_with(
    params: &[&str],
    body: &[&str],
    has_polls: bool,
) -> (cranelift::codegen::ir::Function, u32) {
    let mut codegen = crate::create_codegen().expect("codegen");
    let runtime_funcs = crate::declare_runtime_functions(&mut codegen.module).expect("runtime");
    let empty_funcs = HashMap::new();
    let empty_lits = HashMap::new();
    let empty_structs = HashSet::new();
    let empty_globals = HashMap::new();
    let invalid_sentinel = Some(
        codegen
            .module
            .declare_data(
                "PITH_INVALID_HANDLE_SENTINEL",
                Linkage::Import,
                false,
                false,
            )
            .expect("declare PITH_INVALID_HANDLE_SENTINEL"),
    );
    let preempt_flag = has_polls.then(|| {
        codegen
            .module
            .declare_data("PITH_PREEMPT_REQUESTED", Linkage::Import, false, false)
            .expect("declare PITH_PREEMPT_REQUESTED")
    });
    let mctx = ModuleCtx {
        runtime_funcs: &runtime_funcs,
        declared_funcs: &empty_funcs,
        c_functions: &Default::default(),
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &empty_globals,
        str_globals: &[],
        preempt_flag,
        runtime_switches: None,
        invalid_sentinel,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: true,
    };
    let param_names: Vec<String> = params.iter().map(|s| s.to_string()).collect();
    let func = compile_ir_function(
        &mut codegen,
        &mctx,
        "test_fn",
        "int",
        &param_names,
        body,
    )
    .expect("compile_test_fn");
    (func, runtime_funcs["pith_green_maybe_yield"].as_u32())
}

/// How many loops are around each poll in loops nested in each other. Each loop has the
/// lines that put its start in register 1, and the line that puts its bound in register
/// 2. `pass` is what the innermost does.
fn poll_depths(loops: &[(&str, &str)], pass: &[&str]) -> Vec<usize> {
    use cranelift::codegen::ir::Opcode;
    use cranelift::codegen::{
        dominator_tree::DominatorTree, flowgraph::ControlFlowGraph, loop_analysis::LoopAnalysis,
    };
    let mut body = Vec::new();
    for (n, (start, bound)) in loops.iter().enumerate() {
        body.extend(start.split("; ").map(str::to_string));
        body.extend([
            format!("store i{n} 1"),
            format!("label L{n}"),
            format!("load 1 i{n}"),
            bound.to_string(),
            "lt 3 1 2".to_string(),
            format!("brif 3 B{n} E{n}"),
            format!("label B{n}"),
        ]);
    }
    body.extend(pass.iter().map(|line| line.to_string()));
    for n in (0..loops.len()).rev() {
        body.extend([
            format!("load 4 i{n}"),
            "iconst 5 1".to_string(),
            "addnsw 6 4 5".to_string(),
            format!("store i{n} 6"),
            format!("jmp L{n}"),
            format!("label E{n}"),
        ]);
    }
    body.push("ret 0".to_string());
    let body: Vec<&str> = body.iter().map(String::as_str).collect();
    let (mut func, yield_idx) = compile_test_fn_with(&["n"], &body, true);
    super::post_passes::loop_poll::batch_loop_polls(&mut func, yield_idx);
    let flags = cranelift::codegen::settings::Flags::new(cranelift::codegen::settings::builder());
    cranelift::codegen::verify_function(&func, &flags).expect("the function is valid");

    let cfg = ControlFlowGraph::with_function(&func);
    let domtree = DominatorTree::with_function(&func, &cfg);
    let mut analysis = LoopAnalysis::new();
    analysis.compute(&func, &cfg, &domtree);
    // the only memory they read is the doorbell
    let has_poll = |&block: &cranelift::prelude::Block| {
        let mut insts = func.layout.block_insts(block);
        insts.any(|inst| func.dfg.insts[inst].opcode() == Opcode::Load)
    };
    let around = |block| {
        let inner = analysis.innermost_loop(block);
        std::iter::successors(inner, |&lp| analysis.loop_parent(lp)).count()
    };
    let mut depths: Vec<usize> = func.layout.blocks().filter(has_poll).map(around).collect();
    depths.sort_unstable();
    depths
}

const ZERO: &str = "iconst 1 0";
const TO_N: (&str, &str) = (ZERO, "load 2 n");
const TO_4: (&str, &str) = (ZERO, "iconst 2 4");
const TO_64: (&str, &str) = (ZERO, "iconst 2 64");

#[test]
fn a_loop_with_few_passes_polls_once_ahead() {
    for bound in ["iconst 2 0", "iconst 2 4", "iconst 2 64"] {
        assert_eq!(poll_depths(&[(ZERO, bound)], &[]), [0], "{bound}");
    }
    assert_eq!(poll_depths(&[TO_4, TO_4, TO_4], &[]), [0]);
    // a triangle starts from the counter of the loop around it
    let after = "load 7 i0; iconst 8 1; add 1 7 8";
    assert_eq!(poll_depths(&[TO_4, (after, "iconst 2 4")], &[]), [0]);
}

#[test]
fn a_loop_that_may_take_long_polls_in_its_passes() {
    // one pass too many, or from a start that may be far below zero
    for lp in [
        (ZERO, "iconst 2 65"),
        TO_N,
        ("iconst 1 -9000000000000000000", "iconst 2 4"),
        ("load 1 n", "iconst 2 4"),
    ] {
        assert_eq!(poll_depths(&[lp], &[]), [1], "{lp:?}");
    }
    // few passes that call something
    assert_eq!(poll_depths(&[TO_4], &["call 9 time int 0"]), [1]);
    // few passes at each level, and too much in all
    let polls = poll_depths(&[TO_64, TO_64, TO_64], &[]);
    assert!(polls.contains(&1) && polls.contains(&2), "{polls:?}");
}

#[test]
fn a_short_loop_leaves_the_poll_to_the_loop_around_it() {
    assert_eq!(poll_depths(&[TO_N, TO_4], &[]), [1]);
    // a pass of the outer loop could hold many of the longer ones
    assert_eq!(poll_depths(&[TO_N, TO_64], &["load 9 i1", "store t 9"]), [1, 1]);
}

#[test]
fn interval_bounds_elide_overflow_checks_and_nonneg_div_lowers_to_udiv_urem() {
    let body = [
        "load 1 x",
        "iconst 2 511",
        "band 3 1 2",
        "load 4 y",
        "iconst 5 40",
        "shr 6 4 5",
        "addc 7 3 6",
        "subc 8 3 6",
        "iconst 9 255",
        "band 10 1 9",
        "band 11 4 9",
        "mulc 12 10 11",
        "addc 13 7 8",
        "addc 14 13 12",
        "iconst 15 8",
        "div 16 10 15",
        "iconst 17 7",
        "mod 18 10 17",
        "addc 19 16 18",
        "addc 20 14 19",
        "ret 20",
    ];
    let clif = compile_test_fn(&["x", "y"], &body).display().to_string();
    assert!(
        !clif.contains("trapnz")
            && !clif.contains("sadd_overflow")
            && !clif.contains("smul_overflow"),
        "masked/shifted bounded arithmetic must elide all overflow checks:\n{clif}"
    );
    assert!(
        clif.contains("udiv")
            && clif.contains("urem")
            && !clif.contains("sdiv")
            && !clif.contains("srem"),
        "non-negative dividend with positive constant divisor must lower to udiv/urem:\n{clif}"
    );

    // Unbounded signed parameters must keep overflow checks and signed division
    // with cold error blocks.
    let unchecked_body = [
        "load 1 a",
        "load 2 b",
        "addc 3 1 2",
        "div 4 3 2",
        "ret 4",
    ];
    let unchecked_clif = compile_test_fn(&["a", "b"], &unchecked_body)
        .display()
        .to_string();
    assert!(
        unchecked_clif.contains("sadd_overflow") && unchecked_clif.contains("trapnz"),
        "unbounded addc must retain overflow trap:\n{unchecked_clif}"
    );
    assert!(
        unchecked_clif.contains("sdiv") && !unchecked_clif.contains("udiv"),
        "signed division of unbounded params must stay sdiv:\n{unchecked_clif}"
    );
    let cold_blocks = unchecked_clif
        .lines()
        .filter(|l| l.trim_end().ends_with(" cold:"))
        .count();
    assert!(
        cold_blocks >= 2,
        "div zero_error and overflow_error blocks must both be marked cold:\n{unchecked_clif}"
    );
}

#[test]
fn runtime_calls_are_marked_colocated() {
    let body = ["load 1 s", "call 2 pith_cstring_len int 1 1", "ret 2"];
    let clif = compile_test_fn(&["s"], &body).display().to_string();
    let runtime_decls: Vec<&str> = clif
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("fn") && l.contains(" u0:"))
        .collect();
    assert!(
        !runtime_decls.is_empty(),
        "expected runtime declarations:\n{clif}"
    );
    assert!(
        runtime_decls.iter().all(|l| l.contains("colocated")),
        "runtime FuncRefs from cached_func_ref must be colocated:\n{clif}"
    );
}

#[test]
fn conversions_between_a_float_and_its_bits_call_nothing() {
    for name in ["float_from_bits", "pith_float_from_bits32"] {
        let back = name.replace("from", "to");
        let body = [
            "load 1 x",
            &format!("call 2 {name} float 1 1"),
            &format!("call 3 {back} int 1 2"),
            "ret 3",
        ];
        let clif = compile_test_fn(&["x"], &body).display().to_string();
        assert!(!clif.contains("call "), "{name} and {back} are moves:\n{clif}");
    }
}

#[test]
fn int_to_float_and_float_to_int_emit_inline_fast_paths() {
    let body = [
        "load 1 x",
        "call 2 pith_int_to_float float 1 1",
        "fconst 3 1.5",
        "fadd 4 2 3",
        "call 5 pith_float_to_int int 1 4",
        "ret 5",
    ];
    let clif = compile_test_fn(&["x"], &body).display().to_string();
    assert!(
        clif.contains("fcvt_from_sint"),
        "pith_int_to_float must inline to fcvt_from_sint:\n{clif}"
    );
    assert!(
        clif.contains("fadd"),
        "explicit fadd must lower to CLIF fadd:\n{clif}"
    );
    assert!(
        clif.contains("fcvt_to_sint") && clif.contains("fcmp ge") && clif.contains("fcmp lt"),
        "pith_float_to_int must emit IEEE-754 range-checked fcvt_to_sint:\n{clif}"
    );
    let cold_blocks = clif
        .lines()
        .filter(|l| l.trim_end().ends_with(" cold:"))
        .count();
    assert!(
        cold_blocks >= 1,
        "pith_float_to_int slow fallback must be marked cold:\n{clif}"
    );
    // Only the slow fallback for pith_float_to_int should remain as a call;
    // pith_int_to_float should have zero calls.
    let call_lines: Vec<&str> = clif
        .lines()
        .filter(|l| l.trim_start().starts_with("v") && l.contains(" = call "))
        .collect();
    assert_eq!(
        call_lines.len(),
        1,
        "expected only the single cold fallback call for pith_float_to_int:\n{clif}"
    );
}

#[test]
fn min_max_clamp_and_abs_emit_inline_fast_paths() {
    let body = [
        "load 1 a",
        "load 2 b",
        "load 3 c",
        "call 4 min int 2 1 2",
        "call 5 max int 2 4 3",
        "call 6 clamp int 3 5 1 2",
        "call 7 abs int 1 6",
        "ret 7",
    ];
    let clif = compile_test_fn(&["a", "b", "c"], &body).display().to_string();
    assert!(
        clif.contains("smin "),
        "min must lower to inline CLIF smin:\n{clif}"
    );
    assert!(
        clif.contains("smax "),
        "max must lower to inline CLIF smax:\n{clif}"
    );
    assert!(
        clif.contains("select "),
        "clamp must lower to branchless CLIF select:\n{clif}"
    );
    assert!(
        clif.contains("iabs"),
        "abs must lower to inline CLIF iabs:\n{clif}"
    );
    let cold_blocks = clif
        .lines()
        .filter(|l| l.trim_end().ends_with(" cold:"))
        .count();
    assert!(
        cold_blocks >= 1,
        "abs i64::MIN overflow fallback must be marked cold:\n{clif}"
    );
    // Only the cold fallback for abs(i64::MIN) should remain as a call;
    // min, max, and clamp must emit zero runtime calls.
    let call_lines: Vec<&str> = clif
        .lines()
        .filter(|l| l.trim_start().starts_with("v") && l.contains(" = call "))
        .collect();
    assert_eq!(
        call_lines.len(),
        1,
        "expected only the single cold fallback call for abs:\n{clif}"
    );
}

#[test]
fn inline_list_get_opt_uses_header_flags() {
    let body = [
        "load 1 xs",
        "load 2 idx",
        "rcall 4 5 pith_list_get_opt_pair int 2 1 2",
        "brif 4 L1 L2",
        "label L1",
        "ret 5",
        "label L2",
        "iconst 8 0",
        "ret 8",
    ];
    let clif = compile_test_fn(&["xs", "idx"], &body).display().to_string();
    assert!(
        !clif.contains("pith_list_get_opt"),
        "pith_list_get_opt_pair rcall must lower inline:\n{clif}"
    );
    assert!(
        clif.contains("table"),
        "inline_list_get_opt header probes must carry HEADER_FLAGS (table):\n{clif}"
    );
    assert!(
        clif.contains("heap"),
        "inline_list_get_opt element read must carry ELEM_FLAGS (heap):\n{clif}"
    );
    assert!(
        clif.lines().any(|l| l.trim_end().ends_with(" cold:")),
        "inline_list_get_opt miss path must be marked cold:\n{clif}"
    );
}

#[test]
fn interprocedural_header_preserving_user_funcs_admits_pure_and_safe_release_only() {
    use super::inliner::{collect_header_preserving_user_funcs, BuiltFunc};
    use super::post_passes::loop_hoist::HoistCallSets;
    use cranelift::codegen::ir::UserExternalName;

    let mut codegen = crate::create_codegen().expect("codegen");
    let runtime_funcs = crate::runtime_imports::declare_runtime_functions(&mut codegen.module)
        .expect("declare runtime functions");
    let invalid_sentinel = Some(
        codegen
            .module
            .declare_data(
                "PITH_INVALID_HANDLE_SENTINEL",
                Linkage::Import,
                false,
                false,
            )
            .expect("sentinel"),
    );

    // Declare 4 user functions:
    // 1. pure_leaf: arithmetic only
    // 2. safe_release_helper: retains param, calls pure_leaf, releases param,
    //    plus an unreachable dead release after `ret` (mirroring Pith IR).
    // 3. mutating_helper: calls pith_list_push_value (must be rejected)
    // 4. indirect_helper: performs callc (must be rejected)
    let mut declared_funcs: HashMap<String, FuncId> = HashMap::new();
    for (name, arity) in [
        ("pure_leaf", 1),
        ("safe_release_helper", 1),
        ("mutating_helper", 2),
        ("indirect_helper", 1),
    ] {
        let mut sig = codegen.module.make_signature();
        for _ in 0..arity {
            sig.params.push(AbiParam::new(types::I64));
        }
        sig.returns.push(AbiParam::new(types::I64));
        let fid = codegen
            .module
            .declare_function(name, Linkage::Local, &sig)
            .expect("declare user fn");
        declared_funcs.insert(name.to_string(), fid);
    }

    let empty_lits = HashMap::new();
    let empty_structs: HashSet<String> = HashSet::new();
    let empty_globals = HashMap::new();
    let mctx = ModuleCtx {
        runtime_funcs: &runtime_funcs,
        declared_funcs: &declared_funcs,
        c_functions: &Default::default(),
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &empty_globals,
        str_globals: &[],
        preempt_flag: None,
        runtime_switches: None,
        invalid_sentinel,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: true,
    };

    let build_one = |codegen: &mut crate::CodeGen, name: &str, params: &[&str], body: &[&str]| {
        let pnames: Vec<String> = params.iter().map(|s| s.to_string()).collect();
        let func = compile_ir_function(codegen, &mctx, name, "int", &pnames, body)
            .expect("compile helper");
        BuiltFunc {
            func_id: declared_funcs[name],
            func_name: name.to_string(),
            display_name: name.to_string(),
            def_loc: 0,
            func,
        }
    };

    let pure_fn = build_one(
        &mut codegen,
        "pure_leaf",
        &["x"],
        &["load 1 x", "iconst 2 1", "add 3 1 2", "ret 3"],
    );
    let safe_rel_fn = build_one(
        &mut codegen,
        "safe_release_helper",
        &["xs"],
        &[
            "load 1 xs",
            "call 2 pith_list_retain_handle void 1 1",
            "call 3 pure_leaf int 1 1",
            "call 4 pith_list_release_handle void 1 1",
            "ret 3",
            // Unreachable tail release (as emitted after explicit `return`).
            "load 5 xs",
            "call 6 pith_list_release_handle void 1 5",
            "iconst 7 0",
            "ret 7",
        ],
    );
    let mutating_fn = build_one(
        &mut codegen,
        "mutating_helper",
        &["xs", "v"],
        &[
            "load 1 xs",
            "load 2 v",
            "call 3 pith_list_push_value void 2 1 2",
            "iconst 4 0",
            "ret 4",
        ],
    );
    let indirect_fn = build_one(
        &mut codegen,
        "indirect_helper",
        &["f"],
        &["load 1 f", "callc 2 1 int 0", "ret 2"],
    );
    let _ = UserExternalName::new(0, 0);

    let resolve = |names: &[&str]| -> Vec<u32> {
        names
            .iter()
            .filter_map(|n| runtime_funcs.get(*n).map(|id| id.as_u32()))
            .collect()
    };
    let keep_calls = resolve(pith_backend_shared::loop_calls::LOOP_KEEP_CALLS);
    let retain_list = resolve(pith_backend_shared::loop_calls::LOOP_RETAIN_LIST_CALLS);
    let release_list = resolve(pith_backend_shared::loop_calls::LOOP_RELEASE_LIST_CALLS);
    let hoist_calls = HoistCallSets {
        keep_calls: &keep_calls,
        retain_list: &retain_list,
        release_list: &release_list,
        ..HoistCallSets::default()
    };

    let built = vec![pure_fn, safe_rel_fn, mutating_fn, indirect_fn];
    let keep = collect_header_preserving_user_funcs(&built, &hoist_calls);
    assert!(
        keep.contains(&declared_funcs["pure_leaf"].as_u32()),
        "pure leaf user function must qualify"
    );
    assert!(
        keep.contains(&declared_funcs["safe_release_helper"].as_u32()),
        "helper with matched retain+release and unreachable tail cleanup must qualify"
    );
    assert!(
        !keep.contains(&declared_funcs["mutating_helper"].as_u32()),
        "mutating helper calling pith_list_push_value must not qualify"
    );
    assert!(
        !keep.contains(&declared_funcs["indirect_helper"].as_u32()),
        "helper with indirect call must not qualify"
    );
}

#[test]
fn green_preempt_safepoint_uses_preserve_all_yield_stub() {
    let ir = "\
func spin 1 int
param n
iconst 0 0
store i 0
label L0
load 1 i
load 2 n
lt 3 1 2
brif 3 L1 L2
label L1
load 4 i
iconst 5 1
addnsw 6 4 5
store i 6
jmp L0
label L2
load 7 i
ret 7
endfunc
func main 0 int
iconst 0 10
call 1 spin int 1 0
ret 1
endfunc
";
    let mut codegen = crate::create_codegen().expect("codegen");
    let runtime_funcs = crate::runtime_imports::declare_runtime_functions(&mut codegen.module)
        .expect("runtime funcs");
    let mut opts = pith_backend_shared::options::CompileOptions::from_env().expect("opts");
    opts.green_preempt = true;
    let declared =
        super::compile_from_ir_with_options(&mut codegen, ir, &runtime_funcs, &opts)
            .expect("compile");
    assert!(declared.contains_key("spin"));
    let obj_bytes = codegen.module.finish().emit().expect("emit object");
    assert!(!obj_bytes.is_empty());
    // The local PreserveAll trampoline symbol must be emitted in the object file.
    use cranelift_object::object::{File, Object, ObjectSymbol};
    let obj_file = File::parse(obj_bytes.as_slice()).expect("parse object");
    let stub_sym = obj_file
        .symbols()
        .find(|s| s.name().ok().is_some_and(|n| n.contains("__pith_safepoint_yield")));
    let spin_sym = obj_file
        .symbols()
        .find(|s| s.name().ok().is_some_and(|n| n == "spin" || n == "_spin"));
    assert!(
        stub_sym.is_some(),
        "expected __pith_safepoint_yield PreserveAll trampoline in compiled object"
    );
    if let (Some(stub), Some(spin)) = (stub_sym, spin_sym) {
        // each function has a section of its own on linux, and an address in the only one on macos
        let place = |symbol: &cranelift_object::object::Symbol<'_, '_>| {
            (symbol.section_index().map(|section| section.0), symbol.address())
        };
        assert!(
            place(&stub) > place(&spin),
            "expected __pith_safepoint_yield to be emitted after user functions (stub={:?}, spin={:?})",
            place(&stub),
            place(&spin)
        );
    }

    // A module whose only loop already makes another System V call should not
    // emit the PreserveAll trampoline.
    let ir_with_call = "\
func spin_call 1 int
param n
iconst 0 0
store i 0
label L0
load 1 i
load 2 n
lt 3 1 2
brif 3 L1 L2
label L1
call 4 time int 0
load 5 i
iconst 6 1
addnsw 7 5 6
store i 7
jmp L0
label L2
load 8 i
ret 8
endfunc
func main 0 int
iconst 0 10
call 1 spin_call int 1 0
ret 1
endfunc
";
    let mut cg2 = crate::create_codegen().expect("codegen");
    let rt2 = crate::runtime_imports::declare_runtime_functions(&mut cg2.module)
        .expect("runtime funcs");
    super::compile_from_ir_with_options(&mut cg2, ir_with_call, &rt2, &opts).expect("compile");
    let obj2 = cg2.module.finish().emit().expect("emit object");
    let file2 = File::parse(obj2.as_slice()).expect("parse object");
    let has_stub2 = file2
        .symbols()
        .any(|s| s.name().ok().is_some_and(|n| n.contains("__pith_safepoint_yield")));
    assert!(
        !has_stub2,
        "did not expect __pith_safepoint_yield when every loop already contains a call"
    );
}

#[test]
fn bytes_mask16_wrappers_remain_inline_candidates_with_hoistable_headers() {
    let mut codegen = crate::create_codegen().expect("create codegen");
    let runtime_funcs =
        crate::runtime_imports::declare_runtime_functions(&mut codegen.module)
            .expect("declare runtime functions");
    let empty_funcs = HashMap::new();
    let empty_lits = HashMap::new();
    let empty_structs = HashSet::new();
    let empty_globals = HashMap::new();
    let sentinel_id = codegen
        .module
        .declare_data(
            "PITH_INVALID_HANDLE_SENTINEL",
            Linkage::Import,
            false,
            false,
        )
        .expect("declare sentinel");
    let mctx = ModuleCtx {
        runtime_funcs: &runtime_funcs,
        declared_funcs: &empty_funcs,
        c_functions: &Default::default(),
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &empty_globals,
        str_globals: &[],
        preempt_flag: None,
        runtime_switches: None,
        invalid_sentinel: Some(sentinel_id),
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: true,
    };

    let cases: [(&str, Vec<String>, Vec<&str>); 3] = [
        (
            "std_bytes_mask_eq16",
            vec!["data".to_string(), "off".to_string(), "byte".to_string()],
            vec![
                "load 1 data",
                "load 2 off",
                "load 3 byte",
                "call 4 bytes_mask_eq16 int 3 1 2 3",
                "ret 4",
            ],
        ),
        (
            "std_bytes_mask_any4_16",
            vec![
                "data".to_string(),
                "off".to_string(),
                "b0".to_string(),
                "b1".to_string(),
                "b2".to_string(),
                "b3".to_string(),
            ],
            vec![
                "load 1 data",
                "load 2 off",
                "load 3 b0",
                "load 4 b1",
                "load 5 b2",
                "load 6 b3",
                "call 7 bytes_mask_any4_16 int 6 1 2 3 4 5 6",
                "ret 7",
            ],
        ),
        (
            "std_bytes_mask_lt16",
            vec!["data".to_string(), "off".to_string(), "bound".to_string()],
            vec![
                "load 1 data",
                "load 2 off",
                "load 3 bound",
                "call 4 bytes_mask_lt16 int 3 1 2 3",
                "ret 4",
            ],
        ),
    ];

    for (name, params, lines) in cases {
        let func = compile_ir_function(&mut codegen, &mctx, name, "int", &params, &lines)
            .expect("bytes_mask* wrapper must compile");
        let clif = func.display().to_string();
        assert!(
            is_inline_candidate(name, &func),
            "{name} wrapper must remain under INLINE_MAX_INSTS:\n{clif}"
        );
        assert!(
            clif.contains(" table"),
            "{name} header loads must carry HEADER_FLAGS (table):\n{clif}"
        );
        assert!(
            !clif.contains("aligned"),
            "{name} vector load must NOT set aligned MemFlags:\n{clif}"
        );
        assert!(
            clif.contains("load.i8x16 heap"),
            "{name} must emit an unaligned I8X16 heap load:\n{clif}"
        );
        assert!(
            clif.contains("vhigh_bits"),
            "{name} must emit vhigh_bits:\n{clif}"
        );
    }
}

#[test]
fn mask_eq16_inlines_to_one_compare_of_16_bytes() {
    let body = ["load 1 start", "load 2 byte", "call 3 pith_mask_eq16 int 2 1 2", "ret 3"];
    let clif = compile_test_fn(&["start", "byte"], &body).display().to_string();
    // the address can be any, so the load must not claim to be aligned
    assert!(clif.contains("load.i8x16 notrap little"), "one load of 16 bytes:\n{clif}");
    assert!(clif.contains("vhigh_bits"), "a bit for each byte:\n{clif}");
    assert!(!clif.contains(" = call "), "no runtime call:\n{clif}");
}

#[test]
fn json_mask16_and_known_length_call_nothing() {
    let body = ["load 1 low", "load 2 high", "call 3 pith_json_mask16 int 2 1 2", "ret 3"];
    let clif = compile_test_fn(&["low", "high"], &body).display().to_string();
    assert!(clif.contains("vhigh_bits"), "a bit for each byte:\n{clif}");
    assert!(!clif.contains(" = call "), "no runtime call:\n{clif}");
    let clif = compile_test_fn(&["text"], &["load 1 text", "call 2 pith_known_length int 1 1", "ret 2"]);
    let clif = clif.display().to_string();
    assert!(clif.contains("iconst.i64 -1"), "no text is known:\n{clif}");
    assert!(!clif.contains(" = call "), "no runtime call:\n{clif}");
}

#[test]
fn int_trailing_zeros_inlines_to_ctz() {
    let body = [
        "load 1 x",
        "call 2 pith_int_trailing_zeros int 1 1",
        "ret 2",
    ];
    let clif = compile_test_fn(&["x"], &body).display().to_string();
    assert!(
        clif.contains("ctz "),
        "pith_int_trailing_zeros must inline to ctz:\n{clif}"
    );
    assert!(
        !clif.contains(" = call "),
        "pith_int_trailing_zeros must have zero runtime calls:\n{clif}"
    );
}

#[test]
fn int_leading_zeros_inlines_to_clz() {
    let body = [
        "load 1 x",
        "call 2 pith_int_leading_zeros int 1 1",
        "ret 2",
    ];
    let clif = compile_test_fn(&["x"], &body).display().to_string();
    assert!(
        clif.contains("clz "),
        "pith_int_leading_zeros must inline to clz:\n{clif}"
    );
    assert!(
        !clif.contains(" = call "),
        "pith_int_leading_zeros must have zero runtime calls:\n{clif}"
    );
}

/// Only a tag that is known here and has a constant saves the call.
#[test]
fn a_unit_variant_is_an_address_when_its_tag_has_a_constant() {
    for (tag, is_constant) in [
        ("iconst 1 0", true),
        ("iconst 1 255", true),
        ("iconst 1 256", false),
        ("iconst 1 -1", false),
        ("load 1 x", false),
    ] {
        let body = [tag, "call 2 pith_unit_variant struct:E 1 1", "ret 2"];
        let clif = compile_test_fn(&["x"], &body).display().to_string();
        assert_eq!(clif.contains("symbol"), is_constant, "{tag}:\n{clif}");
        assert_eq!(!clif.contains(" = call "), is_constant, "{tag}:\n{clif}");
    }
}

#[test]
fn bytes_mask16_and_ctz_loop_compiles_cleanly_through_all_post_passes() {
    let ir = "\
func std_bytes_mask_any4_16 6 int
param data word
param off word
param b0 word
param b1 word
param b2 word
param b3 word
load 6 data
load 7 off
load 8 b0
load 9 b1
load 10 b2
load 11 b3
call 12 bytes_mask_any4_16 int 6 6 7 8 9 10 11
ret 12
endfunc
func scan_mask_loop 2 int
param data word
param sep word
load 2 data
call 3 bytes_len int 1 2
store n 3
iconst 4 0
store i 4
iconst 5 0
store hits 5
label L0
load 6 i
iconst 7 16
addc 8 6 7
load 9 n
lte 10 8 9
brif 10 L1 L2
label L1
load 11 data
load 12 i
load 13 sep
iconst 14 10
load 15 sep
load 16 sep
call 17 std_bytes_mask_any4_16 int 6 11 12 13 14 15 16
store m 17
label L3
load 18 m
iconst 19 0
neq 20 18 19
brif 20 L4 L5
label L4
load 21 m
call 22 pith_int_trailing_zeros int 1 21
load 23 hits
addc 24 23 22
store hits 24
load 25 m
iconst 26 1
subc 27 25 26
band 28 25 27
store m 28
jmp L3
label L5
load 29 i
iconst 30 16
addnsw 31 29 30
store i 31
jmp L0
label L2
load 32 hits
ret 32
endfunc
func main 0 int
iconst 0 0
iconst 1 44
call 2 scan_mask_loop int 2 0 1
ret 2
endfunc
";
    let mut codegen = crate::create_codegen().expect("codegen");
    let runtime_funcs = crate::runtime_imports::declare_runtime_functions(&mut codegen.module)
        .expect("runtime funcs");
    let mut opts = pith_backend_shared::options::CompileOptions::from_env().expect("opts");
    opts.green_preempt = true;
    let declared =
        super::compile_from_ir_with_options(&mut codegen, ir, &runtime_funcs, &opts)
            .expect("mask_any4_16 + ctz loop must compile through all post-passes");
    assert!(declared.contains_key("scan_mask_loop"));
    let obj_bytes = codegen.module.finish().emit().expect("emit object");
    assert!(!obj_bytes.is_empty());
}

/// The callee loads a parameter it never writes twice, so inlining stores the
/// argument in a slot of the caller.
#[test]
fn an_inlined_lambda_with_a_reloaded_parameter_compiles() {
    compile_with_runtime_for_ir(
        "\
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
endfunc
func main 0 int
iconst 1 5
call 2 caller int 1 1
ret 2
endfunc
",
    )
    .expect("inlined multi-def read-only param must compile cleanly");
}

/// The CLIF of a `main` with the array `xs` of 40 bytes, and its address in 1 and a 3 in 2.
fn with_array(body: &str) -> String {
    let ir = format!("func main 0 int\narray xs 40\narray_addr 1 xs\niconst 2 3\n{body}\nret 2\nlabel out\nret 2\nendfunc\n");
    compile_main(&ir, false).0
}

#[test]
fn an_array_index_is_tested_only_when_the_ir_asks() {
    let trap = with_array("array_load 3 f64 1 2 5 trap");
    assert!(trap.contains("explicit_slot 40, align = 16"), "{trap}");
    assert_eq!(trap.matches("icmp_imm ult").count(), 1, "{trap}");
    assert!(trap.contains("load.f64 notrap aligned"), "{trap}");
    assert_eq!(trap.matches("trap user1").count(), 1, "{trap}");
    let label = with_array("array_store 2 u8 1 2 40 out");
    assert_eq!(label.matches("icmp_imm ult").count(), 1, "{label}");
    assert!(!label.contains("trap user1"), "{label}");
    let unchecked = with_array("array_at 3 8 1 2 5 -\narray_load 4 i16 3 2 4 -");
    assert!(!unchecked.contains("icmp_imm ult"), "{unchecked}");
    assert!(unchecked.contains("sextend.i64"), "{unchecked}");
}

#[test]
fn an_array_in_a_struct_is_at_its_offset() {
    let clif = with_array("array_field 3 2 16 40\narray_copy 1 3 40");
    assert!(clif.contains("iadd_imm v"), "{clif}");
    assert_eq!(clif.matches("load.i64 v").count(), 5, "{clif}");
}

#[test]
fn a_long_array_is_copied_by_a_call() {
    let short = with_array("array ys 40\narray_addr 3 ys\narray_copy 3 1 40");
    let long = with_array("array ys 4096\narray zs 4096\narray_addr 3 ys\narray_addr 4 zs\narray_copy 3 4 4096");
    assert_eq!(short.matches("load.i64 v").count(), 5, "{short}");
    assert!(!short.contains("%Memcpy"), "{short}");
    assert!(long.contains("%Memcpy"), "{long}");
}

#[test]
fn no_word_can_be_an_array() {
    for line in ["store t 1", "add 3 1 2", "array_load 3 i64 2 2 5 trap", "call 3 pith_list_len int 1 1"] {
        let built = std::panic::catch_unwind(|| with_array(line));
        assert!(built.is_err(), "{line}");
    }
}

/// The object of a module with `count` functions besides `main`, made on this many cores.
fn object_on_cores(function: &str, count: usize, cores: usize) -> Vec<u8> {
    let functions: String = (0..count).map(|n| function.replace("NAME", &format!("f{n}"))).collect();
    let ir = format!("{functions}func main 0 int\niconst 0 10\ncall 1 f0 int 1 0\nret 1\nendfunc\n");
    let mut codegen = crate::create_codegen().expect("codegen");
    let runtime_funcs = crate::runtime_imports::declare_runtime_functions(&mut codegen.module).expect("runtime funcs");
    let mut options = pith_backend_shared::options::CompileOptions::from_env().expect("options");
    options.green_preempt = true;
    options.cores = cores;
    super::compile_from_ir_with_options(&mut codegen, &ir, &runtime_funcs, &options).expect("compile");
    crate::finalize_module(codegen.module).expect("object")
}

#[test]
fn an_object_is_the_same_for_any_number_of_cores() {
    let line = "func NAME 1 int\nparam a\nload 1 a\niconst 2 3\nmulc 3 1 2\nret 3\nendfunc\n";
    let with_a_loop = "func NAME 1 int\nparam n\niconst 1 0\nstore i 1\nlabel L1\nload 2 i\nload 3 n\nlt 4 2 3\n\
                       brif 4 L2 L3\nlabel L2\nload 5 i\niconst 6 1\naddnsw 7 5 6\nstore i 7\njmp L1\nlabel L3\n\
                       load 8 i\nret 8\nendfunc\n";
    for function in [line, with_a_loop] {
        // too few functions for threads, just enough for two, and enough for many
        for count in [1, 14, 15, 100] {
            let on_one = object_on_cores(function, count, 1);
            for cores in [2, 3, 64] {
                assert!(on_one == object_on_cores(function, count, cores), "{count} functions on {cores} cores");
            }
        }
    }
}

#[test]
fn work_on_threads_keeps_the_order_and_the_message_of_a_panic() {
    let items: Vec<usize> = (0..100).collect();
    for threads in [2, 7] {
        let done = super::inliner::in_parallel(items.clone(), threads, |item| item * 2);
        assert!(done.into_iter().eq((0..100).map(|item| item * 2)));

        let panic = std::panic::catch_unwind(|| {
            super::inliner::in_parallel(items.clone(), threads, |item| assert!(item != 60, "item {item} went wrong"))
        });
        assert_eq!(panic.unwrap_err().downcast_ref::<String>().unwrap(), "item 60 went wrong");
    }
}

#[test]
fn domain_raw_ops_inline_and_fallback_when_fast_paths_disabled() {
    let body = [
        "load 1 base",
        "load 2 off",
        "call 3 pith_load_elem_u8 int 2 1 2",
        "call 4 pith_load_elem_u64 int 2 1 2",
        "call 5 pith_store_field_u64 void 3 1 2 4",
        "ret 3",
    ];
    let clif = compile_test_fn(&["base", "off"], &body).display().to_string();
    assert!(clif.contains("load.i8 notrap little"), "elem u8 load:\n{clif}");
    assert!(clif.contains("load.i64 notrap little"), "elem u64 load:\n{clif}");
    assert!(clif.contains("store notrap little"), "field u64 store:\n{clif}");
    assert!(!clif.contains(" = call "), "no runtime call on fast path:\n{clif}");

    let ir = "\
func main 2 int
param base word
param off word
load 1 base
load 2 off
call 3 pith_load_elem_u8 int 2 1 2
call 4 pith_store_field_u64 void 3 1 2 3
ret 3
endfunc
";
    let mut codegen = crate::create_codegen().expect("codegen");
    let runtime_funcs = crate::runtime_imports::declare_runtime_functions(&mut codegen.module)
        .expect("runtime funcs");
    let mut opts = pith_backend_shared::options::CompileOptions::from_env().expect("opts");
    opts.quarantine = true;
    let declared = super::compile_from_ir_with_options(&mut codegen, ir, &runtime_funcs, &opts)
        .expect("fallback compile");
    assert!(declared.contains_key("main"));
}

#[test]
fn multi_level_inlining_and_mutual_recursion_compile_cleanly() {
    let ir = "\
file 1 \"inline_chain.pith\"
func_meta leaf 1 1 \"leaf\"
func_meta mid 1 10 \"mid\"
func_meta top 1 20 \"top\"
func_meta ping 1 30 \"ping\"
func_meta pong 1 40 \"pong\"
func_meta main 1 50 \"main\"
func leaf 1 int
param x word
loc 2
load 1 x
iconst 2 3
addc 3 1 2
ret 3
endfunc
func mid 1 int
param x word
loc 11
load 1 x
call 2 leaf int 1 1
iconst 3 5
addc 4 2 3
ret 4
endfunc
func top 1 int
param x word
loc 21
load 1 x
call 2 mid int 1 1
ret 2
endfunc
func ping 1 int
param x word
loc 31
load 1 x
iconst 2 0
lte 3 1 2
brif 3 L0 L1
label L0
ret 1
label L1
iconst 4 1
sub 5 1 4
call 6 pong int 1 5
ret 6
endfunc
func pong 1 int
param x word
loc 41
load 1 x
iconst 2 0
lte 3 1 2
brif 3 L2 L3
label L2
ret 1
label L3
iconst 4 1
sub 5 1 4
call 6 ping int 1 5
ret 6
endfunc
func main 0 int
loc 51
iconst 1 7
call 2 top int 1 1
call 3 ping int 1 2
ret 3
endfunc
";
    let mut codegen = crate::create_codegen().expect("codegen");
    let runtime_funcs = crate::runtime_imports::declare_runtime_functions(&mut codegen.module)
        .expect("runtime funcs");
    let opts = pith_backend_shared::options::CompileOptions::from_env().expect("opts");
    let declared = super::compile_from_ir_with_options(&mut codegen, ir, &runtime_funcs, &opts)
        .expect("multi-level inlining and mutual recursion must compile cleanly");
    assert!(declared.contains_key("top"));
    let obj_bytes = codegen.module.finish().emit().expect("emit object");
    assert!(!obj_bytes.is_empty());
}

#[test]
fn find_recursive_funcs_flags_self_and_mutual_cycles_only() {
    use super::inliner::{find_recursive_funcs, BuiltFunc};
    use cranelift::codegen::ir::{ExtFuncData, ExternalName, UserExternalName};
    use cranelift_module::{FuncId, Linkage, Module};

    let mut codegen = crate::create_codegen().expect("codegen");
    let sig = codegen.module.make_signature();
    let names = ["leaf", "entry", "self_rec", "ping", "pong", "tri_a", "tri_b", "tri_c"];
    let ids: Vec<FuncId> = names
        .iter()
        .map(|name| codegen.module.declare_function(name, Linkage::Local, &sig).expect("declare"))
        .collect();

    let make_func = |idx: usize, callees: &[usize]| -> BuiltFunc {
        let mut func = cranelift::codegen::ir::Function::with_name_signature(
            cranelift::codegen::ir::UserFuncName::user(0, ids[idx].as_u32()),
            sig.clone(),
        );
        let mut fb_ctx = cranelift::frontend::FunctionBuilderContext::new();
        let mut fb = cranelift::frontend::FunctionBuilder::new(&mut func, &mut fb_ctx);
        let entry = fb.create_block();
        fb.switch_to_block(entry);
        fb.seal_block(entry);
        for &callee in callees {
            let sig_ref = fb.import_signature(sig.clone());
            let uname = fb.func.declare_imported_user_function(UserExternalName {
                namespace: 0,
                index: ids[callee].as_u32(),
            });
            let fref = fb.import_function(ExtFuncData {
                name: ExternalName::User(uname),
                signature: sig_ref,
                colocated: true,
                patchable: false,
            });
            fb.ins().call(fref, &[]);
        }
        fb.ins().return_(&[]);
        fb.finalize();
        BuiltFunc {
            func_id: ids[idx],
            func_name: names[idx].to_string(),
            display_name: names[idx].to_string(),
            def_loc: 0,
            func,
        }
    };

    let built = vec![
        make_func(0, &[]),       // leaf
        make_func(1, &[0, 3]),   // entry -> leaf, ping
        make_func(2, &[2, 0]),   // self_rec -> self_rec, leaf
        make_func(3, &[4, 0]),   // ping -> pong, leaf
        make_func(4, &[3]),      // pong -> ping
        make_func(5, &[6]),      // tri_a -> tri_b
        make_func(6, &[7]),      // tri_b -> tri_c
        make_func(7, &[5]),      // tri_c -> tri_a
    ];

    let rec = find_recursive_funcs(&built);
    assert!(!rec.contains(&ids[0]), "leaf must not be flagged recursive");
    assert!(!rec.contains(&ids[1]), "non-recursive caller of cycle must not be flagged");
    assert!(rec.contains(&ids[2]), "self_rec must be flagged recursive");
    assert!(rec.contains(&ids[3]), "ping must be flagged recursive");
    assert!(rec.contains(&ids[4]), "pong must be flagged recursive");
    assert!(rec.contains(&ids[5]), "tri_a must be flagged recursive");
    assert!(rec.contains(&ids[6]), "tri_b must be flagged recursive");
    assert!(rec.contains(&ids[7]), "tri_c must be flagged recursive");
}

#[test]
fn known_length_folds_short_string_literals_only() {
    let mut codegen = crate::create_codegen().expect("codegen");
    let runtime_funcs = crate::runtime_imports::declare_runtime_functions(&mut codegen.module)
        .expect("runtime funcs");
    let short_id = crate::declare_string_data(&mut codegen.module, "__str_short", "hello")
        .expect("short string");
    let long_id = crate::declare_string_data(
        &mut codegen.module,
        "__str_long",
        "this string is longer than sixteen bytes",
    )
    .expect("long string");
    codegen.literal_lengths.insert(short_id, 5);
    codegen.literal_lengths.insert(long_id, 40);
    let mut string_lits = HashMap::new();
    string_lits.insert("s0".to_string(), short_id);
    string_lits.insert("s1".to_string(), long_id);
    let empty_funcs = HashMap::new();
    let empty_structs = HashSet::new();
    let empty_globals = HashMap::new();
    let mctx = ModuleCtx {
        runtime_funcs: &runtime_funcs,
        declared_funcs: &empty_funcs,
        c_functions: &Default::default(),
        string_lits: &string_lits,
        struct_names: &empty_structs,
        global_data: &empty_globals,
        str_globals: &[],
        preempt_flag: None,
        runtime_switches: None,
        invalid_sentinel: None,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: true,
    };
    let lines = [
        "strref 1 s0",
        "call 2 pith_known_length int 1 1",
        "strref 3 s1",
        "call 4 pith_known_length int 1 3",
        "load 5 dyn",
        "call 6 pith_known_length int 1 5",
        "add 7 2 4",
        "add 8 7 6",
        "ret 8",
    ];
    let func = compile_ir_function(&mut codegen, &mctx, "check_len", "int", &["dyn".to_string()], &lines)
        .expect("compile");
    let clif = func.display().to_string();
    assert!(clif.contains("iconst.i64 5"), "short literal folds to 5:\n{clif}");
    assert!(clif.contains("iconst.i64 -1"), "long/dynamic folds to -1:\n{clif}");
    assert!(!clif.contains(" = call "), "no runtime call:\n{clif}");
}

#[test]
fn struct_fast_paths_handle_static_magic_and_inline_alloc() {
    let mut codegen = crate::create_codegen().expect("codegen");
    let runtime_funcs = crate::runtime_imports::declare_runtime_functions(&mut codegen.module)
        .expect("runtime funcs");
    let switches_data = codegen
        .module
        .declare_data("PITH_RUNTIME_SWITCHES", Linkage::Import, false, false)
        .expect("switches");
    let empty_funcs = HashMap::new();
    let empty_lits = HashMap::new();
    let empty_structs = HashSet::new();
    let empty_globals = HashMap::new();
    let mctx = ModuleCtx {
        runtime_funcs: &runtime_funcs,
        declared_funcs: &empty_funcs,
        c_functions: &Default::default(),
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &empty_globals,
        str_globals: &[],
        preempt_flag: None,
        runtime_switches: Some(switches_data),
        invalid_sentinel: None,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: true,
    };
    let lines = [
        "iconst 3 10",
        "iconst 4 20",
        "iconst 1 2",
        "call 2 pith_struct_alloc struct:Pair 1 1",
        "sstore 2 0 3",
        "sstore 2 1 4",
        "iconst 5 0",
        "call 6 pith_struct_set_dtor void 2 2 5",
        "call 7 pith_struct_retain void 1 2",
        "call 8 pith_struct_release void 1 2",
        "ret 2",
    ];
    let func = compile_ir_function(&mut codegen, &mctx, "pair_rc", "struct:Pair", &[], &lines)
        .expect("compile");
    let clif = func.display().to_string();
    assert!(
        clif.contains("0x5053_5453"),
        "retain/release must check STRUCT_STATIC_MAGIC (0x5053_5453):\n{clif}"
    );
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    assert!(
        clif.contains("tls_value"),
        "x86-64 Linux struct alloc fast path must pop from TLS pool:\n{clif}"
    );
}
