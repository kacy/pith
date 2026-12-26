//! Source → text IR → contract validation → Cranelift object → linked binary.

use crate::driver::{bootstrap_ir_driver_from_seed, find_ir_driver, ir_runtime_abi, IR_ABI_PREFIX};
use crate::temp_run::{describe_exit, TempBuildDir};
use crate::toolchain::{apply_compiler_env, combined_output, safe_arg_path};
use pith_backend_shared::options::TargetCpu;
use pith_backend_shared::runtime_table::RUNTIME_ABI;
use std::env;
use std::fs;
use std::process::Command;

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

pub(crate) fn get_ir_from_compiler(path: &str, emit_tests: bool) -> Result<String, String> {
    let driver = match find_ir_driver(path)? {
        Some(driver) => driver,
        None => bootstrap_ir_driver_from_seed()?,
    };
    let mut command = Command::new(&driver);
    apply_compiler_env(&mut command);
    command.arg("--combined");
    if emit_tests {
        command.arg("--tests");
    }
    let safe_path = safe_arg_path(path);
    let output = command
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
    if !ir.lines().any(|l| l.starts_with("func ")) {
        return Err(format!(
            "Error getting IR: IR driver exited cleanly but emitted no functions for {} ({} bytes of IR) — this is a compiler bug, not a problem in your program",
            path,
            ir.len()
        ));
    }
    Ok(ir)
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

pub(crate) fn compile_to_object(path: &str, emit_tests: bool) -> Result<(Vec<u8>, usize), String> {
    // the ir driver says nothing when it cannot read its input, which would
    // be reported as a compiler bug, so a missing file is caught here
    readable_source(path)?;
    let ir_text = get_ir_from_compiler(path, emit_tests)?;
    object_from_ir(&ir_text)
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

pub(crate) fn object_from_ir(ir_text: &str) -> Result<(Vec<u8>, usize), String> {
    use pith_backend_cranelift::create_codegen;
    use pith_backend_cranelift::finalize_module;
    use pith_backend_cranelift::ir_consumer::compile_from_ir;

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
    validate_combined_ir_contract(ir_text)?;

    if env::var("PITH_BACKEND").is_ok_and(|v| v == "llvm") {
        return llvm_object(ir_text);
    }

    let mut codegen = create_codegen().map_err(|e| format!("Error creating codegen: {}", e))?;
    let runtime_funcs = pith_backend_cranelift::declare_runtime_functions(&mut codegen.module)
        .map_err(|e| format!("Error declaring runtime: {}", e))?;
    let funcs = compile_from_ir(&mut codegen, ir_text, &runtime_funcs)
        .map_err(|e| format!("Error compiling: {}", e))?;
    let bytes = finalize_module(codegen.module).map_err(|e| format!("Error finalizing: {}", e))?;
    Ok((bytes, funcs.len()))
}

/// The executable `pith build` writes for `path`: the path without its
/// trailing `.pith`. Only the last extension goes, so a directory named
/// `foo.pith` keeps its name. None when nothing would be left of the file
/// name, or when there is no `.pith` to strip and the output would
/// overwrite the source.
pub(crate) fn default_exe_path(path: &str) -> Option<&str> {
    path.strip_suffix(".pith")
        .filter(|stem| !stem.is_empty() && !stem.ends_with('/'))
}

/// Write an object file to `obj_path` and link it into `exe_path`.
pub(crate) fn write_object_and_link(
    bytes: &[u8],
    obj_path: &str,
    exe_path: &str,
) -> Result<(), String> {
    use pith_backend_shared::linker::build_executable;

    fs::write(obj_path, bytes).map_err(|e| format!("Error writing object: {}", e))?;
    build_executable(obj_path, exe_path)
        .map_err(|e| format!("Error linking {}: {}", exe_path, e))
}

/// Write an object file, link it into `exe_path`, and announce the created output.
pub(crate) fn write_and_link(bytes: &[u8], obj_path: &str, exe_path: &str) -> Result<(), String> {
    write_object_and_link(bytes, obj_path, exe_path)?;
    eprintln!("Created: {}", exe_path);
    Ok(())
}

/// Compile through the experimental LLVM backend: write the modules, run
/// clang on each, and hand back one relocatable object.
fn llvm_object(ir_text: &str) -> Result<(Vec<u8>, usize), String> {
    let set = |name: &str, default: &str| env::var(name).unwrap_or_else(|_| default.into());
    let shards = set("PITH_LLVM_SHARDS", "0").parse::<usize>().unwrap_or(0);
    let native = TargetCpu::from_env().map_err(|e| e.to_string())? == TargetCpu::Native;
    let address = env::var("PITH_SANITIZE").is_ok_and(|v| v.trim() == "address");
    let began = std::time::Instant::now();
    let module = pith_backend_llvm::emit(ir_text, shards).map_err(|e| e.to_string())?;
    let emitted = began.elapsed();
    let keep = env::var("PITH_LLVM_KEEP").is_ok();
    let private = TempBuildDir::create(&env::temp_dir(), keep).map_err(|e| e.to_string())?;
    let dir = private.path();
    let level = set("PITH_LLVM_OPT", "-O2");
    let extra = set("PITH_LLVM_FLAGS", "");
    let count = module.shards.len();
    let objects: Vec<_> = std::thread::scope(|scope| {
        let jobs: Vec<_> = module.shards.iter().enumerate().map(|(i, shard)| {
            let (level, extra, sources) = (&level, &extra, &module.sources);
            scope.spawn(move || -> Result<std::path::PathBuf, String> {
                let source = dir.join(format!("{i}.ll"));
                let assembly = dir.join(format!("{i}.s"));
                let object = dir.join(format!("{i}.o"));
                fs::write(&source, &shard.text).map_err(|e| e.to_string())?;
                let started = std::time::Instant::now();
                let run = |cmd: &mut Command| -> Result<(), String> {
                    let run = cmd.output().map_err(|e| format!("{cmd:?}: {e}"))?;
                    let ok = run.status.success();
                    ok.then_some(()).ok_or_else(|| format!("{cmd:?}:\n{}", String::from_utf8_lossy(&run.stderr)))
                };
                if shard.cheap && level != "-O0" {
                    let small = dir.join(format!("{i}.bc"));
                    let passes = "-passes=always-inline,function(sroa,early-cse,simplifycfg,dce)";
                    run(Command::new("opt").arg(passes).arg(&source).arg("-o").arg(&small))?;
                    run(Command::new("llc").args(["-O0", "-relocation-model=pic", "-filetype=asm"]).arg(&small).arg("-o").arg(&assembly))?;
                } else {
                    let mut cmd = Command::new("clang");
                    cmd.args(["-S", "-fPIC", "-Wno-override-module"]).arg(level).args(extra.split_whitespace());
                    cmd.args(native.then_some("-march=native"));
                    // for some cpus llvm turns `min` and `max` in a loop into
                    // jumps, which is much slower when the cpu can't predict them
                    #[cfg(target_arch = "x86_64")]
                    cmd.args(["-mllvm", "-x86-cmov-converter=false"]);
                    cmd.args(address.then_some("-fsanitize=address"));
                    run(cmd.arg(&source).arg("-o").arg(&assembly))?;
                }
                let text = fs::read_to_string(&assembly).map_err(|e| e.to_string())?;
                fs::write(&assembly, sources.tables(&text, i, count)).map_err(|e| e.to_string())?;
                run(Command::new("clang").arg("-c").arg(&assembly).arg("-o").arg(&object))?;
                if env::var("PITH_LLVM_TIME").is_ok_and(|v| v == "2") {
                    eprintln!("llvm: shard {i} {} bytes {:?}", shard.text.len(), started.elapsed());
                }
                Ok(object)
            })
        }).collect();
        jobs.into_iter().map(|j| j.join().unwrap_or_else(|_| Err("clang thread".into()))).collect::<Result<Vec<_>, _>>()
    })?;
    if env::var("PITH_LLVM_TIME").is_ok() {
        eprintln!("llvm: emit {:?}, clang {:?}, {} shards", emitted, began.elapsed() - emitted, objects.len());
    }
    let whole = if objects.len() == 1 {
        objects[0].clone()
    } else {
        let whole = dir.join("all.o");
        let run = Command::new("ld").arg("-r").args(&objects).arg("-o").arg(&whole).output().map_err(|e| e.to_string())?;
        if !run.status.success() {
            return Err(String::from_utf8_lossy(&run.stderr).into_owned());
        }
        whole
    };
    let bytes = fs::read(&whole).map_err(|e| e.to_string())?;
    if keep {
        eprintln!("llvm: kept {}", dir.display());
    }
    Ok((bytes, module.functions))
}
