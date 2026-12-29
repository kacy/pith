# Generics

A generic function works on any type. You write it once, with a name like `T` standing
in for the type, and the compiler makes a version for each type you use it with:

```pith
fn first_or[T](items: List[T], fallback: T) -> T:
    if items.len() == 0:
        return fallback
    return items[0]

fn main():
    print("{first_or([3, 1], 0)}")
    print(first_or([], "nobody"))
```

```
3
nobody
```

You don't say what `T` is. The compiler works it out from the arguments.

## Structs and enums

Types can be generic too, and so can their methods:

```pith
struct Page[T]:
    number: Int
    items: List[T]

impl Page:
    fn size() -> Int:
        return self.items.len()

    fn map[U](convert: fn(T) -> U) -> Page[U]:
        return Page(number: self.number, items: self.items.map(convert))

fn main():
    page := Page(number: 1, items: [10, 20])
    named := page.map(fn(n: Int) => "item {n}")
    print("{named.size()} {named.items[0]}")
```

```
2 item 10
```

`impl Page:` and `impl Page[T]:` mean the same thing. A method can add type parameters
of its own, as `map` does with `U`. Give them different names from the type's, or you'll
get E265.

A generic enum looks the same:

```pith
enum Lookup[T]:
    Found(T)
    Missing(String)

fn find[T](items: Map[String, T], key: String) -> Lookup[T]:
    if let value = items.get(key):
        return Lookup.Found(value)
    return Lookup.Missing(key)

fn main():
    stock := {"tea": 4}
    match find(stock, "cake"):
        Lookup.Found(n) => print("{n} left")
        Lookup.Missing(name) => print("no {name}")
```

```
no cake
```

## Ask for a method

To call a method on a `T`, name an interface it has to implement:

```pith
interface Priced:
    fn cents() -> Int

struct Book:
    price: Int

struct Coffee:
    grams: Int

impl Priced for Book:
    fn cents() -> Int:
        return self.price

impl Priced for Coffee:
    fn cents() -> Int:
        return self.grams * 3

fn total[T: Priced](items: List[T]) -> Int:
    return items.reduce(0, fn(sum: Int, item: T) => sum + item.cents())

fn main():
    print("{total([Book(1200), Book(850)])}")
    print("{total([Coffee(250)])}")
```

```
2050
750
```

Pass something that doesn't implement `Priced`, and the compiler says so:

```
error[E226]: type 'Int' does not implement interface 'Priced'
  8 |     print("{total([1, 2])}")
                  ^
  fix: add `impl Priced for Int:`. methods with the right names do not satisfy an interface on their own
```

As it says, having a `cents` method isn't enough. You need the `impl` block.

For more than one interface, use `+`. A `where` clause does the same job and reads
better once the list grows:

```pith no-check
fn price_list[T](items: List[T]) -> List[String] where T: Priced + Named:
```

You can put a bound on a generic struct (`struct Earliest[T: Ordered[T]]:`), but `where`
only works on functions and methods, and only for their own type parameters (E264).

**Note:** `total` takes a list of books or a list of coffees. For one list that mixes
them, use an [interface value](interface_values.md).

### Interfaces with a type inside

An interface can leave a type for each `impl` to fill in:

```pith
interface Source:
    type Item
    fn first() -> Item

struct Shelf:
    books: List[String]

impl Source for Shelf:
    type Item = String
    fn first() -> String:
        return self.books[0]

fn take[S: Source](source: S) -> S.Item:
    return source.first()

fn main():
    print(take(Shelf(["dune"])))
```

```
dune
```

An interface can also take a type parameter, as in `interface Ordered[T]:`.
`examples/generic_interfaces.pith` uses one to find the smallest of anything.

## Say which type you mean

Sometimes there's nothing to work `T` out from. Write it in brackets:

```pith
struct Cache[K, V]:
    mut items: Map[K, V] = {}

fn empty[T]() -> List[T]:
    out: List[T] := []
    return out

fn main():
    ids := empty[Int]()
    cache := Cache[String, Int]()
    also: Cache[String, Int] := Cache()
    print("{ids.len()} {cache.items.len()} {also.items.len()}")
```

```
0 0 0
```

This works for functions, methods (`x.blank[Int]()`), struct constructors and enum
constructors (`Lookup[Int].Missing("tea")`). You have to write all of them or none (E221).

An annotation works as well, as `also` shows. So does returning the value, or passing it
somewhere that declares a type.

Leave it out, and you get E222, or E262 for an enum:

```
error[E222]: cannot infer type parameter K of 'Cache' from this constructor
  4 |     c := Cache()
               ^
  fix: name the type, as Cache[...](), or store the value where its type is declared
```

## Reading an error from a generic

The compiler checks a generic function once for each type you use it with. If something's
wrong, the message ends with the type it was checking:

```pith no-check
fn add_one[T](x: T) -> T:
    return x + 1

fn main():
    print("{add_one(1)}")
    print("{add_one(1.5)}")
```

```
error[E217]: operator + type mismatch: Float vs Int in add_one[Float]
  2 |     return x + 1
                 ^
```

`add_one` is fine for an `Int`. The call with `1.5` is the one to look at.

**Important:** a generic you never call is never checked. And if the body uses something
its bounds don't promise, you only find out when somebody passes a type without it. If
you're writing a library, call each generic from a [test](testing.md) with a couple of
different types.

## Limits

- A generic that calls itself with a bigger type each time (`grow(x)` calling
  `grow([x])`) would never end. The compiler stops after 100 such steps (E267). Large types
  are fine, and so are many types: the limit for a whole program is 50,000 combinations.
- `t.items[MAX](4)` reads as a method call with a type argument, because `MAX` looks like
  a type name. If you're calling a function stored in a list, write `(t.items[MAX])(4)`.
  Lowercase names and numbers don't have this problem.
- Each type you use gets its own compiled copy of the function. That makes calls direct,
  and the binary a little bigger.

## Related reading

- [Interface values](interface_values.md): choose the type while the program runs.
- [Iterators](iterators.md): the generic interface you'll meet first.
- [Error codes](errors.md): E221, E222, E226 and the rest.
- [How generic bodies are checked and compiled](internals/generics.md): for people
  working on the compiler.
