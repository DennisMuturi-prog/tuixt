use textwrap::{Options, WrapAlgorithm, wrap as textwrap_wrap};

use crate::text::{TextSource, fast_str_width};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderLineKind {
    Independent,
    Start,
    Between,
    End,
    Empty,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderLine {
    /// Byte offset in the text source where this display row starts.
    pub start: usize,
    /// Visible content length in bytes (excluding line endings).
    pub content_len: usize,
    /// Line ending bytes attached to the end of this row (only on the last
    /// piece of a logical line).
    pub ending_len: usize,
    /// Display width of the visible content.
    pub width: usize,
    pub kind: RenderLineKind,
    pub logical_line: usize,
}

impl RenderLine {
    pub fn content_end(&self) -> usize {
        self.start + self.content_len
    }

    pub fn row_end(&self) -> usize {
        self.start + self.content_len + self.ending_len
    }

    pub fn is_empty(&self) -> bool {
        self.content_len == 0
    }
}

/// Wrapped / unwrapped display layout for a text source.
#[derive(Clone, Debug)]
pub struct LineLayout {
    pub lines: Vec<RenderLine>,
    pub width: usize,
    pub wrap: bool,
}

impl LineLayout {
    pub fn compute(text: &dyn TextSource, width: usize, wrap: bool) -> Self {
        let width = width.max(1);
        let logical_lines = text.line_count().max(1);
        let mut lines = Vec::with_capacity(logical_lines);
        let mut content = String::new();

        for logical_line in 0..logical_lines {
            let start = text.line_start(logical_line);
            let content_end = text.line_content_end(logical_line).max(start);
            let line_end = text.line_end(logical_line).max(content_end);
            let ending_len = line_end.saturating_sub(content_end);

            content.clear();
            text.copy_range(start, content_end, &mut content);

            if content.is_empty() {
                lines.push(RenderLine {
                    start,
                    content_len: 0,
                    ending_len,
                    width: 0,
                    kind: RenderLineKind::Empty,
                    logical_line,
                });
                continue;
            }

            let content_width = fast_str_width(&content);
            if !wrap || content_width <= width {
                lines.push(RenderLine {
                    start,
                    content_len: content.len(),
                    ending_len,
                    width: content_width,
                    kind: RenderLineKind::Independent,
                    logical_line,
                });
                continue;
            }

            let options = Options::new(width)
                .wrap_algorithm(WrapAlgorithm::FirstFit)
                .preserve_trailing_space(true);
            let pieces: Vec<(usize, usize)> = textwrap_wrap(&content, &options)
                .into_iter()
                .map(|piece| (piece.len(), fast_str_width(&piece)))
                .collect();
            let covered_bytes: usize = pieces.iter().map(|(len, _)| *len).sum();
            if pieces.len() <= 1 || covered_bytes != content.len() {
                lines.push(RenderLine {
                    start,
                    content_len: content.len(),
                    ending_len,
                    width: content_width,
                    kind: RenderLineKind::Independent,
                    logical_line,
                });
                continue;
            }

            let total = pieces.len();
            let mut offset = 0usize;
            for (idx, (len, piece_width)) in pieces.iter().enumerate() {
                let kind = if idx == 0 {
                    RenderLineKind::Start
                } else if idx + 1 == total {
                    RenderLineKind::End
                } else {
                    RenderLineKind::Between
                };
                lines.push(RenderLine {
                    start: start + offset,
                    content_len: *len,
                    ending_len: if idx + 1 == total { ending_len } else { 0 },
                    width: *piece_width,
                    kind,
                    logical_line,
                });
                offset += *len;
            }
        }

        if lines.is_empty() {
            lines.push(RenderLine {
                start: 0,
                content_len: 0,
                ending_len: 0,
                width: 0,
                kind: RenderLineKind::Empty,
                logical_line: 0,
            });
        }

        Self { lines, width, wrap }
    }

    pub fn line_index_for_offset(&self, offset: usize) -> usize {
        if self.lines.is_empty() {
            return 0;
        }
        let idx = self
            .lines
            .partition_point(|line| line.start <= offset)
            .saturating_sub(1);
        let line = &self.lines[idx];
        if (line.content_len == 0 && offset == line.start)
            || (line.content_len > 0 && offset >= line.start && offset < line.content_end())
        {
            return idx;
        }
        idx
    }

    pub fn first_render_line_for_logical(&self, logical_line: usize) -> Option<usize> {
        let idx = self
            .lines
            .partition_point(|line| line.logical_line < logical_line);
        self.lines
            .get(idx)
            .is_some_and(|line| line.logical_line == logical_line)
            .then_some(idx)
    }

    pub fn render_line_content(&self, text: &dyn TextSource, line: &RenderLine) -> String {
        let mut out = String::new();
        text.copy_range(line.start, line.content_end(), &mut out);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::ReadOnlyText;

    #[test]
    fn layout_empty_and_trailing_newline() {
        let empty = ReadOnlyText::new("");
        let layout = LineLayout::compute(&empty, 10, true);
        assert_eq!(layout.lines.len(), 1);
        assert_eq!(layout.lines[0].kind, RenderLineKind::Empty);

        let text = ReadOnlyText::new("a\nb\n");
        let layout = LineLayout::compute(&text, 10, true);
        assert_eq!(layout.lines.len(), 3);
        assert_eq!(layout.lines[0].start, 0);
        assert_eq!(layout.lines[0].content_len, 1);
        assert_eq!(layout.lines[0].ending_len, 1);
        assert_eq!(layout.lines[2].kind, RenderLineKind::Empty);
        assert_eq!(layout.lines[2].start, 4);
    }

    #[test]
    fn layout_wraps_long_lines_and_offsets_are_consistent() {
        let text = ReadOnlyText::new("hello world\nshort");
        let layout = LineLayout::compute(&text, 5, true);
        assert!(layout.lines.len() >= 3);
        assert_eq!(layout.lines[0].kind, RenderLineKind::Start);
        assert!(layout.lines.iter().all(|line| line.width <= 6));
        let reconstructed: String = layout
            .lines
            .iter()
            .filter(|line| line.logical_line == 0)
            .map(|line| layout.render_line_content(&text, line))
            .collect();
        assert_eq!(reconstructed, "hello world");
    }

    #[test]
    fn layout_no_wrap_keeps_logical_lines() {
        let text = ReadOnlyText::new("abcdef\nxy");
        let layout = LineLayout::compute(&text, 3, false);
        assert_eq!(layout.lines.len(), 2);
        assert_eq!(layout.lines[0].width, 6);
        assert_eq!(layout.lines[1].content_len, 2);
    }

    #[test]
    fn line_index_for_offset_maps_wrapped_pieces() {
        let text = ReadOnlyText::new("abcdefghij\nnext");
        let layout = LineLayout::compute(&text, 4, true);
        assert_eq!(layout.line_index_for_offset(0), 0);
        assert_eq!(layout.line_index_for_offset(3), 0);
        assert_eq!(layout.line_index_for_offset(4), 1);
        let last_line_idx = layout
            .lines
            .iter()
            .position(|line| line.logical_line == 1)
            .unwrap();
        assert_eq!(
            layout.line_index_for_offset(text.line_start(1)),
            last_line_idx
        );
    }
}
