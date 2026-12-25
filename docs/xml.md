# XML

`std.xml` reads and writes XML. You can load a whole document and look things up in it, go
through a large one piece by piece, or build one of your own.

It's safe to use on XML from strangers. Document type definitions are refused, so the
usual XML attacks don't work, and every size has a limit.

## Read a document

```pith
import std.xml as xml

fn main() -> Int!:
    first := "<file size=\"42\">app.log</file>"
    second := "<file size=\"7\">a &amp; b.txt</file>"
    root := xml.parse_element("<list>{first}{second}</list>")!
    for file in root.children_named("file"):
        print("{file.attr_or("size", "0")} {file.text()}")
    return 0
```

```
42 app.log
7 a & b.txt
```

| Call | What you get |
| --- | --- |
| `xml.parse_element(text)` | The outermost element |
| `xml.parse(text)` | A `Document`: `root`, plus `version`, `encoding` and `standalone` from the `<?xml ...?>` line |
| `xml.parse_bytes(data)` | The same, from bytes. A byte order mark at the start is skipped |

`parse_with` and `parse_bytes_with` take [options](#options) too. The input has to be
UTF-8, and a document that says it's something else is refused.

If the document is broken, the error says where:

```
xml: mismatched closing tag '</b>', expected '</a>' at line 1, col 6 (byte 5)
```

### Look things up

| Call on an element | What you get |
| --- | --- |
| `attr(name)`, `attr_or(name, fallback)`, `has_attr(name)` | An attribute |
| `text()` | All the text inside, however deep |
| `direct_text()` | Only the text that isn't in a child element |
| `child(name)` | The first child with that name, or `none` |
| `children_named(name)`, `elements()` | Every child with that name, or every child |
| `child_text(name)`, `child_text_or(name, fallback)` | The text of a child |
| `find(path)`, `find_all(path)` | Elements further down, such as `find("entry/title")` |

You can also read the `name`, `attrs` and `children` fields yourself.

### Names with a prefix

In `<x:note>`, the name is `x:note`, so `child("note")` doesn't find it. These ignore the
prefix: `child_local`, `children_local`, `child_local_text`, `child_local_text_or`,
`find_local` and `find_all_local`.

`prefix()` and `local_name()` give you the two halves. Prefixes aren't matched up with
their namespace URLs.

## Go through a large document

`each_event` calls your function for each piece and never holds the whole tree. Return
`false` to stop:

```pith
import std.xml as xml

fn main() -> Int!:
    body := "<list><name>a</name><name>b</name><name>c</name></list>"
    mut names: List[String] := []
    xml.each_event(body, xml.options(), fn(ev: xml.Event) -> Bool!:
        match ev:
            xml.Event.Text(text) =>
                names.push(text)
                return names.len() < 2
            _ => return true
    )!
    print("{names}")
    return 0
```

```
[a, b]
```

The events are `Start(name, attrs)`, `End(name)`, `Empty(name, attrs)` for `<a/>`,
`Text(text)`, `CData(text)`, `Comment(text)`, `PI(target, data)` for a processing
instruction, and `Decl(version, encoding, standalone)`.

It returns how many events you got. `each_event_bytes` takes bytes, and
`xml.parse_events(text)` puts them all in a list.

**Note:** if you stop early, the rest of the document isn't checked.

## Write XML

A writer checks each call and escapes your text for you:

```pith
import std.xml as xml

fn main() -> Int!:
    out := xml.pretty_writer("  ")!
    out.decl()!
    out.start("files", [xml.attr("count", "1")])!
    out.text_element("file", [], "a & b.txt")!
    out.empty("end", [])!
    out.end()!
    print(out.finish()!)
    return 0
```

```
<?xml version="1.0" encoding="UTF-8"?>
<files count="1">
  <file>a &amp; b.txt</file>
  <end/>
</files>
```

| Call | What it writes |
| --- | --- |
| `xml.writer()`, `xml.pretty_writer(indent)!` | A new writer, on one line or indented. The indent is spaces or tabs, up to 64 |
| `decl()` | `<?xml version="1.0" encoding="UTF-8"?>`. `decl_with(version, encoding, standalone)` sets your own |
| `start(name, attrs)`, `end()` | An opening tag, and the closing tag for the last one |
| `empty(name, attrs)` | `<name/>` |
| `text(body)`, `text_element(name, attrs, body)` | Text, or text with a tag around it |
| `cdata(body)`, `comment(body)`, `pi(target, data)` | The rest of XML |
| `write_element(element)` | An element you built, as below |
| `finish()` | Gives you the text |

A mistake is an error on that call, and nothing is written for it. That covers a bad name,
the same attribute twice, a second root, text outside the root, `]]>` in a CDATA section,
`--` in a comment, nesting past `MAX_TRAVERSAL_DEPTH` (512), and a tag you never closed.

### Build a small document

```pith
import std.xml as xml

fn main() -> Int!:
    root := (xml.element("Error")
        .with_attr("code", "NoSuchKey")
        .with_child(xml.text_element("Message", "a < b")))
    print(xml.document(root).to_pretty_string("  ")!)
    return 0
```

```
<?xml version="1.0" encoding="UTF-8"?>
<Error code="NoSuchKey">
  <Message>a &lt; b</Message>
</Error>
```

`to_string()` puts it on one line. Call either on the element to leave out the
`<?xml ...?>` line.

`with_attr`, `with_child`, `with_text`, `with_cdata` and `with_comment` each return a
copy. For a big tree, use `add_attr`, `add_child`, `add_text`, `add_cdata` and
`add_comment`, which change the element in place, or use a writer.

Don't put an element inside itself.

**Important:** `xml.escape_text` and `xml.escape_attr` only escape. They don't remove
characters XML doesn't allow, so prefer a writer.

## What gets refused

- **Document types.** `<!DOCTYPE>`, `<!ENTITY>`, `<!ELEMENT>`, `<!ATTLIST>` and
  `<!NOTATION>` are always errors. They're how XML can read your files or fill your
  memory, and there's no option to allow them.
- **Entities you'd have to define.** `&lt;`, `&gt;`, `&amp;`, `&apos;`, `&quot;` and
  numeric ones such as `&#233;` work. Any other name is an error.
- **Characters XML doesn't allow.** That includes most control characters and invalid
  UTF-8, when you read and when you write.

## Options

Pass these to `parse_with`, `parse_bytes_with`, `parse_events_with`, `each_event` or
`each_event_bytes`. Start from `xml.options()`, and each method returns new options:

```pith
import std.xml as xml

fn read_small(body: String) -> xml.Document!:
    limits := xml.options().with_max_document_bytes(65536).with_trim_text(true)
    return xml.parse_with(body, limits)!
```

| Method | Limits | Default |
| --- | --- | --- |
| `with_max_document_bytes(n)` | The whole document | 4 MiB |
| `with_max_nesting_depth(n)` | How deep it nests | 64 |
| `with_max_nodes(n)` | Pieces in one document. Skipped comments count | 262,144 |
| `with_max_attributes(n)` | Attributes on one element | 256 |
| `with_max_name_bytes(n)` | One name | 4096 bytes |
| `with_max_text_bytes(n)` | One piece of text, or one attribute | 1 MiB |

| Method | What it does |
| --- | --- |
| `with_trim_text(true)` | Trims spaces around text, and drops text that's only spaces |
| `with_drop_blank_text(true)` | Drops text that's only spaces |
| `with_preserve_comments(true)` | Keeps comments. By default they're checked and dropped |
| `with_preserve_pi(true)` | Keeps processing instructions, on the same rule |

## Related reading

- [YAML](yaml.md): the same idea, for configuration.
- [HTML](html.md): for web pages, which aren't XML.
- `examples/xml_ops.pith` and `examples/xml_streaming.pith`: an S3 listing and an Atom
  feed.
