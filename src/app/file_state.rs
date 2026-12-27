use super::*;

pub(super) const FULL_SYNTAX_PARSE_LIMIT: usize = 48 * 1024;
pub(super) const SYNTAX_WINDOW_BACK: usize = 1536;
pub(super) const SYNTAX_WINDOW_AHEAD: usize = 3072;
pub(super) const SYNTAX_WINDOW_MAX: usize = 16 * 1024;

/// Per-file language-server, syntax and undo state.
///
/// Text lives in `Buffer` and cursor/viewport state lives in `BufferView` +
/// `Viewport`; this struct holds everything specific to editing a file rather
/// than displaying text.
pub(super) struct FileState {
    pub(super) undo_states: VecDeque<UndoRedoState>,
    pub(super) redo_states: VecDeque<UndoRedoState>,
    pub(super) parser: Option<Parser>,
    pub(super) syntax_tree: Option<Tree>,
    /// When `Some((start, end))`, `syntax_tree` covers only the included byte
    /// window `start..end` (used for large files to keep edits and startup O(1)).
    pub(super) syntax_window: Option<(usize, usize)>,
    /// True when incremental edits have been applied to `syntax_tree` via
    /// `Tree::edit` and a windowed reparse is pending before the next draw.
    pub(super) syntax_dirty: bool,
    pub(super) highlights_query: Option<Query>,
    pub(super) query_cursor: RefCell<tree_sitter::QueryCursor>,
    pub(super) highlight_generation: u64,
    pub(super) highlight_cache: RefCell<HighlightCache>,
    pub(super) doc_lines_cache: RefCell<Option<DocLinesCache>>,
    pub(super) file_path: String,
    pub(super) highlight_styles: Option<Vec<Style>>,
    pub(super) document_uri: Option<Uri>,
    pub(super) document_version: i32,
    pub(super) document_opened: bool,
    pub(super) completion: CompletionUiState,
    pub(super) code_actions: CodeActionUiState,
    pub(super) formatting_pending_version: Option<i32>,
    pub(super) lsp_status_message: Option<(String, MessageType)>,
    pub(super) diagnostics: Vec<Diagnostic>,
    pub(super) diagnostic_prefix_max_end: Vec<u32>,
    pub(super) diagnostic_error_count: usize,
    pub(super) diagnostic_warning_count: usize,
    pub(super) completion_resolve_started_at: Option<Instant>,
    pub(super) completion_popup_inner_width: Option<usize>,
}

impl FileState {
    pub(super) fn new(
        initial_content: &str,
        mut parser: Option<Parser>,
        file_path: String,
        highlights_query: Option<Query>,
        highlight_styles: Option<Vec<Style>>,
    ) -> Self {
        let (syntax_tree, syntax_window) = if let Some(p) = parser.as_mut() {
            if initial_content.len() <= FULL_SYNTAX_PARSE_LIMIT {
                let _ = p.set_included_ranges(&[]);
                (p.parse(initial_content, None), None)
            } else {
                let raw_end = (SYNTAX_WINDOW_AHEAD + SYNTAX_WINDOW_BACK).min(initial_content.len());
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
                if p.set_included_ranges(&[ts_range]).is_ok() {
                    (p.parse(initial_content, None), Some((0, win_end)))
                } else {
                    let _ = p.set_included_ranges(&[]);
                    (p.parse(initial_content, None), None)
                }
            }
        } else {
            (None, None)
        };
        let document_uri = file_path_to_uri(&file_path);
        Self {
            undo_states: VecDeque::with_capacity(100),
            redo_states: VecDeque::with_capacity(100),
            parser,
            syntax_tree,
            syntax_window,
            syntax_dirty: false,
            highlights_query,
            query_cursor: RefCell::new(tree_sitter::QueryCursor::new()),
            highlight_generation: 1,
            highlight_cache: RefCell::new(HighlightCache::default()),
            doc_lines_cache: RefCell::new(None),
            file_path,
            highlight_styles,
            document_uri,
            document_version: 0,
            document_opened: false,
            completion: CompletionUiState::Closed,
            code_actions: CodeActionUiState::Closed,
            formatting_pending_version: None,
            lsp_status_message: None,
            diagnostics: Vec::new(),
            diagnostic_prefix_max_end: Vec::new(),
            diagnostic_error_count: 0,
            diagnostic_warning_count: 0,
            completion_resolve_started_at: None,
            completion_popup_inner_width: None,
        }
    }
}
