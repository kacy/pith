# Unicode

A `String` is a run of UTF-8 bytes. `len()` counts bytes, `s[i]` reads one, and
`substring` cuts between them.

That's fine for ASCII, where one character is one byte. For names, messages and anything
else a person typed, use `std.text`. It counts characters.

```pith
import std.text as text

fn main():
    name := "Ärger"
    print("{name.len()} bytes, {text.char_count(name)} characters")
    print(text.truncate(name, 1))
```

```
6 bytes, 5 characters
Ä
```

## Which kind of length do you need?

One family emoji, measured five ways:

```pith
import std.text as text
import std.text.graphemes as graphemes
import std.text.utf16 as utf16
import std.text.width as width

fn main():
    family := "👨‍👩‍👧"
    print("{family.len()} bytes")
    print("{text.char_count(family)} characters")
    print("{graphemes.count(family)} grapheme")
    print("{width.of(family)} columns")
    print("{utf16.length(family)} UTF-16 units")
```

```
18 bytes
5 characters
1 grapheme
2 columns
8 UTF-16 units
```

| Unit | Use it for | With |
|---|---|---|
| Byte | Protocols, storage limits, ASCII parsing | `s.len()`, `s[i]`, `substring` |
| Character | Working with the text itself: parsing, validating, encoding | `std.text` |
| Grapheme | What a person sees: a display name, a "140 left" counter | `std.text.graphemes` |
| Column | Lining things up in a terminal | `std.text.width` |
| UTF-16 unit | Talking to JavaScript or a language server | `std.text.utf16` |

A character here is one Unicode code point. What a reader calls one character can be several:
an `e` with a separate accent is two, and a flag is two. A grapheme counts each of those as
one.

**Note:** `s.chars()` and `for c in s` go byte by byte, so they break up anything that isn't
ASCII. Use `text.chars(s)`.

## Cut text safely

`substring` takes byte positions. If one lands inside a character, the program stops rather
than hand you half of it:

```
pith runtime error: substring(0, 1) would split the character 'Ä' at byte 1 (it occupies bytes 0..2)
  a String is indexed in bytes, so a byte offset can land inside a multi-byte character. use std.text for character-aware work:
    text.slice(s, a, b)         slice by character index
    text.truncate(s, n)         keep n characters
    text.truncate_bytes(s, n)   keep n bytes, ending on a boundary
```

Pick the cut that matches your limit:

| Call | Keeps |
|---|---|
| `text.slice(s, start, end)` | The characters from `start` up to `end` |
| `text.truncate(s, 20)` | At most 20 characters |
| `text.truncate_with(s, 20, "...")` | At most 20, counting the `...` it adds if it had to cut |
| `text.truncate_bytes(s, 255)` | At most 255 bytes, ending on a whole character. Right for a `varchar(255)` or a header limit |
| `graphemes.truncate(s, 20)` | At most 20 things a reader would count. Never strips an accent or splits an emoji |

`graphemes` has a `truncate_with` as well.

### When a byte position is safe

**Important:** checking the length first doesn't help. `s.len() >= 2` says nothing about where
the second character starts, and text from a request can hold anything.

A position is safe to cut at if you got it from:

- **An ASCII character you found.** `s.index_of("=")` is always between characters.
- **An ASCII prefix or suffix you matched.** After `s.starts_with("Bearer ")`, position 7 is
  safe.
- **A helper.** `text.floor_boundary(s, i)` moves back to the nearest safe position, and
  `text.ceil_boundary(s, i)` moves forward. `text.byte_offset_of(s, n)` tells you where
  character `n` starts, and `text.is_boundary(s, i)` checks one.

A fixed position, `len() - 1`, or a count of bytes you've read isn't safe. If you only want to
look at a byte, `s[i]` always works.

`substring` only stops for real text. If the bytes aren't valid UTF-8, it cuts where you say.

## Check text from outside

Bytes from a socket, a file or a form might not be text at all. Check, or repair:

```pith
import std.bytes as bytes
import std.text as text

fn main() -> Int!:
    buf := bytes.buffer()
    buf.write_string_utf8("caf")!
    buf.write_byte(233)!
    order := buf.string()
    print("{text.is_valid(order)}")
    print("first bad byte at {text.find_invalid(order)}")
    print(text.sanitize(order))
    return 0
```

```
false
first bad byte at 3
caf�
```

`find_invalid` returns `-1` if everything's fine. `sanitize` swaps each bad byte for `�`
(U+FFFD).

These also refuse overlong encodings, surrogates and values past U+10FFFF. Those are ways to
sneak a character past a check that a later decoder would read differently.

## Compare what people typed

`to_upper` and `to_lower` only change ASCII, so `"Ärger".to_lower()` is still `"Ärger"`. To
compare names without caring about case, use `eq_fold`:

```pith
import std.text as text

fn main():
    print("Ärger".to_lower())
    print("{text.eq_fold("Ärger", "ärger")}")
    print("{text.eq_fold("ΣΣ", "σς")}")
    print("{text.eq_fold("straße", "STRASSE")}")
```

```
Ärger
true
true
false
```

`text.fold(s)` gives you the folded text, to store or use as a key. It's for comparing, and
not for showing to anyone.

As the last line shows, `ß` doesn't match `ss`. Each character folds to exactly one other.

### Don't fold protocol names

**Important:** only use `fold` on text a person typed. For header names, tokens and anything a
spec defines, use `strings.equals_ignore_case` or `to_lower`.

Two characters outside ASCII fold into it: `ſ` (U+017F) becomes `s`, and the Kelvin sign
(U+212A) becomes `k`. So `text.eq_fold("cloſe", "close")` is true. If you compared an HTTP
header that way, you'd accept a value the spec says is different, and that's how requests slip
past filters.

### The same letter, spelled two ways

`é` can be one character, or an `e` followed by an accent. They look the same on screen and
they're different bytes, so they don't compare equal:

```pith
import std.text as text

fn main() -> Int!:
    one := "é"
    two := "e" + text.encode(0x301)!
    print("{one == two}")
    print("{one == text.normalize(two)}")
    print("{text.eq_fold_normalized("É", two)}")
    return 0
```

```
false
true
true
```

Normalize text when it arrives, and store the result. Otherwise the same name can end up in
your database twice. `eq_fold_normalized` ignores case and spelling together, which is what you
want for a username.

`normalize` produces NFC, the form to store and compare. The others (NFD, NFKC and NFKD) aren't
available.

## Line things up in a terminal

`日` takes two columns in a terminal, and an accent takes none. `std.text.width` counts them:

```pith
import std.text.width as width

fn main():
    for name in ["tea", "日本茶"]:
        print("{width.pad_right(name, 8)}|")
    print(width.truncate_to_with("日本語です", 7, "…"))
```

```
tea     |
日本茶  |
日本語…
```

There's also `pad_left`, `center`, `truncate_to` and `of`, which measures. A two-column
character that only half fits is left out, so you can come up a column short but never over.

`pad_left` and `pad_right` on a `String`, and `center` in `std.strings`, count bytes. Use them
for ASCII.

Characters that some terminals draw wide and others narrow count as one column.

## Everything in std.text

| Do this | With |
|---|---|
| Count and split | `char_count`, `chars`, `code_points`, `char_offsets` |
| Read one | `char_at(s, n)`, which returns an optional, and `decode_at(s, byte)` |
| Build | `from_chars`, `from_code_points`, `encode(code_point)` |
| Cut | `slice`, `truncate`, `truncate_with`, `truncate_bytes` |
| Positions | `byte_offset_of`, `is_boundary`, `floor_boundary`, `ceil_boundary` |
| Check and repair | `is_valid`, `find_invalid`, `sanitize` |
| Compare | `fold`, `eq_fold`, `normalize`, `is_normalized`, `eq_fold_normalized` |

`std.text.graphemes` has `count`, `split`, `offsets`, `truncate` and `truncate_with`.
`std.text.utf16` has `length`, `to_byte_offset` and `from_byte_offset`.

String literals don't have a `\u` escape. Type the character, or use `text.encode(0x301)!`.

## What's missing

- Anything that depends on a language, such as plurals, dates and number formats. That's
  [`std.intl`](i18n.md).
- Case changes that depend on spelling or language, such as `ß` to `SS`, or the Turkish dotless
  `ı`.
- Splitting into words or sentences, and right-to-left layout.

Pith uses Unicode 15.1.0. `text.unicode_version()` tells you which one your build has.

## Related reading

- [Text and bytes](text_and_bytes.md): splitting, trimming, and raw data.
- [Internationalization](i18n.md): languages, plurals and formats.
- [How Unicode support is built](internals/unicode.md): the tables, and how to move to a new
  Unicode release.
