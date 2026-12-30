# Call a C library

Declare the functions you want in an `extern` block, and call them with `unsafe`:

```pith
extern "c":
    fn getpid() -> Int32

extern "m":
    fn cbrt(x: Float) -> Float

fn main():
    print("{unsafe getpid() > 0} {unsafe cbrt(27.0)}")
```

```
true 3
```

The name in quotes is what you'd give the linker after `-l`. `"c"` is the C library,
which every program has already. For anything else, the library has to be installed where
you build, and where you run if it's a shared one.

A function in an `extern` block belongs to its module, like any other. Put `pub` in front
of it to call it from other modules.

## What `unsafe` means

Pith checks that your program can't read freed memory or write past the end of a list. It
can't check C code. `unsafe` marks the places where you're making that promise yourself,
so they're easy to find later.

Three things need it: calling a C function, calling an `unsafe fn`, and reading or
writing through a `Pointer`. Everything else works as usual. Types are still checked,
integers still stop on overflow, and your values are still counted and freed.

`unsafe` in front of an expression covers that expression. For several lines, use a
block. Names you make in the block are still there after it:

```pith
import std.c as c

extern "c":
    fn time(into: Pointer) -> Int

fn main():
    unsafe:
        now := time(Pointer(0))
        year := 1970 + now / 31556952
    print("{year > 2025}")
```

If your own function is only correct when the caller gets something right, make it an
`unsafe fn`. Its callers then need `unsafe` too:

```pith
# the first byte at an address, which must be readable.
unsafe fn first_byte(p: Pointer) -> UInt8:
    return p.load[UInt8]()
```

Most of the time you want the opposite: a normal function that checks its arguments,
makes the C call, and turns the result into something Pith can look after.

## Pick the types

Nothing checks a declaration against the C header, so read the header carefully. A wrong
type gives wrong answers, or a crash.

| C | Pith |
|---|---|
| `int` | `Int32` |
| `unsigned int` | `UInt32` |
| `long`, `long long`, `int64_t`, `ssize_t` | `Int` |
| `unsigned long`, `size_t`, `uint64_t` | `UInt`, or `Int` if you'll never pass a huge one |
| `short`, `unsigned short` | `Int16`, `UInt16` |
| `int8_t`, `uint8_t`, `unsigned char` | `Int8`, `UInt8` |
| `bool` | `Bool` |
| `double` | `Float` |
| `float` | `Float32` |
| `const char *` that C reads | `String` |
| `const void *` that C reads | `Bytes` |
| Any other pointer | `Pointer` |
| `void` as a result | Leave out the `->` |

You can write a plain number for any of the integer types, as in `abs(-7)`. To turn a
sized integer into an `Int`, call `to_int()`.

`Float32` only has a meaning in an `extern` block and in `load` and `store`. Your program
sees a `Float`, which is rounded to 32 bits when C gets it.

A `String` or a `Bytes` stays alive during the call. If C keeps the pointer after it
returns, that's a bug, so copy the data into memory from `malloc` first. C must not write
to either one. A `String` with a zero byte in it looks shorter to C, because that's how C
marks the end.

## Call a function that takes any number of arguments

End the parameters with `...`, as the C header does. Each call can then add integers,
`Float`, `Bool`, `String`, `Bytes` and `Pointer` values:

```pith
import std.c as c

extern "c":
    fn snprintf(into: Pointer, size: Int, format: String, ...) -> Int32

fn price(cents: Int) -> String!:
    text := c.buffer(32)!
    unsafe snprintf(text.pointer(), 32, "%ld.%02ld", cents / 100, cents % 100)
    return text.text()!

fn main():
    print(price(1999) catch "?")
```

```
19.99
```

C finds out from the format how many arguments there are and what types they have, so a
format that doesn't match them is a bug that nothing reports. An `Int` is `%ld`, an
`Int32` is `%d`, and a `Float` is `%f`.

## Give C somewhere to write

`std.c` has a `Buffer`, which is memory for C to fill in. It frees itself:

```pith
import std.c as c

extern "c":
    fn clock_gettime(clock: Int32, into: Pointer) -> Int32

fn unix_time() -> Int!:
    time := c.buffer(16)!
    if unsafe clock_gettime(0, time.pointer()) != 0:
        fail c.error_text(c.errno())
    return unsafe time.pointer().load[Int]()

fn main():
    print("{unix_time().is_ok}")
```

`clock_gettime` fills in a struct of two 64-bit numbers, so the buffer is 16 bytes and the
seconds are at the start of it. To read more than the first field, declare the struct.

| Call | What it does |
|---|---|
| `p.load[T](offset)` | Reads a `T` that starts `offset` bytes after `p` |
| `p.store[T](value, offset)` | Writes one |
| `p.offset(bytes)` | A pointer further along |
| `p.is_null()`, `p.address()` | Whether it's null, and the address as an `Int` |
| `Pointer(address)` | A pointer from an address. `Pointer(0)` is null |
| `text.pointer()`, `data.pointer()` | Where a `String`'s or a `Bytes`' data starts, valid while the value is in scope |

`T` is an integer type, `Float`, `Float32`, `Bool`, `Pointer`, or a struct from an
`extern` block. You can leave out an offset of 0.

Two tasks can't have the same `Buffer`, just like a list. Give each task its own, or put
one in a [`guard`](concurrency.md#share-a-value-with-a-lock) block.

## Give C a list of texts

Some C functions take a list of strings that ends with a null pointer. `c.text_list(texts)`
makes one, and frees it when nothing uses it any more. It fails if a text has a NUL byte,
because C would take the text to end there:

```pith
import std.c as c

extern "c":
    fn execvp(program: String, arguments: Pointer) -> Int32

# run another program in place of this one. it only returns if that fails.
fn become(program: String, arguments: List[String]) -> Bool!:
    mut words := [program]
    words.extend(arguments)
    list := c.text_list(words)!
    unsafe execvp(program, list.pointer())
    fail c.error_text(c.errno())

fn main() -> Int!:
    become("echo", ["hello"])!
    return 0
```

## Use a C struct

Put the struct in an `extern` block, with its fields in the order that the C header has
them. It then has C's layout wherever C sees it:

```pith
extern "c":
    struct Quotient:
        whole: Int32
        rest: Int32

    fn div(numerator: Int32, denominator: Int32) -> Quotient

fn main():
    parts := unsafe div(17, 5)
    print("{parts.whole} and {parts.rest} left over")
```

```
3 and 2 left over
```

In your program it's a struct like any other. You make one with `Quotient(3, 2)`, and it
can have methods. C gets a copy, so it can't change yours.

When a C function takes a pointer to a struct, give it a `Buffer`, and load the struct
from there. To pass one that's filled in already, `store` it first:

```pith
import std.c as c

extern "c":
    struct Time:
        seconds: Int
        nanoseconds: Int

    fn clock_getres(clock: Int32, into: Pointer) -> Int32
    fn nanosleep(time: Pointer, left: Pointer) -> Int32

fn sleep_for(time: Time) -> Int!:
    room := c.buffer(16)!
    unsafe:
        room.pointer().store[Time](time)
        if nanosleep(room.pointer(), Pointer(0)) != 0:
            fail c.error_text(c.errno())
        clock_getres(0, room.pointer())
        return room.pointer().load[Time]().nanoseconds

fn main():
    print("{sleep_for(Time(0, 1000)).is_ok}")
```

A field is an integer type, `Float`, `Float32`, `Bool`, `Pointer`, another struct from an
`extern` block, or an [array](arrays.md) of numbers or `Bool`. For a `char *`, use
`Pointer`. For an array of pointers or structs, declare a field for each element. C leaves
room between fields so that each number starts at a multiple of its own size, and Pith does
the same. A struct that the header marks as packed needs `load` and `store` with the offset
of each field.

A `float cells[4]` in the header is an `Array[Float32, 4]`, and a `char name[16]` is an
`Array[UInt8, 16]`:

```pith
import std.c as c

extern "c":
    struct Row:
        id: Int32
        cells: Array[Float32, 4]

fn main() -> Int!:
    room := c.buffer(20)!
    memory := room.pointer()
    unsafe memory.store[Row](Row(7, [0.5, 1.5, 2.5, 3.5]))
    print("{unsafe memory.load[Float32](16)} {(unsafe memory.load[Row]()).cells}")
    return 0
```

```
3.5 [0.5, 1.5, 2.5, 3.5]
```

A function whose parameter is an array gets its address from C, so declare that parameter
as a `Pointer`.

## Read what C returns

A C function can't return a `String` or a `Bytes`. Return a `Pointer`, and copy what it
points at:

- `c.text(p)` copies a C string. It fails if `p` is null or the text isn't UTF-8.
- `c.copy_bytes(p, count)` copies `count` bytes.
- `buffer.text()` and `buffer.bytes(count)` copy what's in a `Buffer`. They never read
  past its end, so they don't need `unsafe`.

If C says you own the memory, free it after you've copied it. This is a good job for a
struct with a [`Drop`](ownership.md), as long as nothing else holds the pointer:

```pith
extern "c":
    fn malloc(size: Int) -> Pointer
    fn free(memory: Pointer)

struct Block:
    memory: Pointer

impl Drop for Block:
    fn drop():
        unsafe free(self.memory)

fn main():
    block := Block(unsafe malloc(64))
    print("{block.memory.is_null()}")
```

## Give C a function to call

Some C functions take a pointer to one of yours. `Pointer(name)` is the address of a
function that C can call:

```pith
import std.c as c

extern "c":
    fn qsort(base: Pointer, count: Int, size: Int, compare: Pointer)

fn by_size(a: Pointer, b: Pointer) -> Int32:
    left := unsafe a.load[Int]()
    right := unsafe b.load[Int]()
    return if left < right: Int32(-1) elif left > right: Int32(1) else: Int32(0)

fn smallest(values: List[Int]) -> Int!:
    memory := c.buffer(values.len() * 8)!
    for value, i in values:
        unsafe memory.pointer().store[Int](value, i * 8)
    unsafe qsort(memory.pointer(), values.len(), 8, Pointer(by_size))
    return unsafe memory.pointer().load[Int]()

fn main():
    print("{smallest([30, 10, 20]) catch 0}")
```

```
10
```

The function has to be declared at the top level, in this module or in another one. It
takes integers, `Float`, `Bool` and `Pointer`, and returns one of those or nothing. It can
have up to 6 integers and pointers, and 8 floats. A closure doesn't work, because C has
nowhere to keep what it captured. Most C libraries pass a `void *` along for that, so give
them a pointer to what the function needs.

Nothing checks that the function has the parameters C expects.

Three things are different while C is calling your function:

- **It has to run on the thread that called C.** If a library calls it from a thread of its
  own, or from a [blocking call](#call-a-function-that-waits), the program stops with an
  error.
- **A runtime error stops the program**, even inside an `isolate_call` around the C call.
  An `isolate_call` inside your function works as usual.
- **The task can't move or make room for others.** When the function waits for a channel, a
  lock or a socket, its thread waits too. If that happens to every thread, Pith starts up
  to 16 more, so a function that waits for another task gets its answer.

## Call a function that waits

A C call runs on one of the threads that run your tasks, and a call that waits keeps that
thread from running any others. Put `blocking` in front of a function that can take a
while, such as one that reads a file, runs a query or sleeps:

```pith
extern "c":
    blocking fn usleep(microseconds: UInt32) -> Int32

fn nap() -> Int:
    return (unsafe usleep(100000)).to_int()

fn main():
    mut naps: List[Task[Int]] := []
    for _ in 0..1000:
        naps.push(spawn nap())
    mut failed := 0
    for each in naps:
        failed += await each
    print("{failed}")
```

You call it like any other C function. If the thread has other tasks to run, a helper
thread makes the call, and your task waits for it like it waits for a channel. Up to 1,024
of these calls can run at once, and more than that wait their turn. When nothing else is
waiting to run, the call stays on its own thread, which costs about 10 ns more than a plain
call.

Two consecutive calls can run on different threads. Keep that in mind for a library that
stores something per thread, or that has to be used from the thread that set it up. `errno`
does come back with the result, and it's 0 when the call didn't set it.

C can't call one of your functions from a blocking call. The program stops with an error
if it tries.

## Handle errors

Many C functions return -1 and leave a code in `errno`. Read it with `c.errno()` right
after the call, before anything else can change it. `c.error_text(code)` says what it
means, as in "No such file or directory".

## What you can't do

- **Call a function that C gives you a pointer to.** Write a small C function that calls it.
- **Give C a function that takes or returns a `float` or a struct.** A `double` or a pointer
  works there.
- **Pass a struct to a function that takes `...`**, or get one back from it.
- **Use a `union`, a bit field or a packed struct.** Read them from memory with `load`.
- **`spawn` a C function.** Call it from a Pith function, and spawn that.

A C call runs on the task's own stack, which is 1 MiB, so a library that needs a lot of
stack belongs in `main` and not in a task.
