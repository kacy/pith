#!/usr/bin/env bash
#
# the test suites, on the llvm backend.
#
# these are the suites the default backend runs, with PITH_BACKEND=llvm: the
# regression corpus with the default workers and with one, the abort goldens, the
# green-thread tests and the leak check. after them come programs in several llvm
# modules, and random loops, built with both backends and compared. it needs clang,
# opt and llc.
#
# before llvm 21, a stack trace leaves out the callers of inlined functions, so the
# cases that print one may fail with an older llvm.

set -euo pipefail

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
if [ -r /proc/self/status ]; then
  suite leaks make --no-print-directory leak-check-only
else
  echo "skip the leak check: it reads /proc"
fi

# whether the default backend gets this case wrong as well. then the fault isn't in
# the llvm backend, but on arm no other job would report it
fails_anyway() {
  if [ ! -f "tests/cases/$1.pith" ]; then
    [ -f "$work/aborts-default" ] ||
      PITH_BACKEND=cranelift bash tooling/abort_goldens.sh >"$work/aborts-default" 2>&1 || true
    grep -q "^FAIL $1\b" "$work/aborts-default"
    return
  fi
  local out
  out=$(PITH_BACKEND=cranelift timeout 60 ./target/release/pith run "tests/cases/$1.pith" 2>/dev/null) || true
  [ "$out" != "$(cat "tests/expected/$1.txt")" ]
}

clang_version=$(clang --version | sed -n 's/.*clang version \([0-9]*\).*/\1/p')

bad=0
failed=$(cat "$work"/*.log | sed -n 's/^FAIL \([^ ]*\).*/\1/p' | sort -u)
for name in $failed; do
  also=
  if fails_anyway "$name"; then
    also=", and the default backend fails it too"
  elif [ "${clang_version:-99}" -lt 21 ] && [[ $name == *backtrace* ]]; then
    echo "skip $name: llvm $clang_version leaves inlined callers out of traces"
    continue
  fi
  echo "FAIL $name$also"
  grep -h -A 25 "^FAIL $name\b" "$work"/*.log | head -n 30
  bad=1
done

echo "--- calls to and from a C library, both backends ---"
bash tooling/c_library_check.sh cranelift llvm || bad=1

echo "--- programs in four llvm modules, beside the pith library ---"
# a function that several modules use has a symbol that the linker sees, and none of these may
# be a symbol of the library as well
for name in library_modules_imported own_modules_named_like_builtins table_without_map test_library_state; do
  out=$(PITH_LLVM_SHARDS=4 timeout 60 ./target/release/pith run "tests/cases/$name.pith" 2>&1) || true
  [ "$out" = "$(cat "tests/expected/$name.txt")" ] && continue
  echo "FAIL $name in four llvm modules"
  echo "$out" | head -n 10
  bad=1
done

echo "--- random loops, both backends ---"
./target/release/pith build tools/fuzz-loops/fuzz_loops.pith >/dev/null
./tools/fuzz-loops/fuzz_loops --count 60 || bad=1

[ "$bad" = 0 ] && echo "the llvm backend agrees with what the suites expect"
exit "$bad"
