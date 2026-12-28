# Architecture

## Compiler map

The compiler is written in Pith. It hands text IR to one of two backends:
Cranelift, which is the default and compiles quickly, or LLVM, which takes longer
and produces faster code. `pith build --release` uses LLVM.

| Folder | Written in | What it holds |
|---|---|---|
| `compiler/` | Pith | frontend, tools, import resolution, type checker, concurrency analyses, and IR emitter |
| `backend/ir/` | Pith | the package that reads IR instructions into values, for the count checker and the LLVM backend |
| `backend/shared/src/` | Rust | what does not depend on a code generator: IR parsing, dead code removal, closure optimization, build options, linking, and the static count checker in Rust |
| `backend/shared/pith/` | Pith | the static count checker that `PITH_CHECK_COUNTS` runs |
| `backend/cranelift/` | Rust | Cranelift code generation and its passes |
| `backend/llvm/pith/` | Pith | the LLVM backend: it writes LLVM modules as text and runs the LLVM tools |
| `backend/llvm/src/` | Rust | the same LLVM backend in Rust, and what tells the Pith one about the runtime |
| `runtime/` | Rust | the runtime library linked into every program, and its ABI tables in `runtime/abi/` |
| `cli/` | Rust | the native program: it starts the command line, which is `compiler/pith_main`, and it compiles and links |
| `std/` | Pith | the standard library |

`backend/shared` must not depend on either code generator. Code that needs a
Cranelift type belongs in `backend/cranelift`, and code that writes LLVM IR belongs
in `backend/llvm`.

The two versions of the LLVM backend write the same modules, byte for byte.
[backend/llvm/README.md](../backend/llvm/README.md) shows how to choose between them
and which file matches which. The two versions of the count checker print the same
report. [IR contract](ir-contract.md#count-marks) describes the checks and how to
choose a version.

The active pipeline is:

1. Lex source text into tokens
2. Parse tokens into an AST
3. Type-check, resolve imports, and run concurrency/sharing checks
4. Emit Pith text IR (each module emits its own prefixed symbols directly)
5. Optionally validate IR contracts and run the static reference-count checker
6. Lower text IR with the selected backend and write an object file
7. Link the object file with the Rust runtime using the system C compiler (`$CC`, defaulting to `cc`)

End to end, that is:

```
pith source (.pith)
  -> self-hosted frontend: lex, parse, check, sharing/lock-order lint
  -> self-hosted IR emitter (ir_emitter.pith / ir_module_emit.pith / ir_lower.pith DAG) -> text IR
  -> backend/shared/ (parse text IR, prune dead code, optimize closures)
  -> one of
       backend/cranelift/ (text IR -> Cranelift IR -> machine code)
       backend/llvm/ (text IR -> LLVM modules -> clang, opt and llc in parallel -> ld -r)
  -> object file (.o)
  -> system linker ($CC / cc) + libpith_runtime
  -> native executable
```

Steps 1 through 4 are Pith compiling Pith: the frontend builds itself.
`make self-host-ir-driver` rebuilds `compiler/ir_driver`, `make bootstrap`
rebuilds the compiler with the Cranelift-compiled version of itself,
`make refresh-bootstrap-seed` / `check-bootstrap-seed` / `smoke-bootstrap-seed`
maintain and verify the checked-in `compiler/bootstrap/ir_driver.ir` seed,
`make bootstrap-ir-checks` verifies the IR contract, its invariants, and
byte-for-byte fixed-point convergence on the deterministic corpus, and
`make count-marks-check-only` runs the static RC balance/borrow/store verifier
across the corpus. `make llvm-check` runs the test suites on the LLVM backend, and
`make llvm-versions-check` compares its two versions on every program in the
repository.

Networking and protocol layers live mostly in the Pith stdlib: `std.net.http`,
`std.net.http2`, `std.net.grpc`, `std.net.websocket`, and the native TLS stack
(1.3 with a 1.2 fallback) in `std.net.tls` / `std.net.tls13` / `std.net.tls12`.
Rust stays on the lower-level runtime side for memory/RC, green-thread
scheduling, storage, syscall-facing helpers, and code generation.

## Layered module maps

### 1. Self-hosted frontend & tooling (`compiler/`)

- **Syntax & diagnostics**: `std/pith/lexer.pith` (shared tokenizer), `compiler/lexer.pith`, `compiler/parser.pith`, `compiler/ast.pith` (shared AST & import-spec helpers), `compiler/printer.pith`, `compiler/errors.pith`
- **Import driver & pipeline**: `compiler/driver.pith` (import graph, manifest/stdlib discovery, source overlays), `compiler/check_pipeline.pith` (reusable lex → parse → import → check pipeline with incremental closure cache)
- **Type names**: `compiler/type_names.pith` (runs before the checker and renames a type whose name an earlier module already declares, so every later table can be keyed by a type's name)
- **Type aliases**: `compiler/type_aliases.pith` (runs after the checker and writes each use of an alias as the type it stands for, so the emitter never sees one)
- **Type checker**: `compiler/checker.pith` (core expression/statement checking), `compiler/checker_tables.pith`, `compiler/checker_builtins.pith`, `compiler/checker_modules.pith`, `compiler/checker_interfaces.pith`, `compiler/checker_methods.pith`, `compiler/checker_type_intern.pith`, `compiler/checker_guards.pith`, `compiler/checker_equality.pith`, `compiler/checker_exhaustiveness.pith`, `compiler/checker_diagnostics.pith`, `compiler/scope.pith`, `compiler/types.pith`, `compiler/return_paths.pith`
- **Concurrency & sharing safety**: `compiler/program_graph.pith` (shared call graph built once per check), `compiler/sharing_lint.pith` (orchestrator), `compiler/sharing_globals.pith`, `compiler/sharing_closures.pith`, `compiler/sharing_alias.pith`, `compiler/lock_order.pith`
- **CLI & developer tools**: `compiler/pith_main.pith` (the command line), `compiler/build_cli.pith` (`build`, `run` and `test`), `compiler/linter.pith`, `compiler/formatter.pith`, `compiler/docgen.pith`, `compiler/doc_examples.pith`, package manager (`compiler/package_manifest.pith` shared with `driver.pith`, `package_manifest_edit.pith`, `package_semver.pith`, `package_fetch.pith`, `package_resolve.pith`, `package_cli.pith`), and `compiler/lsp_{server,state,features,navigation,tokens}.pith`

### 2. Self-hosted IR emitter (`compiler/ir_*.pith`)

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

### 3. Backends & CLI (`backend/shared/`, `backend/cranelift/`, `backend/llvm/`, `cli/`)

- **Shared contract modules (`backend/shared/src/`)**: `ir_symbols.rs` (all `__*` IR naming conventions), `options.rs` (centralized `PITH_*` env knobs), `linker.rs`, `runtime_table.rs` & `runtime_ownership.rs` (generated from `runtime/abi/*.txt` with O(log N) binary lookup), `loop_calls.rs` (what the runtime calls in a loop do to its handles)
- **Shared IR passes (`backend/shared/src/`)**: `ir.rs` (text IR parser & structural validator), `dce.rs` (reachability pruning), `closure_opt/{mod,inline,stack_promote,devirt,scalar_replace,ir_cfg}.rs`
- **Cranelift lowering (`backend/cranelift/src/ir_consumer/`)**: `module.rs` (data/func declarations, startup prologue), `inliner.rs` (inlining & parallel Cranelift compilation), `symtab.rs`, `lower/{mod,calls,memory}.rs`, `arith.rs`, `ir_values.rs`, `fast_paths/{mod,bytes,cfg,closure,cstring,list,structs}.rs`, `passes/{mod,nonneg,scans}.rs`, `post_passes/{mod,counted_loop,float_regs,handle_checks,loop_bce,loop_hoist,loop_overflow,loop_poll,range_check,select_fold,stack_slot_elim}.rs`, `instrumentation.rs`
- **LLVM lowering (`backend/llvm/`)**: `src/{program,runtime_info,loops,sizes,forks,lower,modules,traces,tools}.rs`, with a file of the same name in `pith/` for each. The Pith version splits `lower` and `program` into more files, which `backend/llvm/README.md` lists. `src/prelude.ll` holds the runtime fast paths as LLVM IR, which both versions use. The Pith version also has `closures.pith`, `copies.pith` and `flow.pith`, its form of `closure_opt`. `src/handoff.rs` writes the runtime's layout and function table to files for it
- **IR instructions in Pith (`backend/ir/ir.pith`)**: the `Instruction` enum, its reader, and which registers each instruction reads and writes. Both Pith programs depend on it as a package
- **Static count checker (`backend/shared/pith/`)**: `count_checker.pith` (the program), `marked_ir.pith` & `facts.pith` (what it reads), `blocks.pith`, `balance.pith` with `function_check`, `domain`, `transfer`, `boundaries` & `join`, `borrows.pith` with `writes`, `untagged_stores.pith`, `report.pith`
- **Static count checker in Rust (`backend/shared/src/count_check/`)**: `ir.rs`, `cfg.rs`, `domain.rs`, `balance/{mod,canon,transfer}.rs`, `borrows.rs` with `writes.rs`, `untagged_stores.rs`, `report.rs`, and `handoff.rs` (writes the files that the Pith version reads)
- **Native program (`cli/src/`)**: `main.rs` (`compile`, `build-ir`, and starting `pith_main` for everything else), `driver.rs` (`ir_driver` discovery, ABI staleness & bootstrap seed handling), `pith_program.rs` (finds and builds the command line, the LLVM backend and the count checker, which are Pith programs), `count_check.rs` (`PITH_CHECK_COUNTS`), `pipeline.rs` (object emission & linking), `toolchain.rs`, `temp_run.rs`

### 4. Rust runtime & ABI (`runtime/`, `runtime/abi/`)

- **ABI single source of truth**: `runtime/src/abi.rs` (header layouts, magic values, `PithByteBuffer` layout, and `ListTypeTag` documentation/constants re-exported from `collections/list/mod.rs`, imported directly by the backends), `runtime/src/child_kind.rs` (cycle-collector & share traversal child-kind codes), `runtime/abi/runtime_functions.txt`, `runtime/abi/runtime_ownership.txt`
- **Core memory, RC, diagnostics & values**: `runtime_core/` (`struct_rc.rs`, `struct_weak.rs`, `pool.rs`, `closure.rs`, `cstring.rs`, `cstring_ops.rs`, `primitives.rs`, `tls.rs`, `unit_variant.rs`), `cycle/` (concurrent cycle collector & tracer table), `share.rs`, `backtrace.rs` (native stack trace capture and `.rodata` symbolization), `failure.rs` (isolated handler trap recovery), `stack_guard.rs`, `overflow_trap.rs`, `quarantine.rs`, `switches.rs`, `strings/`, `bytes/`, `json/`
- **Collections**: `collections/` (`list/`, `map/`, `set/`, `key.rs`)
- **Concurrency & I/O**: `concurrency/` (`green/` work-stealing fiber runtime, `channel/`, `task.rs`, `mutex.rs`, `semaphore.rs`, `waitgroup.rs`, `atomic_int.rs`, `blocking.rs`, `scheduler.rs`, `sync_handle.rs`), `netpoll/` (`epoll` on Linux, `kqueue` on macOS/BSDs, `fallback.rs`, `registry.rs`), `network/`, `host_fs/` (`ops.rs`, `handles.rs` `pread(2)` handles, `walk.rs` `openat`/`getdents64`/`statx` traversal, `env.rs`, `env_overlay.rs`), `fdio/`, `process/`, `crypto.rs`, `encoding.rs`, `loom_models/`

## Ownership boundaries

- The lexer and parser own syntax-only concerns and never guess at types
- The checker owns name resolution, type resolution, imports, and diagnostics
- IR emission assumes checked input and emits self-contained, directly prefixed text IR
- CLI modules coordinate user-facing flows without duplicating compiler setup
- Stdlib protocol layers own wire semantics and user-facing behavior; lower-level runtime code stays boring and explicit

If a change requires repeated lex/parse/check setup, it belongs in
`compiler/check_pipeline.pith` or `compiler/driver.pith`.
If a change only affects object output or linking, it belongs in `backend/`.

## Change map

### Add a token or keyword

- Lexer: `std/pith/lexer.pith` (consumed by `compiler/lexer.pith` and `std/pith/highlight.pith`)
- Grammar doc: `docs/grammar.ebnf`

### Add syntax

- Parser: `compiler/parser.pith`
- AST helpers: `compiler/ast.pith`
- Examples and docs: add or update an example under `examples/`

### Add or change a type rule

- Checker: `compiler/checker.pith` and its `checker_*.pith` modules
- Diagnostics reference: `docs/errors.md` if a new stable code is introduced

### Add or change code generation

- IR emitter: `compiler/ir_module_emit.pith`, `compiler/ir_lower.pith`, and the layered `compiler/ir_*.pith` modules above
- IR driver & validator: `compiler/ir_driver.pith`
- Cranelift lowering: `backend/cranelift/src/ir_consumer/` (the IR instruction format and ABI are specified in [ir-contract.md](ir-contract.md), which is authoritative for both sides)
- LLVM lowering: `backend/llvm/src/` and `backend/llvm/pith/`. Make the same change in both, then run `make llvm-versions-check`
- Runtime support: `runtime/src/` plus `runtime/abi/{runtime_functions,runtime_ownership}.txt` (verified 1:1 by `cargo test`)

### Add or change TLS or protocol behavior

- Pith stdlib protocol logic: `std/net/tls.pith`, `std/net/tls13.pith`, `std/net/tls12.pith`, `std/net/http.pith`, `std/net/http2/*.pith`, `std/net/grpc.pith`, `std/net/websocket.pith`
- Crypto helpers used by TLS: `std/crypto/*.pith`
- Add Rust runtime support only when the stdlib truly needs a new low-level primitive

### Change CLI or language server behavior

- Commands and their options: `compiler/pith_main.pith`, and `compiler/build_cli.pith` for `build`, `run` and `test`
- Compiling to an executable: `cli/src/`
- Language server: `compiler/lsp_{server,state,features,navigation,tokens}.pith` and `std/lsp/{transport,protocol}.pith`

## Mental model for new contributors

Start at the CLI entry point, then follow one command end to end:

1. `compiler/pith_main.pith` → `check_pipeline.pith`
2. `compiler/driver.pith` → `checker.pith` → `sharing_lint.pith`
3. `compiler/build_cli.pith` → `cli/src/main.rs` → `pipeline.rs`
4. `compiler/ir_driver.pith` → `ir_module_emit.pith` → `backend/cranelift/src/ir_consumer/module.rs`

That path shows the full compiler lifecycle across every layer with minimal noise.
