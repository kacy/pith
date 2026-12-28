//! Per-instruction abstract transfer functions for reference-count balance checking.

use super::{FuncCheck, ProblemKind, NOT_DEFINED};
use crate::count_check::domain::{SlotClass, State, TagTest, Val};
use crate::count_check::{
    is_counted, is_emitted_release, is_emitted_unshare, CALLI_CALLEE, NEVER_RETURN, PLAIN_OPS,
    RETAINS, SCALAR_KINDS,
};
use crate::ir_symbols::TUPLE_STACK_CASCADE;
use crate::runtime_ownership::{runtime_ownership, ArgOwnership, ResultValue};
use pith_runtime::abi::child_kind;
use std::collections::HashMap;

const WEAK_CHILD_KIND_STR: &str = "8";
const _: () = assert!(child_kind::WEAK == 8);

impl FuncCheck<'_, '_> {
    /// What a field's base refers to, so a read and a store through two loads
    /// of the same struct name the same field.
    pub(super) fn base_key(&self, st: &State, reg: &str) -> String {
        match self.val(st, reg) {
            Val::Obj(o) => o,
            _ => format!("reg{reg}"),
        }
    }

    /// The kind of a value read out of an optional or a result, from the mark on the
    /// container when the instruction leaves it out.
    fn payload_kind<'k>(&'k self, container: &str, kind: &'k str, field: &str) -> &'k str {
        if kind != "unknown" {
            return kind;
        }
        let payloads = self.f.payloads.get(container).map_or(&[][..], Vec::as_slice);
        let at = if field == "err" { 1 } else { 0 };
        payloads.get(at).copied().unwrap_or(kind)
    }

    pub(super) fn val(&self, st: &State, reg: &str) -> Val {
        st.regs.get(reg).cloned().unwrap_or(Val::Plain)
    }

    /// Give up one count through `reg`.
    pub(super) fn take(&mut self, st: &mut State, reg: &str, why: &str) -> Result<(), String> {
        match self.val(st, reg) {
            Val::Obj(o) => {
                if st.counts.get(&o).copied().unwrap_or(0) <= 0 && !st.counted_reads.contains(&o) {
                    if let Some((field, _)) = st.field_of.get(&o).cloned() {
                        if st.owned_fields.remove(&field) {
                            st.field_of.remove(&o);
                            // the shell still has the value, without a count for it
                            st.borrowed_shell_fields.insert(field);
                            return Ok(());
                        }
                        let base = field
                            .rsplit_once(':')
                            .map(|(b, _)| b.to_string())
                            .unwrap_or_default();
                        if !st.shells.contains(&base) && !st.emptied.contains(&field) {
                            st.emptied.insert(field);
                            return Ok(());
                        }
                    }
                }
                let n = st.counts.entry(o.clone()).or_insert(0);
                if *n <= 0 {
                    self.push_problem(
                        ProblemKind::OverRelease,
                        format!("{why} gives up a count it doesn't hold (register {reg})"),
                    );
                }
                *n -= 1;
                if *n == 0
                    && st.shells.contains(&o)
                    && !is_emitted_release(why)
                    && !is_emitted_unshare(why)
                {
                    let prefix = format!("{o}:");
                    if st.shared_shells.contains(&o) {
                        st.owned_fields.retain(|f| !f.starts_with(&prefix));
                        st.field_of.retain(|_, (rf, _)| !rf.starts_with(&prefix));
                    } else {
                        let owned_in_shell: Vec<String> = st
                            .owned_fields
                            .iter()
                            .filter(|f| f.starts_with(&prefix))
                            .cloned()
                            .collect();
                        for f in owned_in_shell {
                            st.owned_fields.remove(&f);
                            let winner = st
                                .field_of
                                .iter()
                                .filter(|(r, (rf, _))| {
                                    *rf == f && st.counts.get(*r).copied().unwrap_or(0) == 0
                                })
                                .max_by_key(|(_, (_, seq))| *seq)
                                .map(|(r, _)| r.clone());
                            st.field_of.retain(|_, (rf, _)| *rf != f);
                            if let Some(r) = winner {
                                st.counts.insert(r, 1);
                            } else if !st.result_shells.contains(&o) {
                                self.push_problem(
                                    ProblemKind::Other,
                                    format!(
                                        "{why} frees shell `{o}` without releasing owned field `{f}` (leak)"
                                    ),
                                );
                            }
                        }
                    }
                }
                Ok(())
            }
            Val::Unknown => Err("a value of unknown kind meets a count".into()),
            _ => Ok(()),
        }
    }

    pub(super) fn step(&mut self, ins: &[&str], st: &mut State) -> Result<bool, String> {
        let op = ins[0];
        self.current = ins.join(" ");
        self.current_dst = ins.get(1).copied().unwrap_or("").to_string();
        match op {
            "param" | "label" | "jmp" | "brif" | "runtime_abi" => Ok(false),
            "iconst" if ins.len() >= 3 => {
                let v = if ins[2] == "0" { Val::Null } else { Val::Plain };
                st.regs.insert(ins[1].to_string(), v);
                Ok(false)
            }
            "eq" | "neq" if ins.len() >= 4 => {
                let (a, b) = (self.val(st, ins[2]), self.val(st, ins[3]));
                let obj = match (a, b) {
                    (Val::Obj(o), Val::Null) | (Val::Null, Val::Obj(o)) => Some(o),
                    _ => None,
                };
                if let Some(o) = obj {
                    st.null_tests.insert(ins[1].to_string(), (o, op == "neq"));
                }
                for (lhs, rhs) in [(ins[2], ins[3]), (ins[3], ins[2])] {
                    if let Some(&(ref o, kind)) = st.tag_tests.get(lhs) {
                        match (op, self.consts.get(rhs).copied()) {
                            ("eq", Some("0")) | ("neq", Some("1")) => {
                                st.tag_tests
                                    .insert(ins[1].to_string(), (o.clone(), kind.invert()));
                            }
                            ("eq", Some("1")) | ("neq", Some("0")) => {
                                st.tag_tests.insert(ins[1].to_string(), (o.clone(), kind));
                            }
                            _ => {}
                        }
                    }
                    if op == "eq" && self.consts.get(rhs).copied() == Some("1") {
                        if let Some(o) = st.strong_count_of.get(lhs).cloned() {
                            st.unique_tests.insert(ins[1].to_string(), o);
                        }
                    }
                }
                st.regs.insert(ins[1].to_string(), Val::Plain);
                Ok(false)
            }
            "optflag" if ins.len() >= 3 => {
                if let Val::Obj(o) = self.val(st, ins[2]) {
                    if st.none_is_null.contains(&o) {
                        st.null_tests.insert(ins[1].to_string(), (o.clone(), true));
                    }
                    st.tag_tests
                        .insert(ins[1].to_string(), (o, TagTest::OptSome));
                }
                st.regs.insert(ins[1].to_string(), Val::Plain);
                Ok(false)
            }
            _ if PLAIN_OPS.contains(&op) => {
                if ins.len() > 1 {
                    st.regs.insert(ins[1].to_string(), Val::Plain);
                }
                Ok(false)
            }
            "load" if ins.len() >= 3 => {
                let v = match self.class_of(ins[2]) {
                    SlotClass::Scalar => Val::Plain,
                    _ => match st.slots.get(ins[2]) {
                        Some(v) => v.clone(),
                        None if self.class_of(ins[2]) == SlotClass::Carrier => Val::Plain,
                        None => return Err("a counted slot is read before it is written".into()),
                    },
                };
                st.regs.insert(ins[1].to_string(), v);
                Ok(false)
            }
            "store" if ins.len() >= 3 => {
                let slot = ins[1].to_string();
                let v = self.val(st, ins[2]);
                if self.f.weak_owns.contains(ins[1]) {
                    if let Some(c) = st.weak_credits.get_mut(ins[2]) {
                        *c = c.saturating_sub(1);
                        if *c == 0 {
                            st.weak_credits.remove(ins[2]);
                        }
                    } else if matches!(v, Val::Obj(_)) {
                        self.push_problem(
                            ProblemKind::OverRelease,
                            format!(
                                "store into weak slot `{slot}` without a preceding pith_struct_weak_retain"
                            ),
                        );
                    }
                }
                if self.class_of(ins[1]) != SlotClass::Scalar {
                    // a literal is like a null: a release of either does nothing
                    let held = if v == Val::Plain { Val::Null } else { v };
                    st.slots.insert(slot, held);
                }
                Ok(false)
            }
            "field" if ins.len() >= 5 => {
                let counted = self.counted_regs.contains(ins[1]);
                let field_name = ins.get(5).copied().unwrap_or("");
                if ins[3] == "0" && (field_name == "is_ok" || field_name == "is_some") {
                    if let Val::Obj(o) = self.val(st, ins[2]) {
                        let kind = if field_name == "is_ok" {
                            TagTest::ResultOk
                        } else {
                            TagTest::OptSome
                        };
                        st.tag_tests.insert(ins[1].to_string(), (o, kind));
                    }
                }
                let kind = self.payload_kind(ins[2], ins[4], field_name);
                let v = if kind == "unknown" && !counted {
                    Val::Unknown
                } else if counted || is_counted(kind) {
                    let o = self.new_obj(st, 0);
                    let index = ins[3].parse::<i64>().map(|b| b / 8).unwrap_or(-1);
                    let base = self.base_key(st, ins[2]);
                    let field = format!("{base}:{index}");
                    let box_slot = (field_name == "ok" && ins[3] == "8")
                        || (field_name == "err" && ins[3] == "16");
                    let in_struct_slot = st.slots.iter().any(|(s, v)| {
                        matches!(v, Val::Obj(b) if *b == base)
                            && self.f.kinds.get(s.as_str()).is_some_and(|k| *k != "tuple")
                    });
                    if box_slot && !in_struct_slot && st.counts.get(&base).copied().unwrap_or(0) > 0
                    {
                        st.shells.insert(base.clone());
                        st.result_shells.insert(base);
                        st.owned_fields.insert(field.clone());
                    }
                    self.reads += 1;
                    st.field_of.insert(o.clone(), (field, self.reads));
                    Val::Obj(o)
                } else {
                    Val::Plain
                };
                st.regs.insert(ins[1].to_string(), v);
                Ok(false)
            }
            "sstore" if ins.len() >= 4 && st.weak_credits.get(ins[3]).copied().unwrap_or(0) > 0 => {
                if let Some(c) = st.weak_credits.get_mut(ins[3]) {
                    *c -= 1;
                    if *c == 0 {
                        st.weak_credits.remove(ins[3]);
                    }
                }
                Ok(false)
            }
            "sstore" if ins.len() >= 4 => {
                let field = format!("{}:{}", self.base_key(st, ins[1]), ins[2]);
                let into_shell =
                    matches!(self.val(st, ins[1]), Val::Obj(ref b) if st.shells.contains(b));
                let val_obj = match self.val(st, ins[3]) {
                    Val::Obj(o) => Some(o),
                    _ => None,
                };
                let held = val_obj
                    .as_ref()
                    .is_some_and(|o| st.counts.get(o).copied().unwrap_or(0) > 0);
                if into_shell && !held {
                    if val_obj.is_some() {
                        st.borrowed_shell_fields.insert(field.clone());
                    } else {
                        st.borrowed_shell_fields.remove(&field);
                    }
                    if st.owned_fields.remove(&field) && !st.emptied.remove(&field) {
                        self.push_problem(
                            ProblemKind::Other,
                            format!(
                                "sstore overwrites owned field `{field}` without releasing previous value (leak)"
                            ),
                        );
                    }
                    return Ok(false);
                }
                let was_owned_shell_field = into_shell && st.owned_fields.contains(&field);
                self.take(st, ins[3], "a struct field store")?;
                if into_shell {
                    st.borrowed_shell_fields.remove(&field);
                    st.owned_fields.insert(field.clone());
                }
                if !st.emptied.remove(&field) {
                    let displaced = st
                        .field_of
                        .iter()
                        .filter(|(o, (f, _))| {
                            *f == field && st.counts.get(*o).copied().unwrap_or(0) == 0
                        })
                        .max_by_key(|(_, (_, seq))| *seq)
                        .map(|(o, _)| o.clone());
                    if let Some(o) = displaced {
                        st.counts.insert(o.clone(), 1);
                    } else if was_owned_shell_field {
                        self.push_problem(
                            ProblemKind::Other,
                            format!(
                                "sstore overwrites owned field `{field}` without releasing previous value (leak)"
                            ),
                        );
                    }
                    st.field_of.retain(|_, (f, _)| *f != field);
                }
                Ok(false)
            }
            // Explicit struct allocation: `salloc REG TYPE NARGS ARG0 ...`
            "salloc" if ins.len() >= 4 => {
                let typ = ins[2];
                let nargs = ins[3].parse::<usize>().unwrap_or(0);
                let is_shell = typ == "struct:tuple" || typ == "tuple";
                let o = self.new_obj(st, 1);
                if is_shell {
                    st.shells.insert(o.clone());
                    if nargs == 3 {
                        let tag_is_bool = ins
                            .get(4)
                            .and_then(|a| self.consts.get(a))
                            .is_some_and(|c| *c == "0" || *c == "1");
                        let one_side_empty = ins
                            .get(5)
                            .is_some_and(|a| matches!(self.val(st, a), Val::Null | Val::Plain))
                            || ins
                                .get(6)
                                .is_some_and(|a| matches!(self.val(st, a), Val::Null | Val::Plain));
                        if tag_is_bool && one_side_empty {
                            st.result_shells.insert(o.clone());
                        }
                    }
                }
                for (idx, arg) in ins.iter().skip(4).take(nargs).enumerate() {
                    if st.weak_credits.get(*arg).copied().unwrap_or(0) > 0 {
                        if let Some(c) = st.weak_credits.get_mut(*arg) {
                            *c -= 1;
                            if *c == 0 {
                                st.weak_credits.remove(*arg);
                            }
                        }
                        continue;
                    }
                    let val_is_obj = matches!(self.val(st, arg), Val::Obj(_));
                    let held = match self.val(st, arg) {
                        Val::Obj(ref obj) => st.counts.get(obj).copied().unwrap_or(0) > 0,
                        _ => false,
                    };
                    if is_shell && !held {
                        if val_is_obj {
                            st.borrowed_shell_fields.insert(format!("{o}:{idx}"));
                        }
                        continue;
                    }
                    self.take(st, arg, "salloc")?;
                    if is_shell {
                        st.owned_fields.insert(format!("{o}:{idx}"));
                    }
                }
                st.regs.insert(ins[1].to_string(), Val::Obj(o));
                Ok(false)
            }
            "closure_ref" if ins.len() >= 2 => {
                // `lower_closure_ref` allocates a fresh heap closure via `pith_closure_new`.
                let o = self.new_obj(st, 1);
                st.regs.insert(ins[1].to_string(), Val::Obj(o));
                Ok(false)
            }
            "concat" | "concatn" if ins.len() >= 2 => {
                let o = self.new_obj(st, 1);
                st.regs.insert(ins[1].to_string(), Val::Obj(o));
                Ok(false)
            }
            "appendn" if ins.len() >= 4 => {
                self.take(st, ins[3], "appendn")?;
                let o = self.new_obj(st, 1);
                st.regs.insert(ins[1].to_string(), Val::Obj(o));
                Ok(false)
            }
            "call" if ins.len() >= 5 => {
                self.call(ins, st)?;
                Ok(NEVER_RETURN.contains(&ins[2]) && !self.user_funcs.contains(ins[2]))
            }
            // `calli REG PTR KIND N ARGS` and `callc REG CLOSURE_REG KIND N ARGS`
            // both follow the user-function ownership convention.
            "calli" | "callc" if ins.len() >= 5 => {
                let mut as_call = vec!["call", ins[1], CALLI_CALLEE];
                as_call.extend_from_slice(&ins[3..]);
                self.call(&as_call, st).map(|_| false)
            }
            "rcall" if ins.len() >= 6 => self.rcall(ins, st).map(|_| false),
            "ret2" if ins.len() >= 3 => {
                self.ret(&["ret", ins[2]], st, Some(ins[1]));
                Ok(true)
            }
            "optval" if ins.len() >= 4 => {
                let counted = self.counted_regs.contains(ins[1]);
                let kind = self.payload_kind(ins[2], ins[3], "value");
                let v = if kind == "unknown" && !counted {
                    Val::Unknown
                } else if counted || is_counted(kind) {
                    let o = self.new_obj(st, 0);
                    let field = format!("{}:1", self.base_key(st, ins[2]));
                    self.reads += 1;
                    st.field_of.insert(o.clone(), (field, self.reads));
                    Val::Obj(o)
                } else {
                    Val::Plain
                };
                st.regs.insert(ins[1].to_string(), v);
                Ok(false)
            }
            "tuple_stack" if ins.len() >= 2 => {
                let o = self.new_obj(st, 0);
                st.shells.insert(o.clone());
                st.stack_shells.insert(o.clone());
                st.regs.insert(ins[1].to_string(), Val::Obj(o));
                Ok(false)
            }
            "closure_stack" if ins.len() >= 2 => {
                let o = self.new_obj(st, 0);
                st.stack_closures.insert(o.clone());
                st.regs.insert(ins[1].to_string(), Val::Obj(o));
                Ok(false)
            }
            "ret" => {
                self.ret(ins, st, None);
                Ok(true)
            }
            _ => Err(format!("instruction {op}")),
        }
    }

    pub(super) fn counted_tls_slot(&self, ins: &[&str]) -> Option<String> {
        if ins[0] != "call" || ins.len() < 6 || !ins[2].starts_with("pith_tls_") {
            return None;
        }
        let counted = if ins[2].ends_with("_tagged") {
            ins.last()
                .and_then(|t| self.consts.get(t))
                .is_some_and(|t| *t != "0")
        } else {
            ins[2].starts_with("pith_tls_get_or_init") && is_counted(ins[3])
        };
        let slot = self.consts.get(ins[5])?;
        counted.then(|| format!("tls:{slot}"))
    }

    fn is_closure_call(&self, callee: &str) -> bool {
        if self.kind_of(callee).is_some_and(|k| k == "closure") {
            return true;
        }
        self.stored_slots.contains(callee)
            && !self.user_funcs.contains(callee)
            && runtime_ownership(callee).is_none()
    }

    fn call(&mut self, ins: &[&str], st: &mut State) -> Result<(), String> {
        let (dst, callee, typ) = (ins[1], ins[2], ins[3]);
        let args: Vec<&str> = ins.iter().skip(5).copied().collect();
        if callee == "pith_struct_weak_upgrade" || callee == "pith_struct_weak_load_field" {
            let o = self.new_obj(st, 1);
            st.regs.insert(dst.to_string(), Val::Obj(o));
            return Ok(());
        }
        if callee.contains(TUPLE_STACK_CASCADE) {
            if let Some(Val::Obj(o)) = args.first().map(|a| self.val(st, a)) {
                let prefix = format!("{o}:");
                let bad_borrowed: Vec<String> = st
                    .borrowed_shell_fields
                    .iter()
                    .filter(|f| f.starts_with(&prefix))
                    .cloned()
                    .collect();
                st.borrowed_shell_fields.retain(|f| !f.starts_with(&prefix));
                for bf in bad_borrowed {
                    self.push_problem(
                        ProblemKind::OverRelease,
                        format!(
                            "{callee} cascades over stack shell `{o}` holding borrowed field `{bf}`"
                        ),
                    );
                }
                st.owned_fields.retain(|f| !f.starts_with(&prefix));
                st.field_of.retain(|_, (f, _)| !f.starts_with(&prefix));
            }
            st.regs.insert(dst.to_string(), Val::Plain);
            return Ok(());
        }
        if callee.starts_with("pith_tls_get_or_init") || callee.starts_with("pith_tls_set") {
            if let Some(slot) = args
                .first()
                .and_then(|a| self.consts.get(a))
                .map(|v| format!("tls:{v}"))
                .filter(|s| st.slots.contains_key(s))
            {
                if callee.starts_with("pith_tls_set") {
                    let v = args.get(1).map(|a| self.val(st, a)).unwrap_or(Val::Plain);
                    let held = match v {
                        Val::Null | Val::Plain => Val::Obj(self.new_obj(st, 1)),
                        other => other,
                    };
                    st.slots.insert(slot, held);
                    st.regs.insert(dst.to_string(), Val::Plain);
                    return Ok(());
                }
                if is_counted(typ) {
                    let v = st.slots.get(&slot).cloned().unwrap_or(Val::Plain);
                    st.regs.insert(dst.to_string(), v);
                    return Ok(());
                }
            }
        }
        if is_emitted_release(callee) {
            if let Some(a) = args.first() {
                let target_obj = match self.val(st, a) {
                    Val::Obj(o) => Some(o),
                    _ => None,
                };
                self.take(st, a, callee)?;
                if let Some(o) = target_obj {
                    let prefix = format!("{o}:");
                    let bad_borrowed: Vec<String> = st
                        .borrowed_shell_fields
                        .iter()
                        .filter(|f| f.starts_with(&prefix))
                        .cloned()
                        .collect();
                    st.borrowed_shell_fields.retain(|f| !f.starts_with(&prefix));
                    for bf in bad_borrowed {
                        self.push_problem(
                            ProblemKind::OverRelease,
                            format!(
                                "{callee} releases shell `{o}` holding borrowed field `{bf}`"
                            ),
                        );
                    }
                    if st.counts.get(&o).copied().unwrap_or(0) <= 0 {
                        st.owned_fields.retain(|f| !f.starts_with(&prefix));
                        st.field_of.retain(|_, (f, _)| !f.starts_with(&prefix));
                    }
                }
            }
            st.regs.insert(dst.to_string(), Val::Plain);
            return Ok(());
        }
        if is_emitted_unshare(callee) {
            if let Some(a) = args.first() {
                self.take(st, a, callee)?;
            }
            let o = self.new_obj(st, 1);
            st.regs.insert(dst.to_string(), Val::Obj(o));
            return Ok(());
        }
        if RETAINS.contains(&callee) {
            if let Some(arg0) = args.first() {
                match self.val(st, arg0) {
                    Val::Obj(o) => {
                        if st.field_of.contains_key(&o) {
                            st.counted_reads.insert(o.clone());
                        }
                        *st.counts.entry(o).or_insert(0) += 1;
                    }
                    Val::Unknown => return Err("a value of unknown kind meets a count".into()),
                    _ => {}
                }
            }
            st.regs.insert(dst.to_string(), Val::Plain);
            return Ok(());
        }
        let dtor_cleared = args.get(1).is_some_and(|a| self.val(st, a) == Val::Null);
        if callee == "pith_struct_set_dtor" && !dtor_cleared {
            if let Some(Val::Obj(o)) = args.first().map(|a| self.val(st, a)) {
                let prefix = format!("{o}:");
                let payload = format!("{o}:1");
                let owned = st.owned_fields.contains(&payload);
                st.owned_fields.retain(|f| !f.starts_with(&prefix));
                st.shells.remove(&o);
                let mut rescued_payload = false;
                if !owned {
                    let reader = st
                        .field_of
                        .iter()
                        .filter(|(r, (f, _))| {
                            *f == payload && st.counts.get(*r).copied().unwrap_or(0) > 0
                        })
                        .max_by_key(|(_, (_, seq))| *seq)
                        .map(|(r, _)| r.clone());
                    if let Some(r) = reader {
                        *st.counts.entry(r.clone()).or_insert(0) -= 1;
                        st.counted_reads.remove(&r);
                        rescued_payload = true;
                    } else if st.field_of.iter().any(|(r, (f, _))| {
                        *f == payload && st.counts.get(r).copied().unwrap_or(0) == 0
                    }) {
                        // read without a count, it still belongs to a container
                        st.borrowed_shell_fields.insert(payload.clone());
                    }
                }
                let bad_borrowed: Vec<String> = st
                    .borrowed_shell_fields
                    .iter()
                    .filter(|f| {
                        f.starts_with(&prefix) && !(rescued_payload && f.as_str() == payload)
                    })
                    .cloned()
                    .collect();
                st.borrowed_shell_fields.retain(|f| !f.starts_with(&prefix));
                for bf in bad_borrowed {
                    self.push_problem(
                        ProblemKind::OverRelease,
                        format!(
                            "pith_struct_set_dtor attaches a destructor to shell `{o}` holding borrowed field `{bf}`"
                        ),
                    );
                }
            }
        }
        let closure_call = self.is_closure_call(callee);
        let result = if let Some(row) =
            runtime_ownership(callee).filter(|_| !closure_call && !self.user_funcs.contains(callee))
        {
            if callee == "pith_struct_strong_count" {
                if let Some(Val::Obj(o)) = args.first().map(|a| self.val(st, a)) {
                    st.strong_count_of.insert(dst.to_string(), o);
                }
            }
            if callee == "pith_struct_weak_retain" {
                if let Some(a) = args.first() {
                    *st.weak_credits.entry((*a).to_string()).or_insert(0) += 1;
                }
            }
            if callee == "pith_struct_weak_release" {
                if let Some(a) = args.first() {
                    if let Some(c) = st.weak_credits.get_mut(*a) {
                        *c = c.saturating_sub(1);
                        if *c == 0 {
                            st.weak_credits.remove(*a);
                        }
                    }
                }
            }
            if callee == "pith_struct_weak_store_field" {
                if let Some(val_reg) = args.get(2) {
                    if let Some(c) = st.weak_credits.get_mut(*val_reg) {
                        *c = c.saturating_sub(1);
                        if *c == 0 {
                            st.weak_credits.remove(*val_reg);
                        }
                    } else if matches!(self.val(st, val_reg), Val::Obj(_)) {
                        self.push_problem(
                            ProblemKind::OverRelease,
                            format!(
                                "{callee} stores a weak value `{val_reg}` without a preceding pith_struct_weak_retain"
                            ),
                        );
                    }
                }
            }
            if callee == "pith_closure_set_env_rc" {
                let tag_const = args.get(3).and_then(|t| self.consts.get(t)).copied();
                if tag_const == Some(WEAK_CHILD_KIND_STR) {
                    if let Some(val_reg) = args.get(2) {
                        if let Some(c) = st.weak_credits.get_mut(*val_reg) {
                            *c = c.saturating_sub(1);
                            if *c == 0 {
                                st.weak_credits.remove(*val_reg);
                            }
                        } else if matches!(self.val(st, val_reg), Val::Obj(_)) {
                            self.push_problem(
                                ProblemKind::OverRelease,
                                format!(
                                    "{callee} captures a weak value `{val_reg}` without a preceding pith_struct_weak_retain"
                                ),
                            );
                        }
                    }
                }
                if tag_const != Some("0") {
                    if let Some(Val::Obj(c)) = args.first().map(|a| self.val(st, a)) {
                        if st.stack_closures.contains(&c) {
                            self.push_problem(
                                ProblemKind::Other,
                                format!(
                                    "{callee} stores a counted capture into a stack closure that is never released (leak)"
                                ),
                            );
                        }
                    }
                }
            }
            let weak_or_plain_capture = callee == "pith_closure_set_env_rc"
                && matches!(
                    args.get(3).and_then(|t| self.consts.get(t)).copied(),
                    Some("0") | Some(WEAK_CHILD_KIND_STR)
                );
            for (i, a) in row.args.iter().enumerate() {
                if *a == ArgOwnership::Consume && i < args.len() && !weak_or_plain_capture {
                    self.take(st, args[i], callee)?;
                    if callee == "pith_channel_send"
                        || callee == "pith_channel_try_send"
                        || callee == "pith_list_set_value_owned_checked"
                    {
                        if let Val::Obj(o) = self.val(st, args[i]) {
                            st.cond_takes.insert(dst.to_string(), o);
                        }
                    }
                }
            }
            match row.result.value {
                _ if SCALAR_KINDS.contains(&typ) => Val::Plain,
                ResultValue::Own if typ == "unknown" && !self.counted_regs.contains(dst) => {
                    Val::Unknown
                }
                ResultValue::Plain if is_counted(typ) => Val::Obj(self.new_obj(st, 0)),
                ResultValue::Plain => Val::Plain,
                ResultValue::Own => Val::Obj(self.new_obj(st, 1)),
                ResultValue::Borrow(_) => {
                    // A value borrowed from a container is already owned by that
                    // container (and any Result box stored in a container already
                    // has its cascade dtor attached), so retaining + reading `.ok`/`.err`
                    // + releasing our count does not unpack a sole-owned dtor-less shell.
                    let o = self.new_obj(st, 0);
                    st.shared_shells.insert(o.clone());
                    Val::Obj(o)
                }
            }
        } else if closure_call || callee == CALLI_CALLEE || self.user_funcs.contains(callee) {
            if typ == "unknown" && self.constant_funcs.contains(callee) {
                Val::Plain
            } else if typ == "unknown" && !self.counted_regs.contains(dst) {
                Val::Unknown
            } else if typ == "unknown" || is_counted(typ) {
                Val::Obj(self.new_obj(st, 1))
            } else {
                Val::Plain
            }
        } else {
            return Err(NOT_DEFINED.into());
        };
        if callee == "pith_struct_alloc" && (typ == "struct:tuple" || typ == "tuple") {
            if let Val::Obj(o) = &result {
                st.shells.insert(o.clone());
                if args.first().and_then(|a| self.consts.get(a)).copied() == Some("3") {
                    st.result_shells.insert(o.clone());
                }
            }
        }
        if callee == "pith_channel_recv"
            || callee == "pith_channel_try_recv"
            || callee == "pith_list_pop_opt"
            || callee == "map_pop_opt"
            || callee == "map_pop_ikey_opt"
            || callee == "map_pop_bkey_opt"
        {
            if let Val::Obj(o) = &result {
                st.none_is_null.insert(o.clone());
                st.shells.insert(o.clone());
            }
        }
        if callee == "env_opt"
            || callee == "pith_cstring_char_at_opt"
            || callee == "pith_cstring_strip_prefix"
            || callee == "pith_cstring_strip_suffix"
            || callee == "pith_cstring_split_once"
        {
            if let Val::Obj(o) = &result {
                st.none_is_null.insert(o.clone());
                st.shells.insert(o.clone());
                st.owned_fields.insert(format!("{o}:1"));
            }
        }
        st.regs.insert(dst.to_string(), result);
        Ok(())
    }

    fn rcall(&mut self, ins: &[&str], st: &mut State) -> Result<(), String> {
        let (flag, val, callee, kind) = (ins[1], ins[2], ins[3], ins[4]);
        let args: Vec<&str> = ins.iter().skip(6).copied().collect();
        self.current_dst = val.to_string();
        if kind == "unknown" {
            return Err("a value of unknown kind meets a count".into());
        }
        let closure_call = self.is_closure_call(callee);
        let mut owned = true;
        if let Some(row) =
            runtime_ownership(callee).filter(|_| !closure_call && !self.user_funcs.contains(callee))
        {
            for (i, a) in row.args.iter().enumerate() {
                if *a == ArgOwnership::Consume && i < args.len() {
                    self.take(st, args[i], callee)?;
                }
            }
            if matches!(row.result.value, ResultValue::Borrow(_)) {
                owned = false;
            }
        } else if !closure_call && !self.user_funcs.contains(callee) {
            return Err(NOT_DEFINED.into());
        }
        st.regs.insert(flag.to_string(), Val::Plain);
        if !owned {
            let v = if is_counted(kind) {
                Val::Obj(self.new_obj(st, 0))
            } else {
                Val::Plain
            };
            st.regs.insert(val.to_string(), v);
            return Ok(());
        }
        if matches!(callee, "pith_channel_recv_pair" | "pith_channel_try_recv_pair") {
            if !is_counted(kind) {
                st.regs.insert(val.to_string(), Val::Plain);
            } else {
                let o = self.new_obj(st, 1);
                st.regs.insert(val.to_string(), Val::Obj(o.clone()));
                st.null_tests.insert(flag.to_string(), (o, true));
            }
            return Ok(());
        }
        let o = self.new_obj(st, 1);
        st.regs.insert(val.to_string(), Val::Obj(o.clone()));
        if !is_counted(kind) {
            st.null_tests.insert(flag.to_string(), (o.clone(), false));
            self.plain_ok_payloads.insert(o);
        }
        Ok(())
    }

    fn ret(&mut self, ins: &[&str], st: &mut State, pair_flag: Option<&str>) {
        let pair = pair_flag.is_some();
        if !st.emptied.is_empty() {
            self.push_problem(
                ProblemKind::Other,
                "releases a field's value and returns without storing a new one (it dangles)"
                    .into(),
            );
        }
        for (reg, &n) in &st.weak_credits {
            if n > 0 {
                self.push_problem(
                    ProblemKind::Other,
                    format!("returns holding {n} weak count(s) on `{reg}` without storing or releasing (leak)"),
                );
            }
        }
        let mut counts = st.counts.clone();
        if ins.len() > 1 && (pair || is_counted(self.f.ret_kind) || self.f.ret_kind == "unknown") {
            if let Val::Obj(o) = self.val(st, ins[1]) {
                let flag_is_ok = pair_flag
                    .and_then(|f| self.consts.get(f))
                    .is_some_and(|c| *c != "0");
                let forwarded_plain = pair
                    && flag_is_ok
                    && self.plain_ok_payloads.contains(&o)
                    && counts.get(&o).copied().unwrap_or(0) == 0;
                if !forwarded_plain {
                    *counts.entry(o).or_insert(0) -= 1;
                }
            }
        }
        for field in &st.owned_fields {
            let (base, _) = field.rsplit_once(':').unwrap_or((field.as_str(), ""));
            if st.stack_shells.contains(base) && counts.get(base).copied().unwrap_or(0) == 0 {
                let from = self
                    .origins
                    .get(base)
                    .cloned()
                    .unwrap_or_else(|| base.to_string());
                self.push_problem(
                    ProblemKind::Other,
                    format!(
                        "returns with stack shell `{base}` still holding owned field `{field}` (leak), from `{from}`"
                    ),
                );
            }
        }
        let mut global_holds: HashMap<&String, i64> = HashMap::new();
        for (s, v) in &st.slots {
            if let Val::Obj(o) = v {
                if self.globals.contains_key(s.as_str()) || s.starts_with("tls:") {
                    *global_holds.entry(o).or_insert(0) += 1;
                }
            }
        }
        for (o, n) in counts {
            let expected = global_holds.get(&o).copied().unwrap_or(0);
            let from = self.origins.get(&o).cloned().unwrap_or_else(|| o.clone());
            if n > expected {
                self.push_problem(
                    ProblemKind::Other,
                    format!(
                        "returns holding {} count(s) it never gave up (leak), from `{from}`",
                        n - expected
                    ),
                );
            } else if n < expected {
                self.push_problem(
                    ProblemKind::OverRelease,
                    format!(
                        "gives up {} count(s) more than it took, on `{from}`",
                        expected - n
                    ),
                );
            }
        }
    }
}
