//! Finds `pith_main`, the command line, and becomes it.

use crate::bootstrap::{run, seed_abi, seed_abi_mismatch};
use pith_backend_shared::runtime_table::RUNTIME_ABI;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

/// The IR of `ir_driver`, which every checkout has.
pub(crate) const SEED: &str = "compiler/bootstrap/ir_driver.ir";

/// The hash seed that the compiler runs with unless `PITH_HASH_SEED` is set. A program's
/// maps are in a random order, but the compiler has to build the same source the same way
/// every time.
pub(crate) const COMPILER_HASH_SEED: &str = "compiler";

/// Set for `pith_main`. One that does not know a command would start this program for it
/// again, and so on without an end.
const STARTED: &str = "PITH_FRONTEND_STARTED";

fn own_path() -> Option<PathBuf> {
    fs::canonicalize(env::current_exe().ok()?).ok()
}

/// The checkout that this program was built in.
pub(crate) fn checkout() -> Option<PathBuf> {
    checkout_above(&own_path()?)
}

/// The nearest directory above `exe` that has the seed. One named `compiler` is not
/// enough, since any project can have that.
fn checkout_above(exe: &Path) -> Option<PathBuf> {
    exe.ancestors().skip(1).take(5).find(|dir| dir.join(SEED).is_file()).map(Path::to_path_buf)
}

/// The root of an install: `PITH_HOME`, or else the directory above this program when it
/// has `lib/pith_main`, as in `<home>/bin/pith`.
fn install() -> Option<PathBuf> {
    if let Some(home) = env::var_os("PITH_HOME").filter(|home| !home.is_empty()) {
        return Some(home.into());
    }
    let home = own_path()?.parent()?.parent()?.to_path_buf();
    home.join("lib/pith_main").exists().then_some(home)
}

/// The `pith_main` to use: what `PITH_SELF_HOST` names, the install's, or this checkout's.
fn find() -> Result<PathBuf, String> {
    if let Some(path) = env::var_os("PITH_SELF_HOST").map(PathBuf::from) {
        return match path.exists() {
            true => Ok(path),
            false => Err(format!("PITH_SELF_HOST is set to {}, which does not exist", path.display())),
        };
    }
    if let Some(path) = install().map(|home| home.join("lib/pith_main")).filter(|path| path.exists()) {
        return Ok(path);
    }
    let root = checkout().ok_or("pith_main is not in this install. Set PITH_SELF_HOST to its path")?;
    let program = root.join("compiler/pith_main");
    if program.exists() && !is_older_than_seed(&root, &program) {
        return Ok(program);
    }
    if seed_abi(&root).as_deref() == Some(RUNTIME_ABI) {
        // in a process of its own, since it does without the settings that this one has
        run(Command::new(env::current_exe().map_err(|e| e.to_string())?).arg("bootstrap"))?;
    } else if !program.exists() {
        return Err(seed_abi_mismatch(&root));
    }
    // a change to the runtime's table reaches the seed through the programs that were
    // there before it
    Ok(program)
}

/// Every change to what `ir_driver` does makes a new seed. So a program from before the
/// seed is from before a pull, and may not go with this one.
fn is_older_than_seed(root: &Path, program: &Path) -> bool {
    let modified = |path: &Path| fs::metadata(path).and_then(|m| m.modified()).ok();
    matches!((modified(&root.join(SEED)), modified(program)), (Some(seed), Some(built)) if seed > built)
}

/// Become `pith_main`, with these arguments.
pub(crate) fn start(args: &[String]) -> Result<(), String> {
    let program = find()?;
    if env::var_os(STARTED).is_some() {
        return Err(format!("{} is older than this pith. Build it again with `pith bootstrap`", program.display()));
    }
    let mut command = Command::new(&program);
    if env::var_os("PITH_HOME").filter(|home| !home.is_empty()).is_none() {
        // the directory that std is in, whatever the working directory
        command.envs(install().or_else(checkout).map(|home| ("PITH_HOME", home)));
    }
    if env::var_os("PITH_HASH_SEED").is_none() {
        command.env("PITH_HASH_SEED", COMPILER_HASH_SEED);
    }
    command.args(args).env(STARTED, "1").env("PITH_NATIVE", env::current_exe().map_err(|e| e.to_string())?);
    Err(format!("could not run {}: {}", program.display(), replace_process(&mut command)))
}

#[cfg(unix)]
fn replace_process(command: &mut Command) -> std::io::Error {
    std::os::unix::process::CommandExt::exec(command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    #[test]
    fn a_checkout_is_known_by_its_seed_and_a_program_from_before_it_is_old() {
        let root = env::temp_dir().join(format!("pith-checkout-{}", std::process::id()));
        let (exe, seed, program) = (root.join("target/release/pith"), root.join(SEED), root.join("compiler/pith_main"));
        fs::create_dir_all(seed.parent().unwrap()).unwrap();
        assert_eq!(checkout_above(&exe), None);
        let write = |path: &Path, seconds: u64| {
            let file = fs::File::create(path).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)).unwrap();
        };
        write(&seed, 2_000);
        assert_eq!(checkout_above(&exe), Some(root.clone()));
        write(&program, 1_000);
        assert!(is_older_than_seed(&root, &program));
        write(&program, 3_000);
        assert!(!is_older_than_seed(&root, &program));
        fs::remove_dir_all(&root).unwrap();
    }
}
