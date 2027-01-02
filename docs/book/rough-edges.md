# Rough edges

Here's what I'd want to know before spending a weekend on somebody's language.

**Please don't put production workloads on Pith yet.** It's a side project with
one main author, and it still changes in ways that break code between releases.
Use it for things you'd be happy to fix on a Sunday.

## Things that may surprise you

- **`sort` doesn't sort in place.** It returns a sorted copy.
- **Assigning a list doesn't copy it.** Use `.copy()`.
- **`==` on plain structs compares identity.** `List`, `Map`, and `Set` compare by
  content with `==` when their element or value types support structural equality. On a
  struct without `@derive(Eq)`, `==` still asks whether both sides are the same handle.
  Add `@derive(Eq)` to compare structs by their fields, and `@derive(Debug)` for
  `debug(x)`.
- **Struct and enum map keys are opt-in and immutable.** `Map` keys and `Set` elements
  can be integers, `Bool`, payload-free enums, `Pointer`, `String`, `Bytes`, or deeply
  immutable structs and payload-carrying enums with `@derive(Eq, Hash)`. For floats,
  mutable structs, or custom ordering, use `SortedMap` (or `OrderedMap` for insertion
  order) in `std.collections`, or key by a string.
- **Indexing (`xs[i]`, `m[k]`) always traps on a miss.** Both inside and outside `T!`
  functions, an out-of-range index or missing map key stops the task (or fails the
  request with 500 inside a server handler). Use `.get(...)` for an optional result
  across `List`, `Map`, `String`, `Bytes`, and `Array`.
- **Maps and sets have no order.** It changes every time the program runs. Sort the
  keys if the order matters.
- **The HTTP client has no timeout by default.** Set one.
- **Task stacks don't grow.** A task gets 1 MiB (`PITH_GREEN_STACK_KB` changes it).
  Very deep recursion stops the program in unisolated code; inside an HTTP, WebSocket,
  or gRPC handler, a stack overflow in Pith code fails only that request.

## Things that aren't there

- **Cranelift DWARF debug info.** Crashes print a stack trace with file names and line
  numbers everywhere, and `pith build --release -g` (LLVM) emits DWARF v4 debug info
  for `gdb` and `lldb`. Default Cranelift `-g` builds keep symbol names without DWARF
  sections.
- **Windows.** Linux and macOS only.
- **A package registry.** Dependencies come from Git, an archive or a directory.
- **An ecosystem.** If the standard library doesn't have it, you're probably
  writing it.
- **All of regex.** No lookaround, backreferences or lazy matching. What's there
  runs in linear time.
- **Cycle collection by default.** Reference loops leak unless you mark one side
  `weak`. There's an experimental collector behind `PITH_CYCLE_GC=1`, off by
  default.

[Limitations](../limitations.md) is the complete list, and it's kept up to date
with the compiler.

## When to pick something else

If you need a deep ecosystem, or colleagues who already know the language, use
Go. If you need the last bit of speed or control over every allocation, use Rust.
If you need a library that only exists in Python, you already know what to do.

Pith is for when you want to write a small server, enjoy doing it, and see what a
different set of choices feels like.

## Where to go from here

- **Change `lookout`.** Keep a history of each site and show how often it was up.
  Send yourself a message when a status changes. Both are good second evenings.
- **Read the reference notes.** [Web apps](../web.md),
  [Databases](../db.md) and [Concurrency](../concurrency.md) pick up where this
  book stops.
- **Look something up.** The [API reference](https://pithlang.org/docs) covers the
  whole standard library, and `pith doc` shows it in your terminal.
- **Tell me what broke.** [Open an issue](https://github.com/kacy/pith/issues).
  Confusing error messages count as bugs, and so do confusing chapters.
