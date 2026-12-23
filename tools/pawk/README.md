# pawk

Fast zero-allocation delimited text processor written in Pith.

Scans lines with SIMD `std.bytes.index_of_byte_from` (`memchr`) and evaluates column filters, numeric sums, and `gsub`-style substitutions directly over raw byte spans without per-line or per-field string allocations. Supports optional multi-worker chunked processing with `-w`.

Fields are bytes, and a byte that is not UTF-8 is printed as it was read. A sum that does not fit in 64 bits is an error with exit status 2.

## Build

```sh
pith build tools/pawk/pawk.pith
```

## Usage

```sh
# Filter TSV rows, sum column 6, substitute in column 2, and print summary
./tools/pawk/pawk -F '\t' --where '$4 == "200" && $5 > 50' --sum '$6' --gsub '2:user_:u:' --stats events.tsv

# Print selected CSV columns with custom output separator
./tools/pawk/pawk -F ',' --where '$3 >= 100' --print '$1,$2' -O ':' data.csv

# Parallel TSV aggregation across 8 workers
./tools/pawk/pawk -w 8 -F '\t' --where '$4 == "200" && $5 > 50' --sum '$6' --stats events.tsv
```

## Benchmarks

Measured on a 22.1 MB TSV file (500,000 rows, 6 columns) on a native Linux filesystem (median of 9 interleaved warm runs, verifying byte-identical stdout against `GNU awk 5.4.1`):

| Benchmark | `pawk` | `GNU awk 5.4.1` | `pawk` vs `gawk` |
|---|---:|---:|---:|
| Filter + count (`--count`, 1w) | **36.00 ms** | 184.30 ms | **5.1x faster** |
| Filter + sum `$6` (1w) | **39.77 ms** | 194.32 ms | **4.9x faster** |
| Filter + sum `$6` (`-w 8`) | **9.37 ms** | 197.99 ms | **21.1x faster** |
| Filter + print `$1:$2` (`-O ':'`) | **45.48 ms** | 193.81 ms | **4.3x faster** |
| Filter + sum + `gsub` stats (1w) | **40.71 ms** | 238.11 ms | **5.8x faster** |
| Filter + sum + `gsub` stats (`-w 8`) | **9.31 ms** | 240.08 ms | **25.8x faster** |

## Testing

```sh
pith test tools/pawk/pawk_test.pith
```
