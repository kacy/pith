# Structs, enums and match

`lookout` needs to describe two things: a site to watch, and what happened when
it looked.

A site is a few values that travel together. That's a struct:

```pith
struct Site:
    name: String
    url: String
    slow_after: Int = 500
```

`slow_after` is how many milliseconds you'll put up with. It has a default, so
you can leave it out:

```pith
struct Site:
    name: String
    url: String
    slow_after: Int = 500

fn main():
    blog := Site(name: "blog", url: "http://127.0.0.1:8081/", slow_after: 250)
    shop := Site(name: "shop", url: "http://127.0.0.1:8082/")
    print("{blog.slow_after} {shop.slow_after}")
```

```
250 500
```

## One of several things

What happened is harder. A site is up, or it's slow, or it's down. If it's up
you want to know how fast it was, and if it's down you want to know why.

You could use a struct with a `millis` field and a `reason` field, and remember
which one counts when. You'd get it right most of the time.

An enum does the remembering for you:

```pith
enum Status:
    Up(Int)
    Slow(Int)
    Down(String)

fn judge(millis: Int) -> Status:
    if millis > 500:
        return Status.Slow(millis)
    return Status.Up(millis)

fn describe(status: Status) -> String:
    match status:
        Status.Up(millis) => "up, {millis} ms"
        Status.Slow(millis) => "slow, {millis} ms"
        Status.Down(reason) => "down, {reason}"

fn main():
    print(describe(judge(84)))
    print(describe(judge(912)))
    print(describe(Status.Down("connection refused")))
```

```
up, 84 ms
slow, 912 ms
down, connection refused
```

A `Status` is exactly one of those three, and each carries its own data. You
can't read the reason of a site that's up, because it doesn't have one.

## Match has to cover everything

`match` picks the arm that fits and names what's inside. Take out the `Slow` arm
and see what the compiler makes of it:

```
error[E204]: non-exhaustive match: missing variants: Slow
  12 |     match status:
           ^
```

This pays off later. Add a fourth status next month, and the compiler gives you
a list of every place that has to learn about it.

When you really don't care about the rest, `_` matches anything:

```pith
fn is_down(status: Status) -> Bool:
    match status:
        Status.Down(_) => true
        _ => false

enum Status:
    Up(Int)
    Slow(Int)
    Down(String)
```

`match` also takes numbers, ranges like `500..=599`, and conditions.

It can look inside a struct too. Write the pattern the way you'd make the
struct, either with every field in order or with the names of the fields you care
about:

```pith
struct Site:
    name: String
    slow_after: Int

fn patience(site: Site) -> String:
    match site:
        Site(slow_after: 0) => "none"
        Site(name: "shop") => "plenty, it's the shop"
        Site(name, limit) => "{name} gets {limit} ms"

fn main():
    print(patience(Site("shop", 900)))
    print(patience(Site("blog", 500)))
```

```
plenty, it's the shop
blog gets 500 ms
```

## Methods

Functions that belong to a type go in an `impl` block, and reach the value
through `self`:

```pith
struct Site:
    name: String
    slow_after: Int = 500

impl Site:
    fn is_slow(millis: Int) -> Bool:
        return millis > self.slow_after

fn main():
    shop := Site(name: "shop")
    print("{shop.is_slow(912)}")
```

`lookout` sticks to plain functions, mostly to keep the examples short.

## Comparing, hashing, and printing structs

By default, `==` on two structs checks whether they are the same handle in memory. Add
`@derive(Eq, Hash, Debug)` when you want value equality, hashing for map and set keys,
or structured debug output:

```pith
@derive(Eq, Hash, Debug)
struct Site:
    name: String
    slow_after: Int = 500

fn main():
    a := Site(name: "shop")
    b := Site(name: "shop")
    print("{a == b}")
    print(a.debug())
```

```
true
Site(name: "shop", slow_after: 500)
```

[Structural equality, derives, and attributes](../derives.md) covers `@derive`,
`@debug(redact)`, and deeply immutable map keys. [JSON](../json.md) covers `@json(...)`
field attributes and encoding payload-carrying enums.

You can now describe a site that's down. Next: what to do when the program
itself hits trouble.
