use std::sync::mpsc;

use gen_lsp_types::TextEdit;

use super::*;

fn test_app() -> App {
    let (_tx, rx) = mpsc::channel();
    App::new("", 80, 24, false, None, "main.rs".to_string(), None, None, rx)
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
    let app = App::new(content, 80, 24, false, None, "main.rs".to_string(), None, None, rx);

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
    assert!(app.document_opened);

    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Notification(n) => assert_eq!(n.method, "textDocument/didOpen"),
        _ => panic!("expected didOpen notification"),
    }

    // Move cursor to end of "pri" (line 1, col 7 -> byte offset 19)
    app.index = 19;
    app.mode = Mode::Insert;
    app.request_completions(CompletionTriggerKind::Invoked, None);
    assert!(matches!(
        app.completion,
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

    app.completion = CompletionUiState::Open(CompletionState {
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
        doc_scroll: 0,
        pending_resolve_idx: None,
        resolved_indices: HashSet::new(),
    });
    app.accept_selected_completion();
    assert!(matches!(app.completion, CompletionUiState::Closed));

    let mut text = String::new();
    app.piece_tree.get_text(&mut text);
    assert_eq!(text, "fn main() {\n    println!\n}\n");

    // Expect two incremental didChange notifications (delete "pri", insert "println!")
    for _ in 0..2 {
        match lsp_rx.try_recv().unwrap() {
            ToLspMessage::Notification(n) => assert_eq!(n.method, "textDocument/didChange"),
            _ => panic!("expected didChange notification"),
        }
    }

    app.lsp_did_close();
    assert!(!app.document_opened);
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

    app.mode = Mode::Insert;
    app.index = 16; // after 4 spaces on line 1

    // 1. Typing 'p' while Closed -> fires Invoked completion and enters Pending
    app.insert(app.index, "p");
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
        app.completion,
        CompletionUiState::Pending { .. }
    ));

    // 2. Server responds with is_incomplete: false -> Open
    app.completion = CompletionUiState::Open(CompletionState {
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
        doc_scroll: 0,
        pending_resolve_idx: None,
        resolved_indices: HashSet::new(),
    });

    // 3. Typing 'r' while Open with is_incomplete: false -> filters locally, NO new request
    app.insert(app.index, "r");
    app.update_completion_after_char('r', "r");
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Notification(n) => assert_eq!(n.method, "textDocument/didChange"),
        _ => panic!("expected didChange"),
    }
    assert!(lsp_rx.try_recv().is_err(), "should not re-request when is_incomplete is false");
    if let CompletionUiState::Open(ref state) = app.completion {
        assert_eq!(state.filtered_indices, vec![0, 1]); // println!, print! (panic! filtered out)
    } else {
        panic!("expected Open completion state");
    }

    // 4. With is_incomplete: true -> typing 'i' fires TriggerForIncompleteCompletions (3)
    if let CompletionUiState::Open(ref mut state) = app.completion {
        state.is_incomplete = true;
    }
    app.insert(app.index, "i");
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
    app.index = 14; // end of "    let x = 1;"
    app.compute_position_from_index_due_to_insertion();
    app.handle_insert_enter();

    let mut text = String::new();
    app.piece_tree.get_sub_text(&mut text, 0, app.piece_tree.get_tree_len());
    assert_eq!(text, "    let x = 1;\n    ");
    assert_eq!(app.index, "    let x = 1;\n    ".len());

    // Smart Enter between { and }
    let mut app2 = make_test_app("    fn foo() {}");
    app2.index = "    fn foo() {".len();
    app2.compute_position_from_index_due_to_insertion();
    app2.handle_insert_enter();

    let mut text2 = String::new();
    app2.piece_tree.get_sub_text(&mut text2, 0, app2.piece_tree.get_tree_len());
    assert_eq!(text2, "    fn foo() {\n        \n    }");
    assert_eq!(app2.index, "    fn foo() {\n        ".len());
}

#[test]
fn autopairs_overtype_and_pair_backspace() {
    let mut app = make_test_app("");

    // '(' inserts '()' and places cursor between them
    app.handle_insert_char('(');
    let mut text = String::new();
    app.piece_tree.get_sub_text(&mut text, 0, app.piece_tree.get_tree_len());
    assert_eq!(text, "()");
    assert_eq!(app.index, 1);

    // Overtyping ')' moves cursor past ')' without duplicating it
    app.handle_insert_char(')');
    text.clear();
    app.piece_tree.get_sub_text(&mut text, 0, app.piece_tree.get_tree_len());
    assert_eq!(text, "()");
    assert_eq!(app.index, 2);

    // Pair-aware backspace deletes both '[' and ']'
    app.handle_insert_char('[');
    assert_eq!(app.index, 3);
    app.handle_insert_backspace();
    text.clear();
    app.piece_tree.get_sub_text(&mut text, 0, app.piece_tree.get_tree_len());
    assert_eq!(text, "()");
    assert_eq!(app.index, 2);
}

#[test]
fn tab_backtab_soft_backspace_and_open_lines() {
    let mut app = make_test_app("let x = 1;");

    // Tab at col 0 inserts 4 spaces
    app.handle_insert_tab();
    let mut text = String::new();
    app.piece_tree.get_sub_text(&mut text, 0, app.piece_tree.get_tree_len());
    assert_eq!(text, "    let x = 1;");
    assert_eq!(app.index, 4);

    // Soft-tab backspace deletes 4 spaces at once
    app.handle_insert_backspace();
    text.clear();
    app.piece_tree.get_sub_text(&mut text, 0, app.piece_tree.get_tree_len());
    assert_eq!(text, "let x = 1;");
    assert_eq!(app.index, 0);

    // Tab then BackTab dedents line while keeping cursor on same text
    app.handle_insert_tab();
    app.handle_insert_char('a');
    app.handle_insert_backtab();
    text.clear();
    app.piece_tree.get_sub_text(&mut text, 0, app.piece_tree.get_tree_len());
    assert_eq!(text, "alet x = 1;");
    assert_eq!(app.index, 1);

    // Normal-mode 'o' opens indented line below
    let mut app2 = make_test_app("fn main() {");
    app2.open_line_below();
    let mut text2 = String::new();
    app2.piece_tree.get_sub_text(&mut text2, 0, app2.piece_tree.get_tree_len());
    assert_eq!(text2, "fn main() {\n    ");
    assert!(matches!(app2.mode, Mode::Insert));

    // Visual-mode surround wraps selection in matching delimiters
    let mut app3 = make_test_app("hello");
    app3.start_of_visual_highlight = 0;
    app3.index = 4; // inclusive visual range covers "hello"
    app3.mode = Mode::Visual;
    app3.surround_visual_selection('(', ')');
    let mut text3 = String::new();
    app3.piece_tree.get_sub_text(&mut text3, 0, app3.piece_tree.get_tree_len());
    assert_eq!(text3, "(hello)");
    assert!(matches!(app3.mode, Mode::Normal));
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
    let doc_uri = app.document_uri.clone().unwrap();
    let other_uri = file_path_to_uri("/tmp/other.rs").unwrap();

    // Diagnostics for a different file are ignored
    app.handle_lsp_diagnostics(
        other_uri,
        None,
        vec![make_diag(0, 0, 2, DiagnosticSeverity::Error, "wrong file")],
    );
    assert!(app.diagnostics.is_empty());

    // Stale version diagnostics are ignored
    app.document_version = 3;
    app.handle_lsp_diagnostics(
        doc_uri.clone(),
        Some(2),
        vec![make_diag(0, 0, 2, DiagnosticSeverity::Error, "stale")],
    );
    assert!(app.diagnostics.is_empty());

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
    app.index = "fn main() {\n    let x = ".len();
    assert_eq!(
        app.diagnostic_at_cursor_or_line().map(App::diagnostic_message_text),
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
    let doc_uri = app.document_uri.clone().unwrap();
    app.handle_lsp_diagnostics(
        doc_uri,
        None,
        vec![
            make_diag(1, 12, 13, DiagnosticSeverity::Error, "err 1"),
            make_diag(2, 12, 13, DiagnosticSeverity::Warning, "warn 2"),
        ],
    );

    // Jump forward (]d) from start -> err 1 -> warn 2 -> wraps to err 1
    app.jump_to_diagnostic(true);
    let err1_off = app.lsp_position_to_byte_offset(LspPosition::new(1, 12));
    let warn2_off = app.lsp_position_to_byte_offset(LspPosition::new(2, 12));
    assert_eq!(app.index, err1_off);

    app.jump_to_diagnostic(true);
    assert_eq!(app.index, warn2_off);

    app.jump_to_diagnostic(true);
    assert_eq!(app.index, err1_off);

    // Jump backward ([d) wraps to warn 2
    app.jump_to_diagnostic(false);
    assert_eq!(app.index, warn2_off);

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
    let doc_uri = app.document_uri.clone().unwrap();
    app.handle_lsp_diagnostics(
        doc_uri,
        None,
        vec![make_diag(1, 12, 13, DiagnosticSeverity::Error, "missing expr")],
    );
    app.index = "fn main() {\n    let x = ".len();
    app.compute_position_from_index_due_to_insertion();

    // Unrelated key after <Space> cancels cleanly
    press_key(&mut app, KeyCode::Char(' '));
    assert_eq!(app.pending_operator, Some(PendingOperator::Leader));
    press_key(&mut app, KeyCode::Char('x'));
    assert_eq!(app.pending_operator, None);
    assert!(lsp_rx.try_recv().is_err());

    // <Space>la sends textDocument/codeAction with the diagnostic on line 1
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    assert_eq!(app.pending_operator, Some(PendingOperator::LeaderLsp));
    press_key(&mut app, KeyCode::Char('a'));
    assert_eq!(app.pending_operator, None);
    assert!(matches!(app.code_actions, CodeActionUiState::Pending { .. }));
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Request {
            method,
            params,
            kind,
        } => {
            assert_eq!(method, "textDocument/codeAction");
            assert_eq!(kind, LspRequestKind::CodeAction);
            assert_eq!(params["range"]["start"]["line"], 1);
            assert_eq!(params["context"]["diagnostics"].as_array().unwrap().len(), 1);
            assert_eq!(params["context"]["triggerKind"], 1);
        }
        _ => panic!("expected codeAction request"),
    }

    // Esc while Pending closes popup and sends Cancel
    press_key(&mut app, KeyCode::Esc);
    assert!(matches!(app.code_actions, CodeActionUiState::Closed));
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Cancel(LspRequestKind::CodeAction) => {}
        _ => panic!("expected Cancel(CodeAction)"),
    }

    // <Space>lf sends textDocument/formatting
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('f'));
    assert_eq!(app.formatting_pending_version, Some(app.document_version));
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Request {
            method,
            params,
            kind,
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
    app.code_actions = CodeActionUiState::Closed;
    app.formatting_pending_version = None;
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('a'));
    assert!(matches!(app.code_actions, CodeActionUiState::Closed));
    assert!(lsp_rx.try_recv().is_err());

    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('f'));
    assert_eq!(app.formatting_pending_version, None);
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
    let doc_uri = app.document_uri.clone().unwrap();

    // Empty response closes popup with status message
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('a'));
    let _ = lsp_rx.try_recv().unwrap();
    app.handle_lsp_code_actions(vec![]);
    assert!(matches!(app.code_actions, CodeActionUiState::Closed));
    assert_eq!(
        app.lsp_status_message.as_ref().map(|(m, _)| m.as_str()),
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
            disabled: Some(gen_lsp_types::CodeActionDisabled::new("not applicable".to_string())),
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

    if let CodeActionUiState::Open(ref state) = app.code_actions {
        assert_eq!(state.selected, 1);
    } else {
        panic!("expected Open code action popup");
    }

    // Navigate down -> 2 (command), up -> 1 (edit), Enter -> applies both edits atomically
    press_key(&mut app, KeyCode::Char('j'));
    if let CodeActionUiState::Open(ref state) = app.code_actions {
        assert_eq!(state.selected, 2);
    }
    press_key(&mut app, KeyCode::Char('k'));
    press_key(&mut app, KeyCode::Enter);
    assert!(matches!(app.code_actions, CodeActionUiState::Closed));

    let mut text = String::new();
    app.piece_tree.get_text(&mut text);
    assert_eq!(text, "use std::fmt;\nfn main() {\n    let _x = 1;\n}\n");

    // Single undo reverts BOTH edits from the code action
    app.undo();
    text.clear();
    app.piece_tree.get_text(&mut text);
    assert_eq!(text, "fn main() {\n    let x = 1;\n}\n");
    let _ = lsp_rx.try_recv().unwrap(); // didChange from apply
    let _ = lsp_rx.try_recv().unwrap(); // didChange from undo

    // Command action sends workspace/executeCommand
    app.code_actions = CodeActionUiState::Open(CodeActionState {
        actions: vec![CodeActionResponse::Command(Command::new(
            "Run test".to_string(),
            None,
            "rust-analyzer.runSingle".to_string(),
            Some(vec![serde_json::json!({ "target": "main" })]),
        ))],
        selected: 0,
        scroll_offset: 0,
        version: app.document_version,
    });
    press_key(&mut app, KeyCode::Enter);
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Request {
            method,
            params,
            kind,
        } => {
            assert_eq!(method, "workspace/executeCommand");
            assert_eq!(kind, LspRequestKind::ExecuteCommand);
            assert_eq!(params["command"], "rust-analyzer.runSingle");
        }
        _ => panic!("expected executeCommand request"),
    }

    // Unresolved action sends codeAction/resolve and applies resolved edit
    app.code_actions = CodeActionUiState::Open(CodeActionState {
        actions: vec![CodeActionResponse::CodeAction(CodeAction {
            title: "Lazy action".to_string(),
            data: Some(serde_json::json!({ "id": 7 })),
            ..Default::default()
        })],
        selected: 0,
        scroll_offset: 0,
        version: app.document_version,
    });
    press_key(&mut app, KeyCode::Enter);
    assert!(matches!(app.code_actions, CodeActionUiState::Pending { .. }));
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
    app.piece_tree.get_text(&mut text);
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
    app.mode = Mode::Visual;
    app.start_of_visual_highlight = "fn main() {\n    let x = ".len();
    app.index = "fn main() {\n    let x = 1 + ".len();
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
    app.piece_tree.get_text(&mut text);
    assert_eq!(text, formatted);
    assert_eq!(
        app.lsp_status_message.as_ref().map(|(m, _)| m.as_str()),
        Some("Formatted")
    );

    // Single undo restores original
    app.undo();
    text.clear();
    app.piece_tree.get_text(&mut text);
    assert_eq!(text, original);

    // Redo restores formatted
    app.redo();
    text.clear();
    app.piece_tree.get_text(&mut text);
    assert_eq!(text, formatted);

    // Empty formatting response reports already formatted
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('f'));
    let _ = lsp_rx.try_recv().unwrap();
    app.handle_lsp_formatting_edits(vec![]);
    assert_eq!(
        app.lsp_status_message.as_ref().map(|(m, _)| m.as_str()),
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
    app.piece_tree.get_text(&mut text);
    assert_eq!(text, format!("// edit\n{formatted}"));
    assert_eq!(
        app.lsp_status_message.as_ref().map(|(m, _)| m.as_str()),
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
        false,
    ));
    text.clear();
    app.piece_tree.get_text(&mut text);
    assert_eq!(text, format!("// edit\n{formatted}"));
}

#[test]
fn code_actions_empty_while_indexing_shows_indexing_status() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let mut app = App::new("fn main() {}\n", 80, 24, true, None, "src/main.rs".to_string(), None, None, ui_rx);
    app.document_opened = true;
    app.code_actions = CodeActionUiState::Pending {
        version: app.document_version,
        resolving: false,
    };
    app.lsp_progress.push(LspProgressItem {
        token: ProgressToken::String("idx".to_string()),
        title: "Indexing".to_string(),
        message: None,
        percentage: Some(50),
    });

    app.handle_lsp_code_actions(vec![]);
    assert!(matches!(app.code_actions, CodeActionUiState::Closed));
    assert_eq!(
        app.lsp_status_message.as_ref().map(|(m, _)| m.as_str()),
        Some("No code actions yet (LSP still indexing...)")
    );
}

#[test]
fn completion_resolve_merges_docs_and_caches_result() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let mut app = App::new("fn main() {}\n", 80, 24, true, None, "src/main.rs".to_string(), None, None, ui_rx);
    app.document_opened = true;
    app.to_lsp_tx = Some(lsp_tx);
    app.server_capabilities = Some(ServerCapabilities {
        completion_provider: Some(gen_lsp_types::CompletionOptions {
            resolve_provider: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    });
    app.completion = CompletionUiState::Open(CompletionState {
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
        doc_scroll: 0,
        pending_resolve_idx: None,
        resolved_indices: HashSet::new(),
    });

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

    if let CompletionUiState::Open(ref state) = app.completion {
        assert!(state.pending_resolve_idx.is_none());
        assert!(state.resolved_indices.contains(&0));
        assert_eq!(state.all_items[0].detail.as_deref(), Some("macro_rules! println"));
        assert!(state.all_items[0].documentation.is_some());
        let lines = App::format_doc_lines(state.all_items[0].documentation.as_ref().unwrap());
        let rendered: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        assert_eq!(rendered, vec!["Print", "Prints to stdout.", "println!(\"hi\");"]);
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
    let mut app = App::new("fn main() {\n    pr\n}\n", 100, 30, true, None, "src/main.rs".to_string(), None, None, ui_rx);
    app.compute_line_starts_with_wrap();
    app.code_actions = CodeActionUiState::Pending {
        version: app.document_version,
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
    app.code_actions = CodeActionUiState::Closed;
    app.mode = Mode::Insert;
    app.completion = CompletionUiState::Open(CompletionState {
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
        doc_scroll: 0,
        pending_resolve_idx: None,
        resolved_indices: HashSet::new(),
    });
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
    app.index = read_start + 4;
    app.mode = Mode::Insert;
    app.completion = CompletionUiState::Open(CompletionState {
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
        doc_scroll: 0,
        pending_resolve_idx: None,
        resolved_indices: HashSet::new(),
    });

    app.accept_selected_completion();
    let mut text = String::new();
    app.piece_tree.get_text(&mut text);
    assert_eq!(
        text,
        "use std::io::Read;\nuse std::fs;\n\nfn main() {\n    read_to_string\n}\n"
    );

    app.undo();
    text.clear();
    app.piece_tree.get_text(&mut text);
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
    app.completion = CompletionUiState::Open(CompletionState {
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
        doc_scroll: 0,
        pending_resolve_idx: None,
        resolved_indices: HashSet::new(),
    });

    app.request_resolve_selected_completion();
    let _ = lsp_rx.try_recv().unwrap();
    if let CompletionUiState::Open(ref mut state) = app.completion {
        state.selected = 1;
    }
    app.request_resolve_selected_completion();
    if let CompletionUiState::Open(ref state) = app.completion {
        assert!(state.pending_resolve_idx.is_none());
        assert!(state.resolved_indices.contains(&1));
    } else {
        panic!("expected Open completion state");
    }
    assert!(app.completion_resolve_started_at.is_none());
    assert!(matches!(
        lsp_rx.try_recv().unwrap(),
        ToLspMessage::Cancel(LspRequestKind::CompletionResolve)
    ));
}
