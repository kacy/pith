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

These are medians of 7 runs in milliseconds from 2027-01-01 (`0734d0b5`) on a
Ryzen 9 9950X, start of the process included. `bench/tools_bench.py` runs the
programs in turns, writes their output to a pipe, and checks that it matches.
"LLVM" is the tool built with `pith build --release`. The other programs
are `bgrep` 0.1.9 from Blood 0.0.25, ripgrep 16.0.0 and GNU grep 3.12. All of
them search hidden and ignored files too, and the log has 100 MB.

| workload | Cranelift | LLVM | bgrep | rg | grep |
|---|---:|---:|---:|---:|---:|
| std/ literal -l | 1.56 | 1.49 | 1.23 | 3.51 | 2.56 |
| std/ literal -n | 1.77 | 1.72 | 1.50 | 3.49 | 4.13 |
| /usr/include literal -l | 27.67 | 27.45 | 24.58 | 30.64 | 171.89 |
| /usr/include literal -i -l | 27.36 | 27.68 | 23.93 | 31.93 | 193.41 |
| /usr/include regex -l | 28.56 | 27.77 | 24.46 | 28.73 | 328.29 |
| log literal -c (1 worker) | 8.38 | 8.27 | 9.03 | 9.68 | 24.81 |
| log literal -c | 3.75 | 3.77 | 3.57 | 9.92 | 23.98 |
| log literal lines | 4.01 | 3.86 | 4.38 | 9.87 | 24.25 |
| log literal -i -c | 4.03 | 3.79 | 3.69 | 13.16 | 25.87 |
| log regex -c, ERROR\|WARN | 5.01 | 4.74 | 4.95 | 23.04 | 20.78 |
| log regex -c, ERROR.*500 | 6.95 | 6.36 | 6.85 | 22.69 | 36.63 |

`pgrep` beats `rg` on all 11 rows: 1.03 to 1.15 times as fast in
`/usr/include`, 2.0 to 2.4 times as fast in `std/`, and 2.6 to 4.9 times as
fast on the 100 MB log with several workers. It is 6.3 to 11.8 times as fast as
GNU grep in `/usr/include`.

`bgrep` is 1.1 to 1.2 times as fast as `pgrep` in the two directories. On the
100 MB log, the LLVM build of `pgrep` beats `bgrep` on four of six rows (8.27
vs 9.03 ms with one worker, 3.86 vs 4.38 ms on literal lines, 4.74 vs 4.95 ms
on `ERROR|WARN`, and 6.36 vs 6.85 ms on `ERROR.*500`) and sits within 3% to 6%
on the other two. `pgrep` reads files with `pread(2)` and does not map them
into memory, because a mapped file that another program cuts short ends the
process with `SIGBUS`.

## Testing

```sh
pith test tools/pgrep/pgrep_test.pith
```
