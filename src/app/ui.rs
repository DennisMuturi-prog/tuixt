use std::{
    borrow::Cow,
    cmp::{max, min},
};

use ratatui::{
    Frame,
    layout::{Alignment, Position},
    prelude::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, List, ListItem, Paragraph, Wrap},
};
use unicode_truncate::UnicodeTruncateStr;

use crate::text::{fast_str_width, fast_unicode_truncate, fast_unicode_truncate_start};

use super::*;

const SPACES_POOL: &str = "                                                                                                                                                                                                                                                                ";

#[inline]
fn spaces(n: usize) -> Cow<'static, str> {
    if n <= SPACES_POOL.len() {
        Cow::Borrowed(&SPACES_POOL[..n])
    } else {
        Cow::Owned(" ".repeat(n))
    }
}

/// Writes a slice of text directly to a single row of `ratatui::buffer::Buffer`,
/// using a zero-overhead ASCII slice fast path and falling back to
/// `Buffer::set_stringn` for non-ASCII / wide Unicode text. Returns the new `x`.
#[inline]
fn write_str_to_row(
    buf: &mut ratatui::buffer::Buffer,
    x: u16,
    y: u16,
    max_x: u16,
    text: &str,
    style: Style,
) -> u16 {
    if x >= max_x || text.is_empty() {
        return x;
    }
    let remaining = (max_x - x) as usize;
    let bytes = text.as_bytes();
    if bytes.iter().all(|&b| (0x20..=0x7e).contains(&b)) {
        let count = bytes.len().min(remaining);
        let row_start = (y - buf.area.y) as usize * buf.area.width as usize + (x - buf.area.x) as usize;
        let cells = &mut buf.content[row_start..row_start + count];
        for (cell, &b) in cells.iter_mut().zip(&bytes[..count]) {
            if b != b' ' || cell.symbol() != " " {
                cell.set_char(b as char);
            }
            cell.set_style(style);
        }
        x + count as u16
    } else {
        let (next_x, _) = buf.set_stringn(x, y, text, remaining, style);
        next_x
    }
}

/// Fills `x..max_x` on row `y` with spaces using `style`, using direct slice
/// iteration and avoiding `CompactString` writes on cells already holding `" "`.
#[inline]
fn fill_row_rest(
    buf: &mut ratatui::buffer::Buffer,
    x: u16,
    y: u16,
    max_x: u16,
    style: Style,
) {
    if x >= max_x {
        return;
    }
    let count = (max_x - x) as usize;
    let row_start =
        (y - buf.area.y) as usize * buf.area.width as usize + (x - buf.area.x) as usize;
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
fn render_spans_row(
    buf: &mut ratatui::buffer::Buffer,
    area: Rect,
    spans: &[Span<'_>],
    bg: Color,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let y = area.y;
    let max_x = area.x + area.width;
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

impl App {
    pub(super) fn draw_synchronized(&mut self, terminal: &mut DefaultTerminal) -> io::Result<()> {
        execute!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
        let res = terminal.draw(|frame| self.draw(frame)).map(|_| ());
        let _ = execute!(terminal.backend_mut(), EndSynchronizedUpdate);
        res
    }
    pub(super) fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        if area.width < 11 || area.height < 11 {
            frame.render_widget(
                Block::default().style(Style::default().bg(theme::BG_DEEP).fg(theme::TEXT)),
                area,
            );
            let msg = Paragraph::new(vec![
                Line::from(Span::styled(
                    "◇ tuixt",
                    Style::default()
                        .fg(theme::ACCENT)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "Terminal too small",
                    Style::default()
                        .fg(theme::TEXT_BRIGHT)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    "Please resize the window",
                    Style::default().fg(theme::TEXT_MUTED),
                )),
            ])
            .alignment(Alignment::Center);
            frame.render_widget(msg, area);
            return;
        }
        if self.screen == Screen::Editor && !self.documents.is_empty() {
            // Line-number thresholds can change the gutter width while editing.
            self.sync_active_document_size();
            self.ensure_syntax_window_for_viewport();
        }
        if self.screen == Screen::Init || self.documents.is_empty() {
            if self.explorer.open {
                let explorer_width = (area.width / 3)
                    .clamp(20, 38)
                    .min(area.width.saturating_sub(24));
                if explorer_width >= 14 {
                    let exp_rect = Rect::new(area.x, area.y, explorer_width, area.height);
                    let init_rect = Rect::new(
                        area.x + explorer_width,
                        area.y,
                        area.width.saturating_sub(explorer_width),
                        area.height,
                    );
                    self.draw_file_explorer(frame, exp_rect);
                    self.draw_init_screen(frame, init_rect);
                    return;
                }
            }
            self.draw_init_screen(frame, area);
            return;
        }

        let top_area = Rect::new(area.x, area.y, area.width, 2);
        let middle_h = area.height.saturating_sub(5);
        let middle_area = Rect::new(area.x, area.y + 2, area.width, middle_h);
        let footer_area = Rect::new(area.x, area.y + 2 + middle_h, area.width, 3);

        self.draw_top_bar(frame, top_area);

        let explorer_area = if self.explorer.open {
            let explorer_width = (middle_area.width / 3)
                .clamp(20, 38)
                .min(middle_area.width.saturating_sub(12));
            if explorer_width >= 14 {
                let exp_rect =
                    Rect::new(middle_area.x, middle_area.y, explorer_width, middle_area.height);
                let ed_rect = Rect::new(
                    middle_area.x + explorer_width,
                    middle_area.y,
                    middle_area.width.saturating_sub(explorer_width),
                    middle_area.height,
                );
                Some((exp_rect, ed_rect))
            } else {
                None
            }
        } else {
            None
        };
        let editor_area = explorer_area.map(|(_, e)| e).unwrap_or(middle_area);
        if let Some((exp_area, _)) = explorer_area {
            self.draw_file_explorer(frame, exp_area);
        }

        let gutter_width = self.editor_gutter_width().min(editor_area.width);
        let gutter_rect = Rect::new(editor_area.x, editor_area.y, gutter_width, editor_area.height);
        let text_rect = Rect::new(
            editor_area.x + gutter_width,
            editor_area.y,
            editor_area.width.saturating_sub(gutter_width),
            editor_area.height,
        );

        self.render_editor_gutter_and_text(frame, gutter_rect, text_rect);

        if matches!(
            self.active_document().mode,
            Mode::Insert | Mode::Normal | Mode::Visual
        ) && !self.explorer.open
            && !self.close_tab_confirm
            && self.active_document().hover_popup.is_none()
            && self.active_document().help_popup.is_none()
            && !matches!(
                self.active_file().code_actions,
                CodeActionUiState::Open(_) | CodeActionUiState::Pending { .. }
            )
        {
            frame.set_cursor_position(Position::new(
                text_rect.x + self.active_viewport().column_number as u16,
                text_rect.y + self.active_viewport().row_number as u16,
            ))
        }

        let current_line = self.current_hard_line() + 1;
        let current_col = self.active_viewport().line_column + 1;
        self.draw_footer(frame, footer_area, current_line, current_col);

        if let Mode::Exiting = self.active_document().mode {
            Self::draw_confirm_dialog(
                frame,
                area,
                " Exit ",
                "Save changes before exiting?",
                "(y)",
                "Save & quit",
                "(n/q)",
                "Discard & quit",
                theme::RED,
            );
        }

        if self.close_tab_confirm {
            Self::draw_confirm_dialog(
                frame,
                area,
                " Close Tab ",
                "Save changes before closing this tab?",
                "(y)",
                "Save & close",
                "(n/q)",
                "Discard & close",
                theme::ORANGE,
            );
        }

        if matches!(self.active_document().mode, Mode::Insert)
            && !self.explorer.open
            && matches!(self.active_file().completion, CompletionUiState::Open(_))
        {
            self.draw_completion_popup(frame, area, text_rect);
        }

        if matches!(self.active_document().mode, Mode::Normal | Mode::Visual) {
            match self.active_file().code_actions {
                CodeActionUiState::Open(ref state) => {
                    self.draw_code_actions_popup(frame, area, state);
                }
                CodeActionUiState::Pending { resolving, .. } => {
                    self.draw_code_actions_loading_popup(frame, area, resolving);
                }
                _ => {}
            }
        }
        if self.active_document().hover_popup.is_some() {
            self.draw_hover_popup(frame, area);
        }
        if self.active_document().help_popup.is_some() {
            self.draw_help_popup(frame, area);
        }
        if let Some(ref request) = self.show_message_request {
            self.draw_show_message_popup(frame, area, request);
        }
    }

    /// Direct zero-allocation renderer for the editor gutter and text viewport.
    /// Writes directly into `frame.buffer_mut()`, avoiding per-token `String`,
    /// `Span`, `Line`, and `Paragraph` allocations and redundant background fills.
    fn render_editor_gutter_and_text(
        &self,
        frame: &mut Frame,
        gutter_rect: Rect,
        text_rect: Rect,
    ) {
        let layers = self.editor_decoration_layers();
        let viewport = self.active_viewport();
        let view = self.active_view();
        let window_text = &viewport.window_text;
        let active_row = viewport.row_number;
        let show_active = !self.explorer.open;
        let number_width = (gutter_rect.width as usize).saturating_sub(1).max(1);
        let mut line_number_display = viewport.top_visible_line.hard_line_info.hard_line_no + 1;
        let has_diagnostics = !self.active_file().diagnostics.is_empty();

        let base_text_style = Style::default().fg(theme::TEXT).bg(theme::BG);
        let gutter_bg_style = Style::default().bg(theme::BG_GUTTER);
        let text_bg_style = Style::default().bg(theme::BG);
        let active_bg_style = Style::default().bg(theme::BG_ACTIVE_LINE);
        let text_max_x = text_rect.x + text_rect.width;
        let gutter_max_x = gutter_rect.x + gutter_rect.width;

        let mut local_spans: Vec<(usize, usize, Style)> = Vec::with_capacity(32);
        let mut boundaries: Vec<usize> = Vec::with_capacity(64);
        let mut num_buf = [b' '; 20];

        let top_idx = viewport.top_visible_line.pos_into_render_lines;
        let max_rows = (text_rect.height as usize).min(view.height);
        let render_slice = if top_idx < viewport.render_lines.len() {
            let end = (top_idx + max_rows).min(viewport.render_lines.len());
            &viewport.render_lines[top_idx..end]
        } else {
            &[]
        };

        let buf = frame.buffer_mut();

        for (visible_idx, line) in render_slice.iter().enumerate() {
            let y = text_rect.y + visible_idx as u16;
            let is_current = show_active && visible_idx == active_row;

            // ── Gutter cell write ──────────────────────────────────────
            if gutter_rect.width > 0 {
                let row_bg = if is_current {
                    theme::BG_ACTIVE_GUTTER
                } else {
                    theme::BG_GUTTER
                };
                let diag_style = if has_diagnostics {
                    self.line_diagnostic_severity(line_number_display - 1)
                        .map(|sev| {
                            Style::default()
                                .fg(Self::diagnostic_color(sev))
                                .bg(row_bg)
                                .add_modifier(Modifier::BOLD)
                        })
                } else {
                    None
                };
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
                let (show_num, next_line) = match line.line_type {
                    LineType::Independent | LineType::Empty => {
                        (true, Some(line_number_display + 1))
                    }
                    LineType::Start => (true, None),
                    LineType::Between => (false, None),
                    LineType::End => (false, Some(line_number_display + 1)),
                };
                let mut gx = gutter_rect.x;
                if show_num {
                    let w = format_right_aligned_usize(line_number_display, number_width, &mut num_buf);
                    let count = w.min(gutter_rect.width.saturating_sub(1) as usize);
                    let g_start = (y - buf.area.y) as usize * buf.area.width as usize
                        + (gx - buf.area.x) as usize;
                    for (cell, &b) in buf.content[g_start..g_start + count]
                        .iter_mut()
                        .zip(&num_buf[..count])
                    {
                        if b != b' ' || cell.symbol() != " " {
                            cell.set_char(b as char);
                        }
                        cell.set_style(number_style);
                    }
                    gx += count as u16;
                } else {
                    let blank_style = Style::default().bg(row_bg).fg(theme::TEXT_DIM);
                    let end_gx = (gutter_rect.x + number_width as u16).min(gutter_max_x);
                    fill_row_rest(buf, gx, y, end_gx, blank_style);
                    gx = end_gx;
                }
                if gx < gutter_max_x {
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
                    gx += 1;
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
            if matches!(line.line_type, LineType::Empty) {
                fill_row_rest(buf, text_rect.x, y, text_max_x, tail_style);
                continue;
            }
            let line_end = (line.start_in_buffer + line.length).min(window_text.len());
            let start = line.start_in_buffer.min(line_end);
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
            let display_end = start + display_len;
            let (content, global_start) = if view.wrap {
                (&window_text[start..display_end], viewport.buffer_start_index + start)
            } else if line.width <= viewport.start_of_line {
                fill_row_rest(buf, text_rect.x, y, text_max_x, tail_style);
                continue;
            } else {
                let suffix_width = line.width - viewport.start_of_line;
                let (suffix, _) =
                    fast_unicode_truncate_start(&window_text[start..display_end], suffix_width);
                let prefix_difference = display_len.saturating_sub(suffix.len());
                let (trimmed, _) = fast_unicode_truncate(suffix, view.width);
                (
                    trimmed,
                    viewport.buffer_start_index + start + prefix_difference,
                )
            };

            let mut x = text_rect.x;
            if !content.is_empty() {
                if layers.is_empty() {
                    x = write_str_to_row(buf, x, y, text_max_x, content, base_text_style);
                } else {
                    let global_end = global_start + content.len();
                    layers.collect_local_spans(
                        global_start..global_end,
                        &mut local_spans,
                        &mut boundaries,
                    );
                    if local_spans.is_empty() {
                        x = write_str_to_row(buf, x, y, text_max_x, content, base_text_style);
                    } else {
                        boundaries.sort_unstable();
                        boundaries.dedup();
                        for pair in boundaries.windows(2) {
                            if x >= text_max_x {
                                break;
                            }
                            let seg_start = pair[0];
                            let seg_end = pair[1];
                            if seg_start >= seg_end
                                || !content.is_char_boundary(seg_start)
                                || !content.is_char_boundary(seg_end)
                            {
                                continue;
                            }
                            let mut style = base_text_style;
                            for &(ls, le, sp_style) in &local_spans {
                                if ls <= seg_start && seg_start < le {
                                    style = style.patch(sp_style);
                                }
                            }
                            x = write_str_to_row(
                                buf,
                                x,
                                y,
                                text_max_x,
                                &content[seg_start..seg_end],
                                style,
                            );
                        }
                    }
                }
            }
            if x < text_max_x {
                fill_row_rest(buf, x, y, text_max_x, tail_style);
            }
        }

        // Fill any remaining rows below the last document line.
        for row in render_slice.len()..text_rect.height as usize {
            let y = text_rect.y + row as u16;
            fill_row_rest(buf, gutter_rect.x, y, gutter_max_x, gutter_bg_style);
            fill_row_rest(buf, text_rect.x, y, text_max_x, text_bg_style);
        }
    }

    fn draw_top_bar(&self, frame: &mut Frame, area: Rect) {
        if area.height < 2 || area.width == 0 {
            return;
        }
        let tab_area = Rect::new(area.x, area.y, area.width, 1);
        let crumb_area = Rect::new(area.x, area.y + 1, area.width, 1);
        let width = tab_area.width as usize;

        // ── Tab strip ──────────────────────────────────────────────────
        let mut spans = vec![
            Span::styled(
                "  ◆ ",
                Style::default()
                    .fg(theme::ACCENT)
                    .bg(theme::BG_HEADER)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "tuixt",
                Style::default()
                    .fg(theme::TEXT_BRIGHT)
                    .bg(theme::BG_HEADER)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "  │  ",
                Style::default().fg(theme::BORDER).bg(theme::BG_HEADER),
            ),
        ];
        spans.extend(self.tab_bar_spans());
        let left_width: usize = spans.iter().map(|s| fast_str_width(&s.content)).sum();

        let lang = Self::language_label(&self.active_file().file_path);
        let tab_count = self.documents.len();
        let right = vec![
            Span::styled(
                format!(" {lang} "),
                Style::default()
                    .fg(theme::CYAN)
                    .bg(theme::BADGE_BG)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    "  {} tab{}  ",
                    tab_count,
                    if tab_count == 1 { "" } else { "s" }
                ),
                Style::default().fg(theme::TEXT_MUTED).bg(theme::BG_HEADER),
            ),
        ];
        let right_width: usize = right.iter().map(|s| fast_str_width(&s.content)).sum();
        if left_width + right_width < width {
            spans.push(Span::styled(
                spaces(width - left_width - right_width),
                Style::default().bg(theme::BG_HEADER),
            ));
            spans.extend(right);
        }
        render_spans_row(frame.buffer_mut(), tab_area, &spans, theme::BG_HEADER);

        // ── Breadcrumb / context strip ─────────────────────────────────
        let mut crumbs = vec![Span::styled(
            "  ",
            Style::default().bg(theme::BG_BREADCRUMB),
        )];
        let file_path = &self.active_file().file_path;
        if file_path.is_empty() {
            crumbs.push(Span::styled(
                "untitled",
                Style::default()
                    .fg(theme::TEXT_BRIGHT)
                    .bg(theme::BG_BREADCRUMB)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            let path = Path::new(file_path);
            let mut count = 0usize;
            for component in path.components() {
                if !matches!(
                    component,
                    std::path::Component::RootDir | std::path::Component::CurDir
                ) {
                    count += 1;
                }
            }
            if count == 0 {
                crumbs.push(Span::styled(
                    file_path.as_str(),
                    Style::default()
                        .fg(theme::TEXT_BRIGHT)
                        .bg(theme::BG_BREADCRUMB)
                        .add_modifier(Modifier::BOLD),
                ));
            } else {
                let mut idx = 0usize;
                for component in path.components() {
                    if matches!(
                        component,
                        std::path::Component::RootDir | std::path::Component::CurDir
                    ) {
                        continue;
                    }
                    let is_last = idx + 1 == count;
                    if idx > 0 {
                        crumbs.push(Span::styled(
                            "  ›  ",
                            Style::default().fg(theme::BORDER).bg(theme::BG_BREADCRUMB),
                        ));
                    }
                    let style = if is_last {
                        Style::default()
                            .fg(theme::TEXT_BRIGHT)
                            .bg(theme::BG_BREADCRUMB)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                            .fg(theme::TEXT_MUTED)
                            .bg(theme::BG_BREADCRUMB)
                    };
                    crumbs.push(Span::styled(component.as_os_str().to_string_lossy(), style));
                    idx += 1;
                }
            }
        }
        let dirty = self
            .buffers
            .get(self.active_document().buffer_id)
            .is_some_and(|buffer| buffer.is_dirty());
        if dirty {
            crumbs.push(Span::styled(
                "  ● unsaved",
                Style::default()
                    .fg(theme::ORANGE)
                    .bg(theme::BG_BREADCRUMB)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        let crumb_left: usize = crumbs.iter().map(|s| fast_str_width(&s.content)).sum();
        let mut right = Vec::new();
        if let Some(ref info) = self.server_info {
            right.push(Span::styled(
                "● ",
                Style::default().fg(theme::GREEN).bg(theme::BG_BREADCRUMB),
            ));
            right.push(Span::styled(
                info.name.as_str(),
                Style::default()
                    .fg(theme::TEXT_MUTED)
                    .bg(theme::BG_BREADCRUMB),
            ));
            right.push(Span::styled(
                "   ",
                Style::default().bg(theme::BG_BREADCRUMB),
            ));
        }
        right.push(Span::styled(
            "UTF-8  ·  LF  ",
            Style::default()
                .fg(theme::TEXT_DIM)
                .bg(theme::BG_BREADCRUMB),
        ));
        let right_width: usize = right.iter().map(|s| fast_str_width(&s.content)).sum();
        let width = crumb_area.width as usize;
        if crumb_left + right_width < width {
            crumbs.push(Span::styled(
                spaces(width - crumb_left - right_width),
                Style::default().bg(theme::BG_BREADCRUMB),
            ));
            crumbs.extend(right);
        }
        render_spans_row(frame.buffer_mut(), crumb_area, &crumbs, theme::BG_BREADCRUMB);
    }

    pub(super) fn language_label(path: &str) -> &'static str {
        match Path::new(path)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            .as_deref()
        {
            Some("rs") => "RUST",
            Some("toml") => "TOML",
            Some("md") => "MARKDOWN",
            Some("json") => "JSON",
            Some("js" | "jsx") => "JAVASCRIPT",
            Some("ts" | "tsx") => "TYPESCRIPT",
            Some("py") => "PYTHON",
            Some("c" | "h") => "C",
            Some("cpp" | "cc" | "cxx" | "hh" | "hpp" | "hxx") => "C++",
            Some("go") => "GO",
            Some("sh" | "bash" | "zsh") => "SHELL",
            Some("yaml" | "yml") => "YAML",
            Some("html") => "HTML",
            Some("css") => "CSS",
            Some("txt") => "TEXT",
            _ => "PLAIN",
        }
    }

    fn draw_footer(&self, frame: &mut Frame, area: Rect, current_line: usize, current_col: usize) {
        if area.height < 3 || area.width == 0 {
            return;
        }
        let status_area = Rect::new(area.x, area.y, area.width, 1);
        let message_area = Rect::new(area.x, area.y + 1, area.width, 1);
        let hint_area = Rect::new(area.x, area.y + 2, area.width, 1);
        let width = area.width as usize;

        // ── Status line ────────────────────────────────────────────────
        let (mode_label, mode_color) = match self.active_document().mode {
            Mode::Normal => (" NORMAL ", theme::ACCENT),
            Mode::Insert => (" INSERT ", theme::GREEN),
            Mode::Visual => (" VISUAL ", theme::PURPLE),
            Mode::Exiting => (" EXITING ", theme::RED),
        };
        let mut left = vec![
            Span::styled(
                mode_label,
                Style::default()
                    .fg(theme::BG_DEEP)
                    .bg(mode_color)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("  ", Style::default().bg(theme::BG_HEADER)),
        ];
        let file_name: &str = if self.active_file().file_path.is_empty() {
            "untitled"
        } else {
            Path::new(&self.active_file().file_path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&self.active_file().file_path)
        };
        left.push(Span::styled(
            file_name,
            Style::default()
                .fg(theme::TEXT_BRIGHT)
                .bg(theme::BG_HEADER)
                .add_modifier(Modifier::BOLD),
        ));
        if self
            .buffers
            .get(self.active_document().buffer_id)
            .is_some_and(|buffer| buffer.is_dirty())
        {
            left.push(Span::styled(
                " ●",
                Style::default()
                    .fg(theme::ORANGE)
                    .bg(theme::BG_HEADER)
                    .add_modifier(Modifier::BOLD),
            ));
        }

        let (errors, warnings) = self.diagnostic_counts();
        let mut right = Vec::new();
        if errors > 0 {
            right.push(Span::styled(
                format!("✖ {errors}"),
                Style::default()
                    .fg(theme::RED)
                    .bg(theme::BG_HEADER)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        if warnings > 0 {
            if !right.is_empty() {
                right.push(Span::styled("  ", Style::default().bg(theme::BG_HEADER)));
            }
            right.push(Span::styled(
                format!("▲ {warnings}"),
                Style::default()
                    .fg(theme::YELLOW)
                    .bg(theme::BG_HEADER)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        if right.is_empty() {
            right.push(Span::styled(
                "✓ clean",
                Style::default().fg(theme::GREEN).bg(theme::BG_HEADER),
            ));
        }
        right.push(Span::styled(
            "  │  ",
            Style::default().fg(theme::BORDER).bg(theme::BG_HEADER),
        ));
        right.push(Span::styled(
            format!("Ln {current_line}, Col {current_col}"),
            Style::default().fg(theme::TEXT).bg(theme::BG_HEADER),
        ));
        right.push(Span::styled(
            "  │  ",
            Style::default().fg(theme::BORDER).bg(theme::BG_HEADER),
        ));
        right.push(Span::styled(
            format!("{}  ", Self::language_label(&self.active_file().file_path)),
            Style::default().fg(theme::CYAN).bg(theme::BG_HEADER),
        ));

        let left_width: usize = left.iter().map(|s| fast_str_width(&s.content)).sum();
        let right_width: usize = right.iter().map(|s| fast_str_width(&s.content)).sum();
        if left_width + right_width < width {
            left.push(Span::styled(
                spaces(width - left_width - right_width),
                Style::default().bg(theme::BG_HEADER),
            ));
            left.extend(right);
        }
        render_spans_row(frame.buffer_mut(), status_area, &left, theme::BG_HEADER);

        // ── Message / diagnostics line ─────────────────────────────────
        let logs = self.build_logs_footer();
        let mut message_spans = vec![Span::styled("  ", Style::default().bg(theme::SURFACE))];
        if logs.spans.is_empty() {
            message_spans.push(Span::styled(
                "Ready",
                Style::default()
                    .fg(theme::TEXT_DIM)
                    .bg(theme::SURFACE)
                    .add_modifier(Modifier::ITALIC),
            ));
        } else {
            message_spans.extend(logs.spans);
        }
        render_spans_row(frame.buffer_mut(), message_area, &message_spans, theme::SURFACE);

        // ── Key hints line ─────────────────────────────────────────────
        self.render_footer_hint_row(frame.buffer_mut(), hint_area);
    }

    fn render_footer_hint_row(&self, buf: &mut ratatui::buffer::Buffer, area: Rect) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let y = area.y;
        let max_x = area.x + area.width;
        let bg = theme::BG_BREADCRUMB;
        if let Some(input) = &self.active_document().search_input {
            let prefix = if input.forward { "/ " } else { "? " };
            let mut x = write_str_to_row(buf, area.x, y, max_x, "  ", Style::default().bg(bg));
            x = write_str_to_row(
                buf,
                x,
                y,
                max_x,
                prefix,
                Style::default()
                    .fg(theme::YELLOW)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            );
            x = write_str_to_row(
                buf,
                x,
                y,
                max_x,
                &input.query,
                Style::default().fg(theme::TEXT_BRIGHT).bg(bg),
            );
            x = write_str_to_row(
                buf,
                x,
                y,
                max_x,
                "▏",
                Style::default().fg(theme::YELLOW).bg(bg),
            );
            fill_row_rest(buf, x, y, max_x, Style::default().bg(bg));
            return;
        }

        let (text, accent): (&'static str, Color) = if self.explorer.open {
            (
                "(j/k) move / (Enter) open / (h/l) collapse/expand / (Space e/Esc) close",
                theme::CYAN,
            )
        } else if self.close_tab_confirm {
            (
                "(y) save & close / (n/q) discard / (Esc) cancel",
                theme::RED,
            )
        } else if self.active_document().help_popup.is_some() {
            (
                "(h/j/k/l/w/b) move / (gg/G) ends / (v/y) visual-yank / (/) search / (q/Esc/F1) close",
                theme::CYAN,
            )
        } else if self.active_document().hover_popup.is_some() {
            (
                "(h/j/k/l/w/b) move / (gg/G) ends / (v/y) visual-yank / (/) search / (f/t/{/}) / (q/Esc) close",
                theme::CYAN,
            )
        } else if matches!(self.active_document().mode, Mode::Normal | Mode::Visual)
            && matches!(self.active_file().code_actions, CodeActionUiState::Open(_))
        {
            (
                "(j/k/↑/↓) select / (Enter) apply / (Esc) close",
                theme::PURPLE,
            )
        } else if matches!(self.active_document().mode, Mode::Normal | Mode::Visual)
            && matches!(
                self.active_file().code_actions,
                CodeActionUiState::Pending { .. }
            )
        {
            ("(Esc) cancel", theme::YELLOW)
        } else {
            match self.active_document().mode {
                Mode::Normal => match self.active_document().pending_operator {
                    Some(PendingOperator::Leader) => (
                        "<Space> ... (e) explorer / (l) lsp / (c) close tab",
                        theme::YELLOW,
                    ),
                    Some(PendingOperator::Goto) => (
                        "g ... (d) definition / (t) next tab / (T) previous tab",
                        theme::YELLOW,
                    ),
                    Some(PendingOperator::LeaderLsp) => (
                        "<Space>l ... (a) actions / (f) format",
                        theme::YELLOW,
                    ),
                    Some(PendingOperator::Delete) => ("d ... (d) delete line", theme::YELLOW),
                    Some(PendingOperator::Yank) => ("y ... (y) yank line", theme::YELLOW),
                    Some(PendingOperator::NextBracket) => {
                        ("] ... (d) next diagnostic", theme::YELLOW)
                    }
                    Some(PendingOperator::PrevBracket) => {
                        ("[ ... (d) previous diagnostic", theme::YELLOW)
                    }
                    None => (
                        "(i) insert / (v) visual / (<Space>e) files / (gt) tabs / (C-s) save",
                        theme::ACCENT,
                    ),
                },
                Mode::Insert => {
                    if matches!(self.active_file().completion, CompletionUiState::Open(_)) {
                        (
                            "(↑/↓) select / (F2) focus docs / (Enter/Tab) accept / (Esc) close",
                            theme::CYAN,
                        )
                    } else {
                        ("(Esc) normal / (Ctrl+Space) complete", theme::GREEN)
                    }
                }
                Mode::Exiting => ("(y) save & quit / (n/q) quit", theme::RED),
                Mode::Visual => match self.active_document().pending_operator {
                    Some(PendingOperator::Leader) => (
                        "<Space> ... (e) explorer / (l) lsp / (c) close tab",
                        theme::YELLOW,
                    ),
                    Some(PendingOperator::Goto) => (
                        "g ... (d) definition / (t) next tab / (T) previous tab",
                        theme::YELLOW,
                    ),
                    Some(PendingOperator::LeaderLsp) => (
                        "<Space>l ... (a) actions / (f) format",
                        theme::YELLOW,
                    ),
                    Some(PendingOperator::Delete) => ("d ... (d) delete line", theme::YELLOW),
                    Some(PendingOperator::Yank) => ("y ... (y) yank line", theme::YELLOW),
                    Some(PendingOperator::NextBracket) => {
                        ("] ... (d) next diagnostic", theme::YELLOW)
                    }
                    Some(PendingOperator::PrevBracket) => {
                        ("[ ... (d) previous diagnostic", theme::YELLOW)
                    }
                    None => (
                        "(d) delete / (y) yank / (c) change / (<Space>l) lsp / (Esc) normal",
                        theme::PURPLE,
                    ),
                },
            }
        };

        let key_style = Style::default()
            .fg(accent)
            .bg(bg)
            .add_modifier(Modifier::BOLD);
        let desc_style = Style::default().fg(theme::TEXT_MUTED).bg(bg);
        let mut x = write_str_to_row(buf, area.x, y, max_x, "  ", Style::default().bg(bg));
        let mut rest = text;
        while !rest.is_empty() && x < max_x {
            let Some(pos) = rest.find(['(', '<']) else {
                x = write_str_to_row(buf, x, y, max_x, rest, desc_style);
                break;
            };
            if pos > 0 {
                x = write_str_to_row(buf, x, y, max_x, &rest[..pos], desc_style);
            }
            let close = if rest.as_bytes()[pos] == b'(' {
                ')'
            } else {
                '>'
            };
            if let Some(rel_end) = rest[pos + 1..].find(close) {
                let end = pos + 1 + rel_end + 1;
                x = write_str_to_row(buf, x, y, max_x, &rest[pos..end], key_style);
                rest = &rest[end..];
            } else {
                x = write_str_to_row(buf, x, y, max_x, rest, desc_style);
                break;
            }
        }
        fill_row_rest(buf, x, y, max_x, Style::default().bg(bg));
    }

    pub(super) fn popup_shadow(frame: &mut Frame, rect: Rect) {
        let area = frame.area();
        let x = rect.x.saturating_add(1);
        let y = rect.y.saturating_add(1);
        let max_x = area.x.saturating_add(area.width);
        let max_y = area.y.saturating_add(area.height);
        if x >= max_x || y >= max_y || rect.width == 0 || rect.height == 0 {
            return;
        }
        let width = rect.width.min(max_x.saturating_sub(x));
        let height = rect.height.min(max_y.saturating_sub(y));
        if width > 0 && height > 0 {
            frame.render_widget(
                Block::default().style(Style::default().bg(theme::SHADOW)),
                Rect::new(x, y, width, height),
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_confirm_dialog(
        frame: &mut Frame,
        area: Rect,
        title: &str,
        question: &str,
        save_key: &str,
        save_label: &str,
        discard_key: &str,
        discard_label: &str,
        accent: Color,
    ) {
        let popup_width = (fast_str_width(question) as u16 + 10)
            .max(68)
            .min(area.width.saturating_sub(2))
            .max(20);
        let popup_height = 8u16.min(area.height);
        let x = area.x + area.width.saturating_sub(popup_width) / 2;
        let y = area.y + area.height.saturating_sub(popup_height) / 2;
        let popup_rect = Rect::new(x, y, popup_width, popup_height);
        Self::popup_shadow(frame, popup_rect);

        let lines = vec![
            Line::from(""),
            Line::from(Span::styled(
                question.to_string(),
                Style::default()
                    .fg(theme::TEXT_BRIGHT)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(vec![
                Span::styled(format!(" {save_key} "), theme::key_style(theme::GREEN)),
                Span::styled(
                    format!(" {save_label}     "),
                    Style::default().fg(theme::TEXT),
                ),
                Span::styled(format!(" {discard_key} "), theme::key_style(theme::YELLOW)),
                Span::styled(
                    format!(" {discard_label} "),
                    Style::default().fg(theme::TEXT),
                ),
            ]),
            Line::from(""),
            Line::from(Span::styled(
                "Enter / Y confirm   ·   N / Q discard   ·   Esc cancel",
                Style::default().fg(theme::TEXT_DIM),
            )),
        ];
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(accent))
            .title(Span::styled(
                title.to_string(),
                Style::default().fg(accent).add_modifier(Modifier::BOLD),
            ))
            .style(Style::default().bg(theme::OVERLAY));
        let paragraph = Paragraph::new(lines)
            .alignment(Alignment::Center)
            .block(block)
            .wrap(Wrap { trim: false });
        frame.render_widget(Clear, popup_rect);
        frame.render_widget(paragraph, popup_rect);
    }

    pub(super) fn draw_hover_popup(&mut self, frame: &mut Frame, area: Rect) {
        if let Some(ref mut pane) = self.active_document_mut().hover_popup {
            Self::draw_read_only_surface(frame, area, pane, "Documentation", 76, 14);
        }
    }
    pub(super) fn draw_help_popup(&mut self, frame: &mut Frame, area: Rect) {
        if let Some(ref mut pane) = self.active_document_mut().help_popup {
            Self::draw_read_only_surface(frame, area, pane, "Help", 78, 30);
        }
    }
    fn draw_read_only_surface(
        frame: &mut Frame,
        area: Rect,
        pane: &mut FloatingPane,
        label: &str,
        max_width: usize,
        max_height: usize,
    ) {
        let max_content_w =
            crate::render::max_line_width(pane.buffer.text()).clamp(28, max_width) as u16;
        let body_height =
            crate::text::TextSource::line_count(pane.buffer.text()).clamp(1, max_height) as u16;
        let popup_width = (max_content_w + 4).min(area.width);
        let popup_height = (body_height + 2).min(area.height);
        let x = area.x + (area.width.saturating_sub(popup_width)) / 2;
        let y = area.y + (area.height.saturating_sub(popup_height)) / 2;
        let popup_rect = Rect::new(x, y, popup_width, popup_height);
        pane.resize(
            popup_width.saturating_sub(2).max(1) as usize,
            popup_height.saturating_sub(2).max(1) as usize,
        );
        let title = match pane.search_prompt() {
            Some((query, forward)) => {
                format!(
                    " {label} [RO]  {}{} ",
                    if forward { '/' } else { '?' },
                    query
                )
            }
            None => format!(" {label} [RO] "),
        };
        Self::popup_shadow(frame, popup_rect);
        let options = crate::render::TextViewOptions {
            title: Some(title),
            border: true,
            border_style: Style::default().fg(theme::BORDER_FOCUS),
            title_style: Style::default()
                .fg(theme::ACCENT_BRIGHT)
                .bg(theme::OVERLAY)
                .add_modifier(Modifier::BOLD),
            background: Some(theme::OVERLAY),
            base_style: crate::render::decorations::doc_text_style().bg(theme::OVERLAY),
            show_cursor: true,
            clear: true,
            line_numbers: false,
        };
        if let Some(position) = crate::render::draw_text_view(
            frame,
            popup_rect,
            &pane.view,
            pane.buffer.text(),
            pane.buffer.styles(),
            &options,
        ) {
            frame.set_cursor_position(position);
        }
    }
    pub(super) fn tab_bar_spans(&self) -> Vec<Span<'static>> {
        let mut spans = Vec::new();
        for (idx, doc) in self.documents.iter().enumerate() {
            let name = if doc.file.file_path.is_empty() {
                "untitled".to_string()
            } else {
                Path::new(&doc.file.file_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| doc.file.file_path.clone())
            };
            let (truncated, _) = name.unicode_truncate(22);
            let name = if truncated.len() < name.len() {
                format!("{truncated}…")
            } else {
                name
            };
            let dirty = self
                .buffers
                .get(doc.buffer_id)
                .is_some_and(|buffer| buffer.is_dirty());
            if idx == self.active_document {
                spans.push(Span::styled(
                    "▌",
                    Style::default()
                        .fg(theme::ACCENT)
                        .bg(theme::TAB_ACTIVE_BG)
                        .add_modifier(Modifier::BOLD),
                ));
                spans.push(Span::styled(
                    format!(" {name} "),
                    Style::default()
                        .fg(theme::TEXT_BRIGHT)
                        .bg(theme::TAB_ACTIVE_BG)
                        .add_modifier(Modifier::BOLD),
                ));
                if dirty {
                    spans.push(Span::styled(
                        "●",
                        Style::default()
                            .fg(theme::YELLOW)
                            .bg(theme::TAB_ACTIVE_BG)
                            .add_modifier(Modifier::BOLD),
                    ));
                }
                spans.push(Span::styled(" ", Style::default().bg(theme::TAB_ACTIVE_BG)));
            } else {
                spans.push(Span::styled(
                    format!("  {name} "),
                    Style::default().fg(theme::TEXT_MUTED).bg(theme::BG_HEADER),
                ));
                if dirty {
                    spans.push(Span::styled(
                        "●",
                        Style::default().fg(theme::ORANGE).bg(theme::BG_HEADER),
                    ));
                }
            }
            spans.push(Span::styled(" ", Style::default().bg(theme::BG_HEADER)));
        }
        spans
    }
    pub(super) fn completion_kind_badge(kind: Option<CompletionItemKind>) -> (&'static str, Color) {
        match kind {
            Some(CompletionItemKind::Function) => ("fn ", theme::ACCENT),
            Some(CompletionItemKind::Method) => ("mth", theme::CYAN),
            Some(CompletionItemKind::Constructor) => ("new", theme::TEAL),
            Some(CompletionItemKind::Field) => ("fld", theme::PURPLE),
            Some(CompletionItemKind::Property) => ("prp", theme::PURPLE),
            Some(CompletionItemKind::EnumMember) => ("mem", theme::PURPLE),
            Some(CompletionItemKind::Variable) => ("var", theme::GREEN),
            Some(CompletionItemKind::Constant) => ("cst", theme::TEAL),
            Some(CompletionItemKind::Value) => ("val", theme::GREEN),
            Some(CompletionItemKind::Struct) => ("str", theme::YELLOW),
            Some(CompletionItemKind::Class) => ("cls", theme::YELLOW),
            Some(CompletionItemKind::Interface) => ("trt", theme::YELLOW),
            Some(CompletionItemKind::Enum) => ("enm", theme::YELLOW),
            Some(CompletionItemKind::TypeParameter) => ("typ", theme::ORANGE),
            Some(CompletionItemKind::Module) => ("mod", theme::CYAN),
            Some(CompletionItemKind::File) => ("fil", theme::CYAN),
            Some(CompletionItemKind::Folder) => ("dir", theme::CYAN),
            Some(CompletionItemKind::Keyword) => ("kw ", theme::RED),
            Some(CompletionItemKind::Operator) => ("op ", theme::RED),
            Some(CompletionItemKind::Snippet) => ("snp", theme::TEAL),
            Some(CompletionItemKind::Unit) => ("unt", theme::TEXT_MUTED),
            Some(CompletionItemKind::Color) => ("clr", theme::PINK),
            Some(CompletionItemKind::Reference) => ("ref", theme::TEXT_MUTED),
            Some(CompletionItemKind::Event) => ("evt", theme::ORANGE),
            Some(CompletionItemKind::Text) => ("txt", theme::TEXT_MUTED),
            Some(CompletionItemKind::Custom(_)) | None => (" · ", theme::TEXT_DIM),
        }
    }
    pub(super) fn is_completion_deprecated(item: &CompletionItem) -> bool {
        item.tags
            .as_ref()
            .is_some_and(|tags| tags.contains(&CompletionItemTag::Deprecated))
    }
    pub(super) fn completion_inline_detail(item: &CompletionItem) -> Option<&str> {
        item.detail.as_deref().or_else(|| {
            item.label_details
                .as_ref()
                .and_then(|ld| ld.description.as_deref())
        })
    }
    pub(super) fn formatted_doc_text_cached(
        &self,
        doc: &Documentation,
    ) -> Rc<crate::text::ReadOnlyText> {
        let (raw, is_markdown) = match doc {
            Documentation::String(s) => (s.as_str(), false),
            Documentation::MarkupContent(mc) => (
                mc.value.as_str(),
                mc.kind == gen_lsp_types::MarkupKind::Markdown,
            ),
        };
        {
            let cache = self.active_file().doc_lines_cache.borrow();
            if let Some(cached) = cache.as_ref()
                && cached.raw == raw
                && cached.is_markdown == is_markdown
            {
                return Rc::clone(&cached.text);
            }
        }
        let text = Rc::new(crate::render::decorations::documentation_to_read_only(doc));
        *self.active_file().doc_lines_cache.borrow_mut() = Some(DocLinesCache {
            raw: raw.to_string(),
            is_markdown,
            text: Rc::clone(&text),
        });
        text
    }
    pub(super) fn completion_item_inner_width(item: &CompletionItem) -> usize {
        let label_detail_w = item
            .label_details
            .as_ref()
            .and_then(|ld| ld.detail.as_deref())
            .map(fast_str_width)
            .unwrap_or(0);
        let detail_w = Self::completion_inline_detail(item)
            .map(|d| fast_str_width(d).min(28) + 2)
            .unwrap_or(0);
        // 1 left pad + 3 badge + 1 space + label + label_details + detail + 1 right pad
        1 + 3 + 1 + fast_str_width(&item.label) + label_detail_w + detail_w + 1
    }
    pub(super) fn compute_completion_popup_inner_width(
        items: &[CompletionItem],
        indices: &[usize],
    ) -> usize {
        indices
            .iter()
            .filter_map(|&idx| items.get(idx))
            .map(Self::completion_item_inner_width)
            .max()
            .unwrap_or(18)
            .clamp(22, 62)
    }
    pub(super) fn draw_completion_popup(&mut self, frame: &mut Frame, area: Rect, text_area: Rect) {
        let CompletionUiState::Open(ref completion) = self.active_file().completion else {
            return;
        };
        if completion.filtered_indices.is_empty() {
            return;
        }
        const MAX_VISIBLE: usize = 10;
        let surface_bg = theme::OVERLAY;
        let selected_bg = theme::SELECTION_BG;
        let border_color = theme::BORDER_FOCUS;
        let prefix = self.identifier_prefix_at_cursor();
        let prefix_lower: String = prefix.chars().flat_map(|c| c.to_lowercase()).collect();

        let visible_count = completion.filtered_indices.len().min(MAX_VISIBLE);
        let popup_height = (visible_count as u16 + 2).min(area.height);

        let max_inner_width = self
            .active_file()
            .completion_popup_inner_width
            .unwrap_or_else(|| {
                completion
                    .filtered_indices
                    .iter()
                    .skip(completion.scroll_offset)
                    .take(visible_count)
                    .filter_map(|&idx| completion.all_items.get(idx))
                    .map(Self::completion_item_inner_width)
                    .max()
                    .unwrap_or(18)
                    .clamp(22, 62)
            }) as u16;
        let popup_width = (max_inner_width + 2).min(area.width);
        let inner_width = popup_width.saturating_sub(2) as usize;

        let cursor_x = text_area.x + self.active_viewport().column_number as u16;
        let cursor_y = text_area.y + self.active_viewport().row_number as u16;

        let x = cursor_x.min(area.x + area.width.saturating_sub(popup_width));
        let y = if cursor_y + 1 + popup_height <= area.y + area.height {
            cursor_y + 1
        } else {
            cursor_y.saturating_sub(popup_height)
        };

        let popup_rect = Rect::new(x, y, popup_width, popup_height);
        let items: Vec<ListItem> = completion
            .filtered_indices
            .iter()
            .enumerate()
            .skip(completion.scroll_offset)
            .take(visible_count)
            .filter_map(|(vis_idx, &item_idx)| {
                let item = completion.all_items.get(item_idx)?;
                let is_selected = vis_idx == completion.selected;
                let deprecated = Self::is_completion_deprecated(item);
                let row_bg = if is_selected { selected_bg } else { surface_bg };
                let (badge, badge_color) = Self::completion_kind_badge(item.kind);
                let mut base_fg = if is_selected {
                    theme::TEXT_BRIGHT
                } else {
                    theme::TEXT
                };
                let mut label_style = Style::default().bg(row_bg).fg(base_fg);
                if deprecated {
                    base_fg = theme::TEXT_DIM;
                    label_style = Style::default()
                        .bg(row_bg)
                        .fg(base_fg)
                        .add_modifier(Modifier::CROSSED_OUT);
                } else if is_selected {
                    label_style = label_style.add_modifier(Modifier::BOLD);
                }

                let lead = if is_selected { "▌" } else { " " };
                let lead_color = if is_selected {
                    theme::ACCENT_BRIGHT
                } else {
                    theme::TEXT_DIM
                };
                let mut spans = vec![
                    Span::styled(
                        lead,
                        Style::default()
                            .bg(row_bg)
                            .fg(lead_color)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        badge,
                        Style::default()
                            .bg(row_bg)
                            .fg(badge_color)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(" ", Style::default().bg(row_bg)),
                ];

                let mut used_width = 5usize;
                let label_lower: String =
                    item.label.chars().flat_map(|c| c.to_lowercase()).collect();
                if !deprecated && !prefix_lower.is_empty() && label_lower.starts_with(&prefix_lower)
                {
                    let match_chars = prefix.chars().count();
                    let split_byte = item
                        .label
                        .char_indices()
                        .nth(match_chars)
                        .map(|(idx, _)| idx)
                        .unwrap_or(item.label.len());
                    let highlight_fg = if is_selected {
                        theme::YELLOW
                    } else {
                        theme::CYAN
                    };
                    spans.push(Span::styled(
                        &item.label[..split_byte],
                        Style::default()
                            .bg(row_bg)
                            .fg(highlight_fg)
                            .add_modifier(Modifier::BOLD),
                    ));
                    if split_byte < item.label.len() {
                        spans.push(Span::styled(&item.label[split_byte..], label_style));
                    }
                } else {
                    spans.push(Span::styled(&item.label, label_style));
                }
                used_width += fast_str_width(&item.label);

                if let Some(ref ld) = item.label_details
                    && let Some(ref ld_detail) = ld.detail
                    && !ld_detail.is_empty()
                {
                    let muted = Style::default().bg(row_bg).fg(if is_selected {
                        theme::TEXT
                    } else {
                        theme::TEXT_MUTED
                    });
                    spans.push(Span::styled(ld_detail.as_str(), muted));
                    used_width += fast_str_width(ld_detail);
                }

                if let Some(detail) = Self::completion_inline_detail(item) {
                    let max_detail_w = inner_width.saturating_sub(used_width + 3).min(28);
                    if max_detail_w >= 4 {
                        let (shown, shown_w) = detail.unicode_truncate(max_detail_w);
                        let pad = inner_width.saturating_sub(used_width + shown_w + 1).max(1);
                        let detail_fg = if is_selected {
                            theme::TEXT_MUTED
                        } else {
                            theme::TEXT_DIM
                        };
                        spans.push(Span::styled(" ".repeat(pad), Style::default().bg(row_bg)));
                        spans.push(Span::styled(
                            shown.to_string(),
                            Style::default().bg(row_bg).fg(detail_fg),
                        ));
                    }
                }

                Some(ListItem::new(Line::from(spans)).style(Style::default().bg(row_bg)))
            })
            .collect();

        let title = format!(
            " Completions ({}/{}) ",
            completion.selected + 1,
            completion.filtered_indices.len()
        );
        let list = List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(border_color))
                .title(Span::styled(
                    title,
                    Style::default()
                        .fg(theme::ACCENT_BRIGHT)
                        .bg(surface_bg)
                        .add_modifier(Modifier::BOLD),
                ))
                .style(Style::default().bg(surface_bg)),
        );
        Self::popup_shadow(frame, popup_rect);
        frame.render_widget(Clear, popup_rect);
        frame.render_widget(list, popup_rect);

        self.draw_completion_doc_pane(frame, area, popup_rect);
    }
    pub(super) fn build_completion_doc_buffer(
        item: &CompletionItem,
        show_loading: bool,
        inner_width: usize,
    ) -> crate::text::ReadOnlyText {
        use crate::render::decorations::{StyledTextBuilder, documentation_to_read_only};
        let mut builder = StyledTextBuilder::new();
        let (badge, badge_color) = Self::completion_kind_badge(item.kind);
        let badge_style = Style::default()
            .fg(badge_color)
            .add_modifier(Modifier::BOLD);
        let label_style = Style::default()
            .fg(theme::TEXT_BRIGHT)
            .add_modifier(Modifier::BOLD);
        builder.push_line_segments(&[
            (badge, badge_style),
            (" ", Style::default()),
            (item.label.as_str(), label_style),
        ]);
        if let Some(ref detail) = item.detail
            && !detail.is_empty()
        {
            builder.push_styled_line(detail, Style::default().fg(theme::ACCENT_BRIGHT));
        }
        let divider_style = Style::default().fg(theme::BORDER);
        if let Some(ref doc) = item.documentation {
            if inner_width > 0 {
                builder.push_styled_line(&"─".repeat(inner_width), divider_style);
            }
            let formatted = documentation_to_read_only(doc);
            builder.push_styled_text(&formatted);
        } else if show_loading {
            if inner_width > 0 {
                builder.push_styled_line(&"─".repeat(inner_width), divider_style);
            }
            builder.push_styled_line(
                "Loading documentation...",
                Style::default()
                    .fg(theme::TEXT_DIM)
                    .add_modifier(Modifier::ITALIC),
            );
        }
        builder.finish()
    }
    pub(super) fn draw_completion_doc_pane(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        popup_rect: Rect,
    ) {
        let surface_bg = theme::OVERLAY;
        let border_color = theme::BORDER_FOCUS;

        let area_right = area.x + area.width;
        let area_bottom = area.y + area.height;
        let space_right = area_right.saturating_sub(popup_rect.x + popup_rect.width);
        let space_left = popup_rect.x.saturating_sub(area.x);
        let space_below = area_bottom.saturating_sub(popup_rect.y + popup_rect.height);
        let space_above = popup_rect.y.saturating_sub(area.y);

        let doc_rect = if space_right >= 28 {
            let width = space_right.min(54);
            let height = (area_bottom.saturating_sub(popup_rect.y)).min(18).max(
                popup_rect
                    .height
                    .min(area_bottom.saturating_sub(popup_rect.y)),
            );
            Rect::new(popup_rect.x + popup_rect.width, popup_rect.y, width, height)
        } else if space_left >= 28 {
            let width = space_left.min(54);
            let height = (area_bottom.saturating_sub(popup_rect.y)).min(18).max(
                popup_rect
                    .height
                    .min(area_bottom.saturating_sub(popup_rect.y)),
            );
            Rect::new(
                popup_rect.x.saturating_sub(width),
                popup_rect.y,
                width,
                height,
            )
        } else if space_below >= 5 {
            let height = space_below.min(10);
            Rect::new(
                popup_rect.x,
                popup_rect.y + popup_rect.height,
                popup_rect
                    .width
                    .max(36)
                    .min(area_right.saturating_sub(popup_rect.x)),
                height,
            )
        } else if space_above >= 5 {
            let height = space_above.min(10);
            Rect::new(
                popup_rect.x,
                popup_rect.y.saturating_sub(height),
                popup_rect
                    .width
                    .max(36)
                    .min(area_right.saturating_sub(popup_rect.x)),
                height,
            )
        } else {
            return;
        };

        let (item, show_loading) = {
            let CompletionUiState::Open(ref completion) = self.active_file().completion else {
                return;
            };
            let Some(&item_idx) = completion.filtered_indices.get(completion.selected) else {
                return;
            };
            let Some(item) = completion.all_items.get(item_idx) else {
                return;
            };
            let is_resolving = completion.pending_resolve_idx == Some(item_idx);
            let show_loading = is_resolving
                && self
                    .active_file()
                    .completion_resolve_started_at
                    .is_some_and(|started| started.elapsed() >= DOC_LOADING_DELAY);
            if item.documentation.is_none() && item.detail.is_none() && !show_loading {
                return;
            }
            (item.clone(), show_loading)
        };

        let inner_width = doc_rect.width.saturating_sub(2).max(1) as usize;
        let inner_height = doc_rect.height.saturating_sub(2).max(1) as usize;
        let doc_text = Self::build_completion_doc_buffer(&item, show_loading, inner_width);

        let CompletionUiState::Open(ref mut completion) = self.active_file_mut().completion else {
            return;
        };
        let doc_focused = completion.doc_focused;
        completion.doc_view.resize(inner_width, inner_height);
        completion.doc_view.ensure_visible(&doc_text);
        let options = crate::render::TextViewOptions {
            title: Some(if doc_focused {
                "Docs [RO] (focused)".to_string()
            } else {
                "Docs [RO]".to_string()
            }),
            border: true,
            border_style: Style::default().fg(if doc_focused {
                theme::YELLOW
            } else {
                border_color
            }),
            title_style: Style::default()
                .fg(theme::ACCENT_BRIGHT)
                .bg(surface_bg)
                .add_modifier(Modifier::BOLD),
            background: Some(surface_bg),
            base_style: crate::render::decorations::doc_text_style().bg(surface_bg),
            show_cursor: false,
            clear: true,
            line_numbers: false,
        };
        Self::popup_shadow(frame, doc_rect);
        crate::render::draw_text_view(
            frame,
            doc_rect,
            &completion.doc_view,
            &doc_text,
            doc_text.styles(),
            &options,
        );
    }
    pub(super) fn draw_show_message_popup(
        &self,
        frame: &mut Frame,
        area: Rect,
        request: &ShowMessageRequestState,
    ) {
        const MAX_VISIBLE: usize = 8;
        let visible_count = request.actions.len().min(MAX_VISIBLE);
        let hint = "Enter: choose / Esc: dismiss / j,k or 1-9: navigate";
        let max_w = std::iter::once(fast_str_width(&request.message))
            .chain(std::iter::once(fast_str_width(hint)))
            .chain(
                request
                    .actions
                    .iter()
                    .skip(request.selected.saturating_sub(MAX_VISIBLE - 1))
                    .take(visible_count)
                    .map(|action| fast_str_width(&action.title) + 2),
            )
            .max()
            .unwrap_or(32)
            .clamp(32, 76) as u16;
        let popup_width = (max_w + 4).min(area.width);
        let popup_height = (visible_count as u16 + 4).min(area.height);
        let x = area.x + (area.width.saturating_sub(popup_width)) / 2;
        let y = area.y + (area.height.saturating_sub(popup_height)) / 2;
        let popup_rect = Rect::new(x, y, popup_width, popup_height);
        let mut lines = vec![
            Line::from(Span::styled(
                Self::sanitize_single_line(&request.message),
                Style::default().fg(theme::TEXT_BRIGHT),
            )),
            Line::from(""),
        ];
        let start = request
            .selected
            .saturating_sub(MAX_VISIBLE.saturating_sub(1));
        for (offset, action) in request
            .actions
            .iter()
            .skip(start)
            .take(visible_count)
            .enumerate()
        {
            let idx = start + offset;
            let style = if idx == request.selected {
                Style::default()
                    .bg(theme::SELECTION_BG)
                    .fg(theme::TEXT_BRIGHT)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme::TEXT).bg(theme::OVERLAY)
            };
            lines.push(Line::from(Span::styled(
                format!(" {} {}", idx + 1, action.title),
                style,
            )));
        }
        lines.push(Line::from(Span::styled(
            hint,
            Style::default().fg(theme::TEXT_DIM),
        )));
        let widget = Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(theme::BORDER_FOCUS))
                    .title(Span::styled(
                        " LSP Message ",
                        Style::default()
                            .fg(theme::ACCENT_BRIGHT)
                            .add_modifier(Modifier::BOLD),
                    ))
                    .style(theme::overlay_style()),
            )
            .style(theme::overlay_style())
            .wrap(Wrap { trim: false });
        Self::popup_shadow(frame, popup_rect);
        frame.render_widget(Clear, popup_rect);
        frame.render_widget(widget, popup_rect);
    }
    pub(super) fn draw_code_actions_loading_popup(
        &self,
        frame: &mut Frame,
        area: Rect,
        resolving: bool,
    ) {
        let loading_text = if resolving {
            "Applying code action..."
        } else {
            "Loading code actions..."
        };
        let mut lines = vec![Line::from(Span::styled(
            loading_text,
            Style::default()
                .fg(theme::ACCENT_BRIGHT)
                .add_modifier(Modifier::BOLD),
        ))];
        if let Some(item) = self.lsp_progress.first() {
            lines.push(Line::from(Span::styled(
                Self::format_progress_item(item),
                Style::default().fg(theme::TEXT_MUTED),
            )));
        }
        lines.push(Line::from(Span::styled(
            "Press Esc to cancel",
            Style::default().fg(theme::TEXT_DIM),
        )));

        let max_line_w = lines
            .iter()
            .map(|l| l.width())
            .max()
            .unwrap_or(24)
            .clamp(26, 60) as u16;
        let popup_width = (max_line_w + 4).min(area.width);
        let popup_height = (lines.len() as u16 + 2).min(area.height);
        let x = area.x + (area.width.saturating_sub(popup_width)) / 2;
        let y = area.y + (area.height.saturating_sub(popup_height)) / 2;
        let popup_rect = Rect::new(x, y, popup_width, popup_height);

        let widget = Paragraph::new(lines)
            .alignment(Alignment::Center)
            .style(theme::overlay_style())
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(theme::BORDER_FOCUS))
                    .title(Span::styled(
                        " Code Actions ",
                        Style::default()
                            .fg(theme::ACCENT_BRIGHT)
                            .add_modifier(Modifier::BOLD),
                    ))
                    .style(theme::overlay_style()),
            );
        Self::popup_shadow(frame, popup_rect);
        frame.render_widget(Clear, popup_rect);
        frame.render_widget(widget, popup_rect);
    }
    pub(super) fn draw_code_actions_popup(
        &self,
        frame: &mut Frame,
        area: Rect,
        state: &CodeActionState,
    ) {
        if state.actions.is_empty() {
            return;
        }
        const MAX_VISIBLE: usize = 10;
        let visible_count = state.actions.len().min(MAX_VISIBLE);
        let popup_height = (visible_count as u16 + 2).min(area.height);

        let max_row_width = state
            .actions
            .iter()
            .skip(state.scroll_offset)
            .take(visible_count)
            .map(|action| {
                let kind_w = Self::code_action_kind_label(action)
                    .map(|k| fast_str_width(k) + 3)
                    .unwrap_or(0);
                let title_w = fast_str_width(Self::code_action_title(action));
                let pref_w = if Self::is_code_action_preferred(action) {
                    2
                } else {
                    0
                };
                let disabled_w = Self::code_action_disabled_reason(action)
                    .map(|r| fast_str_width(r) + 13)
                    .unwrap_or(0);
                kind_w + title_w + pref_w + disabled_w
            })
            .max()
            .unwrap_or(24)
            .clamp(28, 76) as u16;
        let popup_width = (max_row_width + 4).min(area.width);

        let x = area.x + (area.width.saturating_sub(popup_width)) / 2;
        let y = area.y + (area.height.saturating_sub(popup_height)) / 2;
        let popup_rect = Rect::new(x, y, popup_width, popup_height);

        let items: Vec<ListItem> = state
            .actions
            .iter()
            .enumerate()
            .skip(state.scroll_offset)
            .take(visible_count)
            .map(|(idx, action)| {
                let is_selected = idx == state.selected;
                let disabled = Self::code_action_disabled_reason(action);
                let mut spans = Vec::new();
                let row_bg = if is_selected {
                    theme::SELECTION_BG
                } else {
                    theme::OVERLAY
                };
                if let Some(kind) = Self::code_action_kind_label(action) {
                    let kind_color = if is_selected {
                        theme::ACCENT_BRIGHT
                    } else if kind.starts_with("quickfix") {
                        theme::YELLOW
                    } else if kind.starts_with("refactor") {
                        theme::PURPLE
                    } else {
                        theme::CYAN
                    };
                    spans.push(Span::styled(
                        format!("[{kind}] "),
                        Style::default()
                            .fg(kind_color)
                            .bg(row_bg)
                            .add_modifier(Modifier::BOLD),
                    ));
                }
                let title_style = if disabled.is_some() {
                    Style::default().fg(theme::TEXT_DIM).bg(row_bg)
                } else if is_selected {
                    Style::default()
                        .fg(theme::TEXT_BRIGHT)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme::TEXT).bg(row_bg)
                };
                spans.push(Span::styled(Self::code_action_title(action), title_style));
                if Self::is_code_action_preferred(action) {
                    spans.push(Span::styled(
                        " ★",
                        Style::default().fg(theme::GREEN).bg(row_bg),
                    ));
                }
                if let Some(reason) = disabled {
                    spans.push(Span::styled(
                        format!(" (disabled: {reason})"),
                        Style::default().fg(theme::TEXT_DIM).bg(row_bg),
                    ));
                }
                let row_style = Style::default().bg(row_bg).fg(if is_selected {
                    theme::TEXT_BRIGHT
                } else {
                    theme::TEXT
                });
                ListItem::new(Line::from(spans)).style(row_style)
            })
            .collect();

        let title = format!(" Code Actions ({}) ", state.actions.len());
        let list = List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(theme::BORDER_FOCUS))
                .title(Span::styled(
                    title,
                    Style::default()
                        .fg(theme::ACCENT_BRIGHT)
                        .add_modifier(Modifier::BOLD),
                ))
                .style(theme::overlay_style()),
        );
        Self::popup_shadow(frame, popup_rect);
        frame.render_widget(Clear, popup_rect);
        frame.render_widget(list, popup_rect);
    }
    pub(super) fn diagnostic_severity_rank(severity: Option<DiagnosticSeverity>) -> u8 {
        match severity {
            Some(DiagnosticSeverity::Error) => 0,
            Some(DiagnosticSeverity::Warning) => 1,
            Some(DiagnosticSeverity::Information) => 2,
            Some(DiagnosticSeverity::Hint) => 3,
            Some(DiagnosticSeverity::Custom(_)) | None => 4,
        }
    }
    pub(super) fn diagnostic_color(severity: DiagnosticSeverity) -> Color {
        match severity {
            DiagnosticSeverity::Error => Color::Red,
            DiagnosticSeverity::Warning => Color::Yellow,
            DiagnosticSeverity::Information => Color::Cyan,
            DiagnosticSeverity::Hint | DiagnosticSeverity::Custom(_) => Color::DarkGray,
        }
    }
    pub(super) fn diagnostic_message_text(diag: &Diagnostic) -> &str {
        match &diag.message {
            gen_lsp_types::Message::String(s) => s.as_str(),
            gen_lsp_types::Message::MarkupContent(mc) => mc.value.as_str(),
        }
    }
    pub(super) fn line_diagnostic_severity(&self, line_no: usize) -> Option<DiagnosticSeverity> {
        if self.active_file().diagnostics.is_empty() {
            return None;
        }
        let line_u32 = line_no as u32;
        let first_candidate = self.first_diagnostic_candidate(line_u32);
        self.active_file().diagnostics[first_candidate..]
            .iter()
            .take_while(|d| d.range.start.line <= line_u32)
            .filter(|d| d.range.end.line >= line_u32)
            .map(|d| d.severity.unwrap_or(DiagnosticSeverity::Error))
            .min_by_key(|sev| Self::diagnostic_severity_rank(Some(*sev)))
    }
    pub(super) fn diagnostic_at_cursor_or_line(&self) -> Option<&Diagnostic> {
        if self.active_file().diagnostics.is_empty() {
            return None;
        }
        let cursor_pos = self.byte_offset_to_lsp_position(self.active_view().cursor.index);
        let first_candidate = self.first_diagnostic_candidate(cursor_pos.line);
        self.active_file().diagnostics[first_candidate..]
            .iter()
            .take_while(|d| d.range.start.line <= cursor_pos.line)
            .filter(|d| {
                d.range.start.line <= cursor_pos.line && d.range.end.line >= cursor_pos.line
            })
            .min_by_key(|d| {
                let contains_cursor = (d.range.start.line < cursor_pos.line
                    || d.range.start.character <= cursor_pos.character)
                    && (d.range.end.line > cursor_pos.line
                        || d.range.end.character >= cursor_pos.character);
                (
                    u8::from(!contains_cursor),
                    Self::diagnostic_severity_rank(d.severity),
                )
            })
    }
    pub(super) fn diagnostic_counts(&self) -> (usize, usize) {
        let file = self.active_file();
        if file.diagnostics.is_empty() {
            return (0, 0);
        }
        if file.diagnostic_prefix_max_end.len() == file.diagnostics.len() {
            return (file.diagnostic_error_count, file.diagnostic_warning_count);
        }
        let mut errors = 0;
        let mut warnings = 0;
        for d in &file.diagnostics {
            match d.severity {
                Some(DiagnosticSeverity::Error) | None => errors += 1,
                Some(DiagnosticSeverity::Warning) => warnings += 1,
                _ => {}
            }
        }
        (errors, warnings)
    }
    pub(super) fn visible_diagnostic_ranges(
        &self,
        visible_start: usize,
        visible_end: usize,
    ) -> Vec<(DiagnosticSeverity, Range<usize>)> {
        if self.active_file().diagnostics.is_empty() {
            return Vec::new();
        }
        let tree_len = self.active_buffer().tree().get_tree_len();
        let start_line = self
            .active_buffer()
            .tree()
            .get_line_and_offset_at(visible_start)
            .0 as u32;
        let end_line = self
            .active_buffer()
            .tree()
            .get_line_and_offset_at(visible_end.min(tree_len))
            .0 as u32;
        let first_candidate = self.first_diagnostic_candidate(start_line);
        let mut ranges = Vec::new();
        for d in self.active_file().diagnostics[first_candidate..]
            .iter()
            .take_while(|d| d.range.start.line <= end_line)
            .filter(|d| d.range.end.line >= start_line)
        {
            let start = self.lsp_position_to_byte_offset(d.range.start);
            let mut end = self.lsp_position_to_byte_offset(d.range.end);
            if end <= start {
                let rest = self.active_buffer().tree().get_bytes_starting_at(start);
                let step = std::str::from_utf8(rest)
                    .ok()
                    .and_then(|s| s.chars().next().map(char::len_utf8))
                    .unwrap_or(1);
                end = min(start + step, tree_len);
            }
            if end <= visible_start || start >= visible_end {
                continue;
            }
            let clamped_start = max(start, visible_start);
            let clamped_end = min(end, visible_end);
            if clamped_start < clamped_end {
                ranges.push((
                    d.severity.unwrap_or(DiagnosticSeverity::Error),
                    clamped_start..clamped_end,
                ));
            }
        }
        ranges
    }
    pub(super) fn sanitize_single_line(text: &str) -> String {
        let first = text
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("");
        first
            .chars()
            .filter_map(|ch| match ch {
                '\t' => Some(' '),
                c if c.is_control() => None,
                c => Some(c),
            })
            .collect()
    }
    pub(super) fn logs_footer_shows_server_logs(&self) -> bool {
        if self.documents.is_empty() {
            return false;
        }
        self.active_file().lsp_status_message.is_none()
            && self.lsp_progress.is_empty()
            && self.diagnostic_at_cursor_or_line().is_none()
    }
    pub(super) fn format_progress_item(item: &LspProgressItem) -> String {
        let mut out = Self::sanitize_single_line(&item.title);
        if let Some(pct) = item.percentage {
            out.push_str(&format!(" {}%", pct));
        }
        if let Some(ref msg) = item.message {
            let clean_msg = Self::sanitize_single_line(msg);
            if !clean_msg.is_empty() {
                out.push_str(": ");
                out.push_str(&clean_msg);
            }
        }
        out
    }
    pub(super) fn build_logs_footer(&self) -> Line<'_> {
        let mut spans = Vec::with_capacity(6);
        let (errors, warnings) = self.diagnostic_counts();
        if errors > 0 || warnings > 0 {
            if errors > 0 {
                spans.push(Span::styled(
                    format!("E:{errors}"),
                    Style::default().fg(theme::RED).add_modifier(Modifier::BOLD),
                ));
            }
            if warnings > 0 {
                if !spans.is_empty() {
                    spans.push(Span::raw(" "));
                }
                spans.push(Span::styled(
                    format!("W:{warnings}"),
                    Style::default()
                        .fg(theme::YELLOW)
                        .add_modifier(Modifier::BOLD),
                ));
            }
        }

        if let Some((ref msg, severity)) = self.active_file().lsp_status_message {
            if !spans.is_empty() {
                spans.push(Span::raw(" | "));
            }
            let color = match severity {
                MessageType::Error => theme::RED,
                MessageType::Warning => theme::YELLOW,
                MessageType::Info | MessageType::Log | MessageType::Custom(_) => theme::GREEN,
                MessageType::Debug => theme::ACCENT,
            };
            let single_line_msg = Self::sanitize_single_line(msg);
            spans.push(Span::styled(single_line_msg, Style::default().fg(color)));
            return Line::from(spans);
        }

        if self.lsp_progress.is_empty()
            && let Some(diag) = self.diagnostic_at_cursor_or_line()
        {
            if !spans.is_empty() {
                spans.push(Span::raw(" | "));
            }
            let color = match diag.severity.unwrap_or(DiagnosticSeverity::Error) {
                DiagnosticSeverity::Error => theme::RED,
                DiagnosticSeverity::Warning => theme::YELLOW,
                DiagnosticSeverity::Information => theme::CYAN,
                DiagnosticSeverity::Hint | DiagnosticSeverity::Custom(_) => theme::TEXT_MUTED,
            };
            let msg_text = Self::diagnostic_message_text(diag);
            let single_line_msg = Self::sanitize_single_line(msg_text);
            spans.push(Span::styled(single_line_msg, Style::default().fg(color)));
            return Line::from(spans);
        }

        if !self.lsp_progress.is_empty() {
            if !spans.is_empty() {
                spans.push(Span::raw(" | "));
            }
            let progress_text = self
                .lsp_progress
                .iter()
                .map(Self::format_progress_item)
                .collect::<Vec<_>>()
                .join(" | ");
            spans.push(Span::styled(
                progress_text,
                Style::default().fg(theme::CYAN),
            ));
            return Line::from(spans);
        }

        if let Some(ref server_info) = self.server_info {
            if !spans.is_empty() {
                spans.push(Span::raw(" | "));
            }
            spans.push(Span::styled(
                &server_info.name,
                Style::default().fg(theme::GREEN),
            ));
        }

        if let Some(log) = self.latest_visible_server_log() {
            if !spans.is_empty() {
                spans.push(Span::raw(" | "));
            }
            let color = match log.severity {
                MessageType::Error => theme::RED,
                MessageType::Warning => theme::YELLOW,
                MessageType::Info | MessageType::Log | MessageType::Custom(_) => theme::GREEN,
                MessageType::Debug => theme::ACCENT,
            };
            let single_line_log = Self::sanitize_single_line(&log.message);
            spans.push(Span::styled(single_line_log, Style::default().fg(color)));
        } else if spans.is_empty() && language_id_for_path(&self.active_file().file_path).is_some()
        {
            spans.push(Span::styled(
                "LSP starting...",
                Style::default().fg(theme::YELLOW),
            ));
        }

        Line::from(spans)
    }
    #[cfg(test)]
    pub(super) fn get_line_numbers_gutter(&self) -> Vec<Line<'_>> {
        let mut line_number_display = self
            .active_viewport()
            .top_visible_line
            .hard_line_info
            .hard_line_no
            + 1;
        let mut gutter = Vec::with_capacity(self.active_view().height);

        let active_row = self.active_viewport().row_number;
        let show_active = !self.explorer.open;
        let number_width = (self.editor_gutter_width() as usize)
            .saturating_sub(1)
            .max(1);
        let blank_number = spaces(number_width);

        for (visible_idx, line) in self
            .active_viewport()
            .render_lines
            .iter()
            .skip(
                self.active_viewport()
                    .top_visible_line
                    .pos_into_render_lines,
            )
            .take(self.active_view().height)
            .enumerate()
        {
            let is_current = show_active && visible_idx == active_row;
            let row_bg = if is_current {
                theme::BG_ACTIVE_GUTTER
            } else {
                theme::BG_GUTTER
            };
            let diag_style = self
                .line_diagnostic_severity(line_number_display - 1)
                .map(|sev| {
                    Style::default()
                        .fg(Self::diagnostic_color(sev))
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
            let (number_span, next_line) = match line.line_type {
                LineType::Independent | LineType::Empty => (
                    Span::styled(
                        format!("{line_number_display:>number_width$}"),
                        number_style,
                    ),
                    Some(line_number_display + 1),
                ),
                LineType::Start => (
                    Span::styled(
                        format!("{line_number_display:>number_width$}"),
                        number_style,
                    ),
                    None,
                ),
                LineType::Between => (
                    Span::styled(
                        blank_number.clone(),
                        Style::default().bg(row_bg).fg(theme::TEXT_DIM),
                    ),
                    None,
                ),
                LineType::End => (
                    Span::styled(
                        blank_number.clone(),
                        Style::default().bg(row_bg).fg(theme::TEXT_DIM),
                    ),
                    Some(line_number_display + 1),
                ),
            };
            let sep = if is_current { "▌" } else { "│" };
            let sep_style = if is_current {
                Style::default()
                    .fg(theme::ACCENT)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme::BORDER).bg(row_bg)
            };
            gutter.push(Line::from(vec![number_span, Span::styled(sep, sep_style)]));
            if let Some(next) = next_line {
                line_number_display = next;
            }
        }
        gutter
    }
    fn compute_highlight_layer(
        &self,
        query_range: Range<usize>,
    ) -> Rc<crate::render::IndexedStyleLayer> {
        let (Some(highlights_query), Some(syntax_tree), Some(highlight_styles)) = (
            self.active_file().highlights_query.as_ref(),
            self.active_file().syntax_tree.as_ref(),
            self.active_file().highlight_styles.as_ref(),
        ) else {
            return Rc::new(crate::render::IndexedStyleLayer::default());
        };
        let mut query_cursor = self.active_file().query_cursor.borrow_mut();
        query_cursor.set_byte_range(query_range);
        let mut binding = |node: TSNode<'_>| -> CursorTextIter {
            let range_of_node = node.byte_range();
            CursorTextIter {
                piece_tree: self.active_buffer().tree(),
                current_pos: range_of_node.start,
                end: range_of_node.end,
            }
        };
        let mut captures =
            query_cursor.captures(highlights_query, syntax_tree.root_node(), &mut binding);
        let mut spans =
            Vec::with_capacity((self.active_view().height * self.active_view().width) / 5);

        while let Some((mat, capture_index)) = captures.next() {
            let capture = mat.captures()[*capture_index];
            let byte_range = capture.node.byte_range();
            if byte_range.start < byte_range.end {
                let highlight_style = highlight_styles
                    .get(capture.index as usize)
                    .copied()
                    .unwrap_or(DEFAULT_STYLE);
                spans.push(crate::text::TextStyleSpan::new(byte_range, highlight_style));
            }
        }
        spans.sort_by(|a, b| {
            a.range
                .start
                .cmp(&b.range.start)
                .then_with(|| b.range.end.cmp(&a.range.end))
        });
        Rc::new(crate::render::IndexedStyleLayer::from_spans(spans))
    }
    fn editor_decoration_layers(&self) -> crate::render::DecorationLayers {
        let mut layers = crate::render::DecorationLayers::new();
        let visible_start = self.visible_start_byte();
        let visible_end =
            self.active_viewport().buffer_start_index + self.active_viewport().window_text.len();
        if !self.explorer.open {
            let line_range = self.current_line_byte_range();
            let start = max(line_range.start, visible_start);
            let end = min(line_range.end, visible_end);
            if start < end {
                layers.push(vec![crate::text::TextStyleSpan::new(
                    start..end,
                    Style::default().bg(theme::BG_ACTIVE_LINE),
                )]);
            }
        }
        let query_range = self.get_query_range(visible_start);
        let highlights_available = self.active_file().highlights_query.is_some()
            && self.active_file().syntax_tree.is_some()
            && self.active_file().highlight_styles.is_some();
        if highlights_available {
            let cached_layer = {
                let cache = self.active_file().highlight_cache.borrow();
                if cache.generation == self.active_file().highlight_generation
                    && cache.start == query_range.start
                    && cache.end == query_range.end
                {
                    Some(Rc::clone(&cache.ranges))
                } else {
                    None
                }
            };
            let layer = match cached_layer {
                Some(layer) => layer,
                None => {
                    let layer = self.compute_highlight_layer(query_range.clone());
                    *self.active_file().highlight_cache.borrow_mut() = HighlightCache {
                        generation: self.active_file().highlight_generation,
                        start: query_range.start,
                        end: query_range.end,
                        ranges: Rc::clone(&layer),
                    };
                    layer
                }
            };
            layers.push_shared(layer);
        }
        if !self.active_file().diagnostics.is_empty() {
            let diagnostics: Vec<(Color, Range<usize>)> = self
                .visible_diagnostic_ranges(visible_start, visible_end)
                .into_iter()
                .map(|(severity, range)| (Self::diagnostic_color(severity), range))
                .collect();
            layers.push(crate::render::diagnostic_spans(&diagnostics));
        }
        if let Some(range) = self.visual_selection_range() {
            layers.push(crate::render::visual_selection_spans(range));
        }
        layers
    }

    #[cfg(test)]
    pub(super) fn get_display_content(&self) -> Vec<Line<'static>> {
        let layers = self.editor_decoration_layers();
        let mut lines =
            crate::render::viewport_lines(self.active_viewport(), self.active_view(), &layers);
        if !self.explorer.open {
            let row = self.active_viewport().row_number;
            if let Some(line) = lines.get_mut(row) {
                let width = self.active_view().width;
                let used = line.width();
                if used < width {
                    line.spans.push(Span::styled(
                        spaces(width - used),
                        Style::default().bg(theme::BG_ACTIVE_LINE),
                    ));
                }
            }
        }
        lines
    }
}
