#!/usr/bin/env bash
#
# the unit tests of the backend programs in pith: the llvm backend, the count checker
# and the ir reader that both use. none of them needs llvm.
#
# usage: backend_tests.sh [module.pith...]

set -euo pipefail

work=$(mktemp -d "${TMPDIR:-/tmp}/pith-backend-tests-XXXXXX")
trap 'rm -rf "$work"' EXIT

# the settings of a build under test are for its programs, not for these
unset PITH_CHECK_COUNTS PITH_SANITIZE PITH_QUARANTINE PITH_GREEN_PREEMPT PITH_CPU PITH_INLINE
export PITH_BACKEND=cranelift RUNTIME_FACTS="$work"
./target/release/pith runtime-facts "$work"

if [ $# = 0 ]; then
  # an assignment of its own, so that the script ends when this fails
  modules=$(git grep -l '^test "' -- 'backend/*.pith')
  set -- $modules
fi
bad=0
for module in "$@"; do
  if ./target/release/pith test "$module" >"$work/log" 2>&1; then
    echo "ok   $module: $(tail -n 1 "$work/log")"
  else
    cat "$work/log"
    echo "FAIL $module"
    bad=1
  fi
done
exit "$bad"
