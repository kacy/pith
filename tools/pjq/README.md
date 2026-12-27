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

These are medians of 9 runs in milliseconds from 2026-12-27 (`81b37144`) on a
Ryzen 9 9950X, start of the process included. `bench/tools_bench.py` runs the
programs in turns, writes their output to a pipe, and checks that it matches.
"LLVM" is the tool built with the experimental LLVM backend. The other programs
are Blood 0.0.23's `bjq` and jq 1.8.2. The input is an NDJSON file with 500,000
events, and an array with 100,000 for the last row. `jq` and `bjq` add up with
a streaming `reduce (inputs | select(...))`.

| workload | Cranelift | LLVM | bjq | jq |
|---|---:|---:|---:|---:|
| extract -r | 70.63 | 49.56 | 44.72 | 521.11 |
| project -c | 94.55 | 69.59 | 55.85 | 723.82 |
| count | 64.29 | 45.71 | 275.64 | 519.14 |
| sum | 70.65 | 48.35 | 302.72 | 552.94 |
| sum (8 workers) | 25.99 | 23.03 | 299.86 | 552.90 |
| array extract -r | 17.47 | 11.77 | 10.38 | 129.85 |

`pjq` covers filters, projections and totals, and the other two are whole
languages. It is 7.4 to 21.3 times as fast as `jq`. Against `bjq` it is 4.3
times as fast on totals with one worker, and takes 1.6 to 1.7 times as long
when it prints records (1.1 to 1.25 with LLVM).

## Testing

```sh
pith test tools/pjq/pjq_test.pith
```
