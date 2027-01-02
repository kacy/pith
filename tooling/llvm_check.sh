#!/usr/bin/env bash
#
# the test suites, on the llvm backend.
#
# these are the suites the default backend runs, with PITH_BACKEND=llvm: the
# regression corpus with the default workers and with one, the abort goldens, the
# green-thread tests and the leak check. after them come programs in several llvm
# modules, the object cache, and random loops, built with both backends and compared. it
# needs clang, opt and llc.
#
# before llvm 21, a stack trace leaves out the callers of inlined functions, so the
# cases that print one may fail with an older llvm.

set -euo pipefail

for tool in clang opt llc; do
  command -v "$tool" >/dev/null || { echo "llvm-check needs $tool"; exit 1; }
done

work=$(mktemp -d "${TMPDIR:-/tmp}/pith-llvm-check-XXXXXX")
trap 'rm -rf "$work"' EXIT
export PITH_BACKEND=llvm PITH_CORPUS_BIN_DIR="$work/bins" PITH_OBJECT_CACHE="$work/objects"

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
# be a symbol of the library as well. the first program makes the library again, without the
# setting for its own modules
rm -f target/release/pith_library.llvm.o
for name in test_sets own_modules_named_like_builtins test_library_state; do
  out=$(PITH_LLVM_SHARDS=4 timeout 60 ./target/release/pith run "tests/cases/$name.pith" 2>&1) || true
  [ "$out" = "$(cat "tests/expected/$name.txt")" ] && continue
  echo "FAIL $name in four llvm modules"
  echo "$out" | head -n 10
  bad=1
done
# these import modules of the library, which only std can
for name in library_test table_test; do
  out=$(PITH_LLVM_SHARDS=4 timeout 60 ./target/release/pith test "std/runtime/$name.pith" 2>&1) && continue
  echo "FAIL $name in four llvm modules"
  echo "$out" | head -n 10
  bad=1
done

# whether a build makes the library again when it has another llvm than the build before it. the
# other one here runs the same tools, from a directory of its own.
library_of_two_llvms() {
  local library=target/release/pith_library.llvm.o tool first
  mkdir "$work/other"
  for tool in clang opt llc; do
    printf '#!/bin/sh\nexec "%s" "$@"\n' "$(command -v "$tool")" >"$work/other/$tool"
    chmod +x "$work/other/$tool"
  done
  ./target/release/pith build tests/cases/test_sets.pith -o "$work/sets" || return 1
  first=$(cat "$library.llvm")
  PATH="$work/other:$PATH" ./target/release/pith build tests/cases/test_sets.pith -o "$work/sets" || return 1
  grep -q "/other/clang " "$library.llvm" || { echo "the library is still the one of $first"; return 1; }
  # nothing changed for the next build
  touch "$work/before"
  PATH="$work/other:$PATH" ./target/release/pith build tests/cases/test_sets.pith -o "$work/sets" || return 1
  [ "$work/before" -nt "$library" ] || { echo "the library was made again for the same llvm"; return 1; }
  ./target/release/pith build tests/cases/test_sets.pith -o "$work/sets" || return 1
  [ "$(cat "$library.llvm")" = "$first" ] || { echo "the library is not made again for the first llvm"; return 1; }
}

echo "--- the library of two llvms ---"
library_of_two_llvms >"$work/two_llvms.log" 2>&1 || { tail -n 5 "$work/two_llvms.log"; echo "FAIL the library of two llvms"; bad=1; }

# whether the library made for a mac has what a program for a mac calls. apple's `ld -r` would
# hide that, and the one here can't read these objects, so neither may go through it.
mac_library() {
  local dir="$work/mac" cpu finish part
  cpu=$(uname -m | sed 's/aarch64/arm64/')
  finish=$(./target/release/pith build-info | sed -n 's/^finish //p')
  mkdir -p "$dir/program" "$dir/library"
  ./compiler/ir_driver --combined "$finish" --with-library --output "$dir/program/program.ir" tests/cases/test_sets.pith &&
    ./compiler/ir_driver --combined "$finish" --library --output "$dir/library/program.ir" std/runtime/library.pith || return 1
  for part in program library; do
    ./target/release/pith runtime-facts "$dir/$part" || return 1
    # only linux has the inline allocation
    sed -i 's/^option inline_alloc 1$/option inline_alloc 0/' "$dir/$part/runtime.txt"
    PITH_LLVM_FLAGS="--target=$cpu-apple-macos12" ./backend/llvm/pith/llvm_driver build "$dir/$part" --quiet || return 1
    # without this, a program gets the whole library
    llvm-objdump --macho --private-header "$dir/$part/all.o" | grep -q SUBSECTIONS_VIA_SYMBOLS ||
      { echo "the functions of the $part can't be left out one by one"; return 1; }
  done
  llvm-nm --undefined-only --just-symbol-name "$dir/program/all.o" | grep '^_l\.' | sort >"$dir/called"
  llvm-nm --defined-only --extern-only --just-symbol-name "$dir/library/all.o" | sort >"$dir/visible"
  [ -s "$dir/called" ] || { echo "the program calls nothing of the library"; return 1; }
  comm -23 "$dir/called" "$dir/visible" | sed 's/^/not visible in the library: /' | tee "$dir/missing"
  [ ! -s "$dir/missing" ]
}

if [ "$(uname -s)" = Linux ]; then
  echo "--- the library for a mac ---"
  mac_library || { echo "FAIL the library for a mac"; bad=1; }
fi

if [ "$(uname -s)" = Linux ]; then
  echo "--- the object cache ---"
  bash tooling/object_cache_check.sh >"$work/cache.log" 2>&1 || { grep -v '^ok ' "$work/cache.log"; bad=1; }
  echo "$(grep -c '^ok ' "$work/cache.log") cases passed"
  echo "--- dwarf debug info ---"
  bash tests/debuginfo/check.sh >"$work/debuginfo.log" 2>&1 || { cat "$work/debuginfo.log"; bad=1; }
fi

echo "--- random loops, both backends ---"
./target/release/pith build tools/fuzz-loops/fuzz_loops.pith >/dev/null
./tools/fuzz-loops/fuzz_loops --count 60 || bad=1

[ "$bad" = 0 ] && echo "the llvm backend agrees with what the suites expect"
exit "$bad"
