# Channels: cost and closing

A channel is freed like a string or a list: when the last thing holding it goes
away. You don't have to close it first, and anything still queued goes with it.

For how to use channels, see
[Send values over a channel](concurrency.md#send-values-over-a-channel). This page
is about what one costs and what `close` does.

## What a channel costs

192 bytes, plus 16 for each slot. The slots are allocated up front, and rounded up to
a power of two (at least 2). A channel without a buffer has one slot that it doesn't use:

| Channel | Bytes |
|---|---|
| `Channel[Int]()` | 208 |
| `Channel[Int](1)` | 224 |
| `Channel[Int](64)` | 1,216 |
| `Channel[Int](256)` | 4,288 |

You pay for the slots even if you never send anything, so don't ask for a huge
capacity just in case. The most you can have is 16,777,216. Ask for more and that's
what you get.

To see what your own program uses, run it with `PITH_PERF_STATS=1`. It prints a line
like this when it exits:

```
  channels: new=1 closed=0 freed=1 retained_bytes=4288 freed_bytes=4288
```

`retained_bytes` is everything the program ever allocated for channels, and
`freed_bytes` is what it gave back.

**Note:** a gRPC or HTTP/2 stream holds about 4.5 KB of channels on the client while
it's open.

## What close does

`close()` says no more values are coming. What's already queued can still be received:

```pith
fn main():
    orders := Channel[String](4)
    orders.send("tea")
    orders.send("cake")
    orders.close()
    print("{orders.send("scone")}")
    print("{orders.recv().unwrap_or("nothing")}")
    print("{orders.recv().unwrap_or("nothing")}")
    print("{orders.recv().unwrap_or("nothing")}")
```

```
false
tea
cake
nothing
```

Everyone waiting on the channel wakes up:

- A task waiting in `recv` gets what's left, then `none`.
- A task waiting in `send` gets `false`, unless its value was already taken.

If `send` returned `true`, the value is either received or still in the queue. It isn't
lost by a close at the same moment.

Closing twice is harmless. The second `close` returns `false`.

## One way to leak

A channel that holds itself is never freed. That takes some doing: you'd have to send
the channel, or something that holds it, into the channel and never receive it. It's
the same leak as any other [reference loop](ownership.md#break-a-loop-with-weak).

## Related reading

- [Concurrency](concurrency.md): tasks, channels, `select` and locks.
- [How channels are owned and freed](internals/channel_ownership.md): the
  implementation, for people working on the runtime.
