# Pith benchmarks

Pith against Go and Rust (and sometimes C, C++, Zig and Blood) on the same
machine. The other versions were written for this project, so they may not be
the fastest possible ones; faster ports are welcome. Older
dated sweeps are in [history.md](history.md).

## Reading these numbers

The cross-language runners interleave: one round runs every language once,
and a round repeats for the trial count. They used to measure each language
to completion in turn, which on a small shared box hands whoever goes first
a systematic advantage, because ambient load drifts over the length of a run
and pools on whoever goes last. The effect was roughly 2x. In one pair of
runs, the same Go binary read 474 ms and then 1005 ms purely from its
position in the order.

Two habits follow from this:

- **Discard the first run after a build.** It competes with whatever the
  build left behind, and it is reliably the worst one.
- **Read the non-Pith columns first.** They are fixed programs. When they
  reproduce their published figures, the run is trustworthy. When they do
  not, nothing in that run is, and you should rerun it instead of believing
  the Pith column.

Absolute times are only comparable within a run. Memory columns are far more
stable than time columns and carry most of the signal here.

## The full suite (2026-12-30)

This sweep runs Pith with both of its backends against Go, Rust, C, C++ and
Blood. Cranelift is the default backend, and LLVM is the one that
`pith build --release` uses. The sweep from 2026-12-27 is in
[history.md](history.md#the-full-suite-2026-12-27).

The HTTP, zstd and gRPC tables, the compile times and the table of CPU targets
are older. Each of them has its own date and commit.

### Setup

- The machine is a Ryzen 9 9950X. Each program is pinned to one half of it
  (CPUs 0-7 and 16-23) and gets 16 workers.
- Versions: Pith at `f105715d` with Cranelift 0.130 and LLVM 23.1.5, Go 1.27.5,
  Rust 1.100.1, GCC 16.2.1 and Blood 0.0.25.
- `pith build` runs with its defaults, so the programs work on any x86-64 CPU.
  Blood builds with `--release` for `x86-64-v3`, Rust with `-O`, and C and C++
  with `-O2`.
- Each time is a median of 5 rounds in milliseconds, process start included. A
  round runs every program once, from a fresh copy of its file, because the
  place of a file in memory can change its speed.
- Every program has to print what Pith prints. In this sweep all of them did.

To run it again:

```
bench/compare.sh                                  # Pith, Go, Rust, C and C++
LLVM=1 BLOOD=<blood compiler> bench/compare.sh    # with the LLVM build and Blood
TRIALS=3 bench/compare.sh map_update json_decode  # some of the rows
```

The copies go to `TMPDIR` (`/tmp` by default), which should be in memory: on a
disk, a fresh copy can add up to 9 ms to a run.

The rows are listed in `bench/compare.list`. The Go and Rust ports use the
standard library, and a crate or module where it has nothing suitable
(serde_json, tokio, hyper, RustCrypto, crc32fast, ruzstd, klauspost/compress).

### At a glance

| area | benchmarks | Cranelift against Go | LLVM against Go | Cranelift against Rust | LLVM against Rust |
|---|---|---|---|---|---|
| JSON decoding | `json_decode_shapes` (6 shapes) | 2.84-9.10x faster | 3.67-11.21x faster | 1.36-3.32x faster | 1.80-4.22x faster |
| walking decoded JSON | `list_walk` | 1.60x faster | 2.20x faster | 1.09x slower | 1.27x faster |
| JSON encoding | `json_encode` | 3.09-4.63x faster | 3.59-5.94x faster | 1.87x faster to level | 1.17-2.36x faster |
| protobuf wire codec | `protobuf_codec` | 1.07-1.61x slower | 1.25x faster to 1.24x slower | 1.26-1.79x slower | 1.03x faster to 1.34x slower |
| regex matching | `regex_match` | 4.15-15.67x faster | 5.64-20.21x faster | level to 1.85x slower | 1.28x faster to 1.36x slower |
| gzip | `gzip_codec` | 1.29-1.63x faster | 1.98-2.05x faster | 1.93x faster to 1.70x slower | 3.07x faster to 1.40x slower |
| TLS 1.3 on loopback | `tls_bench` | 1.27-1.97x faster | 1.23-2.16x faster | 1.03x faster to 1.31x slower | level to 1.20x slower |
| HTTP head parsing | `http_head_read` | 2.46x faster | 3.38x faster | 1.60x slower | 1.17x slower |
| service logic | `event_ledger`, `catalog_workload`, `std_pipeline` | 1.32-1.71x faster | 1.27-2.00x faster | 1.13x faster to 1.39x slower | 1.32x faster to 1.44x slower |
| search index (BM25) | `search_index` | 1.03x faster to 1.04x slower | 1.20-1.21x faster | 1.15-1.27x slower | level |
| sorting | `generic_sort` | 4.24-6.27x faster | 6.11-8.22x faster | 2.03x faster to 1.32x slower | 2.93x faster to level |
| small hot maps | `map_update` | 1.70-3.72x faster | 2.13-5.08x faster | 1.45-2.18x faster | 1.97-2.78x faster |
| large maps of structs | `map_churn` | 1.26-1.30x faster | 1.65-1.67x faster | 1.19-1.80x faster | 1.56-2.31x faster |
| recursive enum tree | `ast_eval` | 1.32x slower | 1.23x slower | 1.08x faster | 1.15x faster |
| arithmetic loop | `tight_loop` | level | (LLVM replaces the loop) | level | (LLVM replaces the loop) |
| edit distance | `levenshtein` | 1.03x faster | 1.13x faster | 1.10x slower | level |
| substring search | `substring_search` | 3.18-11.88x faster | 2.92-11.81x faster | 2.09-7.83x faster | 1.92-7.78x faster |
| building strings | `string_build`, `string_buffer`, `csv_encode`, `path_clean_count` | 4.74x faster to 1.37x slower | 5.01x faster to 1.37x slower | level to 1.75x slower | level to 1.44x slower |
| closures | `closure_calls`, `closure_error` | 2.02x faster to level | 1.12-2.00x faster | 1.45x faster to 1.16x slower | 1.43x faster to 1.04x slower |
| reference cycles | `cyclic_graph`, `cyclic_graph_strong` | 1.64-5.81x slower | 1.26-5.79x slower | 1.42-2.44x slower | 1.09-2.43x slower |
| channels and parallel work | `chan_fanout`, `cpu_parallel_sync` | 1.16-2.19x faster | 1.05-2.42x faster | 1.11-21.28x faster | 23.54x faster to level |
| starting and switching tasks | `task_churn`, `task_pingpong`, `green_fanout`, `lock_sweep/spawn` | 3.17x faster to 1.66x slower | 2.40x faster to 1.63x slower | 3.91x faster to level | 4.90x faster to level |
| locks and metrics | `lock_sweep`, `metrics_contention` | 1.92-67.10x faster | 3.22-77.49x faster | 3.02-41.91x faster | 4.24-48.41x faster |
| reading small files | `lock_sweep/readfile` | 2.97x faster | 3.08x faster | 6.88x faster | 7.13x faster |

A range covers the benchmarks of its area. "Level" means within 2%.

### Compute and the standard library

| benchmark | args | Cranelift | LLVM | Go | Rust | Cranelift/Go | LLVM/Go | Cranelift/Rust | LLVM/Rust |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| event_ledger | `200000` | 57.4 | 50.7 | 96.8 | 52.0 | 0.59x | 0.52x | 1.10x | 0.98x |
| std_pipeline | `50000` | 49.6 | 42.6 | 85.0 | 56.2 | 0.58x | 0.50x | 0.88x | 0.76x |
| catalog_workload | `4000` | 2.5 | 2.6 | 3.3 | 1.8 | 0.76x | 0.79x | 1.39x | 1.44x |
| string_build | `2000000` | 28.3 | 28.1 | 40.9 | 22.6 | 0.69x | 0.69x | 1.25x | 1.24x |
| closure_error | `2000000` | 179.9 | 161.8 | 181.1 | 155.6 | 0.99x | 0.89x | 1.16x | 1.04x |
| tight_loop | `2000000000` | 352.1 | 9.5 | 351.7 | 352.4 | 1.00x | 0.03x | 1.00x | 0.03x |
| levenshtein | `80 350 650` | 1235.8 | 1132.1 | 1276.8 | 1123.1 | 0.97x | 0.89x | 1.10x | 1.01x |
| closure_calls | `50000000` | 29.2 | 29.5 | 58.9 | 42.2 | 0.50x | 0.50x | 0.69x | 0.70x |
| substring_search | `20000` | 18.4 | 18.5 | 218.5 | 144.0 | 0.08x | 0.08x | 0.13x | 0.13x |
| substring_search/absent | `500 long-absent` | 1.1 | 1.2 | 3.5 | 2.3 | 0.31x | 0.34x | 0.48x | 0.52x |
| string_buffer/build | `current build 100000 200 200` | 409.2 | 386.7 | 1938.9 | 268.2 | 0.21x | 0.20x | 1.53x | 1.44x |
| string_buffer/snapshot | `current snapshot 10000 200 200` | 280.0 | 279.9 | 203.7 | 281.7 | 1.37x | 1.37x | 0.99x | 0.99x |
| cyclic_graph | `10000000` | 203.8 | 155.9 | 124.1 | 143.6 | 1.64x | 1.26x | 1.42x | 1.09x |
| cyclic_graph_strong | `10000000` | 714.9 | 711.6 | 123.0 | 293.0 | 5.81x | 5.79x | 2.44x | 2.43x |
| csv_encode | `5000 400` | 208.3 | 173.3 | 298.1 | 129.6 | 0.70x | 0.58x | 1.61x | 1.34x |
| json_decode_shapes/small | `small 4 20000000` | 439.0 | 356.6 | 3996.8 | 1099.1 | 0.11x | 0.09x | 0.40x | 0.32x |
| json_decode_shapes/wide | `wide 32 3000000` | 455.9 | 359.1 | 3316.0 | 1514.2 | 0.14x | 0.11x | 0.30x | 0.24x |
| json_decode_shapes/nested | `nested 4 8000000` | 350.3 | 291.6 | 2360.3 | 801.6 | 0.15x | 0.12x | 0.44x | 0.36x |
| json_decode_shapes/list | `list 32 400000` | 310.1 | 284.9 | 2197.8 | 852.2 | 0.14x | 0.13x | 0.36x | 0.33x |
| json_decode_shapes/list_walk | `list_walk 32 5000` | 32.4 | 23.5 | 51.8 | 29.8 | 0.63x | 0.45x | 1.09x | 0.79x |
| json_decode_shapes/map | `map 32 300000` | 382.0 | 295.9 | 1085.6 | 586.9 | 0.35x | 0.27x | 0.65x | 0.50x |
| json_decode_shapes/float | `float 4 12000000` | 697.8 | 528.2 | 3601.5 | 949.7 | 0.19x | 0.15x | 0.73x | 0.56x |
| json_encode/writer | `writer 20000` | 41.5 | 23.9 | 141.9 | 56.5 | 0.29x | 0.17x | 0.73x | 0.42x |
| json_encode/dom | `dom 5000` | 58.2 | 50.1 | 179.8 | 58.4 | 0.32x | 0.28x | 1.00x | 0.86x |
| json_encode/value | `value 20000` | 30.6 | 26.2 | 141.6 | 57.3 | 0.22x | 0.19x | 0.53x | 0.46x |
| protobuf_codec/encode | `encode 500000` | 60.9 | 45.4 | 56.7 | 34.0 | 1.07x | 0.80x | 1.79x | 1.34x |
| protobuf_codec/decode | `decode 500000` | 103.2 | 79.6 | 64.2 | 82.0 | 1.61x | 1.24x | 1.26x | 0.97x |
| regex_match/logs | `logs 400` | 47.8 | 35.2 | 198.5 | 25.9 | 0.24x | 0.18x | 1.85x | 1.36x |
| regex_match/search | `search 800` | 13.8 | 10.7 | 216.2 | 13.7 | 0.06x | 0.05x | 1.01x | 0.78x |
| gzip_codec/encode | `encode 160` | 21.0 | 13.2 | 27.1 | 40.5 | 0.77x | 0.49x | 0.52x | 0.33x |
| gzip_codec/decode | `decode 600` | 20.9 | 17.2 | 34.1 | 12.3 | 0.61x | 0.50x | 1.70x | 1.40x |
| tls_bench/handshake | `handshake 200` | 49.1 | 44.9 | 96.9 | 37.4 | 0.51x | 0.46x | 1.31x | 1.20x |
| tls_bench/bulk | `bulk 256` | 60.5 | 62.5 | 76.6 | 62.1 | 0.79x | 0.82x | 0.97x | 1.01x |
| path_clean_count | `2000000` | 327.4 | 225.8 | 740.5 | 187.3 | 0.44x | 0.30x | 1.75x | 1.21x |
| map_update/string | `string 50000000 64` | 280.3 | 235.6 | 512.1 | 463.5 | 0.55x | 0.46x | 0.60x | 0.51x |
| map_update/string_1k | `string 5000000 1000` | 30.5 | 25.8 | 57.9 | 57.0 | 0.53x | 0.45x | 0.54x | 0.45x |
| map_update/string_100k | `string 5000000 100000` | 57.6 | 45.8 | 97.7 | 91.1 | 0.59x | 0.47x | 0.63x | 0.50x |
| map_update/bytes | `bytes 50000000 64` | 330.9 | 242.4 | 1230.2 | 478.6 | 0.27x | 0.20x | 0.69x | 0.51x |
| map_update/int | `int 100000000 64` | 322.2 | 252.9 | 690.2 | 703.1 | 0.47x | 0.37x | 0.46x | 0.36x |
| map_churn/int_struct | `int_struct 100000 20` | 162.5 | 124.0 | 204.4 | 193.6 | 0.80x | 0.61x | 0.84x | 0.64x |
| map_churn/string_struct | `string_struct 60000 16` | 104.5 | 81.3 | 135.9 | 187.7 | 0.77x | 0.60x | 0.56x | 0.43x |
| ast_eval | `12 800` | 117.1 | 109.9 | 89.0 | 126.7 | 1.32x | 1.23x | 0.92x | 0.87x |
| search_index/single | `single 40000 12000` | 347.8 | 296.4 | 356.7 | 301.2 | 0.98x | 0.83x | 1.15x | 0.98x |
| search_index/parallel | `parallel 25000 160000 16` | 256.8 | 202.9 | 245.8 | 202.5 | 1.04x | 0.83x | 1.27x | 1.00x |
| generic_sort/int | `current random int 100000 30` | 80.8 | 61.7 | 507.0 | 61.2 | 0.16x | 0.12x | 1.32x | 1.01x |
| generic_sort/string | `current random string 100000 30` | 153.7 | 106.7 | 652.4 | 312.7 | 0.24x | 0.16x | 0.49x | 0.34x |
| http_head_read | `1000000` | 203.5 | 148.0 | 499.8 | 126.8 | 0.41x | 0.30x | 1.60x | 1.17x |

The hash kernels hash 256 MB. This table leaves out the time to build the
input, which the `none` mode measures (82.4 ms for Cranelift, 79.5 for LLVM,
80.5 for Go and 78.7 for Rust). That makes the short crc32 row noisy.

| kernel | Cranelift | LLVM | Go | Rust | Cranelift/Go | LLVM/Go | Cranelift/Rust | LLVM/Rust |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| sha256 | 112.6 | 109.6 | 96.8 | 97.8 | 1.16x | 1.13x | 1.15x | 1.12x |
| sha512 | 248.2 | 245.4 | 189.1 | 216.2 | 1.31x | 1.30x | 1.15x | 1.14x |
| fnv1a | 234.7 | 188.8 | 189.6 | 189.5 | 1.24x | 1.00x | 1.24x | 1.00x |
| crc32 | 16.0 | 15.0 | 8.3 | 7.5 | 1.93x | 1.81x | 2.13x | 2.00x |

### Concurrency

| benchmark | args | Cranelift | LLVM | Go | Rust | Cranelift/Go | LLVM/Go | Cranelift/Rust | LLVM/Rust |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| chan_fanout | `1000000` | 21.9 | 19.8 | 48.0 | 466.0 | 0.46x | 0.41x | 0.05x | 0.04x |
| task_churn | `200000` | 599.8 | 479.0 | 671.0 | 2345.7 | 0.89x | 0.71x | 0.26x | 0.20x |
| task_pingpong | `2000000` | 290.3 | 245.2 | 313.2 | 511.9 | 0.93x | 0.78x | 0.57x | 0.48x |
| green_fanout | `2000000` | 402.9 | 396.4 | 243.4 | 395.6 | 1.66x | 1.63x | 1.02x | 1.00x |
| cpu_parallel_sync | `200 1000000` | 645.3 | 711.6 | 746.7 | 714.2 | 0.86x | 0.95x | 0.90x | 1.00x |
| lock_sweep/log | `log 16 100000000` | 20.2 | 10.6 | 38.7 | 3.6 | 0.52x | 0.27x | (a) | (a) |
| lock_sweep/spawn | `spawn 16 1600000` | 27.1 | 35.8 | 86.0 | 97.3 | 0.32x | 0.42x | 0.28x | 0.37x |
| lock_sweep/labels | `labels 16 1600000` | 21.2 | 17.5 | 56.8 | 82.2 | 0.37x | 0.31x | 0.26x | 0.21x |
| lock_sweep/breaker | `breaker 16 50000000` | 17.9 | 10.1 | 60.1 | 54.0 | 0.30x | 0.17x | 0.33x | 0.19x |
| lock_sweep/readfile | `readfile 16 200000` | 33.8 | 32.6 | 100.4 | 232.6 | 0.34x | 0.32x | 0.15x | 0.14x |
| metrics_contention/counter (b) | `3 4000000 16 counter` | 8.2 | 7.1 | 550.2 | 343.7 | 0.01x | 0.01x | 0.02x | 0.02x |
| metrics_contention/histogram (b) | `3 4000000 16 histogram` | 21.0 | 13.8 | 684.3 | 515.8 | 0.03x | 0.02x | 0.04x | 0.03x |
| metrics_contention/labels | `3 1000000 16 labels` | 41.0 | 32.9 | 106.0 | 139.5 | 0.39x | 0.31x | 0.29x | 0.24x |

(a) Rust's `tracing::debug!` checks the log level inline, and `std.log.debug`
and Go's `slog.Debug` make a call each time.

(b) `std.metrics` spreads each counter and histogram over 16 cache lines. The
small registries in the Go and Rust ports keep one cell for each series, which
all 16 workers write.

`lock_sweep/spawn` takes about 26 ms in some runs and about 36 ms in others, with
both of Pith's builds. The row does not show which build is faster.

### Against C and C++

| benchmark | Cranelift | LLVM | C | C++ | Cranelift/C | LLVM/C | Cranelift/C++ | LLVM/C++ |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| string_build | 28.3 | 28.1 | 50.1 | 22.4 | 0.56x | 0.56x | 1.26x | 1.25x |
| tight_loop | 352.1 | 9.5 | 350.7 | - | 1.00x | 0.03x | - | - |
| spectral_norm | 289.3 | 183.3 | 123.4 | - | 2.34x | 1.49x | - | - |
| fannkuch_redux | 164.0 | 150.5 | 141.5 | - | 1.16x | 1.06x | - | - |
| mandelbrot | 642.3 | 583.9 | 564.3 | - | 1.14x | 1.03x | - | - |
| binary_trees | 150.1 | 119.5 | 133.4 | - | 1.13x | 0.90x | - | - |
| levenshtein | 1235.8 | 1132.1 | 1943.1 | - | 0.64x | 0.58x | - | - |
| closure_calls | 29.2 | 29.5 | 38.7 | 39.1 | 0.75x | 0.76x | 0.75x | 0.75x |
| substring_search | 18.4 | 18.5 | 521.9 | 855.6 | 0.04x | 0.04x | 0.02x | 0.02x |
| substring_search/absent | 1.1 | 1.2 | 6.1 | 9.8 | 0.18x | 0.20x | 0.11x | 0.12x |
| hash_kernels/fnv1a | 317.1 | 268.3 | 269.1 | - | 1.18x | 1.00x | - | - |
| hash_kernels/crc32 | 98.4 | 94.5 | 156.9 | - | 0.63x | 0.60x | - | - |
| string_buffer/build | 409.2 | 386.7 | - | 510.7 | - | - | 0.80x | 0.76x |
| string_buffer/snapshot | 280.0 | 279.9 | - | 378.4 | - | - | 0.74x | 0.74x |
| cyclic_graph | 203.8 | 155.9 | 3.0 | 132.5 | (c) | (c) | 1.54x | 1.18x |
| csv_encode | 208.3 | 173.3 | 110.9 | 191.8 | 1.88x | 1.56x | 1.09x | 0.90x |
| path_clean_count | 327.4 | 225.8 | 207.8 | - | 1.58x | 1.09x | - | - |
| map_update/string | 280.3 | 235.6 | 479.7 | 370.4 | 0.58x | 0.49x | 0.76x | 0.64x |
| map_update/string_1k | 30.5 | 25.8 | 51.3 | 51.2 | 0.59x | 0.50x | 0.60x | 0.50x |
| map_update/string_100k | 57.6 | 45.8 | 99.3 | 96.2 | 0.58x | 0.46x | 0.60x | 0.48x |
| map_update/bytes | 330.9 | 242.4 | 478.0 | 407.3 | 0.69x | 0.51x | 0.81x | 0.60x |
| map_update/int | 322.2 | 252.9 | 231.0 | 246.6 | 1.39x | 1.09x | 1.31x | 1.03x |
| search_index/single | 347.8 | 296.4 | - | 299.2 | - | - | 1.16x | 0.99x |
| search_index/parallel | 256.8 | 202.9 | - | 199.2 | - | - | 1.29x | 1.02x |
| generic_sort/int | 80.8 | 61.7 | 264.2 | 162.9 | 0.31x | 0.23x | 0.50x | 0.38x |
| generic_sort/string | 153.7 | 106.7 | 446.4 | 305.8 | 0.34x | 0.24x | 0.50x | 0.35x |

A dash means that there is no port in that language. The hash rows include
building the input. `hash_kernels.c` computes CRC32 from tables, and
`generic_sort.c` uses `qsort`, which calls its comparison through a pointer.

(c) GCC removes the allocation from `cyclic_graph.c`, so the C++ port with
`shared_ptr` is the one to compare with.

### Against Blood

[Blood](https://blood-lang.org) is a young systems language that compiles
through LLVM. The rows are sorted from Pith's best to its worst, by the LLVM
build.

| benchmark | args | Cranelift | LLVM | Blood | Cranelift/Blood | LLVM/Blood |
|---|---|---:|---:|---:|---:|---:|
| tight_loop | `2000000000` | 352.1 | 9.5 | 381.4 | 0.92x | 0.02x |
| map_update/string_100k | `string 5000000 100000` | 57.6 | 45.8 | 62.5 | 0.92x | 0.73x |
| json_encode/writer | `writer 20000` | 41.5 | 23.9 | 27.5 | 1.51x | 0.87x |
| ast_eval | `12 800` | 117.1 | 109.9 | 114.2 | 1.03x | 0.96x |
| map_update/string_1k | `string 5000000 1000` | 30.5 | 25.8 | 26.0 | 1.17x | 0.99x |
| mandelbrot | `4000` | 642.3 | 583.9 | 585.1 | 1.10x | 1.00x |
| map_update/string | `string 50000000 64` | 280.3 | 235.6 | 234.9 | 1.19x | 1.00x |
| nbody_array (d) | `5000000` | 174.2 | 113.0 | 112.0 | 1.56x | 1.01x |
| search_index/parallel (e) | `parallel 25000 160000 16` | 256.8 | 202.9 | 198.9 | 1.29x | 1.02x |
| spectral_norm | `2500` | 289.3 | 183.3 | 179.1 | 1.62x | 1.02x |
| fannkuch_redux | `10` | 164.0 | 150.5 | 139.9 | 1.17x | 1.08x |
| map_update/int | `int 100000000 64` | 322.2 | 252.9 | 226.9 | 1.42x | 1.11x |
| search_index/single | `single 40000 12000` | 347.8 | 296.4 | 247.9 | 1.40x | 1.20x |
| levenshtein | `80 350 650` | 1235.8 | 1132.1 | 884.0 | 1.40x | 1.28x |
| map_churn/string_struct | `string_struct 60000 16` | 104.5 | 81.3 | 49.7 | 2.10x | 1.64x |
| binary_trees | `16` | 150.1 | 119.5 | 72.5 | 2.07x | 1.65x |
| nbody | `5000000` | 186.3 | 199.1 | 112.0 | 1.66x | 1.78x |
| map_churn/int_struct | `int_struct 100000 20` | 162.5 | 124.0 | 57.2 | 2.84x | 2.17x |

(d) `nbody_array` is the simulation of `nbody` in Pith with
[fixed-size arrays](../docs/arrays.md), which is how Blood's port stores the
bodies. Both rows show the time of that one port. The means below leave this row
out.

(e) Blood's five runs of this row took between 187 and 206 ms.

Over the 16 rows without `tight_loop` and `nbody_array`, the LLVM build takes 1.17
times as long as Blood (geometric mean), and the Cranelift build 1.43 times. On
these 16 rows:

- The LLVM build is faster than Blood on `map_update/string_100k`,
  `json_encode/writer` and `ast_eval`. It is within 3% of Blood on
  `map_update/string_1k`, `mandelbrot`, `map_update/string`,
  `search_index/parallel` and `spectral_norm`, and takes 8% longer on
  `fannkuch_redux` and 11% longer on `map_update/int`.
- The Cranelift build is faster than Blood on `map_update/string_100k`. It takes 3%
  longer on `ast_eval` and at least 1.10 times as long on the other 14 rows.
- `map_churn/int_struct` is Pith's worst row: 2.17 times Blood's time with LLVM
  and 2.84 times with Cranelift. `nbody` with lists, `binary_trees` and
  `map_churn/string_struct` take 1.6 to 1.8 times as long with LLVM.

These gaps have known causes:

- `map_churn`: in the `f105715d` sweep above, Blood kept the struct in the map's
  own table while Pith kept a pointer to a counted object. Inline struct values
  in maps landed after that sweep (compact 5-byte/slot Swiss index plus a
  contiguous `realloc`-grown entries array for eligible immutable structs; see
  [docs/history/performance-log.md](../docs/history/performance-log.md#2026-12-30-inline-struct-values-in-maps)).
  With LLVM, that cuts instructions by 37% on `int_struct` (317.8M vs Blood's
  325.1M, with 45% fewer LLd misses) and 26% on `string_struct` (347.6M vs
  Blood's 390.7M), putting `string_struct` ahead of Blood (~0.88x) and
  `int_struct` within ~6% (~1.06x) in interleaved runs. The table above stays at
  `f105715d` until the next quiet-host full sweep.
- `binary_trees`: a node in Blood's program is a box with one owner and two
  optional boxes in it. In Pith it is a counted object: a tag and two pointers
  after a 32-byte header.
- `nbody`: Blood's port keeps the bodies in a struct with one array of five
  elements for each coordinate, and its compiler asks LLVM to unroll a loop over a
  whole array of at most 64 elements. The Pith program uses lists, whose length is
  only known when it runs. With arrays, `nbody_array` takes as long as Blood's
  port with LLVM, because Pith asks LLVM to unroll a loop over an array of up to
  16 elements. Cranelift does not unroll these loops. The Rust port, which
  uses vectors, takes 112.7 ms.

Blood's default is `x86-64-v3`, which needs AVX2, and Pith's is any x86-64 CPU.
The choice makes little difference. These are geometric means of the same 16 rows,
from 7 rounds on 2026-12-27 (`469520e0`). They were not measured again, so only
compare them with each other:

| both languages built for | LLVM/Blood |
|---|---:|
| any x86-64 CPU | 1.39x |
| `x86-64-v3` | 1.36x |
| the benchmark machine's CPU | 1.39x |
| each language's default | 1.37x |

#### Command-line tools

`bench/tools_bench.py` times the programs in `tools/` against Blood's own
versions and the usual tools, in milliseconds. Each row checks that the outputs
match. `pjq` and `pawk` cover filters, projections and totals, and `jq`, `bjq`,
`gawk` and `bawk2` are whole languages.

| workload | Cranelift | LLVM | bgrep | rg | grep |
|---|---:|---:|---:|---:|---:|
| std/ literal -l | 1.47 | 1.44 | 0.97 | 4.25 | 2.24 |
| std/ literal -n | 1.49 | 1.47 | 1.15 | 3.22 | 3.60 |
| /usr/include literal -l | 25.64 | 25.08 | 17.51 | 26.21 | 169.53 |
| /usr/include literal -i -l | 27.81 | 27.37 | 17.37 | 28.47 | 190.43 |
| /usr/include regex -l | 27.04 | 28.91 | 19.08 | 26.34 | 328.35 |
| log literal -c (1 worker) | 7.42 | 7.37 | 7.14 | 7.51 | 23.21 |
| log literal -c | 11.21 | 11.44 | 3.66 | 9.30 | 23.82 |
| log literal lines | 11.18 | 10.96 | 3.97 | 9.74 | 23.67 |
| log literal -i -c | 11.11 | 11.35 | 3.90 | 11.97 | 25.56 |
| log regex -c, ERROR\|WARN | 11.43 | 11.21 | 5.12 | 21.13 | 19.97 |
| log regex -c, ERROR.*500 | 12.21 | 11.93 | 6.68 | 22.21 | 35.51 |

| workload | Cranelift | LLVM | bjq | jq |
|---|---:|---:|---:|---:|
| extract -r | 68.54 | 48.44 | 41.57 | 517.54 |
| project -c | 92.27 | 66.19 | 50.26 | 719.85 |
| count | 61.73 | 43.39 | 263.79 | 515.52 |
| sum | 66.89 | 46.68 | 303.79 | 554.67 |
| sum (8 workers) | 24.55 | 22.82 | 309.59 | 555.24 |
| array extract -r | 17.30 | 11.50 | 9.54 | 125.13 |

| workload | Cranelift | LLVM | bawk2 | gawk |
|---|---:|---:|---:|---:|
| filter, count | 17.43 | 11.17 | 23.20 | 67.97 |
| filter, sum | 19.85 | 13.12 | 25.56 | 77.70 |
| filter, sum (8 workers) | 11.03 | 10.01 | 26.01 | 78.21 |
| filter, print | 22.93 | 16.52 | 26.68 | 82.61 |
| filter, sum, gsub | 23.41 | 15.51 | 55.79 | 148.28 |
| filter, sum, gsub (8 workers) | 11.27 | 10.37 | 56.39 | 150.22 |

| workload | Cranelift | LLVM | bfd | fd | find |
|---|---:|---:|---:|---:|---:|
| std/ all files | 0.43 | 0.42 | 0.45 | 2.69 | 0.37 |
| /usr/include .h files | 4.44 | 4.22 | 2.56 | 8.14 | 17.58 |
| /usr/include name has socket | 3.11 | 2.92 | 2.32 | 7.46 | 15.90 |
| /usr/include depth 2 | 1.56 | 1.53 | 1.11 | 4.31 | 3.00 |
| /usr/include directories | 3.12 | 3.09 | 2.32 | 7.68 | 13.77 |
| /usr/include .h files (1 worker) | 14.82 | 14.05 | 9.71 | 24.33 | 17.56 |

| workload | Cranelift | LLVM | bdu | du |
|---|---:|---:|---:|---:|
| /usr/share/doc -sb | 1.83 | 1.81 | 1.57 | 5.56 |
| std/ -sb | 0.43 | 0.43 | 0.63 | 0.34 |
| /usr/include -sb | 6.10 | 5.97 | 4.90 | 38.17 |
| /usr/include -b -d 1 | 6.23 | 6.13 | 5.04 | 38.30 |
| /usr/include -sb (1 worker) | 38.70 | 38.85 | 37.68 | 40.06 |

- `pawk` is faster than Blood's `bawk2` on every row.
- `pjq` is faster than `bjq` on totals: on `count`, 4.3 times as fast with
  Cranelift and 6.1 times with LLVM. When it prints what it finds, the LLVM build
  takes 17 to 32% longer than `bjq`.
- `pdu` takes 22 to 24% longer than `bdu` in `/usr/include` with several workers
  and 3% longer with one. It was ahead there on 2026-12-27, when `bdu` took 17.6
  ms. The version of `bdu` is the same, and the cause of its lower time is not
  known.
- `pfd` takes 26 to 73% longer than `bfd` in `/usr/include`, and is slightly
  faster in `std/`.
- `pgrep` is behind `bgrep` on every row, by 3 to 4% on the row with one worker.
  It reads a file in pieces and does not map it into memory, because a mapped file
  that another program cuts short ends the process. On the 100 MB log it is
  slower with several workers (11 ms) than with one (7.4 ms).

### What is and is not like for like

- `tight_loop`: LLVM replaces the loop with a formula in Pith's build, so that
  row says nothing about how fast its loops run. The Rust port passes the sum
  through `black_box`, and GCC and Go keep the loop.
- Closures: Go's escape analysis keeps the closures in `closure_calls` and
  `closure_error` on the stack, and Rust closures are unboxed. Pith builds a
  closure in a stack slot when it is called by name or passed as a lambda
  literal to a call-only parameter (`closure_stack`), and its pre-lowering
  closure passes (`backend/ir`) inline small straight-line closure factories
  and combinators (such as `make_adder` and `apply_twice` in `closure_error`),
  promote provably non-escaping uncounted closures to `closure_stack`,
  devirtualize monomorphic `callc` sites across the CFG, and scalar-replace
  inlined stack closures. Closures that genuinely escape their caller, capture
  reference-counted values, or keep overlapping instances alive across loop
  iterations still allocate on the heap.
- Hashes and checksums: all three languages use SHA-NI for sha256 and pclmulqdq
  for crc32. In Pith, the padding, the tail and a portable block loop are Pith
  code, and only the loop over whole blocks is in the runtime (which Pith code
  cannot write itself for SHA-NI/pclmulqdq because Cranelift has neither
  instruction, and which #1511 also added for sha512). In Pith, fnv1a is
  portable code. Because fnv1a is a serial chain in every language, it is the
  closest pure-language comparison of the four.
- Cycles: Go has a tracing collector, so both cyclic graph files are the same
  Go program. In the strong variant, Pith and Rust leak every ring. Pith leaks
  about 245 bytes per ring and Rust about 125, which is most of the time
  difference (peak RSS 2.44 GB and 1.25 GB).
- JSON: Go uses encoding/json v1 and Rust uses serde_json with derive.
  `list_walk` does not do the same work in each language. Rust decodes each
  element from a parsed `Value`, and Go decodes each element from a
  `json.RawMessage`, so it scans every element twice. `json_encode/writer`
  compares Pith's streaming `ByteBuffer` field writers against `json.Marshal`
  and `serde_json::to_vec` on the same byte-identical JSON output; `dom` builds
  a fresh dynamic JSON tree per round in each language. `value` is
  `json.encode_value` on a struct that holds the batch, against the same calls as
  `writer` in Go and Rust.
- Protobuf: Pith uses `std.protobuf` wire reader/writer, Go uses
  `google.golang.org/protobuf/encoding/protowire`, and Rust uses `prost`
  derive; all three emit bit-for-bit identical proto3 wire bytes.
- Regex: all three use linear-time engines (`std.regex` precompiled DFA with
  literal prefilters, one-pass captures, and Pike VM fallback; Go `regexp` RE2;
  Rust `regex` DFA/prefilter hybrid) on identical patterns and inputs. Workload
  iteration counts were scaled from `30`/`40` to `400`/`800` after the DFA
  optimization so all three arms run long enough to measure cleanly.
- Gzip: each arm compresses the same 60.0 KB structured JSON log corpus at its
  default level (`8.8 KB` Pith, `6.7 KB` Go `compress/gzip`, `6.3 KB` Rust
  `flate2` pure-Rust `miniz_oxide`) and verifies round-trip identity; `decode`
  decompresses that stream repeatedly.
- TLS 1.3: all three perform full TLS 1.3 handshakes (session resumption and
  tickets disabled) using the same ECDSA P-256 certificate/CA fixture over
  loopback TCP (`std.net.tls`, Go `crypto/tls`, Rust `rustls` + `ring`).
- AST eval: Pith uses a recursive `enum`, Go uses idiomatic interface nodes
  with type switches, and Rust uses `enum` with `Box<Expr>`.
- path_clean_count: Go calls `path.Clean` and counts the segments of the
  result, which allocates. Rust runs the same single-pass count as Pith.
- map_update/bytes: Go map keys cannot be `[]byte`, so each store converts the
  key with `string(k)`, which allocates.
- map_churn: tests 60k-100k scattered keys beyond L1/L2 cache with heap-valued
  structs, misses, 50% deletes, tombstone re-inserts and full iteration.
- generic_sort: Go's `slices.SortStableFunc` is slow on int keys. Rust sorts
  references with `sort_by_key`.
- http_head_read: Go's `http.ReadRequest` does more per request than the Pith
  reader. It builds a canonical header map and parses the URL. The Rust arm
  uses httparse, which does less, so it is close to a lower bound.
- Tasks: Rust uses tokio for task workloads. `chan_fanout` and `task_churn`
  favor Pith over Rust because of tokio's channels and glibc malloc under 80M
  allocations. `cpu_parallel_sync` uses async-channel, because the shared ack
  channel has several receivers.
- Metrics and lock_sweep: neither standard library has a metrics registry, so
  each port carries a small one shaped like std.metrics: a map behind an
  RWMutex with compare-and-swap cells. The `labels` modes do one lookup per
  write and keep no per-task cache.
- Blood: the ports in `bench/blood` were written for this project. They use the
  library call that does the least work, such as `ensure` with `with_value_mut`
  to update a map with one lookup. `json_encode` has only the `writer` mode,
  and `map_update` only int and string keys. Blood's own nbody runs about 4%
  faster than the port here, from code layout alone.

### HTTP server

`bench/http_sweep.sh` compares seven servers: `std.net.http` built with each
backend, Go's `net/http`, a keep-alive loop written by hand in Go (`min go`),
`fasthttp`, `hyper`, and a loop written by hand on tokio (`rustmin`). wrk runs
on the other half of the machine. Each cell is the median of 3 rotated runs of
6 seconds. The numbers are from 2026-12-27, at `81b37144`. Requests per second:

| conns | Cranelift | LLVM | net/http | min go | fasthttp | hyper | rustmin |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 32 | 1.35M | 1.26M | 750k | 1.31M | 1.31M | 1.08M | 1.07M |
| 128 | 1.90M | 1.88M | 764k | 2.17M | 2.14M | 1.46M | 1.53M |
| 256 | 2.00M | 2.06M | 977k | 2.20M | 2.17M | 1.74M | 1.80M |
| 1024 | 1.98M | 2.02M | 1.14M | 2.23M | 2.15M | 2.19M | 2.25M |

p99 latency in microseconds:

| conns | Cranelift | LLVM | net/http | min go | fasthttp | hyper | rustmin |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 32 | 48 | 47 | 309 | 372 | 365 | 107 | 74 |
| 128 | 116 | 103 | 1430 | 485 | 468 | 164 | 155 |
| 256 | 230 | 200 | 2010 | 820 | 837 | 282 | 279 |
| 1024 | 691 | 744 | 4220 | 1530 | 2110 | 1040 | 1120 |

Pith serves 1.7 to 2.5 times the requests of `net/http`, and both builds have
the lowest p99 of all seven servers at every connection count. The two fastest
Go servers handle up to 14% more requests from 128 connections on, and the two
Rust servers up to 14% more at 1024.

### Catalog service (2026-12-04 sweep)

`bench/catalog_server_rust` is an axum counterpart to the Go catalog server,
checked endpoint by endpoint against it. The client makes one request per
connection, so connection setup dominates. Each cell is the median p50 over
three rounds of each pairing (six runs total for Go), with the servers on CCD 0
(16 workers) and the client on CCD 1:

| endpoint | go | pith | rust |
|---|---:|---:|---:|
| `GET /profile` | 79 us | 89 us | 82 us |
| `GET /search` hot | 75 us | 92 us | 81 us |
| `GET /search` wide | 82 us | 94 us | 85 us |
| `POST /batch-score` | 83 us | 93 us | 93 us |

The client measures its two servers in a fixed order. A Go-against-Go run read
1.0x on every endpoint, so the order does not account for the gap.

### zstd

Pith's own codec (`std.compress.zstd_pure`) against klauspost/compress and
ruzstd, on one core, in MB/s. Each cell is the median of 5 rotated runs from
2026-12-27, at `81b37144`.

| decode | Cranelift | LLVM | klauspost (Go) | ruzstd (Rust) | libzstd level 3 |
|---|---:|---:|---:|---:|---:|
| prose 292 KB | 408 | 459 | 1937 | 371 | 1800 |
| source 585 KB | 553 | 615 | 2460 | 488 | 2294 |
| json 500 KB | 1588 | 2146 | 5478 | 1246 | 5678 |

| encode | Cranelift | LLVM | klauspost (Go) | ruzstd (Rust) | libzstd level 3 |
|---|---:|---:|---:|---:|---:|
| prose 292 KB | 93 | 139 | 226 | 122 | 339 |
| source 585 KB | 129 | 193 | 332 | 138 | 452 |
| json 500 KB | 369 | 560 | 977 | 318 | 1637 |

Compare encoders together with the size of what they write. Pith's frames are
106 to 119% of the size of libzstd's, and ruzstd's are 131 to 148%, because it
only has its fastest level.

### gRPC

`bench/grpc/run.sh` makes unary calls to one grpc-go server. The server runs on
one half of the machine and the clients on the other, with 16 workers each.
Each cell is the median of 5 rotated runs from 2026-12-27, at `81b37144`, in calls
per second.

| payload | concurrency | Cranelift | LLVM | Go | Rust | p99 us: Cranelift | LLVM | Go | Rust |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 16 B | 1 | 37.8k | 38.2k | 36.2k | 30.2k | 36 | 36 | 56 | 47 |
| 1024 B | 1 | 38.7k | 39.4k | 35.6k | 27.5k | 39 | 38 | 66 | 52 |
| 16 B | 8 | 119.8k | 122.0k | 115.2k | 92.9k | 165 | 161 | 177 | 182 |
| 1024 B | 8 | 105.3k | 107.0k | 104.3k | 73.8k | 181 | 177 | 194 | 209 |

Pith makes 1 to 9% more calls than grpc-go and 25 to 43% more than tonic, with
a lower p99 on every row.

### Compile time and program size

Cold builds of a few programs, in a median of 5, from 2026-12-27 at `de0689d3`. The
LLVM column includes the time of the LLVM tools, which run in parallel.

| program | Cranelift | LLVM | Blood | size, Cranelift | size, LLVM |
|---|---:|---:|---:|---:|---:|
| hello | 0.02 s | 0.06 s | - | 440 KB | 439 KB |
| `spectral_norm` | 0.03 s | 0.10 s | 0.31 s | 680 KB | 677 KB |
| `map_update` | 0.03 s | 0.09 s | 0.33 s | 683 KB | 682 KB |
| `json_encode` | 0.11 s | 0.30 s | 0.38 s | 811 KB | 803 KB |
| `search_index` | 0.07 s | 0.39 s | 0.51 s | 853 KB | 836 KB |
| `tools/pgrep` | 0.23 s | 0.61 s | - | 1427 KB | 1316 KB |
| `bench/http_server` | 0.44 s | 0.77 s | - | 1632 KB | 1479 KB |
| `examples/gateway` | 2.66 s | 2.83 s | - | 7882 KB | 6125 KB |
| the compiler | 2.91 s | 4.15 s | - | 9606 KB | 8282 KB |

Every build compiled a source that Blood's build store had not seen. `pith`
rebuilds the whole program each time.

### Where Pith stands

The Cranelift build is faster than Go on 51 of 64 rows and faster than Rust on 37
of 65 (geometric means of 0.47x and 0.70x the time). The LLVM build is faster
than Go on 54 of 63 and faster than Rust on 40 of 64 (0.39x and 0.59x). The
counts leave out `hash_kernels/none` and `nbody_array`, and `tight_loop` for LLVM.
The other hash rows count with the time to build their input.

The LLVM build is more than 3% faster than the Cranelift build on 55 of 68 rows,
and takes 16% less time on average. Among the single-threaded rows, it gains most
on `json_encode/writer`, gzip encoding, `spectral_norm`, path cleaning and sorting
strings, at 1.4 to 1.7 times the speed. It is slower on `cpu_parallel_sync` (10%),
`substring_search/absent` (9%, on a 1 ms row), `nbody` (7%), `catalog_workload` (4%,
on a 3 ms row) and `tls_bench/bulk` (3%). It is also slower on `lock_sweep/spawn`,
whose time changes from run to run.

Pith is slowest compared with the others on these:

- Reference cycles that leak (`cyclic_graph_strong`), at 5.8 times Go's time and
  2.4 times Rust's.
- Starting many tasks from the main thread against Go (`green_fanout`, 1.6 to 1.7
  times). The main thread is not a worker, so its tasks go through the shared
  queue.
- Protobuf decoding (1.2 to 1.6 times), copies of a growing buffer
  (`string_buffer/snapshot`, 1.4 times) and recursive enums (`ast_eval`, 1.2 to
  1.3 times) against Go.
- Protobuf encoding, CSV writing, regex matching in logs, gzip decoding and
  `string_buffer/build` against Rust: 1.5 to 1.9 times with Cranelift and 1.3 to
  1.4 times with LLVM.
- Large maps of structs and trees of small objects against Blood (`map_churn`,
  `binary_trees`).
- KV traffic in batches of 16 against Go, and the gateway against `hyper` from
  256 connections on. Both were measured on 2026-12-27.

### Changes since 2026-12-27

These compare this sweep with [the last one](history.md#the-full-suite-2026-12-27),
at `81b37144`. The times are in milliseconds, before and now. Most Go and Rust times
are within 2% between the two sweeps. Two exceptions change a comparison: Rust on
`protobuf_codec/encode` (38.4 to 34.0) and Go on `map_update/int` (656.1 to 690.2).
The rows of a few milliseconds are up to 0.6 ms shorter in Go and Rust too, so most
of what Pith gained on `catalog_workload` and `substring_search/absent` does not
come from Pith.

The largest gains:

| row | Cranelift | LLVM | why |
|---|---:|---:|---|
| `json_decode_shapes/list` | 815.3 to 310.1 | 808.6 to 284.9 | the compiler writes the code that reads lists, maps and nested structs (#1668) |
| `json_decode_shapes/nested` | 809.4 to 350.3 | 808.9 to 291.6 | the same |
| `json_decode_shapes/map` | 376.2 to 382.0 | 378.4 to 295.9 | the same, and maps in Pith with LLVM (#1685) |
| `json_decode_shapes/small` | 562.6 to 439.0 | 480.9 to 356.6 | a generic function returns its result in registers (#1670) |
| `json_encode/writer` | 51.7 to 41.5 | 43.7 to 23.9 | text is copied 16 bytes at a time, and LLVM writes literal keys and small numbers without a call (#1674) |
| `json_encode/dom` | 73.0 to 58.2 | 61.0 to 50.1 | text is copied 16 bytes at a time |
| `map_update/string` | 332.8 to 280.3 | 337.3 to 235.6 | `m[k] += d` makes no call for a short key that is in the map (#1674). Maps are written in Pith now (#1685), which is faster with LLVM and slower with Cranelift |
| `map_update/string_1k` | 38.7 to 30.5 | 39.8 to 25.8 | the same |
| `map_update/string_100k` | 63.8 to 57.6 | 64.5 to 45.8 | the same |
| `map_update/bytes` | 340.0 to 330.9 | 339.5 to 242.4 | the same |
| `map_churn/string_struct` | 104.4 to 104.5 | 93.4 to 81.3 | maps in Pith, with LLVM |
| `chan_fanout` | 39.3 to 21.9 | 38.2 to 19.8 | channels are written in Pith (#1685) |
| `cyclic_graph` | 206.6 to 203.8 | 176.1 to 155.9 | LLVM code takes a small struct from the thread's free list without a call (#1671) |
| `ast_eval` | 126.9 to 117.1 | 123.7 to 109.9 | the same, and the fields of an enum variant are computed before it is allocated |
| `binary_trees` | 168.7 to 150.1 | 149.8 to 119.5 | the same for LLVM; the cause of Cranelift's gain is not known |
| `task_churn` | 674.4 to 599.8 | 609.2 to 479.0 | the same as for `binary_trees` |
| `csv_encode` | 243.6 to 208.3 | 203.8 to 173.3 | a faster search in texts (#1678) |
| `lock_sweep/readfile` | 37.5 to 33.8 | 37.4 to 32.6 | the last free worker makes quick file calls itself (#1684) |

Slower with both backends:

| row | Cranelift | LLVM | why |
|---|---:|---:|---|
| `path_clean_count` | 320.0 to 327.4 | 200.2 to 225.8 | the place of the code in memory; the number of instructions is the same. Since this sweep, LLVM aligns loops to 32 bytes, which saves 11% of the cycles of this row |
| `cyclic_graph_strong` | 693.0 to 714.9 | 687.4 to 711.6 | not known; the program runs as many instructions as before with Cranelift and 3% more with LLVM |

Slower with Cranelift only:

| row | Cranelift | LLVM | why |
|---|---:|---:|---|
| `map_update/int` | 283.4 to 322.2 | 293.2 to 252.9 | maps in Pith (#1685): Cranelift's code for them is slower than the Rust version was |
| `map_churn/int_struct` | 156.7 to 162.5 | 142.4 to 124.0 | the same |
| `task_pingpong` | 271.1 to 290.3 | 269.7 to 245.2 | the same for channels in Pith (#1685) |
| `protobuf_codec/decode` | 96.7 to 103.2 | 79.7 to 79.6 | the place of the code in memory; the program runs slightly fewer instructions than before |
| `regex_match/logs` | 44.6 to 47.8 | 34.8 to 35.2 | the same as for `protobuf_codec/decode` |

`json_encode/value`, which measures `json.encode_value`, and `nbody_array` are new.

## Event ledger benchmark (JSON + collections + crypto)

`bench/event_ledger.*` ingests a stream of newline-delimited JSON events,
indexes them with maps and a set, and signs a canonical summary with
HMAC-SHA256. It exercises a realistic slice of the standard library (JSON
decoding, hash-map and set aggregation, and crypto) in four languages at
once: Pith, Go, Rust, and Zig.

Every implementation generates the same event stream from a shared 31-bit
LCG, so the aggregate `checksum` and the HMAC `digest` come out identical
in all four. That equality checks the work: if any version did less work
or decoded a field differently, the digest would diverge.

**Batteries:** Pith, Go, and Zig write this with only their standard
libraries. Rust's std has neither JSON nor crypto, so its version pulls
`serde_json`, `sha2`, and `hmac`, which is the real cost of a deliberately
small standard library. (Four independent crypto implementations landing
on the same HMAC digest is also decent evidence the digest is real.)

Run it:

```
bench/event_ledger_bench.sh 200000 5   # events, trials
```

The script builds all four, checks that the digests match, and prints median
phase times. Or build and run one directly:

```
pith build bench/event_ledger.pith && ./bench/event_ledger 200000
go build -o bench/event_ledger_go bench/event_ledger.go
cargo build --release --manifest-path bench/event_ledger_rust/Cargo.toml
zig build-exe -O ReleaseFast -femit-bin=bench/event_ledger_zig bench/event_ledger.zig
```

On 2026-10-25, on the 32-thread Ryzen 9 9950X pinned to CPUs 28-31, main at
c935006c reads, for 200000 events and the median of 5 interleaved trials:

| lang | gen | parse | analyze | sign | total |
|---|---:|---:|---:|---:|---:|
| pith | 27 | 34 | 9 | 0 | 70 |
| go | 17 | 73 | 5 | 0 | 95 |
| rust | 11 | 24 | 10 | 0 | 45 |
| zig | 7 | 34 | 4 | 0 | 46 |

Pith's total is 0.74x Go's and about 1.5x Rust's and Zig's. Its `parse` is
under half of Go's and level with Zig's. `gen` is the largest gap: 27 ms
against 17 for Go and 11 for Rust.

The results below come from an older, slower machine, so compare their rows
with each other and not with the table above. Earlier results, 200000 events,
median of 5 interleaved trials (2026-09-13, after the map work in #1126, #1128 and
#1129; the 2026-09-10 Pith total was 259, the 2026-08-16 total 351, the
2026-07-29 total 618):

| lang | gen | parse | analyze | sign | total |
|---|---:|---:|---:|---:|---:|
| pith | 112 | 102 | 23 | 0 | 238 |
| go | 51 | 326 | 15 | 0 | 393 |
| rust | 26 | 57 | 23 | 0 | 106 |
| zig | 18 | 97 | 9 | 0 | 125 |

The `analyze` phase is the one that moved, 56 to 23 ms. It is the map and
set rollup, and a string-keyed update that used to copy the key three
times and box the value now allocates nothing at all. Pith's `analyze` is
now level with Rust's, and its total is 0.61x Go's.

(Times in ms. `gen` builds the stream, `parse` decodes it into structs,
`analyze` runs the map/set rollup, and `sign` is the HMAC.)

Rust and Zig are fastest. Pith now leads Go on the total, and both changes
that got it there are instructive. The 2026-08-16 `gen` drop (299 → 120, now
even with Go) came from writing the stream into one ByteBuffer instead of
concatenating fresh strings per line. That is the same builder shape the Go
version always used with `strings.Builder`, so the comparison is idiom for
idiom. The `parse` improvement (195 → 175) came for free from fixing the
decode lowering's per-call leaks: a flat struct of required scalars decodes
in a single pass, straight into the struct, and it no longer strands its
input buffer, so the allocator stays out of fresh pages. That single-pass
decode keeps Pith's `parse` the second-fastest of the four, ahead of Go's
reflection-based decode. The first cut of this benchmark had Pith at 1084ms
on parse and 1472ms total.

What is left of the gap to Rust and Zig is spread across all three busy
phases. The whole pipeline (JSON, collections, HMAC-SHA256) uses only the
standard library, with no dependencies to add, and compiles in a fraction of
the time the others take to build.

| | Go | Pith |
|---|---|---|
| Cold compile | 27.4s | 0.34s |
| Warm compile | 0.29s | 0.36s |
| Binary size | 7.2 MB | 4.9 MB |

Pith compiles from scratch every time, since it has no incremental build
cache yet. Go's first build pulls and compiles the standard library, and
later builds use the cache. The binary-size difference comes from Go
embedding its runtime and GC, while Pith statically links a smaller Rust
runtime.

## HTTP server benchmark

`bench/http_server.pith` serves a small JSON API with allocation-churny
request handling: query parsing, catalog lookups, and per-request string
assembly. It spawns a task per accepted connection, the same serving model as
the Go counterpart, `bench/http_server.go`. `bench/http_server_mt.pith` is the
explicitly threaded variant. Until 2026-08-23 the accept loop served each
connection inline, which serialized the whole benchmark on one connection.
Throughput collapsed to the reciprocal of per-request latency with a core
idle, and the Pith-vs-Go comparison measured a serial server against a
concurrent one. Any Pith throughput recorded before that date carries the
flaw.

`bench/http_seq_latency.py` is the other half of the HTTP story, and on a
small shared box the more trustworthy half: one keepalive connection, one
request at a time, p50/p90/p99 per round trip. On such a box, wrk throughput
is launch-cadence noise (repeated runs read progressively lower as the host's
CPU burst decays), while this probe is deterministic to a few microseconds.
When a throughput number looks like a regression, run this first. If p50 did
not move, the code did not slow down.

```
bench/http_seq_latency.py 8080 3000
```

`bench/http_bench.sh` drives a server with `wrk` and samples RSS across the
run, so it doubles as a memory-growth check:

```
pith build bench/http_server.pith
go build -o bench/http_server_go bench/http_server.go

bench/http_bench.sh ./bench/http_server 8080 120
bench/http_bench.sh ./bench/http_server_go 8081 120
```

It prints a per-10s RSS table and a summary line (requests, throughput, and
RSS start / end / peak). On 60-second spaced runs (2026-08-22 and 23) the
Pith server held 14.2-14.4k req/s with ~3 bytes/request of RSS growth, which
is flat, while the Go server read 21k one day and 32k the next on the
identical protocol, with ~6 MB of growth that reproduces. On 2026-09-10, after the
request head is read with one bounded `read_until` instead of a byte at a
time (#1097), the same 60-second run reads 17.3k req/s for Pith (1.04M
requests, 2.6 MB of growth, ~2.5 bytes/request) against 27.1k for Go, and
the one-connection probe below holds p50 135 µs. The earlier figures this
section carried (4648 req/s, "zero growth") were both wrong: the server was
serial, and it was leaking ~64 bytes/request until #901, which a 30-second
window could not see.

Take the throughput figures as same-run comparisons only, never across runs.
`wrk` competes with the server for the same two cores, and the Go arm in
particular swings between regimes with the host's state, so the Pith/Go
ratio is whatever regime Go is in that day (0.45x-0.66x across the two runs
above). Pith is the stable arm. For a number that does not move with the
host, use `bench/http_seq_latency.py`. The memory column is trustworthy only
over a long window: run at least 60 seconds before calling an RSS line flat.

On 2026-10-23 the same benchmarks ran on a 32-thread Ryzen 9 9950X, and the
green server got slower as it got more cores. At 32 workers, the default on
that machine, `wrk -t 8 -c 256` read 36k req/s for Pith against 140k at 4
workers and 607k for Go. Three global locks and the scheduler's wake path
caused it. "Scaling to 32 hardware threads" in history.md has the details. After the
fixes the same run reads 884k req/s for Pith (p99 1.7 ms) against 615k for Go.
The 60-second `http_bench.sh` run above reads 275k for Pith against 387k for
Go, with the same ~2.6 bytes/request of RSS growth. `wrk` shares the machine's
cores with the server in both runs, so neither figure is a ceiling.

## API gateway benchmark

`bench/gateway_bench.sh` compares `examples/gateway` with `bench/gateway.go`
(Go `net/http`) and `bench/gateway_rust` (Rust `hyper` 1.x and `ring`). It
covers plain forwarding, an ES256 bearer token checked at the edge, and a
backend killed partway through a run. These are medians of 3 rotated runs of 8
seconds from 2026-12-27, at `81b37144`, with the machine and the compilers of
[the full suite](#setup). The numbers are successful requests per second.

Plain forwarding:

| conns | Cranelift | LLVM | Go | Rust | p99: Cranelift | LLVM | Go | Rust | peak memory: Cranelift | LLVM | Go | Rust |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 64 | 635k | 632k | 266k | 566k | 0.19 ms | 0.20 ms | 0.98 ms | 0.47 ms | 11.0 MB | 10.6 MB | 22.4 MB | 13.9 MB |
| 256 | 681k | 718k | 384k | 748k | 0.66 ms | 0.61 ms | 4.40 ms | 0.57 ms | 17.8 MB | 16.7 MB | 37.8 MB | 24.1 MB |
| 1024 | 631k | 669k | 340k | 877k | 2.90 ms | 2.23 ms | 20.8 ms | 2.42 ms | 42.0 MB | 37.7 MB | 99.1 MB | 64.7 MB |

With an ES256 token:

| conns | Cranelift | LLVM | Go | Rust | p99: Cranelift | LLVM | Go | Rust | peak memory: Cranelift | LLVM | Go | Rust |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 64 | 209k | 217k | 92k | 231k | 0.55 ms | 0.54 ms | 3.31 ms | 0.69 ms | 15.4 MB | 15.2 MB | 24.9 MB | 11.9 MB |
| 256 | 212k | 219k | 156k | 242k | 1.89 ms | 1.95 ms | 6.51 ms | 1.91 ms | 19.4 MB | 18.6 MB | 39.8 MB | 20.9 MB |
| 1024 | 202k | 211k | 148k | 245k | 7.88 ms | 10.7 ms | 20.1 ms | 9.98 ms | 45.0 MB | 41.2 MB | 106.4 MB | 50.5 MB |

With one backend killed a third of the way through:

| conns | Cranelift | LLVM | Go | Rust | p99: Cranelift | LLVM | Go | Rust | peak memory: Cranelift | LLVM | Go | Rust |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 64 | 528k | 538k | 263k | 523k | 0.24 ms | 0.21 ms | 0.92 ms | 0.37 ms | 11.1 MB | 10.6 MB | 22.7 MB | 13.6 MB |
| 256 | 539k | 549k | 376k | 568k | 0.72 ms | 0.70 ms | 4.02 ms | 0.89 ms | 18.7 MB | 17.5 MB | 38.0 MB | 27.7 MB |
| 1024 | 505k | 515k | 339k | 574k | 2.99 ms | 3.03 ms | 21.1 ms | 17.5 ms | 45.4 MB | 41.2 MB | 96.4 MB | 86.7 MB |

No run lost a request. Pith forwards 1.8 to 2.4 times the requests of Go. It is
ahead of `hyper` at 64 connections and behind it from 256 on, by 9% and 28% in
plain forwarding. Most of the time with a token goes to checking its signature.
With a backend killed at 1024 connections, Pith's p99 is 2.99 ms and hyper's
17.5 ms.

How the gateway works, and what changed its speed, is in
[examples/gateway/README.md](../examples/gateway/README.md).

## Catalog service benchmark

There is also a more realistic in-memory microservice benchmark:

- `bench/catalog_server.go`
- `bench/catalog_server.pith`
- `bench/catalog_bench.go`

This pair serves the same synthetic catalog dataset and exposes:

- `/health`: simple readiness check
- `/profile?id=123`: single-record lookup
- `/search?...`: filtered scans and aggregate summaries
- `POST /batch-score`: JSON body parsing plus aggregate scoring

It aims to benchmark something closer to a normal Go service: request
parsing, dataset scans, query filtering, and JSON responses.

To run it:

```
# compile
go build -o bench/catalog_server_go bench/catalog_server.go
pith build bench/catalog_server.pith && mv bench/catalog_server bench/catalog_server_pith

# start servers
./bench/catalog_server_go &     # default port 9101
./bench/catalog_server_pith &  # default port 9102

# run benchmark
go run bench/catalog_bench.go
```

You can also override the ports for ad hoc runs:

```
./bench/catalog_server_go 9201 &
./bench/catalog_server_pith 9202 &
go run bench/catalog_bench.go 9201 9202
```

The first measured results, from 2026-09-13 at `0429a5e0`, ran sequentially
with one connection at a time and both servers on the same dataset:

| endpoint | go p50 | pith p50 | go p99 | pith p99 | pith/go p50 |
|---|---:|---:|---:|---:|---:|
| `GET /profile` | 509us | 578us | 821us | 1292us | 1.1x |
| `GET /search` hot | 494us | 570us | 972us | 992us | 1.2x |
| `GET /search` wide | 497us | 575us | 1055us | 2423us | 1.2x |
| `POST /batch-score` | 501us | 584us | 749us | 1710us | 1.2x |

Neither side had errors. The medians sit within 20% of Go across all four
shapes. The tails do not, and they spread on the two scan-and-aggregate
endpoints (2.3x at p99). This benchmark is sequential by construction, so it
says nothing about throughput under concurrency. The HTTP server section
above covers that.

## Catalog workload benchmark

For a stable service-shaped comparison without socket noise, there is also an
in-process catalog workload benchmark:

- `bench/catalog_workload.go`
- `bench/catalog_workload.rs`
- `bench/catalog_workload.pith`

This uses the same synthetic dataset and benchmark shape as the catalog service,
but runs the handler logic directly inside one process:

- Profile lookups
- Hot filtered searches
- Wider aggregate scans
- Batch JSON parsing plus score aggregation

To run it:

```
# pith
pith build bench/catalog_workload.pith
./bench/catalog_workload 4000

# go
go run bench/catalog_workload.go 4000

# rust
rustc -O -o bench/catalog_workload_rust bench/catalog_workload.rs
./bench/catalog_workload_rust 4000
```

A helper runner is also available once the workload binaries are built:

```
go build -o bench/catalog_workload_go bench/catalog_workload.go
rustc -O -o bench/catalog_workload_rust bench/catalog_workload.rs
pith build bench/catalog_workload.pith
go run bench/catalog_workload_bench.go 10000 5
```

The second argument is the number of trials. The runner reports median phase
times, which are more reliable than a single run when the timings are short.

The workload benchmark now also uses internal team/region IDs and precomputed
candidate index lists for common region/active filters, which is closer to how
an actual in-memory service would avoid rescanning the full catalog on every
request.

The latest measured results on this machine use the median of 5 trials
(2026-09-10, direct 200k-iteration runs interleaved, two warmups):

| iterations | go total | pith total | ratio | rust total |
|---|---:|---:|---:|---:|
| `200000` | `~386 ms` | `~70 ms` | `0.18x` | `~68 ms` |

The 2026-08-08 run read Go `~408`, Pith `~118`, Rust `~70`, and the 2026-07-29
run read Go `~436`, Pith `~114`, Rust `~80`. The comparators held, so the drop
from 118 to 70 is Pith's own. By instruction count the workload is 30% cheaper
than at the start of 2026-09-10 (1.38 G to 0.96 G Ir), most of it from the
typed decode's field lookup (#1104). Pith and Rust are now within noise of
each other on this workload.

The earlier 1M-iteration medians, for the trend:

| iterations | go total | pith total | ratio | go batch | pith batch |
|---|---:|---:|---:|---:|---:|
| `1000000` | `2009 ms` | `691 ms` | `0.34x` | `1910 ms` | `630 ms` |

With the optional Rust workload binary built:

| iterations | rust total | pith/rust | rust batch | pith/rust batch |
|---|---:|---:|---:|---:|
| `1000000` | `369 ms` | `1.87x` | `320 ms` | `1.97x` |

The current Pith workload uses derived JSON struct decoding for the batch
request. A flat struct of required scalars decodes in a single pass, filled
straight into the struct. The event_ledger benchmark has the details.
The Rust workload uses a tiny standalone JSON field scanner, so treat it as
a lower-bound runtime comparison, not a comparison of serde-style libraries.

Binary size from the same build:

| binary | file size | text segment |
|---|---:|---:|
| pith workload | `5.2M` | `1.4M` |
| go workload | `2.7M` | `1.7M` |
| rust workload | `3.9M` | `366K` |

The Pith workload binary is larger on disk than the Go and Rust binaries
today, but its executable text segment is smaller than Go's in this build.
That points at debug, symbol and linker overhead as a likely size target
before reading too much into the file-size number alone.

This is the better comparison point today if you want to isolate runtime,
language, and service-logic costs from HTTP and socket handling.

## Cyclic graph benchmark (weak references)

`bench/cyclic_graph.pith` and `bench/cyclic_graph_strong.pith` build many
parent<->child rings and drop them. Each ring has a strong forward edge
(`next`) and a back edge (`parent`). The two programs differ in one word:
the back edge is `weak` in one and a plain optional in the other.

A `weak` back edge holds the parent without owning it, so the ring closes
no strong cycle and every ring reclaims as the loop moves on. A strong
back edge closes a real cycle (`next` owns forward, `parent` owns back),
so neither node's refcount reaches zero and every ring leaks. The two
binaries print the same checksum, and only their memory behavior differs.

Run them:

```
pith build bench/cyclic_graph.pith
pith build bench/cyclic_graph_strong.pith
./bench/cyclic_graph 2000000
./bench/cyclic_graph_strong 2000000
```

Peak resident memory on this machine, two million rings:

| back edge | peak RSS | structs freed |
|---|---:|---|
| `weak` | ~11 MB | all (bounded) |
| strong | ~752 MB | none (leaks every ring) |

(2026-09-13, peak RSS from the child's rusage. The strong figure reproduces
the ~730 MB this table carried before. The weak figure is larger than the
~2 MB recorded earlier and has not been attributed. The pair still shows
what it is for: one back edge is bounded and the other is not.)

The `weak` run holds flat because the rings free as fast as they are
built, and the strong run grows without bound. `PITH_PERF_STATS=1` prints the
underlying struct alloc/free counts: balanced for the weak variant, and
alloc-heavy with almost no frees for the strong one.

## Channel fan-out benchmark (concurrency)

`bench/chan_fanout.*` is the concurrency counterpart to the batch
benchmarks here. Four producer tasks push messages into one bounded
channel (capacity 256) and four consumer tasks drain it. The work per
message is two LCG rounds, kept small on purpose so the handoff, which is
what the benchmark measures, dominates the arithmetic.

Each consumer folds its messages into a partial sum modulo a prime and
the partials are added at the end, so the total does not depend on which
consumer saw which message. All four implementations print the same
`checksum=90815792` at one million messages. That equality is the same
check `event_ledger` uses. Each also reports how
many messages it sent and received, and its peak RSS read from
`/proc/self/status`.

Each language does this its own way: Pith `spawn` and `Channel[Int]`, Go
goroutines and a buffered channel, Rust std threads and
`mpsc::sync_channel`, and Zig `std.Thread` over a hand-written mutex/condvar
ring buffer (Zig's std has no channel). Rust's mpsc is single-consumer,
so its receiver sits behind an `Arc<Mutex<..>>`. That is the std-only way to
fan one channel out to several consumers, and its number includes that
cost.

Run it:

```
bench/chan_fanout_bench.sh 1000000 9   # messages, trials
```

The script builds all four, checks that every run of every implementation
agrees on the checksum, and prints the medians. Or build and run one
directly:

```
pith build bench/chan_fanout.pith && ./bench/chan_fanout 1000000
PITH_GREEN=0 ./bench/chan_fanout 1000000
go build -o bench/chan_fanout_go bench/chan_fanout.go
rustc -O -o bench/chan_fanout_rust bench/chan_fanout.rs
zig build-exe -O ReleaseFast -femit-bin=bench/chan_fanout_zig bench/chan_fanout.zig
```

The table shows one million messages, the median of 9 trials on this 2-core
machine with nothing else running on it. Eight tasks on two cores is
oversubscribed on purpose, and equally so for all four (measured 2026-09-13;
the 2026-07-26 table it replaces read 438 / 171 / 75 / 135 / 135):

| lang | ms | messages/sec | peak rss |
|---|---:|---:|---:|
| pith (`PITH_GREEN=0`, os threads) | 250 | 4.0 m | 3.1 mb |
| pith (green, the default on Linux, macOS, and BSDs) | 68 | 14.7 m | 3.1 mb |
| go | 72 | 13.9 m | 3.7 mb |
| rust | 62 | 16.1 m | 2.4 mb |
| zig | 272 | 3.7 m | 4.5 mb |

The green row has been bimodal on every rerun since July (fast rounds near
60-70 ms, slow rounds near 95-100, see docs/history/performance-log.md). All nine
rounds of the 2026-09-10 run landed in the fast mode, so read 65 as the
fast mode's figure, not as the end of the bimodality.

The 2026-07-29 rerun (medians of 7, interleaved) held the same shape with
the usual comparator drift: green ~133 (bimodal, best runs at ~69), green
pinned to one worker ~46, Go ~75, Rust ~75, Zig ~240. The 2026-08-08 rerun
reproduced it almost exactly (green ~133 with best runs at ~61, Go ~71, Rust
~73, Zig ~205). That is the clearest evidence the harness fix landed
correctly: the same three comparator programs came back to the same figures.

Read the rows that oversubscribe OS threads (Pith OS-thread, Rust, Zig)
with the box in mind: eight threads on two cores, so they swing run to run.
Across two suite runs a week apart, Rust moved 135 -> 94 ms and Zig 135 -> 204
with no code change on either side, and Pith's OS-thread row has been seen
anywhere from ~260 to ~940. The green and Go rows are the stable ones, and
the comparison rests on them.

For most of this benchmark's life Pith lost it outright: 580ms OS-thread
and 782ms green against Go's ~70, roughly 8x behind. Two fixes on
2026-07-26 changed that. The first was found with `perf`: Rust's standard
condvar is futex-based and pays a `futex(FUTEX_WAKE)` syscall on every
notify *even when nobody is waiting*, and the channel notified its
condvar on every wake. Green waiters never condvar-wait (they suspend
their coroutine instead), so on an all-green channel that was two
pointless syscalls per message, about 70% of the run. The channel now
counts its OS-thread waiters per role, under the same lock the parker and
waker already hold, and only signals when one is actually parked. The
second moved each task's scheduling state (run state, wake flags, owner)
into one atomic word in a chunked side arena, so a wake and a resume no
longer touch the scheduler's slab lock at all.

With those in, the green backend finally does what it is for: 171ms is
2.6x faster than Pith's own OS threads and ahead of Rust and Zig, at
2.3x Go. The remaining gap to Go is placement. Eight tasks that all
block on one channel land on both workers, and a cross-worker handoff
still wakes the peer. `PITH_GREEN_WORKERS=1` pins the pipeline to one
worker and gives ~46ms, faster than Go on this box. Locality accounts for
all of the difference, and the knob is green-only, so it is not
in the table. The green median above mixes both
placement modes (~60ms when the pinning falls same-worker, ~130-170 when
it splits), which is also why green is the noisier row.

The OS-thread improvement (580→438) is older and separate. The channel
core moved to a lock-free MPMC ring earlier the same day, after two
prior rounds: splitting the condvar by role (~19%), and one failed
attempt (dropping the handle-registry lock measured 2x worse by
concentrating futex contention). OS threads still condvar-wait, so the
notify-skip buys them little. The ring is what moved their number.

Context switches over the same run (`perf stat -e context-switches`):

| | pith | pith green | go | rust | zig |
|---|---:|---:|---:|---:|---:|
| context switches | 5.0k | 2.5k | 258 | 4.8k | 60k |

Green used to take 30.9k switches here. It now takes fewer than Rust's
std threads, which is the userspace-handoff behavior it was built for.
Go's 258 remains the mark: its scheduler almost never touches the
kernel on this shape.

Memory is the one column where Pith was always fine. Everything holds
flat: 4x the messages moves peak RSS by under 100 KB in every
implementation, so nothing is retained per message on any of them.
Pith's 3.0 MB against Go's 2.0 MB is runtime baseline, not growth.

Zig's timing is by far the noisiest of the four, probably because of the
plain `signal` on a shared condvar, which wakes whichever consumer the
kernel feels like. The median is stable enough to compare, but read any
single Zig run with suspicion.

## Parallel compute with a coordinator (the control for task migration)

`bench/cpu_parallel_sync.pith` is the shape every other concurrency bench
here lacks. Eight tasks do genuinely parallel arithmetic in chunks and,
between chunks, report to one collector task and wait for its
acknowledgement, so the work spreads across cores while every chunk still
ends in a real handoff. It was written to measure moving a woken task to the
worker that woke it. On the fan-out and ping-pong benches that is a pure win,
and on this one it pulled the compute tasks onto the collector's worker and
gave part of the speedup back, until idle workers could take queued tasks off
a busy peer. The checksum must match across arms.

```
pith build bench/cpu_parallel_sync.pith
PITH_GREEN_WORKERS=1 ./bench/cpu_parallel_sync 200 20000
PITH_GREEN_MIGRATE=0 ./bench/cpu_parallel_sync 200 20000
./bench/cpu_parallel_sync 200 20000
```

On 2026-09-06, medians of 5 interleaved rounds on a 2-core box read 448 ms
at 1 worker, 259 ms at 2 workers with migration off (247-305), and 337 ms
with it on (230-402). That is why migration was not made the default then.
On 2026-10-28, with idle workers taking queued tasks off a busy peer, 16
workers on a 9950X ran `200 1000000` in 911 ms with migration off and 655 ms
with it on (5042 ms on one worker).

On 2026-09-13 the ordering had reversed: 404 ms at 1 worker (403-405), 327
with the flag off (228-364), **241 with it on** (223-370), nine rounds
interleaved arm by arm after two warmups. The flag won 5 of the 7 paired
rounds (the paired comparison is within a round, so it survives a drifting
box in a way the medians alone do not). The arm that used to cost a third of
the two-worker speedup is now the fastest of the three. The 2026-09-06 run
predates preemption safe points becoming the default (#1088), which changes
when a task yields and so how placement settles. That is a hypothesis,
not an attribution. #1131 tracked it until #1233 turned migration on by
default. The 2026-10-28 section of `docs/history/performance-log.md` has the numbers that
decided it.

## Task churn benchmark (per-thread pools)

`bench/task_churn.pith` runs one short task after another, each allocating
a batch of structs into a list and releasing them at return. The per-thread
struct pool loses on this shape: under `PITH_GREEN=0` every task
is a fresh thread, so the pool is built, filled once, and torn down without
a block being reused. Under green the worker outlives the task and the pool
pays for itself. Run both arms and compare. The checksum must match.

```
pith build bench/task_churn.pith
PITH_GREEN=0 ./bench/task_churn
PITH_GREEN=0 PITH_STRUCT_FREELIST=0 ./bench/task_churn
```

This shape used to lose: the pool-on arm was about 35% slower by wall time
and 25% more instructions under callgrind, because the thread-exit destructor
deallocated every retained block in a burst. Pool slots are now released at
exit and adopted by the next thread, and the same arm is about 48% fewer
instructions and 19% faster than no pool. The instruction count is the number
to trust. See "Measuring" below.

## Closure calls benchmark (dispatch cost)

`bench/closure_calls.pith` splits a closure's cost into three phases so a
change to one is visible on its own: two million closures each built,
called once, and dropped (`build_ms`); one closure called two million times
(`call_ms`); and a plain function called two million times as the floor
(`direct_ms`). All three fold into one checksum. A typical split on the
two-core box is build 111 ms, call 14 ms, direct 4 ms, so a closure call is
about 7 ns against a 2 ns direct call, and construction dominates.

```
pith build bench/closure_calls.pith && ./bench/closure_calls
```

## Tight loop (the preemption safe-point's worst case)

`bench/tight_loop.pith` sums `i * 3` over 200 million iterations and prints
a checksum, with no allocation, call or channel. It prices the green
preemption safe-point, which the backend puts before every loop back-edge,
because this is the body the check is largest against: six instructions of
safe-point on a seven-instruction body.

Two details of how it is written each move the number several fold. There is
no division: an `idiv` is slow enough to hide the check behind its latency,
and the same loop with one reads +0.4%. And the loop is a function of its own
instead of the body of `main`, so that whatever main does around it cannot
decide which registers the loop gets. Inline beside a string format, it reads
+33% instead.

```
PITH_GREEN_PREEMPT=0 pith build bench/tight_loop.pith && ./bench/tight_loop
PITH_GREEN_PREEMPT=1 pith build bench/tight_loop.pith && ./bench/tight_loop
```

On the two-core box, medians of 9 interleaved rounds read 129 ms without
safe-points and 259 ms with them, against a ±3% null floor, and 1.400G
against 2.600G instructions under callgrind. The clock moves further than the
instruction count because the check contains a call, so the loop's values move
into callee-saved registers and the function grows a frame. Every other
program measured here pays between +0.07% and +1.85% instructions, and the
table is in `docs/history/performance-log.md`.

Re-measured 2026-09-13 (9 rounds interleaved, 2 warmups, canary checked
either side): 132 ms with safe points off (130-140), 265 with them on
(262-278), +100.5%. That reproduces the +101% this section has carried since
2026-09-07, on a binary two dozen changes newer.

## Substring search (the runtime's `contains` and `index_of`)

`bench/substring_search.pith` calls `contains` and `index_of` over haystacks
of 12, 80 and 4000 bytes with the needle at the start, in the middle, at the
end, or absent, and folds every answer into one checksum. Three needles run
over each cell: `comma`, one byte with no other occurrence in the filler,
which is the CSV and path shape; `word`, seven bytes whose first byte is
common in the filler; and `repeat`, a haystack of one repeated byte against a
needle that differs from it only in its last byte, the adversarial case for a
search that jumps between occurrences of the first byte. The benchmark exists
because the runtime used to compare the needle at every position of the
haystack, and that made `pith_cstring_contains` a tenth of the std pipeline
(#1099).

```
pith build bench/substring_search.pith
./bench/substring_search                  # every cell, 2000 rounds
./bench/substring_search 500 long-absent  # one cell
./bench/substring_search 2000 all comma   # one needle over every cell
```

The per-cell instruction counts of the old search, the libc `memmem` search that
replaced it (since joined by an SSE2 prefilter), and the `memchr` alternative it
was measured against are in `docs/history/performance-log.md`.

## Measuring: instruction counts over wall time

Wall time on a shared two-core box drifts by more than most effects under
study: a compile-time change once read +5.6% eight rounds running, and
callgrind put it at +0.06%. Two scripts make the reliable measurement the
easy one.

`tooling/callgrind_ab.sh` runs two arms under `valgrind --tool=callgrind`
and prints their instruction totals, the delta, and (with `--annotate N`)
the hottest functions of each. Attribution needs a symbol table, which the
linker strips by default, so build the program under test with
`PITH_KEEP_SYMBOLS=1` first.

```
PITH_KEEP_SYMBOLS=1 pith build bench/task_churn.pith
tooling/callgrind_ab.sh --annotate 10 \
  pool-on  'PITH_GREEN=0 ./bench/task_churn 100' \
  pool-off 'PITH_GREEN=0 PITH_STRUCT_FREELIST=0 ./bench/task_churn 100'
```

`tooling/null_ab.sh` copies one binary to two paths and times them against
each other with the same interleaved, order-rotated, spaced protocol a real
A/B uses. The two arms are identical, so the spread it reports is the box.
Run it before believing a timing delta. A real A/B inside that spread has
shown nothing. The floor here has been about ±3% on the minimum.

```
PITH_GREEN=0 tooling/null_ab.sh ./bench/task_churn 15 -- 2000
```

`tooling/ir_hash.sh` hashes the emitted IR of every corpus source into one
file. A compiler change that should be behavior-neutral reproduces every
hash, and one that should touch a single shape changes exactly the files that
have it. Capture before and after, then `diff`.

## Generic sort benchmark (std.collections and std.algo)

`bench/generic_sort.pith` measures the standard library's key-based sorts
against the selection and insertion sorts they replaced. Both arms live in the
one program: `legacy` is a verbatim copy of the old bodies and `current` calls
the shipped functions, so a single build measures both and nothing but the
sort differs. Inputs come from a seeded 31-bit LCG and are built before the
clock starts. The timed section covers what a caller pays for one call, which
is the copy, the key extraction and the sort. Each arm folds its result into a
checksum, and the runner fails if the two arms disagree.

```
pith build bench/generic_sort.pith
bench/generic_sort_bench.sh
TRIALS=9 SIZES="100 1000" bench/generic_sort_bench.sh
```

The sweep runs sizes 100, 1000 and 10000 over four distributions (sorted,
reverse, random, many duplicates) and two key kinds (an integer field and a
zero-padded string), interleaving the arms within each round and reporting the
median with the observed spread.

Two details matter when reading the table. The old
`collections.sort_by_key` called the key function once per element per pass,
so key calls, not comparisons, dominate its cost, and the speedup there
keeps growing with n. And the old `algo.sort_by_key` was an
insertion sort that inserted before the first strictly greater element, which
makes a descending input its best case: it probes exactly one element per
insertion. That was the one cell the merge sort lost, at 100 and 1000 elements.
Run detection (#1096) recovered it: the sort now finds the ascending and
strictly descending runs the input already has, so a sorted or exactly reversed
input is one run and one linear scan. The reverse string cells went from 0.4x
and 0.5x against the insertion sort to 0.8x at 100 and 1.1x at 1000, and from
2.8x to 6.9x at 10000. The scan gives up within about eight comparisons on an
input with no runs in it, so no other cell pays for it.

Wall clock on the two-core box moves around, so instruction counts through
`tooling/callgrind_ab.sh` are the number to quote for a per-operation claim.
Running an arm with a round count of 0 gives the input generation on its own,
which is identical in both arms and can be subtracted out.

```
tooling/callgrind_ab.sh \
  legacy  './bench/generic_sort legacy random int 1000 20' \
  current './bench/generic_sort current random int 1000 20'
```

## String buffer benchmark (std.io)

`bench/string_buffer.pith` measures `std.io`'s `StringBuffer` against the
chunk-list storage it replaced. Both arms live in the one program: `legacy` is
a verbatim copy of the old bodies (a `List[String]` per buffer, joined back
into one chunk every 32 writes) and `current` calls the shipped buffer, so a
single build measures both and nothing but the storage differs. The chunks
come from a seeded 31-bit LCG and are built before the clock starts.

```
pith build bench/string_buffer.pith
bench/string_buffer_bench.sh
SIZES="1000 10000" CHUNKS=8 bench/string_buffer_bench.sh
WORKLOADS=snapshot EVERY=50 bench/string_buffer_bench.sh
```

There are two workloads. `build` appends n chunks, takes `string()` once,
closes the buffer, and hashes the whole result. That is the shape a builder or
an encoder has, and the one the storage change is about. `snapshot` takes
`string()` every k appends (default 100) as well as at the end. Every snapshot
is a fresh copy of the whole prefix in either arm, so its total is not linear
in n for either arm, and the table does not report it as a buffer cost. Each
run prints its peak resident set alongside the time.

The old storage copied the whole prefix at every compaction, about
s·n²/62 bytes over n appends of s bytes. Instruction counts for one arm at
1,000, 10,000 and 100,000 appends show whether that term is present. With a
round count of 0 the program does the input generation alone, which is
identical in both arms and can be subtracted out.

```
tooling/callgrind_ab.sh \
  legacy  './bench/string_buffer legacy build 10000 8 1' \
  current './bench/string_buffer current build 10000 8 1'
```

## std pipeline benchmark

`bench/std_pipeline.*` is a batteries-included data pipeline benchmark. It
generates deterministic records, writes and reads CSV, transforms rows with URL
and path helpers, writes a JSON report, gzip round-trips the report, hashes the
result, and touches the temp workspace through fs traversal.

To run it:

```
./compiler/pith_main build bench/std_pipeline.pith
go build -o bench/std_pipeline_go bench/std_pipeline.go
cargo build --release --manifest-path bench/std_pipeline_rust/Cargo.toml
go run bench/std_pipeline_bench.go 50000 5
```

These used to pin `GOCACHE=/tmp/pith-go-cache`. Don't: `/tmp` is a tmpfs
on the machine these numbers come from, so that puts a build cache in RAM
and takes it away from the thing being measured. With enough of it, the
OOM killer starts taking builds out mid-run. Go's default cache is on
disk, which is what you want.

The latest measured results on this machine use the median of 5 trials
(2026-09-10, direct runs interleaved, two warmups):

| records | go total | rust total | pith total | pith/go | pith/rust |
|---|---:|---:|---:|---:|---:|
| `50000` | `~242 ms` | `~137 ms` | `~312 ms` | `1.29x` | `2.28x` |

(2026-09-13; Pith read `~344 ms` on 2026-09-11.) Pith read `~480 ms` (1.50x
Go) on 2026-08-08 and `~576 ms` (1.63x) on 2026-07-29. The comparators
reproduce their 2026-08-22 figures (Go 249, Rust 134). By instruction count
the pipeline is 20% cheaper than at the start of 2026-09-10 (4.28 G to
3.41 G Ir): the CSV quoting decision became one byte pass and
`path.clean_part_count` two counters (#1097), and the runtime's substring
search runs on `memmem` (#1103). The 2026-09-10 Pith phases, run directly:
CSV write 171, CSV read 2, transform 170, gzip + hash 1, total 344.
`transform` is now the whole gap to Go (38 ms there). This is the noisiest
suite on this box. The medians are taken from rounds where the comparators
held their shape.

Phase breakdown from the 2026-07-21 run, whose shape still holds for Go and
Rust:

| phase | go | rust | pith |
|---|---:|---:|---:|
| config | `0 ms` | `0 ms` | `0 ms` |
| csv write | `191 ms` | `60 ms` | `257 ms` |
| csv read | `87 ms` | `47 ms` | `5 ms` |
| transform | `48 ms` | `27 ms` | `218 ms` |
| json | `0 ms` | `0 ms` | `0 ms` |
| gzip + hash | `1 ms` | `0 ms` | `1 ms` |
| fs | `0 ms` | `0 ms` | `0 ms` |

All three implementations report the same checksum:

```
107395835982034
```

Binary size from the same build:

| binary | file size | text segment |
|---|---:|---:|
| pith pipeline | `5.3M` | `1.4M` |
| go pipeline | `3.5M` | `2.3M` |
| rust pipeline | `1.4M` | `1.1M` |

The first cut of this benchmark had Pith at `12682 ms`. Moving CSV onto the
bytes path and avoiding per-row maps brought that down to `2023 ms`. The
URL, path and hash fast paths brought it down again to about `1400 ms`. Lazy
CSV row views brought it to about `1230 ms` by avoiding the full
`List[List[String]]` read path. Folding CSV rows through the public module API
keeps the same zero-copy shape and landed around `1200 ms`. String-derive and
byte-scanning work since then (single-allocation string derives, a combined
bytes-substring decode) took it to about `634 ms`. Finally, rewriting the URL
and path scanners to compare raw bytes, instead of minting a one-character
string per position, cut the `transform` phase from `347 ms` to `218 ms` and
the total to about `482 ms`, dropping the run's cstring allocations from 7.1M
to 2.9M. What is left is mostly CSV write overhead.

Three caveats matter when reading this benchmark:

- Rust uses pinned crates for the libraries it does not ship in `std`, which is
  the normal Rust way to write this kind of tool.
- The local Go toolchain in this environment could not resolve `encoding/csv`
  or `hash/fnv`, so the Go workload carries tiny CSV and FNV helpers while
  still using Go's json, gzip, sha256, url, path, and fs packages.
- The Pith version keeps the config setup local, so the benchmark times the
  csv/url/path/gzip/hash/fs pipeline and not config parsing.

## Map update (the event ledger's rollup in isolation)

`bench/map_update.pith` is the shape the event ledger's analyze phase is
made of: `if m.contains_key(k): m.insert(k, m[k] + d)` over a small set of
distinct keys, so nearly every update is a hit on a key that is already
there. It exists because that shape used to cost four allocations per
update: three key copies and a value box.

```
pith build bench/map_update.pith
./bench/map_update string 20000 64    # flavor, updates, distinct keys
./bench/map_update bytes 20000 64
./bench/map_update int 20000 64
```

On 2026-09-13, with 20,000 updates over 64 distinct keys, instruction counts
come from `tooling/callgrind_ab.sh` and allocation counts from Valgrind:

| key flavor | Ir before | Ir after | allocations per update |
|---|---:|---:|---:|
| string | 28,373,869 | 11,761,225 | 4.00 to 0 |
| bytes | 26,275,158 | 9,874,948 | 4.00 to 0 |
| int | 6,148,579 | 4,505,198 | 0 to 0 |

"Before" is `19aceac7` and "after" is `0429a5e0`: borrowed key probes
(#1126), word-sized values stored in the table (#1128), and the
read-add-write fused into one probe (#1129). The allocation count no longer
scales with the number of updates at all: at 64 distinct keys the whole run
allocates 523 times whether it performs 20,000 updates or 80,000.

## std hotspot micro-benchmarks (2026-09-10)

Three small programs isolate the std functions that a callgrind profile of
the workloads above put at the top (docs/history/performance-log.md, "std profiling
pass"), so a change to one of them can be measured on its own before it is
read off the whole workload:

```
pith build bench/http_head_read.pith && ./bench/http_head_read 20000
pith build bench/csv_encode.pith && ./bench/csv_encode 5000 10
pith build bench/path_clean_count.pith && ./bench/path_clean_count 20000
```

`http_head_read` feeds a stream of keepalive requests through
`std.net.http`'s request reader from a bytes cursor, with no socket.
`csv_encode` encodes std_pipeline's ten-column rows. `path_clean_count`
counts a fixed set of messy paths. Each prints a checksum, and the
instruction-count comparison is `tooling/callgrind_ab.sh` over a binary
built before the change and one built after it, by the same compiler.

A fourth isolates the runtime's typed JSON decode, the largest runtime
row of that profile:

```
pith build bench/json_decode_shapes.pith
./bench/json_decode_shapes small 4 20000    # three-field struct, 4-byte strings
./bench/json_decode_shapes wide 32 20000    # twenty-field struct, 32-byte strings
./bench/json_decode_shapes nested 4 2000    # a struct with a nested struct (nested fill)
./bench/json_decode_shapes list 32 400      # a struct with a List of 32 small objects (list fill)
./bench/json_decode_shapes list_walk 32 400 # the same document through json.parse and decode_object per element
./bench/json_decode_shapes list_scalar 32 400  # a struct with a List[Int] of 32 elements
./bench/json_decode_shapes nested_list 32 400  # a struct with a List[List[Int]] of 32 inner lists of four
./bench/json_decode_shapes map 32 400          # a struct with a Map[String, Int] of 32 members
./bench/json_decode_shapes map_struct 32 400   # a struct with a Map[String, Small] of 32 members
./bench/json_decode_shapes float 4 20000    # four fields, two of them Float
./bench/json_decode_shapes ints 4 20000     # the same layout with Int in their place
```

`json_decode_shapes` decodes one struct shape per run. `size` is the
string value width for the flat shapes and the element count for the
collections. The flat shapes take the runtime's single-pass fill. The
nested shape takes its nested twin, which fills the sub-struct in place,
and the list and map shapes take the collection-aware form of that filler,
which builds the lists, maps and element structs as it reads. `list_walk`
parses the same document into the node pool and decodes each element out
of it, the way a list had to be read before a `List` field was a decode
target, so the pair reads one document two ways.

The night's totals for these programs, each compiled by the compiler at the
start of 2026-09-10 (`0fe497c0`) and by the tip (`099e7e62`, after #1107)
from the same source and run under callgrind, with identical outputs and
checksums:

| 2026-09-10, callgrind | start of the night | tip | delta |
|---|---:|---:|---:|
| http_head_read, 20000 requests | 8,803,504,445 | 2,099,721,126 | −76.2% |
| csv_encode, 5000 rows × 10 | 1,437,606,575 | 847,752,217 | −41.0% |
| path_clean_count, 20000 rounds | 1,942,443,996 | 556,783,020 | −71.3% |
| substring_search, 36 cells × 2000 | 4,700,683,879 | 855,542,295 | −81.8% |
| json_decode_shapes small 4 × 20000 | 41,769,731 | 32,787,957 | −21.5% |
| json_decode_shapes wide 32 × 20000 | 560,059,104 | 201,137,570 | −64.1% |
| json_decode_shapes nested 4 × 2000 | 1,059,907,351 | 8,408,038 | −99.2% |
| json_decode_shapes list 32 × 400 | 4,380,580,768 | 4,383,020,015 | +0.06% |

The list shape did not move that night because a list of structs still
went through the node pool by hand (#1110). The list fill that took it
off the pool is measured under "Typed JSON decoding: list fields" in
docs/history/performance-log.md.

### The same head read over TLS (2026-09-14)

`bench/tls_head_read.pith` is the TLS twin of `http_head_read`. It cannot skip the
socket the way the plaintext one does, because the head arrives as decrypted
record data, so it handshakes once and then sends `requests` keepalive GETs
down that one connection while a second task drains the answers.

```
pith build bench/tls_head_read.pith
./bench/tls_head_read 1
./bench/tls_head_read 500
```

Run it at 1 and at 500. The one-request run is almost all handshake, so the
difference between the two divided by the request count is what the head read
costs per request. Before #1100 that was 409,441 Ir per request and after it
274,350 (−33.0%), with the whole 500-request program at −27.2% and the
one-request run unchanged within 0.14%.

## Hash kernels (std.hash and std.checksum, per byte)

`bench/hash_kernels.pith` runs one kernel over a few megabytes of fixed
xorshift content, so a change to a kernel can be measured on its own:

```
pith build bench/hash_kernels.pith
./bench/hash_kernels sha256 4       # one of sha1 sha224 sha256 sha384 sha512 fnv1a crc32 adler32
./bench/hash_kernels none 4         # generation only
```

Run the kernel arm and the `none` arm under callgrind. The difference
divided by the byte count is the kernel's cost per byte. The digest line
must agree between a binary built before a change and one built after it.

The table gives instructions per byte over 4 MB, hash arm minus the `none`
arm, with digests identical across the two columns. The first column is
`e80078d0`, after #1115 made fnv1a and crc32 word- and table-driven. The
second is after the sha kernels stopped copying the input into a list and
adler32 stopped reducing per byte (#1116):

| kernel | before | after |
|---|---:|---:|
| `hash.sha1` | 762.6 | 328.7 |
| `hash.sha224` / `hash.sha256` | 1164.0 | 353.3 |
| `hash.sha384` / `hash.sha512` | 796.5 | 201.5 |
| `hash.fnv1a` | 9.6 | 9.6 |
| `checksum.crc32` | 60.0 | 60.0 |
| `checksum.adler32` | 47.0 | 11.0 |

What remained in the sha kernels after that was mostly the strict `w[i]`
and round-constant `List[Int]` reads, about 140 of the 353 in SHA-256,
which were runtime calls. The first section of #1116 gave `xs[i]` and
`bytes[i]` an inline fast path in the IR consumer (the runtime call stays
as the slow path, so a bad index aborts as before). On the same kernels,
with the same std, old backend against new: `hash.sha1` 328.7 → 262.0,
`hash.sha256` 353.3 → 281.6, `checksum.crc32` 60.0 → 47.0 (its table read
is a list subscript), `checksum.adler32` 11.0 → 11.0 (it reads through
`bytes_read_word` and `bytes_get`, both already inline). The digests were
identical.

## zstd codec benchmark (pure-Pith encoder and decoder)

`bench/zstd_codec.pith` times the pure-Pith zstd codec
(`std.compress.zstd_pure_*`) against the crate-backed kernel
(`std.compress.zstd`), in both directions.

Decode: both read the same frames and the outputs are compared byte for
byte before either is timed, so the numbers can't come from doing
different work. Encode: the pure encoder's frame is handed to the
*kernel's* decoder and checked against the input before timing. That tests
interop, since the frame does not round-trip through our own code. The
reported size is a percentage of the kernel's own output, so the throughput
number can't be bought by compressing worse.

The corpus is built at runtime from the repo itself (docs, std sources,
and generated log lines, compressing between 2:1 and 11:1), plus one
deliberately degenerate run-heavy case, reported last and labelled. A
frame that packs 80KB into 22 bytes decodes almost entirely through the
match copy, so it measures memory bandwidth, not entropy decoding.
Treating it as the headline would flatter the pure decoder by a factor
of five.

Each side runs to a wall-clock budget instead of a fixed rep count,
because the kernel decodes some of these frames in tens of microseconds
and a fixed count lands inside the millisecond clock's granularity.

Run it:

```
make zstd-pure-bench
```

The current numbers are in [the full suite](#zstd), and the history is in
`docs/history/performance-log.md`. The decoder has been through three optimization
passes and the encoder one, so the encode column still has the more
obvious headroom. The match finder is now its largest cost.

## Markdown rendering (2026-11-29)

`bench/markdown_render.pith` renders `docs/*.md`, concatenated and repeated to
11.3 MB, three times with `std.markdown`. At `5f649e19`, pinned to one
CCD, it renders 63 MB/s with the GitHub extensions on (515 ms median of 5) and
71 MB/s with them off (454 ms). It has no Go or Rust port yet. docs/markdown.md
compares GFM on and off, from the change that added the extensions.

## Search index benchmark (2026-12-10)

`bench/search_index.{pith,go,rs,cpp}` is a stdlib-only, four-language benchmark
(Pith, Go, Rust, C++20; zero external crates or C-kernel shortcuts) designed to
test plain user-written application code end to end:

1. **Corpus synthesis (`gen`)**: generates `N` synthetic technical documents
   (36 to 63 words each) from a shared 31-bit LCG over a 2,048-word 3-tier
   Zipfian vocabulary with mixed capitalization, five delimiter styles, and
   single-character noise tokens.
2. **Inverted index build and seal (`index`)**: tokenizes each document into
   lowercase ASCII words (`len >= 2`), builds per-term posting lists, seals an
   immutable columnar segment (`posting_off`, `posting_docs`, `posting_tfs`),
   and precomputes BM25 length norms and IDF weights (quantized to `1e-6` so
   all four math libraries start from identical IEEE-754 inputs).
3. **Ranked BM25 queries (`query`)**: runs an even split of 2/3-term
   conjunctive AND queries (shortest-first posting intersection) and 2-term
   disjunctive OR queries (sorted posting merge), scoring every candidate with
   BM25 (`k1 = 1.2`, `b = 0.75`), maintaining a reusable top-10 binary
   min-heap, and folding all ranked hits into an order-independent checksum.
   Every 20th query injects a missing term to exercise map misses.
4. **Parallel read sharing (`parallel`)**: builds the segment once and shares
   it read-only with zero copies across 16 workers (`frozen` struct fields and
   `spawn`/`await` in Pith, `*SearchIndex` and goroutines in Go, `&SearchIndex`
   via `std::thread::scope` in Rust, `const SearchIndex&` via `std::thread` in
   C++).

Run both rows through `bench/compare.sh`:

```
bench/compare.sh search_index
```

The current results are in [the full suite](#the-full-suite-2026-12-30), and a
breakdown by phase from 2026-12-10 is in [history.md](history.md).

## Pipelined RESP2 KV cache benchmark

`bench/kv_server.{pith,go}` and `bench/kv_server_rust` implement the same
stateful, concurrent, pipelined RESP2 in-memory KV cache across Pith, Go, and
Rust (`tokio`):

- **Sharded concurrency**: 64 independent shards routed by 32-bit FNV-1a over
  raw key bytes (`hash & 63`). Pith uses compile-time race-free sharded guards
  (`guard shard_mu[64]: mut shards: List[Shard]`), Go uses `[64]shard` with
  per-shard `sync.Mutex`, and Rust uses `Arc<KvStore>` with `Vec<Mutex<Shard>>`.
- **Exact O(1) per-shard LRU eviction**: every arm stores entries in a flat
  index-slab doubly linked list (free list plus `head`/`tail` slot indices, no
  cyclic pointers) with an exact per-shard capacity of `max_keys / 64`.
- **Pipelined RESP2 networking**: `PING`, `GET`, `SET`, `DEL`, `INCR` (strict
  signed 64-bit decimal parse with overflow check), `DBSIZE`, and `FLUSHALL`
  over TCP with `TCP_NODELAY`, one concurrent task per connection (green task,
  goroutine, or `tokio::spawn`), streaming partial-read framing, and batched
  reply flushing.
- **Shared conformance verifier and Zipfian load generator**: `bench/kv_bench.go`
  first runs `--verify` against every server (checking every command, `INCR`
  error and overflow handling, split-packet framing across TCP writes, and exact
  per-shard LRU promotion and eviction order), then pre-populates `max_keys`
  entries and drives a deterministic pre-encoded Zipfian (`s = 1.05, v = 1.0`)
  mix (`80% GET`, `10% SET`, `5% INCR`, `5% DEL`) across `100,000` keys with
  `64`-byte values, validating every reply type and sampling server `VmRSS` /
  `VmHWM` from `/proc/<pid>/status`.

Run the interleaved, CPU-pinned sweep:

```
bench/kv_sweep.sh
```

These are medians of 3 rotated runs of 5 seconds from 2026-12-27, at `81b37144`,
with the machine and the compilers of [the full suite](#setup), 65,536 entries at
most, 100,000 keys and values of 64 bytes. No run had an error.

| profile (`pipe:conns`) | Cranelift ops/s | LLVM ops/s | Go ops/s | Rust ops/s | Cranelift p99 us | LLVM p99 us | Go p99 us | Rust p99 us | Cranelift rss MB | LLVM rss MB | Go rss MB | Rust rss MB |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `1:32` | 1.00M | 1.02M | 1.00M | 0.95M | 106.4 | 91.0 | 110.8 | 127.3 | 26.6 | 26.5 | 32.7 | 21.0 |
| `1:128` | 2.06M | 2.07M | 2.07M | 1.47M | 153.4 | 154.0 | 160.3 | 301.0 | 29.0 | 29.2 | 38.7 | 22.2 |
| `1:256` | 2.22M | 2.23M | 2.32M | 1.76M | 241.1 | 241.9 | 231.5 | 345.4 | 32.4 | 32.2 | 44.4 | 23.9 |
| `16:32` | 12.10M | 14.56M | 14.91M | 14.72M | 69.8 | 119.5 | 122.2 | 166.1 | 28.9 | 30.0 | 36.9 | 21.1 |
| `16:128` | 20.96M | 21.56M | 27.13M | 20.27M | 445.5 | 422.9 | 260.9 | 309.1 | 35.7 | 36.9 | 42.1 | 22.5 |

- With one request at a time, Pith and Go are within 4% of each other, and Pith
  is 6 to 40% ahead of tokio.
- In batches of 16, Go is ahead: Pith does 81% of its rate at 32 connections
  and 77% at 128. Each lookup still counts the shard's lock and its struct up
  and down with atomic instructions, and with these keys 9% of the traffic goes
  to one shard.
- Pith's rate at `16:32` changes from run to run, from 10.4 to 15.4 million in
  these six runs, so that row does not separate its two builds. Go and Rust
  stay within 1%.
- Pith uses 15 to 27% less memory than Go, and tokio uses the least.
- Every version uses the standard hash map of its language.
- The Cranelift build passes the count checker (`PITH_CHECK_COUNTS=1`). Both
  builds pass the protocol checks and a run under load with
  `PITH_QUARANTINE=1`, and in 12 seconds and over 200 million operations their
  memory levels off at 32 and 34 MB.
