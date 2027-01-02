# Command-line tools

The standard library has the parts you need for a command-line tool: reading arguments,
finding files, scanning text, and showing errors that point at a line. There's also what
you need for a tool that works on Pith code itself.

| Module | What it does |
| --- | --- |
| [`std.cli`](#read-the-command-line) | Options, subcommands and help |
| [`std.glob`](#find-files) | Finds files by pattern |
| [`std.text.scanner`](#scan-text) | Steps through text and keeps track of lines and columns |
| [`std.diagnostic`](#show-an-error) | Prints an error with its source line, or as JSON |
| [`std.debug`](#get-a-stack-trace) | Stack traces, process memory, and runtime allocation counters |
| [`std.pith.highlight`, `std.pith.lexer`](#color-pith-code) | Colors Pith code, or splits it into tokens |
| [`std.lsp`](#talk-to-an-editor) | The messages editors and language servers send |

To start another program, see [Files and streams](io_foundation.md#run-another-program).
For colors, see [Terminals](terminal.md).

## Read the command line

Say what your tool accepts, then parse the arguments:

```pith
import std.cli as cli

fn main() -> Int:
    check := cli.flag("check", "c", "only check, don't write")
    width := cli.option("width", "w", "line length", "88")
    fmt := cli.command("fmt", "format files", [check, width], ["pattern"])
    spec := cli.app("tidy", "keeps files tidy", [], [], [fmt])

    parsed := cli.parse(spec, ["fmt", "--check", "-w100", "*.txt"]) catch why:
        print("error: {why.message}")
        print(cli.help(spec))
        return 2

    checking := cli.flag_value(parsed, "check")
    pattern := cli.positional(parsed, 0)
    columns := cli.int_or(parsed, "width", 88)
    print("{parsed.command} {pattern} check={checking} width={columns}")
    return 0
```

```
fmt *.txt check=true width=100
```

In a real tool, pass `args().slice(1, args().len())` instead of that list. `args()` has
your program's name first.

**Note:** `pith run` doesn't pass arguments on. Use `pith build tidy.pith -o tidy`, and
run `./tidy fmt '*.txt'`.

| Describe | What it takes |
| --- | --- |
| `cli.app(name, description, options, positionals, commands)` | The whole tool |
| `cli.command(name, description, options, positionals)` | A subcommand |
| `cli.flag(name, short, description)` | On or off |
| `cli.option(name, short, description, default)` | A value |
| `cli.required_option(name, short, description)` | A value you have to give |
| `cli.multi_option(name, short, description)` | A value you can give more than once |

| Read | What you get |
| --- | --- |
| `parsed.command` | The subcommand, or `""` |
| `cli.flag_value(parsed, name)` | `true` or `false` |
| `cli.string(parsed, name)`, `cli.int_or(parsed, name, fallback)` | A value |
| `cli.strings(parsed, name)` | Every value of a `multi_option` |
| `cli.positional(parsed, index)` | An argument that isn't an option, or `""` |

It understands `--width 100`, `--width=100`, `-w 100`, `-w100`, several short flags in
one as in `-cv`, `--no-check` to turn a flag off, and `--` to end the options.

An option you give the app works before or after the subcommand. If a subcommand has one
with the same name, that one is used after it.

`cli.help(spec)` lists the app's options and its commands. It leaves out the options of
each command. There's no built-in `--help`, so add a flag for it.

## Find files

```pith no-check
import std.glob as glob

fn main() -> Int!:
    for file in glob.find(".", ["src/**/*.pith"])!:
        print(file)
    return 0
```

```
./src/main.pith
./src/net/client.pith
```

`*` matches part of a name, `?` matches one character, and `**` matches any number of
directories.

**Important:** a pattern has to match the whole path, with the directory you started
from. In `glob.find("src", ...)`, write `src/*.pith` and not `*.pith`.

| Call | What it does |
| --- | --- |
| `glob.find(root, patterns)` | The files that match |
| `glob.find_matches(root, patterns, options)` | The same, with the pattern each one matched |
| `glob.find_excluding(root, include, exclude, options)` | Leaves out files that match the second list |
| `glob.matches(pattern, path)` | Checks one path, without looking at the disk |

Hidden files are skipped, and so are the directories `.git`, `.pith-build`, `target`,
`zig-cache`, `zig-out` and `.zig-cache`. To change that, start from
`glob.default_options()` and set `include_hidden`, `ignore_dirs` or `max_depth`, where 0
means no limit of your own.

Symlinks to existing files are matched and non-cyclic symlinked directories are
followed once per canonical path; broken symlinks and cyclic directory symlinks
are skipped. A directory tree more than 128 levels deep is an error.

## Scan text

A scanner steps through text one character at a time and knows its line and column:

```pith
import std.text.scanner as scanner

fn main():
    key := scanner.take_until(scanner.new("name: pith\nversion: 1"), ":")
    print(key.slice.text)
    rest := scanner.take_line(scanner.advance(key.cursor))
    print("{rest.slice.text.trim()} at column {rest.slice.col}")
```

```
name
pith at column 6
```

A cursor never changes. Each call gives you a new one.

| Call | What it does |
| --- | --- |
| `new(text)` | A cursor at the start |
| `peek(cursor)`, `peek_at(cursor, n)` | The next character, or one further on |
| `starts_with(cursor, prefix)` | Whether the text here starts with something |
| `advance(cursor)`, `advance_by(cursor, n)` | Moves on |
| `take_until(cursor, text)`, `take_line(cursor)`, `take_while(cursor, f)` | Takes a piece. You get a `slice` and the new `cursor` |
| `remaining(cursor)`, `done(cursor)` | What's left, and whether that's nothing |

Lines and columns start at 1, and columns count characters. `pos` is in bytes.

## Show an error

```pith
import std.diagnostic as diagnostic

fn main():
    problem := diagnostic.with_fix(
        diagnostic.with_span(
            diagnostic.error("expected a number"), "sites.txt", 3, 6, "shop soon"),
        "write a number of milliseconds")
    print(diagnostic.render(problem))
    print(diagnostic.render_json(problem))
```

```
sites.txt:3:6: error: expected a number
shop soon
     ^
fix: write a number of milliseconds
{"severity":"error","message":"expected a number","file":"sites.txt","line":3,"col":6,"fix":"write a number of milliseconds"}
```

There's `error`, `warning` and `note`. The place and the fix are optional. `render_all`
and `render_json_all` take a list.

## Get a stack trace

`debug.backtrace()` returns the calls that led here, with files and lines:

```pith
import std.debug as debug

fn report(problem: String):
    print("{problem}\n{debug.backtrace()}")
```

It's `""` if the program has no line information.

`debug.last_error_backtrace()` is for code that uses `isolate_call`. It returns the
trace of the last crash that was caught on this task. [Failure
isolation](failure_isolation.md) covers that. With `PITH_BACKTRACE=0`, it's always `""`.

### Inspect memory and allocation sites

`debug.memory_stats()` returns a `MemoryStats` with the process `rss_bytes` and
`virt_bytes` from the operating system.

`debug.runtime_memory_stats()` returns a `RuntimeMemoryStats` that adds runtime
allocation and cycle-collector counters to those OS numbers:

```pith
import std.debug as debug

fn main():
    stats := debug.runtime_memory_stats()
    print("rss={stats.rss_bytes} virt={stats.virt_bytes}")
    if stats.perf_stats_enabled:
        print("live structs={stats.live_structs()} strings={stats.live_strings()} lists={stats.live_lists()}")
    if stats.cycle_gc_enabled:
        print("cycle gc passes={stats.cycle_collections} reclaimed={stats.cycle_whites_freed}")
```

`RuntimeMemoryStats` reads relaxed runtime atomics without taking locks. Allocation
counters (`struct_allocs`/`struct_frees`, `cstring_allocs`/`cstring_frees`,
`list_allocs`/`list_frees`, `bytes_allocs`/`bytes_frees`, `bytes_allocated`,
`channel_allocs`/`channel_frees`) stay at zero unless `PITH_PERF_STATS=1` is set at
startup. The helper methods `live_structs()`, `live_strings()`, `live_lists()`,
`live_bytes()`, and `live_channels()` return `max(allocs - frees, 0)`. Cycle-collector
counters (`cycle_collections`, `cycle_whites_freed`, `cycle_suspects_buffered`,
`cycle_suspects_overflowed`) stay at zero unless `PITH_CYCLE_GC=1` is set.

To see which compiled functions allocate the most while a program is running, start it
with `PITH_ALLOC_SITES=<n>` (1 samples every allocation; a larger `n` samples one in `n`)
and call `debug.alloc_sites_report(limit = 20)`:

```pith
import std.debug as debug

fn main():
    report := debug.alloc_sites_report(20)
    if report != "":
        print(report)
```

`limit` is clamped to 1 through 200. Build with `PITH_KEEP_SYMBOLS=1` so the report shows
function names instead of `<unknown>`. When `PITH_ALLOC_SITES` is unset or no samples
have been recorded, `alloc_sites_report()` returns `""`.

## Color Pith code

`highlight_html` turns Pith code into HTML with a class on each piece:

```pith
import std.pith.highlight as highlight

fn main():
    print(highlight.highlight_html("total := add(1)"))
```

```
<span class="pith-var">total</span> <span class="pith-op">:=</span> <span class="pith-fn">add</span><span class="pith-punct">(</span><span class="pith-num">1</span><span class="pith-punct">)</span>
```

It gives you what goes inside `<pre><code>`, already escaped. `STYLESHEET` has light and
dark colors, or you can style the classes yourself:

| Kind | Class | What it's for |
| --- | --- | --- |
| `keyword` | `pith-kw` | Keywords |
| `type` | `pith-ty` | A name with a capital first letter |
| `function` | `pith-fn` | A name you call or declare |
| `variable` | `pith-var` | Any other name |
| `string` | `pith-str` | Text in a string, and format specs |
| `number` | `pith-num` | Numbers |
| `comment` | `pith-com` | Comments |
| `operator` | `pith-op` | `+`, `->`, `:=` and the rest |
| `punctuation` | `pith-punct` | Dots, commas, colons and brackets |
| `plain` | none | Spaces, `_` and anything that isn't Pith |

Code inside `{...}` in a string is colored as code. Half-finished or broken code is fine
too: nothing you pass in is an error.

To color code blocks in Markdown, give [`std.markdown`](markdown.md)
`highlight.code_block` as its highlighter.

For anything other than HTML, `highlight.spans(code)` returns a list of pieces with a
`start`, a `len` and a `kind`, in bytes. They cover the whole input in order, and only a
`plain` one has a line break in it.

### Get the tokens

`std.pith.lexer` is the compiler's own lexer. `lexer.lex(code)` returns a list of tokens
that ends with `eof`. `lexer.lex_with_comments(code)` keeps comments that are on a line
of their own.

Each token has a `kind`, a `value`, a `line` and `column` from 1, and an `offset` and
`len` in bytes. A mistake becomes an `err` token, and the rest is still read.

## Talk to an editor

If you're writing a language server, `std.lsp.transport` splits the input into messages,
and `std.lsp.protocol` reads and writes them. You do the reading and writing, so you can
test a server on bytes in memory:

```pith
import std.bytes as bytes
import std.lsp.protocol as protocol
import std.lsp.transport as transport

fn main() -> Int!:
    sent := protocol.request_body(1, "shutdown", -1)
    reader := transport.reader()
    reader.feed(transport.encode_frame(bytes.from_string_utf8(sent)))
    while let body = reader.next():
        msg := protocol.parse_message(bytes.to_string_utf8(body)!)
        print("{msg.kind} {msg.method} {msg.id}")
        print(protocol.error_for(msg, protocol.METHOD_NOT_FOUND, "not here"))
    return 0
```

```
request shutdown 1
{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"not here"}}
```

`msg.kind` is `request`, `notification`, `response` or `invalid`, and then `error_text`
says why. `params` is a `std.json` node. Answer with `response_for`
or `error_for`, and start your own messages with `request_body` and `notification_body`.

**Note:** after a bad header, `next()` gives you nothing more and `error()` says what
was wrong. A header can be 16 KiB and a message 64 MiB.

`examples/stdlib_cli.pith` is a small tool to copy from.

## Related reading

- [Testing](testing.md): `std.testing`, with a temporary directory for tests that write
  files.
- [Files and streams](io_foundation.md): reading, writing and running other programs.
- [Terminal apps](tui.md): when your tool needs a whole screen.
