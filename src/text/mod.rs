use std::ops::Range;

use ratatui::style::Style;

use crate::piece_tree::PieceTree;

/// A styled byte range over a text source. Ranges are UTF-8 byte offsets.
#[derive(Clone, Debug, PartialEq)]
pub struct TextStyleSpan {
    pub range: Range<usize>,
    pub style: Style,
}

impl TextStyleSpan {
    pub fn new(range: Range<usize>, style: Style) -> Self {
        Self { range, style }
    }
}

/// Fast display width calculation with an O(1)-per-byte printable ASCII fast path.
#[inline]
pub fn fast_str_width(s: &str) -> usize {
    if s.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        s.len()
    } else {
        unicode_width::UnicodeWidthStr::width(s)
    }
}

/// Fast prefix truncation to `max_width` display columns, matching `unicode_truncate`.
#[inline]
pub fn fast_unicode_truncate(s: &str, max_width: usize) -> (&str, usize) {
    if s.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        let len = max_width.min(s.len());
        (&s[..len], len)
    } else {
        unicode_truncate::UnicodeTruncateStr::unicode_truncate(s, max_width)
    }
}

/// Fast suffix truncation to `max_width` display columns, matching `unicode_truncate_start`.
#[inline]
pub fn fast_unicode_truncate_start(s: &str, max_width: usize) -> (&str, usize) {
    if s.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        let start = s.len().saturating_sub(max_width);
        let slice = &s[start..];
        (slice, slice.len())
    } else {
        unicode_truncate::UnicodeTruncateStr::unicode_truncate_start(s, max_width)
    }
}

/// Read-only, indexable access to text.
///
/// This is the shared abstraction used by views, layouts and renderers. It does
/// not require the whole buffer to be contiguous: the piece tree exposes chunks
/// through `chunk_at` and range copies through `copy_range`.
pub trait TextSource {
    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn line_count(&self) -> usize;

    fn line_start(&self, line: usize) -> usize;

    /// End of the line including its line ending (`\n` or `\r\n`).
    fn line_end(&self, line: usize) -> usize;

    /// End of the line content, excluding its line ending.
    fn line_content_end(&self, line: usize) -> usize;

    fn copy_range(&self, start: usize, end: usize, out: &mut String);

    /// Returns bytes starting at `offset` up to the next internal boundary.
    fn chunk_at(&self, offset: usize) -> &[u8];

    /// Returns bytes ending at `end_offset` starting from the previous internal boundary.
    fn chunk_ending_at(&self, end_offset: usize) -> &[u8];

    /// Returns `(line_number, line_start_byte_offset)` for `byte_offset`.
    fn line_and_offset_at(&self, byte_offset: usize) -> (usize, usize) {
        let clamped = byte_offset.min(self.len());
        let mut low = 0usize;
        let mut high = self.line_count().saturating_sub(1);
        while low < high {
            let mid = low + (high - low).div_ceil(2);
            if self.line_start(mid) <= clamped {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        (low, self.line_start(low))
    }

    /// Searches for `query` forward or backward from `cursor_offset`, wrapping around.
    fn find_wrapped(&self, query: &str, cursor_offset: usize, forward: bool) -> Option<usize> {
        if query.is_empty() || self.is_empty() {
            return None;
        }
        let content = self.to_text();
        let len = content.len();
        let mut from = cursor_offset.min(len);
        if forward {
            from = from.saturating_add(1).min(len);
            while from < len && !content.is_char_boundary(from) {
                from += 1;
            }
            content[from..]
                .find(query)
                .map(|idx| from + idx)
                .or_else(|| content.find(query))
        } else {
            while from > 0 && !content.is_char_boundary(from) {
                from -= 1;
            }
            content[..from]
                .rfind(query)
                .or_else(|| content.rfind(query))
        }
    }

    fn to_text(&self) -> String {
        let mut out = String::with_capacity(self.len());
        self.copy_range(0, self.len(), &mut out);
        out
    }

    fn line_text(&self, line: usize) -> String {
        let mut out = String::new();
        let start = self.line_start(line);
        let end = self.line_content_end(line);
        self.copy_range(start, end, &mut out);
        out
    }

    /// Append complete logical lines (including line endings) to `out`.
    fn copy_lines(&self, start_line: usize, line_count: usize, out: &mut String) {
        let total = self.line_count();
        let end_line = start_line.saturating_add(line_count).min(total);
        for line in start_line..end_line {
            self.copy_range(self.line_start(line), self.line_end(line), out);
        }
    }
}

/// Simple owned text backend for documentation, help screens and other
/// read-only buffers.
#[derive(Clone, Debug, Default)]
pub struct ReadOnlyText {
    text: String,
    line_starts: Vec<usize>,
    styles: Vec<TextStyleSpan>,
}

impl ReadOnlyText {
    pub fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        let line_starts = compute_line_starts(&text);
        Self {
            text,
            line_starts,
            styles: Vec::new(),
        }
    }

    pub fn with_styles(mut self, styles: Vec<TextStyleSpan>) -> Self {
        self.styles = styles;
        self
    }

    pub fn styles(&self) -> &[TextStyleSpan] {
        &self.styles
    }

    pub fn text(&self) -> &str {
        &self.text
    }
}

fn compute_line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0];
    for (idx, byte) in text.bytes().enumerate() {
        if byte == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

fn floor_char_boundary(text: &str, mut idx: usize) -> usize {
    idx = idx.min(text.len());
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

impl TextSource for ReadOnlyText {
    fn len(&self) -> usize {
        self.text.len()
    }

    fn line_count(&self) -> usize {
        self.line_starts.len().max(1)
    }

    fn line_start(&self, line: usize) -> usize {
        self.line_starts
            .get(line)
            .copied()
            .unwrap_or(self.text.len())
    }

    fn line_end(&self, line: usize) -> usize {
        self.line_starts
            .get(line + 1)
            .copied()
            .unwrap_or(self.text.len())
    }

    fn line_content_end(&self, line: usize) -> usize {
        let start = self.line_start(line);
        let mut end = self.line_end(line);
        if end > start && self.text.as_bytes().get(end - 1) == Some(&b'\n') {
            end -= 1;
            if end > start && self.text.as_bytes().get(end - 1) == Some(&b'\r') {
                end -= 1;
            }
        } else if end > start && self.text.as_bytes().get(end - 1) == Some(&b'\r') {
            end -= 1;
        }
        end
    }

    fn copy_range(&self, start: usize, end: usize, out: &mut String) {
        let start = floor_char_boundary(&self.text, start);
        let end = floor_char_boundary(&self.text, end.max(start));
        out.push_str(&self.text[start..end]);
    }

    fn chunk_at(&self, offset: usize) -> &[u8] {
        let offset = offset.min(self.text.len());
        &self.text.as_bytes()[offset..]
    }

    fn chunk_ending_at(&self, end_offset: usize) -> &[u8] {
        let end_offset = end_offset.min(self.text.len());
        &self.text.as_bytes()[..end_offset]
    }

    fn line_and_offset_at(&self, byte_offset: usize) -> (usize, usize) {
        let clamped = byte_offset.min(self.text.len());
        let line = self
            .line_starts
            .partition_point(|&start| start <= clamped)
            .saturating_sub(1)
            .min(self.line_starts.len().saturating_sub(1));
        (line, self.line_starts.get(line).copied().unwrap_or(0))
    }

    fn find_wrapped(&self, query: &str, cursor_offset: usize, forward: bool) -> Option<usize> {
        if query.is_empty() || self.text.is_empty() {
            return None;
        }
        let content = &self.text;
        let len = content.len();
        let mut from = cursor_offset.min(len);
        if forward {
            from = from.saturating_add(1).min(len);
            while from < len && !content.is_char_boundary(from) {
                from += 1;
            }
            content[from..]
                .find(query)
                .map(|idx| from + idx)
                .or_else(|| content.find(query))
        } else {
            while from > 0 && !content.is_char_boundary(from) {
                from -= 1;
            }
            content[..from]
                .rfind(query)
                .or_else(|| content.rfind(query))
        }
    }
}

impl TextSource for PieceTree {
    fn len(&self) -> usize {
        self.get_tree_len()
    }

    fn line_count(&self) -> usize {
        self.get_line_feed_count() + 1
    }

    fn line_start(&self, line: usize) -> usize {
        self.get_start_offset_of_a_line(line)
    }

    fn line_end(&self, line: usize) -> usize {
        if line + 1 < self.line_count() {
            self.get_start_offset_of_a_line(line + 1)
        } else {
            self.len()
        }
    }

    fn line_content_end(&self, line: usize) -> usize {
        let start = self.line_start(line);
        let mut end = self.line_end(line);
        if end > start && self.get_bytes_starting_at(end - 1).first() == Some(&b'\n') {
            end -= 1;
            if end > start && self.get_bytes_starting_at(end - 1).first() == Some(&b'\r') {
                end -= 1;
            }
        } else if end > start && self.get_bytes_starting_at(end - 1).first() == Some(&b'\r') {
            end -= 1;
        }
        end
    }

    fn copy_range(&self, start: usize, end: usize, out: &mut String) {
        let start = start.min(self.len());
        let end = end.max(start).min(self.len());
        self.get_sub_text(out, start, end - start);
    }

    fn chunk_at(&self, offset: usize) -> &[u8] {
        self.get_bytes_starting_at(offset)
    }

    fn chunk_ending_at(&self, end_offset: usize) -> &[u8] {
        self.get_bytes_ending_at(end_offset)
    }

    fn line_and_offset_at(&self, byte_offset: usize) -> (usize, usize) {
        self.get_line_and_offset_at(byte_offset)
    }

    fn find_wrapped(&self, query: &str, cursor_offset: usize, forward: bool) -> Option<usize> {
        PieceTree::find_wrapped(self, query, cursor_offset, forward)
    }

    fn copy_lines(&self, start_line: usize, line_count: usize, out: &mut String) {
        self.get_lines_text(start_line, line_count, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(text: &str) -> ReadOnlyText {
        ReadOnlyText::new(text)
    }

    #[test]
    fn read_only_text_empty_and_trailing_newline() {
        let empty = source("");
        assert_eq!(empty.len(), 0);
        assert_eq!(empty.line_count(), 1);
        assert_eq!(empty.line_start(0), 0);
        assert_eq!(empty.line_end(0), 0);
        assert_eq!(empty.line_content_end(0), 0);

        let trailing = source("a\n");
        assert_eq!(trailing.line_count(), 2);
        assert_eq!(trailing.line_start(0), 0);
        assert_eq!(trailing.line_end(0), 2);
        assert_eq!(trailing.line_content_end(0), 1);
        assert_eq!(trailing.line_start(1), 2);
        assert_eq!(trailing.line_content_end(1), 2);
    }

    #[test]
    fn read_only_text_crlf_and_unicode() {
        let text = source("héllo\r\n世界\n");
        assert_eq!(text.line_count(), 3);
        assert_eq!(text.line_text(0), "héllo");
        assert_eq!(text.line_content_end(0), "héllo".len());
        assert_eq!(text.line_text(1), "世界");
        assert_eq!(text.line_start(1), "héllo\r\n".len());
        let mut copied = String::new();
        text.copy_range(0, "héllo".len(), &mut copied);
        assert_eq!(copied, "héllo");
    }

    #[test]
    fn piece_tree_implements_text_source() {
        let tree = PieceTree::new("one\ntwo\nthree\n");
        assert_eq!(tree.len(), 14);
        assert_eq!(tree.line_count(), 4);
        assert_eq!(tree.line_start(1), 4);
        assert_eq!(tree.line_content_end(1), 7);
        assert_eq!(tree.line_text(2), "three");
        assert_eq!(tree.chunk_at(0).first(), Some(&b'o'));
    }
}
