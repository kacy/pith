#!/usr/bin/env bash
#
# the test suites, on the llvm backend.
#
# these are the suites the default backend runs, with PITH_BACKEND=llvm: the
# regression corpus with the default workers and with one, the abort goldens, the
# green-thread tests and the leak check. after them come random loops, built with
# both backends and compared. it needs clang, opt and llc.

set -euo pipefail

# cases this backend is known to fail. any other failure fails the check, and so
# does a listed case that passes: take it off the list.
known=(
  # it writes no symbol table, so a stack trace has no frames to name
  backtrace_closure
  backtrace_green_task
  backtrace_http_handler_stderr
  backtrace_oob
  backtrace_osthread_task
  backtrace_overflow
  backtrace_stack_overflow_in_main
  backtrace_stack_overflow_in_task
  test_backtrace_isolated
  test_http_handler_backtrace
)

for tool in clang opt llc; do
  command -v "$tool" >/dev/null || { echo "llvm-check needs $tool"; exit 1; }
done

work=$(mktemp -d "${TMPDIR:-/tmp}/pith-llvm-check-XXXXXX")
trap 'rm -rf "$work"' EXIT
export PITH_BACKEND=llvm PITH_CORPUS_BIN_DIR="$work/bins"

# run one suite. it may fail, as long as it says which cases did.
suite() {
  local log="$work/$1.log"
  echo "--- $1 (llvm) ---"
  if ! "${@:2}" >"$log" 2>&1 && ! grep -q '^FAIL ' "$log"; then
    tail -n 40 "$log"
    echo "the $1 suite stopped without naming a case"
    exit 1
  fi
  grep -E '^built|passed|leak' "$log" | tail -n 1 || true
}

suite build make --no-print-directory build-corpus-bins-only
suite corpus make --no-print-directory verify-green-corpus-only
suite aborts bash tooling/abort_goldens.sh
suite green make --no-print-directory green-tests
suite leaks make --no-print-directory leak-check-only

# whether the default backend gets this corpus case wrong as well, which makes
# it a problem with the machine
fails_anyway() {
  [ -f "tests/cases/$1.pith" ] || return 1
  local out
  out=$(PITH_BACKEND=cranelift timeout 60 ./target/release/pith run "tests/cases/$1.pith" 2>/dev/null) || true
  [ "$out" != "$(cat "tests/expected/$1.txt")" ]
}

bad=0
failed=$(cat "$work"/*.log | sed -n 's/^FAIL \([^ ]*\).*/\1/p' | sort -u)
for name in $failed; do
  if [[ " ${known[*]} " == *" $name "* ]]; then
    continue
  elif fails_anyway "$name"; then
    echo "skip $name: the default backend fails it here too"
  else
    echo "FAIL $name"
    grep -h -A 25 "^FAIL $name\b" "$work"/*.log | head -n 30
    bad=1
  fi
done
for name in "${known[@]}"; do
  if ! grep -qx "$name" <<<"$failed"; then
    echo "FAIL $name passes now: remove it from the list in tooling/llvm_check.sh"
    bad=1
  fi
done

echo "--- random loops, both backends ---"
./target/release/pith build tools/fuzz-loops/fuzz_loops.pith >/dev/null
./tools/fuzz-loops/fuzz_loops --count 60 || bad=1

[ "$bad" = 0 ] && echo "the llvm backend agrees with what the suites expect"
exit "$bad"
