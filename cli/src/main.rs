//! Pith native CLI driver (`pith`).
//!
//! # Command Flow
//!
//! - `build` / `run` / `test`: invokes `compiler/ir_driver` (bootstrapping it
//!   from `compiler/bootstrap/ir_driver.ir` when absent or stale) to produce
//!   combined text IR, compiles it via `pith_backend_cranelift::ir_consumer`, and links
//!   against `libpith_runtime.a`.
//! - `build-ir`: compiles a combined text IR file directly (`PITH_DUMP_IR` / seed).
//! - `check` / `fmt` / `lint` / `lsp` / `doc` / `new` / `package`:
//!   delegates to the self-hosted frontend binary (`compiler/pith_main`).
//! - `parse` / `lex`: captures self-hosted frontend output for diagnostics.

mod args;
mod commands;
mod count_check;
mod driver;
mod pipeline;
mod pith_program;
#[cfg(unix)]
mod signals;
mod temp_run;
mod toolchain;

#[cfg(test)]
mod tests;

fn main() {
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let result = std::panic::catch_unwind(run_cli);
    std::panic::set_hook(previous_hook);

    match result {
        Ok(0) => {}
        Ok(code) => std::process::exit(code),
        Err(payload) => {
            eprintln!(
                "internal compiler error: {}",
                panic_message(payload.as_ref())
            );
            std::process::exit(1);
        }
    }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        return (*message).to_string();
    }
    if let Some(message) = payload.downcast_ref::<String>() {
        return message.clone();
    }
    "unexpected panic".to_string()
}

/// Strip a `#` comment outside single/double quotes.
fn strip_toml_comment(raw: &str) -> &str {
    let bytes = raw.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else if b == b'"' {
            in_double = true;
        } else if b == b'\'' {
            in_single = true;
        } else if b == b'#' {
            return raw[..i].trim();
        }
    }
    raw.trim()
}

/// Validate that a `[package].root` path stays strictly inside the package root.
fn is_safe_package_root(path: &str) -> bool {
    if path.is_empty()
        || path.starts_with('/')
        || path.starts_with('-')
        || path.ends_with('/')
        || path.contains("//")
        || path.contains('\\')
        || path.bytes().any(|b| b < 32 || b == 127)
    {
        return false;
    }
    if path.len() >= 2 && path.as_bytes()[1] == b':' {
        return false;
    }
    !path.split('/').any(|part| part.is_empty() || part == "." || part == "..")
}

/// Extract a validated `[package].root` path from `pith.toml` text.
pub(crate) fn parse_package_root_from_manifest(text: &str) -> Option<String> {
    let mut section = String::new();
    for raw in text.lines() {
        let line = strip_toml_comment(raw);
        if line.is_empty() {
            continue;
        }
        if line.starts_with("[[") && line.ends_with("]]") {
            section = "other".to_string();
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_string();
            continue;
        }
        if section.is_empty() || section == "package" {
            if let Some((k, v)) = line.split_once('=') {
                if k.trim() == "root" {
                    let v = v.trim();
                    let unquoted = if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
                        &v[1..v.len() - 1]
                    } else if v.len() >= 2 && v.starts_with('\'') && v.ends_with('\'') {
                        &v[1..v.len() - 1]
                    } else {
                        return None;
                    };
                    if is_safe_package_root(unquoted) {
                        return Some(unquoted.to_string());
                    }
                    return None;
                }
            }
        }
    }
    Some("lib.pith".to_string())
}

/// Read `[package].root` from `./pith.toml` when present in the current directory.
fn detect_package_root_file(raw_args: &[String]) -> Option<String> {
    let cmd = raw_args.get(1).map(|s| s.as_str()).unwrap_or("");
    if !matches!(cmd, "build" | "run" | "test" | "check") {
        return None;
    }
    let manifest_path = std::path::Path::new("pith.toml");
    if !manifest_path.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(manifest_path).ok()?;
    parse_package_root_from_manifest(&text)
}

fn run_cli() -> i32 {
    let raw_args: Vec<String> = std::env::args().collect();
    let default_root = detect_package_root_file(&raw_args);
    match args::parse_args_with_default(&raw_args, default_root.as_deref()) {
        Ok(cmd) => match commands::run(cmd) {
            Ok(code) => code,
            Err(err) => {
                eprintln!("{}", err);
                1
            }
        },
        Err(args::ArgError::MissingCommand) => {
            args::print_usage();
            1
        }
        Err(args::ArgError::UnknownCommand(name)) => {
            eprintln!("Unknown command: {}", name);
            args::print_usage();
            1
        }
        Err(args::ArgError::Usage(message)) => {
            eprintln!("Error: {}", message);
            eprintln!("Run 'pith help' for usage.");
            1
        }
        Err(args::ArgError::Raw(message)) => {
            eprintln!("Error: {}", message);
            1
        }
    }
}
