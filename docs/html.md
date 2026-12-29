# HTML and templates

Text that came from outside your program can carry markup. Put a visitor's name
in a page as it is, and `<script>` in that name runs in the next visitor's
browser.

Pith has two modules for this. `std.html` escapes a value you put in a page
yourself. `std.template` renders a whole page and escapes every value for you.
If you're building more than a line or two, use the template.

## Render a page

Write the page with `<%= %>` where the values go, compile it once, and render it
with a context:

```pith
import std.template as template

PAGE := "<h1><%= heading %></h1>\n<% for note in notes %><p><a href=\"<%= note.link %>\"><%= note.title %></a></p>\n<% end %>"

fn render_notes() -> String!template.TemplateError:
    page := template.compile(PAGE)!
    notes := template.list()
    notes.push(template.context().set("title", "Tea & cake").set("link", "/notes/1"))
    notes.push(template.context().set("title", "<script>alert(1)</script>").set("link", "javascript:alert(1)"))
    ctx := template.context().set("heading", "Notes").set_child("notes", notes)
    return template.render(page, ctx)!

fn main():
    page := render_notes() catch problem:
        print("{problem.message}, at byte {problem.offset}")
        return
    print(page)
```

```
<h1>Notes</h1>
<p><a href="/notes/1">Tea &amp; cake</a></p>
<p><a href="about:blank">&lt;script&gt;alert(1)&lt;/script&gt;</a></p>
```

The second note tried two attacks. The script in its title came out as text, and
the `javascript:` link came out as `about:blank`. You didn't have to call
anything.

**Note:** these calls fail with a `TemplateError`, so `!` doesn't work in a
function that returns a plain `Int!`. Catch it, or give the function
`String!template.TemplateError`.

`examples/templating.pith` renders a page from hostile input and prints what
survived.

## Write a template

| Tag | What it does |
| --- | --- |
| `<%= path %>` | Writes a value, escaped |
| `<%md path %>` | Writes a value as [Markdown](#put-markdown-in-a-page) |
| `<%raw path %>` | Writes a value as it is |
| `<% if path %> … <% end %>` | Shows a part when the value is true |
| `<% if not path %> … <% end %>` | Shows it when the value is false |
| `<% if path %> … <% else %> … <% end %>` | Picks one of two |
| `<% for item in path %> … <% end %>` | Repeats for each item in a list |
| `<%# … %>` | A comment, left out of the page |

A `path` is a name, or names joined with dots, such as `user.name`. That's the
whole language. There are no comparisons, no `and` or `or`, no function calls,
no includes and no layout inheritance. When you need a comparison, do it in Pith
and put the answer in the context.

Missing, `null`, `false`, `0`, `""` and an empty list all count as false. A
`for` over something that isn't a list runs zero times.

**Note:** a name that isn't in the context renders as nothing, and there's no
error. If a missing value would be a bug, check before you render.

### Fill the context

```pith
rows := template.list()
rows.push(template.context().set("title", "first"))
rows.push(template.context().set("title", "second"))

ctx := template.context()
ctx.set("heading", heading)
ctx.set_int("count", 2)
ctx.set_bool("admin", false)
ctx.set_child("rows", rows)
```

There's also `set_float`, and `push_text` and `push_int` for lists of plain
values. If you already have parsed JSON, `template.from_json(handle)` uses it as
it is.

A context lives in the [JSON node pool](web.md#the-json-node-pool). Inside a
request you can ignore that. In a long-running task, put a scope around the
rendering.

### Load a template from a file

`template.load(path)` compiles a file of up to 1 MiB. The path is used exactly
as given.

**Important:** never pass `load` a path that came from a request. Use
`template.load_in(dir, name)`, which takes only a plain file name: no `/`, no
`\`, no `..` and no leading dot.

### Compile once, at startup

`compile` finds every mistake a template can have, so a broken page stops your
program from starting, and nobody gets a 500. Keep the result and render it for
each request.

```
unknown tag 'iff a', at byte 0
expected a name or dotted path after 'if', got 'a == b', at byte 0
missing 'end', at byte 0
```

`if` and `for` can nest 32 deep. A rendered page can be up to 8 MiB, and
rendering fails past that. `template.render_string(source, ctx)` compiles and
renders in one call, for one-offs.

## Where a value can go

`compile` reads the HTML around each `<%= %>` and escapes the value for that
spot:

| Where the value is | What happens to it |
| --- | --- |
| Text, a comment, `<title>` or `<textarea>` | Escaped |
| A quoted attribute | Escaped |
| An unquoted attribute | Every character that isn't a letter, a digit, `-`, `_` or `.` becomes an entity |
| A URL attribute, such as `href` or `src` | [Checked as a URL](#check-a-url), then escaped. A bad one becomes `about:blank` |

The URL check looks at the finished attribute, with your text and all the values
joined up. With `href="/<%= path %>"`, a `path` of `/evil.example` would make
`//evil.example`, which leads to another site, so it's refused.
`href="/users/<%= id %>"` accepts any ID.

The URL attributes are `href`, `src`, `action`, `formaction`, `xlink:href`,
`poster`, `cite`, `background`, `data`, `codebase`, `longdesc`, `manifest` and
`icon`.

### Where it can't go

Escaping can't make a value safe everywhere. In these places the template
doesn't compile:

| Where | Do this |
| --- | --- |
| Inside `<script>` or `<style>` | Put the data in a `data-` attribute, or as JSON in a `<script type="application/json">` block |
| In `onclick` and other `on...` attributes, `style`, or an iframe's `srcdoc` | Put it in a `data-` attribute and read it from a script, or pick a class with `<% if %>` |
| In a tag name or an attribute name | Pick between fixed names with `<% if %>` |

Every branch of an `if`, and the body of a `for`, has to leave the HTML where it
found it. A branch that opens a tag and doesn't close it is an error.

## Put markup in without escaping it

`<%raw value %>` writes a value untouched. It's for HTML your own program made.

**Important:** never use it for anything that came from outside. It works
everywhere, including the places where `<%= %>` is refused, and nothing checks
what it writes.

You can find every place your templates trust a value with one search:

```sh
grep -rn '<%raw' templates/
```

You don't need it for links. `<%= %>` in an `href` already checks the URL:

```html
<a href="<%= note.link %>"><%= note.title %></a>
```

## Put Markdown in a page

`<%md path %>` renders a value as Markdown:

```html
<article><h1><%= post.title %></h1><%md post.body %></article>
```

It's safe for text other people wrote. Raw HTML in the value shows up as text,
links are checked, and there's no option to change that. If a document you trust
needs its raw HTML, render it in Pith with `markdown.options().allow_html(true)`
and write it with `<%raw %>`.

It writes block content, so it can only go where a `<div>` could. In an
attribute, a comment, `<title>` or the like, the template doesn't compile.

| Call on a compiled template | What it does |
| --- | --- |
| `page.heading_ids(true)` | Gives each heading an ID made from its text |
| `page.heading_anchors(true)` | Gives each heading a link to itself, too |
| `page.code_highlighter(highlight.code_block)` | Colors Pith code blocks |

**Important:** whatever a highlighter returns goes in unescaped, like
`<%raw %>`. If you write your own, escape the code in it, and search for
`code_highlighter(` when you audit.

[Markdown](markdown.md) covers the rest. To serve a whole directory of Markdown
files, use [`std.web.pages`](markdown.md#pages-in-stdweb).

## Escape a value yourself

For a fragment you build by hand, call `html.escape`:

```pith
import std.html as html

fn main():
    name := "<b>\"Tea\" & 'cake'</b>"
    print("<h1>hello, " + html.escape(name) + "</h1>")
```

```
<h1>hello, &lt;b&gt;&quot;Tea&quot; &amp; &#39;cake&#39;&lt;/b&gt;</h1>
```

It replaces `&`, `<`, `>`, `"` and `'`, and leaves everything else alone.

Escape a value once, when you write it into the page. Escape it twice and
`&amp;` shows up as text.

It's enough in two places: text between tags, and inside a **quoted** attribute.

**Important:** in these places, `escape` gives you no protection:

- Inside `<script>`. Entities aren't decoded there, so the value is still live
  JavaScript.
- Inside `<style>`, for the same reason.
- In a URL attribute. There's nothing to escape in `javascript:alert(1)`. Use
  [`escape_url`](#check-a-url).
- In an unquoted attribute, such as `<a class=HERE>`. A space ends it and starts
  a new one. Always quote.
- In a comment, a tag name or an attribute name.

### Check a URL

`html.safe_url` gives you back the same URL, or `about:blank` if it isn't safe
to link to:

```pith
import std.html as html

fn main():
    print(html.safe_url("https://example.com/x"))
    print(html.safe_url("/relative/path"))
    print(html.safe_url("javascript:alert(1)"))
    print(html.safe_url("//evil.example"))
```

```
https://example.com/x
/relative/path
about:blank
about:blank
```

It accepts `http`, `https`, `mailto`, `tel` and relative URLs. It sees through
the tabs and spaces that browsers ignore, so `java<TAB>script:` doesn't get past
it.

In an attribute, use `html.escape_url`, which checks and then escapes:

```pith
link := "<a href=\"" + html.escape_url(target) + "\">go</a>"
```

**Important:** `safe_url` stops a link from running a script. It doesn't keep a
link on your site, because `https://evil.example` is a fine URL. To redirect to
a place the request named, use
[`web.local_redirect`](web.md#redirect-somewhere-the-request-asked-for).

### Declare the charset

Escaping is only safe when the browser reads the page as UTF-8. Left to guess,
it can be tricked into an encoding where other bytes mean `<`.

`http.html` doesn't send a charset, so put it in the page:

```html
<meta charset="utf-8">
```

## Build JSON with the builder

JSON has the same problem and a different answer. Paste a value between quotes,
and one `"` in it breaks the document or adds fields you didn't write.
`html.escape` doesn't help.

Let `std.json` do the quoting:

```pith
import std.json as json

body := json.make_object()
json.object_set(body, "status", json.make_string("ok"))
json.object_set(body, "agent", json.make_string(user_agent))
return http.json(200, json.encode(body))
```

If the answer is a struct, `json.encode_value(answer)` writes all of it at once, quotes
included.

## Related reading

- [Web apps](web.md): the routes and handlers that send these pages.
- [Markdown](markdown.md): options, front matter and serving a directory of
  pages.
- [HTTP servers and clients](http_apps.md): response builders, headers and
  cookies.
