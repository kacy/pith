// gzip_codec: rust counterpart of bench/gzip_codec.pith.
//
// uses flate2 (default pure-rust miniz_oxide backend, Compression::default())
// on the same ~64 KB structured JSON log corpus.
//
// build: cargo build --release --manifest-path bench/gzip_codec_rust/Cargo.toml
// run:   ./bench/gzip_codec_rust/target/release/gzip_codec_rust <encode|decode> <rounds>

use std::env;
use std::fmt::Write as _;
use std::io::{Read, Write};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;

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

fn synth_logs(count: usize) -> Vec<u8> {
    let levels = ["INFO", "WARN", "ERROR", "DEBUG"];
    let paths = ["/api/v1/users", "/api/v1/orders", "/health", "/metrics"];
    let mut out = String::with_capacity(count * 144);
    for i in 0..count {
        let trace = ((i as i64) * 2654435761 + 1013904223) % 2147483647;
        let _ = writeln!(
            out,
            "{{\"ts\":\"2026-12-01T18:{}:{}Z\",\"level\":\"{}\",\"svc\":\"checkout\",\"trace\":\"{}\",\"path\":\"{}\",\"status\":{},\"ms\":{}}}",
            10 + (i % 50),
            10 + ((i * 7) % 50),
            levels[i % 4],
            trace,
            paths[i % 4],
            200 + (i % 5) * 76,
            i % 250
        );
    }
    out.into_bytes()
}

fn hash_bytes(data: &[u8]) -> i64 {
    let mut h: i64 = 1469598103;
    for &b in data {
        h = (h * 131 + b as i64) % 1000000007;
    }
    h
}

fn gzip_compress(data: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

fn gzip_decompress(frame: &[u8]) -> Vec<u8> {
    let mut dec = GzDecoder::new(frame);
    let mut out = Vec::new();
    dec.read_to_end(&mut out).unwrap();
    out
}

fn main() {
    let mode = arg_text(1, "encode");
    let rounds = arg_int(2, 40);
    let raw = synth_logs(480);
    let raw_len = raw.len();
    let raw_hash = hash_bytes(&raw);

    if mode == "decode" {
        let frame = gzip_compress(&raw);
        let mut total_out: i64 = 0;
        let mut first_hash: i64 = 0;
        for r in 0..rounds {
            let out = gzip_decompress(&frame);
            total_out += out.len() as i64;
            if r == 0 {
                first_hash = hash_bytes(&out);
            }
        }
        println!(
            "gzip_codec mode={mode} rounds={rounds} raw={raw_len} comp={}",
            frame.len()
        );
        println!("checksum={first_hash}:{total_out}");
        return;
    }

    let mut last_comp = 0usize;
    let mut rt_hash: i64 = 0;
    for r in 0..rounds {
        let frame = gzip_compress(&raw);
        last_comp = frame.len();
        if r == 0 {
            let rt = gzip_decompress(&frame);
            rt_hash = hash_bytes(&rt);
        }
    }
    assert_eq!(rt_hash, raw_hash, "gzip round-trip mismatch");
    println!("gzip_codec mode={mode} rounds={rounds} raw={raw_len} comp={last_comp}");
    println!("checksum={rt_hash}:{raw_len}:{rounds}");
}
