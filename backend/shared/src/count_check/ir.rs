//! Single-pass IR and count-mark tokenizer shared by the balance,
//! loop-borrow, and untagged-store checkers.

use super::kind_of_text;
use std::collections::{HashMap, HashSet};

pub(super) struct Func<'a> {
    pub(super) name: &'a str,
    pub(super) ret_kind: &'a str,
    pub(super) params: Vec<&'a str>,
    pub(super) kinds: HashMap<&'a str, &'a str>,
    pub(super) raw_kinds: HashMap<&'a str, &'a str>,
    pub(super) owns: HashSet<&'a str>,
    pub(super) weak_owns: HashSet<&'a str>,
    pub(super) mixed: HashSet<&'a str>,
    pub(super) borrows: Vec<(&'a str, &'a str)>,
    /// The field each `mark sets FIELD KIND` names, by the index in `body` of the
    /// store that follows it.
    pub(super) sets: HashMap<usize, &'a str>,
    /// Those of the stores above whose field holds a number or a bool.
    pub(super) plain_sets: HashSet<usize>,
    /// The kind of the elements of the list in a register, from `mark holds`.
    pub(super) holds: HashMap<&'a str, &'a str>,
    pub(super) marked: bool,
    pub(super) body: Vec<Vec<&'a str>>,
}

pub(super) struct ParsedIr<'a> {
    /// Globals named by `mark global NAME KIND`, normalized via `kind_of_text`.
    pub(super) globals: HashMap<&'a str, &'a str>,
    /// Globals declared by `global NAME ...` lines (used by `check_loop_borrows`).
    pub(super) global_decls: HashSet<&'a str>,
    /// Concrete struct and enum names declared by `struct NAME ...` lines.
    /// Any `mark kind` type outside this set (when populated) is an interface
    /// value whose dynamic destructor cannot be resolved statically by name.
    pub(super) struct_decls: HashSet<&'a str>,
    /// All declared user function names.
    pub(super) user_funcs: HashSet<&'a str>,
    /// Every token referenced by any non-`func`/non-`mark` line (used by
    /// `untagged_stores` to tell called functions from unspecialized templates).
    pub(super) named_tokens: HashSet<&'a str>,
    pub(super) funcs: Vec<Func<'a>>,
}

impl<'a> ParsedIr<'a> {
    pub(super) fn parse(lines: &[&'a str]) -> Self {
        let mut globals: HashMap<&'a str, &'a str> = HashMap::new();
        let mut global_decls: HashSet<&'a str> = HashSet::new();
        let mut struct_decls: HashSet<&'a str> = HashSet::new();
        let mut user_funcs: HashSet<&'a str> = HashSet::new();
        let mut named_tokens: HashSet<&'a str> = HashSet::new();
        let mut funcs: Vec<Func<'a>> = Vec::new();
        let mut cur: Option<Func<'a>> = None;

        for line in lines {
            let parts: Vec<&'a str> = line.split_whitespace().collect();
            let Some(&op) = parts.first() else {
                continue;
            };
            if op != "func" && op != "mark" && op != "file" && op != "func_meta" && op != "loc" {
                named_tokens.extend(parts.iter().skip(1).copied());
            }
            match op {
                "global" if parts.len() >= 2 => {
                    global_decls.insert(parts[1]);
                }
                "struct" if parts.len() >= 2 => {
                    struct_decls.insert(parts[1]);
                }
                "mark" if parts.len() >= 4 && parts[1] == "global" => {
                    globals.insert(parts[2], kind_of_text(parts[3]));
                }
                "func" if parts.len() >= 2 => {
                    if let Some(f) = cur.take() {
                        funcs.push(f);
                    }
                    user_funcs.insert(parts[1]);
                    cur = Some(Func {
                        name: parts[1],
                        ret_kind: parts.get(3).copied().unwrap_or("void"),
                        params: Vec::new(),
                        kinds: HashMap::new(),
                        raw_kinds: HashMap::new(),
                        owns: HashSet::new(),
                        weak_owns: HashSet::new(),
                        mixed: HashSet::new(),
                        borrows: Vec::new(),
                        sets: HashMap::new(),
                        plain_sets: HashSet::new(),
                        holds: HashMap::new(),
                        marked: false,
                        body: Vec::new(),
                    });
                }
                "endfunc" => {
                    if let Some(f) = cur.take() {
                        funcs.push(f);
                    }
                }
                _ => {
                    let Some(f) = cur.as_mut() else {
                        continue;
                    };
                    if op == "loc" {
                        continue;
                    }
                    if op == "mark" {
                        if parts.len() >= 3 && parts[1] == "sets" {
                            // this and `holds` say nothing about the locals, so they
                            // don't make the function one the balance rule can check
                            f.sets.insert(f.body.len(), parts[2]);
                            if matches!(parts.get(3), Some(&("int" | "float" | "bool"))) {
                                f.plain_sets.insert(f.body.len());
                            }
                        } else if parts.len() >= 4 && parts[1] == "holds" {
                            f.holds.insert(parts[2], parts[3]);
                        } else if parts.len() >= 3 {
                            f.marked = true;
                            match parts[1] {
                                // `owns` names only the family (`struct`); `kind` the type
                                "kind" if parts.len() >= 4 => {
                                    f.kinds.insert(parts[2], kind_of_text(parts[3]));
                                    f.raw_kinds.insert(parts[2], parts[3]);
                                }
                                "owns" if parts.len() >= 4 => {
                                    f.owns.insert(parts[2]);
                                    if parts[3] == "weak" {
                                        f.weak_owns.insert(parts[2]);
                                    }
                                    f.kinds.entry(parts[2]).or_insert(kind_of_text(parts[3]));
                                }
                                "mixed" => {
                                    f.mixed.insert(parts[2]);
                                }
                                "borrow" if parts.len() >= 4 => {
                                    f.borrows.push((parts[2], parts[3]));
                                }
                                _ => {}
                            }
                        }
                        continue;
                    }
                    if op == "param" && parts.len() >= 2 {
                        f.params.push(parts[1]);
                    }
                    f.body.push(parts);
                }
            }
        }
        if let Some(f) = cur.take() {
            funcs.push(f);
        }

        Self {
            globals,
            global_decls,
            struct_decls,
            user_funcs,
            named_tokens,
            funcs,
        }
    }
}

/// The registers that an instruction reads.
pub(super) fn operands<'a>(ins: &[&'a str]) -> Vec<&'a str> {
    let read: &[&str] = match ins[0] {
        "call" | "calli" if ins.len() > 5 => &ins[5..],
        "callc" if ins.len() > 4 => return [&ins[2..3], &ins[5..]].concat(),
        "salloc" if ins.len() > 4 => &ins[4..],
        "rcall" if ins.len() > 6 => &ins[6..],
        "sstore" if ins.len() > 3 => return vec![ins[1], ins[3]],
        "store" | "field" | "optval" | "optflag" | "ret2" if ins.len() > 2 => &ins[2..3],
        "concat" | "eq" | "neq" | "lt" | "gt" | "lte" | "gte" | "add" | "sub" | "mul" | "div"
            if ins.len() > 3 =>
        {
            &ins[2..4]
        }
        "concatn" | "appendn" if ins.len() > 3 => &ins[3..],
        "ret" | "brif" if ins.len() > 1 => &ins[1..2],
        _ => &[],
    };
    read.to_vec()
}
