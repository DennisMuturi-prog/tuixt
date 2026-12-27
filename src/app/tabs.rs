use std::{fs, io, path::PathBuf};

use crossterm::event::{KeyCode, KeyEvent};

use super::*;

fn resolve_path(path: &str) -> PathBuf {
    let path = PathBuf::from(path);
    if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&path))
            .unwrap_or(path)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OpenMode {
    ExistingOnly,
    CreateIfMissing,
}

pub(super) fn file_identity(path: &str) -> PathBuf {
    let abs = resolve_path(path);
    fs::canonicalize(&abs).unwrap_or(abs)
}

impl App {
    pub(super) fn editor_explorer_width(&self) -> u16 {
        if !self.explorer.open {
            return 0;
        }
        let explorer_width = (self.terminal_width / 3)
            .clamp(20, 38)
            .min(self.terminal_width.saturating_sub(12));
        if explorer_width >= 14 {
            explorer_width
        } else {
            0
        }
    }

    pub(super) fn editor_area_width(&self) -> u16 {
        self.terminal_width
            .saturating_sub(self.editor_explorer_width())
    }

    fn content_window_width_for_gutter(&self, gutter_width: u16) -> usize {
        self.editor_area_width().saturating_sub(gutter_width).max(1) as usize
    }

    pub(super) fn content_window_width(&self) -> usize {
        self.content_window_width_for_gutter(self.editor_gutter_width())
    }

    pub(super) fn content_window_height(&self) -> usize {
        (self.terminal_height.saturating_sub(EDITOR_CHROME_ROWS) as usize).max(1)
    }

    pub(super) fn maybe_start_lsp(&mut self) {
        if self.documents.is_empty() {
            return;
        }
        let (language, root_path) = {
            let file_path = &self.active_file().file_path;
            let Some(language) = Language::from_path(file_path) else {
                return;
            };
            let start = if file_path.is_empty() {
                std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
            } else {
                PathBuf::from(file_path)
            };
            let root_path = language.find_project_root(&start);
            (language, root_path)
        };
        if self.lsp_session.as_ref().is_some_and(|session| {
            session.language.server_command() == language.server_command()
                && session.root_path == root_path
        }) {
            return;
        }
        if self.lsp_session.is_some() {
            self.stop_lsp();
        }
        let Some(ref mut starter) = self.lsp_starter else {
            return;
        };
        let session_id = self.next_lsp_session_id.wrapping_add(1).max(1);
        self.next_lsp_session_id = session_id;
        let handle = starter(language, root_path.as_deref(), session_id);
        self.lsp_session = Some(ActiveLspSession {
            id: session_id,
            language,
            root_path,
            handle,
        });
    }

    pub(super) fn stop_lsp(&mut self) {
        self.reset_active_transient_state();
        self.stopping_lsp_threads.retain(|h| !h.is_finished());
        if let Some(session) = self.lsp_session.take() {
            let mut handle = session.handle;
            if let Ok(join_handle) = std::thread::Builder::new()
                .name("tuixt-lsp-shutdown".to_string())
                .spawn(move || handle.shutdown())
            {
                self.stopping_lsp_threads.push(join_handle);
            }
        }
        self.to_lsp_tx = None;
        self.server_capabilities = None;
        self.server_info = None;
        self.pending_lsp_requests.clear();
        self.lsp_progress.clear();
        self.show_message_request = None;
        for doc in &mut self.documents {
            doc.file.document_opened = false;
            doc.file.diagnostics.clear();
            doc.file.diagnostic_prefix_max_end.clear();
            doc.file.diagnostic_error_count = 0;
            doc.file.diagnostic_warning_count = 0;
        }
    }

    pub(super) fn reset_active_transient_state(&mut self) {
        if let Some(doc) = self.documents.get_mut(self.active_document) {
            doc.file.completion = CompletionUiState::Closed;
            doc.file.code_actions = CodeActionUiState::Closed;
            doc.file.formatting_pending_version = None;
            doc.file.completion_resolve_started_at = None;
            doc.file.completion_popup_inner_width = None;
            doc.file.lsp_status_message = None;
            doc.pending_operator = None;
            doc.hover_popup = None;
            doc.help_popup = None;
            doc.keymap.clear();
            doc.search_input = None;
        }
        for kind in LspRequestKind::AUTO_CANCEL_KINDS {
            if self.pending_lsp_requests.remove(&kind).is_some()
                && let Some(ref tx) = self.to_lsp_tx
            {
                let _ = tx.send(ToLspMessage::Cancel(kind));
            }
        }
    }

    pub(super) fn sync_active_document_size(&mut self) {
        if self.documents.is_empty()
            || self.terminal_width < MIN_TERMINAL_SIZE
            || self.terminal_height < MIN_TERMINAL_SIZE
        {
            return;
        }
        let expected_w = self.content_window_width();
        let expected_h = self.content_window_height();
        if self.active_view().width != expected_w || self.active_view().height != expected_h {
            let w = self.editor_area_width();
            let h = self.terminal_height;
            self.handle_resize(w, h);
        }
    }

    pub(super) fn switch_tab(&mut self, index: usize) {
        if index >= self.documents.len() || index == self.active_document {
            return;
        }
        self.reset_active_transient_state();
        self.active_document = index;
        self.sync_active_document_size();
        self.maybe_start_lsp();
        self.lsp_did_open();
    }

    pub(super) fn next_tab(&mut self) {
        if self.documents.len() <= 1 {
            return;
        }
        let next = (self.active_document + 1) % self.documents.len();
        self.switch_tab(next);
    }

    pub(super) fn prev_tab(&mut self) {
        if self.documents.len() <= 1 {
            return;
        }
        let prev = if self.active_document == 0 {
            self.documents.len() - 1
        } else {
            self.active_document - 1
        };
        self.switch_tab(prev);
    }

    fn find_tab_by_identity(&self, identity: &std::path::Path) -> Option<usize> {
        self.documents.iter().position(|doc| {
            !doc.file.file_path.is_empty() && file_identity(&doc.file.file_path) == *identity
        })
    }

    pub(super) fn open_file_in_tab(&mut self, path: &str, mode: OpenMode) -> io::Result<()> {
        if path.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no file path specified",
            ));
        }
        let disk_path = PathBuf::from(path);
        if disk_path.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path is a directory",
            ));
        }
        let identity = file_identity(path);
        if let Some(existing) = self.find_tab_by_identity(&identity) {
            self.switch_tab(existing);
            return Ok(());
        }
        let create_if_missing = matches!(mode, OpenMode::CreateIfMissing);
        let content = match fs::read_to_string(&disk_path) {
            Ok(content) => content,
            Err(err) if err.kind() == io::ErrorKind::NotFound && create_if_missing => String::new(),
            Err(err) => return Err(err),
        };

        let (parser, highlights_query, highlight_styles) = Language::from_path(path)
            .and_then(syntax_highlighting_setup_for_language)
            .map_or((None, None, None), |(parser, query, styles)| {
                (Some(parser), Some(query), Some(styles))
            });

        let wrap = self
            .documents
            .get(self.active_document)
            .map(|doc| doc.view.wrap)
            .unwrap_or(true);
        let buffer_id = self
            .buffers
            .insert(crate::buffer::Buffer::editable(path.to_string(), &content));
        let doc = {
            let buffer = self.buffers.get(buffer_id).expect("buffer was inserted");
            let line_count = buffer.tree().get_line_feed_count() + 1;
            let gutter_width = Self::gutter_width_for_line_count(line_count);
            Document::new(
                buffer_id,
                buffer.text(),
                &content,
                self.content_window_width_for_gutter(gutter_width),
                self.content_window_height(),
                wrap,
                parser,
                path.to_string(),
                highlights_query,
                highlight_styles,
            )
        };

        if !self.documents.is_empty() {
            self.reset_active_transient_state();
        }
        self.documents.push(doc);
        self.active_document = self.documents.len() - 1;
        self.screen = Screen::Editor;
        self.refresh_content_for_current_visible_window();
        self.sync_active_document_size();
        self.maybe_start_lsp();
        self.lsp_did_open();
        Ok(())
    }

    pub(super) fn request_close_current_tab(&mut self) {
        if self.documents.is_empty() {
            return;
        }
        if self.active_buffer().is_dirty() {
            self.close_tab_confirm = true;
        } else {
            self.close_current_tab();
        }
    }

    pub(super) fn handle_close_tab_confirm_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('y') => {
                if let Err(err) = self.save_file() {
                    self.set_lsp_status(format!("Save failed: {err}"), MessageType::Error);
                    self.close_tab_confirm = false;
                    return;
                }
                self.close_tab_confirm = false;
                self.close_current_tab();
            }
            KeyCode::Char('n') | KeyCode::Char('q') => {
                self.close_tab_confirm = false;
                self.close_current_tab();
            }
            KeyCode::Esc => {
                self.close_tab_confirm = false;
            }
            _ => {}
        }
    }

    pub(super) fn close_current_tab(&mut self) {
        if self.documents.is_empty() {
            return;
        }
        self.lsp_did_close();
        self.reset_active_transient_state();
        let removed = self.active_document.min(self.documents.len() - 1);
        let removed_doc = self.documents.remove(removed);
        self.buffers.remove(removed_doc.buffer_id);
        if self.documents.is_empty() {
            self.stop_lsp();
            self.screen = Screen::Init;
            self.active_document = 0;
            self.explorer.open = false;
            self.explorer.rows.clear();
            self.explorer.pending_leader = false;
            self.init_screen = InitScreenState::default();
            return;
        }
        self.active_document = removed.min(self.documents.len() - 1);
        self.sync_active_document_size();
        self.maybe_start_lsp();
        self.lsp_did_open();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn c_file_invokes_lsp_starter_with_c_language_id() {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            "int main(void) { return 0; }\n",
            80,
            24,
            false,
            None,
            "main.c".to_string(),
            None,
            None,
            rx,
        );
        let started = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(Language, u64)>::new()));
        let started_for_starter = std::sync::Arc::clone(&started);
        app.set_lsp_starter(Box::new(move |language, _root_path, session_id| {
            started_for_starter
                .lock()
                .unwrap()
                .push((language, session_id));
            LspHandle::noop(session_id)
        }));
        assert_eq!(*started.lock().unwrap(), vec![(Language::C, 1)]);
        assert_eq!(
            app.lsp_session
                .as_ref()
                .map(|s| s.language.server_command()),
            Some("clangd")
        );
    }

    #[test]
    fn switching_between_c_and_cpp_reuses_clangd_and_closing_rs_switches_to_c() {
        let dir = std::env::temp_dir().join(format!(
            "tuixt-lsp-switch-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let rs_path = dir.join("main.rs");
        let c_path = dir.join("main.c");
        let cpp_path = dir.join("main.cpp");
        std::fs::write(&rs_path, "fn main() {}\n").unwrap();
        std::fs::write(&c_path, "int main(void) { return 0; }\n").unwrap();
        std::fs::write(&cpp_path, "int main() { return 0; }\n").unwrap();

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(80, 24, rx);
        let started = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(Language, u64)>::new()));
        let started_for_starter = std::sync::Arc::clone(&started);
        app.set_lsp_starter(Box::new(move |language, _root_path, session_id| {
            started_for_starter
                .lock()
                .unwrap()
                .push((language, session_id));
            LspHandle::noop(session_id)
        }));

        let rs_str = rs_path.to_string_lossy().to_string();
        let c_str = c_path.to_string_lossy().to_string();
        let cpp_str = cpp_path.to_string_lossy().to_string();

        app.open_file_in_tab(&rs_str, OpenMode::ExistingOnly)
            .unwrap();
        app.open_file_in_tab(&c_str, OpenMode::ExistingOnly)
            .unwrap();
        app.open_file_in_tab(&cpp_str, OpenMode::ExistingOnly)
            .unwrap();
        assert_eq!(started.lock().unwrap().len(), 2);
        assert_eq!(started.lock().unwrap()[0], (Language::Rust, 1));
        assert_eq!(started.lock().unwrap()[1], (Language::C, 2));

        app.switch_tab(0);
        assert_eq!(started.lock().unwrap().len(), 3);
        assert_eq!(started.lock().unwrap()[2], (Language::Rust, 3));

        app.close_current_tab();
        assert_eq!(started.lock().unwrap().len(), 4);
        assert_eq!(
            app.lsp_session
                .as_ref()
                .map(|s| s.language.server_command()),
            Some("clangd")
        );

        app.close_current_tab();
        app.close_current_tab();
        assert!(app.lsp_session.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn switching_between_two_rust_workspaces_restarts_lsp_session() {
        let dir = std::env::temp_dir().join(format!(
            "tuixt-lsp-root-switch-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let ws_a = dir.join("ws_a");
        let ws_b = dir.join("ws_b");
        std::fs::create_dir_all(&ws_a).unwrap();
        std::fs::create_dir_all(&ws_b).unwrap();
        std::fs::write(ws_a.join("Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();
        std::fs::write(ws_b.join("Cargo.toml"), "[package]\nname = \"b\"\n").unwrap();
        let file_a = ws_a.join("lib.rs");
        let file_b = ws_b.join("lib.rs");
        std::fs::write(&file_a, "pub fn a() {}\n").unwrap();
        std::fs::write(&file_b, "pub fn b() {}\n").unwrap();

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(80, 24, rx);
        let started =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::<(Option<PathBuf>, u64)>::new()));
        let started_for_starter = std::sync::Arc::clone(&started);
        app.set_lsp_starter(Box::new(move |_language, root_path, session_id| {
            started_for_starter
                .lock()
                .unwrap()
                .push((root_path.map(Path::to_path_buf), session_id));
            LspHandle::noop(session_id)
        }));

        app.open_file_in_tab(file_a.to_str().unwrap(), OpenMode::ExistingOnly)
            .unwrap();
        app.open_file_in_tab(file_b.to_str().unwrap(), OpenMode::ExistingOnly)
            .unwrap();
        let recorded = started.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].0, Some(std::fs::canonicalize(&ws_a).unwrap()));
        assert_eq!(recorded[1].0, Some(std::fs::canonicalize(&ws_b).unwrap()));
        drop(recorded);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_lsp_initialized_ignored_and_setup_failure_clears_session() {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            "int main(void) { return 0; }\n",
            80,
            24,
            false,
            None,
            "main.c".to_string(),
            None,
            None,
            rx,
        );
        app.set_lsp_starter(Box::new(|_language, _root_path, session_id| {
            LspHandle::noop(session_id)
        }));
        let active_id = app.lsp_session.as_ref().unwrap().id;
        let (lsp_tx, _lsp_rx) = mpsc::channel();

        app.process_ui_event(UIEvent::Lsp(LspEvent::Initialized {
            session_id: active_id + 100,
            sender: lsp_tx.clone(),
            server_capabilities: Box::default(),
            server_info: None,
        }))
        .unwrap();
        assert!(app.to_lsp_tx.is_none());

        app.process_ui_event(UIEvent::Lsp(LspEvent::Initialized {
            session_id: active_id,
            sender: lsp_tx,
            server_capabilities: Box::default(),
            server_info: None,
        }))
        .unwrap();
        assert!(app.to_lsp_tx.is_some());
        app.show_message_request = Some(ShowMessageRequestState {
            id: 1.into(),
            message: "prompt".to_string(),
            actions: vec![],
            selected: 0,
        });

        app.process_ui_event(UIEvent::Lsp(LspEvent::SetupFailed {
            session_id: active_id + 100,
            message: "stale failure".to_string(),
        }))
        .unwrap();
        assert!(app.lsp_session.is_some());
        assert!(app.to_lsp_tx.is_some());

        app.process_ui_event(UIEvent::Lsp(LspEvent::SetupFailed {
            session_id: active_id,
            message: "clangd missing".to_string(),
        }))
        .unwrap();
        assert!(app.lsp_session.is_none());
        assert!(app.to_lsp_tx.is_none());
        assert!(app.show_message_request.is_none());
        assert!(!app.active_file().document_opened);
    }

    #[test]
    fn tabs_store_and_remove_buffers_by_id() {
        let dir = std::env::temp_dir().join(format!(
            "tuixt-buffer-store-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("a.txt");
        let second = dir.join("b.txt");
        std::fs::write(&first, "aaa\n").unwrap();
        std::fs::write(&second, "bbb\n").unwrap();

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            "aaa\n",
            80,
            24,
            false,
            None,
            first.to_string_lossy().to_string(),
            None,
            None,
            rx,
        );
        app.compute_line_starts_with_no_wrap();
        assert_eq!(app.buffers.len(), 1);
        let first_id = app.documents[0].buffer_id;
        assert_eq!(app.active_buffer().title(), first.to_string_lossy());

        app.open_file_in_tab(&second.to_string_lossy(), OpenMode::ExistingOnly)
            .unwrap();
        assert_eq!(app.buffers.len(), 2);
        let second_id = app.documents[1].buffer_id;
        assert_ne!(first_id, second_id);
        assert_eq!(app.active_buffer().title(), second.to_string_lossy());
        assert_eq!(app.active_buffer().text().to_text(), "bbb\n");

        app.close_current_tab();
        assert_eq!(app.documents.len(), 1);
        assert_eq!(app.buffers.len(), 1);
        assert!(app.buffers.get(second_id).is_none());
        assert_eq!(app.active_buffer().text().to_text(), "aaa\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opening_c_and_header_files_enables_syntax_highlighting() {
        let dir = std::env::temp_dir().join(format!(
            "tuixt-c-syntax-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let c_path = dir.join("main.c");
        let h_path = dir.join("types.h");
        let c_source = concat!(
            "#include <stdio.h>\n",
            "#define MAX_LEN 42\n",
            "#define SQR(x) ((x) * (x))\n",
            "// greeting comment\n",
            "int main(void) {\n",
            "    int count = MAX_LEN + 42;\n",
            "    printf(\"hi\\n\");\n",
            "    return count + SQR(2);\n",
            "}\n",
        );
        std::fs::write(&c_path, c_source).unwrap();
        std::fs::write(&h_path, "typedef struct { int value; } Box;\n").unwrap();

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(100, 24, rx);
        app.open_file_in_tab(&c_path.to_string_lossy(), OpenMode::ExistingOnly)
            .unwrap();

        assert!(app.active_file().parser.is_some());
        assert!(app.active_file().syntax_tree.is_some());
        assert!(app.active_file().highlights_query.is_some());
        assert!(app.active_file().highlight_styles.is_some());

        let lines = app.get_display_content();
        let assert_token_style = |line_idx: usize, needle: &str, expected: Style| {
            let actual = lines[line_idx]
                .spans
                .iter()
                .find(|span| span.content.as_ref() == needle)
                .unwrap_or_else(|| {
                    panic!(
                        "token {needle:?} not found on line {line_idx}: {:?}",
                        lines[line_idx].spans
                    )
                })
                .style;
            assert_eq!(
                actual.fg, expected.fg,
                "unexpected fg for {needle:?} on line {line_idx}"
            );
            assert_eq!(
                actual.add_modifier, expected.add_modifier,
                "unexpected modifiers for {needle:?} on line {line_idx}"
            );
        };

        assert_token_style(0, "#include", style_for_capture("keyword"));
        assert_token_style(0, "<stdio.h>", style_for_capture("string"));
        assert_token_style(1, "#define", style_for_capture("keyword"));
        assert_token_style(1, "MAX_LEN", style_for_capture("constant"));
        assert_token_style(2, "SQR", style_for_capture("function.special"));
        assert_token_style(3, "// greeting comment", style_for_capture("comment"));
        assert_token_style(4, "int", style_for_capture("type"));
        assert_token_style(4, "main", style_for_capture("function"));
        assert_token_style(5, "count", DEFAULT_STYLE);
        assert_token_style(5, "MAX_LEN", style_for_capture("constant"));
        assert_token_style(5, "42", style_for_capture("number"));
        assert_token_style(5, ";", style_for_capture("delimiter"));
        assert_token_style(6, "\"hi\\n\"", style_for_capture("string"));
        assert_token_style(7, "return", style_for_capture("keyword"));
        assert_token_style(7, "+", style_for_capture("operator"));

        app.open_file_in_tab(&h_path.to_string_lossy(), OpenMode::ExistingOnly)
            .unwrap();
        assert!(app.active_file().syntax_tree.is_some());
        let header_lines = app.get_display_content();
        let expected_kw = style_for_capture("keyword");
        assert!(header_lines[0].spans.iter().any(|span| {
            span.content.as_ref() == "typedef"
                && span.style.fg == expected_kw.fg
                && span.style.add_modifier == expected_kw.add_modifier
        }));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_file_in_tab_with_nowrap_and_changing_gutter_width_does_not_panic() {
        let dir = std::env::temp_dir().join(format!(
            "tuixt-nowrap-gutter-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let small1 = dir.join("small1.txt");
        let large = dir.join("large.txt");
        let small2 = dir.join("small2.txt");

        let small_content = "line 1\nline 2\nline 3\n";
        let mut large_content = String::new();
        for i in 1..=1200 {
            use std::fmt::Write as _;
            let _ = writeln!(large_content, "line {i}");
        }
        std::fs::write(&small1, small_content).unwrap();
        std::fs::write(&large, &large_content).unwrap();
        std::fs::write(&small2, "short a\nshort b\n").unwrap();

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            small_content,
            80,
            24,
            false,
            None,
            small1.to_string_lossy().to_string(),
            None,
            None,
            rx,
        );
        app.compute_line_starts_with_no_wrap();
        assert!(!app.active_view().wrap);
        assert_eq!(app.editor_gutter_width(), 5);

        // <1000 lines -> >=1000 lines with wrap == false (gutter grows 5 -> 6).
        app.open_file_in_tab(&large.to_string_lossy(), OpenMode::ExistingOnly)
            .unwrap();
        assert!(!app.active_view().wrap);
        assert_eq!(app.editor_gutter_width(), 6);
        assert_eq!(app.active_view().width, (app.terminal_width - 6) as usize);
        assert!(!app.active_viewport().render_lines.is_empty());
        assert!(!app.get_display_content().is_empty());

        // >=1000 lines -> <1000 lines with wrap == false (gutter shrinks 6 -> 5).
        app.open_file_in_tab(&small2.to_string_lossy(), OpenMode::ExistingOnly)
            .unwrap();
        assert!(!app.active_view().wrap);
        assert_eq!(app.editor_gutter_width(), 5);
        assert_eq!(app.active_view().width, (app.terminal_width - 5) as usize);
        assert!(!app.active_viewport().render_lines.is_empty());
        assert!(!app.get_display_content().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_active_document_size_converges_on_narrow_terminal_and_tracks_explorer() {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            "hello world this is a long line for sizing checks\nsecond line\n",
            95,
            19,
            true,
            None,
            "sizing.txt".to_string(),
            None,
            None,
            rx,
        );
        app.refresh_content_for_current_visible_window();
        assert_eq!(app.terminal_width, 100);
        assert_eq!(app.terminal_height, 24);
        assert_eq!(app.editor_gutter_width(), 5);
        assert_eq!(app.active_view().width, 95);

        // Opening the explorer shrinks the editor width by explorer_width (33 at width 100).
        app.explorer.open = true;
        assert_eq!(app.editor_explorer_width(), 33);
        app.sync_active_document_size();
        assert_eq!(app.active_view().width, 100 - 33 - 5);
        assert_eq!(app.active_view().width, app.content_window_width());
        // Calling sync again must converge immediately without changing state.
        let render_len_open = app.active_viewport().render_lines.len();
        app.sync_active_document_size();
        assert_eq!(app.active_view().width, 100 - 33 - 5);
        assert_eq!(app.active_viewport().render_lines.len(), render_len_open);

        // Explorer threshold: at terminal_width == 26 explorer is 14 cols; at 25 it collapses to 0.
        app.terminal_width = 26;
        assert_eq!(app.editor_explorer_width(), 14);
        app.sync_active_document_size();
        assert_eq!(app.active_view().width, 26 - 14 - 5);

        app.terminal_width = 25;
        assert_eq!(app.editor_explorer_width(), 0);
        app.sync_active_document_size();
        assert_eq!(app.active_view().width, 25 - 5);

        // Closing the explorer restores full terminal width minus gutter.
        app.terminal_width = 100;
        app.explorer.open = false;
        assert_eq!(app.editor_explorer_width(), 0);
        app.sync_active_document_size();
        assert_eq!(app.active_view().width, 95);

        // Narrow terminal where terminal_width <= gutter_width clamps expected width to 1
        // (matching handle_resize's .max(1)) and converges cleanly without repeated resizes.
        app.terminal_width = 11;
        assert_eq!(app.content_window_width_for_gutter(11), 1);
        assert_eq!(app.content_window_width_for_gutter(12), 1);
        app.sync_active_document_size();
        assert_eq!(app.active_view().width, 11 - 5);
        assert_eq!(app.active_view().width, app.content_window_width());
        let expected_after_first = app.active_view().width;
        app.sync_active_document_size();
        assert_eq!(app.active_view().width, expected_after_first);

        // Below minimum drawable width (terminal_width <= gutter_width == 5):
        // content_window_width stays >= 1 and sync_active_document_size is a safe no-op.
        app.terminal_width = 5;
        assert_eq!(app.content_window_width(), 1);
        app.sync_active_document_size();
        assert_eq!(app.active_view().width, expected_after_first);
    }

    #[test]
    fn open_file_in_tab_keeps_wrap_lazy_for_large_single_line_file() {
        let dir = std::env::temp_dir().join(format!(
            "tuixt-lazy-wrap-open-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("minified.txt");
        // Single 200 KB line (~2,600+ wrapped visual rows at width 75).
        let single_line = "word ".repeat(40_000);
        std::fs::write(&path, &single_line).unwrap();

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(80, 24, rx);
        app.open_file_in_tab(&path.to_string_lossy(), OpenMode::ExistingOnly)
            .unwrap();

        assert!(app.active_view().wrap);
        let height = app.active_view().height;
        assert_eq!(height, 19);
        let render_len = app.active_viewport().render_lines.len();
        assert!(
            render_len >= height && render_len <= height + 2,
            "expected lazy wrapped render_lines near height + 1 ({}), got {render_len}",
            height + 1
        );
        assert!(app.active_viewport().has_pending_wrap_content(true));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_file_in_tab_dot_with_unnamed_tab_rejects_directory() {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::new(
            "scratch\n",
            80,
            24,
            true,
            None,
            String::new(),
            None,
            None,
            rx,
        );
        let cwd_identity = file_identity(".");
        assert_eq!(app.find_tab_by_identity(&cwd_identity), None);

        let err = app
            .open_file_in_tab(".", OpenMode::ExistingOnly)
            .expect_err("opening '.' must return a directory error");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(err.to_string(), "path is a directory");
        assert_eq!(app.documents.len(), 1);
        assert!(app.active_file().file_path.is_empty());
    }
}
