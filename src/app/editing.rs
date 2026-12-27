use std::{
    fs, io,
    ops::Range,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use crossterm::{cursor::SetCursorStyle, execute};

use super::*;
use crate::{text::SearchDirection, view::TextEditorLine};
use file_state::SyntaxWindow;

/// Maximum symlink traversal depth when resolving a dangling symlink save target.
const SYMLINK_MAX_DEPTH: usize = 40;
/// Maximum lines to scan backward when snapping a syntax window start to a top-level item.
const SYNTAX_TOP_LEVEL_LOOKBACK_LINES: usize = 80;
/// Maximum visible rows in completion and code-action popups.
const POPUP_MAX_VISIBLE: usize = 10;
/// Display column width of a tab stop.
const TAB_WIDTH: usize = 4;
/// Spaces inserted per indentation level.
const INDENT_SPACES: usize = 4;
/// Literal space string for one indentation level.
const INDENT_UNIT_SPACES: &str = "    ";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FloatingPaneKind {
    Help,
    Hover,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OperatorContext {
    Normal,
    Visual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MessageResponse {
    Dismiss,
    Select(usize),
}

static SAVE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn has_ctrl_or_alt(key: &event::KeyEvent) -> bool {
    key.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

fn search_direction_from_forward(forward: bool) -> SearchDirection {
    if forward {
        SearchDirection::Forward
    } else {
        SearchDirection::Backward
    }
}

fn clamp_popup_scroll(selected: usize, scroll_offset: &mut usize, max_visible: usize) {
    if selected < *scroll_offset {
        *scroll_offset = selected;
    } else if selected >= scroll_offset.saturating_add(max_visible) {
        *scroll_offset = selected.saturating_sub(max_visible.saturating_sub(1));
    }
}

fn split_line_ending(line: &str) -> (&str, &str) {
    if let Some(content) = line.strip_suffix("\r\n") {
        (content, "\r\n")
    } else if let Some(content) = line.strip_suffix('\n') {
        (content, "\n")
    } else if let Some(content) = line.strip_suffix('\r') {
        (content, "\r")
    } else {
        (line, "\n")
    }
}

fn resolve_write_target(target: &Path) -> io::Result<PathBuf> {
    let meta = match fs::symlink_metadata(target) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(target.to_path_buf()),
        Err(err) => return Err(err),
    };
    if !meta.file_type().is_symlink() {
        return Ok(target.to_path_buf());
    }
    match fs::canonicalize(target) {
        Ok(resolved) => Ok(resolved),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let mut current = target.to_path_buf();
            for _ in 0..SYMLINK_MAX_DEPTH {
                let m = match fs::symlink_metadata(&current) {
                    Ok(m) => m,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(current),
                    Err(err) => return Err(err),
                };
                if !m.file_type().is_symlink() {
                    return Ok(current);
                }
                let link_dest = fs::read_link(&current)?;
                current = if link_dest.is_absolute() {
                    link_dest
                } else {
                    current
                        .parent()
                        .map(|p| p.join(&link_dest))
                        .unwrap_or(link_dest)
                };
            }
            Err(io::Error::other("too many levels of symbolic links"))
        }
        Err(err) => Err(err),
    }
}

impl App {
    pub(super) fn dirty_tab_count(&self) -> usize {
        self.documents
            .iter()
            .filter(|doc| {
                self.buffers
                    .get(doc.buffer_id)
                    .is_some_and(|buffer| buffer.is_dirty())
            })
            .count()
    }

    pub(super) fn save_file_for_tab(&mut self, tab_idx: usize) -> io::Result<()> {
        let Some(doc) = self.documents.get(tab_idx) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid tab index",
            ));
        };
        if doc.file.file_path.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no file path specified",
            ));
        }
        let file_path = doc.file.file_path.clone();
        let buffer_id = doc.buffer_id;
        let doc_opened = doc.file.document_opened;
        let doc_uri = doc.file.document_uri.clone();

        let content = {
            let buffer = self.buffers.get(buffer_id).expect("tab has a buffer");
            let mut content = String::with_capacity(buffer.tree().get_tree_len());
            buffer.tree().get_text(&mut content);
            content
        };

        let target = Path::new(&file_path);
        let write_target = resolve_write_target(target)?;
        let existing_perms = match fs::metadata(&write_target) {
            Ok(m) => Some(m.permissions()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };

        let seq = SAVE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(
            ".{}.tuixt-tmp-{}-{}",
            write_target
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file"),
            std::process::id(),
            seq
        );
        let tmp_path = write_target.with_file_name(tmp_name);

        let write_result = (|| -> io::Result<()> {
            use std::io::Write;
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
                if let Some(ref perms) = existing_perms {
                    // Create with restrictive bits immediately so sensitive files
                    // (e.g. 0600) are never momentarily world-readable.
                    opts.mode(perms.mode() & 0o777);
                }
            }
            let mut file = opts.open(&tmp_path)?;
            file.write_all(content.as_bytes())?;
            file.flush()?;
            if let Some(ref perms) = existing_perms {
                // Apply exact permissions (unaffected by process umask, preserving +x etc.)
                // before atomically renaming into place.
                file.set_permissions(perms.clone())?;
            }
            drop(file);
            fs::rename(&tmp_path, &write_target)
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        if let Some(buffer) = self.buffers.get_mut(buffer_id) {
            buffer.mark_clean();
        }
        if tab_idx == self.active_document {
            self.lsp_did_save(content);
        } else {
            self.lsp_did_save_document(doc_opened, doc_uri.as_ref(), content);
        }
        Ok(())
    }

    pub fn save_file(&mut self) -> io::Result<()> {
        self.save_file_for_tab(self.active_document)
    }

    pub(super) fn save_all_dirty_tabs(&mut self) -> io::Result<()> {
        let dirty_indices: Vec<usize> = self
            .documents
            .iter()
            .enumerate()
            .filter_map(|(idx, doc)| {
                self.buffers
                    .get(doc.buffer_id)
                    .is_some_and(|buffer| buffer.is_dirty())
                    .then_some(idx)
            })
            .collect();
        if dirty_indices.is_empty() && !self.documents.is_empty() {
            return self.save_file();
        }
        for tab_idx in dirty_indices {
            if let Err(err) = self.save_file_for_tab(tab_idx) {
                if tab_idx != self.active_document {
                    if matches!(self.active_document().mode, Mode::Exiting) {
                        self.active_document_mut().mode = Mode::Normal;
                    }
                    self.switch_tab(tab_idx);
                }
                return Err(err);
            }
        }
        Ok(())
    }
    pub(super) fn accept_selected_completion(&mut self) {
        let old = std::mem::replace(
            &mut self.active_file_mut().completion,
            CompletionUiState::Closed,
        );
        let CompletionUiState::Open(state) = old else {
            return;
        };
        let had_pending_resolve = self
            .pending_lsp_requests
            .remove(&LspRequestKind::CompletionResolve)
            .is_some()
            || state.pending_resolve_idx.is_some();
        self.pending_lsp_requests
            .remove(&LspRequestKind::Completion);
        self.active_file_mut().completion_resolve_started_at = None;
        self.active_file_mut().completion_popup_inner_width = None;
        if had_pending_resolve && let Some(ref tx) = self.to_lsp_tx {
            let _ = tx.send(ToLspMessage::Cancel(LspRequestKind::CompletionResolve));
        }
        let Some(&item_idx) = state.filtered_indices.get(state.selected) else {
            return;
        };
        let mut all_items = state.all_items;
        if item_idx >= all_items.len() {
            return;
        }
        let item = all_items.swap_remove(item_idx);
        let main_edit = match item.text_edit {
            Some(CompletionItemTextEdit::TextEdit(edit)) => {
                TextEdit::new(edit.range, edit.new_text)
            }
            Some(CompletionItemTextEdit::InsertReplaceEdit(edit)) => {
                TextEdit::new(edit.replace, edit.new_text)
            }
            None => {
                let insert_str = item.insert_text.unwrap_or(item.label);
                let prefix_len = self.identifier_prefix_at_cursor().len();
                let start = self.active_view().cursor.index.saturating_sub(prefix_len);
                TextEdit::new(
                    LspRange::new(
                        self.byte_offset_to_lsp_position(start),
                        self.byte_offset_to_lsp_position(self.active_view().cursor.index),
                    ),
                    insert_str,
                )
            }
        };
        let mut edits =
            Vec::with_capacity(1 + item.additional_text_edits.as_ref().map_or(0, Vec::len));
        edits.push(main_edit);
        if let Some(additional_edits) = item.additional_text_edits {
            edits.extend(additional_edits);
        }
        self.apply_text_edits(&edits, CursorPlacement::TrackByteOffset);
    }
    fn open_help_popup(&mut self) {
        let text = crate::render::decorations::help_read_only_text();
        let width = crate::render::max_line_width(&text).clamp(36, 78) + 2;
        let height = crate::text::TextSource::line_count(&text).clamp(4, 30);
        self.active_document_mut().hover_popup = None;
        self.active_document_mut().help_popup = Some(FloatingPane::new_read_only(
            "Help", text, width, height, true,
        ));
    }

    fn handle_floating_pane_key(&mut self, key: &event::KeyEvent, kind: FloatingPaneKind) {
        if kind == FloatingPaneKind::Help && matches!(key.code, KeyCode::F(1)) {
            self.active_document_mut().help_popup = None;
            return;
        }
        let outcome = match kind {
            FloatingPaneKind::Help => self
                .active_document_mut()
                .help_popup
                .as_mut()
                .map(|pane| pane.handle_key(key))
                .unwrap_or(PaneKeyOutcome::Handled),
            FloatingPaneKind::Hover => self
                .active_document_mut()
                .hover_popup
                .as_mut()
                .map(|pane| pane.handle_key(key))
                .unwrap_or(PaneKeyOutcome::Handled),
        };
        match outcome {
            PaneKeyOutcome::Close => match kind {
                FloatingPaneKind::Help => self.active_document_mut().help_popup = None,
                FloatingPaneKind::Hover => self.active_document_mut().hover_popup = None,
            },
            PaneKeyOutcome::Yank(text) => {
                self.active_document_mut().yank_buffer = text;
                self.active_document_mut().yank_is_linewise = false;
            }
            PaneKeyOutcome::Handled | PaneKeyOutcome::Unhandled => {}
        }
    }

    fn enter_visual_mode(&mut self) {
        self.active_view_mut().visual_anchor = Some(self.active_view().cursor.index);
        self.active_document_mut().mode = Mode::Visual;
    }

    pub(super) fn enter_normal_mode(&mut self) {
        self.active_document_mut().mode = Mode::Normal;
        self.autosave_on_normal_mode();
    }

    fn autosave_on_normal_mode(&mut self) {
        if self.documents.is_empty()
            || !self.active_buffer().is_dirty()
            || self.active_file().file_path.is_empty()
        {
            return;
        }
        match self.save_file() {
            Ok(()) => {
                if self.active_file().lsp_status_message.is_none() {
                    self.set_lsp_status("Saved", MessageType::Info);
                }
            }
            Err(err) => self.set_lsp_status(format!("Save failed: {err}"), MessageType::Error),
        }
    }

    fn clear_visual_mode(&mut self) {
        self.active_view_mut().visual_anchor = None;
        self.active_document_mut().keymap.clear();
        self.active_document_mut().mode = Mode::Normal;
    }

    fn exit_visual_mode(&mut self) {
        self.active_view_mut().visual_anchor = None;
        self.active_document_mut().keymap.clear();
        self.enter_normal_mode();
    }

    fn yank_visual_selection(&mut self) -> Option<Range<usize>> {
        let range = self.visual_selection_range()?;
        if range.is_empty() {
            return None;
        }
        let mut yanked = String::new();
        self.active_buffer()
            .tree()
            .get_sub_text(&mut yanked, range.start, range.len());
        self.active_document_mut().yank_buffer = yanked;
        self.active_document_mut().yank_is_linewise = false;
        Some(range)
    }

    pub(super) fn swap_visual_selection_ends(&mut self) {
        let Some(anchor) = self.active_view().visual_anchor else {
            return;
        };
        let cursor = self.active_view().cursor.index;
        self.active_view_mut().visual_anchor = Some(cursor);
        let (line, _) = self.active_buffer().tree().get_line_and_offset_at(anchor);
        self.jump_to_byte_offset(line, anchor);
    }

    fn handle_editor_search_input(&mut self, key: &event::KeyEvent) {
        let Some(input) = self.active_document_mut().search_input.as_mut() else {
            return;
        };
        match input.handle_key(key) {
            SearchInputOutcome::Pending => {}
            SearchInputOutcome::Cancel => {
                self.active_document_mut().search_input = None;
            }
            SearchInputOutcome::Submit { forward, query } => {
                self.active_document_mut().search_input = None;
                let direction = search_direction_from_forward(forward);
                let effective_query = if !query.is_empty() {
                    self.active_document_mut().search_direction_forward = forward;
                    Some(query)
                } else {
                    self.active_document_mut().search_query.take()
                };
                if let Some(query) = effective_query {
                    self.run_editor_search(&query, direction);
                    self.active_document_mut().search_query = Some(query);
                }
            }
        }
    }

    pub(super) fn run_editor_search(&mut self, query: &str, direction: SearchDirection) {
        let cursor = self.active_view().cursor.index;
        let tree = self.active_buffer().tree();
        if let Some(target) = tree.find_wrapped(query, cursor, direction) {
            let (line, _) = tree.get_line_and_offset_at(target);
            self.jump_to_byte_offset(line, target);
        }
    }

    pub(super) fn handle_key_event(&mut self, key: event::KeyEvent) -> io::Result<()> {
        if key.kind == event::KeyEventKind::Release {
            return Ok(());
        }
        if self.close_tab_confirm {
            self.handle_close_tab_confirm_key(key);
            return Ok(());
        }
        if self.explorer.open {
            self.handle_explorer_key(key);
            return Ok(());
        }
        if self.screen == Screen::Init {
            self.handle_init_screen_key(key);
            return Ok(());
        }
        if let Some(request) = self.show_message_request.take() {
            self.handle_show_message_request_key(request, key);
            return Ok(());
        }
        if self.active_document().help_popup.is_some() {
            self.handle_floating_pane_key(&key, FloatingPaneKind::Help);
            return Ok(());
        }
        match self.active_document().mode {
            Mode::Normal => self.handle_normal_mode_key(key),
            Mode::Visual => self.handle_visual_mode_key(key),
            Mode::Exiting => self.handle_exiting_mode_key(key),
            Mode::Insert => self.handle_insert_mode_key(key),
        }
    }

    fn handle_show_message_request_key(
        &mut self,
        mut request: ShowMessageRequestState,
        key: event::KeyEvent,
    ) {
        let plain = !has_ctrl_or_alt(&key);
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
                if let Some(ref tx) = self.to_lsp_tx {
                    let value = match response {
                        MessageResponse::Dismiss => serde_json::Value::Null,
                        MessageResponse::Select(idx) => {
                            let item = request.actions.swap_remove(idx);
                            serde_json::to_value(&item).unwrap_or(serde_json::Value::Null)
                        }
                    };
                    let _ = tx.send(ToLspMessage::Response(Response::new_ok(request.id, value)));
                }
            }
            None => {
                self.show_message_request = Some(request);
            }
        }
    }

    fn handle_code_action_key(&mut self, key: event::KeyEvent, ctx: OperatorContext) -> bool {
        let plain = !has_ctrl_or_alt(&key);
        if let CodeActionUiState::Open(ref mut state) = self.active_file_mut().code_actions {
            match key.code {
                KeyCode::Down | KeyCode::Char('j')
                    if matches!(key.code, KeyCode::Down) || plain =>
                {
                    let len = state.actions.len();
                    if len > 0 {
                        state.selected = (state.selected + 1) % len;
                        clamp_popup_scroll(
                            state.selected,
                            &mut state.scroll_offset,
                            POPUP_MAX_VISIBLE,
                        );
                    }
                }
                KeyCode::Up | KeyCode::Char('k') if matches!(key.code, KeyCode::Up) || plain => {
                    let len = state.actions.len();
                    if len > 0 {
                        state.selected = if state.selected == 0 {
                            len - 1
                        } else {
                            state.selected - 1
                        };
                        clamp_popup_scroll(
                            state.selected,
                            &mut state.scroll_offset,
                            POPUP_MAX_VISIBLE,
                        );
                    }
                }
                KeyCode::Enter => {
                    self.apply_selected_code_action();
                    if ctx == OperatorContext::Visual
                        && !matches!(
                            self.active_file().code_actions,
                            CodeActionUiState::Pending {
                                resolving: true,
                                ..
                            }
                        )
                    {
                        self.exit_visual_mode();
                    }
                }
                KeyCode::Esc | KeyCode::Char('q') if matches!(key.code, KeyCode::Esc) || plain => {
                    self.active_file_mut().code_actions = CodeActionUiState::Closed;
                }
                _ => {}
            }
            return true;
        }
        if matches!(
            self.active_file().code_actions,
            CodeActionUiState::Pending { .. }
        ) {
            if matches!(key.code, KeyCode::Esc) || (plain && matches!(key.code, KeyCode::Char('q')))
            {
                self.cancel_pending_code_actions();
            }
            return true;
        }
        self.active_file_mut().lsp_status_message = None;
        false
    }

    fn handle_pending_operator(
        &mut self,
        op: PendingOperator,
        key: &event::KeyEvent,
        ctx: OperatorContext,
    ) {
        let plain = !has_ctrl_or_alt(key);
        match (op, key.code) {
            (PendingOperator::Delete, KeyCode::Char('d'))
                if plain && ctx == OperatorContext::Normal =>
            {
                self.delete_current_line();
            }
            (PendingOperator::Yank, KeyCode::Char('y'))
                if plain && ctx == OperatorContext::Normal =>
            {
                self.yank_current_line();
            }
            (PendingOperator::NextBracket, KeyCode::Char('d'))
                if plain && ctx == OperatorContext::Normal =>
            {
                self.jump_to_diagnostic(DiagnosticDirection::Next);
            }
            (PendingOperator::PrevBracket, KeyCode::Char('d'))
                if plain && ctx == OperatorContext::Normal =>
            {
                self.jump_to_diagnostic(DiagnosticDirection::Prev);
            }
            (PendingOperator::Leader, KeyCode::Char('l')) if plain => {
                self.active_document_mut().pending_operator = Some(PendingOperator::LeaderLsp);
            }
            (PendingOperator::Leader, KeyCode::Char('e')) if plain => {
                if ctx == OperatorContext::Visual {
                    self.clear_visual_mode();
                }
                self.open_file_explorer();
            }
            (PendingOperator::Leader, KeyCode::Char('c')) if plain => {
                self.request_close_current_tab();
            }
            (PendingOperator::LeaderLsp, KeyCode::Char('a')) if plain => {
                self.request_code_actions();
            }
            (PendingOperator::LeaderLsp, KeyCode::Char('f')) if plain => {
                self.request_formatting();
                if ctx == OperatorContext::Visual {
                    self.exit_visual_mode();
                }
            }
            (PendingOperator::Goto, KeyCode::Char('d')) if plain => {
                self.active_document_mut().keymap.clear();
                self.request_definition();
                if ctx == OperatorContext::Visual {
                    self.exit_visual_mode();
                }
            }
            (PendingOperator::Goto, KeyCode::Char('g')) if key.modifiers.is_empty() => {
                match self.active_document_mut().keymap.feed(key) {
                    NormalAction::Motion(motion, count) => {
                        self.apply_editor_motion(motion, count);
                    }
                    _ => {
                        self.apply_editor_motion(Motion::DocumentStart(None), 1);
                    }
                }
            }
            (PendingOperator::Goto, KeyCode::Char('t')) if plain => {
                self.active_document_mut().keymap.clear();
                if ctx == OperatorContext::Visual {
                    self.clear_visual_mode();
                }
                self.next_tab();
            }
            (PendingOperator::Goto, KeyCode::Char('T')) if plain => {
                self.active_document_mut().keymap.clear();
                if ctx == OperatorContext::Visual {
                    self.clear_visual_mode();
                }
                self.prev_tab();
            }
            _ => {
                self.active_document_mut().keymap.clear();
            }
        }
    }

    fn handle_normal_mode_key(&mut self, key: event::KeyEvent) -> io::Result<()> {
        if self.active_document().hover_popup.is_some() {
            if !has_ctrl_or_alt(&key) && matches!(key.code, KeyCode::Char('K')) {
                self.active_document_mut().hover_popup = None;
                return Ok(());
            }
            self.handle_floating_pane_key(&key, FloatingPaneKind::Hover);
            return Ok(());
        }
        if key.code == KeyCode::F(1) {
            self.open_help_popup();
            return Ok(());
        }
        if self.handle_code_action_key(key, OperatorContext::Normal) {
            return Ok(());
        }
        if self.active_document().search_input.is_some() {
            self.handle_editor_search_input(&key);
            return Ok(());
        }
        if let Some(op) = self.active_document_mut().pending_operator.take() {
            self.handle_pending_operator(op, &key, OperatorContext::Normal);
            return Ok(());
        }
        let pending_find = self.active_document().keymap.has_pending_find();
        if !pending_find && key.modifiers.is_empty() && key.code == KeyCode::Char(' ') {
            self.active_document_mut().keymap.clear();
            self.active_document_mut().pending_operator = Some(PendingOperator::Leader);
            return Ok(());
        }
        if !pending_find && key.modifiers.is_empty() && key.code == KeyCode::Char('g') {
            let _ = self.active_document_mut().keymap.feed(&key);
            self.active_document_mut().pending_operator = Some(PendingOperator::Goto);
            return Ok(());
        }
        if !pending_find
            && !has_ctrl_or_alt(&key)
            && (matches!(key.code, KeyCode::Char('K'))
                || (matches!(key.code, KeyCode::Char('k'))
                    && key.modifiers.contains(KeyModifiers::SHIFT)))
        {
            self.active_document_mut().keymap.clear();
            self.request_hover();
            return Ok(());
        }
        match self.active_document_mut().keymap.feed(&key) {
            NormalAction::Motion(motion, count) => {
                self.apply_editor_motion(motion, count);
            }
            NormalAction::ToggleVisual => {
                self.enter_visual_mode();
            }
            NormalAction::Yank => {
                self.active_document_mut().pending_operator = Some(PendingOperator::Yank);
            }
            NormalAction::SearchStart { forward } => {
                self.active_document_mut().search_input = Some(SearchInput::new(forward));
            }
            NormalAction::SearchNext { reverse } => {
                let forward = self.active_document().search_direction_forward ^ reverse;
                let direction = search_direction_from_forward(forward);
                if let Some(query) = self.active_document_mut().search_query.take() {
                    self.run_editor_search(&query, direction);
                    self.active_document_mut().search_query = Some(query);
                }
            }
            NormalAction::Cancel => {
                self.active_document_mut().pending_operator = None;
            }
            NormalAction::Pending => {}
            NormalAction::Unhandled => match key.code {
                KeyCode::Char('r') if key.modifiers == KeyModifiers::CONTROL => {
                    self.redo();
                    self.fix_normal_cursor_after_mutation();
                }
                KeyCode::Char('s') if key.modifiers == KeyModifiers::CONTROL => {
                    match self.save_file() {
                        Ok(()) => self.set_lsp_status("Saved", MessageType::Info),
                        Err(err) => {
                            self.set_lsp_status(format!("Save failed: {err}"), MessageType::Error);
                        }
                    }
                }
                _ if has_ctrl_or_alt(&key) => {}
                KeyCode::Char('i') => {
                    self.active_document_mut().mode = Mode::Insert;
                    execute!(std::io::stdout(), SetCursorStyle::BlinkingBar)?;
                }
                KeyCode::Char('a') => {
                    let line_width = self
                        .active_viewport()
                        .current_render_line()
                        .map_or(0, |line| line.width);
                    if self.active_viewport().line_column < line_width {
                        self.move_right();
                        self.active_view_mut().cursor.col_hint =
                            self.active_viewport_mut().line_column;
                        self.compute_new_horizontal_start_line();
                    }
                    self.active_document_mut().mode = Mode::Insert;
                    execute!(std::io::stdout(), SetCursorStyle::BlinkingBar)?;
                }
                KeyCode::Char('d') => {
                    self.active_document_mut().pending_operator = Some(PendingOperator::Delete);
                }
                KeyCode::Char(']') => {
                    self.active_document_mut().pending_operator =
                        Some(PendingOperator::NextBracket);
                }
                KeyCode::Char('[') => {
                    self.active_document_mut().pending_operator =
                        Some(PendingOperator::PrevBracket);
                }
                KeyCode::Char('u') => {
                    self.undo();
                    self.fix_normal_cursor_after_mutation();
                }
                KeyCode::Char('p') => {
                    self.paste_yank();
                }
                KeyCode::Char('o') => {
                    self.open_line_below();
                    execute!(std::io::stdout(), SetCursorStyle::BlinkingBar)?;
                }
                KeyCode::Char('O') => {
                    self.open_line_above();
                    execute!(std::io::stdout(), SetCursorStyle::BlinkingBar)?;
                }
                KeyCode::Char('q') => {
                    if self.dirty_tab_count() > 0 {
                        self.active_document_mut().mode = Mode::Exiting;
                    } else {
                        self.lsp_did_close_all();
                        self.exit = true;
                        return Ok(());
                    }
                }
                _ => {}
            },
        }
        Ok(())
    }

    fn handle_visual_mode_key(&mut self, key: event::KeyEvent) -> io::Result<()> {
        if key.code == KeyCode::F(1) {
            self.open_help_popup();
            return Ok(());
        }
        if self.handle_code_action_key(key, OperatorContext::Visual) {
            return Ok(());
        }
        if self.active_document().search_input.is_some() {
            self.handle_editor_search_input(&key);
            return Ok(());
        }
        if let Some(op) = self.active_document_mut().pending_operator.take() {
            self.handle_pending_operator(op, &key, OperatorContext::Visual);
            return Ok(());
        }
        let pending_find = self.active_document().keymap.has_pending_find();
        if !pending_find && key.modifiers.is_empty() && key.code == KeyCode::Char(' ') {
            self.active_document_mut().keymap.clear();
            self.active_document_mut().pending_operator = Some(PendingOperator::Leader);
            return Ok(());
        }
        if !pending_find && key.modifiers.is_empty() && key.code == KeyCode::Char('g') {
            let _ = self.active_document_mut().keymap.feed(&key);
            self.active_document_mut().pending_operator = Some(PendingOperator::Goto);
            return Ok(());
        }
        match self.active_document_mut().keymap.feed(&key) {
            NormalAction::Motion(motion, count) => {
                self.apply_editor_motion(motion, count);
            }
            NormalAction::ToggleVisual => {
                self.exit_visual_mode();
            }
            NormalAction::Yank => {
                let _ = self.yank_visual_selection();
                self.exit_visual_mode();
            }
            NormalAction::SearchStart { forward } => {
                self.active_document_mut().search_input = Some(SearchInput::new(forward));
            }
            NormalAction::SearchNext { reverse } => {
                let forward = self.active_document().search_direction_forward ^ reverse;
                let direction = search_direction_from_forward(forward);
                if let Some(query) = self.active_document_mut().search_query.take() {
                    self.run_editor_search(&query, direction);
                    self.active_document_mut().search_query = Some(query);
                }
            }
            NormalAction::Cancel => {
                self.exit_visual_mode();
            }
            NormalAction::Pending => {}
            NormalAction::Unhandled => match key.code {
                KeyCode::Char('s') if key.modifiers == KeyModifiers::CONTROL => {
                    match self.save_file() {
                        Ok(()) => self.set_lsp_status("Saved", MessageType::Info),
                        Err(err) => {
                            self.set_lsp_status(format!("Save failed: {err}"), MessageType::Error);
                        }
                    }
                }
                KeyCode::Char('r') if key.modifiers == KeyModifiers::CONTROL => {
                    self.exit_visual_mode();
                    self.redo();
                    self.fix_normal_cursor_after_mutation();
                }
                KeyCode::Backspace => {
                    if let Some(range) = self.yank_visual_selection() {
                        self.delete(range.start, range.len());
                        self.fix_normal_cursor_after_mutation();
                    }
                    self.exit_visual_mode();
                }
                _ if has_ctrl_or_alt(&key) => {}
                KeyCode::Char('d') | KeyCode::Char('x') => {
                    if let Some(range) = self.yank_visual_selection() {
                        self.delete(range.start, range.len());
                        self.fix_normal_cursor_after_mutation();
                    }
                    self.exit_visual_mode();
                }
                KeyCode::Char('o') => {
                    self.swap_visual_selection_ends();
                }
                KeyCode::Char('c') => {
                    if let Some(range) = self.yank_visual_selection() {
                        self.delete(range.start, range.len());
                    }
                    self.clear_visual_mode();
                    self.active_document_mut().mode = Mode::Insert;
                    execute!(std::io::stdout(), SetCursorStyle::BlinkingBar)?;
                }
                KeyCode::Char(open @ ('(' | '[' | '{' | '"')) => {
                    if let Some(close) = Self::matching_closing_pair(open) {
                        self.surround_visual_selection(open, close);
                    }
                }
                _ => {}
            },
        }
        Ok(())
    }

    fn handle_exiting_mode_key(&mut self, key: event::KeyEvent) -> io::Result<()> {
        let plain = !has_ctrl_or_alt(&key);
        match key.code {
            KeyCode::Enter | KeyCode::Char('y') if matches!(key.code, KeyCode::Enter) || plain => {
                if let Err(err) = self.save_all_dirty_tabs() {
                    self.active_document_mut().mode = Mode::Normal;
                    self.set_lsp_status(format!("Save failed: {err}"), MessageType::Error);
                    return Ok(());
                }
                self.lsp_did_close_all();
                self.exit = true;
                return Ok(());
            }
            KeyCode::Char('n') | KeyCode::Char('q') if plain => {
                self.lsp_did_close_all();
                self.exit = true;
                return Ok(());
            }
            KeyCode::Esc => {
                self.active_document_mut().mode = Mode::Normal;
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_insert_mode_key(&mut self, key: event::KeyEvent) -> io::Result<()> {
        self.active_file_mut().lsp_status_message = None;
        if let CompletionUiState::Open(ref mut completion) = self.active_file_mut().completion {
            if key.code == KeyCode::F(2) {
                completion.doc_focused = !completion.doc_focused;
                completion.doc_keymap.clear();
                return Ok(());
            }
            if completion.doc_focused {
                if key.code == KeyCode::Esc {
                    completion.doc_focused = false;
                    completion.doc_keymap.clear();
                    return Ok(());
                }
                if matches!(key.code, KeyCode::Enter | KeyCode::Tab) {
                    self.accept_selected_completion();
                    return Ok(());
                }
                let action = completion.doc_keymap.feed(&key);
                match action {
                    NormalAction::Motion(motion, count) => {
                        if let Some(item) = completion
                            .filtered_indices
                            .get(completion.selected)
                            .and_then(|&idx| completion.all_items.get(idx))
                        {
                            let width = completion.doc_view.width;
                            let doc_text = Self::build_completion_doc_buffer(
                                item,
                                DocLoadingState::Idle,
                                width,
                            );
                            completion.doc_view.apply_motion(&doc_text, motion, count);
                        }
                        return Ok(());
                    }
                    NormalAction::Pending => return Ok(()),
                    NormalAction::Cancel => {
                        completion.doc_focused = false;
                        return Ok(());
                    }
                    NormalAction::Unhandled => {
                        completion.doc_focused = false;
                        completion.doc_keymap.clear();
                    }
                    NormalAction::ToggleVisual
                    | NormalAction::Yank
                    | NormalAction::SearchStart { .. }
                    | NormalAction::SearchNext { .. } => return Ok(()),
                }
            }
            match key.code {
                KeyCode::Down => {
                    let len = completion.filtered_indices.len();
                    if len > 0 {
                        completion.selected = (completion.selected + 1) % len;
                        completion.doc_view = BufferView::default();
                        completion.doc_focused = false;
                        completion.doc_keymap.clear();
                        clamp_popup_scroll(
                            completion.selected,
                            &mut completion.scroll_offset,
                            POPUP_MAX_VISIBLE,
                        );
                    }
                    self.request_resolve_selected_completion();
                    return Ok(());
                }
                KeyCode::Up => {
                    let len = completion.filtered_indices.len();
                    if len > 0 {
                        completion.selected = if completion.selected == 0 {
                            len - 1
                        } else {
                            completion.selected - 1
                        };
                        completion.doc_view = BufferView::default();
                        completion.doc_focused = false;
                        completion.doc_keymap.clear();
                        clamp_popup_scroll(
                            completion.selected,
                            &mut completion.scroll_offset,
                            POPUP_MAX_VISIBLE,
                        );
                    }
                    self.request_resolve_selected_completion();
                    return Ok(());
                }
                KeyCode::PageDown | KeyCode::PageUp => {
                    let selected_item = completion
                        .filtered_indices
                        .get(completion.selected)
                        .and_then(|&idx| completion.all_items.get(idx));
                    if let Some(item) = selected_item {
                        let width = completion.doc_view.width;
                        let doc_text =
                            Self::build_completion_doc_buffer(item, DocLoadingState::Idle, width);
                        let motion = if key.code == KeyCode::PageDown {
                            Motion::PageDown
                        } else {
                            Motion::PageUp
                        };
                        completion.doc_view.apply_motion(&doc_text, motion, 1);
                    }
                    return Ok(());
                }
                KeyCode::Enter | KeyCode::Tab => {
                    self.accept_selected_completion();
                    return Ok(());
                }
                KeyCode::Esc => {
                    let pending_resolve = completion.pending_resolve_idx.is_some();
                    if pending_resolve && let Some(ref tx) = self.to_lsp_tx {
                        let _ = tx.send(ToLspMessage::Cancel(LspRequestKind::CompletionResolve));
                    }
                    self.close_completion();
                    return Ok(());
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Char(' ') if key.modifiers == KeyModifiers::CONTROL => {
                self.request_completions(CompletionTriggerKind::Invoked, None);
            }
            KeyCode::Enter => {
                self.handle_insert_enter();
            }
            KeyCode::Backspace => {
                self.handle_insert_backspace();
            }
            KeyCode::Esc => {
                self.close_completion();
                if self.active_viewport().line_column > 0 {
                    self.move_left();
                    self.active_view_mut().cursor.col_hint = self.active_viewport_mut().line_column;
                    self.compute_new_horizontal_start_line();
                }
                self.enter_normal_mode();
                execute!(std::io::stdout(), SetCursorStyle::SteadyBlock)?;
            }
            KeyCode::Tab => {
                self.handle_insert_tab();
            }
            KeyCode::BackTab => {
                self.handle_insert_backtab();
            }
            KeyCode::Char('z') if key.modifiers == KeyModifiers::CONTROL => {
                self.close_completion();
                self.undo();
            }
            KeyCode::Char('y') if key.modifiers == KeyModifiers::CONTROL => {
                self.close_completion();
                self.redo();
            }
            KeyCode::Char('s') if key.modifiers == KeyModifiers::CONTROL => {
                match self.save_file() {
                    Ok(()) => self.set_lsp_status("Saved", MessageType::Info),
                    Err(err) => {
                        self.set_lsp_status(format!("Save failed: {err}"), MessageType::Error);
                    }
                }
            }
            KeyCode::Char(value) if !has_ctrl_or_alt(&key) => {
                self.handle_insert_char(value);
            }
            KeyCode::Left => {
                self.close_completion();
                if self.active_view().cursor.index == 0 {
                    return Ok(());
                }
                let at_line_start = self.is_at_render_line_start();
                if at_line_start
                    && self.active_viewport().row_number == 0
                    && self
                        .active_viewport()
                        .top_visible_line
                        .pos_into_render_lines
                        == 0
                    && self
                        .active_viewport()
                        .top_visible_line
                        .hard_line_info
                        .hard_line_no
                        > 0
                {
                    self.active_viewport_mut()
                        .top_visible_line
                        .hard_line_info
                        .hard_line_no -= 1;
                    self.active_viewport_mut().no_of_hard_lines_queried += 1;
                    self.active_viewport_mut().buffer_start_index =
                        self.active_buffer().tree().get_start_offset_of_a_line(
                            self.active_viewport()
                                .top_visible_line
                                .hard_line_info
                                .hard_line_no,
                        );
                    self.active_viewport_mut()
                        .top_visible_line
                        .hard_line_info
                        .pos_into_render_lines = 0;
                    self.active_viewport_mut()
                        .top_visible_line
                        .hard_line_info
                        .start_idx_in_global_buf = self.active_viewport().buffer_start_index;
                    self.refresh_content_for_current_visible_window();
                    let first_info = self
                        .active_viewport()
                        .render_lines
                        .first()
                        .map(|line| (line.line_type, line.width));
                    if let Some((line_type, width)) = first_info {
                        if matches!(line_type, LineType::Independent) {
                            self.active_viewport_mut().line_column = width;
                        } else {
                            let view_width = self.active_view().width;
                            let tree_len = self.active_buffer().tree().get_tree_len();
                            self.active_viewport_mut()
                                .ensure_first_hard_line_wrapped(view_width, tree_len);
                            if let Some(end_idx) = self
                                .active_viewport()
                                .render_lines
                                .iter()
                                .position(|line| matches!(line.line_type, LineType::End))
                            {
                                self.active_viewport_mut()
                                    .top_visible_line
                                    .pos_into_render_lines = end_idx;
                            }
                            let top_pos = self
                                .active_viewport()
                                .top_visible_line
                                .pos_into_render_lines;
                            let line_col = self
                                .active_viewport()
                                .render_lines
                                .get(top_pos)
                                .map_or(0, |line| line.width);
                            self.active_viewport_mut().line_column = line_col;
                        }
                    }
                    self.step_cursor_before_line_ending();
                } else if at_line_start
                    && self.active_viewport().row_number == 0
                    && self
                        .active_viewport()
                        .top_visible_line
                        .pos_into_render_lines
                        > 0
                {
                    self.active_viewport_mut()
                        .top_visible_line
                        .pos_into_render_lines -= 1;
                    let top_pos = self
                        .active_viewport()
                        .top_visible_line
                        .pos_into_render_lines;
                    let line_info = self
                        .active_viewport()
                        .render_lines
                        .get(top_pos)
                        .map(|line| (line.width, line.line_type));
                    if let Some((width, line_type)) = line_info {
                        self.active_viewport_mut().line_column = width;
                        if matches!(line_type, LineType::Independent | LineType::End) {
                            let prev_hard_line = self
                                .active_viewport()
                                .top_visible_line
                                .hard_line_info
                                .hard_line_no
                                .saturating_sub(1);
                            self.active_viewport_mut()
                                .top_visible_line
                                .hard_line_info
                                .hard_line_no = prev_hard_line;
                            self.active_viewport_mut().no_of_hard_lines_queried += 1;
                            let start_idx = self
                                .active_buffer()
                                .tree()
                                .get_start_offset_of_a_line(prev_hard_line);
                            let hard_pos = if matches!(line_type, LineType::End) {
                                self.snap_to_hard_line_start(top_pos)
                            } else {
                                top_pos
                            };
                            let info =
                                &mut self.active_viewport_mut().top_visible_line.hard_line_info;
                            info.start_idx_in_global_buf = start_idx;
                            info.pos_into_render_lines = hard_pos;
                            self.step_cursor_before_line_ending();
                        }
                    }
                } else if at_line_start && self.active_viewport().row_number > 0 {
                    self.active_viewport_mut().row_number -= 1;
                    let line_info = self
                        .active_viewport()
                        .current_render_line()
                        .map(|line| (line.width, line.line_type));
                    if let Some((width, line_type)) = line_info {
                        self.active_viewport_mut().line_column = width;
                        if matches!(line_type, LineType::End | LineType::Independent) {
                            self.step_cursor_before_line_ending();
                        }
                    }
                } else {
                    self.move_left();
                }
                self.active_view_mut().cursor.col_hint = self.active_viewport_mut().line_column;
                self.compute_new_horizontal_start_line();
            }
            KeyCode::Right => {
                self.close_completion();
                if self.active_view().cursor.index >= self.active_buffer().tree().get_tree_len() {
                    return Ok(());
                }
                if self.is_at_render_line_end() {
                    if self.active_viewport().row_number.saturating_add(1)
                        >= self.active_view().height
                    {
                        if self
                            .active_viewport()
                            .top_visible_line
                            .pos_into_render_lines
                            .saturating_add(self.active_view().height)
                            >= self.active_viewport().render_lines.len()
                            && self.has_more_render_lines_available()
                        {
                            self.fill_render_lines_for_viewport();
                        }
                        self.advance_viewport_down_for_insert_right();
                    } else {
                        let next_idx = self
                            .active_viewport()
                            .top_visible_line
                            .pos_into_render_lines
                            .saturating_add(self.active_viewport().row_number)
                            .saturating_add(1);
                        if next_idx < self.active_viewport().render_lines.len() {
                            let prev_idx = next_idx.saturating_sub(1);
                            self.active_viewport_mut().row_number += 1;
                            self.active_viewport_mut().line_column = 0;
                            if self
                                .active_viewport()
                                .render_lines
                                .get(prev_idx)
                                .is_some_and(|line| {
                                    matches!(line.line_type, LineType::End | LineType::Independent)
                                })
                            {
                                self.advance_cursor_past_line_ending();
                            }
                        } else {
                            return Ok(());
                        }
                    }
                } else {
                    self.move_right();
                }

                let line_column = self.active_viewport().line_column;
                self.active_view_mut().cursor.col_hint = line_column;

                self.compute_new_horizontal_start_line();
            }

            KeyCode::Up => {
                self.move_up();
            }
            KeyCode::Down => {
                self.move_down();
            }
            _ => {}
        }
        Ok(())
    }
    fn render_line_content_range(&self, line: &TextEditorLine) -> Range<usize> {
        let vp = self.active_viewport();
        let start = vp.buffer_start_index.saturating_add(line.start_in_buffer);
        let mut end = start.saturating_add(line.length);
        if matches!(line.line_type, LineType::Independent | LineType::End) {
            let local_start = line.start_in_buffer.min(vp.window_text.len());
            let local_end = line
                .start_in_buffer
                .saturating_add(line.length)
                .min(vp.window_text.len());
            let slice = vp
                .window_text
                .as_bytes()
                .get(local_start..local_end)
                .unwrap_or(&[]);
            if slice.ends_with(b"\r\n") {
                end = end.saturating_sub(2);
            } else if slice.ends_with(b"\n") {
                end = end.saturating_sub(1);
            }
        }
        start..end.max(start)
    }
    fn is_at_render_line_start(&self) -> bool {
        let Some(line) = self.active_viewport().current_render_line() else {
            return true;
        };
        let line_start = self
            .active_viewport()
            .buffer_start_index
            .saturating_add(line.start_in_buffer);
        self.active_view().cursor.index <= line_start
    }
    fn is_at_render_line_end(&self) -> bool {
        let Some(line) = self.active_viewport().current_render_line() else {
            return true;
        };
        let content_end = self.render_line_content_range(line).end;
        self.active_view().cursor.index >= content_end
    }
    fn step_cursor_before_line_ending(&mut self) {
        let mut idx = self.active_view().cursor.index.saturating_sub(1);
        if self.prev_byte_is_cr(idx) {
            idx = idx.saturating_sub(1);
        }
        self.active_view_mut().cursor.index = idx;
    }
    fn advance_viewport_down_for_insert_right(&mut self) {
        let can_scroll = self
            .active_viewport()
            .top_visible_line
            .pos_into_render_lines
            .saturating_add(self.active_view().height)
            < self.active_viewport().render_lines.len();
        if !can_scroll {
            return;
        }
        self.active_viewport_mut().line_column = 0;
        self.active_viewport_mut()
            .top_visible_line
            .pos_into_render_lines += 1;
        let top_pos = self
            .active_viewport()
            .top_visible_line
            .pos_into_render_lines;
        let prev_idx = top_pos
            .saturating_add(self.active_viewport().row_number)
            .saturating_sub(1);
        if self
            .active_viewport()
            .render_lines
            .get(prev_idx)
            .is_some_and(|line| matches!(line.line_type, LineType::End | LineType::Independent))
        {
            self.advance_cursor_past_line_ending();
        }
        if self
            .active_viewport()
            .render_lines
            .get(top_pos)
            .is_some_and(|line| matches!(line.line_type, LineType::Independent | LineType::Start))
        {
            let vp = self.active_viewport_mut();
            vp.top_visible_line.hard_line_info.hard_line_no += 1;
            vp.no_of_hard_lines_queried = vp.no_of_hard_lines_queried.saturating_sub(1);
            let hard_line_no = vp.top_visible_line.hard_line_info.hard_line_no;
            let start_idx = self
                .active_buffer()
                .tree()
                .get_start_offset_of_a_line(hard_line_no);
            let info = &mut self.active_viewport_mut().top_visible_line.hard_line_info;
            info.start_idx_in_global_buf = start_idx;
            info.pos_into_render_lines = top_pos;
        }
    }
    fn advance_cursor_past_line_ending(&mut self) {
        let tree_len = self.active_buffer().tree().get_tree_len();
        let cursor = self.active_view().cursor.index;
        if cursor >= tree_len {
            return;
        }
        let local_index = cursor.saturating_sub(self.active_viewport().buffer_start_index);
        let bytes = self.active_viewport().window_text.as_bytes();
        let step = if bytes.get(local_index) == Some(&b'\r')
            && bytes.get(local_index + 1) == Some(&b'\n')
        {
            2
        } else {
            1
        };
        self.active_view_mut().cursor.index = cursor.saturating_add(step).min(tree_len);
    }
    pub(super) fn visual_selection_range(&self) -> Option<Range<usize>> {
        if !matches!(self.active_document().mode, Mode::Visual) {
            return None;
        }
        let anchor = self.active_view().visual_anchor?;
        let tree = self.active_buffer().tree();
        let tree_len = tree.get_tree_len();
        let sel_start = min(anchor, self.active_view().cursor.index).min(tree_len);
        let sel_end_cursor = max(anchor, self.active_view().cursor.index).min(tree_len);
        if sel_end_cursor >= tree_len {
            return Some(sel_start..sel_end_cursor);
        }
        let (line_no, line_start) = tree.get_line_and_offset_at(sel_end_cursor);
        let mut line_text = String::new();
        tree.get_line_text(line_no, &mut line_text);
        let rel = sel_end_cursor
            .saturating_sub(line_start)
            .min(line_text.len());
        let after = &line_text[line_text.floor_char_boundary(rel)..];
        let end_grapheme_len = if after.starts_with("\r\n") {
            2
        } else {
            after.graphemes(true).next().map_or(0, str::len)
        };
        let end = sel_end_cursor
            .saturating_add(end_grapheme_len)
            .min(tree_len);
        Some(sel_start..end)
    }
    pub(super) fn snapshot(&self, edit: ByteEdit) -> UndoRedoState {
        UndoRedoState {
            index: self.active_view().cursor.index,
            top_visible_line: self.active_viewport().top_visible_line,
            edit,
        }
    }
    fn ts_range_for_bytes(tree: &PieceTree, start: usize, end: usize) -> tree_sitter::Range {
        let len = tree.get_tree_len();
        let start = start.min(len);
        let end = end.clamp(start, len);
        let (s_line, s_line_start) = tree.get_line_and_offset_at(start);
        let (e_line, e_line_start) = tree.get_line_and_offset_at(end);
        tree_sitter::Range {
            start_byte: start,
            end_byte: end,
            start_point: Point::new(s_line, start.saturating_sub(s_line_start)),
            end_point: Point::new(e_line, end.saturating_sub(e_line_start)),
        }
    }

    fn compute_syntax_window(
        tree: &PieceTree,
        focus_start: usize,
        focus_end: usize,
    ) -> (usize, usize) {
        let total = tree.get_tree_len();
        let raw_start = focus_start.saturating_sub(file_state::SYNTAX_WINDOW_BACK);
        let (raw_line, raw_line_start) = tree.get_line_and_offset_at(raw_start);
        let mut win_start = raw_line_start;
        if raw_line > 0 {
            // Walk backward up to SYNTAX_TOP_LEVEL_LOOKBACK_LINES to snap to a
            // top-level item boundary at column 0 so tree-sitter starts in a clean
            // top-level grammar state.
            let min_line = raw_line.saturating_sub(SYNTAX_TOP_LEVEL_LOOKBACK_LINES);
            let mut line = raw_line;
            while line > min_line {
                let off = tree.get_start_offset_of_a_line(line);
                if let Some(&b) = tree.get_bytes_starting_at(off).first()
                    && (b.is_ascii_alphabetic() || b == b'#' || b == b'/')
                {
                    win_start = off;
                    break;
                }
                line -= 1;
            }
            if line == 0 {
                win_start = 0;
            }
        } else {
            win_start = 0;
        }
        let raw_end = focus_end
            .saturating_add(file_state::SYNTAX_WINDOW_AHEAD)
            .min(total);
        let (end_line, _) = tree.get_line_and_offset_at(raw_end);
        let total_lines = tree.get_line_feed_count() + 1;
        let win_end = if end_line + 1 < total_lines {
            tree.get_start_offset_of_a_line(end_line + 1)
        } else {
            total
        };
        (win_start, win_end.max(win_start))
    }

    pub(super) fn ensure_syntax_window_for_viewport(&mut self) {
        if self.documents.is_empty() {
            return;
        }
        let syntax_window = self.active_file().syntax_window;
        let syntax_dirty = self.active_file().syntax_dirty;
        if syntax_window == SyntaxWindow::FullDocument {
            return;
        }
        let visible_start = self.visible_start_byte();
        let query_range = self.query_range(visible_start);
        let covering_window = match syntax_window {
            SyntaxWindow::Window { start, end }
                if query_range.start >= start && query_range.end <= end =>
            {
                Some((start, end))
            }
            SyntaxWindow::Window { .. } | SyntaxWindow::Invalidated => None,
            SyntaxWindow::FullDocument => return,
        };
        if covering_window.is_some() && !syntax_dirty {
            return;
        }
        let doc = &mut self.documents[self.active_document];
        let buffer = self.buffers.get(doc.buffer_id).expect("tab buffer");
        let piece_tree = buffer.tree();
        let (Some(parser), Some(syntax_tree)) =
            (doc.file.parser.as_mut(), doc.file.syntax_tree.as_mut())
        else {
            return;
        };
        if let Some((win_start, win_end)) = covering_window
            && syntax_dirty
            && win_end.saturating_sub(win_start) <= file_state::SYNTAX_WINDOW_MAX
        {
            let ts_range = Self::ts_range_for_bytes(piece_tree, win_start, win_end);
            if parser.set_included_ranges(&[ts_range]).is_ok()
                && let Some(new_tree) = parser.parse_with_options(
                    &mut |byte_offset: usize, _position: Point| -> &[u8] {
                        piece_tree.get_bytes_starting_at(byte_offset)
                    },
                    Some(&*syntax_tree),
                    None,
                )
            {
                *syntax_tree = new_tree;
                doc.file.syntax_dirty = false;
                doc.file.highlight_generation = doc.file.highlight_generation.wrapping_add(1);
                return;
            }
        }
        let (new_start, new_end) =
            Self::compute_syntax_window(piece_tree, query_range.start, query_range.end);
        let ts_range = Self::ts_range_for_bytes(piece_tree, new_start, new_end);
        if parser.set_included_ranges(&[ts_range]).is_ok()
            && let Some(new_tree) = parser.parse_with_options(
                &mut |byte_offset: usize, _position: Point| -> &[u8] {
                    piece_tree.get_bytes_starting_at(byte_offset)
                },
                None,
                None,
            )
        {
            *syntax_tree = new_tree;
            doc.file.syntax_window = SyntaxWindow::Window {
                start: new_start,
                end: new_end,
            };
            doc.file.syntax_dirty = false;
            doc.file.highlight_generation = doc.file.highlight_generation.wrapping_add(1);
        }
    }

    pub(super) fn reparse_syntax_tree(&mut self, edit: ByteEdit) {
        self.active_file_mut().highlight_generation =
            self.active_file().highlight_generation.wrapping_add(1);
        let doc = &mut self.documents[self.active_document];
        let buffer_id = doc.buffer_id;
        let buffer = self.buffers.get(buffer_id).expect("tab buffer");
        let Document {
            file:
                FileState {
                    parser,
                    syntax_tree,
                    syntax_window,
                    syntax_dirty,
                    ..
                },
            ..
        } = doc;
        let piece_tree = buffer.tree();
        let (Some(parser), Some(syntax_tree)) = (parser.as_mut(), syntax_tree.as_mut()) else {
            return;
        };
        let tree_len = piece_tree.get_tree_len();

        // Small/medium files: full-document incremental parse.
        if *syntax_window == SyntaxWindow::FullDocument
            && tree_len <= file_state::FULL_SYNTAX_PARSE_LIMIT
        {
            syntax_tree.edit(&InputEdit {
                start_byte: edit.start_byte,
                old_end_byte: edit.old_end_byte,
                new_end_byte: edit.new_end_byte,
                start_position: edit.start_position,
                old_end_position: edit.old_end_position,
                new_end_position: edit.new_end_position,
            });
            if let Some(new_tree) = parser.parse_with_options(
                &mut |byte_offset: usize, _position: Point| -> &[u8] {
                    piece_tree.get_bytes_starting_at(byte_offset)
                },
                Some(&*syntax_tree),
                None,
            ) {
                *syntax_tree = new_tree;
            }
            return;
        }

        // Large files: update `syntax_tree` byte offsets in O(log N) immediately and
        // defer the windowed tree-sitter parse until the next draw so rapid/batched
        // edits coalesce into a single windowed reparse.
        if let SyntaxWindow::Window {
            start: win_start,
            end: win_end,
        } = *syntax_window
            && edit.start_byte >= win_start
            && edit.old_end_byte <= win_end
        {
            let new_win_end = win_end
                .saturating_sub(edit.old_end_byte)
                .saturating_add(edit.new_end_byte)
                .clamp(win_start, tree_len);
            syntax_tree.edit(&InputEdit {
                start_byte: edit.start_byte,
                old_end_byte: edit.old_end_byte,
                new_end_byte: edit.new_end_byte,
                start_position: edit.start_position,
                old_end_position: edit.old_end_position,
                new_end_position: edit.new_end_position,
            });
            *syntax_window = SyntaxWindow::Window {
                start: win_start,
                end: new_win_end,
            };
            *syntax_dirty = true;
            return;
        }

        // Invalidate the syntax window so `ensure_syntax_window_for_viewport()`
        // always performs a fresh parse (`old_tree = None`) instead of reusing
        // a stale un-edited tree.
        *syntax_window = SyntaxWindow::Invalidated;
        *syntax_dirty = true;
    }
    pub(super) fn push_undo_state(&mut self, state: UndoRedoState) {
        if self.active_file().undo_states.len() >= crate::piece_tree::MAX_UNDO_HISTORY {
            self.active_file_mut().undo_states.pop_front();
        }
        self.active_file_mut().undo_states.push_back(state);
    }
    pub(super) fn push_redo_state(&mut self, state: UndoRedoState) {
        if self.active_file().redo_states.len() >= crate::piece_tree::MAX_UNDO_HISTORY {
            self.active_file_mut().redo_states.pop_front();
        }
        self.active_file_mut().redo_states.push_back(state);
    }
    fn restore_undo_redo_viewport(&mut self, saved_top: TopVisibleLine, saved_index: usize) {
        let (cursor_index, hard_line_no, start_idx) = {
            let tree = self.active_buffer().tree();
            let tree_len = tree.get_tree_len();
            let cursor_index = saved_index.min(tree_len);
            let total_lines = tree.get_line_feed_count() + 1;
            let mut hard_line_no = saved_top
                .hard_line_info
                .hard_line_no
                .min(total_lines.saturating_sub(1));
            let mut start_idx = tree.get_start_offset_of_a_line(hard_line_no);
            if cursor_index < start_idx {
                let (cursor_line, cursor_line_start) = tree.get_line_and_offset_at(cursor_index);
                hard_line_no = cursor_line;
                start_idx = cursor_line_start;
            }
            (cursor_index, hard_line_no, start_idx)
        };
        self.active_viewport_mut().top_visible_line = TopVisibleLine {
            pos_into_render_lines: 0,
            hard_line_info: HardLineInfo {
                start_idx_in_global_buf: start_idx,
                hard_line_no,
                pos_into_render_lines: 0,
            },
        };
        self.active_viewport_mut().buffer_start_index = start_idx;
        self.active_view_mut().cursor.index = cursor_index;
        self.refresh_content_for_current_visible_window();
        while self.active_view().cursor.index
            >= self.active_viewport().buffer_start_index + self.active_viewport().window_text.len()
            && self.has_more_hard_lines()
        {
            let prev_len = self.active_viewport().window_text.len();
            self.request_more_lines();
            if self.active_viewport().window_text.len() == prev_len {
                break;
            }
        }
        if self.active_view().wrap
            && self.active_view().cursor.index >= self.active_viewport().buffer_start_index
        {
            self.ensure_wrap_covers_offset(
                self.active_view().cursor.index - self.active_viewport().buffer_start_index,
            );
        }
        self.compute_position_from_index_due_to_insertion();
        self.compute_new_horizontal_start_line();
    }
    pub(super) fn undo(&mut self) {
        let undone = self
            .active_buffer_mut()
            .undo()
            .expect("editor buffer must be modifiable");
        if let Some(previous) = self.active_file_mut().undo_states.pop_back() {
            // The current state is the post-edit state, so it is what a
            // subsequent redo must restore.
            self.push_redo_state(self.snapshot(previous.edit));
            if !undone {
                // Preserve dirty state if UI undo history ever outlived tree history.
                self.active_buffer_mut().mark_dirty();
            }
            self.restore_undo_redo_viewport(previous.top_visible_line, previous.index);
            let inverse_edit = ByteEdit {
                start_byte: previous.edit.start_byte,
                old_end_byte: previous.edit.new_end_byte,
                new_end_byte: previous.edit.old_end_byte,
                start_position: previous.edit.start_position,
                old_end_position: previous.edit.new_end_position,
                new_end_position: previous.edit.old_end_position,
            };
            self.reparse_syntax_tree(inverse_edit);
            self.lsp_did_change_full();
        }
    }
    pub(super) fn redo(&mut self) {
        let redone = self
            .active_buffer_mut()
            .redo()
            .expect("editor buffer must be modifiable");
        if let Some(next) = self.active_file_mut().redo_states.pop_back() {
            // The current state is the pre-edit state, so it is what a
            // subsequent undo must restore.
            self.push_undo_state(self.snapshot(next.edit));
            if !redone {
                // Preserve dirty state if UI redo history ever outlived tree history.
                self.active_buffer_mut().mark_dirty();
            }
            self.restore_undo_redo_viewport(next.top_visible_line, next.index);
            self.reparse_syntax_tree(next.edit);
            self.lsp_did_change_full();
        }
    }
    pub(super) fn delete(&mut self, offset: usize, length: usize) {
        let tree_len = self.active_buffer().tree().get_tree_len();
        if length == 0 || offset >= tree_len {
            return;
        }
        let length = length.min(tree_len - offset);
        let lsp_opened = self.active_file().document_opened;
        let (start_pos, end_pos, start_position, old_end_position) = {
            let tree = self.active_buffer().tree();
            let (s_line, s_line_start) = tree.get_line_and_offset_at(offset);
            let start_position = Point::new(s_line, offset.saturating_sub(s_line_start));
            let (e_line, e_line_start) =
                if length == 1 && tree.get_bytes_starting_at(offset).first() != Some(&b'\n') {
                    (s_line, s_line_start)
                } else {
                    tree.get_line_and_offset_at(offset + length)
                };
            let old_end_position =
                Point::new(e_line, (offset + length).saturating_sub(e_line_start));
            let (start_pos, end_pos) = if lsp_opened {
                (
                    LspPosition::new(
                        u32::try_from(s_line).unwrap_or(u32::MAX),
                        tree.utf16_len_in_range(s_line_start, offset),
                    ),
                    LspPosition::new(
                        u32::try_from(e_line).unwrap_or(u32::MAX),
                        tree.utf16_len_in_range(e_line_start, offset + length),
                    ),
                )
            } else {
                (LspPosition::default(), LspPosition::default())
            };
            (start_pos, end_pos, start_position, old_end_position)
        };
        let edit = ByteEdit {
            start_byte: offset,
            old_end_byte: offset + length,
            new_end_byte: offset,
            start_position,
            old_end_position,
            new_end_position: start_position,
        };
        self.push_undo_state(self.snapshot(edit));
        self.active_file_mut().redo_states.clear();
        self.active_buffer_mut().mark_dirty();
        let previous_lf_count = self.active_buffer().tree().get_line_feed_count();
        self.active_buffer_mut()
            .delete_range(offset, offset + length)
            .expect("editor buffer must be modifiable");
        let current_lf_count = self.active_buffer().tree().get_line_feed_count();
        let removed_lines_count = previous_lf_count - current_lf_count;
        self.active_view_mut().cursor.index = offset;
        if self.active_view().cursor.index >= self.active_viewport().buffer_start_index {
            if self.active_view().cursor.index
                >= self
                    .active_viewport()
                    .top_visible_line
                    .hard_line_info
                    .start_idx_in_global_buf
            {
                self.refresh_to_append_content(0);
                self.compute_position_from_index_due_to_deletion();
            } else {
                let (new_top_line, new_top_start) = self
                    .active_buffer()
                    .tree()
                    .get_line_and_offset_at(self.active_view().cursor.index);
                self.active_viewport_mut().buffer_start_index = new_top_start;
                self.active_viewport_mut().top_visible_line = TopVisibleLine {
                    pos_into_render_lines: 0,
                    hard_line_info: HardLineInfo {
                        start_idx_in_global_buf: new_top_start,
                        hard_line_no: new_top_line,
                        pos_into_render_lines: 0,
                    },
                };
                self.refresh_content_for_current_visible_window();
                if self.active_view().wrap {
                    self.ensure_wrap_covers_offset(
                        self.active_view().cursor.index - self.active_viewport().buffer_start_index,
                    );
                }
                self.compute_position_from_index_due_to_insertion();
            }
        } else {
            let mut no_of_hard_lines_passed = 0;
            for render_line in self
                .active_viewport()
                .render_lines
                .iter()
                .skip(
                    self.active_viewport()
                        .top_visible_line
                        .pos_into_render_lines,
                )
                .take(self.active_viewport().row_number)
            {
                match render_line.line_type {
                    LineType::Independent => {
                        no_of_hard_lines_passed += 1;
                    }
                    LineType::End => {
                        no_of_hard_lines_passed += 1;
                    }
                    LineType::Empty => {
                        no_of_hard_lines_passed += 1;
                    }
                    _ => {}
                }
            }
            let cursor_line = self
                .active_viewport()
                .top_visible_line
                .hard_line_info
                .hard_line_no
                .saturating_add(no_of_hard_lines_passed)
                .saturating_sub(removed_lines_count);
            let total_lines = self.active_buffer().tree().get_line_feed_count() + 1;
            let mut new_top_line = clamped_top_line(
                self.active_viewport()
                    .top_visible_line
                    .hard_line_info
                    .hard_line_no,
                self.active_view().height,
                cursor_line,
                0,
            )
            .min(total_lines.saturating_sub(1));
            while new_top_line > 0
                && self
                    .active_buffer()
                    .tree()
                    .get_start_offset_of_a_line(new_top_line)
                    > self.active_view().cursor.index
            {
                new_top_line -= 1;
            }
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
            while self.active_view().cursor.index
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
            if self.active_view().wrap
                && self.active_view().cursor.index >= self.active_viewport().buffer_start_index
            {
                self.ensure_wrap_covers_offset(
                    self.active_view().cursor.index - self.active_viewport().buffer_start_index,
                );
            }
            self.compute_position_from_index_due_to_insertion();
        }
        self.compute_new_horizontal_start_line();
        self.reparse_syntax_tree(edit);
        self.lsp_did_change_incremental(start_pos, end_pos, String::new());
    }
    pub(super) fn insert(&mut self, offset: usize, new_content: &str) {
        if new_content.is_empty() {
            return;
        }
        let lsp_opened = self.active_file().document_opened;
        let (offset, start_pos, start_position) = {
            let tree = self.active_buffer().tree();
            let offset = offset.min(tree.get_tree_len());
            let (line, line_start) = tree.get_line_and_offset_at(offset);
            let start_position = Point::new(line, offset.saturating_sub(line_start));
            let start_pos = if lsp_opened {
                LspPosition::new(
                    u32::try_from(line).unwrap_or(u32::MAX),
                    tree.utf16_len_in_range(line_start, offset),
                )
            } else {
                LspPosition::default()
            };
            (offset, start_pos, start_position)
        };
        let new_end_position = if let Some(last_nl) = new_content.rfind('\n') {
            let newlines = new_content.bytes().filter(|&b| b == b'\n').count();
            Point::new(
                start_position.row + newlines,
                new_content.len() - last_nl - 1,
            )
        } else {
            Point::new(
                start_position.row,
                start_position.column + new_content.len(),
            )
        };
        let edit = ByteEdit {
            start_byte: offset,
            old_end_byte: offset,
            new_end_byte: offset + new_content.len(),
            start_position,
            old_end_position: start_position,
            new_end_position,
        };
        self.push_undo_state(self.snapshot(edit));
        self.active_file_mut().redo_states.clear();
        self.active_buffer_mut().mark_dirty();
        let previous_lf_count = self.active_buffer().tree().get_line_feed_count();
        self.active_buffer_mut()
            .insert_text(offset, new_content)
            .expect("editor buffer must be modifiable");
        let current_lf_count = self.active_buffer().tree().get_line_feed_count();
        let new_hard_lines_added = current_lf_count - previous_lf_count;
        self.active_view_mut().cursor.index = offset + new_content.len();
        self.refresh_to_append_content(new_hard_lines_added);
        self.compute_position_from_index_due_to_insertion();
        self.compute_new_horizontal_start_line();
        self.reparse_syntax_tree(edit);
        if lsp_opened {
            self.lsp_did_change_incremental(start_pos, start_pos, new_content.to_string());
        }
    }
    pub(super) fn matching_closing_pair(ch: char) -> Option<char> {
        match ch {
            '(' => Some(')'),
            '[' => Some(']'),
            '{' => Some('}'),
            '"' => Some('"'),
            _ => None,
        }
    }
    pub(super) fn is_matching_pair(open: char, close: char) -> bool {
        Self::matching_closing_pair(open) == Some(close)
    }
    pub(super) fn insert_with_cursor_offset(
        &mut self,
        offset: usize,
        new_content: &str,
        cursor_offset_within_insert: usize,
    ) {
        let clamped_offset = offset.min(self.active_buffer().tree().get_tree_len());
        self.insert(clamped_offset, new_content);
        if cursor_offset_within_insert < new_content.len() {
            let tree_len = self.active_buffer().tree().get_tree_len();
            self.active_view_mut().cursor.index = clamped_offset
                .saturating_add(cursor_offset_within_insert)
                .min(tree_len);
            self.compute_position_from_index_due_to_deletion();
            self.compute_new_horizontal_start_line();
        }
    }
    pub(super) fn current_line_parts(&self) -> (usize, String, usize) {
        let line_no = self.current_hard_line();
        let line_start = self
            .active_buffer()
            .tree()
            .get_start_offset_of_a_line(line_no);
        let mut line_text = String::new();
        self.active_buffer()
            .tree()
            .get_line_text(line_no, &mut line_text);
        let raw_rel = self
            .active_view()
            .cursor
            .index
            .saturating_sub(line_start)
            .min(line_text.len());
        let rel = line_text.floor_char_boundary(raw_rel);
        (line_start, line_text, rel)
    }
    pub(super) fn char_before_and_at_cursor(&self) -> (Option<char>, Option<char>) {
        let (_, line_text, rel) = self.current_line_parts();
        let before = line_text[..rel].chars().next_back();
        let at = line_text[rel..].chars().next();
        (before, at)
    }
    pub(super) fn indent_unit_for(indent: &str) -> &'static str {
        if indent.starts_with('\t') {
            "\t"
        } else {
            INDENT_UNIT_SPACES
        }
    }
    pub(super) fn handle_insert_enter(&mut self) {
        self.close_completion();
        let (_, line_text, rel) = self.current_line_parts();
        let before_cursor = &line_text[..rel];
        let after_cursor = &line_text[rel..];
        let base_indent: String = before_cursor
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let indent_unit = Self::indent_unit_for(&base_indent);
        let prev_char = before_cursor.chars().next_back();
        let next_char = after_cursor.chars().next();

        if matches!(
            (prev_char, next_char),
            (Some(open), Some(close)) if matches!(open, '{' | '(' | '[') && Self::is_matching_pair(open, close)
        ) {
            let inner_indent = format!("{base_indent}{indent_unit}");
            let payload = format!("\n{inner_indent}\n{base_indent}");
            let cursor_offset = 1 + inner_indent.len();
            self.insert_with_cursor_offset(
                self.active_view().cursor.index,
                &payload,
                cursor_offset,
            );
        } else {
            let trimmed = before_cursor.trim_end();
            let payload =
                if trimmed.ends_with('{') || trimmed.ends_with('(') || trimmed.ends_with('[') {
                    format!("\n{base_indent}{indent_unit}")
                } else {
                    format!("\n{base_indent}")
                };
            self.insert(self.active_view().cursor.index, &payload);
        }
    }
    pub(super) fn handle_insert_char(&mut self, value: char) {
        if matches!(value, ')' | ']' | '}' | '"') {
            let (before, at) = self.char_before_and_at_cursor();
            if at == Some(value) && (value != '"' || before != Some('\\')) {
                self.close_completion();
                self.move_right();
                self.active_view_mut().cursor.col_hint = self.active_viewport_mut().line_column;
                self.compute_new_horizontal_start_line();
                return;
            }
        }

        if let Some(close) = Self::matching_closing_pair(value) {
            let (before, at) = self.char_before_and_at_cursor();
            let in_comment_or_string = if value == '"' && before != Some('\\') {
                if self.active_file().syntax_dirty {
                    self.ensure_syntax_window_for_viewport();
                }
                self.is_cursor_in_comment_or_string()
            } else {
                false
            };
            let should_close = at.is_none_or(|c| !c.is_alphanumeric() && c != '_' && c != '"')
                && (value != '"' || (before != Some('\\') && !in_comment_or_string));
            if should_close {
                let pair = [
                    u8::try_from(value).expect("auto-pair open delimiter is ASCII"),
                    u8::try_from(close).expect("auto-pair close delimiter is ASCII"),
                ];
                let pair_str =
                    std::str::from_utf8(&pair).expect("auto-pair delimiters are valid UTF-8");
                self.insert_with_cursor_offset(
                    self.active_view().cursor.index,
                    pair_str,
                    value.len_utf8(),
                );
                let mut buf = [0u8; 4];
                let s = value.encode_utf8(&mut buf);
                self.update_completion_after_char(value, s);
                return;
            }
        }

        let mut buf = [0u8; 4];
        let s = value.encode_utf8(&mut buf);
        self.insert(self.active_view().cursor.index, s);
        self.update_completion_after_char(value, s);
    }
    pub(super) fn handle_insert_backspace(&mut self) {
        let cursor = self.active_view().cursor.index;
        if cursor == 0 {
            return;
        }
        let (_, line_text, rel) = self.current_line_parts();
        let before_cursor = &line_text[..rel];
        let before = before_cursor.chars().next_back();
        let at = line_text[rel..].chars().next();
        if let (Some(b), Some(a)) = (before, at)
            && Self::is_matching_pair(b, a)
        {
            self.delete(
                cursor.saturating_sub(b.len_utf8()),
                b.len_utf8() + a.len_utf8(),
            );
            self.update_completion_after_backspace();
            return;
        }

        if !before_cursor.is_empty() && before_cursor.bytes().all(|b| b == b' ') {
            let count = (before_cursor.len().saturating_sub(1) % INDENT_SPACES) + 1;
            self.delete(cursor.saturating_sub(count), count);
            self.update_completion_after_backspace();
            return;
        }

        let byte_width = if rel == 0 {
            let Some((w, _)) = self.grapheme_before_cursor_metrics() else {
                return;
            };
            w
        } else {
            let Some(g) = before_cursor.graphemes(true).next_back() else {
                return;
            };
            g.len()
        };
        self.delete(cursor.saturating_sub(byte_width), byte_width);
        self.update_completion_after_backspace();
    }
    pub(super) fn handle_insert_tab(&mut self) {
        let spaces = TAB_WIDTH - (self.active_viewport().line_column % TAB_WIDTH);
        self.insert(
            self.active_view().cursor.index,
            &INDENT_UNIT_SPACES[..spaces],
        );
    }
    pub(super) fn handle_insert_backtab(&mut self) {
        let (line_start, line_text, _) = self.current_line_parts();
        let delete_len = if line_text.starts_with('\t') {
            1
        } else {
            line_text
                .bytes()
                .take(TAB_WIDTH)
                .take_while(|b| *b == b' ')
                .count()
        };
        if delete_len > 0 {
            let orig_index = self.active_view().cursor.index;
            self.delete(line_start, delete_len);
            let target_index = orig_index.saturating_sub(delete_len).max(line_start);
            if target_index != self.active_view().cursor.index {
                self.active_view_mut().cursor.index = target_index;
                self.compute_position_from_index_due_to_deletion();
                self.compute_new_horizontal_start_line();
            }
        }
    }
    pub(super) fn open_line_below(&mut self) {
        let (line_start, line_text, _) = self.current_line_parts();
        let (content, line_ending) = split_line_ending(&line_text);
        let base_indent: String = content
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let indent_unit = Self::indent_unit_for(&base_indent);
        let trimmed = content.trim_end();
        let new_indent =
            if trimmed.ends_with('{') || trimmed.ends_with('(') || trimmed.ends_with('[') {
                format!("{base_indent}{indent_unit}")
            } else {
                base_indent
            };
        let line_end = line_start + content.len();
        self.insert(line_end, &format!("{line_ending}{new_indent}"));
        self.active_document_mut().mode = Mode::Insert;
    }
    pub(super) fn open_line_above(&mut self) {
        let (line_start, line_text, _) = self.current_line_parts();
        let (content, line_ending) = split_line_ending(&line_text);
        let base_indent: String = content
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let payload = format!("{base_indent}{line_ending}");
        self.insert_with_cursor_offset(line_start, &payload, base_indent.len());
        self.active_document_mut().mode = Mode::Insert;
    }
    pub(super) fn surround_visual_selection(&mut self, open: char, close: char) {
        if let Some(range) = self.visual_selection_range()
            && !range.is_empty()
        {
            let mut selected = String::new();
            self.active_buffer()
                .tree()
                .get_sub_text(&mut selected, range.start, range.len());
            let wrapped = format!("{open}{selected}{close}");
            let edit = TextEdit::new(
                LspRange::new(
                    self.byte_offset_to_lsp_position(range.start),
                    self.byte_offset_to_lsp_position(range.end),
                ),
                wrapped,
            );
            self.apply_text_edits(&[edit], CursorPlacement::TrackByteOffset);
        }
        self.exit_visual_mode();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn test_app(content: &str) -> App {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            content,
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
        app
    }

    fn press(app: &mut App, code: KeyCode) {
        app.handle_key_event(KeyEvent::new(code, KeyModifiers::NONE))
            .unwrap();
    }

    #[test]
    fn f1_toggles_navigable_help_surface() {
        let mut app = test_app("fn main() {}");
        press(&mut app, KeyCode::F(1));
        assert!(app.active_document().help_popup.is_some());
        press(&mut app, KeyCode::Char('j'));
        assert!(
            app.active_document()
                .help_popup
                .as_ref()
                .unwrap()
                .view
                .cursor
                .index
                > 0
        );
        press(&mut app, KeyCode::Esc);
        assert!(app.active_document().help_popup.is_none());
        press(&mut app, KeyCode::F(1));
        assert!(app.active_document().help_popup.is_some());
        press(&mut app, KeyCode::F(1));
        assert!(app.active_document().help_popup.is_none());
    }

    #[test]
    fn f2_focuses_completion_docs_and_routes_motions_to_doc_view() {
        let mut app = test_app("fn main() {}");
        app.active_document_mut().mode = Mode::Insert;
        app.active_file_mut().completion = CompletionUiState::Open(Box::new(CompletionState {
            all_items: vec![CompletionItem {
                label: "println!".to_string(),
                documentation: Some(Documentation::String(
                    "first line\nsecond line\nthird line".to_string(),
                )),
                ..Default::default()
            }],
            filtered_indices: vec![0],
            lowercase_filter_keys: Vec::new(),
            is_incomplete: false,
            selected: 0,
            scroll_offset: 0,
            triggered_by_char: false,
            doc_view: BufferView::new(20, 3, true),
            doc_focused: false,
            doc_keymap: NormalKeyParser::default(),
            pending_resolve_idx: None,
            resolved_indices: HashSet::new(),
        }));

        press(&mut app, KeyCode::F(2));
        {
            let CompletionUiState::Open(ref state) = app.active_file().completion else {
                panic!("completion should stay open");
            };
            assert!(state.doc_focused);
        }
        press(&mut app, KeyCode::Char('G'));
        {
            let CompletionUiState::Open(ref state) = app.active_file().completion else {
                panic!("completion should stay open");
            };
            assert!(state.doc_view.cursor.index > 0);
            assert!(state.doc_focused);
        }
        press(&mut app, KeyCode::Esc);
        {
            let CompletionUiState::Open(ref state) = app.active_file().completion else {
                panic!("Esc in focused docs should return focus, not close completion");
            };
            assert!(!state.doc_focused);
        }
        press(&mut app, KeyCode::F(2));
        press(&mut app, KeyCode::Char('x'));
        let mut text = String::new();
        app.active_buffer().tree().get_text(&mut text);
        assert!(
            text.contains('x'),
            "unhandled docs key should fall back to insert"
        );
        if let CompletionUiState::Open(ref state) = app.active_file().completion {
            assert!(!state.doc_focused);
        }
    }

    #[test]
    fn moving_to_normal_mode_autosaves_dirty_file_only_when_appropriate() {
        let dir = std::env::temp_dir().join(format!(
            "tuixt-autosave-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("note.txt");
        std::fs::write(&file_path, "hello\n").unwrap();

        let (lsp_tx, lsp_rx) = mpsc::channel();
        let (_ui_tx, ui_rx) = mpsc::channel();
        let mut app = App::new(
            "hello\n",
            80,
            24,
            false,
            None,
            file_path.to_string_lossy().to_string(),
            None,
            None,
            ui_rx,
        );
        app.to_lsp_tx = Some(lsp_tx);
        app.active_file_mut().document_opened = true;
        app.active_file_mut().document_uri =
            Some(crate::rust_ide_features_setup::path_to_uri(&file_path).unwrap());
        app.compute_line_starts_with_no_wrap();

        // Clean buffer exiting insert mode does not set Saved status or send didSave.
        app.active_document_mut().mode = Mode::Insert;
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.active_document().mode, Mode::Normal));
        assert!(app.active_file().lsp_status_message.is_none());
        assert!(lsp_rx.try_recv().is_err());

        // Dirty buffer exiting insert mode autosaves, clears dirty flag, and sends didSave.
        app.active_document_mut().mode = Mode::Insert;
        press(&mut app, KeyCode::Char('!'));
        assert!(app.active_buffer().is_dirty());
        while lsp_rx.try_recv().is_ok() {}
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.active_document().mode, Mode::Normal));
        assert!(!app.active_buffer().is_dirty());
        assert_eq!(std::fs::read_to_string(&file_path).unwrap(), "!hello\n");
        assert_eq!(
            app.active_file()
                .lsp_status_message
                .as_ref()
                .map(|(m, _)| m.as_str()),
            Some("Saved")
        );
        let mut saw_did_save = false;
        while let Ok(msg) = lsp_rx.try_recv() {
            if matches!(
                msg,
                ToLspMessage::Notification(n) if n.method == "textDocument/didSave"
            ) {
                saw_did_save = true;
            }
        }
        assert!(saw_did_save, "expected textDocument/didSave notification");

        // Cancelling quit (Exiting -> Normal) does NOT autosave.
        app.active_document_mut().mode = Mode::Insert;
        press(&mut app, KeyCode::Char('?'));
        assert!(app.active_buffer().is_dirty());
        app.active_document_mut().mode = Mode::Exiting;
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.active_document().mode, Mode::Normal));
        assert!(app.active_buffer().is_dirty());
        assert_eq!(std::fs::read_to_string(&file_path).unwrap(), "!hello\n");

        // Exiting visual mode after deleting selection autosaves.
        press(&mut app, KeyCode::Char('v'));
        press(&mut app, KeyCode::Char('d'));
        assert!(matches!(app.active_document().mode, Mode::Normal));
        assert!(!app.active_buffer().is_dirty());
        assert_eq!(std::fs::read_to_string(&file_path).unwrap(), "?hello\n");

        // Existing status message is preserved on autosave.
        app.active_document_mut().mode = Mode::Visual;
        app.active_buffer_mut().mark_dirty();
        app.set_lsp_status("Applied: Fix", MessageType::Info);
        app.enter_normal_mode();
        assert!(!app.active_buffer().is_dirty());
        assert_eq!(
            app.active_file()
                .lsp_status_message
                .as_ref()
                .map(|(m, _)| m.as_str()),
            Some("Applied: Fix")
        );

        // Save failure keeps dirty flag and surfaces error message.
        let bad_path = dir.join("missing-dir").join("file.txt");
        app.active_file_mut().file_path = bad_path.to_string_lossy().to_string();
        app.active_file_mut().lsp_status_message = None;
        app.active_buffer_mut().mark_dirty();
        app.enter_normal_mode();
        assert!(app.active_buffer().is_dirty());
        assert!(matches!(
            app.active_file().lsp_status_message,
            Some((ref msg, MessageType::Error)) if msg.starts_with("Save failed:")
        ));

        // Unnamed buffer does not error on exiting insert mode.
        app.active_file_mut().file_path.clear();
        app.active_file_mut().lsp_status_message = None;
        app.active_document_mut().mode = Mode::Insert;
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.active_document().mode, Mode::Normal));
        assert!(app.active_file().lsp_status_message.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn press_mod(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
        app.handle_key_event(KeyEvent::new(code, modifiers))
            .unwrap();
    }

    fn buffer_text(app: &App) -> String {
        let mut s = String::new();
        app.active_buffer().tree().get_text(&mut s);
        s
    }

    fn temp_test_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tuixt-{prefix}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn scrolled_undo_and_redo_normalize_viewport_and_mark_dirty() {
        let content: String = (0..40).map(|i| format!("line-{i:02}-content\n")).collect();
        for wrap in [false, true] {
            let (_tx, rx) = mpsc::channel();
            let mut app = App::new(
                &content,
                20,
                8,
                wrap,
                None,
                "scrolled.txt".to_string(),
                None,
                None,
                rx,
            );
            app.refresh_content_for_current_visible_window();

            // Scroll well past the initial viewport so top_visible_line.pos_into_render_lines > 0.
            for _ in 0..25 {
                app.move_down();
            }
            assert!(
                app.active_viewport().top_visible_line.pos_into_render_lines > 0,
                "expected scrolled viewport with non-zero pos_into_render_lines (wrap={wrap})"
            );
            let pre_edit_cursor = app.active_view().cursor.index;
            let pre_edit_line = app.current_hard_line();

            // Perform an edit while scrolled down.
            app.insert(pre_edit_cursor, "EDITED_");
            let post_edit_cursor = app.active_view().cursor.index;
            assert!(buffer_text(&app).contains("EDITED_"));

            // Simulate saved state so we can prove undo() marks the buffer dirty.
            app.active_buffer_mut().mark_clean();
            assert!(!app.active_buffer().is_dirty());

            press(&mut app, KeyCode::Char('u'));
            assert!(
                app.active_buffer().is_dirty(),
                "undo must mark buffer dirty (wrap={wrap})"
            );
            assert_eq!(app.active_view().cursor.index, pre_edit_cursor);
            assert_eq!(app.current_hard_line(), pre_edit_line);
            assert_eq!(buffer_text(&app), content);
            assert!(
                app.active_viewport().top_visible_line.pos_into_render_lines
                    + app.active_viewport().row_number
                    < app.active_viewport().render_lines.len()
            );

            // Simulate saved state again so we can prove redo() marks the buffer dirty.
            app.active_buffer_mut().mark_clean();
            assert!(!app.active_buffer().is_dirty());

            press_mod(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
            assert!(
                app.active_buffer().is_dirty(),
                "redo must mark buffer dirty (wrap={wrap})"
            );
            assert_eq!(app.active_view().cursor.index, post_edit_cursor);
            assert!(buffer_text(&app).contains("EDITED_"));
            assert!(
                app.active_viewport().top_visible_line.pos_into_render_lines
                    + app.active_viewport().row_number
                    < app.active_viewport().render_lines.len()
            );
            // Calling get_display_content must not panic after scrolled undo/redo.
            assert!(!app.get_display_content().is_empty());
        }
    }

    #[test]
    fn delete_before_top_visible_line_and_before_buffer_start_keeps_viewport_consistent() {
        let content: String = (0..30)
            .map(|i| format!("line-{i:02}-abcdefghijklmno\n"))
            .collect();
        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            &content,
            12,
            6,
            true,
            None,
            "del_scroll.txt".to_string(),
            None,
            None,
            rx,
        );
        app.refresh_content_for_current_visible_window();

        // Scroll down while buffer_start_index remains 0, so
        // buffer_start_index < top_visible_line.hard_line_info.start_idx_in_global_buf.
        for _ in 0..20 {
            app.move_down();
        }
        let top_start = app
            .active_viewport()
            .top_visible_line
            .hard_line_info
            .start_idx_in_global_buf;
        assert!(top_start > app.active_viewport().buffer_start_index);

        // Branch 1: buffer_start_index <= offset < top_visible_line.hard_line_info.start_idx_in_global_buf.
        let del_offset = app.active_buffer().tree().get_start_offset_of_a_line(1) + 5;
        assert!(del_offset >= app.active_viewport().buffer_start_index);
        assert!(del_offset < top_start);
        app.delete(del_offset, 10);
        assert_eq!(app.active_view().cursor.index, del_offset);
        assert!(
            app.active_viewport().top_visible_line.pos_into_render_lines
                + app.active_viewport().row_number
                < app.active_viewport().render_lines.len()
        );
        assert!(!app.get_display_content().is_empty());

        // Branch 2: offset < buffer_start_index (jump far down so buffer_start_index > 0).
        app.jump_to_document_line(20);
        assert!(app.active_viewport().buffer_start_index > 0);
        let earlier_offset = app.active_buffer().tree().get_start_offset_of_a_line(2) + 8;
        assert!(earlier_offset < app.active_viewport().buffer_start_index);
        app.delete(earlier_offset, 6);
        assert_eq!(app.active_view().cursor.index, earlier_offset);
        assert!(
            app.active_viewport().top_visible_line.pos_into_render_lines
                + app.active_viewport().row_number
                < app.active_viewport().render_lines.len()
        );
        assert!(!app.get_display_content().is_empty());
    }

    #[test]
    fn multi_tab_dirty_quit_save_all_discard_and_cancel() {
        let dir = temp_test_dir("multi-tab-quit");
        let file0 = dir.join("tab0.txt");
        let file1 = dir.join("tab1.txt");
        std::fs::write(&file0, "tab0 original\n").unwrap();
        std::fs::write(&file1, "tab1 original\n").unwrap();

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            "tab0 original\n",
            80,
            24,
            false,
            None,
            file0.to_string_lossy().to_string(),
            None,
            None,
            rx,
        );
        app.compute_line_starts_with_no_wrap();
        app.open_file_in_tab(&file1.to_string_lossy(), OpenMode::ExistingOnly)
            .unwrap();
        assert_eq!(app.active_document, 1);

        // Make Tab 0 dirty while Tab 1 (active) stays clean.
        app.switch_tab(0);
        app.insert(0, "DIRTY ");
        assert!(app.active_buffer().is_dirty());
        app.switch_tab(1);
        assert!(!app.active_buffer().is_dirty());
        assert_eq!(app.dirty_tab_count(), 1);

        // Pressing `q` on clean Tab 1 must enter Mode::Exiting because Tab 0 is dirty.
        press(&mut app, KeyCode::Char('q'));
        assert!(!app.exit);
        assert!(matches!(app.active_document().mode, Mode::Exiting));

        // Pressing `Esc` cancels exit and preserves dirty Tab 0.
        press(&mut app, KeyCode::Esc);
        assert!(!app.exit);
        assert!(matches!(app.active_document().mode, Mode::Normal));
        assert_eq!(app.dirty_tab_count(), 1);
        assert_eq!(std::fs::read_to_string(&file0).unwrap(), "tab0 original\n");

        // Pressing `q` then `y` saves all dirty tabs, preserves active tab, and exits.
        press(&mut app, KeyCode::Char('q'));
        assert!(matches!(app.active_document().mode, Mode::Exiting));
        press(&mut app, KeyCode::Char('y'));
        assert!(app.exit);
        assert_eq!(app.active_document, 1);
        assert_eq!(app.dirty_tab_count(), 0);
        assert_eq!(
            std::fs::read_to_string(&file0).unwrap(),
            "DIRTY tab0 original\n"
        );

        // Reset exit flag, dirty Tab 0 again, and verify `q` -> `n` discards all and exits.
        app.exit = false;
        app.active_document_mut().mode = Mode::Normal;
        app.switch_tab(0);
        app.insert(0, "UNSAVED ");
        app.switch_tab(1);
        assert_eq!(app.dirty_tab_count(), 1);
        press(&mut app, KeyCode::Char('q'));
        assert!(matches!(app.active_document().mode, Mode::Exiting));
        press(&mut app, KeyCode::Char('n'));
        assert!(app.exit);
        assert_eq!(
            std::fs::read_to_string(&file0).unwrap(),
            "DIRTY tab0 original\n"
        );

        // Unnamed dirty Tab 0 causes `q` -> `Enter` to fail save, switch to Tab 0, and NOT exit.
        app.exit = false;
        app.active_document_mut().mode = Mode::Normal;
        app.documents[0].file.file_path.clear();
        app.switch_tab(1);
        press(&mut app, KeyCode::Char('q'));
        assert!(matches!(app.active_document().mode, Mode::Exiting));
        press(&mut app, KeyCode::Enter);
        assert!(!app.exit);
        assert_eq!(app.active_document, 0);
        assert!(matches!(app.active_document().mode, Mode::Normal));
        assert!(matches!(app.documents[1].mode, Mode::Normal));
        assert!(matches!(
            app.active_file().lsp_status_message,
            Some((ref msg, MessageType::Error)) if msg.starts_with("Save failed:")
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_file_preserves_unix_permissions_and_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = temp_test_dir("save-perms-symlink");
        let secret = dir.join("secret.key");
        let script = dir.join("run.sh");
        let real_dir = dir.join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        let target_file = real_dir.join("target.txt");
        let link_file = dir.join("link.txt");

        std::fs::write(&secret, "old secret\n").unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();

        std::fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        std::fs::write(&target_file, "via target\n").unwrap();
        std::fs::set_permissions(&target_file, std::fs::Permissions::from_mode(0o640)).unwrap();
        symlink(&target_file, &link_file).unwrap();

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            "old secret\n",
            80,
            24,
            false,
            None,
            secret.to_string_lossy().to_string(),
            None,
            None,
            rx,
        );
        app.compute_line_starts_with_no_wrap();
        app.insert(0, "new ");
        app.save_file().unwrap();
        assert_eq!(
            std::fs::read_to_string(&secret).unwrap(),
            "new old secret\n"
        );
        assert_eq!(
            std::fs::metadata(&secret).unwrap().permissions().mode() & 0o777,
            0o600
        );

        app.open_file_in_tab(&script.to_string_lossy(), OpenMode::ExistingOnly)
            .unwrap();
        app.insert(0, "# updated\n");
        app.save_file().unwrap();
        assert_eq!(
            std::fs::metadata(&script).unwrap().permissions().mode() & 0o777,
            0o755
        );

        app.open_file_in_tab(&link_file.to_string_lossy(), OpenMode::ExistingOnly)
            .unwrap();
        app.insert(0, "edited ");
        app.save_file().unwrap();
        assert!(
            std::fs::symlink_metadata(&link_file)
                .unwrap()
                .file_type()
                .is_symlink(),
            "save_file must preserve symlinks instead of replacing them with regular files"
        );
        assert_eq!(
            std::fs::read_to_string(&target_file).unwrap(),
            "edited via target\n"
        );
        assert_eq!(
            std::fs::metadata(&target_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o640
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reparse_syntax_tree_fallback_forces_fresh_parse_without_stale_ast() {
        let (parser, query, styles) =
            crate::rust_ide_features_setup::syntax_highlighting_setup_for_language("rust")
                .expect("rust syntax setup");
        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            "fn alpha() {\n    let x = 1;\n}\n",
            80,
            24,
            false,
            Some(parser),
            "grow.rs".to_string(),
            Some(query),
            Some(styles),
            rx,
        );
        app.compute_line_starts_with_no_wrap();
        assert_eq!(app.active_file().syntax_window, SyntaxWindow::FullDocument);

        // Grow the file past FULL_SYNTAX_PARSE_LIMIT in a single edit.
        let mut big_chunk = String::new();
        while big_chunk.len() <= file_state::FULL_SYNTAX_PARSE_LIMIT {
            big_chunk.push_str("fn filler() { let count = 42; }\n");
        }
        let end = app.active_buffer().tree().get_tree_len();
        app.insert(end, &big_chunk);

        // Fallback must invalidate the window rather than reuse un-edited old_tree.
        assert_eq!(app.active_file().syntax_window, SyntaxWindow::Invalidated);
        assert!(app.active_file().syntax_dirty);

        // Jump back to line 0 and verify next viewport refresh performs a fresh parse
        // (`old_tree = None`) with valid highlights.
        app.jump_to_document_line(0);
        app.ensure_syntax_window_for_viewport();
        assert!(!app.active_file().syntax_dirty);
        let SyntaxWindow::Window {
            start: w_start,
            end: w_end,
        } = app.active_file().syntax_window
        else {
            panic!("expected syntax window after reparsing large file");
        };
        assert!(w_end > w_start);
        assert!(
            !app.active_file()
                .syntax_tree
                .as_ref()
                .unwrap()
                .root_node()
                .has_error(),
            "freshly parsed syntax tree after growth fallback should have no parse errors"
        );
        let lines = app.get_display_content();
        let expected_kw = style_for_capture("keyword");
        assert!(lines[0].spans.iter().any(|span| {
            span.content.as_ref() == "fn"
                && span.style.fg == expected_kw.fg
                && span.style.add_modifier == expected_kw.add_modifier
        }));

        // Now edit completely outside the current syntax_window and verify fallback invalidates again.
        let far_offset = app.active_buffer().tree().get_tree_len();
        assert!(far_offset > w_end);
        app.insert(far_offset, "fn tail_fn() -> usize { 99 }\n");
        assert_eq!(app.active_file().syntax_window, SyntaxWindow::Invalidated);
        assert!(app.active_file().syntax_dirty);

        let last_line = app
            .active_buffer()
            .tree()
            .get_line_feed_count()
            .saturating_sub(1);
        app.jump_to_document_line(last_line);
        app.ensure_syntax_window_for_viewport();
        assert!(!app.active_file().syntax_dirty);
        assert!(
            !app.active_file()
                .syntax_tree
                .as_ref()
                .unwrap()
                .root_node()
                .has_error(),
            "freshly parsed syntax tree after out-of-window edit should have no parse errors"
        );
        let tail_lines = app.get_display_content();
        assert!(tail_lines[0].spans.iter().any(|span| {
            span.content.as_ref() == "fn"
                && span.style.fg == expected_kw.fg
                && span.style.add_modifier == expected_kw.add_modifier
        }));
    }

    #[test]
    fn normal_mode_find_targets_and_counted_gg_do_not_leak_keymap_state() {
        let mut content = String::from("abc g def K ghi\n");
        for i in 2..=12 {
            use std::fmt::Write as _;
            let _ = writeln!(content, "line {i}");
        }
        let mut app = test_app(&content);

        // `f ` must find the space (col 3), not enter PendingOperator::Leader.
        press(&mut app, KeyCode::Char('f'));
        press(&mut app, KeyCode::Char(' '));
        assert!(app.active_document().pending_operator.is_none());
        assert_eq!(app.active_view().cursor.index, 3);

        // `fg` must find `'g'` (col 4), not enter PendingOperator::Goto.
        press(&mut app, KeyCode::Char('f'));
        press(&mut app, KeyCode::Char('g'));
        assert!(app.active_document().pending_operator.is_none());
        assert_eq!(app.active_view().cursor.index, 4);

        // `fK` must find `'K'` (col 10), not trigger hover.
        press(&mut app, KeyCode::Char('f'));
        press(&mut app, KeyCode::Char('K'));
        assert!(app.active_document().pending_operator.is_none());
        assert_eq!(app.active_view().cursor.index, 10);

        // `Ctrl+g` and `Alt+g` must NOT enter PendingOperator::Goto.
        press_mod(&mut app, KeyCode::Char('g'), KeyModifiers::CONTROL);
        assert!(app.active_document().pending_operator.is_none());
        press_mod(&mut app, KeyCode::Char('g'), KeyModifiers::ALT);
        assert!(app.active_document().pending_operator.is_none());

        // `5gg` jumps to 1-based line 5 (0-based line 4) and consumes the count.
        press(&mut app, KeyCode::Char('5'));
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.current_hard_line(), 4);

        // Subsequent `j` must move by 1 line (not 5!).
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.current_hard_line(), 5);

        // Unhandled `gx` clears pending_g so a later `gg` works cleanly.
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('x'));
        assert!(app.active_document().pending_operator.is_none());
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.current_hard_line(), 0);
    }

    #[test]
    fn visual_ctrl_r_and_change_clear_visual_anchor_safely() {
        let mut app = test_app("héllo world\n");
        app.active_file_mut().file_path.clear();
        // Create a redo entry that replaces ASCII with multibyte text.
        app.insert(0, "🦀");
        app.undo();
        assert!(!app.active_file().redo_states.is_empty());

        // Enter Visual mode, move cursor, then press Ctrl+r followed by `o`.
        press(&mut app, KeyCode::Char('v'));
        press(&mut app, KeyCode::Char('l'));
        assert!(app.active_view().visual_anchor.is_some());
        press_mod(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert!(matches!(app.active_document().mode, Mode::Normal));
        assert!(app.active_view().visual_anchor.is_none());
        // Pressing `o` after Ctrl+r must not panic on a stale/mid-UTF-8 visual_anchor.
        press(&mut app, KeyCode::Char('o'));
        assert!(matches!(app.active_document().mode, Mode::Insert));

        // Return to Normal, enter Visual mode, and press `c` -> clears visual_anchor.
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('v'));
        press(&mut app, KeyCode::Char('l'));
        assert!(app.active_view().visual_anchor.is_some());
        press(&mut app, KeyCode::Char('c'));
        assert!(matches!(app.active_document().mode, Mode::Insert));
        assert!(app.active_view().visual_anchor.is_none());
    }

    #[test]
    fn insert_ctrl_alt_guards_right_key_and_visual_grapheme_selection() {
        // 1. Ctrl+c and Alt+x in Insert mode must not insert literal characters.
        let mut app = test_app("abc");
        app.active_document_mut().mode = Mode::Insert;
        press_mod(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        press_mod(&mut app, KeyCode::Char('x'), KeyModifiers::ALT);
        assert_eq!(buffer_text(&app), "abc");

        // 2. KeyCode::Right in Insert mode closes completion popup.
        app.active_file_mut().completion = CompletionUiState::Open(Box::new(CompletionState {
            all_items: vec![CompletionItem {
                label: "alpha".to_string(),
                ..Default::default()
            }],
            filtered_indices: vec![0],
            lowercase_filter_keys: Vec::new(),
            is_incomplete: false,
            selected: 0,
            scroll_offset: 0,
            triggered_by_char: false,
            doc_view: BufferView::default(),
            doc_focused: false,
            doc_keymap: NormalKeyParser::default(),
            pending_resolve_idx: None,
            resolved_indices: HashSet::new(),
        }));
        press(&mut app, KeyCode::Right);
        assert!(matches!(
            app.active_file().completion,
            CompletionUiState::Closed
        ));

        // 3. KeyCode::Right across a lone `\r` at EOF never advances past tree_len or panics.
        let mut cr_app = test_app("a\n\r");
        cr_app.active_document_mut().mode = Mode::Insert;
        let tree_len = cr_app.active_buffer().tree().get_tree_len();
        for _ in 0..6 {
            press(&mut cr_app, KeyCode::Right);
            assert!(cr_app.active_view().cursor.index <= tree_len);
        }
        assert_eq!(cr_app.active_view().cursor.index, tree_len);

        // 4. visual_selection_range keeps multi-codepoint graphemes ("e\u{0301}") and `\r\n` intact.
        let mut combining = test_app("e\u{0301}x");
        combining.enter_visual_mode();
        assert_eq!(
            combining.visual_selection_range(),
            Some(0.."e\u{0301}".len())
        );

        let mut zwj = test_app("👨‍👩‍👧‍👦z");
        zwj.enter_visual_mode();
        assert_eq!(zwj.visual_selection_range(), Some(0.."👨‍👩‍👧‍👦".len()));

        let mut crlf = test_app("a\r\nb");
        crlf.active_view_mut().cursor.index = 1;
        crlf.enter_visual_mode();
        assert_eq!(crlf.visual_selection_range(), Some(1..3));
    }

    #[test]
    fn insert_left_right_handles_zero_width_chars_without_panic_or_utf8_split() {
        for content in ["\tfoo", "\u{feff}foo", "\u{200b}foo", "\t\nbar"] {
            let mut app = test_app(content);
            app.active_document_mut().mode = Mode::Insert;
            let text_len = content.len();

            for _ in 0..10 {
                press(&mut app, KeyCode::Right);
                let idx = app.active_view().cursor.index;
                assert!(idx <= text_len, "cursor out of range for {content:?}");
                assert!(
                    content.is_char_boundary(idx),
                    "cursor split UTF-8 at {idx} for {content:?}"
                );
                let expected_line = app.active_buffer().tree().get_line_and_offset_at(idx).0;
                assert_eq!(
                    app.current_hard_line(),
                    expected_line,
                    "row desynced moving right in {content:?}"
                );
            }
            assert_eq!(app.active_view().cursor.index, text_len);

            for _ in 0..10 {
                press(&mut app, KeyCode::Left);
                let idx = app.active_view().cursor.index;
                assert!(
                    content.is_char_boundary(idx),
                    "cursor split UTF-8 at {idx} for {content:?}"
                );
                let expected_line = app.active_buffer().tree().get_line_and_offset_at(idx).0;
                assert_eq!(
                    app.current_hard_line(),
                    expected_line,
                    "row desynced moving left in {content:?}"
                );
            }
            assert_eq!(app.active_view().cursor.index, 0);
        }

        // Regression: pressing Left immediately after moving past leading `\t` must not underflow.
        let mut tab_app = test_app("\tfoo");
        tab_app.active_document_mut().mode = Mode::Insert;
        press(&mut tab_app, KeyCode::Right);
        assert_eq!(tab_app.active_view().cursor.index, 1);
        assert_eq!(tab_app.active_viewport().row_number, 0);
        press(&mut tab_app, KeyCode::Left);
        assert_eq!(tab_app.active_view().cursor.index, 0);
        assert_eq!(tab_app.active_viewport().row_number, 0);

        // Regression: pressing Right at `\t\n` steps past `\t` before crossing `\n`.
        let mut tab_nl = test_app("\t\n");
        tab_nl.active_document_mut().mode = Mode::Insert;
        press(&mut tab_nl, KeyCode::Right);
        assert_eq!(tab_nl.active_view().cursor.index, 1);
        assert_eq!(tab_nl.current_hard_line(), 0);
        press(&mut tab_nl, KeyCode::Right);
        assert_eq!(tab_nl.active_view().cursor.index, 2);
        assert_eq!(tab_nl.current_hard_line(), 1);
    }

    #[test]
    fn ctrl_and_alt_modifiers_do_not_trigger_plain_char_bindings() {
        // Ctrl+c in Visual mode must NOT delete the selection or yank/change it.
        let mut visual_app = test_app("hello world");
        press(&mut visual_app, KeyCode::Char('v'));
        press(&mut visual_app, KeyCode::Char('l'));
        press_mod(&mut visual_app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(buffer_text(&visual_app), "hello world");
        assert!(matches!(visual_app.active_document().mode, Mode::Visual));

        // Ctrl+q and Alt+q in Normal mode must NOT quit.
        let mut normal_app = test_app("hello");
        press_mod(&mut normal_app, KeyCode::Char('q'), KeyModifiers::CONTROL);
        assert!(!normal_app.exit);
        press_mod(&mut normal_app, KeyCode::Char('q'), KeyModifiers::ALT);
        assert!(!normal_app.exit);
        assert!(matches!(normal_app.active_document().mode, Mode::Normal));

        // Plain `q` on clean buffer still quits.
        press(&mut normal_app, KeyCode::Char('q'));
        assert!(normal_app.exit);
    }

    #[test]
    fn normal_undo_and_redo_clamp_cursor_off_newline() {
        let mut app = test_app("ab\ncd");
        // Insert at end of line 0 (byte offset 2, right before '\n').
        app.active_view_mut().cursor.index = 2;
        app.insert(2, "XYZ");
        assert_eq!(buffer_text(&app), "abXYZ\ncd");
        assert_eq!(app.active_view().cursor.index, 5);

        // Undo restores cursor to byte 2 ('\n'), so Normal-mode undo must clamp it onto 'b' (byte 1).
        press(&mut app, KeyCode::Char('u'));
        assert_eq!(buffer_text(&app), "ab\ncd");
        assert_eq!(app.active_view().cursor.index, 1);

        // Redo restores cursor to byte 5 ('\n'), so Normal-mode Ctrl+r must clamp it onto 'Z' (byte 4).
        press_mod(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert_eq!(buffer_text(&app), "abXYZ\ncd");
        assert_eq!(app.active_view().cursor.index, 4);
    }
}
