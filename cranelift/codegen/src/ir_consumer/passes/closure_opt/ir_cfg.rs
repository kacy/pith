//! Shared Pith IR instruction classification, basic-block CFG, dominator
//! bitsets, and per-function value/variable index used by closure optimization
//! sub-passes.

use cranelift_module::DataId;
use std::collections::{HashMap, HashSet};

/// Maximum basic blocks for full iterative CFG dominator / must-analysis.
pub(super) const MAX_CFG_BLOCKS: usize = 512;

/// Maximum number of inline closure env slots (`PITH_CLOSURE_ENV_SLOTS`).
pub(super) const MAX_STACK_ENV_SLOTS: i64 = pith_runtime::abi::PITH_CLOSURE_ENV_SLOTS as i64;

pub(super) fn is_comment_or_meta(op: &str) -> bool {
    op.starts_with(';') || op.starts_with('#') || op.starts_with("//") || op == "loc" || op == "mark"
}

pub(super) fn is_global_var(name: &str, global_data: &HashMap<String, DataId>) -> bool {
    global_data.contains_key(name) || name.starts_with("__g_")
}

/// Zero-allocation representation of register-use token indices in a Pith IR
/// instruction.
#[derive(Clone, Copy)]
pub(super) enum RegUses {
    Empty,
    One(usize),
    Two(usize, usize),
    Range(usize, usize),
    /// Indirect calls (`callc` / `calli`): closure/interface reg plus arg range.
    TargetAndRange(usize, usize, usize),
}

pub(super) struct RegUsesIter {
    first: Option<usize>,
    range_start: usize,
    range_end: usize,
}

impl RegUses {
    pub(super) fn iter(self) -> RegUsesIter {
        match self {
            Self::Empty => RegUsesIter {
                first: None,
                range_start: 0,
                range_end: 0,
            },
            Self::One(a) => RegUsesIter {
                first: Some(a),
                range_start: 0,
                range_end: 0,
            },
            Self::Two(a, b) => RegUsesIter {
                first: Some(a),
                range_start: b,
                range_end: b + 1,
            },
            Self::Range(start, end) => RegUsesIter {
                first: None,
                range_start: start,
                range_end: end,
            },
            Self::TargetAndRange(target, start, end) => RegUsesIter {
                first: Some(target),
                range_start: start,
                range_end: end,
            },
        }
    }
}

impl Iterator for RegUsesIter {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        if let Some(first) = self.first.take() {
            return Some(first);
        }
        if self.range_start < self.range_end {
            let idx = self.range_start;
            self.range_start += 1;
            Some(idx)
        } else {
            None
        }
    }
}

/// Exact register definition positions (token indices) for a Pith IR instruction.
pub(super) fn inst_reg_def_indices(parts: &[&str]) -> &'static [usize] {
    let Some(&op) = parts.first() else {
        return &[];
    };
    if is_comment_or_meta(op) {
        return &[];
    }
    match op {
        "label" | "jmp" | "brif" | "ret" | "ret2" | "store" | "sstore" | "param" => &[],
        "rcall" => &[1, 2],
        "iconst" | "fconst" | "strref" | "funcref" | "closure_ref" | "closure_stack"
        | "tuple_stack" | "load" | "bnot" | "optflag" | "optval" | "field" | "band" | "bor"
        | "bxor" | "shl" | "shr" | "rotl32" | "rotr32" | "rotl64" | "rotr64" | "and" | "or"
        | "fadd" | "fsub" | "fmul" | "fdiv" | "feq" | "fneq" | "flt" | "fgt" | "flte" | "fgte"
        | "add"
        | "sub" | "mul" | "div" | "mod" | "addc" | "subc" | "mulc" | "uaddc" | "usubc"
        | "umulc" | "addnsw" | "udiv" | "urem" | "ult" | "ugt" | "ulte" | "ugte" | "eq" | "neq"
        | "lt" | "gt" | "lte" | "gte" | "concat" | "concatn" | "appendn" | "salloc" | "call"
        | "callc" | "calli" => &[1],
        _ => &[],
    }
}

/// Exact register use positions (token indices) for a Pith IR instruction.
/// Returns `None` if the opcode is unrecognized or malformed.
pub(super) fn inst_reg_use_indices(parts: &[&str]) -> Option<RegUses> {
    let Some(&op) = parts.first() else {
        return Some(RegUses::Empty);
    };
    if is_comment_or_meta(op) {
        return Some(RegUses::Empty);
    }
    match op {
        "label" | "jmp" | "param" | "iconst" | "fconst" | "strref" | "funcref" | "closure_ref"
        | "closure_stack" | "tuple_stack" | "load" => Some(RegUses::Empty),
        "brif" if parts.len() >= 4 => Some(RegUses::One(1)),
        "ret" if parts.len() >= 2 => Some(RegUses::One(1)),
        "ret2" if parts.len() >= 3 => Some(RegUses::Two(1, 2)),
        "store" if parts.len() >= 3 => Some(RegUses::One(2)),
        "sstore" if parts.len() >= 4 => Some(RegUses::Two(1, 3)),
        "bnot" | "optflag" if parts.len() >= 3 => Some(RegUses::One(2)),
        "optval" if parts.len() == 5 => Some(RegUses::One(2)),
        "field" if parts.len() >= 4 => Some(RegUses::One(2)),
        "band" | "bor" | "bxor" | "shl" | "shr" | "rotl32" | "rotr32" | "rotl64" | "rotr64"
        | "and" | "or" | "fadd" | "fsub" | "fmul" | "fdiv" | "feq" | "fneq" | "flt" | "fgt"
        | "flte" | "fgte" | "add" | "sub" | "mul" | "div" | "mod" | "addc" | "subc" | "mulc"
        | "uaddc" | "usubc" | "umulc" | "addnsw" | "udiv" | "urem" | "ult" | "ugt" | "ulte"
        | "ugte" | "eq" | "neq" | "lt" | "gt" | "lte" | "gte" | "concat"
            if parts.len() >= 4 =>
        {
            Some(RegUses::Two(2, 3))
        }
        "concatn" if parts.len() >= 4 => Some(RegUses::Range(3, parts.len())),
        "appendn" if parts.len() >= 5 => Some(RegUses::Range(3, parts.len())),
        "salloc" if parts.len() >= 4 => {
            let nargs: usize = parts[3].parse().ok()?;
            let end = 4usize.checked_add(nargs)?;
            (parts.len() >= end).then_some(RegUses::Range(4, end))
        }
        "call" if parts.len() >= 5 => {
            let nargs: usize = parts[4].parse().ok()?;
            let end = 5usize.checked_add(nargs)?;
            (parts.len() >= end).then_some(RegUses::Range(5, end))
        }
        "callc" | "calli" if parts.len() >= 5 => {
            let nargs: usize = parts[4].parse().ok()?;
            let end = 5usize.checked_add(nargs)?;
            (parts.len() >= end).then_some(RegUses::TargetAndRange(2, 5, end))
        }
        "rcall" if parts.len() >= 6 => {
            let nargs: usize = parts[5].parse().ok()?;
            let end = 6usize.checked_add(nargs)?;
            (parts.len() >= end).then_some(RegUses::Range(6, end))
        }
        _ => None,
    }
}

/// Basic-block CFG built over tokenized Pith IR lines.
pub(super) struct IrCfg {
    /// Block index owning each IR line (`None` for unreachable instructions
    /// sitting between a terminator and the next label).
    pub(super) line_block: Vec<Option<usize>>,
    /// Active line indices belonging to each block.
    pub(super) block_lines: Vec<Vec<usize>>,
    pub(super) preds: Vec<Vec<usize>>,
    pub(super) succs: Vec<Vec<usize>>,
}

impl IrCfg {
    pub(super) fn build(parsed: &[Vec<&str>]) -> Option<Self> {
        let mut label_to_block: HashMap<&str, usize> = HashMap::new();
        // Block 0 is the entry block before the first label.
        let mut num_blocks = 1usize;
        for parts in parsed {
            if parts.len() >= 2 && parts[0] == "label" {
                label_to_block.insert(parts[1], num_blocks);
                num_blocks += 1;
                if num_blocks > MAX_CFG_BLOCKS {
                    return None;
                }
            }
        }

        let mut line_block: Vec<Option<usize>> = vec![None; parsed.len()];
        let mut block_lines: Vec<Vec<usize>> = vec![Vec::new(); num_blocks];
        let mut succs: Vec<Vec<usize>> = vec![Vec::new(); num_blocks];
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); num_blocks];

        let mut cur = 0usize;
        let mut terminated = false;

        let add_edge =
            |from: usize, to: usize, succs: &mut [Vec<usize>], preds: &mut [Vec<usize>]| {
                if !succs[from].contains(&to) {
                    succs[from].push(to);
                    preds[to].push(from);
                }
            };

        for (i, parts) in parsed.iter().enumerate() {
            if parts.is_empty() || is_comment_or_meta(parts[0]) {
                continue;
            }
            if parts[0] == "label" && parts.len() >= 2 {
                let next = *label_to_block.get(parts[1])?;
                if !terminated {
                    add_edge(cur, next, &mut succs, &mut preds);
                }
                cur = next;
                terminated = false;
                line_block[i] = Some(cur);
                continue;
            }
            if terminated {
                continue;
            }
            line_block[i] = Some(cur);
            block_lines[cur].push(i);
            match parts[0] {
                "jmp" if parts.len() >= 2 => {
                    if let Some(&target) = label_to_block.get(parts[1]) {
                        add_edge(cur, target, &mut succs, &mut preds);
                    }
                    terminated = true;
                }
                "brif" if parts.len() >= 4 => {
                    if let Some(&t) = label_to_block.get(parts[2]) {
                        add_edge(cur, t, &mut succs, &mut preds);
                    }
                    if let Some(&e) = label_to_block.get(parts[3]) {
                        add_edge(cur, e, &mut succs, &mut preds);
                    }
                    terminated = true;
                }
                "ret" | "ret2" => {
                    terminated = true;
                }
                _ => {}
            }
        }

        Some(Self {
            line_block,
            block_lines,
            preds,
            succs,
        })
    }

    pub(super) fn compute_reachable(&self) -> Vec<bool> {
        let mut reachable = vec![false; self.block_lines.len()];
        let mut stack = vec![0usize];
        reachable[0] = true;
        while let Some(b) = stack.pop() {
            for &s in &self.succs[b] {
                if !reachable[s] {
                    reachable[s] = true;
                    stack.push(s);
                }
            }
        }
        reachable
    }

    /// Compute reachable blocks and dominator bitsets (one `Vec<u64>` per block).
    pub(super) fn compute_dominators(&self) -> (Vec<bool>, Vec<Vec<u64>>) {
        let n = self.block_lines.len();
        let words = n.div_ceil(64);
        let reachable = self.compute_reachable();

        let mut all_ones = vec![!0u64; words];
        if n % 64 != 0 {
            all_ones[words - 1] = (1u64 << (n % 64)) - 1;
        }
        let mut dom: Vec<Vec<u64>> = vec![all_ones; n];
        dom[0] = vec![0u64; words];
        dom[0][0] = 1;

        let mut changed = true;
        while changed {
            changed = false;
            for b in 1..n {
                if !reachable[b] {
                    continue;
                }
                let mut new_dom = vec![!0u64; words];
                let mut any_pred = false;
                for &p in &self.preds[b] {
                    if !reachable[p] {
                        continue;
                    }
                    any_pred = true;
                    for w in 0..words {
                        new_dom[w] &= dom[p][w];
                    }
                }
                if !any_pred {
                    continue;
                }
                new_dom[b / 64] |= 1u64 << (b % 64);
                if new_dom != dom[b] {
                    dom[b] = new_dom;
                    changed = true;
                }
            }
        }
        (reachable, dom)
    }

    pub(super) fn dominates(dom: &[Vec<u64>], a: usize, b: usize) -> bool {
        (dom[b][a / 64] & (1u64 << (a % 64))) != 0
    }

    /// True when `(def_block, def_line)` strictly dominates `(use_block, use_line)`.
    pub(super) fn dominates_line(
        dom: &[Vec<u64>],
        def_block: usize,
        def_line: usize,
        use_block: usize,
        use_line: usize,
    ) -> bool {
        if use_block == def_block {
            use_line > def_line
        } else {
            Self::dominates(dom, def_block, use_block)
        }
    }
}

/// Precomputed per-function register/variable def-use index shared by stack
/// promotion and closure-stack scalar replacement.
pub(super) struct BodyIndex<'a> {
    pub(super) reg_defs: HashMap<usize, Vec<usize>>,
    pub(super) reg_uses: HashMap<usize, Vec<usize>>,
    /// Single-def `iconst` values.
    pub(super) iconst_vals: HashMap<usize, i64>,
    pub(super) var_stores: HashMap<&'a str, Vec<(usize, Option<usize>)>>,
    pub(super) var_loads: HashMap<&'a str, Vec<(usize, usize)>>,
    pub(super) closure_refs: Vec<(usize, usize, &'a str)>,
    pub(super) closure_stacks: Vec<(usize, usize)>,
}

impl<'a> BodyIndex<'a> {
    pub(super) fn build(parsed: &[Vec<&'a str>], num_params: usize) -> Option<Self> {
        let mut reg_defs: HashMap<usize, Vec<usize>> = HashMap::new();
        // Implicit parameter registers `0..num_params` are defined at function
        // entry, so any instruction redefining one makes it multi-def.
        for i in 0..num_params {
            reg_defs.insert(i, vec![usize::MAX]);
        }
        let mut reg_uses: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut iconst_vals: HashMap<usize, i64> = HashMap::new();
        let mut var_stores: HashMap<&'a str, Vec<(usize, Option<usize>)>> = HashMap::new();
        let mut var_loads: HashMap<&'a str, Vec<(usize, usize)>> = HashMap::new();
        let mut closure_refs: Vec<(usize, usize, &'a str)> = Vec::new();
        let mut closure_stacks: Vec<(usize, usize)> = Vec::new();

        for (i, parts) in parsed.iter().enumerate() {
            if parts.is_empty() || is_comment_or_meta(parts[0]) {
                continue;
            }
            for &di in inst_reg_def_indices(parts) {
                if let Some(Ok(r)) = parts.get(di).map(|t| t.parse::<usize>()) {
                    reg_defs.entry(r).or_default().push(i);
                }
            }
            let uses = inst_reg_use_indices(parts)?;
            for ui in uses.iter() {
                if let Ok(r) = parts[ui].parse::<usize>() {
                    reg_uses.entry(r).or_default().push(i);
                }
            }
            match parts[0] {
                "iconst" if parts.len() >= 3 => {
                    if let (Ok(r), Ok(v)) = (parts[1].parse::<usize>(), parts[2].parse::<i64>()) {
                        iconst_vals.insert(r, v);
                    }
                }
                "store" if parts.len() >= 3 => {
                    var_stores
                        .entry(parts[1])
                        .or_default()
                        .push((i, parts[2].parse::<usize>().ok()));
                }
                "load" if parts.len() >= 3 => {
                    if let Ok(dst) = parts[1].parse::<usize>() {
                        var_loads.entry(parts[2]).or_default().push((i, dst));
                    }
                }
                "closure_ref" if parts.len() == 3 => {
                    if let Ok(dst) = parts[1].parse::<usize>() {
                        closure_refs.push((i, dst, parts[2]));
                    }
                }
                "closure_stack" if parts.len() == 3 => {
                    if let Ok(dst) = parts[1].parse::<usize>() {
                        closure_stacks.push((i, dst));
                    }
                }
                _ => {}
            }
        }

        iconst_vals.retain(|r, _| reg_defs.get(r).is_some_and(|d| d.len() == 1));

        Some(Self {
            reg_defs,
            reg_uses,
            iconst_vals,
            var_stores,
            var_loads,
            closure_refs,
            closure_stacks,
        })
    }

    pub(super) fn is_single_def(&self, r: usize) -> bool {
        self.reg_defs.get(&r).is_some_and(|d| d.len() == 1)
    }

    /// Transitively expand the closed value group `(group_regs, group_vars)`
    /// reachable from `root` through `store v r` / `load dst v`.
    pub(super) fn expand_value_group(
        &self,
        parsed: &[Vec<&'a str>],
        root: usize,
    ) -> (HashSet<usize>, HashSet<&'a str>) {
        let mut group_regs: HashSet<usize> = HashSet::new();
        let mut group_vars: HashSet<&'a str> = HashSet::new();
        let mut reg_work: Vec<usize> = vec![root];
        let mut var_work: Vec<&'a str> = Vec::new();
        group_regs.insert(root);

        while !reg_work.is_empty() || !var_work.is_empty() {
            while let Some(r) = reg_work.pop() {
                if let Some(use_lines) = self.reg_uses.get(&r) {
                    for &ul in use_lines {
                        let p = &parsed[ul];
                        if p[0] == "store"
                            && p.len() >= 3
                            && p[2].parse::<usize>().ok() == Some(r)
                            && group_vars.insert(p[1])
                        {
                            var_work.push(p[1]);
                        }
                    }
                }
            }
            while let Some(v) = var_work.pop() {
                if let Some(loads) = self.var_loads.get(v) {
                    for &(_, dst) in loads {
                        if group_regs.insert(dst) {
                            reg_work.push(dst);
                        }
                    }
                }
            }
        }

        (group_regs, group_vars)
    }
}

/// Apply line deletions and single-line replacements to `body`.
pub(super) fn apply_line_edits(
    body: &[&str],
    deletes: &HashSet<usize>,
    rewrites: &mut HashMap<usize, String>,
) -> Vec<String> {
    let mut out = Vec::with_capacity(body.len());
    for (i, &line) in body.iter().enumerate() {
        if deletes.contains(&i) {
            continue;
        }
        if let Some(replacement) = rewrites.remove(&i) {
            out.push(replacement);
        } else {
            out.push(line.to_string());
        }
    }
    out
}
