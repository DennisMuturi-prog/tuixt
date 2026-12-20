use std::{cmp::min, ops::Range};

use unicode_width::UnicodeWidthStr;

use super::*;

impl App {
    /// Gutter width for a document with `line_count` lines.
    ///
    /// The number column grows with the widest line number, with one leading
    /// padding column followed by the separator column. Small files keep the
    /// classic five-column gutter so the layout stays stable across most docs.
    pub(super) fn gutter_width_for_line_count(line_count: usize) -> u16 {
        let digits = line_count.max(1).to_string().len().clamp(3, 10);
        (digits + 2) as u16
    }

    pub(super) fn editor_gutter_width(&self) -> u16 {
        if self.documents.is_empty() {
            return Self::gutter_width_for_line_count(1);
        }
        let line_count = self.active_buffer().tree().get_line_feed_count() + 1;
        Self::gutter_width_for_line_count(line_count)
    }

    pub(super) fn handle_resize(&mut self, width: u16, height: u16) {
        if height < 11 || width < 11 {
            return;
        }

        let gutter_width = self.editor_gutter_width();
        let height = (height - 5) as usize;
        let width = width.saturating_sub(gutter_width).max(1) as usize;

        let width_changed = self.active_view().width != width;
        let height_changed = self.active_view().height != height;

        self.active_view_mut().width = width;
        self.active_view_mut().height = height;

        if width_changed && self.active_view().wrap {
            self.active_viewport_mut()
                .top_visible_line
                .hard_line_info
                .pos_into_render_lines = 0;
            self.active_viewport_mut()
                .top_visible_line
                .pos_into_render_lines = 0;
            self.active_viewport_mut().buffer_start_index = self
                .active_viewport()
                .top_visible_line
                .hard_line_info
                .start_idx_in_global_buf;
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
            if self.active_view().cursor.index >= self.active_viewport().buffer_start_index {
                self.ensure_wrap_covers_offset(
                    self.active_view().cursor.index - self.active_viewport().buffer_start_index,
                );
            }
            self.compute_position_from_index_due_to_insertion();
        } else if height_changed && self.active_viewport().row_number >= self.active_view().height {
            self.compute_position_from_index_due_to_insertion();
        }

        if width_changed {
            self.compute_new_horizontal_start_line();
        }

        while self.active_viewport().render_lines.len().saturating_sub(
            self.active_viewport()
                .top_visible_line
                .pos_into_render_lines,
        ) < self.active_view().height
            && self.has_more_render_lines_available()
        {
            let prev_buffer_len = self.active_viewport().window_text.len();
            let prev_render_len = self.active_viewport().render_lines.len();
            self.fill_render_lines_for_viewport();
            if self.active_viewport().window_text.len() == prev_buffer_len
                && self.active_viewport().render_lines.len() == prev_render_len
            {
                break;
            }
        }
    }

    pub(super) fn current_line_byte_range(&self) -> Range<usize> {
        let line_no = self.current_hard_line();
        let line_start = self
            .active_buffer()
            .tree()
            .get_start_offset_of_a_line(line_no);
        let total_lines = self.active_buffer().tree().get_line_feed_count() + 1;
        let line_end = if line_no + 1 < total_lines {
            self.active_buffer()
                .tree()
                .get_start_offset_of_a_line(line_no + 1)
        } else {
            self.active_buffer().tree().get_tree_len()
        };
        line_start..line_end
    }

    pub(super) fn yank_current_line(&mut self) {
        let range = self.current_line_byte_range();
        let mut yanked = String::new();
        if !range.is_empty() {
            self.active_buffer()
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
        let line_no = self.current_hard_line();
        let total_lines = self.active_buffer().tree().get_line_feed_count() + 1;
        let line_range = self.current_line_byte_range();
        let mut yanked = String::new();
        if !line_range.is_empty() {
            self.active_buffer().tree().get_sub_text(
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
                    .active_buffer()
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

    pub(super) fn clamp_normal_cursor_to_valid_grapheme(&mut self) {
        let len = self.active_buffer().tree().get_tree_len();
        if len == 0 {
            self.active_view_mut().cursor.index = 0;
            return;
        }
        let pos = self.byte_offset_to_lsp_position(self.active_view().cursor.index.min(len));
        let line_no = pos.line as usize;
        let line_start = self
            .active_buffer()
            .tree()
            .get_start_offset_of_a_line(line_no);
        let mut line_text = String::new();
        self.active_buffer()
            .tree()
            .get_line_text(line_no, &mut line_text);
        let content = line_text.trim_end_matches(&['\r', '\n'][..]);
        let line_end = line_start + content.len();
        if self.active_view().cursor.index > line_end
            || (self.active_view().cursor.index >= line_end && !content.is_empty())
        {
            self.active_view_mut().cursor.index = content
                .graphemes(true)
                .next_back()
                .map(|g| line_end - g.len())
                .unwrap_or(line_start);
            self.active_view_mut().cursor.index = self.active_view().cursor.index.max(line_start);
        }
    }

    pub(super) fn fix_normal_cursor_after_mutation(&mut self) {
        let before = self.active_view().cursor.index;
        self.clamp_normal_cursor_to_valid_grapheme();
        if self.active_view().cursor.index != before {
            self.compute_position_from_index_due_to_insertion();
            self.compute_new_horizontal_start_line();
        }
    }

    pub(super) fn paste_yank(&mut self) {
        if self.active_document().yank_buffer.is_empty() {
            return;
        }
        let yanked = self.active_document().yank_buffer.clone();
        if self.active_document().yank_is_linewise {
            let line_range = self.current_line_byte_range();
            let line_no = self.current_hard_line();
            let total_lines = self.active_buffer().tree().get_line_feed_count() + 1;
            let (insert_offset, payload) = if line_no + 1 < total_lines {
                (line_range.end, yanked)
            } else {
                (
                    line_range.end,
                    format!("\n{}", yanked.trim_end_matches('\n')),
                )
            };
            self.insert(insert_offset, &payload);
            self.active_view_mut().cursor.index = insert_offset;
            self.compute_position_from_index_due_to_insertion();
            self.compute_new_horizontal_start_line();
        } else {
            let insert_offset = self
                .grapheme_at_cursor_metrics()
                .map(|(len, _)| {
                    self.active_view()
                        .cursor
                        .index
                        .saturating_add(len)
                        .min(self.active_buffer().tree().get_tree_len())
                })
                .unwrap_or(self.active_view().cursor.index);
            self.insert(insert_offset, &yanked);
            self.fix_normal_cursor_after_mutation();
        }
    }

    pub(super) fn move_to_col_on_current_line(&mut self, target_col: usize) {
        let line_width = self.active_viewport().render_lines[self
            .active_viewport()
            .top_visible_line
            .pos_into_render_lines
            + self.active_viewport().row_number]
            .width;
        self.active_viewport_mut().line_column = min(target_col, line_width.saturating_sub(1));
        self.active_view_mut().cursor.col_hint = target_col;
        self.active_viewport_mut().start_of_line = self
            .active_viewport()
            .line_column
            .saturating_sub(self.active_view().width.saturating_sub(1));
        self.active_viewport_mut().column_number = self
            .active_viewport()
            .line_column
            .saturating_sub(self.active_viewport().start_of_line);
        self.compute_index_from_row_and_col();
        self.compute_new_horizontal_start_line();
    }

    /// Apply a shared normal-mode motion to the windowed file editor while
    /// keeping the lazy viewport geometry in sync.
    pub(super) fn apply_editor_motion(&mut self, motion: Motion, count: usize) {
        let count = count.max(1);
        match motion {
            Motion::Left => {
                for _ in 0..count {
                    if self.active_viewport().line_column > 0 {
                        self.move_left();
                        let line_column = self.active_viewport().line_column;
                        self.active_view_mut().cursor.col_hint = line_column;
                        self.compute_new_horizontal_start_line();
                    }
                }
            }
            Motion::Right => {
                for _ in 0..count {
                    if self.can_move_right_on_current_line() {
                        self.move_right();
                        let line_column = self.active_viewport().line_column;
                        self.active_view_mut().cursor.col_hint = line_column;
                        self.compute_new_horizontal_start_line();
                    }
                }
            }
            Motion::Up => {
                for _ in 0..count {
                    self.move_up();
                }
            }
            Motion::Down => {
                for _ in 0..count {
                    self.move_down();
                }
            }
            Motion::LineStart => {
                self.move_to_col_on_current_line(0);
            }
            Motion::LineFirstNonBlank => {
                let line = self.active_viewport().render_lines[self
                    .active_viewport()
                    .top_visible_line
                    .pos_into_render_lines
                    + self.active_viewport().row_number];
                let start = line.start_in_buffer;
                let end = (start + line.length).min(self.active_viewport().window_text.len());
                let raw = &self.active_viewport().window_text[start..end];
                let content = raw.trim_end_matches(['\r', '\n']);
                let rel = content
                    .grapheme_indices(true)
                    .find(|(_, grapheme)| !grapheme.chars().all(char::is_whitespace))
                    .map(|(idx, _)| idx)
                    .unwrap_or(0);
                let col = content[..rel].width();
                self.move_to_col_on_current_line(col);
            }
            Motion::LineEnd => {
                self.move_to_col_on_current_line(usize::MAX);
            }
            Motion::DocumentStart(line_no) => {
                let last_line = self.active_buffer().tree().get_line_feed_count();
                let target = line_no
                    .map(|line| line.saturating_sub(1))
                    .unwrap_or(0)
                    .min(last_line);
                self.jump_to_document_line(target);
            }
            Motion::DocumentEnd(line_no) => {
                let last_line = self.active_buffer().tree().get_line_feed_count();
                let target = line_no
                    .map(|line| line.saturating_sub(1))
                    .unwrap_or(last_line)
                    .min(last_line);
                self.jump_to_document_line(target);
            }
            Motion::PageUp => {
                let steps = count.saturating_mul(self.active_view().height.max(1));
                for _ in 0..steps {
                    self.move_up();
                }
            }
            Motion::PageDown => {
                let steps = count.saturating_mul(self.active_view().height.max(1));
                for _ in 0..steps {
                    self.move_down();
                }
            }
            Motion::HalfPageUp => {
                let steps = count.saturating_mul((self.active_view().height / 2).max(1));
                for _ in 0..steps {
                    self.move_up();
                }
            }
            Motion::HalfPageDown => {
                let steps = count.saturating_mul((self.active_view().height / 2).max(1));
                for _ in 0..steps {
                    self.move_down();
                }
            }
            motion @ (Motion::WordForward
            | Motion::WordForwardBig
            | Motion::WordBackward
            | Motion::WordBackwardBig
            | Motion::WordEnd
            | Motion::WordEndBig
            | Motion::ParagraphForward
            | Motion::ParagraphBackward
            | Motion::FindChar { .. }) => {
                let mut temp = self.active_view().clone();
                temp.apply_motion(self.active_buffer().tree(), motion, count);
                let target = temp
                    .cursor
                    .index
                    .min(self.active_buffer().tree().get_tree_len());
                let pos = self.byte_offset_to_lsp_position(target);
                self.jump_to_lsp_position(pos);
            }
        }
    }

    pub(super) fn jump_to_document_line(&mut self, target_line: usize) {
        let line_start = self
            .active_buffer()
            .tree()
            .get_start_offset_of_a_line(target_line);
        let mut line_text = String::new();
        self.active_buffer()
            .tree()
            .get_line_text(target_line, &mut line_text);
        let content = line_text.trim_end_matches(['\r', '\n']);
        let rel = content
            .grapheme_indices(true)
            .find(|(_, grapheme)| !grapheme.chars().all(char::is_whitespace))
            .map(|(idx, _)| idx)
            .unwrap_or(0);
        self.jump_to_byte_offset(target_line, line_start + rel);
    }

    pub(super) fn grapheme_before_cursor_metrics(&self) -> Option<(usize, usize)> {
        if self.active_view().cursor.index == 0 {
            return None;
        }
        let (_, line_text, rel) = self.current_line_parts();
        if rel == 0 {
            if self.active_view().cursor.index == 0 {
                return None;
            }
            // Cursor is at the beginning of a line: the preceding grapheme is
            // a newline (including CRLF when present).
            let bytes = self
                .active_buffer()
                .tree()
                .get_bytes_starting_at(self.active_view().cursor.index - 1);
            if bytes.starts_with(b"\r\n") {
                return Some((2, 0));
            }
            let bytes_before = self
                .active_buffer()
                .tree()
                .get_bytes_starting_at(self.active_view().cursor.index.saturating_sub(2));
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
        let line_width = self.active_viewport().render_lines[self
            .active_viewport()
            .top_visible_line
            .pos_into_render_lines
            + self.active_viewport().row_number]
            .width;
        let next_width = self
            .grapheme_at_cursor_metrics()
            .map(|(_, width)| width)
            .unwrap_or(1);
        self.active_viewport()
            .line_column
            .saturating_add(next_width)
            < line_width
    }

    pub(super) fn move_left(&mut self) {
        let Some((byte_width, display_width)) = self.grapheme_before_cursor_metrics() else {
            return;
        };
        self.active_view_mut().cursor.index =
            self.active_view().cursor.index.saturating_sub(byte_width);
        self.active_viewport_mut().line_column = self
            .active_viewport()
            .line_column
            .saturating_sub(display_width);
    }
    pub(super) fn move_right(&mut self) {
        let content_len = self.active_buffer().tree().get_tree_len();
        let Some((byte_width, display_width)) = self.grapheme_at_cursor_metrics() else {
            return;
        };
        if byte_width == 0 {
            return;
        }
        self.active_view_mut().cursor.index = min(
            content_len,
            self.active_view().cursor.index.saturating_add(byte_width),
        );
        self.active_viewport_mut().line_column = self
            .active_viewport()
            .line_column
            .saturating_add(display_width);
    }
    pub(super) fn move_up(&mut self) {
        if self.active_viewport().row_number == 0 {
            if self
                .active_viewport()
                .top_visible_line
                .pos_into_render_lines
                == 0
            {
                if (self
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
                        .start_idx_in_global_buf = self.active_viewport().buffer_start_index;
                    self.active_viewport_mut()
                        .top_visible_line
                        .hard_line_info
                        .pos_into_render_lines = 0;
                    self.refresh_content_for_current_visible_window();
                    if matches!(
                        self.active_viewport().render_lines[0].line_type,
                        LineType::Start
                    ) {
                        for (i, line) in self.active_viewport().render_lines.iter().enumerate() {
                            if matches!(line.line_type, LineType::End) {
                                self.active_viewport_mut()
                                    .top_visible_line
                                    .pos_into_render_lines = i;
                                break;
                            }
                        }
                    }
                    self.compute_next_line_col();
                    self.compute_index_from_row_and_col();
                }
            } else {
                self.active_viewport_mut()
                    .top_visible_line
                    .pos_into_render_lines -= 1;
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
                        let i = self.snap_to_hard_line_start(
                            self.active_viewport()
                                .top_visible_line
                                .pos_into_render_lines,
                        );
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
                }
                self.compute_next_line_col();
                self.compute_index_from_row_and_col();
            }
        } else {
            self.active_viewport_mut().row_number -= 1;
            self.compute_next_line_col();
            self.compute_index_from_row_and_col();
        }
    }
    pub(super) fn move_down(&mut self) {
        if self.active_viewport().row_number + 1 >= self.active_view().height {
            if self
                .active_viewport()
                .top_visible_line
                .pos_into_render_lines
                + self.active_view().height
                < self.active_viewport().render_lines.len()
            {
                self.active_viewport_mut()
                    .top_visible_line
                    .pos_into_render_lines += 1;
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
                self.compute_next_line_col();
                self.compute_index_from_row_and_col();
            } else if self.has_more_render_lines_available() {
                self.active_viewport_mut()
                    .top_visible_line
                    .pos_into_render_lines += 1;
                let new_top = self
                    .active_viewport()
                    .top_visible_line
                    .pos_into_render_lines;
                self.fill_render_lines_for_viewport();
                if new_top < self.active_viewport().render_lines.len() {
                    if matches!(
                        self.active_viewport().render_lines[new_top].line_type,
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
                            .pos_into_render_lines = new_top;
                    }
                    self.compute_next_line_col();
                    self.compute_index_from_row_and_col();
                } else {
                    self.active_viewport_mut()
                        .top_visible_line
                        .pos_into_render_lines = new_top.saturating_sub(1);
                }
            }
        } else {
            let remaining = self.active_viewport().render_lines.len().saturating_sub(
                self.active_viewport()
                    .top_visible_line
                    .pos_into_render_lines,
            );
            self.active_viewport_mut().row_number = min(
                self.active_viewport().row_number + 1,
                remaining.saturating_sub(1),
            );
            self.compute_next_line_col();
            self.compute_index_from_row_and_col();
        }
    }
    pub(super) fn compute_next_line_col(&mut self) {
        let previous_line_column = self.active_viewport().line_column;
        let line_width = self.active_viewport().render_lines[self
            .active_viewport()
            .top_visible_line
            .pos_into_render_lines
            + self.active_viewport().row_number]
            .width;
        let max_col = if matches!(self.active_document().mode, Mode::Insert) {
            line_width
        } else {
            line_width.saturating_sub(1)
        };
        self.active_viewport_mut().line_column = min(self.active_view().cursor.col_hint, max_col);
        if self.active_viewport().line_column != previous_line_column {
            self.active_viewport_mut().start_of_line = self
                .active_viewport()
                .line_column
                .saturating_sub(self.active_view().width.saturating_sub(1));
        }
        self.active_viewport_mut().column_number = self
            .active_viewport()
            .line_column
            .saturating_sub(self.active_viewport().start_of_line)
            .min(self.active_view().width.saturating_sub(1));
    }

    pub(super) fn compute_index_from_row_and_col(&mut self) {
        let mut sum = 0;
        let current_pos_into_lines = self
            .active_viewport()
            .top_visible_line
            .pos_into_render_lines
            + self.active_viewport().row_number;
        let mut i = self
            .active_viewport()
            .top_visible_line
            .hard_line_info
            .pos_into_render_lines;
        while i < current_pos_into_lines {
            sum += self.active_viewport().render_lines[i].length;
            i += 1;
        }
        let current_line = self.active_viewport().render_lines[current_pos_into_lines];
        let (before_cursor, before_cursor_width) = self.active_viewport().window_text
            [current_line.start_in_buffer..current_line.start_in_buffer + current_line.length]
            .unicode_truncate(self.active_viewport().line_column);
        sum += before_cursor.len();
        let end = current_line.start_in_buffer + current_line.length;
        let suffix_width = current_line
            .width
            .saturating_sub(self.active_viewport().start_of_line);
        if suffix_width > 0 {
            let (_, suffix_width_truncated) = self.active_viewport().window_text
                [current_line.start_in_buffer..end]
                .unicode_truncate_start(suffix_width);
            if suffix_width_truncated < suffix_width {
                self.active_viewport_mut().column_number = self
                    .active_viewport()
                    .column_number
                    .saturating_sub(suffix_width - suffix_width_truncated);
            }
        }
        self.active_viewport_mut().line_column = before_cursor_width;
        self.active_view_mut().cursor.index = sum
            + self
                .active_viewport_mut()
                .top_visible_line
                .hard_line_info
                .start_idx_in_global_buf;
    }
    pub(super) fn compute_position_from_index_due_to_insertion(&mut self) {
        let mut sum = 0;
        let mut current_position = 0;
        let local_index = self.active_view().cursor.index.saturating_sub(
            self.active_viewport()
                .top_visible_line
                .hard_line_info
                .start_idx_in_global_buf,
        );
        let mut hard_lines_passed = 0;
        let last_pos = self.active_viewport().render_lines.len() - 1;
        for (pos, line) in self.active_viewport().render_lines.iter().enumerate().skip(
            self.active_viewport()
                .top_visible_line
                .hard_line_info
                .pos_into_render_lines,
        ) {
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
        let curr_pos_into_lines = self
            .active_viewport()
            .top_visible_line
            .hard_line_info
            .pos_into_render_lines
            + current_position;
        self.active_viewport_mut().row_number = curr_pos_into_lines
            - self
                .active_viewport()
                .top_visible_line
                .pos_into_render_lines;
        let current_line = self.active_viewport().render_lines[curr_pos_into_lines];
        let offset_in_line = local_index.saturating_sub(sum);
        if matches!(current_line.line_type, LineType::Empty) {
            self.active_viewport_mut().line_column = 0;
        } else {
            self.active_viewport_mut().line_column = self.active_viewport().window_text
                [current_line.start_in_buffer..current_line.start_in_buffer + offset_in_line]
                .width();
        }

        if self.active_viewport().row_number >= self.active_view().height {
            self.active_viewport_mut()
                .top_visible_line
                .pos_into_render_lines += self.active_viewport().row_number;
            self.active_viewport_mut()
                .top_visible_line
                .hard_line_info
                .hard_line_no += hard_lines_passed;
            self.active_viewport_mut()
                .top_visible_line
                .hard_line_info
                .start_idx_in_global_buf = self.active_buffer().tree().get_start_offset_of_a_line(
                self.active_viewport()
                    .top_visible_line
                    .hard_line_info
                    .hard_line_no,
            );
            let i = self.snap_to_hard_line_start(
                self.active_viewport()
                    .top_visible_line
                    .pos_into_render_lines,
            );
            self.active_viewport_mut()
                .top_visible_line
                .hard_line_info
                .pos_into_render_lines = i;

            self.active_viewport_mut().row_number = 0;
            if self.active_view().wrap {
                self.fill_render_lines_for_viewport();
            }
        }
        self.active_view_mut().cursor.col_hint = self.active_viewport_mut().line_column;
    }
    pub(super) fn compute_position_from_index_due_to_deletion(&mut self) {
        let mut sum = 0;
        let mut current_position = 0;
        let mut hard_lines_passed = 0;
        let mut i = self
            .active_viewport()
            .top_visible_line
            .hard_line_info
            .pos_into_render_lines;
        if self.active_view().cursor.index
            < self
                .active_viewport()
                .top_visible_line
                .hard_line_info
                .start_idx_in_global_buf
        {
            let mut back_offset = self
                .active_viewport()
                .top_visible_line
                .hard_line_info
                .start_idx_in_global_buf;
            match self.active_viewport().render_lines[i].line_type {
                LineType::Independent | LineType::Start | LineType::Empty => {
                    hard_lines_passed += 1;
                }
                LineType::Between | LineType::End => {}
            }
            while i > 0 {
                i -= 1;
                back_offset =
                    back_offset.saturating_sub(self.active_viewport().render_lines[i].length);
                if back_offset <= self.active_view().cursor.index {
                    break;
                }
                match self.active_viewport().render_lines[i].line_type {
                    LineType::Independent | LineType::Start | LineType::Empty => {
                        hard_lines_passed += 1;
                    }
                    LineType::Between | LineType::End => {}
                }
            }
            i = self.snap_to_hard_line_start(i);
            self.active_viewport_mut()
                .top_visible_line
                .hard_line_info
                .hard_line_no = self
                .active_viewport()
                .top_visible_line
                .hard_line_info
                .hard_line_no
                .saturating_sub(hard_lines_passed);
            self.active_viewport_mut()
                .top_visible_line
                .hard_line_info
                .pos_into_render_lines = i;
            self.active_viewport_mut()
                .top_visible_line
                .hard_line_info
                .start_idx_in_global_buf = self.active_buffer().tree().get_start_offset_of_a_line(
                self.active_viewport()
                    .top_visible_line
                    .hard_line_info
                    .hard_line_no,
            );
        }
        let local_index = self.active_view().cursor.index.saturating_sub(
            self.active_viewport()
                .top_visible_line
                .hard_line_info
                .start_idx_in_global_buf,
        );
        hard_lines_passed = 0;
        let last_pos = self.active_viewport().render_lines.len() - 1;
        for (pos, line) in self.active_viewport().render_lines.iter().enumerate().skip(
            self.active_viewport()
                .top_visible_line
                .hard_line_info
                .pos_into_render_lines,
        ) {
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
        let current_line = self.active_viewport().render_lines[curr_pos_into_lines];
        let offset_in_line = local_index.saturating_sub(sum);
        if matches!(current_line.line_type, LineType::Empty) {
            self.active_viewport_mut().line_column = 0;
        } else {
            self.active_viewport_mut().line_column = self.active_viewport().window_text
                [current_line.start_in_buffer..current_line.start_in_buffer + offset_in_line]
                .width();
        }
        let candidate_row_number = curr_pos_into_lines as i32
            - self
                .active_viewport()
                .top_visible_line
                .pos_into_render_lines as i32;
        if candidate_row_number < 0 {
            self.active_viewport_mut()
                .top_visible_line
                .pos_into_render_lines -= candidate_row_number.unsigned_abs() as usize;
        }
        self.active_viewport_mut().row_number = curr_pos_into_lines
            - self
                .active_viewport()
                .top_visible_line
                .pos_into_render_lines;
        if self.active_viewport().row_number >= self.active_view().height {
            self.active_viewport_mut()
                .top_visible_line
                .pos_into_render_lines += self.active_viewport().row_number;
            self.active_viewport_mut()
                .top_visible_line
                .hard_line_info
                .hard_line_no += hard_lines_passed;
            self.active_viewport_mut()
                .top_visible_line
                .hard_line_info
                .start_idx_in_global_buf = self.active_buffer().tree().get_start_offset_of_a_line(
                self.active_viewport()
                    .top_visible_line
                    .hard_line_info
                    .hard_line_no,
            );
            let i = self.snap_to_hard_line_start(
                self.active_viewport()
                    .top_visible_line
                    .pos_into_render_lines,
            );
            self.active_viewport_mut()
                .top_visible_line
                .hard_line_info
                .pos_into_render_lines = i;

            self.active_viewport_mut().row_number = 0;
            if self.active_view().wrap {
                self.fill_render_lines_for_viewport();
            }
        }
        self.active_view_mut().cursor.col_hint = self.active_viewport_mut().line_column;
    }
    pub(super) fn compute_new_horizontal_start_line(&mut self) {
        let max_visible_col = self.active_view().width.saturating_sub(1);
        if self.active_view().wrap {
            self.active_viewport_mut().column_number =
                self.active_viewport().line_column.min(max_visible_col);
            return;
        }
        let end_of_line = self.active_viewport().start_of_line + max_visible_col;
        if self.active_viewport().line_column < self.active_viewport().start_of_line {
            self.active_viewport_mut().start_of_line = self.active_viewport().line_column;
        } else if self.active_viewport().line_column > end_of_line {
            self.active_viewport_mut().start_of_line = self
                .active_viewport()
                .line_column
                .saturating_sub(max_visible_col);
        }
        self.active_viewport_mut().column_number = self
            .active_viewport()
            .line_column
            .saturating_sub(self.active_viewport().start_of_line);
        let line = self.active_viewport().render_lines[self
            .active_viewport()
            .top_visible_line
            .pos_into_render_lines
            + self.active_viewport().row_number];
        let end = line.start_in_buffer + line.length;
        if line.width > self.active_viewport().start_of_line {
            let suffix_width = line.width - self.active_viewport().start_of_line;
            let (_, suffix_width_truncated) = self.active_viewport().window_text
                [line.start_in_buffer..end]
                .unicode_truncate_start(suffix_width);
            if suffix_width_truncated < suffix_width {
                self.active_viewport_mut().column_number = self
                    .active_viewport()
                    .column_number
                    .saturating_sub(suffix_width - suffix_width_truncated);
            }
        }
        let column_number = self.active_viewport().column_number.min(max_visible_col);
        self.active_viewport_mut().column_number = column_number;
    }
}

impl App {
    pub(super) fn snap_to_hard_line_start(&self, i: usize) -> usize {
        self.active_viewport().snap_to_hard_line_start(i)
    }
    pub(super) fn current_hard_line(&self) -> usize {
        self.active_viewport().current_hard_line()
    }
    pub(super) fn prev_byte_is_cr(&self, index: usize) -> bool {
        index.checked_sub(1).and_then(|i| {
            self.active_buffer()
                .tree()
                .get_bytes_starting_at(i)
                .first()
                .copied()
        }) == Some(b'\r')
    }
    pub(super) fn compute_line_starts_with_no_wrap(&mut self) {
        let doc = &mut self.documents[self.active_document];
        let buffer = self.buffers.get(doc.buffer_id).expect("tab buffer");
        doc.viewport.compute_line_starts_with_no_wrap(buffer.tree());
    }
    pub(super) fn compute_line_starts_with_wrap(&mut self) {
        let doc = &mut self.documents[self.active_document];
        let width = doc.view.width;
        let buffer = self.buffers.get(doc.buffer_id).expect("tab buffer");
        doc.viewport
            .compute_line_starts_with_wrap(buffer.tree(), width);
    }
    pub(super) fn refresh_content_for_current_visible_window(&mut self) {
        let doc = &mut self.documents[self.active_document];
        let width = doc.view.width;
        let height = doc.view.height;
        let wrap = doc.view.wrap;
        let buffer = self.buffers.get(doc.buffer_id).expect("tab buffer");
        doc.viewport
            .refresh_content_for_current_visible_window(buffer.tree(), width, height, wrap);
    }
    pub(super) fn refresh_to_append_content(&mut self, new_hard_lines_created: usize) {
        let doc = &mut self.documents[self.active_document];
        let width = doc.view.width;
        let height = doc.view.height;
        let wrap = doc.view.wrap;
        let cursor = doc.view.cursor.index;
        let buffer = self.buffers.get(doc.buffer_id).expect("tab buffer");
        doc.viewport.refresh_to_append_content(
            buffer.tree(),
            new_hard_lines_created,
            width,
            height,
            wrap,
            cursor,
        );
    }
    pub(super) fn visible_start_byte(&self) -> usize {
        self.active_viewport().visible_start_byte()
    }
    pub(super) fn get_query_range(&self, start: usize) -> Range<usize> {
        self.active_viewport().get_query_range(
            start,
            self.active_buffer().tree().get_tree_len(),
            self.active_view().height,
        )
    }
    pub(super) fn has_more_hard_lines(&self) -> bool {
        self.active_viewport()
            .has_more_hard_lines(self.active_buffer().tree())
    }
    pub(super) fn has_more_render_lines_available(&self) -> bool {
        self.active_viewport()
            .has_more_render_lines_available(self.active_buffer().tree(), self.active_view().wrap)
    }
    pub(super) fn ensure_wrap_covers_offset(&mut self, relative_offset: usize) {
        let doc = &mut self.documents[self.active_document];
        let width = doc.view.width;
        let height = doc.view.height;
        let buffer = self.buffers.get(doc.buffer_id).expect("tab buffer");
        let text_len = buffer.tree().get_tree_len();
        doc.viewport
            .ensure_wrap_covers_offset(relative_offset, width, height, text_len);
    }
    pub(super) fn fill_render_lines_for_viewport(&mut self) {
        let doc = &mut self.documents[self.active_document];
        let width = doc.view.width;
        let height = doc.view.height;
        let wrap = doc.view.wrap;
        let buffer = self.buffers.get(doc.buffer_id).expect("tab buffer");
        doc.viewport
            .fill_render_lines_for_viewport(buffer.tree(), width, height, wrap);
    }
    pub(super) fn request_more_lines(&mut self) {
        let doc = &mut self.documents[self.active_document];
        let width = doc.view.width;
        let height = doc.view.height;
        let wrap = doc.view.wrap;
        let buffer = self.buffers.get(doc.buffer_id).expect("tab buffer");
        doc.viewport
            .request_more_lines(buffer.tree(), width, height, wrap);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::sync::mpsc;

    fn app_with(content: &str, width: usize, height: usize, wrap: bool) -> App {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            content,
            width,
            height,
            wrap,
            None,
            "test.txt".to_string(),
            None,
            None,
            rx,
        );
        if wrap {
            app.compute_line_starts_with_wrap();
        } else {
            app.compute_line_starts_with_no_wrap();
        }
        app
    }

    fn press(app: &mut App, code: KeyCode) {
        app.handle_key_event(KeyEvent::new(code, KeyModifiers::NONE))
            .unwrap();
    }

    fn type_chars(app: &mut App, text: &str) {
        for ch in text.chars() {
            press(app, KeyCode::Char(ch));
        }
    }

    #[test]
    fn editor_shared_motions_support_counts_words_and_document_bounds() {
        let mut app = app_with("alpha beta\ngamma delta\nlast line", 40, 10, false);
        type_chars(&mut app, "3l");
        assert_eq!(app.active_view().cursor.index, 3);
        press(&mut app, KeyCode::Char('w'));
        assert_eq!(app.active_view().cursor.index, 6);
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.active_view().cursor.index, 0);
        press(&mut app, KeyCode::Char('G'));
        assert_eq!(app.active_view().cursor.index, 23);
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('g'));

        let mut indented = app_with("  indented\nnext", 40, 10, false);
        press(&mut indented, KeyCode::Char('$'));
        assert_eq!(indented.active_view().cursor.index, 9);
        press(&mut indented, KeyCode::Char('^'));
        assert_eq!(indented.active_view().cursor.index, 2);
        type_chars(&mut indented, "2l");
        assert_eq!(indented.active_view().cursor.index, 4);
    }

    #[test]
    fn editor_shared_find_paragraph_and_search_motions() {
        let mut app = app_with("alpha beta\n\ngamma beta\n", 40, 10, false);
        press(&mut app, KeyCode::Char('f'));
        press(&mut app, KeyCode::Char('b'));
        assert_eq!(app.active_view().cursor.index, 6);
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('g'));

        let mut paragraphs = app_with("alpha beta\n\ngamma beta\n", 40, 10, false);
        press(&mut paragraphs, KeyCode::Char('}'));
        assert_eq!(paragraphs.active_view().cursor.index, 11);
        press(&mut paragraphs, KeyCode::Char('{'));
        assert_eq!(paragraphs.active_view().cursor.index, 0);

        let mut search = app_with("one two one two", 40, 10, false);
        press(&mut search, KeyCode::Char('/'));
        type_chars(&mut search, "one");
        press(&mut search, KeyCode::Enter);
        assert_eq!(search.active_view().cursor.index, 8);
        press(&mut search, KeyCode::Char('n'));
        assert_eq!(search.active_view().cursor.index, 0);
        press(&mut search, KeyCode::Char('N'));
        assert_eq!(search.active_view().cursor.index, 8);
    }

    #[test]
    fn editor_visual_mode_uses_shared_parser_and_yank() {
        let mut app = app_with("abcdef", 20, 10, false);
        press(&mut app, KeyCode::Char('v'));
        assert!(matches!(app.active_document().mode, Mode::Visual));
        type_chars(&mut app, "2l");
        assert_eq!(app.active_view().cursor.index, 2);
        press(&mut app, KeyCode::Char('y'));
        assert!(matches!(app.active_document().mode, Mode::Normal));
        assert_eq!(app.active_document().yank_buffer, "abc");
        assert!(!app.active_document().yank_is_linewise);
    }
}
