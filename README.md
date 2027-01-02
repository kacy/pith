# Pith

[![ci](https://github.com/kacy/pith/actions/workflows/ci.yml/badge.svg)](https://github.com/kacy/pith/actions/workflows/ci.yml)
[![license: mit](https://img.shields.io/badge/license-mit-blue.svg)](LICENSE)

Pith is a small, statically typed language for writing servers. It has
Python-shaped syntax, compiles to native binaries, uses result types instead
of exceptions, and manages memory with reference counting instead of a
garbage collector. The compiler and the standard library are written in
Pith.

Pith is young. The first commit was in March 2026, the current release is
v0.2.21, and the language still changes in breaking ways between releases
([CHANGELOG.md](CHANGELOG.md), [docs/stability.md](docs/stability.md)).
It runs on Linux and macOS. If you try it and something breaks, please open
an issue.

## A small server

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

This builds to one native binary with no dependencies outside the system C
library. Routing, middleware, TLS, HTTP/2, tracing and metrics are in the
standard library. See [docs/web.md](docs/web.md) for the rest of the web
stack and [docs/telemetry.md](docs/telemetry.md) for tracing and metrics.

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

Enums carry payloads, and `match` takes them apart. `T!` is a result type:
`fail` returns an error, `!` passes one up to the caller, and `catch`
supplies a fallback. There is no null and there are no exceptions. An
out-of-range index, a missing map key via `m[k]`, or a direct unwrap of an
empty optional or failed result always traps; use `.get(i)` across `List`,
`Map`, `String`, `Bytes`, and `Array` when a miss is expected. Integer
arithmetic traps on overflow at every width, and so do integer conversions,
`abs`, `Float.to_int` and shift counts outside 0 to 63. The `wrapping_*`
methods opt out ([docs/numbers.md](docs/numbers.md)).

To learn the language from the start, read [the Pith book](docs/book/README.md).
It is short, and it builds one program from the first line to a running server.

## What is in it

- The compiler is written in Pith: lexer, parser, type checker, formatter,
  linter, language server and IR emitter. A Rust backend built on Cranelift
  turns the IR into machine code. An optional LLVM backend, written in both
  Rust and Pith, takes longer to compile and produces faster code. CI checks
  that the compiler builds an identical copy of itself
  ([docs/architecture.md](docs/architecture.md)).
- The standard library has 143 modules, all in Pith, including TLS 1.2 and
  1.3, HTTP/1.1 and HTTP/2, gRPC, the Postgres and MySQL wire protocols,
  JSON, YAML, a regex engine and gzip. The cryptographic primitives come
  from the Rust `ring` crate, and zstd links libzstd.
- Memory is managed with reference counts that the compiler inserts. A
  `weak` field breaks a cycle. A checker in CI follows every retain and
  release and fails the build when a function's counts do not balance
  ([docs/ownership.md](docs/ownership.md),
  [docs/ir-contract.md](docs/ir-contract.md)).
- Concurrency uses `spawn`, `await`, channels and `select` on green
  threads. The compiler rejects a spawn or channel send that would leave a
  collection reachable from two tasks, and a `guard` block ties a mutex to
  the data it protects ([docs/concurrency.md](docs/concurrency.md)).
- A runtime error inside an HTTP or gRPC handler (including spawned child
  tasks, runtime allocation failures, and stack overflows in Pith code) fails
  only that request with a 500 or `INTERNAL`, and the server keeps running
  ([docs/failure_isolation.md](docs/failure_isolation.md)).
- An `extern` block declares the functions of a C library, and calling them
  takes the word `unsafe` ([docs/c.md](docs/c.md)).
- `pith check`, `lint` and `doc` can print JSON, every diagnostic has a
  stable code, and `pith lsp` works with Neovim and VS Code
  ([docs/editors.md](docs/editors.md)).

## Performance

Pith is ahead of Go and Rust on most of the project's benchmark suite, and
behind on some of it. These are median wall times from 2027-01-01 (`0734d0b5`)
on a Ryzen 9 9950X, pinned to eight cores (16 hardware threads). "Pith" is the
default build, and "Pith with LLVM" is `pith build --release`, which needs LLVM
installed ([docs/performance.md](docs/performance.md#release-builds)):

| Workload | Pith | Pith with LLVM | Go | Rust |
|---|---:|---:|---:|---:|
| JSON decode, 20M small objects | 456 ms | 369 ms | 3852 ms | 1126 ms |
| JSON encode, streaming writer | 43.7 ms | 23.7 ms | 144 ms | 57.5 ms |
| Regex matching, log lines | 33.7 ms | 26.0 ms | 201 ms | 25.9 ms |
| Sort 100k ints, 30 rounds | 86.8 ms | 62.6 ms | 512 ms | 62.5 ms |
| Levenshtein distance, 6,320 pairs | 1240 ms | 1136 ms | 1281 ms | 1125 ms |
| Search index (BM25), single thread | 346 ms | 302 ms | 361 ms | 305 ms |
| SHA-512, 256 MB (hash only) | 170 ms | 170 ms | 190 ms | 219 ms |
| Spawn and await 2M tasks from main | 168 ms | 165 ms | 244 ms | 395 ms |
| HTTP server, 256 connections | 1.99M req/s | 2.12M req/s | 982k req/s (net/http) | 1.73M req/s (hyper) |
| gRPC unary calls, 16 B, 8 at once | 122.7k/s | 126.6k/s | 116.9k/s (grpc-go) | 94.1k/s (tonic) |

Across the full cross-language suite (`bench/compare.sh`), Pith with LLVM is
faster than Go on 60 of 63 rows (2.92x faster on average, geometric mean),
faster than Rust on 48 of 64 (1.96x faster), faster than C on 15 of 20 (1.85x
faster), faster than C++ on 12 of 17 (2.14x faster), and 1.06x slower than
Blood 0.0.25 across 16 rows (1.05x slower using fixed-size arrays in `nbody`).
Combining compute, servers, CLI tools and pure zstd, Pith with LLVM is faster
than Go on 80 of 95 rows (2.13x faster), Rust on 88 of 113 (1.75x faster),
Blood on 24 of 50 (1.27x faster), C/GNU tools on 46 of 60 (2.80x faster) and
C++ on 12 of 17 (2.14x faster).

Pith is slower than Go on recursive enum trees, reference cycles, pure zstd,
one-request-per-connection catalog latency and 128-connection pipelined KV
batches, and behind Blood on `binary_trees` and `map_churn/int_struct`. All
numbers come from one machine with clients and servers on loopback. The Go and
Rust versions were written for this project, so they may not be the fastest
possible versions; faster ports are welcome. The full tables, with C, C++ and
Blood, and the commands to rerun them are in [bench/README.md](bench/README.md),
and [docs/performance.md](docs/performance.md) covers how they are measured.

On the same machine, on 2027-01-01, hello world compiled in 0.04 seconds, the
HTTP benchmark server in 0.46 seconds, and the compiler itself in 4.55 seconds
with Cranelift (0.07, 0.91 and 6.04 seconds cold with LLVM, or 2.98 seconds
warm with the default object cache).

## What it does not do yet

The full list, with issue numbers, is in
[docs/limitations.md](docs/limitations.md). The main ones:

- A strong reference cycle with no `weak` edge leaks. An opt-in cycle
  collector exists behind `PITH_CYCLE_GC` and is off by default.
- DWARF debug info (`-g`) is emitted by the LLVM backend (`--release -g`)
  only; Cranelift `-g` keeps symbols without DWARF sections. Runtime errors
  print a stack trace with function names and `file:line` locations.
- TLS 1.2 supports ECDHE with AEAD suites only, with no session
  resumption. TLS 1.3 is the full implementation.
- Gzip compresses with fixed Huffman codes only. The regex engine does not
  support backreferences, lazy quantifiers or lookaround.
- There is no central package registry. Dependencies come from local
  paths, Git repositories or HTTPS tarballs
  ([docs/packages.md](docs/packages.md)).

## Install

```
curl -fsSL https://pithlang.org/install.sh | sh
```

The script installs the toolchain in `~/.pith` and prints the line to add
to your `PATH`. Set `PITH_HOME` to install somewhere else,
`PITH_VERSION` to pin a release such as `v0.2.21`, or
`PITH_VERIFY_ATTESTATION=1` to verify GitHub Artifact Attestations with `gh`
([SECURITY.md](SECURITY.md#release-artifacts-and-provenance)). Prebuilt
toolchains cover Linux and macOS on x86_64 and arm64. Pith links each program
with the system C compiler, so you also need `cc`: the Xcode command line
tools on macOS, or GCC or Clang on Linux.

```
printf 'fn main():\n    print("hello")\n' > hello.pith
pith run hello.pith
```

To build from source you need [Rust and Cargo](https://rustup.rs/):

```
cargo build --release
./target/release/pith run examples/hello.pith
```

The first run compiles the compiler from a checked-in IR file,
`compiler/bootstrap/ir_driver.ir`, because the compiler is written in
Pith. After that, everything rebuilds from source.

## Commands

| Command | What it does |
|---|---|
| `pith run <file>` | Compile and run |
| `pith build <file>` | Compile to a native binary; `--release` for a faster one, with LLVM |
| `pith test <file>` | Run `test` blocks |
| `pith check <file>` | Type check |
| `pith fmt <file>` | Format; `--check` to verify |
| `pith lint <file>` | Lint |
| `pith doc <file>` | API docs, or a guide from `docs/` such as `pith doc markdown` |
| `pith lsp` | Language server over stdio |
| `pith new <dir>` | Create a package |
| `pith package <cmd>` | Add, lock, fetch, build and test dependencies |

## For coding agents

[skills/pith/SKILL.md](skills/pith/SKILL.md) is a lightweight agent skill covering
Pith syntax, pitfalls, everyday `std` signatures, and the `--json` / `doc --check`
CLI workflow. Point a coding agent at it or copy it into your skills directory so
it does not have to re-learn the language on every task.

## History

For more than twelve years of writing Go, I kept a running list of what I'd
want in a language of my own. Eventually I started building it. Pith is a
side project to find out whether a complete language can be built from
first principles. It's *mostly* complete, and it's been the most fun I've had
programming in a long time.

I started Pith in March 2026. Along the way I tried a few backends,
including C and Zig, before settling on Cranelift for everyday builds. Most of
the work since then has gone into the standard library and the memory safety
checks. The dated performance notes are in
[docs/history/performance-log.md](docs/history/performance-log.md).

## Contributing

Bug reports and small pull requests are welcome. Start with
[docs/contributing.md](docs/contributing.md) for the development loop,
[docs/architecture.md](docs/architecture.md) for how the compiler fits
together, and [docs/internals/testing.md](docs/internals/testing.md) for the test suites.
`make test` runs the full suite.

## License

MIT
