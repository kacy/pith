#!/usr/bin/env bash
#
# HTTP/2 conformance gate using summerwind/h2spec (RFC 9113 / RFC 7540 / RFC 7541).
# Runs h2spec --strict against both plaintext h2c and TLS ALPN h2, compares
# failures against tests/interop/h2spec/known_failures.txt, fails on any skipped
# test or sanitizer report, and cleans up all spawned servers on exit.
#
# Usage:
#   tooling/h2spec_check.sh <path-to-h2spec> [workbench|gate]
#
# Environment overrides:
#   PITH               path to pith binary (default: ./target/release/pith)
#   H2SPEC_TIMEOUT     per-test h2spec timeout in seconds (default: 3)
#   H2SPEC_ARGS        extra arguments passed to h2spec (workbench mode)
#   PITH_BACKEND       cranelift (default) or llvm
#   PITH_GREEN         1 (green tasks, default) or 0 (OS threads)
#   PITH_SANITIZE      set to "address" with PITH_RUNTIME_LIB and CC for ASan
set -euo pipefail

h2spec_bin="${1:-${H2SPEC:-}}"
mode="${2:-gate}"
pith="${PITH:-./target/release/pith}"
timeout_s="${H2SPEC_TIMEOUT:-3}"
baseline="tests/interop/h2spec/known_failures.txt"
cert="tests/live/fixtures/localhost.crt"
key="tests/live/fixtures/localhost.key"

if [ -z "$h2spec_bin" ] || [ ! -x "$h2spec_bin" ]; then
  echo "h2spec binary not found or not executable: ${h2spec_bin:-<unset>}" >&2
  exit 1
fi
if [ ! -x "$pith" ]; then
  echo "pith binary not found: $pith (run cargo build --release first)" >&2
  exit 1
fi
if [ ! -f "$cert" ] || [ ! -f "$key" ]; then
  echo "TLS fixture missing: $cert / $key" >&2
  exit 1
fi

work="$(mktemp -d)"
server_pid=""
cleanup() {
  if [ -n "$server_pid" ]; then
    kill "$server_pid" 2>/dev/null || true
    wait "$server_pid" 2>/dev/null || true
    server_pid=""
  fi
  rm -rf "$work"
}
trap cleanup EXIT

server_bin="$work/h2spec_server"
"$pith" build tests/interop/h2spec/server.pith -o "$server_bin" >/dev/null

pick_port() {
  python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()'
}

wait_ready() {
  local port="$1" pid="$2"
  python3 - "$port" "$pid" <<'PY'
import os, socket, sys, time
port = int(sys.argv[1])
pid = int(sys.argv[2])
deadline = time.monotonic() + 10.0
while time.monotonic() < deadline:
    try:
        os.kill(pid, 0)
    except OSError:
        sys.exit(1)
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=0.1):
            sys.exit(0)
    except OSError:
        time.sleep(0.05)
sys.exit(1)
PY
}

check_sanitizer_stderr() {
  local label="$1" errfile="$2"
  if grep -q -E '^==[0-9]+==ERROR: (Address|Thread)Sanitizer|^WARNING: ThreadSanitizer' "$errfile"; then
    echo "SANITIZER REPORT ($label):" >&2
    cat "$errfile" >&2
    return 1
  fi
  return 0
}

run_transport() {
  local transport="$1" log_out="$2" junit_out="$3" err_out="$4"
  local port
  port="$(pick_port)"
  if [ "$transport" = "tls" ]; then
    "$server_bin" "$port" "$cert" "$key" >"$work/server_${transport}.stdout" 2>"$err_out" &
  else
    "$server_bin" "$port" >"$work/server_${transport}.stdout" 2>"$err_out" &
  fi
  server_pid=$!

  if ! wait_ready "$port" "$server_pid"; then
    echo "h2spec server ($transport) failed to listen on 127.0.0.1:$port" >&2
    cat "$err_out" >&2 || true
    return 1
  fi

  local tls_flags=()
  if [ "$transport" = "tls" ]; then
    tls_flags=(--tls --insecure)
  fi

  local extra=()
  if [ -n "${H2SPEC_ARGS:-}" ]; then
    # shellcheck disable=SC2206
    extra=(${H2SPEC_ARGS})
  fi

  "$h2spec_bin" --strict -o "$timeout_s" -h 127.0.0.1 -p "$port" \
    "${tls_flags[@]}" -j "$junit_out" "${extra[@]}" >"$log_out" 2>&1 || true

  kill "$server_pid" 2>/dev/null || true
  wait "$server_pid" 2>/dev/null || true
  server_pid=""

  check_sanitizer_stderr "$transport" "$err_out"
}

if [ "$mode" = "workbench" ]; then
  h2c_log="$work/h2c.log"
  tls_log="$work/tls.log"
  run_transport h2c "$h2c_log" "$work/h2c.xml" "$work/h2c.stderr"
  tail -n 3 "$h2c_log"
  run_transport tls "$tls_log" "$work/tls.xml" "$work/tls.stderr"
  tail -n 3 "$tls_log"
  exit 0
fi

h2c_log="h2spec-gate-h2c.log"
tls_log="h2spec-gate-tls.log"
h2c_xml="$work/h2c.xml"
tls_xml="$work/tls.xml"
h2c_err="h2spec-gate-h2c.stderr"
tls_err="h2spec-gate-tls.stderr"

run_transport h2c "$h2c_log" "$h2c_xml" "$h2c_err"
run_transport tls "$tls_log" "$tls_xml" "$tls_err"

python3 - "$h2c_xml" "$tls_xml" "h2spec-gate-failures.txt" <<'PY'
import sys
import xml.etree.ElementTree as ET

h2c_path, tls_path, fail_out = sys.argv[1:4]
failures = []
total_tests = 0
total_skipped = 0

for transport, path in (("h2c", h2c_path), ("tls", tls_path)):
    tree = ET.parse(path)
    root = tree.getroot()
    t_tests = 0
    t_skipped = 0
    t_failed = 0
    for suite in root.findall("testsuite"):
        pkg = suite.attrib.get("package", "")
        t_tests += int(suite.attrib.get("tests", "0"))
        t_skipped += int(suite.attrib.get("skipped", "0"))
        for tc in suite.findall("testcase"):
            name = tc.attrib.get("classname", "")
            if tc.find("failure") is not None or tc.find("error") is not None:
                failures.append(f"{transport}:{pkg}:{name}")
                t_failed += 1
    if t_tests < 140:
        sys.stderr.write(f"h2spec ({transport}) ran only {t_tests} tests (expected >= 140)\n")
        sys.exit(1)
    print(f"h2spec {transport}: {t_tests - t_failed - t_skipped} passed, {t_skipped} skipped, {t_failed} failed ({t_tests} total)")
    total_tests += t_tests
    total_skipped += t_skipped

with open(fail_out, "w", encoding="utf-8") as fh:
    for item in sorted(set(failures)):
        fh.write(item + "\n")

if total_skipped > 0:
    sys.stderr.write(f"h2spec gate failed: {total_skipped} test(s) were skipped\n")
    sys.exit(1)
PY

comm -23 h2spec-gate-failures.txt "$baseline" > h2spec-gate-new.txt
comm -13 h2spec-gate-failures.txt "$baseline" > h2spec-gate-fixed.txt

if [ -s h2spec-gate-fixed.txt ]; then
  echo "newly passing (prune from $baseline):"
  cat h2spec-gate-fixed.txt
fi

if [ -s h2spec-gate-new.txt ]; then
  echo "NEW H2SPEC FAILURES:"
  cat h2spec-gate-new.txt
  exit 1
fi

rm -f h2spec-gate-h2c.log h2spec-gate-tls.log h2spec-gate-h2c.stderr h2spec-gate-tls.stderr \
      h2spec-gate-failures.txt h2spec-gate-new.txt h2spec-gate-fixed.txt
echo "h2spec gate ok: no new failures"
