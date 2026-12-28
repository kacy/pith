#!/usr/bin/env bash
#
# the rust and the pith version of the llvm backend have to write the same
# modules, byte for byte. this compares them over the regression corpus, the
# examples, the benchmarks, the tests of the standard library and the compiler,
# without running llvm. it runs the unit tests of the pith version first.
#
# usage: llvm_versions_check.sh [file.pith...]
#
# SHARDS sets the number of modules (default: by size), KEEP a directory to keep
# the output of failing programs in.

set -euo pipefail

driver=backend/llvm/pith/llvm_driver
work=$(mktemp -d "${TMPDIR:-/tmp}/pith-llvm-versions-XXXXXX")
trap 'rm -rf "$work"' EXIT

cargo build --release --locked --quiet -p pith-backend-llvm --example emit
# the options under test are for the programs, not for the driver itself
env -u PITH_SANITIZE -u PITH_QUARANTINE -u PITH_GREEN_PREEMPT PITH_BACKEND=cranelift \
  ./target/release/pith build "$driver.pith" -o "$driver" >/dev/null
rm -f "$driver.o"

compare() {
  local dir="$work/$BASHPID" name=$1
  mkdir -p "$dir"
  # a program the compiler rejects is not one for this check, and a file without
  # a `main` only has its tests
  local mode=
  grep -q '^fn main(' "$name" || mode=--tests
  if ! ./compiler/ir_driver --combined $mode "$name" >"$dir/ir" 2>/dev/null; then
    rm -rf "$dir"
    return 0
  fi
  if ! ./target/release/examples/emit "$dir/ir" "$dir" "${SHARDS:-0}" >"$dir/log" 2>&1; then
    echo "SKIP $name: $(tail -n 1 "$dir/log")"
  elif ! timeout 120 "$driver" emit "$dir" >"$dir/log" 2>&1; then
    echo "FAIL $name: $(tail -n 1 "$dir/log")"
  else
    local text
    for text in "$dir"/rust/*; do
      if ! cmp -s "$text" "$dir/${text##*/}"; then
        echo "FAIL $name: ${text##*/}: $(diff "$text" "$dir/${text##*/}" | head -n 3 | cut -c 1-200)"
        [ -z "${KEEP:-}" ] || { mkdir -p "$KEEP"; mv "$dir" "$KEEP/$(basename "$name" .pith)"; }
        rm -rf "$dir"
        return 0
      fi
    done
    echo "same $name"
  fi
  rm -rf "$dir"
}
export -f compare
export work driver

if [ $# = 0 ]; then
  # the tests of the lowering read what the runtime says from a handoff
  printf 'func main 0 int\niconst 1 0\nret 1\nendfunc\n' >"$work/ir"
  ./target/release/examples/emit "$work/ir" "$work" 1
  for module in $(grep -l '^test "' backend/ir/*.pith backend/llvm/pith/*.pith); do
    env -u PITH_SANITIZE -u PITH_QUARANTINE -u PITH_GREEN_PREEMPT PITH_BACKEND=cranelift LLVM_HANDOFF="$work" \
      ./target/release/pith test "$module" >"$work/tests" 2>&1 || { cat "$work/tests"; exit 1; }
  done
  set -- tests/cases/*.pith tests/aborts/*.pith tests/green/*.pith tests/leaks/*.pith examples/*.pith bench/*.pith \
    $(find std -name '*.pith') compiler/pith_main.pith compiler/ir_driver.pith "$driver.pith"
fi
printf '%s\n' "$@" | xargs -P "${PITH_JOBS:-$(nproc)}" -I{} bash -c 'compare "$1"' _ {} >"$work.log"
grep -v '^same ' "$work.log" || true
same=$(grep -c '^same ' "$work.log" || true)
bad=$(grep -c '^FAIL ' "$work.log" || true)
rm -f "$work.log"
echo "llvm versions: $same same, $bad different"
[ "$bad" = 0 ]
