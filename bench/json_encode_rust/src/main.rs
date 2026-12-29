// json_encode: rust counterpart of bench/json_encode.pith.
//
// encodes a batch of 32 OrderEvent structs into a JSON array using serde_json:
//
//   writer  serde_json::to_vec on typed Vec<OrderEvent>
//   dom     dynamic serde_json::Value::Array built fresh each round + to_vec
//   value   a struct that holds the slice, serialized directly
//
// build: cargo build --release --manifest-path bench/json_encode_rust/Cargo.toml
// run:   ./bench/json_encode_rust/target/release/json_encode_rust <writer|dom|value> <rounds>

use std::env;

use serde::Serialize;
use serde_json::{Map, Value};

#[derive(Serialize)]
struct OrderEvent {
    active: bool,
    buckets: Vec<i64>,
    id: i64,
    latency_us: i64,
    message: String,
    region: String,
    service: String,
}

#[derive(Serialize)]
struct OrderBatch {
    events: Vec<OrderEvent>,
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

fn make_batch() -> Vec<OrderEvent> {
    let services = ["gateway", "ledger", "billing", "catalog"];
    let regions = ["us-east-1", "us-west-2", "eu-central-1", "ap-northeast-1"];
    let messages = [
        "request completed cleanly",
        "retried upstream \"node-2\" after timeout",
        "path C:\\logs\\api\nline 2",
        "cache hit ratio nominal for shard 7",
    ];
    let mut batch = Vec::with_capacity(32);
    for i in 0..32usize {
        batch.push(OrderEvent {
            active: i % 3 != 0,
            buckets: vec![
                (10 + i) as i64,
                (25 + i * 2) as i64,
                (100 + i * 5) as i64,
                (500 + i * 11) as i64,
            ],
            id: (10000 + i) as i64,
            latency_us: (120 + (i * 37) % 900) as i64,
            message: messages[i % 4].to_string(),
            region: regions[i % 4].to_string(),
            service: services[i % 4].to_string(),
        });
    }
    batch
}

fn hash_bytes(data: &[u8]) -> i64 {
    let mut h: i64 = 1469598103;
    for &b in data {
        h = (h * 131 + b as i64) % 1000000007;
    }
    h
}

fn encode_dom_round(batch: &[OrderEvent]) -> Vec<u8> {
    let mut arr = Vec::with_capacity(batch.len());
    for ev in batch {
        let mut obj = Map::new();
        obj.insert("active".to_string(), Value::Bool(ev.active));
        obj.insert(
            "buckets".to_string(),
            Value::Array(ev.buckets.iter().map(|&x| Value::from(x)).collect()),
        );
        obj.insert("id".to_string(), Value::from(ev.id));
        obj.insert("latency_us".to_string(), Value::from(ev.latency_us));
        obj.insert("message".to_string(), Value::String(ev.message.clone()));
        obj.insert("region".to_string(), Value::String(ev.region.clone()));
        obj.insert("service".to_string(), Value::String(ev.service.clone()));
        arr.push(Value::Object(obj));
    }
    serde_json::to_vec(&Value::Array(arr)).unwrap()
}

fn main() {
    let mode = arg_text(1, "writer");
    let rounds = arg_int(2, 20000);
    let orders = OrderBatch {
        events: make_batch(),
    };
    let batch = &orders.events;
    let mut total_bytes: i64 = 0;
    let mut first_hash: i64 = 0;
    let mut sample_sum: i64 = 0;
    for r in 0..rounds {
        let raw = if mode == "dom" {
            encode_dom_round(batch)
        } else if mode == "value" {
            serde_json::to_vec(&orders).unwrap()
        } else {
            serde_json::to_vec(batch).unwrap()
        };
        let n = raw.len();
        total_bytes += n as i64;
        if r == 0 {
            first_hash = hash_bytes(&raw);
        }
        sample_sum += raw[0] as i64 + raw[n / 2] as i64 + raw[n - 1] as i64;
    }
    println!("json_encode mode={mode} rounds={rounds} bytes={total_bytes}");
    println!("checksum={first_hash}:{total_bytes}:{sample_sum}");
}
