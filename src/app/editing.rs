use std::{io, ops::Range, path::Path};

use gen_lsp_types::{CompletionItemTextEdit, CompletionTriggerKind};

use super::{input::has_ctrl_or_alt, *};
use crate::{buffer::BufferId, piece_tree::PieceTree, text::SearchDirection};

/// Maximum visible rows in completion and code-action popups.
pub(super) const POPUP_MAX_VISIBLE: usize = 10;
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

fn search_direction_from_forward(forward: bool) -> SearchDirection {
    if forward {
        SearchDirection::Forward
    } else {
        SearchDirection::Backward
    }
}

pub(super) fn clamp_popup_scroll(selected: usize, scroll_offset: &mut usize, max_visible: usize) {
    if selected < *scroll_offset {
        *scroll_offset = selected;
    } else if selected >= scroll_offset.saturating_add(max_visible) {
        *scroll_offset = selected.saturating_sub(max_visible.saturating_sub(1));
    }
}

const fn matching_pair_str(ch: char) -> Option<&'static str> {
    match ch {
        '(' => Some("()"),
        '[' => Some("[]"),
        '{' => Some("{}"),
        '"' => Some("\"\""),
        _ => None,
    }
}

fn is_jump_motion(motion: Motion) -> bool {
    matches!(
        motion,
        Motion::DocumentStart(_)
            | Motion::DocumentEnd(_)
            | Motion::ParagraphForward
            | Motion::ParagraphBackward
    )
}

fn resolve_jump_offset(tree: &PieceTree, line: usize, byte_col: usize) -> usize {
    if tree.get_tree_len() == 0 {
        return 0;
    }
    let clamped_line = line.min(tree.get_line_feed_count());
    let line_start = tree.get_start_offset_of_a_line(clamped_line);
    let mut line_text = String::new();
    tree.get_line_text(clamped_line, &mut line_text);
    let content = line_text.trim_end_matches(['\r', '\n']);
    if content.is_empty() {
        return line_start;
    }
    if byte_col >= content.len() {
        line_start
            + content
                .graphemes(true)
                .next_back()
                .map_or(0, |g| content.len() - g.len())
    } else {
        line_start + content.floor_char_boundary(byte_col)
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

impl App {
    pub(super) fn current_line_byte_range(&self) -> Range<usize> {
        let line_no = self.active_document().current_hard_line();
        let line_start = self
            .active_document()
            .tree()
            .get_start_offset_of_a_line(line_no);
        let total_lines = self.active_document().tree().get_line_feed_count() + 1;
        let line_end = if line_no + 1 < total_lines {
            self.active_document()
                .tree()
                .get_start_offset_of_a_line(line_no + 1)
        } else {
            self.active_document().tree().get_tree_len()
        };
        line_start..line_end
    }

    pub(super) fn yank_current_line(&mut self) {
        let range = self.current_line_byte_range();
        let mut yanked = String::with_capacity(range.len().saturating_add(1));
        if !range.is_empty() {
            self.active_document()
                .tree()
                .get_sub_text(&mut yanked, range.start, range.len());
        }
        if !yanked.ends_with('\n') {
            yanked.push('\n');
        }
        self.active_document_mut().yank_buffer = yanked;
        self.active_document_mut().yank_is_linewise = true;
    }

    pub(super) fn delete_current_line(&mut self) {
        let line_no = self.active_document().current_hard_line();
        let total_lines = self.active_document().tree().get_line_feed_count() + 1;
        let line_range = self.current_line_byte_range();
        let mut yanked = String::with_capacity(line_range.len().saturating_add(1));
        if !line_range.is_empty() {
            self.active_document().tree().get_sub_text(
                &mut yanked,
                line_range.start,
                line_range.len(),
            );
        }
        if !yanked.ends_with('\n') {
            yanked.push('\n');
        }
        self.active_document_mut().yank_buffer = yanked;
        self.active_document_mut().yank_is_linewise = true;

        let mut delete_range = line_range;
        if line_no + 1 == total_lines && line_no > 0 {
            delete_range.start = delete_range.start.saturating_sub(1);
            if delete_range.start > 0
                && self
                    .active_document()
                    .tree()
                    .get_bytes_starting_at(delete_range.start - 1)
                    .first()
                    == Some(&b'\r')
            {
                delete_range.start -= 1;
            }
        }
        if !delete_range.is_empty() {
            self.delete(delete_range.start, delete_range.len());
            self.fix_normal_cursor_after_mutation();
        }
    }

    pub(super) fn fix_normal_cursor_after_mutation(&mut self) {
        let doc = self.active_document_mut();
        let (viewport, tree) = doc.viewport_and_tree_mut();
        viewport.clamp_normal_cursor(tree);
    }

    pub(super) fn paste_yank(&mut self) {
        if self.active_document().yank_buffer.is_empty() {
            return;
        }
        let yanked = std::mem::take(&mut self.active_document_mut().yank_buffer);
        if self.active_document().yank_is_linewise {
            let line_range = self.current_line_byte_range();
            let line_no = self.active_document().current_hard_line();
            let total_lines = self.active_document().tree().get_line_feed_count() + 1;
            let target_cursor = if line_no + 1 < total_lines {
                self.insert(line_range.end, &yanked);
                line_range.end
            } else {
                let payload = format!("\n{}", yanked.trim_end_matches('\n'));
                self.insert(line_range.end, &payload);
                line_range.end.saturating_add(1)
            };
            self.active_document_mut().yank_buffer = yanked;
            let target_cursor = target_cursor.min(self.active_document().tree().get_tree_len());
            self.jump_to_byte_offset(target_cursor);
        } else {
            let cursor = self.active_viewport().cursor_index();
            let at_line_ending = self
                .active_document()
                .tree()
                .get_bytes_starting_at(cursor)
                .first()
                .is_some_and(|&b| b == b'\n' || b == b'\r');
            let insert_offset = if at_line_ending {
                cursor
            } else {
                let doc = self.active_document();
                doc.viewport
                    .grapheme_at_cursor_metrics(doc.tree())
                    .map(|(len, _)| cursor.saturating_add(len).min(doc.tree().get_tree_len()))
                    .unwrap_or(cursor)
            };
            self.insert(insert_offset, &yanked);
            self.active_document_mut().yank_buffer = yanked;
            self.fix_normal_cursor_after_mutation();
        }
    }

    pub(super) fn current_jump_entry(&self) -> JumpEntry {
        let doc = self.active_document();
        let offset = doc.viewport.cursor_index().min(doc.tree().get_tree_len());
        let (line, line_start) = doc.tree().get_line_and_offset_at(offset);
        JumpEntry {
            buffer_id: doc.id(),
            file_path: doc.file_path.clone(),
            line,
            byte_col: offset.saturating_sub(line_start),
            lsp_root_policy: doc.lsp_root_policy().clone(),
        }
    }

    pub(super) fn record_jump_origin(&mut self, entry: JumpEntry) {
        if let Some(jl) = self.jumplist_mut() {
            jl.record(entry);
        }
    }

    pub(super) fn jump_to_byte_offset_recording_origin(&mut self, target_offset: usize) {
        let before = self.active_viewport().cursor_index();
        if target_offset != before {
            let origin = self.current_jump_entry();
            self.record_jump_origin(origin);
        }
        self.jump_to_byte_offset(target_offset);
    }

    fn activate_jump_entry(&mut self, entry: &JumpEntry) -> bool {
        let open_idx = self.editor().and_then(|ws| {
            ws.documents()
                .iter()
                .position(|doc| doc.id() == entry.buffer_id)
        });
        if let Some(idx) = open_idx {
            self.switch_tab(idx);
            return true;
        }
        if entry.file_path.is_empty() {
            return false;
        }
        let identity = tabs::file_identity(&*self.fs, &entry.file_path);
        let opened = if let Some(idx) = self.find_tab_by_identity(&identity) {
            self.switch_tab(idx);
            true
        } else {
            self.open_file_in_tab_with_root_policy(
                &entry.file_path,
                OpenMode::ExistingOnly,
                entry.lsp_root_policy.clone(),
            )
            .is_ok()
        };
        if !opened {
            return false;
        }
        if let Some(ws) = self.editor_mut() {
            let active_idx = ws.active_index();
            let (docs, jumplist) = ws.documents_and_jumplist_mut();
            let doc = &docs[active_idx];
            jumplist.rebind_matching(doc.id(), doc.lsp_root_policy(), |e| {
                e.buffer_id == entry.buffer_id
            });
        }
        true
    }

    pub(super) fn step_jumplist(&mut self, direction: JumpDirection, count: usize) {
        if self.jumplist().is_none() {
            return;
        }
        let current = self.current_jump_entry();
        let Some(mut step) = self
            .jumplist_mut()
            .and_then(|jl| jl.begin_step(direction, count, current))
        else {
            return;
        };
        loop {
            let Some(entry) = self
                .jumplist()
                .and_then(|jl| jl.entry(step.target_idx()).cloned())
            else {
                if let Some(jl) = self.jumplist_mut() {
                    jl.abort_step(step);
                }
                return;
            };
            if self.activate_jump_entry(&entry) {
                let doc = self.active_document_mut();
                let (viewport, tree) = doc.viewport_and_tree_mut();
                let offset = resolve_jump_offset(tree, entry.line, entry.byte_col);
                viewport.jump_to_byte_offset(tree, offset);
                viewport.clamp_normal_cursor(tree);
                if let Some(jl) = self.jumplist_mut() {
                    jl.commit_step(step);
                }
                return;
            }
            let Some(jl) = self.jumplist_mut() else {
                return;
            };
            if !jl.discard_dead_and_advance(&mut step) {
                jl.abort_step(step);
                return;
            }
        }
    }

    pub(super) fn apply_editor_motion(&mut self, motion: Motion, count: usize) {
        let origin = is_jump_motion(motion).then(|| self.current_jump_entry());
        let before = self.active_viewport().cursor_index();
        let doc = self.active_document_mut();
        let mode = doc.cursor_mode();
        let (viewport, tree) = doc.viewport_and_tree_mut();
        viewport.apply_motion(tree, motion, count, mode);
        if let Some(origin) = origin
            && self.active_viewport().cursor_index() != before
        {
            self.record_jump_origin(origin);
        }
    }

    #[cfg(test)]
    pub(super) fn jump_to_document_line(&mut self, target_line: usize) {
        let doc = self.active_document_mut();
        let (viewport, tree) = doc.viewport_and_tree_mut();
        viewport.jump_to_document_line(tree, target_line);
    }

    pub(super) fn dirty_tab_count(&self) -> usize {
        self.editor().map_or(0, |ws| {
            ws.documents().iter().filter(|doc| doc.is_dirty()).count()
        })
    }

    pub(super) fn save_file_for_tab(&mut self, tab_idx: usize) -> io::Result<()> {
        let Some(ws) = self.editor() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid tab index",
            ));
        };
        let is_active = tab_idx == ws.active_index();
        let Some(doc) = ws.documents().get(tab_idx) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid tab index",
            ));
        };
        if doc.file_path.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no file path specified",
            ));
        }
        let file_path = doc.file_path.clone();
        let doc_open_uri = doc.lsp.as_open().map(|open| open.uri().clone());

        let content = {
            let tree = doc.tree();
            let mut content = String::with_capacity(tree.get_tree_len());
            tree.get_text(&mut content);
            content
        };

        self.fs.write_atomic(Path::new(&file_path), &content)?;

        if let Some(ws) = self.editor_mut()
            && let Some(doc) = ws.documents_mut().get_mut(tab_idx)
        {
            doc.mark_clean();
        }
        if is_active {
            self.lsp_did_save(content);
        } else if let Some(ref uri) = doc_open_uri {
            self.lsp_did_save_document(uri, content);
        }
        Ok(())
    }

    /// Saves the active document to disk.
    ///
    /// # Errors
    ///
    /// Returns an error if there is no active document, if no file path is
    /// specified, or if atomically writing the file fails.
    pub fn save_file(&mut self) -> io::Result<()> {
        let Some(active) = self.editor().map(EditorWorkspace::active_index) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no active document",
            ));
        };
        self.save_file_for_tab(active)
    }

    pub(super) fn save_all_dirty_tabs(&mut self) -> io::Result<()> {
        let Some(ws) = self.editor() else {
            return Ok(());
        };
        let dirty_indices: Vec<usize> = ws
            .documents()
            .iter()
            .enumerate()
            .filter_map(|(idx, doc)| doc.is_dirty().then_some(idx))
            .collect();
        if dirty_indices.is_empty() {
            return self.save_file();
        }
        for tab_idx in dirty_indices {
            if let Err(err) = self.save_file_for_tab(tab_idx) {
                let is_other = self.editor().is_some_and(|ws| tab_idx != ws.active_index());
                if is_other {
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
        let outcome = self.active_document_mut().completion.accept_selected();
        self.lsp.forget_pending(LspRequestKind::Completion);
        if outcome.cancel_resolve {
            self.lsp
                .cancel_unconditionally(LspRequestKind::CompletionResolve);
        } else {
            self.lsp.cancel(LspRequestKind::CompletionResolve);
        }
        let Some(item) = outcome.item else {
            return;
        };
        let main_edit = match item.text_edit {
            Some(CompletionItemTextEdit::TextEdit(edit)) => ByteEdit {
                start: self.lsp_position_to_byte_offset(edit.range.start),
                end: self.lsp_position_to_byte_offset(edit.range.end),
                new_text: edit.new_text,
            },
            Some(CompletionItemTextEdit::InsertReplaceEdit(edit)) => ByteEdit {
                start: self.lsp_position_to_byte_offset(edit.replace.start),
                end: self.lsp_position_to_byte_offset(edit.replace.end),
                new_text: edit.new_text,
            },
            None => {
                let insert_str = item.insert_text.unwrap_or(item.label);
                let prefix_len = self.identifier_prefix_at_cursor().len();
                let cursor = self.active_viewport().cursor_index();
                let start = cursor.saturating_sub(prefix_len);
                ByteEdit {
                    start,
                    end: cursor,
                    new_text: insert_str,
                }
            }
        };
        let mut byte_edits =
            Vec::with_capacity(1 + item.additional_text_edits.as_ref().map_or(0, Vec::len));
        byte_edits.push(main_edit);
        if let Some(additional_edits) = item.additional_text_edits {
            byte_edits.extend(self.text_edits_to_byte_edits(&additional_edits));
        }
        self.apply_byte_edits(byte_edits, CursorPlacement::TrackByteOffset);
    }
    fn open_help_popup(&mut self) {
        let text = crate::render::decorations::help_read_only_text();
        let width = crate::render::max_line_width(&text).clamp(36, ui::HELP_MAX_INNER_WIDTH) + 2;
        let height = crate::text::TextSource::line_count(&text).clamp(4, ui::HELP_MAX_HEIGHT);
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
        let cursor = self.active_viewport().cursor_index();
        self.active_viewport_mut().set_visual_anchor(Some(cursor));
        self.active_document_mut().mode = Mode::Visual;
    }

    pub(super) fn enter_normal_mode(&mut self) {
        self.active_document_mut().mode = Mode::Normal;
        self.autosave_on_normal_mode();
    }

    pub(super) fn autosave_on_normal_mode(&mut self) {
        let should_save = self
            .editor()
            .is_some_and(|ws| ws.active().is_dirty() && !ws.active().file_path.is_empty());
        if !should_save {
            return;
        }
        match self.save_file() {
            Ok(()) => {
                if self.active_document().lsp_status_message.is_none() {
                    self.set_lsp_status("Saved", MessageType::Info);
                }
            }
            Err(err) => self.set_lsp_status(format!("Save failed: {err}"), MessageType::Error),
        }
    }

    fn clear_visual_mode(&mut self) {
        self.active_viewport_mut().clear_visual_anchor();
        self.active_document_mut().input.clear();
        self.active_document_mut().mode = Mode::Normal;
    }

    fn exit_visual_mode(&mut self) {
        self.active_viewport_mut().clear_visual_anchor();
        self.active_document_mut().input.clear();
        self.enter_normal_mode();
    }

    fn yank_visual_selection(&mut self) -> Option<Range<usize>> {
        let range = self.visual_selection_range()?;
        if range.is_empty() {
            return None;
        }
        let mut yanked = String::with_capacity(range.len());
        self.active_document()
            .tree()
            .get_sub_text(&mut yanked, range.start, range.len());
        self.active_document_mut().yank_buffer = yanked;
        self.active_document_mut().yank_is_linewise = false;
        Some(range)
    }

    pub(super) fn swap_visual_selection_ends(&mut self) {
        let Some(anchor) = self.active_viewport().visual_anchor() else {
            return;
        };
        let cursor = self.active_viewport().cursor_index();
        self.active_viewport_mut().set_visual_anchor(Some(cursor));
        self.jump_to_byte_offset(anchor);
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
        let before = self.active_viewport().cursor_index();
        let target = self
            .active_document()
            .tree()
            .find_wrapped(query, before, direction);
        if let Some(target) = target {
            self.jump_to_byte_offset_recording_origin(target);
        }
    }

    pub(super) fn handle_key_event(&mut self, key: event::KeyEvent) {
        if key.kind == event::KeyEventKind::Release {
            return;
        }
        match self.focus_target() {
            FocusTarget::CloseTabConfirm => self.handle_close_tab_confirm_key(key),
            FocusTarget::Explorer => self.handle_explorer_key(key),
            FocusTarget::InitInput | FocusTarget::InitMenu => self.handle_init_screen_key(key),
            FocusTarget::ShowMessageRequest => {
                self.lsp.handle_show_message_request_key(key);
            }
            FocusTarget::HelpPopup => self.handle_floating_pane_key(&key, FloatingPaneKind::Help),
            FocusTarget::ModeExiting => self.handle_exiting_mode_key(key),
            FocusTarget::HoverPopup => {
                let not_searching = self
                    .active_document()
                    .hover_popup
                    .as_ref()
                    .is_some_and(|pane| pane.search_prompt().is_none());
                if not_searching && input::is_hover_key(&key) {
                    self.active_document_mut().hover_popup = None;
                } else {
                    self.handle_floating_pane_key(&key, FloatingPaneKind::Hover);
                }
            }
            FocusTarget::CodeActions => {
                let ctx = if matches!(self.active_document().mode, Mode::Visual) {
                    OperatorContext::Visual
                } else {
                    OperatorContext::Normal
                };
                self.handle_code_action_key(key, ctx);
            }
            FocusTarget::EditorSearch => self.handle_editor_search_input(&key),
            FocusTarget::CompletionDocs => self.handle_completion_docs_key(key),
            FocusTarget::CompletionList => self.handle_completion_list_key(key),
            FocusTarget::Editor => match self.active_document().mode {
                Mode::Normal => self.handle_normal_mode_key(key),
                Mode::Visual => self.handle_visual_mode_key(key),
                Mode::Exiting => self.handle_exiting_mode_key(key),
                Mode::Insert => self.handle_insert_mode_key(key),
            },
        }
    }

    fn handle_code_action_key(&mut self, key: event::KeyEvent, ctx: OperatorContext) {
        let version = self.active_document().lsp.version();
        match self
            .active_document_mut()
            .code_actions
            .handle_key(key, version)
        {
            CodeActionKeyOutcome::None | CodeActionKeyOutcome::Close => {}
            CodeActionKeyOutcome::CancelPending(kind) => {
                self.cancel_code_action_request(kind);
            }
            CodeActionKeyOutcome::Select(selection) => {
                self.apply_code_action_selection(selection);
                if ctx == OperatorContext::Visual
                    && !self.active_document().code_actions.is_resolving()
                {
                    self.exit_visual_mode();
                }
            }
        }
    }

    fn step_normal_or_visual_keymap(
        &mut self,
        key: &event::KeyEvent,
        ctx: OperatorContext,
    ) -> Option<NormalAction> {
        if key.code == KeyCode::F(1) {
            self.open_help_popup();
            return None;
        }
        self.active_document_mut().lsp_status_message = None;
        match self.active_document_mut().input.feed(key, ctx) {
            EditorInputAction::None => None,
            EditorInputAction::RequestHover => {
                self.request_hover();
                None
            }
            EditorInputAction::ToggleExplorer => {
                if ctx == OperatorContext::Visual {
                    self.clear_visual_mode();
                }
                self.open_file_explorer();
                None
            }
            EditorInputAction::RequestCodeActions => {
                self.request_code_actions();
                None
            }
            EditorInputAction::RequestFormatting => {
                self.request_formatting();
                if ctx == OperatorContext::Visual {
                    self.exit_visual_mode();
                }
                None
            }
            EditorInputAction::CloseTab => {
                self.request_close_current_tab();
                None
            }
            EditorInputAction::GotoDefinition => {
                self.request_definition();
                if ctx == OperatorContext::Visual {
                    self.exit_visual_mode();
                }
                None
            }
            EditorInputAction::NextTab => {
                if ctx == OperatorContext::Visual {
                    self.clear_visual_mode();
                }
                self.next_tab();
                None
            }
            EditorInputAction::PrevTab => {
                if ctx == OperatorContext::Visual {
                    self.clear_visual_mode();
                }
                self.prev_tab();
                None
            }
            EditorInputAction::DeleteLine => {
                self.delete_current_line();
                None
            }
            EditorInputAction::YankLine => {
                self.yank_current_line();
                None
            }
            EditorInputAction::NextDiagnostic => {
                self.jump_to_diagnostic(DiagnosticDirection::Next, DiagnosticFilter::All);
                None
            }
            EditorInputAction::PrevDiagnostic => {
                self.jump_to_diagnostic(DiagnosticDirection::Prev, DiagnosticFilter::All);
                None
            }
            EditorInputAction::NextError => {
                self.jump_to_diagnostic(DiagnosticDirection::Next, DiagnosticFilter::Errors);
                None
            }
            EditorInputAction::PrevError => {
                self.jump_to_diagnostic(DiagnosticDirection::Prev, DiagnosticFilter::Errors);
                None
            }
            EditorInputAction::GotoLine { count } => {
                self.apply_editor_motion(Motion::DocumentStart(count), 1);
                None
            }
            EditorInputAction::JumpBack(count) => {
                self.step_jumplist(JumpDirection::Backward, count);
                None
            }
            EditorInputAction::JumpForward(count) => {
                self.step_jumplist(JumpDirection::Forward, count);
                None
            }
            EditorInputAction::Normal(action) => Some(action),
        }
    }

    fn handle_normal_mode_key(&mut self, key: event::KeyEvent) {
        let Some(action) = self.step_normal_or_visual_keymap(&key, OperatorContext::Normal) else {
            return;
        };
        match action {
            NormalAction::Motion(motion, count) => {
                self.apply_editor_motion(motion, count);
            }
            NormalAction::ToggleVisual => {
                self.enter_visual_mode();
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
            NormalAction::Yank | NormalAction::Cancel | NormalAction::Pending => {}
            NormalAction::Unhandled => match key.code {
                KeyCode::Char('r') if key.modifiers == KeyModifiers::CONTROL => {
                    self.redo();
                    self.fix_normal_cursor_after_mutation();
                    self.autosave_on_normal_mode();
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
                }
                KeyCode::Char('a') => {
                    let doc = self.active_document_mut();
                    let (viewport, tree) = doc.viewport_and_tree_mut();
                    viewport.step_append_right(tree);
                    doc.mode = Mode::Insert;
                }
                KeyCode::Char('u') => {
                    self.undo();
                    self.fix_normal_cursor_after_mutation();
                    self.autosave_on_normal_mode();
                }
                KeyCode::Char('p') => {
                    self.paste_yank();
                }
                KeyCode::Char('o') => {
                    self.open_line_below();
                }
                KeyCode::Char('O') => {
                    self.open_line_above();
                }
                KeyCode::Char('q') => {
                    if self.dirty_tab_count() > 0 {
                        self.active_document_mut().mode = Mode::Exiting;
                    } else {
                        self.lsp_did_close_all();
                        self.exit = true;
                    }
                }
                _ => {}
            },
        }
    }

    fn handle_visual_mode_key(&mut self, key: event::KeyEvent) {
        let Some(action) = self.step_normal_or_visual_keymap(&key, OperatorContext::Visual) else {
            return;
        };
        match action {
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
                    self.clear_visual_mode();
                    self.redo();
                    self.fix_normal_cursor_after_mutation();
                    self.autosave_on_normal_mode();
                }
                KeyCode::Backspace => {
                    if let Some(range) = self.yank_visual_selection() {
                        self.delete(range.start, range.len());
                        self.fix_normal_cursor_after_mutation();
                    }
                    self.exit_visual_mode();
                }
                _ if has_ctrl_or_alt(&key) => {}
                KeyCode::Char('d' | 'x') => {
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
                }
                KeyCode::Char(open @ ('(' | '[' | '{' | '"')) => {
                    if let Some(close) = Self::matching_closing_pair(open) {
                        self.surround_visual_selection(open, close);
                    }
                }
                _ => {}
            },
        }
    }

    fn handle_exiting_mode_key(&mut self, key: event::KeyEvent) {
        let plain = !has_ctrl_or_alt(&key);
        match key.code {
            KeyCode::Enter | KeyCode::Char('y') if matches!(key.code, KeyCode::Enter) || plain => {
                if let Err(err) = self.save_all_dirty_tabs() {
                    self.active_document_mut().mode = Mode::Normal;
                    self.set_lsp_status(format!("Save failed: {err}"), MessageType::Error);
                    return;
                }
                self.lsp_did_close_all();
                self.exit = true;
            }
            KeyCode::Char('n' | 'q') if plain => {
                self.lsp_did_close_all();
                self.exit = true;
            }
            KeyCode::Esc => {
                self.active_document_mut().mode = Mode::Normal;
            }
            _ => {}
        }
    }

    fn handle_completion_docs_key(&mut self, key: event::KeyEvent) {
        let doc = self.active_document_mut();
        doc.lsp_status_message = None;
        let outcome = doc
            .completion
            .handle_docs_key(key, &mut doc.doc_lines_cache);
        match outcome {
            CompletionDocsKeyOutcome::Handled => {}
            CompletionDocsKeyOutcome::Accept => self.accept_selected_completion(),
            CompletionDocsKeyOutcome::Yank(text) => {
                self.active_document_mut().yank_buffer = text;
                self.active_document_mut().yank_is_linewise = false;
            }
            CompletionDocsKeyOutcome::FallbackToInsert(key) => self.handle_insert_mode_key(key),
        }
    }

    fn handle_completion_list_key(&mut self, key: event::KeyEvent) {
        let doc = self.active_document_mut();
        doc.lsp_status_message = None;
        let outcome = doc
            .completion
            .handle_list_key(key, &mut doc.doc_lines_cache);
        match outcome {
            CompletionListKeyOutcome::Handled => {}
            CompletionListKeyOutcome::SelectionChanged => {
                self.request_resolve_selected_completion();
            }
            CompletionListKeyOutcome::Accept => self.accept_selected_completion(),
            CompletionListKeyOutcome::Close(cancels) => {
                self.reconcile_completion_cancels(cancels);
            }
            CompletionListKeyOutcome::FallbackToInsert(key) => self.handle_insert_mode_key(key),
        }
    }

    fn handle_insert_mode_key(&mut self, key: event::KeyEvent) {
        self.active_document_mut().lsp_status_message = None;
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
                let doc = self.active_document_mut();
                let (viewport, tree) = doc.viewport_and_tree_mut();
                if viewport.line_column() > 0 {
                    viewport.move_left_and_sync(tree);
                }
                self.enter_normal_mode();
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
                let doc = self.active_document_mut();
                let (viewport, tree) = doc.viewport_and_tree_mut();
                viewport.step_insert_left(tree);
            }
            KeyCode::Right => {
                self.close_completion();
                let doc = self.active_document_mut();
                let (viewport, tree) = doc.viewport_and_tree_mut();
                viewport.step_insert_right(tree);
            }
            KeyCode::Up => {
                let doc = self.active_document_mut();
                let mode = doc.cursor_mode();
                let (viewport, tree) = doc.viewport_and_tree_mut();
                viewport.move_up(tree, mode);
            }
            KeyCode::Down => {
                let doc = self.active_document_mut();
                let mode = doc.cursor_mode();
                let (viewport, tree) = doc.viewport_and_tree_mut();
                viewport.move_down(tree, mode);
            }
            _ => {}
        }
    }
    pub(super) fn visual_selection_range(&self) -> Option<Range<usize>> {
        let doc = self.active_document();
        doc.viewport.selection_range(doc.tree(), doc.cursor_mode())
    }

    pub(super) fn apply_jumplist_line_edits(
        &mut self,
        buffer_id: BufferId,
        line_edits: &LineEdits,
    ) {
        let Some(jumplist) = self.jumplist_mut() else {
            return;
        };
        match line_edits {
            LineEdits::Single(edit) => jumplist.apply_line_edit(buffer_id, *edit),
            LineEdits::Batch(edits) => {
                for &edit in edits {
                    jumplist.apply_line_edit(buffer_id, edit);
                }
            }
        }
    }

    /// Propagates a committed document mutation's line edits to the workspace
    /// jump list and forwards any LSP sync delta to the language server.
    fn dispatch_document_mutation(
        &mut self,
        buffer_id: BufferId,
        mutation: Option<DocumentMutation>,
    ) {
        let Some(mutation) = mutation else {
            return;
        };
        self.apply_jumplist_line_edits(buffer_id, &mutation.line_edits);
        match mutation.lsp_delta {
            Some(DocumentEditDelta::Incremental { start, end, text }) => {
                self.lsp_did_change_incremental(start, end, text);
            }
            Some(DocumentEditDelta::Full) => self.lsp_did_change_full(),
            None => {}
        }
    }

    pub(super) fn undo(&mut self) {
        let buffer_id = self.active_document().id();
        let mutation = self.active_document_mut().undo();
        self.dispatch_document_mutation(buffer_id, mutation);
    }

    pub(super) fn redo(&mut self) {
        let buffer_id = self.active_document().id();
        let mutation = self.active_document_mut().redo();
        self.dispatch_document_mutation(buffer_id, mutation);
    }

    pub(super) fn delete(&mut self, offset: usize, length: usize) {
        let buffer_id = self.active_document().id();
        let mutation = self.active_document_mut().delete(offset, length);
        self.dispatch_document_mutation(buffer_id, mutation);
    }

    pub(super) fn insert(&mut self, offset: usize, new_content: &str) {
        let buffer_id = self.active_document().id();
        let mutation = self.active_document_mut().insert(offset, new_content);
        self.dispatch_document_mutation(buffer_id, mutation);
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
        let clamped_offset = offset.min(self.active_document().tree().get_tree_len());
        self.insert(clamped_offset, new_content);
        if cursor_offset_within_insert < new_content.len() {
            let doc = self.active_document_mut();
            let (viewport, tree) = doc.viewport_and_tree_mut();
            let tree_len = tree.get_tree_len();
            viewport.set_cursor_index(
                clamped_offset
                    .saturating_add(cursor_offset_within_insert)
                    .min(tree_len),
            );
            viewport.compute_position_from_index_due_to_deletion(tree);
            viewport.compute_new_horizontal_start_line();
        }
    }
    pub(super) fn current_line_parts(&self) -> (usize, String, usize) {
        let line_no = self.active_document().current_hard_line();
        let line_start = self
            .active_document()
            .tree()
            .get_start_offset_of_a_line(line_no);
        let mut line_text = String::new();
        self.active_document()
            .tree()
            .get_line_text(line_no, &mut line_text);
        let raw_rel = self
            .active_viewport()
            .cursor_index()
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
                self.active_viewport().cursor_index(),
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
            self.insert(self.active_viewport().cursor_index(), &payload);
        }
    }
    pub(super) fn handle_insert_char(&mut self, value: char) {
        if matches!(value, ')' | ']' | '}' | '"') {
            let (before, at) = self.char_before_and_at_cursor();
            if at == Some(value) && (value != '"' || before != Some('\\')) {
                self.close_completion();
                let doc = self.active_document_mut();
                let (viewport, tree) = doc.viewport_and_tree_mut();
                viewport.move_right_and_sync(tree);
                return;
            }
        }

        if let Some(pair_str) = matching_pair_str(value) {
            let (before, at) = self.char_before_and_at_cursor();
            let in_comment_or_string = if value == '"' && before != Some('\\') {
                self.is_cursor_in_comment_or_string()
            } else {
                false
            };
            let should_close = at.is_none_or(|c| !c.is_alphanumeric() && c != '_' && c != '"')
                && (value != '"' || (before != Some('\\') && !in_comment_or_string));
            if should_close {
                self.insert_with_cursor_offset(
                    self.active_viewport().cursor_index(),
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
        self.insert(self.active_viewport().cursor_index(), s);
        self.update_completion_after_char(value, s);
    }
    pub(super) fn handle_insert_backspace(&mut self) {
        let cursor = self.active_viewport().cursor_index();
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
            let doc = self.active_document();
            let Some((w, _)) = doc.viewport.grapheme_before_cursor_metrics(doc.tree()) else {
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
        let spaces = TAB_WIDTH - (self.active_viewport().line_column() % TAB_WIDTH);
        self.insert(
            self.active_viewport().cursor_index(),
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
            let orig_index = self.active_viewport().cursor_index();
            self.delete(line_start, delete_len);
            let target_index = orig_index.saturating_sub(delete_len).max(line_start);
            let doc = self.active_document_mut();
            let (viewport, tree) = doc.viewport_and_tree_mut();
            if target_index != viewport.cursor_index() {
                viewport.set_cursor_index(target_index);
                viewport.compute_position_from_index_due_to_deletion(tree);
                viewport.compute_new_horizontal_start_line();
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
            let mut selected = String::with_capacity(range.len());
            self.active_document()
                .tree()
                .get_sub_text(&mut selected, range.start, range.len());
            let wrapped = format!("{open}{selected}{close}");
            self.apply_byte_edits(
                vec![ByteEdit {
                    start: range.start,
                    end: range.end,
                    new_text: wrapped,
                }],
                CursorPlacement::TrackByteOffset,
            );
        }
        self.exit_visual_mode();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        lsp::{ToLspMessage, path_to_uri},
        syntax::SyntaxWindow,
        view::CursorMode,
    };
    use gen_lsp_types::{CompletionItem, DefinitionProvider, Documentation, ServerCapabilities};
    use std::{fmt::Write as _, path::PathBuf, sync::mpsc};

    fn test_app(content: &str) -> App {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport(content, 80, 24, false, "test.txt".to_string(), rx);
        app.active_document_mut().compute_line_starts_with_no_wrap();
        app
    }

    fn press(app: &mut App, code: KeyCode) {
        app.handle_key_event(KeyEvent::new(code, KeyModifiers::NONE));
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
        app.active_document_mut()
            .completion
            .open_configured_for_test(
                vec![CompletionItem {
                    label: "println!".to_string(),
                    documentation: Some(Documentation::String(
                        "first line\nsecond line\nthird line".to_string(),
                    )),
                    ..Default::default()
                }],
                0,
                false,
                false,
                FloatingPane::new_read_only(
                    "Docs",
                    crate::text::ReadOnlyText::new(""),
                    20,
                    3,
                    true,
                ),
            );

        press(&mut app, KeyCode::F(2));
        assert!(app.active_document().completion.is_open());
        assert!(app.active_document().completion.is_docs_focused());

        press(&mut app, KeyCode::Char('G'));
        assert!(app.active_document().completion.is_open());
        assert!(
            app.active_document()
                .completion
                .doc_pane()
                .is_some_and(|p| p.view.cursor.index > 0)
        );
        assert!(app.active_document().completion.is_docs_focused());

        press(&mut app, KeyCode::Esc);
        assert!(app.active_document().completion.is_open());
        assert!(!app.active_document().completion.is_docs_focused());

        press(&mut app, KeyCode::F(2));
        press(&mut app, KeyCode::Char('x'));
        let mut text = String::new();
        app.active_document().tree().get_text(&mut text);
        assert!(
            text.contains('x'),
            "unhandled docs key should fall back to insert"
        );
        assert!(!app.active_document().completion.is_docs_focused());
    }

    #[test]
    fn esc_on_open_completion_with_pending_resolve_cancels_once() {
        let mut app = test_app("fn main() {}");
        let (lsp_tx, lsp_rx) = mpsc::channel();
        app.lsp.attach_channel_for_test(lsp_tx);
        app.active_document_mut().mode = Mode::Insert;
        app.active_document_mut()
            .completion
            .open_for_test(vec![CompletionItem {
                label: "alpha".to_string(),
                ..Default::default()
            }]);
        let token = app
            .lsp
            .track_request_for_test(LspRequestKind::CompletionResolve);
        assert!(token > 0);
        app.active_document_mut()
            .completion
            .set_pending_resolve_for_test(Some(0));

        press(&mut app, KeyCode::Esc);

        assert!(!app.active_document().completion.is_active());
        assert!(
            !app.lsp
                .has_pending_request(LspRequestKind::CompletionResolve)
        );
        assert!(matches!(
            lsp_rx.try_recv().unwrap(),
            ToLspMessage::Cancel(LspRequestKind::CompletionResolve)
        ));
        assert!(
            lsp_rx.try_recv().is_err(),
            "Esc must emit Cancel(CompletionResolve) exactly once"
        );
    }

    #[test]
    fn moving_to_normal_mode_autosaves_dirty_file_only_when_appropriate() {
        let mem = crate::fs::MemoryFs::with_cwd("/ws");
        let file_path = Path::new("/ws/note.txt");
        mem.add_file(file_path, "hello\n");

        let (lsp_tx, lsp_rx) = mpsc::channel();
        let (_ui_tx, ui_rx) = mpsc::channel();
        let mut app = App::with_viewport(
            "hello\n",
            80,
            24,
            false,
            file_path.to_string_lossy().to_string(),
            ui_rx,
        );
        app.set_fs(mem);
        app.lsp.attach_channel_for_test(lsp_tx);
        app.active_document_mut()
            .lsp
            .set_open_for_test(path_to_uri(file_path).unwrap(), 0);
        app.active_document_mut().compute_line_starts_with_no_wrap();

        // Clean buffer exiting insert mode does not set Saved status or send didSave.
        app.active_document_mut().mode = Mode::Insert;
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.active_document().mode, Mode::Normal));
        assert!(app.active_document().lsp_status_message.is_none());
        assert!(lsp_rx.try_recv().is_err());

        // Dirty buffer exiting insert mode autosaves, clears dirty flag, and sends didSave.
        app.active_document_mut().mode = Mode::Insert;
        press(&mut app, KeyCode::Char('!'));
        assert!(app.active_document().is_dirty());
        while lsp_rx.try_recv().is_ok() {}
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.active_document().mode, Mode::Normal));
        assert!(!app.active_document().is_dirty());
        assert_eq!(app.fs.read_to_string(file_path).unwrap(), "!hello\n");
        assert_eq!(
            app.active_document()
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
        assert!(app.active_document().is_dirty());
        app.active_document_mut().mode = Mode::Exiting;
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.active_document().mode, Mode::Normal));
        assert!(app.active_document().is_dirty());
        assert_eq!(app.fs.read_to_string(file_path).unwrap(), "!hello\n");

        // Exiting visual mode after deleting selection autosaves.
        press(&mut app, KeyCode::Char('v'));
        press(&mut app, KeyCode::Char('d'));
        assert!(matches!(app.active_document().mode, Mode::Normal));
        assert!(!app.active_document().is_dirty());
        assert_eq!(app.fs.read_to_string(file_path).unwrap(), "?hello\n");

        // Existing status message is preserved on autosave.
        app.active_document_mut().mode = Mode::Visual;
        app.active_document_mut().mark_dirty();
        app.set_lsp_status("Applied: Fix", MessageType::Info);
        app.enter_normal_mode();
        assert!(!app.active_document().is_dirty());
        assert_eq!(
            app.active_document()
                .lsp_status_message
                .as_ref()
                .map(|(m, _)| m.as_str()),
            Some("Applied: Fix")
        );

        // Save failure keeps dirty flag and surfaces error message.
        app.active_document_mut().file_path = "/ws/missing-dir/file.txt".to_string();
        app.active_document_mut().lsp_status_message = None;
        app.active_document_mut().mark_dirty();
        app.enter_normal_mode();
        assert!(app.active_document().is_dirty());
        assert!(matches!(
            app.active_document().lsp_status_message,
            Some((ref msg, MessageType::Error)) if msg.starts_with("Save failed:")
        ));

        // Unnamed buffer does not error on exiting insert mode.
        app.active_document_mut().file_path.clear();
        app.active_document_mut().lsp_status_message = None;
        app.active_document_mut().mode = Mode::Insert;
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.active_document().mode, Mode::Normal));
        assert!(app.active_document().lsp_status_message.is_none());
    }

    fn press_mod(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
        app.handle_key_event(KeyEvent::new(code, modifiers));
    }

    fn buffer_text(app: &App) -> String {
        let mut s = String::new();
        app.active_document().tree().get_text(&mut s);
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
        let mut content = String::new();
        for i in 0..40 {
            let _ = writeln!(content, "line-{i:02}-content");
        }
        for wrap in [false, true] {
            let (_tx, rx) = mpsc::channel();
            let mut app = App::with_viewport(&content, 20, 8, wrap, "scrolled.txt".to_string(), rx);
            app.active_document_mut().refresh_window();

            // Scroll well past the initial viewport so top_visible_line.pos_into_render_lines > 0.
            for _ in 0..25 {
                let doc = app.active_document_mut();
                let (viewport, tree) = doc.viewport_and_tree_mut();
                viewport.move_down(tree, CursorMode::Normal);
            }
            assert!(
                app.active_viewport()
                    .top_visible_line()
                    .pos_into_render_lines
                    > 0,
                "expected scrolled viewport with non-zero pos_into_render_lines (wrap={wrap})"
            );
            let pre_edit_cursor = app.active_viewport().cursor_index();
            let pre_edit_line = app.active_document().current_hard_line();

            // Perform an edit while scrolled down.
            app.insert(pre_edit_cursor, "EDITED_");
            let post_edit_cursor = app.active_viewport().cursor_index();
            assert!(buffer_text(&app).contains("EDITED_"));

            // Simulate saved state so we can prove undo() marks the buffer dirty.
            app.active_document_mut().mark_clean();
            assert!(!app.active_document().is_dirty());

            app.undo();
            assert!(
                app.active_document().is_dirty(),
                "undo must mark buffer dirty (wrap={wrap})"
            );
            assert_eq!(app.active_viewport().cursor_index(), pre_edit_cursor);
            assert_eq!(app.active_document().current_hard_line(), pre_edit_line);
            assert_eq!(buffer_text(&app), content);
            assert!(
                app.active_viewport()
                    .top_visible_line()
                    .pos_into_render_lines
                    + app.active_viewport().row_number()
                    < app.active_viewport().render_lines().len()
            );

            // Simulate saved state again so we can prove redo() marks the buffer dirty.
            app.active_document_mut().mark_clean();
            assert!(!app.active_document().is_dirty());

            app.redo();
            assert!(
                app.active_document().is_dirty(),
                "redo must mark buffer dirty (wrap={wrap})"
            );
            assert_eq!(app.active_viewport().cursor_index(), post_edit_cursor);
            assert!(buffer_text(&app).contains("EDITED_"));
            assert!(
                app.active_viewport()
                    .top_visible_line()
                    .pos_into_render_lines
                    + app.active_viewport().row_number()
                    < app.active_viewport().render_lines().len()
            );
            // Rendering through the production seam must not panic after scrolled undo/redo.
            let buf = app.render_to_buffer();
            assert!(buf.area.width > 0 && buf.area.height > 0);
        }
    }

    #[test]
    fn delete_before_top_visible_line_and_before_buffer_start_keeps_viewport_consistent() {
        let mut content = String::new();
        for i in 0..30 {
            let _ = writeln!(content, "line-{i:02}-abcdefghijklmno");
        }
        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport(&content, 12, 6, true, "del_scroll.txt".to_string(), rx);
        app.active_document_mut().refresh_window();

        // Scroll down while buffer_start_index remains 0, so
        // buffer_start_index < top_visible_line.hard_line_info.start_idx_in_global_buf.
        for _ in 0..20 {
            let doc = app.active_document_mut();
            let (viewport, tree) = doc.viewport_and_tree_mut();
            viewport.move_down(tree, CursorMode::Normal);
        }
        let top_start = app
            .active_viewport()
            .top_visible_line()
            .hard_line_info
            .start_idx_in_global_buf;
        assert!(top_start > app.active_viewport().buffer_start_index());

        // Branch 1: buffer_start_index <= offset < top_visible_line.hard_line_info.start_idx_in_global_buf.
        let del_offset = app.active_document().tree().get_start_offset_of_a_line(1) + 5;
        assert!(del_offset >= app.active_viewport().buffer_start_index());
        assert!(del_offset < top_start);
        app.delete(del_offset, 10);
        assert_eq!(app.active_viewport().cursor_index(), del_offset);
        assert!(
            app.active_viewport()
                .top_visible_line()
                .pos_into_render_lines
                + app.active_viewport().row_number()
                < app.active_viewport().render_lines().len()
        );
        let buf = app.render_to_buffer();
        assert!(buf.area.width > 0 && buf.area.height > 0);

        // Branch 2: offset < buffer_start_index (jump far down so buffer_start_index > 0).
        app.jump_to_document_line(20);
        assert!(app.active_viewport().buffer_start_index() > 0);
        let earlier_offset = app.active_document().tree().get_start_offset_of_a_line(2) + 8;
        assert!(earlier_offset < app.active_viewport().buffer_start_index());
        app.delete(earlier_offset, 6);
        assert_eq!(app.active_viewport().cursor_index(), earlier_offset);
        assert!(
            app.active_viewport()
                .top_visible_line()
                .pos_into_render_lines
                + app.active_viewport().row_number()
                < app.active_viewport().render_lines().len()
        );
        let buf = app.render_to_buffer();
        assert!(buf.area.width > 0 && buf.area.height > 0);
    }

    #[test]
    fn multi_tab_dirty_quit_save_all_discard_and_cancel() {
        let mem = crate::fs::MemoryFs::with_cwd("/ws");
        let file0 = "/ws/tab0.txt";
        let file1 = "/ws/tab1.txt";
        mem.add_file(file0, "tab0 original\n");
        mem.add_file(file1, "tab1 original\n");

        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport("tab0 original\n", 80, 24, false, file0.to_string(), rx);
        app.set_fs(mem);
        app.active_document_mut().compute_line_starts_with_no_wrap();
        app.open_file_in_tab(file1, OpenMode::ExistingOnly).unwrap();
        assert_eq!(app.editor().unwrap().active_index(), 1);

        // Make Tab 0 dirty while Tab 1 (active) stays clean.
        app.switch_tab(0);
        app.insert(0, "DIRTY ");
        assert!(app.active_document().is_dirty());
        app.switch_tab(1);
        assert!(!app.active_document().is_dirty());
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
        assert_eq!(
            app.fs.read_to_string(Path::new(file0)).unwrap(),
            "tab0 original\n"
        );

        // Pressing `q` then `y` saves all dirty tabs, preserves active tab, and exits.
        press(&mut app, KeyCode::Char('q'));
        assert!(matches!(app.active_document().mode, Mode::Exiting));
        press(&mut app, KeyCode::Char('y'));
        assert!(app.exit);
        assert_eq!(app.editor().unwrap().active_index(), 1);
        assert_eq!(app.dirty_tab_count(), 0);
        assert_eq!(
            app.fs.read_to_string(Path::new(file0)).unwrap(),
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
            app.fs.read_to_string(Path::new(file0)).unwrap(),
            "DIRTY tab0 original\n"
        );

        // Unnamed dirty Tab 0 causes `q` -> `Enter` to fail save, switch to Tab 0, and NOT exit.
        app.exit = false;
        app.active_document_mut().mode = Mode::Normal;
        app.editor_mut()
            .unwrap()
            .get_mut(0)
            .unwrap()
            .file_path
            .clear();
        app.switch_tab(1);
        press(&mut app, KeyCode::Char('q'));
        assert!(matches!(app.active_document().mode, Mode::Exiting));
        press(&mut app, KeyCode::Enter);
        assert!(!app.exit);
        assert_eq!(app.editor().unwrap().active_index(), 0);
        assert!(matches!(app.active_document().mode, Mode::Normal));
        assert!(matches!(
            app.editor().unwrap().get(1).unwrap().mode,
            Mode::Normal
        ));
        assert!(matches!(
            app.active_document().lsp_status_message,
            Some((ref msg, MessageType::Error)) if msg.starts_with("Save failed:")
        ));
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
        let mut app = App::with_viewport(
            "old secret\n",
            80,
            24,
            false,
            secret.to_string_lossy().to_string(),
            rx,
        );
        app.active_document_mut().compute_line_starts_with_no_wrap();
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
        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport(
            "fn alpha() {\n    let x = 1;\n}\n",
            80,
            24,
            false,
            "grow.rs".to_string(),
            rx,
        );
        app.active_document_mut().compute_line_starts_with_no_wrap();
        assert_eq!(
            app.active_document().syntax().unwrap().window(),
            SyntaxWindow::FullDocument
        );

        // Grow the file past FULL_SYNTAX_PARSE_LIMIT in a single edit.
        let mut big_chunk = String::new();
        while big_chunk.len() <= crate::syntax::FULL_SYNTAX_PARSE_LIMIT {
            big_chunk.push_str("fn filler() { let count = 42; }\n");
        }
        let end = app.active_document().tree().get_tree_len();
        app.insert(end, &big_chunk);

        // Fallback must invalidate the window rather than reuse un-edited old_tree.
        let syntax = app.active_document().syntax().unwrap();
        assert_eq!(syntax.window(), SyntaxWindow::Invalidated);
        assert!(syntax.is_dirty());

        // Jump back to line 0 and verify next viewport refresh performs a fresh parse
        // (`old_tree = None`) with valid highlights.
        app.jump_to_document_line(0);
        let query_range = app
            .active_document()
            .query_range(app.active_document().visible_start_byte());
        let _ = app
            .active_document_mut()
            .highlight_visible_prepared(query_range);
        let syntax = app.active_document().syntax().unwrap();
        assert!(!syntax.is_dirty());
        let SyntaxWindow::Window {
            start: w_start,
            end: w_end,
            ..
        } = syntax.window()
        else {
            panic!("expected syntax window after reparsing large file");
        };
        assert!(w_end > w_start);
        assert!(
            !syntax.has_parse_error(),
            "freshly parsed syntax tree after growth fallback should have no parse errors"
        );
        let buf = app.render_to_buffer();
        let (_, text_rect) = app.rendered_editor_rects(buf.area);
        let expected_kw = theme::style_for_capture("keyword");
        let row0: String = (text_rect.x..text_rect.right())
            .map(|x| buf[(x, text_rect.y)].symbol())
            .collect();
        let fn_col = row0
            .find("fn")
            .unwrap_or_else(|| panic!("expected 'fn' on row 0, got {row0:?}"));
        let fn_x = text_rect.x + row0[..fn_col].chars().count() as u16;
        assert_eq!(buf[(fn_x, text_rect.y)].fg, expected_kw.fg.unwrap());
        assert_eq!(buf[(fn_x, text_rect.y)].modifier, expected_kw.add_modifier);
        assert_eq!(buf[(fn_x + 1, text_rect.y)].fg, expected_kw.fg.unwrap());
        assert_eq!(
            buf[(fn_x + 1, text_rect.y)].modifier,
            expected_kw.add_modifier
        );

        // Now edit completely outside the current syntax_window and verify fallback invalidates again.
        let far_offset = app.active_document().tree().get_tree_len();
        assert!(far_offset > w_end);
        app.insert(far_offset, "fn tail_fn() -> usize { 99 }\n");
        let syntax = app.active_document().syntax().unwrap();
        assert_eq!(syntax.window(), SyntaxWindow::Invalidated);
        assert!(syntax.is_dirty());

        let last_line = app
            .active_document()
            .tree()
            .get_line_feed_count()
            .saturating_sub(1);
        app.jump_to_document_line(last_line);
        let query_range = app
            .active_document()
            .query_range(app.active_document().visible_start_byte());
        let _ = app
            .active_document_mut()
            .highlight_visible_prepared(query_range);
        let syntax = app.active_document().syntax().unwrap();
        assert!(!syntax.is_dirty());
        assert!(
            !syntax.has_parse_error(),
            "freshly parsed syntax tree after out-of-window edit should have no parse errors"
        );
        let tail_buf = app.render_to_buffer();
        let (_, tail_rect) = app.rendered_editor_rects(tail_buf.area);
        let tail_row0: String = (tail_rect.x..tail_rect.right())
            .map(|x| tail_buf[(x, tail_rect.y)].symbol())
            .collect();
        let tail_fn_col = tail_row0
            .find("fn")
            .unwrap_or_else(|| panic!("expected 'fn' on tail row 0, got {tail_row0:?}"));
        let tail_fn_x = tail_rect.x + tail_row0[..tail_fn_col].chars().count() as u16;
        assert_eq!(
            tail_buf[(tail_fn_x, tail_rect.y)].fg,
            expected_kw.fg.unwrap()
        );
        assert_eq!(
            tail_buf[(tail_fn_x, tail_rect.y)].modifier,
            expected_kw.add_modifier
        );
        assert_eq!(
            tail_buf[(tail_fn_x + 1, tail_rect.y)].fg,
            expected_kw.fg.unwrap()
        );
        assert_eq!(
            tail_buf[(tail_fn_x + 1, tail_rect.y)].modifier,
            expected_kw.add_modifier
        );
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
        assert!(app.active_document().input.pending_operator().is_none());
        assert_eq!(app.active_viewport().cursor_index(), 3);

        // `fg` must find `'g'` (col 4), not enter PendingOperator::Goto.
        press(&mut app, KeyCode::Char('f'));
        press(&mut app, KeyCode::Char('g'));
        assert!(app.active_document().input.pending_operator().is_none());
        assert_eq!(app.active_viewport().cursor_index(), 4);

        // `fK` must find `'K'` (col 10), not trigger hover.
        press(&mut app, KeyCode::Char('f'));
        press(&mut app, KeyCode::Char('K'));
        assert!(app.active_document().input.pending_operator().is_none());
        assert_eq!(app.active_viewport().cursor_index(), 10);

        // `Ctrl+g` and `Alt+g` must NOT enter PendingOperator::Goto.
        press_mod(&mut app, KeyCode::Char('g'), KeyModifiers::CONTROL);
        assert!(app.active_document().input.pending_operator().is_none());
        press_mod(&mut app, KeyCode::Char('g'), KeyModifiers::ALT);
        assert!(app.active_document().input.pending_operator().is_none());

        // `5gg` jumps to 1-based line 5 (0-based line 4) and consumes the count.
        press(&mut app, KeyCode::Char('5'));
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.active_document().current_hard_line(), 4);

        // Subsequent `j` must move by 1 line (not 5!).
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.active_document().current_hard_line(), 5);

        // Unhandled `gx` clears pending_g so a later `gg` works cleanly.
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('x'));
        assert!(app.active_document().input.pending_operator().is_none());
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.active_document().current_hard_line(), 0);
    }

    #[test]
    fn visual_ctrl_r_and_change_clear_visual_anchor_safely() {
        let mut app = test_app("héllo world\n");
        app.set_fs(crate::fs::MemoryFs::new());
        // Create a redo entry that replaces ASCII with multibyte text.
        app.insert(0, "🦀");
        app.undo();
        assert!(app.active_document().redo_len() > 0);

        // Enter Visual mode, move cursor, then press Ctrl+r followed by `o`.
        press(&mut app, KeyCode::Char('v'));
        press(&mut app, KeyCode::Char('l'));
        assert!(app.active_viewport().visual_anchor().is_some());
        press_mod(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert!(matches!(app.active_document().mode, Mode::Normal));
        assert!(app.active_viewport().visual_anchor().is_none());
        // Pressing `o` after Ctrl+r must not panic on a stale/mid-UTF-8 visual_anchor.
        press(&mut app, KeyCode::Char('o'));
        assert!(matches!(app.active_document().mode, Mode::Insert));

        // Return to Normal, enter Visual mode, and press `c` -> clears visual_anchor.
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('v'));
        press(&mut app, KeyCode::Char('l'));
        assert!(app.active_viewport().visual_anchor().is_some());
        press(&mut app, KeyCode::Char('c'));
        assert!(matches!(app.active_document().mode, Mode::Insert));
        assert!(app.active_viewport().visual_anchor().is_none());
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
        app.active_document_mut()
            .completion
            .open_for_test(vec![CompletionItem {
                label: "alpha".to_string(),
                ..Default::default()
            }]);
        press(&mut app, KeyCode::Right);
        assert!(!app.active_document().completion.is_active());

        // 3. KeyCode::Right across a lone `\r` at EOF never advances past tree_len or panics.
        let mut cr_app = test_app("a\n\r");
        cr_app.active_document_mut().mode = Mode::Insert;
        let tree_len = cr_app.active_document().tree().get_tree_len();
        for _ in 0..6 {
            press(&mut cr_app, KeyCode::Right);
            assert!(cr_app.active_viewport().cursor_index() <= tree_len);
        }
        assert_eq!(cr_app.active_viewport().cursor_index(), tree_len);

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
        crlf.active_viewport_mut().set_cursor_index(1);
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
                let idx = app.active_viewport().cursor_index();
                assert!(idx <= text_len, "cursor out of range for {content:?}");
                assert!(
                    content.is_char_boundary(idx),
                    "cursor split UTF-8 at {idx} for {content:?}"
                );
                let expected_line = app.active_document().tree().get_line_and_offset_at(idx).0;
                assert_eq!(
                    app.active_document().current_hard_line(),
                    expected_line,
                    "row desynced moving right in {content:?}"
                );
            }
            assert_eq!(app.active_viewport().cursor_index(), text_len);

            for _ in 0..10 {
                press(&mut app, KeyCode::Left);
                let idx = app.active_viewport().cursor_index();
                assert!(
                    content.is_char_boundary(idx),
                    "cursor split UTF-8 at {idx} for {content:?}"
                );
                let expected_line = app.active_document().tree().get_line_and_offset_at(idx).0;
                assert_eq!(
                    app.active_document().current_hard_line(),
                    expected_line,
                    "row desynced moving left in {content:?}"
                );
            }
            assert_eq!(app.active_viewport().cursor_index(), 0);
        }

        // Regression: pressing Left immediately after moving past leading `\t` must not underflow.
        let mut tab_app = test_app("\tfoo");
        tab_app.active_document_mut().mode = Mode::Insert;
        press(&mut tab_app, KeyCode::Right);
        assert_eq!(tab_app.active_viewport().cursor_index(), 1);
        assert_eq!(tab_app.active_viewport().row_number(), 0);
        press(&mut tab_app, KeyCode::Left);
        assert_eq!(tab_app.active_viewport().cursor_index(), 0);
        assert_eq!(tab_app.active_viewport().row_number(), 0);

        // Regression: pressing Right at `\t\n` steps past `\t` before crossing `\n`.
        let mut tab_nl = test_app("\t\n");
        tab_nl.active_document_mut().mode = Mode::Insert;
        press(&mut tab_nl, KeyCode::Right);
        assert_eq!(tab_nl.active_viewport().cursor_index(), 1);
        assert_eq!(tab_nl.active_document().current_hard_line(), 0);
        press(&mut tab_nl, KeyCode::Right);
        assert_eq!(tab_nl.active_viewport().cursor_index(), 2);
        assert_eq!(tab_nl.active_document().current_hard_line(), 1);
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
        app.set_fs(crate::fs::MemoryFs::new());
        // Insert at end of line 0 (byte offset 2, right before '\n').
        app.active_viewport_mut().set_cursor_index(2);
        app.insert(2, "XYZ");
        assert_eq!(buffer_text(&app), "abXYZ\ncd");
        assert_eq!(app.active_viewport().cursor_index(), 5);

        // Undo restores cursor to byte 2 ('\n'), so Normal-mode undo must clamp it onto 'b' (byte 1).
        press(&mut app, KeyCode::Char('u'));
        assert_eq!(buffer_text(&app), "ab\ncd");
        assert_eq!(app.active_viewport().cursor_index(), 1);

        // Redo restores cursor to byte 5 ('\n'), so Normal-mode Ctrl+r must clamp it onto 'Z' (byte 4).
        press_mod(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert_eq!(buffer_text(&app), "abXYZ\ncd");
        assert_eq!(app.active_viewport().cursor_index(), 4);
    }

    #[test]
    fn normal_and_visual_undo_redo_sync_lsp_and_autosave() {
        let mem = crate::fs::MemoryFs::with_cwd("/ws");
        let file_path = Path::new("/ws/sample.rs");
        mem.add_file(file_path, "fn main() {}\n");

        let (lsp_tx, lsp_rx) = mpsc::channel();
        let (_ui_tx, ui_rx) = mpsc::channel();
        let mut app = App::with_viewport(
            "fn main() {}\n",
            80,
            24,
            false,
            file_path.to_string_lossy().to_string(),
            ui_rx,
        );
        app.set_fs(mem);
        app.lsp.attach_channel_for_test(lsp_tx);
        app.active_document_mut()
            .lsp
            .set_open_for_test(path_to_uri(file_path).unwrap(), 0);
        app.active_document_mut().compute_line_starts_with_no_wrap();

        // Make an edit, drain pending notifications, then press `u` in Normal mode.
        app.insert(0, "// hi\n");
        while lsp_rx.try_recv().is_ok() {}
        press(&mut app, KeyCode::Char('u'));
        assert!(!app.active_document().is_dirty());
        assert_eq!(app.fs.read_to_string(file_path).unwrap(), "fn main() {}\n");
        let undo_notifs: Vec<_> = std::iter::from_fn(|| lsp_rx.try_recv().ok())
            .filter_map(|msg| match msg {
                ToLspMessage::Notification(n) => Some(n),
                _ => None,
            })
            .collect();
        let undo_methods: Vec<&str> = undo_notifs.iter().map(|n| n.method.as_str()).collect();
        assert_eq!(
            undo_methods,
            vec!["textDocument/didChange", "textDocument/didSave"]
        );
        let undo_change = &undo_notifs[0].params["contentChanges"][0];
        assert_eq!(
            undo_change["range"],
            serde_json::json!({
                "start": { "line": 0, "character": 0 },
                "end": { "line": 1, "character": 0 },
            })
        );
        assert_eq!(undo_change["text"], "");

        // Press `Ctrl-r` in Normal mode -> sends incremental didChange + saves + sends didSave.
        press_mod(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert!(!app.active_document().is_dirty());
        assert_eq!(
            app.fs.read_to_string(file_path).unwrap(),
            "// hi\nfn main() {}\n"
        );
        let redo_notifs: Vec<_> = std::iter::from_fn(|| lsp_rx.try_recv().ok())
            .filter_map(|msg| match msg {
                ToLspMessage::Notification(n) => Some(n),
                _ => None,
            })
            .collect();
        let redo_methods: Vec<&str> = redo_notifs.iter().map(|n| n.method.as_str()).collect();
        assert_eq!(
            redo_methods,
            vec!["textDocument/didChange", "textDocument/didSave"]
        );
        let redo_change = &redo_notifs[0].params["contentChanges"][0];
        assert_eq!(
            redo_change["range"],
            serde_json::json!({
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 0 },
            })
        );
        assert_eq!(redo_change["text"], "// hi\n");

        // Undo again, enter Visual mode, press `Ctrl-r` -> sends didChange + didSave once.
        press(&mut app, KeyCode::Char('u'));
        while lsp_rx.try_recv().is_ok() {}
        press(&mut app, KeyCode::Char('v'));
        press_mod(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert!(matches!(app.active_document().mode, Mode::Normal));
        assert!(!app.active_document().is_dirty());
        assert_eq!(
            app.fs.read_to_string(file_path).unwrap(),
            "// hi\nfn main() {}\n"
        );
        let visual_redo_methods: Vec<String> = std::iter::from_fn(|| lsp_rx.try_recv().ok())
            .filter_map(|msg| match msg {
                ToLspMessage::Notification(n) => Some(n.method),
                _ => None,
            })
            .collect();
        assert_eq!(
            visual_redo_methods,
            vec!["textDocument/didChange", "textDocument/didSave"]
        );
    }

    #[test]
    fn unified_keymap_handles_find_space_g_k_and_gg_gd_gt() {
        let mut app = test_app("ab gK line0\nline1\nline2\nline3\n");
        // `f ` finds the space instead of entering Leader.
        press(&mut app, KeyCode::Char('f'));
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.active_viewport().cursor_index(), 2);
        assert!(app.active_document().input.pending_operator().is_none());

        // `fg` finds 'g' instead of entering Goto.
        press(&mut app, KeyCode::Char('f'));
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.active_viewport().cursor_index(), 3);
        assert!(app.active_document().input.pending_operator().is_none());

        // `fK` finds 'K' instead of triggering hover.
        press(&mut app, KeyCode::Char('f'));
        press(&mut app, KeyCode::Char('K'));
        assert_eq!(app.active_viewport().cursor_index(), 4);
        assert!(app.active_document().hover_popup.is_none());

        // `3gg` jumps to line 3 (0-indexed line 2); `gg` returns to line 0.
        press(&mut app, KeyCode::Char('3'));
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(
            app.active_document().input.pending_operator(),
            Some(input::PendingOperator::Goto { count: Some(3) })
        );
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.active_document().current_hard_line(), 2);
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.active_document().current_hard_line(), 0);

        // `gd` invokes definition request (and reports unsupported capability when disabled).
        let (lsp_tx, _lsp_rx) = mpsc::channel();
        app.lsp.attach_channel_for_test(lsp_tx);
        app.active_document_mut().lsp.set_open_for_test(
            path_to_uri(&std::env::temp_dir().join("test.txt")).unwrap(),
            0,
        );
        app.lsp.set_capabilities_for_test(ServerCapabilities {
            definition_provider: Some(DefinitionProvider::Bool(false)),
            ..Default::default()
        });
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('d'));
        assert_eq!(
            app.active_document()
                .lsp_status_message
                .as_ref()
                .map(|(m, _)| m.as_str()),
            Some("Definition not supported by server")
        );

        // `gt` cycles to the next tab.
        let second_doc = EditorDocument::new(
            Buffer::editable("second.txt".to_string(), "two\n"),
            "two\n",
            80,
            24,
            false,
            "second.txt".to_string(),
        );
        app.editor_mut().unwrap().push(second_doc);
        assert_eq!(app.editor().unwrap().active_index(), 0);
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(app.editor().unwrap().active_index(), 1);
    }

    fn type_chars(app: &mut App, text: &str) {
        for ch in text.chars() {
            press(app, KeyCode::Char(ch));
        }
    }

    #[test]
    fn editor_shared_search_keymap_and_visual_yank() {
        let mut search = test_app("one two one two");
        press(&mut search, KeyCode::Char('/'));
        type_chars(&mut search, "one");
        press(&mut search, KeyCode::Enter);
        assert_eq!(search.active_viewport().cursor_index(), 8);
        press(&mut search, KeyCode::Char('n'));
        assert_eq!(search.active_viewport().cursor_index(), 0);
        press(&mut search, KeyCode::Char('N'));
        assert_eq!(search.active_viewport().cursor_index(), 8);

        let mut visual = test_app("abcdef");
        press(&mut visual, KeyCode::Char('v'));
        assert!(matches!(visual.active_document().mode, Mode::Visual));
        type_chars(&mut visual, "2l");
        assert_eq!(visual.active_viewport().cursor_index(), 2);
        press(&mut visual, KeyCode::Char('y'));
        assert!(matches!(visual.active_document().mode, Mode::Normal));
        assert_eq!(visual.active_document().yank_buffer, "abc");
        assert!(!visual.active_document().yank_is_linewise);
    }

    #[test]
    fn normal_mode_empty_line_navigation_and_insert_stays_on_empty_line() {
        let mut app = test_app("abc\n\ndef");
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.active_viewport().cursor_index(), 4);
        assert_eq!(app.active_document().current_hard_line(), 1);

        for key in ['0', '$', '^'] {
            press(&mut app, KeyCode::Char(key));
            assert_eq!(
                app.active_viewport().cursor_index(),
                4,
                "pressing '{key}' on empty line must not advance past '\\n'"
            );
            assert_eq!(app.active_document().current_hard_line(), 1);
        }

        press(&mut app, KeyCode::Char('i'));
        press(&mut app, KeyCode::Char('X'));
        assert_eq!(buffer_text(&app), "abc\nX\ndef");
        assert_eq!(app.active_viewport().cursor_index(), 5);

        let mut crlf = test_app("abc\r\n\r\ndef");
        press(&mut crlf, KeyCode::Char('j'));
        assert_eq!(crlf.active_viewport().cursor_index(), 5);
        press(&mut crlf, KeyCode::Char('$'));
        assert_eq!(crlf.active_viewport().cursor_index(), 5);
        press(&mut crlf, KeyCode::Char('i'));
        press(&mut crlf, KeyCode::Char('Y'));
        assert_eq!(buffer_text(&crlf), "abc\r\nY\r\ndef");
    }

    #[test]
    fn enter_and_open_line_at_bottom_row_preserve_hard_line_queried_invariant() {
        let mut content = String::new();
        for i in 0..50 {
            let _ = writeln!(content, "line-{i:02}");
        }
        let mut app = test_app(&content);

        for _ in 0..23 {
            press(&mut app, KeyCode::Char('j'));
        }
        assert_eq!(app.active_document().current_hard_line(), 23);
        assert_eq!(app.active_viewport().row_number(), 23);

        press(&mut app, KeyCode::Char('o'));
        assert_eq!(app.active_document().current_hard_line(), 24);
        assert_eq!(app.active_viewport().row_number(), 0);

        let vp = app.active_viewport();
        let remaining_render = vp
            .render_lines()
            .len()
            .saturating_sub(vp.top_visible_line().pos_into_render_lines);
        assert!(
            remaining_render >= vp.height(),
            "expected viewport to be filled below row 0, got only {remaining_render} rows"
        );
        let top_hard = vp.top_visible_line().hard_line_info.hard_line_no;
        assert_eq!(top_hard, 24);
        assert_eq!(top_hard + vp.no_of_hard_lines_queried(), 49);

        app.set_fs(crate::fs::MemoryFs::new());
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.active_document().current_hard_line(), 25);
        let (_, line_text, _) = app.current_line_parts();
        assert_eq!(line_text, "line-24\n");

        let mut app2 = test_app(&content);
        for _ in 0..23 {
            press(&mut app2, KeyCode::Char('j'));
        }
        press(&mut app2, KeyCode::Char('$'));
        press(&mut app2, KeyCode::Char('a'));
        press(&mut app2, KeyCode::Enter);
        assert_eq!(app2.active_document().current_hard_line(), 24);
        press(&mut app2, KeyCode::Down);
        assert_eq!(app2.active_document().current_hard_line(), 25);
        let (_, line_text2, _) = app2.current_line_parts();
        assert_eq!(line_text2, "line-24\n");
    }

    #[test]
    fn paste_yank_handles_last_line_linewise_and_empty_line_charwise() {
        let mut app = test_app("first\nsecond");
        press(&mut app, KeyCode::Char('j'));
        type_chars(&mut app, "yy");
        press(&mut app, KeyCode::Char('p'));
        assert_eq!(buffer_text(&app), "first\nsecond\nsecond");
        assert_eq!(app.active_document().current_hard_line(), 2);
        assert_eq!(app.active_viewport().cursor_index(), 13);

        let mut many = String::new();
        for i in 0..12 {
            let _ = writeln!(many, "row{i:02}");
        }
        let (_tx, rx) = mpsc::channel();
        let mut scroll_app = App::with_viewport(&many, 40, 5, false, "scroll.txt".to_string(), rx);
        scroll_app
            .active_document_mut()
            .compute_line_starts_with_no_wrap();
        type_chars(&mut scroll_app, "yy");
        for _ in 0..4 {
            press(&mut scroll_app, KeyCode::Char('j'));
        }
        assert_eq!(scroll_app.active_document().current_hard_line(), 4);
        press(&mut scroll_app, KeyCode::Char('p'));
        assert_eq!(scroll_app.active_document().current_hard_line(), 5);
        let (_, pasted_line, rel) = scroll_app.current_line_parts();
        assert_eq!(pasted_line, "row00\n");
        assert_eq!(rel, 0);

        let mut empty_app = test_app("abc\n\ndef");
        press(&mut empty_app, KeyCode::Char('v'));
        press(&mut empty_app, KeyCode::Char('y'));
        assert_eq!(empty_app.active_document().yank_buffer, "a");
        assert!(!empty_app.active_document().yank_is_linewise);
        press(&mut empty_app, KeyCode::Char('j'));
        assert_eq!(empty_app.active_viewport().cursor_index(), 4);
        press(&mut empty_app, KeyCode::Char('p'));
        assert_eq!(buffer_text(&empty_app), "abc\na\ndef");
        assert_eq!(empty_app.active_document().current_hard_line(), 1);
        assert_eq!(empty_app.active_viewport().cursor_index(), 4);

        let mut crlf_app = test_app("abc\r\n\r\ndef");
        press(&mut crlf_app, KeyCode::Char('v'));
        press(&mut crlf_app, KeyCode::Char('y'));
        press(&mut crlf_app, KeyCode::Char('j'));
        assert_eq!(crlf_app.active_viewport().cursor_index(), 5);
        press(&mut crlf_app, KeyCode::Char('p'));
        assert_eq!(buffer_text(&crlf_app), "abc\r\na\r\ndef");
        assert_eq!(crlf_app.active_document().current_hard_line(), 1);
        assert_eq!(crlf_app.active_viewport().cursor_index(), 5);
    }

    #[test]
    fn paste_yank_preserves_yank_buffer_without_cloning() {
        let mut linewise = test_app("alpha\nbeta");
        type_chars(&mut linewise, "yy");
        press(&mut linewise, KeyCode::Char('p'));
        assert_eq!(linewise.active_document().yank_buffer, "alpha\n");
        assert_eq!(buffer_text(&linewise), "alpha\nalpha\nbeta");

        let mut last_line = test_app("alpha\nbeta");
        press(&mut last_line, KeyCode::Char('j'));
        type_chars(&mut last_line, "yy");
        press(&mut last_line, KeyCode::Char('p'));
        assert_eq!(last_line.active_document().yank_buffer, "beta\n");
        assert_eq!(buffer_text(&last_line), "alpha\nbeta\nbeta");

        let mut charwise = test_app("abc");
        press(&mut charwise, KeyCode::Char('v'));
        press(&mut charwise, KeyCode::Char('y'));
        press(&mut charwise, KeyCode::Char('p'));
        assert_eq!(charwise.active_document().yank_buffer, "a");
        assert_eq!(buffer_text(&charwise), "aabc");
    }

    #[test]
    fn delete_last_line_in_crlf_file_removes_preceding_crlf() {
        let mut app = test_app("first\r\nsecond");
        press(&mut app, KeyCode::Char('j'));
        type_chars(&mut app, "dd");
        assert_eq!(buffer_text(&app), "first");
        assert_eq!(app.active_document().yank_buffer, "second\n");
    }
}
