//! Builds the first Pith programs of a checkout. The compiler is a Pith program, so a
//! fresh clone has nothing to build it with. The IR of `ir_driver` is in the repository
//! for that. It needs only this program, and `ir_driver` then compiles `pith_main`, which
//! builds everything else.

use crate::frontend::{COMPILER_HASH_SEED, SEED};
use crate::{compile_object, IR_ABI_PREFIX};
use pith_backend_shared::runtime_table::RUNTIME_ABI;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::Command;
use std::{env, fs};

/// The runtime ABI that the seed was made for, from its first line.
pub(crate) fn seed_abi(root: &Path) -> Option<String> {
    let mut first = String::new();
    BufReader::new(fs::File::open(root.join(SEED)).ok()?).read_line(&mut first).ok()?;
    Some(first.strip_prefix(IR_ABI_PREFIX)?.trim().to_string())
}

/// The refusal of a seed made for another function table: the calls in it could reach the
/// wrong function.
pub(crate) fn seed_abi_mismatch(root: &Path) -> String {
    format!(
        "{} was generated against runtime ABI {}, and this pith was built against {RUNTIME_ABI}. \
         rebuild pith from this checkout (cargo build --release)",
        root.join(SEED).display(),
        seed_abi(root).as_deref().unwrap_or("(none recorded)"),
    )
}

/// Build both programs. This process does nothing else, and it drops every setting: they
/// are for the program that the user builds.
pub(crate) fn bootstrap(root: &Path) -> Result<(), String> {
    if seed_abi(root).as_deref() != Some(RUNTIME_ABI) {
        return Err(seed_abi_mismatch(root));
    }
    // the linker of a sanitizer build puts the sanitizer into everything that it links
    if env::var_os("PITH_SANITIZE").is_some_and(|sanitizer| !sanitizer.is_empty()) {
        env::remove_var("CC");
    }
    let settings = env::vars_os().map(|(name, _)| name).filter(|name| name.to_string_lossy().starts_with("PITH_"));
    settings.for_each(|name| env::remove_var(name));
    let compiler = root.join("compiler");
    let driver = compiler.join("ir_driver");
    eprintln!("building {}", driver.display());
    build(&root.join(SEED), &driver)?;
    fs::write(compiler.join("ir_driver.abi"), RUNTIME_ABI).map_err(|e| e.to_string())?;

    let program = compiler.join("pith_main");
    eprintln!("building {}", program.display());
    let ir = unfinished(&program, "ir");
    let mut command = Command::new(&driver);
    command.args(["--combined", "--optimize", "--output"]).arg(&ir).arg(program.with_extension("pith"));
    let built = run(command.env("PITH_HOME", root).env("PITH_HASH_SEED", COMPILER_HASH_SEED)).and_then(|()| build(&ir, &program));
    let _ = fs::remove_file(&ir);
    built
}

/// A name for a file of this process, so that builds that run at once keep apart.
fn unfinished(program: &Path, extension: &str) -> std::path::PathBuf {
    program.with_extension(format!("{}.{extension}", std::process::id()))
}

/// Compile a file of IR and link it. The program replaces the one before it at once.
fn build(ir: &Path, program: &Path) -> Result<(), String> {
    let (object, linked) = (unfinished(program, "o"), unfinished(program, "new"));
    let runtime = env::current_exe().map_err(|e| e.to_string())?.with_file_name("libpith_runtime.a");
    compile_object(ir, &object)?;
    let mut linker = Command::new(env::var_os("CC").filter(|cc| !cc.is_empty()).unwrap_or("cc".into()));
    linker.arg("-o").args([&linked, &object, &runtime]).args(["-lpthread", "-lm"]);
    linker.args(if cfg!(target_os = "macos") { "-Wl,-dead_strip" } else { "-ldl -Wl,--gc-sections -s" }.split(' '));
    let done = run(&mut linker).and_then(|()| fs::rename(&linked, program).map_err(|e| e.to_string()));
    let _ = fs::remove_file(&object);
    done
}

pub(crate) fn run(command: &mut Command) -> Result<(), String> {
    let name = command.get_program().to_string_lossy().into_owned();
    match command.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("{name} failed ({status})")),
        Err(e) => Err(format!("could not run {name}: {e}")),
    }
}
