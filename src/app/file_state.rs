use super::*;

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
    pub(super) highlights_query: Option<Query>,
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
        let syntax_tree = parser.as_mut().and_then(|p| p.parse(initial_content, None));
        let document_uri = file_path_to_uri(&file_path);
        Self {
            undo_states: VecDeque::with_capacity(100),
            redo_states: VecDeque::with_capacity(100),
            parser,
            syntax_tree,
            highlights_query,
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
            completion_resolve_started_at: None,
            completion_popup_inner_width: None,
        }
    }
}
