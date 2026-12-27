# The LLVM backend

`PITH_BACKEND=llvm pith build app.pith` compiles a program with LLVM. Cranelift is still
the default: it compiles faster, and LLVM's output runs faster. This backend needs
`clang`, `opt`, `llc` and `ld` on the path, from LLVM 19 or later. For stack traces that
name the callers of inlined functions, use LLVM 21 or later.

The input is the same text IR that the Cranelift backend reads. The output is a set of
LLVM modules, which the LLVM tools compile in parallel and `ld -r` joins into one object.

## Two versions

There is one version in Rust and one in Pith. The Rust one is used unless you ask for the
other.

| | Rust, in `src/` | Pith, in `pith/` |
|---|---|---|
| Use it with | `PITH_BACKEND=llvm` | `PITH_BACKEND=llvm` and `PITH_LLVM_DRIVER=<path>` |
| Reading a program | `program.rs`, `runtime_info.rs` | `program.pith`, `ir_text.pith`, `runtime_info.pith` |
| Lowering | `lower.rs` | `lower.pith`, `inline_calls.pith` |
| Loops with one check for many passes | `loops.rs`, `sizes.rs` | `loops.pith`, `sizes.pith` |
| Short branches that run both ways | `forks.rs` | `forks.pith` |
| Closure passes | `backend/shared/src/closure_opt` | `closures.pith`, `copies.pith`, `flow.pith` |
| Writing the modules | `modules.rs` | `modules.pith` |
| Stack trace tables | `traces.rs` | `traces.pith` |
| Running the LLVM tools | `tools.rs` | `tools.pith` |

To use the Pith version, build it first:

```sh
pith build backend/llvm/pith/llvm_driver.pith
export PITH_BACKEND=llvm PITH_LLVM_DRIVER=$PWD/backend/llvm/pith/llvm_driver
pith build app.pith
```

The two versions must write the same modules, byte for byte. When you change one, change
the other, and then run `make llvm-versions-check`. It compares them on every program in
the repository without running LLVM, which takes about 20 seconds.

Some of the input exists only in Rust: the layout of the runtime's objects and the list of
runtime functions. `handoff.rs` writes these to files that the Pith version reads. It also
writes `prelude.ll` with its constants filled in, and `tools.rs` writes the list of LLVM
commands.

## Settings

| Variable | Effect |
|---|---|
| `PITH_LLVM_DRIVER` | The build of the Pith version to use |
| `PITH_LLVM_COMPARE` | With `PITH_LLVM_DRIVER`: compile with both versions, and stop if the objects differ |
| `PITH_LLVM_OPT` | Optimization level, `-O2` by default |
| `PITH_LLVM_FLAGS` | More arguments for `clang` |
| `PITH_LLVM_SHARDS` | Number of modules. The default depends on the size of the program |
| `PITH_LLVM_JOBS` | Number of LLVM commands that run at once. The default is the number of cores |
| `PITH_LLVM_KEEP` | Keep the directory with the modules, and print its path |
| `PITH_LLVM_TIME` | Print how long each stage took (Rust version only) |

## Checks

- `make llvm-versions-check` compares the two versions.
- `make llvm-check` runs the test suites on this backend. Set `PITH_LLVM_DRIVER` to run
  them on the Pith version, and `PITH_LLVM_COMPARE` as well to compile every program
  with both.
