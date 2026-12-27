//! The LLVM backend's Pith version is a program, `backend/llvm/pith/llvm_driver`.
//! This finds it, and builds it in a checkout.

use crate::toolchain::{checkout_root, installed_lib, program_from_env};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

/// The program to use: what `PITH_LLVM_DRIVER` names, the install's, or this
/// checkout's.
pub(crate) fn find_llvm_driver() -> Result<PathBuf, String> {
    if let Some(path) = program_from_env("PITH_LLVM_DRIVER")? {
        return Ok(path.into());
    }
    if let Some(path) = installed_lib("llvm_driver") {
        return Ok(path.into());
    }
    let sources = checkout_root().map(|root| root.join("backend/llvm/pith"));
    let Some(sources) = sources.filter(|dir| dir.is_dir()) else {
        return Err("the llvm backend's program, llvm_driver, is not in this install. \
                    PITH_BACKEND=llvm-rust works without it"
            .into());
    };
    let driver = sources.join("llvm_driver");
    if is_stale(&driver, &sources) {
        build(&driver).map_err(|e| format!("could not build {}: {e}", driver.display()))?;
    }
    Ok(driver)
}

/// Whether `driver` is missing or older than what made it: the files in
/// `sources`, and this program, which writes the files the driver reads.
pub(crate) fn is_stale(driver: &Path, sources: &Path) -> bool {
    let modified = |path: &Path| fs::metadata(path).and_then(|m| m.modified()).ok();
    let Some(built) = modified(driver) else {
        return true;
    };
    let files = fs::read_dir(sources).into_iter().flatten().flatten().map(|entry| entry.path());
    files
        .filter(|path| path.extension().is_some_and(|e| e == "pith"))
        .chain(env::current_exe())
        .any(|path| modified(&path).is_some_and(|changed| changed > built))
}

/// What may stay set while the driver is built. The other settings are for the
/// program that needs it.
const TOOLCHAIN_SETTINGS: [&str; 3] = ["PITH_HOME", "PITH_IR_DRIVER", "PITH_LD"];

/// Build it with the other backend. It gets a name of its own until it is done,
/// so builds that run at once never start a half-written one.
fn build(driver: &Path) -> Result<(), String> {
    let source = driver.with_extension("pith");
    let unfinished = driver.with_extension(std::process::id().to_string());
    eprintln!("building llvm_driver from {}", source.display());
    let mut command = Command::new(env::current_exe().map_err(|e| e.to_string())?);
    for (name, _) in env::vars_os() {
        let name = name.to_string_lossy();
        if name.starts_with("PITH_") && !TOOLCHAIN_SETTINGS.contains(&&*name) {
            command.env_remove(&*name);
        }
    }
    let done = command.arg("build").arg(&source).arg("-o").arg(&unfinished).output();
    let _ = fs::remove_file(format!("{}.o", unfinished.display()));
    let done = done.map_err(|e| e.to_string())?;
    if !done.status.success() {
        return Err(String::from_utf8_lossy(&done.stderr).into_owned());
    }
    fs::rename(&unfinished, driver).map_err(|e| e.to_string())
}
