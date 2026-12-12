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

## Testing

```sh
pith test tools/pjq/pjq_test.pith
```
