# pdu

Fast parallel disk usage estimator written in Pith.

Walks directory trees in parallel with `std.fs.read_dir_nofollow` (zero-`stat` directory classification, one `stat` per file, non-following symlink sizing) and green-thread workers. A total that does not fit in 64 bits is an error with exit status 2.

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

## Benchmarks

Measured on a native Linux filesystem (median of 7 to 9 interleaved warm runs, comparing `pdu` against `GNU du 9.12` on apparent byte totals):

| Benchmark | `pdu` | `GNU du 9.12` | `pdu` vs `du` |
|---|---:|---:|---:|
| `/usr/share/doc` apparent bytes (`-sb`) | **6.22 ms** | 13.71 ms | **2.20x faster** |
| `std/` apparent bytes (`-sb`) | 1.30 ms | **0.67 ms** | 1.94x slower |
| `self-host/` apparent bytes (`-sb`) | 1.21 ms | **0.46 ms** | 2.63x slower |
| `/usr/include` apparent bytes (`-sb`) | 47.80 ms | **43.59 ms** | 1.10x slower |
| `/usr/include` human summary (`-sh`) | 46.92 ms | **42.99 ms** | 1.09x slower |
| `/usr/include` depth 1 (`-b -d 1`) | **14.59 ms** | 42.16 ms | **2.89x faster** |

Note: `/usr/share/doc`, `std/`, and `self-host/` match `du -sb` to the exact byte. Trees with hardlinked inodes (such as `/usr/include`) differ slightly because GNU `du` deduplicates hardlinks by inode.

## Testing

```sh
pith test tools/pdu/pdu_test.pith
```
