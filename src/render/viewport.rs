use std::fmt;

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::Span,
};

use crate::{
    text::{fast_str_width, fast_unicode_truncate_start},
    theme,
    view::{LineType, Viewport},
};

use super::{
    decorations::{DecorationLayers, SweepScratch, sweep_local_spans},
    text_view::slice_viewport_row,
};

/// Controls whether the active cursor row receives highlight styling in the
/// gutter and text viewport.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ActiveLineHighlight {
    #[default]
    Enabled,
    Disabled,
}

/// Optional per-frame customization for [`draw_editor_viewport`].
#[derive(Clone, Copy, Default)]
pub struct EditorViewportOptions<'a> {
    pub active_line: ActiveLineHighlight,
    /// Maps a 0-based hard line index to an optional gutter foreground color.
    pub gutter_line_color: Option<&'a dyn Fn(usize) -> Option<Color>>,
}

impl fmt::Debug for EditorViewportOptions<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EditorViewportOptions")
            .field("active_line", &self.active_line)
            .field("gutter_line_color", &self.gutter_line_color.map(|_| "<fn>"))
            .finish()
    }
}

/// Reusable per-frame scratch buffers for [`draw_editor_viewport_with_scratch`].
#[derive(Debug, Default)]
pub struct EditorRenderScratch {
    local_spans: Vec<(usize, usize, Style)>,
    boundaries: Vec<usize>,
    sweep_scratch: SweepScratch,
}

/// Returns the number of base-10 digits required to format `n`.
#[inline]
#[must_use]
pub const fn decimal_digits(mut n: usize) -> usize {
    let mut digits = 1usize;
    while n >= 10 {
        n /= 10;
        digits += 1;
    }
    digits
}

/// Writes a slice of text directly to a single row of `ratatui::buffer::Buffer`,
/// using a zero-overhead ASCII slice fast path and falling back to
/// `Buffer::set_stringn` for non-ASCII / wide Unicode text. Returns the new `x`.
#[inline]
pub fn write_str_to_row(
    buf: &mut ratatui::buffer::Buffer,
    x: u16,
    y: u16,
    max_x: u16,
    text: &str,
    style: Style,
) -> u16 {
    if text.is_empty() || y < buf.area.y || y >= buf.area.bottom() {
        return x;
    }
    let clamped_max_x = max_x.min(buf.area.right());
    if x >= clamped_max_x {
        return x;
    }
    let bytes = text.as_bytes();
    if bytes.iter().all(|&b| (0x20..=0x7e).contains(&b)) {
        let start_x = x.max(buf.area.x);
        let skip = (start_x - x) as usize;
        if skip >= bytes.len() {
            return x
                .saturating_add(u16::try_from(bytes.len()).unwrap_or(u16::MAX))
                .min(clamped_max_x);
        }
        let count = (bytes.len() - skip).min((clamped_max_x - start_x) as usize);
        let row_start =
            (y - buf.area.y) as usize * buf.area.width as usize + (start_x - buf.area.x) as usize;
        let cells = &mut buf.content[row_start..row_start + count];
        for (cell, &b) in cells.iter_mut().zip(&bytes[skip..skip + count]) {
            if b != b' ' || cell.symbol() != " " {
                cell.set_char(b as char);
            }
            cell.set_style(style);
        }
        start_x.saturating_add(u16::try_from(count).unwrap_or(u16::MAX))
    } else if x < buf.area.x {
        // Clip leading columns before calling set_stringn because ratatui
        // panics if (x, y) is outside buf.area.
        let clip_cols = (buf.area.x - x) as usize;
        let total_w = fast_str_width(text);
        if total_w <= clip_cols {
            return x
                .saturating_add(u16::try_from(total_w).unwrap_or(u16::MAX))
                .min(clamped_max_x);
        }
        let suffix_width = total_w - clip_cols;
        let (suffix, suffix_w) = fast_unicode_truncate_start(text, suffix_width);
        let pad = suffix_width
            .saturating_sub(suffix_w)
            .min((clamped_max_x - buf.area.x) as usize);
        let draw_x = buf
            .area
            .x
            .saturating_add(u16::try_from(pad).unwrap_or(u16::MAX));
        if pad > 0 {
            fill_row_rest(buf, buf.area.x, y, draw_x, style);
        }
        if draw_x >= clamped_max_x || suffix.is_empty() {
            return draw_x;
        }
        let rem = (clamped_max_x - draw_x) as usize;
        let (next_x, _) = buf.set_stringn(draw_x, y, suffix, rem, style);
        next_x
    } else {
        let remaining = (clamped_max_x - x) as usize;
        let (next_x, _) = buf.set_stringn(x, y, text, remaining, style);
        next_x
    }
}

/// Fills `x..max_x` on row `y` with spaces using `style`, using direct slice
/// iteration and avoiding `CompactString` writes on cells already holding `" "`.
#[inline]
pub fn fill_row_rest(buf: &mut ratatui::buffer::Buffer, x: u16, y: u16, max_x: u16, style: Style) {
    if y < buf.area.y || y >= buf.area.bottom() {
        return;
    }
    let start_x = x.max(buf.area.x);
    let end_x = max_x.min(buf.area.right());
    if start_x >= end_x {
        return;
    }
    let count = (end_x - start_x) as usize;
    let row_start =
        (y - buf.area.y) as usize * buf.area.width as usize + (start_x - buf.area.x) as usize;
    let cells = &mut buf.content[row_start..row_start + count];
    for cell in cells {
        if cell.symbol() != " " {
            cell.set_char(' ');
        }
        cell.set_style(style);
    }
}

/// Renders a single-line slice of `Span`s directly to `buf` and fills the rest
/// of the row with `bg`.
pub fn render_spans_row(
    buf: &mut ratatui::buffer::Buffer,
    area: Rect,
    spans: &[Span<'_>],
    bg: Color,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let y = area.y;
    let max_x = area.right();
    let base = Style::default().bg(bg);
    let mut x = area.x;
    for span in spans {
        if x >= max_x {
            break;
        }
        let style = base.patch(span.style);
        x = write_str_to_row(buf, x, y, max_x, span.content.as_ref(), style);
    }
    fill_row_rest(buf, x, y, max_x, base);
}

/// Formats `n` right-aligned into `width` ASCII bytes in `out` without heap allocation.
#[inline]
fn format_right_aligned_usize(mut n: usize, width: usize, out: &mut [u8; 20]) -> usize {
    let w = width.min(out.len());
    out[..w].fill(b' ');
    let mut idx = w;
    loop {
        if idx == 0 {
            break;
        }
        idx -= 1;
        out[idx] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    w
}

/// Direct zero-allocation renderer for the editor gutter and text viewport.
/// Writes directly into `frame.buffer_mut()`, avoiding per-token `String`,
/// `Span`, `Line`, and `Paragraph` allocations and redundant background fills.
pub fn draw_editor_viewport(
    frame: &mut Frame,
    gutter_rect: Rect,
    text_rect: Rect,
    viewport: &Viewport,
    layers: &DecorationLayers,
    opts: EditorViewportOptions<'_>,
) {
    draw_editor_viewport_with_scratch(
        frame,
        gutter_rect,
        text_rect,
        viewport,
        layers,
        opts,
        &mut EditorRenderScratch::default(),
    );
}

/// Direct renderer for the editor gutter and text viewport that reuses
/// caller-owned scratch buffers across frames.
pub fn draw_editor_viewport_with_scratch(
    frame: &mut Frame,
    gutter_rect: Rect,
    text_rect: Rect,
    viewport: &Viewport,
    layers: &DecorationLayers,
    opts: EditorViewportOptions<'_>,
    scratch: &mut EditorRenderScratch,
) {
    let window_text = viewport.window_text();
    let active_row = viewport.row_number();
    let show_active = opts.active_line == ActiveLineHighlight::Enabled;
    let number_width = (gutter_rect.width as usize).saturating_sub(1);
    let mut line_number_display = viewport
        .top_visible_line()
        .hard_line_info
        .hard_line_no
        .saturating_add(1);

    let base_text_style = Style::default().fg(theme::TEXT).bg(theme::BG);
    let gutter_bg_style = Style::default().bg(theme::BG_GUTTER);
    let text_bg_style = Style::default().bg(theme::BG);
    let active_bg_style = Style::default().bg(theme::BG_ACTIVE_LINE);
    let text_max_x = text_rect.x.saturating_add(text_rect.width);
    let gutter_max_x = gutter_rect.x.saturating_add(gutter_rect.width);

    scratch.local_spans.clear();
    scratch.boundaries.clear();
    if !layers.is_empty() {
        if scratch.local_spans.capacity() < 32 {
            scratch.local_spans.reserve(32);
        }
        if scratch.boundaries.capacity() < 64 {
            scratch.boundaries.reserve(64);
        }
    }
    let mut num_buf = [b' '; 20];

    let top_idx = viewport.top_visible_line().pos_into_render_lines;
    let max_rows = (text_rect.height as usize).min(viewport.height());
    let render_lines = viewport.render_lines();
    let render_slice = if top_idx < render_lines.len() {
        let end = top_idx.saturating_add(max_rows).min(render_lines.len());
        &render_lines[top_idx..end]
    } else {
        &[]
    };

    let buf = frame.buffer_mut();

    for (visible_idx, line) in render_slice.iter().enumerate() {
        let y = text_rect
            .y
            .saturating_add(u16::try_from(visible_idx).unwrap_or(u16::MAX));
        let row_in_bounds = y >= buf.area.y && y < buf.area.bottom();
        let is_current = show_active && visible_idx == active_row;

        // ── Gutter cell write ──────────────────────────────────────
        if gutter_rect.width > 0 {
            let row_bg = if is_current {
                theme::BG_ACTIVE_GUTTER
            } else {
                theme::BG_GUTTER
            };
            let (show_num, next_line) = match line.line_type {
                LineType::Independent | LineType::Empty => {
                    (true, Some(line_number_display.saturating_add(1)))
                }
                LineType::Start => (true, None),
                LineType::Between => (false, None),
                LineType::End => (false, Some(line_number_display.saturating_add(1))),
            };
            let mut gx = gutter_rect.x;
            if show_num && number_width > 0 {
                let diag_style = opts
                    .gutter_line_color
                    .and_then(|color_fn| color_fn(line_number_display - 1))
                    .map(|fg| {
                        Style::default()
                            .fg(fg)
                            .bg(row_bg)
                            .add_modifier(Modifier::BOLD)
                    });
                let number_style = diag_style.unwrap_or_else(|| {
                    if is_current {
                        Style::default()
                            .fg(theme::ACCENT_BRIGHT)
                            .bg(row_bg)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(theme::TEXT_DIM).bg(row_bg)
                    }
                });
                let w = format_right_aligned_usize(line_number_display, number_width, &mut num_buf);
                let count = w.min(number_width);
                let count_u16 = u16::try_from(count).unwrap_or(u16::MAX);
                if row_in_bounds {
                    let draw_start = gx.max(buf.area.x);
                    let draw_end = gx
                        .saturating_add(count_u16)
                        .min(buf.area.right())
                        .min(gutter_max_x);
                    if draw_start < draw_end {
                        let skip = (draw_start - gx) as usize;
                        let len = (draw_end - draw_start) as usize;
                        let g_start = (y - buf.area.y) as usize * buf.area.width as usize
                            + (draw_start - buf.area.x) as usize;
                        for (cell, &b) in buf.content[g_start..g_start + len]
                            .iter_mut()
                            .zip(&num_buf[skip..skip + len])
                        {
                            if b != b' ' || cell.symbol() != " " {
                                cell.set_char(b as char);
                            }
                            cell.set_style(number_style);
                        }
                    }
                }
                gx = gx.saturating_add(count_u16);
            } else {
                let blank_style = Style::default().bg(row_bg).fg(theme::TEXT_DIM);
                let end_gx = gutter_rect
                    .x
                    .saturating_add(u16::try_from(number_width).unwrap_or(u16::MAX))
                    .min(gutter_max_x);
                fill_row_rest(buf, gx, y, end_gx, blank_style);
                gx = end_gx;
            }
            if gx < gutter_max_x {
                if row_in_bounds && gx >= buf.area.x && gx < buf.area.right() {
                    let sep = if is_current { '▌' } else { '│' };
                    let sep_style = if is_current {
                        Style::default()
                            .fg(theme::ACCENT)
                            .bg(row_bg)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(theme::BORDER).bg(row_bg)
                    };
                    let cell = &mut buf[(gx, y)];
                    cell.set_char(sep);
                    cell.set_style(sep_style);
                }
                gx = gx.saturating_add(1);
            }
            if gx < gutter_max_x {
                fill_row_rest(buf, gx, y, gutter_max_x, Style::default().bg(row_bg));
            }
            if let Some(next) = next_line {
                line_number_display = next;
            }
        }

        // ── Text cells write ───────────────────────────────────────
        let tail_style = if is_current {
            active_bg_style
        } else {
            text_bg_style
        };
        let Some((content, rel_start, pad_cols)) = slice_viewport_row(
            window_text,
            *line,
            viewport.wrap(),
            viewport.start_of_line(),
            viewport.width(),
        ) else {
            fill_row_rest(buf, text_rect.x, y, text_max_x, tail_style);
            continue;
        };

        let mut x = text_rect.x;
        if pad_cols > 0 && x < text_max_x {
            let pad_end = x
                .saturating_add(u16::try_from(pad_cols).unwrap_or(u16::MAX))
                .min(text_max_x);
            fill_row_rest(buf, x, y, pad_end, tail_style);
            x = pad_end;
        }
        if !content.is_empty() && x < text_max_x {
            if layers.is_empty() {
                x = write_str_to_row(buf, x, y, text_max_x, content, base_text_style);
            } else {
                let global_start = viewport.buffer_start_index().saturating_add(rel_start);
                let global_end = global_start.saturating_add(content.len());
                layers.collect_local_spans(
                    global_start..global_end,
                    &mut scratch.local_spans,
                    &mut scratch.boundaries,
                );
                if scratch.local_spans.is_empty() {
                    x = write_str_to_row(buf, x, y, text_max_x, content, base_text_style);
                } else {
                    scratch.boundaries.sort_unstable();
                    scratch.boundaries.dedup();
                    sweep_local_spans(
                        &scratch.local_spans,
                        &scratch.boundaries,
                        &mut scratch.sweep_scratch,
                        |seg_start, seg_end, resolved_style| {
                            if x >= text_max_x
                                || !content.is_char_boundary(seg_start)
                                || !content.is_char_boundary(seg_end)
                            {
                                return;
                            }
                            let style = match resolved_style {
                                Some(sp_style) => base_text_style.patch(sp_style),
                                None => base_text_style,
                            };
                            x = write_str_to_row(
                                buf,
                                x,
                                y,
                                text_max_x,
                                &content[seg_start..seg_end],
                                style,
                            );
                        },
                    );
                }
            }
        }
        if x < text_max_x {
            fill_row_rest(buf, x, y, text_max_x, tail_style);
        }
    }

    // Fill any remaining rows below the last document line.
    for row in render_slice.len()..text_rect.height as usize {
        let y = text_rect
            .y
            .saturating_add(u16::try_from(row).unwrap_or(u16::MAX));
        fill_row_rest(buf, gutter_rect.x, y, gutter_max_x, gutter_bg_style);
        fill_row_rest(buf, text_rect.x, y, text_max_x, text_bg_style);
    }
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};

    use crate::{buffer::Buffer as TextBuffer, text::TextStyleSpan};

    use super::*;

    fn build_viewport(content: &str, width: usize, height: usize, wrap: bool) -> Viewport {
        let text = TextBuffer::editable("test.txt".to_string(), content);
        let mut viewport = Viewport::new(width, height, wrap);
        viewport.refresh_window(text.tree());
        viewport
    }

    fn row_text(buf: &Buffer, rect: Rect, y: u16) -> String {
        (rect.x..rect.right())
            .map(|x| buf[(x, y)].symbol())
            .collect()
    }

    #[test]
    fn write_str_to_row_and_fill_row_rest_clip_out_of_bounds_without_panicking() {
        let mut buf = Buffer::empty(Rect::new(2, 3, 5, 2));
        let style = Style::default().fg(theme::TEXT).bg(theme::BG);

        // Out-of-bounds rows must be no-ops.
        assert_eq!(write_str_to_row(&mut buf, 2, 0, 7, "hello", style), 2);
        assert_eq!(write_str_to_row(&mut buf, 2, 5, 7, "hello", style), 2);
        fill_row_rest(&mut buf, 0, 0, 10, style);
        fill_row_rest(&mut buf, 0, 5, 10, style);

        // Out-of-bounds x and max_x on ASCII text clip cleanly to buf.area.
        let next_x = write_str_to_row(&mut buf, 0, 3, 20, "abcdef", style);
        assert_eq!(next_x, 6);
        let row3: String = (2..7).map(|x| buf[(x, 3)].symbol()).collect();
        assert_eq!(row3, "cdef ");

        // Out-of-bounds x on wide Unicode text splits wide char safely without panicking.
        let next_wide_x = write_str_to_row(&mut buf, 1, 4, 20, "漢ab", style);
        assert_eq!(next_wide_x, 5);
        let row4: String = (2..7).map(|x| buf[(x, 4)].symbol()).collect();
        assert_eq!(row4, " ab  ");

        // fill_row_rest clamps both ends to buf.area.
        fill_row_rest(&mut buf, 0, 3, 100, style);
        let cleared: String = (2..7).map(|x| buf[(x, 3)].symbol()).collect();
        assert_eq!(cleared, "     ");
    }

    #[test]
    fn decimal_digits_handles_zero_and_powers_of_ten() {
        assert_eq!(decimal_digits(0), 1);
        assert_eq!(decimal_digits(9), 1);
        assert_eq!(decimal_digits(10), 2);
        assert_eq!(decimal_digits(999), 3);
        assert_eq!(decimal_digits(1_000), 4);
        assert_eq!(decimal_digits(10_000), 5);
    }

    #[test]
    fn draw_editor_viewport_aligns_gutter_and_toggles_active_line_highlight() {
        let mut viewport = build_viewport("alpha\nbeta\n", 10, 4, false);
        viewport.set_row_column_for_test(1, 0);
        let gutter_rect = Rect::new(0, 0, 5, 4);
        let text_rect = Rect::new(5, 0, 10, 4);
        let layers = DecorationLayers::new();

        // Active line enabled: row 1 gets active gutter/sep/tail background.
        let mut enabled_term = Terminal::new(TestBackend::new(15, 4)).unwrap();
        enabled_term
            .draw(|frame| {
                draw_editor_viewport(
                    frame,
                    gutter_rect,
                    text_rect,
                    &viewport,
                    &layers,
                    EditorViewportOptions {
                        active_line: ActiveLineHighlight::Enabled,
                        gutter_line_color: None,
                    },
                );
            })
            .unwrap();
        let buf = enabled_term.backend().buffer();
        assert_eq!(row_text(buf, gutter_rect, 0), "   1│");
        assert_eq!(row_text(buf, gutter_rect, 1), "   2▌");
        assert_eq!(row_text(buf, text_rect, 0), "alpha     ");
        assert_eq!(row_text(buf, text_rect, 1), "beta      ");
        assert_eq!(buf[(3, 0)].bg, theme::BG_GUTTER);
        assert_eq!(buf[(3, 1)].bg, theme::BG_ACTIVE_GUTTER);
        assert_eq!(buf[(14, 1)].bg, theme::BG_ACTIVE_LINE);
        // Trailing rows below EOF fill with standard backgrounds.
        assert_eq!(buf[(0, 3)].bg, theme::BG_GUTTER);
        assert_eq!(buf[(5, 3)].bg, theme::BG);

        // Active line disabled: row 1 uses inactive gutter/sep/tail styling.
        let mut disabled_term = Terminal::new(TestBackend::new(15, 4)).unwrap();
        disabled_term
            .draw(|frame| {
                draw_editor_viewport(
                    frame,
                    gutter_rect,
                    text_rect,
                    &viewport,
                    &layers,
                    EditorViewportOptions {
                        active_line: ActiveLineHighlight::Disabled,
                        gutter_line_color: None,
                    },
                );
            })
            .unwrap();
        let disabled_buf = disabled_term.backend().buffer();
        assert_eq!(row_text(disabled_buf, gutter_rect, 1), "   2│");
        assert_eq!(disabled_buf[(3, 1)].bg, theme::BG_GUTTER);
        assert_eq!(disabled_buf[(14, 1)].bg, theme::BG);
    }

    #[test]
    fn draw_editor_viewport_applies_gutter_line_color_callback_and_decoration_layers() {
        let viewport = build_viewport("fn main() {}\nlet x = 1;\n", 16, 3, false);
        let gutter_rect = Rect::new(0, 0, 5, 3);
        let text_rect = Rect::new(5, 0, 16, 3);
        let mut layers = DecorationLayers::new();
        layers.push(vec![
            TextStyleSpan::new(0..2, Style::default().fg(theme::PURPLE)),
            TextStyleSpan::new(13..16, Style::default().fg(theme::CYAN)),
        ]);

        let color_fn = |line_idx: usize| match line_idx {
            0 => Some(theme::RED),
            1 => Some(theme::YELLOW),
            _ => None,
        };
        let mut terminal = Terminal::new(TestBackend::new(21, 3)).unwrap();
        terminal
            .draw(|frame| {
                draw_editor_viewport(
                    frame,
                    gutter_rect,
                    text_rect,
                    &viewport,
                    &layers,
                    EditorViewportOptions {
                        active_line: ActiveLineHighlight::Disabled,
                        gutter_line_color: Some(&color_fn),
                    },
                );
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        assert_eq!(buf[(3, 0)].fg, theme::RED);
        assert!(buf[(3, 0)].modifier.contains(Modifier::BOLD));
        assert_eq!(buf[(3, 1)].fg, theme::YELLOW);
        assert!(buf[(3, 1)].modifier.contains(Modifier::BOLD));
        assert_eq!(buf[(text_rect.x, 0)].fg, theme::PURPLE);
        assert_eq!(buf[(text_rect.x + 2, 0)].fg, theme::TEXT);
        assert_eq!(buf[(text_rect.x, 1)].fg, theme::CYAN);
        assert_eq!(buf[(text_rect.x + 3, 1)].fg, theme::TEXT);
    }

    #[test]
    fn draw_editor_viewport_preserves_alignment_across_split_wide_char() {
        for (content, expected_row) in [("漢abc\n", " abc"), ("😀xy\n", " xy ")] {
            let mut viewport = build_viewport(content, 4, 2, false);
            viewport.set_start_of_line_for_test(1);

            let gutter_rect = Rect::new(0, 0, 3, 2);
            let text_rect = Rect::new(3, 0, 4, 2);
            let layers = DecorationLayers::new();
            let mut terminal = Terminal::new(TestBackend::new(7, 2)).unwrap();
            terminal
                .draw(|frame| {
                    draw_editor_viewport(
                        frame,
                        gutter_rect,
                        text_rect,
                        &viewport,
                        &layers,
                        EditorViewportOptions::default(),
                    );
                })
                .unwrap();

            let buf = terminal.backend().buffer();
            let rendered_text = row_text(buf, text_rect, 0);
            assert_eq!(
                rendered_text, expected_row,
                "expected pad_cols alignment for {content:?}, got {rendered_text:?}"
            );
        }
    }
}
