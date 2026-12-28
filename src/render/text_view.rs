use std::borrow::Cow;

use ratatui::{
    Frame,
    layout::{Margin, Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};
use unicode_segmentation::UnicodeSegmentation;

use super::decorations::{IndexedStyleLayer, SweepScratch, sweep_local_spans};
use crate::{
    text::{
        TextSource, TextStyleSpan, fast_str_width, fast_unicode_truncate,
        fast_unicode_truncate_start,
    },
    theme,
    view::{BufferView, LineLayout, LineType, TextEditorLine},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextViewOptions {
    pub title: Option<String>,
    pub border: bool,
    pub border_style: Style,
    pub title_style: Style,
    pub background: Option<Color>,
    pub base_style: Style,
    pub show_cursor: bool,
    pub clear: bool,
    pub line_numbers: bool,
}

impl Default for TextViewOptions {
    fn default() -> Self {
        Self {
            title: None,
            border: true,
            border_style: Style::default().fg(theme::BORDER_FOCUS),
            title_style: Style::default()
                .fg(theme::ACCENT_BRIGHT)
                .add_modifier(Modifier::BOLD),
            background: Some(theme::OVERLAY),
            base_style: Style::default().fg(theme::DOC_TEXT).bg(theme::OVERLAY),
            show_cursor: true,
            clear: true,
            line_numbers: false,
        }
    }
}

fn text_view_inner(area: Rect, options: &TextViewOptions) -> Option<Rect> {
    if area.width == 0 || area.height == 0 {
        return None;
    }
    let inner = if options.border {
        if area.width < 2 || area.height < 2 {
            return None;
        }
        area.inner(Margin::new(1, 1))
    } else {
        area
    };
    (inner.width > 0 && inner.height > 0).then_some(inner)
}

/// Draw pre-rendered lines using the shared text-view chrome (clear, border,
/// background, and clipping paragraph).
fn draw_lines(frame: &mut Frame, area: Rect, lines: Vec<Line<'static>>, options: &TextViewOptions) {
    let Some(inner) = text_view_inner(area, options) else {
        return;
    };
    if options.clear {
        frame.render_widget(Clear, area);
    }
    if options.border {
        let mut block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(options.border_style);
        if let Some(bg) = options.background {
            block = block.style(Style::default().bg(bg));
        }
        if let Some(title) = options.title.as_deref() {
            block = block.title(Span::styled(format!(" {title} "), options.title_style));
        }
        frame.render_widget(block, area);
    }
    let mut paragraph_style = options.base_style;
    if let Some(bg) = options.background {
        paragraph_style = paragraph_style.bg(bg);
    }
    let paragraph = Paragraph::new(lines).style(paragraph_style);
    frame.render_widget(paragraph, inner);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CursorHighlight {
    None,
    Range(usize, usize),
    TrailingSpace,
}

pub fn draw_text_view(
    frame: &mut Frame,
    area: Rect,
    view: &BufferView,
    text: &dyn TextSource,
    styles: &[TextStyleSpan],
    options: &TextViewOptions,
) -> Option<Position> {
    let inner = text_view_inner(area, options)?;
    let inner_width = inner.width as usize;
    let line_count = text.line_count().max(1);
    let gutter_width = if options.line_numbers {
        super::viewport::decimal_digits(line_count) + 1
    } else {
        0
    };
    let visible_content_width = inner_width.saturating_sub(gutter_width);
    let layout_width = visible_content_width.max(1);
    let layout = LineLayout::compute(text, layout_width, view.wrap);
    draw_text_view_with_layout(
        frame,
        area,
        inner,
        gutter_width,
        visible_content_width,
        view,
        text,
        &layout,
        styles,
        options,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper separates layout computation from rendering so empty layouts can be tested"
)]
fn draw_text_view_with_layout(
    frame: &mut Frame,
    area: Rect,
    inner: Rect,
    gutter_width: usize,
    visible_content_width: usize,
    view: &BufferView,
    text: &dyn TextSource,
    layout: &LineLayout,
    styles: &[TextStyleSpan],
    options: &TextViewOptions,
) -> Option<Position> {
    let lines_len = layout.lines.len().max(1);
    let max_top = lines_len.saturating_sub(inner.height as usize);
    let top = view.top_line.min(max_top);

    let cursor_line_idx = layout.line_index_for_offset(view.cursor.index);
    let visible_row_count = (inner.height as usize).min(layout.lines.len().saturating_sub(top));
    let visible_style_layer =
        if !styles.is_empty() && visible_row_count > 0 && visible_content_width > 0 {
            let visible_start = layout.lines[top].start;
            let visible_end = layout.lines[top + visible_row_count - 1].content_end();
            if visible_start < visible_end {
                let filtered: Vec<TextStyleSpan> = styles
                    .iter()
                    .filter(|s| s.range.start < visible_end && s.range.end > visible_start)
                    .cloned()
                    .collect();
                if filtered.is_empty() {
                    None
                } else {
                    Some(IndexedStyleLayer::from_spans(filtered))
                }
            } else {
                None
            }
        } else {
            None
        };

    let mut rendered_lines: Vec<Line<'static>> = Vec::with_capacity(visible_row_count);
    let mut boundaries: Vec<usize> = Vec::with_capacity(32);
    let mut line_spans: Vec<(usize, usize, Style)> = Vec::with_capacity(16);
    let mut sweep_scratch = SweepScratch::default();
    let mut content = String::new();

    for (row, &render_line) in layout.lines[top..top + visible_row_count]
        .iter()
        .enumerate()
    {
        let line_idx = top + row;
        content.clear();
        if visible_content_width > 0 {
            text.copy_range(render_line.start, render_line.content_end(), &mut content);
        }
        let (visible_str, prefix_bytes, leading_pad) =
            if visible_content_width > 0 && !view.wrap && view.left_col > 0 {
                let line_width = fast_str_width(&content);
                if line_width <= view.left_col {
                    ("", content.len(), 0)
                } else {
                    let suffix_width = line_width - view.left_col;
                    let (suffix, suffix_w) = fast_unicode_truncate_start(&content, suffix_width);
                    let prefix = content.len() - suffix.len();
                    let pad = suffix_width
                        .saturating_sub(suffix_w)
                        .min(visible_content_width);
                    (suffix, prefix, pad)
                }
            } else {
                (content.as_str(), 0, 0)
            };
        let avail_width = visible_content_width.saturating_sub(leading_pad);
        let (shown, shown_w) = fast_unicode_truncate(visible_str, avail_width);
        let global_start = render_line.start + prefix_bytes;
        let global_end = global_start + shown.len();

        let is_cursor_line =
            options.show_cursor && visible_content_width > 0 && line_idx == cursor_line_idx;
        let cursor_highlight = if is_cursor_line {
            let cursor_global = view.cursor.index;
            if render_line.content_len == 0 && cursor_global == render_line.start {
                if view.wrap || view.left_col == 0 {
                    CursorHighlight::TrailingSpace
                } else {
                    CursorHighlight::None
                }
            } else if cursor_global >= global_start && cursor_global < global_end {
                let rel = shown.floor_char_boundary(cursor_global - global_start);
                let grapheme_len = shown[rel..]
                    .graphemes(true)
                    .next()
                    .map(str::len)
                    .unwrap_or(0);
                CursorHighlight::Range(rel, rel + grapheme_len)
            } else if cursor_global >= global_end && cursor_global < render_line.content_end() {
                if cursor_global == global_end && leading_pad + shown_w < visible_content_width {
                    CursorHighlight::TrailingSpace
                } else if view.wrap {
                    if let Some((last_start, _)) = shown.grapheme_indices(true).next_back() {
                        CursorHighlight::Range(last_start, shown.len())
                    } else if leading_pad < visible_content_width {
                        CursorHighlight::TrailingSpace
                    } else {
                        CursorHighlight::None
                    }
                } else {
                    CursorHighlight::None
                }
            } else {
                CursorHighlight::None
            }
        } else {
            CursorHighlight::None
        };

        boundaries.clear();
        line_spans.clear();
        boundaries.push(0);
        boundaries.push(shown.len());
        if let CursorHighlight::Range(start, end) = cursor_highlight {
            boundaries.push(start.min(shown.len()));
            boundaries.push(end.min(shown.len()));
        }
        if let Some(layer) = visible_style_layer.as_ref()
            && global_start < global_end
        {
            layer.for_each_overlapping(global_start..global_end, |span| {
                let start = span.range.start.max(global_start);
                let end = span.range.end.min(global_end);
                if start < end {
                    let local_start = start - global_start;
                    let local_end = end - global_start;
                    if shown.is_char_boundary(local_start) && shown.is_char_boundary(local_end) {
                        line_spans.push((local_start, local_end, span.style));
                        boundaries.push(local_start);
                        boundaries.push(local_end);
                    }
                }
            });
        }
        boundaries.sort_unstable();
        boundaries.dedup();

        let mut spans: Vec<Span<'static>> = Vec::with_capacity(boundaries.len() + 2);
        if options.line_numbers && gutter_width > 0 {
            let show_number = matches!(
                render_line.kind,
                crate::view::RenderLineKind::Independent
                    | crate::view::RenderLineKind::Start
                    | crate::view::RenderLineKind::Empty
            );
            let label = if show_number {
                format!(
                    "{:>width$} ",
                    render_line.logical_line + 1,
                    width = gutter_width - 1
                )
            } else {
                " ".repeat(gutter_width)
            };
            spans.push(Span::styled(
                label,
                options.base_style.add_modifier(Modifier::DIM),
            ));
        }
        if leading_pad > 0 {
            let pad = if leading_pad == 1 {
                Cow::Borrowed(" ")
            } else {
                Cow::Owned(" ".repeat(leading_pad))
            };
            spans.push(Span::styled(pad, options.base_style));
        }
        if !shown.is_empty() {
            sweep_local_spans(
                &line_spans,
                &boundaries,
                &mut sweep_scratch,
                |start, end, resolved_style| {
                    if !shown.is_char_boundary(start) || !shown.is_char_boundary(end) {
                        return;
                    }
                    let mut style = match resolved_style {
                        Some(sp_style) => options.base_style.patch(sp_style),
                        None => options.base_style,
                    };
                    if let CursorHighlight::Range(cstart, cend) = cursor_highlight
                        && start >= cstart
                        && start < cend
                    {
                        style = style.add_modifier(Modifier::REVERSED);
                    }
                    spans.push(Span::styled(shown[start..end].to_string(), style));
                },
            );
        }
        if matches!(cursor_highlight, CursorHighlight::TrailingSpace) {
            spans.push(Span::styled(
                " ",
                options.base_style.add_modifier(Modifier::REVERSED),
            ));
        }
        rendered_lines.push(Line::from(spans));
    }

    draw_lines(frame, area, rendered_lines, options);

    if options.show_cursor
        && visible_content_width > 0
        && cursor_line_idx >= top
        && cursor_line_idx < top.saturating_add(inner.height as usize)
        && let Some(&cursor_line) = layout.lines.get(cursor_line_idx)
    {
        content.clear();
        text.copy_range(
            cursor_line.start,
            view.cursor
                .index
                .clamp(cursor_line.start, cursor_line.content_end()),
            &mut content,
        );
        let mut col = fast_str_width(&content);
        if !view.wrap {
            if col < view.left_col {
                return None;
            }
            col -= view.left_col;
        } else if col >= visible_content_width {
            col = visible_content_width - 1;
        }
        if col < visible_content_width {
            let cursor_x = inner
                .x
                .saturating_add(u16::try_from(gutter_width.saturating_add(col)).ok()?);
            let cursor_y = inner
                .y
                .saturating_add(u16::try_from(cursor_line_idx - top).ok()?);
            return Some(Position::new(cursor_x, cursor_y));
        }
    }
    None
}

/// Slices a single viewport row for display, handling wrapping and horizontal scroll.
///
/// Returns `Some((visible_slice, rel_byte_start_in_window_text, pad_cols))`, where
/// `pad_cols` is the number of leading spaces needed when horizontal scrolling splits
/// a wide character. Returns `None` when `!wrap && line.width <= start_of_line`.
#[must_use]
pub fn slice_viewport_row(
    window_text: &str,
    line: TextEditorLine,
    wrap: bool,
    start_of_line: usize,
    view_width: usize,
) -> Option<(&str, usize, usize)> {
    if matches!(line.line_type, LineType::Empty) {
        return Some(("", line.start_in_buffer.min(window_text.len()), 0));
    }
    let line_end = line
        .start_in_buffer
        .saturating_add(line.length)
        .min(window_text.len());
    let start = window_text.floor_char_boundary(line.start_in_buffer.min(line_end));
    let line_end = window_text.floor_char_boundary(line_end).max(start);
    let raw = &window_text[start..line_end];
    let display_len = if matches!(line.line_type, LineType::Independent | LineType::End) {
        let ending_len = if raw.ends_with("\r\n") {
            2
        } else if raw.ends_with('\n') {
            1
        } else {
            0
        };
        raw.len().saturating_sub(ending_len)
    } else {
        raw.len()
    };
    let display_str = &raw[..display_len];
    if wrap {
        return Some((display_str, start, 0));
    }
    if line.width <= start_of_line {
        return None;
    }
    let suffix_width = line.width - start_of_line;
    let (suffix, suffix_w) = fast_unicode_truncate_start(display_str, suffix_width);
    let prefix_difference = display_len.saturating_sub(suffix.len());
    let pad_cols = suffix_width.saturating_sub(suffix_w).min(view_width);
    let avail_width = view_width.saturating_sub(pad_cols);
    let (trimmed, _) = fast_unicode_truncate(suffix, avail_width);
    Some((trimmed, start.saturating_add(prefix_difference), pad_cols))
}

/// Width of the widest visible logical line (used to size small floating
/// documentation buffers before rendering).
#[must_use]
pub fn max_line_width(text: &dyn TextSource) -> usize {
    let mut buf = String::new();
    let mut max_w = 0usize;
    for line in 0..text.line_count() {
        buf.clear();
        let start = text.line_start(line);
        let end = text.line_content_end(line);
        text.copy_range(start, end, &mut buf);
        max_w = max_w.max(fast_str_width(&buf));
    }
    max_w
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::decorations::DecorationLayers;
    use crate::text::ReadOnlyText;
    use crate::view::{BufferView, ViewMode, Viewport};
    use ratatui::{Terminal, backend::TestBackend};

    /// Renders visible viewport rows using the same `slice_viewport_row` +
    /// `sweep_local_spans` primitives as `App::render_editor_gutter_and_text`.
    fn render_viewport_rows(
        viewport: &Viewport,
        decorations: &DecorationLayers,
    ) -> Vec<Line<'static>> {
        let window_text = viewport.window_text();
        let mut local_spans = Vec::new();
        let mut boundaries = Vec::new();
        let mut sweep_scratch = SweepScratch::default();
        let mut lines = Vec::new();
        for &line in viewport
            .render_lines()
            .iter()
            .skip(viewport.top_visible_line().pos_into_render_lines)
            .take(viewport.height())
        {
            let Some((trimmed, rel_start, pad_cols)) = slice_viewport_row(
                window_text,
                line,
                viewport.wrap(),
                viewport.start_of_line(),
                viewport.width(),
            ) else {
                lines.push(Line::from(""));
                continue;
            };
            let mut spans = Vec::new();
            if pad_cols > 0 {
                spans.push(Span::raw(" ".repeat(pad_cols)));
            }
            if !trimmed.is_empty() {
                let global_start = viewport.buffer_start_index().saturating_add(rel_start);
                let global_end = global_start.saturating_add(trimmed.len());
                decorations.collect_local_spans(
                    global_start..global_end,
                    &mut local_spans,
                    &mut boundaries,
                );
                if local_spans.is_empty() {
                    spans.push(Span::raw(trimmed.to_string()));
                } else {
                    boundaries.sort_unstable();
                    boundaries.dedup();
                    sweep_local_spans(
                        &local_spans,
                        &boundaries,
                        &mut sweep_scratch,
                        |start, end, style| {
                            if !trimmed.is_char_boundary(start) || !trimmed.is_char_boundary(end) {
                                return;
                            }
                            let slice = trimmed[start..end].to_string();
                            match style {
                                Some(style) => spans.push(Span::styled(slice, style)),
                                None => spans.push(Span::raw(slice)),
                            }
                        },
                    );
                }
            }
            lines.push(Line::from(spans));
        }
        lines
    }

    fn render_to_text(
        view: &BufferView,
        text: &ReadOnlyText,
        width: u16,
        height: u16,
    ) -> (String, Option<Position>) {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut cursor = None;
        let opts = TextViewOptions {
            title: Some("Docs".into()),
            border: true,
            ..Default::default()
        };
        terminal
            .draw(|frame| {
                cursor = draw_text_view(frame, frame.area(), view, text, text.styles(), &opts);
            })
            .unwrap();
        let content: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        (content, cursor)
    }

    #[test]
    fn renders_text_and_border() {
        let text = ReadOnlyText::new("hello\nworld");
        let view = BufferView::new(10, 4, true);
        let (content, cursor) = render_to_text(&view, &text, 12, 5);
        assert!(content.contains("Docs"));
        assert!(content.contains("hello"));
        assert!(content.contains("world"));
        assert_eq!(cursor, Some(Position::new(1, 1)));
    }

    #[test]
    fn wraps_and_scrolls_view() {
        let text = ReadOnlyText::new("abcdefghij");
        let mut view = BufferView::new(4, 2, true);
        view.cursor.index = 5;
        view.ensure_visible(&text);
        let (content, cursor) = render_to_text(&view, &text, 6, 4);
        assert!(content.contains("abcd"));
        assert!(content.contains("efgh"));
        assert!(cursor.is_some());
    }

    #[test]
    fn renders_line_numbers_and_styles() {
        let text = ReadOnlyText::new("first\nsecond").with_styles(vec![TextStyleSpan::new(
            0..5,
            Style::default().fg(Color::Red),
        )]);
        let view = BufferView::new(10, 4, true);
        let mut terminal = Terminal::new(TestBackend::new(12, 4)).unwrap();
        terminal
            .draw(|frame| {
                draw_text_view(
                    frame,
                    frame.area(),
                    &view,
                    &text,
                    text.styles(),
                    &TextViewOptions {
                        border: false,
                        background: None,
                        line_numbers: true,
                        ..Default::default()
                    },
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let content: String = buffer.content().iter().map(|cell| cell.symbol()).collect();
        assert!(content.contains("1 first"));
        assert!(content.contains("2 second"));
        assert_eq!(buffer[(2, 0)].fg, Color::Red);
    }

    #[test]
    fn slice_viewport_row_and_sweep_resolve_shared_decoration_layers() {
        use crate::render::decorations::{
            DecorationLayers, diagnostic_spans, syntax_spans, visual_selection_spans,
        };
        let text = ReadOnlyText::new("fn main() {}\nlet x = 1;\n");
        let mut viewport = Viewport::new(40, 5, false);
        viewport.refresh_window(&text);
        let mut layers = DecorationLayers::new();
        layers.push(syntax_spans(&[(Style::default().fg(Color::Red), 0..2)]));
        layers.push(diagnostic_spans([(Color::Yellow, 0..2)]));
        layers.push(visual_selection_spans(0..1));
        let lines = render_viewport_rows(&viewport, &layers);
        assert_eq!(lines.len(), 3);
        let first_style = lines[0]
            .spans
            .iter()
            .find(|span| span.content == "f")
            .unwrap()
            .style;
        assert_eq!(first_style.fg, Some(Color::Red));
        assert!(first_style.add_modifier.contains(Modifier::UNDERLINED));
        assert_eq!(first_style.underline_color, Some(Color::Yellow));
        assert_eq!(first_style.bg, Some(theme::VISUAL_SELECTION_BG));
        let second_style = lines[0]
            .spans
            .iter()
            .find(|span| span.content == "n")
            .unwrap()
            .style;
        assert_eq!(second_style.bg, None);
        assert!(second_style.add_modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn slice_viewport_row_supports_horizontal_scroll_without_duplicating_editor_layout() {
        let text = ReadOnlyText::new("abcdefghij\nxy");
        let mut viewport = Viewport::new(4, 4, false);
        viewport.refresh_window(&text);
        viewport.set_start_of_line_for_test(4);
        let lines = render_viewport_rows(&viewport, &DecorationLayers::new());
        let first: String = lines[0].spans.iter().map(|s| s.content.clone()).collect();
        assert_eq!(first, "efgh");
    }

    #[test]
    fn cursor_is_reversed_at_selected_grapheme() {
        let text = ReadOnlyText::new("abc");
        let mut view = BufferView::new(10, 2, true);
        view.cursor.index = 1;
        view.mode = ViewMode::Normal;
        let mut terminal = Terminal::new(TestBackend::new(8, 3)).unwrap();
        terminal
            .draw(|frame| {
                draw_text_view(
                    frame,
                    frame.area(),
                    &view,
                    &text,
                    text.styles(),
                    &TextViewOptions::default(),
                );
            })
            .unwrap();
        let cell = &terminal.backend().buffer()[(2, 1)];
        assert!(cell.modifier.contains(Modifier::REVERSED));
    }

    fn row_string(buffer: &ratatui::buffer::Buffer, y: u16, width: u16) -> String {
        (0..width)
            .map(|x| buffer[(x, y)].symbol())
            .collect::<String>()
    }

    #[test]
    fn draw_text_view_unwrapped_horizontal_scroll() {
        let text = ReadOnlyText::new("abcdefghij\nxy\n漢abc");
        let mut view = BufferView::new(4, 3, false);
        view.left_col = 4;
        view.cursor.index = 6; // 'g' on line 0
        let opts = TextViewOptions {
            border: false,
            background: None,
            ..Default::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(4, 3)).unwrap();
        let mut cursor = None;
        terminal
            .draw(|frame| {
                cursor = draw_text_view(frame, frame.area(), &view, &text, text.styles(), &opts);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        // Line 0 scrolled by 4 cols shows "efgh"
        assert_eq!(row_string(buffer, 0, 4), "efgh");
        // Line 1 ("xy", width 2 <= left_col 4) is completely scrolled off (blank)
        assert_eq!(row_string(buffer, 1, 4), "    ");
        // Line 2 ("漢abc", width 5, left_col 4) shows "c"
        assert_eq!(row_string(buffer, 2, 4), "c   ");
        // Cursor at 'g' (col 6 - left_col 4 = screen col 2)
        assert_eq!(cursor, Some(Position::new(2, 0)));
        assert!(buffer[(2, 0)].modifier.contains(Modifier::REVERSED));

        // Wide-char split on "漢abc" with left_col = 1: col 0 is pad space, 'a' is at col 1
        view.left_col = 1;
        view.cursor.index = text.line_start(2) + "漢".len(); // 'a'
        terminal
            .draw(|frame| {
                cursor = draw_text_view(frame, frame.area(), &view, &text, text.styles(), &opts);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(row_string(buffer, 2, 4), " abc");
        assert_eq!(cursor, Some(Position::new(1, 2)));
        assert!(buffer[(1, 2)].modifier.contains(Modifier::REVERSED));

        // Cursor on short line scrolled off-screen to the left returns None and does not highlight
        view.left_col = 4;
        view.cursor.index = text.line_start(1); // 'x' on "xy"
        terminal
            .draw(|frame| {
                cursor = draw_text_view(frame, frame.area(), &view, &text, text.styles(), &opts);
            })
            .unwrap();
        assert_eq!(cursor, None);
        assert!(
            !terminal.backend().buffer()[(0, 1)]
                .modifier
                .contains(Modifier::REVERSED)
        );
    }

    #[test]
    fn draw_text_view_patches_overlapping_styles() {
        let text = ReadOnlyText::new("abcdef").with_styles(vec![
            TextStyleSpan::new(0..6, Style::default().fg(Color::Red)),
            TextStyleSpan::new(2..5, Style::default().bg(Color::Blue)),
        ]);
        let view = BufferView::new(10, 2, false);
        let opts = TextViewOptions {
            border: false,
            background: None,
            show_cursor: false,
            base_style: Style::default().fg(Color::White).bg(Color::Black),
            ..Default::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(10, 2)).unwrap();
        terminal
            .draw(|frame| {
                draw_text_view(frame, frame.area(), &view, &text, text.styles(), &opts);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        // Outside bg span: fg patched to Red, base bg Black preserved
        assert_eq!(buffer[(0, 0)].fg, Color::Red);
        assert_eq!(buffer[(0, 0)].bg, Color::Black);
        // Inside overlap: both fg Red and bg Blue preserved
        assert_eq!(buffer[(3, 0)].fg, Color::Red);
        assert_eq!(buffer[(3, 0)].bg, Color::Blue);
    }

    #[test]
    fn draw_text_view_narrow_area_with_gutter_returns_none_cursor() {
        let text = ReadOnlyText::new("hello\nworld");
        let view = BufferView::new(2, 2, true);
        let opts = TextViewOptions {
            border: false,
            background: None,
            line_numbers: true, // gutter_width = 2 ("1 ")
            ..Default::default()
        };
        // inner.width == 2 <= gutter_width (2)
        let mut terminal = Terminal::new(TestBackend::new(2, 2)).unwrap();
        let mut cursor = Some(Position::new(0, 0));
        terminal
            .draw(|frame| {
                cursor = draw_text_view(frame, frame.area(), &view, &text, text.styles(), &opts);
            })
            .unwrap();
        assert_eq!(cursor, None);
    }

    #[test]
    fn draw_text_view_non_char_boundary_cursor_does_not_panic() {
        let text = ReadOnlyText::new("漢abc");
        let mut view = BufferView::new(10, 2, false);
        // Byte 1 is inside the 3-byte UTF-8 sequence for '漢'
        view.cursor.index = 1;
        let opts = TextViewOptions {
            border: false,
            background: None,
            ..Default::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(10, 2)).unwrap();
        let mut cursor = None;
        terminal
            .draw(|frame| {
                cursor = draw_text_view(frame, frame.area(), &view, &text, text.styles(), &opts);
            })
            .unwrap();
        assert_eq!(cursor, Some(Position::new(0, 0)));
        assert!(
            terminal.backend().buffer()[(0, 0)]
                .modifier
                .contains(Modifier::REVERSED)
        );
    }

    #[test]
    fn draw_text_view_wrapped_trailing_space_and_narrow_wide_char_keep_cursor_visible() {
        // Case 1: wrapped trailing space truncated ("hello " wrapped at width 5)
        let text = ReadOnlyText::new("hello world");
        let mut view = BufferView::new(5, 3, true);
        view.cursor.index = 5; // trailing space of "hello "
        let opts = TextViewOptions {
            border: false,
            background: None,
            ..Default::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(5, 3)).unwrap();
        let mut cursor = None;
        terminal
            .draw(|frame| {
                cursor = draw_text_view(frame, frame.area(), &view, &text, text.styles(), &opts);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(cursor, Some(Position::new(4, 0)));
        assert!(buffer[(4, 0)].modifier.contains(Modifier::REVERSED));

        // Case 2: wide char at content_width == 1
        let wide = ReadOnlyText::new("漢");
        let mut narrow_view = BufferView::new(1, 2, true);
        narrow_view.cursor.index = 0;
        let mut narrow_terminal = Terminal::new(TestBackend::new(1, 2)).unwrap();
        let mut narrow_cursor = None;
        narrow_terminal
            .draw(|frame| {
                narrow_cursor = draw_text_view(
                    frame,
                    frame.area(),
                    &narrow_view,
                    &wide,
                    wide.styles(),
                    &opts,
                );
            })
            .unwrap();
        let narrow_buf = narrow_terminal.backend().buffer();
        assert_eq!(narrow_cursor, Some(Position::new(0, 0)));
        assert!(narrow_buf[(0, 0)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn slice_viewport_row_pads_split_wide_char_on_horizontal_scroll() {
        let text = ReadOnlyText::new("漢abc");
        let mut viewport = Viewport::new(4, 2, false);
        viewport.refresh_window(&text);
        viewport.set_start_of_line_for_test(1);

        let lines = render_viewport_rows(&viewport, &DecorationLayers::new());
        let rendered: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(rendered, " abc");

        // Narrower width truncates after accounting for the leading pad column
        let mut viewport3 = Viewport::new(3, 2, false);
        viewport3.refresh_window(&text);
        viewport3.set_start_of_line_for_test(1);
        let lines = render_viewport_rows(&viewport3, &DecorationLayers::new());
        let rendered: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(rendered, " ab");

        // Width == 1 shows only the pad column
        let mut viewport1 = Viewport::new(1, 2, false);
        viewport1.refresh_window(&text);
        viewport1.set_start_of_line_for_test(1);
        let lines = render_viewport_rows(&viewport1, &DecorationLayers::new());
        let rendered: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(rendered, " ");
    }

    #[test]
    fn slice_viewport_row_splits_wide_cjk_and_emoji_with_pad_cols() {
        // CJK char '漢' is 3 bytes / width 2, followed by "abc" (total width 5)
        let cjk_text = "漢abc\n";
        let cjk_line = TextEditorLine {
            start_in_buffer: 0,
            length: cjk_text.len(),
            line_type: LineType::Independent,
            width: 5,
        };
        assert_eq!(
            slice_viewport_row(cjk_text, cjk_line, false, 1, 4),
            Some(("abc", "漢".len(), 1))
        );
        assert_eq!(
            slice_viewport_row(cjk_text, cjk_line, false, 1, 1),
            Some(("", "漢".len(), 1))
        );
        assert_eq!(slice_viewport_row(cjk_text, cjk_line, false, 5, 4), None);
        assert_eq!(
            slice_viewport_row(cjk_text, cjk_line, true, 99, 2),
            Some(("漢abc", 0, 0))
        );

        // Emoji '🦀' is 4 bytes / width 2, followed by "xy" (total width 4)
        let emoji_text = "🦀xy";
        let emoji_line = TextEditorLine {
            start_in_buffer: 0,
            length: emoji_text.len(),
            line_type: LineType::Independent,
            width: 4,
        };
        assert_eq!(
            slice_viewport_row(emoji_text, emoji_line, false, 1, 3),
            Some(("xy", "🦀".len(), 1))
        );
    }

    #[test]
    fn draw_text_view_with_empty_layout_does_not_panic() {
        let text = ReadOnlyText::new("");
        let view = BufferView::new(10, 4, false);
        let empty_layout = LineLayout {
            lines: Vec::new(),
            width: 10,
            wrap: false,
        };
        let opts = TextViewOptions {
            border: false,
            background: None,
            show_cursor: true,
            ..Default::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(10, 4)).unwrap();
        let mut cursor = Some(Position::new(1, 1));
        terminal
            .draw(|frame| {
                cursor = draw_text_view_with_layout(
                    frame,
                    frame.area(),
                    frame.area(),
                    0,
                    10,
                    &view,
                    &text,
                    &empty_layout,
                    &[],
                    &opts,
                );
            })
            .unwrap();
        assert_eq!(cursor, None);
    }
}
