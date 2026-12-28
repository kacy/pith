//! Where two paths meet.
//!
//! A slot that holds an object on one path and a null on the other holds that object
//! or a null. A register that only one path defines can't be used past the join, so a
//! count it holds there is a leak. Most other differences can't be settled.

use super::domain::Canon;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// the name of the object that these slots hold.
fn name_of(slots: &[String]) -> String {
    format!("@{}", slots.join("|"))
}

/// the object that each slot shares, with those that borrow from an owned slot.
fn objects_by_slot(canon: &Canon) -> BTreeMap<&str, (&Vec<String>, (i64, bool))> {
    let mut objects = BTreeMap::new();
    for (slots, held) in &canon.objs {
        for slot in slots {
            objects.insert(slot.as_str(), (slots, *held));
        }
    }
    for (view, owner) in &canon.aliases {
        if let Some(object) = objects.get(owner.as_str()).copied() {
            objects.insert(view.as_str(), object);
        }
    }
    objects
}

/// the slots of an object that are null on the other path, when that path
/// never wrote to the rest of them.
fn null_part(slots: &[String], other: &Canon, nulls: &BTreeSet<String>) -> Option<Vec<String>> {
    let part: Vec<String> = slots
        .iter()
        .filter(|slot| nulls.contains(*slot))
        .cloned()
        .collect();
    if part.is_empty() {
        return None;
    }
    let written = if part.len() == slots.len() {
        BTreeMap::new()
    } else {
        objects_by_slot(other)
    };
    slots
        .iter()
        .all(|slot| part.contains(slot) || !written.contains_key(slot.as_str()))
        .then_some(part)
}

/// the objects that slots hold in `a` and only registers in `b`, with their
/// names there. a register is made once, so what it holds is the same value on
/// both paths. `b` never wrote to those slots, so they can't be read past the
/// join.
fn names_in_registers(a: &Canon, b: &Canon) -> BTreeMap<Vec<String>, String> {
    let mut names = BTreeMap::new();
    let only_in_a: Vec<_> = a
        .objs
        .iter()
        .filter(|(slots, held)| !held.1 && !b.objs.contains_key(*slots))
        .collect();
    if only_in_a.is_empty() || b.regobjs.is_empty() {
        return names;
    }
    let written = objects_by_slot(b);
    let mut taken: HashSet<&String> = HashSet::new();
    for (slots, (count, _)) in only_in_a {
        if slots.iter().any(|slot| {
            written.contains_key(slot.as_str())
                || b.nulls.contains(slot)
                || b.unknowns.contains(slot)
        }) {
            continue;
        }
        let name = name_of(slots);
        let others: BTreeSet<&String> = a
            .regs
            .iter()
            .filter(|(_, object)| **object == name)
            .filter_map(|(register, _)| b.regs.get(register))
            .collect();
        if let [other] = others.into_iter().collect::<Vec<_>>()[..] {
            if b.regobjs.get(other) == Some(count)
                && !a.regobjs.contains_key(other)
                && taken.insert(other)
            {
                names.insert(slots.clone(), other.clone());
            }
        }
    }
    names
}

/// the same boundary with other names for some objects in all but its slots.
fn renamed(canon: &Canon, names: &HashMap<&str, String>) -> Canon {
    let name = |object: &String| names.get(object.as_str()).unwrap_or(object).clone();
    let objects = |set: &BTreeSet<String>| -> BTreeSet<String> { set.iter().map(name).collect() };
    let fields = |set: &BTreeSet<String>| -> BTreeSet<String> {
        set.iter().map(|field| rekey_field(names, field)).collect()
    };
    let values = |map: &BTreeMap<String, String>| -> BTreeMap<String, String> {
        map.iter()
            .map(|(register, object)| (register.clone(), name(object)))
            .collect()
    };
    Canon {
        reads: canon
            .reads
            .iter()
            .map(|(object, (field, order))| (object.clone(), (rekey_field(names, field), *order)))
            .collect(),
        counted_reads: objects(&canon.counted_reads),
        regs: values(&canon.regs),
        emptied: fields(&canon.emptied),
        shells: objects(&canon.shells),
        result_shells: objects(&canon.result_shells),
        stack_shells: objects(&canon.stack_shells),
        stack_closures: objects(&canon.stack_closures),
        none_is_null: objects(&canon.none_is_null),
        owned_fields: fields(&canon.owned_fields),
        borrowed_shell_fields: fields(&canon.borrowed_shell_fields),
        unique_tests: values(&canon.unique_tests),
        shared_shells: objects(&canon.shared_shells),
        ..canon.clone()
    }
}

/// the same boundary with only registers for these objects, by their new names.
fn without_slots(canon: &Canon, new_names: &BTreeMap<Vec<String>, String>) -> Canon {
    if new_names.is_empty() {
        return canon.clone();
    }
    let old: Vec<(String, &String)> = new_names
        .iter()
        .map(|(slots, name)| (name_of(slots), name))
        .collect();
    let mut out = renamed(
        canon,
        &old.iter()
            .map(|(object, name)| (object.as_str(), (*name).clone()))
            .collect(),
    );
    for (slots, name) in new_names {
        if let Some((count, _)) = out.objs.remove(slots) {
            out.regobjs.insert(name.clone(), count);
        }
    }
    out
}

/// the slots that hold one borrowed object on the first path and another on the
/// second, by both.
fn shared_borrows(a: &Canon, b: &Canon) -> BTreeMap<(Vec<String>, Vec<String>), Vec<String>> {
    let mut shared: BTreeMap<(Vec<String>, Vec<String>), Vec<String>> = BTreeMap::new();
    let in_b = objects_by_slot(b);
    for (slots, _) in a
        .objs
        .iter()
        .filter(|(slots, held)| held.0 == 0 && !b.objs.contains_key(*slots))
    {
        for slot in slots {
            if let Some((other, _)) = in_b
                .get(slot.as_str())
                .filter(|(other, held)| held.0 == 0 && !a.objs.contains_key(*other))
            {
                shared
                    .entry((slots.clone(), (*other).clone()))
                    .or_default()
                    .push(slot.clone());
            }
        }
    }
    shared
}

/// the same boundary with an object for each of those groups of slots, and one
/// for each other slot of the objects they are part of.
fn with_split_borrows<'a>(
    canon: Canon,
    shared: impl Iterator<Item = (&'a Vec<String>, &'a Vec<String>)>,
) -> Result<Canon, String> {
    let mut groups: BTreeMap<&Vec<String>, Vec<&Vec<String>>> = BTreeMap::new();
    for (object, slots) in shared {
        groups.entry(object).or_default().push(slots);
    }
    if groups.is_empty() {
        return Ok(canon);
    }
    let old: BTreeMap<&Vec<String>, String> = groups
        .keys()
        .map(|object| (*object, name_of(object)))
        .collect();
    let mut names: HashMap<&str, String> = HashMap::new();
    for (object, found) in &groups {
        let name = &old[object];
        if let [slots] = found[..] {
            names.insert(name, name_of(slots));
        } else if [
            &canon.shells,
            &canon.result_shells,
            &canon.stack_shells,
            &canon.stack_closures,
            &canon.none_is_null,
            &canon.shared_shells,
            &canon.counted_reads,
        ]
        .iter()
        .any(|set| set.contains(name))
        {
            return Err(format!(
                "{} is a shell that only some of its slots hold on the other path",
                object.join("|")
            ));
        }
    }
    let mut out = renamed(&canon, &names);
    for (object, found) in &groups {
        let Some((_, maybe_null)) = out.objs.remove(*object) else {
            continue;
        };
        for slot in object
            .iter()
            .filter(|slot| !found.iter().any(|slots| slots.contains(slot)))
        {
            out.objs.insert(vec![slot.clone()], (0, maybe_null));
        }
        for slots in found {
            out.objs.insert((*slots).clone(), (0, maybe_null));
        }
    }
    Ok(out)
}

/// where two paths meet. a slot holding one object on one side and a null on
/// the other becomes that object or a null. a register only one side defines
/// can't be used past the join, so a count it holds there is a leak. any
/// other disagreement is one the checker can't settle.
pub(super) fn join(
    first: &Canon,
    second: &Canon,
    leaks: &mut Vec<String>,
    mismatches: &mut Vec<(String, i64, i64)>,
) -> Result<Canon, String> {
    if first == second {
        return Ok(first.clone());
    }
    let a = without_slots(first, &names_in_registers(first, second));
    let b = without_slots(second, &names_in_registers(second, first));
    let shared = shared_borrows(&a, &b);
    let a = &with_split_borrows(a, shared.iter().map(|((object, _), slots)| (object, slots)))?;
    let b = &with_split_borrows(b, shared.iter().map(|((_, object), slots)| (object, slots)))?;
    if a.unknowns != b.unknowns {
        return Err(format!(
            "slots of unknown kind differ: {:?} vs {:?}",
            a.unknowns, b.unknowns
        ));
    }
    if a.emptied != b.emptied {
        return Err(format!(
            "emptied fields differ: {:?} vs {:?}",
            a.emptied, b.emptied
        ));
    }
    let mut a_nulls = a.nulls.clone();
    let mut b_nulls = b.nulls.clone();
    let mut out = Canon {
        unknowns: a.unknowns.clone(),
        emptied: a.emptied.clone(),
        shells: a.shells.union(&b.shells).cloned().collect(),
        result_shells: a.result_shells.union(&b.result_shells).cloned().collect(),
        stack_shells: a.stack_shells.union(&b.stack_shells).cloned().collect(),
        stack_closures: a.stack_closures.union(&b.stack_closures).cloned().collect(),
        // a receive's no-shell none holds only where both paths got the value
        // from a receive: an optional of another kind can be a real none shell
        none_is_null: a
            .none_is_null
            .intersection(&b.none_is_null)
            .cloned()
            .collect(),
        owned_fields: a.owned_fields.union(&b.owned_fields).cloned().collect(),
        borrowed_shell_fields: a
            .borrowed_shell_fields
            .union(&b.borrowed_shell_fields)
            .cloned()
            .collect(),
        // a view only one path pointed at a value is dead past the join
        aliases: a
            .aliases
            .iter()
            .filter(|(v, h)| b.aliases.get(*v) == Some(*h))
            .map(|(v, h)| (v.clone(), h.clone()))
            .collect(),
        weak_credits: a
            .weak_credits
            .iter()
            .filter_map(|(r, va)| b.weak_credits.get(r).map(|vb| (r.clone(), (*va).min(*vb))))
            .filter(|(_, n)| *n > 0)
            .collect(),
        unique_tests: a
            .unique_tests
            .iter()
            .filter(|(r, obj)| b.unique_tests.get(*r) == Some(*obj))
            .map(|(r, obj)| (r.clone(), obj.clone()))
            .collect(),
        shared_shells: a
            .shared_shells
            .intersection(&b.shared_shells)
            .cloned()
            .collect(),
        ..Canon::default()
    };
    // a slot that holds a different value with one count on each path
    // (`x := f() catch fresh()`, the payload on one path and the default on
    // the other) holds one count past the join, whichever value it is. the
    // slots the two values share keep it; the others held the value on
    // their path only and can't be read past here.
    let one_count_only = |x: &Canon, y: &Canon| -> Vec<Vec<String>> {
        x.objs
            .iter()
            .filter(|(k, v)| v.0 == 1 && !y.objs.contains_key(*k))
            .map(|(k, _)| k.clone())
            .collect()
    };
    let (a_one, b_one) = (one_count_only(a, b), one_count_only(b, a));
    let mut paired: HashSet<Vec<String>> = HashSet::new();
    // what a register naming either paired value names past the join
    let mut renamed: HashMap<String, String> = HashMap::new();
    for ka in &a_one {
        let partners: Vec<&Vec<String>> = b_one
            .iter()
            .filter(|kb| kb.iter().any(|s| ka.contains(s)))
            .collect();
        if let [kb] = partners[..] {
            let shared: Vec<String> = ka.iter().filter(|s| kb.contains(s)).cloned().collect();
            if out.objs.contains_key(&shared) || paired.contains(kb) {
                continue;
            }
            let key = name_of(&shared);
            renamed.insert(name_of(ka), key.clone());
            renamed.insert(name_of(kb), key);
            out.objs.insert(shared, (1, a.objs[ka].1 || b.objs[kb].1));
            paired.insert(ka.clone());
            paired.insert(kb.clone());
        }
    }
    let (in_a, in_b) = (objects_by_slot(a), objects_by_slot(b));
    let only_b = b.objs.keys().filter(|k| !a.objs.contains_key(*k));
    let mut disputed: HashSet<&Vec<String>> = HashSet::new();
    for k in a.objs.keys().chain(only_b).filter(|k| !paired.contains(*k)) {
        match (a.objs.get(k), b.objs.get(k)) {
            (Some(x), Some(y)) if x.0 == y.0 => {
                out.objs.insert(k.clone(), (x.0, x.1 || y.1));
            }
            // the same holders reach the join with a different number of
            // counts: one path took or gave up a count the other didn't (in
            // a loop, every pass does it again). reported, and the first
            // side's count, the block's earlier state, carried on so the walk
            // settles instead of growing the count each pass.
            (Some(x), Some(y)) => {
                mismatches.push((k.join("|"), x.0, y.0));
                out.objs.insert(k.clone(), (x.0, x.1 || y.1));
            }
            // the slots that are null on the other path have the count or
            // nothing. that path never wrote to the others
            (Some(x), None) if x.0 <= 1 && null_part(k, b, &b_nulls).is_some() => {
                let part = null_part(k, b, &b_nulls).unwrap_or_default();
                b_nulls.retain(|slot| !part.contains(slot));
                renamed.insert(name_of(k), name_of(&part));
                out.objs.insert(part, (x.0, true));
            }
            (None, Some(y)) if y.0 <= 1 && null_part(k, a, &a_nulls).is_some() => {
                let part = null_part(k, a, &a_nulls).unwrap_or_default();
                a_nulls.retain(|slot| !part.contains(slot));
                renamed.insert(name_of(k), name_of(&part));
                out.objs.insert(part, (y.0, true));
            }
            // a borrow one path made and the other never did: it holds no
            // count, and a slot only one path wrote can't be read past here
            (Some(x), None) | (None, Some(x))
                if x.0 == 0 && !k.iter().any(|s| a_nulls.contains(s) || b_nulls.contains(s)) => {}
            // a count is kept as one or none, and one that is never given up is
            // still a leak at the return. but when the other path has other values
            // in these slots, those have to add up to the same count. a value that
            // the join matched with another one has a count for that one
            (x, y)
                if x.or(y).is_some_and(|held| held.0 > 0)
                    && !k.iter().any(|s| a_nulls.contains(s) || b_nulls.contains(s)) =>
            {
                let held = x.or(y).map_or(0, |held| held.0);
                let other = if x.is_some() { &in_b } else { &in_a };
                let there: BTreeMap<&Vec<String>, i64> = k
                    .iter()
                    .filter_map(|s| other.get(s.as_str()))
                    .map(|(slots, held)| (*slots, held.0))
                    .collect();
                let is_matched = |slots: &Vec<String>| {
                    paired.contains(slots)
                        || (a.objs.contains_key(slots) && b.objs.contains_key(slots))
                };
                let count: i64 = there
                    .iter()
                    .filter(|(slots, _)| !is_matched(slots))
                    .map(|(_, count)| count)
                    .sum();
                if there.is_empty() && held == 1 {
                    out.objs.insert(k.clone(), (1, true));
                } else if there.keys().any(|slots| disputed.contains(*slots)) {
                    continue;
                } else if there.is_empty() || count == held {
                    return Err(format!(
                        "{} holds {held} count(s) on one path, and other slots do on the other",
                        k.join("|")
                    ));
                } else if x.is_some() {
                    mismatches.push((k.join("|"), held, count));
                    disputed.insert(k);
                    out.objs.insert(k.clone(), (held, true));
                } else {
                    mismatches.push((k.join("|"), count, held));
                }
            }
            (x, y) => {
                return Err(format!(
                    "{} holds {:?} on one path and {:?} on the other",
                    k.join("|"),
                    x,
                    y
                ));
            }
        }
    }
    // a null holds nothing, so a slot null on one path and never written on
    // the other agrees; the slot is kept null only where both paths say so.
    // a slot one path left null and the other gave a count is the holder
    // case handled above.
    let held_keys: BTreeSet<&String> = out.objs.keys().flatten().collect();
    if a_nulls
        .iter()
        .chain(b_nulls.iter())
        .any(|n| held_keys.contains(n))
    {
        return Err(format!("nulls differ: {:?} vs {:?}", a_nulls, b_nulls));
    }
    out.nulls = a_nulls.intersection(&b_nulls).cloned().collect();
    // a slot that both paths wrote to can share its value with other slots on
    // one of them only (`mut cur := cursor`, then `cur` assigned in a loop). it
    // still borrows a value past the join, and the slots that share one on
    // both paths still do.
    let mut groups: BTreeMap<(String, String), (Vec<String>, bool)> = BTreeMap::new();
    {
        let kept = objects_by_slot(&out);
        for (slot, (x, x_held)) in &in_a {
            if let Some((y, y_held)) = in_b.get(slot).filter(|_| !kept.contains_key(slot)) {
                let group = groups.entry((name_of(x), name_of(y))).or_default();
                group.0.push(slot.to_string());
                group.1 |= x_held.1 || y_held.1;
            }
        }
    }
    let mut borrowed: HashMap<(String, String), String> = HashMap::new();
    for (pair, (slots, maybe_null)) in groups {
        borrowed.insert(pair, name_of(&slots));
        out.objs.insert(slots, (0, maybe_null));
    }
    let ids: BTreeSet<&String> = a.regobjs.keys().chain(b.regobjs.keys()).collect();
    for id in ids {
        let (x, y) = (a.regobjs.get(id).copied(), b.regobjs.get(id).copied());
        match (x, y) {
            (Some(x), Some(y)) if x == y => {
                out.regobjs.insert(id.clone(), x);
            }
            (Some(x), Some(y)) if x != 0 && y != 0 => {
                return Err(format!(
                    "register object {id} holds {x} on one path and {y} on the other"
                ));
            }
            _ => {
                // at most one side holds a count. the other side either never
                // made the object or holds it borrowed, and either way holds
                // no count of it there.
                let (n, holder, other) = if x.unwrap_or(0) != 0 {
                    (x.unwrap_or(0), a, b)
                } else {
                    (y.unwrap_or(0), b, a)
                };
                // a count one path holds in registers the other path settled to
                // a null (a channel receive that brought nothing) is one count
                // or nothing past the join, like a slot's
                let refs: Vec<&String> = holder
                    .regs
                    .iter()
                    .filter(|(_, k)| *k == id)
                    .map(|(r, _)| r)
                    .collect();
                let settled = !refs.is_empty()
                    && refs
                        .iter()
                        .all(|r| other.regs.get(*r).is_some_and(|k| k == "null"));
                if n > 0 && settled {
                    out.regobjs.insert(id.clone(), n);
                } else if n > 0 {
                    leaks.push(id.clone());
                }
            }
        }
    }
    // a read survives where its object does, recorded the same way on both
    // sides or on the only side that made it
    for (id, read) in a.reads.iter().chain(b.reads.iter()) {
        if out.regobjs.contains_key(id) {
            out.reads.entry(id.clone()).or_insert_with(|| read.clone());
        }
    }
    out.counted_reads = a
        .counted_reads
        .union(&b.counted_reads)
        .filter(|o| out.regobjs.contains_key(*o))
        .cloned()
        .collect();
    let obj_keys: HashSet<String> = out.objs.keys().map(|k| name_of(k)).collect();
    let live =
        |key: &String| key == "null" || out.regobjs.contains_key(key) || obj_keys.contains(key);
    // values the join made "one count or nothing"
    let maybe: HashSet<String> = out
        .objs
        .iter()
        .filter(|(_, v)| v.1)
        .map(|(k, _)| name_of(k))
        .collect();
    let mut regs = BTreeMap::new();
    let names: BTreeSet<&String> = a.regs.keys().chain(b.regs.keys()).collect();
    let follow = |k: Option<&String>| k.map(|k| renamed.get(k).unwrap_or(k).clone());
    for r in names {
        let merged = match (
            follow(a.regs.get(r)).as_ref(),
            follow(b.regs.get(r)).as_ref(),
        ) {
            (Some(x), Some(y)) if x == y => Some(x.clone()),
            // a register read from a slot that held a null on one path and a
            // value on the other: the join made that value "one count or a
            // null", and the register follows it
            (Some(x), Some(y)) if x == "null" && live(y) => Some(y.clone()),
            (Some(x), Some(y)) if y == "null" && live(x) => Some(x.clone()),
            // a register's definition dominates its uses, so one missing on
            // one side held a plain value there (a literal read from the same
            // slot). it follows the value the same way a null does.
            (Some(x), None) | (None, Some(x)) if maybe.contains(x) => Some(x.clone()),
            _ => match (a.regs.get(r), b.regs.get(r)) {
                (Some(x), Some(y)) => borrowed.get(&(x.clone(), y.clone())).cloned(),
                _ => None,
            },
        };
        if let Some(k) = merged {
            if live(&k) {
                regs.insert(r.clone(), k);
            }
        }
    }
    out.regs = regs;
    Ok(out)
}

/// A `base:offset` field with its base object renamed to its canonical key,
/// when it has one.
pub(super) fn rekey_field(key_of: &HashMap<&str, String>, field: &str) -> String {
    let (base, off) = field.rsplit_once(':').unwrap_or((field, ""));
    let base = key_of.get(base).map(String::as_str).unwrap_or(base);
    format!("{base}:{off}")
}
