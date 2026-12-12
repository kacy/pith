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

## Testing

```sh
pith test tools/pawk/pawk_test.pith
```
