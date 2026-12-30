# Testing

A `test` block is a named piece of code that `pith test` runs. You write it in the
same file as the code it checks, and there's no framework to install.

```pith
# read a size such as "512" or "4k" as a number of bytes.
pub fn parse_size(text: String) -> Int!:
    if text.ends_with("k"):
        return parse_int(text.substring(0, text.len() - 1))! * 1024
    return parse_int(text)!

test "a plain number is bytes":
    assert_eq(parse_size("512")!, 512)

test "k means 1024":
    assert_eq(parse_size("4k")!, 4000)
```

```sh
pith test sizes.pith
```

```
  a plain number is bytes ... ok
assertion failed: 4096 != 4000
  k means 1024 ... FAILED

1 passed, 1 failed
```

The second test has the wrong number in it. The exit status is non-zero when a test
fails, so `pith test` works as a CI step.

## Run your tests

`pith test sizes.pith` runs the tests in that one file. Tests in the files it imports
don't run, so give each file its own command.

In a directory with a `pith.toml`, `pith test` runs the tests in the package's `root`
file.

Tests aren't compiled into your program, and a test can call private functions in its
file.

If a file has no tests, `pith test` says so and exits with status 0.

### Each test gets its own process

A failed assertion or a crash ends one test, and the rest still run. A test can't leave a
changed global, an open file or a running task behind for the next one.

The initializers of your globals run once, and every test starts with the values they made.
If an initializer starts a task or runs a program, the test program starts again for each
test. The initializers then run again too, and so does anything they print. One that listens
on a fixed port finds it in use the second time, so pass port 0 and let the system choose.

There's no time limit, so a test that hangs will hang the run.

## Check a value

| Call | Fails when |
| --- | --- |
| `assert(cond)` | `cond` is false |
| `assert_eq(a, b)` | the two differ |
| `assert_ne(a, b)` | the two are equal |

All three are built in. They stop the test where they fail, and the last two print both
sides.

`assert_eq` compares contents for numbers, strings, bytes, lists, maps, sets, tuples,
optionals and enums. Both sides need the same type.

**Important:** structs compare by identity. `assert_eq(Point(1, 2), Point(1, 2))` fails,
and so does a list of them. Compare the fields.

## Check that something fails

Keep the result instead of unwrapping it, then look at the error:

```pith
fn parse_port(text: String) -> Int!:
    port := parse_int(text)!
    if port > 65535:
        fail "port {port} is out of range"
    return port

test "a port has to fit":
    port := parse_port("70000")
    assert(port.is_err)
    assert_eq(port.err, "port 70000 is out of range")
```

Check the message as well as `is_err`. Otherwise the test also passes when the call fails
for some other reason.

If a call you marked with `!` fails, the test fails too and prints the error:

```
error: port 70000 is out of range
  a port has to fit ... FAILED
```

## Share a check

Assertions work in any function, so put a check that takes a few lines in a helper:

```pith no-check
fn assert_size(text: String, want: Int):
    size := parse_size(text)
    assert(size.is_ok)
    assert_eq(size.ok, want)

test "sizes people type":
    assert_size("512", 512)
    assert_size("64k", 65536)
```

## Run one check over many cases

With a loop, the first bad input ends the test. `each` runs every row and reports each
one by name:

```pith no-check
from std.testing import case, each

test "anything that isn't a size is refused":
    each([
        case("letters", "abc"),
        case("a unit alone", "k"),
        case("a negative size", "-5"),
        case("two units", "4kk"),
    ], fn(text: String) => parse_size(text).is_err)
```

```
  ok   [1] letters
  ok   [2] a unit alone
  FAIL [3] a negative size -- the case did not hold
  ok   [4] two units
  anything that isn't a size is refused ... FAILED
```

A row passes when the function returns `true` and no check inside it failed.

When a row needs an input and an expected value, make it a pair:

```pith
from std.testing import case, each

test "length counts bytes":
    each([
        case("empty", ("", 0)),
        case("one letter", ("a", 1)),
        case("an accent", ("é", 2)),
    ], fn(row: (String, Int)) => row.0.len() == row.1)
```

### See both sides of a failed row

Use `check` from `std.testing` inside the function, and return `true`:

```pith
from std.testing import case, check, each

test "doubling":
    doubled := fn(n: Int):
        check(n + n, n * 3, "doubled")
        return true

    each([case("zero", 0), case("two", 2)], doubled)
```

```
  ok   doubled
  ok   [1] zero
  FAIL doubled -- got 4, want 6
  FAIL [2] two -- a check above failed
  doubling ... FAILED
```

**Important:** don't use the built-in assertions in there. They end the whole test, so
the later rows never run and the failed row isn't named.

## Skip a test

`skip_test` stops a test and counts it as skipped. A skipped test doesn't fail the run:

```pith
test "imports from a live server" [slow, network]:
    if env("SIZE_SERVER") == "":
        skip_test("SIZE_SERVER is not set")
    # the rest needs the server
```

```
  imports from a live server ... skipped (SIZE_SERVER is not set)

0 passed, 0 failed, 1 skipped
```

## Run some of the tests

### By name

`--filter` keeps the tests whose name contains your text:

```sh
pith test sizes.pith --filter "k means"
```

For one row of a table, use the test's name, ` / `, and the row's label:

```sh
pith test sizes.pith --filter "anything that isn't a size is refused / two units"
```

```
  ok   [4] two units
  anything that isn't a size is refused ... ok

1 passed, 0 failed, 1 filtered out
```

**Note:** check the result after a filter. If nothing matches, the run still succeeds, and
a table with no matching row counts as a pass.

### By tag

Tags go in brackets after the name, as in `[slow, network]` above. They're plain names
with no quotes.

```sh
pith test sizes.pith --tag slow
pith test sizes.pith --exclude-tag slow --exclude-tag network
```

You can repeat either flag. A test runs if it has any of the `--tag` names and none of
the `--exclude-tag` ones. If you add `--filter`, the name has to match as well.

A tag on a test covers its whole table.

A tag that no test has is an error, so a typo can't pass in CI:

```
0 passed, 0 failed, 2 filtered out
no test carries the tag "netwrok"
```

### Options

| Flag | Environment variable | What it does |
| --- | --- | --- |
| `--filter <text>` | `PITH_TEST_FILTER` | Run tests whose name contains the text |
| `--tag <name>` | `PITH_TEST_TAGS` | Run tests with this tag |
| `--exclude-tag <name>` | `PITH_TEST_EXCLUDE_TAGS` | Leave out tests with this tag |
| `--json` | `PITH_TEST_JSON` | Print one JSON object per line |

Use the variables in a wrapper script. Separate several tags with commas.

## Get the results as JSON

`--json` prints a line for each test, and a summary at the end:

```
{"type":"test","name":"k means 1024","file":"sizes.pith","tags":[],"outcome":"failed","duration_ms":0,"message":"assertion failed: 4096 != 4000","position":{"file":"sizes.pith","line":11,"col":5}}
{"type":"summary","passed":1,"failed":1,"skipped":0,"filtered_out":0,"unmatched_tags":[]}
```

| `type` | Fields |
| --- | --- |
| `test` | `name`, `file`, `tags`, `outcome`, `duration_ms`, `message`, `position` |
| `case` | `name`, `test`, `file`, `tags`, `outcome`, `message` |
| `summary` | `passed`, `failed`, `skipped`, `filtered_out`, `unmatched_tags` |

`outcome` is `passed`, `failed`, `skipped` or `filtered`. A `case` is one row of a table
or one `std.testing` check, and `test` says which test it was in.

`message` has the failure, or the reason for a skip. `position` is where a built-in
assertion failed in the file you're testing. It's `null` for an assertion in an imported
file and for `std.testing` checks.

This lists the failures with their positions:

```sh
pith test sizes.pith --json | jq -r 'select(.outcome == "failed" and .position)
    | "\(.position.file):\(.position.line): \(.name): \(.message)"'
```

```
sizes.pith:11: k means 1024: assertion failed: 4096 != 4000
```

**Note:** whatever your tests print goes to stdout too. Skip the lines that aren't JSON.

## Helpers in `std.testing`

These record a failure and carry on, where the built-ins stop. One failed check still
fails the test.

| Function | Checks that |
| --- | --- |
| `check(got, want, name)` | two values are equal |
| `check_str(got, want, name)` | two strings are equal |
| `check_ne(a, b, name)` | two integers differ |
| `check_true(cond, name)`, `check_not(cond, name)` | a condition is true, or false |
| `assert_eq(got, want)`, `assert_ne(left, right)` | the same as `check`, without a name of your own |
| `assert_true(cond)`, `assert_false(cond)` | a condition is true, or false |
| `assert_contains(text, part)` | a string contains another |
| `assert_err_contains(message, part)` | an error message mentions some text |
| `assert_eq_text(got, want)` | two strings are equal, and shows where they first differ |
| `assert_file_exists(path)`, `assert_dir_exists(path)` | a file or directory exists |

`text_difference(got, want)` returns that description of the first difference as a
string.

If you import `assert_eq` or `assert_ne` from here, it replaces the built-in one in that
file.

### Use a temporary directory

`with_temp_dir` makes a directory, passes you its path, and removes it afterwards. Return
`true` if all went well:

```pith
import std.fs as fs
from std.testing import with_temp_dir

test "a new directory is empty":
    with_temp_dir("sizes-", fn(dir: String) => fs.is_dir(dir))
```

### Write checks as a program

You can also call these from a `main`, and finish with `done()` to print the totals:

```pith
from std.testing import assert_eq, check, done

fn main():
    assert_eq(1 + 1, 2)
    check("4k".len(), 3, "length")
    done()
```

```
  ok   assert_eq
  FAIL length -- got 2, want 3

1 passed, 1 failed
```

`silence_output()` hides the line for each check, which helps when there are thousands.

**Important:** this program exits with status 0 even when a check fails. For CI, put the
checks in a `test` block.

## What's missing

There's no benchmark runner. Time things yourself with `std.time`, or from outside.

## Related reading

- [Modules and tests](book/modules-and-tests.md): your first tests, from the book.
- [When things go wrong](book/failure.md): `!`, `fail` and results, which most tests
  touch.
- [How Pith itself is tested](internals/testing.md): the compiler's own suites and
  sanitizers, for people working on it.
