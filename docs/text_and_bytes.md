# Text and bytes

Pith has two types for this. A `String` is text. `Bytes` is raw data, such as an image, a
network packet or a file you haven't looked at yet.

They don't convert on their own. When data comes in from outside, keep it as `Bytes` until
you need to read it, and decode it once.

## Turn bytes into text

```pith
import std.bytes as bytes

fn main() -> Int!:
    raw := bytes.from_string_utf8("héllo")
    print("{raw.len()} bytes")
    print(bytes.to_string_utf8(raw)!)

    cut := bytes.slice(raw, 0, 2)
    bytes.to_string_utf8(cut) catch:
        print("not valid text")
        return 0
    return 0
```

```
6 bytes
héllo
not valid text
```

`to_string_utf8` fails if the bytes aren't valid UTF-8. Here the cut landed in the middle of
the `é`, which takes two bytes.

`bytes.decode_utf8` does the same, with a `Utf8DecodeError` in place of a plain string error.

**Note:** `len()` counts bytes on a `String` too. That's the number of characters only while
the text is plain ASCII. For names, messages and anything else a person typed, use
[`std.text`](unicode.md).

## Work with text

These are built in, with no import:

| Do this | With |
|---|---|
| Check | `is_empty()`, `contains(s)`, `starts_with(s)`, `ends_with(s)` |
| Find | `index_of(s)` and `last_index_of(s)`, which return `-1` if it isn't there |
| Change | `trim()`, `replace(old, new)`, `to_upper()`, `to_lower()`, `repeat(n)` |
| Pad | `pad_left(width, fill)`, `pad_right(width, fill)` |
| Cut | `substring(start, end)`, `split(sep)`, `split_exact(sep)` |
| Take one piece | `strip_prefix(s)`, `strip_suffix(s)`, `split_once(sep)` |

The last three return an optional, so you check and use the answer in one go:

```pith
fn main():
    if let rest = "Bearer abc123".strip_prefix("Bearer "):
        print(rest)
    if let pair = "name=pith".split_once("="):
        print("{pair.0} -> {pair.1}")
```

```
abc123
name -> pith
```

`to_upper` and `to_lower` change ASCII letters only.

### Split without losing empty parts

`split` drops empty parts. That's handy for words, and wrong for a CSV line. Use
`split_exact` when every position counts:

```pith
fn main():
    print("{"ada,,42".split(",").len()} parts")
    print("{"ada,,42".split_exact(",").len()} parts")
```

```
2 parts
3 parts
```

### More in std.strings

| Function | What you get |
|---|---|
| `lines(text)` | The lines, with no extra empty one at the end. Handles `\r\n` |
| `lines_keep_empty(text)` | The exact split on newlines |
| `words(text)` | The words, split on any run of spaces |
| `split_once(text, sep)`, `rsplit_once(text, sep)` | A `SplitPair` with `left`, `right` and `found`. `rsplit_once` looks from the right |
| `before(text, sep)`, `after(text, sep)` | One side of the first `sep` |
| `before_last(text, sep)`, `after_last(text, sep)` | One side of the last `sep` |
| `partition(text, sep)` | A list of three: before, the separator, after |
| `split_n(text, sep, n)` | At most `n` splits |
| `join_lines(list)` | One string, joined with newlines |
| `equals_ignore_case(a, b)` | Whether they match, ignoring ASCII case |

If `sep` isn't there, `before` gives you the whole text and `after` gives you an empty
string.

There's more, such as `dedent`, `indent`, `capitalize`, `center`, `zfill` and `replace_n`.

## Work with bytes

`raw[i]` gives you a byte as an `Int`, from 0 to 255. Go past the end and the program stops.
`bytes.get(raw, i)` returns 0 there instead.

`Bytes` never change. You also have `bytes.slice(data, start, end)`, `bytes.concat(a, b)`,
`bytes.eq(a, b)`, `bytes.starts_with(data, prefix)`, `bytes.index_of(data, needle)` and
`bytes.is_empty(data)`.

**Important:** don't compare tokens, signatures or other secrets with `bytes.eq` or `==`.
Use `subtle.equal` from `std.crypto.subtle`. It doesn't stop at the first difference, so the
timing doesn't tell an attacker how much of a guess was right.

## Build up bytes

A `ByteBuffer` grows as you write to it:

```pith
import std.bytes as bytes

fn main() -> Int!:
    buf := bytes.buffer()
    buf.write_string_utf8("hello ")!
    buf.write_line_utf8("world")!
    print("{buf.len()} bytes")
    data := buf.take_bytes()
    print("{data.len()} taken, {buf.len()} left")
    return 0
```

```
12 bytes
12 taken, 0 left
```

| Method | What it does |
|---|---|
| `write(data)`, `write_byte(n)` | Adds bytes |
| `write_string_utf8(text)`, `write_line_utf8(text)` | Adds text, with a newline for the second |
| `bytes()` | A copy of what's there |
| `string()` | The same as a `String`, without checking that it's valid text |
| `take_bytes()` | Hands you the contents and leaves the buffer empty |
| `len()`, `get(i)`, `set(i, n)` | Size, and one byte at a time |
| `clear()`, `reset()` | Empties it. They're the same |
| `free()` | Empties it and gives the memory back now |

The write methods return how many bytes they added. Writing nothing is fine, and returns 0.

If you know roughly how big it'll get, start with `bytes.buffer_with_capacity(n)`.

`ByteArray` is for bytes you change in place. `bytes.array_filled(count, value)` gives you one
to start with, and it has `get`, `set`, `push` and `bytes()`.

A buffer frees its memory when nothing holds it any more, so you rarely need `free`.

### Buffers and other tasks

A buffer belongs to one task at a time, like a list. Hand it over whole, or the compiler
refuses (E248).

It also can't become an interface value such as `io.BytesWriter`. If something wants one, use
`io.memory_writer()`, which any number of tasks can share:

```pith
import std.io as io
import std.net.http as http

fn main() -> Int!:
    out := io.memory_writer()
    writer := out.buffered_chunked(64)
    http.send_buffered(writer, http.text(200, "hi"))!
    print(out.string())
    return 0
```

```
HTTP/1.1 200 OK
Content-Type: text/plain
Content-Length: 2
Connection: close

hi
```

## Related reading

- [Unicode](unicode.md): characters, comparing names, and cutting text safely.
- [Files and streams](io_foundation.md): where most of your bytes come from.
- [Concurrency](concurrency.md#hand-a-value-to-another-task): what can cross to another task.
