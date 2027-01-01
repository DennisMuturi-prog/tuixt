//! Application state, event loop, and UI orchestration for `tuixt`.

use std::{
    borrow::Cow,
    cell::RefCell,
    error::Error,
    fmt, io,
    path::{Path, PathBuf},
    rc::Rc,
    sync::mpsc::{Receiver, RecvTimeoutError},
    time::{Duration, Instant},
};

use crossterm::{
    cursor::{self, SetCursorStyle},
    event::KeyEvent,
    execute, queue,
    terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate},
};
use gen_lsp_types::MessageType;
use ratatui::{
    Terminal,
    backend::CrosstermBackend,
    crossterm::event::{self, KeyCode, KeyModifiers},
    layout::Rect,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_truncate::UnicodeTruncateStr;

use code_actions::{
    CodeActionKeyOutcome, CodeActionReceiveOutcome, CodeActionResolveOutcome, CodeActionSelection,
    LspActivity, MenuAvailability,
};
use completion::{
    CompletionAnchor, CompletionCancelOutcome, CompletionCancels, CompletionDocsKeyOutcome,
    CompletionEditOutcome, CompletionListKeyOutcome, CompletionReceiveOutcome,
    CompletionResolvePlan, CompletionTriggerSource,
};
use diagnostics::{DiagnosticDirection, DiagnosticFilter};
use document::{
    ApplyByteEditsResult, ApplyEditsOutcome, ByteEdit, CursorPlacement, DocumentEditDelta,
    DocumentMutation, EditorDocument, LineEdits,
};
use explorer::FileExplorer;
use init_screen::InitScreenState;
use input::{EditorInputAction, EditorInputParser, OperatorContext};
use jumplist::{JumpDirection, JumpEntry, JumpList};
pub use layout::{EDITOR_CHROME_ROWS, MIN_TERMINAL_SIZE};
use layout::{EditorLayout, ExplorerVisibility, INIT_MIN_CONTENT_WIDTH, explorer_width_for};
use lsp_coordinator::{LspCoordinator, LspEventOutcome, LspRootPolicy, SessionTransition};
use tabs::OpenMode;

use crate::{
    buffer::Buffer,
    clipboard::{Clipboard, SystemClipboard},
    fs::{RealFs, WorkspaceFs},
    git::{GitHead, detect_head},
    language::Language,
    lsp::{LspEvent, LspHandle, LspRequestKind},
    render::EditorRenderScratch,
    scheduler::{EventRedrawKind, EventScheduler},
    surface::{FloatingPane, PaneKeyOutcome},
    theme,
    view::{Motion, NormalAction, SearchInput, SearchInputOutcome, Viewport},
};

const SPACES_POOL: &str = "                                                                                                                                                                                                                                                                ";

/// Minimum interval between periodic `.git/HEAD` refreshes when the active project path has not changed.
const GIT_BRANCH_REFRESH_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
struct GitLookupKey {
    file_path: String,
    fallback_root: Option<PathBuf>,
}

#[derive(Debug, Default)]
struct GitBranchCache {
    key: Option<GitLookupKey>,
    head: Option<GitHead>,
    last_checked: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum YankStyle {
    Charwise,
    Linewise,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct YankRecord {
    text: String,
    style: YankStyle,
}

#[inline]
fn spaces(count: usize) -> Cow<'static, str> {
    if count <= SPACES_POOL.len() {
        Cow::Borrowed(&SPACES_POOL[..count])
    } else {
        Cow::Owned(" ".repeat(count))
    }
}

/// Top-level editor application holding screen state, LSP coordination,
/// filesystem access, and reusable per-frame render scratch buffers.
pub struct App {
    exit: bool,
    terminal_width: u16,
    terminal_height: u16,
    screen: AppScreen,
    ui_event_rx: Receiver<UIEvent>,
    lsp: LspCoordinator,
    fs: Box<dyn WorkspaceFs>,
    clipboard: Box<dyn Clipboard>,
    last_yank: Option<YankRecord>,
    explorer: FileExplorer,
    git_branch: GitBranchCache,
    last_cursor_style: Option<SetCursorStyle>,
    render_scratch: RefCell<EditorRenderScratch>,
}

impl fmt::Debug for App {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("App");
        s.field("exit", &self.exit)
            .field(
                "terminal_size",
                &(self.terminal_width, self.terminal_height),
            )
            .field("screen", &self.screen)
            .field("has_lsp_session", &self.lsp.has_session())
            .field("pending_lsp_requests", &self.lsp.pending_request_count())
            .field("explorer_open", &self.explorer.open)
            .field("git_head", &self.git_branch.head);
        s.finish_non_exhaustive()
    }
}

struct EditorWorkspace {
    documents: Vec<EditorDocument>, // invariant: !documents.is_empty()
    active: usize,                  // invariant: active < documents.len()
    close_tab_confirm: bool,
    jumplist: JumpList,
}

impl fmt::Debug for EditorWorkspace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EditorWorkspace")
            .field("documents", &self.documents.len())
            .field("active", &self.active)
            .field("close_tab_confirm", &self.close_tab_confirm)
            .finish()
    }
}

impl EditorWorkspace {
    fn new(doc: EditorDocument) -> Self {
        Self {
            documents: vec![doc],
            active: 0,
            close_tab_confirm: false,
            jumplist: JumpList::new(),
        }
    }

    fn active(&self) -> &EditorDocument {
        &self.documents[self.active]
    }

    fn active_mut(&mut self) -> &mut EditorDocument {
        &mut self.documents[self.active]
    }

    fn documents(&self) -> &[EditorDocument] {
        &self.documents
    }

    fn documents_mut(&mut self) -> &mut [EditorDocument] {
        &mut self.documents
    }

    fn active_index(&self) -> usize {
        self.active
    }

    fn len(&self) -> usize {
        self.documents.len()
    }

    fn close_tab_confirm(&self) -> bool {
        self.close_tab_confirm
    }

    fn set_close_tab_confirm(&mut self, value: bool) {
        self.close_tab_confirm = value;
    }

    fn jumplist(&self) -> &JumpList {
        &self.jumplist
    }

    fn jumplist_mut(&mut self) -> &mut JumpList {
        &mut self.jumplist
    }

    fn documents_and_jumplist_mut(&mut self) -> (&[EditorDocument], &mut JumpList) {
        (&self.documents, &mut self.jumplist)
    }

    fn push_and_activate(&mut self, doc: EditorDocument) {
        self.documents.push(doc);
        self.active = self.documents.len() - 1;
    }

    fn switch(&mut self, index: usize) -> bool {
        if index >= self.documents.len() || index == self.active {
            return false;
        }
        self.active = index;
        true
    }

    fn close_active(mut self) -> Option<Self> {
        let removed = self.active;
        self.documents.remove(removed);
        if self.documents.is_empty() {
            return None;
        }
        self.active = removed.min(self.documents.len() - 1);
        self.close_tab_confirm = false;
        Some(self)
    }

    #[cfg(test)]
    fn push(&mut self, doc: EditorDocument) {
        self.documents.push(doc);
    }

    #[cfg(test)]
    fn get(&self, idx: usize) -> Option<&EditorDocument> {
        self.documents.get(idx)
    }

    #[cfg(test)]
    fn get_mut(&mut self, idx: usize) -> Option<&mut EditorDocument> {
        self.documents.get_mut(idx)
    }
}

enum AppScreen {
    Init(InitScreenState),
    Editor(EditorWorkspace),
}

impl fmt::Debug for AppScreen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Init(_) => f.write_str("Init"),
            Self::Editor(ws) => f.debug_tuple("Editor").field(ws).finish(),
        }
    }
}

impl App {
    fn editor(&self) -> Option<&EditorWorkspace> {
        match &self.screen {
            AppScreen::Editor(ws) => Some(ws),
            AppScreen::Init(_) => None,
        }
    }

    fn editor_mut(&mut self) -> Option<&mut EditorWorkspace> {
        match &mut self.screen {
            AppScreen::Editor(ws) => Some(ws),
            AppScreen::Init(_) => None,
        }
    }

    fn jumplist(&self) -> Option<&JumpList> {
        self.editor().map(EditorWorkspace::jumplist)
    }

    fn jumplist_mut(&mut self) -> Option<&mut JumpList> {
        self.editor_mut().map(EditorWorkspace::jumplist_mut)
    }

    #[cfg(test)]
    fn init_screen(&self) -> Option<&InitScreenState> {
        match &self.screen {
            AppScreen::Init(init) => Some(init),
            AppScreen::Editor(_) => None,
        }
    }

    fn init_screen_mut(&mut self) -> Option<&mut InitScreenState> {
        match &mut self.screen {
            AppScreen::Init(init) => Some(init),
            AppScreen::Editor(_) => None,
        }
    }

    fn active_document(&self) -> &EditorDocument {
        self.editor()
            .expect("App::active_document called on Init screen")
            .active()
    }

    fn active_document_mut(&mut self) -> &mut EditorDocument {
        self.editor_mut()
            .expect("App::active_document_mut called on Init screen")
            .active_mut()
    }

    fn active_viewport(&self) -> &Viewport {
        &self.active_document().viewport
    }

    fn active_viewport_mut(&mut self) -> &mut Viewport {
        &mut self.active_document_mut().viewport
    }

    #[must_use]
    pub(super) fn focus_target(&self) -> FocusTarget {
        match &self.screen {
            AppScreen::Init(init) => {
                if self.explorer.open {
                    FocusTarget::Explorer
                } else if init.is_input_active() {
                    FocusTarget::InitInput
                } else {
                    FocusTarget::InitMenu
                }
            }
            AppScreen::Editor(ws) => {
                if ws.close_tab_confirm() {
                    return FocusTarget::CloseTabConfirm;
                }
                if self.explorer.open {
                    return FocusTarget::Explorer;
                }
                if self.lsp.has_show_message_request() {
                    return FocusTarget::ShowMessageRequest;
                }
                let doc = ws.active();
                if doc.help_popup.is_some() {
                    return FocusTarget::HelpPopup;
                }
                if matches!(doc.mode, Mode::Exiting) {
                    return FocusTarget::ModeExiting;
                }
                if doc.hover_popup.is_some() {
                    return FocusTarget::HoverPopup;
                }
                if matches!(doc.mode, Mode::Normal | Mode::Visual) && doc.code_actions.is_active() {
                    return FocusTarget::CodeActions;
                }
                if matches!(doc.mode, Mode::Normal | Mode::Visual) && doc.search_input.is_some() {
                    return FocusTarget::EditorSearch;
                }
                if matches!(doc.mode, Mode::Insert) && doc.completion.is_open() {
                    return if doc.completion.is_docs_focused() {
                        FocusTarget::CompletionDocs
                    } else {
                        FocusTarget::CompletionList
                    };
                }
                FocusTarget::Editor
            }
        }
    }

    #[must_use]
    pub(super) fn desired_cursor_style(&self) -> SetCursorStyle {
        match self.focus_target() {
            FocusTarget::InitInput => SetCursorStyle::BlinkingBar,
            FocusTarget::Editor | FocusTarget::CompletionList
                if self
                    .editor()
                    .is_some_and(|ws| matches!(ws.active().mode, Mode::Insert)) =>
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
            return Some(matches!(key.code, KeyCode::Char('e' | 'E')));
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

struct DocLinesCache {
    raw: String,
    format: crate::render::DocFormat,
    text: Rc<crate::text::ReadOnlyText>,
}

impl App {
    fn with_screen(
        screen: AppScreen,
        terminal_width: u16,
        terminal_height: u16,
        ui_event_rx: Receiver<UIEvent>,
    ) -> Self {
        let mut app = Self {
            exit: false,
            terminal_width,
            terminal_height,
            screen,
            ui_event_rx,
            lsp: LspCoordinator::new(),
            fs: Box::new(RealFs),
            clipboard: Box::new(SystemClipboard),
            last_yank: None,
            explorer: FileExplorer::default(),
            git_branch: GitBranchCache::default(),
            last_cursor_style: None,
            render_scratch: RefCell::new(EditorRenderScratch::default()),
        };
        app.refresh_git_branch();
        app
    }

    /// Creates a new [`App`] opened directly on an editor buffer for `file_path`.
    #[must_use]
    pub fn new(
        initial_content: &str,
        terminal_width: u16,
        terminal_height: u16,
        wrap: bool,
        file_path: impl Into<String>,
        ui_event_rx: Receiver<UIEvent>,
    ) -> Self {
        let file_path = file_path.into();
        let buffer = Buffer::editable(file_path.clone(), initial_content);
        let line_count = buffer.tree().get_line_feed_count() + 1;
        let layout = EditorLayout::compute(
            Rect::new(0, 0, terminal_width, terminal_height),
            ExplorerVisibility::Closed,
            line_count,
        );
        let document = EditorDocument::new(
            buffer,
            initial_content,
            layout.content_width(),
            layout.content_height(),
            wrap,
            file_path,
        );
        Self::with_screen(
            AppScreen::Editor(EditorWorkspace::new(document)),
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
        let gutter_width = EditorLayout::gutter_width_for_line_count(line_count);
        let terminal_width =
            u16::try_from(viewport_width.saturating_add(usize::from(gutter_width)))
                .unwrap_or(u16::MAX);
        let terminal_height =
            u16::try_from(viewport_height.saturating_add(usize::from(EDITOR_CHROME_ROWS)))
                .unwrap_or(u16::MAX);
        let mut app = Self::new(
            initial_content,
            terminal_width,
            terminal_height,
            wrap,
            file_path,
            ui_event_rx,
        );
        app.set_clipboard(crate::clipboard::MemoryClipboard::new());
        app
    }

    /// Creates a new [`App`] starting on the initial launcher screen.
    #[must_use]
    pub fn new_init(
        terminal_width: u16,
        terminal_height: u16,
        ui_event_rx: Receiver<UIEvent>,
    ) -> Self {
        Self::with_screen(
            AppScreen::Init(InitScreenState::default()),
            terminal_width,
            terminal_height,
            ui_event_rx,
        )
    }

    /// Replaces the filesystem implementation used for explorer and tab I/O.
    pub fn set_fs(&mut self, fs: impl WorkspaceFs + 'static) {
        self.fs = Box::new(fs);
        self.refresh_git_branch();
    }

    /// Replaces the clipboard implementation used for yank and paste operations.
    pub fn set_clipboard(&mut self, clipboard: impl Clipboard + 'static) {
        self.clipboard = Box::new(clipboard);
    }

    /// Returns the currently detected Git `HEAD` for the active project, if any.
    #[must_use]
    pub fn git_head(&self) -> Option<&GitHead> {
        self.git_branch.head.as_ref()
    }

    fn git_lookup_matches(&self, key: &GitLookupKey) -> bool {
        match &self.screen {
            AppScreen::Init(_) => key.file_path.is_empty() && key.fallback_root.is_none(),
            AppScreen::Editor(ws) => {
                let doc = ws.active();
                let fallback = match doc.lsp_root_policy() {
                    LspRootPolicy::Inherited { root_path, .. } => root_path.as_deref(),
                    LspRootPolicy::DetectFromPath => None,
                };
                key.file_path == doc.file_path && key.fallback_root.as_deref() == fallback
            }
        }
    }

    pub(super) fn refresh_git_branch(&mut self) {
        self.refresh_git_branch_now(Instant::now());
    }

    pub(super) fn refresh_git_branch_if_stale(&mut self, now: Instant) {
        if let Some(last_checked) = self.git_branch.last_checked
            && now.saturating_duration_since(last_checked) < GIT_BRANCH_REFRESH_INTERVAL
            && self
                .git_branch
                .key
                .as_ref()
                .is_some_and(|key| self.git_lookup_matches(key))
        {
            return;
        }
        self.refresh_git_branch_now(now);
    }

    fn refresh_git_branch_now(&mut self, now: Instant) {
        let (file_path, fallback_root) = match &self.screen {
            AppScreen::Init(_) => (String::new(), None),
            AppScreen::Editor(ws) => {
                let doc = ws.active();
                let fallback = match doc.lsp_root_policy() {
                    LspRootPolicy::Inherited { root_path, .. } => root_path.clone(),
                    LspRootPolicy::DetectFromPath => None,
                };
                (doc.file_path.clone(), fallback)
            }
        };

        let head = if !file_path.is_empty() {
            detect_head(Path::new(&file_path), &*self.fs).or_else(|| {
                fallback_root
                    .as_deref()
                    .and_then(|root| detect_head(root, &*self.fs))
            })
        } else {
            self.fs
                .current_dir()
                .ok()
                .and_then(|cwd| detect_head(&cwd, &*self.fs))
        };

        self.git_branch = GitBranchCache {
            key: Some(GitLookupKey {
                file_path,
                fallback_root,
            }),
            head,
            last_checked: Some(now),
        };
    }

    /// Registers the factory used to spawn language server sessions and starts
    /// a session immediately if the active buffer matches a configured language.
    pub fn set_lsp_starter(
        &mut self,
        starter: impl FnMut(Language, Option<&Path>, u64) -> LspHandle + 'static,
    ) {
        self.lsp.set_starter(starter);
        self.maybe_start_lsp();
    }

    /// Runs the application's main event and render loop until the user exits.
    ///
    /// # Errors
    ///
    /// Returns an error if terminal rendering fails, an [`UIEvent::InputError`]
    /// is received, or the UI event channel disconnects before exit.
    pub fn run<W: io::Write>(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<W>>,
    ) -> Result<(), Box<dyn Error>> {
        if let Some(ws) = self.editor_mut() {
            ws.active_mut().refresh_window();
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
        self.lsp.shutdown_blocking();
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
            UIEvent::InputError(err) => {
                return Err(Box::new(err));
            }
            UIEvent::KeyPressEvent(key_event) => self.handle_key_event(key_event),
            UIEvent::PasteEvent(pasted_string) => match self.focus_target() {
                FocusTarget::InitInput => {
                    if let Some(init) = self.init_screen_mut()
                        && !init.handle_paste(&pasted_string)
                    {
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
                    if self
                        .editor()
                        .is_some_and(|ws| matches!(ws.active().mode, Mode::Insert)) =>
                {
                    let normalized = normalize_pasted_multiline(&pasted_string);
                    if normalized.is_empty() {
                        return Ok(EventRedrawKind::None);
                    }
                    self.close_completion();
                    self.insert(self.active_viewport().cursor_index(), &normalized);
                }
                FocusTarget::Editor
                    if self
                        .editor()
                        .is_some_and(|ws| matches!(ws.active().mode, Mode::Visual)) =>
                {
                    let normalized = normalize_pasted_multiline(&pasted_string);
                    if normalized.is_empty() {
                        return Ok(EventRedrawKind::None);
                    }
                    self.replace_visual_selection_with_paste(&normalized);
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
                    if !self
                        .active_document_mut()
                        .completion
                        .handle_docs_paste(&pasted_string)
                    {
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
                if self.editor().is_some() {
                    self.sync_active_document_size();
                }
            }
            UIEvent::Lsp(lsp_event) => return Ok(self.process_lsp_event(*lsp_event)),
        }
        Ok(EventRedrawKind::Immediate)
    }

    fn process_lsp_event(&mut self, event: LspEvent) -> EventRedrawKind {
        let active_doc_id = self.editor().map(|ws| ws.active().id());
        match self.lsp.handle_event(event, active_doc_id) {
            LspEventOutcome::Ignored => return EventRedrawKind::None,
            LspEventOutcome::Initialized => {
                self.lsp_did_open();
            }
            LspEventOutcome::SessionStopped { stopped_active } => {
                if stopped_active {
                    self.reset_active_transient_state();
                    self.clear_documents_lsp_state();
                }
                return if self.logs_footer_shows_server_logs() {
                    EventRedrawKind::Throttled
                } else {
                    EventRedrawKind::None
                };
            }
            LspEventOutcome::LogUpdated => {
                return if self.logs_footer_shows_server_logs() {
                    EventRedrawKind::Throttled
                } else {
                    EventRedrawKind::None
                };
            }
            LspEventOutcome::ShowMessageRequestOpened => {
                return EventRedrawKind::Immediate;
            }
            LspEventOutcome::ProgressUpdated {
                ui_changed,
                external_check,
            } => {
                let active_diags_changed =
                    external_check.is_some_and(|event| self.handle_external_check_event(event));
                return if active_diags_changed {
                    EventRedrawKind::Immediate
                } else if ui_changed {
                    EventRedrawKind::Throttled
                } else {
                    EventRedrawKind::None
                };
            }
            LspEventOutcome::Diagnostics {
                uri,
                version,
                diagnostics,
            } => {
                return if self.handle_lsp_diagnostics(&uri, version, diagnostics) {
                    EventRedrawKind::Immediate
                } else {
                    EventRedrawKind::None
                };
            }
            LspEventOutcome::Completions {
                items,
                is_incomplete,
            } => {
                let Some(mode) = self.editor().map(|ws| ws.active().mode) else {
                    return EventRedrawKind::None;
                };
                let prefix = self.identifier_prefix_at_cursor();
                match self.active_document_mut().completion.on_items_received(
                    items,
                    is_incomplete,
                    &prefix,
                    mode,
                ) {
                    CompletionReceiveOutcome::Ignored => return EventRedrawKind::None,
                    CompletionReceiveOutcome::Closed(cancels) => {
                        self.reconcile_completion_cancels(cancels);
                    }
                    CompletionReceiveOutcome::Opened => {
                        self.request_resolve_selected_completion();
                    }
                }
            }
            LspEventOutcome::CompletionItemResolved { item } => {
                if self.editor().is_none() {
                    return EventRedrawKind::None;
                }
                return if self.handle_lsp_completion_item_resolved(*item) {
                    EventRedrawKind::Immediate
                } else {
                    EventRedrawKind::None
                };
            }
            LspEventOutcome::CodeActions { actions } => {
                if self.editor().is_none() {
                    return EventRedrawKind::None;
                }
                self.handle_lsp_code_actions(actions);
            }
            LspEventOutcome::CodeActionResolved { action } => {
                if self.editor().is_none() {
                    return EventRedrawKind::None;
                }
                self.handle_lsp_code_action_resolved(*action);
            }
            LspEventOutcome::FormattingEdits { edits } => {
                if self.editor().is_none() {
                    return EventRedrawKind::None;
                }
                self.handle_lsp_formatting_edits(&edits);
            }
            LspEventOutcome::Definition { locations } => {
                if self.editor().is_none_or(|ws| {
                    ws.close_tab_confirm() || matches!(ws.active().mode, Mode::Exiting)
                }) {
                    return EventRedrawKind::None;
                }
                self.handle_lsp_definition(&locations);
            }
            LspEventOutcome::Hover { hover } => {
                if self.editor().is_none() {
                    return EventRedrawKind::None;
                }
                self.handle_lsp_hover(hover);
            }
            LspEventOutcome::RequestCancelled { kind } => {
                let Some(ws) = self.editor_mut() else {
                    return EventRedrawKind::None;
                };
                match kind {
                    LspRequestKind::Completion | LspRequestKind::CompletionResolve => {
                        return match ws.active_mut().completion.on_cancelled_or_failed(kind) {
                            CompletionCancelOutcome::ResolveCleared {
                                had_visible_loading: true,
                            } => EventRedrawKind::Immediate,
                            CompletionCancelOutcome::Closed
                            | CompletionCancelOutcome::Ignored
                            | CompletionCancelOutcome::ResolveCleared {
                                had_visible_loading: false,
                            } => EventRedrawKind::None,
                        };
                    }
                    LspRequestKind::CodeAction | LspRequestKind::CodeActionResolve => {
                        let was_open = ws.active_mut().code_actions.close();
                        return if was_open {
                            EventRedrawKind::Immediate
                        } else {
                            EventRedrawKind::None
                        };
                    }
                    LspRequestKind::Formatting => {
                        ws.active_mut().lsp.clear_formatting_pending();
                        return EventRedrawKind::None;
                    }
                    LspRequestKind::Definition
                    | LspRequestKind::Hover
                    | LspRequestKind::ExecuteCommand => {
                        return EventRedrawKind::None;
                    }
                }
            }
            LspEventOutcome::RequestFailed { kind, message } => {
                if self.editor().is_none() {
                    return EventRedrawKind::None;
                }
                match kind {
                    LspRequestKind::Completion => {
                        self.close_completion();
                    }
                    LspRequestKind::CompletionResolve => {
                        return match self
                            .active_document_mut()
                            .completion
                            .on_cancelled_or_failed(kind)
                        {
                            CompletionCancelOutcome::ResolveCleared {
                                had_visible_loading: true,
                            } => EventRedrawKind::Immediate,
                            CompletionCancelOutcome::Closed
                            | CompletionCancelOutcome::Ignored
                            | CompletionCancelOutcome::ResolveCleared {
                                had_visible_loading: false,
                            } => EventRedrawKind::None,
                        };
                    }
                    LspRequestKind::CodeAction | LspRequestKind::CodeActionResolve => {
                        self.active_document_mut().code_actions.close();
                    }
                    LspRequestKind::Formatting => {
                        self.active_document_mut().lsp.clear_formatting_pending();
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

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Mode {
    #[default]
    Normal,
    Visual,
    Insert,
    Exiting,
}

/// Events delivered to [`App`] over its main UI event channel.
#[derive(Debug)]
#[non_exhaustive]
pub enum UIEvent {
    /// Terminal input thread encountered an I/O error.
    InputError(io::Error),
    /// A keyboard event read from the terminal.
    KeyPressEvent(KeyEvent),
    /// Bracketed-paste text read from the terminal.
    PasteEvent(String),
    /// Terminal resize notification with the new dimensions in cells.
    ResizeEvent { width: u16, height: u16 },
    /// An asynchronous event forwarded from the active LSP session.
    Lsp(Box<LspEvent>),
}

const _: () = assert!(std::mem::size_of::<UIEvent>() <= 32);

mod code_actions;
mod completion;
mod diagnostics;
mod document;
mod editing;
mod explorer;
mod init_screen;
mod input;
mod jumplist;
mod layout;
mod lsp_client;
mod lsp_coordinator;
mod tabs;
mod ui;

#[cfg(test)]
mod perf_bench;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod event_routing_tests {
    use super::init_screen::InitInputMode;
    use super::lsp_coordinator::ShowMessageRequestState;
    use super::*;
    use crate::lsp::{LspProgressKind, ToLspMessage, path_to_uri};
    use gen_lsp_types::{
        CompletionItem, Diagnostic, DiagnosticSeverity, Location, MessageActionItem,
        Position as LspPosition, ProgressToken, Range as LspRange,
    };
    use lsp_server::RequestId;
    use std::collections::HashMap;
    use std::sync::mpsc;
    use std::time::Duration;

    fn test_editor_app(content: &str, path: &str) -> App {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport(content, 80, 24, true, path.to_string(), rx);
        app.active_document_mut().refresh_window();
        app
    }

    fn attach_dummy_lsp_session(app: &mut App) -> (u64, mpsc::Receiver<ToLspMessage>) {
        app.set_lsp_starter(|_language, _root_path, session_id| LspHandle::noop(session_id));
        let session_id = app.lsp.session_id().expect("session started");
        let (lsp_tx, lsp_rx) = mpsc::channel();
        app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::Initialized {
            session_id,
            sender: lsp_tx,
            server_capabilities: Box::default(),
            server_info: None,
        })))
        .unwrap();
        (session_id, lsp_rx)
    }

    #[test]
    fn lsp_request_cancelled_unwinds_pending_states_silently() {
        let mut app = test_editor_app("let x = 1;\n", "sample.rs");
        app.active_document_mut().mode = Mode::Insert;

        // 1. Completion Pending -> Closed
        let comp_token = app.lsp.track_request_for_test(LspRequestKind::Completion);
        app.active_document_mut()
            .completion
            .begin_fetch(CompletionTriggerSource::Manual);
        let redraw = app
            .process_ui_event(UIEvent::Lsp(Box::new(LspEvent::RequestCancelled {
                token: comp_token,
                kind: LspRequestKind::Completion,
            })))
            .unwrap();
        assert_eq!(redraw, EventRedrawKind::None);
        assert!(!app.active_document().completion.is_active());
        assert!(!app.lsp.has_pending_request(LspRequestKind::Completion));
        assert!(app.active_document().lsp_status_message.is_none());

        // 2. CompletionResolve -> clears pending_resolve_idx and started_at while keeping popup open
        let resolve_token = app
            .lsp
            .track_request_for_test(LspRequestKind::CompletionResolve);
        app.active_document_mut()
            .completion
            .open_for_test(vec![CompletionItem {
                label: "foo".to_string(),
                ..Default::default()
            }]);
        app.active_document_mut()
            .completion
            .set_pending_resolve_for_test(Some(0));
        app.active_document_mut()
            .completion
            .set_resolve_started_at_for_test(Some(
                Instant::now()
                    .checked_sub(Duration::from_secs(1))
                    .expect("clock uptime >= 1s"),
            ));
        let redraw = app
            .process_ui_event(UIEvent::Lsp(Box::new(LspEvent::RequestCancelled {
                token: resolve_token,
                kind: LspRequestKind::CompletionResolve,
            })))
            .unwrap();
        assert_eq!(redraw, EventRedrawKind::Immediate);
        assert!(!app.active_document().completion.has_resolve_started_at());
        assert!(app.active_document().completion.is_open());
        assert_eq!(app.active_document().completion.pending_resolve_idx(), None);
        assert!(app.active_document().lsp_status_message.is_none());

        // 3. CodeAction Pending -> Closed
        let ca_token = app.lsp.track_request_for_test(LspRequestKind::CodeAction);
        app.active_document_mut().code_actions.begin_fetch(1);
        let redraw = app
            .process_ui_event(UIEvent::Lsp(Box::new(LspEvent::RequestCancelled {
                token: ca_token,
                kind: LspRequestKind::CodeAction,
            })))
            .unwrap();
        assert_eq!(redraw, EventRedrawKind::Immediate);
        assert!(!app.active_document().code_actions.is_active());
        assert!(app.active_document().lsp_status_message.is_none());

        // 4. Formatting, Hover, Definition, ExecuteCommand clear pending tokens silently
        let fmt_token = app.lsp.track_request_for_test(LspRequestKind::Formatting);
        let doc_uri = app.active_document().lsp.uri().cloned().expect("doc uri");
        app.active_document_mut().lsp.set_open_for_test(doc_uri, 1);
        app.active_document_mut()
            .lsp
            .as_open_mut()
            .expect("open doc")
            .set_formatting_pending(1);
        app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::RequestCancelled {
            token: fmt_token,
            kind: LspRequestKind::Formatting,
        })))
        .unwrap();
        assert_eq!(app.active_document().lsp.formatting_pending_version(), None);
        assert!(!app.lsp.has_pending_request(LspRequestKind::Formatting));

        for kind in [
            LspRequestKind::Hover,
            LspRequestKind::Definition,
            LspRequestKind::ExecuteCommand,
        ] {
            let token = app.lsp.track_request_for_test(kind);
            app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::RequestCancelled {
                token,
                kind,
            })))
            .unwrap();
            assert!(!app.lsp.has_pending_request(kind));
            assert!(app.active_document().lsp_status_message.is_none());
        }
    }

    #[test]
    fn stale_session_id_events_are_ignored_in_app() {
        let mut app = test_editor_app("fn main() {}\n", "stale_test.rs");
        let (active_id, _lsp_rx) = attach_dummy_lsp_session(&mut app);
        let stale_id = active_id + 99;
        let doc_uri = app.active_document().lsp.uri().cloned().expect("doc uri");

        app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::Log {
            session_id: stale_id,
            message: "stale log".to_string(),
            severity: MessageType::Warning,
        })))
        .unwrap();
        assert_eq!(app.lsp.server_logs_len(), 0);

        app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::Progress {
            session_id: stale_id,
            token: ProgressToken::String("stale".to_string()),
            kind: LspProgressKind::Begin {
                title: "Stale".to_string(),
                message: None,
                percentage: None,
            },
        })))
        .unwrap();
        assert!(app.lsp.is_progress_empty());

        app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::ShowMessageRequest {
            session_id: stale_id,
            id: 1.into(),
            message: "stale prompt".to_string(),
            severity: MessageType::Info,
            actions: Some(vec![MessageActionItem::new(
                "OK".to_string(),
                HashMap::new(),
            )]),
        })))
        .unwrap();
        assert!(!app.lsp.has_show_message_request());

        let diag = Diagnostic {
            range: LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 2)),
            severity: Some(DiagnosticSeverity::Error),
            message: gen_lsp_types::Message::String("stale error".to_string()),
            ..Default::default()
        };
        app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::Diagnostics {
            session_id: stale_id,
            uri: doc_uri.clone(),
            version: None,
            diagnostics: vec![diag.clone()],
        })))
        .unwrap();
        assert!(app.active_document().diagnostics.is_empty());

        app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::Log {
            session_id: active_id,
            message: "active log".to_string(),
            severity: MessageType::Warning,
        })))
        .unwrap();
        assert_eq!(app.lsp.server_logs_len(), 1);

        app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::Progress {
            session_id: active_id,
            token: ProgressToken::String("active".to_string()),
            kind: LspProgressKind::Begin {
                title: "Indexing".to_string(),
                message: None,
                percentage: Some(50),
            },
        })))
        .unwrap();
        assert_eq!(app.lsp.progress_items().len(), 1);

        app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::Diagnostics {
            session_id: active_id,
            uri: doc_uri,
            version: None,
            diagnostics: vec![diag],
        })))
        .unwrap();
        assert_eq!(app.active_document().diagnostics.len(), 1);
    }

    #[test]
    fn superseded_show_message_request_replies_null_to_previous() {
        let mut app = test_editor_app("fn main() {}\n", "msg_req.rs");
        let (session_id, lsp_rx) = attach_dummy_lsp_session(&mut app);
        while lsp_rx.try_recv().is_ok() {}

        app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::ShowMessageRequest {
            session_id,
            id: 10.into(),
            message: "first".to_string(),
            severity: MessageType::Info,
            actions: Some(vec![MessageActionItem::new(
                "Yes".to_string(),
                HashMap::new(),
            )]),
        })))
        .unwrap();
        assert_eq!(
            app.lsp.show_message_request().map(|s| s.id()),
            Some(&RequestId::from(10))
        );

        app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::ShowMessageRequest {
            session_id,
            id: 11.into(),
            message: "second".to_string(),
            severity: MessageType::Warning,
            actions: Some(vec![MessageActionItem::new(
                "Retry".to_string(),
                HashMap::new(),
            )]),
        })))
        .unwrap();
        assert_eq!(
            app.lsp.show_message_request().map(|s| s.id()),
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
        let mem = crate::fs::MemoryFs::with_cwd("/ws");
        let file_a = Path::new("/ws/a.rs");
        let file_b = Path::new("/ws/b.rs");
        mem.add_file(file_a, "fn a() {}\n");
        mem.add_file(file_b, "fn b() {}\n");

        let mut app = test_editor_app("fn a() {}\n", file_a.to_str().unwrap());
        app.set_fs(mem);
        let target_uri = path_to_uri(file_b).unwrap();
        let loc = Location::new(
            target_uri,
            LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 2)),
        );

        app.editor_mut().unwrap().set_close_tab_confirm(true);
        let token1 = app.lsp.track_request_for_test(LspRequestKind::Definition);
        app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::Definition {
            token: token1,
            locations: vec![loc.clone()],
        })))
        .unwrap();
        assert_eq!(app.editor().unwrap().len(), 1);
        assert_eq!(app.editor().unwrap().active_index(), 0);
        assert!(!app.lsp.has_pending_request(LspRequestKind::Definition));

        app.editor_mut().unwrap().set_close_tab_confirm(false);
        app.active_document_mut().mode = Mode::Exiting;
        let token2 = app.lsp.track_request_for_test(LspRequestKind::Definition);
        app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::Definition {
            token: token2,
            locations: vec![loc],
        })))
        .unwrap();
        assert_eq!(app.editor().unwrap().len(), 1);
        assert_eq!(app.editor().unwrap().active_index(), 0);
    }

    #[test]
    fn paste_event_closes_completion_normalizes_cr_and_routes_to_prompts() {
        // 1. Insert mode: closes completion and normalizes \r and \r\n -> \n
        let mut app = test_editor_app("", "paste.rs");
        app.active_document_mut().mode = Mode::Insert;
        app.active_document_mut()
            .completion
            .begin_fetch(CompletionTriggerSource::Manual);
        app.process_ui_event(UIEvent::PasteEvent("line1\rline2\r\nline3".to_string()))
            .unwrap();
        assert!(!app.active_document().completion.is_active());
        let mut buf = String::new();
        app.active_document().tree().get_text(&mut buf);
        assert_eq!(buf, "line1\nline2\nline3");

        // 2. Blocked when close_tab_confirm or show_message_request is active
        app.editor_mut().unwrap().set_close_tab_confirm(true);
        let redraw = app
            .process_ui_event(UIEvent::PasteEvent("blocked".to_string()))
            .unwrap();
        assert_eq!(redraw, EventRedrawKind::None);
        app.editor_mut().unwrap().set_close_tab_confirm(false);
        app.lsp
            .set_show_message_request_for_test(ShowMessageRequestState::new_for_test(
                1.into(),
                "confirm",
                vec![MessageActionItem::new("OK".to_string(), HashMap::new())],
                0,
            ));
        let redraw = app
            .process_ui_event(UIEvent::PasteEvent("blocked".to_string()))
            .unwrap();
        assert_eq!(redraw, EventRedrawKind::None);
        app.lsp.clear_show_message_request_for_test();
        buf.clear();
        app.active_document().tree().get_text(&mut buf);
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
        init_app
            .init_screen_mut()
            .unwrap()
            .start_input_for_test(InitInputMode::OpenFile);
        init_app
            .init_screen_mut()
            .unwrap()
            .set_error("previous error".to_string());
        init_app
            .process_ui_event(UIEvent::PasteEvent("/tmp/hello.rs\r\n".to_string()))
            .unwrap();
        assert_eq!(init_app.init_screen().unwrap().input(), "/tmp/hello.rs");
        assert!(init_app.init_screen().unwrap().error().is_none());
        // 5. Visual mode bracketed paste replaces the highlighted selection and exits to Normal
        let mut visual_app = test_editor_app("hello world!\n", "visual_paste.rs");
        visual_app.set_fs(crate::fs::MemoryFs::new());
        visual_app.handle_key_event(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
        visual_app.handle_key_event(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE));
        visual_app.handle_key_event(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
        assert!(matches!(visual_app.active_document().mode, Mode::Visual));
        let redraw = visual_app
            .process_ui_event(UIEvent::PasteEvent("line1\r\nline2".to_string()))
            .unwrap();
        assert_eq!(redraw, EventRedrawKind::Immediate);
        assert!(matches!(visual_app.active_document().mode, Mode::Normal));
        assert_eq!(visual_app.active_viewport().visual_anchor(), None);
        buf.clear();
        visual_app.active_document().tree().get_text(&mut buf);
        assert_eq!(buf, "hello line1\nline2!\n");

        // Empty bracketed paste in Visual mode is a no-op and preserves selection.
        visual_app.handle_key_event(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE));
        let empty_redraw = visual_app
            .process_ui_event(UIEvent::PasteEvent(String::new()))
            .unwrap();
        assert_eq!(empty_redraw, EventRedrawKind::None);
        assert!(matches!(visual_app.active_document().mode, Mode::Visual));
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
            app.active_viewport().height(),
            usize::from(24 - EDITOR_CHROME_ROWS)
        );
        assert_eq!(
            app.active_viewport().width(),
            usize::from(80 - expected_gutter)
        );
    }

    #[test]
    fn with_viewport_uses_exact_width_for_thousand_plus_lines() {
        let content = "line\n".repeat(1200);
        let (_tx, rx) = mpsc::channel();
        let app = App::with_viewport(&content, 40, 20, false, "big.rs".to_string(), rx);
        assert_eq!(app.active_viewport().width(), 40);
        assert_eq!(app.active_viewport().height(), 20);
        assert!(app.editor_gutter_width() > EDITOR_CHROME_ROWS);
    }

    #[test]
    fn app_new_clamps_tiny_terminal_dimensions_to_at_least_one() {
        let (_tx, rx) = mpsc::channel();
        let app = App::new("hi\n", 1, 2, false, "tiny.rs".to_string(), rx);
        assert_eq!(app.terminal_width, 1);
        assert_eq!(app.terminal_height, 2);
        assert_eq!(app.active_viewport().width(), 1);
        assert_eq!(app.active_viewport().height(), 1);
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
        assert_eq!(app.active_viewport().width(), expected_w);
        assert_eq!(
            app.active_viewport().height(),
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
            app.active_document().tree().get_text(&mut text);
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
        app.active_document_mut().code_actions.begin_fetch(0);
        assert_eq!(
            app.process_ui_event(UIEvent::PasteEvent("BOOM".to_string()))
                .unwrap(),
            EventRedrawKind::None
        );
        assert_unchanged(&app);
        app.active_document_mut().code_actions.close();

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
        app.active_document_mut()
            .completion
            .open_configured_for_test(
                vec![CompletionItem {
                    label: "alpha".to_string(),
                    ..Default::default()
                }],
                0,
                false,
                true,
                FloatingPane::new_read_only(
                    "Docs",
                    crate::text::ReadOnlyText::new("completion doc body"),
                    20,
                    5,
                    true,
                ),
            );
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
        assert_eq!(
            app.active_document()
                .completion
                .doc_pane()
                .and_then(FloatingPane::search_prompt),
            Some(("doc", true))
        );
        let mut text = String::new();
        app.active_document().tree().get_text(&mut text);
        assert_eq!(text, "abc");
    }

    #[test]
    fn desired_cursor_style_follows_focus_target_precedence() {
        let (_tx, rx) = mpsc::channel();
        let mut init_app = App::new_init(80, 24, rx);
        assert_eq!(init_app.focus_target(), FocusTarget::InitMenu);
        assert_eq!(init_app.desired_cursor_style(), SetCursorStyle::SteadyBlock);
        init_app
            .init_screen_mut()
            .unwrap()
            .start_input_for_test(InitInputMode::OpenFile);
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

        app.active_document_mut()
            .completion
            .open_for_test(vec![CompletionItem {
                label: "alpha".to_string(),
                ..Default::default()
            }]);
        assert_eq!(app.focus_target(), FocusTarget::CompletionList);
        assert_eq!(app.desired_cursor_style(), SetCursorStyle::BlinkingBar);

        app.active_document_mut()
            .completion
            .set_doc_focused_for_test(true);
        assert_eq!(app.focus_target(), FocusTarget::CompletionDocs);
        assert_eq!(app.desired_cursor_style(), SetCursorStyle::SteadyBlock);

        let dummy_pane = || {
            FloatingPane::new_read_only("Docs", crate::text::ReadOnlyText::new(""), 40, 10, true)
        };
        app.active_document_mut().hover_popup = Some(dummy_pane());
        assert_eq!(app.focus_target(), FocusTarget::HoverPopup);
        assert_eq!(app.desired_cursor_style(), SetCursorStyle::SteadyBlock);

        app.active_document_mut().help_popup = Some(dummy_pane());
        assert_eq!(app.focus_target(), FocusTarget::HelpPopup);
        assert_eq!(app.desired_cursor_style(), SetCursorStyle::SteadyBlock);

        app.lsp
            .set_show_message_request_for_test(ShowMessageRequestState::new_for_test(
                1.into(),
                "msg",
                vec![],
                0,
            ));
        assert_eq!(app.focus_target(), FocusTarget::ShowMessageRequest);
        assert_eq!(init_app.desired_cursor_style(), SetCursorStyle::SteadyBlock);
        assert_eq!(app.desired_cursor_style(), SetCursorStyle::SteadyBlock);

        app.explorer.open = true;
        assert_eq!(app.focus_target(), FocusTarget::Explorer);
        assert_eq!(app.desired_cursor_style(), SetCursorStyle::SteadyBlock);

        app.editor_mut().unwrap().set_close_tab_confirm(true);
        assert_eq!(app.focus_target(), FocusTarget::CloseTabConfirm);
        assert_eq!(app.desired_cursor_style(), SetCursorStyle::SteadyBlock);
    }
}
