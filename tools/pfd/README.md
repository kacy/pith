# pfd

Fast parallel file finder written in Pith.

Walks directory trees in parallel with `std.fs.dir_slab` (zero-`stat` `d_type` traversal, excluding symlinks under `-t f` and `-t d` while matching symlink names under untyped and `-e` searches without descending into symlinked directories) and green-thread workers.

## Build

```sh
pith build tools/pfd/pfd.pith
```

## Usage

```sh
# Find all .h files under /usr/include
./tools/pfd/pfd -e h /usr/include

# Count matching files
./tools/pfd/pfd -e h -c /usr/include

# Match filename substring with max depth
./tools/pfd/pfd -d 3 "http" std/

# List only directories, including hidden and ignored paths
./tools/pfd/pfd -t d -H -I .
```

## Benchmarks

These are medians of 7 runs in milliseconds from 2026-12-31 (`aaf78d35`) on a
Ryzen 9 9950X, start of the process included. `bench/tools_bench.py` runs the
programs in turns, writes their output to a pipe, and checks that it matches.
"LLVM" is the tool built with `pith build --release`. The other programs
are Blood 0.0.25's `bfd`, fd 10.5.2 and GNU find 4.11.0. All of them walk
hidden and ignored files too.

| workload | Cranelift | LLVM | bfd | fd | find |
|---|---:|---:|---:|---:|---:|
| std/ all files | 0.55 | 0.55 | 0.57 | 3.29 | 0.48 |
| /usr/include .h files | 5.70 | 5.55 | 4.04 | 8.76 | 18.21 |
| /usr/include name has socket | 4.34 | 4.36 | 3.88 | 10.12 | 17.02 |
| /usr/include depth 2 | 2.08 | 1.96 | 1.52 | 5.90 | 3.22 |
| /usr/include directories | 4.54 | 4.33 | 3.88 | 8.95 | 14.31 |
| /usr/include .h files (1 worker) | 15.29 | 14.04 | 10.29 | 26.68 | 18.14 |

`pfd` is 1.6 to 6.0 times as fast as `fd`. In `/usr/include` it is 1.3 to 3.9
times as fast as `find`, and takes 12 to 37% longer than `bfd` with LLVM.

## Testing

```sh
pith test tools/pfd/pfd_test.pith
```
