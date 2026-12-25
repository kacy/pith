# Architecture

## Compiler map

Pith has one active compiler pipeline split across two layers:

- `self-host/`: the Pith frontend, tools, import resolution, type checker, concurrency analyses, and IR emitter
- `cranelift/`: the Rust/Cranelift backend, static count checker, native CLI, runtime library, and ABI contract

The active pipeline is:

1. Lex source text into tokens
2. Parse tokens into an AST
3. Type-check, resolve imports, and run concurrency/sharing checks
4. Emit Pith text IR (each module emits its own prefixed symbols directly)
5. Optionally validate IR contracts and run the static reference-count checker
6. Lower text IR to Cranelift IR, emit an object file, and link it with the Rust runtime using the system C compiler (`$CC`, defaulting to `cc`)

End to end, that is:

```
pith source (.pith)
  -> self-hosted frontend: lex, parse, check, sharing/lock-order lint
  -> self-hosted IR emitter (ir_emitter.pith / ir_module_emit.pith / ir_lower.pith DAG) -> text IR
  -> cranelift/codegen/src/ir_consumer/ (text IR -> Cranelift IR)
  -> cranelift native code generation
  -> object file (.o)
  -> system linker ($CC / cc) + libpith_runtime
  -> native executable
```

Steps 1 through 4 are Pith compiling Pith: the frontend builds itself.
`make self-host-ir-driver` rebuilds `self-host/ir_driver`, `make bootstrap`
rebuilds the compiler with the Cranelift-compiled version of itself,
`make refresh-bootstrap-seed` / `check-bootstrap-seed` / `smoke-bootstrap-seed`
maintain and verify the checked-in `self-host/bootstrap/ir_driver.ir` seed,
`make bootstrap-ir-checks` verifies the IR contract, its invariants, and
byte-for-byte fixed-point convergence on the deterministic corpus, and
`make count-marks-check-only` runs the static RC balance/borrow/store verifier
across the corpus.

Networking and protocol layers live mostly in the Pith stdlib: `std.net.http`,
`std.net.http2`, `std.net.grpc`, `std.net.websocket`, and the native TLS stack
(1.3 with a 1.2 fallback) in `std.net.tls` / `std.net.tls13` / `std.net.tls12`.
Rust stays on the lower-level runtime side for memory/RC, green-thread
scheduling, storage, syscall-facing helpers, and the Cranelift backend.

## Layered module maps

### 1. Self-hosted frontend & tooling (`self-host/`)

- **Syntax & diagnostics**: `std/pith/lexer.pith` (shared tokenizer), `self-host/lexer.pith`, `self-host/parser.pith`, `self-host/ast.pith` (shared AST & import-spec helpers), `self-host/printer.pith`, `self-host/errors.pith`
- **Import driver & pipeline**: `self-host/driver.pith` (import graph, manifest/stdlib discovery, source overlays), `self-host/check_pipeline.pith` (reusable lex → parse → import → check pipeline with incremental closure cache)
- **Type checker**: `self-host/checker.pith` (core expression/statement checking), `self-host/checker_tables.pith`, `self-host/checker_builtins.pith`, `self-host/checker_modules.pith`, `self-host/checker_interfaces.pith`, `self-host/checker_methods.pith`, `self-host/checker_type_intern.pith`, `self-host/checker_guards.pith`, `self-host/checker_equality.pith`, `self-host/checker_exhaustiveness.pith`, `self-host/checker_diagnostics.pith`, `self-host/scope.pith`, `self-host/types.pith`, `self-host/return_paths.pith`
- **Concurrency & sharing safety**: `self-host/program_graph.pith` (shared call graph built once per check), `self-host/sharing_lint.pith` (orchestrator), `self-host/sharing_globals.pith`, `self-host/sharing_closures.pith`, `self-host/sharing_alias.pith`, `self-host/lock_order.pith`
- **CLI & developer tools**: `self-host/pith_main.pith`, `self-host/linter.pith`, `self-host/formatter.pith`, `self-host/docgen.pith`, `self-host/doc_examples.pith`, package manager (`self-host/package_manifest.pith` shared with `driver.pith`, `package_manifest_edit.pith`, `package_semver.pith`, `package_fetch.pith`, `package_resolve.pith`, `package_cli.pith`), and `self-host/lsp_{server,state,features,navigation,tokens}.pith`

### 2. Self-hosted IR emitter (`self-host/ir_*.pith`)

The IR emitter is organized as a strict acyclic DAG with centralized 3-tier
state and explicit callback hooks (`IrEmitHooks`, `IrDecodeHooks`) whenever a
lower layer needs to invoke expression lowering:

- **Layer 0 (Pure utilities & tables)**: `ir_ast_helpers.pith`, `ir_common.pith`, `ir_metadata.pith`, `ir_builder.pith` (O(1) snapshot/restore line buffer)
- **Layer 1 (Centralized state & frame lifecycle)**: `ir_state.pith` (Tier 1 cross-module config/registries, Tier 2 per-module registries reset by `ir_reset_module_state`, Tier 3 per-function frame state saved/restored atomically via `IrFuncFrame`)
- **Layer 2 (Types, symbols, primitives & domain emitters)**: `ir_types.pith`, `ir_symbols.pith`, `ir_primitives.pith`, `ir_storage_emit.pith` (headers, local/global/TLS storage, `ListTypeTag` codes), `ir_collections_ops.pith`, `ir_match_emit.pith`, `ir_json_fill_emit.pith`, `ir_decode_emit.pith`
- **Layer 3 (Inference, static analyses & RC lifecycle)**: `ir_type_infer.pith`, `ir_alpha_rename.pith` (reversible lexical alpha-renaming of colliding local slots), `ir_analysis.pith` (captures, borrow/keeper/cascade proofs, counter/index overflow proofs, fused map updates), `ir_rc_lifecycle.pith`
- **Layer 4 (Synthesized helpers)**: `ir_count_marks.pith`, `ir_display_emit.pith`, `ir_dtors_tracers.pith` (destructors, cycle tracers, share barriers, startup init calls), `ir_synth_helpers.pith`
- **Layer 5 (Core lowering)**: `ir_lower_data.pith`, `ir_lower_calls.pith`, `ir_lower.pith`
- **Layer 6 (Module orchestration & CLI)**: `ir_metadata_collect.pith` (string prepass and module metadata collection), `ir_module_emit.pith`, `ir_emitter.pith`, `ir_driver.pith` (combines pre-prefixed module line streams, deduplicates repeated bodies, and runs `--validate` contract checks)

### 3. Rust Cranelift backend & CLI (`cranelift/codegen/`, `cranelift/cli/`)

- **Shared contract modules**: `cranelift/codegen/src/ir_symbols.rs` (all `__*` IR naming conventions), `cranelift/codegen/src/options.rs` (centralized `PITH_*` env knobs), `cranelift/codegen/src/linker.rs`, `cranelift/codegen/src/runtime_imports.rs` & `runtime_ownership.rs` (generated from `cranelift/runtime-abi/*.txt` with O(log N) binary lookup)
- **IR consumer (`cranelift/codegen/src/ir_consumer/`)**: `ir.rs` (text IR parser & structural validator), `module.rs` (reachability pruning, data/func declarations, startup prologue), `inliner.rs` (inlining & parallel Cranelift compilation), `symtab.rs`, `lower/{mod,calls,memory}.rs`, `arith.rs`, `dce.rs`, `fast_paths/{mod,bytes,cfg,closure,cstring,list,structs}.rs`, `passes/{mod,nonneg,scans}.rs`, `passes/closure_opt/{mod,inline,stack_promote,devirt,scalar_replace,ir_cfg}.rs`, `post_passes/{mod,float_regs,handle_checks,loop_bce,loop_cond,loop_hoist,loop_overflow,loop_poll,range_check,select_fold,stack_slot_elim}.rs`, `instrumentation.rs`
- **Static count checker (`cranelift/codegen/src/count_check/`)**: `ir.rs`, `cfg.rs`, `domain.rs`, `balance/{mod,canon,transfer}.rs`, `loop_borrows.rs`, `untagged_stores.rs`
- **Native CLI (`cranelift/cli/src/`)**: `main.rs`, `args.rs`, `commands.rs`, `driver.rs` (`ir_driver` discovery, ABI staleness & bootstrap seed handling), `pipeline.rs` (object emission & linking), `toolchain.rs`, `temp_run.rs`

### 4. Rust runtime & ABI (`cranelift/runtime/`, `cranelift/runtime-abi/`)

- **ABI single source of truth**: `cranelift/runtime/src/abi.rs` (header layouts, magic values, `PithByteBuffer` layout, and `ListTypeTag` documentation/constants re-exported from `collections/list/mod.rs`, imported directly by `pith-codegen`), `cranelift/runtime/src/child_kind.rs` (cycle-collector & share traversal child-kind codes), `cranelift/runtime-abi/runtime_functions.txt`, `cranelift/runtime-abi/runtime_ownership.txt`
- **Core memory, RC, diagnostics & values**: `runtime_core/` (`struct_rc.rs`, `struct_weak.rs`, `pool.rs`, `closure.rs`, `cstring.rs`, `cstring_ops.rs`, `primitives.rs`, `tls.rs`), `cycle/` (concurrent cycle collector & tracer table), `share.rs`, `backtrace.rs` (native stack trace capture and `.rodata` symbolization), `failure.rs` (isolated handler trap recovery), `stack_guard.rs`, `overflow_trap.rs`, `quarantine.rs`, `switches.rs`, `strings/`, `bytes/`, `json/`
- **Collections**: `collections/` (`list/`, `map/`, `set/`, `key.rs`)
- **Concurrency & I/O**: `concurrency/` (`green/` work-stealing fiber runtime, `channel/`, `task.rs`, `mutex.rs`, `semaphore.rs`, `waitgroup.rs`, `atomic_int.rs`, `blocking.rs`, `scheduler.rs`, `sync_handle.rs`), `netpoll/` (`epoll` on Linux, `kqueue` on macOS/BSDs, `fallback.rs`, `registry.rs`), `network/`, `host_fs/` (`ops.rs`, `handles.rs` `pread(2)` handles, `walk.rs` `openat`/`getdents64`/`statx` traversal, `env.rs`, `env_overlay.rs`), `fdio/`, `process/`, `crypto.rs`, `encoding.rs`, `zstd_codec.rs`, `loom_models/`

## Ownership boundaries

- The lexer and parser own syntax-only concerns and never guess at types
- The checker owns name resolution, type resolution, imports, and diagnostics
- IR emission assumes checked input and emits self-contained, directly prefixed text IR
- CLI modules coordinate user-facing flows without duplicating compiler setup
- Stdlib protocol layers own wire semantics and user-facing behavior; lower-level runtime code stays boring and explicit

If a change requires repeated lex/parse/check setup, it belongs in
`self-host/check_pipeline.pith` or `self-host/driver.pith`.
If a change only affects object output or linking, it belongs in `cranelift/`.

## Change map

### Add a token or keyword

- Lexer: `std/pith/lexer.pith` (consumed by `self-host/lexer.pith` and `std/pith/highlight.pith`)
- Grammar doc: `docs/grammar.ebnf`

### Add syntax

- Parser: `self-host/parser.pith`
- AST helpers: `self-host/ast.pith`
- Examples and docs: add or update an example under `examples/`

### Add or change a type rule

- Checker: `self-host/checker.pith` and its `checker_*.pith` modules
- Diagnostics reference: `docs/errors.md` if a new stable code is introduced

### Add or change code generation

- IR emitter: `self-host/ir_module_emit.pith`, `self-host/ir_lower.pith`, and the layered `self-host/ir_*.pith` modules above
- IR driver & validator: `self-host/ir_driver.pith`
- Cranelift lowering: `cranelift/codegen/src/ir_consumer/` (the IR instruction format and ABI are specified in [ir-contract.md](ir-contract.md), which is authoritative for both sides)
- Runtime support: `cranelift/runtime/src/` plus `cranelift/runtime-abi/{runtime_functions,runtime_ownership}.txt` (verified 1:1 by `cargo test`)

### Add or change TLS or protocol behavior

- Pith stdlib protocol logic: `std/net/tls.pith`, `std/net/tls13.pith`, `std/net/tls12.pith`, `std/net/http.pith`, `std/net/http2/*.pith`, `std/net/grpc.pith`, `std/net/websocket.pith`
- Crypto helpers used by TLS: `std/crypto/*.pith`
- Add Rust runtime support only when the stdlib truly needs a new low-level primitive

### Change CLI or language server behavior

- Self-hosted CLI: `self-host/pith_main.pith`
- Native backend CLI: `cranelift/cli/src/`
- Language server: `self-host/lsp_{server,state,features,navigation,tokens}.pith` and `std/lsp/{transport,protocol}.pith`

## Mental model for new contributors

Start at the CLI entry point, then follow one command end to end:

1. `cranelift/cli/src/main.rs` → `commands.rs` → `pipeline.rs`
2. `self-host/pith_main.pith` → `check_pipeline.pith`
3. `self-host/driver.pith` → `checker.pith` → `sharing_lint.pith`
4. `self-host/ir_driver.pith` → `ir_module_emit.pith` → `cranelift/codegen/src/ir_consumer/module.rs`

That path shows the full compiler lifecycle across every layer with minimal noise.
