#!/usr/bin/env bash
# Run everyday stdlib runtime benchmarks (bench/app_std.pith) plus developer
# edit-compile-check loop timings, and compare medians against
# bench/everyday_baseline.tsv to catch regressions.
#
# Usage:
#   bench/check_everyday.sh            # compare against baseline (fail on regression)
#   bench/check_everyday.sh --update   # overwrite bench/everyday_baseline.tsv
#
# Environment:
#   PITH        compiler binary (default: ./target/release/pith)
#   TRIALS      rounds per metric; median is reported (default: 3)
#   CPUS        optional taskset CPU list (default: 0-7,16-23 if taskset works)
#   MAX_RATIO   fail when current > baseline * MAX_RATIO AND current - baseline > FLOOR_MS (default: 1.35)
#   FLOOR_MS    minimum absolute regression in ms to trigger failure (default: 4)
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

pith=${PITH:-./target/release/pith}
trials=${TRIALS:-3}
max_ratio=${MAX_RATIO:-1.35}
floor_ms=${FLOOR_MS:-4}
baseline_file="bench/everyday_baseline.tsv"
update=0

if [ "${1:-}" = "--update" ]; then
    update=1
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

run_pinned() {
    if [ -n "${CPUS:-}" ] && command -v taskset >/dev/null 2>&1; then
        taskset -c "$CPUS" "$@"
    else
        "$@"
    fi
}

now_ms() {
    local ns
    ns=$(date +%s%N)
    echo $((ns / 1000000))
}

median_int() {
    tr ' ' '\n' | awk 'NF' | sort -n | awk '{ v[NR] = $1 } END {
        if (NR == 0) { print 0; exit }
        if (NR % 2) print v[(NR + 1) / 2]
        else print int((v[NR / 2] + v[NR / 2 + 1]) / 2)
    }'
}

declare -A samples
metrics=(
    uuid_v4
    uuid_v7
    uuid_parse
    hex_decode
    log_json_file
    web_route_100
    csv_parse_50r
    template_render
    build_small_ms
    check_app_std_ms
    build_app_std_ms
)

for m in "${metrics[@]}"; do
    samples[$m]=""
done

# 1. Measure developer edit-compile-check loop
for ((t = 1; t <= trials; t++)); do
    t0=$(now_ms)
    run_pinned "$pith" build bench/tight_loop.pith -o "$work/tight_loop" >/dev/null 2>&1
    t1=$(now_ms)
    samples[build_small_ms]="${samples[build_small_ms]} $((t1 - t0))"

    t0=$(now_ms)
    run_pinned "$pith" check bench/app_std.pith >/dev/null 2>&1
    t1=$(now_ms)
    samples[check_app_std_ms]="${samples[check_app_std_ms]} $((t1 - t0))"

    t0=$(now_ms)
    run_pinned "$pith" build bench/app_std.pith -o "$work/app_std" >/dev/null 2>&1
    t1=$(now_ms)
    samples[build_app_std_ms]="${samples[build_app_std_ms]} $((t1 - t0))"
done

# 2. Measure everyday stdlib runtime using the compiled bench/app_std binary
# Warmup once unmeasured so filesystem / caches settle
run_pinned "$work/app_std" >/dev/null 2>&1

for ((t = 1; t <= trials; t++)); do
    out=$(run_pinned "$work/app_std" 2>/dev/null)
    while read -r name _n ms _unit _rest; do
        [ -z "$name" ] && continue
        samples[$name]="${samples[$name]} $ms"
    done <<< "$out"
done

declare -A medians
for m in "${metrics[@]}"; do
    medians[$m]=$(echo "${samples[$m]}" | median_int)
done

if [ "$update" -eq 1 ]; then
    {
        printf "metric\tbaseline_ms\n"
        for m in "${metrics[@]}"; do
            printf "%s\t%s\n" "$m" "${medians[$m]}"
        done
    } > "$baseline_file"
    echo "Updated $baseline_file (TRIALS=$trials):"
    cat "$baseline_file"
    exit 0
fi

declare -A baseline
if [ -f "$baseline_file" ]; then
    while IFS=$'\t' read -r key val; do
        [ "$key" = "metric" ] && continue
        [ -z "$key" ] && continue
        baseline[$key]=$val
    done < "$baseline_file"
fi

printf "%-18s %10s %10s %9s  %s\n" "metric" "baseline" "current" "ratio" "status"
printf "%-18s %10s %10s %9s  %s\n" "------" "--------" "-------" "-----" "------"

failed=0
for m in "${metrics[@]}"; do
    cur=${medians[$m]}
    base=${baseline[$m]:-}
    if [ -z "$base" ] || [ "$base" -le 0 ]; then
        printf "%-18s %10s %7d ms %9s  %s\n" "$m" "-" "$cur" "-" "no baseline"
        continue
    fi
    ratio=$(awk -v c="$cur" -v b="$base" 'BEGIN { printf "%.2fx", c / b }')
    regressed=$(awk -v c="$cur" -v b="$base" -v r="$max_ratio" -v f="$floor_ms" 'BEGIN {
        if (c > b * r && (c - b) > f) print 1; else print 0
    }')
    if [ "$regressed" -eq 1 ]; then
        status="REGRESSION (> ${max_ratio}x and +${floor_ms}ms)"
        failed=1
    else
        status="ok"
    fi
    printf "%-18s %7d ms %7d ms %9s  %s\n" "$m" "$base" "$cur" "$ratio" "$status"
done

if [ "$failed" -ne 0 ]; then
    echo "FAIL: one or more everyday stdlib/dev-loop metrics regressed beyond ${max_ratio}x (+${floor_ms}ms)" >&2
    exit 1
fi
