# Your first program

Pith runs on Linux and macOS, on x86_64 and arm64. To install it, run:

```sh
curl -fsSL https://pithlang.org/install.sh | sh
```

The script puts everything in `~/.pith` and prints a line to add to your
`PATH`. If you'd rather read a script before piping it into a shell, open the
URL in a browser first. It's short.

You also need a C compiler, because Pith uses `cc` to link. On macOS that's the
Xcode command line tools (`xcode-select --install`). On Linux it's GCC or Clang.

## Say something

Save this as `hello.pith`:

```pith
fn main():
    print("nothing to report")
```

Then run it:

```sh
pith run hello.pith
```

```
nothing to report
```

`fn main()` is where a program starts. The body is indented four spaces, and
the block ends when the indentation does.

## Keep the binary

`pith run` compiles to a temporary file, runs it and cleans up. To keep the
result, build it:

```sh
pith build hello.pith
./hello
```

`hello` is an ordinary native executable. You can copy it to another machine
with the same operating system and architecture, and that machine doesn't need
Pith installed. On Linux, build on the older of the two systems, because the
binary uses the system C library.

## The commands you'll use

| Command | What it does |
|---|---|
| `pith run file.pith` | Compile and run |
| `pith check file.pith` | Look for mistakes without building |
| `pith build file.pith` | Produce a binary |
| `pith test file.pith` | Run the tests in the file |
| `pith fmt file.pith` | Format the file in place |
| `pith lint file.pith` | Point out things that compile but look wrong |

`pith fmt` has no settings. There's one style, so there's nothing to argue
about.

If you use Neovim or VS Code, take five minutes to set up the language server.
[Editor setup](../editors.md) has both.

Next, some values to print.
