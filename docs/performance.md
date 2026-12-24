# Performance

This page summarizes where Pith stands against Go and Rust and how the
numbers are measured. The full tables are in
[bench/README.md](../bench/README.md). The dated notes from earlier tuning
work, including the profiles behind each change, are in
[history/performance-log.md](history/performance-log.md).

The numbers below hold for their date and machine. Rerun them with the
helpers in `bench/` before relying on them on different hardware.

## Where Pith stands

The current numbers come from the 2026-12-24 full suite run on
`perf/runtime-speed` (`5cba9658`) in [bench/README.md](../bench/README.md).
Each benchmark runs against Go 1.27.5 and Rust 1.100.1 ports on a Ryzen 9
9950X pinned to one CCD, with 5 interleaved trials, and all 62 rows print
matching output. Of the 61 scored rows, Pith is faster than Go on 44 (geomean
`0.55x`) and faster than Rust on 27 (geomean `0.81x`). Some rows, as median
wall time:

| Workload | Pith | Go | Rust |
|---|---:|---:|---:|
| JSON decode, 20M small objects | 606 ms | 3832 ms | 1129 ms |
| JSON walk (`list_walk`), 32 x 5k | 42.4 ms | 53.0 ms | 30.8 ms |
| JSON encode, writer / DOM | 52.5 / 79.8 ms | 144 / 179 ms | 58.3 / 59.7 ms |
| Regex matching, logs / search | 52.2 / 19.0 ms | 200 / 217 ms | 26.6 / 14.6 ms |
| Gzip codec, encode / decode | 24.7 / 21.4 ms | 27.9 / 32.4 ms | 41.0 / 13.0 ms |
| TLS 1.3 loopback, 200 handshakes / 256 MiB | 49.2 / 54.6 ms | 95.7 / 64.1 ms | 37.0 / 50.6 ms |
| HTTP head parsing, 1M requests | 220 ms | 497 ms | 126 ms |
| Sort 100k ints, 30 rounds | 86.0 ms | 513 ms | 61.9 ms |
| Sort 100k strings, 30 rounds | 183 ms | 656 ms | 321 ms |
| Event ledger, 200k events | 61.1 ms | 97.8 ms | 52.8 ms |
| Tight loop, 2B iterations | 306 ms | 354 ms | 354 ms |
| Levenshtein DP, 80 words (6,320 pairs) | 1242 ms | 1281 ms | 1125 ms |
| Search index (BM25), single / 16-worker parallel | 357 / 260 ms | 359 / 248 ms | 303 / 205 ms |
| Channel fan-out, 1M messages | 39.5 ms | 48.9 ms | 480 ms |
| Map updates, 100M int / 50M string / 50M bytes | 284 / 333 / 343 ms | 690 / 519 / 1246 ms | 705 / 467 / 481 ms |
| Task ping-pong, 2M rounds | 270 ms | 316 ms | 516 ms |
| Closure calls / error handling | 29.7 / 194 ms | 60.1 / 183 ms | 43.0 / 162 ms |
| Green fan-out, 2M tasks from main | 425 ms | 244 ms | 394 ms |
| sha512, 256 MB (hash only) | 247 ms | 189 ms | 221 ms |
| HTTP server at 32 / 256 connections (2026-12-24 sweep) | 1.39M / 2.18M req/s (p99 45 / 181 us) | 771k / 1.04M (net/http), 1.37M / 2.18M (minimal) | 1.06M / 1.82M (hyper, p99 53 / 259 us) |
| gRPC unary calls, 16 B at conc 1 / 8 | 43.3k / 127.4k calls/s | 40.2k / 118.6k (`grpc-go`) | 33.2k / 99.8k (`tonic`) |
| API gateway, plain forwarding at 64 / 256 / 1024 conns | 687k / 715k / 660k req/s (p99 172 us at 64) | 289k / 399k / 349k (net/http) | 578k / 790k / 955k (hyper, p99 240 us at 64) |
| RESP2 sharded LRU KV cache (`1:128` / `16:32` / `16:128`) | 2.17M / 14.69M / 21.52M ops/s | 1.95M / 15.56M / 28.76M ops/s | 1.57M / 14.92M / 21.20M ops/s (`tokio`) |

Pith is slower than Go on protobuf decoding, recursive enum trees, large maps
of heap values, spawning many tasks from the main thread, and high-contention
pipelined KV traffic (`16:128`). It is slower than Rust on most
single-threaded compute and on API gateway throughput at 256 connections and
above. The Go and Rust versions were written for this project; faster ports
are welcome.

## Against Blood (v0.0.22)

[bench/README.md](../bench/README.md#against-blood-v0022) also compares Pith
against Blood `v0.0.22` (`BLOOD_CPU=x86-64-v3 --release` and `--lto=thin`) on
strict 1:1 ports with verified output parity across three areas: five CLBG
compute kernels, ten shared runtime and stdlib rows, and five standalone CLI
tools (`pgrep`, `pjq`, `pawk`, `pfd`, `pdu` against `bgrep`, `bjq`, `bawk2`,
`bfd`, `bdu`).

On the core compute and runtime rows, Pith beats Blood on `tight_loop`
(`307` vs `385 ms`) and `map_update/string` at 100k keys (`62.3` vs
`67.7 ms`), sits within 8-14% on `fannkuch-redux`, `mandelbrot`,
`json_encode/writer`, and `ast_eval`, and compiles each small program from
scratch in `0.03-0.07 s` (Cranelift) vs `0.11-0.13 s` warm (`0.12-0.30 s`
cold) for Blood (LLVM). Blood leads where LLVM auto-vectorizes floating-point
or DP loops (`nbody`, `spectral-norm`, `levenshtein`), on `binary-trees`
(non-atomic 24-byte slab nodes vs Pith's atomic-refcounted structs), and on
`map_churn` (inline struct values in map slots). On CLI tools, `pgrep` leads
on `std/` literal search and beats `ripgrep` on 102 MB case-insensitive
search while trailing `bgrep`'s `mmap`-backed single-file scans; `pjq` and
`pawk` beat `jq` and `gawk` by 5-21x and overtake `bjq` and `bawk2` on
streaming aggregations and `-w 8` parallel scans. Because Blood's HTTP, gRPC,
database, and protocol libraries live as separate monorepo packages rather
than built-in `std` modules and have no ports in our server suites, the server
and protocol tables remain Pith vs Go vs Rust.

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
