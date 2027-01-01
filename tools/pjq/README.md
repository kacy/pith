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

These are medians of 7 runs in milliseconds from 2027-01-01 (`0734d0b5`) on a
Ryzen 9 9950X, start of the process included. `bench/tools_bench.py` runs the
programs in turns, writes their output to a pipe, and checks that it matches.
"LLVM" is the tool built with `pith build --release`. The other programs
are Blood 0.0.25's `bjq` and jq 1.8.2. The input is an NDJSON file with 500,000
events, and an array with 100,000 for the last row. `jq` and `bjq` add up with
a streaming `reduce (inputs | select(...))`.

| workload | Cranelift | LLVM | bjq | jq |
|---|---:|---:|---:|---:|
| extract -r | 60.24 | 42.42 | 43.65 | 522.82 |
| project -c | 77.63 | 55.43 | 52.01 | 732.33 |
| count | 53.79 | 39.17 | 267.86 | 518.15 |
| sum | 60.64 | 43.02 | 308.04 | 554.69 |
| sum (8 workers) | 24.43 | 23.10 | 309.45 | 554.44 |
| array extract -r | 14.95 | 11.41 | 10.08 | 130.09 |

`pjq` covers filters, projections and totals, and the other two are whole
languages. It is 8.7 to 22.7 times as fast as `jq` (11.4 to 24.0 with LLVM).
Against `bjq`, it is 5.0 to 5.1 times as fast on totals with one worker (6.8 to
7.2 with LLVM, 13.4 with 8 workers). When printing records, LLVM edges ahead on
`extract -r` (42.42 vs 43.65 ms) and trails by 7% on `project -c` and 13% on
`array extract -r` (Cranelift takes 1.38 to 1.49 times as long).

## Testing

```sh
pith test tools/pjq/pjq_test.pith
```
