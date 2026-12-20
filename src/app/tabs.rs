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

pub(super) fn file_identity(path: &str) -> PathBuf {
    let abs = resolve_path(path);
    fs::canonicalize(&abs).unwrap_or(abs)
}

impl App {
    pub(super) fn content_window_width(&self) -> usize {
        (self.terminal_width.saturating_sub(5) as usize).max(1)
    }

    pub(super) fn content_window_height(&self) -> usize {
        (self.terminal_height.saturating_sub(5) as usize).max(1)
    }

    pub(super) fn maybe_start_lsp(&mut self) {
        if self.documents.is_empty() || !self.lsp_handles.is_empty() {
            return;
        }
        if language_id_for_path(&self.file_path) != Some("rust") {
            return;
        }
        let Some(mut starter) = self.lsp_starter.take() else {
            return;
        };
        let handle = starter();
        self.lsp_handles.push(handle);
    }

    pub(super) fn reset_active_transient_state(&mut self) {
        if let Some(doc) = self.documents.get_mut(self.active_document) {
            doc.completion = CompletionUiState::Closed;
            doc.code_actions = CodeActionUiState::Closed;
            doc.formatting_pending_version = None;
            doc.completion_resolve_started_at = None;
            doc.completion_popup_inner_width = None;
            doc.pending_operator = None;
            doc.hover_popup = None;
        }
        let kinds = [
            LspRequestKind::Completion,
            LspRequestKind::CompletionResolve,
            LspRequestKind::CodeAction,
            LspRequestKind::CodeActionResolve,
            LspRequestKind::Formatting,
            LspRequestKind::Definition,
            LspRequestKind::Hover,
        ];
        for kind in kinds {
            if self.pending_lsp_requests.remove(&kind).is_some()
                && let Some(ref tx) = self.to_lsp_tx
            {
                let _ = tx.send(ToLspMessage::Cancel(kind));
            }
        }
    }

    pub(super) fn sync_active_document_size(&mut self) {
        if self.documents.is_empty() || self.terminal_width < 11 || self.terminal_height < 11 {
            return;
        }
        let expected_w = self.terminal_width.saturating_sub(5) as usize;
        let expected_h = self.terminal_height.saturating_sub(5) as usize;
        if self.window_width != expected_w || self.window_height != expected_h {
            let w = self.terminal_width;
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

    fn find_tab_by_identity(&self, identity: &PathBuf) -> Option<usize> {
        self.documents
            .iter()
            .position(|doc| file_identity(&doc.file_path) == *identity)
    }

    pub(super) fn open_file_in_tab(
        &mut self,
        path: &str,
        create_if_missing: bool,
    ) -> io::Result<()> {
        if path.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no file path specified",
            ));
        }
        let identity = file_identity(path);
        if let Some(existing) = self.find_tab_by_identity(&identity) {
            self.switch_tab(existing);
            return Ok(());
        }
        let disk_path = PathBuf::from(path);
        if disk_path.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path is a directory",
            ));
        }
        let content = match fs::read_to_string(&disk_path) {
            Ok(content) => content,
            Err(err) if err.kind() == io::ErrorKind::NotFound && create_if_missing => {
                String::new()
            }
            Err(err) => return Err(err),
        };

        let is_rust = language_id_for_path(path) == Some("rust");
        let (parser, highlights_query, highlight_styles) = if is_rust {
            crate::rust_ide_features_setup::rust_syntax_highlighting_setup()
                .map_or((None, None, None), |(parser, query, styles)| {
                    (Some(parser), Some(query), Some(styles))
                })
        } else {
            (None, None, None)
        };

        let wrap = self
            .documents
            .get(self.active_document)
            .map(|doc| doc.wrap)
            .unwrap_or(true);
        let doc = Document::new(
            &content,
            self.content_window_width(),
            self.content_window_height(),
            wrap,
            parser,
            path.to_string(),
            highlights_query,
            highlight_styles,
        );

        if !self.documents.is_empty() {
            self.reset_active_transient_state();
        }
        self.documents.push(doc);
        self.active_document = self.documents.len() - 1;
        self.screen = Screen::Editor;
        if self.wrap {
            self.compute_line_starts_with_wrap();
        } else {
            self.compute_line_starts_with_no_wrap();
        }
        self.maybe_start_lsp();
        self.lsp_did_open();
        Ok(())
    }

    pub(super) fn request_close_current_tab(&mut self) {
        if self.documents.is_empty() {
            return;
        }
        if self.dirty {
            self.close_tab_confirm = true;
        } else {
            self.close_current_tab();
        }
    }

    pub(super) fn handle_close_tab_confirm_key(&mut self, key: KeyEvent) -> io::Result<()> {
        match key.code {
            KeyCode::Char('y') => {
                if let Err(err) = self.save_file() {
                    self.set_lsp_status(format!("Save failed: {err}"), MessageType::Error);
                    self.close_tab_confirm = false;
                    return Ok(());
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
        Ok(())
    }

    pub(super) fn close_current_tab(&mut self) {
        if self.documents.is_empty() {
            return;
        }
        self.lsp_did_close();
        self.reset_active_transient_state();
        let removed = self.active_document.min(self.documents.len() - 1);
        self.documents.remove(removed);
        if self.documents.is_empty() {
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
        self.lsp_did_open();
    }
}
