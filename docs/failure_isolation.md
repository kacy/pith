# When a handler crashes

A runtime error, such as a list index out of range, normally stops the program. In a
request handler, it stops the request. The caller gets a `500`, the error goes to
stderr, and the server carries on.

This is a safety net for bugs. It doesn't clean up after them, so it's worth knowing
what gets left behind.

## What it looks like

This handler trusts its input:

```pith
import std.net.http as http
import std.web as web

orders := ["tea", "cake", "scone"]

fn show_order(req: web.Request) -> http.HttpResponse:
    n := parse_int(req.param("n")) catch 0
    item := orders[n]
    return http.text(200, "one {item}")

fn main() -> Int!:
    app := web.new().get("/orders/:n", show_order)
    app.listen("127.0.0.1", 8080)!
    return 0
```

Ask for `/orders/9`, and the caller sees this:

```
HTTP/1.1 500 Internal Server Error
Content-Type: text/html
Content-Length: 34
Date: Tue, 22 Dec 2026 20:16:27 GMT
Connection: close

<h1>500 Internal Server Error</h1>
```

The log has the details:

```
pith runtime error in GET /orders/9: list index out of bounds: 9 for list of length 3 (use .get(i) for Optional access)
stack trace:
  at show_order (shop.pith:8)
  at std.web.call_web_isolated.<lambda> (std/web.pith:617)
```

`/orders/1` still answers `one cake`.

The error and the trace never go to the client. To turn the trace off, set
`PITH_BACKTRACE=0`. To see the server's frames as well, set `PITH_BACKTRACE=full`.

## What the caller gets

| Where it happens | What the caller sees |
|---|---|
| An HTTP/1.1 handler | A `500`, and the connection closes. Requests already sent behind it get no answer |
| An HTTP/2 handler | A `500` on that stream. Other streams carry on |
| An HTTP/2 streaming handler | The stream is reset with `INTERNAL_ERROR` |
| A gRPC method, streaming or not | Status 13 (`INTERNAL`), with the message `internal error` |
| A streamed response, partway through | That stream or connection ends |
| A WebSocket loop or other connection takeover | The connection closes |
| A TLS callback, such as `with_verify_connection` | That handshake fails |

## Which errors are contained

- An index out of range, or a missing map key
- `.value()` on `none`, `.ok` of a failed result, and `.err` of one that didn't fail
- Division by zero, and integer overflow
- `substring` cutting a character in half
- A `repeat` or a padding width too big to allocate
- A `ByteBuffer` too big to allocate
- A `WaitGroup` counter overflow
- A stack overflow in compiled Pith code (on x86-64 and ARM64 Linux and macOS)
- An allocation or layout failure inside the runtime allocator
- Recursive structural equality exceeding its depth cap (`256` levels)

Indexing (`xs[i]`, `m[k]`) and `.value()` / `.ok` / `.err` always trap on a miss,
both inside and outside `T!` functions. Use `.get(...)` when absence is expected.
[When things go wrong](book/failure.md) covers the basics.

## What still ends the process

- **`main` and unisolated tasks.** Tasks spawned from `main` or from another unisolated task still exit with status 1 on a runtime error, or status 2 on a stack overflow.
- **A stack overflow inside Rust runtime or C library code.** The signal handler only unwinds back to an isolation frame when the faulting instruction is in compiled Pith code, so it never skips an internal allocator or runtime lock. A fault inside native code still exits with status 2.
- **A bug in Pith itself**, such as an unresolved call, an invalid or freed handle, a quarantine report, or a reference-count overflow. Carrying on wouldn't be safe.

Tasks spawned from inside an isolated handler (or inside `isolate_call`), including grandchildren and `std.concurrent.Group` work, inherit isolation. Awaiting a trapped child task re-raises its error and stack trace in the caller so the handler fails with `500` or `INTERNAL`. A detached or unawaited child task that traps logs its error and stack trace to stderr once and exits its task without stopping the server. `std.concurrent.Group` also isolates each unit of work so a trap releases its concurrency slot, cancels sibling tasks, and returns an error from `group.wait()`.

Run your server under something that restarts it.

## What's left behind

The failed handler is abandoned where it stood. Nothing in its skipped frames runs again.

- **Memory leaks.** Whatever the handler was holding is never freed: the strings,
  lists and structs it had built so far. That's a fixed amount each time, but a
  handler that crashes on every request leaks on every request.
- **`defer` doesn't run.** Files, temporary directories and custom resources stay as
  they were.
- **Database transactions and prepared statements return their pool slots.** `std.db.postgres`
  and `std.db.mysql` register cleanup hooks on the active isolation frame when they pin a
  connection for `Tx` or `Stmt`. When a handler traps, those hooks run in reverse order
  (after mutexes are unlocked), close the pinned socket so the database rolls back the open
  transaction, and return the slot to the pool immediately.
- **Parser scopes reclaim their nodes.** `std.json`, `std.toml`, and `std.yaml`
  `open_scope()` register cleanup hooks while running inside an isolated call, so a trap
  before `close_scope()` restores the task-local node pool automatically.
- **Locks are released.** Any mutex the handler still held is unlocked. The data
  behind it might be half updated.
- **Raw permits and counts aren't given back.** A `Semaphore` place (outside
  `std.concurrent.Group`, which releases its slot around each unit), a `WaitGroup`
  count or a channel stays the way the handler left it.

**Important:** don't lean on this. Check the input, use `.get(i)` where a value might be
missing, and return a `400` or `404` yourself.

## Middleware

`std.web` isolates each route handler at the bottom of the middleware chain. When a route
handler traps, the error is logged to stderr and turned into a `500` `HttpResponse` before
returning through the middleware stack:

- `web.access_log` writes a normal access-log line with status `500`.
- Custom middleware and group middleware receive the `500` response, can inspect or
  replace its body, and run any cleanup after `next(req)` (such as decrementing an
  in-flight request counter).
- `std.web`'s `observe` and `circuit` middleware also isolate their own `next(req)` calls,
  so a trap inside a middleware itself still returns a `500`, updates metrics, and records
  a circuit breaker failure.

## Contain a crash yourself

The servers use a builtin called `isolate_call`, and you can too. It takes a function
without parameters, and returns `""` or the message of the error that stopped it. The
function returns nothing or an `Int`, which is dropped:

```pith
fn main():
    xs := [1, 2, 3]
    problem := isolate_call(fn() => xs[9])
    print("still here: {problem}")
```

```
still here: list index out of bounds: 9 for list of length 3 (use .get(i) for Optional access)
```

It prints nothing itself. `backtrace_last_error()`, or `last_error_backtrace()` in
`std.debug`, gives you the stack trace.

Everything under "What's left behind" applies here too, so save it for running code you
don't control, such as a plugin. For errors you expect, use `T!` and `catch`.

It works on x86-64 and ARM64. On any other processor it's a plain call, and a runtime
error ends the process, in servers too.

## Related reading

- [When things go wrong](book/failure.md): results, `catch`, and which errors stop a
  program.
- [Leaving it running](book/running.md): shutting down, health checks and logs.
- [Resilience](resilience.md): retries, circuit breakers and rate limits.
- [How failure isolation is built](internals/failure_isolation.md): the design, for
  people working on the runtime.
