//! Self-contained syntax highlighting over any [`TextSource`].
//!
//! [`SyntaxHighlighter`] encapsulates tree-sitter parsing, windowed reparsing,
//! built-in lightweight scanners (such as `.env`), and highlight caching so
//! callers cannot query a stale windowed tree on large files.

mod dotenv;

use std::{cell::RefCell, ops::Range, path::Path, rc::Rc, sync::OnceLock};

use ratatui::style::Style;
use tree_sitter::{
    InputEdit, Node as TSNode, Parser, Point, Query, QueryCursor, StreamingIterator, Tree,
};

use crate::{
    language::Language,
    render::IndexedStyleLayer,
    text::{TextSource, TextStyleSpan},
    theme::{DEFAULT_SYNTAX_STYLE, build_capture_styles},
};

/// Documents at or below this byte length are parsed in full incrementally.
pub const FULL_SYNTAX_PARSE_LIMIT: usize = 48 * 1024;
const SYNTAX_WINDOW_BACK: usize = 1536;
const SYNTAX_WINDOW_AHEAD: usize = 3072;
const SYNTAX_WINDOW_MAX: usize = 16 * 1024;
const SYNTAX_TOP_LEVEL_LOOKBACK_LINES: usize = 80;

/// Byte and point description of a single text edit for incremental reparsing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyntaxEdit {
    /// Start byte offset of the replaced range in the document.
    pub start_byte: usize,
    /// End byte offset of the replaced range before the edit.
    pub old_end_byte: usize,
    /// End byte offset of the inserted text after the edit.
    pub new_end_byte: usize,
    /// Start row/column point of the replaced range.
    pub start_position: Point,
    /// End row/column point of the replaced range before the edit.
    pub old_end_position: Point,
    /// End row/column point of the inserted text after the edit.
    pub new_end_position: Point,
}

impl SyntaxEdit {
    /// Returns the inverse edit, swapping pre-edit and post-edit endpoints.
    #[must_use]
    pub const fn inverted(self) -> Self {
        Self {
            start_byte: self.start_byte,
            old_end_byte: self.new_end_byte,
            new_end_byte: self.old_end_byte,
            start_position: self.start_position,
            old_end_position: self.new_end_position,
            new_end_position: self.old_end_position,
        }
    }
}

impl From<SyntaxEdit> for InputEdit {
    fn from(edit: SyntaxEdit) -> Self {
        Self {
            start_byte: edit.start_byte,
            old_end_byte: edit.old_end_byte,
            new_end_byte: edit.new_end_byte,
            start_position: edit.start_position,
            old_end_position: edit.old_end_position,
            new_end_position: edit.new_end_position,
        }
    }
}

/// Byte coverage of the current syntax backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyntaxWindow {
    /// The syntax backend covers the entire document.
    FullDocument,
    /// The syntax tree covers only the half-open byte range `[start, end)`.
    Window {
        /// Inclusive start byte offset of the parsed window.
        start: usize,
        /// Exclusive end byte offset of the parsed window.
        end: usize,
        /// Whether edits have deferred reparsing this window.
        dirty: bool,
    },
    /// An out-of-window edit invalidated the tree and a fresh parse is required.
    Invalidated,
}

#[derive(Default)]
struct HighlightCache {
    generation: u64,
    start: usize,
    end: usize,
    ranges: Rc<IndexedStyleLayer>,
}

struct SourceChunkIter<'a> {
    text: &'a dyn TextSource,
    current_pos: usize,
    end: usize,
}

impl<'a> Iterator for SourceChunkIter<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        if self.current_pos >= self.end {
            return None;
        }
        let chunk = self.text.chunk_at(self.current_pos);
        if chunk.is_empty() {
            return None;
        }
        let take = (self.end - self.current_pos).min(chunk.len());
        self.current_pos += take;
        Some(&chunk[..take])
    }
}

/// Proof token guaranteeing the syntax backend cleanly covers `range`.
#[must_use = "call highlight() to obtain style spans for the prepared window"]
pub struct PreparedSyntax<'a> {
    highlighter: &'a SyntaxHighlighter,
    range: Range<usize>,
}

impl std::fmt::Debug for PreparedSyntax<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedSyntax")
            .field("range", &self.range)
            .finish_non_exhaustive()
    }
}

impl PreparedSyntax<'_> {
    /// Returns cached syntax highlight spans covering the prepared range.
    #[must_use]
    pub fn highlight(&self, text: &dyn TextSource) -> Rc<IndexedStyleLayer> {
        self.highlighter
            .highlight_range_inner(text, self.range.clone())
    }
}

struct CompiledHighlights {
    ts_lang: tree_sitter::Language,
    query: Query,
    styles: Box<[Style]>,
}

fn compiled_highlights(language: Language) -> Option<&'static CompiledHighlights> {
    static RUST: OnceLock<Option<CompiledHighlights>> = OnceLock::new();
    static C: OnceLock<Option<CompiledHighlights>> = OnceLock::new();
    static GO: OnceLock<Option<CompiledHighlights>> = OnceLock::new();
    static TYPESCRIPT: OnceLock<Option<CompiledHighlights>> = OnceLock::new();
    static TSX: OnceLock<Option<CompiledHighlights>> = OnceLock::new();
    static JAVASCRIPT: OnceLock<Option<CompiledHighlights>> = OnceLock::new();
    static JSX: OnceLock<Option<CompiledHighlights>> = OnceLock::new();
    static HTML: OnceLock<Option<CompiledHighlights>> = OnceLock::new();
    static CSS: OnceLock<Option<CompiledHighlights>> = OnceLock::new();

    let cell = match language {
        Language::Rust => &RUST,
        Language::C => &C,
        Language::Go => &GO,
        Language::TypeScript => &TYPESCRIPT,
        Language::Tsx => &TSX,
        Language::JavaScript => &JAVASCRIPT,
        Language::Jsx => &JSX,
        Language::Html => &HTML,
        Language::Css => &CSS,
        Language::Cpp | Language::Dotenv => return None,
    };
    cell.get_or_init(|| {
        let (ts_lang, highlights_query_source) = language.tree_sitter_grammar()?;
        let query = Query::new(&ts_lang, highlights_query_source).ok()?;
        let styles = build_capture_styles(query.capture_names()).into_boxed_slice();
        Some(CompiledHighlights {
            ts_lang,
            query,
            styles,
        })
    })
    .as_ref()
}

struct TreeSitterBackend {
    parser: Parser,
    tree: Tree,
    window: SyntaxWindow,
    highlights: &'static CompiledHighlights,
    query_cursor: RefCell<QueryCursor>,
}

impl TreeSitterBackend {
    /// Ensures the syntax tree cleanly covers `range`, returning `true` when
    /// reparsing updated the tree and the highlighter generation should advance.
    fn ensure_window_for_range(&mut self, text: &dyn TextSource, range: Range<usize>) -> bool {
        let covering_window = match self.window {
            SyntaxWindow::Window { start, end, dirty }
                if range.start >= start && range.end <= end =>
            {
                Some((start, end, dirty))
            }
            SyntaxWindow::Window { .. } | SyntaxWindow::Invalidated => None,
            SyntaxWindow::FullDocument => return false,
        };
        if matches!(covering_window, Some((_, _, false))) {
            return false;
        }
        if let Some((win_start, win_end, true)) = covering_window
            && win_end.saturating_sub(win_start) <= SYNTAX_WINDOW_MAX
        {
            let ts_range = ts_range_for_bytes(text, win_start, win_end);
            if self.parser.set_included_ranges(&[ts_range]).is_ok()
                && let Some(new_tree) = self.parser.parse_with_options(
                    &mut |byte_offset: usize, _position: Point| -> &[u8] {
                        text.chunk_at(byte_offset)
                    },
                    Some(&self.tree),
                    None,
                )
            {
                self.tree = new_tree;
                self.window = SyntaxWindow::Window {
                    start: win_start,
                    end: win_end,
                    dirty: false,
                };
                return true;
            }
        }
        let (new_start, new_end) = compute_syntax_window(text, range.start, range.end);
        let ts_range = ts_range_for_bytes(text, new_start, new_end);
        if self.parser.set_included_ranges(&[ts_range]).is_ok()
            && let Some(new_tree) = self.parser.parse_with_options(
                &mut |byte_offset: usize, _position: Point| -> &[u8] { text.chunk_at(byte_offset) },
                None,
                None,
            )
        {
            self.tree = new_tree;
            self.window = SyntaxWindow::Window {
                start: new_start,
                end: new_end,
                dirty: false,
            };
            true
        } else {
            self.window = SyntaxWindow::Invalidated;
            false
        }
    }

    fn apply_edit(&mut self, text: &dyn TextSource, edit: SyntaxEdit) {
        let len = text.len();

        if self.window == SyntaxWindow::FullDocument && len <= FULL_SYNTAX_PARSE_LIMIT {
            self.tree.edit(&edit.into());
            if let Some(new_tree) = self.parser.parse_with_options(
                &mut |byte_offset: usize, _position: Point| -> &[u8] { text.chunk_at(byte_offset) },
                Some(&self.tree),
                None,
            ) {
                self.tree = new_tree;
            } else {
                // Force a fresh parse on next query instead of retaining a partially edited tree.
                self.window = SyntaxWindow::Invalidated;
            }
            return;
        }

        if let SyntaxWindow::Window {
            start: win_start,
            end: win_end,
            dirty: _,
        } = self.window
            && edit.start_byte >= win_start
            && edit.old_end_byte <= win_end
        {
            let new_win_end = win_end
                .saturating_sub(edit.old_end_byte)
                .saturating_add(edit.new_end_byte)
                .clamp(win_start, len);
            self.tree.edit(&edit.into());
            self.window = SyntaxWindow::Window {
                start: win_start,
                end: new_win_end,
                dirty: true,
            };
            return;
        }

        // Invalidate the syntax window so `ensure_window_for_range` performs a
        // fresh parse (`old_tree = None`) instead of reusing a stale tree.
        self.window = SyntaxWindow::Invalidated;
    }

    fn is_in_comment_or_string(&self, language: Language, probe: usize) -> bool {
        let Some(mut node) = self
            .tree
            .root_node()
            .descendant_for_byte_range(probe, probe)
        else {
            return false;
        };
        let comment_and_string_kinds = language.comment_and_string_node_kinds();
        let interpolation_kinds = language.interpolation_node_kinds();
        loop {
            let kind = node.kind();
            if comment_and_string_kinds.contains(&kind) {
                return true;
            }
            if interpolation_kinds.contains(&kind) {
                return false;
            }
            match node.parent() {
                Some(parent) => node = parent,
                None => return false,
            }
        }
    }

    fn compute_highlight_layer(
        &self,
        text: &dyn TextSource,
        query_range: Range<usize>,
    ) -> Rc<IndexedStyleLayer> {
        let spans = {
            let mut cursor = self.query_cursor.borrow_mut();
            cursor.set_byte_range(query_range.clone());
            let mut chunk_provider = |node: TSNode<'_>| -> SourceChunkIter<'_> {
                let byte_range = node.byte_range();
                SourceChunkIter {
                    text,
                    current_pos: byte_range.start,
                    end: byte_range.end,
                }
            };
            let mut captures = cursor.captures(
                &self.highlights.query,
                self.tree.root_node(),
                &mut chunk_provider,
            );
            let capacity = query_range.len() / 5;
            let mut spans = Vec::with_capacity(capacity);
            while let Some((mat, capture_index)) = captures.next() {
                let capture = mat.captures()[*capture_index];
                let byte_range = capture.node.byte_range();
                if byte_range.start < byte_range.end {
                    let style = usize::try_from(capture.index)
                        .ok()
                        .and_then(|idx| self.highlights.styles.get(idx))
                        .copied()
                        .unwrap_or(DEFAULT_SYNTAX_STYLE);
                    spans.push(TextStyleSpan::new(byte_range, style));
                }
            }
            spans
        };
        build_highlight_layer(spans)
    }
}

pub(super) fn build_highlight_layer(mut spans: Vec<TextStyleSpan>) -> Rc<IndexedStyleLayer> {
    spans.sort_by(|a, b| {
        a.range
            .start
            .cmp(&b.range.start)
            .then_with(|| b.range.end.cmp(&a.range.end))
    });
    Rc::new(IndexedStyleLayer::from_spans(spans))
}

enum HighlighterBackend {
    TreeSitter(Box<TreeSitterBackend>),
    Dotenv,
}

/// Incremental, windowed syntax highlighter owning its backend and highlight cache.
pub struct SyntaxHighlighter {
    language: Language,
    backend: HighlighterBackend,
    generation: u64,
    cache: RefCell<HighlightCache>,
}

impl std::fmt::Debug for SyntaxHighlighter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = f.debug_struct("SyntaxHighlighter");
        s.field("language", &self.language)
            .field("window", &self.window())
            .field("generation", &self.generation);
        match &self.backend {
            HighlighterBackend::TreeSitter(ts) => {
                s.field("styles_len", &ts.highlights.styles.len());
            }
            HighlighterBackend::Dotenv => {
                s.field("backend", &"dotenv");
            }
        }
        s.finish_non_exhaustive()
    }
}

impl SyntaxHighlighter {
    /// Creates a highlighter for `language` and parses `initial_content`.
    ///
    /// Returns `None` if `language` has no syntax highlighting backend or parsing fails.
    #[must_use]
    pub fn new(language: Language, initial_content: &str) -> Option<Self> {
        if language == Language::Dotenv {
            return Some(Self {
                language,
                backend: HighlighterBackend::Dotenv,
                generation: 1,
                cache: RefCell::new(HighlightCache::default()),
            });
        }
        let highlights = compiled_highlights(language)?;
        let mut parser = Parser::new();
        parser.set_language(&highlights.ts_lang).ok()?;
        let (tree, window) = parse_initial(&mut parser, initial_content)?;
        Some(Self {
            language,
            backend: HighlighterBackend::TreeSitter(Box::new(TreeSitterBackend {
                parser,
                tree,
                window,
                highlights,
                query_cursor: RefCell::new(QueryCursor::new()),
            })),
            generation: 1,
            cache: RefCell::new(HighlightCache::default()),
        })
    }

    /// Creates a highlighter inferred from `path`'s name or extension, if supported.
    #[must_use]
    pub fn for_path(path: impl AsRef<Path>, initial_content: &str) -> Option<Self> {
        Self::new(Language::from_path(path)?, initial_content)
    }

    /// Current byte coverage of the underlying syntax backend.
    #[must_use]
    pub fn window(&self) -> SyntaxWindow {
        match &self.backend {
            HighlighterBackend::TreeSitter(ts) => ts.window,
            HighlighterBackend::Dotenv => SyntaxWindow::FullDocument,
        }
    }

    /// Returns true when edits have deferred a windowed reparse or invalidated the tree.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        matches!(
            self.window(),
            SyntaxWindow::Window { dirty: true, .. } | SyntaxWindow::Invalidated
        )
    }

    /// Returns true if the syntax tree currently reports any parse errors.
    #[must_use]
    pub fn has_parse_error(&self) -> bool {
        match &self.backend {
            HighlighterBackend::TreeSitter(ts) => ts.tree.root_node().has_error(),
            HighlighterBackend::Dotenv => false,
        }
    }

    /// Ensures the syntax backend cleanly covers `range` and returns a token
    /// permitting highlight queries for that exact range.
    pub fn prepare_window<'a>(
        &'a mut self,
        text: &dyn TextSource,
        range: Range<usize>,
    ) -> PreparedSyntax<'a> {
        self.ensure_window_for_range(text, range.clone());
        PreparedSyntax {
            highlighter: self,
            range,
        }
    }

    /// Ensures the syntax tree cleanly covers `range` before querying.
    fn ensure_window_for_range(&mut self, text: &dyn TextSource, range: Range<usize>) {
        match &mut self.backend {
            HighlighterBackend::TreeSitter(ts) => {
                if ts.ensure_window_for_range(text, range) {
                    self.generation = self.generation.wrapping_add(1);
                }
            }
            HighlighterBackend::Dotenv => {}
        }
    }

    /// Applies an edit to the highlighter, invalidating the cache and updating incremental state.
    pub fn apply_edit(&mut self, text: &dyn TextSource, edit: SyntaxEdit) {
        self.generation = self.generation.wrapping_add(1);
        match &mut self.backend {
            HighlighterBackend::TreeSitter(ts) => ts.apply_edit(text, edit),
            HighlighterBackend::Dotenv => {}
        }
    }

    /// Returns cached syntax highlight spans covering `query_range`.
    fn highlight_range_inner(
        &self,
        text: &dyn TextSource,
        query_range: Range<usize>,
    ) -> Rc<IndexedStyleLayer> {
        {
            let cache = self.cache.borrow();
            if cache.generation == self.generation
                && cache.start == query_range.start
                && cache.end == query_range.end
            {
                return Rc::clone(&cache.ranges);
            }
        }
        let layer = self.compute_highlight_layer(text, query_range.clone());
        *self.cache.borrow_mut() = HighlightCache {
            generation: self.generation,
            start: query_range.start,
            end: query_range.end,
            ranges: Rc::clone(&layer),
        };
        layer
    }

    /// Returns true if the byte immediately before `byte_offset` lies in a comment or string.
    ///
    /// Refreshes a dirty or out-of-window parse before querying so callers on
    /// large files can never observe a stale tree.
    #[must_use]
    pub fn is_in_comment_or_string(&mut self, text: &dyn TextSource, byte_offset: usize) -> bool {
        match &mut self.backend {
            HighlighterBackend::TreeSitter(ts) => {
                let probe = byte_offset.saturating_sub(1);
                let ensure_end = byte_offset.max(probe.saturating_add(1)).min(text.len());
                if ts.ensure_window_for_range(text, probe..ensure_end) {
                    self.generation = self.generation.wrapping_add(1);
                }
                ts.is_in_comment_or_string(self.language, probe)
            }
            HighlighterBackend::Dotenv => dotenv::is_in_comment_or_string(text, byte_offset),
        }
    }

    fn compute_highlight_layer(
        &self,
        text: &dyn TextSource,
        query_range: Range<usize>,
    ) -> Rc<IndexedStyleLayer> {
        match &self.backend {
            HighlighterBackend::TreeSitter(ts) => ts.compute_highlight_layer(text, query_range),
            HighlighterBackend::Dotenv => dotenv::highlight_range(text, query_range),
        }
    }
}

fn parse_initial(parser: &mut Parser, initial_content: &str) -> Option<(Tree, SyntaxWindow)> {
    if initial_content.len() <= FULL_SYNTAX_PARSE_LIMIT {
        // INTENTIONAL: resetting included ranges to empty is always valid.
        let _ = parser.set_included_ranges(&[]);
        return Some((
            parser.parse(initial_content, None)?,
            SyntaxWindow::FullDocument,
        ));
    }
    let raw_end = initial_content
        .ceil_char_boundary((SYNTAX_WINDOW_AHEAD + SYNTAX_WINDOW_BACK).min(initial_content.len()));
    let win_end = initial_content[raw_end..]
        .find('\n')
        .map(|rel| raw_end + rel + 1)
        .unwrap_or(initial_content.len());
    let end_row = initial_content[..win_end]
        .bytes()
        .filter(|&b| b == b'\n')
        .count();
    let end_col = initial_content[..win_end]
        .rfind('\n')
        .map(|nl| win_end - nl - 1)
        .unwrap_or(win_end);
    let ts_range = tree_sitter::Range {
        start_byte: 0,
        end_byte: win_end,
        start_point: Point::new(0, 0),
        end_point: Point::new(end_row, end_col),
    };
    if parser.set_included_ranges(&[ts_range]).is_ok() {
        Some((
            parser.parse(initial_content, None)?,
            SyntaxWindow::Window {
                start: 0,
                end: win_end,
                dirty: false,
            },
        ))
    } else {
        // INTENTIONAL: resetting included ranges to empty is always valid.
        let _ = parser.set_included_ranges(&[]);
        Some((
            parser.parse(initial_content, None)?,
            SyntaxWindow::FullDocument,
        ))
    }
}

fn ts_range_for_bytes(text: &dyn TextSource, start: usize, end: usize) -> tree_sitter::Range {
    let len = text.len();
    let start = start.min(len);
    let end = end.clamp(start, len);
    let (s_line, s_line_start) = text.line_and_offset_at(start);
    let (e_line, e_line_start) = text.line_and_offset_at(end);
    tree_sitter::Range {
        start_byte: start,
        end_byte: end,
        start_point: Point::new(s_line, start.saturating_sub(s_line_start)),
        end_point: Point::new(e_line, end.saturating_sub(e_line_start)),
    }
}

fn compute_syntax_window(
    text: &dyn TextSource,
    focus_start: usize,
    focus_end: usize,
) -> (usize, usize) {
    let total = text.len();
    let raw_start = focus_start.saturating_sub(SYNTAX_WINDOW_BACK);
    let (raw_line, raw_line_start) = text.line_and_offset_at(raw_start);
    let mut win_start = raw_line_start;
    if raw_line > 0 {
        let min_line = raw_line.saturating_sub(SYNTAX_TOP_LEVEL_LOOKBACK_LINES);
        let mut line = raw_line;
        while line > min_line {
            let off = text.line_start(line);
            if let Some(&b) = text.chunk_at(off).first()
                && (b.is_ascii_alphabetic() || b == b'#' || b == b'/')
            {
                win_start = off;
                break;
            }
            line -= 1;
        }
        if line == 0 {
            win_start = 0;
        }
    } else {
        win_start = 0;
    }
    let raw_end = focus_end.saturating_add(SYNTAX_WINDOW_AHEAD).min(total);
    let (end_line, _) = text.line_and_offset_at(raw_end);
    let total_lines = text.line_count();
    let win_end = if end_line + 1 < total_lines {
        text.line_start(end_line + 1)
    } else {
        total
    };
    (win_start, win_end.max(win_start))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{piece_tree::PieceTree, text::ReadOnlyText, theme::style_for_capture};

    fn resolved_style_at(layer: &IndexedStyleLayer, source: &str, needle: &str) -> Option<Style> {
        let start = source
            .find(needle)
            .unwrap_or_else(|| panic!("needle {needle:?} not found in source"));
        let mut resolved: Option<Style> = None;
        layer.for_each_overlapping(start..start + 1, |span| {
            resolved = Some(match resolved {
                Some(existing) => existing.patch(span.style),
                None => span.style,
            });
        });
        resolved
    }

    fn compiled_highlights_ptr(hl: &SyntaxHighlighter) -> *const CompiledHighlights {
        match &hl.backend {
            HighlighterBackend::TreeSitter(ts) => std::ptr::from_ref(ts.highlights),
            HighlighterBackend::Dotenv => panic!("expected tree-sitter backend"),
        }
    }

    #[test]
    fn large_file_syntax_window_aligns_multibyte_char_straddling_raw_end() {
        let raw_target = SYNTAX_WINDOW_AHEAD + SYNTAX_WINDOW_BACK;
        let mut content = String::from("// ");
        content.push_str(&"a".repeat(raw_target - content.len() - 2));
        content.push_str("🦀\n");
        let expected_win_end = content.len();
        while content.len() <= FULL_SYNTAX_PARSE_LIMIT {
            content.push_str("fn sample() { let value = 42; }\n");
        }

        assert!(content.len() > FULL_SYNTAX_PARSE_LIMIT);
        assert!(!content.is_char_boundary(raw_target));

        let hl = SyntaxHighlighter::for_path("large_utf8.rs", &content).unwrap();
        let SyntaxWindow::Window {
            start: win_start,
            end: win_end,
            ..
        } = hl.window()
        else {
            panic!("large file should initialize a syntax window");
        };
        assert_eq!(win_start, 0);
        assert_eq!(win_end, expected_win_end);
        assert!(content.is_char_boundary(win_end));
    }

    #[test]
    fn large_file_syntax_window_multibyte_without_trailing_newline() {
        let raw_target = SYNTAX_WINDOW_AHEAD + SYNTAX_WINDOW_BACK;
        let mut content = String::from("// ");
        content.push_str(&"a".repeat(raw_target - content.len() - 1));
        content.push('é');
        content.push_str(&"b".repeat(FULL_SYNTAX_PARSE_LIMIT));

        let hl = SyntaxHighlighter::new(Language::Rust, &content).unwrap();
        let SyntaxWindow::Window {
            start: win_start,
            end: win_end,
            ..
        } = hl.window()
        else {
            panic!("large file should initialize a syntax window");
        };
        assert_eq!(win_start, 0);
        assert_eq!(win_end, content.len());
    }

    #[test]
    fn is_in_comment_or_string_refreshes_dirty_large_window_automatically() {
        let mut content = String::from("fn main() {\n    let x = 1;\n}\n");
        while content.len() <= FULL_SYNTAX_PARSE_LIMIT {
            content.push_str("fn filler() { let count = 42; }\n");
        }
        let mut tree = PieceTree::new(&content);
        let mut hl = SyntaxHighlighter::new(Language::Rust, &content).unwrap();
        assert!(matches!(hl.window(), SyntaxWindow::Window { .. }));
        assert!(!hl.is_in_comment_or_string(&tree, 16));

        // Insert `// ` at start of line 1 so byte 16 is now inside a comment.
        let insert_at = "fn main() {\n".len();
        tree.insert("// ", insert_at);
        hl.apply_edit(
            &tree,
            SyntaxEdit {
                start_byte: insert_at,
                old_end_byte: insert_at,
                new_end_byte: insert_at + 3,
                start_position: Point::new(1, 0),
                old_end_position: Point::new(1, 0),
                new_end_position: Point::new(1, 3),
            },
        );
        assert!(hl.is_dirty());
        // Querying directly without calling ensure_window_for_range must still see the comment.
        assert!(hl.is_in_comment_or_string(&tree, insert_at + 6));
        assert!(!hl.is_dirty());
    }

    #[test]
    fn highlight_range_caches_until_edit_and_styles_keywords() {
        let source = "fn main() { let x = 1; }\n";
        let mut tree = PieceTree::new(source);
        let mut hl = SyntaxHighlighter::for_path("demo.rs", source).unwrap();

        let first = hl.prepare_window(&tree, 0..source.len()).highlight(&tree);
        let second = hl.prepare_window(&tree, 0..source.len()).highlight(&tree);
        assert!(Rc::ptr_eq(&first, &second));

        let kw_style = style_for_capture("keyword");
        let mut has_kw = false;
        first.for_each_overlapping(0..2, |span| {
            has_kw |= span.style.fg == kw_style.fg;
        });
        assert!(has_kw);

        tree.insert("// comment\n", 0);
        hl.apply_edit(
            &tree,
            SyntaxEdit {
                start_byte: 0,
                old_end_byte: 0,
                new_end_byte: 11,
                start_position: Point::new(0, 0),
                old_end_position: Point::new(0, 0),
                new_end_position: Point::new(1, 0),
            },
        );
        let after = hl.prepare_window(&tree, 0..tree.len()).highlight(&tree);
        assert!(!Rc::ptr_eq(&first, &after));
    }

    #[test]
    fn c_highlighter_styles_preprocessor_and_detects_system_strings() {
        let source = "#include <stdio.h>\nint x = 1;\n";
        let text = ReadOnlyText::new(source);
        let mut hl = SyntaxHighlighter::for_path("main.c", source).unwrap();
        assert!(hl.is_in_comment_or_string(&text, 12));
        assert!(!hl.is_in_comment_or_string(&text, 22));
    }

    #[test]
    fn go_highlighter_styles_tokens_with_specific_capture_precedence() {
        let source = concat!(
            "// line comment\n",
            "package main\n",
            "func greet(name string) int {\n",
            "    fmt.Println(\"hi\\n\", `raw`, 'a')\n",
            "    return len(name)\n",
            "}\n",
        );
        let text = ReadOnlyText::new(source);
        let mut hl = SyntaxHighlighter::for_path("main.go", source).unwrap();
        assert!(!hl.has_parse_error());
        let layer = hl.prepare_window(&text, 0..source.len()).highlight(&text);

        let style_at = |needle: &str| {
            resolved_style_at(&layer, source, needle).expect("expected syntax style for Go token")
        };

        assert_eq!(style_at("// line"), style_for_capture("comment"));
        assert_eq!(style_at("package"), style_for_capture("keyword"));
        assert_eq!(style_at("func"), style_for_capture("keyword"));
        assert_eq!(style_at("greet"), style_for_capture("function"));
        assert_eq!(
            style_at("name string"),
            style_for_capture("variable.parameter")
        );
        assert_eq!(style_at("string"), style_for_capture("type"));
        assert_eq!(style_at("Println"), style_for_capture("function.method"));
        assert_eq!(style_at("\"hi"), style_for_capture("string"));
        assert_eq!(style_at("\\n"), style_for_capture("escape"));
        assert_eq!(style_at("`raw`"), style_for_capture("string"));
        assert_eq!(style_at("'a'"), style_for_capture("string"));
        assert_eq!(style_at("len("), style_for_capture("function.builtin"));
    }

    #[test]
    fn go_highlighter_detects_comments_strings_raw_strings_and_runes() {
        let source = concat!(
            "// line\n",
            "/* block */\n",
            "package main\n",
            "var a = \"hello\"\n",
            "var b = `raw`\n",
            "var c = 'x'\n",
        );
        let text = ReadOnlyText::new(source);
        let mut hl = SyntaxHighlighter::for_path("main.go", source).unwrap();

        let probe_inside = |needle: &str| source.find(needle).unwrap() + 2;
        assert!(hl.is_in_comment_or_string(&text, probe_inside("// line")));
        assert!(hl.is_in_comment_or_string(&text, probe_inside("/* block */")));
        assert!(hl.is_in_comment_or_string(&text, probe_inside("\"hello\"")));
        assert!(hl.is_in_comment_or_string(&text, probe_inside("`raw`")));
        assert!(hl.is_in_comment_or_string(&text, probe_inside("'x'")));
        assert!(!hl.is_in_comment_or_string(&text, probe_inside("package main")));
    }

    #[test]
    fn html_highlighter_styles_tokens_probes_strings_and_invalidates_cache() {
        let source = concat!(
            "<!DOCTYPE html>\n",
            "<!-- header comment -->\n",
            "<div id=\"app\" class='main' data-flag>\n",
            "  <p>Hello &amp; &#169;</p>\n",
            "  <br />\n",
            "</div>\n",
        );
        let mut tree = PieceTree::new(source);
        let mut hl = SyntaxHighlighter::for_path("index.html", source).unwrap();
        assert!(!hl.has_parse_error());

        let first = hl.prepare_window(&tree, 0..source.len()).highlight(&tree);
        let second = hl.prepare_window(&tree, 0..source.len()).highlight(&tree);
        assert!(Rc::ptr_eq(&first, &second));

        let style_at = |needle: &str| {
            resolved_style_at(&first, source, needle).expect("expected syntax style for HTML token")
        };

        assert_eq!(style_at("<!DOCTYPE"), style_for_capture("keyword"));
        assert_eq!(style_at("DOCTYPE"), style_for_capture("keyword"));
        assert_eq!(style_at("<!-- header"), style_for_capture("comment"));
        assert_eq!(style_at("<div"), style_for_capture("tag.delimiter"));
        assert_eq!(style_at("div id"), style_for_capture("tag"));
        assert_eq!(style_at("id="), style_for_capture("tag.attribute"));
        assert_eq!(style_at("=\"app\""), style_for_capture("operator"));
        assert_eq!(style_at("\"app\""), style_for_capture("string"));
        assert_eq!(style_at("app\""), style_for_capture("string"));
        assert_eq!(style_at("class="), style_for_capture("tag.attribute"));
        assert_eq!(style_at("'main'"), style_for_capture("string"));
        assert_eq!(style_at("data-flag"), style_for_capture("tag.attribute"));
        assert_eq!(style_at(">\n  <p>"), style_for_capture("tag.delimiter"));
        assert_eq!(style_at("&amp;"), style_for_capture("escape"));
        assert_eq!(style_at("&#169;"), style_for_capture("escape"));
        assert_eq!(style_at("br />"), style_for_capture("tag"));
        assert_eq!(style_at("/>"), style_for_capture("tag.delimiter"));
        assert_eq!(style_at("</div>"), style_for_capture("tag.delimiter"));

        let probe_inside = |needle: &str| source.find(needle).unwrap() + 2;
        assert!(hl.is_in_comment_or_string(&tree, probe_inside("<!-- header")));
        assert!(hl.is_in_comment_or_string(&tree, probe_inside("\"app\"")));
        assert!(hl.is_in_comment_or_string(&tree, probe_inside("'main'")));
        assert!(!hl.is_in_comment_or_string(&tree, probe_inside("div id")));
        assert!(!hl.is_in_comment_or_string(&tree, probe_inside("Hello")));

        tree.insert("<!-- top -->\n", 0);
        hl.apply_edit(
            &tree,
            SyntaxEdit {
                start_byte: 0,
                old_end_byte: 0,
                new_end_byte: 13,
                start_position: Point::new(0, 0),
                old_end_position: Point::new(0, 0),
                new_end_position: Point::new(1, 0),
            },
        );
        let after = hl.prepare_window(&tree, 0..tree.len()).highlight(&tree);
        assert!(!Rc::ptr_eq(&first, &after));
        assert!(!hl.has_parse_error());

        // Also verify `.htm` files construct an HTML highlighter.
        let htm_hl = SyntaxHighlighter::for_path("legacy.htm", "<p>ok</p>\n").unwrap();
        assert!(!htm_hl.has_parse_error());
    }

    #[test]
    fn css_highlighter_styles_tokens_probes_strings_and_invalidates_cache() {
        let source = concat!(
            "/* theme styles */\n",
            "@media screen and (min-width: 768px) {\n",
            "  * { box-sizing: border-box; }\n",
            "  div.card#hero > a:hover, p::before {\n",
            "    --accent: #cba6f7;\n",
            "    color: var(--accent);\n",
            "    display: flex;\n",
            "    padding: 16px 1.5rem !important;\n",
            "    width: calc(100% - 2 * 8px);\n",
            "    content: \"hi\\n\";\n",
            "  }\n",
            "  input[data-kind=\"primary\"] { border: 1px solid #fff; }\n",
            "}\n",
        );
        let mut tree = PieceTree::new(source);
        let mut hl = SyntaxHighlighter::for_path("app.css", source).unwrap();
        assert!(!hl.has_parse_error());

        let first = hl.prepare_window(&tree, 0..source.len()).highlight(&tree);
        let second = hl.prepare_window(&tree, 0..source.len()).highlight(&tree);
        assert!(Rc::ptr_eq(&first, &second));

        let style_at = |needle: &str| {
            resolved_style_at(&first, source, needle).expect("expected syntax style for CSS token")
        };

        assert_eq!(style_at("/* theme"), style_for_capture("comment"));
        assert_eq!(style_at("@media"), style_for_capture("keyword"));
        assert_eq!(style_at("and ("), style_for_capture("operator"));
        assert_eq!(style_at("min-width"), style_for_capture("property"));
        assert_eq!(style_at("768px"), style_for_capture("number"));
        assert_eq!(style_at("px)"), style_for_capture("type"));
        assert_eq!(style_at("* {"), style_for_capture("tag"));
        assert_eq!(style_at("div.card"), style_for_capture("tag"));
        assert_eq!(style_at("card#hero"), style_for_capture("type"));
        assert_eq!(
            style_at("#hero >"),
            style_for_capture("punctuation.delimiter")
        );
        assert_eq!(style_at("hero >"), style_for_capture("label"));
        assert_eq!(style_at("> a:hover"), style_for_capture("operator"));
        assert_eq!(style_at("a:hover"), style_for_capture("tag"));
        assert_eq!(style_at("hover,"), style_for_capture("attribute"));
        assert_eq!(style_at("p::before"), style_for_capture("tag"));
        assert_eq!(style_at("before {"), style_for_capture("attribute"));
        assert_eq!(style_at("--accent:"), style_for_capture("variable"));
        assert_eq!(style_at("#cba6f7"), style_for_capture("constant"));
        assert_eq!(style_at("color:"), style_for_capture("property"));
        assert_eq!(style_at("var("), style_for_capture("function"));
        assert_eq!(style_at("--accent)"), style_for_capture("variable"));
        assert_eq!(style_at("display:"), style_for_capture("property"));
        assert_eq!(style_at("flex;"), style_for_capture("constant"));
        assert_eq!(style_at("16px"), style_for_capture("number"));
        assert_eq!(style_at("1.5rem"), style_for_capture("number"));
        assert_eq!(style_at("rem "), style_for_capture("type"));
        assert_eq!(style_at("!important"), style_for_capture("keyword"));
        assert_eq!(style_at("calc("), style_for_capture("function"));
        assert_eq!(style_at("% -"), style_for_capture("type"));
        assert_eq!(style_at("* 8px"), style_for_capture("operator"));
        assert_eq!(style_at("\"hi\\n\""), style_for_capture("string"));
        assert_eq!(style_at("\\n\""), style_for_capture("escape"));
        assert_eq!(style_at("data-kind"), style_for_capture("attribute"));
        assert_eq!(
            style_at("{ box-sizing"),
            style_for_capture("punctuation.bracket")
        );
        assert_eq!(
            style_at("[data-kind"),
            style_for_capture("punctuation.bracket")
        );
        assert_eq!(
            style_at("::before"),
            style_for_capture("punctuation.delimiter")
        );

        let probe_inside = |needle: &str| source.find(needle).unwrap() + 2;
        assert!(hl.is_in_comment_or_string(&tree, probe_inside("/* theme")));
        assert!(hl.is_in_comment_or_string(&tree, probe_inside("\"hi\\n\"")));
        assert!(hl.is_in_comment_or_string(&tree, probe_inside("\"primary\"")));
        assert!(!hl.is_in_comment_or_string(&tree, probe_inside("display:")));
        assert!(!hl.is_in_comment_or_string(&tree, probe_inside("div.card")));

        tree.insert("/* top */\n", 0);
        hl.apply_edit(
            &tree,
            SyntaxEdit {
                start_byte: 0,
                old_end_byte: 0,
                new_end_byte: 10,
                start_position: Point::new(0, 0),
                old_end_position: Point::new(0, 0),
                new_end_position: Point::new(1, 0),
            },
        );
        let after = hl.prepare_window(&tree, 0..tree.len()).highlight(&tree);
        assert!(!Rc::ptr_eq(&first, &after));
        assert!(!hl.has_parse_error());
    }

    #[test]
    fn dotenv_highlighter_styles_all_constructs_and_utf8_safely() {
        let source = concat!(
            "# full line comment 🦀\n",
            "  # indented comment\n",
            "export DATABASE_URL=\"postgres://${DB_USER:-admin}@$DB_HOST/app\\n\\\"\\$NO_INTERP\"\n",
            "SINGLE='literal \\n $RAW_VAR ${ALSO_RAW} # not comment'\n",
            "BACKTICK=`hello ${GREET_TARGET} and $WHO # still string`\n",
            "APP_PORT_1=8080 # trailing inline comment\n",
            "NEGATIVE_NUM=-42\n",
            "PI=3.14\n",
            "DEBUG=true\n",
            "PROD=FALSE\n",
            "COLOR=#ff00ff\n",
            "UNQUOTED_INTERP=http://${API_HOST}:$API_PORT/v1\n",
            "UNICODE_VAL=\"café \\é 日本語\"\n",
            "export=keyword_as_key\n",
        );
        let text = ReadOnlyText::new(source);
        let mut hl = SyntaxHighlighter::for_path(".env.local", source).unwrap();
        assert_eq!(hl.window(), SyntaxWindow::FullDocument);
        assert!(!hl.is_dirty());
        assert!(!hl.has_parse_error());

        let layer = hl.prepare_window(&text, 0..source.len()).highlight(&text);
        let style_at = |needle: &str| {
            resolved_style_at(&layer, source, needle)
                .unwrap_or_else(|| panic!("expected syntax style for {needle:?}"))
        };

        // Comments (full-line, indented, inline).
        assert_eq!(style_at("# full line"), style_for_capture("comment"));
        assert_eq!(style_at("# indented"), style_for_capture("comment"));
        assert_eq!(style_at("# trailing inline"), style_for_capture("comment"));

        // Non-comment `#` in COLOR=#ff00ff and inside quotes.
        assert_eq!(resolved_style_at(&layer, source, "#ff00ff"), None);
        assert_eq!(style_at("# not comment"), style_for_capture("string"));
        assert_eq!(style_at("# still string"), style_for_capture("string"));

        // Keyword, keys, and `=` operator.
        assert_eq!(style_at("export DATABASE"), style_for_capture("keyword"));
        assert_eq!(style_at("DATABASE_URL"), style_for_capture("property"));
        assert_eq!(style_at("=\"postgres"), style_for_capture("operator"));
        assert_eq!(style_at("APP_PORT_1"), style_for_capture("property"));
        // `export=keyword_as_key` treats `export` as a key, not a keyword.
        assert_eq!(
            style_at("export=keyword_as_key"),
            style_for_capture("property")
        );

        // Double-quoted string, escapes, and interpolations.
        assert_eq!(style_at("\"postgres"), style_for_capture("string"));
        assert_eq!(
            style_at("${DB_USER"),
            style_for_capture("punctuation.special")
        );
        assert_eq!(style_at("DB_USER"), style_for_capture("variable.builtin"));
        assert_eq!(style_at(":-admin"), style_for_capture("operator"));
        assert_eq!(style_at("admin}"), style_for_capture("string"));
        assert_eq!(
            style_at("}@$DB_HOST"),
            style_for_capture("punctuation.special")
        );
        assert_eq!(
            style_at("$DB_HOST"),
            style_for_capture("punctuation.special")
        );
        assert_eq!(style_at("DB_HOST"), style_for_capture("variable.builtin"));
        assert_eq!(style_at("\\n\\\""), style_for_capture("escape"));
        assert_eq!(style_at("\\\"\\$"), style_for_capture("escape"));
        assert_eq!(style_at("\\$NO_INTERP"), style_for_capture("escape"));
        // Escaped `\$NO_INTERP` must NOT be highlighted as a variable interpolation.
        assert_eq!(style_at("NO_INTERP"), style_for_capture("string"));

        // Interpolation styles must be distinct from string and default styles.
        assert_ne!(
            style_for_capture("punctuation.special"),
            style_for_capture("string")
        );
        assert_ne!(
            style_for_capture("punctuation.special"),
            DEFAULT_SYNTAX_STYLE
        );
        assert_ne!(
            style_for_capture("variable.builtin"),
            style_for_capture("string")
        );
        assert_ne!(style_for_capture("variable.builtin"), DEFAULT_SYNTAX_STYLE);

        // Single-quoted string does NOT interpolate or process escapes.
        assert_eq!(style_at("'literal"), style_for_capture("string"));
        assert_eq!(style_at("\\n $RAW_VAR"), style_for_capture("string"));
        assert_eq!(style_at("$RAW_VAR"), style_for_capture("string"));
        assert_eq!(style_at("${ALSO_RAW}"), style_for_capture("string"));

        // Backtick-quoted string highlights string + interpolations.
        assert_eq!(style_at("`hello"), style_for_capture("string"));
        assert_eq!(
            style_at("${GREET_TARGET}"),
            style_for_capture("punctuation.special")
        );
        assert_eq!(
            style_at("GREET_TARGET"),
            style_for_capture("variable.builtin")
        );
        assert_eq!(style_at("$WHO"), style_for_capture("punctuation.special"));
        assert_eq!(style_at("WHO "), style_for_capture("variable.builtin"));

        // Unquoted numbers and booleans.
        assert_eq!(style_at("8080"), style_for_capture("number"));
        assert_eq!(style_at("-42"), style_for_capture("number"));
        assert_eq!(style_at("3.14"), style_for_capture("number"));
        assert_eq!(style_at("true"), style_for_capture("constant.builtin"));
        assert_eq!(style_at("FALSE"), style_for_capture("constant.builtin"));

        // Unquoted interpolations.
        assert_eq!(
            style_at("${API_HOST}"),
            style_for_capture("punctuation.special")
        );
        assert_eq!(style_at("API_HOST"), style_for_capture("variable.builtin"));
        assert_eq!(
            style_at("$API_PORT"),
            style_for_capture("punctuation.special")
        );
        assert_eq!(style_at("API_PORT"), style_for_capture("variable.builtin"));

        // Multibyte UTF-8 inside string and after backslash never panics and stays aligned.
        assert_eq!(style_at("café"), style_for_capture("string"));
        assert_eq!(style_at("日本語"), style_for_capture("string"));
    }

    #[test]
    fn dotenv_highlighter_supports_multiline_quoted_strings_for_all_quote_types() {
        let source = concat!(
            "DOUBLE=\"line one\n",
            "line two ${USER_NAME}\\n\n",
            "line three\" # after double\n",
            "SINGLE='single 1\n",
            "single 2 $NO_VAR'\n",
            "BACK=`back 1\n",
            "back 2 $YES_VAR`\n",
            "AFTER=123\n",
        );
        let text = ReadOnlyText::new(source);
        let mut hl = SyntaxHighlighter::for_path(".env", source).unwrap();
        let layer = hl.prepare_window(&text, 0..source.len()).highlight(&text);

        let style_at = |needle: &str| {
            resolved_style_at(&layer, source, needle)
                .unwrap_or_else(|| panic!("expected syntax style for {needle:?}"))
        };

        assert_eq!(style_at("line one"), style_for_capture("string"));
        assert_eq!(style_at("line two"), style_for_capture("string"));
        assert_eq!(style_at("USER_NAME"), style_for_capture("variable.builtin"));
        assert_eq!(style_at("\\n\n"), style_for_capture("escape"));
        assert_eq!(style_at("line three"), style_for_capture("string"));
        assert_eq!(style_at("# after double"), style_for_capture("comment"));

        assert_eq!(style_at("single 1"), style_for_capture("string"));
        assert_eq!(style_at("single 2"), style_for_capture("string"));
        assert_eq!(style_at("$NO_VAR"), style_for_capture("string"));

        assert_eq!(style_at("back 1"), style_for_capture("string"));
        assert_eq!(style_at("back 2"), style_for_capture("string"));
        assert_eq!(style_at("YES_VAR"), style_for_capture("variable.builtin"));

        assert_eq!(style_at("AFTER"), style_for_capture("property"));
        assert_eq!(style_at("123"), style_for_capture("number"));
    }

    #[test]
    fn dotenv_highlighter_windows_large_files_with_multiline_lookback() {
        use std::fmt::Write;

        let mut content = String::new();
        let mut i = 0usize;
        while content.len() < 60 * 1024 {
            let _ = writeln!(content, "KEY_{i}=value_{i}");
            i += 1;
        }
        let multi_start = content.len();
        content.push_str("CERT=\"-----BEGIN KEY-----\n");
        let mid_line_offset = content.len();
        content.push_str("MIDDLE_SECRET_BODY\n");
        content.push_str("-----END KEY-----\"\n");
        let tail_offset = content.len();
        content.push_str("FINAL_PORT=9090\n");

        assert!(content.len() > 50 * 1024);
        let text = ReadOnlyText::new(content.clone());
        let mut hl = SyntaxHighlighter::for_path("prod.env", &content).unwrap();
        assert_eq!(hl.window(), SyntaxWindow::FullDocument);
        assert!(!hl.is_dirty());
        assert!(!hl.has_parse_error());

        // Query only from the middle of the multiline string to EOF.
        let layer = hl
            .prepare_window(&text, mid_line_offset..content.len())
            .highlight(&text);

        assert_eq!(
            resolved_style_at(&layer, &content, "MIDDLE_SECRET_BODY"),
            Some(style_for_capture("string"))
        );
        assert_eq!(
            resolved_style_at(&layer, &content, "FINAL_PORT"),
            Some(style_for_capture("property"))
        );
        assert_eq!(
            resolved_style_at(&layer, &content, "9090"),
            Some(style_for_capture("number"))
        );
        // Spans from far above the query range are excluded from the returned layer.
        let mut has_early_span = false;
        layer.for_each_overlapping(0..10, |_| has_early_span = true);
        assert!(!has_early_span);
        assert!(hl.is_in_comment_or_string(&text, mid_line_offset + 5));
        assert!(hl.is_in_comment_or_string(&text, multi_start + 8));
        assert!(!hl.is_in_comment_or_string(&text, tail_offset + 2));
    }

    #[test]
    fn dotenv_highlighter_caches_until_edit_and_invalidates_immediately() {
        let source = "PORT=8080\n";
        let mut tree = PieceTree::new(source);
        let mut hl = SyntaxHighlighter::for_path(".env", source).unwrap();

        let first = hl.prepare_window(&tree, 0..tree.len()).highlight(&tree);
        let second = hl.prepare_window(&tree, 0..tree.len()).highlight(&tree);
        assert!(Rc::ptr_eq(&first, &second));

        tree.insert("# header\n", 0);
        hl.apply_edit(
            &tree,
            SyntaxEdit {
                start_byte: 0,
                old_end_byte: 0,
                new_end_byte: 9,
                start_position: Point::new(0, 0),
                old_end_position: Point::new(0, 0),
                new_end_position: Point::new(1, 0),
            },
        );
        let after = hl.prepare_window(&tree, 0..tree.len()).highlight(&tree);
        assert!(!Rc::ptr_eq(&first, &after));
        let full_text = tree.to_text();
        assert_eq!(
            resolved_style_at(&after, &full_text, "# header"),
            Some(style_for_capture("comment"))
        );
    }

    #[test]
    fn dotenv_is_in_comment_or_string_matches_all_regions() {
        let source = concat!(
            "# top comment\n",
            "\n",
            "export KEY=unquoted # inline comment\n",
            "DQ=\"double\n",
            "multiline\"\n",
            "SQ='single'\n",
            "BQ=`backtick`\n",
        );
        let text = ReadOnlyText::new(source);
        let mut hl = SyntaxHighlighter::for_path(".env", source).unwrap();

        // Empty text and offset 0 always return false.
        let empty = ReadOnlyText::new("");
        assert!(!hl.is_in_comment_or_string(&empty, 0));
        assert!(!hl.is_in_comment_or_string(&text, 0));

        let probe_inside = |needle: &str| source.find(needle).unwrap() + 2;
        assert!(hl.is_in_comment_or_string(&text, probe_inside("# top comment")));
        assert!(hl.is_in_comment_or_string(&text, probe_inside("# inline comment")));
        assert!(hl.is_in_comment_or_string(&text, probe_inside("\"double")));
        assert!(hl.is_in_comment_or_string(&text, probe_inside("multiline\"")));
        assert!(hl.is_in_comment_or_string(&text, probe_inside("'single'")));
        assert!(hl.is_in_comment_or_string(&text, probe_inside("`backtick`")));

        // Blank line, export, key, `=`, and unquoted value return false.
        let blank_line_offset = "# top comment\n".len() + 1;
        assert!(!hl.is_in_comment_or_string(&text, blank_line_offset));
        assert!(!hl.is_in_comment_or_string(&text, probe_inside("export KEY")));
        assert!(!hl.is_in_comment_or_string(&text, probe_inside("KEY=unquoted")));
        assert!(!hl.is_in_comment_or_string(&text, source.find("=unquoted").unwrap() + 1));
        assert!(!hl.is_in_comment_or_string(&text, probe_inside("unquoted")));
    }

    #[test]
    fn dotenv_highlighter_handles_crlf_empty_values_nested_and_malformed_inputs() {
        let source = concat!(
            "# crlf comment\r\n",
            "EMPTY= # comment after empty\r\n",
            "CRLF_PORT=3000\r\n",
            "CRLF_FLAG=false\r\n",
            "NESTED=\"${OUTER:-${INNER:-fallback}}\"\r\n",
            "UNCLOSED=\"still string with trailing\\",
        );
        let text = ReadOnlyText::new(source);
        let mut hl = SyntaxHighlighter::for_path(".env", source).unwrap();
        assert!(format!("{hl:?}").contains("dotenv"));
        let layer = hl.prepare_window(&text, 0..source.len()).highlight(&text);

        assert_eq!(
            resolved_style_at(&layer, source, "# crlf comment"),
            Some(style_for_capture("comment"))
        );
        assert_eq!(
            resolved_style_at(&layer, source, "# comment after empty"),
            Some(style_for_capture("comment"))
        );
        assert_eq!(
            resolved_style_at(&layer, source, "3000"),
            Some(style_for_capture("number"))
        );
        assert_eq!(
            resolved_style_at(&layer, source, "false"),
            Some(style_for_capture("constant.builtin"))
        );
        assert_eq!(
            resolved_style_at(&layer, source, "OUTER"),
            Some(style_for_capture("variable.builtin"))
        );
        assert_eq!(
            resolved_style_at(&layer, source, "INNER"),
            Some(style_for_capture("variable.builtin"))
        );
        assert_eq!(
            resolved_style_at(&layer, source, "still string"),
            Some(style_for_capture("string"))
        );
        // Deeply nested adversarial interpolation never overflows stack or panics.
        let mut deep = String::from("DEEP=\"");
        for _ in 0..40 {
            deep.push_str("${A:-");
        }
        deep.push('x');
        for _ in 0..40 {
            deep.push('}');
        }
        deep.push_str("\"\n");
        let deep_text = ReadOnlyText::new(deep.clone());
        let mut deep_hl = SyntaxHighlighter::new(Language::Dotenv, &deep).unwrap();
        let _ = deep_hl
            .prepare_window(&deep_text, 0..deep.len())
            .highlight(&deep_text);
    }

    #[test]
    fn dotenv_inline_comment_respects_nested_braces_in_interpolation_fallback() {
        let source = "FOO=${BAR:-{x} # fallback} # real comment\n";
        let text = ReadOnlyText::new(source);
        let mut hl = SyntaxHighlighter::for_path(".env", source).unwrap();
        let layer = hl.prepare_window(&text, 0..source.len()).highlight(&text);

        assert_eq!(
            resolved_style_at(&layer, source, "${BAR"),
            Some(style_for_capture("punctuation.special"))
        );
        assert_eq!(
            resolved_style_at(&layer, source, "BAR:-"),
            Some(style_for_capture("variable.builtin"))
        );
        assert_eq!(
            resolved_style_at(&layer, source, ":-{x}"),
            Some(style_for_capture("operator"))
        );
        // `# fallback` sits inside `${BAR:-...}` and must not be treated as a comment.
        assert_eq!(resolved_style_at(&layer, source, "# fallback"), None);
        assert_eq!(
            resolved_style_at(&layer, source, "} # real"),
            Some(style_for_capture("punctuation.special"))
        );
        assert_eq!(
            resolved_style_at(&layer, source, "# real comment"),
            Some(style_for_capture("comment"))
        );

        let fallback_probe = source.find("# fallback").unwrap() + 2;
        let real_comment_probe = source.find("# real comment").unwrap() + 2;
        assert!(!hl.is_in_comment_or_string(&text, fallback_probe));
        assert!(hl.is_in_comment_or_string(&text, real_comment_probe));
    }

    #[test]
    fn highlighters_for_same_language_reuse_compiled_query() {
        let first = SyntaxHighlighter::new(Language::Rust, "fn a() {}\n").unwrap();
        let second = SyntaxHighlighter::new(Language::Rust, "fn b() {}\n").unwrap();
        assert_eq!(
            compiled_highlights_ptr(&first),
            compiled_highlights_ptr(&second)
        );
        let go_first = SyntaxHighlighter::new(Language::Go, "package a\n").unwrap();
        let go_second = SyntaxHighlighter::new(Language::Go, "package b\n").unwrap();
        assert_eq!(
            compiled_highlights_ptr(&go_first),
            compiled_highlights_ptr(&go_second)
        );
        let html_first = SyntaxHighlighter::new(Language::Html, "<div>a</div>\n").unwrap();
        let html_second = SyntaxHighlighter::new(Language::Html, "<p>b</p>\n").unwrap();
        assert_eq!(
            compiled_highlights_ptr(&html_first),
            compiled_highlights_ptr(&html_second)
        );
        let css_first = SyntaxHighlighter::new(Language::Css, "a { color: red; }\n").unwrap();
        let css_second = SyntaxHighlighter::new(Language::Css, "p { margin: 0; }\n").unwrap();
        assert_eq!(
            compiled_highlights_ptr(&css_first),
            compiled_highlights_ptr(&css_second)
        );
        let ts_first =
            SyntaxHighlighter::new(Language::TypeScript, "const a: number = 1;\n").unwrap();
        let ts_second =
            SyntaxHighlighter::new(Language::TypeScript, "const b: string = \"x\";\n").unwrap();
        assert_eq!(
            compiled_highlights_ptr(&ts_first),
            compiled_highlights_ptr(&ts_second)
        );
        let tsx_first = SyntaxHighlighter::new(Language::Tsx, "const a = <div />;\n").unwrap();
        let tsx_second = SyntaxHighlighter::new(Language::Tsx, "const b = <span />;\n").unwrap();
        assert_eq!(
            compiled_highlights_ptr(&tsx_first),
            compiled_highlights_ptr(&tsx_second)
        );
        assert_ne!(
            compiled_highlights_ptr(&ts_first),
            compiled_highlights_ptr(&tsx_first)
        );
        let js_first = SyntaxHighlighter::new(Language::JavaScript, "const a = 1;\n").unwrap();
        let js_second = SyntaxHighlighter::new(Language::JavaScript, "const b = \"x\";\n").unwrap();
        assert_eq!(
            compiled_highlights_ptr(&js_first),
            compiled_highlights_ptr(&js_second)
        );
        let jsx_first = SyntaxHighlighter::new(Language::Jsx, "const a = <div />;\n").unwrap();
        let jsx_second = SyntaxHighlighter::new(Language::Jsx, "const b = <span />;\n").unwrap();
        assert_eq!(
            compiled_highlights_ptr(&jsx_first),
            compiled_highlights_ptr(&jsx_second)
        );
        assert_ne!(
            compiled_highlights_ptr(&js_first),
            compiled_highlights_ptr(&jsx_first)
        );
        assert_ne!(
            compiled_highlights_ptr(&js_first),
            compiled_highlights_ptr(&ts_first)
        );
        assert!(SyntaxHighlighter::new(Language::Dotenv, "A=1\n").is_some());
        assert!(SyntaxHighlighter::new(Language::Cpp, "int main() {}\n").is_none());
    }

    #[test]
    fn typescript_highlighter_styles_tokens_caches_and_invalidates_on_edit() {
        let source = concat!(
            "// line comment\n",
            "/* block comment */\n",
            "import type { Config } from \"./config\";\n",
            "export interface User<T extends object> {\n",
            "  readonly id: number;\n",
            "  name?: string;\n",
            "}\n",
            "type Unwrap<T> = T extends Promise<infer U> ? U : never;\n",
            "type Keys = keyof Config;\n",
            "enum Status { Active = 1 }\n",
            "namespace Util { export declare const VERSION: string; }\n",
            "@sealed\n",
            "@Component({ selector: \"app\" })\n",
            "export abstract class Service extends Base implements User<Config> {\n",
            "  public readonly id = 42;\n",
            "  private flag = true;\n",
            "  protected empty = null;\n",
            "  override async fetch(url: string, retries?: number): Promise<void> {\n",
            "    const greet = (who: string) => `hi ${who.trim()}\\n`;\n",
            "    const pat = /^abc\\d+$/gi;\n",
            "    const check = this.flag && void 0 === undefined;\n",
            "    const cfg = { id: this.id } satisfies Partial<Config>;\n",
            "    return super.run(greet(url), pat, check, cfg as unknown);\n",
            "  }\n",
            "}\n",
            "function isString(v: unknown): v is string { return typeof v === \"string\"; }\n",
        );
        let mut tree = PieceTree::new(source);
        let mut hl = SyntaxHighlighter::for_path("service.ts", source).unwrap();
        assert!(!hl.has_parse_error(), "TS sample must parse cleanly");

        let first = hl.prepare_window(&tree, 0..source.len()).highlight(&tree);
        let second = hl.prepare_window(&tree, 0..source.len()).highlight(&tree);
        assert!(Rc::ptr_eq(&first, &second));

        let style_at = |needle: &str| {
            resolved_style_at(&first, source, needle)
                .unwrap_or_else(|| panic!("expected syntax style for TS token {needle:?}"))
        };

        assert_eq!(style_at("// line"), style_for_capture("comment"));
        assert_eq!(style_at("/* block"), style_for_capture("comment"));
        assert_eq!(style_at("import type"), style_for_capture("keyword"));
        assert_eq!(style_at("from \"./config\""), style_for_capture("keyword"));
        assert_eq!(style_at("\"./config\""), style_for_capture("string"));
        assert_eq!(style_at("export interface"), style_for_capture("keyword"));
        assert_eq!(style_at("interface User"), style_for_capture("keyword"));
        assert_eq!(style_at("User<T"), style_for_capture("type"));
        assert_eq!(
            style_at("<T extends"),
            style_for_capture("punctuation.bracket")
        );
        assert_eq!(style_at("readonly id"), style_for_capture("keyword"));
        assert_eq!(style_at("id: number"), style_for_capture("property"));
        assert_eq!(style_at("number;"), style_for_capture("type.builtin"));
        assert_eq!(style_at("infer U"), style_for_capture("keyword"));
        assert_eq!(style_at("keyof Config"), style_for_capture("keyword"));
        assert_eq!(style_at("enum Status"), style_for_capture("keyword"));
        assert_eq!(style_at("Status {"), style_for_capture("type"));
        assert_eq!(style_at("Active = 1"), style_for_capture("constant"));
        assert_eq!(style_at("namespace Util"), style_for_capture("keyword"));
        assert_eq!(style_at("declare const"), style_for_capture("keyword"));
        assert_eq!(style_at("@sealed"), style_for_capture("attribute"));
        assert_eq!(style_at("sealed\n"), style_for_capture("attribute"));
        assert_eq!(style_at("@Component"), style_for_capture("attribute"));
        assert_eq!(style_at("Component({"), style_for_capture("attribute"));
        assert_eq!(style_at("selector: \"app\""), style_for_capture("property"));
        assert_eq!(style_at("abstract class"), style_for_capture("keyword"));
        assert_eq!(style_at("Service extends"), style_for_capture("type"));
        assert_eq!(style_at("implements User"), style_for_capture("keyword"));
        assert_eq!(style_at("public readonly"), style_for_capture("keyword"));
        assert_eq!(style_at("42;"), style_for_capture("number"));
        assert_eq!(style_at("private flag"), style_for_capture("keyword"));
        assert_eq!(style_at("true;"), style_for_capture("constant.builtin"));
        assert_eq!(style_at("protected empty"), style_for_capture("keyword"));
        assert_eq!(style_at("null;"), style_for_capture("constant.builtin"));
        assert_eq!(style_at("override async"), style_for_capture("keyword"));
        assert_eq!(style_at("async fetch"), style_for_capture("keyword"));
        assert_eq!(style_at("fetch(url"), style_for_capture("function.method"));
        assert_eq!(
            style_at("url: string"),
            style_for_capture("variable.parameter")
        );
        assert_eq!(
            style_at("retries?: number"),
            style_for_capture("variable.parameter")
        );
        assert_eq!(style_at("void>"), style_for_capture("type.builtin"));
        assert_eq!(style_at("greet = (who"), style_for_capture("function"));
        assert_eq!(
            style_at("who: string"),
            style_for_capture("variable.parameter")
        );
        assert_eq!(style_at("`hi "), style_for_capture("string"));
        assert_eq!(style_at("${who"), style_for_capture("punctuation.special"));
        assert_eq!(style_at("trim()"), style_for_capture("function.method"));
        assert_eq!(style_at("}\\n`"), style_for_capture("punctuation.special"));
        assert_eq!(style_at("\\n`"), style_for_capture("escape"));
        assert_eq!(style_at("/^abc"), style_for_capture("escape"));
        assert_eq!(style_at("this.flag"), style_for_capture("variable.builtin"));
        assert_eq!(style_at("void 0"), style_for_capture("keyword"));
        assert_eq!(
            style_at("undefined;"),
            style_for_capture("constant.builtin")
        );
        assert_eq!(style_at("satisfies Partial"), style_for_capture("keyword"));
        assert_eq!(style_at("super.run"), style_for_capture("variable.builtin"));
        assert_eq!(style_at("run(greet"), style_for_capture("function.method"));
        assert_eq!(style_at("greet(url)"), style_for_capture("function"));
        assert_eq!(style_at("as unknown"), style_for_capture("keyword"));
        assert_eq!(style_at("isString("), style_for_capture("function"));
        assert_eq!(style_at("is string"), style_for_capture("keyword"));

        tree.insert("// header\n", 0);
        hl.apply_edit(
            &tree,
            SyntaxEdit {
                start_byte: 0,
                old_end_byte: 0,
                new_end_byte: 10,
                start_position: Point::new(0, 0),
                old_end_position: Point::new(0, 0),
                new_end_position: Point::new(1, 0),
            },
        );
        let after = hl.prepare_window(&tree, 0..tree.len()).highlight(&tree);
        assert!(!Rc::ptr_eq(&first, &after));
        assert!(!hl.has_parse_error());

        // Also verify `.mts` and `.cts` paths construct a TypeScript highlighter.
        for path in ["mod.mts", "mod.cts"] {
            let mod_hl = SyntaxHighlighter::for_path(path, "export const n: number = 1;\n")
                .unwrap_or_else(|| panic!("expected highlighter for {path}"));
            assert!(!mod_hl.has_parse_error(), "{path} must parse cleanly");
        }
    }

    #[test]
    fn tsx_highlighter_styles_jsx_precedence_fragments_and_typescript() {
        use crate::theme::Theme;

        // Verify component capture (`constructor`) is visually distinct from intrinsic `tag`
        // in both built-in themes.
        for theme in [Theme::CatppuccinMocha, Theme::EverforestDark] {
            let palette = theme.palette();
            assert_ne!(
                palette.style_for_capture("constructor"),
                palette.style_for_capture("tag"),
                "{theme:?}: React components must be distinct from intrinsic HTML tags"
            );
        }

        let source = concat!(
            "// component file\n",
            "interface Props { label: string; active?: boolean }\n",
            "export function Card({ label, active = false }: Props) {\n",
            "  const onClick = (ev: MouseEvent) => ev.preventDefault();\n",
            "  return (\n",
            "    <>\n",
            "      <div className=\"card\" data-active={active}>\n",
            "        <Button disabled onClick={onClick}>{label.toUpperCase()}</Button>\n",
            "        <Icons.Check size={16} />\n",
            "        <List<Props> items={[]} />\n",
            "        <input type=\"text\" />\n",
            "      </div>\n",
            "    </>\n",
            "  );\n",
            "}\n",
        );
        let mut tree = PieceTree::new(source);
        let mut hl = SyntaxHighlighter::for_path("Card.tsx", source).unwrap();
        assert!(!hl.has_parse_error(), "TSX sample must parse cleanly");

        let first = hl.prepare_window(&tree, 0..source.len()).highlight(&tree);
        let second = hl.prepare_window(&tree, 0..source.len()).highlight(&tree);
        assert!(Rc::ptr_eq(&first, &second));

        let style_at = |needle: &str| {
            resolved_style_at(&first, source, needle)
                .unwrap_or_else(|| panic!("expected syntax style for TSX token {needle:?}"))
        };

        // TypeScript portions inside TSX
        assert_eq!(style_at("// component"), style_for_capture("comment"));
        assert_eq!(style_at("interface Props"), style_for_capture("keyword"));
        assert_eq!(style_at("Props {"), style_for_capture("type"));
        assert_eq!(style_at("string;"), style_for_capture("type.builtin"));
        assert_eq!(style_at("Card({"), style_for_capture("function"));
        assert_eq!(
            style_at("label, active"),
            style_for_capture("variable.parameter")
        );
        assert_eq!(
            style_at("active = false"),
            style_for_capture("variable.parameter")
        );
        assert_eq!(style_at("false }"), style_for_capture("constant.builtin"));
        assert_eq!(
            style_at("ev: MouseEvent"),
            style_for_capture("variable.parameter")
        );

        // Fragment delimiters `<>` and `</>`
        assert_eq!(style_at("<>\n"), style_for_capture("tag.delimiter"));
        assert_eq!(
            style_at(">\n      <div"),
            style_for_capture("tag.delimiter")
        );
        assert_eq!(style_at("</>\n"), style_for_capture("tag.delimiter"));

        // Intrinsic HTML tags, attributes, strings, and delimiters
        assert_eq!(
            style_at("<div className"),
            style_for_capture("tag.delimiter")
        );
        assert_eq!(style_at("div className"), style_for_capture("tag"));
        assert_eq!(style_at("className="), style_for_capture("tag.attribute"));
        assert_eq!(style_at("\"card\""), style_for_capture("string"));
        assert_eq!(style_at("data-active="), style_for_capture("tag.attribute"));
        assert_eq!(
            style_at("{active}"),
            style_for_capture("punctuation.special")
        );
        assert_eq!(style_at("}>\n"), style_for_capture("punctuation.special"));
        assert_eq!(style_at("input type"), style_for_capture("tag"));
        assert_eq!(style_at("\"text\""), style_for_capture("string"));
        assert_eq!(
            style_at("/>\n      </div>"),
            style_for_capture("tag.delimiter")
        );
        assert_eq!(style_at("</div>"), style_for_capture("tag.delimiter"));
        assert_eq!(style_at("div>\n    </>"), style_for_capture("tag"));

        // PascalCase React components and member-expression components
        assert_eq!(
            style_at("Button disabled"),
            style_for_capture("constructor")
        );
        assert_eq!(
            style_at("disabled onClick"),
            style_for_capture("tag.attribute")
        );
        assert_eq!(
            style_at("onClick={onClick}"),
            style_for_capture("tag.attribute")
        );
        assert_eq!(
            style_at("{label.toUpperCase()}"),
            style_for_capture("punctuation.special")
        );
        assert_eq!(
            style_at("toUpperCase()"),
            style_for_capture("function.method")
        );
        assert_eq!(style_at("Button>\n"), style_for_capture("constructor"));
        assert_eq!(style_at("Icons.Check"), style_for_capture("constructor"));
        assert_eq!(style_at("Check size"), style_for_capture("constructor"));
        assert_eq!(style_at("size={16}"), style_for_capture("tag.attribute"));
        assert_eq!(style_at("16}"), style_for_capture("number"));

        // Generic TSX component preserves type arguments while keeping component tag distinct
        assert_eq!(style_at("List<Props>"), style_for_capture("constructor"));
        assert_eq!(
            style_at("<Props>"),
            style_for_capture("punctuation.bracket")
        );
        assert_eq!(style_at("Props>"), style_for_capture("type"));

        tree.insert("// top\n", 0);
        hl.apply_edit(
            &tree,
            SyntaxEdit {
                start_byte: 0,
                old_end_byte: 0,
                new_end_byte: 7,
                start_position: Point::new(0, 0),
                old_end_position: Point::new(0, 0),
                new_end_position: Point::new(1, 0),
            },
        );
        let after = hl.prepare_window(&tree, 0..tree.len()).highlight(&tree);
        assert!(!Rc::ptr_eq(&first, &after));
        assert!(!hl.has_parse_error());
    }

    #[test]
    fn javascript_highlighter_styles_tokens_caches_and_invalidates_on_edit() {
        let source = concat!(
            "#!/usr/bin/env node\n",
            "// line comment\n",
            "/* block comment */\n",
            "import { format } from \"./fmt.js\";\n",
            "const MAX_RETRIES = 3;\n",
            "export class Client extends Base {\n",
            "  #secret = 0;\n",
            "  active = true;\n",
            "  empty = null;\n",
            "  send = async (url, { timeout = 500, ...opts }, ...extra) => {\n",
            "    const greet = who => `hi ${who.trim()}\\n`;\n",
            "    const pat = /^abc\\d+$/gi;\n",
            "    const check = this.active && void 0 === undefined;\n",
            "    const maybe = opts?.header ?? false;\n",
            "    return super.dispatch(new Request(url), greet(format(url)), pat, check, maybe, extra, MAX_RETRIES);\n",
            "  };\n",
            "  reset(count = 0) {\n",
            "    this.#secret = count;\n",
            "  }\n",
            "}\n",
            "function helper(first, [second, ...rest]) {\n",
            "  return first + second + rest.length;\n",
            "}\n",
        );
        let mut tree = PieceTree::new(source);
        let mut hl = SyntaxHighlighter::for_path("client.js", source).unwrap();
        assert!(!hl.has_parse_error(), "JS sample must parse cleanly");

        let first = hl.prepare_window(&tree, 0..source.len()).highlight(&tree);
        let second = hl.prepare_window(&tree, 0..source.len()).highlight(&tree);
        assert!(Rc::ptr_eq(&first, &second));

        let style_at = |needle: &str| {
            resolved_style_at(&first, source, needle)
                .unwrap_or_else(|| panic!("expected syntax style for JS token {needle:?}"))
        };

        assert_eq!(style_at("#!/usr/bin/env"), style_for_capture("comment"));
        assert_eq!(style_at("// line"), style_for_capture("comment"));
        assert_eq!(style_at("/* block"), style_for_capture("comment"));
        assert_eq!(style_at("import { format"), style_for_capture("keyword"));
        assert_eq!(style_at("from \"./fmt.js\""), style_for_capture("keyword"));
        assert_eq!(style_at("\"./fmt.js\""), style_for_capture("string"));
        assert_eq!(style_at("MAX_RETRIES = 3"), style_for_capture("constant"));
        assert_eq!(style_at("3;\n"), style_for_capture("number"));
        assert_eq!(style_at("export class"), style_for_capture("keyword"));
        assert_eq!(style_at("class Client"), style_for_capture("keyword"));
        assert_eq!(style_at("Client extends"), style_for_capture("type"));
        assert_eq!(style_at("extends Base"), style_for_capture("keyword"));
        assert_eq!(style_at("#secret = 0"), style_for_capture("property"));
        assert_eq!(style_at("active = true"), style_for_capture("property"));
        assert_eq!(style_at("true;"), style_for_capture("constant.builtin"));
        assert_eq!(style_at("null;"), style_for_capture("constant.builtin"));
        assert_eq!(
            style_at("send = async"),
            style_for_capture("function.method")
        );
        assert_eq!(style_at("async (url"), style_for_capture("keyword"));
        assert_eq!(style_at("url, {"), style_for_capture("variable.parameter"));
        assert_eq!(
            style_at("timeout = 500"),
            style_for_capture("variable.parameter")
        );
        assert_eq!(style_at("opts },"), style_for_capture("variable.parameter"));
        assert_eq!(
            style_at("extra) =>"),
            style_for_capture("variable.parameter")
        );
        assert_eq!(style_at("=> {\n"), style_for_capture("operator"));
        assert_eq!(style_at("greet = who"), style_for_capture("function"));
        assert_eq!(style_at("who =>"), style_for_capture("variable.parameter"));
        assert_eq!(style_at("`hi "), style_for_capture("string"));
        assert_eq!(style_at("${who"), style_for_capture("punctuation.special"));
        assert_eq!(style_at("trim()"), style_for_capture("function.method"));
        assert_eq!(style_at("}\\n`"), style_for_capture("punctuation.special"));
        assert_eq!(style_at("\\n`"), style_for_capture("escape"));
        assert_eq!(style_at("/^abc"), style_for_capture("escape"));
        assert_eq!(
            style_at("this.active"),
            style_for_capture("variable.builtin")
        );
        assert_eq!(style_at("void 0"), style_for_capture("keyword"));
        assert_eq!(
            style_at("undefined;"),
            style_for_capture("constant.builtin")
        );
        assert_eq!(style_at("?.header"), style_for_capture("operator"));
        assert_eq!(style_at("header ??"), style_for_capture("property"));
        assert_eq!(style_at("?? false"), style_for_capture("operator"));
        assert_eq!(style_at("false;"), style_for_capture("constant.builtin"));
        assert_eq!(
            style_at("super.dispatch"),
            style_for_capture("variable.builtin")
        );
        assert_eq!(
            style_at("dispatch(new"),
            style_for_capture("function.method")
        );
        assert_eq!(style_at("new Request"), style_for_capture("keyword"));
        assert_eq!(style_at("Request(url)"), style_for_capture("constructor"));
        assert_eq!(style_at("greet(format"), style_for_capture("function"));
        assert_eq!(style_at("format(url)"), style_for_capture("function"));
        assert_eq!(
            style_at("reset(count"),
            style_for_capture("function.method")
        );
        assert_eq!(
            style_at("count = 0"),
            style_for_capture("variable.parameter")
        );
        assert_eq!(style_at("helper(first"), style_for_capture("function"));
        assert_eq!(
            style_at("first, ["),
            style_for_capture("variable.parameter")
        );
        assert_eq!(
            style_at("second, ...rest"),
            style_for_capture("variable.parameter")
        );
        assert_eq!(style_at("rest])"), style_for_capture("variable.parameter"));
        assert_eq!(
            style_at("{ format }"),
            style_for_capture("punctuation.bracket")
        );
        assert_eq!(style_at(";"), style_for_capture("punctuation.delimiter"));

        tree.insert("// header\n", 0);
        hl.apply_edit(
            &tree,
            SyntaxEdit {
                start_byte: 0,
                old_end_byte: 0,
                new_end_byte: 10,
                start_position: Point::new(0, 0),
                old_end_position: Point::new(0, 0),
                new_end_position: Point::new(1, 0),
            },
        );
        let after = hl.prepare_window(&tree, 0..tree.len()).highlight(&tree);
        assert!(!Rc::ptr_eq(&first, &after));
        assert!(!hl.has_parse_error());

        // Also verify `.mjs` and `.cjs` paths construct a JavaScript highlighter.
        for path in ["mod.mjs", "mod.cjs"] {
            let mod_hl = SyntaxHighlighter::for_path(path, "export const n = 1;\n")
                .unwrap_or_else(|| panic!("expected highlighter for {path}"));
            assert!(!mod_hl.has_parse_error(), "{path} must parse cleanly");
        }
    }

    #[test]
    fn jsx_highlighter_styles_markup_components_fragments_and_expressions() {
        use crate::theme::Theme;

        for theme in [Theme::CatppuccinMocha, Theme::EverforestDark] {
            let palette = theme.palette();
            assert_ne!(
                palette.style_for_capture("constructor"),
                palette.style_for_capture("tag"),
                "{theme:?}: React components must be distinct from intrinsic HTML tags"
            );
        }

        let source = concat!(
            "// jsx component\n",
            "export function Card({ label, active = false }) {\n",
            "  const onClick = ev => ev.preventDefault();\n",
            "  return (\n",
            "    <>\n",
            "      <div className=\"card\" data-active={active}>\n",
            "        <Button disabled onClick={onClick}>{label.toUpperCase()} &amp;</Button>\n",
            "        <Icons.Check size={16} />\n",
            "        <input type=\"text\" />\n",
            "      </div>\n",
            "    </>\n",
            "  );\n",
            "}\n",
        );
        let mut tree = PieceTree::new(source);
        let mut hl = SyntaxHighlighter::for_path("Card.jsx", source).unwrap();
        assert!(!hl.has_parse_error(), "JSX sample must parse cleanly");

        let first = hl.prepare_window(&tree, 0..source.len()).highlight(&tree);
        let second = hl.prepare_window(&tree, 0..source.len()).highlight(&tree);
        assert!(Rc::ptr_eq(&first, &second));

        let style_at = |needle: &str| {
            resolved_style_at(&first, source, needle)
                .unwrap_or_else(|| panic!("expected syntax style for JSX token {needle:?}"))
        };

        // JavaScript portions inside JSX
        assert_eq!(style_at("// jsx"), style_for_capture("comment"));
        assert_eq!(style_at("export function"), style_for_capture("keyword"));
        assert_eq!(style_at("Card({"), style_for_capture("function"));
        assert_eq!(
            style_at("label, active"),
            style_for_capture("variable.parameter")
        );
        assert_eq!(
            style_at("active = false"),
            style_for_capture("variable.parameter")
        );
        assert_eq!(style_at("false }"), style_for_capture("constant.builtin"));
        assert_eq!(style_at("ev =>"), style_for_capture("variable.parameter"));

        // Fragment delimiters `<>` and `</>`
        assert_eq!(style_at("<>\n"), style_for_capture("tag.delimiter"));
        assert_eq!(
            style_at(">\n      <div"),
            style_for_capture("tag.delimiter")
        );
        assert_eq!(style_at("</>\n"), style_for_capture("tag.delimiter"));

        // Intrinsic HTML tags, attributes, strings, entities, and delimiters
        assert_eq!(
            style_at("<div className"),
            style_for_capture("tag.delimiter")
        );
        assert_eq!(style_at("div className"), style_for_capture("tag"));
        assert_eq!(style_at("className="), style_for_capture("tag.attribute"));
        assert_eq!(style_at("\"card\""), style_for_capture("string"));
        assert_eq!(style_at("data-active="), style_for_capture("tag.attribute"));
        assert_eq!(
            style_at("{active}"),
            style_for_capture("punctuation.special")
        );
        assert_eq!(style_at("}>\n"), style_for_capture("punctuation.special"));
        assert_eq!(style_at("&amp;"), style_for_capture("escape"));
        assert_eq!(style_at("input type"), style_for_capture("tag"));
        assert_eq!(style_at("\"text\""), style_for_capture("string"));
        assert_eq!(
            style_at("/>\n      </div>"),
            style_for_capture("tag.delimiter")
        );
        assert_eq!(style_at("</div>"), style_for_capture("tag.delimiter"));
        assert_eq!(style_at("div>\n    </>"), style_for_capture("tag"));

        // PascalCase React components and member-expression components
        assert_eq!(
            style_at("Button disabled"),
            style_for_capture("constructor")
        );
        assert_eq!(
            style_at("disabled onClick"),
            style_for_capture("tag.attribute")
        );
        assert_eq!(
            style_at("onClick={onClick}"),
            style_for_capture("tag.attribute")
        );
        assert_eq!(
            style_at("{label.toUpperCase()}"),
            style_for_capture("punctuation.special")
        );
        assert_eq!(
            style_at("toUpperCase()"),
            style_for_capture("function.method")
        );
        assert_eq!(style_at("Button>\n"), style_for_capture("constructor"));
        assert_eq!(style_at("Icons.Check"), style_for_capture("constructor"));
        assert_eq!(style_at("Check size"), style_for_capture("constructor"));
        assert_eq!(style_at("size={16}"), style_for_capture("tag.attribute"));
        assert_eq!(style_at("16}"), style_for_capture("number"));

        tree.insert("// top\n", 0);
        hl.apply_edit(
            &tree,
            SyntaxEdit {
                start_byte: 0,
                old_end_byte: 0,
                new_end_byte: 7,
                start_position: Point::new(0, 0),
                old_end_position: Point::new(0, 0),
                new_end_position: Point::new(1, 0),
            },
        );
        let after = hl.prepare_window(&tree, 0..tree.len()).highlight(&tree);
        assert!(!Rc::ptr_eq(&first, &after));
        assert!(!hl.has_parse_error());
    }

    #[test]
    fn js_ts_family_detects_comments_strings_templates_and_regexes() {
        let code_source = concat!(
            "// line comment\n",
            "/* block comment */\n",
            "const a = \"double\";\n",
            "const b = 'single';\n",
            "const c = `template`;\n",
            "const d = /pattern/g;\n",
            "const code = 123;\n",
        );
        let markup_source = concat!(
            "// jsx comment\n",
            "/* jsx block */\n",
            "const a = \"double\";\n",
            "const b = 'single';\n",
            "const c = `template`;\n",
            "const d = /pattern/g;\n",
            "const view = <div className=\"box\">{a}</div>;\n",
        );

        for (path, source, code_needle) in [
            ("demo.ts", code_source, "code = 123"),
            ("Demo.tsx", markup_source, "div className"),
            ("demo.js", code_source, "code = 123"),
            ("Demo.jsx", markup_source, "div className"),
        ] {
            let text = ReadOnlyText::new(source);
            let mut hl = SyntaxHighlighter::for_path(path, source).unwrap();
            let probe_inside = |needle: &str| source.find(needle).unwrap() + 2;

            assert!(
                hl.is_in_comment_or_string(&text, probe_inside("// ")),
                "{path}: line comment"
            );
            assert!(
                hl.is_in_comment_or_string(&text, probe_inside("/* ")),
                "{path}: block comment"
            );
            assert!(
                hl.is_in_comment_or_string(&text, probe_inside("\"double\"")),
                "{path}: double string"
            );
            assert!(
                hl.is_in_comment_or_string(&text, probe_inside("'single'")),
                "{path}: single string"
            );
            assert!(
                hl.is_in_comment_or_string(&text, probe_inside("`template`")),
                "{path}: template string"
            );
            assert!(
                hl.is_in_comment_or_string(&text, probe_inside("/pattern/g")),
                "{path}: regex literal"
            );
            assert!(
                !hl.is_in_comment_or_string(&text, probe_inside(code_needle)),
                "{path}: normal code must return false"
            );
        }
    }

    #[test]
    fn js_ts_family_escapes_template_string_inside_interpolations() {
        let source = concat!(
            "const a = `hello world`;\n",
            "const b = `hi ${user.name}`;\n",
            "const c = `nested ${\"inner\"} and ${/* note */ value}`;\n",
        );

        for path in ["demo.ts", "Demo.tsx", "demo.js", "Demo.jsx"] {
            let text = ReadOnlyText::new(source);
            let mut hl = SyntaxHighlighter::for_path(path, source).unwrap();
            assert!(!hl.has_parse_error(), "{path}: sample must parse cleanly");

            let probe_inside = |needle: &str| source.find(needle).unwrap() + 2;

            assert!(
                hl.is_in_comment_or_string(&text, probe_inside("hello world")),
                "{path}: template literal prose must return true"
            );
            assert!(
                !hl.is_in_comment_or_string(&text, probe_inside("user.name")),
                "{path}: code inside ${{...}} interpolation must return false"
            );
            assert!(
                !hl.is_in_comment_or_string(&text, probe_inside("value}`")),
                "{path}: identifier after nested comment in ${{...}} must return false"
            );
            assert!(
                hl.is_in_comment_or_string(&text, probe_inside("\"inner\"")),
                "{path}: string nested inside ${{...}} must return true"
            );
            assert!(
                hl.is_in_comment_or_string(&text, probe_inside("/* note */")),
                "{path}: comment nested inside ${{...}} must return true"
            );
        }
    }

    #[test]
    fn syntax_edit_inverted_swaps_endpoints_and_round_trips() {
        let insert = SyntaxEdit {
            start_byte: 4,
            old_end_byte: 4,
            new_end_byte: 10,
            start_position: Point::new(1, 2),
            old_end_position: Point::new(1, 2),
            new_end_position: Point::new(1, 8),
        };
        let insert_inv = insert.inverted();
        assert_eq!(
            insert_inv,
            SyntaxEdit {
                start_byte: 4,
                old_end_byte: 10,
                new_end_byte: 4,
                start_position: Point::new(1, 2),
                old_end_position: Point::new(1, 8),
                new_end_position: Point::new(1, 2),
            }
        );
        assert_eq!(insert_inv.inverted(), insert);

        let delete = SyntaxEdit {
            start_byte: 12,
            old_end_byte: 25,
            new_end_byte: 12,
            start_position: Point::new(2, 0),
            old_end_position: Point::new(3, 5),
            new_end_position: Point::new(2, 0),
        };
        let delete_inv = delete.inverted();
        assert_eq!(
            delete_inv,
            SyntaxEdit {
                start_byte: 12,
                old_end_byte: 12,
                new_end_byte: 25,
                start_position: Point::new(2, 0),
                old_end_position: Point::new(2, 0),
                new_end_position: Point::new(3, 5),
            }
        );
        assert_eq!(delete_inv.inverted(), delete);

        let multiline_replace = SyntaxEdit {
            start_byte: 7,
            old_end_byte: 30,
            new_end_byte: 52,
            start_position: Point::new(1, 3),
            old_end_position: Point::new(3, 1),
            new_end_position: Point::new(5, 9),
        };
        let replace_inv = multiline_replace.inverted();
        assert_eq!(
            replace_inv,
            SyntaxEdit {
                start_byte: 7,
                old_end_byte: 52,
                new_end_byte: 30,
                start_position: Point::new(1, 3),
                old_end_position: Point::new(5, 9),
                new_end_position: Point::new(3, 1),
            }
        );
        assert_eq!(replace_inv.inverted(), multiline_replace);
    }
}
