# Benchmark history

Older dated sweeps, moved out of `bench/README.md` on 2026-12-12 without
changes. Their numbers hold for their date, machine and commit. The current
numbers are in [README.md](README.md), and the dated tuning notes are in
[docs/history/performance-log.md](../docs/history/performance-log.md).

## Guarded locking against its base (2026-11-06)

The guarded-locking stack (#1324, #1325, #1326) adds `locked` blocks, `guard`
blocks, `holding` functions and the E309 lint, and moves std's lock and unlock
pairs into blocks and its shared state into guard blocks. The tip of the stack
was measured against a1754077, the main commit the stack branched from, on the
setup above.

The cross-language suite ran once on each tree. 41 of its 46 Pith rows are
within 2 percent of each other, and three more are 2.6 to 3.4 percent faster
on the stack (`lock_sweep/labels`, `catalog_workload`, `lock_sweep/readfile`).
The other two moved further and were raced, 21 interleaved rounds each:

| benchmark | base | stack | change |
|---|---:|---:|---:|
| lock_sweep/spawn | 47.3 ms [37.0-48.2] | 45.5 ms [36.0-46.6] | -3.9% |
| substring_search/absent | 0.9 ms | 0.9 ms | +1.1% |

`lock_sweep/spawn` has two modes, near 37 ms and near 47 ms, and the base's
suite run happened to land on the faster one.

The HTTP sweep and the gateway alternated base and stack runs, three each, with
five more gateway runs at 1024 connections because its p99 there swings by a
millisecond from run to run. Medians:

| http server | base req/s | stack req/s | base p99 | stack p99 |
|---:|---:|---:|---:|---:|
| 32 | 1.17M | 1.16M | 53 us | 53 us |
| 128 | 1.85M | 1.80M | 110 us | 109 us |
| 256 | 1.93M | 1.94M | 196 us | 185 us |
| 1024 | 1.93M | 1.94M | 990 us | 870 us |

| gateway | conns | base req/s | stack req/s | base p99 | stack p99 |
|---|---:|---:|---:|---:|---:|
| plain | 64 | 472k | 469k | 276 us | 262 us |
| plain | 256 | 485k | 484k | 950 us | 1060 us |
| plain | 1024 | 465k | 467k | 4.3 ms | 4.5 ms |
| auth | 64 | 150k | 150k | 789 us | 777 us |
| auth | 256 | 152k | 153k | 3.4 ms | 3.0 ms |
| auth | 1024 | 147k | 147k | 10.3 ms | 11.6 ms |
| failure | 1024 | 407k | 406k | 4.2 ms | 4.1 ms |

The gateway's peak memory moved by under 3 percent in every row, and no
request failed in either tree.

The gRPC Pith client ran five rounds against the grpc-go server, alternating
trees, with the server pinned to CPUs 8-15,24-31 and the client to 0-7,16-23:

| payload | concurrency | base | stack |
|---|---:|---:|---:|
| 16 B | 1 | 37.8k | 37.7k |
| 1 KiB | 1 | 35.3k | 37.0k |
| 16 B | 8 | 103.1k | 103.6k |
| 1 KiB | 8 | 83.7k | 84.0k |

Checking costs a little more, since the checker now walks each body with a set
of held mutexes. Both compilers ran on the base tree's sources for seven
interleaved rounds:

| job | base | stack | change |
|---|---:|---:|---:|
| `pith check self-host/ir_emitter_core.pith` | 278 ms | 282 ms | +1.4% |
| `pith check std/net/http.pith` | 273 ms | 277 ms | +1.4% |
| `pith build self-host/pith_main.pith` | 1206 ms | 1208 ms | +0.1% |

The regression suite passed on the stack, memcheck and AddressSanitizer
included. ThreadSanitizer reports the same findings on both trees: a race on a
test's own global in `test_tls_server_config_release`, thread leaks in
`test_task_handle_scope` and the HTTP/2 connection tests, and the intermittent
HTTP/2 client race.

## Against a minimal Go server (2026-10-25)

`bench/http_sweep.sh` runs four servers on the same `/item?id=N` route and
body: Pith's std.net.http (`bench/http_server.pith`), Go's net/http
(`bench/http_server.go`), a minimal Go server on net and bufio
(`bench/http_server_min.go`), and fasthttp (`bench/fasthttp`). The server runs
on one CCD of the 9950X (CPUs 0-7,16-23, with 16 workers or GOMAXPROCS=16) and
wrk runs on the other with 16 threads. The table has the median req/s and p99
of 3 interleaved 10-second runs on main at 2c531be4:

| conns | pith | net/http | minimal go | fasthttp |
|---:|---:|---:|---:|---:|
| 32 | 1.19M, 51 µs | 746k, 302 µs | 1.33M, 314 µs | 1.33M, 315 µs |
| 128 | 1.71M, 140 µs | 779k, 1.36 ms | 2.18M, 509 µs | 2.15M, 512 µs |
| 256 | 1.77M, 235 µs | 987k, 1.92 ms | 2.20M, 823 µs | 2.18M, 880 µs |
| 1024 | 1.75M, 1.14 ms | 1.16M, 4.11 ms | 2.26M, 1.67 ms | 2.18M, 2.11 ms |

Pith serves about 80% as many requests as the minimal Go server from 128
connections up, and 90% at 32. It serves 1.5 to 2.2 times as many as
net/http, and its p99 is the lowest of the four at every connection count.

The sweep needs all 16 wrk threads. With 8, its old default, wrk held the
minimal Go server and fasthttp near 1.65M req/s, with the minimal Go server's
CPUs about 24% idle, and Pith read 5% ahead of them at 1024 connections. With
16, the minimal Go server is about 6.5% idle at 1024 connections and Pith
about 0.5%, so both are close to CPU bound. The difference is user-space CPU:
#1188 measured 3.2 µs per request for Pith against 1.5 µs for the minimal Go
server, with about the same kernel time for both.

```
WRK=wrk PITH=./target/release/pith bench/http_sweep.sh
```

## Scaling to 32 hardware threads (2026-10-23)

Every figure above this section came from a two-core box. On a 32-thread
Ryzen 9 9950X the green backend starts 32 workers by default, and several
benchmarks ran slower than they did with 4. These are the medians from one
script, run the same way against `main` before and after the scaling fixes:

| benchmark (32 workers unless noted) | before | after |
|---|---:|---:|
| `http_server`, `wrk -t 8 -c 256` | 36k req/s, p99 326 ms | 884k req/s, p99 1.7 ms |
| `http_server_mt`, same load | 36k req/s | 876k req/s |
| `web_hello`, same load | 30k req/s | 716k req/s |
| `http_server_go`, same load | 607k req/s | 615k req/s |
| `green_fanout 200000` | 9,484 ms | 146 ms |
| `green_fanout 200000`, 1 worker | 86-319 ms | 94-361 ms |
| `task_pingpong` | 538 ms | 57 ms |
| `task_pingpong_trials 200 20000`, pairs split | 96% | 2% |
| `chan_fanout 1000000` | 107-129 ms | 93-109 ms |
| `cpu_parallel_sync 200 200000` | 269-380 ms | 351-380 ms |

The single-threaded benchmarks (event ledger, std pipeline, catalog
workload, generic sort, string buffer, zstd) did not move. `green_fanout`
and `chan_fanout` swing by 2x or more between runs on this machine, so their
rows are ranges or medians of interleaved runs, not single readings.

Four problems caused the slowdown, and each fix was measured on its own:

- A fresh spawn woke every worker. One took the task and the other 31
  scanned all 32 queues under their locks and parked again, which cost about
  28 park/wake round trips per spawned task. The scheduler now wakes a
  single searching worker, which hands the search on when more work is
  queued (Go's spinning-worker rule), and idle workers read queue lengths
  from atomics instead of locking every queue.
- Every list and map allocation and free took one global lock in the
  runtime's handle registry. Sharding it 64 ways raised HTTP at 4 workers
  from 141k to 350k req/s.
- Every buffered read and write in `std.io` took one process-wide mutex,
  although the state it guarded is per task. With it removed and the old
  scheduler kept, HTTP at 32 workers reached 272k req/s on 6 cores, capped
  by the next item.
- One reactor thread served every socket, behind one registry lock that
  every wait took. Each worker now has its own epoll poller and parks in it,
  so a socket that becomes ready wakes the worker that owns its task.

With only the two lock fixes, HTTP at 32 workers reads 272k req/s, and with only
the scheduler and poller changes, 57k.

To check a change for this kind of regression, sweep the worker count. A
benchmark that gets slower as workers are added has a shared bottleneck:

```
for w in 1 4 8 16 32; do PITH_GREEN_WORKERS=$w ./bench/green_fanout 200000; done
PITH_GREEN_STATS=1 ./bench/green_fanout 50000   # worker-parks should be near the task count
```

One known gap remains. A task still pins to the worker that first runs it,
so connections land on whichever workers are awake when they arrive: with 32
connections on 32 workers, 13 workers did all the work. Letting idle
workers take part of a busy worker's pinned backlog evened the spread but
did not raise throughput here, because `wrk` ran on the same machine and
used the cores the idle workers would have had. It needs a separate client
machine to measure.

## Global lock sweep (2026-10-24)

After the scaling work above, `bench/lock_sweep.pith` measures shared state
that the HTTP benchmarks do not exercise. Every mode does the same total work
split across `tasks` tasks, so state that scales prints the same time or less
as tasks are added, and state behind one lock prints more:

```
pith build bench/lock_sweep.pith
./bench/lock_sweep spawn 1 1600000
./bench/lock_sweep spawn 32 1600000
```

`bench/tls_server.pith` is `http_server`'s shape over TLS, with the
live-test fixture certificate. Load it with `wrk https://127.0.0.1:<port>/`.

On the 32-thread Ryzen 9 9950X, at 32 workers, before and after the sweep:

| benchmark | before | after |
|---|---:|---:|
| `http_server`, `wrk -t 8 -c 256` | 870k req/s | 1.19M req/s |
| `web_hello`, same load | 696k req/s | 1.04M req/s |
| `tls_server`, same load, keep-alive | 138k req/s | 1.11M req/s |
| `lock_sweep log`: filtered `log.debug`, 1 / 32 tasks | 172 / 431 ms | 32 / 17 ms |
| `lock_sweep spawn`: spawn and await, 1 / 32 tasks | 885 / 2,741 ms | 725 / 157 ms |
| `lock_sweep breaker`: a breaker per task, 1 / 32 tasks | 71 / 1,711 ms | 55 / 23 ms |
| `lock_sweep trace`: span start and end, 1 / 32 tasks | 7,596 / 4,531 ms | 5,870 / 968 ms |
| `lock_sweep labels`: labeled counter write, 1 / 32 tasks | 4,090 / 1,816 ms | 4,080 / 477 ms |
| `metrics_contention 5 4000000 32 labels` | 40,135 ms | 1,198 ms |

Each row was a single global lock on a per-operation path:

- The handle registry still had a lock per shard on every list allocation and
  free, and maps and sets registered there although nothing ever read their
  entries. Maps and sets no longer register, and the list registry uses a
  cheap hash and 256 shards.
- Every `AtomicInt` operation validated its handle through that registry, so
  the lock-free integer took a lock. Cells are now checked by magic word.
- The green task slab had one lock for every spawn, finish and reclaim, and
  the stack pool one for every stack taken and returned. The slab is sharded
  by blocks of task IDs, and each worker keeps its own stack cache.
- `log.debug` took the settings lock before checking the level. The level is
  now mirrored in an atomic and checked first.
- Every rate limiter and circuit breaker shared one module lock. Each now
  has its own.
- `uuid.v7` took a mutex for its counter, twice per root trace span. It is now
  one atomic. Secure random bytes opened `/dev/urandom` per call, and the
  open and close contended on the process's fd table. On Linux it now uses
  `getrandom`. The finished-span buffer is sharded by trace ID.
- Every labeled metric write resolved its series under the shard lock of
  that series, so tasks writing one hot series queued on one lock. Each task
  now caches the series it has resolved.
- Every TLS read and write looked its connection up in one map under one
  lock. The registry is sharded by handle.

Two limits the sweep found are not locks. TLS handshakes are CPU-bound in
RSA-PSS signing and SHA-2, and reach about 14k per second at 32 workers.
`lock_sweep readfile` stops scaling at 4 tasks, the file pool's thread cap,
and a larger cap made it slower, because jobs then landed on sleeping pool
threads instead of spinning ones. The `readfile` mode also exposed a lost wake
in the blocking pool that could park a task forever. That fix is separate.

The remaining module-wide locks are in `std.web.session` (every session
access), the Postgres and MySQL pool registries (every acquire and release),
`std.crypto.jwks`, gRPC stream tracking and `std.shutdown`. None appeared in
the profiles above, but none of these benchmarks exercises them.

## Everyday stdlib hot paths (2026-12-16)

`bench/app_std.pith` covers common application stdlib paths outside the
cross-language suite in `bench/compare.list`: UUID v4/v7 generation and
parsing, hex decoding, structured JSON logging to a file, 100-route web
dispatch with global and scoped middleware, CSV parsing, and HTML template
rendering. `bench/check_everyday.sh` runs both `bench/app_std.pith` and
edit-compile-check timings (`build_small_ms`, `check_app_std_ms`,
`build_app_std_ms`) against `bench/everyday_baseline.tsv` to catch regressions:

```
./bench/check_everyday.sh
```

Pure-Pith stdlib tuning (no runtime or compiler changes), median of 3 trials:

| benchmark | before | after | speedup |
|---|---:|---:|---:|
| `uuid_v4` (`n=50000`) | 23 ms | 9 ms | 2.6x |
| `uuid_v7` (`n=50000`) | 25 ms | 8 ms | 3.1x |
| `uuid_parse` (`n=100000`) | 82 ms | 31 ms | 2.6x |
| `hex_decode` (`n=100000`, 64-char) | 83 ms | 11 ms | 7.5x |
| `log_json_file` (`n=5000`, 4 fields to file) | 35 ms | 25 ms | 1.4x |
| `web_route_100` (`n=20000`, 100 routes + middleware) | 63 ms | 9 ms | 7.0x |
| `csv_parse_50r` (`n=2000` x 50 rows) | 41 ms | 17 ms | 2.4x |
| `template_render` (`n=10000`, loop + HTML escaping) | 17 ms | 11 ms | 1.5x |

Also included in the same pass (not timed in `app_std.pith`): coalescing
`Parse + Bind + Describe + Execute + Sync` into one write in `std.postgres`
extended queries and switching `RowDescription` / `DataRow` column decoding to
`bytes.index_of_byte_from` and `bytes.substring_utf8`.

## Developer edit-compile-check loop (2026-12-16)

Profiling `pith check bench/app_std.pith` and `pith build bench/app_std.pith`
(60 transitive `std/` modules) showed `ir_driver` accounted for 87% of total
build wall time (Cranelift + linking was ~115-128 ms):

| metric | before | after | speedup |
|---|---:|---:|---:|
| `check_app_std_ms` (`pith check`) | 390 ms | 310 ms | 1.26x (-21%) |
| `build_app_std_ms` (`pith build`) | 985 ms | 662 ms | 1.49x (-33%) |
| `app_std.ir` emitted functions | 3,591 | 1,091 | 3.3x fewer |
| `app_std.ir` lines | 123,154 | 90,697 | -26% |
| `self-host/bootstrap/ir_driver.ir` | - | -30,079 lines | smaller seed |

What drove the win:

- Strip top-level `test "..."` blocks from imported modules in `driver.pith`
  before lexing (preserving line numbers and multi-line bracket depth), avoiding
  lexing, parsing, and type-checking ~21k lines of `std/` test blocks on every
  check/build.
- Emit non-generic optional, struct, and enum destructors, tracers, and
  boxed-enum equality helpers on demand (only when referenced by an emitted
  body), skipping empty `__cc_register_tracers_mN` startup functions in imported
  modules.
- Seed `Drop.drop` methods and struct/enum field defaults in `program_graph.pith`
  only when their type is reached (recursing through struct fields, enum
  variants, tuples, and function types), and skip unreachable functions in
  `ir_alpha_rename_module` and `ir_walk_module_fns`.
- Cache per-root struct/enum declarations, imported free-function return
  signatures, and imported impl method signatures across modules in
  `ir_metadata_collect.pith`, eliminating O(M^2) metadata re-collection (`p2`
  dropped from 134 ms to 30 ms), and skip full emission for dead imported
  modules.
- Added `PITH_TIMINGS=1` phase reporting in `ir_driver.pith`.

