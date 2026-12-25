# pgrep

Parallel literal and regular expression text search written in Pith.

Uses `std.fs.dir_slab` (zero-`stat` `d_type` traversal skipping symlinks and special files, with nested and ancestor `.gitignore` support), batched `std.fs.read_dir_files` (with `O_NOFOLLOW` fallback via `std.fs.open_read_nofollow` for oversized directory files) and `std.fs.read_bytes_batch` I/O, parallel `pread(2)` range chunking via `std.fs.open_read` (`ReadFile.pread`) for large single files (no `mmap`, so concurrent file truncation cannot raise `SIGBUS`), AVX2/SSE2 `std.bytes` and `std.regex` literal and prefix-alternation prefilters, chunked streaming reads, streaming `ByteBuffer` stdout flushes, and Pith green-thread workers.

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

Measured on 2026-12-24 (`aac3d97d`) on a Ryzen 9 9950X (median of 7 interleaved warm runs writing to a pipe, verified for identical output or match counts across `pgrep`, Blood `v0.0.22` `bgrep`, `ripgrep 16.0.0`, and `GNU grep 3.12`; directory walks pass `--no-ignore --hidden` to `pgrep`, `bgrep`, and `rg` so all four tools search the same files):

| Benchmark | `pgrep` | `bgrep` (Blood 0.0.22) | `rg 16.0.0` | `GNU grep 3.12` | `pgrep/bgrep` | `pgrep/rg` | `grep/pgrep` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `std/` literal `-l` | 2.50 ms | 2.40 ms | 4.09 ms | 4.47 ms | 1.04x | 0.61x | 1.79x |
| `std/` literal `-c` | 2.63 ms | 2.52 ms | 3.30 ms | 5.07 ms | 1.04x | 0.80x | 1.93x |
| `std/` literal lines (`-n`) | 2.58 ms | 2.16 ms | 4.15 ms | 5.93 ms | 1.19x | 0.62x | 2.30x |
| `/usr/include` literal `-l` | 178.77 ms | 146.18 ms | 133.48 ms | 655.80 ms | 1.22x | 1.34x | 3.67x |
| `/usr/include` `-i` literal `-c` | 169.28 ms | 148.57 ms | 147.20 ms | 788.51 ms | 1.14x | 1.15x | 4.66x |
| 102 MB literal `-c` (1w) | 7.92 ms | 6.41 ms | 7.64 ms | 25.78 ms | 1.24x | 1.04x | 3.25x |
| 102 MB literal `-c` (default/16w) | 11.04 ms | 4.03 ms | 8.04 ms | 25.54 ms | 2.74x | 1.37x | 2.31x |
| 102 MB literal lines | 11.00 ms | 5.06 ms | 8.05 ms | 25.93 ms | 2.17x | 1.37x | 2.36x |
| 102 MB `-i` literal `-c` | 12.39 ms | 5.82 ms | 34.25 ms | 52.66 ms | 2.13x | 0.36x | 4.25x |
| 102 MB regex `ERROR\|WARN` `-c` | 11.37 ms | 4.21 ms | 10.54 ms | 6.45 ms | 2.70x | 1.08x | 0.57x |
| 102 MB regex `ERROR.*500` `-c` | 11.64 ms | 4.26 ms | 8.25 ms | 6.60 ms | 2.73x | 1.41x | 0.57x |

On the 102 MB single-file workloads, `pgrep` intentionally uses chunked `pread(2)` rather than `mmap` so concurrent truncation cannot raise `SIGBUS`, which costs a kernel copy relative to `bgrep`'s parallel `mmap` scans. Even without `mmap`, single-worker `pgrep` scans the 102 MB literal count in `7.92 ms` (`1.04x` `ripgrep` and `3.25x` faster than `GNU grep`), and 102 MB regex `ERROR|WARN` runs in `11.37 ms` (`1.08x` `ripgrep`, with `ERROR.*500` at `11.64 ms`, `1.41x` `ripgrep`). On `std/`, `pgrep` runs `1.25-1.64x` faster than `ripgrep` and `1.79-2.30x` faster than `GNU grep`, within `4-19%` of `bgrep`. On `/usr/include`, `pgrep` runs `3.7-4.7x` faster than `GNU grep` while trailing `bgrep` by `14-22%` and `ripgrep` by `15-34%`. On 102 MB case-insensitive literal search, `pgrep` beats `ripgrep` `2.8x` (`12.39` vs `34.25 ms`) and `GNU grep` `4.3x` (`52.66 ms`), while trailing `bgrep`'s `mmap` scans and `GNU grep` on the two regex cases.

## Testing

```sh
pith test tools/pgrep/pgrep_test.pith
```
