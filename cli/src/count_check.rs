//! `PITH_CHECK_COUNTS`: check a program's reference counts before a backend
//! compiles it. The build goes on whatever the checker finds: a test or a tool reads
//! the lines and decides. `only` is for tools that want the report and nothing else.

use crate::pith_program::COUNT_CHECKER;
use crate::temp_run::{describe_exit, TempBuildDir};
use pith_backend_shared::count_facts::count_facts;
use std::{env, fs};
use std::process::Command;

/// What `PITH_CHECK_COUNTS` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CountCheck {
    Report,
    /// say more about each function
    Details,
    /// report, and compile nothing
    Only,
}

impl CountCheck {
    pub(crate) fn from_env() -> Option<Self> {
        match env::var("PITH_CHECK_COUNTS").ok()?.as_str() {
            "1" => Some(Self::Report),
            "2" => Some(Self::Details),
            "only" => Some(Self::Only),
            _ => None,
        }
    }
}

pub(crate) fn check_counts(ir_text: &str, check: CountCheck) -> Result<(), String> {
    let details = check == CountCheck::Details;
    eprint!("{}", report(ir_text, details).map_err(|e| format!("Error checking counts: {e}"))?);
    if check == CountCheck::Only {
        return Err("Error compiling: Module error: stopped after the count check (PITH_CHECK_COUNTS=only)".into());
    }
    Ok(())
}

/// What the checker prints. Anything that keeps it from a full report is an error, so
/// a checker that did not run never looks like one that found nothing.
fn report(ir_text: &str, details: bool) -> Result<String, String> {
    let checker = COUNT_CHECKER.find()?;
    let private = TempBuildDir::create(&env::temp_dir(), false).map_err(|e| e.to_string())?;
    let write = |name: &str, text: &str| fs::write(private.path().join(name), text).map_err(|e| e.to_string());
    write("program.ir", ir_text)?;
    write("facts.txt", &count_facts())?;
    let output = Command::new(&checker)
        .arg(private.path())
        .args(details.then_some("details"))
        .output()
        .map_err(|e| format!("could not run {}: {e}", checker.display()))?;
    let report = String::from_utf8_lossy(&output.stdout);
    let problem = if !output.status.success() {
        describe_exit(&output.status)
    } else if !report.starts_with("count check: ") {
        "made no report".into()
    } else {
        return Ok(report.into_owned());
    };
    let errors = String::from_utf8_lossy(&output.stderr);
    Err(format!("{} {problem}\n{}", checker.display(), errors.trim_end()).trim_end().into())
}
