use std::borrow::Cow;
use std::time::Instant;

use gen_lsp_types::{
    CodeActionProvider, CompletionContext, CompletionItem, CompletionParams, CompletionTriggerKind,
    Diagnostic, DocumentFormattingProvider, FormattingOptions, MessageType, Save, TextEdit, Uri,
};
use lsp_server::Notification;

use super::*;

/// Maximum number of lines scanned when inferring indentation settings for formatting.
const INDENT_SCAN_MAX_LINES: usize = 200;
/// Minimum inner content width (excluding border padding) for the hover popup.
const HOVER_MIN_INNER_WIDTH: usize = 28;
/// Maximum inner content width (excluding border padding) for the hover popup.
const HOVER_MAX_INNER_WIDTH: usize = 76;
/// Horizontal border padding added to the hover popup width.
const HOVER_BORDER_WIDTH: usize = 2;
/// Minimum height in rows for the hover popup.
const HOVER_MIN_HEIGHT: usize = 1;
/// Maximum height in rows for the hover popup.
const HOVER_MAX_HEIGHT: usize = 14;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DiagnosticDirection {
    Next,
    Prev,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CursorPlacement {
    PreserveLineCol,
    TrackByteOffset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApplyEditsOutcome {
    Applied,
    NoOp,
    OverlappingRejected,
}

impl App {
    pub(super) fn pending_doc_loading_deadline(&self) -> Option<Instant> {
        if self.documents.is_empty() || self.screen != Screen::Editor {
            return None;
        }
        let CompletionUiState::Open(ref state) = self.active_file().completion else {
            return None;
        };
        let &selected_idx = state.filtered_indices.get(state.selected)?;
        if state.pending_resolve_idx != Some(selected_idx) {
            return None;
        }
        let started = self.active_file().completion_resolve_started_at?;
        let deadline = started + DOC_LOADING_DELAY;
        (Instant::now() < deadline).then_some(deadline)
    }
    pub(super) fn byte_offset_to_lsp_position(&self, byte_offset: usize) -> LspPosition {
        let tree = self.active_buffer().tree();
        let clamped = byte_offset.min(tree.get_tree_len());
        let (line, line_start) = tree.get_line_and_offset_at(clamped);
        let col = tree.utf16_len_in_range(line_start, clamped);
        LspPosition::new(u32::try_from(line).unwrap_or(u32::MAX), col)
    }
    pub(super) fn byte_offset_to_ts_point(&self, byte_offset: usize) -> Point {
        let tree = self.active_buffer().tree();
        let clamped = byte_offset.min(tree.get_tree_len());
        let (line, line_start) = tree.get_line_and_offset_at(clamped);
        Point::new(line, clamped.saturating_sub(line_start))
    }
    pub(super) fn lsp_position_to_byte_offset(&self, pos: LspPosition) -> usize {
        self.active_buffer().tree().utf16_col_to_byte_offset(
            usize::try_from(pos.line).unwrap_or(usize::MAX),
            pos.character,
        )
    }
    pub(super) fn document_sync_kind(&self) -> TextDocumentSyncKind {
        match self
            .server_capabilities
            .as_ref()
            .and_then(|caps| caps.text_document_sync.as_ref())
        {
            Some(TextDocumentSync::Kind(kind)) => *kind,
            Some(TextDocumentSync::Options(opts)) => {
                opts.change.unwrap_or(TextDocumentSyncKind::None)
            }
            None => TextDocumentSyncKind::Incremental,
        }
    }
    pub(super) fn supports_document_sync(&self) -> bool {
        self.document_sync_kind() != TextDocumentSyncKind::None
    }
    pub(super) fn send_lsp_notification(&self, method: &str, params: serde_json::Value) -> bool {
        let Some(ref tx) = self.to_lsp_tx else {
            return false;
        };
        tx.send(ToLspMessage::Notification(Notification {
            method: method.to_string(),
            params,
        }))
        .is_ok()
    }
    fn send_lsp_request(
        &mut self,
        method: &str,
        params: serde_json::Value,
        kind: LspRequestKind,
    ) -> bool {
        if self.to_lsp_tx.is_none() {
            self.set_lsp_status("LSP not ready", MessageType::Warning);
            return false;
        }
        let token = self.track_lsp_request(kind);
        let sent = self.to_lsp_tx.as_ref().is_some_and(|tx| {
            tx.send(ToLspMessage::Request {
                method: method.to_string(),
                params,
                kind,
                token,
            })
            .is_ok()
        });
        if !sent {
            self.pending_lsp_requests.remove(&kind);
            self.set_lsp_status("LSP not ready", MessageType::Warning);
            return false;
        }
        true
    }
    pub(super) fn lsp_did_open(&mut self) {
        if self.documents.is_empty() || self.screen != Screen::Editor {
            return;
        }
        let Some(language_id) = language_id_for_path(&self.active_file().file_path) else {
            return;
        };
        let Some(expected_command) =
            crate::rust_ide_features_setup::language_server_command(language_id)
        else {
            return;
        };
        if let Some(ref session) = self.lsp_session
            && session.command != expected_command
        {
            return;
        }
        if self.active_file().document_opened {
            return;
        }
        let Some(ref uri) = self.active_file().document_uri else {
            return;
        };
        if self.to_lsp_tx.is_none() {
            return;
        }
        let mut text = String::with_capacity(self.active_buffer().tree().get_tree_len());
        self.active_buffer().tree().get_text(&mut text);
        let params = DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: language_id.into(),
                version: self.active_file().document_version,
                text,
            },
        };
        if serde_json::to_value(params)
            .is_ok_and(|params| self.send_lsp_notification("textDocument/didOpen", params))
        {
            self.active_file_mut().document_opened = true;
        }
    }
    pub(super) fn lsp_did_change_incremental(
        &mut self,
        start: LspPosition,
        end: LspPosition,
        text: String,
    ) {
        if !self.active_file().document_opened {
            return;
        }
        match self.document_sync_kind() {
            TextDocumentSyncKind::None => return,
            TextDocumentSyncKind::Full => {
                self.lsp_did_change_full();
                return;
            }
            _ => {}
        }
        let Some(uri) = self.active_file().document_uri.clone() else {
            return;
        };
        let next_version = self.active_file().document_version + 1;
        let change = TextDocumentContentChangeEvent::TextDocumentContentChangePartial(
            TextDocumentContentChangePartial::new(LspRange::new(start, end), None, text),
        );
        let params = DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                text_document_identifier: TextDocumentIdentifier { uri },
                version: next_version,
            },
            content_changes: vec![change],
        };
        if serde_json::to_value(params)
            .is_ok_and(|params| self.send_lsp_notification("textDocument/didChange", params))
        {
            self.active_file_mut().document_version = next_version;
        }
    }
    pub(super) fn lsp_did_change_full(&mut self) {
        if !self.active_file().document_opened || !self.supports_document_sync() {
            return;
        }
        let Some(uri) = self.active_file().document_uri.clone() else {
            return;
        };
        let next_version = self.active_file().document_version + 1;
        let mut text = String::with_capacity(self.active_buffer().tree().get_tree_len());
        self.active_buffer().tree().get_text(&mut text);
        let change = TextDocumentContentChangeEvent::TextDocumentContentChangeWholeDocument(
            TextDocumentContentChangeWholeDocument { text },
        );
        let params = DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                text_document_identifier: TextDocumentIdentifier { uri },
                version: next_version,
            },
            content_changes: vec![change],
        };
        if serde_json::to_value(params)
            .is_ok_and(|params| self.send_lsp_notification("textDocument/didChange", params))
        {
            self.active_file_mut().document_version = next_version;
        }
    }
    pub(super) fn lsp_did_save(&self, text: String) {
        self.lsp_did_save_document(
            self.active_file().document_opened,
            self.active_file().document_uri.as_ref(),
            text,
        );
    }
    pub(super) fn lsp_did_save_document(
        &self,
        document_opened: bool,
        uri: Option<&Uri>,
        text: String,
    ) {
        if !document_opened {
            return;
        }
        let include_text = match self
            .server_capabilities
            .as_ref()
            .and_then(|caps| caps.text_document_sync.as_ref())
        {
            Some(TextDocumentSync::Kind(TextDocumentSyncKind::None)) => return,
            Some(TextDocumentSync::Options(opts)) => match opts.save.as_ref() {
                Some(Save::Bool(false)) => return,
                Some(Save::Bool(true)) => false,
                Some(Save::SaveOptions(save_opts)) => save_opts.include_text == Some(true),
                None => {
                    if opts.change == Some(TextDocumentSyncKind::None) {
                        return;
                    }
                    false
                }
            },
            Some(TextDocumentSync::Kind(_)) | None => false,
        };
        let Some(uri) = uri else {
            return;
        };
        let params = DidSaveTextDocumentParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            text: include_text.then_some(text),
        };
        if let Ok(params) = serde_json::to_value(params) {
            self.send_lsp_notification("textDocument/didSave", params);
        }
    }
    pub(super) fn lsp_did_close(&mut self) {
        if self.documents.is_empty() || !self.active_file().document_opened {
            return;
        }
        let Some(ref uri) = self.active_file().document_uri else {
            return;
        };
        let params = DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
        };
        if let Ok(params) = serde_json::to_value(params) {
            self.send_lsp_notification("textDocument/didClose", params);
        }
        self.active_file_mut().document_opened = false;
    }
    pub(super) fn lsp_did_close_all(&mut self) {
        let uris: Vec<Uri> = self
            .documents
            .iter_mut()
            .filter_map(|doc| {
                if !doc.file.document_opened {
                    return None;
                }
                doc.file.document_opened = false;
                doc.file.document_uri.clone()
            })
            .collect();
        for uri in uris {
            let params = DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri },
            };
            if let Ok(params) = serde_json::to_value(params) {
                self.send_lsp_notification("textDocument/didClose", params);
            }
        }
    }
    pub(super) fn request_completions(
        &mut self,
        trigger_kind: CompletionTriggerKind,
        trigger_character: Option<String>,
    ) {
        if !self.active_file().document_opened {
            return;
        }
        if self.to_lsp_tx.is_none() {
            return;
        }
        let Some(uri) = self.active_file().document_uri.clone() else {
            return;
        };
        let triggered_by_char = trigger_character.is_some();
        let position = self.byte_offset_to_lsp_position(self.active_view().cursor.index);
        let context = Some(CompletionContext {
            trigger_kind,
            trigger_character,
        });
        let params = CompletionParams {
            context,
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position,
            },
        };
        let Ok(params) = serde_json::to_value(params) else {
            return;
        };
        if !self.send_lsp_request(
            "textDocument/completion",
            params,
            LspRequestKind::Completion,
        ) {
            return;
        }
        if !matches!(self.active_file().completion, CompletionUiState::Open(_)) {
            self.active_file_mut().completion = CompletionUiState::Pending { triggered_by_char };
        }
    }
    pub(super) fn is_completion_trigger_char(&self, ch: char) -> bool {
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        if let Some(ref caps) = self.server_capabilities
            && let Some(ref provider) = caps.completion_provider
            && let Some(ref triggers) = provider.trigger_characters
        {
            return triggers.iter().any(|t| t == s);
        }
        ch == '.' || ch == ':'
    }
    fn refilter_open_completion(&mut self, prefix: &str) -> bool {
        let new_width = {
            let CompletionUiState::Open(ref mut state) = self.active_file_mut().completion else {
                return false;
            };
            state.ensure_filter_keys();
            state.filtered_indices = Self::filter_completion_items(
                &state.all_items,
                &state.lowercase_filter_keys,
                prefix,
            );
            state.selected = 0;
            state.scroll_offset = 0;
            state.doc_view = BufferView::default();
            state.doc_focused = false;
            state.doc_keymap.clear();
            (!state.filtered_indices.is_empty()).then(|| {
                Self::compute_completion_popup_inner_width(
                    &state.all_items,
                    &state.filtered_indices,
                )
            })
        };
        if let Some(width) = new_width {
            self.active_file_mut().completion_popup_inner_width = Some(width);
            true
        } else {
            self.close_completion();
            false
        }
    }
    fn finish_completion_resolve_without_request(&mut self, had_pending: bool) {
        if had_pending {
            self.pending_lsp_requests
                .remove(&LspRequestKind::CompletionResolve);
            if let Some(ref tx) = self.to_lsp_tx {
                let _ = tx.send(ToLspMessage::Cancel(LspRequestKind::CompletionResolve));
            }
        }
        self.active_file_mut().completion_resolve_started_at = None;
    }
    pub(super) fn update_completion_after_char(&mut self, value: char, encoded: &str) {
        if self.is_completion_trigger_char(value) {
            self.clear_completion_state();
            self.request_completions(
                CompletionTriggerKind::TriggerCharacter,
                Some(encoded.to_string()),
            );
            return;
        }
        if !(value.is_alphanumeric() || value == '_') {
            self.close_completion();
            return;
        }
        let prefix = self.identifier_prefix_at_cursor();
        let (request_closed, request_incomplete, should_refilter) = match &self
            .active_file()
            .completion
        {
            CompletionUiState::Closed => (!self.is_cursor_in_comment_or_string(), false, false),
            CompletionUiState::Pending { .. } => (false, false, false),
            CompletionUiState::Open(state) => (false, state.is_incomplete, !state.is_incomplete),
        };
        if request_closed {
            self.request_completions(CompletionTriggerKind::Invoked, None);
        } else if request_incomplete {
            self.request_completions(CompletionTriggerKind::TriggerForIncompleteCompletions, None);
        } else if should_refilter && self.refilter_open_completion(&prefix) {
            self.request_resolve_selected_completion();
        }
    }
    pub(super) fn update_completion_after_backspace(&mut self) {
        let prefix = self.identifier_prefix_at_cursor();
        let (should_close, request_incomplete, should_refilter) =
            match &self.active_file().completion {
                CompletionUiState::Closed => (false, false, false),
                CompletionUiState::Pending { triggered_by_char } => {
                    (prefix.is_empty() && !*triggered_by_char, false, false)
                }
                CompletionUiState::Open(state) => {
                    if prefix.is_empty() && !state.triggered_by_char {
                        (true, false, false)
                    } else if state.is_incomplete {
                        (false, true, false)
                    } else {
                        (false, false, true)
                    }
                }
            };
        if should_close {
            self.close_completion();
        } else if request_incomplete {
            self.request_completions(CompletionTriggerKind::TriggerForIncompleteCompletions, None);
        } else if should_refilter && self.refilter_open_completion(&prefix) {
            self.request_resolve_selected_completion();
        }
    }
    pub(super) fn completion_resolve_supported(&self) -> bool {
        self.server_capabilities
            .as_ref()
            .and_then(|caps| caps.completion_provider.as_ref())
            .and_then(|provider| provider.resolve_provider)
            .unwrap_or(false)
    }
    pub(super) fn request_resolve_selected_completion(&mut self) {
        if !self.completion_resolve_supported() || self.to_lsp_tx.is_none() {
            return;
        }
        enum ResolvePlan {
            None,
            CancelOnly {
                had_pending: bool,
            },
            Request {
                item_idx: usize,
                params: serde_json::Value,
            },
        }
        let plan = {
            let CompletionUiState::Open(ref mut state) = self.active_file_mut().completion else {
                return;
            };
            let Some(&item_idx) = state.filtered_indices.get(state.selected) else {
                return;
            };
            if state.pending_resolve_idx == Some(item_idx) {
                ResolvePlan::None
            } else if state.resolved_indices.contains(&item_idx) {
                ResolvePlan::CancelOnly {
                    had_pending: state.pending_resolve_idx.take().is_some(),
                }
            } else {
                let Some(item) = state.all_items.get(item_idx) else {
                    return;
                };
                if item.documentation.is_some() && item.detail.is_some() {
                    state.resolved_indices.insert(item_idx);
                    ResolvePlan::CancelOnly {
                        had_pending: state.pending_resolve_idx.take().is_some(),
                    }
                } else if let Ok(params) = serde_json::to_value(item) {
                    ResolvePlan::Request { item_idx, params }
                } else {
                    ResolvePlan::None
                }
            }
        };
        match plan {
            ResolvePlan::None => {}
            ResolvePlan::CancelOnly { had_pending } => {
                self.finish_completion_resolve_without_request(had_pending);
            }
            ResolvePlan::Request { item_idx, params } => {
                if !self.send_lsp_request(
                    "completionItem/resolve",
                    params,
                    LspRequestKind::CompletionResolve,
                ) {
                    if let CompletionUiState::Open(ref mut state) =
                        self.active_file_mut().completion
                    {
                        state.pending_resolve_idx = None;
                    }
                    self.active_file_mut().completion_resolve_started_at = None;
                    return;
                }
                if let CompletionUiState::Open(ref mut state) = self.active_file_mut().completion {
                    state.pending_resolve_idx = Some(item_idx);
                }
                self.active_file_mut().completion_resolve_started_at = Some(Instant::now());
            }
        }
    }
    pub(super) fn handle_lsp_completion_item_resolved(&mut self, resolved: CompletionItem) -> bool {
        let doc = &mut self.documents[self.active_document];
        let had_visible_loading = doc
            .file
            .completion_resolve_started_at
            .is_some_and(|started| started.elapsed() >= DOC_LOADING_DELAY);
        let CompletionUiState::Open(ref mut state) = doc.file.completion else {
            return false;
        };
        let Some(item_idx) = state.pending_resolve_idx.take() else {
            return false;
        };
        doc.file.completion_resolve_started_at = None;
        let Some(item) = state.all_items.get_mut(item_idx) else {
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
        state.resolved_indices.insert(item_idx);
        changed
    }
    pub(super) fn is_cursor_in_comment_or_string(&self) -> bool {
        let Some(ref tree) = self.active_file().syntax_tree else {
            return false;
        };
        let probe = self.active_view().cursor.index.saturating_sub(1);
        let Some(mut node) = tree.root_node().descendant_for_byte_range(probe, probe) else {
            return false;
        };
        loop {
            if matches!(
                node.kind(),
                "comment"
                    | "line_comment"
                    | "block_comment"
                    | "string_literal"
                    | "system_lib_string"
                    | "raw_string_literal"
                    | "char_literal"
                    | "byte_string_literal"
                    | "raw_byte_string_literal"
            ) {
                return true;
            }
            match node.parent() {
                Some(parent) => node = parent,
                None => return false,
            }
        }
    }
    pub(super) fn completion_item_matches(
        item: &CompletionItem,
        prev_item: &CompletionItem,
    ) -> bool {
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
    pub(super) fn completion_filter_keys(items: &[CompletionItem]) -> Vec<String> {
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
    pub(super) fn filter_completion_items(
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

        for (idx, item) in items.iter().enumerate() {
            let text: Cow<'_, str> = match lowercase_keys.get(idx) {
                Some(key) => Cow::Borrowed(key.as_str()),
                None => Cow::Owned(
                    item.filter_text
                        .as_deref()
                        .unwrap_or(&item.label)
                        .to_lowercase(),
                ),
            };
            let mut chars = text.chars();
            let starts_with = needle
                .iter()
                .all(|&expected| chars.next() == Some(expected));
            if starts_with {
                prefix_matches.push(idx);
            } else if Self::is_subsequence_lower(&needle, &text) {
                fuzzy_matches.push(idx);
            }
        }

        prefix_matches.extend(fuzzy_matches);
        prefix_matches
    }
    pub(super) fn is_subsequence_lower(needle: &[char], text: &str) -> bool {
        let mut n_idx = 0;
        for ch in text.chars() {
            if n_idx < needle.len() && ch == needle[n_idx] {
                n_idx += 1;
            }
        }
        n_idx == needle.len()
    }
    fn trailing_identifier(before: &str) -> &str {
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
    pub(super) fn identifier_prefix_at_cursor(&self) -> String {
        let cursor = self.active_view().cursor.index;
        if cursor == 0 {
            return String::new();
        }
        let vp = self.active_viewport();
        let buf_start = vp.buffer_start_index;
        if cursor > buf_start && cursor <= buf_start + vp.window_text.len() {
            let rel = vp.window_text.floor_char_boundary(cursor - buf_start);
            return Self::trailing_identifier(&vp.window_text[..rel]).to_string();
        }
        let tree = self.active_buffer().tree();
        let (_, line_start) = tree.get_line_and_offset_at(cursor);
        let mut before = String::new();
        tree.get_sub_text(&mut before, line_start, cursor.saturating_sub(line_start));
        Self::trailing_identifier(&before).to_string()
    }
    pub(super) fn push_server_log(&mut self, mut log: ServerLog) {
        const MAX_SERVER_LOGS: usize = 100;
        log.received_at = Instant::now();
        log.document_id = if self.documents.is_empty() || self.screen != Screen::Editor {
            None
        } else {
            Some(self.active_document().buffer_id)
        };
        if self.server_logs.len() >= MAX_SERVER_LOGS {
            self.server_logs.pop_front();
        }
        self.server_logs.push_back(log);
    }
    pub(super) fn latest_visible_server_log(&self) -> Option<&ServerLog> {
        if self.documents.is_empty() {
            return None;
        }
        let active_id = self.active_document().buffer_id;
        let now = Instant::now();
        self.server_logs.iter().rev().find(|log| {
            (log.document_id.is_none() || log.document_id == Some(active_id))
                && now.saturating_duration_since(log.received_at) < SERVER_LOG_TTL
        })
    }
    pub(super) fn pending_server_log_expiry(&self) -> Option<Instant> {
        if !self.logs_footer_shows_server_logs() {
            return None;
        }
        let log = self.latest_visible_server_log()?;
        let deadline = log.received_at + SERVER_LOG_TTL;
        (Instant::now() < deadline).then_some(deadline)
    }
    pub(super) fn set_lsp_status(&mut self, message: impl Into<String>, severity: MessageType) {
        self.active_file_mut().lsp_status_message = Some((message.into(), severity));
    }
    pub(super) fn clear_completion_state(&mut self) {
        self.pending_lsp_requests
            .remove(&LspRequestKind::Completion);
        self.pending_lsp_requests
            .remove(&LspRequestKind::CompletionResolve);
        self.active_file_mut().completion = CompletionUiState::Closed;
        self.active_file_mut().completion_resolve_started_at = None;
        self.active_file_mut().completion_popup_inner_width = None;
    }
    pub(super) fn close_completion(&mut self) {
        let cancel_completion = self
            .pending_lsp_requests
            .remove(&LspRequestKind::Completion)
            .is_some();
        let cancel_resolve = self
            .pending_lsp_requests
            .remove(&LspRequestKind::CompletionResolve)
            .is_some()
            || matches!(
                &self.active_file().completion,
                CompletionUiState::Open(state) if state.pending_resolve_idx.is_some()
            );
        self.active_file_mut().completion = CompletionUiState::Closed;
        self.active_file_mut().completion_resolve_started_at = None;
        self.active_file_mut().completion_popup_inner_width = None;
        if let Some(ref tx) = self.to_lsp_tx {
            if cancel_completion {
                let _ = tx.send(ToLspMessage::Cancel(LspRequestKind::Completion));
            }
            if cancel_resolve {
                let _ = tx.send(ToLspMessage::Cancel(LspRequestKind::CompletionResolve));
            }
        }
    }
    pub(super) fn allocate_lsp_request_token(&mut self) -> u64 {
        self.next_lsp_request_token = self.next_lsp_request_token.wrapping_add(1).max(1);
        self.next_lsp_request_token
    }
    pub(super) fn track_lsp_request(&mut self, kind: LspRequestKind) -> u64 {
        let token = self.allocate_lsp_request_token();
        self.pending_lsp_requests.insert(kind, token);
        token
    }
    pub(super) fn accept_lsp_response(&mut self, kind: LspRequestKind, token: u64) -> bool {
        if self.pending_lsp_requests.get(&kind) == Some(&token) {
            self.pending_lsp_requests.remove(&kind);
            true
        } else {
            false
        }
    }
    pub(super) fn request_code_actions(&mut self) {
        if !self.active_file().document_opened {
            self.set_lsp_status("LSP not ready", MessageType::Warning);
            return;
        }
        if self.to_lsp_tx.is_none() {
            self.set_lsp_status("LSP not ready", MessageType::Warning);
            return;
        }
        let Some(uri) = self.active_file().document_uri.clone() else {
            self.set_lsp_status("No document URI", MessageType::Warning);
            return;
        };
        if let Some(ref caps) = self.server_capabilities
            && matches!(
                caps.code_action_provider,
                None | Some(CodeActionProvider::Bool(false))
            )
        {
            self.set_lsp_status("Code actions not supported by server", MessageType::Warning);
            return;
        }

        let range = if let Some(byte_range) = self.visual_selection_range() {
            LspRange::new(
                self.byte_offset_to_lsp_position(byte_range.start),
                self.byte_offset_to_lsp_position(byte_range.end),
            )
        } else {
            let pos = self.byte_offset_to_lsp_position(self.active_view().cursor.index);
            LspRange::new(pos, pos)
        };

        let diagnostics: Vec<Diagnostic> = self
            .active_file()
            .diagnostics
            .iter()
            .filter(|d| {
                d.range.start.line <= range.end.line && d.range.end.line >= range.start.line
            })
            .cloned()
            .collect();

        let params = CodeActionParams {
            text_document: TextDocumentIdentifier { uri },
            range,
            context: CodeActionContext {
                diagnostics,
                only: None,
                trigger_kind: Some(CodeActionTriggerKind::Invoked),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };

        let Ok(params) = serde_json::to_value(params) else {
            return;
        };
        if !self.send_lsp_request(
            "textDocument/codeAction",
            params,
            LspRequestKind::CodeAction,
        ) {
            return;
        }
        self.active_file_mut().code_actions = CodeActionUiState::Pending {
            version: self.active_file().document_version,
            resolving: false,
        };
        self.set_lsp_status("Requesting code actions...", MessageType::Info);
    }
    pub(super) fn request_definition(&mut self) {
        if !self.active_file().document_opened {
            self.set_lsp_status("LSP not ready", MessageType::Warning);
            return;
        }
        if self.to_lsp_tx.is_none() {
            self.set_lsp_status("LSP not ready", MessageType::Warning);
            return;
        }
        let Some(uri) = self.active_file().document_uri.clone() else {
            self.set_lsp_status("No document URI", MessageType::Warning);
            return;
        };
        if let Some(ref caps) = self.server_capabilities
            && matches!(
                caps.definition_provider,
                None | Some(DefinitionProvider::Bool(false))
            )
        {
            self.set_lsp_status("Definition not supported by server", MessageType::Warning);
            return;
        }
        let position = self.byte_offset_to_lsp_position(self.active_view().cursor.index);
        let params = DefinitionParams {
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position,
            },
        };
        let Ok(params) = serde_json::to_value(params) else {
            return;
        };
        if !self.send_lsp_request(
            "textDocument/definition",
            params,
            LspRequestKind::Definition,
        ) {
            return;
        }
        self.set_lsp_status("Finding definition...", MessageType::Info);
    }
    pub(super) fn request_hover(&mut self) {
        if !self.active_file().document_opened {
            self.set_lsp_status("LSP not ready", MessageType::Warning);
            return;
        }
        if self.to_lsp_tx.is_none() {
            self.set_lsp_status("LSP not ready", MessageType::Warning);
            return;
        }
        let Some(uri) = self.active_file().document_uri.clone() else {
            self.set_lsp_status("No document URI", MessageType::Warning);
            return;
        };
        if let Some(ref caps) = self.server_capabilities
            && matches!(caps.hover_provider, None | Some(HoverProvider::Bool(false)))
        {
            self.set_lsp_status(
                "Documentation not supported by server",
                MessageType::Warning,
            );
            return;
        }
        let position = self.byte_offset_to_lsp_position(self.active_view().cursor.index);
        let params = HoverParams {
            work_done_progress_params: WorkDoneProgressParams::default(),
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position,
            },
        };
        let Ok(params) = serde_json::to_value(params) else {
            return;
        };
        if !self.send_lsp_request("textDocument/hover", params, LspRequestKind::Hover) {
            return;
        }
        self.set_lsp_status("Loading documentation...", MessageType::Info);
    }
    pub(super) fn detect_formatting_options(&self) -> FormattingOptions {
        let total_lines = self.active_buffer().tree().get_line_feed_count() + 1;
        let mut uses_tabs = false;
        let mut detected_indent: Option<usize> = None;
        for line_no in 0..total_lines.min(INDENT_SCAN_MAX_LINES) {
            let mut line_text = String::new();
            self.active_buffer()
                .tree()
                .get_line_text(line_no, &mut line_text);
            let line = line_text.trim_end_matches(&['\r', '\n'][..]);
            let leading_spaces = line.bytes().take_while(|b| *b == b' ').count();
            if line.as_bytes().first() == Some(&b'\t') {
                uses_tabs = true;
            } else if leading_spaces > 0
                && line
                    .as_bytes()
                    .get(leading_spaces)
                    .is_some_and(|&b| b != b'*')
            {
                detected_indent =
                    Some(detected_indent.map_or(leading_spaces, |d| d.min(leading_spaces)));
            }
        }
        let tab_size = if uses_tabs {
            4
        } else {
            u32::try_from(detected_indent.unwrap_or(4).clamp(1, 8)).unwrap_or(4)
        };
        FormattingOptions {
            tab_size,
            insert_spaces: !uses_tabs,
            trim_trailing_whitespace: Some(true),
            insert_final_newline: None,
            trim_final_newlines: None,
        }
    }
    pub(super) fn request_formatting(&mut self) {
        if !self.active_file().document_opened {
            self.set_lsp_status("LSP not ready", MessageType::Warning);
            return;
        }
        if self.to_lsp_tx.is_none() {
            self.set_lsp_status("LSP not ready", MessageType::Warning);
            return;
        }
        let Some(uri) = self.active_file().document_uri.clone() else {
            self.set_lsp_status("No document URI", MessageType::Warning);
            return;
        };
        if let Some(ref caps) = self.server_capabilities
            && matches!(
                caps.document_formatting_provider,
                None | Some(DocumentFormattingProvider::Bool(false))
            )
        {
            self.set_lsp_status("Formatting not supported by server", MessageType::Warning);
            return;
        }

        let params = DocumentFormattingParams {
            text_document: TextDocumentIdentifier { uri },
            options: self.detect_formatting_options(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        };

        let Ok(params) = serde_json::to_value(params) else {
            return;
        };
        if !self.send_lsp_request(
            "textDocument/formatting",
            params,
            LspRequestKind::Formatting,
        ) {
            return;
        }
        self.active_file_mut().formatting_pending_version =
            Some(self.active_file().document_version);
        self.set_lsp_status("Formatting...", MessageType::Info);
    }
    pub(super) fn handle_lsp_code_actions(&mut self, actions: Vec<CodeActionResponse>) {
        let CodeActionUiState::Pending {
            version: pending_version,
            resolving: false,
        } = self.active_file().code_actions
        else {
            return;
        };
        if pending_version != self.active_file().document_version
            || !matches!(self.active_document().mode, Mode::Normal | Mode::Visual)
        {
            self.active_file_mut().code_actions = CodeActionUiState::Closed;
            return;
        }
        if actions.is_empty() {
            self.active_file_mut().code_actions = CodeActionUiState::Closed;
            let msg = if self.lsp_progress.is_empty() {
                "No code actions available"
            } else {
                "No code actions yet (LSP still indexing...)"
            };
            self.set_lsp_status(msg, MessageType::Info);
            return;
        }
        let selected = actions
            .iter()
            .position(|a| Self::code_action_disabled_reason(a).is_none())
            .unwrap_or(0);
        self.active_file_mut().lsp_status_message = None;
        self.active_file_mut().code_actions = CodeActionUiState::Open(CodeActionState {
            actions,
            selected,
            scroll_offset: 0,
            version: pending_version,
        });
    }
    pub(super) fn handle_lsp_code_action_resolved(&mut self, action: CodeAction) {
        let CodeActionUiState::Pending {
            version: pending_version,
            resolving: true,
        } = self.active_file().code_actions
        else {
            return;
        };
        self.active_file_mut().code_actions = CodeActionUiState::Closed;
        if pending_version != self.active_file().document_version {
            self.set_lsp_status(
                "Code action discarded (buffer changed)",
                MessageType::Warning,
            );
            if matches!(self.active_document().mode, Mode::Visual) {
                self.enter_normal_mode();
            }
            return;
        }
        self.execute_code_action(action);
        if matches!(self.active_document().mode, Mode::Visual) {
            self.enter_normal_mode();
        }
    }
    pub(super) fn handle_lsp_formatting_edits(&mut self, edits: Vec<TextEdit>) {
        let Some(pending_version) = self.active_file_mut().formatting_pending_version.take() else {
            return;
        };
        if pending_version != self.active_file().document_version {
            self.set_lsp_status(
                "Formatting discarded (buffer changed)",
                MessageType::Warning,
            );
            return;
        }
        if edits.is_empty() {
            self.set_lsp_status("Already formatted", MessageType::Info);
            return;
        }
        if self.apply_text_edits(&edits, CursorPlacement::PreserveLineCol) {
            self.set_lsp_status("Formatted", MessageType::Info);
        } else {
            self.set_lsp_status("Already formatted", MessageType::Info);
        }
    }
    pub(super) fn apply_selected_code_action(&mut self) {
        let old = std::mem::replace(
            &mut self.active_file_mut().code_actions,
            CodeActionUiState::Closed,
        );
        let CodeActionUiState::Open(state) = old else {
            return;
        };
        if state.version != self.active_file().document_version {
            self.set_lsp_status(
                "Code action discarded (buffer changed)",
                MessageType::Warning,
            );
            return;
        }
        let Some(action) = state.actions.into_iter().nth(state.selected) else {
            return;
        };
        if let Some(reason) = Self::code_action_disabled_reason(&action) {
            let msg = format!("Action disabled: {reason}");
            self.set_lsp_status(msg, MessageType::Warning);
            return;
        }
        match action {
            CodeActionResponse::Command(cmd) => {
                self.execute_lsp_command(&cmd);
            }
            CodeActionResponse::CodeAction(ca) => {
                if ca.edit.is_none() && ca.command.is_none() && ca.data.is_some() {
                    if self.to_lsp_tx.is_none() {
                        self.set_lsp_status("LSP not ready", MessageType::Warning);
                        return;
                    }
                    let Ok(params) = serde_json::to_value(&ca) else {
                        return;
                    };
                    if !self.send_lsp_request(
                        "codeAction/resolve",
                        params,
                        LspRequestKind::CodeActionResolve,
                    ) {
                        return;
                    }
                    self.active_file_mut().code_actions = CodeActionUiState::Pending {
                        version: self.active_file().document_version,
                        resolving: true,
                    };
                } else {
                    self.execute_code_action(ca);
                }
            }
        }
    }
    pub(super) fn execute_code_action(&mut self, action: CodeAction) {
        let title = action.title;
        if let Some(ref edit) = action.edit {
            self.apply_workspace_edit(edit);
        }
        if let Some(ref cmd) = action.command {
            self.execute_lsp_command(cmd);
        } else if self.active_file().lsp_status_message.is_none() {
            self.set_lsp_status(format!("Applied: {title}"), MessageType::Info);
        }
    }
    pub(super) fn execute_lsp_command(&mut self, command: &Command) {
        if self.to_lsp_tx.is_none() {
            self.set_lsp_status("LSP not ready", MessageType::Warning);
            return;
        }
        let params = ExecuteCommandParams {
            command: command.command.clone(),
            arguments: command.arguments.clone(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        };
        let Ok(params) = serde_json::to_value(params) else {
            return;
        };
        if !self.send_lsp_request(
            "workspace/executeCommand",
            params,
            LspRequestKind::ExecuteCommand,
        ) {
            return;
        }
        self.set_lsp_status(format!("Running: {}", command.title), MessageType::Info);
    }
    pub(super) fn apply_workspace_edit(&mut self, edit: &WorkspaceEdit) {
        let Some(doc_uri) = self.active_file().document_uri.clone() else {
            return;
        };
        let expected_version = self.active_file().document_version;
        let mut edit_groups: Vec<Vec<TextEdit>> = Vec::new();
        let mut skipped_other_files = 0usize;
        let mut skipped_file_ops = 0usize;
        let mut skipped_snippet_edits = 0usize;
        let mut version_mismatch = false;

        if let Some(ref doc_changes) = edit.document_changes {
            for change in doc_changes {
                match change {
                    DocumentChange::TextDocumentEdit(tde) => {
                        if tde.text_document.text_document_identifier.uri == doc_uri {
                            if tde
                                .text_document
                                .version
                                .is_some_and(|v| v != expected_version)
                            {
                                version_mismatch = true;
                                continue;
                            }
                            let mut group = Vec::new();
                            for e in &tde.edits {
                                match e {
                                    Edit::TextEdit(te) => group.push(te.clone()),
                                    Edit::AnnotatedTextEdit(ate) => {
                                        group.push(ate.text_edit.clone());
                                    }
                                    Edit::SnippetTextEdit(_) => {
                                        skipped_snippet_edits += 1;
                                    }
                                }
                            }
                            if !group.is_empty() {
                                edit_groups.push(group);
                            }
                        } else {
                            skipped_other_files += 1;
                        }
                    }
                    DocumentChange::CreateFile(_)
                    | DocumentChange::RenameFile(_)
                    | DocumentChange::DeleteFile(_) => {
                        skipped_file_ops += 1;
                    }
                }
            }
        } else if let Some(ref changes) = edit.changes {
            for (uri, file_edits) in changes {
                if *uri == doc_uri {
                    if !file_edits.is_empty() {
                        edit_groups.push(file_edits.clone());
                    }
                } else {
                    skipped_other_files += 1;
                }
            }
        }

        if version_mismatch {
            self.set_lsp_status(
                "Code action discarded (buffer changed)",
                MessageType::Warning,
            );
            return;
        }
        let mut any_applied = false;
        for group in &edit_groups {
            match self.apply_text_edits_inner(group, CursorPlacement::TrackByteOffset) {
                ApplyEditsOutcome::Applied => any_applied = true,
                ApplyEditsOutcome::NoOp => {}
                ApplyEditsOutcome::OverlappingRejected => return,
            }
        }
        if skipped_other_files > 0 || skipped_file_ops > 0 || skipped_snippet_edits > 0 {
            let mut parts = Vec::new();
            if skipped_other_files > 0 {
                parts.push(format!("{skipped_other_files} other file(s)"));
            }
            if skipped_file_ops > 0 {
                parts.push(format!("{skipped_file_ops} file op(s)"));
            }
            if skipped_snippet_edits > 0 {
                parts.push(format!("{skipped_snippet_edits} snippet edit(s)"));
            }
            let details = parts.join(", ");
            let msg = if any_applied {
                format!("Applied current file edits (skipped {details})")
            } else {
                format!("Skipped edits ({details})")
            };
            self.set_lsp_status(msg, MessageType::Warning);
        }
    }
    pub(super) fn apply_text_edits(
        &mut self,
        edits: &[TextEdit],
        placement: CursorPlacement,
    ) -> bool {
        matches!(
            self.apply_text_edits_inner(edits, placement),
            ApplyEditsOutcome::Applied
        )
    }
    fn apply_text_edits_inner(
        &mut self,
        edits: &[TextEdit],
        placement: CursorPlacement,
    ) -> ApplyEditsOutcome {
        if edits.is_empty() {
            return ApplyEditsOutcome::NoOp;
        }
        let mut byte_edits: Vec<(usize, usize, &str, usize)> = edits
            .iter()
            .enumerate()
            .map(|(idx, e)| {
                let mut start = self.lsp_position_to_byte_offset(e.range.start);
                let mut end = self.lsp_position_to_byte_offset(e.range.end);
                if end < start {
                    std::mem::swap(&mut start, &mut end);
                }
                (start, end, e.new_text.as_str(), idx)
            })
            .collect();

        byte_edits.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| b.3.cmp(&a.3))
        });

        // Reject overlapping edits rather than corrupting the buffer.
        for pair in byte_edits.windows(2) {
            if pair[1].1 > pair[0].0 {
                self.set_lsp_status("Overlapping LSP edits rejected", MessageType::Error);
                return ApplyEditsOutcome::OverlappingRejected;
            }
        }

        let mut existing = String::new();
        byte_edits.retain(|&(start, end, new_text, _)| {
            if start == end && new_text.is_empty() {
                return false;
            }
            if end - start == new_text.len() {
                existing.clear();
                self.active_buffer()
                    .tree()
                    .get_sub_text(&mut existing, start, end - start);
                if existing == new_text {
                    return false;
                }
            }
            true
        });

        if byte_edits.is_empty() {
            return ApplyEditsOutcome::NoOp;
        }

        let orig_cursor = self.active_view().cursor.index;
        let orig_line = self.current_hard_line();
        let orig_col = self.active_viewport().line_column;
        let orig_top_line = self
            .active_viewport()
            .top_visible_line
            .hard_line_info
            .hard_line_no;

        let (Some(min_start), Some(max_old_end)) = (
            byte_edits.iter().map(|&(s, _, _, _)| s).min(),
            byte_edits.iter().map(|&(_, e, _, _)| e).max(),
        ) else {
            return ApplyEditsOutcome::NoOp;
        };
        let total_delta: i128 = byte_edits
            .iter()
            .map(|&(s, e, t, _)| {
                let inserted = i128::try_from(t.len()).unwrap_or(i128::MAX);
                let removed = i128::try_from(e.saturating_sub(s)).unwrap_or(i128::MAX);
                inserted - removed
            })
            .fold(0i128, i128::saturating_add);
        let max_old_end_i128 = i128::try_from(max_old_end).unwrap_or(i128::MAX);
        let min_start_i128 = i128::try_from(min_start).unwrap_or(i128::MAX);
        let max_new_end = usize::try_from(
            max_old_end_i128
                .saturating_add(total_delta)
                .max(min_start_i128),
        )
        .unwrap_or(usize::MAX);
        let mut batch_byte_edit = ByteEdit {
            start_byte: min_start,
            old_end_byte: max_old_end,
            new_end_byte: max_new_end,
            start_position: self.byte_offset_to_ts_point(min_start),
            old_end_position: self.byte_offset_to_ts_point(max_old_end),
            new_end_position: Point::new(0, 0),
        };

        let mut snapshot = self.snapshot(batch_byte_edit);
        if self
            .active_buffer_mut()
            .batch_edit(|tree| {
                for &(start, end, new_text, _) in &byte_edits {
                    if end > start {
                        tree.delete(start, end - start);
                    }
                    if !new_text.is_empty() {
                        tree.insert(new_text, start);
                    }
                }
            })
            .is_err()
        {
            return ApplyEditsOutcome::NoOp;
        }
        batch_byte_edit.new_end_position = self.byte_offset_to_ts_point(max_new_end);
        snapshot.edit.new_end_position = batch_byte_edit.new_end_position;
        self.push_undo_state(snapshot);
        self.active_file_mut().redo_states.clear();

        let new_total_lines = self.active_buffer().tree().get_line_feed_count() + 1;
        let new_tree_len = self.active_buffer().tree().get_tree_len();

        let (new_cursor, target_line) = match placement {
            CursorPlacement::PreserveLineCol => {
                let line = orig_line.min(new_total_lines.saturating_sub(1));
                let line_start = self.active_buffer().tree().get_start_offset_of_a_line(line);
                let mut line_text = String::new();
                self.active_buffer()
                    .tree()
                    .get_line_text(line, &mut line_text);
                let trimmed = line_text.trim_end_matches(&['\r', '\n'][..]);
                let (prefix, _) = trimmed.unicode_truncate(orig_col);
                let mut cursor = line_start + prefix.len();
                if !matches!(self.active_document().mode, Mode::Insert)
                    && cursor == line_start + trimmed.len()
                    && !trimmed.is_empty()
                {
                    cursor =
                        line_start + trimmed.floor_char_boundary(trimmed.len().saturating_sub(1));
                }
                (cursor.min(new_tree_len), line)
            }
            CursorPlacement::TrackByteOffset => {
                let mut shift: i128 = 0;
                let orig_cursor_i128 = i128::try_from(orig_cursor).unwrap_or(i128::MAX);
                let mut cursor = orig_cursor;
                for &(start, end, new_text, _) in byte_edits.iter().rev() {
                    if end <= orig_cursor {
                        let inserted = i128::try_from(new_text.len()).unwrap_or(i128::MAX);
                        let removed =
                            i128::try_from(end.saturating_sub(start)).unwrap_or(i128::MAX);
                        shift = shift.saturating_add(inserted - removed);
                        cursor = usize::try_from(orig_cursor_i128.saturating_add(shift).max(0))
                            .unwrap_or(usize::MAX);
                    } else if start < orig_cursor {
                        let after_insert = i128::try_from(start.saturating_add(new_text.len()))
                            .unwrap_or(i128::MAX);
                        cursor = usize::try_from(after_insert.saturating_add(shift).max(0))
                            .unwrap_or(usize::MAX);
                        break;
                    } else {
                        break;
                    }
                }
                let cursor = cursor.min(new_tree_len);
                let (line, _) = self.active_buffer().tree().get_line_and_offset_at(cursor);
                (cursor, line)
            }
        };

        let clamped_top = orig_top_line.min(new_total_lines.saturating_sub(1));
        let new_top_line = clamped_top_line(clamped_top, self.active_view().height, target_line, 0);

        self.active_viewport_mut().buffer_start_index = self
            .active_buffer()
            .tree()
            .get_start_offset_of_a_line(new_top_line);
        self.active_viewport_mut().top_visible_line = TopVisibleLine {
            pos_into_render_lines: 0,
            hard_line_info: HardLineInfo {
                start_idx_in_global_buf: self.active_viewport().buffer_start_index,
                hard_line_no: new_top_line,
                pos_into_render_lines: 0,
            },
        };
        self.refresh_content_for_current_visible_window();
        self.active_view_mut().cursor.index = new_cursor;
        while self.active_view().cursor.index
            >= self.active_viewport().buffer_start_index + self.active_viewport().window_text.len()
            && self
                .active_viewport()
                .top_visible_line
                .hard_line_info
                .hard_line_no
                + self.active_viewport().no_of_hard_lines_queried
                < new_total_lines
        {
            let prev_len = self.active_viewport().window_text.len();
            self.request_more_lines();
            if self.active_viewport().window_text.len() == prev_len {
                break;
            }
        }
        if self.active_view().wrap && new_cursor >= self.active_viewport().buffer_start_index {
            self.ensure_wrap_covers_offset(new_cursor - self.active_viewport().buffer_start_index);
        }
        self.compute_position_from_index_due_to_insertion();
        self.compute_new_horizontal_start_line();

        self.reparse_syntax_tree(batch_byte_edit);
        self.lsp_did_change_full();
        ApplyEditsOutcome::Applied
    }
    pub(super) fn code_action_title(action: &CodeActionResponse) -> &str {
        match action {
            CodeActionResponse::Command(cmd) => cmd.title.as_str(),
            CodeActionResponse::CodeAction(ca) => ca.title.as_str(),
        }
    }
    pub(super) fn code_action_kind_label(action: &CodeActionResponse) -> Option<&str> {
        let CodeActionResponse::CodeAction(ca) = action else {
            return Some("command");
        };
        match ca.kind.as_ref()? {
            CodeActionKind::Empty => None,
            CodeActionKind::QuickFix => Some("quickfix"),
            CodeActionKind::Refactor => Some("refactor"),
            CodeActionKind::RefactorExtract => Some("refactor.extract"),
            CodeActionKind::RefactorInline => Some("refactor.inline"),
            CodeActionKind::RefactorMove => Some("refactor.move"),
            CodeActionKind::RefactorRewrite => Some("refactor.rewrite"),
            CodeActionKind::Source => Some("source"),
            CodeActionKind::SourceOrganizeImports => Some("source.organizeImports"),
            CodeActionKind::SourceFixAll => Some("source.fixAll"),
            CodeActionKind::Notebook => Some("notebook"),
            CodeActionKind::Custom(s) => Some(s.as_ref()),
        }
    }
    pub(super) fn code_action_disabled_reason(action: &CodeActionResponse) -> Option<&str> {
        match action {
            CodeActionResponse::CodeAction(ca) => ca.disabled.as_ref().map(|d| d.reason.as_str()),
            CodeActionResponse::Command(_) => None,
        }
    }
    pub(super) fn is_code_action_preferred(action: &CodeActionResponse) -> bool {
        matches!(action, CodeActionResponse::CodeAction(ca) if ca.is_preferred == Some(true))
    }
    pub(super) fn cancel_pending_code_actions(&mut self) {
        let cancel_kind = match self.active_file().code_actions {
            CodeActionUiState::Pending {
                resolving: false, ..
            } => LspRequestKind::CodeAction,
            CodeActionUiState::Pending {
                resolving: true, ..
            } => LspRequestKind::CodeActionResolve,
            _ => return,
        };
        self.active_file_mut().code_actions = CodeActionUiState::Closed;
        self.pending_lsp_requests.remove(&cancel_kind);
        if let Some(ref tx) = self.to_lsp_tx {
            let _ = tx.send(ToLspMessage::Cancel(cancel_kind));
        }
        self.active_file_mut().lsp_status_message = None;
    }
    pub(super) fn handle_lsp_progress(
        &mut self,
        token: ProgressToken,
        kind: LspProgressKind,
    ) -> bool {
        match kind {
            LspProgressKind::Begin {
                title,
                message,
                percentage,
            } => {
                if let Some(existing) = self.lsp_progress.iter_mut().find(|p| p.token == token) {
                    let changed = existing.title != title
                        || existing.message != message
                        || existing.percentage != percentage;
                    existing.title = title;
                    existing.message = message;
                    existing.percentage = percentage;
                    changed
                } else {
                    self.lsp_progress.push(LspProgressItem {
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
                if let Some(existing) = self.lsp_progress.iter_mut().find(|p| p.token == token) {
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
                let before = self.lsp_progress.len();
                self.lsp_progress.retain(|p| p.token != token);
                self.lsp_progress.len() != before
            }
        }
    }
    pub(super) fn handle_lsp_diagnostics(
        &mut self,
        uri: Uri,
        version: Option<i32>,
        mut diagnostics: Vec<Diagnostic>,
    ) -> bool {
        let Some(idx) = self
            .documents
            .iter()
            .position(|doc| doc.file.document_uri.as_ref() == Some(&uri))
        else {
            return false;
        };
        let active = idx == self.active_document;
        let doc = &mut self.documents[idx];
        if version.is_some_and(|v| v < doc.file.document_version) {
            return false;
        }
        diagnostics.sort_by(|a, b| {
            a.range
                .start
                .line
                .cmp(&b.range.start.line)
                .then_with(|| a.range.start.character.cmp(&b.range.start.character))
                .then_with(|| {
                    Self::diagnostic_severity_rank(a.severity)
                        .cmp(&Self::diagnostic_severity_rank(b.severity))
                })
        });
        doc.file.diagnostic_prefix_max_end.clear();
        let mut max_end = 0u32;
        let mut error_count = 0usize;
        let mut warning_count = 0usize;
        for diagnostic in &diagnostics {
            max_end = max_end.max(diagnostic.range.end.line);
            doc.file.diagnostic_prefix_max_end.push(max_end);
            match diagnostic.severity {
                Some(DiagnosticSeverity::Error) | None => error_count += 1,
                Some(DiagnosticSeverity::Warning) => warning_count += 1,
                _ => {}
            }
        }
        doc.file.diagnostic_error_count = error_count;
        doc.file.diagnostic_warning_count = warning_count;
        doc.file.diagnostics = diagnostics;
        active
    }
    pub(super) fn first_diagnostic_candidate(&self, line: u32) -> usize {
        if self.active_file().diagnostic_prefix_max_end.len()
            == self.active_file().diagnostics.len()
        {
            self.active_file()
                .diagnostic_prefix_max_end
                .partition_point(|&max_end| max_end < line)
        } else {
            0
        }
    }
    pub(super) fn jump_to_diagnostic(&mut self, direction: DiagnosticDirection) {
        if self.active_file().diagnostics.is_empty() {
            return;
        }
        let cursor_offset = self.active_view().cursor.index;
        let targets: Vec<(usize, usize)> = self
            .active_file()
            .diagnostics
            .iter()
            .map(|d| {
                (
                    usize::try_from(d.range.start.line).unwrap_or(usize::MAX),
                    self.lsp_position_to_byte_offset(d.range.start),
                )
            })
            .collect();

        let target = match direction {
            DiagnosticDirection::Next => targets
                .iter()
                .copied()
                .find(|&(_, off)| off > cursor_offset)
                .or_else(|| targets.first().copied()),
            DiagnosticDirection::Prev => targets
                .iter()
                .copied()
                .rev()
                .find(|&(_, off)| off < cursor_offset)
                .or_else(|| targets.last().copied()),
        };
        let Some((target_line, target_offset)) = target else {
            return;
        };
        self.jump_to_byte_offset(target_line, target_offset);
    }
    pub(super) fn jump_to_lsp_position(&mut self, position: LspPosition) {
        let target_offset = self.lsp_position_to_byte_offset(position);
        self.jump_to_byte_offset(
            usize::try_from(position.line).unwrap_or(usize::MAX),
            target_offset,
        );
    }
    pub(super) fn jump_to_byte_offset(&mut self, target_line: usize, target_offset: usize) {
        let total_lines = self.active_buffer().tree().get_line_feed_count() + 1;
        let target_offset = target_offset.min(self.active_buffer().tree().get_tree_len());
        let target_line = if target_line >= total_lines {
            self.active_buffer()
                .tree()
                .get_line_and_offset_at(target_offset)
                .0
                .min(total_lines.saturating_sub(1))
        } else {
            target_line
        };
        let buf_end =
            self.active_viewport().buffer_start_index + self.active_viewport().window_text.len();
        if target_offset < self.active_viewport().buffer_start_index || target_offset >= buf_end {
            let new_top_line = target_line.saturating_sub(self.active_view().height / 2);
            self.active_viewport_mut().buffer_start_index = self
                .active_buffer()
                .tree()
                .get_start_offset_of_a_line(new_top_line);
            self.active_viewport_mut().top_visible_line = TopVisibleLine {
                pos_into_render_lines: 0,
                hard_line_info: HardLineInfo {
                    start_idx_in_global_buf: self.active_viewport().buffer_start_index,
                    hard_line_no: new_top_line,
                    pos_into_render_lines: 0,
                },
            };
            self.refresh_content_for_current_visible_window();
            while target_offset
                >= self.active_viewport().buffer_start_index
                    + self.active_viewport().window_text.len()
                && self.has_more_hard_lines()
            {
                let prev_len = self.active_viewport().window_text.len();
                self.request_more_lines();
                if self.active_viewport().window_text.len() == prev_len {
                    break;
                }
            }
        }
        if self.active_view().wrap && target_offset >= self.active_viewport().buffer_start_index {
            self.ensure_wrap_covers_offset(
                target_offset - self.active_viewport().buffer_start_index,
            );
        }
        self.active_view_mut().cursor.index = target_offset;
        if target_offset
            < self
                .active_viewport()
                .top_visible_line
                .hard_line_info
                .start_idx_in_global_buf
        {
            self.compute_position_from_index_due_to_deletion();
        } else {
            self.compute_position_from_index_due_to_insertion();
        }
        self.compute_new_horizontal_start_line();
    }
    pub(super) fn handle_lsp_definition(&mut self, locations: Vec<Location>) {
        let Some(location) = locations.first() else {
            self.set_lsp_status("No definition found", MessageType::Info);
            return;
        };
        let same_document = self.active_file().document_uri.as_ref() == Some(&location.uri);
        if !same_document {
            let uri_str: &str = location.uri.as_ref();
            let Ok(url) = Url::parse(uri_str) else {
                self.set_lsp_status("Invalid definition URI", MessageType::Error);
                return;
            };
            let Ok(path) = url.to_file_path() else {
                self.set_lsp_status("Definition is not a file", MessageType::Warning);
                return;
            };
            let path = path.to_string_lossy().to_string();
            if let Err(err) = self.open_file_in_tab(&path, OpenMode::ExistingOnly) {
                self.set_lsp_status(
                    format!("Could not open definition: {err}"),
                    MessageType::Error,
                );
                return;
            }
        }
        self.jump_to_lsp_position(location.range.start);
        self.active_file_mut().lsp_status_message = None;
    }
    #[expect(
        deprecated,
        reason = "some language servers still return legacy MarkedString hover contents"
    )]
    pub(super) fn handle_lsp_hover(&mut self, hover: Option<Hover>) {
        let Some(hover) = hover else {
            self.set_lsp_status("No documentation available", MessageType::Info);
            return;
        };
        fn marked_to_string(marked: &gen_lsp_types::MarkedString) -> String {
            match marked {
                gen_lsp_types::MarkedString::String(s) => s.clone(),
                gen_lsp_types::MarkedString::MarkedStringWithLanguage(marked) => {
                    format!("```{}\n{}\n```", marked.language, marked.value)
                }
            }
        }
        let documentation = match hover.contents {
            Contents::MarkupContent(content) => Documentation::MarkupContent(content),
            Contents::MarkedString(marked) => match marked {
                gen_lsp_types::MarkedString::String(s) => Documentation::String(s),
                gen_lsp_types::MarkedString::MarkedStringWithLanguage(marked) => {
                    Documentation::MarkupContent(MarkupContent::new(
                        MarkupKind::Markdown,
                        format!("```{}\n{}\n```", marked.language, marked.value),
                    ))
                }
            },
            Contents::MarkedStringList(list) => {
                let parts: Vec<String> = list.iter().map(marked_to_string).collect();
                Documentation::MarkupContent(MarkupContent::new(
                    MarkupKind::Markdown,
                    parts.join("\n\n"),
                ))
            }
        };
        let is_empty = match &documentation {
            Documentation::String(s) => s.trim().is_empty(),
            Documentation::MarkupContent(content) => content.value.trim().is_empty(),
        };
        if is_empty {
            self.set_lsp_status("No documentation available", MessageType::Info);
            return;
        }
        let text = (*self.formatted_doc_text_cached(&documentation)).clone();
        let width = crate::render::max_line_width(&text)
            .clamp(HOVER_MIN_INNER_WIDTH, HOVER_MAX_INNER_WIDTH)
            + HOVER_BORDER_WIDTH;
        let height =
            crate::text::TextSource::line_count(&text).clamp(HOVER_MIN_HEIGHT, HOVER_MAX_HEIGHT);
        self.active_document_mut().hover_popup = Some(FloatingPane::new_read_only(
            "Documentation",
            text,
            width,
            height,
            true,
        ));
        self.active_file_mut().lsp_status_message = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    fn footer_text(app: &App) -> String {
        app.build_logs_footer()
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn transient_status_clears_without_resurfacing_as_stale_log() {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            "one\ntwo\n",
            80,
            24,
            false,
            None,
            "test.txt".to_string(),
            None,
            None,
            rx,
        );
        app.compute_line_starts_with_no_wrap();
        app.set_lsp_status("Saved", MessageType::Info);
        assert!(app.server_logs.is_empty());
        assert!(footer_text(&app).contains("Saved"));

        app.handle_key_event(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE))
            .unwrap();
        assert!(app.active_file().lsp_status_message.is_none());
        assert!(!footer_text(&app).contains("Saved"));

        app.active_document_mut().mode = Mode::Insert;
        app.set_lsp_status("Saved", MessageType::Info);
        app.handle_key_event(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE))
            .unwrap();
        assert!(app.active_file().lsp_status_message.is_none());
        assert!(!footer_text(&app).contains("Saved"));
    }

    #[test]
    fn server_logs_expire_and_do_not_leak_across_documents() {
        let dir = std::env::temp_dir().join(format!(
            "tuixt-server-log-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("first.txt");
        let second = dir.join("second.txt");
        std::fs::write(&first, "first\n").unwrap();
        std::fs::write(&second, "second\n").unwrap();

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            "first\n",
            80,
            24,
            false,
            None,
            first.to_string_lossy().to_string(),
            None,
            None,
            rx,
        );
        app.compute_line_starts_with_no_wrap();
        let first_id = app.active_document().buffer_id;
        app.push_server_log(ServerLog::new("first-file log", MessageType::Info));
        assert!(footer_text(&app).contains("first-file log"));
        let deadline = app
            .pending_server_log_expiry()
            .expect("fresh log should schedule an expiry redraw");
        assert!(deadline > Instant::now());

        app.open_file_in_tab(&second.to_string_lossy(), OpenMode::ExistingOnly)
            .unwrap();
        assert!(!footer_text(&app).contains("first-file log"));
        assert!(app.latest_visible_server_log().is_none());
        assert!(app.pending_server_log_expiry().is_none());

        app.push_server_log(ServerLog::new("second-file log", MessageType::Info));
        assert!(footer_text(&app).contains("second-file log"));

        app.switch_tab(0);
        let first_footer = footer_text(&app);
        assert!(first_footer.contains("first-file log"));
        assert!(!first_footer.contains("second-file log"));

        let now = Instant::now();
        for log in &mut app.server_logs {
            if log.document_id == Some(first_id) {
                log.received_at = now
                    .checked_sub(SERVER_LOG_TTL + Duration::from_millis(1))
                    .expect("clock uptime >= SERVER_LOG_TTL");
            }
        }
        assert!(app.latest_visible_server_log().is_none());
        assert!(!footer_text(&app).contains("first-file log"));
        assert!(app.pending_server_log_expiry().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lsp_did_open_ignores_mismatched_active_server_command() {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            "int main(void) { return 0; }\n",
            80,
            24,
            false,
            None,
            "main.c".to_string(),
            None,
            None,
            rx,
        );
        let (ui_tx, _ui_rx) = mpsc::channel();
        let handle = crate::rust_ide_features_setup::start_lsp_for_session(
            1,
            "unsupported",
            None,
            String::new(),
            ui_tx,
        );
        let (lsp_tx, lsp_rx) = mpsc::channel();
        app.to_lsp_tx = Some(lsp_tx);
        app.lsp_session = Some(ActiveLspSession {
            id: 1,
            command: "rust-analyzer",
            handle,
        });

        app.lsp_did_open();
        assert!(!app.active_file().document_opened);
        assert!(matches!(lsp_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn c_comments_and_system_lib_strings_are_detected() {
        let source = concat!(
            "#include <stdio.h>\n",
            "// line comment\n",
            "/* block comment */\n",
            "int x = 1;\n",
        );
        let (parser, query, styles) =
            crate::rust_ide_features_setup::c_syntax_highlighting_setup().expect("c syntax setup");
        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            source,
            80,
            24,
            false,
            Some(parser),
            "main.c".to_string(),
            Some(query),
            Some(styles),
            rx,
        );

        app.active_view_mut().cursor.index = source.find("stdio").unwrap() + 1;
        assert!(app.is_cursor_in_comment_or_string());

        app.active_view_mut().cursor.index = source.find("line comment").unwrap() + 2;
        assert!(app.is_cursor_in_comment_or_string());

        app.active_view_mut().cursor.index = source.find("block comment").unwrap() + 2;
        assert!(app.is_cursor_in_comment_or_string());

        app.active_view_mut().cursor.index = source.find("int x").unwrap() + 2;
        assert!(!app.is_cursor_in_comment_or_string());
    }

    #[test]
    fn jump_to_byte_offset_and_apply_edits_wrap_past_long_line() {
        let long_line = "word ".repeat(120);
        let content = format!("{long_line}\ntarget_line\n");
        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            &content,
            10,
            4,
            true,
            None,
            "wrap.rs".to_string(),
            None,
            None,
            rx,
        );
        app.compute_line_starts_with_wrap();
        // Initial wrap is capped by height, so render_lines does not yet cover deep inside line 0.
        let deep_in_line0 = long_line.len() - 5;
        assert!(deep_in_line0 < app.active_viewport().window_text.len());
        app.jump_to_byte_offset(0, deep_in_line0);
        assert_eq!(app.active_view().cursor.index, deep_in_line0);
        assert!(app.active_viewport().row_number < app.active_view().height);

        // Jump to line 1 after the long wrapped line.
        let line1_offset = content.find("target_line").unwrap();
        app.jump_to_byte_offset(1, line1_offset + 3);
        assert_eq!(app.active_view().cursor.index, line1_offset + 3);
        assert!(app.active_viewport().row_number < app.active_view().height);

        // apply_text_edits back at top while cursor ends deep inside the long wrapped line.
        app.jump_to_byte_offset(0, deep_in_line0);
        assert!(app.apply_text_edits(
            &[TextEdit::new(
                LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 4)),
                "WORD".to_string(),
            )],
            CursorPlacement::TrackByteOffset,
        ));
        assert_eq!(app.active_view().cursor.index, deep_in_line0);
        assert!(app.active_viewport().row_number < app.active_view().height);
    }

    #[test]
    fn jump_to_lsp_position_clamps_out_of_range_line() {
        let content = "line0\nline1\nline2\nline3\nline4\n";
        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            content,
            80,
            4,
            false,
            None,
            "short.rs".to_string(),
            None,
            None,
            rx,
        );
        app.compute_line_starts_with_no_wrap();

        app.jump_to_lsp_position(LspPosition::new(500, 10));
        let total_lines = app.active_buffer().tree().get_line_feed_count() + 1;
        assert_eq!(app.active_view().cursor.index, content.len());
        assert!(
            app.active_viewport()
                .top_visible_line
                .hard_line_info
                .hard_line_no
                < total_lines
        );
        assert!(!app.active_viewport().window_text.is_empty());
        assert!(!app.active_viewport().render_lines.is_empty());
    }

    #[test]
    fn apply_text_edits_preserves_order_for_same_position_inserts() {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            "hello world\n",
            80,
            24,
            false,
            None,
            "order.rs".to_string(),
            None,
            None,
            rx,
        );
        app.compute_line_starts_with_no_wrap();
        app.active_view_mut().cursor.index = 5;

        let pos = LspPosition::new(0, 5);
        assert!(app.apply_text_edits(
            &[
                TextEdit::new(LspRange::new(pos, pos), "A".to_string()),
                TextEdit::new(LspRange::new(pos, pos), "B".to_string()),
                TextEdit::new(LspRange::new(pos, pos), "C".to_string()),
            ],
            CursorPlacement::TrackByteOffset,
        ));

        let mut text = String::new();
        app.active_buffer().tree().get_text(&mut text);
        assert_eq!(text, "helloABC world\n");
        assert_eq!(app.active_view().cursor.index, 8);
    }

    #[test]
    fn apply_text_edits_records_true_new_end_position_in_undo_stack() {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            "fn main() {}\n",
            80,
            24,
            false,
            None,
            "undo.rs".to_string(),
            None,
            None,
            rx,
        );
        app.compute_line_starts_with_no_wrap();

        assert!(app.apply_text_edits(
            &[TextEdit::new(
                LspRange::new(LspPosition::new(0, 10), LspPosition::new(0, 12)),
                "{\n    let x = 1;\n}".to_string(),
            )],
            CursorPlacement::TrackByteOffset,
        ));

        let last_undo = app
            .active_file()
            .undo_states
            .back()
            .expect("undo state recorded");
        assert_eq!(last_undo.edit.start_position, Point::new(0, 10));
        assert_eq!(last_undo.edit.old_end_position, Point::new(0, 12));
        assert_eq!(last_undo.edit.new_end_position, Point::new(2, 1));
    }

    #[test]
    fn apply_workspace_edit_applies_sequential_document_changes_and_reports_status() {
        use gen_lsp_types::{OptionalVersionedTextDocumentIdentifier, TextDocumentEdit};

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            "hello\n",
            80,
            24,
            false,
            None,
            "ws.rs".to_string(),
            None,
            None,
            rx,
        );
        app.compute_line_starts_with_no_wrap();
        let doc_uri = file_path_to_uri("/tmp/ws.rs").unwrap();
        let other_uri = file_path_to_uri("/tmp/other.rs").unwrap();
        app.active_file_mut().document_uri = Some(doc_uri.clone());
        app.active_file_mut().document_opened = true;
        app.active_file_mut().document_version = 1;

        // Two sequential TextDocumentEdits where the second depends on coordinates created by the first.
        let ws_edit = WorkspaceEdit {
            document_changes: Some(vec![
                DocumentChange::TextDocumentEdit(TextDocumentEdit {
                    text_document: OptionalVersionedTextDocumentIdentifier {
                        text_document_identifier: TextDocumentIdentifier {
                            uri: doc_uri.clone(),
                        },
                        version: Some(1),
                    },
                    edits: vec![Edit::TextEdit(TextEdit::new(
                        LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 5)),
                        "hello world".to_string(),
                    ))],
                }),
                DocumentChange::TextDocumentEdit(TextDocumentEdit {
                    text_document: OptionalVersionedTextDocumentIdentifier {
                        text_document_identifier: TextDocumentIdentifier {
                            uri: doc_uri.clone(),
                        },
                        version: Some(1),
                    },
                    edits: vec![Edit::TextEdit(TextEdit::new(
                        LspRange::new(LspPosition::new(0, 6), LspPosition::new(0, 11)),
                        "rust".to_string(),
                    ))],
                }),
            ]),
            ..Default::default()
        };
        app.apply_workspace_edit(&ws_edit);

        let mut text = String::new();
        app.active_buffer().tree().get_text(&mut text);
        assert_eq!(text, "hello rust\n");

        // WorkspaceEdit affecting only another file must NOT claim "Applied current file edits".
        app.active_file_mut().lsp_status_message = None;
        let other_only = WorkspaceEdit {
            document_changes: Some(vec![DocumentChange::TextDocumentEdit(TextDocumentEdit {
                text_document: OptionalVersionedTextDocumentIdentifier {
                    text_document_identifier: TextDocumentIdentifier {
                        uri: other_uri.clone(),
                    },
                    version: None,
                },
                edits: vec![Edit::TextEdit(TextEdit::new(
                    LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 1)),
                    "X".to_string(),
                ))],
            })]),
            ..Default::default()
        };
        app.apply_workspace_edit(&other_only);
        let status = app
            .active_file()
            .lsp_status_message
            .as_ref()
            .map(|(m, _)| m.as_str())
            .expect("status set for skipped other-file edit");
        assert!(!status.contains("Applied"));
        assert!(status.contains("1 other file(s)"));

        // Overlapping edits alongside other-file edits must preserve "Overlapping LSP edits rejected".
        app.active_file_mut().lsp_status_message = None;
        let overlapping = WorkspaceEdit {
            document_changes: Some(vec![
                DocumentChange::TextDocumentEdit(TextDocumentEdit {
                    text_document: OptionalVersionedTextDocumentIdentifier {
                        text_document_identifier: TextDocumentIdentifier { uri: doc_uri },
                        version: None,
                    },
                    edits: vec![
                        Edit::TextEdit(TextEdit::new(
                            LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 5)),
                            "aaa".to_string(),
                        )),
                        Edit::TextEdit(TextEdit::new(
                            LspRange::new(LspPosition::new(0, 2), LspPosition::new(0, 6)),
                            "bbb".to_string(),
                        )),
                    ],
                }),
                DocumentChange::TextDocumentEdit(TextDocumentEdit {
                    text_document: OptionalVersionedTextDocumentIdentifier {
                        text_document_identifier: TextDocumentIdentifier { uri: other_uri },
                        version: None,
                    },
                    edits: vec![Edit::TextEdit(TextEdit::new(
                        LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 1)),
                        "Y".to_string(),
                    ))],
                }),
            ]),
            ..Default::default()
        };
        app.apply_workspace_edit(&overlapping);
        assert_eq!(
            app.active_file()
                .lsp_status_message
                .as_ref()
                .map(|(m, s)| (m.as_str(), *s)),
            Some(("Overlapping LSP edits rejected", MessageType::Error))
        );
    }

    #[test]
    fn completion_resolve_clears_pending_on_resolved_selection_and_label_mismatch() {
        let (_ui_tx, ui_rx) = mpsc::channel();
        let (lsp_tx, lsp_rx) = mpsc::channel();
        let mut app = App::new(
            "fn main() {}\n",
            80,
            24,
            false,
            None,
            "resolve.rs".to_string(),
            None,
            None,
            ui_rx,
        );
        app.to_lsp_tx = Some(lsp_tx);
        app.server_capabilities = Some(ServerCapabilities {
            completion_provider: Some(gen_lsp_types::CompletionOptions {
                resolve_provider: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        });
        let mut resolved = HashSet::new();
        resolved.insert(0);
        app.active_file_mut().completion = CompletionUiState::Open(Box::new(CompletionState {
            all_items: vec![
                CompletionItem {
                    label: "already_resolved".to_string(),
                    ..Default::default()
                },
                CompletionItem {
                    label: "needs_resolve".to_string(),
                    ..Default::default()
                },
            ],
            filtered_indices: vec![0, 1],
            is_incomplete: false,
            selected: 1,
            scroll_offset: 0,
            triggered_by_char: false,
            doc_view: BufferView::default(),
            doc_focused: false,
            doc_keymap: NormalKeyParser::default(),
            pending_resolve_idx: None,
            resolved_indices: resolved,
            lowercase_filter_keys: Vec::new(),
        }));

        // Start resolving item 1, then move back to already-resolved item 0.
        app.request_resolve_selected_completion();
        assert!(matches!(
            lsp_rx.try_recv().unwrap(),
            ToLspMessage::Request {
                kind: LspRequestKind::CompletionResolve,
                ..
            }
        ));
        if let CompletionUiState::Open(ref mut state) = app.active_file_mut().completion {
            assert_eq!(state.pending_resolve_idx, Some(1));
            state.selected = 0;
        }
        app.request_resolve_selected_completion();
        if let CompletionUiState::Open(ref state) = app.active_file().completion {
            assert!(state.pending_resolve_idx.is_none());
        } else {
            panic!("expected open completion state");
        }
        assert!(app.active_file().completion_resolve_started_at.is_none());
        assert!(
            !app.pending_lsp_requests
                .contains_key(&LspRequestKind::CompletionResolve)
        );
        assert!(matches!(
            lsp_rx.try_recv().unwrap(),
            ToLspMessage::Cancel(LspRequestKind::CompletionResolve)
        ));

        // Now resolve item 1 again and return a mismatched label after loading delay.
        if let CompletionUiState::Open(ref mut state) = app.active_file_mut().completion {
            state.selected = 1;
        }
        app.request_resolve_selected_completion();
        let _ = lsp_rx.try_recv().unwrap();
        app.active_file_mut().completion_resolve_started_at = Some(
            Instant::now()
                .checked_sub(DOC_LOADING_DELAY + Duration::from_millis(10))
                .expect("clock uptime >= DOC_LOADING_DELAY"),
        );

        let changed = app.handle_lsp_completion_item_resolved(CompletionItem {
            label: "wrong_label".to_string(),
            ..Default::default()
        });
        assert!(changed);
        assert!(app.active_file().completion_resolve_started_at.is_none());
        if let CompletionUiState::Open(ref state) = app.active_file().completion {
            assert!(state.pending_resolve_idx.is_none());
            assert!(!state.resolved_indices.contains(&1));
        } else {
            panic!("expected open completion state");
        }
    }

    #[test]
    fn detect_formatting_options_ignores_block_comment_asterisks() {
        let source = concat!(
            "/*\n",
            " * Block comment line\n",
            " */\n",
            "fn main() {\n",
            "    let x = 1;\n",
            "}\n",
        );
        let (_tx, rx) = mpsc::channel();
        let app = App::new(
            source,
            80,
            24,
            false,
            None,
            "comment.rs".to_string(),
            None,
            None,
            rx,
        );
        let opts = app.detect_formatting_options();
        assert!(opts.insert_spaces);
        assert_eq!(opts.tab_size, 4);
    }

    #[test]
    fn document_sync_respects_none_and_save_include_text() {
        use gen_lsp_types::{SaveOptions, TextDocumentSyncOptions};

        let (_ui_tx, ui_rx) = mpsc::channel();
        let (lsp_tx, lsp_rx) = mpsc::channel();
        let mut app = App::new(
            "hello\n",
            80,
            24,
            false,
            None,
            "sync.rs".to_string(),
            None,
            None,
            ui_rx,
        );
        app.to_lsp_tx = Some(lsp_tx);
        app.active_file_mut().document_opened = true;
        app.active_file_mut().document_uri = Some(file_path_to_uri("/tmp/sync.rs").unwrap());

        // TextDocumentSyncKind::None suppresses didChange and didSave.
        app.server_capabilities = Some(ServerCapabilities {
            text_document_sync: Some(TextDocumentSync::Kind(TextDocumentSyncKind::None)),
            ..Default::default()
        });
        app.lsp_did_change_incremental(
            LspPosition::new(0, 0),
            LspPosition::new(0, 0),
            "x".to_string(),
        );
        app.lsp_did_change_full();
        app.lsp_did_save("hello\n".to_string());
        assert!(lsp_rx.try_recv().is_err());

        // Save::Bool(false) suppresses didSave.
        app.server_capabilities = Some(ServerCapabilities {
            text_document_sync: Some(TextDocumentSync::Options(TextDocumentSyncOptions {
                change: Some(TextDocumentSyncKind::Incremental),
                save: Some(Save::Bool(false)),
                ..Default::default()
            })),
            ..Default::default()
        });
        app.lsp_did_save("hello\n".to_string());
        assert!(lsp_rx.try_recv().is_err());

        // Save::Bool(true) sends didSave with text: None.
        app.server_capabilities = Some(ServerCapabilities {
            text_document_sync: Some(TextDocumentSync::Options(TextDocumentSyncOptions {
                change: Some(TextDocumentSyncKind::Incremental),
                save: Some(Save::Bool(true)),
                ..Default::default()
            })),
            ..Default::default()
        });
        app.lsp_did_save("hello\n".to_string());
        match lsp_rx.try_recv().unwrap() {
            ToLspMessage::Notification(n) => {
                assert_eq!(n.method, "textDocument/didSave");
                assert!(n.params.get("text").is_none());
            }
            _ => panic!("expected didSave notification"),
        }

        // SaveOptions { include_text: Some(true) } attaches text.
        app.server_capabilities = Some(ServerCapabilities {
            text_document_sync: Some(TextDocumentSync::Options(TextDocumentSyncOptions {
                change: Some(TextDocumentSyncKind::Incremental),
                save: Some(Save::SaveOptions(SaveOptions::new(Some(true)))),
                ..Default::default()
            })),
            ..Default::default()
        });
        app.lsp_did_save("hello\n".to_string());
        match lsp_rx.try_recv().unwrap() {
            ToLspMessage::Notification(n) => {
                assert_eq!(n.method, "textDocument/didSave");
                assert_eq!(n.params["text"], "hello\n");
            }
            _ => panic!("expected didSave notification with text"),
        }
    }

    #[test]
    fn execute_lsp_command_cleans_up_token_on_closed_channel() {
        let (_ui_tx, ui_rx) = mpsc::channel();
        let (lsp_tx, lsp_rx) = mpsc::channel();
        drop(lsp_rx);
        let mut app = App::new(
            "fn main() {}\n",
            80,
            24,
            false,
            None,
            "cmd.rs".to_string(),
            None,
            None,
            ui_rx,
        );
        app.to_lsp_tx = Some(lsp_tx);
        app.execute_lsp_command(&Command::new(
            "Run".to_string(),
            None,
            "test.cmd".to_string(),
            None,
        ));
        assert!(
            !app.pending_lsp_requests
                .contains_key(&LspRequestKind::ExecuteCommand)
        );
    }

    #[test]
    fn closed_channel_leaves_no_stuck_pending_states() {
        let (_ui_tx, ui_rx) = mpsc::channel();
        let (lsp_tx, lsp_rx) = mpsc::channel();
        drop(lsp_rx);
        let mut app = App::new(
            "fn main() {}\n",
            80,
            24,
            false,
            None,
            "closed.rs".to_string(),
            None,
            None,
            ui_rx,
        );
        app.to_lsp_tx = Some(lsp_tx);
        app.active_file_mut().document_uri = Some(file_path_to_uri("/tmp/closed.rs").unwrap());
        app.active_file_mut().document_opened = true;
        app.server_capabilities = Some(ServerCapabilities {
            completion_provider: Some(gen_lsp_types::CompletionOptions {
                resolve_provider: Some(true),
                ..Default::default()
            }),
            code_action_provider: Some(CodeActionProvider::Bool(true)),
            document_formatting_provider: Some(DocumentFormattingProvider::Bool(true)),
            ..Default::default()
        });

        // Completion request on closed channel must not stick in Pending.
        app.request_completions(CompletionTriggerKind::Invoked, None);
        assert!(matches!(
            app.active_file().completion,
            CompletionUiState::Closed
        ));
        assert!(
            !app.pending_lsp_requests
                .contains_key(&LspRequestKind::Completion)
        );
        assert_eq!(
            app.active_file()
                .lsp_status_message
                .as_ref()
                .map(|(m, s)| (m.as_str(), *s)),
            Some(("LSP not ready", MessageType::Warning))
        );

        // Completion resolve on closed channel must not set pending_resolve_idx.
        app.active_file_mut().completion = CompletionUiState::Open(Box::new(CompletionState {
            all_items: vec![CompletionItem {
                label: "item".to_string(),
                ..Default::default()
            }],
            filtered_indices: vec![0],
            is_incomplete: false,
            selected: 0,
            scroll_offset: 0,
            triggered_by_char: false,
            doc_view: BufferView::default(),
            doc_focused: false,
            doc_keymap: NormalKeyParser::default(),
            pending_resolve_idx: None,
            resolved_indices: HashSet::new(),
            lowercase_filter_keys: Vec::new(),
        }));
        app.request_resolve_selected_completion();
        if let CompletionUiState::Open(ref state) = app.active_file().completion {
            assert!(state.pending_resolve_idx.is_none());
        } else {
            panic!("expected open completion state");
        }
        assert!(app.active_file().completion_resolve_started_at.is_none());
        assert!(
            !app.pending_lsp_requests
                .contains_key(&LspRequestKind::CompletionResolve)
        );

        // Code action request on closed channel must not stick in Pending.
        app.active_file_mut().lsp_status_message = None;
        app.request_code_actions();
        assert!(matches!(
            app.active_file().code_actions,
            CodeActionUiState::Closed
        ));
        assert!(
            !app.pending_lsp_requests
                .contains_key(&LspRequestKind::CodeAction)
        );
        assert_eq!(
            app.active_file()
                .lsp_status_message
                .as_ref()
                .map(|(m, s)| (m.as_str(), *s)),
            Some(("LSP not ready", MessageType::Warning))
        );

        // Code action resolve on closed channel must not stick in Pending.
        app.active_file_mut().lsp_status_message = None;
        app.active_file_mut().code_actions = CodeActionUiState::Open(CodeActionState {
            actions: vec![CodeActionResponse::CodeAction(CodeAction {
                title: "Deferred action".to_string(),
                data: Some(serde_json::json!({ "id": 1 })),
                ..Default::default()
            })],
            selected: 0,
            scroll_offset: 0,
            version: app.active_file().document_version,
        });
        app.apply_selected_code_action();
        assert!(matches!(
            app.active_file().code_actions,
            CodeActionUiState::Closed
        ));
        assert!(
            !app.pending_lsp_requests
                .contains_key(&LspRequestKind::CodeActionResolve)
        );

        // Formatting request on closed channel must not set formatting_pending_version.
        app.active_file_mut().lsp_status_message = None;
        app.request_formatting();
        assert!(app.active_file().formatting_pending_version.is_none());
        assert!(
            !app.pending_lsp_requests
                .contains_key(&LspRequestKind::Formatting)
        );
        assert_eq!(
            app.active_file()
                .lsp_status_message
                .as_ref()
                .map(|(m, s)| (m.as_str(), *s)),
            Some(("LSP not ready", MessageType::Warning))
        );

        // didChange must not bump document_version when send fails.
        let before_version = app.active_file().document_version;
        app.lsp_did_change_full();
        assert_eq!(app.active_file().document_version, before_version);
        app.lsp_did_change_incremental(
            LspPosition::new(0, 0),
            LspPosition::new(0, 0),
            "x".to_string(),
        );
        assert_eq!(app.active_file().document_version, before_version);
    }

    #[test]
    fn filter_completion_items_matches_uppercase_when_lowercase_keys_empty() {
        let items = vec![
            CompletionItem {
                label: "MyStruct".to_string(),
                ..Default::default()
            },
            CompletionItem {
                label: "FooBarBaz".to_string(),
                ..Default::default()
            },
            CompletionItem {
                label: "unrelated".to_string(),
                ..Default::default()
            },
        ];
        assert_eq!(App::filter_completion_items(&items, &[], "mys"), vec![0]);
        assert_eq!(App::filter_completion_items(&items, &[], "fbb"), vec![1]);
        assert!(App::filter_completion_items(&items, &[], "zzz").is_empty());
    }

    #[test]
    fn lsp_did_save_document_respects_save_bool_false_and_include_text_false() {
        use gen_lsp_types::{SaveOptions, TextDocumentSyncOptions};

        let (_ui_tx, ui_rx) = mpsc::channel();
        let (lsp_tx, lsp_rx) = mpsc::channel();
        let mut app = App::new(
            "hello\n",
            80,
            24,
            false,
            None,
            "save.rs".to_string(),
            None,
            None,
            ui_rx,
        );
        app.to_lsp_tx = Some(lsp_tx);
        let uri = file_path_to_uri("/tmp/other_save.rs").unwrap();

        // Save::Bool(false) suppresses didSave.
        app.server_capabilities = Some(ServerCapabilities {
            text_document_sync: Some(TextDocumentSync::Options(TextDocumentSyncOptions {
                change: Some(TextDocumentSyncKind::Incremental),
                save: Some(Save::Bool(false)),
                ..Default::default()
            })),
            ..Default::default()
        });
        app.lsp_did_save_document(true, Some(&uri), "hello\n".to_string());
        assert!(lsp_rx.try_recv().is_err());

        // SaveOptions { include_text: Some(false) } omits text field.
        app.server_capabilities = Some(ServerCapabilities {
            text_document_sync: Some(TextDocumentSync::Options(TextDocumentSyncOptions {
                change: Some(TextDocumentSyncKind::Incremental),
                save: Some(Save::SaveOptions(SaveOptions::new(Some(false)))),
                ..Default::default()
            })),
            ..Default::default()
        });
        app.lsp_did_save_document(true, Some(&uri), "hello\n".to_string());
        match lsp_rx.try_recv().unwrap() {
            ToLspMessage::Notification(n) => {
                assert_eq!(n.method, "textDocument/didSave");
                assert!(n.params.get("text").is_none());
            }
            _ => panic!("expected didSave notification without text"),
        }
    }

    #[test]
    fn lsp_did_close_all_closes_all_opened_tabs_and_clears_flags() {
        let dir = std::env::temp_dir().join(format!(
            "tuixt-did-close-all-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let second = dir.join("second.rs");
        let third = dir.join("third.rs");
        std::fs::write(&second, "fn two() {}\n").unwrap();
        std::fs::write(&third, "fn three() {}\n").unwrap();

        let (_ui_tx, ui_rx) = mpsc::channel();
        let (lsp_tx, lsp_rx) = mpsc::channel();
        let mut app = App::new(
            "fn one() {}\n",
            80,
            24,
            false,
            None,
            dir.join("first.rs").to_string_lossy().to_string(),
            None,
            None,
            ui_rx,
        );
        app.to_lsp_tx = Some(lsp_tx);
        app.open_file_in_tab(&second.to_string_lossy(), OpenMode::ExistingOnly)
            .unwrap();
        app.open_file_in_tab(&third.to_string_lossy(), OpenMode::ExistingOnly)
            .unwrap();

        let uri1 = file_path_to_uri(dir.join("first.rs").to_str().unwrap()).unwrap();
        let uri2 = file_path_to_uri(second.to_str().unwrap()).unwrap();
        let uri3 = file_path_to_uri(third.to_str().unwrap()).unwrap();
        app.documents[0].file.document_uri = Some(uri1.clone());
        app.documents[0].file.document_opened = true;
        app.documents[1].file.document_uri = Some(uri2);
        app.documents[1].file.document_opened = false;
        app.documents[2].file.document_uri = Some(uri3.clone());
        app.documents[2].file.document_opened = true;
        while lsp_rx.try_recv().is_ok() {}

        app.lsp_did_close_all();

        for doc in &app.documents {
            assert!(!doc.file.document_opened);
        }
        let mut closed_uris = Vec::new();
        while let Ok(msg) = lsp_rx.try_recv() {
            match msg {
                ToLspMessage::Notification(n) => {
                    assert_eq!(n.method, "textDocument/didClose");
                    closed_uris.push(
                        n.params["textDocument"]["uri"]
                            .as_str()
                            .unwrap()
                            .to_string(),
                    );
                }
                _ => panic!("expected didClose notification"),
            }
        }
        assert_eq!(
            closed_uris,
            vec![
                AsRef::<str>::as_ref(&uri1).to_string(),
                AsRef::<str>::as_ref(&uri3).to_string()
            ]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_workspace_edit_reports_skipped_snippet_edits() {
        use gen_lsp_types::{
            OptionalVersionedTextDocumentIdentifier, SnippetTextEdit, StringValue, TextDocumentEdit,
        };

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            "hello\n",
            80,
            24,
            false,
            None,
            "snip.rs".to_string(),
            None,
            None,
            rx,
        );
        app.compute_line_starts_with_no_wrap();
        let doc_uri = file_path_to_uri("/tmp/snip.rs").unwrap();
        app.active_file_mut().document_uri = Some(doc_uri.clone());
        app.active_file_mut().document_opened = true;
        app.active_file_mut().document_version = 1;

        let ws_edit = WorkspaceEdit {
            document_changes: Some(vec![DocumentChange::TextDocumentEdit(TextDocumentEdit {
                text_document: OptionalVersionedTextDocumentIdentifier {
                    text_document_identifier: TextDocumentIdentifier { uri: doc_uri },
                    version: Some(1),
                },
                edits: vec![Edit::SnippetTextEdit(SnippetTextEdit {
                    range: LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 0)),
                    snippet: StringValue::new("$0".to_string()),
                    annotation_id: None,
                })],
            })]),
            ..Default::default()
        };
        app.apply_workspace_edit(&ws_edit);
        assert_eq!(
            app.active_file()
                .lsp_status_message
                .as_ref()
                .map(|(m, s)| (m.as_str(), *s)),
            Some(("Skipped edits (1 snippet edit(s))", MessageType::Warning))
        );
    }
}
