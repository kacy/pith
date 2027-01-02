# When things go wrong

`lookout` reads its sites from a file, and people edit files by hand. Sooner or
later one of the lines will be wrong.

Pith has no exceptions. A function that can fail says so with a `!` after its
return type:

```pith
struct Site:
    name: String
    url: String
    slow_after: Int = 500

fn parse_site(line: String) -> Site!:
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

fn main() -> Int!:
    blog := parse_site("blog http://127.0.0.1:8081/ 250")!
    print("{blog.name} is slow after {blog.slow_after} ms")

    for line in ["shop", "shop ftp://old.example", "shop http://127.0.0.1:8082/ soon"]:
        site := parse_site(line) catch problem:
            print("skipping: {problem}")
            continue
        print("watching {site.name}")
    return 0
```

```
blog is slow after 250 ms
skipping: expected a name and a url, got "shop"
skipping: shop: ftp://old.example is not an http url
skipping: shop: soon is not a number of milliseconds
```

`Site!` means "a `Site`, or an error". `fail` returns the error.

You can't use the result as if it were a `Site`. You have to say what happens if
it isn't one, and there are three common answers.

**Pass it up.** A `!` after a call returns the error to your caller. Your own
function has to be able to fail too:

```pith no-check
site := parse_site(line)!
```

**Use something else.** `catch` followed by a value is a fallback:

```pith
limit := parse_int("soon") catch 500
```

**Deal with it here.** `catch` followed by a block runs only on failure, and the
block has to leave: `return`, `fail`, `continue` or `break`. Name the error if
you want to look at it, as `problem` does above.

If an error gets all the way out of `main`, Pith prints it and exits with
status 1.

## Nothing there isn't a failure

Sometimes there's simply no answer. That's `?`, and the empty value is `none`:

```pith
fn first_failure(codes: List[Int]) -> Int?:
    for code in codes:
        if code >= 500:
            return code
    return none

fn main():
    if let code = first_failure([200, 503, 200]):
        print("worst: {code}")
    print("{first_failure([200]).unwrap_or(0)}")
```

```
worst: 503
0
```

`if let` runs its block only when there's a value, and `unwrap_or` supplies one
when there isn't.

Use `T?` when an empty answer is normal, like a search with no hits. Use `T!`
when somebody will want to know what went wrong.

## Mistakes stop the program

There's a third kind of trouble: bugs.

```pith
fn main():
    sites := ["blog", "shop"]
    print(sites[2])
```

```
pith runtime error: list index out of bounds: 2 for list of length 2 (use .get(i) for Optional access)
stack trace:
  at main (sites.pith:3)
```

There's no third site, so the program stops and tells you where. If you aren't
sure an index is there, `sites.get(2)` gives you a `String?` instead. The same
rule applies inside `T!` functions: indexing (`xs[i]`, `m[k]`) always traps on a
miss, while `.get(...)` returns `T?` across `List`, `Map`, `String`, `Bytes`,
and `Array`.

## Clean up on the way out

`defer` runs a line when the block ends, however it ends:

```pith
fn work(ok: Bool) -> Int!:
    print("open")
    defer print("close")
    if not ok:
        fail "it broke"
    print("work")
    return 0
```

`work(true)` prints `open`, `work`, `close`. `work(false)` prints `open`,
`close`. Put the `defer` right after the thing that needs cleaning up and you
can stop thinking about it. [defer](../defer.md) also describes `errdefer`,
which runs only on failure.

One site parsed. Next, a whole file of them.
