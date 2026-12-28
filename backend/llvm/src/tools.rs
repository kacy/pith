//! LLVM modules to one object, with the LLVM tools: clang, opt, llc and ld.

use crate::{emit, err, handoff, LlvmModule};
use pith_backend_shared::options::{CompileOptions, TargetCpu};
use pith_backend_shared::CompileError;
use std::ffi::OsStr;
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use std::{env, fs, thread};

/// One command: it reads the file the step before it wrote, and writes one with
/// this extension.
struct Step {
    output: &'static str,
    command: Vec<String>,
}

/// The commands that build a program. The Pith version of the backend runs the
/// same ones.
pub struct Tools {
    /// from a module's text to assembly
    full: Vec<Step>,
    /// the same, for a module with one huge function
    cheap: Vec<Step>,
    assemble: Step,
    link: Step,
    /// commands that run at once
    jobs: usize,
}

fn step(output: &'static str, command: &str) -> Step {
    Step { output, command: command.split_whitespace().map(str::to_string).collect() }
}

/// What this backend runs from LLVM.
const LLVM_TOOLS: [&str; 3] = ["clang", "opt", "llc"];

/// The first LLVM that can read the modules: older ones don't know `range` on a
/// call.
const OLDEST_LLVM: u32 = 19;

/// Where package managers put an LLVM without adding it to the path: `llvm-22` or
/// `llvm22` on Linux, and `llvm` or `llvm@22` from Homebrew.
const LLVM_HOMES: [&str; 4] = ["/usr/lib", "/usr/lib64", "/opt/homebrew/opt", "/usr/local/opt"];

/// The version in the name of an LLVM's own directory. Homebrew's `llvm` is the
/// newest it has.
fn version_of(home: &Path) -> Option<u32> {
    match home.file_name()?.to_str()?.strip_prefix("llvm")? {
        "" => Some(u32::MAX),
        version => version.trim_start_matches(['-', '@']).parse().ok(),
    }
}

fn is_too_old(home: Option<&Path>) -> bool {
    home.and_then(version_of).is_some_and(|version| version < OLDEST_LLVM)
}

/// The directory of LLVM's tools: the one on the path, or else the newest one in
/// `homes`. A directory that has only some of the tools, as the one with a Mac's own
/// clang does, is passed over.
fn find_llvm<'a>(path: &OsStr, homes: impl IntoIterator<Item = &'a Path>) -> Option<PathBuf> {
    let has_all = |bin: &PathBuf| LLVM_TOOLS.iter().all(|tool| bin.join(tool).is_file());
    // the path has links, such as /usr/bin/clang to /usr/lib/llvm-18/bin/clang
    let home_of = |bin: &Path| Some(fs::canonicalize(bin.join("clang")).ok()?.parent()?.parent()?.to_path_buf());
    let on_path = env::split_paths(path).filter(has_all).find(|bin| !is_too_old(home_of(bin).as_deref()));
    on_path.or_else(|| {
        let installed = homes.into_iter().filter_map(|home| fs::read_dir(home).ok()).flatten().flatten();
        let known = installed.filter_map(|entry| Some((version_of(&entry.path())?, entry.path().join("bin"))));
        known.filter(|(version, bin)| *version >= OLDEST_LLVM && has_all(bin)).max().map(|(_, bin)| bin)
    })
}

fn installed_llvm() -> Result<PathBuf, String> {
    let found = find_llvm(&env::var_os("PATH").unwrap_or_default(), LLVM_HOMES.map(Path::new));
    let how = if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        // homebrew has no prebuilt llvm for an intel mac
        "LLVM's own package, as docs/performance.md shows"
    } else if cfg!(target_os = "macos") {
        "`brew install llvm`"
    } else {
        "your package manager, for example `sudo apt install clang-19 llvm-19`"
    };
    found.ok_or_else(|| {
        format!(
            "Error: a release build needs LLVM {OLDEST_LLVM} or later, and it was not found\n  \
             fix: install it with {how}, or build without --release"
        )
    })
}

fn io<T>(result: std::io::Result<T>, what: impl Display) -> Result<T, CompileError> {
    result.or_else(|e| err(format!("{what}: {e}")))
}

fn setting(name: &str, default: &str) -> String {
    env::var(name).unwrap_or_else(|_| default.into())
}

/// A setting that is a count.
fn count(name: &str, default: usize) -> Result<usize, CompileError> {
    match env::var(name) {
        Ok(text) => text.parse().or_else(|_| err(format!("{name} is '{text}'; it has to be a number"))),
        Err(_) => Ok(default),
    }
}

/// How many modules to write, or 0 to go by the program's size.
fn shards() -> Result<usize, CompileError> {
    count("PITH_LLVM_SHARDS", 0)
}

impl Tools {
    pub fn from_env() -> Result<Self, CompileError> {
        Self::with_llvm(&installed_llvm().or_else(err)?)
    }

    fn with_llvm(bin: &Path) -> Result<Self, CompileError> {
        let bin = bin.display();
        let (level, flags) = (setting("PITH_LLVM_OPT", "-O2"), setting("PITH_LLVM_FLAGS", ""));
        let native = TargetCpu::from_env()? == TargetCpu::Native;
        let cpu = if native { "-march=native" } else { "" };
        // for some cpus llvm turns `min` and `max` in a loop into jumps, which is
        // much slower when the cpu can't predict them
        let moves = if cfg!(target_arch = "x86_64") { "-mllvm -x86-cmov-converter=false" } else { "" };
        let checks = if CompileOptions::from_env()?.sanitize_hooks.is_some() { "-fsanitize=address" } else { "" };
        let clang = || step("s", &format!("{bin}/clang -S -fPIC -Wno-override-module {level} {flags} {cpu} {moves} {checks}"));
        // the sanitizer is a pass of clang's own
        let cheap = if level == "-O0" || !checks.is_empty() {
            vec![clang()]
        } else {
            vec![
                step("bc", &format!("{bin}/opt -passes=always-inline,function(sroa,early-cse,simplifycfg,dce)")),
                step("s", &format!("{bin}/llc -O0 -relocation-model=pic -filetype=asm")),
            ]
        };
        let cores = thread::available_parallelism().map_or(4, |n| n.get());
        let jobs = count("PITH_LLVM_JOBS", cores)?.max(1);
        // an arm assembler refuses instructions that its cpu lacks
        let assemble = step("o", &format!("{bin}/clang -c {flags} {cpu}"));
        Ok(Tools { full: vec![clang()], cheap, assemble, link: step("o", "ld -r"), jobs })
    }

    /// The commands, a line each, for the Pith version.
    pub fn text(&self) -> String {
        let mut lines = vec![format!("jobs {}", self.jobs)];
        let mut add = |name: &str, step: &Step| lines.push(format!("{name} {} {}", step.output, step.command.join(" ")));
        self.full.iter().for_each(|s| add("full", s));
        self.cheap.iter().for_each(|s| add("cheap", s));
        add("assemble", &self.assemble);
        add("link", &self.link);
        lines.join("\n") + "\n"
    }

    fn build_module(&self, module: &LlvmModule, at: usize, dir: &Path) -> Result<(), CompileError> {
        let shard = &module.shards[at];
        let file = |extension: &str| dir.join(format!("{at}.{extension}"));
        io(fs::write(file("ll"), &shard.text), "write")?;
        let mut input = "ll";
        for step in if shard.cheap { &self.cheap } else { &self.full } {
            run(&step.command, &[file(input).as_path()], &file(step.output))?;
            input = step.output;
        }
        let assembly = io(fs::read_to_string(file(input)), "read")?;
        io(fs::write(file(input), module.sources.tables(&assembly, at, module.shards.len())), "write")?;
        run(&self.assemble.command, &[file(input).as_path()], &file(self.assemble.output))
    }

    /// Compile the modules in `dir`, and leave the program in `all.o` there.
    fn build(&self, module: &LlvmModule, dir: &Path) -> Result<(), CompileError> {
        let count = module.shards.len();
        let next = AtomicUsize::new(0);
        let work = || {
            while let Some(at) = Some(next.fetch_add(1, Ordering::Relaxed)).filter(|at| *at < count) {
                self.build_module(module, at, dir)?;
            }
            Ok(())
        };
        thread::scope(|scope| {
            let workers: Vec<_> = (0..self.jobs.min(count)).map(|_| scope.spawn(work)).collect();
            workers.into_iter().try_for_each(|w| w.join().unwrap_or_else(|_| err("a worker stopped".into())))
        })?;
        let objects: Vec<_> = (0..count).map(|at| dir.join(format!("{at}.{}", self.assemble.output))).collect();
        let objects: Vec<&Path> = objects.iter().map(|o| o.as_path()).collect();
        run(&self.link.command, &objects, &dir.join("all.o"))
    }
}

fn run(command: &[String], inputs: &[&Path], output: &Path) -> Result<(), CompileError> {
    let done = Command::new(&command[0]).args(&command[1..]).args(inputs).arg("-o").arg(output).output();
    let done = io(done, &command[0])?;
    if done.status.success() {
        return Ok(());
    }
    // a command that a signal ends may say nothing itself
    err(format!("{} failed on {} ({}):\n{}", command[0], inputs[0].display(), done.status, String::from_utf8_lossy(&done.stderr)))
}

/// Compile a program to `dir/all.o`, and return how many functions it has.
///
/// `driver` is a build of the backend's Pith version to do it with. Without one,
/// the Rust version in this crate does it.
pub fn build(ir_text: &str, dir: &Path, driver: Option<&Path>) -> Result<usize, CompileError> {
    let built = match driver {
        Some(driver) => build_with(driver, ir_text, dir),
        None => build_here(ir_text, dir),
    };
    built.or_else(|error| match installed_version() {
        Some(version) if version < OLDEST_LLVM => {
            err(format!("clang is version {version}, and this backend needs LLVM {OLDEST_LLVM} or later"))
        }
        _ => Err(error),
    })
}

/// An error if this machine lacks a tool that the backend runs.
pub fn check_tools() -> Result<(), String> {
    installed_llvm()?;
    let path = env::var_os("PATH").unwrap_or_default();
    match env::split_paths(&path).any(|directory| directory.join("ld").is_file()) {
        true => Ok(()),
        false => Err("Error: a release build needs `ld`, and it is not on the path".into()),
    }
}

fn installed_version() -> Option<u32> {
    let done = Command::new(installed_llvm().ok()?.join("clang")).arg("--version").output().ok()?;
    major_version(&String::from_utf8_lossy(&done.stdout))
}

fn major_version(text: &str) -> Option<u32> {
    let version = text.split_once("clang version ")?.1;
    version.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

/// Compile with the Pith version. `PITH_LLVM_COMPARE` does it with the Rust one
/// too, and wants the same object.
fn build_with(driver: &Path, ir_text: &str, dir: &Path) -> Result<usize, CompileError> {
    io(handoff(shards()?)?.write(ir_text, dir), "write")?;
    io(fs::write(dir.join("tools.txt"), Tools::from_env()?.text()), "write")?;
    let done = io(Command::new(driver).arg("build").arg(dir).output(), driver.display())?;
    let said = String::from_utf8_lossy(&done.stderr);
    if !done.status.success() {
        return err(format!("{}: {said}", driver.display()));
    }
    eprint!("{said}");
    if env::var("PITH_LLVM_COMPARE").is_ok() {
        let here = dir.join("rust");
        io(fs::create_dir(&here), "create")?;
        build_here(ir_text, &here)?;
        if io(fs::read(here.join("all.o")), "read")? != io(fs::read(dir.join("all.o")), "read")? {
            return err("the two versions of the backend wrote different objects".into());
        }
    }
    String::from_utf8_lossy(&done.stdout).trim().parse().or_else(|_| err(format!("{} printed no function count", driver.display())))
}

fn build_here(ir_text: &str, dir: &Path) -> Result<usize, CompileError> {
    let began = Instant::now();
    let module = emit(ir_text, shards()?)?;
    let emitted = began.elapsed();
    Tools::from_env()?.build(&module, dir)?;
    if env::var("PITH_LLVM_TIME").is_ok() {
        eprintln!("llvm: emit {emitted:?}, tools {:?}, {} modules", began.elapsed() - emitted, module.shards.len());
    }
    Ok(module.functions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn llvm_is_found_on_the_path_or_where_packages_put_it() {
        let root = env::temp_dir().join(format!("pith-find-llvm-{}", std::process::id()));
        let install = |directory: &str, tools: &[&str]| {
            let bin = root.join(directory);
            fs::create_dir_all(&bin).unwrap();
            tools.iter().for_each(|tool| fs::write(bin.join(tool), "").unwrap());
            bin
        };
        let (path, lib, brew) = (install("bin", &["clang"]), root.join("lib"), root.join("opt"));
        let find = || find_llvm(path.as_os_str(), [lib.as_path(), brew.as_path()]);
        // none at all, then one that is too old, one without llc, and one for a library
        assert_eq!(find(), None);
        install("lib/llvm-18/bin", &LLVM_TOOLS);
        install("lib/llvm-22/bin", &["clang", "opt"]);
        install("lib/llvm-c/bin", &LLVM_TOOLS);
        assert_eq!(find(), None);
        // the newest is by number, and homebrew's `llvm` is newer than those
        install("lib/llvm9/bin", &LLVM_TOOLS);
        let newest = install("lib/llvm21/bin", &LLVM_TOOLS);
        install("opt/llvm@20/bin", &LLVM_TOOLS);
        assert_eq!(find(), Some(newest));
        let brewed = install("opt/llvm/bin", &LLVM_TOOLS);
        assert_eq!(find(), Some(brewed.clone()));
        // the path comes first, unless what it links to is too old
        install("bin", &LLVM_TOOLS);
        assert_eq!(find(), Some(path.clone()));
        fs::remove_file(path.join("clang")).unwrap();
        std::os::unix::fs::symlink(root.join("lib/llvm-18/bin/clang"), path.join("clang")).unwrap();
        assert_eq!(find(), Some(brewed));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn every_llvm_tool_runs_from_the_directory_that_was_found() {
        let text = Tools::with_llvm(Path::new("/opt/llvm/bin")).unwrap().text();
        let tools: Vec<&str> = text.lines().skip(1).filter_map(|line| line.split(' ').nth(2)).collect();
        assert_eq!(tools, ["/opt/llvm/bin/clang", "/opt/llvm/bin/opt", "/opt/llvm/bin/llc", "/opt/llvm/bin/clang", "ld"]);
    }

    #[test]
    fn versions_are_read_from_what_clang_prints() {
        assert_eq!(major_version("Ubuntu clang version 18.1.3 (1ubuntu1)\nTarget: x86_64"), Some(18));
        assert_eq!(major_version("clang version 23.1.5"), Some(23));
        assert_eq!(major_version("gcc 16"), None);
    }
}
