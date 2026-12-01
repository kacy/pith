// protobuf_codec: rust counterpart of bench/protobuf_codec.pith.
//
// uses prost::Message derive for proto3 wire encoding and decoding of the same
// TelemetrySpan message schema.
//
// build: cargo build --release --manifest-path bench/protobuf_codec_rust/Cargo.toml
// run:   ./bench/protobuf_codec_rust/target/release/protobuf_codec_rust <encode|decode> <rounds>

use std::env;

use prost::Message;

#[derive(Clone, PartialEq, Message)]
struct SpanMeta {
    #[prost(string, tag = "1")]
    key: String,
    #[prost(string, tag = "2")]
    value: String,
    #[prost(int64, tag = "3")]
    version: i64,
}

#[derive(Clone, PartialEq, Message)]
struct TelemetrySpan {
    #[prost(int64, tag = "1")]
    id: i64,
    #[prost(string, tag = "2")]
    trace_id: String,
    #[prost(string, tag = "3")]
    service: String,
    #[prost(fixed64, tag = "4")]
    timestamp_ns: u64,
    #[prost(sint64, tag = "5")]
    delta: i64,
    #[prost(bool, tag = "6")]
    ok: bool,
    #[prost(double, tag = "7")]
    score: f64,
    #[prost(bytes = "vec", tag = "8")]
    payload: Vec<u8>,
    #[prost(int64, repeated, tag = "9")]
    samples: Vec<i64>,
    #[prost(message, optional, tag = "10")]
    meta: Option<SpanMeta>,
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

fn make_payload(seed: usize) -> Vec<u8> {
    (0..64).map(|j| ((seed + j * 17) % 251) as u8).collect()
}

fn make_spans() -> Vec<TelemetrySpan> {
    let services = ["gateway", "ledger", "billing", "catalog"];
    let meta_keys = ["env", "shard", "tier", "region"];
    let meta_vals = ["prod-us", "shard-04", "tier-1", "eu-west"];
    let mut spans = Vec::with_capacity(64);
    for i in 0..64usize {
        let delta = if i % 2 == 1 {
            -((i * 13 + 5) as i64)
        } else {
            (i * 13 + 5) as i64
        };
        spans.push(TelemetrySpan {
            id: (100000 + i) as i64,
            trace_id: format!("trace-0000{}-abcdef", 1000 + i),
            service: services[i % 4].to_string(),
            timestamp_ns: 1700000000000000000u64 + (i as u64) * 1337,
            delta,
            ok: i % 3 != 0,
            score: ((i % 100) + 1) as f64 * 0.25,
            payload: make_payload(i),
            samples: vec![
                (10 + i) as i64,
                (200 + i * 3) as i64,
                (4096 + i * 7) as i64,
                (131072 + i * 11) as i64,
                (1 + (i % 5)) as i64,
                (50 + i * 2) as i64,
                (999 + i * 5) as i64,
                (65536 + i * 9) as i64,
            ],
            meta: Some(SpanMeta {
                key: meta_keys[i % 4].to_string(),
                value: meta_vals[i % 4].to_string(),
                version: ((i % 9) + 1) as i64,
            }),
        });
    }
    spans
}

fn hash_bytes(data: &[u8]) -> i64 {
    let mut h: i64 = 1469598103;
    for &b in data {
        h = (h * 131 + b as i64) % 1000000007;
    }
    h
}

fn span_checksum(s: &TelemetrySpan) -> i64 {
    let sample_sum: i64 = s.samples.iter().sum();
    let ok_v: i64 = if s.ok { 1 } else { 0 };
    let score_q = (s.score * 4.0) as i64;
    let psum = if !s.payload.is_empty() {
        s.payload[0] as i64 + s.payload[s.payload.len() - 1] as i64
    } else {
        0
    };
    let (mk, mv, mver) = match &s.meta {
        Some(m) => (m.key.len() as i64, m.value.len() as i64, m.version),
        None => (0, 0, 0),
    };
    (s.id
        + (s.trace_id.len() as i64) * 3
        + (s.service.len() as i64) * 5
        + (s.timestamp_ns % 100000) as i64
        + s.delta
        + ok_v * 11
        + score_q * 13
        + psum
        + sample_sum
        + mk
        + mv
        + mver * 17)
        % 1000000007
}

fn main() {
    let mode = arg_text(1, "encode");
    let rounds = arg_int(2, 200000);
    let spans = make_spans();
    if mode == "decode" {
        let encoded: Vec<Vec<u8>> = spans.iter().map(|s| s.encode_to_vec()).collect();
        let mut checksum: i64 = 0;
        for r in 0..rounds {
            let s = TelemetrySpan::decode(encoded[r % 64].as_slice()).unwrap();
            checksum = (checksum + span_checksum(&s)) % 1000000007;
        }
        println!("protobuf_codec mode={mode} rounds={rounds}");
        println!("checksum={checksum}");
        return;
    }
    let mut total_bytes: i64 = 0;
    let mut first_hash: i64 = 0;
    for r in 0..rounds {
        let raw = spans[r % 64].encode_to_vec();
        total_bytes += raw.len() as i64;
        if r == 0 {
            first_hash = hash_bytes(&raw);
        }
    }
    println!("protobuf_codec mode={mode} rounds={rounds} bytes={total_bytes}");
    println!("checksum={first_hash}:{total_bytes}");
}
