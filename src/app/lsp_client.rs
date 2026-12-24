use std::time::Instant;

use gen_lsp_types::{
    CodeActionProvider, CompletionContext, CompletionItem, CompletionParams, CompletionTriggerKind,
    Diagnostic, DocumentFormattingProvider, FormattingOptions, MessageType, TextEdit, Uri,
};
use lsp_server::Notification;

use super::*;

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
        let clamped = byte_offset.min(self.active_buffer().tree().get_tree_len());
        let mut low = 0usize;
        let mut high = self.active_buffer().tree().get_line_feed_count();
        while low < high {
            let mid = low + (high - low).div_ceil(2);
            if self.active_buffer().tree().get_start_offset_of_a_line(mid) <= clamped {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        let line = low;
        let line_start = self.active_buffer().tree().get_start_offset_of_a_line(line);
        let mut prefix = String::new();
        self.active_buffer().tree().get_sub_text(
            &mut prefix,
            line_start,
            clamped.saturating_sub(line_start),
        );
        LspPosition::new(line as u32, prefix.encode_utf16().count() as u32)
    }
    pub(super) fn byte_offset_to_ts_point(&self, byte_offset: usize) -> Point {
        let clamped = byte_offset.min(self.active_buffer().tree().get_tree_len());
        let mut low = 0usize;
        let mut high = self.active_buffer().tree().get_line_feed_count();
        while low < high {
            let mid = low + (high - low).div_ceil(2);
            if self.active_buffer().tree().get_start_offset_of_a_line(mid) <= clamped {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        let line_start = self.active_buffer().tree().get_start_offset_of_a_line(low);
        Point::new(low, clamped.saturating_sub(line_start))
    }
    pub(super) fn lsp_position_to_byte_offset(&self, pos: LspPosition) -> usize {
        let line = pos.line as usize;
        let total_lines = self.active_buffer().tree().get_line_feed_count() + 1;
        if line >= total_lines {
            return self.active_buffer().tree().get_tree_len();
        }
        let line_start = self.active_buffer().tree().get_start_offset_of_a_line(line);
        let mut line_text = String::new();
        self.active_buffer()
            .tree()
            .get_line_text(line, &mut line_text);
        let trimmed = line_text.trim_end_matches(&['\r', '\n'][..]);
        let mut utf16_col = 0u32;
        for (byte_idx, ch) in trimmed.char_indices() {
            if utf16_col >= pos.character {
                return line_start + byte_idx;
            }
            utf16_col += ch.len_utf16() as u32;
        }
        line_start + trimmed.len()
    }
    pub(super) fn uses_full_document_sync(&self) -> bool {
        match self
            .server_capabilities
            .as_ref()
            .and_then(|caps| caps.text_document_sync.as_ref())
        {
            Some(TextDocumentSync::Kind(kind)) => *kind == TextDocumentSyncKind::Full,
            Some(TextDocumentSync::Options(opts)) => {
                opts.change == Some(TextDocumentSyncKind::Full)
            }
            None => false,
        }
    }
    pub(super) fn send_lsp_notification(&self, method: &str, params: serde_json::Value) {
        if let Some(ref tx) = self.to_lsp_tx {
            let _ = tx.send(ToLspMessage::Notification(Notification {
                method: method.to_string(),
                params,
            }));
        }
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
        if let Ok(params) = serde_json::to_value(params) {
            self.send_lsp_notification("textDocument/didOpen", params);
        }
        self.active_file_mut().document_opened = true;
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
        if self.uses_full_document_sync() {
            self.lsp_did_change_full();
            return;
        }
        let Some(uri) = self.active_file().document_uri.clone() else {
            return;
        };
        self.active_file_mut().document_version += 1;
        let change = TextDocumentContentChangeEvent::TextDocumentContentChangePartial(
            TextDocumentContentChangePartial::new(LspRange::new(start, end), None, text),
        );
        let params = DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                text_document_identifier: TextDocumentIdentifier { uri: uri.clone() },
                version: self.active_file().document_version,
            },
            content_changes: vec![change],
        };
        if let Ok(params) = serde_json::to_value(params) {
            self.send_lsp_notification("textDocument/didChange", params);
        }
    }
    pub(super) fn lsp_did_change_full(&mut self) {
        if !self.active_file().document_opened {
            return;
        }
        let Some(uri) = self.active_file().document_uri.clone() else {
            return;
        };
        self.active_file_mut().document_version += 1;
        let mut text = String::with_capacity(self.active_buffer().tree().get_tree_len());
        self.active_buffer().tree().get_text(&mut text);
        let change = TextDocumentContentChangeEvent::TextDocumentContentChangeWholeDocument(
            TextDocumentContentChangeWholeDocument { text },
        );
        let params = DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                text_document_identifier: TextDocumentIdentifier { uri: uri.clone() },
                version: self.active_file().document_version,
            },
            content_changes: vec![change],
        };
        if let Ok(params) = serde_json::to_value(params) {
            self.send_lsp_notification("textDocument/didChange", params);
        }
    }
    pub(super) fn lsp_did_save(&self, text: String) {
        if !self.active_file().document_opened {
            return;
        }
        let Some(ref uri) = self.active_file().document_uri else {
            return;
        };
        let params = DidSaveTextDocumentParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            text: Some(text),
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
        if !matches!(self.active_file().completion, CompletionUiState::Open(_)) {
            self.active_file_mut().completion = CompletionUiState::Pending { triggered_by_char };
        }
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
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position,
            },
        };
        let Ok(params) = serde_json::to_value(params) else {
            return;
        };
        let token = self.track_lsp_request(LspRequestKind::Completion);
        if let Some(ref tx) = self.to_lsp_tx {
            let _ = tx.send(ToLspMessage::Request {
                method: "textDocument/completion".to_string(),
                params,
                kind: LspRequestKind::Completion,
                token,
            });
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
        let mut should_resolve = false;
        match &mut self.active_file_mut().completion {
            CompletionUiState::Closed => {
                if !self.is_cursor_in_comment_or_string() {
                    self.request_completions(CompletionTriggerKind::Invoked, None);
                }
            }
            CompletionUiState::Pending { .. } => {}
            CompletionUiState::Open(state) => {
                if state.is_incomplete {
                    self.request_completions(
                        CompletionTriggerKind::TriggerForIncompleteCompletions,
                        None,
                    );
                } else {
                    state.ensure_filter_keys();
                    state.filtered_indices = Self::filter_completion_items(
                        &state.all_items,
                        &state.lowercase_filter_keys,
                        &prefix,
                    );
                    state.selected = 0;
                    state.scroll_offset = 0;
                    state.doc_view = BufferView::default();
                    state.doc_focused = false;
                    state.doc_keymap.clear();
                    if state.filtered_indices.is_empty() {
                        self.close_completion();
                    } else {
                        self.active_file_mut().completion_popup_inner_width =
                            Some(Self::compute_completion_popup_inner_width(
                                &state.all_items,
                                &state.filtered_indices,
                            ));
                        should_resolve = true;
                    }
                }
            }
        }
        if should_resolve {
            self.request_resolve_selected_completion();
        }
    }
    pub(super) fn update_completion_after_backspace(&mut self) {
        let prefix = self.identifier_prefix_at_cursor();
        let mut should_resolve = false;
        match &mut self.active_file_mut().completion {
            CompletionUiState::Closed => {}
            CompletionUiState::Pending { triggered_by_char } => {
                if prefix.is_empty() && !*triggered_by_char {
                    self.close_completion();
                }
            }
            CompletionUiState::Open(state) => {
                if prefix.is_empty() && !state.triggered_by_char {
                    self.close_completion();
                } else if state.is_incomplete {
                    self.request_completions(
                        CompletionTriggerKind::TriggerForIncompleteCompletions,
                        None,
                    );
                } else {
                    state.ensure_filter_keys();
                    state.filtered_indices = Self::filter_completion_items(
                        &state.all_items,
                        &state.lowercase_filter_keys,
                        &prefix,
                    );
                    state.selected = 0;
                    state.scroll_offset = 0;
                    state.doc_view = BufferView::default();
                    state.doc_focused = false;
                    state.doc_keymap.clear();
                    if state.filtered_indices.is_empty() {
                        self.close_completion();
                    } else {
                        self.active_file_mut().completion_popup_inner_width =
                            Some(Self::compute_completion_popup_inner_width(
                                &state.all_items,
                                &state.filtered_indices,
                            ));
                        should_resolve = true;
                    }
                }
            }
        }
        if should_resolve {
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
        if !self.completion_resolve_supported() {
            return;
        }
        if self.to_lsp_tx.is_none() {
            return;
        }
        let CompletionUiState::Open(ref mut state) = self.active_file_mut().completion else {
            return;
        };
        let Some(&item_idx) = state.filtered_indices.get(state.selected) else {
            return;
        };
        if state.resolved_indices.contains(&item_idx) || state.pending_resolve_idx == Some(item_idx)
        {
            return;
        }
        let Some(item) = state.all_items.get(item_idx) else {
            return;
        };
        if item.documentation.is_some() && item.detail.is_some() {
            state.resolved_indices.insert(item_idx);
            if state.pending_resolve_idx.take().is_some() {
                if let Some(ref tx) = self.to_lsp_tx {
                    let _ = tx.send(ToLspMessage::Cancel(LspRequestKind::CompletionResolve));
                }
                self.pending_lsp_requests
                    .remove(&LspRequestKind::CompletionResolve);
            }
            self.active_file_mut().completion_resolve_started_at = None;
            return;
        }
        let Ok(params) = serde_json::to_value(item) else {
            return;
        };
        state.pending_resolve_idx = Some(item_idx);
        self.active_file_mut().completion_resolve_started_at = Some(Instant::now());
        let token = self.track_lsp_request(LspRequestKind::CompletionResolve);
        if let Some(ref tx) = self.to_lsp_tx {
            let _ = tx.send(ToLspMessage::Request {
                method: "completionItem/resolve".to_string(),
                params,
                kind: LspRequestKind::CompletionResolve,
                token,
            });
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
        let Some(item_idx) = state.pending_resolve_idx else {
            return false;
        };
        let Some(item) = state.all_items.get_mut(item_idx) else {
            state.pending_resolve_idx = None;
            doc.file.completion_resolve_started_at = None;
            return had_visible_loading;
        };
        if item.label != resolved.label {
            return false;
        }
        state.pending_resolve_idx = None;
        doc.file.completion_resolve_started_at = None;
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
            let text = lowercase_keys
                .get(idx)
                .map(String::as_str)
                .unwrap_or_else(|| item.filter_text.as_deref().unwrap_or(&item.label));
            let mut chars = text.chars();
            let starts_with = needle
                .iter()
                .all(|&expected| chars.next() == Some(expected));
            if starts_with {
                prefix_matches.push(idx);
            } else if Self::is_subsequence_ci(&needle, text) {
                fuzzy_matches.push(idx);
            }
        }

        prefix_matches.extend(fuzzy_matches);
        prefix_matches
    }
    pub(super) fn is_subsequence_ci(needle: &[char], text: &str) -> bool {
        let mut n_idx = 0;
        for ch in text.chars() {
            if n_idx < needle.len() && ch == needle[n_idx] {
                n_idx += 1;
            }
        }
        n_idx == needle.len()
    }
    pub(super) fn identifier_prefix_at_cursor(&self) -> String {
        if self.active_view().cursor.index == 0 {
            return String::new();
        }
        let line_start = self.active_buffer().tree().get_start_offset_of_a_line(
            self.byte_offset_to_lsp_position(self.active_view().cursor.index)
                .line as usize,
        );
        let mut before = String::new();
        self.active_buffer().tree().get_sub_text(
            &mut before,
            line_start,
            self.active_view().cursor.index.saturating_sub(line_start),
        );
        let mut start_in_before = before.len();
        for (idx, ch) in before.char_indices().rev() {
            if ch.is_alphanumeric() || ch == '_' {
                start_in_before = idx;
            } else {
                break;
            }
        }
        before[start_in_before..].to_string()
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
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range,
            context: CodeActionContext {
                diagnostics,
                only: None,
                trigger_kind: Some(CodeActionTriggerKind::Invoked),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };

        self.active_file_mut().code_actions = CodeActionUiState::Pending {
            version: self.active_file().document_version,
            resolving: false,
        };
        let Ok(params) = serde_json::to_value(params) else {
            return;
        };
        let token = self.track_lsp_request(LspRequestKind::CodeAction);
        if let Some(ref tx) = self.to_lsp_tx {
            let _ = tx.send(ToLspMessage::Request {
                method: "textDocument/codeAction".to_string(),
                params,
                kind: LspRequestKind::CodeAction,
                token,
            });
        }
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
        let token = self.track_lsp_request(LspRequestKind::Definition);
        if let Some(ref tx) = self.to_lsp_tx {
            let _ = tx.send(ToLspMessage::Request {
                method: "textDocument/definition".to_string(),
                params,
                kind: LspRequestKind::Definition,
                token,
            });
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
        let token = self.track_lsp_request(LspRequestKind::Hover);
        if let Some(ref tx) = self.to_lsp_tx {
            let _ = tx.send(ToLspMessage::Request {
                method: "textDocument/hover".to_string(),
                params,
                kind: LspRequestKind::Hover,
                token,
            });
        }
        self.set_lsp_status("Loading documentation...", MessageType::Info);
    }
    pub(super) fn detect_formatting_options(&self) -> FormattingOptions {
        let total_lines = self.active_buffer().tree().get_line_feed_count() + 1;
        let mut uses_tabs = false;
        let mut detected_indent: Option<usize> = None;
        for line_no in 0..total_lines.min(200) {
            let mut line_text = String::new();
            self.active_buffer()
                .tree()
                .get_line_text(line_no, &mut line_text);
            let line = line_text.trim_end_matches(&['\r', '\n'][..]);
            let leading_spaces = line.bytes().take_while(|b| *b == b' ').count();
            if line.as_bytes().first() == Some(&b'\t') {
                uses_tabs = true;
            } else if leading_spaces > 0 && leading_spaces < line.len() {
                detected_indent =
                    Some(detected_indent.map_or(leading_spaces, |d| d.min(leading_spaces)));
            }
        }
        let tab_size = if uses_tabs {
            4
        } else {
            detected_indent.unwrap_or(4).clamp(1, 8) as u32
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
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            options: self.detect_formatting_options(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        };

        self.active_file_mut().formatting_pending_version =
            Some(self.active_file().document_version);
        let Ok(params) = serde_json::to_value(params) else {
            return;
        };
        let token = self.track_lsp_request(LspRequestKind::Formatting);
        if let Some(ref tx) = self.to_lsp_tx {
            let _ = tx.send(ToLspMessage::Request {
                method: "textDocument/formatting".to_string(),
                params,
                kind: LspRequestKind::Formatting,
                token,
            });
        }
        self.set_lsp_status("Formatting...", MessageType::Info);
    }
    pub(super) fn handle_lsp_code_actions(&mut self, actions: Vec<CodeActionResponse>) {
        let pending_version = match self.active_file().code_actions {
            CodeActionUiState::Pending {
                version,
                resolving: false,
            } => version,
            _ => return,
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
        let pending_version = match self.active_file().code_actions {
            CodeActionUiState::Pending {
                version,
                resolving: true,
            } => version,
            _ => return,
        };
        self.active_file_mut().code_actions = CodeActionUiState::Closed;
        if pending_version != self.active_file().document_version {
            self.set_lsp_status(
                "Code action discarded (buffer changed)",
                MessageType::Warning,
            );
            if matches!(self.active_document().mode, Mode::Visual) {
                self.active_document_mut().mode = Mode::Normal;
            }
            return;
        }
        self.execute_code_action(action);
        if matches!(self.active_document().mode, Mode::Visual) {
            self.active_document_mut().mode = Mode::Normal;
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
        if self.apply_text_edits(&edits, true) {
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
                    let Some(tx) = self.to_lsp_tx.clone() else {
                        return;
                    };
                    self.active_file_mut().code_actions = CodeActionUiState::Pending {
                        version: self.active_file().document_version,
                        resolving: true,
                    };
                    let Ok(params) = serde_json::to_value(&ca) else {
                        self.active_file_mut().code_actions = CodeActionUiState::Closed;
                        return;
                    };
                    let token = self.track_lsp_request(LspRequestKind::CodeActionResolve);
                    let _ = tx.send(ToLspMessage::Request {
                        method: "codeAction/resolve".to_string(),
                        params,
                        kind: LspRequestKind::CodeActionResolve,
                        token,
                    });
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
        let Some(tx) = self.to_lsp_tx.clone() else {
            self.set_lsp_status("LSP not ready", MessageType::Warning);
            return;
        };
        let params = ExecuteCommandParams {
            command: command.command.clone(),
            arguments: command.arguments.clone(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        };
        let Ok(params) = serde_json::to_value(params) else {
            return;
        };
        let token = self.track_lsp_request(LspRequestKind::ExecuteCommand);
        let _ = tx.send(ToLspMessage::Request {
            method: "workspace/executeCommand".to_string(),
            params,
            kind: LspRequestKind::ExecuteCommand,
            token,
        });
        self.set_lsp_status(format!("Running: {}", command.title), MessageType::Info);
    }
    pub(super) fn apply_workspace_edit(&mut self, edit: &WorkspaceEdit) {
        let Some(doc_uri) = self.active_file().document_uri.clone() else {
            return;
        };
        let mut current_edits: Vec<TextEdit> = Vec::new();
        let mut skipped_other_files = 0usize;
        let mut skipped_file_ops = 0usize;
        let mut version_mismatch = false;

        if let Some(ref doc_changes) = edit.document_changes {
            for change in doc_changes {
                match change {
                    DocumentChange::TextDocumentEdit(tde) => {
                        if tde.text_document.text_document_identifier.uri == doc_uri {
                            if tde
                                .text_document
                                .version
                                .is_some_and(|v| v != self.active_file().document_version)
                            {
                                version_mismatch = true;
                                continue;
                            }
                            for e in &tde.edits {
                                match e {
                                    Edit::TextEdit(te) => current_edits.push(te.clone()),
                                    Edit::AnnotatedTextEdit(ate) => {
                                        current_edits.push(ate.text_edit.clone())
                                    }
                                    Edit::SnippetTextEdit(_) => {}
                                }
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
                    current_edits.extend(file_edits.iter().cloned());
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
        if !current_edits.is_empty() {
            self.apply_text_edits(&current_edits, false);
        }
        if skipped_other_files > 0 || skipped_file_ops > 0 {
            self.set_lsp_status(
                format!(
                    "Applied current file edits (skipped {skipped_other_files} other file(s), {skipped_file_ops} file op(s))"
                ),
                MessageType::Warning,
            );
        }
    }
    pub(super) fn apply_text_edits(&mut self, edits: &[TextEdit], preserve_line_col: bool) -> bool {
        if edits.is_empty() {
            return false;
        }
        let mut byte_edits: Vec<(usize, usize, &str)> = edits
            .iter()
            .map(|e| {
                let mut start = self.lsp_position_to_byte_offset(e.range.start);
                let mut end = self.lsp_position_to_byte_offset(e.range.end);
                if end < start {
                    std::mem::swap(&mut start, &mut end);
                }
                (start, end, e.new_text.as_str())
            })
            .collect();

        byte_edits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

        // Reject overlapping edits rather than corrupting the buffer.
        for pair in byte_edits.windows(2) {
            if pair[1].1 > pair[0].0 {
                self.set_lsp_status("Overlapping LSP edits rejected", MessageType::Error);
                return false;
            }
        }

        let mut existing = String::new();
        byte_edits.retain(|&(start, end, new_text)| {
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
            return false;
        }

        let orig_cursor = self.active_view().cursor.index;
        let orig_line = self.current_hard_line();
        let orig_col = self.active_viewport().line_column;
        let orig_top_line = self
            .active_viewport()
            .top_visible_line
            .hard_line_info
            .hard_line_no;

        let min_start = byte_edits.iter().map(|&(s, _, _)| s).min().unwrap();
        let max_old_end = byte_edits.iter().map(|&(_, e, _)| e).max().unwrap();
        let total_delta: isize = byte_edits
            .iter()
            .map(|&(s, e, t)| t.len() as isize - (e - s) as isize)
            .sum();
        let max_new_end = (max_old_end as isize + total_delta).max(min_start as isize) as usize;
        let mut batch_byte_edit = ByteEdit {
            start_byte: min_start,
            old_end_byte: max_old_end,
            new_end_byte: max_new_end,
            start_position: self.byte_offset_to_ts_point(min_start),
            old_end_position: self.byte_offset_to_ts_point(max_old_end),
            new_end_position: Point::new(0, 0),
        };

        self.push_undo_state(self.snapshot(batch_byte_edit));
        self.active_file_mut().redo_states.clear();
        self.active_buffer_mut().mark_dirty();

        self.active_buffer_mut().tree_mut().batch_edit(|tree| {
            for &(start, end, new_text) in &byte_edits {
                if end > start {
                    tree.delete(start, end - start);
                }
                if !new_text.is_empty() {
                    tree.insert(new_text, start);
                }
            }
        });

        batch_byte_edit.new_end_position = self.byte_offset_to_ts_point(max_new_end);
        let new_total_lines = self.active_buffer().tree().get_line_feed_count() + 1;
        let new_tree_len = self.active_buffer().tree().get_tree_len();

        let (new_cursor, target_line) = if preserve_line_col {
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
                cursor = line_start + trimmed.floor_char_boundary(trimmed.len().saturating_sub(1));
            }
            (cursor.min(new_tree_len), line)
        } else {
            let mut shift: isize = 0;
            let mut cursor = orig_cursor;
            for &(start, end, new_text) in byte_edits.iter().rev() {
                if end <= orig_cursor {
                    shift += new_text.len() as isize - (end - start) as isize;
                    cursor = (orig_cursor as isize + shift).max(0) as usize;
                } else if start < orig_cursor {
                    cursor = ((start + new_text.len()) as isize + shift).max(0) as usize;
                    break;
                } else {
                    break;
                }
            }
            let cursor = cursor.min(new_tree_len);
            let line = self.byte_offset_to_lsp_position(cursor).line as usize;
            (cursor, line)
        };

        let clamped_top = orig_top_line.min(new_total_lines.saturating_sub(1));
        let new_top_line = get_new_top_line(
            clamped_top as i32,
            self.active_view().height as i32,
            target_line as i32,
            0,
        );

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
            self.request_more_lines();
        }
        self.compute_position_from_index_due_to_insertion();
        self.compute_new_horizontal_start_line();

        self.reparse_syntax_tree(batch_byte_edit);
        self.lsp_did_change_full();
        true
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
        for diagnostic in &diagnostics {
            max_end = max_end.max(diagnostic.range.end.line);
            doc.file.diagnostic_prefix_max_end.push(max_end);
        }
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
    pub(super) fn jump_to_diagnostic(&mut self, forward: bool) {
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
                    d.range.start.line as usize,
                    self.lsp_position_to_byte_offset(d.range.start),
                )
            })
            .collect();

        let (target_line, target_offset) = if forward {
            targets
                .iter()
                .copied()
                .find(|&(_, off)| off > cursor_offset)
                .unwrap_or(targets[0])
        } else {
            targets
                .iter()
                .copied()
                .rev()
                .find(|&(_, off)| off < cursor_offset)
                .unwrap_or(*targets.last().unwrap())
        };
        self.jump_to_byte_offset(target_line, target_offset);
    }
    pub(super) fn jump_to_lsp_position(&mut self, position: LspPosition) {
        let target_offset = self.lsp_position_to_byte_offset(position);
        self.jump_to_byte_offset(position.line as usize, target_offset);
    }
    pub(super) fn jump_to_byte_offset(&mut self, target_line: usize, target_offset: usize) {
        let target_offset = target_offset.min(self.active_buffer().tree().get_tree_len());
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
            if let Err(err) = self.open_file_in_tab(&path, false) {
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
    #[allow(deprecated)]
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
        let width = crate::render::max_line_width(&text).clamp(28, 76) + 2;
        let height = crate::text::TextSource::line_count(&text).clamp(1, 14);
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

        app.open_file_in_tab(&second.to_string_lossy(), false)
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
                log.received_at = now - SERVER_LOG_TTL - Duration::from_millis(1);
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
}
