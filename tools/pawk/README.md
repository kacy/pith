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

These are medians of 7 runs in milliseconds from 2027-01-01 (`0734d0b5`) on a
Ryzen 9 9950X, start of the process included. `bench/tools_bench.py` runs the
programs in turns, writes their output to a pipe, and checks that it matches.
"LLVM" is the tool built with `pith build --release`. The other programs
are Blood 0.0.25's `bawk2` and GNU awk 5.4.1. The input is a TSV file with
500,000 rows of 6 columns.

| workload | Cranelift | LLVM | bawk2 | gawk |
|---|---:|---:|---:|---:|
| filter, count | 16.45 | 11.85 | 23.95 | 70.38 |
| filter, sum | 18.73 | 13.93 | 26.13 | 79.37 |
| filter, sum (8 workers) | 10.66 | 9.75 | 26.46 | 79.37 |
| filter, print | 23.02 | 16.20 | 27.27 | 84.06 |
| filter, sum, gsub | 22.14 | 15.61 | 57.39 | 152.61 |
| filter, sum, gsub (8 workers) | 11.48 | 10.13 | 57.12 | 152.45 |

`pawk` has `--where`, `--sum`, `--gsub` and `--print`, and the other two run
whole awk programs. With one worker it is 1.2 to 2.6 times as fast as `bawk2`
(1.7 to 3.7 with LLVM) and 3.7 to 6.9 times as fast as `gawk` (5.2 to 9.8 with
LLVM, and up to 15.1 with 8 workers).

## Testing

```sh
pith test tools/pawk/pawk_test.pith
```
