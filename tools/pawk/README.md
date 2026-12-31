# pawk

Zero-allocation delimited text processor written in Pith.

Scans lines in a single pass with SIMD `std.bytes.index_of_byte_from` (`memchr`), parses integer fields in place without heap allocations, streams large files in chunks, and evaluates column filters, numeric sums, and `gsub`-style substitutions directly over raw byte spans. Supports attached `-F<sep>` syntax and optional multi-worker chunked processing with `-w`.

A byte that is not UTF-8 is printed as it was read. A sum that does not fit in 64 bits is an error with exit status 2.

## Build

```sh
pith build tools/pawk/pawk.pith
```

## Usage

```sh
# Filter TSV rows, sum column 6, substitute in column 2, and print summary
./tools/pawk/pawk -F '\t' --where '$4 == "200" && $5 > 50' --sum '$6' --gsub '2:user_:u:' --stats events.tsv

# Print selected CSV columns with custom output separator
./tools/pawk/pawk -F, --where '$3 >= 100' --print '$1,$2' -O ':' data.csv

# Parallel TSV aggregation across 8 workers
./tools/pawk/pawk -w 8 -F '\t' --where '$4 == "200" && $5 > 50' --sum '$6' --stats events.tsv
```

## Benchmarks

These are medians of 7 runs in milliseconds from 2026-12-31 (`ea093d51`) on a
Ryzen 9 9950X, start of the process included. `bench/tools_bench.py` runs the
programs in turns, writes their output to a pipe, and checks that it matches.
"LLVM" is the tool built with `pith build --release`. The other programs
are Blood 0.0.25's `bawk2` and GNU awk 5.4.1. The input is a TSV file with
500,000 rows of 6 columns.

| workload | Cranelift | LLVM | bawk2 | gawk |
|---|---:|---:|---:|---:|
| filter, count | 18.09 | 11.84 | 24.24 | 68.65 |
| filter, sum | 20.21 | 13.61 | 26.57 | 79.04 |
| filter, sum (8 workers) | 10.69 | 9.98 | 26.41 | 80.31 |
| filter, print | 24.28 | 16.74 | 28.47 | 85.26 |
| filter, sum, gsub | 23.80 | 15.52 | 57.98 | 150.38 |
| filter, sum, gsub (8 workers) | 11.52 | 10.14 | 56.36 | 152.90 |

`pawk` has `--where`, `--sum`, `--gsub` and `--print`, and the other two run
whole awk programs. With one worker it is 1.2 to 2.4 times as fast as `bawk2`
(1.7 to 3.7 with LLVM) and 3.5 to 6.3 times as fast as `gawk` (5.1 to 9.7 with
LLVM, and up to 15.1 with 8 workers).

## Testing

```sh
pith test tools/pawk/pawk_test.pith
```
