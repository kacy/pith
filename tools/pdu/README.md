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

These are medians of 9 runs in milliseconds from 2026-12-27 (`81b37144`) on a
Ryzen 9 9950X, start of the process included. `bench/tools_bench.py` runs the
programs in turns, writes their output to a pipe, and checks that it matches.
"LLVM" is the tool built with the experimental LLVM backend. The other programs
are Blood 0.0.23's `bdu` and GNU du 9.12.

| workload | Cranelift | LLVM | bdu | du |
|---|---:|---:|---:|---:|
| /usr/share/doc -sb | 2.45 | 2.45 | 2.22 | 7.46 |
| std/ -sb | 0.54 | 0.56 | 0.91 | 0.42 |
| /usr/include -sb | 6.67 | 6.64 | 16.02 | 36.92 |
| /usr/include -b -d 1 | 6.75 | 6.50 | 16.70 | 37.21 |
| /usr/include -sb (1 worker) | 38.50 | 37.97 | 37.01 | 39.42 |

In `/usr/include`, `pdu` takes 18% of the time of `du` and 42% of the time of
`bdu` with several workers, and about the same time with one. In a small tree
such as `std/`, `du` is the fastest. The totals match to the byte. A file with
several hard links counts once, also when different workers find the links.

## Testing

```sh
pith test tools/pdu/pdu_test.pith
```
