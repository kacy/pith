# Limitations

Pith isn't finished. This page lists what doesn't work yet, or works with a catch, so
you can plan around it.

If something here works for you, the page is out of date, and a fix is welcome. For a
gentler tour of the ones you're likely to meet first, read [Rough
edges](book/rough-edges.md).

## Language

- **A variant pattern must be qualified**. Write `Color.Red`, or `colors.Color.Red` for
  an enum from another module. A bare name in a pattern matches every value, so `Red` on
  its own is an error (E228). `==` on two enums compares the variant and its payloads by
  content. For a struct payload, `==` uses structural equality when the struct has
  `@derive(Eq)` and identity otherwise; interface values compare by identity.
- **Struct equality, hashing, and debug formatting are opt-in via `@derive`**. `==` and
  `!=` compare `List`, `Map`, and `Set` by content whenever their element or value types
  support structural equality (otherwise E217). On structs without `@derive(Eq)`, `==`
  compares reference identity so existing handle checks stay valid. Add `@derive(Eq)` for
  field-by-field equality (with a depth cap to stop cyclic graphs), `@derive(Eq, Hash)`
  on deeply immutable structs or payload-carrying enums to enable `.hash()` and use them
  as `Map` keys or `Set` elements, and `@derive(Debug)` for `debug(x)` / `x.debug()`
  (depth-capped at 64 levels, with `SecretBytes` and `@debug(redact)` fields redacted).
- **Range patterns take integer literals or compile-time integer constants**. `0..=9`,
  `0..10`, `-5..=-1`, `LO..=HI`, `-LO..=-HI`, `mod.LO..=mod.HI`, and immutable constant
  integer locals all work on an integer, with `|` and guards. A mutable or non-constant
  variable, a parameter, or a `Float` subject is an error (E228), and a `Float` range
  literal is a parse error (E240). For a limit you only know at run time, use a guard:
  `n if n < limit => ...`.
- **`while let` is a statement**. `if let` can also be an expression, if it has an
  `else`. Both take a variant pattern, a struct pattern or a name for an optional's
  value. A literal, as in `if let 3 = f():`, is E245. For an optional enum or struct,
  `if let Shape.Circle(r) = maybe_shape:` looks inside the optional for you, and so does
  `match`, which needs a `none` arm.
- **A struct pattern takes no lock**. It can't read a field declared in a `guard` block
  (E271) or a `weak` field (E228). Read the field first, and match its value.
- **An unannotated `none` takes its type from the first assignment**. After
  `mut x := none` and `x = 5`, `x` is an `Int?`, and `x = "s"` is an error. If the first
  assignment is far away, write the type yourself.
- **Where a plain value does not widen into an optional**. You can use `3` nearly
  anywhere an `Int?` is expected, with two exceptions:
  - `<`, `>` and the other ordering operators: `o < 5` on an `Int?` is E217. `==` and
    `!=` are fine, and `o == 5` is true only when `o` holds `5`.
  - A set element or a map key can't be an optional at all.
- **`Optional` (`T?`) and `Result` (`T!`) never silently auto-unwrap**. Calling a method
  on one is E209, and indexing one is E217. Take the value out first with `if let`,
  `match`, `!` or `unwrap_or`.
- **An array holds numbers, and few things hold an array**. The elements of an
  `Array[T, N]` are numbers, `Bool` or other arrays, and `N` is a number that you write
  out. A list, an optional, a tuple, an enum variant, a closure and a type parameter can't
  have one (E331). Put the array in a struct, or make a list with `to_list()`. [Arrays of a
  fixed length](arrays.md#where-an-array-cant-go) has the full list.
- **Set elements and map keys must be hashable and immutable**. Supported key types are
  integers, `Bool`, payload-free enums, `Pointer`, `String`, `Bytes`, and deeply
  immutable structs or payload-carrying enums with `@derive(Eq, Hash)`. Any other type is
  E254, including `Float`, mutable structs, structs without `@derive(Eq, Hash)`, tuples,
  lists, maps, sets, and optionals. For ordered maps or arbitrary key types with a custom
  comparator, use `SortedMap` (or `OrderedMap` for insertion order) in `std.collections`.
  A map's values can be any type, optionals too.
- **Maps and sets have no order**. `keys()` and a `for` loop can give a different order
  on every run, so sort when it matters. To repeat a run's order while you debug, set
  `PITH_HASH_SEED` to a number.
- **Indexing and unwrap traps always stop the task or request**. A list or `Bytes` index
  out of range, a missing map key, `.value()` on `none`, `.ok` of a failed result, `.err`
  of an ok result, division by zero, and integer overflow always print
  `pith runtime error: ...` and stop, both inside and outside `T!` functions. When
  absence is expected, use `.get(...)`, which returns `T?` across `List`, `Map`,
  `String`, `Bytes`, and `Array[T, N]`.

  In an HTTP, WebSocket or gRPC handler, a crash like these (including stack overflows in
  compiled Pith code and runtime allocation failures) ends only that request, and the
  server keeps going. The client gets a 500, or `INTERNAL` from gRPC, or a closed
  connection. Tasks spawned by the handler (including `std.concurrent.Group` tasks) inherit
  that isolation, locks, pinned `std.db.postgres`/`std.db.mysql` pool connections, and
  `std.json`/`std.toml`/`std.yaml` parser scopes are cleaned up, and `std.web` middleware
  sees the 500 response. General `defer` lines and handler-local allocations are still
  skipped. A crash in `main` or an unisolated task still stops the program, as does a
  stack overflow inside native Rust or C library frames or an internal safety abort.
  [Failure isolation](failure_isolation.md) has the details.
- **A local spelled like an import alias hides the module in its scope**. After
  `import std.text as text`, a parameter called `text` is the parameter, so `text.len()`
  is its length. A module global with that name doesn't hide it. There's one odd case: a
  call with written type arguments on such a local, as in `text.describe[Int](v)`, is
  read as an index. Give the local another name.
- **Interface values have no downcasts or equality**. Once a struct is an interface
  value, you can't ask which struct it was or get it back, and `==` compares identity.
  An interface with type parameters, associated types or generic methods can't be used
  as a value type (E316). [Interface values](interface_values.md) has more.
- **Method syntax never reaches a free function**. `n.double()` doesn't find your
  `fn double(n: Int)`. On a number or a string, only the built-in methods work.
- **Where clauses attach to functions and methods only**. On a struct, an interface or
  an `impl`, put the bound inline, as in `[T: Display]`. A method's `where` can only
  name the method's own type parameters (E264).
- **An index into a field of closures can read as type arguments**. `t.items[MAX](y)` is
  an error (E209) when the index is an all-capitals constant or looks like a type name.
  Add parentheses: `(t.items[MAX])(y)`.
- **Unannotated payload-free generic enum variants**. `b := Opt.Nothing` doesn't say
  which `Opt` you mean, so it's E262. Write `Opt[Int].Nothing`, or give `b` a type. When
  the variant holds a value, or goes somewhere that already has a type, Pith works it
  out.
- **A generic body is checked only at the types the program uses**. A mistake that only
  matters for `String` shows up when somebody calls the function with a `String`. The
  error names the type, as in `bad[String]`.
- **C calls have gaps**. You can't call a function pointer that C gives you, or declare a
  `union` or a packed struct. [Call a C library](c.md) has the details.
- **Destructor limits**. The experimental cycle collector skips any loop that reaches a
  struct with a `Drop`, so that loop leaks. [Memory and ownership](ownership.md)
  explains how to break it.

## Standard library

- **TLS 1.2 is a fallback**. Clients and servers use TLS 1.3 when they can, and
  otherwise 1.2 with ECDHE and AEAD cipher suites only. Anything older is refused.
  `require_tls13()` turns 1.2 off. Over 1.2, client certificates work, and session
  resumption and renegotiation don't.
- **A destructor is a backstop for `close()`**. Files, processes, readers, writers,
  buffers, TLS and HTTP connections, gRPC streams, WebSockets and database handles close
  themselves when nothing holds them. They do it quietly: a TLS connection or a
  WebSocket sends no goodbye, a buffered writer drops what you didn't `flush()`, and a
  `std.db` transaction is rolled back. An open HTTP/2 or gRPC stream is reset only if
  there's room to send it. Call `close()` when the other side should see a clean end. A
  few types you always close yourself: `http2.Client`, `term.session.Terminal`,
  `TcpStream`, parser scopes (reclaimed automatically on a trap inside isolated handlers,
  but closed manually on normal paths), `concurrent.Ticker` and `CancelToken`. For a
  `concurrent.Group`, call `wait()` or `cancel()` (`Drop` only closes its internal watch
  channel). `pith lint` warns about unclosed parser scopes (E307).
- **Benchmarks are library helpers, not a dedicated syntax**. `pith test` supports
  filtering, tags, skipping, JSON output, and per-test durations with `PITH_TEST_TIMINGS=1`.
  For micro-benchmarks, use `bench`, `bench_with`, and `keep` from `std.testing`.
- **A `json.parse` handle belongs to the task that parsed it**. In another task it reads
  as invalid: `type_of` gives `"invalid"` and the getters give empty values. Pass the
  text, or a struct from `json.decode[T]`, to the other task.
- **`json.decode[T]` and `json.encode_value` cover structs, enums, lists, and maps**.
  Top-level targets can be a struct, an enum (unit or payload-carrying), `List[T]`, or
  `Map[String, T]`. Struct fields must be public (or marked `@json(skip)`), and can hold
  `Int`, sized integers (`Int8`..`Int64`, `UInt`, `UInt8`..`UInt64`), `String`, `Bool`,
  `Float`, unit or payload-carrying enums, optionals of those, other structs,
  `List[T]` / `List[T?]`, or `Map[String, T]` / `Map[String, T?]`. Structs and fields
  support `@json(rename = "...")`, `@json(skip)`, `@json(omit_empty)`, and
  `@json(deny_unknown)`. Enums default to external tagging and support
  `@json(tag = "...")` (internal tagging for struct or unit variants),
  `@json(tag = "...", content = "...")` (adjacent tagging), and variant
  `@json(rename = "...")`. A struct or enum can hold itself through an optional, a list,
  a map, or a finite base variant. Everything else is E219: tuples, sets, maps with
  non-`String` keys, nested optionals (`T??`), unskipped private or weak fields,
  unskipped guarded fields, and bare top-level scalars. Read and build those with
  `json.parse` and `json.make_object`.
- **Some values change between `json.encode_value` and `json.decode`**. `NaN` and the
  infinities are written as `null`. A `none` is written as `null` too, and a field with a
  default reads that as its default, so a `limit: Int? = 5` that was `none` comes back
  as 5. You can write 256 levels of nesting, but a document with 128 or more is refused
  when it's read.
- **TOML, YAML and config decode targets are narrower than JSON**. `toml.decode` and
  `yaml.decode` accept structs with `String`, `Int`, `Float`, `Bool`, nested structs,
  `List[T]`, `List[T?]`, `Map[String, T]`, `Map[String, T?]`, and `T?` fields (not sized
  integers, enums, or top-level lists/maps). `config.decode` accepts the same fields except
  that lists hold scalar elements (`String`, `Int`, `Float`, `Bool`) only and map values
  are non-optional. Read other shapes from the parsed document.
- **TOML has no dates or times**. `std.toml` reads the rest of TOML v1.0. A document
  with a date or a time in it is an error, so put the value in quotes. An integer has to
  fit an `Int`. A value more than 128 levels deep is refused. Each table in a
  header or a dotted key is a level.
- **Plaintext HTTP/2 needs its own listener**. `web.listen_tls` speaks HTTP/2 or
  HTTP/1.1, whichever the client asks for. Without TLS, call `listen_h2c` for HTTP/2.
  `std.net.http` on its own is HTTP/1.1.
- **Regex is deliberately small**. `std.regex` has literals, `.`, classes, `\d \w \s`
  and their opposites, `* + ?`, counted repeats up to 1000, alternation, groups with or
  without capture, and `^ $`. Matching takes time in proportion to the text, whatever
  the pattern. Lazy and possessive repeats, backreferences, lookaround, atomic and named
  groups, inline flags, `\b`, POSIX classes and other escaped letters are errors that
  name the feature. `.` matches one byte and not one character, though a match never
  cuts a character in half. `a{,2}` is literal text, and an empty match right after
  another match is skipped, both as in Go.
- **Gzip compresses with fixed Huffman codes only**. It reads any gzip or zlib data.
  What it writes is valid, and a few percent bigger than it could be.
- **`os.set_env` does not reach C code**. Your Pith code and the programs you start see
  the change. C libraries in the same process don't, so setting `RES_OPTIONS` this way
  never reaches the DNS resolver. Set such variables before the program starts.
- **`metrics.reset()` orphans live instruments**. A counter you got before the reset
  keeps counting where nothing reads it. Get a new one after.
- **The TLS root bundle cache holds eight bundles**. A program that trusts more than
  eight different CA bundles still works, but reads the extra ones again for each
  config. Bundles stay cached until the program ends.

## Tooling

- **The language server caches import closures and stable prefixes**. `pith lsp` uses
  incremental document sync, a per-module parsed AST cache, up to eight full closure
  entries, and stable-prefix checkpoints so editing an imported module skips re-checking
  unchanged modules ahead of it in topological order. Modules downstream of the changed
  import still check together. [The language server](lsp.md) lists what else to expect.
- **No central package registry (by design)**. A package is a local directory, a Git
  repository or an HTTPS archive, and `pith.lock` holds its hash. There's no index to
  search. [Packages](packages.md) shows how to add one.
- **DWARF debug info is LLVM-only**. Pass `--release -g` (or `PITH_DEBUG_INFO=1`) for
  DWARF line tables, `DISubprogram`, and parameter/local debug info usable in `gdb` and
  `lldb`, alongside Pith's runtime stack traces and `std.debug.backtrace()`. Cranelift
  builds with `-g` keep `.symtab` symbols without DWARF sections.

## Memory

- **An unmarked strong reference cycle leaks**. If values point at each other, their
  memory is never freed. Break the loop with a `weak` field, or with a weak name in a
  closure, as [Memory and ownership](ownership.md) shows. `pith lint` finds strong struct
  cycles across modules and closure-capture cycles stored on struct handles (E306). An
  experimental cycle collector runs with `PITH_CYCLE_GC=1`, and
  `std.concurrent.gc_collect()` starts it by hand.
- **Channels allocate their buffer eagerly**. A channel takes 192 bytes plus 16
  for each slot (1 slot for an unbuffered channel, and at least 2 slots rounded up to a
  power of two for a buffered channel), for as long as it lives.

## Concurrency

- **The green backend is the default on Linux, macOS, and BSDs**. There, many tasks
  share a few threads. `PITH_GREEN=0` gives each task a thread of its own, which is also
  what other platforms do. `PITH_GREEN=1` turns sharing on there, but a task that waits
  on a socket then holds up every task on its thread.
- **A call with no yield point holds its worker**. Sockets, DNS, file reads and writes,
  child processes, sleeps, Argon2id and loading the system's CA certificates all let
  other tasks run while they wait. The quick file calls don't: `exists`, `size`,
  `rename`, `mkdir` and removing one file. On a slow network drive, they hold up the
  other tasks on that thread. A file read or write costs a little more from a task than
  from `main`.
- **A green task's stack does not grow**. It's 1 MiB, or what you set in
  `PITH_GREEN_STACK_KB`. Recursion that needs more stops the program with a stack
  overflow (exit status 2) in unisolated tasks, or fails only that request (`500` /
  `INTERNAL`) when the fault occurs in compiled Pith code inside an isolated server
  handler or isolated child task on Linux and macOS (x86-64 and ARM64).
- **Preemption costs a check per loop back-edge**. That check is what keeps a busy loop
  from starving the other tasks on its thread. Building with `PITH_GREEN_PREEMPT=0`
  removes it, and the guarantee with it.
- **A call through a function value is followed to every closure**. The sharing rules
  (E248, E276) can't tell which closure you're calling, so they assume it could be any
  of them. An argument you pass that way may count as kept when it isn't. Copy it first
  if you get an error you don't expect.
- **The sharing rules track local resets, not general flow**. After you hand a value
  to a task or lock, resetting the local to a fresh value on every path before the next
  read (such as `out.send(batch); batch = []` in a loop, or `full := batch; batch = [];
  out.send(full)`) and exiting a loop with `return` or `break` are tracked. Reading an
  unguarded, never-reassigned scalar, `String`, or `Bytes` field of a concrete struct
  after handing it over is also allowed. Other uses later in the function still count as
  aliasing the old value, and mutating a local anywhere in the function counts as
  changing it. Reorder the code or read what you need before the handoff when that
  happens.

## Related reading

- [Rough edges](book/rough-edges.md): the short version, from the book.
- [Compiler errors](errors.md): every code on this page, with a fix.
