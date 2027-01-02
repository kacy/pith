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
`bytes.to_string_lossy` never fails: it puts the replacement character (U+FFFD) in the place
of what isn't UTF-8. Use it for text that is only shown to somebody, because the original bytes
are gone afterwards.

**Note:** `len()` counts bytes on a `String` too. That's the number of characters only while
the text is plain ASCII. For names, messages and anything else a person typed, use
[`std.text`](unicode.md).

## Work with text

These are built in, with no import:

| Do this | With |
|---|---|
| Check | `is_empty()`, `contains(s)`, `starts_with(s)`, `ends_with(s)` |
| Find | `index_of(s)`, `last_index_of(s)` and `index_of_any(chars)`, which return `-1` if absent |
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

`to_upper` and `to_lower` change ASCII letters only. A `width` counts bytes, and padding adds
as many whole copies of `fill` as fit in it.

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
`raw.get(i)` returns `Int?` (`none` when out of bounds), and `bytes.get(raw, i)` returns 0
there instead.

`Bytes` never change. You also have `bytes.empty()`, `bytes.zeros(n)`,
`bytes.filled(n, byte)`, `bytes.len(data)`, `bytes.is_empty(data)`,
`bytes.slice(data, start, end)`, `bytes.concat(a, b)`, `bytes.eq(a, b)`,
`bytes.starts_with(data, prefix)`, `bytes.substring_utf8(data, start, end)`,
and `bytes.index_of(data, needle)`.

**Important:** don't compare tokens, signatures or other secrets with `bytes.eq` or `==`.
Use `subtle.equal` from `std.crypto.subtle`. It doesn't stop at the first difference, so the
timing doesn't tell an attacker how much of a guess was right.

### Search, count and SIMD bitmasks

`std.bytes` includes vectorized scanning, counting, structural indexing and word-read
helpers for parsers and wire formats:

| Function | What it does |
|---|---|
| `index_of(data, needle)`, `index_of_from(data, needle, start)` | First offset of `needle` (from `start`), or `-1` if absent or empty |
| `index_of_byte(data, byte)`, `index_of_byte_from(data, byte, start)` | First offset of `byte` (`0..=255`), or `-1` |
| `index_of_ascii_case(data, needle)`, `index_of_ascii_case_from(data, needle, start)` | Case-insensitive ASCII search, or `-1` |
| `index_of_any(data, needles)`, `index_of_any_from(data, needles, start)` | First offset matching any byte in `needles`, or `-1` |
| `count_byte(data, byte)`, `count_byte_range(data, byte, start, end)` | Count occurrences of `byte` (`0..=255`) in `data` or clamped `data[start..end)` |
| `index_of_alt_pair_from(data, a, b, start)`, `index_of_alt_pair_ascii_case_from(data, a, b, start)` | Earliest offset at or after `start` of either `a` or `b` (exact or ASCII case-insensitive), or `-1` |
| `index_of_multi(data, needles)`, `index_of_multi_from(data, needles, start)`, `index_of_multi_ascii_case_from(data, needles, start)` | Earliest offset of any non-empty needle in `List[Bytes]`, or `-1` |
| `scan_json_structural(data, start, end, out)` | Scan `data[start..end)` for JSON structural bytes (`{`, `}`, `[`, `]`, `:`, `,` outside strings and unescaped `"`), overwriting `out: List[Int]` with absolute offsets; returns count written or `-1` on a string syntax error |
| `mask_eq16(data, off, byte)` | 16-bit mask over `data[off..off + 16)` where bit `j` is set iff `data[off + j] == byte` (`0` if out of bounds or `byte` outside `0..=255`) |
| `mask_any4_16(data, off, b0, b1, b2, b3)` | 16-bit mask over `data[off..off + 16)` where bit `j` is set iff `data[off + j]` matches any of `b0..b3` (`0` if out of bounds) |
| `mask_lt16(data, off, bound)` | 16-bit mask over `data[off..off + 16)` where bit `j` is set iff `data[off + j] < bound` (unsigned; `0` if out of bounds or `bound <= 0`, `65535` if in bounds and `bound >= 256`) |
| `read_word(data, off, count)` | Read `count` bytes (`1..=8`) at `off` as one little-endian `Int`, or `0` if out of bounds or `count` is outside `1..=8` |

Pair the 16-byte mask functions with `trailing_zeros()` and `bit_and(mask, mask - 1)` to
walk matching positions one bit at a time:

```pith
import std.bytes as bytes

fn main():
    sample := bytes.from_string_utf8("a,b\n\"\\c012345,a\n")
    print("any={bytes.index_of_any(sample, bytes.from_string_utf8(",\n"))}")
    print("newlines={bytes.count_byte(sample, 10)}")
    print("word={bytes.read_word(sample, 0, 2)}")

    mut mask := bytes.mask_any4_16(sample, 0, 44, 10, 34, 92)
    mut hits: List[Int] := []
    while mask != 0:
        hits.push(mask.trailing_zeros())
        mask = bit_and(mask, mask - 1)
    print("{hits}")
```

```
any=1
newlines=2
word=11361
[1, 3, 4, 5, 13, 15]
```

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
| `write_zeros(count)`, `write_filled(count, byte)` | Appends repeated bytes via `memset` |
| `write_string_utf8(text)`, `write_line_utf8(text)` | Adds text, with a newline for the second |
| `bytes()` | A copy of what's there |
| `string()` | The same as a `String`, without checking that it's valid text |
| `take_bytes()` | Hands you the contents and leaves the buffer empty |
| `len()`, `get(i)`, `set(i, n)` | Size, and one byte at a time |
| `clear()`, `reset()` | Empties it. They're the same |
| `free()` | Empties it while keeping the handle usable; backing memory is freed on drop |

The write methods return how many bytes they added. Writing nothing is fine, and returns 0.
For batch writes without intermediate slices, `ByteBuffer` also has `write_range(src, start, len)`,
`write_word(word, count)`, `copy_within(src, len)` and `write_json_text(text, lead, lead_len, trail, trail_len)`.

If you know roughly how big it'll get, start with `bytes.buffer_with_capacity(n)`.

`ByteArray` is for bytes you change in place. Start with `bytes.array()`,
`bytes.array_with_capacity(n)`, `bytes.array_from(data)`, `bytes.array_from_bytes(data)`,
or `bytes.array_filled(count, value)` (`memset`-backed), and use `get`, `set`, `push`,
`write`, `write_zeros`, `write_filled`, `resize_fill`, `len`, `clear` or `bytes()`.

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

## Encode bytes as text

`std.encoding` converts between `Bytes` and common wire formats:

| Format | Functions |
|---|---|
| Base64 (standard, URL-safe, unpadded) | `b64_encode`, `b64_encode_string`, `b64_decode`, `b64_decode_ignore_ws`, `b64_decode_utf8`, `b64_url_encode`, `b64_url_decode`, `b64_raw_encode`, `b64_raw_decode`, `b64_url_raw_encode`, `b64_url_raw_decode` |
| Base32 (RFC 4648 and base32hex) | `base32_encode`, `base32_decode`, `base32_raw_encode`, `base32_raw_decode`, `base32_hex_encode`, `base32_hex_decode` |
| Base58 (Bitcoin alphabet) | `base58_encode`, `base58_decode` |
| Hexadecimal | `to_hex`, `to_hex_upper`, `to_hex_string`, `from_hex`, `from_hex_utf8` |
| Unsigned LEB128 varints | `varint_encode(value)`, `varint_decode(input)` (returns `VarintResult` with `value` and `read`) |
| PEM blocks | `pem_encode(kind, body)`, `pem_encode_block(block)`, `pem_decode(text)`, `pem_decode_all(text)` (using `PemBlock`) |

## Match patterns with std.regex

`std.regex` runs a linear-time Pike VM with compile-time DFA and literal prefilters, so no
pattern can backtrack exponentially:

```pith
import std.regex as regex

fn main() -> Int!:
    re := regex.compile("([a-z]+)=([0-9]+)")!
    if let groups = re.captures("id=42"):
        print("{groups[1]} -> {groups[2]}")
    print(re.replace_all("a=1 b=2", "x=0"))
    return 0
```

```
id -> 42
x=0 x=0
```

Compile a pattern with `regex.compile(pattern)!`, then call methods on the `Regex`:
`is_match(input)`, `find(input)`, `find_from(input, start_at)`, `find_pos_from(input, start_at)`,
`captures(input)`, `find_all(input)`, and `replace_all(input, replacement)`. Unsupported
features such as backreferences, lookarounds, and lazy quantifiers fail at `compile` time.

## Related reading

- [Unicode](unicode.md): characters, comparing names, and cutting text safely.
- [Files and streams](io_foundation.md): where most of your bytes come from.
- [Concurrency](concurrency.md#hand-a-value-to-another-task): what can cross to another task.
