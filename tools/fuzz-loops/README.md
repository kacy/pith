# Loop fuzzing

`fuzz_loops.pith` writes random programs made of loops over lists, bytes and
strings, builds each one several ways, and compares what the builds print:

- with the Cranelift backend
- with the LLVM backend
- with the LLVM backend for the CPU it runs on (`PITH_CPU=native`)

All three compile the same IR, so a difference is a bug in a backend. The LLVM
backend is the reason for the tool. It splits a counted loop into batches, and a
batch runs without bounds or overflow checks when one test ahead of it shows
that none can fail. The generated loops aim at that test: an index a little
ahead of the counter, a list the loop also writes, a sum that just fits, a loop
that stops early, an `elif` whose short ways may both run.

Each program calls its functions with several sizes, bounds and values, some of
them past the end of a list or near the limits of `Int`. It prints the result, a
hash of everything the function could write, and the message of the trap that
stopped it, if one did. About half of the calls end in a trap.

## Running it

```
pith build tools/fuzz-loops/fuzz_loops.pith
./tools/fuzz-loops/fuzz_loops --count 1000 --seed 5000
```

Run it from the root of the repository, after `make build`. It needs the same
LLVM tools as the backend. `--functions` sets how many functions each program
has (12 by default).

The output depends only on the seed. `make llvm-check` runs the first 60 seeds.
A program that shows a difference is saved as
`tools/fuzz-loops/findings/seed_<seed>.pith`.

## Files

- `prologue.pith` is the fixed part of each program: the types, a few helper
  functions, and `attempt`, which makes one call and prints the outcome.
- `loop_gen.pith` writes the functions.
- `fuzz_loops.pith` builds, runs and compares.
