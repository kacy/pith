#!/usr/bin/env bash
# run the grpc unary echo benchmark: one local tls server, and the go, rust and
# pith clients each timing many calls over one connection. all of them trust the
# localhost fixture ca and call the same server, so a row compares the clients.
#
#   bash bench/grpc/build.sh     # the go and rust programs, once
#   bash bench/grpc/run.sh       # from the repo root
#
# within a round every client runs once, and the first one rotates from round to
# round, for the reason bench/http_sweep.sh gives. the table has the median calls
# per second and the median p99 of all rounds.
#
# settings, all from the environment:
#   PITH         pith compiler (default: ./target/release/pith)
#   ARMS         clients to run (default: "pith go rust"). llvm is the pith client
#                built with PITH_BACKEND=llvm
#   TRIALS       rounds (default: 5)
#   CALLS        calls per run (default: 20000)
#   WARMUP       unmeasured calls before each run (default: 2000)
#   WORKERS      PITH_GREEN_WORKERS, GOMAXPROCS and TOKIO_WORKER_THREADS (default: 16)
#   CLIENT_CPUS  taskset cpu list for the clients (default: 0-7,16-23)
#   SERVER_CPUS  taskset cpu list for the server (default: 8-15,24-31)
set -euo pipefail

cd "$(dirname "$0")/../.."
dir=bench/grpc
pith=${PITH:-./target/release/pith}
arms=(${ARMS:-pith go rust})
trials=${TRIALS:-5}
calls=${CALLS:-20000}
warmup=${WARMUP:-2000}
workers=${WORKERS:-16}
client_cpus=${CLIENT_CPUS:-0-7,16-23}
server_cpus=${SERVER_CPUS:-8-15,24-31}
ca=tests/live/fixtures/localhost-ca.crt
addr=127.0.0.1:50051

work=$(mktemp -d)
server_pid=
trap 'kill $server_pid 2> /dev/null || true; rm -rf "$work"' EXIT

for arm in "${arms[@]}"; do
    case $arm in
    pith) PITH_BACKEND=cranelift "$pith" build $dir/pith/client.pith -o "$work/pith" > /dev/null ;;
    llvm) PITH_BACKEND=llvm "$pith" build $dir/pith/client.pith -o "$work/llvm" > /dev/null ;;
    esac
done

taskset -c "$server_cpus" "$dir/bin/server" -addr "$addr" -cert tests/live/fixtures/localhost.crt \
    -key tests/live/fixtures/localhost.key > "$work/server.log" 2>&1 &
server_pid=$!
sleep 1

# run one client once: prints calls per second and the p99 in microseconds
run_client() {
    local arm=$1 size=$2 conc=$3 out
    local flags=(-ca "$ca" -size "$size" -calls "$calls" -warmup "$warmup" -concurrency "$conc")
    out=$(case $arm in
    go) GOMAXPROCS=$workers taskset -c "$client_cpus" "$dir/bin/goclient" -addr "$addr" "${flags[@]}" ;;
    rust) TOKIO_WORKER_THREADS=$workers taskset -c "$client_cpus" "$dir/rust/target/release/rustclient" -addr "https://$addr" "${flags[@]}" ;;
    *) PITH_GRPC_SIZE=$size PITH_GRPC_CALLS=$calls PITH_GRPC_WARMUP=$warmup PITH_GRPC_CONC=$conc PITH_GRPC_CA=$ca \
        PITH_GREEN_WORKERS=$workers taskset -c "$client_cpus" "$work/$arm" ;;
    esac)
    echo "  $out" >&2
    # a client prints ... p99=<n>us or <n>ms   <calls> calls/sec
    echo "$out" | awk '{
        for (i = 1; i <= NF; i++) if ($i ~ /^p99=/) { p = substr($i, 5); us = p + 0; if (p ~ /ms$/) us *= 1000 }
        printf "%.0f %.0f\n", $(NF - 1), us
    }'
}

# the median of one column of a file
median() { cut -d' ' -f"$2" "$1" | sort -g | awk '{ v[NR] = $1 } END { print v[int((NR + 1) / 2)] }'; }

echo "| payload | concurrency | $(printf '%s calls/s | %s p99 us | ' $(for arm in "${arms[@]}"; do echo "$arm $arm"; done))"
echo "|---|---:|$(printf -- '---:|---:|%.0s' "${arms[@]}")"
for row in "16 1" "1024 1" "16 8" "1024 8"; do
    read -r size conc <<< "$row"
    rm -f "$work"/*.rates
    for ((trial = 0; trial < trials; trial++)); do
        for i in "${!arms[@]}"; do
            arm=${arms[$(((i + trial) % ${#arms[@]}))]}
            run_client "$arm" "$size" "$conc" >> "$work/$arm.rates"
        done
    done
    printf '| %s B | %s |' "$size" "$conc"
    for arm in "${arms[@]}"; do printf ' %s | %s |' "$(median "$work/$arm.rates" 1)" "$(median "$work/$arm.rates" 2)"; done
    echo
done
