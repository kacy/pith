//! Step 5: Scalar-replace `closure_stack` instances whose only remaining uses
//! are `pith_closure_set_env` and dominated `pith_closure_get_env` (after all
//! calls to their lambda have been inlined), replacing each capture slot with
//! a private local variable `__cap_{def_line}_{slot}` and deleting the
//! `closure_stack` and its local binding completely.

use super::inline::collect_typed_regs_parsed;
use super::ir_cfg::{apply_line_edits, is_global_var, BodyIndex, IrCfg, MAX_STACK_ENV_SLOTS};
use cranelift_module::{DataId, FuncId};
use std::collections::{HashMap, HashSet};

#[allow(clippy::too_many_arguments)]
pub(super) fn forward_and_elim_stack_closures(
    body: &[&str],
    param_names: &[String],
    param_kinds: &[String],
    declared_funcs: &HashMap<String, FuncId>,
    global_data: &HashMap<String, DataId>,
    struct_names: &HashSet<String>,
    string_global_names: &HashSet<String>,
) -> Option<Vec<String>> {
    let parsed: Vec<Vec<&str>> = body.iter().map(|l| l.split_whitespace().collect()).collect();
    let cfg = IrCfg::build(&parsed)?;
    let (reachable, dom) = cfg.compute_dominators();
    let idx = BodyIndex::build(&parsed, param_names.len())?;
    let param_set: HashSet<&str> = param_names.iter().map(String::as_str).collect();
    let typed_regs = collect_typed_regs_parsed(
        &parsed,
        param_names,
        param_kinds,
        declared_funcs,
        global_data,
        struct_names,
        string_global_names,
    );

    let mut rewrites: HashMap<usize, String> = HashMap::new();
    let mut deletes: HashSet<usize> = HashSet::new();

    'site: for &(def_line, r_def) in &idx.closure_stacks {
        let Some(def_block) = cfg.line_block[def_line] else {
            continue;
        };
        if !reachable[def_block] || !idx.is_single_def(r_def) {
            continue;
        }

        let (group_regs, group_vars) = idx.expand_value_group(&parsed, r_def);
        if group_vars.len() > 1 {
            continue;
        }
        let sole_var = group_vars.iter().copied().next();
        if !group_regs.iter().all(|&r| idx.is_single_def(r)) {
            continue;
        }

        let mut store_lines: Vec<usize> = Vec::new();
        let mut load_lines: Vec<usize> = Vec::new();
        let mut var_load_line: HashMap<usize, usize> = HashMap::new();
        if let Some(v) = sole_var {
            if param_set.contains(v) || is_global_var(v, global_data) {
                continue;
            }
            let Some(stores) = idx.var_stores.get(v) else {
                continue;
            };
            for &(sl, src_opt) in stores {
                if src_opt != Some(r_def) {
                    continue 'site;
                }
                store_lines.push(sl);
            }
            if store_lines.len() != 1
                || cfg.line_block[store_lines[0]] != Some(def_block)
                || store_lines[0] <= def_line
            {
                continue;
            }
            if let Some(loads) = idx.var_loads.get(v) {
                for &(ll, dst) in loads {
                    load_lines.push(ll);
                    var_load_line.insert(dst, ll);
                }
            }
        }

        // Collect all `set_env` (must be in `def_block`, at most one per slot)
        // and all `get_env` (must be dominated by that slot's `set_env`).
        let mut slot_set_line: HashMap<i64, (usize, usize)> = HashMap::new();
        let mut get_sites: Vec<(usize, usize, i64, usize)> = Vec::new();

        for &r in &group_regs {
            let Some(uses) = idx.reg_uses.get(&r) else {
                continue;
            };
            for &ul in uses {
                let p = &parsed[ul];
                match p[0] {
                    "store" if p.len() >= 3 && p[2].parse::<usize>().ok() == Some(r) => {
                        if sole_var != Some(p[1]) {
                            continue 'site;
                        }
                    }
                    "call" if p.len() == 8 && p[2] == "pith_closure_set_env" && p[4] == "3" => {
                        let dst_unused = p[1]
                            .parse::<usize>()
                            .ok()
                            .is_some_and(|d| idx.reg_uses.get(&d).is_none_or(Vec::is_empty));
                        if !dst_unused
                            || r != r_def
                            || p[5].parse::<usize>().ok() != Some(r)
                            || cfg.line_block[ul] != Some(def_block)
                            || ul <= def_line
                        {
                            continue 'site;
                        }
                        let Some(slot) = p[6]
                            .parse::<usize>()
                            .ok()
                            .and_then(|sr| idx.iconst_vals.get(&sr).copied())
                        else {
                            continue 'site;
                        };
                        let Some(val_r) = p[7].parse::<usize>().ok() else {
                            continue 'site;
                        };
                        if val_r == r
                            || !(0..MAX_STACK_ENV_SLOTS).contains(&slot)
                            || slot_set_line.insert(slot, (ul, val_r)).is_some()
                        {
                            continue 'site;
                        }
                    }
                    "call" if p.len() == 7 && p[2] == "pith_closure_get_env" && p[4] == "2" => {
                        // Rewriting a float/string-typed `get_env` to a plain `load`
                        // can drop `RegKinds` when the captured register was untyped.
                        if matches!(p[3], "float" | "string") {
                            continue 'site;
                        }
                        if p[5].parse::<usize>().ok() != Some(r) {
                            continue 'site;
                        }
                        let Some(dst_r) = p[1].parse::<usize>().ok() else {
                            continue 'site;
                        };
                        let Some(slot) = p[6]
                            .parse::<usize>()
                            .ok()
                            .and_then(|sr| idx.iconst_vals.get(&sr).copied())
                        else {
                            continue 'site;
                        };
                        get_sites.push((ul, dst_r, slot, r));
                    }
                    _ => continue 'site,
                }
            }
        }

        // Verify every `get_env` reads a slot written in `def_block`, is
        // strictly dominated by its `set_env` (and any `load` of `sole_var`
        // feeding it is strictly dominated by `store_lines[0]`), and does not
        // leak `float`/`string` `RegKinds` from `val_r` into an untyped `get_env`.
        for &(gl, _, slot, cls_r) in &get_sites {
            let Some(&(set_l, val_r)) = slot_set_line.get(&slot) else {
                continue 'site;
            };
            if typed_regs.contains(&val_r) {
                continue 'site;
            }
            let Some(gb) = cfg.line_block[gl] else {
                continue 'site;
            };
            if !reachable[gb] {
                if gl < set_l {
                    continue 'site;
                }
            } else if !IrCfg::dominates_line(&dom, def_block, set_l, gb, gl) {
                continue 'site;
            }
            if cls_r != r_def {
                let Some(&ll) = var_load_line.get(&cls_r) else {
                    continue 'site;
                };
                let Some(lb) = cfg.line_block[ll] else {
                    continue 'site;
                };
                let Some(&store_l) = store_lines.first() else {
                    continue 'site;
                };
                if !reachable[lb] {
                    if ll <= store_l {
                        continue 'site;
                    }
                } else if !IrCfg::dominates_line(&dom, def_block, store_l, lb, ll) {
                    continue 'site;
                }
                if !reachable[gb] {
                    if gl <= ll {
                        continue 'site;
                    }
                } else if !reachable[lb] || !IrCfg::dominates_line(&dom, lb, ll, gb, gl) {
                    continue 'site;
                }
            }
        }

        deletes.insert(def_line);
        deletes.extend(store_lines);
        deletes.extend(load_lines);
        for (&slot, &(set_l, val_r)) in &slot_set_line {
            rewrites.insert(set_l, format!("store __cap_{def_line}_{slot} {val_r}"));
        }
        for (gl, dst_r, slot, _) in get_sites {
            rewrites.insert(gl, format!("load {dst_r} __cap_{def_line}_{slot}"));
        }
    }

    if deletes.is_empty() && rewrites.is_empty() {
        return None;
    }
    Some(apply_line_edits(body, &deletes, &mut rewrites))
}
