// regex_match: rust counterpart of bench/regex_match.pith.
//
// uses the rust regex crate on the same log parsing, email scanning,
// linear-time backtracking-trap and replace_all workloads.
//
// build: cargo build --release --manifest-path bench/regex_match_rust/Cargo.toml
// run:   ./bench/regex_match_rust/target/release/regex_match_rust <logs|search> <rounds>

use std::env;

use regex::{NoExpand, Regex};

fn arg_text(i: usize, fallback: &str) -> String {
    env::args().nth(i).unwrap_or_else(|| fallback.to_string())
}

fn arg_int(i: usize, fallback: usize) -> usize {
    arg_text(i, "")
        .parse::<usize>()
        .ok()
        .filter(|&v| v > 0)
        .unwrap_or(fallback)
}

fn hex8(mut x: usize) -> String {
    const DIGITS: &[u8] = b"0123456789abcdef";
    let mut buf = [0u8; 8];
    for i in (0..8).rev() {
        buf[i] = DIGITS[x % 16];
        x /= 16;
    }
    String::from_utf8(buf.to_vec()).unwrap()
}

fn make_log_lines() -> Vec<String> {
    let levels = ["INFO", "INFO", "WARN", "INFO", "ERROR", "INFO", "DEBUG", "CRITICAL"];
    let methods = ["GET", "POST", "PUT", "DELETE"];
    let paths = ["/api/v1/items/42", "/api/v1/orders/99", "/health", "/auth/token"];
    let codes = [200, 201, 404, 502, 200];
    (0..256)
        .map(|i| {
            let mm = 10 + (i % 50);
            let ss = 10 + ((i * 7) % 50);
            let id = hex8(1000000 + i * 7919);
            format!(
                "2026-12-01T12:{mm}:{ss}Z {} req-{id} {} {} status={} ms={} user=u{}",
                levels[i % 8],
                methods[i % 4],
                paths[i % 4],
                codes[i % 5],
                (i * 13 + 5) % 450,
                1000 + i
            )
        })
        .collect()
}

fn run_logs(rounds: usize) -> i64 {
    let lines = make_log_lines();
    let re_level = Regex::new(r"ERROR|WARN|CRITICAL").unwrap();
    let re_req = Regex::new(r"([A-Z]+) (/[^ ]+) status=([0-9]+) ms=([0-9]+)").unwrap();
    let re_id = Regex::new(r"req-[0-9a-f]{8}").unwrap();

    let mut matched_levels: i64 = 0;
    let mut cap_sum: i64 = 0;
    let mut id_sum: i64 = 0;
    for _ in 0..rounds {
        for line in &lines {
            if re_level.is_match(line) {
                matched_levels += 1;
            }
            if let Some(caps) = re_req.captures(line) {
                cap_sum += (caps[1].len() + caps[2].len() + caps[3].len() + caps[4].len()) as i64;
            }
            for m in re_id.find_iter(line) {
                id_sum += (m.start() + m.end()) as i64;
            }
        }
    }
    (matched_levels * 7 + cap_sum * 3 + id_sum) % 1000000007
}

fn make_corpus() -> String {
    let users = ["alice.smith", "bob_jones", "carol-9", "dave.k"];
    let domains = ["service-1.example.com", "eu.corp.org", "mail.dev.io", "ops.test.net"];
    let parts: Vec<String> = (0..128)
        .map(|i| {
            let mut line = format!(
                "entry {i} contact={}{}@{} token={} note=regular service status ok",
                users[i % 4],
                i % 10,
                domains[i % 4],
                100000 + i * 37
            );
            if i % 3 == 0 {
                line.push_str(&format!(" cc={}@{}", users[(i + 1) % 4], domains[(i + 2) % 4]));
            }
            line
        })
        .collect();
    parts.join("\n")
}

fn make_redact_text() -> String {
    let parts: Vec<String> = (0..64)
        .map(|i| format!("row={i} token={} status=ok", 50000 + i * 19))
        .collect();
    parts.join(" ")
}

fn run_search(rounds: usize) -> i64 {
    let corpus = make_corpus();
    let redact_text = make_redact_text();
    let re_email = Regex::new(r"[a-z0-9._-]+@[a-z0-9.-]+\.[a-z]{2,4}").unwrap();
    let re_trap = Regex::new(r"a?a?a?a?a?a?a?a?a?a?a?a?a?a?a?a?a?a?a?a?aaaaaaaaaaaaaaaaaaaa").unwrap();
    let re_tok = Regex::new(r"token=[0-9]+").unwrap();
    let trap_yes = "aaaaaaaaaaaaaaaaaaaa";
    let trap_no = "aaaaaaaaaaaaaaaaaaab";

    let mut email_count: i64 = 0;
    let mut email_span: i64 = 0;
    let mut trap_hits: i64 = 0;
    let mut redact_len: i64 = 0;
    for _ in 0..rounds {
        for m in re_email.find_iter(&corpus) {
            email_count += 1;
            email_span = (email_span + (m.start() + m.end()) as i64) % 1000000007;
        }
        for _ in 0..20 {
            if re_trap.is_match(trap_yes) {
                trap_hits += 1;
            }
            if re_trap.is_match(trap_no) {
                trap_hits += 100;
            }
        }
        let replaced = re_tok.replace_all(&redact_text, NoExpand("token=REDACTED"));
        redact_len += replaced.len() as i64;
    }
    (email_count * 13 + email_span + trap_hits * 17 + redact_len) % 1000000007
}

fn main() {
    let mode = arg_text(1, "logs");
    let rounds = arg_int(2, 20);
    let checksum = if mode == "search" {
        run_search(rounds)
    } else {
        run_logs(rounds)
    };
    println!("regex_match mode={mode} rounds={rounds}");
    println!("checksum={checksum}");
}
