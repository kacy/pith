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

These are medians of 9 runs in milliseconds from 2026-12-27 (`81b37144`) on a
Ryzen 9 9950X, start of the process included. `bench/tools_bench.py` runs the
programs in turns, writes their output to a pipe, and checks that it matches.
"LLVM" is the tool built with the experimental LLVM backend. The other programs
are Blood 0.0.23's `bawk2` and GNU awk 5.4.1. The input is a TSV file with
500,000 rows of 6 columns.

| workload | Cranelift | LLVM | bawk2 | gawk |
|---|---:|---:|---:|---:|
| filter, count | 17.49 | 11.53 | 25.02 | 68.64 |
| filter, sum | 20.57 | 13.77 | 27.82 | 78.61 |
| filter, sum (8 workers) | 10.55 | 9.67 | 27.61 | 79.47 |
| filter, print | 23.68 | 17.42 | 28.81 | 84.92 |
| filter, sum, gsub | 24.76 | 15.99 | 65.67 | 150.47 |
| filter, sum, gsub (8 workers) | 11.31 | 10.24 | 65.20 | 149.92 |

`pawk` has `--where`, `--sum`, `--gsub` and `--print`, and the other two run
whole awk programs. With one worker it is 1.2 to 2.7 times as fast as `bawk2`
and 3.6 to 6.1 times as fast as `gawk`.

## Testing

```sh
pith test tools/pawk/pawk_test.pith
```
