//! Linking and executable generation
//!
//! Links object files with the runtime library to create executables.

use crate::CompileError;
use std::process::Command;

/// Linker arguments that differ between the GNU toolchain and Apple's ld. Both
/// lists express the same two intentions:
///
/// - Drop runtime code the program never references: a hello world pulls in
///   `print` but not the crypto/net/json it doesn't call. Runtime functions the
///   compiler emits are referenced by name, so anything a program actually uses
///   stays live; only genuinely dead sections go.
/// - Strip symbols from the release binary. This is the bulk of the size: an
///   unstripped hello world is ~4x its stripped self.
#[cfg(target_os = "macos")]
const PLATFORM_LINK_ARGS: &[&str] = &[
    // Apple's ld spells --gc-sections as -dead_strip, has no libdl (dlopen
    // lives in libSystem), and rejects -s as obsolete. -x is its closest
    // equivalent: drop local symbols, keep the ones dyld needs.
    "-Wl,-dead_strip",
    "-Wl,-x",
];

#[cfg(not(target_os = "macos"))]
const PLATFORM_LINK_ARGS: &[&str] = &["-ldl", "-Wl,--gc-sections", "-s"];

/// Prefix relative paths starting with `-` or `@` with `./` so the system
/// linker driver never interprets a filename as a CLI flag or GCC/Clang
/// `@file` response file.
fn safe_linker_path(path: &str) -> std::borrow::Cow<'_, str> {
    if path.starts_with('-') || path.starts_with('@') {
        std::borrow::Cow::Owned(format!("./{}", path))
    } else {
        std::borrow::Cow::Borrowed(path)
    }
}

/// Link object files with runtime to create executable
pub fn link_executable(
    obj_file: &str,
    runtime_lib: &str,
    output: &str,
) -> Result<(), CompileError> {
    // the system c compiler drives the link: $CC when set, otherwise `cc`,
    // which every linux toolchain and the xcode command line tools provide
    let linker = std::env::var("CC")
        .ok()
        .filter(|cc| !cc.is_empty())
        .unwrap_or_else(|| "cc".to_string());
    let mut cmd = Command::new(&linker);

    let safe_output = safe_linker_path(output);
    let safe_obj = safe_linker_path(obj_file);
    let safe_runtime = safe_linker_path(runtime_lib);

    cmd.arg("-o")
        .arg(safe_output.as_ref())
        .arg(safe_obj.as_ref())
        .arg(safe_runtime.as_ref())
        .arg("-lpthread") // Required by our runtime
        .arg("-lm"); // Math library

    // a profiler can only attribute cost to names it can see. callgrind and
    // perf report a stripped binary as anonymous addresses, so a measurement
    // build keeps the symbol table; the size cost is the reason stripping is
    // the default and this is opt-in.
    let keep_symbols = std::env::var("PITH_KEEP_SYMBOLS").is_ok_and(|v| v == "1");
    for arg in PLATFORM_LINK_ARGS {
        let strips_symbols = *arg == "-s" || *arg == "-Wl,-x";
        if !(keep_symbols && strips_symbols) {
            cmd.arg(arg);
        }
    }

    let output_result = cmd
        .output()
        .map_err(|e| {
            CompileError::ModuleError(format!(
                "Failed to run linker `{}`: {} (install a c compiler, or set CC)",
                linker, e
            ))
        })?;

    if !output_result.status.success() {
        let stderr = String::from_utf8_lossy(&output_result.stderr);
        return Err(CompileError::ModuleError(format!(
            "Linking failed: {}",
            stderr
        )));
    }

    Ok(())
}

/// Get the path to the runtime static library
pub fn get_runtime_lib_path() -> String {
    if let Ok(path) = std::env::var("PITH_RUNTIME_LIB") {
        if !path.is_empty() {
            // Respect an explicit override strictly — never silently fall back
            // to another archive if the caller-specified path does not exist.
            return path;
        }
    }

    // the archive that sits beside THIS pith binary is the one cargo built
    // alongside it, so it is the only candidate guaranteed to match the
    // compiler in use. it has to win: a repo checked out with more than one
    // cargo workspace can hold an older `target/release/libpith_runtime.a`
    // relative to the working directory, and picking by path order linked
    // that stale archive instead, and silently, since the link succeeds and the
    // binary merely behaves like an older runtime. that cost real debugging
    // time (runtime changes appeared to have no effect at all) and could
    // ship a binary built from code nobody has.
    // an install keeps it in <home>/lib, next to the <home>/bin holding pith.
    // Never fall back to CWD-relative paths, which would allow an untrusted
    // directory to hijack linked code.
    if let Some(dir) = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .ok()
        .and_then(|exe| exe.parent().map(|p| p.to_path_buf()))
    {
        for beside in [
            dir.join("libpith_runtime.a"),
            dir.join("../lib/libpith_runtime.a"),
        ] {
            if beside.exists() {
                return beside.to_string_lossy().to_string();
            }
        }
        return dir.join("libpith_runtime.a").to_string_lossy().to_string();
    }

    "libpith_runtime.a".to_string()
}

/// Rebuild the runtime static library if sources are newer than the .a file.
/// This ensures `pith run` always links against an up-to-date runtime.
fn rebuild_runtime_if_stale(runtime_lib: &str) -> Result<(), CompileError> {
    // Respect an explicit caller override without invoking cargo against the
    // checkout's default archive.
    if std::env::var_os("PITH_RUNTIME_LIB").is_some_and(|v| !v.is_empty()) {
        return Ok(());
    }
    // Find the pith executable to determine the workspace root; canonicalize so
    // a symlinked binary still locates its checkout cleanly.
    let exe = std::env::current_exe().map_err(|e| {
        CompileError::ModuleError(format!("Failed to locate current executable: {}", e))
    })?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let Some(workspace_root) = exe
        .parent() // target/release or target/debug
        .and_then(|p| p.parent()) // target
        .and_then(|p| p.parent()) // workspace root
        .map(|p| p.to_path_buf())
    else {
        return Ok(());
    };

    // `workspace_root` is the cargo workspace holding this binary (the exe is
    // at <workspace>/target/release/pith), so the runtime sources sit at
    // <workspace>/runtime/src. joining "cranelift/runtime/src" looked right
    // but resolved one level too deep, so the directory never existed and
    // this guard returned early on every build, leaving the staleness check
    // that is supposed to protect against linking old runtime code doing
    // nothing at all. the second candidate keeps a repo-root layout working.
    let runtime_root = [
        workspace_root.join("runtime"),
        workspace_root.join("cranelift/runtime"),
    ]
    .into_iter()
    .find(|p| p.join("src").exists());
    let Some(runtime_root) = runtime_root else {
        return Ok(());
    };
    let runtime_src = runtime_root.join("src");

    // Check if runtime lib is older than any source, build script, manifest,
    // or the shared runtime ABI table.
    let lib_mtime = std::fs::metadata(runtime_lib)
        .and_then(|m| m.modified())
        .ok();

    let needs_rebuild = if let Some(lib_time) = lib_mtime {
        let extra_newer = [
            runtime_root.join("build.rs"),
            runtime_root.join("Cargo.toml"),
            workspace_root.join("runtime-abi/runtime_functions.txt"),
            workspace_root.join("cranelift/runtime-abi/runtime_functions.txt"),
        ]
        .iter()
        .any(|p| {
            std::fs::metadata(p)
                .and_then(|m| m.modified())
                .is_ok_and(|mtime| mtime > lib_time)
        });
        extra_newer || has_rust_source_newer_than(&runtime_src, lib_time)
    } else {
        true // lib doesn't exist, rebuild
    };

    if needs_rebuild {
        let is_debug = std::path::Path::new(runtime_lib)
            .parent()
            .and_then(|p| p.file_name())
            .is_some_and(|name| name == "debug");
        let mut args = vec!["build"];
        if !is_debug {
            args.push("--release");
        }
        args.extend(["-p", "pith-runtime"]);
        let output = Command::new("cargo")
            .args(&args)
            .current_dir(&workspace_root)
            .output()
            .map_err(|e| CompileError::ModuleError(format!("Failed to rebuild runtime: {}", e)))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            if detail.is_empty() {
                return Err(CompileError::ModuleError(
                    "Failed to rebuild runtime library".to_string(),
                ));
            }
            return Err(CompileError::ModuleError(format!(
                "Failed to rebuild runtime library:\n{detail}"
            )));
        }
    }

    Ok(())
}

/// Whether any `.rs` file under `dir` was modified after `lib_time`.
fn has_rust_source_newer_than(dir: &std::path::Path, lib_time: std::time::SystemTime) -> bool {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if has_rust_source_newer_than(&path, lib_time) {
                    return true;
                }
            } else if path.extension().map(|e| e == "rs").unwrap_or(false) {
                if let Ok(mtime) = entry.metadata().and_then(|m| m.modified()) {
                    if mtime > lib_time {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Complete build: compile and link
pub fn build_executable(obj_file: &str, output: &str) -> Result<(), CompileError> {
    let runtime_lib = get_runtime_lib_path();

    // Rebuild runtime if stale
    rebuild_runtime_if_stale(&runtime_lib)?;

    if !std::path::Path::new(&runtime_lib).exists() {
        return Err(CompileError::ModuleError(format!(
            "Runtime library not found at {}",
            runtime_lib
        )));
    }

    link_executable(obj_file, &runtime_lib, output)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::safe_linker_path;

    #[test]
    fn leading_dash_paths_are_prefixed_with_dot_slash() {
        assert_eq!(safe_linker_path("-Wl,--version").as_ref(), "./-Wl,--version");
        assert_eq!(safe_linker_path("-out.o").as_ref(), "./-out.o");
        assert_eq!(safe_linker_path("@flags.rsp").as_ref(), "./@flags.rsp");
        assert_eq!(safe_linker_path("out.o").as_ref(), "out.o");
        assert_eq!(safe_linker_path("/tmp/-out.o").as_ref(), "/tmp/-out.o");
        assert_eq!(safe_linker_path("/tmp/@flags.rsp").as_ref(), "/tmp/@flags.rsp");
    }
}
