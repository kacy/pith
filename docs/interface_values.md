# Interface values

Use an interface's name as a type, and you get a value that can hold anything
implementing it. That's how you put circles and squares in one list:

```pith
interface Shape:
    fn area() -> Float
    fn name() -> String

struct Circle:
    r: Float

struct Square:
    side: Float

impl Shape for Circle:
    fn area() -> Float:
        return 3.14159 * self.r * self.r
    fn name() -> String:
        return "circle"

impl Shape for Square:
    fn area() -> Float:
        return self.side * self.side
    fn name() -> String:
        return "square"

fn total(shapes: List[Shape]) -> Float:
    mut sum := 0.0
    for s in shapes:
        sum += s.area()
    return sum

fn main():
    shapes: List[Shape] := [Circle(1.0), Square(2.0)]
    for s in shapes:
        print("{s.name()}: {s.area():.2}")
    print("total: {total(shapes):.2}")
```

```
circle: 3.14
square: 4.00
total: 7.14
```

Each call runs the method that belongs to the value inside. If the type didn't write its
own, it runs the interface's default method.

## Where you can use one

Anywhere a type goes: a parameter, a return type, a local, a struct field, a list, a map
value, an optional or a result. Set elements and map keys are the exception. Those have
to be `Int`, `String` or `Bytes`.

Pith converts for you when it can see that the target is an interface. Annotate the list,
and its elements convert:

```pith no-check
shapes: List[Shape] := [Circle(1.0), Square(2.0)]
```

Without the annotation, Pith expects every element to match the first one:

```
error[E223]: list elements must be the same type: expected Circle, got Square
```

**Note:** the conversion is one value at a time. A `List[Circle]` you already have doesn't
turn into a `List[Shape]`. Build a new list and push each element.

## Built-in types

A `String`, a `Bytes`, a `Bool` or a number can implement an interface too:

```pith
interface Label:
    fn label() -> String

impl Label for Int:
    fn label() -> String:
        return "#{self}"

impl Label for String:
    fn label() -> String:
        return self.to_upper()

fn main():
    labels: List[Label] := [7, "seven"]
    for l in labels:
        print(l.label())
    size := 42
    print(size.label())
```

```
#7
SEVEN
#42
```

Each number type needs an `impl` of its own: this one is for `Int`, and an `Int32` doesn't
have the method. If the type already has a method of that name, as `String` has `trim`, a
call on the value still runs the type's own. Lists, maps, sets, tuples and optionals can't
implement an interface. Put one in a struct, and write the `impl` for the struct.

## Interface value or generic?

`fn area_of[T: Shape](s: T)` also takes any shape. The difference is when the type is
chosen:

| | `fn f(s: Shape)` | `fn f[T: Shape](s: T)` |
|---|---|---|
| Type chosen | While the program runs | When it compiles |
| Mixed lists | Yes | No, one type per call |
| Cost | A small allocation per conversion, and an indirect call | None. Each type gets its own copy of the function |

Use an interface value when the values really are mixed, or when you store something and
don't care which kind it is. Otherwise, use a [generic](generics.md).

You can pass an interface value to a generic function too. `Shape` implements itself.

A converted value takes 16 bytes plus 8 for each method the interface has, on top of the
usual struct header.

## What you can't do

- **Get the original type back.** You can't turn a `Shape` back into a `Circle`, or ask
  which one it is. If you need to, use an [enum](book/shapes.md), or add a method to the
  interface that answers your question.
- **Reach the fields.** Only the interface's methods are there. `s.r` is an error, even
  if there's a circle inside.
- **Compare contents.** `==` asks whether two names hold the same interface value.
  Convert the same circle twice and you get two values that aren't equal.
- **Build an interface out of others.** Interfaces can't include each other.

### Interfaces that can't be values

Pith needs to know exactly how to call each method without knowing the type. That rules
out an interface with:

- a method with type parameters, such as `fn map[U](...)`
- type parameters of its own, such as `Source[T]`
- a `type` inside it

Using one as a type gets you E316:

```
error[E316]: interface 'Mapper' cannot be used as a value type: its method 'apply' has type parameters
  9 |     m: Mapper
             ^
  fix: take a type parameter bounded by it, as in `fn f[T: Mapper](x: T)`
```

They still work as bounds.

## Interface values and tasks

If you hand an interface value to another task and keep using it, the compiler can't tell
what's inside. So it checks every type that implements the interface, and refuses if any
of them has a list, map or set that isn't guarded (E248).

You can avoid that by building the value in the call: `spawn work(Circle(1.0))`.

`ByteBuffer` and `ByteArray` from `std.bytes` can't become interface values at all. For an
in-memory `BytesWriter`, use `io.memory_writer()`.

## Memory

An interface value keeps what's inside it alive. A [`weak`](ownership.md#break-a-loop-with-weak)
link to one points at the interface value itself, so it goes to `none` when that wrapper
is freed, even if the circle lives on somewhere else.

## Related reading

- [Generics](generics.md): bounds, and functions that work on any type.
- [Structs, enums and match](book/shapes.md): when you know all the possibilities up front.
- `examples/interface_values.pith`: notifications over email, SMS and a pager.
- [How interface values are built](internals/interface_values.md): layout and dispatch,
  for people working on the compiler.
