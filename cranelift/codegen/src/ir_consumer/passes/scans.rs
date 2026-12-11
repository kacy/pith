//! Per-function static scan over a tokenized IR body for closure devirtualization.

use std::collections::{HashMap, HashSet};

/// Registers and entry-block-initialized local variables whose sole closure
/// target is statically known from `closure_stack` or `closure_ref`, allowing
/// `callc` to devirtualize into a direct call. Only variables unconditionally
/// stored in the entry block (before any `label`/`brif`/`jmp`) with no
/// intervening load and no conflicting store anywhere in the function are
/// tracked; multi-block CFG must-analysis is handled by `devirt.rs`.
pub(in crate::ir_consumer) fn scan_known_closures<'ir>(
    tokenized: &[Vec<&'ir str>],
    param_names: &[String],
    global_data: &HashMap<String, cranelift_module::DataId>,
) -> (HashMap<usize, &'ir str>, HashMap<&'ir str, &'ir str>) {
    let mut reg_defs: HashMap<usize, u32> = HashMap::new();
    // Implicit parameter registers `0..nparams` are defined at entry, so a body
    // def reusing one is never single-def.
    for i in 0..param_names.len() {
        reg_defs.insert(i, 1);
    }
    let mut direct_reg: HashMap<usize, &'ir str> = HashMap::new();

    for parts in tokenized {
        if parts.is_empty() || parts[0].starts_with(';') {
            continue;
        }
        match parts[0] {
            "label" | "jmp" | "brif" | "ret" | "ret2" | "store" | "sstore" | "mark" | "param"
            | "loc" => {}
            "rcall" => {
                if let Some(Ok(r)) = parts.get(1).map(|t| t.parse::<usize>()) {
                    *reg_defs.entry(r).or_insert(0) += 1;
                }
                if let Some(Ok(r)) = parts.get(2).map(|t| t.parse::<usize>()) {
                    *reg_defs.entry(r).or_insert(0) += 1;
                }
            }
            _ => {
                if let Some(Ok(r)) = parts.get(1).map(|t| t.parse::<usize>()) {
                    *reg_defs.entry(r).or_insert(0) += 1;
                    if (parts[0] == "closure_stack" || parts[0] == "closure_ref")
                        && parts.len() == 3
                    {
                        direct_reg.insert(r, parts[2]);
                    }
                }
            }
        }
    }

    direct_reg.retain(|r, _| reg_defs.get(r).copied() == Some(1));
    if direct_reg.is_empty() {
        return (HashMap::new(), HashMap::new());
    }

    let param_set: HashSet<&str> = param_names.iter().map(String::as_str).collect();
    // A local variable qualifies only if its first store happens unconditionally
    // in the entry block (before any `label`/`brif`/`jmp`), no load precedes that
    // store, and every store to it across the whole function writes the same target.
    let mut var_state: HashMap<&'ir str, Option<&'ir str>> = HashMap::new();
    let mut past_entry = false;
    for parts in tokenized {
        if parts.is_empty() || parts[0].starts_with(';') {
            continue;
        }
        if matches!(parts[0], "label" | "jmp" | "brif" | "ret" | "ret2") {
            past_entry = true;
            continue;
        }
        if parts[0] == "load" && parts.len() >= 3 {
            let var = parts[2];
            if !var_state.contains_key(var) {
                var_state.insert(var, None);
            }
        } else if parts[0] == "store" && parts.len() >= 3 {
            let var = parts[1];
            if param_set.contains(var) || global_data.contains_key(var) || var.starts_with("__g_") {
                var_state.insert(var, None);
                continue;
            }
            let src_fn = parts[2]
                .parse::<usize>()
                .ok()
                .and_then(|r| direct_reg.get(&r).copied());
            match (var_state.get(var).copied(), src_fn) {
                (None, Some(f)) if !past_entry => {
                    var_state.insert(var, Some(f));
                }
                (Some(Some(prev)), Some(f)) if prev == f => {}
                _ => {
                    var_state.insert(var, None);
                }
            }
        }
    }

    let known_vars: HashMap<&'ir str, &'ir str> = var_state
        .into_iter()
        .filter_map(|(k, v)| v.map(|f| (k, f)))
        .collect();

    let mut known_regs = direct_reg;
    if !known_vars.is_empty() {
        for parts in tokenized {
            if parts.len() >= 3 && parts[0] == "load" {
                if let Ok(r) = parts[1].parse::<usize>() {
                    if reg_defs.get(&r).copied() == Some(1) {
                        if let Some(&fname) = known_vars.get(parts[2]) {
                            known_regs.insert(r, fname);
                        }
                    }
                }
            }
        }
    }

    (known_regs, known_vars)
}
