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

Measured on 2026-12-24 (`aac3d97d`) on a Ryzen 9 9950X using a 22.1 MB TSV file (500,000 rows, 6 columns) on a native Linux filesystem (median of 7 interleaved warm runs, verifying byte-identical stdout across `pawk`, Blood `v0.0.22` `bawk2`, and `GNU awk 5.4.1`):

| Benchmark | `pawk` | `bawk2` (Blood 0.0.22) | `GNU awk 5.4.1` | `pawk/bawk2` | `gawk/pawk` |
|---|---:|---:|---:|---:|---:|
| Filter + count (`--count`, 1w) | 16.21 ms | 23.97 ms | 187.26 ms | 0.68x | 11.55x |
| Filter + sum `$6` (1w) | 17.17 ms | 24.87 ms | 195.68 ms | 0.69x | 11.40x |
| Filter + sum `$6` (`-w 8`) | 9.07 ms | 25.33 ms | 195.72 ms | 0.36x | 21.59x |
| Filter + print `$1:$2` (`-O ':'`) | 18.90 ms | 26.24 ms | 193.02 ms | 0.72x | 10.21x |
| Filter + sum + `gsub` stats (1w) | 18.95 ms | 36.94 ms | 239.75 ms | 0.51x | 12.65x |
| Filter + sum + `gsub` stats (`-w 8`) | 8.99 ms | 37.07 ms | 239.22 ms | 0.24x | 26.60x |

Note on scope: `pawk` provides declarative `--where`, `--sum`, `--gsub`, and `--print` flags (with optional `-w` multi-worker chunking) rather than the full POSIX AWK programming language that `gawk` and `bawk2` implement. `pawk` beats `bawk2` on all six rows: single-worker `pawk` (`16.21-18.95 ms`) runs 1.39-1.95x faster than `bawk2` and 10.2-12.7x faster than `gawk`. With `-w 8`, `pawk` (`8.99-9.07 ms`) runs 2.8-4.1x faster than `bawk2` and 21.6-26.6x faster than `gawk`.

## Testing

```sh
pith test tools/pawk/pawk_test.pith
```
