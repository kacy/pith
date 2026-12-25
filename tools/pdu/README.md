# pdu

Fast parallel disk usage estimator written in Pith.

Walks directory trees in parallel with `std.fs.dir_slab` (packed zero-`stat` directory classification with per-file sizing and `'H'` hardlink records) and `std.fs.tree_usage_dedup` over green-thread workers, deduplicating hardlinks accurately across single-worker, multi-worker, `-d 1`, and multi-root runs. A total that does not fit in 64 bits is an error with exit status 2.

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

Measured on 2026-12-24 (`aac3d97d`) on a Ryzen 9 9950X (median of 7 interleaved warm runs, comparing `pdu`, Blood `v0.0.22` `bdu`, and `GNU du 9.12` on apparent byte totals; the multi-worker `/usr/include` `-sb` and `-b -d 1` `pdu` rows were re-measured on `bbfaf451` after exact cross-worker hardlink deduplication landed):

| Benchmark | `pdu` | `bdu` (Blood 0.0.22) | `GNU du 9.12` | `pdu/bdu` | `du/pdu` | Totals (`pdu` / `bdu` / `du`) |
|---|---:|---:|---:|---:|---:|---|
| `/usr/share/doc` apparent bytes (`-sb`) | 5.42 ms | 3.96 ms | 14.68 ms | 1.37x | 2.71x | `267402265 / 267402265 / 267402265` |
| `std/` apparent bytes (`-sb`) | 0.80 ms | 1.17 ms | 0.81 ms | 0.68x | 1.02x | `5128177 / 5128177 / 5128177` |
| `self-host/` apparent bytes (`-sb`) | 0.50 ms | 0.53 ms | 0.48 ms | 0.94x | 0.97x | `50522411 / 50522411 / 50522411` |
| `/usr/include` apparent bytes (`-sb`) | 18.24 ms | 13.96 ms | 75.59 ms | 1.31x | 4.14x | `493150079 / 493150079 / 493150079` |
| `/usr/include` depth 1 (`-b -d 1`) | 18.55 ms | 14.22 ms | 80.67 ms | 1.30x | 4.35x | `493150079 / 493150079 / 493150079` |
| `/usr/include` human summary (`-sh`) | 20.70 ms | 14.44 ms | 75.95 ms | 1.43x | 3.67x | `470M / 471M / 471M` |
| `/usr/include` `-sb` (1 worker) | 70.98 ms | 71.62 ms | 77.43 ms | 0.99x | 1.09x | `493150079 / 493150079 / 493150079` |

Note: all apparent-byte runs (`/usr/share/doc`, `std/`, `self-host/`, and single-worker, multi-worker, and `-d 1` `/usr/include`) match `bdu` and `du -sb` to the exact byte (`493,150,079` bytes on `/usr/include`), using `std.fs.dir_slab(..., 9)` `'H'` records and `std.fs.tree_usage_dedup` to deduplicate hardlinks across workers, `-d 1` buckets, and multiple roots (fixed in `bbfaf451`). On `-sh`, `pdu` prints `470M` vs `471M` for `bdu` and `du` because `pdu` truncates whole MiB (`470.3 MiB` -> `470M`) while `du` rounds up. On `/usr/include`, multi-worker `pdu` runs 4.1-4.4x faster than `GNU du` (2.7x faster on `/usr/share/doc`) while trailing `bdu` by 30-31% on `-sb` and `-b -d 1` (43% on `-sh`); `pdu` beats `bdu` on `std/` (`0.80` vs `1.17 ms`), `self-host/` (`0.50` vs `0.53 ms`), and single-worker `/usr/include` (`70.98` vs `71.62 ms`, 1.09x faster than `GNU du`).

## Testing

```sh
pith test tools/pdu/pdu_test.pith
```
