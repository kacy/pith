---
name: pith
description: >-
  Write, check, lint, test, and ship Pith code, or work on the Pith compiler.
  Use when a task touches `.pith` files, `pith.toml`, `pith.lock`, the `pith` CLI,
  the self-hosted compiler under `compiler/` or `backend/`, or a Pith diagnostic (`E2xx`/`E3xx`).
---

# Pith

Statically typed, indentation-scoped compiled language for servers (4-space indent, native binaries via Cranelift or `--release` LLVM, ARC memory management, M:N green tasks, no `null`, no exceptions, no curly-brace blocks). Matches `v0.2.21`.

- **Before coding:** search `std` first with `pith doc search <query>` and inspect any module's exact signatures with `pith doc --json <file.pith>` (or `pith package context [pkg]` / `pith package inspect [pkg] --api` for dependencies) before hand-rolling helpers. See [Already Exists](#already-exists).
- **No upfront dump:** do NOT bulk-read `docs/` or `std/` upfront. Pull one offline guide on demand via `pith doc <topic>` (run `pith doc` to list topics) or query one module via `pith doc --json <file.pith>`.
- **Inner loop:** edit, then `pith check --json [file]` (JSON array with `code`, `line`, `col`, `message`, `fix`) and `pith test [file] --filter <substr> --json` (JSON Lines; each `test` runs in an isolated forked process).
- **Finish:** `pith fmt --check <file>...`, `pith check --json [file]`, `pith lint --json <file>...` (**warnings exit non-zero**), `pith doc --check <file.pith|file.md>...` (checks `pub` doc comments on `.pith`, type-checks ```` ```pith ```` blocks on `.md`), `pith test [file] --json`, and `pith build [--release]` for binaries.
- **Compiler/repo work:** `pith doc architecture`, `pith doc contributing`, `pith doc ir-contract`. Regenerate `compiler/bootstrap/ir_driver.ir` (`make refresh-bootstrap-seed`) after frontend/emitter edits.

## Write this

| Write | Not |
|---|---|
| 4-space indent; single-`#` comments | tabs (`E243`), `{}` blocks, `//`, `/* */`, `##` |
| `x := 1`, `mut x := 1`, `x = 2`, `(a, b) := pair` | `let x = 1`, `var`, `const`, `let mut` |
| `List[Int]`, `Map[String, Int]`, `fn id[T](x: T) -> T` | `List<Int>`, `fn id<T>(...)` |
| `and`, `or`, `not` | `&&`, `\|\|`, `!cond` |
| `bit_and/or/xor/not/shl/shr` or `std.bits` | `&`, `^`, `<<`, `>>` (`\|` is pipe) |
| `fn label(p: String = "x")` in `impl T:` (implicit `self`) | `fn label(self, ...)` |
| `User(name: "a")` (struct); `f(prefix = "x")` (fn) | `User(name = "a")`, `f(prefix: "x")` |
| `return user` / `return none` for `T?` | `Some(user)`, `null`, `nil` |
| `if let v = o:`, `match o: none => ...`, `o.unwrap_or(d)`, `o?` | `if o == none: return` (doesn't narrow), `o.foo()` |
| `fn f() -> T!` / `T!E`; `fail msg`, `f()!`, `f() catch v`, `catch e:` | `throw`, `try/catch`, `f()?` on `T!` |
| `r.is_ok`, `r.is_err`, `r.ok`, `r.err` (fields) | `r.is_ok()`, `r.ok()` |
| `Role.Admin` / `mod.Role.Admin` in `match` / `if let` | bare `Admin` (`E228`) |
| `"hi {name} {x:.2}"`; literal braces `{{` `}}` or `\{` `\}` | `"$name"`, `f"..."`, `\uXXXX`, `\x41` (`E243`) |
| `xs.len()`, `x.to_string()`, `x.to_float()`, `parse_int(s)!` | `len(xs)`, `str(x)`, `int(s)`, `x as Float` |
| `set.add(v)`; `mut m: Map[String, Int] := {}`; `mut s: Set[Int] := {}` | `set.insert(v)` (`E209`), untyped `{}` for `Set` |
| `list_a == list_b`, `map_a == map_b`, `@derive(Eq, Hash, Debug)` | `==` on plain structs expecting field equality |
| `for item, i in xs:` (value first, index second); `for k, v in m:` | `for i, item in xs:` |
| `for i in 0..n:` / `0..=n:` (zero-alloc counted loop) | `for i in range(0, n):` |
| `xs.get(i)` / `m.get(k)` -> `T?` | `xs[i]` / `m[k]` when miss is expected |
| `ys := xs.sort()` (returns sorted copy); `xs.reverse()` (in-place) | discarding `xs.sort()` (`E322`) |
| `s.split_exact(",")` (keeps empty segments) | `s.split(",")` (drops empty segments) |
| `a.wrapping_add(b)` / `std.bigint` / `std.decimal` | assuming `+ - *` wrap (they trap on overflow) |
| `guard mu:` + `locked mu:` + `holding mu` | unguarded `mut` globals with `spawn` (`E309`) |

**First-try rules:**
- **Shared handles vs value copies:** `struct`, `List`, `Map`, `Set` assign by shared reference; use `.copy()` (shallow) to mutate independently. `Array[T, N]` (numbers/`Bool`/`Array` only) is value-copied and supports `==`, but cannot go in containers, optionals, results, closures, or generics (`E331`).
- **Equality & derives:** `==` and `!=` compare `List`, `Map`, and `Set` by content when elements/values support structural equality (`E217` otherwise). Plain structs and interface values compare by identity. Add `@derive(Eq)` for field equality, `@derive(Eq, Hash)` on immutable structs/enums for `.hash()` and `Map`/`Set` keys, and `@derive(Debug)` for `debug(x)` / `x.debug()` (`@debug(redact)` hides sensitive fields; `SecretBytes` is always redacted).
- **Indexing & traps:** `xs[i]`, `xs[i] = v`, `m[k]`, `.value()` on `none`, `.ok` on error, `.err` on ok, integer overflow, and division by zero always trap (both inside and outside `T!`; isolated per request in servers). Use `.get(...)` across `List`, `Map`, `String`, `Bytes`, and `Array` when absence is expected. `String.index_of(sub)` returns `-1`; `List.index_of(v)` returns `Int?`.
- **Errors & `catch`:** `catch err:` blocks must exit (`return`, `fail`, `break`, `continue`; `E253`). `!` works directly inside `test` blocks.
- **Closures & scope:** closures capture by value; assigning a captured outer local is `E269` (mutate a struct field or collection instead). Wrap multi-line method chains in `(...)`. No UFCS. One `.pith` file = one module; no re-exports; local named like an import alias shadows that module.
- **Strings & escapes:** only `\n \r \t \\ \" \{ \} \0` escapes are valid (`E243`). `String` indexing/len/substring are byte-based (UTF-8 boundary checked); use `std.text` for Unicode characters/graphemes and `Bytes` for binary data.
- **Interfaces:** use `[T: Shape]` for static generics and `Shape` as a value type for heterogeneous collections (`List[Shape]`). Interfaces with type params, generic methods, or associated `type` cannot be value types (`E316`).

## Minimal idiom

```pith
import std.json as json

# Access role for a user.
pub enum Role:
    Admin
    Member(Int)

# Account record with a role.
pub struct User:
    pub name: String
    pub role: Role

impl User:
    # Format a user badge.
    pub fn badge(prefix: String = "u") -> String:
        tag := match self.role:
            Role.Admin => "admin"
            Role.Member(lvl) => "m{lvl}"
        return "{prefix}:{self.name} ({tag})"

guard hits_mu:
    mut hits: Map[String, Int] := {}

fn bump(key: String) holding hits_mu:
    hits[key] = hits.get(key).unwrap_or(0) + 1

# Parse a port string and record the lookup.
pub fn parse_port(raw: String) -> Int!:
    port := parse_int(raw) catch why:
        fail "bad port '{raw}': {why}"
    if port < 1 or port > 65535:
        fail "port out of range: {port}"
    locked hits_mu:
        bump("port")
    return port

test "idiom smoke":
    scope := json.open_scope()
    defer json.close_scope(scope)
    ada := User(name: "ada", role: Role.Member(2))
    assert_eq(ada.badge(prefix = "acct"), "acct:ada (m2)")
    assert_eq(parse_port("8080")!, 8080)
    assert_eq(parse_port("nope") catch 80, 80)
```

## Everyday builtins & `std` signatures

```text
Free builtins (no import):
  print(String) print_err(String) input()->String args()->List[String] env(String)->String env_opt(String)->String?
  parse_int(String)->Int! parse_float(String)->Float! exit(Int) sleep(Int) time()->Int time_nanos()->Int
  abs(Int)->Int min(Int,Int)->Int max(Int,Int)->Int clamp(Int,Int,Int)->Int chr(Int)->String ord(String)->Int
  sqrt/floor/ceil/round(Float)->Float pow(Float,Float)->Float fmt_float(Float,Int)->String
  bit_and/bit_or/bit_xor/bit_shl/bit_shr/bit_rotl32/bit_rotr32/bit_rotl64/bit_rotr64(Int,Int)->Int bit_not(Int)->Int
  assert(Bool) assert_eq(a,b) assert_ne(a,b) skip_test(String) debug(x)->String
  Mutex() WaitGroup() Semaphore(Int) AtomicInt(Int)
String (byte-indexed; interpolation "{expr}" "{val:08.2}"):
  .len()->Int .is_empty()->Bool .trim()->String .to_upper()->String .to_lower()->String .to_string()->String
  .contains(String)->Bool .starts_with(String)->Bool .ends_with(String)->Bool
  .index_of(String)->Int (-1) .last_index_of(String)->Int .index_of_any(String)->Int
  .split(String)->List[String] (drops empty) .split_exact(String)->List[String] (keeps empty)
  .split_once(String)->(String,String)? .strip_prefix(String)->String? .strip_suffix(String)->String?
  .substring(Int,Int)->String .replace(String,String)->String .repeat(Int)->String
  .pad_left(Int,String)->String .pad_right(Int,String)->String .chars()->List[String] .get(Int)->String? .pointer()->Pointer
Bytes & std.bytes:
  .len()->Int .is_empty()->Bool .get(Int)->Int? .slice(Int,Int)->Bytes .concat(Bytes)->Bytes .to_string_utf8()->String! .pointer()->Pointer
  std.bytes: empty() zeros(Int)->Bytes! filled(Int,Int)->Bytes! from_string_utf8(String)->Bytes get(Bytes,Int)->Int eq(Bytes,Bytes)->Bool
             decode_utf8(Bytes)->String!Utf8DecodeError to_string_lossy(Bytes)->String buffer()->ByteBuffer (.write_zeros/.write_filled) array_filled(Int,Int)->ByteArray! (.resize_fill)
List[T] / Map[K,V] / Set[T] / Array[T,N] (Map K & Set T: Int|sized ints|Bool|unit enum|Pointer|String|Bytes|immutable @derive(Eq,Hash) struct/enum):
  List: .len() .is_empty() .push(T) .pop()->T? .get(Int)->T? .first()->T? .last()->T? .contains(T)->Bool
        .index_of(T)->Int? .slice(Int,Int)->List[T] .insert(Int,T) .remove(Int) .extend(List[T]) .clear()
        .reverse() (in-place) .sort()->List[T] (copy; primitives) .copy()->List[T] .join(String)->String (String|Int)
        .map(fn(T)->U)->List[U] .filter(fn(T)->Bool)->List[T] .reduce(U,fn(U,T)->U)->U
  Map:  m[k]=v .insert(K,V) .get(K)->V? .get_or_insert(K,V)->V .pop(K)->V? .take(K)->V .remove(K)
        .contains_key(K)->Bool .keys()->List[K] .values()->List[V] .len() .is_empty() .clear() .copy()
  Set:  .add(T) (NOT .insert) .contains(T)->Bool .remove(T) .len() .is_empty() .clear() .copy()
  Array[T,N]: Array[T,N](val) .len()->Int .get(Int)->T? .to_list()->List[T] (value-copied; == compares elements)
Numbers, T?, T!:
  Int/UInt/Int8..UInt64: .to_string() .to_float() .to_int() .trailing_zeros() .leading_zeros()
                         .wrapping_add/sub/mul(x) .saturating_add/sub/mul(x) .saturating_neg() .checked_add/sub/mul/div/rem(x)->T? .checked_neg()->T?
                         .wrapping_int{8,16,32}() .wrapping_uint{8,16,32,64}() .wrapping_uint()
  Float: .to_string() .to_int() .to_int_checked()->Int? | Bool: .to_string()
  T?: .unwrap_or(T)->T .value()->T (traps on none) | T!/T!E: fields .is_ok .is_err .ok .err; .unwrap_or(T) .or_else(fn(E)->T!E2)
Concurrency (builtins + std.concurrent):
  Channel[T]() / Channel[T](cap): .send(T)->Bool .recv()->T? .try_send(T)->Bool .try_recv()->T? .close()->Bool .is_closed() .len() .cap()
  Task[T]: spawn expr; await task; .is_done()->Bool .detach() | select: v := ch.recv() => ... | timeout ms => ... | default => ...
  Mutex: .lock() .unlock() (prefer guard/locked/holding) | WaitGroup: .add(Int) .done() .wait()
  Semaphore: .acquire() .release() | AtomicInt: .load() .store(Int) .compare_set(Int,Int)->Bool .fetch_add(Int)->Int .fetch_sub(Int)->Int
  std.concurrent: background() with_cancel/with_timeout/with_deadline -> (Context,CancelToken)
                  after(ms)->Channel[Int] ticker(ms)->Ticker (.stop()) group/group_limited await_ctx/send_ctx/recv_ctx gc_collect()
std.fs / std.io / std.env / std.os / std.os.path / std.os.process:
  fs: exists is_dir is_file read->String! read_bytes->Bytes! write/write_atomic(p,s)->Bool! write_bytes/write_bytes_atomic
      append open/create/open_append->FileStream! make_dirs remove/remove_tree rename list read_dir walk info make_temp_dir/file
  io: string_buffer() (.write(s)! .write_line(s)! .string() .close()) memory_writer() buffered_reader/writer buffered_bytes_reader/writer
  env: get(k)->String? get_args()->List[String] str_or/int_or/float_or/bool_or(k,fb)
  os: cwd() chdir(d) platform() arch() temp_dir() home_dir() get_env/set_env/unset_env which(prog)
  path: join(a,b) join_all(xs) clean dir base ext stem rel | process: command(prog).args(xs).cwd(d).env(k,v) -> .run()/.output()/.output_checked()/.text_trimmed()/.start()
std.json (decode[T]/decode_text[T]/decode_file[T]/encode_value[T] support structs, unit & payload enums, top-level List[T]/Map[String,T], sized ints, List[T?], Map[String,T?], and @json(rename, skip, omit_empty, deny_unknown, tag, content)):
  decode[T](Bytes)->T!JsonDecodeError decode_text[T](String)->T!JsonDecodeError encode_value[T](T)->String!
  DOM (task-local): scope := json.open_scope(); defer json.close_scope(scope); parse(String)->Int parse_bytes(Bytes)->Int
                    object_get_{string,int,float,bool,array,object} object_require_* array_len/array_get make_object/object_set/make_array/array_push encode(Int)->String
std.web / std.net.http / std.db.{postgres,mysql} / std.time / std.testing:
  web: new() (.get/.post/... .use .listen(host,port)! .listen_tls(...) .listen_h2c(...)) parse[T](req)
       Request: .param(k) .query(k) .query_or(k,fb) .header(k) .body() .method() .path()
  http: text/json/html(status,body)->HttpResponse client() get_request/post_request/get_https_request (always set a timeout!)
  db: postgres.open(url)!/mysql.open(url)! -> .query(sql,params)! .exec(sql,params)! .begin()! (errdefer tx.rollback(); tx.commit()!)
  time: now() unix() mono_nanos() mono_millis() delay(ms) format_now()
  testing: case(label,val) each(rows,fn) check assert_contains assert_eq_text with_temp_dir(prefix,fn) bench/bench_with/keep (PITH_TEST_TIMINGS=1)
C FFI (extern "c" + std.c):
  extern "c": [blocking] fn name(args...) -> Ret; unsafe expr / unsafe: block; Pointer(0) .load[T](off) .store[T](v,off) .offset(n) .is_null()
  std.c: buffer(n)! (.pointer() .text()! .bytes(n)!) text(p)! copy_bytes(p,n) text_list(xs)! errno() error_text(code)
```

## Already Exists

143 pure-Pith `std` modules (crypto primitives via `ring`, zstd via `libzstd`). Run `pith doc search <kw>` or `pith doc --json std/<mod>.pith` before implementing any of these:

- **Core, text & math:** `std.strings`, `std.text` (`scanner`, `graphemes`, `width`, `utf16`), `std.bytes`, `std.bits`, `std.binary`, `std.fmt`, `std.collections` (`OrderedMap`, `SortedMap`, `Deque`, `lists_equal`, `sets_equal`, `sort_by_key`, `sorted_by`, `group_by`, `index_by`, `find`, `any`, `all`, `flat_map`, `partition`), `std.algo` (string-key sort), `std.iter`, `std.math` (`simd`), `std.bigint`, `std.decimal`, `std.rand`, `std.uuid`, `std.regex` (linear-time Pike VM; no lookaround/backrefs/lazy), `std.glob`, `std.intl`, `std.data.table`
- **Formats & markup:** `std.json`, `std.toml` (no dates/times), `std.yaml`, `std.xml`, `std.csv`, `std.protobuf`, `std.encoding` (base64/hex/url), `std.html`, `std.markdown` (`terminal`), `std.template`, `std.config`
- **Compression & archives:** `std.compress.{gzip,zlib,deflate,inflate,zstd}`, `std.archive.{tar,zip}`, `std.checksum`
- **OS, I/O & time:** `std.fs`, `std.io`, `std.os` (`path`, `process`, `certs`), `std.env`, `std.args`, `std.cli`, `std.signal`, `std.shutdown`, `std.time`, `std.datetime`, `std.c`
- **Networking & web:** `std.net.{tcp,udp,unix,dns,tls,url,http,http2,websocket,sse,grpc,socks5}`, `std.web` (`auth`, `cors`, `csrf`, `session`, `pages`)
- **Databases:** `std.db` (`postgres`, `mysql`), `std.sql`, `std.postgres`, `std.mysql`, `std.redis`
- **Crypto & auth:** `std.crypto` (`aead`, `argon2`, `blake2b`, `ecdh`, `hmac`, `jwks`, `jwt`, `kdf`, `oauth2`, `password`, `random`, `secret`, `signature`, `subtle`, `x509`), `std.hash`
- **Concurrency, resilience & observability:** `std.concurrent`, `std.resilience` (retry, rate limiter, circuit breaker), `std.log`, `std.metrics`, `std.prometheus`, `std.trace`, `std.otlp`, `std.obs`, `std.debug` (`backtrace()`, `runtime_memory_stats()`, `alloc_sites_report()`)
- **Terminal & tooling:** `std.term` (`ansi`, `style`, `input`, `tty`, `session`, `ui`, `app`), `std.diagnostic`, `std.lsp.{protocol,transport}`, `std.pith.{lexer,highlight}`, `std.testing`

## Memory, Concurrency & Safety

- **ARC & cycles:** reference counts are inserted by the compiler. Break struct or callback cycles with `weak` fields (`weak parent: Node?`; `E249`) or `weak name := expr` locals (`E261`). `pith lint` catches cross-module struct cycles and closure-capture cycles (`E306`). Opt-in cycle collector: `PITH_CYCLE_GC=1` + `std.concurrent.gc_collect()` (skips structs with `Drop`).
- **Destructors & `defer`:** `impl Drop for T:` runs `fn drop()` when the last count drops (same-module struct only; no escaping `self` `E318`; cannot call `.drop()` directly `E320`). Std files/sockets/TLS/HTTP/WS/DB handles have `Drop` backstops, but still `defer r.close()` for clean shutdown/flushes and `errdefer` for error-only rollback. Always close by hand: `json`/`toml`/`yaml` parser scopes (`E307`, auto-reclaimed on trap when isolated), `http2.Client`, `TcpStream`, `concurrent.Ticker`, `CancelToken`, `term.session.Terminal`.
- **Sharing & `guard`:** compiler rejects passing a still-used mutable collection/struct into `spawn` or `ch.send` (`E248`; transfer at last use or `.copy()`). In programs that `spawn`, mutable module globals holding buffers/structs must live in `guard mu:` or `threadlocal mut` (`E309`). Guarded data requires `locked mu:` or `fn f() holding mu:` (`E271`), cannot escape the lock without `.copy()` or swap (`E276`), and read-only struct fields use `frozen`. `pith lint` flags blocking under locks (`E310`), lock-order inversions (`E311`), and reentrant locks (`E312`).
- **Isolation & stacks:** HTTP/WebSocket/gRPC handlers (and child tasks or `std.concurrent.Group` work spawned inside them) isolate runtime traps including runtime allocation failures and Pith-code stack overflows (returning 500/`INTERNAL`; held mutexes, `std.db.{postgres,mysql}` pins, and `json`/`toml`/`yaml` scopes clean up automatically, while general `defer`s in the crashed handler do not run). Task stacks are fixed at 1 MiB (`PITH_GREEN_STACK_KB`). Two `select`s cannot rendezvous on an unbuffered channel: give it capacity `1` or use plain `send`/`recv` on one side.

## Packages & Projects

- `pith new <name>` creates `pith.toml`, `lib.pith`, `Makefile`, `AGENTS.md`. Inside a package directory, `pith check`, `build`, `run`, and `test` default to `pith.toml`'s `root` (`lib.pith` unless changed, e.g. `root = "main.pith"`).
- No central registry: dependencies are `path`, `git` (`version` MVS lowest matching tag, `tag`, `branch`, `rev`, `subdir`), or HTTPS tarball `url` in `pith.toml`, pinned by SHA-256 hash in `pith.lock`. Only direct dependencies in your `pith.toml` can be imported (`E247`). Use `[overrides]` to replace a transitive dependency.
- Use `--frozen` / `PITH_FROZEN=1` and `--offline` / `PITH_OFFLINE=1` (with `pith package vendor`) in CI.

## The CLI

| Task | Command |
|---|---|
| Type check | `pith check [--json] [file.pith]` (defaults to `pith.toml` root) |
| Lint | `pith lint [--json] <file.pith>...` (`E300`–`E312`, `E270`; **warnings exit 1**) |
| Format | `pith fmt [--check] <file.pith>...` |
| Docs & doc checks | `pith doc [--json] <file.pith>` / `pith doc --check <file.pith\|file.md>...` / `pith doc <topic\|file.md>` / `pith doc search <query>` |
| Test | `pith test [file.pith] [--filter <substr>] [--tag <t>] [--exclude-tag <t>] [--json] [--release]` |
| Build & run | `pith build [file.pith] [-o <out>] [--release] [-g\|--debug]` / `pith run [file.pith] [--release]` |
| Packages | `pith package <check\|build\|run\|test\|lint\|doc\|deps\|add\|remove\|lock\|update\|fetch\|vendor\|install\|inspect\|context>` (`[--frozen] [--offline]`) |
| Scaffold / debug | `pith new <name>` / `pith lsp` / `pith lex <file>` / `pith parse <file>` / `pith version` |

**JSON & doc-check contracts:**
- `pith check --json` / `pith lint --json`: JSON array `[{"file","severity","code","message","line","col","fix"}]`. Exits 1 on errors (`check`) or any diagnostic (`lint`).
- `pith doc --json <file.pith>`: `{"module","description","items":[{"name","kind","signature","doc"}]}` (covers `pub fn`/`unsafe fn`/`struct`/`enum`/`interface` and methods of `pub` types).
- `pith doc --check <file.pith>`: fails if any `pub` item lacks a `#` doc comment on the line directly above it.
- `pith doc --check <file.md>`: type-checks every ```` ```pith ```` block in Markdown; mark intentional non-compiling snippets ```` ```pith no-check ````.
- `pith test --json`: JSON Lines — `{"type":"test"|"case"|"summary", ...}` (`outcome`: `passed|failed|skipped|filtered`, `position` for built-in assertions). Also configurable via `PITH_TEST_{JSON,FILTER,TAGS,EXCLUDE_TAGS}`.

**Key env vars:** `PITH_BACKEND=llvm` (same as `--release`, needs LLVM 19+), `PITH_OBJECT_CACHE=off` (release object cache is on by default), `PITH_DEBUG_INFO=1` (same as `-g` / `--debug`), `PITH_CPU=native`, `PITH_HASH_SEED=<n>` (deterministic map/set iteration order), `PITH_BACKTRACE=0|full`, `PITH_TEST_TIMINGS=1`, `PITH_FROZEN=1`, `PITH_OFFLINE=1`, `PITH_GREEN=0` (OS threads), `PITH_CYCLE_GC=1`, `PITH_HOME`.

## Install

Prebuilt toolchains (Linux & macOS, `x86_64` & `arm64`; requires system `cc`):

```sh
curl -fsSL https://pithlang.org/install.sh | sh
```

Installs to `~/.pith` (`PITH_HOME` to override, `PITH_VERSION=v0.2.21` to pin, `PITH_VERIFY_ATTESTATION=1` to verify GitHub Artifact Attestations with `gh`). From source (requires Rust/Cargo + `cc`): `cargo build --release && ./target/release/pith run examples/hello.pith`.

## Where to read next

| Need | Command / Path |
|---|---|
| Offline topic guide | `pith doc <topic>` (`pith doc` lists all guides: `idiomatic_pith`, `STYLE`, `errors`, `limitations`, `derives`, `json`, `ownership`, `defer`, `concurrency`, `guarded_locking`, `arrays`, `interface_values`, `c`, `numbers`, `testing`, `packages`, `web`, `db`, `tls`, `grpc`, `auth`, `oauth2`, `telemetry`, `resilience`, `tui`, `markdown`, `xml`, `yaml`) |
| Search `std` APIs | `pith doc search <query>` or `pith doc --json std/<module>.pith` |
| Inspect a package / dep | `pith package context [pkg]` or `pith package inspect [pkg] [--api\|--files]` |
| Error code details | `pith doc errors` (grep `### E<nnn>`) |
| Full grammar / book | `docs/grammar.ebnf`, `docs/book/README.md`, `docs/book/rough-edges.md` |
| Working programs | `examples/` (focused features), `tools/` (real apps: sitegen, logscan, apic, protogen, docsite) |
| Compiler internals | `pith doc architecture`, `pith doc contributing`, `pith doc ir-contract` |
