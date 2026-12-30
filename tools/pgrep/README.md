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

These are medians of 9 runs in milliseconds from 2026-12-27 (`81b37144`) on a
Ryzen 9 9950X, start of the process included. `bench/tools_bench.py` runs the
programs in turns, writes their output to a pipe, and checks that it matches.
"LLVM" is the tool built with `pith build --release`. The other programs
are Blood 0.0.23's `bgrep`, ripgrep 16.0.0 and GNU grep 3.12. All of them
search hidden and ignored files too, and the log has 100 MB.

| workload | Cranelift | LLVM | bgrep | rg | grep |
|---|---:|---:|---:|---:|---:|
| std/ literal -l | 2.01 | 2.01 | 1.36 | 3.47 | 2.20 |
| std/ literal -n | 2.06 | 2.02 | 1.49 | 3.41 | 3.56 |
| /usr/include literal -l | 30.35 | 31.34 | 24.86 | 28.61 | 173.24 |
| /usr/include literal -i -l | 30.72 | 32.35 | 25.05 | 32.44 | 190.92 |
| /usr/include regex -l | 32.37 | 31.88 | 25.85 | 29.49 | 329.43 |
| log literal -c (1 worker) | 8.18 | 8.43 | 8.85 | 10.05 | 24.22 |
| log literal -c | 10.39 | 10.21 | 4.06 | 10.69 | 24.88 |
| log literal lines | 10.35 | 10.33 | 5.27 | 10.43 | 25.05 |
| log literal -i -c | 10.38 | 10.43 | 4.17 | 14.42 | 26.58 |
| log regex -c, ERROR\|WARN | 10.43 | 10.86 | 5.76 | 24.18 | 21.21 |
| log regex -c, ERROR.*500 | 11.23 | 10.98 | 6.97 | 23.28 | 37.34 |

`pgrep` takes about the same time as `rg` in `/usr/include` and on the literal
searches of the log, and about half its time on the regex searches of the log
and in `std/`. It is 5.7 to 10.2 times as fast as GNU grep in `/usr/include`.
`bgrep` is ahead on every row but the one with a single worker. It maps a large
file into memory and searches the parts in parallel. `pgrep` reads the file in
pieces with `pread(2)`, because a mapped file that another program cuts short
ends the process with `SIGBUS`.

## Testing

```sh
pith test tools/pgrep/pgrep_test.pith
```
