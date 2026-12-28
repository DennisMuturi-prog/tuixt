use std::cmp::min;

use crate::{
    piece_tree::PieceTree,
    text::{fast_str_width, fast_unicode_truncate, fast_unicode_truncate_start},
    view::{
        Motion, first_nonblank_in_range,
        motion::{
            WordDirection, compute_find_char_in_str, compute_paragraph_motion, compute_word_motion,
        },
    },
};

use super::{
    CursorMode, HardLineInfo, LineType, TopVisibleLine, Viewport, line_column_at_offset,
    slice_render_line_content,
};

impl Viewport {
    pub fn move_to_col_on_current_line(&mut self, target_col: usize) {
        let Some(line_width) = self.current_render_line().map(|line| line.width) else {
            return;
        };
        self.line_column = min(target_col, line_width.saturating_sub(1));
        self.cursor.col_hint = target_col;
        self.start_of_line = self
            .line_column
            .saturating_sub(self.width.saturating_sub(1));
        self.column_number = self.line_column.saturating_sub(self.start_of_line);
        self.compute_index_from_row_and_col();
        self.compute_new_horizontal_start_line();
    }

    /// Apply a shared normal/visual/insert motion to the windowed editor while
    /// keeping the lazy viewport geometry in sync.
    pub fn apply_motion(
        &mut self,
        tree: &PieceTree,
        motion: Motion,
        count: usize,
        mode: CursorMode,
    ) {
        let count = count.max(1);
        match motion {
            Motion::Left => {
                for _ in 0..count {
                    if self.line_column > 0 {
                        self.move_left(tree);
                    } else {
                        break;
                    }
                }
                self.cursor.col_hint = self.line_column;
                self.compute_new_horizontal_start_line();
            }
            Motion::Right => {
                let content_len = tree.get_tree_len();
                let Some(line_width) = self.current_render_line().map(|line| line.width) else {
                    return;
                };
                for _ in 0..count {
                    let Some((byte_width, display_width)) = self.grapheme_at_cursor_metrics(tree)
                    else {
                        break;
                    };
                    if byte_width == 0
                        || self.line_column.saturating_add(display_width) >= line_width
                    {
                        break;
                    }
                    self.cursor.index =
                        min(content_len, self.cursor.index.saturating_add(byte_width));
                    self.line_column = self.line_column.saturating_add(display_width);
                }
                self.cursor.col_hint = self.line_column;
                self.compute_new_horizontal_start_line();
            }
            Motion::Up => {
                if count == 1 {
                    self.move_up(tree, mode);
                } else {
                    self.move_up_steps(tree, count, mode);
                }
            }
            Motion::Down => {
                if count == 1 {
                    self.move_down(tree, mode);
                } else {
                    self.move_down_steps(tree, count, mode);
                }
            }
            Motion::LineStart => {
                self.move_to_col_on_current_line(0);
            }
            Motion::LineFirstNonBlank => {
                let Some(&line) = self.current_render_line() else {
                    return;
                };
                let content = slice_render_line_content(&self.window_text, line);
                let rel = first_nonblank_in_range(content, 0);
                let col = fast_str_width(&content[..rel]);
                self.move_to_col_on_current_line(col);
            }
            Motion::LineEnd => {
                self.move_to_col_on_current_line(usize::MAX);
            }
            Motion::DocumentStart(line_no) => {
                let last_line = tree.get_line_feed_count();
                let target = line_no
                    .map(|line| line.saturating_sub(1))
                    .unwrap_or(0)
                    .min(last_line);
                self.jump_to_document_line(tree, target);
            }
            Motion::DocumentEnd(line_no) => {
                let last_line = tree.get_line_feed_count();
                let target = line_no
                    .map(|line| line.saturating_sub(1))
                    .unwrap_or(last_line)
                    .min(last_line);
                self.jump_to_document_line(tree, target);
            }
            Motion::PageUp => {
                let steps = count.saturating_mul(self.height.max(1));
                self.move_up_steps(tree, steps, mode);
            }
            Motion::PageDown => {
                let steps = count.saturating_mul(self.height.max(1));
                self.move_down_steps(tree, steps, mode);
            }
            Motion::HalfPageUp => {
                let steps = count.saturating_mul((self.height / 2).max(1));
                self.move_up_steps(tree, steps, mode);
            }
            Motion::HalfPageDown => {
                let steps = count.saturating_mul((self.height / 2).max(1));
                self.move_down_steps(tree, steps, mode);
            }
            Motion::WordForward => {
                self.apply_word_motion(tree, false, WordDirection::Forward, count);
            }
            Motion::WordForwardBig => {
                self.apply_word_motion(tree, true, WordDirection::Forward, count);
            }
            Motion::WordBackward => {
                self.apply_word_motion(tree, false, WordDirection::Backward, count);
            }
            Motion::WordBackwardBig => {
                self.apply_word_motion(tree, true, WordDirection::Backward, count);
            }
            Motion::WordEnd => {
                self.apply_word_motion(tree, false, WordDirection::End, count);
            }
            Motion::WordEndBig => {
                self.apply_word_motion(tree, true, WordDirection::End, count);
            }
            Motion::ParagraphForward => {
                let cur_line = self.current_hard_line();
                let (_, target_offset) = compute_paragraph_motion(tree, cur_line, true, count);
                self.jump_to_byte_offset(tree, target_offset);
            }
            Motion::ParagraphBackward => {
                let cur_line = self.current_hard_line();
                let (_, target_offset) = compute_paragraph_motion(tree, cur_line, false, count);
                self.jump_to_byte_offset(tree, target_offset);
            }
            Motion::FindChar { ch, forward, till } => {
                let Some(&line) = self.current_render_line() else {
                    return;
                };
                if matches!(line.line_type, LineType::Empty) {
                    return;
                }
                let start = self
                    .window_text
                    .floor_char_boundary(line.start_in_buffer.min(self.window_text.len()));
                let content = slice_render_line_content(&self.window_text, line);
                let line_global_start = self.buffer_start_index + start;
                let rel = content.floor_char_boundary(
                    self.cursor
                        .index
                        .saturating_sub(line_global_start)
                        .min(content.len()),
                );
                let new_rel = compute_find_char_in_str(content, rel, ch, forward, till, count);
                if new_rel != rel {
                    let new_col = fast_str_width(&content[..new_rel]);
                    self.cursor.index = line_global_start + new_rel;
                    self.line_column = new_col;
                    self.cursor.col_hint = new_col;
                    self.compute_new_horizontal_start_line();
                }
            }
        }
    }

    fn apply_word_motion(
        &mut self,
        tree: &PieceTree,
        big: bool,
        direction: WordDirection,
        count: usize,
    ) {
        let target = compute_word_motion(tree, self.cursor.index, big, direction, count);
        self.jump_to_byte_offset(tree, target);
    }

    pub fn jump_to_document_line(&mut self, tree: &PieceTree, target_line: usize) {
        let line_start = tree.get_start_offset_of_a_line(target_line);
        let mut line_text = String::new();
        tree.get_line_text(target_line, &mut line_text);
        let content = line_text.trim_end_matches(['\r', '\n']);
        let target_offset = first_nonblank_in_range(content, line_start);
        self.jump_to_byte_offset(tree, target_offset);
    }

    pub fn jump_to_byte_offset(&mut self, tree: &PieceTree, target_offset: usize) {
        let target_offset = target_offset.min(tree.get_tree_len());
        let buf_end = self
            .buffer_start_index
            .saturating_add(self.window_text.len());
        if target_offset < self.buffer_start_index || target_offset >= buf_end {
            let total_lines = tree.get_line_feed_count() + 1;
            let target_line = tree
                .get_line_and_offset_at(target_offset)
                .0
                .min(total_lines.saturating_sub(1));
            let new_top_line = target_line.saturating_sub(self.height / 2);
            self.cursor.index = target_offset;
            self.reanchor_to_line(tree, new_top_line);
        } else {
            if self.wrap && target_offset >= self.buffer_start_index {
                let relative_offset = target_offset - self.buffer_start_index;
                self.ensure_wrap_covers_offset(relative_offset, tree.get_tree_len());
            }
            self.cursor.index = target_offset;
        }
        if target_offset < self.top_visible_line.hard_line_info.start_idx_in_global_buf {
            self.compute_position_from_index_due_to_deletion(tree);
        } else {
            self.compute_position_from_index_due_to_insertion(tree);
        }
        self.compute_new_horizontal_start_line();
    }

    pub fn move_left(&mut self, tree: &PieceTree) {
        let Some((byte_width, display_width)) = self.grapheme_before_cursor_metrics(tree) else {
            return;
        };
        self.cursor.index = self.cursor.index.saturating_sub(byte_width);
        self.line_column = self.line_column.saturating_sub(display_width);
    }

    pub fn move_left_and_sync(&mut self, tree: &PieceTree) {
        self.move_left(tree);
        self.cursor.col_hint = self.line_column;
        self.compute_new_horizontal_start_line();
    }

    pub fn move_right(&mut self, tree: &PieceTree) {
        let content_len = tree.get_tree_len();
        let Some((byte_width, display_width)) = self.grapheme_at_cursor_metrics(tree) else {
            return;
        };
        if byte_width == 0 {
            return;
        }
        self.cursor.index = min(content_len, self.cursor.index.saturating_add(byte_width));
        self.line_column = self.line_column.saturating_add(display_width);
    }

    pub fn move_right_and_sync(&mut self, tree: &PieceTree) {
        self.move_right(tree);
        self.cursor.col_hint = self.line_column;
        self.compute_new_horizontal_start_line();
    }

    pub fn step_append_right(&mut self, tree: &PieceTree) {
        let line_width = self.current_render_line().map_or(0, |line| line.width);
        if self.line_column < line_width {
            self.move_right_and_sync(tree);
        }
    }

    pub fn move_up(&mut self, tree: &PieceTree, mode: CursorMode) {
        if self.row_number == 0 {
            if self.top_visible_line.pos_into_render_lines == 0 {
                let cur_hard = self.top_visible_line.hard_line_info.hard_line_no;
                if cur_hard > 0 {
                    let new_hard = cur_hard.saturating_sub(1);
                    let new_offset = tree.get_start_offset_of_a_line(new_hard);
                    self.top_visible_line.hard_line_info.hard_line_no = new_hard;
                    self.no_of_hard_lines_queried = self.no_of_hard_lines_queried.saturating_add(1);
                    self.buffer_start_index = new_offset;
                    self.top_visible_line.hard_line_info.start_idx_in_global_buf = new_offset;
                    self.top_visible_line.hard_line_info.pos_into_render_lines = 0;
                    self.refresh_window(tree);
                    if self
                        .render_lines
                        .first()
                        .is_some_and(|l| matches!(l.line_type, LineType::Start))
                    {
                        self.ensure_first_hard_line_wrapped(tree.get_tree_len());
                        if let Some(i) = self
                            .render_lines
                            .iter()
                            .position(|line| matches!(line.line_type, LineType::End))
                        {
                            self.top_visible_line.pos_into_render_lines = i;
                        }
                    }
                    self.compute_next_line_col(mode);
                    self.compute_index_from_row_and_col();
                }
            } else {
                self.step_top_visible_up_buffered();
                self.compute_next_line_col(mode);
                self.compute_index_from_row_and_col();
            }
        } else {
            self.row_number = self.row_number.saturating_sub(1);
            self.compute_next_line_col(mode);
            self.compute_index_from_row_and_col();
        }
    }

    pub fn move_down(&mut self, tree: &PieceTree, mode: CursorMode) {
        if self.row_number + 1 >= self.height {
            let pos = self.top_visible_line.pos_into_render_lines;
            if pos.saturating_add(self.height) < self.render_lines.len() {
                self.step_top_visible_down_buffered();
                self.compute_next_line_col(mode);
                self.compute_index_from_row_and_col();
            } else if self.has_more_render_lines_available(tree) {
                self.fill_render_lines_for_viewport(tree);
                if pos.saturating_add(self.height) < self.render_lines.len() {
                    self.step_top_visible_down_buffered();
                    self.compute_next_line_col(mode);
                    self.compute_index_from_row_and_col();
                }
            }
        } else {
            let remaining = self
                .render_lines
                .len()
                .saturating_sub(self.top_visible_line.pos_into_render_lines);
            self.row_number = min(self.row_number + 1, remaining.saturating_sub(1));
            self.compute_next_line_col(mode);
            self.compute_index_from_row_and_col();
        }
    }

    pub fn move_up_steps(&mut self, tree: &PieceTree, steps: usize, mode: CursorMode) {
        if steps == 0 {
            return;
        }
        if !self.wrap {
            let top_hard = self.top_visible_line.hard_line_info.hard_line_no;
            let cur_hard = top_hard.saturating_add(self.row_number);
            let target_hard = cur_hard.saturating_sub(steps);
            if target_hard >= top_hard {
                self.row_number = target_hard - top_hard;
            } else {
                let offset = tree.get_start_offset_of_a_line(target_hard);
                self.buffer_start_index = offset;
                self.top_visible_line = TopVisibleLine {
                    pos_into_render_lines: 0,
                    hard_line_info: HardLineInfo {
                        start_idx_in_global_buf: offset,
                        hard_line_no: target_hard,
                        pos_into_render_lines: 0,
                    },
                };
                self.row_number = 0;
                self.refresh_window(tree);
            }
            self.compute_next_line_col(mode);
            self.compute_index_from_row_and_col();
            return;
        }

        // Wrapped fast path: advance without recomputing cursor col/index until the end,
        // and when scrolling above the buffered window, batch-load preceding hard lines
        // instead of refreshing the whole viewport once per line.
        let mut rem = steps;
        let take_row = rem.min(self.row_number);
        self.row_number -= take_row;
        rem -= take_row;

        while rem > 0 && self.top_visible_line.pos_into_render_lines > 0 {
            self.step_top_visible_up_buffered();
            rem -= 1;
        }

        if rem > 0 {
            let top_hard = self.top_visible_line.hard_line_info.hard_line_no;
            if top_hard > 0 {
                let width = self.width;
                let height = self.height;
                let total_lines = tree.get_line_feed_count() + 1;
                let top_hard_offset = tree.get_start_offset_of_a_line(top_hard);

                // Every render row strictly above `top_hard` consumes at least 1 byte,
                // so `rem >= top_hard_offset` is guaranteed to land at line 0, row 0.
                let (target_hard_line, target_sub_row) = if rem >= top_hard_offset {
                    (0, 0)
                } else {
                    const MAX_CHUNK_HARD_LINES: usize = 512;
                    const MAX_CHUNK_BYTES: usize = 64 * 1024;
                    const MAX_SCAN_BYTES: usize = 4 * 1024 * 1024;

                    let mut cur_end_hard = top_hard;
                    let mut rows_remaining = rem;
                    let mut bytes_scanned = 0usize;
                    let mut temp_vp = Self::new(width, height, true);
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
                        temp_vp.compute_line_starts_with_wrap(tree);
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

                let new_buf_start = tree.get_start_offset_of_a_line(target_hard_line);
                self.buffer_start_index = new_buf_start;
                self.top_visible_line = TopVisibleLine {
                    pos_into_render_lines: 0,
                    hard_line_info: HardLineInfo {
                        start_idx_in_global_buf: new_buf_start,
                        hard_line_no: target_hard_line,
                        pos_into_render_lines: 0,
                    },
                };
                self.refresh_window(tree);
                if target_sub_row > 0 {
                    let target_render = target_sub_row + height + 1;
                    self.process_wrap_until(target_render, tree.get_tree_len());
                    self.top_visible_line.pos_into_render_lines =
                        target_sub_row.min(self.render_lines.len().saturating_sub(1));
                    self.fill_render_lines_for_viewport(tree);
                }
            }
        }

        self.compute_next_line_col(mode);
        self.compute_index_from_row_and_col();
    }

    pub fn move_down_steps(&mut self, tree: &PieceTree, steps: usize, mode: CursorMode) {
        if steps == 0 {
            return;
        }
        if !self.wrap {
            let total_lines = tree.get_line_feed_count() + 1;
            let max_line = total_lines.saturating_sub(1);
            let height = self.height.max(1);
            let top_hard = self.top_visible_line.hard_line_info.hard_line_no;
            let cur_hard = top_hard.saturating_add(self.row_number);
            let target_hard = cur_hard.saturating_add(steps).min(max_line);
            if target_hard < top_hard.saturating_add(height) {
                let target_row = target_hard - top_hard;
                let needed_render = self
                    .top_visible_line
                    .pos_into_render_lines
                    .saturating_add(target_row)
                    .saturating_add(1);
                if needed_render > self.render_lines.len() {
                    self.fill_render_lines_for_viewport(tree);
                }
                let remaining = self
                    .render_lines
                    .len()
                    .saturating_sub(self.top_visible_line.pos_into_render_lines);
                self.row_number = min(target_row, remaining.saturating_sub(1));
            } else {
                let new_top = target_hard.saturating_add(1).saturating_sub(height);
                let offset = tree.get_start_offset_of_a_line(new_top);
                self.buffer_start_index = offset;
                self.top_visible_line = TopVisibleLine {
                    pos_into_render_lines: 0,
                    hard_line_info: HardLineInfo {
                        start_idx_in_global_buf: offset,
                        hard_line_no: new_top,
                        pos_into_render_lines: 0,
                    },
                };
                self.row_number = height - 1;
                self.refresh_window(tree);
                let remaining = self.render_lines.len();
                if self.row_number >= remaining {
                    self.row_number = remaining.saturating_sub(1);
                }
            }
            self.compute_next_line_col(mode);
            self.compute_index_from_row_and_col();
            return;
        }

        // Wrapped fast path: advance rows/top_visible_line without running
        // compute_next_line_col / compute_index_from_row_and_col on intermediate rows.
        let height = self.height.max(1);
        let tree_len = tree.get_tree_len();
        let cur_top_offset = self.top_visible_line.hard_line_info.start_idx_in_global_buf;
        if steps >= tree_len.saturating_sub(cur_top_offset).saturating_add(1) {
            let total_lines = tree.get_line_feed_count() + 1;
            let last_hard = total_lines.saturating_sub(1);
            let start_hard = last_hard.saturating_sub(height);
            let start_offset = tree.get_start_offset_of_a_line(start_hard);
            self.buffer_start_index = start_offset;
            self.top_visible_line = TopVisibleLine {
                pos_into_render_lines: 0,
                hard_line_info: HardLineInfo {
                    start_idx_in_global_buf: start_offset,
                    hard_line_no: start_hard,
                    pos_into_render_lines: 0,
                },
            };
            self.row_number = 0;
            self.refresh_window(tree);
            while self.has_more_hard_lines(tree) {
                let prev_len = self.window_text.len();
                self.request_more_lines(tree);
                if self.window_text.len() == prev_len {
                    break;
                }
            }
            self.process_wrap_until(usize::MAX, tree_len);
            let total_render = self.render_lines.len();
            if total_render > 0 {
                let target_top = total_render.saturating_sub(height);
                let mut hard_line_no = start_hard;
                for line in &self.render_lines[..target_top] {
                    if matches!(
                        line.line_type,
                        LineType::Independent | LineType::End | LineType::Empty
                    ) {
                        hard_line_no += 1;
                    }
                }
                let hard_start_pos = self.snap_to_hard_line_start(target_top);
                let hard_start_buf = tree.get_start_offset_of_a_line(hard_line_no);
                let hard_lines_passed = hard_line_no.saturating_sub(start_hard);
                self.top_visible_line = TopVisibleLine {
                    pos_into_render_lines: target_top,
                    hard_line_info: HardLineInfo {
                        start_idx_in_global_buf: hard_start_buf,
                        hard_line_no,
                        pos_into_render_lines: hard_start_pos,
                    },
                };
                self.no_of_hard_lines_queried = self
                    .no_of_hard_lines_queried
                    .saturating_sub(hard_lines_passed);
                self.row_number = total_render - 1 - target_top;
            }
            self.compute_next_line_col(mode);
            self.compute_index_from_row_and_col();
            return;
        }

        const COMPACT_WINDOW_BYTES: usize = 256 * 1024;
        const MAX_SCAN_BYTES: usize = 4 * 1024 * 1024;
        let start_scan_offset = cur_top_offset;

        for step_idx in 0..steps {
            if self.row_number.saturating_add(1) >= height {
                let pos = self.top_visible_line.pos_into_render_lines;
                if pos.saturating_add(height) < self.render_lines.len() {
                    self.step_top_visible_down_buffered();
                } else if self.has_more_render_lines_available(tree) {
                    self.fill_render_lines_for_viewport(tree);
                    if pos.saturating_add(height) < self.render_lines.len() {
                        self.step_top_visible_down_buffered();
                    } else {
                        break;
                    }
                } else {
                    break;
                }

                if self.window_text.len() > COMPACT_WINDOW_BYTES {
                    let top = self.top_visible_line;
                    if top.pos_into_render_lines > 0
                        && top.pos_into_render_lines == top.hard_line_info.pos_into_render_lines
                    {
                        let offset = top.hard_line_info.start_idx_in_global_buf;
                        self.buffer_start_index = offset;
                        self.top_visible_line = TopVisibleLine {
                            pos_into_render_lines: 0,
                            hard_line_info: HardLineInfo {
                                start_idx_in_global_buf: offset,
                                hard_line_no: top.hard_line_info.hard_line_no,
                                pos_into_render_lines: 0,
                            },
                        };
                        self.refresh_window(tree);
                        if offset.saturating_sub(start_scan_offset) >= MAX_SCAN_BYTES {
                            let rem_steps = steps - step_idx - 1;
                            if rem_steps > 0 {
                                let total_lines = tree.get_line_feed_count() + 1;
                                let max_line = total_lines.saturating_sub(1);
                                let target_hard = top
                                    .hard_line_info
                                    .hard_line_no
                                    .saturating_add(rem_steps)
                                    .min(max_line);
                                let target_offset = tree.get_start_offset_of_a_line(target_hard);
                                self.buffer_start_index = target_offset;
                                self.top_visible_line = TopVisibleLine {
                                    pos_into_render_lines: 0,
                                    hard_line_info: HardLineInfo {
                                        start_idx_in_global_buf: target_offset,
                                        hard_line_no: target_hard,
                                        pos_into_render_lines: 0,
                                    },
                                };
                                self.row_number = 0;
                                self.refresh_window(tree);
                            }
                            break;
                        }
                    }
                }
            } else {
                let remaining = self
                    .render_lines
                    .len()
                    .saturating_sub(self.top_visible_line.pos_into_render_lines);
                let next_row = min(self.row_number + 1, remaining.saturating_sub(1));
                if next_row == self.row_number {
                    break;
                }
                self.row_number = next_row;
            }
        }
        self.compute_next_line_col(mode);
        self.compute_index_from_row_and_col();
    }

    pub fn step_insert_left(&mut self, tree: &PieceTree) {
        if self.cursor.index == 0 {
            return;
        }
        let at_line_start = self.is_at_render_line_start();
        if at_line_start
            && self.row_number == 0
            && self.top_visible_line.pos_into_render_lines == 0
            && self.top_visible_line.hard_line_info.hard_line_no > 0
        {
            let prev_hard = self.top_visible_line.hard_line_info.hard_line_no - 1;
            self.top_visible_line.hard_line_info.hard_line_no = prev_hard;
            self.no_of_hard_lines_queried += 1;
            self.buffer_start_index = tree.get_start_offset_of_a_line(prev_hard);
            self.top_visible_line.hard_line_info.pos_into_render_lines = 0;
            self.top_visible_line.hard_line_info.start_idx_in_global_buf = self.buffer_start_index;
            self.refresh_window(tree);
            let first_info = self
                .render_lines
                .first()
                .map(|line| (line.line_type, line.width));
            if let Some((line_type, width)) = first_info {
                if matches!(line_type, LineType::Independent) {
                    self.line_column = width;
                } else {
                    self.ensure_first_hard_line_wrapped(tree.get_tree_len());
                    if let Some(end_idx) = self
                        .render_lines
                        .iter()
                        .position(|line| matches!(line.line_type, LineType::End))
                    {
                        self.top_visible_line.pos_into_render_lines = end_idx;
                    }
                    let top_pos = self.top_visible_line.pos_into_render_lines;
                    self.line_column = self.render_lines.get(top_pos).map_or(0, |line| line.width);
                }
            }
            self.step_cursor_before_line_ending(tree);
        } else if at_line_start
            && self.row_number == 0
            && self.top_visible_line.pos_into_render_lines > 0
        {
            self.top_visible_line.pos_into_render_lines -= 1;
            let top_pos = self.top_visible_line.pos_into_render_lines;
            let line_info = self
                .render_lines
                .get(top_pos)
                .map(|line| (line.width, line.line_type));
            if let Some((width, line_type)) = line_info {
                self.line_column = width;
                if matches!(line_type, LineType::Independent | LineType::End) {
                    let prev_hard_line = self
                        .top_visible_line
                        .hard_line_info
                        .hard_line_no
                        .saturating_sub(1);
                    self.top_visible_line.hard_line_info.hard_line_no = prev_hard_line;
                    self.no_of_hard_lines_queried += 1;
                    let start_idx = tree.get_start_offset_of_a_line(prev_hard_line);
                    let hard_pos = if matches!(line_type, LineType::End) {
                        self.snap_to_hard_line_start(top_pos)
                    } else {
                        top_pos
                    };
                    self.top_visible_line.hard_line_info.start_idx_in_global_buf = start_idx;
                    self.top_visible_line.hard_line_info.pos_into_render_lines = hard_pos;
                    self.step_cursor_before_line_ending(tree);
                }
            }
        } else if at_line_start && self.row_number > 0 {
            self.row_number -= 1;
            let line_info = self
                .current_render_line()
                .map(|line| (line.width, line.line_type));
            if let Some((width, line_type)) = line_info {
                self.line_column = width;
                if matches!(line_type, LineType::End | LineType::Independent) {
                    self.step_cursor_before_line_ending(tree);
                }
            }
        } else {
            self.move_left(tree);
        }
        self.cursor.col_hint = self.line_column;
        self.compute_new_horizontal_start_line();
    }

    pub fn step_insert_right(&mut self, tree: &PieceTree) {
        if self.cursor.index >= tree.get_tree_len() {
            return;
        }
        if self.is_at_render_line_end() {
            if self.row_number.saturating_add(1) >= self.height {
                if self
                    .top_visible_line
                    .pos_into_render_lines
                    .saturating_add(self.height)
                    >= self.render_lines.len()
                    && self.has_more_render_lines_available(tree)
                {
                    self.fill_render_lines_for_viewport(tree);
                }
                self.advance_viewport_down_for_insert_right(tree);
            } else {
                let next_idx = self
                    .top_visible_line
                    .pos_into_render_lines
                    .saturating_add(self.row_number)
                    .saturating_add(1);
                if next_idx < self.render_lines.len() {
                    let prev_idx = next_idx.saturating_sub(1);
                    self.row_number += 1;
                    self.line_column = 0;
                    if self.render_lines.get(prev_idx).is_some_and(|line| {
                        matches!(line.line_type, LineType::End | LineType::Independent)
                    }) {
                        self.advance_cursor_past_line_ending(tree);
                    }
                } else {
                    return;
                }
            }
        } else {
            self.move_right(tree);
        }

        self.cursor.col_hint = self.line_column;
        self.compute_new_horizontal_start_line();
    }

    fn is_at_render_line_start(&self) -> bool {
        let Some(line) = self.current_render_line() else {
            return true;
        };
        let line_start = self.buffer_start_index.saturating_add(line.start_in_buffer);
        self.cursor.index <= line_start
    }

    fn is_at_render_line_end(&self) -> bool {
        let Some(line) = self.current_render_line() else {
            return true;
        };
        let content_end = self.render_line_content_range(line).end;
        self.cursor.index >= content_end
    }

    fn step_cursor_before_line_ending(&mut self, tree: &PieceTree) {
        let mut idx = self.cursor.index.saturating_sub(1);
        let prev_is_cr = idx
            .checked_sub(1)
            .and_then(|i| tree.get_bytes_starting_at(i).first().copied())
            == Some(b'\r');
        if prev_is_cr {
            idx = idx.saturating_sub(1);
        }
        self.cursor.index = idx;
    }

    fn advance_viewport_down_for_insert_right(&mut self, tree: &PieceTree) {
        let can_scroll = self
            .top_visible_line
            .pos_into_render_lines
            .saturating_add(self.height)
            < self.render_lines.len();
        if !can_scroll {
            return;
        }
        self.line_column = 0;
        self.top_visible_line.pos_into_render_lines += 1;
        let top_pos = self.top_visible_line.pos_into_render_lines;
        let prev_idx = top_pos.saturating_add(self.row_number).saturating_sub(1);
        if self
            .render_lines
            .get(prev_idx)
            .is_some_and(|line| matches!(line.line_type, LineType::End | LineType::Independent))
        {
            self.advance_cursor_past_line_ending(tree);
        }
        if self
            .render_lines
            .get(top_pos)
            .is_some_and(|line| matches!(line.line_type, LineType::Independent | LineType::Start))
        {
            self.top_visible_line.hard_line_info.hard_line_no += 1;
            self.no_of_hard_lines_queried = self.no_of_hard_lines_queried.saturating_sub(1);
            let hard_line_no = self.top_visible_line.hard_line_info.hard_line_no;
            let start_idx = tree.get_start_offset_of_a_line(hard_line_no);
            self.top_visible_line.hard_line_info.start_idx_in_global_buf = start_idx;
            self.top_visible_line.hard_line_info.pos_into_render_lines = top_pos;
        }
    }

    fn advance_cursor_past_line_ending(&mut self, tree: &PieceTree) {
        let tree_len = tree.get_tree_len();
        if self.cursor.index >= tree_len {
            return;
        }
        let local_index = self.cursor.index.saturating_sub(self.buffer_start_index);
        let bytes = self.window_text.as_bytes();
        let step = if bytes
            .get(local_index..)
            .is_some_and(|s| s.starts_with(b"\r\n"))
        {
            2
        } else {
            1
        };
        self.cursor.index = self.cursor.index.saturating_add(step).min(tree_len);
    }

    pub(super) fn step_top_visible_up_buffered(&mut self) {
        let cur_top = self.top_visible_line.pos_into_render_lines;
        if cur_top == 0 {
            return;
        }
        let new_top = cur_top - 1;
        let Some(&line) = self.render_lines.get(new_top) else {
            return;
        };
        self.top_visible_line.pos_into_render_lines = new_top;
        if matches!(line.line_type, LineType::Independent | LineType::End) {
            let hard_start_pos = if matches!(line.line_type, LineType::End) {
                self.snap_to_hard_line_start(new_top)
            } else {
                new_top
            };
            let hard_start_offset = self
                .render_lines
                .get(hard_start_pos)
                .map_or(0, |l| l.start_in_buffer);
            self.top_visible_line.hard_line_info.hard_line_no = self
                .top_visible_line
                .hard_line_info
                .hard_line_no
                .saturating_sub(1);
            self.no_of_hard_lines_queried = self.no_of_hard_lines_queried.saturating_add(1);
            self.top_visible_line.hard_line_info.pos_into_render_lines = hard_start_pos;
            self.top_visible_line.hard_line_info.start_idx_in_global_buf =
                self.buffer_start_index.saturating_add(hard_start_offset);
        }
    }

    pub(super) fn step_top_visible_down_buffered(&mut self) {
        let next_top = self
            .top_visible_line
            .pos_into_render_lines
            .saturating_add(1);
        let Some(&line) = self.render_lines.get(next_top) else {
            return;
        };
        self.top_visible_line.pos_into_render_lines = next_top;
        if matches!(
            line.line_type,
            LineType::Independent | LineType::Start | LineType::Empty
        ) {
            self.top_visible_line.hard_line_info.hard_line_no = self
                .top_visible_line
                .hard_line_info
                .hard_line_no
                .saturating_add(1);
            self.no_of_hard_lines_queried = self.no_of_hard_lines_queried.saturating_sub(1);
            self.top_visible_line.hard_line_info.start_idx_in_global_buf =
                self.buffer_start_index.saturating_add(line.start_in_buffer);
            self.top_visible_line.hard_line_info.pos_into_render_lines = next_top;
        }
    }

    pub fn compute_next_line_col(&mut self, mode: CursorMode) {
        let previous_line_column = self.line_column;
        let Some(line_width) = self.current_render_line().map(|line| line.width) else {
            return;
        };
        let max_col = if mode == CursorMode::Insert {
            line_width
        } else {
            line_width.saturating_sub(1)
        };
        self.line_column = min(self.cursor.col_hint, max_col);
        if self.line_column != previous_line_column {
            self.start_of_line = self
                .line_column
                .saturating_sub(self.width.saturating_sub(1));
        }
        self.column_number = self
            .line_column
            .saturating_sub(self.start_of_line)
            .min(self.width.saturating_sub(1));
    }

    pub fn compute_index_from_row_and_col(&mut self) {
        if self.render_lines.is_empty() {
            return;
        }
        let last_pos = self.render_lines.len() - 1;
        let current_pos_into_lines =
            (self.top_visible_line.pos_into_render_lines + self.row_number).min(last_pos);
        let i = self
            .top_visible_line
            .hard_line_info
            .pos_into_render_lines
            .min(current_pos_into_lines);
        let mut sum: usize = self
            .render_lines
            .get(i..current_pos_into_lines)
            .map_or(0, |slice| slice.iter().map(|line| line.length).sum());
        let Some(&current_line) = self.render_lines.get(current_pos_into_lines) else {
            return;
        };
        let content = slice_render_line_content(&self.window_text, current_line);
        let (before_cursor, before_cursor_width) = fast_unicode_truncate(content, self.line_column);
        sum += before_cursor.len();
        let suffix_width = current_line.width.saturating_sub(self.start_of_line);
        if suffix_width > 0 {
            let (_, suffix_width_truncated) = fast_unicode_truncate_start(content, suffix_width);
            if suffix_width_truncated < suffix_width {
                self.column_number = self
                    .column_number
                    .saturating_sub(suffix_width - suffix_width_truncated);
            }
        }
        self.line_column = before_cursor_width;
        self.cursor.index = sum + self.top_visible_line.hard_line_info.start_idx_in_global_buf;
    }

    fn ensure_render_lines_non_empty(&mut self, tree: &PieceTree) -> bool {
        if self.render_lines.is_empty() {
            self.refresh_window(tree);
            if self.render_lines.is_empty() {
                self.row_number = 0;
                self.line_column = 0;
                self.cursor.col_hint = 0;
                return false;
            }
        }
        true
    }

    pub(super) fn ensure_wrap_covers_cursor(&mut self, text_len: usize) {
        if self.wrap && self.cursor.index >= self.buffer_start_index {
            let relative_offset = self.cursor.index - self.buffer_start_index;
            self.ensure_wrap_covers_offset(relative_offset, text_len);
        }
    }

    /// Scans forward from `start_pos` to place the cursor row/column and
    /// scrolls the viewport down if the cursor overflows the visible height.
    fn finish_position_from_index(&mut self, tree: &PieceTree, start_pos: usize) {
        let Some(last_pos) = self.render_lines.len().checked_sub(1) else {
            return;
        };
        let start_pos = start_pos.min(last_pos);
        let local_index = self
            .cursor
            .index
            .saturating_sub(self.top_visible_line.hard_line_info.start_idx_in_global_buf);
        let mut sum = 0;
        let mut current_position = 0;
        let mut hard_lines_passed = 0;
        for (pos, line) in self.render_lines.iter().enumerate().skip(start_pos) {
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
        let Some(&current_line) = self.render_lines.get(curr_pos_into_lines) else {
            return;
        };
        if curr_pos_into_lines < self.top_visible_line.pos_into_render_lines {
            self.top_visible_line.pos_into_render_lines = curr_pos_into_lines;
        }
        self.row_number = curr_pos_into_lines - self.top_visible_line.pos_into_render_lines;
        let offset_in_line = local_index.saturating_sub(sum);
        self.line_column = line_column_at_offset(&self.window_text, current_line, offset_in_line);

        if self.row_number >= self.height {
            let overflow_rows = self.row_number;
            let new_top = self
                .top_visible_line
                .pos_into_render_lines
                .saturating_add(overflow_rows);
            let new_hard_line_no = self
                .top_visible_line
                .hard_line_info
                .hard_line_no
                .saturating_add(hard_lines_passed);
            let new_start_idx = tree.get_start_offset_of_a_line(new_hard_line_no);
            let snapped_pos = self.snap_to_hard_line_start(new_top);
            self.top_visible_line.pos_into_render_lines = new_top;
            self.top_visible_line.hard_line_info.hard_line_no = new_hard_line_no;
            self.no_of_hard_lines_queried = self
                .no_of_hard_lines_queried
                .saturating_sub(hard_lines_passed);
            self.top_visible_line.hard_line_info.start_idx_in_global_buf = new_start_idx;
            self.top_visible_line.hard_line_info.pos_into_render_lines = snapped_pos;
            self.row_number = 0;
            self.fill_render_lines_for_viewport(tree);
        }
        self.cursor.col_hint = self.line_column;
    }

    pub fn compute_position_from_index_due_to_insertion(&mut self, tree: &PieceTree) {
        if !self.ensure_render_lines_non_empty(tree) {
            return;
        }
        if self.cursor.index < self.top_visible_line.hard_line_info.start_idx_in_global_buf
            && self.cursor.index >= self.buffer_start_index
        {
            self.compute_position_from_index_due_to_deletion(tree);
            return;
        }
        self.ensure_wrap_covers_cursor(tree.get_tree_len());
        let start_pos = self.top_visible_line.hard_line_info.pos_into_render_lines;
        self.finish_position_from_index(tree, start_pos);
    }

    pub fn compute_position_from_index_due_to_deletion(&mut self, tree: &PieceTree) {
        if !self.ensure_render_lines_non_empty(tree) {
            return;
        }
        self.ensure_wrap_covers_cursor(tree.get_tree_len());
        let Some(last_pos) = self.render_lines.len().checked_sub(1) else {
            return;
        };
        let mut i = self
            .top_visible_line
            .hard_line_info
            .pos_into_render_lines
            .min(last_pos);
        if self.cursor.index < self.top_visible_line.hard_line_info.start_idx_in_global_buf && i > 0
        {
            let mut hard_lines_passed = 0;
            let mut back_offset = self.top_visible_line.hard_line_info.start_idx_in_global_buf;
            if let Some(line) = self.render_lines.get(i) {
                match line.line_type {
                    LineType::Independent | LineType::Start | LineType::Empty => {
                        hard_lines_passed += 1;
                    }
                    LineType::Between | LineType::End => {}
                }
            }
            while i > 0 {
                i -= 1;
                let Some(line) = self.render_lines.get(i) else {
                    break;
                };
                back_offset = back_offset.saturating_sub(line.length);
                if back_offset <= self.cursor.index {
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
            let old_hard_line_no = self.top_visible_line.hard_line_info.hard_line_no;
            let new_hard_line_no = old_hard_line_no.saturating_sub(hard_lines_passed);
            let decremented = old_hard_line_no - new_hard_line_no;
            let new_start_idx = tree.get_start_offset_of_a_line(new_hard_line_no);
            self.top_visible_line.hard_line_info.hard_line_no = new_hard_line_no;
            self.no_of_hard_lines_queried += decremented;
            self.top_visible_line.hard_line_info.pos_into_render_lines = i;
            self.top_visible_line.hard_line_info.start_idx_in_global_buf = new_start_idx;
        }
        self.finish_position_from_index(tree, i);
    }

    pub fn compute_new_horizontal_start_line(&mut self) {
        let max_visible_col = self.width.saturating_sub(1);
        if self.wrap {
            self.column_number = self.line_column.min(max_visible_col);
            return;
        }
        let end_of_line = self.start_of_line.saturating_add(max_visible_col);
        if self.line_column < self.start_of_line {
            self.start_of_line = self.line_column;
        } else if self.line_column > end_of_line {
            self.start_of_line = self.line_column.saturating_sub(max_visible_col);
        }
        self.column_number = self.line_column.saturating_sub(self.start_of_line);
        if let Some(&line) = self
            .render_lines
            .len()
            .checked_sub(1)
            .and_then(|last_pos| {
                let pos = self
                    .top_visible_line
                    .pos_into_render_lines
                    .saturating_add(self.row_number)
                    .min(last_pos);
                self.render_lines.get(pos)
            })
            .filter(|line| line.width > self.start_of_line)
        {
            let suffix_width = line.width - self.start_of_line;
            let content = slice_render_line_content(&self.window_text, line);
            let (_, suffix_width_truncated) = fast_unicode_truncate_start(content, suffix_width);
            if suffix_width_truncated < suffix_width {
                self.column_number = self
                    .column_number
                    .saturating_sub(suffix_width - suffix_width_truncated);
            }
        }
        self.column_number = self.column_number.min(max_visible_col);
    }
}
