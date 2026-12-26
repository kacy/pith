//! Canonical block-boundary serialization and join handling for `FuncCheck`.

use super::{FuncCheck, ProblemKind};
use crate::count_check::domain::{join, rekey_field, Canon, SlotClass, State, Val};
use std::collections::{BTreeMap, HashMap, HashSet};

impl FuncCheck<'_, '_> {
    pub(super) fn canon(&mut self, st: &State, at: &str) -> Canon {
        let mut holders: BTreeMap<&String, Vec<String>> = BTreeMap::new();
        for (slot, v) in &st.slots {
            if let Val::Obj(o) = v {
                holders.entry(o).or_default().push(slot.clone());
            }
        }
        let referenced: HashSet<&String> = st
            .regs
            .values()
            .filter_map(|v| if let Val::Obj(o) = v { Some(o) } else { None })
            .collect();
        let mut out = Canon::default();
        let mut key_of: HashMap<&str, String> = HashMap::new();
        for (o, n) in &st.counts {
            if let Some(names) = holders.get(o) {
                let maybe_null = st.maybe_null.contains(o);
                let mut owners: Vec<&String> = names
                    .iter()
                    .filter(|s| self.class_of(s) == SlotClass::Holder)
                    .collect();
                let carriers: Vec<&String> = names
                    .iter()
                    .filter(|s| self.class_of(s) == SlotClass::Carrier)
                    .collect();
                if !owners.is_empty()
                    && !carriers.is_empty()
                    && *n == (owners.len() + carriers.len()) as i64
                {
                    owners.extend(carriers);
                }
                if names.len() >= 2 && !owners.is_empty() && *n == owners.len() as i64 {
                    for slot in &owners {
                        out.objs.insert(vec![(*slot).clone()], (1, maybe_null));
                    }
                    for slot in names.iter().filter(|s| !owners.contains(s)) {
                        out.aliases.insert(slot.clone(), owners[0].clone());
                    }
                    key_of.insert(o.as_str(), format!("@{}", owners[0]));
                } else {
                    out.objs.insert(names.clone(), (*n, maybe_null));
                    key_of.insert(o.as_str(), format!("@{}", names.join("|")));
                }
            } else if referenced.contains(o) {
                let key = if o.starts_with('@') && !o.ends_with('~') {
                    format!("{o}~")
                } else {
                    o.clone()
                };
                out.regobjs.insert(key.clone(), *n);
                key_of.insert(o.as_str(), key);
            } else if *n > 0 {
                let from = self.origins.get(o).cloned().unwrap_or_else(|| o.clone());
                self.push_problem(
                    ProblemKind::Other,
                    format!("a count is held by nothing at {at} (leak), from `{from}`"),
                );
            } else if *n < 0 {
                self.push_problem(
                    ProblemKind::OverRelease,
                    format!("a count was given up twice before {at}"),
                );
            }
        }
        for (r, v) in &st.regs {
            match v {
                Val::Obj(o) => {
                    if let Some(k) = key_of.get(o.as_str()) {
                        out.regs.insert(r.clone(), k.clone());
                    }
                }
                Val::Null => {
                    out.regs.insert(r.clone(), "null".into());
                }
                _ => {}
            }
        }
        for (slot, v) in &st.slots {
            match v {
                Val::Null => {
                    out.nulls.insert(slot.clone());
                }
                Val::Unknown => {
                    out.unknowns.insert(slot.clone());
                }
                _ => {}
            }
        }
        for o in &st.none_is_null {
            if let Some(k) = key_of.get(o.as_str()) {
                out.none_is_null.insert(k.clone());
            }
        }
        for (o, (field, seq)) in &st.field_of {
            let Some(k) = key_of
                .get(o.as_str())
                .filter(|k| out.regobjs.contains_key(*k))
            else {
                continue;
            };
            out.reads
                .insert(k.clone(), (rekey_field(&key_of, field), *seq));
        }
        for o in &st.counted_reads {
            if let Some(k) = key_of
                .get(o.as_str())
                .filter(|k| out.regobjs.contains_key(*k))
            {
                out.counted_reads.insert(k.clone());
            }
        }
        for o in &st.shells {
            if let Some(k) = key_of.get(o.as_str()) {
                out.shells.insert(k.clone());
            }
        }
        for o in &st.result_shells {
            if let Some(k) = key_of.get(o.as_str()) {
                out.result_shells.insert(k.clone());
            }
        }
        for o in &st.stack_shells {
            if let Some(k) = key_of.get(o.as_str()) {
                out.stack_shells.insert(k.clone());
            }
        }
        for o in &st.stack_closures {
            if let Some(k) = key_of.get(o.as_str()) {
                out.stack_closures.insert(k.clone());
            }
        }
        for field in &st.owned_fields {
            let (base, off) = field.rsplit_once(':').unwrap_or((field.as_str(), ""));
            if let Some(k) = key_of.get(base) {
                out.owned_fields.insert(format!("{k}:{off}"));
            } else if st.stack_shells.contains(base)
                && st.counts.get(base).copied().unwrap_or(0) == 0
            {
                let from = self
                    .origins
                    .get(base)
                    .cloned()
                    .unwrap_or_else(|| base.to_string());
                self.push_problem(
                    ProblemKind::Other,
                    format!(
                        "stack shell `{base}` is dropped at {at} with unreleased owned field `{field}` (leak), from `{from}`"
                    ),
                );
            }
        }
        for field in &st.borrowed_shell_fields {
            let (base, off) = field.rsplit_once(':').unwrap_or((field.as_str(), ""));
            if let Some(k) = key_of.get(base) {
                out.borrowed_shell_fields.insert(format!("{k}:{off}"));
            }
        }
        for field in &st.emptied {
            out.emptied.insert(rekey_field(&key_of, field));
        }
        out.weak_credits = st.weak_credits.clone();
        for (r, o) in &st.unique_tests {
            if let Some(k) = key_of.get(o.as_str()) {
                out.unique_tests.insert(r.clone(), k.clone());
            }
        }
        for o in &st.shared_shells {
            if let Some(k) = key_of.get(o.as_str()) {
                out.shared_shells.insert(k.clone());
            }
        }
        out
    }

    pub(super) fn from_canon(&mut self, canon: &Canon) -> State {
        let mut st = State::default();
        for (names, (n, maybe_null)) in &canon.objs {
            let o = format!("@{}", names.join("|"));
            st.counts.insert(o.clone(), *n);
            if *maybe_null {
                st.maybe_null.insert(o.clone());
            }
            for s in names {
                st.slots.insert(s.clone(), Val::Obj(o.clone()));
            }
        }
        for (view, owner) in &canon.aliases {
            if let Some(v) = st.slots.get(owner).cloned() {
                st.slots.insert(view.clone(), v);
            }
        }
        for (id, n) in &canon.regobjs {
            st.counts.insert(id.clone(), *n);
        }
        for (id, read) in &canon.reads {
            st.field_of.insert(id.clone(), read.clone());
        }
        st.counted_reads = canon.counted_reads.iter().cloned().collect();
        for (r, key) in &canon.regs {
            let v = if key == "null" {
                Val::Null
            } else {
                Val::Obj(key.clone())
            };
            st.regs.insert(r.clone(), v);
        }
        for s in &canon.nulls {
            st.slots.insert(s.clone(), Val::Null);
        }
        for s in &canon.unknowns {
            st.slots.insert(s.clone(), Val::Unknown);
        }
        st.emptied = canon.emptied.clone();
        st.shells = canon.shells.clone();
        st.result_shells = canon.result_shells.clone();
        st.stack_shells = canon.stack_shells.clone();
        st.stack_closures = canon.stack_closures.clone();
        st.none_is_null = canon.none_is_null.clone();
        st.owned_fields = canon.owned_fields.clone();
        st.borrowed_shell_fields = canon.borrowed_shell_fields.clone();
        st.weak_credits = canon.weak_credits.clone();
        st.unique_tests = canon.unique_tests.clone();
        st.shared_shells = canon.shared_shells.clone();
        st
    }

    pub(super) fn join_at(&mut self, a: &Canon, b: &Canon, label: &str) -> Result<Canon, String> {
        let mut leaks = Vec::new();
        let mut mismatches = Vec::new();
        let out = join(a, b, &mut leaks, &mut mismatches);
        for (k, x, y) in mismatches {
            self.push_problem(
                ProblemKind::Other,
                format!("paths reach {label} holding {x} and {y} count(s) of `@{k}`"),
            );
        }
        for id in leaks {
            let from = self.origins.get(&id).cloned().unwrap_or(id);
            self.push_problem(
                ProblemKind::Other,
                format!("a count only one path holds reaches {label} (leak), from `{from}`"),
            );
        }
        out
    }
}
