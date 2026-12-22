# Terminal apps

`std.term.app` runs full-screen terminal programs. You write a struct that holds the
state, say what each key does, and return the screen as a string. It handles the
terminal, the timers and the drawing.

`std.term.style` lays out text in boxes, and `std.term.ui` has the widgets: lists, tables,
text fields and more.

## Write an app

```pith
import std.term.app as app
import std.term.input as input
from std.term.app import App, Cmd
from std.term.input import Event

enum Msg:
    Add
    Halt

struct Counter:
    mut count: Int

impl App for Counter:
    type Msg = Msg

    fn init() -> Cmd[Msg]:
        return app.nothing[Msg]()

    fn on_event(ev: Event) -> Cmd[Msg]:
        if let Event.KeyPress(k) = ev:
            match input.key_name(k):
                "+" => return self.update(Msg.Add)
                "q" => return self.update(Msg.Halt)
                _ => return app.nothing[Msg]()
        return app.nothing[Msg]()

    fn update(msg: Msg) -> Cmd[Msg]:
        match msg:
            Msg.Add =>
                self.count += 1
            Msg.Halt =>
                return app.quit[Msg]()
        return app.nothing[Msg]()

    fn view() -> String:
        return "count: {self.count}   (+ to add, q to quit)"

fn main() -> Int!:
    return app.run(Counter(count: 0))!
```

An app has four methods:

| Method | When it runs |
| --- | --- |
| `init()` | Once, at the start |
| `on_event(ev)` | For each key, paste, resize or other [event](terminal.md#events). Usually it picks a message and calls `update` |
| `update(msg)` | When a message arrives. This is where the state changes |
| `view()` | After every change. Return the whole screen, and only the lines that changed are drawn |

`Msg` is your own type. It's a list of the things that can happen in your app.

Ctrl-C quits, unless you say otherwise in [the options](#change-how-it-runs).

**Note:** put a space on a line you want blank. Empty lines are dropped from a view, and
from text you give a style, a viewport or a textarea.

## Do something later

The first three methods return a command, which tells the app what to do next:

| Command | What it does |
| --- | --- |
| `app.nothing[Msg]()` | Nothing |
| `app.quit[Msg]()` | Quits |
| `app.emit(msg)` | Sends another message right away |
| `app.after(ms, f)` | Sends one message after a while |
| `app.every(ms, f)` | Sends a message again and again |
| `app.perform(f)` | Runs a function, and sends what it returns |
| `app.batch([...])` | Several of these |

The function you give a timer gets the time, and returns the message:
`app.every(90, fn(now: Int) => Msg.Tick)`.

For `perform`, return a message for a failure as well. There's nowhere else for the
error to go.

**Important:** everything runs on one task, so a slow `perform` freezes the screen until
it's done. Keep it short.

## Lay out the screen

A style colors text, puts space around it and draws a border:

```pith
import std.term.style as style

fn main():
    box := style.new().pad(1).border(style.BORDER_NORMAL)
    orders := box.render("orders\n1,204")
    errors := box.render("errors\n3")
    print(style.join_h([orders, errors], style.TOP))
```

```
┌────────┐┌────────┐
│        ││        │
│ orders ││ errors │
│ 1,204  ││ 3      │
│        ││        │
└────────┘└────────┘
```

Each method returns a new style, so you can keep a base and build on it.

| Method | What it sets |
| --- | --- |
| `fg(color)`, `bg(color)` | Colors: 0 to 255, or `ansi.rgb(r, g, b)` |
| `bold()`, `dim()`, `italic()`, `underline()`, `reverse()`, `strike()` | Text styles |
| `pad(n)`, `padding(top, right, bottom, left)` | Space inside the border |
| `margin(top, right, bottom, left)` | Space outside it |
| `border(kind)`, `border_fg(color)` | `BORDER_NORMAL`, `BORDER_ROUNDED`, `BORDER_DOUBLE`, `BORDER_THICK` or `BORDER_NONE` |
| `min_width(n)`, `min_height(n)` | The smallest size of the text area |
| `align(side)` | `LEFT`, `CENTER` or `RIGHT` |
| `render(text)` | Gives you the result |

To put blocks together:

- `style.join_h(blocks, side)` sets them next to each other, lined up at the `TOP`,
  `MIDDLE` or `BOTTOM`.
- `style.join_v(blocks, side)` stacks them, lined up `LEFT`, `CENTER` or `RIGHT`.
- `style.place(block, width, height, across, down)` puts one in a bigger space.
- `style.measure(block)` tells you the columns and lines it takes.

Sizes are what you see on screen. `日本` is four columns wide, and colors take no room.

## Use a widget

Every widget draws itself as a string, so you can print one to see it:

```pith
import std.term.app as app
import std.term.ui as ui

fn main():
    keys := [app.binding(["q"], "q", "quit"), app.binding(["up", "k"], "↑/k", "up")]
    print(ui.tabs(["jobs", "logs"], 0, 20))
    jobs := ui.list_view(["build", "test"], 2)
    print(ui.block().with_title("jobs").render(jobs.view(12)))
    print(ui.progress(10).view(0.4))
    print(ui.help_short(keys, 40))
```

```
[jobs]  logs 
┌─jobs──┐
│> build│
│  test │
└───────┘
████░░░░░░ 40%
q quit • ↑/k up
```

### Show something

| Widget | What it does |
| --- | --- |
| `ui.wrap(text, cols)` | Wraps text to a width. Runs of spaces become one |
| `ui.paragraph(spans, cols)` | The same, for text with several styles. Make the pieces with `ui.span(text)` and `ui.styled(text, style)` |
| `ui.block()` | A border, with `.with_title(text)`, `.with_border(kind)` and `.with_style(style)`, then `.render(text)` |
| `ui.progress(cols)` | A bar. `.view(0.4)` draws it at 40% |
| `ui.spinner()` | Something that turns. Call `.advance()` from an `app.every`. `ui.spinner_with(frames)` takes your own |
| `ui.tabs(titles, active, cols)` | A row of tabs |
| `ui.help_short(bindings, cols)`, `ui.help_full(bindings, cols)` | Key help, on one line or in a list |

A binding is a list of keys and its help text. Check a key with `binding.matches(k)`, and
your help always says what the keys do.

### Move and choose

Keep these in your struct. Pass them each key with `.key(k)`, which returns whether they
used it, then read what you need:

| Widget | Keys | What to read |
| --- | --- | --- |
| `ui.list_view(items, rows)` | Arrows, `j`, `k`, Home, End, Page Up, Page Down | `selected()`, `selected_index()` |
| `ui.table(headers, rows, visible)` | Arrows, `j`, `k`, Home, End | `selected_row()` |
| `ui.viewport(cols, rows)` | The same keys as a list | `at_bottom()`, `percent()` |

Draw a list with `.view(cols)`, and the others with `.view()`.

`set_items` replaces what's in a list, and `set_content` what's in a viewport. A
viewport also has `scroll_to`, `scroll_by`, `to_top` and `to_bottom`. A table fits its
columns to what's in them, or to `.with_widths([...])`, where 0 means automatic.

### Take text

- `ui.text_input(cols)` is one line. Set its `placeholder`, or `masked` for a password.
- `ui.textarea(cols, rows)` is several lines. `value()` gives you the text.

Both take `.key(k)`, `.paste(text)` for a `Paste` event, and `set_value(text)`.

**Note:** `text_input` can't give you its text yet, only draw it. Until it can, use
`ui.textarea(cols, 1)`, and handle Enter yourself before you pass the key on.

A textarea has no undo, selection, clipboard or soft wrap.

### Move between widgets

`ui.focus_ring(count)` remembers which widget is active. Call `next()` or `prev()` on
Tab, and send keys to the one at `ring.active`.

`focus()` and `blur()` on a list, an input or a textarea show and hide its cursor. For a
table, set `focused`. They only change how it looks: a blurred widget still acts on any
key you send it.

`examples/tui_demo.pith` puts all of this together. Run it with
`pith run examples/tui_demo.pith`.

## Test your app

`app.drive` runs an app on a list of events, with no terminal. You get each screen as a
string:

```pith no-check
test "plus adds one and q quits":
    plus := Event.KeyPress(input.Key(code: input.KeyCode.Char("+"), mods: 0))
    q := Event.KeyPress(input.Key(code: input.KeyCode.Char("q"), mods: 0))
    result := app.drive(Counter(count: 0), [plus, q])
    assert(result.frames[1].starts_with("count: 1"))
    assert(result.quit)
```

The first frame is the one before any event. Functions you gave to `perform` do run, and
timers don't.

## Change how it runs

```pith no-check
opts := app.runopts()
opts.ctrl_c_quits = false
opts.session_options.mouse = true
app.run_with(Counter(count: 0), opts)!
```

| Option | What it does | Default |
| --- | --- | --- |
| `ctrl_c_quits` | Quits on Ctrl-C. When it's off, your app gets the key | on |
| `max_chain` | How many messages one event can lead to before the rest are dropped | 64 |
| `session_options` | The [terminal options](terminal.md#options), such as the mouse | |

An app takes over signals, so it can't share a program with `shutdown.on_signals`. After a
crash, you may need to [reset your terminal](terminal.md#if-your-program-crashes).

## Related reading

- [Terminals](terminal.md): events, colors and what's under all this.
- [Unicode](unicode.md): why a width in columns isn't a count of characters.
- `examples/tui_counter.pith` and `examples/tui_widgets.pith`: small programs to copy
  from.
