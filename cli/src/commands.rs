//! Top-level CLI command handlers returning structured exit codes / errors
//! so RAII guards always clean up before process exit.

use crate::args::{print_usage, Command as CliCommand, FileArgs, TestOpts};
use crate::driver::{resolve_driver_for_frontend, stamp_if_ir_driver};
use crate::pipeline::{
    compile_to_object, default_exe_path, object_from_ir, readable_source, write_and_link, write_object_and_link, Backend,
};
use crate::temp_run::{child_exit_code, run_temp_paths, TempBuildDir};
use crate::toolchain::{apply_compiler_env, apply_program_env, find_self_hosted_compiler, run_frontend_capture};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Walk up from `target_path` (or fall back to cwd) looking for a `pith.toml`
/// package root, matching `compiler/driver.pith::dr_find_package_root`.
pub(crate) fn find_package_root(target_path: &str) -> Option<PathBuf> {
    let cwd = env::current_dir().ok()?;
    let target = Path::new(target_path);
    let abs = if target.is_absolute() {
        target.to_path_buf()
    } else {
        cwd.join(target)
    };
    let mut cur = if abs.is_dir() {
        abs
    } else {
        abs.parent()?.to_path_buf()
    };
    for _ in 0..32 {
        if cur.join("pith.toml").is_file() {
            return Some(cur);
        }
        if !cur.pop() {
            break;
        }
    }
    if cwd.join("pith.toml").is_file() {
        return Some(cwd);
    }
    None
}

/// Enforce `PITH_FROZEN=1` and `PITH_OFFLINE=1` before native `pith build`,
/// `pith run`, or `pith test` compiles a package target, matching the checks
/// `compiler/pith_main` runs for `check`, `lint`, `doc`, and `package *`.
fn enforce_package_env_flags(target_path: &str) -> Result<(), String> {
    let frozen = env::var("PITH_FROZEN").ok().as_deref() == Some("1");
    let offline = env::var("PITH_OFFLINE").ok().as_deref() == Some("1");
    if !frozen && !offline {
        return Ok(());
    }
    // Avoid re-running when already verified by `pith package ...` delegating here.
    if env::var("PITH_PKG_ENV_VERIFIED").ok().as_deref() == Some("1") {
        return Ok(());
    }
    let Some(pkg_root) = find_package_root(target_path) else {
        return Ok(());
    };
    // Match `package_verify_flags_at` in compiler/package_cli.pith: under
    // PITH_OFFLINE=1 without PITH_FROZEN=1, only verify locked entries when
    // pith.lock already exists, and never write a new pith.lock to disk.
    if !frozen && !pkg_root.join("pith.lock").is_file() {
        return Ok(());
    }
    let compiler = find_self_hosted_compiler().map_err(|e| {
        format!(
            "Error: PITH_FROZEN/PITH_OFFLINE verification requires self-hosted compiler: {}",
            e
        )
    })?;
    let mut cmd = Command::new(&compiler);
    apply_compiler_env(&mut cmd);
    cmd.current_dir(&pkg_root);
    cmd.env("PITH_PKG_ENV_VERIFIED", "1");
    if frozen {
        cmd.args(["package", "lock", "--frozen"]);
        if offline {
            cmd.arg("--offline");
        }
    } else {
        cmd.args(["package", "fetch", "--offline"]);
    }
    let output = cmd
        .output()
        .map_err(|e| format!("Failed to verify package lockfile: {}", e))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if !stderr.trim().is_empty() {
            stderr.trim().to_string()
        } else if !stdout.trim().is_empty() {
            stdout.trim().to_string()
        } else {
            "package lockfile verification failed".to_string()
        };
        return Err(detail);
    }
    Ok(())
}

pub(crate) fn run(command: CliCommand) -> Result<i32, String> {
    match command {
        CliCommand::Build(args) => {
            cmd_build(&args)?;
            Ok(0)
        }
        CliCommand::BuildIr { ir_path, output } => {
            cmd_build_ir(&ir_path, &output)?;
            Ok(0)
        }
        CliCommand::Run(args) => compile_and_run(&args.path, args.release, None),
        CliCommand::Test(opts) => compile_and_run(&opts.file, opts.release, Some(&opts)),
        CliCommand::Frontend(args) => delegate_to_frontend(&args),
        CliCommand::Parse { path } => {
            let ast = readable_source(&path).and_then(|_| run_frontend_capture("parse", &path))?;
            println!("{}", ast);
            Ok(0)
        }
        CliCommand::Lex { path } => {
            let tokens = readable_source(&path).and_then(|_| run_frontend_capture("lex", &path))?;
            println!("{}", tokens);
            Ok(0)
        }
        CliCommand::Version => {
            println!("pith {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        CliCommand::Help => {
            print_usage();
            Ok(0)
        }
    }
}

fn finish_build(bytes: &[u8], func_count: usize, exe_path: &str) -> Result<(), String> {
    eprintln!("Compiled {} functions", func_count);
    write_and_link(bytes, &format!("{}.o", exe_path), exe_path)?;
    stamp_if_ir_driver(exe_path);
    Ok(())
}

/// Compile a file to an executable at its `-o` path, or next to the source
/// without its `.pith` when no output is given. The object file is written
/// beside the executable as `<exe>.o`.
fn cmd_build(args: &FileArgs) -> Result<(), String> {
    let path = args.path.as_str();
    enforce_package_env_flags(path)?;
    let exe_path = args.output.as_deref().or_else(|| default_exe_path(path)).ok_or_else(|| {
        format!(
            "Error: {} does not end in .pith, so there is no default output name; pass -o <out>",
            path
        )
    })?;
    let (bytes, func_count) = compile_to_object(path, false, Backend::choose(args.release)?)?;
    finish_build(&bytes, func_count, exe_path)
}

/// Compile a combined IR text file straight to a native binary. Pairs with
/// PITH_DUMP_IR (which writes such a file) and backs the bootstrap seed.
fn cmd_build_ir(ir_path: &str, exe_path: &str) -> Result<(), String> {
    let ir_text =
        fs::read_to_string(ir_path).map_err(|e| format!("Error reading {}: {}", ir_path, e))?;
    let (bytes, func_count) = object_from_ir(&ir_text, Backend::choose(false)?)?;
    finish_build(&bytes, func_count, exe_path)
}

/// Compile `path` (with its tests when `test_opts` is `Some`) to a temporary
/// binary, run it, and return its exit status. The binary and object are built
/// in a private directory removed automatically on drop unless
/// `PITH_KEEP_RUN_ARTIFACTS` is set.
fn compile_and_run(path: &str, release: bool, test_opts: Option<&TestOpts>) -> Result<i32, String> {
    enforce_package_env_flags(path)?;
    let (bytes, _) = compile_to_object(path, test_opts.is_some(), Backend::choose(release)?)?;
    let keep_artifacts = env::var("PITH_KEEP_RUN_ARTIFACTS").is_ok();
    let temp_root = env::temp_dir();
    let dir = TempBuildDir::create(&temp_root, keep_artifacts).map_err(|e| {
        format!(
            "Error creating a build directory in {}: {}",
            temp_root.display(),
            e
        )
    })?;

    let (exe_path, obj_path) = run_temp_paths(dir.path(), path);
    write_object_and_link(
        &bytes,
        &obj_path.to_string_lossy(),
        &exe_path.to_string_lossy(),
    )?;

    let mut cmd = Command::new(&exe_path);
    apply_program_env(&mut cmd);
    if let Some(opts) = test_opts {
        opts.apply_env(&mut cmd);
    }
    let status = match cmd.spawn() {
        Ok(mut child) => {
            // Enter IgnoreSigint strictly AFTER spawn so the child inherits SIG_DFL.
            #[cfg(unix)]
            let _sig_guard = crate::signals::IgnoreSigint::enter();
            child.wait()
        }
        Err(e) => Err(e),
    };
    drop(dir);

    match status {
        Ok(s) if s.success() => Ok(0),
        Ok(s) => Ok(child_exit_code(path, &s)),
        Err(e) => Err(format!("Error running {}: {}", exe_path.display(), e)),
    }
}

fn delegate_to_frontend(args: &[String]) -> Result<i32, String> {
    let compiler = find_self_hosted_compiler().map_err(|e| format!("Error: {}", e))?;

    let mut command = Command::new(&compiler);
    apply_compiler_env(&mut command);
    command.args(args);
    if let Ok(current_exe) = env::current_exe() {
        if let Some(driver) = resolve_driver_for_frontend() {
            command.env("PITH_IR_DRIVER", driver);
        }
        command.env("PITH_NATIVE", current_exe);
    }
    let status = command
        .status()
        .map_err(|e| format!("Failed to run self-hosted compiler: {}", e))?;

    if status.success() {
        Ok(0)
    } else {
        Ok(status.code().unwrap_or(1))
    }
}
