# API gateway

An API gateway in about 1,030 lines of Pith, with no dependencies, that builds to
one static binary. The TLS, HTTP/2, gRPC, JWT and metrics code it runs on is all
standard library code that you can read.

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
already there. A path with an encoded slash or backslash in a segment gets a
400, because a backend that decodes before routing could read it as a different
path than the gateway checked.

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
are medians of 3 rotated 8-second runs, from the 2026-12-01 suite run
(`318d54f5`), on one machine over loopback.

| Scenario | Connections | | OK req/s | p50 | p99 | Failed | Peak memory |
|---|---:|---|---:|---:|---:|---:|---:|
| Plain | 64 | Pith | 440k | 135 us | 0.36 ms | 0 | 12 MB |
| | | Go | 289k | 193 us | 0.94 ms | 0 | 28 MB |
| | | Rust | 545k | 109 us | 0.69 ms | 0 | 17 MB |
| Plain | 256 | Pith | 456k | 536 us | 1.37 ms | 0 | 18 MB |
| | | Go | 412k | 657 us | 4.36 ms | 0 | 45 MB |
| | | Rust | 792k | 310 us | 0.56 ms | 0 | 25 MB |
| Plain | 1024 | Pith | 428k | 2.34 ms | 4.37 ms | 0 | 34 MB |
| | | Go | 356k | 3.45 ms | 20.6 ms | 0 | 100 MB |
| | | Rust | 952k | 0.98 ms | 2.47 ms | 0 | 68 MB |
| Bearer token | 64 | Pith | 160k | 389 us | 0.77 ms | 0 | 18 MB |
| | | Go | 96k | 581 us | 3.24 ms | 0 | 29 MB |
| | | Rust | 235k | 264 us | 0.68 ms | 0 | 12 MB |
| Bearer token | 256 | Pith | 164k | 1.54 ms | 2.81 ms | 0 | 20 MB |
| | | Go | 160k | 1.48 ms | 6.26 ms | 0 | 44 MB |
| | | Rust | 249k | 1.00 ms | 1.84 ms | 0 | 21 MB |
| Bearer token | 1024 | Pith | 156k | 6.22 ms | 12.6 ms | 0 | 41 MB |
| | | Go | 151k | 6.44 ms | 19.5 ms | 0 | 110 MB |
| | | Rust | 251k | 3.65 ms | 9.87 ms | 0 | 50 MB |
| Backend killed mid-run | 64 | Pith | 426k | 143 us | 0.34 ms | 0 | 12 MB |
| | | Go | 283k | 197 us | 0.79 ms | 0 | 27 MB |
| | | Rust | 518k | 116 us | 0.61 ms | 0 | 15 MB |
| Backend killed mid-run | 256 | Pith | 434k | 582 us | 1.15 ms | 0 | 18 MB |
| | | Go | 400k | 645 us | 3.69 ms | 0 | 44 MB |
| | | Rust | 603k | 450 us | 0.95 ms | 0 | 28 MB |
| Backend killed mid-run | 1024 | Pith | 411k | 2.55 ms | 4.48 ms | 0 | 38 MB |
| | | Go | 353k | 3.48 ms | 20.7 ms | 0 | 102 MB |
| | | Rust | 612k | 1.78 ms | 23.4 ms | 0 | 90 MB |

Against Go, Pith forwards plain requests 1.52x as fast at 64 connections,
1.11x at 256 and 1.20x at 1024, with a p99 2.6 to 4.7x lower and 55 to 66%
less memory. With a token to check, where most of the time goes to ES256
verification, Pith is 1.67x ahead of Go at 64 connections and ahead at 256 and
1024, with a p99 1.5 to 4.2x lower. Against Rust (`hyper` + `ring`), Rust
scales further in raw throughput (545k to 952k req/s plain and 235k to 251k
with ES256 auth, while Pith plateaus around 440-456k plain), whereas Pith uses
26 to 50% less memory on plain forwarding, has 1.9x lower p99 at 64
connections, and keeps failover p99 at 4.48 ms vs Rust's 23.4 ms at 1024
connections. None of the three lost a request when a backend died.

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
- **WebSockets go to one upstream and are not retried.** `tunnel.pith` sends the
  upgrade to an upstream and copies bytes both ways once the connection is taken
  over. A failure there is the client's to retry, and a TLS upstream gets a
  `501` for an upgrade.
- **An endless response holds a shutdown until its next piece.** A stream checks
  for a drain between pieces, so one whose upstream has gone quiet lasts until
  the grace period ends and is counted as unfinished work.
- **A gRPC backend's response headers and custom trailers stop at the gateway.**
  Only the status crosses back, and gRPC upstreams have no breaker or health
  check.
- **`/metrics` is on the public port.** Put it behind something.
