# Idiomatic Pith

You've read [the book](book/README.md) and your code works. This page is about writing it the
way other Pith programmers would expect to find it: which of two things to reach for, and
where people trip.

For names, layout and comments, see the [style guide](STYLE.md).

## Strings

Put values straight into the string. An optional prints as its value, or as `none`:

```pith
struct Record:
    name: String
    score: Int?

fn main():
    for r in [Record("ada", 9), Record("lin", none)]:
        print("{r.name}: {r.score}")
```

```
ada: 9
lin: none
```

Lists, tuples and structs print too, with the values inside them. A struct uses its `show()`
method if it defines one, or prints its type name and fields. A field shows as `...` if it is an
enum or in a `guard` block.

When you build text in a loop, use a buffer. Adding to a string copies everything so far, every
time around:

```pith
import std.io as io

fn main() -> Int!:
    out := io.string_buffer()
    for word in ["one", "two"]:
        out.write_line(word)!
    print(out.string().trim())
    return 0
```

```
one
two
```

`std.fmt` has helpers for lists and tables of numbers, such as `fmt.join_ints(scores, ", ")`,
`fmt.float_fixed(x, 2)` and `fmt.hex(n)`.

## Loops

Let the loop hand you what you need:

| Instead of | Write |
|---|---|
| A counter and `while i < items.len()` | `for item in items:` |
| A counter next to the loop | `for item, i in items:` |
| `for key in map:` and then `map[key]` | `for key, value in map:` |
| A list of numbers to count over | `for i in 0..n:`, or `0..=n` to include `n` |

Ranges don't build a list.

## Transform a list

`map`, `filter` and `reduce` chain, and read from top to bottom. For more than one line of
work, put the body underneath:

```pith
struct Record:
    team: String
    score: Int

fn main():
    records := [Record("red", 3), Record("blue", 5), Record("red", 4)]
    high := records.filter(fn(r: Record) => r.score > 3).map(fn(r: Record) => r.team)
    print(high.join(", "))

    totals := records.reduce({}, fn(sums: Map[String, Int], r: Record) -> Map[String, Int]:
        sums[r.team] = sums.get(r.team).unwrap_or(0) + r.score
        return sums
    )
    print("red has {totals["red"]}")
```

```
blue, red
red has 7
```

To group things, `get_or_insert` saves you a lookup:

```pith no-check
by_team.get_or_insert(r.team, []).push(r)
```

`std.collections` has the ones that aren't methods: `find`, `any`, `all`, `count_where`,
`group_by`, `index_by`, `flat_map`, `partition`, `min_by` and `max_by`.

If the list is long and you only want the first few, use the lazy helpers in
[`std.iter`](iterators.md).

### List, map and set methods

| On | Methods |
|---|---|
| Lists | `push`, `pop`, `insert`, `remove(i)`, `extend`, `slice`, `contains`, `index_of`, `first`, `last`, `get`, `join`, `sort`, `reverse`, `copy`, `clear` |
| Maps | `get`, `contains_key`, `get_or_insert`, `pop`, `remove`, `keys`, `values`, `copy`, `clear` |
| Sets | `add`, `contains`, `remove`, `copy`, `clear` |

All of them have `len` and `is_empty`.

**Important:** `sort` returns a sorted copy, but `reverse` changes the list you call it on.

## Empty lists and maps

An empty `[]` or `{}` gets its type from an annotation, from the parameter you pass it to, or
from the first thing you put in:

```pith no-check
mut names: List[String] := []
mut tasks := []
tasks.push(spawn worker())
```

Write the annotation when the first `push` is far enough away that a reader would have to go
looking.

Set elements and map keys can be integers, `Bool`, payload-free enums, `Pointer`, `String`,
`Bytes`, or deeply immutable structs and payload-carrying enums marked `@derive(Eq, Hash)`.
Other types are rejected (E254). `Bytes` and `@derive(Eq, Hash)` keys are hashed and
compared by content, so equal values from different places find the same entry.

## Share or copy

Assigning a list, map, set or struct gives it a second name. A change through one shows up
through the other.

If your function wants to change its argument for its own use, call `.copy()` first, so the
caller isn't surprised. A copy is one level deep. A copied list of structs holds the same
structs.

`==` and `!=` compare `List`, `Map`, and `Set` by content when their element or value types
support structural equality (E217 otherwise):

```pith
fn main():
    parts := "a,b".split(",")
    print("{parts == ["a", "b"]}")
```

```
true
```

Comparing two plain structs with `==` asks whether they are the same handle. Add
`@derive(Eq)` on a struct when you want field-by-field equality (and `@derive(Debug)` for
`debug(x)` formatting).

## Closures

A closure keeps the values it uses from around it, as they were when you made it:

```pith
fn main():
    mut n := 1
    add := fn(x: Int) => x + n
    n = 100
    print("{add(1)}")

    seen: List[Int] := []
    note := fn(x: Int) -> Void:
        seen.push(x)
    note(5)
    print("{seen.len()}")
```

```
2
1
```

You can't assign to an outside variable from inside a closure (E269), because only the copy
would change. Return the new value, or keep it in a list, a map or a struct field, as `seen`
does.

Write `_` for a parameter you don't use, as in `fn(_: Int, name: String) => name`.

A method without a call is a closure too. It holds the value in front of the dot:

```pith
fn main():
    known := {"ada", "bo"}
    print(["bo", "cyd", "ada"].filter(known.contains).join(", "))
```

```
bo, ada
```

A method of your own has its parameter types written down, so `check := seen.has` works
anywhere. A built-in one like `contains` takes them from the function it's passed to, or
from a type you write: `check: fn(String) -> Bool := known.contains`. For a method with type
parameters, write the closure yourself.

## Build structs

Name the fields when two have the same type, or when one is a `Bool`. Give a field a default
when most callers won't care:

```pith
struct Config:
    host: String
    port: Int = 8080
    tls: Bool = false

fn main():
    dev := Config(host: "localhost")
    prod := Config(host: "example.com", port: 443, tls: true)
    print("{dev.host}:{dev.port}, {prod.host}:{prod.port}")
```

```
localhost:8080, example.com:443
```

`Point(3, 4)` is fine without names.

A default is worked out each time a struct is built without the field, by your code or by a
decoder such as `json.decode_text`. It can call a function, and it can read a global that is
declared above the struct.

## Sort

```pith
import std.algo as algo
import std.collections as collections

struct Player:
    name: String
    age: Int
    score: Int

fn main():
    players := [Player("lin", 31, 7), Player("ada", 36, 9), Player("bo", 24, 7)]
    by_score := collections.sort_by_key(players, fn(p: Player) => p.score)
    by_name := algo.sort_by_key(players, fn(p: Player) => p.name)
    by_age := collections.sorted_by(players, fn(a: Player, b: Player) => a.age < b.age)
    for list in [by_score, by_name, by_age]:
        print(list.map(fn(p: Player) => p.name).join(", "))
```

```
lin, bo, ada
ada, bo, lin
bo, lin, ada
```

| You have | Use |
|---|---|
| Numbers or strings | `xs.sort()` |
| An `Int` to sort by | `collections.sort_by_key` |
| A `String` to sort by | `algo.sort_by_key`, or `algo.sort_by_key_desc` for Z to A |
| Your own idea of order | `collections.sorted_by`, also called `sort_by` |
| Two lists to put in the same order | `sorted_int_positions`, `sorted_string_positions` or `sorted_positions`, then `gather_positions` |

They all return a new list, and items that tie keep their order. The exception is
`sort_by_key_desc`, which leaves ties in reverse. To sort by two things, sort by the less
important one first.

A key function runs once for each item. A comparison runs many times, so keep it cheap. It must
return `false` for two equal items.

`sort()` works on strings, numbers and `Bool`. On a list of structs, lists or enums it's a
compile error (E219), because Pith can't guess the order you want.

## Something missing, or something wrong

A function that might not have an answer returns `T?`. A function that might not work returns
`T!`.

- **`T?`** when nothing there is normal: a search with no hits, an optional setting, a closed
  channel. The caller uses `if let`, `match` or `unwrap_or`.
- **`T!`** when somebody will want to know why: files, networks, bad input. The caller uses `!`
  or `catch`.

If you can't decide, picture the call. If you'd mostly write `!`, it's a `T!`. Avoid `T?!` unless
"nothing there" and "it broke" really are two different answers.

A plain `T!` carries a message. Use `T!YourError` when callers need to tell failures apart:

```pith
enum LoadError:
    Missing(String)
    BadLine(Int)

fn load(n: Int) -> Int!LoadError:
    if n == 0:
        fail LoadError.Missing("sites.txt")
    if n == 1:
        fail LoadError.BadLine(4)
    return n

fn main():
    for n in 0..3:
        got := load(n) catch why:
            match why:
                LoadError.Missing(path) => print("no {path}")
                LoadError.BadLine(line) => print("line {line} is broken")
            continue
        print("loaded {got}")
```

```
no sites.txt
line 4 is broken
loaded 2
```

A `catch` with a block has to leave: `return`, `fail`, `continue` or `break`. With a plain value,
as in `load(n) catch 0`, it fills in the gap.

## Get something from a list or map

There are two ways to ask, and they mean different things:

| You write | It means | If it isn't there |
|---|---|---|
| `xs[i]`, `m[key]`, `s[i]`, `b[i]` | "I know it's there" | The program stops, with a message and a line number |
| `xs.get(i)`, `m.get(key)`, `s.get(i)`, `b.get(i)`, `arr.get(i)`, `xs.first()`, `xs.last()` | "Is it there?" | You get `none` |

Setting `xs[i] = v` past the end stops the program too. Setting `m[key] = v` adds the key.

This rule is the same inside and outside `T!` functions: indexing (`xs[i]`, `m[key]`) always
traps on a miss instead of silently turning into a `T!` error. When a missing key or index
should return an error, use `.get(...)` and write the failure explicitly:

```pith
fn setting(config: Map[String, Int], key: String) -> Int!:
    if let val = config.get(key):
        return val
    fail "missing setting: {key}"

fn main():
    config := {"workers": 4}
    print("{setting(config, "workers") catch 1}")
    print("{setting(config, "port") catch 8080}")
```

```
4
8080
```

For a default, write `m.get(key).unwrap_or(0)`. It reads the same on lists, maps, strings,
bytes, and arrays.

`env.get(name)` from `std.env` works this way too. A variable that's set but empty gives you `""`,
and `none` means it isn't set.

Two `index_of` methods differ here. On a list you get an `Int?`, and on a string you get `-1` for
"not there".

## Clean up

Put the `defer` on the line after you open something. Use `errdefer` for undoing work that didn't
finish, such as rolling back a transaction. [defer](defer.md) has the rules.

If the cleanup belongs to a type of yours, give it a
[`Drop`](ownership.md#run-cleanup-when-a-value-dies), and nobody has to remember.

## Interfaces and generics

If every item has the same type, use a bound: `fn total[T: Shape](items: List[T])`. If they're
mixed, use the interface as the type: `fn total(items: List[Shape])`.
[Interface values](interface_values.md) compares the two.

## Tests

Put a `test` next to the code it checks, in the same file. `assert_eq` shows you both sides when
it fails:

```pith
fn slug(title: String) -> String:
    return title.to_lower().replace(" ", "-")

test "a slug has no spaces":
    assert_eq(slug("Two Names"), "two-names")
```

A project made by `pith new` runs them with `make test`, and has `make check`, `make lint` and
`make fmt` as well.

## Related reading

- [Style guide](STYLE.md): naming, comments and layout.
- [Memory and ownership](ownership.md): what sharing a value means for its lifetime.
- [Concurrency](concurrency.md): what you can share between tasks.
- [Testing](testing.md): everything `test` can do.
