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

Measured on 2026-12-24 on a Ryzen 9 9950X using a 22.1 MB TSV file (500,000 rows, 6 columns) on a native Linux filesystem (median of 7 interleaved warm runs, verifying byte-identical stdout across `pawk`, Blood `v0.0.22` `bawk2`, and `GNU awk 5.4.1`):

| Benchmark | `pawk` | `bawk2` (Blood 0.0.22) | `GNU awk 5.4.1` | `pawk/bawk2` | `gawk/pawk` |
|---|---:|---:|---:|---:|---:|
| Filter + count (`--count`, 1w) | 31.33 ms | 23.90 ms | 184.97 ms | 1.31x | 5.90x |
| Filter + sum `$6` (1w) | 33.24 ms | 24.78 ms | 195.10 ms | 1.34x | 5.87x |
| Filter + sum `$6` (`-w 8`) | 10.61 ms | 25.09 ms | 195.66 ms | 0.42x | 18.44x |
| Filter + print `$1:$2` (`-O ':'`) | 34.28 ms | 25.37 ms | 192.30 ms | 1.35x | 5.61x |
| Filter + sum + `gsub` stats (1w) | 35.46 ms | 37.06 ms | 238.31 ms | 0.96x | 6.72x |
| Filter + sum + `gsub` stats (`-w 8`) | 11.13 ms | 37.02 ms | 238.44 ms | 0.30x | 21.42x |

Note on scope: `pawk` provides declarative `--where`, `--sum`, `--gsub`, and `--print` flags (with optional `-w` multi-worker chunking) rather than the full POSIX AWK programming language that `gawk` and `bawk2` implement. Single-threaded `pawk` runs 5.6-6.7x faster than `gawk`, edges out `bawk2` on `gsub` stats (`35.46` vs `37.06 ms`), and trails `bawk2` by 31-35% on the other single-worker rows. With `-w 8`, `pawk` runs 2.4-3.3x faster than `bawk2` and 18.4-21.4x faster than `gawk`.

## Testing

```sh
pith test tools/pawk/pawk_test.pith
```
