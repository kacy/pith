#!/usr/bin/env bash
#
# the leak growth gate. every case under tests/leaks/ runs one churn pattern
# `PITH_LEAK_ROUNDS` times and prints its peak resident set in kilobytes. a case
# that starts programs prints its resident set at the end instead, and
# `leakprobe.pith` says why. this runs each case twice, once at a low round count
# and once at a multiple of it, and fails when the number grew between the two.
#
# growth rather than an absolute number because a program that leaks k bytes
# per round moves its peak by k times the extra rounds, which is a signal that
# scales with the round count and does not care what the program's working set
# happens to be. an absolute ceiling would drift with every unrelated allocator
# or runtime change and would need retuning to stay useful.
#
# valgrind's leak check is deliberately not what this uses: the runtime keeps a
# struct freelist, a coroutine stack pool, arenas and thread pools alive for the
# life of the process, so "still reachable" bytes swamp anything real.
set -euo pipefail

low_rounds="${PITH_LEAK_ROUNDS_LOW:-200000}"
high_rounds="${PITH_LEAK_ROUNDS_HIGH:-800000}"
# the leaks this gate was built from ran 20 to 90 bytes per round, so 600k
# extra rounds move the peak by 12 mb at the very quietest. measured run to run
# noise on the flat cases is under 200 kb. 2 mb sits an order of magnitude above
# the noise and well below the smallest real signal.
# a case that is too slow for so many rounds has a lower limit of its own, in a line
# like `# leak-limit-kb: 512`.
limit_kb="${PITH_LEAK_GROWTH_LIMIT_KB:-2048}"

# each leak_*.pith is a case. the settings of its runs are in lines like
# `# leak-check: SHAPE=1, SHAPE=2 PITH_GREEN=0`, where `default` stands for a run without any.
# a file without such a line has one run, without settings. a reproducer that is expected to
# fail belongs in tests/pending/, which nothing globs.
pith="./target/release/pith"
cases=()
for file in tests/leaks/leak_*.pith; do
  runs="$(sed -n 's/^# leak-check: //p' "$file")"
  if [ -z "$runs" ] && grep -q '"SHAPE"' "$file"; then
    echo "$file reads SHAPE, but has no '# leak-check:' line that lists its shapes"
    exit 1
  fi
  while read -r settings; do
    cases+=("${file%.pith} ${settings#default}")
  done < <(tr ',' '\n' <<<"${runs:-default}")
done

echo "--- leak growth (${low_rounds} vs ${high_rounds} rounds, limit ${limit_kb}kb) ---"

# a case prints one number and nothing else. no output, or a zero because
# /proc/self/status could not be read, would make the comparison below
# trivially pass, so neither counts as a measurement.
is_peak() {
  case "$1" in
    "" | 0 | *[!0-9]*) return 1 ;;
  esac
}

# one measurement: peak at the high round count minus peak at the low one.
# prints the growth in kilobytes, or nothing at all if the case did not run.
# arguments past the executable are KEY=VALUE pairs for its environment.
measure() {
  local exe="$1" low high
  shift
  low="$(env "$@" PITH_LEAK_ROUNDS="$low_rounds" "$exe" 2>/dev/null)" || return 1
  high="$(env "$@" PITH_LEAK_ROUNDS="$high_rounds" "$exe" 2>/dev/null)" || return 1
  is_peak "$low" && is_peak "$high" || return 1
  echo $((high - low))
}

# Build each unique leak case once in parallel before measuring RSS
# sequentially. Many entries share one `.pith` source with different `SHAPE=`
# or `PITH_GREEN=` env flags, so deduplicating avoids ~85 redundant compiles,
# while keeping measurements strictly serial so concurrent processes cannot
# perturb peak RSS.
jobs="${PITH_JOBS:-$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4)}"
case "$jobs" in
  ''|*[!0-9]*|0) jobs=4 ;;
esac

"$pith" run examples/hello.pith > /dev/null 2>&1

declare -A seen_base=()
unique_bases=()
for entry in "${cases[@]}"; do
  read -r base _ <<<"$entry"
  if [ -z "${seen_base[$base]:-}" ]; then
    seen_base["$base"]=1
    unique_bases+=("$base")
  fi
done

build_status_dir="$(mktemp -d "${TMPDIR:-/tmp}/pith-leak-build-XXXXXX")"
trap 'rm -rf "$build_status_dir"' EXIT

build_one() {
  local idx="$1"
  local base="$2"
  if ! "$pith" build "$base.pith" > /dev/null 2>&1; then
    printf '%s\n' "$base" > "$build_status_dir/$idx.fail"
  fi
}

active=0
for idx in "${!unique_bases[@]}"; do
  build_one "$idx" "${unique_bases[$idx]}" &
  active=$((active + 1))
  if [ "$active" -ge "$jobs" ]; then
    wait -n || true
    active=$((active - 1))
  fi
done
wait || true

declare -A build_failed=()
for idx in "${!unique_bases[@]}"; do
  if [ -f "$build_status_dir/$idx.fail" ]; then
    build_failed["${unique_bases[$idx]}"]=1
  fi
done

failed=0
for entry in "${cases[@]}"; do
  # split "path KEY=VALUE..." into the case path and its extra environment
  read -r base extra_env <<<"$entry"
  if [ -n "${build_failed[$base]:-}" ]; then
    echo "FAIL $base (build)"
    failed=1
    continue
  fi

  limit="$(sed -n 's/^# leak-limit-kb: //p' "$base.pith")"
  limit="${limit:-$limit_kb}"

  # a passing case is measured once. a failing one is measured up to four more
  # times before it is called a failure. on a busy machine the peak of some cases
  # is one of two values 3 mb apart, whatever the rounds, so one retry can fail
  # as well. a leak is over the limit each time.
  growth=""
  for _ in 1 2 3 4 5; do
    # $extra_env is deliberately unquoted: zero or more KEY=VALUE words.
    if ! growth="$(measure "./$base" $extra_env)"; then
      growth=""
      break
    fi
    if [ "$growth" -le "$limit" ]; then
      break
    fi
  done

  if [ -z "$growth" ]; then
    echo "FAIL $base (did not run to completion)"
    failed=1
  elif [ "$growth" -le "$limit" ]; then
    echo "ok   $base (grew ${growth}kb)"
  else
    echo "FAIL $base (grew ${growth}kb, limit ${limit}kb)"
    failed=1
  fi
done

if [ "$failed" -ne 0 ]; then
  echo "leak growth gate failed"
  exit 1
fi
echo "all leak cases flat across ${low_rounds} and ${high_rounds} rounds"
