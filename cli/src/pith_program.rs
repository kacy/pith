//! Two parts of this toolchain are Pith programs that it runs: the LLVM backend and
//! the count checker. This finds them, and builds them in a checkout.

use crate::toolchain::{checkout_root, installed_lib, program_from_env};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

pub(crate) struct PithProgram {
    name: &'static str,
    /// The directory of its sources in a checkout, where it is built too.
    sources: &'static str,
    /// The setting that names another build of it.
    setting: &'static str,
    /// The setting that selects the version in Rust.
    rust_setting: &'static str,
}

pub(crate) const LLVM_DRIVER: PithProgram = PithProgram {
    name: "llvm_driver",
    sources: "backend/llvm/pith",
    setting: "PITH_LLVM_DRIVER",
    rust_setting: "PITH_BACKEND=llvm-rust",
};

pub(crate) const COUNT_CHECKER: PithProgram = PithProgram {
    name: "count_checker",
    sources: "backend/shared/pith",
    setting: "PITH_COUNT_CHECKER",
    rust_setting: "PITH_COUNT_CHECKER=rust",
};

impl PithProgram {
    /// The program to use: what its setting names, the install's, or this
    /// checkout's.
    pub(crate) fn find(&self) -> Result<PathBuf, String> {
        if let Some(path) = program_from_env(self.setting)? {
            return Ok(path.into());
        }
        if let Some(path) = installed_lib(self.name) {
            return Ok(path.into());
        }
        let sources = checkout_root().map(|root| root.join(self.sources));
        let Some(sources) = sources.filter(|dir| dir.is_dir()) else {
            return Err(format!("{} is not in this install. {} works without it", self.name, self.rust_setting));
        };
        let program = sources.join(self.name);
        if is_stale(&program, &sources) {
            build(&program).map_err(|e| format!("could not build {}: {e}", program.display()))?;
        }
        Ok(program)
    }
}

/// Whether `program` is missing or older than what made it: the files in
/// `sources`, and this executable, which writes the files the program reads.
pub(crate) fn is_stale(program: &Path, sources: &Path) -> bool {
    let modified = |path: &Path| fs::metadata(path).and_then(|m| m.modified()).ok();
    let Some(built) = modified(program) else {
        return true;
    };
    let files = fs::read_dir(sources).into_iter().flatten().flatten().map(|entry| entry.path());
    files
        .filter(|path| path.extension().is_some_and(|e| e == "pith"))
        .chain(env::current_exe())
        .any(|path| modified(&path).is_some_and(|changed| changed > built))
}

/// What may stay set while a program is built. The other settings are for the
/// build that needs it, and with one of them it could need itself.
const TOOLCHAIN_SETTINGS: [&str; 3] = ["PITH_HOME", "PITH_IR_DRIVER", "PITH_LD"];

/// Build a program with the default backend. It gets a name of its own until it is
/// done, so builds that run at once never start a half-written one.
fn build(program: &Path) -> Result<(), String> {
    let source = program.with_extension("pith");
    let unfinished = program.with_extension(std::process::id().to_string());
    eprintln!("building {}", source.display());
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
    fs::rename(&unfinished, program).map_err(|e| e.to_string())
}
