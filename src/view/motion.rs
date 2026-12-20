use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::{BufferView, RenderLine, RenderLineKind, first_nonblank_in_range, layout::LineLayout};
use crate::text::TextSource;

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
) {
    if text.is_empty() {
        view.cursor.index = 0;
        view.cursor.col_hint = 0;
        view.top_line = 0;
        view.left_col = 0;
        return;
    }

    view.cursor.index = view.cursor.index.min(text.len());

    match motion {
        Motion::Left => {
            for _ in 0..count {
                move_left(view, text);
            }
            sync_col_hint(view, text);
        }
        Motion::Right => {
            for _ in 0..count {
                move_right(view, text);
            }
            sync_col_hint(view, text);
        }
        Motion::Up => {
            move_vertical(view, text, -(count as isize));
        }
        Motion::Down => {
            move_vertical(view, text, count as isize);
        }
        Motion::LineStart => {
            let layout = view.layout(text);
            let line_idx = view.cursor_line_index(&layout);
            let line = layout.lines[line_idx];
            view.cursor.index = line.start;
            view.cursor.col_hint = 0;
        }
        Motion::LineFirstNonBlank => {
            let layout = view.layout(text);
            let line_idx = view.cursor_line_index(&layout);
            let line = layout.lines[line_idx];
            let content = layout.render_line_content(text, &line);
            view.cursor.index = first_nonblank_in_range(&content, line.start);
            sync_col_hint(view, text);
        }
        Motion::LineEnd => {
            let layout = view.layout(text);
            let line_idx = view.cursor_line_index(&layout);
            let line = layout.lines[line_idx];
            view.cursor.index = last_grapheme_start_in_line(text, &line);
            sync_col_hint(view, text);
        }
        Motion::DocumentStart(line_no) => {
            let layout = view.layout(text);
            let target_logical = line_no
                .map(|n| n.saturating_sub(1))
                .unwrap_or(0)
                .min(layout.lines.last().map(|l| l.logical_line).unwrap_or(0));
            if let Some(render_idx) = layout.first_render_line_for_logical(target_logical) {
                let line = layout.lines[render_idx];
                let content = layout.render_line_content(text, &line);
                view.cursor.index = first_nonblank_in_range(&content, line.start);
            }
            sync_col_hint(view, text);
        }
        Motion::DocumentEnd(line_no) => {
            let layout = view.layout(text);
            let last_logical = layout.lines.last().map(|l| l.logical_line).unwrap_or(0);
            let target_logical = line_no
                .map(|n| n.saturating_sub(1))
                .unwrap_or(last_logical)
                .min(last_logical);
            if let Some(render_idx) = layout.first_render_line_for_logical(target_logical) {
                let line = layout.lines[render_idx];
                let content = layout.render_line_content(text, &line);
                view.cursor.index = first_nonblank_in_range(&content, line.start);
            }
            sync_col_hint(view, text);
        }
        Motion::WordForward => word_motion(view, text, false, WordDirection::Forward, count),
        Motion::WordForwardBig => word_motion(view, text, true, WordDirection::Forward, count),
        Motion::WordBackward => word_motion(view, text, false, WordDirection::Backward, count),
        Motion::WordBackwardBig => word_motion(view, text, true, WordDirection::Backward, count),
        Motion::WordEnd => word_motion(view, text, false, WordDirection::End, count),
        Motion::WordEndBig => word_motion(view, text, true, WordDirection::End, count),
        Motion::PageUp => {
            let delta = count.saturating_mul(view.height.max(1));
            move_vertical(view, text, -(delta as isize));
        }
        Motion::PageDown => {
            let delta = count.saturating_mul(view.height.max(1));
            move_vertical(view, text, delta as isize);
        }
        Motion::HalfPageUp => {
            let delta = count.saturating_mul((view.height / 2).max(1));
            move_vertical(view, text, -(delta as isize));
        }
        Motion::HalfPageDown => {
            let delta = count.saturating_mul((view.height / 2).max(1));
            move_vertical(view, text, delta as isize);
        }
        Motion::ParagraphForward => {
            for _ in 0..count {
                move_paragraph(view, text, true);
            }
            sync_col_hint(view, text);
        }
        Motion::ParagraphBackward => {
            for _ in 0..count {
                move_paragraph(view, text, false);
            }
            sync_col_hint(view, text);
        }
        Motion::FindChar { ch, forward, till } => {
            for _ in 0..count {
                move_find_char(view, text, ch, forward, till);
            }
            sync_col_hint(view, text);
        }
    }
}

fn sync_col_hint(view: &mut BufferView, text: &dyn TextSource) {
    let layout = view.layout(text);
    let line_idx = view.cursor_line_index(&layout);
    let line = layout.lines[line_idx];
    view.cursor.col_hint = view.cursor_col_in_line(text, &line);
}

fn move_left(view: &mut BufferView, text: &dyn TextSource) {
    let layout = view.layout(text);
    let line_idx = view.cursor_line_index(&layout);
    let line = layout.lines[line_idx];
    let content = layout.render_line_content(text, &line);
    let rel = view
        .cursor
        .index
        .clamp(line.start, line.content_end())
        .saturating_sub(line.start);
    if rel > 0 {
        let prev = content[..rel]
            .grapheme_indices(true)
            .next_back()
            .map(|(idx, _)| idx)
            .unwrap_or(0);
        view.cursor.index = line.start + prev;
        return;
    }
    if matches!(line.kind, RenderLineKind::Between | RenderLineKind::End) && line_idx > 0 {
        let prev_line = layout.lines[line_idx - 1];
        view.cursor.index = last_grapheme_start_in_line(text, &prev_line);
    }
}

fn move_right(view: &mut BufferView, text: &dyn TextSource) {
    let layout = view.layout(text);
    let line_idx = view.cursor_line_index(&layout);
    let line = layout.lines[line_idx];
    let content = layout.render_line_content(text, &line);
    let rel = view
        .cursor
        .index
        .clamp(line.start, line.content_end())
        .saturating_sub(line.start);
    let next = content[rel..]
        .grapheme_indices(true)
        .nth(1)
        .map(|(idx, _)| rel + idx);
    if let Some(next) = next {
        view.cursor.index = line.start + next;
        return;
    }
    if matches!(line.kind, RenderLineKind::Start | RenderLineKind::Between)
        && line_idx + 1 < layout.lines.len()
    {
        view.cursor.index = layout.lines[line_idx + 1].start;
    }
}

fn move_vertical(view: &mut BufferView, text: &dyn TextSource, delta: isize) {
    let layout = view.layout(text);
    let current_idx = view.cursor_line_index(&layout);
    let max_idx = layout.lines.len().saturating_sub(1) as isize;
    let target_idx = (current_idx as isize + delta).clamp(0, max_idx) as usize;
    let target = layout.lines[target_idx];
    let max_col = if target.content_len == 0 {
        0
    } else {
        target.width.saturating_sub(1)
    };
    let target_col = view.cursor.col_hint.min(max_col);
    view.cursor.index = index_at_col(text, &target, target_col);
}

pub fn index_at_col(text: &dyn TextSource, line: &RenderLine, target_col: usize) -> usize {
    if line.content_len == 0 {
        return line.start;
    }
    let mut content = String::new();
    text.copy_range(line.start, line.content_end(), &mut content);
    let mut col = 0usize;
    for (byte_idx, grapheme) in content.grapheme_indices(true) {
        let width = grapheme.width();
        if width == 0 {
            continue;
        }
        if target_col < col + width {
            return line.start + byte_idx;
        }
        col += width;
    }
    last_grapheme_start_in_line(text, line)
}

pub fn last_grapheme_start_in_line(text: &dyn TextSource, line: &RenderLine) -> usize {
    if line.content_len == 0 {
        return line.start;
    }
    let mut content = String::new();
    text.copy_range(line.start, line.content_end(), &mut content);
    content
        .grapheme_indices(true)
        .next_back()
        .map(|(idx, _)| line.start + idx)
        .unwrap_or(line.start)
}

enum WordDirection {
    Forward,
    Backward,
    End,
}

fn char_class(ch: char, big: bool) -> u8 {
    if ch.is_whitespace() {
        0
    } else if big || ch.is_alphanumeric() || ch == '_' {
        1
    } else {
        2
    }
}

fn last_valid_cursor_index(text: &dyn TextSource) -> usize {
    let layout = LineLayout::compute(text, 1, false);
    let last_line = layout.lines.last().copied().unwrap_or(RenderLine {
        start: 0,
        content_len: 0,
        ending_len: 0,
        width: 0,
        kind: RenderLineKind::Empty,
        logical_line: 0,
    });
    last_grapheme_start_in_line(text, &last_line)
}

fn word_motion(
    view: &mut BufferView,
    text: &dyn TextSource,
    big: bool,
    direction: WordDirection,
    count: usize,
) {
    let source = text.to_text();
    let chars: Vec<(usize, char)> = source.char_indices().collect();
    if chars.is_empty() {
        view.cursor.index = 0;
        return;
    }
    let mut current = view.cursor.index.min(source.len());
    for _ in 0..count {
        current = match direction {
            WordDirection::Forward => word_forward(&chars, &source, current, big),
            WordDirection::Backward => word_backward(&chars, &source, current, big),
            WordDirection::End => word_end(&chars, &source, current, big),
        };
    }
    if current >= source.len() {
        if source.ends_with('\n') {
            view.cursor.index = source.len();
        } else {
            view.cursor.index = last_valid_cursor_index(text);
        }
    } else {
        view.cursor.index = current;
    }
    view.cursor.col_hint = 0;
    sync_col_hint(view, text);
}

fn word_forward(chars: &[(usize, char)], source: &str, offset: usize, big: bool) -> usize {
    let mut i = chars
        .iter()
        .position(|(byte, _)| *byte >= offset)
        .unwrap_or(chars.len());
    if i >= chars.len() {
        return source.len();
    }
    let class = char_class(chars[i].1, big);
    if class != 0 {
        while i < chars.len() && char_class(chars[i].1, big) == class {
            i += 1;
        }
    }
    while i < chars.len() && char_class(chars[i].1, big) == 0 {
        i += 1;
    }
    if i < chars.len() {
        chars[i].0
    } else {
        source.len()
    }
}

fn word_backward(chars: &[(usize, char)], source: &str, offset: usize, big: bool) -> usize {
    if offset == 0 {
        return 0;
    }
    let mut idx = chars
        .iter()
        .position(|(byte, _)| *byte >= offset)
        .unwrap_or(chars.len());
    if idx >= chars.len() {
        idx = chars.len();
    }
    idx = idx.saturating_sub(1);
    while idx > 0 && char_class(chars[idx].1, big) == 0 {
        idx -= 1;
    }
    if char_class(chars[idx].1, big) == 0 {
        return 0;
    }
    let class = char_class(chars[idx].1, big);
    while idx > 0 && char_class(chars[idx - 1].1, big) == class {
        idx -= 1;
    }
    let _ = source;
    chars[idx].0
}

fn word_end(chars: &[(usize, char)], source: &str, offset: usize, big: bool) -> usize {
    let mut idx = chars
        .iter()
        .position(|(byte, _)| *byte >= offset)
        .unwrap_or(chars.len());
    if idx >= chars.len() {
        return source.len();
    }
    let class = char_class(chars[idx].1, big);
    if class != 0 {
        let at_end = idx + 1 >= chars.len() || char_class(chars[idx + 1].1, big) != class;
        if at_end {
            idx += 1;
        }
    }
    while idx < chars.len() && char_class(chars[idx].1, big) == 0 {
        idx += 1;
    }
    if idx >= chars.len() {
        return source.len();
    }
    let class = char_class(chars[idx].1, big);
    while idx + 1 < chars.len() && char_class(chars[idx + 1].1, big) == class {
        idx += 1;
    }
    chars[idx].0
}

fn move_paragraph(view: &mut BufferView, text: &dyn TextSource, forward: bool) {
    let layout = view.layout(text);
    let current_line_idx = view.cursor_line_index(&layout);
    let current_logical = layout.lines[current_line_idx].logical_line;
    let last_logical = layout.lines.last().map(|l| l.logical_line).unwrap_or(0);
    let is_blank = |logical: usize| -> bool {
        let start = text.line_start(logical);
        let end = text.line_content_end(logical);
        let mut line = String::new();
        text.copy_range(start, end, &mut line);
        line.chars().all(char::is_whitespace)
    };
    if forward {
        let mut target = None;
        for logical in current_logical.saturating_add(1)..=last_logical {
            if is_blank(logical) {
                target = Some(logical);
                break;
            }
        }
        let logical = target.unwrap_or(last_logical);
        let render_idx = layout
            .first_render_line_for_logical(logical)
            .unwrap_or(layout.lines.len().saturating_sub(1));
        view.cursor.index = layout.lines[render_idx].start;
    } else {
        let mut target = None;
        for logical in (0..current_logical).rev() {
            if is_blank(logical) {
                target = Some(logical);
                break;
            }
        }
        let logical = target.unwrap_or(0);
        let render_idx = layout.first_render_line_for_logical(logical).unwrap_or(0);
        view.cursor.index = layout.lines[render_idx].start;
    }
}

fn move_find_char(
    view: &mut BufferView,
    text: &dyn TextSource,
    ch: char,
    forward: bool,
    till: bool,
) {
    let layout = view.layout(text);
    let line_idx = view.cursor_line_index(&layout);
    let line = layout.lines[line_idx];
    let content = layout.render_line_content(text, &line);
    let rel = view
        .cursor
        .index
        .clamp(line.start, line.content_end())
        .saturating_sub(line.start);
    let chars: Vec<(usize, char)> = content.char_indices().collect();
    let current_char_idx = chars
        .iter()
        .position(|(byte, _)| *byte >= rel)
        .unwrap_or(chars.len());
    if forward {
        let found = chars
            .iter()
            .enumerate()
            .skip(current_char_idx.saturating_add(1))
            .find(|(_, (_, c))| *c == ch)
            .map(|(i, (byte, _))| (i, *byte));
        if let Some((char_idx, byte)) = found {
            let target_byte = if till && char_idx > 0 {
                chars[char_idx - 1].0
            } else {
                byte
            };
            view.cursor.index = line.start + target_byte;
        }
    } else {
        let found = chars
            .iter()
            .enumerate()
            .take(current_char_idx)
            .rev()
            .find(|(_, (_, c))| *c == ch)
            .map(|(i, (byte, _))| (i, *byte));
        if let Some((char_idx, byte)) = found {
            let target_byte = if till {
                chars
                    .get(char_idx + 1)
                    .map(|(next_byte, _)| *next_byte)
                    .unwrap_or(byte)
            } else {
                byte
            };
            view.cursor.index = line.start + target_byte;
        }
    }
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
        let text = ReadOnlyText::new("one two one");
        let mut view = BufferView::new(40, 5, true);
        assert!(view.search(&text, "one", true));
        assert_eq!(view.cursor.index, 8);
        assert!(view.search(&text, "one", true));
        assert_eq!(view.cursor.index, 0);
        view.cursor.index = 8;
        assert!(view.search(&text, "two", false));
        assert_eq!(view.cursor.index, 4);
        assert!(!view.search(&text, "missing", true));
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
}
