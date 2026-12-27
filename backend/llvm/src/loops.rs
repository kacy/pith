//! The loops whose counter goes up by one until a bound.
//!
//! Such a loop runs in batches: the program polls once per batch, and one test
//! ahead of a batch can stand for the bounds checks of its passes.

use crate::program::Program;
use crate::runtime_info::{length_call, Kind, LIST_STORES};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Longest loop worth another copy, in IR lines.
pub(crate) const MAX_BATCHED_LINES: usize = 256;

/// A loop whose counter goes up by one on every pass, tested against a bound
/// that nothing in the loop changes.
#[derive(Clone)]
pub(crate) struct Counted<'a> {
    pub(crate) iv: &'a str,
    pub(crate) bound: Bound<'a>,
    /// whether the pass where the counter equals the bound runs too
    pub(crate) last: bool,
    /// the line of the test and the label it goes to while the loop lasts
    pub(crate) test: usize,
    pub(crate) stay: &'a str,
    /// where a failed test goes, for a loop that tests before each pass. a
    /// `None` tests after one, and always runs the first.
    pub(crate) exit: Option<&'a str>,
    /// registers that hold the next pass's counter
    pub(crate) steps: Vec<&'a str>,
    /// how far each line finds the counter from where the pass began it
    pub(crate) moved: Vec<Option<i64>>,
    /// whether a pass can leave by another way than the test
    pub(crate) early: bool,
    /// whether a pass can call something, and so has to note that it did
    pub(crate) calls: bool,
    /// whether a batch may run in a copy without checks: a loop that is short,
    /// and calls nothing that could change what the checks are about
    pub(crate) copied: bool,
    /// lines of the loop, header label to the last jump back
    pub(crate) lines: std::ops::Range<usize>,
}

#[derive(Clone, Copy)]
pub(crate) enum Bound<'a> {
    Var(&'a str),
    Const(&'a str),
    /// the length of what a variable holds, by the prelude function that reads
    /// it, plus a constant
    Len(Kind, &'a str, i64),
}

/// The line that writes each register; `None` for one written twice.
pub(crate) type Defs<'a> = HashMap<&'a str, Option<usize>>;

pub(crate) fn definitions<'a>(region: &[Vec<&'a str>]) -> Defs<'a> {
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

/// Where the jumps of a function go.
pub(crate) struct Jumps<'a> {
    /// first and last line that jumps to each label
    pub(crate) from: HashMap<&'a str, (usize, usize)>,
    /// each loop: the header's line and the line of the last jump back
    pub(crate) back: BTreeMap<usize, usize>,
}

impl<'a> Jumps<'a> {
    pub(crate) fn new(toks: &[Vec<&'a str>]) -> Self {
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
pub(crate) fn targets<'t, 'a>(t: &'t [&'a str]) -> &'t [&'a str] {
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
pub(crate) fn follow<'a>(region: &[Vec<&'a str>], defs: &Defs<'a>, iv: &str, from: usize) -> Option<(Vec<Option<i64>>, Vec<&'a str>, bool)> {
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
pub(crate) fn calls_out(t: &[&str], program: &Program<'_>, vars: &HashSet<String>) -> bool {
    match t.first().copied() {
        Some("call") => !program.steady_call(t[2]) || vars.contains(t[2]),
        Some("rcall") => t[3] != "pith_list_get_opt_pair" || !program.is_builtin(t[3], vars),
        Some("calli" | "callc" | "concat" | "concatn" | "appendn" | "salloc" | "closure_ref") => true,
        _ => false,
    }
}

/// Whether a pass can get from the start of a loop back to it without a call
/// or an inner loop on the way.
fn quiet_pass(region: &[Vec<&str>], inner: &[std::ops::Range<usize>], program: &Program<'_>, vars: &HashSet<String>) -> bool {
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
            _ => quiet &= !calls_out(t, program, vars),
        }
    }
    false
}

/// The counted loops that can run a batch of passes unpolled, by header label:
/// the innermost ones, and those with calls. A loop is the run of lines from
/// a label to the last jump back to it.
pub(crate) fn counted_loops<'a>(toks: &[Vec<&'a str>], jumps: &Jumps<'a>, program: &Program<'_>, vars: &HashSet<String>) -> HashMap<&'a str, Counted<'a>> {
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
        let calls = region.iter().any(|t| calls_out(t, program, vars));
        // next to an inner loop a poll costs nothing, unless a pass can go by it
        let inner: Vec<_> = jumps.back.range(start + 1..=end).map(|(&from, &to)| from - start..to - start + 1).collect();
        let worth = if calls { quiet_pass(region, &inner, program, vars) } else { inner.is_empty() };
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
        if let Some(mut c) = counted(region, &defs, program, vars).filter(|c| !bound_moves(c) && !steps_inside(c)) {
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

pub(crate) fn counted<'a>(region: &[Vec<&'a str>], defs: &Defs<'a>, program: &Program<'_>, vars: &HashSet<String>) -> Option<Counted<'a>> {
    let builtin = |name: &str| program.is_builtin(name, vars);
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
