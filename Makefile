.PHONY: doc-examples-check sanitize-asan sanitize-asan-only sanitize-tsan sanitize-tsan-only pithgen-sanitize check-tls-barriers tls-live-interop tls-go-interop tls-rustls-interop tls-bogo tls-bogo-gate http2-h2spec http2-h2spec-gate http2-h2spec-asan-gate json-conformance json-conformance-gate json-conformance-asan-gate pithgen-check build self-host self-host-ir-driver bootstrap bootstrap-verify bootstrap-ir-checks bootstrap-ir-checks-only bootstrap-ir-fixed-point bootstrap-ir-fixed-point-only bootstrap-ir-invariants bootstrap-ir-invariants-only run-examples run-examples-self run-examples-self-only run-regressions run-regressions-only run-regressions-self run-regressions-self-only run-live-websocket-tests run-live-websocket-tests-self-only db-live-tests parity-examples parity-examples-only check-parse-invalid check-parse-invalid-only check-parse-invalid-self-host check-parse-invalid-self-host-only check-invalid check-invalid-only check-invalid-self-host check-invalid-self-host-only cli-regressions cli-regressions-only cli-regressions-self cli-regressions-self-only package-regressions package-regressions-only test-runner-goldens test-runner-goldens-only abort-goldens abort-goldens-only ir-contract-regressions ir-contract-regressions-only test-std-self test-std-self-only test-self-host-only test-fast-self status-audit check-no-panics check-test-ports safety-check fuzz-check fuzz green-smoke green-threadlocal green-pingpong green-producer-consumer green-waitgroup green-mutex green-semaphore green-barrier green-await-fanin green-echo green-starvation green-pool-wake green-pinned-fairness green-preempted-fairness green-fresh-fairness green-short-loops green-edge-waits green-channel-rounds green-errands green-tests verify-green-corpus verify-green-corpus-only build-corpus-bins-only verify-osthread-corpus verify-osthread-corpus-only docsite docsite-check lsp-check lsp-check-only diag-check diag-check-only library-bodies-check library-bodies-check-only input-limits-check input-limits-check-only zstd-pure-bench zstd-encode-check memcheck memcheck-only leak-check leak-check-only run-regressions-result-box-only memcheck-result-box memcheck-result-box-only leak-check-result-box-only check-bootstrap-seed smoke-bootstrap-seed test clean fuzz-surfaces-check fuzz-runtime-check fuzz-surfaces fuzz-sharing-check fuzz-sharing llvm-check llvm-driver backend-tests count-checker loom-check pithgen-leak count-marks-check-only purl-check cli-tools-check apic-check gzip-interop-check logscan-check parq-check protogen-check rc-check-only refresh-bootstrap-seed sitegen-check test-cycle-gc validate-ir-contract-only zstd-interop-check zstd-pure-check count-marks-check-result-box-only


# prints a bounded account of a failed regression case: exit status, the
# expected/actual diff, and stderr.
EXPLAIN_CASE_FAILURE := sh tooling/explain_case_failure.sh

# GNU timeout on Linux, or Homebrew's gtimeout on macOS.
TIMEOUT := $(shell command -v timeout 2>/dev/null || command -v gtimeout 2>/dev/null || echo timeout)

# scratch paths for the bootstrap seed checks; both are removed by their targets
SEED_CHECK_TMP := target/seed-check.ir
SEED_SMOKE_DIR := target/seed-smoke

NONDETERMINISTIC_EXAMPLES := net_basics redis_client
EXPECTED_EXAMPLES := $(filter-out $(addprefix examples/expected/,$(addsuffix .txt,$(NONDETERMINISTIC_EXAMPLES))),$(wildcard examples/expected/*.txt))
SLOW_NATIVE_EXAMPLES := csv_ops http_api http_apps http_websocket_app websocket_chat websocket_echo
REGRESSION_EXPECTED := $(wildcard tests/expected/*.txt)
SLOW_NATIVE_REGRESSIONS := \
	test_http_app_helpers \
	test_http_websocket_app \
	test_websocket_accept_buffered \
	test_websocket_bytes \
	test_websocket_fragmentation \
	test_websocket_frames \
	test_websocket_handshake \
	test_websocket_session \
	test_websocket_wire
FAST_REGRESSION_EXPECTED := $(filter-out $(addprefix tests/expected/,$(addsuffix .txt,$(SLOW_NATIVE_REGRESSIONS))),$(REGRESSION_EXPECTED))
LIVE_EXPECTED := $(wildcard tests/live/expected/*.txt)
LIVE_CASES := $(basename $(notdir $(LIVE_EXPECTED)))
LIVE_WEBSOCKET_EXPECTED := $(LIVE_EXPECTED)
LIVE_WEBSOCKET_CASES := $(LIVE_CASES)
DB_LIVE_CASES := db_postgres_live db_mysql_live db_redis_live db_postgres_pool_live db_mysql_pool_live db_postgres_tx_live db_mysql_tx_live
PARSE_INVALID_EXAMPLES := $(wildcard tests/invalid_parse/*.pith)
INVALID_EXAMPLES := $(wildcard tests/invalid/*.pith)
PARITY_EXAMPLES := \
	hello \
	control_flow \
	structs \
	collection_methods \
	generics \
	lambdas \
	error_handling \
	json_ops \
	toml_ops \
	yaml_ops \
	http_parsing \
	uuid_ops \
	matrix_math \
	self_host_patterns \
	wildcard_import

IR_FIXED_POINT_SOURCES := \
	examples/hello.pith \
	examples/concurrency.pith \
	tests/cases/test_suite.pith \
	tests/cases/test_imported_globals_init.pith \
	tests/cases/test_module_alias_calls.pith \
	tests/cases/test_imported_io_methods.pith \
	tests/cases/test_io_file_streams.pith \
	tests/cases/test_http_request_bytes.pith \
	tests/cases/test_http_websocket_app.pith \
	tests/cases/test_websocket_wire.pith

BOOTSTRAP_IR_REBUILD_TARGETS := \
	compiler/pith_main.pith \
	compiler/ir_driver.pith

# --- primary build (Cranelift native backend) ---

build:
	cargo build --release

check-no-panics:
	bash tooling/check_no_panics.sh

# each test program and example must listen on a port of its own, outside linux's
# ephemeral port range. a program that runs at the same time can have a shared one,
# and a client socket some earlier program (or the ci runner) dialed out from can
# hold an ephemeral one in TIME_WAIT. both turn the listen into EADDRINUSE.
check-test-ports:
	sh tooling/check_test_ports.sh

# no frame in the runtime may hold a thread-local's address, or a green task
# resumed on another worker reads the wrong thread's cell. this audits the
# built archive, not the source: the relocation model and the accessors.
check-tls-barriers:
	bash tooling/check_tls_barriers.sh target/release/libpith_runtime.a

# the world-stopping cycle-gc tests run one at a time in their own process:
# a stop request parks every gated thread in the binary, and the collector
# thread a forced collect spawns lives for the rest of the process, so these
# tests cannot share a parallel test binary with unrelated suites.
test-cycle-gc:
	cargo test -p pith-runtime --locked -- --ignored --test-threads=1 cycle::

# model-check the runtime's park/wake and count protocols (the blocking-pool
# handshake, task await, weak upgrade, mutex, semaphore and wait group) with
# loom; see runtime/src/loom_models. then do the same for the protocols of std
# that are written in Pith; see runtime/loom_pith. the models with three
# threads explore up to three preemptions by default. that takes about three
# minutes, nearly all of it for channels. LOOM_MAX_PREEMPTIONS changes the
# bound, and without one (100) even the small models take more than ten minutes.
# its own target dir, since the cfg flag rebuilds every crate.
loom-check: build
	RUSTFLAGS="--cfg loom" cargo test --release -p pith-runtime --locked --target-dir target/loom --lib loom_
	RUSTFLAGS="--cfg loom" cargo rustc --release -p pith-loom --locked --target-dir target/loom --lib --crate-type cdylib
	RUSTFLAGS="--cfg loom" cargo test --release -p pith-loom --locked --target-dir target/loom

safety-check: build check-no-panics
	cargo test --workspace --locked
	./target/release/pith run tests/cases/test_channel_runtime.pith
	./target/release/pith run tests/cases/test_concurrent_runtime.pith
	./target/release/pith run tests/cases/test_select_runtime.pith
	./target/release/pith run tests/cases/test_mutex_runtime.pith

# build the self-hosted compiler using the Cranelift backend
self-host: build
	./target/release/pith compile compiler/pith_main.pith compiler/pith_main

self-host-ir-driver: build
	./target/release/pith compile compiler/ir_driver.pith compiler/ir_driver

# the llvm backend's program. a build with PITH_BACKEND=llvm makes it by itself in
# a checkout; a release ships it.
llvm-driver: self-host-ir-driver
	./target/release/pith compile backend/llvm/pith/llvm_driver.pith backend/llvm/pith/llvm_driver

# the count checker's program. a build with PITH_CHECK_COUNTS makes it by itself in
# a checkout; a release ships it.
count-checker: self-host-ir-driver
	./target/release/pith compile backend/shared/pith/count_checker.pith backend/shared/pith/count_checker

# regenerate the tracked ir seed that lets a fresh clone build ir_driver.
# run this after changes to the ir contract or the emitter so the seed
# keeps working without an existing ir_driver binary.
refresh-bootstrap-seed: self-host-ir-driver
	PITH_DUMP_IR=compiler/bootstrap/ir_driver.ir ./target/release/pith compile compiler/ir_driver.pith compiler/ir_driver
	@# pith builds a pith_main from before the seed again
	@touch compiler/pith_main

# the seed is a generated file, so it goes stale whenever the compiler source
# it was generated from moves. that is invisible on a branch, because a branch
# regenerates against its own base and is self-consistent; it only bites after
# a merge, when the seed on the trunk was generated against a base that no
# longer exists. this check regenerates to a scratch path and compares, so it
# never touches the tracked file, and it is meaningful only on a branch that
# is up to date with the trunk.
check-bootstrap-seed: self-host-ir-driver
	@PITH_DUMP_IR=$(SEED_CHECK_TMP) ./target/release/pith compile compiler/ir_driver.pith compiler/ir_driver > /dev/null
	@if cmp -s $(SEED_CHECK_TMP) compiler/bootstrap/ir_driver.ir; then \
		echo "bootstrap seed matches the emitter source"; \
		rm -f $(SEED_CHECK_TMP); \
	else \
		echo "the tracked bootstrap seed does not match what this source emits."; \
		echo "run 'make refresh-bootstrap-seed' and commit compiler/bootstrap/ir_driver.ir."; \
		echo "if you changed nothing that emits, rebase onto the trunk first: the"; \
		echo "seed was already stale and regenerating here would bury that in your diff."; \
		rm -f $(SEED_CHECK_TMP); \
		exit 1; \
	fi

# what a fresh clone actually does: it has no ir_driver and no pith_main, so the seed
# has to build them. nothing run in a working tree exercises this, because they are
# already there.
smoke-bootstrap-seed: build
	@rm -rf $(SEED_SMOKE_DIR)
	@mkdir -p $(SEED_SMOKE_DIR)/compiler/bootstrap $(SEED_SMOKE_DIR)/backend $(SEED_SMOKE_DIR)/target/release
	@cp target/release/pith target/release/libpith_runtime.a $(SEED_SMOKE_DIR)/target/release/
	@cp compiler/bootstrap/ir_driver.ir $(SEED_SMOKE_DIR)/compiler/bootstrap/
	@cp compiler/*.pith compiler/pith.toml $(SEED_SMOKE_DIR)/compiler/
	@cp -r std $(SEED_SMOKE_DIR)/std && cp -r backend/ir $(SEED_SMOKE_DIR)/backend/ir
	@printf 'fn main() -> Int:\n    print("seed ok")\n    return 0\n' > $(SEED_SMOKE_DIR)/seed_smoke.pith
	@cd $(SEED_SMOKE_DIR) && ./target/release/pith compile seed_smoke.pith seed_smoke > /dev/null
	@test -x $(SEED_SMOKE_DIR)/compiler/ir_driver || { echo "the seed did not produce an ir_driver: a fresh clone could not bootstrap"; rm -rf $(SEED_SMOKE_DIR); exit 1; }
	@test "$$($(SEED_SMOKE_DIR)/seed_smoke)" = "seed ok" || { echo "a program built from the seed-built driver did not run correctly"; rm -rf $(SEED_SMOKE_DIR); exit 1; }
	@rm -rf $(SEED_SMOKE_DIR)
	@echo "a fresh clone can bootstrap from the tracked seed"

# rebuild the self-hosted compiler using the Cranelift-compiled version of itself
bootstrap: self-host
	@echo "--- stage 1: compile with current Cranelift binary ---"
	./target/release/pith compile compiler/pith_main.pith compiler/pith_main
	@echo "--- stage 1 binary test ---"
	./compiler/pith_main version

# verify that the Cranelift-compiled compiler produces identical output
bootstrap-verify: self-host
	@echo "--- verifying self-hosted compiler on deterministic examples ---"
	@$(MAKE) --no-print-directory run-examples-self-only
	@$(MAKE) --no-print-directory self-host-ir-driver
	@echo "--- verifying colocated std tests ---"
	@$(MAKE) --no-print-directory test-std-self-only
	@echo "--- verifying self-hosted compiler on regression cases ---"
	@$(MAKE) --no-print-directory run-regressions-self-only
	@$(MAKE) --no-print-directory bootstrap-ir-checks-only
	echo "bootstrap verified"

# keep the ir hardening checks grouped so bootstrap drift is easy to spot
bootstrap-ir-checks: self-host bootstrap-ir-checks-only

bootstrap-ir-checks-only:
	@echo "--- verifying combined ir contract ---"
	@$(MAKE) --no-print-directory ir-contract-regressions-only
	@echo "--- verifying combined ir invariants ---"
	@$(MAKE) --no-print-directory bootstrap-ir-invariants-only
	@echo "--- verifying ir fixed point on deterministic corpus ---"
	@$(MAKE) --no-print-directory bootstrap-ir-fixed-point-only

bootstrap-ir-invariants: self-host bootstrap-ir-invariants-only

bootstrap-ir-invariants-only:
	@echo "--- combined ir invariant checks ---"
	@pass=0; fail=0; \
	if timeout 15 ./compiler/ir_driver --combined tests/cases/test_imported_globals_init.pith | awk 'BEGIN { init=0; call=0 } /^func [A-Za-z0-9_$$]+[$$]__init_globals_[0-9]+ / { init=1 } /^call [0-9]+ [A-Za-z0-9_$$]+[$$]__init_globals_[0-9]+ int 0/ { call=1 } END { if (init && call) exit 0; exit 1 }'; then \
		pass=$$((pass+1)); echo "ok   imported init globals wiring"; \
	else \
		echo "FAIL imported init globals wiring"; fail=$$((fail+1)); \
	fi; \
	if timeout 15 ./compiler/ir_driver --combined examples/concurrency.pith | awk 'BEGIN { m=0; w=0; s=0 } /^call / && $$3=="Mutex" && $$4=="opaque:Mutex" { m=1 } /^call / && $$3=="WaitGroup" && $$4=="opaque:WaitGroup" { w=1 } /^call / && $$3=="Semaphore" && $$4=="opaque:Semaphore" { s=1 } END { if (m && w && s) exit 0; exit 1 }'; then \
		pass=$$((pass+1)); echo "ok   sync primitive retkind invariants"; \
	else \
		echo "FAIL sync primitive retkind invariants"; fail=$$((fail+1)); \
	fi; \
	if timeout 15 ./compiler/ir_driver --combined examples/generic_interfaces.pith | awk 'BEGIN { value=0; x=0; bad=0 } /^field / && NF==4 { bad=1 } /^field / && ($$5=="T" || $$5=="Point") && $$6=="value" { value=1 } /^field / && $$5=="int" && $$6=="x" { x=1 } END { if (value && x && !bad) exit 0; exit 1 }'; then \
		pass=$$((pass+1)); echo "ok   imported struct field metadata"; \
	else \
		echo "FAIL imported struct field metadata"; fail=$$((fail+1)); \
	fi; \
	if timeout 60 ./compiler/ir_driver --combined tests/cases/test_websocket_session.pith | awk 'BEGIN { ok=0 } /^call / && $$4 ~ /^struct:/ { ok=1 } /^call / && $$4 ~ /^[A-Z]/ { bad=1 } END { if (ok && !bad) exit 0; exit 1 }'; then \
		pass=$$((pass+1)); echo "ok   explicit struct call retkinds"; \
	else \
		echo "FAIL explicit struct call retkinds"; fail=$$((fail+1)); \
	fi; \
	if timeout 15 ./compiler/ir_driver --combined tests/cases/test_byte_compare_scan.pith | awk 'BEGIN { b=0 } /^call [0-9]+ pith_cstring_byte_at_strict / { b=1 } END { if (b) exit 0; exit 1 }'; then \
		pass=$$((pass+1)); echo "ok   single-char comparison lowers to the byte read"; \
	else \
		echo "FAIL single-char comparison lowers to the byte read"; fail=$$((fail+1)); \
	fi; \
	echo "$$pass passed, $$fail failed"; \
	if [ $$fail -gt 0 ]; then exit 1; fi; \
	echo "all combined ir invariant checks passed"

bootstrap-ir-fixed-point: self-host bootstrap-ir-fixed-point-only

# PITH_HOME names the std of both stages. a compiler that has none beside it reads every body of
# std, and one that has reads only the bodies that a program uses.
bootstrap-ir-fixed-point-only:
	@echo "--- bootstrap ir fixed point ---"
	@tmpdir=$$(mktemp -d /tmp/pith-ir-fixed-point-XXXXXX); \
	pass=0; fail=0; \
	trap 'rm -rf "$$tmpdir"' EXIT; \
	if [ ! -x ./compiler/ir_driver ]; then \
		timeout 120 ./target/release/pith compile compiler/ir_driver.pith compiler/ir_driver >/dev/null; \
	fi; \
	for target in $(BOOTSTRAP_IR_REBUILD_TARGETS); do \
		timeout 120 ./compiler/pith_main build "$$target" >/dev/null; \
	done; \
	cp ./compiler/pith_main "$$tmpdir/pith_main_stage1"; \
	cp ./compiler/ir_driver "$$tmpdir/ir_driver_stage1"; \
	for target in $(BOOTSTRAP_IR_REBUILD_TARGETS); do \
		timeout 120 ./compiler/pith_main build "$$target" >/dev/null; \
	done; \
	for src in $(IR_FIXED_POINT_SOURCES); do \
		stage1=$$(PITH_HOME="$(CURDIR)" timeout 60 "$$tmpdir/ir_driver_stage1" --combined "$$src" 2>/dev/null); \
		stage1_status=$$?; \
		stage2=$$(PITH_HOME="$(CURDIR)" timeout 60 ./compiler/ir_driver --combined "$$src" 2>/dev/null); \
		stage2_status=$$?; \
		if [ $$stage1_status -eq 0 ] && [ $$stage2_status -eq 0 ] && [ "$$stage1" = "$$stage2" ]; then \
			pass=$$((pass+1)); \
			echo "ok   $$src"; \
		else \
			echo "FAIL $$src"; \
			fail=$$((fail+1)); \
		fi; \
	done; \
	echo "$$pass passed, $$fail failed"; \
	if [ $$fail -gt 0 ]; then exit 1; fi; \
	echo "bootstrap ir fixed point verified"

# --- example validation ---

run-examples: build
	@echo "--- deterministic examples (Cranelift backend) ---"
	@tmpdir=$$(mktemp -d /tmp/pith-native-examples-XXXXXX); \
	trap 'rm -rf "$$tmpdir"' EXIT; \
	pass=0; fail=0; \
	for f in $(EXPECTED_EXAMPLES); do \
		name=$$(basename "$$f" .txt); \
		case " $(SLOW_NATIVE_EXAMPLES) " in \
			*" $$name "*) \
				if timeout 120 ./target/release/pith build "examples/$$name.pith" >/dev/null 2>/dev/null; then \
					actual=$$(timeout 15 "./examples/$$name" 2>/dev/null); \
					expected=$$(cat "$$f"); \
					if [ "$$actual" = "$$expected" ]; then \
						pass=$$((pass+1)); \
						echo "ok   $$name"; \
					else \
						echo "FAIL $$name"; \
						fail=$$((fail+1)); \
					fi; \
				else \
					echo "FAIL $$name"; \
					fail=$$((fail+1)); \
				fi ;; \
			*) \
				actual=$$(timeout 60 ./target/release/pith run "examples/$$name.pith" 2>/dev/null); \
				expected=$$(cat "$$f"); \
				if [ "$$actual" = "$$expected" ]; then \
					pass=$$((pass+1)); \
					echo "ok   $$name"; \
				else \
					echo "FAIL $$name"; \
					fail=$$((fail+1)); \
				fi ;; \
		esac; \
	done; \
	echo "$$pass passed, $$fail failed"; \
	if [ $$fail -gt 0 ]; then exit 1; fi; \
	echo "all examples passed"

run-examples-self: self-host run-examples-self-only

run-examples-self-only:
	@echo "--- deterministic examples (self-hosted compiler) ---"
	@pass=0; fail=0; \
	for f in $(EXPECTED_EXAMPLES); do \
		name=$$(basename "$$f" .txt); \
		actual=$$(timeout 60 ./compiler/pith_main run "examples/$$name.pith" 2>/dev/null); \
		expected=$$(cat "$$f"); \
		if [ "$$actual" = "$$expected" ]; then \
			pass=$$((pass+1)); \
			echo "ok   $$name"; \
		else \
			echo "FAIL $$name"; \
			fail=$$((fail+1)); \
		fi; \
	done; \
	echo "$$pass passed, $$fail failed"; \
	if [ $$fail -gt 0 ]; then exit 1; fi; \
	echo "all self-hosted examples passed"

run-regressions: build run-regressions-only

run-regressions-only:
	@echo "--- regression cases (Cranelift backend) ---"
	@pass=0; fail=0; \
	out=$$(mktemp); err=$$(mktemp); trap 'rm -f "$$out" "$$err"' EXIT; \
	for f in $(FAST_REGRESSION_EXPECTED); do \
		name=$$(basename "$$f" .txt); \
		timeout 60 ./target/release/pith run "tests/cases/$$name.pith" >"$$out" 2>"$$err"; rc=$$?; \
		expected=$$(cat "$$f"); \
		if [ "$$(cat "$$out")" = "$$expected" ]; then \
			pass=$$((pass+1)); \
			echo "ok   $$name"; \
		else \
			echo "FAIL $$name"; \
			fail=$$((fail+1)); \
			$(EXPLAIN_CASE_FAILURE) "$$f" "$$out" "$$err" "$$rc"; \
		fi; \
	done; \
	for name in $(SLOW_NATIVE_REGRESSIONS); do \
		expected_file="tests/expected/$$name.txt"; \
		if [ ! -f "$$expected_file" ]; then \
			echo "FAIL $$name (missing $$expected_file)"; \
			fail=$$((fail+1)); \
			continue; \
		fi; \
		if timeout 120 ./target/release/pith build "tests/cases/$$name.pith" >"$$out" 2>"$$err"; then \
			timeout 15 "./tests/cases/$$name" >"$$out" 2>"$$err"; rc=$$?; \
			expected=$$(cat "$$expected_file"); \
			if [ "$$(cat "$$out")" = "$$expected" ]; then \
				pass=$$((pass+1)); \
				echo "ok   $$name"; \
			else \
				echo "FAIL $$name"; \
				fail=$$((fail+1)); \
				$(EXPLAIN_CASE_FAILURE) "$$expected_file" "$$out" "$$err" "$$rc"; \
			fi; \
		else \
			echo "FAIL $$name (build)"; \
			fail=$$((fail+1)); \
			head -n 60 "$$err" | sed -e 's/^/  /'; \
		fi; \
	done; \
	echo "$$pass passed, $$fail failed"; \
	if [ $$fail -gt 0 ]; then exit 1; fi; \
	echo "all regression cases passed"

run-regressions-self: self-host run-regressions-self-only

run-regressions-self-only:
	@echo "--- regression cases (self-hosted compiler) ---"
	@pass=0; fail=0; \
	out=$$(mktemp); err=$$(mktemp); trap 'rm -f "$$out" "$$err"' EXIT; \
	for f in $(REGRESSION_EXPECTED); do \
		name=$$(basename "$$f" .txt); \
		timeout 60 ./compiler/pith_main run "tests/cases/$$name.pith" >"$$out" 2>"$$err"; rc=$$?; \
		expected=$$(cat "$$f"); \
		if [ "$$(cat "$$out")" = "$$expected" ]; then \
			pass=$$((pass+1)); \
			echo "ok   $$name"; \
		else \
			echo "FAIL $$name"; \
			fail=$$((fail+1)); \
			$(EXPLAIN_CASE_FAILURE) "$$f" "$$out" "$$err" "$$rc"; \
		fi; \
	done; \
	echo "$$pass passed, $$fail failed"; \
	if [ $$fail -gt 0 ]; then exit 1; fi; \
	echo "all self-hosted regression cases passed"

test-std-self: self-host self-host-ir-driver test-std-self-only

test-std-self-only:
	@echo "--- colocated std tests (self-hosted compiler) ---"
	@pass=0; fail=0; \
	files=$$(find std -name '*.pith' -print | sort); \
	for f in $$files; do \
		if ! grep -q '^[[:space:]]*test "' "$$f"; then \
			continue; \
		fi; \
		if timeout 60 ./compiler/pith_main test "$$f" >/tmp/pith-test-out 2>&1; then \
			pass=$$((pass+1)); \
			echo "ok   $$f"; \
		else \
			echo "FAIL $$f"; \
			cat /tmp/pith-test-out; \
			fail=$$((fail+1)); \
		fi; \
	done; \
	echo "$$pass passed, $$fail failed"; \
	if [ $$fail -gt 0 ]; then exit 1; fi

test-self-host-only:
	@echo "--- colocated self-host tests ---"
	@pass=0; fail=0; \
	files=$$(find compiler -name '*.pith' -print | sort); \
	for f in $$files; do \
		if ! grep -q '^[[:space:]]*test "' "$$f"; then \
			continue; \
		fi; \
		if timeout 60 ./compiler/pith_main test "$$f" >/tmp/pith-test-out 2>&1; then \
			pass=$$((pass+1)); \
			echo "ok   $$f"; \
		else \
			echo "FAIL $$f"; \
			cat /tmp/pith-test-out; \
			fail=$$((fail+1)); \
		fi; \
	done; \
	echo "$$pass passed, $$fail failed"; \
	if [ $$fail -gt 0 ]; then exit 1; fi

test-fast-self: self-host self-host-ir-driver
	@$(MAKE) --no-print-directory test-std-self-only
	@$(MAKE) --no-print-directory test-self-host-only
	@$(MAKE) --no-print-directory run-regressions-self-only

# colocated live database tests, run through the test harness. each test skips
# when its server is unreachable, so this target stays green with or without a
# running postgres/mysql/redis — it verifies behavior where the servers exist.
db-live-tests: build
	@echo "--- live database tests (test harness) ---"
	@fail=0; \
	for name in $(DB_LIVE_CASES); do \
		if ! ./target/release/pith test "tests/live/$$name.pith"; then \
			fail=1; \
		fi; \
	done; \
	if [ $$fail -ne 0 ]; then exit 1; fi; \
	echo "all live database tests passed"

run-live-websocket-tests: build
	@echo "--- live smoke tests (Cranelift backend) ---"
	@pass=0; fail=0; \
	for name in $(LIVE_WEBSOCKET_CASES); do \
		expected_file="tests/live/expected/$$name.txt"; \
		if timeout 120 ./target/release/pith build "tests/live/$$name.pith" >/dev/null 2>/dev/null; then \
			actual=$$(timeout 15 "./tests/live/$$name" 2>/dev/null); \
			expected=$$(cat "$$expected_file"); \
			if [ "$$actual" = "$$expected" ]; then \
				pass=$$((pass+1)); \
				echo "ok   $$name"; \
			else \
				echo "FAIL $$name"; \
				fail=$$((fail+1)); \
			fi; \
		else \
			echo "FAIL $$name"; \
			fail=$$((fail+1)); \
		fi; \
	done; \
	echo "$$pass passed, $$fail failed"; \
	if [ $$fail -gt 0 ]; then exit 1; fi; \
	echo "all live smoke tests passed"

run-live-websocket-tests-self-only:
	@echo "--- live smoke tests (self-hosted compiler) ---"
	@pass=0; fail=0; \
	for name in $(LIVE_WEBSOCKET_CASES); do \
		expected_file="tests/live/expected/$$name.txt"; \
		if timeout 120 ./compiler/pith_main build "tests/live/$$name.pith" >/dev/null 2>/dev/null; then \
			actual=$$(timeout 15 "./tests/live/$$name" 2>/dev/null); \
			expected=$$(cat "$$expected_file"); \
			if [ "$$actual" = "$$expected" ]; then \
				pass=$$((pass+1)); \
				echo "ok   $$name"; \
			else \
				echo "FAIL $$name"; \
				fail=$$((fail+1)); \
			fi; \
		else \
			echo "FAIL $$name"; \
			fail=$$((fail+1)); \
		fi; \
	done; \
	echo "$$pass passed, $$fail failed"; \
	if [ $$fail -gt 0 ]; then exit 1; fi; \
	echo "all self-hosted live smoke tests passed"

parity-examples: self-host parity-examples-only

parity-examples-only:
	@echo "--- native vs self-host parity examples ---"
	@pass=0; fail=0; \
	for name in $(PARITY_EXAMPLES); do \
		expected_file="examples/expected/$$name.txt"; \
		if [ ! -f "$$expected_file" ]; then \
			echo "FAIL $$name (missing $$expected_file)"; \
			fail=$$((fail+1)); \
			continue; \
		fi; \
		native=$$(timeout 15 ./target/release/pith run "examples/$$name.pith" 2>/dev/null); \
		self_host=$$(timeout 15 ./compiler/pith_main run "examples/$$name.pith" 2>/dev/null); \
		expected=$$(cat "$$expected_file"); \
		if [ "$$native" = "$$self_host" ] && [ "$$native" = "$$expected" ]; then \
			pass=$$((pass+1)); \
			echo "ok   $$name"; \
		else \
			echo "FAIL $$name"; \
			if [ "$$native" != "$$self_host" ]; then \
				echo "native/self-host mismatch"; \
			else \
				echo "output mismatch vs expected"; \
			fi; \
			fail=$$((fail+1)); \
		fi; \
	done; \
	echo "$$pass passed, $$fail failed"; \
	if [ $$fail -gt 0 ]; then exit 1; fi; \
	echo "all parity examples passed"

status-audit:
	@echo "examples: $$(find examples -maxdepth 1 -name '*.pith' | wc -l)"
	@echo "deterministic snapshots: $$(find examples/expected -name '*.txt' | wc -l)"
	@echo "regression snapshots: $$(find tests/expected -name '*.txt' | wc -l)"
	@echo "std modules: $$(find std -name '*.pith' | wc -l)"
	@echo "compiler pith lines (library code): $$(git ls-files 'compiler/*.pith' | xargs awk -f tools/loc.awk)"
	@echo "compiler pith lines (test blocks): $$(git ls-files 'compiler/*.pith' | xargs awk -v want=test -f tools/loc.awk)"
	@echo "llvm backend pith lines: $$(git ls-files 'backend/*.pith' | xargs awk -f tools/loc.awk)"
	@echo "std pith lines (library code): $$(git ls-files 'std/*.pith' | xargs awk -f tools/loc.awk)"
	@echo "std pith lines (test blocks): $$(git ls-files 'std/*.pith' | xargs awk -v want=test -f tools/loc.awk)"
	@echo "tracked rust lines (library code): $$(git ls-files 'backend/*.rs' 'runtime/*.rs' 'cli/*.rs' | xargs awk -f tools/loc-rs.awk)"
	@echo "tracked rust lines (test modules): $$(git ls-files 'backend/*.rs' 'runtime/*.rs' 'cli/*.rs' | xargs awk -v want=test -f tools/loc-rs.awk)"
	@echo "example .to_string() sites: $$(rg -o '\.to_string\(' examples -g '*.pith' | wc -l)"
	@echo "example manual length loops: $$(rg 'while .*< .*\.len\(\)' examples -g '*.pith' | wc -l)"

check-parse-invalid: build check-parse-invalid-only

check-parse-invalid-only:
	@echo "--- invalid parse examples (parser diagnostics) ---"
	@pass=0; fail=0; \
	for f in $(PARSE_INVALID_EXAMPLES); do \
		name=$$(basename "$$f" .pith); \
		expected_file="tests/invalid_parse/expected/$$name.codes"; \
		if [ ! -f "$$expected_file" ]; then \
			echo "FAIL $$name (missing $$expected_file)"; \
			fail=$$((fail+1)); \
			continue; \
		fi; \
		set +e; \
		output=$$(timeout 15 ./target/release/pith parse "$$f" 2>&1); \
		status=$$?; \
		set -e; \
		if [ $$status -eq 0 ]; then \
			echo "FAIL $$name (unexpected success)"; \
			fail=$$((fail+1)); \
			continue; \
		fi; \
		actual=$$(printf "%s\n" "$$output" | grep -o 'E[0-9][0-9][0-9]' | sort -u || true); \
		expected=$$(sort "$$expected_file"); \
		if [ "$$actual" = "$$expected" ]; then \
			pass=$$((pass+1)); \
			echo "ok   $$name"; \
		else \
			echo "FAIL $$name"; \
			echo "expected:"; \
			printf "%s\n" "$$expected"; \
			echo "actual:"; \
			printf "%s\n" "$$actual"; \
			fail=$$((fail+1)); \
		fi; \
	done; \
	echo "$$pass passed, $$fail failed"; \
	if [ $$fail -gt 0 ]; then exit 1; fi; \
	echo "all invalid parse examples passed"

check-parse-invalid-self-host: self-host check-parse-invalid-self-host-only

check-parse-invalid-self-host-only:
	@echo "--- invalid parse examples (self-hosted parser diagnostics) ---"
	@pass=0; fail=0; \
	for f in $(PARSE_INVALID_EXAMPLES); do \
		name=$$(basename "$$f" .pith); \
		expected_file="tests/invalid_parse/expected/$$name.codes"; \
		if [ ! -f "$$expected_file" ]; then \
			echo "FAIL $$name (missing $$expected_file)"; \
			fail=$$((fail+1)); \
			continue; \
		fi; \
		set +e; \
		output=$$(timeout 15 ./compiler/pith_main parse "$$f" 2>&1); \
		status=$$?; \
		set -e; \
		if [ $$status -eq 0 ]; then \
			echo "FAIL $$name (unexpected success)"; \
			fail=$$((fail+1)); \
			continue; \
		fi; \
		actual=$$(printf "%s\n" "$$output" | grep -o 'E[0-9][0-9][0-9]' | sort -u || true); \
		expected=$$(sort "$$expected_file"); \
		if [ "$$actual" = "$$expected" ]; then \
			pass=$$((pass+1)); \
			echo "ok   $$name"; \
		else \
			echo "FAIL $$name"; \
			echo "expected:"; \
			printf "%s\n" "$$expected"; \
			echo "actual:"; \
			printf "%s\n" "$$actual"; \
			fail=$$((fail+1)); \
		fi; \
	done; \
	echo "$$pass passed, $$fail failed"; \
	if [ $$fail -gt 0 ]; then exit 1; fi; \
	echo "all self-host invalid parse examples passed"

check-invalid: build check-invalid-only

check-invalid-only:
	@echo "--- invalid examples (checker diagnostics) ---"
	@pass=0; fail=0; \
	for f in $(INVALID_EXAMPLES); do \
		name=$$(basename "$$f" .pith); \
		expected_file="tests/invalid/expected/$$name.codes"; \
		if [ ! -f "$$expected_file" ]; then \
			echo "FAIL $$name (missing $$expected_file)"; \
			fail=$$((fail+1)); \
			continue; \
		fi; \
		set +e; \
		output=$$(timeout 15 ./target/release/pith check "$$f" 2>&1); \
		status=$$?; \
		set -e; \
		if [ $$status -eq 0 ]; then \
			echo "FAIL $$name (unexpected success)"; \
			fail=$$((fail+1)); \
			continue; \
		fi; \
		actual=$$(printf "%s\n" "$$output" | grep -o 'E[0-9][0-9][0-9]' | sort -u || true); \
		expected=$$(sort "$$expected_file"); \
		if [ "$$actual" = "$$expected" ]; then \
			pass=$$((pass+1)); \
			echo "ok   $$name"; \
		else \
			echo "FAIL $$name"; \
			echo "expected:"; \
			printf "%s\n" "$$expected"; \
			echo "actual:"; \
			printf "%s\n" "$$actual"; \
			fail=$$((fail+1)); \
		fi; \
	done; \
	echo "$$pass passed, $$fail failed"; \
	if [ $$fail -gt 0 ]; then exit 1; fi; \
	echo "all invalid examples passed"

check-invalid-self-host: self-host check-invalid-self-host-only

check-invalid-self-host-only:
	@echo "--- invalid examples (self-hosted checker diagnostics) ---"
	@pass=0; fail=0; \
	for f in $(INVALID_EXAMPLES); do \
		name=$$(basename "$$f" .pith); \
		expected_file="tests/invalid/expected/$$name.codes"; \
		if [ ! -f "$$expected_file" ]; then \
			echo "FAIL $$name (missing $$expected_file)"; \
			fail=$$((fail+1)); \
			continue; \
		fi; \
		set +e; \
		output=$$(timeout 15 ./compiler/pith_main check "$$f" 2>&1); \
		status=$$?; \
		set -e; \
		if [ $$status -eq 0 ]; then \
			echo "FAIL $$name (unexpected success)"; \
			fail=$$((fail+1)); \
			continue; \
		fi; \
		actual=$$(printf "%s\n" "$$output" | grep -o 'E[0-9][0-9][0-9]' | sort -u || true); \
		expected=$$(sort "$$expected_file"); \
		if [ "$$actual" = "$$expected" ]; then \
			pass=$$((pass+1)); \
			echo "ok   $$name"; \
		else \
			echo "FAIL $$name"; \
			echo "expected:"; \
			printf "%s\n" "$$expected"; \
			echo "actual:"; \
			printf "%s\n" "$$actual"; \
			fail=$$((fail+1)); \
		fi; \
	done; \
	echo "$$pass passed, $$fail failed"; \
	if [ $$fail -gt 0 ]; then exit 1; fi; \
	echo "all self-host invalid examples passed"

# --- stdlib reference site ---
# builds the doc extractor and renders docs/site/index.html from the
# comments in std/. regenerate whenever a pub item's docs change.

docsite:
	@./target/release/pith build tools/docsite/docsite.pith > /dev/null
	@./tools/docsite/docsite . docs/site

# --- docsite golden check ---
# runs the extractor over a fixture stdlib and diffs the markup. the fixture
# ships its own minimal assets so the golden pins generated html rather than
# the real stylesheet, which would churn on every design change.

docsite-check:
	@echo "--- docsite golden check ---"
	@./target/release/pith build tools/docsite/docsite.pith > /dev/null
	@tmpdir=$$(mktemp -d /tmp/pith-docsite-XXXXXX); \
	trap 'rm -rf "$$tmpdir"' EXIT; \
	./tools/docsite/docsite tools/docsite/sample "$$tmpdir" tools/docsite/sample/assets > /dev/null; \
	diff -u tools/docsite/expected/index.html "$$tmpdir/index.html" && \
	echo "docsite output matches golden files"

# --- doc examples check ---
# type checks every ```pith block in README.md, docs/*.md, docs/book/*.md and skills/pith/SKILL.md
# with the self-hosted compiler, so a renamed function or a changed signature fails
# here rather than in a reader's editor. compiler/doc_examples.pith says how
# a fragment is read; a block marked ```pith no-check is skipped. the book's
# running program, examples/lookout, is checked and tested here too.

doc-examples-check:
	@echo "--- doc examples check ---"
	@./compiler/pith_main doc --check README.md docs/*.md docs/book/*.md skills/pith/SKILL.md
	@./target/release/pith test examples/lookout/sites.pith
	@./target/release/pith test examples/lookout/checks.pith
	@./compiler/pith_main check examples/lookout/main.pith
	@./compiler/pith_main check examples/lookout/fake_sites.pith

# --- sitegen golden check ---
# builds the dogfood site generator, runs it over the sample site, and
# diffs the outputs that pin the whole pipeline

sitegen-check:
	@echo "--- sitegen golden check ---"
	@./target/release/pith build tools/sitegen/sitegen.pith > /dev/null
	@tmpdir=$$(mktemp -d /tmp/pith-sitegen-XXXXXX); \
	trap 'rm -rf "$$tmpdir"' EXIT; \
	./tools/sitegen/sitegen tools/sitegen/sample "$$tmpdir" > /dev/null; \
	diff -u tools/sitegen/expected/index.html "$$tmpdir/index.html" && \
	diff -u tools/sitegen/expected/feed.json "$$tmpdir/feed.json" && \
	diff -u tools/sitegen/expected/post-hello-world.html "$$tmpdir/posts/hello-world.html" && \
	diff -u tools/sitegen/expected/post-on-ownership.html "$$tmpdir/posts/on-ownership.html" && \
	diff -u tools/sitegen/expected/tag-memory.html "$$tmpdir/tags/memory.html" && \
	echo "sitegen output matches golden files"

# --- lsp golden check ---
# replays the json-rpc transcript cases through `pith_main lsp` with
# debouncing disabled and diffs the response bodies against golden files

lsp-check: build self-host
	@$(MAKE) --no-print-directory lsp-check-only

lsp-check-only:
	@echo "--- lsp golden check ---"
	@./tooling/lsp_check.sh

# --- compiler input limits check ---
# generates pathological inputs (deep nesting, long operator chains, huge
# and invalid utf-8 files) and checks that each one fails fast with its
# diagnostic or, inside the limits, compiles and runs, all under an 8 MiB
# stack. the limits are listed in SECURITY.md.

input-limits-check: build self-host self-host-ir-driver
	@$(MAKE) --no-print-directory input-limits-check-only

input-limits-check-only:
	@echo "--- compiler input limits check ---"
	@./tooling/input_limits_check.sh

# --- diagnostic position golden check ---
# checks the cases under tests/diagnostics/ and diffs the whole rendering,
# caret line included, against the frozen expectation. the invalid-example
# gates compare the set of error codes a file produces, so a caret that
# moves to the wrong token passes every one of them and fails here.

diag-check: build self-host self-host-ir-driver
	@$(MAKE) --no-print-directory diag-check-only

diag-check-only:
	@echo "--- diagnostic position golden check ---"
	@./tooling/diag_check.sh

# --- library bodies check ---
# a build parses and checks the body of a std function only when the program reaches it. this
# compiles programs against a copy of std with modules that are made for the test: every way to
# reach a function, errors in bodies, and what `pith check` says about them.

library-bodies-check: build self-host self-host-ir-driver
	@$(MAKE) --no-print-directory library-bodies-check-only

library-bodies-check-only:
	@echo "--- library bodies check ---"
	@./tooling/library_bodies_check.sh

# --- logscan golden check ---
# builds the log analyzer, runs it over the sample log both plain and
# gzipped, and diffs the report and csv export

logscan-check:
	@echo "--- logscan golden check ---"
	@./target/release/pith build tools/logscan/logscan.pith > /dev/null
	@tmpdir=$$(mktemp -d /tmp/pith-logscan-XXXXXX); \
	trap 'rm -rf "$$tmpdir"' EXIT; \
	./tools/logscan/logscan tools/logscan/sample/access.log "$$tmpdir/paths.csv" | grep -v "^csv written" > "$$tmpdir/report.txt"; \
	diff -u tools/logscan/expected/report.txt "$$tmpdir/report.txt" && \
	diff -u tools/logscan/expected/paths.csv "$$tmpdir/paths.csv" && \
	gzip -c tools/logscan/sample/access.log > "$$tmpdir/sys.gz" && \
	./tools/logscan/logscan "$$tmpdir/sys.gz" | grep -v "^csv written" > "$$tmpdir/report_gz.txt" && \
	diff -u tools/logscan/expected/report.txt "$$tmpdir/report_gz.txt" && \
	echo "logscan output matches golden files"

# --- apic golden check ---
# builds the json api client and its fixture server, runs the client
# against the live server, and diffs the outputs

apic-check:
	@echo "--- apic golden check ---"
	@./target/release/pith build tools/apic/apic.pith > /dev/null
	@./target/release/pith build tools/apic/fixture_server.pith > /dev/null
	@tmpdir=$$(mktemp -d /tmp/pith-apic-XXXXXX); \
	trap 'rm -rf "$$tmpdir"' EXIT; \
	./tools/apic/fixture_server 8047 3 & \
	server_pid=$$!; \
	sleep 1; \
	./tools/apic/apic localhost:8047/item?id=7 --extract name > "$$tmpdir/extract.txt"; \
	./tools/apic/apic localhost:8047/item?id=7 --pretty > "$$tmpdir/pretty.txt"; \
	./tools/apic/apic localhost:8047/echo --post '{"ping":1}' --extract received.ping > "$$tmpdir/post.txt"; \
	wait $$server_pid; \
	diff -u tools/apic/expected/extract.txt "$$tmpdir/extract.txt" && \
	diff -u tools/apic/expected/pretty.txt "$$tmpdir/pretty.txt" && \
	diff -u tools/apic/expected/post.txt "$$tmpdir/post.txt" && \
	echo "apic output matches golden files"

# --- parq golden check ---
# builds the parallel task runner and diffs its report; the
# workers-used line depends on scheduling and is excluded

parq-check:
	@echo "--- parq golden check ---"
	@./target/release/pith build tools/parq/parq.pith > /dev/null
	@tmpdir=$$(mktemp -d /tmp/pith-parq-XXXXXX); \
	trap 'rm -rf "$$tmpdir"' EXIT; \
	./tools/parq/parq tools/parq/sample/jobs.txt 4 | grep -v "^workers used" > "$$tmpdir/report.txt"; \
	diff -u tools/parq/expected/report.txt "$$tmpdir/report.txt" && \
	./tools/parq/parq tools/parq/sample/jobs.txt 1 | grep -v "^workers used" > "$$tmpdir/report1.txt"; \
	diff -u tools/parq/expected/report.txt "$$tmpdir/report1.txt" && \
	echo "parq output matches golden files"

# --- protogen golden check ---
# builds the proto3 code generator, regenerates the sample module and checks it
# is byte-for-byte the committed one (determinism), runs the generated code's
# round-trip and wire-vector tests, and valgrinds a driver over encode/decode

protogen-check:
	@echo "--- protogen golden check ---"
	@./target/release/pith build tools/protogen/protogen.pith > /dev/null
	@tmpdir=$$(mktemp -d /tmp/pith-protogen-XXXXXX); \
	trap 'rm -rf "$$tmpdir"' EXIT; \
	./tools/protogen/protogen tools/protogen/sample.proto "$$tmpdir/sample_gen.pith" > /dev/null; \
	diff -u tools/protogen/sample_gen.pith "$$tmpdir/sample_gen.pith" && \
	./target/release/pith test tools/protogen/protogen_test.pith && \
	if command -v valgrind > /dev/null; then \
		./target/release/pith build tools/protogen/protogen_memcheck.pith > /dev/null; \
		PITH_STRUCT_FREELIST=0 $(MEMCHECK_VALGRIND) ./tools/protogen/protogen_memcheck > /dev/null && \
		echo "protogen output matches golden, tests pass, valgrind clean"; \
	else \
		echo "protogen output matches golden and tests pass (valgrind absent)"; \
	fi

# --- purl check ---
# builds purl and its multi-protocol fixture server, runs purl's unit tests,
# and runs the end-to-end HTTP/1.1, TLS, mTLS, HTTP/2, proxy, and file:// suite

purl-check:
	@echo "--- purl unit and integration check ---"
	@./target/release/pith test tools/purl/purl_test.pith
	@./target/release/pith build tools/purl/purl.pith > /dev/null
	@./target/release/pith build tools/purl/fixture_server.pith > /dev/null
	@sh tools/purl/run_integration.sh ./tools/purl/purl ./tools/purl/fixture_server

# --- standalone CLI tools check ---
# builds and runs the count-checked unit tests for pgrep, pjq, pawk, pfd, and pdu
cli-tools-check:
	@echo "--- standalone CLI tools check (pgrep, pjq, pawk, pfd, pdu) ---"
	@PITH_COUNT_CHECK=1 ./target/release/pith test tools/pgrep/pgrep_test.pith
	@PITH_COUNT_CHECK=1 ./target/release/pith test tools/pjq/pjq_test.pith
	@PITH_COUNT_CHECK=1 ./target/release/pith test tools/pawk/pawk_test.pith
	@PITH_COUNT_CHECK=1 ./target/release/pith test tools/pfd/pfd_test.pith
	@PITH_COUNT_CHECK=1 ./target/release/pith test tools/pdu/pdu_test.pith

# the ci gate: a fixed seed over both generated programs and mutated
# corpus cases, deterministic and green. it asserts the frontend never
# crashes, exits silent, or drops a valid program. the two silent-input
# gaps the mutation half first surfaced are now fixed (E243 for stray
# characters, E247 for missing modules), so the mutation half joins the
# gate. use `make fuzz` for a wider, longer search.
fuzz-check: build
	@echo "--- fuzz check (generated + mutated corpus, deterministic) ---"
	@./target/release/pith build tools/fuzz/fuzz.pith > /dev/null
	@./tools/fuzz/fuzz --count 120 --build-every 8
	@echo "--- tls/x509 parser fuzz (mutated real inputs, deterministic) ---"
	@./target/release/pith build tools/fuzz-tls/fuzz_tls.pith > /dev/null
	@./tools/fuzz-tls/fuzz_tls --count 400 --seed 1
	@echo "--- sharing rules fuzz (the same program in several forms) ---"
	@./target/release/pith build tools/fuzz-sharing/fuzz_sharing.pith > /dev/null
	@./tools/fuzz-sharing/fuzz_sharing --forms --count 1000

# the llvm backend (PITH_BACKEND=llvm) under the suites the default one runs,
# and random loops built with both.
llvm-check: build self-host-ir-driver
	@bash tooling/llvm_check.sh

# calls between a program and a C library that is compiled for the check. llvm-check runs
# it too.
c-library-check: build self-host-ir-driver
	@bash tooling/c_library_check.sh cranelift llvm

# the unit tests of the llvm backend, the count checker and the ir reader.
backend-tests: build self-host-ir-driver
	@bash tooling/backend_tests.sh

# open-ended fuzzing: generated + corpus mutation. pass --count / --seed
# to explore. known findings live in the bulletproof plan; use this to
# hunt for new silent seams.
fuzz: build
	@./target/release/pith build tools/fuzz/fuzz.pith > /dev/null
	@./tools/fuzz/fuzz --count 300 --build-every 5

# the std parsers that read untrusted bytes (http/1.1, http/2, websocket,
# yaml, toml, json, protobuf, compression, archives, regex, glob) under crash
# and hang oracles: a fixed slice of small mutated inputs per target. see
# tools/fuzz-surfaces/README.md.
fuzz-surfaces-check: build
	@echo "--- parser surface fuzz (small inputs, deterministic) ---"
	@./tools/fuzz-surfaces/run.sh --count 300 --seed 1 --out $${FUZZ_OUT:-/tmp/fuzz-surfaces-check-$$$$}

# the nightly run: every target for FUZZ_MINUTES with the time, rss and
# read-budget oracles on as well. findings are reported, not failed on.
FUZZ_MINUTES ?= 20
fuzz-surfaces: build
	@./tools/fuzz-surfaces/run.sh --minutes $(FUZZ_MINUTES) --jobs 4 --out $${FUZZ_OUT:-/tmp/fuzz-surfaces}

# random programs that share a value between two tasks. what the compiler
# accepts runs under the thread sanitizer, and a report is a hole in the rules
# against data races. a fixed slice of seeds: the nightly tsan job runs it. see
# tools/fuzz-sharing/README.md.
SHARING_FUZZ = ./target/release/pith build tools/fuzz-sharing/fuzz_sharing.pith > /dev/null && \
	bash tooling/sanitize.sh tsan setup > /dev/null && ./tools/fuzz-sharing/fuzz_sharing

fuzz-sharing-check: build
	@echo "--- sharing rules fuzz (under the thread sanitizer, deterministic) ---"
	@$(SHARING_FUZZ) --count 2500

# the long run, for FUZZ_MINUTES from FUZZ_SEED on.
FUZZ_SEED ?= 100000
fuzz-sharing: build
	@$(SHARING_FUZZ) --minutes $(FUZZ_MINUTES) --seed $(FUZZ_SEED)

# the runtime's libFuzzer targets still compile. fuzz/runtime/run.sh runs them.
fuzz-runtime-check:
	@echo "--- runtime fuzz targets compile ---"
	@cd fuzz/runtime && cargo check --bins --target-dir $(CURDIR)/target/fuzz-runtime-check

# the typed-program gate: pithgen builds well-typed programs and asserts
# every one checks, builds, and runs to its final marker — checked means
# buildable means runnable. the seed range is fixed and known clean, so
# any finding is a regression in the checker, the emitter, or the
# runtime's ownership paths. use tools/pithgen directly for open-ended
# hunts and wider ranges.
pithgen-check: build self-host self-host-ir-driver count-checker
	@echo "--- pithgen check (typed programs, fixed seeds, deterministic) ---"
	@for f in $$(grep -l '^test "' tools/pithgen/*.pith); do ./target/release/pith test $$f > /dev/null || exit 1; done
	@./target/release/pith build tools/pithgen/pithgen.pith > /dev/null
	@rm -rf .pith-build/pithgen-check
	@tools/pithgen/pithgen run --seeds 0..150 \
		--pith ./target/release/pith --out "$(CURDIR)/.pith-build/pithgen-check" \
		--fail-on-findings

# the memory-safety hunt: the same typed programs, but every built binary runs
# across the freelist-on/off and green-on/off matrix with an asan-built
# runtime, so a stale read surfaces as a sanitizer report (the known-benign
# cstring header probe aside), a crash, or a divergence between the settings.
# PITHGEN_CC names a linker wrapper that adds the sanitizer runtime and
# PITHGEN_RUNTIME_LIB an asan-built libpith_runtime.a (see
# tools/pithgen/README.md); they reach the generated programs' builds as CC
# and PITH_RUNTIME_LIB. they have their own names because a plain CC or
# PITH_RUNTIME_LIB would also reach the prerequisite builds here and link the
# compiler itself against the asan runtime. this is not part of the
# deterministic gate; it needs the asan runtime and finds, not asserts.
# PITHGEN_SEEDS overrides the range (default a quick 0..200 smoke), and
# PITHGEN_FLAGS passes generation options (--shapes LIST).
pithgen-sanitize: build self-host self-host-ir-driver count-checker
	@echo "--- pithgen sanitize (asan matrix over freelist and green) ---"
	@test -n "$(PITHGEN_CC)" -a -n "$(PITHGEN_RUNTIME_LIB)" || { echo "set PITHGEN_CC to an asan linker wrapper and PITHGEN_RUNTIME_LIB to an asan-built libpith_runtime.a"; exit 2; }
	@./target/release/pith build tools/pithgen/pithgen.pith > /dev/null
	@rm -rf .pith-build/pithgen-sanitize
	@CC="$(PITHGEN_CC)" PITH_RUNTIME_LIB="$(PITHGEN_RUNTIME_LIB)" PITH_KEEP_SYMBOLS=1 \
		tools/pithgen/pithgen run \
		--sanitize --seeds $${PITHGEN_SEEDS:-0..200} $(PITHGEN_FLAGS) \
		--pith ./target/release/pith --out "$(CURDIR)/.pith-build/pithgen-sanitize"

# the leak hunt: each ownership shape runs in a loop, and a shape whose share
# of the peak resident set grows between a low and a high round count is a
# finding. plain toolchain; finds, not asserts. PITHGEN_SEEDS and
# PITHGEN_FLAGS as above.
pithgen-leak: build self-host self-host-ir-driver count-checker
	@echo "--- pithgen leak (ownership shapes in rounds, peak rss at two counts) ---"
	@./target/release/pith build tools/pithgen/pithgen.pith > /dev/null
	@rm -rf .pith-build/pithgen-leak
	@tools/pithgen/pithgen run \
		--leak --seeds $${PITHGEN_SEEDS:-0..100} $(PITHGEN_FLAGS) \
		--pith ./target/release/pith --out "$(CURDIR)/.pith-build/pithgen-leak"

# --- green-thread smoke test ---
# the green backend (PITH_GREEN=1) must produce byte-identical output to the
# os-thread backend (PITH_GREEN=0) on independent, non-coordinating tasks. this
# builds the fan-out/join smoke program once and compares the two runs.
#
# every green-* target below pins BOTH sides of the comparison explicitly. green
# is the default on linux, so a run that just says `pith run` is now the green
# side, and a differential that relied on the default for its reference would be
# comparing green against green and passing for free.
green-smoke: build
	@echo "--- green-thread smoke (byte-identical off vs on) ---"
	@off=$$(PITH_GREEN=0 ./target/release/pith run tests/green/smoke.pith 2>/dev/null); \
	on=$$(PITH_GREEN=1 ./target/release/pith run tests/green/smoke.pith 2>/dev/null); \
	if [ "$$off" = "$$on" ]; then \
		echo "ok   identical output: $$on"; \
	else \
		echo "FAIL output differs"; \
		echo "  os-thread: $$off"; \
		echo "  green:     $$on"; \
		exit 1; \
	fi

# --- green-thread threadlocal isolation test ---
# `threadlocal` module globals must be per-task under the green backend: one
# worker OS thread runs many tasks, so they must not share the worker's storage.
# each task reads a threadlocal (fresh 0), adds its id, and returns it — correct
# storage yields "bad 0" and output byte-identical to the os-thread backend.
# before P1b this failed green (tasks saw a sibling's leftover value).
green-threadlocal: build
	@echo "--- green-thread threadlocal isolation (byte-identical off vs on) ---"
	@off=$$(PITH_GREEN=0 ./target/release/pith run tests/green/threadlocal.pith 2>/dev/null); \
	on=$$(PITH_GREEN=1 ./target/release/pith run tests/green/threadlocal.pith 2>/dev/null); \
	if [ "$$off" = "$$on" ]; then \
		echo "ok   identical output: $$on"; \
	else \
		echo "FAIL output differs"; \
		echo "  os-thread: $$off"; \
		echo "  green:     $$on"; \
		exit 1; \
	fi

# --- green-thread channel coordination tests (P2) ---
# these two tasks are NOT independent: they coordinate through channels, so each
# blocks waiting on the other. we force a single worker (PITH_GREEN_WORKERS=1) so
# the pre-P2 "block the worker" behavior would deadlock outright — the first task
# to block parks the only worker and nothing else can run. P2 makes a would-block
# channel op yield the coroutine instead, so one worker cooperatively runs both
# tasks to completion. output must stay byte-identical to the os-thread backend.
green-pingpong: build
	@echo "--- green-thread channel ping-pong (byte-identical off vs on) ---"
	@off=$$(PITH_GREEN=0 ./target/release/pith run tests/green/pingpong.pith 2>/dev/null); \
	on=$$(PITH_GREEN=1 PITH_GREEN_WORKERS=1 ./target/release/pith run tests/green/pingpong.pith 2>/dev/null); \
	if [ "$$off" = "$$on" ]; then \
		echo "ok   identical output: $$on"; \
	else \
		echo "FAIL output differs"; \
		echo "  os-thread: $$off"; \
		echo "  green:     $$on"; \
		exit 1; \
	fi

green-producer-consumer: build
	@echo "--- green-thread producer/consumer (byte-identical off vs on) ---"
	@off=$$(PITH_GREEN=0 ./target/release/pith run tests/green/producer_consumer.pith 2>/dev/null); \
	on=$$(PITH_GREEN=1 PITH_GREEN_WORKERS=1 ./target/release/pith run tests/green/producer_consumer.pith 2>/dev/null); \
	if [ "$$off" = "$$on" ]; then \
		echo "ok   identical output: $$on"; \
	else \
		echo "FAIL output differs"; \
		echo "  os-thread: $$off"; \
		echo "  green:     $$on"; \
		exit 1; \
	fi

# --- green-thread blocking-primitive coordination tests (P2b) ---
# P2 made channel ops yield the green worker instead of parking it; P2b extends
# that to waitgroup, semaphore, and mutex. each of these programs coordinates
# green tasks through one of those primitives such that a would-block op must
# yield or the run deadlocks.
#
# waitgroup and mutex are pinned to a single worker (PITH_GREEN_WORKERS=1): a
# green task blocks on the primitive while it is the only worker, so the pre-P2b
# "park the worker" behavior would hang outright. P2b yields instead and the
# program completes with output byte-identical to the os-thread backend.
green-waitgroup: build
	@echo "--- green-thread waitgroup fan-out (byte-identical off vs on) ---"
	@off=$$(PITH_GREEN=0 ./target/release/pith run tests/green/waitgroup.pith 2>/dev/null); \
	on=$$(PITH_GREEN=1 PITH_GREEN_WORKERS=1 ./target/release/pith run tests/green/waitgroup.pith 2>/dev/null); \
	if [ "$$off" = "$$on" ]; then \
		echo "ok   identical output: $$on"; \
	else \
		echo "FAIL output differs"; \
		echo "  os-thread: $$off"; \
		echo "  green:     $$on"; \
		exit 1; \
	fi

green-mutex: build
	@echo "--- green-thread mutex shared-counter (byte-identical off vs on) ---"
	@off=$$(PITH_GREEN=0 ./target/release/pith run tests/green/mutex.pith 2>/dev/null); \
	on=$$(PITH_GREEN=1 PITH_GREEN_WORKERS=1 ./target/release/pith run tests/green/mutex.pith 2>/dev/null); \
	if [ "$$off" = "$$on" ]; then \
		echo "ok   identical output: $$on"; \
	else \
		echo "FAIL output differs"; \
		echo "  os-thread: $$off"; \
		echo "  green:     $$on"; \
		exit 1; \
	fi

# the semaphore contention only materializes with more than one worker (a single
# worker runs the tasks serially and never overlaps in the critical section), so
# this one runs at the default worker count. with permits < tasks the workers
# repeatedly block acquiring the permit, exercising the green acquire/release
# yield-and-wake path; the completion total must match the os-thread backend.
green-semaphore: build
	@echo "--- green-thread semaphore contention (byte-identical off vs on) ---"
	@off=$$(PITH_GREEN=0 ./target/release/pith run tests/green/semaphore.pith 2>/dev/null); \
	on=$$(PITH_GREEN=1 ./target/release/pith run tests/green/semaphore.pith 2>/dev/null); \
	if [ "$$off" = "$$on" ]; then \
		echo "ok   identical output: $$on"; \
	else \
		echo "FAIL output differs"; \
		echo "  os-thread: $$off"; \
		echo "  green:     $$on"; \
		exit 1; \
	fi

# --- green-thread barrier drain/release test ---
# several workers park on one channel while a coordinator drains their arrivals
# and then releases them. this is the shape that live-locked the single worker:
# a channel op woke every parked green task, not just the opposite role, so two
# workers parked on the release channel woke each other forever and starved the
# coordinator. it completed at two+ workers and on the os-thread backend, so we
# run it at BOTH a single worker and the default count — a regression here can
# only be caught at one worker.
green-barrier: build
	@echo "--- green-thread barrier drain/release (byte-identical off vs on, 1 and default workers) ---"
	@off=$$(PITH_GREEN=0 ./target/release/pith run tests/green/barrier.pith 2>/dev/null); \
	on1=$$(PITH_GREEN=1 PITH_GREEN_WORKERS=1 ./target/release/pith run tests/green/barrier.pith 2>/dev/null); \
	onN=$$(PITH_GREEN=1 ./target/release/pith run tests/green/barrier.pith 2>/dev/null); \
	if [ "$$off" = "$$on1" ] && [ "$$off" = "$$onN" ]; then \
		echo "ok   identical output at 1 and default workers: $$on1"; \
	else \
		echo "FAIL output differs"; \
		echo "  os-thread:        $$off"; \
		echo "  green 1 worker:   $$on1"; \
		echo "  green default:    $$onN"; \
		exit 1; \
	fi

# --- green-thread await fan-in test (P2c) ---
# a green coordinator task spawns K green children and awaits each. this is the
# case the P2/P2b work left as a follow-up: awaiting from inside a green task
# hard-parked the worker, so at a single worker the coordinator parks the only
# worker awaiting its first child and the child can never run — a deadlock. P2c
# makes await yield the coroutine instead, so one worker cooperatively runs the
# coordinator and its children to completion. we run at BOTH a single worker and
# the default count — the one-worker hang can only be caught at one worker.
green-await-fanin: build
	@echo "--- green-thread await fan-in (byte-identical off vs on, 1 and default workers) ---"
	@off=$$(PITH_GREEN=0 ./target/release/pith run tests/green/await_fanin.pith 2>/dev/null); \
	on1=$$(PITH_GREEN=1 PITH_GREEN_WORKERS=1 ./target/release/pith run tests/green/await_fanin.pith 2>/dev/null); \
	onN=$$(PITH_GREEN=1 ./target/release/pith run tests/green/await_fanin.pith 2>/dev/null); \
	if [ "$$off" = "$$on1" ] && [ "$$off" = "$$onN" ]; then \
		echo "ok   identical output at 1 and default workers: $$on1"; \
	else \
		echo "FAIL output differs"; \
		echo "  os-thread:        $$off"; \
		echo "  green 1 worker:   $$on1"; \
		echo "  green default:    $$onN"; \
		exit 1; \
	fi

# --- green-thread tcp echo (P3a: the epoll reactor) ---
# a green echo server and a green client run as spawned tasks over a real tcp
# socket. every socket op that would block — accept, connect, read, write —
# yields the green task to the epoll reactor instead of parking its worker OS
# thread. at a single worker the server and client share one worker, so the
# reactor must hand it back and forth between them; before P3a a would-block
# socket op parked the only worker and this deadlocked. we run it at BOTH one
# and the default worker count, since a reactor handoff regression only shows at
# one worker. the summary is input-determined, so it is byte-identical to the
# os-thread backend.
green-echo: build
	@echo "--- green-thread tcp echo (byte-identical off vs on, 1 and default workers) ---"
	@off=$$(PITH_GREEN=0 ./target/release/pith run tests/green/echo.pith 2>/dev/null); \
	on1=$$(PITH_GREEN=1 PITH_GREEN_WORKERS=1 ./target/release/pith run tests/green/echo.pith 2>/dev/null); \
	onN=$$(PITH_GREEN=1 ./target/release/pith run tests/green/echo.pith 2>/dev/null); \
	if [ "$$off" = "$$on1" ] && [ "$$off" = "$$onN" ]; then \
		echo "ok   identical output at 1 and default workers: $$on1"; \
	else \
		echo "FAIL output differs"; \
		echo "  os-thread:        $$off"; \
		echo "  green 1 worker:   $$on1"; \
		echo "  green default:    $$onN"; \
		exit 1; \
	fi

# --- green-thread cooperative preemption (P5: the safe-point + monitor) ---
# compute-only tasks spin in a tight loop with no yield point while N reporter
# tasks must each bump a shared counter. without safe-points a spinner holds its
# worker forever and the reporters never run, so the program hangs; the test
# spawns one spinner per worker the run could have, so that holds at any worker
# count. safe-points are emitted by default, so the green runs here need no flag:
# the monitor deschedules the overrunning spinner onto its worker's lowest-
# priority queue and the reporters run. the printed total is the fixed counter
# value, so all three runs are byte-identical. we run the green side at BOTH one
# and the default worker count.
#
# the last arm is the negative control. the same program built with
# PITH_GREEN_PREEMPT=0 must NOT finish, or this target has stopped covering what
# it exists for. it is pinned to one worker so the hang does not depend on how
# many cores the runner has, and every arm has a timeout so a regression fails
# the target instead of wedging the job.
# many tasks parked on the blocking pool at once must all be woken. the lost
# wake this guards against needs a lot of busy workers to show, so it runs at
# 32 whatever the host's core count, three times, each under a timeout.
green-pool-wake: build
	@echo "--- green-thread blocking-pool wakes (32 workers, 32 tasks reading files) ---"
	@for i in 1 2 3; do \
		out=$$($(TIMEOUT) 60 env PITH_GREEN=1 PITH_GREEN_WORKERS=32 ./target/release/pith run tests/green/pool_wake.pith 2>/dev/null); \
		if [ "$$out" != "reads: 320000" ]; then \
			echo "FAIL run $$i: expected 'reads: 320000', got '$$out' (a hang shows as empty)"; \
			exit 1; \
		fi; \
	done; \
	echo "ok   all reads completed in 3 runs"

green-starvation: build
	@echo "--- green-thread cooperative preemption (byte-identical off vs on, 1 and default workers) ---"
	@off=$$($(TIMEOUT) 60 env PITH_GREEN=0 ./target/release/pith run tests/green/starvation.pith 2>/dev/null); \
	on1=$$($(TIMEOUT) 60 env PITH_GREEN=1 PITH_GREEN_WORKERS=1 ./target/release/pith run tests/green/starvation.pith 2>/dev/null); \
	onN=$$($(TIMEOUT) 60 env PITH_GREEN=1 ./target/release/pith run tests/green/starvation.pith 2>/dev/null); \
	if [ "$$off" = "$$on1" ] && [ "$$off" = "$$onN" ] && [ -n "$$off" ]; then \
		echo "ok   identical output at 1 and default workers: $$on1"; \
	else \
		echo "FAIL output differs"; \
		echo "  os-thread:        $$off"; \
		echo "  green 1 worker:   $$on1"; \
		echo "  green default:    $$onN"; \
		exit 1; \
	fi
	@rc=0; $(TIMEOUT) 20 env PITH_GREEN_PREEMPT=0 PITH_GREEN=1 PITH_GREEN_WORKERS=1 \
		./target/release/pith run tests/green/starvation.pith >/dev/null 2>&1 || rc=$$?; \
	if [ "$$rc" = 124 ]; then \
		echo "ok   the same case does not finish when built PITH_GREEN_PREEMPT=0"; \
	else \
		echo "FAIL expected the no-safe-point build to hang (exit 124), got $$rc"; \
		exit 1; \
	fi

# --- green-thread wake affinity fairness ---
# waking a task onto the worker that woke it is a big win for a ping-pong pair,
# but the affinity slot holds exactly one task: a second same-worker wake
# displaces the first to the back of the fifo. without that displacement a hot
# pair keeps re-claiming the slot and any task queued behind it never runs, so at
# a single worker this hangs instead of printing. preemption cannot rescue it —
# each half of the pair re-parks long before it overruns its quantum.
green-pinned-fairness: build
	@echo "--- green-thread wake affinity fairness (byte-identical off vs on, 1 and default workers) ---"
	@off=$$(PITH_GREEN=0 ./target/release/pith run tests/green/pinned_fairness.pith 2>/dev/null); \
	on1=$$(PITH_GREEN=1 PITH_GREEN_WORKERS=1 ./target/release/pith run tests/green/pinned_fairness.pith 2>/dev/null); \
	onN=$$(PITH_GREEN=1 ./target/release/pith run tests/green/pinned_fairness.pith 2>/dev/null); \
	if [ "$$off" = "$$on1" ] && [ "$$off" = "$$onN" ]; then \
		echo "ok   identical output at 1 and default workers: $$(echo $$on1)"; \
	else \
		echo "FAIL output differs"; \
		echo "  os-thread:        $$off"; \
		echo "  green 1 worker:   $$on1"; \
		echo "  green default:    $$onN"; \
		exit 1; \
	fi

# --- green-thread preempted-task fairness ---
# a preempted task waits on its worker's deferred queue. a worker that never
# runs out of other work must still give that queue a turn, or the task waits
# forever: at a single worker this case then hangs instead of printing.
green-preempted-fairness: build
	@echo "--- green-thread preempted-task fairness (byte-identical off vs on, 1 and default workers) ---"
	@off=$$($(TIMEOUT) 60 env PITH_GREEN=0 ./target/release/pith run tests/green/preempted_fairness.pith 2>/dev/null); \
	on1=$$($(TIMEOUT) 60 env PITH_GREEN=1 PITH_GREEN_WORKERS=1 ./target/release/pith run tests/green/preempted_fairness.pith 2>/dev/null); \
	onN=$$($(TIMEOUT) 60 env PITH_GREEN=1 ./target/release/pith run tests/green/preempted_fairness.pith 2>/dev/null); \
	if [ "$$off" = "$$on1" ] && [ "$$off" = "$$onN" ] && [ -n "$$off" ]; then \
		echo "ok   identical output at 1 and default workers: $$on1"; \
	else \
		echo "FAIL output differs"; \
		echo "  os-thread:        $$off"; \
		echo "  green 1 worker:   $$on1"; \
		echo "  green default:    $$onN"; \
		exit 1; \
	fi

# --- green-thread fresh-task fairness ---
# a task that has never run waits on a local queue behind the woken tasks. a
# worker that never runs out of woken tasks must still give it a turn, or a new
# connection's handler never starts: at a single worker this case then hangs.
green-fresh-fairness: build
	@echo "--- green-thread fresh-task fairness (byte-identical off vs on, 1 and default workers) ---"
	@off=$$($(TIMEOUT) 60 env PITH_GREEN=0 ./target/release/pith run tests/green/fresh_fairness.pith 2>/dev/null); \
	on1=$$($(TIMEOUT) 60 env PITH_GREEN=1 PITH_GREEN_WORKERS=1 ./target/release/pith run tests/green/fresh_fairness.pith 2>/dev/null); \
	onN=$$($(TIMEOUT) 60 env PITH_GREEN=1 ./target/release/pith run tests/green/fresh_fairness.pith 2>/dev/null); \
	if [ "$$off" = "$$on1" ] && [ "$$off" = "$$onN" ] && [ -n "$$off" ]; then \
		echo "ok   identical output at 1 and default workers: $$on1"; \
	else \
		echo "FAIL output differs"; \
		echo "  os-thread:        $$off"; \
		echo "  green 1 worker:   $$on1"; \
		echo "  green default:    $$onN"; \
		exit 1; \
	fi

# --- green-thread fairness of short loops ---
# a loop with a few passes has no safe-point, so a task that runs only such loops
# relies on the ones ahead of them. a build without any has to say `false`, which
# shows that this case would notice a missing one.
green-short-loops: build
	@echo "--- green-thread fairness of short loops (byte-identical off vs on, 1 and default workers) ---"
	@off=$$($(TIMEOUT) 60 env PITH_GREEN=0 ./target/release/pith run tests/green/short_loops.pith 2>/dev/null); \
	on1=$$($(TIMEOUT) 60 env PITH_GREEN=1 PITH_GREEN_WORKERS=1 ./target/release/pith run tests/green/short_loops.pith 2>/dev/null); \
	onN=$$($(TIMEOUT) 60 env PITH_GREEN=1 ./target/release/pith run tests/green/short_loops.pith 2>/dev/null); \
	without=$$($(TIMEOUT) 60 env PITH_GREEN_PREEMPT=0 PITH_GREEN=1 PITH_GREEN_WORKERS=1 ./target/release/pith run tests/green/short_loops.pith 2>/dev/null); \
	if [ "$$off" = "$$on1" ] && [ "$$off" = "$$onN" ] && [ -n "$$off" ] && [ "$$without" = "$$(echo "$$off" | sed 's/true/false/g')" ]; then \
		echo "ok   identical output at 1 and default workers: $$on1"; \
	else \
		echo "FAIL output differs"; \
		echo "  os-thread:        $$off"; \
		echo "  green 1 worker:   $$on1"; \
		echo "  green default:    $$onN"; \
		echo "  no safe-points:   $$without"; \
		exit 1; \
	fi

# --- green-thread socket waits under the edge-triggered reactor ---
# a readiness wait on data that is already buffered, and a reader and a writer
# blocking on one socket. a missed edge shows as a 0 where the os-thread run
# prints a 1, or as a hang. the listeners are bound before any client runs, so
# unlike green-echo nothing races a sleep.
green-edge-waits: build
	@echo "--- green-thread edge-triggered socket waits (byte-identical off vs on, 1 and default workers) ---"
	@off=$$($(TIMEOUT) 60 env PITH_GREEN=0 ./target/release/pith run tests/green/edge_waits.pith 2>/dev/null); \
	on1=$$($(TIMEOUT) 60 env PITH_GREEN=1 PITH_GREEN_WORKERS=1 ./target/release/pith run tests/green/edge_waits.pith 2>/dev/null); \
	onN=$$($(TIMEOUT) 60 env PITH_GREEN=1 ./target/release/pith run tests/green/edge_waits.pith 2>/dev/null); \
	if [ "$$off" = "$$on1" ] && [ "$$off" = "$$onN" ] && [ -n "$$off" ]; then \
		echo "ok   identical output at 1 and default workers: $$on1"; \
	else \
		echo "FAIL output differs"; \
		echo "  os-thread:        $$off"; \
		echo "  green 1 worker:   $$on1"; \
		echo "  green default:    $$onN"; \
		exit 1; \
	fi

# --- lost wakes of a channel ---
# the corpus runs this case too, with fewer rounds. a lost wake is likelier with os
# threads, because the system can stop those anywhere.
green-channel-rounds: build
	@echo "--- channel wakes over many rounds (os threads, green with 1 and default workers) ---"
	@expected=$$(cat tests/expected/test_channel_rounds.txt); \
	for backend in "PITH_GREEN=0" "PITH_GREEN=1 PITH_GREEN_WORKERS=1" "PITH_GREEN=1"; do \
		found=$$($(TIMEOUT) 120 env CHANNEL_ROUNDS=400000 $$backend ./target/release/pith run tests/cases/test_channel_rounds.pith 2>/dev/null); \
		if [ "$$found" != "$$expected" ]; then echo "FAIL $$backend: $$found"; exit 1; fi; \
	done; \
	echo "ok   every round is over"

# --- errands ---
# test-std-self-only runs these tests too, with the default workers alone.
green-errands: build
	@echo "--- errands (os threads, green with 1 and default workers) ---"
	@for backend in "PITH_GREEN=0" "PITH_GREEN=1 PITH_GREEN_WORKERS=1" "PITH_GREEN=1"; do \
		found=$$($(TIMEOUT) 120 env $$backend ./target/release/pith test std/runtime/errand_test.pith 2>&1) || { echo "FAIL $$backend: $$found"; exit 1; }; \
	done; \
	echo "ok   every errand comes back"

# --- green-thread test suite ---
# the deterministic, bounded green-thread tests, gathered so ci can run them as
# one step. each compares PITH_GREEN=0 against PITH_GREEN=1 and must match
# byte-for-byte. green-echo is intentionally left out: it binds a
# fixed loopback port and races a sleep to let the server start, which is too
# flaky for a shared runner.
green-tests: green-smoke green-threadlocal green-pingpong green-producer-consumer green-waitgroup green-mutex green-semaphore green-barrier green-await-fanin green-starvation green-pinned-fairness green-preempted-fairness green-fresh-fairness green-short-loops green-pool-wake green-edge-waits green-channel-rounds green-errands
	@echo "all green-thread tests passed"

# --- full corpus under each backend ---
# the dedicated green-tests above prove the coordination primitives; these two
# targets prove the whole deterministic regression corpus produces the same
# output on either backend. the expected files are the fixed os-thread answers,
# so a run whose output drifts from its expected file is a correctness bug in
# that backend, not a timing artifact.
#
# both targets name their backend explicitly rather than leaning on the default.
# green is the default on linux and `make test` therefore already covers it at
# the default worker count, but that is a property of the host, not of the
# target: verify-green-corpus has to hold on a mac too, and the os-thread pass
# is the only coverage the PITH_GREEN=0 opt-out gets on a linux runner.
#
# green runs twice, at the default worker count and pinned to one worker, since
# a single-worker deadlock (the shape that turned up a read deadline bug) can
# only be caught at one worker. os threads have no such knob and run once.
#
# a case that legitimately differs under green (nondeterministic scheduling
# order that its expected output happens to encode) belongs in
# GREEN_CORPUS_EXCLUDE with a reason, not in a loosened compare.
GREEN_CORPUS_EXCLUDE :=
GREEN_CORPUS_EXPECTED := $(filter-out $(addprefix tests/expected/,$(addsuffix .txt,$(GREEN_CORPUS_EXCLUDE))),$(REGRESSION_EXPECTED))

verify-green-corpus: build verify-green-corpus-only

# the shared-count check (runtime/src/share.rs): the green corpus and
# the green-thread tests with PITH_RC_CHECK=1, which aborts a run the moment a
# task updates the plain counts of a struct another task built. a value that
# crossed to another task without being marked shared shows up here.
rc-check-only:
	@PITH_RC_CHECK=1 $(MAKE) --no-print-directory verify-green-corpus-only green-tests

build-corpus-bins-only:
	@if [ -z "$$PITH_CORPUS_BIN_DIR" ]; then echo "PITH_CORPUS_BIN_DIR must be set" >&2; exit 1; fi
	@bash tooling/corpus_build_once.sh "$$PITH_CORPUS_BIN_DIR" $(GREEN_CORPUS_EXPECTED)

verify-green-corpus-only:
	@echo "--- regression corpus under the green backend (default + 1 worker) ---"
	@pass=0; fail=0; skip=0; \
	tmpdir=$$(mktemp -d); out="$$tmpdir/out"; err="$$tmpdir/err"; trap 'rm -rf "$$tmpdir"' EXIT; \
	for f in $(GREEN_CORPUS_EXPECTED); do \
		name=$$(basename "$$f" .txt); \
		src="tests/cases/$$name.pith"; \
		[ -f "$$src" ] || { skip=$$((skip+1)); continue; }; \
		expected=$$(cat "$$f"); \
		if [ -n "$$PITH_CORPUS_BIN_DIR" ] && [ -x "$$PITH_CORPUS_BIN_DIR/$$name" ]; then \
			bin="$$PITH_CORPUS_BIN_DIR/$$name"; \
		else \
			bin="$$tmpdir/$$name"; \
			if ! timeout 120 ./target/release/pith build "$$src" -o "$$bin" >"$$out" 2>"$$err"; then \
				rc=$$?; \
				echo "FAIL $$name (green build)"; fail=$$((fail+1)); \
				$(EXPLAIN_CASE_FAILURE) "$$f" "$$out" "$$err" "$$rc"; \
				rm -f "$$bin"; \
				continue; \
			fi; \
		fi; \
		timeout 60 env PITH_GREEN=1 "$$bin" >"$$out" 2>"$$err"; rc=$$?; \
		if [ "$$(cat "$$out")" != "$$expected" ]; then \
			echo "FAIL $$name (green default workers)"; fail=$$((fail+1)); \
			$(EXPLAIN_CASE_FAILURE) "$$f" "$$out" "$$err" "$$rc"; \
			[ -n "$$PITH_CORPUS_BIN_DIR" ] || rm -f "$$bin"; \
			continue; \
		fi; \
		timeout 60 env PITH_GREEN=1 PITH_GREEN_WORKERS=1 "$$bin" >"$$out" 2>"$$err"; rc=$$?; \
		if [ "$$(cat "$$out")" != "$$expected" ]; then \
			echo "FAIL $$name (green 1 worker)"; fail=$$((fail+1)); \
			$(EXPLAIN_CASE_FAILURE) "$$f" "$$out" "$$err" "$$rc"; \
			[ -n "$$PITH_CORPUS_BIN_DIR" ] || rm -f "$$bin"; \
			continue; \
		fi; \
		[ -n "$$PITH_CORPUS_BIN_DIR" ] || rm -f "$$bin"; \
		pass=$$((pass+1)); \
	done; \
	echo "$$pass passed, $$fail failed, $$skip without a source"; \
	if [ $$fail -gt 0 ]; then exit 1; fi; \
	echo "green corpus matches the expected output"

verify-osthread-corpus: build verify-osthread-corpus-only

verify-osthread-corpus-only:
	@echo "--- regression corpus under the os-thread backend (PITH_GREEN=0) ---"
	@pass=0; fail=0; skip=0; \
	out=$$(mktemp); err=$$(mktemp); trap 'rm -f "$$out" "$$err"' EXIT; \
	for f in $(GREEN_CORPUS_EXPECTED); do \
		name=$$(basename "$$f" .txt); \
		src="tests/cases/$$name.pith"; \
		[ -f "$$src" ] || { skip=$$((skip+1)); continue; }; \
		expected=$$(cat "$$f"); \
		if [ -n "$$PITH_CORPUS_BIN_DIR" ] && [ -x "$$PITH_CORPUS_BIN_DIR/$$name" ]; then \
			timeout 60 env PITH_GREEN=0 "$$PITH_CORPUS_BIN_DIR/$$name" >"$$out" 2>"$$err"; rc=$$?; \
		else \
			timeout 60 env PITH_GREEN=0 ./target/release/pith run "$$src" >"$$out" 2>"$$err"; rc=$$?; \
		fi; \
		if [ "$$(cat "$$out")" = "$$expected" ]; then \
			pass=$$((pass+1)); \
		else \
			echo "FAIL $$name (os threads)"; fail=$$((fail+1)); \
			$(EXPLAIN_CASE_FAILURE) "$$f" "$$out" "$$err" "$$rc"; \
		fi; \
	done; \
	echo "$$pass passed, $$fail failed, $$skip without a source"; \
	if [ $$fail -gt 0 ]; then exit 1; fi; \
	echo "os-thread corpus matches its expected output"

# --- memcheck ---
# run a curated set of memory-management-heavy programs under valgrind
# with an error exit code, so a use-after-free or an out-of-bounds read
# fails ci even when the program happens to print the right answer (an
# enum-payload overread did exactly that until it was caught here). the
# full example + regression corpus is valgrind-clean; this subset keeps
# the gate fast.
#
# MEMCHECK_CASES runs on whatever backend is the default here, which on linux is
# green. MEMCHECK_OSTHREAD_CASES is the handful whose whole subject is the
# os-thread task machinery (its slab reclaim, its join state, the ownership of
# values handed across a real thread), so those run again with PITH_GREEN=0 —
# otherwise the flip would quietly stop testing the code they were written for.
#
# MEMCHECK_VALGRIND disables allocation-time stack capture (--keep-stacktraces=none)
# and caps error reports at eight frames. valgrind 3.25/3.26 cannot follow the
# link from a green task's root frame to the stack that resumed it (corosensei
# describes that link with a cfa expression): it steps to a bad frame, and the
# step after that reads unmapped memory and kills valgrind itself. capturing a
# trace on every malloc/free hits that frame whenever a green task's call stack
# is <= 8 frames deep (as in test_tls_server_config_release and test_web_pages).
# memcheck still checks every read, write, allocation, and free in full.
MEMCHECK_VALGRIND := valgrind --error-exitcode=99 --leak-check=no --errors-for-leak-kinds=none --keep-stacktraces=none --num-callers=8 -q

MEMCHECK_OSTHREAD_CASES := \
	tests/cases/test_os_thread_spawn_reclaim tests/cases/test_await_ownership \
	tests/cases/test_concurrent_await_one_result \
	tests/cases/test_env_overlay \
	tests/cases/test_channel_fanout_ownership \
	tests/cases/test_channel_try_send_ownership \
	tests/cases/test_channel_in_struct_field tests/cases/test_channel_in_list \
	tests/cases/test_channel_in_map

MEMCHECK_CASES := \
	tests/cases/test_drop_hook \
	tests/cases/test_markdown_commonmark \
	tests/cases/test_markdown_gfm \
	tests/cases/test_nested_patterns \
	tests/cases/test_decode_optional_fields_present \
	tests/cases/test_generic_enum_target_instance \
	tests/cases/test_byte_buffer_ownership \
	tests/cases/test_drop_lend \
	tests/cases/test_drop_generic \
	tests/cases/test_result_box_shared_release \
	tests/cases/test_optional_result_plain_payload \
	tests/cases/test_crosskind_binding_release \
	tests/cases/test_or_pattern_counts \
	tests/cases/test_if_let_crosskind_binding \
	tests/cases/test_mixed_kind_match_binding \
	tests/cases/test_match_binding_reuse \
	tests/cases/test_generic_match_binding \
	tests/cases/test_json_fill_struct_shapes \
	tests/cases/test_json_fill_generated \
	tests/cases/test_json_fill_nested_shapes \
	tests/cases/test_json_fill_float_shapes \
	tests/cases/test_parse_float_contract \
	tests/cases/test_empty_write_contract \
	tests/cases/test_runtime_result_pairs \
	tests/cases/test_result_forward_shapes \
	tests/cases/test_result_forward_callee \
	tests/cases/test_synthesized_error_messages \
	tests/cases/test_json_fill_list_shapes \
	tests/cases/test_json_fill_collection_shapes \
	tests/cases/test_env_overlay \
	tests/cases/test_optional_struct_value_release \
	tests/cases/test_optional_tuple_return_ownership \
	tests/cases/test_optional_result_payload_return \
	tests/cases/test_generic_optional_return_passthrough \
	tests/cases/test_generic_optional_key_split \
	tests/cases/test_generic_alias_shapes \
	tests/cases/test_generic_fresh_temporaries \
	tests/cases/test_generic_body_escape_release tests/cases/test_generic_bare_construction_dtor \
	tests/cases/test_interface_default_per_type \
	tests/cases/test_interface_values_pair_adapter \
	tests/cases/test_branch_optional_unify \
	tests/cases/test_optional_interpolation \
	tests/cases/test_generic_lambda_interp tests/cases/test_generic_optional_local_release \
	tests/cases/test_generic_instance_first_seen_in_spec \
	tests/cases/test_match_payload tests/cases/test_combo_enums_deep \
	tests/cases/test_fn_value_positions tests/cases/test_global_fn_value \
	tests/cases/test_fn_value_ownership tests/cases/test_closure_list_ownership \
	tests/cases/test_optional_collections tests/cases/test_nested_optional_literals \
	tests/cases/test_optional_value tests/cases/test_closure_struct_return \
	tests/cases/test_combo_closures tests/cases/test_combo_structs_deep \
	tests/cases/test_generic_to_string tests/cases/test_map_int_string_buffered \
	tests/cases/test_map_borrowed_key_ownership \
	tests/cases/test_map_fused_update \
	tests/cases/test_enum_payload_churn tests/cases/test_ownership_stress \
	tests/cases/test_enum_scope_release \
	tests/cases/test_field_reassign_release tests/cases/test_discarded_result \
	tests/cases/test_discarded_value_shapes \
	tests/cases/test_discarded_branch_value \
	tests/cases/test_result_local_match \
	tests/cases/test_result_in_holder \
	tests/cases/test_global_rebind_ownership \
	tests/cases/test_generic_method_return tests/cases/test_generic_fnvalue_return \
	tests/cases/test_generic_method_type_args tests/cases/test_generic_owner_generic_method \
	tests/cases/test_fnvalue_field_pool tests/cases/test_closure_capture_escape \
	tests/cases/test_loop_variable_capture \
	tests/cases/test_closure_lifecycle tests/cases/test_error_path_cleanup \
	tests/cases/test_defer_leak tests/cases/test_errdefer_leak \
	tests/cases/test_atomic_context tests/cases/test_tuple_ownership \
	tests/cases/test_channel_try_send_ownership \
	tests/cases/test_channel_fanout_ownership \
	tests/cases/test_generic_channel_payload \
	tests/cases/test_channel_in_struct_field tests/cases/test_channel_closure_capture \
	tests/cases/test_channel_in_list tests/cases/test_channel_in_map \
	tests/cases/test_channel_returned tests/cases/test_channel_generic_holder \
	tests/cases/test_channel_drop_undrained \
	tests/cases/test_empty_list_field_ownership \
	tests/cases/test_list_bytes_ownership \
	tests/cases/test_container_eviction_release \
	tests/cases/test_sql_numeric \
	tests/cases/test_index_key_ownership \
	tests/cases/test_owned_container_arg_release \
	tests/cases/test_direct_store_ownership \
	tests/cases/test_struct_store_ownership \
	tests/cases/test_generic_out_list_ownership \
	tests/cases/test_nested_generic_sort_ownership \
	tests/cases/test_list_transform_ownership \
	tests/cases/test_result_unwrap_or_fallback_leak \
	tests/cases/test_result_arg_borrow_leak \
	tests/cases/test_generic_enum_match \
	tests/cases/test_closure_many_captures \
	tests/cases/test_closure_capture_boundaries \
	tests/cases/test_optional_match_ownership \
	tests/cases/test_optional_payload_eq \
	tests/cases/test_tail_match_defer \
	tests/cases/test_argument_literal_ownership \
	tests/cases/test_borrowed_operand_extraction \
	tests/cases/test_method_result_pinned_across_sibling \
	tests/cases/test_higher_order_owned_counts \
	tests/cases/test_unwrap_or_borrowed_fallback \
	tests/cases/test_borrowed_list_element tests/cases/test_borrowed_threadlocal_string \
	tests/cases/test_stack_closure \
	tests/cases/test_stack_closure_arg \
	tests/cases/test_fn_arg_specialization \
	tests/cases/test_stack_result_box \
	tests/cases/test_select_send_count \
	tests/cases/test_task_result_payloads \
	tests/cases/test_struct_closure_field tests/cases/test_generic_struct_field_dtor \
	tests/cases/test_generic_instance_dtor \
	tests/cases/test_generic_optional_return \
	tests/cases/test_generic_variant_slots tests/cases/test_generic_field_kinds \
	tests/cases/test_generic_instance_type_args \
	tests/cases/test_generic_call_shapes tests/cases/test_generic_boundary \
	tests/cases/test_generic_body_construction \
	tests/cases/test_generic_body_local_release \
	tests/cases/test_generic_body_returned_local \
	tests/cases/test_generic_container_share \
	tests/cases/test_iterator_drain tests/cases/test_method_fresh_string_return \
	tests/cases/test_assoc_item_collision \
	tests/cases/test_lazy_adapter_pipeline tests/cases/test_named_local_adapter_chain \
	tests/cases/test_loop_var_shadows_fn tests/cases/test_weak_reference \
	tests/cases/test_weak_fresh_value \
	tests/cases/test_http2_concurrent_events tests/cases/test_http2_send_body \
	tests/cases/test_http2_server_roundtrip tests/cases/test_http2_tls_roundtrip \
	tests/cases/test_http2_close_frees_fd \
	tests/cases/test_error_names_path \
	tests/cases/test_json_fill_escapes \
	tests/cases/test_json_text_lengths \
	tests/cases/test_http2_slow_response tests/cases/test_http2_flow_limits \
	tests/cases/test_http2_threaded_body_paths \
	tests/cases/test_http1_tls_fallback \
	tests/cases/test_protobuf_roundtrip tests/cases/test_module_ctor_heap_field \
	tests/cases/test_catch_heap_no_leak tests/cases/test_list_struct_no_leak \
	tests/cases/test_optional_temp_release \
	tests/cases/test_list_optional_element_search \
	tests/cases/test_loop_iter_early_return \
	tests/cases/test_loop_var_slot_isolation \
	tests/cases/test_binding_shadow_forms \
	tests/cases/test_spawn_in_loop_capture \
	tests/cases/test_result_ok_reclaim \
	tests/cases/test_os_thread_spawn_reclaim \
	tests/cases/test_await_ownership \
	tests/cases/test_await_optional_shell \
	tests/cases/test_index_search_shell \
	tests/cases/test_discarded_optional_result \
	tests/cases/test_literal_fresh_elements \
	tests/cases/test_yaml_structure tests/cases/test_yaml_malformed \
	tests/cases/test_yaml_derived_decode \
	tests/cases/test_concurrent_group \
	tests/cases/test_map_value_ownership \
	tests/cases/test_map_take_remove_counts \
	tests/cases/test_bytes_keyed_containers \
	tests/cases/test_web_session_ownership \
	tests/cases/test_web_pages \
	tests/cases/test_fn_value_optional \
	tests/cases/test_optional_arg_callee_spellings \
	tests/cases/test_result_arg_callee_spellings \
	tests/cases/test_tls_server_config_release \
	tests/cases/test_tls12_client_auth \
	tests/cases/test_metrics_registry \
	tests/cases/test_sort_engine tests/cases/test_sort_key_once \
	tests/cases/test_http_head_read_shapes tests/cases/test_csv_encode_quoting \
	tests/cases/test_path_clean_part_count \
	tests/cases/test_substring_search \
	tests/cases/test_temp_result_use

memcheck: build memcheck-only

memcheck-only:
	@echo "--- memcheck (valgrind, curated) ---"
	@command -v valgrind > /dev/null || { echo "valgrind not installed; skipping"; exit 0; }
	@fail=0; \
	for base in $(MEMCHECK_CASES); do \
		./target/release/pith build "$$base.pith" > /dev/null 2>&1 || { echo "FAIL build $$base"; fail=1; continue; }; \
		if PITH_STRUCT_FREELIST=0 $(MEMCHECK_VALGRIND) "$$base" > /dev/null 2>/tmp/pith-memcheck.txt; then \
			echo "ok   $$base"; \
		else \
			echo "FAIL $$base (valgrind)"; head -6 /tmp/pith-memcheck.txt; fail=1; \
		fi; \
	done; \
	for base in $(MEMCHECK_OSTHREAD_CASES); do \
		./target/release/pith build "$$base.pith" > /dev/null 2>&1 || { echo "FAIL build $$base"; fail=1; continue; }; \
		if PITH_GREEN=0 PITH_STRUCT_FREELIST=0 $(MEMCHECK_VALGRIND) "$$base" > /dev/null 2>/tmp/pith-memcheck.txt; then \
			echo "ok   $$base (os threads)"; \
		else \
			echo "FAIL $$base (valgrind, os threads)"; head -6 /tmp/pith-memcheck.txt; fail=1; \
		fi; \
	done; \
	if [ $$fail -ne 0 ]; then exit 1; fi; \
	echo "all memcheck cases clean"

# --- leak growth gate ---
# valgrind above catches a use-after-free but is run with its leak check off
# on purpose, because the runtime's freelists, stack pool and arenas live for
# the whole process and drown a real leak in "still reachable" noise. this
# target covers the other half: each case under tests/leaks/ churns one
# ownership shape at two round counts and its peak resident set has to be the
# same either way. the details, and how to add a case, are in
# tooling/leak_check.sh and docs/ownership.md.

# --- sanitizers ---
# the regression corpus, the deterministic examples and the std tests against
# a runtime built with AddressSanitizer or ThreadSanitizer on both backends, failing
# on any report. slower than the rest of the suite, so the nightly workflow
# runs these rather than every push. how they work, and what generated code
# they cannot see, is in tooling/sanitize.sh.
sanitize-asan: build sanitize-asan-only

sanitize-asan-only:
	@bash tooling/sanitize.sh asan

sanitize-tsan: build sanitize-tsan-only

sanitize-tsan-only:
	@bash tooling/sanitize.sh tsan

leak-check: build leak-check-only

leak-check-only:
	@bash tooling/leak_check.sh

# --- the box result abi (PITH_RESULT_REG=0) ---
# the two-register result abi is the default. PITH_RESULT_REG=0 turns it off
# and every `-> T!` function returns its three-slot box again, which is also
# what generic functions, most interface impl methods, `Float!` and multi-word
# payloads do. these run the regression corpus, the memcheck set, the leak
# cases and the count checker with it off, so the box path keeps its own
# coverage. the emitter reads the variable, and `pith run` and `pith build`
# pass it on.
run-regressions-result-box-only:
	@PITH_RESULT_REG=0 $(MAKE) --no-print-directory run-regressions-only

memcheck-result-box: build memcheck-result-box-only

memcheck-result-box-only:
	@PITH_RESULT_REG=0 $(MAKE) --no-print-directory memcheck-only

leak-check-result-box-only:
	@PITH_RESULT_REG=0 bash tooling/leak_check.sh

count-marks-check-result-box-only:
	@PITH_RESULT_REG=0 bash tooling/ir_corpus_check.sh count-marks

# --- IR contract over the corpus ---
# every program with a main is emitted with --validate, which refuses a call
# whose return kind is spelled bare, a repeated function name and the other
# contract rules the driver checks. the generator files (no main) are skipped.
validate-ir-contract-only:
	@bash tooling/ir_corpus_check.sh validate

# --- count marks ---
# the `mark` lines PITH_CHECK_COUNTS=1 adds for the count checker (see
# docs/ir-contract.md). a golden program pins the marks themselves, and over
# the corpus the ir with its marks taken out must be exactly the ir a run
# without the variable emits, so the marks can't change the generated code.
# the same marked ir then goes through the checker. a function that it finds
# unbalanced or can't settle fails the target, and so does a borrow a write can drop.
count-marks-check-only:
	@bash tooling/ir_corpus_check.sh count-marks

# --- gzip interop check ---
# both directions against the system tool: pith reads gzip's output
# (covered in logscan-check too) and gzip reads pith's

gzip-interop-check:
	@echo "--- gzip interop check ---"
	@tmpdir=$$(mktemp -d /tmp/pith-gzip-XXXXXX); \
	trap 'rm -rf "$$tmpdir"' EXIT; \
	printf 'import std.fs as fs\nimport std.compress.gzip as gzip\n\nfn main() -> Int!:\n    raw := fs.read_bytes("README.md")!\n    fs.write_bytes("'"$$tmpdir"'/out.gz", gzip.compress(raw))!\n    return 0\n' > "$$tmpdir/pack.pith"; \
	./target/release/pith run "$$tmpdir/pack.pith" > /dev/null 2>&1 && \
	gunzip -c "$$tmpdir/out.gz" | cmp - README.md && \
	echo "system gunzip reads pith output byte-identical"

# --- zstd interop check ---
# both directions against the system tool: pith reads zstd's output at two
# levels, and zstd reads pith's

zstd-interop-check:
	@echo "--- zstd interop check ---"
	@tmpdir=$$(mktemp -d /tmp/pith-zstd-XXXXXX); \
	trap 'rm -rf "$$tmpdir"' EXIT; \
	printf 'import std.fs as fs\nimport std.compress.zstd as zstd\n\nfn main() -> Int!:\n    raw := fs.read_bytes("README.md")!\n    fs.write_bytes("'"$$tmpdir"'/out.zst", zstd.compress(raw))!\n    return 0\n' > "$$tmpdir/pack.pith"; \
	./target/release/pith run "$$tmpdir/pack.pith" > /dev/null 2>&1 && \
	zstd -d -c "$$tmpdir/out.zst" | cmp - README.md && \
	echo "system zstd reads pith output byte-identical"; \
	zstd -3 -c README.md > "$$tmpdir/sys3.zst"; \
	zstd -19 -c README.md > "$$tmpdir/sys19.zst"; \
	printf 'import std.fs as fs\nimport std.compress.zstd as zstd\n\nfn main() -> Int!:\n    a := zstd.decompress(fs.read_bytes("'"$$tmpdir"'/sys3.zst")!)!\n    b := zstd.decompress(fs.read_bytes("'"$$tmpdir"'/sys19.zst")!)!\n    fs.write_bytes("'"$$tmpdir"'/back3", a)!\n    fs.write_bytes("'"$$tmpdir"'/back19", b)!\n    return 0\n' > "$$tmpdir/unpack.pith"; \
	./target/release/pith run "$$tmpdir/unpack.pith" > /dev/null 2>&1 && \
	cmp "$$tmpdir/back3" README.md && cmp "$$tmpdir/back19" README.md && \
	echo "pith reads system zstd output at levels 3 and 19 byte-identical"

# --- pure-pith zstd decoder interop ---
# the pure decoder (no libzstd) against frames the system tool produced,
# across the shapes that exercise every block and literals type: raw blocks
# from incompressible input, huffman literals from wide-alphabet text,
# multi-block frames with carried repeat-offset state, and the edge sizes.

# throughput of the pure decoder against the crate-backed kernel, on a
# corpus built from the repo itself. see bench/zstd_codec.pith for why the
# highly-compressible case is reported but not treated as the headline.
zstd-pure-bench: build
	@./target/release/pith run bench/zstd_codec.pith

zstd-pure-check:
	@echo "--- pure-pith zstd decoder interop ---"
	@tmpdir=$$(mktemp -d /tmp/pith-zstdpure-XXXXXX); \
	trap 'rm -rf "$$tmpdir"' EXIT; \
	cp README.md "$$tmpdir/text.bin"; \
	head -c 120000 /dev/urandom > "$$tmpdir/random.bin"; \
	python3 -c "import sys; sys.stdout.write(''.join(chr(32+(i*37)%95) for i in range(150000)))" > "$$tmpdir/spread.bin"; \
	python3 -c "import sys; sys.stdout.write('ab'*40000)" > "$$tmpdir/repeat.bin"; \
	printf '' > "$$tmpdir/empty.bin"; \
	printf 'a' > "$$tmpdir/one.bin"; \
	for f in text random spread repeat empty one; do \
	  for lvl in 1 5 19; do zstd -$$lvl -c "$$tmpdir/$$f.bin" > "$$tmpdir/$$f.$$lvl.zst" 2>/dev/null; done; \
	done; \
	printf 'import std.fs as fs\nimport std.compress.zstd_pure_frame as zf\n\nfn main() -> Int!:\n    mut ok := 0\n    for name in ["text", "random", "spread", "repeat", "empty", "one"]:\n        raw := fs.read_bytes("'"$$tmpdir"'/" + name + ".bin")!\n        for lvl in ["1", "5", "19"]:\n            got := zf.decompress_bounded(fs.read_bytes("'"$$tmpdir"'/" + name + "." + lvl + ".zst")!, 4000000)!\n            if got != raw:\n                fail "mismatch: " + name + " -" + lvl\n            ok = ok + 1\n    print("{ok} system zstd frames decoded byte-identical by the pure decoder")\n    return 0\n' > "$$tmpdir/check.pith"; \
	./target/release/pith run "$$tmpdir/check.pith"

# --- pure-pith zstd encoder interop ---
# the pure encoder against the system tool: pith compresses every corpus
# shape (including the block-boundary and single-byte-run edges), the system
# zstd binary decompresses each frame, and the result must byte-compare to
# the input. the pure decoder must also read every frame back, and the size
# table shows the ratios next to those of `zstd -3`.

zstd-encode-check:
	@echo "--- pure-pith zstd encoder interop ---"
	@tmpdir=$$(mktemp -d /tmp/pith-zstdenc-XXXXXX); \
	trap 'rm -rf "$$tmpdir"' EXIT; \
	cp README.md "$$tmpdir/text.bin"; \
	head -c 120000 /dev/urandom > "$$tmpdir/random.bin"; \
	python3 -c "import sys; sys.stdout.write(''.join(chr(32+(i*37)%95) for i in range(150000)))" > "$$tmpdir/spread.bin"; \
	python3 -c "import sys; sys.stdout.write('ab'*40000)" > "$$tmpdir/repeat.bin"; \
	printf '' > "$$tmpdir/empty.bin"; \
	printf 'a' > "$$tmpdir/one.bin"; \
	python3 -c "import sys; d=open('README.md','rb').read(); sys.stdout.buffer.write((d*(131073//len(d)+1))[:131072])" > "$$tmpdir/exact.bin"; \
	python3 -c "import sys; d=open('README.md','rb').read(); sys.stdout.buffer.write((d*(131074//len(d)+1))[:131073])" > "$$tmpdir/over.bin"; \
	head -c 200000 /dev/zero > "$$tmpdir/same.bin"; \
	printf 'import std.fs as fs\nimport std.compress.zstd_pure_encode as ze\nimport std.compress.zstd_pure_frame as zf\n\nfn main() -> Int!:\n    dir := "'"$$tmpdir"'/"\n    for name in ["text", "random", "spread", "repeat", "empty", "one", "exact", "over", "same"]:\n        raw := fs.read_bytes(dir + name + ".bin")!\n        packed := ze.compress_checked(raw)!\n        back := zf.decompress_bounded(packed, 50000000)!\n        if back != raw:\n            fail "pure-decoder round-trip mismatch: " + name\n        fs.write_bytes(dir + name + ".zst", packed)!\n    print("9 shapes compressed; the pure decoder reads each back byte-identical")\n    return 0\n' > "$$tmpdir/pack.pith"; \
	./target/release/pith run "$$tmpdir/pack.pith" && \
	for f in text random spread repeat empty one exact over same; do \
	  zstd -q -d -c "$$tmpdir/$$f.zst" | cmp - "$$tmpdir/$$f.bin" || { echo "FAIL system zstd mismatch: $$f"; exit 1; }; \
	done && \
	echo "system zstd decodes every pith-compressed frame byte-identical" && \
	echo "--- size vs zstd -3 ---" && \
	for f in text random spread repeat empty one exact over same; do \
	  zstd -q -3 -c "$$tmpdir/$$f.bin" > "$$tmpdir/$$f.sys3.zst"; \
	  printf '%-8s raw %8d  pith %8d  zstd-3 %8d\n' "$$f" "$$(wc -c < "$$tmpdir/$$f.bin")" "$$(wc -c < "$$tmpdir/$$f.zst")" "$$(wc -c < "$$tmpdir/$$f.sys3.zst")"; \
	done

# --- cli regressions ---

# what `pith test` reports, pinned line for line. the json records are a
# contract with whatever ci reads them, and the tag runs pin which tests a
# selection runs, so both are compared against a golden rather than grepped.
test-runner-goldens: build test-runner-goldens-only

test-runner-goldens-only:
	@bash tooling/test_runner_goldens.sh

abort-goldens: build abort-goldens-only

abort-goldens-only:
	@bash tooling/abort_goldens.sh

cli-regressions: build cli-regressions-only

cli-regressions-only:
	@echo "--- cli regressions (native) ---"
	@tmpdir=$$(mktemp -d /tmp/pith-cli-regressions-XXXXXX); \
	trap 'rm -rf "$$tmpdir"' EXIT; \
	printf 'fn main() -> Int!:\n    return missing_name\n' > "$$tmpdir/bad.pith"; \
	printf 'test "broken":\n    assert_eq(1 + 1, 3)\n' > "$$tmpdir/fail_test.pith"; \
	pass=0; fail=0; \
	set +e; \
	./target/release/pith >/dev/null 2>&1; \
	status=$$?; \
	set -e; \
	if [ $$status -ne 0 ]; then pass=$$((pass+1)); echo "ok   no args fail"; else echo "FAIL no args fail"; fail=$$((fail+1)); fi; \
	set +e; \
	./target/release/pith run "$$tmpdir/bad.pith" >/dev/null 2>&1; \
	status=$$?; \
	set -e; \
	if [ $$status -ne 0 ]; then pass=$$((pass+1)); echo "ok   run compile failure"; else echo "FAIL run compile failure"; fail=$$((fail+1)); fi; \
	set +e; \
	./target/release/pith build "$$tmpdir/bad.pith" >/dev/null 2>&1; \
	status=$$?; \
	set -e; \
	if [ $$status -ne 0 ]; then pass=$$((pass+1)); echo "ok   build compile failure"; else echo "FAIL build compile failure"; fail=$$((fail+1)); fi; \
	set +e; \
	./target/release/pith check "$$tmpdir/bad.pith" >/dev/null 2>&1; \
	status=$$?; \
	set -e; \
	if [ $$status -ne 0 ]; then pass=$$((pass+1)); echo "ok   check failure"; else echo "FAIL check failure"; fail=$$((fail+1)); fi; \
	set +e; \
	out=$$(./target/release/pith check --json "$$tmpdir/bad.pith" 2>/dev/null); \
	status=$$?; \
	set -e; \
	if [ $$status -ne 0 ]; then case "$$out" in '['*'"code":"E'*) pass=$$((pass+1)); echo "ok   check --json diagnostics";; *) echo "FAIL check --json diagnostics"; fail=$$((fail+1));; esac; else echo "FAIL check --json diagnostics (exited 0)"; fail=$$((fail+1)); fi; \
	printf '# page\n\n# a bell \007 here\npub fn one():\n    return\n' > "$$tmpdir/bell.pith"; \
	out=$$(./target/release/pith doc --json "$$tmpdir/bell.pith" 2>&1 || true); \
	case "$$out" in *'a bell \u0007 here'*) pass=$$((pass+1)); echo "ok   doc --json escapes control characters";; *) echo "FAIL doc --json escapes control characters"; fail=$$((fail+1));; esac; \
	set +e; \
	./target/release/pith test tests/cases/test_test_declarations.pith >/dev/null 2>&1; \
	status=$$?; \
	set -e; \
	if [ $$status -eq 0 ]; then pass=$$((pass+1)); echo "ok   test declarations pass"; else echo "FAIL test declarations pass"; fail=$$((fail+1)); fi; \
	set +e; \
	./target/release/pith test "$$tmpdir/fail_test.pith" >/dev/null 2>&1; \
	status=$$?; \
	set -e; \
	if [ $$status -ne 0 ]; then pass=$$((pass+1)); echo "ok   test declarations fail"; else echo "FAIL test declarations fail"; fail=$$((fail+1)); fi; \
	printf 'fn BadName():\n    return\n\nfn main():\n    BadName()\n' > "$$tmpdir/lint_pos.pith"; \
	set +e; \
	lint_out=$$(./target/release/pith lint --json "$$tmpdir/lint_pos.pith" 2>/dev/null); \
	set -e; \
	case "$$lint_out" in *'"code":"E300"'*'"line":0'*) echo "FAIL lint --json positions"; fail=$$((fail+1));; *'"code":"E300"'*'"line":'*) pass=$$((pass+1)); echo "ok   lint --json positions";; *) echo "FAIL lint --json positions"; fail=$$((fail+1));; esac; \
	printf 'extern "c":\n    fn getProgname() -> Pointer\n\nfn main():\n    return\n' > "$$tmpdir/lint_extern.pith"; \
	set +e; \
	extern_out=$$(./target/release/pith lint --json "$$tmpdir/lint_extern.pith" 2>/dev/null); \
	set -e; \
	case "$$extern_out" in *'"code":"E300"'*) echo "FAIL lint C name exempt"; fail=$$((fail+1));; *) pass=$$((pass+1)); echo "ok   lint C name exempt";; esac; \
	printf 'struct Node:\n    next: Node?\n\nfn main():\n    return\n' > "$$tmpdir/lint_cycle.pith"; \
	printf 'struct Node:\n    weak next: Node?\n\nfn main():\n    return\n' > "$$tmpdir/lint_weak.pith"; \
	printf 'struct Entry:\n    children: List[Entry]\n\nfn main():\n    return\n' > "$$tmpdir/lint_tree.pith"; \
	printf 'struct Shelf:\n    books: List[Book]\n\nstruct Book:\n    shelf: Shelf?\n\nfn main():\n    return\n' > "$$tmpdir/lint_back_edge.pith"; \
	set +e; \
	cyc_out=$$(./target/release/pith lint --json "$$tmpdir/lint_cycle.pith" 2>/dev/null); \
	for n in 1 2 3 4 5 6 7 8; do printf 'struct A%s:\n    b: B%s?\n\nstruct B%s:\n    a: A%s?\n\n' $$n $$n $$n $$n; done > "$$tmpdir/lint_pairs.pith"; \
	pairs_out=$$(./target/release/pith lint "$$tmpdir/lint_pairs.pith" 2>/dev/null); \
	weak_out=$$(./target/release/pith lint --json "$$tmpdir/lint_weak.pith" 2>/dev/null); \
	tree_out=$$(./target/release/pith lint --json "$$tmpdir/lint_tree.pith" 2>/dev/null); \
	back_out=$$(./target/release/pith lint --json "$$tmpdir/lint_back_edge.pith" 2>/dev/null); \
	set -e; \
	case "$$tree_out" in *'"code":"E306"'*) echo "FAIL lint tree exempt"; fail=$$((fail+1));; *) pass=$$((pass+1)); echo "ok   lint tree exempt";; esac; \
	case "$$back_out" in *'"code":"E306"'*'"line":5'*) pass=$$((pass+1)); echo "ok   lint back edge through a list";; *) echo "FAIL lint back edge through a list"; fail=$$((fail+1));; esac; \
	{ for i in 1 2 3 4 5 6; do printf 'struct Shelf%s:\n    books: List[Book%s]\n\nstruct Book%s:\n    shelf: Shelf%s?\n\n' $$i $$i $$i $$i; done; printf 'fn main():\n    return\n'; } > "$$tmpdir/lint_order.pith"; \
	set +e; \
	order_out=$$(for seed in 1 2 3 4; do PITH_HASH_SEED=$$seed ./target/release/pith lint --json "$$tmpdir/lint_order.pith" 2>/dev/null | cksum; done | sort -u | wc -l); \
	set -e; \
	if [ "$$order_out" -eq 1 ]; then pass=$$((pass+1)); echo "ok   lint order of the warnings"; else echo "FAIL lint order of the warnings"; fail=$$((fail+1)); fi; \
	case "$$cyc_out" in *'"code":"E306"'*) pass=$$((pass+1)); echo "ok   lint strong cycle";; *) echo "FAIL lint strong cycle"; fail=$$((fail+1));; esac; \
	if [ "$$(printf '%s\n' "$$pairs_out" | grep -c "E306.*struct 'A")" -eq 8 ]; then pass=$$((pass+1)); echo "ok   lint names a pair by its first struct"; else echo "FAIL lint names a pair by its first struct"; echo "$$pairs_out"; fail=$$((fail+1)); fi; \
	case "$$weak_out" in *'"code":"E306"'*) echo "FAIL lint weak edge exempt"; fail=$$((fail+1));; *) pass=$$((pass+1)); echo "ok   lint weak edge exempt";; esac; \
	printf 'pub struct Box[T]:\n    pub back: T?\n' > "$$tmpdir/lint_xmod_box.pith"; \
	printf 'pub struct WeakBox[T]:\n    pub weak back: T?\n' > "$$tmpdir/lint_xmod_weak_box.pith"; \
	printf 'import lint_xmod_box\n\nstruct Node:\n    box: lint_xmod_box.Box[Node]?\n\nfn main():\n    return\n' > "$$tmpdir/lint_xmod_cyc.pith"; \
	printf 'import lint_xmod_box\n\nstruct Node:\n    weak box: lint_xmod_box.Box[Node]?\n\nfn main():\n    return\n' > "$$tmpdir/lint_xmod_cyc_weak.pith"; \
	printf 'import lint_xmod_weak_box\n\nstruct Node:\n    box: lint_xmod_weak_box.WeakBox[Node]?\n\nfn main():\n    return\n' > "$$tmpdir/lint_xmod_imp_weak.pith"; \
	printf 'struct Stream:\n    total: Int\n    mut on_data: fn(Int) -> Int\n\nimpl Stream:\n    fn attach():\n        self.on_data = fn(n: Int) => self.total + n\n\nfn main():\n    return\n' > "$$tmpdir/lint_closure_self.pith"; \
	printf 'struct Stream:\n    total: Int\n    mut on_data: fn(Int) -> Int\n\nimpl Stream:\n    fn attach():\n        weak me := self\n        self.on_data = fn(n: Int):\n            if let s = me:\n                return s.total + n\n            return 0\n\nfn main():\n    return\n' > "$$tmpdir/lint_closure_weak.pith"; \
	printf 'struct Emitter:\n    count: Int\n    handlers: List[fn() -> Int] = []\n\nfn main():\n    n := Emitter(count: 1)\n    n.handlers.push(fn() => n.count)\n' > "$$tmpdir/lint_closure_push.pith"; \
	printf 'struct Node:\n    id: Int\n    mut cb: fn() -> Int\n\nfn main():\n    a := Node(id: 1, cb: fn() => 0)\n    b := Node(id: 2, cb: fn() => 0)\n    a.cb = fn() => b.id\n' > "$$tmpdir/lint_closure_distinct.pith"; \
	set +e; \
	xmod_cyc_out=$$(./target/release/pith lint --json "$$tmpdir/lint_xmod_cyc.pith" 2>/dev/null); \
	xmod_weak_out=$$(./target/release/pith lint --json "$$tmpdir/lint_xmod_cyc_weak.pith" 2>/dev/null); \
	xmod_imp_weak_out=$$(./target/release/pith lint --json "$$tmpdir/lint_xmod_imp_weak.pith" 2>/dev/null); \
	cl_self_out=$$(./target/release/pith lint --json "$$tmpdir/lint_closure_self.pith" 2>/dev/null); \
	cl_weak_out=$$(./target/release/pith lint --json "$$tmpdir/lint_closure_weak.pith" 2>/dev/null); \
	cl_push_out=$$(./target/release/pith lint --json "$$tmpdir/lint_closure_push.pith" 2>/dev/null); \
	cl_distinct_out=$$(./target/release/pith lint --json "$$tmpdir/lint_closure_distinct.pith" 2>/dev/null); \
	set -e; \
	case "$$xmod_cyc_out" in *'"code":"E306"'*) pass=$$((pass+1)); echo "ok   lint cross-module strong cycle";; *) echo "FAIL lint cross-module strong cycle"; fail=$$((fail+1));; esac; \
	case "$$xmod_weak_out" in *'"code":"E306"'*) echo "FAIL lint cross-module weak entry exempt"; fail=$$((fail+1));; *) pass=$$((pass+1)); echo "ok   lint cross-module weak entry exempt";; esac; \
	case "$$xmod_imp_weak_out" in *'"code":"E306"'*) echo "FAIL lint cross-module weak import exempt"; fail=$$((fail+1));; *) pass=$$((pass+1)); echo "ok   lint cross-module weak import exempt";; esac; \
	case "$$cl_self_out" in *'"code":"E306"'*'weak w := self'*) pass=$$((pass+1)); echo "ok   lint closure self-capture cycle";; *) echo "FAIL lint closure self-capture cycle"; fail=$$((fail+1));; esac; \
	case "$$cl_weak_out" in *'"code":"E306"'*) echo "FAIL lint closure weak capture exempt"; fail=$$((fail+1));; *) pass=$$((pass+1)); echo "ok   lint closure weak capture exempt";; esac; \
	case "$$cl_push_out" in *'"code":"E306"'*) pass=$$((pass+1)); echo "ok   lint closure collection push cycle";; *) echo "FAIL lint closure collection push cycle"; fail=$$((fail+1));; esac; \
	case "$$cl_distinct_out" in *'"code":"E306"'*) echo "FAIL lint closure distinct instances exempt"; fail=$$((fail+1));; *) pass=$$((pass+1)); echo "ok   lint closure distinct instances exempt";; esac; \
	printf 'pub fn top() -> Int:\n    return 1\n' > "$$tmpdir/lint_first_line.pith"; \
	set +e; \
	first_out=$$(./target/release/pith lint --json "$$tmpdir/lint_first_line.pith" 2>/dev/null); \
	set -e; \
	case "$$first_out" in *'"code":"E304"'*) pass=$$((pass+1)); echo "ok   lint doc comment on line 1";; *) echo "FAIL lint doc comment on line 1"; fail=$$((fail+1));; esac; \
	printf 'import std.net.tls as tls\n\nfn build() -> Int!:\n    config := tls.client_config()!\n    return 0\n\nfn main():\n    return\n' > "$$tmpdir/lint_open.pith"; \
	printf 'import std.net.tls as tls\n\nfn build() -> Int!:\n    config := tls.client_config()!\n    defer config.close()\n    return 0\n\nfn main():\n    return\n' > "$$tmpdir/lint_closed.pith"; \
	printf 'import std.net.tls as tls\n\nfn keep(c: tls.Config):\n    return\n\nfn build() -> Int!:\n    config := tls.client_config()!\n    keep(config)\n    return 0\n\nfn main():\n    return\n' > "$$tmpdir/lint_handoff.pith"; \
	set +e; \
	open_out=$$(./target/release/pith lint --json "$$tmpdir/lint_open.pith" 2>/dev/null); \
	closed_out=$$(./target/release/pith lint --json "$$tmpdir/lint_closed.pith" 2>/dev/null); \
	handoff_out=$$(./target/release/pith lint --json "$$tmpdir/lint_handoff.pith" 2>/dev/null); \
	set -e; \
	printf 'import std.json as json\n\nfn parse_one(text: String) -> Int:\n    scope := json.open_scope()\n    root := json.parse(text)\n    return 0\n\nfn main():\n    n := parse_one("1")\n    print("{n}")\n' > "$$tmpdir/lint_scope.pith"; \
	printf 'import std.json as json\n\nfn parse_one(text: String) -> Int:\n    scope := json.open_scope()\n    defer json.close_scope(scope)\n    root := json.parse(text)\n    return 0\n\nfn main():\n    n := parse_one("1")\n    print("{n}")\n' > "$$tmpdir/lint_scope_closed.pith"; \
	set +e; \
	scope_out=$$(./target/release/pith lint --json "$$tmpdir/lint_scope.pith" 2>/dev/null); \
	scope_closed_out=$$(./target/release/pith lint --json "$$tmpdir/lint_scope_closed.pith" 2>/dev/null); \
	set -e; \
	case "$$scope_out" in *'"code":"E307"'*) pass=$$((pass+1)); echo "ok   lint unclosed resource without drop";; *) echo "FAIL lint unclosed resource without drop"; fail=$$((fail+1));; esac; \
	case "$$scope_closed_out" in *'"code":"E307"'*) echo "FAIL lint closed scope exempt"; fail=$$((fail+1));; *) pass=$$((pass+1)); echo "ok   lint closed scope exempt";; esac; \
	case "$$open_out" in *'"code":"E307"'*) echo "FAIL lint drop type exempt"; fail=$$((fail+1));; *) pass=$$((pass+1)); echo "ok   lint drop type exempt";; esac; \
	case "$$closed_out" in *'"code":"E307"'*) echo "FAIL lint deferred close exempt"; fail=$$((fail+1));; *) pass=$$((pass+1)); echo "ok   lint deferred close exempt";; esac; \
	case "$$handoff_out" in *'"code":"E307"'*) echo "FAIL lint handed-off resource exempt"; fail=$$((fail+1));; *) pass=$$((pass+1)); echo "ok   lint handed-off resource exempt";; esac; \
	printf 'mut items: List[Int] := []\n\nfn helper() -> Int:\n    mut items: List[Int] := [7]\n    return items.len()\n\nfn main():\n    print("{helper()}")\n' > "$$tmpdir/lint_shadow.pith"; \
	printf 'mut items: List[Int] := []\n\nfn helper() -> Int:\n    mut own: List[Int] := [7]\n    return own.len()\n\nfn main():\n    print("{helper()}")\n' > "$$tmpdir/lint_noshadow.pith"; \
	set +e; \
	shadow_out=$$(./target/release/pith lint --json "$$tmpdir/lint_shadow.pith" 2>/dev/null); \
	noshadow_out=$$(./target/release/pith lint --json "$$tmpdir/lint_noshadow.pith" 2>/dev/null); \
	set -e; \
	case "$$shadow_out" in *'"code":"E308"'*) pass=$$((pass+1)); echo "ok   lint shadowed global";; *) echo "FAIL lint shadowed global"; fail=$$((fail+1));; esac; \
	case "$$noshadow_out" in *'"code":"E308"'*) echo "FAIL lint distinct local exempt"; fail=$$((fail+1));; *) pass=$$((pass+1)); echo "ok   lint distinct local exempt";; esac; \
	printf 'mut hits: Map[String, Int] := {}\n\nfn bump():\n    hits.insert("a", 1)\n\nfn main():\n    t := spawn bump()\n    await t\n' > "$$tmpdir/lint_shared.pith"; \
	printf 'mut hits: Map[String, Int] := {}\n\nfn bump():\n    hits.insert("a", 1)\n\nfn main():\n    bump()\n' > "$$tmpdir/lint_unspawned.pith"; \
	printf 'guard hits_mu:\n    mut hits: Map[String, Int] := {}\nthreadlocal mut scratch: List[Int] := []\nmut names: List[String] := ["a"]\n\nfn bump():\n    locked hits_mu:\n        hits.insert("a", 1)\n    scratch.push(names.len())\n\nfn main():\n    t := spawn bump()\n    await t\n' > "$$tmpdir/lint_shared_ok.pith"; \
	set +e; \
	shared_out=$$(./target/release/pith lint --json "$$tmpdir/lint_shared.pith" 2>/dev/null); \
	unspawned_out=$$(./target/release/pith lint --json "$$tmpdir/lint_unspawned.pith" 2>/dev/null); \
	shared_ok_out=$$(./target/release/pith lint --json "$$tmpdir/lint_shared_ok.pith" 2>/dev/null); \
	set -e; \
	case "$$shared_out" in *'"code":"E309"'*) pass=$$((pass+1)); echo "ok   lint unguarded shared global";; *) echo "FAIL lint unguarded shared global"; fail=$$((fail+1));; esac; \
	case "$$unspawned_out" in *'"code":"E309"'*) echo "FAIL lint program without spawn exempt"; fail=$$((fail+1));; *) pass=$$((pass+1)); echo "ok   lint program without spawn exempt";; esac; \
	case "$$shared_ok_out" in *'"code":"E309"'*) echo "FAIL lint guarded, threadlocal and read-only globals exempt"; fail=$$((fail+1));; *) pass=$$((pass+1)); echo "ok   lint guarded, threadlocal and read-only globals exempt";; esac; \
	printf 'guard mu:\n    mut seen := 0\n\nfn take(ch: Channel[Int]) -> Int:\n    locked mu:\n        seen = seen + 1\n        got := ch.recv()\n    return seen\n\nfn held(ch: Channel[Int]) -> Int holding mu:\n    sleep(1)\n    return seen\n\nfn main():\n    return\n' > "$$tmpdir/lint_park.pith"; \
	printf 'struct Conn:\n    n: Int\n\nimpl Conn:\n    fn read() -> Int:\n        return self.n\n\nguard mu:\n    mut seen := 0\n\nfn take(c: Conn, ch: Channel[Int]) -> Int:\n    locked mu:\n        seen = c.read()\n        ok := ch.send(1)\n        got := select:\n            v := ch.recv() => 1\n            default => 2\n    v := ch.recv()\n    return seen\n\nfn main():\n    return\n' > "$$tmpdir/lint_park_ok.pith"; \
	set +e; \
	park_out=$$(./target/release/pith lint --json "$$tmpdir/lint_park.pith" 2>/dev/null); \
	park_ok_out=$$(./target/release/pith lint --json "$$tmpdir/lint_park_ok.pith" 2>/dev/null); \
	set -e; \
	case "$$park_out" in *'"code":"E310"'*'"line":7'*'"code":"E310"'*'"line":11'*) pass=$$((pass+1)); echo "ok   lint park under a lock";; *) echo "FAIL lint park under a lock"; fail=$$((fail+1));; esac; \
	case "$$park_ok_out" in *'"code":"E310"'*) echo "FAIL lint send, default select and own Conn exempt"; fail=$$((fail+1));; *) pass=$$((pass+1)); echo "ok   lint send, default select and own Conn exempt";; esac; \
	printf 'guard a_mu:\n    mut a := 0\n\nguard b_mu:\n    mut b := 0\n\nfn credit():\n    locked a_mu:\n        locked b_mu:\n            b = a\n\nfn debit():\n    locked b_mu:\n        settle()\n\nfn settle():\n    locked a_mu:\n        a = 0\n\nfn main():\n    return\n' > "$$tmpdir/lint_order.pith"; \
	printf 'guard a_mu:\n    mut a := 0\n\nguard b_mu:\n    mut b := 0\n\nstruct Acct:\n    guard mu:\n        mut n: Int\n\nfn one():\n    locked a_mu:\n        locked b_mu:\n            b = a\n\nfn two():\n    locked a_mu:\n        locked b_mu:\n            a = b\n\nfn transfer(x: Acct, y: Acct):\n    locked x.mu:\n        locked y.mu:\n            y.n = x.n\n\nfn own(b_mu: Mutex):\n    locked b_mu:\n        locked a_mu:\n            a = 1\n\nfn main():\n    return\n' > "$$tmpdir/lint_order_ok.pith"; \
	set +e; \
	order_out=$$(./target/release/pith lint --json "$$tmpdir/lint_order.pith" 2>/dev/null); \
	order_ok_out=$$(./target/release/pith lint --json "$$tmpdir/lint_order_ok.pith" 2>/dev/null); \
	set -e; \
	case "$$order_out" in *'"code":"E311"'*) pass=$$((pass+1)); echo "ok   lint opposite lock order through a call";; *) echo "FAIL lint opposite lock order through a call"; fail=$$((fail+1));; esac; \
	case "$$order_ok_out" in *'"code":"E311"'*) echo "FAIL lint one lock order, same-struct nesting and a local mutex exempt"; fail=$$((fail+1));; *) pass=$$((pass+1)); echo "ok   lint one lock order, same-struct nesting and a local mutex exempt";; esac; \
	printf 'guard log_mu:\n    mut lines := 0\n\nstruct Codec:\n    guard mu:\n        mut n: Int\n\nimpl Codec:\n    fn bump():\n        locked self.mu:\n            self.n = self.n + 1\n\n    fn twice():\n        locked self.mu:\n            self.bump()\n\nfn note():\n    locked log_mu:\n        lines = lines + 1\n\nfn flush():\n    locked log_mu:\n        note()\n\nfn main():\n    return\n' > "$$tmpdir/lint_reentry.pith"; \
	printf 'struct Codec:\n    guard mu:\n        mut n: Int\n\nimpl Codec:\n    fn bump():\n        locked self.mu:\n            self.n = self.n + 1\n\n    fn bump_locked() holding self.mu:\n        self.n = self.n + 1\n\n    fn twice():\n        locked self.mu:\n            self.bump_locked()\n        self.bump()\n\nfn move(a: Codec, b: Codec):\n    locked a.mu:\n        b.bump()\n\nfn main():\n    return\n' > "$$tmpdir/lint_reentry_ok.pith"; \
	set +e; \
	reentry_out=$$(./target/release/pith lint --json "$$tmpdir/lint_reentry.pith" 2>/dev/null); \
	reentry_ok_out=$$(./target/release/pith lint --json "$$tmpdir/lint_reentry_ok.pith" 2>/dev/null); \
	set -e; \
	reentry_lines=$$(printf '%s' "$$reentry_out" | grep -o '"code":"E312"[^}]*"line":[0-9]*' | grep -o '"line":[0-9]*' | sort | tr '\n' ' '); \
	case "$$reentry_lines" in '"line":15 "line":23 ') pass=$$((pass+1)); echo "ok   lint call that retakes a held mutex";; *) echo "FAIL lint call that retakes a held mutex ($$reentry_lines)"; fail=$$((fail+1));; esac; \
	case "$$reentry_ok_out" in *'"code":"E312"'*) echo "FAIL lint holding helper and other-value call exempt"; fail=$$((fail+1));; *) pass=$$((pass+1)); echo "ok   lint holding helper and other-value call exempt";; esac; \
	printf 'test "a first":\n    assert(true)\ntest "b fails":\n    assert(false)\ntest "c after failure":\n    assert(true)\n' > "$$tmpdir/harness.pith"; \
	set +e; \
	out=$$(./target/release/pith test "$$tmpdir/harness.pith" 2>&1); \
	status=$$?; \
	set -e; \
	ln -s "$$PWD" "$$tmpdir/checkout"; \
	for module in bytes runtime/handle_table; do \
		if ./target/release/pith check "$$tmpdir/checkout/std/$$module.pith" >/dev/null 2>&1; then pass=$$((pass+1)); echo "ok   std/$$module.pith through a symlink"; else echo "FAIL std/$$module.pith through a symlink"; fail=$$((fail+1)); fi; \
	done; \
	if [ $$status -ne 0 ] && echo "$$out" | grep -q "c after failure ... ok" && echo "$$out" | grep -q "2 passed, 1 failed"; then pass=$$((pass+1)); echo "ok   test harness runs every test after a failure"; else echo "FAIL test harness record-and-continue"; echo "$$out"; fail=$$((fail+1)); fi; \
	printf 'test "equal lists match":\n    assert_eq([1, 2, 3], [1, 2, 3])\ntest "unequal lists differ":\n    assert_eq([1, 2], [1, 3])\n' > "$$tmpdir/eq.pith"; \
	set +e; \
	out=$$(./target/release/pith test "$$tmpdir/eq.pith" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -ne 0 ] && echo "$$out" | grep -q "equal lists match ... ok" && echo "$$out" | grep -q "\[1, 2\] != \[1, 3\]"; then pass=$$((pass+1)); echo "ok   assert_eq compares collections by value"; else echo "FAIL assert_eq value equality"; echo "$$out"; fail=$$((fail+1)); fi; \
	set +e; \
	out=$$(./target/release/pith test "$$tmpdir/harness.pith" --filter "first" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 0 ] && echo "$$out" | grep -q "a first ... ok" && ! echo "$$out" | grep -q "c after failure" && echo "$$out" | grep -q "1 passed, 0 failed, 2 filtered out"; then pass=$$((pass+1)); echo "ok   test --filter runs only matching tests"; else echo "FAIL test --filter"; echo "$$out"; fail=$$((fail+1)); fi; \
	set +e; \
	out=$$(./target/release/pith test --filter "first" "$$tmpdir/harness.pith" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 0 ] && echo "$$out" | grep -q "1 passed, 0 failed, 2 filtered out"; then pass=$$((pass+1)); echo "ok   test --filter before the file"; else echo "FAIL test --filter before the file"; echo "$$out"; fail=$$((fail+1)); fi; \
	printf 'from std.testing import case, each\n\ntest "rows":\n    each([\n        case("alpha", 1),\n        case("beta", 2),\n], fn(n: Int) => n > 0)\n' > "$$tmpdir/rows.pith"; \
	set +e; \
	out=$$(./target/release/pith test "$$tmpdir/rows.pith" --filter "rows / beta" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 0 ] && echo "$$out" | grep -q "\[2\] beta" && ! echo "$$out" | grep -q "alpha" && echo "$$out" | grep -q "rows ... ok"; then pass=$$((pass+1)); echo "ok   test --filter selects one table row"; else echo "FAIL test --filter table row"; echo "$$out"; fail=$$((fail+1)); fi; \
	printf 'test "runs":\n    assert(true)\ntest "skips":\n    skip_test("not today")\n    assert(false)\n' > "$$tmpdir/skip.pith"; \
	set +e; \
	out=$$(./target/release/pith test "$$tmpdir/skip.pith" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 0 ] && echo "$$out" | grep -q "skips ... skipped (not today)" && echo "$$out" | grep -q "1 passed, 0 failed, 1 skipped"; then pass=$$((pass+1)); echo "ok   skip_test skips a test without failing the run"; else echo "FAIL skip_test"; echo "$$out"; fail=$$((fail+1)); fi; \
	printf 'func main 0 int\ncall 1 helper int 0\nret 1\nendfunc\nfunc helper 0 int\ncall 1 pith_no_such_runtime_fn int 0\nret 1\nendfunc\n' > "$$tmpdir/unknown_call.ir"; \
	set +e; \
	out=$$(./target/release/pith build-ir "$$tmpdir/unknown_call.ir" "$$tmpdir/unknown_call" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -ne 0 ] && echo "$$out" | grep -q "call to unknown function 'pith_no_such_runtime_fn' in helper" && [ ! -e "$$tmpdir/unknown_call" ]; then pass=$$((pass+1)); echo "ok   unknown runtime call fails the build"; else echo "FAIL unknown runtime call"; echo "$$out"; fail=$$((fail+1)); fi; \
	printf 'func main 0 int\niconst 1 0\nret 1\nendfunc\nfunc unused 0 int\ncall 1 pith_no_such_runtime_fn int 0\nret 1\nendfunc\n' > "$$tmpdir/dead_call.ir"; \
	set +e; \
	out=$$(./target/release/pith build-ir "$$tmpdir/dead_call.ir" "$$tmpdir/dead_call" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 0 ] && [ -x "$$tmpdir/dead_call" ]; then pass=$$((pass+1)); echo "ok   unreachable unknown call builds"; else echo "FAIL unreachable unknown call"; echo "$$out"; fail=$$((fail+1)); fi; \
	for bad in "store at 1" "sstore 2 0 1" "call 3 pith_print_cstr void 1 1" "array_copy 1 2 8" "array_load 3 i64 1 2 2 trap" "ret 1"; do \
		printf 'func main 0 int\narray xs 8\narray_addr 1 xs\niconst 2 0\n%s\nret 2\nendfunc\n' "$$bad" > "$$tmpdir/array.ir"; \
		for inline in 0 1; do \
			set +e; \
			out=$$(PITH_INLINE=$$inline ./target/release/pith build-ir "$$tmpdir/array.ir" "$$tmpdir/array" 2>&1); \
			status=$$?; \
			set -e; \
			if [ $$status -ne 0 ] && echo "$$out" | grep -qF "main: \`$$bad\` has " && [ ! -e "$$tmpdir/array" ]; then pass=$$((pass+1)); echo "ok   an address is refused in \`$$bad\` (PITH_INLINE=$$inline)"; else echo "FAIL an address in \`$$bad\`"; echo "$$out"; fail=$$((fail+1)); fi; \
		done; \
	done; \
	mkdir -p "$$tmpdir/abi/compiler/bootstrap" "$$tmpdir/abi/target/release"; \
	cp target/release/pith "$$tmpdir/abi/target/release/pith"; \
	printf 'runtime_abi 0000000000000000\nfunc main 0 int\niconst 1 0\nret 1\nendfunc\n' > "$$tmpdir/abi/compiler/bootstrap/ir_driver.ir"; \
	printf 'fn main():\n    print("hi")\n' > "$$tmpdir/abi/prog.pith"; \
	set +e; \
	out=$$(cd "$$tmpdir/abi" && ./target/release/pith compile prog.pith prog 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -ne 0 ] && echo "$$out" | grep -q "ir_driver.ir was generated against runtime ABI 0000000000000000" && [ ! -e "$$tmpdir/abi/compiler/ir_driver" ]; then pass=$$((pass+1)); echo "ok   seed for another runtime abi is refused"; else echo "FAIL seed runtime abi"; echo "$$out"; fail=$$((fail+1)); fi; \
	cp compiler/ir_driver compiler/pith_main "$$tmpdir/abi/compiler/"; \
	set +e; \
	out=$$(cd "$$tmpdir/abi" && ./target/release/pith compile prog.pith prog 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -ne 0 ] && echo "$$out" | grep -q "compiler/ir_driver has no runtime ABI record" && [ ! -e "$$tmpdir/abi/prog" ]; then pass=$$((pass+1)); echo "ok   unrecorded driver is not trusted"; else echo "FAIL unrecorded driver"; echo "$$out"; fail=$$((fail+1)); fi; \
	mkdir -p "$$tmpdir/untrusted_cwd/compiler"; \
	printf '#!/bin/sh\necho PWNED > "%s/untrusted_cwd/pwned"\nexit 1\n' "$$tmpdir" > "$$tmpdir/untrusted_cwd/compiler/ir_driver"; \
	chmod +x "$$tmpdir/untrusted_cwd/compiler/ir_driver"; \
	printf 'fn main():\n    print("safe")\n' > "$$tmpdir/untrusted_cwd/prog.pith"; \
	set +e; \
	out=$$(cd "$$tmpdir/untrusted_cwd" && env -u PITH_HOME -u PITH_IR_DRIVER -u PITH_SELF_HOST $(CURDIR)/target/release/pith build prog.pith 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 0 ] && [ ! -e "$$tmpdir/untrusted_cwd/pwned" ] && [ "$$("$$tmpdir/untrusted_cwd/prog")" = "safe" ]; then pass=$$((pass+1)); echo "ok   untrusted cwd compiler driver is ignored"; else echo "FAIL untrusted cwd driver"; echo "$$out"; fail=$$((fail+1)); fi; \
	set +e; \
	out=$$(./target/release/pith build-ir "$$tmpdir/abi/compiler/bootstrap/ir_driver.ir" "$$tmpdir/abi/out" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -ne 0 ] && echo "$$out" | grep -q "compiled against runtime ABI 0000000000000000"; then pass=$$((pass+1)); echo "ok   ir for another runtime abi is refused"; else echo "FAIL ir runtime abi"; echo "$$out"; fail=$$((fail+1)); fi; \
	mkdir -p "$$tmpdir/dir.pith"; \
	printf 'fn main():\n    print("nested")\n' > "$$tmpdir/dir.pith/hello.pith"; \
	set +e; \
	out=$$(./target/release/pith build "$$tmpdir/dir.pith/hello.pith" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 0 ] && [ "$$("$$tmpdir/dir.pith/hello")" = "nested" ]; then pass=$$((pass+1)); echo "ok   build strips only the trailing .pith"; else echo "FAIL build in a .pith directory"; echo "$$out"; fail=$$((fail+1)); fi; \
	printf 'fn main():\n    print("x")\n' > "$$tmpdir/noext"; \
	set +e; \
	out=$$(./target/release/pith build "$$tmpdir/noext" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -ne 0 ] && echo "$$out" | grep -q "does not end in .pith" && grep -q 'print("x")' "$$tmpdir/noext"; then pass=$$((pass+1)); echo "ok   build keeps a source without .pith"; else echo "FAIL build without .pith"; echo "$$out"; fail=$$((fail+1)); fi; \
	mkdir -p "$$tmpdir/out"; \
	set +e; \
	out=$$(./target/release/pith build "$$tmpdir/dir.pith/hello.pith" -o "$$tmpdir/out/named" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 0 ] && [ "$$("$$tmpdir/out/named")" = "nested" ]; then pass=$$((pass+1)); echo "ok   build -o names the executable"; else echo "FAIL build -o"; echo "$$out"; fail=$$((fail+1)); fi; \
	set +e; \
	out=$$(./target/release/pith compile "$$tmpdir/dir.pith/hello.pith" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 1 ] && echo "$$out" | grep -q "compile requires a source file and an output path"; then pass=$$((pass+1)); echo "ok   compile needs an output"; else echo "FAIL compile needs an output"; echo "$$out"; fail=$$((fail+1)); fi; \
	printf '#!/bin/sh\nexec "$$PITH_NATIVE" "$$@"\n' > "$$tmpdir/old_main"; chmod +x "$$tmpdir/old_main"; \
	set +e; \
	out=$$(PITH_SELF_HOST="$$tmpdir/old_main" timeout 20 ./target/release/pith build "$$tmpdir/dir.pith/hello.pith" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 1 ] && echo "$$out" | grep -q "old_main is older than this pith"; then pass=$$((pass+1)); echo "ok   an old command line does not start itself again"; else echo "FAIL an old command line"; echo "$$out"; fail=$$((fail+1)); fi; \
	set +e; \
	out=$$(./target/release/pith build --release "$$tmpdir/dir.pith/hello.pith" -o "$$tmpdir/out/release" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 0 ] && [ "$$("$$tmpdir/out/release")" = "nested" ]; then pass=$$((pass+1)); echo "ok   build --release"; \
	elif [ $$status -ne 0 ] && echo "$$out" | grep -q "needs LLVM .* or later, and it was not found"; then pass=$$((pass+1)); echo "ok   build --release says that llvm is missing"; \
	else echo "FAIL build --release"; echo "$$out"; fail=$$((fail+1)); fi; \
	set +e; \
	out=$$(./target/release/pith build "$$tmpdir/dir.pith/hello.pith" --relase 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -ne 0 ] && echo "$$out" | grep -q "unknown option '--relase' for build"; then pass=$$((pass+1)); echo "ok   build refuses an unknown option"; else echo "FAIL build unknown option"; echo "$$out"; fail=$$((fail+1)); fi; \
	set +e; \
	out=$$(./target/release/pith run "$$tmpdir/dir.pith/hello.pith" -o x 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -ne 0 ] && echo "$$out" | grep -q "unknown option '-o' for run"; then pass=$$((pass+1)); echo "ok   run refuses an unknown option"; else echo "FAIL run unknown option"; echo "$$out"; fail=$$((fail+1)); fi; \
	set +e; \
	out=$$(./target/release/pith test "$$tmpdir/harness.pith" --fliter first 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -ne 0 ] && echo "$$out" | grep -q "unknown option '--fliter' for test"; then pass=$$((pass+1)); echo "ok   test refuses an unknown option"; else echo "FAIL test unknown option"; echo "$$out"; fail=$$((fail+1)); fi; \
	for cmd in run build check doc lex parse; do \
		set +e; \
		out=$$(./target/release/pith $$cmd "$$tmpdir/missing.pith" 2>&1); \
		status=$$?; \
		set -e; \
		if [ $$status -ne 0 ] && echo "$$out" | grep -qi "error.*read.*$$tmpdir/missing.pith" && ! echo "$$out" | grep -q "compiler bug"; then pass=$$((pass+1)); echo "ok   $$cmd names a missing file"; else echo "FAIL $$cmd missing file"; echo "$$out"; fail=$$((fail+1)); fi; \
	done; \
	mkdir -p "$$tmpdir/runtmp"; \
	set +e; \
	out=$$(TMPDIR="$$tmpdir/runtmp" ./target/release/pith run "$$tmpdir/dir.pith/hello.pith" 2>&1); \
	status=$$?; \
	TMPDIR="$$tmpdir/runtmp" PITH_KEEP_RUN_ARTIFACTS=1 ./target/release/pith run "$$tmpdir/dir.pith/hello.pith" >/dev/null 2>&1; \
	set -e; \
	entries=$$(find "$$tmpdir/runtmp" -mindepth 1 -maxdepth 1 | wc -l); \
	private=$$(find "$$tmpdir/runtmp" -mindepth 1 -maxdepth 1 -type d -name 'pith_run_*' -perm 700 | wc -l); \
	if [ $$status -eq 0 ] && [ "$$out" = "nested" ] && [ $$entries -eq 1 ] && [ $$private -eq 1 ]; then pass=$$((pass+1)); echo "ok   run builds in a private directory"; else echo "FAIL run private directory"; echo "$$out"; ls -la "$$tmpdir/runtmp"; fail=$$((fail+1)); fi; \
	printf 'fn main():\n    print("ok")\n' > "$$tmpdir/clean.pith"; \
	printf '#regular\nfn main():\n    print("x")\n' > "$$tmpdir/unformatted.pith"; \
	set +e; \
	out=$$(./target/release/pith lint "$$tmpdir/clean.pith" "$$tmpdir/lint_pos.pith" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -ne 0 ] && echo "$$out" | grep -q "E300"; then pass=$$((pass+1)); echo "ok   lint checks every file"; else echo "FAIL lint every file"; echo "$$out"; fail=$$((fail+1)); fi; \
	set +e; \
	out=$$(./target/release/pith fmt --check "$$tmpdir/clean.pith" "$$tmpdir/unformatted.pith" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -ne 0 ] && echo "$$out" | grep -q "unformatted.pith needs formatting"; then pass=$$((pass+1)); echo "ok   fmt --check checks every file"; else echo "FAIL fmt --check every file"; echo "$$out"; fail=$$((fail+1)); fi; \
	set +e; \
	out=$$(./target/release/pith lint "$$tmpdir/clean.pith" "$$tmpdir/clean.pith" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 0 ]; then pass=$$((pass+1)); echo "ok   lint passes when every file passes"; else echo "FAIL lint all clean"; echo "$$out"; fail=$$((fail+1)); fi; \
	set +e; \
	out=$$(./target/release/pith lint "$$tmpdir/clean.pith" "$$tmpdir/missing.pith" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -ne 0 ] && echo "$$out" | grep -q "cannot read $$tmpdir/missing.pith"; then pass=$$((pass+1)); echo "ok   lint names a missing file"; else echo "FAIL lint missing file"; echo "$$out"; fail=$$((fail+1)); fi; \
	mkdir -p "$$tmpdir/elsewhere"; \
	printf 'import std.json as json\n\nfn main():\n    print("away " + json.encode(json.make_int(1)))\n' > "$$tmpdir/elsewhere/away.pith"; \
	set +e; \
	out=$$(cd "$$tmpdir/elsewhere" && env -u PITH_HOME -u PITH_IR_DRIVER -u PITH_SELF_HOST $(CURDIR)/target/release/pith build away.pith -o away 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 0 ] && [ "$$("$$tmpdir/elsewhere/away")" = "away 1" ]; then pass=$$((pass+1)); echo "ok   build outside the checkout"; else echo "FAIL build outside the checkout"; echo "$$out"; fail=$$((fail+1)); fi; \
	set +e; \
	out=$$(cd "$$tmpdir/elsewhere" && env -u PITH_HOME -u PITH_SELF_HOST $(CURDIR)/target/release/pith check away.pith 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 0 ]; then pass=$$((pass+1)); echo "ok   check outside the checkout"; else echo "FAIL check outside the checkout"; echo "$$out"; fail=$$((fail+1)); fi; \
	set +e; \
	out=$$(cd "$$tmpdir/elsewhere" && PITH_IR_DRIVER="$$tmpdir/no_driver" $(CURDIR)/target/release/pith build away.pith 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -ne 0 ] && echo "$$out" | grep -q "PITH_IR_DRIVER is set to $$tmpdir/no_driver, which does not exist"; then pass=$$((pass+1)); echo "ok   a missing PITH_IR_DRIVER is named"; else echo "FAIL a missing PITH_IR_DRIVER is named"; echo "$$out"; fail=$$((fail+1)); fi; \
	mkdir "$$tmpdir/builds"; printf 'fn main():\n    print("up")\n    sleep(3000)\n' > "$$tmpdir/sleeper.pith"; \
	TMPDIR="$$tmpdir/builds" ./target/release/pith run "$$tmpdir/sleeper.pith" > "$$tmpdir/sleeper.out" 2>&1 & pid=$$!; \
	for _ in $$(seq 100); do if grep -q up "$$tmpdir/sleeper.out"; then break; fi; sleep 0.1; done; \
	built=$$(ls -A "$$tmpdir/builds"); kill -TERM $$pid; \
	set +e; wait $$pid; status=$$?; set -e; \
	if [ $$status -eq 143 ] && [ -n "$$built" ] && [ -z "$$(ls -A "$$tmpdir/builds")" ]; then pass=$$((pass+1)); echo "ok   a signal leaves no build directory"; else echo "FAIL a signal leaves no build directory (status $$status)"; ls -A "$$tmpdir/builds"; fail=$$((fail+1)); fi; \
	printf 'import cyc_b\n\nfn main():\n    return\n' > "$$tmpdir/cyc_a.pith"; \
	printf 'import cyc_a\n\npub fn ping() -> Int:\n    return 1\n' > "$$tmpdir/cyc_b.pith"; \
	set +e; \
	cyc_imp_out=$$(./target/release/pith check --json "$$tmpdir/cyc_a.pith" 2>&1); \
	cyc_imp_status=$$?; \
	set -e; \
	if [ $$cyc_imp_status -ne 0 ] && echo "$$cyc_imp_out" | grep -q '"code":"E235"'; then pass=$$((pass+1)); echo "ok   import cycle reports E235"; else echo "FAIL import cycle reports E235"; echo "$$cyc_imp_out"; fail=$$((fail+1)); fi; \
	printf 'pub fn leaf() -> Int:\n    return 1\n' > "$$tmpdir/dia_leaf.pith"; \
	printf 'import dia_leaf\n\npub fn left() -> Int:\n    return dia_leaf.leaf()\n' > "$$tmpdir/dia_l.pith"; \
	printf 'import dia_leaf\n\npub fn right() -> Int:\n    return dia_leaf.leaf()\n' > "$$tmpdir/dia_r.pith"; \
	printf 'import dia_l\nimport dia_r\n\nfn main():\n    n := dia_l.left() + dia_r.right()\n    print("{n}")\n' > "$$tmpdir/dia_top.pith"; \
	set +e; \
	dia_out=$$(./target/release/pith check "$$tmpdir/dia_top.pith" 2>&1); \
	dia_status=$$?; \
	set -e; \
	if [ $$dia_status -eq 0 ]; then pass=$$((pass+1)); echo "ok   diamond import is not a cycle"; else echo "FAIL diamond import"; echo "$$dia_out"; fail=$$((fail+1)); fi; \
	pith_abs=$$(pwd)/target/release/pith; \
	mkdir -p "$$tmpdir/pkgwork"; \
	set +e; \
	(cd "$$tmpdir/pkgwork" && env -u PITH_SELF_HOST -u PITH_IR_DRIVER -u PITH_HOME "$$pith_abs" new "../escape") >/dev/null 2>&1; \
	bad_new1=$$?; \
	(cd "$$tmpdir/pkgwork" && env -u PITH_SELF_HOST -u PITH_IR_DRIVER -u PITH_HOME "$$pith_abs" new "-bad") >/dev/null 2>&1; \
	bad_new2=$$?; \
	(cd "$$tmpdir/pkgwork" && env -u PITH_SELF_HOST -u PITH_IR_DRIVER -u PITH_HOME "$$pith_abs" new sample_pkg) >/dev/null 2>&1; \
	good_new=$$?; \
	insp_api=$$(cd "$$tmpdir/pkgwork/sample_pkg" && env -u PITH_SELF_HOST -u PITH_IR_DRIVER -u PITH_HOME "$$pith_abs" package inspect --api 2>&1); \
	insp_api_st=$$?; \
	insp_files=$$(cd "$$tmpdir/pkgwork/sample_pkg" && env -u PITH_SELF_HOST -u PITH_IR_DRIVER -u PITH_HOME "$$pith_abs" package inspect --files 2>&1); \
	insp_files_st=$$?; \
	set -e; \
	if [ $$bad_new1 -ne 0 ] && [ $$bad_new2 -ne 0 ] && [ $$good_new -eq 0 ]; then pass=$$((pass+1)); echo "ok   pith new validates package name"; else echo "FAIL pith new validates package name ($$bad_new1 $$bad_new2 $$good_new)"; fail=$$((fail+1)); fi; \
	if [ $$insp_api_st -eq 0 ] && echo "$$insp_api" | grep -q "pub fn hello" && [ $$insp_files_st -eq 0 ] && echo "$$insp_files" | grep -q "lib.pith"; then pass=$$((pass+1)); echo "ok   package inspect --api/--files without pkg name"; else echo "FAIL package inspect flags ($$insp_api_st $$insp_files_st)"; echo "$$insp_api"; echo "$$insp_files"; fail=$$((fail+1)); fi; \
	details=$$(cat tests/count_marks/findings.expected); \
	short=$$(grep -v -e '^  join: ' -e '^  undecided fn: ' tests/count_marks/findings.expected); \
	for mode in 1 2 only; do \
		if [ $$mode = 2 ]; then want=$$details; else want=$$short; fi; \
		set +e; \
		out=$$(env -u PITH_COUNT_CHECKER PITH_CHECK_COUNTS=$$mode ./target/release/pith build-ir tests/count_marks/findings.ir "$$tmpdir/findings" 2>&1); \
		status=$$?; \
		set -e; \
		case "$$mode $$status $$out" in "1 0 "*"$$want"* | "2 0 "*"$$want"* | "only 1 "*"$$want"*"stopped after the count check"*) pass=$$((pass+1)); echo "ok   count check $$mode";; *) echo "FAIL count check $$mode, exit $$status: $$out"; fail=$$((fail+1));; esac; \
	done; \
	for checker in /nonexistent /bin/false /bin/true; do \
		set +e; \
		out=$$(PITH_COUNT_CHECKER=$$checker PITH_CHECK_COUNTS=1 ./target/release/pith build-ir tests/count_marks/findings.ir "$$tmpdir/findings" 2>&1); \
		status=$$?; \
		set -e; \
		case "$$status $$out" in "1 "*"$$checker"*) pass=$$((pass+1)); echo "ok   count checker $$checker is an error";; *) echo "FAIL count checker $$checker is an error (exit $$status): $$out"; fail=$$((fail+1));; esac; \
	done; \
	echo "$$pass passed, $$fail failed"; \
	if [ $$fail -gt 0 ]; then exit 1; fi; \
	echo "all native cli regressions passed"
	@$(MAKE) --no-print-directory package-regressions-only

package-regressions: build self-host self-host-ir-driver package-regressions-only

package-regressions-only:
	@sh tooling/test_packages.sh

cli-regressions-self: self-host cli-regressions-self-only

cli-regressions-self-only:
	@echo "--- cli regressions (self-hosted wrapper) ---"
	@tmpdir=$$(mktemp -d /tmp/pith-cli-regressions-self-XXXXXX); \
	trap 'rm -rf "$$tmpdir"' EXIT; \
	printf 'fn main() -> Int!:\n    return missing_name\n' > "$$tmpdir/bad.pith"; \
	printf 'test "broken":\n    assert_eq(1 + 1, 3)\n' > "$$tmpdir/fail_test.pith"; \
	pass=0; fail=0; \
	set +e; \
	./compiler/pith_main run "$$tmpdir/bad.pith" >/dev/null 2>&1; \
	status=$$?; \
	set -e; \
	if [ $$status -ne 0 ]; then pass=$$((pass+1)); echo "ok   run compile failure"; else echo "FAIL run compile failure"; fail=$$((fail+1)); fi; \
	set +e; \
	./compiler/pith_main check "$$tmpdir/bad.pith" >/dev/null 2>&1; \
	status=$$?; \
	set -e; \
	if [ $$status -ne 0 ]; then pass=$$((pass+1)); echo "ok   check failure"; else echo "FAIL check failure"; fail=$$((fail+1)); fi; \
	set +e; \
	./compiler/pith_main test tests/cases/test_test_declarations.pith >/dev/null 2>&1; \
	status=$$?; \
	set -e; \
	if [ $$status -eq 0 ]; then pass=$$((pass+1)); echo "ok   test declarations pass"; else echo "FAIL test declarations pass"; fail=$$((fail+1)); fi; \
	set +e; \
	./compiler/pith_main test "$$tmpdir/fail_test.pith" >/dev/null 2>&1; \
	status=$$?; \
	set -e; \
	if [ $$status -ne 0 ]; then pass=$$((pass+1)); echo "ok   test declarations fail"; else echo "FAIL test declarations fail"; fail=$$((fail+1)); fi; \
	printf '## doc comment stays doubled\n#regular gets a space\nfn main():\n    print("x")\n' > "$$tmpdir/fmt_doc.pith"; \
	./compiler/pith_main fmt "$$tmpdir/fmt_doc.pith" >/dev/null 2>&1; \
	if head -1 "$$tmpdir/fmt_doc.pith" | grep -q '^## doc' && sed -n 2p "$$tmpdir/fmt_doc.pith" | grep -q '^# regular'; then \
		pass=$$((pass+1)); echo "ok   fmt preserves doc comments"; \
	else \
		echo "FAIL fmt preserves doc comments"; fail=$$((fail+1)); \
	fi; \
	printf 'fn main():\n    print("wrapped")\n' > "$$tmpdir/wrapped.pith"; \
	set +e; \
	out=$$(./compiler/pith_main build "$$tmpdir/wrapped.pith" -o "$$tmpdir/wrapped_out" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 0 ] && [ "$$("$$tmpdir/wrapped_out")" = "wrapped" ]; then pass=$$((pass+1)); echo "ok   build forwards -o"; else echo "FAIL build forwards -o"; echo "$$out"; fail=$$((fail+1)); fi; \
	printf 'fn main():\n    ids: Set[Int] := {}\n    names: Set[String] := {}\n    for i in 0..50:\n        ids.add(i)\n        names.add("name {i}")\n    for id in ids:\n        print("{id}")\n    for name in names:\n        print(name)\n    for i in 0..50:\n        few: Set[Int] := {i, i + 100, i + 200, i + 300}\n        for id in few:\n            print("{id}")\n    for i in 0..50:\n        few: Set[String] := {"a{i}", "b{i}", "c{i}", "d{i}"}\n        for name in few:\n            print(name)\n' > "$$tmpdir/order.pith"; \
	set +e; \
	./compiler/pith_main build "$$tmpdir/order.pith" -o "$$tmpdir/order" >/dev/null 2>&1; \
	for i in 1 2; do \
		env -u PITH_HASH_SEED "$$tmpdir/order" > "$$tmpdir/order.$$i"; \
		PITH_HASH_SEED=7 "$$tmpdir/order" > "$$tmpdir/order.seed$$i"; \
	done; \
	others=0; \
	for lines in 1,50 51,100 101,300 301,500; do \
		sed -n "$${lines}p" "$$tmpdir/order.1" > "$$tmpdir/order.part1"; \
		sed -n "$${lines}p" "$$tmpdir/order.2" > "$$tmpdir/order.part2"; \
		if [ -s "$$tmpdir/order.part1" ] && ! cmp -s "$$tmpdir/order.part1" "$$tmpdir/order.part2"; then others=$$((others+1)); fi; \
	done; \
	if [ $$others -eq 4 ] && cmp -s "$$tmpdir/order.seed1" "$$tmpdir/order.seed2"; then \
		pass=$$((pass+1)); echo "ok   a set has another order in each run"; \
	else \
		echo "FAIL a set has another order in each run"; fail=$$((fail+1)); \
	fi; \
	set -e; \
	mkdir -p "$$tmpdir/elsewhere/lone"; \
	printf 'import std.json as json\n\nfn main():\n    print("away " + json.encode(json.make_int(1)))\n' > "$$tmpdir/elsewhere/away.pith"; \
	set +e; \
	out=$$(cd "$$tmpdir/elsewhere" && env -u PITH_HOME -u PITH_NATIVE $(CURDIR)/compiler/pith_main build away.pith -o away 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 0 ] && [ "$$("$$tmpdir/elsewhere/away")" = "away 1" ]; then pass=$$((pass+1)); echo "ok   build outside the checkout"; else echo "FAIL build outside the checkout"; echo "$$out"; fail=$$((fail+1)); fi; \
	set +e; \
	out=$$(cd "$$tmpdir/elsewhere" && env -u PITH_HOME $(CURDIR)/compiler/pith_main check away.pith 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 0 ]; then pass=$$((pass+1)); echo "ok   check outside the checkout"; else echo "FAIL check outside the checkout"; echo "$$out"; fail=$$((fail+1)); fi; \
	cp compiler/pith_main "$$tmpdir/elsewhere/lone/pith_main"; \
	set +e; \
	out=$$(cd "$$tmpdir/elsewhere" && env -u PITH_HOME -u PITH_NATIVE lone/pith_main run away.pith 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 1 ] && echo "$$out" | grep -Fq "cannot find the native pith backend; tried lone/../target/release/pith, lone/../bin/pith, lone/pith" && ! echo "$$out" | grep -Fq " ./target/release/pith"; then pass=$$((pass+1)); echo "ok   a missing backend names the paths tried"; else echo "FAIL a missing backend names the paths tried"; echo "$$out"; fail=$$((fail+1)); fi; \
	set +e; \
	out=$$(PITH_NATIVE="$$tmpdir/no_backend" ./compiler/pith_main run "$$tmpdir/elsewhere/away.pith" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 1 ] && echo "$$out" | grep -q "PITH_NATIVE is set to $$tmpdir/no_backend, which does not exist"; then pass=$$((pass+1)); echo "ok   a missing PITH_NATIVE is named"; else echo "FAIL a missing PITH_NATIVE is named"; echo "$$out"; fail=$$((fail+1)); fi; \
	set +e; \
	out=$$(PITH_BACKEND=cranelift ./compiler/pith_main run "$$tmpdir/elsewhere/away.pith" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 0 ]; then pass=$$((pass+1)); echo "ok   PITH_BACKEND is not taken for a path"; else echo "FAIL PITH_BACKEND is not taken for a path"; echo "$$out"; fail=$$((fail+1)); fi; \
	printf '# doc\n\n```pith\nx := 1\n```\n\ntext\n\n```pith\nimport std.markdown as markdown\n\npage := markdown.to_htm("a")\n```\n\n```pith no-check\nnot pith at all\n```\n' > "$$tmpdir/stale.md"; \
	set +e; \
	out=$$(./compiler/pith_main doc --check "$$tmpdir/stale.md" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 1 ] && echo "$$out" | grep -q "stale.md:12:9: error\[E201\]: undefined function: markdown.to_htm" && echo "$$out" | grep -q "1 of 2 pith blocks do not check"; then pass=$$((pass+1)); echo "ok   doc --check reports a stale markdown example at its line"; else echo "FAIL doc --check reports a stale markdown example at its line"; echo "$$out"; fail=$$((fail+1)); fi; \
	printf '```pith\nimport std.markdown as markdown\n\npage := markdown.to_html("a")\n```\n' > "$$tmpdir/fresh.md"; \
	set +e; \
	out=$$(./compiler/pith_main doc --check "$$tmpdir/fresh.md" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 0 ] && echo "$$out" | grep -q "fresh.md: ok (1 pith blocks checked, 0 skipped)"; then pass=$$((pass+1)); echo "ok   doc --check passes a markdown file that checks"; else echo "FAIL doc --check passes a markdown file that checks"; echo "$$out"; fail=$$((fail+1)); fi; \
	set +e; \
	out=$$(NO_COLOR= ./compiler/pith_main doc markdown 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 0 ] && [ "$$(echo "$$out" | head -1)" = "# Markdown" ] && ! echo "$$out" | grep -q "$$(printf '\033')"; then pass=$$((pass+1)); echo "ok   doc shows a guide as plain text off a terminal"; else echo "FAIL doc shows a guide as plain text off a terminal"; echo "$$out" | head -5; fail=$$((fail+1)); fi; \
	printf '# Title\n\n| a | b |\n| - | - |\n| 1 | 2 |\n' > "$$tmpdir/page.md"; \
	set +e; \
	out=$$(./compiler/pith_main doc "$$tmpdir/page.md" 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 0 ] && [ "$$out" = "$$(printf '# Title\n\na │ b\n──┼──\n1 │ 2')" ]; then pass=$$((pass+1)); echo "ok   doc shows a markdown file"; else echo "FAIL doc shows a markdown file"; echo "$$out"; fail=$$((fail+1)); fi; \
	set +e; \
	out=$$(./compiler/pith_main doc no_such_guide 2>&1); \
	status=$$?; \
	set -e; \
	if [ $$status -eq 1 ] && echo "$$out" | grep -q "no guide named 'no_such_guide'; the guides are .*markdown"; then pass=$$((pass+1)); echo "ok   doc names the guides when one is missing"; else echo "FAIL doc names the guides when one is missing"; echo "$$out"; fail=$$((fail+1)); fi; \
	echo "$$pass passed, $$fail failed"; \
	if [ $$fail -gt 0 ]; then exit 1; fi; \
	echo "all self-host cli regressions passed"

ir-contract-regressions: self-host ir-contract-regressions-only

ir-contract-regressions-only:
	@echo "--- combined ir contract checks ---"
	@pass=0; fail=0; \
	http_ir=$$(mktemp /tmp/pith-http-api-ir-XXXXXX); \
	higher_order_ir=$$(mktemp /tmp/pith-higher-order-ir-XXXXXX); \
	list_query_ir=$$(mktemp /tmp/pith-list-query-ir-XXXXXX); \
	trap 'rm -f "$$http_ir" "$$higher_order_ir" "$$list_query_ir"' EXIT; \
	if timeout 15 ./compiler/ir_driver --combined tests/cases/test_suite.pith | awk '/^field / && NF==4 { bad=1 } END { exit bad }'; then \
		pass=$$((pass+1)); echo "ok   no legacy short fields"; \
	else \
		echo "FAIL no legacy short fields"; fail=$$((fail+1)); \
	fi; \
	if timeout 60 ./compiler/ir_driver --combined examples/http_api.pith > "$$http_ir" && awk '/^call / && ($$3=="tcp_connect" || $$3=="tcp_listen") && $$4 != "result_int" { bad=1 } /^call / && $$3=="parse_int" && $$4 != "tuple" { bad=1 } END { exit bad }' "$$http_ir"; then \
		pass=$$((pass+1)); echo "ok   builtin result retkinds"; \
	else \
		echo "FAIL builtin result retkinds"; fail=$$((fail+1)); \
	fi; \
	if timeout 15 ./compiler/ir_driver --combined examples/concurrency.pith | awk 'BEGIN { m=0; w=0; s=0; bad=0 } /^call / && $$3=="Mutex" { if ($$4=="opaque:Mutex") m=1; else bad=1 } /^call / && $$3=="WaitGroup" { if ($$4=="opaque:WaitGroup") w=1; else bad=1 } /^call / && $$3=="Semaphore" { if ($$4=="opaque:Semaphore") s=1; else bad=1 } END { if (!m || !w || !s || bad) exit 1 }'; then \
		pass=$$((pass+1)); echo "ok   sync primitive opaque retkinds"; \
	else \
		echo "FAIL sync primitive opaque retkinds"; fail=$$((fail+1)); \
	fi; \
	if timeout 15 ./compiler/ir_driver --combined tests/cases/test_io_file_streams.pith | awk '/^call / && $$4 ~ /^[A-Z]/ { bad=1 } END { exit bad }'; then \
		pass=$$((pass+1)); echo "ok   no bare struct call retkinds"; \
	else \
		echo "FAIL no bare struct call retkinds"; fail=$$((fail+1)); \
	fi; \
	if timeout 15 ./compiler/ir_driver --combined examples/higher_order.pith > "$$higher_order_ir" && ! grep -Eq 'pith_list_(map|filter|reduce|each)' "$$higher_order_ir"; then \
		pass=$$((pass+1)); echo "ok   higher-order lists self-host"; \
	else \
		echo "FAIL higher-order lists self-host"; fail=$$((fail+1)); \
	fi; \
	if timeout 15 ./compiler/ir_driver --combined examples/string_collection_methods.pith > "$$list_query_ir" && ! grep -Eq 'list_(is_empty|contains|index_of)' "$$list_query_ir"; then \
		pass=$$((pass+1)); echo "ok   list query methods self-host"; \
	else \
		echo "FAIL list query methods self-host"; fail=$$((fail+1)); \
	fi; \
	if timeout 15 ./compiler/ir_driver --combined tests/cases/test_unit_variants.pith | awk '/^iconst / { slots=$$3 } /^call / && $$3=="pith_struct_alloc" && slots==1 { bad=1 } /^call / && $$3=="pith_unit_variant" { seen=1 } END { exit bad || !seen }'; then \
		pass=$$((pass+1)); echo "ok   a variant without fields allocates nothing"; \
	else \
		echo "FAIL a variant without fields allocates nothing"; fail=$$((fail+1)); \
	fi; \
	if timeout 15 ./compiler/ir_driver --combined tests/cases/test_array_indexes.pith | awk '/^func / { f=$$2 } /^array_(at|load|store) / { all[f]++; if ($$NF != "-") tests[f]++ } END { exit !(all["main.known"] > 10 && tests["main.known"] == 0 && all["main.tested"] == 4 && tests["main.tested"] == 4) }'; then \
		pass=$$((pass+1)); echo "ok   only an unknown array index is tested"; \
	else \
		echo "FAIL only an unknown array index is tested"; fail=$$((fail+1)); \
	fi; \
	if PITH_CHECK_COUNTS=only timeout 30 ./target/release/pith build tests/cases/test_await_ownership.pith 2>&1 | grep -q ' 0 unbalanced, 0 undecided'; then \
		pass=$$((pass+1)); echo "ok   an awaited value has a kind the count checker knows"; \
	else \
		echo "FAIL an awaited value has a kind the count checker knows"; fail=$$((fail+1)); \
	fi; \
	if timeout 15 ./compiler/ir_driver --combined tests/cases/test_map_count_result_fn.pith | grep -q 'map_add_or_insert'; then \
		pass=$$((pass+1)); echo "ok   map count-if fuses in result-returning fn (#1130)"; \
	else \
		echo "FAIL map count-if fuses in result-returning fn (#1130)"; fail=$$((fail+1)); \
	fi; \
	upsert_ir=$$(timeout 15 ./compiler/ir_driver --combined tests/cases/test_map_upsert_result_fn.pith); \
	if printf '%s\n' "$$upsert_ir" | grep -q 'map_try_upsert_add ' && printf '%s\n' "$$upsert_ir" | grep -q 'map_try_upsert_add_ikey ' && printf '%s\n' "$$upsert_ir" | grep -q 'map_try_upsert_add_bkey '; then \
		pass=$$((pass+1)); echo "ok   map upsert fuses in result-returning fn (#1130)"; \
	else \
		echo "FAIL map upsert fuses in result-returning fn (#1130)"; fail=$$((fail+1)); \
	fi; \
	if timeout 60 ./compiler/ir_driver std/runtime/library.pith > "$$http_ir" && grep -q '^func ' "$$http_ir" && timeout 60 ./compiler/ir_driver --combined std/runtime/library.pith | cmp -s - "$$http_ir"; then \
		pass=$$((pass+1)); echo "ok   a file without a mode is a whole program"; \
	else \
		echo "FAIL a file without a mode is a whole program"; fail=$$((fail+1)); \
	fi; \
	echo "$$pass passed, $$fail failed"; \
	if [ $$fail -gt 0 ]; then exit 1; fi; \
	echo "all combined ir contract checks passed"

# --- full test suite ---

test: build
	@echo "=== Step 1: run all deterministic examples ==="
	@pass=0; fail=0; \
	for f in $(EXPECTED_EXAMPLES); do \
		name=$$(basename "$$f" .txt); \
		case " $(SLOW_NATIVE_EXAMPLES) " in \
			*" $$name "*) \
				if timeout 120 ./target/release/pith build "examples/$$name.pith" >/dev/null 2>/dev/null; then \
					actual=$$(timeout 15 "./examples/$$name" 2>/dev/null); \
					expected=$$(cat "$$f"); \
					if [ "$$actual" = "$$expected" ]; then \
						pass=$$((pass+1)); \
						echo "ok   $$name"; \
					else \
						echo "FAIL $$name"; \
						fail=$$((fail+1)); \
					fi; \
				else \
					echo "FAIL $$name"; \
					fail=$$((fail+1)); \
				fi ;; \
			*) \
				actual=$$(timeout 60 ./target/release/pith run "examples/$$name.pith" 2>/dev/null); \
				expected=$$(cat "$$f"); \
				if [ "$$actual" = "$$expected" ]; then \
					pass=$$((pass+1)); \
					echo "ok   $$name"; \
				else \
					echo "FAIL $$name"; \
					fail=$$((fail+1)); \
				fi ;; \
		esac; \
	done; \
	echo "$$pass passed, $$fail failed"; \
	if [ $$fail -gt 0 ]; then exit 1; fi
	@echo "=== Step 2: run regression cases ==="
	@$(MAKE) --no-print-directory run-regressions-only
	@echo "=== Step 3: run invalid parse examples ==="
	@$(MAKE) --no-print-directory check-parse-invalid-only
	@echo "=== Step 4: run invalid checker examples ==="
	@$(MAKE) --no-print-directory check-invalid-only
	@echo "=== Step 5: run cli regressions ==="
	@$(MAKE) --no-print-directory cli-regressions-only
	@$(MAKE) --no-print-directory test-runner-goldens-only
	@$(MAKE) --no-print-directory abort-goldens-only
	@echo "=== Step 6: verify combined ir contract ==="
	@$(MAKE) --no-print-directory ir-contract-regressions-only
	@echo "=== Step 7: build self-hosted compiler via Cranelift ==="
	./target/release/pith compile compiler/pith_main.pith compiler/pith_main
	@echo "=== Step 8: run regression cases through self-hosted compiler ==="
	@$(MAKE) --no-print-directory run-regressions-self-only
	@echo "=== Step 9: run invalid parse examples through self-hosted parser ==="
	@$(MAKE) --no-print-directory check-parse-invalid-self-host-only
	@echo "=== Step 10: compare native and self-hosted example outputs ==="
	@$(MAKE) --no-print-directory parity-examples-only
	@echo "=== Step 11: run invalid examples through self-hosted checker ==="
	@$(MAKE) --no-print-directory check-invalid-self-host-only
	@echo "=== Step 12: run self-host cli regressions ==="
	@$(MAKE) --no-print-directory cli-regressions-self-only
	@$(MAKE) --no-print-directory test-runner-goldens-only
	@echo "=== Step 13: self-hosted compiler works ==="
	./compiler/pith_main version
	./compiler/pith_main lex examples/hello.pith > /dev/null
	./compiler/pith_main parse examples/hello.pith > /dev/null
	@echo "=== Step 14: tool golden checks ==="
	@$(MAKE) --no-print-directory docsite-check
	@$(MAKE) --no-print-directory sitegen-check
	@$(MAKE) --no-print-directory doc-examples-check
	@echo "=== Step 15: diagnostic position goldens ==="
	@$(MAKE) --no-print-directory diag-check-only
	@$(MAKE) --no-print-directory library-bodies-check-only
	@echo "=== all tests passed ==="

clean:
	cargo clean
	rm -rf .pith-build

# tls live tests, compared against goldens. the openssl cases prove the 1.2
# client and the 1.3 resumption binder interoperate with a real foreign
# implementation, which a pith-to-pith test cannot show; test_tls_echo_live is
# the in-process pith suite (echo, resumption, dynamic sni selection, mutual
# tls, optional client auth) and asserts internally, so its golden is empty.
TLS_LIVE_INTEROP_CASES := test_tls12_openssl_live test_tls_resumption_openssl_live test_tls_echo_live test_tls_large_chain_live test_tls_aes256_openssl_live test_tls_p384_openssl_live test_tls12_aes256_openssl_live test_tls_client_auth_openssl_live

tls-live-interop: build
	@echo "--- tls live tests (openssl interop + in-process suite) ---"
	@command -v openssl >/dev/null 2>&1 || { echo "openssl not found; skipping tls live interop"; exit 0; }
	@pass=0; fail=0; \
	for name in $(TLS_LIVE_INTEROP_CASES); do \
		actual=$$(timeout 120 ./target/release/pith run "tests/live/$$name.pith" 2>/dev/null); \
		expected=$$(cat "tests/live/expected/$$name.txt"); \
		if [ "$$actual" = "$$expected" ]; then \
			pass=$$((pass+1)); echo "ok   $$name"; \
		else \
			echo "FAIL $$name"; echo "--- expected ---"; echo "$$expected"; echo "--- actual ---"; echo "$$actual"; fail=$$((fail+1)); \
		fi; \
	done; \
	if [ $$fail -ne 0 ]; then echo "$$fail tls live interop cases failed"; exit 1; fi; \
	echo "all tls live interop cases passed"

# interop against rustls (a third independent reference stack), both directions
# across tls 1.2/1.3 and rsa/ecdsa. builds the small rust peer first; rustls is
# a valuable peer precisely because it is strict about 1.2 (extended master
# secret required, aead only).
tls-rustls-interop: build
	@echo "--- tls interop (rustls) ---"
	@command -v cargo >/dev/null 2>&1 || { echo "cargo not found; skipping tls rustls interop"; exit 0; }
	@(cd tests/interop/rustls_peer && cargo build --release --quiet) || { echo "rustls peer build failed"; exit 1; }
	@actual=$$(timeout 120 ./target/release/pith run tests/live/test_tls_rustls_interop.pith 2>/dev/null); \
	expected=$$(cat tests/live/expected/test_tls_rustls_interop.txt); \
	if [ "$$actual" = "$$expected" ]; then \
		echo "ok   tls rustls interop"; \
	else \
		echo "FAIL tls rustls interop"; echo "--- expected ---"; echo "$$expected"; echo "--- actual ---"; echo "$$actual"; exit 1; \
	fi

# run the BoringSSL test runner (BoGo) against the pith shim. needs a
# boringssl checkout (pass BOGO=/path/to/boringssl) and go; not part of ci —
# the checkout is large and the suite is a workbench, not a gate. unknown
# runner flags make the shim exit 89, which the runner counts as a skip, and
# tests/interop/bogo/config.json disables the cases this stack refuses by
# design. BOGO_TESTS narrows the run, e.g. BOGO_TESTS='Basic*'.
tls-bogo: build
	@echo "--- bogo (boringssl test runner) ---"
	@command -v go >/dev/null 2>&1 || { echo "go not found; skipping bogo"; exit 0; }
	@[ -n "$(BOGO)" ] && [ -d "$(BOGO)/ssl/test/runner" ] || { echo "set BOGO=/path/to/boringssl (ssl/test/runner missing); skipping"; exit 0; }
	@./target/release/pith build tests/interop/bogo/shim.pith >/dev/null
	@cd "$(BOGO)/ssl/test/runner" && go test \
		-shim-path "$(CURDIR)/tests/interop/bogo/shim" \
		-shim-config "$(CURDIR)/tests/interop/bogo/config.json" \
		-allow-unimplemented -loose-errors -pipe \
		$(if $(BOGO_TESTS),-test "$(BOGO_TESTS)",)

# the bogo conformance gate: run the full suite and compare the failure set
# against the checked-in baseline. a failure not in the baseline is a
# regression and fails the gate; a baseline entry that now passes is reported
# so the list gets pruned. BOGO must point at a boringssl checkout.
tls-bogo-gate: build
	@echo "--- bogo conformance gate ---"
	@command -v go >/dev/null 2>&1 || { echo "go not found; cannot run the bogo gate"; exit 1; }
	@[ -n "$(BOGO)" ] && [ -d "$(BOGO)/ssl/test/runner" ] || { echo "set BOGO=/path/to/boringssl (ssl/test/runner missing)"; exit 1; }
	@./target/release/pith build tests/interop/bogo/shim.pith >/dev/null
	@cd "$(BOGO)/ssl/test/runner" && go test \
		-shim-path "$(CURDIR)/tests/interop/bogo/shim" \
		-shim-config "$(CURDIR)/tests/interop/bogo/config.json" \
		-allow-unimplemented -loose-errors -pipe > "$(CURDIR)/bogo-gate.log" 2>&1 || true
	@grep -aoE '^FAILED \(.*\)' bogo-gate.log | sed 's/FAILED (//;s/)$$//' | sort -u > bogo-gate-failures.txt
	@echo "suite: $$(grep -ac '^PASS' bogo-gate.log) passed, $$(wc -l < bogo-gate-failures.txt) failed"
	@comm -23 bogo-gate-failures.txt tests/interop/bogo/known_failures.txt > bogo-gate-new.txt; \
	comm -13 bogo-gate-failures.txt tests/interop/bogo/known_failures.txt > bogo-gate-fixed.txt; \
	if [ -s bogo-gate-fixed.txt ]; then echo "newly passing (prune from known_failures.txt):"; cat bogo-gate-fixed.txt; fi; \
	if [ -s bogo-gate-new.txt ]; then \
		echo "retrying new failures serially (the parallel run can starve cases):"; cat bogo-gate-new.txt; \
		retry=$$(paste -sd';' bogo-gate-new.txt); \
		( cd "$(BOGO)/ssl/test/runner" && go test -shim-path "$(CURDIR)/tests/interop/bogo/shim" -shim-config "$(CURDIR)/tests/interop/bogo/config.json" -allow-unimplemented -loose-errors -pipe -test "$$retry" > "$(CURDIR)/bogo-gate-retry.log" 2>&1 || true ); \
		grep -aoE '^FAILED \(.*\)' bogo-gate-retry.log | sed 's/FAILED (//;s/)$$//' | sort -u > bogo-gate-confirmed.txt; \
		if [ -s bogo-gate-confirmed.txt ]; then echo "NEW FAILURES (confirmed serially):"; cat bogo-gate-confirmed.txt; exit 1; fi; \
		echo "all new failures passed on serial retry (load flakes)"; \
	fi
	@echo "bogo gate ok: no new failures"

# run summerwind/h2spec against the HTTP/2 server over both plaintext h2c and
# TLS ALPN h2. pass H2SPEC=/path/to/h2spec; workbench skips if unset.
http2-h2spec: build
	@echo "--- h2spec (HTTP/2 conformance) ---"
	@[ -n "$(H2SPEC)" ] && [ -x "$(H2SPEC)" ] || { echo "set H2SPEC=/path/to/h2spec; skipping"; exit 0; }
	@bash tooling/h2spec_check.sh "$(H2SPEC)" workbench

# strict HTTP/2 conformance gate: fails on any failure not in
# tests/interop/h2spec/known_failures.txt, any skipped test, or sanitizer error.
http2-h2spec-gate: build
	@echo "--- h2spec conformance gate ---"
	@[ -n "$(H2SPEC)" ] && [ -x "$(H2SPEC)" ] || { echo "set H2SPEC=/path/to/h2spec"; exit 1; }
	@bash tooling/h2spec_check.sh "$(H2SPEC)" gate

# run the HTTP/2 conformance gate against an AddressSanitizer-instrumented
# runtime (struct freelist off) on both green tasks and OS threads.
http2-h2spec-asan-gate: build
	@echo "--- h2spec conformance gate (AddressSanitizer) ---"
	@[ -n "$(H2SPEC)" ] && [ -x "$(H2SPEC)" ] || { echo "set H2SPEC=/path/to/h2spec"; exit 1; }
	@set -e; \
	eval "$$(bash tooling/sanitize.sh asan setup | grep -E '^(PITH_RUNTIME_LIB|CC)=')"; \
	export PITH_SANITIZE=address PITH_STRUCT_FREELIST=0 PITH_KEEP_SYMBOLS=1 PITH_RUNTIME_LIB CC; \
	export ASAN_OPTIONS="$${ASAN_OPTIONS:-detect_leaks=0:detect_stack_use_after_return=0:allocator_may_return_null=1}"; \
	echo "  [asan / green tasks]"; \
	PITH_GREEN=1 bash tooling/h2spec_check.sh "$(H2SPEC)" gate; \
	echo "  [asan / os threads]"; \
	PITH_GREEN=0 bash tooling/h2spec_check.sh "$(H2SPEC)" gate

# run nst/JSONTestSuite (test_parsing and test_transform) against std.json.
# pass JSON_SUITE=/path/to/JSONTestSuite; workbench skips if unset.
json-conformance: build
	@echo "--- JSONTestSuite (RFC 8259 conformance) ---"
	@[ -n "$(JSON_SUITE)" ] && [ -d "$(JSON_SUITE)/test_parsing" ] || { echo "set JSON_SUITE=/path/to/JSONTestSuite; skipping"; exit 0; }
	@bash tooling/json_conformance_check.sh "$(JSON_SUITE)" workbench

# strict JSON RFC 8259 conformance gate: fails on any failure not in
# tests/interop/json_suite/known_failures.txt or any sanitizer error.
json-conformance-gate: build
	@echo "--- JSONTestSuite conformance gate ---"
	@[ -n "$(JSON_SUITE)" ] && [ -d "$(JSON_SUITE)/test_parsing" ] || { echo "set JSON_SUITE=/path/to/JSONTestSuite"; exit 1; }
	@bash tooling/json_conformance_check.sh "$(JSON_SUITE)" gate

# run the JSON conformance gate against an AddressSanitizer-instrumented
# runtime (struct freelist off) on both green tasks and OS threads.
json-conformance-asan-gate: build
	@echo "--- JSONTestSuite conformance gate (AddressSanitizer) ---"
	@[ -n "$(JSON_SUITE)" ] && [ -d "$(JSON_SUITE)/test_parsing" ] || { echo "set JSON_SUITE=/path/to/JSONTestSuite"; exit 1; }
	@set -e; \
	eval "$$(bash tooling/sanitize.sh asan setup | grep -E '^(PITH_RUNTIME_LIB|CC)=')"; \
	export PITH_SANITIZE=address PITH_STRUCT_FREELIST=0 PITH_KEEP_SYMBOLS=1 PITH_RUNTIME_LIB CC; \
	export ASAN_OPTIONS="$${ASAN_OPTIONS:-detect_leaks=0:detect_stack_use_after_return=0:allocator_may_return_null=1}"; \
	echo "  [asan / green tasks]"; \
	PITH_GREEN=1 bash tooling/json_conformance_check.sh "$(JSON_SUITE)" gate; \
	echo "  [asan / os threads]"; \
	PITH_GREEN=0 bash tooling/json_conformance_check.sh "$(JSON_SUITE)" gate

# interop against Go's crypto/tls (a second independent reference stack), both
# directions across tls 1.2/1.3 and rsa/ecdsa. builds the small go peer first.
tls-go-interop: build
	@echo "--- tls interop (go crypto/tls) ---"
	@command -v go >/dev/null 2>&1 || { echo "go not found; skipping tls go interop"; exit 0; }
	@(cd tests/interop/tls_peer && go build -o tls_peer .) || { echo "go build failed"; exit 1; }
	@actual=$$(timeout 120 ./target/release/pith run tests/live/test_tls_go_interop.pith 2>/dev/null); \
	expected=$$(cat tests/live/expected/test_tls_go_interop.txt); \
	if [ "$$actual" = "$$expected" ]; then \
		echo "ok   tls go interop"; \
	else \
		echo "FAIL tls go interop"; echo "--- expected ---"; echo "$$expected"; echo "--- actual ---"; echo "$$actual"; exit 1; \
	fi
