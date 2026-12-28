//! What the emitted text must say, and above all where a check may be missing.
//! None of these need an LLVM toolchain; `make llvm-check` runs the programs.

use super::*;
use crate::loops::MAX_BATCHED_LINES;
use crate::runtime_info::{prelude, KEEPS_HEADERS, KEEPS_LISTS, TRAP};
use pith_runtime::abi::{CSTRING_ALIGN, CSTRING_STATIC_MAGIC};
use pith_runtime::backtrace::pack_loc;
use std::collections::HashMap;

const OPTIONS: CompileOptions = CompileOptions {
    green_preempt: true,
    quarantine: false,
    sanitize_hooks: None,
    inline_small_fns: true,
};

/// `t = t + xs[i]`
const SUM: &str = "load 10 xs\nload 11 i\ncall 12 pith_list_get_value_strict int 2 10 11\nload 13 t\naddc 14 13 12\nstore t 14\n";
/// `ys[i] = i`
const PUT: &str = "load 20 ys\nload 21 i\ncall 22 pith_list_set_scalar_strict void 3 20 21 21\n";
/// `i = i + 1`
const STEP: &str = "load 90 i\niconst 91 1\naddnsw 92 90 91\nstore i 92\n";

/// The text of a whole program in one module, without the source lines.
fn emitted(ir: &str, options: CompileOptions) -> String {
    let module = emit_with(ir, 1, options).expect("emit");
    assert_eq!(module.shards.len(), 1);
    let lines = module.shards[0].text.lines();
    lines.map(|l| l.split_once(", !dbg !").map_or(l, |(code, _)| code).to_string() + "\n").collect()
}

/// The definition of the program's function `name`.
fn definition(text: &str, name: &str) -> String {
    let head = format!("@\"p.{name}\"(");
    let from = text.split("\ndefine ").find(|d| d.lines().next().is_some_and(|l| l.contains(&head)));
    let from = from.unwrap_or_else(|| panic!("{name} is not defined"));
    from.split_once("\n}").expect("end of function").0.to_string()
}

/// `f(xs, ys, n)`, called by a `main` that passes zeros.
fn program(body: &str) -> String {
    format!(
        "global shared 0\nfunc f 3 int\nparam xs word\nparam ys word\nparam n word\niconst 1 0\nstore t 1\n{body}\
         label done\nload 98 t\nret 98\nendfunc\n\
         func main 0 int\niconst 1 0\ncall 2 f int 3 1 1 1\nret 2\nendfunc\n"
    )
}

/// `f` with `while i < n` around `body` and `step`.
fn looping(body: &str, step: &str) -> String {
    program(&format!("store i 1\nlabel top\nload 2 i\nload 3 n\nlt 4 2 3\nbrif 4 body done\nlabel body\n{body}{step}jmp top\n"))
}

fn lowered(ir: &str) -> String {
    definition(&emitted(ir, OPTIONS), "f")
}

/// The part of `f` in one copy of its loop, or in the code around the copies:
/// `O` is the poll between batches, `T` the test ahead of one, `S` and `R` the
/// scan, `F` and `V` the copies with checks left out, and `L` all other code.
fn part(f: &str, kind: char) -> String {
    let mut inside = false;
    let lines = f.lines().filter(|line| {
        if let Some(label) = line.strip_prefix('"') {
            inside = label.starts_with(kind);
        }
        inside
    });
    lines.map(|l| format!("{l}\n")).collect()
}

/// The parts that jump to `kind`.
fn ways_into(f: &str, kind: char) -> String {
    "OTSRFVL".chars().filter(|&from| from != kind && part(f, from).contains(&format!("label %\"{kind}."))).collect()
}

fn bounds_checks(text: &str) -> usize {
    text.matches("@pith.list_get_strict").count() + text.matches("@pith.list_settable(").count()
}

fn overflow_checks(text: &str) -> usize {
    text.matches(".with.overflow.i64(").count()
}

/// Whether every way around a loop polls. A copy of a loop goes back to its own
/// start only until its batch ends, so what counts is the way out of the batch.
fn polls(f: &str) -> bool {
    let mut blocks: Vec<(&str, Vec<&str>)> = vec![("entry", Vec::new())];
    for line in f.lines().skip(2) {
        match line.strip_suffix(':') {
            Some(label) => blocks.push((label.trim_matches('"'), Vec::new())),
            None => blocks.last_mut().expect("a block").1.push(line),
        }
    }
    let mut next: HashMap<&str, Vec<&str>> = HashMap::new();
    for (label, lines) in blocks.iter().filter(|(_, lines)| !lines.iter().any(|l| l.contains("@pith.safepoint("))) {
        let jump = lines.last().copied().unwrap_or("");
        let to = jump.split("label %").skip(1).map(|j| j.split([',', ' ']).next().unwrap_or("").trim_matches('"'));
        let batched = jump.ends_with(", !prof !24");
        next.insert(label, to.skip(usize::from(batched)).collect());
    }
    // drop blocks that lead nowhere until none is left, or only a cycle is
    while let Some(done) = next.iter().find(|(_, to)| to.iter().all(|t| !next.contains_key(t))).map(|(l, _)| *l) {
        next.remove(done);
    }
    next.is_empty()
}

#[test]
fn a_read_goes_unchecked_only_where_the_batch_was_tested() {
    let f = lowered(&looping(SUM, STEP));
    assert_eq!((bounds_checks(&part(&f, 'F')), bounds_checks(&part(&f, 'L'))), (0, 1), "{f}");
    assert_eq!(ways_into(&f, 'F'), "T", "{f}");
    // the batch ends inside the list and does not start below zero
    let test = part(&f, 'T');
    let length = test.lines().find(|l| l.contains("@pith.list_len8(")).expect("a length").trim();
    let length = length.split(' ').next().unwrap();
    assert!(test.lines().any(|l| l.contains("@llvm.smin.i64(") && l.ends_with(&format!("i64 {length})"))), "{f}");
    assert!(test.contains("icmp sge i64") && test.contains(", 0\n"), "{f}");
}

#[test]
fn an_index_ahead_of_or_behind_the_counter_moves_the_test() {
    let at = |op: &str, by: i64| {
        let index = format!("load 10 xs\nload 11 i\niconst 15 {by}\n{op} 16 11 15\ncall 12 pith_list_get_value_strict int 2 10 16\n");
        lowered(&looping(&index, STEP))
    };
    let ahead = at("addc", 2);
    assert_eq!(bounds_checks(&part(&ahead, 'F')), 0, "{ahead}");
    assert!(part(&ahead, 'T').contains("sub nsw i64") && part(&ahead, 'T').contains(", 2\n"), "{ahead}");
    let behind = at("subc", 3);
    assert_eq!(bounds_checks(&part(&behind, 'F')), 0, "{behind}");
    assert!(part(&behind, 'T').lines().any(|l| l.contains("icmp sge") && l.ends_with(", 3")), "{behind}");
    // an offset that could pass the end of the integers proves nothing
    let far = at("addc", 1 << 40);
    assert_eq!(bounds_checks(&part(&far, 'F')), 1, "{far}");
}

#[test]
fn a_float_is_read_from_its_list_as_one() {
    let read = |kind: &str| lowered(&program(&format!("load 1 xs\nload 2 n\ncall 3 pith_list_get_value_strict {kind} 2 1 2\nstore t 3\n")));
    assert!(read("float").contains("call double @pith.list_get_strict_float("));
    assert!(read("int").contains("call i64 @pith.list_get_strict("));
}

#[test]
fn a_push_is_inline_and_the_value_it_hands_over_a_call() {
    let push = |name: &str| lowered(&program(&format!("load 1 xs\nload 2 n\ncall 3 {name} void 2 1 2\n")));
    assert!(push("pith_list_push_value").contains("call void @pith.list_push(i64"));
    assert!(push("pith_list_push_value_owned").contains("call void @pith_list_push_value_owned(i64"));
}

#[test]
fn a_store_goes_unchecked_only_into_a_list_of_plain_words() {
    let f = lowered(&looping(PUT, STEP));
    assert_eq!((bounds_checks(&part(&f, 'F')), bounds_checks(&part(&f, 'L'))), (0, 1), "{f}");
    let test = part(&f, 'T');
    let plain = test.lines().find(|l| l.contains("@pith.list_plain(")).expect("asks what the list holds");
    let plain = plain.trim().split(' ').next().unwrap();
    // no passes at all for a list whose elements it would have to release
    assert!(test.lines().any(|l| l.contains(&format!("select i1 {plain}, ")) && l.ends_with(", i64 0")), "{f}");
}

#[test]
fn a_loop_that_can_change_the_list_keeps_its_bounds_checks() {
    let owned = "load 30 ys\nload 31 n\ncall 32 pith_list_set_value_owned_strict void 3 30 31 31\n";
    let cases = [
        ("the list is replaced", format!("{SUM}load 30 ys\nstore xs 30\n")),
        ("a store that may free it, at an index nothing is known of", format!("{SUM}{owned}")),
        ("the index is not the counter", SUM.replace("load 11 i", "load 11 n")),
        ("the index is multiplied", SUM.replace("load 11 i\n", "load 15 i\nmulc 11 15 15\n")),
        ("another task may replace the list", SUM.replace("load 10 xs", "load 10 shared")),
    ];
    for (why, body) in cases {
        let f = lowered(&looping(&body, STEP));
        for copy in [part(&f, 'F'), part(&f, 'V')].iter().filter(|c| !c.is_empty()) {
            assert_eq!(bounds_checks(copy), bounds_checks(&part(&f, 'L')), "{why}:\n{f}");
        }
    }
}

#[test]
fn a_loop_without_a_plain_counter_runs_checked() {
    let twice = format!("{STEP}{}", STEP.replace('9', "8"));
    let arm = format!("load 30 n\nbrif 30 yes no\nlabel yes\n{STEP}label no\n");
    let cases = [
        ("steps by two", looping(SUM, &STEP.replace("iconst 91 1", "iconst 91 2"))),
        ("steps down", looping(SUM, &STEP.replace("iconst 91 1", "iconst 91 -1"))),
        ("steps twice", looping(SUM, &twice)),
        ("steps in one arm", looping(SUM, &arm)),
        ("sets the counter as well", looping(&format!("{SUM}load 30 n\nstore i 30\n"), STEP)),
        ("never steps", looping(SUM, "")),
        ("moves its bound", looping(&format!("{SUM}load 30 t\nstore n 30\n"), STEP)),
        ("counts in a global", looping(SUM, STEP).replace(" i\n", " shared\n").replace("store i ", "store shared ")),
        ("tests against a global", looping(SUM, STEP).replace("load 3 n", "load 3 shared")),
        ("calls a closure", looping(&format!("{SUM}load 30 n\ncallc 31 30 int 0\n"), STEP)),
        ("grows a list", looping(&format!("{SUM}load 30 xs\ncall 31 pith_list_push_value void 2 30 30\n"), STEP)),
        ("has a value used after it", looping(SUM, STEP).replace("load 98 t\nret 98", "ret 2")),
        ("has a second way in", looping(SUM, STEP).replace("label top", "load 40 n\nbrif 40 body top\nlabel top")),
    ];
    for (why, ir) in cases {
        let f = lowered(&ir);
        assert_eq!(part(&f, 'O') + &part(&f, 'F') + &part(&f, 'V'), "", "{why}:\n{f}");
        assert!(polls(&f), "{why}:\n{f}");
    }
}

#[test]
fn only_a_short_loop_gets_another_copy() {
    for (lines, copied) in [(MAX_BATCHED_LINES - 40, true), (MAX_BATCHED_LINES, false)] {
        let f = lowered(&looping(&format!("{SUM}{}", "load 30 n\n".repeat(lines)), STEP));
        assert_eq!(f.contains("\"F.top\":"), copied, "{f}");
        assert!(f.contains("\"O.top\":") && polls(&f), "{f}");
    }
}

#[test]
fn a_loop_polls_after_each_pass_that_called_something() {
    let call = "load 31 xs\ncallc 32 31 int 0\n";
    let rarely = format!("load 30 t\nbrif 30 rare on\nlabel rare\n{call}jmp on\nlabel on\n");
    let f = lowered(&looping(&rarely, STEP));
    let block = |label: &str| f.split(&format!("\"L.{label}\":\n")).nth(1).and_then(|b| b.split("\n\"").next()).unwrap_or("").to_string();
    assert!(block("top").contains("store i1 false, ptr %\"c.top\""), "{f}");
    assert!(block("rare").contains("store i1 true, ptr %\"c.top\""), "{f}");
    assert!(block("on").contains("load i1, ptr %\"c.top\"") && block("on").contains("@pith.safepoint_if("), "{f}");
    assert_eq!(part(&f, 'T') + &part(&f, 'F'), "", "{f}");
    assert!(polls(&f), "{f}");
    // with a call on every way, each pass polls as it always did
    let f = lowered(&looping(call, STEP));
    assert!(!f.contains("\"O.top\":") && polls(&f), "{f}");
}

#[test]
fn a_string_that_a_loop_only_reads_is_looked_at_once() {
    let read = "load 10 xs\nload 11 i\ncall 12 byte_at int 2 10 11\nstore t 12\nload 20 xs\ncall 21 string_len int 1 20\nload 31 ys\ncallc 32 31 int 0\n";
    let f = lowered(&looping(read, STEP));
    assert_eq!(f.matches("@pith.str_view(").count(), 1, "{f}");
    assert!(part(&f, 'L').contains("@pith.str_byte({ptr, i64} %") && part(&f, 'L').contains("load {ptr, i64}, ptr %\"w.xs\""), "{f}");
    // one that the loop sets is looked at in each pass, and one set before the
    // loop once more there
    let f = lowered(&looping(&format!("{read}load 40 ys\nstore xs 40\n"), STEP));
    assert!(!f.contains("%\"w.xs\"") && part(&f, 'L').contains("@pith.str_view("), "{f}");
    let f = lowered(&looping(read, STEP).replace("store i 1\n", "store i 1\nload 40 ys\nstore xs 40\n"));
    let (_, set) = f.split_once("ptr %\"x.xs\", align 8\n  %v").expect("a store");
    assert!(set.contains("ptr %\"w.xs\"") && f.matches("@pith.str_view(").count() == 2, "{f}");
}

#[test]
fn only_the_inner_of_two_loops_is_batched() {
    let inner = format!("iconst 40 0\nstore j 40\nlabel in\nload 41 j\nload 42 n\nlt 43 41 42\nbrif 43 inner outer\nlabel inner\n{}jmp in\nlabel outer\n",
        STEP.replace('9', "7").replace(" i", " j"));
    let f = lowered(&looping(&inner, STEP));
    assert!(f.contains("\"O.in\":") && !f.contains("\"O.top\":"), "{f}");
    assert!(polls(&f), "{f}");
}

#[test]
fn every_loop_polls_unless_the_build_asks_for_none() {
    let early = "load 30 t\nbrif 30 done on\nlabel on\n";
    for body in ["", SUM, PUT, early] {
        let ir = looping(body, STEP);
        let f = lowered(&ir);
        assert!(f.contains("\"O.top\":") && polls(&f), "{f}");
        let never = definition(&emitted(&ir, CompileOptions { green_preempt: false, ..OPTIONS }), "f");
        assert!(!never.contains("@pith.safepoint("), "{never}");
    }
}

#[test]
fn arithmetic_goes_unchecked_only_when_the_whole_batch_fits() {
    let f = lowered(&looping("load 30 i\niconst 31 3\nmulc 32 30 31\nload 33 t\naddc 34 32 33\nstore t 34\n", STEP));
    assert_eq!((overflow_checks(&part(&f, 'F')), overflow_checks(&part(&f, 'L'))), (0, 2), "{f}");
    assert_eq!(ways_into(&f, 'F'), "T", "{f}");
    let test = part(&f, 'T');
    // the sizes saturate, so a product too large for the test can't pass it
    assert!(test.contains("@llvm.umul.with.overflow.i64(") && test.contains("@llvm.uadd.sat.i64("), "{f}");
    assert!(test.contains("select i1 ") && test.contains(", i64 -1, i64 "), "{f}");

    // what a list holds is unknown until it is read
    let sum = lowered(&looping(SUM, STEP));
    assert_eq!(overflow_checks(&part(&sum, 'F')), 1, "{sum}");
    // and a value that grows by itself has no bound
    let doubles = lowered(&looping("load 30 t\naddc 31 30 30\nstore t 31\n", STEP));
    assert_eq!(overflow_checks(&part(&doubles, 'F')), 1, "{doubles}");
}

#[test]
fn a_scan_covers_only_elements_the_loop_has_not_written() {
    let scale = |read: &str, write: &str| {
        let body = format!(
            "load 10 {read}\nload 11 i\ncall 12 pith_list_get_value_strict int 2 10 11\niconst 13 3\nmulc 14 12 13\n\
             load 15 {write}\nload 16 i\ncall 17 pith_list_set_scalar_strict void 3 15 16 14\n"
        );
        looping(&body, STEP)
    };
    let f = lowered(&scale("xs", "ys"));
    assert_eq!(overflow_checks(&part(&f, 'V')) + bounds_checks(&part(&f, 'V')), 0, "{f}");
    assert_eq!((ways_into(&f, 'V').as_str(), ways_into(&f, 'R').as_str()), ("R", "S"), "{f}");
    assert!(part(&f, 'R').contains("@pith.largest("), "{f}");
    // two names for one list would let a store change what the scan read
    let test = part(&f, 'S');
    let differ = test.lines().find(|l| l.contains("icmp ne ptr")).expect("compares the lists");
    let differ = differ.trim().split(' ').next().unwrap();
    assert!(test.lines().any(|l| l.contains("and i1 ") && l.ends_with(&format!(", {differ}"))), "{f}");
    // what the scan promises must not become undefined behaviour
    assert!(!part(&f, 'V').contains("mul nsw"), "{f}");

    // a function of the program's own called `max` could store to either list
    let own = scale("xs", "ys").replace(STEP, &format!("call 40 max int 2 16 14\n{STEP}"));
    let own = own
        + "func max 2 int\nparam a word\nparam b word\nload 1 a\nload 2 b\nbrif 1 store done\nlabel store\n\
           call 3 pith_list_set_scalar_strict void 3 1 2 2\njmp done\nlabel done\nret 2\nendfunc\n";
    assert_eq!(part(&lowered(&own), 'V'), "", "{own}");

    let behind = scale("xs", "xs").replace("load 11 i\n", "load 18 i\niconst 19 1\nsubc 11 18 19\n");
    let f = lowered(&behind);
    assert_eq!(part(&f, 'V'), "", "each pass reads what the one before it wrote:\n{f}");
}

#[test]
fn arithmetic_and_division_keep_their_checks() {
    let f = lowered(&program(
        "load 30 n\nload 31 t\naddc 32 30 31\nsubc 33 32 31\nmulc 34 33 30\ndiv 35 34 30\nmod 36 35 30\nstore t 36\n",
    ));
    for check in ["@llvm.sadd.with.overflow", "@llvm.ssub.with.overflow", "@llvm.smul.with.overflow", "@pith.div(", "@pith.mod("] {
        assert_eq!(f.matches(check).count(), 1, "{check}:\n{f}");
    }
    assert_eq!(f.matches(TRAP).count(), 3, "{f}");
}

#[test]
fn only_a_struct_that_is_filled_at_once_skips_the_zeroing() {
    let make = |stores: &str| lowered(&program(&format!("load 30 n\niconst 31 2\ncall 32 pith_struct_alloc int 1 31\n{stores}")));
    let full = make("sstore 32 0 30\nsstore 32 1 30\n");
    assert!(full.contains("@pith_struct_alloc_unset(i64 2)"), "{full}");
    let cases = [
        ("a field is missing", "sstore 32 0 30\n"),
        ("only the last field is set", "sstore 32 1 30\n"),
        ("a field is set twice", "sstore 32 0 30\nsstore 32 0 30\n"),
        ("something runs in between", "sstore 32 0 30\ncall 33 pith_list_len int 1 31\nsstore 32 1 30\n"),
        ("one store is to another struct", "sstore 32 0 30\nsstore 30 1 30\n"),
        ("nothing is set", ""),
    ];
    for (why, stores) in cases {
        let f = make(stores);
        assert!(!f.contains("alloc_unset") && f.contains("@pith_struct_alloc("), "{why}:\n{f}");
    }
}

#[test]
fn a_variant_without_fields_is_looked_up_inline() {
    let f = lowered(&program("iconst 30 1\ncall 31 pith_unit_variant struct:E 1 30\nstore t 31\n"));
    assert!(f.contains("call i64 @pith.unit_variant(i64 1)"), "{f}");
}

#[test]
fn only_a_function_that_leaves_headers_alone_is_marked() {
    let functions = [
        ("reads", "load 1 a\nload 2 b\ncall 3 pith_list_get_value_strict int 2 1 2\nret 3\n", KEEPS_HEADERS),
        ("calls_reads", "load 1 a\ncall 2 reads int 2 1 1\nret 2\n", KEEPS_HEADERS),
        ("drops_text", "load 1 a\ncall 2 pith_cstring_release void 1 1\nret 1\n", KEEPS_LISTS),
        ("grows", "load 1 a\ncall 2 pith_list_push_value void 2 1 1\nret 1\n", ""),
        ("calls_grows", "load 1 a\ncall 2 grows int 2 1 1\nret 2\n", ""),
        ("replaces", "load 1 a\nload 2 b\ncall 3 pith_list_set_value_owned_strict void 3 1 2 2\nret 1\n", ""),
        ("drops_struct", "load 1 a\ncall 2 pith_struct_release void 1 1\nret 1\n", ""),
        ("runs_pointer", "load 1 a\ncalli 2 1 int 0\nret 2\n", ""),
        ("runs_parameter", "load 1 b\ncall 2 a int 1 1\nret 2\n", ""),
    ];
    let mut ir = String::new();
    let mut calls = String::new();
    for (i, (name, body, _)) in functions.iter().enumerate() {
        // long enough that none is taken for a plain name for what it calls
        ir += &format!("func {name} 2 int\nparam a word\nparam b word\niconst 9 0\nstore t 9\n{body}endfunc\n");
        calls += &format!("call {} {name} int 2 0 0\n", i + 10);
    }
    let text = emitted(&format!("{ir}func main 0 int\niconst 0 0\n{calls}ret 0\nendfunc\n"), OPTIONS);
    for (name, _, mark) in functions {
        let main = text.split("\ndefine ").last().expect("main");
        let call = main.lines().find(|l| l.contains(&format!("@\"p.{name}\"("))).unwrap_or_else(|| panic!("{name} is not called:\n{main}"));
        assert_eq!(call.split_once(')').expect("arguments").1, mark, "{name}: {call}");
    }
}

#[test]
fn functions_carry_what_the_runtime_relies_on() {
    let text = emitted(&looping(SUM, STEP), OPTIONS);
    let attributes = text.lines().find(|l| l.starts_with("attributes #0")).expect("attributes");
    // a null handle is an ordinary value, the stack has to be walkable, a deep
    // recursion has to reach the guard page
    for needed in ["null_pointer_is_valid", "\"frame-pointer\"=\"all\"", "\"probe-stack\"=\"inline-asm\"", "\"disable-tail-calls\"=\"true\""] {
        assert!(attributes.contains(needed), "{needed}: {attributes}");
    }
    let defined: Vec<&str> = text.lines().filter(|l| l.starts_with("define ") && (l.contains("@\"p.") || l.contains("@main("))).collect();
    assert_eq!(defined.len(), 2);
    assert!(defined.iter().all(|l| l.contains(" #0 ")), "{defined:?}");
}

#[test]
fn the_prelude_has_every_constant_filled_in() {
    let text = prelude();
    let left = text.split('{').skip(1).filter_map(|p| p.split_once('}')).map(|(name, _)| name);
    let left: Vec<&str> = left.filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')).collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn a_literal_has_a_header_that_is_never_counted() {
    let ir = "string 1 \"a\\n\"\nfunc main 0 int\nstrref 1 1\ncall 2 pith_cstring_release void 1 1\niconst 3 0\nret 3\nendfunc\n";
    let text = emitted(ir, OPTIONS);
    let expected = format!("constant {{ i32, i32, i64, [3 x i8] }} {{ i32 {CSTRING_STATIC_MAGIC}, i32 0, i64 2, [3 x i8] c\"a\\0A\\00\" }}, align {CSTRING_ALIGN}");
    assert!(text.contains(&expected), "{expected}");
}

#[test]
fn a_quarantine_build_asks_the_runtime_about_every_object() {
    let ir = looping(&format!("{SUM}load 30 ys\nfield 31 30 0\n"), STEP);
    let f = definition(&emitted(&ir, CompileOptions { quarantine: true, ..OPTIONS }), "f");
    assert!(f.contains("@pith.quarantine(") && f.contains("@pith_list_get_value_strict("), "{f}");
    assert_eq!(part(&f, 'F') + &part(&f, 'O'), "", "{f}");
    assert!(!f.contains("@pith.list_"), "{f}");
}

#[test]
fn builds_it_cannot_make_are_refused() {
    let ir = looping("", STEP);
    let refused = |options| emit_with(&ir, 1, options).is_err();
    assert!(refused(CompileOptions { sanitize_hooks: Some(("__tsan_read8", "__tsan_write8")), ..OPTIONS }));
    let checked = emitted(&ir, CompileOptions { sanitize_hooks: Some(("__asan_load8", "__asan_store8")), ..OPTIONS });
    assert!(checked.contains("attributes #0 = { sanitize_address"));
    // a name or an instruction it does not know is an error, not a guess
    assert!(emit_with(&ir.replace("load 3 n", "load 3 nowhere"), 1, OPTIONS).is_err());
    assert!(emit_with(&ir.replace("lt 4 2 3", "compare 4 2 3"), 1, OPTIONS).is_err());
    assert!(emit_with(&ir.replace("lt 4 2 3", "strref 9 nowhere\nlt 4 2 3"), 1, OPTIONS).is_err());
    // so is a plain call to a function that returns a pair
    let pair = ir.replace("lt 4 2 3", "call 9 pair int 0\nlt 4 2 3") + "func pair 0 result_reg\niconst 1 5\nret 1\nendfunc\n";
    assert!(emit_with(&pair, 1, OPTIONS).is_err_and(|e| e.to_string().contains("must be an rcall")));
}

#[test]
fn a_split_program_defines_each_function_and_literal_once() {
    let mut ir = String::from("string 1 \"text\"\nglobal shared 0\n");
    for i in 0..6 {
        let next = if i == 5 { "strref 2 1\ncall 3 pith_cstring_release void 1 2\n".into() } else { format!("call 2 f{} int 1 1\n", i + 1) };
        ir += &format!("func f{i} 1 int\nparam a word\nload 1 a\nstore shared 1\n{next}ret 1\nendfunc\n");
    }
    ir += "func main 0 int\niconst 1 0\ncall 2 f0 int 1 1\nret 2\nendfunc\n";
    let module = emit_with(&ir, 3, OPTIONS).expect("emit");
    assert!(module.shards.len() > 1);
    let lines = || module.shards.iter().flat_map(|s| s.text.lines());
    for name in ["@\"p.f0\"(", "@\"p.f3\"(", "@\"p.f5\"(", "@main("] {
        // a copy made for inlining is marked, and leaves no code behind
        let own = lines().filter(|l| l.starts_with("define ") && l.contains(name) && !l.contains("available_externally"));
        assert_eq!(own.count(), 1, "{name}");
    }
    for name in ["@\"s.1\" = ", "@\"g.shared\" = "] {
        assert_eq!(lines().filter(|l| l.starts_with(name) && !l.contains("external")).count(), 1, "{name}");
    }
    assert!(!lines().any(|l| l.contains("{OWN}") || l.contains("{LINKAGE}")));
}

#[test]
fn every_call_says_which_line_it_is_on() {
    let body = "loc 4\nload 10 xs\ncall 11 pith_list_len int 1 10\nloc 5\niconst 12 1\naddc 13 11 12\nstore t 13\n";
    let ir = "file 7 \"dir/app.pith\"\nfunc_meta f 7 3 \"Shape.f\"\n".to_string() + &program(body);
    let module = emit_with(&ir, 1, OPTIONS).expect("emit");
    let (text, sources) = (&module.shards[0].text, &module.sources);
    let f = definition(text, "f");
    assert!(f.lines().filter(|l| l.contains("call ")).all(|l| l.contains(", !dbg !")), "{f}");
    // the line of the first line of `f` that has `code`, by way of its metadata
    let line = |code: &str| {
        let call = f.lines().find(|l| l.contains(code)).expect(code);
        let place = format!("!{} = !DILocation(line: ", call.rsplit_once("!dbg !").expect("place").1);
        let at = text.lines().find_map(|l| l.strip_prefix(&place)).expect(&place);
        at.split_once(',').expect("line").0.to_string()
    };
    assert_eq!((line("@pith.list_len"), line("sadd.with.overflow")), ("4".into(), "5".into()));
    assert_eq!(line("asm sideeffect"), "5");
    assert_eq!(sources.files, ["dir/app.pith"]);
    let known: Vec<(&str, u32)> = sources.functions.iter().map(|f| (f.name.as_str(), f.defined)).collect();
    assert_eq!(known, [("Shape.f", pack_loc(1, 3)), ("main", 0)]);
}

#[test]
fn a_call_that_became_its_runtime_call_keeps_both_lines() {
    let item = "func item 2 int\nparam xs word\nparam i word\nloc 4\nload 1 xs\nload 2 i\ncall 3 pith_list_get_value_strict int 2 1 2\nret 3\nendfunc\n";
    let ir = item.to_string() + &program("loc 8\nload 10 xs\niconst 11 1\ncall 12 item int 2 10 11\nstore t 12\ncall 13 pith_list_len int 1 10\n");
    let module = emit_with(&ir, 1, OPTIONS).expect("emit");
    let text = &module.shards[0].text;
    let f = definition(text, "f");
    let place = |code: &str| {
        let call = f.lines().find(|l| l.contains(code)).expect(code);
        let number = call.rsplit_once("!dbg ").expect("place").1;
        let at = text.lines().find_map(|l| l.strip_prefix(&format!("{number} = !DILocation(")));
        (number.to_string(), at.expect(number).to_string())
    };
    let (caller, own) = place("@pith.list_len");
    assert!(own.starts_with("line: 8, ") && !own.contains("inlinedAt"), "{own}");
    let (_, read) = place("@pith.list_get_strict");
    assert!(read.starts_with("line: 4, ") && read.ends_with(&format!("inlinedAt: {caller})")), "{read}");
}

#[test]
fn trace_tables_take_the_place_of_debug_info() {
    let mut sources = Sources::default();
    sources.files.push("app.pith".into());
    for (name, line) in [("leaf", 1), ("mid", 10), ("main", 20), ("", 0)] {
        sources.functions.push(traces::Function { name: name.into(), defined: pack_loc(1, line) });
    }
    let assembly = "\
\t.file\t\"a.ll\"
main:
.Lfunc_begin0:
\t.file\t1 \"2\"
\t.loc\t1 20 0                          # 2:20:0
\t.cfi_startproc
\tpushq\t%rbp
\t.loc\t2 5 0 prologue_end              # 0:5 @[ 1:12 @[ 2:22 ] ]
\tmovl\t$1, %edi
\tcallq\tone
\tcallq\ttwo
\t.loc\t2 0 0                           # 0:0 @[ 3:0 @[ 2:23 ] ]
\tud2
\tretq
.Lfunc_end0:
\t.section\t.debug_line,\"\",@progbits
\t.long\t99
\t.section\t\".note.GNU-stack\",\"\",@progbits
";
    let text = sources.tables(assembly, 0, 2);
    let (code, tables) = text.split_once("\t.section\t.data.rel.ro").expect("tables");
    let expected = "\
\t.file\t\"a.ll\"
main:
.Lfunc_begin0:
\tpushq\t%rbp
\tmovl\t$1, %edi
.Lpith_at0:
\tcallq\tone
\tcallq\ttwo
.Lpith_at1:
\tud2
\tretq
.Lfunc_end0:
\t.section\t\".note.GNU-stack\",\"\",@progbits
";
    assert_eq!(code, expected);
    let long = |of: &str| -> Vec<String> {
        let part = tables.split_once(&format!("{of}:\n")).expect(of).1;
        part.lines().take_while(|l| l.starts_with("\t.long")).map(|l| l[7..].to_string()).collect()
    };
    assert_eq!(long(".Lpith_lines"), [".Lpith_at0-.Lfunc_begin0,3", ".Lpith_at1-.Lfunc_begin0,6"]);
    // names are slices of "mainmidleaf...": main, mid in main, leaf in mid, then
    // main again, a thunk with no name, and leaf at an unknown line
    let place = |name: &str, line, caller| format!("{name},{},{caller}", pack_loc(1, line));
    let wanted =
        [place("0,4", 22, 0), place("4,3", 12, 1), place("7,4", 5, 2), place("0,4", 23, 0), place("0,0", 0, 4), place("7,4", 1, 5)];
    assert_eq!(long(".Lpith_places"), wanted);
    // the first of two modules names the second one's tables
    assert!(tables.contains("\"pith.traces.0\":\n") && tables.contains(",\"pith.traces.1\"\n"), "{tables}");
}

#[test]
fn trace_tables_for_a_mac_use_its_object_format() {
    let mut sources = Sources::default();
    sources.files.push("app.pith".into());
    sources.functions.push(traces::Function { name: "main".into(), defined: pack_loc(1, 1) });
    let code = "\
\t.build_version macos, 13, 0
\t.section\t__TEXT,__text,regular,pure_instructions
_main:                                  ; @main
Lfunc_begin0:
";
    let assembly = format!(
        "{code}\t.loc\t1 7 0 prologue_end              ; 0:7\n\tbl\t_one\nLfunc_end0:\n\
         \t.section\t__DWARF,__debug_line,regular,debug\n\t.long\t99\n"
    );
    let line = pack_loc(1, 7);
    let expected = format!(
        "{code}Lpith_at0:\n\tbl\t_one\nLfunc_end0:\n\
         \t.section\t__DATA,__const\n\t.p2align\t3\nLpith_symbols:\n\
         \t.quad\tLfunc_begin0\n\t.long\tLfunc_end0-Lfunc_begin0,0,4,{},0,1\n\
         \t.globl\t\"_pith.traces.0\"\n\t.private_extern\t\"_pith.traces.0\"\n\"_pith.traces.0\":\n\
         \t.quad\tLpith_symbols,1,Lpith_lines,1,Lpith_files,1\n\
         \t.quad\tLpith_strings,12,Lpith_places,1,0\n\
         \t.section\t__TEXT,__const\n\t.p2align\t2\nLpith_lines:\n\t.long\tLpith_at0-Lfunc_begin0,1\n\
         Lpith_places:\n\t.long\t0,4,{line},0\nLpith_files:\n\t.long\t4,8\nLpith_strings:\n\
         \t.byte\t109,97,105,110,97,112,112,46,112,105,116,104\n",
        pack_loc(1, 1)
    );
    assert_eq!(sources.tables(&assembly, 0, 1), expected);
}
