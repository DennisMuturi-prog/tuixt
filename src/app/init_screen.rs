use std::{fs, path::Path};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};
use unicode_width::UnicodeWidthStr;

use crate::text::{fast_str_width, fast_unicode_truncate, fast_unicode_truncate_start};

use super::{tabs::OpenMode, *};

#[derive(Clone, Copy)]
enum InitAction {
    NewFile,
    OpenFile,
    Quit,
}

struct InitCommand {
    name: &'static str,
    desc: &'static str,
    key_chip: &'static str,
    action: InitAction,
}

const INIT_COMMANDS: [InitCommand; 3] = [
    InitCommand {
        name: "New file",
        desc: "Create a new file and open it in a tab",
        key_chip: " n ",
        action: InitAction::NewFile,
    },
    InitCommand {
        name: "Open file",
        desc: "Open an existing file in a tab",
        key_chip: " o ",
        action: InitAction::OpenFile,
    },
    InitCommand {
        name: "Quit",
        desc: "Exit tuixt",
        key_chip: " q ",
        action: InitAction::Quit,
    },
];

fn divider(width: usize) -> Cow<'static, str> {
    const LINE: &str =
        "────────────────────────────────────────────────────────────────────────────────";
    const UNIT_BYTES: usize = '─'.len_utf8();
    const MAX_LEN: usize = LINE.len() / UNIT_BYTES;
    if width <= MAX_LEN {
        Cow::Borrowed(&LINE[..width * UNIT_BYTES])
    } else {
        Cow::Owned("─".repeat(width))
    }
}

impl App {
    fn start_init_input(&mut self, mode: InitInputMode) {
        self.init_screen.input_mode = Some(mode);
        self.init_screen.input.clear();
        self.init_screen.error = None;
    }

    fn submit_init_input(&mut self, mode: InitInputMode, value: &str) {
        let value = value.trim();
        if value.is_empty() {
            self.init_screen.error = Some("Please enter a file path".to_string());
            return;
        }
        match mode {
            InitInputMode::NewFile => {
                let path = Path::new(value);
                if fs::symlink_metadata(path).is_ok() {
                    self.init_screen.error =
                        Some("Path already exists — use Open file instead".to_string());
                    return;
                }
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                    && !parent.is_dir()
                {
                    self.init_screen.error = Some("Parent directory does not exist".to_string());
                    return;
                }
                match self.open_file_in_tab(value, OpenMode::CreateIfMissing) {
                    Ok(()) => {
                        self.init_screen = InitScreenState::default();
                    }
                    Err(err) => {
                        self.init_screen.error = Some(format!("Could not create file: {err}"));
                    }
                }
            }
            InitInputMode::OpenFile => match self.open_file_in_tab(value, OpenMode::ExistingOnly) {
                Ok(()) => {
                    self.init_screen = InitScreenState::default();
                }
                Err(err) => {
                    self.init_screen.error = Some(format!("Could not open file: {err}"));
                }
            },
        }
    }

    pub(super) fn handle_init_screen_key(&mut self, key: KeyEvent) {
        if let Some(mode) = self.init_screen.input_mode {
            match key.code {
                KeyCode::Esc => {
                    self.init_screen.input_mode = None;
                    self.init_screen.input.clear();
                    self.init_screen.error = None;
                }
                KeyCode::Enter => {
                    let value = std::mem::take(&mut self.init_screen.input);
                    self.submit_init_input(mode, &value);
                    if self.init_screen.error.is_some() {
                        self.init_screen.input = value;
                    }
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
            return;
        }

        if self.init_screen.pending_leader {
            self.init_screen.pending_leader = false;
            if matches!(key.code, KeyCode::Char('e') | KeyCode::Char('E')) {
                self.open_file_explorer();
            }
            return;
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
                self.start_init_input(InitInputMode::NewFile);
            }
            KeyCode::Char('o') => {
                self.start_init_input(InitInputMode::OpenFile);
            }
            KeyCode::Enter => match INIT_COMMANDS[self.init_screen.selected].action {
                InitAction::NewFile => self.start_init_input(InitInputMode::NewFile),
                InitAction::OpenFile => self.start_init_input(InitInputMode::OpenFile),
                InitAction::Quit => self.exit = true,
            },
            _ => {}
        }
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

        let panel_width = 74u16
            .min(area.width.saturating_sub(4))
            .max(10)
            .min(area.width);
        let panel_height = 18u16
            .min(area.height.saturating_sub(2))
            .max(8)
            .min(area.height);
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
        let divider_str = divider(inner_w.saturating_sub(2).max(1));
        let text =
            |s: &'static str, color: Color| Span::styled(s, Style::default().fg(color).bg(bg));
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
            lines.push(Line::from(vec![
                Span::styled("  ", Style::default().bg(bg)),
                Span::styled(
                    divider_str.as_ref(),
                    Style::default().fg(theme::BORDER_SOFT).bg(bg),
                ),
            ]));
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
        for (idx, cmd) in INIT_COMMANDS.iter().enumerate() {
            let is_selected = idx == self.init_screen.selected;
            let row_bg = if is_selected { theme::SELECTION_BG } else { bg };
            let key_w = cmd.key_chip.width();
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
            let name_w = cmd.name.width();
            let name_pad = 12usize.saturating_sub(name_w);
            let name_col_w = name_w + name_pad;
            let used = 3 + name_col_w + cmd.desc.width() + key_w + 2;
            let pad = inner_w.saturating_sub(used).max(2);
            let mut spans = vec![
                Span::styled(
                    lead,
                    Style::default()
                        .fg(lead_color)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(cmd.name, name_style),
                Span::styled(spaces(name_pad), name_style),
                Span::styled(cmd.desc, desc_style),
                Span::styled(spaces(pad), Style::default().bg(row_bg)),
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
                spans.push(Span::styled(cmd.key_chip, key_style));
            }
            lines.push(Line::from(spans));
        }

        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled("  ", Style::default().bg(bg)),
            Span::styled(
                divider_str.as_ref(),
                Style::default().fg(theme::BORDER_SOFT).bg(bg),
            ),
        ]));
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
        let panel_width = 64u16
            .min(area.width.saturating_sub(4))
            .max(10)
            .min(area.width);
        let panel_height = 13u16
            .min(area.height.saturating_sub(2))
            .max(8)
            .min(area.height);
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
            |s: &'static str, color: Color| Span::styled(s, Style::default().fg(color).bg(bg));

        let field_bg = theme::SURFACE_HI;
        let prompt = "  ❯ ";
        let prompt_w = fast_str_width(prompt);
        let avail_w = inner_w.saturating_sub(prompt_w);
        // Reserve one cell for the terminal cursor at the end of the input so
        // it stays strictly inside `inner` even when scrolled horizontally.
        let max_input_w = avail_w.saturating_sub(1);

        let mut field_spans = vec![Span::styled(
            prompt,
            Style::default()
                .fg(theme::ACCENT_BRIGHT)
                .bg(field_bg)
                .add_modifier(Modifier::BOLD),
        )];
        let (visible_w, field_pad) = if self.init_screen.input.is_empty() {
            let (shown_placeholder, placeholder_w) = fast_unicode_truncate(placeholder, avail_w);
            field_spans.push(Span::styled(
                shown_placeholder,
                Style::default()
                    .fg(theme::TEXT_DIM)
                    .bg(field_bg)
                    .add_modifier(Modifier::ITALIC),
            ));
            (0, inner_w.saturating_sub(prompt_w + placeholder_w))
        } else {
            let total_w = fast_str_width(&self.init_screen.input);
            let visible_w = if total_w <= max_input_w {
                field_spans.push(Span::styled(
                    self.init_screen.input.as_str(),
                    Style::default()
                        .fg(theme::TEXT_BRIGHT)
                        .bg(field_bg)
                        .add_modifier(Modifier::BOLD),
                ));
                total_w
            } else if max_input_w >= 2 {
                let (suffix, suffix_w) =
                    fast_unicode_truncate_start(&self.init_screen.input, max_input_w - 1);
                field_spans.push(Span::styled(
                    "…",
                    Style::default()
                        .fg(theme::TEXT_MUTED)
                        .bg(field_bg)
                        .add_modifier(Modifier::BOLD),
                ));
                field_spans.push(Span::styled(
                    suffix,
                    Style::default()
                        .fg(theme::TEXT_BRIGHT)
                        .bg(field_bg)
                        .add_modifier(Modifier::BOLD),
                ));
                1 + suffix_w
            } else {
                let (suffix, suffix_w) =
                    fast_unicode_truncate_start(&self.init_screen.input, max_input_w);
                field_spans.push(Span::styled(
                    suffix,
                    Style::default()
                        .fg(theme::TEXT_BRIGHT)
                        .bg(field_bg)
                        .add_modifier(Modifier::BOLD),
                ));
                suffix_w
            };
            (visible_w, inner_w.saturating_sub(prompt_w + visible_w))
        };
        field_spans.push(Span::styled(
            spaces(field_pad),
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
                Span::styled(err.as_str(), Style::default().fg(theme::RED).bg(bg)),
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

        let cursor_y = inner.y.saturating_add(4);
        if inner.width > 0 && cursor_y < inner.y.saturating_add(inner.height) {
            let max_cursor_x = inner.x.saturating_add(inner.width - 1);
            let raw_cursor_x = inner
                .x
                .saturating_add(prompt_w.min(inner_w) as u16)
                .saturating_add(visible_w as u16);
            let cursor_x = raw_cursor_x.clamp(inner.x, max_cursor_x);
            if cursor_x < area.x.saturating_add(area.width)
                && cursor_y < area.y.saturating_add(area.height)
            {
                frame.set_cursor_position(Position::new(cursor_x, cursor_y));
            }
        }
    }

    fn init_hint_line(hints: &[(&'static str, &'static str)], bg: Color) -> Line<'static> {
        let badge_style = Style::default()
            .fg(theme::ACCENT_BRIGHT)
            .bg(theme::BADGE_BG)
            .add_modifier(Modifier::BOLD);
        let desc_style = Style::default().fg(theme::TEXT_MUTED).bg(bg);
        let mut spans = vec![Span::styled("  ", Style::default().bg(bg))];
        for (idx, (key, desc)) in hints.iter().enumerate() {
            if idx > 0 {
                spans.push(Span::styled("   ", Style::default().bg(bg)));
            }
            spans.push(Span::styled(" ", badge_style));
            spans.push(Span::styled(*key, badge_style));
            spans.push(Span::styled(" ", badge_style));
            spans.push(Span::styled(" ", desc_style));
            spans.push(Span::styled(*desc, desc_style));
        }
        Line::from(spans)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use ratatui::{Terminal, backend::TestBackend};

    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tuixt-init-screen-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn row_text(buf: &ratatui::buffer::Buffer, y: u16, x_start: u16, width: u16) -> String {
        let mut s = String::new();
        let mut x = x_start;
        let x_end = x_start.saturating_add(width);
        while x < x_end {
            let sym = buf[(x, y)].symbol();
            s.push_str(sym);
            x = x.saturating_add(fast_str_width(sym).max(1) as u16);
        }
        s
    }

    #[test]
    fn new_file_rejects_missing_parent_directory() {
        let dir = unique_temp_dir("missing-parent");
        let missing_parent_path = dir.join("nonexistent_dir").join("new_file.rs");
        let regular_file = dir.join("not_a_dir.txt");
        fs::write(&regular_file, "hello").unwrap();
        let file_as_parent_path = regular_file.join("child.rs");

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(80, 24, rx);

        app.submit_init_input(
            InitInputMode::NewFile,
            &missing_parent_path.to_string_lossy(),
        );
        assert_eq!(app.screen, Screen::Init);
        assert!(app.documents.is_empty());
        assert_eq!(
            app.init_screen.error.as_deref(),
            Some("Parent directory does not exist")
        );

        app.init_screen.error = None;
        app.submit_init_input(
            InitInputMode::NewFile,
            &file_as_parent_path.to_string_lossy(),
        );
        assert_eq!(app.screen, Screen::Init);
        assert!(app.documents.is_empty());
        assert_eq!(
            app.init_screen.error.as_deref(),
            Some("Parent directory does not exist")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn new_file_rejects_dangling_symlink() {
        let dir = unique_temp_dir("dangling-symlink");
        let missing_target = dir.join("missing_target.rs");
        let dangling_link = dir.join("dangling.rs");
        std::os::unix::fs::symlink(&missing_target, &dangling_link).unwrap();

        assert!(!dangling_link.exists());
        assert!(fs::symlink_metadata(&dangling_link).is_ok());

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(80, 24, rx);
        app.submit_init_input(InitInputMode::NewFile, &dangling_link.to_string_lossy());

        assert_eq!(app.screen, Screen::Init);
        assert!(app.documents.is_empty());
        let err = app
            .init_screen
            .error
            .as_deref()
            .expect("dangling symlink should produce an error");
        assert!(
            err.contains("already exists"),
            "unexpected error message: {err}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn draw_init_input_scrolls_long_path_and_clamps_cursor() {
        let long_path = "/very/long/directory/hierarchy/with/many/nested/segments/leading/to/final_target_file.rs";
        assert!(long_path.len() > 80);

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(80, 24, rx);
        app.init_screen.input_mode = Some(InitInputMode::NewFile);
        app.init_screen.input = long_path.to_string();

        // Standard 80x24 terminal: panel is 64x13 centered at (8, 5), inner is (11, 6, 58, 11).
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| app.draw_init_screen(frame, frame.area()))
            .unwrap();

        let panel_rect = Rect::new(8, 5, 64, 13);
        let inner = panel_rect.inner(ratatui::layout::Margin::new(3, 1));
        let input_y = inner.y + 4;
        let rendered_row = row_text(terminal.backend().buffer(), input_y, inner.x, inner.width);

        assert!(
            rendered_row.contains("final_target_file.rs"),
            "expected tail of long path to remain visible, got: {rendered_row:?}"
        );
        assert!(
            rendered_row.contains('…'),
            "expected scroll indicator in row, got: {rendered_row:?}"
        );
        assert!(
            !rendered_row.contains("/very/long"),
            "expected leading prefix to scroll out of view, got: {rendered_row:?}"
        );

        let cursor = terminal.get_cursor_position().unwrap();
        assert_eq!(cursor.y, input_y);
        assert!(
            cursor.x >= inner.x && cursor.x < inner.x + inner.width,
            "cursor x={} must stay within inner x={}..{}",
            cursor.x,
            inner.x,
            inner.x + inner.width
        );

        // Wide UTF-8 long path also scrolls cleanly without panicking or overflowing bounds.
        app.init_screen.input = format!("{}最終ターゲット.rs", "日本語フォルダ/".repeat(6));
        terminal
            .draw(|frame| app.draw_init_screen(frame, frame.area()))
            .unwrap();
        let unicode_row = row_text(terminal.backend().buffer(), input_y, inner.x, inner.width);
        assert!(
            unicode_row.contains("最終ターゲット.rs"),
            "expected unicode tail to remain visible, got: {unicode_row:?}"
        );
        let unicode_cursor = terminal.get_cursor_position().unwrap();
        assert_eq!(unicode_cursor.y, input_y);
        assert!(unicode_cursor.x >= inner.x && unicode_cursor.x < inner.x + inner.width);

        // Narrow and tiny terminals must not panic and must keep cursor within bounds.
        app.init_screen.input = long_path.to_string();
        for (width, height) in [(20u16, 12u16), (12, 10), (10, 10), (6, 6), (4, 4)] {
            let mut narrow = Terminal::new(TestBackend::new(width, height)).unwrap();
            narrow
                .draw(|frame| app.draw_init_screen(frame, frame.area()))
                .unwrap();

            let p_w = 64u16.min(width.saturating_sub(4)).max(10).min(width);
            let p_h = 13u16.min(height.saturating_sub(2)).max(8).min(height);
            let p_x = width.saturating_sub(p_w) / 2;
            let p_y = height.saturating_sub(p_h) / 2;
            let n_inner = Rect::new(p_x, p_y, p_w, p_h).inner(ratatui::layout::Margin::new(3, 1));
            if n_inner.width > 0 && n_inner.height > 4 {
                let c = narrow.get_cursor_position().unwrap();
                assert!(
                    c.x >= n_inner.x && c.x < n_inner.x + n_inner.width,
                    "narrow ({width}x{height}) cursor x={} out of inner {}..{}",
                    c.x,
                    n_inner.x,
                    n_inner.x + n_inner.width
                );
                assert_eq!(c.y, n_inner.y + 4);
                if width == 20 {
                    let narrow_row = row_text(
                        narrow.backend().buffer(),
                        n_inner.y + 4,
                        n_inner.x,
                        n_inner.width,
                    );
                    assert!(
                        narrow_row.contains(".rs"),
                        "expected suffix on narrow 20x12 terminal, got: {narrow_row:?}"
                    );
                }
            }
        }
    }
}
