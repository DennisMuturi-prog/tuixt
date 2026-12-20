# Buffer-centric refactor plan

## Implementation status

Implemented:

- `src/text`: `TextSource` trait (including `copy_lines`), `ReadOnlyText` with styled spans, and `TextSource` for `PieceTree`.
- `src/buffer`: `Buffer`, `BufferId`, `BufferCapabilities`, read-only and editable backends, guarded mutation APIs, and a `BufferStore` registry supporting multiple views over one buffer.
- `src/view`: `BufferView`/`Cursor`, wrap/no-wrap `LineLayout`, normal-mode `Motion` engine (including words, paragraphs, `f`/`t`, pages and search), counts, `NormalKeyParser` + shared `SearchInput`, and `Viewport` with the lazy windowed render-line engine moved out of `app/buffer_view.rs`.
- `src/render`: styled `ReadOnlyText` decoration/markdown builders, layered `DecorationLayers` (syntax + diagnostic underline + visual selection), and a reusable renderer (`draw_text_view`, `draw_lines`, `viewport_lines`). Both floating documentation/help panes and the windowed file editor render through this module; editor rendering only resolves decorations for the visible viewport window so large files stay lazy.
- `src/surface`: `FloatingPane` combining a `Buffer`, `BufferView`, key parser, read-only navigation, visual selection/yank, paragraph/find motions and incremental `/`/`?` search with `n`/`N`.
- Hover documentation popups and the new `F1` floating help buffer use the shared read-only buffer/view/renderer stack and display read-only/search status in the title; completion documentation panes use a read-only text buffer, `BufferView` scrolling, and the shared renderer (`doc_scroll` removed). `F2` switches focus between the completion list and its documentation pane, routing docs navigation through `NormalKeyParser`/motions.
- File tabs are stored in `App.buffers: BufferStore`; each `Document` references its `buffer_id` and composes:
  - an editable `Buffer` in the store (canonical piece-tree backend and dirty state),
  - a `BufferView` for cursor, geometry and visual anchor,
  - a `Viewport` in `src/view/viewport.rs` owning the lazy windowed layout, render lines, scroll state and screen cursor offsets,
  - a `FileState` (`src/app/file_state.rs`) owning syntax parser/tree, highlight cache, LSP ids/state, completions, code actions, diagnostics and undo stacks.
- Editor normal/visual key routing goes through the shared `NormalKeyParser` and motion engine (including counts, `w`/`b`/`e`/`W`/`B`/`E`, `gg`/`G`, `^`/`$`, `{`/`}`, `f`/`F`/`t`/`T`, pages and `/`/`?` search), while editing operators (`dd`, `yy`, `i`, `a`, `o`, `O`, visual `d`/`c`/`y`, surround) remain in the editor layer. Insert-mode completion docs focus also uses the shared parser/motion machinery.
- `App`'s `Deref<Target = Document>` has been removed and replaced with explicit accessors (`active_document`, `active_view`, `active_buffer`, `active_viewport`, `active_file`, plus `_mut` variants).

Remaining optional ideas:

- A unified overlay focus stack (hover docs, help, completion docs) is not modeled as a single stack; each surface handles its own focus state.
- Tabs own one document/view each right now; the tab API references `BufferId` through `BufferStore`, but splitting one tab into multiple simultaneous views of the same buffer is not exposed in the UI.

## Is this possible?

Yes. The app already has most of the hard parts: a piece tree for editable text,
a windowed render-line layout with wrapping, cursor movement, syntax highlighting
and diagnostics. What is missing is a separation between:

- **text storage** (editable piece tree or read-only string),
- **a view** (cursor, viewport, wrapping, scrolling, mode),
- **decorations** (syntax styles, diagnostics, visual selection, markdown styling),
- **rendering** (drawing a view into a rectangle), and
- **surfaces** (where a view is shown and which surface receives keys).

Once those exist, a file editor and a documentation popup are the same thing:
a `BufferView` onto a `Buffer`, rendered in a rectangle, with capabilities that
say whether the buffer is modifiable. A read-only buffer still supports Neovim
normal-mode navigation (`h/j/k/l`, words, `gg/G`, counts, pages, visual yank,
search, etc.); it simply has no insert/edit actions and rejects mutations.

The closest Neovim mental model to aim for:

- `Buffer`: text + metadata + capabilities (`modifiable = false` for docs).
- `BufferView`: cursor + viewport + layout for one buffer.
- `Surface`/pane: a rectangle, title/border, focus state, and the keymap/actions
  appropriate to its view. Editor tabs and floating popups are both surfaces.
- `DecorationProvider`: extra styling layered on top of text for rendering only.

Do not try to build a full Neovim clone. Start with the subset of normal-mode
motions already used by the editor (plus the common read-only ones such as
`gg`, `G`, counts, word motions and page motions), and add search/visual later.

## Current coupling (what blocks reuse)

1. `Document` (`src/app.rs:51-97`) is simultaneously:
   - editable content (`piece_tree`, undo/redo, dirty flag, file path),
   - view state (`render_lines`, `top_visible_line`, cursor fields, window size,
     wrap, `buffer_*` fields),
   - language/LSP state (`parser`, `syntax_tree`, highlights, diagnostics, LSP
     identifiers), and
   - popup/UI state (`completion`, `code_actions`, `hover_popup`).
2. `App` derefs directly to the active `Document` (`src/app.rs:122-134`), and
   view/navigation methods in `src/app/buffer_view.rs` read and mutate document
   fields directly. This makes it hard to use the same machinery for a second
   view, and it couples key handling to the active file document.
3. Popup text is ad hoc:
   - hover docs use `HoverPopupState { scroll: u16 }` (`src/app.rs:230-233`),
     a hand-written key handler (`src/app/editing.rs:155-185`) and a generic
     `Paragraph::new(...).scroll(...)` (`src/app/ui.rs:439-475`),
   - completion docs use `CompletionState::doc_scroll` and another hand-written
     pane (`src/app/ui.rs:846-998`).
   Neither has a cursor, line numbers, wrap-aware vertical motion, counts, or
   any motion beyond scrolling.
4. Rendering (`get_display_content`, `get_line_numbers_gutter` in
   `src/app/ui.rs:1466-1767`) is written against `Document`/`PieceTree` fields
   directly, so it cannot render a plain string buffer or a second view.
5. `App` owns tabs as `Vec<Document>`, so there is no shared buffer/view/surface
   vocabulary yet.

## Target module layout

```text
src/
  text/
    mod.rs            // TextSource trait, byte/line/chunk access, revision concept
    piece_source.rs   // impl TextSource for PieceTree (no copying of the tree)
    readonly.rs       // ReadOnlyText: owned text + line index + optional style spans
  buffer/
    mod.rs            // BufferId, Buffer { text, capabilities, metadata }
    editable.rs       // editable operations, mutation guard on capabilities
  view/
    mod.rs            // BufferView { cursor, viewport, mode, visual anchor }
    cursor.rs         // Cursor, display/logical position, col_hint
    viewport.rs       // window size, wrap, scroll/top line, visible render window
    layout.rs         // RenderLine/LineType and lazy wrap layout from TextSource
    motion.rs         // Motion enum + pure apply(view, text, motion)
    keymap.rs         // key sequence -> Action/normal motion parser
  render/
    mod.rs
    text_view.rs      // draw_text_view(frame, rect, &BufferView, &TextSource, ...)
    decorations.rs    // style-span layers and providers (syntax/LSP/markdown/visual)
  surface/
    mod.rs            // SurfaceId, Surface { buffer, view, kind, rect, focus, ... }
  file_state.rs       // parser/tree, LSP ids, diagnostics, undo snapshots (from Document)
```

Key interfaces:

- `TextSource` should expose exactly what layout/motion/render need: length,
  line count, line starts/lengths, copying a range, and chunk access for the
  piece tree. It must not require contiguous `&str` over the whole document,
  because the piece tree is chunked and lazy for large files.
- `Buffer` owns a `TextSource` backend and `BufferCapabilities { modifiable }`.
  Mutating APIs fail/are gated when `modifiable == false`; read-only is enforced
  by the buffer API, not just by not binding `i`.
- `BufferView` is independent of LSP/syntax/file concerns and works with any
  `TextSource`. It owns cursor, viewport, mode and layout cache.
- `draw_text_view` renders a `BufferView` + `TextSource` + decoration layers
  into any `Rect`. The editor pane, hover popup and completion docs pane all call
  it.
- Documentation is converted to a `ReadOnlyText` containing the **visible**
  formatted text (markdown markers stripped, as `format_doc_lines` does today)
  plus style spans. Navigation then operates on exactly what the user sees.

## Migration strategy

Use a strangler approach: add the reusable pieces, give them tests, then move
existing code onto them one subsystem at a time. Every stage must leave the app
compiling and all tests passing.

- Do not rewrite wrapping/cursor math while extracting it; extract behavior with
  characterization tests first.
- Keep `PieceTree` for editable files; do not force docs through it or load whole
  large files for layout. `ReadOnlyText` is a simple string backend.
- Keep `FileState` (syntax/LSP/diagnostics) out of generic `Buffer`/view code.
- Replace `App`'s `Deref<Target = Document>` with explicit accessors
  (`active_view`, `active_buffer`, `active_view_mut`, ...) as part of the
  stages that need it; do not keep the deref in the final design.
- Split Stage 3 or any stage whose diff exceeds roughly 700 lines or whose
  required reading exceeds roughly 120k tokens. The estimates below are guidance,
  not hard limits.

## Stage plan

Each card is intended to be a standalone task/session. Start a new session per
card, give it only the goal, files to read, and acceptance tests, then commit
before starting the next card.

### Stage 0 - Baseline and guardrails

- **Goal:** Record current behavior and ensure the baseline is green.
- **Read:** `Cargo.toml`, existing test names (`rg "fn .*" src/app/tests.rs`),
  README keybindings.
- **Do:** Run `cargo test`; list behavior that must not regress (wrap/scroll,
  CRLF, horizontal scroll, hover open/scroll/close, completion docs scroll,
  rendering). Add characterization tests only where a refactor stage will move
  the code and coverage is thin.
- **Accept:** All existing tests pass; baseline commands recorded.
- **Context:** ~10-20k tokens.

### Stage 1 - `text` module and read-only backend

- **Goal:** Add `TextSource` and `ReadOnlyText` as new code with no app wiring.
- **Read:** only method signatures of `PieceTree` used by `Document`
  (`rg "pub fn" src/piece_tree.rs`, selected line ranges), `LineType`/wrap
  behavior in `src/app/buffer_view.rs:863-1120`.
- **Do:** Implement `src/text/mod.rs`, `piece_source.rs` (trait impl for
  `PieceTree`), `readonly.rs` (`String` content, line index, range copy, style
  spans if needed), and unit tests for empty text, trailing newline, CRLF,
  Unicode, multi-line ranges.
- **Accept:** New unit tests pass; existing app untouched.
- **Context:** ~25-40k tokens.

### Stage 2 - Pure line layout engine

- **Goal:** Extract wrap/no-wrap render-line layout into `view/layout.rs`,
  driven only by `TextSource`, width, wrap and a requested visible window.
- **Read:** `src/app/buffer_view.rs:863-1120` (wrap/no-wrap functions), the
  `TextEditorLine`/`LineType`/wrap state types in `src/app.rs:290-307,931-961`,
  relevant wrap tests in `src/app/tests.rs`.
- **Do:** Define generic `RenderLine`/`LineType` and a lazy layout state that
  can append/replace lines from any `TextSource` and retains piece-tree-like
  incremental behavior for large files. Port wrap tests as module tests.
- **Accept:** Behavior parity tests for empty doc, trailing newline, CRLF,
  wrapping, width change, long lines, partial fetch/resume.
- **Context:** ~45-65k tokens.

### Stage 3a - `Viewport` extraction

- **Goal:** Add `view/viewport.rs` owning geometry/scroll/render-line state and
  layout operations, then make `Document` embed it.
- **Read:** `src/app.rs:51-97`, `src/app/buffer_view.rs` viewport/movement
  sections, `src/app/ui.rs` getters that read viewport fields, targeted resize
  tests.
- **Do:** Move viewport field group (`window_width`, `window_height`, `wrap`,
  `buffer*`, `render_lines`, `top_visible_line`, `no_of_hard_lines_queried`,
  `wrap_next_offset`, `wrap_pending_line`) into `Viewport`; update accesses
  mechanically with compiler help. Add accessors where they reduce churn.
- **Accept:** All tests pass; layout comes from `view/layout.rs`; no duplicate
  wrap engine left in `buffer_view.rs`.
- **Context:** ~70-100k tokens. If the mechanical rename is too large, split
  into 3a-1 (struct + layout state) and 3a-2 (wire into rendering/resize/tests).

### Stage 3b - Cursor and view positioning

- **Goal:** Extract cursor/navigation positioning into `view/cursor.rs` and
  begin shrinking `buffer_view.rs`/`App` coupling.
- **Read:** cursor fields in `src/app.rs:51-97`, cursor/movement functions in
  `src/app/buffer_view.rs:173-486,662-862`, insert movement in
  `src/app/editing.rs` (selected ranges), relevant cursor tests.
- **Do:** Move cursor fields (`index`, `row_number`, `line_column`,
  `column_number`, `col_hint`, `start_of_line`, visual anchor) and
  index/row/col conversion into cursor/view code. Replace `App` `Deref` usages
  for these fields with explicit active-view accessors.
- **Accept:** All movement/resize/wrap/horizontal-scroll tests pass; cursor
  stays in bounds on empty/CRLF/Unicode/wrapped buffers.
- **Context:** ~70-100k tokens (split field groups if needed).

### Stage 4 - Shared motions and normal-mode actions

- **Goal:** Implement pure normal-mode motions and a small action dispatcher
  usable by both editable and read-only views.
- **Read:** `handle_normal_navigation` and movement code in
  `src/app/buffer_view.rs:240-486`, normal key handling in
  `src/app/editing.rs:153-366`, `get_new_top_line` in `src/app.rs:899-909`.
- **Do:** Add `view/motion.rs` and `view/keymap.rs`. Support `h/j/k/l`, arrows,
  `0/^/$`, `gg/G`, counts, pages, `Ctrl-d/u`, and word motions `w/W/b/B/e/E`.
  Route existing basic editor motions through it; editing operators (`dd`, `yy`,
  `i`, `v`, etc.) remain in the editor layer. Reject edit actions in read-only
  mode.
- **Accept:** Unit tests for motion boundaries (`0`, last line, empty lines,
  Unicode, wrap); existing navigation/key tests pass.
- **Context:** ~60-85k tokens.

### Stage 5 - Reusable renderer and decoration layers

- **Goal:** Add `render/text_view.rs` and `render/decorations.rs`; render the
  editor through them.
- **Read:** `src/app/ui.rs:94-121` (editor layout/cursor), `ui.rs:1466-1767`
  (gutter/highlights/display content), `HighlightCache`/`DocLinesCache` in
  `src/app.rs:276-288`, markdown formatting in `ui.rs:479-645`.
- **Do:** Implement `draw_text_view` with options for wrapped/horizontal
  scrolling, optional gutter, borders/title, optional cursor, and decoration
  layers. Move syntax/diagnostic/visual style production behind providers (they
  can still use file state) and make markdown formatting produce a styled
  `ReadOnlyText`. Keep existing draw tests passing.
- **Accept:** Existing draw tests pass; new renderer tests with
  `ratatui::backend::TestBackend` for wrap, scroll, styles, gutter,
  read-only cursor.
- **Context:** ~80-110k tokens; split editor rendering switch and decoration
  extraction if it grows past this.

### Stage 6 - Compose `Buffer` + `BufferView` + `FileState`

- **Goal:** Make files and docs share the same `Buffer`/`BufferView` shapes
  without changing tab behavior yet.
- **Read:** `Document` definition/constructor in `src/app.rs:51-97,309-377`,
  `open_file_in_tab` in `src/app/tabs.rs`, `FileState`-relevant code in
  `src/app/lsp_client.rs` and `src/app/editing.rs`.
- **Do:** Add `buffer/` with `BufferCapabilities`, modifiable guard, and a
  `ReadOnlyText`-backed buffer; change `Document` to compose
  `buffer: Buffer`, `view: BufferView`, `file: FileState`, or an equivalent
  stepwise split. Move syntax/LSP/diagnostics/undo snapshots into `FileState`.
  Verify mutation APIs check `modifiable`.
- **Accept:** All tests pass; a read-only buffer rejects edits at the API level
  (unit tests).
- **Context:** ~80-110k tokens; split into 6a (types + capabilities) and 6b
  (move `FileState`) if needed.

### Stage 7 - Floating surfaces and hover docs as a real buffer

- **Goal:** Body of the vertical slice: hover documentation opens as a focused,
  read-only, Neovim-navigable buffer in a floating rectangle.
- **Read:** `HoverPopupState` in `src/app.rs`, hover handling in
  `src/app/editing.rs:153-186` and `src/app/lsp_client.rs:1515-1560`, popup
  drawing in `src/app/ui.rs:432-475`, hover tests in `src/app/tests.rs`
  (`rg -n "hover" src/app/tests.rs`).
- **Do:** Add `surface/` (initially for overlays) with rect/title/buffer/view/
  focus. In `handle_lsp_hover`, convert docs into a read-only buffer and create
  a floating surface whose view is focused. Route keys through the shared
  read-only normal-mode handler (motions, counts, pages, close on `q`/`Esc`).
  Replace `draw_hover_popup` with `draw_text_view`. Remove
  `HoverPopupState::scroll` and ad hoc scrolling logic.
- **Accept:** Hover docs navigate with cursor and motions, clamp at bounds, wrap
  properly, preserve popup sizing, close and restore focus; existing hover tests
  updated and new navigation tests added.
- **Context:** ~60-85k tokens.

### Stage 8 - Completion documentation pane on the shared stack

- **Goal:** Replace `CompletionState::doc_scroll` and the custom pane with a
  read-only buffer/view rendered by `draw_text_view`.
- **Read:** `CompletionState` in `src/app.rs:255-267`, completion doc resets in
  `src/app/lsp_client.rs` (grep `doc_scroll`), completion key handling in
  `src/app/editing.rs:564-629`, `draw_completion_doc_pane` in
  `src/app/ui.rs:846-998`, completion draw test.
- **Do:** Build the doc-pane text as styled `ReadOnlyText` (reuse markdown
  formatter/cache), give it a `BufferView` with its own scroll state, use view
  page/line scroll methods for existing PgUp/PgDn/Up/Down behavior, and render
  with shared widget. Keep completion list interaction unchanged for now; a
  later focus switch is optional.
- **Accept:** Existing completion/documentation tests pass; doc pane scrolling
  is bounded and no `doc_scroll` field remains.
- **Context:** ~55-75k tokens.

### Stage 9 (optional) - Central buffer store and surfaces for tabs

- **Goal:** Only needed if multiple views of one buffer or a unified
  pane/overlay model is desired. Do not do this if Stage 6's composition is
  enough for your use cases.
- **Read:** `src/app.rs` fields for `documents`/`active_document`, `src/app/tabs.rs`,
  `src/app/ui.rs:23-121` layout, editor switching state in `tabs.rs`.
- **Do:** Introduce `BufferStore { HashMap<BufferId, Buffer> }` and
  `Vec<Surface>`, make tabs reference `BufferId` + `BufferView`, route focus and
  resize through surfaces. Split into 9a (store + IDs), 9b (tabs as surfaces),
  9c (overlays + focus stack) to keep each task small.
- **Accept:** All tab/LSP/open/close/resize tests pass; two views can reference
  one buffer in a unit test.
- **Context:** ~60-90k per sub-stage.

### Stage 10 - Read-only buffer ergonomics

- **Goal:** Make docs feel properly Neovim-like, without touching file editing
  behavior negatively.
- **Read:** only `view/motion.rs`, `view/keymap.rs`, `surface/`, and hover/doc
  tests.
- **Do:** Add search (`/`, `?`, `n`, `N`), visual selection and yank from
  read-only buffers, `{`/`}`, `f`/`t` if desired, status/read-only indicator in
  popup title/footer, and optionally a help buffer opened as a floating surface.
- **Accept:** New motion/search/yank tests; no mutation possible in read-only
  views.
- **Context:** ~40-70k tokens.

### Stage 11 - Cleanup, documentation, performance checks

- **Goal:** Remove superseded popup code, document architecture and keybindings,
  verify performance.
- **Do:** Delete dead scroll/popup helpers and old `Deref` access; update
  README with read-only buffer navigation; add architecture notes in `docs/`;
  run `cargo fmt --check`, `cargo clippy --all-targets`, full `cargo test`;
  sanity-check a large file and long doc popup for layout latency/memory. Keep
  file-level extraction tests near their modules; avoid adding to the large
  `src/app/tests.rs`.
- **Accept:** Green checks above; no duplicate rendering/motion paths remain.
- **Context:** ~40-70k tokens.

## Keeping every task under 200k tokens

Approximate source sizes today (1 line of Rust is roughly 8-13 tokens):

| File | Lines | Rough tokens |
|---|---:|---:|
| `src/app.rs` | 1163 | ~14k |
| `src/app/buffer_view.rs` | 1120 | ~14k |
| `src/app/editing.rs` | 1373 | ~17k |
| `src/app/ui.rs` | 1767 | ~22k |
| `src/app/lsp_client.rs` | 1561 | ~19k |
| `src/app/tests.rs` | 2496 | ~30k |
| `src/piece_tree.rs` | 2323 | ~28k |

The whole repo is around 200k tokens, so reading everything at once destroys the
budget. Rules for every stage:

1. One stage card per task/session; do not mix stages unless a tiny fix is
   needed to keep tests green.
2. Read only the files/ranges listed in the card. Use `rg` for symbols before
   opening a file; never read `piece_tree.rs` or `app/tests.rs` end-to-end
   unless the card explicitly requires it.
3. Prefer new module files (`src/view/tests.rs`, `src/render/tests.rs`, etc.)
   over growing the monolithic `src/app/tests.rs`.
4. Keep a hard guideline: if a stage needs to read more than ~120k tokens of
   source or produces a diff larger than ~700 lines, split it into two cards
   (e.g., 3a-1/3a-2) before starting.
5. At the start of a stage run `cargo test`; at the end run `cargo fmt --check`,
   `cargo clippy --all-targets`, `cargo test`, then commit with a message naming
   the stage. This bounds both context and risk: every stage starts from a
   known-green checkout.
6. Do not change behavior in extraction stages (2-6) except behind new unit
   tests; behavior changes belong to integration stages (4, 7-10).
