use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthChar;

use super::{BufferView, LineLayout, RenderLine, RenderLineKind, first_nonblank_in_range};
use crate::text::{TextSource, fast_str_width};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Motion {
    Left,
    Right,
    Up,
    Down,
    LineStart,
    LineFirstNonBlank,
    LineEnd,
    DocumentStart(Option<usize>),
    DocumentEnd(Option<usize>),
    WordForward,
    WordForwardBig,
    WordBackward,
    WordBackwardBig,
    WordEnd,
    WordEndBig,
    PageUp,
    PageDown,
    HalfPageUp,
    HalfPageDown,
    ParagraphForward,
    ParagraphBackward,
    FindChar { ch: char, forward: bool, till: bool },
}

pub(super) fn apply_motion(
    view: &mut BufferView,
    text: &dyn TextSource,
    motion: Motion,
    count: usize,
) -> Option<LineLayout> {
    if text.is_empty() {
        view.cursor.index = 0;
        view.cursor.col_hint = 0;
        view.top_line = 0;
        view.left_col = 0;
        return None;
    }

    view.cursor.index = view.cursor.index.min(text.len());

    let layout = match motion {
        Motion::Left => {
            let layout = view.layout(text);
            let mut content = String::new();
            for _ in 0..count {
                let prev = view.cursor.index;
                move_left(view, text, &layout, &mut content);
                if view.cursor.index == prev {
                    break;
                }
            }
            sync_col_hint_with_layout(view, text, &layout);
            layout
        }
        Motion::Right => {
            let layout = view.layout(text);
            let mut content = String::new();
            for _ in 0..count {
                let prev = view.cursor.index;
                move_right(view, text, &layout, &mut content);
                if view.cursor.index == prev {
                    break;
                }
            }
            sync_col_hint_with_layout(view, text, &layout);
            layout
        }
        Motion::Up => move_vertical(view, text, false, count),
        Motion::Down => move_vertical(view, text, true, count),
        Motion::LineStart => {
            let layout = view.layout(text);
            let line_idx = view.cursor_line_index(&layout);
            if let Some(line) = layout.lines.get(line_idx) {
                view.cursor.index = line.start;
                view.cursor.col_hint = 0;
            }
            layout
        }
        Motion::LineFirstNonBlank => {
            let layout = view.layout(text);
            let line_idx = view.cursor_line_index(&layout);
            if let Some(line) = layout.lines.get(line_idx) {
                let content = layout.render_line_content(text, line);
                view.cursor.index = first_nonblank_in_range(&content, line.start);
                sync_col_hint_with_layout(view, text, &layout);
            }
            layout
        }
        Motion::LineEnd => {
            let layout = view.layout(text);
            let line_idx = view.cursor_line_index(&layout);
            if let Some(line) = layout.lines.get(line_idx) {
                view.cursor.index = last_grapheme_start_in_line(text, line);
                sync_col_hint_with_layout(view, text, &layout);
            }
            layout
        }
        Motion::DocumentStart(line_no) => {
            let layout = view.layout(text);
            let target_logical = line_no
                .map(|n| n.saturating_sub(1))
                .unwrap_or(0)
                .min(layout.lines.last().map(|l| l.logical_line).unwrap_or(0));
            if let Some(line) = layout
                .first_render_line_for_logical(target_logical)
                .and_then(|idx| layout.lines.get(idx))
            {
                let content = layout.render_line_content(text, line);
                view.cursor.index = first_nonblank_in_range(&content, line.start);
            }
            sync_col_hint_with_layout(view, text, &layout);
            layout
        }
        Motion::DocumentEnd(line_no) => {
            let layout = view.layout(text);
            let last_logical = layout.lines.last().map(|l| l.logical_line).unwrap_or(0);
            let target_logical = line_no
                .map(|n| n.saturating_sub(1))
                .unwrap_or(last_logical)
                .min(last_logical);
            if let Some(line) = layout
                .first_render_line_for_logical(target_logical)
                .and_then(|idx| layout.lines.get(idx))
            {
                let content = layout.render_line_content(text, line);
                view.cursor.index = first_nonblank_in_range(&content, line.start);
            }
            sync_col_hint_with_layout(view, text, &layout);
            layout
        }
        Motion::WordForward => word_motion(view, text, false, WordDirection::Forward, count),
        Motion::WordForwardBig => word_motion(view, text, true, WordDirection::Forward, count),
        Motion::WordBackward => word_motion(view, text, false, WordDirection::Backward, count),
        Motion::WordBackwardBig => word_motion(view, text, true, WordDirection::Backward, count),
        Motion::WordEnd => word_motion(view, text, false, WordDirection::End, count),
        Motion::WordEndBig => word_motion(view, text, true, WordDirection::End, count),
        Motion::PageUp => {
            let delta = count.saturating_mul(view.height.max(1));
            move_vertical(view, text, false, delta)
        }
        Motion::PageDown => {
            let delta = count.saturating_mul(view.height.max(1));
            move_vertical(view, text, true, delta)
        }
        Motion::HalfPageUp => {
            let delta = count.saturating_mul((view.height / 2).max(1));
            move_vertical(view, text, false, delta)
        }
        Motion::HalfPageDown => {
            let delta = count.saturating_mul((view.height / 2).max(1));
            move_vertical(view, text, true, delta)
        }
        Motion::ParagraphForward => {
            let (cur_line, _) = text.line_and_offset_at(view.cursor.index);
            let (_, target_offset) = compute_paragraph_motion(text, cur_line, true, count);
            view.cursor.index = target_offset;
            let layout = view.layout(text);
            sync_col_hint_with_layout(view, text, &layout);
            layout
        }
        Motion::ParagraphBackward => {
            let (cur_line, _) = text.line_and_offset_at(view.cursor.index);
            let (_, target_offset) = compute_paragraph_motion(text, cur_line, false, count);
            view.cursor.index = target_offset;
            let layout = view.layout(text);
            sync_col_hint_with_layout(view, text, &layout);
            layout
        }
        Motion::FindChar { ch, forward, till } => {
            let layout = view.layout(text);
            move_find_char(view, text, &layout, ch, forward, till, count);
            sync_col_hint_with_layout(view, text, &layout);
            layout
        }
    };
    Some(layout)
}

fn sync_col_hint_with_layout(view: &mut BufferView, text: &dyn TextSource, layout: &LineLayout) {
    let line_idx = view.cursor_line_index(layout);
    if let Some(line) = layout.lines.get(line_idx) {
        view.cursor.col_hint = view.cursor_col_in_line(text, line);
    } else {
        view.cursor.col_hint = 0;
    }
}

fn move_left(
    view: &mut BufferView,
    text: &dyn TextSource,
    layout: &LineLayout,
    content: &mut String,
) {
    let line_idx = view.cursor_line_index(layout);
    let Some(line) = layout.lines.get(line_idx) else {
        return;
    };
    content.clear();
    content.reserve(line.content_len);
    text.copy_range(line.start, line.content_end(), content);
    let raw_rel = view
        .cursor
        .index
        .clamp(line.start, line.content_end())
        .saturating_sub(line.start);
    let rel = content.floor_char_boundary(raw_rel.min(content.len()));
    if rel > 0 {
        let prev = content[..rel]
            .grapheme_indices(true)
            .next_back()
            .map(|(idx, _)| idx)
            .unwrap_or(0);
        view.cursor.index = line.start + prev;
        return;
    }
    if matches!(line.kind, RenderLineKind::Between | RenderLineKind::End)
        && let Some(prev_line) = line_idx.checked_sub(1).and_then(|i| layout.lines.get(i))
    {
        view.cursor.index = last_grapheme_start_in_line(text, prev_line);
    }
}

fn move_right(
    view: &mut BufferView,
    text: &dyn TextSource,
    layout: &LineLayout,
    content: &mut String,
) {
    let line_idx = view.cursor_line_index(layout);
    let Some(line) = layout.lines.get(line_idx) else {
        return;
    };
    content.clear();
    content.reserve(line.content_len);
    text.copy_range(line.start, line.content_end(), content);
    let raw_rel = view
        .cursor
        .index
        .clamp(line.start, line.content_end())
        .saturating_sub(line.start);
    let rel = content.floor_char_boundary(raw_rel.min(content.len()));
    let next = content[rel..]
        .grapheme_indices(true)
        .nth(1)
        .map(|(idx, _)| rel + idx);
    if let Some(next) = next {
        view.cursor.index = line.start + next;
        return;
    }
    if matches!(line.kind, RenderLineKind::Start | RenderLineKind::Between)
        && let Some(next_line) = layout.lines.get(line_idx.saturating_add(1))
    {
        view.cursor.index = next_line.start;
    }
}

fn move_vertical(
    view: &mut BufferView,
    text: &dyn TextSource,
    down: bool,
    steps: usize,
) -> LineLayout {
    let layout = view.layout(text);
    let current_idx = view.cursor_line_index(&layout);
    let max_idx = layout.lines.len().saturating_sub(1);
    let target_idx = if down {
        current_idx.saturating_add(steps).min(max_idx)
    } else {
        current_idx.saturating_sub(steps)
    };
    let Some(target) = layout.lines.get(target_idx) else {
        return layout;
    };
    let max_col = if target.content_len == 0 {
        0
    } else {
        target.width.saturating_sub(1)
    };
    let target_col = view.cursor.col_hint.min(max_col);
    view.cursor.index = index_at_col(text, target, target_col);
    layout
}

#[must_use]
pub fn index_at_col(text: &dyn TextSource, line: &RenderLine, target_col: usize) -> usize {
    if line.content_len == 0 {
        return line.start;
    }
    let mut content = String::with_capacity(line.content_len);
    text.copy_range(line.start, line.content_end(), &mut content);
    let mut col = 0usize;
    for (byte_idx, grapheme) in content.grapheme_indices(true) {
        let width = fast_str_width(grapheme);
        if width == 0 {
            if col >= target_col {
                return line.start + byte_idx;
            }
            continue;
        }
        if target_col < col + width {
            return line.start + byte_idx;
        }
        col += width;
    }
    content
        .grapheme_indices(true)
        .next_back()
        .map(|(idx, _)| line.start + idx)
        .unwrap_or(line.start)
}

#[must_use]
pub fn last_grapheme_start_in_line(text: &dyn TextSource, line: &RenderLine) -> usize {
    if line.content_len == 0 {
        return line.start;
    }
    let mut content = String::with_capacity(line.content_len);
    text.copy_range(line.start, line.content_end(), &mut content);
    content
        .grapheme_indices(true)
        .next_back()
        .map(|(idx, _)| line.start + idx)
        .unwrap_or(line.start)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WordDirection {
    Forward,
    Backward,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CharClass {
    Whitespace,
    Word,
    Punctuation,
}

#[inline]
fn char_class(ch: char, big: bool) -> CharClass {
    if ch.is_whitespace() {
        CharClass::Whitespace
    } else if big || ch.is_alphanumeric() || ch == '_' {
        CharClass::Word
    } else {
        CharClass::Punctuation
    }
}

#[inline]
fn is_combining_mark(ch: char) -> bool {
    !ch.is_whitespace() && !ch.is_control() && ch.width() == Some(0)
}

#[inline]
fn decode_first_utf8_char(bytes: &[u8]) -> Option<char> {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.chars().next(),
        Err(err) => {
            let valid = err.valid_up_to();
            if valid == 0 {
                return None;
            }
            std::str::from_utf8(&bytes[..valid]).ok()?.chars().next()
        }
    }
}

fn last_valid_cursor_index(text: &dyn TextSource) -> usize {
    let last_logical = text.line_count().saturating_sub(1);
    let start = text.line_start(last_logical);
    let content_end = text.line_content_end(last_logical);
    if content_end <= start {
        return start;
    }
    let mut content = String::with_capacity(content_end - start);
    text.copy_range(start, content_end, &mut content);
    content
        .grapheme_indices(true)
        .next_back()
        .map(|(idx, _)| start + idx)
        .unwrap_or(start)
}

/// Forward character cursor over a `TextSource` that reads pieces lazily without
/// copying the whole buffer.
struct ForwardCursor<'a> {
    text: &'a dyn TextSource,
    text_len: usize,
    offset: usize,
    chunk: &'a [u8],
    chunk_start: usize,
}

impl<'a> ForwardCursor<'a> {
    fn new(text: &'a dyn TextSource, start_offset: usize) -> Self {
        let text_len = text.len();
        let offset = start_offset.min(text_len);
        let mut cursor = Self {
            text,
            text_len,
            offset,
            chunk: &[],
            chunk_start: offset,
        };
        // Snap forward to a UTF-8 char boundary if needed.
        while cursor.offset < text_len {
            cursor.ensure_chunk();
            if cursor.chunk.is_empty() {
                break;
            }
            let rel = cursor.offset - cursor.chunk_start;
            if (cursor.chunk[rel] & 0xC0) != 0x80 {
                break;
            }
            cursor.offset += 1;
        }
        cursor
    }

    #[inline]
    fn ensure_chunk(&mut self) {
        if self.offset >= self.text_len {
            self.chunk = &[];
            return;
        }
        if self.offset < self.chunk_start || self.offset >= self.chunk_start + self.chunk.len() {
            self.chunk_start = self.offset;
            self.chunk = self.text.chunk_at(self.offset);
        }
    }

    #[inline]
    fn peek(&mut self) -> Option<(usize, char, usize)> {
        if self.offset >= self.text_len {
            return None;
        }
        self.ensure_chunk();
        let rel = self.offset - self.chunk_start;
        if rel >= self.chunk.len() {
            return None;
        }
        let b = self.chunk[rel];
        if b < 0x80 {
            return Some((self.offset, b as char, self.offset + 1));
        }
        let avail = self.chunk.len() - rel;
        let ch = if avail >= 4 || self.offset + avail >= self.text_len {
            let max_len = avail.min(4);
            decode_first_utf8_char(&self.chunk[rel..rel + max_len])?
        } else {
            let mut buf = [0u8; 4];
            let mut filled = 0usize;
            let mut pos = self.offset;
            while filled < 4 && pos < self.text_len {
                let chunk = self.text.chunk_at(pos);
                if chunk.is_empty() {
                    break;
                }
                let take = chunk.len().min(4 - filled);
                buf[filled..filled + take].copy_from_slice(&chunk[..take]);
                filled += take;
                pos += take;
            }
            decode_first_utf8_char(&buf[..filled])?
        };
        Some((self.offset, ch, self.offset + ch.len_utf8()))
    }

    #[inline]
    fn advance(&mut self) -> Option<(usize, char)> {
        let (pos, ch, next) = self.peek()?;
        self.offset = next;
        Some((pos, ch))
    }
}

/// Backward character cursor over a `TextSource` that reads pieces lazily without
/// copying the whole buffer.
struct BackwardCursor<'a> {
    text: &'a dyn TextSource,
    offset: usize,
    chunk: &'a [u8],
    chunk_start: usize,
}

impl<'a> BackwardCursor<'a> {
    fn new(text: &'a dyn TextSource, offset: usize) -> Self {
        let len = text.len();
        let mut off = offset.min(len);
        // Snap forward to char boundary to match `position(|(byte, _)| *byte >= offset)`.
        if off < len {
            let probe = ForwardCursor::new(text, off);
            off = probe.offset;
        }
        Self {
            text,
            offset: off,
            chunk: &[],
            chunk_start: off,
        }
    }

    #[inline]
    fn ensure_chunk(&mut self) {
        if self.offset == 0 {
            self.chunk = &[];
            return;
        }
        if self.offset <= self.chunk_start || self.offset > self.chunk_start + self.chunk.len() {
            self.chunk = self.text.chunk_ending_at(self.offset);
            self.chunk_start = self.offset.saturating_sub(self.chunk.len());
        }
    }

    /// Steps backward one char and returns `(char_start_offset, ch)`.
    #[inline]
    fn prev(&mut self) -> Option<(usize, char)> {
        if self.offset == 0 {
            return None;
        }
        self.ensure_chunk();
        let rel = self.offset - self.chunk_start;
        if rel == 0 {
            return None;
        }
        let last_b = self.chunk[rel - 1];
        if last_b < 0x80 {
            self.offset -= 1;
            return Some((self.offset, last_b as char));
        }
        let mut start = rel - 1;
        while start > 0 && (self.chunk[start] & 0xC0) == 0x80 {
            start -= 1;
        }
        if (self.chunk[start] & 0xC0) != 0x80 {
            let s = std::str::from_utf8(&self.chunk[start..rel]).ok()?;
            let ch = s.chars().next()?;
            self.offset = self.chunk_start + start;
            return Some((self.offset, ch));
        }
        // Character spans across a chunk boundary; gather up to 4 bytes backward.
        let mut buf = [0u8; 4];
        let mut idx = 4usize;
        let mut pos = self.offset;
        while idx > 0 && pos > 0 {
            let chunk = self.text.chunk_ending_at(pos);
            if chunk.is_empty() {
                break;
            }
            let b = chunk[chunk.len() - 1];
            idx -= 1;
            buf[idx] = b;
            pos -= 1;
            if (b & 0xC0) != 0x80 {
                break;
            }
        }
        let s = std::str::from_utf8(&buf[idx..]).ok()?;
        let ch = s.chars().next()?;
        self.offset = pos;
        Some((self.offset, ch))
    }
}

#[must_use]
pub fn compute_word_motion(
    text: &dyn TextSource,
    start_offset: usize,
    big: bool,
    direction: WordDirection,
    count: usize,
) -> usize {
    let len = text.len();
    if len == 0 {
        return 0;
    }
    let mut current = start_offset.min(len);
    for _ in 0..count.max(1) {
        let next = match direction {
            WordDirection::Forward => word_forward_streaming(text, current, big),
            WordDirection::Backward => word_backward_streaming(text, current, big),
            WordDirection::End => word_end_streaming(text, current, big),
        };
        if next == current {
            break;
        }
        current = next;
    }
    if current >= len {
        if text.chunk_ending_at(len).last() == Some(&b'\n') {
            len
        } else {
            last_valid_cursor_index(text)
        }
    } else {
        current
    }
}

fn word_motion(
    view: &mut BufferView,
    text: &dyn TextSource,
    big: bool,
    direction: WordDirection,
    count: usize,
) -> LineLayout {
    view.cursor.index = compute_word_motion(text, view.cursor.index, big, direction, count);
    view.cursor.col_hint = 0;
    let layout = view.layout(text);
    sync_col_hint_with_layout(view, text, &layout);
    layout
}

fn word_forward_streaming(text: &dyn TextSource, offset: usize, big: bool) -> usize {
    let mut cursor = ForwardCursor::new(text, offset);
    let Some((_, first_ch)) = cursor.advance() else {
        return text.len();
    };
    let class = char_class(first_ch, big);
    if class != CharClass::Whitespace {
        while let Some((_, ch, _)) = cursor.peek() {
            if !is_combining_mark(ch) && char_class(ch, big) != class {
                break;
            }
            cursor.advance();
        }
    }
    while let Some((_, ch, _)) = cursor.peek() {
        if char_class(ch, big) != CharClass::Whitespace {
            break;
        }
        cursor.advance();
    }
    cursor.peek().map_or_else(|| text.len(), |(pos, _, _)| pos)
}

fn word_backward_streaming(text: &dyn TextSource, offset: usize, big: bool) -> usize {
    if offset == 0 {
        return 0;
    }
    let mut cursor = BackwardCursor::new(text, offset);
    let Some(mut cur) = cursor.prev() else {
        return 0;
    };
    while char_class(cur.1, big) == CharClass::Whitespace {
        match cursor.prev() {
            Some(prev) => cur = prev,
            None => return 0,
        }
    }
    // Step back past any trailing combining marks to determine the base char's class.
    while is_combining_mark(cur.1) {
        match cursor.prev() {
            Some(prev) if char_class(prev.1, big) != CharClass::Whitespace => cur = prev,
            _ => return cur.0,
        }
    }
    let class = char_class(cur.1, big);
    while let Some(mut prev) = cursor.prev() {
        if is_combining_mark(prev.1) {
            let mut base = prev;
            while is_combining_mark(base.1) {
                match cursor.prev() {
                    Some(p) if char_class(p.1, big) != CharClass::Whitespace => base = p,
                    _ => {
                        if char_class(base.1, big) == class {
                            cur = base;
                        }
                        return cur.0;
                    }
                }
            }
            prev = base;
        }
        if char_class(prev.1, big) != class {
            break;
        }
        cur = prev;
    }
    cur.0
}

fn word_end_streaming(text: &dyn TextSource, offset: usize, big: bool) -> usize {
    let mut cursor = ForwardCursor::new(text, offset);
    let Some((first_pos, first_ch, next_off)) = cursor.peek() else {
        return text.len();
    };
    let class = char_class(first_ch, big);
    if class != CharClass::Whitespace {
        cursor.offset = next_off;
        while let Some((_, ch, _)) = cursor.peek() {
            if !is_combining_mark(ch) {
                break;
            }
            cursor.advance();
        }
        let at_end = match cursor.peek() {
            Some((_, next_ch, _)) => char_class(next_ch, big) != class,
            None => true,
        };
        if !at_end {
            // Stay starting from `first_pos` so we scan to the end of this word.
            cursor.offset = first_pos;
        }
    }
    while let Some((_, ch, _)) = cursor.peek() {
        if char_class(ch, big) != CharClass::Whitespace {
            break;
        }
        cursor.advance();
    }
    let Some((mut last_pos, start_ch)) = cursor.advance() else {
        return text.len();
    };
    let class = char_class(start_ch, big);
    while let Some((pos, ch, _)) = cursor.peek() {
        if is_combining_mark(ch) {
            cursor.advance();
            continue;
        }
        if char_class(ch, big) != class {
            break;
        }
        last_pos = pos;
        cursor.advance();
    }
    last_pos
}

fn is_logical_line_blank(text: &dyn TextSource, logical: usize) -> bool {
    let start = text.line_start(logical);
    let end = text.line_content_end(logical);
    let mut pos = start;
    while pos < end {
        let chunk = text.chunk_at(pos);
        if chunk.is_empty() {
            break;
        }
        let take = chunk.len().min(end - pos);
        let slice = &chunk[..take];
        if slice.is_ascii() {
            if slice.iter().any(|b| !b.is_ascii_whitespace()) {
                return false;
            }
            pos += take;
        } else {
            let mut cursor = ForwardCursor::new(text, pos);
            while let Some((char_pos, ch)) = cursor.advance() {
                if char_pos >= end {
                    break;
                }
                if !ch.is_whitespace() {
                    return false;
                }
            }
            return true;
        }
    }
    true
}

/// Computes the target `(logical_line, byte_offset)` for `{` / `}` paragraph motions
/// without laying out the document.
#[must_use]
pub fn compute_paragraph_motion(
    text: &dyn TextSource,
    current_logical: usize,
    forward: bool,
    count: usize,
) -> (usize, usize) {
    let last_logical = text.line_count().saturating_sub(1);
    let mut line = current_logical.min(last_logical);
    for _ in 0..count.max(1) {
        let prev = line;
        line = if forward {
            (line.saturating_add(1)..=last_logical)
                .find(|&logical| is_logical_line_blank(text, logical))
                .unwrap_or(last_logical)
        } else {
            (0..line)
                .rev()
                .find(|&logical| is_logical_line_blank(text, logical))
                .unwrap_or(0)
        };
        if line == prev {
            break;
        }
    }
    (line, text.line_start(line))
}

/// Finds the relative byte offset within `content` for `f`/`F`/`t`/`T` motions
/// without allocating a character vector.
#[must_use]
pub fn compute_find_char_in_str(
    content: &str,
    rel: usize,
    ch: char,
    forward: bool,
    till: bool,
    count: usize,
) -> usize {
    let orig_rel = content.floor_char_boundary(rel.min(content.len()));
    let mut search_pos = orig_rel;
    let mut last_match = None;

    for _ in 0..count.max(1) {
        if forward {
            let Some(cur_grapheme) = content[search_pos..].graphemes(true).next() else {
                break;
            };
            let search_start = search_pos + cur_grapheme.len();
            if search_start >= content.len() {
                break;
            }
            if let Some(found_rel) = content[search_start..].find(ch) {
                let match_byte = search_start + found_rel;
                last_match = Some(match_byte);
                search_pos = match_byte;
            } else {
                break;
            }
        } else if let Some(match_byte) = content[..search_pos].rfind(ch) {
            last_match = Some(match_byte);
            search_pos = match_byte;
        } else {
            break;
        }
    }

    let Some(match_byte) = last_match else {
        return orig_rel;
    };

    if till {
        if forward {
            content[..match_byte]
                .grapheme_indices(true)
                .next_back()
                .map(|(i, _)| i)
                .unwrap_or(match_byte)
        } else {
            content[match_byte..]
                .grapheme_indices(true)
                .nth(1)
                .map(|(i, _)| match_byte + i)
                .unwrap_or(match_byte)
        }
    } else {
        let match_end = match_byte + ch.len_utf8();
        content[..match_end]
            .grapheme_indices(true)
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or(match_byte)
    }
}

fn move_find_char(
    view: &mut BufferView,
    text: &dyn TextSource,
    layout: &LineLayout,
    ch: char,
    forward: bool,
    till: bool,
    count: usize,
) {
    let line_idx = view.cursor_line_index(layout);
    let Some(line) = layout.lines.get(line_idx) else {
        return;
    };
    let content = layout.render_line_content(text, line);
    let rel = view
        .cursor
        .index
        .clamp(line.start, line.content_end())
        .saturating_sub(line.start);
    let target_rel = compute_find_char_in_str(&content, rel, ch, forward, till, count);
    view.cursor.index = line.start + target_rel;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::ReadOnlyText;
    use crate::view::BufferView;

    fn apply(
        text: &str,
        width: usize,
        height: usize,
        wrap: bool,
        motions: &[(Motion, usize)],
    ) -> (BufferView, ReadOnlyText) {
        let text = ReadOnlyText::new(text);
        let mut view = BufferView::new(width, height, wrap);
        for (motion, count) in motions {
            view.apply_motion(&text, *motion, *count);
        }
        (view, text)
    }

    #[test]
    fn basic_cursor_motion_stays_in_bounds() {
        let (view, _) = apply(
            "abc\ndefgh\n",
            20,
            5,
            false,
            &[
                (Motion::Right, 20),
                (Motion::Down, 5),
                (Motion::Left, 1),
                (Motion::LineStart, 1),
                (Motion::LineEnd, 1),
            ],
        );
        // Last line is empty after trailing newline.
        assert_eq!(view.cursor.index, 10);
    }

    #[test]
    fn vertical_motion_preserves_desired_column() {
        let (view, text) = apply(
            "abcdef\nxy\n123456\n",
            20,
            5,
            false,
            &[
                (Motion::LineStart, 1),
                (Motion::Right, 3),
                (Motion::Down, 1),
                (Motion::Down, 1),
            ],
        );
        assert_eq!(view.cursor.index, 13); // '4' in 123456
        let (_, col) = view.cursor_display_pos(&text);
        assert_eq!(col, 3);
    }

    #[test]
    fn word_motions_move_across_lines() {
        let (view, _) = apply(
            "one two\nthree\n",
            40,
            5,
            false,
            &[(Motion::WordForward, 1)],
        );
        assert_eq!(view.cursor.index, 4);
        let (view, _) = apply(
            "one two\nthree\n",
            40,
            5,
            false,
            &[(Motion::WordForward, 2)],
        );
        assert_eq!(view.cursor.index, 8);
        let (view, _) = apply(
            "one two\nthree\n",
            40,
            5,
            false,
            &[(Motion::WordForward, 2), (Motion::WordBackward, 1)],
        );
        assert_eq!(view.cursor.index, 4);
        let (view, _) = apply("one two\nthree\n", 40, 5, false, &[(Motion::WordEnd, 1)]);
        assert_eq!(view.cursor.index, 2);
    }

    #[test]
    fn document_motions_and_counts() {
        let (view, _) = apply(
            "alpha\nbeta\ngamma\n",
            20,
            2,
            false,
            &[(Motion::DocumentEnd(None), 1), (Motion::Down, 1)],
        );
        // G lands on the trailing empty line? No: last logical line is gamma
        // because trailing newline produces line 3; G goes to line 3 (empty).
        assert_eq!(view.cursor.index, 17);
        let (view, _) = apply(
            "alpha\nbeta\ngamma\n",
            20,
            2,
            false,
            &[(Motion::DocumentEnd(Some(2)), 1)],
        );
        assert_eq!(view.cursor.index, 6);
        let (view, _) = apply(
            "alpha\nbeta\n",
            20,
            2,
            false,
            &[(Motion::DocumentStart(None), 1)],
        );
        assert_eq!(view.cursor.index, 0);
    }

    #[test]
    fn page_motion_scrolls_viewport() {
        let long = (0..30)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (view, text) = apply(&long, 20, 5, false, &[(Motion::PageDown, 1)]);
        assert_eq!(view.cursor.index, text.line_start(5));
        assert!(view.top_line > 0);
    }

    #[test]
    fn find_char_motions() {
        let text = ReadOnlyText::new("abracadabra");
        let mut view = BufferView::new(40, 5, false);
        view.apply_motion(
            &text,
            Motion::FindChar {
                ch: 'a',
                forward: true,
                till: false,
            },
            1,
        );
        assert_eq!(view.cursor.index, 3);
        view.cursor.index = 0;
        view.apply_motion(
            &text,
            Motion::FindChar {
                ch: 'a',
                forward: true,
                till: true,
            },
            1,
        );
        assert_eq!(view.cursor.index, 2);
        view.cursor.index = 5;
        view.apply_motion(
            &text,
            Motion::FindChar {
                ch: 'a',
                forward: false,
                till: false,
            },
            1,
        );
        assert_eq!(view.cursor.index, 3);
    }

    #[test]
    fn paragraph_motions_jump_between_blank_lines() {
        let text = ReadOnlyText::new(
            "alpha
beta

gamma
delta
",
        );
        let mut view = BufferView::new(40, 5, false);
        view.apply_motion(&text, Motion::ParagraphForward, 1);
        assert_eq!(view.cursor.index, text.line_start(2));
        view.cursor.index = text.line_start(3);
        view.apply_motion(&text, Motion::ParagraphBackward, 1);
        assert_eq!(view.cursor.index, text.line_start(2));
    }

    #[test]
    fn search_moves_and_wraps() {
        use crate::text::SearchDirection;
        let text = ReadOnlyText::new("one two one");
        let mut view = BufferView::new(40, 5, true);
        assert!(view.search(&text, "one", SearchDirection::Forward));
        assert_eq!(view.cursor.index, 8);
        assert!(view.search(&text, "one", SearchDirection::Forward));
        assert_eq!(view.cursor.index, 0);
        view.cursor.index = 8;
        assert!(view.search(&text, "two", SearchDirection::Backward));
        assert_eq!(view.cursor.index, 4);
        assert!(!view.search(&text, "missing", SearchDirection::Forward));
    }

    #[test]
    fn wrap_moves_horizontally_across_display_lines() {
        let text = ReadOnlyText::new("abcdefghij");
        let mut view = BufferView::new(4, 3, true);
        view.apply_motion(&text, Motion::Right, 1);
        assert_eq!(view.cursor.index, 1);
        view.apply_motion(&text, Motion::Right, 3);
        assert_eq!(view.cursor.index, 4);
        assert_eq!(view.cursor_display_pos(&text).0, 1);
        view.apply_motion(&text, Motion::Left, 1);
        assert_eq!(view.cursor.index, 3);
    }

    #[test]
    fn vertical_motions_handle_extreme_counts_without_overflow_or_inversion() {
        let text = ReadOnlyText::new("line0\nline1\nline2\nline3\nline4");
        let last_line_start = text.line_start(4);
        let extreme_counts = [usize::MAX, isize::MIN as usize, isize::MAX as usize];

        for count in extreme_counts {
            for motion in [Motion::Down, Motion::PageDown, Motion::HalfPageDown] {
                let mut view = BufferView::new(20, 3, false);
                view.cursor.index = text.line_start(1);
                view.apply_motion(&text, motion, count);
                assert_eq!(
                    view.cursor.index, last_line_start,
                    "{motion:?} with count={count} should clamp to last line"
                );
            }

            for motion in [Motion::Up, Motion::PageUp, Motion::HalfPageUp] {
                let mut view = BufferView::new(20, 3, false);
                view.cursor.index = text.line_start(3);
                view.apply_motion(&text, motion, count);
                assert_eq!(
                    view.cursor.index, 0,
                    "{motion:?} with count={count} should clamp to first line"
                );
            }
        }
    }

    #[test]
    fn huge_counts_exit_early_without_hanging() {
        let text = ReadOnlyText::new("alpha beta\n\ngamma delta");
        let huge = 999_999_999usize;

        let mut view = BufferView::new(40, 5, false);
        view.apply_motion(&text, Motion::Right, huge);
        assert_eq!(view.cursor.index, 9); // 'a' at end of "alpha beta"

        view.apply_motion(&text, Motion::Left, huge);
        assert_eq!(view.cursor.index, 0);

        view.apply_motion(&text, Motion::WordForward, huge);
        assert_eq!(view.cursor.index, text.len() - 1);

        view.apply_motion(&text, Motion::WordBackward, huge);
        assert_eq!(view.cursor.index, 0);

        view.apply_motion(&text, Motion::WordEnd, huge);
        assert_eq!(view.cursor.index, text.len() - 1);

        view.cursor.index = 0;
        view.apply_motion(&text, Motion::ParagraphForward, huge);
        assert_eq!(view.cursor.index, text.line_start(2));

        view.apply_motion(&text, Motion::ParagraphBackward, huge);
        assert_eq!(view.cursor.index, 0);
    }

    #[test]
    fn large_non_ascii_word_motion_is_linear_and_respects_combining_marks() {
        // Large non-ASCII buffer: O(N^2) ForwardCursor::peek would stall for seconds.
        let non_ascii = "日本語の単語 ".repeat(20_000);
        let text = ReadOnlyText::new(non_ascii);
        let start = std::time::Instant::now();
        let next = compute_word_motion(&text, 0, false, WordDirection::Forward, 1);
        let end = compute_word_motion(&text, 0, false, WordDirection::End, 1);
        assert!(next > 0);
        assert!(end > 0 && end < next);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "word motion on large non-ASCII buffer should be O(word_len), took {:?}",
            start.elapsed()
        );

        // Combining marks: "cafe\u{0301} bar"
        let combined = ReadOnlyText::new("cafe\u{0301} bar");
        // 'c'(0) 'a'(1) 'f'(2) 'e'(3) '\u{0301}'(4..6) ' '(6) 'b'(7) 'a'(8) 'r'(9)
        assert_eq!(
            compute_word_motion(&combined, 0, false, WordDirection::Forward, 1),
            7
        );
        // WordEnd lands on 'e' (3), start of grapheme "e\u{0301}", not on '\u{0301}' (4).
        assert_eq!(
            compute_word_motion(&combined, 0, false, WordDirection::End, 1),
            3
        );
        // Second WordEnd from 'e' (3) moves past the space to 'r' (9).
        assert_eq!(
            compute_word_motion(&combined, 3, false, WordDirection::End, 1),
            9
        );
        // WordBackward from 'b' (7) goes all the way to 'c' (0).
        assert_eq!(
            compute_word_motion(&combined, 7, false, WordDirection::Backward, 1),
            0
        );

        // Punctuation with combining mark followed by alphanumeric word: "!\u{0301}abc"
        let punct = ReadOnlyText::new("!\u{0301}abc");
        // '!'(0) '\u{0301}'(1..3) 'a'(3) 'b'(4) 'c'(5)
        assert_eq!(
            compute_word_motion(&punct, 4, false, WordDirection::Backward, 1),
            3
        );
        assert_eq!(
            compute_word_motion(&punct, 3, false, WordDirection::Backward, 1),
            0
        );
    }

    #[test]
    fn cursors_decode_utf8_split_across_chunks() {
        struct SingleByteChunks(ReadOnlyText);

        impl TextSource for SingleByteChunks {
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
                let bytes = self.0.text().as_bytes();
                let end = (offset + 1).min(bytes.len());
                &bytes[offset.min(bytes.len())..end]
            }
            fn chunk_ending_at(&self, end_offset: usize) -> &[u8] {
                let bytes = self.0.text().as_bytes();
                let end = end_offset.min(bytes.len());
                let start = end.saturating_sub(1);
                &bytes[start..end]
            }
        }

        let src = SingleByteChunks(ReadOnlyText::new("漢😀 ok"));
        let ok_offset = "漢😀 ".len();
        assert_eq!(
            compute_word_motion(&src, 0, true, WordDirection::Forward, 1),
            ok_offset
        );
        assert_eq!(
            compute_word_motion(&src, ok_offset, true, WordDirection::Backward, 1),
            0
        );
    }

    #[test]
    fn find_char_till_with_count_and_graphemes() {
        // 2tx advances to before the 2nd 'x'
        assert_eq!(compute_find_char_in_str("axbxc", 0, 'x', true, true, 2), 2);
        // 2Tx advances backward to after the 2nd 'x' from the right
        assert_eq!(compute_find_char_in_str("axbxc", 4, 'x', false, true, 2), 2);

        // tx on "e\u{0301}x" lands on 'e' (0), not '\u{0301}' (1)
        assert_eq!(
            compute_find_char_in_str("e\u{0301}x", 0, 'x', true, true, 1),
            0
        );
        // tx on "ae\u{0301}x" from 'a' (0) lands on 'e' (1), not '\u{0301}' (2)
        assert_eq!(
            compute_find_char_in_str("ae\u{0301}x", 0, 'x', true, true, 1),
            1
        );
        // Tx on "x\u{0301}y" from 'y' (3) lands on 'y' (3), stepping over full grapheme "x\u{0301}"
        assert_eq!(
            compute_find_char_in_str("x\u{0301}y", 3, 'x', false, true, 1),
            3
        );
    }

    #[test]
    fn horizontal_motion_does_not_panic_on_unclamped_mid_utf8_cursor() {
        let text = ReadOnlyText::new("a漢b");
        let mut view = BufferView::new(20, 5, false);
        view.cursor.index = 2; // mid-UTF-8 byte inside '漢'
        view.apply_motion(&text, Motion::Left, 1);
        assert_eq!(view.cursor.index, 0);

        view.cursor.index = 2;
        view.apply_motion(&text, Motion::Right, 1);
        assert_eq!(view.cursor.index, 4); // 'b'
    }

    #[test]
    fn index_at_col_zero_width_tabs_land_at_start() {
        let tab_foo = ReadOnlyText::new("\tfoo");
        let layout = LineLayout::compute(&tab_foo, 20, false);
        assert_eq!(index_at_col(&tab_foo, &layout.lines[0], 0), 0);

        let two_tabs = ReadOnlyText::new("\t\t");
        let layout = LineLayout::compute(&two_tabs, 20, false);
        assert_eq!(index_at_col(&two_tabs, &layout.lines[0], 0), 0);
    }

    #[test]
    fn is_logical_line_blank_handles_chunk_split_unicode_whitespace() {
        struct SingleByteChunks(ReadOnlyText);

        impl TextSource for SingleByteChunks {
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
                let bytes = self.0.text().as_bytes();
                let end = (offset + 1).min(bytes.len());
                &bytes[offset.min(bytes.len())..end]
            }
            fn chunk_ending_at(&self, end_offset: usize) -> &[u8] {
                let bytes = self.0.text().as_bytes();
                let end = end_offset.min(bytes.len());
                let start = end.saturating_sub(1);
                &bytes[start..end]
            }
        }

        // Line 1: NBSP (\u{00A0}, 2 bytes) + ideographic space (\u{3000}, 3 bytes)
        let src = SingleByteChunks(ReadOnlyText::new("alpha\n\u{00A0}\u{3000}\nbeta\n"));
        assert!(is_logical_line_blank(&src, 1));
        assert!(!is_logical_line_blank(&src, 0));
        assert!(!is_logical_line_blank(&src, 2));
        // Paragraph motion lands on line 1 when jumping forward from line 0.
        assert_eq!(compute_paragraph_motion(&src, 0, true, 1).0, 1);

        // Non-blank Unicode char split across chunks must return false.
        let non_blank = SingleByteChunks(ReadOnlyText::new("alpha\n\u{00A0}漢\nbeta\n"));
        assert!(!is_logical_line_blank(&non_blank, 1));
    }

    #[test]
    fn half_page_horizontal_left_and_index_at_col_edge_cases() {
        // HalfPageDown / HalfPageUp with normal count use height / 2 (not % or *).
        let long = (0..20)
            .map(|i| format!("line{i:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (view, text) = apply(&long, 20, 6, false, &[(Motion::HalfPageDown, 1)]);
        assert_eq!(view.cursor.index, text.line_start(3));
        let (view, text) = apply(
            &long,
            20,
            6,
            false,
            &[
                (Motion::DocumentStart(Some(10)), 1),
                (Motion::HalfPageUp, 1),
            ],
        );
        assert_eq!(view.cursor.index, text.line_start(6));

        // move_left on a non-first line with prev > 0 exercises line.start + prev.
        let (view, text) = apply(
            "first\nabcde\n",
            20,
            5,
            false,
            &[(Motion::Down, 1), (Motion::Right, 3), (Motion::Left, 1)],
        );
        assert_eq!(view.cursor.index, text.line_start(1) + 2);

        // index_at_col with real zero-width graphemes (U+200B) on a non-first line,
        // plus target_col past line end.
        let zw = ReadOnlyText::new("first\n\u{200b}foo\na\u{200b}b\nxy");
        let layout = LineLayout::compute(&zw, 20, false);
        assert_eq!(index_at_col(&zw, &layout.lines[1], 0), zw.line_start(1));
        assert_eq!(index_at_col(&zw, &layout.lines[2], 1), zw.line_start(2) + 1);
        assert_eq!(
            index_at_col(&zw, &layout.lines[3], 10),
            zw.line_start(3) + 1
        );
    }

    #[test]
    fn cursors_handle_multibyte_chunks_eof_utf8_and_nonzero_backward_targets() {
        struct FixedChunks {
            inner: ReadOnlyText,
            chunk_size: usize,
        }

        impl TextSource for FixedChunks {
            fn len(&self) -> usize {
                self.inner.len()
            }
            fn line_count(&self) -> usize {
                self.inner.line_count()
            }
            fn line_start(&self, line: usize) -> usize {
                self.inner.line_start(line)
            }
            fn line_end(&self, line: usize) -> usize {
                self.inner.line_end(line)
            }
            fn line_content_end(&self, line: usize) -> usize {
                self.inner.line_content_end(line)
            }
            fn copy_range(&self, start: usize, end: usize, out: &mut String) {
                self.inner.copy_range(start, end, out);
            }
            fn chunk_at(&self, offset: usize) -> &[u8] {
                let bytes = self.inner.text().as_bytes();
                let start = offset.min(bytes.len());
                let end = (start + self.chunk_size).min(bytes.len());
                &bytes[start..end]
            }
            fn chunk_ending_at(&self, end_offset: usize) -> &[u8] {
                let bytes = self.inner.text().as_bytes();
                let end = end_offset.min(bytes.len());
                let start = end.saturating_sub(self.chunk_size);
                &bytes[start..end]
            }
        }

        // Contiguous non-zero backward targets across multi-byte UTF-8 chars.
        let contig = ReadOnlyText::new("xx 漢😀 ok");
        let han_off = "xx ".len();
        let ok_off = "xx 漢😀 ".len();
        assert_eq!(
            compute_word_motion(&contig, ok_off, true, WordDirection::Backward, 1),
            han_off
        );
        // 2-byte UTF-8 char at exact EOF with rel > 0 (avail < 4).
        let eof_utf8 = ReadOnlyText::new("ab café");
        assert_eq!(
            compute_word_motion(&eof_utf8, 0, false, WordDirection::End, 2),
            "ab caf".len()
        );

        // 1-byte chunks with non-zero backward target (kills broken cross-chunk decoding).
        let one_byte = FixedChunks {
            inner: ReadOnlyText::new("xx 漢😀 ok"),
            chunk_size: 1,
        };
        assert_eq!(
            compute_word_motion(&one_byte, ok_off, true, WordDirection::Backward, 1),
            han_off
        );

        // 2-byte chunks split 3-byte/4-byte UTF-8 across chunk boundaries and test chunk_start > 1.
        let two_byte = FixedChunks {
            inner: ReadOnlyText::new("abcd 漢😀 efgh"),
            chunk_size: 2,
        };
        let two_han = "abcd ".len();
        let two_efgh = "abcd 漢😀 ".len();
        assert_eq!(
            compute_word_motion(&two_byte, two_han, true, WordDirection::Forward, 1),
            two_efgh
        );
        assert_eq!(
            compute_word_motion(&two_byte, two_efgh, true, WordDirection::Backward, 1),
            two_han
        );

        // Rewind cursor.offset < cursor.chunk_start inside word_end_streaming via combining mark.
        let rewind_src = FixedChunks {
            inner: ReadOnlyText::new("ab e\u{0301}fg"),
            chunk_size: 2,
        };
        assert_eq!(
            compute_word_motion(&rewind_src, 3, false, WordDirection::End, 1),
            "ab e\u{0301}f".len()
        );

        // Chunk-size=3 followed by chunk-size=3 on 2-byte-split UTF-8 (tests 4 - filled).
        let three_byte = FixedChunks {
            inner: ReadOnlyText::new("aa漢bb ok"),
            chunk_size: 3,
        };
        assert_eq!(
            compute_word_motion(&three_byte, 0, false, WordDirection::Forward, 1),
            "aa漢bb ".len()
        );

        // WordBackward combining-mark edge cases (after space and mid-word).
        let standalone_mark = ReadOnlyText::new("x \u{0301} abc");
        assert_eq!(
            compute_word_motion(
                &standalone_mark,
                "x \u{0301} ".len(),
                false,
                WordDirection::Backward,
                1
            ),
            "x ".len()
        );
        let mark_before_word = ReadOnlyText::new("x \u{0301}a z");
        assert_eq!(
            compute_word_motion(
                &mark_before_word,
                "x \u{0301}a ".len(),
                false,
                WordDirection::Backward,
                1
            ),
            "x \u{0301}".len()
        );
        let mark_before_punct = ReadOnlyText::new("x \u{0301}! z");
        assert_eq!(
            compute_word_motion(
                &mark_before_punct,
                "x \u{0301}! ".len(),
                false,
                WordDirection::Backward,
                1
            ),
            "x ".len()
        );
        let mid_word_mark = ReadOnlyText::new("xx a\u{0301}bc");
        assert_eq!(
            compute_word_motion(
                &mid_word_mark,
                "xx a\u{0301}b".len(),
                false,
                WordDirection::Backward,
                1
            ),
            "xx ".len()
        );

        // ASCII whitespace-only blank lines (single chunk & multi-chunk).
        let ascii_blank = ReadOnlyText::new("alpha\n   \nbeta\n");
        assert!(is_logical_line_blank(&ascii_blank, 1));
        assert_eq!(compute_paragraph_motion(&ascii_blank, 0, true, 1).0, 1);

        let chunked_ascii = FixedChunks {
            inner: ReadOnlyText::new("alpha\n    x\nbeta\n"),
            chunk_size: 2,
        };
        assert!(!is_logical_line_blank(&chunked_ascii, 1));
    }
}
