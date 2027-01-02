# Web apps

`std.web` is Pith's web framework. You give it routes and handlers, and it runs
the server: one task per connection, with timeouts, size limits and metrics
already on.

It also has sessions, sign-in, CSRF and CORS protection, static files,
WebSockets and HTTP/2. Requests and responses come from `std.net.http`, which
[HTTP servers and clients](http_apps.md) covers.

If you're new to it, [A page to look at](book/web.md) builds a small app from
scratch.

## Start a server

```pith
import std.net.http as http
import std.web as web

fn main() -> Int!:
    app := web.new().get("/", fn(req: web.Request) => http.text(200, "hello"))
    app.listen("0.0.0.0", 8080)!
    return 0
```

```sh
curl http://127.0.0.1:8080/
```

```
hello
```

`listen` binds the address and serves until the program is told to stop. It
returns when a [shutdown](#shut-down-cleanly) finishes.

`web.new()` starts you off with two routes: `GET /healthz`, which answers `ok`
for your load balancer, and `GET /metrics`. `web.bare()` has only `/healthz` and
records no metrics.

**Important:** `/metrics` is open to anyone who can reach the server. If that's
the internet, put a guard on it with [`group`](#guard-some-of-your-routes).

## Add routes

There's a method for each verb: `get`, `post`, `put`, `patch`, `delete` and
`head`. Use `handle(method, pattern, handler)` for anything else.

Each one returns a new app, so you can chain them:

```pith
app := (web.new()
    .get("/", home)
    .get("/users/:id", show)
    .post("/users", create))
```

A chain that spans lines needs the parentheses. You can also assign as you go:

```pith
mut app := web.new()
app = app.get("/", home)
app = app.get("/users/:id", show)
```

**Note:** the first route that matches wins, in the order you added them. With
`/users/:id` first, a later `/users/me` never runs. Put specific paths before
general ones.

A trailing slash doesn't matter. `/users/42` and `/users/42/` reach the same
route.

### What a request without a handler gets

| Request | Answer |
| --- | --- |
| A path no route has | `404 Not Found` |
| A path you have, under a method you don't | `405 Method Not Allowed`, with an `Allow` header |
| `HEAD` on a `GET` route | The `GET` handler's headers, including `Content-Length`, and no body |
| `OPTIONS` on a path you have | `204`, with an `Allow` header |
| `OPTIONS *` | `200`, with every method the app uses in `Allow` |
| A handler that crashes, such as an index out of range | `500`, and [the server keeps running](failure_isolation.md) |

If you can answer `HEAD` without building the body, add a `head` route for the
path. It wins over the `GET` one.

Middleware runs for both kinds of `OPTIONS`. It doesn't run for a 404 or a 405.

## Take parameters from the path

Start a segment with `:` to capture it, and read it by name:

```pith
fn show(req: web.Request) -> http.HttpResponse:
    return http.text(200, "user " + req.param("id"))

app := web.new().get("/users/:id", show)
```

To capture the rest of the path, start the last segment with `*`. For
`/files/*path`:

| Request | `req.param("path")` |
| --- | --- |
| `/files` | `""` |
| `/files/a.txt` | `"a.txt"` |
| `/files/docs/a.txt` | `"docs/a.txt"` |

### Percent-encoding

The path is split on `/` first, and each piece is decoded after that:

- `/files/:name` matches `/files/a%2Fb`, and `name` is `"a/b"`. The encoded
  slash doesn't make a new segment.
- `/café` matches a request for `/caf%C3%A9`, and `/api` matches `/%61pi`.
- `%20` is a space and `+` stays a `+`. Only query strings and form bodies use
  `+` for a space.

**Important:** a captured value can hold a slash or `..` that was encoded in the
request. Check it before you use it as a file name, or let
[`static`](#serve-static-files) do the work.

### Canonical paths

An untidy path gets a `301` to the tidy one, with the query string kept, before
any route or middleware sees it. `/a//b`, `/a/./b` and `/a/x/../b` all go to
`/a/b`, and a trailing slash is kept.

An encoded dot counts as a dot, so `/a/%2e%2e/b` goes to `/b`. A path can't
climb above `/`: `/../etc/passwd` goes to `/etc/passwd`, on your site.

`http.clean_path(path)` gives you the tidy form and `http.path_is_clean(path)`
checks for it.

## Read the request

| Call | What you get |
| --- | --- |
| `req.param(name)` | A path parameter, or `""` |
| `req.query(name)` | A query-string value, or `""` |
| `req.query_or(name, fallback)` | The same, with a fallback for missing or empty |
| `req.form_value(name)` | A form field, from the body and then the query string, or `""` |
| `req.header(name)` | A header, or `""` |
| `req.body()` | The body as text |
| `req.is_json()` | Whether `Content-Type` is `application/json` |
| `req.method()`, `req.path()` | The method and the path, without the query string |
| `req.peer_ip()`, `req.peer_address()` | The client's IP, or `ip:port` |
| `req.value(key)` | Something a middleware attached, or `""` |

For cookies, uploads and raw bytes, use `req.raw`, the `std.net.http` request
underneath.

**Note:** the peer is whoever holds the other end of the connection. Behind a
proxy, that's the proxy. In a task your handler spawned, it's `""`.

A body field counts only on `POST`, `PUT` and `PATCH`.
[Forms](http_apps.md#forms) has the parsing rules and the calls that return
every value.

## Accept JSON

Describe the body as a struct, and `web.parse[T]` fills it in. The fields have
to be `pub`:

```pith
import std.json as json
import std.net.http as http
import std.web as web

struct NewUser:
    pub name: String
    pub age: Int

fn create_user(req: web.Request) -> http.HttpResponse:
    if not req.is_json():
        return http.text(415, "send application/json")
    user := web.parse[NewUser](req) catch problem:
        return http.text(400, problem.message)
    body := json.encode_value(user) catch problem:
        return http.text(500, problem)
    return http.json(201, body)
```

```sh
curl -H 'Content-Type: application/json' -d '{"name": "ada", "age": 36}' http://127.0.0.1:8080/users
curl -H 'Content-Type: application/json' -d '{"name": "ada"}' http://127.0.0.1:8080/users
```

```
{"name":"ada","age":36}
missing int field: age
```

A handler returns a response and can't fail, so catch the error and turn it into
a 400.

`json.encode_value` turns a struct into JSON text. It fails when values are nested more
than 256 deep, as in a struct that holds itself in a cycle.

### What a field can be

| Type | In the JSON |
| --- | --- |
| `Int`, sized ints (`Int8`..`UInt64`, `UInt`) | An integer in range. `1.5` or overflow is an error |
| `Float` | Any number, `3` and `-2.5e-3` included |
| `String`, `Bool` | The same |
| `Int?`, `String?` and so on | The same, or `none` when the key is missing or `null` |
| A field with a default | The same, or the default when the key is missing or `null` |
| Another struct | An object |
| Unit or payload-carrying enum | Tagged string or object (see JSON attributes below) |
| `List[T]` / `List[T?]` | An array of supported element types (optionals allow `null`) |
| `Map[String, T]` / `Map[String, T?]` | An object whose keys are data |

Keys your struct doesn't mention are ignored by default; add `@json(deny_unknown)` on
the struct to reject unknown keys during decoding. A key repeated in a map keeps its
last value.

### JSON attributes and payload-carrying enums

Struct declarations, fields, enum declarations, and enum variants accept `@json(...)`
(see [JSON](json.md) for full examples, DOM pool APIs, and scalar scanners):

- On a struct: `@json(deny_unknown)` rejects unexpected keys in `json.decode` / `json.decode_text`.
- On a struct field:
  - `@json(rename = "wire_name")` maps the field to a different JSON key.
  - `@json(omit_empty)` omits `none`, empty `String`, empty `List`, or empty `Map` on encode.
  - `@json(skip)` excludes the field from both encode and decode (when decoding, a skipped field must have a default value or an optional type; private fields and guarded fields marked `@json(skip)` are allowed).
- On an enum:
  - Default (external tagging): unit variants encode as `"Variant"`, single-payload variants as `{"Variant": value}`, and multi-payload variants as `{"Variant": [a, b]}`.
  - Adjacent tagging (`@json(tag = "type", content = "data")`): unit variants encode as `{"type": "Variant"}`, payload variants as `{"type": "Variant", "data": ...}`.
  - Internal tagging (`@json(tag = "type")`): unit variants encode as `{"type": "Variant"}`, single-struct-payload variants flatten their fields alongside `"type"` (the struct cannot have a wire field named `"type"`).
  - On any enum variant: `@json(rename = "wire_variant")` renames the variant tag.

An error inside a list, map, or enum says where it is, as in
`items[1]: missing string field: sku` or `expected int element: scores.bob`.

These don't decode:

- `NaN` and `Infinity`, or a number too big for a 64-bit float.
- A document nested 128 levels deep or more.
- A `Map` with keys other than `String`, tuples, sets, nested optionals (`T??`), or
  unskipped private, weak, or guarded fields. The compiler refuses these. Use `json.parse`
  and read the document by hand.

If you already have the text, call `json.decode_text[T](text)`; if you have
UTF-8 `Bytes`, call `json.decode[T](data)`.

`json.encode_value(value)` writes the types in the table, and the compiler refuses the
rest. The fields come in the order of the struct, and the keys of a map are sorted. A
`none` is written as `null` (unless `@json(omit_empty)` is set), and so are `NaN` and
the infinities. An unskipped private field is a compile error, so no field is left out
of the text by accident. For JSON whose shape isn't fixed, build a tree with
`json.make_object` and `json.object_set`, and write it with `json.encode`.

### The JSON node pool

`json.parse(text)` returns a number, a handle into a pool that belongs to the
current task. `json.parse_bytes(data)` parses UTF-8 `Bytes` directly without
copying to a `String`, returning `-1` on a parse or UTF-8 error. Your handlers
don't have to think about the pool: the server empties it after each request,
and `web.parse` cleans up after itself.

If you call `json.parse` in a long-running task outside a request, the pool
grows until you say otherwise. Put a scope around the work:

```pith
scope := json.open_scope()
defer json.close_scope(scope)
root := json.parse(text)
name := json.object_get_string(root, "name")
```

Copy out the strings and numbers you need before the scope closes. They're safe
to keep. A handle isn't: read one after its scope closed and you get `invalid`.
Scopes nest, and closing an outer one closes the ones inside it.

`std.toml` has the same pool and the same two calls.

## Send a response

```pith
http.text(200, "ok")
http.json(200, body)
http.html(200, "<h1>hi</h1>")
http.no_content()
http.not_found_response()
```

[Responses](http_apps.md#build-a-response) lists the rest, with headers and
cookies.

### Send HTML safely

`http.html` sends exactly what you give it. If a value came from outside your
program, escape it, or it can carry a `<script>` into your page. That includes
query and path parameters, headers, and anything in your database that arrived
in a request once.

For a fragment, call `html.escape`:

```pith
import std.html as html

fn greet(req: web.Request) -> http.HttpResponse:
    return http.html(200, "<h1>hello, " + html.escape(req.param("name")) + "</h1>")
```

For a page, use `std.template`. It escapes every value for the place it lands,
without being asked:

```pith
import std.template as template

fn greet_page(page: template.Template, req: web.Request) -> http.HttpResponse:
    ctx := template.context().set("name", req.param("name"))
    return http.html(200, template.render(page, ctx) catch "")
```

Compile your templates once, at startup. A syntax error then stops the program
from starting, where otherwise it would be a 500 on somebody's request.

[HTML and templates](html.md) covers URLs, attributes, scripts and the places
where escaping isn't enough.

**Note:** `http.html` sends `Content-Type: text/html` with no charset. Put
`<meta charset="utf-8">` in the page.

### Redirect somewhere the request asked for

A login page often gets a `next` parameter saying where to go afterwards. Send
the browser there with `web.local_redirect`:

```pith
fn after_login(req: web.Request) -> http.HttpResponse:
    return web.local_redirect(req.query("next"), "/")
```

It answers 303 to `next` only when that's a path on your site: one leading `/`,
not `//` or `/\`, and no control characters. Otherwise it uses the fallback.

**Important:** don't pass a value from the request to `http.redirect_response`.
Anyone could make a link to your site that lands on theirs. `web.is_local_path`
is the check on its own.

### Stream a response

To send a body as you produce it, return `http.stream_response` with the headers
and a function that writes the rest:

```pith
import std.bytes as bytes
import std.io as io

fn ticks(out: io.BytesWriter) -> Int!:
    for i in 0..3:
        out.write_bytes(bytes.from_string_utf8("tick {i}\n"))!
    return 0

fn feed(req: web.Request) -> http.HttpResponse:
    return http.stream_response(http.response(200).content_type("text/plain"), ticks)
```

```
tick 0
tick 1
tick 2
```

The headers go through your middleware first, and then the function runs on the
same task. If it fails, or the client leaves, the response stops there and the
client can tell it was cut short.

To read a stream from the other side, see [Read a response as it
arrives](http_apps.md#read-a-response-as-it-arrives).

## Wrap handlers in middleware

A middleware takes the rest of the chain and the request, and returns a
response:

```pith
fn logging(next: fn(web.Request) -> http.HttpResponse, req: web.Request) -> http.HttpResponse:
    print(req.method() + " " + req.path())
    return next(req)

app := web.new().use_mw(logging).use_mw(auth).get("/", home)
```

Work before `next` sees the request, and work after it sees the response. Return
without calling `next` and the handler never runs.

The first one you add is the outermost. Here a request goes through `logging`,
then `auth`, then `home`, and the response comes back the other way. Middleware
wraps every route, including `/healthz` and `/metrics`.

### Guard some of your routes

`group` binds a middleware to a path prefix, so your public routes stay public:

```pith
app := (web.new()
    .post("/login", handle_login)
    .group("/api", require_token)
    .get("/api/me", handle_me))
```

`/login` and `/healthz` are open. Everything under `/api` goes through
`require_token`, inside any app-wide middleware.

The prefix covers itself and everything below it. `/api` covers `/api` and
`/api/me`, and doesn't cover `/apiary`. Spelling a path with `%` escapes doesn't
get around a group.

### Hand a value to the handler

A guard usually finds out who's calling. Attach that with `with_value` (which
returns a copy and leaves the original request unchanged), and read it back with
`value`:

```pith
fn require_token(next: fn(web.Request) -> http.HttpResponse, req: web.Request) -> http.HttpResponse:
    session := jwt.verify_hs256(req.raw.bearer_token() catch "", secret, expected) catch:
        return http.unauthorized_response()
    return next(req.with_value("user", session.subject()))

fn handle_me(req: web.Request) -> http.HttpResponse:
    return http.response(200).json_body(json.of("user", req.value("user")))
```

`examples/web_auth.pith` runs this end to end, with the requests a bad token
gets back. [Passwords and tokens](auth.md) covers `secret` and `expected`.

### Middleware that comes with it

| Middleware | What it does |
| --- | --- |
| `web.access_log` | Logs one line per request to stderr |
| `web.max_body(bytes)` | Answers 413 to a longer body |
| `web.rate_limit(limiter)` | Answers 429 when the bucket is empty |
| `web.circuit(breaker)` | Answers 503 while a breaker is open. A 5xx counts as a failure |
| `session.middleware(store)` | Loads and saves the [session](#remember-a-visitor-with-a-session) |
| `csrf.middleware(guard)` | Refuses [cross-site](#refuse-cross-site-requests) changes |
| `cors.middleware(policy)` | Lets [other origins](#let-another-origin-read-your-responses) read responses |
| `auth.require(guard)` | Turns away anyone who isn't [signed in](#sign-people-in) |

The limiter and breaker come from [Resilience](resilience.md).

Order matters for the last four. Add CORS first, then the session, then CSRF,
and bind `auth.require` with `group`.

## Remember a visitor with a session

`std.web.session` keeps data about a visitor on the server and gives the browser
an ID in a signed cookie. Ending a session deletes it, so a sign-out takes
effect at once.

```pith
import std.bytes as bytes
import std.web as web
import std.web.session as session

fn main() -> Int!:
    store := session.store(bytes.from_string_utf8(env("SESSION_SECRET")))!
    app := web.new().use_mw(session.middleware(store)).post("/login", log_in)
    app.listen("0.0.0.0", 8080)!
    return 0
```

The secret signs the cookie. It must be at least 32 bytes, and `store` fails if
it isn't. Keep it in the environment, out of your source. Changing it signs
everybody out.

Build the store once in `main`, and let your handlers capture it.

| Call | What it does |
| --- | --- |
| `store.set(req, key, value)` | Stores a string. Creates the session if there isn't one |
| `store.get(req, key)` | The value, or `""` |
| `store.get_or(req, key, fallback)` | The value, or a fallback |
| `store.has(req, key)`, `store.keys(req)` | What's in the session |
| `store.remove(req, key)` | Drops one key |
| `store.active(req)` | Whether this visitor has a session |
| `store.rotate(req)` | Moves the session to a new ID, contents included |
| `store.destroy(req)` | Ends the session and clears the cookie |
| `store.count()`, `store.sweep()` | How many sessions there are, and drop the expired ones now |

Values are strings, and a key can't be empty or hold a newline. A visitor who
never has anything stored gets no session and no cookie.

**Important:** `set` and `rotate` return `false` when the store is full. Check,
and answer 503. Don't send a page that assumes the write worked.

### Change the cookie

The cookie is `HttpOnly`, `Secure` and `SameSite=Lax`, with `Path=/`. It holds
the ID and a signature, and none of your data.

| Method | Default | What it sets |
| --- | --- | --- |
| `.ttl(seconds)` | 86400 (one day) | How long an unused session lives. Each visit extends it |
| `.cookie_name(name)` | `pith_session` | The cookie's name |
| `.path(value)` | `/` | The cookie's `Path` |
| `.same_site(value)` | `Lax` | `Lax`, `Strict` or `None` |
| `.insecure_over_http()` | off | Drops `Secure`, for local development |

**Important:** without `Secure`, any network between the browser and you can
steal the session. Never call `insecure_over_http()` in production.

### Rotate the ID when someone signs in

Call `store.rotate(req)` at the top of a successful login, before you record who
it is. [`guard.sign_in`](#sign-people-in) does this for you.

If you skip it, an attacker can plant a session ID in someone's browser, wait
for them to sign in, and then use that same ID as them. Rotating retires the
planted ID.

### How many sessions fit

Sessions live in this process's memory, shared by all its tasks. Restarting the
program signs everybody out.

Another copy of your program can't see them. If you run two behind a load
balancer, a visitor who reaches the other one is signed out. Run one, use sticky
sessions, or keep the state somewhere both can reach.

There's room for 100,000 sessions in the process, across every store. After
that, a request that needs a new one can't have it.

A login form needs a session before anyone has signed in, to hold its CSRF
token. A flood of visitors could fill the store that way, so values like that go
in with `store.set_provisional(req, key, value)`. A session with only
provisional values lives for at most an hour (`session.PROVISIONAL_TTL`) and is
evicted first, oldest first, when the store is full. `set` or `rotate` turns it
into a full session, and full sessions are never evicted.

## Sign people in

`std.web.auth` connects a session to a person. This is a whole login, with the
[CSRF protection](#refuse-cross-site-requests) a form needs:

```pith
import std.bytes as bytes
import std.crypto.password as password
import std.net.http as http
import std.web as web
import std.web.auth as auth
import std.web.csrf as csrf
import std.web.session as session

struct Site:
    door: auth.Guard
    forms: csrf.Guard
    # a real app looks this up by username
    stored_hash: String

fn login_form(site: Site, req: web.Request) -> http.HttpResponse:
    token := site.forms.token(req)
    return http.html(200, "<form method=\"post\">" +
        "<input type=\"hidden\" name=\"csrf_token\" value=\"" + token + "\">" +
        "<input name=\"user\"><input name=\"password\" type=\"password\">" +
        "<button>Sign in</button></form>")

fn log_in(site: Site, req: web.Request) -> http.HttpResponse:
    name := req.form_value("user")
    if name != "ada" or not password.verify(req.form_value("password"), site.stored_hash):
        return http.unauthorized_response()
    if not site.door.sign_in(req, name):
        return http.text(503, "try again shortly")
    return http.response(303).header("Location", "/app/me")

fn main() -> Int!:
    store := session.store(bytes.from_string_utf8(env("SESSION_SECRET")))!
    site := Site(auth.guard(store), csrf.guard(store), password.hash("correct horse battery staple")!)
    mut app := web.new()
    app = app.use_mw(session.middleware(store))
    app = app.use_mw(csrf.middleware(site.forms))
    app = app.get("/login", fn(req: web.Request) => login_form(site, req))
    app = app.post("/login", fn(req: web.Request) => log_in(site, req))
    app = app.group("/app", auth.require(site.door))
    app = app.get("/app/me", fn(req: web.Request) => http.text(200, "hello " + req.value("user")))
    app.listen("127.0.0.1", 8080)!
    return 0
```

To try it over plain HTTP on your own machine, add `.insecure_over_http()` to
the store. Here's what it answers:

| Request | Answer |
| --- | --- |
| `GET /app/me`, not signed in | `401 Unauthorized` |
| `POST /login` without the token | `403 Forbidden`, `csrf token missing or invalid` |
| `POST /login` with the wrong password | `401 Unauthorized` |
| `POST /login` with the right one | `303 See Other`, to `/app/me` |
| `GET /app/me` after that | `hello ada` |

Give an unknown user and a wrong password the same answer, so nobody can use the
form to find out who has an account.

| Call | What it does |
| --- | --- |
| `guard.sign_in(req, subject)` | Rotates the session ID and the CSRF token, then records who it is. `false` when the store is full |
| `guard.sign_out(req)` | Ends the session on the server |
| `guard.user(req)` | Who's signed in, or `""` |
| `guard.signed_in(req)` | Whether anyone is |
| `guard.redirect_to(path)` | Sends people who aren't signed in there with a 303, where the default is a 401 |
| `auth.require(guard)` | The middleware. It has to run inside the session middleware |

`require` also puts the subject on the request, so handlers can read
`req.value("user")`.

Use `redirect_to` for pages. Leave it off for a JSON API, because a script can't
do much with a redirect to a login form.

**Note:** having a session isn't the same as being signed in. A visitor with a
shopping cart has one, and `require` still turns them away.

There's no user table in here, and nothing that checks a password. Your app does
the lookup, and [`std.crypto.password`](auth.md#store-a-password) does the
checking.

### Slow down password guessing

Put a rate limiter in front of the login route:

```pith
app = app.group("/login", web.rate_limit(resilience.rate_limiter(5, 10)))
```

**Important:** that's one bucket for every caller. It caps the total number of
attempts, but one busy client can use it all up and lock everyone else out until
it refills. To limit each client, keep a limiter per `req.peer_ip()` in your own
middleware and cap how many you hold, or have a proxy do it.

## Refuse cross-site requests

A browser sends your cookies with a request even when another site's page caused
it. That page could submit a form to you as your signed-in user. `std.web.csrf`
stops that by asking for a token only your own pages can read.

```pith
import std.web.csrf as csrf

protection := csrf.guard(store)
app = app.use_mw(session.middleware(store))
app = app.use_mw(csrf.middleware(protection))
```

Add it after the session middleware, because the token lives in the session.

`GET`, `HEAD`, `OPTIONS` and `TRACE` pass through. Everything else has to send
the token, or it gets a 403.

**Important:** never change anything in a `GET` handler. The middleware lets it
through, and so do browsers.

### Send the token

In a form, put `protection.token(req)` in a hidden field called `csrf_token`:

```pith
fn render_form(req: web.Request) -> http.HttpResponse:
    return http.html(200, "<input type=hidden name=csrf_token value=" + protection.token(req) + ">")
```

From JavaScript, send it in the `X-CSRF-Token` header. The middleware puts a
copy in a cookie called `csrf_token` that your script can read from
`document.cookie`.

The token is made the first time you ask for it, and stays the same after that.
Signing in replaces it, so read it again afterwards.

**Note:** a urlencoded form over 64 KiB isn't searched for the token. Send it in
the header.

`.header_name(n)`, `.field_name(n)` and `.cookie_name(n)` rename the three
places.

### Why SameSite isn't enough

The session cookie is `SameSite=Lax`, which stops most of this by itself. You
still want the token, because `Lax` doesn't cover:

- Another subdomain of your site. A page on `evil.example.com` counts as the
  same site as `app.example.com`.
- Old browsers that ignore `SameSite`, and sessions you set to `SameSite=None`.
- A cookie you wrote yourself without `SameSite`. For its first two minutes,
  Chrome sends one with a cross-site form post.

The copy in the cookie is a convenience. The check is always against the
session, so a cookie an attacker planted matches nothing.

## Let another origin read your responses

A browser won't let a page's JavaScript read a response from another origin
unless that server allows it. `std.web.cors` says which origins you allow, and
answers the `OPTIONS` preflight browsers send first:

```pith
import std.web.cors as cors

policy := cors.origins(["https://app.example.com"]).max_age(600)
app := web.new().use_mw(cors.middleware(policy)).get("/api/items", list_items)
```

Pick the constructor with care, because it's the security decision:

| Constructor | Who can read | With the user's cookies |
| --- | --- | --- |
| `cors.any_origin()` | Everyone. For a public, read-only API | No |
| `cors.origins(list)` | The origins you list | No |
| `cors.credentialed_origins(list)` | The origins you list | Yes |

**Important:** every origin in `credentialed_origins` can act as your signed-in
user. Keep the list short. There's no wildcard, and `"*"` in the list matches
nothing.

An origin is compared whole: scheme, host and port. `https://app.example.com`
doesn't match a subdomain, another port, or `http://`.

| Method | Default | What it sets |
| --- | --- | --- |
| `.methods(names)` | `GET`, `HEAD`, `POST`, `PUT`, `PATCH`, `DELETE`, `OPTIONS` | Methods a page may use |
| `.headers(names)` | `Content-Type`, `Authorization` | Request headers it may send |
| `.expose(names)` | none | Response headers it may read |
| `.max_age(seconds)` | not sent | How long a browser may remember the preflight |

Add this middleware first, outside anything that can answer 401. Otherwise a
plain 401 shows up in the browser's console as a CORS error, and you go looking
in the wrong place.

An origin you didn't allow gets a 403 for its preflight. An ordinary request
from it still runs, and the browser keeps the answer from the page.

**Important:** CORS controls who can read. It doesn't stop a request from being
made, and it isn't a replacement for [CSRF
protection](#refuse-cross-site-requests).

## Serve static files

```pith
app := web.new().static("/assets", "public")
```

`GET /assets/app.js` answers with `public/app.js`. You get:

- `Content-Type` from the extension, or from the first 512 bytes when the
  extension isn't known.
- `Last-Modified`, `ETag` and `304` answers, so browsers don't download a file
  twice.
- Range requests, for video and resumed downloads.
- `index.html` for a directory, and 404 if there isn't one. Directories are
  never listed.

Nothing outside the directory is served. An encoded slash or backslash gets 404,
and so does a symbolic link that leads out.

**Important:** everything inside it is served, hidden files too. Keep a `.env`
or a `.git` out of that directory.

[Serve files](http_apps.md#serve-files) has the details, and the calls to use
from your own handler.

## Serve Markdown as pages

`std.web.pages` renders a directory of Markdown files into a layout template:

```pith
import std.web.pages as pages

# layout is a compiled template, such as template.load("layout.html")
app := web.new().get("/docs/*path", pages.handler("docs", layout))
```

Raw HTML in the files shows up as text, and nothing outside the directory is
served. [Markdown](markdown.md#pages-in-stdweb) covers the layout and front
matter.

## Ask for a password without a login page

`req.raw.basic_auth()` reads an `Authorization: Basic` header, and
`http.basic_auth_challenge(realm)` is the 401 that makes a browser ask:

```pith
import std.crypto.subtle as subtle

fn admin(req: web.Request) -> http.HttpResponse:
    creds := req.raw.basic_auth() catch:
        return http.basic_auth_challenge("admin")
    if not subtle.equal(bytes.from_string_utf8(creds.password), expected):
        return http.basic_auth_challenge("admin")
    return http.text(200, "hello " + creds.user)
```

**Important:** compare secrets with `subtle.equal`. `==` stops at the first
difference, and the time that takes tells an attacker how much they got right.

## Talk over a WebSocket

Return `websocket.take_connection` with the request and a function that runs the
session:

```pith
import std.net.websocket as websocket

fn echo(ws: websocket.WebSocket) -> Int!:
    while true:
        text := ws.recv_text() catch:
            break
        ws.send_text("echo: {text}")!
    return 0

fn upgrade(req: web.Request) -> http.HttpResponse:
    return websocket.take_connection(req.raw, echo)

app := web.new().get("/ws", upgrade)
```

The server sends the handshake, runs `echo` on the connection's task, and closes
the connection when it returns. A request that isn't a WebSocket upgrade gets a
400.

**Important:** the upgrade doesn't look at the `Origin` header, and CSRF
protection doesn't cover it because it's a `GET`. If the session trusts a
cookie, compare `req.header("Origin")` with your own origin before you upgrade.

`recv` and `send` carry bytes, and `recv_text` and `send_text` carry strings.
There's also `ping` and `close(code, reason)`.

Any task can send, and messages from two tasks never mix. Only one task at a
time should receive. `examples/websocket_chat.pith` is a chat room built that
way.

A message can be up to 16 MiB. A bigger one closes the connection with code
1009, and text that isn't valid UTF-8 closes it with 1007.

**Note:** a session from `websocket.from_buffered` writes through a buffer that
belongs to one task. Use it only there.

## Timeouts and limits

Every app starts with limits, so one slow or greedy client can't tie up the
server:

| Setting | Default | What it limits |
| --- | --- | --- |
| `read_header_timeout_ms` | 5000 | The whole request head, from its first byte |
| `read_body_timeout_ms` | 60000 | The whole body, from the end of the head |
| `idle_timeout_ms` | 5000 | The wait for the next request on an open connection |
| `read_timeout_ms` | none | Head and body together |
| `write_timeout_ms` | none | The response, handler included, from the end of the head |
| `max_header_bytes` | 65536 (64 KB) | The request head. Past it, 431 |
| `max_body_bytes` | 10485760 (10 MB) | The request body. Past it, 413 |
| `keep_alives` | true | Whether a connection serves more than one request |
| `max_requests_per_conn` | 0, no limit | Requests per connection |
| `max_connections` | 0, which means 512 | Connections at once |

To change one, start from `web.server_config()`:

```pith
config := (web.server_config()
    .with_read_timeout(30000)
    .with_write_timeout(30000)
    .with_max_body_bytes(1048576))
app := web.new().with_config(config).get("/", home)
```

**Important:** there's no time limit on the response, which includes the time
your handler takes, unless you set `with_write_timeout`.

These are totals. A client that sends one byte every few seconds still runs out
of time. Each read also has to make progress within 5 seconds, or within your
longest read, header or idle timeout if that's longer. A config with no read
timeouts at all turns that off too.

A request that runs out of time gets `408 Request Timeout`, and its connection
closes. One that never sent anything is closed without an answer. A response
that runs out of time is cut off.

If you take big uploads, raise the body timeout with
`with_read_body_timeout(ms)`. The default is enough for 10 MB at about 170 KB/s,
and 0 turns it off.

### Allow less on some routes

`web.max_body` lowers the size limit for a prefix:

```pith
app := web.new().group("/avatars", web.max_body(262144)).post("/avatars", upload)
```

It can't raise the limit. The server has already read the body by then, up to
`max_body_bytes`.

### When the server is full

`listen` and `listen_tls` serve 512 connections at once between them, across the
whole process. One more gets `503 Service Unavailable` with `Retry-After: 1`,
straight away. Over TLS it's closed before the handshake.

The server keeps answering while it's full, so your load balancer finds out and
tries another copy.

A client that had already sent its request may see a connection error where
you'd expect the 503. To know what happened, watch
[`http_server_connections_refused_total`](#metrics).

If the listener itself breaks and stops accepting, `listen` fails instead of
leaving you with a server nobody can reach. Let your process manager restart it.

## HTTP/2 and TLS

The same app runs over HTTP/2. Only the call at the end changes:

```pith no-check
# http/2 over tls, or http/1.1 for a client that asks for it
app.listen_tls("0.0.0.0", 8443, "cert.pem", "key.pem")!

# http/2 without tls, for behind a proxy that handles certificates
app.listen_h2c("0.0.0.0", 8080)!
```

`cert.pem` and `key.pem` are the certificate chain and its private key.
[TLS](tls.md) covers the formats.

Over `listen_tls`, an HTTP/2 connection uses your `max_header_bytes`,
`max_body_bytes`, and your idle, body and write timeouts. `listen_h2c` uses the
fixed limits below and ignores your config.

The timeouts work a little differently here, because one connection carries many
requests:

- The idle timeout counts only while no request is open. A slow handler or a
  long stream can take as long as it needs.
- The write timeout limits each write to the connection, not a whole response.
- A body that runs out of time gets `408`, and the other requests on the
  connection carry on.

If a client goes quiet for a minute with a request open, the server sends it a
`PING`. One that's still there answers, and nothing happens. One that sends
nothing for two minutes is gone, and its connection closes.

### HTTP/2 limits

| Limit | Value | Past it |
| --- | --- | --- |
| Requests at once on a connection | 128 | `REFUSED_STREAM` |
| Request body | 10 MB | Stream reset, `ENHANCE_YOUR_CALM` |
| Request bodies held in memory for one connection | 32 MB, plus one more body | The other uploads wait |
| Body data that a handler hasn't read yet, per request | 64 KB | The client waits |
| Header fields per request | 100 | Stream reset, `ENHANCE_YOUR_CALM` |
| Headers per request, decoded | 64 KB. `max_header_bytes` can lower it, not raise it | Stream reset, `ENHANCE_YOUR_CALM` |
| Headers per request, compressed | 80 KB, in at most 64 `CONTINUATION` frames | `GOAWAY` |
| Stream resets, net of finished requests | 256 | `GOAWAY` (`ENHANCE_YOUR_CALM`) |
| `PING`, `SETTINGS` and ignored frames | 4096 in one second | `GOAWAY` (`ENHANCE_YOUR_CALM`) |
| `WINDOW_UPDATE` frames, past what the data sent accounts for | 1024 | `GOAWAY` (`ENHANCE_YOUR_CALM`) |
| Empty `DATA` frames | 64 | `GOAWAY` (`ENHANCE_YOUR_CALM`) |
| One frame | 16 KiB | `GOAWAY` (`FRAME_SIZE_ERROR`) |
| Response frames waiting to be sent | 256 | The handler waits |
| Control frames waiting to be sent | At least 256 | `GOAWAY` (`ENHANCE_YOUR_CALM`) |
| Wait for a client that won't take data | 30 s | Stream reset, `CANCEL` |
| Connection with no open request | 120 s. Your idle timeout replaces it on `listen_tls` | `GOAWAY`, then closed |
| Client that answers nothing, not even a `PING` | 120 s | Dropped |
| Connections, across every HTTP/2 listener | 512 | The next one waits |

A client can't get around the 128 by resetting its requests. A reset one still
counts until its handler finishes, which is what stops the Rapid Reset attack.

A client that keeps to flow control and sends keepalives at a normal pace never
reaches the frame limits, however long the connection lasts. A bad request header
ends only its own request. A header value that isn't UTF-8 reads as an empty
string, the same as over HTTP/1.1.

## See what the server is doing

### Metrics

Every app from `web.new()` counts its requests and serves the numbers at
`/metrics`, in the Prometheus text format:

| Metric | What it is |
| --- | --- |
| `http_server_requests_total` | Requests, by `method`, `route` and `status` |
| `http_server_requests_in_flight` | Requests running now, by `method` and `route` |
| `http_server_duration_ms` | How long they took, by `method` and `route` |
| `http_server_connections` | Open connections |
| `http_server_connections_refused_total` | Connections turned away by the cap |

`route` is the pattern, such as `/users/:id`. A million users still make one
series.

A `web.bare()` app keeps the two connection metrics and drops the others.

If refusals are climbing, the server is shedding load. If connections sit at 512
and few requests come in, clients are opening connections and not using them.

### Traces

Each request also gets a trace span, and joins the caller's trace if it sent a
`traceparent` header. To export them, call `obs.init()` first and set
`OTEL_EXPORTER_OTLP_ENDPOINT`:

```pith
import std.obs as obs
import std.web as web

fn main() -> Int!:
    obs.init()
    web.new().get("/", home).listen("0.0.0.0", 8080)!
    return 0
```

Until then spans cost nothing. [Telemetry](telemetry.md) has the exporter's
settings.

### Access logs

There's no log line per request until you ask for one:

```pith
app := web.new().use_mw(web.access_log).get("/", home)
```

Each line has the method, route, path, status and time taken, and goes to
stderr.

## Shut down cleanly

Call `shutdown.on_signals()` before `listen`, and a `SIGTERM` lets requests
finish first:

```pith
import std.shutdown as shutdown
import std.web as web

fn main() -> Int!:
    shutdown.on_signals()!
    web.new().get("/", home).listen("0.0.0.0", 8080)!
    return 0
```

The server stops accepting, frees the port, and gives open requests 15 seconds.
`listen` returns how many were still unfinished, and `0` means none.

Without that call, `SIGTERM` kills the process and cuts off whatever was
running. [Signals and graceful shutdown](signals.md) covers the rest.

## Test without a network

`app.serve(request)` answers one request as the server would, routing and
middleware included:

```pith
import std.bytes as bytes
import std.net.http as http
import std.web as web

fn show(req: web.Request) -> http.HttpResponse:
    return http.text(200, "user " + req.param("id"))

fn build_app() -> web.App:
    return web.new().get("/users/:id", show)

test "a user page names the user":
    req := http.build_http_request(bytes.from_string_utf8("GET /users/42 HTTP/1.1\r\nHost: test\r\n\r\n"), bytes.empty())!
    resp := build_app().serve(req)
    assert_eq(resp.status, 200)
    assert_eq(resp.body_text()!, "user 42")
```

## Examples to run

Each of these starts a server, makes requests to it and prints what came back:

| File | What it shows |
| --- | --- |
| `examples/web_hello.pith` | Routes and handlers |
| `examples/web_json_api.pith` | A small JSON API with validation |
| `examples/web_middleware.pith` | An app-wide middleware and an API key on `/admin` |
| `examples/web_login.pith` | Password, session, CSRF token and guard together |
| `examples/web_session.pith` | One session, from first visit to sign-out |
| `examples/web_csrf.pith`, `examples/web_cors.pith` | Allowed and refused cross-site requests |
| `examples/web_observability.pith` | Reading the request count from `/metrics` |
| `examples/web_h2.pith` | The same app over HTTP/2 |
| `examples/graceful_shutdown.pith` | Finishing work after a `SIGTERM` |

## Related reading

- [HTTP servers and clients](http_apps.md): requests, responses, uploads and the
  HTTP client.
- [HTML and templates](html.md): escaping, and pages with values in them.
- [Passwords and tokens](auth.md): hashing passwords and checking JWTs.
- [How std.web works](internals/web.md): the design behind the limits, for
  people working on Pith.
