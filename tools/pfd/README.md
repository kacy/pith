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

## Testing

```sh
pith test tools/pfd/pfd_test.pith
```
