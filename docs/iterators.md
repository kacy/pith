# Iterators

A `for` loop walks lists, maps, sets, strings and ranges. It also walks any type of yours
with a `next` method, so a cursor, a parser or a paged API can work in a loop like a list
does.

## Count with a range

```pith
fn main():
    for i in 0..3:
        print("{i}")
    for i in 1..=3:
        print("up to and including {i}")
```

```
0
1
2
up to and including 1
up to and including 2
up to and including 3
```

`0..3` stops before 3 and `1..=3` includes it. Neither builds a list. If the start is past
the end, the loop doesn't run at all.

## Loop over a collection

Add a second name to get the index from a list, or the value from a map:

```pith
fn main():
    for name, i in ["ada", "grace"]:
        print("{i} {name}")
    for name, age in {"ada": 36}:
        print("{name} is {age}")
```

```
0 ada
1 grace
ada is 36
```

**Note:** looping over a `String` gives you one byte at a time. For characters, see
[Unicode](unicode.md).

## Make your own type work in a loop

Give it a `next` method that returns an optional. The loop calls it until it returns
`none`:

```pith
struct Countdown:
    left: Int

impl Countdown:
    fn next() -> Int?:
        if self.left == 0:
            return none
        self.left -= 1
        return self.left + 1

fn main():
    timer := Countdown(3)
    for n in timer:
        print("{n}")
    for n in timer:
        print("again {n}")
    print("liftoff")
```

```
3
2
1
liftoff
```

The second loop did nothing, because `timer` had already run out. Each call to `next`
moves it along. To walk it again, build a new one.

`next` can't fail. It has to return `T?`, so a `T?!` won't work in a `for` loop. Call it
yourself with `while let n = source.next()!:`.

## Use the helpers in std.iter

`std.iter` has functions that take any iterator. To pass yours, implement the `Iterator`
interface and say what it yields:

```pith
from std.iter import Iterator, to_list, map_iter

struct Countdown:
    left: Int

impl Iterator for Countdown:
    type Item = Int

    fn next() -> Item?:
        if self.left == 0:
            return none
        self.left -= 1
        return self.left + 1

fn main():
    print("{to_list(Countdown(3))}")
    print("{to_list(map_iter(Countdown(3), fn(n: Int) => n * 10))}")
```

```
[3, 2, 1]
[30, 20, 10]
```

A bare `next` method is enough for a `for` loop, but not for these (E226).

| Name | What it does |
|---|---|
| `Range(lo, hi)` | The numbers from `lo` up to, but not including, `hi`, as a value you can pass around |
| `map_iter(source, f)` | Passes each item through `f` |
| `filter_iter(source, p)` | Keeps the items where `p` returns `true` |
| `to_list(source)` | Collects everything into a list |

These take iterators. A list isn't one. It has its own `xs.map(...)` and
`xs.filter(...)`, which build a new list straight away.

## Do only the work you need

`map_iter` and `filter_iter` don't do anything until somebody asks for an item. Then they
fetch one from the source:

```pith
from std.iter import Range, map_iter, filter_iter

fn square(n: Int) -> Int:
    print("squaring {n}")
    return n * n

fn main():
    big := filter_iter(map_iter(Range(1, 100), square), fn(n: Int) => n > 5)
    for n in big:
        print("got {n}")
        if n > 10:
            break
```

```
squaring 1
squaring 2
squaring 3
got 9
squaring 4
got 16
```

The other 95 numbers were never squared, and nothing built a list along the way.

## Write an adapter

An adapter is an iterator that holds another one. This one stops after `n` items:

```pith
from std.iter import Iterator, Range, to_list

struct Take[I]:
    source: I
    left: Int

impl Iterator for Take:
    type Item = I.Item

    fn next() -> I.Item?:
        if self.left <= 0:
            return none
        self.left -= 1
        return self.source.next()

fn take[I: Iterator](source: I, n: Int) -> Take[I]:
    return Take[I](source, n)

fn main():
    print("{to_list(take(Range(0, 1000), 3))}")
```

```
[0, 1, 2]
```

`I.Item` is whatever the source yields. If your adapter changes the items, set
`type Item` to the new type instead.

Use the same bound for a function that walks any iterator, as `to_list` does:
`fn to_list[I: Iterator](it: I) -> List[I.Item]`.

## Which one to use

- **Counting:** `for i in 0..n:`.
- **Changing a list, and you want a list back:** `xs.map(...)` and `xs.filter(...)`.
- **Several steps over something long, or stopping early:** the `std.iter` helpers.
- **A source of your own:** `impl Iterator`.

## Related reading

- [Lists and maps](book/collections.md): the collections you'll loop over most.
- [Generics](generics.md): how `I: Iterator` and `I.Item` work.
- `examples/iterators.pith`: reads a settings file one line at a time.
