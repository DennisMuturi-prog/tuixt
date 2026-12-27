use ratatui::{
    Frame,
    layout::{Margin, Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};
use unicode_segmentation::UnicodeSegmentation;

use super::decorations::{DOC_TEXT_COLOR, DecorationLayers};
use crate::{
    text::{
        TextSource, TextStyleSpan, fast_str_width, fast_unicode_truncate,
        fast_unicode_truncate_start,
    },
    theme,
    view::{BufferView, LineLayout, LineType, Viewport},
};

#[derive(Clone, Debug)]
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
            base_style: Style::default().fg(DOC_TEXT_COLOR).bg(theme::OVERLAY),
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
/// background and clipping paragraph). Both floating documentation views and
/// the main editor use this rendering path.
pub fn draw_lines(
    frame: &mut Frame,
    area: Rect,
    lines: Vec<Line<'static>>,
    options: &TextViewOptions,
) {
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
        line_count.to_string().len() + 1
    } else {
        0
    };
    let content_width = inner_width.saturating_sub(gutter_width).max(1);
    let layout = LineLayout::compute(text, content_width, view.wrap);
    let lines_len = layout.lines.len().max(1);
    let max_top = lines_len.saturating_sub(inner.height as usize);
    let top = view.top_line.min(max_top);

    let cursor_line_idx = layout.line_index_for_offset(view.cursor.index);
    let mut rendered_lines: Vec<Line<'static>> = Vec::with_capacity(inner.height as usize);
    let mut boundaries: Vec<usize> = Vec::with_capacity(32);
    let mut line_spans: Vec<(usize, usize, Style)> = Vec::with_capacity(16);

    for row in 0..inner.height as usize {
        let line_idx = top + row;
        if line_idx >= layout.lines.len() {
            break;
        }
        let render_line = layout.lines[line_idx];
        let mut content = layout.render_line_content(text, &render_line);
        let mut prefix_bytes = 0usize;
        if !view.wrap && view.left_col > 0 {
            let (suffix, _) = fast_unicode_truncate_start(&content, view.left_col);
            prefix_bytes = content.len() - suffix.len();
            content = suffix.to_string();
        }
        let (shown, _) = fast_unicode_truncate(&content, content_width);
        let global_start = render_line.start + prefix_bytes;
        let global_end = global_start + shown.len();

        let is_cursor_line = options.show_cursor && line_idx == cursor_line_idx;
        let cursor_local: Option<(usize, usize)> = if is_cursor_line {
            let cursor_global = view.cursor.index;
            if render_line.content_len == 0 && cursor_global == render_line.start {
                Some((0, 0))
            } else if cursor_global >= global_start && cursor_global < global_end {
                let rel = cursor_global - global_start;
                let grapheme_len = shown[rel..]
                    .graphemes(true)
                    .next()
                    .map(str::len)
                    .unwrap_or(0);
                Some((rel, rel + grapheme_len))
            } else {
                None
            }
        } else {
            None
        };

        boundaries.clear();
        line_spans.clear();
        boundaries.push(0);
        boundaries.push(shown.len());
        if let Some((start, end)) = cursor_local {
            boundaries.push(start.min(shown.len()));
            boundaries.push(end.min(shown.len()));
        }
        for span in styles {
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
        }
        boundaries.sort_unstable();
        boundaries.dedup();

        let mut spans: Vec<Span<'static>> = Vec::with_capacity(boundaries.len());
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
        if shown.is_empty() {
            if cursor_local.is_some() {
                spans.push(Span::styled(
                    " ",
                    options.base_style.add_modifier(Modifier::REVERSED),
                ));
            }
        } else {
            for window in boundaries.windows(2) {
                let start = window[0];
                let end = window[1];
                if start >= end || !shown.is_char_boundary(start) || !shown.is_char_boundary(end) {
                    continue;
                }
                let mut style = options.base_style;
                for &(ls, le, sp_style) in &line_spans {
                    if ls <= start && start < le {
                        style = sp_style;
                    }
                }
                if let Some((cstart, cend)) = cursor_local
                    && start >= cstart
                    && start < cend
                {
                    style = style.add_modifier(Modifier::REVERSED);
                }
                spans.push(Span::styled(shown[start..end].to_string(), style));
            }
        }
        rendered_lines.push(Line::from(spans));
    }

    draw_lines(frame, area, rendered_lines, options);

    if options.show_cursor
        && cursor_line_idx >= top
        && cursor_line_idx < top + inner.height as usize
    {
        let cursor_line = layout.lines[cursor_line_idx];
        let mut before = String::new();
        text.copy_range(
            cursor_line.start,
            view.cursor
                .index
                .clamp(cursor_line.start, cursor_line.content_end()),
            &mut before,
        );
        let mut col = fast_str_width(&before);
        if !view.wrap {
            if col < view.left_col {
                return None;
            }
            col -= view.left_col;
        }
        if col < content_width {
            return Some(Position::new(
                inner.x + (gutter_width + col) as u16,
                inner.y + (cursor_line_idx - top) as u16,
            ));
        }
    }
    None
}

fn styled_window_line_with_scratch(
    content: &str,
    global_start: usize,
    decorations: &DecorationLayers,
    local_spans: &mut Vec<(usize, usize, Style)>,
    boundaries: &mut Vec<usize>,
) -> Line<'static> {
    if content.is_empty() {
        return Line::from("");
    }
    if decorations.is_empty() {
        return Line::from(Span::raw(content.to_string()));
    }
    let global_end = global_start + content.len();
    decorations.collect_local_spans(global_start..global_end, local_spans, boundaries);
    if local_spans.is_empty() {
        return Line::from(Span::raw(content.to_string()));
    }
    boundaries.sort_unstable();
    boundaries.dedup();
    let mut spans = Vec::with_capacity(boundaries.len().saturating_sub(1));
    for pair in boundaries.windows(2) {
        let start = pair[0];
        let end = pair[1];
        if start >= end || !content.is_char_boundary(start) || !content.is_char_boundary(end) {
            continue;
        }
        let mut style: Option<Style> = None;
        for &(ls, le, sp_style) in local_spans.iter() {
            if ls <= start && start < le {
                style = Some(match style {
                    Some(existing) => existing.patch(sp_style),
                    None => sp_style,
                });
            }
        }
        let slice = content[start..end].to_string();
        match style {
            Some(style) => spans.push(Span::styled(slice, style)),
            None => spans.push(Span::raw(slice)),
        }
    }
    Line::from(spans)
}

/// Render the visible window of the lazy `Viewport` with resolved decoration
/// layers. Styles are expressed in global buffer byte offsets and clipped to
/// each visible render line; only the queried window is touched, keeping large
/// files lazy.
pub fn viewport_lines(
    viewport: &Viewport,
    view: &BufferView,
    decorations: &DecorationLayers,
) -> Vec<Line<'static>> {
    let window_text = &viewport.window_text;
    let mut visible_lines = Vec::with_capacity(view.height);
    let mut local_spans: Vec<(usize, usize, Style)> = Vec::with_capacity(32);
    let mut boundaries: Vec<usize> = Vec::with_capacity(64);
    for line in viewport
        .render_lines
        .iter()
        .skip(viewport.top_visible_line.pos_into_render_lines)
        .take(view.height)
    {
        match line.line_type {
            LineType::Empty => visible_lines.push(Line::from("")),
            _ => {
                let line_end = (line.start_in_buffer + line.length).min(window_text.len());
                let start = line.start_in_buffer.min(line_end);
                let raw = &window_text[start..line_end];
                let display_len = if matches!(line.line_type, LineType::Independent | LineType::End)
                {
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
                let display_end = start + display_len;
                if view.wrap {
                    let global_start = viewport.buffer_start_index + start;
                    visible_lines.push(styled_window_line_with_scratch(
                        &window_text[start..display_end],
                        global_start,
                        decorations,
                        &mut local_spans,
                        &mut boundaries,
                    ));
                    continue;
                }
                if line.width <= viewport.start_of_line {
                    visible_lines.push(Line::from(""));
                    continue;
                }
                let suffix_width = line.width - viewport.start_of_line;
                let (suffix, _) =
                    fast_unicode_truncate_start(&window_text[start..display_end], suffix_width);
                let prefix_difference = display_len.saturating_sub(suffix.len());
                let (trimmed, _) = fast_unicode_truncate(suffix, view.width);
                let global_start = viewport.buffer_start_index + start + prefix_difference;
                visible_lines.push(styled_window_line_with_scratch(
                    trimmed,
                    global_start,
                    decorations,
                    &mut local_spans,
                    &mut boundaries,
                ));
            }
        }
    }
    visible_lines
}

/// Width of the widest visible logical line (used to size small floating
/// documentation buffers before rendering).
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

pub fn line_count_clamped_for_popup(text: &dyn TextSource, max_body: usize) -> usize {
    text.line_count().clamp(1, max_body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::ReadOnlyText;
    use crate::view::{BufferView, ViewMode};
    use ratatui::{Terminal, backend::TestBackend};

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
    fn viewport_lines_resolve_shared_decoration_layers() {
        use crate::render::decorations::{
            DecorationLayers, diagnostic_spans, syntax_spans, visual_selection_spans,
        };
        let text = ReadOnlyText::new("fn main() {}\nlet x = 1;\n");
        let mut viewport = Viewport::default();
        text.copy_lines(0, 10, &mut viewport.window_text);
        viewport.compute_line_starts_with_no_wrap(&text);
        let view = BufferView::new(40, 5, false);
        let mut layers = DecorationLayers::new();
        layers.push(syntax_spans(&[(Style::default().fg(Color::Red), 0..2)]));
        layers.push(diagnostic_spans(&[(Color::Yellow, 0..2)]));
        layers.push(visual_selection_spans(0..1));
        let lines = viewport_lines(&viewport, &view, &layers);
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
        assert_eq!(
            first_style.bg,
            Some(crate::render::decorations::VISUAL_SELECTION_BG)
        );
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
    fn viewport_lines_support_horizontal_scroll_without_duplicating_editor_layout() {
        let text = ReadOnlyText::new("abcdefghij\nxy");
        let mut viewport = Viewport::default();
        text.copy_lines(0, 10, &mut viewport.window_text);
        viewport.compute_line_starts_with_no_wrap(&text);
        viewport.start_of_line = 4;
        let mut view = BufferView::new(4, 4, false);
        view.wrap = false;
        let lines = viewport_lines(&viewport, &view, &DecorationLayers::new());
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
}
