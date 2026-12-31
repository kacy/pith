#!/usr/bin/env bash
# golden harness for diagnostic positions.
#
# each case in tests/diagnostics/cases/ is a file that fails `check`. the
# harness renders its diagnostics with the human formatter, which prints
# the offending source line and a caret under the column, and diffs the
# whole rendering against tests/diagnostics/expected/.
#
# the invalid-example gates compare the set of error CODES a file
# produces, so a caret that moves to the wrong token passes every one of
# them. this is the gate that sees it.
#
# the order of a map varies from run to run, and an answer must not. so each
# case is checked a few more times, each time with another order.
#
# each case also goes through ir_driver, the front end behind build, run
# and test, which renders check errors on its own path. both renderings
# must match the same expected file. a case can import a module from
# cases/modules/, which is not itself a case.
#
# DIAG_CHECK_UPDATE=1 rewrites the expected files from the current output
# instead of diffing; read every line before freezing one.
set -u
export LC_ALL=C

checker="./compiler/pith_main"
ir_driver="./compiler/ir_driver"
update="${DIAG_CHECK_UPDATE:-0}"
fail=0

for tool in "$checker" "$ir_driver"; do
    if [ ! -x "$tool" ]; then
        echo "error: $tool not built; run make self-host self-host-ir-driver first" >&2
        exit 1
    fi
done

# a glob that matched nothing would run no case and report a pass, which
# is the one verdict this gate must never give
count=$(ls tests/diagnostics/cases/*.pith 2>/dev/null | wc -l)
if [ "$count" -eq 0 ]; then
    echo "error: no cases under tests/diagnostics/cases; refusing to report a pass" >&2
    exit 1
fi

# compare <label> <expected file> <rendering>
compare() {
    if printf '%s\n' "$3" | diff -u "$2" - > /dev/null; then
        echo "ok $1"
    else
        echo "FAIL $1"
        printf '%s\n' "$3" | diff -u "$2" - || true
        fail=1
    fi
}

for case_file in tests/diagnostics/cases/*.pith; do
    name=$(basename "$case_file" .pith)
    expected="tests/diagnostics/expected/$name.txt"

    got=$("$checker" check "$case_file" 2>&1)
    status=$?

    if [ "$status" -eq 0 ]; then
        echo "FAIL $name (check passed; a case here has to report something)"
        fail=1
        continue
    fi

    if [ "$update" = "1" ]; then
        printf '%s\n' "$got" > "$expected"
        echo "updated $expected"
        continue
    fi

    if [ ! -f "$expected" ]; then
        echo "FAIL $name (missing $expected)"
        fail=1
        continue
    fi

    compare "$name" "$expected" "$got"
    compare "$name (ir_driver)" "$expected" "$("$ir_driver" "$case_file" 2>&1)"
    for seed in 1 2 3 4; do
        again=$(PITH_HASH_SEED=$seed "$checker" check "$case_file" 2>&1)
        [ "$again" = "$got" ] || compare "$name (seed $seed)" "$expected" "$again"
    done
done

if [ "$fail" -eq 0 ]; then
    echo "$count diagnostic renderings match golden files"
fi
exit $fail
