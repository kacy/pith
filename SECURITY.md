# Security

The Pith compiler is written in Pith (`compiler/`). It emits code
through a Cranelift backend (`backend/`), and every program links a Rust
runtime (`runtime/`). This page lists what the language guarantees, what CI
checks, the known limits, and how to report a problem.

## Memory safety

The compiler inserts every retain and release itself, and the Cranelift backend
emits position-independent code (`is_pic`) on every target so compiled binaries
link cleanly as PIE with no text relocations (`DT_TEXTREL`). A program that
compiles never reads freed memory, frees a value twice, or writes past
a buffer, including when several tasks run at once. Two cases fall
outside that guarantee:

- A strong reference cycle with no `weak` edge leaks.
- Some runtime errors stop the process (or the active isolated request in
  servers), such as an out-of-range index, a missing map key, `.value()` on
  `none`, a stack overflow, or exceeding the structural equality depth cap.

The compiler refuses programs that would share mutable state between
tasks, or reach runtime memory they do not own:

| Code | What it refuses |
|---|---|
| E248 | Handing a task (by spawn, closure capture or channel send) a value whose buffer the sender still holds |
| E251 | Naming a private field or calling a private function outside its module, such as the storage of a `ByteBuffer` |
| E271 | Touching a guarded field without holding its lock |
| E276 | A guarded buffer that is still reachable after the lock is released |
| E309 | A module global that every task can reach and that is changed after init |
| E318 | A `drop` body that lets `self` outlive the call |
| E320 | Calling a `Drop.drop()` destructor explicitly or exposing it through a non-`Drop` interface |

[docs/ownership.md](docs/ownership.md) describes the counting model
and [docs/concurrency.md](docs/concurrency.md) lists the sharing rules.

## What CI checks

Every pull request and every push to main runs:

- The count checker (`make count-marks-check-only`). It fails the build if the
  retains and releases the compiler placed do not balance, or if the checker's two
  versions, in Pith and in Rust, disagree. `PITH_CHECK_COUNTS=1` runs the checker on
  one program. `PITH_SHARING_FULL=1` keeps unreachable functions in the sharing
  pass when auditing library and `std/` modules.
- Valgrind memcheck over a curated set of programs, and leak-growth
  checks that fail if memory use grows over repeated runs.
- `make check-no-panics`, which scans the Rust runtime and backend for `panic!`,
  `.unwrap()`, `expect(`, `transmute` and similar calls (plus `process::exit`
  in the runtime and codegen crates). Each one must carry a comment that
  explains why it cannot be reached or why stopping is correct.
- `make check-tls-barriers` (verifying green tasks cannot cache stale
  thread-local addresses across workers), `make loom-check` (concurrency model
  checking), `make abort-goldens-only` (runtime error, overflow trap, and
  native stack trace goldens), and `macos-green` on macOS 15 (kqueue reactor
  and default green threads).
- The bootstrap fixed point: the compiler builds itself and the output
  must match.

Address and thread sanitizers and a two-hour `pithgen` hunt run nightly
(`.github/workflows/sanitizers.yml`), alongside BoringSSL BoGo TLS conformance
tests (`.github/workflows/bogo.yml`) and third-party HTTP/2
(`summerwind/h2spec`) and JSON (`nst/JSONTestSuite`) conformance gates
(`.github/workflows/conformance.yml`) across Cranelift, LLVM, ARC count checks,
and AddressSanitizer.

To find a use after free by hand, build and run with
`PITH_QUARANTINE=1`. Freed blocks are poisoned and never reused, so a
later use prints a report instead of reading stale memory. The
variable must be set at build time and at run time. `pith run` and
`pith test` see it in both steps.

## Compiler input limits

| Limit | Value | Error |
|---|---|---|
| Source file size | 16 MiB | E243 (`compiler/lexer.pith`) |
| Expression, type and pattern nesting | 256 levels | E242 (`compiler/parser.pith`) |
| Expression depth | 25,000 levels | E242 (`compiler/parser.pith`) |
| Block nesting | 1,000 levels | E242 (`compiler/parser.pith`) |
| Type nesting | 128 levels | E233 (`compiler/checker.pith`) |
| Sharded guard count (`guard m[N]:`) | 4,096 shards | E274 (`compiler/parser.pith`) |
| Diagnostics printed | 100 per run | A closing note gives the number left out |

Nesting counts brackets, prefix operators such as `-` and `not`, and
strings nested in interpolations. Expression depth counts the levels of
the tree the parser builds. A call, method call, field access or index
counts as three levels, which allows a chain of 25,000 binary operators
or about 8,000 calls. Every pass after the parser walks the tree
recursively, and this limit keeps those passes inside an 8 MiB stack.
The size limit bounds memory: the front end holds a few hundred bytes
per token, so a 16 MiB file dense with tokens needs about 3.5 GB.

After a nesting error, the parser skips to the end of the line and
reports nothing more until the next statement. A file that is not valid
UTF-8 fails with E243 at the line, column and byte offset of its first
invalid byte. `make input-limits-check-only` generates inputs at and
past each limit and checks, under an 8 MiB stack, that each one compiles
or fails with its diagnostic.

## Runtime failures in servers

A runtime error inside an HTTP or gRPC handler, a streamed response
producer, a connection takeover (such as a WebSocket loop), a TLS
handshake callback, or a child task spawned from inside any of those fails
only that request or connection, and the server keeps running. HTTP returns
500 and gRPC returns `INTERNAL`, with the error message and stack trace
logged to stderr and never sent in client response bodies. This covers
an index out of range, a missing map key, division by zero, integer
overflow, `.value()` on `none`, allocation failures in the runtime
allocator, and stack overflows in compiled Pith code (on x86-64 and ARM64
Linux and macOS). Unisolated errors in `main` or plain tasks, stack
overflows inside Rust runtime or C library frames, and internal runtime
corruption checks (such as invalid handles or unresolved calls) still stop
the process. See [docs/failure_isolation.md](docs/failure_isolation.md).

## Standard library defaults

- TLS: the client verifies the certificate chain and the hostname
  (subject alternative names only) by default. Turning that off
  requires `dangerously_skip_verification()`. `require_tls13()` refuses
  TLS 1.2. When 1.2 is allowed, only ECDHE key exchange with AEAD
  ciphers is offered. Every handshake has a deadline.
  See [docs/tls.md](docs/tls.md).
- Passwords: Argon2id with m=19456 KiB, t=2, p=1. Costs parsed from
  a stored hash are capped, so a crafted hash cannot force a huge
  allocation, and at most four hashes run at once. The memory that a hash
  filled is overwritten with zeros before it is freed. The password itself
  is an ordinary `String`, which is not.
- JWT: `alg: none` is refused, and the token's `alg` must match the
  one the caller names. Signature and token comparisons are constant
  time through `std.crypto.subtle` (`constant_time_eq`, backed by
  `#[inline(never)]` and `std::hint::black_box` barriers). See
  [docs/auth.md](docs/auth.md).
- OAuth2 and OIDC: `std.crypto.oauth2` requires PKCE S256 and `state` by
  default, compares `state`/`nonce`/PKCE in constant time, enforces
  printable-ASCII `https://` URLs (allowing plain `http://` only on strict
  canonical loopback hosts, and refusing `http://`, loopback, link-local /
  IMDS, unspecified, and ambiguous numeric/IPv6 endpoints in remote HTTPS
  OIDC discovery metadata), disables HTTP redirects on token/discovery/revocation
  calls, enforces visible-ASCII bearer tokens, coalesces concurrent
  `TokenSource` refreshes (singleflight), and validates `iss`, `aud`, `azp`,
  `sub`, `iat`, `exp`, `nonce`, and `max_age` (including `max_age=0`) on ID
  tokens. See [docs/oauth2.md](docs/oauth2.md).
- Sessions and CSRF: session cookies are `HttpOnly`, `Secure` and
  `SameSite=Lax`. `Guard.sign_in` rotates any existing pre-login
  `csrf.token` alongside the session ID to block login CSRF fixation,
  and the CSRF middleware requires a token on unsafe methods and
  compares cookie and session tokens in constant time through
  `std.crypto.subtle.equal`.
- HTTP/1.1: a request with both `Content-Length` and
  `Transfer-Encoding`, conflicting `Content-Length`, or
  obsolete header folding is refused. Oversized bodies, oversized
  headers and slow headers get 413, 431 and 408. In `std.web`, a
  request body has 60 s in total after its head, and a slower one gets
  408. A chunk size is checked against the body limit before it is read,
  and a size near the largest Int gets 413 instead of overflowing. A
  response with such a size fails the client's request the same way.
  Multipart parsing enforces RFC 2046 section 5.1.1 boundary terminators
  (rejecting prefix collisions and trailing non-LWSP bytes) and caps part
  count (`MAX_MULTIPART_PARTS = 4096`), and fixed-length file responses fail
  instead of truncating silently when a file ends before `Content-Length`.
- HTTP/2: at most 128 concurrent streams per connection (counting
  `inflight_handlers` against the cap) and capped header lists, with
  a 64 KiB cap on the local HPACK encoder table. Rapid-reset defenses
  (CVE-2023-44487 / CVE-2025-8671) enforce `MAX_RAPID_RESETS = 256` net
  client- or server-initiated stream resets (offset by completed streams and
  decaying by `FORGIVEN_RESETS = 25` per 100 ms tick); flood defenses cap
  control and ignored frames by rate (`MAX_CONTROL_RATE = 4096` frames/s via
  `ControlMeter`, CVE-2019-9512 / CVE-2019-9515), bound `WINDOW_UPDATE`
  frames with an earned-credit allowance (`UPDATE_ALLOWANCE = 1024`,
  CVE-2019-9511), and cap consecutive empty non-`END_STREAM` DATA frames
  (`MAX_EMPTY_DATA_FRAMES = 64`, CVE-2019-9518); non-blocking outbound
  enqueues from the reader (with half of `OUTBOUND_CAP = 512` reserved for
  control frames) fail fast with `GOAWAY(ENHANCE_YOUR_CALM)`. Checked against
  all 147 strict `summerwind/h2spec` RFC 9113 and HPACK RFC 7541 cases over
  both `h2c` and TLS ALPN `h2` (`make http2-h2spec-gate` and
  `make http2-h2spec-asan-gate`). See [docs/web.md](docs/web.md).
- Templates: a `<%= %>` value is escaped for where it lands. URL
  attribute sanitization decodes HTML character references across
  combined literal and `<%= %>` fragments before `html.safe_url`
  checks, an unquoted attribute value has every delimiter encoded, and
  compile refuses a value inside `<script>`, `<style>`, an event
  handler, `style` or `srcdoc`. See [docs/html.md](docs/html.md).
- Markdown and static paths: `std.markdown` shows raw HTML as text and
  checks link and image URLs after decoding them, unless the options
  turn that off. A template's `<%md %>` always uses those defaults and
  compiles only in element text. `std.web.pages` opens only `.md` files
  under its directory (capped at 1 MiB); both `serve_dir` and
  `std.web.pages` reject percent-encoded path separators (`%2F`/`%5C`,
  returning 404) and symlinks that resolve outside their root directory
  (`realpath`), and `app.group(...)` matches against decoded and
  dot-resolved paths so encoded slashes cannot bypass group middleware.
  See [docs/markdown.md](docs/markdown.md).
- Regex: `std.regex` runs a precompiled DFA, one-pass capture fast paths, a
  Pike VM, and a 2-pass checkpointed scan with UTF-8 boundary enforcement on
  `OP_SAVE` and no backtracking, so matching stays linear in the input and
  bounded in memory.
- Filesystem and file I/O: temporary files and directories are created
  exclusively with `O_CREAT | O_EXCL | O_NOFOLLOW`; directory walks, slabs,
  and batch reads traverse via `openat` with `O_NOFOLLOW` and
  `AT_SYMLINK_NOFOLLOW` under a depth cap (`MAX_WALK_DEPTH = 128`); regular
  file opens use `O_NONBLOCK` plus `fstat` (`S_IFREG`) so FIFOs and devices
  cannot hang readers (with `fs.open_read_nofollow` adding `O_NOFOLLOW`);
  and file scanning uses chunked positional `pread(2)` instead of `mmap` so
  concurrent file truncation cannot raise `SIGBUS`.
- Hashing and debug redaction: `Map`, `Set`, `std.hash.Hasher`, and derived
  `.hash()` methods seed every process from per-process OS randomness (unless
  `PITH_HASH_SEED` is explicitly set) and length-prefix variable-length fields
  to prevent HashDoS and cross-field collisions. Derived `Debug` formatting caps
  recursion at 64 levels, always redacts `std.crypto.secret.SecretBytes`, and
  supports `@debug(redact)` on sensitive struct fields.
- JSON and YAML: `std.json` enforces strict RFC 8259 syntax, UTF-8 validity,
  and nesting caps (`MAX_PARSE_DEPTH = 128`, `MAX_ENCODE_DEPTH = 256`), supports
  `@json(deny_unknown)` for strict decoding, and is
  checked against all 340 `test_parsing` and `test_transform` cases in
  `nst/JSONTestSuite` (`make json-conformance-gate` and
  `make json-conformance-asan-gate`).
  `std.yaml` rejects anchors, aliases and tags, and enforces caps on input
  size, nesting depth, nodes, collection entries, keys and scalar lengths.
- XML: `std.xml` rejects DTDs (`<!DOCTYPE`, `<!ENTITY`, `<!ELEMENT`,
  `<!ATTLIST`, `<!NOTATION`) and unknown named entities unconditionally
  (preventing XXE and billion-laughs entity expansion), validates XML 1.0
  characters and UTF-8, caps document size, depth, node/token count (including
  skipped comments and PIs), attributes, and name/text lengths, and runs
  iteratively so nested inputs cannot overflow the stack. See
  [docs/xml.md](docs/xml.md).
- Databases: the Postgres and MySQL drivers send parameters
  separately from the query text, so values are never spliced into
  SQL. `std.db` redacts credentials from connection URLs before
  emitting parse or driver-mismatch errors, and MySQL `connect_tls`
  rejects trailing pre-TLS plaintext bytes before upgrading to TLS.
- Compression (zstd): `zstd` decompression checks `get_frame_content_size`
  upfront against `max_out` and caps `window_log_max` at 8 MiB
  (`windowLog = 23`) when `max_out <= 8 MiB`, scaling up to 128 MiB
  only when `max_out > 8 MiB`.

Two defaults need care:

- `html.safe_url` stops script URLs. It does not stop off-site ones:
  `https://evil.example` passes. A redirect to a destination the
  request chose should use `web.local_redirect`, which accepts only a
  path on this site. `<%raw %>` in a template writes a value
  unchecked, wherever it sits. See [docs/html.md](docs/html.md).
- The plain `std.net.http` entry points (`http.server_config()`) have
  every timeout off, as net/http does. `std.web` turns on the head,
  idle and body deadlines. A server built on `std.net.http` directly
  should set them. See [docs/http_apps.md](docs/http_apps.md).

## Packages and dependencies

Decentralized package resolution (`pith package`) fetches remote packages over
HTTPS or Git without a central registry and without executing untrusted code
from dependencies:

- Transport and remote trust boundary: `url` dependencies require `https://` by
  default and refuse `https://` to `http://` redirect downgrades
  unconditionally (even to loopback). Transitive manifests inside remote `git`
  or `url` packages are blocked from declaring local `path` dependencies,
  `file://` or local filesystem Git paths, or plain `http://` URLs; only the
  root manifest (and `[overrides]`) may reference local paths.
- Hardened archive extraction: the pure-Pith tar/gzip extractor enforces caps on
  download size (64 MiB), decompressed output (128 MiB), and file count
  (10,000), skips `.git`, `.pith`, `.pith-build`, `target`, and `zig-out`
  entries, parses PAX record lengths in raw bytes with overflow checks,
  validates path cleanliness (no control characters, no `//`, no absolute
  paths or `..` traversal) and case-insensitive file/directory collisions in
  a pre-pass before writing to disk, and rejects symlinks, hardlinks, and
  device nodes.
- Bare-repo Git export: Git dependencies fetch into a temporary bare repository
  with per-scheme `GIT_ALLOW_PROTOCOL`, `core.symlinks=false`,
  `core.hooksPath=/dev/null`, `core.fsmonitor=false`,
  `submodule.recurse=false`, `protocol.ext.allow=never`,
  `GIT_LFS_SKIP_SMUDGE=1`, `GIT_TERMINAL_PROMPT=0`, and
  `--no-recurse-submodules`, verify revisions with `git rev-parse --verify`, and
  stream `git archive --format=tar` incrementally (capped at 128 MiB) through
  the hardened tar extractor so hooks, smudge filters, and committed symlinks
  never run or land on disk.
- Integrity and isolation: `[package].root`, `subdir`, and module paths must
  stay inside the package directory and cannot contain skipped dirhash
  segments or a leading `-`. Locked packages are verified with normalized
  SHA-256 directory hashes; lockfile verification rejects empty or duplicate
  IDs, vendor-directory collisions, orphan packages, non-40/64-character hex
  Git revisions, and selector, ref, or version drift, and validates local
  `path` manifests before trusting local dependency edges. `PITH_FROZEN=1`
  and `PITH_OFFLINE=1` are enforced across `pith package` commands and
  top-level `check`, `lint`, `doc`, `build`, `run`, and `test` via both native
  `pith` and `pith_main`.
  `pith_main` never resolves a native backend from the current working
  directory and rejects arguments containing whitespace or control
  characters. Direct-dependency isolation (`E247`) walks up to depth 256 with
  a longest-prefix containment fallback, and fetching or locking never runs
  build scripts. Covered offline by `tooling/test_packages.sh` (part of
  `make cli-regressions-only`). See [docs/packages.md](docs/packages.md).

## Release artifacts and provenance

Each GitHub Release ships platform tarballs (`pith-<os>-<arch>.tar.gz`),
`install.sh`, per-file SHA-256 digests (`pith-<os>-<arch>.tar.gz.sha256` and
`install.sh.sha256`), and a combined `SHA256SUMS` file listing all tarballs and
`install.sh` by filename.

The `publish` job in `.github/workflows/release.yml` signs GitHub Artifact
Attestations for every tarball, `SHA256SUMS`, and `install.sh`. The `build` and
`smoke-llvm` jobs hold `contents: read` only; `contents: write`, `id-token:
write`, and `attestations: write` are scoped to `publish`.

To verify a downloaded release tarball manually:

```sh
sha256sum --ignore-missing -c SHA256SUMS
gh attestation verify pith-<os>-<arch>.tar.gz -R kacy/pith
```

`install.sh` verifies the tarball's `.sha256` digest by default. Set
`PITH_VERIFY_ATTESTATION=1` to also run `gh attestation verify` before
unpacking:

```sh
curl -fsSL https://pithlang.org/install.sh | PITH_VERIFY_ATTESTATION=1 sh
```

Attestation verification requires `gh` on `PATH` and stops the install if `gh`
is missing or if verification fails.

## Container

The final stage of the `Dockerfile` runs as the non-root user `pith`
(uid 1000).

## Reporting a problem

Open an issue on this repository. If the report has details that
should not be public before a fix, open an issue that asks for a
private contact and leave the details out. A compiler or runtime crash
on any input is a bug, so please report those too.
