# HTTP servers and clients

`std.net.http` is Pith's HTTP library. It has a client that reuses connections,
the request and response types your handlers work with, and the pieces to run a
server by hand.

To build an app with routes, start with [Web apps](web.md) and come back here
for the details of requests and responses. For the client, you're on the right
page.

- [Make a request](#make-a-request)
- [Read what the client sent you](#read-a-request)
- [Build a response](#build-a-response) and [serve files](#serve-files)
- [Send or receive a body in pieces](#stream-a-response)
- [Run a server without `std.web`](#run-a-server-without-stdweb)

## Make a request

Make one client and use it for everything. It keeps connections open and reuses
them:

```pith
import std.net.http as http

fn main() -> Int!:
    client := http.client().with_timeout(5000)
    resp := client.get("https://example.com/")!
    print("{resp.status_code()}")
    print(resp.body_text()!)
    return 0
```

A 404 or a 500 is still a response. The call fails only when there's no usable
answer: no connection, a timeout, or a broken reply. Check `resp.is_success()`
for the rest.

**Important:** there's no timeout unless you set one. A server that never
answers will hold your program forever.

A client is safe to share between tasks. `get`, `head` and
`post(url, content_type, body)` cover the short cases.

### Send headers and a body

Build a request with `http.new_request`, and hand it to `send`:

```pith
import std.json as json

payload := json.of("name", "ada")
req := (http.new_request("POST", "https://api.example.com/items")!
    .query_param("draft", "true")
    .bearer(token)
    .json_body(payload))
resp := client.send(req)!
```

| Method | What it adds |
| --- | --- |
| `.header(name, value)` | A header, replacing one with that name |
| `.add_header(name, value)` | Another header with the same name |
| `.query_param(name, value)`, `.query_params(map)` | Query-string values |
| `.json_body(handle)` | JSON, and its `Content-Type` |
| `.form_body(map)` | A urlencoded form |
| `.multipart_body(parts)` | An [upload](#send-files). Can fail |
| `.body_text(text)`, `.body_bytes(data)` | A body as it is |
| `.bearer(token)`, `.basic_auth(user, password)` | An `Authorization` header |
| `.cookie(name, value)` | A cookie |
| `.accept(content_type)` | An `Accept` header |
| `.with_timeout(ms)` | A timeout for this request, instead of the client's |
| `.with_max_response_body_bytes(n)` | A size limit for this response |
| `.with_server_name(name)` | The TLS name to check, when it isn't the host |
| `.expect_continue()` | Waits for the server's go-ahead before sending the body |

With `expect_continue`, a server can refuse a big upload before you send it. Its
answer comes back to you, and the body never goes out.

### Client settings

Each of these returns a new client that shares the old one's connections.

| Method | Default | What it sets |
| --- | --- | --- |
| `with_timeout(ms)` | none | The whole request, redirects and body included |
| `with_dial_timeout(ms)` | none | One connection attempt |
| `with_response_header_timeout(ms)` | none | The wait for the response headers |
| `with_max_redirects(n)` | 10 | Redirects to follow. 0 gives you the redirect itself |
| `with_max_response_body_bytes(n)` | 64 MiB | The biggest body it will hold, after gzip decoding |
| `with_max_response_header_bytes(n)` | 1 MiB | The biggest set of headers |
| `with_max_idle_conns_per_host(n)` | 2 | Idle connections kept for each origin |
| `with_idle_conn_timeout(ms)` | 90000 | How long to keep an idle one |
| `with_keep_alives(on)` | true | Whether to reuse connections |
| `with_compression(on)` | true | Whether to ask for gzip and decode it |
| `with_expect_continue_timeout(ms)` | 1000 | How long to wait for the go-ahead |
| `with_proxy(url)` | none | A [proxy](#go-through-a-proxy) for every request |
| `with_env_proxy(on)` | false | Read the proxy from the environment |
| `with_tls_config(config)` | the system's roots | A [TLS config](tls.md) for HTTPS |

Timeouts are totals. A server that sends one byte at a time still runs out of
time.

These are the failures you're most likely to see:

| Message | What happened |
| --- | --- |
| `http: client timeout exceeded` | The whole request took too long |
| `http: timeout awaiting response headers` | The headers took too long |
| `http: response body exceeds the maximum` | The body passed the size limit |
| `http: stopped after 10 redirects` | Too many redirects |
| `tcp_connect failed: 127.0.0.1:9: Connection refused (os error 111)` | Nothing is listening at that address |
| `tcp_connect failed: no-such-host.invalid:80: no address found for this host name` | The name is wrong, or DNS is down |

A client that has a TLS config holds on to it. Close the config yourself only
once no client uses it.

### Save a response to a file

`send_to_file` writes the body out as it arrives, so its size doesn't matter:

```pith
saved := client.send_to_file(http.new_request("GET", url)!, "report.pdf")!
print("{saved.body_size} bytes")
```

`send_into(req, writer)` does the same with any buffered writer. Neither one has
a size limit, and neither asks for gzip.

### Read a response as it arrives

`open` returns as soon as the headers are in, and `read` gives you the body a
piece at a time:

```pith
stream := client.open(http.new_request("GET", "http://127.0.0.1:8080/feed")!)!
defer stream.close()
while true:
    piece := stream.read()!
    if piece.is_empty():
        break
    print(piece.to_string_utf8()!)
```

`read` fails if the server stops early, and `read_all(limit)` collects the rest,
up to a size. `close` gives the connection back.

**Note:** `open` doesn't follow redirects or decode gzip, and its timeout covers
only the headers. The body can take as long as it likes.

### Redirects

The client follows 301, 302, 303, 307 and 308. The last two send the method and
body again. The others turn everything except `GET` and `HEAD` into a `GET` and
drop the body.

If a redirect goes to another scheme, host or port, `Authorization`,
`Proxy-Authorization`, `Cookie` and `Host` stay behind, so your credentials
don't go to a site you didn't name.

### When a request is sent twice

A server can close an idle connection at the moment you use it. If nothing came
back, the client tries once more on a new connection, but only when that's safe:
`GET`, `HEAD`, `OPTIONS`, `TRACE`, or any request with an `Idempotency-Key` or
`X-Idempotency-Key` header.

`idle_connections()` counts the idle ones, and `close_idle_connections()` closes
them.

### Go through a proxy

```pith
client := http.client().with_proxy("http://proxy.internal:3128")
```

HTTPS goes through a `CONNECT` tunnel, so the proxy doesn't see inside it. Put
credentials in the URL as `http://user:pass@proxy:3128`. They go to the proxy
and never to the site.

`with_env_proxy(true)` reads `HTTP_PROXY` and `HTTPS_PROXY`, and skips what's in
`NO_PROXY`:

| In `NO_PROXY` | Goes direct |
| --- | --- |
| `*` | Everything |
| `example.com` | That host and its subdomains |
| `.example.com` | Only its subdomains |
| `example.com:8080` | Only that port |

`localhost` and loopback addresses always go direct. Address ranges such as
`10.0.0.0/8` aren't supported.

Only plain HTTP proxies work here. For SOCKS5, dial through `std.net.socks5`.

### One request, one connection

You can also send a request without a client. It opens a connection, uses it
once and closes it:

```pith
resp := (http.get_https_request("example.com", "/docs")
    .with_timeout(1500)
    .follow_redirects(3)
    .send())!
```

There's `get_request`, `post_request`, `put_request` and `delete_request` for
plain HTTP, taking a host, a port and a path, and `request(method, ...)` for the
rest. `https_request` and `https_request_port` are the same over TLS.

**Note:** these don't follow redirects unless you ask, and they have no timeout
unless you set one.

To send several requests down one connection you hold yourself:

```pith
conn := http.connect_client_with_timeout("127.0.0.1", 8080, 1500)!
first := conn.send(http.get_request("127.0.0.1", 8080, "/one").keep_alive())!
second := conn.send(http.get_request("127.0.0.1", 8080, "/two").close_connection())!
conn.close()
```

`connect_tls_client(host, port, server_name)` is the TLS version.

### What the client doesn't do

There's no cookie jar, no HTTP/2, no cap on connections in use to one host, and
no hook to approve each redirect. It can't stream a gzip body.

## Read a request

A handler gets an `http.HttpRequestBytes`. In a `std.web` handler, it's
`req.raw`.

A header, query value or cookie that isn't there reads as `""`. The `_or`
version gives you a fallback for a missing or empty one, with no error to
handle:

```pith
fn search(req: http.HttpRequestBytes) -> http.HttpResponse:
    q := req.query_param_or("q", "")
    page := req.query_param_or("page", "1")
    return http.text(200, "searching {q}, page {page}")
```

| Call | What you get |
| --- | --- |
| `method()`, `path()`, `query()` | The parts of the first line |
| `header(name)`, `header_or(name, fallback)` | One header |
| `header_values(name)` | Every value of a repeated header |
| `query_param(name)`, `query_param_or(...)`, `has_query_param(name)` | A query-string value |
| `path_param(pattern, name)`, `path_param_or(...)` | A piece of the path, given the pattern |
| `matches_path(pattern)`, `path_parts()` | Whether it matches, and its segments |
| `body_bytes()`, `body_text()`, `body_text_or(fallback)` | The body |
| `body_json()`, `body_json_or(fallback)` | The body as a `std.json` handle |
| `cookie(name)`, `cookie_or(...)`, `has_cookie(name)`, `cookies()` | Cookies. The first of a repeated name wins |
| `bearer_token()` | The token from an `Authorization: Bearer` header |
| `basic_auth()` | The user and password from an `Authorization: Basic` header |

Patterns follow the same rules as
[routes](web.md#take-parameters-from-the-path).

**Important:** a handle from `body_json()` is good only until your handler
returns. Copy out the strings and numbers you need, and don't store the handle.

### Forms

`form_value(name)` gives you one field, or `""`:

```pith
fn subscribe(req: http.HttpRequestBytes) -> http.HttpResponse:
    email := req.form_value("email")
    if email == "":
        return http.text(400, "email is required")
    return http.text(200, "thanks, {email}")
```

| Call | Where it looks |
| --- | --- |
| `form_value(name)` | The body, then the query string |
| `post_form_value(name)` | The body only |
| `form()` | Every value of every field, body first |
| `post_form()` | Every value from the body only |

The body counts only on `POST`, `PUT` and `PATCH`, and only when it's urlencoded
or `multipart/form-data`. A field with no `=` has an empty value. An uploaded
file isn't a form value.

`http.parse_form(text)` parses a query string or form body you have as text:

```pith
values := http.parse_form("tag=a&tag=b&q=x+y%21")
values["tag"]       # ["a", "b"]
values["q"][0]      # "x y!"
```

### Accept an upload

Each file in a `multipart/form-data` body is a part, with its raw bytes:

```pith
fn upload(req: http.HttpRequestBytes) -> http.HttpResponse:
    part := req.multipart_part("avatar") catch problem:
        return http.text(400, problem)
    size := part.body_bytes().len()
    return http.text(200, "{part.filename}: {size} bytes of {part.content_type}")
```

```
me.png: 9 bytes of image/png
```

**Important:** the file name and content type are whatever the sender typed.
Don't use the name as a path, and don't trust the type.

There's also `multipart_parts()`, `has_multipart_part(name)`, `is_multipart()`,
and `multipart_text(name)` for a plain field. Multipart parsing caps uploads at
4096 parts and enforces RFC 2046 boundary delimiters (requiring a preceding line
break or start of body and a valid line ending or closing `--` after the
boundary, so a boundary prefix inside a payload line is not treated as a
delimiter).

By default the server holds the whole body in memory, up to 10 MB. For bigger
files, [read the body as it arrives](#streaming-request-bodies).

### Send files

From the client, build the parts yourself:

```pith
parts := [
    http.multipart_field("note", "hello"),
    http.multipart_file("avatar", "me.png", "image/png", photo),
]
req := http.new_request("POST", "https://example.com/upload")!.multipart_body(parts)!
```

A field name, file name or part header with a line break or a NUL byte is
refused. When a test needs the same bytes each time,
`multipart_body_with_boundary(parts, boundary)` takes a boundary of 1 to 70
characters.

### Basic auth

`basic_auth()` fails when the header is missing, names another scheme, or
doesn't decode to `user:password`. Answer with
`http.basic_auth_challenge(realm)`, the 401 that makes a browser ask.

**Important:** compare the password with `subtle.equal`, never `==`. [Web
apps](web.md#ask-for-a-password-without-a-login-page) has the whole handler.

## Build a response

A response is a value, and each method returns a changed copy:

```pith
resp := (http.text(200, "ok")
    .header("X-Trace", "abc123")
    .set_cookie(http.cookie("theme", "dark").path("/").http_only()))
```

| Start with | What you get |
| --- | --- |
| `http.text(status, body)` | Plain text |
| `http.html(status, body)` | HTML. [Escape](html.md) what you put in it |
| `http.json(status, body)` | JSON you've already encoded |
| `http.json_value(status, handle)` | JSON from a `std.json` handle |
| `http.response(status)` | An empty body, to build on |
| `http.no_content()` | 204 |
| `http.redirect_response(url)` | 301. For a URL from the request, use [`web.local_redirect`](web.md#redirect-somewhere-the-request-asked-for) |
| `http.bad_request_response()` | 400 |
| `http.unauthorized_response()` | 401 |
| `http.forbidden_response()` | 403 |
| `http.not_found_response()` | 404 |
| `http.method_not_allowed_response()` | 405 |
| `http.server_error_response()` | 500 |

**Note:** browsers remember a 301. For a redirect that might change, use
`http.response(303).header("Location", url)`.

| Then change it with | What it does |
| --- | --- |
| `.header(name, value)`, `.add_header(name, value)` | Sets or adds a header |
| `.content_type(value)` | Sets `Content-Type` |
| `.text_body(text)`, `.bytes_body(data)`, `.json_body(handle)` | Replaces the body |
| `.set_cookie(cookie)`, `.clear_cookie(name)` | Sets or removes a cookie |
| `.close_connection()` | Closes the connection after this response |

On a response you received, there's `status_code()`, `is_success()`,
`is_client_error()`, `is_server_error()`, `header_value(name)`, `cookies()`,
`body_text()`, `body_bytes()`, `body_json()` and the `trailers` field.

### Set a cookie

```pith
cookie := (http.cookie("theme", "dark")
    .path("/")
    .max_age(2592000)
    .same_site("Lax")
    .secure_only()
    .http_only())
```

**Important:** a cookie has only the flags you give it. For anything that
identifies a person, set `http_only`, so scripts can't read it, and
`secure_only`, so it never travels over plain HTTP. For sign-ins, use
[sessions](web.md#remember-a-visitor-with-a-session), which do this for you.

### What the server adds to a response

- A `Date` header, unless you set one. `http.http_date(seconds)` formats a time
  the same way, and `http.parse_http_date(text)` reads one back.
- `Content-Length`, matching the body you sent. A different value you set is
  replaced, and so is a `Transfer-Encoding`.
- No body for `HEAD`, `1xx`, `204` and `304`.
- `Connection: close`, when either side asked for it.

A request with `Expect: 100-continue` gets its go-ahead before the server reads
the body. Any other `Expect` gets 417.

## Serve files

`http.serve_dir` answers with a file from a directory, and is what
[`web.App.static`](web.md#serve-static-files) uses:

```pith
fn asset(req: web.Request) -> http.HttpResponse:
    return http.serve_dir(req.raw, "public", req.param("path"))

app := web.new().get("/assets/*path", asset)
```

| Call | What it serves |
| --- | --- |
| `http.serve_dir(req, root, name)` | A file under `root`. Safe with a name from the request |
| `http.serve_file(req, path)` | One regular file you name, opened once and read with `pread` |
| `http.serve_content(req, name, modified, content)` | Bytes you have in memory. `modified` is in Unix seconds, and 0 leaves out the date and tag |

**Important:** only `serve_dir` checks the name. It answers 404 to `..`, an
encoded slash or backslash, and a symbolic link that leads out of `root`. Don't
build a path from a request and give it to `serve_file`.

`serve_dir` answers a directory with its `index.html`, or 404; directories are
never listed. `serve_file` answers 404 for directories and non-regular files
(such as FIFOs or devices). A path or name holding a NUL byte gets 400.

All three handle the parts browsers and download managers rely on:

- `ETag` and `Last-Modified`, with 304 for a copy that's still good and 412 when
  a precondition fails.
- `Range`, with 206 for the part asked for and 416 for one past the end. A range
  that's malformed, isn't in bytes, asks for more than 32 pieces or adds up to
  more than the file is ignored, and the whole file is sent.
- `HEAD`, with the headers of the full answer.

Only the bytes being sent are read from disk.

### Content types

The type comes from the extension: HTML, text, JSON, CSS, JavaScript, SVG, PNG,
JPEG, GIF, WebP and Wasm. For anything else, the first 512 bytes decide.

`http.detect_content_type(data)` is that check by itself. It also knows XML,
PDF, ZIP and gzip. Text it can't name is `text/plain; charset=utf-8`, and the
rest is `application/octet-stream`.

## Stream a response

From a `std.web` handler, return
[`http.stream_response`](web.md#stream-a-response) and write the body piece by
piece.

### Server-sent events

`std.net.sse` formats events for a browser's `EventSource`. Start from
`sse.response()`, which sets the headers:

```pith
import std.net.sse as sse

fn ticks(out: io.BytesWriter) -> Int!:
    for i in 0..2:
        event := sse.named_event("tick", "{i}").with_id("{i}")
        out.write_bytes(bytes.from_string_utf8(sse.encode(event)))!
    return 0

fn events(req: web.Request) -> http.HttpResponse:
    return http.stream_response(sse.response(), ticks)
```

```
id: 0
event: tick
data: 0

id: 1
event: tick
data: 1
```

A browser that reconnects says where it left off. `sse.last_event_id(req.raw)`
reads that, and `sse.accepts_stream(req.raw)` tells you whether the client wants
events at all. `sse.named_json_event(name, handle)` sends a JSON value.

To read a stream you've received, `sse.parse_all(text)` splits it into events.

### Write to the connection yourself

With a buffered writer in hand, you can send the head and then the body. Use
this when you run the server loop yourself.

When you know the size:

```pith
http.send_sized_response_head(writer, http.response(200).content_type("text/plain"), size)!
http.send_stream_bytes(writer, chunk1)!
http.send_stream_bytes(writer, chunk2)!
```

When you don't:

```pith
http.send_chunked_response_head(writer, http.response(200).content_type("text/plain"))!
http.send_chunked_response_text(writer, "hello ")!
http.send_chunked_response_text(writer, "world")!
http.finish_chunked_response(writer)!
```

For files there's `send_file_path(writer, resp, path)`,
`send_static_path(writer, resp, path)` and
`send_download_path(writer, resp, path, name)`, which makes the browser save it
under that name. All three open the regular file once and stream it with
`pread`, and they (along with `send_file_stream`) fail if the file ends before
`Content-Length` bytes are written so a truncated file cannot leave a keep-alive
connection out of sync. For events, `sse.start(writer)`, `sse.send(writer, event)`,
`sse.send_retry(writer, ms)` and `sse.keep_alive(writer)`.

**Note:** these don't see the request. They add no `Date`, and they'll send a
body to a `HEAD` unless you skip it.

## Streaming request bodies

The server usually reads the whole body before your handler runs. To take a big
upload without holding it in memory, turn on streaming and read the body
yourself:

```pith
fn save_body(path: String) -> Int!:
    out := fs.create(path)!
    defer out.close()
    mut total := 0
    while true:
        part := http.read_body_part(65536)!
        if part.is_empty():
            return total
        total = total + out.write_all_bytes(part)!
    return total

fn upload(req: web.Request) -> http.HttpResponse:
    size := save_body("upload.bin") catch problem:
        if problem == http.BODY_TIMEOUT_MESSAGE:
            return http.text(408, "too slow")
        return http.bad_request_response()
    return http.text(200, "saved {size} bytes")

config := web.server_config().with_stream_request_bodies(true)
app := web.new().with_config(config).post("/upload", upload)
```

`read_body_part(max)` returns up to `max` bytes as soon as some arrive, and
nothing at the end.

**Important:** `max_body_bytes` doesn't apply any more. Count what you've read,
and stop when it's too much.

The setting covers every route of the app, and `body` is empty in all of them.

If you leave some of the body unread, the server skips up to 256 KiB of it. With
more than that left, it closes the connection after your response.

HTTP/2 requests are still read whole, and `read_body_part` returns nothing for
them. If you serve both, read `req.raw.body` when the first part is empty.

## Taking over a connection

To speak something other than HTTP after the first request, take the connection:

```pith
fn upgrade(req: web.Request) -> http.HttpResponse:
    return http.take_connection(relay)

fn relay(r: io.BytesReader, w: io.BytesWriter) -> Int!:
    w.write_bytes(bytes.from_string_utf8("HTTP/1.1 101 Switching Protocols\r\n\r\n"))!
    while true:
        got := r.read_bytes(4096)!
        if got.is_empty():
            return 0
        w.write_bytes(got)!
    return 0
```

The server sends nothing. Your function writes the answer, and the connection
closes when it returns. It works over TLS too.

**Important:** the timeouts are cleared when you take over. A silent client can
hold the connection until you decide otherwise.

Read only on the task your function runs on. You can write from another one,
such as a task that copies bytes the other way.

HTTP/2 can't be taken over, and the client gets 501 there.

For WebSockets, use [`websocket.take_connection`](web.md#talk-over-a-websocket).
It does the handshake for you.

## Run a server without std.web

`std.net.http` can serve a connection you've accepted yourself. You bring the
accept loop, the routing, and the limits:

```pith
import std.net.http as http
import std.net.tcp as tcp
from std.net.http import HttpRequestBytes, HttpResponse

fn app(req: HttpRequestBytes) -> HttpResponse:
    if http.get_route(req, "/users/:id") catch false:
        return http.text(200, "user " + req.path_param_or("/users/:id", "id", ""))
    return http.not_found_response()

fn serve(client: Int, config: http.ServerConfig):
    http.serve_connection_fd_with(client, app, config) catch 0

fn main() -> Int!:
    config := (http.server_config()
        .with_read_header_timeout(5000)
        .with_read_body_timeout(60000)
        .with_idle_timeout(60000))
    listener := tcp.listen("127.0.0.1", 8080)!
    while true:
        client := tcp.accept(listener)!
        serving := spawn serve(client, config)
        serving.detach()
    return 0
```

`get_route`, `post_route`, `put_route`, `delete_route` and `patch_route` check
the method and the pattern. `match_route(req, method, pattern)` takes any
method.

| Call | What it serves |
| --- | --- |
| `serve_connection_fd(fd, handler)` | Every request on an accepted socket, then closes it |
| `serve_fd(fd, handler)` | One request, then closes the socket |
| `serve_connection_tls(conn, handler)` | Every request on a TLS connection. You close it |
| `serve_connection(reader, writer, handler)` | A buffered reader and writer |
| `serve_one(reader, writer, handler)` | One request, from a reader and writer. Good for tests |

The three `serve_connection` calls have a `_with` version that takes a config
last.

**Note:** this loop has no cap on connections, no clean shutdown, and it ends if
one `accept` fails. `std.web` takes care of all three, and
[Signals](signals.md#in-your-own-accept-loop) shows a sturdier loop.

### Server configuration

**Important:** `http.server_config()` has no timeouts at all, and neither do the
calls without a config. One client that sends a byte a minute can then hold a
connection forever. On a server that faces the internet, set at least
`with_read_header_timeout`. `std.web` [sets its
own](web.md#timeouts-and-limits).

| Setting | Default | What it limits |
| --- | --- | --- |
| `read_header_timeout_ms` | none | The request head. Falls back to `read_timeout_ms` |
| `read_timeout_ms` | none | Head and body together |
| `read_body_timeout_ms` | none | The body, from the end of the head |
| `write_timeout_ms` | none | The response, handler included, from the end of the head |
| `idle_timeout_ms` | none | The wait for the next request. Falls back to `read_timeout_ms` |
| `max_header_bytes` | 65536 (`MAX_HEADER_BYTES`) | The head. Past it, 431 |
| `max_body_bytes` | 10485760 (`MAX_REQUEST_BODY`) | The body. Past it, 413 |
| `keep_alives` | true | Whether a connection serves more than one request |
| `max_requests_per_conn` | 0, no limit | Requests per connection |
| `stream_request_bodies` | false | Whether your handler [reads the body itself](#streaming-request-bodies) |

Each has a `with_` method, such as `with_max_body_bytes(1048576)`.

The timeouts are deadlines for the whole step, so sending slowly doesn't stretch
them. A request that runs out of time gets 408 if any of it arrived. If none
did, the connection closes. A response that runs out is cut off.

With `serve_connection_with`, there's no socket underneath, so the timeouts do
nothing.

For a socket of your own, `tcp.set_read_deadline(fd, ms)` and
`tcp.set_write_deadline(fd, ms)` set the same kind of limit, and 0 clears it.

### When a handler crashes

A runtime error, such as an index out of range, fails that request with a 500
and closes its connection. The error goes to stderr with the method, path and
stack trace, and the server keeps running. `PITH_BACKTRACE=0` leaves out the
trace.

**Important:** the crashed handler's `defer` blocks don't run, and what it held
isn't freed. A lock it held is released. [Failure
isolation](failure_isolation.md) explains why.

A handler can't tell that its client has gone away. It finishes, and the
response is thrown out.

### Wrap a handler

`http.wrap(handler, middleware)` puts one function around another. Wrap again to
add more:

```pith
fn auth(next: fn(HttpRequestBytes) -> HttpResponse, req: HttpRequestBytes) -> HttpResponse:
    if req.cookie_or("session", "") == "":
        return http.unauthorized_response()
    return next(req)

handler := http.wrap(app, auth)
```

`http.instrument` adds a log line and metrics to every request:

```pith
import std.log as log

logger := log.root().json().with([log.str("service", "api")])
handler := http.instrument(app, logger, "http_api")
```

The metrics start with the name you give: `http_api_requests_total`,
`http_api_in_flight`, `http_api_responses_total_200` for each status, and
`http_api_request_duration_ms`.

### Read a request without serving it

`http.read_request_buffered_bytes(reader)` parses one request, and
`http.read_request_buffered_bytes_into(reader, writer)` sends the body straight
to a writer and gives you the rest, with a `body_size`.

A request that breaks the rules fails, and the reader ends with it: the next read
finds nothing more, because nobody can tell where the next request would start.
The connection stays open, so you can still send a 400. If a read deadline passes
before the head is complete, nothing is lost and you can read again.

You may also come across `text_response`, `html_response`, `json_response`,
`not_found()` and `redirect(url)`. They return a whole response as a string, and
they're kept for old code. Use the [response values](#build-a-response) instead.

## Related reading

- [Web apps](web.md): routes, sessions and the server that calls your handlers.
- [HTML and templates](html.md): what to do before a value goes into a page.
- [TLS](tls.md): the configs that HTTPS clients and servers take.
- [Resilience](resilience.md): retries, rate limits and circuit breakers around
  your calls.
