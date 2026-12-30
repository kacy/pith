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

These are medians of 51 runs in milliseconds from 2026-12-30 (`95fce2e1`) on a
Ryzen 9 9950X, start of the process included. The searches are those of
`bench/tools_bench.py`. The programs ran in random order, each time from a new
copy of the file, and wrote to a pipe. Their output was the same.
"LLVM" is the tool built with `pith build --release`. The other programs
are `bgrep` 0.1.9 from Blood, ripgrep 16.0.0 and GNU grep 3.12. All of them
search hidden and ignored files too, and the log has 100 MB.

| workload | Cranelift | LLVM | bgrep | rg | grep |
|---|---:|---:|---:|---:|---:|
| std/ literal -l | 1.55 | 1.54 | 1.14 | 3.32 | 2.38 |
| std/ literal -n | 1.55 | 1.54 | 1.22 | 3.24 | 3.78 |
| /usr/include literal -l | 26.53 | 26.49 | 17.69 | 26.14 | 176.12 |
| /usr/include literal -i -l | 26.84 | 26.73 | 17.78 | 29.03 | 196.22 |
| /usr/include regex -l | 29.43 | 29.01 | 19.36 | 26.45 | 334.30 |
| log literal -c (1 worker) | 7.99 | 8.03 | 8.37 | 8.58 | 23.95 |
| log literal -c | 3.61 | 3.57 | 3.75 | 9.41 | 24.07 |
| log literal lines | 3.65 | 3.68 | 4.27 | 9.08 | 24.19 |
| log literal -i -c | 3.59 | 3.55 | 3.80 | 13.51 | 25.88 |
| log regex -c, ERROR\|WARN | 4.61 | 4.58 | 4.93 | 23.46 | 20.78 |
| log regex -c, ERROR.*500 | 6.91 | 6.28 | 6.60 | 22.56 | 36.87 |

`pgrep` takes about the same time as `rg` in `/usr/include` and about half its
time in `std/`. With several workers, it is 2.5 to 5.1 times as fast as `rg` on
the log. It is 6.6 to 11.5 times as fast as GNU grep in `/usr/include`.

`bgrep` is 1.3 to 1.5 times as fast as `pgrep` in the two directories. On the
log, the LLVM build of `pgrep` is 4 to 16% faster than `bgrep`. `pgrep` reads
files with `pread(2)` and does not map them into memory, because a mapped file
that another program cuts short ends the process with `SIGBUS`.

## Testing

```sh
pith test tools/pgrep/pgrep_test.pith
```
