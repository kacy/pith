# gRPC

Describe your service in a `.proto` file, and Pith generates the messages, a
typed client and a typed server from it. You write one function per RPC.

The example on this page is a small product catalog. To see it run, with the
server and client in one process:

```sh
pith run examples/grpc_catalog.pith
```

```
sku-1: usb-c cable, $9.99, in stock
sku-3: usb hub, $19.00, out of stock
sku-99: NOT_FOUND, no product sku-99
search 'usb': 2 matches, showing 2
  sku-3  usb hub
  sku-1  usb-c cable
search 'usb': 2 matches, showing 1
  sku-3  usb hub
search '': INVALID_ARGUMENT, query is required
```

## Describe the service

This is plain proto3, with nothing special for Pith:

```proto
syntax = "proto3";
package catalog;

enum Category {
  CATEGORY_UNKNOWN = 0;
  ELECTRONICS = 1;
  BOOKS = 2;
  GROCERY = 3;
}

message Product {
  string sku = 1;
  string name = 2;
  double price = 3;
  Category category = 4;
  repeated string tags = 5;
  bool in_stock = 6;
}

message GetProductRequest { string sku = 1; }

message SearchRequest {
  string query = 1;
  int32 max_results = 2;
}

message SearchResponse {
  repeated Product products = 1;
  int32 total = 2;
}

service Catalog {
  rpc GetProduct(GetProductRequest) returns (Product);
  rpc Search(SearchRequest) returns (SearchResponse);
}
```

## Generate the code

The generator is in the Pith repository. Build it once, then run it on your
file:

```sh
pith build tools/protogen/protogen.pith
./tools/protogen/protogen catalog.proto catalog_gen.pith
```

Import `catalog_gen` like any other module. Don't edit it. Change the `.proto`
and generate it again.

| In the `.proto` | In Pith |
| --- | --- |
| `int32`, `int64` and the other integers | `Int` |
| `double`, `float` | `Float` |
| `string`, `bool`, `bytes` | `String`, `Bool`, `Bytes` |
| `repeated T` | `List[T]` |
| `optional T` | `T?`, `none` when it's unset |
| `map<string, V>`, `map<int64, V>` | `Map[String, V]`, `Map[Int, V]` |
| Another message | An optional, `none` when it's missing |
| An enum | `Int`, with a constant for each value, such as `Category_ELECTRONICS` |
| `oneof` | An enum with a payload for each member. Build one with its function, such as `Payment_card(details)` |

There's also an `encode_Product` and a `decode_Product` for each message. The
client and server call them for you.

## Write the server

Write a function for each RPC, and pass them to the generated `serve_Catalog` in
the order they have in the `.proto`:

```pith
import catalog_gen as cat
import std.algo as algo
import std.net.grpc as grpc

# seeded() builds a few products (see the example). the map is built once at
# startup and never written after, so handler tasks read it without a lock.
store := seeded()

fn get_product(req: cat.GetProductRequest) -> cat.Product!grpc.GrpcError:
    if let product = store.get(req.sku):
        return product
    fail grpc.GrpcError(status: grpc.GRPC_NOT_FOUND, message: "no product {req.sku}")

fn search(req: cat.SearchRequest) -> cat.SearchResponse!grpc.GrpcError:
    if req.query == "":
        fail grpc.GrpcError(status: grpc.GRPC_INVALID_ARGUMENT, message: "query is required")
    mut hits: List[cat.Product] := []
    for sku in store:
        if store[sku].name.contains(req.query):
            hits.push(store[sku])
    sorted := algo.sort_by_key(hits, fn(p: cat.Product) => p.name)
    mut shown := sorted
    if req.max_results > 0 and sorted.len() > req.max_results:
        shown = sorted.slice(0, req.max_results)
    return cat.SearchResponse(products: shown, total: sorted.len())

fn main() -> Int!:
    cat.serve_Catalog("0.0.0.0", 50051, get_product, search)!
    return 0
```

To answer with an error, `fail` with a status and a message. The client gets
both.

Requests run at the same time, each on its own task. If your handlers change
something they share, put it in a [`guard` block](guarded_locking.md).

The server takes care of the requests that never reach you:

| Request | Answer |
| --- | --- |
| An RPC you don't have | `UNIMPLEMENTED` |
| A message that doesn't decode | `INVALID_ARGUMENT` |
| A deadline that has already passed | `DEADLINE_EXCEEDED` |
| Anything but `POST` | HTTP 405 |
| A `Content-Type` that isn't `application/grpc` | HTTP 415 |

If a handler crashes, on an index out of range for example, that call fails with
`INTERNAL` and the message `internal error`. The details go to the server's
stderr, and the server keeps running.

## Call it

```pith
import catalog_gen as cat
import std.net.grpc as grpc

fn lookup(client: cat.CatalogClient) -> Int!grpc.GrpcError:
    product := client.GetProduct(cat.GetProductRequest(sku: "sku-1"))!
    print(product.name + " $" + product.price.to_string())

    results := client.Search(cat.SearchRequest(query: "usb", max_results: 10))!
    print(results.total.to_string() + " matches")
    return 0

fn main() -> Int!:
    conn := grpc.dial_h2c("127.0.0.1", 50051)!     # plaintext http/2
    client := cat.new_CatalogClient(conn)
    looked := lookup(client)
    if looked.is_err:
        print(grpc.status_name(looked.err.status) + ": " + looked.err.message)
    conn.close()
    return 0
```

A call that doesn't end in `OK` fails with a `GrpcError`, which has the `status`
and the `message`.

**Note:** the calls are in their own function because dialing fails with a
`String` and calls fail with a `GrpcError`. `!` only passes on the error type
its function declares.

| Dial with | When |
| --- | --- |
| `grpc.dial(host, port)` | TLS, with the system's trusted roots |
| `grpc.dial_with_config(host, port, config)` | TLS, with [a config of yours](#use-tls) |
| `grpc.dial_h2c(host, port)` | No encryption. Local or trusted networks only |

Dial once and reuse the connection. It carries many calls at a time. If one
connection keeps a core busy, `grpc.dial_pool(host, port, n)` opens several and
takes turns.

### Set a deadline

**Important:** the generated client has no timeout, so a call can wait forever.
To limit one, make it through the connection:

```pith
fn get_quickly(conn: grpc.Conn, sku: String) -> cat.Product!grpc.GrpcError:
    request := cat.encode_GetProductRequest(cat.GetProductRequest(sku: sku))
    reply := conn.unary_with_deadline("/catalog.Catalog/GetProduct", request, 1500)!
    return cat.decode_Product(reply) catch:
        fail grpc.GrpcError(status: grpc.GRPC_INTERNAL, message: "bad reply")
```

After 1500 ms, the call fails with `DEADLINE_EXCEEDED`. The server is told the
deadline too, so it can stop early.

`conn.unary_retry(path, request, resilience.retries(3))` tries again when the
server is busy or restarting (`UNAVAILABLE`, `RESOURCE_EXHAUSTED` or `ABORTED`).
[Resilience](resilience.md) covers the policy.

### Send credentials

Set them once on the connection, and every call carries them:

```pith
conn := grpc.dial("catalog.internal", 443)!
conn.set_credentials(["authorization", "Bearer " + token])
```

It's a flat list: a name, then its value, then the next name. For a header on
one call, use `unary_with_headers(path, request, headers)`, or
`unary_with_headers_and_deadline` for both. They're added to the connection's
own.

**Important:** don't send credentials over `dial_h2c`, unless you trust everyone
on the network in between.

## Use TLS

Give the server a certificate and its key:

```pith
cat.serve_Catalog_tls("0.0.0.0", 443, "server.crt", "server.key", get_product, search)!
```

A client needs nothing more than `grpc.dial` if the certificate comes from a
public authority. For one of your own:

```pith
cfg := tls.client_config_with_ca_file("ca.crt")!.with_alpn(["h2"])
defer cfg.close()
conn := grpc.dial_with_config("catalog.internal", 443, cfg)!
```

The config has to offer `h2`. You can close it as soon as the call to dial
returns. [TLS](tls.md#who-closes-a-config) explains why.

For mutual TLS (mTLS), TLS 1.3 enforcement, custom handshake timeouts, or
`with_verify_connection` hooks on the server, build a `tls.Config` and pass it to
`grpc.serve_tls_with_config`, `grpc.serve_body_tls_with_config`, or
`grpc.serve_stream_tls_with_config` (or `h2server.listen_h2_tls_with_config` and
`h2server.listen_h2_tls_streaming_with_config` directly):

```pith no-check
cfg := tls.server_config("server.crt", "server.key")!.require_client_ca_file("ca.crt")!.require_tls13()
defer cfg.close()
grpc.serve_stream_tls_with_config("0.0.0.0", 443, cfg, dispatch)!
```

When `config` has no ALPN protocols configured, the server defaults to
`["h2", "http/1.1"]`. When ALPN is set explicitly (such as `["h2"]`), it is preserved
and must include `"h2"`. The server borrows `config` without closing it. For custom
accept loops that filter connections before the handshake, call
`grpc.serve_stream_connection(fd, dispatch)` or
`grpc.serve_stream_tls_connection(conn, dispatch)`.

## Check who's calling

`grpc.incoming_metadata()` gives a handler the caller's headers, with lowercase
names:

```pith
fn check_caller() -> Bool!grpc.GrpcError:
    token := grpc.bearer_token(grpc.incoming_metadata())
    if jwt.verify_hs256(token, secret, expected).is_err:
        fail grpc.GrpcError(status: grpc.GRPC_UNAUTHENTICATED, message: "sign in first")
    return true

fn get_product(req: cat.GetProductRequest) -> cat.Product!grpc.GrpcError:
    check_caller()!
    if let product = store.get(req.sku):
        return product
    fail grpc.GrpcError(status: grpc.GRPC_NOT_FOUND, message: "no product {req.sku}")
```

**Important:** the generated server has no hook that runs before every handler.
Each one has to make the check itself.

`grpc.incoming_deadline_ms()` is the caller's deadline, on the same clock as
`time.mono_millis()`, and 0 if there isn't one. The server doesn't stop a
handler whose deadline has passed. In long work, check it between steps.

### Wrap every call with an interceptor

If you route calls yourself, one interceptor can cover them all. It works on a
dispatch: a function that takes the RPC's path and the request's bytes, and
returns the reply's bytes.

```pith
fn log_calls(next: fn(String, Bytes) -> Bytes!grpc.GrpcError, path: String, request: Bytes) -> Bytes!grpc.GrpcError:
    print(path)
    return next(path, request)

guarded := grpc.intercept(chat_dispatch, [grpc.authorize(check_token), log_calls])
grpc.serve("0.0.0.0", 50051, guarded)!
```

The first in the list is the outermost. It sees the call first and the reply
last.

| Interceptor | What it does |
| --- | --- |
| `grpc.authorize(verify)` | Passes the caller's metadata to `verify`, and answers `UNAUTHENTICATED` if it returns `false` |
| `grpc.rate_limit(limiter)` | Answers `RESOURCE_EXHAUSTED` when the bucket is empty |
| `grpc.circuit(breaker)` | Answers `UNAVAILABLE` while the breaker is open |

The breaker counts only your server's own failures: `INTERNAL`, `UNAVAILABLE`,
`DATA_LOSS` and `DEADLINE_EXCEEDED`. A caller's bad request doesn't trip it.
Both take the same limiter and breaker as
[`std.web`](web.md#middleware-that-comes-with-it), so HTTP and gRPC can share
one.

In your own, refuse a call with `return grpc.refuse(status, message)`.

`examples/grpc_interceptors.pith` guards a service this way:

```
no token:      UNAUTHENTICATED
with a token:  hello, ada
with a token:  hello, grace
over the rate: RESOURCE_EXHAUSTED
```

**Note:** interceptors work with `serve`, `serve_tls`, `serve_body` and
`serve_body_tls`. They don't wrap streaming servers, and there are none for the
client.

## Stream messages

Mark a side `stream` in the `.proto`, and you choose between two servers.

| Server | How streams look | Good for |
| --- | --- | --- |
| `serve_Catalog` | Lists | Streams that end: search results, batches |
| `serve_Catalog_streaming` | One message at a time | Chats, feeds, anything open-ended |

Both have a `_tls` version.

### As a list

```pith
# rpc ListProducts(SearchRequest) returns (stream Product)
fn list_products(req: cat.SearchRequest) -> List[cat.Product]!grpc.GrpcError:
    return matching_products(req.query)

# rpc BatchAdd(stream Product) returns (SearchResponse)
fn batch_add(reqs: List[cat.Product]) -> cat.SearchResponse!grpc.GrpcError:
    return add_all(reqs)
```

The whole stream is in memory at once.

### One message at a time

With `serve_Catalog_streaming`, a streaming handler gets a call to send and
receive on. Ordinary RPCs keep the shape they had:

```pith
# rpc Tail(SearchRequest) returns (stream Product)
fn tail(req: cat.SearchRequest, call: cat.CatalogTailServerCall) -> Int!grpc.GrpcError:
    for p in matching_products(req.query):
        call.send(p)
    return 0

# rpc Import(stream Product) returns (SearchResponse)
fn import_products(call: cat.CatalogImportServerCall) -> Int!grpc.GrpcError:
    mut n := 0
    while true:
        got := call.recv()!
        if got.done:
            break
        add(got.message)
        n = n + 1
    call.send(cat.SearchResponse(products: [], total: n))
    return 0

cat.serve_Catalog_streaming("0.0.0.0", 50051, get_product, search, tail, import_products)!
```

`send` goes out right away. `done` means the client has finished sending. With a
stream in both directions, mix `recv` and `send` in any order.

Returning ends the call with `OK`, and failing ends it with your status. A
message that doesn't decode comes out of `recv` as `INVALID_ARGUMENT`.

The call also has `metadata()`, `deadline_ms()`, `closing()`, `peer_address()`,
`tls_state()` (returning `tls.ConnectionState?`, or `none` on plaintext `h2c`), and
`finish(status, message)`.

### From the client

A streaming method gives you a handle:

| Call | What it does |
| --- | --- |
| `send(message)` | Sends one message |
| `close_send()` | Says you've finished sending |
| `recv()` | Waits for the next reply. `done` is true at the end, and `message` has the reply until then |
| `recv_response()` | The single reply, when only your side streams |
| `collect()` | Every reply that's left, as a list |
| `close()` | Lets go of the stream. Call it when you're done |

```pith
# rpc Chat(stream Note) returns (stream Note)
fn ask(chat: cat.CatalogChatCall, note: cat.Note) -> cat.Note!grpc.GrpcError:
    chat.send(note)
    got := chat.recv()!
    if got.done:
        fail grpc.GrpcError(grpc.GRPC_UNAVAILABLE, "stream ended early")
    return got.message
```

**Important:** `collect()` waits for the server to finish. On a stream that goes
both ways, call `close_send()` first, or it may never end.

Streams have no deadline of their own. Decide how long one may live, and close
it.

`examples/grpc_reflect.pith` uses all four kinds of RPC. To frame messages by
hand, see `grpc.serve_stream` in `examples/grpc_chat.pith`.

## Shut down cleanly

Call `shutdown.on_signals()` before you serve. On `SIGTERM`, the server stops
accepting and lets running calls finish. `serve` returns how many didn't, and 0
means they all did.

A stream that never ends would hold that up, so poll `closing()`:

```pith
while not call.closing():
    call.send(next_tick())
call.finish_ok()
```

If you don't, the server ends the stream halfway through the grace period, with
`UNAVAILABLE` and the message `grpc: server is shutting down`. The client gets a
real status either way.

`grpc.streams_closed_by_shutdown()` counts the streams the server had to end.
Anything over 0 means a handler that should be polling. [Signals and graceful
shutdown](signals.md#streams-that-never-end) has the timing.

## Statuses

`grpc.status_name(code)` turns a code into its name.

| Constant | Use it when |
| --- | --- |
| `GRPC_OK` | It worked |
| `GRPC_CANCELLED` | The caller gave up |
| `GRPC_UNKNOWN` | Nothing else fits. A reply with no valid status arrives as this |
| `GRPC_INVALID_ARGUMENT` | The request is wrong, whatever state you're in |
| `GRPC_DEADLINE_EXCEEDED` | Time ran out |
| `GRPC_NOT_FOUND` | It doesn't exist |
| `GRPC_ALREADY_EXISTS` | It already exists |
| `GRPC_PERMISSION_DENIED` | The caller is known and isn't allowed |
| `GRPC_RESOURCE_EXHAUSTED` | A limit was reached |
| `GRPC_FAILED_PRECONDITION` | Something else has to happen first |
| `GRPC_ABORTED` | It clashed with another change. The caller can retry |
| `GRPC_OUT_OF_RANGE` | Past the end |
| `GRPC_UNIMPLEMENTED` | You don't have that RPC |
| `GRPC_INTERNAL` | Something went wrong on your side |
| `GRPC_UNAVAILABLE` | Try again shortly |
| `GRPC_DATA_LOSS` | Data is gone |
| `GRPC_UNAUTHENTICATED` | The caller hasn't said who they are |

## Limits

You can't change these yet. They're well above what normal traffic needs.

| Limit | Value | Past it |
| --- | --- | --- |
| One message | 4 MiB | `RESOURCE_EXHAUSTED` |
| The reply to an ordinary call, at the client | 4 MiB | `RESOURCE_EXHAUSTED` |
| Messages in a buffered stream | 65536 | `RESOURCE_EXHAUSTED` |
| A whole buffered request | 10 MiB | The stream is reset |
| Messages inside messages | 100 deep | It doesn't decode |
| Calls at once on a connection | 128 | `REFUSED_STREAM` |
| Connections, with every other HTTP/2 server in the process | 512 | The next one waits |
| `PING`, `SETTINGS` and ignored frames a client takes | 4096 in one second | The connection closes |
| Received data that nobody has read yet, per streaming call | 64 KiB | The sender waits |
| A connection with no open call | 2 minutes | Closed |
| A client that answers nothing, not even a `PING` | 2 minutes | Dropped |
| Waiting for a peer that won't take data | 30 seconds | The stream is cancelled |

A request that's cut off, or a second message where one was expected, gets
`INVALID_ARGUMENT`. A stream that ends in the middle of a message fails with
`INTERNAL`, even if the status said `OK`.

The server also has HTTP/2's [flood limits](web.md#http2-limits).

## What isn't here yet

- `bool` and `fixed` map keys. The generator stops and names the feature.
- Google's well-known types other than `Timestamp`, `Duration`, `Empty` and the
  wrappers.
- proto2.
- Message compression.
- Trailing metadata, the headers that come after a reply.
- Stopping a handler when its deadline passes.

Client calls are traced and counted once you call `obs.init()`, as
`rpc_client_requests_total` and `rpc_client_duration_ms`. The server doesn't
measure itself. Do that in an interceptor or your handlers.

## Related reading

- [Signals and graceful shutdown](signals.md): what happens to streams on
  `SIGTERM`.
- [TLS](tls.md): certificates, private authorities and client certificates.
- [Resilience](resilience.md): the retry policy, limiter and breaker used here.
- [Passwords and tokens](auth.md): checking a bearer token.
