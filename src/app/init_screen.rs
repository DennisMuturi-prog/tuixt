use std::{io, path::Path};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};
use unicode_width::UnicodeWidthStr;

use super::*;

const INIT_COMMANDS: [(&str, &str); 3] = [
    ("New file", "Create a new file and open it in a tab"),
    ("Open file", "Open an existing file in a tab"),
    ("Quit", "Exit tuixt"),
];

impl App {
    fn submit_init_input(&mut self, mode: InitInputMode, value: &str) {
        let value = value.trim();
        if value.is_empty() {
            self.init_screen.error = Some("Please enter a file path".to_string());
            return;
        }
        match mode {
            InitInputMode::NewFile => {
                if Path::new(value).exists() {
                    self.init_screen.error =
                        Some("Path already exists — use Open file instead".to_string());
                    return;
                }
                match self.open_file_in_tab(value, true) {
                    Ok(()) => {
                        self.init_screen = InitScreenState::default();
                    }
                    Err(err) => {
                        self.init_screen.error = Some(format!("Could not create file: {err}"));
                    }
                }
            }
            InitInputMode::OpenFile => match self.open_file_in_tab(value, false) {
                Ok(()) => {
                    self.init_screen = InitScreenState::default();
                }
                Err(err) => {
                    self.init_screen.error = Some(format!("Could not open file: {err}"));
                }
            },
        }
    }

    pub(super) fn handle_init_screen_key(&mut self, key: KeyEvent) -> io::Result<()> {
        if let Some(mode) = self.init_screen.input_mode {
            match key.code {
                KeyCode::Esc => {
                    self.init_screen.input_mode = None;
                    self.init_screen.input.clear();
                    self.init_screen.error = None;
                }
                KeyCode::Enter => {
                    let value = self.init_screen.input.clone();
                    self.submit_init_input(mode, &value);
                }
                KeyCode::Backspace => {
                    self.init_screen.input.pop();
                    self.init_screen.error = None;
                }
                KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                    self.init_screen.input.clear();
                    self.init_screen.error = None;
                }
                KeyCode::Char(c)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    self.init_screen.input.push(c);
                    self.init_screen.error = None;
                }
                _ => {}
            }
            return Ok(());
        }

        if self.init_screen.pending_leader {
            self.init_screen.pending_leader = false;
            if matches!(key.code, KeyCode::Char('e') | KeyCode::Char('E')) {
                self.open_file_explorer();
            }
            return Ok(());
        }

        match key.code {
            KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                self.exit = true;
            }
            KeyCode::Char(' ')
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.init_screen.pending_leader = true;
            }
            KeyCode::Char('q') | KeyCode::Esc => {
                self.exit = true;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.init_screen.selected = (self.init_screen.selected + 1) % INIT_COMMANDS.len();
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.init_screen.selected =
                    (self.init_screen.selected + INIT_COMMANDS.len() - 1) % INIT_COMMANDS.len();
            }
            KeyCode::Char('n') => {
                self.init_screen.input_mode = Some(InitInputMode::NewFile);
                self.init_screen.input.clear();
                self.init_screen.error = None;
            }
            KeyCode::Char('o') => {
                self.init_screen.input_mode = Some(InitInputMode::OpenFile);
                self.init_screen.input.clear();
                self.init_screen.error = None;
            }
            KeyCode::Enter => match self.init_screen.selected {
                0 => {
                    self.init_screen.input_mode = Some(InitInputMode::NewFile);
                    self.init_screen.input.clear();
                    self.init_screen.error = None;
                }
                1 => {
                    self.init_screen.input_mode = Some(InitInputMode::OpenFile);
                    self.init_screen.input.clear();
                    self.init_screen.error = None;
                }
                _ => {
                    self.exit = true;
                }
            },
            _ => {}
        }
        Ok(())
    }

    pub(super) fn draw_init_screen(&self, frame: &mut Frame, area: Rect) {
        frame.render_widget(
            Block::default().style(Style::default().bg(theme::BG_DEEP)),
            area,
        );

        if let Some(mode) = self.init_screen.input_mode {
            self.draw_init_input(frame, area, mode);
            return;
        }

        let panel_width = 74u16.min(area.width.saturating_sub(4)).max(10);
        let panel_height = 18u16.min(area.height.saturating_sub(2)).max(8);
        let x = area.x + area.width.saturating_sub(panel_width) / 2;
        let y = area.y + area.height.saturating_sub(panel_height) / 2;
        let panel_rect = Rect::new(x, y, panel_width, panel_height);
        let bg = theme::OVERLAY;

        // Soft drop shadow for depth.
        Self::popup_shadow(frame, panel_rect);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme::BORDER_FOCUS))
            .style(Style::default().bg(bg));
        frame.render_widget(Clear, panel_rect);
        frame.render_widget(block, panel_rect);

        let inner = panel_rect.inner(ratatui::layout::Margin::new(3, 1));
        let inner_w = inner.width as usize;
        let compact = inner.height < 14;
        let divider = "─".repeat(inner_w.saturating_sub(2).max(1));
        let text =
            |s: &str, color: Color| Span::styled(s.to_string(), Style::default().fg(color).bg(bg));
        let mut lines: Vec<Line> = Vec::new();

        // Hero / wordmark
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled(
                "  ◆  ",
                Style::default()
                    .fg(theme::ACCENT)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "tuixt",
                Style::default()
                    .fg(theme::TEXT_BRIGHT)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            ),
            text("   terminal text editor", theme::TEXT_MUTED),
        ]));
        if !compact {
            lines.push(Line::from(vec![
                text("  ", theme::TEXT),
                Span::styled(
                    "A calm, keyboard-first place to write code.",
                    Style::default()
                        .fg(theme::TEXT_MUTED)
                        .bg(bg)
                        .add_modifier(Modifier::ITALIC),
                ),
            ]));
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                format!("  {divider}"),
                Style::default().fg(theme::BORDER_SOFT).bg(bg),
            )));
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "  START",
                Style::default()
                    .fg(theme::TEXT_DIM)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            )));
        }

        // Command palette rows
        for (idx, (name, desc)) in INIT_COMMANDS.iter().enumerate() {
            let is_selected = idx == self.init_screen.selected;
            let row_bg = if is_selected { theme::SELECTION_BG } else { bg };
            let key = ["n", "o", "q"][idx];
            let key_chip = format!(" {key} ");
            let key_w = key_chip.width();
            let lead = if is_selected { " ▌ " } else { "   " };
            let lead_color = if is_selected {
                theme::ACCENT_BRIGHT
            } else {
                bg
            };
            let name_style = if is_selected {
                Style::default()
                    .fg(theme::TEXT_BRIGHT)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme::TEXT).bg(row_bg)
            };
            let desc_style = if is_selected {
                Style::default().fg(theme::TEXT).bg(row_bg)
            } else {
                Style::default().fg(theme::TEXT_MUTED).bg(row_bg)
            };
            let name_col = format!("{name:<12}");
            let used = 3 + name_col.width() + desc.width() + key_w + 2;
            let pad = inner_w.saturating_sub(used).max(2);
            let mut spans = vec![
                Span::styled(
                    lead,
                    Style::default()
                        .fg(lead_color)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(name_col, name_style),
                Span::styled(*desc, desc_style),
                Span::styled(" ".repeat(pad), Style::default().bg(row_bg)),
            ];
            if inner_w >= used {
                let key_style = if is_selected {
                    Style::default()
                        .fg(theme::BG_DEEP)
                        .bg(theme::ACCENT_BRIGHT)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                        .fg(theme::ACCENT)
                        .bg(theme::BADGE_BG)
                        .add_modifier(Modifier::BOLD)
                };
                spans.push(Span::styled(key_chip, key_style));
            }
            lines.push(Line::from(spans));
        }

        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!("  {divider}"),
            Style::default().fg(theme::BORDER_SOFT).bg(bg),
        )));
        lines.push(Self::init_hint_line(
            &[
                ("j/k", "move"),
                ("Enter", "select"),
                ("Space e", "files"),
                ("q", "quit"),
            ],
            bg,
        ));
        if !compact {
            lines.push(Line::from(""));
        }

        let paragraph = Paragraph::new(Text::from(lines));
        frame.render_widget(paragraph, inner);
    }

    fn draw_init_input(&self, frame: &mut Frame, area: Rect, mode: InitInputMode) {
        let panel_width = 64u16.min(area.width.saturating_sub(4)).max(10);
        let panel_height = 13u16.min(area.height.saturating_sub(2)).max(8);
        let x = area.x + area.width.saturating_sub(panel_width) / 2;
        let y = area.y + area.height.saturating_sub(panel_height) / 2;
        let panel_rect = Rect::new(x, y, panel_width, panel_height);
        let bg = theme::OVERLAY;

        Self::popup_shadow(frame, panel_rect);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme::BORDER_FOCUS))
            .style(Style::default().bg(bg));
        frame.render_widget(Clear, panel_rect);
        frame.render_widget(block, panel_rect);

        let (title, tag, placeholder) = match mode {
            InitInputMode::NewFile => ("New file", "CREATE", "e.g. src/notes.rs"),
            InitInputMode::OpenFile => ("Open file", "OPEN", "e.g. src/main.rs"),
        };
        let inner = panel_rect.inner(ratatui::layout::Margin::new(3, 1));
        let inner_w = inner.width as usize;
        let text =
            |s: &str, color: Color| Span::styled(s.to_string(), Style::default().fg(color).bg(bg));

        let field_bg = theme::SURFACE_HI;
        let prompt = "  ❯ ";
        let prompt_w = prompt.width();
        let input_width = if self.init_screen.input.is_empty() {
            0
        } else {
            self.init_screen.input.width()
        };
        let field_used = prompt_w + input_width;
        let field_pad = inner_w.saturating_sub(field_used).max(0);
        let mut field_spans = vec![Span::styled(
            prompt,
            Style::default()
                .fg(theme::ACCENT_BRIGHT)
                .bg(field_bg)
                .add_modifier(Modifier::BOLD),
        )];
        if self.init_screen.input.is_empty() {
            field_spans.push(Span::styled(
                placeholder,
                Style::default()
                    .fg(theme::TEXT_DIM)
                    .bg(field_bg)
                    .add_modifier(Modifier::ITALIC),
            ));
        } else {
            field_spans.push(Span::styled(
                self.init_screen.input.clone(),
                Style::default()
                    .fg(theme::TEXT_BRIGHT)
                    .bg(field_bg)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        field_spans.push(Span::styled(
            " ".repeat(field_pad),
            Style::default().bg(field_bg),
        ));

        let mut lines: Vec<Line> = vec![
            Line::from(""),
            Line::from(vec![
                Span::styled(
                    "  ◆  ",
                    Style::default()
                        .fg(theme::ACCENT)
                        .bg(bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    title,
                    Style::default()
                        .fg(theme::TEXT_BRIGHT)
                        .bg(bg)
                        .add_modifier(Modifier::BOLD),
                ),
                text("   /   ", theme::BORDER),
                Span::styled(
                    tag,
                    Style::default()
                        .fg(theme::CYAN)
                        .bg(theme::BADGE_BG)
                        .add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(""),
            Line::from(Span::styled(
                "  FILE PATH",
                Style::default()
                    .fg(theme::TEXT_DIM)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(field_spans),
            Line::from(""),
        ];
        if let Some(ref err) = self.init_screen.error {
            lines.push(Line::from(vec![
                text("  ✖ ", theme::RED),
                Span::styled(err.clone(), Style::default().fg(theme::RED).bg(bg)),
            ]));
        } else {
            lines.push(Line::from(""));
        }
        lines.push(Line::from(""));
        lines.push(Self::init_hint_line(
            &[("Enter", "confirm"), ("Esc", "cancel"), ("Ctrl+U", "clear")],
            bg,
        ));

        let paragraph = Paragraph::new(Text::from(lines));
        frame.render_widget(paragraph, inner);

        let cursor_x = inner.x + prompt_w as u16 + input_width as u16;
        let cursor_y = inner.y + 4;
        if cursor_x < panel_rect.x + panel_rect.width.saturating_sub(1)
            && cursor_y < panel_rect.y + panel_rect.height.saturating_sub(1)
        {
            frame.set_cursor_position(Position::new(cursor_x, cursor_y));
        }
    }

    fn init_hint_line(hints: &[(&str, &str)], bg: Color) -> Line<'static> {
        let mut spans = vec![Span::styled("  ", Style::default().bg(bg))];
        for (idx, (key, desc)) in hints.iter().enumerate() {
            if idx > 0 {
                spans.push(Span::styled("   ", Style::default().bg(bg)));
            }
            spans.push(Span::styled(
                format!(" {key} "),
                Style::default()
                    .fg(theme::ACCENT_BRIGHT)
                    .bg(theme::BADGE_BG)
                    .add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled(
                format!(" {desc}"),
                Style::default().fg(theme::TEXT_MUTED).bg(bg),
            ));
        }
        Line::from(spans)
    }
}
