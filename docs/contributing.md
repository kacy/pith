# Contributing

## Minimum setup

- Install Rust/Cargo
- Install a C toolchain (`cc` / `$CC`, for example GCC or Clang)
- Work from the repo root
- Prefer the self-hosted compiler for feature work
- Keep the Cranelift backend and self-hosted frontend healthy together

## Development loop

The smallest useful validation loop is:

```
cargo test -p pith-cli
./compiler/pith_main check <file>
make run-examples-self
make run-regressions-self
make bootstrap
```

If `./compiler/pith_main` does not exist yet, or after a change to the compiler, build it
first:

```
make self-host
```

The recommended smoke loop for this repo is:

```
cargo build --release
./target/release/pith run examples/hello.pith
make self-host
./compiler/pith_main check examples/hello.pith
make run-examples-self
make run-regressions-self
make bootstrap
```

## Change discipline

1. Read the relevant subsystem before editing
2. Keep changes behavior-preserving unless the task explicitly changes semantics
3. Add or preserve stable error codes for new diagnostics
4. Validate the bootstrap and self-hosted paths for compiler changes, and
   regenerate the tracked seed when you change what the compiler emits
5. Prefer small helpers and explicit ownership over long inline flows

## Example style

- Prefer interpolation for direct value printing: `print("count: {items.len()}")`
- Use `std.fmt` when you need a reusable template, literal braces, or common collection display helpers
- Use `std.collections` helpers like `map_list`, `filter_list`, `fold_list`, and `count_by` for straightforward list transforms
- Use `std.io.string_buffer()` for incremental text assembly in loops or builders
- Avoid long chains of `"..." + value.to_string()` in user-facing examples unless interpolation would be awkward
- Inside a `test` block, use the built-in `assert(...)` / `assert_eq(...)`. A failing `std.testing` check also fails the test, but the built-ins read better (see [docs/testing.md](testing.md))
- Prefer `std.os.process.command(...)` for child processes; use `std.io` when you specifically need lower-level stream types
- Remember that collections are shared handles; call `.copy()` (or the legacy `std.collections.copy_list(...)`, `copy_map(...)`, `copy_set(...)` wrappers) when an example wants an independent top-level container
- Prefer typed results like `T!E` when callers need to inspect the error payload; keep bare `T!` for simpler string-error paths
- Use `catch`, `unwrap_or(...)`, and `or_else(...)` in examples when they make recovery intent clearer than manual `is_err` branching

## Code in the docs

Every ```` ```pith ```` block in `README.md`, `docs/*.md`, `docs/book/*.md`, and
`skills/pith/SKILL.md` is type checked by `make doc-examples-check`, which CI runs.
`pith doc --check file.md` checks one file and reports each error at the Markdown
file's line and column.

The check reads a block the way a person reads it, so most blocks need no
markup:

- A block with a top-level `fn main` is a program and is checked as it stands.
  In any other block the imports, functions, types and constants named in
  capitals stay at the top level, and the other lines are checked as the body
  of a function that may fail.
- A name the block never defines, such as `source`, `req` or `User`, is taken
  to come from the code around it. So are the error type of a `!` and the type
  of a `return` in a fragment's statements.
- A name used as `name.member`, where `name` is the last part of a std module
  that has that member, is imported for the check, so `markdown.to_html(s)`
  needs no import line. A block that uses only members a module no longer has
  is not caught this way; import the module in the block to check it strictly.
- An import of a module that is not in std and cannot be found, such as
  generated code, is left out, and the names it would bind are free.
- A line that starts with `...` stands for code left out, and a function
  signature with no body under it, as in a list of an API, gets an empty one.

Mark a block ```` ```pith no-check ```` when it shows an error on purpose or a
syntax that does not exist yet. Renderers take the first word of the info
string as the language, so the block is still highlighted as Pith.

## Where to work

- Commands and their options: `compiler/pith_main.pith` and `compiler/build_cli.pith`. Run `make self-host` after a change
- The steps of a build, the programs that they need, and linking: `compiler/pipeline.pith`,
  `toolchain.pith`, `linking.pith` and `workspace.pith`. Run `make self-host` after a change
- The native program, which runs Cranelift and builds the first compiler of a checkout: `cli/src/`
- Self-hosted implementation: `compiler/`
- Dead code removal and the closure passes: `backend/ir/`. Run `make backend-tests` and
  `make self-host-ir-driver` after a change
- Build options and the table of runtime functions: `backend/shared/src/`
- The count checker: `backend/shared/pith/`. Run `make backend-tests`,
  `make count-marks-check-only` and `make count-marks-check-result-box-only` after a change
- IR parsing in Rust, Cranelift lowering and native code generation: `backend/cranelift/src/`
- The LLVM backend: `backend/llvm/pith/`. Run `make backend-tests` and `make llvm-check`
  after a change
- What an IR instruction looks like to those two Pith programs: `backend/ir/ir.pith`.
  A new instruction goes there first, and `pith test backend/ir/ir.pith` checks it
- Runtime support: `runtime/src/`, with its ABI tables in `runtime/abi/`
- Native TLS and higher-level protocol work: `std/net/tls.pith`, `std/net/tls13.pith`, `std/net/tls12.pith`, `std/net/http.pith`, `std/net/http2/*.pith`, `std/net/grpc.pith`, `std/net/websocket.pith`
- Language and diagnostic docs: `docs/`

## Common validation commands

```
cargo test --workspace --locked
cargo build --release
./target/release/pith run examples/hello.pith
make self-host
./compiler/pith_main run examples/hello.pith
make run-examples-self
make run-regressions-self
make bootstrap
```

## The tracked bootstrap seed

`compiler/bootstrap/ir_driver.ir` is a generated file, never written by hand.
The compiler is written in Pith, so a fresh clone has nothing to compile it with.
`pith bootstrap` builds `compiler/ir_driver` from the seed with Cranelift, and
`compiler/pith_main` with that. `pith` runs it by itself when `pith_main` is missing or
older than the seed, as it is after a pull or checkout that moved the compiler. Apart
from that, nothing in a working tree reads the seed, so it goes stale quietly.

Regenerate it whenever you change anything the compiler emits from. That is
more than the emitter: `ir_driver.pith` imports the parser and the checker, so
a one-line parser edit moves it too.

```
make refresh-bootstrap-seed     # regenerate, then commit the file
make check-bootstrap-seed       # does the tracked seed match what this source emits?
make smoke-bootstrap-seed       # can a fresh clone bootstrap from it?
```

When adding a new runtime function that `std/` calls, bootstrap in two steps:
add the runtime implementation, `runtime/abi/{runtime_functions,runtime_ownership}.txt`
rows, and `compiler/` builtin/lowering declarations first, run
`cargo build --release` and `make self-host-ir-driver`, then add the callers in
`std/*.pith`, and finally run `make self-host-ir-driver refresh-bootstrap-seed
check-bootstrap-seed smoke-bootstrap-seed`.

A builtin can be a function in Pith instead. Put it in a module under `std/runtime/`,
with its tests, and add its name to `compiler/pith_builtins.pith`. It needs no table rows.
A program can't import such a module (E333), so a test that needs one belongs in
`std/runtime/` too, in the module or in a file `NAME_test.pith` beside it.
A method of `String` is a function named `string_` and the method's name, and
`TYPES_WITH_METHODS` in the same file has the other types with such methods.
It can call the system through `extern "c"`, and the runtime through `extern "pith"`, which
only std can use (see [the IR contract](ir-contract.md)). The compiler loads the module only
for a program that names the builtin, but that program compiles the module too, so keep it
small. The modules in `LIBRARY_MODULES` are the exception: they are
[compiled once](ir-contract.md#the-pith-library). If one of them calls a function of another
`std` module, that module has to be in `LIBRARY_PARTS`; the build of the library fails until
it is. A system call that can take a while belongs in a `blocking fn`, and a function that
makes many of them in a row belongs in an errand (`std/runtime/errand.pith`), so that other
tasks keep running. Code that shares words of raw memory between tasks uses the
`pith_atomic_` functions, and needs a model
([testing](internals/testing.md#protocols-between-threads)).

To move a builtin from the runtime to Pith, build the compiler once while the runtime
still has the function: `./target/release/pith compile compiler/ir_driver.pith
compiler/ir_driver.step`, and move the result to `compiler/ir_driver`. Then remove the
function and its table rows, run `cargo build --release`, and refresh the seed.

For runtime, memory, and tooling gates, the main targets are:
`make check-no-panics`, `make check-tls-barriers`, `make count-marks-check-only`,
`make rc-check-only`, `make leak-check-only`, `make test-std-self`,
`make cli-tools-check`, `make lsp-check-only`, `make green-tests`, and
`make test-cycle-gc`.

Both checks run in CI, and neither one closes the gap by itself. A branch
regenerates against its own base, so it stays self-consistent and passes even
when the trunk has moved underneath it. When several seed-touching branches
merge in a row, whichever lands last carries a seed generated against a base
that no longer exists, silently replaces the others, and leaves the trunk
unbuildable from scratch. So rebase onto the trunk before merging a change that
regenerates the seed, and merge those one at a time.

If `check-bootstrap-seed` fails on a branch where you changed nothing that
emits, do not just regenerate: the seed was already stale before you got there,
and regenerating buries someone else's problem in your diff. Rebase first.

For TLS-facing changes, add a live sanity check after the normal loop:

```
./compiler/pith_main run tests/live/test_tls_echo_live.pith
```
