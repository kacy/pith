# Values and functions

This chapter covers names, numbers, strings, functions and loops. If you know
Python or Go, you'll recognize nearly all of it, so it moves quickly.

```pith
fn describe(name: String, millis: Int) -> String:
    mut speed := "ok"
    if millis > 500:
        speed = "slow"
    return "{name} answered in {millis} ms ({speed})"

fn main():
    print(describe("blog", 84))
    print(describe("shop", 912))

    mut total := 0
    for millis in [84, 912, 120]:
        total += millis
    print("average: {total / 3} ms")
```

```
blog answered in 84 ms (ok)
shop answered in 912 ms (slow)
average: 372 ms
```

## Names

`:=` creates a name and gives it a value. The compiler works out the type.

A name can't be reassigned unless you say `mut`. Forget it, and you'll meet
your first compiler error:

```pith no-check
fn main():
    total := 0
    total = total + 84
```

```
error[E216]: cannot assign to immutable variable 'total'
  3 |     total = total + 84
                          ^
  fix: declare with 'mut': mut total
```

Every error has a code and most suggest a fix. The [error code
list](../errors.md) has a longer explanation of each one.

## Functions

Parameters and return types are always written out. Inside the body, types are
inferred. That way you can read a signature without reading the function, and
you don't have to annotate every loop counter.

A function with no `->` returns nothing.

## Strings

Anything in braces inside a string is an expression:

```pith
name := "blog"
millis := 84
print("{name}: {millis * 2}")
```

That works for more than strings and numbers. Lists, maps, sets, optionals and
structs all print, and so do lists of them. Give a struct a `show()` method to
choose how it looks:

```pith
struct Host:
    name: String

impl Host:
    fn show() -> String:
        return "@" + self.name

fn main():
    hosts := [Host("blog"), Host("shop")]
    slow := {"blog": [84, 91], "shop": []}
    print("{hosts} {slow}")
```

```
[@blog, @shop] {blog: [84, 91], shop: []}
```

To write a literal brace, double it: `{{`.

`+` joins two strings. `+=` doesn't work on strings yet, so write
`text = text + "more"`.

## Numbers

`Int` is 64 bits and `Float` is a 64-bit float. They don't mix by accident:
`7 / 2` is `3`, and `7.0 / 2.0` is `3.5`.

When an `Int` overflows, the program stops:

```
pith runtime error: integer overflow
stack trace:
  at main (overflow.pith:3)
```

A counter that silently wraps to a negative number is a much worse afternoon.
If you want wrapping, for a hash function say, there are `wrapping_*` methods.
[Numbers](../numbers.md) covers those, along with decimals for money.

## Loops

`for` walks over a list, a map or a range:

```pith
for n in 1..=3:
    print("attempt {n}")
```

`1..=3` includes the 3, and `1..3` stops before it. There's also `while`, with
`break` and `continue`.

So far a slow site is just a string that says "slow". The next chapter gives it
a type.
