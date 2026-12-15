# pawk

Fast zero-allocation delimited text processor written in Pith.

Scans lines with SIMD `std.bytes.index_of_byte_from` (`memchr`) and evaluates column filters, numeric sums, and `gsub`-style substitutions directly over raw byte spans without per-line or per-field string allocations. Supports optional multi-worker chunked processing with `-w`.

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
| Filter + count (`--count`, 1w) | **37.39 ms** | 186.10 ms | **5.0x faster** |
| Filter + sum `$6` (1w) | **41.01 ms** | 197.37 ms | **4.8x faster** |
| Filter + sum `$6` (`-w 8`) | **8.84 ms** | 197.66 ms | **22.4x faster** |
| Filter + print `$1:$2` (`-O ':'`) | **46.84 ms** | 195.38 ms | **4.2x faster** |
| Filter + sum + `gsub` stats (1w) | **42.86 ms** | 238.38 ms | **5.6x faster** |
| Filter + sum + `gsub` stats (`-w 8`) | **10.55 ms** | 239.11 ms | **22.7x faster** |

## Testing

```sh
pith test tools/pawk/pawk_test.pith
```
