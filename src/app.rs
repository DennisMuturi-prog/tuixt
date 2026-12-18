use std::{
    cmp::{max, min},
    error::Error,
    fs, io,
    ops::Range,
    path::Path,
    sync::mpsc::{Receiver, Sender},
};

use crossterm::{cursor::SetCursorStyle, event::KeyEvent, execute};
use gen_lsp_types::{
    CompletionContext, CompletionItem, CompletionItemTextEdit, CompletionParams,
    CompletionTriggerKind, Diagnostic, DiagnosticSeverity, DidChangeTextDocumentParams,
    DidCloseTextDocumentParams, DidOpenTextDocumentParams, DidSaveTextDocumentParams,
    MessageActionItem, MessageType, PartialResultParams, Position as LspPosition, ProgressToken,
    Range as LspRange, ServerCapabilities, ServerInfo, TextDocumentContentChangeEvent,
    TextDocumentContentChangePartial, TextDocumentContentChangeWholeDocument,
    TextDocumentIdentifier, TextDocumentItem, TextDocumentPositionParams, TextDocumentSync,
    TextDocumentSyncKind, Uri, VersionedTextDocumentIdentifier, WorkDoneProgressParams,
};
use lsp_server::{Notification, RequestId, Response};
use ratatui::{
    DefaultTerminal, Frame,
    crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    layout::{Alignment, Constraint, Direction, Layout, Position},
    prelude::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Wrap},
};
use textwrap::{Options, wrap};
use tree_sitter::{
    InputEdit, Node as TSNode, Parser, Point, Query, QueryCursor, StreamingIterator, Tree,
};
use unicode_truncate::UnicodeTruncateStr;
use unicode_width::UnicodeWidthStr;
use url::Url;

use crate::{
    lsp_feat::{LspRequestKind, ToLspMessage},
    piece_tree::PieceTree,
    rust_ide_features_setup::path_to_uri,
};

pub struct App {
    exit: bool,
    mode: Mode,
    column_number: usize,
    row_number: usize,
    index: usize,
    buffer_start_index: usize,
    buffer: String,
    piece_tree: PieceTree,
    render_lines: Vec<TextEditorLine>,
    no_of_hard_lines_queried: usize,
    wrap: bool,
    window_height: usize,
    window_width: usize,
    line_column: usize,
    col_hint: usize,
    start_of_line: usize,
    undo_states: Vec<UndoRedoState>,
    redo_states: Vec<UndoRedoState>,
    top_visible_line: TopVisibleLine,
    parser: Option<Parser>,
    syntax_tree: Option<Tree>,
    highlights_query: Option<Query>,
    file_path: String,
    highlight_styles: Option<Vec<Style>>,
    start_of_visual_highlight: usize,
    yank_buffer: String,
    pending_operator: Option<PendingOperator>,
    ui_event_rx: Receiver<UIEvent>,
    to_lsp_tx: Option<Sender<ToLspMessage>>,
    server_capabilities: Option<ServerCapabilities>,
    server_info: Option<ServerInfo>,
    server_logs: Vec<ServerLog>,
    lsp_progress: Vec<LspProgressItem>,
    document_uri: Option<Uri>,
    document_version: i32,
    document_opened: bool,
    completion: CompletionUiState,
    diagnostics: Vec<Diagnostic>,
}
struct ServerLog {
    message: String,
    severity: MessageType,
}
struct LspProgressItem {
    token: ProgressToken,
    title: String,
    message: Option<String>,
    percentage: Option<u32>,
}
enum CompletionUiState {
    Closed,
    Pending {
        triggered_by_char: bool,
    },
    Open(CompletionState),
}
struct CompletionState {
    all_items: Vec<CompletionItem>,
    filtered_indices: Vec<usize>,
    is_incomplete: bool,
    selected: usize,
    scroll_offset: usize,
    triggered_by_char: bool,
}

#[derive(Default, Clone, Copy, PartialEq)]
struct TopVisibleLine {
    pos_into_render_lines: usize,
    hard_line_info: HardLineInfo,
}

#[derive(Default, Clone, Copy, PartialEq)]
struct HardLineInfo {
    start_idx_in_global_buf: usize,
    hard_line_no: usize,
    pos_into_render_lines: usize,
}

impl App {
    /// runs the application's main loop until the user quits
    pub fn new(
        initial_content: &str,
        window_width: usize,
        window_height: usize,
        wrap: bool,
        mut parser: Option<Parser>,
        file_path: String,
        highlights_query: Option<Query>,
        highlight_styles: Option<Vec<Style>>,
        ui_event_rx: Receiver<UIEvent>,
    ) -> Self {
        let piece_tree = PieceTree::new(initial_content);
        let mut buffer = String::with_capacity(window_height * window_width);
        piece_tree.get_lines_text(0, window_height, &mut buffer);
        let lines = Vec::with_capacity(window_height);
        let syntax_tree = parser.as_mut().and_then(|p| p.parse(initial_content, None));
        let document_uri = file_path_to_uri(&file_path);
        Self {
            piece_tree,
            buffer,
            render_lines: lines,
            window_height,
            window_width,
            wrap,
            start_of_line: 0,
            parser,
            syntax_tree,
            exit: false,
            mode: Mode::Normal,
            column_number: 0,
            row_number: 0,
            index: 0,
            buffer_start_index: 0,
            no_of_hard_lines_queried: 0,
            line_column: 0,
            col_hint: 0,
            undo_states: Vec::with_capacity(100),
            redo_states: Vec::with_capacity(100),
            top_visible_line: TopVisibleLine::default(),
            file_path,
            highlights_query,
            highlight_styles,
            start_of_visual_highlight: 0,
            yank_buffer: String::new(),
            pending_operator: None,
            ui_event_rx,
            to_lsp_tx: None,
            server_capabilities: None,
            server_info: None,
            server_logs: Vec::new(),
            lsp_progress: Vec::new(),
            document_uri,
            document_version: 0,
            document_opened: false,
            completion: CompletionUiState::Closed,
            diagnostics: Vec::new(),
        }
    }

    pub fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<(), Box<dyn Error>> {
        if self.wrap {
            self.compute_line_starts_with_wrap();
        } else {
            self.compute_line_starts_with_no_wrap();
        }
        while !self.exit {
            terminal.draw(|frame| self.draw(frame))?;
            self.handle_events()?;
        }
        Ok(())
    }

    fn draw(&self, frame: &mut Frame) {
        let area = frame.area();
        if area.width < 11 || area.height < 11 {
            let msg =
                Paragraph::new("Terminal too small, please resize").alignment(Alignment::Center);
            frame.render_widget(msg, area);
            return;
        }
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(2),
                Constraint::Min(1),
                Constraint::Length(3),
            ])
            .split(area);

        let title_block = Block::default()
            .borders(Borders::BOTTOM)
            .style(Style::default());
        let line_numbers_block = Block::default()
            .borders(Borders::RIGHT)
            .style(Style::default());

        let title = Paragraph::new(Text::styled(
            "Text editor",
            Style::default().fg(Color::Green),
        ))
        .block(title_block.clone());
        frame.render_widget(title, chunks[0]);
        let text_section = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(5), Constraint::Min(1)])
            .split(chunks[1]);

        let line_numbers = Paragraph::new(self.get_line_numbers_gutter())
            .block(line_numbers_block)
            .alignment(Alignment::Right);
        let text_content = Paragraph::new(self.get_display_content());
        frame.render_widget(text_content, text_section[1]);
        frame.render_widget(line_numbers, text_section[0]);
        if matches!(self.mode, Mode::Insert | Mode::Normal | Mode::Visual) {
            frame.set_cursor_position(Position::new(
                // Draw the cursor at the current position in the input field.
                // This position is can be controlled via the left and right arrow key
                text_section[1].x + self.column_number as u16,
                // Move one line down, from the border to the input line
                text_section[1].y + self.row_number as u16,
            ))
        }
        let footer_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(30),
                Constraint::Percentage(40),
                Constraint::Percentage(30),
            ])
            .split(chunks[2]);

        let mut no_of_hard_lines_passed = 0;
        for render_line in self
            .render_lines
            .iter()
            .skip(self.top_visible_line.pos_into_render_lines)
            .take(self.row_number)
        {
            match render_line.line_type {
                LineType::Independent => {
                    no_of_hard_lines_passed += 1;
                }
                LineType::End => {
                    no_of_hard_lines_passed += 1;
                }
                LineType::Empty => {
                    no_of_hard_lines_passed += 1;
                }
                _ => {}
            }
        }

        let current_navigation_text = vec![
            // The first half of the text
            match self.mode {
                Mode::Normal => Span::styled("Normal Mode", Style::default().fg(Color::Green)),
                Mode::Insert => Span::styled("Insert Mode", Style::default().fg(Color::Yellow)),
                Mode::Exiting => Span::styled("Exiting", Style::default().fg(Color::LightRed)),
                Mode::Visual => Span::styled("Visual mode", Style::default().fg(Color::LightRed)),
            }
            .to_owned(),
            // A white divider bar to separate the two sections
            Span::styled(" | ", Style::default().fg(Color::White)),
            // The final section of the text, with hints on what the user is editing
            Span::styled(
                format!(
                    "column {} row {} index:{}",
                    self.line_column + 1,
                    no_of_hard_lines_passed + self.top_visible_line.hard_line_info.hard_line_no + 1,
                    self.index
                ),
                Style::default().fg(Color::Green),
            ),
        ];
        let logs_footer = self.build_logs_footer();
        let logs_footer = Paragraph::new(logs_footer)
            .block(Block::default().borders(Borders::ALL));
        let mode_footer = Paragraph::new(Line::from(current_navigation_text))
            .block(Block::default().borders(Borders::ALL));
        let current_keys_hint = {
            match self.mode {
                Mode::Normal => Span::styled(
                    "(q) quit / (i) insert / (a) append / (v) visual / (ctrl+s) save",
                    Style::default().fg(Color::Red),
                ),
                Mode::Insert => Span::styled(
                    "(ESC) normal / (Ctrl+Space) complete",
                    Style::default().fg(Color::Red),
                ),
                Mode::Exiting => Span::styled("(q) to quit", Style::default().fg(Color::Red)),
                Mode::Visual => Span::styled(
                    "(d) delete / (y) yank / (c) change / (ESC) normal",
                    Style::default().fg(Color::Red),
                ),
            }
        };

        let key_notes_footer = Paragraph::new(Line::from(current_keys_hint))
            .block(Block::default().borders(Borders::ALL));

        frame.render_widget(mode_footer, footer_chunks[0]);
        frame.render_widget(logs_footer, footer_chunks[1]);
        frame.render_widget(key_notes_footer, footer_chunks[2]);

        if let Mode::Exiting = self.mode {
            // frame.render_widget(Clear, frame.area()); //this clears the entire screen and anything already drawn bila hel
            let popup_block = Block::default()
                .title("Y/N")
                .borders(Borders::NONE)
                .style(Style::default().bg(Color::DarkGray));

            let exit_text = Text::styled(
                "Would you save the file? (y/n)",
                Style::default().fg(Color::Red),
            );
            // the `trim: false` will stop the text from being cut off when over the edge of the block
            let exit_pop_up_area = centered_rect(60, 25, area);
            let exit_paragraph = Paragraph::new(exit_text)
                .block(popup_block)
                .wrap(Wrap { trim: false });
            frame.render_widget(exit_paragraph, exit_pop_up_area);
        }

        if matches!(self.mode, Mode::Insert)
            && let CompletionUiState::Open(ref completion) = self.completion
        {
            self.draw_completion_popup(frame, area, text_section[1], completion);
        }
    }

    pub fn save_file(&mut self) -> io::Result<()> {
        if self.file_path.is_empty() {
            return Ok(());
        }
        let mut content = String::with_capacity(self.piece_tree.get_tree_len());
        self.piece_tree.get_text(&mut content);
        fs::write(&self.file_path, &content)?;
        self.lsp_did_save(content);
        Ok(())
    }
    fn handle_events(&mut self) -> Result<(), Box<dyn Error>> {
        match self.ui_event_rx.recv()? {
            UIEvent::KeyPressEvent(key_event) => self.handle_key_event(key_event)?,
            UIEvent::PasteEvent(pasted_string) => {
                if let Mode::Insert = self.mode {
                    self.insert(self.index, &pasted_string);
                }
            }
            UIEvent::ResizeEvent { width, height } => {
                self.handle_resize(width, height);
            }
            UIEvent::LspInitialized {
                sender,
                server_capabilities,
                server_info,
            } => {
                self.to_lsp_tx = Some(sender);
                self.server_capabilities = Some(server_capabilities);
                self.server_info = server_info;
                self.lsp_did_open();
            }
            UIEvent::LspSetupFailed(setup_failure_msg) => {
                self.server_logs.push(ServerLog {
                    message: setup_failure_msg,
                    severity: MessageType::Error,
                });
            }
            UIEvent::LspLogs { message, severity } => {
                self.server_logs.push(ServerLog { message, severity });
            }
            UIEvent::LspShowMessageRequest {
                id,
                message,
                severity,
                actions: _,
            } => {
                self.server_logs.push(ServerLog { message, severity });
                if let Some(ref tx) = self.to_lsp_tx {
                    let _ = tx.send(ToLspMessage::Response(Response::new_ok(
                        id,
                        serde_json::Value::Null,
                    )));
                }
            }
            UIEvent::LspProgress { token, kind } => {
                self.handle_lsp_progress(token, kind);
            }
            UIEvent::LspDiagnostics {
                uri,
                version,
                diagnostics,
            } => {
                self.handle_lsp_diagnostics(uri, version, diagnostics);
            }
            UIEvent::LspCompletions {
                items,
                is_incomplete,
            } => {
                if !matches!(self.mode, Mode::Insert)
                    || matches!(self.completion, CompletionUiState::Closed)
                {
                    return Ok(());
                }
                let triggered_by_char = match &self.completion {
                    CompletionUiState::Pending { triggered_by_char } => *triggered_by_char,
                    CompletionUiState::Open(state) => state.triggered_by_char,
                    CompletionUiState::Closed => false,
                };
                let prefix = self.identifier_prefix_at_cursor();
                let filtered_indices = Self::filter_completion_items(&items, &prefix);
                if filtered_indices.is_empty() {
                    self.completion = CompletionUiState::Closed;
                } else {
                    self.completion = CompletionUiState::Open(CompletionState {
                        all_items: items,
                        filtered_indices,
                        is_incomplete,
                        selected: 0,
                        scroll_offset: 0,
                        triggered_by_char,
                    });
                }
            }
        }
        Ok(())
    }

    fn byte_offset_to_lsp_position(&self, byte_offset: usize) -> LspPosition {
        let clamped = byte_offset.min(self.piece_tree.get_tree_len());
        let mut low = 0usize;
        let mut high = self.piece_tree.get_line_feed_count();
        while low < high {
            let mid = low + (high - low + 1) / 2;
            if self.piece_tree.get_start_offset_of_a_line(mid) <= clamped {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        let line = low;
        let line_start = self.piece_tree.get_start_offset_of_a_line(line);
        let mut prefix = String::new();
        self.piece_tree
            .get_sub_text(&mut prefix, line_start, clamped.saturating_sub(line_start));
        LspPosition::new(line as u32, prefix.encode_utf16().count() as u32)
    }

    fn lsp_position_to_byte_offset(&self, pos: LspPosition) -> usize {
        let line = pos.line as usize;
        let total_lines = self.piece_tree.get_line_feed_count() + 1;
        if line >= total_lines {
            return self.piece_tree.get_tree_len();
        }
        let line_start = self.piece_tree.get_start_offset_of_a_line(line);
        let mut line_text = String::new();
        self.piece_tree.get_line_text(line, &mut line_text);
        let trimmed = line_text.trim_end_matches(&['\r', '\n'][..]);
        let mut utf16_col = 0u32;
        for (byte_idx, ch) in trimmed.char_indices() {
            if utf16_col >= pos.character {
                return line_start + byte_idx;
            }
            utf16_col += ch.len_utf16() as u32;
        }
        line_start + trimmed.len()
    }

    fn uses_full_document_sync(&self) -> bool {
        match self
            .server_capabilities
            .as_ref()
            .and_then(|caps| caps.text_document_sync.as_ref())
        {
            Some(TextDocumentSync::Kind(kind)) => *kind == TextDocumentSyncKind::Full,
            Some(TextDocumentSync::Options(opts)) => {
                opts.change == Some(TextDocumentSyncKind::Full)
            }
            None => false,
        }
    }

    fn send_lsp_notification(&self, method: &str, params: serde_json::Value) {
        if let Some(ref tx) = self.to_lsp_tx {
            let _ = tx.send(ToLspMessage::Notification(Notification {
                method: method.to_string(),
                params,
            }));
        }
    }

    fn lsp_did_open(&mut self) {
        if self.document_opened || !self.file_path.ends_with(".rs") {
            return;
        }
        let Some(ref uri) = self.document_uri else {
            return;
        };
        if self.to_lsp_tx.is_none() {
            return;
        }
        let mut text = String::with_capacity(self.piece_tree.get_tree_len());
        self.piece_tree.get_text(&mut text);
        let params = DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: "rust".into(),
                version: self.document_version,
                text,
            },
        };
        self.send_lsp_notification(
            "textDocument/didOpen",
            serde_json::to_value(params).unwrap(),
        );
        self.document_opened = true;
    }

    fn lsp_did_change_incremental(&mut self, start: LspPosition, end: LspPosition, text: String) {
        if !self.document_opened {
            return;
        }
        if self.uses_full_document_sync() {
            self.lsp_did_change_full();
            return;
        }
        let Some(ref uri) = self.document_uri else {
            return;
        };
        self.document_version += 1;
        let change = TextDocumentContentChangeEvent::TextDocumentContentChangePartial(
            TextDocumentContentChangePartial::new(LspRange::new(start, end), None, text),
        );
        let params = DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                text_document_identifier: TextDocumentIdentifier { uri: uri.clone() },
                version: self.document_version,
            },
            content_changes: vec![change],
        };
        self.send_lsp_notification(
            "textDocument/didChange",
            serde_json::to_value(params).unwrap(),
        );
    }

    fn lsp_did_change_full(&mut self) {
        if !self.document_opened {
            return;
        }
        let Some(ref uri) = self.document_uri else {
            return;
        };
        self.document_version += 1;
        let mut text = String::with_capacity(self.piece_tree.get_tree_len());
        self.piece_tree.get_text(&mut text);
        let change = TextDocumentContentChangeEvent::TextDocumentContentChangeWholeDocument(
            TextDocumentContentChangeWholeDocument { text },
        );
        let params = DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                text_document_identifier: TextDocumentIdentifier { uri: uri.clone() },
                version: self.document_version,
            },
            content_changes: vec![change],
        };
        self.send_lsp_notification(
            "textDocument/didChange",
            serde_json::to_value(params).unwrap(),
        );
    }

    fn lsp_did_save(&self, text: String) {
        if !self.document_opened {
            return;
        }
        let Some(ref uri) = self.document_uri else {
            return;
        };
        let params = DidSaveTextDocumentParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            text: Some(text),
        };
        self.send_lsp_notification(
            "textDocument/didSave",
            serde_json::to_value(params).unwrap(),
        );
    }

    fn lsp_did_close(&mut self) {
        if !self.document_opened {
            return;
        }
        let Some(ref uri) = self.document_uri else {
            return;
        };
        let params = DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
        };
        self.send_lsp_notification(
            "textDocument/didClose",
            serde_json::to_value(params).unwrap(),
        );
        self.document_opened = false;
    }

    fn request_completions(
        &mut self,
        trigger_kind: CompletionTriggerKind,
        trigger_character: Option<String>,
    ) {
        if !self.document_opened {
            return;
        }
        let Some(ref tx) = self.to_lsp_tx else {
            return;
        };
        let Some(ref uri) = self.document_uri else {
            return;
        };
        let triggered_by_char = trigger_character.is_some();
        if !matches!(self.completion, CompletionUiState::Open(_)) {
            self.completion = CompletionUiState::Pending { triggered_by_char };
        }
        let position = self.byte_offset_to_lsp_position(self.index);
        let context = Some(CompletionContext {
            trigger_kind,
            trigger_character,
        });
        let params = CompletionParams {
            context,
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position,
            },
        };
        let _ = tx.send(ToLspMessage::Request {
            method: "textDocument/completion".to_string(),
            params: serde_json::to_value(params).unwrap(),
            kind: LspRequestKind::Completion,
        });
    }

    fn is_completion_trigger_char(&self, ch: char) -> bool {
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        if let Some(ref caps) = self.server_capabilities
            && let Some(ref provider) = caps.completion_provider
            && let Some(ref triggers) = provider.trigger_characters
        {
            return triggers.iter().any(|t| t == s);
        }
        ch == '.' || ch == ':'
    }

    fn update_completion_after_char(&mut self, value: char, encoded: &str) {
        if self.is_completion_trigger_char(value) {
            self.completion = CompletionUiState::Closed;
            self.request_completions(
                CompletionTriggerKind::TriggerCharacter,
                Some(encoded.to_string()),
            );
            return;
        }
        if !(value.is_alphanumeric() || value == '_') {
            self.completion = CompletionUiState::Closed;
            return;
        }
        let prefix = self.identifier_prefix_at_cursor();
        match &mut self.completion {
            CompletionUiState::Closed => {
                if !self.is_cursor_in_comment_or_string() {
                    self.request_completions(CompletionTriggerKind::Invoked, None);
                }
            }
            CompletionUiState::Pending { .. } => {}
            CompletionUiState::Open(state) => {
                if state.is_incomplete {
                    self.request_completions(
                        CompletionTriggerKind::TriggerForIncompleteCompletions,
                        None,
                    );
                } else {
                    state.filtered_indices = Self::filter_completion_items(&state.all_items, &prefix);
                    state.selected = 0;
                    state.scroll_offset = 0;
                    if state.filtered_indices.is_empty() {
                        self.completion = CompletionUiState::Closed;
                    }
                }
            }
        }
    }

    fn update_completion_after_backspace(&mut self) {
        let prefix = self.identifier_prefix_at_cursor();
        match &mut self.completion {
            CompletionUiState::Closed => {}
            CompletionUiState::Pending { triggered_by_char } => {
                if prefix.is_empty() && !*triggered_by_char {
                    self.completion = CompletionUiState::Closed;
                }
            }
            CompletionUiState::Open(state) => {
                if prefix.is_empty() && !state.triggered_by_char {
                    self.completion = CompletionUiState::Closed;
                } else if state.is_incomplete {
                    self.request_completions(
                        CompletionTriggerKind::TriggerForIncompleteCompletions,
                        None,
                    );
                } else {
                    state.filtered_indices = Self::filter_completion_items(&state.all_items, &prefix);
                    state.selected = 0;
                    state.scroll_offset = 0;
                    if state.filtered_indices.is_empty() {
                        self.completion = CompletionUiState::Closed;
                    }
                }
            }
        }
    }

    fn is_cursor_in_comment_or_string(&self) -> bool {
        let Some(ref tree) = self.syntax_tree else {
            return false;
        };
        let probe = self.index.saturating_sub(1);
        let Some(mut node) = tree.root_node().descendant_for_byte_range(probe, probe) else {
            return false;
        };
        loop {
            if matches!(
                node.kind(),
                "line_comment"
                    | "block_comment"
                    | "string_literal"
                    | "raw_string_literal"
                    | "char_literal"
                    | "byte_string_literal"
                    | "raw_byte_string_literal"
            ) {
                return true;
            }
            match node.parent() {
                Some(parent) => node = parent,
                None => return false,
            }
        }
    }

    fn filter_completion_items(items: &[CompletionItem], prefix: &str) -> Vec<usize> {
        if prefix.is_empty() {
            return (0..items.len()).collect();
        }
        let needle: Vec<char> = prefix.chars().flat_map(|c| c.to_lowercase()).collect();
        let mut prefix_matches = Vec::new();
        let mut fuzzy_matches = Vec::new();

        for (idx, item) in items.iter().enumerate() {
            let text = item.filter_text.as_deref().unwrap_or(&item.label);
            let hay: Vec<char> = text.chars().flat_map(|c| c.to_lowercase()).collect();
            if hay.starts_with(&needle) {
                prefix_matches.push(idx);
            } else if Self::is_subsequence(&needle, &hay) {
                fuzzy_matches.push(idx);
            }
        }

        prefix_matches.extend(fuzzy_matches);
        prefix_matches
    }

    fn is_subsequence(needle: &[char], hay: &[char]) -> bool {
        let mut n_idx = 0;
        for &ch in hay {
            if n_idx < needle.len() && ch == needle[n_idx] {
                n_idx += 1;
            }
        }
        n_idx == needle.len()
    }

    fn accept_selected_completion(&mut self) {
        let old = std::mem::replace(&mut self.completion, CompletionUiState::Closed);
        let CompletionUiState::Open(state) = old else {
            return;
        };
        let Some(&item_idx) = state.filtered_indices.get(state.selected) else {
            return;
        };
        let Some(item) = state.all_items.get(item_idx) else {
            return;
        };
        match &item.text_edit {
            Some(CompletionItemTextEdit::TextEdit(edit)) => {
                let start = self.lsp_position_to_byte_offset(edit.range.start);
                let end = self.lsp_position_to_byte_offset(edit.range.end);
                if end > start {
                    self.delete(start, end - start);
                }
                if !edit.new_text.is_empty() {
                    self.insert(start, &edit.new_text);
                }
            }
            Some(CompletionItemTextEdit::InsertReplaceEdit(edit)) => {
                let start = self.lsp_position_to_byte_offset(edit.replace.start);
                let end = self.lsp_position_to_byte_offset(edit.replace.end);
                if end > start {
                    self.delete(start, end - start);
                }
                if !edit.new_text.is_empty() {
                    self.insert(start, &edit.new_text);
                }
            }
            None => {
                let insert_str = item
                    .insert_text
                    .as_deref()
                    .unwrap_or(&item.label)
                    .to_string();
                let prefix_len = self.identifier_prefix_at_cursor().len();
                let start = self.index.saturating_sub(prefix_len);
                if prefix_len > 0 {
                    self.delete(start, prefix_len);
                }
                if !insert_str.is_empty() {
                    self.insert(start, &insert_str);
                }
            }
        }
    }

    fn identifier_prefix_at_cursor(&self) -> String {
        if self.index == 0 {
            return String::new();
        }
        let line_start = self
            .piece_tree
            .get_start_offset_of_a_line(self.byte_offset_to_lsp_position(self.index).line as usize);
        let mut before = String::new();
        self.piece_tree
            .get_sub_text(&mut before, line_start, self.index.saturating_sub(line_start));
        let mut start_in_before = before.len();
        for (idx, ch) in before.char_indices().rev() {
            if ch.is_alphanumeric() || ch == '_' {
                start_in_before = idx;
            } else {
                break;
            }
        }
        before[start_in_before..].to_string()
    }

    fn draw_completion_popup(
        &self,
        frame: &mut Frame,
        area: Rect,
        text_area: Rect,
        completion: &CompletionState,
    ) {
        if completion.filtered_indices.is_empty() {
            return;
        }
        const MAX_VISIBLE: usize = 8;
        let visible_count = completion.filtered_indices.len().min(MAX_VISIBLE);
        let popup_height = (visible_count as u16) + 2;
        let max_label_width = completion
            .filtered_indices
            .iter()
            .skip(completion.scroll_offset)
            .take(visible_count)
            .filter_map(|&idx| completion.all_items.get(idx))
            .map(|item| {
                let detail_len = item
                    .detail
                    .as_ref()
                    .map(|d| d.width() + 2)
                    .unwrap_or(0);
                item.label.width() + detail_len
            })
            .max()
            .unwrap_or(10)
            .clamp(16, 56) as u16;
        let popup_width = (max_label_width + 4).min(area.width);

        let cursor_x = text_area.x + self.column_number as u16;
        let cursor_y = text_area.y + self.row_number as u16;

        let x = cursor_x.min(area.x + area.width.saturating_sub(popup_width));
        let y = if cursor_y + 1 + popup_height <= area.y + area.height {
            cursor_y + 1
        } else {
            cursor_y.saturating_sub(popup_height)
        };

        let popup_rect = Rect::new(x, y, popup_width, popup_height.min(area.height));
        let items: Vec<ListItem> = completion
            .filtered_indices
            .iter()
            .enumerate()
            .skip(completion.scroll_offset)
            .take(visible_count)
            .filter_map(|(vis_idx, &item_idx)| {
                let item = completion.all_items.get(item_idx)?;
                let mut spans = vec![Span::raw(&item.label)];
                if let Some(ref detail) = item.detail {
                    spans.push(Span::styled(
                        format!("  {}", detail),
                        Style::default().fg(Color::DarkGray),
                    ));
                }
                let style = if vis_idx == completion.selected {
                    Style::default()
                        .bg(Color::Blue)
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                Some(ListItem::new(Line::from(spans)).style(style))
            })
            .collect();

        let list = List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .title("Completions")
                .style(Style::default().bg(Color::Black)),
        );
        frame.render_widget(Clear, popup_rect);
        frame.render_widget(list, popup_rect);
    }

    fn handle_lsp_progress(&mut self, token: ProgressToken, kind: LspProgressKind) {
        match kind {
            LspProgressKind::Begin {
                title,
                message,
                percentage,
            } => {
                if let Some(existing) = self.lsp_progress.iter_mut().find(|p| p.token == token) {
                    existing.title = title;
                    existing.message = message;
                    existing.percentage = percentage;
                } else {
                    self.lsp_progress.push(LspProgressItem {
                        token,
                        title,
                        message,
                        percentage,
                    });
                }
            }
            LspProgressKind::Report {
                message,
                percentage,
            } => {
                if let Some(existing) = self.lsp_progress.iter_mut().find(|p| p.token == token) {
                    if message.is_some() {
                        existing.message = message;
                    }
                    if percentage.is_some() {
                        existing.percentage = percentage;
                    }
                }
            }
            LspProgressKind::End { message: _ } => {
                self.lsp_progress.retain(|p| p.token != token);
            }
        }
    }

    fn handle_lsp_diagnostics(
        &mut self,
        uri: Uri,
        version: Option<i32>,
        mut diagnostics: Vec<Diagnostic>,
    ) {
        if self.document_uri.as_ref() != Some(&uri) {
            return;
        }
        if version.is_some_and(|v| v < self.document_version) {
            return;
        }
        diagnostics.sort_by(|a, b| {
            a.range
                .start
                .line
                .cmp(&b.range.start.line)
                .then_with(|| a.range.start.character.cmp(&b.range.start.character))
                .then_with(|| {
                    Self::diagnostic_severity_rank(a.severity)
                        .cmp(&Self::diagnostic_severity_rank(b.severity))
                })
        });
        self.diagnostics = diagnostics;
    }

    fn diagnostic_severity_rank(severity: Option<DiagnosticSeverity>) -> u8 {
        match severity {
            Some(DiagnosticSeverity::Error) => 0,
            Some(DiagnosticSeverity::Warning) => 1,
            Some(DiagnosticSeverity::Information) => 2,
            Some(DiagnosticSeverity::Hint) => 3,
            Some(DiagnosticSeverity::Custom(_)) | None => 4,
        }
    }

    fn diagnostic_color(severity: DiagnosticSeverity) -> Color {
        match severity {
            DiagnosticSeverity::Error => Color::Red,
            DiagnosticSeverity::Warning => Color::Yellow,
            DiagnosticSeverity::Information => Color::Cyan,
            DiagnosticSeverity::Hint | DiagnosticSeverity::Custom(_) => Color::DarkGray,
        }
    }

    fn diagnostic_message_text(diag: &Diagnostic) -> &str {
        match &diag.message {
            gen_lsp_types::Message::String(s) => s.as_str(),
            gen_lsp_types::Message::MarkupContent(mc) => mc.value.as_str(),
        }
    }

    fn line_diagnostic_severity(&self, line_no: usize) -> Option<DiagnosticSeverity> {
        let line_u32 = line_no as u32;
        self.diagnostics
            .iter()
            .filter(|d| d.range.start.line <= line_u32 && d.range.end.line >= line_u32)
            .map(|d| d.severity.unwrap_or(DiagnosticSeverity::Error))
            .min_by_key(|sev| Self::diagnostic_severity_rank(Some(*sev)))
    }

    fn diagnostic_at_cursor_or_line(&self) -> Option<&Diagnostic> {
        let cursor_pos = self.byte_offset_to_lsp_position(self.index);
        self.diagnostics
            .iter()
            .filter(|d| {
                d.range.start.line <= cursor_pos.line && d.range.end.line >= cursor_pos.line
            })
            .min_by_key(|d| {
                let contains_cursor = (d.range.start.line < cursor_pos.line
                    || d.range.start.character <= cursor_pos.character)
                    && (d.range.end.line > cursor_pos.line
                        || d.range.end.character >= cursor_pos.character);
                (
                    u8::from(!contains_cursor),
                    Self::diagnostic_severity_rank(d.severity),
                )
            })
    }

    fn diagnostic_counts(&self) -> (usize, usize) {
        let mut errors = 0;
        let mut warnings = 0;
        for d in &self.diagnostics {
            match d.severity {
                Some(DiagnosticSeverity::Error) | None => errors += 1,
                Some(DiagnosticSeverity::Warning) => warnings += 1,
                _ => {}
            }
        }
        (errors, warnings)
    }

    fn visible_diagnostic_ranges(
        &self,
        visible_start: usize,
        visible_end: usize,
    ) -> Vec<(DiagnosticSeverity, Range<usize>)> {
        let tree_len = self.piece_tree.get_tree_len();
        let mut ranges = Vec::new();
        for d in &self.diagnostics {
            let start = self.lsp_position_to_byte_offset(d.range.start);
            let mut end = self.lsp_position_to_byte_offset(d.range.end);
            if end <= start {
                end = min(start + 1, tree_len);
            }
            if end <= visible_start || start >= visible_end {
                continue;
            }
            let clamped_start = max(start, visible_start);
            let clamped_end = min(end, visible_end);
            if clamped_start < clamped_end {
                ranges.push((
                    d.severity.unwrap_or(DiagnosticSeverity::Error),
                    clamped_start..clamped_end,
                ));
            }
        }
        ranges
    }

    fn jump_to_diagnostic(&mut self, forward: bool) {
        if self.diagnostics.is_empty() {
            return;
        }
        let cursor_offset = self.index;
        let targets: Vec<(usize, usize)> = self
            .diagnostics
            .iter()
            .map(|d| {
                (
                    d.range.start.line as usize,
                    self.lsp_position_to_byte_offset(d.range.start),
                )
            })
            .collect();

        let (target_line, target_offset) = if forward {
            targets
                .iter()
                .copied()
                .find(|&(_, off)| off > cursor_offset)
                .unwrap_or(targets[0])
        } else {
            targets
                .iter()
                .copied()
                .rev()
                .find(|&(_, off)| off < cursor_offset)
                .unwrap_or(*targets.last().unwrap())
        };

        let buf_end = self.buffer_start_index + self.buffer.len();
        if target_offset < self.buffer_start_index || target_offset >= buf_end {
            let new_top_line = target_line.saturating_sub(self.window_height / 2);
            self.buffer_start_index = self.piece_tree.get_start_offset_of_a_line(new_top_line);
            self.top_visible_line = TopVisibleLine {
                pos_into_render_lines: 0,
                hard_line_info: HardLineInfo {
                    start_idx_in_global_buf: self.buffer_start_index,
                    hard_line_no: new_top_line,
                    pos_into_render_lines: 0,
                },
            };
            self.refresh_content_for_current_visible_window();
        }
        self.index = target_offset;
        if target_offset < self.top_visible_line.hard_line_info.start_idx_in_global_buf {
            self.compute_position_from_index_due_to_deletion();
        } else {
            self.compute_position_from_index_due_to_insertion();
        }
        self.compute_new_horizontal_start_line();
    }

    fn format_progress_item(item: &LspProgressItem) -> String {
        let mut out = item.title.clone();
        if let Some(pct) = item.percentage {
            out.push_str(&format!(" {}%", pct));
        }
        if let Some(ref msg) = item.message
            && !msg.is_empty()
        {
            out.push_str(": ");
            out.push_str(msg);
        }
        out
    }

    fn build_logs_footer(&self) -> Line<'_> {
        let mut spans = Vec::with_capacity(6);
        let (errors, warnings) = self.diagnostic_counts();
        if errors > 0 || warnings > 0 {
            if errors > 0 {
                spans.push(Span::styled(
                    format!("E:{errors}"),
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ));
            }
            if warnings > 0 {
                if !spans.is_empty() {
                    spans.push(Span::raw(" "));
                }
                spans.push(Span::styled(
                    format!("W:{warnings}"),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ));
            }
        }

        if self.lsp_progress.is_empty()
            && let Some(diag) = self.diagnostic_at_cursor_or_line()
        {
            if !spans.is_empty() {
                spans.push(Span::raw(" | "));
            }
            let color = Self::diagnostic_color(diag.severity.unwrap_or(DiagnosticSeverity::Error));
            let msg_text = Self::diagnostic_message_text(diag);
            let single_line_msg = msg_text.lines().next().unwrap_or(msg_text);
            spans.push(Span::styled(single_line_msg, Style::default().fg(color)));
            return Line::from(spans);
        }

        if !self.lsp_progress.is_empty() {
            if !spans.is_empty() {
                spans.push(Span::raw(" | "));
            }
            let progress_text = self
                .lsp_progress
                .iter()
                .map(Self::format_progress_item)
                .collect::<Vec<_>>()
                .join(" | ");
            spans.push(Span::styled(
                progress_text,
                Style::default().fg(Color::Cyan),
            ));
            return Line::from(spans);
        }

        if let Some(ref server_info) = self.server_info {
            if !spans.is_empty() {
                spans.push(Span::raw(" | "));
            }
            spans.push(Span::styled(
                &server_info.name,
                Style::default().fg(Color::Green),
            ));
        }

        if let Some(log) = self.server_logs.last() {
            if !spans.is_empty() {
                spans.push(Span::raw(" | "));
            }
            let color = match log.severity {
                MessageType::Error => Color::Red,
                MessageType::Warning => Color::Yellow,
                MessageType::Info | MessageType::Log | MessageType::Custom(_) => Color::Green,
                MessageType::Debug => Color::Blue,
            };
            spans.push(Span::styled(&log.message, Style::default().fg(color)));
        } else if spans.is_empty() && self.file_path.ends_with(".rs") {
            spans.push(Span::styled(
                "LSP starting...",
                Style::default().fg(Color::Yellow),
            ));
        }

        Line::from(spans)
    }

    fn handle_events_2(&mut self) -> io::Result<()> {
        match event::read()? {
            Event::Key(key) => self.handle_key_event(key)?,
            Event::Paste(pasted_string) => {}
            Event::Resize(width, height) => {
                self.handle_resize(width, height);
            }
            _ => (),
        }
        Ok(())
    }

    fn handle_resize(&mut self, width: u16, height: u16) {
        if height < 11 || width < 11 {
            return;
        }

        let height = (height - 6) as usize;
        let width = (width - 5) as usize;

        let width_changed = self.window_width != width;
        let height_changed = self.window_height != height;

        self.window_width = width;
        self.window_height = height;

        let total_lines = self.piece_tree.get_line_feed_count() + 1;

        if width_changed && self.wrap {
            self.top_visible_line.hard_line_info.pos_into_render_lines = 0;
            self.top_visible_line.pos_into_render_lines = 0;
            self.buffer_start_index = self.top_visible_line.hard_line_info.start_idx_in_global_buf;
            self.refresh_content_for_current_visible_window();
            while self.index >= self.buffer_start_index + self.buffer.len()
                && self.top_visible_line.hard_line_info.hard_line_no + self.no_of_hard_lines_queried
                    < total_lines
            {
                self.request_more_lines();
            }
            self.compute_position_from_index_due_to_insertion();
        } else if height_changed && self.row_number >= self.window_height {
            self.compute_position_from_index_due_to_insertion();
        }

        if width_changed {
            self.compute_new_horizontal_start_line();
        }

        while self
            .render_lines
            .len()
            .saturating_sub(self.top_visible_line.pos_into_render_lines)
            < self.window_height
            && self.top_visible_line.hard_line_info.hard_line_no + self.no_of_hard_lines_queried
                < total_lines
        {
            self.request_more_lines();
        }
    }

    fn current_hard_line(&self) -> usize {
        let mut no_of_hard_lines_passed = 0;
        for render_line in self
            .render_lines
            .iter()
            .skip(self.top_visible_line.pos_into_render_lines)
            .take(self.row_number)
        {
            if matches!(
                render_line.line_type,
                LineType::Independent | LineType::End | LineType::Empty
            ) {
                no_of_hard_lines_passed += 1;
            }
        }
        self.top_visible_line.hard_line_info.hard_line_no + no_of_hard_lines_passed
    }

    fn current_line_byte_range(&self) -> Range<usize> {
        let line_no = self.current_hard_line();
        let line_start = self.piece_tree.get_start_offset_of_a_line(line_no);
        let total_lines = self.piece_tree.get_line_feed_count() + 1;
        let line_end = if line_no + 1 < total_lines {
            self.piece_tree.get_start_offset_of_a_line(line_no + 1)
        } else {
            self.piece_tree.get_tree_len()
        };
        line_start..line_end
    }

    fn yank_current_line(&mut self) {
        let range = self.current_line_byte_range();
        if !range.is_empty() {
            self.yank_buffer.clear();
            self.piece_tree
                .get_sub_text(&mut self.yank_buffer, range.start, range.len());
        }
    }

    fn delete_current_line(&mut self) {
        let line_no = self.current_hard_line();
        let mut range = self.current_line_byte_range();
        let total_lines = self.piece_tree.get_line_feed_count() + 1;
        if line_no + 1 == total_lines && line_no > 0 {
            range.start = range.start.saturating_sub(1);
            if range.start > 0
                && self
                    .piece_tree
                    .get_bytes_starting_at(range.start - 1)
                    .first()
                    == Some(&b'\r')
            {
                range.start -= 1;
            }
        }
        if !range.is_empty() {
            self.yank_buffer.clear();
            self.piece_tree
                .get_sub_text(&mut self.yank_buffer, range.start, range.len());
            self.delete(range.start, range.len());
        }
    }

    fn move_to_col_on_current_line(&mut self, target_col: usize) {
        let line_width =
            self.render_lines[self.top_visible_line.pos_into_render_lines + self.row_number].width;
        self.line_column = min(target_col, line_width.saturating_sub(1));
        self.col_hint = target_col;
        self.start_of_line = self.line_column.saturating_sub(self.window_width);
        self.column_number = self.line_column - self.start_of_line;
        self.compute_index_from_row_and_col();
        self.compute_new_horizontal_start_line();
    }

    fn handle_normal_navigation(&mut self, key_code: KeyCode) {
        match key_code {
            KeyCode::Left | KeyCode::Char('h') => {
                if self.line_column > 0 {
                    self.move_left();
                    self.col_hint = self.line_column;
                    self.compute_new_horizontal_start_line();
                }
            }
            // i did this because my right arrow button is damaged,so am i using the page down to simulate it
            KeyCode::Right | KeyCode::PageDown | KeyCode::Char('l') => {
                let line_width = self.render_lines
                    [self.top_visible_line.pos_into_render_lines + self.row_number]
                    .width;
                if self.line_column + 1 < line_width {
                    self.move_right();
                    self.col_hint = self.line_column;
                    self.compute_new_horizontal_start_line();
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_up();
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_down();
            }
            KeyCode::Char('0') | KeyCode::Home => {
                self.move_to_col_on_current_line(0);
            }
            KeyCode::Char('$') | KeyCode::End => {
                self.move_to_col_on_current_line(usize::MAX);
            }
            _ => {}
        }
    }

    fn handle_key_event(&mut self, key: event::KeyEvent) -> io::Result<()> {
        if key.kind == event::KeyEventKind::Release {
            return Ok(());
        }
        match self.mode {
            Mode::Normal => {
                if let Some(op) = self.pending_operator.take() {
                    match (op, key.code) {
                        (PendingOperator::Delete, KeyCode::Char('d')) => {
                            self.delete_current_line();
                        }
                        (PendingOperator::Yank, KeyCode::Char('y')) => {
                            self.yank_current_line();
                        }
                        (PendingOperator::NextBracket, KeyCode::Char('d')) => {
                            self.jump_to_diagnostic(true);
                        }
                        (PendingOperator::PrevBracket, KeyCode::Char('d')) => {
                            self.jump_to_diagnostic(false);
                        }
                        _ => {}
                    }
                    return Ok(());
                }
                match key.code {
                    KeyCode::Char('i') => {
                        self.mode = Mode::Insert;
                        execute!(std::io::stdout(), SetCursorStyle::BlinkingBar)?;
                    }
                    KeyCode::Char('a') => {
                        let line_width = self.render_lines
                            [self.top_visible_line.pos_into_render_lines + self.row_number]
                            .width;
                        if self.line_column < line_width {
                            self.move_right();
                            self.col_hint = self.line_column;
                            self.compute_new_horizontal_start_line();
                        }
                        self.mode = Mode::Insert;
                        execute!(std::io::stdout(), SetCursorStyle::BlinkingBar)?;
                    }
                    KeyCode::Char('v') => {
                        self.start_of_visual_highlight = self.index;
                        self.mode = Mode::Visual;
                    }
                    KeyCode::Char('d') => {
                        self.pending_operator = Some(PendingOperator::Delete);
                    }
                    KeyCode::Char('y') => {
                        self.pending_operator = Some(PendingOperator::Yank);
                    }
                    KeyCode::Char(']') => {
                        self.pending_operator = Some(PendingOperator::NextBracket);
                    }
                    KeyCode::Char('[') => {
                        self.pending_operator = Some(PendingOperator::PrevBracket);
                    }
                    KeyCode::Char('u') => {
                        self.undo();
                    }
                    KeyCode::Char('p') => {
                        if !self.yank_buffer.is_empty() {
                            let yanked = self.yank_buffer.clone();
                            self.insert(self.index, &yanked);
                        }
                    }
                    KeyCode::Char('o') => {
                        self.open_line_below();
                        execute!(std::io::stdout(), SetCursorStyle::BlinkingBar)?;
                    }
                    KeyCode::Char('O') => {
                        self.open_line_above();
                        execute!(std::io::stdout(), SetCursorStyle::BlinkingBar)?;
                    }
                    KeyCode::Char('q') => {
                        self.mode = Mode::Exiting;
                    }
                    KeyCode::Char('s') if key.modifiers == KeyModifiers::CONTROL => {
                        self.save_file()?;
                    }
                    KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::PageDown
                    | KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::Home
                    | KeyCode::End
                    | KeyCode::Char('h' | 'j' | 'k' | 'l' | '0' | '$') => {
                        self.handle_normal_navigation(key.code);
                    }
                    _ => {}
                }
            }
            Mode::Visual => match key.code {
                KeyCode::Esc | KeyCode::Char('v') => {
                    self.mode = Mode::Normal;
                }
                KeyCode::Char('d') | KeyCode::Char('x') | KeyCode::Backspace => {
                    if let Some(range) = self.visual_selection_range()
                        && !range.is_empty()
                    {
                        self.delete(range.start, range.len());
                    }
                    self.mode = Mode::Normal;
                }
                KeyCode::Char('c') => {
                    if let Some(range) = self.visual_selection_range()
                        && !range.is_empty()
                    {
                        self.delete(range.start, range.len());
                    }
                    self.mode = Mode::Insert;
                    execute!(std::io::stdout(), SetCursorStyle::BlinkingBar)?;
                }
                KeyCode::Char('y') => {
                    if let Some(range) = self.visual_selection_range()
                        && !range.is_empty()
                    {
                        self.yank_buffer.clear();
                        self.piece_tree.get_sub_text(
                            &mut self.yank_buffer,
                            range.start,
                            range.len(),
                        );
                    }
                    self.mode = Mode::Normal;
                }
                KeyCode::Char(open @ ('(' | '[' | '{' | '"')) => {
                    if let Some(close) = Self::matching_closing_pair(open) {
                        self.surround_visual_selection(open, close);
                    }
                }
                KeyCode::Left
                | KeyCode::Right
                | KeyCode::PageDown
                | KeyCode::Up
                | KeyCode::Down
                | KeyCode::Home
                | KeyCode::End
                | KeyCode::Char('h' | 'j' | 'k' | 'l' | '0' | '$') => {
                    self.handle_normal_navigation(key.code);
                }
                _ => {}
            },
            Mode::Exiting => match key.code {
                KeyCode::Char('y') => {
                    self.save_file()?;
                    self.lsp_did_close();
                    self.exit = true;
                    return Ok(());
                }
                KeyCode::Char('n') | KeyCode::Char('q') => {
                    self.lsp_did_close();
                    self.exit = true;
                    return Ok(());
                }
                _ => {}
            },
            Mode::Insert if key.kind == KeyEventKind::Press => {
                if let CompletionUiState::Open(ref mut completion) = self.completion {
                    match key.code {
                        KeyCode::Down => {
                            let len = completion.filtered_indices.len();
                            if len > 0 {
                                completion.selected = (completion.selected + 1) % len;
                                if completion.selected < completion.scroll_offset {
                                    completion.scroll_offset = completion.selected;
                                } else if completion.selected >= completion.scroll_offset + 8 {
                                    completion.scroll_offset = completion.selected - 7;
                                }
                            }
                            return Ok(());
                        }
                        KeyCode::Up => {
                            let len = completion.filtered_indices.len();
                            if len > 0 {
                                completion.selected = if completion.selected == 0 {
                                    len - 1
                                } else {
                                    completion.selected - 1
                                };
                                if completion.selected < completion.scroll_offset {
                                    completion.scroll_offset = completion.selected;
                                } else if completion.selected >= completion.scroll_offset + 8 {
                                    completion.scroll_offset = completion.selected - 7;
                                }
                            }
                            return Ok(());
                        }
                        KeyCode::Enter | KeyCode::Tab => {
                            self.accept_selected_completion();
                            return Ok(());
                        }
                        KeyCode::Esc => {
                            self.completion = CompletionUiState::Closed;
                            return Ok(());
                        }
                        _ => {}
                    }
                }

                match key.code {
                    KeyCode::Char(' ') if key.modifiers == KeyModifiers::CONTROL => {
                        self.request_completions(CompletionTriggerKind::Invoked, None);
                    }
                    KeyCode::Enter => {
                        self.handle_insert_enter();
                    }
                    KeyCode::Backspace => {
                        self.handle_insert_backspace();
                    }
                    KeyCode::Esc => {
                        self.completion = CompletionUiState::Closed;
                        if self.line_column > 0 {
                            self.move_left();
                            self.col_hint = self.line_column;
                            self.compute_new_horizontal_start_line();
                        }
                        self.mode = Mode::Normal;
                        execute!(std::io::stdout(), SetCursorStyle::SteadyBlock)?;
                    }
                    KeyCode::Tab => {
                        self.handle_insert_tab();
                    }
                    KeyCode::BackTab => {
                        self.handle_insert_backtab();
                    }
                    KeyCode::Char('z') if key.modifiers == KeyModifiers::CONTROL => {
                        self.completion = CompletionUiState::Closed;
                        self.undo();
                    }
                    KeyCode::Char('y') if key.modifiers == KeyModifiers::CONTROL => {
                        self.completion = CompletionUiState::Closed;
                        self.redo();
                    }
                    KeyCode::Char(value) => {
                        self.handle_insert_char(value);
                    }
                    KeyCode::Left => {
                        self.completion = CompletionUiState::Closed;
                    if self.index == 0 {
                        return Ok(());
                    }
                    if self.row_number == 0
                        && self.line_column == 0
                        && self.top_visible_line.pos_into_render_lines == 0
                        && (self.top_visible_line.hard_line_info.hard_line_no as i32 - 1) >= 0
                    {
                        self.top_visible_line.hard_line_info.hard_line_no -= 1;
                        self.no_of_hard_lines_queried += 1;
                        self.buffer_start_index = self.piece_tree.get_start_offset_of_a_line(
                            self.top_visible_line.hard_line_info.hard_line_no,
                        );
                        self.top_visible_line.hard_line_info.pos_into_render_lines = 0;
                        self.top_visible_line.hard_line_info.start_idx_in_global_buf =
                            self.buffer_start_index;
                        self.refresh_content_for_current_visible_window();
                        if matches!(self.render_lines[0].line_type, LineType::Independent) {
                            self.line_column = self.render_lines[0].width;
                        } else {
                            for (i, line) in self.render_lines.iter().enumerate() {
                                if matches!(line.line_type, LineType::End) {
                                    self.top_visible_line.pos_into_render_lines = i;
                                    break;
                                }
                            }
                            self.line_column = self.render_lines
                                [self.top_visible_line.pos_into_render_lines]
                                .width;
                        }
                        self.index -= 1;
                        let local_index = self.index - self.buffer_start_index;
                        if self.buffer.as_bytes()[local_index - 1] == b'\r' {
                            self.index -= 1;
                        }
                    } else if self.row_number == 0
                        && self.line_column == 0
                        && (self.top_visible_line.pos_into_render_lines as i32 - 1) >= 0
                    {
                        self.top_visible_line.pos_into_render_lines -= 1;
                        self.line_column =
                            self.render_lines[self.top_visible_line.pos_into_render_lines].width;
                        if matches!(
                            self.render_lines[self.top_visible_line.pos_into_render_lines]
                                .line_type,
                            LineType::Independent
                        ) || matches!(
                            self.render_lines[self.top_visible_line.pos_into_render_lines]
                                .line_type,
                            LineType::End
                        ) {
                            self.top_visible_line.hard_line_info.hard_line_no -= 1;
                            self.no_of_hard_lines_queried += 1;
                            self.top_visible_line.hard_line_info.start_idx_in_global_buf =
                                self.piece_tree.get_start_offset_of_a_line(
                                    self.top_visible_line.hard_line_info.hard_line_no,
                                );
                            if matches!(
                                self.render_lines[self.top_visible_line.pos_into_render_lines]
                                    .line_type,
                                LineType::End
                            ) {
                                let mut i = self.top_visible_line.pos_into_render_lines;
                                loop {
                                    match self.render_lines[i].line_type {
                                        LineType::Independent => {
                                            break;
                                        }
                                        LineType::Start => {
                                            break;
                                        }
                                        LineType::Between => {
                                            i -= 1;
                                        }
                                        LineType::End => {
                                            i -= 1;
                                        }
                                        LineType::Empty => {
                                            break;
                                        }
                                    }
                                }
                                self.top_visible_line.hard_line_info.pos_into_render_lines = i;
                            } else {
                                self.top_visible_line.hard_line_info.pos_into_render_lines =
                                    self.top_visible_line.pos_into_render_lines;
                            }

                            self.index -= 1;
                            let local_index = self.index - self.buffer_start_index;
                            if self.buffer.as_bytes()[local_index - 1] == b'\r' {
                                self.index -= 1;
                            }
                        }
                    } else if self.line_column == 0 {
                        self.row_number -= 1;
                        self.line_column = self.render_lines
                            [self.top_visible_line.pos_into_render_lines + self.row_number]
                            .width;
                        if matches!(
                            self.render_lines
                                [self.top_visible_line.pos_into_render_lines + self.row_number]
                                .line_type,
                            LineType::End
                        ) || matches!(
                            self.render_lines
                                [self.top_visible_line.pos_into_render_lines + self.row_number]
                                .line_type,
                            LineType::Independent
                        ) {
                            self.index -= 1;
                            let local_index = self.index - self.buffer_start_index;
                            if self.buffer.as_bytes()[local_index - 1] == b'\r' {
                                self.index -= 1;
                            }
                        }
                    } else {
                        self.move_left();
                    }
                    self.col_hint = self.line_column;
                    self.compute_new_horizontal_start_line();
                }
                // i did this because my right arrow button is damaged,so am i using the page down to simulate it
                KeyCode::Right | KeyCode::PageDown => {
                    if self.index == self.piece_tree.get_tree_len() {
                        return Ok(());
                    }
                    if self.line_column
                        >= self.render_lines
                            [self.top_visible_line.pos_into_render_lines + self.row_number]
                            .width
                        && self.row_number + 1 >= self.window_height
                    {
                        if self.top_visible_line.pos_into_render_lines + self.window_height
                            < self.render_lines.len()
                        {
                            self.line_column = 0;
                            self.top_visible_line.pos_into_render_lines += 1;
                            if matches!(
                                self.render_lines[self.top_visible_line.pos_into_render_lines
                                    + self.row_number
                                    - 1]
                                .line_type,
                                LineType::End
                            ) || matches!(
                                self.render_lines[self.top_visible_line.pos_into_render_lines
                                    + self.row_number
                                    - 1]
                                .line_type,
                                LineType::Independent
                            ) {
                                let local_index = self.index - self.buffer_start_index;
                                if self.buffer.as_bytes()[local_index] == b'\r' {
                                    self.index += 2;
                                } else {
                                    self.index += 1;
                                }
                            }
                            if matches!(
                                self.render_lines[self.top_visible_line.pos_into_render_lines]
                                    .line_type,
                                LineType::Independent
                            ) || matches!(
                                self.render_lines[self.top_visible_line.pos_into_render_lines]
                                    .line_type,
                                LineType::Start
                            ) {
                                self.top_visible_line.hard_line_info.hard_line_no += 1;
                                self.no_of_hard_lines_queried =
                                    self.no_of_hard_lines_queried.saturating_sub(1);
                                self.top_visible_line.hard_line_info.start_idx_in_global_buf =
                                    self.piece_tree.get_start_offset_of_a_line(
                                        self.top_visible_line.hard_line_info.hard_line_no,
                                    );
                                self.top_visible_line.hard_line_info.pos_into_render_lines =
                                    self.top_visible_line.pos_into_render_lines;
                            }
                        } else {
                            let total_lines = self.piece_tree.get_line_feed_count() + 1;
                            if self.top_visible_line.hard_line_info.hard_line_no
                                + self.no_of_hard_lines_queried
                                < total_lines
                            {
                                self.request_more_lines();
                                self.line_column = 0;
                                self.top_visible_line.pos_into_render_lines += 1;
                                let local_index = self.index - self.buffer_start_index;
                                if self.buffer.as_bytes()[local_index] == b'\r' {
                                    self.index += 2;
                                } else {
                                    self.index += 1;
                                }
                                if matches!(
                                    self.render_lines[self.top_visible_line.pos_into_render_lines]
                                        .line_type,
                                    LineType::Independent
                                ) || matches!(
                                    self.render_lines[self.top_visible_line.pos_into_render_lines]
                                        .line_type,
                                    LineType::Start
                                ) {
                                    self.top_visible_line.hard_line_info.hard_line_no += 1;
                                    self.no_of_hard_lines_queried =
                                        self.no_of_hard_lines_queried.saturating_sub(1);
                                    self.top_visible_line.hard_line_info.start_idx_in_global_buf =
                                        self.piece_tree.get_start_offset_of_a_line(
                                            self.top_visible_line.hard_line_info.hard_line_no,
                                        );
                                    self.top_visible_line.hard_line_info.pos_into_render_lines =
                                        self.top_visible_line.pos_into_render_lines;
                                }
                            }
                        }
                    } else if self.line_column
                        >= self.render_lines
                            [self.top_visible_line.pos_into_render_lines + self.row_number]
                            .width
                    {
                        if self.top_visible_line.pos_into_render_lines + self.row_number + 1
                            < self.render_lines.len()
                        {
                            self.row_number += 1;
                            self.line_column = 0;
                            if matches!(
                                self.render_lines[self.top_visible_line.pos_into_render_lines
                                    + self.row_number
                                    - 1]
                                .line_type,
                                LineType::End
                            ) || matches!(
                                self.render_lines[self.top_visible_line.pos_into_render_lines
                                    + self.row_number
                                    - 1]
                                .line_type,
                                LineType::Independent
                            ) {
                                let local_index = self.index - self.buffer_start_index;
                                if self.buffer.as_bytes()[local_index] == b'\r' {
                                    self.index += 2;
                                } else {
                                    self.index += 1;
                                }
                            }
                        } else {
                            return Ok(());
                        }
                    } else {
                        self.move_right();
                    }

                    self.col_hint = self.line_column;

                    self.compute_new_horizontal_start_line();
                }

                KeyCode::Up => {
                    self.move_up();
                }
                KeyCode::Down => {
                    self.move_down();
                }
                _ => {}
                }
            }
            _ => {}
        }
        Ok(())
    }
    fn move_left(&mut self) {
        let local_index = self.index - self.buffer_start_index - 1;
        let starting_of_this_char = self.buffer.floor_char_boundary(local_index);
        let byte_width = local_index - starting_of_this_char + 1;
        self.index -= byte_width;
        let char_to_be_pass = &self.buffer[starting_of_this_char..=local_index];
        self.line_column -= char_to_be_pass.width();
    }
    fn move_right(&mut self) {
        let content_len = self.piece_tree.get_tree_len();
        let local_index = self.index - self.buffer_start_index;
        let ending_of_this_char = self.buffer.ceil_char_boundary(local_index + 1);
        let byte_width = ending_of_this_char - local_index;
        self.index = min(content_len, self.index + byte_width);
        let char_to_be_pass = &self.buffer[local_index..ending_of_this_char];
        self.line_column += char_to_be_pass.width();
    }
    fn move_up(&mut self) {
        if self.row_number == 0 {
            if self.top_visible_line.pos_into_render_lines == 0 {
                if (self.top_visible_line.hard_line_info.hard_line_no as i32 - 1) >= 0 {
                    self.top_visible_line.hard_line_info.hard_line_no -= 1;
                    self.no_of_hard_lines_queried += 1;
                    self.buffer_start_index = self.piece_tree.get_start_offset_of_a_line(
                        self.top_visible_line.hard_line_info.hard_line_no,
                    );
                    self.top_visible_line.hard_line_info.start_idx_in_global_buf =
                        self.buffer_start_index;
                    self.top_visible_line.hard_line_info.pos_into_render_lines = 0;
                    self.refresh_content_for_current_visible_window();
                    if matches!(self.render_lines[0].line_type, LineType::Start) {
                        for (i, line) in self.render_lines.iter().enumerate() {
                            if matches!(line.line_type, LineType::End) {
                                self.top_visible_line.pos_into_render_lines = i;
                                break;
                            }
                        }
                    }
                    self.compute_next_line_col();
                    self.compute_index_from_row_and_col();
                }
            } else {
                self.top_visible_line.pos_into_render_lines -= 1;
                if matches!(
                    self.render_lines[self.top_visible_line.pos_into_render_lines].line_type,
                    LineType::Independent
                ) || matches!(
                    self.render_lines[self.top_visible_line.pos_into_render_lines].line_type,
                    LineType::End
                ) {
                    self.top_visible_line.hard_line_info.hard_line_no -= 1;
                    self.no_of_hard_lines_queried += 1;
                    self.top_visible_line.hard_line_info.start_idx_in_global_buf =
                        self.piece_tree.get_start_offset_of_a_line(
                            self.top_visible_line.hard_line_info.hard_line_no,
                        );
                    if matches!(
                        self.render_lines[self.top_visible_line.pos_into_render_lines].line_type,
                        LineType::End
                    ) {
                        let mut i = self.top_visible_line.pos_into_render_lines;
                        loop {
                            match self.render_lines[i].line_type {
                                LineType::Independent => {
                                    break;
                                }
                                LineType::Start => {
                                    break;
                                }
                                LineType::Between => {
                                    i -= 1;
                                }
                                LineType::End => {
                                    i -= 1;
                                }
                                LineType::Empty => {
                                    break;
                                }
                            }
                        }
                        self.top_visible_line.hard_line_info.pos_into_render_lines = i;
                    } else {
                        self.top_visible_line.hard_line_info.pos_into_render_lines =
                            self.top_visible_line.pos_into_render_lines;
                    }
                }
                self.compute_next_line_col();
                self.compute_index_from_row_and_col();
            }
        } else {
            self.row_number -= 1;
            self.compute_next_line_col();
            self.compute_index_from_row_and_col();
        }
    }
    fn move_down(&mut self) {
        if self.row_number + 1 >= self.window_height {
            if self.top_visible_line.pos_into_render_lines + self.window_height
                < self.render_lines.len()
            {
                self.top_visible_line.pos_into_render_lines += 1;
                if matches!(
                    self.render_lines[self.top_visible_line.pos_into_render_lines].line_type,
                    LineType::Independent
                ) || matches!(
                    self.render_lines[self.top_visible_line.pos_into_render_lines].line_type,
                    LineType::Start
                ) {
                    self.top_visible_line.hard_line_info.hard_line_no += 1;
                    self.no_of_hard_lines_queried = self.no_of_hard_lines_queried.saturating_sub(1);
                    self.top_visible_line.hard_line_info.start_idx_in_global_buf =
                        self.piece_tree.get_start_offset_of_a_line(
                            self.top_visible_line.hard_line_info.hard_line_no,
                        );
                    self.top_visible_line.hard_line_info.pos_into_render_lines =
                        self.top_visible_line.pos_into_render_lines;
                }
                self.compute_next_line_col();
                self.compute_index_from_row_and_col();
            } else {
                let total_lines = self.piece_tree.get_line_feed_count() + 1;
                if self.top_visible_line.hard_line_info.hard_line_no + self.no_of_hard_lines_queried
                    < total_lines
                {
                    self.top_visible_line.pos_into_render_lines += 1;
                    self.request_more_lines();
                    if matches!(
                        self.render_lines[self.top_visible_line.pos_into_render_lines].line_type,
                        LineType::Independent
                    ) || matches!(
                        self.render_lines[self.top_visible_line.pos_into_render_lines].line_type,
                        LineType::Start
                    ) {
                        self.top_visible_line.hard_line_info.hard_line_no += 1;
                        self.no_of_hard_lines_queried =
                            self.no_of_hard_lines_queried.saturating_sub(1);
                        self.top_visible_line.hard_line_info.start_idx_in_global_buf =
                            self.piece_tree.get_start_offset_of_a_line(
                                self.top_visible_line.hard_line_info.hard_line_no,
                            );
                        self.top_visible_line.hard_line_info.pos_into_render_lines =
                            self.top_visible_line.pos_into_render_lines;
                    }
                    self.compute_next_line_col();
                    self.compute_index_from_row_and_col();
                }
            }
        } else {
            self.row_number = min(self.row_number + 1, self.render_lines.len() - 1);
            self.compute_next_line_col();
            self.compute_index_from_row_and_col();
        }
    }
    fn compute_next_line_col(&mut self) {
        let previous_line_column = self.line_column;
        let line_width =
            self.render_lines[self.top_visible_line.pos_into_render_lines + self.row_number].width;
        let max_col = if matches!(self.mode, Mode::Insert) {
            line_width
        } else {
            line_width.saturating_sub(1)
        };
        self.line_column = min(self.col_hint, max_col);
        if self.line_column != previous_line_column {
            self.start_of_line = self.line_column.saturating_sub(self.window_width);
        }
        self.column_number = self.line_column - self.start_of_line;
    }
    fn get_line_numbers_gutter(&self) -> Vec<Line<'_>> {
        let mut line_number_display = self.top_visible_line.hard_line_info.hard_line_no + 1;
        let mut gutter = Vec::with_capacity(self.window_height);

        for line in self
            .render_lines
            .iter()
            .skip(self.top_visible_line.pos_into_render_lines)
            .take(self.window_height)
        {
            let line_style = self
                .line_diagnostic_severity(line_number_display - 1)
                .map(|sev| Style::default().fg(Self::diagnostic_color(sev)).add_modifier(Modifier::BOLD));

            match line.line_type {
                LineType::Independent | LineType::Empty => {
                    let num_str = line_number_display.to_string();
                    gutter.push(match line_style {
                        Some(style) => Line::from(Span::styled(num_str, style)),
                        None => Line::from(num_str),
                    });
                    line_number_display += 1;
                }
                LineType::Start => {
                    let num_str = line_number_display.to_string();
                    gutter.push(match line_style {
                        Some(style) => Line::from(Span::styled(num_str, style)),
                        None => Line::from(num_str),
                    });
                }
                LineType::Between => {
                    gutter.push(Line::from(" "));
                }
                LineType::End => {
                    line_number_display += 1;
                    gutter.push(Line::from(" "));
                }
            }
        }
        gutter
    }
    fn get_display_content(&self) -> Vec<Line<'_>> {
        let mut curr_idx = self.visible_start_byte();
        let mut styles_and_ranges = Vec::new();
        if let (Some(highlights_query), Some(syntax_tree), Some(highlight_styles)) = (
            self.highlights_query.as_ref(),
            self.syntax_tree.as_ref(),
            self.highlight_styles.as_ref(),
        ) {
            let mut query_cursor = self.get_query_cursor(curr_idx);
            let mut binding = |node: TSNode<'_>| -> CursorTextIter {
                let range_of_node = node.byte_range();
                CursorTextIter {
                    piece_tree: &self.piece_tree,
                    current_pos: range_of_node.start,
                    end: range_of_node.end,
                }
            };
            let mut captures =
                query_cursor.captures(highlights_query, syntax_tree.root_node(), &mut binding);
            styles_and_ranges.reserve((self.window_height * self.window_width) / 5);

            while let Some((mat, capture_index)) = captures.next() {
                let capture = mat.captures()[*capture_index];
                let highlight_style = highlight_styles[capture.index as usize];
                let byte_range = capture.node.byte_range();
                styles_and_ranges.push((highlight_style, byte_range));
            }
            styles_and_ranges.sort_by(|a, b| {
                a.1.start
                    .cmp(&b.1.start)
                    .then_with(|| b.1.end.cmp(&a.1.end))
            });
        }
        let visible_end = self.buffer_start_index + self.buffer.len();
        let diag_ranges = self.visible_diagnostic_ranges(curr_idx, visible_end);
        let mut visible_lines = Vec::with_capacity(self.render_lines.len());
        let mut i = 0;
        let mut active_styles: Vec<(Style, usize)> = Vec::new();
        for line in self
            .render_lines
            .iter()
            .skip(self.top_visible_line.pos_into_render_lines)
            .take(self.window_height)
        {
            match line.line_type {
                LineType::Empty => {
                    visible_lines.push(Line::from(""));
                }
                _ => {
                    if self.wrap {
                        let highlighted_line = self.get_syntax_highlighted_render_line(
                            &mut i,
                            &mut active_styles,
                            &styles_and_ranges,
                            &diag_ranges,
                            curr_idx,
                            curr_idx + line.length,
                        );
                        visible_lines.push(highlighted_line);
                        curr_idx += line.length;
                        continue;
                    }
                    let end = line.start_in_buffer + line.length;
                    if line.width <= self.start_of_line {
                        visible_lines.push(Line::from(""));
                        curr_idx += line.length;
                        continue;
                    }
                    let suffix_width = line.width - self.start_of_line;
                    let (suffix, _) = (&self.buffer[line.start_in_buffer..end])
                        .unicode_truncate_start(suffix_width);
                    let prefix_difference = line.length - suffix.len();

                    let (final_trim, _) = suffix.unicode_truncate(self.window_width);
                    let highlighted_line = self.get_syntax_highlighted_render_line(
                        &mut i,
                        &mut active_styles,
                        &styles_and_ranges,
                        &diag_ranges,
                        curr_idx + prefix_difference,
                        curr_idx + prefix_difference + final_trim.len(),
                    );
                    visible_lines.push(highlighted_line);
                    curr_idx += line.length;
                }
            }
        }
        visible_lines
    }
    fn visual_selection_range(&self) -> Option<Range<usize>> {
        if !matches!(self.mode, Mode::Visual) {
            return None;
        }
        let sel_start = min(self.start_of_visual_highlight, self.index);
        let sel_end_cursor = max(self.start_of_visual_highlight, self.index);
        let bytes = self.piece_tree.get_bytes_starting_at(sel_end_cursor);
        let end_char_len = std::str::from_utf8(bytes).map_or(0, |s| s.ceil_char_boundary(1));
        Some(sel_start..sel_end_cursor + end_char_len)
    }

    fn local_visual_range(&self) -> Option<Range<usize>> {
        let global = self.visual_selection_range()?;
        let buf_end = self.buffer_start_index + self.buffer.len();
        let local_start = global.start.saturating_sub(self.buffer_start_index);
        let local_end = global
            .end
            .min(buf_end)
            .saturating_sub(self.buffer_start_index);
        (local_start < local_end).then_some(local_start..local_end)
    }

    fn get_visual_highlighted_spans(
        &self,
        style: Option<&Style>,
        diag_color: Option<Color>,
        text_range: Range<usize>,
    ) -> Vec<Span<'_>> {
        fn make_span<'a>(
            slice: &'a str,
            style: Option<&Style>,
            bg: Option<Color>,
            diag_color: Option<Color>,
        ) -> Span<'a> {
            let mut s = style.copied().unwrap_or_default();
            if let Some(c) = bg {
                s = s.bg(c);
            }
            if let Some(dc) = diag_color {
                s = s.add_modifier(Modifier::UNDERLINED).underline_color(dc);
            }
            if style.is_none() && bg.is_none() && diag_color.is_none() {
                Span::from(slice)
            } else {
                Span::styled(slice, s)
            }
        }

        if let Some(visual_range) = self.local_visual_range()
            && let Some(overlap) = get_overlap(&text_range, &visual_range)
        {
            let highlight_color = Color::Rgb(38, 79, 120);
            let mut spans = Vec::with_capacity(3);
            if text_range.start < overlap.start {
                spans.push(make_span(
                    &self.buffer[text_range.start..overlap.start],
                    style,
                    None,
                    diag_color,
                ));
            }
            spans.push(make_span(
                &self.buffer[overlap.clone()],
                style,
                Some(highlight_color),
                diag_color,
            ));
            if overlap.end < text_range.end {
                spans.push(make_span(
                    &self.buffer[overlap.end..text_range.end],
                    style,
                    None,
                    diag_color,
                ));
            }
            spans
        } else {
            vec![make_span(&self.buffer[text_range], style, None, diag_color)]
        }
    }

    fn get_syntax_highlighted_render_line<'a>(
        &'a self,
        i: &mut usize,
        active_styles: &mut Vec<(Style, usize)>,
        styles_and_ranges: &[(Style, Range<usize>)],
        diag_ranges: &[(DiagnosticSeverity, Range<usize>)],
        start_curr_idx: usize,
        end_idx: usize,
    ) -> Line<'a> {
        let mut curr_idx = start_curr_idx;
        let mut spans: Vec<Span<'_>> = Vec::with_capacity(10);

        while curr_idx < end_idx {
            active_styles.retain(|&(_, end)| end > curr_idx);

            while *i < styles_and_ranges.len() && styles_and_ranges[*i].1.start <= curr_idx {
                let (style, ref range) = styles_and_ranges[*i];
                if range.end > curr_idx {
                    active_styles.push((style, range.end));
                }
                *i += 1;
            }

            let mut next_stop = end_idx;
            if let Some(&(_, min_end)) = active_styles.iter().min_by_key(|&&(_, end)| end) {
                next_stop = min(next_stop, min_end);
            }
            if *i < styles_and_ranges.len() {
                next_stop = min(next_stop, styles_and_ranges[*i].1.start);
            }
            for (_, dr) in diag_ranges {
                if dr.start > curr_idx && dr.start < next_stop {
                    next_stop = dr.start;
                }
                if dr.end > curr_idx && dr.end < next_stop {
                    next_stop = dr.end;
                }
            }

            let diag_color = diag_ranges
                .iter()
                .filter(|(_, dr)| dr.start <= curr_idx && dr.end > curr_idx)
                .map(|(sev, _)| *sev)
                .min_by_key(|sev| Self::diagnostic_severity_rank(Some(*sev)))
                .map(Self::diagnostic_color);

            let local_start = curr_idx - self.buffer_start_index;
            let local_end = next_stop - self.buffer_start_index;
            let visual_highlighted_spans = self.get_visual_highlighted_spans(
                active_styles.last().map(|a| &a.0),
                diag_color,
                local_start..local_end,
            );
            spans.extend(visual_highlighted_spans);
            curr_idx = next_stop;
        }

        Line::from(spans)
    }
    fn snapshot(&self, edit: ByteEdit) -> UndoRedoState {
        UndoRedoState {
            index: self.index,
            buffer_start_index: self.buffer_start_index,
            top_visible_line: self.top_visible_line,
            edit,
        }
    }
    fn reparse_syntax_tree(&mut self, edit: ByteEdit) {
        let (Some(parser), Some(syntax_tree)) = (self.parser.as_mut(), self.syntax_tree.as_mut())
        else {
            return;
        };
        syntax_tree.edit(&InputEdit {
            start_byte: edit.start_byte,
            old_end_byte: edit.old_end_byte,
            new_end_byte: edit.new_end_byte,
            start_position: Point::new(0, 0),
            old_end_position: Point::new(0, 0),
            new_end_position: Point::new(0, 0),
        });
        self.syntax_tree = parser.parse_with_options(
            &mut |byte_offset: usize, _position: Point| -> &[u8] {
                self.piece_tree.get_bytes_starting_at(byte_offset)
            },
            Some(syntax_tree),
            None,
        );
    }
    fn undo(&mut self) {
        self.piece_tree.undo();
        if let Some(previous) = self.undo_states.pop() {
            // The current state is the post-edit state, so it is what a
            // subsequent redo must restore.
            self.redo_states.push(self.snapshot(previous.edit));
            if previous.buffer_start_index >= self.buffer_start_index
                && previous.top_visible_line.hard_line_info.hard_line_no
                    < self.top_visible_line.hard_line_info.hard_line_no
                        + self.no_of_hard_lines_queried
            {
                self.buffer_start_index = previous.buffer_start_index;
                self.index = previous.index;
                self.top_visible_line = previous.top_visible_line;
                self.refresh_to_append_content(0);
                self.compute_position_from_index_due_to_insertion();
                self.compute_new_horizontal_start_line();
            } else {
                self.top_visible_line = previous.top_visible_line;
                self.buffer_start_index = previous
                    .top_visible_line
                    .hard_line_info
                    .start_idx_in_global_buf;
                self.index = previous.index;
                self.refresh_content_for_current_visible_window();
                self.compute_position_from_index_due_to_insertion();
                self.compute_new_horizontal_start_line();
            }
            let inverse_edit = ByteEdit {
                start_byte: previous.edit.start_byte,
                old_end_byte: previous.edit.new_end_byte,
                new_end_byte: previous.edit.old_end_byte,
            };
            self.reparse_syntax_tree(inverse_edit);
            self.lsp_did_change_full();
        }
    }
    fn redo(&mut self) {
        self.piece_tree.redo();
        if let Some(next) = self.redo_states.pop() {
            // The current state is the pre-edit state, so it is what a
            // subsequent undo must restore.
            self.undo_states.push(self.snapshot(next.edit));
            if next.buffer_start_index >= self.buffer_start_index
                && next.top_visible_line.hard_line_info.hard_line_no
                    < self.top_visible_line.hard_line_info.hard_line_no
                        + self.no_of_hard_lines_queried
            {
                self.buffer_start_index = next.buffer_start_index;
                self.index = next.index;
                self.top_visible_line = next.top_visible_line;
                self.refresh_to_append_content(0);
                self.compute_position_from_index_due_to_insertion();
                self.compute_new_horizontal_start_line();
            } else {
                self.top_visible_line = next.top_visible_line;
                self.buffer_start_index =
                    next.top_visible_line.hard_line_info.start_idx_in_global_buf;
                self.index = next.index;
                self.refresh_content_for_current_visible_window();
                self.compute_position_from_index_due_to_insertion();
                self.compute_new_horizontal_start_line();
            }
            self.reparse_syntax_tree(next.edit);
            self.lsp_did_change_full();
        }
    }
    fn delete(&mut self, offset: usize, length: usize) {
        let start_pos = self.byte_offset_to_lsp_position(offset);
        let end_pos = self.byte_offset_to_lsp_position(offset + length);
        let edit = ByteEdit {
            start_byte: offset,
            old_end_byte: offset + length,
            new_end_byte: offset,
        };
        self.undo_states.push(self.snapshot(edit));
        self.redo_states.clear();
        let previous_lf_count = self.piece_tree.get_line_feed_count();
        self.piece_tree.delete(offset, length);
        let current_lf_count = self.piece_tree.get_line_feed_count();
        let removed_lines_count = previous_lf_count - current_lf_count;
        self.index = offset;
        if self.index >= self.buffer_start_index {
            if self.index >= self.top_visible_line.hard_line_info.start_idx_in_global_buf {
                self.refresh_to_append_content(0);
                self.compute_position_from_index_due_to_deletion();
            } else {
                self.compute_position_from_index_due_to_deletion();
                self.refresh_to_append_content(0);
            }
        } else {
            let mut no_of_hard_lines_passed = 0;
            for render_line in self
                .render_lines
                .iter()
                .skip(self.top_visible_line.pos_into_render_lines)
                .take(self.row_number)
            {
                match render_line.line_type {
                    LineType::Independent => {
                        no_of_hard_lines_passed += 1;
                    }
                    LineType::End => {
                        no_of_hard_lines_passed += 1;
                    }
                    LineType::Empty => {
                        no_of_hard_lines_passed += 1;
                    }
                    _ => {}
                }
            }
            let new_top_line = get_new_top_line(
                self.top_visible_line.hard_line_info.hard_line_no as i32,
                self.window_height as i32,
                (self.top_visible_line.hard_line_info.hard_line_no + no_of_hard_lines_passed
                    - removed_lines_count) as i32,
                0,
            );
            self.buffer_start_index = self.piece_tree.get_start_offset_of_a_line(new_top_line);
            self.top_visible_line = TopVisibleLine {
                pos_into_render_lines: 0,
                hard_line_info: HardLineInfo {
                    start_idx_in_global_buf: self.buffer_start_index,
                    hard_line_no: new_top_line,
                    pos_into_render_lines: 0,
                },
            };
            self.refresh_content_for_current_visible_window();
            self.compute_position_from_index_due_to_deletion();
        }
        self.compute_new_horizontal_start_line();
        self.reparse_syntax_tree(edit);
        self.lsp_did_change_incremental(start_pos, end_pos, String::new());
    }
    fn insert(&mut self, offset: usize, new_content: &str) {
        let start_pos = self.byte_offset_to_lsp_position(offset);
        let edit = ByteEdit {
            start_byte: offset,
            old_end_byte: offset,
            new_end_byte: offset + new_content.len(),
        };
        self.undo_states.push(self.snapshot(edit));
        self.redo_states.clear();
        let previous_lf_count = self.piece_tree.get_line_feed_count();
        self.piece_tree.insert(new_content, offset);
        let current_lf_count = self.piece_tree.get_line_feed_count();
        let new_hard_lines_added = current_lf_count - previous_lf_count;
        self.index = offset + new_content.len();
        self.refresh_to_append_content(new_hard_lines_added);
        self.compute_position_from_index_due_to_insertion();
        self.compute_new_horizontal_start_line();
        self.reparse_syntax_tree(edit);
        self.lsp_did_change_incremental(start_pos, start_pos, new_content.to_string());
    }

    fn matching_closing_pair(ch: char) -> Option<char> {
        match ch {
            '(' => Some(')'),
            '[' => Some(']'),
            '{' => Some('}'),
            '"' => Some('"'),
            _ => None,
        }
    }

    fn is_matching_pair(open: char, close: char) -> bool {
        Self::matching_closing_pair(open) == Some(close)
    }

    fn insert_with_cursor_offset(
        &mut self,
        offset: usize,
        new_content: &str,
        cursor_offset_within_insert: usize,
    ) {
        self.insert(offset, new_content);
        if cursor_offset_within_insert < new_content.len() {
            self.index = offset + cursor_offset_within_insert;
            self.compute_position_from_index_due_to_deletion();
            self.compute_new_horizontal_start_line();
        }
    }

    fn current_line_parts(&self) -> (usize, String, usize) {
        let line_no = self.current_hard_line();
        let line_start = self.piece_tree.get_start_offset_of_a_line(line_no);
        let mut line_text = String::new();
        self.piece_tree.get_line_text(line_no, &mut line_text);
        let rel = self.index.saturating_sub(line_start).min(line_text.len());
        (line_start, line_text, rel)
    }

    fn char_before_and_at_cursor(&self) -> (Option<char>, Option<char>) {
        let (_, line_text, rel) = self.current_line_parts();
        let before = line_text[..rel].chars().next_back();
        let at = line_text[rel..].chars().next();
        (before, at)
    }

    fn indent_unit_for(indent: &str) -> &'static str {
        if indent.starts_with('\t') {
            "\t"
        } else {
            "    "
        }
    }

    fn handle_insert_enter(&mut self) {
        self.completion = CompletionUiState::Closed;
        let (_, line_text, rel) = self.current_line_parts();
        let before_cursor = &line_text[..rel];
        let after_cursor = &line_text[rel..];
        let base_indent: String = before_cursor
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let indent_unit = Self::indent_unit_for(&base_indent);
        let prev_char = before_cursor.chars().next_back();
        let next_char = after_cursor.chars().next();

        if matches!(
            (prev_char, next_char),
            (Some(open), Some(close)) if matches!(open, '{' | '(' | '[') && Self::is_matching_pair(open, close)
        ) {
            let inner_indent = format!("{base_indent}{indent_unit}");
            let payload = format!("\n{inner_indent}\n{base_indent}");
            let cursor_offset = 1 + inner_indent.len();
            self.insert_with_cursor_offset(self.index, &payload, cursor_offset);
        } else {
            let trimmed = before_cursor.trim_end();
            let payload = if trimmed.ends_with('{') || trimmed.ends_with('(') || trimmed.ends_with('[') {
                format!("\n{base_indent}{indent_unit}")
            } else {
                format!("\n{base_indent}")
            };
            self.insert(self.index, &payload);
        }
    }

    fn handle_insert_char(&mut self, value: char) {
        if matches!(value, ')' | ']' | '}' | '"') {
            let (before, at) = self.char_before_and_at_cursor();
            if at == Some(value) && (value != '"' || before != Some('\\')) {
                self.completion = CompletionUiState::Closed;
                self.move_right();
                self.col_hint = self.line_column;
                self.compute_new_horizontal_start_line();
                return;
            }
        }

        if let Some(close) = Self::matching_closing_pair(value) {
            let (before, at) = self.char_before_and_at_cursor();
            let should_close = at.is_none_or(|c| !c.is_alphanumeric() && c != '_' && c != '"')
                && (value != '"' || (before != Some('\\') && !self.is_cursor_in_comment_or_string()));
            if should_close {
                let mut pair = String::with_capacity(2);
                pair.push(value);
                pair.push(close);
                self.insert_with_cursor_offset(self.index, &pair, value.len_utf8());
                let mut buf = [0u8; 4];
                let s = value.encode_utf8(&mut buf);
                self.update_completion_after_char(value, s);
                return;
            }
        }

        let mut buf = [0u8; 4];
        let s = value.encode_utf8(&mut buf);
        self.insert(self.index, s);
        self.update_completion_after_char(value, s);
    }

    fn handle_insert_backspace(&mut self) {
        if self.index == 0 {
            return;
        }
        let (before, at) = self.char_before_and_at_cursor();
        if let (Some(b), Some(a)) = (before, at)
            && Self::is_matching_pair(b, a)
        {
            self.delete(self.index - b.len_utf8(), b.len_utf8() + a.len_utf8());
            self.update_completion_after_backspace();
            return;
        }

        let (_, line_text, rel) = self.current_line_parts();
        let before_cursor = &line_text[..rel];
        if !before_cursor.is_empty() && before_cursor.bytes().all(|b| b == b' ') {
            let count = ((before_cursor.len() - 1) % 4) + 1;
            self.delete(self.index - count, count);
            self.update_completion_after_backspace();
            return;
        }

        let local_index = self.index - self.buffer_start_index - 1;
        let starting_of_this_char = self.buffer.floor_char_boundary(local_index);
        let byte_width = local_index - starting_of_this_char + 1;
        self.delete(self.index - byte_width, byte_width);
        self.update_completion_after_backspace();
    }

    fn handle_insert_tab(&mut self) {
        let spaces = 4 - (self.line_column % 4);
        self.insert(self.index, &"    "[..spaces]);
    }

    fn handle_insert_backtab(&mut self) {
        let (line_start, line_text, _) = self.current_line_parts();
        let delete_len = if line_text.starts_with('\t') {
            1
        } else {
            line_text
                .bytes()
                .take(4)
                .take_while(|b| *b == b' ')
                .count()
        };
        if delete_len > 0 {
            let orig_index = self.index;
            self.delete(line_start, delete_len);
            let target_index = orig_index.saturating_sub(delete_len).max(line_start);
            if target_index != self.index {
                self.index = target_index;
                self.compute_position_from_index_due_to_deletion();
                self.compute_new_horizontal_start_line();
            }
        }
    }

    fn open_line_below(&mut self) {
        let (line_start, line_text, _) = self.current_line_parts();
        let content = line_text.trim_end_matches(['\r', '\n']);
        let base_indent: String = content
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let indent_unit = Self::indent_unit_for(&base_indent);
        let trimmed = content.trim_end();
        let new_indent = if trimmed.ends_with('{') || trimmed.ends_with('(') || trimmed.ends_with('[')
        {
            format!("{base_indent}{indent_unit}")
        } else {
            base_indent
        };
        let line_end = line_start + content.len();
        self.insert(line_end, &format!("\n{new_indent}"));
        self.mode = Mode::Insert;
    }

    fn open_line_above(&mut self) {
        let (line_start, line_text, _) = self.current_line_parts();
        let base_indent: String = line_text
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let payload = format!("{base_indent}\n");
        self.insert_with_cursor_offset(line_start, &payload, base_indent.len());
        self.mode = Mode::Insert;
    }

    fn surround_visual_selection(&mut self, open: char, close: char) {
        if let Some(range) = self.visual_selection_range()
            && !range.is_empty()
        {
            let mut selected = String::new();
            self.piece_tree
                .get_sub_text(&mut selected, range.start, range.len());
            let wrapped = format!("{open}{selected}{close}");
            self.delete(range.start, range.len());
            self.insert(range.start, &wrapped);
        }
        self.mode = Mode::Normal;
    }
    fn refresh_to_append_content(&mut self, new_hard_lines_created: usize) {
        self.buffer.truncate(
            self.top_visible_line.hard_line_info.start_idx_in_global_buf - self.buffer_start_index,
        );
        let buffer_before_append_len = self.buffer.len();
        self.piece_tree.get_lines_text(
            self.top_visible_line.hard_line_info.hard_line_no,
            self.window_height + new_hard_lines_created,
            &mut self.buffer,
        );
        self.render_lines
            .truncate(self.top_visible_line.hard_line_info.pos_into_render_lines);
        self.no_of_hard_lines_queried = 0;
        if self.wrap {
            self.compute_extra_line_starts_with_wrap(buffer_before_append_len);
        } else {
            self.compute_extra_line_starts_with_no_wrap(buffer_before_append_len);
        }
    }
    fn refresh_content_for_current_visible_window(&mut self) {
        self.buffer.clear();
        self.piece_tree.get_lines_text(
            self.top_visible_line.hard_line_info.hard_line_no,
            self.window_height,
            &mut self.buffer,
        );
        self.render_lines.clear();
        self.no_of_hard_lines_queried = 0;
        if self.wrap {
            self.compute_line_starts_with_wrap();
        } else {
            self.compute_line_starts_with_no_wrap();
        }
    }

    fn visible_start_byte(&self) -> usize {
        let sum_b4_visbiblity: usize = self
            .render_lines
            .iter()
            .skip(self.top_visible_line.hard_line_info.pos_into_render_lines)
            .take(
                self.top_visible_line.pos_into_render_lines
                    - self.top_visible_line.hard_line_info.pos_into_render_lines,
            )
            .map(|line| line.length)
            .sum();
        self.top_visible_line.hard_line_info.start_idx_in_global_buf + sum_b4_visbiblity
    }

    fn get_query_cursor(&self, start: usize) -> QueryCursor {
        let mut end = start;
        let mut no_of_hard_lines_crossed = 0;
        let mut i = self.top_visible_line.pos_into_render_lines;
        while i < self.render_lines.len()
            && no_of_hard_lines_crossed < self.window_height
            && end < self.piece_tree.get_tree_len()
        {
            match &self.render_lines[i].line_type {
                LineType::Independent => {
                    no_of_hard_lines_crossed += 1;
                }
                LineType::End => {
                    no_of_hard_lines_crossed += 1;
                }
                LineType::Empty => {
                    no_of_hard_lines_crossed += 1;
                }
                _ => {}
            }

            end += self.render_lines[i].length;
            i += 1;
        }
        let mut cursor = QueryCursor::new();
        cursor.set_byte_range(start..end);
        cursor
    }

    fn request_more_lines(&mut self) {
        let previous_buffer_len = self.buffer.len();
        self.piece_tree.get_lines_text(
            self.top_visible_line.hard_line_info.hard_line_no + self.no_of_hard_lines_queried,
            self.window_height,
            &mut self.buffer,
        );
        if self.wrap {
            self.compute_extra_line_starts_with_wrap(previous_buffer_len);
        } else {
            self.compute_extra_line_starts_with_no_wrap(previous_buffer_len);
        }
    }
    fn compute_index_from_row_and_col(&mut self) {
        let mut sum = 0;
        let current_pos_into_lines = self.top_visible_line.pos_into_render_lines + self.row_number;
        let mut i = self.top_visible_line.hard_line_info.pos_into_render_lines;
        while i < current_pos_into_lines {
            sum += self.render_lines[i].length;
            i += 1;
        }
        let current_line = self.render_lines[current_pos_into_lines];
        let (before_cursor, before_cursor_width) = (&self.buffer
            [current_line.start_in_buffer..current_line.start_in_buffer + current_line.length])
            .unicode_truncate(self.line_column);
        sum += before_cursor.len();
        let end = current_line.start_in_buffer + current_line.length;
        let suffix_width = current_line.width - self.start_of_line;
        let (_, suffix_width_truncated) =
            (&self.buffer[current_line.start_in_buffer..end]).unicode_truncate_start(suffix_width);
        if suffix_width_truncated < suffix_width {
            self.column_number -= suffix_width - suffix_width_truncated;
        }
        self.line_column = before_cursor_width;
        self.index = sum + self.top_visible_line.hard_line_info.start_idx_in_global_buf;
    }
    fn compute_position_from_index_due_to_insertion(&mut self) {
        let mut sum = 0;
        let mut current_position = 0;
        let local_index = self.index - self.top_visible_line.hard_line_info.start_idx_in_global_buf;
        let mut hard_lines_passed = 0;
        let last_pos = self.render_lines.len() - 1;
        for (pos, line) in self
            .render_lines
            .iter()
            .enumerate()
            .skip(self.top_visible_line.hard_line_info.pos_into_render_lines)
        {
            let line_end = sum + line.length;
            if local_index < line_end {
                break;
            }
            if local_index == line_end && pos == last_pos {
                break;
            }
            sum = line_end;
            if matches!(line.line_type, LineType::Independent | LineType::End) {
                hard_lines_passed += 1;
            }
            current_position += 1;
        }
        let curr_pos_into_lines =
            self.top_visible_line.hard_line_info.pos_into_render_lines + current_position;
        self.row_number = curr_pos_into_lines - self.top_visible_line.pos_into_render_lines;
        let current_line = self.render_lines[curr_pos_into_lines];
        let offset_in_line = local_index - sum;
        if matches!(current_line.line_type, LineType::Empty) {
            self.line_column = 0;
        } else {
            self.line_column = (&self.buffer
                [current_line.start_in_buffer..current_line.start_in_buffer + offset_in_line])
                .width();
        }

        if self.row_number >= self.window_height {
            self.top_visible_line.pos_into_render_lines =
                self.row_number + self.top_visible_line.pos_into_render_lines;
            self.top_visible_line.hard_line_info.hard_line_no += hard_lines_passed;
            self.top_visible_line.hard_line_info.start_idx_in_global_buf = self
                .piece_tree
                .get_start_offset_of_a_line(self.top_visible_line.hard_line_info.hard_line_no);
            let mut i = self.top_visible_line.pos_into_render_lines;
            loop {
                match self.render_lines[i].line_type {
                    LineType::Independent => {
                        break;
                    }
                    LineType::Start => {
                        break;
                    }
                    LineType::Between => {
                        i -= 1;
                    }
                    LineType::End => {
                        i -= 1;
                    }
                    LineType::Empty => {
                        break;
                    }
                }
            }
            self.top_visible_line.hard_line_info.pos_into_render_lines = i;

            self.row_number = 0;
        }
        self.col_hint = self.line_column;
    }
    fn compute_position_from_index_due_to_deletion(&mut self) {
        let mut sum = 0;
        let mut current_position = 0;
        let mut hard_lines_passed = 0;
        let mut i = self.top_visible_line.hard_line_info.pos_into_render_lines;
        if self.index < self.top_visible_line.hard_line_info.start_idx_in_global_buf {
            let mut back_offset = self.top_visible_line.hard_line_info.start_idx_in_global_buf;
            match self.render_lines[i].line_type {
                LineType::Independent => {
                    hard_lines_passed += 1;
                }
                LineType::Start => {
                    hard_lines_passed += 1;
                }
                LineType::Between => {}
                LineType::End => {}
                LineType::Empty => {
                    hard_lines_passed += 1;
                }
            }
            i -= 1;
            loop {
                back_offset -= self.render_lines[i].length;
                if back_offset <= self.index {
                    break;
                }
                match self.render_lines[i].line_type {
                    LineType::Independent => {
                        hard_lines_passed += 1;
                    }
                    LineType::Start => {
                        hard_lines_passed += 1;
                    }
                    LineType::Between => {}
                    LineType::End => {}
                    LineType::Empty => {
                        hard_lines_passed += 1;
                    }
                }
                i -= 1;
            }
            loop {
                match self.render_lines[i].line_type {
                    LineType::Independent => {
                        break;
                    }
                    LineType::Start => {
                        break;
                    }
                    LineType::Between => {
                        i -= 1;
                    }
                    LineType::End => {
                        i -= 1;
                    }
                    LineType::Empty => {
                        break;
                    }
                }
            }
            self.top_visible_line.hard_line_info.hard_line_no -= hard_lines_passed;
            self.top_visible_line.hard_line_info.pos_into_render_lines = i;
            self.top_visible_line.hard_line_info.start_idx_in_global_buf = self
                .piece_tree
                .get_start_offset_of_a_line(self.top_visible_line.hard_line_info.hard_line_no);
        }
        let local_index = self.index - self.top_visible_line.hard_line_info.start_idx_in_global_buf;
        hard_lines_passed = 0;
        let last_pos = self.render_lines.len() - 1;
        for (pos, line) in self
            .render_lines
            .iter()
            .enumerate()
            .skip(self.top_visible_line.hard_line_info.pos_into_render_lines)
        {
            let line_end = sum + line.length;
            if local_index < line_end {
                break;
            }
            if local_index == line_end && pos == last_pos {
                break;
            }
            sum = line_end;
            if matches!(line.line_type, LineType::Independent | LineType::End) {
                hard_lines_passed += 1;
            }
            current_position += 1;
        }

        let curr_pos_into_lines = i + current_position;
        let current_line = self.render_lines[curr_pos_into_lines];
        let offset_in_line = local_index - sum;
        if matches!(current_line.line_type, LineType::Empty) {
            self.line_column = 0;
        } else {
            self.line_column = (&self.buffer
                [current_line.start_in_buffer..current_line.start_in_buffer + offset_in_line])
                .width();
        }
        let candidate_row_number =
            curr_pos_into_lines as i32 - self.top_visible_line.pos_into_render_lines as i32;
        if candidate_row_number < 0 {
            self.top_visible_line.pos_into_render_lines -= candidate_row_number.abs() as usize;
        }
        self.row_number = curr_pos_into_lines - self.top_visible_line.pos_into_render_lines;
        if self.row_number >= self.window_height {
            self.top_visible_line.pos_into_render_lines =
                self.row_number + self.top_visible_line.pos_into_render_lines;
            self.top_visible_line.hard_line_info.hard_line_no += hard_lines_passed;
            self.top_visible_line.hard_line_info.start_idx_in_global_buf = self
                .piece_tree
                .get_start_offset_of_a_line(self.top_visible_line.hard_line_info.hard_line_no);
            let mut i = self.top_visible_line.pos_into_render_lines;
            loop {
                match self.render_lines[i].line_type {
                    LineType::Independent => {
                        break;
                    }
                    LineType::Start => {
                        break;
                    }
                    LineType::Between => {
                        i -= 1;
                    }
                    LineType::End => {
                        i -= 1;
                    }
                    LineType::Empty => {
                        break;
                    }
                }
            }
            self.top_visible_line.hard_line_info.pos_into_render_lines = i;

            self.row_number = 0;
        }
        self.col_hint = self.line_column;
    }
    fn compute_new_horizontal_start_line(&mut self) {
        if self.wrap {
            self.column_number = self.line_column;
            return;
        }
        let end_of_line = self.start_of_line + self.window_width;
        if self.line_column < self.start_of_line {
            let gap = self.start_of_line - self.line_column;
            self.start_of_line -= gap;
        } else if self.line_column > end_of_line {
            let gap = self.line_column - end_of_line;
            self.start_of_line += gap;
        }
        self.column_number = self.line_column - self.start_of_line;
        let line = self.render_lines[self.top_visible_line.pos_into_render_lines + self.row_number];
        let end = line.start_in_buffer + line.length;
        if line.width > self.start_of_line {
            let suffix_width = line.width - self.start_of_line;
            let (_, suffix_width_truncated) =
                (&self.buffer[line.start_in_buffer..end]).unicode_truncate_start(suffix_width);
            if suffix_width_truncated < suffix_width {
                self.column_number -= suffix_width - suffix_width_truncated;
            }
        }
    }
    fn compute_line_starts_with_no_wrap(&mut self) {
        if self.buffer.is_empty() {
            self.render_lines.push(TextEditorLine {
                start_in_buffer: 0,
                length: 0,
                line_type: LineType::Empty,
                width: 0,
            });
            return;
        }
        let mut offset = 0;
        let mut no_of_hard_lines = 0;
        for line in self.buffer.lines() {
            no_of_hard_lines += 1;
            let txt_line = TextEditorLine {
                start_in_buffer: offset,
                length: line.len(),
                line_type: LineType::Independent,
                width: line.width(),
            };
            self.render_lines.push(txt_line);
            offset += line.len();
            if offset < self.buffer.len() && self.buffer.as_bytes()[offset] == b'\n' {
                if let Some(last) = self.render_lines.last_mut() {
                    last.length += 1;
                }
                offset += 1;
            } else if offset < self.buffer.len() && self.buffer.as_bytes()[offset] == b'\r' {
                offset += 2;
                if let Some(last) = self.render_lines.last_mut() {
                    last.length += 2;
                }
            }
        }
        self.no_of_hard_lines_queried = no_of_hard_lines;
        if self.buffer.as_bytes()[self.buffer.len() - 1] == b'\n'
            && self.buffer_start_index + self.buffer.len() == self.piece_tree.get_tree_len()
        {
            let txt_line = TextEditorLine {
                start_in_buffer: 0,
                length: 0,
                line_type: LineType::Empty,
                width: 0,
            };
            self.render_lines.push(txt_line);
        }
    }

    fn compute_line_starts_with_wrap(&mut self) {
        if self.buffer.is_empty() {
            self.render_lines.push(TextEditorLine {
                start_in_buffer: 0,
                length: 0,
                line_type: LineType::Empty,
                width: 0,
            });
            return;
        }
        let mut offset = 0;
        let mut no_of_hard_lines = 0;
        for line in self.buffer.lines() {
            no_of_hard_lines += 1;
            let line_width = line.width();
            if line_width <= self.window_width {
                let txt_line = TextEditorLine {
                    start_in_buffer: offset,
                    length: line.len(),
                    line_type: LineType::Independent,
                    width: line.width(),
                };
                self.render_lines.push(txt_line);
                offset += line.len();
            } else {
                let options = Options::new(self.window_width).preserve_trailing_space(true);
                let broken_lines = wrap(line, &options);
                let mut inner_offset = offset;
                let broken_lines_len = broken_lines.len();
                for (i, broken_line) in broken_lines.iter().enumerate() {
                    let line_type = if i == 0 {
                        LineType::Start
                    } else if i == broken_lines_len - 1 {
                        LineType::End
                    } else {
                        LineType::Between
                    };
                    let txt_line = TextEditorLine {
                        start_in_buffer: inner_offset,
                        length: broken_line.len(),
                        line_type,
                        width: broken_line.width(),
                    };
                    self.render_lines.push(txt_line);
                    inner_offset += broken_line.len();
                }
                offset += line.len();
            }

            if offset < self.buffer.len() && self.buffer.as_bytes()[offset] == b'\n' {
                if let Some(last) = self.render_lines.last_mut() {
                    last.length += 1;
                }
                offset += 1;
            } else if offset < self.buffer.len() && self.buffer.as_bytes()[offset] == b'\r' {
                offset += 2;
                if let Some(last) = self.render_lines.last_mut() {
                    last.length += 2;
                }
            }
        }
        self.no_of_hard_lines_queried = no_of_hard_lines;
        if self.buffer.as_bytes()[self.buffer.len() - 1] == b'\n'
            && self.buffer_start_index + self.buffer.len() == self.piece_tree.get_tree_len()
        {
            let txt_line = TextEditorLine {
                start_in_buffer: 0,
                length: 0,
                line_type: LineType::Empty,
                width: 0,
            };
            self.render_lines.push(txt_line);
        }
    }
    fn compute_extra_line_starts_with_no_wrap(&mut self, previous_buffer_len: usize) {
        let mut offset = previous_buffer_len;
        let mut no_of_hard_lines = 0;
        let buf = &self.buffer[previous_buffer_len..];
        if buf.is_empty() {
            self.render_lines.push(TextEditorLine {
                start_in_buffer: 0,
                length: 0,
                line_type: LineType::Empty,
                width: 0,
            });
            return;
        }
        for line in buf.lines() {
            no_of_hard_lines += 1;
            let txt_line = TextEditorLine {
                start_in_buffer: offset,
                length: line.len(),
                line_type: LineType::Independent,
                width: line.width(),
            };
            self.render_lines.push(txt_line);
            offset += line.len();
            if offset < self.buffer.len() && self.buffer.as_bytes()[offset] == b'\n' {
                if let Some(last) = self.render_lines.last_mut() {
                    last.length += 1;
                }
                offset += 1;
            } else if offset < self.buffer.len() && self.buffer.as_bytes()[offset] == b'\r' {
                offset += 2;
                if let Some(last) = self.render_lines.last_mut() {
                    last.length += 2;
                }
            }
        }
        self.no_of_hard_lines_queried += no_of_hard_lines;
        if self.buffer.as_bytes()[self.buffer.len() - 1] == b'\n'
            && self.top_visible_line.hard_line_info.start_idx_in_global_buf + buf.len()
                == self.piece_tree.get_tree_len()
        {
            let txt_line = TextEditorLine {
                start_in_buffer: 0,
                length: 0,
                line_type: LineType::Empty,
                width: 0,
            };
            self.render_lines.push(txt_line);
        }
    }
    fn compute_extra_line_starts_with_wrap(&mut self, previous_buffer_len: usize) {
        let mut offset = previous_buffer_len;
        let mut no_of_hard_lines = 0;
        let buf = &self.buffer[previous_buffer_len..];
        if buf.is_empty() {
            self.render_lines.push(TextEditorLine {
                start_in_buffer: 0,
                length: 0,
                line_type: LineType::Empty,
                width: 0,
            });
            return;
        }
        for line in buf.lines() {
            no_of_hard_lines += 1;
            let line_width = line.width();
            if line_width <= self.window_width {
                let txt_line = TextEditorLine {
                    start_in_buffer: offset,
                    length: line.len(),
                    line_type: LineType::Independent,
                    width: line.width(),
                };
                self.render_lines.push(txt_line);
                offset += line.len();
            } else {
                let options = Options::new(self.window_width).preserve_trailing_space(true);
                let broken_lines = wrap(line, &options);
                let mut inner_offset = offset;
                let broken_lines_len = broken_lines.len();
                for (i, broken_line) in broken_lines.iter().enumerate() {
                    let line_type = if i == 0 {
                        LineType::Start
                    } else if i == broken_lines_len - 1 {
                        LineType::End
                    } else {
                        LineType::Between
                    };
                    let line_width = broken_line.width();
                    let txt_line = TextEditorLine {
                        start_in_buffer: inner_offset,
                        length: broken_line.len(),
                        line_type,
                        width: line_width,
                    };
                    self.render_lines.push(txt_line);
                    inner_offset += broken_line.len();
                }
                offset += line.len();
            }

            if offset < self.buffer.len() && self.buffer.as_bytes()[offset] == b'\n' {
                if let Some(last) = self.render_lines.last_mut() {
                    last.length += 1;
                }
                offset += 1;
            } else if offset < self.buffer.len() && self.buffer.as_bytes()[offset] == b'\r' {
                offset += 2;
                if let Some(last) = self.render_lines.last_mut() {
                    last.length += 2;
                }
            }
        }
        self.no_of_hard_lines_queried += no_of_hard_lines;
        if self.buffer.as_bytes()[self.buffer.len() - 1] == b'\n'
            && self.top_visible_line.hard_line_info.start_idx_in_global_buf + buf.len()
                == self.piece_tree.get_tree_len()
        {
            let txt_line = TextEditorLine {
                start_in_buffer: 0,
                length: 0,
                line_type: LineType::Empty,
                width: 0,
            };
            self.render_lines.push(txt_line);
        }
    }
}

fn get_new_top_line(
    top_line_old: i32,
    window_height: i32,
    cursor_line_new: i32,
    scroll_off: i32,
) -> usize {
    let min_top = cursor_line_new - window_height + 1 + scroll_off;
    let max_top = cursor_line_new - scroll_off;
    let top_line_new = max(min_top, min(top_line_old, max_top));
    (max(0, top_line_new)) as usize
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingOperator {
    Delete,
    Yank,
    NextBracket,
    PrevBracket,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Mode {
    #[default]
    Normal,
    Visual,
    Insert,
    Exiting,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum LineType {
    Independent,
    Start,
    Between,
    End,
    Empty,
}

#[derive(Clone, Copy)]
struct ByteEdit {
    start_byte: usize,
    old_end_byte: usize,
    new_end_byte: usize,
}

struct UndoRedoState {
    top_visible_line: TopVisibleLine,
    buffer_start_index: usize,
    index: usize,
    edit: ByteEdit,
}
#[derive(Clone, Copy, Debug)]
pub struct TextEditorLine {
    start_in_buffer: usize,
    length: usize,
    line_type: LineType,
    width: usize,
}

struct CursorTextIter<'a> {
    piece_tree: &'a PieceTree,
    current_pos: usize,
    end: usize,
}
impl<'a> Iterator for CursorTextIter<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        if self.current_pos < self.end {
            let piece_bytes = self.piece_tree.get_bytes_starting_at(self.current_pos);
            if piece_bytes.is_empty() {
                return None;
            }
            let distance_to_end = self.end - self.current_pos;
            let distance_taken = min(distance_to_end, piece_bytes.len());
            self.current_pos += distance_taken;
            Some(&piece_bytes[..distance_taken])
        } else {
            return None;
        }
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    // Cut the given rectangle into three vertical pieces
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    // Then cut the middle vertical piece into three width-wise pieces
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1] // Return the middle chunk
}

pub const DEFAULT_STYLE: Style = Style::new().fg(Color::Rgb(0xCD, 0xD6, 0xF4));
pub const EDITOR_BG: Color = Color::Rgb(0x1E, 0x1E, 0x2E);

pub fn style_for_capture(name: &str) -> Style {
    match name {
        "comment" => Style::new()
            .fg(Color::Rgb(0x6C, 0x70, 0x86))
            .add_modifier(Modifier::ITALIC),
        "comment.documentation" => Style::new()
            .fg(Color::Rgb(0xA6, 0xAD, 0xC8))
            .add_modifier(Modifier::ITALIC),
        "keyword" => Style::new()
            .fg(Color::Rgb(0xCB, 0xA6, 0xF7))
            .add_modifier(Modifier::BOLD),
        "function" | "function.method" => Style::new().fg(Color::Rgb(0x89, 0xB4, 0xFA)),
        "function.builtin" => Style::new().fg(Color::Rgb(0x74, 0xC7, 0xEC)),
        "function.macro" => Style::new().fg(Color::Rgb(0x94, 0xE2, 0xD5)),
        "type" | "type.builtin" => Style::new().fg(Color::Rgb(0xF9, 0xE2, 0xAF)),
        "constructor" | "variable.builtin" => Style::new().fg(Color::Rgb(0xF3, 0x8B, 0xA8)),
        "constant" | "constant.builtin" => Style::new().fg(Color::Rgb(0xFA, 0xB3, 0x87)),
        "string" => Style::new().fg(Color::Rgb(0xA6, 0xE3, 0xA1)),
        "escape" | "attribute" | "punctuation.special" => {
            Style::new().fg(Color::Rgb(0xF5, 0xC2, 0xE7))
        }
        "property" => Style::new().fg(Color::Rgb(0xB4, 0xBE, 0xFE)),
        "variable.parameter" => Style::new()
            .fg(Color::Rgb(0xEB, 0xA0, 0xAC))
            .add_modifier(Modifier::ITALIC),
        "label" => Style::new()
            .fg(Color::Rgb(0xF2, 0xCD, 0xCD))
            .add_modifier(Modifier::ITALIC),
        "operator" => Style::new().fg(Color::Rgb(0x89, 0xDC, 0xEB)),
        "punctuation.bracket" | "punctuation.delimiter" => {
            Style::new().fg(Color::Rgb(0x93, 0x99, 0xB2))
        }
        _ => match name.split('.').next() {
            Some(base) if base != name => style_for_capture(base),
            _ => DEFAULT_STYLE,
        },
    }
}

pub fn build_rust_capture_styles(query: &Query) -> Vec<Style> {
    query
        .capture_names()
        .iter()
        .map(|name| style_for_capture(name))
        .collect()
}

fn get_overlap<T: Ord + Copy>(r1: &Range<T>, r2: &Range<T>) -> Option<Range<T>> {
    let start = max(r1.start, r2.start);
    let end = min(r1.end, r2.end);

    if start < end { Some(start..end) } else { None }
}

#[derive(Debug, PartialEq, Eq)]
pub enum LspProgressKind {
    Begin {
        title: String,
        message: Option<String>,
        percentage: Option<u32>,
    },
    Report {
        message: Option<String>,
        percentage: Option<u32>,
    },
    End {
        message: Option<String>,
    },
}

pub enum UIEvent {
    KeyPressEvent(KeyEvent),
    PasteEvent(String),
    ResizeEvent {
        width: u16,
        height: u16,
    },
    LspInitialized {
        sender: Sender<ToLspMessage>,
        server_capabilities: ServerCapabilities,
        server_info: Option<ServerInfo>,
    },
    LspSetupFailed(String),
    LspLogs {
        message: String,
        severity: MessageType,
    },
    LspShowMessageRequest {
        id: RequestId,
        message: String,
        severity: MessageType,
        actions: Option<Vec<MessageActionItem>>,
    },
    LspProgress {
        token: ProgressToken,
        kind: LspProgressKind,
    },
    LspDiagnostics {
        uri: Uri,
        version: Option<i32>,
        diagnostics: Vec<Diagnostic>,
    },
    LspCompletions {
        items: Vec<CompletionItem>,
        is_incomplete: bool,
    },
}

fn file_path_to_uri(file_path: &str) -> Option<Uri> {
    if file_path.is_empty() {
        return None;
    }
    let path = Path::new(file_path);
    if let Some(uri) = path_to_uri(path) {
        return Some(uri);
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let url = Url::from_file_path(abs).ok()?;
    Some(Uri::from(url.to_string()))
}

#[cfg(test)]
#[path = "../tests/old/app_tests.rs"]
mod tests;
