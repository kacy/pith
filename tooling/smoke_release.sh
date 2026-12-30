#!/bin/sh
# unpack a release tarball into a scratch directory and use it from outside
# the checkout, the way an installed toolchain is used: through a symlink on
# PATH, with no repo std/ above the program. SMOKE_LLVM=1 also builds with the
# llvm backend, which needs the llvm tools.
set -eu

tarball=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

mkdir -p "$work/home" "$work/bin" "$work/proj"
tar -C "$work/home" -xzf "$tarball" --strip-components=1
ln -s "$work/home/bin/pith" "$work/bin/pith"
PATH="$work/bin:$PATH"
unset PITH_HOME PITH_SELF_HOST PITH_IR_DRIVER PITH_RUNTIME_LIB PITH_BACKEND PITH_LLVM_DRIVER \
    PITH_CHECK_COUNTS PITH_COUNT_CHECKER
cd "$work/proj"

cat > hello.pith <<'PITH'
import std.json as json

fn main() -> Int!:
    doc := json.parse("{{\"name\": \"pith\"}}")
    assert({1, 2, 2}.len() == 2)
    print("hello, " + json.object_get_string(doc, "name").to_upper())
    return 0

test "arithmetic":
    assert(1 + 2 == 3)
PITH

pith version
pith check hello.pith
test "$(pith run hello.pith)" = "hello, PITH"
pith build hello.pith
test "$(./hello)" = "hello, PITH"
pith test hello.pith
PITH_CHECK_COUNTS=1 pith build hello.pith 2>&1 | grep -q "^count check: [1-9]"
if [ "${SMOKE_LLVM:-}" = 1 ]; then
    test -f "$work/home/lib/pith_library.llvm.o"
    test "$(pith run --release hello.pith)" = "hello, PITH"
fi
pith fmt hello.pith > /dev/null
pith lint hello.pith > /dev/null
test "$(pith doc markdown | head -n 1)" = "# Markdown"
pith doc search json | grep -q "std.json"
pith new myapp
(cd myapp && pith package check && pith package test)
echo "smoke ok"
