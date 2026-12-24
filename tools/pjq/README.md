# pjq

Streaming JSON and NDJSON query processor written in Pith.

Uses a single-pass flat-object byte scanner and validator over `std.bytes` (`memchr` line splitting) with chunked NDJSON streaming and automatic fallback to `std.json` for nested objects, arrays, escapes, and multi-line documents. Supports `.[]` top-level JSON array iteration and optional multi-worker chunked NDJSON processing with `-w`.

The input is a stream of JSON values (or a top-level JSON array with `.[]`). A value can be on one line or on several, and output keeps the input order. `pjq` validates every flat record, reports the first malformed line on stderr, and exits with status 2. A sum that does not fit in 64 bits is also an error.

A byte that is not UTF-8 stays as it is in a flat record. A record that needs `std.json` reads it as U+FFFD.

## Build

```sh
pith build tools/pjq/pjq.pith
```

## Usage

```sh
# Filter NDJSON records and print raw field values
./tools/pjq/pjq -r 'select(.status == 200 and .latency_ms > 50) | .user' events.ndjson

# Iterate a top-level JSON array
./tools/pjq/pjq -r '.[] | select(.status == 200 and .latency_ms > 50) | .user' events_array.json

# Streaming filter + count and integer sum
./tools/pjq/pjq --stats bytes 'select(.status == 200 and .latency_ms > 50)' events.ndjson

# Parallel NDJSON aggregation across 8 green-thread workers
./tools/pjq/pjq -w 8 --stats bytes 'select(.status == 200 and .latency_ms > 50)' events.ndjson

# Extract a nested field from a pretty-printed JSON document
cat config.json | ./tools/pjq/pjq -r '.server.host'
```

## Benchmarks

Measured on 2026-12-24 on a Ryzen 9 9950X using a 48.3 MB NDJSON file (500,000 event records) and a 9.7 MB JSON array file (100,000 records) on a native Linux filesystem (median of 5 interleaved warm runs, verifying byte-identical stdout across `pjq`, Blood `v0.0.22` `bjq`, and `jq 1.8.2`; `bjq` and `jq` use streaming `reduce (inputs | select(...))` for the count and sum rows):

| Benchmark | `pjq` | `bjq` (Blood 0.0.22) | `jq 1.8.2` | `pjq/bjq` | `jq/pjq` |
|---|---:|---:|---:|---:|---:|
| 500k NDJSON filter + raw extract (`-r`) | 97.61 ms | 43.90 ms | 515.91 ms | 2.22x | 5.29x |
| 500k NDJSON filter + compact projection (`-c`) | 123.68 ms | 51.33 ms | 628.43 ms | 2.41x | 5.08x |
| 500k NDJSON filter + count (1w) | 91.66 ms | 221.50 ms | 516.47 ms | 0.41x | 5.63x |
| 500k NDJSON filter + sum bytes (1w) | 98.60 ms | 238.25 ms | 535.34 ms | 0.41x | 5.43x |
| 500k NDJSON filter + sum bytes (`-w 8`) | 28.65 ms | 237.10 ms | 535.52 ms | 0.12x | 18.69x |
| 100k JSON array `.[]` filter + raw (`-r`) | 22.37 ms | 10.66 ms | 127.49 ms | 2.10x | 5.70x |

Note on scope: `pjq` implements a focused filter, projection, and aggregation subset rather than the full `jq` programming language that `jq` and `bjq` support. On `-r`, `-c`, and `.[]`, all three tools execute the same filter expression; `pjq` runs 5.1-5.7x faster than `jq` while trailing `bjq` by 2.1-2.4x. On `--count` and `--sum`, `pjq` runs 2.4x faster than `bjq` on one worker (`8.3x` with `-w 8`) and 5.4-18.7x faster than `jq`.

## Testing

```sh
pith test tools/pjq/pjq_test.pith
```
