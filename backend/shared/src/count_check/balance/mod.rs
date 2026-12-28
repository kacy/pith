//! Per-function reference-count balance analysis driver and fixed-point solver.
//!
//! Split into:
//! - `mod.rs`: `FuncCheck`, problem classification, fixed-point worklist (`run`)
//! - `canon.rs`: canonical block-boundary encoding (`canon`, `from_canon`, `join_at`)
//! - `transfer.rs`: per-instruction abstract transfer (`step`, `take`, `call`, `rcall`, `ret`)

mod canon;
mod transfer;

use super::cfg::{live_after, split_blocks};
use super::domain::{Canon, SlotClass, State, TagTest, Val};
use super::ir::{Func, ParsedIr};
use super::{is_counted, CountReport, PLAIN_OPS, RELEASES, RETAINS};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Classification of balance findings so over-releases are reported even when
/// a downstream join goes undecided (replacing brittle substring matching).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ProblemKind {
    OverRelease,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Problem {
    pub(super) kind: ProblemKind,
    pub(super) message: String,
}

const NOT_DEFINED: &str = "a call of a function that nothing defines";

/// Check every function in the IR text and report what was found.
pub fn check_counts(lines: &[&str]) -> CountReport {
    let parsed = ParsedIr::parse(lines);
    check_counts_parsed(&parsed)
}

pub(super) fn check_counts_parsed(parsed: &ParsedIr<'_>) -> CountReport {
    let funcs = &parsed.funcs;
    let mut report = CountReport::default();
    for f in funcs {
        if !f.marked {
            report.unmarked += 1;
            continue;
        }
        let mut checker = FuncCheck::new(f, parsed);
        let outcome = checker.run();
        // It can't be linked, so nothing in the program calls it. The version of a
        // generic method that no type was put into is like this.
        if outcome.as_ref().is_err_and(|reason| reason == NOT_DEFINED) {
            continue;
        }
        // A count given up that the path never held is a finding even when a
        // later join leaves the rest of the function unsettled: the doubled
        // release is what made the paths disagree.
        let over: Vec<String> = checker
            .problems
            .iter()
            .filter(|p| p.kind == ProblemKind::OverRelease)
            .map(|p| p.message.clone())
            .collect();
        match outcome {
            Err(_) if !over.is_empty() => {
                report.failed += 1;
                for p in over {
                    report.problems.push(format!("{}: {}", f.name, p));
                }
            }
            Err(reason) => {
                report.undecided += 1;
                if !checker.join_detail.is_empty() {
                    report
                        .join_details
                        .push(format!("{}: {}", f.name, checker.join_detail));
                }
                report
                    .undecided_names
                    .push(format!("{}: {}, at `{}`", f.name, reason, checker.current));
                *report.undecided_reasons.entry(reason).or_insert(0) += 1;
            }
            Ok(()) if checker.problems.is_empty() => {
                report.passed += 1;
                report.balanced_names.push(f.name.to_string());
            }
            Ok(()) => {
                report.failed += 1;
                for p in checker.problems {
                    report.problems.push(format!("{}: {}", f.name, p.message));
                }
            }
        }
    }
    report
}

pub(super) struct FuncCheck<'a, 'f> {
    pub(super) f: &'f Func<'a>,
    pub(super) globals: &'f HashMap<&'a str, &'a str>,
    pub(super) user_funcs: &'f HashSet<&'a str>,
    pub(super) constant_funcs: &'f HashSet<&'a str>,
    pub(super) scalar_temps: HashSet<&'a str>,
    /// The integer constant each `iconst` register holds (for TLS slot IDs and capture tags).
    pub(super) consts: HashMap<&'a str, &'a str>,
    /// Objects an `rcall` made for a plain ok payload: hold a count only on the error side.
    pub(super) plain_ok_payloads: HashSet<String>,
    pub(super) problems: Vec<Problem>,
    /// The instruction that made each object, for diagnostic messages.
    pub(super) origins: HashMap<String, String>,
    pub(super) current: String,
    pub(super) current_dst: String,
    /// Field reads so far, to order them.
    pub(super) reads: usize,
    /// What disagreed at the join that left the function undecided.
    pub(super) join_detail: String,
    /// Registers a retain or a plain release names (generic `T` values the emitter counts).
    pub(super) counted_regs: HashSet<&'a str>,
    /// The slots this function stores to (legacy closure-slot call disambiguation).
    pub(super) stored_slots: HashSet<&'a str>,
}

/// Forget the temps that nothing reads again, so that a join doesn't take one for
/// the owner of a count. A temp that is the only slot with an object stays,
/// because the object's count would have no name without it.
fn forget_dead_temps(st: &mut State, is_dead: impl Fn(&str) -> bool) {
    let held: HashSet<String> = st
        .slots
        .iter()
        .filter(|(slot, _)| !is_dead(slot))
        .filter_map(|(_, v)| if let Val::Obj(o) = v { Some(o.clone()) } else { None })
        .collect();
    st.slots.retain(|slot, v| {
        !is_dead(slot) || matches!(v, Val::Obj(o) if !held.contains(o))
    });
}

impl<'a, 'f> FuncCheck<'a, 'f> {
    fn new(f: &'f Func<'a>, parsed: &'f ParsedIr<'a>) -> Self {
        let mut c = FuncCheck {
            f,
            globals: &parsed.globals,
            user_funcs: &parsed.user_funcs,
            constant_funcs: &parsed.constant_funcs,
            scalar_temps: HashSet::new(),
            consts: HashMap::new(),
            plain_ok_payloads: HashSet::new(),
            problems: Vec::new(),
            origins: HashMap::new(),
            current: String::new(),
            current_dst: String::new(),
            reads: 0,
            join_detail: String::new(),
            counted_regs: HashSet::new(),
            stored_slots: HashSet::new(),
        };
        c.scalar_temps = c.infer_scalar_temps();
        for ins in &f.body {
            if ins[0] == "call"
                && ins.len() >= 6
                && (RETAINS.contains(&ins[2]) || RELEASES.contains(&ins[2]))
            {
                c.counted_regs.insert(ins[5]);
            } else if ins[0] == "store" && ins.len() >= 3 {
                c.stored_slots.insert(ins[1]);
            }
        }
        // Also track values stored into an unmarked slot later loaded into a counted register.
        let counted_slots: HashSet<&str> = f
            .body
            .iter()
            .filter(|ins| {
                ins[0] == "load"
                    && ins.len() >= 3
                    && c.counted_regs.contains(ins[1])
                    && f.kinds.get(ins[2]).map_or(true, |k| *k == "unknown")
            })
            .map(|ins| ins[2])
            .collect();
        for ins in &f.body {
            if ins[0] == "store" && ins.len() >= 3 && counted_slots.contains(ins[1]) {
                c.counted_regs.insert(ins[2]);
            }
        }
        c.consts = f
            .body
            .iter()
            .filter(|ins| ins[0] == "iconst" && ins.len() >= 3)
            .map(|ins| (ins[1], ins[2]))
            .collect();
        c
    }

    pub(super) fn push_problem(&mut self, kind: ProblemKind, message: String) {
        self.problems.push(Problem { kind, message });
    }

    pub(super) fn kind_of(&self, name: &str) -> Option<&'a str> {
        self.globals
            .get(name)
            .copied()
            .or_else(|| self.f.kinds.get(name).copied())
    }

    /// An unmarked slot whose every store is a plain value is a scalar the
    /// emitter made for itself, such as a short-circuit flag.
    fn infer_scalar_temps(&self) -> HashSet<&'a str> {
        let mut plain_regs: HashSet<&str> = HashSet::new();
        let mut loads: Vec<(&str, &str)> = Vec::new();
        let mut stores: HashMap<&str, Vec<&str>> = HashMap::new();
        for ins in &self.f.body {
            let op = ins[0];
            if PLAIN_OPS.contains(&op) && op != "strref" && ins.len() > 1 {
                plain_regs.insert(ins[1]);
            } else if matches!(op, "call" | "callc" | "calli") && ins.len() > 3 {
                if !is_counted(ins[3]) && ins[3] != "unknown" {
                    plain_regs.insert(ins[1]);
                }
            } else if op == "field" && ins.len() > 4 {
                if !is_counted(ins[4]) && ins[4] != "unknown" {
                    plain_regs.insert(ins[1]);
                }
            } else if op == "load" && ins.len() > 2 {
                match self.kind_of(ins[2]) {
                    Some(k) if !is_counted(k) && k != "unknown" => {
                        plain_regs.insert(ins[1]);
                    }
                    None => loads.push((ins[1], ins[2])),
                    _ => {}
                }
            } else if op == "store" && ins.len() > 2 {
                stores.entry(ins[1]).or_default().push(ins[2]);
            }
        }
        let mut scalars: HashSet<&str> = HashSet::new();
        loop {
            for (reg, slot) in &loads {
                if scalars.contains(slot) {
                    plain_regs.insert(reg);
                }
            }
            let now: HashSet<&str> = stores
                .iter()
                .filter(|(slot, regs)| {
                    self.kind_of(slot).is_none() && regs.iter().all(|r| plain_regs.contains(r))
                })
                .map(|(slot, _)| *slot)
                .collect();
            if now == scalars {
                return scalars;
            }
            scalars = now;
        }
    }

    pub(super) fn class_of(&self, name: &str) -> SlotClass {
        if self.globals.contains_key(name) {
            return if is_counted(self.globals[name]) {
                SlotClass::Holder
            } else {
                SlotClass::Scalar
            };
        }
        if self.f.owns.contains(name) {
            return SlotClass::Holder;
        }
        match self.f.kinds.get(name) {
            Some(k) if is_counted(k) => SlotClass::View,
            Some(k) if *k != "unknown" => SlotClass::Scalar,
            Some(_) => SlotClass::Carrier,
            None if self.scalar_temps.contains(name) => SlotClass::Scalar,
            None => SlotClass::Carrier,
        }
    }

    /// The object the current instruction makes, named by its destination register.
    pub(super) fn new_obj(&mut self, st: &mut State, count: i64) -> String {
        let o = format!("r{}", self.current_dst);
        let slot_held = st.slots.values().any(|v| *v == Val::Obj(o.clone()));
        if !slot_held {
            if st.counts.get(&o).copied().unwrap_or(0) > 0 {
                let from = self.origins.get(&o).cloned().unwrap_or_default();
                self.push_problem(
                    ProblemKind::Other,
                    format!("a count is still held when `{from}` runs again (leak)"),
                );
            }
            if st.stack_shells.contains(&o) && st.counts.get(&o).copied().unwrap_or(0) == 0 {
                let prefix = format!("{o}:");
                let leaked: Vec<String> = st
                    .owned_fields
                    .iter()
                    .filter(|f| f.starts_with(&prefix))
                    .cloned()
                    .collect();
                for field in leaked {
                    let from = self.origins.get(&o).cloned().unwrap_or_else(|| o.clone());
                    self.push_problem(
                        ProblemKind::Other,
                        format!(
                            "stack shell `{o}` still holds owned field `{field}` when `{from}` runs again (leak)"
                        ),
                    );
                }
            }
            let prefix = format!("{o}:");
            st.stack_shells.remove(&o);
            st.shells.remove(&o);
            st.result_shells.remove(&o);
            st.stack_closures.remove(&o);
            st.owned_fields.retain(|f| !f.starts_with(&prefix));
            st.borrowed_shell_fields.retain(|f| !f.starts_with(&prefix));
        }
        st.counts.insert(o.clone(), count);
        st.maybe_null.remove(&o);
        self.origins.insert(o.clone(), self.current.clone());
        o
    }

    fn run(&mut self) -> Result<(), String> {
        if !self.f.mixed.is_empty() {
            return Err("a local whose kind changes by path".into());
        }
        let (blocks, succ, order) = split_blocks(&self.f.body);
        let temps: HashSet<&str> = self
            .stored_slots
            .iter()
            .filter(|slot| self.class_of(slot) == SlotClass::Carrier)
            .copied()
            .collect();
        let live = live_after(&blocks, &succ, &temps);
        let mut st = State::default();
        for p in &self.f.params {
            match self.class_of(p) {
                SlotClass::Scalar => {}
                SlotClass::Carrier
                    if self.f.body.iter().any(|ins| {
                        ins[0] == "load"
                            && ins.len() >= 3
                            && ins[2] == *p
                            && self.counted_regs.contains(ins[1])
                    }) =>
                {
                    let o = format!("param:{p}");
                    st.counts.insert(o.clone(), 0);
                    st.slots.insert(p.to_string(), Val::Obj(o));
                }
                SlotClass::Carrier => {
                    st.slots.insert(p.to_string(), Val::Unknown);
                }
                _ => {
                    let o = format!("param:{p}");
                    st.counts.insert(o.clone(), 0);
                    st.slots.insert(p.to_string(), Val::Obj(o));
                }
            }
        }
        for ins in &self.f.body {
            if let Some(slot) = self.counted_tls_slot(ins) {
                if !st.slots.contains_key(&slot) {
                    st.counts.insert(slot.clone(), 1);
                    st.maybe_null.insert(slot.clone());
                    st.slots.insert(slot.clone(), Val::Obj(slot.clone()));
                }
            }
        }
        let named: HashSet<&str> = self
            .f
            .body
            .iter()
            .filter(|ins| (ins[0] == "load" || ins[0] == "store") && ins.len() >= 3)
            .map(|ins| if ins[0] == "load" { ins[2] } else { ins[1] })
            .collect();
        for (g, k) in self.globals.iter() {
            if is_counted(k) && named.contains(g) {
                let o = format!("global:{g}");
                st.counts.insert(o.clone(), 1);
                st.maybe_null.insert(o.clone());
                st.slots.insert(g.to_string(), Val::Obj(o));
            }
        }
        let entry = self.canon(&st, "entry");
        let mut seen: HashMap<usize, Canon> = HashMap::new();
        let mut waiting: BTreeMap<usize, Vec<Canon>> = BTreeMap::from([(0, vec![entry])]);
        let mut steps = 0usize;
        // the first block that something waits for comes next, so that most
        // blocks have what all the paths to them say before they run
        while let Some((b, arrivals)) = waiting.pop_first() {
            steps += 1;
            if steps > 200_000 {
                return Err("no fixed point".into());
            }
            let key = self.join_all(seen.get(&b), arrivals, &order[b])?;
            if seen.get(&b) == Some(&key) {
                continue;
            }
            seen.insert(b, key.clone());
            let mut st = self.from_canon(&key);
            let mut ended = false;
            for ins in &blocks[b] {
                if self.step(ins, &mut st)? {
                    ended = true;
                    break;
                }
            }
            if ended {
                continue;
            }
            let is_dead = |slot: &str| temps.contains(slot) && !live[b].contains(slot);
            forget_dead_temps(&mut st, is_dead);
            let last = blocks[b].last().copied().unwrap_or(&[]);
            if last.first() == Some(&"brif") && last.len() >= 4 && succ[b].len() == 2 {
                let cond_take = st.cond_takes.get(last[1]).cloned();
                let mut settle: Option<(String, Option<i64>, Option<i64>)> = None;
                if let Some((obj, set_means_there)) = st.null_tests.get(last[1]).cloned() {
                    settle = Some(if set_means_there {
                        (obj, None, Some(0))
                    } else {
                        (obj, Some(0), None)
                    });
                } else if let Val::Obj(obj) = self.val(&st, last[1]) {
                    settle = Some((obj, None, Some(0)));
                }
                let tag_test = st.tag_tests.get(last[1]).cloned();
                let unique_test = st.unique_tests.get(last[1]).cloned();
                if cond_take.is_some()
                    || settle.is_some()
                    || tag_test.is_some()
                    || unique_test.is_some()
                {
                    for (i, s) in succ[b].iter().enumerate() {
                        let mut side = st.clone();
                        if let Some(ref obj) = cond_take {
                            if i == 1 {
                                *side.counts.entry(obj.clone()).or_insert(0) += 1;
                            }
                        }
                        if let Some((ref obj, when_set, when_clear)) = settle {
                            if let Some(n) = if i == 0 { when_set } else { when_clear } {
                                side.counts.insert(obj.clone(), n);
                                if n == 0 {
                                    for v in side.regs.values_mut() {
                                        if *v == Val::Obj(obj.clone()) {
                                            *v = Val::Null;
                                        }
                                    }
                                    for v in side.slots.values_mut() {
                                        if *v == Val::Obj(obj.clone()) {
                                            *v = Val::Null;
                                        }
                                    }
                                }
                            }
                        }
                        if let Some((ref obj, kind)) = tag_test {
                            match (kind, i) {
                                (TagTest::ResultOk, 0) | (TagTest::ResultNotOk, 1) => {
                                    let dead = format!("{obj}:2");
                                    side.owned_fields.remove(&dead);
                                    side.borrowed_shell_fields.remove(&dead);
                                }
                                (TagTest::ResultOk, 1) | (TagTest::ResultNotOk, 0) => {
                                    let dead = format!("{obj}:1");
                                    side.owned_fields.remove(&dead);
                                    side.borrowed_shell_fields.remove(&dead);
                                }
                                (TagTest::OptSome, 1) | (TagTest::OptNone, 0) => {
                                    let dead = format!("{obj}:1");
                                    side.owned_fields.remove(&dead);
                                    side.borrowed_shell_fields.remove(&dead);
                                }
                                _ => {}
                            }
                        }
                        if let Some(ref obj) = unique_test {
                            if i == 1 {
                                side.shared_shells.insert(obj.clone());
                            }
                        }
                        side.cond_takes.clear();
                        side.null_tests.clear();
                        side.tag_tests.clear();
                        side.strong_count_of.clear();
                        let out = self.canon(&side, &format!("the end of {}", order[b]));
                        waiting.entry(*s).or_default().push(out);
                    }
                    continue;
                }
            }
            let out = self.canon(&st, &format!("the end of {}", order[b]));
            for s in &succ[b] {
                waiting.entry(*s).or_default().push(out.clone());
            }
        }
        self.problems.sort();
        self.problems.dedup();
        Ok(())
    }

    /// What the paths that arrive at a block agree on, with what earlier ones said.
    fn join_all(&mut self, earlier: Option<&Canon>, arrivals: Vec<Canon>, label: &str) -> Result<Canon, String> {
        let mut arrivals = arrivals.into_iter();
        let mut start = earlier.cloned().or_else(|| arrivals.next()).unwrap_or_default();
        for arrival in arrivals {
            start = self.join_at(&start, &arrival, label).map_err(|why| {
                self.join_detail = format!("at {label}: {why}");
                "paths join with different counts".to_string()
            })?;
        }
        Ok(start)
    }
}
