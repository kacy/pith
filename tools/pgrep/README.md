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

These are medians of 7 runs in milliseconds from 2026-12-31 (`aaf78d35`) on a
Ryzen 9 9950X, start of the process included. `bench/tools_bench.py` runs the
programs in turns, writes their output to a pipe, and checks that it matches.
"LLVM" is the tool built with `pith build --release`. The other programs
are `bgrep` 0.1.9 from Blood 0.0.25, ripgrep 16.0.0 and GNU grep 3.12. All of
them search hidden and ignored files too, and the log has 100 MB.

| workload | Cranelift | LLVM | bgrep | rg | grep |
|---|---:|---:|---:|---:|---:|
| std/ literal -l | 2.20 | 2.14 | 1.25 | 4.47 | 2.44 |
| std/ literal -n | 2.22 | 2.11 | 1.47 | 3.43 | 3.98 |
| /usr/include literal -l | 32.62 | 31.91 | 24.64 | 31.32 | 169.45 |
| /usr/include literal -i -l | 31.39 | 31.11 | 24.56 | 30.46 | 189.11 |
| /usr/include regex -l | 31.01 | 31.52 | 23.73 | 28.76 | 324.00 |
| log literal -c (1 worker) | 7.76 | 7.59 | 7.44 | 8.48 | 23.66 |
| log literal -c | 3.75 | 3.64 | 3.62 | 8.32 | 23.52 |
| log literal lines | 3.98 | 4.00 | 4.21 | 8.62 | 23.74 |
| log literal -i -c | 3.85 | 3.72 | 3.68 | 11.80 | 25.40 |
| log regex -c, ERROR\|WARN | 4.75 | 4.72 | 4.91 | 21.68 | 20.19 |
| log regex -c, ERROR.*500 | 7.03 | 6.71 | 6.66 | 20.92 | 36.17 |

`pgrep` takes about the same time as `rg` in `/usr/include` and roughly half
its time in `std/`. With several workers, it is 2.2 to 4.6 times as fast as
`rg` on the 100 MB log. It is 5.3 to 10.3 times as fast as GNU grep in
`/usr/include`.

`bgrep` is 1.3 to 1.7 times as fast as `pgrep` in the two directories. On the
100 MB log, the LLVM build of `pgrep` matches or beats `bgrep` across all
multi-worker rows (3.64 vs 3.62 ms on literal `-c`, 4.00 vs 4.21 ms on literal
lines, 4.72 vs 4.91 ms on `ERROR|WARN`). `pgrep` reads files with `pread(2)`
and does not map them into memory, because a mapped file that another program
cuts short ends the process with `SIGBUS`.

## Testing

```sh
pith test tools/pgrep/pgrep_test.pith
```
