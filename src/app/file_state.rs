use super::*;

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
    pub(super) file_path: String,
    pub(super) document_uri: Option<Uri>,
    pub(super) document_version: i32,
    pub(super) document_opened: bool,
    pub(super) completion: CompletionSession,
    pub(super) code_actions: CodeActionMenu,
    pub(super) formatting_pending_version: Option<i32>,
    pub(super) lsp_status_message: Option<(String, MessageType)>,
    pub(super) diagnostics: DiagnosticsStore,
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
            file_path,
            document_uri,
            document_version: 0,
            document_opened: false,
            completion: CompletionSession::new(),
            code_actions: CodeActionMenu::new(),
            formatting_pending_version: None,
            lsp_status_message: None,
            diagnostics: DiagnosticsStore::new(),
        }
    }
}
