# The LLVM backend

`pith build --release app.pith` compiles a program with LLVM. Cranelift is the default: it
compiles faster, and LLVM's output runs faster. `PITH_BACKEND=llvm` selects this backend
for every build, which is what the test suites use.

The backend needs `clang`, `opt` and `llc` from LLVM 19 or later, and `ld`. It takes LLVM
from the path, or else the newest one in the directories where Homebrew and the Linux
distributions put it (`LLVM_HOMES` in `find_llvm.pith`). For stack traces that name the callers
of inlined functions, use LLVM 21 or later.

The input is the same text IR that the Cranelift backend reads, without dead code and
with closures taken apart where possible (`backend/ir/finish.pith`). The output is a set of
LLVM modules, which the LLVM tools compile in parallel and `ld -r` joins into one object.

## The files

The backend is a Pith program, `llvm_driver`, in `pith/`. A release has it in `lib/`. In a
checkout, `pith` builds it with Cranelift the first time that it is needed, and again when
its sources change, which takes less than a second.

| Step | Files in `pith/` |
|---|---|
| Reading a program | `program.pith`, `text.pith`, `declarations.pith`, `externs.pith`, `runtime_info.pith` |
| Lowering | `lowering.pith`, `lower_function.pith`, `function_facts.pith`, `arithmetic.pith`, `arrays.pith`, `calls.pith`, `inline_calls.pith`, `objects.pith`, `metadata.pith` |
| Loops with one check for many passes | `jumps.pith`, `loops.pith`, `sizes.pith`, `batches.pith` |
| Short branches that run both ways | `forks.pith` |
| Writing the modules | `modules.pith` |
| Stack trace tables | `traces.pith` |
| Finding and running the LLVM tools | `find_llvm.pith`, `tools.pith` |

Each IR line becomes an `Instruction`, which the package in `backend/ir/` defines. `lowering.pith`
holds the state of one function, `function_facts.pith` finds out what is known ahead of its
first line, and `lower_function.pith` goes through its lines.

The crate in `src/` holds what only the native program knows. `handoff.rs` writes two
files: `runtime.txt`, with the layout of the runtime's objects and the list of runtime
functions, and `prelude.ll`, the runtime's fast paths as LLVM IR. `pith runtime-facts
<directory>` puts them where `llvm_driver` looks for them.

## Settings

| Variable | Effect |
|---|---|
| `PITH_LLVM_DRIVER` | Another build of `llvm_driver` to use |
| `PITH_LLVM_OPT` | Optimization level, `-O2` by default |
| `PITH_LLVM_FLAGS` | More arguments for `clang` |
| `PITH_LLVM_SHARDS` | Number of modules. The default depends on the size of the program |
| `PITH_LLVM_JOBS` | Number of LLVM commands that run at once. The default is the number of cores |
| `PITH_LLVM_KEEP` | Keep the directory with the modules, and print its path |
| `PITH_LLVM_TIME` | Print how long writing the modules and running the LLVM tools took |

## Checks

- `make backend-tests` runs the unit tests. They check the text of the modules, so they
  do not need LLVM.
- `make llvm-check` runs the test suites on this backend.
