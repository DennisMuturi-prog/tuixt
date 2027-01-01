use std::cmp::{max, min};

use gen_lsp_types::{Diagnostic, DiagnosticSeverity, Documentation, MarkupKind};
use ratatui::{
    Frame,
    layout::{Alignment, Position},
    prelude::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap},
};

use crate::{
    render::{
        ActiveLineHighlight, EditorViewportOptions, draw_editor_viewport_with_scratch,
        viewport::{fill_row_rest, render_spans_row, write_str_to_row},
    },
    text::{fast_str_width, fast_unicode_truncate},
};

use super::{
    lsp_coordinator::{LspProgressItem, ShowMessageRequestState},
    *,
};

/// Maximum inner content width (excluding border padding) for the hover popup.
pub(super) const HOVER_MAX_INNER_WIDTH: usize = 76;
/// Maximum height in rows for the hover popup.
pub(super) const HOVER_MAX_HEIGHT: usize = 14;
/// Maximum inner content width (excluding border padding) for the help popup.
pub(super) const HELP_MAX_INNER_WIDTH: usize = 78;
/// Maximum height in rows for the help popup.
pub(super) const HELP_MAX_HEIGHT: usize = 30;
/// Maximum terminal column width for a displayed Git branch name (including any `…`).
pub(super) const MAX_BRANCH_DISPLAY_WIDTH: usize = 24;

/// Formats a [`GitHead`] into borrowed `(prefix, shown_name, truncated, color)` parts
/// without heap allocation, truncating the name to at most `max_name_width` display columns.
pub(super) fn git_head_display_parts(
    head: &GitHead,
    max_name_width: usize,
) -> (&'static str, &str, bool, Color) {
    let (prefix, raw_name, color) = match head {
        GitHead::Branch(name) => ("⎇ ", name.as_str(), theme::TEAL),
        GitHead::Detached(oid) => ("⎇ @", oid.as_str(), theme::YELLOW),
    };
    if fast_str_width(raw_name) <= max_name_width {
        (prefix, raw_name, false, color)
    } else if max_name_width >= 2 {
        let (shown, _) = fast_unicode_truncate(raw_name, max_name_width - 1);
        (prefix, shown, true, color)
    } else {
        let (shown, _) = fast_unicode_truncate(raw_name, max_name_width);
        (prefix, shown, false, color)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CursorVisibility {
    Visible,
    Hidden,
}

struct ConfirmDialog<'a> {
    title: &'a str,
    question: &'a str,
    save_key: &'a str,
    save_label: &'a str,
    discard_key: &'a str,
    discard_label: &'a str,
    accent: Color,
}

/// Computes the number of visual rows `text` occupies when word-wrapped to
/// `max_width` terminal columns (matching `Paragraph::wrap(Wrap { trim: false })`).
fn wrapped_line_count(text: &str, max_width: usize) -> usize {
    if max_width == 0 || text.is_empty() {
        return 1;
    }
    let mut rows = 1usize;
    let mut col = 0usize;
    let mut pending_spaces = 0usize;
    let mut word_chars: Vec<usize> = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            pending_spaces += 1;
            continue;
        }
        word_chars.clear();
        let mut word_w = 0usize;
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() {
                break;
            }
            chars.next();
            let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
            word_chars.push(cw);
            word_w += cw;
        }
        let place_word = |rows: &mut usize, col: &mut usize, word_chars: &[usize]| {
            for &cw in word_chars {
                if *col > 0 && *col + cw > max_width {
                    *rows += 1;
                    *col = cw;
                } else {
                    *col += cw;
                }
            }
        };
        if col == 0 {
            let lead = if rows == 1 { pending_spaces } else { 0 };
            pending_spaces = 0;
            if lead + word_w <= max_width {
                col = lead + word_w;
            } else {
                col = lead.min(max_width);
                place_word(&mut rows, &mut col, &word_chars);
            }
        } else if col + pending_spaces + word_w <= max_width {
            col += pending_spaces + word_w;
            pending_spaces = 0;
        } else {
            rows += 1;
            col = 0;
            pending_spaces = 0;
            place_word(&mut rows, &mut col, &word_chars);
        }
    }
    rows
}

enum FramePlan<'app> {
    TooSmall,
    Init(&'app InitScreenState),
    Editor {
        layout: EditorLayout,
        decorations: crate::render::DecorationLayers,
        completion_doc_rect: Option<Rect>,
        tab_count: usize,
        close_tab_confirm: bool,
    },
}

/// Pre-computed per-frame state produced by [`App::prepare_frame`].
///
/// Holds a shared borrow of [`App`] so rendering is strictly immutable, and
/// consumes itself on [`PreparedFrame::render`].
#[must_use]
pub(super) struct PreparedFrame<'app> {
    app: &'app App,
    area: Rect,
    plan: FramePlan<'app>,
}

impl PreparedFrame<'_> {
    pub(super) fn render(self, frame: &mut Frame) {
        self.render_inner(frame);
    }

    #[cfg(test)]
    pub(super) fn render_ref(&self, frame: &mut Frame) {
        self.render_inner(frame);
    }

    fn render_inner(&self, frame: &mut Frame) {
        let area = self.area;
        let app = self.app;
        let (layout, layers, completion_doc_rect, tab_count, close_tab_confirm) = match &self.plan {
            FramePlan::TooSmall => {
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
            FramePlan::Init(init) => {
                if app.explorer.open {
                    let explorer_width = explorer_width_for(area.width, INIT_MIN_CONTENT_WIDTH);
                    if explorer_width > 0 {
                        let exp_rect = Rect::new(area.x, area.y, explorer_width, area.height);
                        let init_rect = Rect::new(
                            area.x + explorer_width,
                            area.y,
                            area.width.saturating_sub(explorer_width),
                            area.height,
                        );
                        app.explorer.draw(frame, exp_rect);
                        init.draw(frame, init_rect, app.git_head());
                        return;
                    }
                }
                init.draw(frame, area, app.git_head());
                return;
            }
            FramePlan::Editor {
                layout,
                decorations,
                completion_doc_rect,
                tab_count,
                close_tab_confirm,
            } => (
                layout,
                decorations,
                *completion_doc_rect,
                *tab_count,
                *close_tab_confirm,
            ),
        };

        let focus = app.focus_target();
        app.draw_top_bar(frame, layout.top, tab_count);
        if let Some(exp_area) = layout.explorer {
            app.explorer.draw(frame, exp_area);
        }

        let doc = app.active_document();
        let gutter_line_color_fn = |line_idx: usize| {
            let line_u32 = u32::try_from(line_idx).unwrap_or(u32::MAX);
            doc.diagnostics
                .line_severity(line_u32)
                .map(diagnostics::severity_color)
        };
        let opts = EditorViewportOptions {
            active_line: if app.explorer.open {
                ActiveLineHighlight::Disabled
            } else {
                ActiveLineHighlight::Enabled
            },
            gutter_line_color: (!doc.diagnostics.is_empty()).then_some(&gutter_line_color_fn),
        };
        {
            let mut scratch = app.render_scratch.borrow_mut();
            draw_editor_viewport_with_scratch(
                frame,
                layout.gutter,
                layout.text,
                app.active_viewport(),
                layers,
                opts,
                &mut scratch,
            );
        }

        if matches!(focus, FocusTarget::Editor | FocusTarget::CompletionList)
            && layout.text.width > 0
            && layout.text.height > 0
        {
            let col_u16 = u16::try_from(app.active_viewport().column_number()).unwrap_or(u16::MAX);
            let row_u16 = u16::try_from(app.active_viewport().row_number()).unwrap_or(u16::MAX);
            let cursor_x = layout
                .text
                .x
                .saturating_add(col_u16)
                .min(layout.text.right().saturating_sub(1))
                .min(area.right().saturating_sub(1));
            let cursor_y = layout
                .text
                .y
                .saturating_add(row_u16)
                .min(layout.text.bottom().saturating_sub(1))
                .min(area.bottom().saturating_sub(1));
            frame.set_cursor_position(Position::new(cursor_x, cursor_y));
        }

        let current_line = app.active_document().current_hard_line() + 1;
        let current_col = app.active_viewport().line_column() + 1;
        app.draw_footer(frame, layout.footer, current_line, current_col);

        if app.completion_popup_visible() {
            let doc_cursor = if focus == FocusTarget::CompletionDocs {
                CursorVisibility::Visible
            } else {
                CursorVisibility::Hidden
            };
            let prefix = app.identifier_prefix_at_cursor();
            let anchor = app.completion_anchor(layout.text);
            app.active_document().completion.draw(
                frame,
                area,
                anchor,
                &prefix,
                completion_doc_rect,
                doc_cursor,
            );
        }

        if matches!(app.active_document().mode, Mode::Normal | Mode::Visual)
            && app.active_document().code_actions.is_active()
        {
            let progress_summary =
                app.active_document()
                    .code_actions
                    .pending_kind()
                    .and_then(|_| {
                        app.lsp
                            .progress_items()
                            .first()
                            .map(App::format_progress_item)
                    });
            app.active_document()
                .code_actions
                .draw(frame, area, progress_summary.as_deref());
        }
        if app.active_document().hover_popup.is_some() {
            let cursor = if focus == FocusTarget::HoverPopup {
                CursorVisibility::Visible
            } else {
                CursorVisibility::Hidden
            };
            app.draw_hover_popup(frame, area, cursor);
        }

        if let Mode::Exiting = app.active_document().mode {
            let dirty_count = app.dirty_tab_count();
            if dirty_count > 1 {
                let question = format!("{dirty_count} unsaved files. Save all before exiting?");
                App::draw_confirm_dialog(
                    frame,
                    area,
                    ConfirmDialog {
                        title: " Exit ",
                        question: &question,
                        save_key: "(y)",
                        save_label: "Save all & quit",
                        discard_key: "(n/q)",
                        discard_label: "Discard all & quit",
                        accent: theme::RED,
                    },
                );
            } else {
                App::draw_confirm_dialog(
                    frame,
                    area,
                    ConfirmDialog {
                        title: " Exit ",
                        question: "Save changes before exiting?",
                        save_key: "(y)",
                        save_label: "Save & quit",
                        discard_key: "(n/q)",
                        discard_label: "Discard & quit",
                        accent: theme::RED,
                    },
                );
            }
        }

        if app.active_document().help_popup.is_some() {
            let cursor = if focus == FocusTarget::HelpPopup {
                CursorVisibility::Visible
            } else {
                CursorVisibility::Hidden
            };
            app.draw_help_popup(frame, area, cursor);
        }
        if let Some(request) = app.lsp.show_message_request() {
            App::draw_show_message_popup(frame, area, request);
        }
        if close_tab_confirm {
            App::draw_confirm_dialog(
                frame,
                area,
                ConfirmDialog {
                    title: " Close Tab ",
                    question: "Save changes before closing this tab?",
                    save_key: "(y)",
                    save_label: "Save & close",
                    discard_key: "(n/q)",
                    discard_label: "Discard & close",
                    accent: theme::ORANGE,
                },
            );
        }
    }
}

pub(super) fn documentation_parts(doc: &Documentation) -> (&str, crate::render::DocFormat) {
    match doc {
        Documentation::String(s) => (s.as_str(), crate::render::DocFormat::Plain),
        Documentation::MarkupContent(mc) => (
            mc.value.as_str(),
            if mc.kind == MarkupKind::Markdown {
                crate::render::DocFormat::Markdown
            } else {
                crate::render::DocFormat::Plain
            },
        ),
    }
}

/// Convert LSP hover documentation into the visible, styled text that is shown
/// in the documentation buffer.
pub(super) fn documentation_to_read_only(doc: &Documentation) -> crate::text::ReadOnlyText {
    let (raw, format) = documentation_parts(doc);
    crate::render::decorations::format_doc_to_read_only(raw, format)
}

pub(super) fn formatted_doc_text_cached_in(
    doc_lines_cache: &mut Option<DocLinesCache>,
    doc: &Documentation,
) -> Rc<crate::text::ReadOnlyText> {
    let (raw, format) = documentation_parts(doc);
    if let Some(cached) = doc_lines_cache.as_ref()
        && cached.raw == raw
        && cached.format == format
    {
        return Rc::clone(&cached.text);
    }
    let text = Rc::new(crate::render::decorations::format_doc_to_read_only(
        raw, format,
    ));
    *doc_lines_cache = Some(DocLinesCache {
        raw: raw.to_string(),
        format,
        text: Rc::clone(&text),
    });
    text
}

impl App {
    /// Gutter width for a document with `line_count` lines.
    #[cfg(test)]
    pub(super) fn gutter_width_for_line_count(line_count: usize) -> u16 {
        EditorLayout::gutter_width_for_line_count(line_count)
    }

    #[cfg(test)]
    pub(super) fn editor_gutter_width(&self) -> u16 {
        EditorLayout::gutter_width_for_line_count(self.active_line_count())
    }

    pub(super) fn draw_synchronized<W: io::Write>(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<W>>,
    ) -> io::Result<()> {
        let desired_cursor_style = self.desired_cursor_style();
        let sync_cursor = self.last_cursor_style != Some(desired_cursor_style);
        // Queue BeginSynchronizedUpdate and Hide before `terminal.draw` writes
        // cell diffs so terminals without DEC Mode 2026 support never show the
        // hardware cursor jumping across intermediate cells during redraws.
        queue!(
            terminal.backend_mut(),
            BeginSynchronizedUpdate,
            cursor::Hide
        )?;
        let cursor_res = if sync_cursor {
            queue!(terminal.backend_mut(), desired_cursor_style)
        } else {
            Ok(())
        };
        if cursor_res.is_ok() {
            self.last_cursor_style = Some(desired_cursor_style);
        }
        let res = terminal
            .draw(|frame| {
                self.prepare_frame(frame.area()).render(frame);
            })
            .map(|_| ());
        let end_res = execute!(terminal.backend_mut(), EndSynchronizedUpdate);
        cursor_res.and(res).and(end_res)
    }

    #[cfg(test)]
    pub(super) fn draw(&mut self, frame: &mut Frame) {
        self.prepare_frame(frame.area()).render(frame);
    }

    #[cfg(test)]
    pub(super) fn render_to_buffer(&mut self) -> ratatui::buffer::Buffer {
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(
            self.terminal_width,
            self.terminal_height,
        ))
        .unwrap();
        terminal.draw(|frame| self.draw(frame)).unwrap();
        terminal.backend().buffer().clone()
    }

    #[cfg(test)]
    pub(super) fn rendered_editor_rects(&self, area: Rect) -> (Rect, Rect) {
        let layout = self.editor_layout(area);
        (layout.gutter, layout.text)
    }

    fn editor_layout(&self, area: Rect) -> EditorLayout {
        EditorLayout::compute(area, self.explorer_visibility(), self.active_line_count())
    }

    fn floating_pane_rect(
        area: Rect,
        pane: &FloatingPane,
        max_width: usize,
        max_height: usize,
    ) -> Rect {
        let max_content_w =
            u16::try_from(crate::render::max_line_width(pane.buffer.text()).clamp(28, max_width))
                .unwrap_or(u16::MAX);
        let body_height = u16::try_from(
            crate::text::TextSource::line_count(pane.buffer.text()).clamp(1, max_height),
        )
        .unwrap_or(u16::MAX);
        let popup_width = max_content_w.saturating_add(4).min(area.width);
        let popup_height = body_height.saturating_add(2).min(area.height);
        let x = area
            .x
            .saturating_add(area.width.saturating_sub(popup_width) / 2);
        let y = area
            .y
            .saturating_add(area.height.saturating_sub(popup_height) / 2);
        Rect::new(x, y, popup_width, popup_height)
    }

    fn completion_anchor(&self, text_area: Rect) -> CompletionAnchor {
        CompletionAnchor {
            text_area,
            cursor_col: self.active_viewport().column_number(),
            cursor_row: self.active_viewport().row_number(),
        }
    }

    pub(super) fn prepare_frame(&mut self, area: Rect) -> PreparedFrame<'_> {
        if area.width < MIN_TERMINAL_SIZE || area.height < MIN_TERMINAL_SIZE {
            return PreparedFrame {
                app: self,
                area,
                plan: FramePlan::TooSmall,
            };
        }
        if area.width != self.terminal_width || area.height != self.terminal_height {
            self.terminal_width = area.width;
            self.terminal_height = area.height;
        }
        self.refresh_git_branch_if_stale(Instant::now());
        if matches!(self.screen, AppScreen::Init(_)) {
            if self.explorer.open {
                let explorer_width = explorer_width_for(area.width, INIT_MIN_CONTENT_WIDTH);
                if explorer_width > 0 {
                    let exp_rect = Rect::new(area.x, area.y, explorer_width, area.height);
                    self.explorer.prepare_frame(exp_rect);
                }
            }
            let plan = match &self.screen {
                AppScreen::Init(init) => FramePlan::Init(init),
                AppScreen::Editor(_) => FramePlan::TooSmall,
            };
            return PreparedFrame {
                app: self,
                area,
                plan,
            };
        }

        // Line-number thresholds can change the gutter width while editing.
        self.sync_active_document_size();
        let decorations = self.editor_decoration_layers_mut();

        let layout = self.editor_layout(area);
        if let Some(exp_area) = layout.explorer {
            self.explorer.prepare_frame(exp_area);
        }
        if let Some(ref mut pane) = self.active_document_mut().hover_popup {
            let rect =
                Self::floating_pane_rect(area, pane, HOVER_MAX_INNER_WIDTH, HOVER_MAX_HEIGHT);
            pane.resize(
                usize::from(rect.width.saturating_sub(2).max(1)),
                usize::from(rect.height.saturating_sub(2).max(1)),
            );
        }
        if let Some(ref mut pane) = self.active_document_mut().help_popup {
            let rect = Self::floating_pane_rect(area, pane, HELP_MAX_INNER_WIDTH, HELP_MAX_HEIGHT);
            pane.resize(
                usize::from(rect.width.saturating_sub(2).max(1)),
                usize::from(rect.height.saturating_sub(2).max(1)),
            );
        }

        let completion_doc_rect = if self.completion_popup_visible() {
            let anchor = self.completion_anchor(layout.text);
            let file = self.active_document_mut();
            file.completion
                .prepare_frame(&mut file.doc_lines_cache, area, anchor)
        } else {
            None
        };
        let (tab_count, close_tab_confirm) = match &self.screen {
            AppScreen::Editor(ws) => (ws.len(), ws.close_tab_confirm()),
            AppScreen::Init(_) => (0, false),
        };

        PreparedFrame {
            app: self,
            area,
            plan: FramePlan::Editor {
                layout,
                decorations,
                completion_doc_rect,
                tab_count,
                close_tab_confirm,
            },
        }
    }

    fn draw_top_bar(&self, frame: &mut Frame, area: Rect, tab_count: usize) {
        if area.height < 2 || area.width == 0 {
            return;
        }
        let tab_area = Rect::new(area.x, area.y, area.width, 1);
        let crumb_area = Rect::new(area.x, area.y + 1, area.width, 1);
        let width = usize::from(tab_area.width);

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

        let lang = Self::language_label(&self.active_document().file_path);
        let badge_style = Style::default()
            .fg(theme::CYAN)
            .bg(theme::BADGE_BG)
            .add_modifier(Modifier::BOLD);
        let muted_style = Style::default().fg(theme::TEXT_MUTED).bg(theme::BG_HEADER);
        let right = [
            Span::styled(" ", badge_style),
            Span::styled(lang, badge_style),
            Span::styled(" ", badge_style),
            Span::styled(
                format!(
                    "  {} tab{}  ",
                    tab_count,
                    if tab_count == 1 { "" } else { "s" }
                ),
                muted_style,
            ),
        ];
        let right_width: usize = right.iter().map(|s| fast_str_width(&s.content)).sum();
        if left_width + right_width <= width {
            let gap = width - left_width - right_width;
            if gap > 0 {
                spans.push(Span::styled(
                    spaces(gap),
                    Style::default().bg(theme::BG_HEADER),
                ));
            }
            spans.extend(right);
        }
        render_spans_row(frame.buffer_mut(), tab_area, &spans, theme::BG_HEADER);

        // ── Breadcrumb / context strip ─────────────────────────────────
        let mut crumbs = vec![Span::styled(
            "  ",
            Style::default().bg(theme::BG_BREADCRUMB),
        )];
        let file_path = &self.active_document().file_path;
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
        let dirty = self.active_document().is_dirty();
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
        let mut right = Vec::with_capacity(4);
        if let Some(server_name) = self.lsp.server_display_name() {
            let server_name = Self::sanitize_single_line(server_name);
            if !server_name.is_empty() {
                right.push(Span::styled(
                    "● ",
                    Style::default().fg(theme::GREEN).bg(theme::BG_BREADCRUMB),
                ));
                right.push(Span::styled(
                    server_name,
                    Style::default()
                        .fg(theme::TEXT_MUTED)
                        .bg(theme::BG_BREADCRUMB),
                ));
                right.push(Span::styled(
                    "   ",
                    Style::default().bg(theme::BG_BREADCRUMB),
                ));
            }
        }
        right.push(Span::styled(
            "UTF-8  ·  LF  ",
            Style::default()
                .fg(theme::TEXT_DIM)
                .bg(theme::BG_BREADCRUMB),
        ));
        let right_width: usize = right.iter().map(|s| fast_str_width(&s.content)).sum();
        let width = usize::from(crumb_area.width);
        if crumb_left + right_width <= width {
            let gap = width - crumb_left - right_width;
            if gap > 0 {
                crumbs.push(Span::styled(
                    spaces(gap),
                    Style::default().bg(theme::BG_BREADCRUMB),
                ));
            }
            crumbs.extend(right);
        }
        render_spans_row(
            frame.buffer_mut(),
            crumb_area,
            &crumbs,
            theme::BG_BREADCRUMB,
        );
    }

    pub(super) fn language_label(path: &str) -> &'static str {
        crate::language::Language::display_label_for_path(path)
    }

    fn draw_footer(&self, frame: &mut Frame, area: Rect, current_line: usize, current_col: usize) {
        if area.height < 3 || area.width == 0 {
            return;
        }
        let status_area = Rect::new(area.x, area.y, area.width, 1);
        let message_area = Rect::new(area.x, area.y + 1, area.width, 1);
        let hint_area = Rect::new(area.x, area.y + 2, area.width, 1);
        let width = usize::from(area.width);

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
        if let Some(head) = self.git_head() {
            let (prefix, shown, truncated, branch_color) =
                git_head_display_parts(head, MAX_BRANCH_DISPLAY_WIDTH);
            if !shown.is_empty() {
                let branch_style = Style::default()
                    .fg(branch_color)
                    .bg(theme::BG_HEADER)
                    .add_modifier(Modifier::BOLD);
                left.push(Span::styled(prefix, branch_style));
                left.push(Span::styled(shown, branch_style));
                if truncated {
                    left.push(Span::styled("…", branch_style));
                }
                left.push(Span::styled(
                    "  │  ",
                    Style::default().fg(theme::BORDER).bg(theme::BG_HEADER),
                ));
            }
        }
        let file_name: &str = if self.active_document().file_path.is_empty() {
            "untitled"
        } else {
            Path::new(&self.active_document().file_path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&self.active_document().file_path)
        };
        left.push(Span::styled(
            file_name,
            Style::default()
                .fg(theme::TEXT_BRIGHT)
                .bg(theme::BG_HEADER)
                .add_modifier(Modifier::BOLD),
        ));
        if self.active_document().is_dirty() {
            left.push(Span::styled(
                " ●",
                Style::default()
                    .fg(theme::ORANGE)
                    .bg(theme::BG_HEADER)
                    .add_modifier(Modifier::BOLD),
            ));
        }

        let (errors, warnings) = self.active_document().diagnostics.counts();
        let mut right = Vec::with_capacity(8);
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
        let lang_style = Style::default().fg(theme::CYAN).bg(theme::BG_HEADER);
        right.push(Span::styled(
            Self::language_label(&self.active_document().file_path),
            lang_style,
        ));
        right.push(Span::styled("  ", lang_style));

        let left_width: usize = left.iter().map(|s| fast_str_width(&s.content)).sum();
        let right_width: usize = right.iter().map(|s| fast_str_width(&s.content)).sum();
        if left_width + right_width <= width {
            let gap = width - left_width - right_width;
            if gap > 0 {
                left.push(Span::styled(
                    spaces(gap),
                    Style::default().bg(theme::BG_HEADER),
                ));
            }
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
        render_spans_row(
            frame.buffer_mut(),
            message_area,
            &message_spans,
            theme::SURFACE,
        );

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
        let (text, accent): (&'static str, Color) = match self.focus_target() {
            FocusTarget::EditorSearch => {
                if let Some(input) = &self.active_document().search_input {
                    let prefix = if input.forward { "/ " } else { "? " };
                    let mut x =
                        write_str_to_row(buf, area.x, y, max_x, "  ", Style::default().bg(bg));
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
                return;
            }
            FocusTarget::Explorer => (
                "(j/k) move / (Enter) open / (h/l) collapse/expand / (Space e/Esc) close",
                theme::CYAN,
            ),
            FocusTarget::CloseTabConfirm => (
                "(y) save & close / (n/q) discard / (Esc) cancel",
                theme::RED,
            ),
            FocusTarget::ShowMessageRequest => (
                "(j/k/1-9) select / (Enter) confirm / (Esc/q) dismiss",
                theme::CYAN,
            ),
            FocusTarget::HelpPopup => (
                "(h/j/k/l/w/b) move / (gg/G) ends / (v/y) visual-yank / (/) search / (q/Esc/F1) close",
                theme::CYAN,
            ),
            FocusTarget::HoverPopup => (
                "(h/j/k/l/w/b) move / (gg/G) ends / (v/y) visual-yank / (/) search / (f/t/{/}) / (q/Esc) close",
                theme::CYAN,
            ),
            FocusTarget::CodeActions => self.active_document().code_actions.footer_hint(),
            FocusTarget::CompletionDocs | FocusTarget::CompletionList => {
                self.active_document().completion.footer_hint()
            }
            FocusTarget::ModeExiting => ("(y) save & quit / (n/q) quit", theme::RED),
            FocusTarget::Editor => match self.active_document().mode {
                Mode::Normal => self.active_document().input.pending_hint().unwrap_or((
                    "(i) insert / (v) visual / (<Space>e) files / (gt) tabs / (C-s) save",
                    theme::ACCENT,
                )),
                Mode::Insert => ("(Esc) normal / (Ctrl+Space) complete", theme::GREEN),
                Mode::Exiting => ("(y) save & quit / (n/q) quit", theme::RED),
                Mode::Visual => self.active_document().input.pending_hint().unwrap_or((
                    "(d) delete / (y) yank / (p) paste / (c) change / (<Space>l) lsp / (Esc) normal",
                    theme::PURPLE,
                )),
            },
            FocusTarget::InitInput | FocusTarget::InitMenu => {
                return;
            }
        };

        Self::render_hint_text_row(buf, area, text, accent, bg);
    }

    fn render_hint_text_row(
        buf: &mut ratatui::buffer::Buffer,
        area: Rect,
        text: &str,
        accent: Color,
        bg: Color,
    ) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let y = area.y;
        let max_x = area.x + area.width;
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
                x = write_str_to_row(buf, x, y, max_x, &rest[pos..], desc_style);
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

    fn draw_confirm_dialog(frame: &mut Frame, area: Rect, dialog: ConfirmDialog<'_>) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let ConfirmDialog {
            title,
            question,
            save_key,
            save_label,
            discard_key,
            discard_label,
            accent,
        } = dialog;
        let hint = "Enter / Y confirm   ·   N / Q discard   ·   Esc cancel";
        let actions_w = fast_str_width(save_key)
            + fast_str_width(save_label)
            + fast_str_width(discard_key)
            + fast_str_width(discard_label)
            + 12;
        let content_w = fast_str_width(question)
            .max(actions_w)
            .max(fast_str_width(hint));
        let max_w = area.width.saturating_sub(2).max(1).min(area.width);
        let popup_width = u16::try_from(content_w.saturating_add(10).clamp(20, 68))
            .unwrap_or(68)
            .min(max_w);
        let popup_height = 8u16.min(area.height);
        let x = area.x + area.width.saturating_sub(popup_width) / 2;
        let y = area.y + area.height.saturating_sub(popup_height) / 2;
        let popup_rect = Rect::new(x, y, popup_width, popup_height);
        Self::popup_shadow(frame, popup_rect);

        let lines = vec![
            Line::from(""),
            Line::from(Span::styled(
                question,
                Style::default()
                    .fg(theme::TEXT_BRIGHT)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(vec![
                Span::styled(" ", theme::key_style(theme::GREEN)),
                Span::styled(save_key, theme::key_style(theme::GREEN)),
                Span::styled(" ", theme::key_style(theme::GREEN)),
                Span::styled(" ", Style::default().fg(theme::TEXT)),
                Span::styled(save_label, Style::default().fg(theme::TEXT)),
                Span::styled("     ", Style::default().fg(theme::TEXT)),
                Span::styled(" ", theme::key_style(theme::YELLOW)),
                Span::styled(discard_key, theme::key_style(theme::YELLOW)),
                Span::styled(" ", theme::key_style(theme::YELLOW)),
                Span::styled(" ", Style::default().fg(theme::TEXT)),
                Span::styled(discard_label, Style::default().fg(theme::TEXT)),
                Span::styled(" ", Style::default().fg(theme::TEXT)),
            ]),
            Line::from(""),
            Line::from(Span::styled(hint, Style::default().fg(theme::TEXT_DIM))),
        ];
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(accent))
            .title(Span::styled(
                title,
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

    fn completion_popup_visible(&self) -> bool {
        matches!(self.active_document().mode, Mode::Insert)
            && !self.explorer.open
            && self.active_document().completion.popup_visible()
    }

    pub(super) fn draw_hover_popup(&self, frame: &mut Frame, area: Rect, cursor: CursorVisibility) {
        if let Some(ref pane) = self.active_document().hover_popup {
            Self::draw_read_only_surface(
                frame,
                area,
                pane,
                "Documentation",
                HOVER_MAX_INNER_WIDTH,
                HOVER_MAX_HEIGHT,
                cursor,
            );
        }
    }
    pub(super) fn draw_help_popup(&self, frame: &mut Frame, area: Rect, cursor: CursorVisibility) {
        if let Some(ref pane) = self.active_document().help_popup {
            Self::draw_read_only_surface(
                frame,
                area,
                pane,
                "Help",
                HELP_MAX_INNER_WIDTH,
                HELP_MAX_HEIGHT,
                cursor,
            );
        }
    }
    fn draw_read_only_surface(
        frame: &mut Frame,
        area: Rect,
        pane: &FloatingPane,
        label: &str,
        max_width: usize,
        max_height: usize,
        cursor: CursorVisibility,
    ) {
        let popup_rect = Self::floating_pane_rect(area, pane, max_width, max_height);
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
            show_cursor: cursor == CursorVisibility::Visible,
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
        ) && area.width > 0
            && area.height > 0
        {
            frame.set_cursor_position(Position::new(
                position.x.clamp(area.x, area.right().saturating_sub(1)),
                position.y.clamp(area.y, area.bottom().saturating_sub(1)),
            ));
        }
    }
    pub(super) fn tab_bar_spans(&self) -> Vec<Span<'_>> {
        let Some(ws) = self.editor() else {
            return Vec::new();
        };
        let mut spans = Vec::with_capacity(ws.len() * 5);
        for (idx, doc) in ws.documents().iter().enumerate() {
            let name: &str = if doc.file_path.is_empty() {
                "untitled"
            } else {
                Path::new(&doc.file_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&doc.file_path)
            };
            let (truncated, _) = name.unicode_truncate(22);
            let is_truncated = truncated.len() < name.len();
            let dirty = doc.is_dirty();
            if idx == ws.active_index() {
                let active_style = Style::default()
                    .fg(theme::TEXT_BRIGHT)
                    .bg(theme::TAB_ACTIVE_BG)
                    .add_modifier(Modifier::BOLD);
                spans.push(Span::styled(
                    "▌",
                    Style::default()
                        .fg(theme::ACCENT)
                        .bg(theme::TAB_ACTIVE_BG)
                        .add_modifier(Modifier::BOLD),
                ));
                spans.push(Span::styled(" ", active_style));
                spans.push(Span::styled(truncated, active_style));
                if is_truncated {
                    spans.push(Span::styled("…", active_style));
                }
                spans.push(Span::styled(" ", active_style));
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
                let inactive_style = Style::default().fg(theme::TEXT_MUTED).bg(theme::BG_HEADER);
                spans.push(Span::styled("  ", inactive_style));
                spans.push(Span::styled(truncated, inactive_style));
                if is_truncated {
                    spans.push(Span::styled("…", inactive_style));
                }
                spans.push(Span::styled(" ", inactive_style));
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
    pub(super) fn formatted_doc_text_cached(
        &mut self,
        doc: &Documentation,
    ) -> Rc<crate::text::ReadOnlyText> {
        formatted_doc_text_cached_in(&mut self.active_document_mut().doc_lines_cache, doc)
    }
    pub(super) fn draw_show_message_popup(
        frame: &mut Frame,
        area: Rect,
        request: &ShowMessageRequestState,
    ) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        const MAX_VISIBLE: usize = 8;
        let msg = Self::sanitize_single_line(request.message());
        let hint = "Enter: choose / Esc: dismiss / j,k or 1-9: navigate";
        let sanitized_actions: Vec<Cow<'_, str>> = request
            .actions()
            .iter()
            .map(|action| Self::sanitize_single_line(&action.title))
            .collect();
        let selected = if sanitized_actions.is_empty() {
            0
        } else {
            request.selected().min(sanitized_actions.len() - 1)
        };
        let initial_visible = sanitized_actions.len().min(MAX_VISIBLE);
        let initial_start = selected
            .saturating_sub(initial_visible.saturating_sub(1))
            .min(sanitized_actions.len().saturating_sub(initial_visible));
        let max_w = u16::try_from(
            std::iter::once(fast_str_width(&msg))
                .chain(std::iter::once(fast_str_width(hint)))
                .chain(
                    sanitized_actions
                        .iter()
                        .enumerate()
                        .skip(initial_start)
                        .take(initial_visible)
                        .map(|(idx, title)| {
                            let prefix_w = crate::render::decimal_digits(idx + 1) + 2;
                            prefix_w + fast_str_width(title)
                        }),
                )
                .max()
                .unwrap_or(32)
                .clamp(32, 76),
        )
        .unwrap_or(76);
        let popup_width = max_w.saturating_add(4).min(area.width);
        let inner_width = usize::from(popup_width.saturating_sub(2).max(1));
        let msg_rows = wrapped_line_count(&msg, inner_width);
        let hint_rows = wrapped_line_count(hint, inner_width);
        let max_inner_height = usize::from(area.height.saturating_sub(2));
        let fixed_rows = msg_rows
            .saturating_add(1 /* blank */)
            .saturating_add(hint_rows);
        let visible_count = sanitized_actions
            .len()
            .min(MAX_VISIBLE)
            .min(max_inner_height.saturating_sub(fixed_rows));
        let popup_height =
            u16::try_from(fixed_rows.saturating_add(visible_count).saturating_add(2))
                .unwrap_or(u16::MAX)
                .min(area.height);
        let x = area.x + (area.width.saturating_sub(popup_width)) / 2;
        let y = area.y + (area.height.saturating_sub(popup_height)) / 2;
        let popup_rect = Rect::new(x, y, popup_width, popup_height);
        let mut lines = Vec::with_capacity(visible_count + 3);
        lines.push(Line::from(Span::styled(
            msg,
            Style::default().fg(theme::TEXT_BRIGHT),
        )));
        lines.push(Line::from(""));
        let start = if visible_count == 0 {
            0
        } else {
            selected
                .saturating_sub(visible_count.saturating_sub(1))
                .min(sanitized_actions.len().saturating_sub(visible_count))
        };
        for (offset, title) in sanitized_actions
            .iter()
            .skip(start)
            .take(visible_count)
            .enumerate()
        {
            let idx = start + offset;
            let style = if idx == selected {
                Style::default()
                    .bg(theme::SELECTION_BG)
                    .fg(theme::TEXT_BRIGHT)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme::TEXT).bg(theme::OVERLAY)
            };
            let mut raw_row = format!(" {} {}", idx + 1, title);
            let trunc_len = fast_unicode_truncate(&raw_row, inner_width).0.len();
            raw_row.truncate(trunc_len);
            lines.push(Line::from(Span::styled(raw_row, style)));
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
    pub(super) fn diagnostic_at_cursor_or_line(&self) -> Option<&Diagnostic> {
        let cursor_pos = self.byte_offset_to_lsp_position(self.active_viewport().cursor_index());
        self.active_document().diagnostics.at_position(cursor_pos)
    }
    pub(super) fn sanitize_single_line(text: &str) -> Cow<'_, str> {
        let first = text
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("");
        if !first.chars().any(char::is_control) {
            return Cow::Borrowed(first);
        }
        let mut out = String::with_capacity(first.len());
        let mut chars = first.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\x1b' => match chars.peek().copied() {
                    Some('[') => {
                        chars.next();
                        for c in chars.by_ref() {
                            if ('@'..='~').contains(&c) {
                                break;
                            }
                        }
                    }
                    Some(']') => {
                        chars.next();
                        while let Some(c) = chars.next() {
                            if c == '\x07' {
                                break;
                            }
                            if c == '\x1b' && chars.peek() == Some(&'\\') {
                                chars.next();
                                break;
                            }
                        }
                    }
                    _ => {}
                },
                '\t' => out.push(' '),
                c if c.is_control() => {}
                c => out.push(c),
            }
        }
        Cow::Owned(out)
    }
    pub(super) fn logs_footer_shows_server_logs(&self) -> bool {
        let Some(ws) = self.editor() else {
            return false;
        };
        ws.active().lsp_status_message.is_none()
            && self.lsp.is_progress_empty()
            && self.diagnostic_at_cursor_or_line().is_none()
    }
    fn write_progress_item(out: &mut String, item: &LspProgressItem) {
        use std::fmt::Write as _;

        out.push_str(&Self::sanitize_single_line(item.title()));
        if let Some(pct) = item.percentage() {
            // INTENTIONAL: writing to String is infallible.
            let _ = write!(out, " {pct}%");
        }
        if let Some(msg) = item.message() {
            let clean_msg = Self::sanitize_single_line(msg);
            if !clean_msg.is_empty() {
                out.push_str(": ");
                out.push_str(&clean_msg);
            }
        }
    }
    pub(super) fn format_progress_item(item: &LspProgressItem) -> String {
        let mut out = String::new();
        Self::write_progress_item(&mut out, item);
        out
    }
    fn is_passive_save_status(msg: &str, severity: MessageType) -> bool {
        severity == MessageType::Info && msg == "Saved"
    }
    fn push_lsp_status_span<'a>(spans: &mut Vec<Span<'a>>, msg: &'a str, severity: MessageType) {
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
    }
    pub(super) fn build_logs_footer(&self) -> Line<'_> {
        let mut spans = Vec::with_capacity(6);
        let (errors, warnings) = self.active_document().diagnostics.counts();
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

        let status = self.active_document().lsp_status_message.as_ref();
        if let Some((msg, severity)) = status
            && !Self::is_passive_save_status(msg, *severity)
        {
            Self::push_lsp_status_span(&mut spans, msg, *severity);
            return Line::from(spans);
        }

        if let Some(diag) = self.diagnostic_at_cursor_or_line() {
            if !spans.is_empty() {
                spans.push(Span::raw(" | "));
            }
            let color =
                diagnostics::severity_color(diag.severity.unwrap_or(DiagnosticSeverity::Error));
            let msg_text = diagnostics::message_text(diag);
            let single_line_msg = Self::sanitize_single_line(msg_text);
            spans.push(Span::styled(single_line_msg, Style::default().fg(color)));
            return Line::from(spans);
        }

        if let Some((msg, severity)) = status {
            Self::push_lsp_status_span(&mut spans, msg, *severity);
            return Line::from(spans);
        }

        if !self.lsp.is_progress_empty() {
            if !spans.is_empty() {
                spans.push(Span::raw(" | "));
            }
            let mut progress_text = String::new();
            for (idx, item) in self.lsp.progress_items().iter().enumerate() {
                if idx > 0 {
                    progress_text.push_str(" | ");
                }
                Self::write_progress_item(&mut progress_text, item);
            }
            spans.push(Span::styled(
                progress_text,
                Style::default().fg(theme::CYAN),
            ));
            return Line::from(spans);
        }

        if let Some(server_name) = self.lsp.server_display_name() {
            let server_name = Self::sanitize_single_line(server_name);
            if !server_name.is_empty() {
                if !spans.is_empty() {
                    spans.push(Span::raw(" | "));
                }
                spans.push(Span::styled(server_name, Style::default().fg(theme::GREEN)));
            }
        }

        if let Some(log) = self.latest_visible_server_log() {
            if !spans.is_empty() {
                spans.push(Span::raw(" | "));
            }
            let color = match log.severity() {
                MessageType::Error => theme::RED,
                MessageType::Warning => theme::YELLOW,
                MessageType::Info | MessageType::Log | MessageType::Custom(_) => theme::GREEN,
                MessageType::Debug => theme::ACCENT,
            };
            let single_line_log = Self::sanitize_single_line(log.message());
            spans.push(Span::styled(single_line_log, Style::default().fg(color)));
        } else if spans.is_empty()
            && self.lsp.is_starting()
            && Language::from_path(&self.active_document().file_path).is_some_and(Language::has_lsp)
        {
            spans.push(Span::styled(
                "LSP starting...",
                Style::default().fg(theme::YELLOW),
            ));
        }

        Line::from(spans)
    }
    fn editor_decoration_layers_mut(&mut self) -> crate::render::DecorationLayers {
        let mut layers = crate::render::DecorationLayers::new();
        let visible_start = self.active_document().visible_start_byte();
        let visible_end = self.active_viewport().visible_end_byte();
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
        let query_range = self.active_document().query_range(visible_start);
        if let Some(layer) = self
            .active_document_mut()
            .highlight_visible_prepared(query_range)
        {
            layers.push_shared(layer);
        }
        if !self.active_document().diagnostics.is_empty() {
            layers.push(crate::render::diagnostic_spans(
                self.active_document()
                    .diagnostics
                    .visible_ranges(visible_start, visible_end, self.active_document().tree())
                    .into_iter()
                    .map(|(severity, range)| (diagnostics::severity_color(severity), range)),
            ));
        }
        if let Some(range) = self.visual_selection_range() {
            layers.push(crate::render::visual_selection_spans(range));
        }
        layers
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use gen_lsp_types::{
        CodeAction, CodeActionDisabled, CodeActionResponse, CompletionItem,
        CompletionItemLabelDetails, MarkupContent, MarkupKind, MessageActionItem,
        Position as LspPosition, Range as LspRange, ServerInfo,
    };
    use lsp_server::RequestId;
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};

    use super::*;

    fn ui_test_app(content: &str, width: usize, height: usize) -> App {
        let (_tx, rx) = mpsc::channel();
        App::with_viewport(content, width, height, true, "src/main.rs".to_string(), rx)
    }

    fn buffer_all_text(buf: &Buffer) -> String {
        let area = buf.area;
        let mut out = String::new();
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn buffer_row_text(buf: &Buffer, y: u16) -> String {
        let area = buf.area;
        let mut out = String::new();
        for x in area.x..area.right() {
            out.push_str(buf[(x, y)].symbol());
        }
        out
    }

    #[test]
    fn draw_confirm_dialog_small_terminal_does_not_overflow_and_pluralizes_multi_dirty_tabs() {
        let mut app = ui_test_app("first\n", 80, 24);
        // Dirty tab 1
        app.active_document_mut().insert(0, "x");
        // Add a second dirty tab
        let mut buf2 = crate::buffer::Buffer::editable("src/other.rs".to_string(), "second\n");
        buf2.insert_text(0, "y").unwrap();
        let doc2 = EditorDocument::new(buf2, "ysecond\n", 75, 19, true, "src/other.rs".to_string());
        app.editor_mut().unwrap().push(doc2);
        app.active_document_mut().mode = Mode::Exiting;
        assert_eq!(app.dirty_tab_count(), 2);

        // 12x11 terminal must not panic or overflow width
        let mut tiny = Terminal::new(TestBackend::new(12, 11)).unwrap();
        tiny.draw(|frame| app.draw(frame)).unwrap();

        // Standard terminal renders plural "Save all" wording
        let mut normal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        normal.draw(|frame| app.draw(frame)).unwrap();
        let text = buffer_all_text(normal.backend().buffer());
        assert!(
            text.contains("2 unsaved files. Save all before exiting?"),
            "expected plural quit question, got:\n{text}"
        );
        assert!(
            text.contains("Save all & quit"),
            "expected 'Save all & quit' label, got:\n{text}"
        );
        assert!(
            text.contains("Discard all & quit"),
            "expected 'Discard all & quit' label, got:\n{text}"
        );

        // When only 1 tab is dirty, keep singular wording
        app.editor_mut().unwrap().get_mut(1).unwrap().mark_clean();
        assert_eq!(app.dirty_tab_count(), 1);
        normal.draw(|frame| app.draw(frame)).unwrap();
        let singular_text = buffer_all_text(normal.backend().buffer());
        assert!(
            singular_text.contains("Save changes before exiting?"),
            "expected singular quit question, got:\n{singular_text}"
        );
        assert!(
            singular_text.contains("Save & quit"),
            "expected singular 'Save & quit', got:\n{singular_text}"
        );
    }

    #[test]
    fn draw_show_message_popup_long_wrapped_message_preserves_actions_and_hint() {
        let mut app = ui_test_app("fn main() {}\n", 80, 24);
        let long_msg = "rust-analyzer encountered a workspace configuration mismatch across multiple crates and requires you to select how to reload the project metadata now.";
        app.lsp
            .set_show_message_request_for_test(ShowMessageRequestState::new_for_test(
                RequestId::from(1),
                long_msg,
                vec![
                    MessageActionItem {
                        title: "Reload workspace".to_string(),
                        properties: Default::default(),
                    },
                    MessageActionItem {
                        title: "Ignore for now".to_string(),
                        properties: Default::default(),
                    },
                    MessageActionItem {
                        title: "Open settings".to_string(),
                        properties: Default::default(),
                    },
                ],
                1,
            ));

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let text = buffer_all_text(terminal.backend().buffer());
        assert!(
            text.contains("Reload workspace"),
            "expected first action visible, got:\n{text}"
        );
        assert!(
            text.contains("Open settings"),
            "expected last action visible, got:\n{text}"
        );
        assert!(
            text.contains("Enter: choose / Esc: dismiss / j,k or 1-9: navigate"),
            "expected hint line visible without clipping, got:\n{text}"
        );
    }

    #[test]
    fn lsp_strings_are_sanitized_in_widgets() {
        let mut app = ui_test_app("fn main() {\n    foo\n}\n", 80, 24);
        app.lsp.set_server_info_for_test(ServerInfo {
            name: "rust-\x1b[31manalyzer\x1b[0m\nsecond".to_string(),
            version: None,
        });

        // 1. Top bar server info + completion popup items
        app.active_document_mut().mode = Mode::Insert;
        app.active_document_mut()
            .completion
            .open_for_test(vec![CompletionItem {
                label: "foo\x1b[31m_bar\x1b[0m\nbad".to_string(),
                detail: Some("fn()\t\x07->\r ()\nmore".to_string()),
                label_details: Some(CompletionItemLabelDetails {
                    detail: Some("(\x1b[1mx\x1b[0m)\nnext".to_string()),
                    description: Some("\x1b[32mdesc\x1b[0m".to_string()),
                }),
                ..Default::default()
            }]);

        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let comp_text = buffer_all_text(terminal.backend().buffer());
        assert!(comp_text.contains("rust-analyzer"), "got:\n{comp_text}");
        assert!(comp_text.contains("foo_bar"), "got:\n{comp_text}");
        assert!(!comp_text.contains('\x1b'));
        assert!(!comp_text.contains('\x07'));
        assert!(!comp_text.contains("[31m"));
        assert!(!comp_text.contains("bad"));

        // 2. Code actions popup
        app.active_document_mut().completion.clear();
        app.active_document_mut().mode = Mode::Normal;
        app.active_document_mut().code_actions.begin_fetch(0);
        app.active_document_mut().code_actions.on_actions_received(
            vec![CodeActionResponse::CodeAction(CodeAction {
                title: "Import\t\x1b[33mfoo\x1b[0m\nsecond".to_string(),
                kind: Some(gen_lsp_types::CodeActionKind::Custom(
                    "quickfix\x1b[31m\nnext".into(),
                )),
                disabled: Some(CodeActionDisabled::new(
                    "bad\x1b[31m\x07reason\nline2".to_string(),
                )),
                ..Default::default()
            })],
            0,
            LspActivity::Idle,
            MenuAvailability::Allowed,
        );
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let ca_text = buffer_all_text(terminal.backend().buffer());
        assert!(ca_text.contains("[quickfix]"), "got:\n{ca_text}");
        assert!(ca_text.contains("Import foo"), "got:\n{ca_text}");
        assert!(ca_text.contains("(disabled: badreason)"), "got:\n{ca_text}");
        assert!(!ca_text.contains('\x1b'));
        assert!(!ca_text.contains("[33m"));
        assert!(!ca_text.contains("line2"));

        // 3. Show message request action titles
        app.active_document_mut().code_actions.close();
        app.lsp
            .set_show_message_request_for_test(ShowMessageRequestState::new_for_test(
                RequestId::from(2),
                "Choose\x1b[31m action\x1b[0m",
                vec![MessageActionItem {
                    title: "Apply\t\x1b[32mnow\x1b[0m\nignored".to_string(),
                    properties: Default::default(),
                }],
                0,
            ));
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let msg_text = buffer_all_text(terminal.backend().buffer());
        assert!(msg_text.contains("Choose action"), "got:\n{msg_text}");
        assert!(msg_text.contains("1 Apply now"), "got:\n{msg_text}");
        assert!(!msg_text.contains('\x1b'));
        assert!(!msg_text.contains("ignored"));
    }

    #[test]
    fn top_bar_and_footer_render_right_section_on_exact_fit() {
        let mut app = ui_test_app("hello\n", 80, 24);
        app.set_fs(crate::fs::MemoryFs::with_cwd("/no_git"));

        // Compute exact widths for top bar tab strip and breadcrumb strip
        let tab_left_w = "  ◆ tuixt  │  ".chars().count()
            + app
                .tab_bar_spans()
                .iter()
                .map(|s| fast_str_width(&s.content))
                .sum::<usize>();
        let tab_right_w = fast_str_width(" RUST ") + fast_str_width("  1 tab  ");
        let exact_tab_w = (tab_left_w + tab_right_w) as u16;

        let mut tab_term = Terminal::new(TestBackend::new(exact_tab_w, 2)).unwrap();
        tab_term
            .draw(|frame| app.draw_top_bar(frame, frame.area(), 1))
            .unwrap();
        let tab_row = buffer_row_text(tab_term.backend().buffer(), 0);
        assert!(
            tab_row.contains("RUST") && tab_row.contains("1 tab"),
            "expected right section on exact-fit tab strip (w={exact_tab_w}), got: {tab_row:?}"
        );

        // Exact fit for breadcrumb strip: "  src  ›  main.rs" + "UTF-8  ·  LF  "
        let crumb_left_w = fast_str_width("  src  ›  main.rs");
        let crumb_right_w = fast_str_width("UTF-8  ·  LF  ");
        let exact_crumb_w = (crumb_left_w + crumb_right_w) as u16;
        let mut crumb_term = Terminal::new(TestBackend::new(exact_crumb_w, 2)).unwrap();
        crumb_term
            .draw(|frame| app.draw_top_bar(frame, frame.area(), 1))
            .unwrap();
        let crumb_row = buffer_row_text(crumb_term.backend().buffer(), 1);
        assert!(
            crumb_row.contains("UTF-8  ·  LF"),
            "expected right section on exact-fit breadcrumb strip (w={exact_crumb_w}), got: {crumb_row:?}"
        );

        // Exact fit for footer status row without git branch:
        // " NORMAL   main.rs" + "✓ clean  │  Ln 1, Col 1  │  RUST  "
        let status_left_w = fast_str_width(" NORMAL ") + 2 + fast_str_width("main.rs");
        let status_right_w = fast_str_width("✓ clean  │  Ln 1, Col 1  │  RUST  ");
        let exact_footer_w = (status_left_w + status_right_w) as u16;
        let mut footer_term = Terminal::new(TestBackend::new(exact_footer_w, 3)).unwrap();
        footer_term
            .draw(|frame| app.draw_footer(frame, frame.area(), 1, 1))
            .unwrap();
        let status_row = buffer_row_text(footer_term.backend().buffer(), 0);
        assert!(
            status_row.contains("✓ clean") && status_row.contains("RUST"),
            "expected right section on exact-fit footer (w={exact_footer_w}), got: {status_row:?}"
        );

        // Exact fit for footer status row WITH git branch:
        // " NORMAL   ⎇ main  │  main.rs" + "✓ clean  │  Ln 1, Col 1  │  RUST  "
        let mem = crate::fs::MemoryFs::with_cwd("/repo");
        mem.add_file("/repo/.git/HEAD", "ref: refs/heads/main\n");
        mem.add_file("/repo/src/main.rs", "hello\n");
        app.set_fs(mem);
        let branch_left_w = fast_str_width(" NORMAL   ⎇ main  │  main.rs");
        let exact_branch_footer_w = (branch_left_w + status_right_w) as u16;
        let mut branch_term = Terminal::new(TestBackend::new(exact_branch_footer_w, 3)).unwrap();
        branch_term
            .draw(|frame| app.draw_footer(frame, frame.area(), 1, 1))
            .unwrap();
        let branch_row = buffer_row_text(branch_term.backend().buffer(), 0);
        assert!(
            branch_row.contains("⎇ main")
                && branch_row.contains("✓ clean")
                && branch_row.contains("RUST"),
            "expected branch and right section on exact-fit footer (w={exact_branch_footer_w}), got: {branch_row:?}"
        );
    }

    #[test]
    fn footer_renders_git_branch_detached_head_truncation_and_absence() {
        let mut app = ui_test_app("fn main() {}\n", 100, 24);

        // 1. Attached branch
        let mem = crate::fs::MemoryFs::with_cwd("/repo");
        mem.add_file("/repo/.git/HEAD", "ref: refs/heads/thermo_nuclear\n");
        mem.add_file("/repo/src/main.rs", "fn main() {}\n");
        app.set_fs(mem);
        let mut term = Terminal::new(TestBackend::new(100, 3)).unwrap();
        term.draw(|frame| app.draw_footer(frame, frame.area(), 1, 1))
            .unwrap();
        let buf = term.backend().buffer();
        let row = buffer_row_text(buf, 0);
        assert!(
            row.contains("⎇ thermo_nuclear  │  main.rs"),
            "expected branch segment in footer, got: {row:?}"
        );
        let icon_col = row.find('⎇').expect("branch icon present");
        let icon_x = row[..icon_col].chars().count() as u16;
        assert_eq!(buf[(icon_x, 0)].fg, theme::TEAL);

        // 2. Detached HEAD uses @short-oid and YELLOW accent
        let detached_mem = crate::fs::MemoryFs::with_cwd("/repo");
        detached_mem.add_file(
            "/repo/.git/HEAD",
            "1a56cd2f09a8b7c6d5e4f3a2b1c0d9e8f7a6b5c4\n",
        );
        detached_mem.add_file("/repo/src/main.rs", "fn main() {}\n");
        app.set_fs(detached_mem);
        term.draw(|frame| app.draw_footer(frame, frame.area(), 1, 1))
            .unwrap();
        let detached_buf = term.backend().buffer();
        let detached_row = buffer_row_text(detached_buf, 0);
        assert!(
            detached_row.contains("⎇ @1a56cd2  │  main.rs"),
            "expected detached HEAD in footer, got: {detached_row:?}"
        );
        let detached_col = detached_row.find('⎇').expect("detached icon present");
        let detached_x = detached_row[..detached_col].chars().count() as u16;
        assert_eq!(detached_buf[(detached_x, 0)].fg, theme::YELLOW);

        // 3. Long branch name truncates with ellipsis within MAX_BRANCH_DISPLAY_WIDTH
        let long_mem = crate::fs::MemoryFs::with_cwd("/repo");
        long_mem.add_file(
            "/repo/.git/HEAD",
            "ref: refs/heads/feature/extremely-long-branch-name-that-overflows\n",
        );
        long_mem.add_file("/repo/src/main.rs", "fn main() {}\n");
        app.set_fs(long_mem);
        term.draw(|frame| app.draw_footer(frame, frame.area(), 1, 1))
            .unwrap();
        let long_row = buffer_row_text(term.backend().buffer(), 0);
        assert!(
            long_row.contains("⎇ feature/extremely-long-…  │  main.rs"),
            "expected truncated branch in footer, got: {long_row:?}"
        );

        // 4. Outside a git repository, no branch segment is rendered
        app.set_fs(crate::fs::MemoryFs::with_cwd("/plain"));
        term.draw(|frame| app.draw_footer(frame, frame.area(), 1, 1))
            .unwrap();
        let plain_row = buffer_row_text(term.backend().buffer(), 0);
        assert!(
            !plain_row.contains('⎇'),
            "unexpected branch icon: {plain_row:?}"
        );
        assert!(plain_row.contains("NORMAL   main.rs"), "got: {plain_row:?}");
    }

    #[test]
    fn git_branch_tracks_tab_switches_inherited_root_and_ttl_refresh() {
        let mem = crate::fs::MemoryFs::with_cwd("/repo_a");
        mem.add_file("/repo_a/.git/HEAD", "ref: refs/heads/alpha\n");
        mem.add_file("/repo_a/src/a.rs", "fn a() {}\n");
        mem.add_file("/repo_b/.git/HEAD", "ref: refs/heads/beta\n");
        mem.add_file("/repo_b/src/b.rs", "fn b() {}\n");
        mem.add_file("/external_crate/src/lib.rs", "pub fn ext() {}\n");
        mem.add_file("/tmp_plain/scratch.txt", "scratch\n");

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(100, 24, rx);
        app.set_fs(mem);

        // Init screen reflects cwd's branch.
        assert_eq!(app.git_head(), Some(&GitHead::Branch("alpha".to_string())));

        // Opening a file in repo B updates the branch to beta.
        app.open_file_in_tab("/repo_b/src/b.rs", OpenMode::ExistingOnly)
            .unwrap();
        assert_eq!(app.git_head(), Some(&GitHead::Branch("beta".to_string())));

        // Opening a file in repo A switches branch to alpha.
        app.open_file_in_tab("/repo_a/src/a.rs", OpenMode::ExistingOnly)
            .unwrap();
        assert_eq!(app.git_head(), Some(&GitHead::Branch("alpha".to_string())));

        // Switching back to tab 0 updates branch back to beta.
        app.switch_tab(0);
        assert_eq!(app.git_head(), Some(&GitHead::Branch("beta".to_string())));

        // External file opened with inherited workspace root keeps the workspace's branch.
        app.open_file_in_tab_with_root_policy(
            "/external_crate/src/lib.rs",
            OpenMode::ExistingOnly,
            LspRootPolicy::Inherited {
                server_command: "rust-analyzer",
                root_path: Some(std::path::PathBuf::from("/repo_a")),
            },
        )
        .unwrap();
        assert_eq!(app.git_head(), Some(&GitHead::Branch("alpha".to_string())));

        // Standalone file outside any git repo shows no branch.
        app.open_file_in_tab("/tmp_plain/scratch.txt", OpenMode::ExistingOnly)
            .unwrap();
        assert_eq!(app.git_head(), None);

        // Closing all tabs returns to Init screen and restores cwd's branch.
        while app.editor().is_some() {
            app.close_current_tab();
        }
        assert_eq!(app.git_head(), Some(&GitHead::Branch("alpha".to_string())));

        // Periodic refresh: mutating `.git/HEAD` on disk is picked up once TTL elapses.
        let dir = crate::fs::TempDir::new("git-ttl-refresh");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let head_file = dir.join(".git/HEAD");
        std::fs::write(&head_file, "ref: refs/heads/initial\n").unwrap();
        let file = dir.join("main.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let (_tx2, rx2) = mpsc::channel();
        let mut live_app = App::new(
            "fn main() {}\n",
            100,
            24,
            true,
            file.to_string_lossy().into_owned(),
            rx2,
        );
        assert_eq!(
            live_app.git_head(),
            Some(&GitHead::Branch("initial".to_string()))
        );
        let t0 = Instant::now();
        live_app.refresh_git_branch_now(t0);

        std::fs::write(&head_file, "ref: refs/heads/switched\n").unwrap();
        // Before TTL elapses, cache stays at `initial`.
        live_app.refresh_git_branch_if_stale(t0 + Duration::from_millis(500));
        assert_eq!(
            live_app.git_head(),
            Some(&GitHead::Branch("initial".to_string()))
        );
        // Once TTL elapses, cache refreshes to `switched`.
        live_app.refresh_git_branch_if_stale(t0 + GIT_BRANCH_REFRESH_INTERVAL);
        assert_eq!(
            live_app.git_head(),
            Some(&GitHead::Branch("switched".to_string()))
        );
    }

    #[test]
    fn render_hint_text_row_does_not_duplicate_prefix_on_unmatched_delimiter() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 50, 1));
        App::render_hint_text_row(
            &mut buf,
            Rect::new(0, 0, 50, 1),
            "prefix (unclosed",
            theme::ACCENT,
            theme::BG_BREADCRUMB,
        );
        let row = buffer_row_text(&buf, 0);
        assert_eq!(row.trim_end(), "  prefix (unclosed");

        let mut buf2 = Buffer::empty(Rect::new(0, 0, 50, 1));
        App::render_hint_text_row(
            &mut buf2,
            Rect::new(0, 0, 50, 1),
            "(ok) mid <unclosed",
            theme::ACCENT,
            theme::BG_BREADCRUMB,
        );
        let row2 = buffer_row_text(&buf2, 0);
        assert_eq!(row2.trim_end(), "  (ok) mid <unclosed");
    }

    #[test]
    fn cursor_hidden_when_show_message_request_or_search_input_active() {
        let mut app = ui_test_app("hello world\n", 80, 24);

        // Baseline: editor cursor is shown in Normal mode
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        // Verify TestBackend cursor was shown by checking position was updated to text area
        let base_pos = terminal.get_cursor_position().unwrap();
        assert!(base_pos.y >= 2);

        // When show_message_request is active, hardware cursor must NOT be shown/moved
        let mut msg_term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        app.lsp
            .set_show_message_request_for_test(ShowMessageRequestState::new_for_test(
                RequestId::from(9),
                "Alert",
                vec![],
                0,
            ));
        let frame_cursor = {
            let mut cursor_was_set = false;
            msg_term
                .draw(|frame| {
                    app.draw(frame);
                    // In ratatui, set_cursor_position updates the backend only when set on frame;
                    // we inspect via TestBackend cursor position after moving it to a sentinel first.
                    cursor_was_set = true;
                })
                .unwrap();
            cursor_was_set
        };
        assert!(frame_cursor);
        assert_eq!(
            msg_term.get_cursor_position().unwrap(),
            Position::new(0, 0),
            "hardware cursor must remain untouched/hidden while show_message_request is active"
        );

        // When search_input is active, hardware cursor must NOT be shown/moved
        app.lsp.clear_show_message_request_for_test();
        app.active_document_mut().search_input = Some(SearchInput {
            query: "hello".to_string(),
            forward: true,
        });
        let mut search_term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        search_term.draw(|frame| app.draw(frame)).unwrap();
        assert_eq!(
            search_term.get_cursor_position().unwrap(),
            Position::new(0, 0),
            "hardware cursor must remain untouched/hidden while search_input is active"
        );
    }

    #[test]
    fn cursor_and_completion_popup_clamp_safely_on_shrink_lag() {
        let mut app = ui_test_app("fn main() {\n    println!();\n}\n", 80, 24);
        app.active_document_mut().mode = Mode::Insert;
        app.active_viewport_mut().set_row_column_for_test(50, 200);
        app.active_document_mut()
            .completion
            .open_for_test(vec![CompletionItem {
                label: "println!".to_string(),
                ..Default::default()
            }]);

        // Draw onto a smaller frame without prior ResizeEvent
        let mut small = Terminal::new(TestBackend::new(20, 12)).unwrap();
        small.draw(|frame| app.draw(frame)).unwrap();
        let pos = small.get_cursor_position().unwrap();
        assert!(pos.x < 20 && pos.y < 12, "cursor out of bounds: {pos:?}");

        // Direct completion draw with huge viewport row/col must clamp inside area
        app.active_viewport_mut().set_row_column_for_test(999, 999);
        small
            .draw(|frame| {
                let area = frame.area();
                app.active_document().completion.draw(
                    frame,
                    area,
                    CompletionAnchor {
                        text_area: Rect::new(4, 2, 16, 7),
                        cursor_col: 999,
                        cursor_row: 999,
                    },
                    "",
                    None,
                    CursorVisibility::Hidden,
                );
            })
            .unwrap();
    }

    #[test]
    fn draw_show_message_popup_clamps_huge_wrapped_height_instead_of_wrapping_u16() {
        let hint = "Enter: choose / Esc: dismiss / j,k or 1-9: navigate";
        let hint_rows = wrapped_line_count(hint, 1);
        let word_count = (usize::from(u16::MAX) + 1).saturating_sub(hint_rows + 3);
        let message = "a ".repeat(word_count);
        let request =
            ShowMessageRequestState::new_for_test(RequestId::from(42), message, Vec::new(), 0);

        let mut terminal = Terminal::new(TestBackend::new(3, 50)).unwrap();
        terminal
            .draw(|frame| {
                App::draw_show_message_popup(frame, frame.area(), &request);
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        assert_eq!(
            buf[(0, 0)].symbol(),
            "╭",
            "expected popup top border at y=0 (height must clamp to area.height, not wrap u16)"
        );
        assert_eq!(
            buf[(0, 49)].symbol(),
            "╰",
            "expected popup bottom border at y=49 (height must clamp to area.height, not wrap u16)"
        );
    }

    #[test]
    fn zero_width_diagnostic_spans_full_multibyte_utf8_character() {
        for (content, expected_len) in [("漢abc\n", "漢".len()), ("😀x\n", "😀".len())] {
            let mut app = ui_test_app(content, 40, 10);
            app.active_document_mut()
                .diagnostics
                .replace(vec![Diagnostic {
                    range: LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 0)),
                    severity: Some(DiagnosticSeverity::Error),
                    message: gen_lsp_types::Message::String("zero-width".to_string()),
                    ..Default::default()
                }]);
            let ranges = app.active_document().diagnostics.visible_ranges(
                0,
                content.len(),
                app.active_document().tree(),
            );
            assert_eq!(
                ranges,
                vec![(DiagnosticSeverity::Error, 0..expected_len)],
                "zero-width diagnostic on {content:?} should span full UTF-8 char"
            );
        }
    }

    #[test]
    fn markdown_docs_are_formatted_into_styled_text() {
        let doc = Documentation::MarkupContent(MarkupContent::new(
            MarkupKind::Markdown,
            "```rust\nfn foo()\n```\n\n# Heading\nUse `foo` now.".to_string(),
        ));
        let text = documentation_to_read_only(&doc);
        assert_eq!(
            crate::text::TextSource::to_text(&text),
            "fn foo()\n\nHeading\nUse foo now."
        );
        assert!(
            text.styles()
                .iter()
                .any(|span| span.style.fg == Some(theme::DOC_CODE))
        );
        assert!(
            text.styles()
                .iter()
                .any(|span| span.style.fg == Some(theme::YELLOW))
        );
        assert!(
            text.styles()
                .iter()
                .any(|span| span.style.bg == Some(theme::DOC_INLINE_CODE_BG))
        );
    }

    #[test]
    fn plain_string_docs_preserve_lines() {
        use crate::text::TextSource;

        let doc = Documentation::String("hello\nworld".to_string());
        let text = documentation_to_read_only(&doc);
        assert_eq!(text.line_count(), 2);
        assert_eq!(text.line_start(1), 6);
    }

    #[test]
    fn documentation_to_read_only_preserves_leading_blank_lines() {
        use crate::text::TextSource;

        let plain = Documentation::String("\n\nhello".to_string());
        let plain_text = documentation_to_read_only(&plain);
        assert_eq!(plain_text.to_text(), "\n\nhello");
        assert_eq!(plain_text.line_count(), 3);
        assert_eq!(plain_text.line_text(0), "");
        assert_eq!(plain_text.line_text(1), "");
        assert_eq!(plain_text.line_text(2), "hello");

        let md = Documentation::MarkupContent(MarkupContent::new(
            MarkupKind::Markdown,
            "\n\nhello `world`".to_string(),
        ));
        let md_text = documentation_to_read_only(&md);
        assert_eq!(md_text.to_text(), "\n\nhello world");
        assert_eq!(md_text.line_count(), 3);

        let fenced = Documentation::MarkupContent(MarkupContent::new(
            MarkupKind::Markdown,
            "```rust\n\nfn main() {}\n```".to_string(),
        ));
        let fenced_text = documentation_to_read_only(&fenced);
        assert_eq!(fenced_text.to_text(), "\nfn main() {}");
        assert_eq!(fenced_text.line_count(), 2);
    }

    #[test]
    fn render_seam_is_strictly_immutable_after_prepare_frame() {
        let mut app = ui_test_app("fn main() {\n    let x = 1;\n}\n", 80, 24);
        let area = Rect::new(0, 0, 80, 24);
        let prepared = app.prepare_frame(area);
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        terminal.draw(|frame| prepared.render_ref(frame)).unwrap();
        let text = buffer_all_text(terminal.backend().buffer());
        assert!(text.contains("fn main()"));
        assert!(text.contains("let x = 1;"));
    }

    #[test]
    fn footer_hints_follow_focus_target_precedence() {
        let hint_row = |app: &App| -> String {
            let mut buf = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 120, 1));
            app.render_footer_hint_row(&mut buf, Rect::new(0, 0, 120, 1));
            buffer_row_text(&buf, 0)
        };

        let mut app = ui_test_app("hello\n", 80, 24);
        // Active search_input shows search prompt when focused.
        app.active_document_mut().search_input = Some(SearchInput {
            forward: true,
            query: "hidden".to_string(),
        });
        assert!(hint_row(&app).contains("/ hidden"));

        // Overlays with higher precedence MUST NOT be overridden by hidden search_input.
        app.active_document_mut().code_actions.begin_fetch(0);
        let ca_hint = hint_row(&app);
        assert!(ca_hint.contains("(Esc) cancel"), "got: {ca_hint}");
        assert!(!ca_hint.contains("hidden"), "got: {ca_hint}");

        let dummy_pane = || {
            FloatingPane::new_read_only("Docs", crate::text::ReadOnlyText::new(""), 40, 10, true)
        };
        app.active_document_mut().hover_popup = Some(dummy_pane());
        let hover_hint = hint_row(&app);
        assert!(hover_hint.contains("(f/t/{/})"), "got: {hover_hint}");
        assert!(!hover_hint.contains("hidden"), "got: {hover_hint}");

        app.active_document_mut().help_popup = Some(dummy_pane());
        let help_hint = hint_row(&app);
        assert!(help_hint.contains("(q/Esc/F1) close"), "got: {help_hint}");
        assert!(!help_hint.contains("hidden"), "got: {help_hint}");

        app.lsp
            .set_show_message_request_for_test(ShowMessageRequestState::new_for_test(
                1.into(),
                "Alert",
                vec![],
                0,
            ));
        let msg_hint = hint_row(&app);
        assert!(msg_hint.contains("(j/k/1-9) select"), "got: {msg_hint}");
        assert!(!msg_hint.contains("hidden"), "got: {msg_hint}");

        app.explorer.open = true;
        let exp_hint = hint_row(&app);
        assert!(exp_hint.contains("collapse/expand"), "got: {exp_hint}");
        assert!(!exp_hint.contains("hidden"), "got: {exp_hint}");

        app.editor_mut().unwrap().set_close_tab_confirm(true);
        let close_hint = hint_row(&app);
        assert!(close_hint.contains("save & close"), "got: {close_hint}");
        assert!(!close_hint.contains("hidden"), "got: {close_hint}");

        // CompletionDocs hint
        app.editor_mut().unwrap().set_close_tab_confirm(false);
        app.explorer.open = false;
        app.lsp.clear_show_message_request_for_test();
        app.active_document_mut().help_popup = None;
        app.active_document_mut().hover_popup = None;
        app.active_document_mut().code_actions.close();
        app.active_document_mut().search_input = None;
        app.active_document_mut().mode = Mode::Insert;
        app.active_document_mut()
            .completion
            .open_configured_for_test(
                vec![CompletionItem {
                    label: "foo".to_string(),
                    ..Default::default()
                }],
                0,
                false,
                true,
                dummy_pane(),
            );
        let docs_hint = hint_row(&app);
        assert!(docs_hint.contains("(F2/Esc) list"), "got: {docs_hint}");
    }

    #[test]
    fn draw_synchronized_hides_cursor_before_writing_cells_and_restores_it() {
        #[derive(Clone, Default)]
        struct SharedBuf(Rc<RefCell<Vec<u8>>>);

        impl io::Write for SharedBuf {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.borrow_mut().extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let (_tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new("alpha\nbeta\ngamma\n", 40, 12, false, "test.rs", rx);
        app.active_document_mut().refresh_window();

        let shared = SharedBuf::default();
        let backend = CrosstermBackend::new(shared.clone());
        let mut terminal = Terminal::with_options(
            backend,
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(Rect::new(0, 0, 40, 12)),
            },
        )
        .unwrap();

        // Frame 1 establishes the visible cursor.
        app.draw_synchronized(&mut terminal).unwrap();
        shared.0.borrow_mut().clear();

        // Frame 2 moves down (changing cells) and must still hide the cursor before
        // emitting cell diffs, then show it again before EndSynchronizedUpdate.
        app.apply_editor_motion(Motion::Down, 1);
        app.draw_synchronized(&mut terminal).unwrap();

        let bytes = shared.0.borrow();
        let out = String::from_utf8_lossy(&bytes);
        let begin_sync = out
            .find("\x1b[?2026h")
            .expect("expected BeginSynchronizedUpdate");
        let hide = out.find("\x1b[?25l").expect("expected cursor::Hide");
        let show = out.rfind("\x1b[?25h").expect("expected cursor::Show");
        let end_sync = out
            .rfind("\x1b[?2026l")
            .expect("expected EndSynchronizedUpdate");

        assert!(
            begin_sync < hide,
            "BeginSynchronizedUpdate must precede Hide"
        );
        assert!(hide < show, "Hide must precede Show");
        assert!(show < end_sync, "Show must precede EndSynchronizedUpdate");
    }

    #[test]
    fn footer_never_shows_lsp_starting_for_syntax_only_language() {
        for (path, content) in [
            ("index.html", "<div>hi</div>\n"),
            ("page.htm", "<p>hi</p>\n"),
            ("styles.css", "body { color: red; }\n"),
            (".env", "PORT=8080\n"),
            (".env.local", "DEBUG=true\n"),
            ("prod.env", "API_URL=\"https://example.com\"\n"),
        ] {
            let (_tx, rx) = mpsc::channel();
            let syntax_app = App::with_viewport(content, 80, 24, true, path.to_string(), rx);
            let syntax_footer: String = syntax_app
                .build_logs_footer()
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            assert!(
                !syntax_footer.contains("LSP starting..."),
                "syntax-only file {path} must not show 'LSP starting...', got: {syntax_footer:?}"
            );
        }

        let (_tx2, rx2) = mpsc::channel();
        let mut rust_app =
            App::with_viewport("fn main() {}\n", 80, 24, true, "main.rs".to_string(), rx2);
        rust_app.set_lsp_starter(|_language, _root, session_id| LspHandle::noop(session_id));
        let rust_footer: String = rust_app
            .build_logs_footer()
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(
            rust_footer.contains("LSP starting..."),
            "LSP-backed file should still show 'LSP starting...' while starting, got: {rust_footer:?}"
        );
    }

    #[test]
    fn footer_and_breadcrumb_clear_lsp_starting_when_server_initializes_without_server_info() {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport(
            "export default function Page() { return <div />; }\n",
            100,
            24,
            true,
            "resources/pages/Home.tsx".to_string(),
            rx,
        );
        app.set_lsp_starter(|_language, _root, session_id| LspHandle::noop(session_id));

        let starting_footer: String = app
            .build_logs_footer()
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(
            starting_footer.contains("LSP starting..."),
            "expected 'LSP starting...' before Initialized, got: {starting_footer:?}"
        );

        let (to_lsp_tx, _to_lsp_rx) = mpsc::channel();
        app.process_lsp_event(LspEvent::Initialized {
            session_id: 1,
            sender: to_lsp_tx,
            server_capabilities: Box::default(),
            server_info: None,
        });

        let ready_footer: String = app
            .build_logs_footer()
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(
            !ready_footer.contains("LSP starting..."),
            "ready server without server_info must not remain stuck on 'LSP starting...', got: {ready_footer:?}"
        );
        assert!(
            ready_footer.contains("typescript-language-server"),
            "footer should fall back to server command when server_info is absent, got: {ready_footer:?}"
        );

        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let screen = buffer_all_text(terminal.backend().buffer());
        assert!(
            !screen.contains("LSP starting..."),
            "rendered screen must not show 'LSP starting...' after init, got:\n{screen}"
        );
        assert!(
            screen.contains("typescript-language-server"),
            "rendered screen should show fallback server name, got:\n{screen}"
        );
    }

    #[test]
    fn footer_does_not_revert_to_lsp_starting_after_setup_failure() {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport(
            "export const x = 1;\n",
            80,
            24,
            true,
            "resources/pages/Home.tsx".to_string(),
            rx,
        );
        app.set_lsp_starter(|_language, _root, session_id| LspHandle::noop(session_id));

        app.process_lsp_event(LspEvent::SetupFailed {
            session_id: 1,
            message: "No such file or directory".to_string(),
        });
        app.lsp.clear_logs_for_test();

        let footer: String = app
            .build_logs_footer()
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(
            !footer.contains("LSP starting..."),
            "stopped/failed LSP session must not revert to 'LSP starting...', got: {footer:?}"
        );
    }

    #[test]
    fn hint_and_warning_diagnostics_render_with_teal_and_yellow_colors() {
        let mut app = ui_test_app("const unused = 1;\nconst warn = 2;\n", 80, 12);
        app.active_document_mut().diagnostics.replace(vec![
            Diagnostic {
                range: LspRange::new(LspPosition::new(0, 6), LspPosition::new(0, 12)),
                severity: Some(DiagnosticSeverity::Hint),
                message: gen_lsp_types::Message::String(
                    "'unused' is declared but its value is never read.".to_string(),
                ),
                ..Default::default()
            },
            Diagnostic {
                range: LspRange::new(LspPosition::new(1, 6), LspPosition::new(1, 10)),
                severity: Some(DiagnosticSeverity::Warning),
                message: gen_lsp_types::Message::String("warning diagnostic".to_string()),
                ..Default::default()
            },
        ]);

        // Cursor on line 0 (Hint): footer span uses theme::TEAL.
        let hint_footer = app.build_logs_footer();
        let hint_span = hint_footer
            .spans
            .iter()
            .find(|s| s.content.contains("never read"))
            .expect("hint diagnostic message should appear in footer");
        assert_eq!(hint_span.style.fg, Some(theme::TEAL));

        // Rendered gutter and underline colors use TEAL on line 0 and YELLOW on line 1.
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buf = terminal.backend().buffer();
        let (gutter_rect, text_rect) = app.rendered_editor_rects(buf.area);
        assert_eq!(buf[(gutter_rect.x, gutter_rect.y)].fg, theme::TEAL);
        assert_eq!(buf[(gutter_rect.x, gutter_rect.y + 1)].fg, theme::YELLOW);
        assert_eq!(
            buf[(text_rect.x + 6, text_rect.y)].underline_color,
            theme::TEAL
        );
        assert_eq!(
            buf[(text_rect.x + 6, text_rect.y + 1)].underline_color,
            theme::YELLOW
        );

        // Move cursor to line 1 (Warning): footer span uses theme::YELLOW.
        let cursor_mode = app.active_document().cursor_mode();
        let (viewport, tree) = app.active_document_mut().viewport_and_tree_mut();
        viewport.move_down(tree, cursor_mode);
        let warn_footer = app.build_logs_footer();
        let warn_span = warn_footer
            .spans
            .iter()
            .find(|s| s.content.contains("warning diagnostic"))
            .expect("warning diagnostic message should appear in footer");
        assert_eq!(warn_span.style.fg, Some(theme::YELLOW));
    }
}
