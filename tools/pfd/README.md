# pfd

Fast parallel file finder written in Pith.

Walks directory trees in parallel with `std.fs.list_typed_nofollow` (zero-`stat` `d_type` traversal) and green-thread workers.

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

Measured on 2026-12-24 on a Ryzen 9 9950X (median of 7 interleaved warm runs writing to a pipe, verifying identical match counts across `pfd`, Blood `v0.0.22` `bfd`, `fd 10.5.2`, and `GNU find 4.11.0`, with `-H -I` so all four tools walk the same entries):

| Benchmark | `pfd` | `bfd` (Blood 0.0.22) | `fd 10.5.2` | `GNU find 4.11.0` | Matches |
|---|---:|---:|---:|---:|---:|
| `std/` all files | 0.79 ms | 0.89 ms | 4.49 ms | 0.98 ms | 137 |
| `/usr/include` `.h` files | 18.49 ms | 13.50 ms | 16.39 ms | 57.04 ms | 27135 |
| `/usr/include` substring `socket` | 16.66 ms | 12.54 ms | 15.57 ms | 54.45 ms | 161 |
| `/usr/include` max depth 2 | 3.66 ms | 3.08 ms | 8.32 ms | 7.78 ms | 8943 |
| `/usr/include` directories only | 16.20 ms | 12.71 ms | 15.90 ms | 54.94 ms | 3809 |
| `/usr/include` `.h` files (1 worker) | 49.60 ms | 54.59 ms | 69.32 ms | 65.90 ms | 27135 |

`pfd` leads all four tools on `std/` (`0.79 ms`, 5.7x faster than `fd`) and on single-worker `/usr/include` (`49.60 ms`). Across multi-worker `/usr/include` walks, `pfd` runs 2.1-3.4x faster than `GNU find`, beats `fd` 2.3x on max depth 2 and sits within 2-13% of `fd` on the remaining rows, and trails `bfd` by 19-37%.

## Testing

```sh
pith test tools/pfd/pfd_test.pith
```
