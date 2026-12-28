//! Pure, side-effect-free CLI argument parsing.

use std::process::Command as ProcessCommand;

/// Parsed CLI command ready for execution.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Build(FileArgs),
    BuildIr { ir_path: String, output: String },
    Run(FileArgs),
    Test(TestOpts),
    Frontend(Vec<String>),
    Parse { path: String },
    Lex { path: String },
    Version,
    Help,
}

/// What `pith build` and `pith run` accept.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct FileArgs {
    pub(crate) path: String,
    pub(crate) output: Option<String>,
    /// `--release`: compile with LLVM
    pub(crate) release: bool,
}

/// Options accepted by `pith test`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TestOpts {
    pub(crate) file: String,
    pub(crate) filter: Option<String>,
    pub(crate) selected_tags: Vec<String>,
    pub(crate) excluded_tags: Vec<String>,
    pub(crate) json: bool,
    pub(crate) release: bool,
}

impl TestOpts {
    /// Pass the parsed test-selection options to the compiled test binary via
    /// its child environment rather than mutating this process's environment.
    pub(crate) fn apply_env(&self, cmd: &mut ProcessCommand) {
        if let Some(ref filter) = self.filter {
            cmd.env("PITH_TEST_FILTER", filter);
        }
        if self.json {
            cmd.env("PITH_TEST_JSON", "1");
        }
        if !self.selected_tags.is_empty() {
            cmd.env("PITH_TEST_TAGS", self.selected_tags.join(","));
        }
        if !self.excluded_tags.is_empty() {
            cmd.env("PITH_TEST_EXCLUDE_TAGS", self.excluded_tags.join(","));
        }
    }
}

/// Argument parsing failure.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ArgError {
    MissingCommand,
    UnknownCommand(String),
    Usage(String),
    Raw(String),
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn parse_args(args: &[String]) -> Result<Command, ArgError> {
    parse_args_with_default(args, None)
}

pub(crate) fn parse_args_with_default(
    args: &[String],
    default_file: Option<&str>,
) -> Result<Command, ArgError> {
    if args.len() < 2 {
        return Err(ArgError::MissingCommand);
    }

    match args[1].as_str() {
        "build" => file_args_with_default("build", &args[2..], true, default_file)
            .map(Command::Build)
            .map_err(ArgError::Usage),
        "build-ir" => {
            if args.len() < 4 {
                return Err(ArgError::Raw(
                    "build-ir requires an IR file and an output path".to_string(),
                ));
            }
            Ok(Command::BuildIr {
                ir_path: args[2].clone(),
                output: args[3].clone(),
            })
        }
        "run" => file_args_with_default("run", &args[2..], false, default_file)
            .map(Command::Run)
            .map_err(ArgError::Usage),
        "test" => parse_test_args(&args[2..], default_file).map(Command::Test),
        "check" => {
            let mut forwarded = args[1..].to_vec();
            let has_file = forwarded.iter().skip(1).any(|a| !a.starts_with('-'));
            if !has_file {
                if let Some(root) = default_file {
                    forwarded.push(root.to_string());
                } else {
                    require_file_arg(args, "check")?;
                }
            }
            // forward every argument, not just args[2]: `check --json <file>`
            // used to hand "--json" to the frontend as the path.
            Ok(Command::Frontend(forwarded))
        }
        "parse" => {
            require_file_arg(args, "parse")?;
            Ok(Command::Parse {
                path: args[2].clone(),
            })
        }
        "lex" => {
            require_file_arg(args, "lex")?;
            Ok(Command::Lex {
                path: args[2].clone(),
            })
        }
        "version" | "--version" => Ok(Command::Version),
        "fmt" | "lint" | "doc" | "new" | "package" | "lsp" => {
            Ok(Command::Frontend(args[1..].to_vec()))
        }
        "help" | "--help" | "-h" => Ok(Command::Help),
        other => Err(ArgError::UnknownCommand(other.to_string())),
    }
}

fn require_file_arg(args: &[String], command: &str) -> Result<(), ArgError> {
    if args.len() < 3 {
        return Err(ArgError::Usage(format!(
            "{} requires a file argument",
            command
        )));
    }
    Ok(())
}

/// `--filter <substr>` (or `--filter=<substr>`) runs only the tests whose name
/// contains the substring; `--tag`/`--exclude-tag` select and exclude by the
/// labels a `test` block carries, and repeat to name more than one; `--json`
/// reports one record per result rather than prose; `--release` compiles with
/// LLVM. Options may come before or after the file.
fn parse_test_args(args: &[String], default_file: Option<&str>) -> Result<TestOpts, ArgError> {
    let mut file: Option<String> = None;
    let mut filter: Option<String> = None;
    let mut selected_tags: Vec<String> = Vec::new();
    let mut excluded_tags: Vec<String> = Vec::new();
    let mut json = false;
    let mut release = false;
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        let (flag, inline_val) = match arg.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (arg.as_str(), None),
        };
        let mut take_val = || -> Result<String, ArgError> {
            inline_val
                .map(str::to_string)
                .or_else(|| iter.next().cloned())
                .ok_or_else(|| ArgError::Usage(format!("{flag} needs a value")))
        };
        match flag {
            "--filter" => filter = Some(take_val()?),
            "--tag" => selected_tags.push(take_val()?),
            "--exclude-tag" => excluded_tags.push(take_val()?),
            "--json" if inline_val.is_none() => json = true,
            "--release" if inline_val.is_none() => release = true,
            _ if file.is_none() && !arg.starts_with('-') => file = Some(arg.clone()),
            _ => return Err(ArgError::Usage(unexpected_arg("test", arg))),
        }
    }

    let file = file
        .or_else(|| default_file.map(|s| s.to_string()))
        .ok_or_else(|| ArgError::Usage("test requires a file argument".to_string()))?;
    Ok(TestOpts {
        file,
        filter,
        selected_tags,
        excluded_tags,
        json,
        release,
    })
}

/// The error for an argument a command does not take: an unknown option,
/// or a second file.
pub(crate) fn unexpected_arg(command: &str, arg: &str) -> String {
    if arg.starts_with('-') && arg.len() > 1 {
        format!("unknown option '{}' for {}", arg, command)
    } else {
        format!("{} takes one file, and '{}' is a second one", command, arg)
    }
}

/// The source file and the options of `command`, whose arguments after the
/// command name are `args`. `--release` is accepted before or after the file,
/// and so is `-o <path>` when `takes_output` is set. Anything else returns an
/// error, so a misspelled option is reported rather than ignored.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn file_args(
    command: &str,
    args: &[String],
    takes_output: bool,
) -> Result<FileArgs, String> {
    file_args_with_default(command, args, takes_output, None)
}

fn file_args_with_default(
    command: &str,
    args: &[String],
    takes_output: bool,
    default_file: Option<&str>,
) -> Result<FileArgs, String> {
    let mut path = None;
    let mut output = None;
    let mut release = false;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if takes_output && arg == "-o" {
            let value = args.get(i + 1).ok_or("-o needs an output path")?;
            if output.replace(value.clone()).is_some() {
                return Err("-o is given more than once".to_string());
            }
            i += 2;
            continue;
        }
        if arg == "--release" {
            release = true;
            i += 1;
            continue;
        }
        if path.is_some() || (arg.starts_with('-') && arg.len() > 1) {
            return Err(unexpected_arg(command, arg));
        }
        path = Some(arg.clone());
        i += 1;
    }
    let path = path
        .or_else(|| default_file.map(|s| s.to_string()))
        .ok_or_else(|| format!("{} requires a file argument", command))?;
    Ok(FileArgs { path, output, release })
}

pub(crate) fn print_usage() {
    println!("Usage: pith <command> [args...]");
    println!();
    println!("Commands:");
    println!("  build [file.pith] [-o <out>] [--release]  Compile .pith file (or package root) to native binary");
    println!("  build-ir <file.ir> <out>  Compile combined IR text to a native binary");
    println!("  run [file.pith]      Compile and run immediately (defaults to pith.toml root)");
    println!("  test [file.pith]     Compile and run tests (defaults to pith.toml root)");
    println!("      [--filter <substr>] [--tag <name>] [--exclude-tag <name>] [--json]");
    println!("      build, run and test take --release, which compiles with LLVM: faster programs, slower builds. It needs LLVM 19 or later");
    println!("  check [file.pith]    Type-check without generating code (defaults to pith.toml root)");
    println!("  fmt [args...]      Format source files");
    println!("  lint [args...]     Lint source files");
    println!("  doc [args...]      Generate or search documentation");
    println!("  package [args...]  Manage packages (add/remove/lock/update/fetch/vendor/install/deps/inspect/context/check/build/run/test/lint/doc)");
    println!("  new [args...]      Create a new project");
    println!("  lsp                Run the language server over stdio");
    println!("  parse <file.pith>    Parse and display AST");
    println!("  lex <file.pith>      Tokenize and display token stream");
    println!("  version            Display version information");
    println!("  help               Show this help message");
    println!();
    println!("Environment:");
    println!("  PITH_HOME         Toolchain root holding std (default: the directory above bin/pith, or the checkout this pith was built in)");
    println!("  PITH_CACHE_DIR    Global package cache directory (default: ~/.cache/pith/pkg)");
    println!("  PITH_FROZEN       Set to 1 to enforce locked dependencies and verified hashes");
    println!("  PITH_OFFLINE      Set to 1 to forbid network operations");
    println!("  PITH_SELF_HOST    Path to self-hosted compiler (default: compiler/pith_main in this checkout)");
    println!("  PITH_IR_DRIVER    Path to the IR driver (default: compiler/ir_driver in this checkout)");
    println!("  PITH_DUMP_IR      Path to dump combined IR text (for debugging)");
    println!("  PITH_BACKEND      The backend for builds without --release: cranelift, or llvm as with --release (default: cranelift)");
    println!("  PITH_CPU          Set to native to compile for this machine's CPU only (default: baseline, any CPU of this architecture)");
    println!("  PITH_HASH_SEED    A number that fixes the order maps and sets iterate in (default: random per run)");
}
