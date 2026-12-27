//! `PITH_CHECK_COUNTS`: check a program's reference counts before a backend
//! compiles it. The build goes on whatever the checker finds: a test or a tool reads
//! the lines and decides. `only` is for tools that want the report and nothing else.
//!
//! The checker has a version in Pith, which is a program of its own, and one in
//! Rust, which `PITH_COUNT_CHECKER=rust` selects.

use crate::pith_program::COUNT_CHECKER;
use crate::temp_run::{describe_exit, TempBuildDir};
use pith_backend_shared::count_check::{report, write_handoff};
use std::env;
use std::process::Command;

pub(crate) fn check_counts_from_env(ir_text: &str) -> Result<(), String> {
    let mode = env::var("PITH_CHECK_COUNTS").unwrap_or_default();
    if !matches!(mode.as_str(), "1" | "2" | "only") {
        return Ok(());
    }
    let details = mode == "2";
    if env::var("PITH_COUNT_CHECKER").as_deref() == Ok("rust") {
        for line in report(ir_text, details) {
            eprintln!("{line}");
        }
    } else {
        let report = report_in_pith(ir_text, details).map_err(|e| format!("Error checking counts: {e}"))?;
        eprint!("{report}");
    }
    if mode == "only" {
        return Err("Error compiling: Module error: stopped after the count check (PITH_CHECK_COUNTS=only)".into());
    }
    Ok(())
}

/// What the Pith version prints. Anything that keeps it from a full report is an
/// error, so a checker that did not run never looks like one that found nothing.
fn report_in_pith(ir_text: &str, details: bool) -> Result<String, String> {
    let checker = COUNT_CHECKER.find()?;
    let private = TempBuildDir::create(&env::temp_dir(), false).map_err(|e| e.to_string())?;
    write_handoff(ir_text, private.path()).map_err(|e| e.to_string())?;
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
