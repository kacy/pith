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
| `const char *` that C reads | `String` |
| `const void *` that C reads | `Bytes` |
| Any other pointer | `Pointer` |
| `void` as a result | Leave out the `->` |

You can write a plain number for any of the integer types, as in `abs(-7)`. To turn a
sized integer into an `Int`, call `to_int()`.

A `String` or a `Bytes` stays alive during the call. If C keeps the pointer after it
returns, that's a bug, so copy the data into memory from `malloc` first. C must not write
to either one. A `String` with a zero byte in it looks shorter to C, because that's how C
marks the end.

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
seconds are at the start of it. That's how you read any C struct: work out where each
field is, and load it from there.

| Call | What it does |
|---|---|
| `p.load[T](offset)` | Reads a `T` that starts `offset` bytes after `p` |
| `p.store[T](value, offset)` | Writes one |
| `p.offset(bytes)` | A pointer further along |
| `p.is_null()`, `p.address()` | Whether it's null, and the address as an `Int` |
| `Pointer(address)` | A pointer from an address. `Pointer(0)` is null |
| `text.pointer()`, `data.pointer()` | Where a `String`'s or a `Bytes`' data starts, valid while the value is in scope |

`T` is an integer type, `Float`, `Bool` or `Pointer`. You can leave out an offset of 0.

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

## Handle errors

Many C functions return -1 and leave a code in `errno`. Read it with `c.errno()` right
after the call, before anything else can change it. `c.error_text(code)` says what it
means, as in "No such file or directory".

## What you can't do

- **Call a function with `...` in its declaration**, such as `printf` or `open`. Some machines pass those arguments in another way. Write a small C
  function that wraps the one you need.
- **Pass or return a struct by value.** A pointer to one is fine.
- **Pass a Pith function to C**, as a callback.
- **Use `float`.** Only `double` works.
- **`spawn` a C function.** Call it from a Pith function, and spawn that.

A C call runs on the task's own stack, which is 1 MiB, so a library that needs a lot of
stack belongs in `main` and not in a task. A call that waits, such as `sleep`, takes one of
the threads that run tasks until it returns.
