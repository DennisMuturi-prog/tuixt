use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

use crate::{
    piece_tree::PieceTree,
    text::{TextSource, fast_str_width},
};

use super::{Cursor, visual_selection_range};

mod motion;
mod wrap;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineType {
    Independent,
    Start,
    Between,
    End,
    Empty,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextEditorLine {
    pub start_in_buffer: usize,
    pub length: usize,
    pub line_type: LineType,
    pub width: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WrapPendingLine {
    pub content_end: usize,
    pub ending_len: usize,
}

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub struct TopVisibleLine {
    pub pos_into_render_lines: usize,
    pub hard_line_info: HardLineInfo,
}

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub struct HardLineInfo {
    pub start_idx_in_global_buf: usize,
    pub hard_line_no: usize,
    pub pos_into_render_lines: usize,
}

/// Editing mode behavior relevant to viewport cursor placement and movement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorMode {
    Normal,
    Visual,
    Insert,
}

/// Windowed render-line viewport and cursor state for the document editor.
///
/// The viewport keeps only the visible window of hard lines and wrapped render
/// lines so very large files can be laid out lazily. All layout, wrapping,
/// cursor, and scroll invariants are maintained internally.
#[derive(Debug, PartialEq, Eq)]
pub struct Viewport {
    cursor: Cursor,
    width: usize,
    height: usize,
    wrap: bool,
    visual_anchor: Option<usize>,
    window_text: String,
    render_lines: Vec<TextEditorLine>,
    top_visible_line: TopVisibleLine,
    buffer_start_index: usize,
    no_of_hard_lines_queried: usize,
    wrap_next_offset: usize,
    wrap_pending_line: Option<WrapPendingLine>,
    row_number: usize,
    line_column: usize,
    column_number: usize,
    start_of_line: usize,
}

impl Default for Viewport {
    fn default() -> Self {
        Self::new(40, 10, true)
    }
}

#[inline]
pub(super) fn slice_render_line_content(window_text: &str, line: TextEditorLine) -> &str {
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
    let content = slice_render_line_content(window_text, line);
    if content.is_empty() {
        return 0;
    }
    let clamped = content.floor_char_boundary(offset_in_line.min(content.len()));
    fast_str_width(&content[..clamped])
}

fn clamped_top_line(
    top_line_old: usize,
    window_height: usize,
    cursor_line_new: usize,
    scroll_off: usize,
) -> usize {
    let min_top = cursor_line_new
        .saturating_add(1)
        .saturating_add(scroll_off)
        .saturating_sub(window_height);
    let max_top = cursor_line_new.saturating_sub(scroll_off);
    top_line_old.min(max_top).max(min_top)
}

impl Viewport {
    #[must_use]
    pub fn new(width: usize, height: usize, wrap: bool) -> Self {
        let width = width.max(1);
        let height = height.max(1);
        let window_text = String::with_capacity(height.saturating_mul(width).min(64 * 1024));
        Self {
            cursor: Cursor::default(),
            width,
            height,
            wrap,
            visual_anchor: None,
            window_text,
            render_lines: Vec::with_capacity(height.saturating_add(2)),
            top_visible_line: TopVisibleLine::default(),
            buffer_start_index: 0,
            no_of_hard_lines_queried: 0,
            wrap_next_offset: 0,
            wrap_pending_line: None,
            row_number: 0,
            line_column: 0,
            column_number: 0,
            start_of_line: 0,
        }
    }

    // ── Pure getters ──────────────────────────────────────────────────────────

    #[inline]
    #[must_use]
    pub const fn cursor_index(&self) -> usize {
        self.cursor.index
    }

    #[inline]
    #[must_use]
    pub const fn col_hint(&self) -> usize {
        self.cursor.col_hint
    }

    #[inline]
    #[must_use]
    pub const fn width(&self) -> usize {
        self.width
    }

    #[inline]
    #[must_use]
    pub const fn height(&self) -> usize {
        self.height
    }

    #[inline]
    #[must_use]
    pub const fn wrap(&self) -> bool {
        self.wrap
    }

    #[inline]
    #[must_use]
    pub const fn visual_anchor(&self) -> Option<usize> {
        self.visual_anchor
    }

    #[inline]
    #[must_use]
    pub const fn row_number(&self) -> usize {
        self.row_number
    }

    #[inline]
    #[must_use]
    pub const fn line_column(&self) -> usize {
        self.line_column
    }

    #[inline]
    #[must_use]
    pub const fn column_number(&self) -> usize {
        self.column_number
    }

    #[inline]
    #[must_use]
    pub const fn start_of_line(&self) -> usize {
        self.start_of_line
    }

    #[inline]
    #[must_use]
    pub const fn top_visible_line(&self) -> TopVisibleLine {
        self.top_visible_line
    }

    #[inline]
    #[must_use]
    pub const fn buffer_start_index(&self) -> usize {
        self.buffer_start_index
    }

    #[inline]
    #[must_use]
    pub const fn no_of_hard_lines_queried(&self) -> usize {
        self.no_of_hard_lines_queried
    }

    #[inline]
    #[must_use]
    pub fn window_text(&self) -> &str {
        &self.window_text
    }

    #[inline]
    #[must_use]
    pub fn render_lines(&self) -> &[TextEditorLine] {
        &self.render_lines
    }

    #[must_use]
    pub fn visible_start_byte(&self) -> usize {
        let bytes_before_visible: usize = self
            .render_lines
            .iter()
            .skip(self.top_visible_line.hard_line_info.pos_into_render_lines)
            .take(
                self.top_visible_line
                    .pos_into_render_lines
                    .saturating_sub(self.top_visible_line.hard_line_info.pos_into_render_lines),
            )
            .map(|line| line.length)
            .sum();
        self.top_visible_line
            .hard_line_info
            .start_idx_in_global_buf
            .saturating_add(bytes_before_visible)
    }

    #[inline]
    #[must_use]
    pub fn visible_end_byte(&self) -> usize {
        self.buffer_start_index
            .saturating_add(self.window_text.len())
    }

    #[must_use]
    pub fn query_range(&self, start: usize, text_len: usize) -> Range<usize> {
        let start = start.min(text_len);
        let mut end = start;
        for line in self
            .render_lines
            .iter()
            .skip(self.top_visible_line.pos_into_render_lines)
            .take(self.height)
        {
            if end >= text_len {
                break;
            }
            end = end.saturating_add(line.length).min(text_len);
        }
        start..end
    }

    #[must_use]
    pub fn current_render_line(&self) -> Option<&TextEditorLine> {
        self.render_lines.get(
            self.top_visible_line
                .pos_into_render_lines
                .saturating_add(self.row_number),
        )
    }

    #[must_use]
    pub fn current_hard_line(&self) -> usize {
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
        self.top_visible_line
            .hard_line_info
            .hard_line_no
            .saturating_add(no_of_hard_lines_passed)
    }

    #[must_use]
    pub fn snap_to_hard_line_start(&self, i: usize) -> usize {
        if self.render_lines.is_empty() {
            return 0;
        }
        let mut i = i.min(self.render_lines.len() - 1);
        while i > 0 {
            match self.render_lines[i].line_type {
                LineType::Independent | LineType::Start | LineType::Empty => break,
                LineType::Between | LineType::End => i -= 1,
            }
        }
        i
    }

    #[must_use]
    pub fn has_more_hard_lines(&self, text: &dyn TextSource) -> bool {
        let total_lines = text.line_count();
        self.top_visible_line
            .hard_line_info
            .hard_line_no
            .saturating_add(self.no_of_hard_lines_queried)
            < total_lines
            && self
                .buffer_start_index
                .saturating_add(self.window_text.len())
                < text.len()
    }

    #[inline]
    #[must_use]
    pub fn has_pending_wrap_content(&self) -> bool {
        self.wrap
            && (self.wrap_pending_line.is_some() || self.wrap_next_offset < self.window_text.len())
    }

    #[must_use]
    pub fn has_more_render_lines_available(&self, text: &dyn TextSource) -> bool {
        self.has_pending_wrap_content() || self.has_more_hard_lines(text)
    }

    #[must_use]
    pub fn render_line_content(&self, line: TextEditorLine) -> &str {
        slice_render_line_content(&self.window_text, line)
    }

    #[must_use]
    pub fn render_line_content_range(&self, line: &TextEditorLine) -> Range<usize> {
        let start = self.buffer_start_index.saturating_add(line.start_in_buffer);
        let content_len = self.render_line_content(*line).len();
        start..start.saturating_add(content_len)
    }

    #[must_use]
    pub fn selection_range(&self, text: &dyn TextSource, mode: CursorMode) -> Option<Range<usize>> {
        if mode != CursorMode::Visual {
            return None;
        }
        let anchor = self.visual_anchor?;
        visual_selection_range(text, anchor, self.cursor.index)
    }

    // ── Simple setters ────────────────────────────────────────────────────────

    pub fn set_cursor_index(&mut self, index: usize) {
        self.cursor.index = index;
    }

    pub fn set_col_hint(&mut self, col_hint: usize) {
        self.cursor.col_hint = col_hint;
    }

    pub fn set_visual_anchor(&mut self, anchor: Option<usize>) {
        self.visual_anchor = anchor;
    }

    pub fn clear_visual_anchor(&mut self) {
        self.visual_anchor = None;
    }

    pub fn set_wrap(&mut self, wrap: bool) {
        self.wrap = wrap;
    }

    // ── Windowing, resize, and post-edit resync ───────────────────────────────

    pub fn resize(&mut self, tree: &PieceTree, width: usize, height: usize) {
        let width = width.max(1);
        let height = height.max(1);
        let width_changed = self.width != width;
        let height_changed = self.height != height;

        self.width = width;
        self.height = height;

        if self.render_lines.is_empty() && !(width_changed && self.wrap) {
            self.refresh_window(tree);
        }

        if width_changed && self.wrap {
            let top_hard_line = self.top_visible_line.hard_line_info.hard_line_no;
            self.reanchor_to_line(tree, top_hard_line);
            self.compute_position_from_index_due_to_insertion(tree);
        } else if height_changed && self.row_number >= self.height {
            self.compute_position_from_index_due_to_insertion(tree);
        }

        if width_changed {
            self.compute_new_horizontal_start_line();
        }

        self.fill_viewport_height(tree);
    }

    pub fn refresh_window(&mut self, text: &dyn TextSource) {
        self.window_text.clear();
        text.copy_lines(
            self.top_visible_line.hard_line_info.hard_line_no,
            self.height,
            &mut self.window_text,
        );
        self.render_lines.clear();
        self.no_of_hard_lines_queried = 0;
        if self.wrap {
            self.compute_line_starts_with_wrap_for_height(text);
        } else {
            self.compute_line_starts_with_no_wrap(text);
        }
    }

    pub fn refresh_to_append(&mut self, text: &dyn TextSource, new_hard_lines_created: usize) {
        let raw_keep_len = self
            .top_visible_line
            .hard_line_info
            .start_idx_in_global_buf
            .saturating_sub(self.buffer_start_index)
            .min(self.window_text.len());
        let keep_len = self.window_text.floor_char_boundary(raw_keep_len);
        self.window_text.truncate(keep_len);
        let buffer_before_append_len = self.window_text.len();
        text.copy_lines(
            self.top_visible_line.hard_line_info.hard_line_no,
            self.height.saturating_add(new_hard_lines_created),
            &mut self.window_text,
        );
        let truncate_render = self.top_visible_line.hard_line_info.pos_into_render_lines;
        self.render_lines.truncate(truncate_render);
        self.no_of_hard_lines_queried = 0;
        if self.wrap {
            let added_hard_lines = self.window_text[buffer_before_append_len..].lines().count();
            self.no_of_hard_lines_queried = added_hard_lines;
            self.wrap_next_offset = buffer_before_append_len;
            self.wrap_pending_line = None;
            let target = self
                .top_visible_line
                .pos_into_render_lines
                .saturating_add(self.height)
                .saturating_add(new_hard_lines_created)
                .saturating_add(1);
            self.process_wrap_until(target, text.len());
            if self.cursor.index >= self.buffer_start_index {
                self.ensure_wrap_covers_offset(
                    self.cursor.index - self.buffer_start_index,
                    text.len(),
                );
            }
            if self.render_lines.is_empty() {
                self.render_lines.push(TextEditorLine {
                    start_in_buffer: self.window_text.len(),
                    length: 0,
                    line_type: LineType::Empty,
                    width: 0,
                });
            }
        } else {
            self.compute_extra_line_starts_with_no_wrap(text, buffer_before_append_len);
        }
    }

    /// Re-anchors the viewport top to `top_hard_line` (clamped to valid lines),
    /// refreshes the window, loads additional hard lines if the cursor is at or
    /// past the loaded window end, and ensures wrapping covers the cursor.
    pub fn reanchor_to_line(&mut self, tree: &PieceTree, top_hard_line: usize) {
        let total_lines = tree.get_line_feed_count() + 1;
        let clamped_top = top_hard_line.min(total_lines.saturating_sub(1));
        let start_offset = tree.get_start_offset_of_a_line(clamped_top);
        self.buffer_start_index = start_offset;
        self.top_visible_line = TopVisibleLine {
            pos_into_render_lines: 0,
            hard_line_info: HardLineInfo {
                start_idx_in_global_buf: start_offset,
                hard_line_no: clamped_top,
                pos_into_render_lines: 0,
            },
        };
        self.refresh_window(tree);
        while self.cursor.index
            >= self
                .buffer_start_index
                .saturating_add(self.window_text.len())
            && self.has_more_hard_lines(tree)
        {
            let prev_len = self.window_text.len();
            self.request_more_lines(tree);
            if self.window_text.len() == prev_len {
                break;
            }
        }
        self.ensure_wrap_covers_cursor(tree.get_tree_len());
    }

    pub fn reanchor_preserving_top(
        &mut self,
        tree: &PieceTree,
        orig_top_line: usize,
        cursor_line: usize,
        cursor_index: usize,
    ) {
        let total_lines = tree.get_line_feed_count() + 1;
        let clamped_top = orig_top_line.min(total_lines.saturating_sub(1));
        let new_top_line = clamped_top_line(clamped_top, self.height, cursor_line, 0);
        self.cursor.index = cursor_index;
        self.reanchor_to_line(tree, new_top_line);
        self.compute_position_from_index_due_to_insertion(tree);
        self.compute_new_horizontal_start_line();
    }

    /// Extends loaded/wrapped render lines until the viewport height is filled
    /// or no more render lines are available.
    pub fn fill_viewport_height(&mut self, text: &dyn TextSource) {
        while self
            .render_lines
            .len()
            .saturating_sub(self.top_visible_line.pos_into_render_lines)
            < self.height
            && self.has_more_render_lines_available(text)
        {
            let prev_buffer_len = self.window_text.len();
            let prev_render_len = self.render_lines.len();
            self.fill_render_lines_for_viewport(text);
            if self.window_text.len() == prev_buffer_len
                && self.render_lines.len() == prev_render_len
            {
                break;
            }
        }
    }

    pub fn fill_render_lines_for_viewport(&mut self, text: &dyn TextSource) {
        let target = self
            .top_visible_line
            .pos_into_render_lines
            .saturating_add(self.height)
            .saturating_add(1);
        if self.wrap {
            if self.has_pending_wrap_content() && self.render_lines.len() < target {
                self.process_wrap_until(target, text.len());
            }
            while self.render_lines.len() < target && self.has_more_hard_lines(text) {
                let prev_buffer_len = self.window_text.len();
                let prev_render_len = self.render_lines.len();
                self.request_more_lines(text);
                if self.window_text.len() == prev_buffer_len
                    && self.render_lines.len() == prev_render_len
                {
                    break;
                }
            }
        } else {
            while self.render_lines.len() < target && self.has_more_hard_lines(text) {
                let prev_buffer_len = self.window_text.len();
                self.request_more_lines(text);
                if self.window_text.len() == prev_buffer_len {
                    break;
                }
            }
        }
    }

    pub fn request_more_lines(&mut self, text: &dyn TextSource) {
        let previous_buffer_len = self.window_text.len();
        text.copy_lines(
            self.top_visible_line
                .hard_line_info
                .hard_line_no
                .saturating_add(self.no_of_hard_lines_queried),
            self.height,
            &mut self.window_text,
        );
        if self.wrap {
            if self.window_text.len() == previous_buffer_len {
                return;
            }
            let added_hard_lines = self.window_text[previous_buffer_len..].lines().count();
            self.no_of_hard_lines_queried = self
                .no_of_hard_lines_queried
                .saturating_add(added_hard_lines);
            if self.wrap_pending_line.is_none() && self.wrap_next_offset > previous_buffer_len {
                self.wrap_next_offset = previous_buffer_len;
            }
            let target = self
                .top_visible_line
                .pos_into_render_lines
                .saturating_add(self.height)
                .saturating_add(1);
            self.process_wrap_until(target, text.len());
        } else {
            self.compute_extra_line_starts_with_no_wrap(text, previous_buffer_len);
        }
    }

    pub fn ensure_wrap_covers_offset(&mut self, relative_offset: usize, text_len: usize) {
        while self.has_pending_wrap_content() {
            let covered = relative_offset < self.window_text.len()
                && self.render_lines.last().is_some_and(|line| {
                    line.start_in_buffer.saturating_add(line.length) > relative_offset
                });
            if covered {
                break;
            }
            let prev_len = self.render_lines.len();
            let step = self.height.max(1);
            self.process_wrap_until(prev_len.saturating_add(step), text_len);
            if self.render_lines.len() == prev_len {
                break;
            }
        }
    }

    pub fn sync_after_insertion(
        &mut self,
        tree: &PieceTree,
        cursor_offset: usize,
        new_hard_lines_added: usize,
    ) {
        self.cursor.index = cursor_offset;
        self.refresh_to_append(tree, new_hard_lines_added);
        self.compute_position_from_index_due_to_insertion(tree);
        self.compute_new_horizontal_start_line();
    }

    pub fn sync_after_deletion(
        &mut self,
        tree: &PieceTree,
        cursor_offset: usize,
        removed_lines_count: usize,
    ) {
        self.cursor.index = cursor_offset;
        if self.cursor.index >= self.buffer_start_index {
            if self.cursor.index >= self.top_visible_line.hard_line_info.start_idx_in_global_buf {
                self.refresh_to_append(tree, 0);
                self.compute_position_from_index_due_to_deletion(tree);
            } else {
                let (new_top_line, _) = tree.get_line_and_offset_at(self.cursor.index);
                self.reanchor_to_line(tree, new_top_line);
                self.compute_position_from_index_due_to_insertion(tree);
            }
        } else {
            let cursor_line = self.current_hard_line().saturating_sub(removed_lines_count);
            let total_lines = tree.get_line_feed_count() + 1;
            let mut new_top_line = clamped_top_line(
                self.top_visible_line.hard_line_info.hard_line_no,
                self.height,
                cursor_line,
                0,
            )
            .min(total_lines.saturating_sub(1));
            while new_top_line > 0
                && tree.get_start_offset_of_a_line(new_top_line) > self.cursor.index
            {
                new_top_line -= 1;
            }
            self.reanchor_to_line(tree, new_top_line);
            self.compute_position_from_index_due_to_insertion(tree);
        }
        self.compute_new_horizontal_start_line();
    }

    pub fn restore_top_and_cursor(
        &mut self,
        tree: &PieceTree,
        saved_top: TopVisibleLine,
        saved_index: usize,
    ) {
        let tree_len = tree.get_tree_len();
        let cursor_index = saved_index.min(tree_len);
        let total_lines = tree.get_line_feed_count() + 1;
        let mut hard_line_no = saved_top
            .hard_line_info
            .hard_line_no
            .min(total_lines.saturating_sub(1));
        let start_idx = tree.get_start_offset_of_a_line(hard_line_no);
        if cursor_index < start_idx {
            let (cursor_line, _) = tree.get_line_and_offset_at(cursor_index);
            hard_line_no = cursor_line;
        }
        self.cursor.index = cursor_index;
        self.reanchor_to_line(tree, hard_line_no);
        self.compute_position_from_index_due_to_insertion(tree);
        self.compute_new_horizontal_start_line();
    }

    // ── Grapheme metrics & normal-mode clamping ───────────────────────────────

    fn line_parts(&self, tree: &PieceTree) -> (usize, String, usize) {
        let line_no = self.current_hard_line();
        let line_start = tree.get_start_offset_of_a_line(line_no);
        let mut line_text = String::new();
        tree.get_line_text(line_no, &mut line_text);
        let raw_rel = self
            .cursor
            .index
            .saturating_sub(line_start)
            .min(line_text.len());
        let rel = line_text.floor_char_boundary(raw_rel);
        (line_start, line_text, rel)
    }

    #[must_use]
    pub fn grapheme_before_cursor_metrics(&self, tree: &PieceTree) -> Option<(usize, usize)> {
        let cursor = self.cursor.index;
        if cursor == 0 {
            return None;
        }
        // Fast path directly on `window_text` without allocating a line String.
        let buf_start = self.buffer_start_index;
        if cursor > buf_start && cursor <= buf_start.saturating_add(self.window_text.len()) {
            let rel = cursor - buf_start;
            let bytes = self.window_text.as_bytes();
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
        let (_, line_text, rel) = self.line_parts(tree);
        if rel == 0 {
            // Cursor is at the beginning of a line: the preceding grapheme is
            // a newline (including CRLF when present).
            if cursor >= 2
                && tree.get_bytes_starting_at(cursor - 1).starts_with(b"\n")
                && tree.get_bytes_starting_at(cursor - 2).starts_with(b"\r")
            {
                return Some((2, 0));
            }
            return Some((1, 0));
        }
        let rel = line_text.floor_char_boundary(rel.min(line_text.len()));
        let before = &line_text[..rel];
        let grapheme = before.graphemes(true).next_back()?;
        Some((grapheme.len(), fast_str_width(grapheme)))
    }

    #[must_use]
    pub fn grapheme_at_cursor_metrics(&self, tree: &PieceTree) -> Option<(usize, usize)> {
        let cursor = self.cursor.index;
        let buf_start = self.buffer_start_index;
        if cursor >= buf_start && cursor < buf_start.saturating_add(self.window_text.len()) {
            let rel = cursor - buf_start;
            let bytes = self.window_text.as_bytes();
            let cur = bytes[rel];
            if (0x20..=0x7e).contains(&cur) && (rel + 1 >= bytes.len() || bytes[rel + 1] < 0x80) {
                return Some((1, 1));
            }
        }
        let (_, line_text, rel) = self.line_parts(tree);
        let rel = line_text.floor_char_boundary(rel.min(line_text.len()));
        let after = &line_text[rel..];
        let grapheme = after.graphemes(true).next()?;
        Some((grapheme.len(), fast_str_width(grapheme)))
    }

    pub fn clamp_normal_cursor(&mut self, tree: &PieceTree) {
        let before = self.cursor.index;
        let len = tree.get_tree_len();
        if len == 0 {
            self.cursor.index = 0;
        } else {
            let (line_no, line_start) = tree.get_line_and_offset_at(self.cursor.index.min(len));
            let mut line_text = String::new();
            tree.get_line_text(line_no, &mut line_text);
            let content = line_text.trim_end_matches(['\r', '\n']);
            let line_end = line_start + content.len();
            if self.cursor.index > line_end
                || (self.cursor.index >= line_end && !content.is_empty())
            {
                self.cursor.index = content
                    .graphemes(true)
                    .next_back()
                    .map(|g| line_end - g.len())
                    .unwrap_or(line_start)
                    .max(line_start);
            }
        }
        if self.cursor.index != before {
            self.compute_position_from_index_due_to_insertion(tree);
            self.compute_new_horizontal_start_line();
        }
    }

    // ── Minimal test-only hooks for simulating shrink-lag / corrupted state ───

    #[cfg(test)]
    pub(crate) fn set_row_column_for_test(&mut self, row_number: usize, column_number: usize) {
        self.row_number = row_number;
        self.column_number = column_number;
    }

    #[cfg(test)]
    pub(crate) fn set_start_of_line_for_test(&mut self, start_of_line: usize) {
        self.start_of_line = start_of_line;
    }

    #[cfg(test)]
    pub(crate) fn set_line_column_for_test(&mut self, line_column: usize) {
        self.line_column = line_column;
    }

    #[cfg(test)]
    pub(crate) fn set_top_pos_for_test(&mut self, pos_into_render_lines: usize) {
        self.top_visible_line.pos_into_render_lines = pos_into_render_lines;
    }

    #[cfg(test)]
    pub(crate) fn set_hard_line_pos_for_test(&mut self, pos_into_render_lines: usize) {
        self.top_visible_line.hard_line_info.pos_into_render_lines = pos_into_render_lines;
    }
}
