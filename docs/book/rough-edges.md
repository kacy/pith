# Rough edges

Here's what I'd want to know before spending a weekend on somebody's language.

**Please don't put production workloads on Pith yet.** It's a side project with
one main author, and it still changes in ways that break code between releases.
Use it for things you'd be happy to fix on a Sunday.

## Things that may surprise you

- **`sort` doesn't sort in place.** It returns a sorted copy.
- **Assigning a list doesn't copy it.** Use `.copy()`.
- **`==` doesn't work on lists, maps and sets.** Use `lists_equal` or
  `sets_equal` from `std.collections` (for maps, compare lengths and keys). On
  structs, `==` asks whether they're the same struct, not whether the fields
  match.
- **`+=` doesn't work on strings.**
- **Map keys are integers, `String` or `Bytes`.** To key by anything else, make
  a string out of it.
- **Maps and sets have no order.** It changes every time the program runs. Sort the
  keys if the order matters.
- **The HTTP client has no timeout by default.** Set one.
- **Task stacks don't grow.** A task gets 1 MiB. Very deep recursion will stop the
  program.

## Things that aren't there

- **A debugger.** Crashes print a stack trace with file names and line numbers.
  Beyond that, it's `print`.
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
