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

Measured on 2026-12-24 (`aac3d97d`) on a Ryzen 9 9950X (median of 7 interleaved warm runs writing to a pipe, verifying identical match counts across `pfd`, Blood `v0.0.22` `bfd`, `fd 10.5.2`, and `GNU find 4.11.0`, with `-H -I` so all four tools walk the same entries):

| Benchmark | `pfd` | `bfd` (Blood 0.0.22) | `fd 10.5.2` | `GNU find 4.11.0` | Matches |
|---|---:|---:|---:|---:|---:|
| `std/` all files | 0.75 ms | 0.84 ms | 4.37 ms | 0.96 ms | 137 |
| `/usr/include` `.h` files | 16.87 ms | 13.27 ms | 16.49 ms | 65.88 ms | 27135 |
| `/usr/include` substring `socket` | 14.79 ms | 12.62 ms | 15.90 ms | 57.53 ms | 161 |
| `/usr/include` max depth 2 | 3.63 ms | 3.06 ms | 7.84 ms | 7.43 ms | 8943 |
| `/usr/include` directories only | 17.25 ms | 12.69 ms | 16.53 ms | 52.22 ms | 3809 |
| `/usr/include` `.h` files (1 worker) | 45.25 ms | 49.35 ms | 69.81 ms | 56.62 ms | 27135 |

`pfd` leads all four tools on `std/` (`0.75 ms`, 5.8x faster than `fd`, `0.89x` `bfd`) and on single-worker `/usr/include` `.h` files (`45.25 ms`, 1.5x faster than `fd`, `0.92x` `bfd`). Overall, `pfd` beats `fd` on four of six rows (including `/usr/include` substring `socket` at `14.79` vs `15.90 ms` and max depth 2 at `3.63` vs `7.84 ms`) and stays within 2-4% of `fd` on the other two (`16.87` vs `16.49 ms` and `17.25` vs `16.53 ms`). Across multi-worker `/usr/include` walks, `pfd` runs 2.0-3.9x faster than `GNU find` while trailing `bfd` by 17-36%.

## Testing

```sh
pith test tools/pfd/pfd_test.pith
```
