# Sharing without races

`lookout` will soon have two jobs running side by side. One checks the sites, and
the other serves a page with the results. Both need the same map.

Here's the obvious way to do that:

```pith no-check
fn record(board: Map[String, Int], name: String, millis: Int):
    board[name] = millis

fn main():
    mut board: Map[String, Int] := {}
    blog := spawn record(board, "blog", 84)
    shop := spawn record(board, "shop", 912)
    await blog
    await shop
    print("{board.len()} sites on the board")
```

Two tasks writing to one map is a data race. In many languages this compiles,
passes its tests and works on your laptop. Then it corrupts the map on some
Tuesday when the server is busy.

In Pith it doesn't compile:

```
error[E248]: a spawned task cannot take this value: it shares a buffer with 'board', which this scope uses again, and both tasks would reach it
  6 |     blog := spawn record(board, "blog", 84)
                               ^
  fix: hand over a value nothing else holds: build it in the call, or move a local the scope does not use again
```

A list, map or set can belong to one task at a time. You have three ways to
work with that.

## Give it away

If you don't use a value after you hand it over, there's no problem:

```pith
fn total(readings: List[Int]) -> Int:
    return readings.reduce(0, fn(sum: Int, n: Int) => sum + n)

fn main():
    readings := [84, 912, 120]
    adding := spawn total(readings)
    print("{await adding}")
```

That's allowed because `main` never touches `readings` again. If it needs to, make
a copy first and spawn with the copy.

Channels follow the same rule. Whatever you send, you've given away.

## Don't share, return

`check_all` in the last chapter never ran into any of this. Each task made its own
`Report` and returned it, and one task put the list together. When you can
arrange things like that, do.

## Put a lock on it

Sometimes two tasks really do need the same map. Here's `board.pith`:

```pith no-check
# the latest report for every site, shared by the checker and the web page.
from checks import Report, describe

guard board_mu:
    mut board: Map[String, String] := {}

# keep the newest report for a site.
pub fn record(report: Report):
    locked board_mu:
        board[report.name] = describe(report.status)

# one line of text per site, in name order.
pub fn lines() -> List[String]:
    mut out: List[String] := []
    locked board_mu:
        for name, status in board:
            out.push("{name}: {status}")
    return out.sort()
```

`guard` declares a lock and the data behind it. `locked` holds the lock for the
length of a block and lets go however the block ends: a `return`, a `fail`, or
falling off the bottom.

Now forget the lock. Take `locked board_mu:` out of `record`:

```
error[E271]: 'board' is guarded by board_mu, which is not held here
  9 |     board[report.name] = describe(report.status)
          ^
  fix: wrap the access in `locked board_mu:`, or mark the function `holding board_mu`
```

In most languages, the link between a mutex and its data is a comment that says
`// protects board`. Here it's part of the program, and the compiler reads it.

Notice that `lines` builds a new list and returns that. If it returned `board`
itself, the caller would have the map without the lock. The compiler refuses that
too, with E276.

**Note:** keep locked blocks short. Copy out what you need, let go, and do the
slow part afterwards. `pith lint` warns you if you wait on the network while
holding a lock.

## What this doesn't catch

Two tasks can still each wait for a lock the other one holds. The linter warns
when it sees two locks taken in opposite orders, but a deadlock isn't a compile
error.

[Guarded locking](../guarded_locking.md) has the full rules, including locks
inside structs.

The board is safe to read from anywhere. Let's put it on a page.
