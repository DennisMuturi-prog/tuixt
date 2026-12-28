use std::{cmp::min, ops::Range};

use unicode_segmentation::UnicodeSegmentation;

pub use crate::text::SearchDirection;
use crate::text::{TextSource, fast_str_width};

pub mod keymap;
pub mod layout;
pub mod motion;
pub mod viewport;

pub use keymap::{NormalAction, NormalKeyParser, SearchInput, SearchInputOutcome};
pub use layout::{LineLayout, RenderLine, RenderLineKind};
pub use motion::Motion;
pub use viewport::{
    CursorMode, HardLineInfo, LineType, TextEditorLine, TopVisibleLine, Viewport, WrapPendingLine,
};

/// Interaction mode for a [`BufferView`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    /// Standard cursor navigation mode.
    Normal,
    /// Character-wise selection anchored at the given UTF-8 byte offset.
    Visual {
        /// Starting byte offset of the visual selection.
        anchor: usize,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cursor {
    /// UTF-8 byte offset in the buffer.
    pub index: usize,
    /// Desired display column for vertical movement.
    pub col_hint: usize,
}

/// Cursor + viewport state for a buffer view. This is independent of file,
/// LSP and editing concerns so any text source can use it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BufferView {
    pub cursor: Cursor,
    pub top_line: usize,
    pub left_col: usize,
    pub width: usize,
    pub height: usize,
    pub wrap: bool,
    pub mode: ViewMode,
}

impl Default for BufferView {
    fn default() -> Self {
        Self::new(40, 10, true)
    }
}

impl BufferView {
    #[must_use]
    pub fn new(width: usize, height: usize, wrap: bool) -> Self {
        Self {
            cursor: Cursor::default(),
            top_line: 0,
            left_col: 0,
            width: width.max(1),
            height: height.max(1),
            wrap,
            mode: ViewMode::Normal,
        }
    }

    pub fn resize(&mut self, width: usize, height: usize) {
        self.width = width.max(1);
        self.height = height.max(1);
    }

    #[must_use]
    pub fn layout(&self, text: &dyn TextSource) -> LineLayout {
        LineLayout::compute(text, self.width, self.wrap)
    }

    #[must_use]
    pub fn cursor_line_index(&self, layout: &LineLayout) -> usize {
        layout.line_index_for_offset(self.cursor.index)
    }

    #[must_use]
    pub fn cursor_col_in_line(&self, text: &dyn TextSource, line: &RenderLine) -> usize {
        let start = line.start;
        let end = self.cursor.index.clamp(start, line.content_end());
        if start == end {
            return 0;
        }
        let mut before = String::with_capacity(end - start);
        text.copy_range(start, end, &mut before);
        fast_str_width(&before)
    }

    #[must_use]
    pub fn cursor_display_pos(&self, text: &dyn TextSource) -> (usize, usize) {
        let layout = self.layout(text);
        let line_idx = self.cursor_line_index(&layout);
        let Some(line) = layout.lines.get(line_idx) else {
            return (0, 0);
        };
        (line_idx, self.cursor_col_in_line(text, line))
    }

    pub fn apply_motion(&mut self, text: &dyn TextSource, motion: Motion, count: usize) {
        if let Some(layout) = motion::apply_motion(self, text, motion, count.max(1)) {
            self.ensure_visible_with_layout(text, &layout);
        } else {
            self.ensure_visible(text);
        }
    }

    pub fn ensure_visible(&mut self, text: &dyn TextSource) {
        let layout = self.layout(text);
        self.ensure_visible_with_layout(text, &layout);
    }

    pub fn clamp_cursor(&mut self, text: &dyn TextSource) {
        let len = text.len();
        if len == 0 {
            self.cursor.index = 0;
            self.cursor.col_hint = 0;
            if let ViewMode::Visual { anchor } = &mut self.mode {
                *anchor = 0;
            }
            return;
        }
        let layout = self.layout(text);
        self.cursor.index = snap_offset_in_layout(text, &layout, self.cursor.index);
        if let ViewMode::Visual { anchor } = &mut self.mode {
            *anchor = snap_offset_in_layout(text, &layout, *anchor);
        }
        let idx = layout.line_index_for_offset(self.cursor.index);
        self.cursor.col_hint = layout
            .lines
            .get(idx)
            .map_or(0, |line| self.cursor_col_in_line(text, line));
    }

    /// Move the cursor to the next/previous occurrence of `query`, wrapping
    /// around the buffer. Returns `true` if a match was found.
    pub fn search(
        &mut self,
        text: &dyn TextSource,
        query: &str,
        direction: SearchDirection,
    ) -> bool {
        let Some(idx) = text.find_wrapped(query, self.cursor.index, direction) else {
            return false;
        };
        self.cursor.index = idx;
        self.view_after_search(text);
        true
    }

    fn view_after_search(&mut self, text: &dyn TextSource) {
        let layout = self.layout(text);
        let line_idx = self.cursor_line_index(&layout);
        if let Some(line) = layout.lines.get(line_idx) {
            self.cursor.col_hint = self.cursor_col_in_line(text, line);
        } else {
            self.cursor.col_hint = 0;
        }
        self.ensure_visible_with_layout(text, &layout);
    }

    fn cursor_grapheme_width(&self, text: &dyn TextSource, line: &RenderLine) -> usize {
        let pos = self.cursor.index.clamp(line.start, line.content_end());
        let limit = line.content_end();
        if pos >= limit {
            return 1;
        }
        let mut window = 64usize;
        let mut suffix = String::with_capacity(window.min(limit.saturating_sub(pos)));
        let width = loop {
            let copy_end = pos.saturating_add(window).min(limit);
            suffix.clear();
            text.copy_range(pos, copy_end, &mut suffix);
            let mut graphemes = suffix.graphemes(true);
            let first = graphemes.next();
            if copy_end >= limit || graphemes.next().is_some() {
                break first.map(fast_str_width).unwrap_or(1);
            }
            window = window.saturating_mul(2);
        };
        width.max(1)
    }

    pub fn ensure_visible_with_layout(&mut self, text: &dyn TextSource, layout: &LineLayout) {
        if self.height == 0 {
            self.height = 1;
        }
        if layout.lines.is_empty() {
            self.top_line = 0;
            self.left_col = 0;
            return;
        }
        let lines_len = layout.lines.len();
        let line_idx = self.cursor_line_index(layout).min(lines_len - 1);
        let Some(line) = layout.lines.get(line_idx) else {
            return;
        };
        let col = self.cursor_col_in_line(text, line);

        if line_idx < self.top_line {
            self.top_line = line_idx;
        } else if line_idx >= self.top_line.saturating_add(self.height) {
            self.top_line = line_idx.saturating_add(1).saturating_sub(self.height);
        }
        let max_top = lines_len.saturating_sub(self.height);
        self.top_line = self.top_line.min(max_top);

        if self.wrap {
            self.left_col = 0;
        } else {
            let width = self.width.max(1);
            let grapheme_w = self.cursor_grapheme_width(text, line);
            if col < self.left_col {
                self.left_col = col;
            } else if col.saturating_add(grapheme_w) > self.left_col.saturating_add(width) {
                if grapheme_w > width {
                    self.left_col = col;
                } else {
                    self.left_col = col.saturating_add(grapheme_w).saturating_sub(width);
                }
            }
        }
    }

    #[must_use]
    pub fn selection_range(&self, text: &dyn TextSource) -> Option<Range<usize>> {
        let ViewMode::Visual { anchor } = self.mode else {
            return None;
        };
        visual_selection_range(text, anchor, self.cursor.index)
    }
}

/// Computes the inclusive byte range for a visual selection between `anchor`
/// and `cursor_index`, snapping interior UTF-8 offsets to char boundaries and
/// extending the end through the full grapheme under the trailing cursor.
#[must_use]
pub(crate) fn visual_selection_range(
    text: &dyn TextSource,
    anchor: usize,
    cursor_index: usize,
) -> Option<Range<usize>> {
    let len = text.len();
    let start = snap_offset_to_char_boundary(text, min(anchor, cursor_index).min(len));
    let end = snap_offset_to_char_boundary(text, anchor.max(cursor_index).min(len));
    if end >= len {
        return (start < len).then_some(start..len);
    }
    let (end_line, _) = text.line_and_offset_at(end);
    let line_content_end =
        snap_offset_to_char_boundary(text, text.line_content_end(end_line).min(len));
    let limit = if end < line_content_end {
        line_content_end
    } else {
        snap_offset_to_char_boundary(text, text.line_end(end_line).min(len))
    };
    let mut window = 64usize;
    let mut suffix = String::with_capacity(window.min(limit.saturating_sub(end)));
    let end_inclusive = loop {
        let copy_end = snap_offset_to_char_boundary(text, end.saturating_add(window).min(limit));
        if copy_end <= end {
            break end;
        }
        suffix.clear();
        text.copy_range(end, copy_end, &mut suffix);
        let mut graphemes = suffix.graphemes(true);
        let first_len = graphemes.next().map(str::len).unwrap_or(0);
        if copy_end >= limit || graphemes.next().is_some() {
            break end.saturating_add(first_len).min(limit);
        }
        window = window.saturating_mul(2);
    };
    (start < end_inclusive).then_some(start..end_inclusive)
}

fn snap_offset_to_char_boundary(text: &dyn TextSource, offset: usize) -> usize {
    let len = text.len();
    let mut pos = offset.min(len);
    while pos > 0 && pos < len {
        let Some(&byte) = text.chunk_at(pos).first() else {
            break;
        };
        if (byte & 0xC0) != 0x80 {
            break;
        }
        pos -= 1;
    }
    pos
}

fn snap_offset_in_layout(text: &dyn TextSource, layout: &LineLayout, offset: usize) -> usize {
    let len = text.len();
    if len == 0 {
        return 0;
    }
    let clamped = offset.min(len);
    let idx = layout.line_index_for_offset(clamped);
    let Some(line) = layout.lines.get(idx) else {
        return 0;
    };
    if line.content_len == 0 || clamped <= line.start {
        return line.start;
    }
    let mut content = String::with_capacity(line.content_len);
    text.copy_range(line.start, line.content_end(), &mut content);
    if content.is_empty() {
        return line.start;
    }
    let rel = if clamped >= line.content_end() {
        content.len().saturating_sub(1)
    } else {
        clamped - line.start
    };
    let rel = content.floor_char_boundary(rel.min(content.len()));
    let snapped_rel = content
        .grapheme_indices(true)
        .map(|(i, _)| i)
        .take_while(|i| *i <= rel)
        .last()
        .unwrap_or(0);
    line.start + snapped_rel
}

#[must_use]
pub fn first_nonblank_in_range(content: &str, base: usize) -> usize {
    content
        .grapheme_indices(true)
        .find(|(_, grapheme)| !grapheme.chars().all(char::is_whitespace))
        .map(|(idx, _)| base + idx)
        .unwrap_or(base)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::ReadOnlyText;

    #[test]
    fn clamp_cursor_snaps_interior_utf8_and_visual_anchor() {
        let text = ReadOnlyText::new("a漢e\u{0301}b");
        let mut view = BufferView::new(20, 5, false);
        // Byte 2 is inside 3-byte '漢' (bytes 1..4).
        view.cursor.index = 2;
        // Byte 5 is inside grapheme "e\u{0301}" (bytes 4..7, at '\u{0301}').
        view.mode = ViewMode::Visual { anchor: 5 };
        view.clamp_cursor(&text);
        assert_eq!(view.cursor.index, 1);
        assert_eq!(view.mode, ViewMode::Visual { anchor: 4 });

        // Out-of-bounds anchor and cursor clamp to last grapheme start ('b' at byte 7).
        view.cursor.index = 999;
        view.mode = ViewMode::Visual { anchor: 999 };
        view.clamp_cursor(&text);
        assert_eq!(view.cursor.index, 7);
        assert_eq!(view.mode, ViewMode::Visual { anchor: 7 });

        // Empty text clamps both cursor and visual anchor to 0.
        let empty = ReadOnlyText::new("");
        view.clamp_cursor(&empty);
        assert_eq!(view.cursor.index, 0);
        assert_eq!(view.mode, ViewMode::Visual { anchor: 0 });
    }

    #[test]
    fn ensure_visible_scrolls_wide_cjk_char_fully_into_view() {
        let text = ReadOnlyText::new("aaa漢");
        let mut view = BufferView::new(4, 2, false);
        view.cursor.index = 3; // '漢' at display col 3, width 2 -> occupies cols 3..5
        view.ensure_visible(&text);
        assert_eq!(view.left_col, 1);

        // When viewport is narrower than the grapheme (width = 1, grapheme_w = 2),
        // clamp left_col to the character's starting column rather than overshooting.
        let mut narrow = BufferView::new(1, 2, false);
        narrow.cursor.index = 3;
        narrow.ensure_visible(&text);
        assert_eq!(narrow.left_col, 3);
    }

    #[test]
    fn selection_range_handles_graphemes_longer_than_64_bytes() {
        // 'e' (1 byte) + 40 combining acute accents (80 bytes) = 81-byte single grapheme.
        let mut s = String::from("e");
        for _ in 0..40 {
            s.push('\u{0301}');
        }
        let grapheme_len = s.len();
        s.push('z');
        let text = ReadOnlyText::new(s);
        let mut view = BufferView::new(40, 2, false);
        view.mode = ViewMode::Visual { anchor: 0 };
        view.cursor.index = 0;
        assert_eq!(view.selection_range(&text), Some(0..grapheme_len));
    }

    #[test]
    fn ensure_visible_with_layout_handles_empty_layout() {
        let text = ReadOnlyText::new("");
        let empty_layout = LineLayout {
            lines: Vec::new(),
            width: 20,
            wrap: true,
        };
        let mut view = BufferView::new(20, 0, false);
        view.top_line = 5;
        view.left_col = 3;
        view.ensure_visible_with_layout(&text, &empty_layout);
        assert_eq!(view.top_line, 0);
        assert_eq!(view.left_col, 0);
        assert_eq!(view.height, 1);
    }

    #[test]
    fn selection_range_snaps_mid_utf8_and_clamps_near_eof() {
        let text = ReadOnlyText::new("a漢b");
        let mut view = BufferView::new(20, 5, false);
        // Mid-UTF-8 bytes inside 3-byte '漢' (bytes 1..4)
        view.mode = ViewMode::Visual { anchor: 2 };
        view.cursor.index = 3;
        assert_eq!(view.selection_range(&text), Some(1..4));

        // Near EOF / past EOF clamps cleanly to text.len()
        view.mode = ViewMode::Visual { anchor: 2 };
        view.cursor.index = 999;
        assert_eq!(view.selection_range(&text), Some(1..text.len()));

        // Both at EOF yields None
        view.mode = ViewMode::Visual { anchor: text.len() };
        view.cursor.index = 999;
        assert_eq!(view.selection_range(&text), None);
    }
}
