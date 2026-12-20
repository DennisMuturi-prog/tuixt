use std::{cmp::min, ops::Range};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::text::TextSource;

pub mod keymap;
pub mod layout;
pub mod motion;
pub mod viewport;

pub use keymap::{NormalAction, NormalKeyParser, SearchInput, SearchInputOutcome};
pub use layout::{LineLayout, RenderLine, RenderLineKind};
pub use motion::Motion;
pub use viewport::{
    HardLineInfo, LineType, TextEditorLine, TopVisibleLine, Viewport, WrapPendingLine,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    Normal,
    Visual,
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
#[derive(Clone, Debug)]
pub struct BufferView {
    pub cursor: Cursor,
    pub top_line: usize,
    pub left_col: usize,
    pub width: usize,
    pub height: usize,
    pub wrap: bool,
    pub mode: ViewMode,
    pub visual_anchor: Option<usize>,
}

impl Default for BufferView {
    fn default() -> Self {
        Self::new(40, 10, true)
    }
}

impl BufferView {
    pub fn new(width: usize, height: usize, wrap: bool) -> Self {
        Self {
            cursor: Cursor::default(),
            top_line: 0,
            left_col: 0,
            width: width.max(1),
            height: height.max(1),
            wrap,
            mode: ViewMode::Normal,
            visual_anchor: None,
        }
    }

    pub fn resize(&mut self, width: usize, height: usize) {
        self.width = width.max(1);
        self.height = height.max(1);
    }

    pub fn layout(&self, text: &dyn TextSource) -> LineLayout {
        LineLayout::compute(text, self.width, self.wrap)
    }

    pub fn cursor_line_index(&self, layout: &LineLayout) -> usize {
        layout.line_index_for_offset(self.cursor.index)
    }

    pub fn cursor_col_in_line(&self, text: &dyn TextSource, line: &RenderLine) -> usize {
        let start = line.start;
        let end = self.cursor.index.clamp(start, line.content_end());
        let mut before = String::new();
        text.copy_range(start, end, &mut before);
        before.width()
    }

    pub fn cursor_display_pos(&self, text: &dyn TextSource) -> (usize, usize) {
        let layout = self.layout(text);
        let line_idx = self.cursor_line_index(&layout);
        let line = &layout.lines[line_idx];
        (line_idx, self.cursor_col_in_line(text, line))
    }

    pub fn apply_motion(&mut self, text: &dyn TextSource, motion: Motion, count: usize) {
        motion::apply_motion(self, text, motion, count.max(1));
        self.ensure_visible(text);
    }

    pub fn ensure_visible(&mut self, text: &dyn TextSource) {
        let layout = self.layout(text);
        let lines_len = layout.lines.len().max(1);
        let line_idx = self.cursor_line_index(&layout).min(lines_len - 1);
        let line = &layout.lines[line_idx];
        let col = self.cursor_col_in_line(text, line);

        if self.height == 0 {
            self.height = 1;
        }
        if line_idx < self.top_line {
            self.top_line = line_idx;
        } else if line_idx >= self.top_line + self.height {
            self.top_line = line_idx + 1 - self.height;
        }
        let max_top = lines_len.saturating_sub(self.height);
        self.top_line = self.top_line.min(max_top);

        if self.wrap {
            self.left_col = 0;
        } else {
            let width = self.width.max(1);
            if col < self.left_col {
                self.left_col = col;
            } else if col >= self.left_col + width {
                self.left_col = col + 1 - width;
            }
        }
    }

    pub fn clamp_cursor(&mut self, text: &dyn TextSource) {
        let len = text.len();
        self.cursor.index = self.cursor.index.min(len);
        if len == 0 {
            self.cursor.index = 0;
            self.cursor.col_hint = 0;
            return;
        }
        let layout = self.layout(text);
        let idx = layout.line_index_for_offset(self.cursor.index);
        let line = &layout.lines[idx];
        if self.cursor.index != line.start
            && (self.cursor.index >= line.content_end() || self.cursor.index < line.start)
        {
            self.cursor.index = line.content_end().saturating_sub(1);
            // Snap to a grapheme boundary within the line.
            let mut content = String::new();
            text.copy_range(line.start, line.content_end(), &mut content);
            let rel = self.cursor.index.saturating_sub(line.start);
            let clamped_rel = content
                .grapheme_indices(true)
                .map(|(i, _)| i)
                .take_while(|i| *i <= rel)
                .last()
                .unwrap_or(0);
            self.cursor.index = line.start + clamped_rel;
        }
        self.cursor.col_hint = self.cursor_col_in_line(text, line);
    }

    /// Move the cursor to the next/previous occurrence of `query`, wrapping
    /// around the buffer. Returns true if a match was found.
    pub fn search(&mut self, text: &dyn TextSource, query: &str, forward: bool) -> bool {
        if query.is_empty() || text.is_empty() {
            return false;
        }
        let content = text.to_text();
        let len = content.len();
        let mut from = self.cursor.index.min(len);
        if forward {
            from = from.saturating_add(1).min(len);
            while from < len && !content.is_char_boundary(from) {
                from += 1;
            }
            let found = content[from..]
                .find(query)
                .map(|idx| from + idx)
                .or_else(|| content.find(query));
            if let Some(idx) = found {
                self.cursor.index = idx;
                self.view_after_search(text);
                return true;
            }
        } else {
            while from > 0 && !content.is_char_boundary(from) {
                from -= 1;
            }
            let prefix = &content[..from];
            let found = prefix.rfind(query).or_else(|| content.rfind(query));
            if let Some(idx) = found {
                self.cursor.index = idx;
                self.view_after_search(text);
                return true;
            }
        }
        false
    }

    fn view_after_search(&mut self, text: &dyn TextSource) {
        let layout = self.layout(text);
        let line_idx = self.cursor_line_index(&layout);
        let line = layout.lines[line_idx];
        self.cursor.col_hint = self.cursor_col_in_line(text, &line);
        self.ensure_visible(text);
    }

    pub fn selection_range(&self, text: &dyn TextSource) -> Option<Range<usize>> {
        if self.mode != ViewMode::Visual {
            return None;
        }
        let anchor = self.visual_anchor?;
        let start = min(anchor, self.cursor.index).min(text.len());
        let end = anchor.max(self.cursor.index).min(text.len());
        let mut suffix = String::new();
        text.copy_range(end, text.len(), &mut suffix);
        let end_inclusive = suffix
            .graphemes(true)
            .next()
            .map(|g| end + g.len())
            .unwrap_or(end);
        (start < end_inclusive).then_some(start..end_inclusive)
    }
}

pub fn first_nonblank_in_range(content: &str, base: usize) -> usize {
    content
        .grapheme_indices(true)
        .find(|(_, grapheme)| !grapheme.chars().all(char::is_whitespace))
        .map(|(idx, _)| base + idx)
        .unwrap_or(base)
}
