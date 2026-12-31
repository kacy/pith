# Performance

This page summarizes where Pith stands against Go and Rust and how the
numbers are measured. The full tables are in
[bench/README.md](../bench/README.md). The dated notes from earlier tuning
work, including the profiles behind each change, are in
[history/performance-log.md](history/performance-log.md).

The numbers below hold for their date and machine. Rerun them with the
helpers in `bench/` before relying on them on different hardware.

## Where Pith stands

The current numbers come from the full suite run of 2026-12-31, at `aaf78d35`,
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
| Go 1.27.5 | 53 of 63 faster (2.64x faster) | 51 of 64 faster (2.10x faster) | 70 of 95 faster (1.96x faster) | 68 of 96 faster (1.64x faster) |
| Rust 1.100.1 | 42 of 64 faster (1.75x faster) | 35 of 65 faster (1.41x faster) | 78 of 113 faster (1.59x faster) | 68 of 114 faster (1.37x faster) |
| Blood 0.0.25 | 5 of 16 faster (1.10x slower) | 0 of 16 faster (1.41x slower) | 21 of 50 faster (1.23x faster) | 16 of 50 faster (1.05x faster) |
| C (GCC / GNU tools) | 14 of 20 faster (1.79x faster) | 12 of 21 faster (1.45x faster) | 46 of 60 faster (2.66x faster) | 44 of 61 faster (2.22x faster) |
| C++ (GCC) | 13 of 17 faster (1.89x faster) | 11 of 17 faster (1.58x faster) | 13 of 17 faster (1.89x faster) | 11 of 17 faster (1.58x faster) |

These are median wall times (or throughput) from the same 2026-12-31 sweep:

| Workload | Pith | Pith with LLVM | Go | Rust |
|---|---:|---:|---:|---:|
| JSON decode, 20M small objects | 450 ms | 351 ms | 3845 ms | 1100 ms |
| JSON walk (`list_walk`), 32 x 5k | 31.7 ms | 21.7 ms | 52.5 ms | 30.4 ms |
| JSON encode, writer / DOM | 53.5 / 58.3 ms | 23.3 / 46.9 ms | 144 / 179 ms | 56.7 / 60.2 ms |
| Regex matching, logs / search | 47.1 / 14.0 ms | 33.8 / 11.4 ms | 200 / 215 ms | 26.1 / 14.3 ms |
| Gzip, encode / decode | 21.2 / 20.2 ms | 13.4 / 16.1 ms | 26.8 / 32.8 ms | 40.6 / 12.9 ms |
| Protobuf, encode / decode | 63.4 / 94.4 ms | 43.1 / 76.1 ms | 57.4 / 64.3 ms | 33.8 / 84.3 ms |
| TLS 1.3 on loopback, 200 handshakes / 256 MiB | 49.1 / 63.7 ms | 45.1 / 62.5 ms | 97.0 / 76.2 ms | 37.3 / 62.5 ms |
| HTTP head parsing, 1M requests | 215 ms | 144 ms | 496 ms | 125 ms |
| Sort 100k, 30 rounds, ints / strings | 82.0 / 155 ms | 63.0 / 107 ms | 504 / 651 ms | 61.3 / 319 ms |
| Event ledger, 200k events | 56.1 ms | 48.2 ms | 97.4 ms | 51.9 ms |
| Std pipeline, 50k records | 49.2 ms | 39.4 ms | 83.0 ms | 56.9 ms |
| Levenshtein, 6,320 pairs | 1237 ms | 1134 ms | 1279 ms | 1124 ms |
| Search index (BM25), single / 16 workers | 352 / 258 ms | 295 / 203 ms | 356 / 245 ms | 304 / 206 ms |
| Map updates, 100M int / 50M string | 325 / 287 ms | 256 / 237 ms | 672 / 503 ms | 703 / 461 ms |
| Map churn, int / string keys | 117 / 75.4 ms | 78.5 / 46.7 ms | 206 / 136 ms | 196 / 189 ms |
| Expression tree (`ast_eval`) | 118 ms | 110 ms | 88.9 ms | 127 ms |
| Closure calls / error handling | 29.5 / 164 ms | 29.4 / 147 ms | 59.3 / 183 ms | 42.0 / 152 ms |
| Channel fan-out, 1M messages | 22.4 ms | 20.1 ms | 49.0 ms | 484 ms |
| Task ping-pong, 2M rounds | 292 ms | 244 ms | 312 ms | 512 ms |
| 2M tasks from main | 407 ms | 398 ms | 243 ms | 396 ms |
| SHA-512, 256 MB (hash only) | 246 ms | 245 ms | 188 ms | 216 ms |
| HTTP server at 32 / 256 connections | 1.22M / 2.04M req/s, p99 48 / 221 us | 1.24M / 2.14M req/s, p99 49 / 199 us | 752k / 984k req/s, p99 298 / 1960 us | 1.09M / 1.74M req/s, p99 89 / 275 us |
| gRPC unary calls, 16 B, 8 at once | 122.0k/s | 125.8k/s | 116.4k/s (grpc-go) | 94.6k/s (tonic) |
| API gateway, forwarding, 64 / 256 / 1024 connections | 666k / 689k / 651k req/s | 719k / 752k / 706k req/s | 271k / 389k / 339k req/s | 573k / 756k / 884k req/s (hyper) |
| KV cache, `1:128` / `16:32` / `16:128` | 2.07M / 11.99M / 20.64M ops/s | 2.09M / 13.70M / 22.48M ops/s | 2.10M / 15.50M / 27.72M ops/s | 1.51M / 15.09M / 20.86M ops/s |

Pith is slower than Go on protobuf decoding, recursive enum trees, reference
cycles, pure zstd, spawning many tasks from the main thread, and KV traffic in
batches. The default build is slower than Rust on nearly half of the compute
rows, and both builds trail `hyper` on plain gateway throughput at 1024
connections (with lower p99 and 39% less memory). The Go and Rust versions were
written for this project; faster ports are welcome.

## Against Blood

[bench/README.md](../bench/README.md#against-blood) also compares Pith with
[Blood](https://blood-lang.org) 0.0.25, a language that compiles through LLVM,
on 17 rows and five command-line tools.

Without `tight_loop`, which LLVM replaces with a formula, Pith's LLVM build
takes 1.10 times as long as Blood across the 16 standard rows (geometric mean),
and the default build 1.41 times. Written with [fixed-size arrays](arrays.md),
as Blood's port is, `nbody_array` matches Blood under LLVM (113.3 vs 112.5 ms)
and brings the 16-row geometric mean to 1.06 times Blood. The LLVM build is
faster than Blood on `map_update/string_100k`, `json_encode/writer`,
`map_churn/string_struct` (0.93x after inline struct values in maps landed in
`#1695`), `ast_eval` and `mandelbrot`, and within 2% of it on
`map_update/string`, `spectral_norm` and `map_update/string_1k`. The remaining
gaps are `nbody` with dynamic lists (1.77x), `binary_trees` (1.66x),
`map_churn/int_struct` (1.36x) and `levenshtein` (1.28x).

Across all 34 command-line tool workloads, Pith LLVM is faster than Blood's
tools on 16 of 34 and 1.41x faster on average (21 of 50 and 1.23x faster when
combined with `compare.sh`). `pawk` beats `bawk2` on every row, `pjq` is 6.7 to
14.1 times faster than `bjq` on totals, `pdu` is 2.2 to 2.9 times faster than
`bdu` in `/usr/include`, and `pgrep` matches or beats `bgrep` on the 100 MB log.
Blood's `bgrep` and `bfd` remain ahead on `/usr/include` directory walks, and
`bjq` stays 4% to 16% ahead of `pjq` when printing records. Blood has no ports
in the server suites, so those tables have Pith, Go and Rust only.

Blood's builds need a CPU with AVX2 by default, and Pith's run on any x86-64 CPU.
That accounts for little of the gap. On 2026-12-27, when the LLVM build took 1.37
times as long as Blood on average, it took 1.39 times with both languages built for
any x86-64 CPU, 1.36 times for those with AVX2, and 1.39 times for the benchmark
machine's own.

## Release builds

`pith build --release` compiles with LLVM:

    pith build --release app.pith

`pith run`, `pith test` and `pith package build` take the option too. Over 69
rows of the suite on 2026-12-31, a release build takes 19% less time than a
default one on average (0.81x). It is more than 3% faster on 57 of them and more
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
