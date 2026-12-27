use std::sync::mpsc;

use gen_lsp_types::{CodeActionProvider, DocumentFormattingProvider, TextEdit};

use super::*;

fn test_app() -> App {
    let (_tx, rx) = mpsc::channel();
    App::new(
        "",
        80,
        24,
        false,
        None,
        "main.rs".to_string(),
        None,
        None,
        rx,
    )
}

#[test]
fn lsp_progress_lifecycle_updates_and_clears() {
    let mut app = test_app();
    let token = ProgressToken::String("rustAnalyzer/Indexing".to_string());

    app.handle_lsp_progress(
        token.clone(),
        LspProgressKind::Begin {
            title: "Indexing".to_string(),
            message: Some("0/10".to_string()),
            percentage: Some(0),
        },
    );
    assert_eq!(app.lsp_progress.len(), 1);
    assert_eq!(
        App::format_progress_item(&app.lsp_progress[0]),
        "Indexing 0%: 0/10"
    );

    app.handle_lsp_progress(
        token.clone(),
        LspProgressKind::Report {
            message: None,
            percentage: Some(50),
        },
    );
    assert_eq!(
        App::format_progress_item(&app.lsp_progress[0]),
        "Indexing 50%: 0/10"
    );

    app.handle_lsp_progress(
        token,
        LspProgressKind::End {
            message: Some("Done".to_string()),
        },
    );
    assert!(app.lsp_progress.is_empty());
}

#[test]
fn utf16_position_roundtrip() {
    let (_tx, rx) = mpsc::channel();
    let content = "let a = 1;\nlet s = \"🦀\";\nlet b = 2;";
    let app = App::new(
        content,
        80,
        24,
        false,
        None,
        "main.rs".to_string(),
        None,
        None,
        rx,
    );

    // Byte offset right after the crab emoji on line 1 (🦀 is 4 UTF-8 bytes, 2 UTF-16 units)
    let after_crab = content.find("🦀").unwrap() + "🦀".len();
    let pos = app.byte_offset_to_lsp_position(after_crab);
    assert_eq!(pos, LspPosition::new(1, 11));
    assert_eq!(app.lsp_position_to_byte_offset(pos), after_crab);

    // Line 2 start
    let line2_start = content.find("let b").unwrap();
    let pos2 = app.byte_offset_to_lsp_position(line2_start);
    assert_eq!(pos2, LspPosition::new(2, 0));
    assert_eq!(app.lsp_position_to_byte_offset(pos2), line2_start);
}

#[test]
fn language_ids_recognize_c_and_cpp_files() {
    assert_eq!(Language::from_path("main.c"), Some(Language::C));
    assert_eq!(Language::from_path("include/header.h"), Some(Language::C));
    assert_eq!(Language::from_path("MAIN.C"), Some(Language::C));
    assert_eq!(Language::from_path("src/main.cpp"), Some(Language::Cpp));
    assert_eq!(Language::from_path("src/main.cxx"), Some(Language::Cpp));
    assert_eq!(Language::from_path("src/main.hh"), Some(Language::Cpp));
    assert_eq!(Language::from_path("src/main.hxx"), Some(Language::Cpp));
    assert_eq!(Language::from_path("src/main.rs"), Some(Language::Rust));
    assert_eq!(Language::from_path("notes.txt"), None);
    assert_eq!(App::language_label("src/main.cxx"), "C++");
    assert_eq!(App::language_label("src/main.hh"), "C++");
    assert_eq!(App::language_label("src/main.hxx"), "C++");
}

#[test]
fn lsp_document_lifecycle_and_completion_insertion() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let mut app = App::new(
        "fn main() {\n    pri\n}\n",
        80,
        24,
        false,
        None,
        "src/main.rs".to_string(),
        None,
        None,
        ui_rx,
    );
    app.compute_line_starts_with_no_wrap();
    app.to_lsp_tx = Some(lsp_tx);
    app.lsp_did_open();
    assert!(app.active_file().document_opened);

    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Notification(n) => assert_eq!(n.method, "textDocument/didOpen"),
        _ => panic!("expected didOpen notification"),
    }

    // Move cursor to end of "pri" (line 1, col 7 -> byte offset 19)
    app.active_view_mut().cursor.index = 19;
    app.active_document_mut().mode = Mode::Insert;
    app.request_completions(CompletionTriggerKind::Invoked, None);
    assert!(matches!(
        app.active_file().completion,
        CompletionUiState::Pending {
            triggered_by_char: false
        }
    ));
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Request { method, kind, .. } => {
            assert_eq!(method, "textDocument/completion");
            assert_eq!(kind, LspRequestKind::Completion);
        }
        _ => panic!("expected completion request"),
    }

    app.active_file_mut().completion = CompletionUiState::Open(Box::new(CompletionState {
        all_items: vec![
            CompletionItem {
                label: "println!".to_string(),
                text_edit: Some(CompletionItemTextEdit::TextEdit(TextEdit::new(
                    LspRange::new(LspPosition::new(1, 4), LspPosition::new(1, 7)),
                    "println!".to_string(),
                ))),
                ..Default::default()
            },
            CompletionItem {
                label: "panic!".to_string(),
                ..Default::default()
            },
        ],
        filtered_indices: vec![0, 1],
        is_incomplete: false,
        selected: 0,
        scroll_offset: 0,
        triggered_by_char: false,
        doc_view: BufferView::default(),
        doc_focused: false,
        doc_keymap: NormalKeyParser::default(),
        pending_resolve_idx: None,
        resolved_indices: HashSet::new(),

        lowercase_filter_keys: Vec::new(),
    }));
    app.accept_selected_completion();
    assert!(matches!(
        app.active_file().completion,
        CompletionUiState::Closed
    ));

    let mut text = String::new();
    app.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, "fn main() {\n    println!\n}\n");

    // The replacement is applied as one atomic edit with a single didChange.
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Notification(n) => assert_eq!(n.method, "textDocument/didChange"),
        _ => panic!("expected didChange notification"),
    }

    app.lsp_did_close();
    assert!(!app.active_file().document_opened);
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Notification(n) => assert_eq!(n.method, "textDocument/didClose"),
        _ => panic!("expected didClose notification"),
    }
}

#[test]
fn completion_state_machine_filters_locally_and_handles_incomplete() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let mut app = App::new(
        "fn main() {\n    \n}\n",
        80,
        24,
        false,
        None,
        "src/main.rs".to_string(),
        None,
        None,
        ui_rx,
    );
    app.compute_line_starts_with_no_wrap();
    app.to_lsp_tx = Some(lsp_tx);
    app.lsp_did_open();
    let _ = lsp_rx.try_recv().unwrap(); // didOpen

    app.active_document_mut().mode = Mode::Insert;
    app.active_view_mut().cursor.index = 16; // after 4 spaces on line 1

    // 1. Typing 'p' while Closed -> fires Invoked completion and enters Pending
    app.insert(app.active_view().cursor.index, "p");
    app.update_completion_after_char('p', "p");
    let _ = lsp_rx.try_recv().unwrap(); // didChange
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Request { method, params, .. } => {
            assert_eq!(method, "textDocument/completion");
            assert_eq!(params["context"]["triggerKind"], 1);
        }
        _ => panic!("expected Invoked completion request"),
    }
    assert!(matches!(
        app.active_file().completion,
        CompletionUiState::Pending { .. }
    ));

    // 2. Server responds with is_incomplete: false -> Open
    app.active_file_mut().completion = CompletionUiState::Open(Box::new(CompletionState {
        all_items: vec![
            CompletionItem {
                label: "println!".to_string(),
                ..Default::default()
            },
            CompletionItem {
                label: "print!".to_string(),
                ..Default::default()
            },
            CompletionItem {
                label: "panic!".to_string(),
                ..Default::default()
            },
        ],
        filtered_indices: vec![0, 1, 2],
        is_incomplete: false,
        selected: 0,
        scroll_offset: 0,
        triggered_by_char: false,
        doc_view: BufferView::default(),
        doc_focused: false,
        doc_keymap: NormalKeyParser::default(),
        pending_resolve_idx: None,
        resolved_indices: HashSet::new(),

        lowercase_filter_keys: Vec::new(),
    }));

    // 3. Typing 'r' while Open with is_incomplete: false -> filters locally, NO new request
    app.insert(app.active_view().cursor.index, "r");
    app.update_completion_after_char('r', "r");
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Notification(n) => assert_eq!(n.method, "textDocument/didChange"),
        _ => panic!("expected didChange"),
    }
    assert!(
        lsp_rx.try_recv().is_err(),
        "should not re-request when is_incomplete is false"
    );
    if let CompletionUiState::Open(ref state) = app.active_file().completion {
        assert_eq!(state.filtered_indices, vec![0, 1]); // println!, print! (panic! filtered out)
    } else {
        panic!("expected Open completion state");
    }

    // 4. With is_incomplete: true -> typing 'i' fires TriggerForIncompleteCompletions (3)
    if let CompletionUiState::Open(ref mut state) = app.active_file_mut().completion {
        state.is_incomplete = true;
    }
    app.insert(app.active_view().cursor.index, "i");
    app.update_completion_after_char('i', "i");
    let _ = lsp_rx.try_recv().unwrap(); // didChange
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Request { method, params, .. } => {
            assert_eq!(method, "textDocument/completion");
            assert_eq!(params["context"]["triggerKind"], 3);
        }
        _ => panic!("expected TriggerForIncompleteCompletions request"),
    }
}

fn make_test_app(content: &str) -> App {
    let (_ui_tx, ui_rx) = std::sync::mpsc::channel();
    let mut app = App::new(
        content,
        80,
        24,
        false,
        None,
        "src/main.rs".to_string(),
        None,
        None,
        ui_rx,
    );
    app.compute_line_starts_with_no_wrap();
    app
}

#[test]
fn auto_indent_and_smart_enter_between_braces() {
    let mut app = make_test_app("    let x = 1;");
    app.active_view_mut().cursor.index = 14; // end of "    let x = 1;"
    app.compute_position_from_index_due_to_insertion();
    app.handle_insert_enter();

    let mut text = String::new();
    app.active_buffer().tree().get_sub_text(
        &mut text,
        0,
        app.active_buffer().tree().get_tree_len(),
    );
    assert_eq!(text, "    let x = 1;\n    ");
    assert_eq!(app.active_view().cursor.index, "    let x = 1;\n    ".len());

    // Smart Enter between { and }
    let mut app2 = make_test_app("    fn foo() {}");
    app2.active_view_mut().cursor.index = "    fn foo() {".len();
    app2.compute_position_from_index_due_to_insertion();
    app2.handle_insert_enter();

    let mut text2 = String::new();
    app2.active_buffer().tree().get_sub_text(
        &mut text2,
        0,
        app2.active_buffer().tree().get_tree_len(),
    );
    assert_eq!(text2, "    fn foo() {\n        \n    }");
    assert_eq!(
        app2.active_view().cursor.index,
        "    fn foo() {\n        ".len()
    );
}

#[test]
fn autopairs_overtype_and_pair_backspace() {
    let mut app = make_test_app("");

    // '(' inserts '()' and places cursor between them
    app.handle_insert_char('(');
    let mut text = String::new();
    app.active_buffer().tree().get_sub_text(
        &mut text,
        0,
        app.active_buffer().tree().get_tree_len(),
    );
    assert_eq!(text, "()");
    assert_eq!(app.active_view().cursor.index, 1);

    // Overtyping ')' moves cursor past ')' without duplicating it
    app.handle_insert_char(')');
    text.clear();
    app.active_buffer().tree().get_sub_text(
        &mut text,
        0,
        app.active_buffer().tree().get_tree_len(),
    );
    assert_eq!(text, "()");
    assert_eq!(app.active_view().cursor.index, 2);

    // Pair-aware backspace deletes both '[' and ']'
    app.handle_insert_char('[');
    assert_eq!(app.active_view().cursor.index, 3);
    app.handle_insert_backspace();
    text.clear();
    app.active_buffer().tree().get_sub_text(
        &mut text,
        0,
        app.active_buffer().tree().get_tree_len(),
    );
    assert_eq!(text, "()");
    assert_eq!(app.active_view().cursor.index, 2);
}

#[test]
fn tab_backtab_soft_backspace_and_open_lines() {
    let mut app = make_test_app("let x = 1;");

    // Tab at col 0 inserts 4 spaces
    app.handle_insert_tab();
    let mut text = String::new();
    app.active_buffer().tree().get_sub_text(
        &mut text,
        0,
        app.active_buffer().tree().get_tree_len(),
    );
    assert_eq!(text, "    let x = 1;");
    assert_eq!(app.active_view().cursor.index, 4);

    // Soft-tab backspace deletes 4 spaces at once
    app.handle_insert_backspace();
    text.clear();
    app.active_buffer().tree().get_sub_text(
        &mut text,
        0,
        app.active_buffer().tree().get_tree_len(),
    );
    assert_eq!(text, "let x = 1;");
    assert_eq!(app.active_view().cursor.index, 0);

    // Tab then BackTab dedents line while keeping cursor on same text
    app.handle_insert_tab();
    app.handle_insert_char('a');
    app.handle_insert_backtab();
    text.clear();
    app.active_buffer().tree().get_sub_text(
        &mut text,
        0,
        app.active_buffer().tree().get_tree_len(),
    );
    assert_eq!(text, "alet x = 1;");
    assert_eq!(app.active_view().cursor.index, 1);

    // Normal-mode 'o' opens indented line below
    let mut app2 = make_test_app("fn main() {");
    app2.open_line_below();
    let mut text2 = String::new();
    app2.active_buffer().tree().get_sub_text(
        &mut text2,
        0,
        app2.active_buffer().tree().get_tree_len(),
    );
    assert_eq!(text2, "fn main() {\n    ");
    assert!(matches!(app2.active_document().mode, Mode::Insert));

    // Visual-mode surround wraps selection in matching delimiters
    let mut app3 = make_test_app("hello");
    app3.active_file_mut().file_path.clear();
    app3.active_view_mut().visual_anchor = Some(0);
    app3.active_view_mut().cursor.index = 4; // inclusive visual range covers "hello"
    app3.active_document_mut().mode = Mode::Visual;
    app3.surround_visual_selection('(', ')');
    let mut text3 = String::new();
    app3.active_buffer().tree().get_sub_text(
        &mut text3,
        0,
        app3.active_buffer().tree().get_tree_len(),
    );
    assert_eq!(text3, "(hello)");
    assert!(matches!(app3.active_document().mode, Mode::Normal));
}

fn make_diag(
    line: u32,
    start_char: u32,
    end_char: u32,
    severity: DiagnosticSeverity,
    message: &str,
) -> Diagnostic {
    Diagnostic {
        range: LspRange::new(
            LspPosition::new(line, start_char),
            LspPosition::new(line, end_char),
        ),
        severity: Some(severity),
        message: gen_lsp_types::Message::String(message.to_string()),
        ..Default::default()
    }
}

#[test]
fn lsp_diagnostics_filtering_counts_and_current_line() {
    let mut app = make_test_app("fn main() {\n    let x = ;\n    let y = 1;\n}\n");
    let doc_uri = app.active_file().document_uri.clone().unwrap();
    let other_uri = file_path_to_uri("/tmp/other.rs").unwrap();

    // Diagnostics for a different file are ignored
    app.handle_lsp_diagnostics(
        other_uri,
        None,
        vec![make_diag(0, 0, 2, DiagnosticSeverity::Error, "wrong file")],
    );
    assert!(app.active_file().diagnostics.is_empty());

    // Stale version diagnostics are ignored
    app.active_file_mut().document_version = 3;
    app.handle_lsp_diagnostics(
        doc_uri.clone(),
        Some(2),
        vec![make_diag(0, 0, 2, DiagnosticSeverity::Error, "stale")],
    );
    assert!(app.active_file().diagnostics.is_empty());

    // Matching version diagnostics are stored, sorted, counted, and shown on cursor line
    app.handle_lsp_diagnostics(
        doc_uri,
        Some(3),
        vec![
            make_diag(2, 8, 9, DiagnosticSeverity::Warning, "unused variable `y`"),
            make_diag(1, 12, 13, DiagnosticSeverity::Error, "expected expression"),
        ],
    );
    assert_eq!(app.diagnostic_counts(), (1, 1));
    assert_eq!(
        app.line_diagnostic_severity(1),
        Some(DiagnosticSeverity::Error)
    );
    assert_eq!(
        app.line_diagnostic_severity(2),
        Some(DiagnosticSeverity::Warning)
    );

    // Move cursor onto line 1 -> current diagnostic message & footer summary reflect it
    app.active_view_mut().cursor.index = "fn main() {\n    let x = ".len();
    assert_eq!(
        app.diagnostic_at_cursor_or_line()
            .map(App::diagnostic_message_text),
        Some("expected expression")
    );
    let footer_text: String = app
        .build_logs_footer()
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(footer_text.contains("E:1"));
    assert!(footer_text.contains("W:1"));
    assert!(footer_text.contains("expected expression"));
}

#[test]
fn lsp_diagnostics_navigation_and_rendering() {
    let mut app = make_test_app("fn main() {\n    let a = ;\n    let b = ;\n}\n");
    let doc_uri = app.active_file().document_uri.clone().unwrap();
    app.handle_lsp_diagnostics(
        doc_uri,
        None,
        vec![
            make_diag(1, 12, 13, DiagnosticSeverity::Error, "err 1"),
            make_diag(2, 12, 13, DiagnosticSeverity::Warning, "warn 2"),
        ],
    );

    // Jump forward (]d) from start -> err 1 -> warn 2 -> wraps to err 1
    app.jump_to_diagnostic(DiagnosticDirection::Next);
    let err1_off = app.lsp_position_to_byte_offset(LspPosition::new(1, 12));
    let warn2_off = app.lsp_position_to_byte_offset(LspPosition::new(2, 12));
    assert_eq!(app.active_view().cursor.index, err1_off);

    app.jump_to_diagnostic(DiagnosticDirection::Next);
    assert_eq!(app.active_view().cursor.index, warn2_off);

    app.jump_to_diagnostic(DiagnosticDirection::Next);
    assert_eq!(app.active_view().cursor.index, err1_off);

    // Jump backward ([d) wraps to warn 2
    app.jump_to_diagnostic(DiagnosticDirection::Prev);
    assert_eq!(app.active_view().cursor.index, warn2_off);

    // Gutter colors line 1 red and line 2 yellow
    let gutter = app.get_line_numbers_gutter();
    assert_eq!(gutter[1].spans[0].style.fg, Some(Color::Red));
    assert_eq!(gutter[2].spans[0].style.fg, Some(Color::Yellow));

    // Display content underlines the diagnostic span
    let display = app.get_display_content();
    let has_underlined_red = display[1].spans.iter().any(|s| {
        s.style.add_modifier.contains(Modifier::UNDERLINED)
            && s.style.underline_color == Some(Color::Red)
    });
    assert!(has_underlined_red);
}

fn press_key(app: &mut App, code: KeyCode) {
    app.handle_key_event(KeyEvent::new(code, KeyModifiers::NONE))
        .unwrap();
}

#[test]
fn leader_key_triggers_code_actions_and_formatting_and_cancels() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let mut app = App::new(
        "fn main() {\n    let x = ;\n}\n",
        80,
        24,
        false,
        None,
        "src/main.rs".to_string(),
        None,
        None,
        ui_rx,
    );
    app.compute_line_starts_with_no_wrap();
    app.to_lsp_tx = Some(lsp_tx);
    app.lsp_did_open();
    let _ = lsp_rx.try_recv().unwrap(); // didOpen

    // Place a diagnostic on line 1 and move cursor there
    let doc_uri = app.active_file().document_uri.clone().unwrap();
    app.handle_lsp_diagnostics(
        doc_uri,
        None,
        vec![make_diag(
            1,
            12,
            13,
            DiagnosticSeverity::Error,
            "missing expr",
        )],
    );
    app.active_view_mut().cursor.index = "fn main() {\n    let x = ".len();
    app.compute_position_from_index_due_to_insertion();

    // Unrelated key after <Space> cancels cleanly
    press_key(&mut app, KeyCode::Char(' '));
    assert_eq!(
        app.active_document().pending_operator,
        Some(PendingOperator::Leader)
    );
    press_key(&mut app, KeyCode::Char('x'));
    assert_eq!(app.active_document().pending_operator, None);
    assert!(lsp_rx.try_recv().is_err());

    // <Space>la sends textDocument/codeAction with the diagnostic on line 1
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    assert_eq!(
        app.active_document().pending_operator,
        Some(PendingOperator::LeaderLsp)
    );
    press_key(&mut app, KeyCode::Char('a'));
    assert_eq!(app.active_document().pending_operator, None);
    assert!(matches!(
        app.active_file().code_actions,
        CodeActionUiState::Pending { .. }
    ));
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Request {
            method,
            params,
            kind,
            ..
        } => {
            assert_eq!(method, "textDocument/codeAction");
            assert_eq!(kind, LspRequestKind::CodeAction);
            assert_eq!(params["range"]["start"]["line"], 1);
            assert_eq!(
                params["context"]["diagnostics"].as_array().unwrap().len(),
                1
            );
            assert_eq!(params["context"]["triggerKind"], 1);
        }
        _ => panic!("expected codeAction request"),
    }

    // Esc while Pending closes popup and sends Cancel
    press_key(&mut app, KeyCode::Esc);
    assert!(matches!(
        app.active_file().code_actions,
        CodeActionUiState::Closed
    ));
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Cancel(LspRequestKind::CodeAction) => {}
        _ => panic!("expected Cancel(CodeAction)"),
    }

    // <Space>lf sends textDocument/formatting
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('f'));
    assert_eq!(
        app.active_file().formatting_pending_version,
        Some(app.active_file().document_version)
    );
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Request {
            method,
            params,
            kind,
            ..
        } => {
            assert_eq!(method, "textDocument/formatting");
            assert_eq!(kind, LspRequestKind::Formatting);
            assert_eq!(params["options"]["tabSize"], 4);
            assert_eq!(params["options"]["insertSpaces"], true);
        }
        _ => panic!("expected formatting request"),
    }

    // Unsupported capabilities prevent sending requests
    app.server_capabilities = Some(ServerCapabilities {
        code_action_provider: Some(CodeActionProvider::Bool(false)),
        document_formatting_provider: Some(DocumentFormattingProvider::Bool(false)),
        ..Default::default()
    });
    app.active_file_mut().code_actions = CodeActionUiState::Closed;
    app.active_file_mut().formatting_pending_version = None;
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('a'));
    assert!(matches!(
        app.active_file().code_actions,
        CodeActionUiState::Closed
    ));
    assert!(lsp_rx.try_recv().is_err());

    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('f'));
    assert_eq!(app.active_file().formatting_pending_version, None);
    assert!(lsp_rx.try_recv().is_err());
}

#[test]
fn code_actions_popup_navigation_apply_resolve_and_command() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let mut app = App::new(
        "fn main() {\n    let x = 1;\n}\n",
        80,
        24,
        false,
        None,
        "src/main.rs".to_string(),
        None,
        None,
        ui_rx,
    );
    app.compute_line_starts_with_no_wrap();
    app.to_lsp_tx = Some(lsp_tx);
    app.lsp_did_open();
    let _ = lsp_rx.try_recv().unwrap(); // didOpen
    let doc_uri = app.active_file().document_uri.clone().unwrap();

    // Empty response closes popup with status message
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('a'));
    let _ = lsp_rx.try_recv().unwrap();
    app.handle_lsp_code_actions(vec![]);
    assert!(matches!(
        app.active_file().code_actions,
        CodeActionUiState::Closed
    ));
    assert_eq!(
        app.active_file()
            .lsp_status_message
            .as_ref()
            .map(|(m, _)| m.as_str()),
        Some("No code actions available")
    );

    // Multi-action popup: skips disabled item for initial selection
    let mut changes = std::collections::HashMap::new();
    changes.insert(
        doc_uri.clone(),
        vec![
            TextEdit::new(
                LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 0)),
                "use std::fmt;\n".to_string(),
            ),
            TextEdit::new(
                LspRange::new(LspPosition::new(1, 8), LspPosition::new(1, 9)),
                "_x".to_string(),
            ),
        ],
    );
    let actions = vec![
        CodeActionResponse::CodeAction(CodeAction {
            title: "Unavailable action".to_string(),
            disabled: Some(gen_lsp_types::CodeActionDisabled::new(
                "not applicable".to_string(),
            )),
            ..Default::default()
        }),
        CodeActionResponse::CodeAction(CodeAction {
            title: "Fix unused variable".to_string(),
            kind: Some(CodeActionKind::QuickFix),
            is_preferred: Some(true),
            edit: Some(WorkspaceEdit {
                changes: Some(changes),
                ..Default::default()
            }),
            ..Default::default()
        }),
        CodeActionResponse::Command(Command::new(
            "Run test".to_string(),
            None,
            "rust-analyzer.runSingle".to_string(),
            None,
        )),
        CodeActionResponse::CodeAction(CodeAction {
            title: "Lazy action".to_string(),
            data: Some(serde_json::json!({ "id": 42 })),
            ..Default::default()
        }),
    ];

    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('a'));
    let _ = lsp_rx.try_recv().unwrap();
    app.handle_lsp_code_actions(actions);

    if let CodeActionUiState::Open(ref state) = app.active_file().code_actions {
        assert_eq!(state.selected, 1);
    } else {
        panic!("expected Open code action popup");
    }

    // Navigate down -> 2 (command), up -> 1 (edit), Enter -> applies both edits atomically
    press_key(&mut app, KeyCode::Char('j'));
    if let CodeActionUiState::Open(ref state) = app.active_file().code_actions {
        assert_eq!(state.selected, 2);
    }
    press_key(&mut app, KeyCode::Char('k'));
    press_key(&mut app, KeyCode::Enter);
    assert!(matches!(
        app.active_file().code_actions,
        CodeActionUiState::Closed
    ));

    let mut text = String::new();
    app.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, "use std::fmt;\nfn main() {\n    let _x = 1;\n}\n");

    // Single undo reverts BOTH edits from the code action
    app.undo();
    text.clear();
    app.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, "fn main() {\n    let x = 1;\n}\n");
    let _ = lsp_rx.try_recv().unwrap(); // didChange from apply
    let _ = lsp_rx.try_recv().unwrap(); // didChange from undo

    // Command action sends workspace/executeCommand
    app.active_file_mut().code_actions = CodeActionUiState::Open(CodeActionState {
        actions: vec![CodeActionResponse::Command(Command::new(
            "Run test".to_string(),
            None,
            "rust-analyzer.runSingle".to_string(),
            Some(vec![serde_json::json!({ "target": "main" })]),
        ))],
        selected: 0,
        scroll_offset: 0,
        version: app.active_file().document_version,
    });
    press_key(&mut app, KeyCode::Enter);
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Request {
            method,
            params,
            kind,
            ..
        } => {
            assert_eq!(method, "workspace/executeCommand");
            assert_eq!(kind, LspRequestKind::ExecuteCommand);
            assert_eq!(params["command"], "rust-analyzer.runSingle");
        }
        _ => panic!("expected executeCommand request"),
    }

    // Unresolved action sends codeAction/resolve and applies resolved edit
    app.active_file_mut().code_actions = CodeActionUiState::Open(CodeActionState {
        actions: vec![CodeActionResponse::CodeAction(CodeAction {
            title: "Lazy action".to_string(),
            data: Some(serde_json::json!({ "id": 7 })),
            ..Default::default()
        })],
        selected: 0,
        scroll_offset: 0,
        version: app.active_file().document_version,
    });
    press_key(&mut app, KeyCode::Enter);
    assert!(matches!(
        app.active_file().code_actions,
        CodeActionUiState::Pending { .. }
    ));
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Request { method, kind, .. } => {
            assert_eq!(method, "codeAction/resolve");
            assert_eq!(kind, LspRequestKind::CodeActionResolve);
        }
        _ => panic!("expected codeAction/resolve request"),
    }
    let mut resolved_changes = std::collections::HashMap::new();
    resolved_changes.insert(
        doc_uri,
        vec![TextEdit::new(
            LspRange::new(LspPosition::new(1, 12), LspPosition::new(1, 13)),
            "42".to_string(),
        )],
    );
    app.handle_lsp_code_action_resolved(CodeAction {
        title: "Lazy action".to_string(),
        edit: Some(WorkspaceEdit {
            changes: Some(resolved_changes),
            ..Default::default()
        }),
        ..Default::default()
    });
    text.clear();
    app.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, "fn main() {\n    let x = 42;\n}\n");
}

#[test]
fn visual_mode_code_actions_sends_selection_range() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let mut app = App::new(
        "fn main() {\n    let x = 1 + 2;\n}\n",
        80,
        24,
        false,
        None,
        "src/main.rs".to_string(),
        None,
        None,
        ui_rx,
    );
    app.compute_line_starts_with_no_wrap();
    app.to_lsp_tx = Some(lsp_tx);
    app.lsp_did_open();
    let _ = lsp_rx.try_recv().unwrap(); // didOpen

    // Select "1 + 2" on line 1
    app.active_document_mut().mode = Mode::Visual;
    app.active_view_mut().visual_anchor = Some("fn main() {\n    let x = ".len());
    app.active_view_mut().cursor.index = "fn main() {\n    let x = 1 + ".len();
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('a'));

    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Request { method, params, .. } => {
            assert_eq!(method, "textDocument/codeAction");
            assert_eq!(params["range"]["start"]["line"], 1);
            assert_eq!(params["range"]["start"]["character"], 12);
            assert_eq!(params["range"]["end"]["line"], 1);
            assert_eq!(params["range"]["end"]["character"], 17);
        }
        _ => panic!("expected visual codeAction request"),
    }
}

#[test]
fn formatting_applies_edits_preserves_cursor_undoes_and_discards_stale() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let original = "fn main(){let x=1;}\n";
    let formatted = "fn main() {\n    let x = 1;\n}\n";
    let mut app = App::new(
        original,
        80,
        24,
        false,
        None,
        "src/main.rs".to_string(),
        None,
        None,
        ui_rx,
    );
    app.compute_line_starts_with_no_wrap();
    app.to_lsp_tx = Some(lsp_tx);
    app.lsp_did_open();
    let _ = lsp_rx.try_recv().unwrap(); // didOpen

    // Request formatting and apply full-document edit
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('f'));
    let _ = lsp_rx.try_recv().unwrap();

    app.handle_lsp_formatting_edits(vec![TextEdit::new(
        LspRange::new(LspPosition::new(0, 0), LspPosition::new(2, 0)),
        formatted.to_string(),
    )]);
    let mut text = String::new();
    app.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, formatted);
    assert_eq!(
        app.active_file()
            .lsp_status_message
            .as_ref()
            .map(|(m, _)| m.as_str()),
        Some("Formatted")
    );

    // Single undo restores original
    app.undo();
    text.clear();
    app.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, original);

    // Redo restores formatted
    app.redo();
    text.clear();
    app.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, formatted);

    // Empty formatting response reports already formatted
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('f'));
    let _ = lsp_rx.try_recv().unwrap();
    app.handle_lsp_formatting_edits(vec![]);
    assert_eq!(
        app.active_file()
            .lsp_status_message
            .as_ref()
            .map(|(m, _)| m.as_str()),
        Some("Already formatted")
    );

    // Stale formatting response after buffer edit is discarded
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('f'));
    let _ = lsp_rx.try_recv().unwrap();
    app.insert(0, "// edit\n");
    app.handle_lsp_formatting_edits(vec![TextEdit::new(
        LspRange::new(LspPosition::new(0, 0), LspPosition::new(5, 0)),
        "stale".to_string(),
    )]);
    text.clear();
    app.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, format!("// edit\n{formatted}"));
    assert_eq!(
        app.active_file()
            .lsp_status_message
            .as_ref()
            .map(|(m, _)| m.as_str()),
        Some("Formatting discarded (buffer changed)")
    );

    // Overlapping edits are rejected safely
    assert!(!app.apply_text_edits(
        &[
            TextEdit::new(
                LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 5)),
                "aaa".to_string(),
            ),
            TextEdit::new(
                LspRange::new(LspPosition::new(0, 3), LspPosition::new(0, 7)),
                "bbb".to_string(),
            ),
        ],
        CursorPlacement::TrackByteOffset,
    ));
    text.clear();
    app.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, format!("// edit\n{formatted}"));
}

#[test]
fn code_actions_empty_while_indexing_shows_indexing_status() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let mut app = App::new(
        "fn main() {}\n",
        80,
        24,
        true,
        None,
        "src/main.rs".to_string(),
        None,
        None,
        ui_rx,
    );
    app.active_file_mut().document_opened = true;
    app.active_file_mut().code_actions = CodeActionUiState::Pending {
        version: app.active_file().document_version,
        resolving: false,
    };
    app.lsp_progress.push(LspProgressItem {
        token: ProgressToken::String("idx".to_string()),
        title: "Indexing".to_string(),
        message: None,
        percentage: Some(50),
    });

    app.handle_lsp_code_actions(vec![]);
    assert!(matches!(
        app.active_file().code_actions,
        CodeActionUiState::Closed
    ));
    assert_eq!(
        app.active_file()
            .lsp_status_message
            .as_ref()
            .map(|(m, _)| m.as_str()),
        Some("No code actions yet (LSP still indexing...)")
    );
}

#[test]
fn completion_resolve_merges_docs_and_caches_result() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let mut app = App::new(
        "fn main() {}\n",
        80,
        24,
        true,
        None,
        "src/main.rs".to_string(),
        None,
        None,
        ui_rx,
    );
    app.active_file_mut().document_opened = true;
    app.to_lsp_tx = Some(lsp_tx);
    app.server_capabilities = Some(ServerCapabilities {
        completion_provider: Some(gen_lsp_types::CompletionOptions {
            resolve_provider: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    });
    app.active_file_mut().completion = CompletionUiState::Open(Box::new(CompletionState {
        all_items: vec![CompletionItem {
            label: "println!".to_string(),
            kind: Some(CompletionItemKind::Function),
            data: Some(serde_json::json!({ "id": 1 })),
            ..Default::default()
        }],
        filtered_indices: vec![0],
        is_incomplete: false,
        selected: 0,
        scroll_offset: 0,
        triggered_by_char: false,
        doc_view: BufferView::default(),
        doc_focused: false,
        doc_keymap: NormalKeyParser::default(),
        pending_resolve_idx: None,
        resolved_indices: HashSet::new(),

        lowercase_filter_keys: Vec::new(),
    }));

    app.request_resolve_selected_completion();
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Request { method, kind, .. } => {
            assert_eq!(method, "completionItem/resolve");
            assert_eq!(kind, LspRequestKind::CompletionResolve);
        }
        _ => panic!("expected completionItem/resolve request"),
    }

    app.handle_lsp_completion_item_resolved(CompletionItem {
        label: "println!".to_string(),
        detail: Some("macro_rules! println".to_string()),
        documentation: Some(Documentation::MarkupContent(gen_lsp_types::MarkupContent {
            kind: gen_lsp_types::MarkupKind::Markdown,
            value: "# Print\nPrints to `stdout`.\n```rust\nprintln!(\"hi\");\n```".to_string(),
        })),
        ..Default::default()
    });

    if let CompletionUiState::Open(ref state) = app.active_file().completion {
        assert!(state.pending_resolve_idx.is_none());
        assert!(state.resolved_indices.contains(&0));
        assert_eq!(
            state.all_items[0].detail.as_deref(),
            Some("macro_rules! println")
        );
        assert!(state.all_items[0].documentation.is_some());
        let text = crate::render::decorations::documentation_to_read_only(
            state.all_items[0].documentation.as_ref().unwrap(),
        );
        assert_eq!(text.text(), "Print\nPrints to stdout.\nprintln!(\"hi\");");
    } else {
        panic!("expected Open completion state");
    }

    // Calling again does not re-request cached item
    app.request_resolve_selected_completion();
    assert!(lsp_rx.try_recv().is_err());
}

#[test]
fn draw_renders_loading_code_actions_and_completion_docs_panes() {
    use ratatui::{Terminal, backend::TestBackend};

    let (_ui_tx, ui_rx) = mpsc::channel();
    let mut app = App::new(
        "fn main() {\n    pr\n}\n",
        100,
        30,
        true,
        None,
        "src/main.rs".to_string(),
        None,
        None,
        ui_rx,
    );
    app.compute_line_starts_with_wrap();
    app.active_file_mut().code_actions = CodeActionUiState::Pending {
        version: app.active_file().document_version,
        resolving: false,
    };

    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal.draw(|f| app.draw(f)).unwrap();
    let buf_text: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(buf_text.contains("Loading code actions..."));
    assert!(buf_text.contains("Press Esc to cancel"));

    // Completion list + docs pane
    app.active_file_mut().code_actions = CodeActionUiState::Closed;
    app.active_document_mut().mode = Mode::Insert;
    app.active_file_mut().completion = CompletionUiState::Open(Box::new(CompletionState {
        all_items: vec![CompletionItem {
            label: "println!".to_string(),
            kind: Some(CompletionItemKind::Function),
            detail: Some("macro_rules!".to_string()),
            documentation: Some(Documentation::String("Writes to stdout.".to_string())),
            ..Default::default()
        }],
        filtered_indices: vec![0],
        is_incomplete: false,
        selected: 0,
        scroll_offset: 0,
        triggered_by_char: false,
        doc_view: BufferView::default(),
        doc_focused: false,
        doc_keymap: NormalKeyParser::default(),
        pending_resolve_idx: None,
        resolved_indices: HashSet::new(),

        lowercase_filter_keys: Vec::new(),
    }));
    terminal.draw(|f| app.draw(f)).unwrap();
    let buf_text: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(buf_text.contains("Completions (1/1)"));
    assert!(buf_text.contains("fn "));
    assert!(buf_text.contains("Docs"));
    assert!(buf_text.contains("Writes to stdout."));
}

#[test]
fn accepting_completion_applies_additional_text_edits_atomically() {
    let source = "use std::fs;\n\nfn main() {\n    read\n}\n";
    let (_ui_tx, ui_rx) = mpsc::channel();
    let mut app = App::new(
        source,
        80,
        24,
        false,
        None,
        "src/main.rs".to_string(),
        None,
        None,
        ui_rx,
    );
    app.compute_line_starts_with_no_wrap();
    let read_start = source.find("    read").unwrap() + 4;
    app.active_view_mut().cursor.index = read_start + 4;
    app.active_document_mut().mode = Mode::Insert;
    app.active_file_mut().completion = CompletionUiState::Open(Box::new(CompletionState {
        all_items: vec![CompletionItem {
            label: "read_to_string".to_string(),
            text_edit: Some(CompletionItemTextEdit::TextEdit(TextEdit::new(
                LspRange::new(LspPosition::new(3, 4), LspPosition::new(3, 8)),
                "read_to_string".to_string(),
            ))),
            additional_text_edits: Some(vec![TextEdit::new(
                LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 0)),
                "use std::io::Read;\n".to_string(),
            )]),
            ..Default::default()
        }],
        filtered_indices: vec![0],
        is_incomplete: false,
        selected: 0,
        scroll_offset: 0,
        triggered_by_char: false,
        doc_view: BufferView::default(),
        doc_focused: false,
        doc_keymap: NormalKeyParser::default(),
        pending_resolve_idx: None,
        resolved_indices: HashSet::new(),

        lowercase_filter_keys: Vec::new(),
    }));

    app.accept_selected_completion();
    let mut text = String::new();
    app.active_buffer().tree().get_text(&mut text);
    assert_eq!(
        text,
        "use std::io::Read;\nuse std::fs;\n\nfn main() {\n    read_to_string\n}\n"
    );

    app.undo();
    text.clear();
    app.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, source);
}

#[test]
fn selecting_cached_completion_clears_stale_pending_resolve() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let mut app = App::new(
        "fn main() {}\n",
        80,
        24,
        true,
        None,
        "src/main.rs".to_string(),
        None,
        None,
        ui_rx,
    );
    app.to_lsp_tx = Some(lsp_tx);
    app.server_capabilities = Some(ServerCapabilities {
        completion_provider: Some(gen_lsp_types::CompletionOptions {
            resolve_provider: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    });
    app.active_file_mut().completion = CompletionUiState::Open(Box::new(CompletionState {
        all_items: vec![
            CompletionItem {
                label: "unresolved".to_string(),
                ..Default::default()
            },
            CompletionItem {
                label: "cached".to_string(),
                detail: Some("already known".to_string()),
                documentation: Some(Documentation::String("docs".to_string())),
                ..Default::default()
            },
        ],
        filtered_indices: vec![0, 1],
        is_incomplete: false,
        selected: 0,
        scroll_offset: 0,
        triggered_by_char: false,
        doc_view: BufferView::default(),
        doc_focused: false,
        doc_keymap: NormalKeyParser::default(),
        pending_resolve_idx: None,
        resolved_indices: HashSet::new(),

        lowercase_filter_keys: Vec::new(),
    }));

    app.request_resolve_selected_completion();
    let _ = lsp_rx.try_recv().unwrap();
    if let CompletionUiState::Open(ref mut state) = app.active_file_mut().completion {
        state.selected = 1;
    }
    app.request_resolve_selected_completion();
    if let CompletionUiState::Open(ref state) = app.active_file().completion {
        assert!(state.pending_resolve_idx.is_none());
        assert!(state.resolved_indices.contains(&1));
    } else {
        panic!("expected Open completion state");
    }
    assert!(app.active_file().completion_resolve_started_at.is_none());
    assert!(matches!(
        lsp_rx.try_recv().unwrap(),
        ToLspMessage::Cancel(LspRequestKind::CompletionResolve)
    ));
}

#[test]
fn handle_resize_on_trailing_newline_does_not_loop_or_pad_empty_lines() {
    let (_tx, rx) = mpsc::channel();
    let mut app = App::new(
        "hello\n",
        20,
        5,
        true,
        None,
        "test.txt".to_string(),
        None,
        None,
        rx,
    );
    app.active_view_mut().cursor.index = app.active_buffer().tree().get_tree_len();
    app.handle_resize(15, 30);
    // "hello\n" has exactly 1 content line + 1 trailing empty line.
    assert_eq!(app.active_viewport().render_lines.len(), 2);
}

#[test]
fn insert_left_from_after_empty_line_does_not_panic() {
    let (_tx, rx) = mpsc::channel();
    let mut app = App::new(
        "\nabc",
        20,
        10,
        false,
        None,
        "test.txt".to_string(),
        None,
        None,
        rx,
    );
    app.compute_line_starts_with_no_wrap();
    app.active_document_mut().mode = Mode::Insert;
    app.active_viewport_mut().row_number = 1;
    app.active_viewport_mut().line_column = 0;
    app.active_view_mut().cursor.index = 1;
    app.handle_key_event(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE))
        .unwrap();
    assert_eq!(app.active_view().cursor.index, 0);
    assert_eq!(app.active_viewport().row_number, 0);
}

#[test]
fn zero_width_diagnostic_on_multibyte_char_snaps_to_char_boundary() {
    let (_tx, rx) = mpsc::channel();
    let mut app = App::new(
        "🦀ok",
        20,
        10,
        false,
        None,
        "test.rs".to_string(),
        None,
        None,
        rx,
    );
    let uri = app.active_file().document_uri.clone().unwrap();
    app.handle_lsp_diagnostics(
        uri,
        None,
        vec![Diagnostic {
            range: LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 0)),
            severity: Some(DiagnosticSeverity::Error),
            message: gen_lsp_types::Message::String("err".to_string()),
            ..Default::default()
        }],
    );
    let ranges = app.visible_diagnostic_ranges(0, app.active_buffer().tree().get_tree_len());
    assert_eq!(ranges.len(), 1);
    assert_eq!(ranges[0].1, 0..4);
    assert!(
        app.active_viewport()
            .window_text
            .is_char_boundary(ranges[0].1.end)
    );
}

#[test]
fn move_down_scrolled_near_eof_does_not_panic() {
    let content: String = (0..25).map(|i| format!("line{i}\n")).collect();
    let (_tx, rx) = mpsc::channel();
    let mut app = App::new(
        &content,
        40,
        10,
        false,
        None,
        "test.txt".to_string(),
        None,
        None,
        rx,
    );
    // Simulate scrolled viewport where remaining render_lines < window_height.
    while app.active_viewport().render_lines.len() < 25 && app.has_more_hard_lines() {
        app.request_more_lines();
    }
    app.active_viewport_mut()
        .top_visible_line
        .pos_into_render_lines = app.active_viewport_mut().render_lines.len() - 5;
    app.active_viewport_mut().row_number = 4;
    app.move_down();
    assert_eq!(app.active_viewport().row_number, 4);
}

#[test]
fn noop_insert_and_delete_do_not_desync_undo_states() {
    let mut app = test_app();
    app.insert(0, "hello");
    assert_eq!(app.active_file().undo_states.len(), 1);
    app.insert(5, "");
    app.delete(5, 3);
    app.delete(0, 0);
    assert_eq!(app.active_file().undo_states.len(), 1);
    app.undo();
    let mut text = String::new();
    app.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, "");
}

#[test]
fn save_file_empty_path_errors_and_exiting_does_not_quit() {
    let (_tx, rx) = mpsc::channel();
    let mut app = App::new("hi", 40, 10, false, None, String::new(), None, None, rx);
    assert!(app.save_file().is_err());

    app.active_document_mut().mode = Mode::Exiting;
    app.handle_key_event(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
        .unwrap();
    assert!(!app.exit);
    assert!(matches!(app.active_document().mode, Mode::Normal));
    assert!(app.active_file().lsp_status_message.is_some());

    app.active_document_mut().mode = Mode::Exiting;
    app.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        .unwrap();
    assert!(matches!(app.active_document().mode, Mode::Normal));
}

#[test]
fn single_segment_wrap_marks_line_independent() {
    let (_tx, rx) = mpsc::channel();
    // 2-column wide char with window_width = 1 produces a single wrapped segment.
    let mut app = App::new(
        "🦀",
        1,
        10,
        true,
        None,
        "test.txt".to_string(),
        None,
        None,
        rx,
    );
    app.compute_line_starts_with_wrap();
    assert_eq!(app.active_viewport().render_lines.len(), 1);
    assert!(matches!(
        app.active_viewport().render_lines[0].line_type,
        LineType::Independent
    ));
}

#[test]
fn stale_lsp_completion_and_failure_events_are_ignored() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let mut app = App::new(
        "fn main() {\n    p\n}\n",
        80,
        24,
        false,
        None,
        "src/main.rs".to_string(),
        None,
        None,
        ui_rx,
    );
    app.compute_line_starts_with_no_wrap();
    app.active_document_mut().mode = Mode::Insert;
    app.active_view_mut().cursor.index = "fn main() {\n    p".len();
    app.active_file_mut().completion = CompletionUiState::Pending {
        triggered_by_char: false,
    };
    app.pending_lsp_requests
        .insert(LspRequestKind::Completion, 10);

    let stale_items = vec![CompletionItem {
        label: "stale".to_string(),
        ..Default::default()
    }];
    app.process_ui_event(UIEvent::Lsp(LspEvent::Completions {
        token: 9,
        items: stale_items,
        is_incomplete: false,
    }))
    .unwrap();
    assert!(matches!(
        app.active_file().completion,
        CompletionUiState::Pending { .. }
    ));

    app.process_ui_event(UIEvent::Lsp(LspEvent::RequestFailed {
        token: 9,
        kind: LspRequestKind::Completion,
        message: "old failure".to_string(),
    }))
    .unwrap();
    assert!(matches!(
        app.active_file().completion,
        CompletionUiState::Pending { .. }
    ));
    assert!(app.active_file().lsp_status_message.is_none());

    let fresh_items = vec![
        CompletionItem {
            label: "print".to_string(),
            ..Default::default()
        },
        CompletionItem {
            label: "panic".to_string(),
            ..Default::default()
        },
    ];
    app.process_ui_event(UIEvent::Lsp(LspEvent::Completions {
        token: 10,
        items: fresh_items,
        is_incomplete: false,
    }))
    .unwrap();
    if let CompletionUiState::Open(ref state) = app.active_file().completion {
        assert_eq!(state.all_items.len(), 2);
        assert_eq!(state.selected, 0);
    } else {
        panic!("expected fresh completion response to be accepted");
    }
}

#[test]
fn completion_refresh_preserves_selection_and_does_not_mix_resolved_items() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let mut app = App::new(
        "fn main() {\n    \n}\n",
        80,
        24,
        false,
        None,
        "src/main.rs".to_string(),
        None,
        None,
        ui_rx,
    );
    app.active_document_mut().mode = Mode::Insert;
    app.active_view_mut().cursor.index = "fn main() {\n    ".len();
    let overloaded_a = CompletionItem {
        label: "new".to_string(),
        kind: Some(CompletionItemKind::Function),
        data: Some(serde_json::json!({"id": "a"})),
        ..Default::default()
    };
    let overloaded_b = CompletionItem {
        label: "new".to_string(),
        kind: Some(CompletionItemKind::Function),
        data: Some(serde_json::json!({"id": "b"})),
        ..Default::default()
    };
    let mut resolved_a = overloaded_a.clone();
    resolved_a.detail = Some("resolved docs".to_string());
    app.active_file_mut().completion = CompletionUiState::Open(Box::new(CompletionState {
        all_items: vec![
            CompletionItem {
                label: "alpha".to_string(),
                ..Default::default()
            },
            resolved_a,
        ],
        filtered_indices: vec![0, 1],
        is_incomplete: true,
        selected: 1,
        scroll_offset: 0,
        triggered_by_char: false,
        doc_view: {
            let mut view = BufferView::default();
            view.cursor.index = 3;
            view.top_line = 2;
            view
        },
        doc_focused: false,
        doc_keymap: NormalKeyParser::default(),
        pending_resolve_idx: None,
        resolved_indices: HashSet::from([1]),

        lowercase_filter_keys: Vec::new(),
    }));
    app.pending_lsp_requests
        .insert(LspRequestKind::Completion, 21);
    app.process_ui_event(UIEvent::Lsp(LspEvent::Completions {
        token: 21,
        items: vec![
            CompletionItem {
                label: "alpha".to_string(),
                ..Default::default()
            },
            overloaded_b,
            overloaded_a,
        ],
        is_incomplete: false,
    }))
    .unwrap();
    if let CompletionUiState::Open(ref state) = app.active_file().completion {
        assert_eq!(state.selected, 2);
        assert_eq!(state.doc_view.cursor.index, 3);
        assert_eq!(state.doc_view.top_line, 2);
        assert!(
            state.all_items[1].detail.is_none(),
            "unresolved item with different data must not inherit another item's docs"
        );
        assert!(!state.resolved_indices.contains(&1));
        assert_eq!(state.all_items[2].detail.as_deref(), Some("resolved docs"));
        assert!(state.resolved_indices.contains(&2));
    } else {
        panic!("expected Open completion state");
    }
}

#[test]
fn horizontal_scrolling_clamps_visible_column_and_handles_short_lines() {
    let (_tx, rx) = mpsc::channel();
    let mut app = App::new(
        "abcdefghijklmnopqrstuvwxyz",
        10,
        10,
        false,
        None,
        "test.txt".to_string(),
        None,
        None,
        rx,
    );
    app.compute_line_starts_with_no_wrap();
    app.active_viewport_mut().line_column = 20;
    app.compute_new_horizontal_start_line();
    assert!(app.active_viewport().column_number <= app.active_view().width.saturating_sub(1));
    assert_eq!(
        app.active_viewport().start_of_line + app.active_viewport().column_number,
        20
    );

    // A stale start_of_line wider than the line must not underflow.
    app.active_viewport_mut().line_column = 0;
    app.active_viewport_mut().start_of_line = 100;
    app.active_viewport_mut().column_number = 0;
    app.compute_index_from_row_and_col();
    assert_eq!(app.active_view().cursor.index, 0);
    assert_eq!(app.active_viewport().line_column, 0);

    let (_tx2, rx2) = mpsc::channel();
    let mut wrap_app = App::new(
        "abcdefghijklmnopqrstuvwxyz",
        5,
        10,
        true,
        None,
        "test.txt".to_string(),
        None,
        None,
        rx2,
    );
    wrap_app.compute_line_starts_with_wrap();
    wrap_app.active_viewport_mut().line_column = 12;
    wrap_app.compute_new_horizontal_start_line();
    assert_eq!(wrap_app.active_viewport().column_number, 4);
}

#[test]
fn syntax_reparse_uses_real_edit_points() {
    let (_tx, rx) = mpsc::channel();
    let (parser, query, styles) = rust_syntax_highlighting_setup().expect("rust parser setup");
    let mut app = App::new(
        "fn main() {\n}\n",
        80,
        24,
        false,
        Some(parser),
        "src/main.rs".to_string(),
        Some(query),
        Some(styles),
        rx,
    );
    app.compute_line_starts_with_no_wrap();
    let insert_at = "fn main() {\n".len();
    app.insert(insert_at, "    let x = 1;\n");
    let tree = app.active_file().syntax_tree.as_ref().unwrap();
    assert!(
        !tree.root_node().has_error(),
        "tree-sitter edit points should keep the tree valid"
    );
}

#[test]
fn grapheme_movement_wide_chars_and_crlf_backspace() {
    let (_tx, rx) = mpsc::channel();
    let mut app = App::new(
        "e\u{301}x",
        20,
        10,
        false,
        None,
        "test.txt".to_string(),
        None,
        None,
        rx,
    );
    app.compute_line_starts_with_no_wrap();
    app.active_document_mut().mode = Mode::Insert;
    app.active_view_mut().cursor.index = 3; // after "e\u{301}", before "x"
    app.compute_position_from_index_due_to_insertion();
    app.move_left();
    assert_eq!(app.active_view().cursor.index, 0);
    assert_eq!(app.active_viewport().line_column, 0);
    app.move_right();
    assert_eq!(app.active_view().cursor.index, 3);
    assert_eq!(app.active_viewport().line_column, 1);

    let (_tx2, rx2) = mpsc::channel();
    let mut wide = App::new(
        "🦀",
        20,
        10,
        false,
        None,
        "test.txt".to_string(),
        None,
        None,
        rx2,
    );
    wide.compute_line_starts_with_no_wrap();
    wide.handle_key_event(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE))
        .unwrap();
    assert_eq!(wide.active_view().cursor.index, 0);
    assert_eq!(wide.active_viewport().line_column, 0);

    let (_tx3, rx3) = mpsc::channel();
    let mut crlf = App::new(
        "a\r\nb",
        20,
        10,
        false,
        None,
        "test.txt".to_string(),
        None,
        None,
        rx3,
    );
    crlf.compute_line_starts_with_no_wrap();
    crlf.active_document_mut().mode = Mode::Insert;
    crlf.active_view_mut().cursor.index = 3; // start of line "b"
    crlf.handle_insert_backspace();
    let mut text = String::new();
    crlf.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, "ab");
    assert_eq!(crlf.active_view().cursor.index, 1);
}

#[test]
fn vim_paste_visual_delete_and_repeat_keys() {
    let (_tx, rx) = mpsc::channel();
    let mut app = App::new(
        "ab",
        20,
        10,
        false,
        None,
        "test.txt".to_string(),
        None,
        None,
        rx,
    );
    app.compute_line_starts_with_no_wrap();
    app.active_document_mut().yank_buffer = "X".to_string();
    app.active_document_mut().yank_is_linewise = false;
    press_key(&mut app, KeyCode::Char('p'));
    let mut text = String::new();
    app.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, "aXb");

    // Visual delete yanks the selection and leaves Normal cursor on a valid grapheme.
    let (_tx2, rx2) = mpsc::channel();
    let mut visual = App::new("ab", 20, 10, false, None, String::new(), None, None, rx2);
    visual.compute_line_starts_with_no_wrap();
    visual.active_view_mut().cursor.index = 1;
    visual.active_view_mut().visual_anchor = Some(1);
    visual.active_document_mut().mode = Mode::Visual;
    press_key(&mut visual, KeyCode::Char('d'));
    let mut text = String::new();
    visual.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, "a");
    assert_eq!(visual.active_document().yank_buffer, "b");
    assert_eq!(visual.active_view().cursor.index, 0);

    // Linewise yy/p inserts a new line after the current line.
    let (_tx3, rx3) = mpsc::channel();
    let mut linewise = App::new(
        "one\ntwo\nthree\n",
        20,
        10,
        false,
        None,
        "test.txt".to_string(),
        None,
        None,
        rx3,
    );
    linewise.compute_line_starts_with_no_wrap();
    press_key(&mut linewise, KeyCode::Char('y'));
    press_key(&mut linewise, KeyCode::Char('y'));
    press_key(&mut linewise, KeyCode::Char('p'));
    let mut text = String::new();
    linewise.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, "one\none\ntwo\nthree\n");

    // dd on the last line removes it and clamps the Normal cursor.
    let (_tx4, rx4) = mpsc::channel();
    let mut last = App::new(
        "a\nb",
        20,
        10,
        false,
        None,
        "test.txt".to_string(),
        None,
        None,
        rx4,
    );
    last.compute_line_starts_with_no_wrap();
    last.active_view_mut().cursor.index = 2;
    last.compute_position_from_index_due_to_insertion();
    press_key(&mut last, KeyCode::Char('d'));
    press_key(&mut last, KeyCode::Char('d'));
    let mut text = String::new();
    last.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, "a");
    assert_eq!(last.active_view().cursor.index, 0);

    // Repeat key events are processed in Insert mode.
    let (_tx5, rx5) = mpsc::channel();
    let mut repeat = App::new(
        "",
        20,
        10,
        false,
        None,
        "test.txt".to_string(),
        None,
        None,
        rx5,
    );
    repeat.compute_line_starts_with_no_wrap();
    repeat.active_document_mut().mode = Mode::Insert;
    let mut evt = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
    evt.kind = event::KeyEventKind::Repeat;
    repeat.handle_key_event(evt).unwrap();
    let mut text = String::new();
    repeat.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, "x");
}

#[test]
fn server_logs_are_capped_close_completion_cancels_and_formatting_detects_indent() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let mut app = App::new(
        "\tfn main() {}\n",
        80,
        24,
        false,
        None,
        "src/main.rs".to_string(),
        None,
        None,
        ui_rx,
    );
    app.compute_line_starts_with_no_wrap();
    app.to_lsp_tx = Some(lsp_tx);
    app.lsp_did_open();
    let _ = lsp_rx.try_recv().unwrap();

    app.active_document_mut().mode = Mode::Insert;
    app.request_completions(CompletionTriggerKind::Invoked, None);
    let _ = lsp_rx.try_recv().unwrap();
    app.close_completion();
    assert!(matches!(
        lsp_rx.try_recv().unwrap(),
        ToLspMessage::Cancel(LspRequestKind::Completion)
    ));

    for i in 0..150 {
        app.push_server_log(ServerLog::new(format!("log {i}"), MessageType::Info));
    }
    assert_eq!(app.server_logs.len(), 100);
    assert_eq!(app.server_logs.back().unwrap().message, "log 149");

    let options = app.detect_formatting_options();
    assert!(!options.insert_spaces);

    let (_t, rx_file) = mpsc::channel();
    let mut unsaved = App::new(
        "  fn main() {}\n",
        80,
        24,
        false,
        None,
        String::new(),
        None,
        None,
        rx_file,
    );
    let space_options = unsaved.detect_formatting_options();
    assert!(space_options.insert_spaces);
    assert_eq!(space_options.tab_size, 2);
    assert_eq!(
        unsaved.save_file().unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn wrap_refresh_caps_render_lines_and_resumes_when_scrolling() {
    let content = "word ".repeat(400);
    let (_tx, rx) = mpsc::channel();
    let mut app = App::new(
        &content,
        8,
        4,
        true,
        None,
        "test.txt".to_string(),
        None,
        None,
        rx,
    );
    app.compute_line_starts_with_wrap();
    let full_render_lines = app.active_viewport().render_lines.len();
    assert!(full_render_lines > 100);

    app.active_view_mut().cursor.index = 0;
    app.active_document_mut().mode = Mode::Insert;
    app.insert(0, "X");
    assert!(
        app.active_viewport().render_lines.len() <= 8,
        "refresh should cap wrap work to the viewport, got {}",
        app.active_viewport().render_lines.len()
    );

    app.active_document_mut().mode = Mode::Normal;
    app.active_view_mut().cursor.index = 0;
    app.active_viewport_mut().row_number = 2;
    app.active_viewport_mut()
        .top_visible_line
        .pos_into_render_lines = 0;
    app.active_viewport_mut()
        .top_visible_line
        .hard_line_info
        .pos_into_render_lines = 0;
    app.compute_index_from_row_and_col();
    for _ in 0..40 {
        app.move_down();
        assert!(
            app.active_viewport().render_lines.len()
                <= app.active_viewport().top_visible_line.pos_into_render_lines
                    + app.active_view().height
                    + 4,
            "render lines should stay roughly viewport-sized while scrolling"
        );
        let mut text = String::new();
        app.active_buffer().tree().get_text(&mut text);
        assert!(text.starts_with('X'));
        assert_eq!(text.len(), content.len() + 1);
    }
    assert!(app.active_view().cursor.index > 20);
}

#[test]
fn highlight_markdown_and_completion_filter_caches_reuse_and_invalidate() {
    let (_tx, rx) = mpsc::channel();
    let (parser, query, styles) = rust_syntax_highlighting_setup().expect("rust parser setup");
    let mut app = App::new(
        "fn main() {\n    let x = 1;\n}\n",
        80,
        24,
        false,
        Some(parser),
        "src/main.rs".to_string(),
        Some(query),
        Some(styles),
        rx,
    );
    app.compute_line_starts_with_no_wrap();
    let lines = app.get_display_content();
    assert!(!lines.is_empty());
    assert_eq!(
        app.active_file().highlight_cache.borrow().generation,
        app.active_file().highlight_generation
    );
    let ranges_ptr = app.active_file().highlight_cache.borrow().ranges.as_ptr();
    let _ = app.get_display_content();
    assert_eq!(
        app.active_file().highlight_cache.borrow().ranges.as_ptr(),
        ranges_ptr,
        "unchanged viewport should reuse cached highlight ranges"
    );

    let generation = app.active_file().highlight_generation;
    app.insert(0, "// comment\n");
    assert_ne!(app.active_file().highlight_generation, generation);
    let _ = app.get_display_content();
    assert_eq!(
        app.active_file().highlight_cache.borrow().generation,
        app.active_file().highlight_generation
    );

    let doc = Documentation::MarkupContent(gen_lsp_types::MarkupContent {
        kind: gen_lsp_types::MarkupKind::Markdown,
        value: "# Title\nBody with `code`.".to_string(),
    });
    use crate::text::TextSource;
    let first = app.formatted_doc_text_cached(&doc);
    let second = app.formatted_doc_text_cached(&doc);
    assert!(std::rc::Rc::ptr_eq(&first, &second));
    assert_eq!(first.text(), "Title\nBody with code.");
    assert_eq!(first.line_count(), 2);

    let other_doc = Documentation::String("other".to_string());
    let third = app.formatted_doc_text_cached(&other_doc);
    assert!(!std::rc::Rc::ptr_eq(&first, &third));

    let items = vec![
        CompletionItem {
            label: "Println".to_string(),
            filter_text: Some("PRINTLN".to_string()),
            ..Default::default()
        },
        CompletionItem {
            label: "panic!".to_string(),
            ..Default::default()
        },
    ];
    let keys = App::completion_filter_keys(&items);
    assert_eq!(keys, vec!["println".to_string(), "panic!".to_string()]);
    assert_eq!(App::filter_completion_items(&items, &keys, "pr"), vec![0]);
    let mut state = CompletionState {
        all_items: items,
        filtered_indices: vec![0, 1],
        lowercase_filter_keys: Vec::new(),
        is_incomplete: false,
        selected: 0,
        scroll_offset: 0,
        triggered_by_char: false,
        doc_view: BufferView::default(),
        doc_focused: false,
        doc_keymap: NormalKeyParser::default(),
        pending_resolve_idx: None,
        resolved_indices: HashSet::new(),
    };
    state.ensure_filter_keys();
    assert_eq!(state.lowercase_filter_keys, keys);
}

#[test]
fn undo_state_history_is_capped_like_piece_tree() {
    let mut app = test_app();
    let edit = ByteEdit {
        start_byte: 0,
        old_end_byte: 0,
        new_end_byte: 1,
        start_position: Point::new(0, 0),
        old_end_position: Point::new(0, 0),
        new_end_position: Point::new(0, 1),
    };
    for _ in 0..crate::piece_tree::MAX_UNDO_HISTORY + 5 {
        let state = app.snapshot(edit);
        app.push_undo_state(state);
    }
    assert_eq!(
        app.active_file().undo_states.len(),
        crate::piece_tree::MAX_UNDO_HISTORY
    );
}

#[test]
fn save_file_reports_write_failure_and_keeps_dirty_flag() {
    let dir = std::env::temp_dir().join(format!(
        "tuixt_missing_parent_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let path = dir.join("nested").join("file.rs");
    let (_tx, rx) = mpsc::channel();
    let mut app = App::new(
        "hello",
        40,
        10,
        false,
        None,
        path.to_string_lossy().to_string(),
        None,
        None,
        rx,
    );
    app.active_buffer_mut().mark_dirty();
    assert!(app.save_file().is_err());
    assert!(app.active_buffer().is_dirty());
}

#[test]
fn insert_right_across_wrapped_lines_reaches_logical_end() {
    let content = "abcdefghij";
    let (_tx, rx) = mpsc::channel();
    let mut app = App::new(
        content,
        4,
        10,
        true,
        None,
        "test.txt".to_string(),
        None,
        None,
        rx,
    );
    app.compute_line_starts_with_wrap();
    app.active_document_mut().mode = Mode::Insert;
    app.active_view_mut().cursor.index = 0;
    app.compute_position_from_index_due_to_insertion();
    for _ in 0..content.len() + 4 {
        press_key(&mut app, KeyCode::Right);
    }
    assert_eq!(app.active_view().cursor.index, content.len());
}

#[test]
fn init_screen_creates_and_opens_files() {
    let dir = std::env::temp_dir().join(format!(
        "tuixt-init-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let new_path = dir.join("new_file.txt");
    let existing_path = dir.join("existing.txt");
    std::fs::write(&existing_path, "existing content\n").unwrap();

    let (_tx, rx) = mpsc::channel();
    let mut app = App::new_init(80, 24, rx);
    assert_eq!(app.screen, Screen::Init);
    assert!(app.documents.is_empty());

    press_key(&mut app, KeyCode::Char('n'));
    for ch in new_path.to_string_lossy().chars() {
        press_key(&mut app, KeyCode::Char(ch));
    }
    press_key(&mut app, KeyCode::Enter);
    assert_eq!(app.screen, Screen::Editor);
    assert_eq!(app.documents.len(), 1);
    assert_eq!(app.active_file().file_path, new_path.to_string_lossy());
    let mut text = String::new();
    app.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, "");

    // Returning to the init screen and opening an existing file works too.
    let (_tx2, rx2) = mpsc::channel();
    let mut app2 = App::new_init(80, 24, rx2);
    press_key(&mut app2, KeyCode::Char('o'));
    for ch in existing_path.to_string_lossy().chars() {
        press_key(&mut app2, KeyCode::Char(ch));
    }
    press_key(&mut app2, KeyCode::Enter);
    assert_eq!(app2.screen, Screen::Editor);
    assert_eq!(app2.documents.len(), 1);
    let mut text2 = String::new();
    app2.active_buffer().tree().get_text(&mut text2);
    assert_eq!(text2, "existing content\n");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn explorer_opens_files_in_tabs_and_tabs_can_switch_and_close() {
    let dir = std::env::temp_dir().join(format!(
        "tuixt-explorer-test-{}-{}",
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
    app.explorer.root = dir.clone();
    app.open_file_explorer();
    assert!(app.explorer.open);
    assert!(app.explorer.rows.iter().any(|r| r.name == "a.txt"));
    assert!(app.explorer.rows.iter().any(|r| r.name == "b.txt"));

    let b_idx = app
        .explorer
        .rows
        .iter()
        .position(|r| r.name == "b.txt")
        .unwrap();
    for _ in 0..b_idx {
        press_key(&mut app, KeyCode::Char('j'));
    }
    press_key(&mut app, KeyCode::Enter);
    assert!(!app.explorer.open);
    assert_eq!(app.documents.len(), 2);
    assert_eq!(app.active_document, 1);
    assert_eq!(app.active_file().file_path, second.to_string_lossy());

    // g t switches to the next tab, wrapping to the first.
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('t'));
    assert_eq!(app.active_document, 0);
    assert_eq!(app.active_file().file_path, first.to_string_lossy());

    // Space e opens the explorer, and Space e again closes it.
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('e'));
    assert!(app.explorer.open);
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('e'));
    assert!(!app.explorer.open);

    // Space c closes the active tab (a.txt); one tab remains.
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('c'));
    assert_eq!(app.documents.len(), 1);
    assert_eq!(app.active_file().file_path, second.to_string_lossy());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn closing_dirty_tab_prompts_and_can_be_cancelled_or_discarded() {
    let dir = std::env::temp_dir().join(format!(
        "tuixt-dirty-tab-test-{}-{}",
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
    app.open_file_in_tab(&second.to_string_lossy(), OpenMode::ExistingOnly)
        .unwrap();
    assert_eq!(app.documents.len(), 2);
    app.active_buffer_mut().mark_dirty();

    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('c'));
    assert!(app.close_tab_confirm);
    press_key(&mut app, KeyCode::Esc);
    assert!(!app.close_tab_confirm);
    assert_eq!(app.documents.len(), 2);

    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('c'));
    press_key(&mut app, KeyCode::Char('n'));
    assert!(!app.close_tab_confirm);
    assert_eq!(app.documents.len(), 1);
    assert_eq!(app.active_file().file_path, first.to_string_lossy());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_screen_space_e_opens_explorer_sidebar_and_can_open_file() {
    let dir = std::env::temp_dir().join(format!(
        "tuixt-init-explorer-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("from_explorer.txt");
    std::fs::write(&file, "explorer content\n").unwrap();

    let (_tx, rx) = mpsc::channel();
    let mut app = App::new_init(80, 24, rx);
    app.explorer.root = dir.clone();
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('e'));
    assert!(app.explorer.open);
    assert_eq!(app.screen, Screen::Init);

    // Esc closes the sidebar and returns to the init screen.
    press_key(&mut app, KeyCode::Esc);
    assert!(!app.explorer.open);
    assert_eq!(app.screen, Screen::Init);

    // Reopen and activate the file to leave the init screen with that file open.
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('e'));
    let file_idx = app
        .explorer
        .rows
        .iter()
        .position(|r| r.name == "from_explorer.txt")
        .unwrap();
    for _ in 0..file_idx {
        press_key(&mut app, KeyCode::Char('j'));
    }
    press_key(&mut app, KeyCode::Enter);
    assert_eq!(app.screen, Screen::Editor);
    assert_eq!(app.documents.len(), 1);
    assert!(!app.explorer.open);
    let mut text = String::new();
    app.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, "explorer content\n");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn goto_definition_and_hover_requests_and_handlers() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let content = "fn foo() {}\nfn main() {\n    foo();\n}\n";
    let mut app = App::new(
        content,
        80,
        24,
        false,
        None,
        "src/main.rs".to_string(),
        None,
        None,
        ui_rx,
    );
    app.compute_line_starts_with_no_wrap();
    app.to_lsp_tx = Some(lsp_tx);
    app.lsp_did_open();
    let _ = lsp_rx.try_recv().unwrap(); // didOpen

    // Put the cursor on `foo` in `foo();`.
    app.active_view_mut().cursor.index = content.find("foo();").unwrap();
    app.compute_position_from_index_due_to_insertion();

    // gd sends textDocument/definition at the cursor.
    press_key(&mut app, KeyCode::Char('g'));
    assert_eq!(
        app.active_document().pending_operator,
        Some(PendingOperator::Goto)
    );
    press_key(&mut app, KeyCode::Char('d'));
    assert_eq!(app.active_document().pending_operator, None);
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Request {
            method,
            params,
            kind,
            ..
        } => {
            assert_eq!(method, "textDocument/definition");
            assert_eq!(kind, LspRequestKind::Definition);
            assert_eq!(params["position"]["line"], 2);
            assert_eq!(params["position"]["character"], 4);
        }
        _ => panic!("expected definition request"),
    }

    // A same-file definition moves the cursor to the target range start.
    let doc_uri = app.active_file().document_uri.clone().unwrap();
    app.handle_lsp_definition(vec![Location::new(
        doc_uri,
        LspRange::new(LspPosition::new(0, 3), LspPosition::new(0, 6)),
    )]);
    assert_eq!(app.active_view().cursor.index, 3);
    assert!(app.active_file().lsp_status_message.is_none());

    // An empty result reports that no definition was found.
    app.handle_lsp_definition(Vec::new());
    assert_eq!(
        app.active_file()
            .lsp_status_message
            .as_ref()
            .map(|(m, _)| m.as_str()),
        Some("No definition found")
    );

    // Shift+K sends textDocument/hover and opens the documentation popup.
    press_key(&mut app, KeyCode::Char('K'));
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Request {
            method,
            params,
            kind,
            ..
        } => {
            assert_eq!(method, "textDocument/hover");
            assert_eq!(kind, LspRequestKind::Hover);
            assert_eq!(params["position"]["line"], 0);
            assert_eq!(params["position"]["character"], 3);
        }
        _ => panic!("expected hover request"),
    }
    app.handle_lsp_hover(Some(Hover::new(
        Contents::MarkupContent(MarkupContent::new(
            MarkupKind::Markdown,
            "```rust\nfn foo()\n```\n\nDocumentation here.".to_string(),
        )),
        None,
    )));
    assert!(app.active_document().hover_popup.is_some());
    assert!(app.active_file().lsp_status_message.is_none());

    // j/k move the read-only popup cursor and Esc closes it.
    press_key(&mut app, KeyCode::Char('j'));
    assert_eq!(
        app.active_document()
            .hover_popup
            .as_ref()
            .map(|p| p.view.cursor.index),
        Some(
            app.active_document()
                .hover_popup
                .as_ref()
                .unwrap()
                .buffer
                .text()
                .line_start(1)
        )
    );
    press_key(&mut app, KeyCode::Char('k'));
    assert_eq!(
        app.active_document()
            .hover_popup
            .as_ref()
            .map(|p| p.view.cursor.index),
        Some(0)
    );
    press_key(&mut app, KeyCode::Esc);
    assert!(app.active_document().hover_popup.is_none());

    // Null hover shows a status message instead of a popup.
    app.handle_lsp_hover(None);
    assert!(app.active_document().hover_popup.is_none());
    assert_eq!(
        app.active_file()
            .lsp_status_message
            .as_ref()
            .map(|(m, _)| m.as_str()),
        Some("No documentation available")
    );

    // Unsupported capabilities prevent requests.
    app.server_capabilities = Some(ServerCapabilities {
        definition_provider: Some(DefinitionProvider::Bool(false)),
        hover_provider: Some(HoverProvider::Bool(false)),
        ..Default::default()
    });
    app.active_file_mut().lsp_status_message = None;
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('d'));
    assert_eq!(
        app.active_file()
            .lsp_status_message
            .as_ref()
            .map(|(m, _)| m.as_str()),
        Some("Definition not supported by server")
    );
    press_key(&mut app, KeyCode::Char('K'));
    assert_eq!(
        app.active_file()
            .lsp_status_message
            .as_ref()
            .map(|(m, _)| m.as_str()),
        Some("Documentation not supported by server")
    );
    assert!(lsp_rx.try_recv().is_err());
}

#[test]
fn goto_definition_opens_other_file_in_tab_and_jumps() {
    let dir = std::env::temp_dir().join(format!(
        "tuixt-definition-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let first = dir.join("a.rs");
    let second = dir.join("b.rs");
    std::fs::write(&first, "fn main() {\n    target();\n}\n").unwrap();
    std::fs::write(&second, "fn other() {}\nfn target() {\n    let x = 1;\n}\n").unwrap();

    let (_ui_tx, ui_rx) = mpsc::channel();
    let mut app = App::new(
        "fn main() {\n    target();\n}\n",
        80,
        24,
        false,
        None,
        first.to_string_lossy().to_string(),
        None,
        None,
        ui_rx,
    );
    app.compute_line_starts_with_no_wrap();
    let second_uri = file_path_to_uri(&second.to_string_lossy()).unwrap();
    app.handle_lsp_definition(vec![Location::new(
        second_uri,
        LspRange::new(LspPosition::new(1, 3), LspPosition::new(1, 9)),
    )]);

    assert_eq!(app.documents.len(), 2);
    assert_eq!(app.active_document, 1);
    assert_eq!(app.active_file().file_path, second.to_string_lossy());
    let mut text = String::new();
    app.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, "fn other() {}\nfn target() {\n    let x = 1;\n}\n");
    // Line 1, character 3 is the `target` identifier in b.rs.
    assert_eq!(app.active_view().cursor.index, text.find("target").unwrap());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hover_documentation_supports_neovim_style_navigation_and_yank() {
    let mut app = test_app();
    let markdown = "first line with words\nsecond line\nthird line";
    app.handle_lsp_hover(Some(Hover::new(
        Contents::MarkupContent(MarkupContent::new(
            MarkupKind::Markdown,
            markdown.to_string(),
        )),
        None,
    )));
    assert!(app.active_document().hover_popup.is_some());
    // h/l and counts.
    press_key(&mut app, KeyCode::Char('3'));
    press_key(&mut app, KeyCode::Char('l'));
    assert_eq!(
        app.active_document()
            .hover_popup
            .as_ref()
            .unwrap()
            .view
            .cursor
            .index,
        3
    );
    // w moves by word.
    press_key(&mut app, KeyCode::Char('w'));
    assert_eq!(
        app.active_document()
            .hover_popup
            .as_ref()
            .unwrap()
            .view
            .cursor
            .index,
        "first ".len()
    );
    // G jumps to the last line, gg back to the first.
    press_key(&mut app, KeyCode::Char('G'));
    let last_line_start = {
        let pane = app.active_document().hover_popup.as_ref().unwrap();
        crate::text::TextSource::line_start(pane.buffer.text(), 2)
    };
    assert_eq!(
        app.active_document()
            .hover_popup
            .as_ref()
            .unwrap()
            .view
            .cursor
            .index,
        last_line_start
    );
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('g'));
    assert_eq!(
        app.active_document()
            .hover_popup
            .as_ref()
            .unwrap()
            .view
            .cursor
            .index,
        0
    );
    // Visual selection yank feeds the shared yank buffer.
    press_key(&mut app, KeyCode::Char('v'));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('y'));
    assert_eq!(app.active_document().yank_buffer, "fir");
    assert!(!app.active_document().yank_is_linewise);
    assert!(app.active_document().hover_popup.is_some());
}

#[test]
fn gutter_expands_for_large_line_numbers_without_truncating() {
    assert_eq!(App::gutter_width_for_line_count(999), 5);
    assert_eq!(App::gutter_width_for_line_count(1_000), 6);
    assert_eq!(App::gutter_width_for_line_count(9_999), 6);
    assert_eq!(App::gutter_width_for_line_count(10_000), 7);

    let mut content = String::new();
    for line in 1..=10_005 {
        use std::fmt::Write as _;
        let _ = writeln!(content, "line {line}");
    }
    let (_tx, rx) = mpsc::channel();
    let mut app = App::new(
        &content,
        80,
        24,
        false,
        None,
        "big.txt".to_string(),
        None,
        None,
        rx,
    );
    app.compute_line_starts_with_no_wrap();

    assert_eq!(app.editor_gutter_width(), 7);
    assert_eq!(app.active_view().width, 85 - 7);

    press_key(&mut app, KeyCode::Char('G'));
    let gutter: Vec<String> = app
        .get_line_numbers_gutter()
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect()
        })
        .collect();
    assert!(
        gutter
            .iter()
            .any(|line| line.trim_start().starts_with("10000")),
        "large line numbers should be rendered in full: {gutter:?}"
    );
}

#[test]
fn opening_large_file_keeps_layout_highlighting_and_line_jumps_consistent() {
    let dir = std::env::temp_dir().join(format!(
        "tuixt-open-large-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("big.rs");
    let mut content = String::new();
    for line in 1..=1200 {
        use std::fmt::Write as _;
        if line <= 19 {
            // Long opening lines cross the gutter-width threshold and wrap,
            // exercising the resize path when opening from the start screen.
            let _ = writeln!(content, "// {}", "x".repeat(300));
        } else if line % 10 == 0 {
            let _ = writeln!(
                content,
                "fn function_{line}() {{ let value_{line} = {line}; }}"
            );
        } else {
            let _ = writeln!(content, "// comment line {line}");
        }
    }
    std::fs::write(&path, &content).unwrap();

    let (_tx, rx) = mpsc::channel();
    let mut app = App::new_init(100, 24, rx);
    app.open_file_in_tab(&path.to_string_lossy(), OpenMode::ExistingOnly)
        .unwrap();

    // Recomputing line starts must be idempotent; the gutter resize performed
    // while opening must not leave a duplicated wrapped layout behind.
    let render_lines = app.active_viewport().render_lines.len();
    app.refresh_content_for_current_visible_window();
    assert_eq!(app.active_viewport().render_lines.len(), render_lines);

    for _ in 0..1000 {
        press_key(&mut app, KeyCode::Char('j'));
    }

    let top_line = app
        .active_viewport()
        .top_visible_line
        .hard_line_info
        .hard_line_no;
    let mut expected_line = String::new();
    app.active_buffer()
        .tree()
        .get_line_text(top_line, &mut expected_line);
    let expected_line = expected_line.trim_end_matches(['\r', '\n']);
    let displayed = app.get_display_content();
    let first_line: String = displayed[0]
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert_eq!(first_line, expected_line);
    assert!(
        displayed[0]
            .spans
            .iter()
            .any(|span| span.style.fg.is_some()),
        "visible lines after a long scroll should keep syntax highlighting"
    );

    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('g'));
    assert_eq!(app.active_view().cursor.index, 0);
    assert_eq!(
        app.active_viewport()
            .top_visible_line
            .hard_line_info
            .hard_line_no,
        0
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_screen_space_e_accepts_shifted_or_repeated_key_events() {
    let (_tx, rx) = mpsc::channel();
    let mut app = App::new_init(80, 24, rx);
    app.explorer.root = std::env::temp_dir();

    app.handle_key_event(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::SHIFT))
        .unwrap();
    app.handle_key_event(KeyEvent::new(KeyCode::Char('E'), KeyModifiers::SHIFT))
        .unwrap();
    assert!(app.explorer.open);
    assert_eq!(app.screen, Screen::Init);

    app.handle_key_event(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::SHIFT))
        .unwrap();
    app.handle_key_event(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE))
        .unwrap();
    assert!(!app.explorer.open);
}

#[test]
fn normal_mode_o_opens_line_below_and_enters_insert() {
    let mut app = make_test_app("fn main() {");
    app.active_view_mut().cursor.index = 0;
    app.compute_position_from_index_due_to_insertion();

    press_key(&mut app, KeyCode::Char('o'));

    let mut text = String::new();
    app.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, "fn main() {\n    ");
    assert_eq!(app.active_view().cursor.index, text.len());
    assert!(matches!(app.active_document().mode, Mode::Insert));

    press_key(&mut app, KeyCode::Char('x'));
    text.clear();
    app.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, "fn main() {\n    x");
}

#[test]
fn normal_mode_o_preserves_crlf_line_endings() {
    let mut app = make_test_app("one\r\ntwo");
    app.active_view_mut().cursor.index = 0;
    app.compute_position_from_index_due_to_insertion();

    press_key(&mut app, KeyCode::Char('o'));
    press_key(&mut app, KeyCode::Char('x'));

    let mut text = String::new();
    app.active_buffer().tree().get_text(&mut text);
    assert_eq!(text, "one\r\nx\r\ntwo");
    assert!(matches!(app.active_document().mode, Mode::Insert));
}

#[test]
fn visual_mode_o_swaps_selection_ends() {
    let mut app = make_test_app("hello");
    app.active_view_mut().cursor.index = 0;
    app.compute_position_from_index_due_to_insertion();
    press_key(&mut app, KeyCode::Char('v'));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('l'));
    assert_eq!(app.active_view().cursor.index, 2);
    assert_eq!(app.active_view().visual_anchor, Some(0));

    press_key(&mut app, KeyCode::Char('o'));
    assert_eq!(app.active_view().cursor.index, 0);
    assert_eq!(app.active_view().visual_anchor, Some(2));
    assert_eq!(app.visual_selection_range(), Some(0..3));
    assert!(matches!(app.active_document().mode, Mode::Visual));

    // Moving right from the new active end shrinks the selection from the
    // left, just like in Neovim.
    press_key(&mut app, KeyCode::Char('l'));
    assert_eq!(app.active_view().cursor.index, 1);
    assert_eq!(app.active_view().visual_anchor, Some(2));
    assert_eq!(app.visual_selection_range(), Some(1..3));
}
