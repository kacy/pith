# Architecture

## Compiler map

The compiler is written in Pith. It hands text IR to one of two backends:
Cranelift, which is the default and compiles quickly, or LLVM, which takes longer
and produces faster code. `pith build --release` uses LLVM.

| Folder | Written in | What it holds |
|---|---|---|
| `compiler/` | Pith | the command line, frontend, tools, import resolution, type checker, concurrency analyses, IR emitter, and the steps from a source to an executable |
| `backend/ir/` | Pith | the package for work on the IR: reading its instructions, dead code removal and the closure passes. `ir_driver`, the count checker and the LLVM backend use it |
| `backend/shared/src/` | Rust | what does not depend on a code generator: the build options and the table of runtime functions |
| `backend/shared/pith/` | Pith | the static count checker that `PITH_CHECK_COUNTS` runs |
| `backend/cranelift/` | Rust | Cranelift code generation and its passes |
| `backend/llvm/pith/` | Pith | the LLVM backend: it writes LLVM modules as text, finds the LLVM tools and runs them |
| `backend/llvm/src/` | Rust | what tells the LLVM backend about the runtime |
| `runtime/` | Rust | the runtime library linked into every program, and its ABI tables in `runtime/abi/` |
| `cli/` | Rust | the native program: it starts the command line, which is `compiler/pith_main`, runs Cranelift for it, and builds the first compiler of a checkout |
| `std/` | Pith | the standard library, and in `std/runtime/` the builtins that are written in Pith |

`backend/shared` must not depend on either code generator. Code that needs a
Cranelift type belongs in `backend/cranelift`, and code that writes LLVM IR belongs
in `backend/llvm`.

[backend/llvm/README.md](../backend/llvm/README.md) lists the files and settings of the
LLVM backend. [IR contract](ir-contract.md#count-marks) describes what the count checker
looks for.

The active pipeline is:

1. Lex source text into tokens
2. Parse tokens into an AST
3. Type-check, resolve imports, and run concurrency/sharing checks
4. Emit Pith text IR (each module emits its own prefixed symbols directly)
5. Optionally check the form of the IR and run the static reference-count checker
6. Lower text IR with the selected backend and write an object file
7. Link the object file with the Rust runtime using the system C compiler (`$CC`, defaulting to `cc`)

End to end, that is:

```
pith source (.pith)
  -> self-hosted frontend: lex, parse, check, sharing/lock-order lint
  -> self-hosted IR emitter (ir_emitter.pith / ir_module_emit.pith / ir_lower.pith DAG) -> text IR
  -> backend/ir/, also in ir_driver (remove dead code, take closures apart) -> finished text IR
  -> one of
       backend/cranelift/ (text IR -> Cranelift IR -> machine code)
       backend/llvm/ (text IR -> LLVM modules -> clang, opt and llc in parallel -> ld -r)
  -> object file (.o)
  -> system linker ($CC / cc) + libpith_runtime, and pith_library for the builtins that are in it
  -> native executable
```

A build reads the bodies of `std` functions on demand. The parser keeps the body of such a
function as tokens. After the check of the program itself, `reachable_fn_nodes` in
`compiler/reachable.pith` walks from `main` through everything that the program can run,
and parses and checks each body when it gets there. A type error in a `std` function that a
program doesn't reach is therefore not an error of its build. The program's own modules are
parsed and checked in full. So is every `std` module that `pith check`, `pith lint` or the
language server loads, and every one in a build or test of a file of `std`. With
`PITH_SHARING_FULL=1`, a build reads all bodies too. Two rules keep this correct:

- The emitter relies on knowing every write in the program, so no body can be read after it
  has started. If it needs one that is unread, the build stops with an internal compiler
  error or an error about a call to an unknown function. The walk then missed a way to reach
  a function. `make library-bodies-check` has a case for each way.
- The functions of [the Pith library](ir-contract.md#the-pith-library) change values that a
  program has too. The modules with these functions (`is_in_library` in
  `compiler/pith_builtins.pith`) are always parsed in full.

Steps 1 through 4 are Pith compiling Pith: the frontend builds itself.
`make self-host-ir-driver` rebuilds `compiler/ir_driver`, `make bootstrap`
rebuilds the compiler with the Cranelift-compiled version of itself,
`make refresh-bootstrap-seed` / `check-bootstrap-seed` / `smoke-bootstrap-seed`
maintain and verify the checked-in `compiler/bootstrap/ir_driver.ir` seed,
`make bootstrap-ir-checks` verifies the IR contract, its invariants, and
byte-for-byte fixed-point convergence on the deterministic corpus, and
`make count-marks-check-only` runs the static RC balance/borrow/store verifier
across the corpus. `make llvm-check` runs the test suites on the LLVM backend, and
`make backend-tests` runs the unit tests of the LLVM backend and the count checker.

Networking and protocol layers live mostly in the Pith stdlib: `std.net.http`,
`std.net.http2`, `std.net.grpc`, `std.net.websocket`, and the native TLS stack
(1.3 with a 1.2 fallback) in `std.net.tls` / `std.net.tls13` / `std.net.tls12`.
Rust stays on the lower-level runtime side for memory/RC, green-thread
scheduling, storage, syscall-facing helpers, and code generation.

## Layered module maps

### 1. Self-hosted frontend & tooling (`compiler/`)

- **Syntax & diagnostics**: `std/pith/lexer.pith` (shared tokenizer), `compiler/lexer.pith`, `compiler/parser.pith`, `compiler/ast.pith` (shared AST & import-spec helpers), `compiler/printer.pith`, `compiler/errors.pith`
- **Import driver & pipeline**: `compiler/driver.pith` (import graph, stdlib discovery, source overlays), `compiler/package_graph.pith` (the directory of each package that a program depends on, from `pith.lock` or the manifests), `compiler/test_blocks.pith` (takes the tests out of an imported module), `compiler/check_pipeline.pith` (reusable lex → parse → import → check pipeline with incremental closure cache)
- **Type names**: `compiler/type_names.pith` (runs before the checker and renames a type whose name an earlier module already declares, so every later table can be keyed by a type's name)
- **Type aliases**: `compiler/type_aliases.pith` (runs after the checker and writes each use of an alias as the type it stands for, so the emitter never sees one)
- **Type checker**: `compiler/checker.pith` (the second pass: statements, expressions, patterns, and generic bodies per specialization), `compiler/checker_declarations.pith` (the first pass: names, signatures and types of the declarations), `compiler/checker_names.pith` (imports and visibility: what a name means in a module), `compiler/checker_types.pith` (the type that a written type stands for, and the instances of generic types), `compiler/checker_inference.pith` (type parameters from arguments, and the types of literals), `compiler/checker_state.pith` (what the checker keeps from one node to the next, with its reset and its snapshot), `compiler/checker_tables.pith` (the tables that the later passes read too), `compiler/checker_guards.pith` (locks and the data they guard), and smaller ones: `compiler/checker_{arrays,builtins,diagnostics,equality,exhaustiveness,extern,instances,interfaces,methods,modules,type_intern}.pith`, `compiler/scope.pith`, `compiler/types.pith`, `compiler/return_paths.pith`
- **Concurrency & sharing safety**: `compiler/program_graph.pith` (the program's functions, built once per check, and which of them a call can run), `compiler/reachable.pith` (what the program can run, for the emitter too, and whether it gets to a `spawn`), `compiler/sharing_lint.pith` (orchestrator), `compiler/sharing_globals.pith`, `compiler/sharing_closures.pith`, `compiler/sharing_alias.pith` (follows buffers through names, calls and stores, with the `compiler/alias_*.pith` modules that its header lists), `compiler/lock_order.pith`
- **Global initializers**: `compiler/global_values.pith` (which globals are data, which are constants and which are built at startup, for the check and the emitter), `compiler/global_order.pith` (refuses an initializer that gets to a global without a value, over the same call graph)
- **CLI & developer tools**: `compiler/pith_main.pith` (the command line), `compiler/build_cli.pith` (`build`, `run`, `test`, `compile` and `build-ir`), `compiler/linter.pith`, `compiler/formatter.pith`, `compiler/docgen.pith`, `compiler/doc_examples.pith`, package manager (`compiler/package_manifest.pith` shared with `package_graph.pith`, `package_manifest_edit.pith`, `package_semver.pith`, `package_fetch.pith`, `package_resolve.pith`, `package_cli.pith`), and `compiler/lsp_{server,state,features,navigation,tokens}.pith`

- **From a source to an executable**: `compiler/pipeline.pith` (runs the steps in order: `ir_driver`, the count checker, a backend, the linker), `compiler/toolchain.pith` (finds those programs and the runtime library, and tells which are out of date), `compiler/linking.pith` (the command for the system's C compiler), `compiler/workspace.pith` (the private directory of a build, which is removed when the build ends or a signal stops it)

### 2. Self-hosted IR emitter (`compiler/ir_*.pith`)

The IR emitter is organized as a strict acyclic DAG with centralized 3-tier
state and explicit callback hooks (`IrEmitHooks`, `IrDecodeHooks`) whenever a
lower layer needs to invoke expression lowering:

- **Layer 0 (Pure utilities & tables)**: `ir_ast_helpers.pith`, `ir_common.pith`, `ir_metadata.pith`, `ir_builder.pith` (O(1) snapshot/restore line buffer)
- **Layer 1 (Centralized state & frame lifecycle)**: `ir_state.pith` (Tier 1 cross-module config/registries, Tier 2 per-module registries reset by `ir_reset_module_state`, Tier 3 per-function frame state saved/restored atomically via `IrFuncFrame`)
- **Layer 2 (Types, symbols, primitives & domain emitters)**: `ir_types.pith`, `ir_symbols.pith`, `ir_primitives.pith`, `ir_storage_emit.pith` (headers, local/global/TLS storage, the numbers of the kinds of values), `ir_collections_ops.pith`, `ir_match_emit.pith`, `ir_decode_emit.pith` (the bodies that `std.json`, `std.toml`, `std.yaml` and `std.config` leave to the compiler), `ir_json_read_emit.pith` (the readers of `json.decode`)
- **Layer 3 (Inference, static analyses & RC lifecycle)**: `ir_type_infer.pith`, `ir_alpha_rename.pith` (reversible lexical alpha-renaming of colliding local slots), `ir_analysis.pith` (captures, borrow/keeper/cascade proofs, counter/index overflow proofs, fused map updates), `ir_rc_lifecycle.pith`
- **Layer 4 (Synthesized helpers)**: `ir_count_marks.pith`, `ir_display_emit.pith`, `ir_dtors_tracers.pith` (destructors, cycle tracers, share barriers, startup init calls), `ir_inline_maps.pith` (whole-program value-safe struct classifier and inline map layout packing), `ir_test_emit.pith` (assertions, and the `main` of a test build), `ir_synth_helpers.pith`
- **Layer 5 (Core lowering)**: `ir_lower_data.pith`, `ir_lower_calls.pith`, `ir_lower.pith`
- **Layer 6 (Module orchestration & CLI)**: `ir_metadata_collect.pith` (string prepass and module metadata collection), `ir_module_emit.pith`, `ir_emitter.pith`, `ir_driver.pith` (combines pre-prefixed module line streams and runs `--validate` contract checks)

### 3. Backends & CLI (`backend/shared/`, `backend/cranelift/`, `backend/llvm/`, `cli/`)

- **Shared contract modules (`backend/shared/src/`)**: `options.rs` (centralized `PITH_*` env knobs), `runtime_table.rs` (generated from `runtime/abi/runtime_functions.txt`, with O(log N) binary lookup), `count_facts.rs` (`runtime_ownership.txt` as the count checker reads it), `loop_calls.rs` (what the runtime calls in a loop do to its handles)
- **IR reader of the Cranelift backend (`backend/cranelift/src/ir/`)**: `mod.rs` (text IR parser), `externs.rs` (the C functions of a program), `symbols.rs` (names that the compiler makes up)
- **Cranelift lowering (`backend/cranelift/src/ir_consumer/`)**: `module.rs` (data/func declarations, startup prologue), `inliner.rs` (inlining & parallel Cranelift compilation), `symtab.rs`, `lower/{mod,calls,memory}.rs`, `arith.rs`, `ir_values.rs`, `fast_paths/{mod,bytes,cfg,closure,cstring,list,structs}.rs`, `passes/{mod,nonneg,scans}.rs`, `post_passes/{mod,counted_loop,float_regs,handle_checks,loop_bce,loop_hoist,loop_overflow,loop_poll,range_check,select_fold,stack_slot_elim}.rs`, `instrumentation.rs`
- **LLVM lowering (`backend/llvm/`)**: `pith/`, which `backend/llvm/README.md` describes file by file. In `src/`, `handoff.rs` & `runtime_info.rs` write the runtime's layout and function table to files for it, and `prelude.ll` holds the runtime fast paths as LLVM IR
- **IR package in Pith (`backend/ir/`)**: `ir.pith` (the `Instruction` enum, its reader, and which registers each instruction reads and writes), `functions.pith` (a program's text, cut into functions and declarations), `check.pith` (whether every line has the operands that its form needs), and the passes that `ir_driver` runs last: `finish.pith` with `reach` (dead code removal), `closures`, `copies` and `flow` (the closure passes)
- **Static count checker (`backend/shared/pith/`)**: `count_checker.pith` (the program), `marked_ir.pith` & `facts.pith` (what it reads), `blocks.pith`, `balance.pith` with `function_check`, `domain`, `transfer`, `boundaries` & `join`, `borrows.pith` with `writes`, `untagged_stores.pith`, `report.pith`
- **Native program (`cli/src/`)**: `main.rs` (`object`, which is Cranelift, and `build-info` and `runtime-facts`, which tell the Pith programs about this build and the runtime), `frontend.rs` (finds `pith_main` and starts it for every other command), `bootstrap.rs` (builds `ir_driver` from its seed and `pith_main` with that)

### 4. Rust runtime & ABI (`runtime/`, `runtime/abi/`)

- **ABI single source of truth**: `runtime/src/abi.rs` (header layouts and magic values, imported directly by the backends), `runtime/src/child_kind.rs` (the numbers of the kinds of values), `runtime/abi/runtime_functions.txt`, `runtime/abi/runtime_ownership.txt`
- **Core memory, RC, diagnostics & values**: `runtime_core/` (`struct_rc.rs`, `struct_weak.rs`, `pool.rs`, `closure.rs`, `cstring.rs`, `cstring_ops.rs`, `primitives.rs`, `tls.rs`, `unit_variant.rs`), `cycle/` (concurrent cycle collector & tracer table), `share.rs`, `backtrace.rs` (native stack trace capture and `.rodata` symbolization), `failure.rs` (isolated handler trap recovery), `stack_guard.rs`, `overflow_trap.rs`, `quarantine.rs`, `switches.rs`, `strings/`, `bytes/`, `json.rs`
- **Collections**: `collections/` (`list/`, and `table.rs` with what the hash table of `Set` and `Map` in `std/runtime/table.pith` needs)
- **Concurrency & I/O**: `concurrency/` (`green/` work-stealing fiber runtime, `channel.rs` (the memory of a channel, whose operations are in `std/runtime/channel.pith`), `task.rs`, `mutex.rs`, `atomic_int.rs`, `parking.rs` (tasks and threads that wait for a word to change, or sleep until another one wakes them), `blocking.rs`, `c_call.rs`, `errand.rs`, `scheduler.rs`, `sync_handle.rs`), `netpoll/` (`epoll` on Linux, `kqueue` on macOS/BSDs, `fallback.rs`, `registry.rs`, `pollers.rs` for which workers wait for a file), `network.rs` (addresses, and new sockets that never block), `host_fs/` (`info.rs` and `directory.rs` for what depends on the platform's headers), `terminal.rs` (raw mode, its restore at exit, window size), `signals.rs` (the handler, which writes a signal's number to a pipe that `std/runtime/signals.pith` reads), `fdio/` (waiting for a file, `handle.rs` for what `std.runtime.handle` asks of the reactor, `pipe.rs` for new pipes), `crypto.rs`, `encoding.rs`, `loom_models/`; `atomics.rs` has the atomic operations for protocols that are written in Pith, and `runtime/loom_pith/` checks those (`make loom-check`)

## Ownership boundaries

- The lexer and parser own syntax-only concerns and never guess at types
- The checker owns name resolution, type resolution, imports, and diagnostics
- IR emission assumes checked input and emits self-contained, directly prefixed text IR
- CLI modules coordinate user-facing flows without duplicating compiler setup
- Stdlib protocol layers own wire semantics and user-facing behavior; lower-level runtime code stays boring and explicit

If a change requires repeated lex/parse/check setup, it belongs in
`compiler/check_pipeline.pith` or `compiler/driver.pith`.
If a change only affects object output, it belongs in `backend/`. If it affects which
programs a build runs, or linking, it belongs in `compiler/pipeline.pith` and the modules
that it uses.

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
- LLVM lowering: `backend/llvm/pith/`. Run `make backend-tests` and `make llvm-check` after a change
- Runtime support: `runtime/src/` plus `runtime/abi/{runtime_functions,runtime_ownership}.txt` (verified 1:1 by `cargo test`)

### Add or change TLS or protocol behavior

- Pith stdlib protocol logic: `std/net/tls.pith`, `std/net/tls13.pith`, `std/net/tls12.pith`, `std/net/http.pith`, `std/net/http2/*.pith`, `std/net/grpc.pith`, `std/net/websocket.pith`
- Crypto helpers used by TLS: `std/crypto/*.pith`
- Add Rust runtime support only when the stdlib truly needs a new low-level primitive

### Change CLI or language server behavior

- Commands and their options: `compiler/pith_main.pith`, and `compiler/build_cli.pith` for `build`, `run` and `test`
- Compiling to an executable: `compiler/{pipeline,toolchain,linking,workspace}.pith`
- Language server: `compiler/lsp_{server,state,features,navigation,tokens}.pith` and `std/lsp/{transport,protocol}.pith`

## Mental model for new contributors

Start at the CLI entry point, then follow one command end to end:

1. `compiler/pith_main.pith` → `check_pipeline.pith`
2. `compiler/driver.pith` → `checker.pith` → `sharing_lint.pith`
3. `compiler/build_cli.pith` → `pipeline.pith` → `linking.pith`
4. `compiler/ir_driver.pith` → `ir_module_emit.pith` → `backend/ir/finish.pith`
5. `cli/src/main.rs` → `backend/cranelift/src/ir_consumer/module.rs`

That path shows the full compiler lifecycle across every layer with minimal noise.
