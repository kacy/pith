//! What the checker prints. `backend/shared/pith/report.pith` has to say the same.

use super::{check_all, CountReport};

/// Check a program, and return the lines to print. `details` adds a line for each
/// function that was not decided.
pub fn report(ir_text: &str, details: bool) -> Vec<String> {
    let ir_lines: Vec<&str> = ir_text.lines().collect();
    let (counts, loops, untagged) = check_all(&ir_lines);
    let mut lines = report_lines(&counts, details);
    lines.extend(loops.iter().chain(&untagged).map(|problem| format!("  borrow: {problem}")));
    lines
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
