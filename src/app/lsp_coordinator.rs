use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::mpsc::Sender,
    thread::JoinHandle,
    time::Instant,
};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use gen_lsp_types::{
    CodeAction, CodeActionProvider, CodeActionResponse, CompletionItem, DefinitionProvider,
    Diagnostic, DocumentFormattingProvider, Hover, HoverProvider, Location, MessageActionItem,
    MessageType, ProgressToken, Save, ServerCapabilities, ServerInfo, TextDocumentSync,
    TextDocumentSyncKind, TextEdit, Uri,
};
use lsp_server::{Notification, RequestId, Response};

use super::completion::CompletionSession;
use crate::{
    buffer::BufferId,
    fs::WorkspaceFs,
    language::Language,
    lsp::{LspEvent, LspHandle, LspProgressKind, LspRequestKind, ToLspMessage},
    scheduler::SERVER_LOG_TTL,
};

const MAX_SERVER_LOGS: usize = 100;

type LspStarter = Box<dyn FnMut(Language, Option<&Path>, u64) -> LspHandle>;

struct StartingSession {
    id: u64,
    language: Language,
    root_path: Option<PathBuf>,
    handle: LspHandle,
}

impl StartingSession {
    fn into_ready(
        self,
        tx: Sender<ToLspMessage>,
        capabilities: ServerCapabilities,
        server_info: Option<ServerInfo>,
    ) -> ReadySession {
        ReadySession {
            meta: self,
            tx,
            capabilities,
            server_info,
            pending_requests: HashMap::new(),
            progress: Vec::new(),
            show_message_request: None,
        }
    }
}

struct ReadySession {
    meta: StartingSession,
    tx: Sender<ToLspMessage>,
    capabilities: ServerCapabilities,
    server_info: Option<ServerInfo>,
    pending_requests: HashMap<LspRequestKind, u64>,
    progress: Vec<LspProgressItem>,
    show_message_request: Option<ShowMessageRequestState>,
}

impl ReadySession {
    fn document_sync_kind(&self) -> TextDocumentSyncKind {
        match self.capabilities.text_document_sync.as_ref() {
            Some(TextDocumentSync::Kind(kind)) => *kind,
            Some(TextDocumentSync::Options(opts)) => {
                opts.change.unwrap_or(TextDocumentSyncKind::None)
            }
            None => TextDocumentSyncKind::Incremental,
        }
    }

    fn save_notification_mode(&self) -> SaveNotificationMode {
        match self.capabilities.text_document_sync.as_ref() {
            Some(TextDocumentSync::Kind(TextDocumentSyncKind::None)) => SaveNotificationMode::Skip,
            Some(TextDocumentSync::Options(opts)) => match opts.save.as_ref() {
                Some(Save::Bool(false)) => SaveNotificationMode::Skip,
                Some(Save::Bool(true)) => SaveNotificationMode::WithoutText,
                Some(Save::SaveOptions(save_opts)) => {
                    if save_opts.include_text == Some(true) {
                        SaveNotificationMode::IncludeText
                    } else {
                        SaveNotificationMode::WithoutText
                    }
                }
                None => {
                    if opts.change == Some(TextDocumentSyncKind::None) {
                        SaveNotificationMode::Skip
                    } else {
                        SaveNotificationMode::WithoutText
                    }
                }
            },
            Some(TextDocumentSync::Kind(_)) | None => SaveNotificationMode::WithoutText,
        }
    }

    fn is_completion_trigger_char(&self, ch: char) -> bool {
        let server_triggers = self
            .capabilities
            .completion_provider
            .as_ref()
            .and_then(|provider| provider.trigger_characters.as_deref());
        CompletionSession::is_trigger_char(ch, server_triggers)
    }

    fn completion_resolve_supported(&self) -> bool {
        self.capabilities
            .completion_provider
            .as_ref()
            .and_then(|provider| provider.resolve_provider)
            .unwrap_or(false)
    }

    fn check_capability(&self, capability: LspCapability) -> Result<(), &'static str> {
        let caps = &self.capabilities;
        let (supported, err_msg) = match capability {
            LspCapability::CodeAction => (
                !matches!(
                    caps.code_action_provider,
                    None | Some(CodeActionProvider::Bool(false))
                ),
                "Code actions not supported by server",
            ),
            LspCapability::Formatting => (
                !matches!(
                    caps.document_formatting_provider,
                    None | Some(DocumentFormattingProvider::Bool(false))
                ),
                "Formatting not supported by server",
            ),
            LspCapability::Definition => (
                !matches!(
                    caps.definition_provider,
                    None | Some(DefinitionProvider::Bool(false))
                ),
                "Definition not supported by server",
            ),
            LspCapability::Hover => (
                !matches!(caps.hover_provider, None | Some(HoverProvider::Bool(false))),
                "Documentation not supported by server",
            ),
        };
        if supported { Ok(()) } else { Err(err_msg) }
    }

    fn send_notification(&self, method: &str, params: serde_json::Value) -> bool {
        self.tx
            .send(ToLspMessage::Notification(Notification {
                method: method.to_string(),
                params,
            }))
            .is_ok()
    }

    fn send_request(
        &mut self,
        method: &str,
        params: serde_json::Value,
        kind: LspRequestKind,
        token: u64,
    ) -> bool {
        self.pending_requests.insert(kind, token);
        let sent = self
            .tx
            .send(ToLspMessage::Request {
                method: method.to_string(),
                params,
                kind,
                token,
            })
            .is_ok();
        if !sent {
            self.pending_requests.remove(&kind);
        }
        sent
    }

    fn accept_response(&mut self, kind: LspRequestKind, token: u64) -> bool {
        if let std::collections::hash_map::Entry::Occupied(entry) =
            self.pending_requests.entry(kind)
            && *entry.get() == token
        {
            entry.remove();
            true
        } else {
            false
        }
    }

    fn cancel(&mut self, kind: LspRequestKind) -> bool {
        let was_pending = self.pending_requests.remove(&kind).is_some();
        if was_pending {
            let _ = self.tx.send(ToLspMessage::Cancel(kind));
        }
        was_pending
    }

    fn cancel_unconditionally(&mut self, kind: LspRequestKind) {
        self.pending_requests.remove(&kind);
        let _ = self.tx.send(ToLspMessage::Cancel(kind));
    }

    fn handle_show_message_request_key(&mut self, key: KeyEvent) {
        let Some(mut request) = self.show_message_request.take() else {
            return;
        };
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let mut respond: Option<MessageResponse> = None;
        match key.code {
            KeyCode::Esc => respond = Some(MessageResponse::Dismiss),
            KeyCode::Char('q') if plain => respond = Some(MessageResponse::Dismiss),
            KeyCode::Up | KeyCode::Char('k')
                if !request.actions.is_empty() && (matches!(key.code, KeyCode::Up) || plain) =>
            {
                request.selected = if request.selected == 0 {
                    request.actions.len() - 1
                } else {
                    request.selected - 1
                };
            }
            KeyCode::Down | KeyCode::Char('j')
                if !request.actions.is_empty() && (matches!(key.code, KeyCode::Down) || plain) =>
            {
                request.selected = (request.selected + 1) % request.actions.len();
            }
            KeyCode::Enter => {
                respond = if request.selected < request.actions.len() {
                    Some(MessageResponse::Select(request.selected))
                } else {
                    Some(MessageResponse::Dismiss)
                };
            }
            KeyCode::Char(ch) if plain && ch.is_ascii_digit() => {
                if let Some(idx) = ch.to_digit(10).and_then(|d| usize::try_from(d).ok())
                    && idx > 0
                    && idx <= request.actions.len()
                {
                    respond = Some(MessageResponse::Select(idx - 1));
                }
            }
            _ => {}
        }
        match respond {
            Some(response) => {
                let value = match response {
                    MessageResponse::Dismiss => serde_json::Value::Null,
                    MessageResponse::Select(idx) => {
                        let item = request.actions.swap_remove(idx);
                        serde_json::to_value(&item).unwrap_or(serde_json::Value::Null)
                    }
                };
                let _ = self
                    .tx
                    .send(ToLspMessage::Response(Response::new_ok(request.id, value)));
            }
            None => {
                self.show_message_request = Some(request);
            }
        }
    }

    fn update_progress(&mut self, token: ProgressToken, kind: LspProgressKind) -> bool {
        match kind {
            LspProgressKind::Begin {
                title,
                message,
                percentage,
            } => {
                if let Some(existing) = self.progress.iter_mut().find(|p| p.token == token) {
                    let changed = existing.title != title
                        || existing.message != message
                        || existing.percentage != percentage;
                    existing.title = title;
                    existing.message = message;
                    existing.percentage = percentage;
                    changed
                } else {
                    self.progress.push(LspProgressItem {
                        token,
                        title,
                        message,
                        percentage,
                    });
                    true
                }
            }
            LspProgressKind::Report {
                message,
                percentage,
            } => {
                if let Some(existing) = self.progress.iter_mut().find(|p| p.token == token) {
                    let mut changed = false;
                    if message.is_some() && existing.message != message {
                        existing.message = message;
                        changed = true;
                    }
                    if percentage.is_some() && existing.percentage != percentage {
                        existing.percentage = percentage;
                        changed = true;
                    }
                    changed
                } else {
                    false
                }
            }
            LspProgressKind::End { message: _ } => {
                let before = self.progress.len();
                self.progress.retain(|p| p.token != token);
                self.progress.len() != before
            }
        }
    }
}

#[derive(Default)]
enum LspSessionState {
    #[default]
    Idle,
    Starting(StartingSession),
    Ready(Box<ReadySession>),
}

impl LspSessionState {
    fn meta(&self) -> Option<&StartingSession> {
        match self {
            Self::Idle => None,
            Self::Starting(s) => Some(s),
            Self::Ready(r) => Some(&r.meta),
        }
    }

    fn as_ready(&self) -> Option<&ReadySession> {
        match self {
            Self::Ready(r) => Some(r),
            Self::Idle | Self::Starting(_) => None,
        }
    }

    fn as_ready_mut(&mut self) -> Option<&mut ReadySession> {
        match self {
            Self::Ready(r) => Some(r),
            Self::Idle | Self::Starting(_) => None,
        }
    }

    fn take_handle(&mut self) -> Option<LspHandle> {
        match std::mem::take(self) {
            Self::Idle => None,
            Self::Starting(s) => Some(s.handle),
            Self::Ready(r) => Some(r.meta.handle),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MessageResponse {
    Dismiss,
    Select(usize),
}

pub(super) struct ShowMessageRequestState {
    id: RequestId,
    message: String,
    actions: Vec<MessageActionItem>,
    selected: usize,
}

impl ShowMessageRequestState {
    #[must_use]
    pub(super) fn message(&self) -> &str {
        &self.message
    }

    #[must_use]
    pub(super) fn actions(&self) -> &[MessageActionItem] {
        &self.actions
    }

    #[must_use]
    pub(super) fn selected(&self) -> usize {
        self.selected
    }

    #[cfg(test)]
    pub(super) fn new_for_test(
        id: RequestId,
        message: impl Into<String>,
        actions: Vec<MessageActionItem>,
        selected: usize,
    ) -> Self {
        Self {
            id,
            message: message.into(),
            actions,
            selected,
        }
    }

    #[cfg(test)]
    pub(super) fn id(&self) -> &RequestId {
        &self.id
    }
}

pub(super) struct ServerLog {
    message: String,
    severity: MessageType,
    received_at: Instant,
    document_id: Option<BufferId>,
}

impl ServerLog {
    #[must_use]
    pub(super) fn message(&self) -> &str {
        &self.message
    }

    #[must_use]
    pub(super) fn severity(&self) -> MessageType {
        self.severity
    }
}

pub(super) struct LspProgressItem {
    token: ProgressToken,
    title: String,
    message: Option<String>,
    percentage: Option<u32>,
}

impl LspProgressItem {
    #[must_use]
    pub(super) fn title(&self) -> &str {
        &self.title
    }

    #[must_use]
    pub(super) fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }

    #[must_use]
    pub(super) fn percentage(&self) -> Option<u32> {
        self.percentage
    }
}

/// How the editor resolves the LSP workspace root for an [`EditorDocument`](super::document::EditorDocument).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum LspRootPolicy {
    /// Detect the project root from the document's filesystem path.
    #[default]
    DetectFromPath,
    /// Reuse the originating LSP session's workspace root when the document
    /// uses the same language server executable.
    Inherited {
        server_command: &'static str,
        root_path: Option<PathBuf>,
    },
}

impl LspRootPolicy {
    /// Resolves the effective LSP workspace root for `language` at `file_path`.
    #[must_use]
    pub(super) fn resolve_root(
        &self,
        language: Language,
        file_path: Option<&Path>,
        fs: &dyn WorkspaceFs,
    ) -> Option<PathBuf> {
        let target_server_command = language.server_command()?;
        match self {
            Self::Inherited {
                server_command,
                root_path,
            } if *server_command == target_server_command => root_path.clone(),
            Self::DetectFromPath | Self::Inherited { .. } => match file_path {
                Some(path) => language.find_project_root(path, fs),
                None => {
                    let cwd = fs.current_dir().unwrap_or_else(|_| PathBuf::from("."));
                    language.find_project_root(&cwd, fs)
                }
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SessionTransition {
    Reused,
    Started,
    Replaced,
    Stopped,
    NoStarter,
    NoServer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SaveNotificationMode {
    Skip,
    WithoutText,
    IncludeText,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LspCapability {
    CodeAction,
    Formatting,
    Definition,
    Hover,
}

/// Lifecycle transitions for save-triggered external diagnostic checks
/// (for example, rust-analyzer's `cargo check` / `clippy` flycheck).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ExternalCheckEvent {
    Started,
    Finished,
}

fn external_check_event(
    token: &ProgressToken,
    kind: &LspProgressKind,
) -> Option<ExternalCheckEvent> {
    let ProgressToken::String(name) = token else {
        return None;
    };
    if !name.starts_with("rust-analyzer/flycheck/") {
        return None;
    }
    match kind {
        LspProgressKind::Begin { .. } => Some(ExternalCheckEvent::Started),
        LspProgressKind::End { .. } => Some(ExternalCheckEvent::Finished),
        LspProgressKind::Report { .. } => None,
    }
}

pub(super) enum LspEventOutcome {
    Ignored,
    Initialized,
    SessionStopped {
        stopped_active: bool,
    },
    LogUpdated,
    ShowMessageRequestOpened,
    ProgressUpdated {
        ui_changed: bool,
        external_check: Option<ExternalCheckEvent>,
    },
    Diagnostics {
        uri: Uri,
        version: Option<i32>,
        diagnostics: Vec<Diagnostic>,
    },
    Completions {
        items: Vec<CompletionItem>,
        is_incomplete: bool,
    },
    CompletionItemResolved {
        item: Box<CompletionItem>,
    },
    CodeActions {
        actions: Vec<CodeActionResponse>,
    },
    CodeActionResolved {
        action: Box<CodeAction>,
    },
    FormattingEdits {
        edits: Vec<TextEdit>,
    },
    Definition {
        locations: Vec<Location>,
    },
    Hover {
        hover: Option<Hover>,
    },
    RequestCancelled {
        kind: LspRequestKind,
    },
    RequestFailed {
        kind: LspRequestKind,
        message: String,
    },
}

#[derive(Default)]
pub(super) struct LspCoordinator {
    session: LspSessionState,
    server_logs: VecDeque<ServerLog>,
    next_lsp_request_token: u64,
    lsp_starter: Option<LspStarter>,
    next_lsp_session_id: u64,
    stopping_lsp_threads: Vec<JoinHandle<()>>,
}

impl Drop for LspCoordinator {
    fn drop(&mut self) {
        // Rely on `LspHandle::drop` for non-blocking, panic-free teardown.
        // `App::run` calls `shutdown_blocking` for graceful shutdown on normal exit.
        self.session = LspSessionState::Idle;
    }
}

impl LspCoordinator {
    #[must_use]
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn set_starter(
        &mut self,
        starter: impl FnMut(Language, Option<&Path>, u64) -> LspHandle + 'static,
    ) {
        self.lsp_starter = Some(Box::new(starter));
    }

    #[must_use]
    pub(super) fn has_session(&self) -> bool {
        !matches!(self.session, LspSessionState::Idle)
    }

    #[must_use]
    pub(super) fn is_active_session(&self, session_id: u64) -> bool {
        self.session
            .meta()
            .is_some_and(|session| session.id == session_id)
    }

    #[must_use]
    pub(super) fn matches_server_command(&self, language: Language) -> bool {
        let Some(command) = language.server_command() else {
            return false;
        };
        self.session
            .meta()
            .is_none_or(|session| session.language.server_command() == Some(command))
    }

    /// Returns the root policy for a definition target navigated to from the active session.
    ///
    /// Inherits the active session's workspace root when `target_path` maps to a
    /// language served by the active session's server command; otherwise falls back
    /// to [`LspRootPolicy::DetectFromPath`].
    #[must_use]
    pub(super) fn definition_target_root_policy(&self, target_path: &Path) -> LspRootPolicy {
        let Some(session) = self.session.meta() else {
            return LspRootPolicy::DetectFromPath;
        };
        let Some(session_cmd) = session.language.server_command() else {
            return LspRootPolicy::DetectFromPath;
        };
        let Some(language) = Language::from_path(target_path) else {
            return LspRootPolicy::DetectFromPath;
        };
        if language.server_command() == Some(session_cmd) {
            LspRootPolicy::Inherited {
                server_command: session_cmd,
                root_path: session.root_path.clone(),
            }
        } else {
            LspRootPolicy::DetectFromPath
        }
    }

    pub(super) fn ensure_session(
        &mut self,
        language: Language,
        root_path: Option<PathBuf>,
    ) -> SessionTransition {
        let Some(server_command) = language.server_command() else {
            return SessionTransition::NoServer;
        };
        if self.session.meta().is_some_and(|session| {
            session.language.server_command() == Some(server_command)
                && session.root_path == root_path
        }) {
            return SessionTransition::Reused;
        }
        let had_session = self.has_session();
        if had_session {
            self.stop();
        }
        let Some(ref mut starter) = self.lsp_starter else {
            return if had_session {
                SessionTransition::Stopped
            } else {
                SessionTransition::NoStarter
            };
        };
        let session_id = self.next_lsp_session_id.wrapping_add(1).max(1);
        self.next_lsp_session_id = session_id;
        let handle = starter(language, root_path.as_deref(), session_id);
        self.session = LspSessionState::Starting(StartingSession {
            id: session_id,
            language,
            root_path,
            handle,
        });
        if had_session {
            SessionTransition::Replaced
        } else {
            SessionTransition::Started
        }
    }

    pub(super) fn stop(&mut self) {
        self.cancel_auto_cancel_kinds();
        self.stopping_lsp_threads.retain(|h| !h.is_finished());
        if let Some(handle) = self.session.take_handle()
            && let Ok(join_handle) = std::thread::Builder::new()
                .name("tuixt-lsp-shutdown".to_string())
                .spawn(move || handle.shutdown())
        {
            self.stopping_lsp_threads.push(join_handle);
        }
    }

    pub(super) fn shutdown_blocking(&mut self) {
        if let Some(handle) = self.session.take_handle() {
            handle.shutdown();
        }
        for handle in self.stopping_lsp_threads.drain(..) {
            let _ = handle.join();
        }
    }

    #[must_use]
    pub(super) fn pending_request_count(&self) -> usize {
        self.session
            .as_ready()
            .map_or(0, |r| r.pending_requests.len())
    }

    #[must_use]
    pub(super) fn is_starting(&self) -> bool {
        matches!(self.session, LspSessionState::Starting(_))
    }

    #[must_use]
    pub(super) fn is_ready(&self) -> bool {
        matches!(self.session, LspSessionState::Ready(_))
    }

    #[must_use]
    pub(super) fn document_sync_kind(&self) -> TextDocumentSyncKind {
        self.session.as_ready().map_or(
            TextDocumentSyncKind::Incremental,
            ReadySession::document_sync_kind,
        )
    }

    #[must_use]
    pub(super) fn supports_document_sync(&self) -> bool {
        self.document_sync_kind() != TextDocumentSyncKind::None
    }

    #[must_use]
    pub(super) fn save_notification_mode(&self) -> SaveNotificationMode {
        self.session.as_ready().map_or(
            SaveNotificationMode::WithoutText,
            ReadySession::save_notification_mode,
        )
    }

    #[must_use]
    pub(super) fn is_completion_trigger_char(&self, ch: char) -> bool {
        self.session.as_ready().map_or_else(
            || CompletionSession::is_trigger_char(ch, None),
            |r| r.is_completion_trigger_char(ch),
        )
    }

    #[must_use]
    pub(super) fn completion_resolve_supported(&self) -> bool {
        self.session
            .as_ready()
            .is_some_and(ReadySession::completion_resolve_supported)
    }

    pub(super) fn check_capability(&self, capability: LspCapability) -> Result<(), &'static str> {
        let Some(ready) = self.session.as_ready() else {
            return Ok(());
        };
        ready.check_capability(capability)
    }

    pub(super) fn send_notification(&self, method: &str, params: serde_json::Value) -> bool {
        self.session
            .as_ready()
            .is_some_and(|ready| ready.send_notification(method, params))
    }

    pub(super) fn send_request(
        &mut self,
        method: &str,
        params: serde_json::Value,
        kind: LspRequestKind,
    ) -> bool {
        if !self.is_ready() {
            return false;
        }
        let token = self.allocate_request_token();
        self.session
            .as_ready_mut()
            .is_some_and(|ready| ready.send_request(method, params, kind, token))
    }

    pub(super) fn accept_response(&mut self, kind: LspRequestKind, token: u64) -> bool {
        self.session
            .as_ready_mut()
            .is_some_and(|ready| ready.accept_response(kind, token))
    }

    pub(super) fn cancel(&mut self, kind: LspRequestKind) -> bool {
        self.session
            .as_ready_mut()
            .is_some_and(|ready| ready.cancel(kind))
    }

    pub(super) fn cancel_unconditionally(&mut self, kind: LspRequestKind) {
        if let Some(ready) = self.session.as_ready_mut() {
            ready.cancel_unconditionally(kind);
        }
    }

    pub(super) fn cancel_auto_cancel_kinds(&mut self) {
        if let Some(ready) = self.session.as_ready_mut() {
            for kind in LspRequestKind::AUTO_CANCEL_KINDS {
                ready.cancel(kind);
            }
        }
    }

    pub(super) fn forget_pending(&mut self, kind: LspRequestKind) -> bool {
        self.session
            .as_ready_mut()
            .is_some_and(|ready| ready.pending_requests.remove(&kind).is_some())
    }

    pub(super) fn push_log(
        &mut self,
        message: impl Into<String>,
        severity: MessageType,
        document_id: Option<BufferId>,
    ) {
        if self.server_logs.len() >= MAX_SERVER_LOGS {
            self.server_logs.pop_front();
        }
        self.server_logs.push_back(ServerLog {
            message: message.into(),
            severity,
            received_at: Instant::now(),
            document_id,
        });
    }

    #[must_use]
    pub(super) fn latest_visible_log(
        &self,
        active_doc_id: BufferId,
        now: Instant,
    ) -> Option<&ServerLog> {
        self.server_logs.iter().rev().find(|log| {
            (log.document_id.is_none() || log.document_id == Some(active_doc_id))
                && now.saturating_duration_since(log.received_at) < SERVER_LOG_TTL
        })
    }

    #[must_use]
    pub(super) fn pending_log_expiry(
        &self,
        active_doc_id: BufferId,
        now: Instant,
    ) -> Option<Instant> {
        let log = self.latest_visible_log(active_doc_id, now)?;
        let deadline = log.received_at.checked_add(SERVER_LOG_TTL)?;
        (now < deadline).then_some(deadline)
    }

    #[must_use]
    pub(super) fn is_progress_empty(&self) -> bool {
        self.session
            .as_ready()
            .is_none_or(|ready| ready.progress.is_empty())
    }

    #[must_use]
    pub(super) fn progress_items(&self) -> &[LspProgressItem] {
        self.session
            .as_ready()
            .map_or(&[], |ready| ready.progress.as_slice())
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn server_info(&self) -> Option<&ServerInfo> {
        self.session
            .as_ready()
            .and_then(|ready| ready.server_info.as_ref())
    }

    /// Returns the display name for a ready LSP session, falling back to the
    /// configured server executable when the server omits `serverInfo` (e.g.
    /// `typescript-language-server`).
    #[must_use]
    pub(super) fn server_display_name(&self) -> Option<&str> {
        let ready = self.session.as_ready()?;
        if let Some(info) = ready.server_info.as_ref()
            && !info.name.trim().is_empty()
        {
            return Some(info.name.as_str());
        }
        ready.meta.language.server_command()
    }

    #[must_use]
    pub(super) fn has_show_message_request(&self) -> bool {
        self.session
            .as_ready()
            .is_some_and(|ready| ready.show_message_request.is_some())
    }

    #[must_use]
    pub(super) fn show_message_request(&self) -> Option<&ShowMessageRequestState> {
        self.session
            .as_ready()
            .and_then(|ready| ready.show_message_request.as_ref())
    }

    pub(super) fn handle_show_message_request_key(&mut self, key: KeyEvent) {
        if let Some(ready) = self.session.as_ready_mut() {
            ready.handle_show_message_request_key(key);
        }
    }

    #[cfg(test)]
    pub(super) fn update_progress(&mut self, token: ProgressToken, kind: LspProgressKind) -> bool {
        self.ensure_ready_for_test().update_progress(token, kind)
    }

    pub(super) fn handle_event(
        &mut self,
        event: LspEvent,
        active_doc_id: Option<BufferId>,
    ) -> LspEventOutcome {
        match event {
            LspEvent::Initialized {
                session_id,
                sender,
                server_capabilities,
                server_info,
            } => {
                let starting = match std::mem::take(&mut self.session) {
                    LspSessionState::Starting(s) if s.id == session_id => s,
                    other => {
                        self.session = other;
                        return LspEventOutcome::Ignored;
                    }
                };
                self.session = LspSessionState::Ready(Box::new(starting.into_ready(
                    sender,
                    *server_capabilities,
                    server_info,
                )));
                LspEventOutcome::Initialized
            }
            LspEvent::SetupFailed {
                session_id,
                message,
            } => {
                let stopped_active = self.is_active_session(session_id);
                if stopped_active {
                    self.stop();
                }
                self.push_log(message, MessageType::Error, active_doc_id);
                LspEventOutcome::SessionStopped { stopped_active }
            }
            LspEvent::Log {
                session_id,
                message,
                severity,
            } => {
                if !self.is_active_session(session_id) {
                    return LspEventOutcome::Ignored;
                }
                self.push_log(message, severity, active_doc_id);
                LspEventOutcome::LogUpdated
            }
            LspEvent::ShowMessageRequest {
                session_id,
                id,
                message,
                severity,
                actions,
            } => {
                if !self.is_active_session(session_id) {
                    return LspEventOutcome::Ignored;
                }
                let actions = actions.unwrap_or_default();
                let open_prompt = !actions.is_empty() && self.session.as_ready().is_some();
                if open_prompt {
                    self.push_log(message.clone(), severity, active_doc_id);
                } else {
                    self.push_log(message, severity, active_doc_id);
                    if let Some(ready) = self.session.as_ready_mut() {
                        // INTENTIONAL: writer channel may already be closed during shutdown.
                        let _ = ready.tx.send(ToLspMessage::Response(Response::new_ok(
                            id,
                            serde_json::Value::Null,
                        )));
                    }
                    return LspEventOutcome::LogUpdated;
                }
                let Some(ready) = self.session.as_ready_mut() else {
                    return LspEventOutcome::LogUpdated;
                };
                if let Some(old) = ready.show_message_request.take() {
                    // INTENTIONAL: writer channel may already be closed during shutdown.
                    let _ = ready.tx.send(ToLspMessage::Response(Response::new_ok(
                        old.id,
                        serde_json::Value::Null,
                    )));
                }
                ready.show_message_request = Some(ShowMessageRequestState {
                    id,
                    message,
                    actions,
                    selected: 0,
                });
                LspEventOutcome::ShowMessageRequestOpened
            }
            LspEvent::Progress {
                session_id,
                token,
                kind,
            } => {
                let Some(ready) = self
                    .session
                    .as_ready_mut()
                    .filter(|r| r.meta.id == session_id)
                else {
                    return LspEventOutcome::Ignored;
                };
                let external_check = external_check_event(&token, &kind);
                let ui_changed = ready.update_progress(token, kind);
                if ui_changed || external_check.is_some() {
                    LspEventOutcome::ProgressUpdated {
                        ui_changed,
                        external_check,
                    }
                } else {
                    LspEventOutcome::Ignored
                }
            }
            LspEvent::Diagnostics {
                session_id,
                uri,
                version,
                diagnostics,
            } => {
                if !self.is_active_session(session_id) {
                    return LspEventOutcome::Ignored;
                }
                LspEventOutcome::Diagnostics {
                    uri,
                    version,
                    diagnostics,
                }
            }
            LspEvent::Completions {
                token,
                items,
                is_incomplete,
            } => {
                if !self.accept_response(LspRequestKind::Completion, token) {
                    return LspEventOutcome::Ignored;
                }
                LspEventOutcome::Completions {
                    items,
                    is_incomplete,
                }
            }
            LspEvent::CompletionItemResolved { token, item } => {
                if !self.accept_response(LspRequestKind::CompletionResolve, token) {
                    return LspEventOutcome::Ignored;
                }
                LspEventOutcome::CompletionItemResolved { item }
            }
            LspEvent::CodeActions { token, actions } => {
                if !self.accept_response(LspRequestKind::CodeAction, token) {
                    return LspEventOutcome::Ignored;
                }
                LspEventOutcome::CodeActions { actions }
            }
            LspEvent::CodeActionResolved { token, action } => {
                if !self.accept_response(LspRequestKind::CodeActionResolve, token) {
                    return LspEventOutcome::Ignored;
                }
                LspEventOutcome::CodeActionResolved { action }
            }
            LspEvent::FormattingEdits { token, edits } => {
                if !self.accept_response(LspRequestKind::Formatting, token) {
                    return LspEventOutcome::Ignored;
                }
                LspEventOutcome::FormattingEdits { edits }
            }
            LspEvent::Definition { token, locations } => {
                if !self.accept_response(LspRequestKind::Definition, token) {
                    return LspEventOutcome::Ignored;
                }
                LspEventOutcome::Definition { locations }
            }
            LspEvent::Hover { token, hover } => {
                if !self.accept_response(LspRequestKind::Hover, token) {
                    return LspEventOutcome::Ignored;
                }
                LspEventOutcome::Hover { hover }
            }
            LspEvent::RequestCancelled { token, kind } => {
                if !self.accept_response(kind, token) {
                    return LspEventOutcome::Ignored;
                }
                LspEventOutcome::RequestCancelled { kind }
            }
            LspEvent::RequestFailed {
                token,
                kind,
                message,
            } => {
                if !self.accept_response(kind, token) {
                    return LspEventOutcome::Ignored;
                }
                LspEventOutcome::RequestFailed { kind, message }
            }
        }
    }

    fn allocate_request_token(&mut self) -> u64 {
        self.next_lsp_request_token = self.next_lsp_request_token.wrapping_add(1).max(1);
        self.next_lsp_request_token
    }

    #[cfg(test)]
    fn all_enabled_test_capabilities() -> ServerCapabilities {
        ServerCapabilities {
            code_action_provider: Some(CodeActionProvider::Bool(true)),
            document_formatting_provider: Some(DocumentFormattingProvider::Bool(true)),
            definition_provider: Some(DefinitionProvider::Bool(true)),
            hover_provider: Some(HoverProvider::Bool(true)),
            text_document_sync: Some(TextDocumentSync::Kind(TextDocumentSyncKind::Incremental)),
            ..Default::default()
        }
    }

    #[cfg(test)]
    fn ensure_ready_for_test(&mut self) -> &mut ReadySession {
        let meta = match std::mem::take(&mut self.session) {
            LspSessionState::Ready(ready) => {
                self.session = LspSessionState::Ready(ready);
                return match &mut self.session {
                    LspSessionState::Ready(ready) => ready,
                    _ => unreachable!("just assigned LspSessionState::Ready"),
                };
            }
            LspSessionState::Starting(s) => s,
            LspSessionState::Idle => StartingSession {
                id: 0,
                language: Language::Rust,
                root_path: None,
                handle: LspHandle::noop(0),
            },
        };
        let (tx, _rx) = std::sync::mpsc::channel();
        self.session = LspSessionState::Ready(Box::new(meta.into_ready(
            tx,
            Self::all_enabled_test_capabilities(),
            None,
        )));
        match &mut self.session {
            LspSessionState::Ready(ready) => ready,
            _ => unreachable!("just assigned LspSessionState::Ready"),
        }
    }

    #[cfg(test)]
    pub(super) fn session_id(&self) -> Option<u64> {
        self.session.meta().map(|s| s.id)
    }

    #[cfg(test)]
    pub(super) fn session_server_command(&self) -> Option<&str> {
        self.session
            .meta()
            .and_then(|s| s.language.server_command())
    }

    #[cfg(test)]
    pub(super) fn server_logs_len(&self) -> usize {
        self.server_logs.len()
    }

    #[cfg(test)]
    pub(super) fn latest_log_message(&self) -> Option<&str> {
        self.server_logs.back().map(|log| log.message.as_str())
    }

    #[cfg(test)]
    pub(super) fn has_pending_request(&self, kind: LspRequestKind) -> bool {
        self.session
            .as_ready()
            .is_some_and(|r| r.pending_requests.contains_key(&kind))
    }

    #[cfg(test)]
    pub(super) fn attach_channel_for_test(&mut self, tx: Sender<ToLspMessage>) {
        self.ensure_ready_for_test().tx = tx;
    }

    #[cfg(test)]
    pub(super) fn set_capabilities_for_test(&mut self, caps: ServerCapabilities) {
        self.ensure_ready_for_test().capabilities = caps;
    }

    #[cfg(test)]
    pub(super) fn set_server_info_for_test(&mut self, info: ServerInfo) {
        self.ensure_ready_for_test().server_info = Some(info);
    }

    #[cfg(test)]
    pub(super) fn clear_logs_for_test(&mut self) {
        self.server_logs.clear();
    }

    #[cfg(test)]
    pub(super) fn set_show_message_request_for_test(&mut self, state: ShowMessageRequestState) {
        self.ensure_ready_for_test().show_message_request = Some(state);
    }

    #[cfg(test)]
    pub(super) fn clear_show_message_request_for_test(&mut self) {
        if let Some(ready) = self.session.as_ready_mut() {
            ready.show_message_request = None;
        }
    }

    #[cfg(test)]
    pub(super) fn push_progress_for_test(
        &mut self,
        token: ProgressToken,
        title: String,
        message: Option<String>,
        percentage: Option<u32>,
    ) {
        self.ensure_ready_for_test().progress.push(LspProgressItem {
            token,
            title,
            message,
            percentage,
        });
    }

    #[cfg(test)]
    pub(super) fn set_session_for_test(
        &mut self,
        id: u64,
        language: Language,
        root_path: Option<PathBuf>,
        handle: LspHandle,
    ) {
        let meta = StartingSession {
            id,
            language,
            root_path,
            handle,
        };
        if let LspSessionState::Ready(ready) = &mut self.session {
            ready.meta = meta;
        } else {
            self.session = LspSessionState::Starting(meta);
        }
    }

    #[cfg(test)]
    pub(super) fn track_request_for_test(&mut self, kind: LspRequestKind) -> u64 {
        let token = self.allocate_request_token();
        self.ensure_ready_for_test()
            .pending_requests
            .insert(kind, token);
        token
    }

    #[cfg(test)]
    pub(super) fn insert_pending_request_for_test(&mut self, kind: LspRequestKind, token: u64) {
        self.ensure_ready_for_test()
            .pending_requests
            .insert(kind, token);
    }

    #[cfg(test)]
    pub(super) fn expire_logs_for_document_for_test(
        &mut self,
        doc_id: BufferId,
        age: std::time::Duration,
    ) {
        let now = Instant::now();
        for log in &mut self.server_logs {
            if log.document_id == Some(doc_id) {
                log.received_at = now.checked_sub(age).expect("clock uptime >= age");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use gen_lsp_types::{CompletionOptions, SaveOptions, TextDocumentSyncOptions};

    use super::*;

    fn action(title: &str) -> MessageActionItem {
        MessageActionItem::new(title.to_string(), HashMap::new())
    }

    #[test]
    fn session_lifecycle_start_reuse_replace_stop_and_stale_filtering() {
        let mut coord = LspCoordinator::new();
        assert_eq!(
            coord.ensure_session(Language::Rust, None),
            SessionTransition::NoStarter
        );
        assert!(!coord.has_session());

        coord.set_starter(|_lang, _root, session_id| LspHandle::noop(session_id));
        assert_eq!(
            coord.ensure_session(Language::Rust, None),
            SessionTransition::Started
        );
        let first_id = coord.session_id().expect("first session");
        assert!(coord.is_active_session(first_id));
        assert!(coord.matches_server_command(Language::Rust));
        assert!(!coord.matches_server_command(Language::C));

        // Same language/root reuses.
        assert_eq!(
            coord.ensure_session(Language::Rust, None),
            SessionTransition::Reused
        );
        assert_eq!(coord.session_id(), Some(first_id));

        // Initialize session 1 and track a request so replacement cancels it.
        let (tx1, rx1) = mpsc::channel();
        assert!(matches!(
            coord.handle_event(
                LspEvent::Initialized {
                    session_id: first_id + 10,
                    sender: tx1.clone(),
                    server_capabilities: Box::default(),
                    server_info: None,
                },
                None,
            ),
            LspEventOutcome::Ignored
        ));
        assert!(!coord.is_ready());

        assert!(matches!(
            coord.handle_event(
                LspEvent::Initialized {
                    session_id: first_id,
                    sender: tx1,
                    server_capabilities: Box::default(),
                    server_info: Some(ServerInfo {
                        name: "ra".to_string(),
                        version: None,
                    }),
                },
                None,
            ),
            LspEventOutcome::Initialized
        ));
        assert!(coord.is_ready());
        assert_eq!(coord.server_info().map(|i| i.name.as_str()), Some("ra"));
        assert!(coord.send_request(
            "textDocument/completion",
            serde_json::Value::Null,
            LspRequestKind::Completion
        ));
        let _ = rx1.try_recv().expect("completion request sent");

        // Replacing session sends cancel to old channel and starts session 2.
        assert_eq!(
            coord.ensure_session(Language::C, None),
            SessionTransition::Replaced
        );
        assert!(matches!(
            rx1.try_recv().expect("cancel sent on replace"),
            ToLspMessage::Cancel(LspRequestKind::Completion)
        ));
        let second_id = coord.session_id().expect("second session");
        assert_ne!(second_id, first_id);
        assert!(!coord.is_ready());
        assert!(coord.server_info().is_none());
        assert_eq!(coord.pending_request_count(), 0);

        // Stale SetupFailed logs error but does not stop active session.
        let outcome = coord.handle_event(
            LspEvent::SetupFailed {
                session_id: first_id,
                message: "stale failure".to_string(),
            },
            None,
        );
        assert!(matches!(
            outcome,
            LspEventOutcome::SessionStopped {
                stopped_active: false
            }
        ));
        assert!(coord.is_active_session(second_id));
        assert_eq!(coord.latest_log_message(), Some("stale failure"));

        // Active SetupFailed stops active session.
        let outcome = coord.handle_event(
            LspEvent::SetupFailed {
                session_id: second_id,
                message: "clangd missing".to_string(),
            },
            None,
        );
        assert!(matches!(
            outcome,
            LspEventOutcome::SessionStopped {
                stopped_active: true
            }
        ));
        assert!(!coord.has_session());
        assert_eq!(coord.latest_log_message(), Some("clangd missing"));
    }

    #[test]
    fn request_correlation_cancel_forget_and_closed_channel_unwind() {
        let mut coord = LspCoordinator::new();
        let (tx, rx) = mpsc::channel();
        coord.attach_channel_for_test(tx);

        // Send and accept matching token; stale token ignored.
        assert!(coord.send_request(
            "textDocument/hover",
            serde_json::json!({}),
            LspRequestKind::Hover
        ));
        let token = match rx.try_recv().unwrap() {
            ToLspMessage::Request { token, kind, .. } => {
                assert_eq!(kind, LspRequestKind::Hover);
                token
            }
            _ => panic!("expected Request"),
        };
        assert!(!coord.accept_response(LspRequestKind::Hover, token + 1));
        assert!(coord.has_pending_request(LspRequestKind::Hover));
        assert!(coord.accept_response(LspRequestKind::Hover, token));
        assert!(!coord.has_pending_request(LspRequestKind::Hover));

        // cancel sends only when tracked; forget_pending sends nothing.
        assert!(!coord.cancel(LspRequestKind::Definition));
        assert!(rx.try_recv().is_err());
        assert!(coord.send_request(
            "textDocument/definition",
            serde_json::json!({}),
            LspRequestKind::Definition
        ));
        let _ = rx.try_recv().unwrap();
        assert!(coord.cancel(LspRequestKind::Definition));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ToLspMessage::Cancel(LspRequestKind::Definition)
        ));

        assert!(coord.send_request(
            "textDocument/completion",
            serde_json::json!({}),
            LspRequestKind::Completion
        ));
        let _ = rx.try_recv().unwrap();
        assert!(coord.forget_pending(LspRequestKind::Completion));
        assert!(!coord.has_pending_request(LspRequestKind::Completion));
        assert!(rx.try_recv().is_err());

        // cancel_auto_cancel_kinds cancels tracked auto-cancel requests.
        assert!(coord.send_request(
            "textDocument/formatting",
            serde_json::json!({}),
            LspRequestKind::Formatting
        ));
        let _ = rx.try_recv().unwrap();
        coord.cancel_auto_cancel_kinds();
        assert!(!coord.has_pending_request(LspRequestKind::Formatting));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ToLspMessage::Cancel(LspRequestKind::Formatting)
        ));

        // Closed channel returns false and leaves no stuck pending token.
        drop(rx);
        assert!(!coord.send_notification("textDocument/didSave", serde_json::json!({})));
        assert!(!coord.send_request(
            "textDocument/codeAction",
            serde_json::json!({}),
            LspRequestKind::CodeAction
        ));
        assert!(!coord.has_pending_request(LspRequestKind::CodeAction));
        assert_eq!(coord.pending_request_count(), 0);
    }

    #[test]
    fn show_message_request_superseding_empty_actions_and_key_navigation() {
        let mut coord = LspCoordinator::new();
        coord.set_session_for_test(1, Language::Rust, None, LspHandle::noop(1));
        let (tx, rx) = mpsc::channel();
        coord.attach_channel_for_test(tx);

        // Empty actions auto-replies null immediately.
        let outcome = coord.handle_event(
            LspEvent::ShowMessageRequest {
                session_id: 1,
                id: 5.into(),
                message: "notice".to_string(),
                severity: MessageType::Info,
                actions: Some(vec![]),
            },
            None,
        );
        assert!(matches!(outcome, LspEventOutcome::LogUpdated));
        assert!(!coord.has_show_message_request());
        match rx.try_recv().unwrap() {
            ToLspMessage::Response(resp) => {
                assert_eq!(resp.id, RequestId::from(5));
                assert_eq!(resp.response_result.unwrap(), serde_json::Value::Null);
            }
            _ => panic!("expected null response"),
        }

        // Non-empty prompt opens; second prompt supersedes and replies null to first.
        let outcome = coord.handle_event(
            LspEvent::ShowMessageRequest {
                session_id: 1,
                id: 10.into(),
                message: "first".to_string(),
                severity: MessageType::Warning,
                actions: Some(vec![action("One"), action("Two"), action("Three")]),
            },
            None,
        );
        assert!(matches!(outcome, LspEventOutcome::ShowMessageRequestOpened));
        let outcome = coord.handle_event(
            LspEvent::ShowMessageRequest {
                session_id: 1,
                id: 11.into(),
                message: "second".to_string(),
                severity: MessageType::Warning,
                actions: Some(vec![action("Alpha"), action("Beta"), action("Gamma")]),
            },
            None,
        );
        assert!(matches!(outcome, LspEventOutcome::ShowMessageRequestOpened));
        match rx.try_recv().unwrap() {
            ToLspMessage::Response(resp) => {
                assert_eq!(resp.id, RequestId::from(10));
                assert_eq!(resp.response_result.unwrap(), serde_json::Value::Null);
            }
            _ => panic!("expected superseded null response"),
        }

        // Navigate with j/k and select with Enter.
        coord
            .handle_show_message_request_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert_eq!(coord.show_message_request().map(|r| r.selected()), Some(1));
        coord
            .handle_show_message_request_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
        assert_eq!(coord.show_message_request().map(|r| r.selected()), Some(0));
        coord
            .handle_show_message_request_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
        assert_eq!(coord.show_message_request().map(|r| r.selected()), Some(2));
        coord.handle_show_message_request_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!coord.has_show_message_request());
        match rx.try_recv().unwrap() {
            ToLspMessage::Response(resp) => {
                assert_eq!(resp.id, RequestId::from(11));
                assert_eq!(resp.response_result.unwrap()["title"], "Gamma");
            }
            _ => panic!("expected selected response"),
        }

        // Digit shortcut selects immediately; Esc dismisses with null.
        coord.set_show_message_request_for_test(ShowMessageRequestState::new_for_test(
            12.into(),
            "pick".to_string(),
            vec![action("First"), action("Second")],
            0,
        ));
        coord
            .handle_show_message_request_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
        match rx.try_recv().unwrap() {
            ToLspMessage::Response(resp) => {
                assert_eq!(resp.id, RequestId::from(12));
                assert_eq!(resp.response_result.unwrap()["title"], "Second");
            }
            _ => panic!("expected digit-selected response"),
        }

        coord.set_show_message_request_for_test(ShowMessageRequestState::new_for_test(
            13.into(),
            "dismiss".to_string(),
            vec![action("Ok")],
            0,
        ));
        coord.handle_show_message_request_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        match rx.try_recv().unwrap() {
            ToLspMessage::Response(resp) => {
                assert_eq!(resp.id, RequestId::from(13));
                assert_eq!(resp.response_result.unwrap(), serde_json::Value::Null);
            }
            _ => panic!("expected dismiss null response"),
        }
    }

    #[test]
    fn server_logs_cap_scope_and_expiry() {
        let mut coord = LspCoordinator::new();
        let doc1 = BufferId::from_raw(std::num::NonZeroU64::new(1).unwrap());
        let doc2 = BufferId::from_raw(std::num::NonZeroU64::new(2).unwrap());
        for i in 0..150 {
            coord.push_log(format!("log {i}"), MessageType::Info, Some(doc1));
        }
        assert_eq!(coord.server_logs_len(), MAX_SERVER_LOGS);
        let now = Instant::now();
        assert_eq!(
            coord.latest_visible_log(doc1, now).map(ServerLog::message),
            Some("log 149")
        );
        assert!(coord.latest_visible_log(doc2, now).is_none());
        assert!(coord.pending_log_expiry(doc1, now).is_some());
        assert!(coord.pending_log_expiry(doc2, now).is_none());

        // Global log is visible from both docs.
        coord.push_log("global", MessageType::Warning, None);
        assert_eq!(
            coord.latest_visible_log(doc2, now).map(ServerLog::message),
            Some("global")
        );

        // Expired doc1 logs disappear.
        coord.expire_logs_for_document_for_test(doc1, SERVER_LOG_TTL + Duration::from_millis(1));
        assert!(coord.latest_visible_log(doc1, now).is_some()); // sees "global"
        coord.push_log("fresh-doc2", MessageType::Info, Some(doc2));
        assert_eq!(
            coord.latest_visible_log(doc2, now).map(ServerLog::message),
            Some("fresh-doc2")
        );
        let future = now + SERVER_LOG_TTL + Duration::from_millis(1);
        assert!(coord.latest_visible_log(doc2, future).is_none());
        assert!(coord.pending_log_expiry(doc2, future).is_none());
    }

    #[test]
    fn progress_lifecycle_and_capabilities() {
        let mut coord = LspCoordinator::new();
        assert!(coord.is_progress_empty());
        let token = ProgressToken::String("idx".to_string());
        assert!(coord.update_progress(
            token.clone(),
            LspProgressKind::Begin {
                title: "Indexing".to_string(),
                message: Some("0/2".to_string()),
                percentage: Some(0),
            },
        ));
        assert!(!coord.is_progress_empty());
        assert_eq!(coord.progress_items()[0].title(), "Indexing");
        assert!(coord.update_progress(
            token.clone(),
            LspProgressKind::Report {
                message: None,
                percentage: Some(50),
            },
        ));
        assert_eq!(coord.progress_items()[0].percentage(), Some(50));
        assert_eq!(coord.progress_items()[0].message(), Some("0/2"));
        assert!(!coord.update_progress(
            token.clone(),
            LspProgressKind::Report {
                message: None,
                percentage: Some(50),
            },
        ));
        assert!(coord.update_progress(token, LspProgressKind::End { message: None }));
        assert!(coord.is_progress_empty());

        // Default capabilities (None) allow requests and default to incremental sync.
        assert_eq!(
            coord.document_sync_kind(),
            TextDocumentSyncKind::Incremental
        );
        assert!(coord.supports_document_sync());
        assert_eq!(
            coord.save_notification_mode(),
            SaveNotificationMode::WithoutText
        );
        assert!(!coord.completion_resolve_supported());
        assert!(coord.check_capability(LspCapability::CodeAction).is_ok());

        coord.set_capabilities_for_test(ServerCapabilities {
            text_document_sync: Some(TextDocumentSync::Options(TextDocumentSyncOptions {
                change: Some(TextDocumentSyncKind::Full),
                save: Some(Save::SaveOptions(SaveOptions::new(Some(true)))),
                ..Default::default()
            })),
            completion_provider: Some(CompletionOptions {
                trigger_characters: Some(vec![".".to_string(), ":".to_string()]),
                resolve_provider: Some(true),
                ..Default::default()
            }),
            code_action_provider: Some(CodeActionProvider::Bool(false)),
            document_formatting_provider: Some(DocumentFormattingProvider::Bool(false)),
            definition_provider: Some(DefinitionProvider::Bool(false)),
            hover_provider: Some(HoverProvider::Bool(false)),
            ..Default::default()
        });
        assert_eq!(coord.document_sync_kind(), TextDocumentSyncKind::Full);
        assert_eq!(
            coord.save_notification_mode(),
            SaveNotificationMode::IncludeText
        );
        assert!(coord.is_completion_trigger_char('.'));
        assert!(coord.completion_resolve_supported());
        assert!(coord.check_capability(LspCapability::CodeAction).is_err());
        assert!(coord.check_capability(LspCapability::Formatting).is_err());
        assert!(coord.check_capability(LspCapability::Definition).is_err());
        assert!(coord.check_capability(LspCapability::Hover).is_err());
    }

    #[test]
    fn syntax_only_language_never_matches_inherits_or_starts_lsp() {
        let fs = crate::fs::MemoryFs::with_cwd("/ws");
        fs.add_file("/ws/Cargo.toml", "[package]\nname = \"ws\"\n");
        fs.add_file("/ws/src/main.rs", "fn main() {}\n");
        fs.add_file("/ws/index.html", "<div>hello</div>\n");
        fs.add_file("/ws/legacy.htm", "<p>hello</p>\n");
        fs.add_file("/ws/app.css", "body { color: red; }\n");
        fs.add_file("/ws/.env", "PORT=8080\n");
        fs.add_file("/ws/.env.local", "DEBUG=true\n");

        // LspRootPolicy::resolve_root returns None for syntax-only languages
        // even when configured with an Inherited root policy.
        let inherited = LspRootPolicy::Inherited {
            server_command: "rust-analyzer",
            root_path: Some(PathBuf::from("/ws")),
        };
        for (lang, path) in [
            (Language::Html, "/ws/index.html"),
            (Language::Html, "/ws/legacy.htm"),
            (Language::Css, "/ws/app.css"),
            (Language::Dotenv, "/ws/.env"),
            (Language::Dotenv, "/ws/.env.local"),
        ] {
            assert_eq!(
                inherited.resolve_root(lang, Some(Path::new(path)), &fs),
                None
            );
            assert_eq!(
                LspRootPolicy::DetectFromPath.resolve_root(lang, Some(Path::new(path)), &fs),
                None
            );
        }
        assert_eq!(
            inherited.resolve_root(Language::Rust, Some(Path::new("/other/lib.rs")), &fs),
            Some(PathBuf::from("/ws"))
        );

        // Idle coordinator: matches_server_command is false and ensure_session never invokes starter.
        let mut coord = LspCoordinator::new();
        let starts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let starts_for_cb = std::sync::Arc::clone(&starts);
        coord.set_starter(move |_lang, _root, session_id| {
            starts_for_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            LspHandle::noop(session_id)
        });
        for lang in [Language::Html, Language::Css, Language::Dotenv] {
            assert!(!coord.matches_server_command(lang));
            assert_eq!(
                coord.ensure_session(lang, None),
                SessionTransition::NoServer
            );
        }
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!coord.has_session());

        // Active Rust session: syntax-only languages do not match, do not inherit root,
        // and ensure_session returns NoServer without tearing down the active session or spawning.
        assert_eq!(
            coord.ensure_session(Language::Rust, Some(PathBuf::from("/ws"))),
            SessionTransition::Started
        );
        let rust_id = coord.session_id().expect("active rust session");
        for (lang, path) in [
            (Language::Html, "/ws/index.html"),
            (Language::Html, "/ws/legacy.htm"),
            (Language::Css, "/ws/app.css"),
            (Language::Dotenv, "/ws/.env"),
            (Language::Dotenv, "/ws/.env.local"),
        ] {
            assert!(!coord.matches_server_command(lang));
            assert_eq!(
                coord.definition_target_root_policy(Path::new(path)),
                LspRootPolicy::DetectFromPath
            );
            assert_eq!(
                coord.ensure_session(lang, None),
                SessionTransition::NoServer
            );
        }
        assert_eq!(
            coord.definition_target_root_policy(Path::new("/ws/src/lib.rs")),
            LspRootPolicy::Inherited {
                server_command: "rust-analyzer",
                root_path: Some(PathBuf::from("/ws")),
            }
        );
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(coord.is_active_session(rust_id));

        // If a session itself has no server command, definition_target_root_policy does not inherit.
        coord.set_session_for_test(
            99,
            Language::Html,
            Some(PathBuf::from("/ws")),
            LspHandle::noop(99),
        );
        assert_eq!(
            coord.definition_target_root_policy(Path::new("/ws/src/main.rs")),
            LspRootPolicy::DetectFromPath
        );
        assert_eq!(
            coord.definition_target_root_policy(Path::new("/ws/index.html")),
            LspRootPolicy::DetectFromPath
        );
        assert_eq!(
            coord.definition_target_root_policy(Path::new("/ws/app.css")),
            LspRootPolicy::DetectFromPath
        );
        assert_eq!(
            coord.definition_target_root_policy(Path::new("/ws/.env")),
            LspRootPolicy::DetectFromPath
        );
        assert!(!coord.matches_server_command(Language::Html));
        assert!(!coord.matches_server_command(Language::Css));
        assert!(!coord.matches_server_command(Language::Dotenv));
        assert!(!coord.matches_server_command(Language::Rust));
    }

    #[test]
    fn is_starting_and_server_display_name_track_lifecycle_and_fallback() {
        let mut coord = LspCoordinator::new();
        coord.set_starter(|_language, _root, session_id| LspHandle::noop(session_id));

        assert!(!coord.is_starting());
        assert_eq!(coord.server_display_name(), None);

        assert_eq!(
            coord.ensure_session(Language::Tsx, None),
            SessionTransition::Started
        );
        assert!(coord.is_starting());
        assert_eq!(coord.server_display_name(), None);

        // Server initializes without serverInfo (matches typescript-language-server).
        let (tx, _rx) = mpsc::channel();
        assert!(matches!(
            coord.handle_event(
                LspEvent::Initialized {
                    session_id: 1,
                    sender: tx,
                    server_capabilities: Box::default(),
                    server_info: None,
                },
                None,
            ),
            LspEventOutcome::Initialized
        ));
        assert!(!coord.is_starting());
        assert_eq!(
            coord.server_display_name(),
            Some("typescript-language-server")
        );

        // Blank serverInfo.name also falls back to server_command().
        coord.set_server_info_for_test(ServerInfo {
            name: "   ".to_string(),
            version: None,
        });
        assert_eq!(
            coord.server_display_name(),
            Some("typescript-language-server")
        );

        // Non-empty serverInfo.name takes precedence.
        coord.set_server_info_for_test(ServerInfo {
            name: "ts-ls".to_string(),
            version: None,
        });
        assert_eq!(coord.server_display_name(), Some("ts-ls"));

        // Starting a new session that fails returns to Idle (not starting).
        assert_eq!(
            coord.ensure_session(Language::Rust, None),
            SessionTransition::Replaced
        );
        assert!(coord.is_starting());
        let _ = coord.handle_event(
            LspEvent::SetupFailed {
                session_id: 2,
                message: "boom".to_string(),
            },
            None,
        );
        assert!(!coord.is_starting());
        assert_eq!(coord.server_display_name(), None);
    }
}
