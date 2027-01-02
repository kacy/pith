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
| Objects of earlier builds | `object_cache.pith` |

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
| `PITH_DEBUG_INFO` | `1`, `on`, `true`, or `yes` to emit DWARF debug info (`-g` / `--debug` sets this too) |
| `PITH_LLVM_OPT` | Optimization level, `-O2` by default |
| `PITH_LLVM_FLAGS` | More arguments for `clang` |
| `PITH_LLVM_SHARDS` | Number of modules. The default depends on the size of the program |
| `PITH_LLVM_JOBS` | Number of LLVM commands that run at once. The default is the number of cores |
| `PITH_LLVM_KEEP` | Keep the directory with the modules, and print its path |
| `PITH_LLVM_TIME` | Print how long writing the modules and running the LLVM tools took, and how many objects came from the cache |
| `PITH_OBJECT_CACHE` | `on` (default), `off`, or an absolute path: keep the object of each module and use it again |
| `PITH_OBJECT_CACHE_MB` | How many MB that directory may hold, 512 by default |

## The object cache

The cache is on by default (`PITH_OBJECT_CACHE=off` disables it). [Performance](../../docs/performance.md#reusing-parts-of-an-earlier-build)
describes its settings and what it saves. The program is divided into the same modules with
and without the cache, so the result is the same, byte for byte.

A build that took the wrong object would make a wrong program and print no error. The name of
an object is therefore a SHA-256 hash of everything that it depends on:

| Part of the key | What it covers |
|---|---|
| The text of the module | The source, `ir_driver`, and each setting that changes the IR or the lowering: quarantine, count checks, the result ABI, preemption checks, inlining, debug info, the number of modules, the sanitizers, and whether the program uses the precompiled library |
| The start of the text, which all modules share | The layout of the runtime's objects, its fast paths and its functions |
| The names, files and lines of the functions that the module's trace tables name, the files of the program, and the number of the module | The trace tables, which `traces.pith` adds to the assembly |
| The hash of `llvm_driver` | The code that writes these tables |
| The path, size, inode, modification time and change time of `clang`, `opt`, `llc` and the libraries of LLVM | A different or updated LLVM. No program can set the change time, so a file with the same size and modification time is still another one |
| What `clang -###` prints for the options of this build | The version, the target, the assembler step, and the CPU with its features |
| The commands for this module | The optimization level, the passes for a module with one huge function, and whether that function can call itself |

Linking comes after the cache, so `PITH_KEEP_SYMBOLS`, `PITH_LD`, `CC` and the content of the
precompiled library are not part of the key. `-g` and `PITH_DEBUG_INFO=1` are part of the key
because they change the module IR, the clang compilation-directory option, and the emitted
object sections.

An option can name a file, and the key does not cover the content of such a file. A build
therefore does not use the cache when `PITH_LLVM_FLAGS` or `CCC_OVERRIDE_OPTIONS` is set, when
`PITH_LLVM_OPT` is not one of the usual levels, or when `clang -###` reports a configuration
file. With the cache, `clang` gets `--no-default-config`, so a configuration file that appears
during the build has no effect.

One case is not covered: a `clang` that is a script and takes options from a file of its own.
The key has the options that `clang -###` shows at the start of the build. It does not have the
content of a file that such an option names, and a change during the build is not noticed.

The numbers of metadata continue through the whole program. The key counts them from 0 in each
module. Otherwise a change in one module would change the keys of all later ones.

The directory of a cache has a file `pith-objects`, which starts with a line that the cache
wrote. A build writes this file to a new or empty directory. If a directory has other files and
lacks this one, a build writes and removes nothing there. The other lines are the sizes of the
objects that builds added, so a build can see whether the limit is reached without a look at
every object.

A file in the cache starts with its own key and the hash of the object. A build uses the file
only if both are right, if it is a regular file and not a link, if the file and the directory
belong to the user, if the directory itself is not a link, and if no other user can write to
them. It opens the file once and asks the open file, so nobody can exchange it after the check.

A build writes a file under a temporary name and renames it when it is complete. If the build is
killed before that, the next cleanup removes the temporary file once it is an hour old. A build
keeps nothing if a file of LLVM changed while it ran.

`make llvm-check` runs `tooling/object_cache_check.sh` on Linux. It compares programs with and
without the cache, byte for byte, after changes of the source, the settings and LLVM, with
damaged files, with several builds at once, and after builds that were killed at each step of
writing an object.

## Debug info

Pass `-g` or `--debug` to `pith build`, `pith run`, or `pith test` (or set `PITH_DEBUG_INFO=1`)
to emit DWARF debug info in LLVM builds:

```sh
pith build --release -g app.pith
```

With debug info enabled, the backend emits DWARF v4 compile units, real `.pith` file paths,
function subprograms with linkage names, line tables covering statements and control-flow
headers, and `#dbg_declare` / `#dbg_value` records for user parameters and locals (`Int`,
`Float`, pointers, and fixed-size arrays; compiler temps starting with `__` are omitted and
alpha-rename suffixes such as `$1` are stripped from display names). The linker skips `-s` on
Linux and `-Wl,-x` on macOS, and runs `dsymutil` on macOS before temporary objects are deleted.

Pith's `.Lpith_*` runtime backtrace tables stay enabled alongside DWARF, so `std.debug.backtrace()`
and crash stack traces work together with `gdb`, `lldb`, `addr2line`, and `llvm-dwarfdump`.
Modules use a fixed `source_filename` and `-ffile-compilation-dir=.` so debug builds stay
deterministic across working directories and reuse `PITH_OBJECT_CACHE`.

Debug builds default to `-O2`, where LLVM may inline or register-promote variables. Set
`PITH_LLVM_OPT=-O0` when stepping line by line. Passing `-g` on a default Cranelift build
keeps linker symbols and emits no error, without generating DWARF sections.

## Checks

- `make backend-tests` runs the unit tests. They check the text of the modules, so they
  do not need LLVM.
- `make llvm-check` runs the test suites on this backend.
