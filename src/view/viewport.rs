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

#[derive(Clone, Copy)]
struct AsciiWrapSpan {
    start: usize,
    slice_end: usize,
    content_end: usize,
    ending_len: usize,
    total_end: usize,
}

/// Windowed render-line viewport used by the document editor.
///
/// The viewport keeps only the visible window of hard lines and wrapped render
/// lines so very large files can be laid out lazily. Cursor position is owned by
/// `BufferView`; this struct owns layout geometry and horizontal/vertical screen
/// offsets.
#[derive(Debug, Default, PartialEq, Eq)]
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

    fn push_trailing_empty_line_for_len(&mut self, text_len: usize) {
        if self.window_text.ends_with('\n')
            && self
                .buffer_start_index
                .saturating_add(self.window_text.len())
                == text_len
            && !self
                .render_lines
                .last()
                .is_some_and(|line| matches!(line.line_type, LineType::Empty))
        {
            self.render_lines.push(TextEditorLine {
                start_in_buffer: self.window_text.len(),
                length: 0,
                line_type: LineType::Empty,
                width: 0,
            });
        }
    }

    pub fn push_trailing_empty_line_if_needed(&mut self, text: &dyn TextSource) {
        self.push_trailing_empty_line_for_len(text.len());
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
            height.saturating_add(new_hard_lines_created),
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
            let target = self
                .top_visible_line
                .pos_into_render_lines
                .saturating_add(height)
                .saturating_add(new_hard_lines_created)
                .saturating_add(1);
            self.process_wrap_until(target, width, text.len());
            if cursor_index >= self.buffer_start_index {
                self.ensure_wrap_covers_offset(
                    cursor_index - self.buffer_start_index,
                    width,
                    height,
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

    #[must_use]
    pub fn query_range(
        &self,
        start: usize,
        text_len: usize,
        height: usize,
    ) -> std::ops::Range<usize> {
        let start = start.min(text_len);
        let mut end = start;
        let mut render_lines_crossed = 0;
        let mut i = self.top_visible_line.pos_into_render_lines;
        while i < self.render_lines.len() && render_lines_crossed < height && end < text_len {
            end = end
                .saturating_add(self.render_lines[i].length)
                .min(text_len);
            render_lines_crossed += 1;
            i += 1;
        }
        start..end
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

    #[must_use]
    pub fn has_pending_wrap_content(&self, wrap: bool) -> bool {
        wrap && (self.wrap_pending_line.is_some() || self.wrap_next_offset < self.window_text.len())
    }

    #[must_use]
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
            let covered = relative_offset < self.window_text.len()
                && self.render_lines.last().is_some_and(|line| {
                    line.start_in_buffer.saturating_add(line.length) > relative_offset
                });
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
        let target = self
            .top_visible_line
            .pos_into_render_lines
            .saturating_add(height)
            .saturating_add(1);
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
            self.top_visible_line
                .hard_line_info
                .hard_line_no
                .saturating_add(self.no_of_hard_lines_queried),
            height,
            &mut self.window_text,
        );
        if wrap {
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
                .saturating_add(height)
                .saturating_add(1);
            self.process_wrap_until(target, width, text.len());
        } else {
            self.compute_extra_line_starts_with_no_wrap(text, previous_buffer_len);
        }
    }

    fn scan_no_wrap_from(&mut self, text: &dyn TextSource, start_offset: usize) -> usize {
        let buffer = &self.window_text;
        let bytes = buffer.as_bytes();
        let mut offset = start_offset;
        let mut hard_lines = 0usize;
        for line in buffer[start_offset..].lines() {
            hard_lines += 1;
            let mut length = line.len();
            let line_start = offset;
            offset = offset.saturating_add(length);
            if bytes.get(offset) == Some(&b'\n') {
                length = length.saturating_add(1);
                offset = offset.saturating_add(1);
            } else if bytes.get(offset..offset.saturating_add(2)) == Some(b"\r\n") {
                length = length.saturating_add(2);
                offset = offset.saturating_add(2);
            }
            self.render_lines.push(TextEditorLine {
                start_in_buffer: line_start,
                length,
                line_type: LineType::Independent,
                width: fast_str_width(line),
            });
        }
        self.push_trailing_empty_line_if_needed(text);
        hard_lines
    }

    pub fn compute_line_starts_with_no_wrap(&mut self, text: &dyn TextSource) {
        self.render_lines.clear();
        self.wrap_next_offset = self.window_text.len();
        self.wrap_pending_line = None;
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
        self.no_of_hard_lines_queried = self.scan_no_wrap_from(text, 0);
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
        let search_limit = slice.ceil_char_boundary(
            end.saturating_add(width.max(1).saturating_mul(4))
                .min(slice.len()),
        );
        if let Some(rel) = slice[end..search_limit]
            .bytes()
            .position(|b| b == b' ' || b == b'\t')
        {
            end += rel + 1;
        }
        (end, end < slice.len())
    }

    /// Wraps a prefix of `slice` using `textwrap` (`FirstFit`, preserving trailing
    /// spaces). When `slice` is truncated at a bounded lookahead, expands the
    /// lookahead if fewer than 2 pieces were produced and drops the incomplete
    /// final piece when still truncated so no artificial mid-row break is emitted.
    fn wrap_non_ascii_bounded(
        slice: &str,
        width: usize,
        mut slice_len: usize,
        mut truncated: bool,
    ) -> (Vec<(usize, usize)>, bool) {
        let options = Options::new(width)
            .wrap_algorithm(WrapAlgorithm::FirstFit)
            .preserve_trailing_space(true);
        loop {
            let mut pieces: Vec<(usize, usize)> = wrap(&slice[..slice_len], &options)
                .into_iter()
                .map(|line| (line.len(), fast_str_width(&line)))
                .collect();
            if !truncated {
                return (pieces, false);
            }
            if pieces.len() >= 2 {
                pieces.pop();
                return (pieces, true);
            }
            let next_budget = slice_len
                .saturating_mul(2)
                .max(slice_len.saturating_add(4096));
            if next_budget >= slice.len() {
                slice_len = slice.len();
                truncated = false;
            } else {
                let mut next_end = slice.ceil_char_boundary(next_budget);
                let search_limit = slice.ceil_char_boundary(
                    next_end
                        .saturating_add(width.max(1).saturating_mul(4))
                        .min(slice.len()),
                );
                if let Some(rel) = slice[next_end..search_limit]
                    .bytes()
                    .position(|b| b == b' ' || b == b'\t')
                {
                    next_end += rel + 1;
                }
                slice_len = next_end;
                truncated = slice_len < slice.len();
            }
        }
    }

    /// Fast greedy word-wrapping for pure printable ASCII slices (0x20..=0x7e)
    /// that matches `textwrap::Options::new(width).wrap_algorithm(FirstFit).preserve_trailing_space(true)`
    /// without UAX #14 table lookups or `Vec<Cow<str>>` heap allocations.
    #[inline]
    fn is_printable_ascii(s: &str) -> bool {
        s.bytes().all(|b| (0x20..=0x7e).contains(&b))
    }

    fn wrap_pending_ascii_inline(
        &mut self,
        span: AsciiWrapSpan,
        width: usize,
        target_render_lines: usize,
        is_continuation: bool,
    ) {
        let AsciiWrapSpan {
            start,
            slice_end,
            content_end,
            ending_len,
            total_end,
        } = span;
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
                    let mut end = end_pos;
                    while end < len && bytes[end] == b' ' {
                        end += 1;
                    }
                    if end == len && !reaches_content_end {
                        if pos > 0 {
                            break;
                        }
                        let full_bytes = &self.window_text.as_bytes()[start..content_end];
                        while end < full_bytes.len() && full_bytes[end] == b' ' {
                            end += 1;
                        }
                    }
                    end - pos
                } else {
                    let mut break_at = None;
                    let mut i = end_pos;
                    while i > pos {
                        let prev = bytes[i - 1];
                        if prev == b' ' {
                            break_at = Some(i - pos);
                            break;
                        }
                        if prev == b'-' && bytes[i].is_ascii_alphanumeric() {
                            let prev_is_alnum = if i >= 2 {
                                bytes[i - 2].is_ascii_alphanumeric()
                            } else if is_continuation && start > 0 {
                                self.window_text.as_bytes()[start - 1].is_ascii_alphanumeric()
                            } else {
                                false
                            };
                            if prev_is_alnum {
                                break_at = Some(i - pos);
                                break;
                            }
                        }
                        i -= 1;
                    }
                    break_at.unwrap_or(width)
                }
            };
            let next_pos = pos + piece_len;
            let is_last = start + next_pos >= content_end;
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
                let buf_len = self.window_text.len();
                let start = self
                    .window_text
                    .floor_char_boundary(self.wrap_next_offset.min(buf_len));
                let content_end = self
                    .window_text
                    .floor_char_boundary(pending.content_end.min(buf_len));
                let total_end = content_end.saturating_add(pending.ending_len).min(buf_len);
                if start >= content_end {
                    self.wrap_pending_line = None;
                    self.append_ending_to_last_line(pending.ending_len);
                    self.wrap_next_offset = total_end;
                    continue;
                }
                let remaining = &self.window_text[start..content_end];
                let (slice_len, truncated) = Self::bounded_wrap_end(remaining, width, needed);
                let slice_len = remaining.floor_char_boundary(slice_len.min(remaining.len()));
                let sub = &remaining[..slice_len];
                if Self::is_printable_ascii(sub) {
                    self.wrap_pending_ascii_inline(
                        AsciiWrapSpan {
                            start,
                            slice_end: start.saturating_add(slice_len),
                            content_end,
                            ending_len: pending.ending_len,
                            total_end,
                        },
                        width,
                        target_render_lines,
                        true,
                    );
                    continue;
                }
                let (pieces, still_truncated) =
                    Self::wrap_non_ascii_bounded(remaining, width, slice_len, truncated);
                if pieces.is_empty() {
                    self.wrap_pending_line = None;
                    self.append_ending_to_last_line(pending.ending_len);
                    self.wrap_next_offset = total_end;
                    continue;
                }
                let total = pieces.len();
                let mut inner = start;
                for (i, &(len, piece_width)) in pieces.iter().enumerate() {
                    if self.render_lines.len() >= target_render_lines {
                        self.wrap_next_offset = inner;
                        break;
                    }
                    let is_last = !still_truncated && i + 1 == total;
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
                    inner = inner.saturating_add(len);
                    self.wrap_next_offset = inner;
                    if is_last {
                        self.append_ending_to_last_line(pending.ending_len);
                        self.wrap_next_offset = total_end;
                        self.wrap_pending_line = None;
                    } else if self.render_lines.len() >= target_render_lines {
                        break;
                    }
                }
                continue;
            }

            let buf_len = self.window_text.len();
            let start = self
                .window_text
                .floor_char_boundary(self.wrap_next_offset.min(buf_len));
            if start >= buf_len {
                break;
            }
            let rest = &self.window_text[start..];
            let Some(line) = rest.lines().next() else {
                break;
            };
            let content_len = line.len();
            let content_end = start.saturating_add(content_len);
            let bytes = self.window_text.as_bytes();
            let (ending_len, total_end) = if bytes.get(content_end) == Some(&b'\n') {
                (1, content_end.saturating_add(1))
            } else if bytes.get(content_end..content_end.saturating_add(2)) == Some(b"\r\n") {
                (2, content_end.saturating_add(2))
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
                    length: content_len.saturating_add(ending_len),
                    line_type: LineType::Independent,
                    width: line_width,
                });
                self.wrap_next_offset = total_end;
                continue;
            }

            let (slice_len, truncated) = Self::bounded_wrap_end(line_str, width, needed);
            let slice_len = line_str.floor_char_boundary(slice_len.min(line_str.len()));
            if Self::is_printable_ascii(&line_str[..slice_len]) {
                self.wrap_pending_ascii_inline(
                    AsciiWrapSpan {
                        start,
                        slice_end: start.saturating_add(slice_len),
                        content_end,
                        ending_len,
                        total_end,
                    },
                    width,
                    target_render_lines,
                    false,
                );
                continue;
            }
            let (pieces, still_truncated) =
                Self::wrap_non_ascii_bounded(line_str, width, slice_len, truncated);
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
                let is_last = !still_truncated && i + 1 == total;
                let line_type = if !still_truncated && total == 1 {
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
            if still_truncated && self.wrap_pending_line.is_none() {
                self.wrap_pending_line = Some(WrapPendingLine {
                    content_end,
                    ending_len,
                });
            }
        }
        if self.wrap_pending_line.is_none() && self.wrap_next_offset >= self.window_text.len() {
            self.push_trailing_empty_line_for_len(text_len);
        }
    }

    fn compute_extra_line_starts_with_no_wrap(
        &mut self,
        text: &dyn TextSource,
        previous_buffer_len: usize,
    ) {
        self.wrap_next_offset = self.window_text.len();
        self.wrap_pending_line = None;
        if previous_buffer_len >= self.window_text.len() {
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
        let added = self.scan_no_wrap_from(text, previous_buffer_len);
        self.no_of_hard_lines_queried = self.no_of_hard_lines_queried.saturating_add(added);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::ReadOnlyText;

    fn wrapped_pieces(vp: &Viewport) -> Vec<&str> {
        vp.render_lines
            .iter()
            .filter(|l| !matches!(l.line_type, LineType::Empty))
            .map(|l| &vp.window_text[l.start_in_buffer..l.start_in_buffer + l.length])
            .collect()
    }

    fn textwrap_first_fit_pieces(s: &str, width: usize) -> Vec<String> {
        let options = Options::new(width.max(1))
            .wrap_algorithm(WrapAlgorithm::FirstFit)
            .preserve_trailing_space(true);
        wrap(s, &options)
            .into_iter()
            .map(|c| c.into_owned())
            .collect()
    }

    #[test]
    fn refresh_to_append_content_empty_buffer_in_wrap_mode_keeps_empty_sentinel() {
        let initial = ReadOnlyText::new("hello world");
        let mut vp = Viewport::default();
        vp.refresh_content_for_current_visible_window(&initial, 5, 10, true);
        assert_eq!(vp.render_lines.len(), 2);

        let empty = ReadOnlyText::new("");
        vp.refresh_to_append_content(&empty, 0, 5, 10, true, 0);
        assert_eq!(vp.render_lines.len(), 1);
        assert_eq!(vp.render_lines[0].line_type, LineType::Empty);
        assert_eq!(vp.render_lines[0].start_in_buffer, 0);
        assert_eq!(vp.render_lines[0].length, 0);
        assert_eq!(vp.render_lines[0].width, 0);
    }

    #[test]
    fn refresh_to_append_content_handles_stale_offsets_and_utf8_boundaries() {
        let text = ReadOnlyText::new("日本語テスト");
        let mut vp = Viewport {
            window_text: "日本語".to_string(),
            buffer_start_index: 10,
            top_visible_line: TopVisibleLine {
                hard_line_info: HardLineInfo {
                    start_idx_in_global_buf: 5,
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };
        // Stale start_idx_in_global_buf < buffer_start_index must not underflow.
        vp.refresh_to_append_content(&text, 0, 10, 5, true, 0);
        assert!(!vp.render_lines.is_empty());

        // Stale start_idx_in_global_buf pointing inside a multi-byte char ('日' byte 1).
        vp.window_text = "日本語".to_string();
        vp.buffer_start_index = 0;
        vp.top_visible_line.hard_line_info.start_idx_in_global_buf = 1;
        vp.top_visible_line.hard_line_info.pos_into_render_lines = 0;
        vp.refresh_to_append_content(&text, 0, 10, 5, true, 0);
        assert!(!vp.render_lines.is_empty());
        assert_eq!(vp.window_text, "日本語テスト");
    }

    #[test]
    fn wrap_pending_ascii_inline_matches_textwrap_preserve_trailing_space() {
        let cases: &[(&str, &[usize])] = &[
            ("hello world", &[1, 3, 4, 5, 6, 10, 11]),
            ("hello   world", &[1, 4, 5, 6, 7, 8, 12, 13]),
            ("foo     bar     baz  ", &[3, 5, 6, 8, 10]),
            ("   foo bar", &[2, 3, 4, 5, 6, 7, 10]),
            ("       abc", &[3, 5, 7, 10]),
            ("foo-bar", &[1, 3, 4, 5, 6, 7]),
            ("--foo-bar", &[3, 5, 6, 9]),
            ("foo--bar", &[3, 5, 6, 8]),
            ("a-b-cdef", &[2, 4, 5, 8]),
            ("abcde-ghijk", &[5, 6]),
            ("foo- bar", &[3, 4, 5, 8]),
            ("foo-   bar", &[4, 5, 7]),
            ("abcdefgh   xyz", &[4, 5, 8]),
            ("abcdefghij   xyz", &[5]),
            ("a   b", &[1, 2, 3, 4, 5]),
        ];

        for &(sample, widths) in cases {
            let text = ReadOnlyText::new(sample);
            for &width in widths {
                let mut vp = Viewport {
                    window_text: sample.to_string(),
                    ..Default::default()
                };
                vp.compute_line_starts_with_wrap(&text, width);

                let actual: Vec<String> = wrapped_pieces(&vp)
                    .into_iter()
                    .map(str::to_string)
                    .collect();
                let expected = textwrap_first_fit_pieces(sample, width);
                assert_eq!(actual, expected, "mismatch for {sample:?} at width {width}");
                for line in &vp.render_lines {
                    let piece =
                        &vp.window_text[line.start_in_buffer..line.start_in_buffer + line.length];
                    assert_eq!(
                        line.width,
                        fast_str_width(piece),
                        "width mismatch for piece {piece:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn wrap_pending_ascii_inline_long_lines_and_bounded_chunks_match_textwrap() {
        // Exceeds the 2048-byte bounded_wrap_end threshold so wrapping spans multiple chunks.
        let mut long_line = String::new();
        for i in 0..500 {
            if i % 7 == 0 {
                long_line.push_str("alpha-beta   ");
            } else if i % 5 == 0 {
                long_line.push_str("supercalifragilistic ");
            } else {
                long_line.push_str("hello world ");
            }
        }
        let text = ReadOnlyText::new(&long_line);
        let width = 12;
        let mut vp = Viewport {
            window_text: long_line.clone(),
            ..Default::default()
        };
        vp.compute_line_starts_with_wrap_for_height(&text, width, 5);
        while vp.has_pending_wrap_content(true) {
            let next_target = vp.render_lines.len() + 7;
            vp.process_wrap_until(next_target, width, text.len());
        }

        let actual: Vec<String> = wrapped_pieces(&vp)
            .into_iter()
            .map(str::to_string)
            .collect();
        let expected = textwrap_first_fit_pieces(&long_line, width);
        assert_eq!(actual, expected);

        // Degenerate > 2048 space run must not loop infinitely and must stay on one piece.
        let space_run = format!("abc{}def", " ".repeat(3000));
        let space_text = ReadOnlyText::new(&space_run);
        let mut vp2 = Viewport {
            window_text: space_run.clone(),
            ..Default::default()
        };
        vp2.compute_line_starts_with_wrap_for_height(&space_text, 5, 1);
        while vp2.has_pending_wrap_content(true) {
            let next_target = vp2.render_lines.len() + 1;
            vp2.process_wrap_until(next_target, 5, space_text.len());
        }
        let actual2: Vec<String> = wrapped_pieces(&vp2)
            .into_iter()
            .map(str::to_string)
            .collect();
        assert_eq!(actual2, textwrap_first_fit_pieces(&space_run, 5));
    }

    #[test]
    fn non_ascii_bounded_wrap_matches_full_textwrap_without_broken_rows() {
        // Long non-ASCII line (> 2048 bytes) wrapped in small incremental steps.
        let long_unicode = "日本語 テスト café naïve résumé ".repeat(140);
        let text = ReadOnlyText::new(&long_unicode);
        let width = 10;
        let mut vp = Viewport {
            window_text: long_unicode.clone(),
            ..Default::default()
        };
        vp.compute_line_starts_with_wrap_for_height(&text, width, 3);
        while vp.has_pending_wrap_content(true) {
            let next_target = vp.render_lines.len() + 4;
            vp.process_wrap_until(next_target, width, text.len());
        }
        let actual: Vec<String> = wrapped_pieces(&vp)
            .into_iter()
            .map(str::to_string)
            .collect();
        let expected = textwrap_first_fit_pieces(&long_unicode, width);
        assert_eq!(actual, expected);

        // Long zero-width combining run exceeding 2048 bytes so initial bounded slice yields 1 piece.
        let combining_line = format!("e{} 日本語テスト", "\u{0301}".repeat(1500));
        let comb_text = ReadOnlyText::new(&combining_line);
        let mut vp2 = Viewport {
            window_text: combining_line.clone(),
            ..Default::default()
        };
        vp2.compute_line_starts_with_wrap_for_height(&comb_text, 6, 1);
        while vp2.has_pending_wrap_content(true) {
            let next_target = vp2.render_lines.len() + 2;
            vp2.process_wrap_until(next_target, 6, comb_text.len());
        }
        let actual2: Vec<String> = wrapped_pieces(&vp2)
            .into_iter()
            .map(str::to_string)
            .collect();
        assert_eq!(actual2, textwrap_first_fit_pieces(&combining_line, 6));
    }

    #[test]
    fn trailing_empty_line_start_in_buffer_equals_window_text_len() {
        let content = "first line\nsecond line\n";
        let text = ReadOnlyText::new(content);

        // No-wrap path (`push_trailing_empty_line_if_needed`)
        let mut vp_no_wrap = Viewport {
            window_text: content.to_string(),
            ..Default::default()
        };
        vp_no_wrap.compute_line_starts_with_no_wrap(&text);
        let last_no_wrap = vp_no_wrap.render_lines.last().unwrap();
        assert_eq!(last_no_wrap.line_type, LineType::Empty);
        assert_eq!(last_no_wrap.start_in_buffer, vp_no_wrap.window_text.len());

        // Wrap path (EOF branch in `process_wrap_until`)
        let mut vp_wrap = Viewport {
            window_text: content.to_string(),
            ..Default::default()
        };
        vp_wrap.compute_line_starts_with_wrap(&text, 6);
        let last_wrap = vp_wrap.render_lines.last().unwrap();
        assert_eq!(last_wrap.line_type, LineType::Empty);
        assert_eq!(last_wrap.start_in_buffer, vp_wrap.window_text.len());
    }

    #[test]
    fn snap_to_hard_line_start_guards_empty_and_out_of_bounds() {
        let empty_vp = Viewport::default();
        assert_eq!(empty_vp.snap_to_hard_line_start(0), 0);
        assert_eq!(empty_vp.snap_to_hard_line_start(10), 0);

        let text = ReadOnlyText::new("hello world");
        let mut vp = Viewport {
            window_text: "hello world".to_string(),
            ..Default::default()
        };
        vp.compute_line_starts_with_wrap(&text, 5);
        assert_eq!(vp.render_lines.len(), 2);
        assert_eq!(vp.snap_to_hard_line_start(1), 0);
        assert_eq!(vp.snap_to_hard_line_start(999), 0);
    }

    #[test]
    fn visible_start_byte_and_get_query_range_do_not_underflow_or_exceed_text_len() {
        let vp = Viewport {
            render_lines: vec![
                TextEditorLine {
                    start_in_buffer: 0,
                    length: 10,
                    line_type: LineType::Start,
                    width: 10,
                },
                TextEditorLine {
                    start_in_buffer: 10,
                    length: 10,
                    line_type: LineType::End,
                    width: 10,
                },
            ],
            // Inverted pos_into_render_lines < hard_line_info.pos_into_render_lines must not underflow.
            top_visible_line: TopVisibleLine {
                pos_into_render_lines: 0,
                hard_line_info: HardLineInfo {
                    start_idx_in_global_buf: 42,
                    hard_line_no: 3,
                    pos_into_render_lines: 1,
                },
            },
            ..Default::default()
        };
        assert_eq!(vp.visible_start_byte(), 42);

        // query_range must clamp end (and start) to text_len.
        assert_eq!(vp.query_range(5, 12, 10), 5..12);
        assert_eq!(vp.query_range(20, 12, 10), 12..12);
    }

    #[test]
    fn compute_line_starts_with_no_wrap_resets_stale_wrap_state() {
        let text = ReadOnlyText::new("abcdefghij\nklmn");
        let mut vp = Viewport {
            window_text: "abcdefghij\nklmn".to_string(),
            ..Default::default()
        };
        vp.compute_line_starts_with_wrap_for_height(&text, 3, 1);
        assert!(vp.wrap_pending_line.is_some());
        assert!(vp.wrap_next_offset < vp.window_text.len());

        vp.compute_line_starts_with_no_wrap(&text);
        assert!(vp.wrap_pending_line.is_none());
        assert_eq!(vp.wrap_next_offset, vp.window_text.len());
        assert!(!vp.has_pending_wrap_content(true));

        // Also verify empty buffer path resets wrap state.
        let empty = ReadOnlyText::new("");
        vp.wrap_pending_line = Some(WrapPendingLine {
            content_end: 5,
            ending_len: 1,
        });
        vp.wrap_next_offset = 2;
        vp.window_text.clear();
        vp.compute_line_starts_with_no_wrap(&empty);
        assert!(vp.wrap_pending_line.is_none());
        assert_eq!(vp.wrap_next_offset, 0);
    }
}
