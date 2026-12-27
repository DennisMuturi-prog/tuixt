use super::*;

pub(super) struct CompletionDocCacheKey {
    pub(super) badge: &'static str,
    pub(super) badge_color: Color,
    pub(super) label: String,
    pub(super) detail: Option<String>,
    pub(super) doc: Option<(String, crate::render::DocFormat)>,
    pub(super) show_loading: bool,
    pub(super) inner_width: usize,
}

pub(super) struct CompletionDocCacheEntry {
    pub(super) key: CompletionDocCacheKey,
    pub(super) text: Rc<crate::text::ReadOnlyText>,
    pub(super) generation: u64,
}

/// Per-file language-server, syntax and undo state.
///
/// Text lives in `Buffer` and cursor/viewport state lives in `BufferView` +
/// `Viewport`; this struct holds everything specific to editing a file rather
/// than displaying text.
pub(super) struct FileState {
    pub(super) undo_states: VecDeque<UndoRedoState>,
    pub(super) redo_states: VecDeque<UndoRedoState>,
    pub(super) syntax: Option<crate::syntax::SyntaxHighlighter>,
    pub(super) doc_lines_cache: Option<DocLinesCache>,
    pub(super) completion_doc_cache: Option<CompletionDocCacheEntry>,
    pub(super) next_completion_doc_gen: u64,
    pub(super) file_path: String,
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
    pub(super) fn new(initial_content: &str, file_path: String) -> Self {
        let syntax = crate::syntax::SyntaxHighlighter::for_path(&file_path, initial_content);
        let document_uri = file_path_to_uri(&file_path);
        Self {
            undo_states: VecDeque::with_capacity(100),
            redo_states: VecDeque::with_capacity(100),
            syntax,
            doc_lines_cache: None,
            completion_doc_cache: None,
            next_completion_doc_gen: 1,
            file_path,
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
