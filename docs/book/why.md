# Why Pith

Pith is a small language for writing servers. It reads a bit like Python,
compiles to a native binary like Go, and makes you deal with errors where they
happen.

I've written Python and Go for more than a decade. Pith is what I'd want if I
got to pick the parts:

- **Code you can read at a glance.** Indentation instead of braces, type
  inference inside functions, and types written out in every signature.
- **Errors you can see.** A function that can fail says so in its return type.
  There are no exceptions, and there is no null.
- **Cheap concurrency.** `spawn` starts a task, channels connect tasks, and you
  don't have to mark functions `async`.
- **A compiler that objects to data races.** If two tasks can reach the same
  list, your program doesn't build.
- **One binary to copy.** HTTP, TLS, JSON, templates, metrics and database
  clients come with the language.

Here's a complete web server:

```pith
import std.net.http as http
import std.web as web

fn greet(req: web.Request) -> http.HttpResponse:
    return http.text(200, "hello, {req.param("name")}")

fn main() -> Int!:
    app := web.new().get("/hello/:name", greet)
    return app.listen("127.0.0.1", 8080)!
```

You can probably guess what most of that does. By chapter 10 you'll know the
rest.

## Should you use it?

For a side project, yes, please do. For production, probably not yet.

Pith is young. The language still changes in breaking ways between releases,
and the standard library hasn't met many strangers. If a service has a pager
attached to it, Go is a fine choice and will be there in the morning.

[Rough edges](rough-edges.md) lists what's missing and what might surprise you.
It's fine to read that one first.

## What we'll build

This book builds one program: `lookout`, an uptime checker. It reads a list of
sites, checks them all at once, and serves a page that says which ones are up:

```
blog: up, 138 ms
docs: down, status 503
shop: slow, 817 ms
```

It's about 130 lines when it's finished, and it needs most of the language. It
has to parse a file somebody edited by hand, wait on slow networks, and share
results between the part that checks and the part that serves.

First, you need a compiler.
