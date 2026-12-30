# Signals and graceful shutdown

When you deploy, whatever runs your program sends it `SIGTERM`, waits a while,
and then kills it. A server that ignores the first signal cuts off every request
that was running.

`std.shutdown` lets those requests finish. `std.signal` is underneath, for when
you want to handle signals yourself.

## Finish requests before you exit

Add one call before `listen`:

```pith
import std.net.http as http
import std.shutdown as shutdown
import std.web as web

fn home(req: web.Request) -> http.HttpResponse:
    return http.text(200, "hello")

fn main() -> Int!:
    shutdown.on_signals()!
    left := web.new().get("/", home).listen("0.0.0.0", 8080)!
    print("unfinished: {left}")
    return 0
```

On `SIGTERM`, `SIGINT` (Ctrl-C) or `SIGHUP`:

1. The server stops accepting and frees its port, so the new version can take
   it.
2. Requests that are running get 15 seconds to finish.
3. `listen` returns how many didn't. 0 means nothing was lost.

Then your program carries on after `listen`, so it's a good place to close
things.

Without `on_signals()`, a signal kills the program on the spot.

**Note:** an open connection with nothing going on counts as unfinished until
its idle timeout, 5 seconds by default. Expect a shutdown to take about that
long. A second Ctrl-C doesn't hurry it.

**Note:** under `pith run`, `pith` passes `SIGTERM` and `SIGHUP` on to your program and
waits for it to end. If something signals the whole process group, as `timeout` does, your
program gets the signal twice.

`examples/graceful_shutdown.pith` runs the whole thing in one process:

```
armed 3 shutdown signals
server listening on 127.0.0.1:20261
client: GET /slow (the handler takes 1500ms)
orchestrator: sending SIGTERM
  telemetry exporter flushed its final batch
client: a NEW request after SIGTERM -> <connection refused>
  in-flight request finished: finished
listen returned; unfinished work at the deadline: 0
clean shutdown: no request dropped, no telemetry lost
```

### Change the grace period

```pith
shutdown.set_drain_deadline(25000)
```

It's one setting for every server in the program, in milliseconds. The default
is 15000.

**Important:** keep it shorter than the one your platform gives you. Kubernetes
waits 30 seconds before it kills a process.

### Which servers do this

All of them, with the same call:

| Module | Calls |
| --- | --- |
| `std.web` | `listen`, `listen_tls`, `listen_h2c` |
| `std.net.grpc` | Every `serve`, and the generated ones |
| `std.net.http2.server` | Every `listen` |
| `std.prometheus` | `serve` |

If you've called `obs.init()`, the shutdown also waits for the last traces and
metrics to go out. See [Telemetry](telemetry.md#flushing-on-exit).

## Streams that never end

A shutdown waits for work to finish, and an endless stream never does. End it
yourself when a shutdown starts.

In a gRPC handler, poll `closing()`:

```pith
while not stream.closing():
    message := stream.recv_message()!
    stream.send_message(reply_to(message))
stream.finish_ok()
```

In any other loop, poll `shutdown.requested()`.

You have half the grace period, so 7.5 seconds by default. At that point, the
server ends every gRPC stream that's still open. The client gets `UNAVAILABLE`
and `grpc: server is shutting down`, which tells it to try another copy.

`grpc.streams_closed_by_shutdown()` counts those. Anything over 0 is a handler
that should be polling.

`examples/grpc_stream_shutdown.pith` runs one of each:

```
both streams flowing
orchestrator: sending SIGTERM
polite: ended OK
naive:  UNAVAILABLE, grpc: server is shutting down
rpcs the server had to close: 1
unfinished work at the deadline: 0
```

## Work that isn't a request

To have the shutdown wait for work of your own, such as writing out a queue, say
so at the start and again when it's done:

```pith
fn save_queue():
    while not shutdown.wait_requested(30000):
        continue
    write_everything()
    shutdown.flush_done()

shutdown.expect_flush()
saver := spawn save_queue()
saver.detach()
```

`wait_requested(ms)` returns `true` once a shutdown has started, or `false` when
the time runs out first.

| Call | What it does |
| --- | --- |
| `on_signals()` | Listens for the three signals, and starts a shutdown when one comes |
| `request()` | Starts a shutdown from your own code |
| `requested()` | Whether one has started |
| `wait_requested(ms)` | Waits for one to start |
| `expect_flush()`, `flush_done()` | Makes the shutdown wait for some work of yours |
| `set_drain_deadline(ms)` | Sets the grace period |
| `drain(ms)`, `drain_default()` | Waits for the work to finish, and returns how much didn't |

### In your own accept loop

If you accept connections yourself, register the listener and count each
connection:

```pith
fn serve_one(client: Int):
    defer shutdown.leave()
    http.serve_connection_fd_with(client, app, config) catch 0

fn run(port: Int) -> Int!:
    listener := shutdown.register_listener(tcp.listen("0.0.0.0", port)!)
    defer shutdown.close_listener(listener)
    mut failures := 0
    while not shutdown.requested():
        accepted := tcp.accept(listener)
        if accepted.is_err:
            if shutdown.requested():
                break
            failures += 1
            tcp.back_off_after_accept_failure(failures, accepted.err)!
            continue
        failures = 0
        shutdown.enter()
        serving := spawn serve_one(accepted.ok)
        serving.detach()
    shutdown.close_listener(listener)
    return shutdown.drain_default()
```

**Important:** call `enter()` before you spawn, and `leave()` in the task. If
the task calls `enter()` itself, a shutdown can slip in between and cut off a
client you'd already accepted.

`back_off_after_accept_failure` waits a little longer after each failure in a
row, and gives up when there have been too many. `close_listener` closes a
listener only once, so it's fine to call it twice.

## Handle signals yourself

`std.signal` gives you signals as numbers you can wait for:

```pith
import std.signal as signal

signal.notify([signal.SIGTERM, signal.SIGHUP])!
sig := signal.wait_forever()
print("got " + signal.name(sig))
```

```
got SIGTERM
```

| Call | What it does |
| --- | --- |
| `notify(signals)` | Starts listening for these, and returns how many. Fails if it can't have them all |
| `notify_shutdown()` | The same, for `SIGTERM`, `SIGINT` and `SIGHUP` |
| `wait(ms)` | The next signal, 0 if none came in time, or -1 if you aren't listening |
| `wait_forever()` | The next signal |
| `name(signal)` | Its name |
| `child_ended()` | The signal that comes when a program you started has ended. Its number depends on the system |
| `raise_self(signal)` | Sends one to this program. Good for tests |
| `pid()` | This program's process ID |

There are constants for `SIGHUP`, `SIGINT`, `SIGQUIT`, `SIGTERM` and `SIGWINCH`.

**Important:** once you listen for a signal, it no longer ends your program. If
you listen for `SIGTERM` and don't act on it, only a kill will stop you.

Waiting doesn't tie up a thread, and signals that come in between two waits are
kept.

One loop per program can wait. `on_signals()` runs that loop, and so does a
[terminal session](terminal.md), so you can't have both. In a terminal app, list
the signals you want in the session's `Options.signals`, and they arrive as
events.

**Note:** `SIGPIPE` is ignored as soon as you open a socket. Writing to a client
that has hung up gives you an error, and your server lives.

## Related reading

- [Web apps](web.md): the server, its timeouts and its limits.
- [gRPC](grpc.md#shut-down-cleanly): streaming handlers.
- [Telemetry](telemetry.md): sending the last traces and metrics.
- [How shutdown works](internals/signals.md): the steps between the signal and
  the return, for people working on Pith.
