# Editor setup

Pith has a [language server](lsp.md) for errors, types, completion and renaming, and
syntax highlighting files for Neovim and VS Code. This page sets both up.

You need `pith` on your `PATH`. The highlighting files and the VS Code extension are in
the [Pith repository](https://github.com/kacy/pith), so clone that too.

## Neovim

Put this in your `init.lua`. It works on Neovim 0.10 and later:

```lua
vim.filetype.add({ extension = { pith = "pith" } })

local pith_cmd = { "pith", "lsp" }

if vim.lsp.config then
  vim.lsp.config("pith", {
    cmd = pith_cmd,
    filetypes = { "pith" },
    root_markers = { "pith.toml", ".git" },
  })
  vim.lsp.enable("pith")
else
  vim.api.nvim_create_autocmd("FileType", {
    pattern = "pith",
    callback = function(args)
      vim.lsp.start({
        name = "pith",
        cmd = pith_cmd,
        root_dir = vim.fs.root(args.buf, { "pith.toml", ".git" }),
      })
    end,
  })
end
```

Then open a `.pith` file in a directory that has a `pith.toml` or a `.git`, or is inside
one that does. Press `K` on a name to see its type. To format the file, run
`:lua vim.lsp.buf.format()`.

If `pith` isn't on your `PATH`, put its full path in `pith_cmd`.

### Highlighting

The language server colors your code by itself. To have colors without it, or before it
starts, add the syntax file from your clone:

```lua
vim.opt.runtimepath:append("/path/to/pith/tooling/editors/nvim")
```

That also teaches Neovim the `.pith` extension.

## VS Code

The extension isn't in the marketplace, so run it from your clone. There's no build step:

```sh
cd tooling/editors/vscode
npm install
code --extensionDevelopmentPath="$PWD" /path/to/your/project
```

It highlights your code and starts the language server when you open a `.pith` file.

If `pith` isn't on your `PATH`, set the full path in your settings:

```json
{
  "pith.serverPath": "/home/you/pith/target/release/pith"
}
```

## Other editors

Any editor with a Language Server Protocol client can use Pith. Set the command to
`pith lsp`, the transport to stdio, and the project root to the directory with
`pith.toml`.

For highlighting, the TextMate grammar is `tooling/highlighting/pith.tmLanguage.json`.

## Troubleshooting

**Nothing happens.** The editor probably can't find `pith`. Editors you start from a menu
often have a shorter `PATH` than your terminal, so use the full path.

**You want to know if it's running.** In Neovim, run `:checkhealth vim.lsp`, or
`:LspInfo` on 0.10. It shows the command it ran.

**You want the log.** In Neovim, run `:LspLog`. In VS Code, open View, then Output, and
pick "Pith Language Server".

## Related reading

- [The language server](lsp.md): what it can do, and what it can't yet.
- [Your first program](book/first-program.md): something to open in it.
