# Concurrency

A task is a function call that runs alongside the rest of your program. Channels
carry values between tasks, and locks protect the values they share.

You can start thousands of them, and there's no `async` version of anything: any
function can be spawned. [Tasks and channels](book/tasks.md) in the book builds a
small program with them. This page is the full reference.

## Start a task

`spawn` starts a call and hands you a `Task[T]`. `await` waits for it and gives you
the `T`:

```pith
fn half(n: Int) -> Int!:
    if n % 2 == 1:
        fail "{n} is odd"
    return n / 2

fn main():
    good := spawn half(8)
    bad := spawn half(7)
    print("{(await good) catch 0}")
    n := (await bad) catch why:
        print("failed: {why}")
        return
    print("{n}")
```

```
4
failed: 7 is odd
```

If the function can fail, so can the `await`. You handle it there, like any other
[failure](book/failure.md).

A few things to know about tasks:

- **Await each one once.** The first `await` takes the result. Another `await` on the
  same task is a runtime error, so keep the value if you need it again.
- **`task.is_done()`** tells you whether it has finished, without waiting.
- **`task.detach()`** says you'll never collect the result. You only need it for a
  task you passed on, returned or stored. A plain `spawn f()`, or a local you never
  await, is cleaned up for you.
- **When `main` returns, the program ends.** Tasks still running stop there.

**Important:** a runtime error in a task, such as an index out of range, stops the
whole program. Request handlers in the standard servers are the exception. See
[When a handler crashes](failure_isolation.md).

## Send values over a channel

A channel is a queue between tasks. Here three workers share one queue of jobs:

```pith
fn worker(jobs: Channel[Int], results: Channel[Int]):
    while let n = jobs.recv():
        results.send(n * n)

fn main():
    jobs := Channel[Int](8)
    results := Channel[Int](8)
    mut workers: List[Task[Void]] := []
    for _ in 0..3:
        workers.push(spawn worker(jobs, results))
    for n in 1..=8:
        jobs.send(n)
    jobs.close()
    for w in workers:
        await w
    results.close()
    mut total := 0
    while let r = results.recv():
        total += r
    print("{total}")
```

```
204
```

`Channel[Int](8)` holds 8 values before `send` has to wait. `Channel[Int]()` holds
none, so every `send` waits for a matching `recv`.

| Method | What it does |
|---|---|
| `send(value) -> Bool` | Waits for room. Returns `false` if the channel is closed |
| `recv() -> T?` | Waits for a value. Returns `none` once the channel is closed and empty |
| `try_send(value) -> Bool` | Returns `false` straight away if there's no room |
| `try_recv() -> T?` | Returns `none` straight away if there's nothing there |
| `close() -> Bool` | Stops new values. Returns `false` if it was already closed |
| `is_closed() -> Bool` | Whether it's closed |
| `len() -> Int` | How many values are waiting |
| `cap() -> Int` | How many it can hold |

Values already in the channel can still be received after a `close`. You don't have
to close a channel to free it. [Channels: cost and closing](channel_ownership.md)
has the numbers.

## Wait for whichever comes first

`select` waits on several things at once and runs the arm that's ready:

```pith
fn main():
    jobs := Channel[Int](1)
    jobs.send(7)
    picked := select:
        job := jobs.recv() => job.unwrap_or(0)
        timeout 50 => -1
    print("{picked}")

    replies := Channel[Int]()
    sent := select:
        replies.send(5) => "sent"
        timeout 20 => "nobody was listening"
    print(sent)
```

```
7
nobody was listening
```

`select` gives you a value, so every arm has to produce the same type. If you don't use
the value, their types can differ.

`timeout` is in milliseconds. Add a `default` arm if you don't want to wait at all.
It runs when nothing else is ready. Name a value `_` if you only care that it arrived:
`_ := stop.recv() => return`.

If several arms are ready, they take turns. The channels, and the values you send, are
worked out once, before the wait starts.

A closed channel is always ready to receive. Its arm gets the values sent before the
close, and `none` after that. This is how a `select` notices `ctx.done()`.
An arm that sends to a closed channel never runs.

## Cancel work, or give it a deadline

A `Context` from `std.concurrent` carries a cancel signal and an optional deadline.
Pass it into your work, and check it:

```pith
import std.concurrent as concurrent
import std.time as time

fn slow() -> Int:
    time.delay(300)
    return 7

fn main():
    pair := concurrent.with_timeout(concurrent.background(), 100)
    ctx := pair.0
    task := spawn slow()
    got := concurrent.await_ctx(task, ctx) catch why:
        if why == concurrent.WaitError.DeadlineExceeded:
            print("gave up after 100 ms")
        return
    print("{got}")
```

```
gave up after 100 ms
```

**Important:** cancelling is a request. It stops the *wait*, but the task runs on
until it notices. Long work should check `ctx.is_cancelled()` as it goes.

`background()` never cancels, so it's where you start. The others return a pair,
the new context and a token, and `token.cancel()` cancels by hand:

| Function | The context is cancelled when |
|---|---|
| `with_cancel(parent)` | You call `cancel()` on the token |
| `with_timeout(parent, ms)` | `ms` milliseconds pass |
| `with_deadline(parent, at_ms)` | The clock (`time.now()`) reaches `at_ms` |

Cancelling a parent cancels its children too.

`ctx.error_code()` says why: `0` while it's live, `1` for a cancel, `2` for a
deadline. Whichever came first wins. `ctx.deadline()` returns the deadline, or
`none`.

Call `token.cancel()` when you're done with a context from `with_cancel`. Until you do,
a small task keeps watching its parent.

**Note:** `ctx.is_cancelled()` reads the clock itself, so it's never late for the
context's own deadline. `ctx.done()` gives you a channel to use in a `select`, but a
task has to run to close it. On a busy machine that can happen a little late, and so
can the news that a parent was cancelled.

### Calls that take a context

| Where | Calls |
|---|---|
| `std.concurrent` | `await_ctx(task, ctx)`, `send_ctx(ch, ctx, value)`, `recv_ctx(ch, ctx)` |
| `TcpStream` | `read_ctx`, `read_all_ctx`, `read_bytes_ctx`, `read_exact_bytes_ctx`, `read_all_bytes_ctx`, `write_ctx`, `write_all_ctx`, `write_bytes_ctx`, `write_all_bytes_ctx` |
| `UnixStream` | `read_bytes_ctx`, `write_bytes_ctx` |
| `process.OutputPipe`, a child's `stdout()` and `stderr()` | The same reads as `TcpStream` |
| `process.InputPipe`, a child's `stdin()` | The same writes as `TcpStream` |
| `BufferedReader` | `read_ctx`, `read_line_ctx`, `read_line_opt_ctx`, `read_until_ctx`, `read_until_including_ctx` |
| `BufferedWriter` | `write_ctx`, `write_all_ctx`, `flush_ctx` |

To give a wait of your own a context, call `ctx.wait_until(is_ready)`. It calls `is_ready`
with a number of milliseconds until that returns `true`, and fails once the context is over.

The `std.concurrent` ones fail with a `WaitError`: `Cancelled` or
`DeadlineExceeded`. The rest fail with a `BlockingError`, which has
`is_cancelled()`, `is_deadline_exceeded()` and `is_failed()`.

`recv_ctx` returns `RecvResult.Value(v)` or `RecvResult.Closed`. All three check for
their value about once a millisecond, so use `await`, `send` and `recv` where you don't
need a way out.

Reading and writing plain files doesn't take a context.

## Run tasks that fail together

A group starts several pieces of work, and tells the rest to stop if one fails:

```pith
import std.concurrent as concurrent

fn flush_all(rooms: List[Room]) -> Int!:
    g := concurrent.group(concurrent.background())
    for room in rooms:
        g.go(fn() => room.flush())
    return g.wait()!
```

The first failure cancels the group's context, `g.ctx`. Pass that into work that runs
for a while, so it can stop early.

`wait()` waits for every task, even after one has failed. When it returns, nothing
from the group is still running.

`group_limited(parent, n)` does the same with at most `n` running at once. `go`
never waits. The work queues up inside its own task.

Each piece of work is a `fn() -> Int!`, and `wait()` doesn't return their results. If
you need those, send them to a channel.

If several fail, `wait()` reports the one that failed first. The others are usually
stopping because it did.

## Timers

`concurrent.after(ms)` returns a channel that gets one value after `ms`
milliseconds.

`concurrent.ticker(ms)` repeats. Read from `ticker.channel()`, and call
`ticker.stop()` when you're done, because nothing stops it for you. If you fall
behind, you miss ticks. They don't pile up.

## Hand a value to another task

A list, map or set can belong to one task at a time. When you spawn with one, or send
one down a channel, you give it away. Using it afterwards is a compile error (E248).

If you still need it, copy it first:

```pith
fn total(xs: List[Int]) -> Int:
    return xs.reduce(0, fn(sum: Int, n: Int) => sum + n)

fn main():
    mut xs := [1, 2, 3]
    adding := spawn total(xs.copy())
    xs.push(100)
    print("{await adding}")
```

```
6
```

`spawn` evaluates its arguments, method receiver, and callee expression in the calling
task before the new task starts. `spawn total(xs.copy())` makes the copy before `xs.push(100)`
runs, and calling a helper that reads a caller-held lock in a spawn argument does not
deadlock. Handing over an expression that still aliases `xs` (such as a helper returning `xs`
itself) is still refused (E248).

`.copy()` copies one level. If the list holds other lists, they're still shared, and
you'll get the same error.

A local that is sent or stored in a loop can be reused once it is reset to a fresh value
on every path before the next read, as in `out.send(batch); batch = []` or
`full := batch; batch = []; out.send(full)`. Reading an unguarded, never-reassigned
number, `Bool`, `String`, or `Bytes` field of a concrete struct after handing the struct
over is also allowed.

### Structs

Any number of tasks can share a struct, as long as nothing in it can change under
them. It's refused if it reaches:

- a list, map or set that isn't in a `guard` block or a
  [`frozen`](ownership.md#frozen-fields) field
- a field holding a string, struct, optional or similar that some code in the
  program reassigns after the struct is built

So build a config or a client in one go, with every field in the constructor call, and
put the parts that change in a `guard` block. A setter that fills in a field later is
the usual reason for this error.

Number and `Bool` fields are allowed even if they change. Two tasks can't corrupt
memory with one, but they can lose an update.

### Closures

A closure shares what it captures. If it can end up on another task, it can only
capture what you could have handed to a `spawn`.

Request handlers are where you'll meet this. `std.web`, `std.net.http`,
`std.net.http2` and `std.net.grpc` run each handler on the task for its connection,
so a handler can't capture a list your program keeps changing. Put the list in a
`guard` block, or a `frozen` field if it never changes.

Because `spawn` evaluates its arguments in the calling task, `spawn show(f())` calls `f`
before the new task starts and only sends the result across. Passing the closure `f`
itself as an argument (or spawning a closure value directly) runs it on the new task,
so its captures are checked.

A closure that stays put, like one you pass to `map`, can capture anything.

### Globals

A task can read a module global directly, so don't pass one as an argument. That's
refused. If anything changes the global after startup, it needs a `guard` block
([which globals need a guard](guarded_locking.md#which-globals-need-a-guard)).

### Less common cases

- A function that hands its parameter to a task passes the rule on to its callers.
  So does one you call through a function value.
- The result of a function counts as yours to give only if the function built it. One
  that returns its own argument hands back the caller's list. One that stores a new list
  in its argument and returns it, as a cache does, gives you a list that the argument
  still has.
- `lists.map(start)` gives every list in `lists` to a task if `start` spawns one. To keep
  `lists`, copy each list first:
  `lists.map(fn(rows: List[Int]) => rows.copy()).map(start)`.
- An interface value you still hold is refused if *any* type implementing the interface
  has an unguarded list, map or set, whatever this one is.
- A list in a struct can't go to a task by itself if the struct's `drop` uses the list.
  The `drop` could run while the task reads. Hand over the struct, or a copy of the list.
- `ByteBuffer` and `ByteArray` from `std.bytes` follow the rules for lists. If several
  tasks need to write to one buffer, use `io.memory_writer()`. A `Buffer` from `std.c`
  follows them too.

[E248](errors.md#e248-a-value-shared-with-another-task) in the error reference has
the exact rules.

## Share a value with a lock

Use a channel when a value moves from one task to another. When every task needs the
same map, use a lock:

```pith
guard rooms_mu:
    mut rooms: Map[String, Int] := {}

fn join(name: String):
    locked rooms_mu:
        rooms[name] = rooms.get(name).unwrap_or(0) + 1

fn main():
    a := spawn join("general")
    b := spawn join("general")
    await a
    await b
    locked rooms_mu:
        print("{rooms["general"]} in general")
```

```
2 in general
```

`guard` declares a mutex and what it protects. `locked` holds it for a block. Touch
`rooms` without the lock and the program doesn't compile (E271).

[Guarded locking](guarded_locking.md) covers the rest: helpers, structs, shards, and
what the linter warns about.

## Count, limit and wait

`Mutex`, `AtomicInt`, `WaitGroup` and `Semaphore` are built in, so there's nothing to
import. You can pass any of them to as many tasks as you like.

Here ten tasks take turns, three at a time:

```pith
fn job(slots: Semaphore, live: AtomicInt, finished: AtomicInt, wg: WaitGroup):
    slots.acquire()
    live.fetch_add(1)
    if live.load() > 3:
        print("too many at once")
    sleep(5)
    live.fetch_sub(1)
    slots.release()
    finished.fetch_add(1)
    wg.done()

fn main():
    slots := Semaphore(3)
    live := AtomicInt(0)
    finished := AtomicInt(0)
    wg := WaitGroup()
    wg.add(10)
    for _ in 0..10:
        spawn job(slots, live, finished, wg)
    wg.wait()
    print("{finished.load()} jobs done")
```

```
10 jobs done
```

### AtomicInt

One number that any task can change without a lock:

| Method | What it does |
|---|---|
| `load()` | Reads it |
| `store(n)` | Sets it |
| `fetch_add(n)` | Adds `n` and returns the value from before |
| `fetch_sub(n)` | Subtracts `n` and returns the value from before |
| `compare_set(expected, new)` | Sets it and returns `true`, only if it was `expected` |

**Note:** `counter.store(counter.load() + 1)` is two steps, and another task can get
in between them. Use `fetch_add`, or `compare_set` in a loop.

### WaitGroup

Call `wg.add(n)` before you start the tasks, `wg.done()` as each one finishes, and
`wg.wait()` to wait for them all. If you're holding on to the tasks anyway, `await`
them instead. You get their results that way.

### Semaphore

`Semaphore(n)` lets `n` tasks in at once. `acquire()` waits for a place and
`release()` gives it back.

There's no way to try for a place without waiting. If you'd rather turn work away
when you're full, count with an `AtomicInt`. That's what a server should do, because
an accept loop that waits for a place has stopped answering its health check too.

## Give each task its own copy

Mark a global `threadlocal`, and every task gets its own:

```pith
threadlocal mut seen := 0

fn count(n: Int) -> Int:
    for _ in 0..n:
        seen += 1
    return seen

fn main():
    a := spawn count(3)
    b := spawn count(5)
    print("{await a} {await b} {seen}")
```

```
3 5 0
```

A task's copy is created when it first uses the global, and freed when the task
ends. It suits scratch space, like a buffer or a parser's position. `std.json`,
`std.toml` and `std.io` use it, so tasks can parse and buffer at the same time.

## Closing a connection another task is using

It's safe to close a socket or a pipe while another task is reading it. The other
task's read, write or accept fails with an ordinary error, and so does every call
after it.

Closing twice does nothing. A handle you've closed can never end up pointing at
somebody else's connection.

If you want to stop a loop but let it close its own socket, call `tcp_shutdown`
instead. The loop sees its call fail and cleans up on its way out.

## How tasks run

On Linux, macOS and the BSDs, tasks are green threads. A small pool of system threads
runs all of them, one per CPU by default.

When a task waits on a channel, a lock, a socket, a pipe, a timer, another task or a
child process, its thread goes and runs something else. Loops that never wait get
interrupted, so one busy task can't starve the rest.

This pays off most when tasks talk to each other a lot. In a gRPC client, for
example, it cut internal context switches from about five per gRPC call to well under
one. It does the least for tasks that only compute.

On other platforms, each task gets its own system thread. Your program prints the same
thing either way.

### What can hold up other tasks

- **A few file calls.** `exists`, `size`, `rename`, `mkdir` and removing a single file
  run directly on the task's thread. That's fine on a local disk, and can stall other
  tasks on a slow network mount.
- **One long call into the runtime.** A task is only interrupted when it gets back to
  Pith code.

Reading and writing files, looking up host names and hashing passwords go to separate
thread pools, so they don't hold up anything. The handoff has a cost, so a system thread
with no other task to run reads and writes files itself.

### Stack size

Each task has a 1 MiB stack that doesn't grow. Only the part it touches uses memory. Go
past the end and the program stops with exit status 2:

```
pith runtime error: stack overflow in task 0 (green task stacks are 1024 KiB; PITH_GREEN_STACK_KB sets the size)
```

### Settings

Set these in the environment when you run the program:

| Variable | What it does |
|---|---|
| `PITH_GREEN` | `0`, `off` or `false` gives each task a system thread. `1`, `on` or `true` asks for green tasks |
| `PITH_GREEN_WORKERS` | How many system threads run green tasks. The default is one per CPU. It never goes above an eighth of the process's file limit (`ulimit -n`) |
| `PITH_GREEN_STACK_KB` | Stack size per task in KiB, from 64 to 1048576. The default is 1024 |
| `PITH_GREEN_MIGRATE` | `0` keeps each task on the thread that first ran it |
| `PITH_GREEN_STATS` | `1` prints scheduler counters when the program exits |

`PITH_GREEN_WORKERS=1` is often the fastest setting for a chain of tasks that mostly
wait on each other.

There's also a build setting. `PITH_GREEN_PREEMPT=0 pith build` leaves out the check
that interrupts busy loops. The check costs up to about 2.5%, so it's only worth
removing for heavy number crunching, and then a loop that never waits does hold up the
other tasks on its thread.

You're unlikely to need `PITH_GREEN=0`. Reach for it if a slow network mount is
stalling your tasks.

## Related reading

- [Tasks and channels](book/tasks.md) and [Sharing without races](book/sharing.md):
  the tour, from the book.
- [Guarded locking](guarded_locking.md): everything `guard` and `locked` can do.
- [Memory and ownership](ownership.md): when values are freed, and `frozen` fields.
- [How tasks and channels work inside](internals/concurrency.md): the scheduler and
  its design, for people working on the runtime.
