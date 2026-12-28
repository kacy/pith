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

These are medians of 9 runs in milliseconds from 2026-12-27 (`81b37144`) on a
Ryzen 9 9950X, start of the process included. `bench/tools_bench.py` runs the
programs in turns, writes their output to a pipe, and checks that it matches.
"LLVM" is the tool built with the experimental LLVM backend. The other programs
are Blood 0.0.23's `bfd`, fd 10.5.2 and GNU find 4.11.0. All of them walk
hidden and ignored files too.

| workload | Cranelift | LLVM | bfd | fd | find |
|---|---:|---:|---:|---:|---:|
| std/ all files | 0.53 | 0.54 | 0.61 | 4.13 | 0.48 |
| /usr/include .h files | 5.30 | 5.34 | 4.13 | 10.16 | 18.07 |
| /usr/include name has socket | 4.22 | 4.24 | 3.77 | 9.21 | 17.03 |
| /usr/include depth 2 | 1.97 | 1.93 | 1.59 | 5.95 | 3.21 |
| /usr/include directories | 4.29 | 4.20 | 3.92 | 8.94 | 14.37 |
| /usr/include .h files (1 worker) | 13.63 | 12.61 | 10.42 | 25.22 | 18.29 |

`pfd` is 1.9 to 7.8 times as fast as `fd`. In `/usr/include` it is 1.3 to 4.0
times as fast as `find`, and takes 9 to 31% longer than `bfd`.

## Testing

```sh
pith test tools/pfd/pfd_test.pith
```
