# Files and streams

Files, sockets, child processes and in-memory buffers all read and write the same way in
Pith. Learn it once with a file, and it works for the rest.

For a small file, you don't need a stream at all. `std.fs` reads or writes it in one call.
This page starts there, then covers streams, buffering, other programs and sockets.

## Read or write a whole file

```pith
import std.fs as fs

fn main() -> Int!:
    fs.write("names.txt", "zoé\nana\n")!
    fs.append("names.txt", "lee\n")!
    print("{fs.read("names.txt")!.split("\n").len()} lines")
    return 0
```

```
3 lines
```

| Call | What it does |
| --- | --- |
| `fs.read(path)` | The file as text. Fails if it isn't valid UTF-8 |
| `fs.read_bytes(path)` | The file as `Bytes` |
| `fs.write(path, text)`, `fs.write_bytes(path, data)` | Replaces the file |
| `fs.append(path, text)`, `fs.append_bytes(path, data)` | Adds to the end |
| `fs.write_atomic(path, text)`, `fs.write_bytes_atomic(path, data)` | Writes a temporary file, then renames it into place |

Use `write_atomic` for anything another program might be reading. It sees the old file
or the whole new one.

An error names the file and the reason. A missing one gives you:

```
read_file failed: notes.txt: No such file or directory (os error 2)
```

## Read a file line by line

Open the file, wrap it in a buffered reader, and ask for lines:

```pith
import std.fs as fs

fn main() -> Int!:
    fs.write("names.txt", "zoé\nana\r\n\nlee")!
    file := fs.open("names.txt")!
    defer file.close()
    lines := file.buffered_reader()
    while let line = lines.read_line_opt()!:
        print("[{line}]")
    return 0
```

```
[zoé]
[ana]
[]
[lee]
```

You get each line without its `\n` or `\r\n`, and `none` at the end. A last line without a
newline still counts.

**Note:** there's also `read_line`, which returns `""` at the end. An empty line is `""`
too, so you can't tell them apart. Use `read_line_opt` in a loop.

A buffered reader also has:

- `read(n)`: up to `n` bytes of text.
- `read_until(text)`: up to the text, which is dropped.
- `read_until_including(text)`: the same, with the text kept.

## Write a lot of small pieces

Each `write` on a file goes to the operating system. A buffered writer collects them and
sends 4 KiB at a time:

```pith
import std.fs as fs

fn main() -> Int!:
    file := fs.create("squares.txt")!
    defer file.close()
    out := file.buffered_writer()
    for i in 1..=1000:
        out.write("{i * i}\n")!
    out.flush()!
    print("{fs.size("squares.txt")!} bytes")
    return 0
```

```
6543 bytes
```

`fs.create` empties the file if it's there. `fs.open_append` adds to it.

**Important:** call `flush()` before you're done. Closing a buffered writer, or letting go
of it, throws away what it hasn't written.

## Standard input and output

`print` is enough for most output. When you want no newline, or raw bytes:

| Call | What it does |
| --- | --- |
| `io.read_stdin_all()` | Everything on standard input, as text. `io.read_stdin_bytes()` gives bytes |
| `io.prompt()` | One line from standard input |
| `io.prompt_with(message)` | Prints the message first |
| `io.write_stdout(text)`, `io.write_stderr(text)` | Writes with no newline. `io.write_stdout_bytes` and `io.write_stderr_bytes` take bytes |
| `io.std_in()`, `io.std_out()`, `io.std_err()` | The three as streams |

## Run another program

`std.os.process` starts a program and gives you what it printed:

```pith
import std.os.process as process

fn main() -> Int!:
    result := process.command("sh").args(["-c", "echo oops >&2; exit 3"]).output()!
    print("{result.status} {result.stderr_trimmed()}")
    return 0
```

```
3 oops
```

Build the command with `.arg(value)`, `.args(list)`, `.env(name, value)` and
`.cwd(path)`. There's no shell unless you ask for one, so an argument with a space or a
`;` in it is safe.

| Call | What you get |
| --- | --- |
| `.output()` | `status`, `stdout` and `stderr`, whatever the exit status |
| `.output_checked()` | The same, but a non-zero status is an error |
| `.text()`, `.text_trimmed()` | What it printed. A non-zero status is an error |
| `.run()` | The exit status. The output is thrown away |
| `.start()` | A running process |

The error from `.output_checked()` and `.text()` has the same three fields. If the program
couldn't start, its `status` is -1.

If a signal ended the program, the status is 128 plus the signal's number.

`process.run_shell(text)`, `output_shell(text)` and `start_shell(text)` do go through a
shell.

**Important:** never build a shell command out of text from a user. Use `command` and
`arg`.

### Talk to a running program

```pith
import std.io as io
import std.os.process as process

fn main() -> Int!:
    child := process.command("sort").start()!
    input := io.buffered_writer(child.stdin(), 0)
    input.write("pear\napple\n")!
    input.flush()!
    child.stdin().close()
    print(child.stdout().read_all()!.trim())
    print("exit {child.wait()}")
    return 0
```

```
apple
pear
exit 0
```

Close its stdin when you've sent everything. A program such as `sort` waits for the end of
its input before it answers.

Read its output before you call `wait()`. A program that prints a lot stops until somebody
reads it, and then neither of you moves.

`child.kill()` ends it. `child.close()` lets go of the pipes, and doesn't stop it or wait
for it.

## Open a connection

`io.connect(host, port)` gives you a TCP stream with the same methods:

```pith no-check
conn := io.connect("127.0.0.1", 6379)!
defer conn.close()
conn.set_timeout(2000)
conn.write_all("PING\r\n")!
print(conn.buffered_reader().read_line()!)
```

For HTTP, use [`std.net.http`](http_apps.md). For encryption, see [TLS](tls.md).

**Important:** a socket read waits forever by default. Call `set_timeout(ms)` on any
connection where the other side might go quiet, above all on one a stranger opened.

The timeout is for one read, and starts again on the next. A read that runs out of time
fails with the same error as a broken connection. `set_timeout(0)` waits forever again.

## `write` can stop early

`write` and `write_bytes` send once and return how many bytes went. On a socket, that
can be fewer than you gave it. The rest isn't kept anywhere, so if you ignore the count,
the end of your message is lost. A TLS connection sends at most 16 KiB at once.

`write_all` and `write_all_bytes` keep going until everything is sent. Use those. Buffered
writers already do.

Writing nothing succeeds and returns 0, unless the stream is closed.

## Give up after a while

`set_timeout` only works on sockets. A read from a child process has no timeout of its
own.

To put a limit on a whole program, pass a context to `run_ctx` or `output_ctx`:

```pith
import std.concurrent as concurrent
import std.os.process as process

fn main():
    limit := concurrent.with_timeout(concurrent.background(), 100)
    slow := process.command("sleep").arg("5").output_ctx(limit.0)
    print(slow.err.message)
```

```
deadline exceeded
```

The program is killed when time runs out.

Sockets, pipes and buffered readers and writers have `_ctx` versions of their methods
too, such as `read_ctx`, `read_all_ctx`, `read_line_ctx`, `write_all_ctx` and
`flush_ctx`. Files and in-memory streams never wait, so theirs only check the context
first. [Concurrency](concurrency.md) explains contexts.

## Bytes and characters

Sizes on this page are in bytes, and a character such as `é` takes more than one.

- `read(n)` returns up to `n` bytes, and stops early so it doesn't cut a character in
  half. If the first character alone is bigger than `n`, you get that character.
- `io.write_n(out, text, n)` writes up to `n` bytes, on the same rule. If the first
  character doesn't fit, it writes nothing.
- An empty result from a read means the end.
- Text that isn't valid UTF-8 is an error. For data that isn't text, use `read_bytes`,
  `read_all_bytes`, `read_exact_bytes(n)` and `write_all_bytes`.

## Read and write in memory

These are handy in tests, or when a function wants a stream and you have a string:

| Call | What you get |
| --- | --- |
| `io.string_reader(text)` | Reads from a string |
| `io.bytes_reader(data)` | Reads from bytes |
| `io.string_buffer()` | Collects text. Read it with `.string()` |
| `io.memory_writer()` | Collects bytes, for a function that takes an `io.BytesWriter`. Read them with `.bytes()` or `.string()` |

```pith
import std.io as io

fn main() -> Int!:
    page := io.string_buffer()
    page.write_line("# Sites")!
    page.write("- blog")!
    print(page.string())
    return 0
```

```
# Sites
- blog
```

`io.copy(reader, buffer)` copies a string reader into a string buffer. `io.copy_bytes`
does the same for bytes, and `io.copy_n` and `io.copy_n_bytes` stop after a number of
bytes.

## Write your own stream

A function that takes an interface works with every stream that has the method:

```pith
import std.io as io

struct Shout:
    inner: io.Writer

impl io.Writer for Shout:
    fn write(data: String) -> Int!:
        return self.inner.write(data.to_upper())

fn greet(out: io.Writer) -> Int!:
    return out.write("hello\n")!

fn main() -> Int!:
    greet(io.std_out())!
    greet(Shout(io.std_out()))!
    return 0
```

```
hello
HELLO
```

| Interface | Methods |
| --- | --- |
| `io.Reader` | `read(max_bytes) -> String!` |
| `io.Writer` | `write(data) -> Int!` |
| `io.BytesReader` | `read_bytes(max_bytes) -> Bytes!` |
| `io.BytesWriter` | `write_bytes(data) -> Int!` |
| `io.Closer` | `close()` |
| `io.Flusher` | `flush() -> Int!` |
| `io.TextSource` | `read_chunk(max_bytes)` and `read_chunk_ctx(ctx, max_bytes)`, for `io.buffered_reader` |
| `io.TextTarget` | `write_all(data)` and `write_all_ctx(ctx, data)`, for `io.buffered_writer` |

`io.buffered_bytes_reader` takes a `BytesReader`, and `io.buffered_bytes_writer` takes a
`BytesWriter`. All four take a buffer size, and 0 means 4096 bytes.

When you read from someone you don't trust, put a limit on it. On a buffered bytes reader,
`read_until_bytes_including_bounded(sep, cap)` fails once `cap` bytes go by without `sep`.

## When a stream closes

Files, processes, readers, writers and buffers close themselves when nothing holds them
any more. Call `close()`, or `defer` it, when you care about the moment.

- A `TcpStream` doesn't close itself. Always close the ones you open.
- A child process that's still running keeps running after you let go of it.
- `close()` twice is fine. Reading or writing after it isn't.

## Related reading

- [Text and bytes](text_and_bytes.md): moving between the two.
- [defer](defer.md): closing things on every path.
- [Signals](signals.md): stopping while something is still being written.
- [How the I/O layer is built](internals/io_foundation.md): for people working on it.
