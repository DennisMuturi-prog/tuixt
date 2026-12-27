use std::ops::Range;

use ratatui::style::Style;

use crate::piece_tree::PieceTree;

/// Direction for wrapped text search.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchDirection {
    Forward,
    Backward,
}

impl SearchDirection {
    #[must_use]
    pub const fn is_forward(self) -> bool {
        matches!(self, Self::Forward)
    }

    #[must_use]
    pub const fn reversed(self) -> Self {
        match self {
            Self::Forward => Self::Backward,
            Self::Backward => Self::Forward,
        }
    }
}

/// A styled byte range over a text source. Ranges are UTF-8 byte offsets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextStyleSpan {
    pub range: Range<usize>,
    pub style: Style,
}

impl TextStyleSpan {
    #[must_use]
    pub fn new(range: Range<usize>, style: Style) -> Self {
        Self { range, style }
    }
}

/// Fast display width calculation with an O(1)-per-byte printable ASCII fast path.
#[inline]
#[must_use]
pub fn fast_str_width(s: &str) -> usize {
    if s.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        s.len()
    } else {
        unicode_width::UnicodeWidthStr::width(s)
    }
}

/// Fast prefix truncation to `max_width` display columns, matching `unicode_truncate`.
#[inline]
#[must_use]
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
#[must_use]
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
    #[must_use]
    fn len(&self) -> usize;

    #[must_use]
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    fn line_count(&self) -> usize;

    #[must_use]
    fn line_start(&self, line: usize) -> usize;

    /// End of the line including its line ending (`\n` or `\r\n`).
    #[must_use]
    fn line_end(&self, line: usize) -> usize;

    /// End of the line content, excluding its line ending.
    #[must_use]
    fn line_content_end(&self, line: usize) -> usize;

    fn copy_range(&self, start: usize, end: usize, out: &mut String);

    /// Returns bytes starting at `offset` up to the next internal boundary.
    #[must_use]
    fn chunk_at(&self, offset: usize) -> &[u8];

    /// Returns bytes ending at `end_offset` starting from the previous internal boundary.
    #[must_use]
    fn chunk_ending_at(&self, end_offset: usize) -> &[u8];

    /// Returns `(line_number, line_start_byte_offset)` for `byte_offset`.
    #[must_use]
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
    #[must_use]
    fn find_wrapped(
        &self,
        query: &str,
        cursor_offset: usize,
        direction: SearchDirection,
    ) -> Option<usize> {
        if query.is_empty() || self.is_empty() {
            return None;
        }
        let content = self.to_text();
        find_wrapped_in_str(&content, query, cursor_offset, direction)
    }

    #[must_use]
    fn to_text(&self) -> String {
        let mut out = String::with_capacity(self.len());
        self.copy_range(0, self.len(), &mut out);
        out
    }

    #[must_use]
    fn line_text(&self, line: usize) -> String {
        let start = self.line_start(line);
        let end = self.line_content_end(line);
        let mut out = String::with_capacity(end.saturating_sub(start));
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadOnlyText {
    text: String,
    line_starts: Vec<usize>,
    styles: Vec<TextStyleSpan>,
}

impl Default for ReadOnlyText {
    fn default() -> Self {
        Self::new("")
    }
}

impl ReadOnlyText {
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        let line_starts = compute_line_starts(&text);
        Self {
            text,
            line_starts,
            styles: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_styles(mut self, styles: Vec<TextStyleSpan>) -> Self {
        self.styles = styles;
        self
    }

    #[must_use]
    pub fn styles(&self) -> &[TextStyleSpan] {
        &self.styles
    }

    #[must_use]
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

pub(crate) fn find_wrapped_in_str(
    content: &str,
    query: &str,
    cursor_offset: usize,
    direction: SearchDirection,
) -> Option<usize> {
    if query.is_empty() || content.is_empty() {
        return None;
    }
    let len = content.len();
    match direction {
        SearchDirection::Forward => {
            let from =
                content.ceil_char_boundary(cursor_offset.min(len).saturating_add(1).min(len));
            content[from..]
                .find(query)
                .map(|idx| from + idx)
                .or_else(|| content.find(query))
        }
        SearchDirection::Backward => {
            let from = content.floor_char_boundary(cursor_offset.min(len));
            if from > 0 {
                let limit = content.floor_char_boundary(
                    from.saturating_add(query.len().saturating_sub(1)).min(len),
                );
                if let Some(idx) = content[..limit].rfind(query) {
                    return Some(idx);
                }
            }
            content.rfind(query)
        }
    }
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
        line.checked_add(1)
            .and_then(|next| self.line_starts.get(next).copied())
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
        let len = self.text.len();
        let start = self.text.floor_char_boundary(start.min(len));
        let end = self.text.floor_char_boundary(end.min(len));
        if start < end {
            out.push_str(&self.text[start..end]);
        }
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

    fn find_wrapped(
        &self,
        query: &str,
        cursor_offset: usize,
        direction: SearchDirection,
    ) -> Option<usize> {
        find_wrapped_in_str(&self.text, query, cursor_offset, direction)
    }
}

impl TextSource for PieceTree {
    fn len(&self) -> usize {
        PieceTree::len(self)
    }

    fn line_count(&self) -> usize {
        self.get_line_feed_count() + 1
    }

    fn line_start(&self, line: usize) -> usize {
        self.get_start_offset_of_a_line(line)
    }

    fn line_end(&self, line: usize) -> usize {
        if let Some(next) = line.checked_add(1)
            && next < self.line_count()
        {
            self.get_start_offset_of_a_line(next)
        } else {
            self.len()
        }
    }

    fn line_content_end(&self, line: usize) -> usize {
        let start = self.line_start(line);
        let mut end = self.line_end(line);
        if end > start {
            let tail = self.get_bytes_ending_at(end);
            if let Some(&last) = tail.last() {
                if last == b'\n' {
                    end -= 1;
                    if end > start {
                        let prev = if tail.len() >= 2 {
                            tail.get(tail.len() - 2).copied()
                        } else {
                            self.get_bytes_ending_at(end).last().copied()
                        };
                        if prev == Some(b'\r') {
                            end -= 1;
                        }
                    }
                } else if last == b'\r' {
                    end -= 1;
                }
            }
        }
        end
    }

    fn copy_range(&self, start: usize, end: usize, out: &mut String) {
        let start = self.floor_char_boundary(start);
        let end = self.floor_char_boundary(end);
        if start < end {
            self.get_sub_text(out, start, end - start);
        }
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

    fn find_wrapped(
        &self,
        query: &str,
        cursor_offset: usize,
        direction: SearchDirection,
    ) -> Option<usize> {
        PieceTree::find_wrapped(self, query, cursor_offset, direction)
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

    struct DefaultFindSource(ReadOnlyText);

    impl TextSource for DefaultFindSource {
        fn len(&self) -> usize {
            self.0.len()
        }
        fn line_count(&self) -> usize {
            self.0.line_count()
        }
        fn line_start(&self, line: usize) -> usize {
            self.0.line_start(line)
        }
        fn line_end(&self, line: usize) -> usize {
            self.0.line_end(line)
        }
        fn line_content_end(&self, line: usize) -> usize {
            self.0.line_content_end(line)
        }
        fn copy_range(&self, start: usize, end: usize, out: &mut String) {
            self.0.copy_range(start, end, out);
        }
        fn chunk_at(&self, offset: usize) -> &[u8] {
            self.0.chunk_at(offset)
        }
        fn chunk_ending_at(&self, end_offset: usize) -> &[u8] {
            self.0.chunk_ending_at(end_offset)
        }
    }

    #[test]
    fn read_only_text_default_matches_new_empty() {
        assert_eq!(ReadOnlyText::default(), ReadOnlyText::new(""));
        assert_eq!(ReadOnlyText::default().line_count(), 1);
        assert_eq!(ReadOnlyText::default().line_start(0), 0);
        assert_eq!(ReadOnlyText::default().line_end(0), 0);
    }

    #[test]
    fn find_wrapped_backward_handles_overlapping_and_cursor_containing_matches() {
        let ro_overlap = source("ababa");
        let default_overlap = DefaultFindSource(source("ababa"));
        let tree_single_overlap = PieceTree::new("ababa");
        let mut tree_multi_overlap = PieceTree::new("ab");
        tree_multi_overlap.insert("aba", 2);
        assert!(tree_multi_overlap.as_contiguous_str().is_none());
        for src in [
            &ro_overlap as &dyn TextSource,
            &default_overlap,
            &tree_single_overlap,
            &tree_multi_overlap,
        ] {
            assert_eq!(
                src.find_wrapped("aba", 2, SearchDirection::Backward),
                Some(0)
            );
            assert_eq!(
                src.find_wrapped("aba", 0, SearchDirection::Backward),
                Some(2)
            );
        }

        let ro_hello = source("hello world hello");
        let default_hello = DefaultFindSource(source("hello world hello"));
        let tree_single_hello = PieceTree::new("hello world hello");
        let mut tree_multi_hello = PieceTree::new("hello ");
        tree_multi_hello.insert("world hello", 6);
        assert!(tree_multi_hello.as_contiguous_str().is_none());
        for src in [
            &ro_hello as &dyn TextSource,
            &default_hello,
            &tree_single_hello,
            &tree_multi_hello,
        ] {
            assert_eq!(
                src.find_wrapped("hello", 2, SearchDirection::Backward),
                Some(0)
            );
            assert_eq!(
                src.find_wrapped("hello", 0, SearchDirection::Backward),
                Some(12)
            );
        }

        let ro_utf8 = source("ab🦀cd");
        let tree_single_utf8 = PieceTree::new("ab🦀cd");
        let mut tree_multi_utf8 = PieceTree::new("ab");
        tree_multi_utf8.insert("🦀", 2);
        tree_multi_utf8.insert("cd", 6);
        assert!(tree_multi_utf8.as_contiguous_str().is_none());
        for src in [
            &ro_utf8 as &dyn TextSource,
            &tree_single_utf8,
            &tree_multi_utf8,
        ] {
            assert_eq!(
                src.find_wrapped("b🦀c", 2, SearchDirection::Backward),
                Some(1)
            );
            assert_eq!(
                src.find_wrapped("b🦀c", 3, SearchDirection::Backward),
                Some(1)
            );
        }
    }

    #[test]
    fn line_end_usize_max_does_not_overflow() {
        let ro = source("alpha\nbeta");
        assert_eq!(ro.line_end(usize::MAX), ro.len());
        assert_eq!(ro.line_content_end(usize::MAX), ro.len());

        let tree = PieceTree::new("alpha\nbeta");
        assert_eq!(tree.line_end(usize::MAX), tree.len());
        assert_eq!(tree.line_content_end(usize::MAX), tree.len());
    }

    #[test]
    fn copy_range_matches_between_read_only_text_and_piece_tree_on_mid_utf8() {
        let raw = "aé🦀b";
        let ro = source(raw);
        let tree_single = PieceTree::new(raw);
        let mut tree_multi = PieceTree::new("aé");
        tree_multi.insert("🦀b", tree_multi.len());

        let ranges = [
            (0, 1),
            (0, 2),
            (1, 2),
            (1, 3),
            (2, 2),
            (2, 3),
            (2, 4),
            (3, 4),
            (3, 5),
            (4, 5),
            (4, 6),
            (5, 8),
            (6, 2),
            (0, 100),
            (100, 200),
        ];

        for (start, end) in ranges {
            let mut ro_out = String::new();
            let mut single_out = String::new();
            let mut multi_out = String::new();
            ro.copy_range(start, end, &mut ro_out);
            tree_single.copy_range(start, end, &mut single_out);
            tree_multi.copy_range(start, end, &mut multi_out);
            assert_eq!(
                ro_out, single_out,
                "ReadOnlyText vs single-piece PieceTree mismatch for {start}..{end}"
            );
            assert_eq!(
                ro_out, multi_out,
                "ReadOnlyText vs multi-piece PieceTree mismatch for {start}..{end}"
            );
        }
    }
}
