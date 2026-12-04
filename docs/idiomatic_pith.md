# Idiomatic Pith

This is the current style for everyday Pith code. It favors direct data flow,
small helpers, and examples that read like application code instead of compiler
tests. For naming, layout and comments, see [STYLE.md](STYLE.md).

## Printing and strings

Prefer interpolation for one-off values:

```pith
print("count: {items.len()}")
print("best: {record.name} ({record.score})")
```

An optional interpolates as its payload's text, or as `none` when it is empty,
so a value that may be missing needs no unwrapping to be shown:

```pith
mut found: Int? := lookup(key)
print("found: {found}")    # "found: 4" or "found: none"
```

Use `std.fmt` when formatting is reused or when a value is a common collection
shape:

```pith
import std.fmt as fmt

print("scores: {fmt.ints(scores)}")
print("names: {fmt.join_strings(names, ", ")}")
```

Use `std.io.string_buffer()` for builders and parsers that append in a loop.
Do not build long strings by repeatedly adding `value.to_string()` unless that
is the clearest expression.

## Collections

Use `for item in items`, `for item, index in items`, or `for key, value in map`
before reaching for a manual `while index < items.len()` loop or `for key in map: value := map[key]`.
When you need an integer index, use range-for instead of building a list of integers:

```pith
for i in 0..items.len():
    print("{i}: {items[i]}")

for i in 0..=10:    # inclusive upper bound
    total = total + i
```

Both forms compile to a counted loop with no allocation. They're the
default for "do this N times" or "index into a parallel list".

For everyday list transforms, prefer the method form on the list, which
reads top to bottom and chains:

```pith
names := records.map(fn(r: Record) => r.name)
seniors := records.filter(fn(r: Record) => r.years >= 5)
total := records.reduce(0, fn(acc: Int, r: Record) => acc + r.score)
```

When the callback needs more than one expression, write it as a block lambda
in place. The body goes on the lines below the header, and the call continues
on the first line indented less than the body:

```pith
by_team := records.reduce({}, fn(acc: Map[String, Int], r: Record) -> Map[String, Int]:
    mut out := acc
    out[r.team] = out.get(r.team).unwrap_or(0) + r.score
    return out
)
```

An empty `{}` or `[]` accumulator takes its type from the callback's first
parameter.

The free-function forms in `std.collections` (`map_list`, `filter_list`,
`fold_list`, `max_by`, …) are still there when you already hold a
function and want to pipe it, or when you need a helper the method
surface doesn't cover yet:

```pith
import std.collections as collections

best := collections.max_by(records, fn(record: Record) => record.score)!
```

A closure captures each outer variable it uses by value, when the closure is
created. Assigning a captured variable inside the closure is rejected with
E269, since the write would only change the closure's copy. To carry state
out of a closure, return it, or keep it in a struct field or a collection:
the closure copies the handle, so `counts.push(x)` or `acc.total += x` inside
it updates the value the caller sees.

```pith
mut n := 0
bump := fn() => n + 1      # reads n as it was when bump was created
n = bump()                 # assign outside the closure
```

When a pipeline runs over a large collection or you only need the first
few elements, switch to the lazy adapters in `std.iter`. The chain
fuses and the source is walked once. See `docs/iterators.md` for the
protocol and worked examples.

An empty literal takes its element type from an annotation when you give one
(`mut names: List[String] := []`), from the parameter it is written into
(`f([])` where `f` takes a `List[String]`), and otherwise from the first value
stored into it: `mut tasks := []` followed by `tasks.push(spawn worker())`
types `tasks` as a list of tasks. Annotate when the first store sits far from
the declaration and a reader would have to hunt for it.

Collections are shared handles. If a function needs to mutate its own top-level
container, call `.copy()` (or `copy_list`, `copy_map`, `copy_set` from
`std.collections`). Lists also support `.pop() -> T?` and `.extend(other)`,
maps support `.pop(k) -> V?` and `.get_or_insert(k, default) -> V` (handy for
grouping: `groups.get_or_insert(k, []).push(item)`), and strings support
`.strip_prefix(p) -> String?`, `.strip_suffix(s) -> String?`, and
`.split_once(sep) -> (String, String)?`.

A set element or a map key is an `Int`, a `String`, or `Bytes`; the checker
rejects anything else (E254). A `Set[Bytes]` or `Map[Bytes, V]` compares its
keys by content, so a key read off a socket and the same bytes built from a
string find one entry, and the container keeps its own copy of each key
rather than a count on your bytes value:

```pith
mut seen: Set[Bytes] := {}
seen.add(bytes.from_string_utf8("abc"))
print("{seen.contains(frame.slice(0, 3))}")   # true when the frame starts with abc

mut names: Map[Bytes, String] := {}
names[digest] = "release-1"
for key in names:                             # fresh bytes values, in no fixed order
    print("{key.len()}")
```

`==` and `!=` are not defined on lists, maps and sets: on a collection they
would compare the handles, so two lists with the same elements would compare
unequal. The checker refuses them (E217). Compare contents with
`lists_equal(a, b)` or `sets_equal(a, b)` from `std.collections`, or with
`assert_eq(a, b)` in a test. A comparison with `none` (`maybe_items == none`)
is still allowed.

```pith
from std.collections import lists_equal

if lists_equal(parts, ["a", "b"]):
    print("match")
```

Struct fields can be updated in place. Structs are heap-allocated reference
values, so a write through one handle is visible through every other handle
to the same instance. That is useful for stateful iterators and small caches,
and a foot-gun when you wanted a copy:

```pith
struct Counter:
    cur: Int
    hi: Int

impl Counter:
    fn next() -> Int?:
        if self.cur >= self.hi:
            return none
        v := self.cur
        self.cur = self.cur + 1
        return v
```

Build a struct positionally, or name the fields when that reads better. Named
fields can come in any order, and any field with a default may be left out.

```pith
struct Config:
    host: String
    port: Int = 8080
    tls: Bool = false

dev := Config(host: "localhost")
prod := Config(host: "example.com", port: 443, tls: true)
```

Named fields work on generic structs too, whether the type argument is
written out (`Box[Int](value: 5)`) or inferred (`Box(value: 5, label: "hi")`).

## Sorting

`std.collections` holds the generic sorts. `sorted_by` (and its alias
`sort_by`) takes a comparator, `sort_by_key` takes an integer key, and
`std.algo.sort_by_key` takes a string key. All of them return a fresh list and
leave the input alone, so an alias to the argument still reads the original
order.

```pith
import std.algo as algo
import std.collections as collections

by_score := collections.sort_by_key(players, fn(p: Player) => p.score)
by_name := algo.sort_by_key(players, fn(p: Player) => p.name)
by_age := collections.sorted_by(players, fn(l: Player, r: Player) => l.age < r.age)
```

All of them are stable sorts, so elements that compare equal keep their input
order. `collections.sorted_by` and `sort_by` use natural merge sort;
`collections.sort_by_key` (`Int` keys) and `algo.sort` use stable LSD radix
sort (with an O(n) sorted/reverse run check and insertion/merge for small
inputs), and `algo.sort_by_key` (`String` keys) and `algo.sort_strings` use
LCP-aware 8-byte-word LSD radix sort with tie-group refinement. Sort on a
secondary key first and a primary key second and you get a compound order.
`algo.sort_by_key_desc` is the one exception: it sorts ascending and then
reverses, so equal keys come back in reverse input order rather than input
order.

The key-taking sorts call the key function exactly once per element, in input
order, before any comparison happens, and sort against the cached keys. This
matters in two ways. An expensive key, one that formats a string or hashes a
field, is paid for n times instead of n log n, and a key function with a side
effect runs exactly n times.

The comparator in `sorted_by` carries no such promise. It runs O(n log n) times
and the exact count is not part of the contract. It must be a strict order,
meaning `less(x, x)` is false and `less(a, b)` and `less(b, a)` are never both
true. Anything else gives an undefined result.

When you want the permutation rather than the sorted list, `sorted_positions`
(and `sorted_int_positions` / `sorted_string_positions` for key-based sorts)
returns the input positions in sorted order and `gather_positions` copies
elements out in a given order. The other sorts are built on those position
helpers. Use them directly to reorder two parallel lists by the same key, or
when what you want is where an element moved rather than the element itself.

## Errors and tests

Use bare `T!` for simple string errors. Use `T!SomeError` when callers need to
inspect the error payload.

Prefer `catch`, `unwrap_or`, and `or_else` when they make recovery clearer than
manual `is_err` branching.

## Cleanup with `defer` and `errdefer`

Pair a cleanup with the thing it cleans up, right where you acquire it. `defer`
schedules a statement to run on every exit from the block: falling off the end,
a `return`, a `fail`, or a `!` that propagates. You write the close once, next to
the open, and the error path can't skip it:

```pith
fn write_report(path: String) -> Int!:
    f := open(path)!
    defer f.close()

    f.write("line one")!    # if this fails, f still closes on the way out
    f.write("line two")!
    return 2
```

Reach for it wherever you'd otherwise close a file, unlock a mutex, or release
any resource by hand. Defers within a block run last-in-first-out, and a defer
inside a loop belongs to that iteration.

`errdefer` is the error-only sibling: it runs when the block exits through a
`fail` or a `!`, and stays quiet on a normal return. Use it to undo a
half-finished change. A transaction rollback is the motivating case:

```pith
fn transfer(db: Db, src: Int, dst: Int, cents: Int) -> Int!:
    tx := db.begin()!
    errdefer tx.rollback()   # only if we leave through an error

    tx.debit(src, cents)!
    tx.credit(dst, cents)!
    tx.commit()!
    return cents
```

If `debit` or `credit` fails, the `!` propagates and the rollback runs. If the
`commit` succeeds, the `errdefer` does not fire. A plain `defer` would roll back
the commit you just made. See [defer.md](defer.md) for the full rules, including
what you can and can't defer.

## Absence: `T?` vs `T!`

Pith has two distinct shapes for "no value here". Pick by intent:

- **`T?` (Optional)**: for *predictable* absence the caller routinely
  handles. Lookup misses, end-of-stream, optional config fields, channel
  closure. Construct with `none`; consume with `if let`, `match`,
  `unwrap_or`, or `?` inside a `T!` function. Examples: `Map.get`, `Channel.recv`,
  `std.strings.get`.
- **`T!` (Result)**: for *unexpected* failure the caller usually wants to
  propagate. I/O, parsing, network, anything with an external cause.
  Construct with `fail`; consume with `!`, `catch`, `unwrap_or`, `or_else`.
  Examples: `fs.read`, `parse_port`, `tls.dial`.

Rule of thumb: if the caller would write `if x == none: ...` more often than
`!`, use `T?`. If they'd write `v := x!` more often than `match`, use `T!`.
Don't double-wrap (`T?!` or `T!?`) unless absence and failure are distinct
outcomes; usually one or the other tells the whole story.

## Safe access on containers

`map[k]`, `list[i]`, `s[i]`, and `bytes[i]` are the "I know it's there"
form. If the key or index isn't there, the runtime prints a structured
`pith runtime error: ...` with a native `file:line` stack trace (unless
`PITH_BACKTRACE=0`) and exits. A store `list[i] = v` with `i` outside
the list and `.value()` on a `none` stop the same way; `map[k] = v` inserts a
missing key. That's the right behavior for tables you just populated, loops
that already bounded `i`, and struct fields you invariantly initialized. There
a miss is a real bug and should crash loudly instead of flowing through as a
zero.

Inside a `T!` function, `map[k]`, `list[i]`, `list[i] = v` and `.value()`
instead propagate the miss as an error, which the caller can `catch` or
`unwrap_or`. So the same syntax means "assert" outside a Result context and
"propagate" inside, with no special operator. (The propagated error carries a
generic message, `index out of bounds` or `value() on none`; supply your own
with an explicit `fail` when the caller needs one.)

This applies only when the error type is a String: `T!` or `T!String`. A
`T!E` function with a struct or enum `E` has no `E` to build from a miss, so
there the miss stops the program as it does outside a fallible function. Use
`.get(i)` or `.get(k)` and `fail` with your own `E` when the caller should
handle it. Inside an isolated HTTP or gRPC handler, the stop fails that one
request (see [failure isolation](failure_isolation.md)).

```pith
fn config_value(cfg: Map[String, Int], key: String) -> Int!:
    return cfg[key]                              # propagates on miss

fn main() -> Int!:
    port := config_value(cfg, "PORT") catch 8080 # recover here
    ...
```

When the recovery is control flow instead of a value (answer a 401, skip
this item, stop the loop), `catch` takes a block. The block runs only on the
error path and has to leave (`return`, `fail`, `continue` or `break`), since
it produces no value for the binding:

```pith
fn handle(req: web.Request) -> http.HttpResponse:
    session := jwt.verify_hs256(token, secret, expected) catch:
        return http.unauthorized_response()
    ...

for line in lines:
    parsed := parse_row(line) catch:
        continue                       # skip the malformed row
```

Name the error after `catch` when the block needs it. The name holds the
result's error and is visible only inside the block:

```pith
for line in lines:
    parsed := parse_row(line) catch err:
        print("skipping row: {err}")
        continue
```

When you want to _observe_ the miss without crashing or propagating, for
example to distinguish "not present" from "present with value 0", use the
`.get()` methods, which return `T?`:

```pith
count := stats.get("hits").unwrap_or(0)          # None -> 0, Some(0) -> 0
hit := stats.get("hits")                         # distinguishes the two:
if hit != none:                                  #   Some means it was recorded,
    record(hit?)                                 #   none means missing
first := xs.first()                              # List[T] -> T?
last := xs.last()                                # ditto
peek := xs.get(i)                                # index-checked
letter := s.get(i)                               # String -> String?
```

Prefer `.get(k).unwrap_or(d)` over `Map.get_default(k, d)`. Both work,
but the composed form reads left-to-right and is spelled the same on lists,
maps and strings.

`env.get(key)` returns `String?`: `Some(value)` when set (including
empty string), `none` when unset.

The same rule applies to iterators (`std.iter.next() -> T?`) and channel
receives (`Channel[T].recv() -> T?`): the safe-access surface uses `T?`,
the assertion surface uses direct dereference.

Write colocated `test` declarations for stdlib behavior. Inside a `test` block
use the built-in `assert` and `assert_eq` (which compares by value and reports
decoded failures); keep golden stdout examples for end-to-end behavior. See
[testing.md](testing.md) for the full picture.

## Interfaces: bound or value

An interface works two ways. As a bound, `fn total[T: Shape](items: List[T])`
is specialized for each `T`, and every item in one call has the same type. As
a type, `fn total(items: List[Shape])` takes items of any mix of implementing
types, and each method call is dispatched at run time.

```pith
shapes: List[Shape] := [Circle(r: 1.0), Square(side: 2.0)]
for s in shapes:
    print(s.name())
```

Use the bound when the items share a type or the call is hot; use the
interface type when the values really are mixed (handlers, plugins, a scene of
shapes). A conversion boxes the value, so it costs an allocation, and a call
through it cannot be inlined. See [interface values](interface_values.md).

## Packages

`pith new <name>` should produce a project that can immediately run:

```sh
make check
make test
make lint
make fmt
```

Keep public functions documented, keep examples small, and prefer one module per
file with directories as namespaces.
