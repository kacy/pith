# pdu

Fast parallel disk usage estimator written in Pith.

Walks directory trees in parallel with `std.fs.read_dir_nofollow` (zero-`stat` directory classification, one `stat` per file, non-following symlink sizing) and green-thread workers.

## Build

```sh
pith build tools/pdu/pdu.pith
```

## Usage

```sh
# Summarize apparent byte total (like du -sb)
./tools/pdu/pdu -sb /usr/include

# Human-readable summary
./tools/pdu/pdu -sh /usr/include

# Per-subdirectory breakdown up to depth 1
./tools/pdu/pdu -d 1 -h .
```

## Testing

```sh
pith test tools/pdu/pdu_test.pith
```
