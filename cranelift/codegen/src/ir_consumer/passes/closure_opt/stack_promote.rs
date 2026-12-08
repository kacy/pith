//! Step 2: Promote provably non-escaping, uncounted `closure_ref`s to
//! `closure_stack`, removing redundant `pith_closure_release` calls,
//! release-only loads, and dominated prologue zero-stores.

use super::ir_cfg::{apply_line_edits, is_global_var, BodyIndex, IrCfg, MAX_STACK_ENV_SLOTS};
use super::ClosureOptCtx;
use cranelift_module::DataId;
use std::collections::{HashMap, HashSet};

pub(super) fn promote_nonescaping_closures(
    body: &[&str],
    param_names: &[String],
    ctx: &ClosureOptCtx,
    global_data: &HashMap<String, DataId>,
    struct_names: &HashSet<String>,
) -> Option<Vec<String>> {
    let parsed: Vec<Vec<&str>> = body.iter().map(|l| l.split_whitespace().collect()).collect();
    let cfg = IrCfg::build(&parsed)?;
    let (reachable, dom) = cfg.compute_dominators();
    let idx = BodyIndex::build(&parsed, param_names.len())?;
    let param_set: HashSet<&str> = param_names.iter().map(String::as_str).collect();

    let mut promote_lines: HashMap<usize, String> = HashMap::new();
    let mut delete_lines: HashSet<usize> = HashSet::new();

    'candidate: for &(def_line, r_def, target_fn) in &idx.closure_refs {
        let Some(def_block) = cfg.line_block[def_line] else {
            continue;
        };
        if !reachable[def_block]
            || !idx.is_single_def(r_def)
            || !ctx.env_only_lambdas.contains(target_fn)
        {
            continue;
        }

        let (group_regs, group_vars) = idx.expand_value_group(&parsed, r_def);
        // Enforce at most one local variable so two distinct live instances
        // from the same stack slot can never coexist (e.g., `prev = cur`).
        if group_vars.len() > 1 {
            continue;
        }
        let sole_var: Option<&str> = group_vars.iter().copied().next();
        if !group_regs.iter().all(|&r| idx.is_single_def(r)) {
            continue;
        }

        // If stored in a local variable `v`, verify `v` is private and every
        // store to `v` stores either `r_def` or `iconst 0` (prologue zero-init).
        let mut zero_store_lines: Vec<usize> = Vec::new();
        let mut def_store_line: Option<usize> = None;
        if let Some(v) = sole_var {
            if param_set.contains(v) || is_global_var(v, global_data) {
                continue;
            }
            let Some(stores) = idx.var_stores.get(v) else {
                continue;
            };
            for &(sl, src_opt) in stores {
                let Some(src) = src_opt else {
                    continue 'candidate;
                };
                if src == r_def {
                    if def_store_line.is_some() {
                        continue 'candidate;
                    }
                    def_store_line = Some(sl);
                } else if idx.iconst_vals.get(&src) == Some(&0) {
                    zero_store_lines.push(sl);
                } else {
                    continue 'candidate;
                }
            }
            let Some(sl) = def_store_line else {
                continue;
            };
            if cfg.line_block[sl] != Some(def_block) || sl <= def_line {
                continue;
            }
            // Every `store v 0` we delete must be a true entry-prologue zero-init
            // in block 0 (which has no incoming edges in `IrCfg`) strictly before
            // `def_store_line`; a post-def zero store may clear `v` dynamically.
            if !zero_store_lines.iter().all(|&zsl| {
                cfg.line_block[zsl] == Some(0)
                    && IrCfg::dominates_line(&dom, 0, zsl, def_block, sl)
            }) {
                continue;
            }
        }

        // Verify every use of every register in `group_regs` is non-escaping
        // and carries no counted captures (`pith_closure_set_env_rc` fails here).
        let mut release_lines: Vec<usize> = Vec::new();
        for &r in &group_regs {
            let Some(uses) = idx.reg_uses.get(&r) else {
                continue;
            };
            for &ul in uses {
                if !is_safe_stack_closure_use(
                    &parsed[ul],
                    ul,
                    r,
                    sole_var,
                    target_fn,
                    &param_set,
                    global_data,
                    struct_names,
                    &idx,
                    &mut release_lines,
                ) {
                    continue 'candidate;
                }
            }
        }

        let release_set: HashSet<usize> = release_lines.iter().copied().collect();
        let Some(dead_load_lines) = check_promotion_dominance(
            def_block,
            def_line,
            r_def,
            sole_var,
            def_store_line,
            &release_set,
            &cfg,
            &reachable,
            &dom,
            &idx,
        ) else {
            continue 'candidate;
        };

        promote_lines.insert(def_line, format!("closure_stack {r_def} {target_fn}"));
        delete_lines.extend(release_lines);
        delete_lines.extend(dead_load_lines);
        delete_lines.extend(zero_store_lines);
    }

    if promote_lines.is_empty() {
        return None;
    }
    Some(apply_line_edits(body, &delete_lines, &mut promote_lines))
}

#[allow(clippy::too_many_arguments)]
fn is_safe_stack_closure_use(
    p: &[&str],
    ul: usize,
    r: usize,
    sole_var: Option<&str>,
    target_fn: &str,
    param_set: &HashSet<&str>,
    global_data: &HashMap<String, DataId>,
    struct_names: &HashSet<String>,
    idx: &BodyIndex<'_>,
    release_lines: &mut Vec<usize>,
) -> bool {
    match p[0] {
        "store" if p.len() >= 3 => {
            p[2].parse::<usize>().ok() == Some(r) && sole_var == Some(p[1])
        }
        "call" if p.len() == 8 && p[2] == "pith_closure_set_env" && p[4] == "3" => {
            let c_arg = p[5].parse::<usize>().ok();
            let slot_r = p[6].parse::<usize>().ok();
            let val_arg = p[7].parse::<usize>().ok();
            c_arg == Some(r)
                && slot_r != Some(r)
                && val_arg != Some(r)
                && slot_r
                    .and_then(|sr| idx.iconst_vals.get(&sr).copied())
                    .is_some_and(|s| (0..MAX_STACK_ENV_SLOTS).contains(&s))
        }
        "call" if p.len() == 7 && p[2] == "pith_closure_get_env" && p[4] == "2" => {
            p[5].parse::<usize>().ok() == Some(r) && p[6].parse::<usize>().ok() != Some(r)
        }
        "call" if p.len() == 6 && p[2] == "pith_closure_release" && p[4] == "1" => {
            let dst_unused = p[1]
                .parse::<usize>()
                .ok()
                .is_some_and(|d| idx.reg_uses.get(&d).is_none_or(Vec::is_empty));
            if p[5].parse::<usize>().ok() == Some(r) && dst_unused {
                release_lines.push(ul);
                true
            } else {
                false
            }
        }
        "call" if p.len() >= 6 && p[2] == target_fn => {
            // `call dst target_fn` only invokes the env-only lambda directly if
            // `target_fn` is not shadowed by a local/param/global/struct name.
            if param_set.contains(target_fn)
                || idx.var_stores.contains_key(target_fn)
                || is_global_var(target_fn, global_data)
                || struct_names.contains(target_fn)
            {
                return false;
            }
            let nargs_ok = p[4]
                .parse::<usize>()
                .is_ok_and(|n| n >= 1 && 5usize.checked_add(n) == Some(p.len()));
            nargs_ok
                && p[5].parse::<usize>().ok() == Some(r)
                && p[6..].iter().all(|a| a.parse::<usize>().ok() != Some(r))
        }
        "callc" if p.len() >= 5 => {
            p[2].parse::<usize>().ok() == Some(r)
                && p[5..].iter().all(|a| a.parse::<usize>().ok() != Some(r))
        }
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn check_promotion_dominance(
    def_block: usize,
    def_line: usize,
    r_def: usize,
    sole_var: Option<&str>,
    def_store_line: Option<usize>,
    release_set: &HashSet<usize>,
    cfg: &IrCfg,
    reachable: &[bool],
    dom: &[Vec<u64>],
    idx: &BodyIndex<'_>,
) -> Option<Vec<usize>> {
    let mut dead_load_lines: Vec<usize> = Vec::new();
    if let Some(v) = sole_var {
        let store_line = def_store_line?;
        if let Some(loads) = idx.var_loads.get(v) {
            for &(ll, dst) in loads {
                let uses = idx.reg_uses.get(&dst);
                let only_release = uses.is_none_or(|u| u.iter().all(|l| release_set.contains(l)));
                if only_release {
                    dead_load_lines.push(ll);
                    continue;
                }
                let lb = cfg.line_block[ll]?;
                if !reachable[lb] {
                    // Lowering visits unreachable labeled blocks in text order:
                    // deleting prologue zero-stores would leave a pre-def load
                    // with no preceding store of `v`.
                    if ll < store_line {
                        return None;
                    }
                    continue;
                }
                if !IrCfg::dominates_line(dom, def_block, store_line, lb, ll) {
                    return None;
                }
                // Every live use of `dst` must stay within the same block
                // (never crossing a re-execution of `def_line`).
                if let Some(u_lines) = uses {
                    for &ul in u_lines {
                        if !release_set.contains(&ul) && (cfg.line_block[ul] != Some(lb) || ul <= ll)
                        {
                            return None;
                        }
                    }
                }
            }
        }
    } else if let Some(uses) = idx.reg_uses.get(&r_def) {
        for &ul in uses {
            if release_set.contains(&ul) {
                continue;
            }
            let ub = cfg.line_block[ul]?;
            if !reachable[ub] {
                continue;
            }
            if !IrCfg::dominates_line(dom, def_block, def_line, ub, ul) {
                return None;
            }
        }
    }
    Some(dead_load_lines)
}
