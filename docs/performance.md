# Performance

This page summarizes where Pith stands against Go and Rust and how the
numbers are measured. The full tables are in
[bench/README.md](../bench/README.md). The dated notes from earlier tuning
work, including the profiles behind each change, are in
[history/performance-log.md](history/performance-log.md).

The numbers below hold for their date and machine. Rerun them with the
helpers in `bench/` before relying on them on different hardware.

## Where Pith stands

The current numbers come from the 2026-12-14 full suite run on `main`
(`cac66198`) in [bench/README.md](../bench/README.md). Each benchmark runs
against Go 1.27.4 and Rust 1.100.1 ports on a Ryzen 9 9950X pinned to one
CCD, with 5 interleaved trials, and all 62 rows print matching output. Of
the 61 scored rows, Pith is as fast as Go or faster on 39 and as fast as
Rust or faster on 23. Some rows, as median wall time:

| Workload | Pith | Go | Rust |
|---|---:|---:|---:|
| JSON decode, 20M small objects | 580 ms | 3398 ms | 1142 ms |
| JSON walk (`list_walk`), 32 x 5k | 52.2 ms | 48.8 ms | 31.0 ms |
| JSON encode, writer / DOM | 119 / 125 ms | 152 / 180 ms | 57.7 / 59.4 ms |
| Regex matching, logs / search | 95.3 / 53.2 ms | 202 / 218 ms | 26.8 / 14.6 ms |
| Gzip codec, encode / decode | 28.4 / 24.8 ms | 27.3 / 34.1 ms | 40.8 / 13.0 ms |
| TLS 1.3 loopback, 200 handshakes / 256 MiB | 51.4 / 55.6 ms | 79.9 / 63.9 ms | 37.1 / 51.0 ms |
| HTTP head parsing, 1M requests | 318 ms | 489 ms | 121 ms |
| Sort 100k ints, 30 rounds | 101 ms | 506 ms | 60.6 ms |
| Sort 100k strings, 30 rounds | 201 ms | 649 ms | 320 ms |
| Event ledger, 200k events | 61.3 ms | 98.2 ms | 52.1 ms |
| Levenshtein DP, 80 words (6,320 pairs) | 1347 ms | 1282 ms | 1126 ms |
| Search index (BM25), single / 16-worker parallel | 549 / 401 ms | 334 / 232 ms | 303 / 204 ms |
| Channel fan-out, 1M messages | 39.5 ms | 49.1 ms | 488 ms |
| Map updates, 100M int / 50M string / 50M bytes | 290 / 355 / 386 ms | 677 / 535 / 1250 ms | 706 / 468 / 482 ms |
| Task ping-pong, 2M rounds | 273 ms | 314 ms | 516 ms |
| Closure error handling, 2M calls | 196 ms | 183 ms | 166 ms |
| Green fan-out, 2M tasks from main | 390 ms | 245 ms | 396 ms |
| sha512, 256 MB (hash only) | 246 ms | 190 ms | 220 ms |
| HTTP server at 32 / 256 connections (2026-12-14 sweep) | 1.37M / 2.17M req/s (p99 47 / 199 us) | 768k / 1.04M (net/http), 1.39M / 2.16M (minimal) | 1.05M / 1.80M (hyper, p99 79 / 263 us) |
| API gateway, plain forwarding at 64 / 256 / 1024 conns | 680k / 701k / 647k req/s (p99 173 us at 64) | 285k / 402k / 358k (net/http) | 575k / 800k / 958k (hyper, p99 386 us at 64) |
| RESP2 sharded LRU KV cache (`1:128` / `16:32` / `16:128`) | 2.20M / 14.97M / 24.41M ops/s | 1.99M / 15.99M / 29.55M ops/s | 1.57M / 15.16M / 21.34M ops/s (`tokio`) |


Pith is slower than Go on protobuf decoding, recursive enum trees, large
maps of heap values, the search index and spawning many tasks from the
main thread. It is slower than Rust on most single-threaded compute and on
API gateway throughput at 256 connections and above. The Go and Rust
versions were written for this project; faster ports are welcome.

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
