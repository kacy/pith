# pgrep

Fast parallel literal and regular expression text search written in Pith.

Uses `std.fs.list_regular_entries` (zero-`stat` `d_type` traversal skipping symlinks and special files), batched `std.fs.read_bytes_batch` I/O, parallel `pread(2)` range chunking via `std.fs.read_bytes_range` for large single files (no `mmap`, immune to concurrent-truncation `SIGBUS`), SIMD-backed `std.bytes` and `std.regex` prefilters, streaming `ByteBuffer` stdout flushes, and Pith green-thread workers.

## Build

```sh
pith build tools/pgrep/pgrep.pith
```

## Usage

```sh
# Search for a literal string recursively (auto-selects SIMD literal fast path)
./tools/pgrep/pgrep "typedef" /usr/include

# Regex search with alternation and case-insensitive matching
./tools/pgrep/pgrep -i "ERROR|WARN|FATAL" /var/log/app.log

# Fixed-string search with multiple patterns
./tools/pgrep/pgrep -F -e "TODO" -e "FIXME" std/

# Context lines around matches
./tools/pgrep/pgrep -C 2 -n "spawn" std/

# Filter files by glob (supports ! negation; also respects nested .gitignore)
./tools/pgrep/pgrep -g "*.pith" -g "!*_test.pith" "pub fn" std/

# Count matching lines per file, grand total, or list matching files
./tools/pgrep/pgrep -c "typedef" /usr/include
./tools/pgrep/pgrep -s "typedef" /usr/include
./tools/pgrep/pgrep -l "typedef" /usr/include
```

## Benchmarks

Measured on native Linux filesystem (median of 7-9 warm runs, all writing to a pipe with byte-identical output, comparing `pgrep` from #1585/#1586 against `ripgrep 15.2.0` and `GNU grep 3.12`):

### `pgrep` vs `ripgrep 15.2.0`

| Benchmark | `pgrep` | `rg 15.2.0` | Ratio (`pgrep/rg`) | Output bytes (`p/r`) |
|---|---:|---:|---:|---:|
| `std/` literal `-l` (16w) | **1.68 ms** | 5.49 ms | **0.31x** | 12039 / 12039 |
| `std/` literal `-c` (16w) | **1.70 ms** | 5.66 ms | **0.30x** | 12383 / 12383 |
| `std/` literal lines (16w) | **1.80 ms** | 5.72 ms | **0.32x** | 344354 / 344354 |
| `/usr/include` literal `-l` (16w) | 30.47 ms | 21.75 ms | 1.40x | 328361 / 328361 |
| `/usr/include` literal `-c` (16w) | 30.88 ms | 22.08 ms | 1.40x | 345621 / 345621 |
| `/usr/include` `-i` literal `-c` (16w) | 36.78 ms | 22.77 ms | 1.62x | 349303 / 349303 |
| 102 MB literal `-c` (1w) | 18.12 ms | 10.14 ms | 1.79x | 4 / 4 |
| 102 MB literal `-c` (16w chunked) | 10.83 ms | 10.29 ms | 1.05x | 4 / 4 |
| 102 MB literal lines (16w stream) | **9.90 ms** | 10.30 ms | **0.96x** | 106560 / 106560 |
| 102 MB `-i` literal `-c` (16w chunked) | **11.00 ms** | 13.88 ms | **0.79x** | 4 / 4 |
| 102 MB regex `ERROR\|WARN` `-c` (16w) | 22.76 ms | 13.30 ms | 1.71x | 5 / 5 |
| 102 MB regex `ERROR.*500` `-c` (16w) | 24.68 ms | 10.39 ms | 2.38x | 4 / 4 |

### `pgrep` vs `ripgrep 15.2.0` vs `GNU grep 3.12`

| Benchmark | `pgrep` | `rg 15.2.0` | `GNU grep 3.12` | `pgrep` vs `grep` |
|---|---:|---:|---:|---:|
| `std/` literal `-l` | 1.67 ms | 5.55 ms | **1.03 ms** | 1.62x slower |
| `std/` literal lines | **1.71 ms** | 5.60 ms | 2.90 ms | **1.70x faster** |
| `/usr/include` literal `-l` | 33.21 ms | **21.70 ms** | 120.30 ms | **3.62x faster** |
| `/usr/include` `-i` literal `-c` | 36.44 ms | **23.10 ms** | 176.75 ms | **4.85x faster** |
| 102 MB literal `-c` | 9.84 ms | **8.09 ms** | 19.37 ms | **1.97x faster** |
| 102 MB literal lines | 9.68 ms | **8.69 ms** | 19.68 ms | **2.03x faster** |
| 102 MB `-i` literal `-c` | **10.56 ms** | 12.41 ms | 38.63 ms | **3.66x faster** |
| 102 MB regex `ERROR\|WARN` `-c` | 22.39 ms | 12.28 ms | **7.78 ms** | 2.88x slower |
| 102 MB regex `ERROR.*500` `-c` | 23.72 ms | 8.75 ms | **7.76 ms** | 3.06x slower |

## Testing

```sh
pith test tools/pgrep/pgrep_test.pith
```
