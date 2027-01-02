# Changelog

All notable changes to Pith are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).
Pith is pre-1.0 (`0.2.x`), so releases can include breaking changes; see
[docs/stability.md](docs/stability.md) for the versioning policy and stability
tiers.

## [Unreleased]

### Added

- Structural equality (`==` and `!=`) for `List`, `Map`, and `Set` whenever
  their element or value types support structural equality, plus opt-in
  `@derive(Eq, Hash, Debug)` on structs and enums, `std.hash.Hasher` and
  `.hash()` using per-process randomized seeds and length-prefixing, depth-capped
  `debug(x)` / `x.debug()` with automatic `SecretBytes` redaction and
  `@debug(redact)` field redaction, and deeply immutable `@derive(Eq, Hash)`
  struct and payload-carrying enum keys in `Map[K, V]` and `Set[K]`.
- Shared `@attr(...)` declaration syntax, JSON attributes (`@json(rename = "...")`,
  `@json(skip)`, `@json(omit_empty)`, `@json(deny_unknown)` on structs/fields;
  `@json(tag = "...")`, `@json(tag = "...", content = "...")`, and
  `@json(rename = "...")` on enums/variants), and full payload-carrying enum
  support (external, adjacent, and internal tagging) in `json.decode`,
  `json.decode_text`, and `json.encode_value`.
- `Bytes.get(i) -> Int?` and `Array[T, N].get(i) -> T?` for uniform safe
  optional access alongside `List.get`, `Map.get`, and `String.get`.
- Built-in saturating and checked arithmetic across all signed and unsigned
  integer types (`saturating_add`, `saturating_sub`, `saturating_mul`,
  `saturating_neg` on signed ints, `checked_add`, `checked_sub`, `checked_mul`,
  `checked_div`, `checked_rem`, `checked_neg` on signed ints) plus
  `Float.to_int_checked() -> Int?`, lowered inline in IR without heap
  allocation when consumed by `if let`, `unwrap_or`, `match`, or `?`.
- `std.net.http2.server` `listen_h2_tls_with_config`,
  `listen_h2_tls_streaming_with_config`, `ServerStream.peer_address()`, and
  `ServerStream.tls_state()`; `std.net.grpc` `serve_tls_with_config`,
  `serve_body_tls_with_config`, `serve_stream_tls_with_config`,
  `serve_stream_connection`, `serve_stream_tls_connection`,
  `GrpcStream.peer_address()`, and `GrpcStream.tls_state()`; and `std.net.tls`
  `Config.alpn_protocols()` and `copy_connection_state`.
- `memset`-backed bulk byte fills in `std.bytes`: `zeros(n)`, `filled(n, b)`,
  `ByteBuffer.write_zeros(n)` / `write_filled(n, b)`, and
  `ByteArray.write_zeros(n)` / `write_filled(n, b)` / `resize_fill(new_len, b)`.
- DWARF v4 debug info in the LLVM backend via `-g`, `--debug`, or
  `PITH_DEBUG_INFO=1`: emits real `DIFile`, `DISubprogram`, full instruction
  line tables (including control-flow headers), and parameter/local variable
  metadata (`#dbg_declare`/`#dbg_value`) compatible with `gdb`, `lldb`,
  `addr2line`, and `llvm-dwarfdump` while preserving runtime stack traces and
  deterministic cross-directory object caching.
- `FsError` and `*_checked` helpers (`remove_checked`,
  `remove_empty_dir_checked`, `remove_tree_checked`, `rename_checked`,
  `make_dir_checked`, `make_dirs_checked`, `list_checked`) in `std.fs` with
  structured OS `errno` codes and portable error predicates.
- Ordered and queue collections in `std.collections`: `OrderedMap[K, V]`
  (insertion-ordered), `SortedMap[K, V]` (cycle-free comparator B-tree for any
  key type), and `Deque[T]` (ring buffer).
- Micro-benchmarking helpers (`bench`, `bench_with`, `BenchOptions`,
  `BenchResult`, `keep`) in `std.testing` and opt-in per-test durations in
  human output via `PITH_TEST_TIMINGS=1`.
- Runtime memory visibility: `std.debug.runtime_memory_stats()` and
  `std.debug.alloc_sites_report()`, plus automatic
  `process_resident_memory_bytes` / `process_virtual_memory_bytes` gauges (and
  opt-in `PITH_CYCLE_GC=1` / `PITH_PERF_STATS=1` gauges) on
  `prometheus.metrics_response()`, `web.new()` `/metrics`, and OTLP flushes.
- Release provenance in `.github/workflows/release.yml`: generates consolidated
  `SHA256SUMS` and `install.sh.sha256`, signs GitHub Artifact Attestations for
  platform tarballs, `SHA256SUMS`, and `install.sh`, and adds opt-in
  `PITH_VERIFY_ATTESTATION=1` verification to `install.sh`.
- Stability policy and feature tier map in [docs/stability.md](docs/stability.md)
  for the language core, memory and sharing rules, CLI and JSON output, runtime
  and backend flags, standard library groups, and supported platforms.
- Third-party HTTP/2 (`summerwind/h2spec`, 147 strict RFC 9113 and HPACK
  RFC 7541 cases over both `h2c` and TLS ALPN `h2`) and JSON
  (`nst/JSONTestSuite`, 340 `test_parsing` and `test_transform` cases)
  conformance harnesses (`tests/interop/h2spec/`, `tests/interop/json_suite/`),
  `Makefile` gates (`http2-h2spec-gate`, `http2-h2spec-asan-gate`,
  `json-conformance-gate`, `json-conformance-asan-gate`), and
  `.github/workflows/conformance.yml` running Cranelift, LLVM, ARC count checks,
  and AddressSanitizer.

### Changed

- Unified indexing and unwrap trap semantics everywhere: `xs[i]`, `xs[i] = v`,
  `m[k]`, `.value()` on `none`, `.ok` on a failed result, and `.err` on an ok
  result now always trap (isolated per request in servers), both inside and
  outside `T!` functions. Use `.get(...)` when absence is expected.
- `PITH_OBJECT_CACHE` is now enabled by default for LLVM release builds and
  caches compiled parts in the per-user cache directory
  (`$XDG_CACHE_HOME/pith/objects` or `~/.cache/pith/objects`). Set
  `PITH_OBJECT_CACHE=off` to compile fresh.
- Sped up sharing analysis on large programs (including cold self-hosted
  compiler builds) with demand-driven active-body closure in `guards_only` mode,
  bottom-up worklist ordering, and compact adjacency and overlap indices.
- Hardened server failure isolation: tasks spawned from isolated handlers
  (including grandchildren and `std.concurrent.Group` tasks) inherit isolation,
  re-raise traps on `await` with child backtraces, and log once when detached;
  stack overflows in compiled Pith code (via `ucontext` redirection and kernel
  `sigreturn` on x86-64 and ARM64 Linux/macOS) and runtime allocation/layout
  failures are contained inside isolated calls; `std.db.postgres` and
  `std.db.mysql` release pinned pool connections and `std.json`, `std.toml`,
  and `std.yaml` reclaim parser scopes automatically on handler traps through
  isolation frame cleanup hooks; and `std.web` isolates route handlers inside
  the middleware chain so `web.access_log` and custom middleware observe 500
  responses and run cleanup.
- Declaration and statement diagnostics now point to opening/header tokens
  instead of closing lines, and `register_declaration`/`check_declaration`
  always stamp the active declaration node so declaration errors never report
  line 0 or stale lines.
- Widened struct decode/encode targets: `toml.decode`, `yaml.decode`, and
  `config.decode` now support `Float`, `List`, and `Map` fields (scalar lists
  for `config`); `json.decode` and `json.encode_value` now support sized
  integers (`Int8`..`UInt64`, `UInt`), payload-free enums, `List[T?]`,
  `Map[String, T?]`, and top-level `List[T]`/`Map[String, T]`.
- Allowed `Bool`, payload-free enums, and all sized integer types (plus
  `Pointer`) as `Map` keys and `Set` elements.
- Extended `pith lint` `E306` cycle detection across imported modules (including
  generic specializations and interface implementers) and to closure-capture
  cycles stored on struct handles.
- Sped up `pith lsp` incremental edits with `textDocumentSync: 2`, a bounded
  per-module parsed AST cache, post-order arena placement, and topological
  stable-prefix checkpointing.

### Fixed

- `runtime/src/simd_f32.rs`: `pith_f32_dot` and `pith_f32_l2_sq` (and
  `pith_f32_cosine_similarity` / `pith_f32_norm_sq` on non-finite results) now
  fall back to `f64` scalar accumulation when `f32` SIMD lanes overflow or
  produce `+Inf + (-Inf) = NaN` on finite inputs.
- `std.bytes.array_filled` now validates `value` in `0..=255` even when
  `count == 0`, uses a single `memset` instead of a byte-by-byte loop, and
  returns an error on allocation failure.
- `compiler/ir_types.pith` and `compiler/ir_lower.pith`: `ir_collect_held_kinds`
  now recurses into `Channel[T]` and `Set[T]` and `for`-loop `set_to_list*` /
  `map_keys*` conversions now emit `mark holds`, eliminating false static
  borrow notices while keeping `Drop` tracking sound for channels and sets.
- `std.net.grpc`: `start_stream_drain_watch` now uses `AtomicInt.compare_set`
  so concurrent custom accept loops calling `serve_stream_connection` or
  `serve_stream_tls_connection` cannot race.
- `std.crypto.jwks` `Cache.load_keys` now coalesces concurrent cold or expired
  cache misses per handle through a wait channel without holding `jwks_mu`
  across network I/O or JSON parsing. Waiters receive the same parsed keys or
  error, which stops transient 401 bursts under high concurrency.
- `ir_emit_holds_mark` in `compiler/ir_count_marks.pith` now unwraps
  optional-pair payload registers through `ir_opt_pair_val_regs`.
- `compiler/program_graph.pith` now resolves method calls inside generic bodies
  using `node_typings` instead of falling back to all same-named methods across
  the program.
- `std.fs` `info`, `info_nofollow`, `modified_nanos`, `create_temp`,
  `create_temp_dir`, and `write_bytes_atomic*` now preserve real OS `errno`
  text instead of swallowing errors.
- Fixed HTTP/2 RFC 9113 server compliance gaps uncovered by `h2spec --strict`
  in `std.net.http2.server`: immediate stream closure on client `RST_STREAM`
  (returning `STREAM_CLOSED` on subsequent `DATA` and `HEADERS`), connection
  `PROTOCOL_ERROR` on even client stream identifiers, `PRIORITY` validation
  (stream 0, non-5-byte length, and self-dependency on `PRIORITY` and
  `HEADERS`), `SETTINGS_ENABLE_PUSH` validation (`0` or `1` only),
  stream-scoped `RST_STREAM(FLOW_CONTROL_ERROR)` on stream `WINDOW_UPDATE`
  overflow, and suppressing duplicate trailing `GOAWAY(NO_ERROR)` frames after
  an error `GOAWAY`.

## [0.2.21] - 2027-01-01

### Added

- Opt-in LLVM object cache (`PITH_OBJECT_CACHE`), `std.fs` file metadata, and
  count-checker hardening (#1707).
- Multi-file LRU import-closure cache (`PITH_LSP_CACHE_ENTRIES`, default 8) and
  faster `textDocument/references` in `pith lsp` (#1708).
- POSIX file durability and advisory locking in `std.fs` (`FileStream.sync_all`,
  `sync_data`, `set_len`, `try_lock_exclusive`, `lock_exclusive`, `unlock`,
  `read_at`, `write_at`, `fs.open_read_write`, `fs.sync_dir`,
  `fs.write_bytes_atomic_mode`), `tcp.read_bytes`/`shutdown`/`connect_timeout`,
  `os.cpu_count`, streaming CRC32 in `std.checksum`, `std.bytes.eq_range` and
  `cmp_range`, IEEE 754 `f32`/`f64` codecs in `std.binary`, `Float.is_nan`/
  `is_infinite`/`is_finite`/`to_bits`, and Swiss-table `Map.replace`/
  `random_key`/`sample_keys`/`scan` (#1710).
- `std.crypto.secret` (`SecretBytes`), stateful AEAD, last-use `guard` transfer,
  and packed protobuf support in `std.protobuf` and `protogen` (#1711).
- Zero-copy ARC `Bytes` sub-slicing, SIMD bitwise/popcount/`max_u8` kernels,
  `Float32Buffer` and SIMD vector distance kernels in `std.math.simd`, TCP
  `SO_REUSEPORT` listener options, `std.debug.memory_stats`, and fused slice,
  substring, and buffer keys for `Map` writes, replaces, pops, and takes (#1712).

### Changed

- `spawn` evaluates arguments, method receivers, and indirect callees
  synchronously in the calling task before launching the spawned task, so `!`,
  `?`, and `return` now work inside `spawn` arguments (removing E232 there)
  (#1708).
- Relaxed sound everyday sharing and `guard` patterns, including flow-sensitive
  local resets in batch loops, post-handoff reads of immutable scalar/`String`/
  `Bytes` struct fields, and guarded take-and-replace patterns (#1708).
- Treated builtin `exit(Int)` as diverging in E253 (#1710).
- Sped up hash kernels, compiler codegen and ARC fast paths, LLVM compile times,
  stdlib hot paths, and the green scheduler (#1709, #1711).

### Fixed

- Count-checker scalar payload borrow tracking and borrowed optional shells
  (#1710).
- Inline-map qualification fixes and hardening across compiler sharing,
  inline-map reference counts, runtime AEAD and SIMD, backend verifier, LSP,
  and protobuf (#1710, #1712).

## [0.2.20] - 2026-12-31

### Breaking changes and migration

- Comments across the repository now open with a single `#` instead of `##`, and
  repository CI rejects `##` comments (#1693). `pith doc` and `pith fmt` still
  accept `##` in external projects, though new code should use `#`.
- Internal helper functions in `std/` are now private (`E251`) (#1654). Code
  that imported undocumented internal helpers from `std.*` should switch to
  public module functions.
- Sharing, `guard`, `frozen`, and `drop` checks reject more than 210 additional
  data-race and alias-escape cases that earlier releases accepted, and duplicate
  import or binding names report `E203` in more positions (#1690, #1691, #1692,
  #1696, #1698, #1704, #1706). Migration: call `.copy()` before sending a
  shared collection to a task, or read needed fields before handing off the
  value.

### Added

- Optional LLVM backend (`PITH_BACKEND=llvm` and `--release` on `build`, `run`,
  `test`, and `package build`) on Linux and macOS (x86_64 and arm64), plus the
  static reference-count checker (`PITH_CHECK_COUNTS=1`) (#1640, #1641, #1655).
- C FFI (`extern` blocks, `unsafe` expressions/blocks/functions, `Pointer`,
  `std.c`, C structs, callbacks, float and variadic C calls, and `blocking` C
  functions) (#1646, #1659, #1662).
- Fixed-size value arrays (`Array[T, N]`, copied on assignment) (#1685).
- `std.net.udp` for IPv4 and IPv6 UDP sockets (#1701).
- Language additions: `String +=`, tuple bindings, `elif` after `if let`
  (#1645), struct patterns, methods as values, parking `select` (#1658), and
  `json.encode_value` (#1676).

### Changed

- Split the repository layout into `compiler/`, `backend/`, `runtime/`, and
  `cli/` (#1638) and moved the CLI (`pith_main`), build pipeline, IR finishing,
  LLVM backend, count checker, `pithgen`, and much of the runtime standard
  library (`ByteBuffer`, `Set`, `Map`, channels, files, sockets, string
  operations, JSON/TOML/YAML/config decoders, password hashing, and zstd
  wrappers) into Pith (#1647, #1648, #1651, #1655, #1656, #1657, #1661, #1662,
  #1663, #1664, #1665, #1666, #1667, #1668, #1673, #1674, #1677, #1681, #1685,
  #1689, #1705).
- Stored eligible struct map values inline with a compact Swiss index (#1695),
  precompiled core stdlib runtime helpers into `pith_library.*.o` (#1688), and
  made `fs.read` read directly into its returned `String` (#1693).

### Fixed

- Fixed `errdefer` execution on failed `Result` returns (#1680), ARM result
  returns (#1676), nested `match` and `none`-literal typing (#1685, #1686),
  user-defined `String` method receiver lifetimes (#1699), HTTP reader error
  termination and head deadlines (#1696), and multiple ARC, count-checker,
  LLVM TBAA, and sharing bugs (#1639, #1644, #1649, #1650, #1672, #1675, #1679,
  #1697, #1702, #1703, #1706).

## [0.2.19] - 2026-12-26

### Added

- The Pith book (`docs/book/`) (#1620) and rewritten user reference guides
  (#1623).
- Native filesystem syscalls, two-tier SIMD (`std.bytes` and Cranelift v128),
  and `Int.leading_zeros()` (#1630, #1631).

### Changed

- Parallelized per-function Cranelift codegen, filtered combined IR emission by
  whole-program reachability, cut `check` and `build` edit-loop times by 21% to
  33%, and optimized struct map values, green stacks, and stdlib hot paths across
  HTTP/1.1, HTTP/2, TLS, Postgres, regex, protobuf, JSON, CSV, and zstd (#1600,
  #1601, #1602, #1603, #1604, #1605, #1606, #1607, #1608, #1609, #1610, #1611,
  #1612, #1613, #1618, #1619, #1629, #1633).

### Fixed

- Closed 8 concurrency-safety bypasses across sharing, `guard`, `frozen`, and
  `threadlocal` (#1616), 8 compiler RC borrow, pinning, capture, and cycle-GC
  UAF holes (#1615), `loop_bce` out-of-bounds and `ByteBuffer` ABI holes (#1614),
  and re-entrant `Drop` UB in `map_remove` (#1617).
- Prevented JWT claims, token lifetimes, and database passwords from leaking
  (#1621), fixed hash-flooding and JSON escape bugs (#1626), kept HTTP/2
  connections open while handlers stream (#1625, #1628), included file, address,
  or program names in syscall errors (#1624), and restored missing overflow
  checks and older-CPU compatibility (#1632, #1634, #1635).

## [0.2.18] - 2026-12-14

### Breaking changes and migration

- Calling `Drop.drop()` explicitly or exposing it through a non-`Drop` interface
  is refused (`E320`) (#1589). Rely on scope exit or call a type's `close()`
  method when cleanup must happen early.
- Empty collection literals (`[]`, `{}`) bound to non-collection types are
  refused (#1588).
- Task handoffs and lock stores through function values are checked
  conservatively across all closures (`E248`, `E276`) (#1591). Migration: copy a
  collection before passing it through a function value if the compiler reports
  aliasing.

### Added

- Decentralized package manager (`pith package`, `pith.toml`, `pith.lock`) with
  minimum version selection, Git, HTTPS tarball, and local path dependencies,
  and direct-dependency module isolation (`E247`) (#1553).
- Native stack traces with `file:line` metadata and isolated handler capture
  (#1545).
- `kqueue` reactor and default green threads on macOS and BSDs (#1546).
- `std.xml` (bounded XML 1.0 parser, event stream, and writer that refuses DTDs
  and unknown entities) (#1555) and `std.crypto.oauth2` (OAuth 2.0 and OIDC
  client flows with PKCE S256) (#1556).
- Generic enum constructors and generic struct interface values (#1548).

### Changed

- Moved IR type inference, wrapper scans, and fusion passes from the Cranelift
  backend into the self-hosted compiler (#1572).
- Added counted-loop bounds-check elimination, diamond select folding, inline
  integer `min`/`max`/`clamp`/`abs`, SIMD bytes search and regex prefilters,
  lazy green worker and netpoll scaling, and safe batch/range I/O (#1547, #1561,
  #1563, #1564, #1565, #1566, #1567, #1570, #1571, #1578, #1579, #1580, #1581,
  #1583, #1585, #1586).

### Fixed

- Multi-round security and soundness audits across the runtime, codegen,
  self-hosted compiler, stdlib, HTTP/1.1, HTTP/2, X.509, JWKS, WebSocket, MySQL,
  package fetcher, and LSP (#1550, #1552, #1558, #1559, #1560, #1590, #1592,
  #1593, #1594, #1595, #1597).

## [0.2.17] - 2026-12-02

### Added

- Map key-value iteration (`for k, v in map`) and collection and string
  builtins (#1527).
- Native SHA-512 block kernel and propagating fused map upsert (#1511).

### Changed

- Replaced the legacy `PithString` representation with refcounted C-strings
  throughout and decomposed monolithic runtime, codegen, and self-hosted
  compiler modules (#1523, #1524, #1525, #1526).
- Added radix sort, zero-intermediate HTTP parsing, lazy `HttpRequestBytes`
  caches, flat-arena JSON, iterative regex, lock-free green joins, and
  stack-slot elimination (#1529, #1534, #1535, #1536, #1537, #1538, #1540,
  #1541).

### Fixed

- Security and reliability hardening sweeps across the runtime, self-hosted
  compiler, codegen, CLI, TLS, X.509, HTTP/2, templates, MySQL/Postgres auth,
  YAML surrogates, and markdown (#1507, #1508, #1512, #1513, #1514, #1515,
  #1516, #1517, #1518, #1519, #1520, #1521, #1522, #1530, #1531, #1532, #1533,
  #1542, #1544).

## [0.2.16] - 2026-11-25

### Breaking changes and migration

- Integer arithmetic, integer conversions, `abs`, `Float.to_int`, and
  out-of-range shifts now trap on overflow instead of wrapping silently (#1401,
  #1465). Migration: use `wrapping_add`, `wrapping_sub`, `wrapping_mul`, and
  related `wrapping_*` methods where modular arithmetic is intended.
- `==` is refused on lists, maps, and sets (`E217`) (#1481). Migration: use
  `std.collections.lists_equal`, `std.collections.sets_equal`, or compare map
  entries explicitly.
- `std.json`, `std.toml`, and `std.yaml` switched to typed node kinds, and
  `std.io` buffered readers/writers and `std.net.http` streams moved onto
  interface values (#1413, #1416, #1417).
- Private struct fields are enforced across modules (`E251`, including
  `ByteBuffer` storage) (#1462), `drop` bodies cannot let `self` escape (`E318`)
  (#1439), unsupported regex syntax is refused (#1468), out-of-range integer
  literals are refused (#1488), and multiple expressions on one line are refused
  (#1479).

### Added

- Interface values for dynamic dispatch (#1409).
- Per-request failure isolation for HTTP, WebSocket, and gRPC handlers (#1399).
- Destructors (`impl Drop`) for stdlib resource types including files,
  processes, buffers, TLS/HTTP/WebSocket/database handles, and HTTP/2 and gRPC
  streams (#1447, #1456).
- `std.markdown` (CommonMark and GFM tables, strikethrough, task lists,
  autolinks, footnotes, and terminal renderer), `<%md %>` in templates,
  `std.web.pages`, `std.pith.highlight`, and `pith doc --check` for markdown
  files (#1494, #1496, #1497, #1498, #1502).
- `AF_UNIX` sockets (`std.net.unix`), `std.net.socks5`, HTTP/2 ALPN fallback,
  multi-value HTTP headers, PKCS#1/SEC1 PEM keys, `std.cli` POSIX short
  clustering, `--no-*` negations, and `multi_option`, `AtomicInt.fetch_add`/
  `fetch_sub`, `fn main() -> Int` exit codes, and `purl` (#1445, #1448, #1449,
  #1451, #1452, #1453, #1455, #1457).
- Language additions: `catch err` binding, inline block lambdas, one-line exit
  arms, `for _`, nested tuple indexing, `if let` on optional enums, and nested
  and module-qualified patterns (#1430, #1499).

### Fixed

- Closed buffer-sharing, closure-capture, guarded-alias, and reassigned-field
  concurrency gaps (`E248`, `E276`), added compiler input limits (`E242`,
  `E243`), and fixed reference-counting leaks and stdlib security bugs across
  TLS 1.3, X.509, HTTP/1.1, HTTP/2, templates, web redirects, YAML, and JSON
  (#1431, #1432, #1433, #1434, #1435, #1437, #1438, #1440, #1441, #1442, #1443,
  #1461, #1466, #1469, #1470, #1471, #1472, #1473, #1474, #1475, #1476, #1477,
  #1478, #1480, #1482, #1489, #1490, #1493, #1500, #1501, #1503).

## [0.2.15] - 2026-11-12

### Added

- `String.index_of_any` (#1387).
- C and C++ arms in the cross-language benchmark suite (#1384).

### Changed

- Lowered small list literals to a single runtime call (#1394), wrote `Int`
  parts of string joins in place (#1393), added fast paths for `threadlocal`
  access (#1392), list pushes (#1391), map `contains_key` (#1386), word-sized
  buffer stores (#1385), and CSV quoting (#1387, #1388), and marked inline
  fallbacks cold (#1390).
- Simplified recent changes across the self-hosted compiler, backend, runtime,
  stdlib, and tools (#1380, #1381, #1382, #1383).

### Fixed

- Preserved escape sequences inside bare-quoted strings within string
  interpolations (#1389).
- Fixed TOML float exponent parsing (#1381) and child process exit codes on
  systems without `pidfd` (#1382).

## Earlier releases (`v0.2.0` through `v0.2.14`)

Release notes for `v0.2.0` (2026-03-28) through `v0.2.14` (2026-11-08) are on
[GitHub Releases](https://github.com/kacy/pith/releases).

[Unreleased]: https://github.com/kacy/pith/compare/v0.2.21...HEAD
[0.2.21]: https://github.com/kacy/pith/compare/v0.2.20...v0.2.21
[0.2.20]: https://github.com/kacy/pith/compare/v0.2.19...v0.2.20
[0.2.19]: https://github.com/kacy/pith/compare/v0.2.18...v0.2.19
[0.2.18]: https://github.com/kacy/pith/compare/v0.2.17...v0.2.18
[0.2.17]: https://github.com/kacy/pith/compare/v0.2.16...v0.2.17
[0.2.16]: https://github.com/kacy/pith/compare/v0.2.15...v0.2.16
[0.2.15]: https://github.com/kacy/pith/compare/v0.2.14...v0.2.15
