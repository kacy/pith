// map_churn: rust counterpart of bench/map_churn.pith.
//
// large working-set HashMap churn with struct values: inserts n scattered
// keys, looks up and updates every entry alongside n misses, removes half the
// entries, inserts n/2 fresh entries through the deleted slots, and iterates
// all remaining values.
//
// build: rustc -O -o bench/map_churn_rust bench/map_churn.rs
// run:   ./bench/map_churn_rust <int_struct|string_struct> <keys> <rounds>

use std::collections::HashMap;
use std::env;

struct Record {
    id: i64,
    score: i64,
    count: i64,
    tag: String,
}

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

fn make_tags() -> Vec<String> {
    (0..16).map(|i| format!("region-{i}-zone")).collect()
}

fn int_key(i: usize) -> i64 {
    ((i as i64) * 104729 + 13) % 1000000007
}

fn run_int_struct(n: usize, rounds: usize) -> i64 {
    let tags = make_tags();
    let mut checksum: i64 = 0;
    for r in 0..rounds {
        let mut m: HashMap<i64, Record> = HashMap::new();
        for i in 0..n {
            let k = int_key(i);
            m.insert(
                k,
                Record {
                    id: i as i64,
                    score: ((i * 7 + r) % 1000) as i64,
                    count: 1,
                    tag: tags[i % 16].clone(),
                },
            );
        }
        let mut misses: i64 = 0;
        for i in 0..n {
            let k = int_key(i);
            if let Some(rec) = m.get_mut(&k) {
                rec.score += (i % 7) as i64 + 1;
                rec.count += 1;
                rec.tag = tags[(i + r) % 16].clone();
            }
            let miss_k = int_key(n + i);
            if !m.contains_key(&miss_k) {
                misses += 1;
            }
        }
        for i in (0..n).step_by(2) {
            m.remove(&int_key(i));
        }
        let half = n / 2;
        for i in 0..half {
            let k = int_key(n + i);
            m.insert(
                k,
                Record {
                    id: (n + i) as i64,
                    score: ((i * 11 + r) % 1000) as i64,
                    count: 3,
                    tag: tags[(i + 3) % 16].clone(),
                },
            );
        }
        let mut round_sum: i64 = 0;
        for rec in m.values() {
            round_sum += rec.id * 3 + rec.score * 5 + rec.count * 7 + rec.tag.len() as i64;
        }
        checksum += round_sum + misses + m.len() as i64;
    }
    checksum
}

fn run_string_struct(n: usize, rounds: usize) -> i64 {
    let tags = make_tags();
    let keys: Vec<String> = (0..2 * n)
        .map(|i| format!("svc-{}-item", int_key(i)))
        .collect();
    let mut checksum: i64 = 0;
    for r in 0..rounds {
        let mut m: HashMap<String, Record> = HashMap::new();
        for i in 0..n {
            m.insert(
                keys[i].clone(),
                Record {
                    id: i as i64,
                    score: ((i * 7 + r) % 1000) as i64,
                    count: 1,
                    tag: tags[i % 16].clone(),
                },
            );
        }
        let mut misses: i64 = 0;
        for i in 0..n {
            if let Some(rec) = m.get_mut(&keys[i]) {
                rec.score += (i % 7) as i64 + 1;
                rec.count += 1;
                rec.tag = tags[(i + r) % 16].clone();
            }
            if !m.contains_key(&keys[n + i]) {
                misses += 1;
            }
        }
        for i in (0..n).step_by(2) {
            m.remove(&keys[i]);
        }
        let half = n / 2;
        for i in 0..half {
            m.insert(
                keys[n + i].clone(),
                Record {
                    id: (n + i) as i64,
                    score: ((i * 11 + r) % 1000) as i64,
                    count: 3,
                    tag: tags[(i + 3) % 16].clone(),
                },
            );
        }
        let mut round_sum: i64 = 0;
        for rec in m.values() {
            round_sum += rec.id * 3 + rec.score * 5 + rec.count * 7 + rec.tag.len() as i64;
        }
        checksum += round_sum + misses + m.len() as i64;
    }
    checksum
}

fn main() {
    let flavor = arg_text(1, "int_struct");
    let n = arg_int(2, 100000);
    let rounds = arg_int(3, 4);
    let checksum = if flavor == "string_struct" {
        run_string_struct(n, rounds)
    } else {
        run_int_struct(n, rounds)
    };
    println!("map_churn flavor={flavor} keys={n} rounds={rounds}");
    println!("checksum={checksum}");
}
