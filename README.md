# tuixt

A terminal-first text editor written from scratch in Rust, built on low-level terminal primitives and a custom piece-tree text engine. It combines modal Vim-style editing with modern IDE features such as LSP completions, diagnostics, go-to-definition, hover documentation, code actions, and formatting.

`tuixt` is not a wrapper around another editor. Its text storage, cursor/layout engine, renderer, popups, tabs, file explorer, and LSP client are all implemented in this repository in roughly a dozen focused modules.

## Why tuixt is different

- **Custom piece-tree engine.** Text is stored as a piece table backed by a red-black tree, giving `O(log n)` edits and navigation-friendly line/offset queries. Undo/redo snapshots, incremental edits, and batching are handled by the same engine.
- **Unicode and UTF-8 correct by construction.** Cursor movement respects grapheme display widths, and all offset calculations are UTF-8 aware, including conversions to/from UTF-16 LSP positions.
- **Lazy windowed rendering.** Only the visible viewport window is laid out and decorated. Syntax highlights, diagnostics, and visual selections are layered through `DecorationLayers` and rendered via a shared viewport pipeline. Line starts are indexed so jumps over large files stay fast.
- **Shared text and navigation stack.** Editable files use the lazy windowed `Viewport`, while hover docs, help (`F1`), and completion documentation panes use `BufferView` inside floating read-only panes (`[RO]`). Both share the same `Buffer`/`TextSource`/keymap/motion/decoration stack, so read-only panes still support full Vim-style navigation, search, visual selection, and yanking.
- **Non-blocking, event-driven UI.** Terminal input, LSP transport, and stderr logging run on background threads and communicate with the UI through channels. The UI never blocks waiting on a language server, and stale LSP requests are cancelled.
- **Self-contained language-server client.** The LSP lifecycle is implemented directly on top of `lsp-server` and `gen-lsp-types`: initialization handshake, capabilities negotiation, incremental/full document sync, cancellation, progress reporting, diagnostics, completion resolve, code actions, formatting, definition, and hover.
- **Dependency-light.** The editor relies on a small foundation: `crossterm` for terminal input, `ratatui` for drawing, `tree-sitter` for syntax parsing, and `lsp-server`/`gen-lsp-types` for protocol types.

## Features

### Editing

- Modal editing: normal, insert, visual, and exiting/confirm modes.
- Vim-style motions with counts: `hjkl`/arrows, `0`/`^`/`$`, `gg`/`G`, words `w`/`b`/`e`/`W`/`B`/`E`, paragraphs `{`/`}`, `f`/`F`/`t`/`T`, pages, and `/`/`?` search with `n`/`N`.
- Operators and commands: `dd`, `yy`, `p`, `u`, `Ctrl-r`, `i`, `a`, `o`, `O`, `v`, visual `d`/`c`/`y`/`o`.
- Smart insert experience: auto-closing pairs for `()`, `[]`, `{}`, and `"`, context-aware auto-indent on Enter, and Tab/BackTab indentation.
- Visual surround: select a range and press `(`, `[`, `{`, or `"` to wrap it.
- Unicode-aware cursor movement, selection, wrapping, and horizontal scrolling.
- Undo/redo with bounded history and dirty-state tracking; `Ctrl-s` saves.
- Quick quit flow: `q` exits cleanly, or prompts to save when the buffer is dirty.

### LSP / IDE features

- **Languages:** Rust via `rust-analyzer`; C and C++ via `clangd`; Go via `gopls`; TypeScript, TSX, JavaScript, and JSX via `typescript-language-server`.
- **Completion:** triggered automatically while typing or manually with `Ctrl-Space`. The popup filters locally, supports `Up`/`Down` selection, accepts with `Enter`/`Tab`, and dismisses with `Esc`.
- **Completion documentation:** `F2` focuses the read-only docs pane for the selected item; navigate with Vim motions/page keys, and press `F2` or `Esc` to return. Completion item details are resolved lazily from the server.
- **Diagnostics:** published diagnostics are underlined inline and sorted by severity/position; jump between them with `]d` and `[d`, or errors only with `]e` and `[e`.
- **Go to definition:** `gd` jumps to the definition in the current file or opens another file in a tab.
- **Hover documentation:** `K` shows a floating read-only documentation pane with Markdown-aware styling.
- **Code actions:** `Space l a` lists available code actions (including resolve-based actions) and applies the selected one.
- **Formatting:** `Space l f` requests document formatting using indentation options detected from the file.
- **Server status:** the footer shows server info, progress, logs, and transient LSP status messages.
- **Project-root discovery:** Rust roots are found via `Cargo.toml` (including workspace handling); C/C++ roots are found via `compile_commands.json`, `compile_flags.txt`, `CMakeLists.txt`, Makefiles, `meson.build`, `.clangd`, or `.git`; Go roots are found via `go.work`, `go.mod`, or `.git`; TypeScript, TSX, JavaScript, and JSX roots are found via `tsconfig.json`, `jsconfig.json`, `package.json`, or `.git`.

### Workspace, tabs, and explorer

- Start with a file argument to jump straight into the editor, or run without arguments to get an init screen for creating a file, opening an existing file, or quitting.
- Multiple open files in tabs with dirty markers.
- `gt` / `gT` switch to the next/previous tab; `Space c` closes the current tab (asking to save when dirty).
- `Space e` toggles a sidebar file explorer rooted at the current working directory:
  - `j`/`k` or arrows move, `g`/`G` jump to top/bottom, `r` rebuilds.
  - `Enter`/`l`/Right opens files or expands directories.
  - `h`/Left collapses directories or moves to the parent.
  - `Space e`, `Esc`, or `q` closes the explorer.
- Opening an already-open file focuses its existing tab instead of duplicating it.

### Syntax highlighting

- Tree-sitter highlighting with query-driven capture styles covers Rust (`tree-sitter-rust`), C (`tree-sitter-c`), Go (`tree-sitter-go`), TypeScript (`.ts`/`.mts`/`.cts`) and TSX (`.tsx`) (`tree-sitter-typescript`), JavaScript (`.js`/`.mjs`/`.cjs`) and JSX (`.jsx`) (`tree-sitter-javascript`), HTML (`.html`/`.htm`) (`tree-sitter-html`), and CSS (`.css`) (`tree-sitter-css`).
- `.env` files (`.env`, `.env.*`, and `*.env`) use a built-in lightweight pure-Rust windowed scanner (zero external dependencies) that highlights comments, `export`, keys, `=`, quoted and multiline strings, escapes, `${VAR}`/`$VAR` interpolations, numbers, and booleans.
- HTML, CSS, and `.env` are syntax-only languages (highlighted without spawning an LSP server); C++ files use `clangd` for LSP features without a bundled tree-sitter grammar.
- Highlighting is recomputed incrementally and cached per viewport/generation.

## Key reference

Press `F1` inside the editor for the built-in read-only key reference.

### Normal mode

| Keys | Action |
| --- | --- |
| `i` / `a` / `o` / `O` | Enter insert mode (before / after cursor / new line below / new line above) |
| `h j k l` or arrows | Move cursor; supports counts such as `3j` |
| `w b e W B E` | Word motions (lowercase punctuation-aware, uppercase whitespace-delimited) |
| `0 ^ $` | Line start / first non-blank / line end |
| `gg` / `G` | Document start / end |
| `{` / `}` | Previous / next paragraph |
| `f c` / `t c` | Find / till character on the current line |
| `/` / `?` then `n` / `N` | Search, then repeat forward / backward |
| `PgUp` / `PgDn`, `Ctrl-d` / `Ctrl-u` | Page and half-page motions |
| `Ctrl-f` / `Ctrl-b` | Page forward / backward |
| `v` | Enter visual mode; motions extend selection |
| `o` (visual) | Swap the active end of the selection |
| `dd` / `yy` / `p` | Delete line / yank line / paste |
| `u` / `Ctrl-r` / `Ctrl-s` | Undo / redo / save |
| `gd` / `K` / `F1` | Go to definition / hover docs / help |
| `]d` / `[d` | Next / previous diagnostic |
| `]e` / `[e` | Next / previous error |
| `Space l a` | Request code actions |
| `Space l f` | Format document |
| `Space e` | Open/close file explorer |
| `Space c` | Close current tab |
| `gt` / `gT` | Next / previous tab |
| `q` | Quit (prompts if dirty) |

### Insert mode

| Keys | Action |
| --- | --- |
| `Esc` | Return to normal mode |
| `Ctrl-Space` | Request completion |
| `Up` / `Down` | Select completion item |
| `Enter` / `Tab` | Accept selected completion |
| `F2` | Focus/unfocus completion documentation |
| `PageUp` / `PageDown` | Scroll completion documentation |
| `Tab` / `Shift-Tab` | Indent / outdent |
| `Ctrl-s` / `Ctrl-z` / `Ctrl-y` | Save / undo / redo |
| `Enter` | Smart newline with brace-aware auto-indent |
| `Backspace` | Delete backward |
| Typing `(` `[` `{` `"` | Auto-close pair; typing a closing char skips over it |

### Visual mode

| Keys | Action |
| --- | --- |
| Motions | Extend selection (all normal-mode motions and counts work) |
| `y` | Yank selection and return to normal mode |
| `d` / `x` / `Backspace` | Delete selection (also yanks it) |
| `c` | Delete selection and enter insert mode |
| `o` | Swap selection ends |
| `(` `[` `{` `"` | Surround selection with matching pair |
| `Esc` / `v` | Leave visual mode |

### Read-only panes and completion docs

Hover docs, `F1` help, and the completion documentation pane share the same read-only navigation model:

- `h j k l` / arrows, counts, `0 ^ $`, `gg` / `G`, words, paragraphs, `f`/`F`/`t`/`T`, `/`/`?` search with `n`/`N`, `PgUp`/`PgDn`, `Ctrl-d`/`Ctrl-u`, `Ctrl-f`/`Ctrl-b`.
- `v` + motions + `y` copies selected text to the yank buffer.
- `Esc` or `q` closes the pane (for completion docs, `F2` or `Esc` returns focus to the completion list).

## Requirements and running

- Rust toolchain (edition 2024).
- A terminal with Unicode support. The window must be at least 11x11 cells.
- Optional language servers on `PATH`:
  - `rust-analyzer` for Rust files.
  - `clangd` for C/C++ files.
  - `gopls` for Go files.
  - `typescript-language-server` and `typescript` for TypeScript, TSX, JavaScript, and JSX files (e.g. `npm install -g typescript-language-server typescript`).

Build and run:

```bash
cargo build
cargo run -- path/to/file.rs
# or start on the init screen:
cargo run
```

Test the project:

```bash
cargo test
```

## Architecture at a glance

| Area | Location | Responsibility |
| --- | --- | --- |
| Text storage | `src/piece_tree.rs`, `src/text/` | Piece tree with red-black indexing, undo/redo, line/offset queries, and a `TextSource` abstraction shared by editable and read-only text. |
| Buffers | `src/buffer/` | `Buffer`, `BufferId`, capabilities (editable vs read-only), and mutation guards. |
| Views | `src/view/` | `BufferView`, lazy windowed `Viewport`, wrap/no-wrap layout, shared motions, normal-mode key parser, and search input. |
| Rendering | `src/render/` | Styled read-only text, Markdown docs, layered decorations (syntax, diagnostics, selection), direct editor viewport renderer, and shared text-view drawing. |
| Surfaces | `src/surface/` | Floating read-only panes with navigation, search, visual selection, and yanking. |
| Syntax | `src/syntax/` | `SyntaxHighlighter` encapsulating tree-sitter parsing, windowed reparsing, the built-in `.env` scanner, and highlight caching. |
| Filesystem | `src/fs.rs` | `WorkspaceFs` seam with `RealFs` (atomic writes and symlink preservation) and `MemoryFs` test stand-in. |
| Scheduler | `src/scheduler.rs` | Pure `EventScheduler` for redraw throttling and timed deadlines. |
| Languages | `src/language.rs` | Language registry, server command mapping, and `WorkspaceFs`-backed project-root discovery. |
| LSP transport | `src/lsp/` | Server process management, JSON-RPC handshake loops, request cancellation, and typed message/event transport seam. |
| Editor application | `src/app.rs`, `src/app/` | `EditorDocument`, `CompletionSession`, `CodeActionMenu`, `DiagnosticsStore`, `LspCoordinator`, `EditorInputParser`, `EditorLayout`, `FileExplorer`, `InitScreenState`, tabs, editing, and UI composition. |
