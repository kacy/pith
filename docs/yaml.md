# YAML

`std.yaml` reads YAML, such as a configuration file. You can fill a struct with it, or
walk the document and pick out what you need.

It covers the part of YAML that configuration files use. Anything it doesn't support is
an error that names it. It only reads YAML, and can't write it.

## Fill a struct

```pith
import std.yaml as yaml

struct Server:
    pub host: String
    pub port: Int = 8080
    pub tls: Bool = false

struct App:
    pub name: String
    pub region: String?
    pub server: Server

fn main() -> Int!:
    text := "name: shop\nserver:\n  host: 0.0.0.0\n  tls: true\n"
    app := yaml.decode_text[App](text) catch why:
        print(why.message)
        return 1
    print("{app.name} on {app.server.host}:{app.server.port}")
    return 0
```

```
shop on 0.0.0.0:8080
```

A field with a default can be missing from the document or null, and so can an optional one.
Anything else has to be there, with the right type:

```
expected int field: port
```

Fields have to be `pub`, and can be `String`, `Int`, `Bool`, an optional of those, or
another struct. `Float`, `List` and `Map` fields don't compile (E219). Read those from the
document, as the next section shows.

| Call | Reads from |
| --- | --- |
| `decode_text[T](text)` | A string |
| `decode_file[T](path)` | A file |
| `decode[T](node)` | A document you've already parsed |
| `decode_text_path[T](text, "a.b")`, `decode_file_path`, `decode_path` | The same, starting at a nested mapping |

## Walk the document

`parse_required` gives you the top of the document. From there, look things up by key:

```pith
import std.yaml as yaml

fn main() -> Int!yaml.YamlDecodeError:
    root := yaml.parse_required("name: shop\nports:\n- 80\n- 443\n")!
    print(yaml.get_string(root, "name"))
    ports := yaml.get_array(root, "ports")
    for i in 0..yaml.array_len(ports):
        print("{yaml.scalar_int(yaml.array_get(ports, i))}")
    return 0
```

```
shop
80
443
```

A place in the document is a plain `Int`. A lookup that finds nothing gives you -1, and
reading from -1 gives you an empty value, so you can chain lookups without checking each
one.

| Call | What you get |
| --- | --- |
| `get_string`, `get_int`, `get_float`, `get_bool` | The value, or `""`, 0, 0.0 or `false` if it's missing or another type |
| `get_string_or`, `get_int_or`, `get_float_or`, `get_bool_or` | The value, or your fallback |
| `require_string`, `require_int`, `require_bool` | The value, or an error |
| `get_map(node, key)`, `get_array(node, key)` | A nested mapping or list. `get_table` is another name for `get_map` |
| `require_table(node, key)` | A nested mapping, or an error |
| `get_value(node, key)` | Whatever is there, or -1 |
| `has(node, key)`, `keys(node)` | Whether a key is there, and all the keys in order |
| `array_len(node)`, `array_get(node, i)` | How many items, and one of them |
| `scalar_string(node)`, `scalar_int`, `scalar_float`, `scalar_bool` | The value of an item in a list |
| `type_of(node)` | `"map"`, `"seq"`, `"string"`, `"int"`, `"float"`, `"bool"`, `"null"`, or `"invalid"` for -1 |
| `is_null(node)` | Whether it's null |

If a key appears twice, the last one wins.

### Ways to parse

| Call | What it does |
| --- | --- |
| `parse_required(text)`, `parse_file_required(path)` | Fails with a `YamlDecodeError` |
| `parse(text)`, `parse_file(path)` | Returns -1, and `last_error()` says why |
| `parse_all(text)` | Every document in a file with `---` in it, as a list. The others read the first |

An empty document is null.

**Note:** when a file can't be read, the error doesn't say so. If that matters, read it
with `fs.read(path)!` first and parse the text.

### Read a flat file faster

If your document is only `key: value` lines, `scan_scalars(text)` reads it in one pass, up
to about ten times faster. Check `ok`, then use `string_or`, `int_or`, `bool_or`,
`has_string`, `has_int`, `has_bool`, or `require_string`, `require_int` and
`require_bool`. `decode_scalars(text)` is the same with an error in place of `ok`.

Anything more, even one float, sets `ok` to false. The scanner enforces the same size
caps (`MAX_DOCUMENT_BYTES`, `MAX_COLLECTION_ENTRIES`, `MAX_KEY_BYTES` and
`MAX_SCALAR_BYTES`), setting `ok` to false if any of them is exceeded.

## What you can write

- Nested mappings and lists, in any combination, including `- name: a` and a list at the
  same indentation as its key.
- `{a: 1, b: 2}` and `[1, 2, 3]`, on one line. `[a: 1]` is a list of one mapping.
- Text without quotes, in `'single'` quotes, where `''` is a quote, or in `"double"`
  quotes, where `\n`, `\t`, `\"`, `\\`, `\uXXXX` and the other one-letter escapes work. A
  `\u` escape for half of a surrogate pair is an error.
- A quote inside text without quotes, as in `don't`. Quotes count only at the start of a
  value.
- Integers in decimal, `0x` or `0o`, decimal floats with an optional exponent, and `.inf`,
  `-.inf` and `.nan`.
- `null`, `~` or nothing for null.
- `true` and `false`, or `True`, `TRUE`, `False` and `FALSE`.
- Text over several lines with `|` or `>`, plus `|-`, `|+`, `>-` and `>+`. A `>` joins lines
  with a space, but keeps the line breaks around a line that is indented further.
- Comments. A `#` starts one only at the start of a line or after a space, so `a#b` is
  text.
- Several documents, separated by `---`.

**Note:** `yes`, `no`, `on` and `off` are text, as YAML 1.2 says. Norway's country code
stays `NO`.

## What isn't supported

| Feature | What to do |
| --- | --- |
| Anchors and aliases (`&a`, `*a`) | Write the value out. A few kilobytes of these can expand to gigabytes, so refusing them protects you |
| Merge keys (`<<`) | Write the keys out |
| Tags (`!!str`, `!Foo`) | Use quotes to get text, or a struct field with the type you want |
| Keys that are lists or mappings (`? `) | Use text keys |
| Directives (`%YAML`, `%TAG`) | Remove the line |
| Text that runs on to the next line, with quotes or without | Use `>` |
| Text without quotes that holds `: `, or starts with one of `` ,[]{}#\|>@`% `` or with `- ` | Use quotes. YAML doesn't allow it either |
| `{a, b}`, keys without a value | Write `{a: null, b: null}` |
| An indentation number, as in `\|2` | Remove the number. The indentation is worked out for you |
| `{` or `[` that closes on a later line | Put it on one line, or use the indented form |
| Text after `---` on the same line | Move it to the next line |
| Tabs for indentation, also at the start of a line of `\|` text | Use spaces |

Each of these stops the parse, with a message such as
`anchors and aliases are not supported: &x 1`.

## Limits

These hold for every parse, so you can read a document from someone you don't trust:

| Constant | Value | Limits |
| --- | --- | --- |
| `MAX_DOCUMENT_BYTES` | 4 MiB | The whole text |
| `MAX_NESTING_DEPTH` | 64 | How deep it nests |
| `MAX_NODES` | 262,144 | Values in one parse |
| `MAX_COLLECTION_ENTRIES` | 65,536 | Items in one mapping or list, and documents in one text |
| `MAX_SCALAR_BYTES` | 1 MiB | One value |
| `MAX_KEY_BYTES` | 4096 | One key |

## Free what you parsed

A parsed document stays in memory until its task ends. That's fine for a file you read
once at startup. In a server that parses one for each request, put a scope around it:

```pith
import std.yaml as yaml

fn name_of(body: String) -> String:
    scope := yaml.open_scope()
    defer yaml.close_scope(scope)
    return yaml.get_string(yaml.parse(body), "name")
```

Take what you need before the scope closes. After that, the old places read as
`"invalid"`. If you nest scopes, closing the outer one closes the inner ones too.

The `decode_text` and `decode_file` calls clean up after themselves.

In a test, `yaml.pool_live_nodes()` tells you how much is still there.

## Related reading

- [Files and streams](io_foundation.md): reading the file in the first place.
- [Limitations](limitations.md#standard-library): what `decode` can fill, for JSON, TOML
  and YAML.
- [XML](xml.md): the other format you didn't choose.
