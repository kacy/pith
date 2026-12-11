use super::dce::*;
use super::fast_paths::*;
use super::instrumentation::*;
use super::ir::*;
use super::lower::{compile_ir_function, create_label_blocks, ModuleCtx};
use super::module::*;
use super::passes::scans::*;
use super::passes::string_fusion::*;
use cranelift::prelude::*;
use cranelift_module::{DataId, FuncId, Linkage, Module};
use pith_runtime::runtime_core::STRUCT_SHARED_MASK;
use std::collections::{HashMap, HashSet};


fn tokenize<'a>(lines: &[&'a str]) -> Vec<Vec<&'a str>> {
    lines
        .iter()
        .map(|l| l.split_whitespace().collect())
        .collect()
}

fn fuse(body: &str) -> Option<Vec<String>> {
    let lines: Vec<&str> = body.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    fuse_concat_chains(&lines, &[], &HashMap::new(), &HashMap::new())
}

/// `chr(123) + q + "id" + q`, as the emitter lowers it.
const CHAIN: &str = "
    iconst 25 123
    call 26 chr string 1 25
    load 27 q
    concat 28 26 27
    call 29 pith_cstring_release void 1 26
    strref 30 m0s1
    concat 31 28 30
    call 32 pith_cstring_release void 1 28
    call 33 pith_cstring_release void 1 30
    load 34 q
    concat 35 31 34
    call 36 pith_cstring_release void 1 31
    store body 35
";

fn appends(body: &str) -> Option<Vec<String>> {
    let lines: Vec<&str> = body.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    fuse_self_appends(&lines, &HashMap::new())
}

/// `s = s + "ab"`, as the emitter lowers it.
const SELF_APPEND: &str = "
    load 14 s
    load 15 s
    strref 16 m0s0
    concat 17 15 16
    call 18 pith_cstring_release void 1 16
    call 24 pith_cstring_release void 1 14
    store s 17
";

#[test]
fn a_self_append_takes_the_locals_count() {
    let rewritten = appends(SELF_APPEND).expect("the append is rewritten");
    assert!(rewritten.contains(&"appendn 17 1 15 16".to_string()));
    assert!(!rewritten.iter().any(|l| l == "call 24 pith_cstring_release void 1 14"));
    let fused = appends(&SELF_APPEND.replace("concat 17 15 16", "concatn 17 3 15 16 20"))
        .expect("a fused chain is rewritten too");
    assert!(fused.contains(&"appendn 17 2 15 16 20".to_string()));
    // Assignment form loads the old value AFTER `concat`, right before releasing it.
    let assign_form = "
        load 58 current
        load 59 c
        concat 60 58 59
        load 61 current
        call 62 pith_cstring_release void 1 61
        store current 60
    ";
    let assign_fused = appends(assign_form).expect("assignment self-append fuses");
    assert!(assign_fused.contains(&"appendn 60 1 58 59".to_string()));
    assert!(!assign_fused.iter().any(|l| l == "call 62 pith_cstring_release void 1 61"));
    // Store-before-release assignment form (emitted by self-host ir_emit_slot_assign):
    let store_first_form = "
        load 58 current
        load 59 c
        concat 60 58 59
        load 61 current
        store current 60
        call 62 pith_cstring_release void 1 61
    ";
    let store_first_fused = appends(store_first_form).expect("store-before-release self-append fuses");
    assert!(store_first_fused.contains(&"appendn 60 1 58 59".to_string()));
    assert!(!store_first_fused.iter().any(|l| l == "call 62 pith_cstring_release void 1 61"));
}

#[test]
fn a_self_append_that_is_not_plain_keeps_its_concat() {
    // a global may be read by another task at the same time
    assert!(appends(&SELF_APPEND.replace(" s", " __g_s")).is_none());
    // another read of the local, a branch, or another use of the result
    assert!(appends(&SELF_APPEND.replace("strref 16 m0s0", "load 16 s")).is_none());
    assert!(appends(&SELF_APPEND.replace("strref 16 m0s0", "strref 16 m0s0\nlabel L1")).is_none());
    assert!(appends(&SELF_APPEND.replace("store s 17", "store s 17\nstore t 17")).is_none());
    // no release of the old value: the local does not own it
    assert!(appends(&SELF_APPEND.replace("call 24 pith_cstring_release void 1 14\n", "")).is_none());
}

fn int_parts(body: &str) -> Option<Vec<String>> {
    let lines: Vec<&str> = body.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    fuse_int_parts(&lines, &[], &HashMap::new(), &HashMap::new())
}

/// `"value-" + n.to_string()`, as the emitter lowers it.
const INT_CONCAT: &str = "
    strref 4 m0s9
    load 5 n
    call 6 int_to_string string 1 5
    concat 7 4 6
    call 8 pith_cstring_release void 1 4
    call 9 pith_cstring_release void 1 6
    store label 7
";

#[test]
fn a_converted_int_joins_as_a_number() {
    let fused = int_parts(INT_CONCAT).expect("the conversion is folded in");
    // two parts, the second an Int: 2 | 0b10 << 8
    assert_eq!(
        fused,
        vec![
            "strref 4 m0s9",
            "load 5 n",
            "concatn 7 514 4 5",
            "call 8 pith_cstring_release void 1 4",
            "store label 7",
        ]
    );
}

#[test]
fn int_parts_fold_into_a_fused_chain_and_an_append() {
    let chain = "
        call 4 int_to_string string 1 3
        call 22 int_to_string string 1 21
        concatn 23 5 2 4 8 12 22
        call 7 pith_cstring_release void 1 4
        call 25 pith_cstring_release void 1 22
    ";
    // parts 1 and 4 are Ints: 5 | 0b10010 << 8
    assert_eq!(int_parts(chain).unwrap(), vec!["concatn 23 4613 2 3 8 12 21"]);
    let append = "
        call 16 int_to_string string 1 12
        appendn 17 2 15 16 19
        call 18 pith_cstring_release void 1 16
    ";
    // bit 0 is the first part after the base: 2 | 0b01 << 8
    assert_eq!(int_parts(append).unwrap(), vec!["appendn 17 258 15 12 19"]);
}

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

#[test]
fn a_converted_int_with_another_reader_stays_a_string() {
    // stored as well as joined, so the string has to exist
    let stored = INT_CONCAT.replace("store label 7", "store label 7\nstore digits 6");
    assert!(int_parts(&stored).is_none());
    // released on the far side of a branch
    let branched = INT_CONCAT.replace(
        "call 9 pith_cstring_release void 1 6",
        "brif 7 L1 L2\nlabel L1\ncall 9 pith_cstring_release void 1 6",
    );
    assert!(int_parts(&branched).is_none());
    // more parts than one call takes
    let long = "
        call 4 int_to_string string 1 3
        concatn 23 9 2 4 8 12 13 14 15 16 17
        call 7 pith_cstring_release void 1 4
    ";
    assert!(int_parts(long).is_none());
}

#[test]
fn a_concat_chain_becomes_one_concatn() {
    let fused = fuse(CHAIN).expect("the chain is fused");
    assert_eq!(
        fused,
        vec![
            "iconst 25 123",
            "call 26 chr string 1 25",
            "load 27 q",
            "strref 30 m0s1",
            "load 34 q",
            "concatn 35 4 26 27 30 34",
            "call 29 pith_cstring_release void 1 26",
            "call 33 pith_cstring_release void 1 30",
            "store body 35",
        ]
    );
}

#[test]
fn an_intermediate_read_twice_ends_the_chain() {
    // 28 is stored as well as extended, so it has to exist; the chain
    // starts at it instead.
    let body = CHAIN.replace("store body 35", "store body 35\nstore head 28");
    let fused = fuse(&body).expect("the rest of the chain is fused");
    assert!(fused.contains(&"concat 28 26 27".to_string()));
    assert!(fused.contains(&"concatn 35 3 28 30 34".to_string()));
    assert!(fused.contains(&"call 32 pith_cstring_release void 1 28".to_string()));
}

#[test]
fn a_branch_inside_a_chain_ends_it() {
    let body = CHAIN.replace("load 34 q", "label L1\nload 34 q");
    let fused = fuse(&body).expect("the part before the label is fused");
    assert!(fused.contains(&"concatn 31 3 26 27 30".to_string()));
    assert!(fused.contains(&"concat 35 31 34".to_string()));
}

#[test]
fn a_body_without_a_chain_is_left_alone() {
    assert!(fuse("load 1 a\nload 2 b\nconcat 3 1 2\nret 3").is_none());
    assert!(fuse("iconst 1 2\nret 1").is_none());
}

#[test]
fn string_literals_decode_their_escapes() {
    assert_eq!(decode_string_literal(r#"string m0s0 "a\nb\tc""#), "a\nb\tc");
    assert_eq!(
        decode_string_literal(r#"string 1 "{{x}} \"q\" \\ \0""#),
        "{x} \"q\" \\ \0"
    );
    // a trailing escaped quote keeps its quote
    assert_eq!(decode_string_literal(r#"string 1 "say \"""#), "say \"");
    // an escaped brace is the brace; an unknown escape (which the lexer
    // reports before any ir exists) and a lone brace stay as written
    assert_eq!(decode_string_literal(r#"string 1 "\{x\}""#), "{x}");
    assert_eq!(decode_string_literal(r#"string 1 "\q { }""#), "\\q { }");
    assert_eq!(decode_string_literal("string 1 \"café\""), "café");
}

#[test]
fn a_part_shared_by_two_chains_keeps_both_unfused() {
    // 2 is a part of both chains, and its release sits inside the second.
    let body = "
        load 1 a
        load 2 b
        load 3 c
        concat 4 1 2
        concat 5 4 3
        call 6 pith_cstring_release void 1 4
        concat 7 2 3
        call 8 pith_cstring_release void 1 2
        concat 9 7 1
        call 10 pith_cstring_release void 1 7
        ret 9
    ";
    assert!(fuse(body).is_none());
}

#[test]
fn safe_points_are_on_unless_the_build_asks_them_off() {
    // unset, and anything that is not an off spelling, emits the check.
    assert!(preempt_from_env(None));
    assert!(preempt_from_env(Some("1")));
    assert!(preempt_from_env(Some("")));
    assert!(preempt_from_env(Some("please")));

    // the opt-out is as generous as PITH_GREEN's, for the same reason: a
    // build reaching for it must not silently keep the safe-points.
    for off in ["0", "off", "false", "no", "n", " OFF ", "False"] {
        assert!(!preempt_from_env(Some(off)), "{off} should turn them off");
    }
}

#[test]
fn sanitize_names_its_checks_and_rejects_unknown_values() {
    for off in [None, Some(""), Some("0")] {
        assert_eq!(sanitize_hook_names(off), Ok(None));
    }
    assert_eq!(
        sanitize_hook_names(Some("thread")),
        Ok(Some(("__tsan_read8", "__tsan_write8")))
    );
    assert_eq!(
        sanitize_hook_names(Some(" address ")),
        Ok(Some(("__asan_load8", "__asan_store8")))
    );
    // a typo must not quietly build without the checks
    assert!(sanitize_hook_names(Some("1")).is_err());
    assert!(sanitize_hook_names(Some("tsan")).is_err());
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
    let empty_str_globals = HashSet::new();
    let empty_bits = HashMap::new();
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
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &empty_globals,
        str_globals: &[],
        string_global_names: &empty_str_globals,
        preempt_flag: None,
        runtime_switches,
        invalid_sentinel,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: hooks,
        quarantine: false,
        fast_paths,
        bits_aliases: &empty_bits,
    };
    let func = compile_ir_function(&mut codegen, &mctx, "main", "int", &[], &[], &lines)
        .expect("compile");
    (func.display().to_string(), runtime_funcs)
}

// with a sanitizer named, field reads and writes report to its checks
// and the inline fast paths give way to their runtime calls.
#[test]
fn sanitized_build_checks_fields_and_calls_the_runtime() {
    let ir = "func main 0 int\niconst 1 0\ncall 2 pith_struct_alloc int 1 1\n\
              sstore 2 0 1\nfield 3 2 0\ncall 4 pith_list_len int 1 1\nret 3\nendfunc\n";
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
    assert!(local_store.contains(&call("pith_struct_weak_release")), "{clif}");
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
fn bits_wrapper_detection_matches_only_the_exact_shape() {
    let params = vec!["left".to_string(), "right".to_string()];
    let wrapper = vec![
        "load 2 left",
        "load 3 right",
        "call 4 bit_and int 2 2 3",
        "ret 4",
        "iconst 5 0",
        "ret 5",
    ];
    let no_funcs = HashMap::new();
    let no_globals = HashMap::new();
    assert_eq!(detect_bits_wrapper(&params, &wrapper, &no_funcs, &no_globals), Some("band"));

    // swapped operands are a different function; it must keep its call
    let swapped = vec![
        "load 2 left",
        "load 3 right",
        "call 4 bit_and int 2 3 2",
        "ret 4",
    ];
    assert_eq!(detect_bits_wrapper(&params, &swapped, &no_funcs, &no_globals), None);

    // extra work after the return means the body is not just the builtin
    let with_extra = vec![
        "load 2 left",
        "load 3 right",
        "call 4 bit_and int 2 2 3",
        "ret 4",
        "call 6 print void 1 4",
    ];
    assert_eq!(detect_bits_wrapper(&params, &with_extra, &no_funcs, &no_globals), None);

    // a non-bit builtin never aliases
    let other_call = vec![
        "load 2 left",
        "load 3 right",
        "call 4 map_get int 2 2 3",
        "ret 4",
    ];
    assert_eq!(detect_bits_wrapper(&params, &other_call, &no_funcs, &no_globals), None);

    // a shadowed bit_and user function must never alias to the native instruction
    let mut shadowed_funcs = HashMap::new();
    shadowed_funcs.insert("bit_and".to_string(), FuncId::from_u32(1));
    assert_eq!(
        detect_bits_wrapper(&params, &wrapper, &shadowed_funcs, &no_globals),
        None
    );
}

#[test]
fn list_get_opt_scan_accepts_the_unpack_pattern_and_nothing_else() {
    // the emitter's indexed-read shape: call, flag read, value read,
    // release on both arms
    let body = vec![
        "call 10 pith_list_get_opt tuple 2 4 5",
        "field 11 10 0 bool is_some",
        "brif 11 L1 L2",
        "label L1",
        "field 12 10 8 int value",
        "call 13 pith_struct_release void 1 10",
        "jmp L3",
        "label L2",
        "call 14 pith_struct_release void 1 10",
        "ret 0",
        "label L3",
    ];
    let regs = scan_unpackable_opt_regs(&tokenize(&body));
    assert!(regs.contains(&10));

    // an escaping optional (stored into a variable) must keep the call
    let escaping = vec![
        "call 10 pith_list_get_opt tuple 2 4 5",
        "store opt 10",
        "field 11 10 0 bool is_some",
    ];
    assert!(scan_unpackable_opt_regs(&tokenize(&escaping)).is_empty());

    // passing the tuple to any other call disqualifies it too
    let passed = vec![
        "call 10 pith_list_get_opt tuple 2 4 5",
        "field 11 10 0 bool is_some",
        "call 12 some_fn int 1 10",
    ];
    assert!(scan_unpackable_opt_regs(&tokenize(&passed)).is_empty());
}

#[test]
fn a_pair_getter_unpacked_in_place_needs_no_shell() {
    let body = vec![
        "call 6 pith_channel_recv tuple 1 5",
        "optflag 8 6",
        "brif 8 L1 L2",
        "label L1",
        "optval 10 6 int value",
        "call 11 pith_struct_release void 1 6",
        "label L2",
    ];
    assert!(scan_unpackable_opt_regs(&tokenize(&body)).contains(&6));

    // a destructor attached to the shell means it owns the payload
    let owned = vec![
        "call 6 map_get_opt tuple 2 4 5",
        "funcref 7 __opt_dtor_string",
        "call 8 pith_struct_set_dtor void 2 6 7",
        "optflag 9 6",
    ];
    assert!(scan_unpackable_opt_regs(&tokenize(&owned)).is_empty());

    // a getter with no pair form keeps its call
    let other = vec!["call 6 env_opt tuple 1 5", "optflag 7 6"];
    assert!(scan_unpackable_opt_regs(&tokenize(&other)).is_empty());
}

#[test]
fn parse_call_shape_requires_explicit_retkind() {
    let old = vec!["call", "7", "print", "1", "3"];
    let new = vec!["call", "8", "char_at", "string", "2", "1", "2"];
    let imported_struct = vec!["call", "9", "advance_token", "struct:Token", "0"];

    assert_eq!(parse_call_shape(&old), None);
    assert_eq!(parse_call_shape(&new), Some(("char_at", "string", 2, 5)));
    assert_eq!(
        parse_call_shape(&imported_struct),
        Some(("advance_token", "struct:Token", 0, 5))
    );
}

fn compile_err_for_ir(ir: &str) -> String {
    let mut codegen = crate::create_codegen().expect("create codegen");
    let runtime_funcs = HashMap::new();
    let result = compile_from_ir(&mut codegen, ir, &runtime_funcs);
    assert!(result.is_err(), "expected malformed IR to fail");
    result.err().expect("compile error").to_string()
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
fn rcall_reaches_a_runtime_pair_builtin() {
    // parse_int and parse_float return their (is_ok, payload) pair in two
    // registers; rcall resolves them from the runtime table, the float
    // payload arriving as bits in an integer word.
    let ir = "string 0 \"12\"\n\
              func main 0 int\n\
              strref 1 0\n\
              rcall 2 3 parse_int int 1 1\n\
              rcall 4 5 parse_float float 1 1\n\
              ret 3\n\
              endfunc\n";
    let result = compile_with_runtime_for_ir(ir);
    assert!(result.is_ok(), "expected IR to compile, got {result:?}");
}

#[test]
fn a_plain_call_to_a_runtime_pair_builtin_is_an_error() {
    let err = compile_with_runtime_for_ir(
        "string 0 \"12\"\nfunc main 0 int\nstrref 1 0\ncall 2 parse_int tuple 1 1\nret 2\nendfunc\n",
    )
    .expect_err("a plain call to a pair builtin must not compile");
    assert!(err.contains("must be an rcall"), "{err}");
}

#[test]
fn rcall_to_a_single_return_function_is_an_error() {
    let err = compile_with_runtime_for_ir(
        "string 0 \"12\"\nfunc main 0 int\nstrref 1 0\nrcall 2 3 ord int 1 1\nret 2\nendfunc\n",
    )
    .expect_err("an rcall to a single-return builtin must not compile");
    assert!(err.contains("does not return a register pair"), "{err}");
}

#[test]
fn a_function_named_after_a_runtime_symbol_is_an_error() {
    // one signature matches the runtime's and one does not. without the
    // check the first replaces the runtime function and the second is
    // dropped in favour of it.
    for decl in ["func pith_list_get_value 2 int", "func pith_list_set_value 3 int"] {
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
fn count_marks_are_skipped_anywhere() {
    compile_ok_for_ir(
        "mark global __g_x string\nfunc main 1 int\nparam p\nmark kind p string\niconst 1 0\nmark owns s string\nret 1\nmark mixed t\nendfunc\n",
    );
    // only the whole word: `marked` is still an unknown instruction
    let err = compile_err_for_ir("func main 0 int\nmarked 1\nendfunc\n");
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
fn pith_list_new_i32_arg_compiles_with_ireduce() {
    let ir = "func main 0 int\niconst 0 8\niconst 1 0\ncall 2 pith_list_new list 2 0 1\ncall 3 pith_list_release_handle void 1 2\niconst 4 0\nret 4\nendfunc\n";
    let res = compile_with_runtime_for_ir(ir);
    assert!(res.is_ok(), "expected pith_list_new IR to compile, got {res:?}");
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
    let string_global_names = HashSet::new();
    let bits_aliases = HashMap::new();
    let mctx = ModuleCtx {
        runtime_funcs: &runtime_funcs,
        declared_funcs: &declared_funcs,
        string_lits: &string_lits,
        struct_names: &struct_names,
        global_data: &global_data,
        str_globals: &str_globals,
        string_global_names: &string_global_names,
        preempt_flag: None,
        runtime_switches: None,
        invalid_sentinel: None,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: true,
        bits_aliases: &bits_aliases,
    };
    let body = ["iconst 1 0", "call 2 pith_closure_get_env int 2 0 1", "ret 2"];
    let closure_fn = compile_ir_function(
        &mut codegen,
        &mctx,
        "lam",
        "int",
        &["__closure".to_string()],
        &["word".to_string()],
        &body,
    )
    .expect("compile closure body");
    let regular_fn = compile_ir_function(
        &mut codegen,
        &mctx,
        "not_a_closure",
        "int",
        &["user_val".to_string()],
        &["word".to_string()],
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
fn call_to_unknown_function_returns_compile_error() {
    let err = compile_err_for_ir("func main 0 int\ncall 1 vanished int 0\nendfunc\n");
    assert!(err.contains("call to unknown function 'vanished'"));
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

// a body nothing reaches, like the unspecialized template of a generic
// method, is not compiled, so what it calls does not matter.
#[test]
fn unreachable_function_with_unknown_call_is_skipped() {
    compile_with_runtime_for_ir(
        "func main 0 int\niconst 1 0\nret 1\nendfunc\n\
         func Box__show 1 string\nparam self\nload 1 self\n\
         call 2 to_string string 1 1\nret 2\nendfunc\n",
    )
    .expect("an unreachable body must not fail the build");
}

// reachability follows every name a body mentions, a funcref included,
// and starts from the startup functions main's prologue calls.
#[test]
fn functions_reached_by_reference_and_startup_stay_live() {
    let ir = "func main 0 int\nfuncref 1 cb\nret 1\nendfunc\n\
              func cb 0 int\ncall 1 deep int 0\nret 1\nendfunc\n\
              func deep 0 int\niconst 1 0\nret 1\nendfunc\n\
              func __init_globals 0 int\niconst 1 0\nret 1\nendfunc\n\
              func m___cc_register_tracers_m0 0 int\niconst 1 0\nret 1\nendfunc\n\
              func dead 0 int\ncall 1 deader int 0\nret 1\nendfunc\n\
              func deader 0 int\niconst 1 0\nret 1\nendfunc\n";
    let lines: Vec<&str> = ir.lines().collect();
    let live = live_functions(&ir_functions(&lines)).expect("main is present");
    let mut names: Vec<&str> = live.iter().map(String::as_str).collect();
    names.sort();
    assert_eq!(
        names,
        ["__init_globals", "cb", "deep", "m___cc_register_tracers_m0", "main"]
    );
    assert!(live_functions(&ir_functions(&["func helper 0 int", "endfunc"])).is_none());
}

#[test]
fn cc_tracer_registration_keeps_only_live_destructors() {
    let ir = "func main 0 int\nfuncref 1 __dtor_Used\nret 1\nendfunc\n\
              func __dtor_Used 1 void\nparam p\nret 0\nendfunc\n\
              func __cc_trace_Used 1 void\nparam p\nret 0\nendfunc\n\
              func __dtor_Unused 1 void\nparam p\nret 0\nendfunc\n\
              func __cc_trace_Unused 1 void\nparam p\nret 0\nendfunc\n\
              func m___cc_register_tracers_m0 0 int\n\
              funcref 1 __dtor_Used\n\
              funcref 2 __cc_trace_Used\n\
              call 3 pith_cc_register_tracer void 2 1 2\n\
              funcref 4 __dtor_Unused\n\
              funcref 5 __cc_trace_Unused\n\
              call 6 pith_cc_register_tracer void 2 4 5\n\
              funcref 7 __dtor_Unused\n\
              call 8 pith_cc_register_user_drop void 1 7\n\
              iconst 9 0\n\
              ret 9\n\
              endfunc\n";
    let lines: Vec<&str> = ir.lines().collect();
    let funcs = ir_functions(&lines);
    let live = live_functions(&funcs).expect("main is present");
    assert!(live.contains("__dtor_Used"));
    assert!(live.contains("__cc_trace_Used"));
    assert!(!live.contains("__dtor_Unused"));
    assert!(!live.contains("__cc_trace_Unused"));
    let reg = funcs
        .iter()
        .find(|f| f.name == "m___cc_register_tracers_m0")
        .unwrap();
    let filtered = filter_tracer_reg_body(&reg.body, &live);
    assert_eq!(filtered.len(), 5);
    assert!(filtered[0].contains("__dtor_Used"));
    assert!(filtered[1].contains("__cc_trace_Used"));
    assert!(filtered[2].contains("pith_cc_register_tracer"));
}

#[test]
fn dead_strings_pruned_and_duplicate_live_strings_compile() {
    compile_with_runtime_for_ir(
        "string m0s0 \"shared\"\n\
         string m1s0 \"shared\"\n\
         string m2s0 \"dead string never used\"\n\
         global g_dead 42\n\
         global g_dead_str str:m2s0\n\
         func main 0 int\n\
         strref 1 m0s0\n\
         strref 2 m1s0\n\
         iconst 3 0\n\
         ret 3\n\
         endfunc\n",
    )
    .expect("live deduplicated strings and pruned dead globals should compile cleanly");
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
fn concat_chain_does_not_fuse_across_mutating_call_or_non_string_release() {
    // C-06: `h.name + " " + mutate(h)` must not defer reading `h.name` past `mutate(h)`.
    let mutated = "
        field 1 10 0 string name
        strref 2 m0s0
        concat 3 1 2
        call 4 mutate string 1 10
        concat 5 3 4
        call 6 pith_cstring_release void 1 3
        call 7 pith_cstring_release void 1 4
        ret 5
    ";
    assert!(fuse(mutated).is_none());

    // Releasing a temporary struct between concats can free a borrowed field string.
    let temp_struct = "
        field 1 10 0 string name
        strref 2 m0s0
        concat 3 1 2
        call 4 pith_struct_release void 1 10
        load 5 b
        concat 6 3 5
        call 7 pith_cstring_release void 1 3
        ret 6
    ";
    assert!(fuse(temp_struct).is_none());

    // A user-defined function shadowing `chr` acts as a barrier too.
    let lines: Vec<&str> = CHAIN.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let mut declared = HashMap::new();
    declared.insert("chr".to_string(), FuncId::from_u32(1));
    // `chr` runs before the first concat in CHAIN, so add one between concats:
    let shadowed_chain = "
        load 1 a
        strref 2 m0s0
        concat 3 1 2
        iconst 4 65
        call 5 chr string 1 4
        concat 6 3 5
        call 7 pith_cstring_release void 1 3
        call 8 pith_cstring_release void 1 5
        ret 6
    ";
    let slines: Vec<&str> = shadowed_chain
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    assert!(fuse_concat_chains(&slines, &[], &declared, &HashMap::new()).is_none());
    assert!(fuse_concat_chains(&lines, &[], &HashMap::new(), &HashMap::new()).is_some());
}

#[test]
fn self_append_skips_module_prefixed_globals() {
    // C-07: imported module globals are named `<mod>___g_<name>`, not `__g_<name>`.
    let lines: Vec<String> = SELF_APPEND
        .replace(" s", " other___g_s")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let mut globals = HashMap::new();
    globals.insert("other___g_s".to_string(), DataId::from_u32(1));
    assert!(fuse_self_appends(&refs, &globals).is_none());
}

#[test]
fn scan_float_vars_does_not_poison_int_lambda_params() {
    // C-16: `fn(n: Int) -> Float: k := n * 2; return k.to_float() + 0.5`
    let params = vec!["__closure".to_string(), "n".to_string()];
    let kinds = vec![String::new(), String::new()];
    let body = vec![
        "load 1 n",
        "iconst 2 2",
        "mulc 3 1 2",
        "store k 3",
        "load 4 k",
        "call 5 int_to_float float 1 4",
        "fconst 6 0.5",
        "addc 7 5 6",
        "ret 7",
    ];
    let floats = scan_float_vars(
        &params,
        &kinds,
        &tokenize(&body),
        &HashMap::new(),
        &HashMap::new(),
        &HashSet::new(),
    );
    assert!(!floats.contains("__closure"));
    assert!(!floats.contains("n"));
    assert!(!floats.contains("k"));

    // A genuinely Float unannotated param paired with a float op IS inferred.
    let float_params = vec!["__closure".to_string(), "x".to_string(), "n".to_string()];
    let float_kinds = vec![String::new(), String::new(), String::new()];
    let mixed_body = vec![
        "load 1 x",
        "fconst 2 1.0",
        "addc 3 1 2",
        "store y 3",
        "load 4 n",
        "iconst 5 2",
        "mulc 6 4 5",
        "store k 6",
        "ret 3",
    ];
    let mixed_floats = scan_float_vars(
        &float_params,
        &float_kinds,
        &tokenize(&mixed_body),
        &HashMap::new(),
        &HashMap::new(),
        &HashSet::new(),
    );
    assert!(mixed_floats.contains("x"));
    assert!(mixed_floats.contains("y"));
    assert!(!mixed_floats.contains("n"));
    assert!(!mixed_floats.contains("k"));
}

#[test]
fn fuse_int_parts_respects_shadowed_int_to_string() {
    let lines: Vec<&str> = INT_CONCAT
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let mut declared = HashMap::new();
    declared.insert("int_to_string".to_string(), FuncId::from_u32(1));
    assert!(fuse_int_parts(&lines, &[], &declared, &HashMap::new()).is_none());

    let param_shadow = vec!["int_to_string".to_string()];
    assert!(fuse_int_parts(&lines, &param_shadow, &HashMap::new(), &HashMap::new()).is_none());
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
fn parse_i64_operand_accepts_full_u64_and_i64_min_literals() {
    assert_eq!(
        parse_i64_operand("0xFFFFFFFFFFFFFFFF", "constant", "iconst", "main").unwrap(),
        -1i64
    );
    assert_eq!(
        parse_i64_operand("18446744073709551615", "constant", "iconst", "main").unwrap(),
        -1i64
    );
    assert_eq!(
        parse_i64_operand("-0x8000000000000000", "constant", "iconst", "main").unwrap(),
        i64::MIN
    );
    assert!(parse_i64_operand("-0x8000000000000001", "constant", "iconst", "main").is_err());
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
    globals.insert("__g_cb".to_string(), g_id);
    let lines = vec!["call 2 __g_cb int 0", "ret 2"];
    let empty_funcs = HashMap::new();
    let empty_lits = HashMap::new();
    let empty_structs = HashSet::new();
    let empty_str_globals = HashSet::new();
    let empty_bits = HashMap::new();
    let mctx = ModuleCtx {
        runtime_funcs: &runtime_funcs,
        declared_funcs: &empty_funcs,
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &globals,
        str_globals: &[],
        string_global_names: &empty_str_globals,
        preempt_flag: None,
        runtime_switches: None,
        invalid_sentinel: None,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: hooks,
        quarantine: false,
        fast_paths: hooks.is_none(),
        bits_aliases: &empty_bits,
    };
    let func = compile_ir_function(&mut codegen, &mctx, "main", "int", &[], &[], &lines)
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
    assert!(super::validate_combined_ir_contract(ir).is_ok());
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
fn self_append_refuses_fusion_across_intervening_call_between_concat_and_release() {
    let unsafe_append = "
        load 14 s
        load 15 s
        strref 16 m0s0
        concat 17 15 16
        call 19 inspect_old void 1 14
        call 24 pith_cstring_release void 1 14
        store s 17
    ";
    assert!(appends(unsafe_append).is_none());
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
fn nonneg_ignores_shadowed_local_or_global_length_calls() {
    use crate::ir_consumer::passes::nonneg::nonneg_vars;
    let body = vec![
        vec!["iconst", "1", "0"],
        vec!["store", "string_len", "1"],
        vec!["call", "2", "string_len", "int", "1", "1"],
        vec!["store", "x", "2"],
    ];
    let vars = nonneg_vars(&body, &[], |_| false, |_| false);
    assert!(!vars.contains("x"), "local-shadowed string_len must not be treated as nonneg");

    let body_global = vec![
        vec!["iconst", "1", "0"],
        vec!["call", "2", "bytes_len", "int", "1", "1"],
        vec!["store", "y", "2"],
    ];
    let vars_g = nonneg_vars(&body_global, &[], |n| n == "bytes_len", |_| false);
    assert!(!vars_g.contains("y"), "global-shadowed bytes_len must not be treated as nonneg");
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
    let empty_str_globals = HashSet::new();
    let empty_bits = HashMap::new();
    let mctx = ModuleCtx {
        runtime_funcs: &runtime_funcs,
        declared_funcs: &declared_funcs,
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &empty_globals,
        str_globals: &[],
        string_global_names: &empty_str_globals,
        preempt_flag: None,
        runtime_switches: None,
        invalid_sentinel: None,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: true,
        bits_aliases: &empty_bits,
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
    let func = compile_ir_function(&mut codegen, &mctx, "main", "int", &[], &[], &lines)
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
    let empty_str_globals = HashSet::new();
    let empty_bits = HashMap::new();
    let mctx = ModuleCtx {
        runtime_funcs: &runtime_funcs,
        declared_funcs: &declared_funcs,
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &empty_globals,
        str_globals: &[],
        string_global_names: &empty_str_globals,
        preempt_flag: None,
        runtime_switches: None,
        invalid_sentinel: None,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: true,
        bits_aliases: &empty_bits,
    };
    let lines = vec![
        "closure_stack 1 f_body",
        "store f 1",
        "iconst 2 41",
        "load 3 f",
        "callc 4 3 int 1 2",
        "ret 4",
    ];
    let func = compile_ir_function(&mut codegen, &mctx, "main", "int", &[], &[], &lines)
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
    let empty_str_globals = HashSet::new();
    let empty_bits = HashMap::new();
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
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &empty_globals,
        str_globals: &[],
        string_global_names: &empty_str_globals,
        preempt_flag: None,
        runtime_switches: None,
        invalid_sentinel: Some(sentinel_id),
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: true,
        bits_aliases: &empty_bits,
    };
    let lines = vec![
        "load 1 data",
        "load 2 off",
        "load 3 count",
        "call 4 bytes_read_word int 3 1 2 3",
        "ret 4",
    ];
    let params = vec!["data".to_string(), "off".to_string(), "count".to_string()];
    let param_kinds = vec!["word".to_string(), "word".to_string(), "word".to_string()];
    let func = compile_ir_function(
        &mut codegen,
        &mctx,
        "std_bytes_read_word",
        "int",
        &params,
        &param_kinds,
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
fn source_location_directives_compile_and_preserve_passes() {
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

    // `loc` lines whose line number matches a register ID must not inhibit
    // bits-wrapper detection, string fusion, or optional shell unpacking.
    let no_funcs = HashMap::new();
    let no_globals = HashMap::new();
    let params = vec!["a".to_string(), "b".to_string()];
    let bits_body = vec![
        "loc 1",
        "load 1 a",
        "loc 2",
        "load 2 b",
        "call 3 bit_and int 2 1 2",
        "ret 3",
    ];
    assert_eq!(
        super::passes::scans::detect_bits_wrapper(&params, &bits_body, &no_funcs, &no_globals),
        Some("band")
    );

    let concat_body = vec![
        "loc 3",
        "concat 3 1 2",
        "loc 4",
        "concat 4 3 5",
        "call 6 pith_cstring_release void 1 3",
    ];
    let fused = super::passes::string_fusion::fuse_concat_chains(
        &concat_body,
        &[],
        &no_funcs,
        &no_globals,
    )
    .expect("loc 3 must not block concat chain fusion on reg 3");
    assert!(fused.iter().any(|l| l.starts_with("concatn 4 3 ")));

    let opt_toks: Vec<Vec<&str>> = vec![
        vec!["loc", "10"],
        vec!["call", "10", "pith_list_get_opt", "tuple", "2", "1", "2"],
        vec!["optflag", "11", "10"],
        vec!["optval", "12", "10", "int", "8"],
        vec!["call", "13", "pith_struct_release", "void", "1", "10"],
    ];
    let unpackable = super::passes::scans::scan_unpackable_opt_regs(&opt_toks);
    assert!(
        unpackable.contains(&10),
        "loc 10 must not disqualify unpackable optional reg 10"
    );
}

#[test]
fn closure_opt_eliminates_stack_slots_in_nested_loop() {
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
func __lambda_1 2 unknown
param __closure word
param x word
iconst 3 0
call 2 pith_closure_get_env unknown 2 0 3
store step 2
load 4 x
load 5 step
mulc 6 4 5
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
func bench_closures 1 int
param iterations word
iconst 1 0
store add 1
iconst 2 0
store total 2
iconst 3 0
store i 3
label L0
load 4 i
load 5 iterations
lt 6 4 5
brif 6 L1 L2
label L1
load 7 add
load 8 i
call 9 make_adder closure 1 8
store add 9
call 10 pith_closure_release void 1 7
load 11 i
iconst 12 7
mod 13 11 12
iconst 14 1
addc 15 13 14
store step 15
closure_stack 16 __lambda_1
load 17 step
iconst 18 0
call 19 pith_closure_set_env void 3 16 18 17
store mul 16
iconst 20 0
store j 20
label L3
load 21 j
iconst 22 8
lt 23 21 22
brif 23 L4 L5
label L4
load 24 total
load 25 j
load 27 add
callc 26 27 int 1 25
addc 28 24 26
load 29 j
load 31 mul
call 30 __lambda_1 int 2 31 29
subc 32 28 30
load 33 add
load 34 j
call 35 apply_twice int 2 33 34
addc 36 32 35
store total 36
load 37 j
iconst 38 1
addnsw 39 37 38
store j 39
jmp L3
label L5
load 40 i
iconst 41 1
addnsw 42 40 41
store i 42
jmp L0
label L2
load 43 total
load 44 add
call 45 pith_closure_release void 1 44
ret 43
load 46 add
call 47 pith_closure_release void 1 46
iconst 48 0
ret 48
endfunc
";
    let mut codegen = crate::create_codegen().expect("codegen");
    let runtime_funcs =
        crate::runtime_imports::declare_runtime_functions(&mut codegen.module)
            .expect("declare runtime functions");
    let lines: Vec<&str> = ir.lines().collect();
    let funcs = super::ir::ir_functions(&lines);
    let mut declared_funcs = HashMap::new();
    for f in &funcs {
        let mut sig = codegen.module.make_signature();
        for _ in 0..f.params.len() {
            sig.params.push(AbiParam::new(types::I64));
        }
        sig.returns.push(AbiParam::new(types::I64));
        let fid = codegen
            .module
            .declare_function(f.name, Linkage::Local, &sig)
            .expect("declare");
        declared_funcs.insert(f.name.to_string(), fid);
    }
    let empty_lits = HashMap::new();
    let empty_structs = HashSet::new();
    let empty_globals = HashMap::new();
    let empty_str_globals = HashSet::new();
    let empty_bits = HashMap::new();
    let mctx = ModuleCtx {
        runtime_funcs: &runtime_funcs,
        declared_funcs: &declared_funcs,
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &empty_globals,
        str_globals: &[],
        string_global_names: &empty_str_globals,
        preempt_flag: None,
        runtime_switches: None,
        invalid_sentinel: None,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: true,
        bits_aliases: &empty_bits,
    };
    let cctx = super::passes::closure_opt::build_closure_opt_ctx(
        &funcs,
        &declared_funcs,
        &empty_globals,
        &empty_structs,
        &empty_str_globals,
    );
    let bench = funcs.iter().find(|f| f.name == "bench_closures").unwrap();
    let opt = super::passes::closure_opt::optimize_closures(
        &bench.body,
        bench.name,
        &bench.params,
        &bench.param_kinds,
        &cctx,
        &declared_funcs,
        &empty_globals,
        &empty_structs,
        &empty_str_globals,
    )
    .expect("opt");
    let opt_refs: Vec<&str> = opt.iter().map(String::as_str).collect();
    let mut bench_func = compile_ir_function(
        &mut codegen,
        &mctx,
        bench.name,
        bench.retkind,
        &bench.params,
        &bench.param_kinds,
        &opt_refs,
    )
    .expect("compile bench");
    struct TestInliner<'a> {
        bodies: &'a HashMap<FuncId, cranelift::codegen::ir::Function>,
    }
    impl cranelift::codegen::inline::Inline for TestInliner<'_> {
        fn inline(
            &mut self,
            caller: &cranelift::codegen::ir::Function,
            _call_inst: cranelift::codegen::ir::Inst,
            _call_opcode: cranelift::codegen::ir::Opcode,
            callee: cranelift::codegen::ir::FuncRef,
            _call_args: &[Value],
        ) -> cranelift::codegen::inline::InlineCommand<'_> {
            use cranelift::codegen::inline::InlineCommand;
            let cranelift::codegen::ir::ExternalName::User(name_ref) =
                caller.dfg.ext_funcs[callee].name
            else {
                return InlineCommand::KeepCall;
            };
            let id = FuncId::from_u32(caller.params.user_named_funcs()[name_ref].index);
            match self.bodies.get(&id) {
                Some(body) => InlineCommand::Inline {
                    callee: std::borrow::Cow::Borrowed(body),
                    visit_callee: false,
                },
                None => InlineCommand::KeepCall,
            }
        }
    }
    let mut bodies = HashMap::new();
    for lname in ["__lambda_0", "__lambda_1"] {
        let lf = funcs.iter().find(|f| f.name == lname).unwrap();
        let lfunc = compile_ir_function(
            &mut codegen,
            &mctx,
            lf.name,
            lf.retkind,
            &lf.params,
            &lf.param_kinds,
            &lf.body,
        )
        .expect("compile lambda");
        let mut lctx = codegen.module.make_context();
        lctx.func = lfunc;
        lctx.legalize(codegen.module.isa()).expect("legalize");
        bodies.insert(declared_funcs[lname], lctx.func);
    }
    let mut bctx = codegen.module.make_context();
    bctx.func = bench_func;
    bctx.inline(TestInliner { bodies: &bodies })
        .expect("inline");
    bench_func = bctx.func;
    super::post_passes::stack_slot_elim::elim_dead_stack_slots(&mut bench_func);
    let clif = bench_func.display().to_string();
    assert!(
        !clif.contains("stack_addr"),
        "expected all closure stack slots eliminated:\n{clif}"
    );
    assert!(
        !clif.contains("load.i64"),
        "expected all closure capture loads forwarded:\n{clif}"
    );
    assert!(
        !clif.contains("store"),
        "expected all closure header/env stores eliminated:\n{clif}"
    );
}

#[test]
fn store_of_unknown_reg_in_branch_preserves_float_and_string_var_kinds() {
    // CG-C4: storing an `unknown`-kind register (e.g., prologue `0` or untyped
    // call) into a float or string variable in one branch must not cause later
    // text-order loads/compares to lower as integer operations.
    let mut codegen = crate::create_codegen().expect("codegen");
    let runtime_funcs = crate::runtime_imports::declare_runtime_functions(&mut codegen.module)
        .expect("declare runtime functions");
    let mut ext_sig = codegen.module.make_signature();
    ext_sig.returns.push(AbiParam::new(types::I64));
    let ext_id = codegen
        .module
        .declare_function("ext_unknown", Linkage::Local, &ext_sig)
        .expect("declare ext_unknown");
    let mut declared_funcs = HashMap::new();
    declared_funcs.insert("ext_unknown".to_string(), ext_id);
    let empty_lits = HashMap::new();
    let empty_structs = HashSet::new();
    let empty_globals = HashMap::new();
    let empty_str_globals = HashSet::new();
    let empty_bits = HashMap::new();
    let mctx = ModuleCtx {
        runtime_funcs: &runtime_funcs,
        declared_funcs: &declared_funcs,
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &empty_globals,
        str_globals: &[],
        string_global_names: &empty_str_globals,
        preempt_flag: None,
        runtime_switches: None,
        invalid_sentinel: None,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: true,
        bits_aliases: &empty_bits,
    };
    let float_lines = vec![
        "load 1 x",
        "store v 1",
        "load 2 flag",
        "brif 2 Lbranch Lafter",
        "label Lbranch",
        "call 3 ext_unknown unknown 0",
        "store v 3",
        "jmp Lafter",
        "label Lafter",
        "load 4 v",
        "fconst 5 1.5",
        "lt 6 4 5",
        "ret 6",
    ];
    let float_params = vec!["flag".to_string(), "x".to_string()];
    let float_kinds = vec!["word".to_string(), "float".to_string()];
    let float_func = compile_ir_function(
        &mut codegen,
        &mctx,
        "test_float_branch",
        "int",
        &float_params,
        &float_kinds,
        &float_lines,
    )
    .expect("float branch IR must compile");
    let float_clif = float_func.display().to_string();
    assert!(
        float_clif.contains("fcmp lt"),
        "expected float comparison `fcmp lt` to survive unknown-kind branch store:\n{float_clif}"
    );

    let str_lines = vec![
        "load 1 s",
        "store t 1",
        "load 2 flag",
        "brif 2 Lbranch2 Lafter2",
        "label Lbranch2",
        "call 3 ext_unknown unknown 0",
        "store t 3",
        "jmp Lafter2",
        "label Lafter2",
        "load 4 t",
        "load 5 t",
        "lt 6 4 5",
        "ret 6",
    ];
    let str_params = vec!["flag".to_string(), "s".to_string()];
    let str_kinds = vec!["word".to_string(), "string".to_string()];
    let str_func = compile_ir_function(
        &mut codegen,
        &mctx,
        "test_string_branch",
        "int",
        &str_params,
        &str_kinds,
        &str_lines,
    )
    .expect("string branch IR must compile");
    let str_clif = str_func.display().to_string();
    let lt_id = runtime_funcs["pith_cstring_lt"].as_u32();
    assert!(
        str_clif.contains(&format!("u0:{lt_id}")),
        "expected string comparison call `pith_cstring_lt` to survive unknown-kind branch store:\n{str_clif}"
    );
}

#[test]
fn fuse_int_parts_refuses_fold_when_number_reg_redefined() {
    // CG-H4: if the integer input register to `int_to_string` is overwritten
    // before the `concat`, folding must NOT read the overwritten value.
    let lines = vec![
        "strref 1 s0",
        "iconst 2 1",
        "call 3 int_to_string string 1 2",
        "iconst 2 99",
        "concat 4 1 3",
        "call 5 pith_cstring_release void 1 3",
        "ret 4",
    ];
    let res = super::passes::string_fusion::fuse_int_parts(
        &lines,
        &[],
        &HashMap::new(),
        &HashMap::new(),
    );
    assert!(
        res.is_none(),
        "must not fold int_to_string when input register 2 is redefined before concat"
    );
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
    let (known_regs, known_vars) =
        super::passes::scans::scan_known_closures(&tokenized, &params, &HashMap::new());
    assert!(
        !known_vars.contains_key("f"),
        "branch-only local store must not mark `f` unconditionally known"
    );
    assert!(
        !known_regs.contains_key(&3),
        "load of branch-only local `f` must not mark reg 3 known"
    );
}

#[test]
fn scan_float_vars_respects_shadowing_of_short_runtime_names() {
    // CG-C1: short runtime float names (`pow`, `to_int`, `round`, `sqrt`) shadowed
    // by declared functions, globals, structs, locals, or params must NOT trigger
    // `runtime_returns_float` or `runtime_param_is_float`.
    let params = vec!["__closure".to_string(), "a".to_string(), "b".to_string()];
    let kinds = vec![String::new(), String::new(), String::new()];
    let body = vec![
        "load 1 a",
        "load 2 b",
        "call 3 pow int 2 1 2",
        "store r_pow 3",
        "call 4 to_int int 1 1",
        "store r_ti 4",
        "call 5 sqrt int 1 2",
        "store r_sq 5",
        "call 6 round int 1 1",
        "store r_rd 6",
        "ret 3",
    ];
    let mut declared = HashMap::new();
    declared.insert("pow".to_string(), FuncId::from_u32(1));
    let mut globals = HashMap::new();
    globals.insert("to_int".to_string(), DataId::from_u32(1));
    let mut structs = HashSet::new();
    structs.insert("sqrt".to_string());
    let mut local_body = body.clone();
    local_body.insert(0, "iconst 9 0");
    local_body.insert(1, "store round 9");
    let floats = scan_float_vars(
        &params,
        &kinds,
        &tokenize(&local_body),
        &declared,
        &globals,
        &structs,
    );
    assert!(
        floats.is_empty(),
        "shadowed runtime float names must not infer float vars: {floats:?}"
    );

    // Unshadowed `pow` and `to_int` still infer both return and unannotated params.
    let unshadowed = scan_float_vars(
        &params,
        &kinds,
        &tokenize(&body),
        &HashMap::new(),
        &HashMap::new(),
        &HashSet::new(),
    );
    assert!(unshadowed.contains("a"));
    assert!(unshadowed.contains("b"));
    assert!(unshadowed.contains("r_pow"));
    assert!(unshadowed.contains("r_sq"));
    assert!(unshadowed.contains("r_rd"));

    // End-to-end: calling a user `func pow 2 int` and adding 1 must lower to iadd, not fadd.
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
    let empty_structs = HashSet::new();
    let empty_globals = HashMap::new();
    let empty_str_globals = HashSet::new();
    let empty_bits = HashMap::new();
    let mctx = ModuleCtx {
        runtime_funcs: &runtime,
        declared_funcs: &declared_funcs,
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &empty_globals,
        str_globals: &[],
        string_global_names: &empty_str_globals,
        preempt_flag: None,
        runtime_switches: None,
        invalid_sentinel: None,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: false,
        bits_aliases: &empty_bits,
    };
    let main_lines = vec![
        "iconst 1 3",
        "iconst 2 4",
        "call 3 pow int 2 1 2",
        "store z 3",
        "load 4 z",
        "iconst 5 1",
        "add 6 4 5",
        "ret 6",
    ];
    let func = compile_ir_function(&mut codegen, &mctx, "main", "int", &[], &[], &main_lines)
        .expect("shadowed pow must compile");
    let clif = func.display().to_string();
    assert!(!clif.contains("fadd"), "shadowed pow must not promote to fadd:\n{clif}");
    assert!(clif.contains("iadd"), "expected integer iadd:\n{clif}");
    compile_with_runtime_for_ir(ir).expect("full module with shadowed pow compiles");
}

#[test]
fn ir_functions_parses_param_kind_from_third_token_only() {
    // CG-C2: `param float` (no 3rd token) must NOT be parsed as kind `"float"`,
    // `param s string` MUST be parsed as `"string"`, and trailing 4th tokens
    // must not hijack the kind.
    let ir = "\
func f 6 int
param float
param word
param string
param s string
param x float
param y int float
ret 0
endfunc
";
    let lines: Vec<&str> = ir.lines().collect();
    let funcs = ir_functions(&lines);
    assert_eq!(funcs.len(), 1);
    assert_eq!(
        funcs[0].params,
        vec!["float", "word", "string", "s", "x", "y"]
    );
    assert_eq!(funcs[0].param_kinds, vec!["", "", "", "string", "float", ""]);

    // A `string`-annotated param must not be treated as an unannotated param in `scan_float_vars`.
    let body = vec!["load 1 s", "fconst 2 1.0", "fadd 3 1 2", "ret 3"];
    let floats = scan_float_vars(
        &["s".to_string()],
        &["string".to_string()],
        &tokenize(&body),
        &HashMap::new(),
        &HashMap::new(),
        &HashSet::new(),
    );
    assert!(
        !floats.contains("s"),
        "string-annotated param must not be inferred as float"
    );
}

#[test]
fn fuse_concat_chains_refuses_fusion_when_part_register_redefined() {
    // CG-C3: part register 27 collected at m0 (`concat 28 26 27`) is redefined
    // before `last` (`concat 35 31 34`), so fusing would read the overwritten reg 27.
    let redefined_first_part = "
        strref 26 m0s0
        strref 27 m0s1
        concat 28 26 27
        strref 27 m0s2
        strref 30 m0s3
        concat 31 28 30
        call 32 pith_cstring_release void 1 28
        store out 31
    ";
    assert!(
        fuse(redefined_first_part).is_none(),
        "must not fuse concat chain when part reg 27 from m0 is redefined before last"
    );

    // Part register 30 collected at intermediate member m1 is redefined before m2 (`last`).
    let redefined_mid_part = "
        strref 26 m0s0
        strref 27 m0s1
        concat 28 26 27
        strref 30 m0s2
        concat 31 28 30
        call 32 pith_cstring_release void 1 28
        load 30 other
        strref 34 m0s3
        concat 35 31 34
        call 36 pith_cstring_release void 1 31
        store out 35
    ";
    assert!(
        fuse(redefined_mid_part).is_none(),
        "must not fuse concat chain when part reg 30 from m1 is redefined before m2"
    );

    // Part register redefined by a PURE_CONCAT_CALLS dst (`chr`) before `last`.
    let redefined_by_call = "
        strref 26 m0s0
        strref 27 m0s1
        concat 28 26 27
        iconst 29 65
        call 27 chr string 1 29
        concat 31 28 27
        call 32 pith_cstring_release void 1 28
        store out 31
    ";
    assert!(
        fuse(redefined_by_call).is_none(),
        "must not fuse concat chain when part reg 27 is redefined by a call before last"
    );
}

#[test]
fn scan_float_and_string_vars_iterate_to_fixed_point_kill_redefs_and_seed_float_param() {
    // CG-C6:
    // 1. Reverse-order 5-hop chain requires >3 fixed-point rounds for both float and string scans.
    let float_chain = vec![
        "label L0",
        "load 5 v4",
        "store v5 5",
        "load 4 v3",
        "store v4 4",
        "load 3 v2",
        "store v3 3",
        "load 2 v1",
        "store v2 2",
        "fconst 1 1.5",
        "store v1 1",
        "jmp L0",
    ];
    let fvars = scan_float_vars(
        &[],
        &[],
        &tokenize(&float_chain),
        &HashMap::new(),
        &HashMap::new(),
        &HashSet::new(),
    );
    for v in ["v1", "v2", "v3", "v4", "v5"] {
        assert!(fvars.contains(v), "expected {v} in float_vars: {fvars:?}");
    }

    let str_chain = vec![
        "label L0",
        "load 5 s4",
        "store s5 5",
        "load 4 s3",
        "store s4 4",
        "load 3 s2",
        "store s3 3",
        "load 2 s1",
        "store s2 2",
        "strref 1 m0s0",
        "store s1 1",
        "jmp L0",
    ];
    let svars = scan_string_vars(&[], &[], &tokenize(&str_chain), &HashSet::new());
    for v in ["s1", "s2", "s3", "s4", "s5"] {
        assert!(svars.contains(v), "expected {v} in string_vars: {svars:?}");
    }

    // 2. Redefined register must be cleared on non-float / non-string defs.
    let float_redef = vec![
        "fconst 1 1.5",
        "store keep_f 1",
        "iconst 1 42",
        "store int_v 1",
        "load 2 unann",
        "iconst 2 7",
        "fconst 3 2.0",
        "fadd 4 2 3",
        "ret 4",
    ];
    let fvars_redef = scan_float_vars(
        &["unann".to_string()],
        &[String::new()],
        &tokenize(&float_redef),
        &HashMap::new(),
        &HashMap::new(),
        &HashSet::new(),
    );
    assert!(fvars_redef.contains("keep_f"));
    assert!(
        !fvars_redef.contains("int_v"),
        "redefined reg 1 must not poison int_v: {fvars_redef:?}"
    );
    assert!(
        !fvars_redef.contains("unann"),
        "redefined reg 2 must not poison unannotated param unann: {fvars_redef:?}"
    );

    let str_redef = vec![
        "strref 1 m0s0",
        "store keep_s 1",
        "iconst 1 99",
        "store int_v 1",
        "ret 1",
    ];
    let svars_redef = scan_string_vars(&[], &[], &tokenize(&str_redef), &HashSet::new());
    assert!(svars_redef.contains("keep_s"));
    assert!(
        !svars_redef.contains("int_v"),
        "redefined reg 1 must not poison int_v in scan_string_vars: {svars_redef:?}"
    );

    // 3. `float` param implicit register 0 used directly without `load` must propagate.
    let implicit_float = vec!["iconst 1 0", "add 2 0 1", "store out_f 2", "ret 2"];
    let fvars_imp = scan_float_vars(
        &["x".to_string()],
        &["float".to_string()],
        &tokenize(&implicit_float),
        &HashMap::new(),
        &HashMap::new(),
        &HashSet::new(),
    );
    assert!(
        fvars_imp.contains("out_f"),
        "implicit float param reg 0 must propagate to out_f: {fvars_imp:?}"
    );
}

#[test]
fn virtual_opt_validates_arity_defines_elided_release_dst_and_checks_nargs_overflow() {
    // CG-H1:
    // 1. Wrong arity on virtualized pair getter returns CompileError instead of panicking.
    let bad_arity_opt = "\
func main 0 int
call 1 pith_list_first_opt tuple 0
optflag 2 1
call 3 pith_struct_release void 1 1
ret 2
endfunc
";
    let err = compile_with_runtime_for_ir(bad_arity_opt)
        .expect_err("wrong arity on virtualized pair getter must return CompileError")
        .to_string();
    assert!(
        err.contains("passes 0 args, expected 1"),
        "expected arity error on virtualized pair getter, got: {err}"
    );

    // 2. Elided pith_struct_release on virtualized optional must define its dst reg (0)
    //    and clear stale float kind so subsequent reads lower cleanly as integer.
    let elided_rel_dst = "\
func main 1 int
param xs word
load 1 xs
call 2 pith_list_first_opt tuple 1 1
optflag 3 2
fconst 4 1.5
call 4 pith_struct_release void 1 2
iconst 5 1
add 6 4 5
add 7 3 6
ret 7
endfunc
";
    let mut codegen = crate::create_codegen().expect("codegen");
    let runtime = crate::declare_runtime_functions(&mut codegen.module).expect("runtime");
    let empty_funcs = HashMap::new();
    let empty_lits = HashMap::new();
    let empty_structs = HashSet::new();
    let empty_globals = HashMap::new();
    let empty_str_globals = HashSet::new();
    let empty_bits = HashMap::new();
    let mctx = ModuleCtx {
        runtime_funcs: &runtime,
        declared_funcs: &empty_funcs,
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &empty_globals,
        str_globals: &[],
        string_global_names: &empty_str_globals,
        preempt_flag: None,
        runtime_switches: None,
        invalid_sentinel: None,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: true,
        bits_aliases: &empty_bits,
    };
    let lines: Vec<&str> = elided_rel_dst
        .lines()
        .skip(2)
        .take(9)
        .collect();
    let func = compile_ir_function(
        &mut codegen,
        &mctx,
        "main",
        "int",
        &["xs".to_string()],
        &["word".to_string()],
        &lines,
    )
    .expect("elided pith_struct_release dst must be defined and cleared");
    let clif = func.display().to_string();
    assert!(
        !clif.contains("fadd"),
        "elided pith_struct_release must clear stale float kind on dst reg:\n{clif}"
    );

    // 3. Shadowed pith_struct_release must NOT be elided on a virtualized optional.
    let shadowed_rel = "\
func main 2 int
param xs word
param pith_struct_release word
load 1 xs
call 2 pith_list_first_opt tuple 1 1
optflag 3 2
iconst 4 9
call 5 pith_struct_release void 1 4
ret 3
endfunc
";
    compile_with_runtime_for_ir(shadowed_rel)
        .expect("shadowed pith_struct_release must compile without elision");

    // 4. `nargs = usize::MAX` must not overflow in `is_unpackable_opt_def` or `scan_float_vars`.
    let huge_parts = vec!["call", "1", "pith_list_first_opt", "tuple", "18446744073709551615"];
    assert!(!is_unpackable_opt_def(&huge_parts));
    let huge_float_call = vec![vec![
        "call",
        "1",
        "pow",
        "int",
        "18446744073709551615",
        "0",
    ]];
    let _ = scan_float_vars(
        &["x".to_string()],
        &[String::new()],
        &huge_float_call,
        &HashMap::new(),
        &HashMap::new(),
        &HashSet::new(),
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
    let empty_str_globals = HashSet::new();
    let empty_bits = HashMap::new();
    let mctx = ModuleCtx {
        runtime_funcs: &runtime,
        declared_funcs: &empty_funcs,
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &empty_globals,
        str_globals: &[],
        string_global_names: &empty_str_globals,
        preempt_flag: None,
        runtime_switches: Some(switches),
        invalid_sentinel: None,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: true,
        bits_aliases: &empty_bits,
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
        &["word".to_string()],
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
func mod___cc_register_tracers 2 void
param a word
param b word
iconst 1 0
ret 1
endfunc
func main 0 int
iconst 1 7
call 2 __init_globals int 1 1
call 3 __init_globals_mod int 1 2
call 4 mod___cc_register_tracers void 2 1 2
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
    globals.insert("x".to_string(), gx);
    globals.insert("s".to_string(), gs);
    let mut str_global_names = HashSet::new();
    str_global_names.insert("s".to_string());
    let empty_funcs = HashMap::new();
    let empty_lits = HashMap::new();
    let empty_structs = HashSet::new();
    let empty_bits = HashMap::new();
    let mctx = ModuleCtx {
        runtime_funcs: &runtime,
        declared_funcs: &empty_funcs,
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &globals,
        str_globals: &[],
        string_global_names: &str_global_names,
        preempt_flag: None,
        runtime_switches: None,
        invalid_sentinel: None,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: false,
        bits_aliases: &empty_bits,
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
        &["word".to_string(), "word".to_string()],
        &shadowed_body,
    )
    .expect("param-shadowed global must compile");
    let shadowed_clif = shadowed_fn.display().to_string();
    assert!(
        !shadowed_clif.contains("global_value"),
        "param `x` and `s` must shadow globals instead of loading/storing global_value:\n{shadowed_clif}"
    );
    assert!(
        !shadowed_clif.contains("pith_concat_cstr"),
        "word param `s` shadowing string global must not tag load as string:\n{shadowed_clif}"
    );

    let unshadowed_body = vec!["load 1 x", "iconst 2 5", "store x 2", "ret 1"];
    let global_fn = compile_ir_function(
        &mut codegen,
        &mctx,
        "uses_global",
        "int",
        &[],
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
    let mut codegen = crate::create_codegen().expect("codegen");
    let runtime_funcs = crate::declare_runtime_functions(&mut codegen.module).expect("runtime");
    let empty_funcs = HashMap::new();
    let empty_lits = HashMap::new();
    let empty_structs = HashSet::new();
    let empty_globals = HashMap::new();
    let empty_str_globals = HashSet::new();
    let empty_bits = HashMap::new();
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
    let mctx = ModuleCtx {
        runtime_funcs: &runtime_funcs,
        declared_funcs: &empty_funcs,
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &empty_globals,
        str_globals: &[],
        string_global_names: &empty_str_globals,
        preempt_flag: None,
        runtime_switches: None,
        invalid_sentinel,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: true,
        bits_aliases: &empty_bits,
    };
    let param_names: Vec<String> = params.iter().map(|s| s.to_string()).collect();
    let param_kinds: Vec<String> = vec!["word".to_string(); params.len()];
    compile_ir_function(
        &mut codegen,
        &mctx,
        "test_fn",
        "int",
        &param_names,
        &param_kinds,
        body,
    )
    .expect("compile_test_fn")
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
fn int_to_float_and_float_to_int_emit_inline_fast_paths() {
    let body = [
        "load 1 x",
        "call 2 pith_int_to_float float 1 1",
        "fconst 3 1.5",
        "add 4 2 3",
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
        "result of inlined pith_int_to_float must be tracked as float:\n{clif}"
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
fn inline_list_get_opt_uses_header_flags_and_omits_elem_size_load() {
    let body = [
        "load 1 xs",
        "load 2 idx",
        "call 3 pith_list_get_opt tuple 2 1 2",
        "field 4 3 0 int is_some",
        "brif 4 L1 L2",
        "label L1",
        "field 5 3 8 int val",
        "call 6 pith_struct_release void 1 3",
        "ret 5",
        "label L2",
        "call 7 pith_struct_release void 1 3",
        "iconst 8 0",
        "ret 8",
    ];
    let clif = compile_test_fn(&["xs", "idx"], &body).display().to_string();
    assert!(
        !clif.contains("pith_list_get_opt"),
        "non-escaping pith_list_get_opt must lower inline:\n{clif}"
    );
    assert!(
        clif.contains("table"),
        "inline_list_get_opt header probes must carry HEADER_FLAGS (table):\n{clif}"
    );
    assert!(
        clif.contains("heap"),
        "inline_list_get_opt element read must carry ELEM_FLAGS (heap):\n{clif}"
    );
    let elem_size_off = format!("+{}", pith_runtime::abi::LIST_IMPL_ELEM_SIZE_OFFSET);
    assert!(
        !clif.contains(&elem_size_off),
        "inline_list_get_opt must not emit redundant elem_size load ({elem_size_off}):\n{clif}"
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
    let empty_str_globals = HashSet::new();
    let empty_bits = HashMap::new();
    let mctx = ModuleCtx {
        runtime_funcs: &runtime_funcs,
        declared_funcs: &declared_funcs,
        string_lits: &empty_lits,
        struct_names: &empty_structs,
        global_data: &empty_globals,
        str_globals: &[],
        string_global_names: &empty_str_globals,
        preempt_flag: None,
        runtime_switches: None,
        invalid_sentinel,
        overflow_traps_data: None,
        symtab_desc_data: None,
        sanitize: None,
        quarantine: false,
        fast_paths: true,
        bits_aliases: &empty_bits,
    };

    let build_one = |codegen: &mut crate::CodeGen, name: &str, params: &[&str], body: &[&str]| {
        let pnames: Vec<String> = params.iter().map(|s| s.to_string()).collect();
        let pkinds = vec!["word".to_string(); params.len()];
        let func = compile_ir_function(codegen, &mctx, name, "int", &pnames, &pkinds, body)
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
    let keep_calls = resolve(super::module::LOOP_KEEP_CALLS);
    let retain_list = resolve(super::module::LOOP_RETAIN_LIST_CALLS);
    let release_list = resolve(super::module::LOOP_RELEASE_LIST_CALLS);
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
fn fuse_map_key_lookups_rewrites_valid_and_skips_unsafe_sites() {
    use super::passes::string_fusion::fuse_map_key_lookups;

    let empty_funcs: HashMap<String, FuncId> = HashMap::new();
    let empty_globals: HashMap<String, DataId> = HashMap::new();
    let mut buf_aliases: HashMap<String, i32> = HashMap::new();
    buf_aliases.insert("std_bytes_ByteBuffer_string".to_string(), 0);
    let mut bytes_slice_aliases: HashSet<String> = HashSet::new();
    bytes_slice_aliases.insert("std_bytes_slice".to_string());

    // 1. All valid string, buffer, and bytes-slice patterns fuse cleanly.
    let valid_body = [
        "load 1 m",
        "load 2 s",
        "iconst 3 1",
        "iconst 4 5",
        "call 5 pith_cstring_substring string 3 2 3 4",
        "call 6 map_get_opt tuple 2 1 5",
        "call 7 pith_cstring_release void 1 5",
        "call 8 pith_cstring_substring string 3 2 3 4",
        "call 9 contains_key bool 2 1 8",
        "call 10 pith_cstring_release void 1 8",
        "call 25 pith_cstring_substring string 3 2 3 4",
        "call 26 map_remove void 2 1 25",
        "call 27 pith_cstring_release void 1 25",
        "load 11 buf",
        "call 12 std_bytes_ByteBuffer_string string 1 11",
        "call 13 map_get_opt tuple 2 1 12",
        "call 14 pith_cstring_release void 1 12",
        "call 28 std_bytes_ByteBuffer_string string 1 11",
        "call 29 map_remove void 2 1 28",
        "call 30 pith_cstring_release void 1 28",
        "load 15 raw_buf",
        "call 16 byte_buffer_string string 1 15",
        "call 17 map_contains_key bool 2 1 16",
        "call 18 pith_cstring_release void 1 16",
        "load 19 bm",
        "load 20 raw_bytes",
        "call 21 std_bytes_slice bytes 3 20 3 4",
        "call 22 map_get_bkey_opt tuple 2 19 21",
        "call 23 pith_bytes_release void 1 21",
        "call 31 bytes_slice bytes 3 20 3 4",
        "call 32 map_contains_bkey bool 2 19 31",
        "call 33 pith_bytes_release void 1 31",
        "call 34 std_bytes_slice bytes 3 20 3 4",
        "call 35 map_remove_bkey void 2 19 34",
        "call 36 pith_bytes_release void 1 34",
        "ret 9",
    ];
    let fused = fuse_map_key_lookups(
        &valid_body,
        &[
            "m".into(),
            "s".into(),
            "buf".into(),
            "raw_buf".into(),
            "bm".into(),
            "raw_bytes".into(),
        ],
        &empty_funcs,
        &empty_globals,
        &buf_aliases,
        &bytes_slice_aliases,
    )
    .expect("all valid sites should fuse");
    let joined = fused.join("\n");
    assert!(joined.contains("call 6 pith_map_get_cstr_substr_opt tuple 4 1 2 3 4"));
    assert!(joined.contains("call 9 pith_map_contains_cstr_substr bool 4 1 2 3 4"));
    assert!(joined.contains("call 26 pith_map_remove_cstr_substr void 4 1 2 3 4"));
    assert!(joined.contains("field 12 11 0 int handle"));
    assert!(joined.contains("call 13 pith_map_get_cstr_buf_opt tuple 2 1 12"));
    assert!(joined.contains("field 28 11 0 int handle"));
    assert!(joined.contains("call 29 pith_map_remove_cstr_buf void 2 1 28"));
    assert!(joined.contains("call 17 pith_map_contains_cstr_buf bool 2 1 15"));
    assert!(joined.contains("call 22 pith_map_get_bkey_slice_opt tuple 4 19 20 3 4"));
    assert!(joined.contains("call 32 pith_map_contains_bkey_slice bool 4 19 20 3 4"));
    assert!(joined.contains("call 35 pith_map_remove_bkey_slice void 4 19 20 3 4"));
    assert!(!joined.contains("pith_cstring_substring"));
    assert!(!joined.contains("pith_cstring_release"));
    assert!(!joined.contains("std_bytes_ByteBuffer_string"));
    assert!(!joined.contains("byte_buffer_string"));
    assert!(!joined.contains("std_bytes_slice"));
    assert!(!joined.contains("bytes_slice"));
    assert!(!joined.contains("pith_bytes_release"));

    // 2. Extra use of key_reg prevents fusion.
    let extra_use = [
        "load 1 m",
        "load 2 s",
        "iconst 3 0",
        "iconst 4 2",
        "call 5 pith_cstring_substring string 3 2 3 4",
        "call 6 contains_key bool 2 1 5",
        "call 7 pith_cstring_release void 1 5",
        "store leak 5",
        "ret 6",
    ];
    assert!(
        fuse_map_key_lookups(
            &extra_use,
            &[],
            &empty_funcs,
            &empty_globals,
            &buf_aliases,
            &bytes_slice_aliases,
        )
        .is_none(),
        "extra use of key_reg must block fusion"
    );

    // 3. Missing release prevents fusion.
    let missing_rel = [
        "load 1 m",
        "load 2 s",
        "iconst 3 0",
        "iconst 4 2",
        "call 5 pith_cstring_substring string 3 2 3 4",
        "call 6 contains_key bool 2 1 5",
        "ret 6",
    ];
    assert!(
        fuse_map_key_lookups(
            &missing_rel,
            &[],
            &empty_funcs,
            &empty_globals,
            &buf_aliases,
            &bytes_slice_aliases,
        )
        .is_none(),
        "missing release must block fusion"
    );

    // 4. Shadowed runtime function name prevents fusion.
    let shadowed_body = [
        "load 1 m",
        "load 2 s",
        "iconst 3 0",
        "iconst 4 2",
        "call 5 pith_cstring_substring string 3 2 3 4",
        "call 6 contains_key bool 2 1 5",
        "call 7 pith_cstring_release void 1 5",
        "ret 6",
    ];
    let mut shadowed_funcs = HashMap::new();
    shadowed_funcs.insert("contains_key".to_string(), FuncId::from_u32(1));
    assert!(
        fuse_map_key_lookups(
            &shadowed_body,
            &[],
            &shadowed_funcs,
            &empty_globals,
            &buf_aliases,
            &bytes_slice_aliases,
        )
        .is_none(),
        "shadowed contains_key must block fusion"
    );
}

#[test]
fn fuse_buffer_io_rewrites_int_writes_and_tcp_buf_flushes() {
    use super::passes::string_fusion::fuse_buffer_io;

    let empty_funcs: HashMap<String, FuncId> = HashMap::new();
    let empty_globals: HashMap<String, DataId> = HashMap::new();
    let mut buf_write_str: HashMap<String, i32> = HashMap::new();
    buf_write_str.insert("std_bytes_ByteBuffer_write_string_utf8".to_string(), 0);
    let mut buf_bytes: HashMap<String, i32> = HashMap::new();
    buf_bytes.insert("std_bytes_ByteBuffer_bytes".to_string(), 0);
    let mut tcp_write_all: HashSet<String> = HashSet::new();
    tcp_write_all.insert("std_net_tcp_write_all_bytes".to_string());

    let body = [
        "load 1 out",
        "load 2 n",
        "call 3 int_to_string string 1 2",
        "rcall 4 5 std_bytes_ByteBuffer_write_string_utf8 int 2 1 3",
        "call 6 pith_cstring_release void 1 3",
        "load 7 fd",
        "call 8 std_bytes_ByteBuffer_bytes bytes 1 1",
        "rcall 9 10 std_net_tcp_write_all_bytes int 2 7 8",
        "call 11 pith_bytes_release void 1 8",
        "ret2 9 10",
    ];
    let fused = fuse_buffer_io(
        &body,
        &["out".into(), "n".into(), "fd".into()],
        &empty_funcs,
        &empty_globals,
        &buf_write_str,
        &buf_bytes,
        &tcp_write_all,
    )
    .expect("both buffer I/O sites should fuse");
    let joined = fused.join("\n");
    assert!(joined.contains("field 3 1 0 int handle"));
    assert!(joined.contains("rcall 4 5 pith_byte_buffer_write_int int 2 3 2"));
    assert!(joined.contains("field 8 1 0 int handle"));
    assert!(joined.contains("rcall 9 10 pith_tcp_write_all_buf int 2 7 8"));
    assert!(!joined.contains("int_to_string"));
    assert!(!joined.contains("pith_cstring_release"));
    assert!(!joined.contains("std_bytes_ByteBuffer_bytes"));
    assert!(!joined.contains("pith_bytes_release"));

    // Intervening mutation (e.g. out.clear()) blocks TCP buffer fusion.
    let unsafe_body = [
        "load 1 out",
        "load 7 fd",
        "call 8 std_bytes_ByteBuffer_bytes bytes 1 1",
        "call 12 std_bytes_ByteBuffer_clear void 1 1",
        "rcall 9 10 std_net_tcp_write_all_bytes int 2 7 8",
        "call 11 pith_bytes_release void 1 8",
        "ret2 9 10",
    ];
    assert!(
        fuse_buffer_io(
            &unsafe_body,
            &["out".into(), "fd".into()],
            &empty_funcs,
            &empty_globals,
            &buf_write_str,
            &buf_bytes,
            &tcp_write_all,
        )
        .is_none(),
        "intervening instruction between buf.bytes() and write_all_bytes must block fusion"
    );
}
