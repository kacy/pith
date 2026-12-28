//! Three parts of this toolchain are Pith programs that it runs: the command line,
//! the LLVM backend and the count checker. This finds them, and builds them in a
//! checkout.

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
    /// What to do in an install that doesn't have it.
    without: &'static str,
    /// Whether to build it again when its sources change. For the command line that
    /// would mean that no command works while a change to the compiler is wrong.
    follows_sources: bool,
}

pub(crate) const FRONTEND: PithProgram = PithProgram {
    name: "pith_main",
    sources: "compiler",
    setting: "PITH_SELF_HOST",
    without: "Set PITH_SELF_HOST to its path",
    follows_sources: false,
};

pub(crate) const LLVM_DRIVER: PithProgram = PithProgram {
    name: "llvm_driver",
    sources: "backend/llvm/pith",
    setting: "PITH_LLVM_DRIVER",
    without: "PITH_BACKEND=llvm-rust works without it",
    follows_sources: true,
};

pub(crate) const COUNT_CHECKER: PithProgram = PithProgram {
    name: "count_checker",
    sources: "backend/shared/pith",
    setting: "PITH_COUNT_CHECKER",
    without: "PITH_COUNT_CHECKER=rust works without it",
    follows_sources: true,
};

/// The package that the last two read the IR with.
const SHARED_SOURCES: &str = "backend/ir";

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
        let root = checkout_root().filter(|root| root.join(self.sources).is_dir());
        let Some(root) = root else {
            return Err(format!("{} is not in this install. {}", self.name, self.without));
        };
        let program = root.join(self.sources).join(self.name);
        let stale = || is_stale(&program, &[root.join(self.sources), root.join(SHARED_SOURCES)]);
        if !program.exists() || self.follows_sources && stale() {
            build(&program).map_err(|e| format!("could not build {}: {e}", program.display()))?;
        }
        Ok(program)
    }
}

/// Whether `program` is missing or older than what made it: the files in the
/// `sources` directories, and this executable, which writes the files the program
/// reads.
pub(crate) fn is_stale(program: &Path, sources: &[PathBuf]) -> bool {
    let modified = |path: &Path| fs::metadata(path).and_then(|m| m.modified()).ok();
    let Some(built) = modified(program) else {
        return true;
    };
    let files = sources.iter().filter_map(|dir| fs::read_dir(dir).ok()).flatten().flatten().map(|entry| entry.path());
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
    let done = command.arg("compile").arg(&source).arg(&unfinished).output();
    let _ = fs::remove_file(format!("{}.o", unfinished.display()));
    let done = done.map_err(|e| e.to_string())?;
    if !done.status.success() {
        return Err(String::from_utf8_lossy(&done.stderr).into_owned());
    }
    fs::rename(&unfinished, program).map_err(|e| e.to_string())
}
