//! `PITH_CHECK_COUNTS`: check a program's counts before a backend compiles it.

use super::{check_all, CountReport};
use crate::CompileError;

/// Check the counts if `PITH_CHECK_COUNTS` asks for it, and print what the
/// checker found. The build goes on whatever that is: a test or a tool reads the
/// lines and decides. `only` is for tools that want the report and nothing else.
pub fn check_from_env(ir_text: &str) -> Result<(), CompileError> {
    let mode = std::env::var("PITH_CHECK_COUNTS").unwrap_or_default();
    if !matches!(mode.as_str(), "1" | "2" | "only") {
        return Ok(());
    }
    let lines: Vec<&str> = ir_text.lines().collect();
    let (counts, loops, untagged) = check_all(&lines);
    for line in report_lines(&counts, mode == "2") {
        eprintln!("{line}");
    }
    for problem in loops.iter().chain(&untagged) {
        eprintln!("  borrow: {problem}");
    }
    if mode == "only" {
        return Err(CompileError::ModuleError("stopped after the count check (PITH_CHECK_COUNTS=only)".into()));
    }
    Ok(())
}

fn report_lines(report: &CountReport, details: bool) -> Vec<String> {
    let mut lines = vec![report.summary()];
    lines.extend(report.problems.iter().map(|p| format!("  unbalanced: {p}")));
    if !report.undecided_reasons.is_empty() {
        let reasons: Vec<String> = report.undecided_reasons.iter().map(|(r, n)| format!("{n} {r}")).collect();
        lines.push(format!("  undecided: {}", reasons.join(", ")));
    }
    if details {
        lines.extend(report.join_details.iter().map(|d| format!("  join: {d}")));
        lines.extend(report.undecided_names.iter().map(|u| format!("  undecided fn: {u}")));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn details_come_only_when_asked_for() {
        let report = CountReport {
            passed: 2,
            undecided: 1,
            undecided_reasons: [("a join".to_string(), 1)].into(),
            undecided_names: vec!["f: a join".into()],
            ..CountReport::default()
        };
        let short = report_lines(&report, false);
        assert_eq!(short, ["count check: 2 balanced, 0 unbalanced, 1 undecided, 0 without marks", "  undecided: 1 a join"]);
        assert_eq!(report_lines(&report, true)[2..], ["  undecided fn: f: a join"]);
    }
}
