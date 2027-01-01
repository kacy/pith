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

These are medians of 7 runs in milliseconds from 2027-01-01 (`0734d0b5`) on a
Ryzen 9 9950X, start of the process included. `bench/tools_bench.py` runs the
programs in turns, writes their output to a pipe, and checks that it matches.
"LLVM" is the tool built with `pith build --release`. The other programs
are Blood 0.0.25's `bfd`, fd 10.5.2 and GNU find 4.11.0. All of them walk
hidden and ignored files too.

| workload | Cranelift | LLVM | bfd | fd | find |
|---|---:|---:|---:|---:|---:|
| std/ all files | 1.12 | 1.09 | 0.61 | 4.19 | 0.49 |
| /usr/include .h files | 5.15 | 5.07 | 4.08 | 8.77 | 18.44 |
| /usr/include name has socket | 3.79 | 3.85 | 3.76 | 9.29 | 16.83 |
| /usr/include depth 2 | 1.89 | 1.84 | 1.57 | 6.77 | 3.28 |
| /usr/include directories | 3.99 | 3.97 | 3.84 | 8.36 | 14.41 |
| /usr/include .h files (1 worker) | 12.76 | 12.16 | 10.36 | 24.98 | 18.37 |

`pfd` is 1.7 to 3.8 times as fast as `fd`. In `/usr/include` it is 1.5 to 4.4
times as fast as `find`, and takes 2 to 24% longer than `bfd` with LLVM.

## Testing

```sh
pith test tools/pfd/pfd_test.pith
```
