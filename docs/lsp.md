# The language server

`pith lsp` gives your editor what it needs to understand Pith: errors as you type, types
when you hover, and a rename that finds every use. It uses the compiler itself, so your
editor and `pith check` always agree.

Your editor starts it for you. [Editor setup](editors.md) has the few lines you need for
Neovim and VS Code. Any other editor with a Language Server Protocol client works too: run
the command `pith lsp`, over stdio.

## What you get

| Feature | What it does |
| --- | --- |
| Errors | Shows what `pith check` would, 300 ms after you stop typing. Works on text you haven't saved |
| Hover | The type of what's under the cursor, and the comment above a function, struct, enum or interface |
| Go to definition | Jumps to where something is declared, in another file too |
| Find references | Every use of a name, in this file and the ones it imports |
| Rename | Changes a name everywhere it's used |
| Completion | Fields and methods after a `.`, and names and keywords anywhere else |
| Signature help | The parameters of the function you're calling, with the current one marked |
| Inlay hints | The type after `x :=` |
| Formatting | The same as `pith fmt` |
| Quick fixes | Adds a missing `mut` |
| Symbols | The functions, structs, enums and interfaces in a file, or a search across the file and its imports |
| Highlighting | Colors that keep working while the file doesn't parse |

You see up to 20 errors per file at a time. A completion list or a symbol search has up to
200 entries.

A syntax error shows up first, because it doesn't wait for the full check.

## What it can't do yet

### Rename

- It works for local names, parameters, functions, globals, structs, enums, interfaces and
  type aliases. A type is renamed in annotations, patterns and imports too.
- It refuses methods, struct fields, module names and functions called through a module,
  such as `sites.load`. Your editor says there's nothing to rename.
- It doesn't change strings or comments.

Fix any errors first. Rename can miss a line that has one.

### Completion and signature help

- Completion uses the last version of the file that parsed, so it can lag right after an
  edit.
- After a long chain or an index, it may offer every method it knows.
- Signature help works for functions, and not for methods. The opening `(` has to be on
  the same line as your cursor.

### What it can see

- It knows the file you have open and everything that file imports. Find references and
  symbol search don't look at the rest of your project.
- If you change a function's public signature, other open files that use it are checked
  again. Changing a private function or global that no public generic function calls only
  checks the file you edited. A file that isn't open is checked when you open it.
- The server caches import closures for up to 8 open files (`PITH_LSP_CACHE_ENTRIES`
  overrides the limit), so switching between open files reuses their checked imports.
  When an imported file changes, unchanged imports reuse their cached ASTs and any
  checked leading prefix before the edited module is restored from a checkpoint, so
  only the edited module and what follows it in dependency order are checked again.

## When something is wrong

The server writes its log to stderr. [Troubleshooting](editors.md#troubleshooting) says
where your editor keeps it.

To see how long each check takes, set `PITH_LSP_TIMING=1` where your editor starts. With
`PITH_LSP_TIMING=2`, you also get a line for each module, so you can tell which one is
slow.

If hover or completion gives a strange answer, run `pith check` on the file. If that's
fine, please [open an issue](https://github.com/kacy/pith/issues) with the file.

## Related reading

- [Editor setup](editors.md): Neovim, VS Code and highlighting.
- [How the language server works](internals/lsp.md): positions, caching and the test
  transcripts, for people working on it.
