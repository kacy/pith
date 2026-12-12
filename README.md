# Pith

[![ci](https://github.com/kacy/pith/actions/workflows/ci.yml/badge.svg)](https://github.com/kacy/pith/actions/workflows/ci.yml)
[![license: mit](https://img.shields.io/badge/license-mit-blue.svg)](LICENSE)

Pith is a small language for writing servers, with Python-shaped syntax,
native binaries, result types instead of exceptions, reference counting
instead of a garbage collector, and memory safety across tasks: the
compiler refuses a program that would let two tasks change one buffer.
The compiler is written in Pith, and so is the standard library,
including the TLS 1.2 and 1.3 protocol, the HTTP/2 client and server,
the Postgres and MySQL wire protocols, the regex engine and gzip. When
something goes wrong in the stack, you can read the code that did it.

```pith
import std.web as web
import std.net.http as http

fn greet(req: web.Request) -> http.HttpResponse:
    return http.text(200, "hello, " + req.param("name"))

fn main() -> Int!:
    mut app := web.new()
    app = app.get("/", fn(req: web.Request) => http.text(200, "welcome"))
    app = app.get("/hello/:name", greet)
    return app.listen("0.0.0.0", 8080)!
```

That is a complete HTTP server. Every route is already wrapped in a
trace span and RED metrics. An inbound `traceparent` joins the caller's
trace, `GET /metrics` serves Prometheus text, and one `obs.init()` call
ships spans and metrics to an OpenTelemetry collector. `listen_tls`
negotiates HTTP/2 or HTTP/1.1 over TLS 1.2 and 1.3, and one
`shutdown.on_signals()` call makes a SIGTERM drain in-flight requests
before the process exits. Rate limiting, circuit breaking, sessions,
CSRF and CORS are middleware you add one line at a time. There are no
dependencies, the program builds to one self-contained native binary (statically
linking the Pith runtime against system libc), and all of it is
standard library code you can read
([docs/web.md](docs/web.md), [docs/telemetry.md](docs/telemetry.md)).

## The language in one file

```pith
enum Shape:
    Circle(Float)
    Rect(Float, Float)

fn area(s: Shape) -> Float:
    match s:
        Shape.Circle(r) => 3.14159 * r * r
        Shape.Rect(w, h) => w * h

fn parse_radius(text: String) -> Float!:
    n := parse_int(text)!
    if n <= 0:
        fail "radius must be positive"
    return n.to_float()

fn main() -> Int!:
    shapes := [Shape.Circle(2.0), Shape.Rect(3.0, 4.0)]
    mut total := 0.0
    for s in shapes:
        total = total + area(s)
    print("total area: {total:.2}")

    r := parse_radius("3")!
    print("one more: {area(Shape.Circle(r)):.2}")

    fallback := parse_radius("") catch 1.0
    print("fallback radius: {fallback}")
    return 0
```

Enums carry payloads, and `match` takes them apart. Errors are values:
`T!` is a result, `fail` makes one, `!` passes it up, and `catch`
supplies a fallback. A function that cannot fail cannot pretend
otherwise. Interpolation takes format specs. There is no null and there
are no exceptions. An out-of-range index or a missing map key
propagates as an error inside a `T!` or `T!String` function and stops
the process elsewhere. Integer arithmetic traps on overflow at every
width, and so do integer conversions, `abs`, `Float.to_int` and shift
counts outside 0 to 63. The `wrapping_*` methods opt out
([docs/numbers.md](docs/numbers.md)).

## Why you might want it

**The whole stack is readable.** The standard library is 137 modules
and 61,500 lines of Pith (excluding comments, blank lines, and colocated
tests): the TLS implementation, HTTP/1.1 and HTTP/2,
WebSockets, gRPC, the database wire protocols, JSON, TOML, YAML, XML,
OAuth 2.0 / OIDC, compression, hashing and a linear-time regex engine. When the language
could not express something well, the project added a language feature
instead of wrapping a foreign library. The exceptions are in the Rust
runtime: the cryptographic primitives (AEAD ciphers, key exchange,
signatures) come from the `ring` crate, zstd links the reference
libzstd, and a few hot loops such as the SHA block functions have
native versions.

**It compiles itself, and CI checks it.** The lexer, parser, checker,
formatter, linter, language server and IR emitter are written in Pith.
The build reaches a fixed point: the compiler compiles a compiler that
compiles an identical compiler, and CI verifies this on every merge.

**Errors are data.** `T!E` carries a typed payload when callers need
to inspect a failure, and `defer` / `errdefer` run cleanup on every
exit or only on the failing one. See [docs/errors.md](docs/errors.md)
and [docs/defer.md](docs/defer.md).

**One bad request does not take down the server.** A runtime error
(such as an out-of-range index, a missing map key, a division by zero
or an integer overflow) inside an HTTP or gRPC handler, a streamed
response producer, a connection takeover (such as a WebSocket loop),
or a TLS handshake callback fails only that request or connection
(500 for HTTP, `INTERNAL` for gRPC), and the server keeps serving.
A stack overflow still ends the process, and so does a runtime error
in a task the handler spawned
([docs/failure_isolation.md](docs/failure_isolation.md)).

**Memory is managed at compile time.** The compiler emits retain and
release pairs under a borrowed-by-default discipline
([docs/ownership.md](docs/ownership.md)), so there are no GC pauses and
no runtime to tune. A struct graph breaks its own cycles with a `weak`
field. A checker in CI follows every retain and release the compiler
emits and fails the build when a function's counts do not balance on
every path. Over the test corpus it proves over 99.9% of functions
balanced and leaves the rest undecided
([docs/ir-contract.md](docs/ir-contract.md)). Valgrind, leak-growth
checks, Loom concurrency model checking, TLS interop suites, and fuzz
checks run on every merge; ASan, TSan, BoringSSL BoGo TLS conformance
tests, and a two-hour `pithgen` hunt run nightly
([docs/testing.md](docs/testing.md)).

**Concurrency is structured, and green by default.** Pith has `spawn`
and `await` with `Task[T]`, channels, `select`, mutexes, wait groups,
contexts and timers, on an M:N green runtime with a per-worker `epoll`
(Linux) or `kqueue` (macOS and BSDs) reactor
([docs/concurrency.md](docs/concurrency.md)). One environment variable
switches to the OS-thread backend.

**Shared state needs its lock, and the compiler checks.** A `guard`
block ties a mutex to the data it protects, and touching that data
outside a `locked` block on that mutex is a compile error. In a program
that spawns, a mutable global that is neither guarded nor `threadlocal`
is also a compile error, and so is a spawn or channel send that would
leave a collection reachable from two tasks. `pith lint` reports a call
that parks while holding a mutex, two mutexes taken in opposite orders,
and a call that retakes a mutex its caller holds
([docs/concurrency.md](docs/concurrency.md)).

**The tooling speaks JSON.** `check`, `lint` and `doc` all take
`--json`, every diagnostic has a stable code, `fmt` has one canonical
style, and `pith lsp` speaks the Language Server Protocol to Neovim or
VS Code ([docs/editors.md](docs/editors.md)).

**Builds are fast.** On the benchmark machine below, hello world
compiles in about 25 ms (with `ld.lld`), the HTTP benchmark server in
about 1.15 seconds, and the self-hosted IR driver in about 3.2 seconds.

## The numbers

These numbers were measured on 2026-12-12 on a Ryzen 9 9950X, with every
language pinned to the same eight cores. The Go 1.27 and Rust 1.100 ports do
the same work and print the same checksums. The full tables, one row per
benchmark, are in [bench/README.md](bench/README.md). The history and the
profiling behind them are in [docs/performance.md](docs/performance.md).

| Workload | Pith | Go | Rust |
|---|---:|---:|---:|
| JSON decode, 20M small objects | **558 ms** | 3605 ms | 1119 ms |
| JSON encode, writer / DOM | 118 / 121 ms | 141 / 178 ms | **58 / 60 ms** |
| Substring search | **39 ms** | 220 ms | 147 ms |
| Regex matching, logs / search | 97 / 53 ms | 201 / 217 ms | **27 / 15 ms** |
| Gzip codec, encode / decode | 28 / 24 ms | **27** / 35 ms | 41 / **13 ms** |
| Channel fan-out, 1M messages | **39 ms** | 49 ms | 482 ms |
| Map updates, 100M int / 50M string / 50M bytes | **291 / 355 / 388 ms** | 677 / 518 / 1253 ms | 708 / 466 / 483 ms |
| Event ledger, 200k events (JSON, collections, crypto) | 60 ms | 98 ms | **51 ms** |
| Sort 100k ints, 30 rounds | 101 ms | 505 ms | **61 ms** |
| Sort 100k strings, 30 rounds | **197 ms** | 649 ms | 319 ms |
| TLS 1.3 loopback, 200 full handshakes / 256 MiB | 51 / 61 ms | 82 / 71 ms | **38 / 57 ms** |
| HTTP head parsing, 1M requests | 260 ms | 494 ms | **121 ms** |
| CSV encode | 219 ms | 297 ms | **130 ms** |
| Error handling through closures | 189 ms | 184 ms | **166 ms** |
| SHA-256, 256 MB (hash only) | 110 ms | 95 ms | **93 ms** |
| HTTP server at 256 connections, req/s | 2.05M | 2.27M (minimal), 998k (net/http) | 1.74M (hyper) |
| API gateway, plain forwarding at 64 / 1024 connections, req/s | **664k** / 625k | 286k / 347k (net/http) | 565k / **902k** (hyper) |
| RESP2 sharded LRU KV cache, `1:128` / `16:128` ops/s | **2.13M** / 23.16M | 1.98M / **28.46M** | 1.52M / 20.62M (`tokio`) |

- Across the 61 scored rows of `bench/compare.sh`, Pith beats or ties Go on 41
  rows (geometric mean `0.642x`, 1.56x faster than Go) and beats or ties Rust
  on 26 rows (geometric mean `0.936x`, 1.07x faster than Rust). It is faster
  than Go on every JSON decoding and walking shape (`list_walk` included), both
  JSON encoding modes, text search (`5.69x` faster), regex matching
  (`2.07-4.08x` faster than Go's RE2), gzip decoding (`1.43x` faster), HTTP
  head parsing (`1.90x` faster), both TLS 1.3 handshakes (`1.60x` faster) and
  bulk transfer, the event ledger and catalog workloads, `std_pipeline`, CSV
  encoding, path cleaning (`2.07x` faster), string building, hot-set map
  updates with every key type, generic int and string sorting, channels,
  `task_churn` and `task_pingpong`, spawning inside tasks (`3.37x` faster),
  filtered logging, file reads (`1.33x` faster), circuit breaker checks,
  counter, labeled and histogram metrics, gRPC at concurrency 1 (16 B; tied at
  1 KiB), and parallel compute. It beats Rust on five of six direct JSON
  decoding shapes (up to `2.85x` faster on `wide`), generic string sorting,
  text search (`3.79x` faster), `string_buffer/snapshot`,
  `map_churn/string_struct` (tied), pure-Pith gzip compression (`0.69x`
  pure-Rust `miniz_oxide`), pure-Pith zstd JSON decoding (`1329` vs `1227 MB/s`
  in `ruzstd`), all three hot-set map update key types (fastest of all five
  languages on both `string` and `bytes` keys, ahead of C and C++), channels,
  all three task scheduling benchmarks (`task_churn`, `task_pingpong`,
  `green_fanout`), spawning, file reads, circuit breaker checks, all three
  metrics contention modes, gRPC calls, and all five profiles of the RESP2 KV
  cache (`1.03-1.39x`). Its HTTP server handles more requests per second than
  `hyper` and `rustmin` up to 256 connections, with the lowest p99 latency of
  all six servers at every connection count (`53`, `105`, `194`, and `860 us`
  at 32-1024 connections).
- `examples/gateway`, a reverse proxy with auth, retries and a circuit
  breaker, forwards 1.69 to 2.32x as many plain requests per second as the
  same gateway in Go's `net/http` (and 1.31 to 1.93x with ES256 auth), with
  p99 latency 5.0 to 8.2x lower on plain forwarding and 62 to 65% less
  memory. Against Rust's `hyper`, Pith forwards 1.17x faster at 64 connections
  (664k vs 565k req/s) with 2.0x lower p99, reaches 670k/625k req/s at
  256/1024 connections (vs 755k/902k), uses 14 to 37% less memory on plain
  forwarding at every connection count (and 24 to 52% less on failover),
  keeps 1024-connection plain p99 3.9x lower (`2.57 ms` vs `9.96 ms`) and
  ES256 auth p99 lower (`9.04 ms` vs `9.84 ms`), matches Rust on failover at
  64 connections (`529k` vs `532k req/s`), and keeps failover p99 below Rust
  at every connection count (`3.37 ms` vs `23.2 ms` at 1024 connections).
- Go is ahead on protobuf wire codecs (1.19x encode, 3.46x decode), recursive
  enum ASTs (2.30x), large heap-valued map churn (1.26-1.35x), gzip encode
  (1.04x), closures (`1.02x` on `closure_error`, `1.87x` on `closure_calls`),
  reference cycles, main-thread task fan-out (`green_fanout` 1.56x), concurrent
  gRPC calls (by 8-14% at concurrency 8),
  and raw HTTP throughput against a minimal server.
- Rust is ahead on most single-threaded compute (1.06x to 4.21x across
  general, codec, and regex workloads, with `map_churn/string_struct` at
  1.06x) and on high-concurrency API gateway throughput at 256-1024
  connections.

These numbers come from one machine, with clients and servers on the same
box over loopback. One change behind the gateway's numbers makes a mutex wait
longer when CPU-bound tasks share its worker.
[examples/gateway/README.md](examples/gateway/README.md)
has the details.

## What it does not do

The current list is in [docs/limitations.md](docs/limitations.md),
which is kept current with the compiler and gives issue numbers for the
open defects. These are the ones to know before you start:

- A strong reference cycle with no `weak` edge leaks. An opt-in
  trial-deletion collector exists behind `PITH_CYCLE_GC`, off by default.
- TLS 1.2 is a fallback: ECDHE with AEAD suites only, and no session
  resumption. Client certificates work on both versions. TLS 1.3 is the
  full implementation, and `require_tls13()` refuses the fallback.
- There is no central package registry by design. Dependencies resolve through
  `pith.toml` from local paths, Git repositories (with Go-style Minimal Version
  Selection over SemVer tags, or pinned to a tag, branch, commit SHA, or
  monorepo subdir), or HTTPS tarballs, verified by normalized SHA-256 directory
  hashes in `pith.lock` ([docs/packages.md](docs/packages.md)).
- There is no interactive debugger or DWARF debug info yet. Runtime errors,
  stack overflows, and isolated server handler failures print native stack
  traces with function names and `file:line` locations (disable with
  `PITH_BACKTRACE=0`, show full frames across isolation boundaries with
  `PITH_BACKTRACE=full`, or call `std.debug.backtrace()` /
  `std.debug.last_error_backtrace()` directly).
- `.value()` on a `none` propagates as an error inside a `T!` or `T!String`
  function and stops the program elsewhere. Use `if let`, `match` or
  `unwrap_or` when the optional can be empty.
- Gzip compresses with fixed Huffman codes only, and the regex engine
  leaves out backreferences, lazy quantifiers and lookaround on purpose.
  Compiling a pattern that uses one fails with an error that names the
  feature.

## Install

```
curl -fsSL https://pithlang.com/install.sh | sh
```

The script installs the toolchain in `~/.pith` and prints the line to add
to your `PATH`. Set `PITH_HOME` to install somewhere else, or
`PITH_VERSION` to pin a release such as `v0.2.17`. Prebuilt toolchains
cover Linux and macOS on x86_64 and arm64. Pith links each program with
the system C compiler, so you also need `cc`: the Xcode command line tools
on macOS, or GCC or Clang on Linux.

```
printf 'fn main():\n    print("hello")\n' > hello.pith
pith run hello.pith
```

## Build from source

You need [Rust and Cargo](https://rustup.rs/) for the native backend.

```
cargo build --release
make self-host
./target/release/pith run examples/hello.pith
./target/release/pith new myapp
```

`pith new` scaffolds a library package with a `pith.toml`, a `Makefile`,
a test, and an `AGENTS.md` written as a self-contained language, stdlib,
and workflow guide for coding agents. `make self-host` builds the self-hosted
compiler (`check`, `fmt`, `lint`, `doc`, `lsp`, `new`, `package`):

```
./self-host/pith_main check examples/hello.pith
```

The first build compiles the IR driver from a tracked seed at
`self-host/bootstrap/ir_driver.ir`. The seed breaks the circular
dependency of a compiler written in its own language. After that,
everything rebuilds from source.

## The standard library

The standard library has 137 modules, all written in Pith. The table
lists the areas, each with the doc that covers it in the most depth:

| Area | Modules | Read |
|---|---|---|
| Networking | tcp, unix, dns, url, http, http2, websocket, tls, sse, grpc, socks5 | [TLS](docs/tls.md), [gRPC](docs/grpc.md), [web](docs/web.md) |
| Databases | sql, postgres, mysql, redis, and `db` on top | [db](docs/db.md) |
| Web apps | web: routing, middleware, sessions, CSRF, CORS, Markdown pages | [HTTP apps](docs/http_apps.md) |
| Data | json, toml, yaml, xml, csv, protobuf, config, table | [YAML](docs/yaml.md), [XML](docs/xml.md) |
| Exact numbers | bigint, decimal | [numbers](docs/numbers.md) |
| Bytes and crypto | bytes, hash, checksum, encoding, crypto (password, jwt, jwks, oauth2), bits, binary | [auth](docs/auth.md), [OAuth2](docs/oauth2.md) |
| Compression | gzip, zlib, zstd, tar, zip | |
| Text | regex, scanner, fmt, html, template, markdown, text, strings | [Unicode](docs/unicode.md), [HTML](docs/html.md), [Markdown](docs/markdown.md) |
| i18n | Locales, message catalogs, CLDR plural rules | [i18n](docs/i18n.md) |
| System & collections | fs, io, os, glob, signal, shutdown, collections, algo | [I/O](docs/io_foundation.md), [signals](docs/signals.md) |
| App plumbing | log, metrics, debug, cli, args, env, testing, time, datetime, rand, uuid, math | [logging](docs/logging.md) |
| Resilience | Retry, rate limiting, circuit breaking | [resilience](docs/resilience.md) |
| Observability | trace, prometheus, otlp, obs | [telemetry](docs/telemetry.md) |
| Terminals | term: raw mode, input, styling, widgets, an Elm-style runtime | [TUI](docs/tui.md) |
| Concurrency | concurrent: contexts, groups, timers; iter for lazy pipelines | [concurrency](docs/concurrency.md) |

The stdlib reference site is generated from the source comments, so it
documents the same source the compiler reads.

## Proof it is usable

Real programs in `tools/` run against golden output or integration
suites in CI: `purl` (a `curl`-compatible HTTP/1.1 and HTTP/2 client), a
static site generator, a web log analyzer, a JSON API client talking
to a Pith HTTP server, a worker pool over spawn and channels, the
protobuf code generator, and the documentation site generator that
builds the stdlib reference. They show what non-trivial Pith looks like.

## CLI

| Command | What it does |
|---|---|
| `pith run <file>` | Compile and run |
| `pith build <file>` | Compile to a native binary |
| `pith test <file>` | Run `test` blocks; `--filter <substr>`, `--tag <name>` and `--exclude-tag <name>` select, `--json` reports records |
| `pith check <file>` | Type check; `--json` for machine output |
| `pith fmt <file>` | Format; `--check` to verify |
| `pith lint <file>` | Conventions; `--json` available |
| `pith doc <file>` | API docs; `--check` requires every pub item documented, or that a `.md` file's Pith code type checks |
| `pith doc <topic>` | Show a guide from `docs/` in the terminal, such as `pith doc markdown` |
| `pith lsp` | Language server over stdio |
| `pith new <dir>` | Scaffold a package |
| `pith package <cmd>` | add, remove, lock, update, fetch, vendor, install, deps, inspect, context, check, build, run, test, lint, doc |

Packages resolve through `pith.toml` (local paths, Git repositories, or HTTPS tarballs; see [docs/packages.md](docs/packages.md)):

```toml
[dependencies]
greeter = { path = "../greeter" }
utils = { git = "https://github.com/org/utils.git", version = "^1.2.0" }
```

```pith
from greeter import greet
```

## Building and testing

```
make build            # native backend
make self-host        # the compiler, compiled by itself
make test             # the full suite
make run-examples     # 132 deterministic example programs against snapshots
make status-audit     # current corpus and size numbers
```

## Project layout

```
self-host/     the compiler, in pith: lexer, parser, checker,
               formatter, linter, docgen, language server, ir emitter
cranelift/     the native backend, in rust: ir consumer, codegen,
               runtime (arc, collections, net)
std/           the standard library
examples/      135 runnable programs (plus examples/gateway), 132 with expected output
tests/         regression, invalid-program, leak, and golden fixtures
tools/         real programs in pith: purl (http client), codegen, generators,
               fuzzers, a log analyzer, a worker pool
docs/          architecture, ownership, errors, grammar, limitations
```

`make status-audit` prints line counts, with comments and blank lines
excluded. To change the compiler, start with
[docs/architecture.md](docs/architecture.md). Read
[docs/packages.md](docs/packages.md) for decentralized package management,
[docs/contributing.md](docs/contributing.md) for the development loop,
and [docs/testing.md](docs/testing.md) for how tests are written and
run.

## Syntax highlighting on GitHub

`.pith` files map to Python highlighting through `.gitattributes` as a
stopgap. The TextMate grammar and the Linguist submission checklist
are in `tooling/highlighting/`.

## License

MIT
