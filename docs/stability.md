# Stability

Pith is pre-1.0 (`0.2.x`). This page explains what is settled, what still moves
between releases, and what is experimental.

## Versioning and pre-1.0 policy

During `0.2.x`, Pith makes no backward-compatibility guarantee across releases.
Language syntax, type-checking rules, standard library APIs, and CLI flags can
still change when a bug fix, safety rule, or simplification calls for it.

Every notable breaking change and its migration path are listed under
`Breaking changes and migration` in [CHANGELOG.md](../CHANGELOG.md). Diagnostic
error codes in [docs/errors.md](errors.md) (`E2xx` and `E3xx`) are never
reused: a retired code stays retired.

Three stability tiers apply during `0.2.x`:

| Tier | Meaning during `0.2.x` |
|---|---|
| Core | Settled design and semantics, tested in CI. Changes are rare and come with migration notes in `CHANGELOG.md`. |
| Evolving | Supported for real use and covered by tests, though APIs, flags, or details may still change between `0.2.x` releases. |
| Experimental | Opt-in or early work. Flags, behavior, and formats can change or disappear without a migration window. |

## Language core and memory safety

| Area | Tier | Notes |
|---|---|---|
| Core syntax, static types, structs, enums, `match`, generics, interfaces | Core | Daily syntax and type rules are settled. See [docs/limitations.md](limitations.md) for current gaps. |
| Error handling (`T?`, `T!`, `fail`, `!`, `catch`), `defer`, `errdefer` | Core | No exceptions or null; runtime handler isolation for HTTP, WebSocket, and gRPC is documented in [docs/failure_isolation.md](failure_isolation.md). |
| Checked integer arithmetic and `wrapping_*` methods | Core | Arithmetic, conversions, `abs`, `Float.to_int`, and out-of-range shifts trap on overflow ([docs/numbers.md](numbers.md)). |
| Automatic reference counting (ARC), `weak` fields and captures, `Drop` | Core | Compiler-managed retains and releases verified in CI by the count checker ([docs/ownership.md](ownership.md)). |
| Compile-time memory and sharing safety rules (`E248`, `E251`, `E271`, `E276`, `E309`, `E318`, `E320`) | Core | The memory-safety guarantee itself is Core ([SECURITY.md](../SECURITY.md)). Individual checks still tighten to close newly found data-race holes or relax to accept sound patterns ([docs/concurrency.md](concurrency.md)). |
| Interface values (dynamic dispatch) | Evolving | No downcasts or structural equality; generic interfaces and associated types are excluded ([docs/interface_values.md](interface_values.md)). |
| Fixed-size arrays (`Array[T, N]`) | Evolving | Numeric and `Bool` elements only, with container restrictions listed in [docs/arrays.md](arrays.md). |
| C FFI (`extern`, `unsafe`, `Pointer`) | Evolving | Covers C functions, structs, callbacks, variadics, and `blocking` calls; unions, packed structs, and calling C function pointers are not yet supported ([docs/c.md](c.md)). |
| Cycle collector (`PITH_CYCLE_GC=1`, `std.concurrent.gc_collect()`) | Experimental | Off by default; skips cycles reachable from any type with `Drop`. Break cycles with `weak` instead. |

## Compiler, CLI, and machine-readable contracts

| Surface | Tier | Notes |
|---|---|---|
| Core commands (`build`, `run`, `test`, `check`, `fmt`, `lint`, `doc`, `new`, `version`) | Core | Command names and default exit behavior are settled. |
| Diagnostic codes (`E2xx`, `E3xx`) | Core | Stable identifiers; retired codes are never reused ([docs/errors.md](errors.md)). |
| Package lockfile workflow (`pith.toml`, `pith.lock`, `PITH_FROZEN`, `PITH_OFFLINE`) | Core | Offline-reproducible directory-hash verification with no central registry ([docs/packages.md](docs/packages.md)). |
| `pith package` subcommands | Evolving | Subcommand flags and manifest fields may gain options or adjust defaults before 1.0. |
| JSON output (`check --json`, `lint --json`, `doc --json`, `test --json`) | Evolving | Structured for editors and CI scripts. Additive fields may appear in any `0.2.x` release; field renames or removals are called out in `CHANGELOG.md`. |
| Language server (`pith lsp`) | Evolving | Uses the compiler directly over stdio with an LRU import-closure cache (`PITH_LSP_CACHE_ENTRIES`). Rename and completion limits are listed in [docs/lsp.md](lsp.md). |
| Text IR contract ([docs/ir-contract.md](ir-contract.md), `PITH_DUMP_IR`, `pith build-ir`) | Evolving | Authoritative contract between the self-hosted front end and both backends for a given compiler version; IR is not stable across compiler releases. |

## Runtime and backend flags

| Flag | Tier | Default | Purpose |
|---|---|---|---|
| `PITH_BACKEND=cranelift` | Core | Default | Default native backend; fast builds with no external LLVM dependency. |
| `PITH_BACKEND=llvm` / `--release` | Evolving | Off (opt-in via `--release` or env) | Optional LLVM backend (requires LLVM 19+). Behavioral differences from Cranelift are bugs ([docs/performance.md](performance.md)). |
| `PITH_OBJECT_CACHE` / `PITH_OBJECT_CACHE_MB` | Evolving | On (`512` MB) for LLVM release builds | Caches compiled LLVM object parts per user; set `PITH_OBJECT_CACHE=off` or an absolute directory path. The cache directory layout is internal and safe to delete. |
| `PITH_GREEN` | Core | `1` on Linux, macOS, and BSDs | Enables green-thread scheduling; `PITH_GREEN=0` runs one OS thread per task. Tuning variables (`PITH_GREEN_WORKERS`, `PITH_GREEN_STACK_KB`, `PITH_GREEN_PREEMPT`) are Evolving. |
| `PITH_QUARANTINE` | Evolving | `0` | Debugging flag that poisons freed blocks and prevents reuse to detect use-after-free bugs. Must be set at both build time and run time ([SECURITY.md](../SECURITY.md)). |
| `PITH_CYCLE_GC` | Experimental | `0` | Turns on the cycle collector for unmarked strong reference cycles. |
| `PITH_CPU=native` | Evolving | Baseline CPU | Enables build-host CPU instructions instead of portable architecture baselines. |
| `PITH_BACKTRACE`, `PITH_HASH_SEED`, `PITH_CHECK_COUNTS` | Core | `1`, random, `0` | Runtime stack trace format, deterministic map/set iteration seed for debugging, and static reference-count verification. |
| `PITH_PROF`, `PITH_ALLOC_SITES`, `PITH_PERF_STATS`, `PITH_KEEP_SYMBOLS` | Evolving | Off | Sampling profiler, allocation site sampler, RC counters, and symbol retention ([docs/performance.md](performance.md)). |

## Standard library module groups

| Module group | Tier | Modules |
|---|---|---|
| Core data, text, I/O, and OS | Core | `std.io`, `std.fs`, `std.bytes`, `std.strings`, `std.text` (`std.text.*`), `std.fmt`, `std.collections`, `std.iter`, `std.algo`, `std.math`, `std.bits`, `std.binary`, `std.encoding`, `std.checksum`, `std.hash`, `std.os` (`path`, `process`, `certs`), `std.env`, `std.args`, `std.cli`, `std.glob`, `std.time`, `std.datetime`, `std.rand`, `std.uuid`, `std.signal`, `std.shutdown`, `std.testing`, `std.debug`, `std.concurrent`, `std.resilience` |
| Structured formats, regex, and standard archives | Core | `std.json`, `std.csv`, `std.toml`, `std.yaml`, `std.config`, `std.regex`, `std.html`, `std.template`, `std.compress.gzip`, `std.compress.zlib`, `std.compress.deflate`, `std.compress.inflate`, `std.archive.tar`, `std.archive.zip` |
| Networking, TLS, HTTP, and web | Core | `std.net.tcp`, `std.net.dns`, `std.net.url`, `std.net.tls` (`tls13`, `tls12`), `std.net.http`, `std.net.http2`, `std.net.websocket`, `std.net.sse`, `std.web` (`auth`, `cors`, `csrf`, `session`) |
| Cryptography and tokens | Core | `std.crypto`, `std.crypto.aead`, `std.crypto.hmac`, `std.crypto.kdf`, `std.crypto.random`, `std.crypto.signature`, `std.crypto.subtle`, `std.crypto.ecdh`, `std.crypto.blake2b`, `std.crypto.argon2`, `std.crypto.password`, `std.crypto.x509`, `std.crypto.jwt`, `std.crypto.jwks` |
| Newer protocols, web helpers, and auth flows | Evolving | `std.net.udp`, `std.net.unix`, `std.net.socks5`, `std.net.grpc`, `std.web.pages`, `std.crypto.oauth2`, `std.crypto.secret` |
| Newer formats, codecs, and numeric types | Evolving | `std.xml`, `std.markdown` (`tables`, `terminal`), `std.protobuf`, `std.compress.zstd`, `std.bigint`, `std.decimal`, `std.data.table`, `std.intl` |
| Databases and telemetry | Evolving | `std.db`, `std.db.postgres`, `std.postgres`, `std.db.mysql`, `std.mysql`, `std.sql`, `std.redis`, `std.log`, `std.metrics`, `std.trace`, `std.prometheus`, `std.otlp`, `std.obs` |
| Terminal UI, FFI, SIMD, and language tooling | Evolving | `std.term` (`ansi`, `app`, `input`, `session`, `style`, `tty`, `ui`), `std.c`, `std.math.simd`, `std.diagnostic`, `std.lsp.protocol`, `std.lsp.transport`, `std.pith.lexer`, `std.pith.highlight` |

Modules under `std.runtime.*` are internal to the compiler and standard library.
The compiler refuses imports of `std.runtime.*` from user code (`E333`).

## Platform support

| Platform | Tier | Prebuilt tarballs | CI coverage | Notes |
|---|---|---|---|---|
| Linux x86_64 (glibc 2.35+) | Core | Yes (`pith-linux-x86_64.tar.gz`) | Full CI, Valgrind, sanitizers, BoGo TLS, h2spec HTTP/2, JSONTestSuite, release smoke tests | Built on Ubuntu 22.04 and smoke-tested on Ubuntu 24.04 with and without LLVM. Green threads default (`epoll`). |
| Linux arm64 / aarch64 (glibc 2.35+) | Core | Yes (`pith-linux-aarch64.tar.gz`) | CI (`ubuntu-24.04-arm`) and release smoke tests | Built on Ubuntu 22.04 ARM and smoke-tested on Ubuntu 24.04 ARM with and without LLVM. Green threads default (`epoll`). |
| macOS arm64 / aarch64 (macOS 12+) | Core | Yes (`pith-macos-aarch64.tar.gz`) | CI (`macos-15`, `macos-green`) and release smoke tests | Built and smoke-tested on `macos-15` with and without LLVM. Green threads default (`kqueue`). |
| macOS x86_64 (Intel, macOS 12+) | Evolving | Yes (`pith-macos-x86_64.tar.gz`) | Release workflow builds and smoke tests (`macos-15-intel`) | Not in the per-PR CI matrix. LLVM 19.1.7 is the last upstream LLVM release with prebuilt Intel macOS binaries. |
| FreeBSD, OpenBSD, NetBSD | Experimental | No (source build) | None | The runtime has `kqueue` and green-thread support, with no CI runs. |
| Windows | Unsupported | No | None | Not supported. |

## Related reading

- [CHANGELOG.md](../CHANGELOG.md): release history, breaking changes, and migration notes.
- [Limitations](limitations.md): current language, standard library, and tooling gaps.
- [SECURITY.md](../SECURITY.md): memory-safety guarantees, CI verification gates, and release provenance.
