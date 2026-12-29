# A page to look at

Here's the finished `main.pith`:

```pith no-check
# lookout watches a few sites and serves a status page.
import board
import std.html as html
import std.net.http as http
import std.shutdown as shutdown
import std.time as time
import std.web as web
from checks import check_all
from sites import load_sites

# check every site, write the results on the board, wait, repeat.
fn watch(path: String, every_ms: Int):
    while true:
        sites := load_sites(path) catch problem:
            print("cannot read {path}: {problem}")
            time.delay(every_ms)
            continue
        for report in check_all(sites):
            board.record(report)
        time.delay(every_ms)

fn status_page(req: web.Request) -> http.HttpResponse:
    mut rows := ""
    for line in board.lines():
        rows = rows + "<li>" + html.escape(line) + "</li>\n"
    return http.html(200, "<h1>lookout</h1>\n<ul>\n" + rows + "</ul>\n")

fn main() -> Int!:
    shutdown.on_signals()!
    watcher := spawn watch("sites.txt", 10000)
    watcher.detach()
    app := web.new().get("/", status_page)
    print("lookout is on http://127.0.0.1:8080")
    return app.listen("127.0.0.1", 8080)!
```

Run it with `fake_sites.pith` still going, wait a second, and ask for the page:

```sh
curl http://127.0.0.1:8080/
```

```
<h1>lookout</h1>
<ul>
<li>blog: up, 138 ms</li>
<li>docs: down, status 503</li>
<li>shop: slow, 817 ms</li>
</ul>
```

That's the whole program working. The rest of this chapter goes through the new
parts.

## Routes and handlers

`web.new()` makes an app, and `get` adds a route to it. A handler is a function
that takes a `web.Request` and returns a response.

`http.html`, `http.text` and `http.json` build responses. To take part of the
path as a parameter, start it with a colon:

```pith
import std.net.http as http
import std.web as web

fn show(req: web.Request) -> http.HttpResponse:
    return http.text(200, "you asked about {req.param("name")}")

fn build() -> web.App:
    return web.new().get("/sites/:name", show)
```

Each connection gets its own task, so a slow request doesn't hold up the others.
You don't have to do anything about it.

## The watcher

`watch` reads the file again on every round. Edit `sites.txt` while `lookout` is
running and it picks up the change. If you make a typo, it says so and tries
again in ten seconds.

`detach` says nobody is going to `await` this task. It runs until the program
ends.

## Escape what you didn't write

`html.escape` is there because the names came from a file. Today it's your file.
If anyone else ever gets to edit it, a site called `<script>` shouldn't run in
your browser.

Joining strings is fine for five lines of HTML. For a real page use
`std.template`, which escapes every value for you. [HTML and
templates](../html.md) shows how.

## Answer in JSON

To add an endpoint for scripts, describe the answer as a struct and encode it:

```pith
import std.json as json
import std.net.http as http
import std.web as web

struct Status:
    pub service: String
    pub sites: Int

fn status_json(req: web.Request) -> http.HttpResponse:
    body := json.encode_value(Status("lookout", 3)) catch problem:
        return http.text(500, problem)
    return http.json(200, body)
```

The answer is `{"service":"lookout","sites":3}`. The fields have to be `pub`, or the
program doesn't compile.

Going the other way, `web.parse[NewSite](req)` reads a request body into a struct
and fails if the body doesn't fit.

Sessions, logins, CSRF protection, WebSockets and HTTP/2 are in `std.web` as
well. [Web apps](../web.md) covers each of them.

`lookout` works on your machine. Next, let's see what happens when you leave it
alone.
