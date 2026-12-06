# XML (`std.xml`)

`std.xml` provides a safe, bounded XML 1.0 parser, a typed `Element` tree, a
zero-DOM streaming event API (`each_event` / `each_event_bytes`), and an
atomic, validating compact/pretty writer.

- `examples/xml_ops.pith` parses an S3-style listing, queries namespaced
  elements, builds a pretty-printed request with `Writer`, and demonstrates
  XXE rejection.
- `examples/xml_streaming.pith` streams an Atom feed with `each_event` and
  stops early without building a DOM.

```pith
import std.xml as xml

fn main() -> Int!:
    doc := xml.parse("<bucket><key>logs/app.log</key><size>42</size></bucket>")!
    print(doc.root.child_text_or("key", ""))
    print(doc.root.child_text_or("size", "0"))
    return 0
```

## Safe defaults

XML parsers have well-known denial-of-service and file-disclosure attack
surfaces. `std.xml` refuses them by default:

- **No DTDs or custom entities (XXE / billion laughs)**: `<!DOCTYPE ...>`,
  `<!ENTITY ...>`, `<!ELEMENT ...>`, `<!ATTLIST ...>`, and `<!NOTATION ...>`
  are rejected unconditionally.
- **Predefined entities and bounded character references only**: Only the five
  XML 1.0 predefined entities (`&lt;`, `&gt;`, `&amp;`, `&apos;`, `&quot;`) and
  valid numeric character references (`&#...;`, `&#x...;`) are expanded. Any
  other named entity fails the parse. Entity and character references inside
  `<?xml ...?>` declarations or outside the root element are rejected.
- **Strict XML 1.0 character validation**: Illegal C0 control bytes, UTF-16
  surrogates (`U+D800`..`U+DFFF`), `U+FFFE`/`U+FFFF`, invalid or overlong UTF-8
  sequences, and out-of-range code points are rejected in both parsing and
  writing.
- **Explicit resource caps**: `MAX_DOCUMENT_BYTES` (4 MiB),
  `MAX_NESTING_DEPTH` (64), `MAX_NODES` (262,144, counting skipped comments and
  PIs too), `MAX_ATTRIBUTES` (256 per element), `MAX_NAME_BYTES` (4,096), and
  `MAX_TEXT_BYTES` (1 MiB) bound every parse. Override any limit through
  `xml.options()`.
- **Iterative implementation**: Parsing, `Element.text()`, and
  `Writer.write_element()` use explicit stacks rather than call-stack
  recursion, with a traversal depth cap (`MAX_TRAVERSAL_DEPTH`) guarding
  against cyclic programmatic trees.

## Parsing and querying elements

`xml.parse(text)` returns a `Document` (with `version`, `encoding`,
`standalone`, and `root: Element`). `xml.parse_element(text)` returns the root
`Element` directly, and `xml.parse_bytes(data)` parses UTF-8 bytes directly in
a single pass after stripping an optional UTF-8 BOM. `xml.parse_events(text)`
returns the ordered `List[Event]` directly.

```pith
import std.xml as xml

fn parse_s3_listing(body: String) -> List[String]!:
    root := xml.parse_element(body)!
    mut keys: List[String] := []
    for item in root.children_named("Contents"):
        keys.push(item.child_text_or("Key", ""))
    return keys
```

For namespaced XML, use `prefix()`, `local_name()`, `child_local()`,
`children_local()`, `child_local_text()`, `find_local()`, and
`find_all_local()`:

```pith
import std.xml as xml

fn read_entry(body: String) -> String!:
    root := xml.parse_element(body)!
    if let title = root.find_local("entry/title"):
        return title.text()
    return ""
```

## Streaming large documents without a DOM

`xml.each_event(input, opts, on_event)` and `xml.each_event_bytes(data, opts,
on_event)` deliver `Event` values (`Decl`, `Start`, `Empty`, `End`, `Text`,
`CData`, `Comment`, `PI`) without building an `Element` tree. Returning `false`
from `on_event` stops scanning immediately (remaining unparsed bytes after the
early stop are not validated):

```pith
import std.xml as xml

fn first_two_keys(body: String) -> List[String]!:
    mut keys: List[String] := []
    mut in_key: List[Bool] := [false]
    _n := xml.each_event(body, xml.options(), fn(ev: xml.Event) -> Bool!:
        match ev:
            xml.Event.Start(name, _) =>
                if name == "Key":
                    in_key[0] = true
            xml.Event.End(name) =>
                if name == "Key":
                    in_key[0] = false
            xml.Event.Text(text) =>
                if in_key[0]:
                    keys.push(text)
                    if keys.len() >= 2:
                        return false
            _ =>
                return true
        return true
    )!
    return keys
```

## Building and writing XML

Build small trees fluently with `xml.element`, `xml.text_element`, and `with_*`
(which copy the element), or mutate in place in `O(1)` with `add_attr`,
`add_child`, `add_text`, `add_cdata`, and `add_comment` (or stream directly
into `xml.writer()` / `xml.pretty_writer("  ")!`) when building large trees.
Programmatic `Element` trees must remain acyclic.

`Writer` validates every call atomically before writing to its buffer: invalid
names, duplicate attributes, non-whitespace `indent`, `]]>` in CDATA, `--` or
trailing `-` in comments, `text`/`cdata` outside a root element, multiple
roots, and unclosed tags all fail cleanly without corrupting the buffer.
`Document.to_string()` omits the XML declaration when `version == ""` (and
fails if `encoding` or `standalone` is set without `version`).
`xml.escape_text` and `xml.escape_attr` escape special bytes (including `\r` as
`&#13;`) without rejecting forbidden control characters; use `Writer` for full
validation.

```pith
import std.xml as xml

fn build_error(code: String, msg: String) -> String!:
    root := xml.element("Error").with_attr("code", code).with_child(xml.text_element("Message", msg))
    return xml.document(root).to_pretty_string("  ")!
```

## Parser options

Customize limits and whitespace/comment handling via `xml.options()`:

- `with_max_document_bytes(n)`
- `with_max_nesting_depth(n)`
- `with_max_nodes(n)` (bounds total nodes and skipped comments/PIs)
- `with_max_attributes(n)`
- `with_max_name_bytes(n)`
- `with_max_text_bytes(n)`
- `with_preserve_comments(true)` (comments are always syntax-checked; enable to emit them)
- `with_preserve_pi(true)` (processing instructions are always syntax-checked; enable to emit them)
- `with_trim_text(true)` (trims ASCII XML whitespace; text nodes trimmed to empty are omitted)
- `with_drop_blank_text(true)` (omits whitespace-only text nodes)
