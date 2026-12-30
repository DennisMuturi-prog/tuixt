use std::{
    io,
    path::{Path, PathBuf},
};

use crossterm::event::{KeyCode, KeyEvent};

use super::*;

fn resolve_path(fs: &dyn WorkspaceFs, path: &str) -> PathBuf {
    let path = PathBuf::from(path);
    if path.is_absolute() {
        path
    } else {
        fs.current_dir().map(|cwd| cwd.join(&path)).unwrap_or(path)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OpenMode {
    ExistingOnly,
    CreateIfMissing,
}

pub(super) fn file_identity(fs: &dyn WorkspaceFs, path: &str) -> PathBuf {
    let abs = resolve_path(fs, path);
    fs.canonicalize(&abs).unwrap_or(abs)
}

impl App {
    pub(super) fn explorer_visibility(&self) -> ExplorerVisibility {
        if self.explorer.open {
            ExplorerVisibility::Open
        } else {
            ExplorerVisibility::Closed
        }
    }

    pub(super) fn active_line_count(&self) -> usize {
        self.editor()
            .map_or(1, |ws| ws.active().tree().get_line_feed_count() + 1)
    }

    pub(super) fn current_editor_layout(&self) -> EditorLayout {
        EditorLayout::compute(
            Rect::new(0, 0, self.terminal_width, self.terminal_height),
            self.explorer_visibility(),
            self.active_line_count(),
        )
    }

    #[cfg(test)]
    pub(super) fn editor_explorer_width(&self) -> u16 {
        self.current_editor_layout().explorer_width()
    }

    #[cfg(test)]
    pub(super) fn content_window_width(&self) -> usize {
        self.current_editor_layout().content_width()
    }

    pub(super) fn maybe_start_lsp(&mut self) {
        let Some(ws) = self.editor() else {
            return;
        };
        let (language, root_path) = {
            let doc = ws.active();
            let Some(language) = Language::from_path(&doc.file_path).filter(|lang| lang.has_lsp())
            else {
                return;
            };
            let file_path = (!doc.file_path.is_empty()).then_some(Path::new(&doc.file_path));
            let root_path =
                doc.lsp_root_policy()
                    .resolve_root(language, file_path, self.fs.as_ref());
            (language, root_path)
        };
        match self.lsp.ensure_session(language, root_path) {
            SessionTransition::Reused
            | SessionTransition::Started
            | SessionTransition::NoStarter
            | SessionTransition::NoServer => {}
            SessionTransition::Replaced | SessionTransition::Stopped => {
                self.reset_active_transient_state();
                self.clear_documents_lsp_state();
            }
        }
    }

    pub(super) fn stop_lsp(&mut self) {
        self.reset_active_transient_state();
        self.lsp.stop();
        self.clear_documents_lsp_state();
    }

    pub(super) fn clear_documents_lsp_state(&mut self) {
        let Some(ws) = self.editor_mut() else {
            return;
        };
        for doc in ws.documents_mut() {
            // INTENTIONAL: clearing LSP state during session teardown/reset; caller discards closed status.
            let _ = doc.lsp.mark_closed();
            doc.diagnostics.clear();
        }
    }

    pub(super) fn reset_active_transient_state(&mut self) {
        if let Some(ws) = self.editor_mut() {
            let doc = ws.active_mut();
            doc.completion.clear();
            doc.code_actions.close();
            doc.lsp.clear_formatting_pending();
            doc.lsp_status_message = None;
            doc.hover_popup = None;
            doc.help_popup = None;
            doc.input.clear();
            doc.search_input = None;
        }
        self.lsp.cancel_auto_cancel_kinds();
    }

    pub(super) fn handle_resize(&mut self, width: u16, height: u16) {
        if height < MIN_TERMINAL_SIZE || width < MIN_TERMINAL_SIZE {
            return;
        }
        let layout = EditorLayout::compute(
            Rect::new(0, 0, width, height),
            ExplorerVisibility::Closed,
            self.active_line_count(),
        );
        self.active_document_mut()
            .resize_viewport(layout.content_width(), layout.content_height());
    }

    pub(super) fn sync_active_document_size(&mut self) {
        if self.editor().is_none()
            || self.terminal_width < MIN_TERMINAL_SIZE
            || self.terminal_height < MIN_TERMINAL_SIZE
        {
            return;
        }
        let layout = self.current_editor_layout();
        if self.active_viewport().width() != layout.content_width()
            || self.active_viewport().height() != layout.content_height()
        {
            self.handle_resize(layout.editor_area_width(), self.terminal_height);
        }
    }

    pub(super) fn switch_tab(&mut self, index: usize) {
        let Some(ws) = self.editor() else {
            return;
        };
        if index >= ws.len() || index == ws.active_index() {
            return;
        }
        self.reset_active_transient_state();
        if let Some(ws) = self.editor_mut() {
            ws.switch(index);
        }
        self.sync_active_document_size();
        self.maybe_start_lsp();
        self.lsp_did_open();
        self.refresh_git_branch();
    }

    pub(super) fn next_tab(&mut self) {
        let Some(ws) = self.editor() else {
            return;
        };
        if ws.len() <= 1 {
            return;
        }
        let next = (ws.active_index() + 1) % ws.len();
        self.switch_tab(next);
    }

    pub(super) fn prev_tab(&mut self) {
        let Some(ws) = self.editor() else {
            return;
        };
        if ws.len() <= 1 {
            return;
        }
        let prev = if ws.active_index() == 0 {
            ws.len() - 1
        } else {
            ws.active_index() - 1
        };
        self.switch_tab(prev);
    }

    pub(super) fn find_tab_by_identity(&self, identity: &std::path::Path) -> Option<usize> {
        self.editor()?.documents().iter().position(|doc| {
            !doc.file_path.is_empty() && file_identity(&*self.fs, &doc.file_path) == *identity
        })
    }

    pub(super) fn open_file_in_tab(&mut self, path: &str, mode: OpenMode) -> io::Result<()> {
        self.open_file_in_tab_with_root_policy(path, mode, LspRootPolicy::DetectFromPath)
    }

    /// Opens `path` in a tab, attaching `root_policy` only when creating a new tab.
    ///
    /// If a tab matching `path`'s canonical identity is already open, this switches
    /// to that tab and preserves its existing root policy.
    pub(super) fn open_file_in_tab_with_root_policy(
        &mut self,
        path: &str,
        mode: OpenMode,
        root_policy: LspRootPolicy,
    ) -> io::Result<()> {
        if path.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no file path specified",
            ));
        }
        let disk_path = PathBuf::from(path);
        if self.fs.is_dir(&disk_path) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path is a directory",
            ));
        }
        let identity = file_identity(&*self.fs, path);
        if let Some(existing) = self.find_tab_by_identity(&identity) {
            self.switch_tab(existing);
            return Ok(());
        }
        let create_if_missing = matches!(mode, OpenMode::CreateIfMissing);
        let content = match self.fs.read_to_string(&disk_path) {
            Ok(content) => content,
            Err(err) if err.kind() == io::ErrorKind::NotFound && create_if_missing => String::new(),
            Err(err) => return Err(err),
        };

        let wrap = self
            .editor()
            .map(|ws| ws.active().viewport.wrap())
            .unwrap_or(true);
        let buffer = Buffer::editable(path.to_string(), &content);
        let line_count = buffer.tree().get_line_feed_count() + 1;
        let layout = EditorLayout::compute(
            Rect::new(0, 0, self.terminal_width, self.terminal_height),
            self.explorer_visibility(),
            line_count,
        );
        let doc = EditorDocument::new(
            buffer,
            &content,
            layout.content_width(),
            layout.content_height(),
            wrap,
            path.to_string(),
        )
        .with_lsp_root_policy(root_policy);

        match &mut self.screen {
            AppScreen::Init(_) => {
                self.screen = AppScreen::Editor(EditorWorkspace::new(doc));
            }
            AppScreen::Editor(_) => {
                self.reset_active_transient_state();
                let new_id = doc.id();
                if let AppScreen::Editor(ws) = &mut self.screen {
                    let fs = &*self.fs;
                    ws.push_and_activate(doc);
                    let active_idx = ws.active_index();
                    let (docs, jumplist) = ws.documents_and_jumplist_mut();
                    let new_policy = docs[active_idx].lsp_root_policy();
                    jumplist.rebind_matching(new_id, new_policy, |entry| {
                        !entry.file_path.is_empty()
                            && !docs.iter().any(|d| d.id() == entry.buffer_id)
                            && file_identity(fs, &entry.file_path) == identity
                    });
                }
            }
        }
        self.sync_active_document_size();
        self.maybe_start_lsp();
        self.lsp_did_open();
        self.refresh_git_branch();
        Ok(())
    }

    pub(super) fn request_close_current_tab(&mut self) {
        let Some(ws) = self.editor_mut() else {
            return;
        };
        if ws.active().is_dirty() {
            ws.set_close_tab_confirm(true);
        } else {
            self.close_current_tab();
        }
    }

    pub(super) fn handle_close_tab_confirm_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('y') => {
                if let Err(err) = self.save_file() {
                    self.set_lsp_status(format!("Save failed: {err}"), MessageType::Error);
                    if let Some(ws) = self.editor_mut() {
                        ws.set_close_tab_confirm(false);
                    }
                    return;
                }
                if let Some(ws) = self.editor_mut() {
                    ws.set_close_tab_confirm(false);
                }
                self.close_current_tab();
            }
            KeyCode::Char('n' | 'q') => {
                if let Some(ws) = self.editor_mut() {
                    ws.set_close_tab_confirm(false);
                }
                self.close_current_tab();
            }
            KeyCode::Esc => {
                if let Some(ws) = self.editor_mut() {
                    ws.set_close_tab_confirm(false);
                }
            }
            _ => {}
        }
    }

    pub(super) fn close_current_tab(&mut self) {
        if self.editor().is_none() {
            return;
        }
        self.lsp_did_close();
        self.reset_active_transient_state();
        let prev = std::mem::replace(
            &mut self.screen,
            AppScreen::Init(InitScreenState::default()),
        );
        match prev {
            AppScreen::Init(_) => {
                self.screen = prev;
            }
            AppScreen::Editor(ws) => match ws.close_active() {
                None => {
                    self.stop_lsp();
                    self.explorer.reset();
                    self.refresh_git_branch();
                }
                Some(next_ws) => {
                    self.screen = AppScreen::Editor(next_ws);
                    self.sync_active_document_size();
                    self.maybe_start_lsp();
                    self.lsp_did_open();
                    self.refresh_git_branch();
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn c_file_invokes_lsp_starter_with_c_language_id() {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport(
            "int main(void) { return 0; }\n",
            80,
            24,
            false,
            "main.c".to_string(),
            rx,
        );
        let started = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(Language, u64)>::new()));
        let started_for_starter = std::sync::Arc::clone(&started);
        app.set_lsp_starter(move |language, _root_path, session_id| {
            started_for_starter
                .lock()
                .unwrap()
                .push((language, session_id));
            LspHandle::noop(session_id)
        });
        assert_eq!(*started.lock().unwrap(), vec![(Language::C, 1)]);
        assert_eq!(app.lsp.session_server_command(), Some("clangd"));
    }

    #[test]
    fn opening_go_file_starts_gopls_with_go_project_root() {
        let mem = crate::fs::MemoryFs::with_cwd("/go_app");
        mem.add_file("/go_app/go.mod", "module example.com/app\n");
        mem.add_file("/go_app/cmd/main.go", "package main\nfunc main() {}\n");

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(80, 24, rx);
        app.set_fs(mem);
        let started =
            std::sync::Arc::new(std::sync::Mutex::new(
                Vec::<(Language, Option<PathBuf>, u64)>::new(),
            ));
        let started_for_starter = std::sync::Arc::clone(&started);
        app.set_lsp_starter(move |language, root_path, session_id| {
            started_for_starter.lock().unwrap().push((
                language,
                root_path.map(Path::to_path_buf),
                session_id,
            ));
            LspHandle::noop(session_id)
        });

        app.open_file_in_tab("/go_app/cmd/main.go", OpenMode::ExistingOnly)
            .unwrap();
        assert_eq!(
            *started.lock().unwrap(),
            vec![(Language::Go, Some(PathBuf::from("/go_app")), 1)]
        );
        assert_eq!(app.lsp.session_server_command(), Some("gopls"));
    }

    #[test]
    fn opening_ts_tsx_js_and_jsx_reuses_single_server_and_restarts_across_workspaces() {
        let mem = crate::fs::MemoryFs::with_cwd("/ws");
        mem.add_file("/ws/web_a/tsconfig.json", "{}\n");
        mem.add_file("/ws/web_a/src/index.ts", "export const x: number = 1;\n");
        mem.add_file(
            "/ws/web_a/src/App.tsx",
            "export const App = () => <div />;\n",
        );
        mem.add_file("/ws/web_a/src/util.js", "export const y = 2;\n");
        mem.add_file(
            "/ws/web_a/src/Widget.jsx",
            "export const Widget = () => <span />;\n",
        );
        mem.add_file("/ws/web_b/package.json", "{ \"name\": \"web-b\" }\n");
        mem.add_file("/ws/web_b/src/main.js", "export const z = \"b\";\n");

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(80, 24, rx);
        app.set_fs(mem);
        let started =
            std::sync::Arc::new(std::sync::Mutex::new(
                Vec::<(Language, Option<PathBuf>, u64)>::new(),
            ));
        let started_for_starter = std::sync::Arc::clone(&started);
        app.set_lsp_starter(move |language, root_path, session_id| {
            started_for_starter.lock().unwrap().push((
                language,
                root_path.map(Path::to_path_buf),
                session_id,
            ));
            LspHandle::noop(session_id)
        });

        app.open_file_in_tab("/ws/web_a/src/index.ts", OpenMode::ExistingOnly)
            .unwrap();
        assert_eq!(
            *started.lock().unwrap(),
            vec![(Language::TypeScript, Some(PathBuf::from("/ws/web_a")), 1)]
        );
        assert_eq!(
            app.lsp.session_server_command(),
            Some("typescript-language-server")
        );

        // Opening and switching across `.ts`, `.tsx`, `.js`, and `.jsx` in the same workspace
        // reuses one `typescript-language-server` session without restarting it.
        for path in [
            "/ws/web_a/src/App.tsx",
            "/ws/web_a/src/util.js",
            "/ws/web_a/src/Widget.jsx",
        ] {
            app.open_file_in_tab(path, OpenMode::ExistingOnly).unwrap();
            assert_eq!(
                started.lock().unwrap().len(),
                1,
                "opening {path} must reuse the active typescript-language-server session"
            );
            assert_eq!(
                app.lsp.session_server_command(),
                Some("typescript-language-server")
            );
        }
        for idx in [0, 2, 1, 3] {
            app.switch_tab(idx);
            assert_eq!(started.lock().unwrap().len(), 1);
        }

        // Opening a file in a second JS/TS workspace restarts the session with the new root.
        app.open_file_in_tab("/ws/web_b/src/main.js", OpenMode::ExistingOnly)
            .unwrap();
        assert_eq!(
            *started.lock().unwrap(),
            vec![
                (Language::TypeScript, Some(PathBuf::from("/ws/web_a")), 1),
                (Language::JavaScript, Some(PathBuf::from("/ws/web_b")), 2),
            ]
        );
    }

    #[test]
    fn switching_between_c_and_cpp_reuses_clangd_and_closing_rs_switches_to_c() {
        let mem = crate::fs::MemoryFs::with_cwd("/ws");
        let rs_str = "/ws/main.rs";
        let c_str = "/ws/main.c";
        let cpp_str = "/ws/main.cpp";
        mem.add_file(rs_str, "fn main() {}\n");
        mem.add_file(c_str, "int main(void) { return 0; }\n");
        mem.add_file(cpp_str, "int main() { return 0; }\n");

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(80, 24, rx);
        app.set_fs(mem);
        let started = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(Language, u64)>::new()));
        let started_for_starter = std::sync::Arc::clone(&started);
        app.set_lsp_starter(move |language, _root_path, session_id| {
            started_for_starter
                .lock()
                .unwrap()
                .push((language, session_id));
            LspHandle::noop(session_id)
        });

        app.open_file_in_tab(rs_str, OpenMode::ExistingOnly)
            .unwrap();
        app.open_file_in_tab(c_str, OpenMode::ExistingOnly).unwrap();
        app.open_file_in_tab(cpp_str, OpenMode::ExistingOnly)
            .unwrap();
        assert_eq!(started.lock().unwrap().len(), 2);
        assert_eq!(started.lock().unwrap()[0], (Language::Rust, 1));
        assert_eq!(started.lock().unwrap()[1], (Language::C, 2));

        app.switch_tab(0);
        assert_eq!(started.lock().unwrap().len(), 3);
        assert_eq!(started.lock().unwrap()[2], (Language::Rust, 3));

        app.close_current_tab();
        assert_eq!(started.lock().unwrap().len(), 4);
        assert_eq!(app.lsp.session_server_command(), Some("clangd"));

        app.close_current_tab();
        app.close_current_tab();
        assert!(!app.lsp.has_session());
    }

    #[test]
    fn switching_between_two_rust_workspaces_restarts_lsp_session() {
        let mem = crate::fs::MemoryFs::with_cwd("/ws");
        mem.add_file("/ws/ws_a/Cargo.toml", "[package]\nname = \"a\"\n");
        mem.add_file("/ws/ws_b/Cargo.toml", "[package]\nname = \"b\"\n");
        let file_a = "/ws/ws_a/lib.rs";
        let file_b = "/ws/ws_b/lib.rs";
        mem.add_file(file_a, "pub fn a() {}\n");
        mem.add_file(file_b, "pub fn b() {}\n");

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(80, 24, rx);
        app.set_fs(mem);
        let started =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::<(Option<PathBuf>, u64)>::new()));
        let started_for_starter = std::sync::Arc::clone(&started);
        app.set_lsp_starter(move |_language, root_path, session_id| {
            started_for_starter
                .lock()
                .unwrap()
                .push((root_path.map(Path::to_path_buf), session_id));
            LspHandle::noop(session_id)
        });

        app.open_file_in_tab(file_a, OpenMode::ExistingOnly)
            .unwrap();
        app.open_file_in_tab(file_b, OpenMode::ExistingOnly)
            .unwrap();
        let recorded = started.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].0, Some(PathBuf::from("/ws/ws_a")));
        assert_eq!(recorded[1].0, Some(PathBuf::from("/ws/ws_b")));
    }

    #[test]
    fn stale_lsp_initialized_ignored_and_setup_failure_clears_session() {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport(
            "int main(void) { return 0; }\n",
            80,
            24,
            false,
            "main.c".to_string(),
            rx,
        );
        app.set_lsp_starter(|_language, _root_path, session_id| LspHandle::noop(session_id));
        let active_id = app.lsp.session_id().unwrap();
        let (lsp_tx, _lsp_rx) = mpsc::channel();

        app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::Initialized {
            session_id: active_id + 100,
            sender: lsp_tx.clone(),
            server_capabilities: Box::default(),
            server_info: None,
        })))
        .unwrap();
        assert!(!app.lsp.is_ready());

        app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::Initialized {
            session_id: active_id,
            sender: lsp_tx,
            server_capabilities: Box::default(),
            server_info: None,
        })))
        .unwrap();
        assert!(app.lsp.is_ready());
        app.lsp.set_show_message_request_for_test(
            super::lsp_coordinator::ShowMessageRequestState::new_for_test(
                1.into(),
                "prompt",
                vec![],
                0,
            ),
        );

        app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::SetupFailed {
            session_id: active_id + 100,
            message: "stale failure".to_string(),
        })))
        .unwrap();
        assert!(app.lsp.has_session());
        assert!(app.lsp.is_ready());

        app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::SetupFailed {
            session_id: active_id,
            message: "clangd missing".to_string(),
        })))
        .unwrap();
        assert!(!app.lsp.has_session());
        assert!(!app.lsp.is_ready());
        assert!(!app.lsp.has_show_message_request());
        assert!(!app.active_document().lsp.is_open());
    }

    #[test]
    fn tabs_store_and_remove_buffers_by_id() {
        let mem = crate::fs::MemoryFs::with_cwd("/ws");
        let first = "/ws/a.txt";
        let second = "/ws/b.txt";
        mem.add_file(first, "aaa\n");
        mem.add_file(second, "bbb\n");

        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport("aaa\n", 80, 24, false, first.to_string(), rx);
        app.set_fs(mem);
        app.active_document_mut().compute_line_starts_with_no_wrap();
        assert_eq!(app.editor().unwrap().len(), 1);
        let first_id = app.editor().unwrap().get(0).unwrap().id();
        assert_eq!(app.active_document().title(), first);

        app.open_file_in_tab(second, OpenMode::ExistingOnly)
            .unwrap();
        assert_eq!(app.editor().unwrap().len(), 2);
        let second_id = app.editor().unwrap().get(1).unwrap().id();
        assert_ne!(first_id, second_id);
        assert_eq!(app.active_document().title(), second);
        assert_eq!(app.active_document().text().to_text(), "bbb\n");

        app.close_current_tab();
        assert_eq!(app.editor().unwrap().len(), 1);
        assert_eq!(app.editor().unwrap().get(0).unwrap().id(), first_id);
        assert_eq!(app.active_document().text().to_text(), "aaa\n");
    }

    #[test]
    fn opening_c_and_header_files_enables_syntax_highlighting() {
        let mem = crate::fs::MemoryFs::with_cwd("/ws");
        let c_path = "/ws/main.c";
        let h_path = "/ws/types.h";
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
        mem.add_file(c_path, c_source);
        mem.add_file(h_path, "typedef struct { int value; } Box;\n");

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(100, 24, rx);
        app.set_fs(mem);
        app.open_file_in_tab(c_path, OpenMode::ExistingOnly)
            .unwrap();

        assert!(app.active_document().syntax().is_some());

        let buf = app.render_to_buffer();
        let (_, text_rect) = app.rendered_editor_rects(buf.area);
        let assert_token_style =
            |line_idx: usize, needle: &str, expected: ratatui::style::Style| {
                let y = text_rect.y + line_idx as u16;
                let row: String = (text_rect.x..text_rect.right())
                    .map(|x| buf[(x, y)].symbol())
                    .collect();
                let start_col = row.find(needle).unwrap_or_else(|| {
                    panic!("token {needle:?} not found on line {line_idx}: {row:?}")
                });
                let start_x = text_rect.x + row[..start_col].chars().count() as u16;
                let expected_fg = expected.fg.unwrap_or(theme::TEXT);
                for offset in 0..needle.chars().count() as u16 {
                    let cell = &buf[(start_x + offset, y)];
                    assert_eq!(
                        cell.fg, expected_fg,
                        "unexpected fg for {needle:?} on line {line_idx} at col {offset}"
                    );
                    assert_eq!(
                        cell.modifier, expected.add_modifier,
                        "unexpected modifiers for {needle:?} on line {line_idx} at col {offset}"
                    );
                }
            };

        assert_token_style(0, "#include", theme::style_for_capture("keyword"));
        assert_token_style(0, "<stdio.h>", theme::style_for_capture("string"));
        assert_token_style(1, "#define", theme::style_for_capture("keyword"));
        assert_token_style(1, "MAX_LEN", theme::style_for_capture("constant"));
        assert_token_style(2, "SQR", theme::style_for_capture("function.special"));
        assert_token_style(
            3,
            "// greeting comment",
            theme::style_for_capture("comment"),
        );
        assert_token_style(4, "int", theme::style_for_capture("type"));
        assert_token_style(4, "main", theme::style_for_capture("function"));
        assert_token_style(5, "count", theme::DEFAULT_SYNTAX_STYLE);
        assert_token_style(5, "MAX_LEN", theme::style_for_capture("constant"));
        assert_token_style(5, "42", theme::style_for_capture("number"));
        assert_token_style(5, ";", theme::style_for_capture("delimiter"));
        assert_token_style(6, "\"hi\\n\"", theme::style_for_capture("string"));
        assert_token_style(7, "return", theme::style_for_capture("keyword"));
        assert_token_style(7, "+", theme::style_for_capture("operator"));

        app.open_file_in_tab(h_path, OpenMode::ExistingOnly)
            .unwrap();
        assert!(app.active_document().syntax().is_some());
        let header_buf = app.render_to_buffer();
        let (_, header_rect) = app.rendered_editor_rects(header_buf.area);
        let expected_kw = theme::style_for_capture("keyword");
        let header_row: String = (header_rect.x..header_rect.right())
            .map(|x| header_buf[(x, header_rect.y)].symbol())
            .collect();
        let typedef_col = header_row
            .find("typedef")
            .unwrap_or_else(|| panic!("typedef not found in header row: {header_row:?}"));
        let typedef_x = header_rect.x + header_row[..typedef_col].chars().count() as u16;
        for offset in 0.."typedef".len() as u16 {
            let cell = &header_buf[(typedef_x + offset, header_rect.y)];
            assert_eq!(cell.fg, expected_kw.fg.unwrap_or(theme::TEXT));
            assert_eq!(cell.modifier, expected_kw.add_modifier);
        }
    }

    #[test]
    fn open_file_in_tab_with_nowrap_and_changing_gutter_width_does_not_panic() {
        let mem = crate::fs::MemoryFs::with_cwd("/ws");
        let small1 = "/ws/small1.txt";
        let large = "/ws/large.txt";
        let small2 = "/ws/small2.txt";

        let small_content = "line 1\nline 2\nline 3\n";
        let mut large_content = String::new();
        for i in 1..=1200 {
            use std::fmt::Write as _;
            let _ = writeln!(large_content, "line {i}");
        }
        mem.add_file(small1, small_content);
        mem.add_file(large, large_content);
        mem.add_file(small2, "short a\nshort b\n");

        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport(small_content, 80, 24, false, small1.to_string(), rx);
        app.set_fs(mem);
        app.active_document_mut().compute_line_starts_with_no_wrap();
        assert!(!app.active_viewport().wrap());
        assert_eq!(app.editor_gutter_width(), 5);

        // <1000 lines -> >=1000 lines with wrap == false (gutter grows 5 -> 6).
        app.open_file_in_tab(large, OpenMode::ExistingOnly).unwrap();
        assert!(!app.active_viewport().wrap());
        assert_eq!(app.editor_gutter_width(), 6);
        assert_eq!(
            app.active_viewport().width(),
            (app.terminal_width - 6) as usize
        );
        assert!(!app.active_viewport().render_lines().is_empty());
        let large_buf = app.render_to_buffer();
        assert!(large_buf.area.width > 0 && large_buf.area.height > 0);

        // >=1000 lines -> <1000 lines with wrap == false (gutter shrinks 6 -> 5).
        app.open_file_in_tab(small2, OpenMode::ExistingOnly)
            .unwrap();
        assert!(!app.active_viewport().wrap());
        assert_eq!(app.editor_gutter_width(), 5);
        assert_eq!(
            app.active_viewport().width(),
            (app.terminal_width - 5) as usize
        );
        assert!(!app.active_viewport().render_lines().is_empty());
        let small_buf = app.render_to_buffer();
        assert!(small_buf.area.width > 0 && small_buf.area.height > 0);
    }

    #[test]
    fn sync_active_document_size_converges_on_narrow_terminal_and_tracks_explorer() {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport(
            "hello world this is a long line for sizing checks\nsecond line\n",
            95,
            19,
            true,
            "sizing.txt".to_string(),
            rx,
        );
        app.active_document_mut().refresh_window();
        assert_eq!(app.terminal_width, 100);
        assert_eq!(app.terminal_height, 24);
        assert_eq!(app.editor_gutter_width(), 5);
        assert_eq!(app.active_viewport().width(), 95);

        // Opening the explorer shrinks the editor width by explorer_width (33 at width 100).
        app.explorer.open = true;
        assert_eq!(app.editor_explorer_width(), 33);
        app.sync_active_document_size();
        assert_eq!(app.active_viewport().width(), 100 - 33 - 5);
        assert_eq!(app.active_viewport().width(), app.content_window_width());
        // Calling sync again must converge immediately without changing state.
        let render_len_open = app.active_viewport().render_lines().len();
        app.sync_active_document_size();
        assert_eq!(app.active_viewport().width(), 100 - 33 - 5);
        assert_eq!(app.active_viewport().render_lines().len(), render_len_open);

        // Explorer threshold: at terminal_width == 26 explorer is 14 cols; at 25 it collapses to 0.
        app.terminal_width = 26;
        assert_eq!(app.editor_explorer_width(), 14);
        app.sync_active_document_size();
        assert_eq!(app.active_viewport().width(), 26 - 14 - 5);

        app.terminal_width = 25;
        assert_eq!(app.editor_explorer_width(), 0);
        app.sync_active_document_size();
        assert_eq!(app.active_viewport().width(), 25 - 5);

        // Closing the explorer restores full terminal width minus gutter.
        app.terminal_width = 100;
        app.explorer.open = false;
        assert_eq!(app.editor_explorer_width(), 0);
        app.sync_active_document_size();
        assert_eq!(app.active_viewport().width(), 95);

        // Narrow terminal where terminal_width <= gutter_width clamps expected width to 1
        // (matching handle_resize's .max(1)) and converges cleanly without repeated resizes.
        app.terminal_width = 11;
        assert_eq!(
            EditorLayout::compute(
                Rect::new(0, 0, 11, 24),
                ExplorerVisibility::Closed,
                1_000_000_000
            )
            .content_width(),
            1
        );
        app.sync_active_document_size();
        assert_eq!(app.active_viewport().width(), 11 - 5);
        assert_eq!(app.active_viewport().width(), app.content_window_width());
        let expected_after_first = app.active_viewport().width();
        app.sync_active_document_size();
        assert_eq!(app.active_viewport().width(), expected_after_first);

        // Below minimum drawable width (terminal_width <= gutter_width == 5):
        // content_window_width stays >= 1 and sync_active_document_size is a safe no-op.
        app.terminal_width = 5;
        assert_eq!(app.content_window_width(), 1);
        app.sync_active_document_size();
        assert_eq!(app.active_viewport().width(), expected_after_first);
    }

    #[test]
    fn open_file_in_tab_keeps_wrap_lazy_for_large_single_line_file() {
        let mem = crate::fs::MemoryFs::with_cwd("/ws");
        let path = "/ws/minified.txt";
        // Single 200 KB line (~2,600+ wrapped visual rows at width 75).
        let single_line = "word ".repeat(40_000);
        mem.add_file(path, single_line);

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(80, 24, rx);
        app.set_fs(mem);
        app.open_file_in_tab(path, OpenMode::ExistingOnly).unwrap();

        assert!(app.active_viewport().wrap());
        let height = app.active_viewport().height();
        assert_eq!(height, 19);
        let render_len = app.active_viewport().render_lines().len();
        assert!(
            render_len >= height && render_len <= height + 2,
            "expected lazy wrapped render_lines near height + 1 ({}), got {render_len}",
            height + 1
        );
        assert!(app.active_viewport().has_pending_wrap_content());
    }

    #[test]
    fn open_file_in_tab_dot_with_unnamed_tab_rejects_directory() {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport("scratch\n", 80, 24, true, String::new(), rx);
        let cwd_identity = file_identity(&*app.fs, ".");
        assert_eq!(app.find_tab_by_identity(&cwd_identity), None);

        let err = app
            .open_file_in_tab(".", OpenMode::ExistingOnly)
            .expect_err("opening '.' must return a directory error");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(err.to_string(), "path is a directory");
        assert_eq!(app.editor().unwrap().len(), 1);
        assert!(app.active_document().file_path.is_empty());
    }

    #[test]
    fn html_and_css_files_enable_syntax_without_starting_lsp_or_disrupting_active_session() {
        let mem = crate::fs::MemoryFs::with_cwd("/ws");
        mem.add_file("/ws/Cargo.toml", "[package]\nname = \"ws\"\n");
        mem.add_file("/ws/src/main.rs", "fn main() {}\n");
        mem.add_file("/ws/index.html", "<div>hi</div>\n");
        mem.add_file("/ws/legacy.htm", "<p>legacy</p>\n");
        mem.add_file("/ws/styles.css", "body { color: #cba6f7; }\n");
        mem.add_file("/ws/target.html", "<p>target</p>\n");

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(80, 24, rx);
        app.set_fs(mem);
        let started = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(Language, u64)>::new()));
        let started_for_starter = std::sync::Arc::clone(&started);
        app.set_lsp_starter(move |language, _root_path, session_id| {
            started_for_starter
                .lock()
                .unwrap()
                .push((language, session_id));
            LspHandle::noop(session_id)
        });

        // Opening `.html`, `.htm`, and `.css` tabs attaches syntax highlighting
        // and never invokes the LSP starter.
        for path in ["/ws/index.html", "/ws/legacy.htm", "/ws/styles.css"] {
            app.open_file_in_tab(path, OpenMode::ExistingOnly).unwrap();
            assert!(
                app.active_document().syntax().is_some(),
                "expected syntax highlighter for {path}"
            );
            assert!(started.lock().unwrap().is_empty());
            assert!(!app.lsp.has_session());
        }

        // Opening a Rust file starts rust-analyzer and becomes ready.
        app.open_file_in_tab("/ws/src/main.rs", OpenMode::ExistingOnly)
            .unwrap();
        assert_eq!(*started.lock().unwrap(), vec![(Language::Rust, 1)]);
        let (lsp_tx, lsp_rx) = mpsc::channel();
        app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::Initialized {
            session_id: 1,
            sender: lsp_tx,
            server_capabilities: Box::default(),
            server_info: None,
        })))
        .unwrap();
        assert!(app.lsp.is_ready());
        // Drain the didOpen sent for main.rs.
        let _ = lsp_rx.try_recv();

        // Switching across `.html`, `.htm`, and `.css` tabs keeps rust-analyzer alive
        // and sends no didOpen or didChange notifications.
        for tab_idx in [0, 1, 2] {
            app.switch_tab(tab_idx);
            assert_eq!(*started.lock().unwrap(), vec![(Language::Rust, 1)]);
            assert!(app.lsp.is_active_session(1));
            assert!(app.lsp.is_ready());
            assert!(!app.active_document().lsp.is_open());
            assert!(matches!(lsp_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));

            app.active_document_mut().mode = Mode::Insert;
            app.handle_key_event(KeyEvent::new(
                KeyCode::Char('x'),
                crossterm::event::KeyModifiers::NONE,
            ));
            assert!(matches!(lsp_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        }

        // Switching back to Rust preserves the active session without restarting.
        app.switch_tab(3);
        assert_eq!(*started.lock().unwrap(), vec![(Language::Rust, 1)]);
        assert!(app.lsp.is_active_session(1));
        assert!(app.lsp.is_ready());

        // Definition navigation from Rust to an HTML target does not inherit the workspace root.
        let target_uri = gen_lsp_types::Uri::from("file:///ws/target.html".to_string());
        app.handle_lsp_definition(&[gen_lsp_types::Location::new(
            target_uri,
            gen_lsp_types::Range::new(
                gen_lsp_types::Position::new(0, 0),
                gen_lsp_types::Position::new(0, 0),
            ),
        )]);
        assert_eq!(app.active_document().file_path, "/ws/target.html");
        assert_eq!(
            *app.active_document().lsp_root_policy(),
            LspRootPolicy::DetectFromPath
        );
        assert!(app.lsp.is_active_session(1));
        assert!(!app.active_document().lsp.is_open());
        assert!(matches!(lsp_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn dotenv_files_enable_syntax_without_starting_lsp_or_disrupting_active_session() {
        let mem = crate::fs::MemoryFs::with_cwd("/ws");
        mem.add_file("/ws/Cargo.toml", "[package]\nname = \"ws\"\n");
        mem.add_file("/ws/src/main.rs", "fn main() {}\n");
        mem.add_file("/ws/.env", "PORT=8080\n");
        mem.add_file("/ws/.env.local", "DEBUG=true\n");

        let (_tx, rx) = mpsc::channel();
        let mut app = App::new_init(80, 24, rx);
        app.set_fs(mem);
        let started = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(Language, u64)>::new()));
        let started_for_starter = std::sync::Arc::clone(&started);
        app.set_lsp_starter(move |language, _root_path, session_id| {
            started_for_starter
                .lock()
                .unwrap()
                .push((language, session_id));
            LspHandle::noop(session_id)
        });

        // Opening `.env` and `.env.local` attaches syntax highlighting and never starts LSP.
        for path in ["/ws/.env", "/ws/.env.local"] {
            app.open_file_in_tab(path, OpenMode::ExistingOnly).unwrap();
            assert!(
                app.active_document().syntax().is_some(),
                "expected syntax highlighter for {path}"
            );
            assert!(started.lock().unwrap().is_empty());
            assert!(!app.lsp.has_session());
        }

        // Opening a Rust file starts rust-analyzer and becomes ready.
        app.open_file_in_tab("/ws/src/main.rs", OpenMode::ExistingOnly)
            .unwrap();
        assert_eq!(*started.lock().unwrap(), vec![(Language::Rust, 1)]);
        let (lsp_tx, lsp_rx) = mpsc::channel();
        app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::Initialized {
            session_id: 1,
            sender: lsp_tx,
            server_capabilities: Box::default(),
            server_info: None,
        })))
        .unwrap();
        assert!(app.lsp.is_ready());
        let _ = lsp_rx.try_recv();

        // Switching across `.env` and `.env.local` keeps rust-analyzer alive and sends no LSP messages.
        for tab_idx in [0, 1] {
            app.switch_tab(tab_idx);
            assert_eq!(*started.lock().unwrap(), vec![(Language::Rust, 1)]);
            assert!(app.lsp.is_active_session(1));
            assert!(app.lsp.is_ready());
            assert!(!app.active_document().lsp.is_open());
            assert!(matches!(lsp_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));

            app.active_document_mut().mode = Mode::Insert;
            app.handle_key_event(KeyEvent::new(
                KeyCode::Char('x'),
                crossterm::event::KeyModifiers::NONE,
            ));
            assert!(matches!(lsp_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        }

        // Switching back to Rust preserves the active session without restarting.
        app.switch_tab(2);
        assert_eq!(*started.lock().unwrap(), vec![(Language::Rust, 1)]);
        assert!(app.lsp.is_active_session(1));
        assert!(app.lsp.is_ready());
    }
}
