//! Self-contained tree-sitter syntax highlighting over any [`TextSource`].
//!
//! [`SyntaxHighlighter`] owns the parser, syntax tree, windowed-parse state,
//! capture styles, query cursor, and highlight cache so callers cannot query a
//! stale windowed tree on large files.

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

/// Byte coverage of the current tree-sitter syntax tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyntaxWindow {
    /// The syntax tree covers the entire document.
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

/// Proof token guaranteeing the syntax tree cleanly covers `range`.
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
    static HTML: OnceLock<Option<CompiledHighlights>> = OnceLock::new();
    static CSS: OnceLock<Option<CompiledHighlights>> = OnceLock::new();

    let cell = match language {
        Language::Rust => &RUST,
        Language::C => &C,
        Language::Go => &GO,
        Language::Html => &HTML,
        Language::Css => &CSS,
        Language::Cpp => return None,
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

/// Incremental, windowed syntax highlighter owning its parser, tree, and cache.
pub struct SyntaxHighlighter {
    language: Language,
    parser: Parser,
    tree: Tree,
    window: SyntaxWindow,
    highlights: &'static CompiledHighlights,
    query_cursor: RefCell<QueryCursor>,
    generation: u64,
    cache: RefCell<HighlightCache>,
}

impl std::fmt::Debug for SyntaxHighlighter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyntaxHighlighter")
            .field("language", &self.language)
            .field("window", &self.window)
            .field("generation", &self.generation)
            .field("styles_len", &self.highlights.styles.len())
            .finish_non_exhaustive()
    }
}

impl SyntaxHighlighter {
    /// Creates a highlighter for `language` and parses `initial_content`.
    ///
    /// Returns `None` if `language` has no bundled tree-sitter grammar or parsing fails.
    #[must_use]
    pub fn new(language: Language, initial_content: &str) -> Option<Self> {
        let highlights = compiled_highlights(language)?;
        let mut parser = Parser::new();
        parser.set_language(&highlights.ts_lang).ok()?;
        let (tree, window) = parse_initial(&mut parser, initial_content)?;
        Some(Self {
            language,
            parser,
            tree,
            window,
            highlights,
            query_cursor: RefCell::new(QueryCursor::new()),
            generation: 1,
            cache: RefCell::new(HighlightCache::default()),
        })
    }

    /// Creates a highlighter inferred from `path`'s extension, if supported.
    #[must_use]
    pub fn for_path(path: impl AsRef<Path>, initial_content: &str) -> Option<Self> {
        Self::new(Language::from_path(path)?, initial_content)
    }

    /// Current byte coverage of the underlying syntax tree.
    #[must_use]
    pub fn window(&self) -> SyntaxWindow {
        self.window
    }

    /// Returns true when edits have deferred a windowed reparse or invalidated the tree.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        matches!(
            self.window,
            SyntaxWindow::Window { dirty: true, .. } | SyntaxWindow::Invalidated
        )
    }

    /// Returns true if the syntax tree currently reports any parse errors.
    #[must_use]
    pub fn has_parse_error(&self) -> bool {
        self.tree.root_node().has_error()
    }

    /// Ensures the syntax tree cleanly covers `range` and returns a token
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
        let covering_window = match self.window {
            SyntaxWindow::Window { start, end, dirty }
                if range.start >= start && range.end <= end =>
            {
                Some((start, end, dirty))
            }
            SyntaxWindow::Window { .. } | SyntaxWindow::Invalidated => None,
            SyntaxWindow::FullDocument => return,
        };
        if matches!(covering_window, Some((_, _, false))) {
            return;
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
                self.generation = self.generation.wrapping_add(1);
                return;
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
            self.generation = self.generation.wrapping_add(1);
        } else {
            self.window = SyntaxWindow::Invalidated;
        }
    }

    /// Applies an edit to the tree, reparsing small files immediately and deferring large windows.
    pub fn apply_edit(&mut self, text: &dyn TextSource, edit: SyntaxEdit) {
        self.generation = self.generation.wrapping_add(1);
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
        let probe = byte_offset.saturating_sub(1);
        let ensure_end = byte_offset.max(probe.saturating_add(1)).min(text.len());
        self.ensure_window_for_range(text, probe..ensure_end);
        let Some(mut node) = self
            .tree
            .root_node()
            .descendant_for_byte_range(probe, probe)
        else {
            return false;
        };
        let kinds = self.language.comment_and_string_node_kinds();
        loop {
            if kinds.contains(&node.kind()) {
                return true;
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
        spans.sort_by(|a, b| {
            a.range
                .start
                .cmp(&b.range.start)
                .then_with(|| b.range.end.cmp(&a.range.end))
        });
        Rc::new(IndexedStyleLayer::from_spans(spans))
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

        let resolved_style_at = |needle: &str| {
            let start = source.find(needle).expect("needle present in Go source");
            let mut resolved: Option<Style> = None;
            layer.for_each_overlapping(start..start + 1, |span| {
                resolved = Some(match resolved {
                    Some(existing) => existing.patch(span.style),
                    None => span.style,
                });
            });
            resolved.expect("expected syntax style for token")
        };

        assert_eq!(resolved_style_at("// line"), style_for_capture("comment"));
        assert_eq!(resolved_style_at("package"), style_for_capture("keyword"));
        assert_eq!(resolved_style_at("func"), style_for_capture("keyword"));
        assert_eq!(resolved_style_at("greet"), style_for_capture("function"));
        assert_eq!(
            resolved_style_at("name string"),
            style_for_capture("variable.parameter")
        );
        assert_eq!(resolved_style_at("string"), style_for_capture("type"));
        assert_eq!(
            resolved_style_at("Println"),
            style_for_capture("function.method")
        );
        assert_eq!(resolved_style_at("\"hi"), style_for_capture("string"));
        assert_eq!(resolved_style_at("\\n"), style_for_capture("escape"));
        assert_eq!(resolved_style_at("`raw`"), style_for_capture("string"));
        assert_eq!(resolved_style_at("'a'"), style_for_capture("string"));
        assert_eq!(
            resolved_style_at("len("),
            style_for_capture("function.builtin")
        );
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

        let resolved_style_at = |needle: &str| {
            let start = source.find(needle).expect("needle present in HTML source");
            let mut resolved: Option<Style> = None;
            first.for_each_overlapping(start..start + 1, |span| {
                resolved = Some(match resolved {
                    Some(existing) => existing.patch(span.style),
                    None => span.style,
                });
            });
            resolved.expect("expected syntax style for HTML token")
        };

        assert_eq!(resolved_style_at("<!DOCTYPE"), style_for_capture("keyword"));
        assert_eq!(resolved_style_at("DOCTYPE"), style_for_capture("keyword"));
        assert_eq!(
            resolved_style_at("<!-- header"),
            style_for_capture("comment")
        );
        assert_eq!(
            resolved_style_at("<div"),
            style_for_capture("tag.delimiter")
        );
        assert_eq!(resolved_style_at("div id"), style_for_capture("tag"));
        assert_eq!(resolved_style_at("id="), style_for_capture("tag.attribute"));
        assert_eq!(resolved_style_at("=\"app\""), style_for_capture("operator"));
        assert_eq!(resolved_style_at("\"app\""), style_for_capture("string"));
        assert_eq!(resolved_style_at("app\""), style_for_capture("string"));
        assert_eq!(
            resolved_style_at("class="),
            style_for_capture("tag.attribute")
        );
        assert_eq!(resolved_style_at("'main'"), style_for_capture("string"));
        assert_eq!(
            resolved_style_at("data-flag"),
            style_for_capture("tag.attribute")
        );
        assert_eq!(
            resolved_style_at(">\n  <p>"),
            style_for_capture("tag.delimiter")
        );
        assert_eq!(resolved_style_at("&amp;"), style_for_capture("escape"));
        assert_eq!(resolved_style_at("&#169;"), style_for_capture("escape"));
        assert_eq!(resolved_style_at("br />"), style_for_capture("tag"));
        assert_eq!(resolved_style_at("/>"), style_for_capture("tag.delimiter"));
        assert_eq!(
            resolved_style_at("</div>"),
            style_for_capture("tag.delimiter")
        );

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

        let resolved_style_at = |needle: &str| {
            let start = source.find(needle).expect("needle present in CSS source");
            let mut resolved: Option<Style> = None;
            first.for_each_overlapping(start..start + 1, |span| {
                resolved = Some(match resolved {
                    Some(existing) => existing.patch(span.style),
                    None => span.style,
                });
            });
            resolved.expect("expected syntax style for CSS token")
        };

        assert_eq!(resolved_style_at("/* theme"), style_for_capture("comment"));
        assert_eq!(resolved_style_at("@media"), style_for_capture("keyword"));
        assert_eq!(resolved_style_at("and ("), style_for_capture("operator"));
        assert_eq!(
            resolved_style_at("min-width"),
            style_for_capture("property")
        );
        assert_eq!(resolved_style_at("768px"), style_for_capture("number"));
        assert_eq!(resolved_style_at("px)"), style_for_capture("type"));
        assert_eq!(resolved_style_at("* {"), style_for_capture("tag"));
        assert_eq!(resolved_style_at("div.card"), style_for_capture("tag"));
        assert_eq!(resolved_style_at("card#hero"), style_for_capture("type"));
        assert_eq!(
            resolved_style_at("#hero >"),
            style_for_capture("punctuation.delimiter")
        );
        assert_eq!(resolved_style_at("hero >"), style_for_capture("label"));
        assert_eq!(
            resolved_style_at("> a:hover"),
            style_for_capture("operator")
        );
        assert_eq!(resolved_style_at("a:hover"), style_for_capture("tag"));
        assert_eq!(resolved_style_at("hover,"), style_for_capture("attribute"));
        assert_eq!(resolved_style_at("p::before"), style_for_capture("tag"));
        assert_eq!(
            resolved_style_at("before {"),
            style_for_capture("attribute")
        );
        assert_eq!(
            resolved_style_at("--accent:"),
            style_for_capture("variable")
        );
        assert_eq!(resolved_style_at("#cba6f7"), style_for_capture("constant"));
        assert_eq!(resolved_style_at("color:"), style_for_capture("property"));
        assert_eq!(resolved_style_at("var("), style_for_capture("function"));
        assert_eq!(
            resolved_style_at("--accent)"),
            style_for_capture("variable")
        );
        assert_eq!(resolved_style_at("display:"), style_for_capture("property"));
        assert_eq!(resolved_style_at("flex;"), style_for_capture("constant"));
        assert_eq!(resolved_style_at("16px"), style_for_capture("number"));
        assert_eq!(resolved_style_at("1.5rem"), style_for_capture("number"));
        assert_eq!(resolved_style_at("rem "), style_for_capture("type"));
        assert_eq!(
            resolved_style_at("!important"),
            style_for_capture("keyword")
        );
        assert_eq!(resolved_style_at("calc("), style_for_capture("function"));
        assert_eq!(resolved_style_at("% -"), style_for_capture("type"));
        assert_eq!(resolved_style_at("* 8px"), style_for_capture("operator"));
        assert_eq!(resolved_style_at("\"hi\\n\""), style_for_capture("string"));
        assert_eq!(resolved_style_at("\\n\""), style_for_capture("escape"));
        assert_eq!(
            resolved_style_at("data-kind"),
            style_for_capture("attribute")
        );
        assert_eq!(
            resolved_style_at("{ box-sizing"),
            style_for_capture("punctuation.bracket")
        );
        assert_eq!(
            resolved_style_at("[data-kind"),
            style_for_capture("punctuation.bracket")
        );
        assert_eq!(
            resolved_style_at("::before"),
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
    fn highlighters_for_same_language_reuse_compiled_query() {
        let first = SyntaxHighlighter::new(Language::Rust, "fn a() {}\n").unwrap();
        let second = SyntaxHighlighter::new(Language::Rust, "fn b() {}\n").unwrap();
        assert!(std::ptr::eq(first.highlights, second.highlights));
        let go_first = SyntaxHighlighter::new(Language::Go, "package a\n").unwrap();
        let go_second = SyntaxHighlighter::new(Language::Go, "package b\n").unwrap();
        assert!(std::ptr::eq(go_first.highlights, go_second.highlights));
        let html_first = SyntaxHighlighter::new(Language::Html, "<div>a</div>\n").unwrap();
        let html_second = SyntaxHighlighter::new(Language::Html, "<p>b</p>\n").unwrap();
        assert!(std::ptr::eq(html_first.highlights, html_second.highlights));
        let css_first = SyntaxHighlighter::new(Language::Css, "a { color: red; }\n").unwrap();
        let css_second = SyntaxHighlighter::new(Language::Css, "p { margin: 0; }\n").unwrap();
        assert!(std::ptr::eq(css_first.highlights, css_second.highlights));
        assert!(SyntaxHighlighter::new(Language::Cpp, "int main() {}\n").is_none());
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
