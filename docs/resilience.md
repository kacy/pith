# Resilience

`std.resilience` has three tools for calls that fail and servers that get too
many: retries, a rate limiter and a circuit breaker. They work with anything,
and HTTP and gRPC servers have ready-made ways to use them.

`examples/resilience.pith` runs all three.

## Try again

Describe the policy, then hand it a function that can fail:

```pith
import std.resilience as resilience

mut tries := 0

# stands in for a call that fails twice before it works
fn fetch_report() -> String!:
    tries += 1
    print("try {tries}")
    if tries < 3:
        fail "connection reset"
    return "42 rows"

fn main() -> Int!:
    policy := resilience.retries(5).base(100).cap(2000)
    report := resilience.attempt(policy, fetch_report)!
    print(report)
    return 0
```

```
try 1
try 2
try 3
42 rows
```

`attempt` returns the first success. If every try fails, you get the last error.

| Part | Default | What it sets |
| --- | --- | --- |
| `retries(n)` | | How many tries in total, the first one included |
| `.base(ms)` | 100 | The wait before the second try. It doubles each time |
| `.cap(ms)` | 10000 | The longest wait |

With the policy above, the waits are 100, 200, 400 and 800 ms.

**Important:** retry only what's safe to do twice. If a payment times out, it
may still have gone through.

### Skip the errors that won't go away

A bad request fails the same way every time. `attempt_if` takes a function that
says which errors are worth another try:

```pith
fn is_transient(problem: String) -> Bool:
    return problem.starts_with("connection")

report := resilience.attempt_if(policy, fetch_report, is_transient)!
```

For a gRPC call, `conn.unary_retry(path, request, policy)` already knows which
statuses to retry.

### Write your own loop

`policy.delay_ms(n)` is the wait before retry `n`, counting from 1.
`policy.delay_with_hint_ms(n, hint)` takes a wait the server asked for, such as
a `Retry-After`, and gives you the longer of the two.

**Note:** the waits have no randomness in them. If a lot of clients fail at the
same moment, they come back at the same moment too.

## Limit how often something happens

A limiter hands out tokens. This one gives 100 a second, and saves up to 20 for
a burst:

```pith
limiter := resilience.rate_limiter(100, 20)
if not limiter.allow():
    return http.response(429).text_body("slow down")
```

`allow` takes a token if there is one, and never waits. What to do without one
is up to you.

Make one limiter and share it. Every task that holds it draws from the same
bucket.

In front of a web app, or one part of it:

```pith
# the whole app
app := web.new().use_mw(web.rate_limit(limiter)).get("/", home)

# only what's under /search
search_app := web.new().group("/search", web.rate_limit(limiter)).get("/search", search)
```

**Important:** that's one bucket for all your callers. One busy client can empty
it for everyone else. To be fair to each, keep a limiter per client.

## Stop calling something that's down

A circuit breaker gives a struggling service a rest. After enough failures in a
row it opens, and you fail right away without making the call:

```pith
breaker := resilience.circuit_breaker(5, 10_000)

fn load_prices() -> Prices!:
    if not breaker.allow():
        fail "prices are unavailable"
    prices := fetch_prices() catch problem:
        breaker.failure()
        fail problem
    breaker.success()
    return prices
```

This one opens after 5 failures in a row. 10 seconds later, it lets one call
through to see. If that works, it closes. If not, it waits another 10 seconds.

| `breaker.state()` | What's happening |
| --- | --- |
| `closed` | Calls go through |
| `open` | Calls are refused |
| `half_open` | One test call is out |

**Important:** report every call you were allowed to make, with `success()` or
`failure()`. If a test call never reports, the breaker waits for the same 10
seconds and then lets another one try.

In front of a web app, a 5xx from your handler counts as a failure, and callers
get a 503 while it's open:

```pith
app := web.new().group("/reports", web.circuit(breaker)).get("/reports", reports)
```

## Set a timeout too

There's nothing here for timeouts, because each kind of call has its own. A
retry can't help with a call that never comes back, so set one:

| Call | How |
| --- | --- |
| HTTP | [`with_timeout`](http_apps.md#client-settings). There's none by default |
| gRPC | [`unary_with_deadline`](grpc.md#set-a-deadline). There's none by default |
| Databases | [On the server](db.md#connections) |

## Related reading

- [Web apps](web.md#middleware-that-comes-with-it): the limiter and breaker as
  middleware.
- [gRPC](grpc.md#wrap-every-call-with-an-interceptor): the same two as
  interceptors.
- [HTTP servers and clients](http_apps.md#make-a-request): what the client
  retries by itself.
