# The LLVM backend

`pith build --release app.pith` compiles a program with LLVM. Cranelift is the default: it
compiles faster, and LLVM's output runs faster. `PITH_BACKEND=llvm` selects this backend
for every build, which is what the test suites use.

The backend needs `clang`, `opt` and `llc` from LLVM 19 or later, and `ld`. It takes LLVM
from the path, or else the newest one in the directories where Homebrew and the Linux
distributions put it (`LLVM_HOMES` in `tools.rs`). For stack traces that name the callers
of inlined functions, use LLVM 21 or later.

The input is the same text IR that the Cranelift backend reads. The output is a set of
LLVM modules, which the LLVM tools compile in parallel and `ld -r` joins into one object.

## Two versions

There is one version in Pith, which is used by default, and one in Rust.

| | Rust, in `src/` | Pith, in `pith/` |
|---|---|---|
| Use it with | `PITH_BACKEND=llvm-rust` | `PITH_BACKEND=llvm` |
| Reading a program | `program.rs`, `runtime_info.rs` | `program.pith`, `ir_text.pith`, `text.pith`, `declarations.pith`, `reach.pith`, `runtime_info.pith` |
| Lowering | `lower.rs` | `lower.pith`, `lowering.pith`, `facts.pith`, `arithmetic.pith`, `calls.pith`, `inline_calls.pith`, `objects.pith` |
| Loops with one check for many passes | `loops.rs`, `sizes.rs`, `lower.rs` | `jumps.pith`, `loops.pith`, `sizes.pith`, `batches.pith` |
| Short branches that run both ways | `forks.rs` | `forks.pith` |
| Closure passes | `backend/shared/src/closure_opt` | `closures.pith`, `copies.pith`, `flow.pith` |
| Writing the modules | `modules.rs` | `modules.pith` |
| Stack trace tables | `traces.rs` | `traces.pith` |
| Running the LLVM tools | `tools.rs` | `tools.pith` |

The Pith version reads each IR line into an `Instruction`, which `backend/ir/ir.pith`
defines, and matches on it. `lowering.pith` holds the state of one function, and
`lower.pith` goes through its lines.

The Pith version is a program, `llvm_driver`. A release has it in `lib/`. In a checkout,
`pith` builds it with Cranelift the first time that it is needed, and again when its
sources change, which takes less than a second.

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
| `PITH_LLVM_DRIVER` | Another build of `llvm_driver` to use |
| `PITH_LLVM_COMPARE` | Compile with both versions, and stop if the objects differ |
| `PITH_LLVM_OPT` | Optimization level, `-O2` by default |
| `PITH_LLVM_FLAGS` | More arguments for `clang` |
| `PITH_LLVM_SHARDS` | Number of modules. The default depends on the size of the program |
| `PITH_LLVM_JOBS` | Number of LLVM commands that run at once. The default is the number of cores |
| `PITH_LLVM_KEEP` | Keep the directory with the modules, and print its path |
| `PITH_LLVM_TIME` | Print how long writing the modules and running the LLVM tools took |

## Checks

- `make llvm-versions-check` compares the two versions.
- `make llvm-check` runs the test suites on this backend. Set `PITH_LLVM_COMPARE` to
  compile every program with both versions.
