use std::cmp::{max, min};

use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Direction, Layout, Position},
    prelude::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Wrap},
};
use unicode_truncate::UnicodeTruncateStr;
use unicode_width::UnicodeWidthStr;

use super::*;

impl App {
    pub(super) fn draw_synchronized(&self, terminal: &mut DefaultTerminal) -> io::Result<()> {
        execute!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
        let res = terminal.draw(|frame| self.draw(frame)).map(|_| ());
        let _ = execute!(terminal.backend_mut(), EndSynchronizedUpdate);
        res
    }
    pub(super) fn draw(&self, frame: &mut Frame) {
        let area = frame.area();
        if area.width < 11 || area.height < 11 {
            let msg =
                Paragraph::new("Terminal too small, please resize").alignment(Alignment::Center);
            frame.render_widget(msg, area);
            return;
        }
        if self.screen == Screen::Init || self.documents.is_empty() {
            if self.explorer.open {
                let explorer_width = (area.width / 3)
                    .clamp(18, 36)
                    .min(area.width.saturating_sub(24));
                if explorer_width >= 12 {
                    let split = Layout::default()
                        .direction(Direction::Horizontal)
                        .constraints([
                            Constraint::Length(explorer_width),
                            Constraint::Min(1),
                        ])
                        .split(area);
                    self.draw_file_explorer(frame, split[0]);
                    self.draw_init_screen(frame, split[1]);
                    return;
                }
            }
            self.draw_init_screen(frame, area);
            return;
        }
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(2),
                Constraint::Min(1),
                Constraint::Length(3),
            ])
            .split(area);

        let title_block = Block::default()
            .borders(Borders::BOTTOM)
            .style(Style::default());
        let line_numbers_block = Block::default()
            .borders(Borders::RIGHT)
            .style(Style::default());

        let title = Paragraph::new(Line::from(self.tab_bar_spans())).block(title_block);
        frame.render_widget(title, chunks[0]);

        let explorer_area = if self.explorer.open {
            let explorer_width = (chunks[1].width / 3)
                .clamp(18, 36)
                .min(chunks[1].width.saturating_sub(12));
            if explorer_width >= 12 {
                let split = Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([
                        Constraint::Length(explorer_width),
                        Constraint::Min(1),
                    ])
                    .split(chunks[1]);
                Some((split[0], split[1]))
            } else {
                None
            }
        } else {
            None
        };
        let editor_area = explorer_area.map(|(_, e)| e).unwrap_or(chunks[1]);
        if let Some((exp_area, _)) = explorer_area {
            self.draw_file_explorer(frame, exp_area);
        }
        let text_section = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(5), Constraint::Min(1)])
            .split(editor_area);

        let line_numbers = Paragraph::new(self.get_line_numbers_gutter())
            .block(line_numbers_block)
            .alignment(Alignment::Right);
        let text_content = Paragraph::new(self.get_display_content());
        frame.render_widget(text_content, text_section[1]);
        frame.render_widget(line_numbers, text_section[0]);
        if matches!(self.mode, Mode::Insert | Mode::Normal | Mode::Visual)
            && !self.explorer.open
            && !self.close_tab_confirm
            && self.hover_popup.is_none()
            && !matches!(
                self.code_actions,
                CodeActionUiState::Open(_) | CodeActionUiState::Pending { .. }
            )
        {
            frame.set_cursor_position(Position::new(
                // Draw the cursor at the current position in the input field.
                // This position is can be controlled via the left and right arrow key
                text_section[1].x + self.column_number as u16,
                // Move one line down, from the border to the input line
                text_section[1].y + self.row_number as u16,
            ))
        }
        let footer_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(30),
                Constraint::Percentage(40),
                Constraint::Percentage(30),
            ])
            .split(chunks[2]);

        let mut no_of_hard_lines_passed = 0;
        for render_line in self
            .render_lines
            .iter()
            .skip(self.top_visible_line.pos_into_render_lines)
            .take(self.row_number)
        {
            match render_line.line_type {
                LineType::Independent => {
                    no_of_hard_lines_passed += 1;
                }
                LineType::End => {
                    no_of_hard_lines_passed += 1;
                }
                LineType::Empty => {
                    no_of_hard_lines_passed += 1;
                }
                _ => {}
            }
        }

        let current_navigation_text = vec![
            // The first half of the text
            match self.mode {
                Mode::Normal => Span::styled("Normal Mode", Style::default().fg(Color::Green)),
                Mode::Insert => Span::styled("Insert Mode", Style::default().fg(Color::Yellow)),
                Mode::Exiting => Span::styled("Exiting", Style::default().fg(Color::LightRed)),
                Mode::Visual => Span::styled("Visual mode", Style::default().fg(Color::LightRed)),
            }
            .to_owned(),
            // A white divider bar to separate the two sections
            Span::styled(" | ", Style::default().fg(Color::White)),
            // The final section of the text, with hints on what the user is editing
            Span::styled(
                format!(
                    "column {} row {} index:{}",
                    self.line_column + 1,
                    no_of_hard_lines_passed + self.top_visible_line.hard_line_info.hard_line_no + 1,
                    self.index
                ),
                Style::default().fg(Color::Green),
            ),
        ];
        let logs_footer = self.build_logs_footer();
        let logs_footer = Paragraph::new(logs_footer).block(Block::default().borders(Borders::ALL));
        let mode_footer = Paragraph::new(Line::from(current_navigation_text))
            .block(Block::default().borders(Borders::ALL));
        let current_keys_hint = {
            if self.explorer.open {
                Span::styled(
                    "(j/k) move / (Enter) open / (h/l) collapse/expand / (Space e/Esc) close",
                    Style::default().fg(Color::Cyan),
                )
            } else if self.close_tab_confirm {
                Span::styled(
                    "(y) save & close / (n/q) discard / (Esc) cancel",
                    Style::default().fg(Color::LightRed),
                )
            } else if self.hover_popup.is_some() {
                Span::styled(
                    "(j/k/↑/↓) scroll / (PgUp/PgDn) page / (Esc/q) close",
                    Style::default().fg(Color::Cyan),
                )
            } else if matches!(self.mode, Mode::Normal | Mode::Visual)
                && matches!(self.code_actions, CodeActionUiState::Open(_))
            {
                Span::styled(
                    "(j/k/↑/↓) select / (Enter) apply / (ESC) close",
                    Style::default().fg(Color::Red),
                )
            } else if matches!(self.mode, Mode::Normal | Mode::Visual)
                && matches!(self.code_actions, CodeActionUiState::Pending { .. })
            {
                Span::styled("(ESC) cancel", Style::default().fg(Color::Yellow))
            } else {
                match self.mode {
                    Mode::Normal => match self.pending_operator {
                        Some(PendingOperator::Leader) => Span::styled(
                            "<Space> ... (e) explorer / (l) lsp / (c) close tab",
                            Style::default().fg(Color::Yellow),
                        ),
                        Some(PendingOperator::Goto) => Span::styled(
                            "g ... (d) definition / (t) next tab / (T) previous tab",
                            Style::default().fg(Color::Yellow),
                        ),
                        Some(PendingOperator::LeaderLsp) => Span::styled(
                            "<Space>l ... (a) actions / (f) format",
                            Style::default().fg(Color::Yellow),
                        ),
                        Some(PendingOperator::Delete) => Span::styled(
                            "d ... (d) delete line",
                            Style::default().fg(Color::Yellow),
                        ),
                        Some(PendingOperator::Yank) => {
                            Span::styled("y ... (y) yank line", Style::default().fg(Color::Yellow))
                        }
                        Some(PendingOperator::NextBracket) => Span::styled(
                            "] ... (d) next diagnostic",
                            Style::default().fg(Color::Yellow),
                        ),
                        Some(PendingOperator::PrevBracket) => Span::styled(
                            "[ ... (d) previous diagnostic",
                            Style::default().fg(Color::Yellow),
                        ),
                        None => Span::styled(
                            "(i) insert / (v) visual / (<Space>e) files / (gt) tabs / (C-s) save",
                            Style::default().fg(Color::Red),
                        ),
                    },
                    Mode::Insert => {
                        if matches!(self.completion, CompletionUiState::Open(_)) {
                            Span::styled(
                                "(↑/↓) select / (PgUp/PgDn) docs / (Enter/Tab) accept / (ESC) close",
                                Style::default().fg(Color::Cyan),
                            )
                        } else {
                            Span::styled(
                                "(ESC) normal / (Ctrl+Space) complete",
                                Style::default().fg(Color::Red),
                            )
                        }
                    }
                    Mode::Exiting => Span::styled(
                        "(y) save & quit / (n/q) quit",
                        Style::default().fg(Color::LightRed),
                    ),
                    Mode::Visual => match self.pending_operator {
                        Some(PendingOperator::Leader) => Span::styled(
                            "<Space> ... (e) explorer / (l) lsp / (c) close tab",
                            Style::default().fg(Color::Yellow),
                        ),
                        Some(PendingOperator::Goto) => Span::styled(
                            "g ... (d) definition / (t) next tab / (T) previous tab",
                            Style::default().fg(Color::Yellow),
                        ),
                        Some(PendingOperator::LeaderLsp) => Span::styled(
                            "<Space>l ... (a) actions / (f) format",
                            Style::default().fg(Color::Yellow),
                        ),
                        Some(PendingOperator::Delete) => Span::styled(
                            "d ... (d) delete line",
                            Style::default().fg(Color::Yellow),
                        ),
                        Some(PendingOperator::Yank) => {
                            Span::styled("y ... (y) yank line", Style::default().fg(Color::Yellow))
                        }
                        Some(PendingOperator::NextBracket) => Span::styled(
                            "] ... (d) next diagnostic",
                            Style::default().fg(Color::Yellow),
                        ),
                        Some(PendingOperator::PrevBracket) => Span::styled(
                            "[ ... (d) previous diagnostic",
                            Style::default().fg(Color::Yellow),
                        ),
                        None => Span::styled(
                            "(d) delete / (y) yank / (c) change / (<Space>l) lsp / (ESC) normal",
                            Style::default().fg(Color::Red),
                        ),
                    },
                }
            }
        };

        let key_notes_footer = Paragraph::new(Line::from(current_keys_hint))
            .block(Block::default().borders(Borders::ALL));

        frame.render_widget(mode_footer, footer_chunks[0]);
        frame.render_widget(logs_footer, footer_chunks[1]);
        frame.render_widget(key_notes_footer, footer_chunks[2]);

        if let Mode::Exiting = self.mode {
            let lines = vec![
                Line::from(""),
                Line::from(Span::styled(
                    "Save changes before exiting?",
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        "(y)",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        " Save & quit   ",
                        Style::default().fg(Color::Rgb(218, 224, 235)),
                    ),
                    Span::styled(
                        "(n/q)",
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        " Discard & quit",
                        Style::default().fg(Color::Rgb(218, 224, 235)),
                    ),
                ]),
            ];
            let popup_width = 44u16.min(area.width);
            let popup_height = 6u16.min(area.height);
            let x = area.x + (area.width.saturating_sub(popup_width)) / 2;
            let y = area.y + (area.height.saturating_sub(popup_height)) / 2;
            let exit_pop_up_area = Rect::new(x, y, popup_width, popup_height);
            let popup_block = Block::default()
                .title(Span::styled(
                    " Exit ",
                    Style::default()
                        .fg(Color::LightRed)
                        .add_modifier(Modifier::BOLD),
                ))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::LightRed))
                .style(Style::default().bg(Color::Rgb(24, 28, 36)));

            let exit_paragraph = Paragraph::new(lines)
                .alignment(Alignment::Center)
                .block(popup_block)
                .wrap(Wrap { trim: false });
            frame.render_widget(Clear, exit_pop_up_area);
            frame.render_widget(exit_paragraph, exit_pop_up_area);
        }

        if self.close_tab_confirm {
            let lines = vec![
                Line::from(""),
                Line::from(Span::styled(
                    "Save changes before closing this tab?",
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        "(y)",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        " Save & close   ",
                        Style::default().fg(Color::Rgb(218, 224, 235)),
                    ),
                    Span::styled(
                        "(n/q)",
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        " Discard & close",
                        Style::default().fg(Color::Rgb(218, 224, 235)),
                    ),
                ]),
            ];
            let popup_width = 48u16.min(area.width);
            let popup_height = 6u16.min(area.height);
            let x = area.x + (area.width.saturating_sub(popup_width)) / 2;
            let y = area.y + (area.height.saturating_sub(popup_height)) / 2;
            let popup_area = Rect::new(x, y, popup_width, popup_height);
            let popup_block = Block::default()
                .title(Span::styled(
                    " Close Tab ",
                    Style::default()
                        .fg(Color::LightRed)
                        .add_modifier(Modifier::BOLD),
                ))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::LightRed))
                .style(Style::default().bg(Color::Rgb(24, 28, 36)));
            let paragraph = Paragraph::new(lines)
                .alignment(Alignment::Center)
                .block(popup_block)
                .wrap(Wrap { trim: false });
            frame.render_widget(Clear, popup_area);
            frame.render_widget(paragraph, popup_area);
        }

        if matches!(self.mode, Mode::Insert)
            && !self.explorer.open
            && let CompletionUiState::Open(ref completion) = self.completion
        {
            self.draw_completion_popup(frame, area, text_section[1], completion);
        }

        if matches!(self.mode, Mode::Normal | Mode::Visual) {
            match self.code_actions {
                CodeActionUiState::Open(ref state) => {
                    self.draw_code_actions_popup(frame, area, state);
                }
                CodeActionUiState::Pending { resolving, .. } => {
                    self.draw_code_actions_loading_popup(frame, area, resolving);
                }
                _ => {}
            }
        }
        if let Some(ref popup) = self.hover_popup {
            self.draw_hover_popup(frame, area, popup);
        }
        if let Some(ref request) = self.show_message_request {
            self.draw_show_message_popup(frame, area, request);
        }
    }
    pub(super) fn draw_hover_popup(
        &self,
        frame: &mut Frame,
        area: Rect,
        popup: &HoverPopupState,
    ) {
        let doc_lines = Self::format_doc_lines(&popup.documentation);
        let max_content_w = doc_lines
            .iter()
            .map(|line| line.width())
            .max()
            .unwrap_or(28)
            .clamp(28, 76) as u16;
        let popup_width = (max_content_w + 4).min(area.width);
        let body_height = (doc_lines.len() as u16).clamp(1, 14);
        let popup_height = (body_height + 2).min(area.height);
        let x = area.x + (area.width.saturating_sub(popup_width)) / 2;
        let y = area.y + (area.height.saturating_sub(popup_height)) / 2;
        let popup_rect = Rect::new(x, y, popup_width, popup_height);
        let paragraph = Paragraph::new(doc_lines)
            .wrap(Wrap { trim: false })
            .scroll((popup.scroll, 0))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Cyan))
                    .title(Span::styled(
                        " Documentation ",
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ))
                    .style(Style::default().bg(Color::Rgb(24, 28, 36))),
            );
        frame.render_widget(Clear, popup_rect);
        frame.render_widget(paragraph, popup_rect);
    }
    pub(super) fn tab_bar_spans(&self) -> Vec<Span<'static>> {
        let mut spans = Vec::new();
        for (idx, doc) in self.documents.iter().enumerate() {
            if idx > 0 {
                spans.push(Span::styled(
                    "│",
                    Style::default().fg(Color::Rgb(70, 80, 100)),
                ));
            }
            let name = if doc.file_path.is_empty() {
                "[No Name]".to_string()
            } else {
                Path::new(&doc.file_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| doc.file_path.clone())
            };
            let dirty_mark = if doc.dirty { " [+]" } else { "" };
            let label = format!(" {name}{dirty_mark} ");
            let style = if idx == self.active_document {
                Style::default()
                    .bg(Color::Rgb(42, 68, 112))
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Rgb(170, 180, 198))
            };
            spans.push(Span::styled(label, style));
        }
        spans
    }
    pub(super) fn completion_kind_badge(kind: Option<CompletionItemKind>) -> (&'static str, Color) {
        match kind {
            Some(CompletionItemKind::Function) => ("fn ", Color::Blue),
            Some(CompletionItemKind::Method) => ("mth", Color::Cyan),
            Some(CompletionItemKind::Constructor) => ("new", Color::LightCyan),
            Some(CompletionItemKind::Field) => ("fld", Color::Magenta),
            Some(CompletionItemKind::Property) => ("prp", Color::Magenta),
            Some(CompletionItemKind::EnumMember) => ("mem", Color::LightMagenta),
            Some(CompletionItemKind::Variable) => ("var", Color::Green),
            Some(CompletionItemKind::Constant) => ("cst", Color::LightGreen),
            Some(CompletionItemKind::Value) => ("val", Color::Green),
            Some(CompletionItemKind::Struct) => ("str", Color::Yellow),
            Some(CompletionItemKind::Class) => ("cls", Color::Yellow),
            Some(CompletionItemKind::Interface) => ("trt", Color::LightYellow),
            Some(CompletionItemKind::Enum) => ("enm", Color::Yellow),
            Some(CompletionItemKind::TypeParameter) => ("typ", Color::LightYellow),
            Some(CompletionItemKind::Module) => ("mod", Color::LightBlue),
            Some(CompletionItemKind::File) => ("fil", Color::LightBlue),
            Some(CompletionItemKind::Folder) => ("dir", Color::LightBlue),
            Some(CompletionItemKind::Keyword) => ("kw ", Color::LightRed),
            Some(CompletionItemKind::Operator) => ("op ", Color::LightRed),
            Some(CompletionItemKind::Snippet) => ("snp", Color::LightCyan),
            Some(CompletionItemKind::Unit) => ("unt", Color::Gray),
            Some(CompletionItemKind::Color) => ("clr", Color::LightMagenta),
            Some(CompletionItemKind::Reference) => ("ref", Color::Gray),
            Some(CompletionItemKind::Event) => ("evt", Color::LightYellow),
            Some(CompletionItemKind::Text) => ("txt", Color::Gray),
            Some(CompletionItemKind::Custom(_)) | None => (" · ", Color::DarkGray),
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
    pub(super) fn format_inline_markdown_spans(
        line: &str,
        base_style: Style,
    ) -> Vec<Span<'static>> {
        let mut spans = Vec::new();
        let mut rest = line;
        let code_style = base_style
            .fg(Color::Rgb(160, 210, 255))
            .bg(Color::Rgb(34, 42, 56));
        while let Some(start) = rest.find('`') {
            if start > 0 {
                spans.push(Span::styled(rest[..start].to_string(), base_style));
            }
            let after_start = &rest[start + 1..];
            if let Some(end) = after_start.find('`') {
                if end > 0 {
                    spans.push(Span::styled(after_start[..end].to_string(), code_style));
                }
                rest = &after_start[end + 1..];
            } else {
                spans.push(Span::styled(rest[start..].to_string(), base_style));
                return spans;
            }
        }
        if !rest.is_empty() {
            spans.push(Span::styled(rest.to_string(), base_style));
        }
        spans
    }
    pub(super) fn formatted_doc_lines_cached(&self, doc: &Documentation) -> Rc<Vec<Line<'static>>> {
        let (raw, is_markdown) = match doc {
            Documentation::String(s) => (s.as_str(), false),
            Documentation::MarkupContent(mc) => (
                mc.value.as_str(),
                mc.kind == gen_lsp_types::MarkupKind::Markdown,
            ),
        };
        {
            let cache = self.doc_lines_cache.borrow();
            if let Some(cached) = cache.as_ref()
                && cached.raw == raw
                && cached.is_markdown == is_markdown
            {
                return Rc::clone(&cached.lines);
            }
        }
        let lines = Rc::new(Self::format_doc_lines(doc));
        *self.doc_lines_cache.borrow_mut() = Some(DocLinesCache {
            raw: raw.to_string(),
            is_markdown,
            lines: Rc::clone(&lines),
        });
        lines
    }
    pub(super) fn format_doc_lines(doc: &Documentation) -> Vec<Line<'static>> {
        let (raw, is_markdown) = match doc {
            Documentation::String(s) => (s.as_str(), false),
            Documentation::MarkupContent(mc) => (
                mc.value.as_str(),
                mc.kind == gen_lsp_types::MarkupKind::Markdown,
            ),
        };
        let mut lines = Vec::new();
        let mut in_code_block = false;
        let text_style = Style::default().fg(Color::Rgb(218, 224, 235));
        let code_line_style = Style::default().fg(Color::Rgb(155, 208, 255));
        let heading_style = Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD);

        for raw_line in raw.lines() {
            if is_markdown && raw_line.trim_start().starts_with("```") {
                in_code_block = !in_code_block;
                continue;
            }
            if in_code_block {
                lines.push(Line::from(Span::styled(
                    raw_line.to_string(),
                    code_line_style,
                )));
                continue;
            }
            if is_markdown && let Some(stripped) = raw_line.trim_start().strip_prefix('#') {
                let heading = stripped.trim_start_matches('#').trim_start();
                lines.push(Line::from(Span::styled(heading.to_string(), heading_style)));
                continue;
            }
            if is_markdown {
                let spans = Self::format_inline_markdown_spans(raw_line, text_style);
                lines.push(Line::from(spans));
            } else {
                lines.push(Line::from(Span::styled(raw_line.to_string(), text_style)));
            }
        }
        lines
    }
    pub(super) fn completion_item_inner_width(item: &CompletionItem) -> usize {
        let label_detail_w = item
            .label_details
            .as_ref()
            .and_then(|ld| ld.detail.as_deref())
            .map(|d| d.width())
            .unwrap_or(0);
        let detail_w = Self::completion_inline_detail(item)
            .map(|d| d.width().min(28) + 2)
            .unwrap_or(0);
        // 1 left pad + 3 badge + 1 space + label + label_details + detail + 1 right pad
        1 + 3 + 1 + item.label.width() + label_detail_w + detail_w + 1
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
    pub(super) fn draw_completion_popup(
        &self,
        frame: &mut Frame,
        area: Rect,
        text_area: Rect,
        completion: &CompletionState,
    ) {
        if completion.filtered_indices.is_empty() {
            return;
        }
        const MAX_VISIBLE: usize = 10;
        let surface_bg = Color::Rgb(24, 28, 36);
        let selected_bg = Color::Rgb(42, 68, 112);
        let border_color = Color::Rgb(86, 126, 184);
        let prefix = self.identifier_prefix_at_cursor();
        let prefix_lower: String = prefix.chars().flat_map(|c| c.to_lowercase()).collect();

        let visible_count = completion.filtered_indices.len().min(MAX_VISIBLE);
        let popup_height = (visible_count as u16 + 2).min(area.height);

        let max_inner_width = self.completion_popup_inner_width.unwrap_or_else(|| {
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

        let cursor_x = text_area.x + self.column_number as u16;
        let cursor_y = text_area.y + self.row_number as u16;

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
                    Color::White
                } else {
                    Color::Rgb(220, 226, 236)
                };
                let mut label_style = Style::default().bg(row_bg).fg(base_fg);
                if deprecated {
                    base_fg = Color::DarkGray;
                    label_style = Style::default()
                        .bg(row_bg)
                        .fg(base_fg)
                        .add_modifier(Modifier::CROSSED_OUT);
                } else if is_selected {
                    label_style = label_style.add_modifier(Modifier::BOLD);
                }

                let mut spans = vec![
                    Span::styled(" ", Style::default().bg(row_bg)),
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
                        Color::Yellow
                    } else {
                        Color::Cyan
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
                used_width += item.label.width();

                if let Some(ref ld) = item.label_details
                    && let Some(ref ld_detail) = ld.detail
                    && !ld_detail.is_empty()
                {
                    let muted = Style::default().bg(row_bg).fg(if is_selected {
                        Color::Rgb(200, 212, 232)
                    } else {
                        Color::Rgb(128, 138, 156)
                    });
                    spans.push(Span::styled(ld_detail.as_str(), muted));
                    used_width += ld_detail.width();
                }

                if let Some(detail) = Self::completion_inline_detail(item) {
                    let max_detail_w = inner_width.saturating_sub(used_width + 3).min(28);
                    if max_detail_w >= 4 {
                        let (shown, shown_w) = detail.unicode_truncate(max_detail_w);
                        let pad = inner_width.saturating_sub(used_width + shown_w + 1).max(1);
                        let detail_fg = if is_selected {
                            Color::Rgb(190, 206, 230)
                        } else {
                            Color::Rgb(118, 128, 146)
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
                .border_style(Style::default().fg(border_color))
                .title(Span::styled(
                    title,
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ))
                .style(Style::default().bg(surface_bg)),
        );
        frame.render_widget(Clear, popup_rect);
        frame.render_widget(list, popup_rect);

        self.draw_completion_doc_pane(frame, area, popup_rect, completion);
    }
    pub(super) fn draw_completion_doc_pane(
        &self,
        frame: &mut Frame,
        area: Rect,
        popup_rect: Rect,
        completion: &CompletionState,
    ) {
        let Some(&item_idx) = completion.filtered_indices.get(completion.selected) else {
            return;
        };
        let Some(item) = completion.all_items.get(item_idx) else {
            return;
        };
        let is_resolving = completion.pending_resolve_idx == Some(item_idx);
        let show_loading = is_resolving
            && self
                .completion_resolve_started_at
                .is_some_and(|started| started.elapsed() >= DOC_LOADING_DELAY);
        if item.documentation.is_none() && item.detail.is_none() && !show_loading {
            return;
        }

        let surface_bg = Color::Rgb(24, 28, 36);
        let border_color = Color::Rgb(86, 126, 184);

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

        let inner_width = doc_rect.width.saturating_sub(2) as usize;
        let (badge, badge_color) = Self::completion_kind_badge(item.kind);
        let mut lines: Vec<Line<'static>> = Vec::new();

        // Header line with badge + label
        lines.push(Line::from(vec![
            Span::styled(
                badge,
                Style::default()
                    .fg(badge_color)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(
                item.label.clone(),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));

        // Signature / detail line
        if let Some(ref detail) = item.detail
            && !detail.is_empty()
        {
            lines.push(Line::from(Span::styled(
                detail.clone(),
                Style::default().fg(Color::Rgb(155, 208, 255)),
            )));
        }

        // Divider + body
        if let Some(ref doc) = item.documentation {
            if inner_width > 0 {
                lines.push(Line::from(Span::styled(
                    "─".repeat(inner_width),
                    Style::default().fg(Color::Rgb(60, 72, 92)),
                )));
            }
            let doc_lines = self.formatted_doc_lines_cached(doc);
            lines.extend(doc_lines.iter().cloned());
        } else if show_loading {
            if inner_width > 0 {
                lines.push(Line::from(Span::styled(
                    "─".repeat(inner_width),
                    Style::default().fg(Color::Rgb(60, 72, 92)),
                )));
            }
            lines.push(Line::from(Span::styled(
                "Loading documentation...",
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            )));
        }

        let paragraph = Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((completion.doc_scroll, 0))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(border_color))
                    .title(Span::styled(
                        " Docs ",
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ))
                    .style(Style::default().bg(surface_bg)),
            );
        frame.render_widget(Clear, doc_rect);
        frame.render_widget(paragraph, doc_rect);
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
        let max_w = std::iter::once(request.message.width())
            .chain(std::iter::once(hint.width()))
            .chain(
                request
                    .actions
                    .iter()
                    .skip(request.selected.saturating_sub(MAX_VISIBLE - 1))
                    .take(visible_count)
                    .map(|action| action.title.width() + 2),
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
            Line::from(Self::sanitize_single_line(&request.message)),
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
                    .bg(Color::Rgb(42, 68, 112))
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            lines.push(Line::from(Span::styled(
                format!("{} {}", idx + 1, action.title),
                style,
            )));
        }
        lines.push(Line::from(Span::styled(
            hint,
            Style::default().fg(Color::DarkGray),
        )));
        let widget = Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Cyan))
                    .title(" LSP Message ")
                    .style(Style::default().bg(Color::Rgb(24, 28, 36))),
            )
            .wrap(Wrap { trim: false });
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
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ))];
        if let Some(item) = self.lsp_progress.first() {
            lines.push(Line::from(Span::styled(
                Self::format_progress_item(item),
                Style::default().fg(Color::DarkGray),
            )));
        }
        lines.push(Line::from(Span::styled(
            "Press Esc to cancel",
            Style::default().fg(Color::DarkGray),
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

        let widget = Paragraph::new(lines).alignment(Alignment::Center).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan))
                .title(" Code Actions ")
                .style(Style::default().bg(Color::Rgb(24, 28, 36))),
        );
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
                    .map(|k| k.width() + 3)
                    .unwrap_or(0);
                let title_w = Self::code_action_title(action).width();
                let pref_w = if Self::is_code_action_preferred(action) {
                    2
                } else {
                    0
                };
                let disabled_w = Self::code_action_disabled_reason(action)
                    .map(|r| r.width() + 13)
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
                if let Some(kind) = Self::code_action_kind_label(action) {
                    let kind_color = if is_selected {
                        Color::Cyan
                    } else if kind.starts_with("quickfix") {
                        Color::Yellow
                    } else if kind.starts_with("refactor") {
                        Color::Magenta
                    } else {
                        Color::Cyan
                    };
                    spans.push(Span::styled(
                        format!("[{kind}] "),
                        Style::default().fg(kind_color),
                    ));
                }
                let title_style = if disabled.is_some() {
                    Style::default().fg(Color::DarkGray)
                } else {
                    Style::default()
                };
                spans.push(Span::styled(Self::code_action_title(action), title_style));
                if Self::is_code_action_preferred(action) {
                    spans.push(Span::styled(" *", Style::default().fg(Color::Green)));
                }
                if let Some(reason) = disabled {
                    spans.push(Span::styled(
                        format!(" (disabled: {reason})"),
                        Style::default().fg(Color::DarkGray),
                    ));
                }
                let row_style = if is_selected {
                    Style::default()
                        .bg(Color::Rgb(42, 68, 112))
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                ListItem::new(Line::from(spans)).style(row_style)
            })
            .collect();

        let title = format!("Code Actions ({})", state.actions.len());
        let list = List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .style(Style::default().bg(Color::Rgb(24, 28, 36))),
        );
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
        let line_u32 = line_no as u32;
        let first_candidate = self.first_diagnostic_candidate(line_u32);
        self.diagnostics[first_candidate..]
            .iter()
            .take_while(|d| d.range.start.line <= line_u32)
            .filter(|d| d.range.end.line >= line_u32)
            .map(|d| d.severity.unwrap_or(DiagnosticSeverity::Error))
            .min_by_key(|sev| Self::diagnostic_severity_rank(Some(*sev)))
    }
    pub(super) fn diagnostic_at_cursor_or_line(&self) -> Option<&Diagnostic> {
        let cursor_pos = self.byte_offset_to_lsp_position(self.index);
        let first_candidate = self.first_diagnostic_candidate(cursor_pos.line);
        self.diagnostics[first_candidate..]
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
        let mut errors = 0;
        let mut warnings = 0;
        for d in &self.diagnostics {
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
        let tree_len = self.piece_tree.get_tree_len();
        let start_line = self.byte_offset_to_lsp_position(visible_start).line;
        let end_line = self
            .byte_offset_to_lsp_position(visible_end.min(tree_len))
            .line;
        let first_candidate = self.first_diagnostic_candidate(start_line);
        let mut ranges = Vec::new();
        for d in self.diagnostics[first_candidate..]
            .iter()
            .take_while(|d| d.range.start.line <= end_line)
            .filter(|d| d.range.end.line >= start_line)
        {
            let start = self.lsp_position_to_byte_offset(d.range.start);
            let mut end = self.lsp_position_to_byte_offset(d.range.end);
            if end <= start {
                let rest = self.piece_tree.get_bytes_starting_at(start);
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
        self.lsp_status_message.is_none()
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
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ));
            }
            if warnings > 0 {
                if !spans.is_empty() {
                    spans.push(Span::raw(" "));
                }
                spans.push(Span::styled(
                    format!("W:{warnings}"),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ));
            }
        }

        if let Some((ref msg, severity)) = self.lsp_status_message {
            if !spans.is_empty() {
                spans.push(Span::raw(" | "));
            }
            let color = match severity {
                MessageType::Error => Color::Red,
                MessageType::Warning => Color::Yellow,
                MessageType::Info | MessageType::Log | MessageType::Custom(_) => Color::Green,
                MessageType::Debug => Color::Blue,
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
            let color = Self::diagnostic_color(diag.severity.unwrap_or(DiagnosticSeverity::Error));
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
                Style::default().fg(Color::Cyan),
            ));
            return Line::from(spans);
        }

        if let Some(ref server_info) = self.server_info {
            if !spans.is_empty() {
                spans.push(Span::raw(" | "));
            }
            spans.push(Span::styled(
                &server_info.name,
                Style::default().fg(Color::Green),
            ));
        }

        if let Some(log) = self.server_logs.back() {
            if !spans.is_empty() {
                spans.push(Span::raw(" | "));
            }
            let color = match log.severity {
                MessageType::Error => Color::Red,
                MessageType::Warning => Color::Yellow,
                MessageType::Info | MessageType::Log | MessageType::Custom(_) => Color::Green,
                MessageType::Debug => Color::Blue,
            };
            let single_line_log = Self::sanitize_single_line(&log.message);
            spans.push(Span::styled(single_line_log, Style::default().fg(color)));
        } else if spans.is_empty() && language_id_for_path(&self.file_path).is_some() {
            spans.push(Span::styled(
                "LSP starting...",
                Style::default().fg(Color::Yellow),
            ));
        }

        Line::from(spans)
    }
    pub(super) fn get_line_numbers_gutter(&self) -> Vec<Line<'_>> {
        let mut line_number_display = self.top_visible_line.hard_line_info.hard_line_no + 1;
        let mut gutter = Vec::with_capacity(self.window_height);

        for line in self
            .render_lines
            .iter()
            .skip(self.top_visible_line.pos_into_render_lines)
            .take(self.window_height)
        {
            let line_style = self
                .line_diagnostic_severity(line_number_display - 1)
                .map(|sev| {
                    Style::default()
                        .fg(Self::diagnostic_color(sev))
                        .add_modifier(Modifier::BOLD)
                });

            match line.line_type {
                LineType::Independent | LineType::Empty => {
                    let num_str = line_number_display.to_string();
                    gutter.push(match line_style {
                        Some(style) => Line::from(Span::styled(num_str, style)),
                        None => Line::from(num_str),
                    });
                    line_number_display += 1;
                }
                LineType::Start => {
                    let num_str = line_number_display.to_string();
                    gutter.push(match line_style {
                        Some(style) => Line::from(Span::styled(num_str, style)),
                        None => Line::from(num_str),
                    });
                }
                LineType::Between => {
                    gutter.push(Line::from(" "));
                }
                LineType::End => {
                    line_number_display += 1;
                    gutter.push(Line::from(" "));
                }
            }
        }
        gutter
    }
    fn compute_highlight_ranges(&self, query_range: Range<usize>) -> Vec<(Style, Range<usize>)> {
        let (Some(highlights_query), Some(syntax_tree), Some(highlight_styles)) = (
            self.highlights_query.as_ref(),
            self.syntax_tree.as_ref(),
            self.highlight_styles.as_ref(),
        ) else {
            return Vec::new();
        };
        let mut query_cursor = tree_sitter::QueryCursor::new();
        query_cursor.set_byte_range(query_range);
        let mut binding = |node: TSNode<'_>| -> CursorTextIter {
            let range_of_node = node.byte_range();
            CursorTextIter {
                piece_tree: &self.piece_tree,
                current_pos: range_of_node.start,
                end: range_of_node.end,
            }
        };
        let mut captures =
            query_cursor.captures(highlights_query, syntax_tree.root_node(), &mut binding);
        let mut styles_and_ranges =
            Vec::with_capacity((self.window_height * self.window_width) / 5);

        while let Some((mat, capture_index)) = captures.next() {
            let capture = mat.captures()[*capture_index];
            let highlight_style = highlight_styles
                .get(capture.index as usize)
                .copied()
                .unwrap_or(DEFAULT_STYLE);
            let byte_range = capture.node.byte_range();
            styles_and_ranges.push((highlight_style, byte_range));
        }
        styles_and_ranges.sort_by(|a, b| {
            a.1.start
                .cmp(&b.1.start)
                .then_with(|| b.1.end.cmp(&a.1.end))
        });
        styles_and_ranges
    }
    pub(super) fn get_display_content(&self) -> Vec<Line<'_>> {
        let mut curr_idx = self.visible_start_byte();
        let highlights_available = self.highlights_query.is_some()
            && self.syntax_tree.is_some()
            && self.highlight_styles.is_some();
        if highlights_available {
            let query_range = self.get_query_range(curr_idx);
            let cache_matches = {
                let cache = self.highlight_cache.borrow();
                cache.generation == self.highlight_generation
                    && cache.start == query_range.start
                    && cache.end == query_range.end
            };
            if !cache_matches {
                let ranges = self.compute_highlight_ranges(query_range.clone());
                *self.highlight_cache.borrow_mut() = HighlightCache {
                    generation: self.highlight_generation,
                    start: query_range.start,
                    end: query_range.end,
                    ranges,
                };
            }
        }
        let highlight_cache = self.highlight_cache.borrow();
        let styles_and_ranges: &[(Style, Range<usize>)] = if highlights_available {
            &highlight_cache.ranges
        } else {
            &[]
        };
        let visible_end = self.buffer_start_index + self.buffer.len();
        let diag_ranges = self.visible_diagnostic_ranges(curr_idx, visible_end);
        let mut visible_lines = Vec::with_capacity(self.render_lines.len());
        let mut i = 0;
        let mut active_styles: Vec<(Style, usize)> = Vec::new();
        for line in self
            .render_lines
            .iter()
            .skip(self.top_visible_line.pos_into_render_lines)
            .take(self.window_height)
        {
            match line.line_type {
                LineType::Empty => {
                    visible_lines.push(Line::from(""));
                }
                _ => {
                    let line_end = line.start_in_buffer + line.length;
                    let display_len =
                        if matches!(line.line_type, LineType::Independent | LineType::End) {
                            let raw = &self.buffer[line.start_in_buffer..line_end];
                            let ending_len = if raw.ends_with("\r\n") {
                                2
                            } else if raw.ends_with('\n') {
                                1
                            } else {
                                0
                            };
                            line.length - ending_len
                        } else {
                            line.length
                        };
                    if self.wrap {
                        let highlighted_line = self.get_syntax_highlighted_render_line(
                            &mut i,
                            &mut active_styles,
                            styles_and_ranges,
                            &diag_ranges,
                            curr_idx,
                            curr_idx + display_len,
                        );
                        visible_lines.push(highlighted_line);
                        curr_idx += line.length;
                        continue;
                    }
                    let display_end = line.start_in_buffer + display_len;
                    if line.width <= self.start_of_line {
                        visible_lines.push(Line::from(""));
                        curr_idx += line.length;
                        continue;
                    }
                    let suffix_width = line.width - self.start_of_line;
                    let (suffix, _) = self.buffer[line.start_in_buffer..display_end]
                        .unicode_truncate_start(suffix_width);
                    let prefix_difference = display_len - suffix.len();

                    let (final_trim, _) = suffix.unicode_truncate(self.window_width);
                    let highlighted_line = self.get_syntax_highlighted_render_line(
                        &mut i,
                        &mut active_styles,
                        styles_and_ranges,
                        &diag_ranges,
                        curr_idx + prefix_difference,
                        curr_idx + prefix_difference + final_trim.len(),
                    );
                    visible_lines.push(highlighted_line);
                    curr_idx += line.length;
                }
            }
        }
        visible_lines
    }
    pub(super) fn get_visual_highlighted_spans(
        &self,
        style: Option<&Style>,
        diag_color: Option<Color>,
        text_range: Range<usize>,
    ) -> Vec<Span<'_>> {
        fn make_span<'a>(
            slice: &'a str,
            style: Option<&Style>,
            bg: Option<Color>,
            diag_color: Option<Color>,
        ) -> Span<'a> {
            let mut s = style.copied().unwrap_or_default();
            if let Some(c) = bg {
                s = s.bg(c);
            }
            if let Some(dc) = diag_color {
                s = s.add_modifier(Modifier::UNDERLINED).underline_color(dc);
            }
            if style.is_none() && bg.is_none() && diag_color.is_none() {
                Span::from(slice)
            } else {
                Span::styled(slice, s)
            }
        }

        if let Some(visual_range) = self.local_visual_range()
            && let Some(overlap) = get_overlap(&text_range, &visual_range)
        {
            let highlight_color = Color::Rgb(38, 79, 120);
            let mut spans = Vec::with_capacity(3);
            if text_range.start < overlap.start {
                spans.push(make_span(
                    &self.buffer[text_range.start..overlap.start],
                    style,
                    None,
                    diag_color,
                ));
            }
            spans.push(make_span(
                &self.buffer[overlap.clone()],
                style,
                Some(highlight_color),
                diag_color,
            ));
            if overlap.end < text_range.end {
                spans.push(make_span(
                    &self.buffer[overlap.end..text_range.end],
                    style,
                    None,
                    diag_color,
                ));
            }
            spans
        } else {
            vec![make_span(&self.buffer[text_range], style, None, diag_color)]
        }
    }
    pub(super) fn get_syntax_highlighted_render_line<'a>(
        &'a self,
        i: &mut usize,
        active_styles: &mut Vec<(Style, usize)>,
        styles_and_ranges: &[(Style, Range<usize>)],
        diag_ranges: &[(DiagnosticSeverity, Range<usize>)],
        start_curr_idx: usize,
        end_idx: usize,
    ) -> Line<'a> {
        let mut curr_idx = start_curr_idx;
        let mut spans: Vec<Span<'_>> = Vec::with_capacity(10);

        while curr_idx < end_idx {
            active_styles.retain(|&(_, end)| end > curr_idx);

            while *i < styles_and_ranges.len() && styles_and_ranges[*i].1.start <= curr_idx {
                let (style, ref range) = styles_and_ranges[*i];
                if range.end > curr_idx {
                    active_styles.push((style, range.end));
                }
                *i += 1;
            }

            let mut next_stop = end_idx;
            if let Some(&(_, min_end)) = active_styles.iter().min_by_key(|&&(_, end)| end) {
                next_stop = min(next_stop, min_end);
            }
            if *i < styles_and_ranges.len() {
                next_stop = min(next_stop, styles_and_ranges[*i].1.start);
            }
            for (_, dr) in diag_ranges {
                if dr.start > curr_idx && dr.start < next_stop {
                    next_stop = dr.start;
                }
                if dr.end > curr_idx && dr.end < next_stop {
                    next_stop = dr.end;
                }
            }

            let diag_color = diag_ranges
                .iter()
                .filter(|(_, dr)| dr.start <= curr_idx && dr.end > curr_idx)
                .map(|(sev, _)| *sev)
                .min_by_key(|sev| Self::diagnostic_severity_rank(Some(*sev)))
                .map(Self::diagnostic_color);

            let local_start = curr_idx - self.buffer_start_index;
            let local_end = next_stop - self.buffer_start_index;
            let visual_highlighted_spans = self.get_visual_highlighted_spans(
                active_styles.last().map(|a| &a.0),
                diag_color,
                local_start..local_end,
            );
            spans.extend(visual_highlighted_spans);
            curr_idx = next_stop;
        }

        Line::from(spans)
    }
}
