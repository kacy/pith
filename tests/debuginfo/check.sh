#!/usr/bin/env bash
# End-to-end verification of LLVM DWARF debug info (`-g` / `--debug` / `PITH_DEBUG_INFO=1`).
# Honors PITH, PITH_SELF_HOST, PITH_IR_DRIVER, PITH_LLVM_DRIVER, and PITH_RUNTIME_LIB.

set -euo pipefail

repo=$(cd "$(dirname "$0")/../.." && pwd)
pith=${PITH:-"$repo/target/release/pith"}
fixture_dir=$(cd "$(dirname "$0")" && pwd)

work=$(mktemp -d "${TMPDIR:-/tmp}/pith-debuginfo-check-XXXXXX")
trap 'rm -rf "$work"' EXIT

mkdir -p "$work/src" "$work/dirA" "$work/dirB"
cp "$fixture_dir/main.pith" "$fixture_dir/helper.pith" "$work/src/"
src="$work/src/main.pith"
cache="$work/cache"

export PITH_OBJECT_CACHE="$cache"
export PITH_LLVM_TIME=1
export PITH_LLVM_SHARDS=2

echo "=== 1. Build --release -g ==="
log_dbg=$("$pith" build --release -g "$src" -o "$work/app_dbg" 2>&1)
echo "$log_dbg"
grep -q "0 reused" <<<"$log_dbg"

echo "=== 2. Build --release (non-debug must not collide with -g cache) ==="
log_rel=$("$pith" build --release "$src" -o "$work/app_rel" 2>&1)
echo "$log_rel"
grep -q "0 reused" <<<"$log_rel"

echo "=== 3. PITH_KEEP_SYMBOLS=1 must reuse non-debug objects (2/2) ==="
log_sym=$(PITH_KEEP_SYMBOLS=1 "$pith" build --release "$src" -o "$work/app_rel_sym" 2>&1)
echo "$log_sym"
grep -q "2 reused" <<<"$log_sym"

echo "=== 4. --debug and PITH_DEBUG_INFO=1 match -g byte-for-byte ==="
PITH_OBJECT_CACHE=off "$pith" build --release --debug "$src" -o "$work/app_long" >/dev/null 2>&1
PITH_OBJECT_CACHE=off PITH_DEBUG_INFO=1 "$pith" build --release "$src" -o "$work/app_env" >/dev/null 2>&1
cmp -s "$work/app_dbg" "$work/app_long"
cmp -s "$work/app_dbg" "$work/app_env"

echo "=== 5. Cross-directory cache reuse & determinism (zero temp-dir leakage) ==="
log_a=$(cd "$work/dirA" && "$pith" build --release -g "$src" -o "$work/from_a" 2>&1)
log_b=$(cd "$work/dirB" && "$pith" build --release -g "$src" -o "$work/from_b" 2>&1)
echo "$log_a"
echo "$log_b"
grep -q "2 reused" <<<"$log_a"
grep -q "2 reused" <<<"$log_b"
cmp -s "$work/from_a" "$work/from_b"
cmp -s "$work/from_a" "$work/app_long"

echo "=== 6. Cranelift -g keeps symbols without error ==="
"$pith" build -g "$src" -o "$work/app_cl" >/dev/null 2>&1

echo "=== 7. Normal run, std.debug.backtrace(), and OOB crash trace ==="
clang_version=$(clang --version | sed -n 's/.*clang version \([0-9]*\).*/\1/p')
out=$("$work/app_dbg")
[ "$out" = "a=21 b=33 c=20 f=6.25" ]
bt=$(VERIFY_MODE=trace "$work/app_dbg")
echo "$bt"
grep -q "std.debug.backtrace (std/debug.pith:" <<<"$bt"
crash=$(VERIFY_MODE=crash "$work/app_dbg" 2>&1 || true)
echo "$crash"
grep -q "list index out of bounds:" <<<"$crash"
if [ "${clang_version:-99}" -ge 21 ]; then
  grep -q "leaf_trace ($src:26)" <<<"$bt"
  grep -q "mid_trace ($src:29)" <<<"$bt"
  grep -q "main ($src:37)" <<<"$bt"
  grep -q "crash_oob ($src:32)" <<<"$crash"
  grep -q "main ($src:41)" <<<"$crash"
else
  # LLVM 19-20 omits `@[` inline caller comments at -O2; full multi-frame
  # traces are checked below on the non-inlined -O0 debug build.
  grep -q "($src:32)" <<<"$crash"
fi

echo "=== 8. ELF DWARF & line-table checks ==="
if command -v readelf >/dev/null 2>&1; then
  readelf -S "$work/app_dbg" | grep -q '\.debug_info'
  readelf -S "$work/app_dbg" | grep -q '\.debug_line'
  if readelf -S "$work/app_rel" | grep -q '\.debug_info'; then
    echo "FAIL: non-debug release binary unexpectedly contains .debug_info"
    exit 1
  fi
  readelf -S "$work/app_cl" | grep -q '\.symtab'
  if readelf --debug-dump=str "$work/from_a" | grep -qE "dirA|dirB|pith-work|\.pith-build"; then
    echo "FAIL: temporary build directory leaked into .debug_str"
    exit 1
  fi
  lines=$(readelf --debug-dump=decodedline "$work/app_dbg")
  grep -q "helper.pith" <<<"$lines"
  grep -q "main.pith" <<<"$lines"
fi

if command -v llvm-dwarfdump >/dev/null 2>&1; then
  info=$(llvm-dwarfdump --name=helper.scale_add --name=helper.sum_arr --name=main --show-children "$work/app_dbg")
  grep -q 'DW_AT_name.*("helper.scale_add")' <<<"$info"
  grep -q 'DW_AT_linkage_name.*("p.helper\$scale_add")' <<<"$info"
  grep -q 'DW_TAG_formal_parameter' <<<"$info"
  grep -q 'DW_AT_name.*("base")' <<<"$info"
  grep -q 'DW_AT_name.*("factor")' <<<"$info"
  grep -q 'DW_TAG_variable' <<<"$info"
  grep -q 'DW_AT_name.*("acc")' <<<"$info"
fi

echo "=== 9. -O0 debug build keeps Float variable type and full traces across LLVM 19+ ==="
PITH_OBJECT_CACHE=off PITH_LLVM_OPT=-O0 "$pith" build --release -g "$src" -o "$work/app_o0" >/dev/null 2>&1
bt_o0=$(VERIFY_MODE=trace "$work/app_o0")
echo "$bt_o0"
grep -q "std.debug.backtrace (std/debug.pith:" <<<"$bt_o0"
if [ "${clang_version:-99}" -ge 21 ]; then
  # `std.debug.backtrace` is a Forward wrapper whose inlined-at caller (`leaf_trace`)
  # relies on LLVM 21+ `@[` inline-caller assembly comments.
  grep -q "leaf_trace ($src:26)" <<<"$bt_o0"
fi
grep -q "mid_trace ($src:29)" <<<"$bt_o0"
grep -q "main ($src:37)" <<<"$bt_o0"
crash_o0=$(VERIFY_MODE=crash "$work/app_o0" 2>&1 || true)
echo "$crash_o0"
grep -q "crash_oob ($src:32)" <<<"$crash_o0"
grep -q "main ($src:41)" <<<"$crash_o0"
if command -v llvm-dwarfdump >/dev/null 2>&1; then
  finfo=$(llvm-dwarfdump --name=compute_float --show-children "$work/app_o0")
  grep -q 'DW_AT_name.*("rate")' <<<"$finfo"
  grep -q '"Float"' <<<"$finfo"
fi

echo "debuginfo check: OK"
