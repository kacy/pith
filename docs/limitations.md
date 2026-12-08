# Limitations

Pith is self-hosting and runs real programs, but it is not finished. This page
lists what does not work yet, or works with a catch, so you can plan around it.
Open defects carry their issue number. If something here now works, the page is
out of date, and a fix to it is welcome.

## Language

- **A variant pattern must be qualified**. Write `Color.Red`, not `Red`, or
  `colors.Color.Red` for an enum another module declares. A bare
  name in a pattern is a binding that matches every value, so one that names a
  variant of the matched enum is rejected (E228). `==` and `!=` on enums
  with payloads compare tags and then payloads structurally, comparing `String`,
  `Bytes`, `Float`, nested and generic enums, optionals, tuples, results,
  lists, sets, and maps by content; only structs (and interface values) compare
  by identity: `Box.Holds(P(1)) == Box.Holds(P(1))` is false.
- **`==` is refused on lists, maps and sets**. It would compare the
  handles, so the checker reports E217 instead. Use `lists_equal` or
  `sets_equal` from `std.collections`, or compare a map's length and look up
  each key. `==` on structs still compares identity.
- **Range patterns take integer literals or compile-time integer constants**.
  `0..=9 => ...`, `0..10 => ...`, `-5..=-1 => ...`, `LO..=HI => ...`,
  `-LO..=-HI => ...`, and `mod.LO..=mod.HI => ...` work on integer subjects,
  with or-patterns and guards. Mutable bindings, parameters, and non-constant
  expressions are rejected (E228), and a `Float` subject is E228. Use a guard
  for runtime bounds: `n if n < limit => ...`.
- **`while let` is a statement**. `if let` works as both a statement and an
  expression (with `elif let`, mixed `if`/`elif let` chains, and a mandatory
  `else` branch), while `while let` is statement-only. In both forms, the let
  position takes a variant pattern or an optional binding only; a literal
  (`if let 3 = f():`) is E245. A variant pattern on an optional enum matches
  the payload in both `if let` (`if let Shape.Circle(r) = maybe_shape:`) and
  `match` (alongside a `none` arm for exhaustiveness).
- **An unannotated `none` takes its type from the first assignment**.
  `mut x := none` followed by `x = 5` makes `x` an `Int?`, and a later
  `x = "s"` is rejected. Annotate the binding when the first assignment is far
  from the declaration.
- **Where a plain value does not widen into an optional**. `3` is accepted
  wherever an `Int?` is expected (bindings, returns, arguments, fields, container
  stores and literals, variant payloads, generic parameters, arrow-bodied
  lambdas with a declared optional return), with two exceptions:
  - Ordering operators: `o < 5` on an `Int?` is E217. `==` and `!=` do widen;
    `o == 5` is true only when `o` holds `5`.
  - A set element or a map key. See the next entry.
- **`Optional` (`T?`) and `Result` (`T!`) never silently auto-unwrap**. Calling
  an inner type's method directly on an `Optional` or `Result` without
  unwrapping is rejected with E209, and indexing one directly is rejected with
  E217. Unwrap first with `if let`, `match`, `!`, or `unwrap_or`.
- **Set elements and map keys must be ints, strings or bytes**. `Set[T]` and
  `Map[K, V]` hash those three kinds only, and any other element or key type
  (an optional, `Float`, `Bool`, a struct, an enum, a tuple, a container, a
  function value) is rejected with E254. Key by a string, integer or bytes
  encoding of the value instead. Bytes keys hash and compare by content. An
  optional map *value* is allowed.
- **Some runtime errors stop the process**. `xs[i]` and `xs[i] = v` out of
  range, `m[k]` on a missing key and `.value()` on a `none` print
  `pith runtime error: ...` and exit, except inside a `T!` or `T!String`
  function, where they propagate as an error. Division by zero and integer
  overflow exit in either case.
  `xs.get(i)` and `m.get(k)` return an optional, and `if let`, `match` and
  `unwrap_or` handle a `none` without stopping.

  Inside an HTTP handler (std.net.http, std.web, the HTTP/2 server), a streamed
  response producer, a connection takeover (such as a WebSocket loop), a TLS
  handshake callback, or a gRPC method, the same errors fail only that request
  or connection. The client gets a 500, or gRPC status `INTERNAL`, or a closed
  stream/connection, the message goes to stderr with context, and the server
  keeps serving. What the failed frame held is not freed and its `defer` blocks
  do not run, though a `Mutex` it held is unlocked (and `std.web`'s `observe`
  and `circuit` middlewares isolate traps internally). An error in main or in
  any other task, a stack overflow and a failed allocation still stop the
  process. docs/failure_isolation.md has the details.
- **A local that shadows a module global takes the name for the whole
  function**. Nested blocks (`:=`, `match`, `if let`, `while let`, `select`,
  `catch`, `for`, and closures) may shadow enclosing locals cleanly with
  independent lexical slots. A local that shadows a module global still takes
  the name for the whole function: the global is unreachable from that
  function, except on either side of a `for` loop whose variable shadows it.
  Reading the global and then binding a local of the same name in one function
  is E266. `pith lint` reports the shadowing as E308.
- **A local spelled like an import alias hides the module in its scope**. With
  `import std.text as text`, a parameter, local, loop variable, payload binding
  or closure parameter named `text` is that value wherever it is in scope, as a
  receiver too: `text.len()` is the String method. The module is reachable
  again outside that scope, and a module global spelled like an alias does not
  hide it. The parser still reads one spelling by name: a call with written
  type arguments, `text.describe[Int](v)`, on a local spelled like an alias
  parses as an index followed by a call, so bind the method's receiver under
  another name first.
- **Same-named types in different modules**. Two modules can each declare a
  struct or enum, plain or generic, with the same name, and each value
  dispatches to its own module's methods. A second impl block that declares a
  method the struct already has is E263 (an interface impl may repeat an
  inherent method of the same name, as std/io does).
- **Interface values have no downcasts or equality**. A value of an
  interface type cannot be tested for or converted back to its concrete type,
  and `==` on two of them compares identity. An interface with type
  parameters or associated types, or with a method that has type parameters,
  cannot be a value type (E316). Generic structs can implement an interface
  with either `impl Shape for Box[T]:` or `impl Shape for Box:` and convert to
  interface values. See docs/interface_values.md.
- **Method syntax never reaches a free function**. There is no UFCS. A
  primitive receiver resolves builtins only, so `(1.5).to_int()` is the
  `Float` builtin even when a free `fn to_int` exists.
- **Where clauses attach to functions and methods only**. Struct, interface
  and impl headers take inline bounds (`[T: Display]`), and a method's `where`
  clause may name only the method's own type parameters, not the owner's
  (E264).
- **An index into a field of closures can read as type arguments**.
  `t.items[MAX](y)`, with `MAX` a screaming-case constant or a type-shaped name,
  parses as a generic method call, and the checker refuses it with E209. Group
  the index: `(t.items[MAX])(y)`. See docs/generics.md.
- **Unannotated payload-free generic enum variants**. `Chain[Int].Link(...)`
  and `Opt[Int].Nothing` construct explicit instances, and bare variants infer
  their instance from payload arguments, compound payloads, generic function
  arguments, or a typed target (binding, return, argument, assignment, field,
  or list element). A payload-free bare variant bound with no annotation or
  type arguments (`b := Opt.Nothing`) has nothing to infer from and is E262.
- **A generic body is checked only at the types the program uses**. Each
  specialization is type checked against its concrete types, so a body that is
  wrong for some type its bound admits is reported only when a caller reaches
  that type. `pith check` names the specialization (`... in bad[String]`).
- **Destructor limits**. The cycle collector does not collect a garbage cycle
  that runs through or transitively reaches a `Drop` struct, so that cycle
  leaks. See docs/ownership.md.

## Standard library

- **TLS 1.2 is a fallback**. The client and server speak TLS 1.3 and fall back
  to 1.2 with ECDHE and AEAD suites only, refusing anything older.
  `require_tls13()` locks a config to 1.3. The 1.2 path does client
  certificates but no session resumption or renegotiation.
- **A destructor is a backstop for `close()`**. Files, processes, I/O readers,
  writers and buffers, TLS connections and listeners, HTTP and HTTP/2
  connections, HTTP/2 and gRPC streams, WebSocket sessions and database
  connections, transactions and statements release what they hold when their
  last value dies. A destructor does no network I/O, so a TLS connection
  dropped without `close()` sends no close_notify, a dropped WebSocket sends no
  close frame, a buffered writer dropped without `flush()` loses what it held,
  and a dropped `std.db` transaction is rolled back by closing its connection.
  A dropped stream that is still open queues its reset only when the
  connection's send queue has room. Call `close()` where the peer must see a
  clean end. `concurrent.Group` also implements `Drop` to stop its
  parent-context watcher task, though callers still call `wait()` or `cancel()`
  for its spawned tasks. A few types still close by hand: `http2.Client` and
  `term.session.Terminal` (whose own tasks keep them alive), `TcpStream` (a
  view over a socket another value owns), parser scopes
  (`open_scope`/`close_scope`), and `concurrent.Ticker`/`CancelToken`.
  `pith lint` flags a local of a type without a destructor that is never closed
  (E307). docs/destructors_roadmap.md tracks the rest.
- **Testing has no benchmarks**. `pith test` runs `test` blocks with
  `--filter`, `--tag`, `--exclude-tag` and `--json`, and `std/testing` adds
  assertions, fixtures and parameterized cases, but there is no benchmark
  runner.
- **JSON decode targets**. `json.decode[T]` and `json.decode_text[T]` fill a
  struct whose public fields are `Int`, `String`, `Bool`, `Float`, optionals
  of those, nested structs, `List`s and `Map[String, _]`s, nested to any depth.
  Two shapes are refused with E219: a map with a non-`String` key, and a list
  or map whose element is an optional (`List[Int?]`). Reach those documents
  through `json.parse` and the node accessors. Documents whose arrays and
  objects nest 128 levels deep or more are refused on parse, and encoding caps
  nesting at 256 levels (rejecting cyclic DOM graphs instead of overflowing the
  stack). Non-finite floats (`NaN`, `Infinity`, `-Infinity`) encode as `null`,
  and finite floats use shortest round-trip decimal/scientific notation.
- **TOML, YAML and config decode targets are narrower**. `toml.decode`,
  `yaml.decode` and `config.decode` refuse `Float`, `List` and `Map` fields
  (E219). Read those through the parsed document instead.
- **Plaintext HTTP/2 needs its own listener**. `web.listen_tls` negotiates h2
  or HTTP/1.1 over ALPN. Without TLS there is no negotiation, so plaintext
  HTTP/2 means calling `listen_h2c`. `std.net.http` itself is HTTP/1.1.
- **Regex is deliberately small**. `std.regex` covers literals, `.`, classes,
  `\d \w \s` and their negations, greedy `* + ?`, counted repeats `{n}`,
  `{n,}` and `{n,m}` up to 1000, alternation, capturing groups, `(?:...)`
  groups and `^ $`. Matching uses a precompiled DFA (with literal prefilters
  that fall back to the linear unanchored DFA on a step budget, plus one-pass
  capture fast paths) and a Pike VM fallback, and is linear in
  the input; `find_all` and `replace_all` are linear in the input too. Compile refuses
  lazy and possessive quantifiers, backreferences, lookaround, atomic and
  named groups, inline flags, `\b`, POSIX classes and other escaped letters,
  with an error that names the feature. A `{` that does not start a counted
  repeat is a literal, as in Go: `a{,2}` matches the text `a{,2}`. Iteration
  skips an empty match right after a match, as Go does. Matching works on
  bytes, so `.` consumes one byte, not one character. Match and capture
  boundaries commit only at UTF-8 character boundaries (enforced directly on
  `OP_SAVE` in both the Pike VM and the 2-pass checkpointed scan), so a match
  never splits a multi-byte character and search and iteration stay linear in
  time and bounded in memory even on non-ASCII and multi-megabyte inputs.
- **Gzip compresses with fixed Huffman codes only**. It reads any DEFLATE
  stream and writes valid gzip and zlib. Without dynamic Huffman trees, the
  output is a few percent larger than it could be.
- **`os.set_env` does not reach C code**. `os.set_env` and `os.unset_env`
  write an overlay the runtime owns instead of calling libc's `setenv`, which is
  unsafe once threads exist. Pith's reads (`env.get`, `os.get_env`) and spawned
  children see the overlay, but C code inside the process does not:
  `RES_OPTIONS` set from Pith never reaches the resolver. Set such variables in
  the environment the process starts with.
- **`metrics.reset()` orphans live instruments**. An instrument taken before a
  reset keeps writing to a series nothing scrapes. Take a fresh one after the
  reset.
- **The TLS root bundle cache holds eight bundles**. A process that trusts
  more than eight distinct CA bundles keeps working but re-parses the ones past
  the cap on every config, and a cached bundle is never evicted.

## Tooling

- **The language server caches one import closure**. An edit to the open
  document re-checks that document alone, but an edit to an imported module
  re-checks the whole closure, and switching between two open documents misses
  the cache on each switch. References on a common name in a large closure can
  fail to answer (#1071). See docs/lsp.md.
- **A declaration or a statement points at its last token**. An expression,
  type or pattern diagnostic points at where it starts, but one about a
  function or a statement names the line of its last token: a duplicate method
  is reported on the last line of its body.
- **No central package registry (by design)**. Packages are decentralized and
  fetched directly from local `path`, `git` repositories (with SemVer version
  ranges resolved via Go-style MVS, plus `branch`, `tag`, `rev`, and monorepo
  `subdir`), or HTTPS tarball `url` archives verified by normalized SHA-256
  directory hashes in `pith.lock` (see `docs/packages.md`). There is no central
  index or registry server.
- **No interactive debugger**. Runtime errors, integer overflows, stack
  overflows, and isolated server handler failures print native stack traces
  with function names and `file:line` locations (`PITH_BACKTRACE=0` disables
  them, `PITH_BACKTRACE=full` walks past `isolate_call` boundaries, and
  `std.debug.backtrace()` captures the current stack). There is no DWARF debug
  output or step-through debugger yet.

## Memory

- **An unmarked strong reference cycle leaks**. Reclamation is reference
  counting, so a cycle with no `weak` edge is never freed. Break it with a
  `weak` field, a `weak name := expr` local, or a closure that captures a weak
  binding (docs/ownership.md). `pith lint` reports a strong cycle between a
  module's structs as E306. An experimental cycle collector runs behind
  `PITH_CYCLE_GC=1`, off by default, with `std.concurrent.gc_collect()` to force
  a pass.
- **Channels allocate their buffer eagerly**. A channel costs about 448 bytes
  plus 16 bytes per buffered slot (rounded up to a power of two) for as long as
  it lives. Closing seals the ring atomically so every accepted send is still
  drained before `recv` returns `none`.

## Concurrency

- **The green backend is the default on Linux, macOS, and BSDs**. Spawned
  tasks run on an M:N green scheduler with a per-worker reactor (`epoll` on
  Linux, `kqueue` on macOS and the BSDs). `PITH_GREEN=0` switches to one OS
  thread per task. Other platforms fall back to OS threads because they have
  no reactor yet (`PITH_GREEN=1` opts in there, but a green task waiting on a
  socket blocks its whole worker).
- **A call with no yield point holds its worker**. Sockets, DNS, file reads
  and writes, child processes, sleeps, Argon2id password hashing, and OS CA
  bundle loading all park the task (Argon2id and OS CA loading are offloaded
  to `CRYPTO_POOL`). The cheap filesystem calls (`exists`, `size`, `rename`,
  `mkdir`, removing one file) run on the worker, so on a slow network mount
  they hold every task on it until they return. A file call from inside a task
  pays a thread handoff that a call from `main` does not.
- **A green task's stack does not grow**. It is 1 MiB unless
  `PITH_GREEN_STACK_KB` sets another size, and recursion that needs more
  stops the process with a stack overflow report.
- **Preemption costs a check per loop back-edge**. Compute-bound tasks are
  preempted at safe-points so a spinning loop cannot starve the tasks that
  share its worker. Building with `PITH_GREEN_PREEMPT=0` removes the check,
  and with it the guarantee. Each worker tracks its own arming state and
  clears the shared `PITH_PREEMPT_REQUESTED` doorbell immediately on yield or
  task exit, so sibling workers do not stay on the slow path for the rest of
  a monitor tick once the overrunning task yields. While an overrunning worker
  is blocked inside a long native runtime call without hitting a Pith
  back-edge, the doorbell stays raised until it returns and yields.
- **A call through a function value is followed to every closure**. The
  sharing rules (E248, E276) send its arguments to any closure parameter and
  take its result from any closure result, not from the one closure it
  calls, so an argument passed through a function value counts as kept where
  the checker cannot follow it. `std.net.tls`'s `config_edit` stores a copy
  of the record its edit closure changed for this reason.
- **The sharing rules are flow-insensitive within a function**. A local
  counts as used again after a handoff when its name appears later in the
  source, outside another branch of the same `if` or `match` and before any
  `return` that follows the handoff. It counts as changed when it is changed
  anywhere in the function. Reorder the code, or read what is needed before
  the handoff.
- **A blocked pipe read under `PITH_GREEN=0` ignores a close**. Closing a
  child's pipe from another task fails every later call on the handle, but a
  read already blocked in the kernel returns only when the child writes or
  exits. The green backend wakes it at once.
