# Where memory goes

You've written a whole server without freeing anything. This chapter explains
who did it for you, and the one case where nobody does.

## Counting

Every list, string and struct keeps a count of how many places are using it. When
the count reaches zero, the memory is freed right there.

The compiler adds the counting while it builds your program. There's no garbage
collector, so there are no collection pauses, and there are no lifetimes to write
down.

The price is the counting itself, which is a little work each time a value is
stored or dropped. The compiler removes the counts it can prove it doesn't need.

It also means cleanup happens at a predictable moment. A name lets go of its value
when the function returns, and a file closes when the last thing using it lets go.
Still, call `close()` or use `defer` when the timing matters.

## The case it can't handle

Counting has one well-known hole. If two values point at each other, neither count
ever reaches zero.

Say you're modelling a site's pages. A page has children, and each child knows its
parent:

```pith
struct Page:
    name: String
    parent: Page? = none
    children: List[Page] = []
```

That's a loop, and it leaks. `pith lint` notices:

```
warning[E306]: struct 'Page' holds a strong reference to itself through field 'parent'; a cycle of strong references is never reclaimed
  3 |     parent: Page? = none
                          ^
  fix: mark the back edge with `weak` (`weak parent: ...`), see docs/ownership.md
```

To fix it, decide which direction owns the other. A parent owns its children, so
the link back up is `weak`, which means it doesn't count:

```pith
struct Page:
    name: String
    weak parent: Page? = none
    mut children: List[Page] = []

fn build() -> Page:
    home := Page(name: "home")
    about := Page(name: "about", parent: home)
    home.children.push(about)
    return home

fn main():
    home := build()
    about := home.children[0]
    if let parent = about.parent:
        print("{about.name} lives under {parent.name}")
```

```
about lives under home
```

A weak field is always optional. If the parent has gone, you get `none`.

Trees with parent links, caches that point at their owner, and objects that keep a
callback to themselves are the usual suspects. Most programs, `lookout` included,
never make a loop at all.

## What you're promised

If your program compiles, it won't read freed memory, free something twice or
write past the end of a buffer, and that holds when several tasks run at once.
That's the design, and CI checks it on every change.

There's one way out of it. To call a C library, you write `unsafe`, and then keeping
the promise is up to you and the C code. `grep unsafe` finds every such place in a
program, and most programs have none. [Call a C library](../c.md) shows how.

It's also a young compiler, so a bug that breaks the promise is possible. If you
find one, [please report it](https://github.com/kacy/pith/issues).

What isn't promised: a loop without a `weak` in it leaks, and mistakes like a bad
index can stop the program.

[Memory and ownership](../ownership.md) covers `weak` locals, callbacks, custom
cleanup with `Drop` and `frozen` fields. If you're curious how the compiler
decides where the counting goes, [How the compiler places
counts](../internals/ownership.md) has the rules.
