# Modules and tests

To start a project, run:

```sh
pith new lookout
cd lookout
```

You get a `pith.toml`, a `Makefile`, a starter `lib.pith` and a few smaller
files. `lookout` is a program and not a library, so delete `lib.pith` and point
`root` at the file we're about to write:

```toml
[package]
name = "lookout"
version = "0.1.0"
root = "main.pith"
```

## One file, one module

Put `sites.txt` next to it, and move the site code into `sites.pith`:

```pith
# the sites lookout watches, and the file that lists them.
import std.fs as fs

pub struct Site:
    pub name: String
    pub url: String
    pub slow_after: Int = 500

# read one line of the sites file: a name, a url and an optional limit in
# milliseconds.
pub fn parse_site(line: String) -> Site!:
    fields := line.trim().split(" ")
    if fields.len() < 2:
        fail "expected a name and a url, got \"{line}\""
    if not fields[1].starts_with("http"):
        fail "{fields[0]}: {fields[1]} is not an http url"
    if fields.len() == 2:
        return Site(name: fields[0], url: fields[1])
    limit := parse_int(fields[2]) catch:
        fail "{fields[0]}: {fields[2]} is not a number of milliseconds"
    return Site(name: fields[0], url: fields[1], slow_after: limit)

# read a whole sites file, skipping blank lines and comments.
pub fn load_sites(path: String) -> List[Site]!:
    mut sites: List[Site] := []
    for line in fs.read(path)!.split("\n"):
        if line.trim() == "" or line.starts_with("#"):
            continue
        sites.push(parse_site(line)!)
    return sites
```

The only new word is `pub`. Everything in a module is private unless you mark
it, and that includes struct fields. The linter also wants a comment above every
public function. It's right, annoyingly.

Now `main.pith` can be short:

```pith no-check
from sites import load_sites

fn main() -> Int!:
    for site in load_sites("sites.txt")!:
        print("{site.name}: {site.url}")
    return 0
```

In a directory with a `pith.toml`, `pith run` doesn't need a file name:

```sh
pith run
```

```
blog: http://127.0.0.1:8081/
shop: http://127.0.0.1:8082/
docs: http://127.0.0.1:8083/
```

`from sites import load_sites` brings in one name. `import sites` brings in the
module, and you'd write `sites.load_sites(...)`. The standard library works the
same way: `import std.fs as fs`.

## Values outside functions

A file can also hold values that every function below them can use:

```pith
import std.fs as fs

DEFAULT_FILE := "sites.txt"
HAS_SITES := fs.exists(DEFAULT_FILE)

fn main():
    print("{DEFAULT_FILE}: {HAS_SITES}")
```

Pith works them out before `main` starts, from the top of the file to the bottom. The
modules a file imports go first, so their values are ready for this file's. If a value
calls a function that needs another value from further down, the program doesn't
compile, and [E329](../errors.md#e329-a-global-that-is-used-before-it-has-a-value) says
which one to move up.

## Tests live next to the code

Add these to the bottom of `sites.pith`:

```pith no-check
test "a line needs a name and a url":
    site := parse_site("blog http://127.0.0.1:8081/ 250")!
    assert_eq(site.name, "blog")
    assert_eq(site.slow_after, 250)

test "the limit defaults to 500 ms":
    site := parse_site("shop http://127.0.0.1:8082/")!
    assert_eq(site.slow_after, 500)

test "a bad limit names the site":
    parsed := parse_site("shop http://127.0.0.1:8082/ soon")
    assert(parsed.is_err)
    assert_eq(parsed.err, "shop: soon is not a number of milliseconds")
```

```sh
pith test sites.pith
```

```
  a line needs a name and a url ... ok
  the limit defaults to 500 ms ... ok
  a bad limit names the site ... ok

3 passed, 0 failed
```

There's no framework to pick and no test directory to mirror. The tests aren't
compiled into your program.

Each test runs in its own process. If one crashes, the rest still run, and no
test can leave a mess for the next.

## Other people's code

Pith has no package registry. A dependency is a Git repository, an HTTPS archive
or a directory on your disk:

```sh
pith package add https://github.com/org/utils.git --version "^1.2.0"
```

The exact version and its hash go into `pith.lock`, which you should commit.
[Packages](../packages.md) has the details. `lookout` doesn't need any.

`lookout` knows what to watch. Time to go and look.
