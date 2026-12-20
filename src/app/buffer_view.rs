use std::{cmp::min, ops::Range};

use ratatui::crossterm::event::KeyCode;
use textwrap::{Options, wrap};
use unicode_width::UnicodeWidthStr;

use super::*;

impl App {
    fn snap_to_hard_line_start(&self, mut i: usize) -> usize {
        while i > 0 {
            match self.render_lines[i].line_type {
                LineType::Independent | LineType::Start | LineType::Empty => break,
                LineType::Between | LineType::End => i -= 1,
            }
        }
        i
    }

    fn push_trailing_empty_line_if_needed(&mut self) {
        if !self.buffer.is_empty()
            && self.buffer.as_bytes()[self.buffer.len() - 1] == b'\n'
            && self.buffer_start_index + self.buffer.len() == self.piece_tree.get_tree_len()
            && !self
                .render_lines
                .last()
                .is_some_and(|line| matches!(line.line_type, LineType::Empty))
        {
            let txt_line = TextEditorLine {
                start_in_buffer: 0,
                length: 0,
                line_type: LineType::Empty,
                width: 0,
            };
            self.render_lines.push(txt_line);
        }
    }

    pub(super) fn handle_resize(&mut self, width: u16, height: u16) {
        if height < 11 || width < 11 {
            return;
        }

        let height = (height - 5) as usize;
        let width = (width - 5) as usize;

        let width_changed = self.window_width != width;
        let height_changed = self.window_height != height;

        self.window_width = width;
        self.window_height = height;

        if width_changed && self.wrap {
            self.top_visible_line.hard_line_info.pos_into_render_lines = 0;
            self.top_visible_line.pos_into_render_lines = 0;
            self.buffer_start_index = self.top_visible_line.hard_line_info.start_idx_in_global_buf;
            self.refresh_content_for_current_visible_window();
            while self.index >= self.buffer_start_index + self.buffer.len()
                && self.has_more_hard_lines()
            {
                let prev_len = self.buffer.len();
                self.request_more_lines();
                if self.buffer.len() == prev_len {
                    break;
                }
            }
            if self.index >= self.buffer_start_index {
                self.ensure_wrap_covers_offset(self.index - self.buffer_start_index);
            }
            self.compute_position_from_index_due_to_insertion();
        } else if height_changed && self.row_number >= self.window_height {
            self.compute_position_from_index_due_to_insertion();
        }

        if width_changed {
            self.compute_new_horizontal_start_line();
        }

        while self
            .render_lines
            .len()
            .saturating_sub(self.top_visible_line.pos_into_render_lines)
            < self.window_height
            && self.has_more_render_lines_available()
        {
            let prev_buffer_len = self.buffer.len();
            let prev_render_len = self.render_lines.len();
            self.fill_render_lines_for_viewport();
            if self.buffer.len() == prev_buffer_len && self.render_lines.len() == prev_render_len {
                break;
            }
        }
    }

    pub(super) fn current_hard_line(&self) -> usize {
        let mut no_of_hard_lines_passed = 0;
        for render_line in self
            .render_lines
            .iter()
            .skip(self.top_visible_line.pos_into_render_lines)
            .take(self.row_number)
        {
            if matches!(
                render_line.line_type,
                LineType::Independent | LineType::End | LineType::Empty
            ) {
                no_of_hard_lines_passed += 1;
            }
        }
        self.top_visible_line.hard_line_info.hard_line_no + no_of_hard_lines_passed
    }

    pub(super) fn current_line_byte_range(&self) -> Range<usize> {
        let line_no = self.current_hard_line();
        let line_start = self.piece_tree.get_start_offset_of_a_line(line_no);
        let total_lines = self.piece_tree.get_line_feed_count() + 1;
        let line_end = if line_no + 1 < total_lines {
            self.piece_tree.get_start_offset_of_a_line(line_no + 1)
        } else {
            self.piece_tree.get_tree_len()
        };
        line_start..line_end
    }

    pub(super) fn yank_current_line(&mut self) {
        let range = self.current_line_byte_range();
        let mut yanked = String::new();
        if !range.is_empty() {
            self.piece_tree
                .get_sub_text(&mut yanked, range.start, range.len());
        }
        if !yanked.ends_with('\n') {
            yanked.push('\n');
        }
        self.yank_buffer = yanked;
        self.yank_is_linewise = true;
    }

    pub(super) fn delete_current_line(&mut self) {
        let line_no = self.current_hard_line();
        let total_lines = self.piece_tree.get_line_feed_count() + 1;
        let line_range = self.current_line_byte_range();
        let mut yanked = String::new();
        if !line_range.is_empty() {
            self.piece_tree
                .get_sub_text(&mut yanked, line_range.start, line_range.len());
        }
        if !yanked.ends_with('\n') {
            yanked.push('\n');
        }
        self.yank_buffer = yanked;
        self.yank_is_linewise = true;

        let mut delete_range = line_range;
        if line_no + 1 == total_lines && line_no > 0 {
            delete_range.start = delete_range.start.saturating_sub(1);
            if delete_range.start > 0
                && self
                    .piece_tree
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

    pub(super) fn clamp_normal_cursor_to_valid_grapheme(&mut self) {
        let len = self.piece_tree.get_tree_len();
        if len == 0 {
            self.index = 0;
            return;
        }
        let pos = self.byte_offset_to_lsp_position(self.index.min(len));
        let line_no = pos.line as usize;
        let line_start = self.piece_tree.get_start_offset_of_a_line(line_no);
        let mut line_text = String::new();
        self.piece_tree.get_line_text(line_no, &mut line_text);
        let content = line_text.trim_end_matches(&['\r', '\n'][..]);
        let line_end = line_start + content.len();
        if self.index > line_end || (self.index >= line_end && !content.is_empty()) {
            self.index = content
                .graphemes(true)
                .next_back()
                .map(|g| line_end - g.len())
                .unwrap_or(line_start);
            self.index = self.index.max(line_start);
        }
    }

    pub(super) fn fix_normal_cursor_after_mutation(&mut self) {
        let before = self.index;
        self.clamp_normal_cursor_to_valid_grapheme();
        if self.index != before {
            self.compute_position_from_index_due_to_insertion();
            self.compute_new_horizontal_start_line();
        }
    }

    pub(super) fn paste_yank(&mut self) {
        if self.yank_buffer.is_empty() {
            return;
        }
        let yanked = self.yank_buffer.clone();
        if self.yank_is_linewise {
            let line_range = self.current_line_byte_range();
            let line_no = self.current_hard_line();
            let total_lines = self.piece_tree.get_line_feed_count() + 1;
            let (insert_offset, payload) = if line_no + 1 < total_lines {
                (line_range.end, yanked)
            } else {
                (
                    line_range.end,
                    format!("\n{}", yanked.trim_end_matches('\n')),
                )
            };
            self.insert(insert_offset, &payload);
            self.index = insert_offset;
            self.compute_position_from_index_due_to_insertion();
            self.compute_new_horizontal_start_line();
        } else {
            let insert_offset = self
                .grapheme_at_cursor_metrics()
                .map(|(len, _)| {
                    self.index
                        .saturating_add(len)
                        .min(self.piece_tree.get_tree_len())
                })
                .unwrap_or(self.index);
            self.insert(insert_offset, &yanked);
            self.fix_normal_cursor_after_mutation();
        }
    }

    pub(super) fn move_to_col_on_current_line(&mut self, target_col: usize) {
        let line_width =
            self.render_lines[self.top_visible_line.pos_into_render_lines + self.row_number].width;
        self.line_column = min(target_col, line_width.saturating_sub(1));
        self.col_hint = target_col;
        self.start_of_line = self
            .line_column
            .saturating_sub(self.window_width.saturating_sub(1));
        self.column_number = self.line_column.saturating_sub(self.start_of_line);
        self.compute_index_from_row_and_col();
        self.compute_new_horizontal_start_line();
    }

    pub(super) fn handle_normal_navigation(&mut self, key_code: KeyCode) {
        match key_code {
            KeyCode::Left | KeyCode::Char('h') => {
                if self.line_column > 0 {
                    self.move_left();
                    self.col_hint = self.line_column;
                    self.compute_new_horizontal_start_line();
                }
            }
            // i did this because my right arrow button is damaged,so am i using the page down to simulate it
            KeyCode::Right | KeyCode::Char('l') => {
                if self.can_move_right_on_current_line() {
                    self.move_right();
                    self.col_hint = self.line_column;
                    self.compute_new_horizontal_start_line();
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_up();
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_down();
            }
            KeyCode::Char('0') | KeyCode::Home => {
                self.move_to_col_on_current_line(0);
            }
            KeyCode::Char('$') | KeyCode::End => {
                self.move_to_col_on_current_line(usize::MAX);
            }
            _ => {}
        }
    }

    pub(super) fn grapheme_before_cursor_metrics(&self) -> Option<(usize, usize)> {
        if self.index == 0 {
            return None;
        }
        let (_, line_text, rel) = self.current_line_parts();
        if rel == 0 {
            if self.index == 0 {
                return None;
            }
            // Cursor is at the beginning of a line: the preceding grapheme is
            // a newline (including CRLF when present).
            let bytes = self.piece_tree.get_bytes_starting_at(self.index - 1);
            if bytes.starts_with(b"\r\n") {
                return Some((2, 0));
            }
            let bytes_before = self
                .piece_tree
                .get_bytes_starting_at(self.index.saturating_sub(2));
            if bytes_before.starts_with(b"\r\n") {
                return Some((2, 0));
            }
            return Some((1, 0));
        }
        let before = &line_text[..rel];
        let grapheme = before.graphemes(true).next_back()?;
        Some((grapheme.len(), grapheme.width()))
    }

    pub(super) fn grapheme_at_cursor_metrics(&self) -> Option<(usize, usize)> {
        let (_, line_text, rel) = self.current_line_parts();
        let after = &line_text[rel..];
        let grapheme = after.graphemes(true).next()?;
        Some((grapheme.len(), grapheme.width()))
    }

    pub(super) fn can_move_right_on_current_line(&self) -> bool {
        let line_width =
            self.render_lines[self.top_visible_line.pos_into_render_lines + self.row_number].width;
        let next_width = self
            .grapheme_at_cursor_metrics()
            .map(|(_, width)| width)
            .unwrap_or(1);
        self.line_column.saturating_add(next_width) < line_width
    }

    pub(super) fn move_left(&mut self) {
        let Some((byte_width, display_width)) = self.grapheme_before_cursor_metrics() else {
            return;
        };
        self.index = self.index.saturating_sub(byte_width);
        self.line_column = self.line_column.saturating_sub(display_width);
    }
    pub(super) fn move_right(&mut self) {
        let content_len = self.piece_tree.get_tree_len();
        let Some((byte_width, display_width)) = self.grapheme_at_cursor_metrics() else {
            return;
        };
        if byte_width == 0 {
            return;
        }
        self.index = min(content_len, self.index.saturating_add(byte_width));
        self.line_column = self.line_column.saturating_add(display_width);
    }
    pub(super) fn move_up(&mut self) {
        if self.row_number == 0 {
            if self.top_visible_line.pos_into_render_lines == 0 {
                if (self.top_visible_line.hard_line_info.hard_line_no as i32 - 1) >= 0 {
                    self.top_visible_line.hard_line_info.hard_line_no -= 1;
                    self.no_of_hard_lines_queried += 1;
                    self.buffer_start_index = self.piece_tree.get_start_offset_of_a_line(
                        self.top_visible_line.hard_line_info.hard_line_no,
                    );
                    self.top_visible_line.hard_line_info.start_idx_in_global_buf =
                        self.buffer_start_index;
                    self.top_visible_line.hard_line_info.pos_into_render_lines = 0;
                    self.refresh_content_for_current_visible_window();
                    if matches!(self.render_lines[0].line_type, LineType::Start) {
                        for (i, line) in self.render_lines.iter().enumerate() {
                            if matches!(line.line_type, LineType::End) {
                                self.top_visible_line.pos_into_render_lines = i;
                                break;
                            }
                        }
                    }
                    self.compute_next_line_col();
                    self.compute_index_from_row_and_col();
                }
            } else {
                self.top_visible_line.pos_into_render_lines -= 1;
                if matches!(
                    self.render_lines[self.top_visible_line.pos_into_render_lines].line_type,
                    LineType::Independent
                ) || matches!(
                    self.render_lines[self.top_visible_line.pos_into_render_lines].line_type,
                    LineType::End
                ) {
                    self.top_visible_line.hard_line_info.hard_line_no -= 1;
                    self.no_of_hard_lines_queried += 1;
                    self.top_visible_line.hard_line_info.start_idx_in_global_buf =
                        self.piece_tree.get_start_offset_of_a_line(
                            self.top_visible_line.hard_line_info.hard_line_no,
                        );
                    if matches!(
                        self.render_lines[self.top_visible_line.pos_into_render_lines].line_type,
                        LineType::End
                    ) {
                        let i = self
                            .snap_to_hard_line_start(self.top_visible_line.pos_into_render_lines);
                        self.top_visible_line.hard_line_info.pos_into_render_lines = i;
                    } else {
                        self.top_visible_line.hard_line_info.pos_into_render_lines =
                            self.top_visible_line.pos_into_render_lines;
                    }
                }
                self.compute_next_line_col();
                self.compute_index_from_row_and_col();
            }
        } else {
            self.row_number -= 1;
            self.compute_next_line_col();
            self.compute_index_from_row_and_col();
        }
    }
    pub(super) fn move_down(&mut self) {
        if self.row_number + 1 >= self.window_height {
            if self.top_visible_line.pos_into_render_lines + self.window_height
                < self.render_lines.len()
            {
                self.top_visible_line.pos_into_render_lines += 1;
                if matches!(
                    self.render_lines[self.top_visible_line.pos_into_render_lines].line_type,
                    LineType::Independent
                ) || matches!(
                    self.render_lines[self.top_visible_line.pos_into_render_lines].line_type,
                    LineType::Start
                ) {
                    self.top_visible_line.hard_line_info.hard_line_no += 1;
                    self.no_of_hard_lines_queried = self.no_of_hard_lines_queried.saturating_sub(1);
                    self.top_visible_line.hard_line_info.start_idx_in_global_buf =
                        self.piece_tree.get_start_offset_of_a_line(
                            self.top_visible_line.hard_line_info.hard_line_no,
                        );
                    self.top_visible_line.hard_line_info.pos_into_render_lines =
                        self.top_visible_line.pos_into_render_lines;
                }
                self.compute_next_line_col();
                self.compute_index_from_row_and_col();
            } else if self.has_more_render_lines_available() {
                self.top_visible_line.pos_into_render_lines += 1;
                let new_top = self.top_visible_line.pos_into_render_lines;
                self.fill_render_lines_for_viewport();
                if new_top < self.render_lines.len() {
                    if matches!(
                        self.render_lines[new_top].line_type,
                        LineType::Independent | LineType::Start
                    ) {
                        self.top_visible_line.hard_line_info.hard_line_no += 1;
                        self.no_of_hard_lines_queried =
                            self.no_of_hard_lines_queried.saturating_sub(1);
                        self.top_visible_line.hard_line_info.start_idx_in_global_buf =
                            self.piece_tree.get_start_offset_of_a_line(
                                self.top_visible_line.hard_line_info.hard_line_no,
                            );
                        self.top_visible_line.hard_line_info.pos_into_render_lines = new_top;
                    }
                    self.compute_next_line_col();
                    self.compute_index_from_row_and_col();
                } else {
                    self.top_visible_line.pos_into_render_lines = new_top.saturating_sub(1);
                }
            }
        } else {
            let remaining = self
                .render_lines
                .len()
                .saturating_sub(self.top_visible_line.pos_into_render_lines);
            self.row_number = min(self.row_number + 1, remaining.saturating_sub(1));
            self.compute_next_line_col();
            self.compute_index_from_row_and_col();
        }
    }
    pub(super) fn compute_next_line_col(&mut self) {
        let previous_line_column = self.line_column;
        let line_width =
            self.render_lines[self.top_visible_line.pos_into_render_lines + self.row_number].width;
        let max_col = if matches!(self.mode, Mode::Insert) {
            line_width
        } else {
            line_width.saturating_sub(1)
        };
        self.line_column = min(self.col_hint, max_col);
        if self.line_column != previous_line_column {
            self.start_of_line = self
                .line_column
                .saturating_sub(self.window_width.saturating_sub(1));
        }
        self.column_number = self
            .line_column
            .saturating_sub(self.start_of_line)
            .min(self.window_width.saturating_sub(1));
    }
    pub(super) fn refresh_to_append_content(&mut self, new_hard_lines_created: usize) {
        let doc = &mut self.documents[self.active_document];
        let keep_len = doc
            .top_visible_line
            .hard_line_info
            .start_idx_in_global_buf
            - doc.buffer_start_index;
        doc.buffer.truncate(keep_len);
        let buffer_before_append_len = doc.buffer.len();
        doc.piece_tree.get_lines_text(
            doc.top_visible_line.hard_line_info.hard_line_no,
            doc.window_height + new_hard_lines_created,
            &mut doc.buffer,
        );
        let truncate_render = doc
            .top_visible_line
            .hard_line_info
            .pos_into_render_lines;
        doc.render_lines.truncate(truncate_render);
        doc.no_of_hard_lines_queried = 0;
        if self.wrap {
            let added_hard_lines = self.buffer[buffer_before_append_len..].lines().count();
            self.no_of_hard_lines_queried = added_hard_lines;
            self.wrap_next_offset = buffer_before_append_len;
            self.wrap_pending_line = None;
            let target = self.top_visible_line.pos_into_render_lines
                + self.window_height
                + new_hard_lines_created
                + 1;
            self.process_wrap_until(target);
            if self.index >= self.buffer_start_index {
                self.ensure_wrap_covers_offset(self.index - self.buffer_start_index);
            }
        } else {
            self.compute_extra_line_starts_with_no_wrap(buffer_before_append_len);
        }
    }
    pub(super) fn refresh_content_for_current_visible_window(&mut self) {
        let doc = &mut self.documents[self.active_document];
        doc.buffer.clear();
        doc.piece_tree.get_lines_text(
            doc.top_visible_line.hard_line_info.hard_line_no,
            doc.window_height,
            &mut doc.buffer,
        );
        doc.render_lines.clear();
        doc.no_of_hard_lines_queried = 0;
        if self.wrap {
            self.compute_line_starts_with_wrap();
        } else {
            self.compute_line_starts_with_no_wrap();
        }
    }

    pub(super) fn visible_start_byte(&self) -> usize {
        let sum_b4_visbiblity: usize = self
            .render_lines
            .iter()
            .skip(self.top_visible_line.hard_line_info.pos_into_render_lines)
            .take(
                self.top_visible_line.pos_into_render_lines
                    - self.top_visible_line.hard_line_info.pos_into_render_lines,
            )
            .map(|line| line.length)
            .sum();
        self.top_visible_line.hard_line_info.start_idx_in_global_buf + sum_b4_visbiblity
    }

    pub(super) fn get_query_range(&self, start: usize) -> Range<usize> {
        let mut end = start;
        let mut render_lines_crossed = 0;
        let mut i = self.top_visible_line.pos_into_render_lines;
        while i < self.render_lines.len()
            && render_lines_crossed < self.window_height
            && end < self.piece_tree.get_tree_len()
        {
            end += self.render_lines[i].length;
            render_lines_crossed += 1;
            i += 1;
        }
        start..end
    }

    pub(super) fn prev_byte_is_cr(&self, index: usize) -> bool {
        index
            .checked_sub(1)
            .and_then(|i| self.piece_tree.get_bytes_starting_at(i).first().copied())
            == Some(b'\r')
    }

    pub(super) fn has_more_hard_lines(&self) -> bool {
        let total_lines = self.piece_tree.get_line_feed_count() + 1;
        self.top_visible_line.hard_line_info.hard_line_no + self.no_of_hard_lines_queried
            < total_lines
            && self.buffer_start_index + self.buffer.len() < self.piece_tree.get_tree_len()
    }

    pub(super) fn has_pending_wrap_content(&self) -> bool {
        self.wrap && (self.wrap_pending_line.is_some() || self.wrap_next_offset < self.buffer.len())
    }
    pub(super) fn has_more_render_lines_available(&self) -> bool {
        self.has_pending_wrap_content() || self.has_more_hard_lines()
    }
    pub(super) fn ensure_wrap_covers_offset(&mut self, relative_offset: usize) {
        if !self.wrap {
            return;
        }
        while self.has_pending_wrap_content() {
            let covered = if relative_offset >= self.buffer.len() {
                !self.has_pending_wrap_content()
            } else {
                self.render_lines
                    .last()
                    .is_some_and(|line| line.start_in_buffer + line.length > relative_offset)
            };
            if covered {
                break;
            }
            let prev_len = self.render_lines.len();
            let step = self.window_height.max(1);
            self.process_wrap_until(prev_len.saturating_add(step));
            if self.render_lines.len() == prev_len {
                break;
            }
        }
    }
    pub(super) fn fill_render_lines_for_viewport(&mut self) {
        let target = self.top_visible_line.pos_into_render_lines + self.window_height + 1;
        if self.wrap {
            if self.has_pending_wrap_content() && self.render_lines.len() < target {
                self.process_wrap_until(target);
            }
            while self.render_lines.len() < target && self.has_more_hard_lines() {
                let prev_buffer_len = self.buffer.len();
                let prev_render_len = self.render_lines.len();
                self.request_more_lines();
                if self.buffer.len() == prev_buffer_len
                    && self.render_lines.len() == prev_render_len
                {
                    break;
                }
            }
        } else {
            while self.render_lines.len() < target && self.has_more_hard_lines() {
                let prev_buffer_len = self.buffer.len();
                self.request_more_lines();
                if self.buffer.len() == prev_buffer_len {
                    break;
                }
            }
        }
    }
    pub(super) fn request_more_lines(&mut self) {
        let previous_buffer_len = self.buffer.len();
        let doc = &mut self.documents[self.active_document];
        doc.piece_tree.get_lines_text(
            doc.top_visible_line.hard_line_info.hard_line_no + doc.no_of_hard_lines_queried,
            doc.window_height,
            &mut doc.buffer,
        );
        if self.wrap {
            if self.buffer.len() == previous_buffer_len {
                return;
            }
            let added_hard_lines = self.buffer[previous_buffer_len..].lines().count();
            self.no_of_hard_lines_queried += added_hard_lines;
            if self.wrap_pending_line.is_none() && self.wrap_next_offset > previous_buffer_len {
                self.wrap_next_offset = previous_buffer_len;
            }
            let target = self.top_visible_line.pos_into_render_lines + self.window_height + 1;
            self.process_wrap_until(target);
        } else {
            self.compute_extra_line_starts_with_no_wrap(previous_buffer_len);
        }
    }
    pub(super) fn compute_index_from_row_and_col(&mut self) {
        let mut sum = 0;
        let current_pos_into_lines = self.top_visible_line.pos_into_render_lines + self.row_number;
        let mut i = self.top_visible_line.hard_line_info.pos_into_render_lines;
        while i < current_pos_into_lines {
            sum += self.render_lines[i].length;
            i += 1;
        }
        let current_line = self.render_lines[current_pos_into_lines];
        let (before_cursor, before_cursor_width) = self.buffer
            [current_line.start_in_buffer..current_line.start_in_buffer + current_line.length]
            .unicode_truncate(self.line_column);
        sum += before_cursor.len();
        let end = current_line.start_in_buffer + current_line.length;
        let suffix_width = current_line.width.saturating_sub(self.start_of_line);
        if suffix_width > 0 {
            let (_, suffix_width_truncated) =
                self.buffer[current_line.start_in_buffer..end].unicode_truncate_start(suffix_width);
            if suffix_width_truncated < suffix_width {
                self.column_number = self
                    .column_number
                    .saturating_sub(suffix_width - suffix_width_truncated);
            }
        }
        self.line_column = before_cursor_width;
        self.index = sum + self.top_visible_line.hard_line_info.start_idx_in_global_buf;
    }
    pub(super) fn compute_position_from_index_due_to_insertion(&mut self) {
        let mut sum = 0;
        let mut current_position = 0;
        let local_index = self.index - self.top_visible_line.hard_line_info.start_idx_in_global_buf;
        let mut hard_lines_passed = 0;
        let last_pos = self.render_lines.len() - 1;
        for (pos, line) in self
            .render_lines
            .iter()
            .enumerate()
            .skip(self.top_visible_line.hard_line_info.pos_into_render_lines)
        {
            let line_end = sum + line.length;
            if local_index < line_end {
                break;
            }
            if local_index == line_end && pos == last_pos {
                break;
            }
            sum = line_end;
            if matches!(line.line_type, LineType::Independent | LineType::End) {
                hard_lines_passed += 1;
            }
            current_position += 1;
        }
        let curr_pos_into_lines =
            self.top_visible_line.hard_line_info.pos_into_render_lines + current_position;
        self.row_number = curr_pos_into_lines - self.top_visible_line.pos_into_render_lines;
        let current_line = self.render_lines[curr_pos_into_lines];
        let offset_in_line = local_index - sum;
        if matches!(current_line.line_type, LineType::Empty) {
            self.line_column = 0;
        } else {
            self.line_column = self.buffer
                [current_line.start_in_buffer..current_line.start_in_buffer + offset_in_line]
                .width();
        }

        if self.row_number >= self.window_height {
            self.top_visible_line.pos_into_render_lines += self.row_number;
            self.top_visible_line.hard_line_info.hard_line_no += hard_lines_passed;
            self.top_visible_line.hard_line_info.start_idx_in_global_buf = self
                .piece_tree
                .get_start_offset_of_a_line(self.top_visible_line.hard_line_info.hard_line_no);
            let i = self.snap_to_hard_line_start(self.top_visible_line.pos_into_render_lines);
            self.top_visible_line.hard_line_info.pos_into_render_lines = i;

            self.row_number = 0;
            if self.wrap {
                self.fill_render_lines_for_viewport();
            }
        }
        self.col_hint = self.line_column;
    }
    pub(super) fn compute_position_from_index_due_to_deletion(&mut self) {
        let mut sum = 0;
        let mut current_position = 0;
        let mut hard_lines_passed = 0;
        let mut i = self.top_visible_line.hard_line_info.pos_into_render_lines;
        if self.index < self.top_visible_line.hard_line_info.start_idx_in_global_buf {
            let mut back_offset = self.top_visible_line.hard_line_info.start_idx_in_global_buf;
            match self.render_lines[i].line_type {
                LineType::Independent | LineType::Start | LineType::Empty => {
                    hard_lines_passed += 1;
                }
                LineType::Between | LineType::End => {}
            }
            while i > 0 {
                i -= 1;
                back_offset = back_offset.saturating_sub(self.render_lines[i].length);
                if back_offset <= self.index {
                    break;
                }
                match self.render_lines[i].line_type {
                    LineType::Independent | LineType::Start | LineType::Empty => {
                        hard_lines_passed += 1;
                    }
                    LineType::Between | LineType::End => {}
                }
            }
            i = self.snap_to_hard_line_start(i);
            self.top_visible_line.hard_line_info.hard_line_no = self
                .top_visible_line
                .hard_line_info
                .hard_line_no
                .saturating_sub(hard_lines_passed);
            self.top_visible_line.hard_line_info.pos_into_render_lines = i;
            self.top_visible_line.hard_line_info.start_idx_in_global_buf = self
                .piece_tree
                .get_start_offset_of_a_line(self.top_visible_line.hard_line_info.hard_line_no);
        }
        let local_index = self.index - self.top_visible_line.hard_line_info.start_idx_in_global_buf;
        hard_lines_passed = 0;
        let last_pos = self.render_lines.len() - 1;
        for (pos, line) in self
            .render_lines
            .iter()
            .enumerate()
            .skip(self.top_visible_line.hard_line_info.pos_into_render_lines)
        {
            let line_end = sum + line.length;
            if local_index < line_end {
                break;
            }
            if local_index == line_end && pos == last_pos {
                break;
            }
            sum = line_end;
            if matches!(line.line_type, LineType::Independent | LineType::End) {
                hard_lines_passed += 1;
            }
            current_position += 1;
        }

        let curr_pos_into_lines = i + current_position;
        let current_line = self.render_lines[curr_pos_into_lines];
        let offset_in_line = local_index - sum;
        if matches!(current_line.line_type, LineType::Empty) {
            self.line_column = 0;
        } else {
            self.line_column = self.buffer
                [current_line.start_in_buffer..current_line.start_in_buffer + offset_in_line]
                .width();
        }
        let candidate_row_number =
            curr_pos_into_lines as i32 - self.top_visible_line.pos_into_render_lines as i32;
        if candidate_row_number < 0 {
            self.top_visible_line.pos_into_render_lines -=
                candidate_row_number.unsigned_abs() as usize;
        }
        self.row_number = curr_pos_into_lines - self.top_visible_line.pos_into_render_lines;
        if self.row_number >= self.window_height {
            self.top_visible_line.pos_into_render_lines += self.row_number;
            self.top_visible_line.hard_line_info.hard_line_no += hard_lines_passed;
            self.top_visible_line.hard_line_info.start_idx_in_global_buf = self
                .piece_tree
                .get_start_offset_of_a_line(self.top_visible_line.hard_line_info.hard_line_no);
            let i = self.snap_to_hard_line_start(self.top_visible_line.pos_into_render_lines);
            self.top_visible_line.hard_line_info.pos_into_render_lines = i;

            self.row_number = 0;
            if self.wrap {
                self.fill_render_lines_for_viewport();
            }
        }
        self.col_hint = self.line_column;
    }
    pub(super) fn compute_new_horizontal_start_line(&mut self) {
        let max_visible_col = self.window_width.saturating_sub(1);
        if self.wrap {
            self.column_number = self.line_column.min(max_visible_col);
            return;
        }
        let end_of_line = self.start_of_line + max_visible_col;
        if self.line_column < self.start_of_line {
            self.start_of_line = self.line_column;
        } else if self.line_column > end_of_line {
            self.start_of_line = self.line_column.saturating_sub(max_visible_col);
        }
        self.column_number = self.line_column.saturating_sub(self.start_of_line);
        let line = self.render_lines[self.top_visible_line.pos_into_render_lines + self.row_number];
        let end = line.start_in_buffer + line.length;
        if line.width > self.start_of_line {
            let suffix_width = line.width - self.start_of_line;
            let (_, suffix_width_truncated) =
                self.buffer[line.start_in_buffer..end].unicode_truncate_start(suffix_width);
            if suffix_width_truncated < suffix_width {
                self.column_number = self
                    .column_number
                    .saturating_sub(suffix_width - suffix_width_truncated);
            }
        }
        self.column_number = self.column_number.min(max_visible_col);
    }
    pub(super) fn compute_line_starts_with_no_wrap(&mut self) {
        if self.buffer.is_empty() {
            self.render_lines.push(TextEditorLine {
                start_in_buffer: 0,
                length: 0,
                line_type: LineType::Empty,
                width: 0,
            });
            return;
        }
        let mut offset = 0;
        let mut no_of_hard_lines = 0;
        {
            let doc = &mut self.documents[self.active_document];
            let buffer = &doc.buffer;
            let render_lines = &mut doc.render_lines;
            for line in buffer.lines() {
                no_of_hard_lines += 1;
                let txt_line = TextEditorLine {
                    start_in_buffer: offset,
                    length: line.len(),
                    line_type: LineType::Independent,
                    width: line.width(),
                };
                render_lines.push(txt_line);
                offset += line.len();
                if offset < buffer.len() && buffer.as_bytes()[offset] == b'\n' {
                    if let Some(last) = render_lines.last_mut() {
                        last.length += 1;
                    }
                    offset += 1;
                } else if offset < buffer.len() && buffer.as_bytes()[offset] == b'\r' {
                    offset += 2;
                    if let Some(last) = render_lines.last_mut() {
                        last.length += 2;
                    }
                }
            }
            doc.no_of_hard_lines_queried = no_of_hard_lines;
        }
        self.push_trailing_empty_line_if_needed();
    }

    pub(super) fn compute_line_starts_with_wrap(&mut self) {
        self.wrap_next_offset = 0;
        self.wrap_pending_line = None;
        if self.buffer.is_empty() {
            self.no_of_hard_lines_queried = 0;
            self.render_lines.push(TextEditorLine {
                start_in_buffer: 0,
                length: 0,
                line_type: LineType::Empty,
                width: 0,
            });
            return;
        }
        self.no_of_hard_lines_queried = self.buffer.lines().count();
        self.process_wrap_until(usize::MAX);
    }

    fn append_ending_to_last_line(&mut self, ending_len: usize) {
        if ending_len > 0
            && let Some(last) = self.render_lines.last_mut()
        {
            last.length += ending_len;
        }
    }

    pub(super) fn process_wrap_until(&mut self, target_render_lines: usize) {
        while self.render_lines.len() < target_render_lines {
            if let Some(pending) = self.wrap_pending_line {
                let start = self.wrap_next_offset;
                if start >= pending.content_end {
                    self.wrap_pending_line = None;
                    self.append_ending_to_last_line(pending.ending_len);
                    self.wrap_next_offset = pending.content_end + pending.ending_len;
                    continue;
                }
                let options = Options::new(self.window_width).preserve_trailing_space(true);
                let pieces: Vec<(usize, usize)> =
                    wrap(&self.buffer[start..pending.content_end], &options)
                        .into_iter()
                        .map(|line| (line.len(), line.width()))
                        .collect();
                if pieces.is_empty() {
                    self.wrap_pending_line = None;
                    self.append_ending_to_last_line(pending.ending_len);
                    self.wrap_next_offset = pending.content_end + pending.ending_len;
                    continue;
                }
                let total = pieces.len();
                let mut inner = start;
                for (i, &(len, width)) in pieces.iter().enumerate() {
                    if self.render_lines.len() >= target_render_lines {
                        self.wrap_next_offset = inner;
                        break;
                    }
                    let is_last = i + 1 == total;
                    let line_type = if is_last {
                        LineType::End
                    } else {
                        LineType::Between
                    };
                    self.render_lines.push(TextEditorLine {
                        start_in_buffer: inner,
                        length: len,
                        line_type,
                        width,
                    });
                    inner += len;
                    self.wrap_next_offset = inner;
                    if is_last {
                        self.append_ending_to_last_line(pending.ending_len);
                        self.wrap_next_offset = pending.content_end + pending.ending_len;
                        self.wrap_pending_line = None;
                    } else if self.render_lines.len() >= target_render_lines {
                        break;
                    }
                }
                continue;
            }

            let start = self.wrap_next_offset;
            if start >= self.buffer.len() {
                break;
            }
            let rest = &self.buffer[start..];
            let Some(line) = rest.lines().next() else {
                break;
            };
            let content_len = line.len();
            let content_end = start + content_len;
            let (ending_len, total_end) = if self.buffer.as_bytes().get(content_end) == Some(&b'\n')
            {
                (1, content_end + 1)
            } else if self.buffer.as_bytes().get(content_end) == Some(&b'\r') {
                (2, content_end + 2)
            } else {
                (0, content_end)
            };
            let line_width = rest[..content_len].width();
            if line_width <= self.window_width {
                self.render_lines.push(TextEditorLine {
                    start_in_buffer: start,
                    length: content_len + ending_len,
                    line_type: LineType::Independent,
                    width: line_width,
                });
                self.wrap_next_offset = total_end;
                continue;
            }

            let options = Options::new(self.window_width).preserve_trailing_space(true);
            let pieces: Vec<(usize, usize)> = wrap(&self.buffer[start..content_end], &options)
                .into_iter()
                .map(|line| (line.len(), line.width()))
                .collect();
            let total = pieces.len();
            if total == 0 {
                self.render_lines.push(TextEditorLine {
                    start_in_buffer: start,
                    length: ending_len,
                    line_type: LineType::Independent,
                    width: 0,
                });
                self.wrap_next_offset = total_end;
                continue;
            }
            let mut inner = start;
            for (i, &(len, width)) in pieces.iter().enumerate() {
                if self.render_lines.len() >= target_render_lines {
                    self.wrap_pending_line = Some(WrapPendingLine {
                        content_end,
                        ending_len,
                    });
                    self.wrap_next_offset = inner;
                    break;
                }
                let line_type = if total == 1 {
                    LineType::Independent
                } else if i == 0 {
                    LineType::Start
                } else if i + 1 == total {
                    LineType::End
                } else {
                    LineType::Between
                };
                self.render_lines.push(TextEditorLine {
                    start_in_buffer: inner,
                    length: len,
                    line_type,
                    width,
                });
                inner += len;
                self.wrap_next_offset = inner;
                if i + 1 == total {
                    self.append_ending_to_last_line(ending_len);
                    self.wrap_next_offset = total_end;
                } else if self.render_lines.len() >= target_render_lines {
                    self.wrap_pending_line = Some(WrapPendingLine {
                        content_end,
                        ending_len,
                    });
                    break;
                }
            }
        }
        if self.wrap_pending_line.is_none() && self.wrap_next_offset >= self.buffer.len() {
            self.push_trailing_empty_line_if_needed();
        }
    }

    pub(super) fn compute_extra_line_starts_with_no_wrap(&mut self, previous_buffer_len: usize) {
        let mut offset = previous_buffer_len;
        let mut no_of_hard_lines = 0;
        {
            let doc = &mut self.documents[self.active_document];
            let buffer = &doc.buffer;
            let render_lines = &mut doc.render_lines;
            let buf = &buffer[previous_buffer_len..];
            if buf.is_empty() {
                if render_lines.is_empty() {
                    render_lines.push(TextEditorLine {
                        start_in_buffer: 0,
                        length: 0,
                        line_type: LineType::Empty,
                        width: 0,
                    });
                }
                return;
            }
            for line in buf.lines() {
                no_of_hard_lines += 1;
                let txt_line = TextEditorLine {
                    start_in_buffer: offset,
                    length: line.len(),
                    line_type: LineType::Independent,
                    width: line.width(),
                };
                render_lines.push(txt_line);
                offset += line.len();
                if offset < buffer.len() && buffer.as_bytes()[offset] == b'\n' {
                    if let Some(last) = render_lines.last_mut() {
                        last.length += 1;
                    }
                    offset += 1;
                } else if offset < buffer.len() && buffer.as_bytes()[offset] == b'\r' {
                    offset += 2;
                    if let Some(last) = render_lines.last_mut() {
                        last.length += 2;
                    }
                }
            }
            doc.no_of_hard_lines_queried += no_of_hard_lines;
        }
        self.push_trailing_empty_line_if_needed();
    }
}
