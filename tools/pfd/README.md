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

Measured on a native Linux filesystem (median of 9 interleaved warm runs writing to a pipe, verifying identical match counts across `pfd`, `fd 10.5.2`, and `GNU find 4.11.0`, with `-H -I` so all three tools walk the same entries):

| Benchmark | `pfd` | `fd 10.5.2` | `GNU find 4.11.0` | Matches |
|---|---:|---:|---:|---:|
| `std/` all files | 1.47 ms | 9.27 ms | **0.92 ms** | 137 |
| `/usr/include` `.h` files | 26.54 ms | **19.55 ms** | 33.92 ms | 26842 |
| `/usr/include` substring `socket` | 26.37 ms | **19.24 ms** | 31.69 ms | 98 |
| `/usr/include` max depth 2 | 6.56 ms | 9.96 ms | **6.55 ms** | 8616 |
| `/usr/include` directories only | 26.28 ms | **19.06 ms** | 25.97 ms | 2464 |
| `/usr/include` `.h` files (1 worker) | **28.89 ms** | 37.48 ms | 34.55 ms | 26842 |

## Testing

```sh
pith test tools/pfd/pfd_test.pith
```
