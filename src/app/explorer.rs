use std::{borrow::Cow, collections::HashSet, fs, path::Path};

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

use super::{tabs::OpenMode, *};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExplorerMove {
    Next,
    Prev,
}

struct ExplorerScan {
    rows: Vec<ExplorerRow>,
    error: Option<String>,
    probe_ok: Option<bool>,
}

fn collect_explorer_rows(
    root: &Path,
    expanded: &HashSet<PathBuf>,
    probe_dir: Option<&Path>,
) -> ExplorerScan {
    struct Collector<'a> {
        expanded: &'a HashSet<PathBuf>,
        probe_dir: Option<&'a Path>,
        ancestors: HashSet<PathBuf>,
        rows: Vec<ExplorerRow>,
        error: Option<String>,
        probe_ok: Option<bool>,
    }

    impl Collector<'_> {
        fn visit(&mut self, dir: &Path, depth: usize) {
            let canonical = fs::canonicalize(dir).ok();
            if let Some(ref canon) = canonical
                && !self.ancestors.insert(canon.clone())
            {
                return;
            }
            let read_dir_res = fs::read_dir(dir);
            if self.probe_dir == Some(dir) {
                self.probe_ok = Some(read_dir_res.is_ok());
            }
            match read_dir_res {
                Ok(read_dir) => {
                    let mut entries = Vec::new();
                    for entry_res in read_dir {
                        match entry_res {
                            Ok(entry) => {
                                let path = entry.path();
                                let is_dir =
                                    fs::metadata(&path).map(|m| m.is_dir()).unwrap_or(false);
                                let name = entry.file_name().to_string_lossy().into_owned();
                                let sort_key = name.to_lowercase();
                                entries.push((path, name, is_dir, sort_key));
                            }
                            Err(err) => {
                                if self.error.is_none() {
                                    self.error = Some(format!("Read dir failed: {err}"));
                                }
                            }
                        }
                    }
                    entries.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.3.cmp(&b.3)));
                    for (path, name, is_dir, _) in entries {
                        let is_expanded = is_dir && self.expanded.contains(&path);
                        self.rows.push(ExplorerRow {
                            path: path.clone(),
                            name,
                            depth,
                            is_dir,
                            expanded: is_expanded,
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
        self.rebuild_explorer_rows_probing(None);
    }

    fn rebuild_explorer_rows_probing(&mut self, probe_dir: Option<&Path>) -> Option<bool> {
        let selected_path = self
            .explorer
            .rows
            .get(self.explorer.selected)
            .map(|row| row.path.clone());
        let scan = collect_explorer_rows(&self.explorer.root, &self.explorer.expanded, probe_dir);
        self.explorer.rows = scan.rows;
        self.explorer.error = scan.error;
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
        scan.probe_ok
    }

    fn move_explorer_selection(&mut self, direction: ExplorerMove) {
        self.explorer.error = None;
        let len = self.explorer.rows.len();
        if len == 0 {
            return;
        }
        self.explorer.selected = match direction {
            ExplorerMove::Next => (self.explorer.selected + 1) % len,
            ExplorerMove::Prev => (self.explorer.selected + len - 1) % len,
        };
    }

    fn activate_explorer_selection(&mut self) {
        self.explorer.error = None;
        let selected = self.explorer.selected;
        let Some(row) = self.explorer.rows.get(selected) else {
            return;
        };
        if row.is_dir {
            if self.explorer.expanded.remove(&row.path) {
                self.rebuild_explorer_rows();
                return;
            }
            let path = row.path.clone();
            self.explorer.expanded.insert(path.clone());
            match self.rebuild_explorer_rows_probing(Some(&path)) {
                Some(true) => {}
                Some(false) => {
                    self.explorer.expanded.remove(&path);
                }
                None => {
                    if let Err(err) = fs::read_dir(&path) {
                        self.explorer.expanded.remove(&path);
                        self.explorer.error = Some(format!("Read dir failed: {err}"));
                    }
                }
            }
            return;
        }
        // Temporarily take `path` out so `open_file_in_tab` can borrow `&mut self` without cloning;
        // `open_file_in_tab` does not modify `self.explorer.rows`.
        let path = std::mem::take(&mut self.explorer.rows[selected].path);
        let result = match path.to_str() {
            Some(path_str) => self.open_file_in_tab(path_str, OpenMode::ExistingOnly),
            None => {
                self.explorer.rows[selected].path = path;
                let msg = "Open failed: path contains invalid UTF-8".to_string();
                self.explorer.error = Some(msg.clone());
                if !self.documents.is_empty() {
                    self.active_file_mut().lsp_status_message = Some((msg, MessageType::Error));
                }
                return;
            }
        };
        self.explorer.rows[selected].path = path;
        match result {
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
        self.explorer.error = None;
        let Some(row) = self.explorer.rows.get(self.explorer.selected) else {
            return;
        };
        if row.is_dir && row.expanded {
            self.explorer.expanded.remove(&row.path);
            self.rebuild_explorer_rows();
            return;
        }
        let depth = row.depth;
        if depth > 0
            && let Some(parent_idx) = self.explorer.rows[..self.explorer.selected]
                .iter()
                .rposition(|r| r.is_dir && r.depth < depth)
        {
            self.explorer.selected = parent_idx;
        }
    }

    pub(super) fn handle_explorer_key(&mut self, key: KeyEvent) {
        if self.explorer.pending_leader {
            self.explorer.pending_leader = false;
            if matches!(key.code, KeyCode::Char('e') | KeyCode::Char('E')) {
                self.close_file_explorer();
            }
            return;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.close_file_explorer();
            }
            KeyCode::Char(' ')
                if !key
                    .modifiers
                    .contains(crossterm::event::KeyModifiers::CONTROL)
                    && !key.modifiers.contains(crossterm::event::KeyModifiers::ALT) =>
            {
                self.explorer.pending_leader = true;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.move_explorer_selection(ExplorerMove::Next);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.move_explorer_selection(ExplorerMove::Prev);
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.explorer.error = None;
                self.explorer.selected = 0;
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.explorer.error = None;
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
    }

    pub(super) fn draw_file_explorer(&self, frame: &mut Frame, area: Rect) {
        frame.render_widget(Block::default().style(Style::default().bg(theme::BG)), area);
        if area.width < 6 || area.height < 4 {
            return;
        }

        let card = Rect::new(
            area.x + 1,
            area.y + 1,
            area.width.saturating_sub(2),
            area.height.saturating_sub(2),
        );
        if card.width < 4 || card.height < 3 {
            return;
        }

        let root_name = self
            .explorer
            .root
            .file_name()
            .filter(|n| !n.is_empty())
            .map(|n| n.to_string_lossy())
            .unwrap_or_else(|| self.explorer.root.to_string_lossy());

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

        let inner = Rect::new(
            card.x + 1,
            card.y + 1,
            card.width.saturating_sub(2),
            card.height.saturating_sub(2),
        );
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let inner_height = inner.height as usize;
        let inner_width = inner.width as usize;
        let has_error = self.explorer.error.is_some();
        let list_height = if has_error {
            inner_height.saturating_sub(1)
        } else {
            inner_height
        };
        let selected = self.explorer.selected;
        let start = if list_height == 0 || self.explorer.rows.is_empty() {
            0
        } else if selected >= list_height {
            selected + 1 - list_height
        } else {
            0
        };

        if list_height > 0 {
            let mut lines: Vec<Line> = Vec::with_capacity(list_height);
            if self.explorer.rows.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  No files here",
                    Style::default()
                        .fg(theme::TEXT_DIM)
                        .bg(theme::SURFACE)
                        .add_modifier(Modifier::ITALIC),
                )));
            } else {
                for (idx, row) in self
                    .explorer
                    .rows
                    .iter()
                    .enumerate()
                    .skip(start)
                    .take(list_height)
                {
                    let is_selected = idx == selected;
                    let row_bg = if is_selected {
                        theme::SELECTION_BG
                    } else {
                        theme::SURFACE
                    };
                    let lead = if is_selected { "▌ " } else { "  " };
                    let indent = spaces(row.depth.saturating_mul(2));
                    let marker = if row.is_dir {
                        if row.expanded { "▾ " } else { "▸ " }
                    } else {
                        "· "
                    };
                    let marker_style = if row.is_dir {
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
                    } else if row.is_dir {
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
            let list_area = Rect::new(inner.x, inner.y, inner.width, list_height as u16);
            let list = Paragraph::new(lines).style(Style::default().bg(theme::SURFACE));
            frame.render_widget(list, list_area);
        }

        if let Some(ref err) = self.explorer.error {
            let max_w = inner.width as usize;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use ratatui::{Terminal, backend::TestBackend};
    use std::sync::mpsc;

    fn make_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tuixt-explorer-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn buffer_row_text(buf: &ratatui::buffer::Buffer, y: u16, x_start: u16, width: u16) -> String {
        (x_start..x_start + width)
            .map(|x| buf[(x, y)].symbol())
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn symlink_to_directory_is_detected_as_dir_and_expands() {
        use std::os::unix::fs::symlink;

        let dir = make_temp_dir("symlink-dir");
        let real_sub = dir.join("real_sub");
        fs::create_dir_all(&real_sub).unwrap();
        fs::write(real_sub.join("nested.txt"), "hello\n").unwrap();

        let link_sub = dir.join("link_sub");
        symlink(&real_sub, &link_sub).unwrap();

        let broken_link = dir.join("broken_link");
        symlink(dir.join("does_not_exist"), &broken_link).unwrap();

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(80, 24, rx);
        app.explorer.root = dir.clone();
        app.open_file_explorer();

        let link_idx = app
            .explorer
            .rows
            .iter()
            .position(|r| r.name == "link_sub")
            .expect("link_sub row should exist");
        assert!(
            app.explorer.rows[link_idx].is_dir,
            "directory symlink should be detected as is_dir == true"
        );
        let broken_row = app
            .explorer
            .rows
            .iter()
            .find(|r| r.name == "broken_link")
            .expect("broken_link row should exist");
        assert!(
            !broken_row.is_dir,
            "broken symlink should safely fall back to is_dir == false"
        );

        // Expand the symlinked directory and verify its child appears at depth 1.
        app.explorer.selected = link_idx;
        app.handle_explorer_key(key(KeyCode::Enter));
        assert!(app.explorer.error.is_none());
        let link_row = app
            .explorer
            .rows
            .iter()
            .find(|r| r.name == "link_sub")
            .unwrap();
        assert!(link_row.expanded);
        assert!(
            app.explorer.rows.iter().any(|r| r.name == "nested.txt"
                && r.depth == 1
                && r.path == link_sub.join("nested.txt")),
            "expanding directory symlink should show its children"
        );

        // Also expand the real sibling directory at the same time (DAG, not a cycle).
        let real_idx = app
            .explorer
            .rows
            .iter()
            .position(|r| r.name == "real_sub")
            .unwrap();
        app.explorer.selected = real_idx;
        app.handle_explorer_key(key(KeyCode::Enter));
        assert!(app.explorer.error.is_none());
        assert!(
            app.explorer.rows.iter().any(|r| r.name == "nested.txt"
                && r.depth == 1
                && r.path == real_sub.join("nested.txt")),
            "real sibling directory should also expand cleanly"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_cycle_terminates_safely_without_infinite_recursion() {
        use std::os::unix::fs::symlink;

        let dir = make_temp_dir("symlink-cycle");
        let sub = dir.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("leaf.txt"), "leaf\n").unwrap();

        let loop_root = dir.join("loop_root");
        symlink(&dir, &loop_root).unwrap();

        let back_to_root = sub.join("back_to_root");
        symlink(&dir, &back_to_root).unwrap();

        let back_to_sub = sub.join("back_to_sub");
        symlink(&sub, &back_to_sub).unwrap();

        let mut expanded = HashSet::new();
        expanded.insert(loop_root.clone());
        expanded.insert(sub.clone());
        expanded.insert(back_to_root.clone());
        expanded.insert(back_to_sub.clone());
        // Even if nested cycle paths are present in `expanded`, canonical ancestor tracking stops recursion.
        expanded.insert(loop_root.join("loop_root"));
        expanded.insert(back_to_sub.join("back_to_sub"));

        let scan = collect_explorer_rows(&dir, &expanded, None);
        let (rows, err) = (scan.rows, scan.error);
        assert!(err.is_none());
        assert!(rows.iter().any(|r| r.path == loop_root && r.is_dir));
        assert!(rows.iter().any(|r| r.path == sub && r.is_dir));
        assert!(rows.iter().any(|r| r.path == back_to_root && r.is_dir));
        assert!(rows.iter().any(|r| r.path == back_to_sub && r.is_dir));
        assert!(
            rows.iter()
                .any(|r| r.path == sub.join("leaf.txt") && r.depth == 1)
        );
        assert!(
            !rows.iter().any(|r| r.depth >= 2),
            "symlink cycles pointing to ancestor directories must not recurse: {:?}",
            rows.iter().map(|r| (&r.path, r.depth)).collect::<Vec<_>>()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn navigation_collapse_and_refresh_clear_explorer_error() {
        let dir = make_temp_dir("clear-error");
        let sub = dir.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("child.txt"), "child\n").unwrap();
        fs::write(dir.join("a.txt"), "a\n").unwrap();
        fs::write(dir.join("b.txt"), "b\n").unwrap();

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(80, 24, rx);
        app.explorer.root = dir.clone();
        app.open_file_explorer();

        // j clears error
        app.explorer.error = Some("stale error".to_string());
        app.handle_explorer_key(key(KeyCode::Char('j')));
        assert!(app.explorer.error.is_none());

        // k clears error
        app.explorer.error = Some("stale error".to_string());
        app.handle_explorer_key(key(KeyCode::Char('k')));
        assert!(app.explorer.error.is_none());

        // Down / Up / g / G clear error
        for code in [
            KeyCode::Down,
            KeyCode::Up,
            KeyCode::Char('G'),
            KeyCode::Char('g'),
        ] {
            app.explorer.error = Some("stale error".to_string());
            app.handle_explorer_key(key(code));
            assert!(app.explorer.error.is_none(), "{code:?} should clear error");
        }

        // Expand `sub`, then collapse with `h` clears error
        let sub_idx = app
            .explorer
            .rows
            .iter()
            .position(|r| r.name == "sub")
            .unwrap();
        app.explorer.selected = sub_idx;
        app.explorer.error = Some("stale error".to_string());
        app.handle_explorer_key(key(KeyCode::Enter));
        assert!(app.explorer.error.is_none());
        assert!(app.explorer.rows[sub_idx].expanded);

        app.explorer.error = Some("stale error".to_string());
        app.handle_explorer_key(key(KeyCode::Char('h')));
        assert!(app.explorer.error.is_none());
        assert!(!app.explorer.rows[sub_idx].expanded);

        // `h` on non-expanded row also clears error
        app.explorer.error = Some("stale error".to_string());
        app.handle_explorer_key(key(KeyCode::Char('h')));
        assert!(app.explorer.error.is_none());

        // `r` refresh clears error
        app.explorer.error = Some("stale error".to_string());
        app.handle_explorer_key(key(KeyCode::Char('r')));
        assert!(app.explorer.error.is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn draw_file_explorer_with_error_reserves_bottom_row_and_truncates_error() {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(80, 24, rx);
        app.explorer.open = true;
        app.explorer.root = PathBuf::from("/tmp/explorer-draw-test");
        app.explorer.rows = (0..5)
            .map(|i| ExplorerRow {
                path: PathBuf::from(format!("/tmp/explorer-draw-test/file{i}.txt")),
                name: format!("file{i}.txt"),
                depth: 0,
                is_dir: false,
                expanded: false,
            })
            .collect();
        // Select the very last entry so scrolling must account for the reserved error row.
        app.explorer.selected = 4;
        app.explorer.error = Some(
            "Open failed:\npermission denied on a very long filename that must truncate"
                .to_string(),
        );

        // area = 26x9 -> card = 24x7 at (1,1) -> inner = 22x5 at (2,2)
        // With error present: list_height = 4 (rows y=2..6), error bar at y=6.
        let mut terminal = Terminal::new(TestBackend::new(26, 9)).unwrap();
        terminal
            .draw(|frame| {
                let area = frame.area();
                app.draw_file_explorer(frame, area);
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
        let mut tiny_terminal = Terminal::new(TestBackend::new(6, 5)).unwrap();
        tiny_terminal
            .draw(|frame| {
                let area = frame.area();
                app.draw_file_explorer(frame, area);
            })
            .unwrap();
        let tiny_buf = tiny_terminal.backend().buffer();
        assert_eq!(tiny_buf[(4, 2)].symbol(), "│");
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_directory_surfaces_read_dir_error() {
        use std::os::unix::fs::PermissionsExt;

        // SAFETY: `libc::geteuid` has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let dir = make_temp_dir("unreadable");
        let locked = dir.join("locked");
        fs::create_dir_all(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(80, 24, rx);
        app.explorer.root = dir.clone();
        app.open_file_explorer();
        assert!(app.explorer.error.is_none());

        let locked_idx = app
            .explorer
            .rows
            .iter()
            .position(|r| r.name == "locked")
            .expect("locked dir should be listed");
        app.explorer.selected = locked_idx;
        app.handle_explorer_key(key(KeyCode::Enter));

        let err = app
            .explorer
            .error
            .as_deref()
            .expect("expanding unreadable dir should set explorer.error");
        assert!(
            err.starts_with("Read dir failed:"),
            "unexpected error message: {err:?}"
        );
        assert!(
            !app.explorer.expanded.contains(&locked),
            "unreadable directory should not stay marked expanded"
        );

        let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o755));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nonexistent_directory_surfaces_read_dir_error() {
        let dir = make_temp_dir("nonexistent");
        let sub = dir.join("vanished");
        fs::create_dir_all(&sub).unwrap();

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(80, 24, rx);
        app.explorer.root = dir.clone();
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
        app.rebuild_explorer_rows();
        assert!(
            app.explorer
                .error
                .as_deref()
                .is_some_and(|e| e.starts_with("Read dir failed:")),
            "expected Read dir failed error for missing root, got {:?}",
            app.explorer.error
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_file_path_surfaces_clear_utf8_error() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let dir = make_temp_dir("non-utf8");
        let bad_name = OsStr::from_bytes(b"bad_\xff.txt");
        let bad_path = dir.join(bad_name);
        if fs::write(&bad_path, "bytes\n").is_err() {
            // Filesystem rejects non-UTF-8 filenames; skip gracefully.
            let _ = fs::remove_dir_all(&dir);
            return;
        }

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(80, 24, rx);
        app.explorer.root = dir.clone();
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

        let _ = fs::remove_dir_all(&dir);
    }
}
