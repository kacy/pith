# Telemetry

Pith comes with metrics and tracing. You can count things in your own code, serve the
numbers to Prometheus, and send metrics and traces to any OpenTelemetry collector.

The standard HTTP, gRPC and database libraries report on themselves, so you get request
counts, timings and traces before you add any of your own.

| Module | What it does |
| --- | --- |
| `std.obs` | Turns on tracing and sends everything to a collector |
| `std.metrics` | Counters, gauges and histograms |
| `std.prometheus` | Serves your metrics at `/metrics` |
| `std.trace` | Spans, for timing one piece of work |

You can use any of them without the others.

## Send everything to a collector

Call `obs.init()` first thing in `main`:

```pith
import std.obs as obs

fn main():
    obs.init()
    # your program
    obs.shutdown()
```

Then say where the collector is:

```sh
export OTEL_SERVICE_NAME=checkout
export OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318
```

From here on, every call through the standard HTTP, gRPC and database clients makes a
span and updates the metrics below. A background task sends spans every 5 seconds and
metrics every minute.

With no endpoint set, `init` does nothing. You can leave the call in everywhere.

### Settings

These are the standard OpenTelemetry names:

| Variable | What it sets | Default |
| --- | --- | --- |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | The collector's address. Without it, nothing is sent | none |
| `OTEL_SERVICE_NAME` | The service's name | `pith-service` |
| `OTEL_SERVICE_VERSION` | Its version | none |
| `OTEL_SERVICE_INSTANCE_ID` | An ID for this process | made up at startup |
| `OTEL_RESOURCE_ATTRIBUTES` | Extra details about the service, as `k1=v1,k2=v2` | none |
| `OTEL_EXPORTER_OTLP_PROTOCOL` | `http/protobuf` or `grpc` | `http/protobuf` |
| `OTEL_EXPORTER_OTLP_HEADERS` | Headers for every request, as `k1=v1,k2=v2` | none |
| `OTEL_EXPORTER_OTLP_TIMEOUT` | How long one request can take, in ms | 10000 |
| `OTEL_EXPORTER_OTLP_COMPRESSION` | `gzip` or `zstd` | none |
| `OTEL_TRACES_SAMPLER` | Which traces to keep. See [Keep a share of your traces](#keep-a-share-of-your-traces) | `parentbased_always_on` |
| `OTEL_TRACES_SAMPLER_ARG` | The share to keep, from 0 to 1 | 1.0 |
| `OTEL_METRIC_EXPORT_INTERVAL` | Time between sending metrics, in ms | 60000 |
| `OTEL_BSP_SCHEDULE_DELAY` | Time between sending spans, in ms | 5000 |

For a hosted service, put your API key in `OTEL_EXPORTER_OTLP_HEADERS`.

HTTP requests go to `/v1/traces` and `/v1/metrics` under the endpoint, on port 4318 if you
don't give one.

**Important:** `grpc` needs an `https://` endpoint. With `http://`, nothing is sent and
you don't see an error. For a local collector, use the default protocol.

### Set it up in code

To skip the environment, call `obs.start` in place of `init`:

```pith
import std.obs as obs

fn main():
    obs.start(
        service_name: "checkout",
        service_version: "1.4.0",
        service_instance_id: "",
        endpoint: "http://localhost:4318",
        protocol: "http/protobuf",
        headers: ["x-api-key", "secret"],
        timeout_ms: 10000,
        compression: "gzip",
        metric_interval_ms: 60000,
        span_delay_ms: 5000,
        sampler_name: "parentbased_always_on",
        sampler_arg: 1.0)
```

`obs.active()` tells you whether the exporter is running.

### When the collector is down

Your program keeps going. A timeout, a dropped connection, a `429` or a `5xx` is retried
up to four times, waiting longer each time. If the collector sends `Retry-After`, that's
followed up to 60 seconds. Any other `4xx` drops the batch.

Up to 2,048 finished spans wait in memory, and at most 256 of them from one trace. After
that, new ones are dropped.

Requests that `std.otlp` makes to your collector don't become spans. If you write an
exporter of your own, call `trace.pause(true)` in the task that sends.

## Count things

```pith
import std.metrics as metrics

fn main():
    orders := metrics.counter("orders_total").describe("orders placed", "")
    orders.inc()
    orders.labels(["region", "eu"]).inc()
    metrics.gauge("cpu_load").set(0.7)

    latency := metrics.histogram("request_seconds").buckets([0.01, 0.1, 1.0])
    latency.observe(0.05)
    latency.observe(0.234)

    print(metrics.snapshot_text())
```

```
# TYPE cpu_load gauge
cpu_load 0.7
# HELP orders_total orders placed
# TYPE orders_total counter
orders_total 1
orders_total{region="eu"} 1
# TYPE request_seconds histogram
request_seconds_bucket{le="0.01"} 0
request_seconds_bucket{le="0.1"} 1
request_seconds_bucket{le="1"} 2
request_seconds_bucket{le="+Inf"} 2
request_seconds_count 2
request_seconds_sum 0.284
request_seconds_min 0.05
request_seconds_max 0.234
```

| Kind | For | Methods |
| --- | --- | --- |
| `counter(name)` | A total that goes up | `inc()`, `add(n)`, `value()` |
| `gauge(name)` | A number that goes up and down | `set(n)`, `add(n)`, `value()` |
| `histogram(name)` | How values are spread, such as response times | `observe(n)`, `count()`, `sum()`, `min()`, `max()` |

Values are floats. Spaces in a name become underscores.

All three can also take:

- **`labels(["key", "value", ...])`** gives you the same metric for one set of labels.
  Each set is counted separately, so don't put user IDs in there.
- **`describe(help, unit)`** adds a description. The first one for a name wins.

A histogram also has `buckets([...])`, which sets its boundaries. The default is 1, 5, 10,
25, 50, 100, 250, 500, 1000 and 5000, which suits milliseconds. Call it before the first
`observe`, and use the histogram it returns.

You can keep a metric in a global and update it from any task, or look it up by name each
time. Neither takes a lock.

`metrics.snapshot()` returns the values as a list, for when you want to read them
yourself.

**Note:** `metrics.reset()` is for tests. A counter you got before the reset keeps
counting, but nothing reads it any more. Get a new one after.

### Metrics you get for free

| Metric | Labels | From |
| --- | --- | --- |
| `http_server_requests_total` | `method`, `route`, `status` | `std.web` |
| `http_server_duration_ms` | `method`, `route` | `std.web` |
| `http_client_requests_total` | `method`, `status` | HTTP client calls |
| `http_client_duration_ms` | `method` | HTTP client calls |
| `rpc_client_requests_total` | `rpc_method`, `grpc_status` | gRPC client calls |
| `rpc_client_duration_ms` | `rpc_method` | gRPC client calls |
| `db_queries_total` | `driver`, `op`, `status` | Postgres and MySQL |
| `db_query_duration_ms` | `driver`, `op` | Postgres and MySQL |
| `process_resident_memory_bytes` | none | `std.prometheus` and `std.obs` |
| `process_virtual_memory_bytes` | none | `std.prometheus` and `std.obs` |

[Web apps](web.md#metrics) lists a few more that `std.web` keeps.

### Runtime memory metrics

`std.prometheus` updates `process_resident_memory_bytes` and `process_virtual_memory_bytes`
on every scrape through `prometheus.record_runtime_metrics()`. That covers `prometheus.serve()`,
`prometheus.metrics_response()`, and the default `GET /metrics` route on `web.new()`.
`std.obs` calls the same helper before each OTLP metric flush.

Two startup switches add extra runtime gauges without overhead when left off:

- `PITH_CYCLE_GC=1` adds `pith_cycle_gc_collections`, `pith_cycle_gc_reclaimed`,
  `pith_cycle_gc_suspects_buffered`, and `pith_cycle_gc_suspects_overflowed`.
- `PITH_PERF_STATS=1` adds `pith_runtime_live_structs`, `pith_runtime_live_strings`,
  `pith_runtime_live_lists`, `pith_runtime_live_bytes`, and `pith_runtime_live_channels`.

Allocation-site sampling (`PITH_ALLOC_SITES=<n>`) is kept out of Prometheus and OTLP
metrics because function names create high-cardinality series. Call
`debug.alloc_sites_report()` from [`std.debug`](tooling_stdlib.md#inspect-memory-and-allocation-sites)
when you need a live breakdown.

**Note:** the `http_client_` and `rpc_client_` metrics are only recorded while tracing is
on. If you use Prometheus without a collector, call `trace.set_active(true)` at startup.

## Serve metrics to Prometheus

A `std.web` app from `web.new()` already answers `/metrics`. In any other program, start a
server for it:

```pith
import std.metrics as metrics
import std.prometheus as prometheus

fn main() -> Int!:
    metrics.counter("orders_total").inc()
    return prometheus.serve("127.0.0.1", 9464)!
```

```sh
curl http://127.0.0.1:9464/metrics
```

```
# TYPE orders_total counter
orders_total 1
```

`serve` runs until the program shuts down, so start it with `spawn` if you have other work
to do. It answers `GET /metrics` and gives a 404 for the rest, and handles up to 64
requests at once.

On a [shutdown](signals.md) it stops accepting and lets open requests finish. It returns
how many didn't, so 0 is a clean stop.

If you'd rather put it on a server you have, `prometheus.metrics_response()` builds the
response.

**Important:** there's no sign-in on this port. Bind it to an address only Prometheus can
reach.

## Time a piece of work

A span has a name, a start and an end, and belongs to a trace:

```pith no-check
import std.trace as trace

fn charge(order: Order):
    span := trace.start("charge")
    defer span.end()

    span.set_attr("order.id", order.id).set_attr_int("cents", order.cents)
    if order.cents == 0:
        span.add_event("free order")
    span.set_status(trace.STATUS_OK, "")
```

| Call | What it does |
| --- | --- |
| `trace.start(name)` | Starts a span |
| `trace.start_kind(name, kind)` | The same, with a kind: `trace.INTERNAL` (the default), `SERVER`, `CLIENT`, `PRODUCER` or `CONSUMER` |
| `set_attr(key, text)` | Adds a detail. Also `set_attr_int`, `set_attr_float` and `set_attr_bool` |
| `add_event(name)` | Marks a moment. `add_event_attrs` takes a list of `trace.Attr` too |
| `add_link(ctx)` | Points at a span in another trace |
| `set_status(code, message)` | `trace.STATUS_OK` or `trace.STATUS_ERROR` |
| `context()` | The span's IDs, for passing on |
| `end()` | Finishes the span |

A span keeps up to 128 attributes, 128 events and 128 links, and counts what it drops.

While tracing is off, these calls do next to nothing, so leave them in. `obs.init()` turns
it on when there's an endpoint, and `trace.set_active(true)` turns it on by hand.

### Spans nest

A span you start inside another one becomes its child:

```pith
import std.trace as trace

fn main():
    trace.set_active(true)
    outer := trace.start("outer")
    inner := trace.start("inner")
    print("{inner.parent_id == outer.span_id}")
    inner.end()
    outer.end()
```

```
true
```

### Carry a trace into a task

A new task starts with no current span. Take the context first, and restore it inside:

```pith
import std.trace as trace

fn resize(ctx: trace.SpanContext):
    trace.with_context(ctx)
    span := trace.start("resize")
    print("same trace: {span.trace_id == ctx.trace_id}")
    span.end()

fn main():
    trace.set_active(true)
    upload := trace.start("upload")
    ctx := trace.current_context()
    await spawn resize(ctx)
    upload.end()
```

```
same trace: true
```

`spawn` evaluates its arguments in the calling task before launching the new task, so
`spawn resize(trace.current_context())` also captures the caller's active span.

### Carry a trace between services

The standard HTTP and gRPC clients send a `traceparent` header, so the service you call
joins your trace. On the way in, `std.web` reads it for you.

If you write your own server on `std.net.http`, wrap each request:

```pith no-check
span := http.begin_server_span(req)
resp := route(req)
http.end_server_span(span, resp.status)
```

`end_server_span` also records the two `http_server_` metrics while tracing is on. Its
`route` label is the path as it was sent, for the first 200 different paths. After that
it's `other`, so paths with IDs in them use those up.

For any other protocol, `trace.format_traceparent(ctx)` makes the header, and
`trace.parse_traceparent(text)` reads one. A header that isn't valid gives you `none`, and
the request starts a new trace.

## Keep a share of your traces

By default you keep every trace. In a busy service, keep some of them:

```sh
export OTEL_TRACES_SAMPLER=parentbased_traceidratio
export OTEL_TRACES_SAMPLER_ARG=0.1
```

That keeps 10%. The choice comes from the trace ID, so every service that sees a trace
decides the same way.

| Sampler | Keeps |
| --- | --- |
| `always_on` | Everything |
| `always_off` | Nothing |
| `traceidratio` | The share you set |
| `parentbased_always_on`, `parentbased_always_off`, `parentbased_traceidratio` | What the caller decided. With no caller, the same as above |

A trace you don't keep is still passed on, marked as not sampled, so the next service
knows.

In code, use `trace.set_sampler(trace.SAMPLER_PARENT_TRACEIDRATIO, 0.1)`.

## Flushing on exit

Spans wait in memory for up to 5 seconds, so a program that just stops loses the last few.

A server that shuts down cleanly doesn't. `listen` waits for the final send before it
returns:

```pith
import std.net.http as http
import std.obs as obs
import std.shutdown as shutdown
import std.web as web

fn main() -> Int!:
    obs.init()
    shutdown.on_signals()!
    app := web.new().get("/", fn(req: web.Request) => http.text(200, "hello"))
    app.listen("0.0.0.0", 8080)!
    return 0
```

The whole shutdown has 15 seconds, so a collector that's down can't hold it up for longer.
Change that with `shutdown.set_drain_deadline(ms)`. [Signals](signals.md) has the rest.

In a program without a server, call `obs.shutdown()` before you return. It waits up to 5
seconds for the last send.

## What's missing

- **Logs aren't sent.** `std.log` doesn't know about the current span either. Pass the IDs
  in yourself, as [Logging](logging.md#tie-logs-to-a-trace) shows.
- **The exporter watches itself.** Its own requests to the collector show up as
  `HTTP POST` spans and in the `http_client_` metrics.
- **Metrics are cumulative only.** There are no exemplars and no delta temporality.

## Related reading

- [Web apps](web.md#see-what-the-server-is-doing): metrics, traces and access logs in a
  server.
- [Logging](logging.md): structured logs, and adding trace IDs to them.
- [Signals](signals.md): stopping a program cleanly.
- [How telemetry works inside](internals/telemetry.md): the lock-free cells behind a
  metric, for people working on it.
