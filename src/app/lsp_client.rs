use std::time::Instant;

use gen_lsp_types::{
    CodeAction, CodeActionContext, CodeActionKind, CodeActionParams, CodeActionResponse,
    CodeActionTriggerKind, Command, CompletionContext, CompletionItem, CompletionParams,
    CompletionTriggerKind, Contents, DefinitionParams, Diagnostic, DidChangeTextDocumentParams,
    DidCloseTextDocumentParams, DidOpenTextDocumentParams, DidSaveTextDocumentParams,
    DocumentChange, DocumentFormattingParams, Documentation, Edit, ExecuteCommandParams,
    FormattingOptions, Hover, HoverParams, Location, MarkupContent, MarkupKind, MessageType,
    PartialResultParams, Position as LspPosition, Range as LspRange,
    TextDocumentContentChangeEvent, TextDocumentContentChangePartial,
    TextDocumentContentChangeWholeDocument, TextDocumentIdentifier, TextDocumentItem,
    TextDocumentPositionParams, TextDocumentSyncKind, TextEdit, Uri,
    VersionedTextDocumentIdentifier, WorkDoneProgressParams, WorkspaceEdit,
};
use url::Url;

use super::{
    lsp_coordinator::{ExternalCheckEvent, LspCapability, SaveNotificationMode, ServerLog},
    *,
};

fn is_quickfix_kind(kind: Option<&CodeActionKind>) -> bool {
    match kind {
        Some(CodeActionKind::QuickFix | CodeActionKind::SourceFixAll) => true,
        Some(CodeActionKind::Custom(custom)) => {
            custom == "quickfix"
                || custom.starts_with("quickfix.")
                || custom == "source.fixAll"
                || custom.starts_with("source.fixAll.")
        }
        _ => false,
    }
}

/// Maximum number of lines scanned when inferring indentation settings for formatting.
const INDENT_SCAN_MAX_LINES: usize = 200;
/// Minimum inner content width (excluding border padding) for the hover popup.
const HOVER_MIN_INNER_WIDTH: usize = 28;
/// Horizontal border padding added to the hover popup width.
const HOVER_BORDER_WIDTH: usize = 2;
/// Minimum height in rows for the hover popup.
const HOVER_MIN_HEIGHT: usize = 1;

impl App {
    pub(super) fn pending_doc_loading_deadline(&self) -> Option<Instant> {
        self.editor()
            .and_then(|ws| ws.active().completion.loading_deadline())
    }
    pub(super) fn byte_offset_to_lsp_position(&self, byte_offset: usize) -> LspPosition {
        super::document::byte_offset_to_lsp_position(self.active_document().tree(), byte_offset)
    }
    pub(super) fn lsp_position_to_byte_offset(&self, pos: LspPosition) -> usize {
        self.active_document().tree().utf16_col_to_byte_offset(
            usize::try_from(pos.line).unwrap_or(usize::MAX),
            pos.character,
        )
    }
    pub(super) fn document_sync_kind(&self) -> TextDocumentSyncKind {
        self.lsp.document_sync_kind()
    }
    pub(super) fn supports_document_sync(&self) -> bool {
        self.lsp.supports_document_sync()
    }
    pub(super) fn send_lsp_notification(&self, method: &str, params: serde_json::Value) -> bool {
        self.lsp.send_notification(method, params)
    }
    fn send_lsp_request(
        &mut self,
        method: &str,
        params: serde_json::Value,
        kind: LspRequestKind,
    ) -> bool {
        if !self.lsp.send_request(method, params, kind) {
            self.set_lsp_status("LSP not ready", MessageType::Warning);
            return false;
        }
        true
    }
    pub(super) fn lsp_did_open(&mut self) {
        let Some(ws) = self.editor() else {
            return;
        };
        let doc = ws.active();
        let Some(language) = Language::from_path(&doc.file_path) else {
            return;
        };
        let Some(language_id) = language.lsp_id() else {
            return;
        };
        if !self.lsp.matches_server_command(language) {
            return;
        }
        let Some((uri, version)) = doc.lsp.open_params() else {
            return;
        };
        if !self.lsp.is_ready() {
            return;
        }
        let uri = uri.clone();
        let mut text = String::with_capacity(doc.tree().get_tree_len());
        doc.tree().get_text(&mut text);
        let params = DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri,
                language_id: language_id.into(),
                version,
                text,
            },
        };
        let Some(params) =
            self.unwrap_or_log_lsp_params("textDocument/didOpen", serde_json::to_value(params))
        else {
            return;
        };
        if self.send_lsp_notification("textDocument/didOpen", params) {
            self.active_document_mut().lsp.mark_opened();
        }
    }
    fn unwrap_or_log_lsp_params(
        &mut self,
        method: &str,
        result: Result<serde_json::Value, serde_json::Error>,
    ) -> Option<serde_json::Value> {
        match result {
            Ok(params) => Some(params),
            Err(err) => {
                let doc_id = self.editor().map(|ws| ws.active().id());
                self.lsp.push_log(
                    format!("failed to serialize LSP {method} params: {err}"),
                    MessageType::Error,
                    doc_id,
                );
                None
            }
        }
    }
    pub(super) fn lsp_did_change_incremental(
        &mut self,
        start: LspPosition,
        end: LspPosition,
        text: String,
    ) {
        let Some(open) = self.active_document().lsp.as_open() else {
            return;
        };
        match self.document_sync_kind() {
            TextDocumentSyncKind::None => return,
            TextDocumentSyncKind::Full => {
                self.lsp_did_change_full();
                return;
            }
            _ => {}
        }
        let uri = open.uri().clone();
        let next_version = open.next_version();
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
        let Some(params) =
            self.unwrap_or_log_lsp_params("textDocument/didChange", serde_json::to_value(params))
        else {
            return;
        };
        if self.send_lsp_notification("textDocument/didChange", params)
            && let Some(open) = self.active_document_mut().lsp.as_open_mut()
        {
            open.set_version(next_version);
        }
    }
    pub(super) fn lsp_did_change_full(&mut self) {
        let Some(open) = self.active_document().lsp.as_open() else {
            return;
        };
        if !self.supports_document_sync() {
            return;
        }
        let uri = open.uri().clone();
        let next_version = open.next_version();
        let mut text = String::with_capacity(self.active_document().tree().get_tree_len());
        self.active_document().tree().get_text(&mut text);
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
        let Some(params) =
            self.unwrap_or_log_lsp_params("textDocument/didChange", serde_json::to_value(params))
        else {
            return;
        };
        if self.send_lsp_notification("textDocument/didChange", params)
            && let Some(open) = self.active_document_mut().lsp.as_open_mut()
        {
            open.set_version(next_version);
        }
    }
    pub(super) fn lsp_did_save(&self, text: String) {
        if let Some(open) = self.active_document().lsp.as_open() {
            self.lsp_did_save_document(open.uri(), text);
        }
    }
    pub(super) fn lsp_did_save_document(&self, uri: &Uri, text: String) {
        let include_text = match self.lsp.save_notification_mode() {
            SaveNotificationMode::Skip => return,
            SaveNotificationMode::WithoutText => false,
            SaveNotificationMode::IncludeText => true,
        };
        let params = DidSaveTextDocumentParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            text: include_text.then_some(text),
        };
        // INTENTIONAL: `DidSaveTextDocumentParams` contains only `Uri` and `Option<String>`;
        // `&self` cannot mutate `self.lsp` logs on a hypothetical serde error.
        if let Ok(params) = serde_json::to_value(params) {
            self.send_lsp_notification("textDocument/didSave", params);
        }
    }
    pub(super) fn lsp_did_close(&mut self) {
        let Some(ws) = self.editor_mut() else {
            return;
        };
        let Some(uri) = ws.active_mut().lsp.mark_closed() else {
            return;
        };
        let params = DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier { uri },
        };
        if let Some(params) =
            self.unwrap_or_log_lsp_params("textDocument/didClose", serde_json::to_value(params))
        {
            self.send_lsp_notification("textDocument/didClose", params);
        }
    }
    pub(super) fn lsp_did_close_all(&mut self) {
        let Some(ws) = self.editor_mut() else {
            return;
        };
        let uris: Vec<Uri> = ws
            .documents_mut()
            .iter_mut()
            .filter_map(|doc| doc.lsp.mark_closed())
            .collect();
        for uri in uris {
            let params = DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri },
            };
            if let Some(params) =
                self.unwrap_or_log_lsp_params("textDocument/didClose", serde_json::to_value(params))
            {
                self.send_lsp_notification("textDocument/didClose", params);
            }
        }
    }
    pub(super) fn request_completions(
        &mut self,
        trigger_kind: CompletionTriggerKind,
        trigger_character: Option<String>,
    ) {
        let Some(open) = self.active_document().lsp.as_open() else {
            return;
        };
        if !self.lsp.is_ready() {
            return;
        }
        let uri = open.uri().clone();
        let source = if trigger_character.is_some() {
            CompletionTriggerSource::Character
        } else {
            CompletionTriggerSource::Manual
        };
        let position = self.byte_offset_to_lsp_position(self.active_viewport().cursor_index());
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
        let Some(params) =
            self.unwrap_or_log_lsp_params("textDocument/completion", serde_json::to_value(params))
        else {
            return;
        };
        if !self.send_lsp_request(
            "textDocument/completion",
            params,
            LspRequestKind::Completion,
        ) {
            return;
        }
        self.active_document_mut().completion.begin_fetch(source);
    }
    pub(super) fn is_completion_trigger_char(&self, ch: char) -> bool {
        self.lsp.is_completion_trigger_char(ch)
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
        if !self.active_document().completion.is_active() {
            if self.lsp.is_ready()
                && self.active_document().lsp.is_open()
                && !self.is_cursor_in_comment_or_string()
            {
                self.request_completions(CompletionTriggerKind::Invoked, None);
            }
            return;
        }
        let prefix = self.identifier_prefix_at_cursor();
        let outcome = self.active_document_mut().completion.on_ident_char(&prefix);
        self.apply_completion_edit_outcome(outcome);
    }
    pub(super) fn update_completion_after_backspace(&mut self) {
        let prefix = self.identifier_prefix_at_cursor();
        let outcome = self.active_document_mut().completion.on_backspace(&prefix);
        self.apply_completion_edit_outcome(outcome);
    }
    fn apply_completion_edit_outcome(&mut self, outcome: CompletionEditOutcome) {
        match outcome {
            CompletionEditOutcome::None => {}
            CompletionEditOutcome::Refiltered => self.request_resolve_selected_completion(),
            CompletionEditOutcome::RequestIncomplete => {
                self.request_completions(
                    CompletionTriggerKind::TriggerForIncompleteCompletions,
                    None,
                );
            }
            CompletionEditOutcome::Close(cancels) => self.reconcile_completion_cancels(cancels),
        }
    }
    pub(super) fn completion_resolve_supported(&self) -> bool {
        self.lsp.completion_resolve_supported()
    }
    pub(super) fn request_resolve_selected_completion(&mut self) {
        if !self.completion_resolve_supported() || !self.lsp.is_ready() {
            return;
        }
        match self
            .active_document_mut()
            .completion
            .plan_resolve_selected()
        {
            CompletionResolvePlan::None => {}
            CompletionResolvePlan::ClearTimer => {
                self.active_document_mut()
                    .completion
                    .finish_resolve_without_request();
            }
            CompletionResolvePlan::CancelPending => {
                self.lsp
                    .cancel_unconditionally(LspRequestKind::CompletionResolve);
                self.active_document_mut()
                    .completion
                    .finish_resolve_without_request();
            }
            CompletionResolvePlan::Request { item_idx, params } => {
                if !self.send_lsp_request(
                    "completionItem/resolve",
                    params,
                    LspRequestKind::CompletionResolve,
                ) {
                    self.active_document_mut().completion.abort_resolve();
                    return;
                }
                self.active_document_mut()
                    .completion
                    .begin_resolve(item_idx);
            }
        }
    }
    pub(super) fn handle_lsp_completion_item_resolved(&mut self, resolved: CompletionItem) -> bool {
        self.active_document_mut()
            .completion
            .on_item_resolved(resolved)
    }
    pub(super) fn is_cursor_in_comment_or_string(&mut self) -> bool {
        self.active_document_mut().is_cursor_in_comment_or_string()
    }
    pub(super) fn identifier_prefix_at_cursor(&self) -> String {
        let cursor = self.active_viewport().cursor_index();
        if cursor == 0 {
            return String::new();
        }
        let vp = self.active_viewport();
        let buf_start = vp.buffer_start_index();
        if cursor > buf_start && cursor <= vp.visible_end_byte() {
            let window_text = vp.window_text();
            let rel = window_text.floor_char_boundary(cursor - buf_start);
            return completion::trailing_identifier(&window_text[..rel]).to_string();
        }
        let tree = self.active_document().tree();
        let (_, line_start) = tree.get_line_and_offset_at(cursor);
        let mut before = String::new();
        tree.get_sub_text(&mut before, line_start, cursor.saturating_sub(line_start));
        completion::trailing_identifier(&before).to_string()
    }
    pub(super) fn latest_visible_server_log(&self) -> Option<&ServerLog> {
        let ws = self.editor()?;
        self.lsp
            .latest_visible_log(ws.active().id(), Instant::now())
    }
    pub(super) fn pending_server_log_expiry(&self) -> Option<Instant> {
        if !self.logs_footer_shows_server_logs() {
            return None;
        }
        self.lsp
            .pending_log_expiry(self.active_document().id(), Instant::now())
    }
    pub(super) fn set_lsp_status(&mut self, message: impl Into<String>, severity: MessageType) {
        self.active_document_mut().lsp_status_message = Some((message.into(), severity));
    }
    pub(super) fn clear_completion_state(&mut self) {
        self.lsp.forget_pending(LspRequestKind::Completion);
        self.lsp.forget_pending(LspRequestKind::CompletionResolve);
        self.active_document_mut().completion.clear();
    }
    pub(super) fn reconcile_completion_cancels(&mut self, cancels: CompletionCancels) {
        if cancels.completion() {
            self.lsp.cancel_unconditionally(LspRequestKind::Completion);
        } else {
            self.lsp.cancel(LspRequestKind::Completion);
        }
        if cancels.resolve() {
            self.lsp
                .cancel_unconditionally(LspRequestKind::CompletionResolve);
        } else {
            self.lsp.cancel(LspRequestKind::CompletionResolve);
        }
    }
    pub(super) fn close_completion(&mut self) {
        let cancels = self.active_document_mut().completion.close();
        self.reconcile_completion_cancels(cancels);
    }
    fn prepare_lsp_request(&mut self, capability: LspCapability) -> Option<Uri> {
        if !self.lsp.is_ready() {
            self.set_lsp_status("LSP not ready", MessageType::Warning);
            return None;
        }
        let uri = match &self.active_document().lsp {
            document::DocumentLspState::Open(open) => open.uri().clone(),
            document::DocumentLspState::Closed { .. } | document::DocumentLspState::NoUri => {
                self.set_lsp_status("LSP not ready", MessageType::Warning);
                return None;
            }
        };
        if let Err(unsupported_msg) = self.lsp.check_capability(capability) {
            self.set_lsp_status(unsupported_msg, MessageType::Warning);
            return None;
        }
        Some(uri)
    }

    pub(super) fn request_code_actions(&mut self) {
        let Some(uri) = self.prepare_lsp_request(LspCapability::CodeAction) else {
            return;
        };

        let range = if let Some(byte_range) = self.visual_selection_range() {
            LspRange::new(
                self.byte_offset_to_lsp_position(byte_range.start),
                self.byte_offset_to_lsp_position(byte_range.end),
            )
        } else {
            let pos = self.byte_offset_to_lsp_position(self.active_viewport().cursor_index());
            LspRange::new(pos, pos)
        };

        let diagnostics: Vec<Diagnostic> = self
            .active_document()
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

        let Some(params) =
            self.unwrap_or_log_lsp_params("textDocument/codeAction", serde_json::to_value(params))
        else {
            return;
        };
        if !self.send_lsp_request(
            "textDocument/codeAction",
            params,
            LspRequestKind::CodeAction,
        ) {
            return;
        }
        let version = self.active_document().lsp.version();
        self.active_document_mut().code_actions.begin_fetch(version);
        self.set_lsp_status("Requesting code actions...", MessageType::Info);
    }
    pub(super) fn request_definition(&mut self) {
        let Some(uri) = self.prepare_lsp_request(LspCapability::Definition) else {
            return;
        };
        let position = self.byte_offset_to_lsp_position(self.active_viewport().cursor_index());
        let params = DefinitionParams {
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position,
            },
        };
        let Some(params) =
            self.unwrap_or_log_lsp_params("textDocument/definition", serde_json::to_value(params))
        else {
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
        let Some(uri) = self.prepare_lsp_request(LspCapability::Hover) else {
            return;
        };
        let position = self.byte_offset_to_lsp_position(self.active_viewport().cursor_index());
        let params = HoverParams {
            work_done_progress_params: WorkDoneProgressParams::default(),
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position,
            },
        };
        let Some(params) =
            self.unwrap_or_log_lsp_params("textDocument/hover", serde_json::to_value(params))
        else {
            return;
        };
        if !self.send_lsp_request("textDocument/hover", params, LspRequestKind::Hover) {
            return;
        }
        self.set_lsp_status("Loading documentation...", MessageType::Info);
    }
    pub(super) fn detect_formatting_options(&self) -> FormattingOptions {
        let total_lines = self
            .active_document()
            .tree()
            .get_line_feed_count()
            .saturating_add(1);
        let mut uses_tabs = false;
        let mut detected_indent: Option<usize> = None;
        let mut line_text = String::new();
        for line_no in 0..total_lines.min(INDENT_SCAN_MAX_LINES) {
            line_text.clear();
            self.active_document()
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
        let Some(uri) = self.prepare_lsp_request(LspCapability::Formatting) else {
            return;
        };

        let params = DocumentFormattingParams {
            text_document: TextDocumentIdentifier { uri },
            options: self.detect_formatting_options(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        };

        let Some(params) =
            self.unwrap_or_log_lsp_params("textDocument/formatting", serde_json::to_value(params))
        else {
            return;
        };
        if !self.send_lsp_request(
            "textDocument/formatting",
            params,
            LspRequestKind::Formatting,
        ) {
            return;
        }
        if let Some(open) = self.active_document_mut().lsp.as_open_mut() {
            let version = open.version();
            open.set_formatting_pending(version);
        }
        self.set_lsp_status("Formatting...", MessageType::Info);
    }
    pub(super) fn handle_lsp_code_actions(&mut self, actions: Vec<CodeActionResponse>) {
        let current_version = self.active_document().lsp.version();
        let lsp_activity = if self.lsp.is_progress_empty() {
            LspActivity::Idle
        } else {
            LspActivity::Indexing
        };
        let availability = if matches!(self.active_document().mode, Mode::Normal | Mode::Visual) {
            MenuAvailability::Allowed
        } else {
            MenuAvailability::Blocked
        };
        match self.active_document_mut().code_actions.on_actions_received(
            actions,
            current_version,
            lsp_activity,
            availability,
        ) {
            CodeActionReceiveOutcome::Opened => {
                self.active_document_mut().lsp_status_message = None;
            }
            CodeActionReceiveOutcome::ClosedWithStatus { message, severity } => {
                self.set_lsp_status(message, severity);
            }
            CodeActionReceiveOutcome::Closed | CodeActionReceiveOutcome::Ignored => {}
        }
    }
    pub(super) fn handle_lsp_code_action_resolved(&mut self, action: CodeAction) {
        let current_version = self.active_document().lsp.version();
        match self
            .active_document_mut()
            .code_actions
            .on_resolved(action, current_version)
        {
            CodeActionResolveOutcome::Execute(action) => {
                self.execute_code_action(*action);
                if matches!(self.active_document().mode, Mode::Visual) {
                    self.exit_visual_mode();
                }
            }
            CodeActionResolveOutcome::StaleVersion => {
                self.set_lsp_status(
                    "Code action discarded (buffer changed)",
                    MessageType::Warning,
                );
                if matches!(self.active_document().mode, Mode::Visual) {
                    self.exit_visual_mode();
                }
            }
            CodeActionResolveOutcome::Ignored => {}
        }
    }
    pub(super) fn handle_lsp_formatting_edits(&mut self, edits: &[TextEdit]) {
        let Some(open) = self.active_document_mut().lsp.as_open_mut() else {
            return;
        };
        let Some(pending_version) = open.take_formatting_pending() else {
            return;
        };
        if pending_version != open.version() {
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
        if self.apply_text_edits(edits, CursorPlacement::PreserveLineCol) {
            self.set_lsp_status("Formatted", MessageType::Info);
            if matches!(self.active_document().mode, Mode::Normal) {
                self.autosave_on_normal_mode();
            }
        } else {
            self.set_lsp_status("Already formatted", MessageType::Info);
        }
    }
    #[cfg(test)]
    pub(super) fn apply_selected_code_action(&mut self) {
        let version = self.active_document().lsp.version();
        let selection = self
            .active_document_mut()
            .code_actions
            .select_current(version);
        self.apply_code_action_selection(selection);
    }
    pub(super) fn apply_code_action_selection(&mut self, selection: CodeActionSelection) {
        match selection {
            CodeActionSelection::None => {}
            CodeActionSelection::StaleVersion => {
                self.set_lsp_status(
                    "Code action discarded (buffer changed)",
                    MessageType::Warning,
                );
            }
            CodeActionSelection::Disabled(msg) => {
                self.set_lsp_status(msg, MessageType::Warning);
            }
            CodeActionSelection::ExecuteCommand(cmd) => {
                self.execute_lsp_command(&cmd);
            }
            CodeActionSelection::ExecuteAction(ca) => {
                self.execute_code_action(*ca);
            }
            CodeActionSelection::Resolve(ca) => {
                if !self.lsp.is_ready() {
                    self.set_lsp_status("LSP not ready", MessageType::Warning);
                    return;
                }
                let Some(params) = self.unwrap_or_log_lsp_params(
                    "codeAction/resolve",
                    serde_json::to_value(ca.as_ref()),
                ) else {
                    return;
                };
                if !self.send_lsp_request(
                    "codeAction/resolve",
                    params,
                    LspRequestKind::CodeActionResolve,
                ) {
                    return;
                }
                let version = self.active_document().lsp.version();
                self.active_document_mut()
                    .code_actions
                    .begin_resolve(version);
            }
        }
    }
    pub(super) fn execute_code_action(&mut self, action: CodeAction) {
        let title = action.title;
        // Match pre-edit diagnostic coordinates before `apply_workspace_edit`
        // removes edited lines and shifts lower diagnostics.
        let removed_diags = if let Some(diags) = action
            .diagnostics
            .as_deref()
            .filter(|diags| !diags.is_empty())
        {
            self.active_document_mut().diagnostics.take_matching(diags)
        } else if is_quickfix_kind(action.kind.as_ref()) {
            let (start_line, end_line) = if let Some(byte_range) = self.visual_selection_range() {
                (
                    self.byte_offset_to_lsp_position(byte_range.start).line,
                    self.byte_offset_to_lsp_position(byte_range.end).line,
                )
            } else {
                let line = self
                    .byte_offset_to_lsp_position(self.active_viewport().cursor_index())
                    .line;
                (line, line)
            };
            self.active_document_mut()
                .diagnostics
                .take_lines(start_line, end_line)
        } else {
            Vec::new()
        };
        let applied_edit = action
            .edit
            .as_ref()
            .is_some_and(|edit| self.apply_workspace_edit(edit));
        if !applied_edit && action.command.is_none() && !removed_diags.is_empty() {
            self.active_document_mut()
                .diagnostics
                .restore(removed_diags);
        }
        if let Some(ref cmd) = action.command {
            self.execute_lsp_command(cmd);
        } else if self.active_document().lsp_status_message.is_none() {
            self.set_lsp_status(format!("Applied: {title}"), MessageType::Info);
        }
        if applied_edit && matches!(self.active_document().mode, Mode::Normal) {
            self.autosave_on_normal_mode();
        }
    }
    pub(super) fn execute_lsp_command(&mut self, command: &Command) {
        if !self.lsp.is_ready() {
            self.set_lsp_status("LSP not ready", MessageType::Warning);
            return;
        }
        let params = ExecuteCommandParams {
            command: command.command.clone(),
            arguments: command.arguments.clone(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        };
        let Some(params) =
            self.unwrap_or_log_lsp_params("workspace/executeCommand", serde_json::to_value(params))
        else {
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
    pub(super) fn apply_workspace_edit(&mut self, edit: &WorkspaceEdit) -> bool {
        let Some(doc_uri) = self.active_document().lsp.uri().cloned() else {
            return false;
        };
        let expected_version = self.active_document().lsp.version();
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
                            let mut group = Vec::with_capacity(tde.edits.len());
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
            return false;
        }
        let mut any_applied = false;
        for group in &edit_groups {
            match self.apply_text_edits_inner(group, CursorPlacement::WorkspaceEdit) {
                ApplyEditsOutcome::Applied => any_applied = true,
                ApplyEditsOutcome::NoOp => {}
                ApplyEditsOutcome::OverlappingRejected => return false,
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
        any_applied
    }
    /// Converts UTF-16 LSP [`TextEdit`]s into UTF-8 [`ByteEdit`]s against the
    /// active document.
    pub(super) fn text_edits_to_byte_edits(&self, edits: &[TextEdit]) -> Vec<ByteEdit> {
        edits
            .iter()
            .map(|e| ByteEdit {
                start: self.lsp_position_to_byte_offset(e.range.start),
                end: self.lsp_position_to_byte_offset(e.range.end),
                new_text: e.new_text.clone(),
            })
            .collect()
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
        let byte_edits = self.text_edits_to_byte_edits(edits);
        self.apply_byte_edits(byte_edits, placement)
    }
    /// Applies UTF-8 byte edits to the active document atomically, reporting
    /// rejected batches and syncing successful ones to the language server.
    pub(super) fn apply_byte_edits(
        &mut self,
        edits: Vec<ByteEdit>,
        placement: CursorPlacement,
    ) -> ApplyEditsOutcome {
        let buffer_id = self.active_document().id();
        match self
            .active_document_mut()
            .apply_byte_edits(edits, placement)
        {
            ApplyByteEditsResult::Applied(mutation) => {
                self.dispatch_document_mutation(buffer_id, Some(mutation));
                ApplyEditsOutcome::Applied
            }
            ApplyByteEditsResult::OverlappingRejected => {
                self.set_lsp_status("Overlapping LSP edits rejected", MessageType::Error);
                ApplyEditsOutcome::OverlappingRejected
            }
            ApplyByteEditsResult::NoOp => ApplyEditsOutcome::NoOp,
        }
    }
    pub(super) fn cancel_code_action_request(&mut self, cancel_kind: LspRequestKind) {
        self.lsp.cancel_unconditionally(cancel_kind);
        self.active_document_mut().lsp_status_message = None;
    }
    fn clear_completed_info_status_on_cursor_diagnostic(&mut self) {
        if self.diagnostic_at_cursor_or_line().is_none() {
            return;
        }
        let should_clear = self
            .active_document()
            .lsp_status_message
            .as_ref()
            .is_some_and(|(msg, severity)| {
                *severity == MessageType::Info
                    && (matches!(msg.as_str(), "Saved" | "Formatted" | "Already formatted")
                        || msg.starts_with("Applied: "))
            });
        if should_clear {
            self.active_document_mut().lsp_status_message = None;
        }
    }
    pub(super) fn handle_lsp_diagnostics(
        &mut self,
        uri: &Uri,
        version: Option<i32>,
        diagnostics: Vec<Diagnostic>,
    ) -> bool {
        let Some(ws) = self.editor_mut() else {
            return false;
        };
        let Some(idx) = ws
            .documents()
            .iter()
            .position(|doc| doc.lsp.uri() == Some(uri))
        else {
            return false;
        };
        let active = idx == ws.active_index();
        let doc = &mut ws.documents_mut()[idx];
        if version.is_some_and(|v| v < doc.lsp.version()) {
            return false;
        }
        doc.diagnostics.replace(diagnostics);
        if active {
            self.clear_completed_info_status_on_cursor_diagnostic();
        }
        active
    }
    pub(super) fn handle_external_check_event(&mut self, event: ExternalCheckEvent) -> bool {
        let Some(ws) = self.editor_mut() else {
            return false;
        };
        let active_idx = ws.active_index();
        let mut active_changed = false;
        for (idx, doc) in ws.documents_mut().iter_mut().enumerate() {
            if !doc.lsp.is_open() || doc.is_dirty() {
                continue;
            }
            match event {
                ExternalCheckEvent::Started => {
                    doc.diagnostics.on_external_check_started();
                }
                ExternalCheckEvent::Finished => {
                    if doc.diagnostics.on_external_check_finished() && idx == active_idx {
                        active_changed = true;
                    }
                }
            }
        }
        if active_changed {
            self.clear_completed_info_status_on_cursor_diagnostic();
        }
        active_changed
    }
    pub(super) fn jump_to_diagnostic(
        &mut self,
        direction: DiagnosticDirection,
        filter: DiagnosticFilter,
    ) {
        let before = self.active_viewport().cursor_index();
        let cursor_pos = self.byte_offset_to_lsp_position(before);
        let Some(target) = self
            .active_document()
            .diagnostics
            .adjacent_position(cursor_pos, direction, filter)
        else {
            return;
        };
        let target_offset = self.lsp_position_to_byte_offset(target);
        self.jump_to_byte_offset_recording_origin(target_offset);
    }
    #[cfg(test)]
    pub(super) fn jump_to_lsp_position(&mut self, position: LspPosition) {
        let target_offset = self.lsp_position_to_byte_offset(position);
        self.jump_to_byte_offset(target_offset);
    }
    pub(super) fn jump_to_byte_offset(&mut self, target_offset: usize) {
        let doc = self.active_document_mut();
        let (viewport, tree) = doc.viewport_and_tree_mut();
        viewport.jump_to_byte_offset(tree, target_offset);
    }
    pub(super) fn handle_lsp_definition(&mut self, locations: &[Location]) {
        let Some(location) = locations.first() else {
            self.set_lsp_status("No definition found", MessageType::Info);
            return;
        };
        let origin = self.current_jump_entry();
        let before_buf = origin.buffer_id;
        let before_offset = self.active_viewport().cursor_index();
        let same_document = self.active_document().lsp.uri() == Some(&location.uri);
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
            let root_policy = self.lsp.definition_target_root_policy(&path);
            let path = path.to_string_lossy().to_string();
            if let Err(err) =
                self.open_file_in_tab_with_root_policy(&path, OpenMode::ExistingOnly, root_policy)
            {
                self.set_lsp_status(
                    format!("Could not open definition: {err}"),
                    MessageType::Error,
                );
                return;
            }
        }
        let target_offset = self.lsp_position_to_byte_offset(location.range.start);
        let after_buf = self.active_document().id();
        if after_buf != before_buf || target_offset != before_offset {
            self.record_jump_origin(origin);
        }
        self.jump_to_byte_offset(target_offset);
        self.active_document_mut().lsp_status_message = None;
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
        fn marked_to_string(marked: gen_lsp_types::MarkedString) -> String {
            match marked {
                gen_lsp_types::MarkedString::String(s) => s,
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
                let parts: Vec<String> = list.into_iter().map(marked_to_string).collect();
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
            .clamp(HOVER_MIN_INNER_WIDTH, ui::HOVER_MAX_INNER_WIDTH)
            + HOVER_BORDER_WIDTH;
        let height = crate::text::TextSource::line_count(&text)
            .clamp(HOVER_MIN_HEIGHT, ui::HOVER_MAX_HEIGHT);
        self.active_document_mut().hover_popup = Some(FloatingPane::new_read_only(
            "Documentation",
            text,
            width,
            height,
            true,
        ));
        self.active_document_mut().lsp_status_message = None;
    }
}

#[cfg(test)]
mod tests {
    use super::completion::CompletionSession;
    use super::document::file_path_to_uri;
    use super::*;
    use crate::{
        lsp::ToLspMessage,
        scheduler::{DOC_LOADING_DELAY, SERVER_LOG_TTL},
    };
    use gen_lsp_types::{
        CodeActionProvider, DocumentFormattingProvider, Save, ServerCapabilities, TextDocumentSync,
    };
    use std::collections::HashSet;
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
        let mut app = App::with_viewport("one\ntwo\n", 80, 24, false, "test.txt".to_string(), rx);
        app.active_document_mut().compute_line_starts_with_no_wrap();
        app.set_lsp_status("Saved", MessageType::Info);
        assert_eq!(app.lsp.server_logs_len(), 0);
        assert!(footer_text(&app).contains("Saved"));

        app.handle_key_event(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert!(app.active_document().lsp_status_message.is_none());
        assert!(!footer_text(&app).contains("Saved"));

        app.active_document_mut().mode = Mode::Insert;
        app.set_lsp_status("Saved", MessageType::Info);
        app.handle_key_event(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert!(app.active_document().lsp_status_message.is_none());
        assert!(!footer_text(&app).contains("Saved"));
    }

    #[test]
    fn server_logs_expire_and_do_not_leak_across_documents() {
        let mem = crate::fs::MemoryFs::with_cwd("/ws");
        let first = "/ws/first.txt";
        let second = "/ws/second.txt";
        mem.add_file(first, "first\n");
        mem.add_file(second, "second\n");

        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport("first\n", 80, 24, false, first.to_string(), rx);
        app.set_fs(mem);
        app.active_document_mut().compute_line_starts_with_no_wrap();
        let first_id = app.active_document().id();
        app.lsp
            .push_log("first-file log", MessageType::Info, Some(first_id));
        assert!(footer_text(&app).contains("first-file log"));
        let deadline = app
            .pending_server_log_expiry()
            .expect("fresh log should schedule an expiry redraw");
        assert!(deadline > Instant::now());

        app.open_file_in_tab(second, OpenMode::ExistingOnly)
            .unwrap();
        assert!(!footer_text(&app).contains("first-file log"));
        assert!(app.latest_visible_server_log().is_none());
        assert!(app.pending_server_log_expiry().is_none());

        let second_id = app.active_document().id();
        app.lsp
            .push_log("second-file log", MessageType::Info, Some(second_id));
        assert!(footer_text(&app).contains("second-file log"));

        app.switch_tab(0);
        let first_footer = footer_text(&app);
        assert!(first_footer.contains("first-file log"));
        assert!(!first_footer.contains("second-file log"));

        app.lsp
            .expire_logs_for_document_for_test(first_id, SERVER_LOG_TTL + Duration::from_millis(1));
        assert!(app.latest_visible_server_log().is_none());
        assert!(!footer_text(&app).contains("first-file log"));
        assert!(app.pending_server_log_expiry().is_none());
    }

    #[test]
    fn lsp_did_open_ignores_mismatched_active_server_command() {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport(
            "int main(void) { return 0; }\n",
            80,
            24,
            false,
            "main.c".to_string(),
            rx,
        );
        let handle = LspHandle::noop(1);
        let (lsp_tx, lsp_rx) = mpsc::channel();
        app.lsp.attach_channel_for_test(lsp_tx);
        app.lsp
            .set_session_for_test(1, Language::Rust, None, handle);

        app.lsp_did_open();
        assert!(!app.active_document().lsp.is_open());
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
        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport(source, 80, 24, false, "main.c".to_string(), rx);

        app.active_viewport_mut()
            .set_cursor_index(source.find("stdio").unwrap() + 1);
        assert!(app.is_cursor_in_comment_or_string());

        app.active_viewport_mut()
            .set_cursor_index(source.find("line comment").unwrap() + 2);
        assert!(app.is_cursor_in_comment_or_string());

        app.active_viewport_mut()
            .set_cursor_index(source.find("block comment").unwrap() + 2);
        assert!(app.is_cursor_in_comment_or_string());

        app.active_viewport_mut()
            .set_cursor_index(source.find("int x").unwrap() + 2);
        assert!(!app.is_cursor_in_comment_or_string());
    }

    #[test]
    fn js_ts_family_comments_strings_templates_and_regexes_suppress_auto_completion() {
        let code_source = concat!(
            "// line comment\n",
            "/* block comment */\n",
            "const a = \"double\";\n",
            "const b = 'single';\n",
            "const c = `template`;\n",
            "const d = /pattern/g;\n",
            "const ident = 1;\n",
        );
        let markup_source = concat!(
            "// jsx comment\n",
            "/* jsx block */\n",
            "const a = \"double\";\n",
            "const b = 'single';\n",
            "const c = `template`;\n",
            "const d = /pattern/g;\n",
            "const el = <div className=\"box\">{ident}</div>;\n",
        );

        for (path, lang, source, code_needle) in [
            ("src/app.ts", Language::TypeScript, code_source, "ident = 1"),
            ("src/App.tsx", Language::Tsx, markup_source, "ident}</div>"),
            ("src/app.js", Language::JavaScript, code_source, "ident = 1"),
            ("src/App.jsx", Language::Jsx, markup_source, "ident}</div>"),
        ] {
            let (_tx, rx) = mpsc::channel();
            let mut app = App::with_viewport(source, 80, 24, false, path.to_string(), rx);
            app.active_document_mut().compute_line_starts_with_no_wrap();
            let (lsp_tx, lsp_rx) = mpsc::channel();
            app.lsp.attach_channel_for_test(lsp_tx);
            app.lsp
                .set_session_for_test(1, lang, None, LspHandle::noop(1));
            app.lsp_did_open();
            assert!(
                matches!(lsp_rx.try_recv(), Ok(ToLspMessage::Notification(_))),
                "{path}: expected didOpen"
            );

            for suppressed_needle in [
                "// ",
                "/* ",
                "\"double\"",
                "'single'",
                "`template`",
                "/pattern/g",
            ] {
                let offset = source.find(suppressed_needle).unwrap() + 2;
                app.active_viewport_mut().set_cursor_index(offset);
                assert!(
                    app.is_cursor_in_comment_or_string(),
                    "{path}: expected comment/string at {suppressed_needle:?}"
                );
                app.update_completion_after_char('a', "a");
                assert!(
                    matches!(lsp_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
                    "{path}: auto-completion must be suppressed inside {suppressed_needle:?}"
                );
            }

            let code_offset = source.find(code_needle).unwrap() + 2;
            app.active_viewport_mut().set_cursor_index(code_offset);
            assert!(
                !app.is_cursor_in_comment_or_string(),
                "{path}: expected normal code at {code_needle:?}"
            );
            app.update_completion_after_char('a', "a");
            assert!(
                matches!(
                    lsp_rx.try_recv(),
                    Ok(ToLspMessage::Request {
                        kind: LspRequestKind::Completion,
                        ..
                    })
                ),
                "{path}: expected auto-completion request in normal code"
            );
        }
    }

    #[test]
    fn jump_to_byte_offset_and_apply_edits_wrap_past_long_line() {
        let long_line = "word ".repeat(120);
        let content = format!("{long_line}\ntarget_line\n");
        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport(&content, 10, 4, true, "wrap.rs".to_string(), rx);
        app.active_document_mut().compute_line_starts_with_wrap();
        // Initial wrap is capped by height, so render_lines does not yet cover deep inside line 0.
        let deep_in_line0 = long_line.len() - 5;
        assert!(deep_in_line0 < app.active_viewport().window_text().len());
        app.jump_to_byte_offset(deep_in_line0);
        assert_eq!(app.active_viewport().cursor_index(), deep_in_line0);
        assert!(app.active_viewport().row_number() < app.active_viewport().height());

        // Jump to line 1 after the long wrapped line.
        let line1_offset = content.find("target_line").unwrap();
        app.jump_to_byte_offset(line1_offset + 3);
        assert_eq!(app.active_viewport().cursor_index(), line1_offset + 3);
        assert!(app.active_viewport().row_number() < app.active_viewport().height());

        // apply_text_edits back at top while cursor ends deep inside the long wrapped line.
        app.jump_to_byte_offset(deep_in_line0);
        assert!(app.apply_text_edits(
            &[TextEdit::new(
                LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 4)),
                "WORD".to_string(),
            )],
            CursorPlacement::TrackByteOffset,
        ));
        assert_eq!(app.active_viewport().cursor_index(), deep_in_line0);
        assert!(app.active_viewport().row_number() < app.active_viewport().height());
    }

    #[test]
    fn jump_to_lsp_position_clamps_out_of_range_line() {
        let content = "line0\nline1\nline2\nline3\nline4\n";
        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport(content, 80, 4, false, "short.rs".to_string(), rx);
        app.active_document_mut().compute_line_starts_with_no_wrap();

        app.jump_to_lsp_position(LspPosition::new(500, 10));
        let total_lines = app.active_document().tree().get_line_feed_count() + 1;
        assert_eq!(app.active_viewport().cursor_index(), content.len());
        assert!(
            app.active_viewport()
                .top_visible_line()
                .hard_line_info
                .hard_line_no
                < total_lines
        );
        assert!(!app.active_viewport().window_text().is_empty());
        assert!(!app.active_viewport().render_lines().is_empty());
    }

    #[test]
    fn apply_text_edits_preserves_order_for_same_position_inserts() {
        let (_tx, rx) = mpsc::channel();
        let mut app =
            App::with_viewport("hello world\n", 80, 24, false, "order.rs".to_string(), rx);
        app.active_document_mut().compute_line_starts_with_no_wrap();
        app.active_viewport_mut().set_cursor_index(5);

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
        app.active_document().tree().get_text(&mut text);
        assert_eq!(text, "helloABC world\n");
        assert_eq!(app.active_viewport().cursor_index(), 8);
    }

    #[test]
    fn apply_text_edits_records_true_new_end_position_in_undo_stack() {
        let (_tx, rx) = mpsc::channel();
        let mut app =
            App::with_viewport("fn main() {}\n", 80, 24, false, "undo.rs".to_string(), rx);
        app.active_document_mut().compute_line_starts_with_no_wrap();

        assert!(app.apply_text_edits(
            &[TextEdit::new(
                LspRange::new(LspPosition::new(0, 10), LspPosition::new(0, 12)),
                "{\n    let x = 1;\n}".to_string(),
            )],
            CursorPlacement::TrackByteOffset,
        ));

        let last_edit = app
            .active_document()
            .last_undo_edit()
            .expect("undo state recorded");
        assert_eq!(last_edit.start_position, tree_sitter::Point::new(0, 10));
        assert_eq!(last_edit.old_end_position, tree_sitter::Point::new(0, 12));
        assert_eq!(last_edit.new_end_position, tree_sitter::Point::new(2, 1));
    }

    #[test]
    fn apply_workspace_edit_applies_sequential_document_changes_and_reports_status() {
        use gen_lsp_types::{OptionalVersionedTextDocumentIdentifier, TextDocumentEdit};

        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport("hello\n", 80, 24, false, "ws.rs".to_string(), rx);
        app.active_document_mut().compute_line_starts_with_no_wrap();
        let doc_uri = file_path_to_uri("/tmp/ws.rs").unwrap();
        let other_uri = file_path_to_uri("/tmp/other.rs").unwrap();
        app.active_document_mut()
            .lsp
            .set_open_for_test(doc_uri.clone(), 1);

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
        app.active_document().tree().get_text(&mut text);
        assert_eq!(text, "hello rust\n");

        // WorkspaceEdit affecting only another file must NOT claim "Applied current file edits".
        app.active_document_mut().lsp_status_message = None;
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
            .active_document()
            .lsp_status_message
            .as_ref()
            .map(|(m, _)| m.as_str())
            .expect("status set for skipped other-file edit");
        assert!(!status.contains("Applied"));
        assert!(status.contains("1 other file(s)"));

        // Overlapping edits alongside other-file edits must preserve "Overlapping LSP edits rejected".
        app.active_document_mut().lsp_status_message = None;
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
            app.active_document()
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
        let mut app = App::with_viewport(
            "fn main() {}\n",
            80,
            24,
            false,
            "resolve.rs".to_string(),
            ui_rx,
        );
        app.lsp.attach_channel_for_test(lsp_tx);
        app.lsp.set_capabilities_for_test(ServerCapabilities {
            completion_provider: Some(gen_lsp_types::CompletionOptions {
                resolve_provider: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        });
        let mut resolved = HashSet::new();
        resolved.insert(0);
        app.active_document_mut()
            .completion
            .open_configured_for_test(
                vec![
                    CompletionItem {
                        label: "already_resolved".to_string(),
                        ..Default::default()
                    },
                    CompletionItem {
                        label: "needs_resolve".to_string(),
                        ..Default::default()
                    },
                ],
                1,
                false,
                false,
                FloatingPane::new_read_only(
                    "Docs",
                    crate::text::ReadOnlyText::new(""),
                    40,
                    10,
                    true,
                ),
            );
        app.active_document_mut()
            .completion
            .set_resolved_indices_for_test(resolved);

        // Start resolving item 1, then move back to already-resolved item 0.
        app.request_resolve_selected_completion();
        assert!(matches!(
            lsp_rx.try_recv().unwrap(),
            ToLspMessage::Request {
                kind: LspRequestKind::CompletionResolve,
                ..
            }
        ));
        assert_eq!(
            app.active_document().completion.pending_resolve_idx(),
            Some(1)
        );
        app.active_document_mut()
            .completion
            .set_selected_for_test(0);
        app.request_resolve_selected_completion();
        assert!(
            app.active_document()
                .completion
                .pending_resolve_idx()
                .is_none()
        );
        assert!(!app.active_document().completion.has_resolve_started_at());
        assert!(
            !app.lsp
                .has_pending_request(LspRequestKind::CompletionResolve)
        );
        assert!(matches!(
            lsp_rx.try_recv().unwrap(),
            ToLspMessage::Cancel(LspRequestKind::CompletionResolve)
        ));

        // Now resolve item 1 again and return a mismatched label after loading delay.
        app.active_document_mut()
            .completion
            .set_selected_for_test(1);
        app.request_resolve_selected_completion();
        let _ = lsp_rx.try_recv().unwrap();
        app.active_document_mut()
            .completion
            .set_resolve_started_at_for_test(Some(
                Instant::now()
                    .checked_sub(DOC_LOADING_DELAY + Duration::from_millis(10))
                    .expect("clock uptime >= DOC_LOADING_DELAY"),
            ));

        let changed = app.handle_lsp_completion_item_resolved(CompletionItem {
            label: "wrong_label".to_string(),
            ..Default::default()
        });
        assert!(changed);
        assert!(!app.active_document().completion.has_resolve_started_at());
        assert!(app.active_document().completion.is_open());
        assert!(
            app.active_document()
                .completion
                .pending_resolve_idx()
                .is_none()
        );
        assert!(
            app.active_document()
                .completion
                .resolved_indices()
                .is_some_and(|r| !r.contains(&1))
        );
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
        let app = App::with_viewport(source, 80, 24, false, "comment.rs".to_string(), rx);
        let opts = app.detect_formatting_options();
        assert!(opts.insert_spaces);
        assert_eq!(opts.tab_size, 4);
    }

    #[test]
    fn document_sync_respects_none_and_save_include_text() {
        use gen_lsp_types::{SaveOptions, TextDocumentSyncOptions};

        let (_ui_tx, ui_rx) = mpsc::channel();
        let (lsp_tx, lsp_rx) = mpsc::channel();
        let mut app = App::with_viewport("hello\n", 80, 24, false, "sync.rs".to_string(), ui_rx);
        app.lsp.attach_channel_for_test(lsp_tx);
        app.active_document_mut()
            .lsp
            .set_open_for_test(file_path_to_uri("/tmp/sync.rs").unwrap(), 0);

        // TextDocumentSyncKind::None suppresses didChange and didSave.
        app.lsp.set_capabilities_for_test(ServerCapabilities {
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
        app.lsp.set_capabilities_for_test(ServerCapabilities {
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
        app.lsp.set_capabilities_for_test(ServerCapabilities {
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
        app.lsp.set_capabilities_for_test(ServerCapabilities {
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
        let mut app =
            App::with_viewport("fn main() {}\n", 80, 24, false, "cmd.rs".to_string(), ui_rx);
        app.lsp.attach_channel_for_test(lsp_tx);
        app.execute_lsp_command(&Command::new(
            "Run".to_string(),
            None,
            "test.cmd".to_string(),
            None,
        ));
        assert!(!app.lsp.has_pending_request(LspRequestKind::ExecuteCommand));
    }

    #[test]
    fn closed_channel_leaves_no_stuck_pending_states() {
        let (_ui_tx, ui_rx) = mpsc::channel();
        let (lsp_tx, lsp_rx) = mpsc::channel();
        drop(lsp_rx);
        let mut app = App::with_viewport(
            "fn main() {}\n",
            80,
            24,
            false,
            "closed.rs".to_string(),
            ui_rx,
        );
        app.lsp.attach_channel_for_test(lsp_tx);
        app.active_document_mut()
            .lsp
            .set_open_for_test(file_path_to_uri("/tmp/closed.rs").unwrap(), 0);
        app.lsp.set_capabilities_for_test(ServerCapabilities {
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
        assert!(!app.active_document().completion.is_active());
        assert!(!app.lsp.has_pending_request(LspRequestKind::Completion));
        assert_eq!(
            app.active_document()
                .lsp_status_message
                .as_ref()
                .map(|(m, s)| (m.as_str(), *s)),
            Some(("LSP not ready", MessageType::Warning))
        );

        // Completion resolve on closed channel must not set pending_resolve_idx.
        app.active_document_mut()
            .completion
            .open_for_test(vec![CompletionItem {
                label: "item".to_string(),
                ..Default::default()
            }]);
        app.request_resolve_selected_completion();
        assert!(app.active_document().completion.is_open());
        assert!(
            app.active_document()
                .completion
                .pending_resolve_idx()
                .is_none()
        );
        assert!(!app.active_document().completion.has_resolve_started_at());
        assert!(
            !app.lsp
                .has_pending_request(LspRequestKind::CompletionResolve)
        );

        // Code action request on closed channel must not stick in Pending.
        app.active_document_mut().lsp_status_message = None;
        app.request_code_actions();
        assert!(!app.active_document().code_actions.is_active());
        assert!(!app.lsp.has_pending_request(LspRequestKind::CodeAction));
        assert_eq!(
            app.active_document()
                .lsp_status_message
                .as_ref()
                .map(|(m, s)| (m.as_str(), *s)),
            Some(("LSP not ready", MessageType::Warning))
        );

        // Code action resolve on closed channel must not stick in Pending.
        app.active_document_mut().lsp_status_message = None;
        let version = app.active_document().lsp.version();
        app.active_document_mut().code_actions.begin_fetch(version);
        app.active_document_mut().code_actions.on_actions_received(
            vec![CodeActionResponse::CodeAction(CodeAction {
                title: "Deferred action".to_string(),
                data: Some(serde_json::json!({ "id": 1 })),
                ..Default::default()
            })],
            version,
            LspActivity::Idle,
            MenuAvailability::Allowed,
        );
        app.apply_selected_code_action();
        assert!(!app.active_document().code_actions.is_active());
        assert!(
            !app.lsp
                .has_pending_request(LspRequestKind::CodeActionResolve)
        );

        // Formatting request on closed channel must not set formatting_pending_version.
        app.active_document_mut().lsp_status_message = None;
        app.request_formatting();
        assert!(
            app.active_document()
                .lsp
                .formatting_pending_version()
                .is_none()
        );
        assert!(!app.lsp.has_pending_request(LspRequestKind::Formatting));
        assert_eq!(
            app.active_document()
                .lsp_status_message
                .as_ref()
                .map(|(m, s)| (m.as_str(), *s)),
            Some(("LSP not ready", MessageType::Warning))
        );

        // didChange must not bump document_version when send fails.
        let before_version = app.active_document().lsp.version();
        app.lsp_did_change_full();
        assert_eq!(app.active_document().lsp.version(), before_version);
        app.lsp_did_change_incremental(
            LspPosition::new(0, 0),
            LspPosition::new(0, 0),
            "x".to_string(),
        );
        assert_eq!(app.active_document().lsp.version(), before_version);
    }

    #[test]
    fn completion_session_filters_mixed_case_and_fuzzy() {
        let mut session = CompletionSession::new();
        session.begin_fetch(CompletionTriggerSource::Manual);
        session.on_items_received(
            vec![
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
            ],
            false,
            "",
            Mode::Insert,
        );
        assert_eq!(session.refilter("mys"), CompletionEditOutcome::Refiltered);
        assert_eq!(session.filtered_indices(), Some([0].as_slice()));
        assert_eq!(session.refilter("fbb"), CompletionEditOutcome::Refiltered);
        assert_eq!(session.filtered_indices(), Some([1].as_slice()));
        assert_eq!(
            session.refilter("zzz"),
            CompletionEditOutcome::Close(CompletionCancels::NONE)
        );
    }

    #[test]
    fn lsp_did_save_document_respects_save_bool_false_and_include_text_false() {
        use gen_lsp_types::{SaveOptions, TextDocumentSyncOptions};

        let (_ui_tx, ui_rx) = mpsc::channel();
        let (lsp_tx, lsp_rx) = mpsc::channel();
        let mut app = App::with_viewport("hello\n", 80, 24, false, "save.rs".to_string(), ui_rx);
        app.lsp.attach_channel_for_test(lsp_tx);
        let uri = file_path_to_uri("/tmp/other_save.rs").unwrap();

        // Save::Bool(false) suppresses didSave.
        app.lsp.set_capabilities_for_test(ServerCapabilities {
            text_document_sync: Some(TextDocumentSync::Options(TextDocumentSyncOptions {
                change: Some(TextDocumentSyncKind::Incremental),
                save: Some(Save::Bool(false)),
                ..Default::default()
            })),
            ..Default::default()
        });
        app.lsp_did_save_document(&uri, "hello\n".to_string());
        assert!(lsp_rx.try_recv().is_err());

        // SaveOptions { include_text: Some(false) } omits text field.
        app.lsp.set_capabilities_for_test(ServerCapabilities {
            text_document_sync: Some(TextDocumentSync::Options(TextDocumentSyncOptions {
                change: Some(TextDocumentSyncKind::Incremental),
                save: Some(Save::SaveOptions(SaveOptions::new(Some(false)))),
                ..Default::default()
            })),
            ..Default::default()
        });
        app.lsp_did_save_document(&uri, "hello\n".to_string());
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
        let mem = crate::fs::MemoryFs::with_cwd("/ws");
        let first = "/ws/first.rs";
        let second = "/ws/second.rs";
        let third = "/ws/third.rs";
        mem.add_file(second, "fn two() {}\n");
        mem.add_file(third, "fn three() {}\n");

        let (_ui_tx, ui_rx) = mpsc::channel();
        let (lsp_tx, lsp_rx) = mpsc::channel();
        let mut app = App::with_viewport("fn one() {}\n", 80, 24, false, first.to_string(), ui_rx);
        app.set_fs(mem);
        app.lsp.attach_channel_for_test(lsp_tx);
        app.open_file_in_tab(second, OpenMode::ExistingOnly)
            .unwrap();
        app.open_file_in_tab(third, OpenMode::ExistingOnly).unwrap();

        let uri1 = file_path_to_uri(first).unwrap();
        let uri2 = file_path_to_uri(second).unwrap();
        let uri3 = file_path_to_uri(third).unwrap();
        {
            let ws = app.editor_mut().unwrap();
            ws.get_mut(0)
                .unwrap()
                .lsp
                .set_open_for_test(uri1.clone(), 0);
            ws.get_mut(1).unwrap().lsp.set_closed_for_test(uri2, 0);
            ws.get_mut(2)
                .unwrap()
                .lsp
                .set_open_for_test(uri3.clone(), 0);
        }
        while lsp_rx.try_recv().is_ok() {}

        app.lsp_did_close_all();

        for doc in app.editor().unwrap().documents() {
            assert!(!doc.lsp.is_open());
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
    }

    #[test]
    fn apply_workspace_edit_reports_skipped_snippet_edits() {
        use gen_lsp_types::{
            OptionalVersionedTextDocumentIdentifier, SnippetTextEdit, StringValue, TextDocumentEdit,
        };

        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport("hello\n", 80, 24, false, "snip.rs".to_string(), rx);
        app.active_document_mut().compute_line_starts_with_no_wrap();
        let doc_uri = file_path_to_uri("/tmp/snip.rs").unwrap();
        app.active_document_mut()
            .lsp
            .set_open_for_test(doc_uri.clone(), 1);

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
            app.active_document()
                .lsp_status_message
                .as_ref()
                .map(|(m, s)| (m.as_str(), *s)),
            Some(("Skipped edits (1 snippet edit(s))", MessageType::Warning))
        );
    }

    fn recv_did_change(
        lsp_rx: &mpsc::Receiver<ToLspMessage>,
        expected_version: i32,
    ) -> serde_json::Value {
        match lsp_rx.try_recv().unwrap() {
            ToLspMessage::Notification(n) => {
                assert_eq!(n.method, "textDocument/didChange");
                assert_eq!(n.params["textDocument"]["version"], expected_version);
                let changes = n.params["contentChanges"].as_array().unwrap();
                assert_eq!(changes.len(), 1);
                changes[0].clone()
            }
            _ => panic!("expected didChange notification"),
        }
    }

    #[test]
    fn apply_byte_edits_syncs_incremental_range_and_shifts_jumplist() {
        let content = "// 🦀 alpha\nmiddle\nkeep_me\nomega\ntail\n";
        let (_ui_tx, ui_rx) = mpsc::channel();
        let (lsp_tx, lsp_rx) = mpsc::channel();
        let mut app = App::with_viewport(content, 80, 24, false, "batch.rs".to_string(), ui_rx);
        app.active_document_mut().compute_line_starts_with_no_wrap();
        app.lsp.attach_channel_for_test(lsp_tx);
        app.lsp.set_capabilities_for_test(ServerCapabilities {
            text_document_sync: Some(TextDocumentSync::Kind(TextDocumentSyncKind::Incremental)),
            ..Default::default()
        });
        let uri = file_path_to_uri("/tmp/batch.rs").unwrap();
        app.active_document_mut().lsp.set_open_for_test(uri, 1);

        // Record a jump-list mark on line 2 ("keep_me"), then jump to line 4 ("tail").
        let keep_start = content.find("keep_me").unwrap();
        let tail_start = content.find("tail").unwrap();
        app.jump_to_byte_offset(keep_start);
        app.jump_to_byte_offset_recording_origin(tail_start);
        assert_eq!(app.active_document().current_hard_line(), 4);

        // Apply a disjoint multi-edit batch spanning line 0 (after surrogate pair) to line 3.
        let alpha_start = content.find("alpha").unwrap();
        let omega_start = content.find("omega").unwrap();
        let outcome = app.apply_byte_edits(
            vec![
                ByteEdit {
                    start: alpha_start,
                    end: alpha_start + "alpha".len(),
                    new_text: "ALPHA\nextra".to_string(),
                },
                ByteEdit {
                    start: omega_start,
                    end: omega_start + "omega".len(),
                    new_text: "OMEGA".to_string(),
                },
            ],
            CursorPlacement::TrackByteOffset,
        );
        assert_eq!(outcome, ApplyEditsOutcome::Applied);

        let change = recv_did_change(&lsp_rx, 2);
        assert_eq!(
            change["range"],
            serde_json::json!({
                "start": { "line": 0, "character": 6 },
                "end": { "line": 3, "character": 5 },
            })
        );
        assert_eq!(change["text"], "ALPHA\nextra\nmiddle\nkeep_me\nOMEGA");
        assert!(lsp_rx.try_recv().is_err());

        // Jump-list mark on "keep_me" shifted down from line 2 to line 3.
        app.step_jumplist(JumpDirection::Backward, 1);
        assert_eq!(app.active_document().current_hard_line(), 3);
        let mut line_text = String::new();
        app.active_document()
            .tree()
            .get_line_text(3, &mut line_text);
        assert_eq!(line_text, "keep_me\n");

        // Undo emits the exact inverted incremental didChange and shifts the mark back.
        app.undo();
        let undo_change = recv_did_change(&lsp_rx, 3);
        assert_eq!(
            undo_change["range"],
            serde_json::json!({
                "start": { "line": 0, "character": 6 },
                "end": { "line": 4, "character": 5 },
            })
        );
        assert_eq!(undo_change["text"], "alpha\nmiddle\nkeep_me\nomega");
        // Undo shifts both recorded marks back: Forward lands on "tail" (line 4),
        // Backward lands back on "keep_me" (line 2).
        app.step_jumplist(JumpDirection::Forward, 1);
        assert_eq!(app.active_document().current_hard_line(), 4);
        app.step_jumplist(JumpDirection::Backward, 1);
        assert_eq!(app.active_document().current_hard_line(), 2);
    }

    #[test]
    fn apply_text_edits_respects_full_and_none_sync_kinds() {
        let (_ui_tx, ui_rx) = mpsc::channel();
        let (lsp_tx, lsp_rx) = mpsc::channel();
        let mut app = App::with_viewport(
            "one\ntwo\nthree\n",
            80,
            24,
            false,
            "full_sync.rs".to_string(),
            ui_rx,
        );
        app.active_document_mut().compute_line_starts_with_no_wrap();
        app.lsp.attach_channel_for_test(lsp_tx);
        app.lsp.set_capabilities_for_test(ServerCapabilities {
            text_document_sync: Some(TextDocumentSync::Kind(TextDocumentSyncKind::Full)),
            ..Default::default()
        });
        let uri = file_path_to_uri("/tmp/full_sync.rs").unwrap();
        app.active_document_mut().lsp.set_open_for_test(uri, 1);

        assert!(app.apply_text_edits(
            &[
                TextEdit::new(
                    LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 3)),
                    "ONE".to_string(),
                ),
                TextEdit::new(
                    LspRange::new(LspPosition::new(2, 0), LspPosition::new(2, 5)),
                    "THREE".to_string(),
                ),
            ],
            CursorPlacement::TrackByteOffset,
        ));

        let full_change = recv_did_change(&lsp_rx, 2);
        assert!(full_change.get("range").is_none());
        assert_eq!(full_change["text"], "ONE\ntwo\nTHREE\n");
        assert!(lsp_rx.try_recv().is_err());

        // TextDocumentSyncKind::None suppresses didChange completely.
        app.lsp.set_capabilities_for_test(ServerCapabilities {
            text_document_sync: Some(TextDocumentSync::Kind(TextDocumentSyncKind::None)),
            ..Default::default()
        });
        assert!(app.apply_text_edits(
            &[TextEdit::new(
                LspRange::new(LspPosition::new(1, 0), LspPosition::new(1, 3)),
                "TWO".to_string(),
            )],
            CursorPlacement::TrackByteOffset,
        ));
        assert!(lsp_rx.try_recv().is_err());
        assert_eq!(app.active_document().lsp.version(), 2);
    }
}
