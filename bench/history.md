# Benchmark history

Older dated sweeps, moved out of `bench/README.md` without changes. Their
numbers hold for their date, machine and commit. The current
numbers are in [README.md](README.md), and the dated tuning notes are in
[docs/history/performance-log.md](../docs/history/performance-log.md).

## The full suite (2026-12-31)

This sweep runs Pith with both of its backends against Go, Rust, C, C++ and
Blood. Cranelift is the default backend, and LLVM is the one that
`pith build --release` uses. The sweeps from 2026-12-30 and 2026-12-27 are
[below](#the-full-suite-2026-12-30).

Every section below (compute, standard library, command-line tools, HTTP,
catalog, zstd, gRPC, compile times, API gateway and KV cache) comes from this
same quiet-host sweep. Only the CPU target comparison table remains from
2026-12-27 (`469520e0`).

### Setup

- The machine is a Ryzen 9 9950X. Each program is pinned to one half of it
  (CPUs 0-7 and 16-23) and gets 16 workers; network suites put load generators
  on the other half (CPUs 8-15 and 24-31).
- Versions: Pith at `ea093d51` with Cranelift 0.130 and LLVM 23.1.5, Go 1.27.5,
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
| JSON decoding | `json_decode_shapes` (6 shapes) | 2.87-8.49x faster | 3.75-10.05x faster | 1.41-3.32x faster | 1.74-4.28x faster |
| walking decoded JSON | `list_walk` | 1.59x faster | 2.37x faster | 1.08x slower | 1.38x faster |
| JSON encoding | `json_encode` | 2.60-3.76x faster | 3.81-6.05x faster | 1.50x faster to level | 1.26-2.44x faster |
| protobuf wire codec | `protobuf_codec` | 1.06-1.46x slower | 1.31x faster to 1.22x slower | 1.11-1.71x slower | 1.08x faster to 1.23x slower |
| regex matching | `regex_match` | 4.37-14.89x faster | 5.94-19.20x faster | level to 1.75x slower | 1.27x faster to 1.29x slower |
| gzip | `gzip_codec` | 1.24-1.62x faster | 2.01-2.10x faster | 1.89x faster to 1.63x slower | 3.08x faster to 1.25x slower |
| TLS 1.3 on loopback | `tls_bench` | 1.22-1.98x faster | 1.22-2.14x faster | 1.05-1.31x slower | 1.05-1.21x slower |
| HTTP head parsing | `http_head_read` | 2.19x faster | 3.46x faster | 1.82x slower | 1.15x slower |
| service logic | `event_ledger`, `catalog_workload`, `std_pipeline` | 1.21-1.71x faster | 1.21-2.15x faster | 1.12x faster to 1.32x slower | 1.41x faster to 1.32x slower |
| search index (BM25) | `search_index` | 1.03x faster to 1.04x slower | 1.22-1.23x faster | 1.14-1.26x slower | 1.03x faster to level |
| sorting | `generic_sort` | 4.26-6.08x faster | 6.08-8.02x faster | 2.09x faster to 1.36x slower | 2.98x faster to 1.03x slower |
| small hot maps | `map_update` | 1.62-3.75x faster | 2.07-5.30x faster | 1.44-2.24x faster | 1.94-2.77x faster |
| large maps of structs | `map_churn` | 1.73-1.79x faster | 2.60-2.88x faster | 1.65-2.52x faster | 2.47-4.06x faster |
| recursive enum tree | `ast_eval` | 1.34x slower | 1.26x slower | 1.08x faster | 1.14x faster |
| arithmetic loop | `tight_loop` | level | (LLVM replaces the loop) | level | (LLVM replaces the loop) |
| edit distance | `levenshtein` | 1.03x faster | 1.13x faster | 1.10x slower | level |
| substring search | `substring_search` | 2.33-11.69x faster | 2.33-11.63x faster | 1.56-8.17x faster | 1.56-8.13x faster |
| building strings | `string_build`, `string_buffer`, `csv_encode`, `path_clean_count` | 4.84x faster to 1.41x slower | 4.90x faster to 1.41x slower | level to 1.78x slower | level to 1.47x slower |
| closures | `closure_calls`, `closure_error` | 1.14-2.02x faster | 1.33-2.03x faster | 1.43x faster to 1.03x slower | 1.14-1.44x faster |
| reference cycles | `cyclic_graph`, `cyclic_graph_strong` | 1.67-5.66x slower | 1.28-5.70x slower | 1.45-2.40x slower | 1.11-2.42x slower |
| channels and parallel work | `chan_fanout`, `cpu_parallel_sync` | 1.16-2.15x faster | 1.05-2.42x faster | 1.12-21.56x faster | 24.21x faster to level |
| starting and switching tasks | `task_churn`, `task_pingpong`, `green_fanout`, `lock_sweep/spawn` | 2.97x faster to 1.68x slower | 2.41x faster to 1.63x slower | 3.86x faster to 1.03x slower | 4.83x faster to level |
| locks and metrics | `lock_sweep`, `metrics_contention` | 1.89-61.02x faster | 2.90-57.09x faster | 2.88-39.82x faster | 3.79-37.25x faster |
| reading small files | `lock_sweep/readfile` | 2.96x faster | 3.08x faster | 6.60x faster | 6.87x faster |

A range covers the benchmarks of its area. "Level" means within 2%.

### Compute and the standard library

| benchmark | args | Cranelift | LLVM | Go | Rust | Cranelift/Go | LLVM/Go | Cranelift/Rust | LLVM/Rust |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| event_ledger | `200000` | 58.5 | 50.4 | 98.6 | 52.9 | 0.59x | 0.51x | 1.11x | 0.95x |
| std_pipeline | `50000` | 51.5 | 41.0 | 88.0 | 57.8 | 0.59x | 0.47x | 0.89x | 0.71x |
| catalog_workload | `4000` | 3.3 | 3.3 | 4.0 | 2.5 | 0.82x | 0.82x | 1.32x | 1.32x |
| string_build | `2000000` | 27.3 | 24.1 | 42.2 | 23.5 | 0.65x | 0.57x | 1.16x | 1.03x |
| closure_error | `2000000` | 161.1 | 137.8 | 183.7 | 156.7 | 0.88x | 0.75x | 1.03x | 0.88x |
| tight_loop | `2000000000` | 355.4 | 10.3 | 354.2 | 355.7 | 1.00x | 0.03x | 1.00x | 0.03x |
| levenshtein | `80 350 650` | 1242.9 | 1135.5 | 1283.1 | 1125.5 | 0.97x | 0.88x | 1.10x | 1.01x |
| closure_calls | `50000000` | 29.7 | 29.6 | 60.0 | 42.6 | 0.49x | 0.49x | 0.70x | 0.69x |
| substring_search | `20000` | 18.9 | 19.0 | 220.9 | 154.5 | 0.09x | 0.09x | 0.12x | 0.12x |
| substring_search/absent | `500 long-absent` | 1.8 | 1.8 | 4.2 | 2.8 | 0.43x | 0.43x | 0.64x | 0.64x |
| string_buffer/build | `current build 100000 200 200` | 401.0 | 395.8 | 1941.0 | 268.9 | 0.21x | 0.20x | 1.49x | 1.47x |
| string_buffer/snapshot | `current snapshot 10000 200 200` | 282.8 | 281.5 | 200.2 | 284.7 | 1.41x | 1.41x | 0.99x | 0.99x |
| cyclic_graph | `10000000` | 207.7 | 159.3 | 124.3 | 143.3 | 1.67x | 1.28x | 1.45x | 1.11x |
| cyclic_graph_strong | `10000000` | 700.9 | 705.1 | 123.8 | 291.8 | 5.66x | 5.70x | 2.40x | 2.42x |
| csv_encode | `5000 400` | 214.0 | 146.9 | 298.6 | 128.9 | 0.72x | 0.49x | 1.66x | 1.14x |
| json_decode_shapes/small | `small 4 20000000` | 456.6 | 385.4 | 3874.8 | 1110.6 | 0.12x | 0.10x | 0.41x | 0.35x |
| json_decode_shapes/wide | `wide 32 3000000` | 458.0 | 355.4 | 3275.4 | 1522.6 | 0.14x | 0.11x | 0.30x | 0.23x |
| json_decode_shapes/nested | `nested 4 8000000` | 352.2 | 295.7 | 2388.1 | 809.7 | 0.15x | 0.12x | 0.43x | 0.37x |
| json_decode_shapes/list | `list 32 400000` | 317.4 | 279.9 | 2225.5 | 860.2 | 0.14x | 0.13x | 0.37x | 0.33x |
| json_decode_shapes/list_walk | `list_walk 32 5000` | 33.4 | 22.4 | 53.1 | 31.0 | 0.63x | 0.42x | 1.08x | 0.72x |
| json_decode_shapes/map | `map 32 300000` | 379.8 | 291.2 | 1091.8 | 585.5 | 0.35x | 0.27x | 0.65x | 0.50x |
| json_decode_shapes/float | `float 4 12000000` | 682.7 | 553.2 | 3611.0 | 961.4 | 0.19x | 0.15x | 0.71x | 0.58x |
| json_encode/writer | `writer 20000` | 55.5 | 23.8 | 144.1 | 58.1 | 0.39x | 0.17x | 0.96x | 0.41x |
| json_encode/dom | `dom 5000` | 58.9 | 47.3 | 180.0 | 59.8 | 0.33x | 0.26x | 0.98x | 0.79x |
| json_encode/value | `value 20000` | 38.3 | 25.2 | 144.0 | 57.4 | 0.27x | 0.17x | 0.67x | 0.44x |
| protobuf_codec/encode | `encode 500000` | 60.9 | 43.9 | 57.7 | 35.7 | 1.06x | 0.76x | 1.71x | 1.23x |
| protobuf_codec/decode | `decode 500000` | 94.8 | 79.0 | 64.8 | 85.1 | 1.46x | 1.22x | 1.11x | 0.93x |
| regex_match/logs | `logs 400` | 46.4 | 34.1 | 202.7 | 26.5 | 0.23x | 0.17x | 1.75x | 1.29x |
| regex_match/search | `search 800` | 14.7 | 11.4 | 218.9 | 14.5 | 0.07x | 0.05x | 1.01x | 0.79x |
| gzip_codec/encode | `encode 160` | 22.0 | 13.5 | 27.2 | 41.6 | 0.81x | 0.50x | 0.53x | 0.32x |
| gzip_codec/decode | `decode 600` | 21.2 | 16.3 | 34.3 | 13.0 | 0.62x | 0.48x | 1.63x | 1.25x |
| tls_bench/handshake | `handshake 200` | 48.4 | 44.8 | 95.8 | 36.9 | 0.51x | 0.47x | 1.31x | 1.21x |
| tls_bench/bulk | `bulk 256` | 53.0 | 53.0 | 64.4 | 50.6 | 0.82x | 0.82x | 1.05x | 1.05x |
| path_clean_count | `2000000` | 323.5 | 203.6 | 750.0 | 181.7 | 0.43x | 0.27x | 1.78x | 1.12x |
| map_update/string | `string 50000000 64` | 289.9 | 240.0 | 511.4 | 466.5 | 0.57x | 0.47x | 0.62x | 0.51x |
| map_update/string_1k | `string 5000000 1000` | 31.9 | 26.7 | 60.1 | 58.7 | 0.53x | 0.44x | 0.54x | 0.45x |
| map_update/string_100k | `string 5000000 100000` | 61.9 | 48.3 | 100.2 | 94.5 | 0.62x | 0.48x | 0.66x | 0.51x |
| map_update/bytes | `bytes 50000000 64` | 333.5 | 235.5 | 1249.0 | 481.5 | 0.27x | 0.19x | 0.69x | 0.49x |
| map_update/int | `int 100000000 64` | 321.5 | 260.2 | 677.9 | 721.6 | 0.47x | 0.38x | 0.45x | 0.36x |
| map_churn/int_struct | `int_struct 100000 20` | 119.8 | 79.8 | 207.5 | 197.2 | 0.58x | 0.38x | 0.61x | 0.40x |
| map_churn/string_struct | `string_struct 60000 16` | 76.4 | 47.5 | 136.6 | 192.8 | 0.56x | 0.35x | 0.40x | 0.25x |
| ast_eval | `12 800` | 119.5 | 112.6 | 89.4 | 128.8 | 1.34x | 1.26x | 0.93x | 0.87x |
| search_index/single | `single 40000 12000` | 351.0 | 297.0 | 361.8 | 306.9 | 0.97x | 0.82x | 1.14x | 0.97x |
| search_index/parallel | `parallel 25000 160000 16` | 258.1 | 203.5 | 249.3 | 204.7 | 1.04x | 0.82x | 1.26x | 0.99x |
| generic_sort/int | `current random int 100000 30` | 84.6 | 64.1 | 514.3 | 62.1 | 0.16x | 0.12x | 1.36x | 1.03x |
| generic_sort/string | `current random string 100000 30` | 154.2 | 108.1 | 657.5 | 322.1 | 0.23x | 0.16x | 0.48x | 0.34x |
| http_head_read | `1000000` | 230.9 | 146.1 | 504.9 | 127.0 | 0.46x | 0.29x | 1.82x | 1.15x |

The hash kernels hash 256 MB. This table leaves out the time to build the
input, which the `none` mode measures (81.9 ms for Cranelift, 78.7 for LLVM,
78.1 for Go and 77.7 for Rust). That makes the short crc32 row noisy.

| kernel | Cranelift | LLVM | Go | Rust | Cranelift/Go | LLVM/Go | Cranelift/Rust | LLVM/Rust |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| sha256 | 109.2 | 110.6 | 98.5 | 99.9 | 1.11x | 1.12x | 1.09x | 1.11x |
| sha512 | 246.6 | 249.6 | 192.3 | 218.8 | 1.28x | 1.30x | 1.13x | 1.14x |
| fnv1a | 236.0 | 190.8 | 192.6 | 190.8 | 1.23x | 0.99x | 1.24x | 1.00x |
| crc32 | 11.9 | 14.3 | 9.9 | 6.5 | 1.20x | 1.44x | 1.83x | 2.20x |

### Concurrency

| benchmark | args | Cranelift | LLVM | Go | Rust | Cranelift/Go | LLVM/Go | Cranelift/Rust | LLVM/Rust |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| chan_fanout | `1000000` | 22.8 | 20.3 | 49.1 | 491.5 | 0.46x | 0.41x | 0.05x | 0.04x |
| task_churn | `200000` | 609.3 | 486.9 | 675.7 | 2353.1 | 0.90x | 0.72x | 0.26x | 0.21x |
| task_pingpong | `2000000` | 296.9 | 246.9 | 316.7 | 520.7 | 0.94x | 0.78x | 0.57x | 0.47x |
| green_fanout | `2000000` | 410.1 | 398.4 | 244.8 | 397.5 | 1.68x | 1.63x | 1.03x | 1.00x |
| cpu_parallel_sync | `200 1000000` | 649.6 | 716.6 | 751.6 | 725.7 | 0.86x | 0.95x | 0.90x | 0.99x |
| lock_sweep/log | `log 16 100000000` | 21.2 | 11.8 | 40.1 | 3.9 | 0.53x | 0.29x | (a) | (a) |
| lock_sweep/spawn | `spawn 16 1600000` | 29.3 | 36.1 | 87.1 | 100.6 | 0.34x | 0.41x | 0.29x | 0.36x |
| lock_sweep/labels | `labels 16 1600000` | 21.4 | 16.7 | 58.7 | 83.6 | 0.36x | 0.28x | 0.26x | 0.20x |
| lock_sweep/breaker | `breaker 16 50000000` | 19.1 | 12.4 | 61.1 | 55.1 | 0.31x | 0.20x | 0.35x | 0.23x |
| lock_sweep/readfile | `readfile 16 200000` | 34.0 | 32.7 | 100.6 | 224.5 | 0.34x | 0.33x | 0.15x | 0.15x |
| metrics_contention/counter (b) | `3 4000000 16 counter` | 8.7 | 9.3 | 530.9 | 346.4 | 0.02x | 0.02x | 0.03x | 0.03x |
| metrics_contention/histogram (b) | `3 4000000 16 histogram` | 21.5 | 18.0 | 677.7 | 523.5 | 0.03x | 0.03x | 0.04x | 0.03x |
| metrics_contention/labels | `3 1000000 16 labels` | 40.6 | 37.2 | 107.7 | 141.1 | 0.38x | 0.35x | 0.29x | 0.26x |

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
| string_build | 27.3 | 24.1 | 50.2 | 22.8 | 0.54x | 0.48x | 1.20x | 1.06x |
| tight_loop | 355.4 | 10.3 | 351.9 | - | 1.01x | 0.03x | - | - |
| spectral_norm | 291.3 | 183.0 | 124.5 | - | 2.34x | 1.47x | - | - |
| fannkuch_redux | 167.0 | 154.3 | 143.3 | - | 1.17x | 1.08x | - | - |
| mandelbrot | 636.7 | 586.5 | 565.2 | - | 1.13x | 1.04x | - | - |
| binary_trees | 153.1 | 121.4 | 135.7 | - | 1.13x | 0.89x | - | - |
| levenshtein | 1242.9 | 1135.5 | 1944.8 | - | 0.64x | 0.58x | - | - |
| closure_calls | 29.7 | 29.6 | 39.2 | 39.7 | 0.76x | 0.76x | 0.75x | 0.75x |
| substring_search | 18.9 | 19.0 | 522.5 | 858.7 | 0.04x | 0.04x | 0.02x | 0.02x |
| substring_search/absent | 1.8 | 1.8 | 6.7 | 10.5 | 0.27x | 0.27x | 0.17x | 0.17x |
| hash_kernels/fnv1a | 317.9 | 269.5 | 268.9 | - | 1.18x | 1.00x | - | - |
| hash_kernels/crc32 | 93.8 | 93.0 | 156.5 | - | 0.60x | 0.59x | - | - |
| string_buffer/build | 401.0 | 395.8 | - | 510.7 | - | - | 0.79x | 0.78x |
| string_buffer/snapshot | 282.8 | 281.5 | - | 387.6 | - | - | 0.73x | 0.73x |
| cyclic_graph | 207.7 | 159.3 | 3.5 | 135.2 | (c) | (c) | 1.54x | 1.18x |
| csv_encode | 214.0 | 146.9 | 113.5 | 193.9 | 1.89x | 1.29x | 1.10x | 0.76x |
| path_clean_count | 323.5 | 203.6 | 215.5 | - | 1.50x | 0.94x | - | - |
| map_update/string | 289.9 | 240.0 | 487.5 | 376.0 | 0.59x | 0.49x | 0.77x | 0.64x |
| map_update/string_1k | 31.9 | 26.7 | 53.1 | 52.9 | 0.60x | 0.50x | 0.60x | 0.50x |
| map_update/string_100k | 61.9 | 48.3 | 102.0 | 98.8 | 0.61x | 0.47x | 0.63x | 0.49x |
| map_update/bytes | 333.5 | 235.5 | 486.5 | 412.8 | 0.69x | 0.48x | 0.81x | 0.57x |
| map_update/int | 321.5 | 260.2 | 233.9 | 247.3 | 1.37x | 1.11x | 1.30x | 1.05x |
| search_index/single | 351.0 | 297.0 | - | 300.5 | - | - | 1.17x | 0.99x |
| search_index/parallel | 258.1 | 203.5 | - | 201.5 | - | - | 1.28x | 1.01x |
| generic_sort/int | 84.6 | 64.1 | 266.8 | 164.4 | 0.32x | 0.24x | 0.51x | 0.39x |
| generic_sort/string | 154.2 | 108.1 | 452.4 | 309.3 | 0.34x | 0.24x | 0.50x | 0.35x |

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
| tight_loop | `2000000000` | 355.4 | 10.3 | 384.8 | 0.92x | 0.03x |
| map_update/string_100k | `string 5000000 100000` | 61.9 | 48.3 | 64.6 | 0.96x | 0.75x |
| json_encode/writer | `writer 20000` | 55.5 | 23.8 | 28.7 | 1.93x | 0.83x |
| map_churn/string_struct | `string_struct 60000 16` | 76.4 | 47.5 | 50.9 | 1.50x | 0.93x |
| ast_eval | `12 800` | 119.5 | 112.6 | 114.7 | 1.04x | 0.98x |
| mandelbrot | `4000` | 636.7 | 586.5 | 585.7 | 1.09x | 1.00x |
| map_update/string_1k | `string 5000000 1000` | 31.9 | 26.7 | 26.7 | 1.19x | 1.00x |
| map_update/string | `string 50000000 64` | 289.9 | 240.0 | 237.8 | 1.22x | 1.01x |
| spectral_norm | `2500` | 291.3 | 183.0 | 181.0 | 1.61x | 1.01x |
| nbody_array (d) | `5000000` | 176.7 | 114.4 | 113.2 | 1.56x | 1.01x |
| fannkuch_redux | `10` | 167.0 | 154.3 | 142.0 | 1.18x | 1.09x |
| search_index/parallel (e) | `parallel 25000 160000 16` | 258.1 | 203.5 | 184.8 | 1.40x | 1.10x |
| map_update/int | `int 100000000 64` | 321.5 | 260.2 | 228.4 | 1.41x | 1.14x |
| search_index/single | `single 40000 12000` | 351.0 | 297.0 | 252.5 | 1.39x | 1.18x |
| levenshtein | `80 350 650` | 1242.9 | 1135.5 | 888.8 | 1.40x | 1.28x |
| map_churn/int_struct | `int_struct 100000 20` | 119.8 | 79.8 | 57.4 | 2.09x | 1.39x |
| binary_trees | `16` | 153.1 | 121.4 | 73.6 | 2.08x | 1.65x |
| nbody | `5000000` | 189.3 | 201.1 | 113.2 | 1.67x | 1.78x |

(d) `nbody_array` is the simulation of `nbody` in Pith with
[fixed-size arrays](../docs/arrays.md), which is how Blood's port stores the
bodies. Both rows show the time of that one port. The standard 16-row mean
leaves this row out.

(e) Blood's parallel `search_index` run time swings between about 185 and 206 ms
across sweeps.

Over the 16 rows without `tight_loop` and `nbody_array`, the LLVM build takes
1.10 times as long as Blood (geometric mean, down from 1.17x on 2026-12-30),
and the Cranelift build 1.41 times. Using `nbody_array` in place of `nbody`
puts the LLVM build at 1.06 times Blood. On the 16 standard rows:

- The LLVM build is faster than Blood on `map_update/string_100k`,
  `json_encode/writer`, `map_churn/string_struct` and `ast_eval`. It is within
  1% of Blood on `mandelbrot`, `map_update/string_1k`, `map_update/string` and
  `spectral_norm`, and takes 9% to 14% longer on `fannkuch_redux`,
  `search_index/parallel` and `map_update/int`.
- The Cranelift build beats Blood on `map_update/string_100k` (0.96x) and stays
  within 4% on `ast_eval`, trailing on the remaining 14 rows.
- `nbody` with dynamic lists (1.78x) and `binary_trees` (1.65x) are Pith's
  largest gaps with LLVM. `map_churn/int_struct` dropped from 2.17x to 1.39x
  after inline struct values in maps landed (`#1695`, `#1700`), and
  `map_churn/string_struct` moved from 1.64x slower to 0.93x (faster than Blood).

These gaps have known causes:

- `map_churn/int_struct`: Pith stores eligible immutable struct values inline in
  a contiguous dense array indexed by a 5-byte/slot Swiss index
  ([docs/history/performance-log.md](../docs/history/performance-log.md#2026-12-30-inline-struct-values-in-maps)).
  That eliminates heap boxing and cuts `int_struct` wall time by 36% with LLVM
  (and `string_struct` by 42%, ahead of Blood), but Blood keeps the key and
  value together in one hash slot, whereas Pith's index-plus-dense-array split
  takes a second cache access when random lookups miss L2.
- `binary_trees`: a node in Blood's program is a box with one owner and two
  optional boxes in it. In Pith it is a counted object: a tag and two pointers
  after a 32-byte header.
- `nbody`: Blood's port keeps the bodies in a struct with one array of five
  elements for each coordinate, and its compiler asks LLVM to unroll a loop over a
  whole array of at most 64 elements. The Pith program uses lists, whose length is
  only known when it runs. With arrays, `nbody_array` takes as long as Blood's
  port with LLVM (114.4 vs 113.2 ms), because Pith asks LLVM to unroll a loop
  over an array of up to 16 elements. Cranelift does not unroll these loops. The
  Rust port, which uses vectors, takes 113.9 to 114.1 ms.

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

`bench/tools_bench.py` times the programs in `tools/` against Blood 0.0.25's own
versions and the usual tools, in milliseconds (medians of 7 rounds). Each row
checks that the outputs match. `pjq` and `pawk` cover filters, projections and
totals, and `jq`, `bjq`, `gawk` and `bawk2` are whole languages.

| workload | Cranelift | LLVM | bgrep | rg | grep |
|---|---:|---:|---:|---:|---:|
| std/ literal -l | 2.18 | 2.18 | 1.24 | 3.50 | 2.53 |
| std/ literal -n | 2.17 | 2.11 | 1.51 | 3.45 | 3.94 |
| /usr/include literal -l | 31.91 | 31.95 | 24.99 | 26.88 | 173.05 |
| /usr/include literal -i -l | 31.90 | 31.25 | 24.94 | 31.44 | 193.90 |
| /usr/include regex -l | 32.36 | 31.39 | 25.59 | 29.54 | 331.42 |
| log literal -c (1 worker) | 8.32 | 7.99 | 8.69 | 9.51 | 24.38 |
| log literal -c | 3.66 | 3.64 | 3.58 | 9.25 | 24.27 |
| log literal lines | 4.09 | 3.94 | 4.48 | 10.49 | 24.24 |
| log literal -i -c | 3.75 | 4.00 | 3.74 | 12.33 | 26.11 |
| log regex -c, ERROR\|WARN | 4.79 | 4.83 | 5.05 | 23.42 | 20.91 |
| log regex -c, ERROR.*500 | 7.26 | 6.68 | 6.86 | 22.15 | 36.60 |

| workload | Cranelift | LLVM | bjq | jq |
|---|---:|---:|---:|---:|
| extract -r | 62.25 | 43.34 | 43.07 | 525.66 |
| project -c | 78.70 | 56.41 | 53.92 | 726.27 |
| count | 54.76 | 39.84 | 267.15 | 525.38 |
| sum | 62.01 | 44.19 | 309.04 | 560.18 |
| sum (8 workers) | 24.57 | 22.54 | 309.93 | 562.70 |
| array extract -r | 15.26 | 11.39 | 10.34 | 128.74 |

| workload | Cranelift | LLVM | bawk2 | gawk |
|---|---:|---:|---:|---:|
| filter, count | 18.09 | 11.84 | 24.24 | 68.65 |
| filter, sum | 20.21 | 13.61 | 26.57 | 79.04 |
| filter, sum (8 workers) | 10.69 | 9.98 | 26.41 | 80.31 |
| filter, print | 24.28 | 16.74 | 28.47 | 85.26 |
| filter, sum, gsub | 23.80 | 15.52 | 57.98 | 150.38 |
| filter, sum, gsub (8 workers) | 11.52 | 10.14 | 56.36 | 152.90 |

| workload | Cranelift | LLVM | bfd | fd | find |
|---|---:|---:|---:|---:|---:|
| std/ all files | 0.57 | 0.54 | 0.61 | 4.14 | 0.48 |
| /usr/include .h files | 5.65 | 5.56 | 4.16 | 9.91 | 17.92 |
| /usr/include name has socket | 4.39 | 4.38 | 3.90 | 8.24 | 16.95 |
| /usr/include depth 2 | 1.99 | 1.97 | 1.60 | 5.89 | 3.26 |
| /usr/include directories | 4.44 | 4.50 | 3.81 | 9.33 | 14.29 |
| /usr/include .h files (1 worker) | 15.22 | 14.44 | 10.14 | 29.66 | 18.27 |

| workload | Cranelift | LLVM | bdu | du |
|---|---:|---:|---:|---:|
| /usr/share/doc -sb | 2.37 | 2.46 | 2.22 | 6.82 |
| std/ -sb | 0.57 | 0.59 | 0.91 | 0.47 |
| /usr/include -sb | 6.61 | 6.44 | 15.40 | 36.52 |
| /usr/include -b -d 1 | 6.54 | 6.62 | 14.85 | 36.98 |
| /usr/include -sb (1 worker) | 40.48 | 38.90 | 37.59 | 38.46 |

Across all 34 tool rows, Pith LLVM is faster than Blood's tools on 17 of 34
(1.42x faster on average, geometric mean), faster than Rust (`rg`, `fd`) on 15
of 17 (2.09x faster), and faster than the GNU/C tools on 31 of 34 (4.76x
faster):

- `pawk` is faster than Blood's `bawk2` (1.7 to 5.6x with LLVM) and `gawk`
  (5.1 to 15.1x) on every row.
- `pjq` is faster than `bjq` on totals (6.7x on `count` and 7.0x on `sum` with
  one worker, 13.8x with 8 workers under LLVM) and 11.3 to 25.0x faster than
  `jq`. When printing records, LLVM trails `bjq` by 1% (`extract -r`) to 10%
  (`array extract -r`).
- `pgrep` matches or beats `bgrep` on five of six 100 MB log rows (7.99 vs
  8.69 ms with one worker, 3.64 vs 3.58 ms on literal `-c`, 3.94 vs 4.48 ms on
  literal lines, 4.83 vs 5.05 ms on `ERROR|WARN`, 6.68 vs 6.86 ms on
  `ERROR.*500`) and is 2.5 to 4.9x faster than `rg` there, while reading in
  256 KiB `pread(2)` blocks instead of `mmap`. In `/usr/include` and `std/`,
  `bgrep` is 1.2 to 1.8x faster.
- `pdu` is 2.2 to 2.4x faster than `bdu` and 5.6 to 5.7x faster than `du` in
  `/usr/include` with several workers, and within a few percent of both with
  one.
- `pfd` is 1.8 to 7.7x faster than `fd` on every row and faster than `bfd` in
  `std/`, while trailing `bfd` by 12% to 42% in `/usr/include`.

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
6 seconds, from 2026-12-31 at `ea093d51`. Requests per second:

| conns | Cranelift | LLVM | net/http | min go | fasthttp | hyper | rustmin |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 32 | 1.27M | 1.19M | 747k | 1.34M | 1.33M | 1.10M | 1.07M |
| 128 | 1.95M | 1.96M | 767k | 2.17M | 2.16M | 1.47M | 1.54M |
| 256 | 1.99M | 2.13M | 978k | 2.20M | 2.17M | 1.74M | 1.82M |
| 1024 | 1.95M | 2.07M | 1.14M | 2.22M | 2.15M | 2.21M | 2.26M |

p99 latency in microseconds:

| conns | Cranelift | LLVM | net/http | min go | fasthttp | hyper | rustmin |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 32 | 48 | 47 | 302 | 315 | 316 | 81 | 65 |
| 128 | 99 | 99 | 1420 | 438 | 434 | 154 | 143 |
| 256 | 192 | 188 | 1970 | 716 | 751 | 274 | 261 |
| 1024 | 734 | 709 | 4120 | 1380 | 1740 | 1010 | 940 |

Pith LLVM serves 1.60 to 2.56 times the requests of `net/http`, beats `hyper`
at 32, 128 and 256 connections (by 9%, 34% and 22%), sits within 2% to 11% of
`fasthttp`, and posts the lowest p99 of all seven servers at every connection
count. At 1024 connections, `hyper` and `rustmin` handle 7% to 9% more requests
than Pith LLVM.

### Catalog service (2026-12-31 sweep)

`bench/catalog_server_rust` is an axum counterpart to the Go catalog server,
checked endpoint by endpoint against it. The client makes one request per
connection, so connection setup dominates. Each cell is the median over three
runs per arm at `ea093d51`, with the servers on CCD 0 (16 workers) and the
client on CCD 1:

| endpoint | Cranelift p50 | LLVM p50 | Go p50 | Rust p50 | Cranelift p99 | LLVM p99 | Go p99 | Rust p99 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `GET /profile` | 128 us | 126 us | 114 us | 128 us | 198 us | 232 us | 231 us | 226 us |
| `GET /search` hot | 132 us | 127 us | 114 us | 125 us | 209 us | 208 us | 269 us | 216 us |
| `GET /search` wide | 126 us | 126 us | 109 us | 124 us | 201 us | 201 us | 199 us | 196 us |
| `POST /batch-score` | 128 us | 126 us | 111 us | 125 us | 204 us | 220 us | 209 us | 216 us |

Pith trails Go by 11% to 16% on p50 and sits within 2 us of Rust `axum` across
all four endpoints.

### zstd

Pith's own codec (`std.compress.zstd_pure`) against klauspost/compress and
ruzstd, on one core, in MB/s. Each cell is the median of 5 runs from
2026-12-31, at `ea093d51`.

| decode | Cranelift | LLVM | klauspost (Go) | ruzstd (Rust) | libzstd level 3 |
|---|---:|---:|---:|---:|---:|
| prose 292 KB | 423 | 487 | 1948 | 381 | 1797 |
| source 585 KB | 546 | 620 | 2395 | 480 | 2216 |
| json 500 KB | 1613 | 2315 | 5442 | 1223 | 5737 |

| encode | Cranelift | LLVM | klauspost (Go) | ruzstd (Rust) | libzstd level 3 |
|---|---:|---:|---:|---:|---:|
| prose 292 KB | 98 | 141 | 235 | 101 | 336 |
| source 585 KB | 130 | 191 | 329 | 139 | 448 |
| json 500 KB | 365 | 564 | 970 | 313 | 1625 |

Compare encoders together with the size of what they write. Pith's frames are
107 to 119% of the size of libzstd's, and ruzstd's are 134 to 149%, because it
only has its fastest level.

### gRPC

`bench/grpc/run.sh` makes unary calls to one grpc-go server. The server runs on
one half of the machine and the clients on the other, with 16 workers each.
Each cell is the median of 5 rotated runs from 2026-12-31, at `ea093d51`, in
calls per second.

| payload | concurrency | Cranelift | LLVM | Go | Rust | p99 us: Cranelift | LLVM | Go | Rust |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 16 B | 1 | 38.1k | 38.4k | 36.4k | 30.4k | 35 | 35 | 56 | 46 |
| 1024 B | 1 | 39.4k | 38.0k | 36.1k | 27.6k | 39 | 39 | 65 | 52 |
| 16 B | 8 | 120.5k | 124.2k | 116.0k | 94.0k | 160 | 162 | 180 | 180 |
| 1024 B | 8 | 106.4k | 109.3k | 104.0k | 74.3k | 181 | 178 | 196 | 203 |

Pith LLVM makes 5% to 7% more calls than grpc-go and 26% to 47% more than
tonic, with lower p99 than both on every row.

### Compile time and program size

Cold builds of a few programs, in a median of 5, from 2026-12-31 at `ea093d51`.
The LLVM column includes the time of the LLVM tools, which run in parallel.

| program | Cranelift | LLVM | Blood | size, Cranelift | size, LLVM |
|---|---:|---:|---:|---:|---:|
| hello | 0.04 s | 0.07 s | - | 604 KB | 601 KB |
| `spectral_norm` | 0.05 s | 0.10 s | 0.31 s | 645 KB | 638 KB |
| `map_update` | 0.04 s | 0.10 s | 0.34 s | 642 KB | 638 KB |
| `json_encode` | 0.11 s | 0.36 s | 0.39 s | 778 KB | 740 KB |
| `search_index` | 0.09 s | 0.23 s | 0.53 s | 807 KB | 783 KB |
| `tools/pgrep` | 0.25 s | 0.61 s | - | 1458 KB | 1335 KB |
| `bench/http_server` | 0.41 s | 0.72 s | - | 1801 KB | 1566 KB |
| `examples/gateway` | 3.03 s | 3.02 s | - | 8679 KB | 6326 KB |
| the compiler | 3.45 s | 5.18 s | - | 11950 KB | 9969 KB |

Every build compiled a source that Blood's build store had not seen. `pith`
rebuilds the whole program each time.

### API gateway (2026-12-31)

Medians of 3 rotated runs of 8 seconds at `ea093d51`. Successful requests per second:

Plain forwarding:

| conns | Cranelift | LLVM | Go | Rust | p99: Cranelift | LLVM | Go | Rust | peak memory: Cranelift | LLVM | Go | Rust |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 64 | 664k | 707k | 268k | 570k | 0.17 ms | 0.16 ms | 0.96 ms | 0.20 ms | 12.3 MB | 12.7 MB | 22.0 MB | 12.5 MB |
| 256 | 674k | 736k | 385k | 750k | 0.57 ms | 0.52 ms | 4.26 ms | 0.56 ms | 17.7 MB | 17.4 MB | 39.4 MB | 23.3 MB |
| 1024 | 638k | 695k | 338k | 870k | 2.27 ms | 2.00 ms | 21.1 ms | 2.37 ms | 39.9 MB | 37.9 MB | 98.9 MB | 61.6 MB |

With an ES256 token:

| conns | Cranelift | LLVM | Go | Rust | p99: Cranelift | LLVM | Go | Rust | peak memory: Cranelift | LLVM | Go | Rust |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 64 | 208k | 218k | 88k | 230k | 0.55 ms | 0.53 ms | 3.49 ms | 0.64 ms | 16.4 MB | 16.6 MB | 23.8 MB | 11.8 MB |
| 256 | 211k | 221k | 155k | 241k | 1.93 ms | 2.00 ms | 6.53 ms | 1.92 ms | 18.4 MB | 18.2 MB | 39.5 MB | 20.9 MB |
| 1024 | 202k | 212k | 147k | 243k | 7.66 ms | 6.82 ms | 19.6 ms | 9.66 ms | 39.5 MB | 39.4 MB | 107.0 MB | 49.2 MB |

With one backend killed a third of the way through:

| conns | Cranelift | LLVM | Go | Rust | p99: Cranelift | LLVM | Go | Rust | peak memory: Cranelift | LLVM | Go | Rust |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 64 | 524k | 539k | 263k | 517k | 0.24 ms | 0.22 ms | 0.85 ms | 0.29 ms | 12.8 MB | 12.4 MB | 23.3 MB | 13.6 MB |
| 256 | 534k | 549k | 377k | 557k | 0.74 ms | 0.68 ms | 4.04 ms | 0.70 ms | 20.4 MB | 19.8 MB | 38.5 MB | 26.6 MB |
| 1024 | 511k | 527k | 336k | 572k | 2.87 ms | 2.82 ms | 21.1 ms | 18.9 ms | 45.3 MB | 44.2 MB | 98.3 MB | 88.5 MB |

No run lost a request. Pith LLVM forwards 1.9 to 2.6 times the plain requests
of Go, beats `hyper` by 24% at 64 connections, sits within 2% of `hyper` at 256
(736k vs 750k), and trails `hyper` by 20% at 1024 connections (with lower p99
and 38% less memory). Most of the time with a token goes to checking its ES256
signature, where Pith LLVM stays within 5% to 13% of `hyper` with lower p99 at
64 and 1024 connections (6.82 vs 9.66 ms at 1024). With a backend killed at
1024 connections, Pith's p99 is 2.82 ms and `hyper`'s is 18.9 ms.


### Pipelined RESP2 KV cache (2026-12-31)

Medians of 3 rotated runs of 5 seconds at `ea093d51` (65,536 entries max, 100,000 keys, 64-byte values, zero errors):

| profile (`pipe:conns`) | Cranelift ops/s | LLVM ops/s | Go ops/s | Rust ops/s | Cranelift p99 us | LLVM p99 us | Go p99 us | Rust p99 us | Cranelift rss MB | LLVM rss MB | Go rss MB | Rust rss MB |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `1:32` | 1.05M | 1.02M | 1.03M | 0.97M | 98.9 | 67.3 | 97.5 | 125.6 | 27.3 | 26.9 | 32.7 | 21.0 |
| `1:128` | 2.08M | 2.08M | 2.09M | 1.51M | 146.6 | 142.9 | 156.6 | 200.8 | 28.9 | 29.0 | 39.7 | 22.2 |
| `1:256` | 2.18M | 2.20M | 2.33M | 1.78M | 240.6 | 242.0 | 224.9 | 309.9 | 31.3 | 31.3 | 47.5 | 23.9 |
| `16:32` | 13.55M | 12.63M | 15.39M | 15.05M | 73.9 | 79.6 | 105.9 | 165.6 | 29.2 | 28.8 | 36.8 | 21.1 |
| `16:128` | 21.12M | 23.24M | 27.57M | 20.64M | 562.3 | 482.0 | 233.4 | 237.3 | 36.2 | 36.4 | 42.0 | 22.5 |

- With one request at a time, Pith matches Go at 32 and 128 connections (with
  Cranelift slightly ahead at 32 and LLVM posting the lowest p99), sits 6%
  behind Go at 256, and beats `tokio` by 5% to 38%.
- In batches of 16, Go is ahead: Pith does 82% to 88% of Go's rate at 32
  connections (with lower p99 than both Go and Rust) and 84% with LLVM at 128
  (13% ahead of `tokio`; Cranelift is also ahead of `tokio`). Each lookup still
  counts the shard's lock and its struct up and down with atomic instructions,
  and with these keys 9% of the traffic goes to one shard.
- Pith's rate at `16:32` varies across runs, while Go and Rust stay within 1%.
- Pith uses 13% to 34% less memory than Go, and `tokio` uses the least.

### Where Pith stands

Across the cross-language suite (`bench/compare.sh`, leaving out
`hash_kernels/none`, `nbody_array`, `tight_loop` for LLVM, and `cyclic_graph`
against C):

- **Go:** Cranelift is faster on 51 of 64 rows (geometric mean 0.47x time,
  2.12x faster); LLVM is faster on 54 of 63 (0.38x time, 2.61x faster).
- **Rust:** Cranelift is faster on 36 of 65 rows (0.70x time, 1.43x faster);
  LLVM is faster on 42 of 64 (0.58x time, 1.74x faster).
- **C:** Cranelift is faster on 12 of 21 rows (0.69x time, 1.45x faster); LLVM
  is faster on 14 of 20 (0.56x time, 1.80x faster).
- **C++:** Cranelift is faster on 11 of 17 rows (0.63x time, 1.59x faster);
  LLVM is faster on 13 of 17 (0.53x time, 1.89x faster).
- **Blood:** Cranelift is faster on 1 of 16 standard rows (1.41x time); LLVM
  is faster on 4 of 16 (1.10x time, or 1.06x using `nbody_array`).

Combining every suite in this sweep (compute/stdlib, network servers, CLI tools
and pure zstd): Pith LLVM is faster than Go on 71 of 95 rows (1.94x faster on
average), faster than Rust on 77 of 113 (1.59x faster), faster than Blood on 21
of 50 (1.23x faster), faster than C/GNU tools on 45 of 60 (2.65x faster), and
faster than C++ on 13 of 17 (1.89x faster).

Over 69 rows of `compare.sh` (including `nbody_array`, excluding `tight_loop`
and `hash_kernels/none`), the LLVM build is more than 3% faster than Cranelift
on 53 rows and takes 18% less time on average (0.82x). It is more than 3%
slower on 4 rows: `lock_sweep/spawn` (which splits bimodally between 26 and
36 ms across runs), `cpu_parallel_sync` (10%), `metrics_contention/counter`
(7%, on a 9 ms row), and `nbody` (6%).

Pith is slowest compared with the others on these:

- Reference cycles that leak (`cyclic_graph_strong`), at 5.7 times Go's time and
  2.4 times Rust's.
- Starting many tasks from the main thread against Go (`green_fanout`, 1.6 to
  1.7 times). The main thread is not a worker, so its tasks go through the
  shared queue.
- Protobuf decoding (1.22 to 1.46x), copies of a growing buffer
  (`string_buffer/snapshot`, 1.41x) and recursive enums (`ast_eval`, 1.26 to
  1.34x) against Go.
- `string_buffer/build` (1.47x), `regex_match/logs` (1.29x),
  `gzip_codec/decode` (1.25x), and `protobuf_codec/encode` (1.23x) against Rust
  with LLVM (1.49 to 1.75x with Cranelift).
- `binary_trees` (1.65x), `nbody` with dynamic lists (1.78x; fixed by
  `nbody_array` at 1.01x), `map_churn/int_struct` (1.39x) and `levenshtein`
  (1.28x) against Blood.
- Pure-Pith zstd against `klauspost` (Go) and `libzstd` (2.3 to 4.0x slower on
  decode, 1.7x slower on encode vs Go, though faster than Rust `ruzstd` on
  every row).
- KV traffic in batches of 16 against Go (16% to 18% behind with LLVM), the API
  gateway against `hyper` at 1024 connections (20% behind on plain throughput,
  with lower p99 and 38% less memory), and `pfd` / `pgrep` directory walks in
  `/usr/include` against Blood's tools.

### Changes since 2026-12-30

These compare `ea093d51` with [the 2026-12-30 sweep](#the-full-suite-2026-12-30)
(`f105715d`) for compute and tools, and with `81b37144` for servers. Times are
in milliseconds unless noted.

The largest gains:

| row | Cranelift | LLVM | why |
|---|---:|---:|---|
| `map_churn/string_struct` | 104.5 to 76.4 | 81.3 to 47.5 | inline struct values in maps (`#1695`, `#1700`), moving LLVM ahead of Blood (0.93x) |
| `map_churn/int_struct` | 162.5 to 119.8 | 124.0 to 79.8 | the same, cutting LLVM's gap to Blood from 2.17x to 1.39x |
| `pgrep` 100 MB log (multi-worker) | 11.21 to 3.66 | 11.44 to 3.64 | `fs.read` and chunked `pread` updates (`#1693`, `#1696`), matching `bgrep` (3.58 ms) |
| `string_build` | 29.0 to 27.3 | 27.6 to 24.1 | runtime string appends moved to Pith (`#1705`) |
| `csv_encode` | 208.3 to 214.0 | 173.3 to 146.9 | 32-byte LLVM loop alignment (`#1686`) |
| `path_clean_count` | 327.4 to 323.5 | 225.8 to 203.6 | 32-byte LLVM loop alignment (`#1686`), putting LLVM ahead of C (0.94x) |
| `closure_error` | 179.9 to 161.1 | 161.8 to 137.8 | runtime and compiler cleanups (`#1688`-`#1705`), putting LLVM ahead of Rust (0.88x) |
| `kv_sweep` (`16:128`, vs `81b37144`) | 20.64M to 21.12M ops/s | 21.56M to 23.24M ops/s | runtime and string cleanups (`#1705`), moving both backends ahead of `tokio` |
| `gateway` plain (64 / 256 conns, vs `81b37144`) | 635k / 681k to 664k / 674k req/s | 632k / 718k to 707k / 736k req/s | HTTP and runtime improvements since Dec 27 |
| `zstd` prose / json decode (vs `81b37144`) | 397 / 1588 to 423 / 1613 MB/s | 462 / 2146 to 487 / 2315 MB/s | LLVM loop alignment and codegen cleanups |

Slower than `f105715d`:

| row | Cranelift | LLVM | why |
|---|---:|---:|---|
| `json_encode/writer` | 41.5 to 55.5 | 23.9 to 23.8 | `ByteBuffer` moved to Pith (`#1689`); LLVM inlines the helpers while Cranelift keeps the calls |
| `json_encode/value` | 30.6 to 38.3 | 26.2 to 25.2 | the same |
| `json_decode_shapes/small` | 450.3 to 456.6 | 350.9 to 385.4 | wider LLVM TBAA on raw pointer loads (`#1706`) for memory-model soundness |
| cold compile time (`pith_main`, vs `de0689d3`) | 2.91 s to 3.45 s | 4.15 s to 5.18 s | more standard library and runtime code compiled in Pith (`ByteBuffer`, lists, strings, inline maps, UDP) |

Short rows of a few milliseconds (`catalog_workload`, `substring_search/absent`)
moved up by 0.3 to 0.6 ms across Go and Rust too, reflecting process startup
variation rather than a Pith regression.

## The full suite (2026-12-30)

This sweep ran Pith with both of its backends against Go, Rust, C, C++ and
Blood at `f105715d`, before inline struct values in maps (`#1695`), whole-file
`fs.read` (`#1693`), `ByteBuffer` in Pith (`#1689`) and 32-byte LLVM loop
alignment (`#1686`). The HTTP, zstd, gRPC, gateway, KV cache and compile-time
tables remained at 2026-12-27 during this sweep and are archived in the
2026-12-27 section below.

### Setup

- The machine is a Ryzen 9 9950X. Each program is pinned to one half of it
  (CPUs 0-7 and 16-23) and gets 16 workers.
- Versions: Pith at `f105715d` with Cranelift 0.130 and LLVM 23.1.5, Go 1.27.5,
  Rust 1.100.1, GCC 16.2.1 and Blood 0.0.25.
- `pith build` runs with its defaults, so the programs work on any x86-64 CPU.
  Blood builds with `--release` for `x86-64-v3`, Rust with `-O`, and C and C++
  with `-O2`.
- Each time is a median of 5 rounds in milliseconds, process start included.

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

Hash kernels (256 MB, input generation subtracted: 82.4 ms Cranelift, 79.5 LLVM, 80.5 Go, 78.7 Rust):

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
| metrics_contention/counter | `3 4000000 16 counter` | 8.2 | 7.1 | 550.2 | 343.7 | 0.01x | 0.01x | 0.02x | 0.02x |
| metrics_contention/histogram | `3 4000000 16 histogram` | 21.0 | 13.8 | 684.3 | 515.8 | 0.03x | 0.02x | 0.04x | 0.03x |
| metrics_contention/labels | `3 1000000 16 labels` | 41.0 | 32.9 | 106.0 | 139.5 | 0.39x | 0.31x | 0.29x | 0.24x |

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

### Against Blood

| benchmark | args | Cranelift | LLVM | Blood | Cranelift/Blood | LLVM/Blood |
|---|---|---:|---:|---:|---:|---:|
| tight_loop | `2000000000` | 352.1 | 9.5 | 381.4 | 0.92x | 0.02x |
| map_update/string_100k | `string 5000000 100000` | 57.6 | 45.8 | 62.5 | 0.92x | 0.73x |
| json_encode/writer | `writer 20000` | 41.5 | 23.9 | 27.5 | 1.51x | 0.87x |
| ast_eval | `12 800` | 117.1 | 109.9 | 114.2 | 1.03x | 0.96x |
| map_update/string_1k | `string 5000000 1000` | 30.5 | 25.8 | 26.0 | 1.17x | 0.99x |
| mandelbrot | `4000` | 642.3 | 583.9 | 585.1 | 1.10x | 1.00x |
| map_update/string | `string 50000000 64` | 280.3 | 235.6 | 234.9 | 1.19x | 1.00x |
| nbody_array | `5000000` | 174.2 | 113.0 | 112.0 | 1.56x | 1.01x |
| search_index/parallel | `parallel 25000 160000 16` | 256.8 | 202.9 | 198.9 | 1.29x | 1.02x |
| spectral_norm | `2500` | 289.3 | 183.3 | 179.1 | 1.62x | 1.02x |
| fannkuch_redux | `10` | 164.0 | 150.5 | 139.9 | 1.17x | 1.08x |
| map_update/int | `int 100000000 64` | 322.2 | 252.9 | 226.9 | 1.42x | 1.11x |
| search_index/single | `single 40000 12000` | 347.8 | 296.4 | 247.9 | 1.40x | 1.20x |
| levenshtein | `80 350 650` | 1235.8 | 1132.1 | 884.0 | 1.40x | 1.28x |
| map_churn/string_struct | `string_struct 60000 16` | 104.5 | 81.3 | 49.7 | 2.10x | 1.64x |
| binary_trees | `16` | 150.1 | 119.5 | 72.5 | 2.07x | 1.65x |
| nbody | `5000000` | 186.3 | 199.1 | 112.0 | 1.66x | 1.78x |
| map_churn/int_struct | `int_struct 100000 20` | 162.5 | 124.0 | 57.2 | 2.84x | 2.17x |

Over the 16 rows without `tight_loop` and `nbody_array`, LLVM took 1.17x Blood's time and Cranelift 1.43x.

#### Command-line tools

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

### Where Pith stands

Cranelift was faster than Go on 51 of 64 rows and faster than Rust on 37 of 65
(geometric means 0.47x and 0.70x). LLVM was faster than Go on 54 of 63 and
faster than Rust on 40 of 64 (0.39x and 0.59x), and took 16% less time than
Cranelift on average across 68 rows.

## The full suite (2026-12-27)

This sweep runs Pith with both of its backends against Go, Rust, C, C++ and
Blood. Cranelift is the default backend, and LLVM is the one that
`pith build --release` uses. The sweep from 2026-12-24 is
[below](#the-full-suite-against-go-and-rust-2026-12-24).

The CPU target comparison table from 2026-12-27 (`469520e0`) is still in
[README.md](README.md). The HTTP, zstd, gRPC, gateway, KV cache and
compile-time tables from this sweep are archived below.

### Setup

- The machine is a Ryzen 9 9950X. Each program is pinned to one half of it
  (CPUs 0-7 and 16-23) and gets 16 workers.
- Versions: Pith at `81b37144` with Cranelift 0.130 and LLVM 23.1.5, Go 1.27.5,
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

The rows are listed in `bench/compare.list`. The Go and Rust ports use the
standard library, and a crate or module where it has nothing suitable
(serde_json, tokio, hyper, RustCrypto, crc32fast, ruzstd, klauspost/compress).

### At a glance

| area | benchmarks | Cranelift against Go | LLVM against Go | Cranelift against Rust | LLVM against Rust |
|---|---|---|---|---|---|
| JSON decoding | `json_decode_shapes` (6 shapes) | 2.70-6.81x faster | 2.72-8.34x faster | 2.85x faster to level | 3.86x faster to level |
| walking decoded JSON | `list_walk` | 1.44x faster | 2.15x faster | 1.22x slower | 1.22x faster |
| JSON encoding | `json_encode` | 2.48-2.79x faster | 2.97-3.30x faster | 1.11x faster to 1.25x slower | 1.32x faster to 1.04x slower |
| protobuf wire codec | `protobuf_codec` | 1.16-1.49x slower | 1.29x faster to 1.23x slower | 1.13-1.75x slower | 1.07x faster to 1.16x slower |
| regex matching | `regex_match` | 4.49-14.68x faster | 5.75-18.72x faster | 1.03-1.73x slower | 1.24x faster to 1.35x slower |
| gzip | `gzip_codec` | 1.28-1.55x faster | 1.87-2.03x faster | 1.91x faster to 1.71x slower | 3.03x faster to 1.42x slower |
| TLS 1.3 on loopback | `tls_bench` | 1.23-1.97x faster | 1.25-2.14x faster | 1.05-1.32x slower | 1.03-1.22x slower |
| HTTP head parsing | `http_head_read` | 2.35x faster | 3.27x faster | 1.68x slower | 1.21x slower |
| service logic | `event_ledger`, `catalog_workload`, `std_pipeline` | 1.27-1.65x faster | 1.19-1.99x faster | 1.08x faster to 1.36x slower | 1.32x faster to 1.45x slower |
| search index (BM25) | `search_index` | level to 1.06x slower | 1.17-1.18x faster | 1.16-1.27x slower | level to 1.03x slower |
| sorting | `generic_sort` | 4.11-6.18x faster | 5.86-8.08x faster | 2.02x faster to 1.34x slower | 2.88x faster to 1.03x slower |
| small hot maps | `map_update` | 1.53-3.67x faster | 1.48-3.68x faster | 1.39-2.48x faster | 1.38-2.40x faster |
| large maps of structs | `map_churn` | 1.31-1.32x faster | 1.45-1.47x faster | 1.26-1.86x faster | 1.38-2.08x faster |
| recursive enum tree | `ast_eval` | 1.44x slower | 1.40x slower | level | 1.03x faster |
| arithmetic loop | `tight_loop` | level | (LLVM replaces the loop) | level | (LLVM replaces the loop) |
| edit distance | `levenshtein` | 1.04x faster | 1.13x faster | 1.09x slower | level |
| substring search | `substring_search` | 2.28-10.38x faster | 2.56-10.38x faster | 1.44-7.41x faster | 1.62-7.41x faster |
| building strings | `string_build`, `string_buffer`, `csv_encode`, `path_clean_count` | 5.02x faster to 1.36x slower | 5.27x faster to 1.35x slower | level to 1.89x slower | 1.02x faster to 1.58x slower |
| closures | `closure_calls`, `closure_error` | 2.00x faster to level | 1.09-2.04x faster | 1.42x faster to 1.18x slower | 1.44x faster to 1.08x slower |
| reference cycles | `cyclic_graph`, `cyclic_graph_strong` | 1.67-5.59x slower | 1.42-5.55x slower | 1.46-2.40x slower | 1.24-2.38x slower |
| channels and parallel work | `chan_fanout`, `cpu_parallel_sync` | 1.16-1.23x faster | 1.05-1.26x faster | 1.12-11.86x faster | 12.20x faster to level |
| starting and switching tasks | `task_churn`, `task_pingpong`, `green_fanout`, `lock_sweep/spawn` | 2.54x faster to 1.63x slower | 2.49x faster to 1.62x slower | 3.48x faster to level | 3.85x faster to level |
| locks and metrics | `lock_sweep`, `metrics_contention` | 1.65-61.99x faster | 2.61-68.43x faster | 2.75-40.49x faster | 3.38-44.70x faster |
| reading small files | `lock_sweep/readfile` | 2.67x faster | 2.68x faster | 6.25x faster | 6.26x faster |

A range covers the benchmarks of its area. "Level" means within 2%.

### Compute and the standard library

| benchmark | args | Cranelift | LLVM | Go | Rust | Cranelift/Go | LLVM/Go | Cranelift/Rust | LLVM/Rust |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| event_ledger | `200000` | 58.9 | 53.1 | 97.3 | 52.5 | 0.61x | 0.55x | 1.12x | 1.01x |
| std_pipeline | `50000` | 52.4 | 42.9 | 85.5 | 56.6 | 0.61x | 0.50x | 0.93x | 0.76x |
| catalog_workload | `4000` | 3.0 | 3.2 | 3.8 | 2.2 | 0.79x | 0.84x | 1.36x | 1.45x |
| string_build | `2000000` | 29.4 | 29.1 | 41.3 | 23.0 | 0.71x | 0.70x | 1.28x | 1.27x |
| closure_error | `2000000` | 181.6 | 165.9 | 181.4 | 154.0 | 1.00x | 0.91x | 1.18x | 1.08x |
| tight_loop | `2000000000` | 352.9 | 9.9 | 352.4 | 352.8 | 1.00x | 0.03x | 1.00x | 0.03x |
| levenshtein | `80 350 650` | 1230.4 | 1131.2 | 1278.3 | 1124.4 | 0.96x | 0.88x | 1.09x | 1.01x |
| closure_calls | `50000000` | 29.6 | 29.1 | 59.3 | 42.0 | 0.50x | 0.49x | 0.70x | 0.69x |
| substring_search | `20000` | 21.1 | 21.1 | 219.1 | 156.4 | 0.10x | 0.10x | 0.13x | 0.13x |
| substring_search/absent | `500 long-absent` | 1.8 | 1.6 | 4.1 | 2.6 | 0.44x | 0.39x | 0.69x | 0.62x |
| string_buffer/build | `current build 100000 200 200` | 409.1 | 389.7 | 2053.9 | 271.9 | 0.20x | 0.19x | 1.50x | 1.43x |
| string_buffer/snapshot | `current snapshot 10000 200 200` | 281.9 | 278.4 | 206.6 | 284.3 | 1.36x | 1.35x | 0.99x | 0.98x |
| cyclic_graph | `10000000` | 206.6 | 176.1 | 124.0 | 141.8 | 1.67x | 1.42x | 1.46x | 1.24x |
| cyclic_graph_strong | `10000000` | 693.0 | 687.4 | 123.9 | 288.9 | 5.59x | 5.55x | 2.40x | 2.38x |
| csv_encode | `5000 400` | 243.6 | 203.8 | 298.5 | 128.7 | 0.82x | 0.68x | 1.89x | 1.58x |
| json_decode_shapes/small | `small 4 20000000` | 562.6 | 480.9 | 3832.0 | 1115.8 | 0.15x | 0.13x | 0.50x | 0.43x |
| json_decode_shapes/wide | `wide 32 3000000` | 527.9 | 390.1 | 3254.8 | 1504.1 | 0.16x | 0.12x | 0.35x | 0.26x |
| json_decode_shapes/nested | `nested 4 8000000` | 809.4 | 808.9 | 2371.2 | 798.6 | 0.34x | 0.34x | 1.01x | 1.01x |
| json_decode_shapes/list | `list 32 400000` | 815.3 | 808.6 | 2201.6 | 850.7 | 0.37x | 0.37x | 0.96x | 0.95x |
| json_decode_shapes/list_walk | `list_walk 32 5000` | 36.7 | 24.6 | 52.8 | 30.1 | 0.70x | 0.47x | 1.22x | 0.82x |
| json_decode_shapes/map | `map 32 300000` | 376.2 | 378.4 | 1083.5 | 594.6 | 0.35x | 0.35x | 0.63x | 0.64x |
| json_decode_shapes/float | `float 4 12000000` | 770.1 | 580.2 | 3573.5 | 953.1 | 0.22x | 0.16x | 0.81x | 0.61x |
| json_encode/writer | `writer 20000` | 51.7 | 43.7 | 144.4 | 57.5 | 0.36x | 0.30x | 0.90x | 0.76x |
| json_encode/dom | `dom 5000` | 73.0 | 61.0 | 181.1 | 58.6 | 0.40x | 0.34x | 1.25x | 1.04x |
| protobuf_codec/encode | `encode 500000` | 67.1 | 44.6 | 57.7 | 38.4 | 1.16x | 0.77x | 1.75x | 1.16x |
| protobuf_codec/decode | `decode 500000` | 96.7 | 79.7 | 64.9 | 85.5 | 1.49x | 1.23x | 1.13x | 0.93x |
| regex_match/logs | `logs 400` | 44.6 | 34.8 | 200.2 | 25.8 | 0.22x | 0.17x | 1.73x | 1.35x |
| regex_match/search | `search 800` | 14.8 | 11.6 | 217.2 | 14.4 | 0.07x | 0.05x | 1.03x | 0.81x |
| gzip_codec/encode | `encode 160` | 21.4 | 13.5 | 27.4 | 40.9 | 0.78x | 0.49x | 0.52x | 0.33x |
| gzip_codec/decode | `decode 600` | 21.7 | 18.0 | 33.6 | 12.7 | 0.65x | 0.54x | 1.71x | 1.42x |
| tls_bench/handshake | `handshake 200` | 49.6 | 45.7 | 97.7 | 37.5 | 0.51x | 0.47x | 1.32x | 1.22x |
| tls_bench/bulk | `bulk 256` | 64.6 | 63.4 | 79.5 | 61.7 | 0.81x | 0.80x | 1.05x | 1.03x |
| path_clean_count | `2000000` | 320.0 | 200.2 | 743.3 | 179.0 | 0.43x | 0.27x | 1.79x | 1.12x |
| map_update/string | `string 50000000 64` | 332.8 | 337.3 | 521.7 | 463.8 | 0.64x | 0.65x | 0.72x | 0.73x |
| map_update/string_1k | `string 5000000 1000` | 38.7 | 39.8 | 59.1 | 57.8 | 0.65x | 0.67x | 0.67x | 0.69x |
| map_update/string_100k | `string 5000000 100000` | 63.8 | 64.5 | 98.3 | 91.6 | 0.65x | 0.66x | 0.70x | 0.70x |
| map_update/bytes | `bytes 50000000 64` | 340.0 | 339.5 | 1247.9 | 481.2 | 0.27x | 0.27x | 0.71x | 0.71x |
| map_update/int | `int 100000000 64` | 283.4 | 293.2 | 656.1 | 703.3 | 0.43x | 0.45x | 0.40x | 0.42x |
| map_churn/int_struct | `int_struct 100000 20` | 156.7 | 142.4 | 206.6 | 197.0 | 0.76x | 0.69x | 0.80x | 0.72x |
| map_churn/string_struct | `string_struct 60000 16` | 104.4 | 93.4 | 137.0 | 194.2 | 0.76x | 0.68x | 0.54x | 0.48x |
| ast_eval | `12 800` | 126.9 | 123.7 | 88.4 | 127.2 | 1.44x | 1.40x | 1.00x | 0.97x |
| search_index/single | `single 40000 12000` | 352.2 | 305.5 | 359.3 | 303.4 | 0.98x | 0.85x | 1.16x | 1.01x |
| search_index/parallel | `parallel 25000 160000 16` | 258.7 | 209.3 | 244.6 | 204.0 | 1.06x | 0.86x | 1.27x | 1.03x |
| generic_sort/int | `current random int 100000 30` | 82.3 | 63.0 | 509.0 | 61.2 | 0.16x | 0.12x | 1.34x | 1.03x |
| generic_sort/string | `current random string 100000 30` | 158.3 | 111.0 | 650.5 | 319.5 | 0.24x | 0.17x | 0.50x | 0.35x |
| http_head_read | `1000000` | 212.3 | 152.7 | 499.5 | 126.6 | 0.43x | 0.31x | 1.68x | 1.21x |

The hash kernels hash 256 MB. This table leaves out the time to build the
input, which the `none` mode measures (83.7 ms for Cranelift, 79.9 for LLVM,
81.0 for Go and 79.9 for Rust). That makes the short crc32 row noisy.

| kernel | Cranelift | LLVM | Go | Rust | Cranelift/Go | LLVM/Go | Cranelift/Rust | LLVM/Rust |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| sha256 | 109.9 | 111.4 | 96.6 | 96.3 | 1.14x | 1.15x | 1.14x | 1.16x |
| sha512 | 243.2 | 248.5 | 190.1 | 219.1 | 1.28x | 1.31x | 1.11x | 1.13x |
| fnv1a | 236.2 | 190.5 | 188.6 | 190.5 | 1.25x | 1.01x | 1.24x | 1.00x |
| crc32 | 15.4 | 16.3 | 7.7 | 7.2 | 2.00x | 2.12x | 2.14x | 2.26x |

### Concurrency

| benchmark | args | Cranelift | LLVM | Go | Rust | Cranelift/Go | LLVM/Go | Cranelift/Rust | LLVM/Rust |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| chan_fanout | `1000000` | 39.3 | 38.2 | 48.2 | 466.0 | 0.82x | 0.79x | 0.08x | 0.08x |
| task_churn | `200000` | 674.4 | 609.2 | 675.6 | 2346.1 | 1.00x | 0.90x | 0.29x | 0.26x |
| task_pingpong | `2000000` | 271.1 | 269.7 | 314.4 | 512.4 | 0.86x | 0.86x | 0.53x | 0.53x |
| green_fanout | `2000000` | 398.1 | 396.2 | 244.6 | 393.2 | 1.63x | 1.62x | 1.01x | 1.01x |
| cpu_parallel_sync | `200 1000000` | 646.8 | 715.2 | 748.2 | 722.5 | 0.86x | 0.96x | 0.90x | 0.99x |
| lock_sweep/log | `log 16 100000000` | 23.9 | 13.8 | 39.4 | 3.6 | 0.61x | 0.35x | (a) | (a) |
| lock_sweep/spawn | `spawn 16 1600000` | 34.8 | 35.6 | 88.5 | 99.9 | 0.39x | 0.40x | 0.35x | 0.36x |
| lock_sweep/labels | `labels 16 1600000` | 26.5 | 20.1 | 57.6 | 82.8 | 0.46x | 0.35x | 0.32x | 0.24x |
| lock_sweep/breaker | `breaker 16 50000000` | 19.8 | 13.6 | 60.5 | 54.4 | 0.33x | 0.22x | 0.36x | 0.25x |
| lock_sweep/readfile | `readfile 16 200000` | 37.5 | 37.4 | 100.3 | 234.3 | 0.37x | 0.37x | 0.16x | 0.16x |
| metrics_contention/counter (b) | `3 4000000 16 counter` | 8.5 | 7.7 | 526.9 | 344.2 | 0.02x | 0.01x | 0.02x | 0.02x |
| metrics_contention/histogram (b) | `3 4000000 16 histogram` | 21.8 | 17.6 | 688.0 | 499.8 | 0.03x | 0.03x | 0.04x | 0.04x |
| metrics_contention/labels | `3 1000000 16 labels` | 41.0 | 41.0 | 107.0 | 138.6 | 0.38x | 0.38x | 0.30x | 0.30x |

(a) Rust's `tracing::debug!` checks the log level inline, and `std.log.debug`
and Go's `slog.Debug` make a call each time.

(b) `std.metrics` spreads each counter and histogram over 16 cache lines. The
small registries in the Go and Rust ports keep one cell for each series, which
all 16 workers write.

### Against C and C++

| benchmark | Cranelift | LLVM | C | C++ | Cranelift/C | LLVM/C | Cranelift/C++ | LLVM/C++ |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| string_build | 29.4 | 29.1 | 49.3 | 22.5 | 0.60x | 0.59x | 1.31x | 1.29x |
| tight_loop | 352.9 | 9.9 | 351.6 | - | 1.00x | 0.03x | - | - |
| spectral_norm | 290.0 | 184.8 | 124.1 | - | 2.34x | 1.49x | - | - |
| fannkuch_redux | 167.6 | 156.9 | 141.6 | - | 1.18x | 1.11x | - | - |
| mandelbrot | 637.3 | 593.9 | 565.2 | - | 1.13x | 1.05x | - | - |
| binary_trees (d) | 168.7 | 149.8 | 133.9 | - | 1.26x | 1.12x | - | - |
| levenshtein | 1230.4 | 1131.2 | 1943.8 | - | 0.63x | 0.58x | - | - |
| closure_calls | 29.6 | 29.1 | 39.0 | 39.4 | 0.76x | 0.75x | 0.75x | 0.74x |
| substring_search | 21.1 | 21.1 | 522.2 | 855.3 | 0.04x | 0.04x | 0.02x | 0.02x |
| substring_search/absent | 1.8 | 1.6 | 6.5 | 10.7 | 0.28x | 0.25x | 0.17x | 0.15x |
| hash_kernels/fnv1a | 319.9 | 270.4 | 269.3 | - | 1.19x | 1.00x | - | - |
| hash_kernels/crc32 | 99.1 | 96.2 | 159.7 | - | 0.62x | 0.60x | - | - |
| string_buffer/build | 409.1 | 389.7 | - | 518.3 | - | - | 0.79x | 0.75x |
| string_buffer/snapshot | 281.9 | 278.4 | - | 380.6 | - | - | 0.74x | 0.73x |
| cyclic_graph | 206.6 | 176.1 | 3.4 | 133.2 | (c) | (c) | 1.55x | 1.32x |
| csv_encode | 243.6 | 203.8 | 111.0 | 192.1 | 2.19x | 1.84x | 1.27x | 1.06x |
| path_clean_count | 320.0 | 200.2 | 209.2 | - | 1.53x | 0.96x | - | - |
| map_update/string | 332.8 | 337.3 | 485.2 | 372.5 | 0.69x | 0.70x | 0.89x | 0.91x |
| map_update/string_1k | 38.7 | 39.8 | 52.4 | 53.1 | 0.74x | 0.76x | 0.73x | 0.75x |
| map_update/string_100k | 63.8 | 64.5 | 100.2 | 96.7 | 0.64x | 0.64x | 0.66x | 0.67x |
| map_update/bytes | 340.0 | 339.5 | 479.9 | 411.7 | 0.71x | 0.71x | 0.83x | 0.82x |
| map_update/int | 283.4 | 293.2 | 234.2 | 247.1 | 1.21x | 1.25x | 1.15x | 1.19x |
| search_index/single | 352.2 | 305.5 | - | 299.5 | - | - | 1.18x | 1.02x |
| search_index/parallel | 258.7 | 209.3 | - | 200.0 | - | - | 1.29x | 1.05x |
| generic_sort/int | 82.3 | 63.0 | 264.7 | 162.8 | 0.31x | 0.24x | 0.51x | 0.39x |
| generic_sort/string | 158.3 | 111.0 | 448.4 | 308.7 | 0.35x | 0.25x | 0.51x | 0.36x |

A dash means that there is no port in that language. The hash rows include
building the input. `hash_kernels.c` computes CRC32 from tables, and
`generic_sort.c` uses `qsort`, which calls its comparison through a pointer.

(c) GCC removes the allocation from `cyclic_graph.c`, so the C++ port with
`shared_ptr` is the one to compare with.

(d) `binary_trees` was run again at `760abadf`, with the C program, after Pith
stopped allocating enum variants without fields.

### Against Blood

[Blood](https://blood-lang.org) is a young systems language that compiles
through LLVM. These rows and the tools below were run again at `de0689d3` with
Blood 0.0.25. The rows are sorted from Pith's best to its worst.

| benchmark | args | Cranelift | LLVM | Blood | Cranelift/Blood | LLVM/Blood |
|---|---|---:|---:|---:|---:|---:|
| tight_loop | `2000000000` | 352.5 | 9.8 | 382.2 | 0.92x | 0.03x |
| mandelbrot | `4000` | 637.5 | 593.4 | 585.7 | 1.09x | 1.01x |
| spectral_norm | `2500` | 289.8 | 183.4 | 179.5 | 1.61x | 1.02x |
| map_update/string_100k | `string 5000000 100000` | 63.5 | 65.8 | 63.5 | 1.00x | 1.04x |
| ast_eval | `12 800` | 124.9 | 123.1 | 112.7 | 1.11x | 1.09x |
| search_index/parallel (e) | `parallel 25000 160000 16` | 261.9 | 210.5 | 190.5 | 1.37x | 1.10x |
| fannkuch_redux | `10` | 167.2 | 156.3 | 139.5 | 1.20x | 1.12x |
| search_index/single | `single 40000 12000` | 354.4 | 304.4 | 249.7 | 1.42x | 1.22x |
| levenshtein | `80 350 650` | 1231.2 | 1131.1 | 884.8 | 1.39x | 1.28x |
| map_update/int | `int 100000000 64` | 283.6 | 309.1 | 225.6 | 1.26x | 1.37x |
| map_update/string | `string 50000000 64` | 335.9 | 345.5 | 236.0 | 1.42x | 1.46x |
| map_update/string_1k | `string 5000000 1000` | 38.8 | 39.3 | 26.2 | 1.48x | 1.50x |
| json_encode/writer | `writer 20000` | 52.0 | 43.8 | 28.7 | 1.81x | 1.53x |
| nbody | `5000000` | 187.0 | 199.1 | 112.6 | 1.66x | 1.77x |
| map_churn/string_struct | `string_struct 60000 16` | 103.3 | 92.3 | 50.0 | 2.07x | 1.85x |
| binary_trees | `16` | 168.3 | 148.0 | 72.3 | 2.33x | 2.05x |
| map_churn/int_struct | `int_struct 100000 20` | 155.9 | 140.8 | 57.7 | 2.70x | 2.44x |

(e) Blood's time varies on this row. In 11 more rounds it took 179 ms, and
LLVM's build 211 ms.

Cranelift's build is faster than Blood on `tight_loop` and level with it on
`map_update/string_100k`. LLVM's is within 12% of Blood on 6 of the 16 rows that
it runs as written. `json_encode/writer` was 1.10x in the last sweep, before Blood
0.0.25 made it 27% faster. Some of the largest gaps have known causes:

- `binary_trees`: a node in Blood's program is a box with one owner and two
  optional boxes in it. In Pith it is a counted object: a tag and two pointers
  after a 32-byte header.
- `map_churn`: Blood keeps the struct in the map's own table, and Pith keeps a
  pointer to a counted object.
- `nbody`: Blood's port keeps the bodies in a struct with one array of five
  elements for each coordinate, and its compiler asks LLVM to unroll a loop over a
  whole array of at most 64 elements. The Pith program uses lists, whose length is
  only known when it runs. (The Rust port takes 113.2 ms.)

#### Command-line tools

`bench/tools_bench.py` times the programs in `tools/` against Blood's own
versions and the usual tools, in milliseconds. Each row checks that the outputs
match. `pjq` and `pawk` cover filters, projections and totals, and `jq`, `bjq`,
`gawk` and `bawk2` are whole languages.

| workload | Cranelift | LLVM | bgrep | rg | grep |
|---|---:|---:|---:|---:|---:|
| std/ literal -l | 1.97 | 2.03 | 1.27 | 4.50 | 2.20 |
| std/ literal -n | 2.11 | 2.09 | 1.48 | 3.48 | 3.53 |
| /usr/include literal -l | 31.09 | 30.87 | 25.06 | 28.88 | 171.77 |
| /usr/include literal -i -l | 31.40 | 32.04 | 24.69 | 32.20 | 190.60 |
| /usr/include regex -l | 31.43 | 31.12 | 25.41 | 29.27 | 329.12 |
| log literal -c (1 worker) | 8.11 | 8.20 | 8.84 | 9.57 | 24.06 |
| log literal -c | 9.99 | 9.79 | 3.86 | 9.28 | 24.52 |
| log literal lines | 10.04 | 10.40 | 4.67 | 10.65 | 24.77 |
| log literal -i -c | 9.99 | 10.45 | 4.04 | 12.84 | 26.33 |
| log regex -c, ERROR\|WARN | 10.81 | 10.41 | 5.19 | 23.76 | 21.18 |
| log regex -c, ERROR.*500 | 11.52 | 11.30 | 6.95 | 23.07 | 36.87 |

| workload | Cranelift | LLVM | bjq | jq |
|---|---:|---:|---:|---:|
| extract -r | 70.83 | 49.65 | 41.93 | 518.16 |
| project -c | 94.62 | 68.22 | 52.98 | 726.52 |
| count | 63.80 | 45.15 | 266.80 | 516.32 |
| sum | 68.10 | 47.53 | 304.92 | 554.40 |
| sum (8 workers) | 25.88 | 22.73 | 309.00 | 555.49 |
| array extract -r | 17.87 | 11.70 | 10.10 | 128.35 |

| workload | Cranelift | LLVM | bawk2 | gawk |
|---|---:|---:|---:|---:|
| filter, count | 17.18 | 11.31 | 24.09 | 68.13 |
| filter, sum | 20.01 | 13.74 | 25.90 | 79.68 |
| filter, sum (8 workers) | 10.58 | 10.08 | 26.13 | 79.39 |
| filter, print | 24.02 | 17.12 | 28.35 | 82.99 |
| filter, sum, gsub | 24.49 | 16.02 | 57.28 | 151.00 |
| filter, sum, gsub (8 workers) | 11.06 | 10.29 | 57.58 | 151.71 |

| workload | Cranelift | LLVM | bfd | fd | find |
|---|---:|---:|---:|---:|---:|
| std/ all files | 0.52 | 0.53 | 0.57 | 3.88 | 0.46 |
| /usr/include .h files | 5.43 | 5.42 | 4.13 | 9.62 | 18.42 |
| /usr/include name has socket | 4.12 | 4.06 | 3.81 | 10.11 | 16.85 |
| /usr/include depth 2 | 1.95 | 1.95 | 1.55 | 5.84 | 3.24 |
| /usr/include directories | 4.27 | 4.26 | 3.83 | 10.07 | 14.15 |
| /usr/include .h files (1 worker) | 12.89 | 12.88 | 9.82 | 32.24 | 17.74 |

| workload | Cranelift | LLVM | bdu | du |
|---|---:|---:|---:|---:|
| /usr/share/doc -sb | 2.45 | 2.45 | 2.24 | 6.95 |
| std/ -sb | 0.56 | 0.56 | 0.86 | 0.43 |
| /usr/include -sb | 6.43 | 6.52 | 17.62 | 36.82 |
| /usr/include -b -d 1 | 6.81 | 6.80 | 18.28 | 36.93 |
| /usr/include -sb (1 worker) | 36.36 | 35.65 | 35.42 | 39.15 |

Pith's tools are ahead of Blood's on every `pawk` row, on the `pjq` totals
(4.2x on `count`) and on `pdu` in `/usr/include` with several workers (2.7x).
Blood's are ahead on `pgrep` with several workers, on `pfd` in `/usr/include`,
and on `pjq` when it prints what it finds, where the LLVM build is 16 to 29%
behind. `pgrep` reads a file in pieces and does not map it into memory, because
a mapped file that another program cuts short ends the process.

### HTTP server, zstd, gRPC, gateway, KV cache and compile times (2026-12-27)

HTTP server (`81b37144`, req/s and p99 us, median of 3 rotated 6 s runs):

| conns | Cranelift | LLVM | net/http | min go | fasthttp | hyper | rustmin |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 32 | 1.35M (48) | 1.26M (47) | 750k (309) | 1.31M (372) | 1.31M (365) | 1.08M (107) | 1.07M (74) |
| 128 | 1.90M (116) | 1.88M (103) | 764k (1430) | 2.17M (485) | 2.14M (468) | 1.46M (164) | 1.53M (155) |
| 256 | 2.00M (230) | 2.06M (200) | 977k (2010) | 2.20M (820) | 2.17M (837) | 1.74M (282) | 1.80M (279) |
| 1024 | 1.98M (691) | 2.02M (744) | 1.14M (4220) | 2.23M (1530) | 2.15M (2110) | 2.19M (1040) | 2.25M (1120) |

zstd (`81b37144`, MB/s, 1 core):

| direction / corpus | Cranelift | LLVM | klauspost (Go) | ruzstd (Rust) | libzstd L3 |
|---|---:|---:|---:|---:|---:|
| decode prose 292 KB | 408 | 459 | 1937 | 371 | 1800 |
| decode source 585 KB | 553 | 615 | 2460 | 488 | 2294 |
| decode json 500 KB | 1588 | 2146 | 5478 | 1246 | 5678 |
| encode prose 292 KB | 93 | 139 | 226 | 122 | 339 |
| encode source 585 KB | 129 | 193 | 332 | 138 | 452 |
| encode json 500 KB | 369 | 560 | 977 | 318 | 1637 |

gRPC (`81b37144`, calls/s and p99 us):

| payload | concurrency | Cranelift | LLVM | Go | Rust | p99 us: Cranelift | LLVM | Go | Rust |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 16 B | 1 | 37.8k | 38.2k | 36.2k | 30.2k | 36 | 36 | 56 | 47 |
| 1024 B | 1 | 38.7k | 39.4k | 35.6k | 27.5k | 39 | 38 | 66 | 52 |
| 16 B | 8 | 119.8k | 122.0k | 115.2k | 92.9k | 165 | 161 | 177 | 182 |
| 1024 B | 8 | 105.3k | 107.0k | 104.3k | 73.8k | 181 | 177 | 194 | 209 |

API gateway (`81b37144`, ok req/s, p99, peak RSS):

| scenario | conns | Cranelift | LLVM | Go | Rust |
|---|---:|---:|---:|---:|---:|
| plain | 64 | 635k (0.19 ms, 11.0 MB) | 632k (0.20 ms, 10.6 MB) | 266k (0.98 ms, 22.4 MB) | 566k (0.47 ms, 13.9 MB) |
| plain | 256 | 681k (0.66 ms, 17.8 MB) | 718k (0.61 ms, 16.7 MB) | 384k (4.40 ms, 37.8 MB) | 748k (0.57 ms, 24.1 MB) |
| plain | 1024 | 631k (2.90 ms, 42.0 MB) | 669k (2.23 ms, 37.7 MB) | 340k (20.8 ms, 99.1 MB) | 877k (2.42 ms, 64.7 MB) |
| auth | 64 | 209k (0.55 ms, 15.4 MB) | 217k (0.54 ms, 15.2 MB) | 92k (3.31 ms, 24.9 MB) | 231k (0.69 ms, 11.9 MB) |
| auth | 256 | 212k (1.89 ms, 19.4 MB) | 219k (1.95 ms, 18.6 MB) | 156k (6.51 ms, 39.8 MB) | 242k (1.91 ms, 20.9 MB) |
| auth | 1024 | 202k (7.88 ms, 45.0 MB) | 211k (10.7 ms, 41.2 MB) | 148k (20.1 ms, 106.4 MB) | 245k (9.98 ms, 50.5 MB) |
| failure | 64 | 528k (0.24 ms, 11.1 MB) | 538k (0.21 ms, 10.6 MB) | 263k (0.92 ms, 22.7 MB) | 523k (0.37 ms, 13.6 MB) |
| failure | 256 | 539k (0.72 ms, 18.7 MB) | 549k (0.70 ms, 17.5 MB) | 376k (4.02 ms, 38.0 MB) | 568k (0.89 ms, 27.7 MB) |
| failure | 1024 | 505k (2.99 ms, 45.4 MB) | 515k (3.03 ms, 41.2 MB) | 339k (21.1 ms, 96.4 MB) | 574k (17.5 ms, 86.7 MB) |

KV cache (`81b37144`, ops/s):

| profile | Cranelift | LLVM | Go | Rust |
|---|---:|---:|---:|---:|
| `1:32` | 1.00M | 1.02M | 1.00M | 0.95M |
| `1:128` | 2.06M | 2.07M | 2.07M | 1.47M |
| `1:256` | 2.22M | 2.23M | 2.32M | 1.76M |
| `16:32` | 12.10M | 14.56M | 14.91M | 14.72M |
| `16:128` | 20.96M | 21.56M | 27.13M | 20.27M |

Cold compile times (`de0689d3`, median of 5): `hello` 0.02 / 0.06 s (440 / 439 KB),
`spectral_norm` 0.03 / 0.10 s (Blood 0.31 s), `map_update` 0.03 / 0.09 s (Blood 0.33 s),
`json_encode` 0.11 / 0.30 s (Blood 0.38 s), `search_index` 0.07 / 0.39 s (Blood 0.51 s),
`tools/pgrep` 0.23 / 0.61 s, `bench/http_server` 0.44 / 0.77 s,
`examples/gateway` 2.66 / 2.83 s (7882 / 6125 KB),
`compiler/pith_main` 2.91 / 4.15 s (9606 / 8282 KB).

### Where Pith stands

Cranelift's build is faster than Go on 49 of 63 rows and faster than Rust on 32
of 64 (geometric means of 0.52x and 0.77x the time). LLVM's build is faster
than Go on 52 of 62 and faster than Rust on 35 of 63 (0.45x and 0.67x). The
counts leave out `hash_kernels/none`, and `tight_loop` for LLVM.

LLVM's build is more than 3% faster than Cranelift's on 40 of 67 rows. It gains
most on gzip and protobuf encoding, path cleaning, walking JSON,
`spectral_norm` and sorting, at 1.3 to 1.6 times the speed. It is slower on
`cpu_parallel_sync` (11%), `catalog_workload` (7%, on a 3 ms row), `nbody` (6%)
and `map_update/int` (3%).

Pith is slowest compared with the others on these:

- Reference cycles and allocation: `cyclic_graph`, `cyclic_graph_strong`,
  `binary_trees`.
- Recursive enums against Go (`ast_eval`).
- Protobuf, CSV writing and regex matching against Rust, mostly with Cranelift.
- Starting many tasks from the main thread (`green_fanout`). The main thread is
  not a worker, so its tasks go through the shared queue.
- KV traffic in batches of 16 against Go, and the gateway against `hyper` from
  256 connections on.

### Changes since 2026-12-24

These compare this build with `main` at `3ea2fd44`, run in turns on the same
day. With Cranelift:

| what | before | now | why |
|---|---:|---:|---|
| `lock_sweep/readfile` | 71.5 ms | 35.1 ms | a worker with nothing else to run makes file calls itself |
| `pdu` on `/usr/include` | 10.4 ms | 7.0 ms | the same |
| `pgrep` and `pfd` in `/usr/include` | | 11 to 18% less | the same |
| `regex_match` | 50.5 / 15.4 ms | 43.4 / 13.7 ms | a variable bound to a parameter's field takes no count |
| `pjq` | | 5 to 9% less | the same |
| `map_churn` | 172.5 / 112.0 ms | 154.2 / 100.4 ms | a large map frees its values in memory order |

`http_head_read` got 4% slower, from code placement: the functions it runs did
not change. `json_encode/dom`, `protobuf_codec` and `gzip_codec/encode` got 3
to 4% faster. All other rows are within 3%, or too noisy to tell. The 643 ms
for `lock_sweep/readfile` in the 2026-12-24 table came from a sandbox that
slows every file call down.

## The full suite against Go and Rust (2026-12-24)

### At a glance

Each row groups the benchmarks of one kind and gives the range of Pith's
result against Go and against Rust, as wall time. The tables further down
have every benchmark, with arguments and caveats.

| area | benchmarks | against go | against rust |
|---|---|---|---|
| substring search | `substring_search` | 2.47-10.60x faster | 1.71-7.28x faster |
| JSON decoding | `json_decode_shapes` (6 shapes) | 2.60-6.41x faster | 2.83x faster (`wide`) to 1.04x slower (`nested`) |
| walking decoded JSON | `json_decode_shapes/list_walk` | 1.31x faster | 1.32x slower |
| JSON encoding | `json_encode` (`writer`, `dom`) | 2.28-2.78x faster | 1.11x faster (`writer`) to 1.37x slower (`dom`) |
| protobuf wire codec | `protobuf_codec` (`encode`, `decode`) | 1.20-1.81x slower | 1.37-1.98x slower |
| regex matching | `regex_match` (`logs`, `search`) | 3.80-11.56x faster | 1.27-2.01x slower |
| gzip compression | `gzip_codec` (`encode`, `decode`) | 1.26-1.52x faster | 1.85x faster (`encode`) to 1.63x slower (`decode`) |
| TLS 1.3 loopback | `tls_bench` (`handshake`, `bulk`) | 1.16-1.93x faster | 1.10-1.35x slower |
| service logic | `event_ledger`, `catalog_workload`, `std_pipeline` | 1.21-1.62x faster | 1.09x faster (`std_pipeline`) to 1.42x slower (`catalog_workload`) |
| search index (BM25) | `search_index` (`single`, `parallel`) | 1.02x faster (`single`) to 1.04x slower (`parallel`) | 1.14-1.16x slower |
| sorting | `generic_sort` (int, string) | 3.53-5.88x faster | 1.72x faster (string) to 1.40x slower (int) |
| maps (hot small set) | `map_update` (int, bytes, string keys) | 1.52-3.62x faster | 1.39-2.48x faster |
| maps (large heap churn) | `map_churn` (`int_struct`, `string_struct`) | 1.17-1.19x slower | 1.17x faster (`string_struct`) to 1.22x slower (`int_struct`) |
| recursive AST / enums | `ast_eval` | 1.53x slower | 1.07x slower |
| tight arithmetic loop | `tight_loop` (`2000000000`) | 1.20x faster | 1.20x faster (1.20x faster than `cc -O2`) |
| edit distance (DP) | `levenshtein` (`80 350 650`) | 1.03x faster | 1.11x slower (1.56x faster than `cc -O2`) |
| strings and text | `string_build`, `string_buffer`, `csv_encode`, `path_clean_count` | 4.81x faster to 1.41x slower | level (`snapshot`, `1.00x`) to 1.90x slower |
| HTTP head parsing | `http_head_read` | 2.30x faster | 1.71x slower |
| closures | `closure_calls`, `closure_error` | 2.04x faster (`calls`) to 1.07x slower (`error`) | 1.45x faster (`calls`) to 1.19x slower (`error`) |
| reference cycles | `cyclic_graph`, `cyclic_graph_strong` | 1.90-5.74x slower | 1.63-2.34x slower |
| hashing | sha256, sha512, fnv1a, crc32 | 1.14-1.52x slower | 1.04-1.20x slower |
| channels, spawning, parallel work | `chan_fanout`, `lock_sweep/spawn`, `cpu_parallel_sync` | 1.16-2.39x faster | 1.12-12.40x faster |
| task scheduling | `task_churn`, `task_pingpong`, `green_fanout` | 1.15x faster (`task_pingpong`) to 1.71x slower (`green_fanout`) | 3.29x faster (`task_churn`) to 1.06x slower (`green_fanout`) |
| locks and metrics | `lock_sweep`, `metrics_contention` | 1.63-53.4x faster (d), `readfile` 1.18x slower | 2.85-34.9x faster (d), `readfile` 1.06x slower |
| HTTP server throughput (2026-12-24) | `http_sweep.sh`, 32-1024 connections | 1.77-2.64x faster than net/http; tied with minimal Go at 32, ahead at 256, 8-12% behind at 128 and 1024 | 1.17-1.39x ahead of hyper and rustmin up to 256 connections, 7% behind at 1024 |
| HTTP server p99 latency (2026-12-24) | same | lowest against Go at every connection count | lowest (tied with rustmin at 32) of all six servers at every connection count (`49`, `96`, `172`, `602 us`) |
| RESP2 KV cache (2026-12-24) | `kv_sweep.sh`, 64-shard LRU (`1:32`-`16:128`) | 1.04-1.11x faster on all three `pipeline=1` profiles (`1:32`, `1:128`, `1:256`), 0.74x on `16:32` (`11.52M`), 0.75x on `16:128` (`21.45M`), 13-30% less RSS | 1.01-1.39x faster on four profiles, 0.78x on `16:32` |
| gRPC unary calls (2026-12-24) | `bench/grpc/run.sh`, pinned | 1.03-1.09x faster on all four rows (`conc=1` and `conc=8`) | 1.28-1.39x faster on all four rows |
| catalog service p50 (2026-12-04) | `catalog_server_rust` | 1.12-1.23x slower | tied on `batch-score` (`93` vs `93 us`) to 11 us slower (`92` vs `81 us`) |
| zstd, MB/s | `zstd` (prose, source, json) | decode 3.51-4.73x slower, encode 2.39-2.68x slower | decode 1.04-1.23x faster than `ruzstd` on all three corpora; encode 1.16x faster (`json`), within 5% on `source`, 1.22x slower (`prose`) with 16-28% smaller frames |
| API gateway (2026-12-24) | `gateway_bench.sh`, 64-1024 connections, forwarding with no token | 1.84-2.43x faster, with 5.9-9.0x lower p99 and 50-57% less memory | 1.19x faster at 64 conns (1.4x lower p99) to 1.42x slower at 1024 (1.4x lower p99), with 10-33% less memory |

Every compute, codec, map, concurrency, `search_index`, `levenshtein`,
pure-zstd, gRPC, HTTP server, API gateway, and RESP2 KV cache row below comes
from a quiet-host sweep on 2026-12-24 on `perf/stdlib-simd-adoption`
(`aac3d97d`, including PR #1629, #1630, and #1631). Across all 61 scored rows
of `bench/compare.sh` (62 total rows including `hash_kernels/none`, 0 output
mismatches), Pith beats Go on 44/61 rows (geomean `0.54x`, 1.84x faster;
42/58 and `0.53x` excluding `search_index` and `levenshtein`) and beats Rust
on 28/61 rows (geomean `0.81x`, 1.24x faster; 28/58 and `0.79x` excluding
`search_index` and `levenshtein`).

Compared with the 2026-12-14 sweep (`cac66198`), codegen, runtime, native
syscall, and SIMD passes cut `tight_loop` from `709.4` to `294.2 ms` (ahead of
Go, Rust, and `cc -O2`), `closure_calls` from `111.8` to `29.4 ms` (ahead of
Go, Rust, C, and C++), `ast_eval` from `206.5` to `136.9 ms`, `search_index`
from `549.1 / 400.5` to `352.1 / 256.3 ms` (single-threaded ahead of Go),
`levenshtein` from `1347.1` to `1243.6 ms` (ahead of Go), and
`map_churn/string_struct` from `180.2` to `162.1 ms` (ahead of Rust). On
stdlib and protocol codecs, `std_pipeline` dropped to `53.4 ms` (now ahead of
Rust `58.2 ms` at `0.92x`), `gzip_codec/encode` dropped to `22.1 ms` (`0.54x`
Rust, `0.79x` Go), `substring_search` dropped from `45.7` to `20.8 ms`,
`json_encode/writer` from `119.1` to `52.3 ms` (ahead of Rust `serde_json`),
`regex_match` from `95.3 / 53.2` to `53.1 / 18.8 ms`, `protobuf_codec/decode`
from `229.0` to `117.1 ms`, and `http_head_read` from `317.8` to `216.9 ms`.
On the server and compression suites, gRPC overtook `grpc-go` at concurrency 8
as well (`128.2k / 111.7k` vs `119.7k / 108.9k calls/s`), pure-Pith zstd
decode beat `ruzstd` on every realistic corpus (`407 / 552 / 1557` vs
`392 / 505 / 1266 MB/s`) while pure-Pith zstd encode jumped to
`96 / 130 / 366 MB/s` (ahead of `ruzstd` on `json` and within 5% on `source`
with 16-28% smaller frames), and the HTTP server and API gateway moved up
across every connection tier. The untouched `Catalog service` table retains
its 2026-12-04 figures. Comparisons against Blood `v0.0.22` (CLBG kernels,
shared runtime workloads, and standalone CLI tools) are in
[Against Blood (v0.0.22)](#against-blood-v0022).

Nearly every benchmark in this directory now has a Go and a Rust counterpart.
Five lack both: in `tls_head_read` the TLS stack costs more than the head
reader it isolates; `web_hello`, `http_server_mt` and `tls_server` are variants
of the HTTP server covered by the net/http and hyper arms below; and
`markdown_render` benchmarks `std.markdown` over `docs/*.md`. Two more
(`task_pingpong_converge` and `task_pingpong_trials`) have Go ports only. Each
port runs the same algorithm on the same data with the same arguments and prints
the same checksum, so equal output shows the arms did the same work. The ports are
written the way a Go or Rust developer would write them. They use the standard
library, plus a crate where Rust's standard library has no equivalent (serde_json,
tokio, hyper, RustCrypto, crc32fast, ruzstd), or klauspost/compress for zstd in Go.

The single-threaded rows also have C and C++ ports (`bench/<name>.c` and
`.cpp`), built with `-O2` and nothing beyond the standard libraries. They
show how much room is left. `tight_loop`, `levenshtein`, `path_clean_count` and the
`none`, `fnv1a` and `crc32` hash rows have only a C port, since the C++ code
would be the same. `string_buffer` has only a C++ port, and only its `current`
arm. The sha rows, the task and channel rows and the servers have none: they
would need a library or a hand-written scheduler. Three caveats apply when
reading the numbers. GCC and Clang remove the `malloc` and `free` pair in
`cyclic_graph.c` entirely, so its C++ port with `shared_ptr` is the fair row.
`hash_kernels.c` computes CRC32 with portable slicing-by-8 tables, without the
carry-less multiply `crc32fast` uses. `generic_sort.c` uses `qsort`, which calls
its comparator through a pointer.

`bench/compare.sh` builds every arm, checks its output against Pith's, and runs
interleaved rounds. The benchmark list, with arguments and build commands, is
`bench/compare.list`:

```
bench/compare.sh                    # everything, 5 rounds
TRIALS=3 bench/compare.sh map_update json_decode_shapes
```

Setup: Ryzen 9 9950X, every run pinned to one CCD (CPUs 0-7,16-23), 16 workers
(`PITH_GREEN_WORKERS`, `GOMAXPROCS`, tokio worker threads), Go 1.27.5,
Rust 1.100.1, GCC 16.2.1, Pith on `perf/stdlib-simd-adoption` (`aac3d97d`,
Cranelift 0.130). Times are the median wall time of 5 interleaved rounds,
process start included.

### Compute and std

| benchmark | args | pith ms | go ms | rust ms | pith/go | pith/rust |
|---|---|---:|---:|---:|---:|---:|
| event_ledger | `200000` | 61.6 | 98.6 | 53.2 | 0.62x | 1.16x |
| std_pipeline | `50000` | 53.4 | 86.7 | 58.2 | 0.62x | 0.92x |
| catalog_workload | `4000` | 3.4 | 4.1 | 2.4 | 0.83x | 1.42x |
| string_build | `2000000` | 29.5 | 40.4 | 23.1 | 0.73x | 1.28x |
| closure_error | `2000000` | 195.7 | 183.0 | 165.0 | 1.07x | 1.19x |
| tight_loop | `2000000000` | 294.2 | 354.0 | 354.1 | 0.83x | 0.83x |
| levenshtein | `80 350 650` | 1243.6 | 1280.3 | 1124.8 | 0.97x | 1.11x |
| closure_calls | `50000000` | 29.4 | 59.9 | 42.6 | 0.49x | 0.69x |
| substring_search | `20000` | 20.8 | 220.4 | 151.4 | 0.09x | 0.14x |
| substring_search/absent | `500 long-absent` | 1.7 | 4.2 | 2.9 | 0.40x | 0.59x |
| string_buffer/build | `current build 100000 200 200` | 412.0 | 1981.4 | 270.3 | 0.21x | 1.52x |
| string_buffer/snapshot | `current snapshot 10000 200 200` | 285.2 | 202.4 | 285.5 | 1.41x | 1.00x |
| cyclic_graph | `10000000` | 237.1 | 124.7 | 145.5 | 1.90x | 1.63x |
| cyclic_graph_strong | `10000000` | 711.7 | 123.9 | 304.0 | 5.74x | 2.34x |
| csv_encode | `5000 400` | 246.6 | 301.0 | 129.9 | 0.82x | 1.90x |
| json_decode_shapes/small | `small 4 20000000` | 600.0 | 3848.5 | 1130.4 | 0.16x | 0.53x |
| json_decode_shapes/wide | `wide 32 3000000` | 536.5 | 3253.5 | 1516.2 | 0.16x | 0.35x |
| json_decode_shapes/nested | `nested 4 8000000` | 848.8 | 2377.0 | 814.3 | 0.36x | 1.04x |
| json_decode_shapes/list | `list 32 400000` | 847.6 | 2204.7 | 866.3 | 0.38x | 0.98x |
| json_decode_shapes/list_walk | `list_walk 32 5000` | 40.4 | 53.0 | 30.6 | 0.76x | 1.32x |
| json_decode_shapes/map | `map 32 300000` | 386.8 | 1094.4 | 591.9 | 0.35x | 0.65x |
| json_decode_shapes/float | `float 4 12000000` | 781.5 | 3584.9 | 955.6 | 0.22x | 0.82x |
| json_encode/writer | `writer 20000` | 52.3 | 145.2 | 58.2 | 0.36x | 0.90x |
| json_encode/dom | `dom 5000` | 80.4 | 183.1 | 58.9 | 0.44x | 1.37x |
| protobuf_codec/encode | `encode 500000` | 69.7 | 57.9 | 35.2 | 1.20x | 1.98x |
| protobuf_codec/decode | `decode 500000` | 117.1 | 64.8 | 85.5 | 1.81x | 1.37x |
| regex_match/logs | `logs 400` | 53.1 | 201.7 | 26.4 | 0.26x | 2.01x |
| regex_match/search | `search 800` | 18.8 | 217.4 | 14.8 | 0.09x | 1.27x |
| gzip_codec/encode | `encode 160` | 22.1 | 27.8 | 40.9 | 0.79x | 0.54x |
| gzip_codec/decode | `decode 600` | 21.4 | 32.5 | 13.1 | 0.66x | 1.63x |
| tls_bench/handshake | `handshake 200` | 49.7 | 96.0 | 36.8 | 0.52x | 1.35x |
| tls_bench/bulk | `bulk 256` | 55.0 | 64.0 | 50.2 | 0.86x | 1.10x |
| path_clean_count | `2000000` | 326.0 | 741.3 | 181.0 | 0.44x | 1.80x |
| map_update/string | `string 50000000 64` | 333.3 | 506.8 | 463.6 | 0.66x | 0.72x |
| map_update/bytes | `bytes 50000000 64` | 344.2 | 1246.3 | 483.8 | 0.28x | 0.71x |
| map_update/int | `int 100000000 64` | 285.1 | 722.5 | 707.0 | 0.39x | 0.40x |
| map_churn/int_struct | `int_struct 100000 20` | 242.3 | 207.2 | 198.7 | 1.17x | 1.22x |
| map_churn/string_struct | `string_struct 60000 16` | 162.1 | 135.9 | 189.4 | 1.19x | 0.86x |
| ast_eval | `12 800` | 136.9 | 89.7 | 128.2 | 1.53x | 1.07x |
| search_index/single | `single 40000 12000` | 352.1 | 359.0 | 304.0 | 0.98x | 1.16x |
| search_index/parallel | `parallel 25000 160000 16` | 256.3 | 247.4 | 225.4 | 1.04x | 1.14x |
| generic_sort/int | `current random int 100000 30` | 86.7 | 509.9 | 61.8 | 0.17x | 1.40x |
| generic_sort/string | `current random string 100000 30` | 185.5 | 654.3 | 319.5 | 0.28x | 0.58x |
| http_head_read | `1000000` | 216.9 | 499.8 | 127.1 | 0.43x | 1.71x |

The hash kernels hash 256 MB. The rows below subtract the `none` arm (86.2 ms
for Pith, 83.8 for Go, 76.1 for Rust), which only builds the input. The sha256,
sha512 and crc32 kernels hand whole blocks to a runtime kernel: sha256 and
crc32 use the CPU's SHA and carry-less multiply instructions (#1242), and
sha512 uses a native Rust block kernel (#1511), which took sha512 from 435 ms
(2.30x Go) to about 248 ms (1.31x Go).

| kernel | pith ms | go ms | rust ms | pith/go | pith/rust |
|---|---:|---:|---:|---:|---:|
| sha256 | 110.1 | 96.2 | 102.3 | 1.14x | 1.08x |
| sha512 | 247.7 | 189.4 | 223.9 | 1.31x | 1.11x |
| fnv1a | 234.3 | 187.9 | 195.7 | 1.25x | 1.20x |
| crc32 | 14.0 | 9.2 | 13.5 | 1.52x | 1.04x |

The crc32 row takes about 9-14 ms once the input build is subtracted, so
noise in the subtraction moves it: earlier runs measured 1.65x to 2.58x Go on
the same kernel code.

### Against C and C++

These are the single-threaded rows that have a C or C++ port, from the same
run. A dash means there is no port in that language. The two hash rows
include building the input.

| benchmark | pith ms | c ms | c++ ms | pith/c | pith/c++ |
|---|---:|---:|---:|---:|---:|
| string_build | 29.5 | 49.8 | 23.3 | 0.59x | 1.27x |
| tight_loop | 294.2 | 351.6 | - | 0.84x | - |
| levenshtein | 1243.6 | 1944.4 | - | 0.64x | - |
| closure_calls | 29.4 | 39.0 | 39.9 | 0.75x | 0.74x |
| substring_search | 20.8 | 522.3 | 854.6 | 0.04x | 0.02x |
| substring_search/absent | 1.7 | 6.6 | 10.6 | 0.26x | 0.16x |
| hash_kernels/fnv1a | 320.5 | 270.9 | - | 1.18x | - |
| hash_kernels/crc32 | 100.2 | 158.9 | - | 0.63x | - |
| string_buffer/build | 412.0 | - | 519.2 | - | 0.79x |
| string_buffer/snapshot | 285.2 | - | 385.6 | - | 0.74x |
| cyclic_graph | 237.1 | 3.3 | 134.1 | (b) | 1.77x |
| csv_encode | 246.6 | 114.1 | 193.6 | 2.16x | 1.27x |
| path_clean_count | 326.0 | 212.6 | - | 1.53x | - |
| map_update/string | 333.3 | 484.0 | 375.6 | 0.69x | 0.89x |
| map_update/bytes | 344.2 | 481.4 | 411.7 | 0.71x | 0.84x |
| map_update/int | 285.1 | 233.0 | 247.5 | 1.22x | 1.15x |
| search_index/single | 352.1 | - | 299.4 | - | 1.18x |
| search_index/parallel | 256.3 | - | 199.8 | - | 1.28x |
| generic_sort/int | 86.7 | 267.9 | 162.7 | 0.32x | 0.53x |
| generic_sort/string | 185.5 | 453.8 | 315.1 | 0.41x | 0.59x |

(b) GCC and Clang remove the allocation in `cyclic_graph.c`, so the C time is
not an allocation cost. The C++ port with `shared_ptr` is the comparable row.

### Concurrency

| benchmark | args | pith ms | go ms | rust ms | pith/go | pith/rust |
|---|---|---:|---:|---:|---:|---:|
| chan_fanout | `1000000` | 39.5 | 49.4 | 489.8 | 0.80x | 0.08x |
| task_churn | `200000` | 712.8 | 674.5 | 2347.9 | 1.06x | 0.30x |
| task_pingpong | `2000000` | 271.5 | 313.5 | 516.2 | 0.87x | 0.53x |
| green_fanout | `2000000` | 418.9 | 245.1 | 395.2 | 1.71x | 1.06x |
| cpu_parallel_sync | `200 1000000` | 646.8 | 749.9 | 724.0 | 0.86x | 0.89x |
| lock_sweep/log | `log 16 100000000` | 24.3 | 39.5 | 4.0 | 0.62x | (a) |
| lock_sweep/spawn | `spawn 16 1600000` | 35.9 | 85.8 | 100.5 | 0.42x | 0.36x |
| lock_sweep/labels | `labels 16 1600000` | 21.4 | 58.2 | 83.3 | 0.37x | 0.26x |
| lock_sweep/breaker | `breaker 16 50000000` | 15.1 | 63.2 | 54.6 | 0.24x | 0.28x |
| lock_sweep/readfile | `readfile 16 200000` | 643.3 | 545.2 | 607.7 | 1.18x | 1.06x |
| metrics_contention/counter (d) | `3 4000000 16 counter` | 9.9 | 528.2 | 345.9 | 0.02x | 0.03x |
| metrics_contention/histogram (d) | `3 4000000 16 histogram` | 23.7 | 682.8 | 528.6 | 0.03x | 0.04x |
| metrics_contention/labels | `3 1000000 16 labels` | 49.5 | 106.9 | 141.0 | 0.46x | 0.35x |

`task_pingpong` holds `271.5 ms` (`0.87x` Go, `0.53x` Rust) with lock-free
`WorkerCache.runnext` (`#1563`), `task_churn` reads `712.8 ms` (`1.06x` Go,
`0.30x` Rust), `green_fanout` reads `418.9 ms` (`1.06x` Rust), and
`lock_sweep/spawn` reads `35.9 ms` (`0.42x` Go, `0.36x` Rust).
`lock_sweep/breaker` reads `15.1 ms` (`0.24x` Go, `0.28x` Rust) via the
lock-free `fast_closed: AtomicInt` check on `Breaker.{allow,success}`.
`lock_sweep/readfile` ran inside the sandboxed sweep environment (200,000
concurrent opens of `bench/lock_sweep.pith` across 16 workers, reading
`643.3 / 545.2 / 607.7 ms`); on an unmediated native filesystem earlier runs
measured `73.8 / 98.8 / 229.3 ms`. `metrics_contention/counter` runs in
`9.9 ms`, `histogram` in `23.7 ms`, `labels` in `49.5 ms`, and
`lock_sweep/labels` in `21.4 ms` (`0.37x` Go, `0.26x` Rust) with 16-striped
cache-line-aligned `AtomicInt` cells and hardware `fetch_add` (see note (d)).
`lock_sweep/log` reads `24.3 ms`.

(a) Rust's `tracing::debug!` is a macro that checks `MAX_LEVEL_HINT` with an
inline atomic load on every iteration (no function call or argument setup),
whereas `std.log.debug` and Go's `slog.Debug` make a function call per
iteration. `tight_loop.rs` and `closure_calls.rs` use `std::hint::black_box`
on the loop accumulator so LLVM executes the loop instead of collapsing it to
a closed-form sum.

(d) `std.metrics` now stripes `Counter`, `Gauge` and `Histogram` cells across
16 cache-line-aligned `AtomicInt` stripes per series (indexed by a per-task
stripe), whereas the small Go and Rust comparator registries still write a
single atomic cell per series and contend on one cache line across 16 workers.

### HTTP server (2026-12-24 sweep)

`bench/http_sweep.sh` compares six servers: `pith` (`std.net.http`), `net/http`
(Go `net/http`), `min go` (hand-written keep-alive loop on `net` and `bufio`),
`fasthttp`, `hyper` (hyper 1.x on tokio, the Rust counterpart to `net/http`),
and `rustmin` (tokio with a hand-written keep-alive loop, byte-identical
responses). The setup is the same as the sweep above (`wrk -t16` on the other
CCD, 6 s runs, median of 3 rotated trials):

| conns | pith | net/http | min go | fasthttp | hyper | rustmin |
|---:|---:|---:|---:|---:|---:|---:|
| 32 | 1.37M | 767k | 1.37M | 1.37M | 1.06M | 1.07M |
| 128 | 2.14M | 810k | 2.33M | 2.33M | 1.54M | 1.61M |
| 256 | 2.19M | 1.04M | 2.18M | 2.41M | 1.81M | 1.87M |
| 1024 | 2.14M | 1.21M | 2.45M | 2.40M | 2.30M | 2.30M |

The p99 latency in us:

| conns | pith | net/http | min go | fasthttp | hyper | rustmin |
|---:|---:|---:|---:|---:|---:|---:|
| 32 | 49 | 298 | 358 | 386 | 54 | 49 |
| 128 | 96 | 1240 | 388 | 493 | 144 | 136 |
| 256 | 172 | 1660 | 499 | 673 | 261 | 244 |
| 1024 | 602 | 3690 | 1500 | 1500 | 930 | 836 |

Pith's `std.net.http` server matches minimal Go and `fasthttp` at 32
connections (`1.37M req/s`: `1,368,043` vs `1,370,490` and `1,369,082 req/s`),
beats Go's `net/http` by 1.77-2.64x at every connection count, beats both Rust
servers (`hyper` and `rustmin`) by 1.17-1.39x up to 256 connections before
trailing by 7% at 1024, edges out minimal Go at 256 connections (`2.19M` vs
`2.18M`: `2,185,710` vs `2,179,436 req/s`), and holds the lowest p99 latency
of all six servers at every connection count (tied with `rustmin` at 32: `49`,
`96`, `172`, and `602 us`).

### zstd

This runs on a single pinned core (all four arms measured 2026-12-24 on
`aac3d97d` on the same box). Pith's pure encoder sits between zstd levels 1
and 3, klauspost runs at `SpeedDefault` (about level 3), and ruzstd only
implements its fastest level, so compare encode speed together with the output
size. The `libzstd` column is libzstd at level 3, which Pith and Rust both
bind. In MB/s:

| corpus | pith decode | klauspost decode | ruzstd decode | pith encode | klauspost encode | ruzstd encode | libzstd decode / encode |
|---|---:|---:|---:|---:|---:|---:|---:|
| prose 292 KB | 407 | 1927 | 392 | 96 | 229 | 117 | 1787 / 334 |
| source 585 KB | 552 | 2438 | 505 | 130 | 331 | 137 | 2261 / 449 |
| json 500 KB | 1557 | 5465 | 1266 | 366 | 980 | 315 | 5668 / 1632 |

Pure-Pith zstd decodes ahead of pure-Rust `ruzstd` on all three realistic
corpora (`407` vs `392 MB/s` on `prose`, `552` vs `505 MB/s` on `source`, and
`1557` vs `1266 MB/s` on `json`), and encodes at `96 / 130 / 366 MB/s` (ahead
of `ruzstd` on `json` at `1.16x` and within 5% on `source`, while producing
16-28% smaller frames: 106-119% of libzstd level 3 vs `ruzstd`'s 131-149%).
The runtime's `libzstd` decompression wrapper uses `Decoder::with_buffer`,
checks `get_frame_content_size` upfront, and bounds `window_log_max` based on
`max_out`.

### gRPC (2026-12-24 sweep)

`bench/grpc/run.sh` makes unary calls against one grpc-go server, and the
table gives the median calls per second of five runs. The runner pins nothing
and runs the clients in a fixed order, and two unpinned runs on this box read
Go and Rust at concurrency 8 anywhere from 59k to 101k. So these runs pinned
the server to cores 8-15,24-31 and every client to cores 0-7,16-23, rotated
the client order, and gave each client 16 workers. Every arm stayed within
2 percent of its median across all five rounds.

| payload | concurrency | go (grpc-go) | rust (tonic) | pith |
|---|---:|---:|---:|---:|
| 16 B | 1 | 40.3k | 33.5k | 44.1k |
| 1 KiB | 1 | 39.8k | 30.2k | 41.9k |
| 16 B | 8 | 119.7k | 100.4k | 128.2k |
| 1 KiB | 8 | 108.9k | 81.5k | 111.7k |

Pith is ahead of both `grpc-go` (1.03-1.09x) and `tonic` (1.28-1.39x) on all
four rows, including concurrency 8, with lower p99 latency on every row
(`32 / 36 / 153 / 178 us` vs Go `54 / 62 / 173 / 187 us` and Rust
`42 / 48 / 172 / 196 us`).

### Where Pith stands

Across the 61 scored rows of `bench/compare.sh` (62 total rows including
`hash_kernels/none`), Pith beats Go on 44 rows (geometric mean `0.54x`, 1.84x
faster than Go; 42/58 and `0.53x` excluding `search_index` and `levenshtein`)
and beats Rust on 28 rows (geometric mean `0.81x`, 1.24x faster than Rust;
28/58 and `0.79x` excluding `search_index` and `levenshtein`). Pith beats Go on
every direct JSON decoding shape, `list_walk`, both JSON encoding modes,
substring search (`10.60x` faster), regex matching (`3.80-11.56x` faster than
Go's RE2), gzip encoding and decoding, HTTP head parsing (`2.30x` faster),
both TLS 1.3 handshakes (`1.93x` faster) and bulk transfer, `tight_loop`
(`1.20x` faster), `levenshtein` (`1.03x` faster), `closure_calls` (`2.04x`
faster), `search_index/single`, the event ledger, the catalog workload,
`std_pipeline`, generic sorting (both int and string keys), path cleaning
(`2.27x` faster), CSV encoding, string building, hot-set map updates with
every key type, channel fan-out, `task_pingpong`, parallel compute with a
coordinator, spawn-and-await inside tasks (`2.39x` faster), filtered logging,
circuit breaker checks, counter, labeled and histogram metrics, gRPC on all
four rows, HTTP server throughput against `net/http` and HTTP p99 latency at
every connection count, API gateway (plain, ES256 auth, and failover at all
connection counts), and all three `pipeline=1` tiers of the RESP2 KV cache
(`1:32`, `1:128`, `1:256`). It beats Rust on five of six direct JSON decoding
shapes (up to `2.83x` faster on `wide`, ahead on `list`, within 4% on
`nested`), streaming JSON encoding (`writer`, `0.90x` `serde_json`),
`std_pipeline` (`0.92x`), generic string sorting, substring search (`7.28x`
faster), `tight_loop` (`0.83x`), `closure_calls` (`0.69x`),
`map_churn/string_struct` (`0.86x`), pure-Pith gzip compression (`0.54x`
`miniz_oxide`), pure-Pith zstd decoding on every realistic corpus and `json`
encoding against `ruzstd`, all three hot-set map update key types (fastest of
all five languages on both `string` and `bytes` keys, ahead of C and C++),
channels, `task_churn`, `task_pingpong`, `cpu_parallel_sync`, spawning
(`2.80x` faster), circuit breaker checks, all three metrics contention modes,
gRPC on all four rows, HTTP server throughput up to 256 connections (plus p99
latency at all connection counts, tied at 32), API gateway throughput at 64
connections (plain and failover), peak memory across all plain and failover
connection counts, p99 latency at 1024 connections across all three scenarios
(plus every auth tier), and four of five profiles of the RESP2 KV cache.

The largest remaining gaps against Go and Rust come from these areas:

- Protobuf wire codecs (`protobuf_codec/decode` 1.81x Go / 1.37x Rust;
  `encode` 1.20x Go / 1.98x Rust) and DOM JSON encoding against Rust
  (`1.37x` `serde_json`, 2.28x faster than Go).
- Regex matching against Rust's SIMD-prefiltered `regex` crate (`2.01x` on
  `logs` and `1.27x` on `search`, while 3.80-11.56x faster than Go's RE2) and
  pure-Pith gzip decode against Rust (`1.63x` Rust, 0.66x Go).
- Recursive enum trees and refcount drop cascades (`ast_eval`, 1.53x Go /
  1.07x Rust), `search_index` BM25 query loops (`1.04x` Go parallel,
  `1.14-1.16x` Rust), and large heap-valued map churn (`map_churn`,
  `1.17-1.19x` Go; `int_struct` `1.22x` Rust while `string_struct` beats Rust
  at `0.86x`).
- API gateway scaling at 256-1024 connections against Rust `hyper`
  (`735k/678k` vs `801k/962k` req/s), while Pith beats Rust at 64 connections
  (`692k` vs `580k` req/s, 1.4x lower p99), uses 10-33% less peak memory on
  plain forwarding across all three connection counts (and 16-46% less on
  failover), holds lower ES256 auth p99 at every connection count, and holds
  1024-connection p99 below Rust across every scenario (`2.34` vs `3.23 ms`
  plain, `8.26` vs `9.49 ms` auth, and `2.84` vs `23.9 ms` failover, 8.4x
  lower).
- Pipelined KV cache at `16:32` (`11.52M` vs `15.59M` Go and `14.83M` Rust,
  while holding lowest p99 at `78.1 us`) and `16:128` against Go (`21.45M` vs
  `28.72M ops/s`, `441` vs `261 us` p99, while edging out Rust `tokio`'s
  `21.24M` and using `13%` less RSS than Go).
- Per-object allocation and refcount cost (`cyclic_graph` 1.90x Go / 1.63x
  Rust). A `some` optional built outside a getter still gets a heap shell.
- Spawning from the main thread (`green_fanout`, 1.71x Go / 1.06x Rust). Main
  is an OS thread, so its spawns still go through the shared injector instead
  of a worker's own queue.

## Against Blood (v0.0.22)

[Blood](https://blood-lang.org) is another compiled systems-oriented language
with a native code generator. Because Blood compiles through LLVM while Pith
compiles through Cranelift, comparing the two on identical programs shows the
tradeoff between LLVM's loop auto-vectorization and inline value layout and
Cranelift's faster compile times.

### Scope and methodology

To keep the comparison fair, every table below uses exact 1:1 ports on the
same Ryzen 9 9950X box with verified output parity (identical SHA-256 hashes,
checksums, or byte-for-byte stdout):

- Compiler flags: Pith (`perf/stdlib-simd-adoption`, `aac3d97d`, Cranelift
  0.130) with default `pith build`. Blood `v0.0.22` (`#22a8a91f`,
  `BLOOD_CPU=x86-64-v3`) built with both `--release` and `--release --lto=thin`.
  The C reference for CLBG uses GCC 16.2.1 `-O3 -march=x86-64-v3 -lm` (plus
  `-ffp-contract=off` on `mandelbrot`, matching Blood's `bench.toml` so boundary
  pixels match IEEE-754 bit for bit).
- Execution: CLBG kernels and shared runtime benchmarks run pinned to core 0
  (`taskset -c 0`), median of 5 interleaved trials after 1 warmup. CLI tools
  run on the native filesystem, median of 5-7 interleaved warm trials writing
  to a pipe.
- Standard library and maturity: Blood `v0.0.22` ships a compact `std/` (core
  collections, JSON, deflate/gzip/zstd, tasks, sys) alongside first-party
  `pkg/` libraries (`http`, `grpc`, `regex`, `proto`, `sql`, `redis`, `yaml`,
  `toml`, `csv`, `md`, and others) in its monorepo. Blood's own README notes
  pre-alpha status, unaudited crypto/TLS, and open ownership-checker gaps.
  Pith ships HTTP/1.1, HTTP/2, TLS 1.2 and 1.3 (tested against BoGo, Go, and
  rustls, backed by `ring`), gRPC, Postgres, MySQL, Redis, JSON, YAML, TOML,
  XML, CSV, protobuf, regex, markdown, gzip/zstd, JWT/JWKS/OAuth2, metrics,
  and OTLP directly in built-in `std` with static retain/release balance
  verification (`PITH_CHECK_COUNTS`). Because Blood has no matching ports in
  our HTTP, gateway, gRPC, or RESP2 KV server harnesses, those suites remain
  Pith vs Go vs Rust above.

### CLBG compute kernels

Strict 1:1 single-threaded ports of the five Computer Language Benchmarks Game
kernels from Blood's `clbg-kernels` benchmark suite, using the same `N` values
and verified against the canonical SHA-256 outputs in `bench.toml`:

| kernel | N | pith ms | blood (`--release`) ms | blood (`--lto=thin`) ms | gcc `-O3` ms | pith/blood | pith/c | build pith / blood (s) |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| `nbody` | `5000000` | 182.7 | 108.2 | 108.1 | 185.3 | 1.69x | 0.99x | 0.04 / 0.12 |
| `spectral-norm` | `2500` | 254.8 | 183.4 | 182.9 | 180.4 | 1.39x | 1.41x | 0.04 / 0.12 |
| `fannkuch-redux` | `10` | 165.8 | 152.6 | 147.8 | 143.9 | 1.09x | 1.15x | 0.04 / 0.12 |
| `mandelbrot` | `4000` | 631.8 | 570.0 | 569.5 | 538.8 | 1.11x | 1.17x | 0.07 / 0.12 |
| `binary-trees` | `16` | 337.0 | 166.2 | 164.5 | 136.4 | 2.03x | 2.47x | 0.03 / 0.11 |

Pith stays within 9-12% of Blood on `fannkuch-redux` and `mandelbrot`, and
edges out `gcc -O3` on `nbody` (`182.7` vs `185.3 ms`). Blood pulls ahead on
`nbody` (`108.2 ms`) and `spectral-norm` (`183.4 ms`) because LLVM
auto-vectorizes the floating-point inner loops (`vsqrtpd` / packed SIMD), and
on `binary-trees` (`166.2 ms`) because Blood allocates non-atomic 24-byte node
cells from a thread-local slab (`rt_slab`) whereas Pith allocates
atomic-refcounted heap structs. Pith compiles all five kernels from scratch in
`0.03-0.07 s` (Cranelift) vs `0.11-0.12 s` warm (`0.12-0.30 s` cold) for Blood
(LLVM with its content-addressed build store).

### Shared runtime and stdlib benchmarks

Exact 1:1 Blood ports of Pith's core runtime, JSON encoding, map, AST, and DP
benchmarks, running the same arguments and verifying identical checksums:

| benchmark | args | pith ms | blood (`--release`) ms | blood (`--lto=thin`) ms | pith/blood | pith/blood-lto |
|---|---|---:|---:|---:|---:|---:|
| `tight_loop` | `2000000000` | 294.1 | 386.1 | 386.8 | 0.76x | 0.76x |
| `map_update/string` (100k keys) | `string 5000000 100000` | 62.1 | 67.9 | 62.7 | 0.92x | 0.99x |
| `json_encode/writer` | `20000` | 51.9 | 47.0 | 51.7 | 1.10x | 1.00x |
| `ast_eval` | `12 800` | 139.5 | 119.5 | 113.2 | 1.17x | 1.23x |
| `map_update/int` (64 keys) | `int 100000000 64` | 286.1 | 244.0 | 246.4 | 1.17x | 1.16x |
| `map_update/string` (64 keys) | `string 50000000 64` | 336.4 | 245.5 | 247.9 | 1.37x | 1.36x |
| `levenshtein` | `80 350 650` | 1257.5 | 907.6 | 910.4 | 1.39x | 1.38x |
| `map_update/string` (1k keys) | `string 5000000 1000` | 37.7 | 26.5 | 26.6 | 1.42x | 1.42x |
| `map_churn/string_struct` | `string_struct 60000 16` | 162.4 | 77.7 | 71.1 | 2.09x | 2.28x |
| `map_churn/int_struct` | `int_struct 100000 20` | 244.2 | 77.3 | 75.9 | 3.16x | 3.22x |

These rows were measured when `pith build` compiled for the build machine's own
CPU. It now compiles for any CPU of the architecture, and `PITH_CPU=native` gives
the old behavior. On the same machine that moves `tight_loop` from `306.6` to
`353.0 ms` and `protobuf_codec` from `24.6` to `26.2 ms`, and leaves
`map_update`, `map_churn`, `levenshtein` and the command-line tools within
about 5%.

Pith beats Blood on `tight_loop` (`0.76x`) and `map_update/string` at 100k
keys (`0.92x` `--release`, `0.99x` `--lto=thin`), ties `--lto=thin` on
`json_encode/writer` (`1.00x`, `1.10x` `--release`), and sits within 17% on
`ast_eval` and `map_update/int` (64 keys). Blood leads on L1-resident
`map_update` (`1.17-1.42x`), `levenshtein` (`1.39x`, LLVM codegen), and
`map_churn` (`2.09-3.16x`), where Blood stores `Record` structs inline inside
hash table slots instead of separately heap-allocated reference-counted
structs.

### Standalone CLI tools

Pith's five bundled CLI tools (`tools/{pgrep,pjq,pawk,pfd,pdu}`) compared
against Blood `v0.0.22`'s first-party CLI apps (`bgrep`, `bjq`, `bawk2`,
`bfd`, `bdu`) and standard system tools (`ripgrep 16.0.0`, `GNU grep 3.12`,
`jq 1.8.2`, `GNU awk 5.4.1`, `fd 10.5.2`, `GNU find 4.11.0`, `GNU du 9.12`).
Full per-tool tables live in each tool's README (`tools/*/README.md`).

Two scope notes apply to the CLI comparison:

- `pgrep` deliberately uses chunked `pread(2)` instead of `mmap` so concurrent
  file truncation cannot raise `SIGBUS`, which costs one kernel copy (~3-4 ms
  on a 102 MB file) compared to `bgrep`'s parallel `mmap` scans.
- `pjq` and `pawk` cover focused filter, projection, substitution, and
  aggregation workflows (with optional `-w` multi-worker chunking) rather than
  the full `jq` and POSIX AWK scripting languages that `jq`/`bjq` and
  `gawk`/`bawk2` implement. On `pjq --count` and `--sum`, `bjq` and `jq` run
  streaming `reduce (inputs | select(...))`.

Selected representative rows (all verified for identical output or match
counts, median of 5-7 interleaved warm runs):

| tool / workload | pith tool | blood tool | system tool(s) |
|---|---:|---:|---:|
| `pgrep` `std/` literal `-l` | 2.50 ms | 2.40 ms (`bgrep`) | 4.09 ms (`rg`), 4.47 ms (`grep`) |
| `pgrep` `/usr/include` literal `-l` | 178.77 ms | 146.18 ms (`bgrep`) | 133.48 ms (`rg`), 655.80 ms (`grep`) |
| `pgrep` 102 MB literal `-c` (1w / default) | 7.92 / 11.04 ms | 6.41 / 4.03 ms (`bgrep`) | 7.64 / 8.04 ms (`rg`), 25.78 / 25.54 ms (`grep`) |
| `pgrep` 102 MB `-i` literal `-c` | 12.39 ms | 5.82 ms (`bgrep`) | 34.25 ms (`rg`), 52.66 ms (`grep`) |
| `pgrep` 102 MB regex `ERROR\|WARN` `-c` | 11.37 ms | 4.21 ms (`bgrep`) | 10.54 ms (`rg`), 6.45 ms (`grep`) |
| `pjq` 500k NDJSON filter + `-r` extract | 91.57 ms | 45.16 ms (`bjq`) | 520.03 ms (`jq`) |
| `pjq` 500k NDJSON filter + `-c` proj | 114.26 ms | 51.02 ms (`bjq`) | 630.61 ms (`jq`) |
| `pjq` 500k NDJSON filter + sum (1w / `-w 8`) | 91.10 / 27.49 ms | 242.58 / 239.61 ms (`bjq`) | 536.19 / 540.42 ms (`jq`) |
| `pjq` 100k JSON array `.[]` filter + `-r` | 21.58 ms | 10.90 ms (`bjq`) | 133.39 ms (`jq`) |
| `pawk` 500k TSV filter + sum `$6` (1w / `-w 8`) | 17.17 / 9.07 ms | 24.87 / 25.33 ms (`bawk2`) | 195.68 / 195.72 ms (`gawk`) |
| `pawk` 500k TSV filter + sum + `gsub` (1w / `-w 8`) | 18.95 / 8.99 ms | 36.94 / 37.07 ms (`bawk2`) | 239.75 / 239.22 ms (`gawk`) |
| `pfd` `std/` all files | 0.75 ms | 0.84 ms (`bfd`) | 4.37 ms (`fd`), 0.96 ms (`find`) |
| `pfd` `/usr/include` `.h` files (multi / 1w) | 16.87 / 45.25 ms | 13.27 / 49.35 ms (`bfd`) | 16.49 / 69.81 ms (`fd`), 65.88 / 56.62 ms (`find`) |
| `pdu` `std/` apparent bytes (`-sb`) | 0.80 ms | 1.17 ms (`bdu`) | 0.81 ms (`du`) |
| `pdu` `/usr/share/doc` apparent bytes (`-sb`) | 5.42 ms | 3.96 ms (`bdu`) | 14.68 ms (`du`) |
| `pdu` `/usr/include` apparent bytes (`-sb`, multi / 1w) | 18.24 / 70.98 ms | 13.96 / 71.62 ms (`bdu`) | 75.59 / 77.43 ms (`du`) |

On `pdu`, `/usr/share/doc` (`267,402,265` B), `std/` (`5,128,177` B),
`self-host/` (`50,522,411` B), and `/usr/include` (`493,150,079` B, both
multi-worker and `-w 1`) match `bdu` and GNU `du` to the exact byte. The
`aac3d97d` sweep originally measured multi-worker `pdu /usr/include -sb` at
`20.15 ms` with a ~2.1 KB cross-worker hardlink double-count; PR #1632
(`bbfaf451`) added cross-worker hardlink deduplication via
`fs.tree_usage_dedup` and `list_dir_slab(..., 9)` `'H'` records (fixing both
multi-worker `-sb` and `-d 1` to exact byte parity) while bringing 16w `pdu
/usr/include -sb` down from `20.15` to `18.24 ms`, and also sped up 1w `pgrep`
102 MB regex `ERROR|WARN` from `15.32` to `10.97 ms`.

## API gateway (2026-12-24)

The 2026-12-24 sweep (the setup above, on `perf/stdlib-simd-adoption`
`aac3d97d`, three rotated 5-second trials per row) measured these for plain
forwarding:

| conns | pith req/s | go req/s | rust req/s | pith p99 | go p99 | rust p99 | pith / go / rust peak rss |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 64 | 692k | 285k | 580k | 0.16 ms | 0.95 ms | 0.22 ms | 10.9 / 21.9 / 12.2 MB |
| 256 | 735k | 400k | 801k | 0.54 ms | 4.51 ms | 0.53 ms | 17.7 / 36.1 / 24.3 MB |
| 1024 | 678k | 352k | 962k | 2.34 ms | 21.0 ms | 3.23 ms | 42.5 / 98.0 / 63.6 MB |

With an ES256 token checked at the edge, Pith handles 2.43x Go's rate at 64
connections (213k vs 88k, Rust 236k) and 1.36-1.37x Go at 256 and 1024
(217k vs 160k and 207k vs 151k; Rust 248k and 252k), with lower p99 than both
Go and Rust at every connection count (0.54, 1.68, and 8.26 ms vs Go 3.40,
6.12, and 18.9 ms, Rust 0.66, 1.87, and 9.49 ms). With a backend killed a third
of the way through, none of the three failed a request, Pith beat Rust at 64
connections (581k vs 565k req/s; 596k/552k at 256/1024 vs Go 392k/350k and
Rust 634k/640k), and held failover p99 8.4x lower than Rust at 1024 connections
(0.21, 0.60, and 2.84 ms vs Go 0.89, 4.24, and 21.1 ms, and Rust 0.26, 0.58,
and 23.9 ms) at 46.2 MB vs 94.2 MB / 85.0 MB RSS at 1024 connections.

## Pipelined RESP2 KV cache (2026-12-24)

On 2026-12-24 on `perf/stdlib-simd-adoption` (`aac3d97d`, Ryzen 9 9950X,
server pinned to CCD 0 `CPUs 0-7,16-23`, client pinned to CCD 1
`CPUs 8-15,24-31`, 16 workers via `PITH_GREEN_WORKERS`, `GOMAXPROCS`, and
`TOKIO_WORKERS`; Go 1.27.5, Rust 1.100.1 + `tokio`; `max_keys = 65536`,
`100,000` keys, `64`-byte values; median of 3 interleaved trials of `5s`
measured + `1s` warmup with rotating arm order, 0 errors across all 45 runs):

| profile (`pipe:conns`) | arm | ops/s | p50 us | p99 us | rss MB | hwm MB | pith/arm |
|---|---|---:|---:|---:|---:|---:|---:|
| `1:32` | pith | 1,107,651 | 25.3 | 106.5 | 26.8 | 26.8 | 1.00x |
| `1:32` | go | 1,033,250 | 27.2 | 96.5 | 34.0 | 34.0 | 1.07x |
| `1:32` | rust | 985,125 | 29.7 | 108.4 | 21.0 | 21.0 | 1.12x |
| `1:128` | pith | 2,177,815 | 53.9 | 155.2 | 29.2 | 29.2 | 1.00x |
| `1:128` | go | 1,953,516 | 57.1 | 176.4 | 38.1 | 38.1 | 1.11x |
| `1:128` | rust | 1,570,491 | 76.9 | 181.2 | 22.2 | 22.2 | 1.39x |
| `1:256` | pith | 2,322,916 | 106.5 | 225.6 | 32.5 | 32.5 | 1.00x |
| `1:256` | go | 2,242,641 | 105.1 | 229.3 | 46.5 | 46.5 | 1.04x |
| `1:256` | rust | 1,853,768 | 130.8 | 282.7 | 23.9 | 23.9 | 1.25x |
| `16:32` | pith | 11,517,468 | 48.8 | 78.1 | 28.7 | 28.7 | 1.00x |
| `16:32` | go | 15,589,715 | 28.2 | 112.2 | 36.9 | 36.9 | 0.74x |
| `16:32` | rust | 14,832,617 | 30.3 | 143.7 | 21.2 | 21.2 | 0.78x |
| `16:128` | pith | 21,453,894 | 83.3 | 440.6 | 36.9 | 36.9 | 1.00x |
| `16:128` | go | 28,719,897 | 61.5 | 261.0 | 42.4 | 42.4 | 0.75x |
| `16:128` | rust | 21,243,212 | 89.8 | 282.0 | 22.5 | 22.5 | 1.01x |

What this benchmark isolates (and what `#1571` and `#1583` improved):

- **Non-pipelined request/response (`pipeline = 1`)**: Pith beats Go on all
  three tiers (`1:32`, `1:128`, `1:256`, `1.04-1.11x`), beats Rust `tokio`
  across all three tiers (`1.12-1.39x`), holds the lowest p99 at `1:128` and
  `1:256` (`155.2` and `225.6 us`), and uses `21-30%` less RSS than Go.
- **Pipelined throughput (`pipeline = 16`)**: After `#1571` replaced
  green-mutex wake-all with FIFO wake-one + bounded multi-worker TTAS spin +
  cache-line isolation (`runtime/src/concurrency/mutex.rs`) and fused
  zero-copy `Bytes`-slice map probes and `ByteBuffer` TCP flushes, and `#1583`
  ensured all configured green workers start on `netpoll` reactor activation,
  Pith measures `11.52M ops/s` at `16:32` (`0.74x` Go, `0.78x` Rust, while
  still holding the lowest p99 at `78.1 us` vs Go `112.2` and Rust `143.7 us`)
  and `21.45M ops/s` at `16:128` (`0.75x` Go, `1.01x` Rust `tokio`, `13%` less
  RSS than Go).
- **Remaining gap to Go on `16:128`**: under Zipf `s = 1.05`, the hottest key
  hits shard 0 on ~9.4% of all traffic with `2048` ops in flight; each Pith
  shard lookup still pays atomic `pith_sync_retain/release` on `shard_mu[sh]`
  and `pith_struct_retain/release` on `shards[sh]` around the critical section.
- **Default map hashers**: every arm uses its language's standard hash map with
  no third-party hashers: Pith's `Map` uses `hashbrown` (`ahash`, keyed per
  process), Go's `map` uses built-in AES/wyhash, and Rust's
  `std::collections::HashMap` uses SipHash-1-3.
- **Memory safety and leak checks**: `PITH_CHECK_COUNTS=1` passes on
  `bench/kv_server.pith` with zero errors, `PITH_QUARANTINE=1` passes `--verify`
  plus `5.18M` live operations with 0 errors and empty stderr, Loom model
  checking (`make loom-check`) verifies the 2-bit wake-one mutex state machine
  across all 18 models, and a 9-second steady-state RSS check (`16:64`,
  `165.2M` mutating ops under continuous LRU eviction) stays flat at `29.2 MB`.

## Search index phases (2026-12-10)

Phase breakdown and peak RSS (median of 3 pinned runs):

| mode | arm | gen ms | index ms | query ms | total ms | peak rss |
|---|---|---:|---:|---:|---:|---:|
| `single` (40k docs, 12k queries, 1.79M postings) | pith | 38 | 166 | 373 | 580 | 95.4 MB |
| | go | 37 | 94 | 198 | 328 | 125.8 MB |
| | rust | 23 | 71 | 197 | 292 | 89.3 MB |
| | c++ | 24 | 76 | 187 | 288 | 90.2 MB |
| `parallel` (25k docs, 160k queries, 16 workers) | pith | 25 | 105 | 297 | 428 | 56.5 MB |
| | go | 24 | 58 | 148 | 231 | 79.1 MB |
| | rust | 15 | 44 | 137 | 197 | 54.7 MB |
| | c++ | 15 | 48 | 130 | 194 | 56.2 MB |

What this benchmark isolates:

- **Memory footprint**: Pith's deterministic reference counting stays within
  1-7% of Rust and C++ (`95.4` vs `89.3 / 90.2 MB` single, `56.5` vs
  `54.7 / 56.2 MB` parallel) and uses 24-29% less peak memory than Go's GC
  (`125.8` and `79.1 MB`).
- **Corpus generation**: Pith matches Go (`38` vs `37 ms`) and sits 1.6x behind
  Rust and C++.
- **Index build**: Pith is 1.77x behind Go and 2.2-2.3x behind Rust and C++,
  mainly because `doc.substring(start, end)` allocates a fresh `String` per
  token (~1.92M tokens) whereas Go, Rust, and C++ borrow a zero-alloc slice
  during the `vocab_id` map lookup.
- **Query loops and parallel scaling**: Pith is 1.88-1.99x behind Go, Rust,
  and C++ single-threaded (reflecting per-iteration preemption polls, checked
  integer arithmetic, bounds checks inside posting merges, and uninlined heap
  helpers) and holds a similar 2.0-2.3x ratio across 16 workers sharing the
  `frozen` index zero-copy.

## Guarded locking against its base (2026-11-06)

The guarded-locking stack (#1324, #1325, #1326) adds `locked` blocks, `guard`
blocks, `holding` functions and the E309 lint, and moves std's lock and unlock
pairs into blocks and its shared state into guard blocks. The tip of the stack
was measured against a1754077, the main commit the stack branched from, on the
setup above.

The cross-language suite ran once on each tree. 41 of its 46 Pith rows are
within 2 percent of each other, and three more are 2.6 to 3.4 percent faster
on the stack (`lock_sweep/labels`, `catalog_workload`, `lock_sweep/readfile`).
The other two moved further and were raced, 21 interleaved rounds each:

| benchmark | base | stack | change |
|---|---:|---:|---:|
| lock_sweep/spawn | 47.3 ms [37.0-48.2] | 45.5 ms [36.0-46.6] | -3.9% |
| substring_search/absent | 0.9 ms | 0.9 ms | +1.1% |

`lock_sweep/spawn` has two modes, near 37 ms and near 47 ms, and the base's
suite run happened to land on the faster one.

The HTTP sweep and the gateway alternated base and stack runs, three each, with
five more gateway runs at 1024 connections because its p99 there swings by a
millisecond from run to run. Medians:

| http server | base req/s | stack req/s | base p99 | stack p99 |
|---:|---:|---:|---:|---:|
| 32 | 1.17M | 1.16M | 53 us | 53 us |
| 128 | 1.85M | 1.80M | 110 us | 109 us |
| 256 | 1.93M | 1.94M | 196 us | 185 us |
| 1024 | 1.93M | 1.94M | 990 us | 870 us |

| gateway | conns | base req/s | stack req/s | base p99 | stack p99 |
|---|---:|---:|---:|---:|---:|
| plain | 64 | 472k | 469k | 276 us | 262 us |
| plain | 256 | 485k | 484k | 950 us | 1060 us |
| plain | 1024 | 465k | 467k | 4.3 ms | 4.5 ms |
| auth | 64 | 150k | 150k | 789 us | 777 us |
| auth | 256 | 152k | 153k | 3.4 ms | 3.0 ms |
| auth | 1024 | 147k | 147k | 10.3 ms | 11.6 ms |
| failure | 1024 | 407k | 406k | 4.2 ms | 4.1 ms |

The gateway's peak memory moved by under 3 percent in every row, and no
request failed in either tree.

The gRPC Pith client ran five rounds against the grpc-go server, alternating
trees, with the server pinned to CPUs 8-15,24-31 and the client to 0-7,16-23:

| payload | concurrency | base | stack |
|---|---:|---:|---:|
| 16 B | 1 | 37.8k | 37.7k |
| 1 KiB | 1 | 35.3k | 37.0k |
| 16 B | 8 | 103.1k | 103.6k |
| 1 KiB | 8 | 83.7k | 84.0k |

Checking costs a little more, since the checker now walks each body with a set
of held mutexes. Both compilers ran on the base tree's sources for seven
interleaved rounds:

| job | base | stack | change |
|---|---:|---:|---:|
| `pith check self-host/ir_emitter_core.pith` | 278 ms | 282 ms | +1.4% |
| `pith check std/net/http.pith` | 273 ms | 277 ms | +1.4% |
| `pith build self-host/pith_main.pith` | 1206 ms | 1208 ms | +0.1% |

The regression suite passed on the stack, memcheck and AddressSanitizer
included. ThreadSanitizer reports the same findings on both trees: a race on a
test's own global in `test_tls_server_config_release`, thread leaks in
`test_task_handle_scope` and the HTTP/2 connection tests, and the intermittent
HTTP/2 client race.

## Against a minimal Go server (2026-10-25)

`bench/http_sweep.sh` runs four servers on the same `/item?id=N` route and
body: Pith's std.net.http (`bench/http_server.pith`), Go's net/http
(`bench/http_server.go`), a minimal Go server on net and bufio
(`bench/http_server_min.go`), and fasthttp (`bench/fasthttp`). The server runs
on one CCD of the 9950X (CPUs 0-7,16-23, with 16 workers or GOMAXPROCS=16) and
wrk runs on the other with 16 threads. The table has the median req/s and p99
of 3 interleaved 10-second runs on main at 2c531be4:

| conns | pith | net/http | minimal go | fasthttp |
|---:|---:|---:|---:|---:|
| 32 | 1.19M, 51 µs | 746k, 302 µs | 1.33M, 314 µs | 1.33M, 315 µs |
| 128 | 1.71M, 140 µs | 779k, 1.36 ms | 2.18M, 509 µs | 2.15M, 512 µs |
| 256 | 1.77M, 235 µs | 987k, 1.92 ms | 2.20M, 823 µs | 2.18M, 880 µs |
| 1024 | 1.75M, 1.14 ms | 1.16M, 4.11 ms | 2.26M, 1.67 ms | 2.18M, 2.11 ms |

Pith serves about 80% as many requests as the minimal Go server from 128
connections up, and 90% at 32. It serves 1.5 to 2.2 times as many as
net/http, and its p99 is the lowest of the four at every connection count.

The sweep needs all 16 wrk threads. With 8, its old default, wrk held the
minimal Go server and fasthttp near 1.65M req/s, with the minimal Go server's
CPUs about 24% idle, and Pith read 5% ahead of them at 1024 connections. With
16, the minimal Go server is about 6.5% idle at 1024 connections and Pith
about 0.5%, so both are close to CPU bound. The difference is user-space CPU:
#1188 measured 3.2 µs per request for Pith against 1.5 µs for the minimal Go
server, with about the same kernel time for both.

```
WRK=wrk PITH=./target/release/pith bench/http_sweep.sh
```

## Scaling to 32 hardware threads (2026-10-23)

Every figure above this section came from a two-core box. On a 32-thread
Ryzen 9 9950X the green backend starts 32 workers by default, and several
benchmarks ran slower than they did with 4. These are the medians from one
script, run the same way against `main` before and after the scaling fixes:

| benchmark (32 workers unless noted) | before | after |
|---|---:|---:|
| `http_server`, `wrk -t 8 -c 256` | 36k req/s, p99 326 ms | 884k req/s, p99 1.7 ms |
| `http_server_mt`, same load | 36k req/s | 876k req/s |
| `web_hello`, same load | 30k req/s | 716k req/s |
| `http_server_go`, same load | 607k req/s | 615k req/s |
| `green_fanout 200000` | 9,484 ms | 146 ms |
| `green_fanout 200000`, 1 worker | 86-319 ms | 94-361 ms |
| `task_pingpong` | 538 ms | 57 ms |
| `task_pingpong_trials 200 20000`, pairs split | 96% | 2% |
| `chan_fanout 1000000` | 107-129 ms | 93-109 ms |
| `cpu_parallel_sync 200 200000` | 269-380 ms | 351-380 ms |

The single-threaded benchmarks (event ledger, std pipeline, catalog
workload, generic sort, string buffer, zstd) did not move. `green_fanout`
and `chan_fanout` swing by 2x or more between runs on this machine, so their
rows are ranges or medians of interleaved runs, not single readings.

Four problems caused the slowdown, and each fix was measured on its own:

- A fresh spawn woke every worker. One took the task and the other 31
  scanned all 32 queues under their locks and parked again, which cost about
  28 park/wake round trips per spawned task. The scheduler now wakes a
  single searching worker, which hands the search on when more work is
  queued (Go's spinning-worker rule), and idle workers read queue lengths
  from atomics instead of locking every queue.
- Every list and map allocation and free took one global lock in the
  runtime's handle registry. Sharding it 64 ways raised HTTP at 4 workers
  from 141k to 350k req/s.
- Every buffered read and write in `std.io` took one process-wide mutex,
  although the state it guarded is per task. With it removed and the old
  scheduler kept, HTTP at 32 workers reached 272k req/s on 6 cores, capped
  by the next item.
- One reactor thread served every socket, behind one registry lock that
  every wait took. Each worker now has its own epoll poller and parks in it,
  so a socket that becomes ready wakes the worker that owns its task.

With only the two lock fixes, HTTP at 32 workers reads 272k req/s, and with only
the scheduler and poller changes, 57k.

To check a change for this kind of regression, sweep the worker count. A
benchmark that gets slower as workers are added has a shared bottleneck:

```
for w in 1 4 8 16 32; do PITH_GREEN_WORKERS=$w ./bench/green_fanout 200000; done
PITH_GREEN_STATS=1 ./bench/green_fanout 50000   # worker-parks should be near the task count
```

One known gap remains. A task still pins to the worker that first runs it,
so connections land on whichever workers are awake when they arrive: with 32
connections on 32 workers, 13 workers did all the work. Letting idle
workers take part of a busy worker's pinned backlog evened the spread but
did not raise throughput here, because `wrk` ran on the same machine and
used the cores the idle workers would have had. It needs a separate client
machine to measure.

## Global lock sweep (2026-10-24)

After the scaling work above, `bench/lock_sweep.pith` measures shared state
that the HTTP benchmarks do not exercise. Every mode does the same total work
split across `tasks` tasks, so state that scales prints the same time or less
as tasks are added, and state behind one lock prints more:

```
pith build bench/lock_sweep.pith
./bench/lock_sweep spawn 1 1600000
./bench/lock_sweep spawn 32 1600000
```

`bench/tls_server.pith` is `http_server`'s shape over TLS, with the
live-test fixture certificate. Load it with `wrk https://127.0.0.1:<port>/`.

On the 32-thread Ryzen 9 9950X, at 32 workers, before and after the sweep:

| benchmark | before | after |
|---|---:|---:|
| `http_server`, `wrk -t 8 -c 256` | 870k req/s | 1.19M req/s |
| `web_hello`, same load | 696k req/s | 1.04M req/s |
| `tls_server`, same load, keep-alive | 138k req/s | 1.11M req/s |
| `lock_sweep log`: filtered `log.debug`, 1 / 32 tasks | 172 / 431 ms | 32 / 17 ms |
| `lock_sweep spawn`: spawn and await, 1 / 32 tasks | 885 / 2,741 ms | 725 / 157 ms |
| `lock_sweep breaker`: a breaker per task, 1 / 32 tasks | 71 / 1,711 ms | 55 / 23 ms |
| `lock_sweep trace`: span start and end, 1 / 32 tasks | 7,596 / 4,531 ms | 5,870 / 968 ms |
| `lock_sweep labels`: labeled counter write, 1 / 32 tasks | 4,090 / 1,816 ms | 4,080 / 477 ms |
| `metrics_contention 5 4000000 32 labels` | 40,135 ms | 1,198 ms |

Each row was a single global lock on a per-operation path:

- The handle registry still had a lock per shard on every list allocation and
  free, and maps and sets registered there although nothing ever read their
  entries. Maps and sets no longer register, and the list registry uses a
  cheap hash and 256 shards.
- Every `AtomicInt` operation validated its handle through that registry, so
  the lock-free integer took a lock. Cells are now checked by magic word.
- The green task slab had one lock for every spawn, finish and reclaim, and
  the stack pool one for every stack taken and returned. The slab is sharded
  by blocks of task IDs, and each worker keeps its own stack cache.
- `log.debug` took the settings lock before checking the level. The level is
  now mirrored in an atomic and checked first.
- Every rate limiter and circuit breaker shared one module lock. Each now
  has its own.
- `uuid.v7` took a mutex for its counter, twice per root trace span. It is now
  one atomic. Secure random bytes opened `/dev/urandom` per call, and the
  open and close contended on the process's fd table. On Linux it now uses
  `getrandom`. The finished-span buffer is sharded by trace ID.
- Every labeled metric write resolved its series under the shard lock of
  that series, so tasks writing one hot series queued on one lock. Each task
  now caches the series it has resolved.
- Every TLS read and write looked its connection up in one map under one
  lock. The registry is sharded by handle.

Two limits the sweep found are not locks. TLS handshakes are CPU-bound in
RSA-PSS signing and SHA-2, and reach about 14k per second at 32 workers.
`lock_sweep readfile` stops scaling at 4 tasks, the file pool's thread cap,
and a larger cap made it slower, because jobs then landed on sleeping pool
threads instead of spinning ones. The `readfile` mode also exposed a lost wake
in the blocking pool that could park a task forever. That fix is separate.

The remaining module-wide locks are in `std.web.session` (every session
access), the Postgres and MySQL pool registries (every acquire and release),
`std.crypto.jwks`, gRPC stream tracking and `std.shutdown`. None appeared in
the profiles above, but none of these benchmarks exercises them.

## Everyday stdlib hot paths (2026-12-16)

`bench/app_std.pith` covers common application stdlib paths outside the
cross-language suite in `bench/compare.list`: UUID v4/v7 generation and
parsing, hex decoding, structured JSON logging to a file, 100-route web
dispatch with global and scoped middleware, CSV parsing, and HTML template
rendering. `bench/check_everyday.sh` runs both `bench/app_std.pith` and
edit-compile-check timings (`build_small_ms`, `check_app_std_ms`,
`build_app_std_ms`) against `bench/everyday_baseline.tsv` to catch regressions:

```
./bench/check_everyday.sh
```

Pure-Pith stdlib tuning (no runtime or compiler changes), median of 3 trials:

| benchmark | before | after | speedup |
|---|---:|---:|---:|
| `uuid_v4` (`n=50000`) | 23 ms | 9 ms | 2.6x |
| `uuid_v7` (`n=50000`) | 25 ms | 8 ms | 3.1x |
| `uuid_parse` (`n=100000`) | 82 ms | 31 ms | 2.6x |
| `hex_decode` (`n=100000`, 64-char) | 83 ms | 11 ms | 7.5x |
| `log_json_file` (`n=5000`, 4 fields to file) | 35 ms | 25 ms | 1.4x |
| `web_route_100` (`n=20000`, 100 routes + middleware) | 63 ms | 9 ms | 7.0x |
| `csv_parse_50r` (`n=2000` x 50 rows) | 41 ms | 17 ms | 2.4x |
| `template_render` (`n=10000`, loop + HTML escaping) | 17 ms | 11 ms | 1.5x |

Also included in the same pass (not timed in `app_std.pith`): coalescing
`Parse + Bind + Describe + Execute + Sync` into one write in `std.postgres`
extended queries and switching `RowDescription` / `DataRow` column decoding to
`bytes.index_of_byte_from` and `bytes.substring_utf8`.

## Developer edit-compile-check loop (2026-12-16)

Profiling `pith check bench/app_std.pith` and `pith build bench/app_std.pith`
(60 transitive `std/` modules) showed `ir_driver` accounted for 87% of total
build wall time (Cranelift + linking was ~115-128 ms):

| metric | before | after | speedup |
|---|---:|---:|---:|
| `check_app_std_ms` (`pith check`) | 390 ms | 310 ms | 1.26x (-21%) |
| `build_app_std_ms` (`pith build`) | 985 ms | 662 ms | 1.49x (-33%) |
| `app_std.ir` emitted functions | 3,591 | 1,091 | 3.3x fewer |
| `app_std.ir` lines | 123,154 | 90,697 | -26% |
| `self-host/bootstrap/ir_driver.ir` | - | -30,079 lines | smaller seed |

What drove the win:

- Strip top-level `test "..."` blocks from imported modules in `driver.pith`
  before lexing (preserving line numbers and multi-line bracket depth), avoiding
  lexing, parsing, and type-checking ~21k lines of `std/` test blocks on every
  check/build.
- Emit non-generic optional, struct, and enum destructors, tracers, and
  boxed-enum equality helpers on demand (only when referenced by an emitted
  body), skipping empty `__cc_register_tracers_mN` startup functions in imported
  modules.
- Seed `Drop.drop` methods and struct/enum field defaults in `program_graph.pith`
  only when their type is reached (recursing through struct fields, enum
  variants, tuples, and function types), and skip unreachable functions in
  `ir_alpha_rename_module` and `ir_walk_module_fns`.
- Cache per-root struct/enum declarations, imported free-function return
  signatures, and imported impl method signatures across modules in
  `ir_metadata_collect.pith`, eliminating O(M^2) metadata re-collection (`p2`
  dropped from 134 ms to 30 ms), and skip full emission for dead imported
  modules.
- Added `PITH_TIMINGS=1` phase reporting in `ir_driver.pith`.

