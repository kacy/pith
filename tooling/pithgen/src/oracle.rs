// the per-case oracle pipeline, shared by `run` and `reduce`: write the
// program, run pith check / pith build / the built binary, and classify what
// happened. also home to the wrong-output comparator and the run-crash
// fault-site classifier.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::gen::ExpLine;

pub struct RunResult {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
}

pub fn run_with_timeout(
    program: &str,
    args: &[&str],
    cwd: &Path,
    envs: &[(String, String)],
    timeout: Duration,
) -> std::io::Result<RunResult> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn()?;
    let mut out_pipe = child.stdout.take().unwrap();
    let mut err_pipe = child.stderr.take().unwrap();
    let out_thread = std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = out_pipe.read_to_string(&mut buf);
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = err_pipe.read_to_string(&mut buf);
        buf
    });
    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if start.elapsed() > timeout {
            timed_out = true;
            let _ = child.kill();
            break child.wait()?;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    #[cfg(unix)]
    let sig = {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    };
    #[cfg(not(unix))]
    let sig: Option<i32> = None;
    Ok(RunResult {
        code: status.code(),
        signal: sig,
        timed_out,
        stdout,
        stderr,
    })
}

pub fn signal_name(sig: i32) -> &'static str {
    match sig {
        4 => "SIGILL",
        6 => "SIGABRT",
        8 => "SIGFPE",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        _ => "signal",
    }
}

/// normalize compiler/runtime output into a stable signature for dedup:
/// strip paths, line/col numbers, addresses, and generated identifiers
pub fn signature_of(line: &str) -> String {
    // the "unknown load source 'bN' in <generated fn>" error names a
    // per-seed specialized function; collapse the whole tail so every
    // instance of the same root bug shares one signature
    if line.contains("unknown load source") {
        return "ir consumer: unknown load source in a re-emitted generic body".to_string();
    }
    normalize_digits(line, true).trim().to_string()
}

/// collapse digit runs to `N`; with `keep_error_codes`, a run right after an
/// `E` (as in E240) survives
pub fn normalize_digits(line: &str, keep_error_codes: bool) -> String {
    let mut out = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            let keep = keep_error_codes && out.ends_with('E');
            if keep {
                out.push(c);
                while let Some(d) = chars.peek() {
                    if d.is_ascii_digit() {
                        out.push(*d);
                        chars.next();
                    } else {
                        break;
                    }
                }
            } else {
                while let Some(d) = chars.peek() {
                    if d.is_ascii_digit() {
                        chars.next();
                    } else {
                        break;
                    }
                }
                out.push('N');
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// the most informative line of a failure: prefer known bug markers, then
/// any error line, then the last non-empty line
pub fn key_line(stdout: &str, stderr: &str) -> String {
    let combined = format!("{}\n{}", stdout, stderr);
    let markers = [
        "IR consumer verifier error",
        "IR contract error",
        "error getting IR",
        "Error getting IR",
        "verifier error",
        "internal error",
    ];
    for m in &markers {
        if let Some(l) = combined.lines().find(|l| l.contains(m)) {
            return l.trim().to_string();
        }
    }
    if let Some(l) = combined.lines().find(|l| l.contains("error")) {
        return l.trim().to_string();
    }
    combined
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string()
}

pub fn first_error_code(stdout: &str, stderr: &str) -> String {
    let combined = format!("{}\n{}", stdout, stderr);
    if let Some(pos) = combined.find("error[E") {
        let rest = &combined[pos + 6..];
        let code: String = rest.chars().take_while(|c| *c != ']').collect();
        return code;
    }
    "none".into()
}

pub fn tail(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

pub struct Finding {
    pub seed: u64,
    pub class: String,
    pub signature: String,
    pub detail: String,
    /// for wrong-output: the raw first-mismatch pair (expected, actual),
    /// with "<missing>" / "<end>" standing in for an absent line
    pub wo_pair: Option<(String, String)>,
}

/// the first divergence between actual stdout and the predicted lines
pub struct Mismatch {
    pub idx: usize,
    pub expected: String, // raw text, or "<end>" when actual overran
    pub actual: String,   // raw text, or "<missing>" when actual fell short
}

pub fn compare_output(actual: &str, expected: &[ExpLine]) -> Option<Mismatch> {
    let act: Vec<&str> = actual.lines().collect();
    for i in 0..expected.len().max(act.len()) {
        match (expected.get(i), act.get(i)) {
            (Some(e), Some(a)) => {
                if !e.wildcard && e.text != *a {
                    return Some(Mismatch {
                        idx: i,
                        expected: e.text.clone(),
                        actual: (*a).to_string(),
                    });
                }
            }
            (Some(e), None) => {
                return Some(Mismatch {
                    idx: i,
                    expected: if e.wildcard { "<any>".into() } else { e.text.clone() },
                    actual: "<missing>".into(),
                });
            }
            (None, Some(a)) => {
                return Some(Mismatch {
                    idx: i,
                    expected: "<end>".into(),
                    actual: (*a).to_string(),
                });
            }
            (None, None) => unreachable!(),
        }
    }
    None
}

/// expected-vs-actual context around a mismatch, for finding.txt
pub fn mismatch_context(actual: &str, expected: &[ExpLine], idx: usize) -> String {
    let act: Vec<&str> = actual.lines().collect();
    let lo = idx.saturating_sub(2);
    let hi = (idx + 3).min(expected.len().max(act.len()));
    let mut out = String::new();
    for i in lo..hi {
        let e = match expected.get(i) {
            Some(l) if l.wildcard => "<any>".to_string(),
            Some(l) => l.text.clone(),
            None => "<end>".to_string(),
        };
        let a = match act.get(i) {
            Some(l) => (*l).to_string(),
            None => "<missing>".to_string(),
        };
        let mark = if i == idx { ">>" } else { "  " };
        out.push_str(&format!("{} line {}: expected '{}' actual '{}'\n", mark, i, e, a));
    }
    out
}

/// coarse classification of a fault address parsed from valgrind output
pub fn classify_addr(addr: u64) -> &'static str {
    if addr < 0x1000 {
        "null-ish"
    } else if addr < 0x100000 {
        "small-int-as-pointer"
    } else {
        "other"
    }
}

pub fn parse_fault_addr(s: &str) -> Option<u64> {
    // valgrind spells the address either as "Address 0xN is not stack'd..."
    // under an Invalid read/write, or "Access not within mapped region at
    // address 0xN" when the segfault escapes its checks
    for line in s.lines() {
        for pat in ["at address 0x", "Address 0x"] {
            if let Some(p) = line.find(pat) {
                let hex: String = line[p + pat.len()..]
                    .chars()
                    .take_while(|c| c.is_ascii_hexdigit())
                    .collect();
                if !hex.is_empty() {
                    if let Ok(v) = u64::from_str_radix(&hex, 16) {
                        return Some(v);
                    }
                }
            }
        }
    }
    None
}

/// rerun a crashed binary under valgrind and classify the fault site.
/// tolerates valgrind being absent or the crash not reproducing: None then.
pub fn fault_site_class(exe: &str, cwd: &Path, envs: &[(String, String)]) -> Option<&'static str> {
    let vg = run_with_timeout(
        "valgrind",
        &["--error-exitcode=9", "--quiet", exe],
        cwd,
        envs,
        Duration::from_secs(60),
    )
    .ok()?;
    parse_fault_addr(&vg.stderr).map(classify_addr)
}

pub struct Toolchain {
    pub pith: PathBuf,
    pub self_host: PathBuf,
    pub envs: Vec<(String, String)>,
}

/// locate the self-hosted compiler and ir driver next to the pith binary
pub fn locate_toolchain(pith: &Path) -> Toolchain {
    let pith = fs::canonicalize(pith).expect("pith binary not found");
    let mut repo_root = pith.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    while !repo_root.join("compiler").join("pith_main").exists() {
        if !repo_root.pop() {
            eprintln!("could not find compiler/pith_main above {}", pith.display());
            std::process::exit(2);
        }
    }
    let self_host = repo_root.join("compiler").join("pith_main");
    let ir_driver = repo_root.join("compiler").join("ir_driver");
    let envs = vec![
        (
            "PITH_SELF_HOST".to_string(),
            self_host.to_string_lossy().to_string(),
        ),
        (
            "PITH_IR_DRIVER".to_string(),
            ir_driver.to_string_lossy().to_string(),
        ),
    ];
    Toolchain { pith, self_host, envs }
}

pub struct CaseOutcome {
    pub findings: Vec<Finding>,
    pub hang: Option<String>,
    pub check_accepted: bool,
    pub rejection: Option<String>, // error code when pith check rejected
    pub run_stdout: Option<String>, // stdout of a complete exit-0 run
}

/// run one generated case through every oracle. `expected` gates the
/// wrong-output comparison; None skips it (the reducer compares on its own).
/// every non-benign AddressSanitizer report in a log, as (signature, report
/// text). the one known-benign pattern is the cstring header probe reading a
/// few bytes before a headerless runtime static: a global-buffer-overflow
/// naming a global variable whose name starts with `alloc_`. that is fixed
/// separately, so it is not a finding here (this mirrors san/real_reports.sh).
///
/// the signature is the error kind plus the innermost generated-code frame of
/// the access, of the free and of the allocation, with digit runs collapsed.
/// runtime frames above them (pith_struct_release, free) say little about
/// which program shape went wrong, and per-run addresses are dropped, so
/// every instance of one bug lands in one bucket and two bugs that both end
/// in pith_struct_release do not.
pub fn asan_real_reports(stderr: &str) -> Vec<(String, String)> {
    let marker = "ERROR: AddressSanitizer:";
    let positions: Vec<usize> = stderr.match_indices(marker).map(|(i, _)| i).collect();
    let mut out = Vec::new();
    for (n, &p) in positions.iter().enumerate() {
        let end = positions.get(n + 1).copied().unwrap_or(stderr.len());
        let report = &stderr[p..end];
        let benign = report.contains("global-buffer-overflow")
            && (report.contains("before global variable 'alloc_")
                || report.contains("after global variable 'alloc_"));
        if benign {
            continue;
        }
        let first = report.lines().next().unwrap_or("");
        let kind = first
            .trim_start_matches(marker)
            .split_whitespace()
            .next()
            .unwrap_or("unknown")
            .to_string();
        // a report's sections: the access, then "freed by", then
        // "previously allocated by"
        let mut sections = vec![String::new(), String::new(), String::new()];
        let mut sec = 0;
        for line in report.lines() {
            if line.contains("freed by thread") {
                sec = 1;
            } else if line.contains("previously allocated by thread") {
                sec = 2;
            } else if line.starts_with("SUMMARY:") {
                break;
            }
            if sections[sec].is_empty() {
                if let Some(f) = generated_frame(line) {
                    sections[sec] = f;
                }
            }
        }
        let sig = format!(
            "{} use:{} free:{} alloc:{}",
            kind,
            or_dash(&sections[0]),
            or_dash(&sections[1]),
            or_dash(&sections[2])
        );
        let text: Vec<&str> = report.lines().take(24).collect();
        out.push((normalize_digits(&sig, false), text.join("\n")));
    }
    out
}

fn or_dash(s: &str) -> &str {
    if s.is_empty() {
        "-"
    } else {
        s
    }
}

/// the function name of a stack frame in generated code. a pith function's
/// frame reads `#N 0x... in NAME pith_module`; `main` carries no module tag
/// but is generated too.
fn generated_frame(line: &str) -> Option<String> {
    let t = line.trim();
    if !t.starts_with('#') {
        return None;
    }
    let after = &t[t.find(" in ")? + 4..];
    let name = after.split_whitespace().next()?;
    if after.contains("pith_module") || name == "main" {
        Some(name.to_string())
    } else {
        None
    }
}

/// run the sanitized binary across the freelist-on/off and green-on/off
/// matrix. with the freelist off a freed struct block is not recycled, so a
/// stale read lands in asan's poisoned region. the oracles: any asan report
/// (other than the known-benign one), any signal death, and any divergence of
/// stdout between the settings. returns the canonical (freelist off, green on)
/// stdout for the caller's differential check against the prediction.
fn run_sanitize_matrix(
    seed: u64,
    exe_s: &str,
    case_dir: &Path,
    base_envs: &[(String, String)],
    expected: Option<&[ExpLine]>,
    findings: &mut Vec<Finding>,
    hang: &mut Option<String>,
) -> Option<String> {
    let asan_opts =
        "detect_leaks=0:detect_stack_use_after_return=0:allocator_may_return_null=1:halt_on_error=0";
    // (freelist, green); the canonical run is index 0 (freelist off, green on)
    let combos = [("0", "1"), ("1", "1"), ("0", "0"), ("1", "0")];
    let mut outputs: Vec<(String, String, String)> = Vec::new(); // (label, stdout, stderr)
    let mut seen_asan: Vec<String> = Vec::new();
    for (fl, green) in combos {
        let label = format!("FREELIST={} GREEN={}", fl, green);
        let mut envs = base_envs.to_vec();
        envs.push(("PITH_STRUCT_FREELIST".into(), fl.into()));
        envs.push(("PITH_GREEN".into(), green.into()));
        envs.push(("ASAN_OPTIONS".into(), asan_opts.into()));
        let run = match run_with_timeout(exe_s, &[], case_dir, &envs, Duration::from_secs(30)) {
            Ok(r) => r,
            Err(_) => continue,
        };
        if run.timed_out {
            *hang = Some(format!("run timeout under {}", label));
            continue;
        }
        if let Some(sig) = run.signal {
            findings.push(Finding {
                seed,
                class: "run-crash".into(),
                signature: format!("binary died: {} (freelist/green matrix)", signal_name(sig)),
                detail: format!("{}\n{}", label, tail(&run.stderr, 8)),
                wo_pair: None,
            });
        }
        for (sig, text) in asan_real_reports(&run.stderr) {
            if seen_asan.contains(&sig) {
                continue;
            }
            seen_asan.push(sig.clone());
            findings.push(Finding {
                seed,
                class: "sanitizer".into(),
                signature: sig,
                detail: format!("{}\n{}", label, text),
                wo_pair: None,
            });
        }
        outputs.push((label, run.stdout, run.stderr));
    }

    // oracle: output must not depend on the freelist or the backend
    if outputs.len() > 1 {
        let (clabel, cstdout, _) = &outputs[0];
        for (label, stdout, _) in &outputs[1..] {
            if stdout != cstdout {
                let mm = first_line_diff(cstdout, stdout);
                findings.push(Finding {
                    seed,
                    class: "nondeterministic".into(),
                    // no line index: it moves with whatever the program
                    // printed first, and would split one bug into many buckets
                    signature: format!(
                        "output differs between settings: '{}' vs '{}'",
                        normalize_digits(&mm.1, false),
                        normalize_digits(&mm.2, false)
                    ),
                    detail: format!("{} vs {}\nline {}: '{}' vs '{}'", clabel, label, mm.0, mm.1, mm.2),
                    wo_pair: None,
                });
                break;
            }
        }
    }

    let canonical = outputs.first().map(|(_, s, _)| s.clone());
    // oracle: differential output against the prediction, on the canonical run
    if let (Some(exp), Some(stdout)) = (expected, canonical.as_ref()) {
        if let Some(mm) = compare_output(stdout, exp) {
            let ne = normalize_digits(&mm.expected, false);
            let na = normalize_digits(&mm.actual, false);
            findings.push(Finding {
                seed,
                class: "wrong-output".into(),
                signature: format!("wrong-output at line {}: expected '{}' got '{}'", mm.idx, ne, na),
                detail: mismatch_context(stdout, exp, mm.idx),
                wo_pair: Some((mm.expected, mm.actual)),
            });
        }
    }
    canonical
}

/// the first differing line between two stdout blobs: (index, a, b)
fn first_line_diff(a: &str, b: &str) -> (usize, String, String) {
    let al: Vec<&str> = a.lines().collect();
    let bl: Vec<&str> = b.lines().collect();
    for i in 0..al.len().max(bl.len()) {
        let x = al.get(i).copied().unwrap_or("<end>");
        let y = bl.get(i).copied().unwrap_or("<end>");
        if x != y {
            return (i, x.to_string(), y.to_string());
        }
    }
    (0, String::new(), String::new())
}

/// how the per-case oracle runs the built binary. `Plain` is the single run
/// the gate uses; `Sanitize` links an asan-built runtime (through CC and
/// PITH_RUNTIME_LIB inherited from the environment) and runs the binary across
/// the freelist and green-backend matrix, so a stale read surfaces as an asan
/// report, a crash, or a divergence between settings.
#[derive(Clone, Copy, PartialEq)]
pub enum RunMode {
    Plain { valgrind_mem: bool, leak: bool },
    Sanitize,
}

/// the leak oracle, for a program generated with --leak: run it at a low and
/// a high round count and report each ownership shape whose share of the peak
/// resident set grew between the two. the peak only rises, so a shape's share
/// is how far it pushed the peak past where the shapes before it left it. a
/// shape that strands a value per round moves its share by that value times
/// the extra rounds; one that does not leaves it where its working set put
/// it. PITHGEN_LEAK_ROUNDS (low,high) and PITHGEN_LEAK_LIMIT_KB override the
/// defaults.
fn leak_oracle(seed: u64, exe_s: &str, case_dir: &Path, base_envs: &[(String, String)], findings: &mut Vec<Finding>) {
    let rounds = std::env::var("PITHGEN_LEAK_ROUNDS").unwrap_or_else(|_| "5000,25000".into());
    let (low, high) = rounds.split_once(',').expect("PITHGEN_LEAK_ROUNDS is low,high");
    let limit: i64 = std::env::var("PITHGEN_LEAK_LIMIT_KB")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(256);
    let shares = |n: &str| -> Option<Vec<(String, i64)>> {
        let mut envs = base_envs.to_vec();
        envs.push(("PITH_LEAK_ROUNDS".into(), n.into()));
        let run = run_with_timeout(exe_s, &[], case_dir, &envs, Duration::from_secs(120)).ok()?;
        if run.code != Some(0) {
            return None;
        }
        let mut prev = 0;
        let mut out = Vec::new();
        for line in run.stdout.lines() {
            let Some(rest) = line.strip_prefix("own-kb ") else { continue };
            let (name, kb) = rest.split_once(": ")?;
            let kb: i64 = kb.trim().parse().ok()?;
            out.push((name.to_string(), kb - prev));
            prev = kb;
        }
        Some(out)
    };
    let (Some(lo), Some(hi)) = (shares(low), shares(high)) else { return };
    for ((name, a), (_, b)) in lo.iter().zip(hi.iter()) {
        if b - a > limit {
            findings.push(Finding {
                seed,
                class: "leak".into(),
                signature: format!("peak rss grows with rounds in ownership shape {}", name),
                detail: format!("shape {}: {} kb at {} rounds, {} kb at {} rounds", name, a, low, b, high),
                wo_pair: None,
            });
        }
    }
}

/// The functions whose reference counts don't balance, or can't be settled, as the
/// build reports them. A program can have such a mistake and still print what it should.
fn count_findings(seed: u64, stderr: &str) -> Vec<Finding> {
    let problems = stderr.lines().filter_map(|line| {
        let kinds = ["unbalanced", "borrow", "undecided fn"];
        let (kind, rest) = line.strip_prefix("  ")?.split_once(": ")?;
        let (_, problem) = rest.split_once(": ").filter(|_| kinds.contains(&kind))?;
        Some((format!("{kind}: {problem}"), line))
    });
    problems
        .map(|(problem, line)| Finding {
            seed,
            class: "count-check".into(),
            signature: signature_of(&problem),
            detail: line.trim().into(),
            wo_pair: None,
        })
        .collect()
}

pub fn run_case(
    seed: u64,
    files: &[(String, String)],
    expected: Option<&[ExpLine]>,
    tc: &Toolchain,
    case_dir: &Path,
    mode: RunMode,
) -> CaseOutcome {
    let _ = fs::remove_dir_all(case_dir);
    fs::create_dir_all(case_dir).expect("create case dir");
    // a relative out dir would otherwise break the exe spawn below: the
    // program path is resolved after the child's chdir into the case dir
    let case_dir = &fs::canonicalize(case_dir).expect("canonicalize case dir");
    for (name, content) in files {
        fs::write(case_dir.join(name), content).expect("write case file");
    }

    let mut findings: Vec<Finding> = Vec::new();
    let mut hang: Option<String> = None;
    let mut rejection: Option<String> = None;
    let mut run_stdout: Option<String> = None;
    let pith_s = tc.pith.to_string_lossy().to_string();

    // oracle: check
    let check = run_with_timeout(
        &pith_s,
        &["check", "main.pith"],
        case_dir,
        &tc.envs,
        Duration::from_secs(30),
    )
    .expect("spawn pith check");
    let check_out = format!("{}{}", check.stdout, check.stderr);
    let check_ok = check.code == Some(0) && !check.timed_out;
    if check.timed_out {
        hang = Some("check timeout".into());
    } else if let Some(sig) = check.signal {
        findings.push(Finding {
            seed,
            class: "check-crash".into(),
            signature: format!("pith check died: {}", signal_name(sig)),
            detail: tail(&check_out, 6),
            wo_pair: None,
        });
    } else if !check_ok && !check_out.contains("error[") {
        // the wrapper swallows a checker crash into a silent nonzero exit;
        // rerun the self-hosted checker directly to catch the signal
        let direct = run_with_timeout(
            &tc.self_host.to_string_lossy(),
            &["check", "main.pith"],
            case_dir,
            &tc.envs,
            Duration::from_secs(30),
        )
        .expect("spawn pith_main check");
        let sig_desc = match direct.signal {
            Some(sig) => format!("pith_main check died: {}", signal_name(sig)),
            None => format!(
                "pith check failed with no diagnostic (pith_main exit {:?})",
                direct.code
            ),
        };
        findings.push(Finding {
            seed,
            class: "check-crash".into(),
            signature: sig_desc,
            detail: tail(&format!("{}{}", direct.stdout, direct.stderr), 6),
            wo_pair: None,
        });
    } else if !check_ok {
        rejection = Some(first_error_code(&check.stdout, &check.stderr));
    }

    // oracle: build after a clean check
    let mut built = false;
    if check_ok && findings.is_empty() {
        let mut envs = tc.envs.clone();
        envs.push(("PITH_CHECK_COUNTS".into(), "2".into()));
        let build = run_with_timeout(&pith_s, &["build", "main.pith"], case_dir, &envs, Duration::from_secs(90))
            .expect("spawn pith build");
        findings.extend(count_findings(seed, &build.stderr));
        if build.timed_out {
            hang = Some("build timeout".into());
        } else if let Some(sig) = build.signal {
            findings.push(Finding {
                seed,
                class: "build-crash".into(),
                signature: format!("pith build died: {}", signal_name(sig)),
                detail: tail(&format!("{}{}", build.stdout, build.stderr), 6),
                wo_pair: None,
            });
        } else if build.code != Some(0) {
            // check accepted, build refused: always a compiler bug
            let kl = key_line(&build.stdout, &build.stderr);
            findings.push(Finding {
                seed,
                class: "build-fail".into(),
                signature: signature_of(&kl),
                detail: tail(&format!("{}{}", build.stdout, build.stderr), 6),
                wo_pair: None,
            });
        } else {
            built = true;
        }
    }

    // oracle: run the produced binary
    if built && mode == RunMode::Sanitize {
        let exe = case_dir.join("main");
        if exe.exists() {
            let exe_s = exe.to_string_lossy().to_string();
            run_stdout = run_sanitize_matrix(seed, &exe_s, case_dir, &tc.envs, expected, &mut findings, &mut hang);
        }
    } else if built {
        let valgrind_mem = matches!(mode, RunMode::Plain { valgrind_mem: true, .. });
        let leak = matches!(mode, RunMode::Plain { leak: true, .. });
        let exe = case_dir.join("main");
        if exe.exists() {
            let exe_s = exe.to_string_lossy().to_string();
            let run = run_with_timeout(&exe_s, &[], case_dir, &tc.envs, Duration::from_secs(10))
                .expect("spawn built binary");
            let combined = format!("{}{}", run.stdout, run.stderr);
            if run.timed_out {
                hang = Some("run timeout (possible hang/deadlock)".into());
            } else if let Some(sig) = run.signal {
                // dedup by fault site: a valgrind rerun tells the null-ish
                // dereference apart from the small-int-as-pointer one
                let signature = match fault_site_class(&exe_s, case_dir, &tc.envs) {
                    Some(cls) => format!("binary died: {} [{}]", signal_name(sig), cls),
                    None => format!("binary died: {}", signal_name(sig)),
                };
                findings.push(Finding {
                    seed,
                    class: "run-crash".into(),
                    signature,
                    detail: tail(&combined, 6),
                    wo_pair: None,
                });
            } else if run.code == Some(0) && !run.stdout.contains("done") {
                findings.push(Finding {
                    seed,
                    class: "run-silent".into(),
                    signature: "exit 0 without reaching the final marker".into(),
                    detail: tail(&combined, 6),
                    wo_pair: None,
                });
            } else if run.code != Some(0)
                && !combined.contains("pith runtime error")
                && !combined.contains("runtime error")
            {
                findings.push(Finding {
                    seed,
                    class: "run-silent".into(),
                    signature: format!("nonzero exit {:?} with no runtime error message", run.code),
                    detail: tail(&combined, 6),
                    wo_pair: None,
                });
            } else if run.code == Some(0) {
                run_stdout = Some(run.stdout.clone());
                // oracle: differential output. the generator predicted every
                // line, so any divergence on a clean run is a wrong answer.
                if let Some(exp) = expected {
                    if let Some(mm) = compare_output(&run.stdout, exp) {
                        let ne = normalize_digits(&mm.expected, false);
                        let na = normalize_digits(&mm.actual, false);
                        findings.push(Finding {
                            seed,
                            class: "wrong-output".into(),
                            signature: format!(
                                "wrong-output at line {}: expected '{}' got '{}'",
                                mm.idx, ne, na
                            ),
                            detail: mismatch_context(&run.stdout, exp, mm.idx),
                            wo_pair: Some((mm.expected, mm.actual)),
                        });
                    }
                }
                if findings.is_empty() && leak {
                    leak_oracle(seed, &exe_s, case_dir, &tc.envs, &mut findings);
                }
                if findings.is_empty() && valgrind_mem {
                    let vg = run_with_timeout(
                        "valgrind",
                        &["--error-exitcode=9", "--quiet", &exe_s],
                        case_dir,
                        &tc.envs,
                        Duration::from_secs(60),
                    );
                    if let Ok(vg) = vg {
                        if vg.code == Some(9) {
                            findings.push(Finding {
                                seed,
                                class: "valgrind".into(),
                                signature: signature_of(&key_line(&vg.stdout, &vg.stderr)),
                                detail: tail(&vg.stderr, 10),
                                wo_pair: None,
                            });
                        }
                    }
                }
            }
        }
    }

    CaseOutcome {
        findings,
        hang,
        check_accepted: check_ok,
        rejection,
        run_stdout,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_function_with_a_count_mistake_is_a_finding() {
        let report = "count check: 9 balanced, 1 unbalanced, 1 undecided, 4 without marks\n\
            \x20 unbalanced: pick_12: gives up 1 count(s) more than it took, on `field 14 11 8 string name`\n\
            \x20 undecided: 1 paths join with different counts\n\
            \x20 undecided fn: keep_3: paths join with different counts, at `jmp L7`\n";
        let signatures: Vec<String> = count_findings(1, report).into_iter().map(|f| f.signature).collect();
        let expected = [
            "unbalanced: gives up N count(s) more than it took, on `field N N N string name`",
            "undecided fn: paths join with different counts, at `jmp LN`",
        ];
        assert_eq!(signatures, expected);
        assert!(count_findings(1, "count check: 9 balanced, 0 unbalanced, 0 undecided, 4 without marks\n").is_empty());
    }

    fn lines(v: &[(&str, bool)]) -> Vec<ExpLine> {
        v.iter()
            .map(|(t, w)| ExpLine {
                text: t.to_string(),
                wildcard: *w,
            })
            .collect()
    }

    #[test]
    fn compare_matches_exactly() {
        let exp = lines(&[("a: 1", false), ("b: 2", false)]);
        assert!(compare_output("a: 1\nb: 2\n", &exp).is_none());
    }

    #[test]
    fn compare_flags_first_divergence() {
        let exp = lines(&[("a: 1", false), ("b: 2", false), ("c: 3", false)]);
        let mm = compare_output("a: 1\nb: 9\nc: 3\n", &exp).unwrap();
        assert_eq!(mm.idx, 1);
        assert_eq!(mm.expected, "b: 2");
        assert_eq!(mm.actual, "b: 9");
    }

    #[test]
    fn compare_skips_wildcards() {
        let exp = lines(&[("a: 1", false), ("", true), ("c: 3", false)]);
        assert!(compare_output("a: 1\nanything\nc: 3\n", &exp).is_none());
    }

    #[test]
    fn compare_catches_missing_and_extra() {
        let exp = lines(&[("a: 1", false), ("b: 2", false)]);
        let mm = compare_output("a: 1\n", &exp).unwrap();
        assert_eq!((mm.idx, mm.actual.as_str()), (1, "<missing>"));
        let mm = compare_output("a: 1\nb: 2\nextra\n", &exp).unwrap();
        assert_eq!((mm.idx, mm.expected.as_str()), (2, "<end>"));
    }

    #[test]
    fn fault_addr_parses_both_valgrind_forms() {
        let a = "==1== Invalid read of size 8\n==1==  Address 0x10 is not stack'd, malloc'd or (recently) free'd\n";
        assert_eq!(parse_fault_addr(a), Some(0x10));
        let b = "==1==  Access not within mapped region at address 0x4F22A8\n";
        assert_eq!(parse_fault_addr(b), Some(0x4F22A8));
        assert_eq!(parse_fault_addr("nothing here"), None);
    }

    #[test]
    fn asan_filter_skips_the_benign_probe_and_buckets_by_frame() {
        let benign = "==1==ERROR: AddressSanitizer: global-buffer-overflow on address 0x55 at pc 0x66\nREAD of size 16\n  0x55 is located 0 bytes before global variable 'alloc_pool' defined in ...\n";
        assert!(asan_real_reports(benign).is_empty());
        let uaf = "==1==ERROR: AddressSanitizer: heap-use-after-free on address 0x7b at pc 0x55 bp 0x7f sp 0x7f\nREAD of size 4 at 0x7b thread T0\n    #0 0x55 in pith_struct_release (/x/main+0xac)\n    #1 0x56 in __tuple_cascade_u0_m1 pith_module\nfreed by thread T0 here:\n    #0 0x57 in free (/x/main+0x1)\n    #1 0x58 in main (/x/main+0x2)\npreviously allocated by thread T0 here:\n    #1 0x59 in pith_struct_alloc (/x/main+0x3)\n    #2 0x5a in opair pith_module\nSUMMARY: AddressSanitizer: heap-use-after-free\n";
        let got = asan_real_reports(uaf);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "heap-use-after-free use:__tuple_cascade_uN_mN free:main alloc:opair");
    }

    #[test]
    fn addr_classes() {
        assert_eq!(classify_addr(0x0), "null-ish");
        assert_eq!(classify_addr(0x8), "null-ish");
        assert_eq!(classify_addr(0x4f22), "small-int-as-pointer");
        assert_eq!(classify_addr(0x7f0012345678), "other");
    }
}
