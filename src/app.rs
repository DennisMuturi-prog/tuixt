use std::{
    cell::RefCell,
    cmp::{max, min},
    collections::{HashMap, HashSet, VecDeque},
    error::Error,
    io,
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

pub struct Document {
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
    explorer: FileExplorer,
    init_screen: InitScreenState,
    close_tab_confirm: bool,
}

impl App {
    pub(super) fn active_document(&self) -> &Document {
        &self.documents[self.active_document]
    }

    pub(super) fn active_document_mut(&mut self) -> &mut Document {
        &mut self.documents[self.active_document]
    }

    pub(super) fn active_buffer(&self) -> &crate::buffer::Buffer {
        let id = self.active_document().buffer_id;
        self.buffers.get(id).expect("active tab has a buffer")
    }

    pub(super) fn active_buffer_mut(&mut self) -> &mut crate::buffer::Buffer {
        let id = self.active_document().buffer_id;
        self.buffers.get_mut(id).expect("active tab has a buffer")
    }

    pub(super) fn active_view(&self) -> &BufferView {
        &self.active_document().view
    }

    pub(super) fn active_view_mut(&mut self) -> &mut BufferView {
        &mut self.active_document_mut().view
    }

    pub(super) fn active_viewport(&self) -> &Viewport {
        &self.active_document().viewport
    }

    pub(super) fn active_viewport_mut(&mut self) -> &mut Viewport {
        &mut self.active_document_mut().viewport
    }

    pub(in crate::app) fn active_file(&self) -> &FileState {
        &self.active_document().file
    }

    pub(in crate::app) fn active_file_mut(&mut self) -> &mut FileState {
        &mut self.active_document_mut().file
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Screen {
    Init,
    Editor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InitInputMode {
    NewFile,
    OpenFile,
}

#[derive(Default)]
pub(super) struct InitScreenState {
    selected: usize,
    input_mode: Option<InitInputMode>,
    input: String,
    error: Option<String>,
    pending_leader: bool,
}

pub(super) struct ExplorerRow {
    pub path: PathBuf,
    pub name: String,
    pub depth: usize,
    pub is_dir: bool,
    pub expanded: bool,
}

pub(super) struct FileExplorer {
    pub open: bool,
    pub root: PathBuf,
    pub rows: Vec<ExplorerRow>,
    pub selected: usize,
    pub expanded: std::collections::HashSet<PathBuf>,
    pub error: Option<String>,
    pub pending_leader: bool,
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
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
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
    #[allow(clippy::too_many_arguments)]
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
        let terminal_width = (window_width + 5) as u16;
        let terminal_height = (window_height + 5) as u16;
        let line_count = buffers
            .get(buffer_id)
            .expect("just inserted buffer")
            .tree()
            .get_line_feed_count()
            + 1;
        let gutter_width = Self::gutter_width_for_line_count(line_count);
        let content_width = terminal_width.saturating_sub(gutter_width).max(1) as usize;
        let document = Document::new(
            buffer_id,
            buffers.get(buffer_id).unwrap().text(),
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
            explorer: FileExplorer::default(),
            init_screen: InitScreenState::default(),
            close_tab_confirm: false,
        }
    }

    pub fn set_lsp_starter(&mut self, starter: LspStarter) {
        self.lsp_starter = Some(starter);
        self.maybe_start_lsp();
    }

    pub fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<(), Box<dyn Error>> {
        if self.screen == Screen::Editor && !self.documents.is_empty() {
            if self.active_view().wrap {
                self.compute_line_starts_with_wrap();
            } else {
                self.compute_line_starts_with_no_wrap();
            }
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

    fn process_ui_event(&mut self, event: UIEvent) -> Result<EventRedrawKind, Box<dyn Error>> {
        match event {
            UIEvent::KeyPressEvent(key_event) => self.handle_key_event(key_event)?,
            UIEvent::PasteEvent(pasted_string) => {
                if self.screen == Screen::Editor
                    && !self.documents.is_empty()
                    && !self.explorer.open
                    && matches!(self.active_document().mode, Mode::Insert)
                {
                    self.insert(self.active_view().cursor.index, &pasted_string);
                } else {
                    return Ok(EventRedrawKind::None);
                }
            }
            UIEvent::ResizeEvent { width, height } => {
                self.terminal_width = width;
                self.terminal_height = height;
                if self.screen == Screen::Editor && !self.documents.is_empty() {
                    self.handle_resize(width, height);
                }
            }
            UIEvent::LspInitialized {
                session_id,
                sender,
                server_capabilities,
                server_info,
            } => {
                if self
                    .lsp_session
                    .as_ref()
                    .is_none_or(|session| session.id != session_id)
                {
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
                let is_active_session = self
                    .lsp_session
                    .as_ref()
                    .is_some_and(|session| session.id == session_id);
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
            UIEvent::LspLogs { message, severity } => {
                self.push_server_log(ServerLog::new(message, severity));
                return Ok(if self.logs_footer_shows_server_logs() {
                    EventRedrawKind::Throttled
                } else {
                    EventRedrawKind::None
                });
            }
            UIEvent::LspShowMessageRequest {
                id,
                message,
                severity,
                actions,
            } => {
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
            UIEvent::LspProgress { token, kind } => {
                return Ok(if self.handle_lsp_progress(token, kind) {
                    EventRedrawKind::Throttled
                } else {
                    EventRedrawKind::None
                });
            }
            UIEvent::LspDiagnostics {
                uri,
                version,
                diagnostics,
            } => {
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
                if !self.accept_lsp_response(LspRequestKind::Completion, token) {
                    return Ok(EventRedrawKind::None);
                }
                if self.documents.is_empty() || self.screen != Screen::Editor {
                    return Ok(EventRedrawKind::None);
                }
                if !matches!(self.active_document().mode, Mode::Insert)
                    || matches!(self.active_file().completion, CompletionUiState::Closed)
                {
                    return Ok(EventRedrawKind::None);
                }
                let old_state = std::mem::replace(
                    &mut self.active_file_mut().completion,
                    CompletionUiState::Closed,
                );
                let (
                    triggered_by_char,
                    prev_selected_key,
                    prev_selected,
                    prev_scroll_offset,
                    prev_doc_view,
                    prev_doc_focused,
                    prev_doc_keymap,
                    prev_resolved,
                ) = match old_state {
                    CompletionUiState::Pending { triggered_by_char } => (
                        triggered_by_char,
                        None,
                        0,
                        0,
                        BufferView::default(),
                        false,
                        NormalKeyParser::default(),
                        HashMap::new(),
                    ),
                    CompletionUiState::Open(prev) => {
                        let selected_key = prev
                            .filtered_indices
                            .get(prev.selected)
                            .and_then(|&idx| prev.all_items.get(idx))
                            .map(|item| (item.label.clone(), item.kind, item.data.clone()));
                        let mut resolved_map: HashMap<String, Vec<CompletionItem>> = HashMap::new();
                        for (idx, item) in prev.all_items.into_iter().enumerate() {
                            if prev.resolved_indices.contains(&idx) {
                                resolved_map
                                    .entry(item.label.clone())
                                    .or_default()
                                    .push(item);
                            }
                        }
                        (
                            prev.triggered_by_char,
                            selected_key,
                            prev.selected,
                            prev.scroll_offset,
                            prev.doc_view,
                            prev.doc_focused,
                            prev.doc_keymap,
                            resolved_map,
                        )
                    }
                    CompletionUiState::Closed => (
                        false,
                        None,
                        0,
                        0,
                        BufferView::default(),
                        false,
                        NormalKeyParser::default(),
                        HashMap::new(),
                    ),
                };
                let mut items = items;
                let mut resolved_indices = HashSet::new();
                if !prev_resolved.is_empty() {
                    for (idx, item) in items.iter_mut().enumerate() {
                        if let Some(candidates) = prev_resolved.get(&item.label)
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
                                item.additional_text_edits =
                                    prev_item.additional_text_edits.clone();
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
                    let selected = prev_selected_key
                        .as_ref()
                        .and_then(|key| {
                            filtered_indices.iter().position(|&idx| {
                                items.get(idx).is_some_and(|item| {
                                    item.label == key.0 && item.kind == key.1 && item.data == key.2
                                })
                            })
                        })
                        .unwrap_or(0);
                    let (doc_view, doc_focused, doc_keymap, scroll_offset) = if selected
                        == prev_selected
                        || prev_selected_key.as_ref().is_some_and(|key| {
                            filtered_indices
                                .get(selected)
                                .and_then(|&idx| items.get(idx))
                                .is_some_and(|item| {
                                    item.label == key.0 && item.kind == key.1 && item.data == key.2
                                })
                        }) {
                        let max_visible = 10usize;
                        let scroll_offset = if selected < prev_scroll_offset {
                            selected
                        } else if selected >= prev_scroll_offset + max_visible {
                            selected + 1 - max_visible
                        } else {
                            prev_scroll_offset
                        };
                        (
                            prev_doc_view,
                            prev_doc_focused,
                            prev_doc_keymap,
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
                            triggered_by_char,
                            doc_view,
                            doc_focused,
                            doc_keymap,
                            pending_resolve_idx: None,
                            resolved_indices,
                        }));
                    self.request_resolve_selected_completion();
                }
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
                if self.documents.is_empty() || self.screen != Screen::Editor {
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
}

fn get_new_top_line(
    top_line_old: i32,
    window_height: i32,
    cursor_line_new: i32,
    scroll_off: i32,
) -> usize {
    let min_top = cursor_line_new - window_height + 1 + scroll_off;
    let max_top = cursor_line_new - scroll_off;
    let top_line_new = max(min_top, min(top_line_old, max_top));
    (max(0, top_line_new)) as usize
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

pub enum UIEvent {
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
        message: String,
        severity: MessageType,
    },
    LspShowMessageRequest {
        id: RequestId,
        message: String,
        severity: MessageType,
        actions: Option<Vec<MessageActionItem>>,
    },
    LspProgress {
        token: ProgressToken,
        kind: LspProgressKind,
    },
    LspDiagnostics {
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
