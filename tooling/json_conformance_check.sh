#!/usr/bin/env bash
#
# JSON RFC 8259 conformance gate using nst/JSONTestSuite.
# Exercises std.json parse_bytes(), parse(), encode(), encode_bytes(),
# round-trip re-parsing, trap isolation, and node-pool reclamation across
# test_parsing and test_transform, comparing failures against
# tests/interop/json_suite/known_failures.txt.
#
# Usage:
#   tooling/json_conformance_check.sh <path-to-JSONTestSuite> [workbench|gate]
#
# Environment overrides:
#   PITH               path to pith binary (default: ./target/release/pith)
#   PITH_BACKEND       cranelift (default) or llvm
#   PITH_GREEN         1 (green tasks, default) or 0 (OS threads)
#   PITH_CHECK_COUNTS  1 to enable runtime ARC refcount leak checking
#   PITH_SANITIZE      set to "address" with PITH_RUNTIME_LIB and CC for ASan
set -euo pipefail

suite_dir="${1:-${JSON_SUITE:-}}"
mode="${2:-gate}"
pith="${PITH:-./target/release/pith}"
baseline="tests/interop/json_suite/known_failures.txt"

if [ -z "$suite_dir" ] || [ ! -d "$suite_dir/test_parsing" ]; then
  echo "JSONTestSuite directory missing test_parsing/: ${suite_dir:-<unset>}" >&2
  exit 1
fi
if [ ! -x "$pith" ]; then
  echo "pith binary not found: $pith (run cargo build --release first)" >&2
  exit 1
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

runner_bin="$work/json_suite_runner"
"$pith" build tests/interop/json_suite/runner.pith -o "$runner_bin" >/dev/null

dirs=("$suite_dir/test_parsing")
if [ -d "$suite_dir/test_transform" ]; then
  dirs+=("$suite_dir/test_transform")
fi

if [ "$mode" = "workbench" ]; then
  "$runner_bin" "${dirs[@]}"
  exit $?
fi

log_out="json-gate.log"
err_out="json-gate.stderr"
rc=0
"$runner_bin" "${dirs[@]}" >"$log_out" 2>"$err_out" || rc=$?

if grep -q -E '^==[0-9]+==ERROR: (Address|Thread)Sanitizer|^WARNING: ThreadSanitizer' "$err_out"; then
  echo "SANITIZER REPORT (json-conformance):" >&2
  cat "$err_out" >&2
  exit 1
fi

if ! grep -q '^SUMMARY ' "$log_out"; then
  echo "json conformance runner exited without SUMMARY (exit $rc)" >&2
  cat "$err_out" >&2 || true
  exit 1
fi

summary_line="$(grep '^SUMMARY ' "$log_out" | tail -n 1)"
total="$(printf '%s\n' "$summary_line" | sed -n 's/.*total=\([0-9][0-9]*\).*/\1/p')"
if [ -z "$total" ] || [ "$total" -lt 300 ]; then
  echo "json conformance runner saw too few cases (${total:-0}, expected >= 300)" >&2
  exit 1
fi

echo "json suite: $summary_line"
grep '^FAIL ' "$log_out" | awk '{print $2}' | sort -u > json-gate-failures.txt || true

comm -23 json-gate-failures.txt "$baseline" > json-gate-new.txt
comm -13 json-gate-failures.txt "$baseline" > json-gate-fixed.txt

if [ -s json-gate-fixed.txt ]; then
  echo "newly passing (prune from $baseline):"
  cat json-gate-fixed.txt
fi

if [ -s json-gate-new.txt ]; then
  echo "NEW JSON CONFORMANCE FAILURES:"
  grep -F -f json-gate-new.txt "$log_out" || cat json-gate-new.txt
  exit 1
fi

if [ "$rc" -ne 0 ] && [ ! -s json-gate-failures.txt ]; then
  echo "json conformance runner exited with status $rc" >&2
  cat "$err_out" >&2 || true
  exit 1
fi

rm -f json-gate.log json-gate.stderr json-gate-failures.txt json-gate-new.txt json-gate-fixed.txt
echo "json conformance gate ok: no new failures"
