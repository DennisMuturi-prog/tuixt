use std::{collections::HashSet, fs, io, path::Path};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState},
};
use unicode_truncate::UnicodeTruncateStr;

use super::*;

fn collect_explorer_rows(root: &Path, expanded: &HashSet<PathBuf>) -> Vec<ExplorerRow> {
    fn visit(
        dir: &Path,
        depth: usize,
        expanded: &HashSet<PathBuf>,
        rows: &mut Vec<ExplorerRow>,
    ) {
        let Ok(read_dir) = fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = read_dir.filter_map(Result::ok).collect();
        entries.sort_by(|a, b| {
            let a_dir = a.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let b_dir = b.file_type().map(|t| t.is_dir()).unwrap_or(false);
            b_dir.cmp(&a_dir).then_with(|| {
                a.file_name()
                    .to_string_lossy()
                    .to_lowercase()
                    .cmp(&b.file_name().to_string_lossy().to_lowercase())
            })
        });
        for entry in entries {
            let path = entry.path();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let is_expanded = is_dir && expanded.contains(&path);
            let name = entry.file_name().to_string_lossy().to_string();
            rows.push(ExplorerRow {
                path: path.clone(),
                name,
                depth,
                is_dir,
                expanded: is_expanded,
            });
            if is_expanded {
                visit(&path, depth + 1, expanded, rows);
            }
        }
    }

    let mut rows = Vec::new();
    visit(root, 0, expanded, &mut rows);
    rows
}

impl App {
    pub(super) fn open_file_explorer(&mut self) {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        if !self.explorer.root.is_dir() {
            self.explorer.root = cwd;
            self.explorer.expanded.clear();
        }
        self.explorer.open = true;
        self.explorer.pending_leader = false;
        self.explorer.error = None;
        self.rebuild_explorer_rows();
    }

    pub(super) fn close_file_explorer(&mut self) {
        self.explorer.open = false;
        self.explorer.pending_leader = false;
    }

    pub(super) fn rebuild_explorer_rows(&mut self) {
        let selected_path = self
            .explorer
            .rows
            .get(self.explorer.selected)
            .map(|row| row.path.clone());
        self.explorer.rows =
            collect_explorer_rows(&self.explorer.root, &self.explorer.expanded);
        if let Some(path) = selected_path
            && let Some(idx) = self.explorer.rows.iter().position(|r| r.path == path)
        {
            self.explorer.selected = idx;
        }
        if self.explorer.rows.is_empty() {
            self.explorer.selected = 0;
        } else {
            self.explorer.selected = self.explorer.selected.min(self.explorer.rows.len() - 1);
        }
    }

    fn move_explorer_selection(&mut self, delta: isize) {
        let len = self.explorer.rows.len();
        if len == 0 {
            return;
        }
        let current = self.explorer.selected as isize;
        let next = (current + delta).rem_euclid(len as isize) as usize;
        self.explorer.selected = next;
    }

    fn activate_explorer_selection(&mut self) {
        let Some(row) = self.explorer.rows.get(self.explorer.selected) else {
            return;
        };
        let path = row.path.clone();
        let is_dir = row.is_dir;
        if is_dir {
            if !self.explorer.expanded.remove(&path) {
                self.explorer.expanded.insert(path);
            }
            self.rebuild_explorer_rows();
            return;
        }
        let path_str = path.to_string_lossy().to_string();
        match self.open_file_in_tab(&path_str, false) {
            Ok(()) => {
                self.explorer.error = None;
                self.close_file_explorer();
            }
            Err(err) => {
                let msg = format!("Open failed: {err}");
                self.explorer.error = Some(msg.clone());
                if !self.documents.is_empty() {
                    self.active_file_mut().lsp_status_message = Some((msg, MessageType::Error));
                }
            }
        }
    }

    fn collapse_explorer_selection(&mut self) {
        let Some(row) = self.explorer.rows.get(self.explorer.selected) else {
            return;
        };
        if row.is_dir && row.expanded {
            let path = row.path.clone();
            self.explorer.expanded.remove(&path);
            self.rebuild_explorer_rows();
            return;
        }
        if let Some(depth) = self
            .explorer
            .rows
            .get(self.explorer.selected)
            .map(|r| r.depth)
            && depth > 0
        {
            if let Some(parent_idx) = self.explorer.rows[..self.explorer.selected]
                .iter()
                .rposition(|r| r.is_dir && r.depth < depth)
            {
                self.explorer.selected = parent_idx;
            }
        }
    }

    pub(super) fn handle_explorer_key(&mut self, key: KeyEvent) -> io::Result<()> {
        if self.explorer.pending_leader {
            self.explorer.pending_leader = false;
            if matches!(key.code, KeyCode::Char('e')) {
                self.close_file_explorer();
            }
            return Ok(());
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.close_file_explorer();
            }
            KeyCode::Char(' ') if key.modifiers.is_empty() => {
                self.explorer.pending_leader = true;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.move_explorer_selection(1);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.move_explorer_selection(-1);
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.explorer.selected = 0;
            }
            KeyCode::Char('G') | KeyCode::End => {
                if !self.explorer.rows.is_empty() {
                    self.explorer.selected = self.explorer.rows.len() - 1;
                }
            }
            KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right => {
                self.activate_explorer_selection();
            }
            KeyCode::Char('h') | KeyCode::Left => {
                self.collapse_explorer_selection();
            }
            KeyCode::Char('r') => {
                self.rebuild_explorer_rows();
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn draw_file_explorer(&self, frame: &mut Frame, area: Rect) {
        if area.width < 4 || area.height < 3 {
            return;
        }
        let inner_height = area.height.saturating_sub(2) as usize;
        let selected = self.explorer.selected;
        let start = if inner_height == 0 {
            0
        } else if selected >= inner_height {
            selected + 1 - inner_height
        } else {
            0
        };
        let items: Vec<ListItem> = self
            .explorer
            .rows
            .iter()
            .enumerate()
            .skip(start)
            .take(inner_height)
            .map(|(idx, row)| {
                let marker = if row.is_dir {
                    if row.expanded { "▾ " } else { "▸ " }
                } else {
                    "· "
                };
                let indent = "  ".repeat(row.depth);
                let style = if row.is_dir {
                    Style::default().fg(Color::LightBlue)
                } else {
                    Style::default().fg(Color::Rgb(205, 214, 244))
                };
                let line = Line::from(vec![
                    Span::styled(indent, Style::default()),
                    Span::styled(format!("{marker}{}", row.name), style),
                ]);
                if idx == selected {
                    ListItem::new(line).style(
                        Style::default()
                            .bg(Color::Rgb(42, 68, 112))
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    )
                } else {
                    ListItem::new(line)
                }
            })
            .collect();

        let root_name = self
            .explorer
            .root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| self.explorer.root.to_string_lossy().to_string());
        let title = format!(" Explorer: {root_name} ");
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Rgb(86, 126, 184)))
            .title(Span::styled(
                title,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ))
            .style(Style::default().bg(Color::Rgb(20, 24, 32)));
        frame.render_widget(Clear, area);
        let list = List::new(items).block(block);
        let mut state = ListState::default();
        frame.render_stateful_widget(list, area, &mut state);

        if let Some(ref err) = self.explorer.error
            && area.height > 2
        {
            let max_w = area.width.saturating_sub(2) as usize;
            let (shown, _) = err.as_str().unicode_truncate(max_w);
            let err_area = Rect::new(area.x + 1, area.y + area.height - 2, max_w as u16, 1);
            let paragraph = ratatui::widgets::Paragraph::new(Span::styled(
                shown.to_string(),
                Style::default().fg(Color::Red),
            ));
            frame.render_widget(Clear, err_area);
            frame.render_widget(paragraph, err_area);
        }
    }
}
