//! Pre-lowering string concatenation, self-append, and int-part fusion passes.
//!
//! Run strictly in order: `fuse_concat_chains` -> `fuse_self_appends` -> `fuse_int_parts`.

use cranelift_module::{DataId, FuncId};
use std::collections::{HashMap, HashSet};

/// Pure string-formatting / cstring-RC runtime keys that may sit between two
/// fused concats without mutating or deallocating an earlier borrowed string
/// part. Every entry must be a real key in `runtime_functions.txt`.
pub(crate) const PURE_CONCAT_CALLS: &[&str] = &[
    "pith_cstring_release",
    "pith_cstring_retain",
    "int_to_string",
    "uint_to_string",
    "bool_to_string",
    "float_to_string",
    "float_format",
    "float_fixed",
    "fmt_float",
    "format_pad",
    "chr",
    "string_len",
    "pith_cstring_len",
    "byte_at",
    "pith_cstring_byte_at",
];

/// Whether tokenized IR instruction `q` defines numeric register `reg`.
fn inst_defines_reg(q: &[&str], reg: usize) -> bool {
    match q.first().copied() {
        None
        | Some(
            "label" | "jmp" | "brif" | "ret" | "ret2" | "store" | "sstore" | "mark" | "param"
            | "loc",
        ) => false,
        Some(op) if op.starts_with(';') || op.starts_with('#') || op.starts_with("//") => false,
        Some("rcall") => {
            q.get(1).and_then(|t| t.parse::<usize>().ok()) == Some(reg)
                || q.get(2).and_then(|t| t.parse::<usize>().ok()) == Some(reg)
        }
        _ => q.get(1).and_then(|t| t.parse::<usize>().ok()) == Some(reg),
    }
}

/// Rewrite each chain of string concatenations in a function body into one
/// `concatn dst count part...` instruction, or return `None` when the body has
/// no chain. The emitter lowers `a + b + c + d` to a concat per `+`, each
/// result released right after the next concat reads it, so a chain of n
/// parts made n - 1 strings and copied the leading parts over and over;
/// `concatn` makes one.
///
/// A concat continues a chain when its left operand is the result of an
/// earlier concat that nothing else reads: the register appears once as a
/// left operand, once in a `pith_cstring_release`, and nowhere else (a number
/// that merely looks like it, an immediate, only makes the check refuse). No
/// label, branch or return may come between the two. The chain's
/// intermediate results and their releases go away, and a release of one of
/// the chain's parts that sat inside the chain moves to just after the
/// `concatn`, so every part is still alive when it is read. A string is
/// immutable, so releasing it later changes nothing but when it is freed.
pub(in crate::ir_consumer) fn fuse_concat_chains(
    body: &[&str],
    param_names: &[String],
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
) -> Option<Vec<String>> {
    if !body.iter().any(|l| l.trim_start().starts_with("concat ")) {
        return None;
    }
    let parsed: Vec<Vec<&str>> = body.iter().map(|l| l.split_whitespace().collect()).collect();
    let is_concat = |p: &[&str]| p.len() == 4 && p[0] == "concat";
    let release_of = |p: &[&str]| -> Option<usize> {
        if p.len() == 6 && p[0] == "call" && p[2] == "pith_cstring_release" && p[4] == "1" {
            p[5].parse().ok()
        } else {
            None
        }
    };
    let mut local_vars: HashSet<&str> = param_names.iter().map(String::as_str).collect();
    for p in &parsed {
        if p.len() >= 3 && p[0] == "store" {
            local_vars.insert(p[1]);
        }
    }
    // Only pure string-formatting / cstring-RC runtime helpers can sit between
    // two fused concats without risking mutation or deallocation of an earlier
    // borrowed string part (e.g., `h.name + " " + mutate(h)` or a temporary
    // container release). Any user call, indirect call, store, or non-string
    // release acts as a fusion barrier.
    let is_pure_concat_call = |callee: &str| -> bool {
        if declared_funcs.contains_key(callee)
            || global_data.contains_key(callee)
            || local_vars.contains(callee)
        {
            return false;
        }
        PURE_CONCAT_CALLS.contains(&callee)
    };
    let is_barrier = |p: &[&str]| match p.first().copied() {
        Some(
            "label" | "brif" | "jmp" | "ret" | "ret2" | "store" | "sstore" | "rcall" | "calli"
            | "callc",
        ) => true,
        Some("call") => p.get(2).is_none_or(|callee| !is_pure_concat_call(callee)),
        _ => false,
    };

    // every token after the opcode, counted. a register's own definition and
    // its uses all show up here, and so does anything that looks like it.
    let mut mentions: HashMap<&str, usize> = HashMap::new();
    for p in &parsed {
        if p.first() == Some(&"loc") {
            continue;
        }
        for t in p.iter().skip(1) {
            *mentions.entry(t).or_insert(0) += 1;
        }
    }
    let mut concat_line: HashMap<usize, usize> = HashMap::new();
    let mut release_lines: HashMap<usize, Vec<usize>> = HashMap::new();
    for (i, p) in parsed.iter().enumerate() {
        if is_concat(p) {
            if let Ok(dst) = p[1].parse::<usize>() {
                concat_line.insert(dst, i);
            }
        }
        if let Some(reg) = release_of(p) {
            release_lines.entry(reg).or_default().push(i);
        }
    }

    // prev[i] = the line of the concat whose result line i extends.
    let mut prev: HashMap<usize, usize> = HashMap::new();
    let mut barrier_before = vec![0usize; parsed.len() + 1];
    for (i, p) in parsed.iter().enumerate() {
        barrier_before[i + 1] = barrier_before[i] + usize::from(is_barrier(p));
    }
    for (i, p) in parsed.iter().enumerate() {
        if !is_concat(p) {
            continue;
        }
        let Ok(left) = p[2].parse::<usize>() else {
            continue;
        };
        let Some(&j) = concat_line.get(&left) else {
            continue;
        };
        let released_after = release_lines.get(&left).is_some_and(|r| r.len() == 1 && r[0] > i);
        if j < i
            && mentions.get(p[2]).copied() == Some(3)
            && released_after
            && barrier_before[i] == barrier_before[j + 1]
        {
            prev.insert(i, j);
        }
    }
    if prev.is_empty() {
        return None;
    }

    let extended: HashSet<usize> = prev.values().copied().collect();
    let mut chains: Vec<(Vec<usize>, Vec<&str>, Vec<(usize, &str)>)> = Vec::new();
    for &last in prev.keys() {
        if extended.contains(&last) {
            continue; // not the end of its chain
        }
        let mut members = vec![last];
        let mut at = last;
        while let Some(&j) = prev.get(&at) {
            members.push(j);
            at = j;
        }
        members.reverse();
        let first = members[0];
        let mut parts: Vec<&str> = vec![parsed[first][2], parsed[first][3]];
        let mut part_sources: Vec<(usize, &str)> =
            vec![(first, parsed[first][2]), (first, parsed[first][3])];
        for &m in &members[1..] {
            parts.push(parsed[m][3]);
            part_sources.push((m, parsed[m][3]));
        }
        // Refuse to fuse if any part register collected at `m < last` is
        // redefined before `last` (moving its read to `last` would read the
        // overwritten value).
        let part_redefined = part_sources.iter().any(|&(m, tok)| {
            m < last
                && tok.parse::<usize>().ok().is_none_or(|reg| {
                    (m + 1..last).any(|k| inst_defines_reg(&parsed[k], reg))
                })
        });
        if part_redefined {
            continue;
        }
        chains.push((members, parts, part_sources));
    }
    // a register that is a part of two chains would have its release moved
    // by one and needed by the other, so neither of those chains is fused.
    let mut chains_of_part: HashMap<&str, usize> = HashMap::new();
    for (_, parts, _) in &chains {
        let unique: HashSet<&str> = parts.iter().copied().collect();
        for part in unique {
            *chains_of_part.entry(part).or_insert(0) += 1;
        }
    }
    chains.retain(|(_, parts, _)| parts.iter().all(|part| chains_of_part[part] == 1));
    if chains.is_empty() {
        return None;
    }

    let mut dropped = vec![false; parsed.len()];
    let mut replaced: HashMap<usize, String> = HashMap::new();
    let mut moved_after: HashMap<usize, Vec<usize>> = HashMap::new();
    for (members, parts, part_sources) in &chains {
        let first = members[0];
        let last = members[members.len() - 1];
        for &m in &members[..members.len() - 1] {
            dropped[m] = true;
            if let Ok(dst) = parsed[m][1].parse::<usize>() {
                for &r in &release_lines[&dst] {
                    dropped[r] = true;
                }
            }
        }
        let mut first_use_of_part: HashMap<usize, usize> = HashMap::new();
        for &(m, tok) in part_sources {
            if let Ok(r) = tok.parse::<usize>() {
                first_use_of_part
                    .entry(r)
                    .and_modify(|prev_m| *prev_m = (*prev_m).min(m))
                    .or_insert(m);
            }
        }
        let mut moved = Vec::new();
        for k in first + 1..last {
            if dropped[k] {
                continue;
            }
            if release_of(&parsed[k])
                .is_some_and(|r| first_use_of_part.get(&r).is_some_and(|&m| k > m))
            {
                dropped[k] = true;
                moved.push(k);
            }
        }
        moved_after.insert(last, moved);
        replaced.insert(
            last,
            format!("concatn {} {} {}", parsed[last][1], parts.len(), parts.join(" ")),
        );
    }

    let mut out = Vec::with_capacity(body.len());
    for (i, line) in body.iter().enumerate() {
        if let Some(fused) = replaced.get(&i) {
            out.push(fused.clone());
            for &k in &moved_after[&i] {
                out.push(body[k].to_string());
            }
        } else if !dropped[i] {
            out.push(line.to_string());
        }
    }
    Some(out)
}

/// Rewrite `s = s + ...` on a local into `appendn dst count base part...`,
/// so the string grows in place while the local holds its only count. The
/// emitter lowers that assignment as a load of the old value (O), a second
/// load as the concat's left operand (A), the concat or concatn into D, a
/// release of O, and `store V D`. The release is the evidence that V owns a
/// count; the rewrite hands that count to `pith_cstring_append_many` instead
/// and drops the release. It applies only when, from the first of the two
/// loads to the store, nothing else loads or stores V and no label, branch
/// or return intervenes; O, A and D have no other use; and V is not a global
/// (`__g_`), which another task may be reading.
pub(in crate::ir_consumer) fn fuse_self_appends(
    body: &[&str],
    global_data: &HashMap<String, DataId>,
) -> Option<Vec<String>> {
    if !body.iter().any(|l| {
        let t = l.trim_start();
        t.starts_with("concat ") || t.starts_with("concatn ")
    }) {
        return None;
    }
    let parsed: Vec<Vec<&str>> = body.iter().map(|l| l.split_whitespace().collect()).collect();
    let is_join = |p: &[&str]| (p.len() == 4 && p[0] == "concat") || (p.len() >= 5 && p[0] == "concatn");
    let mut mentions: HashMap<&str, usize> = HashMap::new();
    let mut load_of: HashMap<&str, (usize, &str)> = HashMap::new();
    let mut join_line: HashMap<&str, usize> = HashMap::new();
    let mut release_line: HashMap<&str, usize> = HashMap::new();
    for (i, p) in parsed.iter().enumerate() {
        if p.first() == Some(&"loc") {
            continue;
        }
        for t in p.iter().skip(1) {
            *mentions.entry(t).or_insert(0) += 1;
        }
        if p.len() == 3 && p[0] == "load" {
            load_of.insert(p[1], (i, p[2]));
        } else if is_join(p) {
            join_line.insert(p[1], i);
        } else if p.len() == 6 && p[0] == "call" && p[2] == "pith_cstring_release" && p[4] == "1" {
            release_line.insert(p[5], i);
        }
    }
    let once = |r: &str| mentions.get(r).copied() == Some(2);

    let mut dropped = vec![false; parsed.len()];
    let mut replaced: HashMap<usize, String> = HashMap::new();
    for (k, p) in parsed.iter().enumerate() {
        if p.len() != 3
            || p[0] != "store"
            || p[1].starts_with("__g_")
            || global_data.contains_key(p[1])
        {
            continue;
        }
        let (var, dst) = (p[1], p[2]);
        let Some(&c) = join_line.get(dst) else { continue };
        let join = &parsed[c];
        let (base, rest) = if join[0] == "concat" {
            (join[2], &join[3..])
        } else {
            (join[3], &join[4..])
        };
        let Some(&(a, a_var)) = load_of.get(base) else { continue };
        if a_var != var || a > c || !once(dst) || !once(base) {
            continue;
        }
        // The release of the old value may sit either between the join and the
        // store (`(c + 1..k)`) or right after the store (`k + 1..`, since the
        // emitter stores the new value before releasing the old one so re-entrant
        // destructors never observe a dying slot). In the post-store case the
        // old value must have been loaded BEFORE `store var dst` (`o < k`) and
        // nothing besides pure `pith_cstring_release` / `mark` may sit between
        // `k` and `r`.
        let is_old_release = |r: usize| -> Option<(usize, usize)> {
            let rp = &parsed[r];
            let is_release =
                rp.len() == 6 && rp[0] == "call" && rp[2] == "pith_cstring_release" && rp[4] == "1";
            let reg = if is_release { rp[5] } else { return None };
            match load_of.get(reg) {
                Some(&(o, v))
                    if v == var
                        && o < k
                        && once(reg)
                        && release_line.get(reg) == Some(&r) =>
                {
                    Some((o, r))
                }
                _ => None,
            }
        };
        let old = (c + 1..k).find_map(is_old_release).or_else(|| {
            let mut idx = k + 1;
            while idx < parsed.len() {
                if let Some(found) = is_old_release(idx) {
                    return Some(found);
                }
                let q = &parsed[idx];
                let is_cstr_release = q.len() == 6
                    && q[0] == "call"
                    && q[2] == "pith_cstring_release"
                    && q[4] == "1";
                let is_mark = matches!(q.first(), Some(&"mark" | &"loc"));
                if !is_cstr_release && !is_mark {
                    break;
                }
                idx += 1;
            }
            None
        });
        let Some((o, r)) = old else { continue };
        let start = o.min(a);
        let end = k.max(r);
        let clean = (start..=end).all(|i| {
            let q = &parsed[i];
            let barrier = matches!(q.first(), Some(&"label" | &"brif" | &"jmp" | &"ret" | &"ret2"));
            let stores_var = i != k && q.len() == 3 && q[0] == "store" && q[1] == var;
            let loads_var = q.len() == 3 && q[0] == "load" && q[2] == var && i != o && i != a;
            // Between the join (`c`) and `end`, `appendn` has already
            // consumed/mutated `base` (`var`'s old value). Only the store (`k`),
            // the dead old-value load (`o`), its dropped release (`r`), pure
            // string-temporary releases (`pith_cstring_release`), and count
            // `mark`s may sit in `(c + 1..=end)`: any other call,
            // `callc`/`calli`/`rcall`, or `sstore` could observe a borrowed
            // alias of old `var` or unwind via `isolate_call` before `store`.
            let post_join_unsafe = if i > c && i != k && i != r && i != o {
                let is_cstr_release = q.len() == 6
                    && q[0] == "call"
                    && q[2] == "pith_cstring_release"
                    && q[4] == "1";
                let is_mark = matches!(q.first(), Some(&"mark" | &"loc"));
                !is_cstr_release && !is_mark
            } else {
                false
            };
            !barrier && !stores_var && !loads_var && !post_join_unsafe
        });
        if !clean {
            continue;
        }
        dropped[r] = true;
        replaced.insert(c, format!("appendn {} {} {} {}", dst, rest.len(), base, rest.join(" ")));
    }
    if replaced.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(body.len());
    for (i, line) in body.iter().enumerate() {
        if let Some(rewritten) = replaced.get(&i) {
            out.push(rewritten.clone());
        } else if !dropped[i] {
            out.push(line.to_string());
        }
    }
    Some(out)
}


/// Fold `n.to_string()` into the join that reads it, so `"id=" + n.to_string()`
/// and `"id={n}"` write the number straight into the joined string instead of
/// making a string for it first. The emitter lowers the conversion as
/// `call R int_to_string string 1 X`, uses R as one part of a `concat`, and
/// releases R afterwards. When R has no other mention and no label, branch or
/// return sits between its definition and its release, the conversion and the
/// release go away and the join takes X itself, marked as an Int in the count
/// word (`pith_runtime::JOIN_INT_SHIFT`). A plain `concat` becomes a
/// two-part `concatn`. A join of more parts than one runtime call takes is
/// left alone, since the Int bits describe a single call.
pub(in crate::ir_consumer) fn fuse_int_parts(
    body: &[&str],
    param_names: &[String],
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
) -> Option<Vec<String>> {
    if declared_funcs.contains_key("int_to_string")
        || global_data.contains_key("int_to_string")
        || param_names.iter().any(|n| n == "int_to_string")
    {
        return None;
    }
    if !body.iter().any(|l| l.contains("int_to_string"))
        || !body.iter().any(|l| {
            let t = l.trim_start();
            t.starts_with("concat ") || t.starts_with("concatn ") || t.starts_with("appendn ")
        })
    {
        return None;
    }
    let parsed: Vec<Vec<&str>> = body.iter().map(|l| l.split_whitespace().collect()).collect();
    if parsed
        .iter()
        .any(|p| p.len() >= 3 && p[0] == "store" && p[1] == "int_to_string")
    {
        return None;
    }
    // R -> (line of its definition, X)
    let mut made: HashMap<&str, (usize, &str)> = HashMap::new();
    for (i, p) in parsed.iter().enumerate() {
        if p.len() == 6 && p[0] == "call" && p[2] == "int_to_string" && p[4] == "1" && p[5].parse::<usize>().is_ok() {
            made.insert(p[1], (i, p[5]));
        }
    }
    if made.is_empty() {
        return None;
    }
    let mut mentions: HashMap<&str, usize> = HashMap::new();
    let mut release_lines: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut barriers_before = vec![0usize; parsed.len() + 1];
    for (i, p) in parsed.iter().enumerate() {
        if p.first() != Some(&"loc") {
            for t in p.iter().skip(1) {
                *mentions.entry(t).or_insert(0) += 1;
            }
        }
        if p.len() == 6 && p[0] == "call" && p[2] == "pith_cstring_release" && p[4] == "1" {
            release_lines.entry(p[5]).or_default().push(i);
        }
        let barrier = matches!(p.first(), Some(&"label" | &"brif" | &"jmp" | &"ret" | &"ret2"));
        barriers_before[i + 1] = barriers_before[i] + usize::from(barrier);
    }

    let mut dropped = vec![false; parsed.len()];
    let mut replaced: HashMap<usize, String> = HashMap::new();
    for (j, p) in parsed.iter().enumerate() {
        // (the tokens before the parts, the parts, the most one call takes)
        let (head, parts, max) = match p.first() {
            Some(&"concat") if p.len() == 4 => (vec!["concatn", p[1]], &p[2..], pith_runtime::CONCAT_MANY_MAX),
            Some(&"concatn") if p.len() >= 5 => (vec!["concatn", p[1]], &p[3..], pith_runtime::CONCAT_MANY_MAX),
            Some(&"appendn") if p.len() >= 5 => (vec!["appendn", p[1]], &p[4..], pith_runtime::APPEND_MANY_MAX),
            _ => continue,
        };
        if parts.len() > max {
            continue;
        }
        let mut ints = 0usize;
        let mut joined: Vec<&str> = parts.to_vec();
        for (i, part) in parts.iter().enumerate() {
            let Some(&(made_at, number)) = made.get(part) else { continue };
            let Some(&[released_at]) = release_lines.get(part).map(Vec::as_slice) else { continue };
            let number_redefined = number.parse::<usize>().ok().is_none_or(|reg| {
                (made_at + 1..j).any(|k| inst_defines_reg(&parsed[k], reg))
            });
            if made_at < j
                && j < released_at
                && !number_redefined
                && mentions.get(part).copied() == Some(3)
                && barriers_before[released_at] == barriers_before[made_at]
            {
                ints |= 1 << i;
                joined[i] = number;
                dropped[made_at] = true;
                dropped[released_at] = true;
            }
        }
        if ints == 0 {
            continue;
        }
        let count = parts.len() | ints << pith_runtime::JOIN_INT_SHIFT;
        let base = if head[0] == "appendn" { format!(" {}", p[3]) } else { String::new() };
        replaced.insert(j, format!("{} {} {}{} {}", head[0], head[1], count, base, joined.join(" ")));
    }
    if replaced.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(body.len());
    for (i, line) in body.iter().enumerate() {
        if let Some(rewritten) = replaced.get(&i) {
            out.push(rewritten.clone());
        } else if !dropped[i] {
            out.push(line.to_string());
        }
    }
    Some(out)
}

/// The Int bits of a `concatn` or `appendn` count word, already shifted into
/// place for the runtime call. `fuse_int_parts` sets them only on a join of
/// at most `max` parts, so a longer join's word is a plain part count: 256
/// parts would otherwise read as Int bit 0 set and print the first part of
/// every call as a number.
pub(in crate::ir_consumer) fn join_int_bits(count_word: &str, parts: usize, max: usize) -> i64 {
    if parts > max {
        return 0;
    }
    let word = count_word.parse::<i64>().unwrap_or(0);
    word >> pith_runtime::JOIN_INT_SHIFT << pith_runtime::JOIN_INT_SHIFT
}

/// Count textual numeric register mentions across tokenized IR instructions and
/// collect locally stored variable names (used to reject shadowed builtins).
fn collect_locals_and_mentions<'a>(
    parsed: &[Vec<&'a str>],
    param_names: &'a [String],
) -> (HashSet<&'a str>, HashMap<&'a str, usize>) {
    let mut local_vars: HashSet<&'a str> = param_names.iter().map(String::as_str).collect();
    let mut mentions: HashMap<&'a str, usize> = HashMap::new();
    fn count_reg<'a>(mentions: &mut HashMap<&'a str, usize>, tok: &'a str) {
        if !tok.is_empty() && tok.bytes().all(|b| b.is_ascii_digit()) {
            *mentions.entry(tok).or_insert(0) += 1;
        }
    }
    for p in parsed {
        if p.is_empty() || p[0].starts_with(';') || p[0].starts_with('#') || p[0] == "loc" {
            continue;
        }
        if p.len() >= 3 && p[0] == "store" {
            local_vars.insert(p[1]);
        }
        match p[0] {
            "iconst" | "fconst" | "sconst" | "load" | "salloc" | "brif" => {
                if let Some(&t) = p.get(1) {
                    count_reg(&mut mentions, t);
                }
            }
            "store" => {
                if let Some(&t) = p.get(2) {
                    count_reg(&mut mentions, t);
                }
            }
            "field" => {
                if let Some(&t) = p.get(1) {
                    count_reg(&mut mentions, t);
                }
                if let Some(&t) = p.get(2) {
                    count_reg(&mut mentions, t);
                }
            }
            "sstore" => {
                if let Some(&t) = p.get(1) {
                    count_reg(&mut mentions, t);
                }
                if let Some(&t) = p.get(3) {
                    count_reg(&mut mentions, t);
                }
            }
            "call" => {
                if let Some(&t) = p.get(1) {
                    count_reg(&mut mentions, t);
                }
                if p.len() > 5 {
                    for &t in &p[5..] {
                        count_reg(&mut mentions, t);
                    }
                }
            }
            "rcall" => {
                if let Some(&t) = p.get(1) {
                    count_reg(&mut mentions, t);
                }
                if let Some(&t) = p.get(2) {
                    count_reg(&mut mentions, t);
                }
                if p.len() > 6 {
                    for &t in &p[6..] {
                        count_reg(&mut mentions, t);
                    }
                }
            }
            "callc" => {
                if let Some(&t) = p.get(1) {
                    count_reg(&mut mentions, t);
                }
                if let Some(&t) = p.get(2) {
                    count_reg(&mut mentions, t);
                }
                if p.len() > 5 {
                    for &t in &p[5..] {
                        count_reg(&mut mentions, t);
                    }
                }
            }
            "label" | "jmp" => {}
            _ => {
                for &t in p.iter().skip(1) {
                    count_reg(&mut mentions, t);
                }
            }
        }
    }
    (local_vars, mentions)
}

fn next_real_insn(parsed: &[Vec<&str>], mut idx: usize) -> Option<usize> {
    while idx < parsed.len() {
        let p = &parsed[idx];
        if !p.is_empty() && !p[0].starts_with(';') && !p[0].starts_with('#') && p[0] != "loc" {
            return Some(idx);
        }
        idx += 1;
    }
    None
}

/// Fuse temporary `s.substring(a, b)`, `buf.string()`, or `bytes.slice(b, a, e)`
/// allocations passed immediately into a map lookup/contains/remove and released
/// on the very next instruction.
///
/// Rewrites:
/// - `pith_cstring_substring(s, a, b)` + `map_get_opt`/`contains_key`/`map_remove` + `pith_cstring_release(k)`
///   -> `pith_map_{get_cstr_substr_opt,contains_cstr_substr,remove_cstr_substr}(m, s, a, b)`
/// - `byte_buffer_string(h)` (or `ByteBuffer.string(buf)`) + `map_get_opt`/`contains_key`/`map_remove` + `pith_cstring_release(k)`
///   -> `[field k buf off int handle;]` `pith_map_{get_cstr_buf_opt,contains_cstr_buf,remove_cstr_buf}(m, h)`
/// - `bytes_slice(b, a, e)` (or `bytes.slice(b, a, e)`) + `map_get_bkey_opt`/`map_contains_bkey`/`map_remove_bkey` + `pith_bytes_release(k)`
///   -> `pith_map_{get_bkey_slice_opt,contains_bkey_slice,remove_bkey_slice}(m, b, a, e)`
///
/// Preserves exact UTF-8 split validation, clamping, key-flavor checks,
/// displaced-value releases, and optional-tuple virtualization (`opt_getter_pair`).
pub(in crate::ir_consumer) fn fuse_map_key_lookups(
    body: &[&str],
    param_names: &[String],
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
    buf_string_aliases: &HashMap<String, i32>,
    bytes_slice_aliases: &HashSet<String>,
) -> Option<Vec<String>> {
    if !body.iter().any(|l| {
        l.contains("map_get_opt")
            || l.contains("contains_key")
            || l.contains("map_remove")
            || l.contains("map_get_bkey_opt")
            || l.contains("map_contains_bkey")
    }) {
        return None;
    }
    let parsed: Vec<Vec<&str>> = body.iter().map(|l| l.split_whitespace().collect()).collect();
    let (local_vars, mentions) = collect_locals_and_mentions(&parsed, param_names);
    let unshadowed = |name: &str| {
        !declared_funcs.contains_key(name)
            && !global_data.contains_key(name)
            && !local_vars.contains(name)
    };
    let can_fuse_cstr = unshadowed("pith_cstring_release");
    let can_fuse_bytes = unshadowed("pith_bytes_release");
    if !can_fuse_cstr && !can_fuse_bytes {
        return None;
    }

    enum KeyProducer<'a> {
        Substr { s: &'a str, a: &'a str, b: &'a str },
        BufDirect { h: &'a str },
        BufWrapper { buf: &'a str, offset: i32 },
        BytesSlice { b: &'a str, a: &'a str, e: &'a str },
    }

    let mut dropped = vec![false; body.len()];
    let mut replaced: HashMap<usize, String> = HashMap::new();

    for i in 0..parsed.len() {
        if dropped[i] || replaced.contains_key(&i) {
            continue;
        }
        let p = &parsed[i];
        if p.len() < 6 || p[0] != "call" || !p[1].bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let key_reg = p[1];
        let producer = if can_fuse_cstr
            && p.len() == 8
            && p[2] == "pith_cstring_substring"
            && p[4] == "3"
            && unshadowed("pith_cstring_substring")
        {
            if p[5] == key_reg || p[6] == key_reg || p[7] == key_reg {
                continue;
            }
            KeyProducer::Substr {
                s: p[5],
                a: p[6],
                b: p[7],
            }
        } else if can_fuse_cstr
            && p.len() == 6
            && matches!(p[2], "byte_buffer_string" | "pith_byte_buffer_string")
            && p[4] == "1"
            && unshadowed(p[2])
        {
            if p[5] == key_reg {
                continue;
            }
            KeyProducer::BufDirect { h: p[5] }
        } else if can_fuse_cstr && p.len() == 6 && p[4] == "1" {
            let Some(&offset) = buf_string_aliases.get(p[2]) else {
                continue;
            };
            if local_vars.contains(p[2]) || global_data.contains_key(p[2]) || p[5] == key_reg {
                continue;
            }
            KeyProducer::BufWrapper {
                buf: p[5],
                offset,
            }
        } else if can_fuse_bytes
            && p.len() == 8
            && p[4] == "3"
            && ((matches!(p[2], "bytes_slice" | "pith_bytes_slice") && unshadowed(p[2]))
                || (bytes_slice_aliases.contains(p[2])
                    && !local_vars.contains(p[2])
                    && !global_data.contains_key(p[2])))
        {
            if p[5] == key_reg || p[6] == key_reg || p[7] == key_reg {
                continue;
            }
            KeyProducer::BytesSlice {
                b: p[5],
                a: p[6],
                e: p[7],
            }
        } else {
            continue;
        };

        let Some(j) = next_real_insn(&parsed, i + 1) else {
            continue;
        };
        let q = &parsed[j];
        if q.len() != 7 || q[0] != "call" || q[4] != "2" || q[6] != key_reg {
            continue;
        }
        let lookup_fn = q[2];
        if !unshadowed(lookup_fn) {
            continue;
        }
        let res_reg = q[1];
        let retkind = q[3];
        let map_reg = q[5];
        if map_reg == key_reg || res_reg == key_reg {
            continue;
        }

        let is_bytes_producer = matches!(producer, KeyProducer::BytesSlice { .. });
        let expected_release = if is_bytes_producer {
            if !matches!(
                lookup_fn,
                "map_get_bkey_opt" | "map_contains_bkey" | "map_remove_bkey"
            ) {
                continue;
            }
            "pith_bytes_release"
        } else {
            if !matches!(
                lookup_fn,
                "map_get_opt" | "contains_key" | "map_contains_key" | "map_remove"
            ) {
                continue;
            }
            "pith_cstring_release"
        };

        let Some(k) = next_real_insn(&parsed, j + 1) else {
            continue;
        };
        let r = &parsed[k];
        if r.len() != 6
            || r[0] != "call"
            || r[2] != expected_release
            || r[4] != "1"
            || r[5] != key_reg
        {
            continue;
        }
        let rel_reg = r[1];
        if rel_reg == key_reg || rel_reg == res_reg {
            continue;
        }
        if mentions.get(key_reg).copied() != Some(3) || mentions.get(rel_reg).copied() != Some(1) {
            continue;
        }

        match producer {
            KeyProducer::Substr { s, a, b } => {
                let fused = match lookup_fn {
                    "map_get_opt" => "pith_map_get_cstr_substr_opt",
                    "map_remove" => "pith_map_remove_cstr_substr",
                    _ => "pith_map_contains_cstr_substr",
                };
                dropped[i] = true;
                dropped[k] = true;
                replaced.insert(
                    j,
                    format!("call {res_reg} {fused} {retkind} 4 {map_reg} {s} {a} {b}"),
                );
            }
            KeyProducer::BufDirect { h } => {
                let fused = match lookup_fn {
                    "map_get_opt" => "pith_map_get_cstr_buf_opt",
                    "map_remove" => "pith_map_remove_cstr_buf",
                    _ => "pith_map_contains_cstr_buf",
                };
                dropped[i] = true;
                dropped[k] = true;
                replaced.insert(
                    j,
                    format!("call {res_reg} {fused} {retkind} 2 {map_reg} {h}"),
                );
            }
            KeyProducer::BufWrapper { buf, offset } => {
                let fused = match lookup_fn {
                    "map_get_opt" => "pith_map_get_cstr_buf_opt",
                    "map_remove" => "pith_map_remove_cstr_buf",
                    _ => "pith_map_contains_cstr_buf",
                };
                replaced.insert(i, format!("field {key_reg} {buf} {offset} int handle"));
                dropped[k] = true;
                replaced.insert(
                    j,
                    format!("call {res_reg} {fused} {retkind} 2 {map_reg} {key_reg}"),
                );
            }
            KeyProducer::BytesSlice { b, a, e } => {
                let fused = match lookup_fn {
                    "map_get_bkey_opt" => "pith_map_get_bkey_slice_opt",
                    "map_remove_bkey" => "pith_map_remove_bkey_slice",
                    _ => "pith_map_contains_bkey_slice",
                };
                dropped[i] = true;
                dropped[k] = true;
                replaced.insert(
                    j,
                    format!("call {res_reg} {fused} {retkind} 4 {map_reg} {b} {a} {e}"),
                );
            }
        }
    }

    if replaced.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(body.len());
    for (i, line) in body.iter().enumerate() {
        if let Some(rewritten) = replaced.get(&i) {
            out.push(rewritten.clone());
        } else if !dropped[i] {
            out.push(line.to_string());
        }
    }
    Some(out)
}

/// Fuse temporary allocations around `ByteBuffer` I/O:
///
/// 1. `out.write_string_utf8(n.to_string())` (or direct `byte_buffer_write_string_utf8`)
///    with single-use `int_to_string(n)` immediately released afterward:
///    -> `[field tmp out off int handle;]` `rcall ok val pith_byte_buffer_write_int int 2 h n`
/// 2. `tcp.write_all_bytes(fd, out.bytes())` (with single-use `out.bytes()`
///    immediately released afterward):
///    -> `[field tmp out off int handle;]` `rcall ok val pith_tcp_write_all_buf int 2 fd h`
pub(in crate::ir_consumer) fn fuse_buffer_io(
    body: &[&str],
    param_names: &[String],
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
    buf_write_str_aliases: &HashMap<String, i32>,
    buf_bytes_aliases: &HashMap<String, i32>,
    tcp_write_all_aliases: &HashSet<String>,
) -> Option<Vec<String>> {
    let has_int_write = body.iter().any(|l| l.contains("int_to_string"));
    let has_tcp_buf = !tcp_write_all_aliases.is_empty()
        && body
            .iter()
            .any(|l| tcp_write_all_aliases.iter().any(|name| l.contains(name.as_str())));
    if !has_int_write && !has_tcp_buf {
        return None;
    }

    let parsed: Vec<Vec<&str>> = body.iter().map(|l| l.split_whitespace().collect()).collect();
    let (local_vars, mentions) = collect_locals_and_mentions(&parsed, param_names);
    let unshadowed = |name: &str| {
        !declared_funcs.contains_key(name)
            && !global_data.contains_key(name)
            && !local_vars.contains(name)
    };
    let can_fuse_int = has_int_write
        && unshadowed("int_to_string")
        && unshadowed("pith_cstring_release")
        && unshadowed("pith_byte_buffer_write_int");
    let can_fuse_tcp = has_tcp_buf
        && unshadowed("pith_bytes_release")
        && unshadowed("pith_tcp_write_all_buf");
    if !can_fuse_int && !can_fuse_tcp {
        return None;
    }

    let mut dropped = vec![false; body.len()];
    let mut replaced: HashMap<usize, String> = HashMap::new();

    for i in 0..parsed.len() {
        if dropped[i] || replaced.contains_key(&i) {
            continue;
        }
        let p = &parsed[i];
        if p.len() != 6 || p[0] != "call" || p[4] != "1" || !p[1].bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let tmp_reg = p[1];
        let src_reg = p[5];
        if src_reg == tmp_reg {
            continue;
        }

        // Pattern 1: int_to_string(n) -> ByteBuffer.write_string_utf8(out, tmp) -> pith_cstring_release(tmp)
        if can_fuse_int && p[2] == "int_to_string" {
            let Some(j) = next_real_insn(&parsed, i + 1) else {
                continue;
            };
            let q = &parsed[j];
            if q.len() != 8 || q[0] != "rcall" || q[5] != "2" || q[7] != tmp_reg {
                continue;
            }
            let ok_reg = q[1];
            let val_reg = q[2];
            let callee = q[3];
            let retkind = q[4];
            let target_reg = q[6];
            if target_reg == tmp_reg || ok_reg == tmp_reg || val_reg == tmp_reg {
                continue;
            }
            let wrapper_off = if matches!(
                callee,
                "byte_buffer_write_string_utf8" | "pith_byte_buffer_write_string_utf8"
            ) && unshadowed(callee)
            {
                None
            } else if let Some(&off) = buf_write_str_aliases.get(callee) {
                if local_vars.contains(callee) || global_data.contains_key(callee) {
                    continue;
                }
                Some(off)
            } else {
                continue;
            };

            let Some(k) = next_real_insn(&parsed, j + 1) else {
                continue;
            };
            let r = &parsed[k];
            if r.len() != 6
                || r[0] != "call"
                || r[2] != "pith_cstring_release"
                || r[4] != "1"
                || r[5] != tmp_reg
            {
                continue;
            }
            let rel_reg = r[1];
            if rel_reg == tmp_reg || rel_reg == ok_reg || rel_reg == val_reg {
                continue;
            }
            if mentions.get(tmp_reg).copied() != Some(3)
                || mentions.get(rel_reg).copied() != Some(1)
            {
                continue;
            }

            if let Some(off) = wrapper_off {
                replaced.insert(i, format!("field {tmp_reg} {target_reg} {off} int handle"));
                replaced.insert(
                    j,
                    format!("rcall {ok_reg} {val_reg} pith_byte_buffer_write_int {retkind} 2 {tmp_reg} {src_reg}"),
                );
            } else {
                dropped[i] = true;
                replaced.insert(
                    j,
                    format!("rcall {ok_reg} {val_reg} pith_byte_buffer_write_int {retkind} 2 {target_reg} {src_reg}"),
                );
            }
            dropped[k] = true;
            continue;
        }

        // Pattern 2: buf.bytes() -> tcp.write_all_bytes(fd, tmp) -> pith_bytes_release(tmp)
        if can_fuse_tcp {
            let wrapper_off = if matches!(p[2], "byte_buffer_bytes" | "pith_byte_buffer_bytes")
                && unshadowed(p[2])
            {
                None
            } else if let Some(&off) = buf_bytes_aliases.get(p[2]) {
                if local_vars.contains(p[2]) || global_data.contains_key(p[2]) {
                    continue;
                }
                Some(off)
            } else {
                continue;
            };

            let Some(j) = next_real_insn(&parsed, i + 1) else {
                continue;
            };
            let q = &parsed[j];
            if q.len() != 8 || q[0] != "rcall" || q[5] != "2" || q[7] != tmp_reg {
                continue;
            }
            let ok_reg = q[1];
            let val_reg = q[2];
            let callee = q[3];
            let retkind = q[4];
            let fd_reg = q[6];
            if !tcp_write_all_aliases.contains(callee)
                || local_vars.contains(callee)
                || global_data.contains_key(callee)
            {
                continue;
            }
            if fd_reg == tmp_reg || ok_reg == tmp_reg || val_reg == tmp_reg {
                continue;
            }

            let Some(k) = next_real_insn(&parsed, j + 1) else {
                continue;
            };
            let r = &parsed[k];
            if r.len() != 6
                || r[0] != "call"
                || r[2] != "pith_bytes_release"
                || r[4] != "1"
                || r[5] != tmp_reg
            {
                continue;
            }
            let rel_reg = r[1];
            if rel_reg == tmp_reg || rel_reg == ok_reg || rel_reg == val_reg {
                continue;
            }
            if mentions.get(tmp_reg).copied() != Some(3)
                || mentions.get(rel_reg).copied() != Some(1)
            {
                continue;
            }

            if let Some(off) = wrapper_off {
                replaced.insert(i, format!("field {tmp_reg} {src_reg} {off} int handle"));
                replaced.insert(
                    j,
                    format!("rcall {ok_reg} {val_reg} pith_tcp_write_all_buf {retkind} 2 {fd_reg} {tmp_reg}"),
                );
            } else {
                dropped[i] = true;
                replaced.insert(
                    j,
                    format!("rcall {ok_reg} {val_reg} pith_tcp_write_all_buf {retkind} 2 {fd_reg} {src_reg}"),
                );
            }
            dropped[k] = true;
        }
    }

    if replaced.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(body.len());
    for (i, line) in body.iter().enumerate() {
        if let Some(rewritten) = replaced.get(&i) {
            out.push(rewritten.clone());
        } else if !dropped[i] {
            out.push(line.to_string());
        }
    }
    Some(out)
}

