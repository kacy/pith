# Markdown

`std.markdown` turns Markdown into HTML. It's safe for text other people wrote,
such as a comment or a profile, without any settings:

```pith
import std.markdown as markdown

page := markdown.to_html("# hello\n\n*world* <script>alert(1)</script>")
# "<h1>hello</h1>\n<p><em>world</em> &lt;script&gt;alert(1)&lt;/script&gt;</p>\n"
```

It implements all of CommonMark 0.31.2, and GitHub's extensions on top: tables,
task lists, strikethrough, footnotes and bare links. You can also serve a
[directory of pages](#pages-in-stdweb), print Markdown [in a
terminal](#in-the-terminal), or [walk the document](#read-the-document-yourself)
and write your own output.

## What the defaults protect you from

Raw HTML shows up as text. `<script>` in a comment reaches the page as
`&lt;script&gt;`, so the reader sees it and the browser doesn't run it.

Links and images are checked. `http`, `https`, `mailto`, `tel` and relative URLs
pass. Any other scheme, and anything that starts with `//`, becomes an empty
URL. The text stays, and the link goes nowhere:

```pith
markdown.to_html("[a](javascript:alert(1)) [b](/ok)")
# <p><a href="">a</a> <a href="/ok">b</a></p>
```

Spelling it `javascript&colon;alert(1)` doesn't get past the check, because it
runs on the decoded URL. `data:` images are refused too, so serve images from a
URL.

Everything else (text, titles, alt text, code languages) is escaped.

## Change the options

`markdown.render(text, options)` takes options. Start from `options()` and
change what you need. Each method returns a copy, so you can keep a shared base:

```pith
trusted := markdown.options().allow_html(true)
html := markdown.render(readme_text, trusted)
```

| Method | Default | What it does |
| --- | --- | --- |
| `gfm(Bool)` | `true` | Turns GitHub's extensions on or off |
| `heading_ids(Bool)` | `false` | Gives each heading an [ID](#link-to-headings) |
| `heading_anchors(Bool)` | `false` | Gives each heading a link to itself, and an ID |
| `code_highlighter(hook)` | none | [Colors code blocks](#highlighting-code). The result isn't escaped |
| `allow_html(Bool)` | `false` | Lets raw HTML through |
| `allow_unsafe_urls(Bool)` | `false` | Skips the link check |

**Important:** each of the last three turns off a protection. Use `allow_html` and
`allow_unsafe_urls` only for text you'd put in a template yourself. To find
every place your program does:

```sh
grep -rn 'allow_html(true)\|allow_unsafe_urls(true)\|code_highlighter('
```

## GitHub's extensions

| Write | Get |
| --- | --- |
| `\| Tea \| 3 \|` under a header row and `\| :-- \| --: \|` | A table. The colons set the alignment |
| `~~old~~` or `~old~` | Struck out text |
| `- [x] done`, `- [ ] not yet` | Checkboxes, disabled |
| `www.example.com`, `https://...`, an email address | A link |
| `text[^1]` and `[^1]: a note` | A footnote at the end, with links both ways |

In a table, write `\|` for a pipe inside a cell. Short rows are filled with
empty cells, and long ones are cut.

Footnotes are numbered in the order they're first used. One that nothing refers
to is dropped.

Bare `ftp://` links turn into links too, but the default link check empties
them.

With `allow_html(true)`, a few tags are still shown as text: `<title>`,
`<textarea>`, `<style>`, `<xmp>`, `<iframe>`, `<noembed>`, `<noframes>`,
`<script>` and `<plaintext>`. Add `gfm(false)` if you need them through.

## Link to headings

`heading_ids(true)` gives each heading an ID made from its text, the way GitHub
does:

```pith
markdown.render("# Hello, World!\n\n## Usage", markdown.options().heading_ids(true))
# <h1 id="hello-world">Hello, World!</h1>
# <h2 id="usage">Usage</h2>
```

Letters become lowercase, spaces become `-`, and other punctuation goes away.
`## C++ & Rust` is `c--rust`. A second `## Usage` is `usage-1`, and a heading
with nothing left is `section`.

`heading_anchors(true)` also starts each heading with a link:

```html
<h2 id="usage"><a class="anchor" href="#usage" aria-hidden="true" tabindex="-1">#</a>Usage</h2>
```

Style `.anchor` to show it on hover.

**Important:** leave IDs off for text from strangers. The author picks the
words, so they pick the ID too, and it can clash with one your page or your
scripts use.

### Build a table of contents

`markdown.toc` lists the headings with the same IDs `render` gives them:

```pith
for heading in markdown.toc(source, markdown.options()):
    print("{heading.level} {heading.text} #{heading.id}")
```

```
1 Tea #tea
2 How to brew it #how-to-brew-it
```

It works whether or not `heading_ids` is on. Turn that on when you render, or
the links have nowhere to go.

## Front matter

`split_front_matter` separates the metadata at the top of a file from the text.
YAML goes between `---` lines, and TOML between `+++` lines:

```pith
split := markdown.split_front_matter("---\ntitle: Hello\n---\n# Hello\n")!
# split.format is "yaml", split.data is "title: Hello\n", split.body is "# Hello\n"
```

Hand `split.data` to `std.yaml` or `std.toml`. If there's no front matter,
`format` is `""` and `body` is the whole file.

The opening line has to be the first in the file. If nothing closes it, it isn't
front matter. The data can be up to 64 KiB, and a longer one fails.

## Highlighting code

`std.pith.highlight` colors Pith code:

```pith
import std.markdown as markdown
import std.pith.highlight as highlight

opts := markdown.options().code_highlighter(highlight.code_block)
page := markdown.render("```pith\nx := 1\n```\n", opts)
# "<pre><code class=\"language-pith\"><span class=\"pith-var\">x</span> ..."
```

The colors come from classes, so the page needs a stylesheet.
`highlight.STYLESHEET` has a light and a dark theme.

Only blocks marked `pith` are colored. For another language, write a hook of
your own. It gets the language and the code, and returns the HTML for the block,
or `none` to have it written as usual.

**Important:** what a hook returns isn't escaped. Escape the code in it, or a
code block can put a script in your page.

## In templates

In a [template](html.md#put-markdown-in-a-page), `<%md path %>` renders a value
as Markdown:

```pith
page := template.compile("<article><%md post.body %></article>")!
highlighted := page.heading_ids(true).code_highlighter(highlight.code_block)
```

It always uses the safe defaults, and a template can't turn them off. It only
works between tags. In an attribute or a `<title>`, the template doesn't
compile.

## Pages in std.web

`std.web.pages` serves a directory of Markdown files as a site. Give it the
directory and a layout, on a route that ends in `*name`:

```pith
app := web.new().get("/docs/*path", pages.handler("docs", layout))
```

| Request | What it serves |
| --- | --- |
| `/docs/` | `docs/index.md` |
| `/docs/guide/setup` | `docs/guide/setup.md` |
| `/docs`, `/docs/guide/setup/` | A 301 to the right spelling, so relative links keep working |

The layout is a template, and it gets:

| Name | Value |
| --- | --- |
| Each front matter key | Its value |
| `title` | The front matter's title, or the first heading |
| `content` | The text, for `<%md content %>` |
| `toc` | The headings, each with `level`, `text` and `id` |

Pages use the safe defaults, with heading IDs on. Pith code is highlighted,
unless the layout has a highlighter of its own. Pass
`layout.heading_anchors(true)` for links on the headings.

Only `.md` files inside the directory are served. A name that starts with a dot,
an encoded slash, and a symbolic link that leads out all get 404.

A page can be up to 1 MiB. A bigger one, front matter that doesn't parse, or a
layout that fails gets a 500, with the reason in the log.

Files are read on every request, so an edit shows up at once. Browsers get
`ETag` and `Last-Modified`, and a 304 when nothing changed.

**Note:** `std.toml` doesn't read dates yet. Quote a date in TOML front matter,
or use YAML.

### A small docs site

`layout.html`:

```html
<!doctype html>
<meta charset="utf-8">
<title><%= title %></title>
<link rel="stylesheet" href="/pith.css">
<nav><% for h in toc %><a class="h<%= h.level %>" href="#<%= h.id %>"><%= h.text %></a>
<% end %></nav>
<main><%md content %></main>
```

`site.pith`:

```pith
import std.net.http as http
import std.pith.highlight as highlight
import std.template as template
import std.web as web
import std.web.pages as pages

# the theme for the classes of highlighted pith code
fn stylesheet(req: web.Request) -> http.HttpResponse:
    return http.response(200).with_body_text(highlight.STYLESHEET).header("Content-Type", "text/css; charset=utf-8")

fn main() -> Int!:
    layout := template.load("layout.html") catch:
        print("layout.html does not compile")
        return 1
    app := web.new().get("/pith.css", stylesheet).get("/*path", pages.handler("docs", layout.heading_anchors(true)))
    app.listen("0.0.0.0", 8080)!
    return 0
```

Put an `index.md` in `docs`, run it, and open `http://127.0.0.1:8080/`.
`/healthz` and `/metrics` still work, because `web.new()` adds them first.

## In the terminal

`std.markdown.terminal` lays a document out for a terminal, wrapped to the width
you give it:

```pith
import std.markdown as markdown
import std.markdown.terminal as terminal

print(terminal.render(source, 80))
plain := markdown.render_with(source, markdown.options(), terminal.renderer(30).colors(false))
```

```text
# Tea

Pour hot water over the
`leaves` and wait.

Name │ Price
─────┼──────
tea  │ 3
```

Colors are on unless `NO_COLOR` is set. `colors(true)` and `colors(false)`
decide for yourself.

A link shows its URL in parentheses after the text. A table that's too wide has
its widest columns wrapped. Wide characters and emoji line up.

The document can't send escape codes to your terminal. They're shown as `^[`.

`pith doc <topic>` uses this to show these guides, and `pith doc <file.md>`
shows any Markdown file. On a terminal, a long one opens in `$PAGER`, or `less`.
In a pipe, it's plain text, 80 columns wide.

## Read the document yourself

`markdown.events` walks a document piece by piece. This prints its headings:

```pith
import std.markdown as markdown
from std.markdown import Event, Tag

fn main():
    source := "# Tea\n\n## How to brew it\n\nPour.\n"
    mut heading := 0
    stream := markdown.events(source, markdown.options())
    for event in stream:
        if let Event.Start(Tag.Heading(level, _)) = event:
            heading = level
        if let Event.End(Tag.Heading(_, _)) = event:
            heading = 0
        if let Event.Text(content) = event:
            if heading > 0:
                print("line {stream.line()}: h{heading} {content}")
```

```
line 1: h1 Tea
line 3: h2 How to brew it
```

`line()` is the line the current block starts on, counted from 1.

These are the pieces:

```pith
pub enum Event:
    Start(Tag)
    End(Tag)
    Text(String)        # text, never empty; adjacent text arrives merged
    Code(String)        # a code span
    Html(String)        # an html block, only with allow_html(true)
    InlineHtml(String)  # inline html, only with allow_html(true)
    SoftBreak
    HardBreak
    Rule                # a thematic break
    TaskMarker(Bool)    # a task list item's checkbox, true when checked
    FootnoteReference(String)  # the label of the footnote's definition

pub enum Tag:
    Paragraph
    Heading(Int, String)      # the level, 1 to 6, and the id ("" without heading ids)
    BlockQuote
    CodeBlock(String)         # the info string, "" for none
    List(Int?, Bool)          # the start number (none for a bullet list), tight
    Item
    Emphasis
    Strong
    Link(String, String)      # destination, title
    Image(String, String)     # source, title
    Table(List[Alignment])    # each column's alignment
    TableHead                 # the header row
    TableRow                  # a body row
    TableCell(Alignment)      # a cell and its column's alignment
    Strikethrough
    FootnoteDefinition(String)  # the label as the definition writes it

pub enum Alignment:
    None
    Left
    Center
    Right
```

A few things to expect:

- `End` carries the same tag as its `Start`.
- A code block is one `Text` between its `Start` and `End`, and none when it's
  empty.
- In a tight list, items hold their text without a `Paragraph` around it.
- An image's alt text is the events between its `Start` and `End`.
- A table is its head, then its rows, each with one `TableCell` per column.
- `TaskMarker` comes right after the item's `Start`.
- Footnotes come after everything else, in the order they're first referred to.

The safety rules have already run. A refused URL arrives empty, and raw HTML
arrives as text unless you allowed it.

### Write your own output

For a whole format of your own, implement `Renderer` and pass it to
`render_with`. This one measures the text:

```pith
import std.markdown as markdown
from std.markdown import Event, Renderer

struct TextLength:
    total: Int

impl Renderer for TextLength:
    fn event(event: Event):
        if let Event.Text(content) = event:
            self.total += content.len()

    fn finish() -> String:
        return "{self.total}"

fn main():
    source := "# Tea\n\n## How to brew it\n\nPour.\n"
    print(markdown.render_with(source, markdown.options(), TextLength(total: 0)))
```

```
22
```

Your renderer has to do its own escaping. The text it gets is the author's.

## Limits

Any input renders, and none of it is an error. Parsing takes time in proportion
to the size, however strange the input is.

**Important:** there's no size limit. Cap the text where it comes in, as the web
server does with [request bodies](web.md#timeouts-and-limits).

| Limit | Value | Past it |
| --- | --- | --- |
| Quotes, lists and footnotes inside each other | 32 | The marker is read as text |
| Parentheses inside a link's URL | 32 | It isn't a link |
| A link or footnote label | 999 bytes | It's read as text |
| URLs repeated by reference links | The input's size, or 100 KB if that's more | Later references stay as text |
| Empty cells added to short table rows | The same, in cells | The table ends there |

## How well it follows the specs

The test suite runs every example in both specs. It prints
`commonmark: 652/652 passed` and `gfm: 54/54 passed`.

The HTML matches what cmark and cmark-gfm write, except that `'` is always
`&#39;`. [How std.markdown works](internals/markdown.md) lists the corner cases
where it differs from GitHub.

## Related reading

- [HTML and templates](html.md): putting rendered Markdown and other values in a
  page.
- [Web apps](web.md): the server that serves your pages.
- [YAML](yaml.md): reading front matter.
- [How std.markdown works](internals/markdown.md): conformance and complexity,
  for people working on Pith.
