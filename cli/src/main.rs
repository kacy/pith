//! The native half of `pith`.
//!
//! The command line, `compiler/pith_main`, is a Pith program, and it does all of the work
//! but this:
//!
//! - `object <file.ir> <out.o> [--quiet]` compiles finished IR with Cranelift.
//! - `build-info` prints what a build has to know about this program and its settings.
//! - `runtime-facts <directory>` writes down what the LLVM backend and the count checker
//!   have to know about the runtime.
//! - `bootstrap` builds the first `ir_driver` and `pith_main` of a checkout.
//!
//! Any other command starts `pith_main`.

mod bootstrap;
mod frontend;

use pith_backend_cranelift::ir_consumer::compile_from_ir;
use pith_backend_shared::count_facts::count_facts;
use pith_backend_shared::options::{CompileOptions, TargetCpu};
use pith_backend_shared::runtime_table::RUNTIME_ABI;
use std::path::Path;
use std::{env, fs};

/// The first line of the IR that `PITH_DUMP_IR` writes, and so of the seed: the runtime
/// function table that the IR was made for. Cranelift skips the line.
const IR_ABI_PREFIX: &str = "runtime_abi ";

fn main() {
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let result = std::panic::catch_unwind(run);
    std::panic::set_hook(previous_hook);

    let message = match result {
        Ok(Ok(())) => return,
        Ok(Err(message)) => message,
        Err(payload) => format!("internal compiler error: {}", panic_message(payload.as_ref())),
    };
    eprintln!("error: {message}");
    std::process::exit(1);
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> &str {
    if let Some(message) = payload.downcast_ref::<&str>() {
        return message;
    }
    payload.downcast_ref::<String>().map_or("unexpected panic", String::as_str)
}

fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["object", ir, output, ref options @ ..] => {
            let functions = compile_object(Path::new(ir), Path::new(output))?;
            if !options.contains(&"--quiet") {
                eprintln!("Compiled {functions} functions");
            }
            Ok(())
        }
        ["build-info"] => print_build_info(),
        ["runtime-facts", directory] => write_runtime_facts(Path::new(directory)),
        ["bootstrap"] => bootstrap::bootstrap(&frontend::checkout().ok_or("this pith is not in a checkout")?),
        _ => frontend::start(&args),
    }
}

/// Compile a file of finished IR, and return how many functions it has.
fn compile_object(ir: &Path, output: &Path) -> Result<usize, String> {
    let text = fs::read_to_string(ir).map_err(|e| format!("cannot read {}: {e}", ir.display()))?;
    let mut codegen = pith_backend_cranelift::create_codegen().map_err(|e| e.to_string())?;
    let runtime = pith_backend_cranelift::declare_runtime_functions(&mut codegen.module).map_err(|e| e.to_string())?;
    let functions = compile_from_ir(&mut codegen, &text, &runtime).map_err(|e| e.to_string())?;
    let bytes = pith_backend_cranelift::finalize_module(codegen.module).map_err(|e| e.to_string())?;
    fs::write(output, bytes).map_err(|e| format!("cannot write {}: {e}", output.display()))?;
    Ok(functions.len())
}

/// The runtime's function table by its hash, and the option that has `ir_driver` finish
/// the IR, and whether the library fits this build. Closures stay whole in a build that watches
/// every access to one. A setting that no build accepts is an error here, ahead of any work.
fn print_build_info() -> Result<(), String> {
    let cpu = TargetCpu::from_env().map_err(|e| e.to_string())?;
    let options = CompileOptions::from_env().map_err(|e| e.to_string())?;
    let is_direct = options.inline_small_fns && options.fast_paths();
    let has_library = options.fit_library() && cpu == TargetCpu::Baseline;
    println!("abi {RUNTIME_ABI}\nfinish {}", if is_direct { "--optimize" } else { "--live" });
    println!("library {}", if has_library { "yes" } else { "no" });
    Ok(())
}

/// Write `facts.txt` for the count checker, and `runtime.txt` and `prelude.ll` for the
/// LLVM backend.
fn write_runtime_facts(directory: &Path) -> Result<(), String> {
    let llvm = pith_backend_llvm::handoff().map_err(|e| e.to_string())?;
    let written = fs::write(directory.join("facts.txt"), count_facts()).and_then(|()| llvm.write(directory));
    written.map_err(|e| format!("cannot write to {}: {e}", directory.display()))
}
