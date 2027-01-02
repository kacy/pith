# Structural equality, derives, and attributes

By default, `List`, `Map`, `Set`, tuples, optionals, enums, and fixed-size arrays
compare by value with `==` and `!=`, while structs compare by identity (whether two
handles point to the same allocation). To compare structs by field values, hash structs
or enums for `Map` and `Set` keys, or format values for diagnostics, attach `@derive(...)`
to the declaration.

## Attribute syntax

Attributes sit on their own line directly above a struct, struct field, enum, or enum
variant:

```pith no-check
@derive(Eq, Hash, Debug)
@json(deny_unknown)
struct User:
    @json(rename = "user_id")
    pub id: Int
    @debug(redact)
    pub api_key: String
```

Each attribute starts with `@` followed by a name and optional parenthesized arguments
(`flag` or `key = value`). Multiple attributes stack on consecutive lines. The compiler
checks attribute names, target kinds, and option combinations at type-check time (`E219`
for invalid attribute use, `E242` for malformed syntax).

Built-in attributes:

| Attribute | Targets | Purpose |
| --- | --- | --- |
| `@derive(Eq, Hash, Debug)` | `struct`, `enum` | Generate structural equality, hashing, and debug formatting |
| `@debug(redact)` | `struct` field | Replace field values with `<redacted>` in `debug()` and string interpolation |
| `@json(...)` | `struct`, field, `enum`, variant | Control JSON wire names, omission, skipping, and enum tagging ([JSON](json.md)) |

## Structural equality on collections

`List[T]`, `Map[K, V]`, and `Set[T]` support `==` and `!=` when their element and value
types support structural equality:

```pith
fn main():
    assert([1, 2, 3] == [1, 2, 3])
    assert([["a", "b"], ["c"]] != [["a", "b"], ["d"]])

    a: Map[String, List[Int]] := {"x": [1, 2], "y": [3]}
    b: Map[String, List[Int]] := {"y": [3], "x": [1, 2]}
    assert(a == b)

    s1: Set[String] := {"read", "write"}
    s2: Set[String] := {"write", "read"}
    assert(s1 == s2)
```

For structs inside a collection (such as `List[Point]` or `Map[String, Point]`), `==`
and `!=` require `@derive(Eq)` on the struct. Comparing collections of plain structs,
functions, closures, interface values, or synchronization primitives (`Mutex`,
`WaitGroup`, `Semaphore`, `AtomicInt`) fails at compile time (`E217`).

## `@derive(Eq)`

Adding `@derive(Eq)` to a struct compares its fields in declaration order with `==` and
`!=`, and enables `.contains(...)` and `.index_of(...)` on lists of that struct:

```pith
@derive(Eq)
struct Point:
    pub x: Int
    pub y: Int

struct Handle:
    pub id: Int

fn main():
    assert(Point(1, 2) == Point(1, 2))
    assert([Point(1, 2), Point(3, 4)].contains(Point(3, 4)))

    # Without @derive(Eq), structs still compare by identity.
    h1 := Handle(1)
    h2 := Handle(1)
    assert(h1 == h1)
    assert(h1 != h2)
```

Enum equality already compares variants and payloads recursively when every payload type
supports structural equality. Adding `@derive(Eq)` on an enum asks the compiler to verify
that every variant payload supports structural equality up front, and is required before
adding `@derive(Hash)`.

Details worth knowing:

- `Float` fields follow IEEE-754 equality (`NaN != NaN` and `-0.0 == 0.0`), including
  when a value is compared with itself.
- Recursive or cyclic types are allowed, and structural equality enforces a recursion
  depth cap at runtime (`equality depth limit exceeded`) instead of overflowing the
  stack.
- `@derive(Eq)` rejects fields that use a `guard` lock (comparing two guarded structs
  could deadlock), `weak` fields, functions/closures, interface values, and
  synchronization primitives.

## `@derive(Hash)` and `std.hash.Hasher`

`@derive(Hash)` generates a `.hash() -> Int` method for a struct or enum and requires
`@derive(Eq)` so equality and hashing agree:

```pith
import std.bytes as bytes
import std.hash as hash

@derive(Eq, Hash)
struct CacheKey:
    pub namespace: String
    pub id: Int
    pub tag: Bytes

fn main():
    a := CacheKey("users", 42, bytes.from_string_utf8("v1"))
    b := CacheKey("users", 42, bytes.from_string_utf8("v1"))
    assert(a == b)
    assert(a.hash() == b.hash())

    # Build a custom hash with the same per-process seed and length-prefixing.
    h := hash.hasher()
    h.write_string("users")
    h.write_int(42)
    h.write_bool(true)
    h.write_bytes(bytes.from_string_utf8("v1"))
    digest := h.finish()
    print("{digest}")
```

`Hasher` draws its initial state from the runtime's per-process random hash seed (the
same seed used by `Map` and `Set` to resist hash-collision attacks). Set
`PITH_HASH_SEED=<n>` when you need repeatable hash values across runs. `write_string` and
`write_bytes` length-prefix their inputs so `("ab", "c")` and `("a", "bc")` hash
differently.

`std.hash.Hasher` methods:

| Call | What it does |
| --- | --- |
| `hash.hasher()` | Create a `Hasher` seeded from the runtime hash seed |
| `h.write_int(value)` | Mix a 64-bit integer |
| `h.write_bool(value)` | Mix a boolean |
| `h.write_string(value)` | Mix a length-prefixed UTF-8 string |
| `h.write_bytes(value)` | Mix a length-prefixed byte slice |
| `h.finish()` | Finalize and return an `Int` |

To prevent keys from mutating after insertion into a hash table, `@derive(Hash)` requires
the type to be deeply immutable and rejects:

- `mut` fields, `List`, `Map`, and `Set` fields
- `Float` fields (`NaN != NaN` and `-0.0 == 0.0` break hash table invariants)
- `SecretBytes` fields (so secret material is not hashed into non-cryptographic buckets)
- `weak` fields, guarded fields, interface values, closures, and synchronization types

## Struct and enum keys in `Map` and `Set`

`Map[K, V]` keys and `Set[K]` elements accept:

- `Int`, `UInt`, `Int8`..`Int64`, `UInt8`..`UInt64`
- `Bool`, `Pointer`, payload-free enums
- `String`, `Bytes`
- Deeply immutable structs and payload-carrying enums with `@derive(Eq, Hash)`

Any other key type is rejected with `E254`.

```pith
@derive(Eq, Hash, Debug)
struct Coord:
    pub x: Int
    pub y: Int

@derive(Eq, Hash, Debug)
enum Route:
    Root
    User(Int)
    Asset(String, Coord)

fn main():
    mut counts: Map[Coord, Int] := {Coord(1, 2): 10}
    counts[Coord(1, 2)] += 5
    counts[Coord(3, 4)] = 1
    assert(counts[Coord(1, 2)] == 15)
    assert(counts.get(Coord(9, 9)) == none)

    mut seen: Set[Route] := {Route.Root, Route.User(7)}
    seen.add(Route.Asset("logo", Coord(1, 2)))
    assert(seen.contains(Route.User(7)))
    assert(seen.contains(Route.Asset("logo", Coord(1, 2))))
```

Struct and enum keys participate in reference counting (including `Drop` destructors when
entries are removed or the table is freed), optional cycle GC tracing, and cross-task
sharing barriers when a map or set moves across tasks.

When you need custom ordering or insertion order rather than hash equality, use
`std.collections.SortedMap` or `std.collections.OrderedMap`.

## `@derive(Debug)`, `debug()`, and redaction

`debug(x)` formats any supported value for diagnostics and logs, quoting strings and
printing type names and fields. Types with `@derive(Debug)` also gain `x.debug()`:

```pith
import std.bytes as bytes
import std.crypto.secret as secret

@derive(Debug)
struct Account:
    pub name: String
    @debug(redact)
    pub api_key: String
    pub token: secret.SecretBytes

fn main() -> Int!:
    tok := secret.from_bytes(bytes.from_string_utf8("raw-secret"))!
    acct := Account("ada", "sk-live-1234", tok)
    print(acct.debug())
    print(debug("line1\n\"quoted\""))
    return 0
```

```
Account(name: "ada", api_key: <redacted>, token: <redacted>)
"line1\n\"quoted\""
```

Formatting details:

- `SecretBytes` fields always render as `<redacted>` in both `debug()` and string
  interpolation (`"{acct}"`).
- `@debug(redact)` redacts any struct field in `debug()` and string interpolation, and
  skips checking whether the redacted field's type implements `Debug`.
- `Bytes` formats as `Bytes(len=N)` rather than dumping raw binary bytes.
- Cyclic structures terminate at depth 64 with `...` instead of overflowing the stack.
- `@derive(Debug)` rejects `weak` fields, guarded fields, interface values, and
  synchronization primitives unless redacted.

## Related reading

- [JSON](json.md): `@json(...)` attributes and payload-carrying enum encoding/decoding.
- [Memory and ownership](ownership.md): shared references, `.copy()`, and `weak` edges.
- [Errors](errors.md): details on `E217`, `E219`, `E242`, and `E254`.
