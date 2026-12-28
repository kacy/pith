//! Toolchain layout and self-hosted frontend discovery.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

pub(crate) fn combined_output(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    format!("{}{}", stdout, stderr)
}

/// The root of an installed toolchain: `PITH_HOME` if set, otherwise the
/// directory above this binary when it holds `lib/pith_main`, as in
/// `<home>/bin/pith`. A cargo build inside a checkout has no such directory.
pub(crate) fn install_home() -> Option<PathBuf> {
    if let Some(home) = env::var_os("PITH_HOME").filter(|h| !h.is_empty()) {
        return Some(PathBuf::from(home));
    }
    let exe = fs::canonicalize(env::current_exe().ok()?).ok()?;
    let home = exe.parent()?.parent()?;
    home.join("lib/pith_main")
        .exists()
        .then(|| home.to_path_buf())
}

/// The checkout a cargo build of this binary sits in, such as `<root>` for
/// `<root>/target/release/pith` or `<root>/target/debug/deps/pith-...`. None
/// for an install.
pub(crate) fn checkout_root() -> Option<PathBuf> {
    checkout_above(&fs::canonicalize(env::current_exe().ok()?).ok()?)
}

/// The checkout above `exe`: the nearest directory that holds the compiler's
/// seed. A directory named `compiler` is not enough, since any project can
/// have one.
pub(crate) fn checkout_above(exe: &Path) -> Option<PathBuf> {
    exe.ancestors()
        .skip(1)
        .take(5)
        .find(|dir| dir.join("compiler/bootstrap/ir_driver.ir").is_file())
        .map(Path::to_path_buf)
}

/// Resolve `PITH_HOME` for child processes without mutating this process's
/// environment: when the caller did not set `PITH_HOME`, fall back to the
/// install root or the checkout this binary was built in so spawned compilers
/// and drivers can locate `std` from any working directory.
pub(crate) fn apply_pith_home(command: &mut Command) {
    if env::var_os("PITH_HOME").filter(|h| !h.is_empty()).is_none() {
        if let Some(home) = install_home().or_else(checkout_root) {
            command.env("PITH_HOME", home);
        }
    }
}

/// The hash seed the compiler runs with unless `PITH_HASH_SEED` is set.
///
/// A program's maps are keyed at random, so their order changes from run to run.
/// The compiler is a pith program too, and it must build the same source the
/// same way every time.
const COMPILER_HASH_SEED: &str = "compiler";

/// The environment for running the compiler itself: `PITH_HOME`, and a fixed
/// hash seed.
pub(crate) fn apply_compiler_env(command: &mut Command) {
    apply_pith_home(command);
    if env::var_os("PITH_HASH_SEED").is_none() {
        command.env("PITH_HASH_SEED", COMPILER_HASH_SEED);
    }
}

/// The environment for running a program that was just built: `PITH_HOME`, and
/// not the compiler's hash seed, which this process has when the self-hosted
/// front end started it.
pub(crate) fn apply_program_env(command: &mut Command) {
    apply_pith_home(command);
    if env::var("PITH_HASH_SEED").as_deref() == Ok(COMPILER_HASH_SEED) {
        command.env_remove("PITH_HASH_SEED");
    }
}

/// The trusted compiler directories that may hold the ir driver, the
/// self-hosted compiler and the seed: only the checkout this binary was built
/// in (never untrusted CWD `./compiler` or `../compiler`). Callers that need
/// an explicit override use `PITH_IR_DRIVER`, `PITH_SELF_HOST`, or `PITH_HOME`.
pub(crate) fn compiler_dirs() -> Vec<String> {
    let mut dirs = Vec::new();
    if let Some(root) = checkout_root() {
        dirs.push(root.join("compiler").to_string_lossy().into_owned());
    }
    dirs
}

/// A file under the install's `lib/`, if there is an install and it has one.
pub(crate) fn installed_lib(name: &str) -> Option<String> {
    let path = install_home()?.join("lib").join(name);
    path.exists().then(|| path.to_string_lossy().into_owned())
}

/// The program that an environment variable names, if it is set.
pub(crate) fn program_from_env(name: &str) -> Result<Option<String>, String> {
    match env::var(name) {
        Ok(path) if Path::new(&path).exists() => Ok(Some(path)),
        Ok(path) => Err(format!("{name} is set to {path}, which does not exist")),
        Err(_) => Ok(None),
    }
}

/// Find the self-hosted compiler executable.
pub(crate) fn find_self_hosted_compiler() -> Result<String, String> {
    if let Some(path) = program_from_env("PITH_SELF_HOST")? {
        return Ok(path);
    }
    if let Some(path) = installed_lib("pith_main") {
        return Ok(path);
    }

    let candidates: Vec<String> = compiler_dirs()
        .iter()
        .map(|dir| format!("{}/pith_main", dir))
        .collect();
    if let Some(found) = candidates.iter().find(|c| Path::new(c).exists()) {
        return Ok(found.clone());
    }
    Err(format!(
        "self-hosted compiler not found; tried {}. Build it with `make self-host`, or set PITH_SELF_HOST to its path",
        candidates.join(", ")
    ))
}

/// Guard a file path passed to a subprocess against leading `-` option injection.
pub(crate) fn safe_arg_path(path: &str) -> String {
    if path.starts_with('-') {
        format!("./{path}")
    } else {
        path.to_string()
    }
}

/// Run a self-hosted compiler subcommand (`parse` or `lex`) on `path` and
/// capture its stdout.
pub(crate) fn run_frontend_capture(subcommand: &str, path: &str) -> Result<String, String> {
    let compiler = find_self_hosted_compiler()?;
    let safe_path = safe_arg_path(path);

    let mut cmd = Command::new(&compiler);
    apply_compiler_env(&mut cmd);
    let output = cmd
        .args([subcommand, safe_path.as_str()])
        .output()
        .map_err(|e| format!("Failed to run compiler: {}", e))?;

    if !output.status.success() {
        if subcommand == "lex" {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("Lex error: {}", stderr));
        }
        let combined = combined_output(&output);
        if combined.trim().is_empty() {
            return Err("Parse error".to_string());
        }
        return Err(combined);
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}
