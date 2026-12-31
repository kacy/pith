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

These are medians of 7 runs in milliseconds from 2026-12-31 (`aaf78d35`) on a
Ryzen 9 9950X, start of the process included. `bench/tools_bench.py` runs the
programs in turns, writes their output to a pipe, and checks that it matches.
"LLVM" is the tool built with `pith build --release`. The other programs
are Blood 0.0.25's `bawk2` and GNU awk 5.4.1. The input is a TSV file with
500,000 rows of 6 columns.

| workload | Cranelift | LLVM | bawk2 | gawk |
|---|---:|---:|---:|---:|
| filter, count | 18.16 | 11.66 | 23.80 | 68.79 |
| filter, sum | 19.94 | 13.27 | 26.40 | 80.40 |
| filter, sum (8 workers) | 10.79 | 9.25 | 26.23 | 78.87 |
| filter, print | 24.23 | 16.18 | 27.44 | 84.67 |
| filter, sum, gsub | 23.00 | 15.46 | 56.98 | 150.09 |
| filter, sum, gsub (8 workers) | 10.93 | 9.88 | 56.75 | 149.51 |

`pawk` has `--where`, `--sum`, `--gsub` and `--print`, and the other two run
whole awk programs. With one worker it is 1.1 to 2.5 times as fast as `bawk2`
(1.7 to 3.7 with LLVM) and 3.5 to 6.5 times as fast as `gawk` (5.2 to 9.7 with
LLVM, and up to 15.1 with 8 workers).

## Testing

```sh
pith test tools/pawk/pawk_test.pith
```
