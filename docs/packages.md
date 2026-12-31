# Packages

A Pith package is a directory with a `pith.toml` in it. You can depend on a package by
its path on your disk, its Git repository, or the HTTPS address of an archive. There's no
central registry and no account to make.

The exact versions and their hashes go into `pith.lock`, so everyone who builds your
project gets the same code.

## Start a package

```sh
pith new myapp
cd myapp
pith check
pith test
```

You get a `pith.toml`, a `lib.pith` with one test, a `Makefile`, a `README.md`, a
`.gitignore`, and a short guide to the language in `AGENTS.md`.

In a directory with a `pith.toml`, `pith check`, `pith build`, `pith run` and `pith test`
use the package's `root` file when you don't name one. For a program, create `main.pith`
and set `root = "main.pith"`.

## Add a dependency

```sh
# a directory next to this one
pith package add ../greeter

# a Git repository, by version
pith package add https://github.com/org/utils.git --version "^1.2.0"

# a branch, tag or commit
pith package add https://github.com/org/utils.git --branch main
pith package add https://github.com/org/utils.git --tag v1.4.0
pith package add https://github.com/org/utils.git --rev a1b2c3d4e5f6

# one directory of a bigger repository
pith package add https://github.com/org/mono.git --branch main --subdir packages/http_extra

# an archive
pith package add https://github.com/org/lib/archive/refs/tags/v1.0.0.tar.gz --as mylib
```

Each one updates `pith.toml` and `pith.lock`. If it fails, `pith.toml` stays as it was.

Then import it by name:

```pith no-check
import greeter

fn main():
    print(greeter.hello())
```

`--as` picks the name, and the default is the package's own. To change a version, run
`add` again with the new one. To drop the package, run `pith package remove greeter`.

**Note:** you can only import what your own `pith.toml` lists. If `mid` uses `leaf` and
you want `leaf` too, add it yourself. Otherwise the import fails with E247.

## `pith.toml`

```toml
[package]
name = "myapp"
version = "0.1.0"
description = "Example service"
root = "main.pith"
license = "MIT"
pith = ">=0.2.17"

[dependencies]
greeter = { path = "../greeter" }
utils = { git = "https://github.com/org/utils.git", version = "^1.2.0" }
archive = { url = "https://example.com/lib-1.0.0.tar.gz", hash = "sha256-..." }
```

| `[package]` field | What it does |
| --- | --- |
| `name` | The name others import it by |
| `version` | A version such as `0.1.0`. In a dependency, a missing one counts as `0.0.0` |
| `root` | The main file, relative to the package. The default is `lib.pith` |
| `pith` | The Pith versions it works with, such as `>=0.2.17`. Locking fails on any other |
| `description`, `license` | Shown by `pith package inspect` |

### Dependency fields

Each dependency has one source: `path`, `git` or `url`.

| Field | Goes with | What it does |
| --- | --- | --- |
| `path` | | A directory, relative to this `pith.toml`. Edits there take effect right away |
| `git` | | A Git repository, over HTTPS or SSH |
| `version` | `git` | A range of versions, matched against the repository's tags |
| `tag` | `git` | One tag |
| `branch` | `git` | A branch, held at one commit until you run `update` |
| `rev` | `git` | One commit |
| `url` | | A `.tar.gz`, `.tgz` or `.tar` over HTTPS |
| `hash` | `url`, `git` | The hash to expect. `add` fills it in for a `url` |
| `subdir` | `git`, `url` | The directory the package is in |

Use at most one of `version`, `tag`, `branch` and `rev`. With none of them, you get the
repository's default branch, held at one commit.

If an archive has a single directory at the top, as GitHub's do, it's stripped for you.

You can also write `greeter = "../greeter"` for a path, or give a dependency its own
`[dependencies.greeter]` table.

## Version ranges

| You write | You accept |
| --- | --- |
| `1.2.0` | The same as `^1.2.0` |
| `^1.2.3` | `>=1.2.3, <2.0.0` |
| `^0.2.3` | `>=0.2.3, <0.3.0` |
| `^0.0.3` | `>=0.0.3, <0.0.4` |
| `~1.2.3` | `>=1.2.3, <1.3.0` |
| `>=1.2.0, <2.0.0` | Both conditions |
| `=1.2.3` | Only that version |
| `*`, `1.*`, `1.2.*` | Anything that fits |

A pre-release such as `1.2.3-rc.1` only matches a range that names a pre-release of the
same version.

**Important:** you get the lowest version that fits, as in Go. With tags `v1.0.0` and
`v1.2.0`, `^1.0.0` gives you 1.0.0. To move up, raise the number.

### When two packages want the same one

A build has one version of each Git repository that's picked by `version` or `tag`. Pith
takes the lowest that suits everybody. If you ask for `^1.0.0` of `leaf` and `mid` asks
for `^1.1.0`, you both get 1.1.0.

If nothing suits everybody, you get an error that names who asked for what:

```
error: version conflict for https://github.com/org/leaf.git (requested by mid@0.4.0, app): no version satisfies all constraints (^1.1.0 AND ^2.0.0); available tags: v1.0.0, v1.1.0, v1.3.0, v2.0.0. Use [overrides] in root pith.toml if needed
```

### Replace a package everywhere

An override in your own `pith.toml` applies to the whole build, including your
dependencies' dependencies. Use it to settle a conflict, or to try a local fix:

```toml
[overrides]
leaf = { path = "../leaf" }
```

Then run `pith package lock`.

## `pith.lock`

Commit this file, and don't edit it by hand. It records the commit and the hash of every
package in the build:

```toml
[[package]]
id = "utils@1.2.0"
name = "utils"
version = "1.2.0"
source = "git+https://github.com/org/utils.git"
rev = "0123456789abcdef0123456789abcdef01234567"
hash = "sha256-..."
```

The hash covers the package's files and their paths, so packing the same files again
doesn't change it. It leaves out `.git`, `.pith`, `.pith-build`, `target` and `zig-out`.

To move branches forward and look at tags again, run `pith package update`, or name the
packages: `pith package update utils`. It prints what changed.

After you clone a project, run `pith package fetch`.

### Where packages go

Downloads are kept in one cache for all your projects. It's the first of these that
applies:

1. `$PITH_CACHE_DIR`
2. `$XDG_CACHE_HOME/pith/pkg`
3. `$HOME/.cache/pith/pkg`

## Build in CI or without a network

To keep a copy of every dependency in your project, run:

```sh
pith package vendor
```

They go into `.pith/vendor/`, and builds use that copy before anything else. That
includes your `path` dependencies, so run it again after you edit one, or delete the
directory.

A package with a `path` in `[overrides]` is the exception: builds always use that
directory, so it has to exist wherever you build.

Then build from those files only:

```sh
pith package build --frozen --offline
pith package test --frozen --offline
```

| Flag | Environment variable | What it does |
| --- | --- | --- |
| `--frozen` | `PITH_FROZEN=1` | Stops if `pith.lock` doesn't match `pith.toml`, or a package doesn't match its hash. Never writes `pith.lock` |
| `--offline` | `PITH_OFFLINE=1` | Uses `.pith/vendor/` and the cache, and no network |

The flags work on `pith package` commands. For `pith check`, `build`, `run`, `test`,
`lint` and `doc`, set the variables. `remove`, `update` and `install --refresh` refuse
`--frozen`, because changing the lockfile is their job.

**Important:** use `--frozen` in CI. Hashes are checked when a package is fetched or
vendored and under `--frozen`. A plain `pith run` doesn't check them again.

## Publish a package

Push it to a Git repository and tag it, such as `v1.2.0`.

**Important:** set `version` in `pith.toml` to match the tag. If they differ, `--frozen`
fails for everyone who depends on that version:

```
error: --frozen: locked version '1.2.0' for 'greeter@1.2.0' does not match manifest version '0.1.0'
```

## What Pith does to keep you safe

- **No build scripts.** Locking or fetching a package never runs code from it. That
  includes Git hooks and filters.
- **No plain HTTP.** Archives come over `https://`, and a redirect from there to `http://`
  is refused. For testing, your own `pith.toml` can use `http://` on `localhost` or
  `127.0.0.1`, and `PITH_ALLOW_INSECURE_HTTP=1` allows it for other hosts.
- **No reaching into your disk.** A package you downloaded can't point at a local path, a
  `file://` address or plain `http://`. Only your own `pith.toml` can.
- **Careful unpacking.** An archive can be 64 MiB to download, 128 MiB unpacked and 10,000
  files. Symlinks, hard links, device files, absolute paths and `..` are refused, in
  archives and in Git repositories.
- **Files stay in the package.** `root` and `subdir` can't be absolute or contain `..`.

A matching hash tells you the code is what was locked. It doesn't tell you the code is
good, so read what you depend on.

## Commands

| Command | What it does |
| --- | --- |
| `pith new <name>` | Make a new package |
| `pith package add <source>` | Add a dependency. Takes `--as`, `--version`, `--tag`, `--rev`, `--branch`, `--subdir` and `--hash` |
| `pith package remove <name>` | Remove one |
| `pith package lock` | Work out versions and write `pith.lock` |
| `pith package update [name...]` | Look for newer commits on branches, and check tags again |
| `pith package fetch` | Download what's in `pith.lock`, and check hashes |
| `pith package install [--refresh]` | Lock and fetch in one step |
| `pith package vendor` | Copy dependencies into `.pith/vendor/` |
| `pith package deps` | List dependencies and where they are |
| `pith package inspect [name]` | Show a package's details, files and public functions. `--api` or `--files` shows only those |
| `pith package context [name]` | Print the same as Markdown, with the commands |
| `pith package check`, `build`, `run`, `test`, `lint`, `doc` | Run that command on the package's `root` |

`check` and `lint` take `--json`. `build` takes `-o <file>`. `doc` takes `--json` or
`--check`. `test` takes [the test flags](testing.md#options).

## Related reading

- [Modules and tests](book/modules-and-tests.md): splitting a program into files, before
  you need a package.
- [Testing](testing.md): what `pith package test` runs.
- [How packages are resolved and fetched](internals/packages.md): hashing, extraction and
  Git settings in detail.
