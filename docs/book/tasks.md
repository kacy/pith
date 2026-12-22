# Tasks and channels

To follow along you need some sites to watch, ideally unreliable ones. Save this
as `fake_sites.pith`:

```pith
# three pretend sites for lookout to watch: one quick, one slow, one broken.
import std.net.http as http
import std.time as time
import std.web as web

fn quick(req: web.Request) -> http.HttpResponse:
    time.delay(120)
    return http.text(200, "hello")

fn sleepy(req: web.Request) -> http.HttpResponse:
    time.delay(800)
    return http.text(200, "sorry, overslept")

fn broken(req: web.Request) -> http.HttpResponse:
    time.delay(400)
    return http.text(503, "out to lunch")

fn serve(app: web.App, port: Int) -> Int:
    return app.listen("127.0.0.1", port) catch 0

fn main():
    blog := spawn serve(web.new().get("/", quick), 8081)
    shop := spawn serve(web.new().get("/", sleepy), 8082)
    docs := spawn serve(web.new().get("/", broken), 8083)
    print("blog on 8081, shop on 8082, docs on 8083")
    await blog
    await shop
    await docs
```

Leave `pith run fake_sites.pith` going in another terminal. Don't worry about
the web parts yet.

## Check one site

This goes in `checks.pith`:

```pith no-check
import std.net.http as http
import std.time as time
from sites import Site

pub enum Status:
    Up(Int)
    Slow(Int)
    Down(String)

pub struct Report:
    pub name: String
    pub status: Status

# turn an http status code and a duration into a verdict.
pub fn judge(code: Int, millis: Int, slow_after: Int) -> Status:
    if code >= 500:
        return Status.Down("status {code}")
    if millis > slow_after:
        return Status.Slow(millis)
    return Status.Up(millis)

# fetch the site once and report how it went.
pub fn check(site: Site) -> Report:
    started := time.mono_millis()
    response := http.client().with_timeout(2000).get(site.url) catch problem:
        return Report(site.name, Status.Down(problem))
    millis := time.mono_millis() - started
    return Report(site.name, judge(response.status_code(), millis, site.slow_after))
```

`check` returns a plain `Report`, without a `!`. A site that doesn't answer isn't
a failure of `lookout`. It's the news.

**Important:** the HTTP client has no timeout unless you set one. An uptime
checker that hangs forever on a dead site is not much of an uptime checker.

`judge` is separate because it's the part with rules in it, and you can test it
without a network. `describe` from chapter 4 goes in this file too, marked `pub`.

## One at a time

Call `check` in a loop, print how long it took, and you get:

```
blog: up, 141 ms
shop: slow, 802 ms
docs: down, status 503
checked 3 sites in 1346 ms
```

The program spent nearly all of that waiting. Fifty sites like these would take
more than twenty seconds.

## All at once

```pith no-check
# check every site at once, and return the reports in the order given.
pub fn check_all(sites: List[Site]) -> List[Report]:
    mut pending: List[Task[Report]] := []
    for site in sites:
        pending.push(spawn check(site))
    mut reports: List[Report] := []
    for task in pending:
        reports.push(await task)
    return reports
```

```
blog: up, 138 ms
shop: slow, 818 ms
docs: down, status 503
checked 3 sites in 818 ms
```

Now it takes as long as the slowest site.

`spawn` starts a call in a new task and carries on. What you get back is a
`Task[Report]`, a promise of a report. `await` waits for it and hands you the
value.

Look at what didn't change: `check` itself. There's no `async` version of it and
no special HTTP client. Any function can be spawned.

Tasks are cheap because they aren't operating system threads. When one waits on
the network, its thread goes off and runs another. Thousands are fine.

## Channels

A task returns one value, at the end. For a stream of values, use a channel:

```pith
fn count_down(start: Int, out: Channel[Int]):
    for n in 0..start:
        out.send(start - n)
    out.close()

fn main():
    ticks := Channel[Int](1)
    counter := spawn count_down(3, ticks)
    while let n = ticks.recv():
        print("{n}")
    await counter
    print("liftoff")
```

```
3
2
1
liftoff
```

`recv` waits for a value and returns an optional. Once the channel is closed and
empty you get `none`, and the `while let` ends.

The `1` is how many values the channel holds before `send` has to wait. With
`Channel[Int]()`, every `send` waits for a matching `recv`.

## Wait, but not forever

`select` waits for whichever thing happens first:

```pith
import std.time as time

fn slow_answer(out: Channel[String]):
    time.delay(300)
    out.send("got there in the end")

fn main():
    answers := Channel[String](1)
    worker := spawn slow_answer(answers)
    for attempt in 1..=2:
        said := select:
            answer := answers.recv() => answer.unwrap_or("nothing")
            timeout 200 => "still waiting"
        print("{attempt}: {said}")
    await worker
```

```
1: still waiting
2: got there in the end
```

If you've used Go, all of this will look familiar. [Concurrency](../concurrency.md)
covers cancellation, deadlines and task groups.

The next chapter is where Pith and Go part ways.
