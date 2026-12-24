use std::{fs, io, ops::Range};

use crossterm::{cursor::SetCursorStyle, execute};

use super::*;

impl App {
    pub fn save_file(&mut self) -> io::Result<()> {
        if self.active_file().file_path.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no file path specified",
            ));
        }
        let mut content = String::with_capacity(self.active_buffer().tree().get_tree_len());
        self.active_buffer().tree().get_text(&mut content);
        let target = std::path::Path::new(&self.active_file().file_path);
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
        self.active_buffer_mut().mark_clean();
        self.lsp_did_save(content);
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
        if let Some(additional_edits) = item.additional_text_edits.as_ref() {
            edits.extend(additional_edits.iter().cloned());
        }
        self.apply_text_edits(&edits, false);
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

    fn handle_floating_pane_key(&mut self, key: &event::KeyEvent, help: bool) {
        if help && matches!(key.code, KeyCode::F(1)) {
            self.active_document_mut().help_popup = None;
            return;
        }
        let outcome = if help {
            self.active_document_mut()
                .help_popup
                .as_mut()
                .map(|pane| pane.handle_key(key))
                .unwrap_or(PaneKeyOutcome::Handled)
        } else {
            self.active_document_mut()
                .hover_popup
                .as_mut()
                .map(|pane| pane.handle_key(key))
                .unwrap_or(PaneKeyOutcome::Handled)
        };
        match outcome {
            PaneKeyOutcome::Close => {
                if help {
                    self.active_document_mut().help_popup = None;
                } else {
                    self.active_document_mut().hover_popup = None;
                }
            }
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

    fn exit_visual_mode(&mut self) {
        self.active_view_mut().visual_anchor = None;
        self.active_document_mut().keymap.clear();
        self.enter_normal_mode();
    }

    pub(super) fn swap_visual_selection_ends(&mut self) {
        let Some(anchor) = self.active_view().visual_anchor else {
            return;
        };
        let cursor = self.active_view().cursor.index;
        self.active_view_mut().visual_anchor = Some(cursor);
        let line = self.byte_offset_to_lsp_position(anchor).line as usize;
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
                if !query.is_empty() {
                    self.active_document_mut().search_direction_forward = forward;
                    self.active_document_mut().search_query = Some(query.clone());
                }
                if let Some(query) = self.active_document().search_query.clone() {
                    self.run_editor_search(&query, forward);
                }
            }
        }
    }

    fn run_editor_search(&mut self, query: &str, forward: bool) {
        let mut temp = self.active_view().clone();
        if temp.search(self.active_buffer().tree(), query, forward) {
            let target = temp
                .cursor
                .index
                .min(self.active_buffer().tree().get_tree_len());
            let pos = self.byte_offset_to_lsp_position(target);
            self.jump_to_lsp_position(pos);
        }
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
        if self.active_document().help_popup.is_some() {
            self.handle_floating_pane_key(&key, true);
            return Ok(());
        }
        match self.active_document().mode {
            Mode::Normal => {
                if self.active_document().hover_popup.is_some() {
                    if matches!(key.code, KeyCode::Char('K')) {
                        self.active_document_mut().hover_popup = None;
                        return Ok(());
                    }
                    self.handle_floating_pane_key(&key, false);
                    return Ok(());
                }
                if key.code == KeyCode::F(1) {
                    self.open_help_popup();
                    return Ok(());
                }
                if let CodeActionUiState::Open(ref mut state) = self.active_file_mut().code_actions
                {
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
                            self.active_file_mut().code_actions = CodeActionUiState::Closed;
                        }
                        _ => {}
                    }
                    return Ok(());
                }
                if matches!(
                    self.active_file().code_actions,
                    CodeActionUiState::Pending { .. }
                ) {
                    if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
                        self.cancel_pending_code_actions();
                    }
                    return Ok(());
                }
                if !matches!(
                    self.active_file().code_actions,
                    CodeActionUiState::Pending { .. }
                ) {
                    self.active_file_mut().lsp_status_message = None;
                }
                if self.active_document().search_input.is_some() {
                    self.handle_editor_search_input(&key);
                    return Ok(());
                }
                if let Some(op) = self.active_document_mut().pending_operator.take() {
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
                            self.active_document_mut().pending_operator =
                                Some(PendingOperator::LeaderLsp);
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
                        (PendingOperator::Goto, KeyCode::Char('g')) => {
                            self.apply_editor_motion(Motion::DocumentStart(None), 1);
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
                if key.modifiers.is_empty() && key.code == KeyCode::Char(' ') {
                    self.active_document_mut().pending_operator = Some(PendingOperator::Leader);
                    return Ok(());
                }
                if key.code == KeyCode::Char('g') {
                    self.active_document_mut().pending_operator = Some(PendingOperator::Goto);
                    return Ok(());
                }
                if matches!(key.code, KeyCode::Char('K'))
                    || (matches!(key.code, KeyCode::Char('k'))
                        && key.modifiers.contains(KeyModifiers::SHIFT))
                {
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
                        if let Some(query) = self.active_document().search_query.clone() {
                            self.run_editor_search(&query, forward);
                        }
                    }
                    NormalAction::Cancel => {
                        self.active_document_mut().pending_operator = None;
                    }
                    NormalAction::Pending => {}
                    NormalAction::Unhandled => match key.code {
                        KeyCode::Char('i') => {
                            self.active_document_mut().mode = Mode::Insert;
                            execute!(std::io::stdout(), SetCursorStyle::BlinkingBar)?;
                        }
                        KeyCode::Char('a') => {
                            let line_width = self.active_viewport().render_lines[self
                                .active_viewport()
                                .top_visible_line
                                .pos_into_render_lines
                                + self.active_viewport().row_number]
                                .width;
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
                            self.active_document_mut().pending_operator =
                                Some(PendingOperator::Delete);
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
                            if self.active_buffer().is_dirty() {
                                self.active_document_mut().mode = Mode::Exiting;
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
                                Err(err) => self.set_lsp_status(
                                    format!("Save failed: {err}"),
                                    MessageType::Error,
                                ),
                            }
                        }
                        _ => {}
                    },
                }
            }
            Mode::Visual => {
                if key.code == KeyCode::F(1) {
                    self.open_help_popup();
                    return Ok(());
                }
                if let CodeActionUiState::Open(ref mut state) = self.active_file_mut().code_actions
                {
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
                                self.active_file().code_actions,
                                CodeActionUiState::Pending {
                                    resolving: true,
                                    ..
                                }
                            ) {
                                self.enter_normal_mode();
                            }
                        }
                        KeyCode::Esc | KeyCode::Char('q') => {
                            self.active_file_mut().code_actions = CodeActionUiState::Closed;
                        }
                        _ => {}
                    }
                    return Ok(());
                }
                if matches!(
                    self.active_file().code_actions,
                    CodeActionUiState::Pending { .. }
                ) {
                    if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
                        self.cancel_pending_code_actions();
                    }
                    return Ok(());
                }
                if !matches!(
                    self.active_file().code_actions,
                    CodeActionUiState::Pending { .. }
                ) {
                    self.active_file_mut().lsp_status_message = None;
                }
                if self.active_document().search_input.is_some() {
                    self.handle_editor_search_input(&key);
                    return Ok(());
                }
                if let Some(op) = self.active_document_mut().pending_operator.take() {
                    match (op, key.code) {
                        (PendingOperator::Leader, KeyCode::Char('l')) => {
                            self.active_document_mut().pending_operator =
                                Some(PendingOperator::LeaderLsp);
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
                            self.enter_normal_mode();
                        }
                        (PendingOperator::Goto, KeyCode::Char('d')) => {
                            self.request_definition();
                            self.enter_normal_mode();
                        }
                        (PendingOperator::Goto, KeyCode::Char('g')) => {
                            self.apply_editor_motion(Motion::DocumentStart(None), 1);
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
                if key.modifiers.is_empty() && key.code == KeyCode::Char(' ') {
                    self.active_document_mut().pending_operator = Some(PendingOperator::Leader);
                    return Ok(());
                }
                if key.code == KeyCode::Char('g') {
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
                        if let Some(range) = self.visual_selection_range()
                            && !range.is_empty()
                        {
                            let mut yanked = String::new();
                            self.active_buffer().tree().get_sub_text(
                                &mut yanked,
                                range.start,
                                range.len(),
                            );
                            self.active_document_mut().yank_buffer = yanked;
                            self.active_document_mut().yank_is_linewise = false;
                        }
                        self.exit_visual_mode();
                    }
                    NormalAction::SearchStart { forward } => {
                        self.active_document_mut().search_input = Some(SearchInput::new(forward));
                    }
                    NormalAction::SearchNext { reverse } => {
                        let forward = self.active_document().search_direction_forward ^ reverse;
                        if let Some(query) = self.active_document().search_query.clone() {
                            self.run_editor_search(&query, forward);
                        }
                    }
                    NormalAction::Cancel => {
                        self.exit_visual_mode();
                    }
                    NormalAction::Pending => {}
                    NormalAction::Unhandled => match key.code {
                        KeyCode::Char('d') | KeyCode::Char('x') | KeyCode::Backspace => {
                            if let Some(range) = self.visual_selection_range()
                                && !range.is_empty()
                            {
                                let mut yanked = String::new();
                                self.active_buffer().tree().get_sub_text(
                                    &mut yanked,
                                    range.start,
                                    range.len(),
                                );
                                self.active_document_mut().yank_buffer = yanked;
                                self.active_document_mut().yank_is_linewise = false;
                                self.delete(range.start, range.len());
                                self.fix_normal_cursor_after_mutation();
                            }
                            self.exit_visual_mode();
                        }
                        KeyCode::Char('o') => {
                            self.swap_visual_selection_ends();
                        }
                        KeyCode::Char('c') => {
                            if let Some(range) = self.visual_selection_range()
                                && !range.is_empty()
                            {
                                let mut yanked = String::new();
                                self.active_buffer().tree().get_sub_text(
                                    &mut yanked,
                                    range.start,
                                    range.len(),
                                );
                                self.active_document_mut().yank_buffer = yanked;
                                self.active_document_mut().yank_is_linewise = false;
                                self.delete(range.start, range.len());
                            }
                            self.active_document_mut().mode = Mode::Insert;
                            execute!(std::io::stdout(), SetCursorStyle::BlinkingBar)?;
                        }
                        KeyCode::Char('s') if key.modifiers == KeyModifiers::CONTROL => {
                            match self.save_file() {
                                Ok(()) => self.set_lsp_status("Saved", MessageType::Info),
                                Err(err) => self.set_lsp_status(
                                    format!("Save failed: {err}"),
                                    MessageType::Error,
                                ),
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
                        _ => {}
                    },
                }
            }
            Mode::Exiting => match key.code {
                KeyCode::Char('y') => {
                    if let Err(err) = self.save_file() {
                        self.set_lsp_status(format!("Save failed: {err}"), MessageType::Error);
                        self.active_document_mut().mode = Mode::Normal;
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
                    self.active_document_mut().mode = Mode::Normal;
                }
                _ => {}
            },
            Mode::Insert => {
                self.active_file_mut().lsp_status_message = None;
                if let CompletionUiState::Open(ref mut completion) =
                    self.active_file_mut().completion
                {
                    const MAX_VISIBLE: usize = 10;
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
                                    let doc_text =
                                        Self::build_completion_doc_buffer(item, false, width);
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
                                completion.doc_view = BufferView::default();
                                completion.doc_focused = false;
                                completion.doc_keymap.clear();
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
                        KeyCode::PageDown | KeyCode::PageUp => {
                            let selected_item = completion
                                .filtered_indices
                                .get(completion.selected)
                                .and_then(|&idx| completion.all_items.get(idx));
                            if let Some(item) = selected_item {
                                let width = completion.doc_view.width;
                                let doc_text =
                                    Self::build_completion_doc_buffer(item, false, width);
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
                        if self.active_viewport().line_column > 0 {
                            self.move_left();
                            self.active_view_mut().cursor.col_hint =
                                self.active_viewport_mut().line_column;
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
                            Err(err) => self
                                .set_lsp_status(format!("Save failed: {err}"), MessageType::Error),
                        }
                    }
                    KeyCode::Char(value) => {
                        self.handle_insert_char(value);
                    }
                    KeyCode::Left => {
                        self.close_completion();
                        if self.active_view().cursor.index == 0 {
                            return Ok(());
                        }
                        if self.active_viewport().row_number == 0
                            && self.active_viewport().line_column == 0
                            && self
                                .active_viewport()
                                .top_visible_line
                                .pos_into_render_lines
                                == 0
                            && (self
                                .active_viewport()
                                .top_visible_line
                                .hard_line_info
                                .hard_line_no as i32
                                - 1)
                                >= 0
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
                                .start_idx_in_global_buf =
                                self.active_viewport().buffer_start_index;
                            self.refresh_content_for_current_visible_window();
                            if matches!(
                                self.active_viewport().render_lines[0].line_type,
                                LineType::Independent
                            ) {
                                self.active_viewport_mut().line_column =
                                    self.active_viewport().render_lines[0].width;
                            } else {
                                for (i, line) in
                                    self.active_viewport().render_lines.iter().enumerate()
                                {
                                    if matches!(line.line_type, LineType::End) {
                                        self.active_viewport_mut()
                                            .top_visible_line
                                            .pos_into_render_lines = i;
                                        break;
                                    }
                                }
                                self.active_viewport_mut().line_column =
                                    self.active_viewport().render_lines[self
                                        .active_viewport()
                                        .top_visible_line
                                        .pos_into_render_lines]
                                        .width;
                            }
                            self.active_view_mut().cursor.index -= 1;
                            if self.prev_byte_is_cr(self.active_view().cursor.index) {
                                self.active_view_mut().cursor.index -= 1;
                            }
                        } else if self.active_viewport().row_number == 0
                            && self.active_viewport().line_column == 0
                            && (self
                                .active_viewport()
                                .top_visible_line
                                .pos_into_render_lines as i32
                                - 1)
                                >= 0
                        {
                            self.active_viewport_mut()
                                .top_visible_line
                                .pos_into_render_lines -= 1;
                            self.active_viewport_mut().line_column =
                                self.active_viewport().render_lines[self
                                    .active_viewport()
                                    .top_visible_line
                                    .pos_into_render_lines]
                                    .width;
                            if matches!(
                                self.active_viewport().render_lines[self
                                    .active_viewport()
                                    .top_visible_line
                                    .pos_into_render_lines]
                                    .line_type,
                                LineType::Independent
                            ) || matches!(
                                self.active_viewport().render_lines[self
                                    .active_viewport()
                                    .top_visible_line
                                    .pos_into_render_lines]
                                    .line_type,
                                LineType::End
                            ) {
                                self.active_viewport_mut()
                                    .top_visible_line
                                    .hard_line_info
                                    .hard_line_no -= 1;
                                self.active_viewport_mut().no_of_hard_lines_queried += 1;
                                self.active_viewport_mut()
                                    .top_visible_line
                                    .hard_line_info
                                    .start_idx_in_global_buf =
                                    self.active_buffer().tree().get_start_offset_of_a_line(
                                        self.active_viewport()
                                            .top_visible_line
                                            .hard_line_info
                                            .hard_line_no,
                                    );
                                if matches!(
                                    self.active_viewport().render_lines[self
                                        .active_viewport()
                                        .top_visible_line
                                        .pos_into_render_lines]
                                        .line_type,
                                    LineType::End
                                ) {
                                    let mut i = self
                                        .active_viewport()
                                        .top_visible_line
                                        .pos_into_render_lines;
                                    while i > 0 {
                                        match self.active_viewport().render_lines[i].line_type {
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
                                    self.active_viewport_mut()
                                        .top_visible_line
                                        .hard_line_info
                                        .pos_into_render_lines = i;
                                } else {
                                    self.active_viewport_mut()
                                        .top_visible_line
                                        .hard_line_info
                                        .pos_into_render_lines = self
                                        .active_viewport()
                                        .top_visible_line
                                        .pos_into_render_lines;
                                }

                                self.active_view_mut().cursor.index -= 1;
                                if self.prev_byte_is_cr(self.active_view().cursor.index) {
                                    self.active_view_mut().cursor.index -= 1;
                                }
                            }
                        } else if self.active_viewport().line_column == 0 {
                            self.active_viewport_mut().row_number -= 1;
                            self.active_viewport_mut().line_column =
                                self.active_viewport().render_lines[self
                                    .active_viewport()
                                    .top_visible_line
                                    .pos_into_render_lines
                                    + self.active_viewport().row_number]
                                    .width;
                            if matches!(
                                self.active_viewport().render_lines[self
                                    .active_viewport()
                                    .top_visible_line
                                    .pos_into_render_lines
                                    + self.active_viewport().row_number]
                                    .line_type,
                                LineType::End
                            ) || matches!(
                                self.active_viewport().render_lines[self
                                    .active_viewport()
                                    .top_visible_line
                                    .pos_into_render_lines
                                    + self.active_viewport().row_number]
                                    .line_type,
                                LineType::Independent
                            ) {
                                self.active_view_mut().cursor.index -= 1;
                                if self.prev_byte_is_cr(self.active_view().cursor.index) {
                                    self.active_view_mut().cursor.index -= 1;
                                }
                            }
                        } else {
                            self.move_left();
                        }
                        self.active_view_mut().cursor.col_hint =
                            self.active_viewport_mut().line_column;
                        self.compute_new_horizontal_start_line();
                    }
                    KeyCode::Right => {
                        if self.active_view().cursor.index
                            == self.active_buffer().tree().get_tree_len()
                        {
                            return Ok(());
                        }
                        if self.active_viewport().line_column
                            >= self.active_viewport().render_lines[self
                                .active_viewport()
                                .top_visible_line
                                .pos_into_render_lines
                                + self.active_viewport().row_number]
                                .width
                            && self.active_viewport().row_number + 1 >= self.active_view().height
                        {
                            if self
                                .active_viewport()
                                .top_visible_line
                                .pos_into_render_lines
                                + self.active_view().height
                                < self.active_viewport().render_lines.len()
                            {
                                self.active_viewport_mut().line_column = 0;
                                self.active_viewport_mut()
                                    .top_visible_line
                                    .pos_into_render_lines += 1;
                                if matches!(
                                    self.active_viewport().render_lines[self
                                        .active_viewport()
                                        .top_visible_line
                                        .pos_into_render_lines
                                        + self.active_viewport().row_number
                                        - 1]
                                    .line_type,
                                    LineType::End
                                ) || matches!(
                                    self.active_viewport().render_lines[self
                                        .active_viewport()
                                        .top_visible_line
                                        .pos_into_render_lines
                                        + self.active_viewport().row_number
                                        - 1]
                                    .line_type,
                                    LineType::Independent
                                ) {
                                    let local_index = self.active_view().cursor.index
                                        - self.active_viewport().buffer_start_index;
                                    if self.active_viewport().window_text.as_bytes()[local_index]
                                        == b'\r'
                                    {
                                        self.active_view_mut().cursor.index += 2;
                                    } else {
                                        self.active_view_mut().cursor.index += 1;
                                    }
                                }
                                if matches!(
                                    self.active_viewport().render_lines[self
                                        .active_viewport()
                                        .top_visible_line
                                        .pos_into_render_lines]
                                        .line_type,
                                    LineType::Independent
                                ) || matches!(
                                    self.active_viewport().render_lines[self
                                        .active_viewport()
                                        .top_visible_line
                                        .pos_into_render_lines]
                                        .line_type,
                                    LineType::Start
                                ) {
                                    self.active_viewport_mut()
                                        .top_visible_line
                                        .hard_line_info
                                        .hard_line_no += 1;
                                    self.active_viewport_mut().no_of_hard_lines_queried = self
                                        .active_viewport()
                                        .no_of_hard_lines_queried
                                        .saturating_sub(1);
                                    self.active_viewport_mut()
                                        .top_visible_line
                                        .hard_line_info
                                        .start_idx_in_global_buf =
                                        self.active_buffer().tree().get_start_offset_of_a_line(
                                            self.active_viewport()
                                                .top_visible_line
                                                .hard_line_info
                                                .hard_line_no,
                                        );
                                    self.active_viewport_mut()
                                        .top_visible_line
                                        .hard_line_info
                                        .pos_into_render_lines = self
                                        .active_viewport()
                                        .top_visible_line
                                        .pos_into_render_lines;
                                }
                            } else if self.has_more_render_lines_available() {
                                self.fill_render_lines_for_viewport();
                                if self
                                    .active_viewport()
                                    .top_visible_line
                                    .pos_into_render_lines
                                    + self.active_view().height
                                    < self.active_viewport().render_lines.len()
                                {
                                    self.active_viewport_mut().line_column = 0;
                                    self.active_viewport_mut()
                                        .top_visible_line
                                        .pos_into_render_lines += 1;
                                    if matches!(
                                        self.active_viewport().render_lines[self
                                            .active_viewport()
                                            .top_visible_line
                                            .pos_into_render_lines
                                            + self.active_viewport().row_number
                                            - 1]
                                        .line_type,
                                        LineType::End | LineType::Independent
                                    ) {
                                        let local_index = self.active_view().cursor.index
                                            - self.active_viewport().buffer_start_index;
                                        if local_index < self.active_viewport().window_text.len()
                                            && self.active_viewport().window_text.as_bytes()
                                                [local_index]
                                                == b'\r'
                                        {
                                            self.active_view_mut().cursor.index += 2;
                                        } else {
                                            self.active_view_mut().cursor.index += 1;
                                        }
                                    }
                                    if matches!(
                                        self.active_viewport().render_lines[self
                                            .active_viewport()
                                            .top_visible_line
                                            .pos_into_render_lines]
                                            .line_type,
                                        LineType::Independent | LineType::Start
                                    ) {
                                        self.active_viewport_mut()
                                            .top_visible_line
                                            .hard_line_info
                                            .hard_line_no += 1;
                                        self.active_viewport_mut().no_of_hard_lines_queried = self
                                            .active_viewport()
                                            .no_of_hard_lines_queried
                                            .saturating_sub(1);
                                        self.active_viewport_mut()
                                            .top_visible_line
                                            .hard_line_info
                                            .start_idx_in_global_buf =
                                            self.active_buffer().tree().get_start_offset_of_a_line(
                                                self.active_viewport()
                                                    .top_visible_line
                                                    .hard_line_info
                                                    .hard_line_no,
                                            );
                                        self.active_viewport_mut()
                                            .top_visible_line
                                            .hard_line_info
                                            .pos_into_render_lines = self
                                            .active_viewport()
                                            .top_visible_line
                                            .pos_into_render_lines;
                                    }
                                }
                            }
                        } else if self.active_viewport().line_column
                            >= self.active_viewport().render_lines[self
                                .active_viewport()
                                .top_visible_line
                                .pos_into_render_lines
                                + self.active_viewport().row_number]
                                .width
                        {
                            if self
                                .active_viewport()
                                .top_visible_line
                                .pos_into_render_lines
                                + self.active_viewport().row_number
                                + 1
                                < self.active_viewport().render_lines.len()
                            {
                                self.active_viewport_mut().row_number += 1;
                                self.active_viewport_mut().line_column = 0;
                                if matches!(
                                    self.active_viewport().render_lines[self
                                        .active_viewport()
                                        .top_visible_line
                                        .pos_into_render_lines
                                        + self.active_viewport().row_number
                                        - 1]
                                    .line_type,
                                    LineType::End
                                ) || matches!(
                                    self.active_viewport().render_lines[self
                                        .active_viewport()
                                        .top_visible_line
                                        .pos_into_render_lines
                                        + self.active_viewport().row_number
                                        - 1]
                                    .line_type,
                                    LineType::Independent
                                ) {
                                    let local_index = self.active_view().cursor.index
                                        - self.active_viewport().buffer_start_index;
                                    if self.active_viewport().window_text.as_bytes()[local_index]
                                        == b'\r'
                                    {
                                        self.active_view_mut().cursor.index += 2;
                                    } else {
                                        self.active_view_mut().cursor.index += 1;
                                    }
                                }
                            } else {
                                return Ok(());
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
            }
        }
        Ok(())
    }
    pub(super) fn visual_selection_range(&self) -> Option<Range<usize>> {
        if !matches!(self.active_document().mode, Mode::Visual) {
            return None;
        }
        let anchor = self.active_view().visual_anchor?;
        let sel_start = min(anchor, self.active_view().cursor.index);
        let sel_end_cursor = max(anchor, self.active_view().cursor.index);
        let bytes = self
            .active_buffer()
            .tree()
            .get_bytes_starting_at(sel_end_cursor);
        let end_char_len = std::str::from_utf8(bytes).map_or(0, |s| s.ceil_char_boundary(1));
        Some(sel_start..sel_end_cursor + end_char_len)
    }
    pub(super) fn snapshot(&self, edit: ByteEdit) -> UndoRedoState {
        UndoRedoState {
            index: self.active_view().cursor.index,
            top_visible_line: self.active_viewport().top_visible_line,
            edit,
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
                    ..
                },
            ..
        } = doc;
        let piece_tree = buffer.tree();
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
    pub(super) fn undo(&mut self) {
        self.active_buffer_mut().tree_mut().undo();
        if let Some(previous) = self.active_file_mut().undo_states.pop_back() {
            // The current state is the post-edit state, so it is what a
            // subsequent redo must restore.
            self.push_redo_state(self.snapshot(previous.edit));
            self.active_viewport_mut().top_visible_line = previous.top_visible_line;
            self.active_viewport_mut().buffer_start_index = previous
                .top_visible_line
                .hard_line_info
                .start_idx_in_global_buf;
            self.active_view_mut().cursor.index = previous
                .index
                .min(self.active_buffer().tree().get_tree_len());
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
        self.active_buffer_mut().tree_mut().redo();
        if let Some(next) = self.active_file_mut().redo_states.pop_back() {
            // The current state is the pre-edit state, so it is what a
            // subsequent undo must restore.
            self.push_undo_state(self.snapshot(next.edit));
            self.active_viewport_mut().top_visible_line = next.top_visible_line;
            self.active_viewport_mut().buffer_start_index =
                next.top_visible_line.hard_line_info.start_idx_in_global_buf;
            self.active_view_mut().cursor.index =
                next.index.min(self.active_buffer().tree().get_tree_len());
            self.refresh_content_for_current_visible_window();
            self.compute_position_from_index_due_to_insertion();
            self.compute_new_horizontal_start_line();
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
                self.compute_position_from_index_due_to_deletion();
                self.refresh_to_append_content(0);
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
            let mut new_top_line = get_new_top_line(
                self.active_viewport()
                    .top_visible_line
                    .hard_line_info
                    .hard_line_no as i32,
                self.active_view().height as i32,
                cursor_line as i32,
                0,
            );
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
        let offset = offset.min(self.active_buffer().tree().get_tree_len());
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
        self.active_file_mut().redo_states.clear();
        self.active_buffer_mut().mark_dirty();
        let previous_lf_count = self.active_buffer().tree().get_line_feed_count();
        self.active_buffer_mut()
            .insert_text(offset, new_content)
            .expect("editor buffer must be modifiable");
        edit.new_end_position = self.byte_offset_to_ts_point(offset + new_content.len());
        let current_lf_count = self.active_buffer().tree().get_line_feed_count();
        let new_hard_lines_added = current_lf_count - previous_lf_count;
        self.active_view_mut().cursor.index = offset + new_content.len();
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
            self.active_view_mut().cursor.index = offset + cursor_offset_within_insert;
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
        let rel = self
            .active_view()
            .cursor
            .index
            .saturating_sub(line_start)
            .min(line_text.len());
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
            let should_close = at.is_none_or(|c| !c.is_alphanumeric() && c != '_' && c != '"')
                && (value != '"'
                    || (before != Some('\\') && !self.is_cursor_in_comment_or_string()));
            if should_close {
                let mut pair = String::with_capacity(2);
                pair.push(value);
                pair.push(close);
                self.insert_with_cursor_offset(
                    self.active_view().cursor.index,
                    &pair,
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
        if self.active_view().cursor.index == 0 {
            return;
        }
        let (before, at) = self.char_before_and_at_cursor();
        if let (Some(b), Some(a)) = (before, at)
            && Self::is_matching_pair(b, a)
        {
            self.delete(
                self.active_view().cursor.index - b.len_utf8(),
                b.len_utf8() + a.len_utf8(),
            );
            self.update_completion_after_backspace();
            return;
        }

        let (_, line_text, rel) = self.current_line_parts();
        let before_cursor = &line_text[..rel];
        if !before_cursor.is_empty() && before_cursor.bytes().all(|b| b == b' ') {
            let count = ((before_cursor.len() - 1) % 4) + 1;
            self.delete(self.active_view().cursor.index - count, count);
            self.update_completion_after_backspace();
            return;
        }

        let Some((byte_width, _)) = self.grapheme_before_cursor_metrics() else {
            return;
        };
        self.delete(
            self.active_view().cursor.index.saturating_sub(byte_width),
            byte_width,
        );
        self.update_completion_after_backspace();
    }
    pub(super) fn handle_insert_tab(&mut self) {
        let spaces = 4 - (self.active_viewport().line_column % 4);
        self.insert(self.active_view().cursor.index, &"    "[..spaces]);
    }
    pub(super) fn handle_insert_backtab(&mut self) {
        let (line_start, line_text, _) = self.current_line_parts();
        let delete_len = if line_text.starts_with('\t') {
            1
        } else {
            line_text.bytes().take(4).take_while(|b| *b == b' ').count()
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
        let (content, line_ending) = match line_text.strip_suffix("\r\n") {
            Some(content) => (content, "\r\n"),
            None => match line_text.strip_suffix('\n') {
                Some(content) => (content, "\n"),
                None => match line_text.strip_suffix('\r') {
                    Some(content) => (content, "\r"),
                    None => (line_text.as_str(), "\n"),
                },
            },
        };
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
        let content = line_text.trim_end_matches(['\r', '\n']);
        let line_ending = if line_text.ends_with("\r\n") {
            "\r\n"
        } else if line_text.ends_with('\r') {
            "\r"
        } else {
            "\n"
        };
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
            self.apply_text_edits(&[edit], false);
        }
        self.enter_normal_mode();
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
}
