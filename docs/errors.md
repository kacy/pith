# Error codes

Pith diagnostics use stable error codes grouped by compiler phase. Codes are
never reused: a retired code stays retired.

Use `pith check --json <file>` or `pith lint --json <file>` for
machine-readable output that includes the error code, location, message,
and fix suggestion (if available).

---

## Lexing and parsing errors (E24x)

The lexer and parser do not have their own numeric ranges. General lex and
parse diagnostics land in the E24x block alongside the checker's, covered by
the four codes below (the parser also emits `E264` for malformed `where`
clauses, `E274` for malformed `guard` blocks, and `E319` for an overflowing
sharded `guard` count):

| Code | Phase | What it covers |
|------|-------|----------------|
| `E240` | parser / checker | An expected token was missing, or a struct constructor named an unknown field |
| `E241` | parser / checker | The file ended in the middle of a construct, or a struct constructor set a field more than once |
| `E242` | parser / checker | The tokens do not form a valid construct here, or a struct constructor omitted a required field |
| `E243` | lexer / checker | An invalid token (a stray character, an unterminated string, or a bad indentation change), a file over 16 MiB, a file that is not valid UTF-8, or a struct constructor mixing positional and named fields |

Each is documented in full below. Codes in the E0xx and E1xx ranges have never
been emitted and are not reserved for these phases.

## Checker errors (E2xx)

### E200: type mismatch

An expression's type doesn't match what was expected. This is the most
common checker error. It includes a fix suggestion when the mismatch is in
a return type.

```
error[E200]: type mismatch: expected String, got Int
  3 |   x * 2
      ^^^^^ this is Int, but the function returns String
  fix: change the return type to Int
```

A bare `none` reports here too. `none` is the empty case of an optional and
satisfies nothing else, so it is accepted only where the target is already
a `T?`: a binding, an assignment, a return, an argument, a struct field, a
collection element, a tuple element, or the other side of `==` / `!=`.

```
error[E200]: return type mismatch: expected Int, got none
  8 |     return none
             ^
  fix: return a value, or declare the return type Int?
```

An empty collection literal has no type of its own and takes the type of the
place it is stored into. That place has to be a collection of the same shape
(`[]` for a list, `{}` for a map or a set), or an optional or result of one.
Any other target reports here, and so does a name still bound to an empty
literal that nothing has been stored into. A function argument, a struct field
and a field default report the same mismatch as E219.

```
error[E200]: type mismatch: expected Point, got an empty `[]`
  6 |     p: Point := []
                      ^
```

A function declared `-> T?!` (the same type as `(T?)!`) accepts a plain `T`,
`none` or a `T?` as its ok value: `return name` with `name: String` widens to
`Some(name)` inside the ok result, the way it does in a `-> T?` function.

### E201: undefined variable

A variable or function name was used but never defined.

```
error[E201]: undefined variable 'foo'
  5 |   print(foo)
              ^^^
```

The name of a struct or an enum is not a value, so using it as one is this error
too. Make a value with `Point(1, 2)`, or name a variant with `Color.Red`.

A type of another module needs an import too, even when some other file of the program
imports that module:

```
error[E201]: 'Open' belongs to another module and is not imported here
  5 |     pub x: Open?
                 ^
  fix: import it where it is defined
```

Write `from shapes import Open`, or `import shapes` and `shapes.Open`. A pattern can name
the type of the value it matches without an import.

`mod.name(...)` reaches only what `mod` itself declares. Every module's
top-level names live in one shared table, and without this check the lookup
falls through to a function some unrelated module declared, then emits a call
that resolves to nothing.

A method is an easy way to land here. A method is not a module function and
has no free-function spelling: `wait` on `Process` is written `proc.wait()`,
never `process.wait(proc)`. When the first argument's type has a method by
that name, the error says so.

```
error[E201]: undefined function: process.wait
  fix: 'wait' is a method on Process; call it as receiver.wait(...)
```

### E202: undefined type

Nothing declares the type that an annotation or an `impl` names, or the interface that an
`impl` names.

```
error[E202]: unknown type: Foob
  1 | fn bar(x: Foob) -> Int:
                ^
```

A module gives access only to the types that it declares. `front.Point(1, 2)` is this error if
the module `front` imports `Point` from another module. Import the type from the module that
declares it.

### E203: duplicate definition

Two functions, types or globals at the top of a module have the same name.

```
error[E203]: duplicate definition of 'size', which line 1 defines too
  4 | fn size() -> Int:
         ^
```

An import gives the module a name too, so it can't be one that another import or a
declaration of the module has. `from shapes import area as shape_area` gives an import
another name. The same goes for the names of modules: `import a.shapes` and
`import b.shapes` need an `as` in one of them.

`import *` leaves out the names that the module declares or imports by name. When two
modules imported with `*` declare the same name, the first one wins.

Two fields of a struct can't have the same name either, nor can two variants of an
enum or two parameters of a function. A `guard` block declares its lock as a field,
so the struct must not declare it again:

```
error[E203]: duplicate definition of 'mu', which line 2 defines too
  3 |     guard mu:
              ^
  fix: take out the other `mu`: `guard mu:` declares the lock itself
```

A pattern can't give one name to two of its values, as in `Shape.Pair(x, x)`,
`(x, x) := pair` or `for x, x in map`. Write `_` for a value that isn't needed.

Inside a function, a second binding with the same name is accepted. One in a nested
block has a slot of its own and hides the outer one until the block ends.

### E204: non-exhaustive match

A match expression doesn't cover all possible values. The error includes a
fix suggestion listing the missing patterns. A guarded arm never counts toward
coverage, since its guard can be false: `_ if n > 0 => ...` alone is not
exhaustive. A binding on an optional subject covers the present values only,
so the match also needs a `none` arm (and matching enum variants directly on an
optional enum, such as `Shape.Circle(r)` on `Shape?`, likewise requires both
every variant and `none`). Nested patterns count in full: an arm
whose payload holds a sub-pattern that can fail (`Outer.Wrap(Inner.A(n))`,
`Shape.Circle(0.0)`) does not cover its variant alone, and the error names
one value no arm matches.

```
error[E204]: non-exhaustive match: no arm matches Outer.Wrap(Inner.B)
  5 |     return match o:
                 ^
  fix: add an arm for it, or a wildcard (_) arm
```

```
error[E204]: non-exhaustive match: missing variant 'Circle'
  5 | match shape:
      ^^^^^
  fix: add missing arm: Circle(..)
```

### E205: unreachable pattern

A match arm can never be reached because an earlier arm without a guard is a
wildcard, a binding, or a tuple of those, and matches every value. A binding
on an optional subject matches only present values, so a `none` arm after it
is still reachable. A repeated arm that is not a catch-all is not reported.

```
error[E205]: unreachable match arm: an earlier arm without a guard matches every value
  4 |         1 => 1
              ^
  fix: remove this arm, or move it above the catch-all arm
```

### E206: missing return type

A function needs a return type annotation but doesn't have one.

**Not currently emitted.** A function with no return type annotation is treated as returning nothing.

### E207: wrong number of arguments

A function call has too many or too few arguments. Referencing a
payload-carrying enum variant without arguments (`Shape.Circle`) reports `E207`
as well.

```
error[E207]: expected 2 arguments, got 3
  5 | add(1, 2, 3)
      ^^^^^^^^^^^
```

### E208: not callable

An expression was used as a function call but its type isn't callable.

### E209: field not found

A field access references a field that doesn't exist on the struct.

```
error[E209]: field 'z' not found on type 'Point'
  3 | p.z
        ^
```

The same code covers a missing method, calling an inner type's method directly
on an `Optional` or `Result` without unwrapping it first, accessing a variant
on an enum value instance (`s.Unit`), and a method call that writes type
arguments on a name the receiver's type does not declare as a method with
type parameters, such as a builtin (`s.len[Int]()`) or a field.

A field or a method written after the name of a type is this error as well,
because only a value has them. Write `p.x` for a `p` of type `Point`, and not
`Point.x`.

A method without a call, as in `names.filter(seen.has)`, is a closure that calls
it. The error is reported when there is no such method, when the method has type
parameters, and when it is a built-in method and nothing says which function
type it goes to. Write the closure in the last two cases.

```
error[E209]: String has no method 'len' that takes type arguments
```

### E210: not a struct type

A field access or struct constructor was used on a non-struct type. The same
code reports an explicit type argument that is not a type at all, such as
`Channel[1](2)` or `Holder[f()]()`. A type written in expression position may
be a name, a parameterized type, a function type, an optional, a tuple of those, or an
associated type of a type parameter (`engine[A.Msg]()`).

### E211: not an enum type

An enum variant pattern was used on a non-enum type.

**Not currently emitted.** Matching an enum pattern against a non-enum reports `E228` instead.

### E212: unknown variant

An enum variant name doesn't exist on the enum type. The check covers a
payload-free variant (`Color.Teal`), a variant constructor (`Shape.Square(2)`)
and a variant pattern in a match or `if let`, for an enum declared locally,
reached through a module alias (`m.Color.Teal`) or imported under another name.
The caret points at the variant name. A call that matches neither a variant
nor a method of the enum reports "has no variant or method".

```
error[E212]: Color has no variant 'Teal'
  6 |     c := Color.Teal
                     ^
```

### E213: wrong field count in pattern

A pattern has the wrong number of fields for the enum variant, or
`(a, b) := value` has a different number of names than the tuple has elements.
A struct pattern without field names needs a pattern for every field. To test
only some of them, name them:

```
error[E213]: Point has 2 fields, but pattern has 1
  34 |         Point(1) => print("too few")
               ^
  fix: name the fields to test, as in Point(x: ...)
```

### E214: reserved

Reserved for future checker diagnostics. Not currently emitted.

### E215: break/continue outside loop

A `break` or `continue` statement was used outside of a loop body.

### E216: assignment to immutable binding

A variable was assigned to but wasn't declared with `mut`. The error includes
a fix suggestion.

```
error[E216]: cannot assign to immutable variable 'x'
  3 | x = 10
      ^
  fix: declare with 'mut': mut x := ...
```

A global of another module follows the same rule. `config.port = 80`, `from config import
port` with `port = 80`, and the same through an alias all assign the global itself, and
each of them needs `pub mut port` in the module that declares it:

```
error[E216]: cannot assign to immutable variable 'port' of module 'config'
  4 |     config.port = 80
          ^
  fix: declare it with 'mut' in that module
```

A global declared with `mut` and without `pub` reports [E251](#e251-private-item).

### E217: invalid operand types

An operator was used with types that don't support it.

```
error[E217]: operator + requires numeric type, got Bool
  2 |     print("{true + false}")
                         ^
```

`+` and `+=` also join a `String` with another `String`. Any other value has to
be turned into text first:

```
error[E217]: operator + joins a String with another String, got Int
  3 |     s += 1
             ^
  fix: put the value in the text, as in "{value}"
```

`==` and `!=` on a list, map, or set compare contents recursively and report `E217`
only when an element or value type does not support structural equality (for example,
a struct without `@derive(Eq)`, a closure, a channel, or an interface value):

```
error[E217]: operator == on List[Item] requires structural equality: struct Item does not derive Eq; add @derive(Eq) to struct Item
  4 |     print("{a == b}")
               ^
```

Indexing an `Optional` or `Result` directly without unwrapping it first also
reports `E217`.

### E218: match guard must be Bool

The `if` guard on a match arm doesn't evaluate to Bool.

### E219: argument type mismatch

A function argument has the wrong type.

```
error[E219]: argument type mismatch: expected String, got Int
  3 | greet(42)
            ^^
```

A bare `none` passed to a parameter that is not an optional reports here.

```
error[E219]: argument type mismatch: expected Int, got none
  11 |     print(takes_int(none).to_string())
                 ^
```

The reverse is fine: a plain value passed to an optional parameter widens to
`Some(v)`, so `f(3)` against `fn f(x: Int?)` is accepted. The widening does
not run backwards. An `Int?` argument to an `Int` parameter still reports
here, and so does an inner type that does not match (`f("three")` against
`Int?`). A builtin container lookup that searches an optional element list
rather than storing into it (`xs.contains(3)` on `List[Int?]`) reports here
too, because a freshly built `Some(3)` would not compare equal to the one the
container holds; see `docs/limitations.md`. (Optional map keys and set elements
are rejected earlier by `E254`.)

`xs.sort()` reports here when the elements are not `String`, `Bool` or a
number, since there is no order to put them in. Use `sorted_by` from
`std.collections` and pass the comparison.

```
error[E219]: sort requires a list of String, number or Bool elements, got List[Player]; use sorted_by from std.collections and say how to compare two of them
  6 |     ranked := players.sort()
                       ^
```

`json.decode` and the other decoders report here when they can't make the struct or
enum you ask for, and `json.encode_value` when it can't write one. Invalid `@json(...)`,
`@derive(...)`, or `@debug(...)` attributes (such as `@derive(Hash)` on a mutable struct
or a struct containing `Float`, or `@json(skip)` without a default on a decoded field)
also report `E219`. `docs/web.md` lists the supported JSON types and attributes, and
`docs/limitations.md` has the rest.

```
error[E219]: json.encode_value cannot write User: 'password' is private
  9 |     print(json.encode_value(user)!)
                ^
```

### E220: pipe operator error

The right side of a pipe operator (`|`) is not a valid function.

**Not currently emitted.** A bad right-hand side to `|` reports `E208` instead.

### E221: generic type argument count mismatch

A generic type was used with the wrong number of type arguments. The channel
constructor counts too: a channel carries exactly one payload type, and
`Channel[Int, String](1)` used to build a `Channel[Int]` silently, dropping
the rest. Send a struct when one message should carry several fields.

```
error[E221]: Channel expects 1 type argument, got 2
```

Type arguments written at a method call, `x.describe[Int](v)`, count
against the method's own bracket list the same way; a method that declares
no type parameters expects zero.

```
error[E221]: describe expects 1 type arguments, got 2
```

A type parameter hides a type of the same name, and takes no type arguments. In
`fn pair[T](x: T, other: T[Int])`, `T[Int]` is refused, even where the module has a
generic type `T`.

```
error[E221]: 'T' is a type parameter here, which takes no type arguments
```

### E222: generic type inference failure

The compiler couldn't infer the type arguments for a generic function or
type. A generic struct constructor takes its type arguments from its
arguments, or else from the type of the place it is stored into: an annotated
binding, a return, a parameter, a field, an element of a typed literal, or an
assignment. `b: Bag[String] := Bag()` builds a `Bag[String]`, while `b :=
Bag()` with nothing to fix `T` is refused, since its `= {}` and `= []`
defaults would be built over an unknown type and own nothing stored into
them.

```
error[E222]: cannot infer type parameter T of 'Bag' from this constructor
  13 |     b := Bag()
                ^
  fix: name the type, as Bag[...](), or store the value where its type is declared
```

A generic function or method whose type parameter would be fixed only by an
empty collection literal reports here too, since the literal has no element
type to give it. Annotate the value first, as in `xs: List[Int] := []`. An
element of a literal that holds only `none` doesn't fix the parameter either.
Such a call is refused only when it returns a value of that type.

```
error[E222]: cannot infer type parameter T from an empty collection literal; annotate the value
  9 |     p: Point := id([])
                         ^
```

### E223: collection type inference error

The compiler couldn't determine the element type of a collection literal,
or the elements disagree. A `none` element is folded in rather than compared
(`[none, 1]` is a `List[Int?]`), but a set element and a map key are hashed
and compared, so neither accepts `none`. Where the type of the list or the map
is declared, each element is held to the declared element type: with
`x: Int?`, `[x, 5]` is accepted as a `List[Int?]` and refused where no type is
declared.

```
error[E223]: set element cannot be none
  4 |     zs: Set[Int] := {none}
                           ^
```

An empty `[]` or `{}` has no elements to take a type from, so it takes the type
of the place it's stored into. A name bound to one takes its type from the
first use that settles it, such as `push`, `m[key] = value`, or passing it to
a function. Before that use you can only call `len`, `is_empty` and `clear` on
the name. If nothing settles the type, write it yourself.

```
error[E223]: the type of 'found' is not known yet: it is bound to an empty literal, and nothing above gives it a type
  12 |         for earlier in found:
                              ^
  fix: write the type where 'found' is bound, as in `names: List[String] := []`
```

A literal that holds only `none`, as in `xs := [none]`, takes the type of what
its optionals hold in the same way. The name can be used before that, but an
element that is taken out of its optional has no type yet:

```
error[E223]: the type of 'x' is not known: it comes from a literal that holds only `none`, and nothing above says what else goes there
  7 |             print(x)
                        ^
  fix: write the type where the literal is bound, as in `names: List[String?] := [none]`
```

### E224: invalid unwrap/try target

The `?` (unwrap) operator was used on a non-optional type, or the `!`
(try) operator was used on a non-result type. The error includes a fix
suggestion.

```
error[E224]: try requires a result type, got Int
  3 | x!
      ^^
  fix: use ? for unwrapping optional types
```

### E225: branch type mismatch

The branches of an if/elif/else, match arms or select arms produce different
types when the whole is used as an expression. A `none` beside a value is not
a mismatch: the branches settle on the value's optional, so
`match v: none => none; x => x` is a `T?`, and a value beside its own optional
settles on the optional the same way.

Where a type is declared for the whole expression, each branch means what it
would mean if it stood there alone. In a function that returns an `(Int?)?`,
`return if c: x else: none` with `x: Int?` returns `x` as `return x` does, and
the outer `none` as `return none` does. A branch that is refused alone is
refused beside other branches too: `return k` with `k: Int` does not compile in
this function, so `return if c: k else: none` does not compile either.

```
error[E225]: branch type mismatch: expected Int??, got Int
  14 |     return if c: k else: none
                        ^
```

To store "present, but empty" in an `(Int?)?` or a `(String?)?`, name the inner
value: with `cleared: String? := none`, `Patch(nick: if clear: cleared else: none)`
holds an empty nickname when `clear` is true and no nickname otherwise.

With no declared type, as in `z := if c: x else: none`, the branches settle on
one type among themselves, and `z` is an `Int?`.

A list, map or tuple literal is built for the type of the other branch:
`if c: [none] else: [s]` with a string `s` is a `List[String?]`, and so is
`if c: names else: [s]` when `names` is one. A value that isn't a literal keeps
its type, since its elements are not wrapped one by one:

```
error[E225]: if expression branches have different types: List[String?] vs List[String]
  3 |     xs := if c: [none] else: names
                ^
```

The arms of a `match` or `select` that is a statement of its own can have
different types, because nothing uses their values.

### E226: interface constraint violation

A type doesn't satisfy the interface bounds required by a generic parameter.
A type implements an interface only through an `impl Iface for T` block.
Methods with the right names and signatures are not enough, so a struct
with a bare `fn next() -> Int?` can drive a `for` loop but cannot be passed
to `std.iter.to_list`. The fix line names the missing impl.

```
error[E226]: type 'Counter' does not implement interface 'Iterator'
  19 |     print("{to_list(Counter(cur: 0, hi: 3))}")
                   ^
  fix: add `impl Iterator for Counter:`. methods with the right names do not satisfy an interface on their own
```

### E227: method not found

A method call references a method that doesn't exist on the type.

**Not currently emitted.** A missing method reports `E209` instead, which covers both fields and methods.

### E228: pattern type mismatch

A pattern in a match arm doesn't match the type being matched on. A bare
name that equals a variant of the matched enum is also E228: a bare name is a
binding that matches every value, so the variant has to be written qualified.
So is `none` against a value that is not optional, an or-pattern whose
alternatives bind different names or types (`Shape.Size(n) | Shape.Dot`
would leave `n` unset when `Dot` matched), `(a, b) := value` with a value that
is not a tuple, a range pattern against a `Float`
subject, or a range pattern bound that is mutable, a parameter, or not a
compile-time integer constant. A struct pattern can't test a `weak` field: read
the field first, and match its value.

```
error[E228]: 'Red' is a variant of Color, but a bare name in a pattern is a binding that matches every value
  8 |         Red => 1
              ^
  fix: write Color.Red to match the variant
```

### E229: missing associated type in impl

An `impl Interface for Type` block omitted a `type Name = ...` declaration required by the
interface. Add the missing associated type binding inside the `impl` block.

```
error[E229]: impl of Source for Shelf is missing associated type: Item
  11 | impl Source for Shelf:
            ^
```

(Using `self` outside a method body reports `E201`, `undefined variable: self`.)

### E230: missing type annotation

A type annotation is required but wasn't provided.

### E231: return outside function

A `return` statement was used outside of a function body.

```
error[E231]: return statement outside of function
  1 | return 42
      ^^^^^^
  fix: 'return' can only be used inside a function body
```

### E232: spawn, await, or select error

A `spawn`, `await`, or `select` expression is malformed or has a type error:

- `spawn` requires a function call, and `await` requires a `Task[T]` value.
- `select` requires at least one arm, allows at most one `default` arm and one
  `timeout` arm, and requires valid `name := ch.recv()`, `ch.send(value)`, or
  `timeout ms` arm forms.

### E233: type nesting too deep

Type declarations are nested too deeply (beyond the compiler's recursion limit).
This usually happens with deeply nested generic types or recursive type definitions.

```
error[E233]: type nesting too deep
```

A type alias that stands for itself, directly or through another alias, is this
error too. Declare a struct or an enum for a type that contains itself.

```
error[E233]: the type alias 'Row' refers to itself
```

### E234: invalid fail target

The `fail` statement was used in a function that does not return a result type.

### E235: import cycle or missing interface method

Two or more modules import each other, forming a cycle. Break the cycle
by restructuring the code or extracting shared types into a third module.

The checker also emits `E235` when an `impl Interface for Type` block omits a
required method declared by the interface (`impl of <Iface> for <Type> is
missing method: <name>`).

### E236: imported name not found

A `from ... import` refers to a name that doesn't exist in the module.

```
error[E236]: name 'subtract' not found in the imported module
  1 | from math import subtract
                       ^^^^^^^^
```

**Not currently emitted.** Importing a name a module does not declare reports `E246` instead.

### E237: imported name is not public

A `from ... import` names something that the module declares without `pub`. The rule is the
same for functions, globals, structs, enums, interfaces and type aliases.

```
error[E237]: 'hidden_fn' is not public in module 'shapes'
  3 | from shapes import hidden_fn
                         ^
  fix: declare it with 'pub' in that module
```

`from shapes import *` brings in the public names only. A private name used after such an
import is reported here, at the place that uses it. `shapes.hidden_fn` is
[E251](#e251-private-item).

### E238: invalid unwrap context

The `?` operator was used outside a function that returns a result type.
`?` propagates `none` as a `fail`, so the enclosing function must be able
to carry that error. Either change the function to return `T!`, or replace
`?` with `match`/`unwrap_or` for an in-place default.

```
error[E238]: unwrap (?) can only be used in functions that return a result type
  3 | print("got: {value?}")
                  ^^^^^^
  fix: wrap main or the enclosing fn return in T! and propagate, or replace ? with `match`/`unwrap_or` for an in-place default
```

### E239: invalid try context

The `!` operator was used inside a function that does not itself return a result type.

### E240: expected token or unknown struct field

The parser expected a specific token but encountered a different one.

A statement ends at the line end, so a second expression on the same line is
an error rather than a second statement. A call needs its parentheses:

```
error[E240]: expected a line end after `assert` but found identifier
  6 |     assert x == 4
          ^
  fix: to call `assert`, put its arguments in parentheses: `assert(...)`
```

The checker also emits `E240` when a struct constructor names a field the struct
does not declare (`Point has no field 'z'`).

### E241: unexpected end of file or duplicate struct field

The parser reached the end of the file before a required token or block terminator appeared.
The checker also emits `E241` when a struct constructor sets the same named field more than once.

### E242: invalid syntax or missing struct field

The parser encountered a token sequence that does not form a valid expression,
pattern, or declaration. A bare name alone as a statement, such as `x` on its
own line, is reported here too, because it has no effect. So is `ref` ahead of a
parameter's name: lists, maps, sets and structs are shared with the caller without it.

It also reports input nested past the parser's limits: expressions, types or
patterns more than 256 levels deep, an expression tree deeper than 25,000
levels (a chain of 25,000 operators or about 8,000 calls), or blocks nested
more than 1,000 deep. See the compiler input limits in `SECURITY.md`.

The checker also emits `E242` when a struct constructor omits a required field
that has no default (`Point: missing field 'y'`).

### E243: lexer error or mixed struct constructor fields

The lexer produced an invalid token: an unterminated string literal, a
stray character that starts no valid token, a bad indentation change, or a
`0x`, `0b` or `0o` prefix with no digits after it.
An escape a string literal does not define is E243 too, at its backslash. The
escapes are `\n`, `\r`, `\t`, `\0`, `\\`, `\"`, `\{` and `\}`. Anything else,
such as `\v` or `\x41`, used to keep its backslash without a word. Write a
control byte with `chr`.

```
error[E243]: unknown escape sequence '\v' in a string literal
  6 |     plain := "a\vb"
                     ^
```

Every lexer error is reported, even one that lands between two otherwise
valid tokens (`1 € + 2`), so an invalid character can never be silently
dropped.

A source file over 16 MiB, or one that is not valid UTF-8, is reported with
this code too. The UTF-8 report gives the byte offset of the first invalid
byte. The checker also emits `E243` when a struct constructor mixes positional
and named fields (`Point: cannot mix positional and named fields`).

### E245: invalid if let / while let pattern

`if let`, `elif let`, and `while let` take a variant or a struct pattern (which
destructures like a match arm) or a bare binding (which unwraps an optional
subject).
Anything else (a literal pattern, or a bare binding against a non-optional) is
rejected.

```
error[E245]: if let with a bare binding needs an optional subject, got Int
```

### E246: import of an undeclared name

A `from` import must name something its source module actually declares
at the top level. Without this check, a wrong module name in an import
compiles clean and dies much later as a silent unknown call in the backend.

The caret points at the undeclared name, wherever it sits in the list. A type that the
module only uses, and another module declares, counts as undeclared: import it from the
module that declares it. `alias.Name` finds only what the module behind the alias declares
(E202 for a type or an interface), and an import in the same file has to introduce the
alias.

```
error[E246]: 'imaginary_helper' is not declared by module 'helper'
  1 | from helper import imaginary_helper, real_helper
                         ^
```

### E247: cannot find module

An `import` or `from ... import` names a module whose file cannot be
found. Standard-library modules are imported with the `std.` prefix
(`import std.fs as fs`, not `import fs`); local modules resolve
relative to the importing file. When a project has a `pith.toml`, direct
package dependencies resolve through `pith.lock` and `.pith/vendor/` or
the package cache (see [docs/packages.md](packages.md)): a missing lockfile
or uncached dependency triggers `E247` with a hint to run
`pith package lock` / `pith package fetch`, and importing a transitive
dependency not declared in the current package's own `pith.toml` also
fails with `E247`.

When the directory of a package in `[overrides]` does not exist, the message
names the override and the directory.

```
error[E247]: cannot find module 'fs'
  1 | import fs
             ^
```

### E248: a value shared with another task

A spawned task runs concurrently with the scope that spawned it, on a pool of
OS threads. Reference counts are atomic, but a list, map, or set is an
unsynchronized buffer behind a handle, so passing one the current scope still
holds lets both mutate the same buffer. The same holds for a value sent
through a channel: the receiver gets the handle, not a copy, so `send` and
`try_send` are checked like a spawn's arguments. A tuple, an optional or an
enum payload holding a collection counts as the collection.

A value may cross only when nothing else holds what it holds:

- A value built in the call is fresh when what it is built from is: a
  literal, a struct (call-syntax `Box(items: xs)` or brace-syntax `Foo{...}`,
  including omitted struct field defaults) or an enum variant built from fresh
  parts, or the result of a function whose result holds no buffer of its
  arguments, of a global or of anything the checker cannot follow.
  `Box(items: xs)` holds `xs`, and so does the result of a function that
  returns its parameter or builds a struct around it. Initializing a `frozen`
  field from a local buffer and then handing the struct (or buffer) to `spawn`
  or `ch.send` while the local stays reachable is refused as well. A copy is
  fresh as far as it copies: `.copy()` (or `copy_list`) of a `List[Int]` is
  fresh, while a copy of a `List[List[Int]]` shares the inner lists.
- A function that stores a value in an argument and also returns it returns a
  part of that argument. If `shelf.get(name)` makes a list, stores it in `shelf`
  and returns it, then `rows := shelf.get(name)` followed by `spawn count(rows)`
  is refused as long as the scope uses `shelf`. The same applies to a value that
  the function stores in two arguments, and to a value that a closure in the
  argument uses. Hand over a copy.
- A store into a part of a value counts for everything that the value was built with.
  After `rack := Rack(shelf)`, `rack.shelf.rows = rows` puts `rows` into `shelf`, and
  so does a function or a method that does this with its argument. `shelf` can't
  cross then while the scope uses `rows`. An element of a list and a value of a map
  are parts too. The checker doesn't know in which field of `rack` a value is, so
  `rack.lists.push(rows)` counts for `shelf` as well if `shelf` has room for a list
  of that type. A closure counts the same way: if `hooks.steps` is the list in a
  `threadlocal`, a function that stores `fn() => count(rows)` in `hooks.steps` keeps
  `rows` there. Store a copy.
- A call that puts one value in two parts of its argument ties those parts together.
  If `split(rows, Halves(small, large))` pushes the same row into both lists, `small`
  can't cross while the scope uses `large`. The checker doesn't follow which row goes
  where, so `small` can't cross either if `split` pushes each row into only one of the
  lists. Push `row.copy()`. If the scope doesn't use `large` again, `small` can cross,
  unless something in `large` has a `drop` that uses the row.
- A store counts under every name. After `all := stash` with a `threadlocal` named
  `stash`, `all.push(rows)` puts `rows` into `stash`, so `rows` can't cross after a
  call to a function that does this. The same goes for a list that a function value
  returns or that a task gives, because the checker can't tell who else has it. The
  parameter of a closure stands for what the closure is called with:
  `shelves.map(put)` stores into the shelves if `put` stores into its parameter.
- An error is a part of the result as well. If `check(rows)` can fail with a
  struct that holds `rows`, its result shares `rows` with the scope. The same
  applies to a function that passes the error on with `!`, and to a closure. Let
  the function fail with a copy.
- `map`, `filter` and `reduce` pass each element to the function they get. If
  `start` spawns a task with its parameter, `lists.map(start)` hands over every
  list in `lists`. The scope can't use `lists` after that, and no list can be in
  it twice. `map(lists, start)` is judged like `lists.map(start)`. The function
  for `filter` can't hand over an element, because the result still has it. What
  `map` returns is fresh if its function returns a fresh value. So
  `lists.map(fn(rows: List[Int]) => rows.copy()).map(start)` is accepted while
  the scope still uses `lists`.
- A local is moved when the scope does not use it again and nothing else
  holds it: no other local, field or closure, and no loop or closure around
  the handoff that the local was declared outside of, since that hands the
  same buffer over once per pass. A use in another branch of the same `if` or
  `match`, or after a `return` that follows the handoff, does not count; a
  use in a closure, a `defer` or an `errdefer` does, wherever it is written.
- A closure that a function returns holds what the function captured in it. After
  `size := sizer(rows)`, where `sizer` returns `fn() => rows.len()`, each later use
  of `size` counts as a use of `rows`. So does the end of the scope if a value that
  only the closure still has uses `rows` in its `drop`. A closure that isn't used
  after the handoff doesn't count, and neither does one that captured a copy or
  `n := rows.len()`. If a function stores the closure in a `threadlocal`, `rows`
  can't cross at all, and that includes a function that the scope passes to `map`,
  `filter` or `reduce`.
- A parameter can be moved the same way. The function then keeps what it is
  handed, and each call to it is judged as a handoff of its argument.
- A part of a value can't cross by itself if the value's `drop` uses it. That
  `drop` runs when the last reference goes away, which can be while the other
  task uses the part. If the `drop` of `Batch` clears `lines`, then `lines :=
  batch.lines` followed by `spawn count(lines)` is refused. Hand over `batch`,
  or a copy of the list. A field that the `drop` doesn't use can cross, and so
  can a part of a value that is gone by then, as in `lines :=
  make_batch().lines`. A task can't return such a part of an argument that the
  scope still has. For a `frozen` field, a `drop` that only reads the part
  doesn't count, unless something else changes the part.
- A `drop` can't hand over or store a part of its value that can still be changed. It
  can't send the part, start a task with it, or store it under a lock, in a
  `threadlocal`, in a `frozen` field or in another part of the value. Other code can
  have that part too, and the source doesn't show when the `drop` runs. For the same
  reason, it can't store a `threadlocal` in a part of its value, or one value in two
  parts. A copy, a new value, a `String` and a part that is already `frozen` can go.
  So can a part that the `drop` takes out of the value's own guard. A closure is
  checked where it captures something, so the `drop` can hand it over. [Hand something
  over in a `drop`](ownership.md#hand-something-over-in-a-drop) has two examples.
- The name of a `for` loop, or one of several names in a pattern, can be moved
  if the value it comes from can't hold one buffer twice. `twice(job)`, which
  returns `[job, job]`, can, so a loop over it can't send each element. A
  list of jobs that share one `parts` list can too. The checker reads this from
  the function that builds the value. It assumes that a function which copies
  elements of its argument into a new list can add one twice, and that a
  `next()` which returns something out of its iterator can return it again.
  This includes a field that it then replaces and an element that it takes out
  with `pop()`.
- A name that is stored more than once adds another value each time if it gets
  a new one in between, as in `out.push(part)` and then `part = []`. This has to
  happen on every path from one store to the next, in a loop as well. A value
  that something else has, as in `part = out[0]`, isn't new.

A spawn evaluates its arguments, method receiver, and indirect callee in the
calling task before starting the new task. Expressions that build a fresh value
or read a scalar in the caller, such as `spawn total(xs.copy())`,
`spawn total(copy_list(xs))`, or `spawn show(f())`, finish before the task runs.
If an argument expression returns a buffer shared with a local this scope still
uses (such as `spawn total(same(xs))`), or hands a closure capturing mutable
state to the new task (such as `spawn run_cb(f)`), E248 still refuses it.
In-place builtins such as `sha256_blocks` and `sha512_blocks` change their first
`List[Int]` argument.

A field path or an element (`acct.inbox`, `xs[0]`) is judged by its type, since
the value that holds it still does.

An interface value can hold any type that implements its interface, so a held
one is refused when any implementing type reaches a collection outside a
`guard` block, even if the value at hand holds a type that does not. The
message names the type and field (`Bag.items`). A conversion written in the
call (`spawn work(Sq(s: 2))`) is fresh and allowed.

`std.bytes.ByteBuffer`, `ByteArray` and `std.c.Buffer` count as collections under
this rule. The buffers of `std.bytes` can't be converted to an interface value
(such as `io.BytesWriter`), because that would hide the buffer from these checks
(`E248`). Use `io.memory_writer()` when an in-memory `BytesWriter` needs to cross
tasks or become an interface value, since its buffer sits behind a lock.

These rules apply in a program that spawns, as E309 defines it. That includes
a program whose only spawn is in a function it reaches through a function
value (`f := lib.launch`, then `f(xs)`).

```
error[E248]: a spawned task cannot take this value: it shares a buffer with 'data', which this scope uses again, and both tasks would reach it
  6 |     t := spawn worker(data)
                            ^
  fix: hand over a value nothing else holds: build it in the call, or move a local the scope does not use again
```

A module global is refused too, and the message names it. The whole program
holds a global, so a task handed one shares its buffer with every other task
that reads it. A task can read the global itself without taking it as an
argument. Keep a global that tasks write in a `guard` block
(docs/concurrency.md).

```
error[E248]: a spawned task cannot take the module global 'items', a list every task can reach; both would mutate the same buffer
  10 |     t := spawn total(items)
                            ^
  fix: let the task read the global itself, and keep a global that tasks write in a `guard` block
```

A struct argument is refused the same way when one of its fields reaches a
list, a map or a set outside a `guard` block, directly or through a nested
struct, an optional, a tuple or an enum payload. Move the field into a
`guard` block, build the struct from fresh parts in the call, or move a
local holding it, so the other task holds the only reference.

```
error[E248]: a spawned task cannot take this Account: its field 'inbox.messages' is a collection outside a `guard` block, and both threads would reach the same buffer
  16 |     t := spawn count(acct)
                            ^
  fix: move the field into a `guard` block, or hand the task its own copy
```

A struct is also refused when one of its fields holds a counted value and
some code reassigns that field. A counted value is a string, bytes, a struct,
an optional, a tuple, a function value, an interface value, an enum with a
payload, or a handle such as a `Channel`, a `Mutex` or a `Task`, and the field
holds it as one pointer. A task that assigns the field releases the old value
while another task reading the field may be taking its own count on it, which
frees the value twice or reads freed memory. Any field can be assigned, so the
checker looks at whether some code does.

- A field is settled when no code anywhere in the program assigns it after
  its struct is built: no `x.f = v`, `x.f += v` or `self.f = v`, in any
  module. The receiver's type decides, so a write through any value of the
  struct counts, and a write through one instance of a generic struct counts
  for every instance. A settled field keeps the value it was built with, and
  any task may read it, as with a `frozen` field.
- A field in a `guard` block is reached under its lock and does not count.
- A `weak` field does not count. Its load and its store each run as one
  step, under the runtime's weak lock once another task can reach the
  struct, so a read never sees a target the store is freeing.
- A field holding a number, a `Bool` or a tag-only enum does not count. Two
  tasks writing one race on the value, which is a logic error, but no memory
  is freed.

The walk is the one used for collections: struct fields, optional and
collection elements, tuple elements, enum payloads, and every type that
implements an interface value's interface. The message names the field path
and the first assignment the program makes to that field.

```
error[E248]: a spawned task cannot take this Holder: its field 'name' is reassigned at app.pith:9, and a write while the other task reads it frees the value being read
  17 |     a := spawn writer(app.holder, 10)
                             ^
  fix: move 'name' into a `guard` block, stop reassigning it once the value is built, or hand over a copy built in the call
```

A lock taken by hand, with `lock()` and `unlock()` or a `compare_set` spin,
does not count, since the checker cannot see which fields it covers. Put the
field in a `guard` block.

A closure captures each value it uses by handle, so the same rule applies to
what a closure captures when the closure can run on another task. The
checker follows every function value through the whole program. A closure
reaches another task when it is a spawn's argument or callee, a sent value, a
value a module global holds in a program that spawns, a field of a struct
that crosses to a task, or a capture of another closure that does, or when it
flows into a parameter, a field, a local or a function result that reaches
one of those. That flow tracking also follows closures through `pub fn` impl
methods, inherited interface default methods, generic struct wrapping, aliased
closure containers, enum payloads, tail match arms, and higher-order builtin
callbacks. Such a closure may not capture a collection, or a struct that
reaches one outside a `guard` block or reaches a counted field some code
reassigns. A closure a spawned function returns was made on that task and
runs on the one that awaits it, so it is judged the same way. A closure made
in a generic function is judged by the types its captures take in each
specialization the program uses. A closure that stays on the task that made
it, such as one passed to `map`, may capture anything. The message names the
capture and the path to the task.

A closure that is stored in a list, a map or a set reaches every task that the
container reaches. The container needs no name: after
`hooks.get_or_insert("a", []).push(job)`, `job` is in `hooks`. The same applies
to a container that comes from a function, an `if`, a `match` or a tuple, and to
a global of another module. If the checker can't tell where the container comes
from, the closure counts as one that reaches a task. All calls of a function
count as one. If `same(xs)` returns `xs` and one of its results goes to a task,
a closure that is pushed to any other result of `same` counts as well.

When a value of a struct type reaches a task, the closures in the fields of
that type count as reaching it too. A struct literal is left out if its value
stays with the function that makes it. The check follows the value through
locals, list, map, set and tuple literals, other struct literals, parameters,
and the callers of a function that returns it. A program can have a global
`Hook` and a local `Hook(fn() => tags)`. Any other use of the value, such as
in a closure, in a `match` or as the argument of a function value, counts as a
way to a task. So does a closure that is assigned to a field later.

```
error[E248]: a closure that reaches another task cannot capture 'seen' (a list), which the scope that made the closure still holds; the closure reaches the task through parameter 'handler' of 'get', then parameter 'handler' of 'handle', then ... a spawn at std/web.pith:758
  9 |         seen.push(req.path)
              ^
  fix: build the value inside the closure, hand the task a copy, or keep it in a `guard` block
```

Request handlers are the usual case: `std.web`, `std.net.http`,
`std.net.http2` and `std.net.grpc` run a handler on the task serving each
connection. Keep state the handler changes in a `guard` block, and state it
only reads in a `frozen` field. A builder that sets a field after building the
struct unsettles the field too, so build the struct with every field in the
constructor call, as `std.net.http`'s `Client.copy_with` does.

### E249: weak field must be an optional struct

```
error[E249]: weak field 'parent' must be an optional struct type (T?)
```

A `weak` field points at a struct without keeping it alive, so it must be able
to read back as "gone" once the target is reclaimed. That means it has to be
an optional struct type, `T?`. `weak parent: Node` is rejected; write
`weak parent: Node?`. A weak field is for breaking reference cycles (a
parent/child back pointer, a doubly-linked list's back link); see
docs/ownership.md.

### E250: builtin type name

A struct, an enum, an interface or a type alias cannot have the name of a builtin type
(`Channel`, `Task`, `List`, `Map`, `Mutex`, `WaitGroup`, `Semaphore`, `AtomicInt`, or a
primitive like `Int`). Every module looks these types up by name, so an imported module that
uses its own `Channel[T]` or `Mutex()` would get the program's type. Rename the type.

```
error[E250]: 'Channel' is a builtin type name and cannot be used as a struct name
  1 | struct Channel:
             ^
```

A function may have such a name. It then hides the builtin in its own module and where it is
imported.

### E251: private item

A name that a module declares without `pub` belongs to that module. `mod.name` reaches only
its public functions, globals, structs, enums, interfaces and type aliases. The same is
true of an import with an alias (`import shapes as s`). A `from` import of a private name
is [E237](#e237-imported-name-is-not-public).

The same code refuses to read, assign or construct a struct field declared
without `pub` outside the module that declared the struct. A program cannot
read the address in `buffer.start` of a `ByteBuffer`, or make a buffer from an
address of its own.

Mark the declaration or field `pub` if it is meant to be part of the module's
surface, or call the public entry point that wraps it.

```
error[E251]: 'frame_message' is not public in module 'grpc'
 11 |     framed := grpc.frame_message(bytes.from_string_utf8("hi"))
                                                                    ^
```

### E252: this file has no main function

`pith build` and `pith run` make an executable, and an executable needs an
entry point. A file without a top-level `fn main` is a library: it can be
imported, checked and linted, but not built on its own. Before this check, the
build went on to the system linker, which answered with an
undefined-reference dump instead of a diagnosis.

```
error[E252]: this file has no main function
  fix: `pith build` and `pith run` make an executable. a module without main can be imported, checked and linted, but not built on its own
```

### E253: catch block must leave

The block form of `catch` runs on the error path and produces no value, so
falling out of its end would leave the surrounding binding with nothing.
End the block with `return`, `fail`, `continue` or `break`.

```
error[E253]: a catch block must end with return, fail, continue or break; it produces no value for the surrounding expression
```

### E254: unhashable set element or map key

A `Set` element or a `Map` key must be hashable and deeply immutable. Supported key
types are integers (including sized integers and `Pointer`), `Bool`, payload-free enums,
`String`, `Bytes`, and deeply immutable structs or payload-carrying enums with
`@derive(Eq, Hash)`. Mutable structs, structs containing `Float`, `List`, `Map`, `Set`,
`weak` fields, or `guard` locks, plain structs without `@derive(Eq, Hash)`, tuples,
optionals, and collections are rejected wherever the type is formed: a written
annotation, an inferred literal, an empty literal's first typed store, or a generic
instantiation. Store `List[T?]` instead of `Set[T?]`, add `@derive(Eq, Hash)` to an
immutable struct or enum key, or use `SortedMap` / `OrderedMap` from `std.collections`.
An optional map value stays legal; only the key is hashed.

```
error[E254]: an optional cannot be a set element type; store List[T?] or key by the payload instead
error[E254]: a struct cannot be a map key type: struct Point does not derive Hash; add @derive(Eq, Hash) to struct Point
```

### E260: invalid defer or errdefer

`defer` and `errdefer` appear outside a function, or the deferred statement is
not a plain side effect. A deferred statement may not return, `fail`, `break`,
`continue`, use `!` or `?`, bind a name, or nest another defer. Move the
control flow into a helper and defer the call to it. `errdefer` also
requires a function that returns a result (`T!`), since otherwise there is no
error case for it to run on.

```
error[E260]: errdefer is only meaningful in a function returning a result (`T!`)
  fix: use `defer` for cleanup that must always run, or give the function a `T!` return type
```

See [defer.md](defer.md) for the full ordering rules.

### E261: invalid weak binding

A `weak` binding broke one of its restrictions. A weak binding cannot be `mut`,
cannot carry a type annotation (it takes its type from its value), must hold a
struct value, cannot be declared inside a closure, and cannot reuse a name
already bound in the same function.

```
error[E261]: a weak binding cannot be 'mut'
```

See [ownership.md](ownership.md) for why each restriction exists.

### E262: generic enum instance cannot be inferred

A payload-free variant of a generic enum carries nothing to infer the type
argument from. It takes them from the place it is stored into, or from the other
side of an `==`. Where neither says them, the value would have no concrete type,
and a later match on it could not be checked. Annotate the binding (`b: Opt[Int] := Opt.Nothing`) or pass explicit
type arguments (`Opt[Int].Nothing`); a constructor with a payload argument
(`Opt.Some(5)`) infers its instance and needs no annotation.

```
error[E262]: cannot infer the type arguments of generic enum 'Opt' from this constructor; annotate the binding
```

### E263: duplicate method across impl blocks

A type has one method of a name, wherever in the program its impl blocks
are. Two of them can't both declare the method by itself, and two interfaces
can't both have it. Remove or rename one of the two.

A type may declare a method by itself and again for an interface, as std.io
does, if both have the same signature: the same types of the parameters and
of the result, the same number of parameters with a default, and no `holding`
clause. The method of the interface is then the one that runs in every call,
also in the calls that the language makes: `next` in a `for` loop, `show` in
an interpolated string, and `drop`. If the signatures differ, the error is at
the second method. Rename the one that the type declares by itself. If that one
is in a module that you can't change, rename the method of the interface.

An impl in another module that adds new method names to a type stays legal.

```
error[E263]: duplicate method 'read' on 'FileStream': another impl block already declares it
error[E263]: duplicate method 'next' on 'Count': the type has one by itself and one for an interface, and their signatures differ
```

### E264: where clause names an undeclared type parameter

A `where` clause put a bound on a name that is not one of the function's
declared type parameters. The clause form and the inline form
(`[T: Display]`) are two spellings of the same bounds, so a clause can
only constrain names the bracket list declares. Declare the parameter,
or fix the spelling.

```
error[E264]: where clause names 'U', which is not a type parameter of 'f'
```

### E265: generic method reuses its owner's type parameter name

A method of a generic type declared a type parameter with the same name as
one of the type's own. The two lists compose by name (the type's parameters
are fixed by the receiver's instance, the method's by the call), so a
method parameter spelled `T` on a `Box[T]` would resolve to the box's `T`
everywhere it is written, never to the call's type. Give the method's
parameter a name of its own.

The code used to refuse every generic method on a generic type. That shape
is supported now (docs/generics.md), and only the name clash is reported.

```
error[E265]: generic method 'describe' on generic type 'Box' reuses its owner's type parameter name 'T'; a method's own type parameters need names of their own
```

### E266: retired

E266 refused a function that read a module global and then bound a local of the
same name. A local now has its name in its own block only, so both can be used.
The linter mentions such a local as
[E308](#e308-binding-shadows-a-module-global-warning).

### E267: a generic that never stops

The compiler checks and compiles a generic once for each set of types that the program uses
it with, and the number of sets is not limited. A generic that asks for itself at a larger
type each time would need an endless number of them: if `fn grow[T](x: T)` calls
`grow([x])`, it asks for `T`, then `List[T]`, then `List[List[T]]`. A struct or an enum does
the same with a field such as `next: Boom[List[T]]?`.

The compiler records which instance asked for which. When one generic has asked for itself
in this way 100 times, each time at a larger type than before, the compiler stops and
reports it once:

```
error[E267]: 'grow' asks for itself at ever larger types, 100 levels deep; the compiler stops there
  1 | fn grow[T](x: T, n: Int) -> Int:
         ^
```

A large type is allowed: a program can use a list that nests 200 deep, or put 200 adapters
around each other.

A whole program can have 50,000 instances, and 8,000,000 characters in the names of their
types. This limit applies to generics that branch: if each of 20 functions uses the next one
at two new types, the last one gets a million types. It also applies to a type that doubles
each time, such as `Boom[(T, T)]`, long before it is 100 levels deep:

```
error[E267]: the program uses its generics at 50001 combinations of types, with 7386125 characters of type names; the compiler stops there, at 'f13'
```

### E268: invalid Drop implementation

`impl Drop for T` asks the compiler to call `T`'s `drop` method from the
destructor it attaches to every `T` it builds, when the last value naming the
struct goes away (see docs/ownership.md, "destructors"). The impl has to be a
shape that destructor can call: `T` must be a struct, declared in the module
the impl is written in. The destructor spells the method symbol from the
declaring module, and an enum, generic or not, releases tagged payloads rather
than fields. A generic struct is allowed: each instance gets its own destructor,
which calls the `drop` checked against that instance's type arguments. The impl
must declare `fn drop()` with no parameters, no return value, and no `holding`
clause (since the runtime hands it the bare pointer from any release site and
reads nothing back), and nothing else beside it.

```
error[E268]: impl Drop for Shape: only a struct can implement Drop
error[E268]: impl Drop for Bag: Drop must be implemented in the module that declares the struct
error[E268]: impl Drop for Slot: drop() takes no parameters
error[E268]: impl Drop for Slot: the impl may only declare drop(), not 'close'
error[E268]: impl Drop for Slot: the impl must declare fn drop()
```

`Drop` is a language-level interface: nothing declares it and nothing imports
it. Put the type's other methods in an `impl T:` block of their own, and have
`drop` call the explicit closer so the two stay idempotent.

### E269: assignment to a captured variable

A closure captures the outer variables it uses by value, when it is created.
An assignment to one inside the closure would change only the closure's copy:
`mut n := 0; c := fn() -> Int: n = n + 1; return n` returned 1 on every call
and `n` never changed. The checker rejects the assignment. Return the new
value from the closure and assign it outside, or keep the state in a struct
field or a collection, whose handle the closure shares with the caller. A
module global is not captured, and a closure can assign its own locals.

```
error[E269]: cannot assign to 'n' inside a closure: a closure captures a copy, so the variable outside would not change
  fix: return the new value from the closure, or keep the state in a struct field or a collection the closure can update
```

### E270: missing return

A function that declares a return type reaches the end of its body on some
path without returning a value. That path used to return a zero: 0 for an
`Int`, `[]` for a list, `none` for an optional, a failed result with no
message for `T!`, and a null struct that crashed on its first field read.
There is no implicit `none` or ok, so `-> T?` and `-> T!` follow the same
rule.

A path returns when it ends in `return` or `fail`, in a call to the builtin
`exit` (a user function, parameter, or local shadowing `exit` is never treated
as diverging), or in a `while true` loop with no `break` for it. An `if` or
`if let` (statement or expression) returns when it has an `else` and every
branch returns or diverges, and a `match` when every arm does. A `match`
that is the last statement of the body returns its value: an inline arm
(`Color.Red => "red"`) returns its expression, and a block arm has to return
on its own. A closure with a block body follows the same rule when it
declares a return type or returns a value on some path. `E270` also checks
specialized generic bodies and inherited interface default methods. `pith lint`
reports the same code as a warning.

```
error[E270]: 'mk' declares a return type, but a path through its body reaches the end without returning a value
  fix: end every path with return or fail
error[E270]: this closure returns a value, but a path through its body reaches the end without returning one
```

### E271: guarded data without its lock

Data declared in a `guard` block can only be read or written with its mutex
held: inside a `locked` block for it, or in a function marked `holding` it.
A read counts, since reading a map while another task inserts into it is as
unsafe as the write. A struct field under `guard pick:` needs `pick` held on
the same value, so `p.next` needs `p.pick`, and the value has to be reached
through a path the checker can compare: a variable, `self`, or a field read
off one. For a sharded guard (`guard m[N]:`), the checker tracks which shard
index is held: indexed access `g[k]` requires holding the matching shard
`locked m[k]:` (matching identifier or integer literal) or all shards, while
unindexed access or calling a `holding m` function requires holding all shards
(via `holding m`, locking every shard `0..N-1`, or the checker-verified
inductive all-shard recursion pattern). A call to a function marked
`holding m` needs `m` held at the call; a path rooted at `self` is read off
the receiver, and one rooted at a parameter off that argument, matching named
arguments by label as well as position so swapped named arguments cannot
bypass the check. A closure body runs when it is called, so the locks held
where it is made do not count inside it. Code outside a function runs at
module init, before any task, and needs no lock; struct field defaults
(including non-`T` defaults on generic structs) run when a struct is
constructed and do not count as module-init code.

```
error[E271]: 'cache' is guarded by cache_mu, which is not held here
  fix: wrap the access in `locked cache_mu:`, or mark the function `holding cache_mu`
error[E271]: 'p.next' is guarded by p.pick, which is not held here
error[E271]: 'evict' must be called holding cache_mu, which is not held here
```

### E272: invalid `locked` or `holding` mutex path

`locked m:` evaluates and saves a retained handle to `m` once on entry and
unlocks that exact handle on every exit, while the checker requires `m` to be
a stable, comparable path to a `Mutex` so static lock tracking stays sound: a
variable, `self`, a field read off one, or a list element indexed by a
variable or a literal. `E272` also rejects a `locked` path starting at a
mutable module global (`locked g.mu:`), indexing through a mutable container
prefix (`locked boxes[0].mu:`), or traversing an intermediate struct field
reassigned anywhere in the program (`locked h.b.mu:`). Inside a `locked` block
(or a function with a `holding` clause), the body may not assign the path, a
part of it, or an index variable in it, or mutate a `List[Mutex]` in place. A
new local may share a name with the path. It is another variable, so the block
still unlocks the mutex it took, and the lock does not cover what the local
names (E271). `E272` is also reported for a `locked` block outside a
function, a `holding` clause whose path is not a `Mutex` or `List[Mutex]`, and
a `holding` clause declared on an interface method or interface impl. A method
named `next` or `show` cannot declare `holding` either, since a `for` loop calls
`next()` and an interpolated string calls `show()` without checking the lock;
take the lock inside the method instead.

An `unlock()` by hand is `E272` unless the same function or closure has called
`lock()` on that mutex before, on every way that leads there. It could release a
lock that a `locked` block in a caller relies on. Each `lock()` allows one
`unlock()`, and a `defer m.unlock()` is that one. The mutex has to be a name or a
field that is never reassigned, since `locks[0]` can be another mutex by then. To
hold every mutex of a list, use `locked locks[i]:` in a function that calls
itself for `i + 1` in the block.

A mutex that guards nothing can be locked in one function and unlocked in
another. The checker can only tell it from the mutex of a guard as long as the
program never uses the mutex of a guard as a value, as `free(store.mu)` or
`Store([], m)` do. A program that does has the rule for every mutex.

```
error[E272]: locked needs a Mutex, got Int
error[E272]: a locked block needs a variable, a field or an indexed element that holds a Mutex
  fix: bind the mutex to a name first: `m := pick_lock()`, then `locked m:`
error[E272]: the body of this locked block changes 'i', so the unlock at its exit could reach a different mutex
  fix: change 'i' outside the locked block
error[E272]: this unlocks 'mu', but not every way here has its own `lock()` in the same function, so it can release a lock that a caller or another task holds
  fix: use `locked mu:` with a block
```

### E273: locking a mutex the block already holds

A `Mutex` is not reentrant. A `locked` block nested inside one that already
holds the same mutex would park the task on itself for good, so the checker
rejects it. The check compares the two paths as written, inside one function
or closure body. It does not follow a call into a function that takes the
same lock.

```
error[E273]: 'm' is already held by an enclosing locked block, and locking it again would deadlock
  fix: remove the inner locked block; the outer one already holds the mutex
```

### E274: a guard block's shape

A module guard block holds only `mut` globals, and none of them may be `pub`,
since another module could not take the mutex. A sharded guard,
`guard m[n]:`, needs a count between 1 and 4,096 inclusive and is only allowed
on module globals. A guard block is not allowed in a generic struct, and a
field inside a guard block cannot be `frozen` (a frozen field is immutable and
needs no lock).

```
error[E274]: a guarded global cannot be pub, since another module could not take its mutex
error[E274]: a guard block holds only `mut` globals
error[E274]: a sharded guard is only allowed on module globals
error[E274]: a guard block is not allowed in a generic struct
error[E274]: field 'x' cannot be both frozen and inside a guard block
```

### E275: a frozen field is changed

A field declared `frozen` is set when its struct is built and never changed
after (see docs/ownership.md, "frozen fields"). Reassigning it, assigning to
one of its elements, or calling a method or in-place builtin that changes it in
place (`push`, `insert`, `remove`, `sha256_blocks`, `sha512_blocks`, and the
like) through a path that runs through it is refused. Build a new struct with
the changed value, or drop `frozen` and keep the field in a `guard` block.

In a program that spawns tasks, a frozen field's value may not be changed
through another name either: a local the value was copied into, a parameter
it was passed as, a value that holds it, or `sha256_blocks`/`sha512_blocks` on
a frozen `List[Int]`. Nor may it be stored into a value a caller handed in,
laundered through a higher-order builtin (`map`, `or_else`, and the like), or
go where the checker cannot follow it, such as a closure's argument.

A function that `map`, `filter`, `reduce` or `or_else` calls is judged as if the scope called it.
`numbers.reduce(page.rows, add)` is refused if `add` pushes to its first argument, and accepted if
`add` returns a new list instead.

A frozen field also cannot hold a value whose `drop` changes one of its parts in place. Another
task can keep reading that part after dropping the struct, so the `drop` can race with the read.
Put the part that `drop` changes inside a `guard` block, or drop `frozen` and guard the field
instead. A `drop` that only reads its parts, or only changes a guarded field, is allowed in a
frozen field.

```
error[E275]: 'rows' is frozen, and its value is changed in place through another name, while another task may be reading it
  13 |     xs.push("main")
           ^
  fix: change a copy, or move the field into a `guard` block
```

```
error[E275]: 'routes' is frozen, so it cannot be changed in place
  8 |     r.routes.push("/admin")
          ^
  fix: build a new value with the change, or drop `frozen` and keep the field in a guard block
```

### E276: a guarded value leaves its lock

A guarded field or global holding a collection, or a struct that reaches one
outside a guard block, is reached safely only while its mutex is held. Inside
`locked`, its value may not be stored in a variable declared outside the
block, returned from the block, or captured by a closure made in the block.
Each of these keeps a handle to the buffer after the lock is released. A
closure with a name may capture one if the block does nothing with the closure
but call it, and it returns a number, a `Bool`, a `String` or nothing.

A closure that a function makes is judged the same way when it leaves the block, or when a
`threadlocal` gets it. With `fn sizer(rows: List[String]) -> fn() -> Int`,
`return sizer(self.items)` is refused if the closure uses `rows`. It is accepted if the closure
uses only `n := rows.len()`, and so is `return sizer(self.items.copy())`. A closure that is stored
in a guarded value may leave the block, alone or in a copy of the struct around it. What it
captures is judged where it is stored.

It also may not be stored into a container that outlives the block. That is
a list, map, set or struct reached through a local declared outside the
block, a parameter, `self` or a global: `out.push(items)`, `m.insert(k,
items)`, `box.f = items`, and the same with the value wrapped in a tuple, a
struct or an optional. A call is judged by the callee's summary, which the
sharing pass computes for each function over the whole program, so generic
functions and interface methods are followed. Passing a guarded
value to a function that stores the parameter into another argument that
outlives the block, or lets the parameter escape (into a global or code the
checker cannot follow), is refused. So is passing it to a
function value or a method on a type the checker cannot name, which may keep
it. A call that only reads its argument keeps nothing and stays allowed:
`len`, iteration, indexing, and a function that reads the list and returns a
count.

A container stays in the block if the block makes it: a literal, a copy, the
result of `map`, or a list that a called function builds. The value of a
`threadlocal` and the result of a function value can be reached after the
block, and so can a struct around either of them, so a guarded value can't be
stored there. The same applies to a second name. If `stash` is a
`threadlocal`, `rows.push(items)` is refused after `rows := stash`.

```
error[E276]: this value holds the guarded global 'items', and 'keep' stores it in an argument that outlives the block, so the buffer is reached after the lock is released
  22 |         keep(out, ident(items))
                         ^
  fix: copy what is needed inside the block
```

`map`, `filter` and `reduce` pass each element to the function they get, which is judged like a call
of that function in the block. `all.map(fn(rows: List[String]) => shelf.put(rows))` is refused if
`put` stores its argument in `shelf`. `all.map(size)` is accepted if `size` returns `rows.len()`.
Storing elements into a local list inside the callback and letting that local leave the block,
whether directly or through a closure, is refused as well. A parameter that is a function is
refused, because the checker doesn't know what it keeps.

A value stored under the lock can't be a part of something whose `drop` uses it
either, since that `drop` runs without the lock. Store a copy.

A name bound inside the block to a guarded value is guarded too, for the rest
of the block: a local bound to it (`list := self.idle[key]`), a loop variable
over it, an `if let` or `while let` binding of it, the result of a builtin
accessor on it (`get`, `first`, `last`, `unwrap`, `unwrap_or`, `expect`,
`value`, `values`), and the result of a function that returns one of its
parameters when a guarded value is passed in. A value that holds a guarded
buffer some other way, such as a struct a call builds around it, may not
leave the block either. Storing such a value back under the same guard
(`rooms[name] = room`) is not an escape. A copy (`list.copy()`, `list.slice(0,
list.len())`, or `copy_list` of a list whose elements hold no buffer) is a
new buffer and may leave.

A block that moves the value out and gives the field a new one, `out =
self.items` then `self.items = []`, is a take and is allowed, since the guard
no longer reaches the old buffer. So is reading an element and removing it
in the same block (`v = xs[k]` then `xs.remove(k)`), and `take` on a guarded
map. Something that can fail, such as a call or an index, may run between the
read and the new value while only local variables of the function have the old
value. An error ends the function, and then only the guard still has it. So
`taken := self.items`, `n := size(taken)`, `self.items = []` is fine, and two
elements can be swapped. If something can fail after it, the block can't give the
old value to anything that outlives the function before the new value is in
place: a global, a closure, a `defer`, or a function that stores it. It can't put
a value from elsewhere into the old one there either, because the guard would
have that value too. A `return`, `fail`, `!`, `?`, `break` or `continue` that
leaves the block has to come after the new value. So does a call of a function
value, an interface method or a `holding` function, which can change what the
lock guards. The path also has to name the same place both times: with
`rows := lists[i]`, `i` can't change before `lists[i] = []`, and no function may
get `lists`, since it could reorder it.
Those `take` and read-plus-remove exemptions do not apply if the container is
mutated or reordered between the read and `remove(k)`, if the read runs inside a
loop with replacement outside, or if the guard aliases another buffer or holds
internal duplicates. Guarded values are also tracked through
higher-order builtins (`map`, `or_else`, and the like) and brace-syntax struct
literals (`Foo{...}`), so neither can move a guarded buffer out of its lock. A
value that never changes after it is built belongs in a `frozen` field instead
of a guard.

Each shard of a guard such as `shard[4]` is a lock of its own. `rows[0] = rows[1]` would put
one list under two locks, so it is refused even while both shards are held. A copy is fine, and
so is a swap through a local when the indexes are numbers. A loop that stores one value under
`shard[k]`, with another `k` on each pass, is refused as well.

A name made inside a `locked` block keeps its value until the function returns, after the
unlock. If a value that is made there runs a `drop`, that `drop` can't use what the lock guards:

```pith no-check
struct Batch:
    rows: List[String]

impl Drop for Batch:
    fn drop():
        print("{self.rows.len()} rows")

fn step(cache: Cache) -> Int:
    locked cache.mu:
        batch := Batch(cache.items)
        return batch.rows.len()
```

```
error[E276]: 'batch' keeps its value until the function returns, after the lock is released, and the `drop` of that value uses the guarded field 'items'
  10 |         batch := Batch(cache.items)
                        ^
  fix: make the value in a function of its own, mark this function `holding` the lock, or give the value a copy
```

A function of its own drops the value when it returns, while the caller still has the lock. A
value without a name, as in `Batch(cache.items).rows.len()`, is dropped inside the block. A
`drop` that uses only other fields of the value is allowed. The types of an interface value and
of a closure don't tell what is inside, so the checker looks at the functions that made the
value: `size := sizer(Batch(cache.items))` is refused when the closure that `sizer` returns
keeps the batch.

A value stored into a guarded collection is reached under the lock from then
on, so nothing outside the lock may still hold it. It must be fresh or a
moved local, as for a value handed to another task (see E248): built in the
call, or a local the scope does not use again after the store. A parameter
stored this way makes each call judge its argument the same way, so a pool's
`release(conn)` refuses a caller that keeps using `conn`. A guarded field set
when its struct is built, and a guarded global's initializer, are judged as
stores. A value read under the same guard may be stored back. A guard that
holds such a value may then hold one buffer twice, so a value taken out of it
is not counted as fresh.

A struct, a list or a map that the block makes around a guarded value reaches it
as well: after `rack := Rack(shelf)` with a guarded `shelf`, `rack.shelf.rows =
rows` is judged like `shelf.rows = rows`. So is a store by way of an expression or a
closure, such as `(if full: spare else: shelf).rows.push(row)` or `[shelf].map(put)`.

A function that the block calls is judged by everything that it stores in a
guarded argument. That includes what it doesn't get from the block: the value of a
`threadlocal`, or the result of a function value. The error is at the call. Store
a copy in the function.

```
error[E276]: 'cache' is guarded, and this stores a value that shares a buffer with 'v', which this scope uses again, so the buffer is reached outside the lock
  16 |         cache.push(v)
                          ^
  fix: store a copy, or build the value inside the block
```

The same applies to a guarded struct, optional, tuple or enum whose fields
reach a counted field that some code reassigns (see E248). A task that writes
that field under the lock frees the value the copy outside the block still
reads.

```
error[E276]: 'item' is guarded, and this stores its value where it outlives the block, and its field 'name' is reassigned at app.pith:13, so a write under the lock frees the value read after the block
  19 |         out = b.item
                       ^
  fix: copy what is needed inside the block, move 'name' into a `guard` block, or stop reassigning it once the value is built
```

```
error[E276]: 'messages' is guarded, and this returns its value out of the block, so the buffer is reached after the lock is released
  11 |         return inbox.messages
                      ^
  fix: copy what is needed inside the block, or declare the field `frozen` outside the guard block if it is never changed
```

---

## Lint warnings and later checker errors (E3xx)

`E300` to `E308` and `E310` to `E312` are lint warnings reported by `pith lint`.
`pith lint` exits non-zero when any warning is reported, though warnings do not
block `pith build` or `pith run`. `E309` and `E313` to `E332` are hard checker
errors emitted during `pith check` / `build` / `run` / `test` (`E309` is also
reported by `pith lint`).

### E300: snake_case required (warning)

Function names, variable names, and method names must use `snake_case`. A
function in an `extern` block keeps the name that its C library gave it.

```
warning[E300]: function name 'GetUser' should be snake_case
  1 | fn GetUser():
       ^^^^^^^
```

### E301: PascalCase required (warning)

Type names (structs, enums, interfaces, type aliases) must use `PascalCase`.

```
warning[E301]: struct name 'my_point' should be PascalCase
  1 | struct my_point:
            ^^^^^^^^
```

### E304: missing doc comment (warning)

A public function or method has no doc comment. Every `pub fn` should have a
`#` comment on the line directly above it explaining its purpose. There is no
`///` form; it is a parse error.

```
warning[E304]: public function 'serve' is missing a doc comment
  5 | pub fn serve():
            ^^^^^
```

### E306: strong reference cycle (warning)

A struct holds a strong reference back to itself, directly (`next: Node?`),
through a chain of fields across structs in the same module or imported modules
(including through generic struct instantiations, collections, tuples, results,
enums, and interface value implementers), or through a closure stored on the
struct that strongly captures the struct or an owning parent. A cycle of strong
references keeps its own count above zero, so reference counting never reclaims
it (see [ownership.md](ownership.md)).

For struct fields, the warning appears at a field that names a struct directly
or as an optional, since only those fields can be marked `weak`. A `weak` field
is not an edge, and neither is a function-typed field on its own. A cycle made
only of collection fields, such as a tree's `children: List[Entry]`, is not
reported because a collection cannot be weak and a tree closes a loop only if a
node is placed inside its own descendants. A parent pointer back up that tree
(`parent: Entry?`) is reported.

```
warning[E306]: struct 'Node' holds a strong reference to itself through field 'next'; a cycle of strong references is never reclaimed
  3 |     next: Node?
          ^
  fix: mark the back edge with `weak` (`weak next: ...`), see docs/ownership.md
```

For closures stored into a struct field or a struct's collection field, E306
fires when the closure strongly captures the same struct binding or an owning
struct whose fields reach the target struct.

```
warning[E306]: closure stored on 'Stream' captures 'self' strongly; a reference cycle between a struct and its closure is never reclaimed
  7 |         self.on_data = fn(n: Int) => self.total + n
              ^
  fix: bind a weak reference before the closure (`weak w := self`) and capture `w` instead, see docs/ownership.md
```

Break a closure cycle by binding a `weak` local before the closure and
capturing that weak local instead:

```pith
struct Stream:
    total: Int
    mut on_data: fn(Int) -> Int

impl Stream:
    fn attach():
        weak w := self
        self.on_data = fn(n: Int):
            if let s = w:
                return s.total + n
            return 0
```

### E307: resource never closed (warning)

A local binding holds a resource its caller owns and nothing in the function
closes it. Reference counting reclaims the handle's memory but not the registry
slot behind it, so the slot is held until the process exits with no other
diagnostic. Pair the build with a `defer` close (see [defer.md](defer.md)), or
close it explicitly.

The rule does not fire for a value whose type implements `Drop`
(docs/ownership.md, "destructors"): its destructor gives the resource back when
the last value naming it goes away, so a value left to the end of its scope is
not a leak. The `std.net.tls` config builders are on the constructor list and
stay quiet for that reason. The parser scopes (`json.open_scope()`,
`toml.open_scope()`, `yaml.open_scope()`) have no destructor: a scope opened and
never closed holds every node parsed after it, so the rule reports one, with
`defer json.close_scope(scope)` as the fix. A std type that later implements
`Drop` goes quiet without a change to the list.

The rule is deliberately narrow, because a false positive on a resource that is
closed elsewhere is worse than no rule. It reports only when every later mention
of the name is the receiver of a method that is not a closer. Passing the value
as an argument, returning it, assigning it, storing it, reading a field off it,
or capturing it in a lambda all silence the rule, since each of those can hand
the resource to something the linter cannot see. It also follows `!` and a
chain of builder methods back to the constructor, so
`tls.client_config()!.with_alpn(["h2"])` is recognized.

The constructor list is short on purpose. An entry has to be a call whose result
the caller owns, on a type with no method that consumes the receiver instead of
closing it, and a type with a destructor needs no entry at all. The survey
behind the list is in [destructors_roadmap.md](destructors_roadmap.md).

The message names the constructor and the closer to defer:

```
warning[E307]: 'scope' is built by json.open_scope() and never closed; the resource behind the handle is not reclaimed when the binding goes out of scope
  4 |     scope := json.open_scope()
                                   ^
  fix: close it on every exit -- `defer json.close_scope(scope)` next to the build; see docs/destructors_roadmap.md
```

### E308: binding shadows a module global (warning)

A local, a parameter or a `match` / `if let` payload is spelled like one of the
module's globals. From the binding to the end of its block, the name means the
binding. The rest of the function still reaches the global. A `for` variable
is exempt.

That is legal and sometimes deliberate, which is why it is a warning. It is
worth a look anyway: a reader cannot tell a function that means to read the
global from one that means to hold its own value, and the two are one rename
apart.

```
warning[E308]: binding 'items' shadows the module global declared on line 1; code that sees the binding cannot reach the global
  4 |     mut items: List[Int] := [7, 8, 9]
          ^
  fix: rename the binding, or drop the global if the binding is what you meant
```

### E309: an unguarded shared global in a program that spawns

A `mut` module global that holds a list, a map, a set or a struct is one buffer
every task can reach, and two tasks writing it at once corrupt it. A `mut`
global of another counted type (a string, bytes, an optional, a tuple, a
function value, an enum with a payload) is one pointer, and a write releases
the old value while another task may be reading it. In a program that spawns
tasks, `pith check`, `build`, `run` and `test` refuse each such global that is
written after module init and is neither declared in a `guard` block nor
`threadlocal`, and `pith lint` reports it as well. The error names one spawn
the program reaches. A `Mutex`, `AtomicInt`, `WaitGroup`, `Semaphore`,
`Channel` or `Task` global synchronizes itself, so for one of those only an
assignment of a new handle counts as a write.

A global, `mut` or not, is also refused when its value reaches a counted field
that some code reassigns (see E248): every task can reach the global, and the
write frees the value another task reads.

A global holding a list, a map, a set or a struct that reaches one, `mut` or
not, may not be changed in place through any name either: not directly
(`items.push(x)` on a global that is not `mut`), not through a local it was
copied into, not through a handle a function or a task returns, and not by a
function it is passed to. Nor may its buffer be stored into a value a caller
handed in, or go where the checker cannot follow it. A global that is only
read needs no lock.

```
error[E309]: 'names' is a module global every task can reach, and its buffer is changed in place at app.pith:19, in a program that spawns tasks
  6 | names: List[String] := []
                             ^
  fix: declare it in a `guard` block, mark it `threadlocal`, or change a copy
```

The rule covers the whole program the file loads, so a library global is
reported when a program that spawns uses it. A program spawns when a function
in the entry file, the top level of any module it loads (a global's
initializer, a field default), or any `Drop.drop()` destructor in a loaded
module holds a `spawn` or reaches a function that does. Code reaches a function
by calling it or by naming it without a call:
`f := lib.launch`, a struct field or a global holding it, an argument passing
it. A named function may be called wherever the value goes, so it counts as
reached where it is named. Calls the compiler inserts count as well: a `for`
loop over an iterator calls `next()`, and an interpolated string calls `show()`
on a struct part, or on each struct inside a part, as `r.to_string()` does on a
result. The other sharing checks treat these calls
like written ones, so a `next()` that hands its receiver to a task is refused
(E248). A call is resolved to its module's function, its
import or, for a method, its receiver's type; a method on a receiver whose
type does not say whose method it is, such as an interface, counts every
method of that name. A library that spawns in a function the program never
calls or names does not make the program spawn. A write is an assignment
rooted at the global (`g = x`, `g[k] = x`, `g.f = x`), a call of a mutating
method on it (`push`, `insert`, `remove`, `clear` and the like), or a call to
`sha256_blocks` or `sha512_blocks` (which mutate their first `List[Int]`
argument in place), through the global's name or any other.

A global that is built once and only read afterwards needs no lock. Build it in
its own initializer, `catalog := seeded()`, rather than in a function called
from `main`, and drop the `mut`.

```
error[E309]: 'hits' is a mut module global holding a shared buffer, written after module init, in a program that spawns tasks (app.pith:7)
  1 | mut hits: Map[String, Int] := {}
                                     ^
  fix: declare it in a `guard` block, mark it `threadlocal`, or stop writing it after init
```

```
error[E309]: 'current' is a mut module global holding a counted value, which a write releases while another task may be reading it, written after module init, in a program that spawns tasks (app.pith:9)
  1 | mut current: String := "start"
                             ^
  fix: declare it in a `guard` block, mark it `threadlocal`, or stop writing it after init
```

### E310: a call that parks while a mutex is held (warning)

A task that parks inside a `locked` block, or anywhere in a `holding`
function, keeps the mutex for as long as it is parked, and every task that
needs the mutex waits for the park too. `pith lint` reports these calls when
the mutex is held:

- `await`
- A `select` with no `default` arm
- `sleep` and `time.delay`
- A channel `recv`
- `fs.read` and the other `std.fs` reads
- `tcp.accept`, `tcp.connect` and the `std.net.tcp` reads
- The reads, receives and accepts of `tls.Conn`, `tls.Listener` and
  `websocket.Conn`

A channel `send` is not reported. It parks only when the channel is full, and
sending under the lock is how a writer keeps its frames in order. A closure or
a `spawn` inside the block runs later or on another task, so neither is
checked, and a call to a function that parks somewhere inside it is not
followed.

```
warning[E310]: a channel `recv` runs with a mutex held, so the task parks holding it and every task that needs the mutex waits for the park too
  7 |         job := jobs.recv()
                     ^
  fix: park before taking the lock or after releasing it, and copy what the call needs while the lock is held
```

### E311: two mutexes taken in opposite orders (warning)

A task that holds mutex A and waits for B, while another task holds B and
waits for A, deadlocks both. `pith lint` records every place in the program a
mutex is taken while another is held and reports a pair taken in both orders.
A mutex taken inside a function called while another is held counts, through
calls the checker resolved; a call through a function value is not followed,
and a closure or a `spawn` inside the block is not walked.

A mutex is named by where it lives: a module global by its module and name, a
struct field by the struct's type and the field, and every element of a
sharded guard by the guard's name. Two values of one struct share a name, so
nesting them, as a transfer between two accounts does, is not reported, and a
mutex reached through a local or a parameter of type `Mutex` is skipped.

```
warning[E311]: 'ledger.b_mu' is taken here while 'ledger.a_mu' is held, and ledger.pith:16 takes 'ledger.a_mu' while 'ledger.b_mu' is held; two tasks taking these in opposite orders can deadlock
  10 |         locked b_mu:
                      ^
  fix: take the mutexes in one fixed order everywhere, or release the first before taking the second
```

### E312: a call that takes a mutex already held (warning)

A mutex is not reentrant, so a task that holds one and calls a function that
takes it again waits for itself forever. E273 refuses a `locked` block nested
in a block on the same path; `pith lint` reports the same mistake made
through a call. A module global is matched through the callee and everything
it calls, except a sharded guard, whose elements share one name. A struct's
mutex is matched when a method called on the receiver whose mutex is held
locks that field on `self`, so `self.encode()` inside `locked self.mu:` is
reported when `encode` takes `self.mu`, while a method called on a different
value of the same struct is not.

```
warning[E312]: this call takes 'self.mu', which is already held here; a mutex is not reentrant, so the task deadlocks
  21 |             self.bump()
                   ^
  fix: call a version that expects the lock held, marked `holding`, or release the mutex before the call
```

### E313: assignment into a String, Bytes, tuple or result

A `String` and a `Bytes` value are immutable, so `s[i] = v` and `b[i] += 1`
are refused. Build a new value instead, or keep bytes that change in a
`ByteBuffer`.

```
error[E313]: cannot assign into an index of a Bytes: the value is immutable
  3 |     b[0] = 70
             ^
  fix: build a new value, or use a ByteBuffer for bytes that change
```

A tuple is immutable too, so `t.0 = v` is refused. Build a new tuple, or use a
struct for fields that change. So is a result: `r.ok = v` is refused, and you assign a new
result to `r`.

### E314: an argument label that does not match its parameter

Arguments bind by position. A label on an argument (`scale(by: 2)`) is
checked against the name of the parameter in that position, so a label that
names a different parameter, or none, is refused rather than bound to the
wrong one. A call through a function value takes no labels, since the value
carries no parameter names.

```
error[E314]: argument label 'b' is in the position of parameter 'a'; arguments bind by position
  5 |     print("{scaled(b: 1, a: 5)}")
                         ^
```

### E315: retired

E315 refused every interface used as a value type. Interfaces became value
types (docs/interface_values.md), and the interfaces that still cannot be
values are reported as E316.

### E316: an interface that cannot be a value type

An interface used as a type holds any value whose type implements it, and a
call through it is dispatched at run time. The call has to know the method's
whole signature without knowing the concrete type, so an interface with type
parameters, with an associated type, or with a method that has type
parameters of its own cannot be a value type. It can still bound a type
parameter.

```
error[E316]: interface 'Mapper' cannot be used as a value type: its method 'apply' has type parameters
  8 |     m: Mapper
           ^
  fix: take a type parameter bounded by it, as in `fn f[T: Mapper](x: T)`
```

### E317: a parameter or field default that is not allowed

A call may leave out a trailing parameter that declares a default
(`fn scaled(x: Int, by: Int = 10)`, called as `scaled(3)`), and the default
is passed in its place. The default is evaluated at each such call, so it has
to mean the same thing everywhere: a literal, a negated number, `none` for an
optional parameter, or an enum variant without a payload. Arguments bind by
position, so a parameter without a default cannot follow one that has one.

```
error[E317]: the default of parameter 'b' must be a literal, `none` or an enum variant without a payload
  10 | fn computed(a: Int, b: Int = base()) -> Int:
                                    ^
  fix: pass the value at the call, or compute it in the body from an optional parameter
```

A generic struct's field default is one expression that every instance
shares. When the field's type names a type parameter, each instance builds
the default from its own field type, which works for an empty `[]` or `{}`
into a container field and `none` into an optional one. Any other default of
such a field, such as a constructor call or a literal with elements, would
carry one type into every instance, so it is refused.

```
error[E317]: the default of field 'bag' names a type parameter, so it must be an empty `[]` or `{}` for a container or `none` for an optional
  12 |     bag: Bag[T] = Bag()
                         ^
  fix: pass the value when constructing, or build it in a function that returns the struct
```

### E318: a drop method that lets self escape

The runtime frees a struct that implements `Drop` as soon as its `drop`
method returns, so a reference to `self` that outlives the call would point at
freed memory. A `drop` body may use `self` to read and write its fields, as the
receiver of a method call, and as a call argument. A method or function that
`self` is lent to is held to the same rule for its receiver or that parameter,
through every call it makes, and a local bound straight from `self`
(`me := self`) counts as `self`. Everything else is refused: storing it in a
field, a global, a container or a channel, returning it, building a struct,
list or optional around it, capturing it in a closure or a `spawn`, and passing
it to a builtin or anything else whose body the checker cannot follow. The
message names the chain of calls down to the use that lets it escape. The
field values `drop` copies out are ordinary values and may go anywhere (see
docs/ownership.md, "destructors").

The `drop` of a generic struct is checked the same way. Its body has concrete
types only per instance, so `check_generic_drops()` runs the escape walk for
every distinct instantiation of a generic `Drop` struct the program builds,
re-checking generic helpers, generic-struct methods, and inherited interface
defaults at each call site's exact specialization. A generic struct that no
code ever builds has no destructor and is not checked.

```
error[E318]: `self` escapes drop: it is passed to 'remember', where it is passed to 'store', where at line 20 it is passed to 'push', whose body the checker cannot follow; the value is freed when drop returns
  26 |         self.remember()
               ^
  fix: use self only to read and write its fields and to call methods that do the same; copy out the field values that must outlive it
```

### E319: a number literal outside its type's range

An integer literal has to name a value of its type, in any base and with any
`_` grouping. In an expression that type is `Int`. In a `match` arm it is the
type of the value being matched, so a `UInt` pattern reaches
`18446744073709551615` and a `UInt8` pattern stops at `255`. Without this
check, a literal past its range passed `pith check` and then failed the build
in the backend.

A minus sign written straight before a literal is checked with it, so
`-9223372036854775808`, the smallest `Int`, is allowed and
`9223372036854775808` alone is not. `0 - 9223372036854775808` and
`-(9223372036854775808)` are refused, because there the literal stands alone.

The width and precision of a format spec (`{x:8.2}`) and the count of a
sharded guard (`guard m[8]:`) are numbers in the source too, and each has to
fit in an `Int`. A format spec that large is usually a brace meant to be
printed: `"{\"qty\":5}"` interpolates `"qty"` padded to a width of 5, and
`"{{\"qty\":5}}"` prints the braces.

```
error[E319]: the integer literal 18446744073709551616 is outside the range of Int, -9223372036854775808 to 9223372036854775807
  10 |     big := 18446744073709551616
                  ^
  fix: a whole number past 64 bits needs std.bigint
```

A float literal has to fit in a `Float`, so `1e400` is an error, as it is for `parse_float`.
A literal too close to zero to hold, such as `1e-400`, is zero.

```
error[E319]: the float literal 1e400 is outside the range of Float, -1.7976931348623157e308 to 1.7976931348623157e308
  3 | HUGE := 1e400
              ^
```

### E320: an explicit call of a destructor

The `drop` method of a struct that implements `Drop` runs once, from the
destructor, when the last reference to the value is released (see
docs/ownership.md, "destructors"). Calling it by hand runs it a second time on
a value that is still named. On `std.bytes.ByteBuffer`, `drop` frees the
storage, so an early `s.drop()` would leave `s` pointing at freed memory,
and the next buffer would reuse it while both are live. The checker refuses every
explicit call: `x.drop()`, `self.drop()` in the type's own methods and in an
interface default, `T.drop()` through the type, a call on a value of a type
parameter whose specialization is a `Drop` type, and exposing `Drop.drop()`
through another non-`Drop` interface (`impl OtherIface for DropType` or
converting to an interface declaring `drop`). A method value is not
available either, since `x.drop` names no field. To give a resource back
early, call the type's closer, such as `close()` or `free()`, which leaves the
value safe for the destructor to run later.

```
error[E320]: Res.drop() runs automatically when the last reference is released; it cannot be called directly
  19 |     r.drop()
           ^
  fix: let the value go out of scope, or give the type a close method that releases the resource and leaves the value safe to drop
```

### E321: retired

E321 refused to build a struct in another module when the default of an omitted field calls a
function. A default is now evaluated in the module that declares the struct, so it can call
that module's functions, private ones too.

### E322: a sorted copy that nothing uses

`sort` on a list returns a sorted copy and leaves the list as it was. A
statement that only calls it has no effect.

```
error[E322]: sort returns a sorted copy, and nothing uses it here
  3 |     names.sort()
          ^
  fix: assign it, as in `xs = xs.sort()`
```

### E323: a function that only a call can name

A builtin such as `read_file` or `print` can be called, but it is not a function
value: it can't be bound to a name, stored or passed. Use a closure that calls
it. Functions from the standard library's modules don't have this limit.

A function with type parameters has it too, because a call is what gives it its types.

```
error[E323]: 'read_file' is a builtin, and only a call can name it
  2 |     f := read_file
               ^
  fix: wrap it in a closure that calls 'read_file'
```

For example, `f := fn(path: String) => read_file(path)`.

### E324: an unsafe operation in code that isn't marked unsafe

Calling a C function, calling an `unsafe fn`, and reading or writing through a
`Pointer` all need `unsafe`, because the compiler can't check what they do. Put it
in front of the expression, or put the lines in an `unsafe:` block.

```
error[E324]: 'getpid' is a C function, and this code isn't marked unsafe
  5 |     print("{getpid()}")
                    ^
  fix: write `unsafe` in front of the expression, or put the call in an `unsafe:` block
```

It also reports an unsafe function in a place where nothing would say that the call
is unsafe:

- as a value, as in `f := getpid`. Use a closure that makes the call.
- as a method that an interface asks for, or a type's `next` or `show`. Make the
  method safe to call, and put `unsafe` inside it.

[Call a C library](c.md) explains what the word promises.

### E325: a declaration that C can't have

A function in an `extern` block takes and returns integers, `Float`, `Float32`, `Bool`
and `Pointer`, and structs that are declared in an `extern` block. It can also take a
`String` or a `Bytes`, which C gets as a pointer. Any other type reports here, and so do:

- a `String` or a `Bytes` result. Return a `Pointer`, and copy the data with `std.c`.
- type parameters, a default value or a body
- an array as a parameter or a result. C has its address there, so use a `Pointer`.
- a struct in an `extern` block with a field of another type, one that contains itself, or
  one with type parameters. A field can also be an [array](arrays.md) of numbers or `Bool`.
- a struct by value in a function that takes `...`
- a name that Pith's runtime uses: `main`, or one that starts with `pith_`
- two declarations of one function with different types, in any two modules of the
  program. The declarations in the standard library don't count.
- a library name with characters that can't be in one
- `Pointer(name)` of a function that C can't call: a closure, one with a parameter or a
  result of any other type, one that takes `...`, or one with more than 6 integers and
  pointers or 8 floats
- `Float32` outside an `extern` block, `load` and `store`
- `load` or `store` of a type that memory can't hold, such as `p.load[String]()`

```
error[E325]: C can't take a value of type List[Int]
  2 |     fn sum(values: List[Int]) -> Int32
                         ^
```

### E326: a pointer to a value that is about to be freed

`pointer()` gives the address of a `String`'s or a `Bytes`' data, and doesn't keep
the value alive. On a value that has no name, the address would be useless by the
next line.

```
error[E326]: the String is freed before anything can use a pointer to it
  3 |     p := (name + ".txt").pointer()
                    ^
  fix: keep it in a variable first
```

### E327: an `impl` that nothing could use

You can write an `impl` for a struct or an enum. For a `String`, a `Bytes`, a `Bool` or a
number, it has to be for an interface: `impl Label for String:` is fine, and
`impl String:` isn't. Nothing else can have one, so a list, a map, a set, a tuple, an
optional, a function type and a `Pointer` report here. So does an interface, since its
default methods go in the interface itself.

```
error[E327]: List[Int] can't have an `impl`
  5 | impl Size for List[Int]:
                    ^
  fix: put the value in a struct, or write a function with a parameter of type List[Int]
```

### E328: a target that can't be assigned

The left side of `=`, `+=` and the other assignments is a variable, a field or an
element: `count`, `point.x`, `rows[0]`. A call, a literal, an operator, a method and an
enum variant have no storage to assign.

```
error[E328]: cannot assign to the result of a call: only a variable, a field or an element can be assigned
  7 |     next_id() = 4
          ^
  fix: bind the value to a name, or assign to a variable
```

One assignment has one target. A tuple or a list on the left reports here as well:

```
error[E328]: cannot assign to several variables at once
  4 |     (a, b) = (b, a)
          ^
  fix: bind each new value to a name first, then write one assignment for each variable
```

To swap two variables, keep one of the values under another name:

```
old := a
a = b
b = old
```

### E329: a global that is used before it has a value

The globals of a program get their values before `main` starts. The modules that a file
imports go first, and in a file the order is from top to bottom. An initializer can call a
function that is further down, and that function can use a global that has no value yet:

```pith no-check
struct Config:
    name: String

GREETING := greet()
CONFIG := Config("server")

fn greet() -> String:
    return "hello from {CONFIG.name}"
```

```
error[E329]: the initializer of 'GREETING' needs 'CONFIG', which has no value yet: it calls greet, which uses 'CONFIG' on line 8
  4 | GREETING := greet()
      ^
  fix: move 'CONFIG' above 'GREETING'
```

Change the order, or work the value out in a function that `main` calls. If two globals need
each other, no order works, and one of them has to get its value later. A store into a global
that has no value yet is an error too, because the initializer would overwrite it.

An `Int`, a `Bool` or a string that is written as a literal is in the program from the start,
so an initializer can use `LIMIT := 500` from further down.

The compiler follows the calls of functions and methods into every module, the code after
`defer`, the tasks that an initializer spawns and the defaults of fields. A decoder such as
`json.decode_text` uses the default of a field that the document leaves out, so a call of one
counts as a use of every default in the struct. The compiler assumes that every branch can run.
A `threadlocal` is built where a task first uses it, so it counts as part of that use, and one
that needs itself is an error. A function that is only stored, for example in a table of
handlers, doesn't run and isn't followed.

A call of a function value doesn't name the function. The compiler follows a parameter back to
the function that was passed. Anywhere else, the call counts as a call of each function value of
that type that an initializer has used so far. A call through an interface counts as a call on
each type that an initializer has used so far. This can refuse a program that would have worked,
and the same change of order fixes it.

The compiler follows the `drop` of a value that is made while an initializer runs. It skips a
value whose type the global can keep, because it can't tell that value from the one that the
global gets. It doesn't follow a function that a C library calls back either. If one of these
reads a struct, an enum, a tuple, a map, a set, a function or an interface value too early, the
program stops with a runtime error:

```
pith runtime error: read of a value that does not exist: a global that has no value yet, or a null Pointer
```

A number reads as 0 there, and a string, a list or an optional as empty.

### E330: a function of Pith's runtime outside the standard library

The library name `"pith"` stands for Pith's runtime. Only the files of the standard library
can have an `extern "pith"` block. The functions in it trust their arguments, and any version
of Pith can change or remove them.

```
error[E330]: only the standard library can use an `extern` block for "pith", which is Pith's runtime
  3 |     fn pith_cell_wake(cell: AtomicInt, all: Int)
             ^
```

Use the module of the standard library that has what you need. A program can have a folder
named `std`, but its files are not part of the standard library.
[Call a C library](c.md) explains the blocks for other libraries.

### E331: an array where none can go

An `Array[T, N]` holds numbers, `Bool` or other arrays, and `N` is a number that you write
out, from 1 up:

```
error[E331]: an array holds numbers, Bool or other arrays, and not String
  2 |     names: Array[String, 2] := ["ada", "grace"]
                 ^
  fix: use a list
```

A variable, a parameter, a return value, a field, a global and another array can hold an
array. Everything else reports here: a list, a map, a tuple, an optional, a result, a
channel, an enum variant, a `threadlocal`, a type parameter, a method of an interface, a
function that you use as a value, the subject of a `match`, the result of `main` and a
variable that a closure captures.

```
error[E331]: only a variable, a field or another array can hold an array, and this is List[Array[Int, 2]]
  3 |     rows := [a]
                  ^
  fix: use a list, which `to_list()` makes from an array, or a struct that holds the array
```

A struct can go anywhere, so one with the array as its field is the usual way out:

```pith
struct Row:
    cells: Array[Int, 2]

fn main():
    rows := [Row([1, 2]), Row([3, 4])]
    print("{rows[1].cells[0]}")
```

An array has at most 64 KiB, and the arrays that a function has in its variables at most
256 KiB together. `pith build` finds a function with more, and `pith check` doesn't:

```
app.pith:8: error[E331]: the arrays in `resample` take more than 262144 bytes of its frame
  fix: use lists, or put the arrays in a struct
```

[Arrays of a fixed length](arrays.md) has more about the type.

### E332: an index outside of an array

The index is a number in the source, and the array is too short for it:

```
error[E332]: index 3 is outside Array[Int, 3], whose last index is 2
  3 |     print("{a[3]}")
                    ^
```

An index that is only known when the program runs is looked at then, as for a list.

### E333: a module of Pith's runtime outside the standard library

The modules of `std.runtime` hold the builtins that are written in Pith. Their functions trust
their arguments, and many take a number for the address of a value. Only the files of the
standard library can import them, and any version of Pith can change or remove them.

```
error[E333]: only the standard library can import 'std.runtime.table', which is a part of Pith's runtime
  1 | from std.runtime.table import release_value
                                    ^
  fix: use a builtin or another module of std that has what you need
```

The compiler looks at where the imported file is, so a link to it, or a package that contains
it, gives the same error.
