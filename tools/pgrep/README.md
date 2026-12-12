# pgrep

Fast parallel literal text search written in Pith.

Uses `std.fs.list_regular_entries` (zero-`stat` `d_type` traversal skipping symlinks and special files), SIMD-backed `std.bytes.index_of_from` / `std.bytes.index_of_byte_from`, and Pith green-thread workers for parallel directory walking and file scanning.

## Build

```sh
pith build tools/pgrep/pgrep.pith
```

## Usage

```sh
# Search for a literal string recursively
./tools/pgrep/pgrep "typedef" /usr/include

# Count matching lines per file (like rg -F -c)
./tools/pgrep/pgrep -c "typedef" /usr/include

# Print grand total matching lines
./tools/pgrep/pgrep -s "typedef" /usr/include

# List files containing a match (short-circuits on first hit)
./tools/pgrep/pgrep -l "typedef" /usr/include

# Show line numbers and customize worker count
./tools/pgrep/pgrep -n -w 16 "spawn" std/
```

## Testing

```sh
pith test tools/pgrep/pgrep_test.pith
```
