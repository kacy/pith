# Performance

This page summarizes where Pith stands against Go and Rust and how the
numbers are measured. The full tables are in
[bench/README.md](../bench/README.md). The dated notes from earlier tuning
work, including the profiles behind each change, are in
[history/performance-log.md](history/performance-log.md).

The numbers below hold for their date and machine. Rerun them with the
helpers in `bench/` before relying on them on different hardware.

## Where Pith stands

The current numbers come from the full suite run of 2026-12-31, at `ea093d51`,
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
| Go 1.27.5 | 54 of 63 faster (2.61x faster) | 51 of 64 faster (2.12x faster) | 71 of 95 faster (1.94x faster) | 69 of 96 faster (1.65x faster) |
| Rust 1.100.1 | 42 of 64 faster (1.74x faster) | 36 of 65 faster (1.43x faster) | 77 of 113 faster (1.59x faster) | 67 of 114 faster (1.38x faster) |
| Blood 0.0.25 | 4 of 16 faster (1.10x slower) | 1 of 16 faster (1.41x slower) | 21 of 50 faster (1.23x faster) | 17 of 50 faster (1.05x faster) |
| C (GCC / GNU tools) | 14 of 20 faster (1.80x faster) | 12 of 21 faster (1.45x faster) | 45 of 60 faster (2.65x faster) | 43 of 61 faster (2.23x faster) |
| C++ (GCC) | 13 of 17 faster (1.89x faster) | 11 of 17 faster (1.59x faster) | 13 of 17 faster (1.89x faster) | 11 of 17 faster (1.59x faster) |

These are median wall times (or throughput) from the same 2026-12-31 sweep:

| Workload | Pith | Pith with LLVM | Go | Rust |
|---|---:|---:|---:|---:|
| JSON decode, 20M small objects | 457 ms | 385 ms | 3875 ms | 1111 ms |
| JSON walk (`list_walk`), 32 x 5k | 33.4 ms | 22.4 ms | 53.1 ms | 31.0 ms |
| JSON encode, writer / DOM | 55.5 / 58.9 ms | 23.8 / 47.3 ms | 144 / 180 ms | 58.1 / 59.8 ms |
| Regex matching, logs / search | 46.4 / 14.7 ms | 34.1 / 11.4 ms | 203 / 219 ms | 26.5 / 14.5 ms |
| Gzip, encode / decode | 22.0 / 21.2 ms | 13.5 / 16.3 ms | 27.2 / 34.3 ms | 41.6 / 13.0 ms |
| Protobuf, encode / decode | 60.9 / 94.8 ms | 43.9 / 79.0 ms | 57.7 / 64.8 ms | 35.7 / 85.1 ms |
| TLS 1.3 on loopback, 200 handshakes / 256 MiB | 48.4 / 53.0 ms | 44.8 / 53.0 ms | 95.8 / 64.4 ms | 36.9 / 50.6 ms |
| HTTP head parsing, 1M requests | 231 ms | 146 ms | 505 ms | 127 ms |
| Sort 100k, 30 rounds, ints / strings | 84.6 / 154 ms | 64.1 / 108 ms | 514 / 658 ms | 62.1 / 322 ms |
| Event ledger, 200k events | 58.5 ms | 50.4 ms | 98.6 ms | 52.9 ms |
| Std pipeline, 50k records | 51.5 ms | 41.0 ms | 88.0 ms | 57.8 ms |
| Levenshtein, 6,320 pairs | 1243 ms | 1136 ms | 1283 ms | 1126 ms |
| Search index (BM25), single / 16 workers | 351 / 258 ms | 297 / 204 ms | 362 / 249 ms | 307 / 205 ms |
| Map updates, 100M int / 50M string | 322 / 290 ms | 260 / 240 ms | 678 / 511 ms | 722 / 467 ms |
| Map churn, int / string keys | 120 / 76.4 ms | 79.8 / 47.5 ms | 208 / 137 ms | 197 / 193 ms |
| Expression tree (`ast_eval`) | 120 ms | 113 ms | 89.4 ms | 129 ms |
| Closure calls / error handling | 29.7 / 161 ms | 29.6 / 138 ms | 60.0 / 184 ms | 42.6 / 157 ms |
| Channel fan-out, 1M messages | 22.8 ms | 20.3 ms | 49.1 ms | 492 ms |
| Task ping-pong, 2M rounds | 297 ms | 247 ms | 317 ms | 521 ms |
| 2M tasks from main | 410 ms | 398 ms | 245 ms | 398 ms |
| SHA-512, 256 MB (hash only) | 247 ms | 250 ms | 192 ms | 219 ms |
| HTTP server at 32 / 256 connections | 1.27M / 1.99M req/s, p99 48 / 192 us | 1.19M / 2.13M req/s, p99 47 / 188 us | 747k / 978k req/s, p99 302 / 1970 us | 1.10M / 1.74M req/s, p99 81 / 274 us |
| gRPC unary calls, 16 B, 8 at once | 120.5k/s | 124.2k/s | 116.0k/s (grpc-go) | 94.0k/s (tonic) |
| API gateway, forwarding, 64 / 256 / 1024 connections | 664k / 674k / 638k req/s | 707k / 736k / 695k req/s | 268k / 385k / 338k req/s | 570k / 750k / 870k req/s (hyper) |
| KV cache, `1:128` / `16:32` / `16:128` | 2.08M / 13.55M / 21.12M ops/s | 2.08M / 12.63M / 23.24M ops/s | 2.09M / 15.39M / 27.57M ops/s | 1.51M / 15.05M / 20.64M ops/s |

Pith is slower than Go on protobuf decoding, recursive enum trees, reference
cycles, pure zstd, spawning many tasks from the main thread, and KV traffic in
batches. The default build is slower than Rust on nearly half of the compute
rows, and both builds trail `hyper` on plain gateway throughput at 1024
connections (with lower p99 and 38% less memory). The Go and Rust versions were
written for this project; faster ports are welcome.

## Against Blood

[bench/README.md](../bench/README.md#against-blood) also compares Pith with
[Blood](https://blood-lang.org) 0.0.25, a language that compiles through LLVM,
on 17 rows and five command-line tools.

Without `tight_loop`, which LLVM replaces with a formula, Pith's LLVM build
takes 1.10 times as long as Blood across the 16 standard rows (geometric mean),
and the default build 1.41 times. Written with [fixed-size arrays](arrays.md),
as Blood's port is, `nbody_array` matches Blood under LLVM (114.4 vs 113.2 ms)
and brings the 16-row geometric mean to 1.06 times Blood. The LLVM build is
faster than Blood on `map_update/string_100k`, `json_encode/writer`,
`map_churn/string_struct` (0.93x after inline struct values in maps landed in
`#1695`) and `ast_eval`, and within 1% of it on `mandelbrot`,
`map_update/string_1k`, `map_update/string` and `spectral_norm`. The remaining
gaps are `nbody` with dynamic lists (1.78x), `binary_trees` (1.65x),
`map_churn/int_struct` (1.39x) and `levenshtein` (1.28x).

Across all 34 command-line tool workloads, Pith LLVM is faster than Blood's
tools on 17 of 34 and 1.42x faster on average (21 of 50 and 1.23x faster when
combined with `compare.sh`). `pawk` beats `bawk2` on every row, `pjq` is 6.7 to
13.8 times faster than `bjq` on totals, `pdu` is 2.2 to 2.4 times faster than
`bdu` in `/usr/include`, and `pgrep` matches or beats `bgrep` on five of six
100 MB log rows. Blood's `bgrep` and `bfd` remain ahead on `/usr/include`
directory walks, and `bjq` stays 1% to 10% ahead of `pjq` when printing
records. Blood has no ports in the server suites, so those tables have Pith, Go
and Rust only.

Blood's builds need a CPU with AVX2 by default, and Pith's run on any x86-64 CPU.
That accounts for little of the gap. On 2026-12-27, when the LLVM build took 1.37
times as long as Blood on average, it took 1.39 times with both languages built for
any x86-64 CPU, 1.36 times for those with AVX2, and 1.39 times for the benchmark
machine's own.

## Release builds

`pith build --release` compiles with LLVM:

    pith build --release app.pith

`pith run`, `pith test` and `pith package build` take the option too. Over 69
rows of the suite on 2026-12-31, a release build takes 18% less time than a
default one on average (0.82x). It is more than 3% faster on 53 of them and more
than 3% slower on 4. It also takes longer to compile, so the default build is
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

### Reusing parts of an earlier build

A release build compiles a program in several parts. It can keep the compiled parts and
use them again in the next build if they are the same. This is off by default. To turn it
on, set `PITH_OBJECT_CACHE`:

| Setting | Effect |
|---|---|
| `PITH_OBJECT_CACHE=on` | Keep the parts in `$XDG_CACHE_HOME/pith/objects`, or in `~/.cache/pith/objects` |
| `PITH_OBJECT_CACHE=<absolute path>` | Keep them in this directory, which has to be new, empty or an earlier cache |
| `PITH_OBJECT_CACHE=off` | Keep nothing. This is the same as no setting |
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
