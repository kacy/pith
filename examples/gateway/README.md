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
are medians of 3 rotated 8-second runs, from the 2026-12-04 suite run (after
#1550 and the readability refactor), on one machine over loopback.

| Scenario | Connections | | OK req/s | p50 | p99 | Failed | Peak memory |
|---|---:|---|---:|---:|---:|---:|---:|
| Plain | 64 | Pith | 611k | 99 us | 0.20 ms | 0 | 10.7 MB |
| | | Go | 291k | 191 us | 1.00 ms | 0 | 30.0 MB |
| | | Rust | 577k | 108 us | 0.29 ms | 0 | 12.8 MB |
| Plain | 256 | Pith | 657k | 390 us | 0.65 ms | 0 | 17.5 MB |
| | | Go | 410k | 656 us | 4.35 ms | 0 | 45.0 MB |
| | | Rust | 799k | 311 us | 0.53 ms | 0 | 24.4 MB |
| Plain | 1024 | Pith | 607k | 1.65 ms | 2.98 ms | 0 | 41.6 MB |
| | | Go | 359k | 3.39 ms | 20.5 ms | 0 | 102 MB |
| | | Rust | 950k | 0.98 ms | 2.08 ms | 0 | 67.2 MB |
| Bearer token | 64 | Pith | 195k | 324 us | 0.61 ms | 0 | 17.8 MB |
| | | Go | 95k | 585 us | 3.21 ms | 0 | 30.0 MB |
| | | Rust | 235k | 265 us | 0.71 ms | 0 | 11.7 MB |
| Bearer token | 256 | Pith | 195k | 1.29 ms | 2.43 ms | 0 | 23.7 MB |
| | | Go | 160k | 1.48 ms | 6.20 ms | 0 | 45.0 MB |
| | | Rust | 246k | 1.01 ms | 1.87 ms | 0 | 21.6 MB |
| Bearer token | 1024 | Pith | 188k | 5.48 ms | 8.71 ms | 0 | 46.3 MB |
| | | Go | 151k | 6.43 ms | 19.6 ms | 0 | 114 MB |
| | | Rust | 251k | 3.67 ms | 10.8 ms | 0 | 50.4 MB |
| Backend killed mid-run | 64 | Pith | 475k | 136 us | 0.22 ms | 0 | 10.6 MB |
| | | Go | 282k | 199 us | 0.84 ms | 0 | 27.0 MB |
| | | Rust | 537k | 114 us | 0.42 ms | 0 | 13.6 MB |
| Backend killed mid-run | 256 | Pith | 487k | 594 us | 0.75 ms | 0 | 17.9 MB |
| | | Go | 398k | 657 us | 3.97 ms | 0 | 43.0 MB |
| | | Rust | 599k | 449 us | 0.84 ms | 0 | 28.3 MB |
| Backend killed mid-run | 1024 | Pith | 461k | 2.16 ms | 3.29 ms | 0 | 44.7 MB |
| | | Go | 355k | 3.46 ms | 20.4 ms | 0 | 104 MB |
| | | Rust | 613k | 1.84 ms | 24.6 ms | 0 | 91.3 MB |

Against Go, Pith forwards plain requests 2.10x as fast at 64 connections,
1.60x at 256 and 1.69x at 1024, with a p99 5.1 to 6.9x lower and 59 to 64%
less memory. With a token to check, where most of the time goes to ES256
verification, Pith is 2.05x ahead of Go at 64 connections and 1.22 to 1.25x
ahead at 256 and 1024, with a p99 2.3 to 5.3x lower and 41 to 59% less memory.
Against Rust (`hyper` + `ring`), Pith is 1.06x faster at 64 connections plain
(611k vs 577k req/s) with 1.46x lower p99, while Rust scales further at
256-1024 connections (799k/950k vs 657k/607k plain and 235k-251k vs 188k-195k
with ES256 auth). Pith uses 16 to 38% less memory than Rust on plain forwarding
at every connection count (and 22 to 51% less on failover), has lower p99 on
ES256 auth at 64 and 1024 connections (0.61 and 8.71 ms vs 0.71 and 10.8 ms),
and keeps failover p99 below Rust at every connection count (0.22, 0.75, and
3.29 ms vs Rust's 0.42, 0.84, and 24.6 ms). None of the three lost a request
when a backend died.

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
