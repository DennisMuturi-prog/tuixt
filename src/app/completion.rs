use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    rc::Rc,
    time::Instant,
};

use crossterm::event::{KeyCode, KeyEvent};
use gen_lsp_types::{CompletionItem, CompletionItemKind, CompletionItemTag};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, List, ListItem},
};
use unicode_truncate::UnicodeTruncateStr;

use super::{
    App, DocLinesCache, Mode,
    editing::{POPUP_MAX_VISIBLE, clamp_popup_scroll},
    ui::{self, CursorVisibility},
};
use crate::{
    lsp::LspRequestKind,
    scheduler::DOC_LOADING_DELAY,
    surface::{FloatingPane, PaneKeyOutcome},
    text::fast_str_width,
    theme,
    view::Motion,
};

/// Whether a completion fetch was triggered by typing a trigger character or manually/by identifier input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CompletionTriggerSource {
    Character,
    Manual,
}

/// Whether the completion docs pane should render a resolve loading indicator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DocLoadingState {
    Idle,
    Loading,
}

/// In-flight LSP requests owned by [`CompletionSession`] that must be cancelled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct CompletionCancels {
    cancel_completion: bool,
    cancel_resolve: bool,
}

impl CompletionCancels {
    pub(super) const NONE: Self = Self {
        cancel_completion: false,
        cancel_resolve: false,
    };

    #[must_use]
    pub(super) fn completion(self) -> bool {
        self.cancel_completion
    }

    #[must_use]
    pub(super) fn resolve(self) -> bool {
        self.cancel_resolve
    }
}

/// Result of accepting the currently selected completion item.
pub(super) struct CompletionAcceptOutcome {
    pub(super) item: Option<CompletionItem>,
    pub(super) cancel_resolve: bool,
}

/// Result of applying a `textDocument/completion` response.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum CompletionReceiveOutcome {
    Ignored,
    Closed(CompletionCancels),
    Opened,
}

/// Plan returned by [`CompletionSession::plan_resolve_selected`].
#[derive(Debug)]
pub(super) enum CompletionResolvePlan {
    None,
    ClearTimer,
    CancelPending,
    Request {
        item_idx: usize,
        params: serde_json::Value,
    },
}

/// Outcome of updating completion state after an identifier character or backspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CompletionEditOutcome {
    None,
    Refiltered,
    RequestIncomplete,
    Close(CompletionCancels),
}

/// Outcome of routing a key event to the focused completion docs pane.
#[derive(Debug)]
pub(super) enum CompletionDocsKeyOutcome {
    Handled,
    Accept,
    Yank(String),
    FallbackToInsert(KeyEvent),
}

/// Outcome of routing a key event to the completion list popup.
#[derive(Debug)]
pub(super) enum CompletionListKeyOutcome {
    Handled,
    SelectionChanged,
    Accept,
    Close(CompletionCancels),
    FallbackToInsert(KeyEvent),
}

/// Outcome of handling a cancelled or failed LSP request related to completion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CompletionCancelOutcome {
    Ignored,
    Closed,
    ResolveCleared { had_visible_loading: bool },
}

/// Anchor geometry used to position and draw the completion popup.
#[derive(Clone, Copy, Debug)]
pub(super) struct CompletionAnchor {
    pub(super) text_area: Rect,
    pub(super) cursor_col: usize,
    pub(super) cursor_row: usize,
}

struct CompletionDocCacheKey {
    badge: &'static str,
    badge_color: Color,
    label: String,
    detail: Option<String>,
    doc: Option<(String, crate::render::DocFormat)>,
    show_loading: bool,
    inner_width: usize,
}

struct CompletionDocCacheEntry {
    key: CompletionDocCacheKey,
    text: Rc<crate::text::ReadOnlyText>,
    generation: u64,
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
    had_pending_resolve: bool,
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
            had_pending_resolve: false,
            resolved: HashMap::new(),
        }
    }
}

enum CompletionState {
    Closed,
    Pending { triggered_by_char: bool },
    Open(Box<CompletionList>),
}

struct CompletionList {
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
    resolve_started_at: Option<Instant>,
    resolved_indices: HashSet<usize>,
    popup_inner_width: usize,
}

impl CompletionList {
    fn move_selection_down(&mut self) {
        let len = self.filtered_indices.len();
        if len > 0 {
            self.selected = (self.selected + 1) % len;
            self.reset_doc_view();
            clamp_popup_scroll(self.selected, &mut self.scroll_offset, POPUP_MAX_VISIBLE);
        }
    }

    fn move_selection_up(&mut self) {
        let len = self.filtered_indices.len();
        if len > 0 {
            self.selected = if self.selected == 0 {
                len - 1
            } else {
                self.selected - 1
            };
            self.reset_doc_view();
            clamp_popup_scroll(self.selected, &mut self.scroll_offset, POPUP_MAX_VISIBLE);
        }
    }

    fn reset_doc_view(&mut self) {
        self.doc_pane.reset_view();
        self.doc_pane_gen = None;
        self.doc_focused = false;
    }

    fn selected_item_index(&self) -> Option<usize> {
        self.filtered_indices.get(self.selected).copied()
    }

    fn had_visible_loading(&self) -> bool {
        self.resolve_started_at
            .is_some_and(|started| started.elapsed() >= DOC_LOADING_DELAY)
    }
}

fn default_completion_doc_pane() -> FloatingPane {
    FloatingPane::new_read_only("Docs", crate::text::ReadOnlyText::new(""), 40, 10, true)
}

/// Self-contained completion state machine, filtering, input handler, doc cache, and renderer.
pub(super) struct CompletionSession {
    state: CompletionState,
    doc_cache: Option<CompletionDocCacheEntry>,
    next_doc_gen: u64,
}

impl Default for CompletionSession {
    fn default() -> Self {
        Self {
            state: CompletionState::Closed,
            doc_cache: None,
            next_doc_gen: 1,
        }
    }
}

impl CompletionSession {
    #[must_use]
    pub(super) fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub(super) fn is_active(&self) -> bool {
        !matches!(self.state, CompletionState::Closed)
    }

    #[must_use]
    pub(super) fn is_open(&self) -> bool {
        matches!(self.state, CompletionState::Open(_))
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn is_pending(&self) -> bool {
        matches!(self.state, CompletionState::Pending { .. })
    }

    #[must_use]
    pub(super) fn is_docs_focused(&self) -> bool {
        matches!(
            self.state,
            CompletionState::Open(ref list) if list.doc_focused
        )
    }

    #[must_use]
    pub(super) fn popup_visible(&self) -> bool {
        matches!(
            self.state,
            CompletionState::Open(ref list) if !list.filtered_indices.is_empty()
        )
    }

    #[must_use]
    pub(super) fn loading_deadline(&self) -> Option<Instant> {
        let CompletionState::Open(ref list) = self.state else {
            return None;
        };
        let selected_idx = list.selected_item_index()?;
        if list.pending_resolve_idx != Some(selected_idx) {
            return None;
        }
        let started = list.resolve_started_at?;
        let deadline = started + DOC_LOADING_DELAY;
        (Instant::now() < deadline).then_some(deadline)
    }

    #[must_use]
    pub(super) fn doc_pane_dims(&self) -> Option<(usize, usize)> {
        let CompletionState::Open(ref list) = self.state else {
            return None;
        };
        Some((list.doc_pane.view.width, list.doc_pane.view.height))
    }

    #[must_use]
    pub(super) fn footer_hint(&self) -> (&'static str, Color) {
        if self.is_docs_focused() {
            (
                "(h/j/k/l/w/b) move / (gg/G) ends / (v/y) yank / (/) search / (Enter/Tab) accept / (F2/Esc) list",
                theme::YELLOW,
            )
        } else {
            (
                "(↑/↓) select / (F2) focus docs / (Enter/Tab) accept / (Esc) close",
                theme::CYAN,
            )
        }
    }

    #[must_use]
    pub(super) fn is_trigger_char(ch: char, server_triggers: Option<&[String]>) -> bool {
        let mut buf = [0u8; 4];
        let encoded = ch.encode_utf8(&mut buf);
        if let Some(triggers) = server_triggers {
            return triggers.iter().any(|t| t == encoded);
        }
        ch == '.' || ch == ':'
    }

    pub(super) fn begin_fetch(&mut self, source: CompletionTriggerSource) {
        if !matches!(self.state, CompletionState::Open(_)) {
            self.state = CompletionState::Pending {
                triggered_by_char: matches!(source, CompletionTriggerSource::Character),
            };
        }
    }

    /// Drops completion state without emitting LSP cancel notifications.
    pub(super) fn clear(&mut self) {
        self.state = CompletionState::Closed;
    }

    /// Closes the completion session and reports which in-flight LSP requests to cancel.
    pub(super) fn close(&mut self) -> CompletionCancels {
        match std::mem::replace(&mut self.state, CompletionState::Closed) {
            CompletionState::Closed => CompletionCancels::NONE,
            CompletionState::Pending { .. } => CompletionCancels {
                cancel_completion: true,
                cancel_resolve: false,
            },
            CompletionState::Open(list) => CompletionCancels {
                cancel_completion: false,
                cancel_resolve: list.pending_resolve_idx.is_some(),
            },
        }
    }

    pub(super) fn on_items_received(
        &mut self,
        mut items: Vec<CompletionItem>,
        is_incomplete: bool,
        prefix: &str,
        mode: Mode,
    ) -> CompletionReceiveOutcome {
        if !matches!(mode, Mode::Insert) || matches!(self.state, CompletionState::Closed) {
            return CompletionReceiveOutcome::Ignored;
        }
        let old_state = std::mem::replace(&mut self.state, CompletionState::Closed);

        let prev = match old_state {
            CompletionState::Pending { triggered_by_char } => PreviousCompletion {
                triggered_by_char,
                ..PreviousCompletion::default()
            },
            CompletionState::Open(open) => {
                let selected_key = open
                    .selected_item_index()
                    .and_then(|idx| open.all_items.get(idx))
                    .map(CompletionItemKey::from_item);
                let had_pending_resolve = open.pending_resolve_idx.is_some();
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
                    had_pending_resolve,
                    resolved,
                }
            }
            CompletionState::Closed => PreviousCompletion::default(),
        };

        if items.iter().any(|item| item.sort_text.is_some()) {
            // LSP spec: when `sortText` is omitted, fall back to `label`.
            items.sort_by(|a, b| {
                a.sort_text
                    .as_deref()
                    .unwrap_or(&a.label)
                    .cmp(b.sort_text.as_deref().unwrap_or(&b.label))
            });
        }

        let mut resolved_indices = HashSet::new();
        if !prev.resolved.is_empty() {
            for (idx, item) in items.iter_mut().enumerate() {
                if let Some(candidates) = prev.resolved.get(&item.label)
                    && let Some(prev_item) = candidates
                        .iter()
                        .find(|prev_item| completion_item_matches(item, prev_item))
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

        let lowercase_filter_keys = completion_filter_keys(&items);
        let filtered_indices = filter_completion_items(&items, &lowercase_filter_keys, prefix);
        if filtered_indices.is_empty() {
            return CompletionReceiveOutcome::Closed(CompletionCancels {
                cancel_completion: false,
                cancel_resolve: prev.had_pending_resolve,
            });
        }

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
            let mut scroll_offset = prev.scroll_offset;
            clamp_popup_scroll(selected, &mut scroll_offset, POPUP_MAX_VISIBLE);
            (
                prev.doc_pane,
                prev.doc_focused,
                prev.doc_pane_gen,
                scroll_offset,
            )
        } else {
            (default_completion_doc_pane(), false, None, 0)
        };

        let popup_inner_width = compute_completion_popup_inner_width(&items, &filtered_indices);
        self.state = CompletionState::Open(Box::new(CompletionList {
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
            resolve_started_at: None,
            resolved_indices,
            popup_inner_width,
        }));
        CompletionReceiveOutcome::Opened
    }

    pub(super) fn on_item_resolved(&mut self, resolved: CompletionItem) -> bool {
        let CompletionState::Open(ref mut list) = self.state else {
            return false;
        };
        let had_visible_loading = list.had_visible_loading();
        let Some(item_idx) = list.pending_resolve_idx.take() else {
            return false;
        };
        list.resolve_started_at = None;
        let Some(item) = list.all_items.get_mut(item_idx) else {
            return had_visible_loading;
        };
        if item.label != resolved.label {
            return had_visible_loading;
        }
        let mut changed = had_visible_loading;
        if resolved.documentation.is_some() {
            item.documentation = resolved.documentation;
            changed = true;
        }
        if resolved.detail.is_some() {
            item.detail = resolved.detail;
            changed = true;
        }
        if resolved.label_details.is_some() {
            item.label_details = resolved.label_details;
            changed = true;
        }
        if resolved.additional_text_edits.is_some() {
            item.additional_text_edits = resolved.additional_text_edits;
            changed = true;
        }
        if resolved.insert_text.is_some() {
            item.insert_text = resolved.insert_text;
            changed = true;
        }
        if resolved.insert_text_format.is_some() {
            item.insert_text_format = resolved.insert_text_format;
            changed = true;
        }
        if resolved.insert_text_mode.is_some() {
            item.insert_text_mode = resolved.insert_text_mode;
            changed = true;
        }
        if resolved.text_edit.is_some() {
            item.text_edit = resolved.text_edit;
            changed = true;
        }
        list.resolved_indices.insert(item_idx);
        changed
    }

    pub(super) fn on_cancelled_or_failed(
        &mut self,
        kind: LspRequestKind,
    ) -> CompletionCancelOutcome {
        match kind {
            LspRequestKind::Completion => {
                if matches!(self.state, CompletionState::Pending { .. }) {
                    self.clear();
                    CompletionCancelOutcome::Closed
                } else {
                    CompletionCancelOutcome::Ignored
                }
            }
            LspRequestKind::CompletionResolve => {
                let had_visible_loading = if let CompletionState::Open(ref mut list) = self.state {
                    let had = list.had_visible_loading();
                    list.pending_resolve_idx = None;
                    list.resolve_started_at = None;
                    had
                } else {
                    false
                };
                CompletionCancelOutcome::ResolveCleared {
                    had_visible_loading,
                }
            }
            LspRequestKind::CodeAction
            | LspRequestKind::CodeActionResolve
            | LspRequestKind::Formatting
            | LspRequestKind::ExecuteCommand
            | LspRequestKind::Definition
            | LspRequestKind::Hover => CompletionCancelOutcome::Ignored,
        }
    }

    pub(super) fn on_ident_char(&mut self, prefix: &str) -> CompletionEditOutcome {
        match &self.state {
            CompletionState::Closed | CompletionState::Pending { .. } => {
                CompletionEditOutcome::None
            }
            CompletionState::Open(list) if list.is_incomplete => {
                CompletionEditOutcome::RequestIncomplete
            }
            CompletionState::Open(_) => self.refilter_outcome(prefix),
        }
    }

    pub(super) fn on_backspace(&mut self, prefix: &str) -> CompletionEditOutcome {
        match &self.state {
            CompletionState::Closed => CompletionEditOutcome::None,
            CompletionState::Pending { triggered_by_char } => {
                if prefix.is_empty() && !*triggered_by_char {
                    CompletionEditOutcome::Close(self.close())
                } else {
                    CompletionEditOutcome::None
                }
            }
            CompletionState::Open(list) => {
                if prefix.is_empty() && !list.triggered_by_char {
                    CompletionEditOutcome::Close(self.close())
                } else if list.is_incomplete {
                    CompletionEditOutcome::RequestIncomplete
                } else {
                    self.refilter_outcome(prefix)
                }
            }
        }
    }

    fn refilter_outcome(&mut self, prefix: &str) -> CompletionEditOutcome {
        let should_close = {
            let CompletionState::Open(ref mut list) = self.state else {
                return CompletionEditOutcome::None;
            };
            list.filtered_indices =
                filter_completion_items(&list.all_items, &list.lowercase_filter_keys, prefix);
            list.selected = 0;
            list.scroll_offset = 0;
            list.reset_doc_view();
            if list.filtered_indices.is_empty() {
                true
            } else {
                list.popup_inner_width =
                    compute_completion_popup_inner_width(&list.all_items, &list.filtered_indices);
                false
            }
        };
        if should_close {
            CompletionEditOutcome::Close(self.close())
        } else {
            CompletionEditOutcome::Refiltered
        }
    }

    #[cfg(test)]
    pub(super) fn refilter(&mut self, prefix: &str) -> CompletionEditOutcome {
        self.refilter_outcome(prefix)
    }

    pub(super) fn plan_resolve_selected(&mut self) -> CompletionResolvePlan {
        let CompletionState::Open(ref mut list) = self.state else {
            return CompletionResolvePlan::None;
        };
        let Some(item_idx) = list.selected_item_index() else {
            return CompletionResolvePlan::None;
        };
        if list.pending_resolve_idx == Some(item_idx) {
            return CompletionResolvePlan::None;
        }
        if list.resolved_indices.contains(&item_idx) {
            return if list.pending_resolve_idx.take().is_some() {
                CompletionResolvePlan::CancelPending
            } else {
                CompletionResolvePlan::ClearTimer
            };
        }
        let Some(item) = list.all_items.get(item_idx) else {
            return CompletionResolvePlan::None;
        };
        if item.documentation.is_some() && item.detail.is_some() {
            list.resolved_indices.insert(item_idx);
            return if list.pending_resolve_idx.take().is_some() {
                CompletionResolvePlan::CancelPending
            } else {
                CompletionResolvePlan::ClearTimer
            };
        }
        match serde_json::to_value(item) {
            Ok(params) => CompletionResolvePlan::Request { item_idx, params },
            // INTENTIONAL: skip resolving completion items that fail JSON serialization.
            Err(_) => CompletionResolvePlan::None,
        }
    }

    pub(super) fn begin_resolve(&mut self, item_idx: usize) {
        if let CompletionState::Open(ref mut list) = self.state {
            list.pending_resolve_idx = Some(item_idx);
            list.resolve_started_at = Some(Instant::now());
        }
    }

    pub(super) fn abort_resolve(&mut self) {
        if let CompletionState::Open(ref mut list) = self.state {
            list.pending_resolve_idx = None;
            list.resolve_started_at = None;
        }
    }

    pub(super) fn finish_resolve_without_request(&mut self) {
        if let CompletionState::Open(ref mut list) = self.state {
            list.resolve_started_at = None;
        }
    }

    /// Closes the completion session for acceptance, returning the selected item
    /// and whether a pending `completionItem/resolve` request should be cancelled.
    /// Does not request cancellation of `textDocument/completion`.
    pub(super) fn accept_selected(&mut self) -> CompletionAcceptOutcome {
        let old = std::mem::replace(&mut self.state, CompletionState::Closed);
        let CompletionState::Open(list) = old else {
            return CompletionAcceptOutcome {
                item: None,
                cancel_resolve: false,
            };
        };
        let cancel_resolve = list.pending_resolve_idx.is_some();
        let selected_idx = list.selected_item_index();
        let mut all_items = list.all_items;
        let item = selected_idx
            .filter(|&idx| idx < all_items.len())
            .map(|idx| all_items.swap_remove(idx));
        CompletionAcceptOutcome {
            item,
            cancel_resolve,
        }
    }

    pub(super) fn handle_docs_key(
        &mut self,
        key: KeyEvent,
        doc_lines_cache: &mut Option<DocLinesCache>,
    ) -> CompletionDocsKeyOutcome {
        let Some((width, height)) = self.doc_pane_dims() else {
            return CompletionDocsKeyOutcome::Handled;
        };
        if key.code == KeyCode::F(2) {
            if let CompletionState::Open(ref mut list) = self.state {
                list.doc_focused = false;
                list.doc_pane.clear_keymap();
            }
            return CompletionDocsKeyOutcome::Handled;
        }
        let is_searching = matches!(
            &self.state,
            CompletionState::Open(list) if list.doc_pane.search_prompt().is_some()
        );
        if matches!(key.code, KeyCode::Enter | KeyCode::Tab) && !is_searching {
            return CompletionDocsKeyOutcome::Accept;
        }
        // INTENTIONAL: sync doc pane best-effort; handle_embedded_key handles empty/unchanged panes safely.
        let _ = self.sync_doc_pane(doc_lines_cache, width, height);
        let outcome = match self.state {
            CompletionState::Open(ref mut list) => list.doc_pane.handle_embedded_key(&key),
            CompletionState::Closed | CompletionState::Pending { .. } => {
                return CompletionDocsKeyOutcome::Handled;
            }
        };
        match outcome {
            PaneKeyOutcome::Handled => CompletionDocsKeyOutcome::Handled,
            PaneKeyOutcome::Yank(text) => CompletionDocsKeyOutcome::Yank(text),
            PaneKeyOutcome::Close => {
                if let CompletionState::Open(ref mut list) = self.state {
                    list.doc_focused = false;
                    list.doc_pane.clear_keymap();
                }
                CompletionDocsKeyOutcome::Handled
            }
            PaneKeyOutcome::Unhandled => {
                if let CompletionState::Open(ref mut list) = self.state {
                    list.doc_focused = false;
                    list.doc_pane.clear_keymap();
                }
                CompletionDocsKeyOutcome::FallbackToInsert(key)
            }
        }
    }

    pub(super) fn handle_list_key(
        &mut self,
        key: KeyEvent,
        doc_lines_cache: &mut Option<DocLinesCache>,
    ) -> CompletionListKeyOutcome {
        if key.code == KeyCode::F(2) {
            if let CompletionState::Open(ref mut list) = self.state {
                list.doc_focused = true;
                list.doc_pane.clear_keymap();
            }
            return CompletionListKeyOutcome::Handled;
        }
        match key.code {
            KeyCode::Down => {
                if let CompletionState::Open(ref mut list) = self.state {
                    list.move_selection_down();
                }
                CompletionListKeyOutcome::SelectionChanged
            }
            KeyCode::Up => {
                if let CompletionState::Open(ref mut list) = self.state {
                    list.move_selection_up();
                }
                CompletionListKeyOutcome::SelectionChanged
            }
            KeyCode::PageDown | KeyCode::PageUp => {
                if let Some((width, height)) = self.doc_pane_dims() {
                    // INTENTIONAL: sync doc pane best-effort before scrolling; scroll_motion is a no-op if empty.
                    let _ = self.sync_doc_pane(doc_lines_cache, width, height);
                    let motion = if key.code == KeyCode::PageDown {
                        Motion::PageDown
                    } else {
                        Motion::PageUp
                    };
                    if let CompletionState::Open(ref mut list) = self.state {
                        list.doc_pane.scroll_motion(motion, 1);
                    }
                }
                CompletionListKeyOutcome::Handled
            }
            KeyCode::Enter | KeyCode::Tab => CompletionListKeyOutcome::Accept,
            KeyCode::Esc => CompletionListKeyOutcome::Close(self.close()),
            _ => CompletionListKeyOutcome::FallbackToInsert(key),
        }
    }

    pub(super) fn handle_docs_paste(&mut self, pasted: &str) -> bool {
        match self.state {
            CompletionState::Open(ref mut list) => list.doc_pane.handle_paste(pasted),
            CompletionState::Closed | CompletionState::Pending { .. } => false,
        }
    }

    pub(super) fn sync_doc_pane(
        &mut self,
        doc_lines_cache: &mut Option<DocLinesCache>,
        inner_width: usize,
        inner_height: usize,
    ) -> bool {
        let CompletionState::Open(ref mut list) = self.state else {
            return false;
        };
        let Some(item_idx) = list.selected_item_index() else {
            return false;
        };
        let Some(item) = list.all_items.get(item_idx) else {
            return false;
        };
        let is_resolving = list.pending_resolve_idx == Some(item_idx);
        let show_loading = is_resolving && list.had_visible_loading();
        if item.documentation.is_none() && item.detail.is_none() && !show_loading {
            return false;
        }
        let loading_state = if show_loading {
            DocLoadingState::Loading
        } else {
            DocLoadingState::Idle
        };
        let (text, generation) = cached_completion_doc_entry_in(
            doc_lines_cache,
            &mut self.doc_cache,
            &mut self.next_doc_gen,
            item,
            loading_state,
            inner_width,
        );
        if list.doc_pane_gen != Some(generation) {
            list.doc_pane.set_read_only_text((*text).clone());
            list.doc_pane_gen = Some(generation);
        }
        list.doc_pane.resize(inner_width, inner_height);
        true
    }

    pub(super) fn prepare_frame(
        &mut self,
        doc_lines_cache: &mut Option<DocLinesCache>,
        area: Rect,
        anchor: CompletionAnchor,
    ) -> Option<Rect> {
        let popup_rect = self.popup_rect(area, anchor)?;
        let doc_rect = Self::doc_rect(area, popup_rect)?;
        let inner_width = usize::from(doc_rect.width.saturating_sub(2).max(1));
        let inner_height = usize::from(doc_rect.height.saturating_sub(2).max(1));
        self.sync_doc_pane(doc_lines_cache, inner_width, inner_height)
            .then_some(doc_rect)
    }

    #[must_use]
    pub(super) fn popup_rect(&self, area: Rect, anchor: CompletionAnchor) -> Option<Rect> {
        if area.width == 0 || area.height == 0 {
            return None;
        }
        let CompletionState::Open(ref list) = self.state else {
            return None;
        };
        if list.filtered_indices.is_empty() {
            return None;
        }
        let visible_count = list.filtered_indices.len().min(POPUP_MAX_VISIBLE);
        let popup_height = u16::try_from(visible_count.saturating_add(2))
            .unwrap_or(u16::MAX)
            .min(area.height);

        let max_inner_width = u16::try_from(list.popup_inner_width).unwrap_or(u16::MAX);
        let popup_width = max_inner_width.saturating_add(2).min(area.width);

        let cursor_x = anchor
            .text_area
            .x
            .saturating_add(u16::try_from(anchor.cursor_col).unwrap_or(u16::MAX));
        let cursor_y = anchor
            .text_area
            .y
            .saturating_add(u16::try_from(anchor.cursor_row).unwrap_or(u16::MAX));

        let area_right = area.x.saturating_add(area.width);
        let area_bottom = area.y.saturating_add(area.height);
        let max_x = area_right.saturating_sub(popup_width);
        let max_y = area_bottom.saturating_sub(popup_height);
        let x = cursor_x.clamp(area.x, max_x);
        let raw_y = if cursor_y.saturating_add(1).saturating_add(popup_height) <= area_bottom {
            cursor_y.saturating_add(1)
        } else {
            cursor_y.saturating_sub(popup_height)
        };
        let y = raw_y.clamp(area.y, max_y);

        Some(Rect::new(x, y, popup_width, popup_height))
    }

    #[must_use]
    pub(super) fn doc_rect(area: Rect, popup_rect: Rect) -> Option<Rect> {
        let area_right = area.right();
        let area_bottom = area.bottom();
        let popup_right = popup_rect.right();
        let popup_bottom = popup_rect.bottom();
        let space_right = area_right.saturating_sub(popup_right);
        let space_left = popup_rect.x.saturating_sub(area.x);
        let space_below = area_bottom.saturating_sub(popup_bottom);
        let space_above = popup_rect.y.saturating_sub(area.y);

        if space_right >= 28 {
            let width = space_right.min(54);
            let height = (area_bottom.saturating_sub(popup_rect.y)).min(18).max(
                popup_rect
                    .height
                    .min(area_bottom.saturating_sub(popup_rect.y)),
            );
            Some(Rect::new(popup_right, popup_rect.y, width, height))
        } else if space_left >= 28 {
            let width = space_left.min(54);
            let height = (area_bottom.saturating_sub(popup_rect.y)).min(18).max(
                popup_rect
                    .height
                    .min(area_bottom.saturating_sub(popup_rect.y)),
            );
            Some(Rect::new(
                popup_rect.x.saturating_sub(width),
                popup_rect.y,
                width,
                height,
            ))
        } else if space_below >= 5 {
            let height = space_below.min(10);
            Some(Rect::new(
                popup_rect.x,
                popup_bottom,
                popup_rect
                    .width
                    .max(36)
                    .min(area_right.saturating_sub(popup_rect.x)),
                height,
            ))
        } else if space_above >= 5 {
            let height = space_above.min(10);
            Some(Rect::new(
                popup_rect.x,
                popup_rect.y.saturating_sub(height),
                popup_rect
                    .width
                    .max(36)
                    .min(area_right.saturating_sub(popup_rect.x)),
                height,
            ))
        } else {
            None
        }
    }

    pub(super) fn draw(
        &self,
        frame: &mut Frame,
        area: Rect,
        anchor: CompletionAnchor,
        prefix: &str,
        doc_rect: Option<Rect>,
        doc_cursor: CursorVisibility,
    ) {
        let Some(popup_rect) = self.popup_rect(area, anchor) else {
            return;
        };
        let CompletionState::Open(ref list) = self.state else {
            return;
        };
        let surface_bg = theme::OVERLAY;
        let selected_bg = theme::SELECTION_BG;
        let border_color = theme::BORDER_FOCUS;
        let prefix_lower = prefix.to_lowercase();
        let visible_count = list.filtered_indices.len().min(POPUP_MAX_VISIBLE);
        let inner_width = usize::from(popup_rect.width.saturating_sub(2));
        let items: Vec<ListItem> = list
            .filtered_indices
            .iter()
            .enumerate()
            .skip(list.scroll_offset)
            .take(visible_count)
            .filter_map(|(vis_idx, &item_idx)| {
                let item = list.all_items.get(item_idx)?;
                let is_selected = vis_idx == list.selected;
                let deprecated = is_completion_deprecated(item);
                let row_bg = if is_selected { selected_bg } else { surface_bg };
                let (badge, badge_color) = completion_kind_badge(item.kind);
                let mut base_fg = if is_selected {
                    theme::TEXT_BRIGHT
                } else {
                    theme::TEXT
                };
                let mut label_style = Style::default().bg(row_bg).fg(base_fg);
                if deprecated {
                    base_fg = theme::TEXT_DIM;
                    label_style = Style::default()
                        .bg(row_bg)
                        .fg(base_fg)
                        .add_modifier(Modifier::CROSSED_OUT);
                } else if is_selected {
                    label_style = label_style.add_modifier(Modifier::BOLD);
                }

                let lead = if is_selected { "▌" } else { " " };
                let lead_color = if is_selected {
                    theme::ACCENT_BRIGHT
                } else {
                    theme::TEXT_DIM
                };
                let mut spans = vec![
                    Span::styled(
                        lead,
                        Style::default()
                            .bg(row_bg)
                            .fg(lead_color)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        badge,
                        Style::default()
                            .bg(row_bg)
                            .fg(badge_color)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(" ", Style::default().bg(row_bg)),
                ];

                let mut used_width = 5usize;
                let sanitized_label = App::sanitize_single_line(&item.label);
                used_width += fast_str_width(&sanitized_label);
                let highlight_fg = if is_selected {
                    theme::YELLOW
                } else {
                    theme::CYAN
                };
                match sanitized_label {
                    Cow::Borrowed(s) => {
                        if !deprecated
                            && let Some(split_byte) = prefix_highlight_split_byte(s, &prefix_lower)
                        {
                            spans.push(Span::styled(
                                &s[..split_byte],
                                Style::default()
                                    .bg(row_bg)
                                    .fg(highlight_fg)
                                    .add_modifier(Modifier::BOLD),
                            ));
                            if split_byte < s.len() {
                                spans.push(Span::styled(&s[split_byte..], label_style));
                            }
                        } else {
                            spans.push(Span::styled(s, label_style));
                        }
                    }
                    Cow::Owned(mut s) => {
                        if !deprecated
                            && let Some(split_byte) = prefix_highlight_split_byte(&s, &prefix_lower)
                        {
                            let rest = (split_byte < s.len()).then(|| s.split_off(split_byte));
                            spans.push(Span::styled(
                                s,
                                Style::default()
                                    .bg(row_bg)
                                    .fg(highlight_fg)
                                    .add_modifier(Modifier::BOLD),
                            ));
                            if let Some(rest) = rest {
                                spans.push(Span::styled(rest, label_style));
                            }
                        } else {
                            spans.push(Span::styled(s, label_style));
                        }
                    }
                }

                if let Some(ref ld) = item.label_details
                    && let Some(ref ld_detail) = ld.detail
                {
                    let sanitized_ld_detail = App::sanitize_single_line(ld_detail);
                    if !sanitized_ld_detail.is_empty() {
                        let muted = Style::default().bg(row_bg).fg(if is_selected {
                            theme::TEXT
                        } else {
                            theme::TEXT_MUTED
                        });
                        used_width += fast_str_width(&sanitized_ld_detail);
                        spans.push(Span::styled(sanitized_ld_detail, muted));
                    }
                }

                if let Some(detail) = completion_inline_detail(item) {
                    let sanitized_detail = App::sanitize_single_line(detail);
                    if !sanitized_detail.is_empty() {
                        let max_detail_w = inner_width.saturating_sub(used_width + 3).min(28);
                        if max_detail_w >= 4 {
                            let (shown_cow, shown_w): (Cow<'_, str>, usize) = match sanitized_detail
                            {
                                Cow::Borrowed(s) => {
                                    let (shown, w) = s.unicode_truncate(max_detail_w);
                                    (Cow::Borrowed(shown), w)
                                }
                                Cow::Owned(mut s) => {
                                    let (shown, w) = s.unicode_truncate(max_detail_w);
                                    let len = shown.len();
                                    s.truncate(len);
                                    (Cow::Owned(s), w)
                                }
                            };
                            let pad = inner_width.saturating_sub(used_width + shown_w + 1).max(1);
                            let detail_fg = if is_selected {
                                theme::TEXT_MUTED
                            } else {
                                theme::TEXT_DIM
                            };
                            spans.push(Span::styled(
                                super::spaces(pad),
                                Style::default().bg(row_bg),
                            ));
                            spans.push(Span::styled(
                                shown_cow,
                                Style::default().bg(row_bg).fg(detail_fg),
                            ));
                        }
                    }
                }

                Some(ListItem::new(Line::from(spans)).style(Style::default().bg(row_bg)))
            })
            .collect();

        let title = format!(
            " Completions ({}/{}) ",
            list.selected + 1,
            list.filtered_indices.len()
        );
        let widget = List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(border_color))
                .title(Span::styled(
                    title,
                    Style::default()
                        .fg(theme::ACCENT_BRIGHT)
                        .bg(surface_bg)
                        .add_modifier(Modifier::BOLD),
                ))
                .style(Style::default().bg(surface_bg)),
        );
        App::popup_shadow(frame, popup_rect);
        frame.render_widget(Clear, popup_rect);
        frame.render_widget(widget, popup_rect);

        if let Some(doc_rect) = doc_rect {
            self.draw_doc_pane(frame, area, doc_rect, doc_cursor);
        }
    }

    fn draw_doc_pane(
        &self,
        frame: &mut Frame,
        area: Rect,
        doc_rect: Rect,
        cursor: CursorVisibility,
    ) {
        let CompletionState::Open(ref list) = self.state else {
            return;
        };
        let surface_bg = theme::OVERLAY;
        let border_color = theme::BORDER_FOCUS;
        let doc_focused = list.doc_focused;
        let title = match list.doc_pane.search_prompt() {
            Some((query, forward)) => {
                format!("Docs [RO] {}{}", if forward { '/' } else { '?' }, query)
            }
            None if doc_focused => "Docs [RO] (focused)".to_string(),
            None => "Docs [RO]".to_string(),
        };
        let options = crate::render::TextViewOptions {
            title: Some(title),
            border: true,
            border_style: Style::default().fg(if doc_focused {
                theme::YELLOW
            } else {
                border_color
            }),
            title_style: Style::default()
                .fg(theme::ACCENT_BRIGHT)
                .bg(surface_bg)
                .add_modifier(Modifier::BOLD),
            background: Some(surface_bg),
            base_style: crate::render::decorations::doc_text_style().bg(surface_bg),
            show_cursor: doc_focused && cursor == CursorVisibility::Visible,
            clear: true,
            line_numbers: false,
        };
        App::popup_shadow(frame, doc_rect);
        if let Some(position) = crate::render::draw_text_view(
            frame,
            doc_rect,
            &list.doc_pane.view,
            list.doc_pane.buffer.text(),
            list.doc_pane.buffer.styles(),
            &options,
        ) && area.width > 0
            && area.height > 0
        {
            frame.set_cursor_position(Position::new(
                position.x.clamp(area.x, area.right().saturating_sub(1)),
                position.y.clamp(area.y, area.bottom().saturating_sub(1)),
            ));
        }
    }

    #[cfg(test)]
    pub(super) fn cached_doc_buffer(
        &mut self,
        doc_lines_cache: &mut Option<DocLinesCache>,
        item: &CompletionItem,
        loading_state: DocLoadingState,
        inner_width: usize,
    ) -> Rc<crate::text::ReadOnlyText> {
        cached_completion_doc_entry_in(
            doc_lines_cache,
            &mut self.doc_cache,
            &mut self.next_doc_gen,
            item,
            loading_state,
            inner_width,
        )
        .0
    }

    #[cfg(test)]
    pub(super) fn open_for_test(&mut self, items: Vec<CompletionItem>) {
        self.open_configured_for_test(items, 0, false, false, default_completion_doc_pane());
    }

    #[cfg(test)]
    pub(super) fn open_configured_for_test(
        &mut self,
        items: Vec<CompletionItem>,
        selected: usize,
        is_incomplete: bool,
        doc_focused: bool,
        doc_pane: FloatingPane,
    ) {
        let filtered_indices: Vec<usize> = (0..items.len()).collect();
        let lowercase_filter_keys = completion_filter_keys(&items);
        let popup_inner_width = compute_completion_popup_inner_width(&items, &filtered_indices);
        self.state = CompletionState::Open(Box::new(CompletionList {
            all_items: items,
            filtered_indices,
            lowercase_filter_keys,
            is_incomplete,
            selected,
            scroll_offset: 0,
            triggered_by_char: false,
            doc_pane,
            doc_focused,
            doc_pane_gen: None,
            pending_resolve_idx: None,
            resolve_started_at: None,
            resolved_indices: HashSet::new(),
            popup_inner_width,
        }));
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn selected_index(&self) -> Option<usize> {
        match self.state {
            CompletionState::Open(ref list) => Some(list.selected),
            CompletionState::Closed | CompletionState::Pending { .. } => None,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn filtered_indices(&self) -> Option<&[usize]> {
        match self.state {
            CompletionState::Open(ref list) => Some(&list.filtered_indices),
            CompletionState::Closed | CompletionState::Pending { .. } => None,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn items(&self) -> Option<&[CompletionItem]> {
        match self.state {
            CompletionState::Open(ref list) => Some(&list.all_items),
            CompletionState::Closed | CompletionState::Pending { .. } => None,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn pending_resolve_idx(&self) -> Option<usize> {
        match self.state {
            CompletionState::Open(ref list) => list.pending_resolve_idx,
            CompletionState::Closed | CompletionState::Pending { .. } => None,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn resolved_indices(&self) -> Option<&HashSet<usize>> {
        match self.state {
            CompletionState::Open(ref list) => Some(&list.resolved_indices),
            CompletionState::Closed | CompletionState::Pending { .. } => None,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn doc_pane(&self) -> Option<&FloatingPane> {
        match self.state {
            CompletionState::Open(ref list) => Some(&list.doc_pane),
            CompletionState::Closed | CompletionState::Pending { .. } => None,
        }
    }

    #[cfg(test)]
    pub(super) fn has_resolve_started_at(&self) -> bool {
        matches!(
            self.state,
            CompletionState::Open(ref list) if list.resolve_started_at.is_some()
        )
    }

    #[cfg(test)]
    pub(super) fn set_resolve_started_at_for_test(&mut self, started: Option<Instant>) {
        if let CompletionState::Open(ref mut list) = self.state {
            list.resolve_started_at = started;
        }
    }

    #[cfg(test)]
    pub(super) fn set_incomplete_for_test(&mut self, is_incomplete: bool) {
        if let CompletionState::Open(ref mut list) = self.state {
            list.is_incomplete = is_incomplete;
        }
    }

    #[cfg(test)]
    pub(super) fn set_selected_for_test(&mut self, selected: usize) {
        if let CompletionState::Open(ref mut list) = self.state {
            list.selected = selected;
        }
    }

    #[cfg(test)]
    pub(super) fn set_pending_resolve_for_test(&mut self, idx: Option<usize>) {
        if let CompletionState::Open(ref mut list) = self.state {
            list.pending_resolve_idx = idx;
        }
    }

    #[cfg(test)]
    pub(super) fn set_resolved_indices_for_test(&mut self, resolved: HashSet<usize>) {
        if let CompletionState::Open(ref mut list) = self.state {
            list.resolved_indices = resolved;
        }
    }

    #[cfg(test)]
    pub(super) fn set_doc_focused_for_test(&mut self, focused: bool) {
        if let CompletionState::Open(ref mut list) = self.state {
            list.doc_focused = focused;
        }
    }
}

/// Result of expanding an LSP snippet into plain text and a target cursor byte offset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ExpandedSnippet {
    pub(super) text: String,
    pub(super) cursor_offset: usize,
}

#[derive(Clone, Copy, Default)]
struct SnippetCursor {
    first_positive: Option<(u32, usize)>,
    final_stop: Option<usize>,
}

impl SnippetCursor {
    fn record(&mut self, index: u32, offset: usize) {
        if index == 0 {
            self.final_stop.get_or_insert(offset);
        } else if self
            .first_positive
            .is_none_or(|(best_idx, _)| index < best_idx)
        {
            self.first_positive = Some((index, offset));
        }
    }

    fn resolve(self, fallback_end: usize) -> usize {
        self.first_positive
            .map(|(_, offset)| offset)
            .or(self.final_stop)
            .unwrap_or(fallback_end)
    }

    fn clamp_from(&mut self, min_offset: usize) {
        if let Some((_, offset)) = &mut self.first_positive
            && *offset > min_offset
        {
            *offset = min_offset;
        }
        if let Some(offset) = &mut self.final_stop
            && *offset > min_offset
        {
            *offset = min_offset;
        }
    }
}

#[derive(Clone, Copy)]
struct ParenGroup {
    content_start: usize,
    had_tabstop: bool,
    only_separators: bool,
}

struct SnippetParser<'a> {
    src: &'a str,
    pos: usize,
    out: String,
    cursor: SnippetCursor,
    paren_groups: Vec<ParenGroup>,
}

impl<'a> SnippetParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            pos: 0,
            out: String::with_capacity(src.len()),
            cursor: SnippetCursor::default(),
            paren_groups: Vec::new(),
        }
    }

    fn record_tabstop(&mut self, index: u32) {
        self.cursor.record(index, self.out.len());
        if let Some(group) = self.paren_groups.last_mut() {
            group.had_tabstop = true;
        }
    }

    fn push_char(&mut self, ch: char) {
        match ch {
            '(' => {
                if let Some(outer) = self.paren_groups.last_mut() {
                    outer.only_separators = false;
                }
                self.out.push('(');
                self.paren_groups.push(ParenGroup {
                    content_start: self.out.len(),
                    had_tabstop: false,
                    only_separators: true,
                });
            }
            ')' => {
                if let Some(group) = self.paren_groups.pop()
                    && group.had_tabstop
                    && group.only_separators
                    && self.out.len() > group.content_start
                {
                    self.out.truncate(group.content_start);
                    self.cursor.clamp_from(group.content_start);
                }
                self.out.push(')');
            }
            _ => {
                if !(ch == ',' || ch.is_ascii_whitespace())
                    && let Some(group) = self.paren_groups.last_mut()
                {
                    group.only_separators = false;
                }
                self.out.push(ch);
            }
        }
    }

    fn peek(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn parse_digits(&mut self) -> Option<u32> {
        let start = self.pos;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.bump();
        }
        if self.pos == start {
            return None;
        }
        self.src[start..self.pos].parse().ok()
    }

    fn parse_ident(&mut self) -> bool {
        let Some(first) = self.peek() else {
            return false;
        };
        if !(first.is_ascii_alphabetic() || first == '_') {
            return false;
        }
        self.bump();
        while self
            .peek()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            self.bump();
        }
        true
    }

    fn skip_braced_body(&mut self) -> bool {
        let mut depth = 0usize;
        while let Some(ch) = self.bump() {
            match ch {
                '\\' => {
                    if self
                        .peek()
                        .is_some_and(|next| matches!(next, '$' | '\\' | '}' | '{'))
                    {
                        self.bump();
                    }
                }
                '{' => depth += 1,
                '}' => {
                    if depth == 0 {
                        return true;
                    }
                    depth -= 1;
                }
                _ => {}
            }
        }
        false
    }

    fn skip_choice_body(&mut self) -> bool {
        while let Some(ch) = self.bump() {
            match ch {
                '\\' => {
                    if self
                        .peek()
                        .is_some_and(|next| matches!(next, '$' | '\\' | '}' | '|' | ','))
                    {
                        self.bump();
                    }
                }
                '|' if self.peek() == Some('}') => {
                    self.bump();
                    return true;
                }
                _ => {}
            }
        }
        false
    }

    fn try_parse_dollar(&mut self, emit: bool) -> bool {
        let saved_pos = self.pos;
        let saved_out_len = self.out.len();
        let saved_cursor = self.cursor;
        let saved_paren_groups = self.paren_groups.clone();

        if self.bump() != Some('$') {
            return false;
        }

        if let Some(index) = self.parse_digits() {
            if emit {
                self.record_tabstop(index);
            }
            return true;
        }

        if self.peek() == Some('{') {
            self.bump();
            if let Some(index) = self.parse_digits() {
                let matched = match self.peek() {
                    Some('}') => {
                        self.bump();
                        true
                    }
                    Some(':' | '/') => {
                        self.bump();
                        self.skip_braced_body()
                    }
                    Some('|') => {
                        self.bump();
                        self.skip_choice_body()
                    }
                    _ => false,
                };
                if matched {
                    if emit {
                        self.record_tabstop(index);
                    }
                    return true;
                }
            } else if self.parse_ident() {
                let matched = match self.peek() {
                    Some('}') => {
                        self.bump();
                        true
                    }
                    Some(':') => {
                        self.bump();
                        self.parse_until(true, emit)
                    }
                    Some('/') => {
                        self.bump();
                        self.skip_braced_body()
                    }
                    _ => false,
                };
                if matched {
                    return true;
                }
            }
        } else if self.parse_ident() {
            return true;
        }

        self.pos = saved_pos;
        self.out.truncate(saved_out_len);
        self.cursor = saved_cursor;
        self.paren_groups = saved_paren_groups;
        false
    }

    fn parse_until(&mut self, stop_on_brace: bool, emit: bool) -> bool {
        while let Some(ch) = self.peek() {
            if stop_on_brace && ch == '}' {
                self.bump();
                return true;
            }
            if ch == '\\' {
                self.bump();
                if let Some(next) = self.peek()
                    && matches!(next, '$' | '\\' | '}')
                {
                    self.bump();
                    if emit {
                        self.push_char(next);
                    }
                } else if emit {
                    self.push_char('\\');
                }
            } else if ch == '$' {
                if !self.try_parse_dollar(emit) {
                    self.bump();
                    if emit {
                        self.push_char('$');
                    }
                }
            } else {
                self.bump();
                if emit {
                    self.push_char(ch);
                }
            }
        }
        !stop_on_brace
    }
}

/// Expands an LSP snippet string into plain text and a target cursor byte offset.
///
/// Selects the first positive tabstop (`$1`, else `$2`, ...) if present,
/// otherwise `$0`, otherwise the end of the expanded text. Placeholder defaults
/// (e.g. `${1:arg}`) are omitted so insert-mode typing enters arguments directly.
#[must_use]
pub(super) fn expand_lsp_snippet(snippet: &str) -> ExpandedSnippet {
    let mut parser = SnippetParser::new(snippet);
    let _ = parser.parse_until(false, true);
    let cursor_offset = parser.cursor.resolve(parser.out.len());
    ExpandedSnippet {
        text: parser.out,
        cursor_offset,
    }
}

/// Indents subsequent lines of a multiline snippet with `line_indent`,
/// keeping `cursor_offset` aligned to the same logical position.
#[must_use]
pub(super) fn indent_multiline_snippet(
    expanded: ExpandedSnippet,
    line_indent: &str,
) -> ExpandedSnippet {
    if line_indent.is_empty() || !expanded.text.contains('\n') {
        return expanded;
    }
    let newlines = expanded.text.bytes().filter(|&b| b == b'\n').count();
    let mut text = String::with_capacity(expanded.text.len() + newlines * line_indent.len());
    let mut cursor_offset = expanded.cursor_offset;
    for (idx, ch) in expanded.text.char_indices() {
        text.push(ch);
        if ch == '\n' {
            text.push_str(line_indent);
            if idx < expanded.cursor_offset {
                cursor_offset = cursor_offset.saturating_add(line_indent.len());
            }
        }
    }
    ExpandedSnippet {
        text,
        cursor_offset,
    }
}

pub(super) fn trailing_identifier(before: &str) -> &str {
    let mut start = before.len();
    for (idx, ch) in before.char_indices().rev() {
        if ch.is_alphanumeric() || ch == '_' {
            start = idx;
        } else {
            break;
        }
    }
    &before[start..]
}

fn completion_item_matches(item: &CompletionItem, prev_item: &CompletionItem) -> bool {
    if item.label != prev_item.label || item.kind != prev_item.kind {
        return false;
    }
    match (&item.data, &prev_item.data) {
        (Some(a), Some(b)) => a == b,
        (None, None) => match (&item.detail, &prev_item.detail) {
            (Some(a), Some(b)) => a == b,
            (None, None) => {
                item.filter_text == prev_item.filter_text
                    && item.insert_text == prev_item.insert_text
                    && item.text_edit == prev_item.text_edit
            }
            _ => false,
        },
        _ => false,
    }
}

fn completion_filter_keys(items: &[CompletionItem]) -> Vec<String> {
    items
        .iter()
        .map(|item| {
            item.filter_text
                .as_deref()
                .unwrap_or(&item.label)
                .to_lowercase()
        })
        .collect()
}

fn filter_completion_items(
    items: &[CompletionItem],
    lowercase_keys: &[String],
    prefix: &str,
) -> Vec<usize> {
    if prefix.is_empty() {
        return (0..items.len()).collect();
    }
    let needle: Vec<char> = prefix.chars().flat_map(|c| c.to_lowercase()).collect();
    let mut prefix_matches = Vec::new();
    let mut fuzzy_matches = Vec::new();

    for (idx, key) in lowercase_keys.iter().enumerate() {
        let mut chars = key.chars();
        let starts_with = needle
            .iter()
            .all(|&expected| chars.next() == Some(expected));
        if starts_with {
            prefix_matches.push(idx);
        } else if is_subsequence_lower(&needle, key) {
            fuzzy_matches.push(idx);
        }
    }

    prefix_matches.extend(fuzzy_matches);
    prefix_matches
}

fn is_subsequence_lower(needle: &[char], text: &str) -> bool {
    let mut n_idx = 0;
    for ch in text.chars() {
        if n_idx < needle.len() && ch == needle[n_idx] {
            n_idx += 1;
        }
    }
    n_idx == needle.len()
}

/// Finds the byte boundary in `label` whose `.to_lowercase()` expansion matches
/// `prefix_lower` exactly, handling non-1:1 Unicode case folding (such as `'İ'`).
fn prefix_highlight_split_byte(label: &str, prefix_lower: &str) -> Option<usize> {
    if prefix_lower.is_empty() {
        return None;
    }
    let target = prefix_lower.as_bytes();
    let mut matched = 0usize;
    let mut buf = [0u8; 4];
    for (byte_idx, ch) in label.char_indices() {
        if matched == target.len() {
            return Some(byte_idx);
        }
        for lower_ch in ch.to_lowercase() {
            let encoded = lower_ch.encode_utf8(&mut buf).as_bytes();
            if matched + encoded.len() > target.len()
                || &target[matched..matched + encoded.len()] != encoded
            {
                return None;
            }
            matched += encoded.len();
        }
    }
    if matched == target.len() {
        Some(label.len())
    } else {
        None
    }
}

fn completion_kind_badge(kind: Option<CompletionItemKind>) -> (&'static str, Color) {
    match kind {
        Some(CompletionItemKind::Function) => ("fn ", theme::ACCENT),
        Some(CompletionItemKind::Method) => ("mth", theme::CYAN),
        Some(CompletionItemKind::Constructor) => ("new", theme::TEAL),
        Some(CompletionItemKind::Field) => ("fld", theme::PURPLE),
        Some(CompletionItemKind::Property) => ("prp", theme::PURPLE),
        Some(CompletionItemKind::EnumMember) => ("mem", theme::PURPLE),
        Some(CompletionItemKind::Variable) => ("var", theme::GREEN),
        Some(CompletionItemKind::Constant) => ("cst", theme::TEAL),
        Some(CompletionItemKind::Value) => ("val", theme::GREEN),
        Some(CompletionItemKind::Struct) => ("str", theme::YELLOW),
        Some(CompletionItemKind::Class) => ("cls", theme::YELLOW),
        Some(CompletionItemKind::Interface) => ("trt", theme::YELLOW),
        Some(CompletionItemKind::Enum) => ("enm", theme::YELLOW),
        Some(CompletionItemKind::TypeParameter) => ("typ", theme::ORANGE),
        Some(CompletionItemKind::Module) => ("mod", theme::CYAN),
        Some(CompletionItemKind::File) => ("fil", theme::CYAN),
        Some(CompletionItemKind::Folder) => ("dir", theme::CYAN),
        Some(CompletionItemKind::Keyword) => ("kw ", theme::RED),
        Some(CompletionItemKind::Operator) => ("op ", theme::RED),
        Some(CompletionItemKind::Snippet) => ("snp", theme::TEAL),
        Some(CompletionItemKind::Unit) => ("unt", theme::TEXT_MUTED),
        Some(CompletionItemKind::Color) => ("clr", theme::PINK),
        Some(CompletionItemKind::Reference) => ("ref", theme::TEXT_MUTED),
        Some(CompletionItemKind::Event) => ("evt", theme::ORANGE),
        Some(CompletionItemKind::Text) => ("txt", theme::TEXT_MUTED),
        Some(CompletionItemKind::Custom(_)) | None => (" · ", theme::TEXT_DIM),
    }
}

fn is_completion_deprecated(item: &CompletionItem) -> bool {
    item.tags
        .as_ref()
        .is_some_and(|tags| tags.contains(&CompletionItemTag::Deprecated))
}

fn completion_inline_detail(item: &CompletionItem) -> Option<&str> {
    item.detail.as_deref().or_else(|| {
        item.label_details
            .as_ref()
            .and_then(|ld| ld.description.as_deref())
    })
}

fn completion_item_inner_width(item: &CompletionItem) -> usize {
    let label_w = fast_str_width(&App::sanitize_single_line(&item.label));
    let label_detail_w = item
        .label_details
        .as_ref()
        .and_then(|ld| ld.detail.as_deref())
        .map_or(0, |d| fast_str_width(&App::sanitize_single_line(d)));
    let detail_w = completion_inline_detail(item).map_or(0, |d| {
        let sanitized = App::sanitize_single_line(d);
        if sanitized.is_empty() {
            0
        } else {
            fast_str_width(&sanitized).min(28) + 2
        }
    });
    // 1 left pad + 3 badge + 1 space + label + label_details + detail + 1 right pad
    1 + 3 + 1 + label_w + label_detail_w + detail_w + 1
}

fn compute_completion_popup_inner_width(items: &[CompletionItem], indices: &[usize]) -> usize {
    indices
        .iter()
        .filter_map(|&idx| items.get(idx))
        .map(completion_item_inner_width)
        .max()
        .unwrap_or(18)
        .clamp(22, 62)
}

fn cached_completion_doc_entry_in(
    doc_lines_cache: &mut Option<DocLinesCache>,
    completion_doc_cache: &mut Option<CompletionDocCacheEntry>,
    next_generation: &mut u64,
    item: &CompletionItem,
    loading_state: DocLoadingState,
    inner_width: usize,
) -> (Rc<crate::text::ReadOnlyText>, u64) {
    let show_loading = loading_state == DocLoadingState::Loading;
    let (badge, badge_color) = completion_kind_badge(item.kind);
    let doc_key = item.documentation.as_ref().map(ui::documentation_parts);
    if let Some(entry) = completion_doc_cache.as_ref() {
        let k = &entry.key;
        let doc_matches = match (&k.doc, doc_key) {
            (None, None) => true,
            (Some((cached_raw, cached_md)), Some((raw, md))) => {
                cached_raw.as_str() == raw && *cached_md == md
            }
            _ => false,
        };
        if k.badge == badge
            && k.badge_color == badge_color
            && k.label == item.label
            && k.detail == item.detail
            && doc_matches
            && k.show_loading == show_loading
            && k.inner_width == inner_width
        {
            return (Rc::clone(&entry.text), entry.generation);
        }
    }
    let formatted_doc = item
        .documentation
        .as_ref()
        .map(|doc| ui::formatted_doc_text_cached_in(doc_lines_cache, doc));
    let text = Rc::new(build_completion_doc_buffer_with_formatted(
        item,
        formatted_doc.as_deref(),
        loading_state,
        inner_width,
    ));
    let generation = *next_generation;
    *next_generation = next_generation.wrapping_add(1).max(1);
    *completion_doc_cache = Some(CompletionDocCacheEntry {
        key: CompletionDocCacheKey {
            badge,
            badge_color,
            label: item.label.clone(),
            detail: item.detail.clone(),
            doc: doc_key.map(|(raw, md)| (raw.to_string(), md)),
            show_loading,
            inner_width,
        },
        text: Rc::clone(&text),
        generation,
    });
    (text, generation)
}

fn build_completion_doc_buffer_with_formatted(
    item: &CompletionItem,
    formatted_doc: Option<&crate::text::ReadOnlyText>,
    loading_state: DocLoadingState,
    inner_width: usize,
) -> crate::text::ReadOnlyText {
    use crate::render::decorations::StyledTextBuilder;
    let mut builder = StyledTextBuilder::new();
    let (badge, badge_color) = completion_kind_badge(item.kind);
    let badge_style = Style::default()
        .fg(badge_color)
        .add_modifier(Modifier::BOLD);
    let label_style = Style::default()
        .fg(theme::TEXT_BRIGHT)
        .add_modifier(Modifier::BOLD);
    let sanitized_label = App::sanitize_single_line(&item.label);
    builder.push_line_segments(&[
        (badge, badge_style),
        (" ", Style::default()),
        (sanitized_label.as_ref(), label_style),
    ]);
    if let Some(ref detail) = item.detail {
        let sanitized_detail = App::sanitize_single_line(detail);
        if !sanitized_detail.is_empty() {
            builder.push_styled_line(&sanitized_detail, Style::default().fg(theme::ACCENT_BRIGHT));
        }
    }
    let divider_style = Style::default().fg(theme::BORDER);
    if let Some(formatted) = formatted_doc {
        if inner_width > 0 {
            builder.push_styled_line(&"─".repeat(inner_width), divider_style);
        }
        builder.push_styled_text(formatted);
    } else if let Some(ref doc) = item.documentation {
        if inner_width > 0 {
            builder.push_styled_line(&"─".repeat(inner_width), divider_style);
        }
        let formatted = ui::documentation_to_read_only(doc);
        builder.push_styled_text(&formatted);
    } else if loading_state == DocLoadingState::Loading {
        if inner_width > 0 {
            builder.push_styled_line(&"─".repeat(inner_width), divider_style);
        }
        builder.push_styled_line(
            "Loading documentation...",
            Style::default()
                .fg(theme::TEXT_DIM)
                .add_modifier(Modifier::ITALIC),
        );
    }
    builder.finish()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crossterm::event::KeyModifiers;
    use gen_lsp_types::{Documentation, MarkupContent, MarkupKind};
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};

    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn buffer_all_text(buf: &Buffer) -> String {
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn item(label: &str) -> CompletionItem {
        CompletionItem {
            label: label.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn default_session_is_closed_and_inert() {
        let mut session = CompletionSession::new();
        assert!(!session.is_active());
        assert!(!session.is_open());
        assert!(!session.is_pending());
        assert!(!session.is_docs_focused());
        assert!(!session.popup_visible());
        assert_eq!(session.loading_deadline(), None);
        assert_eq!(session.doc_pane_dims(), None);
        assert_eq!(session.close(), CompletionCancels::NONE);
        assert!(matches!(
            session.plan_resolve_selected(),
            CompletionResolvePlan::None
        ));
        let accepted = session.accept_selected();
        assert!(accepted.item.is_none());
        assert!(!accepted.cancel_resolve);
        assert!(!session.handle_docs_paste("ignored"));
    }

    #[test]
    fn pending_and_open_cancel_semantics_and_accept_skips_completion_cancel() {
        let mut session = CompletionSession::new();

        // Pending -> close cancels completion only.
        session.begin_fetch(CompletionTriggerSource::Manual);
        assert!(session.is_pending());
        assert_eq!(
            session.close(),
            CompletionCancels {
                cancel_completion: true,
                cancel_resolve: false,
            }
        );

        // Pending -> clear drops state without cancels.
        session.begin_fetch(CompletionTriggerSource::Character);
        session.clear();
        assert!(!session.is_active());

        // Open with pending resolve -> Esc via handle_list_key closes and reports resolve cancel once.
        session.begin_fetch(CompletionTriggerSource::Manual);
        assert_eq!(
            session.on_items_received(vec![item("alpha"), item("beta")], false, "", Mode::Insert),
            CompletionReceiveOutcome::Opened
        );
        session.begin_resolve(0);
        let esc_outcome = session.handle_list_key(key(KeyCode::Esc), &mut None);
        assert!(matches!(
            esc_outcome,
            CompletionListKeyOutcome::Close(c) if !c.completion() && c.resolve()
        ));
        assert!(!session.is_active());
        assert_eq!(session.close(), CompletionCancels::NONE);

        // Accept with pending resolve -> cancels resolve only, returns selected item.
        session.begin_fetch(CompletionTriggerSource::Manual);
        session.on_items_received(vec![item("first"), item("second")], false, "", Mode::Insert);
        session.begin_resolve(0);
        let accepted = session.accept_selected();
        assert_eq!(accepted.item.map(|i| i.label), Some("first".to_string()));
        assert!(accepted.cancel_resolve);
        assert!(!session.is_active());
    }

    #[test]
    fn refilter_empty_closes_and_reports_pending_resolve_cancel() {
        let mut session = CompletionSession::new();
        session.begin_fetch(CompletionTriggerSource::Manual);
        session.on_items_received(vec![item("println")], false, "", Mode::Insert);
        session.begin_resolve(0);
        let outcome = session.on_ident_char("zzz");
        assert_eq!(
            outcome,
            CompletionEditOutcome::Close(CompletionCancels {
                cancel_completion: false,
                cancel_resolve: true,
            })
        );
        assert!(!session.is_active());
    }

    #[test]
    fn list_navigation_wraps_and_clamps_scroll_with_shared_popup_max_visible() {
        let mut session = CompletionSession::new();
        let items: Vec<CompletionItem> = (0..(POPUP_MAX_VISIBLE + 3))
            .map(|i| item(&format!("item_{i:02}")))
            .collect();
        session.begin_fetch(CompletionTriggerSource::Manual);
        session.on_items_received(items, false, "", Mode::Insert);

        // Up from 0 wraps to last item.
        assert!(matches!(
            session.handle_list_key(key(KeyCode::Up), &mut None),
            CompletionListKeyOutcome::SelectionChanged
        ));
        assert_eq!(session.selected_index(), Some(POPUP_MAX_VISIBLE + 2));

        // Down wraps back to 0.
        assert!(matches!(
            session.handle_list_key(key(KeyCode::Down), &mut None),
            CompletionListKeyOutcome::SelectionChanged
        ));
        assert_eq!(session.selected_index(), Some(0));

        // Move past POPUP_MAX_VISIBLE and verify rendered popup shows latest item.
        for _ in 0..=POPUP_MAX_VISIBLE {
            session.handle_list_key(key(KeyCode::Down), &mut None);
        }
        assert_eq!(session.selected_index(), Some(POPUP_MAX_VISIBLE + 1));
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let anchor = CompletionAnchor {
            text_area: Rect::new(4, 2, 76, 17),
            cursor_col: 0,
            cursor_row: 0,
        };
        terminal
            .draw(|frame| {
                session.draw(
                    frame,
                    frame.area(),
                    anchor,
                    "",
                    None,
                    CursorVisibility::Hidden,
                );
            })
            .unwrap();
        let rendered = buffer_all_text(terminal.backend().buffer());
        assert!(rendered.contains(&format!("item_{:02}", POPUP_MAX_VISIBLE + 1)));
    }

    #[test]
    fn docs_focus_and_render_with_shared_doc_lines_cache() {
        let mut session = CompletionSession::new();
        let mut shared_cache = None;
        let doc = Documentation::MarkupContent(MarkupContent {
            kind: MarkupKind::Markdown,
            value: "# Heading\n\nBody text.".to_string(),
        });
        session.begin_fetch(CompletionTriggerSource::Manual);
        session.on_items_received(
            vec![CompletionItem {
                label: "alpha".to_string(),
                kind: Some(CompletionItemKind::Function),
                detail: Some("fn alpha()".to_string()),
                documentation: Some(doc),
                ..Default::default()
            }],
            false,
            "",
            Mode::Insert,
        );

        let anchor = CompletionAnchor {
            text_area: Rect::new(4, 2, 76, 17),
            cursor_col: 0,
            cursor_row: 0,
        };
        let area = Rect::new(0, 0, 80, 24);
        let doc_rect = session.prepare_frame(&mut shared_cache, area, anchor);
        assert!(doc_rect.is_some());
        assert!(shared_cache.is_some(), "shared doc_lines_cache populated");

        // F2 focuses docs pane; hint updates accordingly.
        assert!(!session.is_docs_focused());
        assert!(session.footer_hint().0.contains("(F2) focus docs"));
        session.handle_list_key(key(KeyCode::F(2)), &mut shared_cache);
        assert!(session.is_docs_focused());
        assert!(session.footer_hint().0.contains("(F2/Esc) list"));

        // Render both popup and focused docs pane.
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| {
                session.draw(
                    frame,
                    area,
                    anchor,
                    "al",
                    doc_rect,
                    CursorVisibility::Visible,
                );
            })
            .unwrap();
        let text = buffer_all_text(terminal.backend().buffer());
        assert!(text.contains("Completions (1/1)"), "got:\n{text}");
        assert!(text.contains("alpha"), "got:\n{text}");
        assert!(text.contains("Docs [RO] (focused)"), "got:\n{text}");
        assert!(text.contains("Heading"), "got:\n{text}");

        // Second F2 unfocuses docs.
        session.handle_docs_key(key(KeyCode::F(2)), &mut shared_cache);
        assert!(!session.is_docs_focused());
    }

    #[test]
    fn loading_deadline_and_cancel_clear_resolve_state() {
        let mut session = CompletionSession::new();
        session.begin_fetch(CompletionTriggerSource::Manual);
        session.on_items_received(vec![item("slow")], false, "", Mode::Insert);
        session.begin_resolve(0);
        assert!(session.loading_deadline().is_some());

        // After DOC_LOADING_DELAY, deadline passes and on_cancelled_or_failed reports visible loading.
        session.set_resolve_started_at_for_test(Some(
            Instant::now()
                .checked_sub(DOC_LOADING_DELAY + Duration::from_millis(50))
                .expect("clock uptime"),
        ));
        assert_eq!(session.loading_deadline(), None);
        assert_eq!(
            session.on_cancelled_or_failed(LspRequestKind::CompletionResolve),
            CompletionCancelOutcome::ResolveCleared {
                had_visible_loading: true,
            }
        );
        assert_eq!(session.pending_resolve_idx(), None);
        assert!(!session.has_resolve_started_at());
    }

    #[test]
    fn on_items_received_preserves_filter_keys_invariant_and_filters_fuzzy() {
        let items = vec![
            item("MyStruct"),
            item("foo_bar_baz"),
            CompletionItem {
                label: "println!".to_string(),
                filter_text: Some("println".to_string()),
                ..Default::default()
            },
        ];
        let keys = completion_filter_keys(&items);
        assert_eq!(
            keys,
            vec![
                "mystruct".to_string(),
                "foo_bar_baz".to_string(),
                "println".to_string()
            ]
        );
        assert_eq!(filter_completion_items(&items, &keys, "mys"), vec![0]);
        assert_eq!(filter_completion_items(&items, &keys, "fbb"), vec![1]);
        assert!(filter_completion_items(&items, &keys, "zzz").is_empty());
    }

    #[test]
    fn prefix_highlight_handles_non_1_to_1_unicode_case_folding() {
        let label = "İnfo";
        let prefix_lower: String = "i\u{0307}n"
            .chars()
            .flat_map(|c| c.to_lowercase())
            .collect();
        let split = prefix_highlight_split_byte(label, &prefix_lower);
        assert_eq!(split, Some("İn".len()));
        assert_eq!(&label[..split.unwrap()], "İn");
        assert_eq!(&label[split.unwrap()..], "fo");

        let label2 = "i\u{0307}nfo";
        let prefix_lower2: String = "İn".chars().flat_map(|c| c.to_lowercase()).collect();
        let split2 = prefix_highlight_split_byte(label2, &prefix_lower2);
        assert_eq!(split2, Some("i\u{0307}n".len()));
        assert_eq!(&label2[..split2.unwrap()], "i\u{0307}n");

        assert_eq!(prefix_highlight_split_byte("İnfo", "i"), None);
    }

    #[test]
    fn cached_doc_buffer_reuses_rc_across_frames_and_invalidates_on_width_change() {
        let mut session = CompletionSession::new();
        let mut doc_lines_cache = None;
        let doc_item = CompletionItem {
            label: "println!".to_string(),
            detail: Some("macro_rules! println".to_string()),
            documentation: Some(Documentation::MarkupContent(MarkupContent {
                kind: MarkupKind::Markdown,
                value: "# Title\n\nPrints to `stdout`.".to_string(),
            })),
            ..Default::default()
        };

        let first =
            session.cached_doc_buffer(&mut doc_lines_cache, &doc_item, DocLoadingState::Idle, 40);
        let second =
            session.cached_doc_buffer(&mut doc_lines_cache, &doc_item, DocLoadingState::Idle, 40);
        assert!(Rc::ptr_eq(&first, &second));

        let resized =
            session.cached_doc_buffer(&mut doc_lines_cache, &doc_item, DocLoadingState::Idle, 30);
        assert!(!Rc::ptr_eq(&first, &resized));
    }

    #[test]
    fn on_items_received_sorts_by_sort_text_when_present() {
        let mut session = CompletionSession::new();
        session.begin_fetch(CompletionTriggerSource::Manual);
        assert_eq!(
            session.on_items_received(
                vec![
                    CompletionItem {
                        label: "String".to_string(),
                        kind: Some(CompletionItemKind::EnumMember),
                        sort_text: Some("7fffffec".to_string()),
                        detail: Some(
                            "(use gen_lsp_types::ChangeNotifications::String)".to_string()
                        ),
                        ..Default::default()
                    },
                    CompletionItem {
                        label: "String".to_string(),
                        kind: Some(CompletionItemKind::Struct),
                        sort_text: Some("7fffffe7".to_string()),
                        ..Default::default()
                    },
                ],
                false,
                "Str",
                Mode::Insert,
            ),
            CompletionReceiveOutcome::Opened
        );
        let items = session.items().unwrap();
        assert_eq!(items[0].kind, Some(CompletionItemKind::Struct));
        assert_eq!(items[1].kind, Some(CompletionItemKind::EnumMember));

        // Verify `String::` places `new` before trait auto-import methods.
        session.begin_fetch(CompletionTriggerSource::Character);
        assert_eq!(
            session.on_items_received(
                vec![
                    CompletionItem {
                        label: "stylize".to_string(),
                        sort_text: Some("7ffffff8".to_string()),
                        ..Default::default()
                    },
                    CompletionItem {
                        label: "new".to_string(),
                        sort_text: Some("7fffffd8".to_string()),
                        ..Default::default()
                    },
                ],
                false,
                "",
                Mode::Insert,
            ),
            CompletionReceiveOutcome::Opened
        );
        let items = session.items().unwrap();
        assert_eq!(items[0].label, "new");
        assert_eq!(items[1].label, "stylize");

        // When no item provides `sort_text`, server order is preserved.
        let mut unsorted_session = CompletionSession::new();
        unsorted_session.begin_fetch(CompletionTriggerSource::Manual);
        unsorted_session.on_items_received(
            vec![item("zeta"), item("alpha")],
            false,
            "",
            Mode::Insert,
        );
        let unsorted_items = unsorted_session.items().unwrap();
        assert_eq!(unsorted_items[0].label, "zeta");
        assert_eq!(unsorted_items[1].label, "alpha");
    }

    #[test]
    fn trigger_char_respects_server_triggers_and_defaults() {
        assert!(CompletionSession::is_trigger_char('.', None));
        assert!(CompletionSession::is_trigger_char(':', None));
        assert!(!CompletionSession::is_trigger_char('a', None));
        let custom = vec!["/".to_string(), "@".to_string()];
        assert!(CompletionSession::is_trigger_char('/', Some(&custom)));
        assert!(!CompletionSession::is_trigger_char('.', Some(&custom)));
    }

    #[test]
    fn expand_lsp_snippet_positions_cursor_for_zero_and_multi_arg_functions() {
        // 0-arg functions place cursor after `)` (or trailing `;`).
        assert_eq!(
            expand_lsp_snippet("new()$0"),
            ExpandedSnippet {
                text: "new()".to_string(),
                cursor_offset: 5,
            }
        );
        assert_eq!(
            expand_lsp_snippet("zero()"),
            ExpandedSnippet {
                text: "zero()".to_string(),
                cursor_offset: 6,
            }
        );
        assert_eq!(
            expand_lsp_snippet("clear();$0"),
            ExpandedSnippet {
                text: "clear();".to_string(),
                cursor_offset: 8,
            }
        );

        // Functions needing arguments place cursor inside `()`.
        assert_eq!(
            expand_lsp_snippet("with_capacity($0)"),
            ExpandedSnippet {
                text: "with_capacity()".to_string(),
                cursor_offset: "with_capacity(".len(),
            }
        );
        assert_eq!(
            expand_lsp_snippet("push_str($0);"),
            ExpandedSnippet {
                text: "push_str();".to_string(),
                cursor_offset: "push_str(".len(),
            }
        );
        // gopls style empty placeholder `${1:}`
        assert_eq!(
            expand_lsp_snippet("one(${1:})"),
            ExpandedSnippet {
                text: "one()".to_string(),
                cursor_offset: "one(".len(),
            }
        );
        // Positive tabstop takes precedence over `$0`.
        assert_eq!(
            expand_lsp_snippet("one($1)$0"),
            ExpandedSnippet {
                text: "one()".to_string(),
                cursor_offset: "one(".len(),
            }
        );
        // Placeholder default text is omitted so insert typing enters args directly.
        assert_eq!(
            expand_lsp_snippet("one(${1:int x})"),
            ExpandedSnippet {
                text: "one()".to_string(),
                cursor_offset: "one(".len(),
            }
        );
        assert_eq!(
            expand_lsp_snippet("Some(${1:()})$0"),
            ExpandedSnippet {
                text: "Some()".to_string(),
                cursor_offset: "Some(".len(),
            }
        );
        // Nested placeholders and escaped braces inside placeholder.
        assert_eq!(
            expand_lsp_snippet(r"foo(${1:bar(${2:baz})})$0"),
            ExpandedSnippet {
                text: "foo()".to_string(),
                cursor_offset: "foo(".len(),
            }
        );
        assert_eq!(
            expand_lsp_snippet(r"foo(${1:a\}b})"),
            ExpandedSnippet {
                text: "foo()".to_string(),
                cursor_offset: "foo(".len(),
            }
        );
        // Multi-argument function snippets (as emitted by typescript-language-server)
        // collapse empty comma-separated placeholder lists into `()` with cursor inside.
        assert_eq!(
            expand_lsp_snippet("renderCard(${1:title}, ${2:count})$0"),
            ExpandedSnippet {
                text: "renderCard()".to_string(),
                cursor_offset: "renderCard(".len(),
            }
        );
        assert_eq!(
            expand_lsp_snippet("threeArgs(${1:a}, ${2:b}, ${3:c})$0"),
            ExpandedSnippet {
                text: "threeArgs()".to_string(),
                cursor_offset: "threeArgs(".len(),
            }
        );
        assert_eq!(
            expand_lsp_snippet("optArgs(${1:a}, ${2:b}$3)$0"),
            ExpandedSnippet {
                text: "optArgs()".to_string(),
                cursor_offset: "optArgs(".len(),
            }
        );
        // Non-empty literal arguments inside `()` are preserved.
        assert_eq!(
            expand_lsp_snippet("call(fixed, ${1:arg})$0"),
            ExpandedSnippet {
                text: "call(fixed, )".to_string(),
                cursor_offset: "call(fixed, ".len(),
            }
        );
    }

    #[test]
    fn on_item_resolved_merges_resolved_snippet_insert_text_and_text_edit() {
        use gen_lsp_types::{
            CompletionItemTextEdit, InsertTextFormat, InsertTextMode, Position as LspPosition,
            Range as LspRange, TextEdit,
        };

        let mut session = CompletionSession::new();
        session.open_for_test(vec![CompletionItem {
            label: "renderCard".to_string(),
            kind: Some(CompletionItemKind::Function),
            insert_text_format: Some(InsertTextFormat::Snippet),
            ..Default::default()
        }]);
        assert!(matches!(
            session.plan_resolve_selected(),
            CompletionResolvePlan::Request { item_idx: 0, .. }
        ));
        session.begin_resolve(0);

        let edit = CompletionItemTextEdit::TextEdit(TextEdit::new(
            LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 6)),
            "renderCard(${1:title}, ${2:count})$0".to_string(),
        ));
        let changed = session.on_item_resolved(CompletionItem {
            label: "renderCard".to_string(),
            insert_text: Some("renderCard(${1:title}, ${2:count})$0".to_string()),
            insert_text_format: Some(InsertTextFormat::Snippet),
            insert_text_mode: Some(InsertTextMode::AsIs),
            text_edit: Some(edit.clone()),
            ..Default::default()
        });
        assert!(changed);

        let accepted = session.accept_selected().item.expect("selected item");
        assert_eq!(
            accepted.insert_text.as_deref(),
            Some("renderCard(${1:title}, ${2:count})$0")
        );
        assert_eq!(accepted.insert_text_format, Some(InsertTextFormat::Snippet));
        assert_eq!(accepted.insert_text_mode, Some(InsertTextMode::AsIs));
        assert_eq!(accepted.text_edit, Some(edit));
    }

    #[test]
    fn expand_lsp_snippet_handles_escapes_choices_variables_duplicates_and_malformed() {
        // Non-snippet escapes like `\n` stay literal; snippet escapes `\$`, `\\`, `\}` unescape.
        assert_eq!(
            expand_lsp_snippet(r#"printf("hi\n");$0"#),
            ExpandedSnippet {
                text: r#"printf("hi\n");"#.to_string(),
                cursor_offset: r#"printf("hi\n");"#.len(),
            }
        );
        assert_eq!(
            expand_lsp_snippet(r"cost(\$5, \\, \})$0"),
            ExpandedSnippet {
                text: r"cost($5, \, })".to_string(),
                cursor_offset: r"cost($5, \, })".len(),
            }
        );
        // Duplicate `$0` picks first occurrence.
        assert_eq!(
            expand_lsp_snippet(r#"eprintln!("$0 = {:?}", $0);"#),
            ExpandedSnippet {
                text: r#"eprintln!(" = {:?}", );"#.to_string(),
                cursor_offset: r#"eprintln!(""#.len(),
            }
        );
        // Choices, variables, and variable defaults.
        assert_eq!(
            expand_lsp_snippet("vis(${1|pub,priv|})"),
            ExpandedSnippet {
                text: "vis()".to_string(),
                cursor_offset: "vis(".len(),
            }
        );
        assert_eq!(
            expand_lsp_snippet("file(${TM_FILENAME:default.rs})$0"),
            ExpandedSnippet {
                text: "file(default.rs)".to_string(),
                cursor_offset: "file(default.rs)".len(),
            }
        );
        assert_eq!(
            expand_lsp_snippet("var($UNKNOWN_VAR)$0"),
            ExpandedSnippet {
                text: "var()".to_string(),
                cursor_offset: "var()".len(),
            }
        );
        // Malformed unclosed `${` falls back to literal text without panicking.
        assert_eq!(
            expand_lsp_snippet("foo(${1:unclosed"),
            ExpandedSnippet {
                text: "foo(${1:unclosed".to_string(),
                cursor_offset: "foo(${1:unclosed".len(),
            }
        );
    }

    #[test]
    fn indent_multiline_snippet_shifts_cursor_only_for_preceding_newlines() {
        let loop_snip = indent_multiline_snippet(expand_lsp_snippet("loop {\n    $0\n}"), "    ");
        assert_eq!(loop_snip.text, "loop {\n        \n    }");
        assert_eq!(loop_snip.cursor_offset, "loop {\n        ".len());

        let if_snip = indent_multiline_snippet(expand_lsp_snippet("if $1 {\n    $0\n}"), "    ");
        assert_eq!(if_snip.text, "if  {\n        \n    }");
        assert_eq!(if_snip.cursor_offset, "if ".len());
    }
}
