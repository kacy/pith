# Lists and maps

Make a file called `sites.txt`:

```
# name  url  slow-after-ms
blog http://127.0.0.1:8081/ 250
shop http://127.0.0.1:8082/
docs http://127.0.0.1:8083/
```

`parse_site` from the last chapter handles one line. This handles the file:

```pith no-check
import std.fs as fs

fn load_sites(path: String) -> List[Site]!:
    mut sites: List[Site] := []
    for line in fs.read(path)!.split("\n"):
        if line.trim() == "" or line.starts_with("#"):
            continue
        sites.push(parse_site(line)!)
    return sites
```

There are two `!` in there. If the file is missing or a line is bad,
`load_sites` stops and hands the error to its caller.

`List[Site]` is a list that only holds sites. An empty `[]` doesn't say what it
will hold, so the annotation on `mut sites` does.

## Work with a list

Lists have the methods you'd expect, and they chain:

```pith
struct Site:
    name: String
    slow_after: Int

fn main():
    sites := [Site("shop", 500), Site("blog", 250), Site("docs", 500)]

    names := sites.map(fn(site: Site) => site.name)
    print(names.sort().join(", "))

    strict := sites.filter(fn(site: Site) => site.slow_after < 500)
    print("{strict.len()} on a short leash")

    for name, i in names:
        print("{i + 1}. {name}")
```

```
blog, docs, shop
1 on a short leash
1. shop
2. blog
3. docs
```

`fn(site: Site) => site.name` is a function without a name. It can use the
variables around it.

If a method already does the job, pass the method. With a set of names called
`muted`, `names.filter(muted.contains)` keeps the names that are in it.

**Important:** `sort` returns a sorted copy and leaves the original alone. Assign
the result, as in `names = names.sort()`. A bare `names.sort()` on its own line
is a compile error.

## Look things up in a map

A map goes from keys to values. `get` returns an optional, because the key might
not be there:

```pith
fn main():
    mut failures: Map[String, Int] := {}
    for name in ["shop", "blog", "shop"]:
        failures[name] = failures.get(name).unwrap_or(0) + 1

    for name in ["blog", "docs", "shop"]:
        print("{name}: {failures.get(name).unwrap_or(0)}")
```

```
blog: 1
docs: 0
shop: 2
```

Keys can be integers, `Bool`, payload-free enums, `String`, `Bytes`, or deeply
immutable structs and enums marked `@derive(Eq, Hash)` ([derives](../derives.md)). A
map doesn't keep its keys in order, so sort them if you're going to show them to anyone.

There are sets too: `{"blog", "shop"}`, with `contains` and `add`. Lists, maps, and sets
compare by contents with `==` and `!=`. When a lookup might miss, use `.get(...)`, since
`xs[i]` and `m[k]` always trap on a miss.

## Two names, one list

This is the one that catches people:

```pith
fn main():
    today := ["blog", "shop"]
    tomorrow := today
    tomorrow.push("docs")
    print("today has {today.len()} sites")
```

```
today has 3 sites
```

`tomorrow := today` doesn't copy the list. It gives the same list a second name,
as Python does. Passing a list to a function works the same way, and so do maps,
sets and structs. For a list, map or set, ask for your own with `.copy()`:
`today.copy()`.

Within one task that's just something to know. In [chapter 9](sharing.md), when
two tasks hold the same list, the compiler gets involved.

The program is getting long for one file.
