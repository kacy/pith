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

Measured on 2026-12-24 on a Ryzen 9 9950X (median of 7 interleaved warm runs, comparing `pdu`, Blood `v0.0.22` `bdu`, and `GNU du 9.12` on apparent byte totals):

| Benchmark | `pdu` | `bdu` (Blood 0.0.22) | `GNU du 9.12` | `pdu/bdu` | `du/pdu` |
|---|---:|---:|---:|---:|---:|
| `/usr/share/doc` apparent bytes (`-sb`) | 5.35 ms | 4.08 ms | 14.31 ms | 1.31x | 2.67x |
| `std/` apparent bytes (`-sb`) | 0.76 ms | 1.21 ms | 0.77 ms | 0.63x | 1.01x |
| `self-host/` apparent bytes (`-sb`) | 0.51 ms | 0.55 ms | 0.52 ms | 0.93x | 1.00x |
| `/usr/include` apparent bytes (`-sb`) | 22.80 ms | 14.33 ms | 77.05 ms | 1.59x | 3.38x |
| `/usr/include` depth 1 (`-b -d 1`) | 18.55 ms | 13.80 ms | 75.35 ms | 1.34x | 4.06x |
| `/usr/include` human summary (`-sh`) | 20.91 ms | 14.25 ms | 84.36 ms | 1.47x | 4.03x |
| `/usr/include` `-sb` (1 worker) | 81.35 ms | 76.45 ms | 77.67 ms | 1.06x | 0.95x |

Note: `/usr/share/doc`, `std/`, and `self-host/` match `bdu` and `du -sb` to the exact byte. Trees with hardlinked inodes (such as `/usr/include`) differ slightly (`493,152,197` vs `493,150,079` bytes) because `bdu` and GNU `du` deduplicate hardlinks by inode. On `/usr/share/doc` and `/usr/include`, `pdu` runs 2.7-4.1x faster than `GNU du` while trailing `bdu` by 31-59%; on `std/` and `self-host/`, `pdu` is fastest of the three.

## Testing

```sh
pith test tools/pdu/pdu_test.pith
```
