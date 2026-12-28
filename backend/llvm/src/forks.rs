//! Branches whose two ways are so short that both can just run.
//!
//! In `if a < b: i = i + 1 else: j = j + 1`, a jump that goes the unexpected way
//! costs more than both additions. LLVM turns such a branch into conditional
//! moves by itself, but not when a third way leads to the same end, and after
//! `elif` one always does.

use crate::loops::Jumps;
use std::collections::{HashMap, HashSet};

/// Most lines on one way, without its store.
const MAX_WAY_LINES: usize = 3;

/// One way from a branch to where both meet.
#[derive(Clone)]
pub struct Way<'a> {
    /// the lines to run, none of which another line could notice
    pub lines: Vec<usize>,
    /// the variable set at the end and the register it is set to
    pub set: Option<(&'a str, &'a str)>,
    /// the label it goes to, and the line after it
    end: &'a str,
    after: usize,
}

/// A branch and both of its ways.
#[derive(Clone)]
pub struct Fork<'a> {
    pub ways: [Way<'a>; 2],
    /// the label where they meet, and the line after the fork
    pub end: &'a str,
    pub after: usize,
}

/// The forks of a function by the line of their branch. Only `vars` may be set:
/// another thread could see a store to a global that should not have happened.
pub fn forks<'a>(toks: &[Vec<&'a str>], jumps: &Jumps<'a>, vars: &HashSet<String>) -> HashMap<usize, Fork<'a>> {
    let branches = toks.iter().enumerate().filter(|(_, t)| t.first() == Some(&"brif"));
    let fork = |(i, t): (usize, &Vec<&'a str>)| {
        let taken = way(toks, i + 1, t[2], i, jumps, vars)?;
        let other = way(toks, taken.after, t[3], i, jumps, vars)?;
        let (end, after) = (taken.end, other.after);
        let from = jumps.from.get(end)?;
        let has_third = from.0 < i || from.1 >= after;
        (end == other.end && has_third).then_some((i, Fork { ways: [taken, other], end, after }))
    };
    branches.filter_map(fork).collect()
}

/// The way that starts at a line with its label, or `None` when it does more
/// than set one variable to a sum.
fn way<'a>(toks: &[Vec<&'a str>], start: usize, label: &str, branch: usize, jumps: &Jumps<'a>, vars: &HashSet<String>) -> Option<Way<'a>> {
    let mut code = toks.iter().enumerate().skip(start).filter(|(_, t)| t.first().is_some_and(|op| *op != "loc"));
    // a cold way, one that hardly ever runs, has a third word here
    let (_, first) = code.next()?;
    if first[..] != ["label", label] || jumps.from.get(label) != Some(&(branch, branch)) {
        return None;
    }
    let (mut lines, mut set, mut sums) = (Vec::new(), None, HashSet::new());
    for (i, t) in code {
        match t[0] {
            "jmp" => return Some(Way { lines, set, end: t[1], after: i + 1 }),
            "label" => return Some(Way { lines, set, end: t[1], after: i }),
            _ if set.is_some() => return None,
            "load" | "iconst" => lines.push(i),
            "add" | "sub" | "addnsw" | "addc" | "subc" => {
                lines.push(i);
                sums.insert(t[1]);
            }
            "store" if vars.contains(t[1]) && sums.contains(t[2]) => set = Some((t[1], t[2])),
            _ => return None,
        }
        if lines.len() > MAX_WAY_LINES {
            return None;
        }
    }
    None
}
