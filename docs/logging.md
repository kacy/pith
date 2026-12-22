# Logging

`std.log` writes log lines to stderr, as readable text or as JSON. Give a line fields,
such as a status or a user, and you can search on them later.

```pith
import std.log as log

fn main():
    log.info("starting")

    logger := log.root().with([log.str("service", "api")]).target("http")
    logger.info().str("route", "/health").int("status", 200).msg("request complete")
```

```
2026-12-22 20:35:42 [INFO] starting
2026-12-22 20:35:42 [INFO] request complete target=http service=api route=/health status=200
```

Times are in UTC.

## Write a plain message

There's a function for each level: `log.trace`, `debug`, `info`, `warn`, `error` and
`fatal`. Each takes one string.

`log.fatal` only writes the line. It doesn't stop your program.

The `_kv` versions take fields you've already written out:

```pith
import std.log as log

fn main():
    log.warn_kv("cache miss", "key=user:1")
```

```
2026-12-22 20:35:42 [WARN] cache miss key=user:1
```

## Add fields

Start with a level on a logger, add fields, and end with `msg`. Nothing is written until
you call `msg`.

| On a line | For `with` and `fields` | Holds |
| --- | --- | --- |
| `.str(key, value)` | `log.str(key, value)` | Text |
| `.int(key, value)` | `log.int(key, value)` | An integer |
| `.float(key, value)` | `log.float(key, value)` | A float |
| `.bool(key, value)` | `log.bool(key, value)` | `true` or `false` |
| `.duration_ms(key, value)` | `log.duration_ms(key, value)` | Milliseconds, as an integer |
| `.err(text)` | `log.err(text)` | An error message, under the key `error` |

To put the same fields on every line, make a logger that has them:
`logger.with([log.str("service", "api")])`. You get a new logger, and the old one doesn't
change.

`.fields([...])` adds several to one line, and `.field(...)` adds one.

You can log text from a user safely. Newlines and control characters are escaped, so
nobody can fake a log line or send codes to your terminal.

## Write JSON

`log.set_json()` switches the whole program, and `logger.json()` gives you one logger that
writes JSON. You get one object per line:

```
{"time":1797971850759,"level":"info","severity":9,"message":"request complete","target":"http","trace_id":"","span_id":"","fields":{"service":"api","route":"/health","status":200}}
```

`time` is in milliseconds since 1970. A float that is infinite or not a number becomes
`null`.

The names line up with OpenTelemetry's log records:

| JSON | OpenTelemetry |
| --- | --- |
| `time` | `Timestamp` |
| `level` | `SeverityText` |
| `severity` | `SeverityNumber` |
| `message` | `Body` |
| `fields` | `Attributes` |
| `trace_id`, `span_id` | Trace context |

`log.set_console()` and `logger.console()` go back to text.

## Choose what gets written

Everything from `debug` up is written by default. To raise that:

```pith
import std.log as log

fn main():
    log.set_level(log.warn_level())
    log.info("you won't see this")
    log.error("but you will see this")
```

There's a function for each: `log.trace_level()`, `debug_level()`, `info_level()`,
`warn_level()`, `error_level()` and `fatal_level()`. For one logger, use
`logger.level(log.warn_level())`.

**Note:** a logger copies the settings when you make it with `log.root()`. If you change
the level, the format or the file later, make a new one.

## Write to a file too

`log.set_file("app.log")` adds every line to the end of a file as well as stderr.
`log.clear_file()` stops it, and `logger.file("app.log")` does it for one logger.

**Note:** if the file can't be written, you don't get an error. The lines still go to
stderr.

## Tie logs to a trace

The logger doesn't know about the current span, so give it the IDs:

```pith
import std.log as log
import std.trace as trace

fn charge():
    span := trace.start("charge")
    ctx := span.context()
    logger := log.root().trace_context(ctx.trace_id, ctx.span_id)
    logger.info().msg("charging the card")
    span.end()
```

If you don't use `std.trace`, the logger can make IDs up:

| Call | What you get |
| --- | --- |
| `logger.with_new_trace()!` | A logger with a new trace ID and span ID |
| `logger.child_span()!` | A logger with the same trace ID and a new span ID |
| `log.new_trace_id()!`, `log.new_span_id()!` | An ID on its own, 32 or 16 hex digits |

**Note:** logs aren't sent to an OpenTelemetry collector. Write JSON to stderr, and let
whatever runs your program collect it.

## Related reading

- [Telemetry](telemetry.md): counting things, and tracing a request across services.
- [Web apps](web.md#access-logs): a log line for each request.
