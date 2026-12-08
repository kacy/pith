//! Step 3: Forward CFG must-analysis to devirtualize `callc` sites whose
//! closure register is proven to hold a single non-null target function.

use super::ir_cfg::{
    apply_line_edits, inst_reg_def_indices, is_comment_or_meta, is_global_var, IrCfg,
};
use super::ClosureOptCtx;
use cranelift_module::{DataId, FuncId};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClosureFact<'a> {
    Known(&'a str),
    Bottom,
}

pub(super) fn devirtualize_known_callc<'a>(
    body: &[&'a str],
    param_names: &[String],
    ctx: &ClosureOptCtx,
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
    struct_names: &HashSet<String>,
) -> Option<Vec<String>> {
    let parsed: Vec<Vec<&'a str>> = body.iter().map(|l| l.split_whitespace().collect()).collect();
    let cfg = IrCfg::build(&parsed)?;

    let mut reg_def_counts: HashMap<usize, usize> = HashMap::new();
    // Implicit parameter registers `0..nparams` are defined at entry, so a
    // body def of register `i < nparams` is never single-def across the CFG.
    for i in 0..param_names.len() {
        reg_def_counts.insert(i, 1);
    }
    let mut single_def_closures: HashMap<usize, &str> = HashMap::new();
    let mut local_vars: HashSet<&str> = param_names.iter().map(String::as_str).collect();

    for parts in &parsed {
        if parts.is_empty() || is_comment_or_meta(parts[0]) {
            continue;
        }
        for &di in inst_reg_def_indices(parts) {
            if let Some(Ok(r)) = parts.get(di).map(|t| t.parse::<usize>()) {
                *reg_def_counts.entry(r).or_insert(0) += 1;
            }
        }
        if (parts[0] == "closure_ref" || parts[0] == "closure_stack") && parts.len() == 3 {
            if let Ok(r) = parts[1].parse::<usize>() {
                single_def_closures.insert(r, parts[2]);
            }
        } else if parts[0] == "store" && parts.len() >= 3 {
            local_vars.insert(parts[1]);
        }
    }
    single_def_closures.retain(|r, _| reg_def_counts.get(r).copied() == Some(1));
    if single_def_closures.is_empty() {
        return None;
    }

    let n = cfg.block_lines.len();
    let reachable = cfg.compute_reachable();

    // Per-block incoming and outgoing variable maps (`None` = Top / unvisited;
    // missing key inside `Some(map)` = Bottom).
    let mut block_in: Vec<Option<HashMap<&'a str, ClosureFact<'a>>>> = vec![None; n];
    let mut block_out: Vec<Option<HashMap<&'a str, ClosureFact<'a>>>> = vec![None; n];
    block_in[0] = Some(HashMap::new());

    let transfer = |block: usize,
                    in_vars: &HashMap<&'a str, ClosureFact<'a>>,
                    mut rewrites: Option<&mut HashMap<usize, String>>|
     -> HashMap<&'a str, ClosureFact<'a>> {
        let mut vars = in_vars.clone();
        let mut regs: HashMap<usize, ClosureFact<'a>> = single_def_closures
            .iter()
            .map(|(&r, &f)| (r, ClosureFact::Known(f)))
            .collect();
        for &line_idx in &cfg.block_lines[block] {
            let p = &parsed[line_idx];
            match p[0] {
                "closure_ref" | "closure_stack" if p.len() == 3 => {
                    if let Ok(r) = p[1].parse::<usize>() {
                        regs.insert(r, ClosureFact::Known(p[2]));
                    }
                }
                "load" if p.len() >= 3 => {
                    if let Ok(r) = p[1].parse::<usize>() {
                        let fact = vars.get(p[2]).copied().unwrap_or(ClosureFact::Bottom);
                        regs.insert(r, fact);
                    }
                }
                "store" if p.len() >= 3 => {
                    let var = p[1];
                    if !is_global_var(var, global_data) {
                        let fact = p[2]
                            .parse::<usize>()
                            .ok()
                            .and_then(|r| regs.get(&r).copied())
                            .unwrap_or(ClosureFact::Bottom);
                        if fact == ClosureFact::Bottom {
                            vars.remove(var);
                        } else {
                            vars.insert(var, fact);
                        }
                    }
                }
                "callc" if p.len() >= 5 => {
                    if let Some(ref mut rw) = rewrites {
                        if let Some(direct) = try_devirt_callc(
                            p,
                            &regs,
                            ctx,
                            declared_funcs,
                            &local_vars,
                            global_data,
                            struct_names,
                        ) {
                            rw.insert(line_idx, direct);
                        }
                    }
                    if let Ok(dst) = p[1].parse::<usize>() {
                        regs.insert(dst, ClosureFact::Bottom);
                    }
                }
                _ => {
                    for &di in inst_reg_def_indices(p) {
                        if let Some(Ok(r)) = p.get(di).map(|t| t.parse::<usize>()) {
                            regs.insert(r, ClosureFact::Bottom);
                        }
                    }
                }
            }
        }
        vars
    };

    // Kildall fixed-point iteration over reachable blocks.
    let mut changed = true;
    while changed {
        changed = false;
        for b in 0..n {
            if !reachable[b] {
                continue;
            }
            if b > 0 {
                let mut merged: Option<HashMap<&str, ClosureFact<'_>>> = None;
                for &p in &cfg.preds[b] {
                    if !reachable[p] {
                        continue;
                    }
                    let Some(ref pout) = block_out[p] else {
                        continue;
                    };
                    match &mut merged {
                        None => merged = Some(pout.clone()),
                        Some(acc) => acc.retain(|k, v| pout.get(k) == Some(v)),
                    }
                }
                if let Some(m) = merged {
                    if block_in[b].as_ref() != Some(&m) {
                        block_in[b] = Some(m);
                    }
                }
            }
            if let Some(ref inv) = block_in[b] {
                let outv = transfer(b, inv, None);
                if block_out[b].as_ref() != Some(&outv) {
                    block_out[b] = Some(outv);
                    changed = true;
                }
            }
        }
    }

    let mut rewrites: HashMap<usize, String> = HashMap::new();
    for b in 0..n {
        if reachable[b] {
            if let Some(ref inv) = block_in[b] {
                let _ = transfer(b, inv, Some(&mut rewrites));
            }
        }
    }

    if rewrites.is_empty() {
        return None;
    }
    let no_deletes = HashSet::new();
    Some(apply_line_edits(body, &no_deletes, &mut rewrites))
}

fn try_devirt_callc(
    p: &[&str],
    regs: &HashMap<usize, ClosureFact<'_>>,
    ctx: &ClosureOptCtx,
    declared_funcs: &HashMap<String, FuncId>,
    local_vars: &HashSet<&str>,
    global_data: &HashMap<String, DataId>,
    struct_names: &HashSet<String>,
) -> Option<String> {
    let cls_r = p[2].parse::<usize>().ok()?;
    let nargs = p[4].parse::<usize>().ok()?;
    let end = 5usize.checked_add(nargs)?;
    let direct_nargs = 1usize.checked_add(nargs)?;
    let retkind = p[3];
    if retkind == "void" || p.len() != end {
        return None;
    }
    let ClosureFact::Known(target) = regs.get(&cls_r).copied()? else {
        return None;
    };
    if ctx.direct_call_targets.get(target).copied() != Some(direct_nargs)
        || !declared_funcs.contains_key(target)
        || local_vars.contains(target)
        || global_data.contains_key(target)
        || struct_names.contains(target)
    {
        return None;
    }
    let mut direct = format!(
        "call {} {} {} {} {}",
        p[1], target, retkind, direct_nargs, p[2]
    );
    for arg in &p[5..end] {
        direct.push(' ');
        direct.push_str(arg);
    }
    Some(direct)
}
