use std::{borrow::Cow, path::Path};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};
use unicode_width::UnicodeWidthStr;

use crate::{
    fs::WorkspaceFs,
    git::GitHead,
    text::{fast_str_width, fast_unicode_truncate, fast_unicode_truncate_start},
};

use super::{
    App, AppScreen, LeaderToggle, sanitize_single_line_paste, spaces,
    tabs::OpenMode,
    theme,
    ui::{MAX_BRANCH_DISPLAY_WIDTH, git_head_display_parts},
};

#[derive(Clone, Copy)]
enum InitMenuCommand {
    NewFile,
    OpenFile,
    Quit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum InitAction {
    None,
    OpenExplorer,
    OpenFile { path: String, mode: OpenMode },
    Quit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InitInputMode {
    NewFile,
    OpenFile,
}

enum InitView {
    Menu {
        selected: usize,
        leader: LeaderToggle,
    },
    Prompt {
        mode: InitInputMode,
        input: String,
        error: Option<String>,
    },
}

impl Default for InitView {
    fn default() -> Self {
        Self::Menu {
            selected: 0,
            leader: LeaderToggle::default(),
        }
    }
}

#[derive(Default)]
pub(super) struct InitScreenState {
    view: InitView,
}

struct InitCommand {
    name: &'static str,
    desc: &'static str,
    key_chip: &'static str,
    action: InitMenuCommand,
}

const INIT_COMMANDS: [InitCommand; 3] = [
    InitCommand {
        name: "New file",
        desc: "Create a new file and open it in a tab",
        key_chip: " n ",
        action: InitMenuCommand::NewFile,
    },
    InitCommand {
        name: "Open file",
        desc: "Open an existing file in a tab",
        key_chip: " o ",
        action: InitMenuCommand::OpenFile,
    },
    InitCommand {
        name: "Quit",
        desc: "Exit tuixt",
        key_chip: " q ",
        action: InitMenuCommand::Quit,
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

fn validate_submit_input(
    mode: InitInputMode,
    input: &str,
    fs: &dyn WorkspaceFs,
) -> Result<InitAction, &'static str> {
    let value = input.trim();
    if value.is_empty() {
        return Err("Please enter a file path");
    }
    match mode {
        InitInputMode::NewFile => {
            let path = Path::new(value);
            if fs.symlink_exists(path) {
                return Err("Path already exists — use Open file instead");
            }
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
                && !fs.is_dir(parent)
            {
                return Err("Parent directory does not exist");
            }
            Ok(InitAction::OpenFile {
                path: value.to_string(),
                mode: OpenMode::CreateIfMissing,
            })
        }
        InitInputMode::OpenFile => Ok(InitAction::OpenFile {
            path: value.to_string(),
            mode: OpenMode::ExistingOnly,
        }),
    }
}

impl InitScreenState {
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }

    #[must_use]
    pub(super) fn is_input_active(&self) -> bool {
        matches!(self.view, InitView::Prompt { .. })
    }

    #[cfg(test)]
    pub(super) fn start_input_for_test(&mut self, mode: InitInputMode) {
        self.start_input(mode);
    }

    pub(super) fn set_error(&mut self, msg: String) {
        if let InitView::Prompt { error, .. } = &mut self.view {
            *error = Some(msg);
        }
    }

    #[cfg(test)]
    pub(super) fn input(&self) -> &str {
        match &self.view {
            InitView::Prompt { input, .. } => input.as_str(),
            InitView::Menu { .. } => "",
        }
    }

    #[cfg(test)]
    pub(super) fn error(&self) -> Option<&str> {
        match &self.view {
            InitView::Prompt { error, .. } => error.as_deref(),
            InitView::Menu { .. } => None,
        }
    }

    pub(super) fn handle_paste(&mut self, pasted: &str) -> bool {
        let InitView::Prompt { input, error, .. } = &mut self.view else {
            return false;
        };
        let sanitized = sanitize_single_line_paste(pasted);
        if sanitized.is_empty() {
            return false;
        }
        input.push_str(&sanitized);
        *error = None;
        true
    }

    fn start_input(&mut self, mode: InitInputMode) {
        self.view = InitView::Prompt {
            mode,
            input: String::new(),
            error: None,
        };
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent, fs: &dyn WorkspaceFs) -> InitAction {
        match &mut self.view {
            InitView::Prompt { mode, input, error } => {
                match key.code {
                    KeyCode::Esc => {
                        self.view = InitView::default();
                    }
                    KeyCode::Enter => match validate_submit_input(*mode, input, fs) {
                        Ok(action) => return action,
                        Err(msg) => *error = Some(msg.to_string()),
                    },
                    KeyCode::Backspace => {
                        input.pop();
                        *error = None;
                    }
                    KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                        input.clear();
                        *error = None;
                    }
                    KeyCode::Char(c)
                        if !key.modifiers.contains(KeyModifiers::CONTROL)
                            && !key.modifiers.contains(KeyModifiers::ALT) =>
                    {
                        input.push(c);
                        *error = None;
                    }
                    _ => {}
                }
                InitAction::None
            }
            InitView::Menu { selected, leader } => {
                if let Some(toggle) = leader.step(&key) {
                    return if toggle {
                        InitAction::OpenExplorer
                    } else {
                        InitAction::None
                    };
                }

                match key.code {
                    KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                        InitAction::Quit
                    }
                    KeyCode::Char('q') | KeyCode::Esc => InitAction::Quit,
                    KeyCode::Down | KeyCode::Char('j') => {
                        *selected = (*selected + 1) % INIT_COMMANDS.len();
                        InitAction::None
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        *selected = (*selected + INIT_COMMANDS.len() - 1) % INIT_COMMANDS.len();
                        InitAction::None
                    }
                    KeyCode::Char('n') => {
                        self.start_input(InitInputMode::NewFile);
                        InitAction::None
                    }
                    KeyCode::Char('o') => {
                        self.start_input(InitInputMode::OpenFile);
                        InitAction::None
                    }
                    KeyCode::Enter => match INIT_COMMANDS[*selected].action {
                        InitMenuCommand::NewFile => {
                            self.start_input(InitInputMode::NewFile);
                            InitAction::None
                        }
                        InitMenuCommand::OpenFile => {
                            self.start_input(InitInputMode::OpenFile);
                            InitAction::None
                        }
                        InitMenuCommand::Quit => InitAction::Quit,
                    },
                    _ => InitAction::None,
                }
            }
        }
    }

    pub(super) fn draw(&self, frame: &mut Frame, area: Rect, git_head: Option<&GitHead>) {
        frame.render_widget(
            Block::default().style(Style::default().bg(theme::BG_DEEP)),
            area,
        );

        let selected = match &self.view {
            InitView::Prompt { mode, input, error } => {
                Self::draw_input(frame, area, *mode, input, error.as_deref());
                return;
            }
            InitView::Menu { selected, .. } => *selected,
        };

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
        App::popup_shadow(frame, panel_rect);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme::BORDER_FOCUS))
            .style(Style::default().bg(bg));
        frame.render_widget(Clear, panel_rect);
        frame.render_widget(block, panel_rect);

        let inner = panel_rect.inner(ratatui::layout::Margin::new(3, 1));
        let inner_w = usize::from(inner.width);
        let compact = inner.height < 14;
        let divider_str = divider(inner_w.saturating_sub(2).max(1));
        let text =
            |s: &'static str, color: Color| Span::styled(s, Style::default().fg(color).bg(bg));
        let mut lines: Vec<Line> = Vec::with_capacity(16);

        // Hero / wordmark
        lines.push(Line::from(""));
        let mut hero_spans = vec![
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
        ];
        if let Some(head) = git_head {
            let hero_left_w: usize = hero_spans.iter().map(|s| fast_str_width(&s.content)).sum();
            let avail_badge_w = inner_w.saturating_sub(hero_left_w + 2);
            let prefix_w = if head.is_detached() { 3 } else { 2 };
            let max_name_w = avail_badge_w
                .saturating_sub(prefix_w + 2)
                .min(MAX_BRANCH_DISPLAY_WIDTH);
            if max_name_w >= 1 {
                let (prefix, shown, truncated, branch_color) =
                    git_head_display_parts(head, max_name_w);
                if !shown.is_empty() {
                    let badge_w = 1
                        + fast_str_width(prefix)
                        + fast_str_width(shown)
                        + usize::from(truncated)
                        + 1;
                    if hero_left_w + 2 + badge_w <= inner_w {
                        let gap = inner_w - hero_left_w - badge_w;
                        let badge_style = Style::default()
                            .fg(branch_color)
                            .bg(theme::BADGE_BG)
                            .add_modifier(Modifier::BOLD);
                        hero_spans.push(Span::styled(spaces(gap), Style::default().bg(bg)));
                        hero_spans.push(Span::styled(" ", badge_style));
                        hero_spans.push(Span::styled(prefix, badge_style));
                        hero_spans.push(Span::styled(shown, badge_style));
                        if truncated {
                            hero_spans.push(Span::styled("…", badge_style));
                        }
                        hero_spans.push(Span::styled(" ", badge_style));
                    }
                }
            }
        }
        lines.push(Line::from(hero_spans));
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
            let is_selected = idx == selected;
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
        lines.push(Self::hint_line(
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

    fn draw_input(
        frame: &mut Frame,
        area: Rect,
        mode: InitInputMode,
        input: &str,
        error: Option<&str>,
    ) {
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

        App::popup_shadow(frame, panel_rect);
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
        let inner_w = usize::from(inner.width);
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
        let (visible_w, field_pad) = if input.is_empty() {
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
            let total_w = fast_str_width(input);
            let visible_w = if total_w <= max_input_w {
                field_spans.push(Span::styled(
                    input,
                    Style::default()
                        .fg(theme::TEXT_BRIGHT)
                        .bg(field_bg)
                        .add_modifier(Modifier::BOLD),
                ));
                total_w
            } else if max_input_w >= 2 {
                let (suffix, suffix_w) = fast_unicode_truncate_start(input, max_input_w - 1);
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
                let (suffix, suffix_w) = fast_unicode_truncate_start(input, max_input_w);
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
        if let Some(err) = error {
            lines.push(Line::from(vec![
                text("  ✖ ", theme::RED),
                Span::styled(err, Style::default().fg(theme::RED).bg(bg)),
            ]));
        } else {
            lines.push(Line::from(""));
        }
        lines.push(Line::from(""));
        lines.push(Self::hint_line(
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
                .saturating_add(u16::try_from(prompt_w.min(inner_w)).unwrap_or(u16::MAX))
                .saturating_add(u16::try_from(visible_w).unwrap_or(u16::MAX));
            let cursor_x = raw_cursor_x.clamp(inner.x, max_cursor_x);
            if cursor_x < area.x.saturating_add(area.width)
                && cursor_y < area.y.saturating_add(area.height)
            {
                frame.set_cursor_position(Position::new(cursor_x, cursor_y));
            }
        }
    }

    fn hint_line(hints: &[(&'static str, &'static str)], bg: Color) -> Line<'static> {
        let badge_style = Style::default()
            .fg(theme::ACCENT_BRIGHT)
            .bg(theme::BADGE_BG)
            .add_modifier(Modifier::BOLD);
        let desc_style = Style::default().fg(theme::TEXT_MUTED).bg(bg);
        let mut spans = Vec::with_capacity(1 + hints.len() * 6);
        spans.push(Span::styled("  ", Style::default().bg(bg)));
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

impl App {
    pub(super) fn handle_init_screen_key(&mut self, key: KeyEvent) {
        let AppScreen::Init(init) = &mut self.screen else {
            return;
        };
        match init.handle_key(key, &*self.fs) {
            InitAction::None => {}
            InitAction::OpenExplorer => self.open_file_explorer(),
            InitAction::OpenFile { path, mode } => {
                let err_prefix = match mode {
                    OpenMode::CreateIfMissing => "Could not create file",
                    OpenMode::ExistingOnly => "Could not open file",
                };
                match self.open_file_in_tab(&path, mode) {
                    Ok(()) => {
                        if let Some(init) = self.init_screen_mut() {
                            init.reset();
                        }
                    }
                    Err(err) => {
                        if let Some(init) = self.init_screen_mut() {
                            init.set_error(format!("{err_prefix}: {err}"));
                        }
                    }
                }
            }
            InitAction::Quit => self.exit = true,
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend};

    use crate::fs::MemoryFs;

    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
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
    fn standalone_init_screen_navigation_and_actions() {
        let mem = MemoryFs::with_cwd("/ws");
        mem.add_dir("/ws/src");
        let mut init = InitScreenState::default();

        // `<Space>e` requests explorer.
        assert_eq!(
            init.handle_key(key(KeyCode::Char(' ')), &mem),
            InitAction::None
        );
        assert_eq!(
            init.handle_key(key(KeyCode::Char('e')), &mem),
            InitAction::OpenExplorer
        );

        // `q` quits.
        assert_eq!(
            init.handle_key(key(KeyCode::Char('q')), &mem),
            InitAction::Quit
        );

        // Paste is ignored while the menu is active.
        assert!(!init.handle_paste("ignored.rs"));
        assert!(!init.is_input_active());

        // `n` enters NewFile input mode, submits valid path with CreateIfMissing.
        assert_eq!(
            init.handle_key(key(KeyCode::Char('n')), &mem),
            InitAction::None
        );
        assert!(matches!(
            init.view,
            InitView::Prompt {
                mode: InitInputMode::NewFile,
                ..
            }
        ));
        assert!(init.is_input_active());
        assert!(init.handle_paste("src/new.rs\r\n"));
        assert_eq!(
            init.handle_key(key(KeyCode::Enter), &mem),
            InitAction::OpenFile {
                path: "src/new.rs".to_string(),
                mode: OpenMode::CreateIfMissing,
            }
        );

        // `Esc` cancels input mode and clears input/error.
        init.set_error("err".to_string());
        init.handle_key(key(KeyCode::Esc), &mem);
        assert!(!init.is_input_active());
        assert!(init.input().is_empty());
        assert!(init.error().is_none());

        // `o` enters OpenFile mode and returns ExistingOnly action.
        init.handle_key(key(KeyCode::Char('o')), &mem);
        assert!(matches!(
            init.view,
            InitView::Prompt {
                mode: InitInputMode::OpenFile,
                ..
            }
        ));
        init.handle_paste("src/existing.rs");
        assert_eq!(
            init.handle_key(key(KeyCode::Enter), &mem),
            InitAction::OpenFile {
                path: "src/existing.rs".to_string(),
                mode: OpenMode::ExistingOnly,
            }
        );
    }

    #[test]
    fn new_file_rejects_missing_parent_directory() {
        let mem = MemoryFs::with_cwd("/ws");
        mem.add_file("/ws/not_a_dir.txt", "hello");

        let mut init = InitScreenState {
            view: InitView::Prompt {
                mode: InitInputMode::NewFile,
                input: "/ws/nonexistent_dir/new_file.rs".to_string(),
                error: None,
            },
        };
        assert_eq!(init.handle_key(key(KeyCode::Enter), &mem), InitAction::None);
        assert_eq!(init.error(), Some("Parent directory does not exist"));
        // Input is preserved on validation error without needing mem::take.
        assert_eq!(init.input(), "/ws/nonexistent_dir/new_file.rs");

        init.view = InitView::Prompt {
            mode: InitInputMode::NewFile,
            input: "/ws/not_a_dir.txt/child.rs".to_string(),
            error: None,
        };
        assert_eq!(init.handle_key(key(KeyCode::Enter), &mem), InitAction::None);
        assert_eq!(init.error(), Some("Parent directory does not exist"));
    }

    #[test]
    fn new_file_rejects_dangling_symlink() {
        let mem = MemoryFs::with_cwd("/ws");
        mem.add_symlink("/ws/dangling.rs", "/ws/missing_target.rs");

        assert!(!mem.exists("/ws/dangling.rs"));
        assert!(mem.symlink_exists(Path::new("/ws/dangling.rs")));

        let mut init = InitScreenState {
            view: InitView::Prompt {
                mode: InitInputMode::NewFile,
                input: "/ws/dangling.rs".to_string(),
                error: None,
            },
        };
        assert_eq!(init.handle_key(key(KeyCode::Enter), &mem), InitAction::None);
        let err = init
            .error()
            .expect("dangling symlink should produce an error");
        assert!(
            err.contains("already exists"),
            "unexpected error message: {err}"
        );
    }

    #[test]
    fn draw_init_input_scrolls_long_path_and_clamps_cursor() {
        let long_path = "/very/long/directory/hierarchy/with/many/nested/segments/leading/to/final_target_file.rs";
        assert!(long_path.len() > 80);

        let mut init = InitScreenState {
            view: InitView::Prompt {
                mode: InitInputMode::NewFile,
                input: long_path.to_string(),
                error: None,
            },
        };

        // Standard 80x24 terminal: panel is 64x13 centered at (8, 5), inner is (11, 6, 58, 11).
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| init.draw(frame, frame.area(), None))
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
        if let InitView::Prompt { input, .. } = &mut init.view {
            *input = format!("{}最終ターゲット.rs", "日本語フォルダ/".repeat(6));
        }
        terminal
            .draw(|frame| init.draw(frame, frame.area(), None))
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
        if let InitView::Prompt { input, .. } = &mut init.view {
            *input = long_path.to_string();
        }
        for (width, height) in [(20u16, 12u16), (12, 10), (10, 10), (6, 6), (4, 4)] {
            let mut narrow = Terminal::new(TestBackend::new(width, height)).unwrap();
            narrow
                .draw(|frame| init.draw(frame, frame.area(), None))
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

    #[test]
    fn init_screen_menu_navigation_prompt_editing_and_reset() {
        let mem = MemoryFs::with_cwd("/ws");
        let mut init = InitScreenState::default();

        // `set_error` is a no-op outside Prompt mode.
        init.set_error("ignored".to_string());
        assert_eq!(init.error(), None);

        // `<Space>` followed by a non-`e` key cancels leader without opening explorer.
        assert_eq!(
            init.handle_key(key(KeyCode::Char(' ')), &mem),
            InitAction::None
        );
        assert_eq!(
            init.handle_key(key(KeyCode::Char('x')), &mem),
            InitAction::None
        );

        // Unknown menu keys and Ctrl+C / Esc handling.
        assert_eq!(init.handle_key(key(KeyCode::F(1)), &mem), InitAction::None);
        assert_eq!(
            init.handle_key(
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                &mem
            ),
            InitAction::Quit
        );
        assert_eq!(init.handle_key(key(KeyCode::Esc), &mem), InitAction::Quit);

        // Down/j and Up/k wrap around menu items and Enter triggers each command.
        assert_eq!(init.handle_key(key(KeyCode::Up), &mem), InitAction::None);
        // Wrapped from 0 -> 2 (Quit).
        assert_eq!(init.handle_key(key(KeyCode::Enter), &mem), InitAction::Quit);

        // Move down wraps from 2 -> 0 (NewFile), then Enter enters NewFile prompt.
        assert_eq!(init.handle_key(key(KeyCode::Down), &mem), InitAction::None);
        assert_eq!(init.handle_key(key(KeyCode::Enter), &mem), InitAction::None);
        assert!(matches!(
            init.view,
            InitView::Prompt {
                mode: InitInputMode::NewFile,
                ..
            }
        ));

        // Submitting empty / whitespace-only path reports validation error.
        assert_eq!(init.handle_key(key(KeyCode::Enter), &mem), InitAction::None);
        assert_eq!(init.error(), Some("Please enter a file path"));
        assert!(!init.handle_paste("\r\n\t"));

        // Typing characters, ignoring Ctrl/Alt chords, Backspace, and Ctrl+U clear.
        init.handle_key(key(KeyCode::Char('a')), &mem);
        init.handle_key(key(KeyCode::Char('b')), &mem);
        assert_eq!(init.input(), "ab");
        assert_eq!(init.error(), None);
        init.handle_key(
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
            &mem,
        );
        init.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::ALT), &mem);
        assert_eq!(init.input(), "ab");
        init.handle_key(key(KeyCode::Backspace), &mem);
        assert_eq!(init.input(), "a");
        init.handle_key(
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            &mem,
        );
        assert!(init.input().is_empty());

        // `reset()` returns to the default Menu view.
        init.reset();
        assert!(!init.is_input_active());
        assert_eq!(init.input(), "");

        // `j` moves from 0 -> 1 (OpenFile); Enter opens OpenFile prompt.
        init.handle_key(key(KeyCode::Char('j')), &mem);
        init.handle_key(key(KeyCode::Enter), &mem);
        assert!(matches!(
            init.view,
            InitView::Prompt {
                mode: InitInputMode::OpenFile,
                ..
            }
        ));
    }

    #[test]
    fn draw_init_menu_and_input_variants_render_expected_content() {
        // Exercise both borrowed and owned branches of `divider`.
        assert_eq!(divider(5).chars().count(), 5);
        assert_eq!(divider(120).chars().count(), 120);

        // Full 80x24 Menu draw with second item selected.
        let mut init = InitScreenState::default();
        init.handle_key(key(KeyCode::Char('j')), &MemoryFs::with_cwd("/ws"));
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| init.draw(frame, frame.area(), None))
            .unwrap();
        let full_text: String = (0..24)
            .map(|y| row_text(terminal.backend().buffer(), y, 0, 80))
            .collect();
        assert!(full_text.contains("tuixt"));
        assert!(full_text.contains("Open file"));
        assert!(full_text.contains("START"));

        // Compact height (`inner.height < 14`) and narrow width (`inner_w < used`).
        for (w, h) in [(80u16, 12u16), (30, 18)] {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|frame| init.draw(frame, frame.area(), None))
                .unwrap();
            let rendered: String = (0..h)
                .map(|y| row_text(term.backend().buffer(), y, 0, w))
                .collect();
            assert!(rendered.contains("tuixt"));
        }

        // Prompt with empty input (OpenFile placeholder), short input, and error message.
        init.start_input_for_test(InitInputMode::OpenFile);
        terminal
            .draw(|frame| init.draw(frame, frame.area(), None))
            .unwrap();
        let placeholder_text: String = (0..24)
            .map(|y| row_text(terminal.backend().buffer(), y, 0, 80))
            .collect();
        assert!(placeholder_text.contains("Open file"));
        assert!(placeholder_text.contains("e.g. src/main.rs"));

        init.handle_paste("src/lib.rs");
        init.set_error("File not found".to_string());
        terminal
            .draw(|frame| init.draw(frame, frame.area(), None))
            .unwrap();
        let err_text: String = (0..24)
            .map(|y| row_text(terminal.backend().buffer(), y, 0, 80))
            .collect();
        assert!(err_text.contains("src/lib.rs"));
        assert!(err_text.contains("File not found"));
    }

    #[test]
    fn draw_init_menu_shows_git_branch_badge_and_handles_detached_and_narrow() {
        let init = InitScreenState::default();
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

        // Attached branch badge appears on the hero line.
        let branch = GitHead::Branch("thermo_nuclear".to_string());
        terminal
            .draw(|frame| init.draw(frame, frame.area(), Some(&branch)))
            .unwrap();
        let text: String = (0..24)
            .map(|y| row_text(terminal.backend().buffer(), y, 0, 80))
            .collect();
        assert!(
            text.contains("⎇ thermo_nuclear"),
            "expected git branch badge on init screen, got:\n{text}"
        );

        // Detached HEAD badge appears with @ prefix.
        let detached = GitHead::Detached("1a56cd2".to_string());
        terminal
            .draw(|frame| init.draw(frame, frame.area(), Some(&detached)))
            .unwrap();
        let detached_text: String = (0..24)
            .map(|y| row_text(terminal.backend().buffer(), y, 0, 80))
            .collect();
        assert!(
            detached_text.contains("⎇ @1a56cd2"),
            "expected detached HEAD badge on init screen, got:\n{detached_text}"
        );

        // Long branch name truncates cleanly with ellipsis.
        let long = GitHead::Branch("feature/very-long-branch-name-for-init-screen".to_string());
        terminal
            .draw(|frame| init.draw(frame, frame.area(), Some(&long)))
            .unwrap();
        let long_text: String = (0..24)
            .map(|y| row_text(terminal.backend().buffer(), y, 0, 80))
            .collect();
        assert!(
            long_text.contains("⎇ feature/very-long-branc…"),
            "expected truncated branch badge on init screen, got:\n{long_text}"
        );

        // Narrow terminal omits the badge cleanly without panicking.
        let mut narrow = Terminal::new(TestBackend::new(30, 18)).unwrap();
        narrow
            .draw(|frame| init.draw(frame, frame.area(), Some(&branch)))
            .unwrap();
        let narrow_text: String = (0..18)
            .map(|y| row_text(narrow.backend().buffer(), y, 0, 30))
            .collect();
        assert!(narrow_text.contains("tuixt"));
        assert!(!narrow_text.contains('⎇'));
    }
}
