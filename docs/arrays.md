# Arrays of a fixed length

`Array[T, N]` is a row of `N` values of type `T`. The length is part of the type:

```pith
fn total(numbers: Array[Int, 3]) -> Int:
    mut sum := 0
    for n in numbers:
        sum += n
    return sum

fn main():
    mut a: Array[Int, 3] := [1, 2, 3]
    a[0] = 10
    weights := Array[Float, 16](0.5)
    print("{a} {total(a)}")
    print("{weights.len()} {weights[15]}")
```

```
[10, 2, 3] 15
16 0.5
```

The elements are in the variable or the struct itself, so an array needs no memory of its
own, and nothing counts its references. That suits small groups of numbers whose length
you know when you write the program, such as a 4 by 4 matrix, the state of a hash
function or the last 60 samples of a gauge. Use a list for everything else.

## Make an array

A literal becomes an array where one is wanted: a variable with a type, a parameter, a
field or a `return`. In `if ready: a else: [0, 0, 0]`, the literal is an array when `a` is
one. On its own, `[1, 2, 3]` is a list. The number of elements has to match, or you get
E200.

`Array[T, N](value)` puts the same value in every element.

The length is a number that you write out, from 1 up. The name of a constant doesn't work
there.

An element is an `Int`, a `Float`, a `Bool`, one of the sized integers, or an array:

```pith
fn main():
    mut grid := Array[Array[Int, 3], 2](Array[Int, 3](0))
    grid[1][2] = 5
    grid[0] = grid[1]
    print("{grid} {grid[1].len()}")
```

```
[[0, 0, 5], [0, 0, 5]] 3
```

An element takes the bytes that its type needs. `Array[UInt8, 64]` has 64 bytes, where a
`List[UInt8]` uses 8 for each element.

When every number in the literal of a global array is written out, the array is a part of
the program's data, and no code has to build it. That suits tables:

```pith
DAYS: Array[UInt8, 12] := [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]

fn main():
    print("{DAYS[1]}")
```

```
28
```

## An array is copied

Assigning a list, or passing it to a function, [shares it](ownership.md#assigning-shares-it-doesnt-copy).
An array works like a number: every assignment, argument, `return` and field gets a copy.

```pith
fn cleared(mut numbers: Array[Int, 3]) -> Array[Int, 3]:
    numbers[0] = 0
    return numbers

struct Row:
    cells: Array[Int, 3]

fn main():
    a: Array[Int, 3] := [1, 2, 3]
    mut b := a
    b[0] = 9
    print("{a} {b} {cleared(a)}")

    row := Row(b)
    same_row := row
    same_row.cells[1] = 7
    print("{b} {row.cells}")
```

```
[1, 2, 3] [9, 2, 3] [0, 2, 3]
[9, 2, 3] [9, 7, 3]
```

A function that changes a parameter needs `mut`, and changes a copy. To change an array of
the caller, return the new one, or pass a struct that has the array. The struct is still
shared, as `row` and `same_row` are above.

A `for` loop walks over the elements as they were when the loop began. A pattern such as
`Row(cells: c)` gives `c` a copy.

Two arrays of the same type can be compared with `==` and `!=`, which look at the elements.

A copy costs time, and a large array costs more. When you only need one element, use
`row.cells[1]`. That reads the element where it is, and so does `grid[1][2]`.

## Indexes

An index outside of the array never reads or writes anything. If the index is a number in
the source, the program doesn't compile (E332). Otherwise it's looked at when the program
runs, and works as for a list: the program stops, or in a function that returns `T!` you
get an error.

A loop over `0..a.len()`, or over a range whose numbers are inside of the array, needs no
test at all.

In a [release build](performance.md#release-builds), a loop over a whole array of up to 16
elements that has another loop inside is written out, one pass after another. BLAKE2b,
written as loops over its rounds and over a table, takes 28% less time that way.

## Lists

`len()` and `to_list()` are the only methods of an array. For the others, make a list
first:

```pith
fn first_four(items: List[Int]) -> Array[Int, 4]:
    mut out := Array[Int, 4](0)
    for i in 0..4:
        out[i] = items[i]
    return out

fn main():
    a := first_four([4, 1, 3, 2, 9])
    large := a.to_list().filter(fn(n: Int) => n > 2)
    print("{a} {large}")
```

```
[4, 1, 3, 2] [4, 3]
```

A loop turns a list into an array, as in `first_four`.

## Where an array can't go

A variable, a parameter, a return value, a field, a global and another array can hold an
array. Nothing else can, and you get E331 for the rest:

- An element of a list, a map, a tuple or a channel, and the value of an optional, a
  result or an enum variant.
- A variable that a closure captures. The arguments of a `spawn` are fine, and the task
  gets copies.
- A type parameter, so `first[T](x: T)` doesn't take one.
- A method of an interface, or a function that you use as a value.

Put the array in a struct for these, or use a list. A [C struct](c.md#use-a-c-struct) can
have an array, but a C function can't take one by itself, and `json` doesn't take arrays.

An array has at most 64 KiB, and the arrays that one function has as variables at most
256 KiB together. The stack of a task has 1 MiB, so an array that is much larger than a few
kilobytes belongs in a struct or in a global. Neither counts for the limit of the function.

## Related reading

- [Numbers](numbers.md): the types that an element can have.
- [Memory and ownership](ownership.md): what two names for a list or a struct share.
- [E331 and E332](errors.md#e331-an-array-where-none-can-go): the errors for arrays.
