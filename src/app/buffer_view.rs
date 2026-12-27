use std::{cmp::min, ops::Range};

use crate::text::{fast_str_width, fast_unicode_truncate, fast_unicode_truncate_start};
use crate::view::TextEditorLine;
use crate::view::motion::{
    WordDirection, compute_find_char_in_str, compute_paragraph_motion, compute_word_motion,
};

use super::*;

#[inline]
fn decimal_digits(mut n: usize) -> usize {
    let mut digits = 1usize;
    while n >= 10 {
        n /= 10;
        digits += 1;
    }
    digits
}

#[inline]
fn render_line_content(window_text: &str, line: TextEditorLine) -> &str {
    if matches!(line.line_type, LineType::Empty) || line.length == 0 {
        return "";
    }
    let start = window_text.floor_char_boundary(line.start_in_buffer.min(window_text.len()));
    let end = window_text.floor_char_boundary(
        line.start_in_buffer
            .saturating_add(line.length)
            .min(window_text.len()),
    );
    if end <= start {
        return "";
    }
    let raw = &window_text[start..end];
    if matches!(line.line_type, LineType::Independent | LineType::End) {
        if let Some(stripped) = raw.strip_suffix('\n') {
            stripped.strip_suffix('\r').unwrap_or(stripped)
        } else {
            raw
        }
    } else {
        raw
    }
}

#[inline]
fn line_column_at_offset(window_text: &str, line: TextEditorLine, offset_in_line: usize) -> usize {
    let content = render_line_content(window_text, line);
    if content.is_empty() {
        return 0;
    }
    let clamped = content.floor_char_boundary(offset_in_line.min(content.len()));
    fast_str_width(&content[..clamped])
}

impl App {
    /// Gutter width for a document with `line_count` lines.
    ///
    /// The number column grows with the widest line number, with one leading
    /// padding column followed by the separator column. Small files keep the
    /// classic five-column gutter so the layout stays stable across most docs.
    pub(super) fn gutter_width_for_line_count(line_count: usize) -> u16 {
        let digits = decimal_digits(line_count.max(1)).clamp(3, 10);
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

        if self.active_viewport().render_lines.is_empty()
            && !(width_changed && self.active_view().wrap)
        {
            self.refresh_content_for_current_visible_window();
        }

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
        let (line_no, line_start) = self
            .active_buffer()
            .tree()
            .get_line_and_offset_at(self.active_view().cursor.index.min(len));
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
        let yanked = std::mem::take(&mut self.active_document_mut().yank_buffer);
        if self.active_document().yank_is_linewise {
            let line_range = self.current_line_byte_range();
            let line_no = self.current_hard_line();
            let total_lines = self.active_buffer().tree().get_line_feed_count() + 1;
            let target_cursor = if line_no + 1 < total_lines {
                self.insert(line_range.end, &yanked);
                line_range.end
            } else {
                let payload = format!("\n{}", yanked.trim_end_matches('\n'));
                self.insert(line_range.end, &payload);
                line_range.end.saturating_add(1)
            };
            self.active_document_mut().yank_buffer = yanked;
            let target_cursor = target_cursor.min(self.active_buffer().tree().get_tree_len());
            let (target_line, _) = self
                .active_buffer()
                .tree()
                .get_line_and_offset_at(target_cursor);
            self.jump_to_byte_offset(target_line, target_cursor);
        } else {
            let cursor = self.active_view().cursor.index;
            let at_line_ending = self
                .active_buffer()
                .tree()
                .get_bytes_starting_at(cursor)
                .first()
                .is_some_and(|&b| b == b'\n' || b == b'\r');
            let insert_offset = if at_line_ending {
                cursor
            } else {
                self.grapheme_at_cursor_metrics()
                    .map(|(len, _)| {
                        cursor
                            .saturating_add(len)
                            .min(self.active_buffer().tree().get_tree_len())
                    })
                    .unwrap_or(cursor)
            };
            self.insert(insert_offset, &yanked);
            self.active_document_mut().yank_buffer = yanked;
            self.fix_normal_cursor_after_mutation();
        }
    }

    pub(super) fn move_to_col_on_current_line(&mut self, target_col: usize) {
        let Some(line_width) = self
            .active_viewport()
            .current_render_line()
            .map(|line| line.width)
        else {
            return;
        };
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
                let content_len = self.active_buffer().tree().get_tree_len();
                let Some(line_width) = self
                    .active_viewport()
                    .current_render_line()
                    .map(|line| line.width)
                else {
                    return;
                };
                for _ in 0..count {
                    let Some((byte_width, display_width)) = self.grapheme_at_cursor_metrics()
                    else {
                        break;
                    };
                    if byte_width == 0
                        || self
                            .active_viewport()
                            .line_column
                            .saturating_add(display_width)
                            >= line_width
                    {
                        break;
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
                let line_column = self.active_viewport().line_column;
                self.active_view_mut().cursor.col_hint = line_column;
                self.compute_new_horizontal_start_line();
            }
            Motion::Up => {
                if count == 1 {
                    self.move_up();
                } else {
                    self.move_up_steps(count);
                }
            }
            Motion::Down => {
                if count == 1 {
                    self.move_down();
                } else {
                    self.move_down_steps(count);
                }
            }
            Motion::LineStart => {
                self.move_to_col_on_current_line(0);
            }
            Motion::LineFirstNonBlank => {
                let Some(&line) = self.active_viewport().current_render_line() else {
                    return;
                };
                let content = render_line_content(&self.active_viewport().window_text, line);
                let rel = content
                    .grapheme_indices(true)
                    .find(|(_, grapheme)| !grapheme.chars().all(char::is_whitespace))
                    .map(|(idx, _)| idx)
                    .unwrap_or(0);
                let col = fast_str_width(&content[..rel]);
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
                self.move_up_steps(steps);
            }
            Motion::PageDown => {
                let steps = count.saturating_mul(self.active_view().height.max(1));
                self.move_down_steps(steps);
            }
            Motion::HalfPageUp => {
                let steps = count.saturating_mul((self.active_view().height / 2).max(1));
                self.move_up_steps(steps);
            }
            Motion::HalfPageDown => {
                let steps = count.saturating_mul((self.active_view().height / 2).max(1));
                self.move_down_steps(steps);
            }
            Motion::WordForward => self.apply_word_motion(false, WordDirection::Forward, count),
            Motion::WordForwardBig => self.apply_word_motion(true, WordDirection::Forward, count),
            Motion::WordBackward => self.apply_word_motion(false, WordDirection::Backward, count),
            Motion::WordBackwardBig => self.apply_word_motion(true, WordDirection::Backward, count),
            Motion::WordEnd => self.apply_word_motion(false, WordDirection::End, count),
            Motion::WordEndBig => self.apply_word_motion(true, WordDirection::End, count),
            Motion::ParagraphForward => {
                let cur_line = self.current_hard_line();
                let (target_line, target_offset) =
                    compute_paragraph_motion(self.active_buffer().tree(), cur_line, true, count);
                self.jump_to_byte_offset(target_line, target_offset);
            }
            Motion::ParagraphBackward => {
                let cur_line = self.current_hard_line();
                let (target_line, target_offset) =
                    compute_paragraph_motion(self.active_buffer().tree(), cur_line, false, count);
                self.jump_to_byte_offset(target_line, target_offset);
            }
            Motion::FindChar { ch, forward, till } => {
                let Some(&line) = self.active_viewport().current_render_line() else {
                    return;
                };
                if matches!(line.line_type, LineType::Empty) {
                    return;
                }
                let window_text = &self.active_viewport().window_text;
                let start =
                    window_text.floor_char_boundary(line.start_in_buffer.min(window_text.len()));
                let content = render_line_content(window_text, line);
                let line_global_start = self.active_viewport().buffer_start_index + start;
                let rel = content.floor_char_boundary(
                    self.active_view()
                        .cursor
                        .index
                        .saturating_sub(line_global_start)
                        .min(content.len()),
                );
                let new_rel = compute_find_char_in_str(content, rel, ch, forward, till, count);
                if new_rel != rel {
                    let new_col = fast_str_width(&content[..new_rel]);
                    self.active_view_mut().cursor.index = line_global_start + new_rel;
                    self.active_viewport_mut().line_column = new_col;
                    self.active_view_mut().cursor.col_hint = new_col;
                    self.compute_new_horizontal_start_line();
                }
            }
        }
    }

    fn apply_word_motion(&mut self, big: bool, direction: WordDirection, count: usize) {
        let cursor = self.active_view().cursor.index;
        let tree = self.active_buffer().tree();
        let target = compute_word_motion(tree, cursor, big, direction, count);
        let (line, _) = tree.get_line_and_offset_at(target);
        self.jump_to_byte_offset(line, target);
    }

    fn move_up_steps(&mut self, steps: usize) {
        if steps == 0 {
            return;
        }
        if !self.active_view().wrap {
            let top_hard = self
                .active_viewport()
                .top_visible_line
                .hard_line_info
                .hard_line_no;
            let cur_hard = top_hard + self.active_viewport().row_number;
            let target_hard = cur_hard.saturating_sub(steps);
            if target_hard >= top_hard {
                self.active_viewport_mut().row_number = target_hard - top_hard;
            } else {
                let offset = self
                    .active_buffer()
                    .tree()
                    .get_start_offset_of_a_line(target_hard);
                self.active_viewport_mut().buffer_start_index = offset;
                self.active_viewport_mut().top_visible_line = TopVisibleLine {
                    pos_into_render_lines: 0,
                    hard_line_info: HardLineInfo {
                        start_idx_in_global_buf: offset,
                        hard_line_no: target_hard,
                        pos_into_render_lines: 0,
                    },
                };
                self.active_viewport_mut().row_number = 0;
                self.refresh_content_for_current_visible_window();
            }
            self.compute_next_line_col();
            self.compute_index_from_row_and_col();
            return;
        }

        // Wrapped fast path: advance without recomputing cursor col/index until the end,
        // and when scrolling above the buffered window, batch-load preceding hard lines
        // instead of refreshing the whole viewport once per line.
        let mut rem = steps;
        let take_row = rem.min(self.active_viewport().row_number);
        self.active_viewport_mut().row_number -= take_row;
        rem -= take_row;

        while rem > 0
            && self
                .active_viewport()
                .top_visible_line
                .pos_into_render_lines
                > 0
        {
            self.step_top_visible_up_buffered();
            rem -= 1;
        }

        if rem > 0 {
            let top_hard = self
                .active_viewport()
                .top_visible_line
                .hard_line_info
                .hard_line_no;
            if top_hard > 0 {
                let width = self.active_view().width;
                let height = self.active_view().height;
                let total_lines = self.active_buffer().tree().get_line_feed_count() + 1;
                let top_hard_offset = self
                    .active_buffer()
                    .tree()
                    .get_start_offset_of_a_line(top_hard);

                // Every render row strictly above `top_hard` consumes at least 1 byte,
                // so `rem >= top_hard_offset` is guaranteed to land at line 0, row 0.
                let (target_hard_line, target_sub_row) = if rem >= top_hard_offset {
                    (0, 0)
                } else {
                    const MAX_CHUNK_HARD_LINES: usize = 512;
                    const MAX_CHUNK_BYTES: usize = 64 * 1024;
                    const MAX_SCAN_BYTES: usize = 4 * 1024 * 1024;

                    let tree = self.active_buffer().tree();
                    let mut cur_end_hard = top_hard;
                    let mut rows_remaining = rem;
                    let mut bytes_scanned = 0usize;
                    let mut temp_vp = Viewport::default();
                    let mut found = (0usize, 0usize);

                    while cur_end_hard > 0 {
                        let mut fetch_hard =
                            rows_remaining.min(cur_end_hard).min(MAX_CHUNK_HARD_LINES);
                        let end_off = tree.get_start_offset_of_a_line(cur_end_hard);
                        while fetch_hard > 1
                            && end_off.saturating_sub(
                                tree.get_start_offset_of_a_line(cur_end_hard - fetch_hard),
                            ) > MAX_CHUNK_BYTES
                        {
                            fetch_hard /= 2;
                        }
                        let chunk_start_hard = cur_end_hard - fetch_hard;
                        let start_off = tree.get_start_offset_of_a_line(chunk_start_hard);
                        bytes_scanned =
                            bytes_scanned.saturating_add(end_off.saturating_sub(start_off));

                        temp_vp.window_text.clear();
                        temp_vp.render_lines.clear();
                        temp_vp.buffer_start_index = start_off;
                        tree.get_lines_text(chunk_start_hard, fetch_hard, &mut temp_vp.window_text);
                        temp_vp.compute_line_starts_with_wrap(tree, width);
                        // When `cur_end_hard` is the trailing empty EOF line, `window_text`
                        // ends at `tree.len()` with `\n`, causing wrapping to append a
                        // trailing `LineType::Empty` row for `cur_end_hard` itself. Drop it
                        // so we only count render rows strictly above `cur_end_hard`.
                        if cur_end_hard == total_lines.saturating_sub(1)
                            && temp_vp
                                .render_lines
                                .last()
                                .is_some_and(|l| matches!(l.line_type, LineType::Empty))
                        {
                            temp_vp.render_lines.pop();
                        }

                        let chunk_rows = temp_vp.render_lines.len();
                        if chunk_rows >= rows_remaining {
                            let target_idx = chunk_rows - rows_remaining;
                            let mut hard_line_no = chunk_start_hard;
                            for line in &temp_vp.render_lines[..target_idx] {
                                if matches!(
                                    line.line_type,
                                    LineType::Independent | LineType::End | LineType::Empty
                                ) {
                                    hard_line_no += 1;
                                }
                            }
                            let hard_start_idx = temp_vp.snap_to_hard_line_start(target_idx);
                            let sub_row = target_idx - hard_start_idx;
                            found = (hard_line_no, sub_row);
                            break;
                        }

                        rows_remaining -= chunk_rows;
                        cur_end_hard = chunk_start_hard;
                        if bytes_scanned >= MAX_SCAN_BYTES {
                            found = (cur_end_hard.saturating_sub(rows_remaining), 0);
                            break;
                        }
                    }
                    found
                };

                let new_buf_start = self
                    .active_buffer()
                    .tree()
                    .get_start_offset_of_a_line(target_hard_line);
                self.active_viewport_mut().buffer_start_index = new_buf_start;
                self.active_viewport_mut().top_visible_line = TopVisibleLine {
                    pos_into_render_lines: 0,
                    hard_line_info: HardLineInfo {
                        start_idx_in_global_buf: new_buf_start,
                        hard_line_no: target_hard_line,
                        pos_into_render_lines: 0,
                    },
                };
                self.refresh_content_for_current_visible_window();
                if target_sub_row > 0 {
                    let doc = &mut self.documents[self.active_document];
                    let buf = self.buffers.get(doc.buffer_id).expect("tab buffer");
                    let target_render = target_sub_row + height + 1;
                    doc.viewport.process_wrap_until(
                        target_render,
                        width,
                        buf.tree().get_tree_len(),
                    );
                    doc.viewport.top_visible_line.pos_into_render_lines =
                        target_sub_row.min(doc.viewport.render_lines.len().saturating_sub(1));
                    self.fill_render_lines_for_viewport();
                }
            }
        }

        self.compute_next_line_col();
        self.compute_index_from_row_and_col();
    }

    fn step_top_visible_up_buffered(&mut self) {
        let cur_top = self
            .active_viewport()
            .top_visible_line
            .pos_into_render_lines;
        if cur_top == 0 {
            return;
        }
        let new_top = cur_top - 1;
        let Some(&line) = self.active_viewport().render_lines.get(new_top) else {
            return;
        };
        self.active_viewport_mut()
            .top_visible_line
            .pos_into_render_lines = new_top;
        if matches!(line.line_type, LineType::Independent | LineType::End) {
            let hard_start_pos = if matches!(line.line_type, LineType::End) {
                self.snap_to_hard_line_start(new_top)
            } else {
                new_top
            };
            let hard_start_offset = self
                .active_viewport()
                .render_lines
                .get(hard_start_pos)
                .map_or(0, |l| l.start_in_buffer);
            let vp = self.active_viewport_mut();
            vp.top_visible_line.hard_line_info.hard_line_no = vp
                .top_visible_line
                .hard_line_info
                .hard_line_no
                .saturating_sub(1);
            vp.no_of_hard_lines_queried = vp.no_of_hard_lines_queried.saturating_add(1);
            vp.top_visible_line.hard_line_info.pos_into_render_lines = hard_start_pos;
            vp.top_visible_line.hard_line_info.start_idx_in_global_buf =
                vp.buffer_start_index.saturating_add(hard_start_offset);
        }
    }

    fn move_down_steps(&mut self, steps: usize) {
        if steps == 0 {
            return;
        }
        if !self.active_view().wrap {
            let total_lines = self.active_buffer().tree().get_line_feed_count() + 1;
            let max_line = total_lines.saturating_sub(1);
            let height = self.active_view().height.max(1);
            let top_hard = self
                .active_viewport()
                .top_visible_line
                .hard_line_info
                .hard_line_no;
            let cur_hard = top_hard + self.active_viewport().row_number;
            let target_hard = cur_hard.saturating_add(steps).min(max_line);
            if target_hard < top_hard + height {
                let target_row = target_hard - top_hard;
                let needed_render = self
                    .active_viewport()
                    .top_visible_line
                    .pos_into_render_lines
                    + target_row
                    + 1;
                if needed_render > self.active_viewport().render_lines.len() {
                    self.fill_render_lines_for_viewport();
                }
                let remaining = self.active_viewport().render_lines.len().saturating_sub(
                    self.active_viewport()
                        .top_visible_line
                        .pos_into_render_lines,
                );
                self.active_viewport_mut().row_number =
                    min(target_row, remaining.saturating_sub(1));
            } else {
                let new_top = target_hard + 1 - height;
                let offset = self
                    .active_buffer()
                    .tree()
                    .get_start_offset_of_a_line(new_top);
                self.active_viewport_mut().buffer_start_index = offset;
                self.active_viewport_mut().top_visible_line = TopVisibleLine {
                    pos_into_render_lines: 0,
                    hard_line_info: HardLineInfo {
                        start_idx_in_global_buf: offset,
                        hard_line_no: new_top,
                        pos_into_render_lines: 0,
                    },
                };
                self.active_viewport_mut().row_number = height - 1;
                self.refresh_content_for_current_visible_window();
                let remaining = self.active_viewport().render_lines.len();
                if self.active_viewport().row_number >= remaining {
                    self.active_viewport_mut().row_number = remaining.saturating_sub(1);
                }
            }
            self.compute_next_line_col();
            self.compute_index_from_row_and_col();
            return;
        }

        // Wrapped fast path: advance rows/top_visible_line without running
        // compute_next_line_col / compute_index_from_row_and_col on intermediate rows.
        let height = self.active_view().height.max(1);
        let tree_len = self.active_buffer().tree().get_tree_len();
        let cur_top_offset = self
            .active_viewport()
            .top_visible_line
            .hard_line_info
            .start_idx_in_global_buf;
        if steps >= tree_len.saturating_sub(cur_top_offset).saturating_add(1) {
            let total_lines = self.active_buffer().tree().get_line_feed_count() + 1;
            let last_hard = total_lines.saturating_sub(1);
            let start_hard = last_hard.saturating_sub(height);
            let start_offset = self
                .active_buffer()
                .tree()
                .get_start_offset_of_a_line(start_hard);
            self.active_viewport_mut().buffer_start_index = start_offset;
            self.active_viewport_mut().top_visible_line = TopVisibleLine {
                pos_into_render_lines: 0,
                hard_line_info: HardLineInfo {
                    start_idx_in_global_buf: start_offset,
                    hard_line_no: start_hard,
                    pos_into_render_lines: 0,
                },
            };
            self.active_viewport_mut().row_number = 0;
            self.refresh_content_for_current_visible_window();
            while self.has_more_hard_lines() {
                let prev_len = self.active_viewport().window_text.len();
                self.request_more_lines();
                if self.active_viewport().window_text.len() == prev_len {
                    break;
                }
            }
            let width = self.active_view().width;
            self.active_viewport_mut()
                .process_wrap_until(usize::MAX, width, tree_len);
            let total_render = self.active_viewport().render_lines.len();
            if total_render > 0 {
                let target_top = total_render.saturating_sub(height);
                let mut hard_line_no = start_hard;
                for line in &self.active_viewport().render_lines[..target_top] {
                    if matches!(
                        line.line_type,
                        LineType::Independent | LineType::End | LineType::Empty
                    ) {
                        hard_line_no += 1;
                    }
                }
                let hard_start_pos = self.snap_to_hard_line_start(target_top);
                let hard_start_buf = self
                    .active_buffer()
                    .tree()
                    .get_start_offset_of_a_line(hard_line_no);
                let hard_lines_passed = hard_line_no.saturating_sub(start_hard);
                self.active_viewport_mut().top_visible_line = TopVisibleLine {
                    pos_into_render_lines: target_top,
                    hard_line_info: HardLineInfo {
                        start_idx_in_global_buf: hard_start_buf,
                        hard_line_no,
                        pos_into_render_lines: hard_start_pos,
                    },
                };
                self.active_viewport_mut().no_of_hard_lines_queried = self
                    .active_viewport()
                    .no_of_hard_lines_queried
                    .saturating_sub(hard_lines_passed);
                self.active_viewport_mut().row_number = total_render - 1 - target_top;
            }
            self.compute_next_line_col();
            self.compute_index_from_row_and_col();
            return;
        }

        const COMPACT_WINDOW_BYTES: usize = 256 * 1024;
        const MAX_SCAN_BYTES: usize = 4 * 1024 * 1024;
        let start_scan_offset = cur_top_offset;

        for step_idx in 0..steps {
            if self.active_viewport().row_number + 1 >= height {
                let pos = self
                    .active_viewport()
                    .top_visible_line
                    .pos_into_render_lines;
                if pos + height < self.active_viewport().render_lines.len() {
                    self.step_top_visible_down_buffered();
                } else if self.has_more_render_lines_available() {
                    self.fill_render_lines_for_viewport();
                    if pos + height < self.active_viewport().render_lines.len() {
                        self.step_top_visible_down_buffered();
                    } else {
                        break;
                    }
                } else {
                    break;
                }

                if self.active_viewport().window_text.len() > COMPACT_WINDOW_BYTES {
                    let top = self.active_viewport().top_visible_line;
                    if top.pos_into_render_lines > 0
                        && top.pos_into_render_lines == top.hard_line_info.pos_into_render_lines
                    {
                        let offset = top.hard_line_info.start_idx_in_global_buf;
                        self.active_viewport_mut().buffer_start_index = offset;
                        self.active_viewport_mut().top_visible_line = TopVisibleLine {
                            pos_into_render_lines: 0,
                            hard_line_info: HardLineInfo {
                                start_idx_in_global_buf: offset,
                                hard_line_no: top.hard_line_info.hard_line_no,
                                pos_into_render_lines: 0,
                            },
                        };
                        self.refresh_content_for_current_visible_window();
                        if offset.saturating_sub(start_scan_offset) >= MAX_SCAN_BYTES {
                            let rem_steps = steps - step_idx - 1;
                            if rem_steps > 0 {
                                let total_lines =
                                    self.active_buffer().tree().get_line_feed_count() + 1;
                                let max_line = total_lines.saturating_sub(1);
                                let target_hard = top
                                    .hard_line_info
                                    .hard_line_no
                                    .saturating_add(rem_steps)
                                    .min(max_line);
                                let target_offset = self
                                    .active_buffer()
                                    .tree()
                                    .get_start_offset_of_a_line(target_hard);
                                self.active_viewport_mut().buffer_start_index = target_offset;
                                self.active_viewport_mut().top_visible_line = TopVisibleLine {
                                    pos_into_render_lines: 0,
                                    hard_line_info: HardLineInfo {
                                        start_idx_in_global_buf: target_offset,
                                        hard_line_no: target_hard,
                                        pos_into_render_lines: 0,
                                    },
                                };
                                self.active_viewport_mut().row_number = 0;
                                self.refresh_content_for_current_visible_window();
                            }
                            break;
                        }
                    }
                }
            } else {
                let remaining = self.active_viewport().render_lines.len().saturating_sub(
                    self.active_viewport()
                        .top_visible_line
                        .pos_into_render_lines,
                );
                let next_row = min(
                    self.active_viewport().row_number + 1,
                    remaining.saturating_sub(1),
                );
                if next_row == self.active_viewport().row_number {
                    break;
                }
                self.active_viewport_mut().row_number = next_row;
            }
        }
        self.compute_next_line_col();
        self.compute_index_from_row_and_col();
    }

    fn step_top_visible_down_buffered(&mut self) {
        let next_top = self
            .active_viewport()
            .top_visible_line
            .pos_into_render_lines
            .saturating_add(1);
        let Some(&line) = self.active_viewport().render_lines.get(next_top) else {
            return;
        };
        self.active_viewport_mut()
            .top_visible_line
            .pos_into_render_lines = next_top;
        if matches!(
            line.line_type,
            LineType::Independent | LineType::Start | LineType::Empty
        ) {
            let vp = self.active_viewport_mut();
            vp.top_visible_line.hard_line_info.hard_line_no = vp
                .top_visible_line
                .hard_line_info
                .hard_line_no
                .saturating_add(1);
            vp.no_of_hard_lines_queried = vp.no_of_hard_lines_queried.saturating_sub(1);
            vp.top_visible_line.hard_line_info.start_idx_in_global_buf =
                vp.buffer_start_index.saturating_add(line.start_in_buffer);
            vp.top_visible_line.hard_line_info.pos_into_render_lines = next_top;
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
        let cursor = self.active_view().cursor.index;
        if cursor == 0 {
            return None;
        }
        // Fast path directly on `viewport.window_text` without allocating a line String.
        let vp = self.active_viewport();
        let buf_start = vp.buffer_start_index;
        if cursor > buf_start && cursor <= buf_start + vp.window_text.len() {
            let rel = cursor - buf_start;
            let bytes = vp.window_text.as_bytes();
            let prev = bytes[rel - 1];
            if prev == b'\n' {
                if rel >= 2 && bytes[rel - 2] == b'\r' {
                    return Some((2, 0));
                }
                return Some((1, 0));
            }
            // A printable ASCII byte not preceded by a combining/non-ASCII char
            // (and not CR before LF) is always a standalone 1-byte, 1-col grapheme.
            if (0x20..=0x7e).contains(&prev)
                && (rel < 2 || bytes[rel - 2] < 0x80)
                && (rel >= bytes.len() || bytes[rel] < 0x80)
            {
                return Some((1, 1));
            }
        }
        let (_, line_text, rel) = self.current_line_parts();
        if rel == 0 {
            // Cursor is at the beginning of a line: the preceding grapheme is
            // a newline (including CRLF when present).
            let bytes = self
                .active_buffer()
                .tree()
                .get_bytes_starting_at(cursor - 1);
            if bytes.starts_with(b"\r\n") {
                return Some((2, 0));
            }
            let bytes_before = self
                .active_buffer()
                .tree()
                .get_bytes_starting_at(cursor.saturating_sub(2));
            if bytes_before.starts_with(b"\r\n") {
                return Some((2, 0));
            }
            return Some((1, 0));
        }
        let rel = line_text.floor_char_boundary(rel.min(line_text.len()));
        let before = &line_text[..rel];
        let grapheme = before.graphemes(true).next_back()?;
        Some((grapheme.len(), fast_str_width(grapheme)))
    }

    pub(super) fn grapheme_at_cursor_metrics(&self) -> Option<(usize, usize)> {
        let cursor = self.active_view().cursor.index;
        let vp = self.active_viewport();
        let buf_start = vp.buffer_start_index;
        if cursor >= buf_start && cursor < buf_start + vp.window_text.len() {
            let rel = cursor - buf_start;
            let bytes = vp.window_text.as_bytes();
            let cur = bytes[rel];
            if (0x20..=0x7e).contains(&cur) && (rel + 1 >= bytes.len() || bytes[rel + 1] < 0x80) {
                return Some((1, 1));
            }
        }
        let (_, line_text, rel) = self.current_line_parts();
        let rel = line_text.floor_char_boundary(rel.min(line_text.len()));
        let after = &line_text[rel..];
        let grapheme = after.graphemes(true).next()?;
        Some((grapheme.len(), fast_str_width(grapheme)))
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
                let cur_hard = self
                    .active_viewport()
                    .top_visible_line
                    .hard_line_info
                    .hard_line_no;
                if cur_hard > 0 {
                    let new_hard = cur_hard.saturating_sub(1);
                    let new_offset = self
                        .active_buffer()
                        .tree()
                        .get_start_offset_of_a_line(new_hard);
                    {
                        let vp = self.active_viewport_mut();
                        vp.top_visible_line.hard_line_info.hard_line_no = new_hard;
                        vp.no_of_hard_lines_queried = vp.no_of_hard_lines_queried.saturating_add(1);
                        vp.buffer_start_index = new_offset;
                        vp.top_visible_line.hard_line_info.start_idx_in_global_buf = new_offset;
                        vp.top_visible_line.hard_line_info.pos_into_render_lines = 0;
                    }
                    self.refresh_content_for_current_visible_window();
                    if self
                        .active_viewport()
                        .render_lines
                        .first()
                        .is_some_and(|l| matches!(l.line_type, LineType::Start))
                    {
                        let width = self.active_view().width;
                        let tree_len = self.active_buffer().tree().get_tree_len();
                        self.active_viewport_mut()
                            .ensure_first_hard_line_wrapped(width, tree_len);
                        if let Some(i) = self
                            .active_viewport()
                            .render_lines
                            .iter()
                            .position(|line| matches!(line.line_type, LineType::End))
                        {
                            self.active_viewport_mut()
                                .top_visible_line
                                .pos_into_render_lines = i;
                        }
                    }
                    self.compute_next_line_col();
                    self.compute_index_from_row_and_col();
                }
            } else {
                self.step_top_visible_up_buffered();
                self.compute_next_line_col();
                self.compute_index_from_row_and_col();
            }
        } else {
            self.active_viewport_mut().row_number =
                self.active_viewport().row_number.saturating_sub(1);
            self.compute_next_line_col();
            self.compute_index_from_row_and_col();
        }
    }
    pub(super) fn move_down(&mut self) {
        let height = self.active_view().height;
        if self.active_viewport().row_number + 1 >= height {
            let pos = self
                .active_viewport()
                .top_visible_line
                .pos_into_render_lines;
            if pos.saturating_add(height) < self.active_viewport().render_lines.len() {
                self.step_top_visible_down_buffered();
                self.compute_next_line_col();
                self.compute_index_from_row_and_col();
            } else if self.has_more_render_lines_available() {
                self.fill_render_lines_for_viewport();
                if pos.saturating_add(height) < self.active_viewport().render_lines.len() {
                    self.step_top_visible_down_buffered();
                    self.compute_next_line_col();
                    self.compute_index_from_row_and_col();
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
        let Some(line_width) = self
            .active_viewport()
            .current_render_line()
            .map(|line| line.width)
        else {
            return;
        };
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
        if self.active_viewport().render_lines.is_empty() {
            return;
        }
        let last_pos = self.active_viewport().render_lines.len() - 1;
        let current_pos_into_lines = (self
            .active_viewport()
            .top_visible_line
            .pos_into_render_lines
            + self.active_viewport().row_number)
            .min(last_pos);
        let i = self
            .active_viewport()
            .top_visible_line
            .hard_line_info
            .pos_into_render_lines
            .min(current_pos_into_lines);
        let mut sum: usize = self
            .active_viewport()
            .render_lines
            .get(i..current_pos_into_lines)
            .map_or(0, |slice| slice.iter().map(|line| line.length).sum());
        let Some(&current_line) = self
            .active_viewport()
            .render_lines
            .get(current_pos_into_lines)
        else {
            return;
        };
        let content = render_line_content(&self.active_viewport().window_text, current_line);
        let (before_cursor, before_cursor_width) =
            fast_unicode_truncate(content, self.active_viewport().line_column);
        sum += before_cursor.len();
        let suffix_width = current_line
            .width
            .saturating_sub(self.active_viewport().start_of_line);
        if suffix_width > 0 {
            let (_, suffix_width_truncated) = fast_unicode_truncate_start(content, suffix_width);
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
                .active_viewport()
                .top_visible_line
                .hard_line_info
                .start_idx_in_global_buf;
    }
    fn ensure_render_lines_non_empty(&mut self) -> bool {
        if self.active_viewport().render_lines.is_empty() {
            self.refresh_content_for_current_visible_window();
            if self.active_viewport().render_lines.is_empty() {
                self.active_viewport_mut().row_number = 0;
                self.active_viewport_mut().line_column = 0;
                self.active_view_mut().cursor.col_hint = 0;
                return false;
            }
        }
        true
    }

    fn ensure_wrap_covers_cursor(&mut self) {
        if self.active_view().wrap
            && self.active_view().cursor.index >= self.active_viewport().buffer_start_index
        {
            self.ensure_wrap_covers_offset(
                self.active_view().cursor.index - self.active_viewport().buffer_start_index,
            );
        }
    }

    /// Scans forward from `start_pos` to place the cursor row/column and
    /// scrolls the viewport down if the cursor overflows the visible height.
    fn finish_position_from_index(&mut self, start_pos: usize) {
        let Some(last_pos) = self.active_viewport().render_lines.len().checked_sub(1) else {
            return;
        };
        let start_pos = start_pos.min(last_pos);
        let local_index = self.active_view().cursor.index.saturating_sub(
            self.active_viewport()
                .top_visible_line
                .hard_line_info
                .start_idx_in_global_buf,
        );
        let mut sum = 0;
        let mut current_position = 0;
        let mut hard_lines_passed = 0;
        for (pos, line) in self
            .active_viewport()
            .render_lines
            .iter()
            .enumerate()
            .skip(start_pos)
        {
            let line_end = sum + line.length;
            if local_index < line_end || pos == last_pos {
                break;
            }
            sum = line_end;
            if matches!(line.line_type, LineType::Independent | LineType::End) {
                hard_lines_passed += 1;
            }
            current_position += 1;
        }
        let curr_pos_into_lines = (start_pos + current_position).min(last_pos);
        let Some(&current_line) = self.active_viewport().render_lines.get(curr_pos_into_lines)
        else {
            return;
        };
        if curr_pos_into_lines
            < self
                .active_viewport()
                .top_visible_line
                .pos_into_render_lines
        {
            self.active_viewport_mut()
                .top_visible_line
                .pos_into_render_lines = curr_pos_into_lines;
        }
        self.active_viewport_mut().row_number = curr_pos_into_lines
            - self
                .active_viewport()
                .top_visible_line
                .pos_into_render_lines;
        let offset_in_line = local_index.saturating_sub(sum);
        self.active_viewport_mut().line_column = line_column_at_offset(
            &self.active_viewport().window_text,
            current_line,
            offset_in_line,
        );

        if self.active_viewport().row_number >= self.active_view().height {
            let overflow_rows = self.active_viewport().row_number;
            let new_top = self
                .active_viewport()
                .top_visible_line
                .pos_into_render_lines
                .saturating_add(overflow_rows);
            let new_hard_line_no = self
                .active_viewport()
                .top_visible_line
                .hard_line_info
                .hard_line_no
                .saturating_add(hard_lines_passed);
            let new_start_idx = self
                .active_buffer()
                .tree()
                .get_start_offset_of_a_line(new_hard_line_no);
            let snapped_pos = self.snap_to_hard_line_start(new_top);
            let vp = self.active_viewport_mut();
            vp.top_visible_line.pos_into_render_lines = new_top;
            vp.top_visible_line.hard_line_info.hard_line_no = new_hard_line_no;
            vp.no_of_hard_lines_queried = vp
                .no_of_hard_lines_queried
                .saturating_sub(hard_lines_passed);
            vp.top_visible_line.hard_line_info.start_idx_in_global_buf = new_start_idx;
            vp.top_visible_line.hard_line_info.pos_into_render_lines = snapped_pos;
            vp.row_number = 0;
            self.fill_render_lines_for_viewport();
        }
        self.active_view_mut().cursor.col_hint = self.active_viewport().line_column;
    }

    pub(super) fn compute_position_from_index_due_to_insertion(&mut self) {
        if !self.ensure_render_lines_non_empty() {
            return;
        }
        if self.active_view().cursor.index
            < self
                .active_viewport()
                .top_visible_line
                .hard_line_info
                .start_idx_in_global_buf
            && self.active_view().cursor.index >= self.active_viewport().buffer_start_index
        {
            self.compute_position_from_index_due_to_deletion();
            return;
        }
        self.ensure_wrap_covers_cursor();
        let start_pos = self
            .active_viewport()
            .top_visible_line
            .hard_line_info
            .pos_into_render_lines;
        self.finish_position_from_index(start_pos);
    }

    pub(super) fn compute_position_from_index_due_to_deletion(&mut self) {
        if !self.ensure_render_lines_non_empty() {
            return;
        }
        self.ensure_wrap_covers_cursor();
        let Some(last_pos) = self.active_viewport().render_lines.len().checked_sub(1) else {
            return;
        };
        let mut i = self
            .active_viewport()
            .top_visible_line
            .hard_line_info
            .pos_into_render_lines
            .min(last_pos);
        if self.active_view().cursor.index
            < self
                .active_viewport()
                .top_visible_line
                .hard_line_info
                .start_idx_in_global_buf
            && i > 0
        {
            let mut hard_lines_passed = 0;
            let mut back_offset = self
                .active_viewport()
                .top_visible_line
                .hard_line_info
                .start_idx_in_global_buf;
            if let Some(line) = self.active_viewport().render_lines.get(i) {
                match line.line_type {
                    LineType::Independent | LineType::Start | LineType::Empty => {
                        hard_lines_passed += 1;
                    }
                    LineType::Between | LineType::End => {}
                }
            }
            while i > 0 {
                i -= 1;
                let Some(line) = self.active_viewport().render_lines.get(i) else {
                    break;
                };
                back_offset = back_offset.saturating_sub(line.length);
                if back_offset <= self.active_view().cursor.index {
                    break;
                }
                match line.line_type {
                    LineType::Independent | LineType::Start | LineType::Empty => {
                        hard_lines_passed += 1;
                    }
                    LineType::Between | LineType::End => {}
                }
            }
            i = self.snap_to_hard_line_start(i);
            let old_hard_line_no = self
                .active_viewport()
                .top_visible_line
                .hard_line_info
                .hard_line_no;
            let new_hard_line_no = old_hard_line_no.saturating_sub(hard_lines_passed);
            let decremented = old_hard_line_no - new_hard_line_no;
            let new_start_idx = self
                .active_buffer()
                .tree()
                .get_start_offset_of_a_line(new_hard_line_no);
            let vp = self.active_viewport_mut();
            vp.top_visible_line.hard_line_info.hard_line_no = new_hard_line_no;
            vp.no_of_hard_lines_queried += decremented;
            vp.top_visible_line.hard_line_info.pos_into_render_lines = i;
            vp.top_visible_line.hard_line_info.start_idx_in_global_buf = new_start_idx;
        }
        self.finish_position_from_index(i);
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
        if let Some(&line) = self
            .active_viewport()
            .render_lines
            .len()
            .checked_sub(1)
            .and_then(|last_pos| {
                let pos = self
                    .active_viewport()
                    .top_visible_line
                    .pos_into_render_lines
                    .saturating_add(self.active_viewport().row_number)
                    .min(last_pos);
                self.active_viewport().render_lines.get(pos)
            })
            .filter(|line| line.width > self.active_viewport().start_of_line)
        {
            let suffix_width = line.width - self.active_viewport().start_of_line;
            let content = render_line_content(&self.active_viewport().window_text, line);
            let (_, suffix_width_truncated) = fast_unicode_truncate_start(content, suffix_width);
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
    #[cfg(test)]
    pub(super) fn compute_line_starts_with_no_wrap(&mut self) {
        let doc = &mut self.documents[self.active_document];
        let buffer = self.buffers.get(doc.buffer_id).expect("tab buffer");
        doc.viewport.compute_line_starts_with_no_wrap(buffer.tree());
    }
    #[cfg(test)]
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
    pub(super) fn query_range(&self, start: usize) -> Range<usize> {
        self.active_viewport().query_range(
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

    fn buffer_text(app: &App) -> String {
        let mut out = String::new();
        app.active_buffer().tree().get_text(&mut out);
        out
    }

    #[test]
    fn normal_mode_empty_line_navigation_and_insert_stays_on_empty_line() {
        let mut app = app_with("abc\n\ndef", 40, 10, false);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.active_view().cursor.index, 4);
        assert_eq!(app.current_hard_line(), 1);

        for key in ['0', '$', '^'] {
            press(&mut app, KeyCode::Char(key));
            assert_eq!(
                app.active_view().cursor.index,
                4,
                "pressing '{key}' on empty line must not advance past '\\n'"
            );
            assert_eq!(app.current_hard_line(), 1);
        }

        press(&mut app, KeyCode::Char('i'));
        press(&mut app, KeyCode::Char('X'));
        assert_eq!(buffer_text(&app), "abc\nX\ndef");
        assert_eq!(app.active_view().cursor.index, 5);

        // Also verify CRLF empty lines.
        let mut crlf = app_with("abc\r\n\r\ndef", 40, 10, false);
        press(&mut crlf, KeyCode::Char('j'));
        assert_eq!(crlf.active_view().cursor.index, 5);
        press(&mut crlf, KeyCode::Char('$'));
        assert_eq!(crlf.active_view().cursor.index, 5);
        press(&mut crlf, KeyCode::Char('i'));
        press(&mut crlf, KeyCode::Char('Y'));
        assert_eq!(buffer_text(&crlf), "abc\r\nY\r\ndef");
    }

    #[test]
    fn insert_mode_eol_down_and_up_do_not_jump_past_newline() {
        let mut app = app_with("abcd\nef\nghij", 40, 10, false);
        // Move to end of line 0 and append (Insert mode at EOL, col 4, index 4 == '\n').
        press(&mut app, KeyCode::Char('$'));
        press(&mut app, KeyCode::Char('a'));
        assert!(matches!(app.active_document().mode, Mode::Insert));
        assert_eq!(app.active_view().cursor.index, 4);
        assert_eq!(app.active_viewport().line_column, 4);

        // Down onto shorter line 1 ("ef\n", bytes 5..8): cursor must land at EOL (index 7), NOT 8.
        press(&mut app, KeyCode::Down);
        assert_eq!(app.current_hard_line(), 1);
        assert_eq!(app.active_view().cursor.index, 7);
        assert_eq!(app.active_viewport().line_column, 2);

        // Down onto line 2 ("ghij", bytes 8..12): cursor lands at col 4 (index 12).
        press(&mut app, KeyCode::Down);
        assert_eq!(app.current_hard_line(), 2);
        assert_eq!(app.active_view().cursor.index, 12);

        // Up back onto line 1 ("ef\n"): cursor must stay at index 7 (before '\n'), NOT 8.
        press(&mut app, KeyCode::Up);
        assert_eq!(app.current_hard_line(), 1);
        assert_eq!(app.active_view().cursor.index, 7);

        // Up back onto line 0 ("abcd\n"): cursor must land at index 4 (before '\n'), NOT 5.
        press(&mut app, KeyCode::Up);
        assert_eq!(app.current_hard_line(), 0);
        assert_eq!(app.active_view().cursor.index, 4);
    }

    #[test]
    fn enter_and_open_line_at_bottom_row_preserve_hard_line_queried_invariant() {
        let content: String = (0..50).map(|i| format!("line-{i:02}\n")).collect();
        let mut app = app_with(&content, 40, 24, false);

        // Move to bottom visible row (line 23, row 23).
        for _ in 0..23 {
            press(&mut app, KeyCode::Char('j'));
        }
        assert_eq!(app.current_hard_line(), 23);
        assert_eq!(app.active_viewport().row_number, 23);

        // Open a new line below at the bottom visible row (triggers row_number >= height).
        press(&mut app, KeyCode::Char('o'));
        assert_eq!(app.current_hard_line(), 24);
        assert_eq!(app.active_viewport().row_number, 0);

        // Viewport should have fetched lines below row 0 and preserved the invariant
        // `hard_line_no + no_of_hard_lines_queried == next_unfetched_hard_line`.
        let vp = app.active_viewport();
        let remaining_render = vp
            .render_lines
            .len()
            .saturating_sub(vp.top_visible_line.pos_into_render_lines);
        assert!(
            remaining_render >= app.active_view().height,
            "expected viewport to be filled below row 0, got only {remaining_render} rows"
        );
        let top_hard = vp.top_visible_line.hard_line_info.hard_line_no;
        assert_eq!(top_hard, 24);
        assert_eq!(
            top_hard + vp.no_of_hard_lines_queried,
            49,
            "hard_line_no + no_of_hard_lines_queried must track exact end of window_text"
        );

        // Exit insert mode (unnamed buffer so autosave doesn't write to disk) and scroll down 1 line:
        // must visit line 25 ("line-24"), not line 49!
        app.active_file_mut().file_path.clear();
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.current_hard_line(), 25);
        let (_, line_text, _) = app.current_line_parts();
        assert_eq!(line_text, "line-24\n");

        // Also test Insert-mode Enter at the bottom visible row.
        let mut app2 = app_with(&content, 40, 24, false);
        for _ in 0..23 {
            press(&mut app2, KeyCode::Char('j'));
        }
        press(&mut app2, KeyCode::Char('$'));
        press(&mut app2, KeyCode::Char('a'));
        press(&mut app2, KeyCode::Enter);
        assert_eq!(app2.current_hard_line(), 24);
        press(&mut app2, KeyCode::Down);
        assert_eq!(app2.current_hard_line(), 25);
        let (_, line_text2, _) = app2.current_line_parts();
        assert_eq!(line_text2, "line-24\n");
    }

    #[test]
    fn backward_jump_from_wrapped_top_line_continuation_row_does_not_underflow() {
        // Single long hard line that wraps across 6 visual rows at width 10, followed by more lines.
        let long_line = "alpha bravo charlie delta echo foxtrot golf hotel india juliet\n";
        let content = format!("{long_line}next1\nnext2\nnext3\nnext4\nnext5\n");
        let mut app = app_with(&content, 10, 4, true);

        // Scroll down so top_visible_line is on a continuation row (pos_into_render_lines > 0)
        // of hard line 0 (`hard_line_info.pos_into_render_lines == 0`).
        for _ in 0..5 {
            press(&mut app, KeyCode::Char('j'));
        }
        assert_eq!(
            app.active_viewport()
                .top_visible_line
                .hard_line_info
                .hard_line_no,
            0
        );
        assert!(
            app.active_viewport().top_visible_line.pos_into_render_lines
                > app
                    .active_viewport()
                    .top_visible_line
                    .hard_line_info
                    .pos_into_render_lines,
            "precondition: viewport top must be on a continuation row of hard line 0"
        );

        // Backward word jump `b` inside the same wrapped top hard line must not panic.
        press(&mut app, KeyCode::Char('b'));
        assert!(app.active_view().cursor.index < long_line.len());

        // Scroll back to a continuation row and run `gg` (jumps to byte 0 of hard line 0).
        for _ in 0..5 {
            press(&mut app, KeyCode::Char('j'));
        }
        assert!(app.active_viewport().top_visible_line.pos_into_render_lines > 0);
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.active_view().cursor.index, 0);
        assert_eq!(
            app.active_viewport().top_visible_line.pos_into_render_lines,
            0
        );
        assert_eq!(app.active_viewport().row_number, 0);
    }

    #[test]
    fn paste_yank_handles_last_line_linewise_and_empty_line_charwise() {
        // Linewise yy + p on the last line must place cursor at start of the pasted line, not '\n'.
        let mut app = app_with("first\nsecond", 40, 10, false);
        press(&mut app, KeyCode::Char('j'));
        type_chars(&mut app, "yy");
        press(&mut app, KeyCode::Char('p'));
        assert_eq!(buffer_text(&app), "first\nsecond\nsecond");
        assert_eq!(app.current_hard_line(), 2);
        assert_eq!(app.active_view().cursor.index, 13);

        // Linewise p at bottom visible row where `insert` scrolls past target cursor.
        let many: String = (0..12).map(|i| format!("row{i:02}\n")).collect();
        let mut scroll_app = app_with(&many, 40, 5, false);
        type_chars(&mut scroll_app, "yy");
        for _ in 0..4 {
            press(&mut scroll_app, KeyCode::Char('j'));
        }
        assert_eq!(scroll_app.current_hard_line(), 4);
        press(&mut scroll_app, KeyCode::Char('p'));
        assert_eq!(scroll_app.current_hard_line(), 5);
        let (_, pasted_line, rel) = scroll_app.current_line_parts();
        assert_eq!(pasted_line, "row00\n");
        assert_eq!(rel, 0);

        // Charwise p on an empty line must paste on that empty line, not the next line.
        let mut empty_app = app_with("abc\n\ndef", 40, 10, false);
        press(&mut empty_app, KeyCode::Char('v'));
        press(&mut empty_app, KeyCode::Char('y'));
        assert_eq!(empty_app.active_document().yank_buffer, "a");
        assert!(!empty_app.active_document().yank_is_linewise);
        press(&mut empty_app, KeyCode::Char('j'));
        assert_eq!(empty_app.active_view().cursor.index, 4);
        press(&mut empty_app, KeyCode::Char('p'));
        assert_eq!(buffer_text(&empty_app), "abc\na\ndef");
        assert_eq!(empty_app.current_hard_line(), 1);
        assert_eq!(empty_app.active_view().cursor.index, 4);

        // Charwise p on a CRLF empty line must also paste on that empty line.
        let mut crlf_app = app_with("abc\r\n\r\ndef", 40, 10, false);
        press(&mut crlf_app, KeyCode::Char('v'));
        press(&mut crlf_app, KeyCode::Char('y'));
        press(&mut crlf_app, KeyCode::Char('j'));
        assert_eq!(crlf_app.active_view().cursor.index, 5);
        press(&mut crlf_app, KeyCode::Char('p'));
        assert_eq!(buffer_text(&crlf_app), "abc\r\na\r\ndef");
        assert_eq!(crlf_app.current_hard_line(), 1);
        assert_eq!(crlf_app.active_view().cursor.index, 5);
    }

    #[test]
    fn move_up_steps_from_trailing_empty_eof_line_is_exact_and_huge_counts_are_bounded() {
        // 6 lines total: line0..line4 plus trailing empty EOF line (line 5).
        let content = "line0\nline1\nline2\nline3\nline4\n";
        let mut app = app_with(content, 20, 3, true);
        // Position viewport top directly at the trailing empty EOF line (hard line 5).
        let eof_off = app.active_buffer().tree().get_start_offset_of_a_line(5);
        app.active_viewport_mut().buffer_start_index = eof_off;
        app.active_viewport_mut().top_visible_line = TopVisibleLine {
            pos_into_render_lines: 0,
            hard_line_info: HardLineInfo {
                start_idx_in_global_buf: eof_off,
                hard_line_no: 5,
                pos_into_render_lines: 0,
            },
        };
        app.active_viewport_mut().row_number = 0;
        app.refresh_content_for_current_visible_window();

        // Moving up 2 rows from line 5 must land on line 3 (not line 4!).
        app.move_up_steps(2);
        assert_eq!(app.current_hard_line(), 3);
        assert_eq!(
            app.active_viewport()
                .top_visible_line
                .hard_line_info
                .hard_line_no,
            3
        );
        assert_eq!(app.active_view().cursor.index, 18);

        // Moving down and up with huge counts in wrap mode must land cleanly at bounds
        // without materializing the entire file in `window_text`.
        let big: String = (0..500).map(|i| format!("line-{i:04}-payload\n")).collect();
        let mut big_app = app_with(&big, 20, 10, true);
        big_app.move_down_steps(10_000_000);
        assert_eq!(big_app.current_hard_line(), 500);
        assert_eq!(big_app.active_view().cursor.index, big.len());
        assert!(
            big_app.active_viewport().window_text.len() < big.len() / 2,
            "huge move_down_steps should not materialize the whole file in window_text"
        );

        big_app.move_up_steps(10_000_000);
        assert_eq!(big_app.current_hard_line(), 0);
        assert_eq!(big_app.active_view().cursor.index, 0);
    }

    #[test]
    fn handle_resize_guards_empty_render_lines() {
        let mut app = app_with("hello\nworld\n", 40, 10, false);
        app.active_viewport_mut().render_lines.clear();
        // Same width/height resize when render_lines is empty must not panic and must repopulate.
        app.handle_resize(45, 15);
        assert!(!app.active_viewport().render_lines.is_empty());
        // Changing width while render_lines is empty must also not panic.
        app.active_viewport_mut().render_lines.clear();
        app.handle_resize(60, 15);
        assert!(!app.active_viewport().render_lines.is_empty());
    }

    #[test]
    fn move_down_onto_empty_trailing_line_keeps_hard_line_and_offset_synced() {
        for wrap in [false, true] {
            let mut app = app_with("a\nb\n", 20, 1, wrap);
            app.move_down();
            assert_eq!(app.current_hard_line(), 1, "wrap={wrap}");
            assert_eq!(app.active_view().cursor.index, 2, "wrap={wrap}");

            app.move_down();
            let top = app.active_viewport().top_visible_line;
            assert_eq!(
                top.hard_line_info.hard_line_no, 2,
                "scrolling onto LineType::Empty must increment hard_line_no (wrap={wrap})"
            );
            assert_eq!(
                top.hard_line_info.start_idx_in_global_buf, 4,
                "start_idx_in_global_buf must track trailing EOF offset (wrap={wrap})"
            );
            assert_eq!(app.current_hard_line(), 2, "wrap={wrap}");
            assert_eq!(app.active_view().cursor.index, 4, "wrap={wrap}");
            assert_eq!(
                app.active_viewport().render_lines[top.pos_into_render_lines].line_type,
                LineType::Empty,
                "wrap={wrap}"
            );

            app.move_up();
            assert_eq!(app.current_hard_line(), 1, "wrap={wrap}");
            assert_eq!(app.active_view().cursor.index, 2, "wrap={wrap}");
        }
    }

    #[test]
    fn empty_render_lines_do_not_panic_in_movement_or_positioning_helpers() {
        let mut app = app_with("hello\nworld\n", 40, 10, false);
        app.active_viewport_mut().render_lines.clear();

        app.move_to_col_on_current_line(5);
        app.apply_editor_motion(Motion::Right, 1);
        app.apply_editor_motion(Motion::LineFirstNonBlank, 1);
        app.apply_editor_motion(
            Motion::FindChar {
                ch: 'l',
                forward: true,
                till: false,
            },
            1,
        );
        app.compute_next_line_col();
        app.compute_index_from_row_and_col();
        app.compute_new_horizontal_start_line();
        app.step_top_visible_down_buffered();
        app.step_top_visible_up_buffered();
        app.move_down();
        app.move_up();

        // Also guard step_top_visible_up_buffered when pos_into_render_lines > 0 with empty lines.
        app.active_viewport_mut()
            .top_visible_line
            .pos_into_render_lines = 1;
        app.step_top_visible_up_buffered();
        assert_eq!(
            app.active_viewport().top_visible_line.pos_into_render_lines,
            1
        );
    }

    #[test]
    fn paste_yank_preserves_yank_buffer_without_cloning() {
        let mut linewise = app_with("alpha\nbeta", 40, 10, false);
        type_chars(&mut linewise, "yy");
        press(&mut linewise, KeyCode::Char('p'));
        assert_eq!(linewise.active_document().yank_buffer, "alpha\n");
        assert_eq!(buffer_text(&linewise), "alpha\nalpha\nbeta");

        let mut last_line = app_with("alpha\nbeta", 40, 10, false);
        press(&mut last_line, KeyCode::Char('j'));
        type_chars(&mut last_line, "yy");
        press(&mut last_line, KeyCode::Char('p'));
        assert_eq!(last_line.active_document().yank_buffer, "beta\n");
        assert_eq!(buffer_text(&last_line), "alpha\nbeta\nbeta");

        let mut charwise = app_with("abc", 40, 10, false);
        press(&mut charwise, KeyCode::Char('v'));
        press(&mut charwise, KeyCode::Char('y'));
        press(&mut charwise, KeyCode::Char('p'));
        assert_eq!(charwise.active_document().yank_buffer, "a");
        assert_eq!(buffer_text(&charwise), "aabc");
    }
}
