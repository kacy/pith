# pdu

Fast parallel disk usage estimator written in Pith.

Walks directory trees in parallel with `std.fs.dir_slab` (packed zero-`stat` directory classification with per-file sizing and `'H'` hardlink records) and `std.fs.tree_usage_dedup` over green-thread workers, deduplicating hardlinks accurately across single-worker, multi-worker, `-d 1`, and multi-root runs. A total that does not fit in 64 bits is an error with exit status 2.

## Build

```sh
pith build tools/pdu/pdu.pith
```

## Usage

```sh
# Summarize apparent byte total (like du -sb)
./tools/pdu/pdu -sb /usr/include

# Human-readable summary
./tools/pdu/pdu -sh /usr/include

# Per-subdirectory breakdown up to depth 1
./tools/pdu/pdu -d 1 -h .
```

## Benchmarks

These are medians of 7 runs in milliseconds from 2027-01-01 (`0734d0b5`) on a
Ryzen 9 9950X, start of the process included. `bench/tools_bench.py` runs the
programs in turns, writes their output to a pipe, and checks that it matches.
"LLVM" is the tool built with `pith build --release`. The other programs
are Blood 0.0.25's `bdu` and GNU du 9.12.

| workload | Cranelift | LLVM | bdu | du |
|---|---:|---:|---:|---:|
| /usr/share/doc -sb | 2.24 | 2.29 | 2.22 | 7.01 |
| std/ -sb | 0.58 | 0.60 | 0.94 | 0.45 |
| /usr/include -sb | 6.23 | 6.29 | 15.07 | 36.82 |
| /usr/include -b -d 1 | 6.45 | 6.45 | 17.19 | 37.36 |
| /usr/include -sb (1 worker) | 34.88 | 37.80 | 33.84 | 37.69 |

In `/usr/include`, `pdu` takes 17% of the time of `du` and 38% to 42% of the
time of `bdu` with several workers, and runs level with `du` (3% to 12% behind
`bdu`) with one. In a small tree such as `std/`, `du` is the fastest. The
totals match to the byte. A file with several hard links counts once, also
when different workers find the links.

## Testing

```sh
pith test tools/pdu/pdu_test.pith
```
