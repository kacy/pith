# defer

`defer` runs a line when the block it's in ends, however it ends. Put it right after
you open something, and it gets closed on every path.

```pith no-check
fn write_report(path: String) -> Int!:
    f := open(path)!
    defer f.close()

    f.write("line one")!
    f.write("line two")!
    return 2
```

If either `write` fails, the file still gets closed.

## When it runs

At the end of the block, whether you got there by:

- falling off the end
- `return`, `break` or `continue`
- `fail`
- a `!` or `?` that passes an error on
- a bad index, a missing key, a `.value()` on `none` or the `.ok` of a failed result, in a
  function that returns `T!`

A `defer` inside an `if` runs when the `if` ends, before the rest of the function:

```pith
fn maybe(x: Int):
    if x > 0:
        defer print("cleanup")
        print("work")
    print("done")

fn main():
    maybe(1)
    maybe(0)
```

```
work
cleanup
done
done
```

For `maybe(0)`, the program never reached the `defer`, so there was nothing to run.

**Important:** if a runtime error stops the program, deferred lines don't run. The same
goes for a [request handler that crashes](failure_isolation.md).

## Order

The last one you wrote runs first. In a loop, it runs at the end of every pass:

```pith
fn main():
    defer print("first in, last out")
    defer print("second in, first out")
    for name in ["a", "b", "c"]:
        defer print("closed {name}")
        if name == "b":
            continue
        print("used {name}")
```

```
used a
closed a
closed b
used c
closed c
second in, first out
first in, last out
```

That's the order you want when one thing depends on another. Open a connection, then a
buffer on top of it, and the buffer is flushed before the connection closes.

In a `locked` block, deferred lines run while you still hold the lock.

## Values are read at the end

The line runs later, and so does everything in it:

```pith
fn main():
    mut x := 1
    defer print("x is {x}")
    x = 2
```

```
x is 2
```

If you're used to Go, this is different. Go works out the arguments at the `defer`. If you
want the value from now, save it in its own name first.

## Clean up only when something failed

`errdefer` works the same way, but only runs if you leave through an error. It's how you
undo something half done:

```pith
fn transfer(cents: Int) -> Int!:
    print("begin")
    errdefer print("rollback")
    defer print("disconnect")
    if cents > 100:
        fail "not enough money"
    print("commit")
    return cents

fn main():
    for cents in [50, 500]:
        moved := transfer(cents) catch why:
            print("failed: {why}")
            continue
        print("moved {moved}")
```

```
begin
commit
disconnect
moved 50
begin
disconnect
rollback
failed: not enough money
```

With a real database, that's `errdefer tx.rollback()` right after `begin`, and a `commit`
at the end. [Databases](db.md) has the full version.

`defer` and `errdefer` share one order, last in first out. `errdefer` stays quiet for
`break`, `continue`, falling off the end and a `return` of a value. When you return the
result of another call, as in `return transfer(cents)`, it runs if that call failed. You
can only use it in a function that returns `T!`, because nothing else can fail.

## What you can defer

One line that does something, usually a call. The compiler refuses these (E260):

- `return`, `fail`, `break` or `continue`
- anything with `!` or `?`
- another `defer`, or a `locked` block
- a new name, as in `defer x := close()`

If your cleanup needs any of those, put it in a function and defer the call.

**Note:** if a deferred line fails, the error is dropped and your function returns what it
was going to. That goes for a call that returns an error, and in a function that returns
`T!` also for a bad index or a `.value()` on `none`, which end the line there. When you need
to know, for example that a file really was written, call it yourself before you return and
check it with `!`.

## Do you need one?

Files, processes, connections and database handles also close themselves when nothing
holds them any more. `defer` is for when you want it to happen at a point you can see, or
when the other end should get a clean goodbye.
[What the standard library closes for you](ownership.md#what-the-standard-library-closes-for-you)
has the list.

A deferred line costs nothing beyond running it. The compiler copies it to each way out
of the block, so there's no list to keep.

## Related reading

- [When things go wrong](book/failure.md): `fail`, `!` and `catch`.
- [Memory and ownership](ownership.md): `Drop`, for cleanup that belongs to a type.
- `examples/defer_cleanup.pith` and `examples/errdefer_rollback.pith`: both in full
  programs.
