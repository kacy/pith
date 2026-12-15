# pjq

Fast streaming JSON and NDJSON query processor written in Pith.

Uses a zero-allocation byte scanner over `std.bytes` (`memchr` line splitting) for flat NDJSON records with automatic fallback to `std.json` for nested objects, arrays, escapes, projections, and multi-line documents. Supports optional multi-worker chunked NDJSON processing with `-w`.

## Build

```sh
pith build tools/pjq/pjq.pith
```

## Usage

```sh
# Filter NDJSON records and print raw field values
./tools/pjq/pjq -r 'select(.status == 200 and .latency_ms > 50) | .user' events.ndjson

# Fast streaming filter + count and integer sum
./tools/pjq/pjq --stats bytes 'select(.status == 200 and .latency_ms > 50)' events.ndjson

# Parallel NDJSON aggregation across 8 green-thread workers
./tools/pjq/pjq -w 8 --stats bytes 'select(.status == 200 and .latency_ms > 50)' events.ndjson

# Extract a nested field from a pretty-printed JSON document
cat config.json | ./tools/pjq/pjq -r '.server.host'
```

## Benchmarks

Measured on a 48.3 MB NDJSON file (500,000 event records) on a native Linux filesystem (median of 5 interleaved warm runs, verifying byte-identical stdout against `jq 1.8.2` using streaming `reduce inputs` for aggregations):

| Benchmark | `pjq` | `jq 1.8.2` | `pjq` vs `jq` |
|---|---:|---:|---:|
| Filter + raw extract (`-r`) | **139.07 ms** | 510.33 ms | **3.7x faster** |
| Filter + compact projection (`-c`) | **553.21 ms** | 625.67 ms | **1.1x faster** |
| Filter + count (`--count`, 1w) | **117.35 ms** | 515.86 ms | **4.4x faster** |
| Filter + sum bytes (`--sum`, 1w) | **137.73 ms** | 532.70 ms | **3.9x faster** |
| Filter + sum bytes (`-w 8 --sum`) | **32.10 ms** | 532.59 ms | **16.6x faster** |

## Testing

```sh
pith test tools/pjq/pjq_test.pith
```
