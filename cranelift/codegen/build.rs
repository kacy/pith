//! Build script generating compile-time runtime ABI & ownership tables from
//! `cranelift/runtime-abi/runtime_functions.txt` and `runtime_ownership.txt`.
//!
//! Both tables are emitted sorted by ABI key so `runtime_imports::runtime_decl`
//! and `runtime_ownership::runtime_ownership` use O(log N) binary search, while
//! `RUNTIME_ABI` hashes the raw non-comment lines of `runtime_functions.txt` in
//! file order to detect stale `ir_driver` binaries and bootstrap seeds.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

fn main() {
    if let Err(err) = generate_runtime_table() {
        eprintln!("failed to generate runtime table: {err}");
        std::process::exit(1);
    }
}

fn generate_runtime_table() -> Result<(), String> {
    let manifest_dir =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").map_err(|e| e.to_string())?);
    let abi_path = manifest_dir.join("../runtime-abi/runtime_functions.txt");
    println!("cargo:rerun-if-changed={}", abi_path.display());
    let contents =
        fs::read_to_string(&abi_path).map_err(|e| format!("{}: {}", abi_path.display(), e))?;

    // Collect rows in a BTreeMap keyed by `key` so the generated table is
    // strictly sorted and `runtime_imports::runtime_decl` can use binary search.
    let mut rows: BTreeMap<&str, String> = BTreeMap::new();
    // each key's parameter count, and whether it returns the register pair.
    let mut shapes: BTreeMap<&str, (usize, bool)> = BTreeMap::new();
    let mut symbol_sigs: BTreeMap<&str, (Vec<&str>, Vec<&str>)> = BTreeMap::new();
    // FNV-1a over the entry lines, comments and blank lines left out. the
    // bootstrap seed and a built ir_driver carry it, so the cli can tell
    // when they were made against another table.
    let mut abi_hash: u64 = 0xcbf2_9ce4_8422_2325;
    for (line_no, raw_line) in contents.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let at = |msg: &str| format!("{}:{}: {}", abi_path.display(), line_no + 1, msg);
        for byte in line.bytes().chain(std::iter::once(b'\n')) {
            abi_hash = (abi_hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
        let parts: Vec<&str> = line.split('|').collect();
        if parts.len() != 4 {
            return Err(at("expected 4 pipe-separated columns"));
        }
        let key = parts[0].trim();
        let symbol = parts[1].trim();
        let params = parse_type_list(parts[2].trim()).map_err(|err| at(&err))?;
        let returns = parse_type_list(parts[3].trim()).map_err(|err| at(&err))?;
        // two returns are the register result pair, which the runtime hands
        // back as a two-word `#[repr(C)]` struct. only two integer words are
        // returned in registers the same way by the runtime's C ABI and by a
        // Cranelift signature on every supported target, so nothing else is
        // accepted.
        if returns.len() > 1 && returns != ["I64", "I64"] {
            return Err(at(
                "a runtime function returns nothing, one value, or the pair I64,I64",
            ));
        }
        if shapes.insert(key, (params.len(), returns.len() == 2)).is_some() {
            return Err(at(&format!("duplicate runtime key '{key}'")));
        }
        if let Some((prev_params, prev_returns)) = symbol_sigs.get(symbol) {
            if prev_params != &params || prev_returns != &returns {
                return Err(at(&format!(
                    "alias key '{key}' for symbol '{symbol}' disagrees with earlier signature"
                )));
            }
        } else {
            symbol_sigs.insert(symbol, (params.clone(), returns.clone()));
        }
        rows.insert(
            key,
            format!(
                "    RuntimeDecl {{ key: \"{key}\", symbol: \"{symbol}\", params: {}, returns: {} }},\n",
                format_type_slice(&params),
                format_type_slice(&returns)
            ),
        );
    }
    let mut table = String::from("const ABI_RUNTIME_FUNCTIONS: &[RuntimeDecl] = &[\n");
    for row in rows.values() {
        table.push_str(row);
    }
    table.push_str("];\n");
    let out = format!(
        "{table}\n/// identifies the runtime function table this compiler was built\n\
         /// against: a hash of cranelift/runtime-abi/runtime_functions.txt.\n\
         pub const RUNTIME_ABI: &str = \"{abi_hash:016x}\";\n"
    );

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").map_err(|e| e.to_string())?);
    fs::write(out_dir.join("runtime_table.rs"), out).map_err(|e| e.to_string())?;
    generate_ownership_table(&manifest_dir, &shapes)
}

// cranelift/runtime-abi/runtime_ownership.txt says what each runtime function
// does with the counts of its arguments and its result, for the count checker.
// every key in runtime_functions.txt needs exactly one row with the same
// number of parameters and the same return shape, so a runtime function can't
// be added, or start returning the pair, without deciding its ownership.
fn generate_ownership_table(
    manifest_dir: &std::path::Path,
    shapes: &BTreeMap<&str, (usize, bool)>,
) -> Result<(), String> {
    let path = manifest_dir.join("../runtime-abi/runtime_ownership.txt");
    println!("cargo:rerun-if-changed={}", path.display());
    let contents = fs::read_to_string(&path).map_err(|e| format!("{}: {}", path.display(), e))?;

    // Collect rows in a BTreeMap keyed by `key` so the generated table is
    // strictly sorted and `runtime_ownership::runtime_ownership` can use
    // binary search.
    let mut rows: BTreeMap<&str, String> = BTreeMap::new();
    for (line_no, raw_line) in contents.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let at = |msg: String| format!("{}:{}: {}", path.display(), line_no + 1, msg);
        let parts: Vec<&str> = line.split('|').collect();
        if parts.len() < 3 {
            return Err(at(
                "expected key|params|result, then optional evidence and note columns".into(),
            ));
        }
        let key = parts[0].trim();
        let Some(&(expected, returns_pair)) = shapes.get(key) else {
            return Err(at(format!("'{key}' is not a key in runtime_functions.txt")));
        };
        if rows.contains_key(key) {
            return Err(at(format!("'{key}' has more than one row")));
        }
        let params_text = parts[1].trim();
        let params: Vec<&str> = if params_text.is_empty() {
            vec![]
        } else {
            params_text.split(',').map(str::trim).collect()
        };
        if params.len() != expected {
            return Err(at(format!(
                "'{key}' lists {} parameters; runtime_functions.txt has {expected}",
                params.len()
            )));
        }
        let mut arg_items = Vec::new();
        for p in &params {
            arg_items.push(match *p {
                "-" => "ArgOwnership::Plain",
                "b" => "ArgOwnership::Borrow",
                "c" => "ArgOwnership::Consume",
                other => {
                    return Err(at(format!(
                        "unknown parameter token '{other}'; use -, b or c"
                    )))
                }
            });
        }
        let result_text = parts[2].trim();
        if result_text.starts_with("pair:") != returns_pair {
            return Err(at(format!(
                "'{key}' says '{result_text}', which disagrees with runtime_functions.txt about \
                 whether it returns the register pair"
            )));
        }
        let result = parse_result_token(result_text, params.len()).map_err(at)?;
        rows.insert(
            key,
            format!(
                "    RuntimeOwnership {{ key: \"{key}\", args: &[{}], result: {result} }},\n",
                arg_items.join(", ")
            ),
        );
    }
    let mut table = String::from("const RUNTIME_OWNERSHIP: &[RuntimeOwnership] = &[\n");
    for row in rows.values() {
        table.push_str(row);
    }
    table.push_str("];\n");
    let missing: Vec<&str> = shapes
        .keys()
        .copied()
        .filter(|k| !rows.contains_key(*k))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "{}: no ownership row for {} runtime function(s): {}",
            path.display(),
            missing.len(),
            missing.join(", ")
        ));
    }
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").map_err(|e| e.to_string())?);
    fs::write(out_dir.join("runtime_ownership_table.rs"), table).map_err(|e| e.to_string())
}

// `-`, `own`, `borrow:N`, or one of those after `pair:` for a function that
// returns the (flag, payload) register pair.
fn parse_result_token(text: &str, nparams: usize) -> Result<String, String> {
    let (pair, rest) = match text.strip_prefix("pair:") {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let value =
        match rest {
            "-" => "ResultValue::Plain".to_string(),
            "own" => "ResultValue::Own".to_string(),
            _ => match rest
                .strip_prefix("borrow:")
                .and_then(|n| n.parse::<usize>().ok())
            {
                Some(n) if n < nparams => format!("ResultValue::Borrow({n})"),
                Some(n) => {
                    return Err(format!(
                        "result borrows from argument {n}, but there are {nparams}"
                    ))
                }
                None => return Err(format!(
                    "unknown result token '{text}'; use -, own or borrow:N, optionally after pair:"
                )),
            },
        };
    Ok(format!(
        "ResultOwnership {{ pair: {pair}, value: {value} }}"
    ))
}

fn parse_type_list(text: &str) -> Result<Vec<&str>, String> {
    if text.is_empty() {
        return Ok(vec![]);
    }
    let mut out = Vec::new();
    for part in text.split(',') {
        let name = part.trim();
        match name {
            "I64" | "I32" | "F64" => out.push(name),
            _ => return Err(format!("unknown type token '{name}'")),
        }
    }
    Ok(out)
}

fn format_type_slice(types: &[&str]) -> String {
    if types.is_empty() {
        return "&[]".to_string();
    }
    let items: Vec<String> = types.iter().map(|name| format!("types::{name}")).collect();
    format!("&[{}]", items.join(", "))
}
