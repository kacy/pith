//! Source → text IR → contract validation → object → linked binary.
//!
//! `ir_driver` finishes the IR before a backend reads it: it leaves out what the
//! program can't run, and takes closures apart where it can (`backend/ir/finish.pith`).

use crate::count_check::{check_counts, CountCheck};
use crate::driver::{bootstrap_ir_driver_from_seed, find_ir_driver, ir_runtime_abi, IR_ABI_PREFIX};
use crate::pith_program::LLVM_DRIVER;
use crate::temp_run::{describe_exit, TempBuildDir};
use crate::toolchain::{apply_compiler_env, combined_output, safe_arg_path};
use pith_backend_shared::options::CompileOptions;
use pith_backend_shared::runtime_table::RUNTIME_ABI;
use std::env;
use std::fs;
use std::process::Command;

/// What compiles a program's IR to an object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Backend {
    Cranelift,
    Llvm,
}

impl Backend {
    /// LLVM for `--release`, or else what `PITH_BACKEND` says.
    pub(crate) fn choose(release: bool) -> Result<Self, String> {
        Self::from_setting(release, env::var("PITH_BACKEND").ok().as_deref())
    }

    pub(crate) fn from_setting(release: bool, setting: Option<&str>) -> Result<Self, String> {
        match setting {
            Some("llvm") => Ok(Self::Llvm),
            None | Some("cranelift" | "") => Ok(if release { Self::Llvm } else { Self::Cranelift }),
            Some(other) => Err(format!("PITH_BACKEND is '{other}'; it can be 'cranelift' or 'llvm'")),
        }
    }
}

pub(crate) fn dump_ir_if_requested(ir_text: &str) {
    if let Ok(dump_path) = env::var("PITH_DUMP_IR") {
        let stamped;
        let ir_text = if ir_runtime_abi(ir_text).is_some() {
            ir_text
        } else {
            stamped = format!("{}{}\n{}", IR_ABI_PREFIX, RUNTIME_ABI, ir_text);
            &stamped
        };
        let _ = fs::write(&dump_path, ir_text);
        eprintln!("IR dumped to {} ({} bytes)", dump_path, ir_text.len());
    }
}

/// The option that has `ir_driver` finish the IR. Closures stay whole in a build that
/// watches every access to one.
fn finishing_option() -> Result<&'static str, String> {
    let options = CompileOptions::from_env().map_err(|e| format!("Error compiling: {e}"))?;
    Ok(if options.inline_small_fns && options.fast_paths() { "--optimize" } else { "--live" })
}

/// Finish the text of a program's IR.
fn finished(ir_text: &str) -> Result<String, String> {
    let private = TempBuildDir::create(&env::temp_dir(), false).map_err(|e| e.to_string())?;
    let file = private.path().join("program.ir");
    fs::write(&file, ir_text).map_err(|e| format!("Error writing {}: {e}", file.display()))?;
    get_ir_from_compiler(&file.to_string_lossy(), &[finishing_option()?])
}

/// The IR that `ir_driver` makes of a file.
pub(crate) fn get_ir_from_compiler(path: &str, options: &[&str]) -> Result<String, String> {
    let driver = match find_ir_driver(path)? {
        Some(driver) => driver,
        None => bootstrap_ir_driver_from_seed()?,
    };
    let mut command = Command::new(&driver);
    apply_compiler_env(&mut command);
    let safe_path = safe_arg_path(path);
    let output = command
        .args(options)
        .arg(&safe_path)
        .output()
        .map_err(|e| format!("Error getting IR: run ir_driver: {}", e))?;
    if !output.status.success() {
        let combined = combined_output(&output);
        let status = describe_exit(&output.status);
        if combined.trim().is_empty() {
            return Err(format!(
                "Error getting IR: IR driver {} on {} with no diagnostics — this is a compiler bug, not a problem in your program",
                status, path
            ));
        }
        return Err(driver_failure_message(path, &combined));
    }
    let ir = String::from_utf8(output.stdout)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    // a clean exit with no emitted functions means the driver died
    // silently (an emitter bug); linking would fail later with a
    // baffling "undefined reference to main"
    if !has_functions(&ir) {
        return Err(format!(
            "Error getting IR: IR driver exited cleanly but emitted no functions for {} ({} bytes of IR) — this is a compiler bug, not a problem in your program",
            path,
            ir.len()
        ));
    }
    Ok(ir)
}

fn has_functions(ir_text: &str) -> bool {
    ir_text.lines().any(|l| l.starts_with("func "))
}

/// What to print when the IR driver fails with output. A diagnostic about the
/// program (`error[E...]`) is already the whole message, the same one
/// `pith check` prints. Anything else is the driver itself failing, so the
/// message says which stage it came from.
pub(crate) fn driver_failure_message(path: &str, output: &str) -> String {
    let output = output.trim_end();
    if output.contains("error[E") {
        return output.to_string();
    }
    format!("Error getting IR: IR driver failed on {}: {}", path, output)
}

pub(crate) use pith_backend_shared::ir::validate_combined_ir_contract;
use pith_backend_shared::externs::linked_libraries;

/// What a backend makes of a program.
#[derive(Debug)]
pub(crate) struct Object {
    bytes: Vec<u8>,
    pub(crate) functions: usize,
    /// the C libraries that the program names
    libraries: Vec<String>,
}

pub(crate) fn compile_to_object(path: &str, emit_tests: bool, backend: Backend) -> Result<Object, String> {
    // the ir driver says nothing when it cannot read its input, which would
    // be reported as a compiler bug, so a missing file is caught here
    readable_source(path)?;
    let mut options = vec!["--combined"];
    options.extend(emit_tests.then_some("--tests"));
    // the count checker reads marks, which finished ir does not have
    if CountCheck::from_env().is_some() {
        return object_from_unfinished_ir(&get_ir_from_compiler(path, &options)?, backend);
    }
    options.push(finishing_option()?);
    object_from_ir(&get_ir_from_compiler(path, &options)?, backend)
}

/// Compile IR that may hold marks and functions that the program can't run.
pub(crate) fn object_from_unfinished_ir(ir_text: &str, backend: Backend) -> Result<Object, String> {
    if !has_functions(ir_text) {
        return Err("Error compiling: the IR has no functions".into());
    }
    check_ir(ir_text)?;
    if let Some(check) = CountCheck::from_env() {
        check_counts(ir_text, check)?;
    }
    object_from_checked_ir(&finished(ir_text)?, backend)
}

/// Ok when `path` is a regular file this process can open for reading.
/// `check_readable_file` with an error that names the file.
pub(crate) fn readable_source(path: &str) -> Result<(), String> {
    check_readable_file(path).map_err(|e| format!("Error reading {}: {}", path, e))
}

pub(crate) fn check_readable_file(path: &str) -> std::io::Result<()> {
    if fs::File::open(path)?.metadata()?.is_dir() {
        return Err(std::io::ErrorKind::IsADirectory.into());
    }
    Ok(())
}

/// Compile finished IR.
pub(crate) fn object_from_ir(ir_text: &str, backend: Backend) -> Result<Object, String> {
    check_ir(ir_text)?;
    object_from_checked_ir(ir_text, backend)
}

fn check_ir(ir_text: &str) -> Result<(), String> {
    // dump before validating: the dump exists to debug bad IR, so it must
    // fire even when (especially when) the contract check rejects it
    dump_ir_if_requested(ir_text);

    if let Some(abi) = ir_runtime_abi(ir_text) {
        if abi != RUNTIME_ABI {
            return Err(format!(
                "this IR was compiled against runtime ABI {}, and this pith was built against {}: \
                 rebuild pith from the checkout the IR came from (cargo build --release)",
                abi, RUNTIME_ABI
            ));
        }
    }
    validate_combined_ir_contract(ir_text)
}

fn object_from_checked_ir(ir_text: &str, backend: Backend) -> Result<Object, String> {
    let (bytes, functions) = match backend {
        Backend::Llvm => llvm_object(ir_text),
        Backend::Cranelift => cranelift_object(ir_text),
    }?;
    Ok(Object { bytes, functions, libraries: linked_libraries(ir_text)? })
}

fn cranelift_object(ir_text: &str) -> Result<(Vec<u8>, usize), String> {
    use pith_backend_cranelift::create_codegen;
    use pith_backend_cranelift::finalize_module;
    use pith_backend_cranelift::ir_consumer::compile_from_ir;

    let mut codegen = create_codegen().map_err(|e| format!("Error creating codegen: {}", e))?;
    let runtime_funcs = pith_backend_cranelift::declare_runtime_functions(&mut codegen.module)
        .map_err(|e| format!("Error declaring runtime: {}", e))?;
    let funcs = compile_from_ir(&mut codegen, ir_text, &runtime_funcs)
        .map_err(|e| format!("Error compiling: {}", e))?;
    let bytes = finalize_module(codegen.module).map_err(|e| format!("Error finalizing: {}", e))?;
    Ok((bytes, funcs.len()))
}

/// Write an object file to `obj_path` and link it into `exe_path`.
pub(crate) fn write_object_and_link(
    object: &Object,
    obj_path: &str,
    exe_path: &str,
) -> Result<(), String> {
    use pith_backend_shared::linker::build_executable;

    fs::write(obj_path, &object.bytes).map_err(|e| format!("Error writing object: {}", e))?;
    build_executable(obj_path, &object.libraries, exe_path)
        .map_err(|e| format!("Error linking {}: {}", exe_path, e))
}

/// Compile through the LLVM backend, a Pith program that works in files.
fn llvm_object(ir_text: &str) -> Result<(Vec<u8>, usize), String> {
    pith_backend_llvm::check_tools()?;
    let driver = LLVM_DRIVER.find()?;
    let keep = env::var("PITH_LLVM_KEEP").is_ok();
    let private = TempBuildDir::create(&env::temp_dir(), keep).map_err(|e| e.to_string())?;
    let dir = private.path();
    if keep {
        eprintln!("llvm: keeping {}", dir.display());
    }
    let functions = pith_backend_llvm::build(ir_text, dir, &driver).map_err(|e| e.to_string())?;
    let bytes = fs::read(dir.join("all.o")).map_err(|e| e.to_string())?;
    Ok((bytes, functions))
}
