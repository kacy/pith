// levenshtein: rust counterpart of bench/levenshtein.pith.
//
// builds the exact same deterministic byte corpus from a 31-bit LCG and runs
// the same 1-row Wagner-Fischer edit distance kernel with a reused row buffer.
//
// build: rustc -O -o bench/levenshtein_rust bench/levenshtein.rs
// run:   ./bench/levenshtein_rust 80 350 650

fn parse_arg(index: usize, fallback: usize) -> usize {
    if let Some(arg) = std::env::args().nth(index) {
        if let Ok(n) = arg.parse::<usize>() {
            if n > 0 {
                return n;
            }
        }
    }
    fallback
}

fn lcg_next(state: i64) -> i64 {
    (state.wrapping_mul(1103515245).wrapping_add(12345)) & 0x7fffffff
}

fn build_corpus(count: usize, min_len: usize, max_len: usize) -> Vec<Vec<u8>> {
    let mut state: i64 = 42;
    let mut words = Vec::with_capacity(count);
    let span = (max_len - min_len + 1) as i64;
    for _ in 0..count {
        state = lcg_next(state);
        let wlen = min_len + (state % span) as usize;
        let mut buf = Vec::with_capacity(wlen);
        for _ in 0..wlen {
            state = lcg_next(state);
            let ch = state % 27;
            buf.push(if ch == 26 { 32 } else { (97 + ch) as u8 });
        }
        words.push(buf);
    }
    words
}

fn levenshtein(a_in: &[u8], b_in: &[u8], row: &mut [i64]) -> i64 {
    let (s1, s2) = if a_in.len() < b_in.len() {
        (b_in, a_in)
    } else {
        (a_in, b_in)
    };
    let m = s1.len();
    let n = s2.len();
    let row = &mut row[..=n];
    for (j, slot) in row.iter_mut().enumerate() {
        *slot = j as i64;
    }
    for i in 1..=m {
        let c1 = s1[i - 1];
        let mut prev_diag = (i - 1) as i64;
        let mut left = i as i64;
        row[0] = left;
        for j in 1..=n {
            let up = row[j];
            let cost = if c1 == s2[j - 1] { 0 } else { 1 };
            let sub = prev_diag.wrapping_add(cost);
            let best = up.wrapping_add(1).min(sub).min(left.wrapping_add(1));
            prev_diag = up;
            left = best;
            row[j] = best;
        }
    }
    row[n]
}

fn main() {
    let count = parse_arg(1, 80);
    let min_len = parse_arg(2, 350);
    let max_len = parse_arg(3, 650);
    let words = build_corpus(count, min_len, max_len);
    let mut row = vec![0i64; max_len + 1];

    let mut total: i64 = 0;
    let mut min_d: i64 = 1_000_000_000;
    let mut pairs: usize = 0;
    for i in 0..words.len() {
        for j in 0..words.len() {
            if i == j {
                continue;
            }
            let d = levenshtein(&words[i], &words[j], &mut row);
            if d < min_d {
                min_d = d;
            }
            total += d;
            pairs += 1;
        }
    }
    println!("checksum={total} pairs={pairs} min={min_d}");
}
