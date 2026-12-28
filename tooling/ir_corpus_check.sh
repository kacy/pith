#!/usr/bin/env bash
# Parallel runner for pure-CPU IR corpus checks (`validate-ir-contract-only` and
# `count-marks-check-only`). Each source file is processed in its own temporary
# directory so concurrent workers never collide on intermediate `.ir` or `.o`
# files while producing identical diagnostics and exit behavior to the serial
# loop.
set -euo pipefail

mode="${1:-}"
if [ "$mode" != "validate" ] && [ "$mode" != "count-marks" ]; then
  echo "usage: $0 <validate|count-marks>" >&2
  exit 2
fi

jobs="${PITH_JOBS:-$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4)}"
case "$jobs" in
  ''|*[!0-9]*|0) jobs=4 ;;
esac

if [ ! -x compiler/ir_driver ]; then
  make --no-print-directory self-host-ir-driver
fi

tmpdir="$(mktemp -d "${TMPDIR:-/tmp}/pith-ir-check-XXXXXX")"
trap 'rm -rf "$tmpdir"' EXIT

if [ "$mode" = "count-marks" ]; then
  echo "--- count marks (${jobs} workers) ---"
  PITH_CHECK_COUNTS=1 ./compiler/ir_driver --combined tests/count_marks/marks.pith \
    | awk '$1=="func"{f=$0; next} $1=="mark"{if(f!=""){print f; f=""} print}' > "$tmpdir/marks.out"
  diff -u tests/count_marks/marks.expected "$tmpdir/marks.out" || {
    echo "marks differ from tests/count_marks/marks.expected"
    exit 1
  }

  # the checker has a rust and a pith version, and both have to print the same.
  # the settings under test are for the programs, not for the checker itself
  checker=backend/shared/pith/count_checker
  clean=(env -u PITH_CHECK_COUNTS -u PITH_SANITIZE -u PITH_QUARANTINE -u PITH_GREEN_PREEMPT PITH_BACKEND=cranelift)
  cargo build --release --locked --quiet -p pith-backend-shared --example count_check
  "${clean[@]}" ./target/release/pith build "$checker.pith" -o "$checker" > /dev/null
  rm -f "$checker.o"

  # no program of the corpus has a finding, so a small ir has one of each kind.
  # this also writes the facts that the unit tests read
  mkdir -p "$tmpdir/findings"
  ./target/release/examples/count_check tests/count_marks/findings.ir "$tmpdir/findings" details > "$tmpdir/rust.out"
  "$checker" "$tmpdir/findings" details > "$tmpdir/pith.out"
  for version in rust pith; do
    diff -u tests/count_marks/findings.expected "$tmpdir/$version.out" || {
      echo "the $version count checker differs from tests/count_marks/findings.expected"
      exit 1
    }
  done
  for module in $(grep -l '^test "' backend/shared/pith/*.pith); do
    "${clean[@]}" COUNT_CHECK_HANDOFF="$tmpdir/findings" ./target/release/pith test "$module" > "$tmpdir/tests.out" 2>&1 || {
      cat "$tmpdir/tests.out"
      exit 1
    }
  done
else
  echo "--- IR contract (ir_driver --combined --validate) over the corpus (${jobs} workers) ---"
fi

# every folder with programs that build and that need no other checkout
files=()
while IFS= read -r f; do
  files+=("$f")
done < <(grep -rl --include='*.pith' '^fn main' \
  tests/cases tests/leaks tests/aborts tests/green tests/live examples bench compiler backend tools | LC_ALL=C sort)

n="${#files[@]}"
status_dir="$tmpdir/status"
mkdir -p "$status_dir"

run_one() {
  local idx="$1"
  local f="$2"
  local work="$tmpdir/work-$idx"
  mkdir -p "$work"

  if [ "$mode" = "validate" ]; then
    if ./compiler/ir_driver --combined --validate "$f" > /dev/null 2> "$work/validate.err"; then
      :
    else
      printf 'VALIDATE FAIL %s: %s\n' "$f" "$(head -1 "$work/validate.err" | cut -c1-160)" > "$status_dir/$idx.fail"
    fi
  else
    ./compiler/ir_driver --combined "$f" > "$work/plain.ir" 2>&1 || true
    PITH_CHECK_COUNTS=1 ./compiler/ir_driver --combined "$f" > "$work/withmarks.ir" 2>&1 || true
    grep -v '^mark ' "$work/withmarks.ir" > "$work/marked.ir" || true
    if ! cmp -s "$work/plain.ir" "$work/marked.ir"; then
      printf 'MARKS CHANGE THE IR: %s\n' "$f" > "$status_dir/$idx.diff"
    fi
    if ! ./target/release/examples/count_check "$work/withmarks.ir" "$work" details > "$work/rust.out" 2>&1 \
      || ! timeout 120 "$checker" "$work" details > "$work/pith.out" 2>&1 \
      || ! cmp -s "$work/rust.out" "$work/pith.out"; then
      {
        printf 'COUNT CHECKERS DIFFER (< rust, > pith): %s\n' "$f"
        diff "$work/rust.out" "$work/pith.out" | head -n 10 | cut -c 1-200 || true
      } > "$status_dir/$idx.versions"
    fi
    # a function that can't be settled can hide a mistake, so it is a finding here
    if grep -E '^  (unbalanced|borrow|undecided fn|join): ' "$work/rust.out" > "$work/counts.out"; then
      {
        printf 'COUNT CHECK: %s\n' "$f"
        cat "$work/counts.out"
      } > "$status_dir/$idx.unbalanced"
    fi
  fi

  rm -rf "$work"
}

active=0
for idx in "${!files[@]}"; do
  run_one "$idx" "${files[$idx]}" &
  active=$((active + 1))
  if [ "$active" -ge "$jobs" ]; then
    wait -n || true
    active=$((active - 1))
  fi
done
wait || true

if [ "$mode" = "validate" ]; then
  bad=0
  for idx in "${!files[@]}"; do
    if [ -f "$status_dir/$idx.fail" ]; then
      cat "$status_dir/$idx.fail"
      bad=$((bad + 1))
    fi
  done
  echo "validated ${n} programs, ${bad} failed"
  [ "$bad" -eq 0 ]
else
  bad=0
  versions=0
  unbalanced=0
  for idx in "${!files[@]}"; do
    if [ -f "$status_dir/$idx.diff" ]; then
      cat "$status_dir/$idx.diff"
      bad=$((bad + 1))
    fi
    if [ -f "$status_dir/$idx.versions" ]; then
      cat "$status_dir/$idx.versions"
      versions=$((versions + 1))
    fi
    if [ -f "$status_dir/$idx.unbalanced" ]; then
      cat "$status_dir/$idx.unbalanced"
      unbalanced=$((unbalanced + 1))
    fi
  done
  echo "compared ${n} programs with and without marks, ${bad} differ"
  echo "count-checked ${n} programs, ${unbalanced} with findings, ${versions} where the rust and pith versions differ"
  [ "$bad" -eq 0 ] && [ "$unbalanced" -eq 0 ] && [ "$versions" -eq 0 ]
fi
