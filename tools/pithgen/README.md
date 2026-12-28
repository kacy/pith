# pithgen

This is a grammar-directed program generator with crash oracles. It builds
well-typed programs from a symbol table, so nearly everything it emits gets
past the checker and exercises the emitter, the IR consumer, and the
runtime's ownership paths.

In a generated program every reference is valid, and every expression has the
type its position asks for. `tools/fuzz` mutates source text to probe the
frontend's loud-failure guarantees, so the two harnesses are complementary:
one asks "does hostile text fail loudly", the other asks "does accepted code
actually work".

## Generation

`generate.pith` grows a typed tree over structs, enums (with and without
payloads), interfaces with associated types, generic structs and fns
(including self-referential `next: T?`), optionals in every position,
lists/maps/sets, closures, spawn/await/channels, module aliases across
1-3 modules, weak fields, and `T!` results with catch. The dials are
weighted toward the intersections that have historically broken:
generics × optionals × cross-module × enum payloads.

Alongside every expression the generator keeps a small semantic tree
(`values.pith`) and an environment of the values its locals hold, so each
emitted print also appends the line it must produce to the program's
expected output. This is bookkeeping over the generator's own choices. It
does not interpret Pith: fn bodies are recorded as they are written and
replayed at call sites, match arms are resolved against the known
subject, and channel pumps send a counted number of messages. Constructs
whose printed value cannot be pinned (spawn interleavings, for example) are
not printed. `gen --seed N` shows the prediction after the
files; `--out` writes it as expected.txt.

`branches.pith` adds a block about the value of an `if`, a `match`, a `select`, a
`catch` or an `else`. Each arm takes its value from a different place: a literal,
`none`, a local, a field, a payload that the arm binds, a call, or another
branch. The block then returns the value, stores it, passes it as an argument or
drops it. An arm that takes a count that its neighbor doesn't is a mistake that
the compiler has made before.

The same seed gives the same program: the PRNG is splitmix64-seeded
xoshiro256**, and generation never consults time or environment. The
expected output is part of the same determinism contract.

## Oracles

- **check-crash**: `pith check` dies by signal or fails with no
  diagnostic. Always a bug.
- **build-fail**: check accepts, build fails. Always a bug: this is
  the checked-means-buildable seam, and "IR consumer verifier error"
  here is a compiler defect by definition.
- **count-check**: every build runs the count checker (`PITH_CHECK_COUNTS`,
  [docs/ir-contract.md](../../docs/ir-contract.md)). A function that doesn't
  balance is a finding, and so is one that the checker can't settle. A program
  with such a mistake often prints the right output, so no other oracle sees it.
- **build-crash / run-crash**: a signal death anywhere. A clean
  "pith runtime error" exit 1 is a controlled failure and does not count
  as a finding.
- **run-silent**: the binary exits without its final marker.
- **wrong-output**: the differential oracle. The generator picks every
  literal, every arithmetic operand, and every enum variant, so while it
  builds the tree it also computes the exact line each print must
  produce. After a clean run the actual stdout is compared line by
  line against that prediction. Any divergence is a silent wrong
  answer, a class of bug no crash oracle can see. A line whose
  value cannot be pinned at generation time can be marked
  as a wildcard the comparator skips; the summary counts them (only
  leak mode emits them, for its peak readings).
- **valgrind** (opt-in): memcheck on the built binary.

Findings dedup by a normalized signature (paths, numbers, and
generated identifiers stripped), so a 500-seed batch reports root
causes instead of instances. A run-crash goes one step further: the crashed
binary is rerun under Valgrind, the faulting address is parsed out,
and a coarse fault-site class (null-ish below 0x1000,
small-int-as-pointer below 0x100000, other) is folded into the signature,
so two different bad-pointer bugs that both end in SIGSEGV no longer share
one bucket. If Valgrind is absent, it falls back to the plain
signature.

The wrong-output signature keeps the first mismatching line index and
the expected-vs-actual pair with digit runs collapsed. The finding.txt
file carries the surrounding context, plus expected.txt and stdout.txt for
a straight diff.

## Ownership shapes and the sanitize oracle

Most programs (85%) also get an ownership block: fixed helper declarations
(`ONode` with a strong `next` and a weak `back`, `OHolder`, `OSlot`, a
global list, churn and refill helpers) and a random subset of 56 shapes aimed
at the emitter's borrow-or-own decision. These are the shapes that have
broken before, plus their neighbors: a `for` loop whose body clears, removes,
overwrites or pushes onto the list it walks, directly or through a call, a
global or a closure; a field, element or optional passed alongside its owner
to a callee that overwrites it; weak fields read off a live owner, off a
temporary and through `if let`; optionals and payloads bound from a field
that is then cleared or rebound; early return, `continue` and nested loops
over mutated lists. Every value they print is a fresh heap string the
generator computes, so a stale read shows up as filler.

Of the 56, 33 come from the classes that #1277 fixed: a
closure in a field or a list element called with an argument read from the
same holder, that overwrites the field, replaces itself or empties its list
(`fnfield`, `fnself`, `fnelem`, `fnelemself`); a catch-all or tuple arm over
a field or an element whose body drops the subject's owner, inline, in a tail
match and in a loop left by `continue` and `break` (`view*`); a field or
element read in one operand of a concatenation, interpolation, tuple, map
key, argument or store while a later operand, a call, overwrites or evicts
it, including `o.name = rename(o)` (`sib*`); interpolating an optional
struct, list or map (`opt*`); a getter's optional kept in a local while the
container is cleared, rebound or has the element replaced (`getkept*`); map,
filter and reduce whose function clears, grows or replaces the list it walks
or the field it was read from (`walk*`); and a weak read handed to
`unwrap_or`, a match, another weak slot and an interpolation, after which the
strong owner lets go and the weak edge must read none (`weak*`). Each shape's
prints start with `own-<name>:`, and `--shapes LIST` (names, ids or `a..b`)
emits exactly those shapes in every program, to pin a finding on one shape.

On the plain toolchain these run clean, because the struct freelist recycles
a freed block before anything reads it. `--sanitize` changes how the built
binary runs. It links against whatever runtime `PITH_RUNTIME_LIB` names,
through the `CC` linker wrapper (both inherited from the environment), and
runs four times: freelist off and on, green backend on and off, with ASan set
to recover. The oracles:

- **sanitizer**: an AddressSanitizer report other than the known-benign
  cstring header probe (a global-buffer-overflow just before an `alloc_`
  runtime static). The signature is the error kind plus the innermost
  generated frame of the access, the free and the allocation, so one bug is
  one bucket, and every distinct report in a program is recorded.
- **nondeterministic**: stdout differs between the four settings.
- The usual run-crash and wrong-output, on the canonical run (freelist off,
  green on).

```
make pithgen-sanitize PITHGEN_CC=/path/to/cc-asan \
    PITHGEN_RUNTIME_LIB=/path/to/asan/libpith_runtime.a PITHGEN_SEEDS=0..2000
```

Build the ASan runtime with `RUSTC_BOOTSTRAP=1 RUSTFLAGS="-C relocation-model=pie -Zsanitizer=address
-Zsanitizer-recover=address -Cforce-frame-pointers=yes" cargo build --release
-p pith-runtime --target x86_64-unknown-linux-gnu`. The make target hands
`PITHGEN_CC` and `PITHGEN_RUNTIME_LIB` to the run as `CC` and
`PITH_RUNTIME_LIB`, so the compiler it builds first stays uninstrumented. The
wrapper has to add rustc's `librustc-stable_rt.asan.a` to the link. `pithgen reduce
--sanitize` reduces a sanitizer or nondeterministic finding under the same
matrix.

## The leak oracle

`--leak` (on `gen`, `run` and `reduce`, plain toolchain only) moves each
ownership shape into a fn of its own that main calls `PITH_LEAK_ROUNDS` times
(once when unset). Only the first round prints, so the expected output does
not depend on the count, and after each shape's loop the program prints its
peak resident set as a wildcard line. The oracle runs the binary at 5000 and
25000 rounds and takes each shape's share of the peak: how far the peak rose
past where the shapes before it left it. A shape that strands a value per
round moves its share by that value times the extra rounds, so a share that
grew by more than 256 KB (about 13 bytes a round) is a **leak** finding named
after the shape. `PITHGEN_LEAK_ROUNDS=low,high` and `PITHGEN_LEAK_LIMIT_KB`
override both. The readings use builtins only, so a generated program needs
no std import. A shape that builds a reference cycle on purpose breaks it
before it returns; one that did not would leak by design.

```
make pithgen-leak PITHGEN_SEEDS=0..200
```

## Reducing a finding

```
tools/pithgen/pithgen reduce \
    --seed 393 --pith ./target/release/pith --out /tmp/reduced [--class run-crash]
```

The reducer regenerates the seed, confirms the finding reproduces, then
delta-debugs at statement granularity: it drops one top-level item or one
main-body statement at a time, keeps the removal when the same finding
persists, and iterates to a fixed point. Multi-module programs first get
one attempt at inlining the helper modules into main (aliases
stripped at token boundaries). Crash and build findings match on
class plus signature; a wrong-output finding is tracked by its raw
mismatch pair, since line indexes shift as statements fall away. The
minimal program and a report land in the out dir.

## Running it

```
./target/release/pith build tools/pithgen/pithgen.pith

# print one program
tools/pithgen/pithgen gen --seed 393

# hunt a seed range against the repo's compiler
tools/pithgen/pithgen run \
    --seeds 0..500 --pith ./target/release/pith --out /tmp/pithgen
```

A program that outlives a time limit isn't a finding, since a slow machine can
cause it too. The summary counts these programs and names their seeds.

pithgen is a Pith program, so the compiler under test also builds it. A compiler
with a serious mistake could stop pithgen from building or running, which fails
the check as well.

The files:

- `rng.pith`, `kinds.pith`, `values.pith`, `features.pith` and `program.pith`:
  random choices, types, values, the parts of the language that a program uses,
  and the finished program
- `generate.pith`, `generator.pith`, `blocks.pith`, `declarations.pith`,
  `expressions.pith`, `functions.pith`, `prints.pith` and `tasks.pith`: the typed
  program
- `branches.pith`, `branch_forms.pith` and `branch_values.pith`: the branches for
  a value
- `ownership.pith`, `ownership_helpers.pith`, `maker.pith`, `owner_shapes.pith`,
  `loop_shapes.pith` and `call_shapes.pith`: the ownership shapes
- `child.pith`, `reports.pith` and `oracle.pith`: how a program is run, and what
  counts as a finding
- `pithgen.pith`, `hunt.pith` and `reduce.pith`: the three commands

## First hunt

2000 seeds on v0.2.9: 511 hit the recursive-generic-struct checker
segfault, 299 the aliased no-payload-enum missing-offset build
failure, 122 the re-emitted-generic-body unknown-load-source build
failure, and 8 found a previously unknown teardown double-free
(interface associated-type enum payload aliasing a receiver field).
Zero programs were rejected for syntax or type errors.
