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
| `fs.write_new(path, data)` | Creates the file. Fails if something is there already, even a link |
| `fs.write_atomic(path, text)`, `fs.write_bytes_atomic(path, data)` | Writes a temporary file, then renames it into place |

Use `write_atomic` for anything another program might be reading. It sees the old file
or the whole new one.

`write_atomic` gives the new file the permissions and the group of the file that it
replaces. A program that runs as root also keeps the owner. Otherwise, the new file belongs
to the user who runs the program. If the program can't set the group, the new group and all
other users get only the permissions that both had before. A file that is replaced loses its
setuid, setgid and sticky bits, and its access control list.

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

## Positional and batch reads

When you want slices out of a regular file without a shared seek position, open a
`ReadFile` and read at offsets with `pread(2)`:

```pith
import std.bytes as bytes
import std.fs as fs

fn main() -> Int!:
    fs.write("sample.txt", "abcdefghij")!
    rf := fs.open_read("sample.txt")!
    defer rf.close()
    head := rf.pread(0, 4)!
    buf := bytes.buffer()
    n := rf.pread_into(buf, 6, 4)!
    print("{rf.size} {head.to_string_utf8()!} {n} {buf.string()}")
    return 0
```

```
10 abcd 4 ghij
```

`open_read` opens with `O_NONBLOCK` and checks `fstat`, so directories, FIFOs, sockets
and devices fail instead of blocking. `open_read_nofollow` adds `O_NOFOLLOW` and also
refuses a trailing symlink. `rf.size` is the file's length when it was opened.
`pread_into` replaces what a `ByteBuffer` has, and uses its memory again.

Several tasks can use one `ReadFile` or `FileStream`, and any of them can close it. A read
or a write that is already running finishes first. After that, each call fails with
`the file is closed`, and a second `close()` does nothing. A file that nobody closes is
closed with the last use of its value.

| Call | What it does |
| --- | --- |
| `fs.open_read(path)` | Opens a regular file for `pread` / `pread_into` |
| `fs.open_read_nofollow(path)` | The same, refusing a trailing symlink (`O_NOFOLLOW`) |
| `fs.read_bytes_range(path, offset, max_len)` | One-shot positional read from a regular file |
| `fs.read_bytes_batch(paths)` | Reads a list of regular files at once, which is faster than one call for each small file; missing entries, non-regular files and files over 64 MiB return empty `Bytes`, and so does everything after the first 256 MiB |
| `fs.read_dir_files(dir_path, names)` | Opens `dir_path` once and reads single-component names with `openat(O_NOFOLLOW \| O_NONBLOCK)`; traversal names, symlinks, non-regular files and oversized entries return empty `Bytes` |

## Directories and file trees

For listing and sizing directory trees:

| Call | What it does |
| --- | --- |
| `fs.read_dir(path)`, `fs.read_dir_nofollow(path)` | Direct entries as `Entry` (`path`, `name`, `is_dir`, `is_link`, `size`), following or not following symlinks |
| `fs.list_typed(path)`, `fs.list_typed_nofollow(path)` | Same shape with `size` set to 0 (no per-file `stat` for regular files and directories) |
| `fs.list_regular_entries(path)` | Only regular files and real directories, skipping symlinks and special files |
| `fs.dir_slab(path, flags)` | Packed binary directory listing (`flags`: `1` = size, `2` = follow symlinks, `4` = skip symlinks/special files, `8` = hardlink `(dev, ino)` with size) |
| `fs.tree_usage(path, max_depth)` | Recursive apparent byte size (depth clamped to `0..=128`), deduplicating hardlinked regular files by `(dev, ino)`; returns `-1` on signed 64-bit overflow |
| `fs.tree_usage_dedup(path, max_depth)` | Returns `[unique_total: i64 LE]` plus 24-byte `[dev, ino, size]` (`u64 LE`) records for files with `nlink > 1` so callers can deduplicate across roots |
| `fs.walk(path)` | Preorder tree walk; fails past depth 128 |
| `fs.walk_contained(path)` | Tree walk for packaging or serving a directory safely |
| `fs.copy(from, to)` | Copies one file |
| `fs.copy_tree(from, to)` | Recursive tree copy; fails past depth 128 |

Symlinks are handled deliberately across tree operations:

- `fs.walk` lists a symlink as the file or directory it points to, omits broken links, and
  never descends into symlinked directories (so directory cycles cannot fan out).
- `fs.walk_contained` requires every symlink to resolve to a regular file inside
  `fs.real_path(root)`, failing on broken links, links to directories, links outside the
  root, or links to non-regular files (such as FIFOs or devices).
- `fs.copy_tree` copies a symlink to a regular file as that file, fails on a symlink to a
  directory or a broken symlink, and skips non-regular files (FIFOs, sockets, devices,
  including symlinks pointing to them).

`fs.copy` and `fs.copy_tree` give a new file or directory the permissions of the original,
minus the umask, as `cp` does. A target that already exists keeps its permissions. The same
rule applies to the files that `std.archive` extracts, and to `compress_file` and
`decompress_file` in `std.compress`.

A file name that isn't valid UTF-8 is listed with the replacement character (U+FFFD) in the
place of the invalid bytes, so that name doesn't lead back to the file. `fs.remove_tree`,
`fs.tree_usage` and `fs.tree_usage_dedup` handle such files, since they work with the original
names.

For pattern-based file discovery with `std.glob`, see
[Command-line tools](tooling_stdlib.md#find-files).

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
| `.run_attached()` | The exit status. The program uses your terminal, or whatever your input and output are |
| `.start_attached()` | A running process that does the same |

The error from `.output_checked()` and `.text()` has the same three fields. If the program
couldn't start, its `status` is -1.

If a signal ended the program, the status is 128 plus the signal's number. A program can
exit with such a status by itself too. To tell the two apart, start it, wait for it, and
call `child.signal()`, which is `none` when no signal ended it.

`child.wait()` waits for the program to end. `child.try_wait()` doesn't: it is `none` while
the program runs, and the status after that.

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
for it. A task that waits in `child.wait()` then gets -1, and one that waits to read its
output gets an error.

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
| `io.BytesReader` | `read_bytes(max_bytes) -> Bytes!`, and `read_bytes_ctx(ctx, max_bytes)`, which has a default |
| `io.BytesWriter` | `write_bytes(data) -> Int!`, and `write_bytes_ctx(ctx, data)`, which has a default |
| `io.Closer` | `close()` |
| `io.Flusher` | `flush() -> Int!` |

`io.buffered_reader` and `io.buffered_bytes_reader` take a `BytesReader`, and
`io.buffered_writer` and `io.buffered_bytes_writer` take a `BytesWriter`. All four take a
buffer size, and 0 means 4096 bytes. `io.read_all_bytes`, `io.read_exact_bytes`,
`io.write_all_bytes` and `io.copy_bytes` work with your own types too.

The default `read_bytes_ctx` looks at the context once and then reads. If a read of your
type can wait, give it its own version that waits with `io.wait_blocking(ctx, is_ready)`.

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
