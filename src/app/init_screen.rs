use std::{io, path::Path};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Alignment, Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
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
            if matches!(key.code, KeyCode::Char('e')) {
                self.open_file_explorer();
            }
            return Ok(());
        }

        match key.code {
            KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                self.exit = true;
            }
            KeyCode::Char(' ') if key.modifiers.is_empty() => {
                self.init_screen.pending_leader = true;
            }
            KeyCode::Char('q') | KeyCode::Esc => {
                self.exit = true;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.init_screen.selected =
                    (self.init_screen.selected + 1) % INIT_COMMANDS.len();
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
        let bg = Color::Rgb(17, 20, 28);
        let panel_bg = Color::Rgb(24, 28, 36);
        let border = Color::Rgb(86, 126, 184);
        let selected_bg = Color::Rgb(42, 68, 112);

        frame.render_widget(
            Block::default().style(Style::default().bg(bg)),
            area,
        );

        let panel_width = 68u16.min(area.width.saturating_sub(4)).max(10);
        let panel_height = if self.init_screen.input_mode.is_some() {
            10u16.min(area.height.saturating_sub(2)).max(6)
        } else {
            16u16.min(area.height.saturating_sub(2)).max(8)
        };
        let x = area.x + area.width.saturating_sub(panel_width) / 2;
        let y = area.y + area.height.saturating_sub(panel_height) / 2;
        let panel_rect = Rect::new(x, y, panel_width, panel_height);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(border))
            .style(Style::default().bg(panel_bg));
        frame.render_widget(Clear, panel_rect);
        frame.render_widget(block, panel_rect);

        if let Some(mode) = self.init_screen.input_mode {
            let (title, placeholder) = match mode {
                InitInputMode::NewFile => ("New file", "e.g. src/notes.rs"),
                InitInputMode::OpenFile => ("Open file", "e.g. src/main.rs"),
            };
            let mut lines: Vec<Line> = vec![
                Line::from(""),
                Line::from(Span::styled(
                    title,
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "Path",
                    Style::default().fg(Color::Rgb(180, 190, 210)),
                )),
            ];
            let input_text = if self.init_screen.input.is_empty() {
                Span::styled(placeholder, Style::default().fg(Color::DarkGray))
            } else {
                Span::styled(
                    self.init_screen.input.clone(),
                    Style::default().fg(Color::White),
                )
            };
            lines.push(Line::from(vec![
                Span::styled("> ", Style::default().fg(Color::Green)),
                input_text,
            ]));
            lines.push(Line::from(""));
            if let Some(ref err) = self.init_screen.error {
                lines.push(Line::from(Span::styled(
                    err.clone(),
                    Style::default().fg(Color::Red),
                )));
            } else {
                lines.push(Line::from(""));
            }
            lines.push(Line::from(Span::styled(
                "Enter: confirm   Esc: cancel",
                Style::default().fg(Color::DarkGray),
            )));

            let inner = panel_rect.inner(ratatui::layout::Margin::new(2, 1));
            let paragraph = Paragraph::new(Text::from(lines));
            frame.render_widget(paragraph, inner);

            let input_width = if self.init_screen.input.is_empty() {
                0
            } else {
                self.init_screen.input.width()
            };
            let cursor_x = inner.x + 2 + input_width as u16;
            let cursor_y = inner.y + 4;
            if cursor_x < panel_rect.x + panel_rect.width.saturating_sub(1)
                && cursor_y < panel_rect.y + panel_rect.height.saturating_sub(1)
            {
                frame.set_cursor_position(Position::new(cursor_x, cursor_y));
            }
        } else {
            let title = Paragraph::new(Text::from(vec![
                Line::from(""),
                Line::from(Span::styled(
                    "tuixt",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    "A terminal text editor",
                    Style::default().fg(Color::Rgb(160, 170, 190)),
                )),
                Line::from(""),
            ]))
            .alignment(Alignment::Center);
            let title_area = Rect::new(panel_rect.x + 1, panel_rect.y + 1, panel_rect.width - 2, 4);
            frame.render_widget(title, title_area);

            let mut lines: Vec<Line> = Vec::new();
            for (idx, (name, desc)) in INIT_COMMANDS.iter().enumerate() {
                let is_selected = idx == self.init_screen.selected;
                let prefix = if is_selected { "> " } else { "  " };
                let style = if is_selected {
                    Style::default()
                        .bg(selected_bg)
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Rgb(218, 224, 235))
                };
                let desc_style = if is_selected {
                    Style::default().bg(selected_bg).fg(Color::Rgb(190, 206, 230))
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                lines.push(Line::from(vec![
                    Span::styled(prefix, style),
                    Span::styled(format!("{name:<12}"), style),
                    Span::styled(*desc, desc_style),
                ]));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "j/k or ↑/↓: move   Enter: select   <Space>e: explorer   q: quit",
                Style::default().fg(Color::DarkGray),
            )));
            let inner = panel_rect.inner(ratatui::layout::Margin::new(2, 1));
            let commands_area = Rect::new(inner.x, inner.y + 4, inner.width, inner.height.saturating_sub(4));
            let paragraph = Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false });
            frame.render_widget(paragraph, commands_area);
        }
    }
}
