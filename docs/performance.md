# Performance

This page summarizes where Pith stands against Go and Rust and how the
numbers are measured. The full tables are in
[bench/README.md](../bench/README.md). The dated notes from earlier tuning
work, including the profiles behind each change, are in
[history/performance-log.md](history/performance-log.md).

The numbers below hold for their date and machine. Rerun them with the
helpers in `bench/` before relying on them on different hardware.

## Where Pith stands

The current numbers come from the full suite run of 2026-12-30, at `f105715d`,
in [bench/README.md](../bench/README.md). Each benchmark runs next to its Go
1.27.5 and Rust 1.100.1 ports on a Ryzen 9 9950X, pinned to half of its cores,
for 5 rounds in turns, and every program prints the same output.

Pith has two backends. Cranelift is the default, and LLVM is the one for
[release builds](#release-builds): it compiles more slowly and makes faster
programs. The default build is faster than Go on 51 of 64 rows and faster than Rust
on 37 of 65 (geometric means of 0.47x and 0.70x the time). With LLVM it is 54 of 63
and 40 of 64 (0.39x and 0.59x).

These are median wall times for some of the rows. The HTTP, gRPC, gateway and KV
cache rows are from 2026-12-27, at `81b37144`.

| Workload | Pith | Pith with LLVM | Go | Rust |
|---|---:|---:|---:|---:|
| JSON decode, 20M small objects | 439 ms | 357 ms | 3997 ms | 1099 ms |
| JSON walk (`list_walk`), 32 x 5k | 32.4 ms | 23.5 ms | 51.8 ms | 29.8 ms |
| JSON encode, writer / DOM | 41.5 / 58.2 ms | 23.9 / 50.1 ms | 142 / 180 ms | 56.5 / 58.4 ms |
| Regex matching, logs / search | 47.8 / 13.8 ms | 35.2 / 10.7 ms | 199 / 216 ms | 25.9 / 13.7 ms |
| Gzip, encode / decode | 21.0 / 20.9 ms | 13.2 / 17.2 ms | 27.1 / 34.1 ms | 40.5 / 12.3 ms |
| Protobuf, encode / decode | 60.9 / 103 ms | 45.4 / 79.6 ms | 56.7 / 64.2 ms | 34.0 / 82.0 ms |
| TLS 1.3 on loopback, 200 handshakes / 256 MiB | 49.1 / 60.5 ms | 44.9 / 62.5 ms | 96.9 / 76.6 ms | 37.4 / 62.1 ms |
| HTTP head parsing, 1M requests | 204 ms | 148 ms | 500 ms | 127 ms |
| Sort 100k, 30 rounds, ints / strings | 80.8 / 154 ms | 61.7 / 107 ms | 507 / 652 ms | 61.2 / 313 ms |
| Event ledger, 200k events | 57.4 ms | 50.7 ms | 96.8 ms | 52.0 ms |
| Std pipeline, 50k records | 49.6 ms | 42.6 ms | 85.0 ms | 56.2 ms |
| Levenshtein, 6,320 pairs | 1236 ms | 1132 ms | 1277 ms | 1123 ms |
| Search index (BM25), single / 16 workers | 348 / 257 ms | 296 / 203 ms | 357 / 246 ms | 301 / 203 ms |
| Map updates, 100M int / 50M string | 322 / 280 ms | 253 / 236 ms | 690 / 512 ms | 703 / 464 ms |
| Map churn, int / string keys | 163 / 105 ms | 124 / 81.3 ms | 204 / 136 ms | 194 / 188 ms |
| Expression tree (`ast_eval`) | 117 ms | 110 ms | 89.0 ms | 127 ms |
| Closure calls / error handling | 29.2 / 180 ms | 29.5 / 162 ms | 58.9 / 181 ms | 42.2 / 156 ms |
| Channel fan-out, 1M messages | 21.9 ms | 19.8 ms | 48.0 ms | 466 ms |
| Task ping-pong, 2M rounds | 290 ms | 245 ms | 313 ms | 512 ms |
| 2M tasks from main | 403 ms | 396 ms | 243 ms | 396 ms |
| SHA-512, 256 MB (hash only) | 248 ms | 245 ms | 189 ms | 216 ms |
| HTTP server at 32 / 256 connections | 1.35M / 2.00M req/s, p99 48 / 230 us | 1.26M / 2.06M req/s, p99 47 / 200 us | 750k / 977k req/s, p99 309 / 2010 us | 1.08M / 1.74M req/s, p99 107 / 282 us |
| gRPC unary calls, 16 B, 8 at once | 119.8k/s | 122.0k/s | 115.2k/s (grpc-go) | 92.9k/s (tonic) |
| API gateway, forwarding, 64 / 256 / 1024 connections | 635k / 681k / 631k req/s | 632k / 718k / 669k req/s | 266k / 384k / 340k req/s | 566k / 748k / 877k req/s (hyper) |
| KV cache, `1:128` / `16:32` / `16:128` | 2.06M / 12.10M / 20.96M ops/s | 2.07M / 14.56M / 21.56M ops/s | 2.07M / 14.91M / 27.13M ops/s | 1.47M / 14.72M / 20.27M ops/s |

Pith is slower than Go on protobuf decoding, recursive enum trees, reference
cycles, spawning many tasks from the main thread, and KV traffic in batches.
The default build is slower than Rust on about half of the compute rows, and both
builds are behind `hyper` in the gateway from 256 connections on. The Go and
Rust versions were written for this project; faster ports are welcome.

## Against Blood

[bench/README.md](../bench/README.md#against-blood) also compares Pith with
[Blood](https://blood-lang.org) 0.0.25, a language that compiles through LLVM,
on 17 rows and five command-line tools.

Without `tight_loop`, which LLVM replaces with a formula, Pith's LLVM build takes
1.17 times as long as Blood on average, and the default build 1.43 times. The LLVM
build is faster than Blood on `map_update` with 100,000 string keys,
`json_encode/writer` and `ast_eval`, and within 12% of it on 7 more of the 16 rows.
The largest gaps in that `f105715d` sweep were `map_churn` (2.17x with `Int` keys
and 1.64x with strings), `nbody` (1.78x) and `binary_trees` (1.65x). Inline struct
values in maps landed after `f105715d`, bringing `map_churn` with LLVM to about
0.88x Blood on string keys and 1.06x on integer keys (see
[history/performance-log.md](history/performance-log.md#2026-12-30-inline-struct-values-in-maps));
the full tables stay at `f105715d` until the next quiet-host sweep. The page linked
above has the causes for the remaining gaps. Written with
[fixed-size arrays](arrays.md), as Blood's port is, `nbody` takes as long as Blood
with the LLVM build.

With the tools, `pawk` is ahead of Blood's `bawk2` on every row, and `pjq` is 4.3 to
6.5 times as fast as `bjq` on totals with one worker. Blood's `bgrep` is ahead on
every row, `bfd` and `bdu` are ahead in `/usr/include`, and `bjq` is ahead when it
prints records. Blood has no ports in the server suites, so those tables have
Pith, Go and Rust only.

Blood's builds need a CPU with AVX2 by default, and Pith's run on any x86-64 CPU.
That accounts for little of the gap. On 2026-12-27, when the LLVM build took 1.37
times as long as Blood on average, it took 1.39 times with both languages built for
any x86-64 CPU, 1.36 times for those with AVX2, and 1.39 times for the benchmark
machine's own.

## Release builds

`pith build --release` compiles with LLVM:

    pith build --release app.pith

`pith run`, `pith test` and `pith package build` take the option too. Over 68
rows of the suite on 2026-12-30, a release build takes 16% less time than a default
one on average. It is more than 3% faster on 55 of them and more than 3% slower on 6.
It also takes longer to compile, so the default build is the better one while you
work on a program.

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
