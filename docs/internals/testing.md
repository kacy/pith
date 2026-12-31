# How Pith itself is tested

This page is for people working on Pith itself. To use the feature, read
[Testing](../testing.md).

Pith tests live next to the code they cover. A `test` block is a named body that
the compiler collects and runs when you ask it to:

```pith
test "scan maps rows into typed values":
    rows := [row([integer(1)], ["id"]), row([integer(2)], ["id"])]
    ids := scan(rows, fn(r: Row) => r.as_int(0))
    assert_eq(ids, [1, 2])
```

Run the tests in a file with `pith test` (or omit the file inside a directory
with a `pith.toml` to run tests in the package's `root`):

```
$ pith test std/sql.pith --filter scan
  scan maps rows into typed values ... ok
  scan_one maps the first row or none ... ok

2 passed, 0 failed, 8 filtered out
```

## How the runner works

`pith test` compiles the file's `test` blocks into a small binary and runs it.
Each test runs in its own process. Because of that isolation, a failing
assertion, or even a hard crash like an out-of-bounds index, ends only that one
test. The rest still run, and every result is reported. The process exits
non-zero if any test failed, so `pith test` fits straight into a `make` target or
CI step.

The runner is Pith code, in `std/runtime/testing.pith`, and
`compiler/ir_test_emit.pith` writes the `main` that calls it. A test that fails
or is skipped reports that itself and ends its process with status 43 or 42. For
any other end, such as a crash, the parent prints the status or the signal.

There is no shared state between tests. One test cannot leave a global, an open
handle, or a spawned thread behind for the next one, because the next test starts
from a fresh copy of the process.

That copy is a fork, which has only the thread that called `fork`. An initializer
can have started others: the workers that run tasks, a pool for blocking calls, or
the threads of a C library. In a fork, a task would wait for ever for a worker that
is not there, and a lock that another thread held stays locked. So `start_test`
counts the threads of the process. With more than one, or when the system gives no
count, it runs the program again with the test's number in `PITH_TEST_NUMBER`. The
new process runs the initializers, passes over the tests before that one, and
reports only its own. It takes the number out of its environment first, because a
test can run a test program itself. The time of such a test includes the
initializers. The first process still applies the filter and the tags, and prints
the totals. Under `PITH_GREEN=0`, the thread of a task ends with the task, so
the tests can be forks again.

`pith` passes `SIGTERM` and `SIGHUP` on to the program that it runs, and the first
process of a test program passes them on to the process of the test, so none of the
three stays behind. Nothing can pass on a `SIGKILL`.

## Assertions

The built-in assertions are `assert`, `assert_eq` and `assert_ne`:

- `assert(cond)` fails when `cond` is false.
- `assert_eq(a, b)` fails when the two values differ, and `assert_ne(a, b)` when
  they do not. Both compare what the values contain, and the message shows both
  sides as text:

  ```
  assertion failed: [1, 2] != [1, 3]
  assertion failed: "hello" != "world"
  assertion failed: {a: 1} != {a: 2}
  ```

The text is the one that string interpolation gives, except that strings have
quotes and bytes are hexadecimal. A type without a text, such as an enum, is
named instead: `assertion failed: the values of type Color are not equal`.

Structs compare by identity, also inside a list or an enum: `assert_eq` checks
whether they are the same value, not whether their fields match. Compare the
fields when you need that.

A failed assertion ends the process on the spot. Under `pith test` that process
is the forked child running one test, so the runner records one failure and
carries on with the rest.

### Assertions in helpers

The assertions are ordinary calls and not a `test` block dialect, so they work
in any function. A check that takes a few lines to set up belongs in a helper,
and the test body calls it once per input:

```pith
fn assert_parses(input: String, want: Int):
    parsed := parse(input)
    assert(parsed.is_ok)
    assert_eq(parsed.ok, want)

test "the parser handles every documented form":
    assert_parses("1", 1)
    assert_parses("0x10", 16)
```

If a module defines or imports its own function called `assert_eq`, that one
wins; the built-in only fills a name nothing else has claimed. That is the
switch behind the table-driven form below: `std.testing`'s assertions record a
failure and carry on where the built-ins end the process.

## Table-driven cases

A list of inputs checked by one body is a common shape. Written as a loop, it
loses what the runner is for: the first row that fails ends the whole block, the
failure names the assertion instead of the row that provoked it, and there is
no way to ask for one row back.

`each` runs a body once per labeled row and reports every row as a result of its
own:

```pith
from std.testing import case, each

test "an origin is matched whole, not by prefix or suffix":
    guard := middleware(origins(["https://app.example.com"]))

    each([
        case("a suffix past the boundary", "https://app.example.com.evil.test"),
        case("the origin buried in a path", "https://evil.test/https://app.example.com"),
        case("plain http", "http://app.example.com"),
        case("another port", "https://app.example.com:8443"),
        case("a subdomain", "https://sub.app.example.com"),
], fn(spoofed: String) => guard(ok_handler, cross_origin("GET", spoofed)).header_value(ALLOW_ORIGIN) == "")
```

A row passes when the body answers true and nothing inside it recorded a failed
check. One that does not is named where it sits, and the rows after it still
run:

```
  ok   [1] a suffix past the boundary
  ok   [2] the origin buried in a path
  FAIL [3] plain http -- the case did not hold
  ok   [4] another port
  ok   [5] a subdomain
  an origin is matched whole, not by prefix or suffix ... FAILED
```

This matters for a list of lookalikes, because one that gets through is rarely
the only one.

A row carries whatever the body needs, so the input-and-expected table is a
table of pairs:

```pith
each([
    case("empty", ("", 0)),
    case("one character", ("a", 1)),
    case("several", ("abcd", 4)),
], fn(c: (String, Int)) => c.0.len() == c.1)
```

### Reporting both sides

A body that answers yes or no reports its label and nothing else. When the two
values are worth seeing, check them with `std.testing`'s assertions inside the
body and return `true`: the check prints both sides and `each` names the row it
belonged to underneath. A multi-line body can be written inline inside the call
or bound to a name first for readability:

```pith
from std.testing import case, each, check

test "doubling":
    doubled := fn(n: Int):
        check(n + n, n * 2, "doubled")
        return true

    each([case("one", 1), case("two", 2)], doubled)
```

Inside a case body, use `std.testing`'s assertions instead of the built-ins. The
built-ins end the process where they fail, which under `each` takes every row
after the failing one with it, and the row that failed is never named:

```
  ok   [1] first
assertion failed
  a builtin assertion reaches a case body through a helper ... FAILED
```

`std.testing`'s record the failure instead, so the table finishes and `each`
says which row it was.

`pith fmt` closes a multi-line list at column zero, which is why the `]` above
sits where it does. The tables in `std/crypto/password.pith` and
`std/hash.pith` already have the same shape.

### Selecting one row

A row's identity is the test's name, ` / `, and the row's label, and `--filter`
matches on that:

```
$ pith test std/web/cors.pith --filter "an origin is matched whole, not by prefix or suffix / another port"
  ok   [4] another port
  an origin is matched whole, not by prefix or suffix ... ok

1 passed, 0 failed, 10 filtered out
```

The number in brackets is the row's position in the table, not in the run, so a
filtered run names the same row the full run did. A filter that matches the
test's name alone runs the whole table, the way it always has.

A filter that names a row which is not there runs the test with no rows
selected, and a test that checked nothing reports as passing:

```
$ pith test rows.pith --filter "rows / gamma"
  rows ... ok

1 passed, 0 failed, 1 filtered out
```

The sign is the missing result line above it: a table that ran prints one line
per row. The test cannot skip itself instead, because a test is free to hold
more than one table and the first of them cannot know whether a later one
matches.

## Skipping a test

`skip_test(reason)` marks the current test skipped and stops it right there.
Nothing after the call runs, the runner counts it as skipped instead of passed
or failed, and a skipped test never fails the run. It is the way to fold a test
that needs something it might not have (a database, a network peer) into the
same file as everything else:

```pith
test "reads rows from the live database":
    if not database_reachable():
        skip_test("no database reachable")
    ...
```

```
  reads rows from the live database ... skipped (no database reachable)

0 passed, 0 failed, 1 skipped
```

## Running a subset

Pass `--filter` to run only the tests whose name contains a substring:

```
$ pith test std/mysql.pith --filter scramble
  mysql_native_password scramble matches a known vector ... ok
  caching_sha2_password scramble matches a known vector ... ok

2 passed, 0 failed, 7 filtered out
```

The filter also reads from the `PITH_TEST_FILTER` environment variable, which is
handy when you drive the tests through a wrapper script. One row of a
table-driven test is reachable the same way; see [selecting one
row](#selecting-one-row).

## Tagging tests

A test can carry labels, and a run can select or exclude them. The labels are
identifiers in brackets between the name and the colon:

```pith
test "reads rows from the live database" [slow, database]:
    ...
```

That is the bracketed list the language spells everywhere else, so a tagged
test brings in no new punctuation and nothing to quote. A tag is a name instead
of a string because it is used as one: a run asks for it and it is either there
or it is not. Matching text is what `--filter` is for.

`--tag` runs only the tests carrying that label, `--exclude-tag` runs
everything but them, and either can be passed more than once:

```
$ pith test std/sql.pith --tag slow
$ pith test std/sql.pith --exclude-tag slow --exclude-tag database
```

With no `--tag` every test qualifies. With a selection a test needs one of the
selected labels, so two `--tag`s are a union. An excluded label removes a test
either way, so exclusion wins over selection when a test carries both.

Tags and `--filter` compose as one conjunction: the tags say which tests the
run is about, and the filter picks a name out of those. `--tag slow --filter
scramble` runs the slow tests whose name contains scramble and nothing else.
Neither widens the other, and a test the tags excluded is not reachable by
naming it in a filter.

A tag on a test that holds a table covers the whole table. Selecting the tag
runs every row, and one row is still reachable on its own through `--filter`,
exactly as it was before the test was tagged.

A run that names a tag no test in the file carries says so and fails:

```
$ pith test std/sql.pith --tag databse

0 passed, 0 failed, 10 filtered out
no test carries the tag "databse"
```

A mistyped tag would otherwise be a green run of nothing, which is the one
failure a CI step cannot catch by itself. `--exclude-tag` is held to the same
rule: excluding a label nothing carries means the invocation is not doing what
it says.

## Machine-readable output

`--json` reports the run as one JSON object per line instead of prose. Three of
the lines that run prints:

```
$ pith test tests/testrunner/fixture.pith --json
{"type":"test","name":"arithmetic holds","file":"tests/testrunner/fixture.pith","tags":["fast"],"outcome":"passed","duration_ms":0,"message":null,"position":null}
{"type":"case","name":"[3] gamma","test":"rows report one by one","file":"tests/testrunner/fixture.pith","tags":["table"],"outcome":"failed","message":"the case did not hold"}
{"type":"summary","passed":2,"failed":2,"skipped":1,"filtered_out":0,"unmatched_tags":[]}
```

A `test` record carries the test's name, the file it came from, its tags, its
outcome (`passed`, `failed`, `skipped` or `filtered`), and how long it took in
milliseconds. A failed one also carries the assertion's message and the
position it failed at; a skipped one carries the reason. A `case` record is one
row of a table or one `std.testing` check, and names the test it belongs to as
well as itself, because a row labeled `[3] gamma` says nothing on its own. The
run ends with one `summary` record holding the tally and any tag the run named
that nothing carries.

The output is JSON Lines instead of one JSON document because a run is a
stream written by more than one process: the child prints its own rows, and that
it failed or was skipped. The parent prints that a test passed, or how a child
ended that said nothing. So a test that crashes still leaves every record written
before it. A document has to be
closed by whoever opened it, which a process that died cannot do, and buffering
the whole run to close it would throw away the streaming the fork-per-test
design is built on. Every reader already handles a line at a time: `jq` reads
it without a flag, and so does anything that loops over lines:

```
$ pith test std/sql.pith --json | jq -r 'select(.outcome == "failed" and .position)
    | "\(.position.file):\(.position.line): \(.name): \(.message)"'
```

The position is where a built-in assertion in the file under test failed. Only
the module being tested is compiled with those positions in it, so an assertion
that fails inside an imported helper reports its message and a null position. A
`std.testing` check reports its own message, which already names both sides, and
no position.

A test's own output is not a record. What a test prints still goes to stdout
where it printed it, and a failing built-in assertion still prints its message
to stderr, so a reader takes the lines that parse as JSON and leaves the rest.

`--json`, `--tag` and `--exclude-tag` also read from the environment
(`PITH_TEST_JSON`, `PITH_TEST_TAGS`, `PITH_TEST_EXCLUDE_TAGS`) the way
`--filter` reads `PITH_TEST_FILTER`. A wrapper script that drives the tests
sets those and needs to know nothing about the flags.

Both the native binary and the self-hosted compiler forward test flags in any
position (before or after the file, or with no file inside a package directory),
so `compiler/pith_main test <file> --tag fast --json` and
`compiler/pith_main test --tag fast --json <file>` select the same tests as
the native binary does. The self-hosted compiler spawns the backend without a
shell, refusing empty arguments, all ASCII control and whitespace bytes
(`<= 32` and `127`), and Unicode `White_Space` characters by name; the
environment variables above are the way to pass values containing whitespace
through that entry point. `pith_main` also no longer searches
`./target/release/pith` relative to the current working directory, and it
enforces `PITH_FROZEN=1` and `PITH_OFFLINE=1` on `test`.

## std.testing

`std.testing` is a helper library for a different shape of test: a standalone
`fn main()` that checks a great many things and reports them all. Its checks
(`assert_eq`, `assert_ne`, `check_true`, and friends) count passes and failures
and print them as they go, then `done()` prints a summary. A failure does not
stop the run, so one broken case does not hide the next twenty:

```pith
from std.testing import assert_eq, done

fn main():
    assert_eq(1 + 1, 2)
    done()
```

These also work inside a `test` block: a check that fails there fails the block,
because recording a failure sets the same process verdict a built-in assertion
does. Prefer the built-ins anyway: they read better and they print both sides
of the comparison.

What `std.testing` adds beyond the built-ins is the utilities they do not cover:
`assert_contains(text, part)`, `assert_file_exists(path)`,
`assert_dir_exists(path)`, `with_temp_dir(prefix, run)` for a scoped filesystem
sandbox, and `case`/`each` for the table-driven form above.

## The other test suites

Colocated `test` blocks are the everyday path, but the project relies on a few
other kinds of test, all wired through the `Makefile`:

- **Golden output.** A program under `tests/cases/` whose stdout is compared
  against `tests/expected/<name>.txt`. Good for end-to-end behavior. Run with
  `make run-regressions`. A failing case prints its exit status, a diff of the
  expected and actual stdout, and its stderr, each cut to 60 lines. A case that
  listens on a socket uses a fixed port from 17000 to 32767 that no other test,
  example or std file uses, since two programs can run at the same time.
  The range is outside Linux's ephemeral range (32768-60999). The kernel assigns
  ephemeral ports to outgoing connections, and a client socket that closes first
  holds its port in TIME_WAIT for a minute; a listen on that number fails with
  EADDRINUSE until it expires, even with SO_REUSEADDR set. `make check-test-ports`
  enforces both rules.
- **Rejected programs.** Files under `tests/invalid/` (run with
  `make check-invalid`) and `tests/invalid_parse/` (run with
  `make check-parse-invalid`) that must fail to compile, guarding error
  messages and negative cases.
- **Live servers.** Integration tests under `tests/live/` that need a real
  server and are run on demand. The seven database files (`db_postgres_live`,
  `db_mysql_live`, `db_redis_live`, `db_postgres_pool_live`,
  `db_mysql_pool_live`, `db_postgres_tx_live`, `db_mysql_tx_live`) are `test`
  blocks that `skip_test` when their server is not reachable, so
  `make db-live-tests` stays green with or without a running server and verifies
  the drivers where one exists.
- **Invalid access.** `make memcheck` runs a curated set under Valgrind, so an
  ARC regression that double-frees or reads freed memory is caught before it
  lands.
- **Sanitizers.** `make sanitize-asan` links the whole regression corpus,
  the deterministic examples (HTTP, gRPC, WebSocket, worker pools) and every
  std test file against a runtime built with AddressSanitizer and runs
  them on both backends with the struct freelist off; `make sanitize-tsan`
  does the same with ThreadSanitizer. Valgrind misses a freed struct the
  freelist hands straight back out, which is how a double free in a weak field
  read went unseen; the sanitizers do not miss it. The nightly `sanitizers`
  workflow runs both gates. The gate builds with `PITH_SANITIZE`, so the
  field and global accesses generated code makes are checked too. Details are
  in `tooling/sanitize.sh`.
- **The nightly hunt.** The same workflow spends about two hours generating
  programs with pithgen from a fresh seed range each night and running them
  against the ASan runtime (`tooling/pithgen_hunt.sh`). Each distinct
  signature it finds is filed as an issue labeled `pithgen`, with the seed
  that reproduces it, the report and the program; a signature that already
  has an open issue gets a comment instead. The findings are also kept as a
  workflow artifact for 30 days.
- **Sharing rules.** `tools/fuzz-sharing` writes random programs in which two
  tasks reach the same value. It builds the ones that the compiler accepts with
  ThreadSanitizer, and a race in one of them is a hole in the rules. It also
  writes each program in two other forms, which have to get the same answer. The
  nightly `sanitizers` workflow runs a fixed set of seeds
  (`make fuzz-sharing-check`), `make fuzz-check` compares the forms on every push,
  and `make fuzz-sharing` searches for `FUZZ_MINUTES`.
- **Runtime fuzzing.** `fuzz/runtime` holds libFuzzer targets for the
  runtime's encoding, string and bytes functions, built with
  AddressSanitizer. `fuzz/runtime/run.sh 60` runs each one for 60 seconds and
  needs clang and the `rust-src` component. CI only checks that the targets
  compile (`make fuzz-runtime-check`).
- **Leak growth.** `make leak-check` runs the cases under `tests/leaks/` at two
  round counts and fails when memory grew between them. This is the other half
  of `memcheck`, which has its leak check switched off on purpose.
- **Crash sites.** `make check-no-panics` scans the Rust sources for anything
  that can stop the process and fails on any site that is not justified in
  place. See below.
- **The runner's own output.** `make test-runner-goldens` runs
  `tests/testrunner/fixture.pith` eleven ways and
  `tests/testrunner/no_tests.pith` once, and `tests/testrunner/messages.pith`,
  where each test fails in another way, once. `tests/testrunner/tasks.pith`, whose
  initializers start tasks, runs three ways. The script compares every line with
  the golden files in `tests/testrunner/expected/`. Then it stops `pith` while
  `tests/testrunner/waiting.pith` waits, and checks that its processes end. The JSON records are a contract with whatever
  reads them, so they are pinned line for line instead of grepped: a record
  that silently drops a field still passes a grep and breaks every reader.
  Durations vary, so `"duration_ms":<n>` is rewritten to `"duration_ms":<ms>`
  before the comparison. The field stays pinned as present and well-formed;
  only its value is dropped.
- **Abort, concurrency, and macOS gates.** `make abort-goldens` pins runtime
  error and stack-overflow messages along with native `file:line` stack traces
  and `PITH_BACKTRACE=0`, `make check-tls-barriers` audits thread-local access
  in the runtime archive, `make backend-tests` runs the unit tests of the LLVM
  backend and the count checker, `make count-marks-check-only` verifies static RC
  balance across the corpus, and CI runs `macos-green` on macOS 15 to verify
  the kqueue reactor and green-thread default on Apple Silicon.

## Protocols between threads

`make loom-check` runs code that shares memory between threads in every order that the
memory model allows, with the loom library. An error then shows up even when it needs an
order that a test almost never hits, or that only ARM processors have.

- The models of Rust code are in `runtime/src/loom_models/` and next to the code.
- The models of Pith code are in `runtime/loom_pith/models/`. The test builds the module of
  the standard library itself. The `pith_atomic_` functions it calls are those of the runtime,
  from the same `runtime/src/atomics.rs`, with loom's words. So is the look at a handle's state
  before a wait (`runtime/src/fdio/state.rs`).
- Then the test builds wrong versions of the module, each with one edit, such as a fence that
  is gone. It also runs the model with each order in these two files made too weak. It fails
  unless the model finds the error. `std/runtime/handle_table.pith` and
  `std/runtime/channel.pith` have a model.

Loom takes minutes for four tasks, and an error of a channel can need that many. So
`runtime/loom_pith/tests/channel_steps.rs` describes the channel's protocol once more, as a
machine with one step for each access to shared memory. The test takes the steps of up to five
tasks in every order, and fails when a task sleeps although it could go on. It also leaves out
one rule at a time and has to find the error. The machine has no weak memory order.

`make loom-check` skips two tests that take minutes. To run them, add `-- --ignored` to its last
command:

- `six_tasks` runs the machine with three senders and three receivers.
- `channel_with_four_tasks` runs the module itself with four tasks.

If you change such a module, change its model and its wrong versions with it. An edit that no
longer applies fails the test. For a channel, change the steps in `channel_steps.rs` too.
`runtime/loom_pith/src/lib.rs` explains how to add a model, and what a model can't see. The main
limits: loom sees only the words that go through the atomic functions, it takes a `SeqCst`
operation for a weaker one, so use a fence, and it can miss an error that needs load buffering,
which ARM has. So run the code on ARM Linux and under the thread sanitizer too.

No model needs the `Acquire` of the load in `runtime/src/fdio/state.rs`: a wait that finds its
handle closed reads nothing that the close wrote. The models of Pith code also leave out what
the runtime does with a wait afterwards, in the reactor or in `poll`.

## The crash guard

The Rust runtime is linked into every Pith program, so a panic in it is a crash
in somebody's server. `make check-no-panics` scans `runtime/src`,
`backend/*/src`, `cli/src` and `backend/shared/build.rs` for the
constructs that stop a process (`panic!`, `unreachable!`, `.unwrap()`,
`.expect(...)`), plus `std::mem::transmute`, `std::mem::forget` and
`from_utf8_unchecked`, which reinterpret memory and want the same scrutiny. `std::process::exit` is scanned
in the runtime and the backend crates only: the CLI and the build script are
programs, and a program exiting non-zero after printing a diagnostic is normal.

A deliberate site is justified with a marker comment on the line directly above
it:

```rust
// panic-guard: strict list indexing out of bounds is a program bug with no value to return.
std::process::exit(1);
```

The marker moves with the code. The gate also reports a marker whose next line
is not a guarded site, so a marker left behind by a deleted trap is a failure
too.

Test code is skipped: `tests.rs` files, `*/loom_models/*`, and `#[cfg(test)]`
items are compiled out of the shipped
runtime, and an `.unwrap()` in a test is how a test reports failure. The skip
runs from the attribute line to the closing brace at the attribute's own
indentation; an item whose brace never turns up is reported instead of
silently swallowing the rest of the file.

Prefer `runtime_fatal!` over `panic!` for a condition the runtime cannot
recover from. A panic on a runtime thread does not reliably stop the process:
`run_task` catches panics around task execution and coroutine/fallback teardown
with `catch_unwind` and runs `finish_task(id, 0)`, so `J_DONE` is published and
awaiters unblock with `0` (`os_thread_spawn_with` similarly wraps the task body
and TLS teardown in `catch_unwind` and publishes `done`). That avoids hanging
awaiters, but a caught task panic silently turns a fatal invariant violation
into a `0` return, while a panic inside a `Once` poisons it for every later
caller or kills a non-task thread without a clean exit. `runtime_fatal!` prints
a `pith runtime error:` line and exits immediately, which is one diagnosable
death instead of a silent `0` return or a poisoned primitive.

## The leak growth gate

`make leak-check` builds each program under `tests/leaks/` and runs it twice, once
at `PITH_LEAK_ROUNDS=200000` and once at `800000`, then compares the peak resident
set the two runs reported. A program that leaks k bytes per round moves its peak
by k times the six hundred thousand extra rounds. A correct one parks at its
working set and reports the same number either way. The target prints the
difference for every case and exits non-zero when one of them clears 2 MB.

The number to watch is that difference. A ceiling would be a fact about the
runtime and not about the case. It drifts whenever the allocator, the freelists
or the stack pool change size, so it has to be retuned to stay meaningful, and a
gate that gets retuned is a gate that gets waved through. A difference only
cares about the slope, which is zero for every program that does not leak,
whatever the runtime is doing underneath it.

Valgrind's own leak check is the obvious tool here, but it does not fit. The
runtime keeps a struct freelist, a coroutine stack pool, per-arena node pools
and its worker threads alive for the life of the process. All of that is still
reachable at exit and none of it is a bug, so a real leak would arrive buried in
megabytes of output nobody would read twice.

The leaks this gate was built from ran twenty to ninety bytes a round, so the
quietest of them still moves the peak by twelve megabytes over the extra rounds.
Noise on a flat case measures under two hundred kilobytes run to run. The 2 MB
limit sits an order of magnitude above the noise and well under the smallest
real signal. A case that clears the limit is measured again before it is called
a failure, so one spike on a loaded machine cannot turn the gate red by itself.
Each unique `.pith` file is compiled once in parallel, then every entry is
measured serially.

To add a case, drop a `.pith` file in `tests/leaks/` that imports `leakprobe`,
runs its churn `probe.rounds()` times, and prints `probe.peak_kb()` and nothing
else. Its name has to start with `leak_`. A case that needs environment variables lists
the settings of each run in a comment, and is measured once for each. `default` stands
for a run without any:

```pith
# leak-check: SHAPE=1, SHAPE=2, SHAPE=2 PITH_GREEN=0
```

Keep the round body allocation-heavy and free of anything that is supposed to grow: a
collection that keeps filling up looks exactly like a leak.

A case that starts programs prints `probe.resident_kb()`, its resident set at the end.
Linux counts pages per core and takes the peak from an estimate of their sum. Each start
moves pages between cores, so the peak rises by up to 2 MB in 25,000 starts even when the
program allocates nothing.

A case whose rounds are slow runs fewer of them, and the general limit would let a small
leak pass. Such a case has a lower limit of its own:

```pith
# leak-limit-kb: 512
```

## Sanitizers

ThreadSanitizer and AddressSanitizer both run Pith programs on either backend.
The nightly `sanitizers` workflow runs both gates over the corpus, the
examples and the std tests (`make sanitize-asan` and `make sanitize-tsan`,
above); this section is the recipe for one
program by hand. Both need a runtime built with the sanitizer, and
the stable toolchain accepts `-Zsanitizer` only with `RUSTC_BOOTSTRAP=1`:

```sh
RUSTC_BOOTSTRAP=1 RUSTFLAGS="-C relocation-model=pie -Zsanitizer=thread -Cforce-frame-pointers=yes" \
  cargo build --release -p pith-runtime -Zbuild-std \
  --target x86_64-unknown-linux-gnu --target-dir target/tsan
```

For ASan, use `-Zsanitizer=address` and leave out `-Zbuild-std`. A program
is then built against that archive, linked through a `CC` that appends
rustc's own sanitizer runtime (`librustc-stable_rt.tsan.a` or `.asan.a` from
the toolchain's `lib/rustlib/<target>/lib`, inside `--whole-archive`, plus
`-lpthread -ldl -lm -lrt -lstdc++`):

```sh
CC=cc-tsan PITH_RUNTIME_LIB=target/tsan/x86_64-unknown-linux-gnu/release/libpith_runtime.a \
  PITH_SANITIZE=thread PITH_KEEP_SYMBOLS=1 ./target/release/pith build prog.pith
PITH_STRUCT_FREELIST=0 ./prog
```

`pith test` honors the same variables. `PITH_STRUCT_FREELIST=0` matters for
ASan: a freed struct goes back on the freelist instead of to `free`, so a
use after free reads a recycled struct and ASan sees nothing.

A sanitized build differs from a plain one in three places:

- The runtime's build script turns `-Zsanitizer=thread` into `cfg(pith_tsan)`
  and `address` into `cfg(pith_asan)`, because `cfg(sanitize)` itself is
  unstable even with `RUSTC_BOOTSTRAP`. Under `pith_tsan`, a last release
  pairs with the earlier releases through an acquire load of the count instead
  of `fence(Acquire)`, which TSan does not model. Without it, every free on
  one thread of an object last used on another came out as a data race.
- The green backend tells both sanitizers about each coroutine stack switch
  (`concurrency/green/fiber.rs`): ASan through
  `__sanitizer_start_switch_fiber` / `__sanitizer_finish_switch_fiber` on both
  sides of a switch, and TSan through one fiber per task that the worker
  switches to before a resume and away from after it. A plain build compiles
  none of this.
- `PITH_SANITIZE=thread` or `address` makes the compiler report every struct
  field, optional payload and global that generated code reads or writes to
  the sanitizer (`__tsan_read8` / `__tsan_write8`, `__asan_load8` /
  `__asan_store8`), and drops the inline fast paths for list, bytes and string
  reads in favor of the runtime calls they stand in for. Without it, a race or
  a freed read in generated code is invisible. Retains and releases are always
  runtime calls, so the counts need nothing extra.

TSan reports a `thread leak` for a task on the OS-thread backend whose handle
was passed on or stored and was never awaited before the process exits. A
discarded `spawn` and a handle left unawaited in a local are detached
automatically, and so is a handle whose local is assigned a new `spawn`.
`TSAN_OPTIONS=report_thread_leaks=0` turns those off, and the gate runs with
it.

## On the roadmap

Benchmarks are not here yet. Tagging, machine-readable output and skipping have
all landed: see [tagging tests](#tagging-tests),
[machine-readable output](#machine-readable-output) and `skip_test` above. The
last of these is what lets the live suites fold in and skip themselves when
their service is not reachable. The leak gate covers a curated set of ownership
shapes instead of every program. A case is added as the last step of fixing a
shape, not the first, which is why the gate reads as a list of leaks that no
longer happen.
