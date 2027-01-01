use std::{io, ops::Range, path::Path};

use gen_lsp_types::{
    CompletionItemTextEdit, CompletionTriggerKind, InsertTextFormat, InsertTextMode,
};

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

    fn record_yank(&mut self, text: String, style: YankStyle) {
        let is_linewise = style == YankStyle::Linewise;
        if let Err(err) = self.clipboard.write_text(&text) {
            self.set_lsp_status(
                format!("Clipboard unavailable: {err}"),
                MessageType::Warning,
            );
        }
        self.last_yank = Some(YankRecord {
            text: text.clone(),
            style,
        });
        let doc = self.active_document_mut();
        doc.yank_buffer = text;
        doc.yank_is_linewise = is_linewise;
    }

    fn yank_line_range(&mut self, range: Range<usize>) {
        let len = range.end.saturating_sub(range.start);
        let mut yanked = String::with_capacity(len.saturating_add(1));
        if len > 0 {
            self.active_document()
                .tree()
                .get_sub_text(&mut yanked, range.start, len);
        }
        if !yanked.ends_with('\n') {
            yanked.push('\n');
        }
        self.record_yank(yanked, YankStyle::Linewise);
    }

    pub(super) fn yank_current_line(&mut self) {
        let range = self.current_line_byte_range();
        self.yank_line_range(range);
    }

    pub(super) fn delete_current_line(&mut self) {
        let line_no = self.active_document().current_hard_line();
        let total_lines = self.active_document().tree().get_line_feed_count() + 1;
        let line_range = self.current_line_byte_range();
        self.yank_line_range(line_range.clone());

        let mut delete_range = line_range;
        if line_no + 1 == total_lines
            && line_no > 0
            && let Some(prev_lf) = delete_range.start.checked_sub(1)
        {
            delete_range.start = prev_lf;
            if let Some(prev_cr) = prev_lf.checked_sub(1)
                && self
                    .active_document()
                    .tree()
                    .get_bytes_starting_at(prev_cr)
                    .first()
                    == Some(&b'\r')
            {
                delete_range.start = prev_cr;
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

    fn resolve_clipboard_paste(&self, raw: String) -> Option<(String, YankStyle)> {
        if raw.is_empty() {
            return None;
        }
        if let Some(last) = &self.last_yank
            && raw == last.text
        {
            return Some((raw, last.style));
        }
        let doc = self.active_document();
        if raw == doc.yank_buffer {
            let style = if doc.yank_is_linewise {
                YankStyle::Linewise
            } else {
                YankStyle::Charwise
            };
            return Some((raw, style));
        }
        let normalized = normalize_pasted_multiline(&raw);
        if normalized.is_empty() {
            return None;
        }
        if let Some(last) = &self.last_yank
            && normalized == last.text
        {
            return Some((normalized, last.style));
        }
        let style = if normalized.ends_with('\n') {
            YankStyle::Linewise
        } else {
            YankStyle::Charwise
        };
        Some((normalized, style))
    }

    fn insert_pasted_text(&mut self, yanked: &str, style: YankStyle) {
        match style {
            YankStyle::Linewise => {
                let line_range = self.current_line_byte_range();
                let line_no = self.active_document().current_hard_line();
                let total_lines = self.active_document().tree().get_line_feed_count() + 1;
                let target_cursor = if line_no + 1 < total_lines {
                    self.insert(line_range.end, yanked);
                    line_range.end
                } else {
                    let payload = format!("\n{}", yanked.trim_end_matches('\n'));
                    self.insert(line_range.end, &payload);
                    line_range.end.saturating_add(1)
                };
                let target_cursor = target_cursor.min(self.active_document().tree().get_tree_len());
                self.jump_to_byte_offset(target_cursor);
            }
            YankStyle::Charwise => {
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
                self.insert(insert_offset, yanked);
                self.fix_normal_cursor_after_mutation();
            }
        }
    }

    /// Resolves the next paste payload (preferring the system clipboard, then
    /// the active document's yank buffer, then the workspace's `last_yank`) and
    /// passes it to `apply`.
    fn with_paste_payload(&mut self, apply: impl FnOnce(&mut Self, &str, YankStyle)) {
        let read_err = match self.clipboard.read_text() {
            Ok(Some(raw)) => {
                if let Some((yanked, style)) = self.resolve_clipboard_paste(raw) {
                    apply(self, &yanked, style);
                    return;
                }
                None
            }
            Ok(None) => None,
            Err(err) => Some(err),
        };

        if !self.active_document().yank_buffer.is_empty() {
            let yanked = std::mem::take(&mut self.active_document_mut().yank_buffer);
            let style = if self.active_document().yank_is_linewise {
                YankStyle::Linewise
            } else {
                YankStyle::Charwise
            };
            apply(self, &yanked, style);
            self.active_document_mut().yank_buffer = yanked;
            return;
        }

        if let Some(last) = self.last_yank.take() {
            if !last.text.is_empty() {
                apply(self, &last.text, last.style);
            }
            self.last_yank = Some(last);
            return;
        }

        if let Some(err) = read_err {
            self.set_lsp_status(
                format!("Clipboard unavailable: {err}"),
                MessageType::Warning,
            );
        }
    }

    pub(super) fn paste_yank(&mut self) {
        self.with_paste_payload(Self::insert_pasted_text);
    }

    pub(super) fn replace_visual_selection_with_paste(&mut self, replacement: &str) {
        let range = self.visual_selection_range().unwrap_or_else(|| {
            let cursor = self.active_viewport().cursor_index();
            cursor..cursor
        });
        let end_offset = replacement.len();
        self.apply_byte_edits(
            vec![ByteEdit {
                start: range.start,
                end: range.end,
                new_text: replacement.to_string(),
            }],
            CursorPlacement::EditOffset {
                edit_index: 0,
                byte_offset: end_offset,
            },
        );
        self.fix_normal_cursor_after_mutation();
        self.exit_visual_mode();
    }

    pub(super) fn paste_over_visual_selection(&mut self) {
        self.with_paste_payload(|app, yanked, _style| {
            app.replace_visual_selection_with_paste(yanked);
        });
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
            self.refresh_git_branch();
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
    fn line_indent_at_byte_offset(&self, byte_offset: usize) -> String {
        let tree = self.active_document().tree();
        let clamped = byte_offset.min(tree.get_tree_len());
        let (line_no, _) = tree.get_line_and_offset_at(clamped);
        let mut line_text = String::new();
        tree.get_line_text(line_no, &mut line_text);
        line_text
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect()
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
        let (start, end, raw_text) = match item.text_edit {
            Some(CompletionItemTextEdit::TextEdit(edit)) => (
                self.lsp_position_to_byte_offset(edit.range.start),
                self.lsp_position_to_byte_offset(edit.range.end),
                edit.new_text,
            ),
            Some(CompletionItemTextEdit::InsertReplaceEdit(edit)) => (
                self.lsp_position_to_byte_offset(edit.replace.start),
                self.lsp_position_to_byte_offset(edit.replace.end),
                edit.new_text,
            ),
            None => {
                let insert_str = item.insert_text.unwrap_or(item.label);
                let prefix_len = self.identifier_prefix_at_cursor().len();
                let cursor = self.active_viewport().cursor_index();
                let start = cursor.saturating_sub(prefix_len);
                (start, cursor, insert_str)
            }
        };
        let (new_text, snippet_cursor_offset) = if item.insert_text_format
            == Some(InsertTextFormat::Snippet)
        {
            let mut expanded = completion::expand_lsp_snippet(&raw_text);
            if expanded.text.contains('\n') && item.insert_text_mode != Some(InsertTextMode::AsIs) {
                let indent = self.line_indent_at_byte_offset(start);
                expanded = completion::indent_multiline_snippet(expanded, &indent);
            }
            (expanded.text, Some(expanded.cursor_offset))
        } else {
            (raw_text, None)
        };
        let main_start = start.min(end);
        let main_edit = ByteEdit {
            start,
            end,
            new_text,
        };
        let mut byte_edits =
            Vec::with_capacity(1 + item.additional_text_edits.as_ref().map_or(0, Vec::len));
        byte_edits.push(main_edit);
        if let Some(additional_edits) = item.additional_text_edits {
            byte_edits.extend(self.text_edits_to_byte_edits(&additional_edits));
        }
        let placement = match snippet_cursor_offset {
            Some(byte_offset) => CursorPlacement::EditOffset {
                edit_index: 0,
                byte_offset,
            },
            None => CursorPlacement::TrackByteOffset,
        };
        let apply_outcome = self.apply_byte_edits(byte_edits, placement);
        if apply_outcome == ApplyEditsOutcome::NoOp
            && let Some(byte_offset) = snippet_cursor_offset
        {
            self.jump_to_byte_offset(main_start.saturating_add(byte_offset));
        }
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
                self.record_yank(text, YankStyle::Charwise);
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

    pub(super) fn exit_visual_mode(&mut self) {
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
        self.record_yank(yanked, YankStyle::Charwise);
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
                self.autosave_on_normal_mode();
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
                    self.autosave_on_normal_mode();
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
                KeyCode::Char('p' | 'P') => {
                    self.paste_over_visual_selection();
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
                self.record_yank(text, YankStyle::Charwise);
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

    fn apply_jumplist_line_edits(&mut self, buffer_id: BufferId, line_edits: &LineEdits) {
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
    pub(super) fn dispatch_document_mutation(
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
mod tests;
