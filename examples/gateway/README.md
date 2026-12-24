# API gateway

An API gateway in about 980 lines of Pith (excluding comments and blank lines),
with no dependencies, that builds to one self-contained native binary (statically
linking the Pith runtime against system libc). The TLS, HTTP/2, gRPC, JWT and
metrics code it runs on is all standard library code that you can read.

```
pith build examples/gateway/main.pith -o gateway
./gateway examples/gateway/gateway.toml
```

To see it work without setting anything up, run one of the walkthroughs. Each
one starts its own backends and an identity provider, and prints what happens:

```
pith run examples/api_gateway.pith
pith run examples/api_gateway_grpc.pith
```

## What it does

| | |
|---|---|
| Listening | HTTP/1.1, or HTTPS with HTTP/2 negotiated, from one port |
| Upstreams | Plain HTTP/1.1 or HTTPS, and gRPC over h2c or TLS |
| Streaming | Large responses and those with no declared length, such as server-sent events, are relayed as they arrive |
| Routing | Path prefixes, with the prefix optionally stripped |
| Balancing | Round robin across a route's upstreams |
| Failure handling | Retries for repeatable methods, a circuit breaker per upstream, active health checks, per-route timeouts |
| Auth | Bearer tokens (RS256, PS256, ES256, EdDSA) checked against a JWKS URL, with the subject passed upstream |
| Limits | Requests per second per route, per token subject and per client address, a request body cap, and a connection cap |
| gRPC | Forwards unary and streaming calls for any service, with no generated code |
| Observability | `/metrics`, `/healthz`, and trace context carried upstream |
| Shutdown | On SIGTERM it stops accepting, finishes what is in flight, and exits |

The gateway removes headers a client should not control before forwarding. That
covers hop-by-hop headers, anything the `Connection` header names,
`X-Auth-Subject`, `X-Forwarded-For`, `X-Forwarded-Host`, and `X-Forwarded-Proto`.
It then sets `X-Forwarded-For` to the client's address, or, with
`trust_forwarded_for` for a gateway behind a load balancer, adds to the value
already there. A path with a literal backslash or an encoded slash or backslash
in a segment gets a 400, because a backend that decodes or normalizes before
routing could read it as a different path than the gateway checked.

## The files

| File | What it holds |
|---|---|
| `config.pith` | The TOML config, validated at startup |
| `upstream.pith` | The pool, the choice of upstream, and health checks |
| `proxy.pith` | Forwarding one HTTP request, with its retries |
| `auth.pith` | Checking bearer tokens |
| `limits.pith` | Per-subject and per-client-address rate limits |
| `tunnel.pith` | WebSocket upgrade tunnelling |
| `grpc_proxy.pith` | Forwarding gRPC calls |
| `server.pith` | Turning a config into listeners |
| `main.pith` | The executable |
| `gateway.toml` | Sample configuration |
| `demo_identity.pith`, `demo_fixture.pith` | An identity provider for the walkthroughs and the benchmark |

## How it compares

`bench/gateway_bench.sh` compares it with `bench/gateway.go` (Go's `net/http`)
and `bench/gateway_rust` (Rust `hyper` 1.x on `tokio` + `ring` for ES256). The
gateway gets 16 hardware threads, and wrk and the backends get the rest. These
are medians of 3 rotated 5-second runs, from the 2026-12-24 suite run on
`perf/runtime-speed` (`5cba9658`), on one machine over loopback.

| Scenario | Connections | | OK req/s | p50 | p99 | Failed | Peak memory |
|---|---:|---|---:|---:|---:|---:|---:|
| Plain | 64 | Pith | 687k | 88 us | 0.17 ms | 0 | 11.0 MB |
| | | Go | 289k | 194 us | 0.95 ms | 0 | 23.1 MB |
| | | Rust | 578k | 108 us | 0.24 ms | 0 | 12.3 MB |
| Plain | 256 | Pith | 715k | 360 us | 0.58 ms | 0 | 18.0 MB |
| | | Go | 399k | 686 us | 4.45 ms | 0 | 39.1 MB |
| | | Rust | 790k | 303 us | 0.54 ms | 0 | 22.3 MB |
| Plain | 1024 | Pith | 660k | 1.52 ms | 2.54 ms | 0 | 43.7 MB |
| | | Go | 349k | 3.61 ms | 22.3 ms | 0 | 100 MB |
| | | Rust | 955k | 0.94 ms | 21.2 ms | 0 | 65.4 MB |
| Bearer token | 64 | Pith | 209k | 301 us | 0.58 ms | 0 | 15.3 MB |
| | | Go | 89k | 628 us | 3.39 ms | 0 | 23.4 MB |
| | | Rust | 236k | 263 us | 0.69 ms | 0 | 11.7 MB |
| Bearer token | 256 | Pith | 212k | 1.28 ms | 1.86 ms | 0 | 19.4 MB |
| | | Go | 159k | 1.48 ms | 6.39 ms | 0 | 40.9 MB |
| | | Rust | 248k | 0.99 ms | 1.92 ms | 0 | 20.7 MB |
| Bearer token | 1024 | Pith | 203k | 4.76 ms | 9.03 ms | 0 | 47.1 MB |
| | | Go | 150k | 6.47 ms | 19.9 ms | 0 | 107 MB |
| | | Rust | 251k | 3.46 ms | 82.7 ms | 0 | 50.3 MB |
| Backend killed mid-run | 64 | Pith | 553k | 110 us | 0.24 ms | 0 | 11.4 MB |
| | | Go | 272k | 208 us | 0.93 ms | 0 | 23.2 MB |
| | | Rust | 550k | 114 us | 0.39 ms | 0 | 12.9 MB |
| Backend killed mid-run | 256 | Pith | 565k | 458 us | 0.69 ms | 0 | 19.0 MB |
| | | Go | 390k | 673 us | 4.08 ms | 0 | 39.1 MB |
| | | Rust | 603k | 454 us | 0.85 ms | 0 | 26.6 MB |
| Backend killed mid-run | 1024 | Pith | 533k | 2.02 ms | 3.64 ms | 0 | 47.3 MB |
| | | Go | 348k | 3.58 ms | 21.4 ms | 0 | 94.5 MB |
| | | Rust | 596k | 1.85 ms | 26.6 ms | 0 | 88.8 MB |

Against Go, Pith forwards plain requests 2.38x as fast at 64 connections,
1.79x at 256 and 1.89x at 1024, with a p99 5.5 to 8.8x lower and 52 to 56%
less memory. With a token to check, where most of the time goes to ES256
verification, Pith is 2.34x ahead of Go at 64 connections and 1.33 to 1.35x
ahead at 256 and 1024, with a p99 2.2 to 5.8x lower and 34 to 56% less memory.
Against Rust (`hyper` + `ring`), Pith is 1.19x faster at 64 connections plain
(687k vs 578k req/s) with 1.4x lower p99, and edges out Rust on failover at 64
connections (553k vs 550k req/s), while Rust scales further at 256-1024
connections (790k/955k vs 715k/660k plain and 248k-251k vs 212k-203k with
ES256 auth). Pith uses 11 to 33% less memory than Rust on plain forwarding at
every connection count (and 11 to 47% less on failover), keeps 1024-connection
plain p99 8.4x lower (2.54 ms vs 21.2 ms), holds ES256 auth p99 below Rust at
every connection count (0.58, 1.86, and 9.03 ms vs 0.69, 1.92, and 82.7 ms),
and keeps failover p99 below Rust at every connection count (0.24, 0.69, and
3.64 ms vs Rust's 0.39, 0.85, and 26.6 ms). None of the three lost a request
when a backend died.

The 2026-12-09 Wave 1 pass (`#1561`-`#1567`, `eb2635ef`) lifted plain
forwarding from 611k/657k/607k to 648k/692k/647k req/s (+5.4 to +6.6%),
ES256 auth from 195k/195k/188k to 204k/206k/196k req/s (+4.4 to +5.5%), and
backend failover from 475k/487k/461k to 547k/556k/528k req/s (+14.2 to
+15.2%, overtaking Rust at 64 connections), while trimming peak RSS across
every scenario through:

- Per-fd `POLLER_MASK`/`LAST_POLLER` tracking in `netpoll` (eliminating
  cross-worker `on_close` broadcast locks and self-disarming orphan `epoll`
  registrations), zero-alloc `SyncBlock::io_outcome` waits, stack-buffered
  `fdio` reads, inline lock slots in `failure::Frame`, and skipping redundant
  `poll(0)` checks on fresh replayable `ConnPool` checkouts (`#1564`).
- Lock-free `WorkerCache.runnext`, `STACK_POOL` batch donation fixes (`#1563`),
  and PIC `colocated = true` direct runtime calls (`#1567`).

The 2026-12-01 sprint (`8be8cae5` / `a8946a82`) lifted plain forwarding from
440k/456k/428k to 624k/680k/641k req/s (+42 to +50%) and ES256 auth from
160k/164k/156k to 199k/201k/193k req/s (+22 to +24%) through:

- 16-shard upstream `ConnPool` (`PoolShard`) with per-task stripe affinity and
  neighbor spill, removing global pool lock contention across workers.
- Lock-free `fast_closed` circuit breaker fast path (`std.resilience`),
  16-stripe cache-line-aligned metrics cells (`std.metrics`), per-task cached
  observability instruments and zero-alloc middleware dispatch (`std.web`), and
  a lock-free per-task JWKS cache (`std.crypto.jwks`) plus canonical base64url
  decoding without triple re-encoding (`std.crypto.jwt`).
- Single-pass raw response header parsing and relay (skipping response header
  map allocations in `examples/gateway/proxy.pith`), direct socket writes
  without an intermediate `BufferedBytesWriter`, reusable per-task TCP reader
  slots, and per-task round-robin upstream selection.

The 2026-11-04 run had Pith at 118k, 230k and 352k req/s on plain forwarding, so
Go was 2.4x ahead at 64 connections. These changes closed that gap:

- A mutex unlock leaves the woken task on the worker it was parked on (#1316).
  Before, the unlock moved it to the unlocking worker, the same rule that keeps
  channel fan-out fast. The gateway's pooled upstream connections and shared
  locks hit that path on every request, and the move cost most of its throughput.
- A worker whose own queue never empties now gives tasks that have never run a
  turn (#1315). Before, new connections on a busy server could wait seconds: a
  surge of 700 connections on a 4-worker server got no answers for whole runs,
  and failover runs saw 5-second client timeouts. #1316 alone would have made
  this worse, so #1315 landed first.
- The JWKS cache keeps the parsed key set between verifies (#1317), and a
  token's `kid` is read once (#1318).
- The HTTP client and the proxy path allocate less per request (#1319).

The cost is in #1316. A task that waits on a mutex beside CPU-bound tasks on the
same worker now waits longer for its turn. With 4 workers and 8 CPU-bound tasks,
a mutex-heavy test program went from about 0.8 s to 1.5 s. With no CPU-bound
tasks it went from 77 to 89 ms. With 2 it was faster than before, and with 3
about level. A server whose handlers are CPU-bound and share a lock will see
this; the gateway does not.

## What it does not do

- **A request body is buffered**, up to `max_body_bytes`, which keeps it in hand
  for a retry. An upload larger than memory allows will not work through it.
  The standard library can hand a body to the handler as it arrives
  (`ServerConfig.with_stream_request_bodies`), but a streamed body can't be sent
  twice, so the gateway keeps buffering.
- **WebSockets go to one upstream and are not retried.** `tunnel.pith` validates
  HTTP/1.1 `GET` requests carrying `Upgrade: websocket`, `Connection: upgrade`,
  and `Sec-WebSocket-Key`, forwards a sanitized handshake upstream, and enters
  bidirectional byte copying only after the upstream replies `101 Switching
  Protocols` with matching upgrade headers. A failure there is the client's to
  retry, and a TLS upstream gets a `501` for an upgrade.
- **An endless response holds a shutdown until its next piece.** A stream checks
  for a drain between pieces, so one whose upstream has gone quiet lasts until
  the grace period ends and is counted as unfinished work.
- **A gRPC backend's response headers and custom trailers stop at the gateway.**
  Only the status crosses back, and gRPC upstreams have no breaker or health
  check.
- **`/metrics` is on the public port.** Put it behind something.
