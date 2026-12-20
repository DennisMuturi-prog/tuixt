use std::{fs, io, ops::Range};

use crossterm::{cursor::SetCursorStyle, execute};

use super::*;

impl App {
    pub fn save_file(&mut self) -> io::Result<()> {
        if self.file_path.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no file path specified",
            ));
        }
        let mut content = String::with_capacity(self.piece_tree.get_tree_len());
        self.piece_tree.get_text(&mut content);
        let target = std::path::Path::new(&self.file_path);
        let tmp_name = format!(
            ".{}.tuixt-tmp-{}",
            target
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file"),
            std::process::id()
        );
        let tmp_path = target.with_file_name(tmp_name);
        if let Err(err) =
            fs::write(&tmp_path, &content).and_then(|()| fs::rename(&tmp_path, target))
        {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        self.dirty = false;
        self.lsp_did_save(content);
        Ok(())
    }
    pub(super) fn accept_selected_completion(&mut self) {
        let old = std::mem::replace(&mut self.completion, CompletionUiState::Closed);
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
        self.completion_resolve_started_at = None;
        self.completion_popup_inner_width = None;
        if had_pending_resolve && let Some(ref tx) = self.to_lsp_tx {
            let _ = tx.send(ToLspMessage::Cancel(LspRequestKind::CompletionResolve));
        }
        let Some(&item_idx) = state.filtered_indices.get(state.selected) else {
            return;
        };
        let Some(item) = state.all_items.get(item_idx).cloned() else {
            return;
        };
        let main_edit = match &item.text_edit {
            Some(CompletionItemTextEdit::TextEdit(edit)) => {
                TextEdit::new(edit.range, edit.new_text.clone())
            }
            Some(CompletionItemTextEdit::InsertReplaceEdit(edit)) => {
                TextEdit::new(edit.replace, edit.new_text.clone())
            }
            None => {
                let insert_str = item
                    .insert_text
                    .as_deref()
                    .unwrap_or(&item.label)
                    .to_string();
                let prefix_len = self.identifier_prefix_at_cursor().len();
                let start = self.index.saturating_sub(prefix_len);
                TextEdit::new(
                    LspRange::new(
                        self.byte_offset_to_lsp_position(start),
                        self.byte_offset_to_lsp_position(self.index),
                    ),
                    insert_str,
                )
            }
        };
        let mut edits =
            Vec::with_capacity(1 + item.additional_text_edits.as_ref().map_or(0, Vec::len));
        edits.push(main_edit);
        if let Some(additional_edits) = item.additional_text_edits.as_ref() {
            edits.extend(additional_edits.iter().cloned());
        }
        self.apply_text_edits(&edits, false);
    }
    pub(super) fn handle_key_event(&mut self, key: event::KeyEvent) -> io::Result<()> {
        if key.kind == event::KeyEventKind::Release {
            return Ok(());
        }
        if self.close_tab_confirm {
            return self.handle_close_tab_confirm_key(key);
        }
        if self.explorer.open {
            return self.handle_explorer_key(key);
        }
        if self.screen == Screen::Init {
            return self.handle_init_screen_key(key);
        }
        if let Some(mut request) = self.show_message_request.take() {
            let mut respond: Option<Option<MessageActionItem>> = None;
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => respond = Some(None),
                KeyCode::Up | KeyCode::Char('k') if !request.actions.is_empty() => {
                    request.selected = if request.selected == 0 {
                        request.actions.len() - 1
                    } else {
                        request.selected - 1
                    };
                }
                KeyCode::Down | KeyCode::Char('j') if !request.actions.is_empty() => {
                    request.selected = (request.selected + 1) % request.actions.len();
                }
                KeyCode::Enter => {
                    respond = Some(request.actions.get(request.selected).cloned());
                }
                KeyCode::Char(ch) if ch.is_ascii_digit() => {
                    if let Some(idx) = ch.to_digit(10).map(|d| d as usize)
                        && idx > 0
                        && idx <= request.actions.len()
                    {
                        respond = Some(request.actions.get(idx - 1).cloned());
                    }
                }
                _ => {}
            }
            match respond {
                Some(action) => {
                    if let Some(ref tx) = self.to_lsp_tx {
                        let value = action
                            .as_ref()
                            .and_then(|item| serde_json::to_value(item).ok())
                            .unwrap_or(serde_json::Value::Null);
                        let _ =
                            tx.send(ToLspMessage::Response(Response::new_ok(request.id, value)));
                    }
                    return Ok(());
                }
                None => {
                    if !matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
                        self.show_message_request = Some(request);
                        return Ok(());
                    }
                    return Ok(());
                }
            }
        }
        match self.mode {
            Mode::Normal => {
                if self.hover_popup.is_some() {
                    let close = matches!(
                        key.code,
                        KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('K')
                    );
                    if close {
                        self.hover_popup = None;
                    } else if let Some(ref mut popup) = self.hover_popup {
                        match key.code {
                            KeyCode::Char('j') | KeyCode::Down => {
                                popup.scroll = popup.scroll.saturating_add(1);
                            }
                            KeyCode::Char('k') | KeyCode::Up => {
                                popup.scroll = popup.scroll.saturating_sub(1);
                            }
                            KeyCode::PageDown => {
                                popup.scroll = popup.scroll.saturating_add(10);
                            }
                            KeyCode::PageUp => {
                                popup.scroll = popup.scroll.saturating_sub(10);
                            }
                            KeyCode::Char('d') if key.modifiers == KeyModifiers::CONTROL => {
                                popup.scroll = popup.scroll.saturating_add(10);
                            }
                            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                                popup.scroll = popup.scroll.saturating_sub(10);
                            }
                            _ => {}
                        }
                    }
                    return Ok(());
                }
                if let CodeActionUiState::Open(ref mut state) = self.code_actions {
                    const MAX_VISIBLE: usize = 10;
                    match key.code {
                        KeyCode::Down | KeyCode::Char('j') => {
                            let len = state.actions.len();
                            if len > 0 {
                                state.selected = (state.selected + 1) % len;
                                if state.selected < state.scroll_offset {
                                    state.scroll_offset = state.selected;
                                } else if state.selected >= state.scroll_offset + MAX_VISIBLE {
                                    state.scroll_offset = state.selected - (MAX_VISIBLE - 1);
                                }
                            }
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            let len = state.actions.len();
                            if len > 0 {
                                state.selected = if state.selected == 0 {
                                    len - 1
                                } else {
                                    state.selected - 1
                                };
                                if state.selected < state.scroll_offset {
                                    state.scroll_offset = state.selected;
                                } else if state.selected >= state.scroll_offset + MAX_VISIBLE {
                                    state.scroll_offset = state.selected - (MAX_VISIBLE - 1);
                                }
                            }
                        }
                        KeyCode::Enter => {
                            self.apply_selected_code_action();
                        }
                        KeyCode::Esc | KeyCode::Char('q') => {
                            self.code_actions = CodeActionUiState::Closed;
                        }
                        _ => {}
                    }
                    return Ok(());
                }
                if matches!(self.code_actions, CodeActionUiState::Pending { .. }) {
                    if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
                        self.cancel_pending_code_actions();
                    }
                    return Ok(());
                }
                if !matches!(self.code_actions, CodeActionUiState::Pending { .. }) {
                    self.lsp_status_message = None;
                }
                if let Some(op) = self.pending_operator.take() {
                    match (op, key.code) {
                        (PendingOperator::Delete, KeyCode::Char('d')) => {
                            self.delete_current_line();
                        }
                        (PendingOperator::Yank, KeyCode::Char('y')) => {
                            self.yank_current_line();
                        }
                        (PendingOperator::NextBracket, KeyCode::Char('d')) => {
                            self.jump_to_diagnostic(true);
                        }
                        (PendingOperator::PrevBracket, KeyCode::Char('d')) => {
                            self.jump_to_diagnostic(false);
                        }
                        (PendingOperator::Leader, KeyCode::Char('l')) => {
                            self.pending_operator = Some(PendingOperator::LeaderLsp);
                        }
                        (PendingOperator::Leader, KeyCode::Char('e')) => {
                            self.open_file_explorer();
                        }
                        (PendingOperator::Leader, KeyCode::Char('c')) => {
                            self.request_close_current_tab();
                        }
                        (PendingOperator::LeaderLsp, KeyCode::Char('a')) => {
                            self.request_code_actions();
                        }
                        (PendingOperator::LeaderLsp, KeyCode::Char('f')) => {
                            self.request_formatting();
                        }
                        (PendingOperator::Goto, KeyCode::Char('d')) => {
                            self.request_definition();
                        }
                        (PendingOperator::Goto, KeyCode::Char('t')) => {
                            self.next_tab();
                        }
                        (PendingOperator::Goto, KeyCode::Char('T')) => {
                            self.prev_tab();
                        }
                        _ => {}
                    }
                    return Ok(());
                }
                match key.code {
                    KeyCode::Char(' ') if key.modifiers.is_empty() => {
                        self.pending_operator = Some(PendingOperator::Leader);
                    }
                    KeyCode::Char('g') => {
                        self.pending_operator = Some(PendingOperator::Goto);
                    }
                    KeyCode::Char('K') => {
                        self.request_hover();
                    }
                    KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::SHIFT) => {
                        self.request_hover();
                    }
                    KeyCode::Char('i') => {
                        self.mode = Mode::Insert;
                        execute!(std::io::stdout(), SetCursorStyle::BlinkingBar)?;
                    }
                    KeyCode::Char('a') => {
                        let line_width = self.render_lines
                            [self.top_visible_line.pos_into_render_lines + self.row_number]
                            .width;
                        if self.line_column < line_width {
                            self.move_right();
                            self.col_hint = self.line_column;
                            self.compute_new_horizontal_start_line();
                        }
                        self.mode = Mode::Insert;
                        execute!(std::io::stdout(), SetCursorStyle::BlinkingBar)?;
                    }
                    KeyCode::Char('v') => {
                        self.start_of_visual_highlight = self.index;
                        self.mode = Mode::Visual;
                    }
                    KeyCode::Char('d') => {
                        self.pending_operator = Some(PendingOperator::Delete);
                    }
                    KeyCode::Char('y') => {
                        self.pending_operator = Some(PendingOperator::Yank);
                    }
                    KeyCode::Char(']') => {
                        self.pending_operator = Some(PendingOperator::NextBracket);
                    }
                    KeyCode::Char('[') => {
                        self.pending_operator = Some(PendingOperator::PrevBracket);
                    }
                    KeyCode::Char('u') => {
                        self.undo();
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
                        if self.dirty {
                            self.mode = Mode::Exiting;
                        } else {
                            self.lsp_did_close();
                            self.exit = true;
                            return Ok(());
                        }
                    }
                    KeyCode::Char('r') if key.modifiers == KeyModifiers::CONTROL => {
                        self.redo();
                    }
                    KeyCode::Char('s') if key.modifiers == KeyModifiers::CONTROL => {
                        match self.save_file() {
                            Ok(()) => self.set_lsp_status("Saved", MessageType::Info),
                            Err(err) => self
                                .set_lsp_status(format!("Save failed: {err}"), MessageType::Error),
                        }
                    }
                    KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::Home
                    | KeyCode::End
                    | KeyCode::Char('h' | 'j' | 'k' | 'l' | '0' | '$') => {
                        self.handle_normal_navigation(key.code);
                    }
                    _ => {}
                }
            }
            Mode::Visual => {
                if let CodeActionUiState::Open(ref mut state) = self.code_actions {
                    const MAX_VISIBLE: usize = 10;
                    match key.code {
                        KeyCode::Down | KeyCode::Char('j') => {
                            let len = state.actions.len();
                            if len > 0 {
                                state.selected = (state.selected + 1) % len;
                                if state.selected < state.scroll_offset {
                                    state.scroll_offset = state.selected;
                                } else if state.selected >= state.scroll_offset + MAX_VISIBLE {
                                    state.scroll_offset = state.selected - (MAX_VISIBLE - 1);
                                }
                            }
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            let len = state.actions.len();
                            if len > 0 {
                                state.selected = if state.selected == 0 {
                                    len - 1
                                } else {
                                    state.selected - 1
                                };
                                if state.selected < state.scroll_offset {
                                    state.scroll_offset = state.selected;
                                } else if state.selected >= state.scroll_offset + MAX_VISIBLE {
                                    state.scroll_offset = state.selected - (MAX_VISIBLE - 1);
                                }
                            }
                        }
                        KeyCode::Enter => {
                            self.apply_selected_code_action();
                            if !matches!(
                                self.code_actions,
                                CodeActionUiState::Pending {
                                    resolving: true,
                                    ..
                                }
                            ) {
                                self.mode = Mode::Normal;
                            }
                        }
                        KeyCode::Esc | KeyCode::Char('q') => {
                            self.code_actions = CodeActionUiState::Closed;
                        }
                        _ => {}
                    }
                    return Ok(());
                }
                if matches!(self.code_actions, CodeActionUiState::Pending { .. }) {
                    if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
                        self.cancel_pending_code_actions();
                    }
                    return Ok(());
                }
                if !matches!(self.code_actions, CodeActionUiState::Pending { .. }) {
                    self.lsp_status_message = None;
                }
                if let Some(op) = self.pending_operator.take() {
                    match (op, key.code) {
                        (PendingOperator::Leader, KeyCode::Char('l')) => {
                            self.pending_operator = Some(PendingOperator::LeaderLsp);
                        }
                        (PendingOperator::Leader, KeyCode::Char('e')) => {
                            self.open_file_explorer();
                        }
                        (PendingOperator::Leader, KeyCode::Char('c')) => {
                            self.request_close_current_tab();
                        }
                        (PendingOperator::LeaderLsp, KeyCode::Char('a')) => {
                            self.request_code_actions();
                        }
                        (PendingOperator::LeaderLsp, KeyCode::Char('f')) => {
                            self.request_formatting();
                            self.mode = Mode::Normal;
                        }
                        (PendingOperator::Goto, KeyCode::Char('d')) => {
                            self.request_definition();
                            self.mode = Mode::Normal;
                        }
                        (PendingOperator::Goto, KeyCode::Char('t')) => {
                            self.next_tab();
                        }
                        (PendingOperator::Goto, KeyCode::Char('T')) => {
                            self.prev_tab();
                        }
                        _ => {}
                    }
                    return Ok(());
                }
                match key.code {
                    KeyCode::Char(' ') if key.modifiers.is_empty() => {
                        self.pending_operator = Some(PendingOperator::Leader);
                    }
                    KeyCode::Char('g') => {
                        self.pending_operator = Some(PendingOperator::Goto);
                    }
                    KeyCode::Esc | KeyCode::Char('v') => {
                        self.mode = Mode::Normal;
                    }
                    KeyCode::Char('d') | KeyCode::Char('x') | KeyCode::Backspace => {
                        if let Some(range) = self.visual_selection_range()
                            && !range.is_empty()
                        {
                            let mut yanked = String::new();
                            self.piece_tree.get_sub_text(
                                &mut yanked,
                                range.start,
                                range.len(),
                            );
                            self.yank_buffer = yanked;
                            self.yank_is_linewise = false;
                            self.delete(range.start, range.len());
                            self.fix_normal_cursor_after_mutation();
                        }
                        self.mode = Mode::Normal;
                    }
                    KeyCode::Char('c') => {
                        if let Some(range) = self.visual_selection_range()
                            && !range.is_empty()
                        {
                            let mut yanked = String::new();
                            self.piece_tree.get_sub_text(
                                &mut yanked,
                                range.start,
                                range.len(),
                            );
                            self.yank_buffer = yanked;
                            self.yank_is_linewise = false;
                            self.delete(range.start, range.len());
                        }
                        self.mode = Mode::Insert;
                        execute!(std::io::stdout(), SetCursorStyle::BlinkingBar)?;
                    }
                    KeyCode::Char('y') => {
                        if let Some(range) = self.visual_selection_range()
                            && !range.is_empty()
                        {
                            let mut yanked = String::new();
                            self.piece_tree.get_sub_text(
                                &mut yanked,
                                range.start,
                                range.len(),
                            );
                            self.yank_buffer = yanked;
                            self.yank_is_linewise = false;
                        }
                        self.mode = Mode::Normal;
                    }
                    KeyCode::Char('s') if key.modifiers == KeyModifiers::CONTROL => {
                        match self.save_file() {
                            Ok(()) => self.set_lsp_status("Saved", MessageType::Info),
                            Err(err) => self
                                .set_lsp_status(format!("Save failed: {err}"), MessageType::Error),
                        }
                    }
                    KeyCode::Char('r') if key.modifiers == KeyModifiers::CONTROL => {
                        self.redo();
                    }
                    KeyCode::Char(open @ ('(' | '[' | '{' | '"')) => {
                        if let Some(close) = Self::matching_closing_pair(open) {
                            self.surround_visual_selection(open, close);
                        }
                    }
                    KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::Home
                    | KeyCode::End
                    | KeyCode::Char('h' | 'j' | 'k' | 'l' | '0' | '$') => {
                        self.handle_normal_navigation(key.code);
                    }
                    _ => {}
                }
            }
            Mode::Exiting => match key.code {
                KeyCode::Char('y') => {
                    if let Err(err) = self.save_file() {
                        self.set_lsp_status(format!("Save failed: {err}"), MessageType::Error);
                        self.mode = Mode::Normal;
                        return Ok(());
                    }
                    self.lsp_did_close();
                    self.exit = true;
                    return Ok(());
                }
                KeyCode::Char('n') | KeyCode::Char('q') => {
                    self.lsp_did_close();
                    self.exit = true;
                    return Ok(());
                }
                KeyCode::Esc => {
                    self.mode = Mode::Normal;
                }
                _ => {}
            },
            Mode::Insert => {
                if let CompletionUiState::Open(ref mut completion) = self.completion {
                    const MAX_VISIBLE: usize = 10;
                    match key.code {
                        KeyCode::Down => {
                            let len = completion.filtered_indices.len();
                            if len > 0 {
                                completion.selected = (completion.selected + 1) % len;
                                completion.doc_scroll = 0;
                                if completion.selected < completion.scroll_offset {
                                    completion.scroll_offset = completion.selected;
                                } else if completion.selected
                                    >= completion.scroll_offset + MAX_VISIBLE
                                {
                                    completion.scroll_offset =
                                        completion.selected - (MAX_VISIBLE - 1);
                                }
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
                                completion.doc_scroll = 0;
                                if completion.selected < completion.scroll_offset {
                                    completion.scroll_offset = completion.selected;
                                } else if completion.selected
                                    >= completion.scroll_offset + MAX_VISIBLE
                                {
                                    completion.scroll_offset =
                                        completion.selected - (MAX_VISIBLE - 1);
                                }
                            }
                            self.request_resolve_selected_completion();
                            return Ok(());
                        }
                        KeyCode::PageDown => {
                            completion.doc_scroll = completion.doc_scroll.saturating_add(4);
                            return Ok(());
                        }
                        KeyCode::PageUp => {
                            completion.doc_scroll = completion.doc_scroll.saturating_sub(4);
                            return Ok(());
                        }
                        KeyCode::Enter | KeyCode::Tab => {
                            self.accept_selected_completion();
                            return Ok(());
                        }
                        KeyCode::Esc => {
                            let pending_resolve = completion.pending_resolve_idx.is_some();
                            if pending_resolve && let Some(ref tx) = self.to_lsp_tx {
                                let _ = tx
                                    .send(ToLspMessage::Cancel(LspRequestKind::CompletionResolve));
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
                        if self.line_column > 0 {
                            self.move_left();
                            self.col_hint = self.line_column;
                            self.compute_new_horizontal_start_line();
                        }
                        self.mode = Mode::Normal;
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
                            Err(err) => self
                                .set_lsp_status(format!("Save failed: {err}"), MessageType::Error),
                        }
                    }
                    KeyCode::Char(value) => {
                        self.handle_insert_char(value);
                    }
                    KeyCode::Left => {
                        self.close_completion();
                        if self.index == 0 {
                            return Ok(());
                        }
                        if self.row_number == 0
                            && self.line_column == 0
                            && self.top_visible_line.pos_into_render_lines == 0
                            && (self.top_visible_line.hard_line_info.hard_line_no as i32 - 1) >= 0
                        {
                            self.top_visible_line.hard_line_info.hard_line_no -= 1;
                            self.no_of_hard_lines_queried += 1;
                            self.buffer_start_index = self.piece_tree.get_start_offset_of_a_line(
                                self.top_visible_line.hard_line_info.hard_line_no,
                            );
                            self.top_visible_line.hard_line_info.pos_into_render_lines = 0;
                            self.top_visible_line.hard_line_info.start_idx_in_global_buf =
                                self.buffer_start_index;
                            self.refresh_content_for_current_visible_window();
                            if matches!(self.render_lines[0].line_type, LineType::Independent) {
                                self.line_column = self.render_lines[0].width;
                            } else {
                                for (i, line) in self.render_lines.iter().enumerate() {
                                    if matches!(line.line_type, LineType::End) {
                                        self.top_visible_line.pos_into_render_lines = i;
                                        break;
                                    }
                                }
                                self.line_column = self.render_lines
                                    [self.top_visible_line.pos_into_render_lines]
                                    .width;
                            }
                            self.index -= 1;
                            if self.prev_byte_is_cr(self.index) {
                                self.index -= 1;
                            }
                        } else if self.row_number == 0
                            && self.line_column == 0
                            && (self.top_visible_line.pos_into_render_lines as i32 - 1) >= 0
                        {
                            self.top_visible_line.pos_into_render_lines -= 1;
                            self.line_column = self.render_lines
                                [self.top_visible_line.pos_into_render_lines]
                                .width;
                            if matches!(
                                self.render_lines[self.top_visible_line.pos_into_render_lines]
                                    .line_type,
                                LineType::Independent
                            ) || matches!(
                                self.render_lines[self.top_visible_line.pos_into_render_lines]
                                    .line_type,
                                LineType::End
                            ) {
                                self.top_visible_line.hard_line_info.hard_line_no -= 1;
                                self.no_of_hard_lines_queried += 1;
                                self.top_visible_line.hard_line_info.start_idx_in_global_buf =
                                    self.piece_tree.get_start_offset_of_a_line(
                                        self.top_visible_line.hard_line_info.hard_line_no,
                                    );
                                if matches!(
                                    self.render_lines[self.top_visible_line.pos_into_render_lines]
                                        .line_type,
                                    LineType::End
                                ) {
                                    let mut i = self.top_visible_line.pos_into_render_lines;
                                    while i > 0 {
                                        match self.render_lines[i].line_type {
                                            LineType::Independent
                                            | LineType::Start
                                            | LineType::Empty => {
                                                break;
                                            }
                                            LineType::Between | LineType::End => {
                                                i -= 1;
                                            }
                                        }
                                    }
                                    self.top_visible_line.hard_line_info.pos_into_render_lines = i;
                                } else {
                                    self.top_visible_line.hard_line_info.pos_into_render_lines =
                                        self.top_visible_line.pos_into_render_lines;
                                }

                                self.index -= 1;
                                if self.prev_byte_is_cr(self.index) {
                                    self.index -= 1;
                                }
                            }
                        } else if self.line_column == 0 {
                            self.row_number -= 1;
                            self.line_column = self.render_lines
                                [self.top_visible_line.pos_into_render_lines + self.row_number]
                                .width;
                            if matches!(
                                self.render_lines
                                    [self.top_visible_line.pos_into_render_lines + self.row_number]
                                    .line_type,
                                LineType::End
                            ) || matches!(
                                self.render_lines
                                    [self.top_visible_line.pos_into_render_lines + self.row_number]
                                    .line_type,
                                LineType::Independent
                            ) {
                                self.index -= 1;
                                if self.prev_byte_is_cr(self.index) {
                                    self.index -= 1;
                                }
                            }
                        } else {
                            self.move_left();
                        }
                        self.col_hint = self.line_column;
                        self.compute_new_horizontal_start_line();
                    }
                    KeyCode::Right => {
                        if self.index == self.piece_tree.get_tree_len() {
                            return Ok(());
                        }
                        if self.line_column
                            >= self.render_lines
                                [self.top_visible_line.pos_into_render_lines + self.row_number]
                                .width
                            && self.row_number + 1 >= self.window_height
                        {
                            if self.top_visible_line.pos_into_render_lines + self.window_height
                                < self.render_lines.len()
                            {
                                self.line_column = 0;
                                self.top_visible_line.pos_into_render_lines += 1;
                                if matches!(
                                    self.render_lines[self.top_visible_line.pos_into_render_lines
                                        + self.row_number
                                        - 1]
                                    .line_type,
                                    LineType::End
                                ) || matches!(
                                    self.render_lines[self.top_visible_line.pos_into_render_lines
                                        + self.row_number
                                        - 1]
                                    .line_type,
                                    LineType::Independent
                                ) {
                                    let local_index = self.index - self.buffer_start_index;
                                    if self.buffer.as_bytes()[local_index] == b'\r' {
                                        self.index += 2;
                                    } else {
                                        self.index += 1;
                                    }
                                }
                                if matches!(
                                    self.render_lines[self.top_visible_line.pos_into_render_lines]
                                        .line_type,
                                    LineType::Independent
                                ) || matches!(
                                    self.render_lines[self.top_visible_line.pos_into_render_lines]
                                        .line_type,
                                    LineType::Start
                                ) {
                                    self.top_visible_line.hard_line_info.hard_line_no += 1;
                                    self.no_of_hard_lines_queried =
                                        self.no_of_hard_lines_queried.saturating_sub(1);
                                    self.top_visible_line.hard_line_info.start_idx_in_global_buf =
                                        self.piece_tree.get_start_offset_of_a_line(
                                            self.top_visible_line.hard_line_info.hard_line_no,
                                        );
                                    self.top_visible_line.hard_line_info.pos_into_render_lines =
                                        self.top_visible_line.pos_into_render_lines;
                                }
                            } else if self.has_more_render_lines_available() {
                                self.fill_render_lines_for_viewport();
                                if self.top_visible_line.pos_into_render_lines + self.window_height
                                    < self.render_lines.len()
                                {
                                    self.line_column = 0;
                                    self.top_visible_line.pos_into_render_lines += 1;
                                    if matches!(
                                        self.render_lines[self
                                            .top_visible_line
                                            .pos_into_render_lines
                                            + self.row_number
                                            - 1]
                                        .line_type,
                                        LineType::End | LineType::Independent
                                    ) {
                                        let local_index = self.index - self.buffer_start_index;
                                        if local_index < self.buffer.len()
                                            && self.buffer.as_bytes()[local_index] == b'\r'
                                        {
                                            self.index += 2;
                                        } else {
                                            self.index += 1;
                                        }
                                    }
                                    if matches!(
                                        self.render_lines
                                            [self.top_visible_line.pos_into_render_lines]
                                            .line_type,
                                        LineType::Independent | LineType::Start
                                    ) {
                                        self.top_visible_line.hard_line_info.hard_line_no += 1;
                                        self.no_of_hard_lines_queried =
                                            self.no_of_hard_lines_queried.saturating_sub(1);
                                        self.top_visible_line
                                            .hard_line_info
                                            .start_idx_in_global_buf =
                                            self.piece_tree.get_start_offset_of_a_line(
                                                self.top_visible_line.hard_line_info.hard_line_no,
                                            );
                                        self.top_visible_line
                                            .hard_line_info
                                            .pos_into_render_lines =
                                            self.top_visible_line.pos_into_render_lines;
                                    }
                                }
                            }
                        } else if self.line_column
                            >= self.render_lines
                                [self.top_visible_line.pos_into_render_lines + self.row_number]
                                .width
                        {
                            if self.top_visible_line.pos_into_render_lines + self.row_number + 1
                                < self.render_lines.len()
                            {
                                self.row_number += 1;
                                self.line_column = 0;
                                if matches!(
                                    self.render_lines[self.top_visible_line.pos_into_render_lines
                                        + self.row_number
                                        - 1]
                                    .line_type,
                                    LineType::End
                                ) || matches!(
                                    self.render_lines[self.top_visible_line.pos_into_render_lines
                                        + self.row_number
                                        - 1]
                                    .line_type,
                                    LineType::Independent
                                ) {
                                    let local_index = self.index - self.buffer_start_index;
                                    if self.buffer.as_bytes()[local_index] == b'\r' {
                                        self.index += 2;
                                    } else {
                                        self.index += 1;
                                    }
                                }
                            } else {
                                return Ok(());
                            }
                        } else {
                            self.move_right();
                        }

                        self.col_hint = self.line_column;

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
            }
        }
        Ok(())
    }
    pub(super) fn visual_selection_range(&self) -> Option<Range<usize>> {
        if !matches!(self.mode, Mode::Visual) {
            return None;
        }
        let sel_start = min(self.start_of_visual_highlight, self.index);
        let sel_end_cursor = max(self.start_of_visual_highlight, self.index);
        let bytes = self.piece_tree.get_bytes_starting_at(sel_end_cursor);
        let end_char_len = std::str::from_utf8(bytes).map_or(0, |s| s.ceil_char_boundary(1));
        Some(sel_start..sel_end_cursor + end_char_len)
    }
    pub(super) fn snapshot(&self, edit: ByteEdit) -> UndoRedoState {
        UndoRedoState {
            index: self.index,
            top_visible_line: self.top_visible_line,
            edit,
        }
    }
    pub(super) fn reparse_syntax_tree(&mut self, edit: ByteEdit) {
        self.highlight_generation = self.highlight_generation.wrapping_add(1);
        let doc = &mut self.documents[self.active_document];
        let Document {
            parser,
            syntax_tree,
            piece_tree,
            ..
        } = doc;
        let (Some(parser), Some(syntax_tree)) = (parser.as_mut(), syntax_tree.as_mut()) else {
            return;
        };
        syntax_tree.edit(&InputEdit {
            start_byte: edit.start_byte,
            old_end_byte: edit.old_end_byte,
            new_end_byte: edit.new_end_byte,
            start_position: edit.start_position,
            old_end_position: edit.old_end_position,
            new_end_position: edit.new_end_position,
        });
        let old_tree = syntax_tree.clone();
        let new_tree = parser.parse_with_options(
            &mut |byte_offset: usize, _position: Point| -> &[u8] {
                piece_tree.get_bytes_starting_at(byte_offset)
            },
            Some(&old_tree),
            None,
        );
        *syntax_tree = new_tree.unwrap_or(old_tree);
    }
    pub(super) fn push_undo_state(&mut self, state: UndoRedoState) {
        if self.undo_states.len() >= crate::piece_tree::MAX_UNDO_HISTORY {
            self.undo_states.pop_front();
        }
        self.undo_states.push_back(state);
    }
    pub(super) fn push_redo_state(&mut self, state: UndoRedoState) {
        if self.redo_states.len() >= crate::piece_tree::MAX_UNDO_HISTORY {
            self.redo_states.pop_front();
        }
        self.redo_states.push_back(state);
    }
    pub(super) fn undo(&mut self) {
        self.piece_tree.undo();
        if let Some(previous) = self.undo_states.pop_back() {
            // The current state is the post-edit state, so it is what a
            // subsequent redo must restore.
            self.push_redo_state(self.snapshot(previous.edit));
            self.top_visible_line = previous.top_visible_line;
            self.buffer_start_index = previous
                .top_visible_line
                .hard_line_info
                .start_idx_in_global_buf;
            self.index = previous.index.min(self.piece_tree.get_tree_len());
            self.refresh_content_for_current_visible_window();
            self.compute_position_from_index_due_to_insertion();
            self.compute_new_horizontal_start_line();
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
        self.piece_tree.redo();
        if let Some(next) = self.redo_states.pop_back() {
            // The current state is the pre-edit state, so it is what a
            // subsequent undo must restore.
            self.push_undo_state(self.snapshot(next.edit));
            self.top_visible_line = next.top_visible_line;
            self.buffer_start_index = next.top_visible_line.hard_line_info.start_idx_in_global_buf;
            self.index = next.index.min(self.piece_tree.get_tree_len());
            self.refresh_content_for_current_visible_window();
            self.compute_position_from_index_due_to_insertion();
            self.compute_new_horizontal_start_line();
            self.reparse_syntax_tree(next.edit);
            self.lsp_did_change_full();
        }
    }
    pub(super) fn delete(&mut self, offset: usize, length: usize) {
        let tree_len = self.piece_tree.get_tree_len();
        if length == 0 || offset >= tree_len {
            return;
        }
        let length = length.min(tree_len - offset);
        let start_pos = self.byte_offset_to_lsp_position(offset);
        let end_pos = self.byte_offset_to_lsp_position(offset + length);
        let edit = ByteEdit {
            start_byte: offset,
            old_end_byte: offset + length,
            new_end_byte: offset,
            start_position: self.byte_offset_to_ts_point(offset),
            old_end_position: self.byte_offset_to_ts_point(offset + length),
            new_end_position: self.byte_offset_to_ts_point(offset),
        };
        self.push_undo_state(self.snapshot(edit));
        self.redo_states.clear();
        self.dirty = true;
        let previous_lf_count = self.piece_tree.get_line_feed_count();
        self.piece_tree.delete(offset, length);
        let current_lf_count = self.piece_tree.get_line_feed_count();
        let removed_lines_count = previous_lf_count - current_lf_count;
        self.index = offset;
        if self.index >= self.buffer_start_index {
            if self.index >= self.top_visible_line.hard_line_info.start_idx_in_global_buf {
                self.refresh_to_append_content(0);
                self.compute_position_from_index_due_to_deletion();
            } else {
                self.compute_position_from_index_due_to_deletion();
                self.refresh_to_append_content(0);
            }
        } else {
            let mut no_of_hard_lines_passed = 0;
            for render_line in self
                .render_lines
                .iter()
                .skip(self.top_visible_line.pos_into_render_lines)
                .take(self.row_number)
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
                .top_visible_line
                .hard_line_info
                .hard_line_no
                .saturating_add(no_of_hard_lines_passed)
                .saturating_sub(removed_lines_count);
            let mut new_top_line = get_new_top_line(
                self.top_visible_line.hard_line_info.hard_line_no as i32,
                self.window_height as i32,
                cursor_line as i32,
                0,
            );
            while new_top_line > 0
                && self.piece_tree.get_start_offset_of_a_line(new_top_line) > self.index
            {
                new_top_line -= 1;
            }
            self.buffer_start_index = self.piece_tree.get_start_offset_of_a_line(new_top_line);
            self.top_visible_line = TopVisibleLine {
                pos_into_render_lines: 0,
                hard_line_info: HardLineInfo {
                    start_idx_in_global_buf: self.buffer_start_index,
                    hard_line_no: new_top_line,
                    pos_into_render_lines: 0,
                },
            };
            self.refresh_content_for_current_visible_window();
            self.compute_position_from_index_due_to_deletion();
        }
        self.compute_new_horizontal_start_line();
        self.reparse_syntax_tree(edit);
        self.lsp_did_change_incremental(start_pos, end_pos, String::new());
    }
    pub(super) fn insert(&mut self, offset: usize, new_content: &str) {
        if new_content.is_empty() {
            return;
        }
        let offset = offset.min(self.piece_tree.get_tree_len());
        let start_pos = self.byte_offset_to_lsp_position(offset);
        let start_position = self.byte_offset_to_ts_point(offset);
        let mut edit = ByteEdit {
            start_byte: offset,
            old_end_byte: offset,
            new_end_byte: offset + new_content.len(),
            start_position,
            old_end_position: start_position,
            new_end_position: Point::new(0, 0),
        };
        self.push_undo_state(self.snapshot(edit));
        self.redo_states.clear();
        self.dirty = true;
        let previous_lf_count = self.piece_tree.get_line_feed_count();
        self.piece_tree.insert(new_content, offset);
        edit.new_end_position = self.byte_offset_to_ts_point(offset + new_content.len());
        let current_lf_count = self.piece_tree.get_line_feed_count();
        let new_hard_lines_added = current_lf_count - previous_lf_count;
        self.index = offset + new_content.len();
        self.refresh_to_append_content(new_hard_lines_added);
        self.compute_position_from_index_due_to_insertion();
        self.compute_new_horizontal_start_line();
        self.reparse_syntax_tree(edit);
        self.lsp_did_change_incremental(start_pos, start_pos, new_content.to_string());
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
        self.insert(offset, new_content);
        if cursor_offset_within_insert < new_content.len() {
            self.index = offset + cursor_offset_within_insert;
            self.compute_position_from_index_due_to_deletion();
            self.compute_new_horizontal_start_line();
        }
    }
    pub(super) fn current_line_parts(&self) -> (usize, String, usize) {
        let line_no = self.current_hard_line();
        let line_start = self.piece_tree.get_start_offset_of_a_line(line_no);
        let mut line_text = String::new();
        self.piece_tree.get_line_text(line_no, &mut line_text);
        let rel = self.index.saturating_sub(line_start).min(line_text.len());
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
            "    "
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
            self.insert_with_cursor_offset(self.index, &payload, cursor_offset);
        } else {
            let trimmed = before_cursor.trim_end();
            let payload =
                if trimmed.ends_with('{') || trimmed.ends_with('(') || trimmed.ends_with('[') {
                    format!("\n{base_indent}{indent_unit}")
                } else {
                    format!("\n{base_indent}")
                };
            self.insert(self.index, &payload);
        }
    }
    pub(super) fn handle_insert_char(&mut self, value: char) {
        if matches!(value, ')' | ']' | '}' | '"') {
            let (before, at) = self.char_before_and_at_cursor();
            if at == Some(value) && (value != '"' || before != Some('\\')) {
                self.close_completion();
                self.move_right();
                self.col_hint = self.line_column;
                self.compute_new_horizontal_start_line();
                return;
            }
        }

        if let Some(close) = Self::matching_closing_pair(value) {
            let (before, at) = self.char_before_and_at_cursor();
            let should_close = at.is_none_or(|c| !c.is_alphanumeric() && c != '_' && c != '"')
                && (value != '"'
                    || (before != Some('\\') && !self.is_cursor_in_comment_or_string()));
            if should_close {
                let mut pair = String::with_capacity(2);
                pair.push(value);
                pair.push(close);
                self.insert_with_cursor_offset(self.index, &pair, value.len_utf8());
                let mut buf = [0u8; 4];
                let s = value.encode_utf8(&mut buf);
                self.update_completion_after_char(value, s);
                return;
            }
        }

        let mut buf = [0u8; 4];
        let s = value.encode_utf8(&mut buf);
        self.insert(self.index, s);
        self.update_completion_after_char(value, s);
    }
    pub(super) fn handle_insert_backspace(&mut self) {
        if self.index == 0 {
            return;
        }
        let (before, at) = self.char_before_and_at_cursor();
        if let (Some(b), Some(a)) = (before, at)
            && Self::is_matching_pair(b, a)
        {
            self.delete(self.index - b.len_utf8(), b.len_utf8() + a.len_utf8());
            self.update_completion_after_backspace();
            return;
        }

        let (_, line_text, rel) = self.current_line_parts();
        let before_cursor = &line_text[..rel];
        if !before_cursor.is_empty() && before_cursor.bytes().all(|b| b == b' ') {
            let count = ((before_cursor.len() - 1) % 4) + 1;
            self.delete(self.index - count, count);
            self.update_completion_after_backspace();
            return;
        }

        let Some((byte_width, _)) = self.grapheme_before_cursor_metrics() else {
            return;
        };
        self.delete(self.index.saturating_sub(byte_width), byte_width);
        self.update_completion_after_backspace();
    }
    pub(super) fn handle_insert_tab(&mut self) {
        let spaces = 4 - (self.line_column % 4);
        self.insert(self.index, &"    "[..spaces]);
    }
    pub(super) fn handle_insert_backtab(&mut self) {
        let (line_start, line_text, _) = self.current_line_parts();
        let delete_len = if line_text.starts_with('\t') {
            1
        } else {
            line_text.bytes().take(4).take_while(|b| *b == b' ').count()
        };
        if delete_len > 0 {
            let orig_index = self.index;
            self.delete(line_start, delete_len);
            let target_index = orig_index.saturating_sub(delete_len).max(line_start);
            if target_index != self.index {
                self.index = target_index;
                self.compute_position_from_index_due_to_deletion();
                self.compute_new_horizontal_start_line();
            }
        }
    }
    pub(super) fn open_line_below(&mut self) {
        let (line_start, line_text, _) = self.current_line_parts();
        let content = line_text.trim_end_matches(['\r', '\n']);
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
        self.insert(line_end, &format!("\n{new_indent}"));
        self.mode = Mode::Insert;
    }
    pub(super) fn open_line_above(&mut self) {
        let (line_start, line_text, _) = self.current_line_parts();
        let base_indent: String = line_text
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let payload = format!("{base_indent}\n");
        self.insert_with_cursor_offset(line_start, &payload, base_indent.len());
        self.mode = Mode::Insert;
    }
    pub(super) fn surround_visual_selection(&mut self, open: char, close: char) {
        if let Some(range) = self.visual_selection_range()
            && !range.is_empty()
        {
            let mut selected = String::new();
            self.piece_tree
                .get_sub_text(&mut selected, range.start, range.len());
            let wrapped = format!("{open}{selected}{close}");
            let edit = TextEdit::new(
                LspRange::new(
                    self.byte_offset_to_lsp_position(range.start),
                    self.byte_offset_to_lsp_position(range.end),
                ),
                wrapped,
            );
            self.apply_text_edits(&[edit], false);
        }
        self.mode = Mode::Normal;
    }
}
