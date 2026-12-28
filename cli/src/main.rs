//! The native half of `pith`.
//!
//! The command line is a Pith program, `compiler/pith_main`. This one starts it,
//! and does what needs the code generators, the linker, or no Pith program at all,
//! since it also builds the first ones of a fresh checkout:
//!
//! - `compile <file.pith> <out> [--tests] [--release] [--quiet]` compiles a source
//!   to an executable. `pith_main` calls it for `build`, `run` and `test`. It gets
//!   the IR from `compiler/ir_driver`, which it builds from
//!   `compiler/bootstrap/ir_driver.ir` when that is missing or stale.
//! - `build-ir <file.ir> <out>` compiles IR text, such as `PITH_DUMP_IR` writes.
//! - `runtime-facts <directory>` writes down what the LLVM backend and the count checker
//!   have to know about the runtime, for their tests.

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

use pipeline::{compile_to_object, object_from_unfinished_ir, write_object_and_link, Backend, Object};
use pith_backend_shared::count_facts::count_facts;
use std::path::Path;
use std::process::Command;
use std::{env, fs};

fn main() {
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let result = std::panic::catch_unwind(run_cli);
    std::panic::set_hook(previous_hook);

    let message = match result {
        Ok(Ok(())) => return,
        Ok(Err(message)) => message,
        Err(payload) => format!("internal compiler error: {}", panic_message(payload.as_ref())),
    };
    eprintln!("{message}");
    std::process::exit(1);
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> &str {
    if let Some(message) = payload.downcast_ref::<&str>() {
        return message;
    }
    payload.downcast_ref::<String>().map_or("unexpected panic", String::as_str)
}

fn run_cli() -> Result<(), String> {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["compile", source, output, ref options @ ..] => compile(source, output, options),
        ["compile", ..] => Err("Error: compile requires a source file and an output path".into()),
        ["build-ir", ir, output] => {
            let text = fs::read_to_string(ir).map_err(|e| format!("Error reading {ir}: {e}"))?;
            link(&object_from_unfinished_ir(&text, Backend::choose(false)?)?, output, false)
        }
        ["build-ir", ..] => Err("Error: build-ir requires an IR file and an output path".into()),
        ["runtime-facts", directory] => write_runtime_facts(Path::new(directory)),
        ["runtime-facts", ..] => Err("Error: runtime-facts requires a directory".into()),
        _ => start_frontend(&args),
    }
}

fn compile(source: &str, output: &str, options: &[&str]) -> Result<(), String> {
    if let Some(unknown) = options.iter().find(|o| !["--tests", "--release", "--quiet"].contains(o)) {
        return Err(format!("Error: unknown option '{unknown}' for compile"));
    }
    let backend = Backend::choose(options.contains(&"--release"))?;
    let object = compile_to_object(source, options.contains(&"--tests"), backend)?;
    link(&object, output, options.contains(&"--quiet"))
}

/// Write `facts.txt` for the count checker, and `runtime.txt` and `prelude.ll` for the
/// LLVM backend.
fn write_runtime_facts(directory: &Path) -> Result<(), String> {
    let llvm = pith_backend_llvm::handoff(0).map_err(|e| e.to_string())?;
    let written = fs::write(directory.join("facts.txt"), count_facts()).and_then(|()| llvm.write(directory));
    written.map_err(|e| format!("Error writing to {}: {e}", directory.display()))
}

/// Write the object file beside the executable, as `<output>.o`, and link it.
fn link(object: &Object, output: &str, quiet: bool) -> Result<(), String> {
    if !quiet {
        eprintln!("Compiled {} functions", object.functions);
    }
    write_object_and_link(object, &format!("{output}.o"), output)?;
    driver::stamp_if_ir_driver(output);
    if !quiet {
        eprintln!("Created: {output}");
    }
    Ok(())
}

/// Set for `pith_main`. One from before `compile` existed would start this program
/// for `build` again, and so on without an end.
const STARTED: &str = "PITH_FRONTEND_STARTED";

/// Become `pith_main`, with these arguments.
fn start_frontend(args: &[String]) -> Result<(), String> {
    let frontend = pith_program::FRONTEND.find().map_err(|e| format!("Error: {e}"))?;
    if env::var_os(STARTED).is_some() {
        return Err(format!("Error: {} is older than this pith. Build it again with `make self-host`", frontend.display()));
    }
    let mut command = Command::new(&frontend);
    toolchain::apply_compiler_env(&mut command);
    command.args(args).env(STARTED, "1").env("PITH_NATIVE", env::current_exe().map_err(|e| e.to_string())?);
    Err(format!("Error: could not run {}: {}", frontend.display(), replace_process(&mut command)))
}

#[cfg(unix)]
fn replace_process(command: &mut Command) -> std::io::Error {
    std::os::unix::process::CommandExt::exec(command)
}

#[cfg(not(unix))]
fn replace_process(command: &mut Command) -> std::io::Error {
    match command.status() {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(error) => error,
    }
}
