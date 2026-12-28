use textwrap::{Options, WrapAlgorithm, wrap};

use crate::text::{TextSource, fast_str_width};

use super::{LineType, TextEditorLine, Viewport, WrapPendingLine};

#[derive(Clone, Copy)]
struct AsciiWrapSpan {
    start: usize,
    slice_end: usize,
    content_end: usize,
    ending_len: usize,
    total_end: usize,
}

impl Viewport {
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

    pub(super) fn push_trailing_empty_line_if_needed(&mut self, text: &dyn TextSource) {
        self.push_trailing_empty_line_for_len(text.len());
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

    pub fn compute_line_starts_with_wrap(&mut self, text: &dyn TextSource) {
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
        self.process_wrap_until(usize::MAX, text.len());
    }

    pub(super) fn compute_line_starts_with_wrap_for_height(&mut self, text: &dyn TextSource) {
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
        let target = self.height.saturating_add(1).max(2);
        self.process_wrap_until(target, text.len());
    }

    /// Ensures the first wrapped hard line in `render_lines` has been wrapped all
    /// the way to its `LineType::End` row (needed when scrolling upward into the
    /// bottom row of a long wrapped line).
    pub(super) fn ensure_first_hard_line_wrapped(&mut self, text_len: usize) {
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
            self.process_wrap_until(next_target, text_len);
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
        pieces: &mut Vec<(usize, usize)>,
    ) -> bool {
        let options = Options::new(width)
            .wrap_algorithm(WrapAlgorithm::FirstFit)
            .preserve_trailing_space(true);
        loop {
            pieces.clear();
            pieces.extend(
                wrap(&slice[..slice_len], &options)
                    .into_iter()
                    .map(|line| (line.len(), fast_str_width(&line))),
            );
            if !truncated {
                return false;
            }
            if pieces.len() >= 2 {
                pieces.pop();
                return true;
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

    pub(super) fn process_wrap_until(&mut self, target_render_lines: usize, text_len: usize) {
        let width = self.width.max(1);
        let mut pieces: Vec<(usize, usize)> = Vec::new();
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
                let still_truncated = Self::wrap_non_ascii_bounded(
                    remaining,
                    width,
                    slice_len,
                    truncated,
                    &mut pieces,
                );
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
                width.saturating_add(1)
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
            let still_truncated =
                Self::wrap_non_ascii_bounded(line_str, width, slice_len, truncated, &mut pieces);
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

    pub(super) fn compute_extra_line_starts_with_no_wrap(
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
