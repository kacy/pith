# pjq

Fast streaming JSON and NDJSON query processor written in Pith.

Uses a zero-allocation byte scanner over `std.bytes` (`memchr` line splitting) for flat NDJSON records with automatic fallback to `std.json` for nested objects, arrays, escapes, projections, and multi-line documents. Supports optional multi-worker chunked NDJSON processing with `-w`.

The input is a stream of JSON values. A value can be on one line or on several, and output keeps the input order. `pjq` skips text that is not JSON, reports its first line on stderr, and exits with status 2. It does not check the rest of a record that the filter has already rejected. A sum that does not fit in 64 bits is also an error.

A byte that is not UTF-8 stays as it is in a flat record. A record that needs `std.json` reads it as U+FFFD.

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
| Filter + raw extract (`-r`) | **123.28 ms** | 511.81 ms | **4.2x faster** |
| Filter + compact projection (`-c`) | **437.44 ms** | 625.98 ms | **1.4x faster** |
| Filter + count (`--count`, 1w) | **103.23 ms** | 514.67 ms | **5.0x faster** |
| Filter + sum bytes (`--sum`, 1w) | **120.48 ms** | 531.81 ms | **4.4x faster** |
| Filter + sum bytes (`-w 8 --sum`) | **28.77 ms** | 543.29 ms | **18.9x faster** |

## Testing

```sh
pith test tools/pjq/pjq_test.pith
```
