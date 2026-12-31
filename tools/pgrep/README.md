# pgrep

Parallel literal and regular expression text search written in Pith.

Uses `std.fs.dir_slab` (zero-`stat` `d_type` traversal skipping symlinks and special files, with nested and ancestor `.gitignore` support), batched `std.fs.read_dir_files` (with `O_NOFOLLOW` fallback via `std.fs.open_read_nofollow` for oversized directory files) and `std.fs.read_bytes_batch` I/O, parallel `pread(2)` in 256 KiB blocks via `std.fs.open_read` (`ReadFile.pread`) for large single files (no `mmap`, so concurrent file truncation cannot raise `SIGBUS`), AVX2/SSE2 `std.bytes` and `std.regex` literal and prefix-alternation prefilters, chunked streaming reads, streaming `ByteBuffer` stdout flushes, and Pith green-thread workers.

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

A file of 4 MiB or more is searched by two workers, and by one more for each 16 MiB, up to
the number that `--workers` allows. Each worker reads 256 KiB at a time, so a search takes
little memory whatever the size of the file. Matching lines come out in file order. With `-n`
or context lines, one worker reads the whole file.

## Benchmarks

These are medians of 7 runs in milliseconds from 2026-12-31 (`ea093d51`) on a
Ryzen 9 9950X, start of the process included. `bench/tools_bench.py` runs the
programs in turns, writes their output to a pipe, and checks that it matches.
"LLVM" is the tool built with `pith build --release`. The other programs
are `bgrep` 0.1.9 from Blood 0.0.25, ripgrep 16.0.0 and GNU grep 3.12. All of
them search hidden and ignored files too, and the log has 100 MB.

| workload | Cranelift | LLVM | bgrep | rg | grep |
|---|---:|---:|---:|---:|---:|
| std/ literal -l | 2.18 | 2.18 | 1.24 | 3.50 | 2.53 |
| std/ literal -n | 2.17 | 2.11 | 1.51 | 3.45 | 3.94 |
| /usr/include literal -l | 31.91 | 31.95 | 24.99 | 26.88 | 173.05 |
| /usr/include literal -i -l | 31.90 | 31.25 | 24.94 | 31.44 | 193.90 |
| /usr/include regex -l | 32.36 | 31.39 | 25.59 | 29.54 | 331.42 |
| log literal -c (1 worker) | 8.32 | 7.99 | 8.69 | 9.51 | 24.38 |
| log literal -c | 3.66 | 3.64 | 3.58 | 9.25 | 24.27 |
| log literal lines | 4.09 | 3.94 | 4.48 | 10.49 | 24.24 |
| log literal -i -c | 3.75 | 4.00 | 3.74 | 12.33 | 26.11 |
| log regex -c, ERROR\|WARN | 4.79 | 4.83 | 5.05 | 23.42 | 20.91 |
| log regex -c, ERROR.*500 | 7.26 | 6.68 | 6.86 | 22.15 | 36.60 |

`pgrep` runs close to `rg` in `/usr/include` and 1.6 times as fast in `std/`.
With several workers, it is 2.5 to 4.9 times as fast as `rg` on the 100 MB log.
It is 5.4 to 10.6 times as fast as GNU grep in `/usr/include`.

`bgrep` is 1.2 to 1.8 times as fast as `pgrep` in the two directories. On the
100 MB log, the LLVM build of `pgrep` matches or beats `bgrep` on five of six
rows (7.99 vs 8.69 ms with one worker, 3.64 vs 3.58 ms on literal `-c`, 3.94 vs
4.48 ms on literal lines, 4.83 vs 5.05 ms on `ERROR|WARN`, 6.68 vs 6.86 ms on
`ERROR.*500`). `pgrep` reads files with `pread(2)` and does not map them into
memory, because a mapped file that another program cuts short ends the process
with `SIGBUS`.

## Testing

```sh
pith test tools/pgrep/pgrep_test.pith
```
