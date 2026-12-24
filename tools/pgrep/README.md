# pgrep

Parallel literal and regular expression text search written in Pith.

Uses `std.fs.list_regular_entries` (zero-`stat` `d_type` traversal skipping symlinks and special files, with nested and ancestor `.gitignore` support), batched `std.fs.read_bytes_batch` I/O, parallel `pread(2)` range chunking via `std.fs.read_bytes_range` for large single files (no `mmap`, so concurrent file truncation cannot raise `SIGBUS`), AVX2/SSE2 `std.bytes` and `std.regex` literal and prefix-alternation prefilters, chunked streaming reads, streaming `ByteBuffer` stdout flushes, and Pith green-thread workers.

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

# Filter files by glob (supports ! negation; respects ancestor and nested .gitignore)
./tools/pgrep/pgrep -g "*.pith" -g "!*_test.pith" "pub fn" std/

# Count matching lines per file, grand total, or list matching files
./tools/pgrep/pgrep -c "typedef" /usr/include
./tools/pgrep/pgrep -s "typedef" /usr/include
./tools/pgrep/pgrep -l "typedef" /usr/include
```

## Benchmarks

Measured on 2026-12-24 on a Ryzen 9 9950X (median of 7 interleaved warm runs writing to a pipe, verified for identical output or match counts across `pgrep`, Blood `v0.0.22` `bgrep`, `ripgrep 16.0.0`, and `GNU grep 3.12`; directory walks pass `--no-ignore --hidden` to `pgrep`, `bgrep`, and `rg` so all four tools search the same files):

| Benchmark | `pgrep` | `bgrep` (Blood 0.0.22) | `rg 16.0.0` | `GNU grep 3.12` | `pgrep/bgrep` | `pgrep/rg` | `grep/pgrep` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `std/` literal `-l` | 2.61 ms | 2.69 ms | 4.09 ms | 4.56 ms | 0.97x | 0.64x | 1.74x |
| `std/` literal `-c` | 2.70 ms | 2.74 ms | 3.63 ms | 5.29 ms | 0.98x | 0.74x | 1.96x |
| `std/` literal lines (`-n`) | 2.56 ms | 2.24 ms | 3.44 ms | 5.85 ms | 1.14x | 0.74x | 2.29x |
| `/usr/include` literal `-l` | 156.53 ms | 144.60 ms | 143.03 ms | 685.44 ms | 1.08x | 1.09x | 4.38x |
| `/usr/include` `-i` literal `-c` | 161.50 ms | 148.30 ms | 144.58 ms | 763.37 ms | 1.09x | 1.12x | 4.73x |
| 102 MB literal `-c` (1w) | 10.95 ms | 6.45 ms | 7.57 ms | 25.83 ms | 1.70x | 1.45x | 2.36x |
| 102 MB literal `-c` (default) | 11.15 ms | 4.00 ms | 7.53 ms | 25.04 ms | 2.79x | 1.48x | 2.25x |
| 102 MB literal lines | 11.17 ms | 4.96 ms | 7.80 ms | 25.54 ms | 2.25x | 1.43x | 2.29x |
| 102 MB `-i` literal `-c` | 13.11 ms | 5.68 ms | 34.30 ms | 51.80 ms | 2.31x | 0.38x | 3.95x |
| 102 MB regex `ERROR\|WARN` `-c` | 17.80 ms | 4.30 ms | 10.25 ms | 6.40 ms | 4.14x | 1.74x | 0.36x |
| 102 MB regex `ERROR.*500` `-c` | 19.05 ms | 4.54 ms | 8.47 ms | 6.69 ms | 4.20x | 2.25x | 0.35x |

On the 102 MB single-file workloads, `pgrep` intentionally uses chunked `pread(2)` rather than `mmap` so concurrent truncation cannot raise `SIGBUS`, which costs a kernel copy relative to `bgrep`'s parallel `mmap` scans. On `std/`, `pgrep` leads `ripgrep` and `GNU grep` across all three cases and edges out `bgrep` on `-l` and `-c`. On `/usr/include`, `pgrep` sits within 8-12% of `bgrep` and `ripgrep` and runs 4.4-4.7x faster than `GNU grep`. On the 102 MB file, `pgrep` beats `ripgrep` 2.6x on case-insensitive literal search and beats `GNU grep` 2.2-4.0x on all literal cases, while trailing `bgrep`, `ripgrep`, and `GNU grep` on the two regex cases.

## Testing

```sh
pith test tools/pgrep/pgrep_test.pith
```
