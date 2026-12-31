# Fuzzing the sharing rules

The compiler refuses a program in which two tasks can reach the same list, map,
set or struct field while one of them changes it. `fuzz_sharing.pith` writes
random programs that do this, or nearly do it, and looks for a wrong answer.

A program has one value, which starts inside a few wrappers: a struct, a map, a
closure, a guard and so on. One side takes it to another task
and the other side keeps using it. Each side goes through some steps to reach
the value, and then changes or reads it 300 times. The steps have types, so
every program is a valid one, and only the sharing rules decide whether the
compiler accepts it.

In one of five programs, only a `drop` uses the value beside the task. The value
is in a struct with a `drop`, and the function that starts the task returns while
the task runs. In some of these, nothing names that struct after the line that
makes it.

In one of ten programs, the value has a `drop` that only cleans up. It reads or
changes its part, counts, writes a log line, releases a permit, closes a file or
sends a copy, and the task gets the whole value or a copy of the part. The
compiler has to accept these. The shapes with the flag `refused` have a `drop`
that hands a part over or stores it. If that part is a list, a map or a set
without a lock, a `frozen` field or a closure around it, the compiler has to
refuse the program.

In a little under half of the programs, the task gets a copy, or a value that
only it uses from then on. The compiler accepts about four in ten of these, and
a fifth of all programs. Only an accepted program is built and run. For the
others, the search tests only that the compiler gives an answer, and that each
form gets the same one.

There are four tests:

- An accepted program is built with ThreadSanitizer and runs twice, with green
  tasks and with a thread for each task. A race, a use of freed memory, a crash
  or a program that doesn't end is a finding.
- It is built again with `PITH_QUARANTINE=1` and runs twice. This build never
  hands out freed memory again, and stops when something uses it. It takes the
  backend from `PITH_BACKEND`, and ThreadSanitizer always has Cranelift.
- The same program is written in two other forms, with its functions and types in
  another order and with each change in a function of its own. The compiler has
  to give all three the same answer. Every value that has a name keeps it, because
  the rules may accept a value without a name and refuse the same one with a name.
- The compiler gives the right answer for a program that it has to accept or refuse.

Any other refused program without a race is not a finding, because the rules are
stricter than they need to be in some places.

The rules allow one race: an assignment to a number or a `Bool`. The generated
programs don't assign to one that two tasks can reach. A run starts with a test
case that does, and stops if the sanitizer doesn't report it.

## Running it

```
make fuzz-sharing-check
make fuzz-sharing FUZZ_MINUTES=60 FUZZ_SEED=500000
```

The first command runs a fixed set of seeds. The nightly sanitizer job runs it
too. Both commands build a runtime with ThreadSanitizer first, which needs the
`rust-src` component and takes a few minutes the first time.

To run the tool by itself, start it from the root of the repository:

```
./tools/fuzz-sharing/fuzz_sharing --seed 7000 --count 500 --jobs 8
```

- `--minutes 10` runs for a time instead of a count.
- `--forms` only compares the forms. It is fast and needs no special runtime.
  `make fuzz-check` runs it.
- `--show 7012` prints the program of a seed.
- `--open` adds the open shapes, which are described below.

A seed always gives the same program, until `shapes.txt` or the generator
changes. A program with a finding is saved in `tools/fuzz-sharing/findings/`
together with its other forms.

## Open shapes

A shape with the flag `open` in `shapes.txt` is one that the compiler is known to
be wrong about. The tool leaves it out unless it gets `--open`. When the compiler is
fixed, remove the flag, and the short run covers the shape.

No shape has the flag at the moment.

## Files

- `shapes.txt` has the wrappers, the steps, the ways to start a task and the ways
  to change a value. A new shape only needs an entry there.
- `share_gen.pith` puts them together into a program.
- `fuzz_sharing.pith` checks, builds and runs the programs.
