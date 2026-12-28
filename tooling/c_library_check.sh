#!/usr/bin/env bash
#
# calls between a Pith program and a C library: compile the library in
# tests/interop/c_library, link the program there against it with each backend named on the
# command line, and compare what it prints.

set -euo pipefail

cd "$(dirname "$0")/.."
source=tests/interop/c_library
library=$(mktemp -d "${TMPDIR:-/tmp}/pith-c-library-XXXXXX")
trap 'rm -rf "$library"' EXIT

"${CC:-cc}" -std=c11 -O2 -Wall -Werror -c "$source/pithtest.c" -o "$library/pithtest.o"
ar rcs "$library/libpithtest.a" "$library/pithtest.o"
export LIBRARY_PATH="$library"

for backend in "$@"; do
  PITH_BACKEND=$backend ./target/release/pith run "$source/main.pith" > "$library/output.txt"
  diff "$source/expected.txt" "$library/output.txt"
  echo "ok   calls to and from a C library ($backend)"
done
