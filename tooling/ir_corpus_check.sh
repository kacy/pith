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
  # without the functions of std.runtime, which the program has for its map
  PITH_CHECK_COUNTS=1 ./compiler/ir_driver --combined tests/count_marks/marks.pith \
    | awk '$1=="func"{own=$2 ~ /^(main|__)/; f=own ? $0 : ""; next} $1=="mark" && (own || $3 ~ /^__g_/){if(f!=""){print f; f=""} print}' > "$tmpdir/marks.out"
  diff -u tests/count_marks/marks.expected "$tmpdir/marks.out" || {
    echo "marks differ from tests/count_marks/marks.expected"
    exit 1
  }

  # the settings under test are for the programs, not for the checker itself
  checker=backend/shared/pith/count_checker
  env -u PITH_CHECK_COUNTS -u PITH_RESULT_REG -u PITH_SANITIZE -u PITH_QUARANTINE -u PITH_GREEN_PREEMPT \
    PITH_BACKEND=cranelift ./target/release/pith build "$checker.pith" -o "$checker" > /dev/null
  facts="$tmpdir/facts"
  mkdir -p "$facts"
  ./target/release/pith runtime-facts "$facts"

  # check an ir, which goes to the checker with the facts in a directory of its own
  check_counts() {
    mkdir -p "$2"
    cp "$1" "$2/program.ir"
    cp "$facts/facts.txt" "$2/"
    timeout 120 "$checker" "$2" details
  }

  # no program of the corpus has a finding, so a small ir has one of each kind
  check_counts tests/count_marks/findings.ir "$tmpdir/findings" > "$tmpdir/findings.out"
  diff -u tests/count_marks/findings.expected "$tmpdir/findings.out" || {
    echo "the count checker differs from tests/count_marks/findings.expected"
    exit 1
  }
else
  echo "--- IR contract (ir_driver --combined --validate) over the corpus (${jobs} workers) ---"
fi

# every folder with programs that build and that need no other checkout
files=()
while IFS= read -r f; do
  # the golden of a program that a build refuses has the error in it
  golden="${f%/*}/expected/$(basename "$f" .pith).txt"
  if ! grep -qs ': error\[E' "$golden"; then
    files+=("$f")
  fi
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
    # a function that can't be settled can hide a mistake, so it is a finding here. so is one
    # without marks, which the checker leaves out, unless it is a helper that takes a value
    # apart, and so is a checker that stops early
    if ! check_counts "$work/withmarks.ir" "$work/check" > "$work/report.out" 2>&1; then
      {
        printf 'COUNT CHECKER STOPPED: %s\n' "$f"
        tail -n 5 "$work/report.out" | cut -c 1-200
      } > "$status_dir/$idx.unbalanced"
    elif {
      grep -E '^  (unbalanced|borrow|undecided fn|join): ' "$work/report.out" || true
      awk '$1=="func"{name=$2; marked=0} $1=="mark"{marked=1}
        $1=="endfunc" && !marked && name !~ /(^|\$)__(cc|dtor|opt|tuple|result|kinded_release|enum_eq)_/{print "  without marks: " name}' "$work/withmarks.ir"
    } > "$work/counts.out" && [ -s "$work/counts.out" ]; then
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
  unbalanced=0
  for idx in "${!files[@]}"; do
    if [ -f "$status_dir/$idx.diff" ]; then
      cat "$status_dir/$idx.diff"
      bad=$((bad + 1))
    fi
    if [ -f "$status_dir/$idx.unbalanced" ]; then
      cat "$status_dir/$idx.unbalanced"
      unbalanced=$((unbalanced + 1))
    fi
  done
  echo "compared ${n} programs with and without marks, ${bad} differ"
  echo "count-checked ${n} programs, ${unbalanced} with findings"
  [ "$bad" -eq 0 ] && [ "$unbalanced" -eq 0 ]
fi
