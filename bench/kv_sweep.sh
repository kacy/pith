#!/usr/bin/env bash
# Interleaved, CPU-pinned sweep of the RESP2 sharded LRU KV servers (Pith, Go,
# and Rust tokio) driven by bench/kv_bench.go.
#
#   bench/kv_sweep.sh
#
# Settings (environment):
#   PITH         pith compiler (default: ./target/release/pith if present, else pith)
#   ARMS         arms to run (default: "pith go rust"). llvm is the pith server
#                built with PITH_BACKEND=llvm
#   PROFILES     "pipeline:conns" pairs (default: "1:32 1:128 1:256 16:32 16:128")
#   TRIALS       interleaved rounds per profile; median reported (default: 3)
#   DURATION     measured run duration (default: 5s)
#   WARMUP       unmeasured warmup duration (default: 1s)
#   KEYS         Zipfian keyspace size (default: 100000)
#   MAX_KEYS     server LRU capacity across 64 shards (default: 65536)
#   VAL_SIZE     value payload size in bytes (default: 64)
#   SERVER_CPUS  taskset CPU list for the server (default: 0-7,16-23)
#   CLIENT_CPUS  taskset CPU list for kv_bench (default: 8-15,24-31)
#   WORKERS      PITH_GREEN_WORKERS / GOMAXPROCS / TOKIO_WORKERS (default: 16)
#   PORT         first port; increments per run (default: 18380)
#
# Short smoke run:
#   TRIALS=1 DURATION=2s WARMUP=500ms PROFILES="1:32 16:32" bench/kv_sweep.sh
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

arms=(${ARMS:-pith go rust})
profiles=(${PROFILES:-1:32 1:128 1:256 16:32 16:128})
trials=${TRIALS:-3}
duration=${DURATION:-5s}
warmup=${WARMUP:-1s}
keys=${KEYS:-100000}
max_keys=${MAX_KEYS:-65536}
val_size=${VAL_SIZE:-64}
server_cpus=${SERVER_CPUS:-0-7,16-23}
client_cpus=${CLIENT_CPUS:-8-15,24-31}
workers=${WORKERS:-16}
port=${PORT:-18380}

ulimit -n 65536 2>/dev/null || true

work=$(mktemp -d)
server_pid=
cleanup() {
    if [ -n "$server_pid" ]; then
        kill "$server_pid" 2>/dev/null || true
        wait "$server_pid" 2>/dev/null || true
    fi
    rm -rf "$work"
}
trap cleanup EXIT

echo "building kv_bench driver..." >&2
go build -o "$work/kv_bench" bench/kv_bench.go

pith_bin=${PITH_SERVER:-}
llvm_bin=${LLVM_SERVER:-}
go_bin=${GO_SERVER:-}
rust_bin=${RUST_SERVER:-}
cargo_target=${CARGO_TARGET_DIR:-$work/cargo}

# build_pith_arm <backend>: build the pith server and print the binary's path
build_pith_arm() {
    local pith=${PITH:-}
    if [ -z "$pith" ]; then
        pith=pith
        [ -x ./target/release/pith ] && pith=./target/release/pith
    fi
    echo "building pith arm with $pith and $1..." >&2
    PITH_BACKEND=$1 "$pith" build bench/kv_server.pith -o "$work/kv_server_$1" >&2
    echo "$work/kv_server_$1"
}
for arm in "${arms[@]}"; do
    case $arm in
    pith) [ -n "$pith_bin" ] || pith_bin=$(build_pith_arm cranelift) ;;
    llvm) [ -n "$llvm_bin" ] || llvm_bin=$(build_pith_arm llvm) ;;
    go)
        if [ -z "$go_bin" ]; then
            echo "building go arm..." >&2
            go build -o "$work/kv_server_go" bench/kv_server.go
            go_bin="$work/kv_server_go"
        fi
        ;;
    rust)
        if [ -z "$rust_bin" ]; then
            echo "building rust arm..." >&2
            cargo build --release --quiet --manifest-path bench/kv_server_rust/Cargo.toml --target-dir "$cargo_target"
            rust_bin="$cargo_target/release/kv_server_rust"
        fi
        ;;
    *)
        echo "unknown arm: $arm" >&2
        exit 1
        ;;
    esac
done

start_server() {
    local arm=$1
    local p=$2
    local mk=$3
    case $arm in
    pith) env PITH_GREEN_WORKERS="$workers" taskset -c "$server_cpus" "$pith_bin" "$p" "$mk" >/dev/null 2>&1 & ;;
    llvm) env PITH_GREEN_WORKERS="$workers" taskset -c "$server_cpus" "$llvm_bin" "$p" "$mk" >/dev/null 2>&1 & ;;
    go)   env GOMAXPROCS="$workers"         taskset -c "$server_cpus" "$go_bin" "$p" "$mk" >/dev/null 2>&1 & ;;
    rust) env TOKIO_WORKERS="$workers"      taskset -c "$server_cpus" "$rust_bin" "$p" "$mk" >/dev/null 2>&1 & ;;
    esac
    server_pid=$!
}

stop_server() {
    if [ -n "$server_pid" ]; then
        kill "$server_pid" 2>/dev/null || true
        wait "$server_pid" 2>/dev/null || true
        server_pid=
    fi
}

# Conformance + LRU eviction verification against every arm before timing.
echo "verifying RESP2 protocol and per-shard LRU eviction..." >&2
for arm in "${arms[@]}"; do
    p=$port
    port=$((port + 1))
    start_server "$arm" "$p" 256
    "$work/kv_bench" --addr "127.0.0.1:$p" --verify --max-keys 256 >/dev/null
    stop_server
    echo "  $arm: verify ok" >&2
done

results="$work/results.tsv"
: > "$results"

for prof in "${profiles[@]}"; do
    pipe=${prof%%:*}
    conns=${prof##*:}
    for ((t = 0; t < trials; t++)); do
        for ((idx = 0; idx < ${#arms[@]}; idx++)); do
            arm=${arms[$(((idx + t) % ${#arms[@]}))]}
            p=$port
            port=$((port + 1))
            start_server "$arm" "$p" "$max_keys"
            line=$(env GOMAXPROCS="$workers" taskset -c "$client_cpus" \
                "$work/kv_bench" \
                --addr "127.0.0.1:$p" \
                --conns "$conns" \
                --pipeline "$pipe" \
                --duration "$duration" \
                --warmup "$warmup" \
                --keys "$keys" \
                --max-keys "$max_keys" \
                --val-size "$val_size" \
                --server-pid "$server_pid")
            stop_server
            echo -e "${prof}\t${arm}\t${t}\t${line}" >> "$results"
            echo "  [profile=${prof} trial=$((t+1))/${trials} arm=${arm}] ${line}" >&2
        done
    done
done

python3 - "$results" "${profiles[*]}" "${arms[*]}" <<'PY'
import sys, statistics, re

path, profs_s, arms_s = sys.argv[1], sys.argv[2], sys.argv[3]
profs = profs_s.split()
arms = arms_s.split()

data = {}
with open(path) as f:
    for raw in f:
        prof, arm, trial, line = raw.rstrip("\n").split("\t")
        kv = dict(re.findall(r"(\w+)=([0-9.\-]+)", line))
        data.setdefault((prof, arm), []).append({
            "ops": float(kv["ops_per_sec"]),
            "p50": float(kv["p50_us"]),
            "p99": float(kv["p99_us"]),
            "rss": float(kv["rss_mb"]),
            "hwm": float(kv["hwm_mb"]),
            "err": int(kv["errors"]),
        })

print()
print(f"{'profile':10s} {'arm':6s} {'ops/s':>12s} {'p50 us':>9s} {'p99 us':>9s} {'rss MB':>8s} {'hwm MB':>8s} {'errs':>5s}")
print("-" * 74)
for prof in profs:
    for arm in arms:
        rows = data[(prof, arm)]
        ops = statistics.median(r["ops"] for r in rows)
        p50 = statistics.median(r["p50"] for r in rows)
        p99 = statistics.median(r["p99"] for r in rows)
        rss = statistics.median(r["rss"] for r in rows)
        hwm = statistics.median(r["hwm"] for r in rows)
        err = sum(r["err"] for r in rows)
        print(f"{prof:10s} {arm:6s} {ops:12,.0f} {p50:9.1f} {p99:9.1f} {rss:8.1f} {hwm:8.1f} {err:5d}")
    if "pith" in arms and ("go" in arms or "rust" in arms):
        p_ops = statistics.median(r["ops"] for r in data[(prof, "pith")])
        parts = []
        if "go" in arms:
            g_ops = statistics.median(r["ops"] for r in data[(prof, "go")])
            parts.append(f"pith/go={p_ops/g_ops:.2f}x")
        if "rust" in arms:
            r_ops = statistics.median(r["ops"] for r in data[(prof, "rust")])
            parts.append(f"pith/rust={p_ops/r_ops:.2f}x")
        print(f"  -> {prof}: " + ", ".join(parts))
PY
