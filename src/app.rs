use std::{
    borrow::Cow,
    cell::RefCell,
    cmp::{max, min},
    collections::{HashMap, HashSet, VecDeque},
    error::Error,
    fmt, io,
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::mpsc::{Receiver, RecvTimeoutError, Sender},
    time::{Duration, Instant},
};

use crossterm::{
    event::KeyEvent,
    execute,
    terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate},
};
use gen_lsp_types::{
    CodeAction, CodeActionContext, CodeActionKind, CodeActionParams, CodeActionResponse,
    CodeActionTriggerKind, Command, CompletionItem, CompletionItemKind, CompletionItemTag,
    CompletionItemTextEdit, CompletionTriggerKind, Contents, DefinitionParams, DefinitionProvider,
    Diagnostic, DiagnosticSeverity, DidChangeTextDocumentParams, DidCloseTextDocumentParams,
    DidOpenTextDocumentParams, DidSaveTextDocumentParams, DocumentChange, DocumentFormattingParams,
    Documentation, Edit, ExecuteCommandParams, Hover, HoverParams, HoverProvider, Location,
    MarkupContent, MarkupKind, MessageActionItem, MessageType, PartialResultParams,
    Position as LspPosition, ProgressToken, Range as LspRange, ServerCapabilities, ServerInfo,
    TextDocumentContentChangeEvent, TextDocumentContentChangePartial,
    TextDocumentContentChangeWholeDocument, TextDocumentIdentifier, TextDocumentItem,
    TextDocumentPositionParams, TextDocumentSync, TextDocumentSyncKind, TextEdit, Uri,
    VersionedTextDocumentIdentifier, WorkDoneProgressParams, WorkspaceEdit,
};
use lsp_server::{RequestId, Response};
use ratatui::{
    DefaultTerminal,
    crossterm::event::{self, KeyCode, KeyModifiers},
    style::{Color, Modifier, Style},
};
use tree_sitter::{InputEdit, Node as TSNode, Parser, Point, Query, StreamingIterator, Tree};
use unicode_segmentation::UnicodeSegmentation;
use unicode_truncate::UnicodeTruncateStr;
use url::Url;

use file_state::FileState;
use lsp_client::{CursorPlacement, DiagnosticDirection};
use tabs::OpenMode;
use ui::DocLoadingState;

use crate::{
    buffer::{BufferId, BufferStore},
    lsp_feat::{LspRequestKind, ToLspMessage},
    piece_tree::PieceTree,
    rust_ide_features_setup::path_to_uri,
    surface::{FloatingPane, PaneKeyOutcome},
    theme,
    view::{
        BufferView, HardLineInfo, LineType, Motion, NormalAction, NormalKeyParser, SearchInput,
        SearchInputOutcome, TopVisibleLine, Viewport,
    },
};

/// Minimum terminal width and height required to render the editor UI.
pub const MIN_TERMINAL_SIZE: u16 = 11;
/// Terminal rows (and default initial columns) reserved for editor chrome.
pub const EDITOR_CHROME_ROWS: u16 = 5;

fn spaces(count: usize) -> Cow<'static, str> {
    const BLANK: &str = "                                                                ";
    if count <= BLANK.len() {
        Cow::Borrowed(&BLANK[..count])
    } else {
        Cow::Owned(" ".repeat(count))
    }
}

struct Document {
    mode: Mode,
    view: BufferView,
    viewport: Viewport,
    buffer_id: BufferId,
    file: FileState,
    yank_buffer: String,
    yank_is_linewise: bool,
    pending_operator: Option<PendingOperator>,
    hover_popup: Option<FloatingPane>,
    help_popup: Option<FloatingPane>,
    keymap: NormalKeyParser,
    search_query: Option<String>,
    search_direction_forward: bool,
    search_input: Option<SearchInput>,
}

type LspStarter = Box<dyn FnMut(&str, &str, u64) -> crate::rust_ide_features_setup::LspHandle>;

struct ActiveLspSession {
    id: u64,
    command: &'static str,
    handle: crate::rust_ide_features_setup::LspHandle,
}

pub struct App {
    exit: bool,
    terminal_width: u16,
    terminal_height: u16,
    screen: Screen,
    documents: Vec<Document>,
    active_document: usize,
    buffers: BufferStore,
    ui_event_rx: Receiver<UIEvent>,
    to_lsp_tx: Option<Sender<ToLspMessage>>,
    server_capabilities: Option<ServerCapabilities>,
    server_info: Option<ServerInfo>,
    server_logs: VecDeque<ServerLog>,
    lsp_progress: Vec<LspProgressItem>,
    next_lsp_request_token: u64,
    pending_lsp_requests: HashMap<LspRequestKind, u64>,
    show_message_request: Option<ShowMessageRequestState>,
    lsp_starter: Option<LspStarter>,
    next_lsp_session_id: u64,
    lsp_session: Option<ActiveLspSession>,
    stopping_lsp_threads: Vec<std::thread::JoinHandle<()>>,
    explorer: FileExplorer,
    init_screen: InitScreenState,
    close_tab_confirm: bool,
}

impl fmt::Debug for App {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("App")
            .field("exit", &self.exit)
            .field(
                "terminal_size",
                &(self.terminal_width, self.terminal_height),
            )
            .field("screen", &self.screen)
            .field("documents", &self.documents.len())
            .field("active_document", &self.active_document)
            .field("buffers", &self.buffers.len())
            .field("has_lsp_session", &self.lsp_session.is_some())
            .field("pending_lsp_requests", &self.pending_lsp_requests.len())
            .field("explorer_open", &self.explorer.open)
            .field("close_tab_confirm", &self.close_tab_confirm)
            .finish_non_exhaustive()
    }
}

impl Drop for App {
    fn drop(&mut self) {
        // Rely on `LspHandle::drop` for non-blocking, panic-free teardown.
        // `App::run` calls `shutdown_all_lsp` for graceful shutdown on normal exit.
        self.lsp_session = None;
    }
}

impl App {
    fn active_document(&self) -> &Document {
        &self.documents[self.active_document]
    }

    fn active_document_mut(&mut self) -> &mut Document {
        &mut self.documents[self.active_document]
    }

    fn active_buffer(&self) -> &crate::buffer::Buffer {
        let id = self.active_document().buffer_id;
        self.buffers.get(id).expect("active tab has a buffer")
    }

    fn active_buffer_mut(&mut self) -> &mut crate::buffer::Buffer {
        let id = self.active_document().buffer_id;
        self.buffers.get_mut(id).expect("active tab has a buffer")
    }

    fn active_view(&self) -> &BufferView {
        &self.active_document().view
    }

    fn active_view_mut(&mut self) -> &mut BufferView {
        &mut self.active_document_mut().view
    }

    fn active_viewport(&self) -> &Viewport {
        &self.active_document().viewport
    }

    fn active_viewport_mut(&mut self) -> &mut Viewport {
        &mut self.active_document_mut().viewport
    }

    fn active_file(&self) -> &FileState {
        &self.active_document().file
    }

    fn active_file_mut(&mut self) -> &mut FileState {
        &mut self.active_document_mut().file
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Screen {
    Init,
    Editor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InitInputMode {
    NewFile,
    OpenFile,
}

#[derive(Default)]
struct InitScreenState {
    selected: usize,
    input_mode: Option<InitInputMode>,
    input: String,
    error: Option<String>,
    pending_leader: bool,
}

struct ExplorerRow {
    path: PathBuf,
    name: String,
    depth: usize,
    is_dir: bool,
    expanded: bool,
}

struct FileExplorer {
    open: bool,
    root: PathBuf,
    rows: Vec<ExplorerRow>,
    selected: usize,
    expanded: std::collections::HashSet<PathBuf>,
    error: Option<String>,
    pending_leader: bool,
}

impl Default for FileExplorer {
    fn default() -> Self {
        Self {
            open: false,
            root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            rows: Vec::new(),
            selected: 0,
            expanded: std::collections::HashSet::new(),
            error: None,
            pending_leader: false,
        }
    }
}

const LOG_REDRAW_INTERVAL: Duration = Duration::from_millis(50);
const DOC_LOADING_DELAY: Duration = Duration::from_millis(120);
const SERVER_LOG_TTL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EventRedrawKind {
    None,
    Throttled,
    Immediate,
}

impl EventRedrawKind {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Immediate, _) | (_, Self::Immediate) => Self::Immediate,
            (Self::Throttled, _) | (_, Self::Throttled) => Self::Throttled,
            (Self::None, Self::None) => Self::None,
        }
    }
}
enum CodeActionUiState {
    Closed,
    Pending { version: i32, resolving: bool },
    Open(CodeActionState),
}
struct CodeActionState {
    actions: Vec<CodeActionResponse>,
    selected: usize,
    scroll_offset: usize,
    version: i32,
}
struct ShowMessageRequestState {
    id: RequestId,
    message: String,
    actions: Vec<MessageActionItem>,
    selected: usize,
}
struct ServerLog {
    message: String,
    severity: MessageType,
    received_at: Instant,
    document_id: Option<BufferId>,
}

impl ServerLog {
    fn new(message: impl Into<String>, severity: MessageType) -> Self {
        Self {
            message: message.into(),
            severity,
            received_at: Instant::now(),
            document_id: None,
        }
    }
}
struct LspProgressItem {
    token: ProgressToken,
    title: String,
    message: Option<String>,
    percentage: Option<u32>,
}
enum CompletionUiState {
    Closed,
    Pending { triggered_by_char: bool },
    Open(Box<CompletionState>),
}
struct CompletionState {
    all_items: Vec<CompletionItem>,
    filtered_indices: Vec<usize>,
    lowercase_filter_keys: Vec<String>,
    is_incomplete: bool,
    selected: usize,
    scroll_offset: usize,
    triggered_by_char: bool,
    doc_view: BufferView,
    doc_focused: bool,
    doc_keymap: NormalKeyParser,
    pending_resolve_idx: Option<usize>,
    resolved_indices: HashSet<usize>,
}

impl CompletionState {
    fn ensure_filter_keys(&mut self) {
        if self.lowercase_filter_keys.len() != self.all_items.len() {
            self.lowercase_filter_keys = App::completion_filter_keys(&self.all_items);
        }
    }
}

#[derive(Default)]
struct HighlightCache {
    generation: u64,
    start: usize,
    end: usize,
    ranges: Rc<crate::render::IndexedStyleLayer>,
}

struct DocLinesCache {
    raw: String,
    is_markdown: bool,
    text: Rc<crate::text::ReadOnlyText>,
}

impl Document {
    #[expect(
        clippy::too_many_arguments,
        reason = "internal Document constructor collects buffer, viewport, and syntax initialization inputs"
    )]
    fn new(
        buffer_id: BufferId,
        text: &dyn crate::text::TextSource,
        initial_content: &str,
        window_width: usize,
        window_height: usize,
        wrap: bool,
        parser: Option<Parser>,
        file_path: String,
        highlights_query: Option<Query>,
        highlight_styles: Option<Vec<Style>>,
    ) -> Self {
        let window_width = window_width.max(1);
        let window_height = window_height.max(1);
        let mut viewport = Viewport::default();
        viewport.window_text.reserve(window_height * window_width);
        text.copy_lines(0, window_height, &mut viewport.window_text);
        let file = FileState::new(
            initial_content,
            parser,
            file_path,
            highlights_query,
            highlight_styles,
        );
        Self {
            buffer_id,
            viewport,
            view: BufferView::new(window_width, window_height, wrap),
            file,
            mode: Mode::Normal,
            yank_buffer: String::new(),
            yank_is_linewise: false,
            pending_operator: None,
            hover_popup: None,
            help_popup: None,
            keymap: NormalKeyParser::default(),
            search_query: None,
            search_direction_forward: true,
            search_input: None,
        }
    }
}

impl App {
    /// runs the application's main loop until the user quits
    #[expect(
        clippy::too_many_arguments,
        reason = "App constructor mirrors Document startup parameters plus UI event channel"
    )]
    pub fn new(
        initial_content: &str,
        window_width: usize,
        window_height: usize,
        wrap: bool,
        parser: Option<Parser>,
        file_path: String,
        highlights_query: Option<Query>,
        highlight_styles: Option<Vec<Style>>,
        ui_event_rx: Receiver<UIEvent>,
    ) -> Self {
        let mut buffers = BufferStore::new();
        let buffer_id = buffers.insert(crate::buffer::Buffer::editable(
            file_path.clone(),
            initial_content,
        ));
        let terminal_width =
            u16::try_from(window_width.saturating_add(usize::from(EDITOR_CHROME_ROWS)))
                .unwrap_or(u16::MAX);
        let terminal_height =
            u16::try_from(window_height.saturating_add(usize::from(EDITOR_CHROME_ROWS)))
                .unwrap_or(u16::MAX);
        let buffer = buffers.get(buffer_id).expect("just inserted buffer");
        let line_count = buffer.tree().get_line_feed_count() + 1;
        let gutter_width = Self::gutter_width_for_line_count(line_count);
        let content_width = terminal_width.saturating_sub(gutter_width).max(1) as usize;
        let document = Document::new(
            buffer_id,
            buffer.text(),
            initial_content,
            content_width,
            window_height,
            wrap,
            parser,
            file_path,
            highlights_query,
            highlight_styles,
        );
        Self {
            exit: false,
            terminal_width,
            terminal_height,
            screen: Screen::Editor,
            documents: vec![document],
            active_document: 0,
            buffers,
            ui_event_rx,
            to_lsp_tx: None,
            server_capabilities: None,
            server_info: None,
            server_logs: VecDeque::new(),
            lsp_progress: Vec::new(),
            next_lsp_request_token: 0,
            pending_lsp_requests: HashMap::new(),
            show_message_request: None,
            lsp_starter: None,
            next_lsp_session_id: 0,
            lsp_session: None,
            stopping_lsp_threads: Vec::new(),
            explorer: FileExplorer::default(),
            init_screen: InitScreenState::default(),
            close_tab_confirm: false,
        }
    }

    pub fn new_init(
        terminal_width: u16,
        terminal_height: u16,
        ui_event_rx: Receiver<UIEvent>,
    ) -> Self {
        Self {
            exit: false,
            terminal_width,
            terminal_height,
            screen: Screen::Init,
            documents: Vec::new(),
            active_document: 0,
            buffers: BufferStore::new(),
            ui_event_rx,
            to_lsp_tx: None,
            server_capabilities: None,
            server_info: None,
            server_logs: VecDeque::new(),
            lsp_progress: Vec::new(),
            next_lsp_request_token: 0,
            pending_lsp_requests: HashMap::new(),
            show_message_request: None,
            lsp_starter: None,
            next_lsp_session_id: 0,
            lsp_session: None,
            stopping_lsp_threads: Vec::new(),
            explorer: FileExplorer::default(),
            init_screen: InitScreenState::default(),
            close_tab_confirm: false,
        }
    }

    fn shutdown_all_lsp(&mut self) {
        if let Some(mut session) = self.lsp_session.take() {
            session.handle.shutdown();
        }
        for handle in self.stopping_lsp_threads.drain(..) {
            let _ = handle.join();
        }
    }

    pub fn set_lsp_starter(&mut self, starter: LspStarter) {
        self.lsp_starter = Some(starter);
        self.maybe_start_lsp();
    }

    pub fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<(), Box<dyn Error>> {
        if self.screen == Screen::Editor && !self.documents.is_empty() {
            self.refresh_content_for_current_visible_window();
        }
        let mut needs_redraw = true;
        let mut throttled_redraw_at: Option<Instant> = None;
        let mut last_draw = Instant::now();

        while !self.exit {
            let now = Instant::now();
            if needs_redraw || throttled_redraw_at.is_some_and(|t| now >= t) {
                self.draw_synchronized(terminal)?;
                last_draw = Instant::now();
                needs_redraw = false;
                throttled_redraw_at = None;
            }
            let doc_deadline = self.pending_doc_loading_deadline();
            let log_deadline = self.pending_server_log_expiry();
            let wake_deadline = [throttled_redraw_at, doc_deadline, log_deadline]
                .into_iter()
                .flatten()
                .min();
            let (redraw_kind, timed_out) = self.handle_events_with_deadline(wake_deadline)?;
            if timed_out {
                let now = Instant::now();
                if throttled_redraw_at.is_some_and(|t| now >= t)
                    || doc_deadline.is_some_and(|t| now >= t)
                    || log_deadline.is_some_and(|t| now >= t)
                {
                    needs_redraw = true;
                    throttled_redraw_at = None;
                }
            }
            match redraw_kind {
                EventRedrawKind::Immediate => {
                    needs_redraw = true;
                    throttled_redraw_at = None;
                }
                EventRedrawKind::Throttled => {
                    if last_draw.elapsed() >= LOG_REDRAW_INTERVAL {
                        needs_redraw = true;
                        throttled_redraw_at = None;
                    } else if throttled_redraw_at.is_none() {
                        throttled_redraw_at = Some(last_draw + LOG_REDRAW_INTERVAL);
                    }
                }
                EventRedrawKind::None => {}
            }
        }
        self.shutdown_all_lsp();
        Ok(())
    }

    fn handle_events_with_deadline(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<(EventRedrawKind, bool), Box<dyn Error>> {
        let first_event = match deadline {
            Some(dl) => {
                let timeout = dl.saturating_duration_since(Instant::now());
                match self.ui_event_rx.recv_timeout(timeout) {
                    Ok(evt) => evt,
                    Err(RecvTimeoutError::Timeout) => return Ok((EventRedrawKind::None, true)),
                    Err(RecvTimeoutError::Disconnected) => {
                        return Err(Box::new(std::sync::mpsc::RecvError));
                    }
                }
            }
            None => self.ui_event_rx.recv()?,
        };
        let mut redraw = self.process_ui_event(first_event)?;
        while !self.exit {
            let Ok(evt) = self.ui_event_rx.try_recv() else {
                break;
            };
            redraw = redraw.merge(self.process_ui_event(evt)?);
        }
        Ok((redraw, false))
    }

    fn is_active_lsp_session(&self, session_id: u64) -> bool {
        self.lsp_session
            .as_ref()
            .is_some_and(|session| session.id == session_id)
    }

    fn process_ui_event(&mut self, event: UIEvent) -> Result<EventRedrawKind, Box<dyn Error>> {
        match event {
            UIEvent::InputClosed => {
                self.exit = true;
                return Ok(EventRedrawKind::None);
            }
            UIEvent::InputError(err) => {
                return Err(Box::new(err));
            }
            UIEvent::KeyPressEvent(key_event) => self.handle_key_event(key_event)?,
            UIEvent::PasteEvent(pasted_string) => {
                if self.show_message_request.is_some()
                    || self.close_tab_confirm
                    || self.explorer.open
                {
                    return Ok(EventRedrawKind::None);
                }
                match self.screen {
                    Screen::Init => {
                        if matches!(
                            self.init_screen.input_mode,
                            Some(InitInputMode::NewFile | InitInputMode::OpenFile)
                        ) {
                            let sanitized = sanitize_single_line_paste(&pasted_string);
                            if sanitized.is_empty() {
                                return Ok(EventRedrawKind::None);
                            }
                            self.init_screen.input.push_str(&sanitized);
                            self.init_screen.error = None;
                        } else {
                            return Ok(EventRedrawKind::None);
                        }
                    }
                    Screen::Editor => {
                        if self.documents.is_empty() {
                            return Ok(EventRedrawKind::None);
                        }
                        match self.active_document().mode {
                            Mode::Insert => {
                                let normalized = normalize_pasted_multiline(&pasted_string);
                                if normalized.is_empty() {
                                    return Ok(EventRedrawKind::None);
                                }
                                self.close_completion();
                                self.insert(self.active_view().cursor.index, &normalized);
                            }
                            Mode::Normal | Mode::Visual => {
                                if let Some(ref mut search_input) =
                                    self.active_document_mut().search_input
                                {
                                    let sanitized = sanitize_single_line_paste(&pasted_string);
                                    if sanitized.is_empty() {
                                        return Ok(EventRedrawKind::None);
                                    }
                                    search_input.query.push_str(&sanitized);
                                } else {
                                    return Ok(EventRedrawKind::None);
                                }
                            }
                            Mode::Exiting => {
                                return Ok(EventRedrawKind::None);
                            }
                        }
                    }
                }
            }
            UIEvent::ResizeEvent { width, height } => {
                self.terminal_width = width;
                self.terminal_height = height;
                if self.screen == Screen::Editor && !self.documents.is_empty() {
                    self.sync_active_document_size();
                }
            }
            UIEvent::LspInitialized {
                session_id,
                sender,
                server_capabilities,
                server_info,
            } => {
                if !self.is_active_lsp_session(session_id) {
                    return Ok(EventRedrawKind::None);
                }
                self.to_lsp_tx = Some(sender);
                self.server_capabilities = Some(*server_capabilities);
                self.server_info = server_info;
                self.lsp_did_open();
            }
            UIEvent::LspSetupFailed {
                session_id,
                message,
            } => {
                let is_active_session = self.is_active_lsp_session(session_id);
                if is_active_session {
                    self.stop_lsp();
                }
                self.push_server_log(ServerLog::new(message, MessageType::Error));
                return Ok(if self.logs_footer_shows_server_logs() {
                    EventRedrawKind::Throttled
                } else {
                    EventRedrawKind::None
                });
            }
            UIEvent::LspLogs {
                session_id,
                message,
                severity,
            } => {
                if !self.is_active_lsp_session(session_id) {
                    return Ok(EventRedrawKind::None);
                }
                self.push_server_log(ServerLog::new(message, severity));
                return Ok(if self.logs_footer_shows_server_logs() {
                    EventRedrawKind::Throttled
                } else {
                    EventRedrawKind::None
                });
            }
            UIEvent::LspShowMessageRequest {
                session_id,
                id,
                message,
                severity,
                actions,
            } => {
                if !self.is_active_lsp_session(session_id) {
                    return Ok(EventRedrawKind::None);
                }
                self.push_server_log(ServerLog::new(message.clone(), severity));
                let actions = actions.unwrap_or_default();
                if actions.is_empty() {
                    if let Some(ref tx) = self.to_lsp_tx {
                        let _ = tx.send(ToLspMessage::Response(Response::new_ok(
                            id,
                            serde_json::Value::Null,
                        )));
                    }
                } else {
                    if let Some(old) = self.show_message_request.take()
                        && let Some(ref tx) = self.to_lsp_tx
                    {
                        let _ = tx.send(ToLspMessage::Response(Response::new_ok(
                            old.id,
                            serde_json::Value::Null,
                        )));
                    }
                    self.show_message_request = Some(ShowMessageRequestState {
                        id,
                        message,
                        actions,
                        selected: 0,
                    });
                    return Ok(EventRedrawKind::Immediate);
                }
                return Ok(if self.logs_footer_shows_server_logs() {
                    EventRedrawKind::Throttled
                } else {
                    EventRedrawKind::None
                });
            }
            UIEvent::LspProgress {
                session_id,
                token,
                kind,
            } => {
                if !self.is_active_lsp_session(session_id) {
                    return Ok(EventRedrawKind::None);
                }
                return Ok(if self.handle_lsp_progress(token, kind) {
                    EventRedrawKind::Throttled
                } else {
                    EventRedrawKind::None
                });
            }
            UIEvent::LspDiagnostics {
                session_id,
                uri,
                version,
                diagnostics,
            } => {
                if !self.is_active_lsp_session(session_id) {
                    return Ok(EventRedrawKind::None);
                }
                return Ok(if self.handle_lsp_diagnostics(uri, version, diagnostics) {
                    EventRedrawKind::Immediate
                } else {
                    EventRedrawKind::None
                });
            }
            UIEvent::LspCompletions {
                token,
                items,
                is_incomplete,
            } => {
                return Ok(self.handle_lsp_completions_event(token, items, is_incomplete));
            }
            UIEvent::LspCompletionItemResolved { token, item } => {
                if !self.accept_lsp_response(LspRequestKind::CompletionResolve, token) {
                    return Ok(EventRedrawKind::None);
                }
                if self.documents.is_empty() || self.screen != Screen::Editor {
                    return Ok(EventRedrawKind::None);
                }
                return Ok(if self.handle_lsp_completion_item_resolved(*item) {
                    EventRedrawKind::Immediate
                } else {
                    EventRedrawKind::None
                });
            }
            UIEvent::LspCodeActions { token, actions } => {
                if !self.accept_lsp_response(LspRequestKind::CodeAction, token) {
                    return Ok(EventRedrawKind::None);
                }
                if self.documents.is_empty() || self.screen != Screen::Editor {
                    return Ok(EventRedrawKind::None);
                }
                self.handle_lsp_code_actions(actions);
            }
            UIEvent::LspCodeActionResolved { token, action } => {
                if !self.accept_lsp_response(LspRequestKind::CodeActionResolve, token) {
                    return Ok(EventRedrawKind::None);
                }
                if self.documents.is_empty() || self.screen != Screen::Editor {
                    return Ok(EventRedrawKind::None);
                }
                self.handle_lsp_code_action_resolved(*action);
            }
            UIEvent::LspFormattingEdits { token, edits } => {
                if !self.accept_lsp_response(LspRequestKind::Formatting, token) {
                    return Ok(EventRedrawKind::None);
                }
                if self.documents.is_empty() || self.screen != Screen::Editor {
                    return Ok(EventRedrawKind::None);
                }
                self.handle_lsp_formatting_edits(edits);
            }
            UIEvent::LspDefinition { token, locations } => {
                if !self.accept_lsp_response(LspRequestKind::Definition, token) {
                    return Ok(EventRedrawKind::None);
                }
                if self.documents.is_empty()
                    || self.screen != Screen::Editor
                    || self.close_tab_confirm
                    || matches!(self.active_document().mode, Mode::Exiting)
                {
                    return Ok(EventRedrawKind::None);
                }
                self.handle_lsp_definition(locations);
            }
            UIEvent::LspHover { token, hover } => {
                if !self.accept_lsp_response(LspRequestKind::Hover, token) {
                    return Ok(EventRedrawKind::None);
                }
                if self.documents.is_empty() || self.screen != Screen::Editor {
                    return Ok(EventRedrawKind::None);
                }
                self.handle_lsp_hover(hover);
            }
            UIEvent::LspRequestCancelled { token, kind } => {
                if !self.accept_lsp_response(kind, token) {
                    return Ok(EventRedrawKind::None);
                }
                if self.documents.is_empty() || self.screen != Screen::Editor {
                    return Ok(EventRedrawKind::None);
                }
                match kind {
                    LspRequestKind::Completion => {
                        if matches!(
                            self.active_file().completion,
                            CompletionUiState::Pending { .. }
                        ) {
                            self.close_completion();
                        }
                        return Ok(EventRedrawKind::None);
                    }
                    LspRequestKind::CompletionResolve => {
                        let had_visible_loading = self
                            .active_file()
                            .completion_resolve_started_at
                            .is_some_and(|started| started.elapsed() >= DOC_LOADING_DELAY);
                        self.active_file_mut().completion_resolve_started_at = None;
                        if let CompletionUiState::Open(ref mut state) =
                            self.active_file_mut().completion
                        {
                            state.pending_resolve_idx = None;
                        }
                        return Ok(if had_visible_loading {
                            EventRedrawKind::Immediate
                        } else {
                            EventRedrawKind::None
                        });
                    }
                    LspRequestKind::CodeAction | LspRequestKind::CodeActionResolve => {
                        let was_open =
                            !matches!(self.active_file().code_actions, CodeActionUiState::Closed);
                        self.active_file_mut().code_actions = CodeActionUiState::Closed;
                        return Ok(if was_open {
                            EventRedrawKind::Immediate
                        } else {
                            EventRedrawKind::None
                        });
                    }
                    LspRequestKind::Formatting => {
                        self.active_file_mut().formatting_pending_version = None;
                        return Ok(EventRedrawKind::None);
                    }
                    LspRequestKind::Definition
                    | LspRequestKind::Hover
                    | LspRequestKind::ExecuteCommand => {
                        return Ok(EventRedrawKind::None);
                    }
                }
            }
            UIEvent::LspRequestFailed {
                token,
                kind,
                message,
            } => {
                if !self.accept_lsp_response(kind, token) {
                    return Ok(EventRedrawKind::None);
                }
                if self.documents.is_empty() || self.screen != Screen::Editor {
                    return Ok(EventRedrawKind::None);
                }
                match kind {
                    LspRequestKind::Completion => {
                        self.close_completion();
                    }
                    LspRequestKind::CompletionResolve => {
                        let had_visible_loading = self
                            .active_file()
                            .completion_resolve_started_at
                            .is_some_and(|started| started.elapsed() >= DOC_LOADING_DELAY);
                        self.active_file_mut().completion_resolve_started_at = None;
                        if let CompletionUiState::Open(ref mut state) =
                            self.active_file_mut().completion
                        {
                            state.pending_resolve_idx = None;
                        }
                        return Ok(if had_visible_loading {
                            EventRedrawKind::Immediate
                        } else {
                            EventRedrawKind::None
                        });
                    }
                    LspRequestKind::CodeAction | LspRequestKind::CodeActionResolve => {
                        self.active_file_mut().code_actions = CodeActionUiState::Closed;
                    }
                    LspRequestKind::Formatting => {
                        self.active_file_mut().formatting_pending_version = None;
                    }
                    LspRequestKind::Definition | LspRequestKind::Hover => {}
                    LspRequestKind::ExecuteCommand => {}
                }
                self.set_lsp_status(message, MessageType::Error);
            }
        }
        Ok(EventRedrawKind::Immediate)
    }

    fn handle_lsp_completions_event(
        &mut self,
        token: u64,
        mut items: Vec<CompletionItem>,
        is_incomplete: bool,
    ) -> EventRedrawKind {
        if !self.accept_lsp_response(LspRequestKind::Completion, token) {
            return EventRedrawKind::None;
        }
        if self.documents.is_empty() || self.screen != Screen::Editor {
            return EventRedrawKind::None;
        }
        if !matches!(self.active_document().mode, Mode::Insert)
            || matches!(self.active_file().completion, CompletionUiState::Closed)
        {
            return EventRedrawKind::None;
        }
        let old_state = std::mem::replace(
            &mut self.active_file_mut().completion,
            CompletionUiState::Closed,
        );
        let prev = match old_state {
            CompletionUiState::Pending { triggered_by_char } => PreviousCompletion {
                triggered_by_char,
                ..PreviousCompletion::default()
            },
            CompletionUiState::Open(open) => {
                let selected_key = open
                    .filtered_indices
                    .get(open.selected)
                    .and_then(|&idx| open.all_items.get(idx))
                    .map(CompletionItemKey::from_item);
                let mut resolved: HashMap<String, Vec<CompletionItem>> = HashMap::new();
                for (idx, item) in open.all_items.into_iter().enumerate() {
                    if open.resolved_indices.contains(&idx) {
                        resolved.entry(item.label.clone()).or_default().push(item);
                    }
                }
                PreviousCompletion {
                    triggered_by_char: open.triggered_by_char,
                    selected_key,
                    selected: open.selected,
                    scroll_offset: open.scroll_offset,
                    doc_view: open.doc_view,
                    doc_focused: open.doc_focused,
                    doc_keymap: open.doc_keymap,
                    resolved,
                }
            }
            CompletionUiState::Closed => PreviousCompletion::default(),
        };
        let mut resolved_indices = HashSet::new();
        if !prev.resolved.is_empty() {
            for (idx, item) in items.iter_mut().enumerate() {
                if let Some(candidates) = prev.resolved.get(&item.label)
                    && let Some(prev_item) = candidates
                        .iter()
                        .find(|prev_item| Self::completion_item_matches(item, prev_item))
                {
                    if item.documentation.is_none() && prev_item.documentation.is_some() {
                        item.documentation = prev_item.documentation.clone();
                    }
                    if item.detail.is_none() && prev_item.detail.is_some() {
                        item.detail = prev_item.detail.clone();
                    }
                    if item.label_details.is_none() && prev_item.label_details.is_some() {
                        item.label_details = prev_item.label_details.clone();
                    }
                    if item.additional_text_edits.is_none()
                        && prev_item.additional_text_edits.is_some()
                    {
                        item.additional_text_edits = prev_item.additional_text_edits.clone();
                    }
                    resolved_indices.insert(idx);
                }
            }
        }
        let prefix = self.identifier_prefix_at_cursor();
        let lowercase_filter_keys = Self::completion_filter_keys(&items);
        let filtered_indices =
            Self::filter_completion_items(&items, &lowercase_filter_keys, &prefix);
        if filtered_indices.is_empty() {
            self.close_completion();
        } else {
            let selected = prev
                .selected_key
                .as_ref()
                .and_then(|key| {
                    filtered_indices
                        .iter()
                        .position(|&idx| items.get(idx).is_some_and(|item| key.matches(item)))
                })
                .unwrap_or(0);
            let same_selection = selected == prev.selected
                || prev.selected_key.as_ref().is_some_and(|key| {
                    filtered_indices
                        .get(selected)
                        .and_then(|&idx| items.get(idx))
                        .is_some_and(|item| key.matches(item))
                });
            let (doc_view, doc_focused, doc_keymap, scroll_offset) = if same_selection {
                let max_visible = 10usize;
                let scroll_offset = if selected < prev.scroll_offset {
                    selected
                } else if selected >= prev.scroll_offset + max_visible {
                    selected + 1 - max_visible
                } else {
                    prev.scroll_offset
                };
                (
                    prev.doc_view,
                    prev.doc_focused,
                    prev.doc_keymap,
                    scroll_offset,
                )
            } else {
                (BufferView::default(), false, NormalKeyParser::default(), 0)
            };
            self.active_file_mut().completion_popup_inner_width = Some(
                Self::compute_completion_popup_inner_width(&items, &filtered_indices),
            );
            self.active_file_mut().completion_resolve_started_at = None;
            self.active_file_mut().completion =
                CompletionUiState::Open(Box::new(CompletionState {
                    all_items: items,
                    filtered_indices,
                    lowercase_filter_keys,
                    is_incomplete,
                    selected,
                    scroll_offset,
                    triggered_by_char: prev.triggered_by_char,
                    doc_view,
                    doc_focused,
                    doc_keymap,
                    pending_resolve_idx: None,
                    resolved_indices,
                }));
            self.request_resolve_selected_completion();
        }
        EventRedrawKind::Immediate
    }
}

fn normalize_pasted_multiline(pasted: &str) -> String {
    let mut out = String::with_capacity(pasted.len());
    let mut chars = pasted.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    out
}

fn sanitize_single_line_paste(pasted: &str) -> String {
    pasted.chars().filter(|c| !c.is_control()).collect()
}

struct CompletionItemKey {
    label: String,
    kind: Option<CompletionItemKind>,
    data: Option<serde_json::Value>,
}

impl CompletionItemKey {
    fn from_item(item: &CompletionItem) -> Self {
        Self {
            label: item.label.clone(),
            kind: item.kind,
            data: item.data.clone(),
        }
    }

    fn matches(&self, item: &CompletionItem) -> bool {
        item.label == self.label && item.kind == self.kind && item.data == self.data
    }
}

#[derive(Default)]
struct PreviousCompletion {
    triggered_by_char: bool,
    selected_key: Option<CompletionItemKey>,
    selected: usize,
    scroll_offset: usize,
    doc_view: BufferView,
    doc_focused: bool,
    doc_keymap: NormalKeyParser,
    resolved: HashMap<String, Vec<CompletionItem>>,
}

fn clamped_top_line(
    top_line_old: usize,
    window_height: usize,
    cursor_line_new: usize,
    scroll_off: usize,
) -> usize {
    let min_top = cursor_line_new
        .saturating_add(1)
        .saturating_add(scroll_off)
        .saturating_sub(window_height);
    let max_top = cursor_line_new.saturating_sub(scroll_off);
    top_line_old.min(max_top).max(min_top)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingOperator {
    Delete,
    Yank,
    NextBracket,
    PrevBracket,
    Leader,
    LeaderLsp,
    Goto,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Mode {
    #[default]
    Normal,
    Visual,
    Insert,
    Exiting,
}

#[derive(Clone, Copy)]
struct ByteEdit {
    start_byte: usize,
    old_end_byte: usize,
    new_end_byte: usize,
    start_position: Point,
    old_end_position: Point,
    new_end_position: Point,
}

struct UndoRedoState {
    top_visible_line: TopVisibleLine,
    index: usize,
    edit: ByteEdit,
}
struct CursorTextIter<'a> {
    piece_tree: &'a PieceTree,
    current_pos: usize,
    end: usize,
}
impl<'a> Iterator for CursorTextIter<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        if self.current_pos < self.end {
            let piece_bytes = self.piece_tree.get_bytes_starting_at(self.current_pos);
            if piece_bytes.is_empty() {
                return None;
            }
            let distance_to_end = self.end - self.current_pos;
            let distance_taken = min(distance_to_end, piece_bytes.len());
            self.current_pos += distance_taken;
            Some(&piece_bytes[..distance_taken])
        } else {
            None
        }
    }
}

pub const DEFAULT_STYLE: Style = Style::new().fg(Color::Rgb(0xCD, 0xD6, 0xF4));

pub fn style_for_capture(name: &str) -> Style {
    match name {
        "comment" => Style::new()
            .fg(Color::Rgb(0x6C, 0x70, 0x86))
            .add_modifier(Modifier::ITALIC),
        "comment.documentation" => Style::new()
            .fg(Color::Rgb(0xA6, 0xAD, 0xC8))
            .add_modifier(Modifier::ITALIC),
        "keyword" => Style::new()
            .fg(Color::Rgb(0xCB, 0xA6, 0xF7))
            .add_modifier(Modifier::BOLD),
        "function" | "function.method" => Style::new().fg(Color::Rgb(0x89, 0xB4, 0xFA)),
        "function.builtin" => Style::new().fg(Color::Rgb(0x74, 0xC7, 0xEC)),
        "function.macro" | "function.special" => Style::new().fg(Color::Rgb(0x94, 0xE2, 0xD5)),
        "type" | "type.builtin" => Style::new().fg(Color::Rgb(0xF9, 0xE2, 0xAF)),
        "constructor" | "variable.builtin" => Style::new().fg(Color::Rgb(0xF3, 0x8B, 0xA8)),
        "constant" | "constant.builtin" | "number" => Style::new().fg(Color::Rgb(0xFA, 0xB3, 0x87)),
        "string" => Style::new().fg(Color::Rgb(0xA6, 0xE3, 0xA1)),
        "escape" | "attribute" | "punctuation.special" => {
            Style::new().fg(Color::Rgb(0xF5, 0xC2, 0xE7))
        }
        "property" => Style::new().fg(Color::Rgb(0xB4, 0xBE, 0xFE)),
        "variable.parameter" => Style::new()
            .fg(Color::Rgb(0xEB, 0xA0, 0xAC))
            .add_modifier(Modifier::ITALIC),
        "label" => Style::new()
            .fg(Color::Rgb(0xF2, 0xCD, 0xCD))
            .add_modifier(Modifier::ITALIC),
        "operator" => Style::new().fg(Color::Rgb(0x89, 0xDC, 0xEB)),
        "delimiter" | "punctuation.bracket" | "punctuation.delimiter" => {
            Style::new().fg(Color::Rgb(0x93, 0x99, 0xB2))
        }
        _ => match name.split('.').next() {
            Some(base) if base != name => style_for_capture(base),
            _ => DEFAULT_STYLE,
        },
    }
}

pub fn build_capture_styles(query: &Query) -> Vec<Style> {
    query
        .capture_names()
        .iter()
        .map(|name| style_for_capture(name))
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
pub enum LspProgressKind {
    Begin {
        title: String,
        message: Option<String>,
        percentage: Option<u32>,
    },
    Report {
        message: Option<String>,
        percentage: Option<u32>,
    },
    End {
        message: Option<String>,
    },
}

#[derive(Debug)]
pub enum UIEvent {
    InputClosed,
    InputError(io::Error),
    KeyPressEvent(KeyEvent),
    PasteEvent(String),
    ResizeEvent {
        width: u16,
        height: u16,
    },
    LspInitialized {
        session_id: u64,
        sender: Sender<ToLspMessage>,
        server_capabilities: Box<ServerCapabilities>,
        server_info: Option<ServerInfo>,
    },
    LspSetupFailed {
        session_id: u64,
        message: String,
    },
    LspLogs {
        session_id: u64,
        message: String,
        severity: MessageType,
    },
    LspShowMessageRequest {
        session_id: u64,
        id: RequestId,
        message: String,
        severity: MessageType,
        actions: Option<Vec<MessageActionItem>>,
    },
    LspProgress {
        session_id: u64,
        token: ProgressToken,
        kind: LspProgressKind,
    },
    LspDiagnostics {
        session_id: u64,
        uri: Uri,
        version: Option<i32>,
        diagnostics: Vec<Diagnostic>,
    },
    LspCompletions {
        token: u64,
        items: Vec<CompletionItem>,
        is_incomplete: bool,
    },
    LspCompletionItemResolved {
        token: u64,
        item: Box<CompletionItem>,
    },
    LspCodeActions {
        token: u64,
        actions: Vec<CodeActionResponse>,
    },
    LspCodeActionResolved {
        token: u64,
        action: Box<CodeAction>,
    },
    LspFormattingEdits {
        token: u64,
        edits: Vec<TextEdit>,
    },
    LspDefinition {
        token: u64,
        locations: Vec<Location>,
    },
    LspHover {
        token: u64,
        hover: Option<Hover>,
    },
    LspRequestCancelled {
        token: u64,
        kind: LspRequestKind,
    },
    LspRequestFailed {
        token: u64,
        kind: LspRequestKind,
        message: String,
    },
}

pub fn language_id_for_path(file_path: &str) -> Option<&'static str> {
    let extension = Path::new(file_path).extension()?.to_str()?;
    if extension.eq_ignore_ascii_case("rs") {
        Some("rust")
    } else if extension.eq_ignore_ascii_case("c") || extension.eq_ignore_ascii_case("h") {
        Some("c")
    } else if extension.eq_ignore_ascii_case("cc")
        || extension.eq_ignore_ascii_case("cpp")
        || extension.eq_ignore_ascii_case("cxx")
        || extension.eq_ignore_ascii_case("hh")
        || extension.eq_ignore_ascii_case("hpp")
        || extension.eq_ignore_ascii_case("hxx")
    {
        Some("cpp")
    } else {
        None
    }
}

fn file_path_to_uri(file_path: &str) -> Option<Uri> {
    if file_path.is_empty() {
        return None;
    }
    let path = Path::new(file_path);
    if let Some(uri) = path_to_uri(path) {
        return Some(uri);
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let url = Url::from_file_path(abs).ok()?;
    Some(Uri::from(url.to_string()))
}

mod buffer_view;
mod editing;
mod explorer;
mod file_state;
mod init_screen;
mod lsp_client;
mod tabs;
mod ui;

#[cfg(test)]
mod perf_bench;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod event_routing_tests {
    use super::*;
    use std::sync::mpsc;

    fn test_editor_app(content: &str, path: &str) -> App {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            content,
            80,
            24,
            true,
            None,
            path.to_string(),
            None,
            None,
            rx,
        );
        app.refresh_content_for_current_visible_window();
        app
    }

    fn attach_dummy_lsp_session(app: &mut App) -> (u64, mpsc::Receiver<ToLspMessage>) {
        let (ui_tx, _ui_rx) = mpsc::channel();
        app.set_lsp_starter(Box::new(move |_language_id, _file_path, session_id| {
            crate::rust_ide_features_setup::start_lsp_for_session(
                session_id,
                "unsupported",
                None,
                String::new(),
                ui_tx.clone(),
            )
        }));
        let session_id = app.lsp_session.as_ref().expect("session started").id;
        let (lsp_tx, lsp_rx) = mpsc::channel();
        app.process_ui_event(UIEvent::LspInitialized {
            session_id,
            sender: lsp_tx,
            server_capabilities: Box::default(),
            server_info: None,
        })
        .unwrap();
        (session_id, lsp_rx)
    }

    #[test]
    fn lsp_request_cancelled_unwinds_pending_states_silently() {
        let mut app = test_editor_app("let x = 1;\n", "sample.rs");
        app.active_document_mut().mode = Mode::Insert;

        // 1. Completion Pending -> Closed
        let comp_token = app.track_lsp_request(LspRequestKind::Completion);
        app.active_file_mut().completion = CompletionUiState::Pending {
            triggered_by_char: false,
        };
        let redraw = app
            .process_ui_event(UIEvent::LspRequestCancelled {
                token: comp_token,
                kind: LspRequestKind::Completion,
            })
            .unwrap();
        assert_eq!(redraw, EventRedrawKind::None);
        assert!(matches!(
            app.active_file().completion,
            CompletionUiState::Closed
        ));
        assert!(
            !app.pending_lsp_requests
                .contains_key(&LspRequestKind::Completion)
        );
        assert!(app.active_file().lsp_status_message.is_none());

        // 2. CompletionResolve -> clears pending_resolve_idx and started_at while keeping popup open
        let resolve_token = app.track_lsp_request(LspRequestKind::CompletionResolve);
        app.active_file_mut().completion_resolve_started_at = Some(
            Instant::now()
                .checked_sub(Duration::from_secs(1))
                .expect("clock uptime >= 1s"),
        );
        app.active_file_mut().completion = CompletionUiState::Open(Box::new(CompletionState {
            all_items: vec![CompletionItem {
                label: "foo".to_string(),
                ..Default::default()
            }],
            filtered_indices: vec![0],
            lowercase_filter_keys: vec!["foo".to_string()],
            is_incomplete: false,
            selected: 0,
            scroll_offset: 0,
            triggered_by_char: false,
            doc_view: BufferView::default(),
            doc_focused: false,
            doc_keymap: NormalKeyParser::default(),
            pending_resolve_idx: Some(0),
            resolved_indices: HashSet::new(),
        }));
        let redraw = app
            .process_ui_event(UIEvent::LspRequestCancelled {
                token: resolve_token,
                kind: LspRequestKind::CompletionResolve,
            })
            .unwrap();
        assert_eq!(redraw, EventRedrawKind::Immediate);
        assert!(app.active_file().completion_resolve_started_at.is_none());
        match &app.active_file().completion {
            CompletionUiState::Open(state) => assert_eq!(state.pending_resolve_idx, None),
            _ => panic!("completion popup should remain open"),
        }
        assert!(app.active_file().lsp_status_message.is_none());

        // 3. CodeAction Pending -> Closed
        let ca_token = app.track_lsp_request(LspRequestKind::CodeAction);
        app.active_file_mut().code_actions = CodeActionUiState::Pending {
            version: 1,
            resolving: false,
        };
        let redraw = app
            .process_ui_event(UIEvent::LspRequestCancelled {
                token: ca_token,
                kind: LspRequestKind::CodeAction,
            })
            .unwrap();
        assert_eq!(redraw, EventRedrawKind::Immediate);
        assert!(matches!(
            app.active_file().code_actions,
            CodeActionUiState::Closed
        ));
        assert!(app.active_file().lsp_status_message.is_none());

        // 4. Formatting, Hover, Definition, ExecuteCommand clear pending tokens silently
        let fmt_token = app.track_lsp_request(LspRequestKind::Formatting);
        app.active_file_mut().formatting_pending_version = Some(1);
        app.process_ui_event(UIEvent::LspRequestCancelled {
            token: fmt_token,
            kind: LspRequestKind::Formatting,
        })
        .unwrap();
        assert_eq!(app.active_file().formatting_pending_version, None);
        assert!(
            !app.pending_lsp_requests
                .contains_key(&LspRequestKind::Formatting)
        );

        for kind in [
            LspRequestKind::Hover,
            LspRequestKind::Definition,
            LspRequestKind::ExecuteCommand,
        ] {
            let token = app.track_lsp_request(kind);
            app.process_ui_event(UIEvent::LspRequestCancelled { token, kind })
                .unwrap();
            assert!(!app.pending_lsp_requests.contains_key(&kind));
            assert!(app.active_file().lsp_status_message.is_none());
        }
    }

    #[test]
    fn stale_session_id_events_are_ignored_in_app() {
        let mut app = test_editor_app("fn main() {}\n", "stale_test.rs");
        let (active_id, _lsp_rx) = attach_dummy_lsp_session(&mut app);
        let stale_id = active_id + 99;
        let doc_uri = app.active_file().document_uri.clone().expect("doc uri");

        // Stale LspLogs
        app.process_ui_event(UIEvent::LspLogs {
            session_id: stale_id,
            message: "stale log".to_string(),
            severity: MessageType::Warning,
        })
        .unwrap();
        assert!(app.server_logs.is_empty());

        // Stale LspProgress
        app.process_ui_event(UIEvent::LspProgress {
            session_id: stale_id,
            token: ProgressToken::String("stale".to_string()),
            kind: LspProgressKind::Begin {
                title: "Stale".to_string(),
                message: None,
                percentage: None,
            },
        })
        .unwrap();
        assert!(app.lsp_progress.is_empty());

        // Stale LspShowMessageRequest
        app.process_ui_event(UIEvent::LspShowMessageRequest {
            session_id: stale_id,
            id: 1.into(),
            message: "stale prompt".to_string(),
            severity: MessageType::Info,
            actions: Some(vec![MessageActionItem::new(
                "OK".to_string(),
                HashMap::new(),
            )]),
        })
        .unwrap();
        assert!(app.show_message_request.is_none());

        // Stale LspDiagnostics
        let diag = Diagnostic {
            range: LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 2)),
            severity: Some(DiagnosticSeverity::Error),
            message: gen_lsp_types::Message::String("stale error".to_string()),
            ..Default::default()
        };
        app.process_ui_event(UIEvent::LspDiagnostics {
            session_id: stale_id,
            uri: doc_uri.clone(),
            version: None,
            diagnostics: vec![diag.clone()],
        })
        .unwrap();
        assert!(app.active_file().diagnostics.is_empty());

        // Matching active_id events ARE accepted
        app.process_ui_event(UIEvent::LspLogs {
            session_id: active_id,
            message: "active log".to_string(),
            severity: MessageType::Warning,
        })
        .unwrap();
        assert_eq!(app.server_logs.len(), 1);

        app.process_ui_event(UIEvent::LspProgress {
            session_id: active_id,
            token: ProgressToken::String("active".to_string()),
            kind: LspProgressKind::Begin {
                title: "Indexing".to_string(),
                message: None,
                percentage: Some(50),
            },
        })
        .unwrap();
        assert_eq!(app.lsp_progress.len(), 1);

        app.process_ui_event(UIEvent::LspDiagnostics {
            session_id: active_id,
            uri: doc_uri,
            version: None,
            diagnostics: vec![diag],
        })
        .unwrap();
        assert_eq!(app.active_file().diagnostics.len(), 1);
    }

    #[test]
    fn superseded_show_message_request_replies_null_to_previous() {
        let mut app = test_editor_app("fn main() {}\n", "msg_req.rs");
        let (session_id, lsp_rx) = attach_dummy_lsp_session(&mut app);
        // Drain didOpen notification
        while lsp_rx.try_recv().is_ok() {}

        app.process_ui_event(UIEvent::LspShowMessageRequest {
            session_id,
            id: 10.into(),
            message: "first".to_string(),
            severity: MessageType::Info,
            actions: Some(vec![MessageActionItem::new(
                "Yes".to_string(),
                HashMap::new(),
            )]),
        })
        .unwrap();
        assert_eq!(
            app.show_message_request.as_ref().map(|s| &s.id),
            Some(&RequestId::from(10))
        );

        app.process_ui_event(UIEvent::LspShowMessageRequest {
            session_id,
            id: 11.into(),
            message: "second".to_string(),
            severity: MessageType::Warning,
            actions: Some(vec![MessageActionItem::new(
                "Retry".to_string(),
                HashMap::new(),
            )]),
        })
        .unwrap();
        assert_eq!(
            app.show_message_request.as_ref().map(|s| &s.id),
            Some(&RequestId::from(11))
        );
        match lsp_rx
            .try_recv()
            .expect("null reply for superseded request")
        {
            ToLspMessage::Response(resp) => {
                assert_eq!(resp.id, RequestId::from(10));
                assert_eq!(resp.response_result.unwrap(), serde_json::Value::Null);
            }
            _ => panic!("expected null Response for superseded showMessageRequest"),
        }
    }

    #[test]
    fn lsp_definition_ignored_during_close_tab_confirm_and_exiting_mode() {
        let dir = std::env::temp_dir().join(format!(
            "tuixt_def_guard_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file_a = dir.join("a.rs");
        let file_b = dir.join("b.rs");
        std::fs::write(&file_a, "fn a() {}\n").unwrap();
        std::fs::write(&file_b, "fn b() {}\n").unwrap();

        let mut app = test_editor_app("fn a() {}\n", file_a.to_str().unwrap());
        let target_uri = path_to_uri(&file_b).unwrap();
        let loc = Location::new(
            target_uri,
            LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 2)),
        );

        app.close_tab_confirm = true;
        let token1 = app.track_lsp_request(LspRequestKind::Definition);
        app.process_ui_event(UIEvent::LspDefinition {
            token: token1,
            locations: vec![loc.clone()],
        })
        .unwrap();
        assert_eq!(app.documents.len(), 1);
        assert_eq!(app.active_document, 0);
        assert!(
            !app.pending_lsp_requests
                .contains_key(&LspRequestKind::Definition)
        );

        app.close_tab_confirm = false;
        app.active_document_mut().mode = Mode::Exiting;
        let token2 = app.track_lsp_request(LspRequestKind::Definition);
        app.process_ui_event(UIEvent::LspDefinition {
            token: token2,
            locations: vec![loc],
        })
        .unwrap();
        assert_eq!(app.documents.len(), 1);
        assert_eq!(app.active_document, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn paste_event_closes_completion_normalizes_cr_and_routes_to_prompts() {
        // 1. Insert mode: closes completion and normalizes \r and \r\n -> \n
        let mut app = test_editor_app("", "paste.rs");
        app.active_document_mut().mode = Mode::Insert;
        app.active_file_mut().completion = CompletionUiState::Pending {
            triggered_by_char: false,
        };
        app.process_ui_event(UIEvent::PasteEvent("line1\rline2\r\nline3".to_string()))
            .unwrap();
        assert!(matches!(
            app.active_file().completion,
            CompletionUiState::Closed
        ));
        let mut buf = String::new();
        app.active_buffer().tree().get_text(&mut buf);
        assert_eq!(buf, "line1\nline2\nline3");

        // 2. Blocked when close_tab_confirm or show_message_request is active
        app.close_tab_confirm = true;
        let redraw = app
            .process_ui_event(UIEvent::PasteEvent("blocked".to_string()))
            .unwrap();
        assert_eq!(redraw, EventRedrawKind::None);
        app.close_tab_confirm = false;
        app.show_message_request = Some(ShowMessageRequestState {
            id: 1.into(),
            message: "confirm".to_string(),
            actions: vec![MessageActionItem::new("OK".to_string(), HashMap::new())],
            selected: 0,
        });
        let redraw = app
            .process_ui_event(UIEvent::PasteEvent("blocked".to_string()))
            .unwrap();
        assert_eq!(redraw, EventRedrawKind::None);
        app.show_message_request = None;
        buf.clear();
        app.active_buffer().tree().get_text(&mut buf);
        assert_eq!(buf, "line1\nline2\nline3");

        // 3. Normal mode search input receives sanitized single-line paste
        app.active_document_mut().mode = Mode::Normal;
        app.active_document_mut().search_input = Some(SearchInput::new(true));
        app.process_ui_event(UIEvent::PasteEvent("find_me\r\n".to_string()))
            .unwrap();
        assert_eq!(
            app.active_document()
                .search_input
                .as_ref()
                .map(|s| s.query.as_str()),
            Some("find_me")
        );

        // 4. Init screen NewFile/OpenFile prompt receives sanitized single-line paste
        let (_tx, rx) = mpsc::channel();
        let mut init_app = App::new_init(80, 24, rx);
        init_app.init_screen.input_mode = Some(InitInputMode::OpenFile);
        init_app.init_screen.error = Some("previous error".to_string());
        init_app
            .process_ui_event(UIEvent::PasteEvent("/tmp/hello.rs\r\n".to_string()))
            .unwrap();
        assert_eq!(init_app.init_screen.input, "/tmp/hello.rs");
        assert!(init_app.init_screen.error.is_none());
    }

    #[test]
    fn input_closed_event_sets_exit_true() {
        let mut app = test_editor_app("hi\n", "exit.rs");
        assert!(!app.exit);
        let redraw = app.process_ui_event(UIEvent::InputClosed).unwrap();
        assert_eq!(redraw, EventRedrawKind::None);
        assert!(app.exit);
    }

    #[test]
    fn input_error_event_propagates_io_error() {
        let mut app = test_editor_app("hi\n", "io_err.rs");
        let err = app
            .process_ui_event(UIEvent::InputError(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "tty lost",
            )))
            .expect_err("InputError must propagate as Err");
        assert!(err.to_string().contains("tty lost"));
    }

    #[test]
    fn resize_event_with_open_explorer_adjusts_editor_width() {
        let mut app = test_editor_app("hello world\n", "resize_explorer.rs");
        app.explorer.open = true;
        let redraw = app
            .process_ui_event(UIEvent::ResizeEvent {
                width: 100,
                height: 30,
            })
            .unwrap();
        assert_eq!(redraw, EventRedrawKind::Immediate);
        assert_eq!(app.terminal_width, 100);
        assert_eq!(app.terminal_height, 30);
        let explorer_w = app.editor_explorer_width();
        assert_eq!(explorer_w, 33);
        let expected_w = (100 - explorer_w - app.editor_gutter_width()) as usize;
        assert_eq!(app.active_view().width, expected_w);
        assert_eq!(
            app.active_view().height,
            usize::from(30 - EDITOR_CHROME_ROWS)
        );
    }
}
