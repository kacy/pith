# Terminals

`std.term` colors your output. The modules under it let you take over the whole terminal:
read single keys, draw anywhere on the screen, and follow the mouse.

If you're building a full-screen program, start with [Terminal apps](tui.md), which does
most of this for you.

| Module | What it does |
| --- | --- |
| `std.term` | Colors and styles for `print` |
| `std.term.session` | Opens the terminal and gives you keys, mouse and resizes as events |
| `std.term.input` | Turns raw bytes into those events |
| `std.term.ansi` | Escape sequences for colors, the cursor and the screen |
| `std.term.tty` | The basics: is this a terminal, how big is it, read and write bytes |

## Color your output

```pith
import std.term as term

fn status(ok: Bool) -> String:
    if term.no_color():
        return if ok: "ok" else: "failed"
    return if ok: term.green("ok") else: term.red("failed")

fn main():
    print("build {status(true)}")
```

There's `red`, `green`, `yellow`, `blue`, `magenta`, `cyan` and `gray`, and `bold`, `dim`,
`italic` and `underline`. `term.strip(text)` takes the colors out again.

`term.no_color()` is true when the reader has set `NO_COLOR`. The color functions don't
check it, so you should.

## Read keys and draw

A session opens the terminal, sends you events, and puts everything back when you close
it:

```pith
import std.term.input as input
import std.term.session as session
from std.term.input import Event

fn main() -> Int!:
    t := session.open()!
    defer t.close()
    t.write("press q to quit")
    t.flush()!
    while let ev = t.events.recv():
        match ev:
            Event.KeyPress(k) =>
                if input.key_name(k) == "q":
                    return 0
                t.write("[{input.key_name(k)}]")
                t.flush()!
            Event.Closed =>
                return 0
            _ =>
                continue
    return 0
```

Press `a`, then Ctrl-C, then the up arrow, and you see `[a][ctrl+c][up]`.

**Important:** Ctrl-C is a key like any other here, and doesn't stop your program. Give
people a way out.

`write` holds on to your output until you call `flush`, so a whole frame arrives at once.
`t.size()` returns the columns and rows.

`open` fails if input or output isn't a terminal, such as in a pipe.

### Events

| Event | When you get it |
| --- | --- |
| `KeyPress(key)` | A key |
| `Paste(text)` | A paste, in one piece |
| `Resize(cols, rows)` | The window changed size |
| `Mouse(event)` | A click, drag, move or scroll, with `kind`, `button`, `col`, `row` and `mods` |
| `FocusIn`, `FocusOut` | The window gained or lost focus |
| `Signal(number)` | A signal you asked for |
| `Closed` | The terminal is gone. It's the last event |

`input.key_name(key)` gives a key a name you can compare, such as `a`, `enter`, `tab`,
`backspace`, `esc`, `up`, `pgdn`, `home`, `delete`, `f5`, `ctrl+c`, `alt+x` or
`shift+tab`. The space bar is `" "`.

`input.describe(event)` puts any event in a few words, for a log or a test.

### Options

Change what you need and pass it to `session.open_with`:

```pith no-check
opts := session.default_options()
opts.mouse = true
t := session.open_with(opts)!
```

| Option | What it does | Default |
| --- | --- | --- |
| `alt_screen` | Draws on a separate screen, so the old text comes back when you close | on |
| `bracketed_paste` | Sends a paste as one `Paste` event | on |
| `mouse` | Sends `Mouse` events | off |
| `focus_events` | Sends `FocusIn` and `FocusOut` | off |
| `signals` | Signals to send you as events | none |
| `esc_timeout_ms` | How long to wait after Esc, to tell the key from the start of an arrow key | 30 |

**Note:** a session takes over signals for the whole program, so you can't use
`shutdown.on_signals` with it. List the ones you want in `signals`.
[Signals](signals.md) has the numbers.

The session has no timer. For an animation, `select` on `t.events` and a
[ticker](concurrency.md).

## If your program crashes

An index out of range, a missing map key or a `fail` from `main` puts the terminal back
before it exits.

**Important:** these don't: a division by zero, an integer overflow, `.value()` on
`none`, `.ok` of a failed result, a stack overflow, or a kill with `SIGKILL`. If your
prompt looks broken afterwards and doesn't show what you type, type `reset` and press
Enter.

## Build your own escape sequences

`std.term.ansi` makes strings, so you can test a frame without a terminal:

```pith
import std.term.ansi as ansi

fn main():
    pink := ansi.sgr(ansi.rgb(255, 0, 128), ansi.COLOR_DEFAULT, ansi.ATTR_BOLD)
    frame := ansi.cursor_to(0, 0) + ansi.clear_line() + pink + "deep pink" + ansi.reset()
    print(ansi.strip(frame))
```

```
deep pink
```

| Call | What it does |
| --- | --- |
| `cursor_to(col, row)` | Moves the cursor. The top left is 0, 0 |
| `cursor_up(n)`, `cursor_down(n)`, `cursor_left(n)`, `cursor_right(n)` | Moves it from where it is |
| `cursor_hide()`, `cursor_show()` | Hides or shows it |
| `clear_screen()`, `clear_line()`, `clear_to_end()` | Clears |
| `sgr(foreground, background, attributes)` | Sets colors and styles |
| `reset()` | Goes back to plain text |
| `alt_screen_enter()`, `mouse_enable()`, `paste_enable()`, `focus_enable()` | What a session does for you. Each has a partner that turns it off |
| `strip(text)` | Removes every escape sequence |

A color is `ansi.COLOR_DEFAULT`, a number from 0 to 255, or `ansi.rgb(r, g, b)`. The
attributes are `ATTR_BOLD`, `ATTR_DIM`, `ATTR_ITALIC`, `ATTR_UNDERLINE`, `ATTR_REVERSE`
and `ATTR_STRIKE`. Add them to combine them.

Pith doesn't check which colors a terminal supports.

## Talk to the terminal yourself

You can skip the session and do it by hand:

```pith
import std.term.tty as tty

fn main() -> Int!:
    if not tty.is_tty(0):
        fail "run this in a terminal"
    tty.raw_enter()
    defer tty.restore()
    size := tty.size()!
    tty.write_str("{size.0} columns, {size.1} rows. Press a key.\r\n")!
    key := tty.read(16, 5000)!
    tty.write_str("{key.len()} bytes\r\n")!
    return 0
```

| Call | What it does |
| --- | --- |
| `is_tty(fd)` | Whether it's a terminal. 0 is input and 1 is output |
| `raw_enter()` | Sends you each key as it's pressed, without showing it. Ctrl-C arrives as byte 3 |
| `restore()` | Undoes that. You can call it more than once |
| `size()` | Columns and rows right now |
| `read(max, timeout_ms)` | Waits for input. -1 waits forever |
| `write(data)`, `write_str(text)` | Writes exactly what you give it, with no newline |

An empty result from `read` means the time ran out. An error means the terminal is gone.

In this mode, a new line needs `\r\n`.

### Turn bytes into keys

If you read the bytes yourself, a parser makes events out of them:

```pith
import std.bytes as bytes
import std.term.input as input

fn main():
    p := input.parser()
    typed := bytes.from_string_utf8("a\t" + chr(3) + chr(27) + "[A")
    for ev in input.feed(p, typed):
        print(input.describe(ev))
```

```
key:a
key:tab
key:ctrl+c
key:up
```

It keeps the start of an unfinished sequence for the next `feed`. A lone Esc looks like
one of those, so when a read times out and `input.pending(p)` is true, call
`input.flush(p)` to get the key.

## Related reading

- [Terminal apps](tui.md): layouts, widgets and an event loop.
- [Markdown](markdown.md#in-the-terminal): printing a formatted document.
- [Signals](signals.md): what a session takes over.
- [How the terminal layer works](internals/terminal.md): for people working on it.
