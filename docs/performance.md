# Performance

This page summarizes where Pith stands against Go and Rust and how the
numbers are measured. The full tables are in
[bench/README.md](../bench/README.md). The dated notes from earlier tuning
work, including the profiles behind each change, are in
[history/performance-log.md](history/performance-log.md).

The numbers below hold for their date and machine. Rerun them with the
helpers in `bench/` before relying on them on different hardware.

## Where Pith stands

The current numbers come from the full suite run of 2027-01-01, at `0734d0b5`,
in [bench/README.md](../bench/README.md). Each benchmark runs next to its Go
1.27.5, Rust 1.100.1, GCC 16.2.1 (C/C++) and Blood 0.0.25 ports on a Ryzen 9
9950X, pinned to half of its cores, and every program prints the same output.

Pith has two backends. Cranelift is the default, and LLVM is the one for
[release builds](#release-builds): it compiles more slowly and makes faster
programs. Geometric-mean summary across the core suite (`bench/compare.sh`) and
across all suites combined (compute/stdlib, HTTP, gRPC, KV cache, API gateway,
catalog service, CLI tools and pure zstd):

| Language | `compare.sh` (LLVM) | `compare.sh` (Cranelift) | All suites combined (LLVM) | All suites combined (Cranelift) |
|---|---|---|---|---|
| Go 1.27.5 | 60 of 63 faster (2.92x faster) | 55 of 64 faster (2.39x faster) | 80 of 95 faster (2.13x faster) | 74 of 96 faster (1.81x faster) |
| Rust 1.100.1 | 48 of 64 faster (1.96x faster) | 38 of 65 faster (1.60x faster) | 88 of 113 faster (1.75x faster) | 77 of 114 faster (1.51x faster) |
| Blood 0.0.25 | 7 of 16 faster (1.06x slower) | 1 of 16 faster (1.31x slower) | 24 of 50 faster (1.27x faster) | 15 of 50 faster (1.10x faster) |
| C (GCC / GNU tools) | 15 of 20 faster (1.85x faster) | 13 of 21 faster (1.52x faster) | 46 of 60 faster (2.80x faster) | 45 of 61 faster (2.36x faster) |
| C++ (GCC) | 12 of 17 faster (2.14x faster) | 12 of 17 faster (1.80x faster) | 12 of 17 faster (2.14x faster) | 12 of 17 faster (1.80x faster) |

These are median wall times (or throughput) from the same 2027-01-01 sweep:

| Workload | Pith | Pith with LLVM | Go | Rust |
|---|---:|---:|---:|---:|
| JSON decode, 20M small objects | 456 ms | 369 ms | 3852 ms | 1126 ms |
| JSON walk (`list_walk`), 32 x 5k | 32.3 ms | 22.0 ms | 52.7 ms | 30.3 ms |
| JSON encode, writer / DOM | 43.7 / 55.3 ms | 23.7 / 47.5 ms | 144 / 179 ms | 57.5 / 58.9 ms |
| Regex matching, logs / search | 33.7 / 13.3 ms | 26.0 / 10.6 ms | 201 / 217 ms | 25.9 / 14.3 ms |
| Gzip, encode / decode | 21.8 / 16.1 ms | 12.5 / 12.8 ms | 27.4 / 32.7 ms | 41.1 / 12.7 ms |
| Protobuf, encode / decode | 39.6 / 89.9 ms | 27.8 / 64.3 ms | 58.2 / 64.7 ms | 39.0 / 84.6 ms |
| TLS 1.3 on loopback, 200 handshakes / 256 MiB | 50.6 / 64.0 ms | 44.8 / 63.3 ms | 97.6 / 76.7 ms | 37.7 / 63.5 ms |
| HTTP head parsing, 1M requests | 139 ms | 102 ms | 501 ms | 126 ms |
| Sort 100k, 30 rounds, ints / strings | 86.8 / 155 ms | 62.6 / 108 ms | 512 / 656 ms | 62.5 / 321 ms |
| Event ledger, 200k events | 55.1 ms | 48.2 ms | 98.8 ms | 52.2 ms |
| Std pipeline, 50k records | 47.0 ms | 38.8 ms | 84.5 ms | 57.1 ms |
| Levenshtein, 6,320 pairs | 1240 ms | 1136 ms | 1281 ms | 1125 ms |
| Search index (BM25), single / 16 workers | 346 / 254 ms | 302 / 204 ms | 361 / 247 ms | 305 / 204 ms |
| Map updates, 100M int / 50M string | 288 / 293 ms | 258 / 232 ms | 677 / 520 ms | 706 / 469 ms |
| Map churn, int / string keys | 109 / 69.2 ms | 79.3 / 47.0 ms | 205 / 136 ms | 197 / 190 ms |
| Expression tree (`ast_eval`) | 117 ms | 108 ms | 88.6 ms | 128 ms |
| Closure calls / error handling | 29.8 / 158 ms | 29.6 / 138 ms | 59.4 / 186 ms | 42.4 / 150 ms |
| Channel fan-out, 1M messages | 22.1 ms | 20.1 ms | 49.2 ms | 479 ms |
| Task ping-pong, 2M rounds | 269 ms | 247 ms | 313 ms | 510 ms |
| 2M tasks from main | 168 ms | 165 ms | 244 ms | 395 ms |
| SHA-512, 256 MB (hash only) | 170 ms | 170 ms | 190 ms | 219 ms |
| HTTP server at 32 / 256 connections | 1.25M / 1.99M req/s, p99 49 / 212 us | 1.25M / 2.12M req/s, p99 49 / 186 us | 750k / 982k req/s, p99 298 / 1970 us | 1.08M / 1.73M req/s, p99 79 / 278 us |
| gRPC unary calls, 16 B, 8 at once | 122.7k/s | 126.6k/s | 116.9k/s (grpc-go) | 94.1k/s (tonic) |
| API gateway, forwarding, 64 / 256 / 1024 connections | 679k / 697k / 658k req/s | 724k / 752k / 710k req/s | 267k / 385k / 340k req/s | 574k / 749k / 878k req/s (hyper) |
| KV cache, `1:128` / `16:32` / `16:128` | 2.09M / 15.86M / 25.27M ops/s | 2.10M / 15.90M / 26.28M ops/s | 2.09M / 15.42M / 27.66M ops/s | 1.51M / 15.04M / 20.75M ops/s |

Pith is slower than Go on recursive enum trees, reference cycles, pure zstd,
one-request-per-connection catalog latency, and pipelined KV at 128 connections
(plus protobuf decoding under Cranelift). The default build is slower than Rust
on 27 of 65 compute rows, LLVM trails Rust by more than 2% on 8 of 64, and both
builds trail `hyper` on plain gateway throughput at 1024 connections (with
lower p99 and 40% less memory). The Go and Rust versions were written for this
project; faster ports are welcome.

## Against Blood

[bench/README.md](../bench/README.md#against-blood) also compares Pith with
[Blood](https://blood-lang.org) 0.0.25, a language that compiles through LLVM,
on 17 rows and five command-line tools.

Without `tight_loop`, which LLVM replaces with a formula, Pith's LLVM build
takes 1.06 times as long as Blood across the 16 standard rows (geometric mean),
and the default build 1.31 times. Written with [fixed-size arrays](arrays.md),
as Blood's port is, `nbody_array` matches Blood under LLVM (113.6 vs 112.8 ms)
and brings the 16-row geometric mean to 1.05 times Blood. Even with dynamic
lists, `nbody` dropped from 1.78x to 1.05x Blood (117.9 vs 112.8 ms) after
nested bounds-check elimination and TBAA updates (`#1709`). The LLVM build is
faster than Blood on 7 of the 16 standard rows (`map_update/string_100k`,
`json_encode/writer`, `map_churn/string_struct`, `ast_eval`,
`map_update/string`, `map_update/string_1k`, and `mandelbrot`), and within 2%
on `spectral_norm`. The largest remaining gaps are `binary_trees` (1.62x),
`map_churn/int_struct` (1.37x), `levenshtein` (1.28x), and
`search_index/single` (1.21x).

Across all 34 command-line tool workloads, Pith LLVM is faster than Blood's
tools on 17 of 34 and 1.45x faster on average (24 of 50 and 1.27x faster when
combined with `compare.sh`). `pawk` beats `bawk2` on every row, `pjq` is 6.8 to
13.4 times faster than `bjq` on totals and edges ahead on `extract -r`, `pdu`
is 2.4 to 2.7 times faster than `bdu` in `/usr/include`, and `pgrep` beats
`bgrep` on four of six 100 MB log rows while beating `rg` on all 11 rows.
Blood's `bgrep` and `bfd` stay ahead on `/usr/include` directory walks, and
`bjq` stays 7% to 13% ahead of `pjq` on `project -c` and `array extract -r`.
Blood has no ports in the server suites, so those tables have Pith, Go and Rust
only.

Blood's builds need a CPU with AVX2 by default, and Pith's run on any x86-64 CPU.
That accounts for little of the gap. On 2026-12-27, when the LLVM build took 1.37
times as long as Blood on average, it took 1.39 times with both languages built for
any x86-64 CPU, 1.36 times for those with AVX2, and 1.39 times for the benchmark
machine's own.

## Release builds

`pith build --release` compiles with LLVM:

    pith build --release app.pith

`pith run`, `pith test` and `pith package build` take the option too. Over 69
rows of the suite on 2027-01-01, a release build takes 17% less time than a
default one on average (0.83x). It is more than 3% faster on 59 of them and more
than 3% slower on 3. It also takes longer to compile, so the default build is
the better one while you work on a program.

LLVM is not part of Pith. Install version 19 or later first:

| System | Command |
|---|---|
| macOS, Apple silicon | `brew install llvm` |
| macOS, Intel | LLVM's own package, below |
| Ubuntu 24.04 | `sudo apt install clang-19 llvm-19` |
| Fedora | `sudo dnf install clang llvm` |
| Arch Linux | `sudo pacman -S clang llvm` |

Pith looks for LLVM on the path and then in the directories that these packages
use. Builds without `--release` do not need it.

Homebrew no longer has prebuilt packages for Intel Macs, so `brew install llvm`
compiles LLVM there, which takes hours. Version 19 of LLVM is the last one with a
package for them. It is a download of 1.5 GB, and Pith needs only three of its
programs:

```sh
name=LLVM-19.1.7-macOS-X64
curl -LO https://github.com/llvm/llvm-project/releases/download/llvmorg-19.1.7/$name.tar.xz
tar -xJf $name.tar.xz $name/bin/clang $name/bin/clang-19 $name/bin/opt $name/bin/llc
export PATH="$PWD/$name/bin:$PATH"
```

The LLVM backend is newer than the default one. If a program behaves differently
with `--release`, that is a bug, and a report is welcome.

### Debug info

Add `-g` or `--debug` (or set `PITH_DEBUG_INFO=1`) on an LLVM build to include DWARF debug
info for `gdb`, `lldb`, `addr2line`, and profilers while keeping Pith's runtime stack traces:

```sh
pith build --release -g app.pith
PITH_LLVM_OPT=-O0 pith build --release -g app.pith   # unoptimized for stepping
```

Debug builds keep symbols at link time, run `dsymutil` on macOS before temporary objects are
removed, and use a separate object-cache key from non-debug builds. Without `--release` (on the
default Cranelift backend), `-g` keeps linker symbols without emitting DWARF. See
[backend/llvm/README.md](../backend/llvm/README.md#debug-info) for details.

### Reusing parts of an earlier build

A release build compiles a program in several parts. By default it keeps the compiled parts
and uses them again in the next build when they have not changed. Control it with
`PITH_OBJECT_CACHE`:

| Setting | Effect |
|---|---|
| unset or `PITH_OBJECT_CACHE=on` | Keep the parts in `$XDG_CACHE_HOME/pith/objects`, or in `~/.cache/pith/objects` (default) |
| `PITH_OBJECT_CACHE=<absolute path>` | Keep them in this directory, which has to be new, empty or an earlier cache |
| `PITH_OBJECT_CACHE=off` | Keep nothing and compile every part fresh |
| `PITH_OBJECT_CACHE_MB=<number>` | How many MB the directory may hold, 512 by default. Over the limit, the parts that were used least recently are removed |

`1`, `yes` and `true` mean `on`, and `0`, `no` and `false` mean `off`. A relative path is an
error.

The program is the same with and without the cache, byte for byte. To empty the cache,
delete the directory.

Build times on an AMD desktop with 16 threads, in milliseconds:

| Program | Without the cache | No change | One changed function | A new function |
|---|---|---|---|---|
| `tools/purl` | 3,082 | 1,093 | 1,380 | 1,696 |
| `examples/http_api.pith` | 2,423 | 817 | 995 | 987 |
| `bench/http_server.pith` | 789 | 382 | 665 | 703 |
| `bench/event_ledger.pith` | 585 | 180 | 440 | 499 |
| `bench/json_encode.pith` | 363 | 96 | 365 | 370 |

Large programs gain most. The parts are compiled at the same time, and one part of
`http_server` takes 0.2 to 0.4 seconds, so a build after a change takes at least that long.
`json_encode` has only two parts and gains nothing after a change. On 4 cores, `http_server`
takes 1,168 ms without the cache and 674 ms with it after one changed function. When a
program imports another module of the standard library for the first time, it is divided in
another way, and the next build reuses nothing.

A build does not use the cache in these cases:

- Other users can write to the directory, it belongs to another user, or the path itself is a symlink.
- The directory has files that are not from a cache. A build does not change them.
- `PITH_LLVM_FLAGS` is set, or `clang` has a configuration file.

It then compiles every part and prints no message.

## Which CPUs a build runs on

`pith build` compiles for any CPU of the machine's architecture, so a program
built on a new machine also runs on an old one. Set `PITH_CPU=native` to use
every instruction the build machine has. The program then needs that CPU or a
newer one, and stops with an illegal instruction elsewhere.

    PITH_CPU=native pith build app.pith

Most programs gain little from it. On 2026-12-27, the benchmark suite ran at most
1% faster on average when the programs and the runtime were built for CPUs with
AVX2. The runtime already looks for newer instructions when it parses JSON,
searches text or hashes.

## A note on how these are measured

The cross-language harnesses interleave: one round runs every language once,
and a round repeats for the trial count. They used to measure each language to
completion in turn, which on a small shared box hands whoever goes first a
systematic advantage, because ambient load drifts over the length of a run and
pools on whoever goes last. It was worth roughly 2x. The event_ledger runner
also used to re-run each binary once per metric column, so a row's phase times
did not come from the same work and need not sum to that row's own total.

Two habits follow from that. **Discard the first run after a build**, which
competes with whatever the build left behind. And **read the non-Pith columns
before the Pith one**: they are fixed programs, so when they reproduce their
published figures the run is trustworthy, and when they do not, nothing in that
run is.

A third habit applies to changes inside the runtime rather than across
languages: **prefer instruction counts to wall time for attribution.** A
compile-time change once read +5.6% eight rounds running and was noise (a
byte-identical binary at two paths read −2.8% under the same protocol), while
callgrind put it at +0.06%. `tooling/callgrind_ab.sh` runs two arms under
callgrind and reports totals, the delta, and the hottest functions of each.
The linker strips symbols by default, so build the program under test with
`PITH_KEEP_SYMBOLS=1` first or the runtime reports as anonymous addresses.
`tooling/null_ab.sh` times one binary against a copy of itself to show what
the box adds on its own. A real A/B that lands inside that spread has shown
nothing. An instruction count cannot see a memory-ordering stall, so the two
instruments answer different questions, and a barrier's cost still needs the
timing protocol, with the null floor established first.

`PITH_PERF_STATS=1` also counts the count operations. The `rc ops` line
gives the retains and releases of each counted kind (strings keep their own
line), the struct releases that took the sole-owner path, and the weak
references taken and dropped. A second line counts struct allocations by
field count. An optional shell has two fields and a result box three, so that
line shows how much of a program's struct traffic is wrappers and how much is
its own types.

To see where the time goes, `PITH_PROF=<file>` makes any Pith program sample
itself: every 250 us of CPU time it records the instruction that was running,
and at exit it writes those addresses with the process's memory map.
`tooling/prof_report.py <program> <file>` prints the flat profile by function.
Build the program with `PITH_KEEP_SYMBOLS=1` first. Samples inside libc
resolve to its nearest exported symbol, so the allocator's internals show
under borrowed names such as `_dl_mcount_wrapper`; read those as malloc and
free.

`PITH_ALLOC_SITES=<n>` answers which code allocates. For one heap allocation
in every n it walks the stack to the first compiled function, and at exit it
prints the busiest functions by kind: string, list, map, bytes, closure, and
struct by field count. So `struct/3` in a hot function is usually a result box
and `struct/2` an optional shell. Each sample costs a stack walk, so pick an n
that keeps the run short, and build with `PITH_KEEP_SYMBOLS=1`.

## How to rerun

```
./target/release/pith build bench/std_pipeline.pith
for i in 1 2 3 4 5; do ./bench/std_pipeline 50000; done   # take medians
./target/release/pith build bench/catalog_workload.pith
for i in 1 2 3 4 5; do ./bench/catalog_workload 200000; done
./target/release/pith build bench/closure_error.pith      # closures + error paths
for i in 1 2 3 4 5; do ./bench/closure_error 200000; done
./target/release/pith build bench/green_fanout.pith       # per-task memory under fan-out
./bench/green_fanout 200000                               # green (the default on Linux, macOS, and BSDs): flat rss
PITH_GREEN=0 ./bench/green_fanout 200000                  # os threads: watch rss grow
./bench/green_fanout 500000                               # peak rss should barely move
bench/chan_fanout_bench.sh 1000000 9                      # channels, four languages, checksum-checked
```

Go and Rust counterparts build per `bench/README.md`; `closure_error`
builds with `go build -o bench/closure_error_go bench/closure_error.go`
and `rustc -O bench/closure_error.rs -o bench/closure_error_rust`.
`chan_fanout_bench.sh` builds its own four (Pith, Go, rustc, Zig) and
refuses to print a table unless every run agrees on the checksum; it
measures Pith twice, once per backend.
