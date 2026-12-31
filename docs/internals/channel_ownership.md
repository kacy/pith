# How channels are owned and freed

This page is for people working on Pith itself. To use the feature, read
[Channels: cost and closing](../channel_ownership.md).

A `Channel[T]` is a reference-counted value: `ir_rc_kind` answers `"channel"`,
so a handle in a local, a struct field, a container element, or a closure
capture is retained on copy and released at scope exit
(`pith_channel_retain` / `pith_channel_release`), and the channel's body is
freed at the last owner, with any values still queued released by the payload
tag the constructor recorded. `close()` marks the channel closed and wakes
whoever waits for it. It does not free the channel, and it does not need
to.

The runtime (`runtime/src/concurrency/channel.rs`) makes, counts and frees
channels. Everything that a program does with one is in
`std/runtime/channel.pith`, which has the offsets of the channel's words. A unit
test in `channel.rs` compares them.

This page records how that model works, what a channel costs, and how it
replaced the earlier design, in which a channel was never freed (issues #960
and #984).

## What a channel costs

A channel is one allocation: a fixed part of 192 bytes and a ring of 16 bytes
per slot. The fixed part is three cache lines, because the position of the next
send and the one of the next receive have a line each. The ring is eager:
`pith_channel_new` allocates `capacity.next_power_of_two().max(2)` slots,
whether or not a value is ever sent. An unbuffered channel has one slot that
nobody can use, so that the code which looks at the next slot has no other case.

| Capacity | Ring slots | Bytes requested |
|---|---|---|
| 0 (unbuffered) | 1 | 208 |
| 1 | 2 | 224 |
| 64 | 64 | 1,216 |
| 256 | 256 | 4,288 |

All of it returns at the last release. `PITH_PERF_STATS=1` reports

```
  channels: new=N closed=C freed=F retained_bytes=B freed_bytes=D
```

`retained_bytes` sums the allocation request of every channel the process
created, and `freed_bytes` the part handed back. A loop that creates and
closes 20,000 channels of capacity 256 reports `freed=20000` and equal
`retained_bytes` and `freed_bytes`.

Each HTTP/2 stream has an `Inbox` with a `Channel[StreamEvent](STREAM_INBOX_CAP)`
(256 on the client, 64 on the server) and a `Channel[Int](CREDIT_POKE_CAP)` per
stream (`std/net/http2/connection.pith`), so a streaming RPC holds about 4.5 KB
of channels for as long as the stream lives. Unary requests on the inline path
create no channels.

## How the count works

`"channel"` has a row in every kind table at its own code: element tag 8,
closure capture tag 9 (`CLOSURE_TAG_CHANNEL` in `runtime_core/closure.rs`), tuple
element letter `h`. `pith_channel_new` takes the payload's element tag as a
second argument and records it on the channel, because the binding keeps only
`"channel"` and the constructor site is the one place that knows `T`. The last
release drains values never received and releases each by that tag after it
has freed the channel. A payload that is itself a channel releases through the
same path.

A value sent is a store into a counted container: a borrowed value takes a
count at the send (`ir_resolve_container_store_call`), and the receive hands its
optional shell a destructor for the payload. See
[ownership.md](ownership.md).

A call takes a count of its own only when it has to wait (`pith_channel_hold`),
and gives it back after its last use of the channel. The caller may have borrowed
the handle from something that another task owns, and that task can let go in the
meantime. A call that doesn't wait takes no count: it validates its handle by
alignment and a magic word and pays nothing else. A select has a count of each
channel from the start, which it takes over from the program. A freed channel
has its magic word scrubbed, so a stale handle
fails that check and gets the closed-and-drained default, the same way a
garbage handle does.

## What close does

`channel_close` sets the top bit of `SENT`, the position of the next send, with an
atomic addition. A send claims its position with a compare-and-set on the same word,
so no send can claim one after the close, and none that did is lost. Then the close
tells everyone on both lists to try again, under the channel's lock:

- A receiver takes what is left in the buffer, and then returns `none`.
- A sender finds the bit and returns `false`. Its value is still the caller's.
- A sender whose value a receiver has taken is no longer on the list, and returns
  `true`, even though the channel closed before it ran again.

A closed channel still yields its buffered values, and a second close is a
no-op that returns `false` (`tests/cases/test_channel_runtime.pith`).

A sender can have claimed a slot just before the close without having filled it.
A receiver on the closed channel waits for that value before it reports the
channel empty, so every send that reports success is received before `recv` returns
`none`. Any values left unread when the last handle drops are released with the
channel.

## Limits

- Under `PITH_CYCLE_GC=1`, `Channel[T]` buffers itself as a cycle suspect
  (`CYCLE_KIND_CHANNEL`) on non-zero release and traces the values in its
  buffer alongside `List[Channel]`, `Map[K, Channel]`, and closure captures. The
  value of a sender that waits belongs to the sender, whose count keeps it alive.
  A cycle whose only edge to a `Channel` lives in a compiler-generated struct,
  enum, tuple, or optional tracer remains uncollectable and degrades to a leak
  (see [ownership.md](ownership.md)).
- Whether 256 is the right client inbox capacity has not been measured. A
  smaller inbox costs less per stream. The reader task never waits for a full
  inbox. It joins the data that follows into one buffer (`Inbox` in
  `std/net/http2/connection.pith`), so a smaller inbox joins sooner when one
  consumer falls behind.

## How it got here

A survey of the tree found channels shared between several owners as the
normal case: handed to spawned tasks, stored in struct fields and maps, aliased
across a `Context` and its `CancelToken`, and copied out of a map under a
mutex. Five designs were weighed: an RC kind for channels, an owning registry
with generation-tagged handles, scope-bound channels the checker keeps from
escaping, a permanent allocation with a smaller ring, and deferred
reclamation for the lock-free fast path. Scope-bound channels would have broken
`spawn` hand-off and most of std, and a registry would only have moved the
question of who calls `free`.

The first version that shipped freed a closed and drained channel's body
through per-thread hazard slots and kept a small stub forever, so an address
could never name a different channel. It cost the OS-thread backend about 14%
of `chan_fanout` throughput. It was then replaced by the RC kind described
above (#1020, #1021): the stub, the hazard guard and the limbo list are gone,
and a channel is one allocation owned by its count.

The operations and `select` were Rust code at first. They moved to
`std/runtime/channel.pith` in December 2026, and with them went the condition
variables and the separate lists for tasks and threads, which had made up more than
half of a channel's 448 bytes.
