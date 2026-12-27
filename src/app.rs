use std::{
    borrow::Cow,
    cmp::{max, min},
    collections::{HashMap, HashSet, VecDeque},
    error::Error,
    fmt, io,
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::mpsc::{Receiver, RecvTimeoutError, Sender},
    time::Instant,
};

use crossterm::{
    cursor::SetCursorStyle,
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
    style::Color,
};
use tree_sitter::Point;
use unicode_segmentation::UnicodeSegmentation;
use unicode_truncate::UnicodeTruncateStr;
use url::Url;

use document::EditorDocument;
use explorer::FileExplorer;
use file_state::FileState;
use init_screen::InitScreenState;
use lsp_client::{CursorPlacement, DiagnosticDirection};
use tabs::OpenMode;

use crate::{
    buffer::{Buffer, BufferId},
    fs::{RealFs, WorkspaceFs},
    language::Language,
    lsp::{LspEvent, LspHandle, LspProgressKind, LspRequestKind, ToLspMessage, path_to_uri},
    scheduler::{DOC_LOADING_DELAY, EventRedrawKind, EventScheduler},
    surface::{FloatingPane, PaneKeyOutcome},
    syntax::SyntaxEdit,
    theme,
    view::{
        BufferView, HardLineInfo, LineType, Motion, NormalAction, NormalKeyParser, SearchInput,
        SearchInputOutcome, TopVisibleLine, Viewport,
    },
};

/// Minimum terminal width and height required to render the editor UI.
pub const MIN_TERMINAL_SIZE: u16 = 11;
/// Terminal rows reserved for editor chrome.
pub const EDITOR_CHROME_ROWS: u16 = 5;

const SPACES_POOL: &str = "                                                                                                                                                                                                                                                                ";

#[inline]
fn spaces(count: usize) -> Cow<'static, str> {
    if count <= SPACES_POOL.len() {
        Cow::Borrowed(&SPACES_POOL[..count])
    } else {
        Cow::Owned(" ".repeat(count))
    }
}

pub(super) fn explorer_width_for(total_width: u16, min_content_width: u16) -> u16 {
    let explorer_width = (total_width / 3)
        .clamp(20, 38)
        .min(total_width.saturating_sub(min_content_width));
    if explorer_width >= 14 {
        explorer_width
    } else {
        0
    }
}

type LspStarter = Box<dyn FnMut(Language, Option<&Path>, u64) -> LspHandle>;

struct ActiveLspSession {
    id: u64,
    language: Language,
    root_path: Option<PathBuf>,
    handle: LspHandle,
}

pub struct App {
    exit: bool,
    terminal_width: u16,
    terminal_height: u16,
    screen: Screen,
    documents: Vec<EditorDocument>,
    active_document: usize,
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
    fs: Box<dyn WorkspaceFs>,
    explorer: FileExplorer,
    init_screen: InitScreenState,
    close_tab_confirm: bool,
    last_cursor_style: Option<SetCursorStyle>,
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
    fn active_document(&self) -> &EditorDocument {
        &self.documents[self.active_document]
    }

    fn active_document_mut(&mut self) -> &mut EditorDocument {
        &mut self.documents[self.active_document]
    }

    fn active_buffer(&self) -> &Buffer {
        &self.active_document().buffer
    }

    fn active_buffer_mut(&mut self) -> &mut Buffer {
        &mut self.active_document_mut().buffer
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

    pub(super) fn focus_target(&self) -> FocusTarget {
        if self.close_tab_confirm {
            return FocusTarget::CloseTabConfirm;
        }
        if self.explorer.open {
            return FocusTarget::Explorer;
        }
        if self.screen == Screen::Init {
            return if self.init_screen.input_mode.is_some() {
                FocusTarget::InitInput
            } else {
                FocusTarget::InitMenu
            };
        }
        if self.show_message_request.is_some() {
            return FocusTarget::ShowMessageRequest;
        }
        if !self.documents.is_empty() {
            let doc = self.active_document();
            if doc.help_popup.is_some() {
                return FocusTarget::HelpPopup;
            }
            if matches!(doc.mode, Mode::Exiting) {
                return FocusTarget::ModeExiting;
            }
            if doc.hover_popup.is_some() {
                return FocusTarget::HoverPopup;
            }
            if matches!(doc.mode, Mode::Normal | Mode::Visual)
                && matches!(
                    doc.file.code_actions,
                    CodeActionUiState::Open(_) | CodeActionUiState::Pending { .. }
                )
            {
                return FocusTarget::CodeActions;
            }
            if matches!(doc.mode, Mode::Normal | Mode::Visual) && doc.search_input.is_some() {
                return FocusTarget::EditorSearch;
            }
            if matches!(doc.mode, Mode::Insert)
                && let CompletionUiState::Open(ref completion) = doc.file.completion
            {
                return if completion.doc_focused {
                    FocusTarget::CompletionDocs
                } else {
                    FocusTarget::CompletionList
                };
            }
        }
        FocusTarget::Editor
    }

    pub(super) fn desired_cursor_style(&self) -> SetCursorStyle {
        match self.focus_target() {
            FocusTarget::InitInput => SetCursorStyle::BlinkingBar,
            FocusTarget::Editor | FocusTarget::CompletionList
                if !self.documents.is_empty()
                    && matches!(self.active_document().mode, Mode::Insert) =>
            {
                SetCursorStyle::BlinkingBar
            }
            FocusTarget::CloseTabConfirm
            | FocusTarget::Explorer
            | FocusTarget::InitMenu
            | FocusTarget::ShowMessageRequest
            | FocusTarget::HelpPopup
            | FocusTarget::ModeExiting
            | FocusTarget::HoverPopup
            | FocusTarget::CodeActions
            | FocusTarget::EditorSearch
            | FocusTarget::CompletionDocs
            | FocusTarget::Editor
            | FocusTarget::CompletionList => SetCursorStyle::SteadyBlock,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FocusTarget {
    CloseTabConfirm,
    Explorer,
    InitInput,
    InitMenu,
    ShowMessageRequest,
    HelpPopup,
    ModeExiting,
    HoverPopup,
    CodeActions,
    EditorSearch,
    CompletionDocs,
    CompletionList,
    Editor,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct LeaderToggle {
    pending: bool,
}

impl LeaderToggle {
    pub(super) fn clear(&mut self) {
        self.pending = false;
    }

    /// Steps the `<Space>e` leader toggle state machine.
    /// Returns `Some(true)` when `<Space>e`/`<Space>E` triggers the toggle,
    /// `Some(false)` when the key was consumed without toggling, and `None`
    /// when the key should be handled normally by the caller.
    pub(super) fn step(&mut self, key: &KeyEvent) -> Option<bool> {
        if self.pending {
            self.pending = false;
            return Some(matches!(key.code, KeyCode::Char('e') | KeyCode::Char('E')));
        }
        if key.code == KeyCode::Char(' ')
            && !key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
        {
            self.pending = true;
            return Some(false);
        }
        None
    }
}

#[derive(Default)]
pub(super) struct EditorKeyParser {
    inner: NormalKeyParser,
    goto_count: Option<usize>,
}

impl EditorKeyParser {
    pub(super) fn clear(&mut self) {
        self.inner.clear();
        self.goto_count = None;
    }

    pub(super) fn has_pending_find(&self) -> bool {
        self.inner.has_pending_find()
    }

    pub(super) fn stash_goto_count(&mut self) {
        self.goto_count = self.inner.take_pending_count();
    }

    pub(super) fn take_goto_count(&mut self) -> Option<usize> {
        self.goto_count.take()
    }

    pub(super) fn feed(&mut self, key: &KeyEvent) -> NormalAction {
        self.inner.feed(key)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Screen {
    Init,
    Editor,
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
    doc_pane: FloatingPane,
    doc_focused: bool,
    doc_pane_gen: Option<u64>,
    pending_resolve_idx: Option<usize>,
    resolved_indices: HashSet<usize>,
}

fn default_completion_doc_pane() -> FloatingPane {
    FloatingPane::new_read_only("Docs", crate::text::ReadOnlyText::new(""), 40, 10, true)
}

impl CompletionState {
    fn ensure_filter_keys(&mut self) {
        if self.lowercase_filter_keys.len() != self.all_items.len() {
            self.lowercase_filter_keys = App::completion_filter_keys(&self.all_items);
        }
    }
}

struct DocLinesCache {
    raw: String,
    format: crate::render::DocFormat,
    text: Rc<crate::text::ReadOnlyText>,
}

impl App {
    fn with_screen(
        screen: Screen,
        documents: Vec<EditorDocument>,
        terminal_width: u16,
        terminal_height: u16,
        ui_event_rx: Receiver<UIEvent>,
    ) -> Self {
        Self {
            exit: false,
            terminal_width,
            terminal_height,
            screen,
            documents,
            active_document: 0,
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
            fs: Box::new(RealFs),
            explorer: FileExplorer::default(),
            init_screen: InitScreenState::default(),
            close_tab_confirm: false,
            last_cursor_style: None,
        }
    }

    /// runs the application's main loop until the user quits
    pub fn new(
        initial_content: &str,
        terminal_width: u16,
        terminal_height: u16,
        wrap: bool,
        file_path: String,
        ui_event_rx: Receiver<UIEvent>,
    ) -> Self {
        let buffer = Buffer::editable(file_path.clone(), initial_content);
        let line_count = buffer.tree().get_line_feed_count() + 1;
        let gutter_width = Self::gutter_width_for_line_count(line_count);
        let content_width = usize::from(terminal_width.saturating_sub(gutter_width)).max(1);
        let content_height = usize::from(terminal_height.saturating_sub(EDITOR_CHROME_ROWS)).max(1);
        let document = EditorDocument::new(
            buffer,
            initial_content,
            content_width,
            content_height,
            wrap,
            file_path,
        );
        Self::with_screen(
            Screen::Editor,
            vec![document],
            terminal_width,
            terminal_height,
            ui_event_rx,
        )
    }

    #[cfg(test)]
    pub(super) fn with_viewport(
        initial_content: &str,
        viewport_width: usize,
        viewport_height: usize,
        wrap: bool,
        file_path: String,
        ui_event_rx: Receiver<UIEvent>,
    ) -> Self {
        let line_count = initial_content.bytes().filter(|&b| b == b'\n').count() + 1;
        let gutter_width = Self::gutter_width_for_line_count(line_count);
        let terminal_width =
            u16::try_from(viewport_width.saturating_add(usize::from(gutter_width)))
                .unwrap_or(u16::MAX);
        let terminal_height =
            u16::try_from(viewport_height.saturating_add(usize::from(EDITOR_CHROME_ROWS)))
                .unwrap_or(u16::MAX);
        Self::new(
            initial_content,
            terminal_width,
            terminal_height,
            wrap,
            file_path,
            ui_event_rx,
        )
    }

    pub fn new_init(
        terminal_width: u16,
        terminal_height: u16,
        ui_event_rx: Receiver<UIEvent>,
    ) -> Self {
        Self::with_screen(
            Screen::Init,
            Vec::new(),
            terminal_width,
            terminal_height,
            ui_event_rx,
        )
    }

    pub fn set_fs(&mut self, fs: impl WorkspaceFs + 'static) {
        self.fs = Box::new(fs);
    }

    fn shutdown_all_lsp(&mut self) {
        if let Some(mut session) = self.lsp_session.take() {
            session.handle.shutdown();
        }
        for handle in self.stopping_lsp_threads.drain(..) {
            let _ = handle.join();
        }
    }

    pub fn set_lsp_starter(
        &mut self,
        starter: impl FnMut(Language, Option<&Path>, u64) -> LspHandle + 'static,
    ) {
        self.lsp_starter = Some(Box::new(starter));
        self.maybe_start_lsp();
    }

    pub fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<(), Box<dyn Error>> {
        if self.screen == Screen::Editor && !self.documents.is_empty() {
            self.active_document_mut()
                .refresh_content_for_current_visible_window();
        }
        let mut scheduler = EventScheduler::new(Instant::now());

        while !self.exit {
            if scheduler.should_draw(Instant::now()) {
                self.draw_synchronized(terminal)?;
                scheduler.mark_drawn(Instant::now());
            }
            let doc_deadline = self.pending_doc_loading_deadline();
            let log_deadline = self.pending_server_log_expiry();
            let wake_deadline = scheduler.next_deadline([doc_deadline, log_deadline]);
            let (redraw_kind, timed_out) = self.handle_events_with_deadline(wake_deadline)?;
            let now = Instant::now();
            if timed_out {
                scheduler.on_timeout(now, [doc_deadline, log_deadline]);
            }
            scheduler.on_events(redraw_kind, now);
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
            UIEvent::InputError(err) => {
                return Err(Box::new(err));
            }
            UIEvent::KeyPressEvent(key_event) => self.handle_key_event(key_event),
            UIEvent::PasteEvent(pasted_string) => match self.focus_target() {
                FocusTarget::InitInput => {
                    if !self.init_screen.handle_paste(&pasted_string) {
                        return Ok(EventRedrawKind::None);
                    }
                }
                FocusTarget::EditorSearch => {
                    let sanitized = sanitize_single_line_paste(&pasted_string);
                    if sanitized.is_empty() {
                        return Ok(EventRedrawKind::None);
                    }
                    if let Some(ref mut search_input) = self.active_document_mut().search_input {
                        search_input.query.push_str(&sanitized);
                    } else {
                        return Ok(EventRedrawKind::None);
                    }
                }
                FocusTarget::CompletionList | FocusTarget::Editor
                    if !self.documents.is_empty()
                        && matches!(self.active_document().mode, Mode::Insert) =>
                {
                    let normalized = normalize_pasted_multiline(&pasted_string);
                    if normalized.is_empty() {
                        return Ok(EventRedrawKind::None);
                    }
                    self.close_completion();
                    self.insert(self.active_view().cursor.index, &normalized);
                }
                FocusTarget::HelpPopup => {
                    let changed = self
                        .active_document_mut()
                        .help_popup
                        .as_mut()
                        .is_some_and(|pane| pane.handle_paste(&pasted_string));
                    if !changed {
                        return Ok(EventRedrawKind::None);
                    }
                }
                FocusTarget::HoverPopup => {
                    let changed = self
                        .active_document_mut()
                        .hover_popup
                        .as_mut()
                        .is_some_and(|pane| pane.handle_paste(&pasted_string));
                    if !changed {
                        return Ok(EventRedrawKind::None);
                    }
                }
                FocusTarget::CompletionDocs => {
                    let changed = match self.active_file_mut().completion {
                        CompletionUiState::Open(ref mut completion) => {
                            completion.doc_pane.handle_paste(&pasted_string)
                        }
                        _ => false,
                    };
                    if !changed {
                        return Ok(EventRedrawKind::None);
                    }
                }
                FocusTarget::CloseTabConfirm
                | FocusTarget::Explorer
                | FocusTarget::InitMenu
                | FocusTarget::ShowMessageRequest
                | FocusTarget::ModeExiting
                | FocusTarget::CodeActions
                | FocusTarget::CompletionList
                | FocusTarget::Editor => {
                    return Ok(EventRedrawKind::None);
                }
            },
            UIEvent::ResizeEvent { width, height } => {
                self.terminal_width = width;
                self.terminal_height = height;
                if self.screen == Screen::Editor && !self.documents.is_empty() {
                    self.sync_active_document_size();
                }
            }
            UIEvent::Lsp(lsp_event) => return Ok(self.process_lsp_event(lsp_event)),
        }
        Ok(EventRedrawKind::Immediate)
    }

    fn process_lsp_event(&mut self, event: LspEvent) -> EventRedrawKind {
        match event {
            LspEvent::Initialized {
                session_id,
                sender,
                server_capabilities,
                server_info,
            } => {
                if !self.is_active_lsp_session(session_id) {
                    return EventRedrawKind::None;
                }
                self.to_lsp_tx = Some(sender);
                self.server_capabilities = Some(*server_capabilities);
                self.server_info = server_info;
                self.lsp_did_open();
            }
            LspEvent::SetupFailed {
                session_id,
                message,
            } => {
                let is_active_session = self.is_active_lsp_session(session_id);
                if is_active_session {
                    self.stop_lsp();
                }
                self.push_server_log(ServerLog::new(message, MessageType::Error));
                return if self.logs_footer_shows_server_logs() {
                    EventRedrawKind::Throttled
                } else {
                    EventRedrawKind::None
                };
            }
            LspEvent::Log {
                session_id,
                message,
                severity,
            } => {
                if !self.is_active_lsp_session(session_id) {
                    return EventRedrawKind::None;
                }
                self.push_server_log(ServerLog::new(message, severity));
                return if self.logs_footer_shows_server_logs() {
                    EventRedrawKind::Throttled
                } else {
                    EventRedrawKind::None
                };
            }
            LspEvent::ShowMessageRequest {
                session_id,
                id,
                message,
                severity,
                actions,
            } => {
                if !self.is_active_lsp_session(session_id) {
                    return EventRedrawKind::None;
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
                    return EventRedrawKind::Immediate;
                }
                return if self.logs_footer_shows_server_logs() {
                    EventRedrawKind::Throttled
                } else {
                    EventRedrawKind::None
                };
            }
            LspEvent::Progress {
                session_id,
                token,
                kind,
            } => {
                if !self.is_active_lsp_session(session_id) {
                    return EventRedrawKind::None;
                }
                return if self.handle_lsp_progress(token, kind) {
                    EventRedrawKind::Throttled
                } else {
                    EventRedrawKind::None
                };
            }
            LspEvent::Diagnostics {
                session_id,
                uri,
                version,
                diagnostics,
            } => {
                if !self.is_active_lsp_session(session_id) {
                    return EventRedrawKind::None;
                }
                return if self.handle_lsp_diagnostics(uri, version, diagnostics) {
                    EventRedrawKind::Immediate
                } else {
                    EventRedrawKind::None
                };
            }
            LspEvent::Completions {
                token,
                items,
                is_incomplete,
            } => {
                return self.handle_lsp_completions_event(token, items, is_incomplete);
            }
            LspEvent::CompletionItemResolved { token, item } => {
                if !self.accept_lsp_response(LspRequestKind::CompletionResolve, token) {
                    return EventRedrawKind::None;
                }
                if self.documents.is_empty() || self.screen != Screen::Editor {
                    return EventRedrawKind::None;
                }
                return if self.handle_lsp_completion_item_resolved(*item) {
                    EventRedrawKind::Immediate
                } else {
                    EventRedrawKind::None
                };
            }
            LspEvent::CodeActions { token, actions } => {
                if !self.accept_lsp_response(LspRequestKind::CodeAction, token) {
                    return EventRedrawKind::None;
                }
                if self.documents.is_empty() || self.screen != Screen::Editor {
                    return EventRedrawKind::None;
                }
                self.handle_lsp_code_actions(actions);
            }
            LspEvent::CodeActionResolved { token, action } => {
                if !self.accept_lsp_response(LspRequestKind::CodeActionResolve, token) {
                    return EventRedrawKind::None;
                }
                if self.documents.is_empty() || self.screen != Screen::Editor {
                    return EventRedrawKind::None;
                }
                self.handle_lsp_code_action_resolved(*action);
            }
            LspEvent::FormattingEdits { token, edits } => {
                if !self.accept_lsp_response(LspRequestKind::Formatting, token) {
                    return EventRedrawKind::None;
                }
                if self.documents.is_empty() || self.screen != Screen::Editor {
                    return EventRedrawKind::None;
                }
                self.handle_lsp_formatting_edits(edits);
            }
            LspEvent::Definition { token, locations } => {
                if !self.accept_lsp_response(LspRequestKind::Definition, token) {
                    return EventRedrawKind::None;
                }
                if self.documents.is_empty()
                    || self.screen != Screen::Editor
                    || self.close_tab_confirm
                    || matches!(self.active_document().mode, Mode::Exiting)
                {
                    return EventRedrawKind::None;
                }
                self.handle_lsp_definition(locations);
            }
            LspEvent::Hover { token, hover } => {
                if !self.accept_lsp_response(LspRequestKind::Hover, token) {
                    return EventRedrawKind::None;
                }
                if self.documents.is_empty() || self.screen != Screen::Editor {
                    return EventRedrawKind::None;
                }
                self.handle_lsp_hover(hover);
            }
            LspEvent::RequestCancelled { token, kind } => {
                if !self.accept_lsp_response(kind, token) {
                    return EventRedrawKind::None;
                }
                if self.documents.is_empty() || self.screen != Screen::Editor {
                    return EventRedrawKind::None;
                }
                match kind {
                    LspRequestKind::Completion => {
                        if matches!(
                            self.active_file().completion,
                            CompletionUiState::Pending { .. }
                        ) {
                            self.close_completion();
                        }
                        return EventRedrawKind::None;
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
                        return if had_visible_loading {
                            EventRedrawKind::Immediate
                        } else {
                            EventRedrawKind::None
                        };
                    }
                    LspRequestKind::CodeAction | LspRequestKind::CodeActionResolve => {
                        let was_open =
                            !matches!(self.active_file().code_actions, CodeActionUiState::Closed);
                        self.active_file_mut().code_actions = CodeActionUiState::Closed;
                        return if was_open {
                            EventRedrawKind::Immediate
                        } else {
                            EventRedrawKind::None
                        };
                    }
                    LspRequestKind::Formatting => {
                        self.active_file_mut().formatting_pending_version = None;
                        return EventRedrawKind::None;
                    }
                    LspRequestKind::Definition
                    | LspRequestKind::Hover
                    | LspRequestKind::ExecuteCommand => {
                        return EventRedrawKind::None;
                    }
                }
            }
            LspEvent::RequestFailed {
                token,
                kind,
                message,
            } => {
                if !self.accept_lsp_response(kind, token) {
                    return EventRedrawKind::None;
                }
                if self.documents.is_empty() || self.screen != Screen::Editor {
                    return EventRedrawKind::None;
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
                        return if had_visible_loading {
                            EventRedrawKind::Immediate
                        } else {
                            EventRedrawKind::None
                        };
                    }
                    LspRequestKind::CodeAction | LspRequestKind::CodeActionResolve => {
                        self.active_file_mut().code_actions = CodeActionUiState::Closed;
                    }
                    LspRequestKind::Formatting => {
                        self.active_file_mut().formatting_pending_version = None;
                    }
                    LspRequestKind::Definition
                    | LspRequestKind::Hover
                    | LspRequestKind::ExecuteCommand => {}
                }
                self.set_lsp_status(message, MessageType::Error);
            }
        }
        EventRedrawKind::Immediate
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
                    doc_pane: open.doc_pane,
                    doc_focused: open.doc_focused,
                    doc_pane_gen: open.doc_pane_gen,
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
            let (doc_pane, doc_focused, doc_pane_gen, scroll_offset) = if same_selection {
                let max_visible = 10usize;
                let scroll_offset = if selected < prev.scroll_offset {
                    selected
                } else if selected >= prev.scroll_offset + max_visible {
                    selected + 1 - max_visible
                } else {
                    prev.scroll_offset
                };
                (
                    prev.doc_pane,
                    prev.doc_focused,
                    prev.doc_pane_gen,
                    scroll_offset,
                )
            } else {
                (default_completion_doc_pane(), false, None, 0)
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
                    doc_pane,
                    doc_focused,
                    doc_pane_gen,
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

struct PreviousCompletion {
    triggered_by_char: bool,
    selected_key: Option<CompletionItemKey>,
    selected: usize,
    scroll_offset: usize,
    doc_pane: FloatingPane,
    doc_focused: bool,
    doc_pane_gen: Option<u64>,
    resolved: HashMap<String, Vec<CompletionItem>>,
}

impl Default for PreviousCompletion {
    fn default() -> Self {
        Self {
            triggered_by_char: false,
            selected_key: None,
            selected: 0,
            scroll_offset: 0,
            doc_pane: default_completion_doc_pane(),
            doc_focused: false,
            doc_pane_gen: None,
            resolved: HashMap::new(),
        }
    }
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

struct UndoRedoState {
    top_visible_line: TopVisibleLine,
    index: usize,
    edit: SyntaxEdit,
}

#[derive(Debug)]
pub enum UIEvent {
    InputError(io::Error),
    KeyPressEvent(KeyEvent),
    PasteEvent(String),
    ResizeEvent { width: u16, height: u16 },
    Lsp(LspEvent),
}

fn file_path_to_uri(file_path: &str) -> Option<Uri> {
    if file_path.is_empty() {
        return None;
    }
    path_to_uri(Path::new(file_path))
}

mod buffer_view;
mod document;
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
    use super::init_screen::InitInputMode;
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    fn test_editor_app(content: &str, path: &str) -> App {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport(content, 80, 24, true, path.to_string(), rx);
        app.active_document_mut()
            .refresh_content_for_current_visible_window();
        app
    }

    fn attach_dummy_lsp_session(app: &mut App) -> (u64, mpsc::Receiver<ToLspMessage>) {
        app.set_lsp_starter(|_language, _root_path, session_id| LspHandle::noop(session_id));
        let session_id = app.lsp_session.as_ref().expect("session started").id;
        let (lsp_tx, lsp_rx) = mpsc::channel();
        app.process_ui_event(UIEvent::Lsp(LspEvent::Initialized {
            session_id,
            sender: lsp_tx,
            server_capabilities: Box::default(),
            server_info: None,
        }))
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
            .process_ui_event(UIEvent::Lsp(LspEvent::RequestCancelled {
                token: comp_token,
                kind: LspRequestKind::Completion,
            }))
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
            doc_pane: default_completion_doc_pane(),
            doc_focused: false,
            doc_pane_gen: None,
            pending_resolve_idx: Some(0),
            resolved_indices: HashSet::new(),
        }));
        let redraw = app
            .process_ui_event(UIEvent::Lsp(LspEvent::RequestCancelled {
                token: resolve_token,
                kind: LspRequestKind::CompletionResolve,
            }))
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
            .process_ui_event(UIEvent::Lsp(LspEvent::RequestCancelled {
                token: ca_token,
                kind: LspRequestKind::CodeAction,
            }))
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
        app.process_ui_event(UIEvent::Lsp(LspEvent::RequestCancelled {
            token: fmt_token,
            kind: LspRequestKind::Formatting,
        }))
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
            app.process_ui_event(UIEvent::Lsp(LspEvent::RequestCancelled { token, kind }))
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

        app.process_ui_event(UIEvent::Lsp(LspEvent::Log {
            session_id: stale_id,
            message: "stale log".to_string(),
            severity: MessageType::Warning,
        }))
        .unwrap();
        assert!(app.server_logs.is_empty());

        app.process_ui_event(UIEvent::Lsp(LspEvent::Progress {
            session_id: stale_id,
            token: ProgressToken::String("stale".to_string()),
            kind: LspProgressKind::Begin {
                title: "Stale".to_string(),
                message: None,
                percentage: None,
            },
        }))
        .unwrap();
        assert!(app.lsp_progress.is_empty());

        app.process_ui_event(UIEvent::Lsp(LspEvent::ShowMessageRequest {
            session_id: stale_id,
            id: 1.into(),
            message: "stale prompt".to_string(),
            severity: MessageType::Info,
            actions: Some(vec![MessageActionItem::new(
                "OK".to_string(),
                HashMap::new(),
            )]),
        }))
        .unwrap();
        assert!(app.show_message_request.is_none());

        let diag = Diagnostic {
            range: LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 2)),
            severity: Some(DiagnosticSeverity::Error),
            message: gen_lsp_types::Message::String("stale error".to_string()),
            ..Default::default()
        };
        app.process_ui_event(UIEvent::Lsp(LspEvent::Diagnostics {
            session_id: stale_id,
            uri: doc_uri.clone(),
            version: None,
            diagnostics: vec![diag.clone()],
        }))
        .unwrap();
        assert!(app.active_file().diagnostics.is_empty());

        app.process_ui_event(UIEvent::Lsp(LspEvent::Log {
            session_id: active_id,
            message: "active log".to_string(),
            severity: MessageType::Warning,
        }))
        .unwrap();
        assert_eq!(app.server_logs.len(), 1);

        app.process_ui_event(UIEvent::Lsp(LspEvent::Progress {
            session_id: active_id,
            token: ProgressToken::String("active".to_string()),
            kind: LspProgressKind::Begin {
                title: "Indexing".to_string(),
                message: None,
                percentage: Some(50),
            },
        }))
        .unwrap();
        assert_eq!(app.lsp_progress.len(), 1);

        app.process_ui_event(UIEvent::Lsp(LspEvent::Diagnostics {
            session_id: active_id,
            uri: doc_uri,
            version: None,
            diagnostics: vec![diag],
        }))
        .unwrap();
        assert_eq!(app.active_file().diagnostics.len(), 1);
    }

    #[test]
    fn superseded_show_message_request_replies_null_to_previous() {
        let mut app = test_editor_app("fn main() {}\n", "msg_req.rs");
        let (session_id, lsp_rx) = attach_dummy_lsp_session(&mut app);
        while lsp_rx.try_recv().is_ok() {}

        app.process_ui_event(UIEvent::Lsp(LspEvent::ShowMessageRequest {
            session_id,
            id: 10.into(),
            message: "first".to_string(),
            severity: MessageType::Info,
            actions: Some(vec![MessageActionItem::new(
                "Yes".to_string(),
                HashMap::new(),
            )]),
        }))
        .unwrap();
        assert_eq!(
            app.show_message_request.as_ref().map(|s| &s.id),
            Some(&RequestId::from(10))
        );

        app.process_ui_event(UIEvent::Lsp(LspEvent::ShowMessageRequest {
            session_id,
            id: 11.into(),
            message: "second".to_string(),
            severity: MessageType::Warning,
            actions: Some(vec![MessageActionItem::new(
                "Retry".to_string(),
                HashMap::new(),
            )]),
        }))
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
        app.process_ui_event(UIEvent::Lsp(LspEvent::Definition {
            token: token1,
            locations: vec![loc.clone()],
        }))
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
        app.process_ui_event(UIEvent::Lsp(LspEvent::Definition {
            token: token2,
            locations: vec![loc],
        }))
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
        init_app.init_screen.set_error("previous error".to_string());
        init_app
            .process_ui_event(UIEvent::PasteEvent("/tmp/hello.rs\r\n".to_string()))
            .unwrap();
        assert_eq!(init_app.init_screen.input(), "/tmp/hello.rs");
        assert!(init_app.init_screen.error().is_none());
    }

    #[test]
    fn app_new_derives_content_dimensions_from_raw_terminal_size() {
        let content = "hello\nworld\n";
        let (_tx, rx) = mpsc::channel();
        let app = App::new(content, 80, 24, true, "raw.rs".to_string(), rx);
        let expected_gutter = App::gutter_width_for_line_count(3);
        assert_eq!(app.terminal_width, 80);
        assert_eq!(app.terminal_height, 24);
        assert_eq!(
            app.active_view().height,
            usize::from(24 - EDITOR_CHROME_ROWS)
        );
        assert_eq!(app.active_view().width, usize::from(80 - expected_gutter));
    }

    #[test]
    fn with_viewport_uses_exact_width_for_thousand_plus_lines() {
        let content = "line\n".repeat(1200);
        let (_tx, rx) = mpsc::channel();
        let app = App::with_viewport(&content, 40, 20, false, "big.rs".to_string(), rx);
        assert_eq!(app.active_view().width, 40);
        assert_eq!(app.active_view().height, 20);
        assert!(app.editor_gutter_width() > EDITOR_CHROME_ROWS);
    }

    #[test]
    fn app_new_clamps_tiny_terminal_dimensions_to_at_least_one() {
        let (_tx, rx) = mpsc::channel();
        let app = App::new("hi\n", 1, 2, false, "tiny.rs".to_string(), rx);
        assert_eq!(app.terminal_width, 1);
        assert_eq!(app.terminal_height, 2);
        assert_eq!(app.active_view().width, 1);
        assert_eq!(app.active_view().height, 1);
    }

    #[test]
    fn disconnected_event_channel_returns_error_with_and_without_deadline() {
        let (tx, rx) = mpsc::channel();
        let mut app = App::new("hi\n", 80, 24, true, "exit.rs".to_string(), rx);
        drop(tx);

        assert!(app.handle_events_with_deadline(None).is_err());
        assert!(
            app.handle_events_with_deadline(Some(Instant::now() + Duration::from_secs(1)))
                .is_err()
        );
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

    #[test]
    fn paste_event_isolated_when_help_hover_or_code_actions_open() {
        let mut app = test_editor_app("abc", "paste_iso.rs");
        app.active_document_mut().mode = Mode::Normal;
        app.active_document_mut().search_input = Some(SearchInput {
            forward: true,
            query: "orig".to_string(),
        });

        let assert_unchanged = |app: &App| {
            let mut text = String::new();
            app.active_buffer().tree().get_text(&mut text);
            assert_eq!(text, "abc");
            assert_eq!(
                app.active_document()
                    .search_input
                    .as_ref()
                    .map(|s| s.query.as_str()),
                Some("orig")
            );
        };

        // 1. CodeActions blocks paste without corrupting buffer or hidden search_input.
        app.active_file_mut().code_actions = CodeActionUiState::Pending {
            version: 0,
            resolving: false,
        };
        assert_eq!(
            app.process_ui_event(UIEvent::PasteEvent("BOOM".to_string()))
                .unwrap(),
            EventRedrawKind::None
        );
        assert_unchanged(&app);
        app.active_file_mut().code_actions = CodeActionUiState::Closed;

        // 2. Idle HoverPopup ignores paste; active HoverPopup search prompt accepts sanitized paste.
        app.active_document_mut().hover_popup = Some(FloatingPane::new_read_only(
            "Docs",
            crate::text::ReadOnlyText::new("hover body"),
            20,
            5,
            true,
        ));
        assert_eq!(
            app.process_ui_event(UIEvent::PasteEvent("BOOM".to_string()))
                .unwrap(),
            EventRedrawKind::None
        );
        assert_unchanged(&app);
        app.handle_key_event(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        assert_eq!(
            app.process_ui_event(UIEvent::PasteEvent("body\r\n".to_string()))
                .unwrap(),
            EventRedrawKind::Immediate
        );
        assert_eq!(
            app.active_document()
                .hover_popup
                .as_ref()
                .and_then(FloatingPane::search_prompt),
            Some(("body", true))
        );
        assert_unchanged(&app);
        app.active_document_mut().hover_popup = None;

        // 3. Idle HelpPopup ignores paste; active HelpPopup search prompt accepts sanitized paste.
        app.active_document_mut().help_popup = Some(FloatingPane::new_read_only(
            "Help",
            crate::text::ReadOnlyText::new("help body"),
            20,
            5,
            true,
        ));
        assert_eq!(
            app.process_ui_event(UIEvent::PasteEvent("BOOM".to_string()))
                .unwrap(),
            EventRedrawKind::None
        );
        assert_unchanged(&app);
        app.handle_key_event(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        assert_eq!(
            app.process_ui_event(UIEvent::PasteEvent("help\t".to_string()))
                .unwrap(),
            EventRedrawKind::Immediate
        );
        assert_eq!(
            app.active_document()
                .help_popup
                .as_ref()
                .and_then(FloatingPane::search_prompt),
            Some(("help", true))
        );
        assert_unchanged(&app);
        app.active_document_mut().help_popup = None;

        // 4. CompletionDocs ignores paste when search is inactive and updates search when active.
        app.active_document_mut().search_input = None;
        app.active_document_mut().mode = Mode::Insert;
        app.active_file_mut().completion = CompletionUiState::Open(Box::new(CompletionState {
            all_items: vec![CompletionItem {
                label: "alpha".to_string(),
                ..Default::default()
            }],
            filtered_indices: vec![0],
            lowercase_filter_keys: vec!["alpha".to_string()],
            is_incomplete: false,
            selected: 0,
            scroll_offset: 0,
            triggered_by_char: false,
            doc_pane: FloatingPane::new_read_only(
                "Docs",
                crate::text::ReadOnlyText::new("completion doc body"),
                20,
                5,
                true,
            ),
            doc_focused: true,
            doc_pane_gen: None,
            pending_resolve_idx: None,
            resolved_indices: HashSet::new(),
        }));
        assert_eq!(
            app.process_ui_event(UIEvent::PasteEvent("BOOM".to_string()))
                .unwrap(),
            EventRedrawKind::None
        );
        app.handle_key_event(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        assert_eq!(
            app.process_ui_event(UIEvent::PasteEvent("doc\r\n".to_string()))
                .unwrap(),
            EventRedrawKind::Immediate
        );
        let CompletionUiState::Open(ref completion) = app.active_file().completion else {
            panic!("completion should remain open");
        };
        assert_eq!(completion.doc_pane.search_prompt(), Some(("doc", true)));
        let mut text = String::new();
        app.active_buffer().tree().get_text(&mut text);
        assert_eq!(text, "abc");
    }

    #[test]
    fn desired_cursor_style_follows_focus_target_precedence() {
        let (_tx, rx) = mpsc::channel();
        let mut init_app = App::new_init(80, 24, rx);
        assert_eq!(init_app.focus_target(), FocusTarget::InitMenu);
        assert_eq!(init_app.desired_cursor_style(), SetCursorStyle::SteadyBlock);
        init_app.init_screen.input_mode = Some(InitInputMode::OpenFile);
        assert_eq!(init_app.focus_target(), FocusTarget::InitInput);
        assert_eq!(init_app.desired_cursor_style(), SetCursorStyle::BlinkingBar);
        init_app.explorer.open = true;
        assert_eq!(init_app.focus_target(), FocusTarget::Explorer);
        assert_eq!(init_app.desired_cursor_style(), SetCursorStyle::SteadyBlock);

        let mut app = test_editor_app("hello\n", "cursor.rs");
        assert_eq!(app.focus_target(), FocusTarget::Editor);
        assert_eq!(app.desired_cursor_style(), SetCursorStyle::SteadyBlock);

        app.active_document_mut().mode = Mode::Visual;
        assert_eq!(app.desired_cursor_style(), SetCursorStyle::SteadyBlock);

        app.active_document_mut().mode = Mode::Insert;
        assert_eq!(app.desired_cursor_style(), SetCursorStyle::BlinkingBar);

        app.active_file_mut().completion = CompletionUiState::Open(Box::new(CompletionState {
            all_items: vec![CompletionItem {
                label: "alpha".to_string(),
                ..Default::default()
            }],
            filtered_indices: vec![0],
            lowercase_filter_keys: vec!["alpha".to_string()],
            is_incomplete: false,
            selected: 0,
            scroll_offset: 0,
            triggered_by_char: false,
            doc_pane: default_completion_doc_pane(),
            doc_focused: false,
            doc_pane_gen: None,
            pending_resolve_idx: None,
            resolved_indices: HashSet::new(),
        }));
        assert_eq!(app.focus_target(), FocusTarget::CompletionList);
        assert_eq!(app.desired_cursor_style(), SetCursorStyle::BlinkingBar);

        if let CompletionUiState::Open(ref mut c) = app.active_file_mut().completion {
            c.doc_focused = true;
        }
        assert_eq!(app.focus_target(), FocusTarget::CompletionDocs);
        assert_eq!(app.desired_cursor_style(), SetCursorStyle::SteadyBlock);

        app.active_document_mut().hover_popup = Some(default_completion_doc_pane());
        assert_eq!(app.focus_target(), FocusTarget::HoverPopup);
        assert_eq!(app.desired_cursor_style(), SetCursorStyle::SteadyBlock);

        app.active_document_mut().help_popup = Some(default_completion_doc_pane());
        assert_eq!(app.focus_target(), FocusTarget::HelpPopup);
        assert_eq!(app.desired_cursor_style(), SetCursorStyle::SteadyBlock);

        app.show_message_request = Some(ShowMessageRequestState {
            id: 1.into(),
            message: "msg".to_string(),
            actions: vec![],
            selected: 0,
        });
        assert_eq!(app.focus_target(), FocusTarget::ShowMessageRequest);
        assert_eq!(init_app.desired_cursor_style(), SetCursorStyle::SteadyBlock);
        assert_eq!(app.desired_cursor_style(), SetCursorStyle::SteadyBlock);

        app.explorer.open = true;
        assert_eq!(app.focus_target(), FocusTarget::Explorer);
        assert_eq!(app.desired_cursor_style(), SetCursorStyle::SteadyBlock);

        app.close_tab_confirm = true;
        assert_eq!(app.focus_target(), FocusTarget::CloseTabConfirm);
        assert_eq!(app.desired_cursor_style(), SetCursorStyle::SteadyBlock);
    }
}
