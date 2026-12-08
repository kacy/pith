# Packages and Dependencies

Pith has decentralized package management with no central registry. Packages are
referenced directly by local path, Git repository URL, or HTTPS tarball URL, and
locked deterministically in `pith.lock` using normalized directory-tree SHA-256
hashes.

## Quick start

Scaffold a new package:

```sh
pith new myapp
cd myapp
pith check
pith test
```

`pith new` creates `pith.toml`, `lib.pith` (with a starter test), `Makefile`,
`README.md`, `.gitignore`, and `AGENTS.md`. The generated `AGENTS.md` is a
zero-prior-knowledge guide for coding agents covering the build/check/test
loop, language rules, the standard library map, and `pith doc` / `pith package`
discovery.

Inside any directory containing `pith.toml`, `pith check`, `pith build`,
`pith run`, and `pith test` default to the package's `root` file (`lib.pith`
unless set otherwise) when no source file argument is given.

Add dependencies:

```sh
# Local sibling package (resolved live)
pith package add ../greeter

# Git repository with a SemVer range (resolved with MVS)
pith package add https://github.com/org/utils.git --version "^1.2.0"

# Git repository pinned to a branch, tag, commit SHA, or monorepo subdir
pith package add https://github.com/org/mono.git --branch main --subdir packages/http_extra
pith package add https://github.com/org/utils.git --tag v1.4.0
pith package add https://github.com/org/utils.git --rev a1b2c3d4e5f6

# Release tarball URL (auto-computes and pins sha256 directory hash)
pith package add https://github.com/org/lib/archive/refs/tags/v1.0.0.tar.gz --as mylib
```

## Manifest (`pith.toml`)

A package manifest declares metadata, direct dependencies, and optional
graph-wide overrides:

```toml
[package]
name = "myapp"
version = "0.1.0"
description = "Example service"
root = "main.pith"
license = "MIT"
pith = ">=0.2.17"

[dependencies]
# Local path dependency (read live from disk unless vendored into .pith/vendor/)
greeter = { path = "../greeter" }

# Git dependency with a SemVer range (Go-style Minimal Version Selection)
utils = { git = "https://github.com/org/utils.git", version = "^1.2.0" }

# Git dependency tracking a branch inside a monorepo subdirectory
sub = { git = "https://github.com/org/mono.git", branch = "main", subdir = "pkgs/sub" }

# Git dependency pinned to a tag or exact commit SHA
exact = { git = "https://github.com/org/exact.git", tag = "v2.0.1" }
pinned = { git = "https://github.com/org/pinned.git", rev = "0123456789abcdef0123456789abcdef01234567" }

# HTTPS tarball (.tar.gz / .tgz / .tar) verified by normalized directory hash
archive = { url = "https://example.com/lib-1.0.0.tar.gz", hash = "sha256-..." }

[overrides]
# Redirect any direct or transitive dependency named `utils` to a local checkout
utils = { path = "../local-utils" }
```

### `[package]` fields

- `name`: package identifier (used as default import name and in `pith.lock`).
- `version`: SemVer string (defaults to `"0.0.0"` if omitted on dependencies).
- `root`: entry module path relative to the package root (default `"lib.pith"`).
- `description`, `license`: optional metadata displayed by `pith package inspect`.
- `pith`: optional minimum compiler version range (for example `">=0.2.17"`).
  Resolution fails with a clear error if the active compiler does not satisfy it.

### Dependency sources

Each entry in `[dependencies]` (or `[overrides]`) specifies exactly one source:

1. **`path`**: Local directory relative to the declaring package's `pith.toml`.
   Path dependencies are resolved live so edits take effect immediately without
   copying files (unless vendored into `.pith/vendor/`, which takes precedence).
2. **`git`**: Remote or local Git repository. Accepts at most one selector:
   - `version`: SemVer range resolved across repository tags via MVS.
   - `tag`: specific Git tag (annotated tags resolve to their peeled commit SHA).
   - `branch`: Git branch name, pinned to an exact commit SHA in `pith.lock`
     until explicitly advanced with `pith package update`.
   - `rev`: exact commit SHA.
   - *(none)*: default repository `HEAD`, pinned in `pith.lock`.
   - Optional `subdir`: relative subdirectory inside the repository for monorepos.
3. **`url`**: Pure-Pith HTTPS archive download (`.tar.gz`, `.tgz`, or `.tar`).
   - Supports optional `hash = "sha256-..."` and `subdir`.
   - Single enclosing top-level archive directories (like GitHub's `repo-1.0.0/`)
     are stripped automatically on extraction.

Both inline tables (`dep = { git = "...", version = "^1.0.0" }`) and subtables
(`[dependencies.dep]`) are supported, along with `"../path"` shorthand for local
path dependencies.

## Version ranges and Minimal Version Selection (MVS)

When multiple packages in the dependency graph depend on the same Git repository
using `version` ranges (or SemVer `tag`s), Pith resolves them using Go-style
Minimal Version Selection: it picks the **lowest** SemVer tag that satisfies
every active constraint across the entire graph.

Supported version range syntax:

- Bare minimum (Go-style compatible range): `"1.2.0"` (same as `"^1.2.0"`).
- Caret: `"^1.2.3"` (`>=1.2.3, <2.0.0`), `"^0.2.3"` (`>=0.2.3, <0.3.0`),
  `"^0.0.3"` (`>=0.0.3, <0.0.4`).
- Tilde: `"~1.2.3"` (`>=1.2.3, <1.3.0`).
- Comparators (comma-separated AND): `">=1.2.0, <2.0.0"`.
- Exact: `"=1.2.3"`.
- Wildcard: `"*"`, `"1.*"`, `"1.2.*"`.

Pre-release tags (such as `1.2.3-rc.1`) only match ranges that explicitly name a
pre-release on the same `major.minor.patch` tuple.

Because MVS selects a single version per repository across the build, nominal
types from shared dependencies stay identical across package boundaries. If two
packages require incompatible ranges (for example `^1.0.0` and `^2.0.0`) or
conflicting raw `rev`/`branch` selectors, resolution fails with a diagnostic
listing the conflicting consumers and pointing to `[overrides]`.

## Lockfile (`pith.lock`) and content hashing

`pith.lock` (`lock_version = 1`) is machine-generated and should be committed
to version control. It records the complete transitive dependency graph in
deterministic sorted order:

```toml
# generated by pith package lock — do not edit by hand
lock_version = 1

[root]
greeter = "greeter@0.1.0"
utils = "utils@1.2.0"

[[package]]
id = "greeter@0.1.0"
name = "greeter"
version = "0.1.0"
source = "path:../greeter"

[[package]]
id = "utils@1.2.0"
name = "utils"
version = "1.2.0"
source = "git+https://github.com/org/utils.git"
rev = "0123456789abcdef0123456789abcdef01234567"
hash = "sha256-..."
```

When applicable, a `[[package]]` entry also records `ref` (`"branch:<name>"`,
`"tag:<name>"`, or `"HEAD"`), `subdir = "<path>"` for monorepo subdirectories,
and a `[package.deps]` subtable mapping that package's direct dependency names
to their locked package IDs.

### Normalized directory hashing (`dirhash`)

Remote packages (`git` and `url`) are verified by hashing their extracted source
tree rather than raw compressed bytes:

- All regular files are sorted lexicographically by relative forward-slash path.
- `.git/`, `.pith/`, `.pith-build/`, `target/`, and `zig-out/` are excluded.
- Each file contributes its relative path, byte length, and SHA-256 digest to a
  manifest hashed with SHA-256 (`sha256-<64 lowercase hex chars>`).

This keeps hashes immune to tarball timestamps, file ordering, and gzip
recompression churn while detecting any modified, added, or missing file.

### Global content-addressed cache

Fetched packages are staged in a temporary directory, verified against their
expected hash, and atomically moved into the global content-addressed cache:

- `$PITH_CACHE_DIR/<hash>/` if `PITH_CACHE_DIR` is set.
- `$XDG_CACHE_HOME/pith/pkg/<hash>/` if `XDG_CACHE_HOME` is set.
- `$HOME/.cache/pith/pkg/<hash>/` otherwise.

Identical trees across projects share one cached directory on disk.

## Module isolation and direct-dependency visibility

Two compiler rules make multi-package graphs safe:

1. **Package-scoped module namespaces**: Every dependency package's modules
   compile under a canonical package-scoped prefix derived from its lockfile
   package ID. If package `mid` and package `leaf` both contain an internal
   `util.pith` with same-named structs or functions, they never collide in the
   type checker or IR emitter.
2. **Strict direct-dependency visibility**: When a `pith.lock` is present, each
   package can import only the dependencies declared in its own `pith.toml`. If
   `app` depends on `mid` and `mid` depends on `leaf`, `app` cannot import
   `leaf` directly unless `app/pith.toml` declares `leaf` (otherwise `E247`).

## Vendoring, `--frozen`, and `--offline`

- **`--frozen`** (or `PITH_FROZEN=1`): verifies that `pith.toml` and `pith.lock`
  agree and that every locked package matches its `sha256-...` dirhash on disk.
  Before fetching or vendoring, it also rejects orphan lockfile entries,
  non-40/64-character hex Git revisions, selector/ref/version drift, and forged
  transitive edges under local `path` dependencies. Never rewrites `pith.lock`
  (refused on `remove`, `update`, and `install --refresh`). Enforced on
  `pith package <cmd>`, on top-level `check`, `lint`, and `doc` via both `pith`
  and `pith_main`, and on top-level `build`, `run`, and `test` via `pith_main`
  (native `pith` invokes `ir_driver` directly for top-level `build`/`run`/`test`,
  so CI using native `pith` should run `pith package build/run/test --frozen --offline`).
- **`--offline`** (or `PITH_OFFLINE=1`): forbids all network and Git remote
  operations, resolving strictly from `.pith/vendor/` and the local cache.
  Enforced with the same scope as `PITH_FROZEN=1`: `pith package <cmd>`,
  top-level `check`, `lint`, and `doc` via both `pith` and `pith_main`, and
  top-level `build`, `run`, and `test` via `pith_main` (use
  `pith package build/run/test --frozen --offline` with native `pith`).
- **`pith package vendor`**: atomically copies every locked package into
  `.pith/vendor/` (verifying hashes). When `.pith/vendor/<id>` exists, the
  compiler prefers it over both the global cache and live local paths, enabling
  completely air-gapped builds:

```sh
pith package vendor
pith package build --frozen --offline
pith package test --frozen --offline
```

## Security properties

- **HTTPS by default**: `url` dependencies require `https://` and refuse
  `https://` to `http://` redirect downgrades unconditionally (even to
  loopback). Root manifests may use loopback `http://127.0.0.1` /
  `http://localhost` (or set `PITH_ALLOW_INSECURE_HTTP=1`) for local testing.
- **Remote trust boundary**: Transitive manifests inside remote `git` or `url`
  packages cannot declare local `path` dependencies, `file://` or local
  filesystem Git paths, or plain `http://` URLs. Only the root project's
  `pith.toml` (and `[overrides]`) can reference local host paths.
- **Hardened archive extraction**: The pure-Pith tar/gzip extractor enforces
  download (64 MiB), decompressed output (128 MiB), and file count (10,000)
  caps, skips `.git`, `.pith`, `.pith-build`, `target`, and `zig-out` entries,
  validates headers, path cleanliness (no control characters, no `//`), and
  case-insensitive file/directory collision rules in a pre-pass before writing
  to disk. It supports POSIX ustar prefixes, PAX headers (`path=` and `size=`,
  parsed in raw bytes with overflow-checked lengths), and GNU long names, and
  rejects symlinks, hardlinks, device nodes, absolute paths, and `..`
  traversal.
- **Bare-repo `git archive` (no working-tree checkout)**: Git dependencies are
  fetched into a temporary bare repository with per-scheme `GIT_ALLOW_PROTOCOL`,
  `core.symlinks=false`, `core.hooksPath=/dev/null`, `core.fsmonitor=false`,
  `submodule.recurse=false`, `protocol.ext.allow=never`,
  `GIT_LFS_SKIP_SMUDGE=1`, `GIT_TERMINAL_PROMPT=0`, and
  `--no-recurse-submodules`, verified with `git rev-parse --verify`, and
  exported via incremental bounded `git archive --format=tar` streaming
  (capped at 128 MiB) straight through the hardened tar extractor. Symlinks
  committed in Git repositories are rejected automatically and checkout
  hooks/smudge filters never execute.
- **Contained package entrypoints**: `[package].root` and `subdir` must be safe
  relative paths inside the package directory; absolute paths, `..` traversal,
  skipped dirhash segments (`.git`, `.pith`, `.pith-build`, `target`,
  `zig-out`), and leading `-` are rejected.
- **Lockfile and module isolation checks**: Lockfile loading rejects empty or
  duplicate package IDs and colliding `.pith/vendor/` directory names, and
  direct-dependency visibility (`E247`) resolves arbitrary-depth package paths
  by walking up to depth 256 with a longest-prefix containment fallback.
- **No build scripts**: Fetching or locking a package never executes untrusted
  code from the dependency.

## Command reference

```text
pith new <name>                       scaffold a new package directory
pith package add <source> [flags]     add a path, git, or url dependency and lock (rolls back pith.toml on failure)
pith package remove <name> [--offline]
                                      remove a dependency and prune pith.lock (rolls back pith.toml on failure)
pith package lock [--frozen] [--offline]
                                      resolve dependency graph and write pith.lock
pith package update [name...] [--offline]
                                      re-resolve git branches/tags/versions in pith.lock (reports diff; rejects unknown names)
pith package fetch [--frozen] [--offline]
                                      download and hash-verify all locked packages
pith package vendor [--frozen] [--offline]
                                      copy locked packages into .pith/vendor/
pith package install [--refresh] [--frozen] [--offline]
                                      resolve, fetch, and write pith.lock
pith package deps                     list dependencies and resolved locations
pith package inspect [pkg] [--api|--files]
                                      inspect current package or a direct dependency
pith package context [pkg]            emit markdown package context for agents
pith package check [--json] [--frozen] [--offline]
pith package build [-o <out>] [--frozen] [--offline]
pith package run [--frozen] [--offline]
pith package test [--frozen] [--offline] [test flags...]
pith package lint [--json] [--frozen] [--offline]
pith package doc [--json|--check] [--frozen] [--offline]
```
