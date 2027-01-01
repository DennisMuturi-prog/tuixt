use std::{
    borrow::Cow,
    collections::HashSet,
    path::{Path, PathBuf},
};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Paragraph},
};
use unicode_truncate::UnicodeTruncateStr;
use unicode_width::UnicodeWidthStr;

use super::{App, LeaderToggle, MessageType, spaces, tabs::OpenMode, theme};
use crate::fs::WorkspaceFs;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExplorerMove {
    Next,
    Prev,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ExplorerAction {
    None,
    Close,
    OpenFile(PathBuf),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryKind {
    File,
    Dir { expanded: bool },
}

pub(super) struct ExplorerRow {
    pub(super) path: PathBuf,
    pub(super) name: String,
    depth: usize,
    kind: EntryKind,
}

impl ExplorerRow {
    fn is_dir(&self) -> bool {
        matches!(self.kind, EntryKind::Dir { .. })
    }

    #[cfg(test)]
    fn is_expanded(&self) -> bool {
        matches!(self.kind, EntryKind::Dir { expanded: true })
    }
}

#[derive(Default)]
pub(super) struct FileExplorer {
    pub(super) open: bool,
    pub(super) root: PathBuf,
    pub(super) rows: Vec<ExplorerRow>,
    selected: usize,
    scroll_offset: usize,
    expanded: HashSet<PathBuf>,
    error: Option<String>,
    leader: LeaderToggle,
}

fn explorer_rects(area: Rect) -> Option<(Rect, Rect)> {
    if area.width < 6 || area.height < 4 {
        return None;
    }
    let card = Rect::new(
        area.x + 1,
        area.y + 1,
        area.width.saturating_sub(2),
        area.height.saturating_sub(2),
    );
    if card.width < 4 || card.height < 3 {
        return None;
    }
    let inner = Rect::new(
        card.x + 1,
        card.y + 1,
        card.width.saturating_sub(2),
        card.height.saturating_sub(2),
    );
    if inner.width == 0 || inner.height == 0 {
        return None;
    }
    Some((card, inner))
}

fn clamped_scroll_offset(
    selected: usize,
    scroll_offset: usize,
    row_count: usize,
    list_height: usize,
) -> usize {
    if list_height == 0 || row_count == 0 {
        return 0;
    }
    let mut start = scroll_offset;
    if selected < start {
        start = selected;
    } else if selected >= start.saturating_add(list_height) {
        start = selected.saturating_sub(list_height - 1);
    }
    start.min(row_count.saturating_sub(list_height))
}

struct ExplorerScan {
    rows: Vec<ExplorerRow>,
    error: Option<String>,
    probe_ok: Option<bool>,
}

fn collect_explorer_rows(
    fs: &dyn WorkspaceFs,
    root: &Path,
    expanded: &HashSet<PathBuf>,
    probe_dir: Option<&Path>,
) -> ExplorerScan {
    struct Collector<'a> {
        fs: &'a dyn WorkspaceFs,
        expanded: &'a HashSet<PathBuf>,
        probe_dir: Option<&'a Path>,
        ancestors: HashSet<PathBuf>,
        rows: Vec<ExplorerRow>,
        error: Option<String>,
        probe_ok: Option<bool>,
    }

    impl Collector<'_> {
        fn visit(&mut self, dir: &Path, depth: usize) {
            // INTENTIONAL: canonicalize can fail on broken symlinks or unreadable paths;
            // skip cycle-tracking for that entry and let `read_dir` report any actual error.
            let canonical = self.fs.canonicalize(dir).ok();
            if let Some(ref canon) = canonical
                && !self.ancestors.insert(canon.clone())
            {
                return;
            }
            let read_dir_res = self.fs.read_dir(dir);
            if self.probe_dir == Some(dir) {
                self.probe_ok = Some(read_dir_res.is_ok());
            }
            match read_dir_res {
                Ok(dir_entries) => {
                    let mut entries: Vec<_> = dir_entries
                        .into_iter()
                        .map(|entry| {
                            let sort_key = entry.name.to_lowercase();
                            (entry, sort_key)
                        })
                        .collect();
                    entries.sort_by(|a, b| b.0.is_dir.cmp(&a.0.is_dir).then_with(|| a.1.cmp(&b.1)));
                    for (entry, _) in entries {
                        let is_expanded = entry.is_dir && self.expanded.contains(&entry.path);
                        let path = entry.path;
                        let kind = if entry.is_dir {
                            EntryKind::Dir {
                                expanded: is_expanded,
                            }
                        } else {
                            EntryKind::File
                        };
                        self.rows.push(ExplorerRow {
                            path: path.clone(),
                            name: entry.name,
                            depth,
                            kind,
                        });
                        if is_expanded {
                            self.visit(&path, depth + 1);
                        }
                    }
                }
                Err(err) => {
                    if self.error.is_none() {
                        self.error = Some(format!("Read dir failed: {err}"));
                    }
                }
            }
            if let Some(canon) = canonical {
                self.ancestors.remove(&canon);
            }
        }
    }

    let mut collector = Collector {
        fs,
        expanded,
        probe_dir,
        ancestors: HashSet::new(),
        rows: Vec::new(),
        error: None,
        probe_ok: None,
    };
    collector.visit(root, 0);
    ExplorerScan {
        rows: collector.rows,
        error: collector.error,
        probe_ok: collector.probe_ok,
    }
}

impl FileExplorer {
    pub(super) fn open(&mut self, fs: &dyn WorkspaceFs) {
        if self.root.as_os_str().is_empty() || !fs.is_dir(&self.root) {
            self.root = fs.current_dir().unwrap_or_else(|_| PathBuf::from("."));
            self.expanded.clear();
            self.selected = 0;
            self.scroll_offset = 0;
        }
        self.open = true;
        self.leader.clear();
        self.error = None;
        self.rebuild_rows(fs);
    }

    pub(super) fn close(&mut self) {
        self.open = false;
        self.leader.clear();
    }

    pub(super) fn reset(&mut self) {
        self.close();
        self.rows.clear();
        self.selected = 0;
        self.scroll_offset = 0;
    }

    pub(super) fn set_error(&mut self, msg: String) {
        self.error = Some(msg);
    }

    pub(super) fn clear_error(&mut self) {
        self.error = None;
    }

    pub(super) fn rebuild_rows(&mut self, fs: &dyn WorkspaceFs) {
        self.rebuild_rows_probing(fs, None);
    }

    fn rebuild_rows_probing(
        &mut self,
        fs: &dyn WorkspaceFs,
        probe_dir: Option<&Path>,
    ) -> Option<bool> {
        let selected_path = self.rows.get(self.selected).map(|row| row.path.clone());
        let scan = collect_explorer_rows(fs, &self.root, &self.expanded, probe_dir);
        self.rows = scan.rows;
        self.error = scan.error;
        if let Some(path) = selected_path
            && let Some(idx) = self.rows.iter().position(|r| r.path == path)
        {
            self.selected = idx;
        }
        if self.rows.is_empty() {
            self.selected = 0;
            self.scroll_offset = 0;
        } else {
            self.selected = self.selected.min(self.rows.len() - 1);
        }
        scan.probe_ok
    }

    fn move_selection(&mut self, direction: ExplorerMove) {
        self.error = None;
        let len = self.rows.len();
        if len == 0 {
            return;
        }
        self.selected = match direction {
            ExplorerMove::Next => self.selected.saturating_add(1).min(len - 1),
            ExplorerMove::Prev => self.selected.saturating_sub(1),
        };
    }

    fn activate_selection(&mut self, fs: &dyn WorkspaceFs) -> ExplorerAction {
        self.error = None;
        let Some(row) = self.rows.get(self.selected) else {
            return ExplorerAction::None;
        };
        match row.kind {
            EntryKind::Dir { .. } => {
                if self.expanded.remove(&row.path) {
                    self.rebuild_rows(fs);
                    return ExplorerAction::None;
                }
                let path = row.path.clone();
                self.expanded.insert(path.clone());
                match self.rebuild_rows_probing(fs, Some(&path)) {
                    Some(true) => {}
                    Some(false) => {
                        self.expanded.remove(&path);
                    }
                    None => {
                        if let Err(err) = fs.read_dir(&path) {
                            self.expanded.remove(&path);
                            self.error = Some(format!("Read dir failed: {err}"));
                        }
                    }
                }
                ExplorerAction::None
            }
            EntryKind::File => ExplorerAction::OpenFile(row.path.clone()),
        }
    }

    fn collapse_selection(&mut self, fs: &dyn WorkspaceFs) {
        self.error = None;
        let Some(row) = self.rows.get(self.selected) else {
            return;
        };
        if matches!(row.kind, EntryKind::Dir { expanded: true }) {
            self.expanded.remove(&row.path);
            self.rebuild_rows(fs);
            return;
        }
        let depth = row.depth;
        if depth > 0
            && let Some(parent_idx) = self.rows[..self.selected]
                .iter()
                .rposition(|r| r.is_dir() && r.depth < depth)
        {
            self.selected = parent_idx;
        }
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent, fs: &dyn WorkspaceFs) -> ExplorerAction {
        if let Some(toggle) = self.leader.step(&key) {
            if toggle {
                self.close();
                return ExplorerAction::Close;
            }
            return ExplorerAction::None;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.close();
                ExplorerAction::Close
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.move_selection(ExplorerMove::Next);
                ExplorerAction::None
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.move_selection(ExplorerMove::Prev);
                ExplorerAction::None
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.error = None;
                self.selected = 0;
                ExplorerAction::None
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.error = None;
                if !self.rows.is_empty() {
                    self.selected = self.rows.len() - 1;
                }
                ExplorerAction::None
            }
            KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right => self.activate_selection(fs),
            KeyCode::Char('h') | KeyCode::Left => {
                self.collapse_selection(fs);
                ExplorerAction::None
            }
            KeyCode::Char('r') => {
                self.rebuild_rows(fs);
                ExplorerAction::None
            }
            _ => ExplorerAction::None,
        }
    }

    fn list_height_for(&self, inner: Rect) -> u16 {
        if self.error.is_some() {
            inner.height.saturating_sub(1)
        } else {
            inner.height
        }
    }

    pub(super) fn prepare_frame(&mut self, area: Rect) {
        let Some((_, inner)) = explorer_rects(area) else {
            return;
        };
        let list_height = usize::from(self.list_height_for(inner));
        self.scroll_offset = clamped_scroll_offset(
            self.selected,
            self.scroll_offset,
            self.rows.len(),
            list_height,
        );
    }

    pub(super) fn draw(&self, frame: &mut Frame, area: Rect) {
        frame.render_widget(Block::default().style(Style::default().bg(theme::BG)), area);
        let Some((card, inner)) = explorer_rects(area) else {
            return;
        };

        let root_name = self
            .root
            .file_name()
            .filter(|n| !n.is_empty())
            .map(|n| n.to_string_lossy())
            .unwrap_or_else(|| self.root.to_string_lossy());

        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme::BORDER_FOCUS))
            .title(Line::from(vec![
                Span::styled(
                    "  Explorer ",
                    Style::default()
                        .fg(theme::ACCENT_BRIGHT)
                        .bg(theme::SURFACE)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    "· ",
                    Style::default().fg(theme::TEXT_MUTED).bg(theme::SURFACE),
                ),
                Span::styled(
                    root_name,
                    Style::default().fg(theme::TEXT_MUTED).bg(theme::SURFACE),
                ),
                Span::styled(
                    " ",
                    Style::default().fg(theme::TEXT_MUTED).bg(theme::SURFACE),
                ),
            ]))
            .style(Style::default().bg(theme::SURFACE));
        frame.render_widget(block, card);

        let inner_width = usize::from(inner.width);
        let list_height_u16 = self.list_height_for(inner);
        let list_height = usize::from(list_height_u16);
        let selected = self.selected;
        let start =
            clamped_scroll_offset(selected, self.scroll_offset, self.rows.len(), list_height);

        if list_height > 0 {
            let mut lines: Vec<Line> = Vec::with_capacity(list_height);
            if self.rows.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  No files here",
                    Style::default()
                        .fg(theme::TEXT_DIM)
                        .bg(theme::SURFACE)
                        .add_modifier(Modifier::ITALIC),
                )));
            } else {
                for (idx, row) in self.rows.iter().enumerate().skip(start).take(list_height) {
                    let is_selected = idx == selected;
                    let row_bg = if is_selected {
                        theme::SELECTION_BG
                    } else {
                        theme::SURFACE
                    };
                    let lead = if is_selected { "▌ " } else { "  " };
                    let indent = spaces(row.depth.saturating_mul(2));
                    let is_dir = row.is_dir();
                    let marker = match row.kind {
                        EntryKind::Dir { expanded: true } => "▾ ",
                        EntryKind::Dir { expanded: false } => "▸ ",
                        EntryKind::File => "· ",
                    };
                    let marker_style = if is_dir {
                        Style::default()
                            .fg(if is_selected {
                                theme::ACCENT_BRIGHT
                            } else {
                                theme::CYAN
                            })
                            .bg(row_bg)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                            .fg(if is_selected {
                                theme::TEXT
                            } else {
                                theme::TEXT_DIM
                            })
                            .bg(row_bg)
                    };
                    let name_style = if is_selected {
                        Style::default()
                            .fg(theme::TEXT_BRIGHT)
                            .bg(row_bg)
                            .add_modifier(Modifier::BOLD)
                    } else if is_dir {
                        Style::default().fg(theme::TEXT).bg(row_bg)
                    } else {
                        Style::default().fg(theme::TEXT_MUTED).bg(row_bg)
                    };
                    let used = lead.width() + indent.width() + marker.width() + row.name.width();
                    let pad = inner_width.saturating_sub(used);
                    lines.push(Line::from(vec![
                        Span::styled(
                            lead,
                            Style::default()
                                .fg(if is_selected {
                                    theme::ACCENT_BRIGHT
                                } else {
                                    row_bg
                                })
                                .bg(row_bg)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(indent, Style::default().fg(theme::BORDER).bg(row_bg)),
                        Span::styled(marker, marker_style),
                        Span::styled(row.name.as_str(), name_style),
                        Span::styled(spaces(pad), Style::default().bg(row_bg)),
                    ]));
                }
            }
            let list_area = Rect::new(inner.x, inner.y, inner.width, list_height_u16);
            let list = Paragraph::new(lines).style(Style::default().bg(theme::SURFACE));
            frame.render_widget(list, list_area);
        }

        if let Some(ref err) = self.error {
            let max_w = inner_width;
            let prefix = " ✖ ";
            let (shown_prefix, _) = prefix.unicode_truncate(max_w);
            let sanitized: Cow<'_, str> = if err.chars().any(|c| c.is_control()) {
                Cow::Owned(
                    err.chars()
                        .map(|c| if c.is_control() { ' ' } else { c })
                        .collect(),
                )
            } else {
                Cow::Borrowed(err.as_str())
            };
            let (shown, _) = sanitized.as_ref().unicode_truncate(max_w.saturating_sub(3));
            let err_area = Rect::new(inner.x, inner.y + inner.height - 1, inner.width, 1);
            let paragraph = Paragraph::new(Line::from(vec![
                Span::styled(
                    shown_prefix,
                    Style::default().fg(theme::RED).bg(theme::SURFACE),
                ),
                Span::styled(shown, Style::default().fg(theme::RED).bg(theme::SURFACE)),
            ]))
            .style(Style::default().bg(theme::SURFACE));
            frame.render_widget(paragraph, err_area);
        }
    }
}

impl App {
    pub(super) fn open_file_explorer(&mut self) {
        self.explorer.open(&*self.fs);
        self.refresh_git_branch();
    }

    pub(super) fn handle_explorer_key(&mut self, key: KeyEvent) {
        match self.explorer.handle_key(key, &*self.fs) {
            ExplorerAction::None => {}
            ExplorerAction::Close => {
                self.explorer.close();
            }
            ExplorerAction::OpenFile(path) => {
                let result = match path.to_str() {
                    Some(path_str) => self
                        .open_file_in_tab(path_str, OpenMode::ExistingOnly)
                        .map_err(|err| format!("Open failed: {err}")),
                    None => Err("Open failed: path contains invalid UTF-8".to_string()),
                };
                match result {
                    Ok(()) => {
                        self.explorer.clear_error();
                        self.explorer.close();
                    }
                    Err(msg) => {
                        self.explorer.set_error(msg.clone());
                        if let Some(ws) = self.editor_mut() {
                            ws.active_mut().lsp_status_message = Some((msg, MessageType::Error));
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{MemoryFs, TempDir};
    use crossterm::event::KeyModifiers;
    use ratatui::{Terminal, backend::TestBackend};
    use std::fs;
    use std::sync::mpsc;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn buffer_row_text(buf: &ratatui::buffer::Buffer, y: u16, x_start: u16, width: u16) -> String {
        (x_start..x_start + width)
            .map(|x| buf[(x, y)].symbol())
            .collect()
    }

    #[test]
    fn standalone_explorer_uses_memory_fs_for_navigation_and_actions() {
        let mem = MemoryFs::with_cwd("/project");
        mem.add_file("/project/sub/child.txt", "child\n");
        mem.add_file("/project/a.txt", "a\n");
        mem.add_file("/project/b.txt", "b\n");

        let mut explorer = FileExplorer::default();
        assert!(explorer.root.as_os_str().is_empty());
        explorer.open(&mem);
        assert!(explorer.open);
        assert_eq!(explorer.root, PathBuf::from("/project"));

        // Directories sort before files.
        assert_eq!(explorer.rows[0].name, "sub");
        assert!(explorer.rows[0].is_dir());
        assert_eq!(explorer.rows[1].name, "a.txt");
        assert_eq!(explorer.rows[2].name, "b.txt");

        // Expand `sub`, select `child.txt`, verify OpenFile action.
        assert_eq!(
            explorer.handle_key(key(KeyCode::Enter), &mem),
            ExplorerAction::None
        );
        assert!(explorer.rows[0].is_expanded());
        assert_eq!(explorer.rows[1].name, "child.txt");
        assert_eq!(explorer.rows[1].depth, 1);

        explorer.handle_key(key(KeyCode::Char('j')), &mem);
        let action = explorer.handle_key(key(KeyCode::Enter), &mem);
        assert_eq!(
            action,
            ExplorerAction::OpenFile(PathBuf::from("/project/sub/child.txt"))
        );

        // Leader toggle `<Space>e` closes explorer.
        assert_eq!(
            explorer.handle_key(key(KeyCode::Char(' ')), &mem),
            ExplorerAction::None
        );
        assert!(explorer.open);
        assert_eq!(
            explorer.handle_key(key(KeyCode::Char('e')), &mem),
            ExplorerAction::Close
        );
        assert!(!explorer.open);
    }

    #[test]
    fn symlink_to_directory_is_detected_as_dir_and_expands() {
        let mem = MemoryFs::with_cwd("/ws");
        mem.add_file("/ws/real_sub/nested.txt", "hello\n");
        mem.add_symlink("/ws/link_sub", "/ws/real_sub");
        mem.add_symlink("/ws/broken_link", "/ws/does_not_exist");

        let mut explorer = FileExplorer::default();
        explorer.open(&mem);

        let link_idx = explorer
            .rows
            .iter()
            .position(|r| r.name == "link_sub")
            .expect("link_sub row should exist");
        assert!(
            explorer.rows[link_idx].is_dir(),
            "directory symlink should be detected as is_dir() == true"
        );
        let broken_row = explorer
            .rows
            .iter()
            .find(|r| r.name == "broken_link")
            .expect("broken_link row should exist");
        assert!(
            !broken_row.is_dir(),
            "broken symlink should safely fall back to is_dir() == false"
        );

        // Expand the symlinked directory and verify its child appears at depth 1.
        explorer.selected = link_idx;
        explorer.handle_key(key(KeyCode::Enter), &mem);
        assert!(explorer.error.is_none());
        let link_row = explorer.rows.iter().find(|r| r.name == "link_sub").unwrap();
        assert!(link_row.is_expanded());
        assert!(
            explorer.rows.iter().any(|r| r.name == "nested.txt"
                && r.depth == 1
                && r.path == Path::new("/ws/link_sub/nested.txt")),
            "expanding directory symlink should show its children"
        );

        // Also expand the real sibling directory at the same time (DAG, not a cycle).
        let real_idx = explorer
            .rows
            .iter()
            .position(|r| r.name == "real_sub")
            .unwrap();
        explorer.selected = real_idx;
        explorer.handle_key(key(KeyCode::Enter), &mem);
        assert!(explorer.error.is_none());
        assert!(
            explorer.rows.iter().any(|r| r.name == "nested.txt"
                && r.depth == 1
                && r.path == Path::new("/ws/real_sub/nested.txt")),
            "real sibling directory should also expand cleanly"
        );
    }

    #[test]
    fn symlink_cycle_terminates_safely_without_infinite_recursion() {
        let mem = MemoryFs::with_cwd("/ws");
        mem.add_file("/ws/sub/leaf.txt", "leaf\n");
        mem.add_symlink("/ws/loop_root", "/ws");
        mem.add_symlink("/ws/sub/back_to_root", "/ws");
        mem.add_symlink("/ws/sub/back_to_sub", "/ws/sub");

        let root = PathBuf::from("/ws");
        let loop_root = root.join("loop_root");
        let sub = root.join("sub");
        let back_to_root = sub.join("back_to_root");
        let back_to_sub = sub.join("back_to_sub");

        let mut expanded = HashSet::new();
        expanded.insert(loop_root.clone());
        expanded.insert(sub.clone());
        expanded.insert(back_to_root.clone());
        expanded.insert(back_to_sub.clone());
        expanded.insert(loop_root.join("loop_root"));
        expanded.insert(back_to_sub.join("back_to_sub"));

        let scan = collect_explorer_rows(&mem, &root, &expanded, None);
        assert!(scan.error.is_none());
        assert!(scan.rows.iter().any(|r| r.path == loop_root && r.is_dir()));
        assert!(scan.rows.iter().any(|r| r.path == sub && r.is_dir()));
        assert!(
            scan.rows
                .iter()
                .any(|r| r.path == back_to_root && r.is_dir())
        );
        assert!(
            scan.rows
                .iter()
                .any(|r| r.path == back_to_sub && r.is_dir())
        );
        assert!(
            scan.rows
                .iter()
                .any(|r| r.path == sub.join("leaf.txt") && r.depth == 1)
        );
        assert!(
            !scan.rows.iter().any(|r| r.depth >= 2),
            "symlink cycles pointing to ancestor directories must not recurse: {:?}",
            scan.rows
                .iter()
                .map(|r| (&r.path, r.depth))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn navigation_collapse_and_refresh_clear_explorer_error() {
        let mem = MemoryFs::with_cwd("/ws");
        mem.add_file("/ws/sub/child.txt", "child\n");
        mem.add_file("/ws/a.txt", "a\n");
        mem.add_file("/ws/b.txt", "b\n");

        let mut explorer = FileExplorer::default();
        explorer.open(&mem);

        // j clears error
        explorer.set_error("stale error".to_string());
        explorer.handle_key(key(KeyCode::Char('j')), &mem);
        assert!(explorer.error.is_none());

        // k clears error
        explorer.set_error("stale error".to_string());
        explorer.handle_key(key(KeyCode::Char('k')), &mem);
        assert!(explorer.error.is_none());

        // Down / Up / g / G clear error
        for code in [
            KeyCode::Down,
            KeyCode::Up,
            KeyCode::Char('G'),
            KeyCode::Char('g'),
        ] {
            explorer.set_error("stale error".to_string());
            explorer.handle_key(key(code), &mem);
            assert!(explorer.error.is_none(), "{code:?} should clear error");
        }

        // Expand `sub`, then collapse with `h` clears error
        let sub_idx = explorer.rows.iter().position(|r| r.name == "sub").unwrap();
        explorer.selected = sub_idx;
        explorer.set_error("stale error".to_string());
        explorer.handle_key(key(KeyCode::Enter), &mem);
        assert!(explorer.error.is_none());
        assert!(explorer.rows[sub_idx].is_expanded());

        explorer.set_error("stale error".to_string());
        explorer.handle_key(key(KeyCode::Char('h')), &mem);
        assert!(explorer.error.is_none());
        assert!(!explorer.rows[sub_idx].is_expanded());

        // `h` on non-expanded row also clears error
        explorer.set_error("stale error".to_string());
        explorer.handle_key(key(KeyCode::Char('h')), &mem);
        assert!(explorer.error.is_none());

        // `r` refresh clears error
        explorer.set_error("stale error".to_string());
        explorer.handle_key(key(KeyCode::Char('r')), &mem);
        assert!(explorer.error.is_none());
    }

    #[test]
    fn draw_file_explorer_with_error_reserves_bottom_row_and_truncates_error() {
        let mut explorer = FileExplorer {
            open: true,
            root: PathBuf::from("/tmp/explorer-draw-test"),
            rows: (0..5)
                .map(|i| ExplorerRow {
                    path: PathBuf::from(format!("/tmp/explorer-draw-test/file{i}.txt")),
                    name: format!("file{i}.txt"),
                    depth: 0,
                    kind: EntryKind::File,
                })
                .collect(),
            // Select the very last entry so scrolling must account for the reserved error row.
            selected: 4,
            error: Some(
                "Open failed:\npermission denied on a very long filename that must truncate"
                    .to_string(),
            ),
            ..FileExplorer::default()
        };

        // area = 26x9 -> card = 24x7 at (1,1) -> inner = 22x5 at (2,2)
        // With error present: list_height = 4 (rows y=2..6), error bar at y=6.
        let mut terminal = Terminal::new(TestBackend::new(26, 9)).unwrap();
        terminal
            .draw(|frame| {
                let area = frame.area();
                explorer.draw(frame, area);
            })
            .unwrap();

        let buf = terminal.backend().buffer();
        let inner_x = 2;
        let inner_w = 22;

        let visible_rows: Vec<String> = (2..6)
            .map(|y| buffer_row_text(buf, y, inner_x, inner_w))
            .collect();
        assert!(
            visible_rows[0].contains("file1.txt"),
            "expected file1.txt on first visible row, got {:?}",
            visible_rows
        );
        assert!(
            visible_rows[3].contains("file4.txt"),
            "last visible/selected entry file4.txt must not be overwritten by error bar: {:?}",
            visible_rows
        );

        let err_line = buffer_row_text(buf, 6, inner_x, inner_w);
        assert!(
            err_line.starts_with(" ✖ Open failed: permis"),
            "expected truncated & sanitized error line within inner.width, got {err_line:?}"
        );
        assert!(
            !err_line.contains('\n'),
            "control characters in error text must be sanitized"
        );
        assert_eq!(
            err_line.width(),
            inner_w as usize,
            "error bar must stay within inner.width"
        );
        // Right card border at x=24 must remain intact.
        assert_eq!(buf[(24, 6)].symbol(), "│");

        // Edge case: tiny width (inner.width == 2 < 3) and inner.height == 1 with error must not panic.
        explorer.open = true;
        let mut tiny_terminal = Terminal::new(TestBackend::new(6, 5)).unwrap();
        tiny_terminal
            .draw(|frame| {
                let area = frame.area();
                explorer.draw(frame, area);
            })
            .unwrap();
        let tiny_buf = tiny_terminal.backend().buffer();
        assert_eq!(tiny_buf[(4, 2)].symbol(), "│");
    }

    #[test]
    fn unreadable_directory_surfaces_read_dir_error() {
        let mem = MemoryFs::with_cwd("/ws");
        mem.add_dir("/ws/locked");
        mem.mark_unreadable("/ws/locked");

        let mut explorer = FileExplorer::default();
        explorer.open(&mem);
        assert!(explorer.error.is_none());

        let locked_idx = explorer
            .rows
            .iter()
            .position(|r| r.name == "locked")
            .expect("locked dir should be listed");
        explorer.selected = locked_idx;
        explorer.handle_key(key(KeyCode::Enter), &mem);

        let err = explorer
            .error
            .as_deref()
            .expect("expanding unreadable dir should set explorer.error");
        assert!(
            err.starts_with("Read dir failed:"),
            "unexpected error message: {err:?}"
        );
        assert!(
            !explorer.expanded.contains(&PathBuf::from("/ws/locked")),
            "unreadable directory should not stay marked expanded"
        );
    }

    #[test]
    fn nonexistent_directory_surfaces_read_dir_error() {
        let dir = TempDir::new("explorer-nonexistent");
        let sub = dir.join("vanished");
        fs::create_dir_all(&sub).unwrap();

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(80, 24, rx);
        app.explorer.root = dir.path().to_path_buf();
        app.open_file_explorer();
        assert!(app.explorer.error.is_none());

        // Remove the directory externally, then try to expand the stale row.
        fs::remove_dir_all(&sub).unwrap();
        let sub_idx = app
            .explorer
            .rows
            .iter()
            .position(|r| r.name == "vanished")
            .unwrap();
        app.explorer.selected = sub_idx;
        app.handle_explorer_key(key(KeyCode::Enter));
        assert!(
            app.explorer
                .error
                .as_deref()
                .is_some_and(|e| e.starts_with("Read dir failed:")),
            "expected Read dir failed error, got {:?}",
            app.explorer.error
        );
        assert!(
            !app.explorer.rows.iter().any(|r| r.name == "vanished"),
            "stale deleted directory row should be pruned on rebuild"
        );

        // Also verify rebuilding when root itself does not exist surfaces an error.
        app.explorer.root = dir.join("missing_root");
        app.explorer.rebuild_rows(&*app.fs);
        assert!(
            app.explorer
                .error
                .as_deref()
                .is_some_and(|e| e.starts_with("Read dir failed:")),
            "expected Read dir failed error for missing root, got {:?}",
            app.explorer.error
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_file_path_surfaces_clear_utf8_error() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let dir = TempDir::new("explorer-non-utf8");
        let bad_name = OsStr::from_bytes(b"bad_\xff.txt");
        let bad_path = dir.join(bad_name);
        if fs::write(&bad_path, "bytes\n").is_err() {
            // Filesystem rejects non-UTF-8 filenames; skip gracefully.
            return;
        }

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(80, 24, rx);
        app.explorer.root = dir.path().to_path_buf();
        app.open_file_explorer();

        let idx = app
            .explorer
            .rows
            .iter()
            .position(|r| r.path == bad_path)
            .expect("non-UTF-8 file should be listed in explorer");
        app.explorer.selected = idx;
        app.handle_explorer_key(key(KeyCode::Enter));

        assert_eq!(
            app.explorer.error.as_deref(),
            Some("Open failed: path contains invalid UTF-8")
        );
    }

    fn selected_visual_row(buf: &ratatui::buffer::Buffer, inner: Rect) -> Option<(usize, String)> {
        (0..inner.height).find_map(|offset| {
            let text = buffer_row_text(buf, inner.y + offset, inner.x, inner.width);
            text.starts_with("▌ ")
                .then_some((usize::from(offset), text))
        })
    }

    #[test]
    fn moving_up_at_top_and_down_at_bottom_does_not_teleport_cursor() {
        let mem = MemoryFs::with_cwd("/ws");
        for i in 0..14 {
            mem.add_file(format!("/ws/file_{i:02}.txt"), "x\n");
        }

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(60, 11, rx);
        app.set_fs(mem);
        app.explorer.root = PathBuf::from("/ws");
        app.open_file_explorer();

        // Init screen explorer at height 11 -> card height 9 -> inner height 7 (y=2..9, x=2..).
        let explorer_width =
            crate::app::layout::explorer_width_for(60, crate::app::layout::INIT_MIN_CONTENT_WIDTH);
        let inner = Rect::new(2, 2, explorer_width - 4, 7);

        // At top (file_00.txt), moving up must stay on the first visible line instead of
        // teleporting to the last visible line.
        app.handle_explorer_key(key(KeyCode::Up));
        let buf = app.render_to_buffer();
        let (vis_row, text) = selected_visual_row(&buf, inner).expect("selected row visible");
        assert_eq!(
            vis_row, 0,
            "up at top must stay on first visible row: {text:?}"
        );
        assert!(
            text.contains("file_00.txt"),
            "expected file_00.txt, got {text:?}"
        );

        app.handle_explorer_key(key(KeyCode::Char('k')));
        let buf = app.render_to_buffer();
        let (vis_row, text) = selected_visual_row(&buf, inner).expect("selected row visible");
        assert_eq!(
            vis_row, 0,
            "k at top must stay on first visible row: {text:?}"
        );
        assert!(
            text.contains("file_00.txt"),
            "expected file_00.txt, got {text:?}"
        );

        // Inverse: jump to bottom (file_13.txt); moving down must stay on the last visible line
        // instead of teleporting to the first visible line.
        app.handle_explorer_key(key(KeyCode::Char('G')));
        let _ = app.render_to_buffer();
        app.handle_explorer_key(key(KeyCode::Down));
        let buf = app.render_to_buffer();
        let (vis_row, text) = selected_visual_row(&buf, inner).expect("selected row visible");
        assert_eq!(
            vis_row, 6,
            "down at bottom must stay on last visible row: {text:?}"
        );
        assert!(
            text.contains("file_13.txt"),
            "expected file_13.txt, got {text:?}"
        );

        app.handle_explorer_key(key(KeyCode::Char('j')));
        let buf = app.render_to_buffer();
        let (vis_row, text) = selected_visual_row(&buf, inner).expect("selected row visible");
        assert_eq!(
            vis_row, 6,
            "j at bottom must stay on last visible row: {text:?}"
        );
        assert!(
            text.contains("file_13.txt"),
            "expected file_13.txt, got {text:?}"
        );
    }

    #[test]
    fn scrolling_up_and_down_moves_cursor_within_visible_page_before_scrolling() {
        let mem = MemoryFs::with_cwd("/ws");
        for i in 0..14 {
            mem.add_file(format!("/ws/file_{i:02}.txt"), "x\n");
        }

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(60, 11, rx);
        app.set_fs(mem);
        app.explorer.root = PathBuf::from("/ws");
        app.open_file_explorer();

        let explorer_width =
            crate::app::layout::explorer_width_for(60, crate::app::layout::INIT_MIN_CONTENT_WIDTH);
        let inner = Rect::new(2, 2, explorer_width - 4, 7);

        // Jump to bottom: visible page is file_07..=file_13, cursor on row 6 (file_13).
        app.handle_explorer_key(key(KeyCode::Char('G')));
        let buf = app.render_to_buffer();
        let (vis_row, text) = selected_visual_row(&buf, inner).expect("selected row visible");
        assert_eq!(vis_row, 6);
        assert!(text.contains("file_13.txt"));

        // Moving up 6 times walks the cursor up from visual row 6 -> 5 -> 4 -> 3 -> 2 -> 1 -> 0
        // without scrolling the viewport yet.
        for (expected_vis, expected_file) in [
            (5, "file_12.txt"),
            (4, "file_11.txt"),
            (3, "file_10.txt"),
            (2, "file_09.txt"),
            (1, "file_08.txt"),
            (0, "file_07.txt"),
        ] {
            app.handle_explorer_key(key(KeyCode::Up));
            let buf = app.render_to_buffer();
            let (vis_row, text) = selected_visual_row(&buf, inner).expect("selected row visible");
            assert_eq!(
                vis_row, expected_vis,
                "moving up inside visible page should land on row {expected_vis}, got {vis_row}: {text:?}"
            );
            assert!(
                text.contains(expected_file),
                "expected {expected_file}, got {text:?}"
            );
        }

        // Now at top of visible page (file_07 at visual row 0): moving up scrolls the viewport
        // up by one row and keeps the cursor on visual row 0 (file_06), NOT the last visible line.
        app.handle_explorer_key(key(KeyCode::Up));
        let buf = app.render_to_buffer();
        let (vis_row, text) = selected_visual_row(&buf, inner).expect("selected row visible");
        assert_eq!(
            vis_row, 0,
            "scrolling up past top of visible page must keep cursor on row 0: {text:?}"
        );
        assert!(
            text.contains("file_06.txt"),
            "expected file_06.txt, got {text:?}"
        );

        // Inverse: moving down 6 times walks the cursor down visual row 0 -> 1 -> 2 -> 3 -> 4 -> 5 -> 6
        // (file_07..=file_12) without scrolling, then scrolls down by one on file_13.
        for (expected_vis, expected_file) in [
            (1, "file_07.txt"),
            (2, "file_08.txt"),
            (3, "file_09.txt"),
            (4, "file_10.txt"),
            (5, "file_11.txt"),
            (6, "file_12.txt"),
        ] {
            app.handle_explorer_key(key(KeyCode::Down));
            let buf = app.render_to_buffer();
            let (vis_row, text) = selected_visual_row(&buf, inner).expect("selected row visible");
            assert_eq!(
                vis_row, expected_vis,
                "moving down inside visible page should land on row {expected_vis}, got {vis_row}: {text:?}"
            );
            assert!(
                text.contains(expected_file),
                "expected {expected_file}, got {text:?}"
            );
        }

        app.handle_explorer_key(key(KeyCode::Down));
        let buf = app.render_to_buffer();
        let (vis_row, text) = selected_visual_row(&buf, inner).expect("selected row visible");
        assert_eq!(
            vis_row, 6,
            "scrolling down past bottom of visible page must keep cursor on last visible row: {text:?}"
        );
        assert!(
            text.contains("file_13.txt"),
            "expected file_13.txt, got {text:?}"
        );
    }

    #[test]
    fn editor_explorer_scrolls_smoothly_and_clamps_after_collapse() {
        let mem = MemoryFs::with_cwd("/ws");
        for i in 0..6 {
            mem.add_file(format!("/ws/dir_a/child_{i:02}.txt"), "a\n");
        }
        for i in 0..6 {
            mem.add_file(format!("/ws/dir_b/child_{i:02}.txt"), "b\n");
        }
        for i in 0..5 {
            mem.add_file(format!("/ws/root_{i:02}.txt"), "r\n");
        }

        let (_tx, rx) = mpsc::channel();
        let mut app =
            App::with_viewport("hello\n", 80, 9, false, "/ws/root_00.txt".to_string(), rx);
        app.set_fs(mem);
        app.explorer.root = PathBuf::from("/ws");
        app.open_file_explorer();

        // Viewport height 9 -> explorer height 9 -> card 7 -> inner height 5.
        let exp_area = app
            .current_editor_layout()
            .explorer
            .expect("explorer should be visible in editor layout");
        let (_, inner) = explorer_rects(exp_area).expect("explorer inner rect");
        assert_eq!(inner.height, 5);

        // Expand `dir_a` (row 0) and `dir_b` (now row 7): total 2 + 6 + 6 + 5 = 19 rows.
        app.handle_explorer_key(key(KeyCode::Enter));
        app.explorer.selected = 7;
        app.handle_explorer_key(key(KeyCode::Enter));
        assert_eq!(app.explorer.rows.len(), 19);

        // Jump to bottom (`root_04.txt`), then move up into the visible page.
        app.handle_explorer_key(key(KeyCode::Char('G')));
        let buf = app.render_to_buffer();
        let (vis_row, text) = selected_visual_row(&buf, inner).expect("selected row visible");
        assert_eq!(vis_row, 4);
        assert!(text.contains("root_04.txt"));

        app.handle_explorer_key(key(KeyCode::Char('k')));
        let buf = app.render_to_buffer();
        let (vis_row, text) = selected_visual_row(&buf, inner).expect("selected row visible");
        assert_eq!(vis_row, 3);
        assert!(text.contains("root_03.txt"));

        // Collapse `dir_b` while scrolled down so row count shrinks below previous scroll_offset + height.
        app.explorer.selected = 7; // dir_b
        let _ = app.render_to_buffer();
        app.handle_explorer_key(key(KeyCode::Char('h')));
        assert_eq!(app.explorer.rows.len(), 13);
        let buf = app.render_to_buffer();
        let (vis_row, text) = selected_visual_row(&buf, inner).expect("selected row visible");
        assert_eq!(vis_row, 0);
        assert!(text.contains("dir_b"));
        let last_visible = buffer_row_text(&buf, inner.y + 4, inner.x, inner.width);
        assert!(
            last_visible.contains("root_03.txt"),
            "expected no blank trailing rows after collapse, got {last_visible:?}"
        );
    }
}
