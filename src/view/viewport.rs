use textwrap::{Options, WrapAlgorithm, wrap};

use crate::text::{TextSource, fast_str_width};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineType {
    Independent,
    Start,
    Between,
    End,
    Empty,
}

#[derive(Clone, Copy, Debug)]
pub struct TextEditorLine {
    pub start_in_buffer: usize,
    pub length: usize,
    pub line_type: LineType,
    pub width: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct WrapPendingLine {
    pub content_end: usize,
    pub ending_len: usize,
}

#[derive(Default, Clone, Copy, PartialEq, Debug)]
pub struct TopVisibleLine {
    pub pos_into_render_lines: usize,
    pub hard_line_info: HardLineInfo,
}

#[derive(Default, Clone, Copy, PartialEq, Debug)]
pub struct HardLineInfo {
    pub start_idx_in_global_buf: usize,
    pub hard_line_no: usize,
    pub pos_into_render_lines: usize,
}

/// Windowed render-line viewport used by the document editor.
///
/// The viewport keeps only the visible window of hard lines and wrapped render
/// lines so very large files can be laid out lazily. Cursor position is owned by
/// `BufferView`; this struct owns layout geometry and horizontal/vertical screen
/// offsets.
#[derive(Debug, Default)]
pub struct Viewport {
    pub window_text: String,
    pub render_lines: Vec<TextEditorLine>,
    pub top_visible_line: TopVisibleLine,
    pub buffer_start_index: usize,
    pub no_of_hard_lines_queried: usize,
    pub wrap_next_offset: usize,
    pub wrap_pending_line: Option<WrapPendingLine>,
    pub row_number: usize,
    pub line_column: usize,
    pub column_number: usize,
    pub start_of_line: usize,
}

impl Viewport {
    pub fn snap_to_hard_line_start(&self, mut i: usize) -> usize {
        while i > 0 {
            match self.render_lines[i].line_type {
                LineType::Independent | LineType::Start | LineType::Empty => break,
                LineType::Between | LineType::End => i -= 1,
            }
        }
        i
    }

    pub fn push_trailing_empty_line_if_needed(&mut self, text: &dyn TextSource) {
        if !self.window_text.is_empty()
            && self.window_text.as_bytes()[self.window_text.len() - 1] == b'\n'
            && self.buffer_start_index + self.window_text.len() == text.len()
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
        self.top_visible_line.hard_line_info.hard_line_no + no_of_hard_lines_passed
    }

    pub fn refresh_content_for_current_visible_window(
        &mut self,
        text: &dyn TextSource,
        width: usize,
        height: usize,
        wrap: bool,
    ) {
        self.window_text.clear();
        text.copy_lines(
            self.top_visible_line.hard_line_info.hard_line_no,
            height,
            &mut self.window_text,
        );
        self.render_lines.clear();
        self.no_of_hard_lines_queried = 0;
        if wrap {
            self.compute_line_starts_with_wrap_for_height(text, width, height);
        } else {
            self.compute_line_starts_with_no_wrap(text);
        }
    }

    pub fn refresh_to_append_content(
        &mut self,
        text: &dyn TextSource,
        new_hard_lines_created: usize,
        width: usize,
        height: usize,
        wrap: bool,
        cursor_index: usize,
    ) {
        let keep_len =
            self.top_visible_line.hard_line_info.start_idx_in_global_buf - self.buffer_start_index;
        self.window_text.truncate(keep_len);
        let buffer_before_append_len = self.window_text.len();
        text.copy_lines(
            self.top_visible_line.hard_line_info.hard_line_no,
            height + new_hard_lines_created,
            &mut self.window_text,
        );
        let truncate_render = self.top_visible_line.hard_line_info.pos_into_render_lines;
        self.render_lines.truncate(truncate_render);
        self.no_of_hard_lines_queried = 0;
        if wrap {
            let added_hard_lines = self.window_text[buffer_before_append_len..].lines().count();
            self.no_of_hard_lines_queried = added_hard_lines;
            self.wrap_next_offset = buffer_before_append_len;
            self.wrap_pending_line = None;
            let target =
                self.top_visible_line.pos_into_render_lines + height + new_hard_lines_created + 1;
            self.process_wrap_until(target, width, text.len());
            if cursor_index >= self.buffer_start_index {
                self.ensure_wrap_covers_offset(
                    cursor_index - self.buffer_start_index,
                    width,
                    height,
                    text.len(),
                );
            }
        } else {
            self.compute_extra_line_starts_with_no_wrap(text, buffer_before_append_len);
        }
    }

    pub fn visible_start_byte(&self) -> usize {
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

    pub fn get_query_range(
        &self,
        start: usize,
        text_len: usize,
        height: usize,
    ) -> std::ops::Range<usize> {
        let mut end = start;
        let mut render_lines_crossed = 0;
        let mut i = self.top_visible_line.pos_into_render_lines;
        while i < self.render_lines.len() && render_lines_crossed < height && end < text_len {
            end += self.render_lines[i].length;
            render_lines_crossed += 1;
            i += 1;
        }
        start..end
    }

    pub fn has_more_hard_lines(&self, text: &dyn TextSource) -> bool {
        let total_lines = text.line_count();
        self.top_visible_line.hard_line_info.hard_line_no + self.no_of_hard_lines_queried
            < total_lines
            && self.buffer_start_index + self.window_text.len() < text.len()
    }

    pub fn has_pending_wrap_content(&self, wrap: bool) -> bool {
        wrap && (self.wrap_pending_line.is_some() || self.wrap_next_offset < self.window_text.len())
    }

    pub fn has_more_render_lines_available(&self, text: &dyn TextSource, wrap: bool) -> bool {
        self.has_pending_wrap_content(wrap) || self.has_more_hard_lines(text)
    }

    pub fn ensure_wrap_covers_offset(
        &mut self,
        relative_offset: usize,
        width: usize,
        height: usize,
        text_len: usize,
    ) {
        while self.has_pending_wrap_content(true) {
            let covered = if relative_offset >= self.window_text.len() {
                !self.has_pending_wrap_content(true)
            } else {
                self.render_lines
                    .last()
                    .is_some_and(|line| line.start_in_buffer + line.length > relative_offset)
            };
            if covered {
                break;
            }
            let prev_len = self.render_lines.len();
            let step = height.max(1);
            self.process_wrap_until(prev_len.saturating_add(step), width, text_len);
            if self.render_lines.len() == prev_len {
                break;
            }
        }
    }

    pub fn fill_render_lines_for_viewport(
        &mut self,
        text: &dyn TextSource,
        width: usize,
        height: usize,
        wrap: bool,
    ) {
        let target = self.top_visible_line.pos_into_render_lines + height + 1;
        if wrap {
            if self.has_pending_wrap_content(true) && self.render_lines.len() < target {
                self.process_wrap_until(target, width, text.len());
            }
            while self.render_lines.len() < target && self.has_more_hard_lines(text) {
                let prev_buffer_len = self.window_text.len();
                let prev_render_len = self.render_lines.len();
                self.request_more_lines(text, width, height, true);
                if self.window_text.len() == prev_buffer_len
                    && self.render_lines.len() == prev_render_len
                {
                    break;
                }
            }
        } else {
            while self.render_lines.len() < target && self.has_more_hard_lines(text) {
                let prev_buffer_len = self.window_text.len();
                self.request_more_lines(text, width, height, false);
                if self.window_text.len() == prev_buffer_len {
                    break;
                }
            }
        }
    }

    pub fn request_more_lines(
        &mut self,
        text: &dyn TextSource,
        width: usize,
        height: usize,
        wrap: bool,
    ) {
        let previous_buffer_len = self.window_text.len();
        text.copy_lines(
            self.top_visible_line.hard_line_info.hard_line_no + self.no_of_hard_lines_queried,
            height,
            &mut self.window_text,
        );
        if wrap {
            if self.window_text.len() == previous_buffer_len {
                return;
            }
            let added_hard_lines = self.window_text[previous_buffer_len..].lines().count();
            self.no_of_hard_lines_queried += added_hard_lines;
            if self.wrap_pending_line.is_none() && self.wrap_next_offset > previous_buffer_len {
                self.wrap_next_offset = previous_buffer_len;
            }
            let target = self.top_visible_line.pos_into_render_lines + height + 1;
            self.process_wrap_until(target, width, text.len());
        } else {
            self.compute_extra_line_starts_with_no_wrap(text, previous_buffer_len);
        }
    }

    pub fn compute_line_starts_with_no_wrap(&mut self, text: &dyn TextSource) {
        self.render_lines.clear();
        if self.window_text.is_empty() {
            self.render_lines.push(TextEditorLine {
                start_in_buffer: 0,
                length: 0,
                line_type: LineType::Empty,
                width: 0,
            });
            self.no_of_hard_lines_queried = 0;
            return;
        }
        let mut offset = 0;
        let mut no_of_hard_lines = 0;
        let buffer = &self.window_text;
        for line in buffer.lines() {
            no_of_hard_lines += 1;
            let txt_line = TextEditorLine {
                start_in_buffer: offset,
                length: line.len(),
                line_type: LineType::Independent,
                width: fast_str_width(line),
            };
            self.render_lines.push(txt_line);
            offset += line.len();
            if offset < buffer.len() && buffer.as_bytes()[offset] == b'\n' {
                if let Some(last) = self.render_lines.last_mut() {
                    last.length += 1;
                }
                offset += 1;
            } else if offset < buffer.len() && buffer.as_bytes()[offset] == b'\r' {
                offset += 2;
                if let Some(last) = self.render_lines.last_mut() {
                    last.length += 2;
                }
            }
        }
        self.no_of_hard_lines_queried = no_of_hard_lines;
        self.push_trailing_empty_line_if_needed(text);
    }

    pub fn compute_line_starts_with_wrap(&mut self, text: &dyn TextSource, width: usize) {
        self.render_lines.clear();
        self.wrap_next_offset = 0;
        self.wrap_pending_line = None;
        if self.window_text.is_empty() {
            self.no_of_hard_lines_queried = 0;
            self.render_lines.push(TextEditorLine {
                start_in_buffer: 0,
                length: 0,
                line_type: LineType::Empty,
                width: 0,
            });
            return;
        }
        self.no_of_hard_lines_queried = self.window_text.lines().count();
        self.process_wrap_until(usize::MAX, width, text.len());
    }

    pub fn compute_line_starts_with_wrap_for_height(
        &mut self,
        text: &dyn TextSource,
        width: usize,
        height: usize,
    ) {
        self.render_lines.clear();
        self.wrap_next_offset = 0;
        self.wrap_pending_line = None;
        if self.window_text.is_empty() {
            self.no_of_hard_lines_queried = 0;
            self.render_lines.push(TextEditorLine {
                start_in_buffer: 0,
                length: 0,
                line_type: LineType::Empty,
                width: 0,
            });
            return;
        }
        self.no_of_hard_lines_queried = self.window_text.lines().count();
        let target = height.saturating_add(1).max(2);
        self.process_wrap_until(target, width, text.len());
    }

    /// Ensures the first wrapped hard line in `render_lines` has been wrapped all
    /// the way to its `LineType::End` row (needed when scrolling upward into the
    /// bottom row of a long wrapped line).
    pub fn ensure_first_hard_line_wrapped(&mut self, width: usize, text_len: usize) {
        while self.wrap_pending_line.is_some()
            && self
                .render_lines
                .first()
                .is_some_and(|l| matches!(l.line_type, LineType::Start))
            && !self
                .render_lines
                .iter()
                .any(|l| matches!(l.line_type, LineType::End))
        {
            let next_target = self.render_lines.len().saturating_add(64);
            let prev_len = self.render_lines.len();
            self.process_wrap_until(next_target, width, text_len);
            if self.render_lines.len() == prev_len {
                break;
            }
        }
    }

    fn append_ending_to_last_line(&mut self, ending_len: usize) {
        if ending_len > 0
            && let Some(last) = self.render_lines.last_mut()
        {
            last.length += ending_len;
        }
    }

    /// Returns a bounded slice end for greedy `FirstFit` wrapping so gigantic
    /// single lines (e.g. 100 KB minified JSON) only wrap the prefix needed to
    /// satisfy `needed_lines` instead of O(N^2) re-wrapping the entire tail.
    fn bounded_wrap_end(slice: &str, width: usize, needed_lines: usize) -> (usize, bool) {
        if needed_lines == usize::MAX {
            return (slice.len(), false);
        }
        // 4x UTF-8 expansion budget plus 4 extra lines of lookahead guarantees
        // greedy FirstFit emits identical lines for the first `needed_lines`.
        let budget = needed_lines
            .saturating_add(4)
            .saturating_mul(width.max(1))
            .saturating_mul(4)
            .max(2048);
        if slice.len() <= budget {
            return (slice.len(), false);
        }
        let mut end = slice.ceil_char_boundary(budget);
        // Extend to the next ASCII whitespace (within a small window) so we
        // don't split a word right at the lookahead boundary.
        let search_limit = slice.ceil_char_boundary((end + width.max(1) * 4).min(slice.len()));
        if let Some(rel) = slice[end..search_limit]
            .bytes()
            .position(|b| b == b' ' || b == b'\t')
        {
            end += rel + 1;
        }
        (end, end < slice.len())
    }

    /// Fast greedy word-wrapping for pure printable ASCII slices (0x20..=0x7e)
    /// that matches `textwrap::Options::new(width).wrap_algorithm(FirstFit).preserve_trailing_space(true)`
    /// without UAX #14 table lookups or `Vec<Cow<str>>` heap allocations.
    #[inline]
    fn is_printable_ascii(s: &str) -> bool {
        s.bytes().all(|b| (0x20..=0x7e).contains(&b))
    }

    #[allow(clippy::too_many_arguments)]
    fn wrap_pending_ascii_inline(
        &mut self,
        start: usize,
        slice_end: usize,
        content_end: usize,
        ending_len: usize,
        total_end: usize,
        width: usize,
        target_render_lines: usize,
        is_continuation: bool,
    ) {
        let bytes = &self.window_text.as_bytes()[start..slice_end];
        let len = bytes.len();
        let reaches_content_end = slice_end == content_end;
        let mut pos = 0usize;
        let mut piece_idx = 0usize;
        while pos < len && self.render_lines.len() < target_render_lines {
            let remaining = len - pos;
            let piece_len = if remaining <= width {
                if !reaches_content_end {
                    break;
                }
                remaining
            } else {
                let end_pos = pos + width;
                if bytes[end_pos] == b' ' {
                    width
                } else {
                    let mut break_at = None;
                    let mut i = end_pos;
                    while i > pos {
                        let prev = bytes[i - 1];
                        if prev == b' ' {
                            break_at = Some(i - pos);
                            break;
                        }
                        if prev == b'-' && i > pos + 1 && bytes[i - 2] != b' ' {
                            break_at = Some(i - pos);
                            break;
                        }
                        i -= 1;
                    }
                    break_at.unwrap_or(width)
                }
            };
            let next_pos = pos + piece_len;
            let is_last = reaches_content_end && next_pos >= len;
            let line_type = if !is_continuation && piece_idx == 0 && is_last {
                LineType::Independent
            } else if !is_continuation && piece_idx == 0 {
                LineType::Start
            } else if is_last {
                LineType::End
            } else {
                LineType::Between
            };
            self.render_lines.push(TextEditorLine {
                start_in_buffer: start + pos,
                length: piece_len,
                line_type,
                width: piece_len,
            });
            pos = next_pos;
            piece_idx += 1;
            self.wrap_next_offset = start + pos;
            if is_last {
                if ending_len > 0
                    && let Some(last) = self.render_lines.last_mut()
                {
                    last.length += ending_len;
                }
                self.wrap_next_offset = total_end;
                self.wrap_pending_line = None;
                return;
            }
        }
        if start + pos < content_end {
            self.wrap_pending_line = Some(WrapPendingLine {
                content_end,
                ending_len,
            });
            self.wrap_next_offset = start + pos;
        }
    }

    pub fn process_wrap_until(
        &mut self,
        target_render_lines: usize,
        width: usize,
        text_len: usize,
    ) {
        let width = width.max(1);
        while self.render_lines.len() < target_render_lines {
            let needed = target_render_lines.saturating_sub(self.render_lines.len());
            if let Some(pending) = self.wrap_pending_line {
                let start = self.wrap_next_offset;
                if start >= pending.content_end {
                    self.wrap_pending_line = None;
                    self.append_ending_to_last_line(pending.ending_len);
                    self.wrap_next_offset = pending.content_end + pending.ending_len;
                    continue;
                }
                let remaining = &self.window_text[start..pending.content_end];
                let (slice_len, truncated) = Self::bounded_wrap_end(remaining, width, needed);
                let sub = &remaining[..slice_len];
                if Self::is_printable_ascii(sub) {
                    let total_end = pending.content_end + pending.ending_len;
                    self.wrap_pending_ascii_inline(
                        start,
                        start + slice_len,
                        pending.content_end,
                        pending.ending_len,
                        total_end,
                        width,
                        target_render_lines,
                        true,
                    );
                    continue;
                }
                let options = Options::new(width)
                    .wrap_algorithm(WrapAlgorithm::FirstFit)
                    .preserve_trailing_space(true);
                let pieces: Vec<(usize, usize)> = wrap(sub, &options)
                    .into_iter()
                    .map(|line| (line.len(), fast_str_width(&line)))
                    .collect();
                if pieces.is_empty() {
                    self.wrap_pending_line = None;
                    self.append_ending_to_last_line(pending.ending_len);
                    self.wrap_next_offset = pending.content_end + pending.ending_len;
                    continue;
                }
                let total = pieces.len();
                let mut inner = start;
                for (i, &(len, piece_width)) in pieces.iter().enumerate() {
                    if self.render_lines.len() >= target_render_lines {
                        self.wrap_next_offset = inner;
                        break;
                    }
                    let is_last = !truncated && i + 1 == total;
                    let line_type = if is_last {
                        LineType::End
                    } else {
                        LineType::Between
                    };
                    self.render_lines.push(TextEditorLine {
                        start_in_buffer: inner,
                        length: len,
                        line_type,
                        width: piece_width,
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
            if start >= self.window_text.len() {
                break;
            }
            let rest = &self.window_text[start..];
            let Some(line) = rest.lines().next() else {
                break;
            };
            let content_len = line.len();
            let content_end = start + content_len;
            let (ending_len, total_end) =
                if self.window_text.as_bytes().get(content_end) == Some(&b'\n') {
                    (1, content_end + 1)
                } else if self.window_text.as_bytes().get(content_end) == Some(&b'\r') {
                    (2, content_end + 2)
                } else {
                    (0, content_end)
                };
            // Avoid computing full display width of gigantic lines that obviously exceed `width`.
            let line_str = &rest[..content_len];
            let obviously_wraps = content_len > width.saturating_mul(4);
            let line_width = if obviously_wraps {
                width + 1
            } else {
                fast_str_width(line_str)
            };
            if line_width <= width {
                self.render_lines.push(TextEditorLine {
                    start_in_buffer: start,
                    length: content_len + ending_len,
                    line_type: LineType::Independent,
                    width: line_width,
                });
                self.wrap_next_offset = total_end;
                continue;
            }

            let (slice_len, truncated) = Self::bounded_wrap_end(line_str, width, needed);
            if Self::is_printable_ascii(&line_str[..slice_len]) {
                self.wrap_pending_ascii_inline(
                    start,
                    start + slice_len,
                    content_end,
                    ending_len,
                    total_end,
                    width,
                    target_render_lines,
                    false,
                );
                continue;
            }
            let options = Options::new(width)
                .wrap_algorithm(WrapAlgorithm::FirstFit)
                .preserve_trailing_space(true);
            let pieces: Vec<(usize, usize)> = wrap(&line_str[..slice_len], &options)
                .into_iter()
                .map(|line| (line.len(), fast_str_width(&line)))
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
            for (i, &(len, piece_width)) in pieces.iter().enumerate() {
                if self.render_lines.len() >= target_render_lines {
                    self.wrap_pending_line = Some(WrapPendingLine {
                        content_end,
                        ending_len,
                    });
                    self.wrap_next_offset = inner;
                    break;
                }
                let is_last = !truncated && i + 1 == total;
                let line_type = if !truncated && total == 1 {
                    LineType::Independent
                } else if i == 0 {
                    LineType::Start
                } else if is_last {
                    LineType::End
                } else {
                    LineType::Between
                };
                self.render_lines.push(TextEditorLine {
                    start_in_buffer: inner,
                    length: len,
                    line_type,
                    width: piece_width,
                });
                inner += len;
                self.wrap_next_offset = inner;
                if is_last {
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
            if truncated && self.wrap_pending_line.is_none() {
                self.wrap_pending_line = Some(WrapPendingLine {
                    content_end,
                    ending_len,
                });
            }
        }
        if self.wrap_pending_line.is_none() && self.wrap_next_offset >= self.window_text.len() {
            let eof = self.buffer_start_index + self.window_text.len() == text_len;
            if eof
                && !self.window_text.is_empty()
                && self.window_text.as_bytes()[self.window_text.len() - 1] == b'\n'
                && !self
                    .render_lines
                    .last()
                    .is_some_and(|line| matches!(line.line_type, LineType::Empty))
            {
                self.render_lines.push(TextEditorLine {
                    start_in_buffer: 0,
                    length: 0,
                    line_type: LineType::Empty,
                    width: 0,
                });
            }
        }
    }

    pub fn compute_extra_line_starts_with_no_wrap(
        &mut self,
        text: &dyn TextSource,
        previous_buffer_len: usize,
    ) {
        let mut offset = previous_buffer_len;
        let mut no_of_hard_lines = 0;
        let buffer = &self.window_text;
        let buf = &buffer[previous_buffer_len..];
        if buf.is_empty() {
            if self.render_lines.is_empty() {
                self.render_lines.push(TextEditorLine {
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
                width: fast_str_width(line),
            };
            self.render_lines.push(txt_line);
            offset += line.len();
            if offset < buffer.len() && buffer.as_bytes()[offset] == b'\n' {
                if let Some(last) = self.render_lines.last_mut() {
                    last.length += 1;
                }
                offset += 1;
            } else if offset < buffer.len() && buffer.as_bytes()[offset] == b'\r' {
                offset += 2;
                if let Some(last) = self.render_lines.last_mut() {
                    last.length += 2;
                }
            }
        }
        self.no_of_hard_lines_queried += no_of_hard_lines;
        self.push_trailing_empty_line_if_needed(text);
    }
}
