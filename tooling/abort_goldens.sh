#!/usr/bin/env bash
#
# goldens for how a program aborts.
#
# the regression corpus compares stdout, so it cannot see the two things an
# abort is made of: the diagnostic on stderr and the exit status. these cases
# pin both. each program in tests/aborts is meant to die, and its golden holds
# stdout and stderr interleaved (the lines printed before the abort prove the
# program ran up to it) followed by `exit: <status>`.
#
# `.pith` cases go through `pith run`. `.ir` cases are combined text ir
# compiled with `pith build-ir`: they exist for the failure modes safe pith
# source cannot express, a null, garbage or already-freed handle handed to an
# indexing operation. both kinds run through the same backend, so a fast path
# the consumer adds for the common case is proved to abort exactly as the
# runtime call it replaced did.
#
# a case whose name starts with `quarantine_` is built and run with
# PITH_QUARANTINE=1. those cases free a value and then read it from generated
# code alone, which no sanitizer sees; the golden pins the report. a case
# whose name starts with `osthread_` runs on the os-thread backend
# (PITH_GREEN=0), and one starting with `small_stack_` gives green tasks
# 64 KiB stacks (PITH_GREEN_STACK_KB=64). one starting with `small_memory_` runs
# in 750 MB of address space, where the system can limit that (macOS can't).
#
# regenerate with PITH_ABORT_GOLDEN_UPDATE=1 and read the diff before
# committing: a golden that changes is a behaviour change.

set -u

PITH=${PITH:-./target/release/pith}
CASES=tests/aborts
EXPECTED_DIR=$CASES/expected
UPDATE=${PITH_ABORT_GOLDEN_UPDATE:-0}

if [ ! -x "$PITH" ]; then
  echo "no pith binary at $PITH; run 'make build' first"
  exit 1
fi

# some cases die by a signal on purpose. they should leave no core file, and
# whether timeout says it saw one depends on the machine, so that line is
# dropped from what the golden compares.
ulimit -c 0

tmpdir=$(mktemp -d "${TMPDIR:-/tmp}/pith-abort-goldens-XXXXXX")
trap 'rm -rf "$tmpdir"' EXIT

pass=0
fail=0

compare() {
  local name=$1 actual=$2
  local expected_file="$EXPECTED_DIR/$name.txt"
  if [ "$UPDATE" = "1" ]; then
    mkdir -p "$EXPECTED_DIR"
    printf '%s\n' "$actual" > "$expected_file"
    echo "wrote $expected_file"
    return 0
  fi
  if [ ! -f "$expected_file" ]; then
    echo "FAIL $name (no golden at $expected_file)"
    fail=$((fail + 1))
    return 0
  fi
  if [ "$actual" = "$(cat "$expected_file")" ]; then
    echo "ok   $name"
    pass=$((pass + 1))
  else
    echo "FAIL $name"
    diff <(printf '%s\n' "$actual") "$expected_file" | sed -e 's/^/  /' | head -n 40
    fail=$((fail + 1))
  fi
}

# the environment a case is built and run in
case_env() {
  case "$1" in
    quarantine_*) echo "PITH_QUARANTINE=1" ;;
    osthread_*|backtrace_osthread_*) echo "PITH_GREEN=0" ;;
    small_stack_*|backtrace_small_stack_*) echo "PITH_GREEN_STACK_KB=64" ;;
    *) echo "PITH_QUARANTINE=0" ;;
  esac
}

# backtrace output is enabled by default for user binaries; message-only goldens
# pin exact diagnostics with PITH_BACKTRACE=0 while `backtrace_*` goldens pin
# formatted stack traces with PITH_BACKTRACE=1.
case_bt_env() {
  case "$1" in
    backtrace_off_*) echo "PITH_BACKTRACE=0" ;;
    backtrace_*) echo "PITH_BACKTRACE=1" ;;
    *) echo "PITH_BACKTRACE=0" ;;
  esac
}

# build a case that isn't run by `pith run`
build_case() {
  local name=$1; shift
  env "$(case_env "$name")" timeout 60 "$PITH" "$@" > "$tmpdir/build.log" 2>&1 && return
  echo "FAIL $name ($1)"
  sed -e 's/^/  /' "$tmpdir/build.log" | head -n 20
  fail=$((fail + 1))
  return 1
}

for f in "$CASES"/*.pith; do
  [ -e "$f" ] || continue
  name=$(basename "$f" .pith)
  run=("$PITH" run "$f")
  case "$name" in small_memory_*)
    if ! (ulimit -v 750000) 2> /dev/null; then
      echo "skip $name (no limit for the address space here)"
      continue
    fi
    build_case "$name" build "$f" -o "$tmpdir/$name" || continue
    run=(bash -c 'ulimit -v 750000; exec "$0"' "$tmpdir/$name") ;;
  esac
  output=$(env "$(case_env "$name")" "$(case_bt_env "$name")" timeout 60 "${run[@]}" 2>&1)
  status=$?
  compare "$name" "$(printf '%s\nexit: %d' "$output" "$status")"
done

for f in "$CASES"/*.ir; do
  [ -e "$f" ] || continue
  name=$(basename "$f" .ir)
  exe="$tmpdir/$name"
  build_case "$name" build-ir "$f" "$exe" || continue
  output=$(env "$(case_env "$name")" "$(case_bt_env "$name")" timeout 15 "$exe" 2>&1)
  status=$?
  output=$(printf '%s\n' "$output" | grep -v '^timeout: the monitored command dumped core$')
  compare "$name" "$(printf '%s\nexit: %d' "$output" "$status")"
done

# Stack-overflow recursion counts vary by OS/architecture frame size, so pin
# their backtrace structure (header, recursion collapse, bottom caller, exit 2)
# alongside the byte-exact goldens above.
check_pattern() {
  local label=$1 expected_exit=$2 actual_exit=$3 output=$4; shift 4
  if [ "$actual_exit" -ne "$expected_exit" ]; then
    echo "FAIL $label (exit $actual_exit, expected $expected_exit)"
    printf '%s\n' "$output" | sed -e 's/^/  /' | head -n 20
    fail=$((fail + 1))
    return
  fi
  for pat in "$@"; do
    if ! printf '%s\n' "$output" | grep -Fq "$pat"; then
      echo "FAIL $label (missing '$pat')"
      printf '%s\n' "$output" | sed -e 's/^/  /' | head -n 20
      fail=$((fail + 1))
      return
    fi
  done
  echo "ok   $label"
  pass=$((pass + 1))
}

if [ "$UPDATE" != "1" ]; then
  so_main_out=$(env PITH_BACKTRACE=1 timeout 60 "$PITH" run "$CASES/stack_overflow_in_main.pith" 2>&1)
  so_main_st=$?
  check_pattern "backtrace_stack_overflow_in_main" 2 "$so_main_st" "$so_main_out" \
    "pith runtime error: stack overflow in the main thread" \
    "stack trace:" \
    "identical frames omitted ..." \
    "at main ("

  so_task_out=$(env PITH_BACKTRACE=1 timeout 60 "$PITH" run "$CASES/stack_overflow_in_task.pith" 2>&1)
  so_task_st=$?
  check_pattern "backtrace_stack_overflow_in_task" 2 "$so_task_st" "$so_task_out" \
    "pith runtime error: stack overflow in task " \
    "stack trace:" \
    "identical frames omitted ..." \
    "at main.<spawn> ("

  http_stderr=$(env PITH_BACKTRACE=1 timeout 60 "$PITH" run tests/cases/test_http_handler_backtrace.pith 2>&1 >/dev/null)
  http_st=$?
  check_pattern "backtrace_http_handler_stderr" 0 "$http_st" "$http_stderr" \
    "pith runtime error in GET /boom:" \
    "stack trace:" \
    "at handler_boom (tests/cases/test_http_handler_backtrace.pith:17)" \
    "at failing_handler (tests/cases/test_http_handler_backtrace.pith:29)"
fi

echo "$pass passed, $fail failed"
[ "$fail" -eq 0 ]
