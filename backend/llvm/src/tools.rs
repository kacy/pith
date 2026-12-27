//! LLVM modules to one object, with the LLVM tools: clang, opt, llc and ld.

use crate::{emit, err, handoff, LlvmModule};
use pith_backend_shared::options::{CompileOptions, TargetCpu};
use pith_backend_shared::CompileError;
use std::ffi::OsStr;
use std::fmt::Display;
use std::path::Path;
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
        let (level, flags) = (setting("PITH_LLVM_OPT", "-O2"), setting("PITH_LLVM_FLAGS", ""));
        let native = TargetCpu::from_env()? == TargetCpu::Native;
        let cpu = if native { "-march=native" } else { "" };
        // for some cpus llvm turns `min` and `max` in a loop into jumps, which is
        // much slower when the cpu can't predict them
        let moves = if cfg!(target_arch = "x86_64") { "-mllvm -x86-cmov-converter=false" } else { "" };
        let checks = if CompileOptions::from_env()?.sanitize_hooks.is_some() { "-fsanitize=address" } else { "" };
        let clang = || step("s", &format!("clang -S -fPIC -Wno-override-module {level} {flags} {cpu} {moves} {checks}"));
        // the sanitizer is a pass of clang's own
        let cheap = if level == "-O0" || !checks.is_empty() {
            vec![clang()]
        } else {
            vec![
                step("bc", "opt -passes=always-inline,function(sroa,early-cse,simplifycfg,dce)"),
                step("s", "llc -O0 -relocation-model=pic -filetype=asm"),
            ]
        };
        let cores = thread::available_parallelism().map_or(4, |n| n.get());
        let jobs = count("PITH_LLVM_JOBS", cores)?.max(1);
        Ok(Tools { full: vec![clang()], cheap, assemble: step("o", "clang -c"), link: step("o", "ld -r"), jobs })
    }

    /// An error for a tool that is not in `path`, before any work is done.
    fn find_all(&self, path: &OsStr) -> Result<(), CompileError> {
        let steps = self.full.iter().chain(&self.cheap).chain([&self.assemble, &self.link]);
        for tool in steps.map(|step| &step.command[0]) {
            if !env::split_paths(path).any(|directory| directory.join(tool).is_file()) {
                return err(format!(
                    "{tool} is not on the path. This backend needs clang, opt and llc from LLVM, and ld; \
                     without PITH_BACKEND, pith needs none of them"
                ));
            }
        }
        Ok(())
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

/// An error if a tool this backend runs is not on the path.
pub fn check_tools() -> Result<(), CompileError> {
    Tools::from_env()?.find_all(&env::var_os("PATH").unwrap_or_default())
}

/// The first LLVM that can read the modules: older ones don't know `range` on a
/// call.
const OLDEST_LLVM: u32 = 19;

fn installed_version() -> Option<u32> {
    let done = Command::new("clang").arg("--version").output().ok()?;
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
    fn a_missing_tool_is_named() {
        let tools = Tools::from_env().unwrap();
        let problem = tools.find_all(OsStr::new("/nowhere")).unwrap_err().to_string();
        assert!(problem.contains("clang is not on the path"), "{problem}");
    }

    #[test]
    fn versions_are_read_from_what_clang_prints() {
        assert_eq!(major_version("Ubuntu clang version 18.1.3 (1ubuntu1)\nTarget: x86_64"), Some(18));
        assert_eq!(major_version("clang version 23.1.5"), Some(23));
        assert_eq!(major_version("gcc 16"), None);
    }
}
