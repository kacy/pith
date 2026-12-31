# Guarded locking

A `guard` block ties a lock to the data it protects. Once you've written one, the
compiler refuses any read or write of that data without the lock.

Reach for it when several tasks need the same map, list or counter. If you
haven't met it yet, [Sharing without races](book/sharing.md) is a gentler start.

## Guard some data

Declare the lock and the data together, then use `locked` to hold the lock:

```pith
guard scores_mu:
    mut scores: Map[String, Int] := {}
    mut updates: Int := 0

fn add(name: String, points: Int):
    locked scores_mu:
        scores[name] = scores.get(name).unwrap_or(0) + points
        updates += 1

fn play(name: String):
    for _ in 0..100:
        add(name, 1)

fn main():
    a := spawn play("ada")
    b := spawn play("ada")
    await a
    await b
    locked scores_mu:
        print("ada has {scores["ada"]} after {updates} updates")
```

```
ada has 200 after 200 updates
```

`scores_mu` is an ordinary `Mutex`, created for you. `scores` and `updates` are
ordinary module globals, private to the module.

Forget the lock, and the program doesn't compile:

```
error[E271]: 'scores' is guarded by scores_mu, which is not held here
  5 |     scores[name] = scores.get(name).unwrap_or(0) + points
          ^
  fix: wrap the access in `locked scores_mu:`, or mark the function `holding scores_mu`
```

Reads count too. Reading a map while another task inserts into it is as unsafe as
the write.

## Hold the lock

`locked` takes the lock on the way in and releases it on every way out: the end of
the block, `return`, `break`, `continue`, `fail`, or a `!` that passes an error
on. If the block has a `defer`, that runs first, while the lock is still held.

A lock isn't reentrant. Nesting `locked` on one you already hold would wait
forever, so it's an error (E273).

**Note:** keep the block short. Copy out what you need, let go, then do the slow
part. Every task that wants the lock waits for as long as you hold it.

## Write a helper that expects the lock

Mark the function `holding`, and it can touch the data without a `locked` block of
its own:

```pith
guard scores_mu:
    mut scores: Map[String, Int] := {}

fn bump(name: String) holding scores_mu:
    scores[name] = scores.get(name).unwrap_or(0) + 1

fn win(first: String, second: String):
    locked scores_mu:
        bump(first)
        bump(first)
        bump(second)
```

The other half of the deal is that callers must hold the lock. Calling `bump`
anywhere else gets you:

```
error[E271]: 'bump' must be called holding scores_mu, which is not held here
```

A method can hold a field's lock (`holding self.mu`), and a function can hold a
parameter's (`fn bump(p: Pool) holding p.mu:`). A `holding` helper may also return a
value guarded by the lock it holds; the caller receives that value under the same lock
and still cannot let it escape its `locked` block (E276).

Interface methods can't be marked `holding`, and neither can methods named `next`
or `show`. Loops and string interpolation call those two for you and don't check
the lock (E272). Take the lock inside the method instead.

## Put a guard inside a struct

The same block works in a struct:

```pith
struct Pool:
    frozen hosts: List[String]
    guard pick:
        next: Int

impl Pool:
    fn choose() -> String:
        locked self.pick:
            i := self.next
            self.next = (i + 1) % self.hosts.len()
            return self.hosts[i]

fn main():
    pool := Pool(hosts: ["db-1", "db-2"], next: 0)
    for _ in 0..3:
        print(pool.choose())
```

```
db-1
db-2
db-1
```

`pick` is a new field on `Pool`, and it starts unlocked. Leave it out when you build
one. Each `Pool` has its own lock, so holding `a.pick` doesn't let you touch
`b.next`.

`hosts` never changes, so it doesn't need the lock. A
[`frozen`](ownership.md#frozen-fields) field can be read from any task.

## Get data out

A list or map that leaves the block would still be the same list or map, just
without its lock. The compiler stops you returning it, storing it outside the
block, or capturing it in a closure (E276).

Copy it, or take it and leave a new one behind:

```pith
guard inbox_mu:
    mut inbox: List[String] := []

fn post(text: String):
    locked inbox_mu:
        inbox.push(text)

fn peek() -> List[String]:
    locked inbox_mu:
        return inbox.copy()

fn drain() -> List[String]:
    locked inbox_mu:
        taken := inbox
        inbox = []
        return taken

fn main():
    post("hello")
    post("again")
    print("{peek().len()} waiting")
    print("{drain().len()} taken")
    print("{peek().len()} left")
```

```
2 waiting
2 taken
0 left
```

Put the new value in soon after you read the old one. Something that can fail,
such as a call, may run between the two while only local variables have the old
value: `inbox = load_unread()` is fine, and so is `count := size(taken)` before
`inbox = []`. When only block-local, non-deferred bindings hold the taken value,
an early `return`, `fail`, `!`, or `?` that does not hand out the taken value is
also allowed before replacement, and a `holding` helper that only touches disjoint
scalar fields may run in between. Storing `taken` outside the block, returning it
before replacement, or calling a function value, interface method, or a `holding`
helper that touches guarded buffers still has to wait until the new value is in.
When you take an element, as in `taken := lists[0]`, a function can't get `lists`
in between, since it could reorder the list.

You can also replace the guarded slot with `defer` (`defer inbox = []; return inbox`),
since `defer` inside `locked` runs before the lock is released, or extract and clear an
optional with `if let j = job: job = none; return j` or a `match` whose arms clear it,
or rotate one whole guarded field into another (`old := self.previous;
self.previous = self.current; self.current = {}; return old`).

To take one entry out of a guarded map, use `m.take(key)`, read `m[key]` and call
`m.remove(key)`, or read `m.get(key)` and replace it with `m.insert(key, fresh)` in the
same block. That stops working if you change the container between the two, or read
inside a loop and replace outside it.

A few details:

- `.copy()` copies one level. A copied list of lists still shares the inner lists,
  so it can't leave. `m.values()` can leave when the map's value type holds no
  unguarded shared buffer and no reassigned counted field.
- A name you bind inside the block (`list := rooms["a"]`, a loop variable, an
  `if let`) follows the same rule as the original.
- Passing the value to a function that only reads it is fine. Passing it to one
  that keeps it isn't, and neither is passing it to a function value.
- A struct can leave, unless it reaches a list, map or set outside a guard, or a
  field such as a string that some code reassigns.

## Put data in

This works the other way round too. Whatever you store in guarded data can't stay
reachable from outside the lock. Build the value in the call, copy it, or don't use
it again afterwards.

If a function stores its parameter, its callers have to follow the rule. Here `add`
pushes its argument onto a guarded list, and the caller kept using the row:

```
error[E276]: 'add' stores it under a lock, so it must hold no buffer anything else reaches, and this argument shares one with 'row', which this scope uses again
  11 |     add(row)
               ^
  fix: pass a value nothing else holds, or a copy
```

This check only runs in a program that spawns tasks. See
[what it doesn't catch](#what-it-doesnt-catch).

## Which globals need a guard

In a program that spawns tasks, a global needs a guard if it holds a list, map, set
or struct and you change it after startup. So does a `mut` string, optional, tuple
or function value.

Leave one out and you get E309, pointing at a spawn that makes it matter:

```
error[E309]: 'hits' is a mut module global holding a shared buffer, written after module init, in a program that spawns tasks (app.pith:7)
  1 | mut hits: Map[String, Int] := {}
                                     ^
  fix: declare it in a `guard` block, mark it `threadlocal`, or stop writing it after init
```

A global you build once and only read needs nothing. Build it in its initializer
(`catalog := load()`) and drop the `mut`.

A global holding a `Mutex`, `AtomicInt`, `Channel`, `Semaphore` or `WaitGroup` doesn't need
a guard. If each task should have a value of its own, use
[`threadlocal`](concurrency.md#give-each-task-its-own-copy).

**Important:** the compiler doesn't make you guard a `mut` number or `Bool`. Two
tasks writing one won't corrupt memory, but they can lose an update. Put it in a
guard, or use an [`AtomicInt`](concurrency.md).

## Split one lock into shards

If a lock is busy, split the data. `guard name[n]:` declares `n` locks, from 1 to
4,096:

```pith
guard count_mu[4]:
    mut counts: List[Map[String, Int]] := [{}, {}, {}, {}]

fn bump(key: String):
    shard := key.len() % 4
    locked count_mu[shard]:
        counts[shard][key] = counts[shard].get(key).unwrap_or(0) + 1

# how many keys there are, across all four shards.
fn total() -> Int holding count_mu:
    mut n := 0
    for shard in counts:
        n += shard.len()
    return n

fn total_from(i: Int) -> Int:
    locked count_mu[i]:
        if i + 1 < 4:
            return total_from(i + 1)
        else:
            return total()

fn main():
    bump("ada")
    bump("grace")
    bump("ada")
    print("{total_from(0)} keys")
```

```
2 keys
```

Holding `count_mu[shard]` lets you touch `counts[shard]` and nothing else. The
compiler compares the two indexes, so use the same variable or the same number in
both places.

To look at the whole list, you need every lock. `total_from` shows the pattern the
compiler recognizes: take lock `i`, call yourself for `i + 1`, and do the work in
the `else`. With only a few shards, you can nest the `locked` blocks by hand.

Shards are for module globals. A struct can't have them.

## What you can lock

`locked` and `holding` take something the compiler can track: a variable, `self`, a
field of one, or an element of a `List[Mutex]` indexed by a variable or a number.

These are refused (E272):

| You wrote | Do this instead |
|---|---|
| `locked pick():`, a call | `m := pick()`, then `locked m:` |
| `locked box.mu:`, where `box` is a `mut` global | `b := box`, then `locked b.mu:` |
| `locked boxes[0].mu:`, where `boxes` can change | Bind the element to a local first |
| `locked h.b.mu:`, where some code reassigns `h.b` | Bind `h.b` to a local first |
| A block that changes its own lock or index | Make the change outside the block |

And some shapes of `guard` are refused (E274): a `pub` global, a global that isn't
`mut`, a `frozen` field, and any guard in a generic struct. There's no guard for
locals either. Use a struct.

### Locking by hand

`scores_mu.lock()` and `scores_mu.unlock()` still work, for a lock you need to let
go of halfway through. The function that unlocks must have locked it itself, on
every way that leads to the `unlock()`. Otherwise it could release a lock that its
caller still counts on, and that's E272. Indexed paths such as `locks[i].lock()` and
`locks[i].unlock()` also work when `i` is a literal or unchanged local and the list
cannot be mutated or swapped between the two calls (a `frozen` field on an immutable
prefix, a fresh non-`mut` local list literal that never mutates or escapes, or only
non-mutating builtin calls in between). Touching guarded data between the two is still
E271, so wrap the access in `locked`, or move it to a `holding` helper.

A mutex that guards nothing can be unlocked in another function, which is how you
write a read-write lock or a turnstile. That only works while no code passes the
mutex of a guard around, as `free(store.mu)` does, because the checker can't tell
the two kinds apart then.

## What it doesn't catch

Two tasks can each hold a lock the other one wants. That's a deadlock, and it
compiles. Run `pith lint` to catch the usual ways to get there:

| Warning | It means |
|---|---|
| E310 | You're waiting on something slow while holding a lock: `await`, `select` without a `default`, a sleep, a channel `recv`, or a file or network read |
| E311 | Two locks are taken in one order here and the opposite order somewhere else |
| E312 | You're calling a function that takes a lock you already hold |

They have limits. E310 doesn't look inside the functions you call, and it leaves
out channel `send`, which can also wait. E311 treats every value of a struct as the
same lock, so it says nothing about a transfer that locks two accounts.

There's no reader-writer lock. Readers wait for each other.

### Without a spawn

In a program that spawns no tasks, the compiler reports a guarded value only where
it is returned, stored outside the block, or captured in a closure directly. These
functions compile without an error, and each one lets the list out of the block:

```pith
guard items_mu:
    mut items: List[Int] := [1]

struct Page:
    rows: List[Int]

fn in_a_tuple() -> (List[Int], Int):
    locked items_mu:
        return (items, 1)

fn in_a_list() -> List[List[Int]]:
    locked items_mu:
        return [items]

fn in_a_struct() -> Page:
    locked items_mu:
        return Page(items)

fn from_a_branch(all: Bool) -> List[Int]:
    locked items_mu:
        return if all: items else: []

fn from_a_match() -> List[Int]:
    mut out: List[Int] := []
    locked items_mu:
        match items:
            same => out = same
    return out

fn from_a_closure() -> List[Int]:
    locked items_mu:
        same := fn(xs: List[Int]) => xs
        return same(items)

fn into_a_list(pages: List[List[Int]]):
    locked items_mu:
        pages.push(items)
```

A map literal, an enum variant and a method that keeps its argument do the same.

There is no race, because the program has only one task. If the program can reach a
`spawn`, each of these functions is E276. A library that you check by itself can
therefore pass, and then fail in a program that spawns tasks. Include a `spawn` in
its tests.

## What it costs

A `locked` block costs what `lock()` and `unlock()` cost, and `guard` and `holding`
cost nothing when the program runs. A lock nobody else wants took about 8
nanoseconds to take and release on a Ryzen 9 9950X.

## Related reading

- [Sharing without races](book/sharing.md): when to use a lock, and when not to.
- [Concurrency](concurrency.md): channels, atomics and the rules for handing values
  to a task.
- [Error codes](errors.md): every message above, with the exact rule behind it.
- [How guarded locking is designed and built](internals/guarded_locking.md): for
  people working on the compiler.
