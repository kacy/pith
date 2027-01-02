# How the language server works

This page is for people working on Pith itself. To use the feature, read
[The language server](../lsp.md).

`pith lsp` runs a language server that speaks the Language Server Protocol
over stdio. It is written in Pith, lives in `compiler/`, and reuses the
compiler's own front end, so the diagnostics an editor shows are exactly
what `pith check` reports.

## What v1 supports

- **Lifecycle**: initialize/initialized/shutdown/exit, with
  position-encoding negotiation. UTF-16 is the default, and UTF-8 is used
  when the client offers it in `capabilities.general.positionEncodings`.
- **Document sync**: incremental sync (`textDocumentSync: 2`) via
  didOpen/didChange/didSave/didClose. Each `contentChanges` entry with a
  `range` object is spliced into the open buffer in order through the
  negotiated position encoding; an entry without a range (or with a null
  range) replaces the whole buffer as a full-text fallback.
- **publishDiagnostics**: parse, import, and type errors from the real
  checker, published after a 300ms debounce. A syntax-only fast lane
  publishes parse errors ahead of it. Per file, diagnostics are capped at
  20, deduplicated by line and code, and sorted by position. A document
  whose problems disappear gets one clearing publish.
- **Hover**: the checker's inferred type for the expression at the
  cursor, as plaintext. On an identifier the text is `name: Type`,
  followed by the doc comment of the fn, struct, enum, or interface it
  resolves to when that declaration has one.
- **documentSymbol**: a flat list of top-level fn, struct, enum, and
  interface declarations.
- **Formatting**: one whole-document edit produced by the same
  formatter as `pith fmt`, or no edits when the text is already clean.
- **Definition**: go-to-definition through the checker's use-site ->
  declaration map. It covers local bindings, function calls, user method
  calls, generic calls, and qualified module calls, across module
  boundaries (the location's URI points into the imported file when the
  declaration lives there).
- **References**: all uses that resolve to the declaration under the
  cursor, sorted by (file, line, column). The declaration itself is
  included when the client sends `includeDeclaration`. The cursor may sit
  on a use or on the declaration line itself.
- **Completion**: triggered on `.` or on demand. After a `.` the
  receiver's type is looked up heuristically and its struct fields and
  methods are offered. Anywhere else, the server offers every binding
  name from the last run plus the language keywords, filtered by the word
  prefix under the cursor. Items are plain `{label, kind}`, capped at 200.
- **Semantic tokens**: full-document only and lexer-based. The document
  is re-lexed alone, so highlighting keeps working mid-edit when the
  text does not parse. The legend is `keyword`, `string`, `number`,
  `comment`, `function`, `type`, `variable`, `operator`, with no
  modifiers. The classification is `std.pith.highlight`'s, the same one
  HTML highlighting uses: an uppercase first letter is a type, a name
  that is declared after `fn` or directly followed by `(` is a
  function, anything else is a variable, and `locked`, `guard`,
  `holding`, `where` and `frozen` are keywords where a name follows
  them. Inside an interpolated string the literal pieces are strings
  and the expressions highlight as code.
- **Signature help**: triggered on `(` and `,`. The innermost
  unclosed `(` on the cursor's line names the callee, top-level
  commas before the cursor pick the active parameter, and the label
  is the declaration's own source line (`name(params) -> Ret`), with
  one parameter entry per top-level comma. Free functions and local
  function bindings resolve; methods do not yet.
- **Inlay hints**: a `: Type` hint after the name of each `x := expr`
  binding in the requested range, from the last run's binding tables.
  A binding whose name cannot be matched to exactly one `name :=` on
  its declaration line gets no hint, which also skips multi-line
  initializers.
- **Rename**: `textDocument/rename` resolves the declaration the way
  references does and returns one WorkspaceEdit covering every
  reference plus the declaration's own identifier, grouped per file
  across the walked module closure. `textDocument/prepareRename`
  answers with the identifier's range, or null when the cursor is not
  on a renameable symbol. A rename to an empty string, or to anything
  that is not a plain identifier (first byte alpha or `_`, the rest
  alphanumeric or `_`), is refused with null. The definition map does not
  hold the uses of a type in annotations, patterns and imports, so for a
  struct, an enum, an interface or a type alias the server looks for the
  name in the files that can see the type. The analysis includes the
  `test` blocks of imported files, which `pith check` skips, so a rename
  changes them and references lists them. The standard library's tests
  are included only when the open file is part of it.
- **Code actions**: one quickfix per diagnostic in the request whose
  compiler fix is mechanically applicable. The server selects fixes by
  their text, not by diagnostic code: a fix beginning
  `declare with 'mut': mut ` becomes a WorkspaceEdit inserting `mut ` in
  front of the binding. E216 is what produces that fix today. Every
  other fix the compiler attaches is prose advice ("import it from the
  module that defines it", "use ? to unwrap an optional value"). Those
  stay in the diagnostic message and produce no action, because an
  action without an edit is a button that does nothing.
- **Workspace symbols**: `workspace/symbol` lists top-level fn,
  struct, enum, and interface declarations across every file the last
  analysis walked (the analyzed document and its transitive imports),
  filtered by a case-insensitive (ASCII) substring match on the query.
  An empty query matches everything. Results are capped at 200 entries.

## How it works

One loop on the main task reads stdin with a timeout, feeds a `FrameReader`
(`std.lsp.transport`), and handles each message synchronously, writing every
response frame immediately. `FrameReader` queues incoming chunks in O(1),
caps header blocks at 16 KiB and total buffered bytes at `16 KiB + 64 MiB`,
rejects duplicate `Content-Length` headers, and releases its buffered bytes
if the stream poisons. On the JSON-RPC layer (`std.lsp.protocol`),
`Message.has_int_id` and the `response_for`, `error_for`, and `*_body_opt`
helpers preserve negative integer JSON-RPC IDs (including `-1`). There are no
spawned tasks in v1: a single task cannot starve itself, and green tasks
waiting on fd 0 hit a Linux `epoll` limitation when stdin is a regular file.
Edits do not touch disk. Document text is routed to the compiler through the
driver's source overlays, so unsaved buffers are checked as they are.

When a document changes, the server marks it dirty and shortens its
read timeout to 300ms. When that timeout passes without further input,
it runs `run_check_pipeline` on the dirty document and publishes the
results. Once the batch of input is drained, and before that wait
begins, the syntax fast lane parses the changed document alone and
publishes any parse errors. See "The syntax fast lane" below for what it
costs and when it turns itself off. Setting
`PITH_LSP_NO_DEBOUNCE=1` runs both lanes inline inside each
didOpen/didChange/didSave instead, which the transcript tests rely on
for deterministic output.

The pipeline keeps the import closure between runs. When the edit was
in the document itself and every module it imports reads as it did, the
run lexes, parses and checks that one document against the imports'
cached state. When the edit changed the document's interface (a
signature, a type, a global; anything but the body of a non-generic
function), every open document whose closure holds it is analyzed next
and its diagnostics republished. See "The closure cache" below.

The modules:

- `compiler/lsp_server.pith`: the loop, routing, and lifecycle
- `compiler/lsp_state.pith`: open documents, URI mapping, and all
  position conversion (LSP 0-based UTF-16/UTF-8 characters vs the
  compiler's 1-based byte columns)
- `compiler/lsp_features.pith`: diagnostics, hover, symbols,
  workspace symbols, code actions, formatting
- `compiler/lsp_navigation.pith`: definition, references,
  completion, rename
- `compiler/lsp_tokens.pith`: semantic tokens, signature help, and
  inlay hints

### Positions and multi-byte text

The server answers `initialize` with `positionEncoding: "utf-16"`, the
protocol's default unit. When the client lists `utf-8` in
`capabilities.general.positionEncodings`, the server picks `utf-8`
instead, and a position's character is then a byte offset within its
line.

The compiler reports 1-based lines and 1-based byte columns. Every
handler converts between the two through `lsp_state.pith`, and no
handler computes an LSP character itself. The conversion:

- Counts UTF-16 code units, so `é`, `€` and `中` are one unit each and
  `𝄞` is two (a surrogate pair)
- Moves a position that lands inside a character back to that
  character's start: between the two halves of a surrogate pair in
  UTF-16, or inside a multi-byte sequence in UTF-8
- Clamps a character past the end of its line to the line's end, and a
  line past the end of the document to the last line
- Ends a CRLF line before its `\r`

Handlers that scan a line byte by byte compare bytes with
`text_has_at` instead of cutting the line with `substring`. `substring`
aborts when an offset falls inside a character, so a cut is only made
at an offset that came from the conversion. Without it, an
inlay-hint request on a line holding a multi-byte character ended the
server (#1070).

The `multibyte_*` transcript cases cover each handler on lines with 4-,
3- and 2-byte characters in front of and between the positions they
use, in both encodings.

## Running it

```
pith lsp
```

Point an editor's generic LSP client at that command with stdio
transport. For example, in Neovim:

```lua
vim.lsp.start({
  name = "pith",
  cmd = { "pith", "lsp" },
  root_dir = vim.fn.getcwd(),
})
```

## Editors

Ready-made setup for Neovim and VS Code, including the minimal
extension in `tooling/editors/vscode/`, is in
[editors.md](../editors.md).

## Transcript tests

`tests/lsp/cases/*.jsonl` hold one raw JSON-RPC message per line, with no
framing. `tooling/lsp_check.sh` frames each line with a byte-accurate
Content-Length header, pipes the stream through
`PITH_LSP_NO_DEBOUNCE=1 pith_main lsp`, deframes stdout, replaces the
absolute repo root with `__ROOT__` in both directions, and diffs
against `tests/lsp/expected/<name>.jsonl`. Run them with:

```
make lsp-check        # builds first
make lsp-check-only   # binaries already built
```

`LSP_CHECK_UPDATE=1 ./tooling/lsp_check.sh` regenerates the expected
files. Check every line by eye before freezing a new expectation.

## Analysis performance

`PITH_LSP_TIMING=1` logs one line per analysis on stderr with the wall
time split by phase: lexing the entry file, parsing it, resolving
imports (which reads, lexes, and parses every module in the closure),
checking the closure, and turning the outcome into publishDiagnostics
notifications. `PITH_LSP_TIMING=2` adds one line per module: what each
import cost to locate, read, lex and parse, and what each module cost
the checker. That is how a slow closure names the module responsible.
It also splits the import phase by activity, so a closure that spends
its time probing the filesystem can be told apart from one that spends
it parsing. The line ends with `cache=hit|miss`, the cost of copying the closure
cache's snapshot in or out (`snapshot=`), and `prefix=<n>` when a miss
restored `<n>` leading modules from a prefix checkpoint. On `PITH_LSP_TIMING=2`,
the `imports` line appends `ast_hits=<n>` when unchanged imports were served
from the per-module parsed AST cache. See "The closure cache" below.

These figures were measured on a 2-core host shared with other work.
Absolute figures move by a factor of two or more with the load, so what
follows is the share each phase takes, which held steady across runs,
with one quiet run's absolute figures for scale:

| Entry file                     | Modules | Total  | Lex+parse | Imports | Check |
|--------------------------------|---------|--------|-----------|---------|-------|
| tests/lsp/fixtures/clean.pith  |       1 |   1 ms |      0 ms |    0 ms |  1 ms |
| compiler/lsp_state.pith        |      23 | 360 ms |      3 ms |  224 ms | 129 ms|
| a compiler module of 10,128 lines |      50 |1300 ms |    137 ms |  299 ms | 864 ms|

The compiler no longer has a module that long: #1525 split the one in the
last row into the `compiler/ir_*.pith` files.

What the split says:

- The checker's share tracks the size of the *edited file*, not the
  size of the closure. It is 36% of the mid-size run and 66% of the
  worst-case one. What changes between those two rows is the entry
  file: 322 lines against 10,128.
- For the worst case the largest single line item is checking the
  edited file itself: 560-585 ms of the 864 ms check phase, 43-45% of
  the whole run. No cache can skip that, because it is the one module
  that changed. Per-module caching is bounded by what is left, so it
  can take the worst case from about 1300 ms to about 720 ms, and no
  lower.
- For the mid-size closure the imports phase dominates at 62%, and it
  splits almost exactly in half between lex and parse (113 ms and
  106 ms). Locating the files and reading them together cost 1.6 ms. A
  cache over the import closure is worth far more here than in the
  worst case, because the edited file is small.

The server advertises incremental sync (`textDocumentSync: 2`), so editors
send only the edited range per `didChange` rather than shipping and decoding
a full 500 KB buffer on every keystroke. On a 442 KB file over 10 single-character
edits, incremental sync reduces the wire payload from 4.94 MB to 453 KB. Clients
that omit `range` still fall back to full-document replacement.

### The syntax fast lane

Once a batch of input is drained, the server parses the changed
document on its own and publishes any parse errors, without resolving
imports or running the checker. The full closure check follows on the
debounce and replaces them.

A document that parses cleanly publishes nothing from this lane.
Publishing an empty list for it would wipe the last analysis's
findings off the screen and put them back when the closure check
lands, which reads as a flicker. A parse error is different, because
it makes those findings stale by definition.

The lane runs only while parsing the document alone costs less than
the 300 ms debounce it is racing. Above that, the parse is duplicated
work in front of a full run that parses the same text again, which
delays the real diagnostics by however long the file takes to parse.
The server measures the cost instead of estimating it from file size:
the first change to a document runs the lane and records what it cost.
`lsp_state.pith` parses in 3 ms and stays in the lane. The module of
10,128 lines from the table above took about 460 ms and left the lane
after one measurement.

Keystroke to first diagnostic, interleaved A/B against the same server
built without the lane, nine trials each, alternating one edit at a
time:

| Closure                  | Edit         | Before  | After   |
|--------------------------|--------------|---------|---------|
| compiler/lsp_state.pith | Syntax error |  409 ms |   18 ms |
| compiler/lsp_state.pith | Valid edit   | 1746 ms | 1711 ms |

The module of 10,128 lines is not in the table because it left the lane
after its first parse, so neither kind of edit there changed. That is
what the budget is for.

The arena makes this safe: `run_parse_only` records the node count on
entry and truncates back to it afterwards, so the type cache, the
definition map and the module ranges still describe the same nodes.
Without it, parsing one file to find its syntax errors would leave
completion and signature help, which read the last completed analysis
on purpose, pointing at nodes that are no longer the ones they
described.

### Memory over a session

Every run rebuilds the node arena and the checker's tables. Assigning
over a global releases the value it replaces (see
[ownership.md](../ownership.md)), so the tables `initialize_checker`
and the driver rebind are reclaimed each run, and
`reset_arena` empties the node list in place. A `for` loop over a string
releases the one-byte string it binds each iteration, which the checker's
name helpers and the driver's path helpers do on every lookup;
`tests/leaks/leak_string_chars` pins every exit such a loop has.

Resident set after 1, 10 and 50 analyses, one server driven over stdio
with the same one-line edit repeated, sampled from `/proc` after each
publish, without the closure cache below:

| Closure                       | Modules | 1 / 10 / 50 analyses |
|-------------------------------|---------|----------------------|
| compiler/pith_main.pith       |      53 |  61 / 73 / 74 MB     |
| examples/web_login.pith       |      54 |  77 / 86 / 87 MB     |

Growth past the tenth analysis is under 30 KB an analysis on both. That
is the allocator settling, not a leak. What remains between the first
analysis and the tenth is the working set reaching its size.

### The closure cache

Nearly every analysis finds the import closure of an open document unchanged,
because the edit was in the entry file itself or the user switched back to
another open tab. `run_check_pipeline` in cache mode (the server turns it on
with `enable_closure_cache`; `pith check` never does) maintains a bounded
multi-entry LRU cache of checked import closures and redoes only the entry
file on a hit.

The cache holds up to 8 entry files by default. Setting
`PITH_LSP_CACHE_ENTRIES` overrides the limit (up to 64; `0` disables caching).
Closing a document (`textDocument/didClose`) evicts its entry immediately via
`forget_document`, and opening more than the limit evicts the least recently
used entry so memory stays bounded.

Each cached entry keeps four things. First, the imports' AST nodes are laid
out at the front of the arena and copied out (`copy_arena_prefix`) after
`check_import_roots` finishes, so any synthetic nodes appended while checking
imports (such as `wrap_child` helpers on `Array` types) stay inside the
`0..imported_nodes` prefix. The entry file is parsed first to read its import
list, its nodes are lifted out (`take_nodes_from`) so the import walk and
import check run from index 0, and the entry's nodes go onto the end with
their child indices shifted (`append_relocated_nodes`). When the same entry
file is edited again and its prefix is already sitting unmodified at the front
of the arena (`active_arena_entry_id` matches and `arena_prefix_was_mutated()`
is false), the server truncates to `imported_nodes` and parses the new entry
text in place with zero arena copy. When switching to another cached entry
file (or if a prior entry check rewrote a node inside the guarded prefix),
the entry parses first, and on a hit `restore_arena_prefix` replaces the arena
in place and relocates only the entry file's nodes onto the end. Second, the
driver's post-walk state is copied out (`DriverSnapshot`). Third, the
checker's state after the imports were checked is copied out
(`CheckerSnapshot` in `compiler/checker_state.pith`): the type table
(including `has_arrays`), the scope arena, the diagnostics, the method and
interface registries, the guard and generic-instance tables, and `program`,
the struct with what the checked modules declare and what the check found out
about them. The struct `walk` holds only per-module state, so a hit starts
with a new one. A field added to `program` has to be copied in
`copy_of_program` as well; `tests/lsp/cases/resumed_check.jsonl` tests the
declarations an edited file takes from its imports. Fourth, the post-import
type-disambiguation tables are copied out (`TypeNamesSnapshot` in
`compiler/type_names.pith`), so switching between two entry files whose
imports declare colliding type names restores each closure's own rename tables.

Each entry keys on its entry path, its import list in order, and the walk
itself. Before a hit, `walk_is_unchanged` evaluates every recorded import edge
against the entry's own `stdlib_root` and `PackageGraph` (leaving the active
driver state untouched), reads every imported module file through the live
overlays, and re-checks every consulted `pith.toml` and `pith.lock` snapshot
(`s.config_files`). Any change to an imported file, an overlay, a manifest or
lockfile, a resolved import path, or the entry's import list misses and
rebuilds only that entry while keeping the other cached entries intact. A miss
costs a cold run plus one snapshot copy; a hit costs restoring the entry's
snapshot (plus copying its import-node list on a tab switch) and checking the
entry file. The log line reports that copy cost as `snapshot=`.

Keystroke to diagnostics on two large closures edited in place (the same
one-line edit repeated 49 times, `PITH_LSP_NO_DEBOUNCE=1`, median, against a
server without the cache):

| Closure                  | Before   | After  | Of which snapshot | Check |
|--------------------------|----------|--------|-------------------|-------|
| compiler/pith_main.pith | 1525 ms  |  65 ms |             25 ms | 13 ms |
| examples/web_login.pith  | 1113 ms  |  51 ms |             34 ms |  3 ms |

Alternating one-line edits across two independent open closures (50 alternating
edits, `PITH_LSP_NO_DEBOUNCE=1`, median wall time, comparing single-entry
`PITH_LSP_CACHE_ENTRIES=1` against the default 8-entry LRU cache on the same
binary):

| Pair (alternating edits)                            | Modules   | 1-entry median    | 8-entry median   | Cache hits | RSS 10 / 30 / 50 edits |
|-----------------------------------------------------|-----------|-------------------|------------------|------------|------------------------|
| compiler/lsp_state.pith <-> compiler/ir_driver.pith | 42 / 129  | 511 ms / 1588 ms  | 73 ms / 343 ms   | 50 / 50    | 213 / 213 / 214 MB     |
| compiler/pith_main.pith <-> examples/web_login.pith | 160 / 75  | 1867 ms / 1703 ms | 134 ms / 252 ms  | 50 / 50    | 315 / 330 / 326 MB     |

On a quiet run without background load, alternating `lsp_state.pith` and
`ir_driver.pith` hit medians of 27 ms and 116 ms (against 202 ms and 598 ms
with a single entry). Rotating edits through 12 distinct compiler files across
3 full rounds (exceeding the default 8-entry cap) settled at 489 / 520 / 521 MB
after rounds 1, 2, and 3, confirming LRU eviction releases evicted snapshots
without leaking.

The residual on a hit is the snapshot restore plus checking the entry file
(including the reachable-spawn sharing pass on closures that spawn tasks, such
as `examples/web_login.pith`). Copying the snapshot back on each hit keeps the
cached copy pristine for the next run.

#### Dependents

The server keeps, per analyzed document, the module files its closure
covered and a rendering of its interface (`module_interface_digest`): imports,
`pub` declarations, type and `impl` declarations, and any private top-level
function or global referenced by an exposed signature or generic body (found
by a fixed-point scan over exposed identifiers). Tests and unreferenced
private functions or globals (including `threadlocal` and `guard` bindings)
are left out, as are the bodies of non-generic functions and non-generic
methods. Generic function bodies, method bodies inside generic `impl` blocks,
and the `unsafe` flag on function declarations stay in the rendering because a
dependent's check observes them.

After an analysis whose rendering differs from the document's previous one,
every other open document whose closure holds the file is analyzed and
republished. A body edit or an edit to an unreferenced private function or
global changes nothing a dependent's check can see, so it re-runs nothing. A
public signature change, or a change to a private helper called by a public
generic function, re-runs every open dependent. Six transcripts pin this and
multi-file caching: `dependency_signature_edit`, `dependency_body_edit`,
`dependency_private_edit`, `cached_types`, `multi_file_switch`, and
`cache_eviction`.

### References and navigation performance (#1071)

On large closures, `textDocument/references` used to spend seconds (and could
time out editor clients) on common names because of four quadratic hotspots:

- Per-reference full-file line scans: every matching site called `text_line`
  and `line_col_to_lsp_pos` (which called `text_line_count` and `text_line`
  twice), scanning the entire source file byte by byte five times per match.
- Per-reference line lexing: `token_length_at` ran `lex_all` on the entire
  source line for every reference site, and also returned a zero-width span for
  identifiers inside interpolated expressions.
- O(R^2) insertion sort in `sort_sites` when ordering reference locations.
- Full-closure scans during cursor resolution: `type_decl_at` walked every AST
  node in the arena and called `type_sites` across all modules even though only
  the cursor's file mattered; `named_use_at`, `use_node_at`, and `decl_node_at`
  walked the whole `definition_of` map across all imported modules instead of
  the cursor file's AST range.

`lsp_navigation.pith`, `lsp_features.pith`, and `lsp_state.pith` now split
each touched file once per request via `split_lines` (`String.split_exact("\n")`)
and convert positions in O(1) line lookup (`line_col_to_lsp_pos_in_lines`),
scan identifier token spans directly in O(word length) (`use_token_length_at`),
sort sites with O(R log R) `std.collections.sort_by`, restrict `named_use_at`,
`use_node_at`, and `decl_node_at` to `node_range_for_file(path)` (also
resolving unused declarations on their declaration line), restrict
`type_decl_at` to top-level declarations of `analyzed_module_roots()` checked
against the cursor file only, and index import edges once via
`walk_edge_files()`.

Measured `textDocument/references` latency before and after on the compiler's
own closures and a 500 KB synthetic file (`PITH_LSP_NO_DEBOUNCE=1`):

| Target                                           | Locations | Before    | After   |
|--------------------------------------------------|-----------|-----------|---------|
| compiler/checker.pith `get_node`                 |       583 |  267.5 ms |  6.8 ms |
| compiler/pith_main.pith `get_node` (160 modules) |      1044 |  307.0 ms |  8.8 ms |
| compiler/pith_main.pith `Node` (160 modules)     |       230 |  105.4 ms | 11.9 ms |
| compiler/checker.pith `c_check_expr` (on decl)   |        97 |  134.0 ms |  4.7 ms |
| 500 KB file, 2500 calls to one helper            |      2501 | 2053.2 ms | 11.1 ms |

`tests/lsp/cases/references_common_symbol.jsonl` pins multi-file reference
resolution across imports, call sites, type uses, interpolated expressions,
and declaration lines (including unused functions).

#### Per-module AST caching and topological prefix checkpoints

When an imported module changes, the entry file's closure cache entry misses.
Two incremental layers in `compiler/driver.pith` and `compiler/check_pipeline.pith`
avoid repeating the work for unchanged imports on a miss:

1. **Per-module parsed AST cache** (`compiler/driver.pith`): in LSP mode
   (enabled alongside the closure cache; disabled for CLI one-shot builds so
   `pith check` and `pith build` pay zero overhead), each imported module's
   0-based AST, root offset, import list, and parser diagnostics are stored in
   a bounded LRU map of up to 512 entries keyed by `(file_path, keeps_tests)`
   and verified against exact source content equality. On a hit, the driver
   relocates the cached nodes directly into the arena (`append_relocated_nodes`)
   without re-lexing or re-parsing. In LSP mode, the driver places modules into
   the arena in post-order (matching `import_roots` topological order), so
   editing a dependent user module does not shift the arena indices of leaf
   `std.*` modules it imports.
2. **Topological stable-prefix checkpointing** (`compiler/check_pipeline.pith`):
   on a closure miss, the pipeline runs `separate_import_types` on the full new
   closure first, then looks for the longest compatible checked prefix across a
   bounded LRU pool of up to 8 `PrefixCheckpoint` snapshots and existing
   `ClosureCacheEntry` snapshots. A checkpoint at `0..k` is reused only when
   all `k` modules have identical ordered paths, files, exact source texts,
   arena root offsets, import edges and respellings, `stdlib_root`,
   `keeps_std_tests`, and post-`separate_import_types` declaration names and
   renamed-type owners (so a suffix function or newly added `std.*` import that
   forces renaming a prefix type rejects the checkpoint and re-checks from
   scratch). When saving a checkpoint at boundary `k`, suffix nodes `k..N` are
   lifted out of the arena first so any synthetic AST nodes added while
   checking `0..k` (such as `+=` rewrites or `Array` helpers) stay inside the
   checkpointed prefix; suffix nodes and driver ranges are relocated forward
   afterward. On a cold run, the pipeline checkpoints after the leading `std.*`
   prefix (or the midpoint when few leading modules are `std.*`); on a miss
   against a previous closure, it checkpoints right before the first changed
   module so repeated edits to the same dependency skip every module ahead of it.

Measured miss latency across 5 consecutive signature edits to an imported user
module (`PITH_LSP_NO_DEBOUNCE=1`, `PITH_LSP_TIMING=1`):

| Dependent closure | Modules | Prefix reused | Before (imports / check / total) | After (imports / check / total) |
| --- | --- | --- | --- | --- |
| `std.web` + user helper | 69 | 67 / 68 | 128 ms / 241 ms / 367 ms | 38 ms / 123 ms / 161 ms |
| `std.{json,markdown,xml,yaml,csv}` + user helper | 40 | 38 / 39 | 75 ms / 112 ms / 187 ms | 26 ms / 60 ms / 86 ms |
| `compiler/lsp_server.pith` (`lsp_features.pith` edited) | 106 | 98 / 105 | 190 ms / 517 ms / 707 ms | 68 ms / 402 ms / 474 ms |

On `compiler/lsp_server.pith`, roughly 294 ms of the remaining check phase is
checking the entry file and running the whole-program sharing pass.

Skipping unchanged modules that sit *after* a changed module in topological
order still requires a checker state that can be cut at an arbitrary module
boundary. Type ids, scope ids, and node indices are positions in shared arenas,
so a module's registration cannot be lifted out and dropped back in at another
position without splitting registration into per-module tables.

Queries never wait on any of this: hover, definition, references and
the rest answer from the last completed analysis, so the figures above
are diagnostic latency only.

## Current limitations

- Rename covers what the definition map covers: local bindings,
  parameters, and directly-called functions, structs, enums, and
  interfaces resolved by the checker. It does not rename struct
  fields, module names, or anything inside a string or comment. Some
  symbols have a reference the server cannot pin to the identifier's
  token: methods and module-qualified calls, whose use-def entries
  are keyed on the call node at the call's first token (the receiver). Such a symbol
  is refused outright (null from both prepareRename and rename) and is
  never renamed partially, because editing the declaration but not such
  a call site would break the program silently. A binding or parameter
  declaration identifier is found by scanning its declaring line for
  `name:` / `name :=` (falling back to the first whole-word
  occurrence), which can still mis-locate in a pathological line that
  reuses the same `name:` text earlier in a string literal.
- Code actions apply only fixes that name an exact mechanical edit;
  the one shape today is E216's "declare with 'mut'". Prose-advice
  fixes produce no action, and a diagnostic the client echoes back
  after further edits (so it no longer matches the last analysis) is
  ignored.
- The workspace/symbol request reads the last completed analysis as it
  is. It names no document, so it cannot re-analyze, and it only sees
  the analyzed document's import closure, not unrelated files in the
  workspace. Results cap at 200 entries; the substring match is ASCII
  case-insensitive.
- Completion is heuristic and reads the last completed analysis on
  purpose: mid-edit text usually does not parse, so the request never
  re-runs the front end. Right after a change (or when the last run
  failed to parse), the type cache and binding names describe the
  previous text, and member completion can miss or misattribute the
  receiver. The receiver itself is found by walking the line's bytes
  back over identifier, `)`, and `]` characters. Chains through
  string indexing or arbitrary expressions may not resolve, and then
  every known method name is offered instead.
- Definition and references only know what the checker recorded:
  local bindings, function calls, user method calls, generic calls,
  and module-qualified calls. A method or module call is keyed on its
  call node, which sits at the call's first token. The cursor
  resolves such a call from the receiver onward, while the cursor on
  the method name itself resolves the method by name.
- Analysis blocks the loop for its duration (a millisecond on a
  single-file closure, seconds on the largest ones), and incoming
  messages wait in the pipe buffer meanwhile. A snapshot/multi-task
  split is a later, measured change.
- The closure cache is bounded at 8 entry files by default
  (`PITH_LSP_CACHE_ENTRIES` overrides it). Switching across more than 8
  open files evicts the least recently used closure. When an imported
  module changes, unchanged imports reuse the per-module AST cache and
  leading unchanged modules reuse prefix checkpoints, while modules after
  the changed import in topological order are still re-checked; see
  "Per-module AST caching and topological prefix checkpoints" above.
- Dependents are re-reported only while they are open, and an
  interface change re-runs each of them from the changed import forward.
  A dependent that is not open picks up the change when it is opened or
  edited.
- The interface rendering that decides when dependents re-run excludes
  unreferenced private top-level functions and globals, while keeping
  private types, `impl` blocks, and any private function or global
  referenced from an exposed signature or generic body.
- Hover positions are approximate at expression granularity: an
  expression node records the position of the token it starts at, and
  the answer comes from the node whose start is nearest at or before
  the cursor. A call starts at its callee or receiver, so hovering
  there answers the call's type, not the receiver's own.
- Semantic tokens never consult the checker, so an identifier's class
  comes from its shape alone. There is no delta or range variant, and
  no token modifiers.
- Signature help resolves free functions and local function bindings
  only (method calls return null), and the scan is confined to the
  cursor's line, so a call whose `(` sits on an earlier line does not
  resolve. A declaration spanning several lines falls back to a label
  rendered from the function's type, which names parameter types but
  not parameters.
