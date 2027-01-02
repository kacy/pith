# Leaving it running

Build it:

```sh
pith build main.pith -o lookout
```

On Linux you get a 4.6 MB file that depends on the system C library and nothing
else you'd notice. Copy it to a server together with `sites.txt` and start it.

If you have LLVM installed, `pith build --release` takes longer and makes a faster
program. [Release builds](../performance.md#release-builds) has the details.

This chapter is about what it does from then on.

## A bug in one request

Say a handler has a mistake in it:

```pith
import std.net.http as http
import std.web as web

fn third(req: web.Request) -> http.HttpResponse:
    sites := ["blog", "shop"]
    return http.text(200, sites[2])
```

In chapter 5, a bad index stopped the program. In a request handler it stops the
request. Whoever asked gets a `500`, the message goes to stderr, and the server
carries on with everyone else:

```
pith runtime error in GET /third: list index out of bounds: 2 for list of length 2 (use .get(i) for Optional access)
```

**Important:** this covers request handlers and tasks spawned from inside them. A
bug in an unisolated background task you spawned from `main`, like `watch`, still
ends the process, and so does an unisolated stack overflow. Run `lookout` under
something that restarts it.

[Failure isolation](../failure_isolation.md) lists exactly what's contained and
what isn't.

## Stopping politely

When systemd, Docker or Kubernetes wants your program gone, it sends `SIGTERM`,
waits a while, and then stops asking.

This line in `main` handles the first part:

```pith
import std.shutdown as shutdown

fn main() -> Int!:
    shutdown.on_signals()!
    return 0
```

On `SIGTERM` or Ctrl-C, `lookout` stops taking connections, finishes the requests
it already has, and exits with status 0. Without that line, the signal kills it
on the spot.

## Is it up?

An uptime checker should be able to answer this about itself. `web.new()` adds
two routes you didn't write:

```sh
curl http://127.0.0.1:8080/healthz
```

```
ok
```

`/metrics` has counts and timings for every route, in the format Prometheus
reads:

```
http_server_requests_total{method="GET",route="/",status="200"} 1
```

**Important:** both are public if your server is. Keep `/metrics` behind a proxy,
or start from `web.bare()` to leave `/metrics` out (it still keeps `/healthz`).

## Facing the internet

`lookout` listens on `127.0.0.1`, so only your own machine can reach it. Before you
change that to `0.0.0.0`, put a reverse proxy such as Caddy or nginx in front.

Pith can serve HTTPS itself, with a TLS 1.3 stack written in Pith and tested
against BoringSSL's test suite. Use the proxy anyway for anything that matters.
Caddy and nginx have had years of people attacking them, and Pith hasn't.

[Telemetry](../telemetry.md) covers tracing, and [Signals](../signals.md) covers
shutdown in more detail.
