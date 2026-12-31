# Memory and ownership

Pith frees memory by counting references. Every string, list and struct keeps a
count of the places using it, and it's freed as soon as the count reaches zero.
The compiler adds the counting, so you never retain or release anything
yourself.

This page covers what you can rely on, how to break a reference loop, and how to
run your own cleanup when a value dies.

## What you can rely on

A program that compiles never reads freed memory, frees a value twice, or writes
past a buffer. That holds when several tasks run at once.

Two things fall outside that:

- **Loops leak.** If values point at each other with no `weak` link, their
  counts never reach zero.
- **Some mistakes stop the program.** An index out of range outside a `T!`
  function does, and so does a stack overflow.

## Assigning shares, it doesn't copy

A second name for a struct, list, map or set is the same value:

```pith
struct Point:
    x: Int
    y: Int

fn main():
    a := Point(1, 2)
    b := a
    b.x = 10
    print("{a.x}")
```

```
10
```

To get your own, build a new struct from the fields, or call `.copy()` on a list,
map or set. `.copy()` copies the container and not what's in it, so a copied list
of structs still holds the same structs.

Numbers and [arrays](arrays.md) are copied. After `mut b := a`, where `a` is an
`Array[Int, 3]`, a store to `b[0]` leaves `a` as it was. An array in a struct belongs to
that struct, so two names for the struct see the same array.

## When a value is freed

A name lets go of its value at the end of the block it was made in, whether the
block ends normally, by a `break` or a `continue`, or with a `return`. If nothing
else holds the value, it's freed there:

```pith
struct Lease:
    name: String

impl Drop for Lease:
    fn drop():
        print("released {self.name}")

fn work():
    if true:
        lease := Lease("db-1")
        print("using {lease.name}")
    print("after the block")

fn main():
    work()
    print("back in main")
```

```
using db-1
released db-1
after the block
back in main
```

Names made in the same block go in reverse order, the last one first, and after
the block's `defer`s.

Two things wait a little longer:

- A value whose release runs no `drop` is only memory, so the compiler can keep it
  until the function returns.
- A name made while a `locked` block holds its mutex keeps its value until the
  function returns, after the unlock. Its `drop` may need the same lock.
  A `drop` that uses what the lock guards would run too late, so the compiler
  refuses it (E276).

## Break a loop with `weak`

A `weak` field points at a value without keeping it alive. Decide which side owns
the other, and mark the link back:

```pith
struct Node:
    value: Int
    mut next: Node? = none
    weak parent: Node? = none
```

A weak field has to be optional. Reading it gives you the value while something
else still owns it, and `none` afterwards. It never dangles.

`pith lint` finds loops between the structs in a module and names a field you
could mark (E306).

### Weak names

A local can be weak too. Use one to watch something you don't own:

```pith
struct Session:
    id: Int

fn main():
    mut cache := [Session(id: 1)]
    weak current := cache[0]
    print("still there: {current != none}")
    cache.clear()
    print("still there: {current != none}")
```

```
still there: true
still there: false
```

A weak name takes its type from its value, can't be reassigned, and can't be
declared inside a closure (E261).

### Callbacks that point home

The loop people miss is a callback stored on the object it uses. The object owns
the closure, and the closure owns the object.

To break it, capture a weak name:

```pith
struct Stream:
    total: Int
    mut on_data: fn(Int) -> Int

fn main():
    mut s := Stream(total: 1, on_data: fn(n: Int) => n)
    weak back := s
    s.on_data = fn(n: Int):
        if let stream = back:
            return stream.total + n
        return 0
    handler := s.on_data
    print("{handler(5)}")
```

```
6
```

### The experimental collector

There's a cycle collector behind `PITH_CYCLE_GC=1`. It's off by default because it
falls behind in programs that make a lot of loops. If you try it, call
`std.concurrent.gc_collect()` at quiet moments instead of waiting for it to run by
itself.

**Note:** it skips any loop that reaches a struct with a `Drop`. `weak` is the
better answer.

## Run cleanup when a value dies

Give a struct a `Drop`, and Pith calls it when the last reference goes away:

```pith
struct Lease:
    name: String

impl Lease:
    fn close():
        print("released {self.name}")

impl Drop for Lease:
    fn drop():
        self.close()

fn main():
    lease := Lease("db-1")
    print("holding {lease.name}")
```

```
holding db-1
released db-1
```

It works wherever the value was: a local, a list, a field or a closure. The fields
are still readable while `drop` runs.

There are a few rules, and the compiler checks these:

- Only a struct can have a `Drop`, declared in the same module (E268).
- The method is exactly `fn drop()`, with no parameters and no result (E268).
- A part that the `drop` uses can't go to another task without the value (E248).
- The `drop` can't hand over or store a part of its value that can still be changed
  (E248). The next section shows what to do instead.
- You can't call it yourself (E320). To release something early, give the type a
  `close` method, as `Lease` does.
- `self` can't outlive the call. Don't store it, return it or send it anywhere
  (E318).

One rule is up to you: make `close` safe to run twice. In a real type, `drop` runs
after somebody has already called it.

### Hand something over in a `drop`

A `drop` may use the parts of its value, but it may not hand over or store a part that
can still be changed. Other code can have that part too, and the source doesn't show
when the `drop` runs. Send a copy, or keep the part under the value's own guard and
take it out.

This batcher sends a copy of the rows that are left:

```pith
struct Batcher:
    mut rows: List[String]
    out: Channel[List[String]]

impl Batcher:
    fn flush():
        if not self.rows.is_empty():
            self.out.send(self.rows.copy())
            self.rows.clear()

impl Drop for Batcher:
    fn drop():
        self.flush()

fn main():
    out := Channel[List[String]](1)
    if true:
        batcher := Batcher([], out)
        batcher.rows.push("last row")
    print("{out.recv().unwrap_or([])}")
```

```
[last row]
```

A connection has to go back to its pool, so a copy doesn't help. The lease keeps it
under a guard. The `drop` takes it out and leaves `none` there, and then only the
`drop` has it:

```pith
struct Conn:
    mut log: List[String]

struct Pool:
    guard mu:
        mut idle: List[Conn]

impl Pool:
    fn put(conn: Conn):
        locked self.mu:
            self.idle.push(conn)

struct Lease:
    pool: Pool
    guard mu:
        mut conn: Conn?

impl Drop for Lease:
    fn drop():
        mut conn: Conn? := none
        locked self.mu:
            conn = self.conn
            self.conn = none
        if let back = conn:
            self.pool.put(back)

fn main():
    pool := Pool([])
    if true:
        lease := Lease(pool, Conn([]))
    locked pool.mu:
        print("{pool.idle.len()} idle")
```

```
1 idle
```

### What the standard library closes for you

Files, processes, TLS connections, HTTP connections, WebSockets and database
handles all release what they hold when they're dropped.

Call `close()` anyway, or `defer` it, when the other side should see a clean end. A
destructor does no network I/O, so a dropped TLS connection sends no goodbye. A
dropped buffered writer loses whatever you didn't `flush()`.

A few types only close by hand, such as `concurrent.Ticker` (call `ticker.stop()`)
and parser scopes (`json.open_scope()`, `toml.open_scope()`, `yaml.open_scope()`).
`pith lint` warns when you open a parser scope and never close it (E307).

## Share between tasks

Counting is safe across tasks. Changing a list from two tasks isn't, so the
compiler refuses to let two tasks reach the same one (E248).

You can hand the value over, copy it first, or put it in a `guard` block.
[Sharing without races](book/sharing.md) shows all three, and
[Concurrency](concurrency.md) has the full rules.

### Frozen fields

If a field is set once and never changes, mark it `frozen`:

```pith
struct Router:
    frozen routes: List[String]
```

Any number of tasks can read it without a lock. Trying to change it is an error:

```
error[E275]: 'routes' is frozen, so it cannot be changed in place
  6 |     r.routes.push("/new")
          ^
  fix: build a new value with the change, or drop `frozen` and keep the field in a guard block
```

A frozen field cannot hold a value whose `drop` changes one of its parts in place (E275), because
another task may still be reading that part when the last reference to the struct goes away. Keep
the part that `drop` changes under a `guard`, or drop `frozen` and guard the field.

## If you suspect a memory bug

You shouldn't be able to cause a use after free from Pith code. If you think you've
found one, run the program with the quarantine on:

```sh
PITH_QUARANTINE=1 pith run app.pith
```

Freed memory is poisoned and never reused, so a bad read stops the program and says
what it touched:

```
pith quarantine: use after free of struct
```

Memory grows the whole time, so don't leave it on. If you get a report, please
[open an issue](https://github.com/kacy/pith/issues), because that's a compiler
bug.

## Related reading

- [Where memory goes](book/memory.md): the short version, from the book.
- [defer](defer.md): cleanup at the end of a block.
- [How the compiler places counts](internals/ownership.md): the rules inside the
  compiler, for people working on it.
