use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
};

use gen_lsp_types::{
    CodeAction, CodeActionProvider, CodeActionResponse, Command, CompletionItem,
    CompletionItemKind, CompletionItemTextEdit, CompletionTriggerKind, Contents,
    DefinitionProvider, Diagnostic, DiagnosticSeverity, DocumentFormattingProvider, Documentation,
    Hover, HoverProvider, Location, MarkupContent, MarkupKind, Message, Position as LspPosition,
    ProgressToken, Range as LspRange, ServerCapabilities, TextDocumentSync, TextDocumentSyncKind,
    TextEdit, WorkspaceEdit,
};

use super::completion::CompletionSession;
use super::document::file_path_to_uri;
use super::input::PendingOperator;
use super::*;
use crate::{
    fs::MemoryFs,
    lsp::{LspProgressKind, ToLspMessage},
    view::{CursorMode, LineType},
};

fn test_app() -> App {
    let (_tx, rx) = mpsc::channel();
    App::with_viewport("", 80, 24, false, "main.rs".to_string(), rx)
}

#[test]
fn lsp_progress_lifecycle_updates_and_clears() {
    let mut app = test_app();
    let token = ProgressToken::String("rustAnalyzer/Indexing".to_string());

    app.lsp.update_progress(
        token.clone(),
        LspProgressKind::Begin {
            title: "Indexing".to_string(),
            message: Some("0/10".to_string()),
            percentage: Some(0),
        },
    );
    assert_eq!(app.lsp.progress_items().len(), 1);
    assert_eq!(
        App::format_progress_item(&app.lsp.progress_items()[0]),
        "Indexing 0%: 0/10"
    );

    app.lsp.update_progress(
        token.clone(),
        LspProgressKind::Report {
            message: None,
            percentage: Some(50),
        },
    );
    assert_eq!(
        App::format_progress_item(&app.lsp.progress_items()[0]),
        "Indexing 50%: 0/10"
    );

    app.lsp.update_progress(
        token,
        LspProgressKind::End {
            message: Some("Done".to_string()),
        },
    );
    assert!(app.lsp.is_progress_empty());
}

#[test]
fn utf16_position_roundtrip() {
    let (_tx, rx) = mpsc::channel();
    let content = "let a = 1;\nlet s = \"🦀\";\nlet b = 2;";
    let app = App::with_viewport(content, 80, 24, false, "main.rs".to_string(), rx);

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
    assert_eq!(Language::from_path("cmd/main.go"), Some(Language::Go));
    assert_eq!(Language::from_path("notes.txt"), None);
    assert_eq!(App::language_label("src/main.cxx"), "C++");
    assert_eq!(App::language_label("src/main.hh"), "C++");
    assert_eq!(App::language_label("src/main.hxx"), "C++");
    assert_eq!(App::language_label("cmd/main.go"), "GO");
}

#[test]
fn lsp_document_lifecycle_and_completion_insertion() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let mut app = App::with_viewport(
        "fn main() {\n    pri\n}\n",
        80,
        24,
        false,
        "src/main.rs".to_string(),
        ui_rx,
    );
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.lsp.attach_channel_for_test(lsp_tx);
    app.lsp_did_open();
    assert!(app.active_document().lsp.is_open());

    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Notification(n) => assert_eq!(n.method, "textDocument/didOpen"),
        _ => panic!("expected didOpen notification"),
    }

    // Move cursor to end of "pri" (line 1, col 7 -> byte offset 19)
    app.active_viewport_mut().set_cursor_index(19);
    app.active_document_mut().mode = Mode::Insert;
    app.request_completions(CompletionTriggerKind::Invoked, None);
    assert!(app.active_document().completion.is_pending());
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Request { method, kind, .. } => {
            assert_eq!(method, "textDocument/completion");
            assert_eq!(kind, LspRequestKind::Completion);
        }
        _ => panic!("expected completion request"),
    }

    app.active_document_mut().completion.open_for_test(vec![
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
    ]);
    app.accept_selected_completion();
    assert!(!app.active_document().completion.is_active());

    let mut text = String::new();
    app.active_document().tree().get_text(&mut text);
    assert_eq!(text, "fn main() {\n    println!\n}\n");

    // The replacement is applied as one atomic edit with a single didChange.
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Notification(n) => assert_eq!(n.method, "textDocument/didChange"),
        _ => panic!("expected didChange notification"),
    }

    app.lsp_did_close();
    assert!(!app.active_document().lsp.is_open());
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Notification(n) => assert_eq!(n.method, "textDocument/didClose"),
        _ => panic!("expected didClose notification"),
    }
}

#[test]
fn completion_state_machine_filters_locally_and_handles_incomplete() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let mut app = App::with_viewport(
        "fn main() {\n    \n}\n",
        80,
        24,
        false,
        "src/main.rs".to_string(),
        ui_rx,
    );
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.lsp.attach_channel_for_test(lsp_tx);
    app.lsp_did_open();
    let _ = lsp_rx.try_recv().unwrap(); // didOpen

    app.active_document_mut().mode = Mode::Insert;
    app.active_viewport_mut().set_cursor_index(16); // after 4 spaces on line 1

    // 1. Typing 'p' while Closed -> fires Invoked completion and enters Pending
    app.insert(app.active_viewport().cursor_index(), "p");
    app.update_completion_after_char('p', "p");
    let _ = lsp_rx.try_recv().unwrap(); // didChange
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Request { method, params, .. } => {
            assert_eq!(method, "textDocument/completion");
            assert_eq!(params["context"]["triggerKind"], 1);
        }
        _ => panic!("expected Invoked completion request"),
    }
    assert!(app.active_document().completion.is_pending());

    // 2. Server responds with is_incomplete: false -> Open
    app.active_document_mut().completion.open_for_test(vec![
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
    ]);

    // 3. Typing 'r' while Open with is_incomplete: false -> filters locally, NO new request
    app.insert(app.active_viewport().cursor_index(), "r");
    app.update_completion_after_char('r', "r");
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Notification(n) => assert_eq!(n.method, "textDocument/didChange"),
        _ => panic!("expected didChange"),
    }
    assert!(
        lsp_rx.try_recv().is_err(),
        "should not re-request when is_incomplete is false"
    );
    assert_eq!(
        app.active_document().completion.filtered_indices(),
        Some([0, 1].as_slice())
    ); // println!, print! (panic! filtered out)

    // 4. With is_incomplete: true -> typing 'i' fires TriggerForIncompleteCompletions (3)
    app.active_document_mut()
        .completion
        .set_incomplete_for_test(true);
    app.insert(app.active_viewport().cursor_index(), "i");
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
    let mut app = App::with_viewport(content, 80, 24, false, "src/main.rs".to_string(), ui_rx);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app
}

#[test]
fn auto_indent_and_smart_enter_between_braces() {
    let mut app = make_test_app("    let x = 1;");
    app.active_viewport_mut().set_cursor_index(14); // end of "    let x = 1;"
    {
        let doc = app.active_document_mut();
        let (viewport, tree) = doc.viewport_and_tree_mut();
        viewport.compute_position_from_index_due_to_insertion(tree);
    }
    app.handle_insert_enter();

    let mut text = String::new();
    app.active_document().tree().get_sub_text(
        &mut text,
        0,
        app.active_document().tree().get_tree_len(),
    );
    assert_eq!(text, "    let x = 1;\n    ");
    assert_eq!(
        app.active_viewport().cursor_index(),
        "    let x = 1;\n    ".len()
    );

    // Smart Enter between { and }
    let mut app2 = make_test_app("    fn foo() {}");
    app2.active_viewport_mut()
        .set_cursor_index("    fn foo() {".len());
    {
        let doc = app2.active_document_mut();
        let (viewport, tree) = doc.viewport_and_tree_mut();
        viewport.compute_position_from_index_due_to_insertion(tree);
    }
    app2.handle_insert_enter();

    let mut text2 = String::new();
    app2.active_document().tree().get_sub_text(
        &mut text2,
        0,
        app2.active_document().tree().get_tree_len(),
    );
    assert_eq!(text2, "    fn foo() {\n        \n    }");
    assert_eq!(
        app2.active_viewport().cursor_index(),
        "    fn foo() {\n        ".len()
    );
}

#[test]
fn autopairs_overtype_and_pair_backspace() {
    let mut app = make_test_app("");

    // '(' inserts '()' and places cursor between them
    app.handle_insert_char('(');
    let mut text = String::new();
    app.active_document().tree().get_sub_text(
        &mut text,
        0,
        app.active_document().tree().get_tree_len(),
    );
    assert_eq!(text, "()");
    assert_eq!(app.active_viewport().cursor_index(), 1);

    // Overtyping ')' moves cursor past ')' without duplicating it
    app.handle_insert_char(')');
    text.clear();
    app.active_document().tree().get_sub_text(
        &mut text,
        0,
        app.active_document().tree().get_tree_len(),
    );
    assert_eq!(text, "()");
    assert_eq!(app.active_viewport().cursor_index(), 2);

    // Pair-aware backspace deletes both '[' and ']'
    app.handle_insert_char('[');
    assert_eq!(app.active_viewport().cursor_index(), 3);
    app.handle_insert_backspace();
    text.clear();
    app.active_document().tree().get_sub_text(
        &mut text,
        0,
        app.active_document().tree().get_tree_len(),
    );
    assert_eq!(text, "()");
    assert_eq!(app.active_viewport().cursor_index(), 2);
}

#[test]
fn tab_backtab_soft_backspace_and_open_lines() {
    let mut app = make_test_app("let x = 1;");

    // Tab at col 0 inserts 4 spaces
    app.handle_insert_tab();
    let mut text = String::new();
    app.active_document().tree().get_sub_text(
        &mut text,
        0,
        app.active_document().tree().get_tree_len(),
    );
    assert_eq!(text, "    let x = 1;");
    assert_eq!(app.active_viewport().cursor_index(), 4);

    // Soft-tab backspace deletes 4 spaces at once
    app.handle_insert_backspace();
    text.clear();
    app.active_document().tree().get_sub_text(
        &mut text,
        0,
        app.active_document().tree().get_tree_len(),
    );
    assert_eq!(text, "let x = 1;");
    assert_eq!(app.active_viewport().cursor_index(), 0);

    // Tab then BackTab dedents line while keeping cursor on same text
    app.handle_insert_tab();
    app.handle_insert_char('a');
    app.handle_insert_backtab();
    text.clear();
    app.active_document().tree().get_sub_text(
        &mut text,
        0,
        app.active_document().tree().get_tree_len(),
    );
    assert_eq!(text, "alet x = 1;");
    assert_eq!(app.active_viewport().cursor_index(), 1);

    // Normal-mode 'o' opens indented line below
    let mut app2 = make_test_app("fn main() {");
    app2.open_line_below();
    let mut text2 = String::new();
    app2.active_document().tree().get_sub_text(
        &mut text2,
        0,
        app2.active_document().tree().get_tree_len(),
    );
    assert_eq!(text2, "fn main() {\n    ");
    assert!(matches!(app2.active_document().mode, Mode::Insert));

    // Visual-mode surround wraps selection in matching delimiters
    let mut app3 = make_test_app("hello");
    let mem = crate::fs::MemoryFs::new();
    mem.add_dir("/src");
    app3.set_fs(mem);
    app3.active_viewport_mut().set_visual_anchor(Some(0));
    app3.active_viewport_mut().set_cursor_index(4);
    app3.active_document_mut().mode = Mode::Visual;
    app3.surround_visual_selection('(', ')');
    let mut text3 = String::new();
    app3.active_document().tree().get_sub_text(
        &mut text3,
        0,
        app3.active_document().tree().get_tree_len(),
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
    let doc_uri = app.active_document().lsp.uri().cloned().unwrap();
    let other_uri = file_path_to_uri("/tmp/other.rs").unwrap();

    // Diagnostics for a different file are ignored
    app.handle_lsp_diagnostics(
        &other_uri,
        None,
        vec![make_diag(0, 0, 2, DiagnosticSeverity::Error, "wrong file")],
    );
    assert!(app.active_document().diagnostics.is_empty());

    // Stale version diagnostics are ignored
    app.active_document_mut().lsp.set_version_for_test(3);
    app.handle_lsp_diagnostics(
        &doc_uri,
        Some(2),
        vec![make_diag(0, 0, 2, DiagnosticSeverity::Error, "stale")],
    );
    assert!(app.active_document().diagnostics.is_empty());

    // Matching version diagnostics are stored, sorted, counted, and shown on cursor line
    app.handle_lsp_diagnostics(
        &doc_uri,
        Some(3),
        vec![
            make_diag(2, 8, 9, DiagnosticSeverity::Warning, "unused variable `y`"),
            make_diag(1, 12, 13, DiagnosticSeverity::Error, "expected expression"),
        ],
    );
    assert_eq!(app.active_document().diagnostics.counts(), (1, 1));
    assert_eq!(
        app.active_document().diagnostics.line_severity(1),
        Some(DiagnosticSeverity::Error)
    );
    assert_eq!(
        app.active_document().diagnostics.line_severity(2),
        Some(DiagnosticSeverity::Warning)
    );

    // Move cursor onto line 1 -> current diagnostic message & footer summary reflect it
    app.active_viewport_mut()
        .set_cursor_index("fn main() {\n    let x = ".len());
    assert_eq!(
        app.diagnostic_at_cursor_or_line()
            .map(diagnostics::message_text),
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
    let doc_uri = app.active_document().lsp.uri().cloned().unwrap();
    app.handle_lsp_diagnostics(
        &doc_uri,
        None,
        vec![
            make_diag(1, 12, 13, DiagnosticSeverity::Error, "err 1"),
            make_diag(2, 12, 13, DiagnosticSeverity::Warning, "warn 2"),
        ],
    );

    // Jump forward (]d) from start -> err 1 -> warn 2 -> wraps to err 1
    app.jump_to_diagnostic(DiagnosticDirection::Next, DiagnosticFilter::All);
    let err1_off = app.lsp_position_to_byte_offset(LspPosition::new(1, 12));
    let warn2_off = app.lsp_position_to_byte_offset(LspPosition::new(2, 12));
    assert_eq!(app.active_viewport().cursor_index(), err1_off);

    app.jump_to_diagnostic(DiagnosticDirection::Next, DiagnosticFilter::All);
    assert_eq!(app.active_viewport().cursor_index(), warn2_off);

    app.jump_to_diagnostic(DiagnosticDirection::Next, DiagnosticFilter::All);
    assert_eq!(app.active_viewport().cursor_index(), err1_off);

    // Jump backward ([d) wraps to warn 2
    app.jump_to_diagnostic(DiagnosticDirection::Prev, DiagnosticFilter::All);
    assert_eq!(app.active_viewport().cursor_index(), warn2_off);

    // Jump to errors (]e / [e) skips warnings and wraps between errors
    app.active_viewport_mut().set_cursor_index(0);
    app.handle_lsp_diagnostics(
        &doc_uri,
        None,
        vec![
            make_diag(0, 3, 7, DiagnosticSeverity::Warning, "warn 0"),
            make_diag(1, 12, 13, DiagnosticSeverity::Error, "err 1"),
            make_diag(2, 12, 13, DiagnosticSeverity::Warning, "warn 2"),
            make_diag(3, 0, 1, DiagnosticSeverity::Error, "err 3"),
        ],
    );
    let err3_off = app.lsp_position_to_byte_offset(LspPosition::new(3, 0));

    press_key(&mut app, KeyCode::Char(']'));
    press_key(&mut app, KeyCode::Char('e'));
    assert_eq!(app.active_viewport().cursor_index(), err1_off);

    press_key(&mut app, KeyCode::Char(']'));
    press_key(&mut app, KeyCode::Char('e'));
    assert_eq!(app.active_viewport().cursor_index(), err3_off);

    press_key(&mut app, KeyCode::Char('['));
    press_key(&mut app, KeyCode::Char('e'));
    assert_eq!(app.active_viewport().cursor_index(), err1_off);

    press_key(&mut app, KeyCode::Char('['));
    press_key(&mut app, KeyCode::Char('e'));
    assert_eq!(app.active_viewport().cursor_index(), err3_off);

    // Gutter colors line 1 red and line 2 yellow, and text underlines the diagnostic span
    let buf = app.render_to_buffer();
    let (gutter_rect, text_rect) = app.rendered_editor_rects(buf.area);
    assert_eq!(buf[(gutter_rect.x, gutter_rect.y + 1)].fg, theme::RED);
    assert_eq!(buf[(gutter_rect.x, gutter_rect.y + 2)].fg, theme::YELLOW);

    let has_underlined_red = (text_rect.x..text_rect.right()).any(|x| {
        let cell = &buf[(x, text_rect.y + 1)];
        cell.modifier.contains(ratatui::style::Modifier::UNDERLINED)
            && cell.underline_color == theme::RED
    });
    assert!(has_underlined_red);
}

#[test]
fn editing_line_clears_diagnostic_visuals_and_shifts_lower_lines() {
    let mut app = make_test_app("fn main() {\n    let a = ;\n    let b = ;\n}\n");
    let doc_uri = app.active_document().lsp.uri().cloned().unwrap();
    app.handle_lsp_diagnostics(
        &doc_uri,
        None,
        vec![
            make_diag(1, 12, 13, DiagnosticSeverity::Error, "err 1"),
            make_diag(2, 12, 13, DiagnosticSeverity::Warning, "warn 2"),
        ],
    );

    // Move cursor to line 1 where err 1 lives and confirm visuals are present.
    let err1_off = app.lsp_position_to_byte_offset(LspPosition::new(1, 12));
    app.active_viewport_mut().set_cursor_index(err1_off);
    let before = app.render_to_buffer();
    let (gutter_rect, text_rect) = app.rendered_editor_rects(before.area);
    assert_eq!(before[(gutter_rect.x, gutter_rect.y + 1)].fg, theme::RED);
    assert!((text_rect.x..text_rect.right()).any(|x| {
        before[(x, text_rect.y + 1)]
            .modifier
            .contains(ratatui::style::Modifier::UNDERLINED)
    }));
    let before_footer: String = app
        .build_logs_footer()
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(before_footer.contains("err 1"));

    // Fix line 1 by inserting `1`.
    app.insert(err1_off, "1");
    let after = app.render_to_buffer();
    assert_ne!(after[(gutter_rect.x, gutter_rect.y + 1)].fg, theme::RED);
    assert!(!(text_rect.x..text_rect.right()).any(|x| {
        after[(x, text_rect.y + 1)]
            .modifier
            .contains(ratatui::style::Modifier::UNDERLINED)
    }));
    let after_footer: String = app
        .build_logs_footer()
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(!after_footer.contains("err 1"));
    assert_eq!(app.active_document().diagnostics.counts(), (0, 1));
    assert_eq!(
        app.active_document().diagnostics.line_severity(2),
        Some(DiagnosticSeverity::Warning)
    );
    assert_eq!(after[(gutter_rect.x, gutter_rect.y + 2)].fg, theme::YELLOW);

    // Inserting a newline on line 0 shifts warn 2 from line 2 to line 3.
    app.insert(0, "// header\n");
    assert_eq!(app.active_document().diagnostics.line_severity(2), None);
    assert_eq!(
        app.active_document().diagnostics.line_severity(3),
        Some(DiagnosticSeverity::Warning)
    );
}

#[test]
fn undo_and_redo_restore_diagnostics_across_delete_and_insert() {
    let mut app = make_test_app("fn main() {\n}\n");
    let doc_uri = app.active_document().lsp.uri().cloned().unwrap();

    // 1. Insert bad code -> diagnostic arrives -> delete -> undo restores -> redo clears.
    let insert_off = "fn main() {\n".len();
    app.insert(insert_off, "    let bad\n");
    app.handle_lsp_diagnostics(
        &doc_uri,
        None,
        vec![make_diag(
            1,
            4,
            11,
            DiagnosticSeverity::Error,
            "expected semicolon",
        )],
    );
    app.active_viewport_mut().set_cursor_index(insert_off + 4);
    let initial_buf = app.render_to_buffer();
    let (gutter_rect, text_rect) = app.rendered_editor_rects(initial_buf.area);
    assert_eq!(
        initial_buf[(gutter_rect.x, gutter_rect.y + 1)].fg,
        theme::RED
    );
    assert!((text_rect.x..text_rect.right()).any(|x| {
        initial_buf[(x, text_rect.y + 1)]
            .modifier
            .contains(ratatui::style::Modifier::UNDERLINED)
    }));

    // Delete the offending line -> diagnostic visuals vanish.
    app.delete(insert_off, "    let bad\n".len());
    assert!(app.active_document().diagnostics.is_empty());
    let deleted_buf = app.render_to_buffer();
    assert_ne!(
        deleted_buf[(gutter_rect.x, gutter_rect.y + 1)].fg,
        theme::RED
    );
    assert!(!(text_rect.x..text_rect.right()).any(|x| {
        deleted_buf[(x, text_rect.y + 1)]
            .modifier
            .contains(ratatui::style::Modifier::UNDERLINED)
    }));

    // Undo restores the deleted line AND its diagnostic visuals immediately.
    app.undo();
    assert_eq!(app.active_document().diagnostics.counts(), (1, 0));
    let undone_buf = app.render_to_buffer();
    assert_eq!(
        undone_buf[(gutter_rect.x, gutter_rect.y + 1)].fg,
        theme::RED
    );
    assert!((text_rect.x..text_rect.right()).any(|x| {
        undone_buf[(x, text_rect.y + 1)]
            .modifier
            .contains(ratatui::style::Modifier::UNDERLINED)
    }));
    let undone_footer: String = app
        .build_logs_footer()
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(undone_footer.contains("expected semicolon"));

    // Redo re-deletes the line AND clears the diagnostic visuals again.
    app.redo();
    assert!(app.active_document().diagnostics.is_empty());
    let redone_buf = app.render_to_buffer();
    assert_ne!(
        redone_buf[(gutter_rect.x, gutter_rect.y + 1)].fg,
        theme::RED
    );

    // 2. Undo removing bad code clears diagnostics, then redo restores them.
    app.undo(); // back to bad line with diagnostic
    assert_eq!(app.active_document().diagnostics.counts(), (1, 0));
    app.undo(); // undo the original insert -> clean
    assert!(app.active_document().diagnostics.is_empty());
    app.redo(); // redo the original insert -> diagnostic comes back
    assert_eq!(app.active_document().diagnostics.counts(), (1, 0));
    assert_eq!(
        app.active_document().diagnostics.line_severity(1),
        Some(DiagnosticSeverity::Error)
    );

    // 3. Multi-edit batch preserves middle untouched diagnostic across undo/redo.
    let mut batch_app = make_test_app("l0\nl1\nl2\nl3\nl4\n");
    let batch_uri = batch_app.active_document().lsp.uri().cloned().unwrap();
    batch_app.handle_lsp_diagnostics(
        &batch_uri,
        None,
        vec![
            make_diag(0, 0, 2, DiagnosticSeverity::Error, "err-0"),
            make_diag(2, 0, 2, DiagnosticSeverity::Warning, "mid-2"),
            make_diag(4, 0, 2, DiagnosticSeverity::Error, "err-4"),
        ],
    );
    let l4_start = batch_app
        .active_document()
        .tree()
        .get_start_offset_of_a_line(4);
    batch_app.apply_byte_edits(
        vec![
            ByteEdit {
                start: 0,
                end: 2,
                new_text: "L0\nnew".to_string(),
            },
            ByteEdit {
                start: l4_start,
                end: l4_start + 2,
                new_text: "L4".to_string(),
            },
        ],
        CursorPlacement::TrackByteOffset,
    );
    assert_eq!(batch_app.active_document().diagnostics.counts(), (0, 1));
    assert_eq!(
        batch_app.active_document().diagnostics.line_severity(3),
        Some(DiagnosticSeverity::Warning)
    );
    batch_app.undo();
    assert_eq!(batch_app.active_document().diagnostics.counts(), (2, 1));
    assert_eq!(
        batch_app.active_document().diagnostics.line_severity(0),
        Some(DiagnosticSeverity::Error)
    );
    assert_eq!(
        batch_app.active_document().diagnostics.line_severity(2),
        Some(DiagnosticSeverity::Warning)
    );
    assert_eq!(
        batch_app.active_document().diagnostics.line_severity(4),
        Some(DiagnosticSeverity::Error)
    );
    batch_app.redo();
    assert_eq!(batch_app.active_document().diagnostics.counts(), (0, 1));
    assert_eq!(
        batch_app.active_document().diagnostics.line_severity(3),
        Some(DiagnosticSeverity::Warning)
    );
}

#[test]
fn code_action_clears_diagnostic_visuals_and_autosaves_with_did_save() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let file_path = "/ws/fix.rs";
    let initial = "fn main() {\n    let x = 1;\n}\n";
    mem.add_file(file_path, initial);

    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let mut app = App::with_viewport(initial, 80, 24, false, file_path.to_string(), ui_rx);
    app.set_fs(mem);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.lsp.attach_channel_for_test(lsp_tx);
    app.lsp_did_open();
    let _ = lsp_rx.try_recv().unwrap(); // didOpen
    let doc_uri = app.active_document().lsp.uri().cloned().unwrap();

    let diag = make_diag(1, 8, 9, DiagnosticSeverity::Warning, "unused variable `x`");
    app.handle_lsp_diagnostics(&doc_uri, Some(0), vec![diag.clone()]);
    let x_off = app.lsp_position_to_byte_offset(LspPosition::new(1, 8));
    app.active_viewport_mut().set_cursor_index(x_off);

    // Confirm diagnostic visuals exist before running the code action.
    let before = app.render_to_buffer();
    let (gutter_rect, text_rect) = app.rendered_editor_rects(before.area);
    assert_eq!(before[(gutter_rect.x, gutter_rect.y + 1)].fg, theme::YELLOW);
    assert!((text_rect.x..text_rect.right()).any(|x| {
        before[(x, text_rect.y + 1)]
            .modifier
            .contains(ratatui::style::Modifier::UNDERLINED)
    }));

    // Code action edits a DIFFERENT line (adds allow attribute on line 0) and attaches `diagnostics`.
    let mut changes = std::collections::HashMap::new();
    changes.insert(
        doc_uri,
        vec![TextEdit::new(
            LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 0)),
            "#[allow(unused_variables)]\n".to_string(),
        )],
    );
    app.execute_code_action(CodeAction {
        title: "Allow unused variables".to_string(),
        kind: Some(gen_lsp_types::CodeActionKind::QuickFix),
        diagnostics: Some(vec![diag]),
        edit: Some(WorkspaceEdit {
            changes: Some(changes),
            ..Default::default()
        }),
        ..Default::default()
    });

    // Diagnostic is removed immediately (even though the edit touched line 0, not line 1).
    assert!(app.active_document().diagnostics.is_empty());
    assert_eq!(app.active_document().diagnostics.counts(), (0, 0));

    let after = app.render_to_buffer();
    assert_ne!(after[(gutter_rect.x, gutter_rect.y + 1)].fg, theme::YELLOW);
    assert_ne!(after[(gutter_rect.x, gutter_rect.y + 2)].fg, theme::YELLOW);
    assert!(!(text_rect.x..text_rect.right()).any(|x| {
        after[(x, text_rect.y + 1)]
            .modifier
            .contains(ratatui::style::Modifier::UNDERLINED)
            || after[(x, text_rect.y + 2)]
                .modifier
                .contains(ratatui::style::Modifier::UNDERLINED)
    }));
    let after_footer: String = app
        .build_logs_footer()
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(!after_footer.contains("unused variable `x`"));
    assert!(!after_footer.contains("W:1"));
    assert!(after_footer.contains("Applied: Allow unused variables"));

    // Document was autosaved and didSave was sent so flycheck-based servers re-check fixed code.
    assert!(!app.active_document().is_dirty());
    assert_eq!(
        app.fs.read_to_string(Path::new(file_path)).unwrap(),
        "#[allow(unused_variables)]\nfn main() {\n    let x = 1;\n}\n"
    );
    let mut saw_did_change = false;
    let mut saw_did_save = false;
    while let Ok(msg) = lsp_rx.try_recv() {
        match msg {
            ToLspMessage::Notification(n) if n.method == "textDocument/didChange" => {
                saw_did_change = true;
            }
            ToLspMessage::Notification(n) if n.method == "textDocument/didSave" => {
                saw_did_save = true;
            }
            _ => {}
        }
    }
    assert!(saw_did_change, "expected textDocument/didChange");
    assert!(saw_did_save, "expected textDocument/didSave");
}

#[test]
fn stale_rustc_republish_on_did_change_does_not_resurrect_cleared_decorations() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let file_path = "/ws/main.rs";
    let initial = "fn main() {\n    let mut ede = String::with_capacity(2)\n    run();\n}\n";
    mem.add_file(file_path, initial);

    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let mut app = App::with_viewport(initial, 80, 24, false, file_path.to_string(), ui_rx);
    app.set_fs(mem);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.lsp.attach_channel_for_test(lsp_tx);
    app.lsp_did_open();
    let _ = lsp_rx.try_recv().unwrap(); // didOpen
    let doc_uri = app.active_document().lsp.uri().cloned().unwrap();

    let mut rustc_err = make_diag(
        1,
        42,
        42,
        DiagnosticSeverity::Error,
        "expected `;`, found `run`",
    );
    rustc_err.source = Some("rustc".to_string());
    let mut ra_err = make_diag(
        1,
        42,
        42,
        DiagnosticSeverity::Error,
        "Syntax Error: expected SEMICOLON",
    );
    ra_err.source = Some("rust-analyzer".to_string());
    let mut rustc_warn = make_diag(
        1,
        8,
        15,
        DiagnosticSeverity::Warning,
        "variable does not need to be mutable",
    );
    rustc_warn.source = Some("rustc".to_string());

    app.handle_lsp_diagnostics(
        &doc_uri,
        Some(0),
        vec![ra_err, rustc_err.clone(), rustc_warn.clone()],
    );
    let before = app.render_to_buffer();
    let (gutter_rect, text_rect) = app.rendered_editor_rects(before.area);
    assert_eq!(before[(gutter_rect.x, gutter_rect.y + 1)].fg, theme::RED);
    assert!((text_rect.x..text_rect.right()).any(|x| {
        before[(x, text_rect.y + 1)]
            .modifier
            .contains(ratatui::style::Modifier::UNDERLINED)
    }));

    // 1. Insert `;` in Insert mode (unsaved): rust-analyzer drops its native syntax error
    //    but replays stale cached `rustc` diagnostics at the new document version.
    let semi_off = app.lsp_position_to_byte_offset(LspPosition::new(1, 42));
    app.active_viewport_mut().set_cursor_index(semi_off);
    app.active_document_mut().mode = Mode::Insert;
    press_key(&mut app, KeyCode::Char(';'));
    let v1 = app.active_document().lsp.version();
    assert_eq!(v1, 1);

    app.handle_lsp_diagnostics(
        &doc_uri,
        Some(v1),
        vec![rustc_err.clone(), rustc_warn.clone()],
    );
    assert_eq!(
        app.active_document().diagnostics.counts(),
        (0, 0),
        "stale rustc diagnostics replayed on didChange must stay suppressed"
    );
    let after_insert = app.render_to_buffer();
    assert_ne!(
        after_insert[(gutter_rect.x, gutter_rect.y + 1)].fg,
        theme::RED
    );
    assert!(!(text_rect.x..text_rect.right()).any(|x| {
        after_insert[(x, text_rect.y + 1)]
            .modifier
            .contains(ratatui::style::Modifier::UNDERLINED)
    }));

    // 2. Exit Insert mode (autosave + didSave), then flycheck begins, publishes fresh
    //    diagnostics (error gone, warning remains), and ends.
    press_key(&mut app, KeyCode::Esc);
    assert!(!app.active_document().is_dirty());
    let session_id = app.lsp.session_id().unwrap();
    let flycheck_token = gen_lsp_types::ProgressToken::String("rust-analyzer/flycheck/0".into());
    app.process_lsp_event(LspEvent::Progress {
        session_id,
        token: flycheck_token.clone(),
        kind: LspProgressKind::Begin {
            title: "cargo check".into(),
            message: None,
            percentage: None,
        },
    });
    app.handle_lsp_diagnostics(&doc_uri, Some(v1), vec![rustc_warn.clone()]);
    let redraw = app.process_lsp_event(LspEvent::Progress {
        session_id,
        token: flycheck_token.clone(),
        kind: LspProgressKind::End { message: None },
    });
    assert_eq!(redraw, EventRedrawKind::Immediate);
    // Fixed error is gone; still-present warning is restored once flycheck finishes.
    assert_eq!(app.active_document().diagnostics.counts(), (0, 1));
    assert_eq!(
        app.active_document().diagnostics.line_severity(1),
        Some(DiagnosticSeverity::Warning)
    );

    // 3. Undo (`u`) brings back the broken line and its errors; redo (`Ctrl-r`) fixes it
    //    again, and stale `rustc` replay before flycheck does not resurrect the error.
    press_key(&mut app, KeyCode::Char('u'));
    assert_eq!(app.active_document().diagnostics.counts(), (2, 1));
    let v2 = app.active_document().lsp.version();
    app.handle_lsp_diagnostics(
        &doc_uri,
        Some(v2),
        vec![rustc_err.clone(), rustc_warn.clone()],
    );
    assert_eq!(app.active_document().diagnostics.counts(), (1, 1));

    app.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    let v3 = app.active_document().lsp.version();
    app.handle_lsp_diagnostics(&doc_uri, Some(v3), vec![rustc_err.clone(), rustc_warn]);
    assert_eq!(
        app.active_document().diagnostics.counts(),
        (0, 1),
        "stale rustc replay after redo must not resurrect cleared error"
    );

    // 4. Unfixed error edited on the same line (e.g. adding a comment) IS restored once
    //    flycheck finishes on the saved file.
    app.handle_lsp_diagnostics(&doc_uri, Some(v3), vec![rustc_err.clone()]);
    app.process_lsp_event(LspEvent::Progress {
        session_id,
        token: flycheck_token.clone(),
        kind: LspProgressKind::Begin {
            title: "cargo check".into(),
            message: None,
            percentage: None,
        },
    });
    app.process_lsp_event(LspEvent::Progress {
        session_id,
        token: flycheck_token.clone(),
        kind: LspProgressKind::End { message: None },
    });
    assert_eq!(app.active_document().diagnostics.counts(), (1, 0));

    let line1_end = app.lsp_position_to_byte_offset(LspPosition::new(1, 43));
    app.active_viewport_mut().set_cursor_index(line1_end);
    app.active_document_mut().mode = Mode::Insert;
    for ch in " // still broken".chars() {
        press_key(&mut app, KeyCode::Char(ch));
    }
    press_key(&mut app, KeyCode::Esc);
    let v_after_comment = app.active_document().lsp.version();
    app.process_lsp_event(LspEvent::Progress {
        session_id,
        token: flycheck_token.clone(),
        kind: LspProgressKind::Begin {
            title: "cargo check".into(),
            message: None,
            percentage: None,
        },
    });
    app.handle_lsp_diagnostics(&doc_uri, Some(v_after_comment), vec![rustc_err]);
    app.process_lsp_event(LspEvent::Progress {
        session_id,
        token: flycheck_token,
        kind: LspProgressKind::End { message: None },
    });
    assert_eq!(
        app.active_document().diagnostics.counts(),
        (1, 0),
        "unfixed error confirmed by flycheck must reappear after check finishes"
    );
}

#[test]
fn quickfix_without_attached_diagnostics_clears_cursor_line_and_visual_resolved_exits_visual() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let file_path = "/ws/import_fix.rs";
    let initial = "fn main() {\n    let _m = HashMap::new();\n}\n";
    mem.add_file(file_path, initial);

    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let mut app = App::with_viewport(initial, 80, 24, false, file_path.to_string(), ui_rx);
    app.set_fs(mem);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.lsp.attach_channel_for_test(lsp_tx);
    app.lsp_did_open();
    let _ = lsp_rx.try_recv().unwrap(); // didOpen
    let doc_uri = app.active_document().lsp.uri().cloned().unwrap();

    let mut rustc_err = make_diag(
        1,
        13,
        20,
        DiagnosticSeverity::Error,
        "failed to resolve: use of undeclared type `HashMap`",
    );
    rustc_err.source = Some("rustc".to_string());
    app.handle_lsp_diagnostics(&doc_uri, Some(0), vec![rustc_err.clone()]);

    let off = app.lsp_position_to_byte_offset(LspPosition::new(1, 13));
    app.active_viewport_mut().set_cursor_index(off);

    // QuickFix with `diagnostics: None` (typical for rust-analyzer) edits line 0 to add `use`.
    let mut changes = std::collections::HashMap::new();
    changes.insert(
        doc_uri.clone(),
        vec![TextEdit::new(
            LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 0)),
            "use std::collections::HashMap;\n".to_string(),
        )],
    );
    app.execute_code_action(CodeAction {
        title: "Import `std::collections::HashMap`".to_string(),
        kind: Some(gen_lsp_types::CodeActionKind::QuickFix),
        diagnostics: None,
        edit: Some(WorkspaceEdit {
            changes: Some(changes),
            ..Default::default()
        }),
        ..Default::default()
    });
    assert!(
        app.active_document().diagnostics.is_empty(),
        "quickfix with diagnostics: None should optimistically clear cursor-line error"
    );

    // Stale rustc replay on didChange must not resurrect the cleared error.
    let v1 = app.active_document().lsp.version();
    app.handle_lsp_diagnostics(&doc_uri, Some(v1), vec![rustc_err]);
    assert!(app.active_document().diagnostics.is_empty());

    // Resolved code action triggered in Visual mode clears visual anchor and autosaves.
    press_key(&mut app, KeyCode::Char('v'));
    assert!(app.active_viewport().visual_anchor().is_some());
    app.active_document_mut().code_actions.begin_resolve(v1);
    let mut changes2 = std::collections::HashMap::new();
    changes2.insert(
        doc_uri,
        vec![TextEdit::new(
            LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 0)),
            "// resolved\n".to_string(),
        )],
    );
    app.handle_lsp_code_action_resolved(CodeAction {
        title: "Resolved fix".to_string(),
        kind: Some(gen_lsp_types::CodeActionKind::QuickFix),
        edit: Some(WorkspaceEdit {
            changes: Some(changes2),
            ..Default::default()
        }),
        ..Default::default()
    });
    assert!(matches!(app.active_document().mode, Mode::Normal));
    assert!(
        app.active_viewport().visual_anchor().is_none(),
        "resolved visual code action must clear visual anchor"
    );
    assert!(!app.active_document().is_dirty());
}

#[test]
fn formatting_in_normal_mode_autosaves_and_sends_did_save() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let file_path = "/ws/fmt.rs";
    let original = "fn main(){let x=1;}\n";
    let formatted = "fn main() {\n    let x = 1;\n}\n";
    mem.add_file(file_path, original);

    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let mut app = App::with_viewport(original, 80, 24, false, file_path.to_string(), ui_rx);
    app.set_fs(mem);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.lsp.attach_channel_for_test(lsp_tx);
    app.lsp_did_open();
    let _ = lsp_rx.try_recv().unwrap(); // didOpen

    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('f'));
    let _ = lsp_rx.try_recv().unwrap(); // formatting request

    app.handle_lsp_formatting_edits(&[TextEdit::new(
        LspRange::new(LspPosition::new(0, 0), LspPosition::new(2, 0)),
        formatted.to_string(),
    )]);
    assert!(!app.active_document().is_dirty());
    assert_eq!(
        app.fs.read_to_string(Path::new(file_path)).unwrap(),
        formatted
    );
    let methods: Vec<String> = std::iter::from_fn(|| lsp_rx.try_recv().ok())
        .filter_map(|msg| match msg {
            ToLspMessage::Notification(n) => Some(n.method),
            _ => None,
        })
        .collect();
    assert_eq!(
        methods,
        vec!["textDocument/didChange", "textDocument/didSave"]
    );
}

#[test]
fn cursor_line_diagnostic_message_shows_without_moving_after_save_or_progress() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let file_path = "/ws/diag_msg.rs";
    let initial = "fn main() {\n    let x = 1;\n}\n";
    mem.add_file(file_path, initial);

    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let mut app = App::with_viewport(initial, 80, 24, false, file_path.to_string(), ui_rx);
    app.set_fs(mem);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.lsp.attach_channel_for_test(lsp_tx);
    app.lsp_did_open();
    let _ = lsp_rx.try_recv().unwrap(); // didOpen
    let doc_uri = app.active_document().lsp.uri().cloned().unwrap();

    let footer_text = |app: &App| -> String {
        app.build_logs_footer()
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect()
    };

    // 1. Break line 1 in Insert mode and press Esc (autosave sets "Saved"), then
    //    diagnostics arrive while cursor has NOT moved.
    let semi_after = app.lsp_position_to_byte_offset(LspPosition::new(1, 14));
    app.active_viewport_mut().set_cursor_index(semi_after);
    app.active_document_mut().mode = Mode::Insert;
    press_key(&mut app, KeyCode::Backspace);
    press_key(&mut app, KeyCode::Esc);
    assert!(footer_text(&app).contains("Saved"));

    let v1 = app.active_document().lsp.version();
    let mut rustc_err = make_diag(
        1,
        13,
        13,
        DiagnosticSeverity::Error,
        "expected `;`, found `}`",
    );
    rustc_err.source = Some("rustc".to_string());
    let mut ra_err = make_diag(
        1,
        13,
        13,
        DiagnosticSeverity::Error,
        "Syntax Error: expected SEMICOLON",
    );
    ra_err.source = Some("rust-analyzer".to_string());

    // Even while background progress (e.g. cargo check) is active, the cursor-line
    // diagnostic message must be visible immediately without moving the cursor.
    app.lsp.push_progress_for_test(
        ProgressToken::String("rust-analyzer/flycheck/0".to_string()),
        "cargo check".to_string(),
        None,
        None,
    );
    app.handle_lsp_diagnostics(&doc_uri, Some(v1), vec![ra_err, rustc_err.clone()]);
    let text_after_diag = footer_text(&app);
    assert!(
        text_after_diag.contains("E:2"),
        "expected error count in footer, got: {text_after_diag:?}"
    );
    assert!(
        text_after_diag.contains("Syntax Error: expected SEMICOLON")
            || text_after_diag.contains("expected `;`, found `}`"),
        "expected cursor-line diagnostic message immediately without moving, got: {text_after_diag:?}"
    );

    // 2. Manual Ctrl-s while already sitting on an error line must not hide the diagnostic message.
    app.handle_key_event(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
    let text_after_save = footer_text(&app);
    assert!(
        text_after_save.contains("Syntax Error: expected SEMICOLON")
            || text_after_save.contains("expected `;`, found `}`"),
        "passive Saved status must not hide cursor-line diagnostic, got: {text_after_save:?}"
    );

    // 3. Completed "Formatted" / "Applied: ..." status yields when diagnostics arrive on cursor line.
    app.set_lsp_status("Formatted", MessageType::Info);
    assert!(footer_text(&app).contains("Formatted"));
    app.handle_lsp_diagnostics(&doc_uri, Some(v1), vec![rustc_err.clone()]);
    assert!(
        footer_text(&app).contains("expected `;`, found `}`"),
        "fresh diagnostic on cursor line should supersede completed Formatted status, got: {:?}",
        footer_text(&app)
    );

    // 4. Error/Warning and in-flight statuses still take precedence over diagnostics.
    app.set_lsp_status("Save failed: disk full", MessageType::Error);
    assert!(footer_text(&app).contains("Save failed: disk full"));
    app.handle_lsp_diagnostics(&doc_uri, Some(v1), vec![rustc_err]);
    assert!(footer_text(&app).contains("Save failed: disk full"));

    app.set_lsp_status("Requesting code actions...", MessageType::Info);
    assert!(footer_text(&app).contains("Requesting code actions..."));
}

fn press_key(app: &mut App, code: KeyCode) {
    app.handle_key_event(KeyEvent::new(code, KeyModifiers::NONE));
}

#[test]
fn leader_key_triggers_code_actions_and_formatting_and_cancels() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let mut app = App::with_viewport(
        "fn main() {\n    let x = ;\n}\n",
        80,
        24,
        false,
        "src/main.rs".to_string(),
        ui_rx,
    );
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.lsp.attach_channel_for_test(lsp_tx);
    app.lsp_did_open();
    let _ = lsp_rx.try_recv().unwrap(); // didOpen

    // Place a diagnostic on line 1 and move cursor there
    let doc_uri = app.active_document().lsp.uri().cloned().unwrap();
    app.handle_lsp_diagnostics(
        &doc_uri,
        None,
        vec![make_diag(
            1,
            12,
            13,
            DiagnosticSeverity::Error,
            "missing expr",
        )],
    );
    app.active_viewport_mut()
        .set_cursor_index("fn main() {\n    let x = ".len());
    {
        let doc = app.active_document_mut();
        let (viewport, tree) = doc.viewport_and_tree_mut();
        viewport.compute_position_from_index_due_to_insertion(tree);
    }

    // Unrelated key after <Space> cancels cleanly
    press_key(&mut app, KeyCode::Char(' '));
    assert_eq!(
        app.active_document().input.pending_operator(),
        Some(PendingOperator::Leader)
    );
    press_key(&mut app, KeyCode::Char('x'));
    assert_eq!(app.active_document().input.pending_operator(), None);
    assert!(lsp_rx.try_recv().is_err());

    // <Space>la sends textDocument/codeAction with the diagnostic on line 1
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    assert_eq!(
        app.active_document().input.pending_operator(),
        Some(PendingOperator::LeaderLsp)
    );
    press_key(&mut app, KeyCode::Char('a'));
    assert_eq!(app.active_document().input.pending_operator(), None);
    assert!(app.active_document().code_actions.pending_kind().is_some());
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
    assert!(!app.active_document().code_actions.is_active());
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Cancel(LspRequestKind::CodeAction) => {}
        _ => panic!("expected Cancel(CodeAction)"),
    }

    // <Space>lf sends textDocument/formatting
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('f'));
    assert_eq!(
        app.active_document().lsp.formatting_pending_version(),
        Some(app.active_document().lsp.version())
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
    app.lsp.set_capabilities_for_test(ServerCapabilities {
        code_action_provider: Some(CodeActionProvider::Bool(false)),
        document_formatting_provider: Some(DocumentFormattingProvider::Bool(false)),
        ..Default::default()
    });
    app.active_document_mut().code_actions.close();
    app.active_document_mut().lsp.clear_formatting_pending();
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('a'));
    assert!(!app.active_document().code_actions.is_active());
    assert!(lsp_rx.try_recv().is_err());

    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('f'));
    assert_eq!(app.active_document().lsp.formatting_pending_version(), None);
    assert!(lsp_rx.try_recv().is_err());
}

#[test]
fn code_actions_popup_navigation_apply_resolve_and_command() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let file_path = "/ws/main.rs";
    mem.add_file(file_path, "fn main() {\n    let x = 1;\n}\n");

    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let mut app = App::with_viewport(
        "fn main() {\n    let x = 1;\n}\n",
        80,
        24,
        false,
        file_path.to_string(),
        ui_rx,
    );
    app.set_fs(mem);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.lsp.attach_channel_for_test(lsp_tx);
    app.lsp_did_open();
    let _ = lsp_rx.try_recv().unwrap(); // didOpen
    let doc_uri = app.active_document().lsp.uri().cloned().unwrap();

    // Empty response closes popup with status message
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('a'));
    let _ = lsp_rx.try_recv().unwrap();
    app.handle_lsp_code_actions(vec![]);
    assert!(!app.active_document().code_actions.is_active());
    assert_eq!(
        app.active_document()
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
            kind: Some(gen_lsp_types::CodeActionKind::QuickFix),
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

    assert_eq!(app.active_document().code_actions.selected_index(), Some(1));

    // Navigate down -> 2 (command), up -> 1 (edit), Enter -> applies both edits atomically
    press_key(&mut app, KeyCode::Char('j'));
    assert_eq!(app.active_document().code_actions.selected_index(), Some(2));
    press_key(&mut app, KeyCode::Char('k'));
    press_key(&mut app, KeyCode::Enter);
    assert!(!app.active_document().code_actions.is_active());

    let mut text = String::new();
    app.active_document().tree().get_text(&mut text);
    assert_eq!(text, "use std::fmt;\nfn main() {\n    let _x = 1;\n}\n");
    assert!(!app.active_document().is_dirty());
    assert_eq!(
        app.fs.read_to_string(Path::new(file_path)).unwrap(),
        "use std::fmt;\nfn main() {\n    let _x = 1;\n}\n"
    );

    // Single undo reverts BOTH edits from the code action
    app.undo();
    text.clear();
    app.active_document().tree().get_text(&mut text);
    assert_eq!(text, "fn main() {\n    let x = 1;\n}\n");
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Notification(n) => assert_eq!(n.method, "textDocument/didChange"),
        _ => panic!("expected didChange from apply"),
    }
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Notification(n) => assert_eq!(n.method, "textDocument/didSave"),
        _ => panic!("expected didSave from code action autosave"),
    }
    match lsp_rx.try_recv().unwrap() {
        ToLspMessage::Notification(n) => assert_eq!(n.method, "textDocument/didChange"),
        _ => panic!("expected didChange from undo"),
    }

    // Command action sends workspace/executeCommand
    let version = app.active_document().lsp.version();
    app.active_document_mut().code_actions.begin_fetch(version);
    app.active_document_mut().code_actions.on_actions_received(
        vec![CodeActionResponse::Command(Command::new(
            "Run test".to_string(),
            None,
            "rust-analyzer.runSingle".to_string(),
            Some(vec![serde_json::json!({ "target": "main" })]),
        ))],
        version,
        LspActivity::Idle,
        MenuAvailability::Allowed,
    );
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
    let version = app.active_document().lsp.version();
    app.active_document_mut().code_actions.begin_fetch(version);
    app.active_document_mut().code_actions.on_actions_received(
        vec![CodeActionResponse::CodeAction(CodeAction {
            title: "Lazy action".to_string(),
            data: Some(serde_json::json!({ "id": 7 })),
            ..Default::default()
        })],
        version,
        LspActivity::Idle,
        MenuAvailability::Allowed,
    );
    press_key(&mut app, KeyCode::Enter);
    assert!(app.active_document().code_actions.is_resolving());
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
    app.active_document().tree().get_text(&mut text);
    assert_eq!(text, "fn main() {\n    let x = 42;\n}\n");
}

#[test]
fn visual_mode_code_actions_sends_selection_range() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let mut app = App::with_viewport(
        "fn main() {\n    let x = 1 + 2;\n}\n",
        80,
        24,
        false,
        "src/main.rs".to_string(),
        ui_rx,
    );
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.lsp.attach_channel_for_test(lsp_tx);
    app.lsp_did_open();
    let _ = lsp_rx.try_recv().unwrap(); // didOpen

    // Select "1 + 2" on line 1
    app.active_document_mut().mode = Mode::Visual;
    app.active_viewport_mut()
        .set_visual_anchor(Some("fn main() {\n    let x = ".len()));
    app.active_viewport_mut()
        .set_cursor_index("fn main() {\n    let x = 1 + ".len());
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
    let mem = crate::fs::MemoryFs::new();
    mem.add_file("src/main.rs", original);
    let mut app = App::with_viewport(original, 80, 24, false, "src/main.rs".to_string(), ui_rx);
    app.set_fs(mem);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.lsp.attach_channel_for_test(lsp_tx);
    app.lsp_did_open();
    let _ = lsp_rx.try_recv().unwrap(); // didOpen

    // Request formatting and apply full-document edit
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('f'));
    let _ = lsp_rx.try_recv().unwrap();

    app.handle_lsp_formatting_edits(&[TextEdit::new(
        LspRange::new(LspPosition::new(0, 0), LspPosition::new(2, 0)),
        formatted.to_string(),
    )]);
    let mut text = String::new();
    app.active_document().tree().get_text(&mut text);
    assert_eq!(text, formatted);
    assert_eq!(
        app.active_document()
            .lsp_status_message
            .as_ref()
            .map(|(m, _)| m.as_str()),
        Some("Formatted")
    );

    // Single undo restores original
    app.undo();
    text.clear();
    app.active_document().tree().get_text(&mut text);
    assert_eq!(text, original);

    // Redo restores formatted
    app.redo();
    text.clear();
    app.active_document().tree().get_text(&mut text);
    assert_eq!(text, formatted);

    // Empty formatting response reports already formatted
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('f'));
    let _ = lsp_rx.try_recv().unwrap();
    app.handle_lsp_formatting_edits(&[]);
    assert_eq!(
        app.active_document()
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
    app.handle_lsp_formatting_edits(&[TextEdit::new(
        LspRange::new(LspPosition::new(0, 0), LspPosition::new(5, 0)),
        "stale".to_string(),
    )]);
    text.clear();
    app.active_document().tree().get_text(&mut text);
    assert_eq!(text, format!("// edit\n{formatted}"));
    assert_eq!(
        app.active_document()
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
    app.active_document().tree().get_text(&mut text);
    assert_eq!(text, format!("// edit\n{formatted}"));
}

#[test]
fn code_actions_empty_while_indexing_shows_indexing_status() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let mut app = App::with_viewport(
        "fn main() {}\n",
        80,
        24,
        true,
        "src/main.rs".to_string(),
        ui_rx,
    );
    app.active_document_mut().lsp.mark_opened();
    let version = app.active_document().lsp.version();
    app.active_document_mut().code_actions.begin_fetch(version);
    app.lsp.push_progress_for_test(
        ProgressToken::String("idx".to_string()),
        "Indexing".to_string(),
        None,
        Some(50),
    );

    app.handle_lsp_code_actions(vec![]);
    assert!(!app.active_document().code_actions.is_active());
    assert_eq!(
        app.active_document()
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
    let mut app = App::with_viewport(
        "fn main() {}\n",
        80,
        24,
        true,
        "src/main.rs".to_string(),
        ui_rx,
    );
    app.active_document_mut().lsp.mark_opened();
    app.lsp.attach_channel_for_test(lsp_tx);
    app.lsp.set_capabilities_for_test(ServerCapabilities {
        completion_provider: Some(gen_lsp_types::CompletionOptions {
            resolve_provider: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    });
    app.active_document_mut()
        .completion
        .open_for_test(vec![CompletionItem {
            label: "println!".to_string(),
            kind: Some(CompletionItemKind::Function),
            data: Some(serde_json::json!({ "id": 1 })),
            ..Default::default()
        }]);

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

    assert!(app.active_document().completion.is_open());
    assert!(
        app.active_document()
            .completion
            .pending_resolve_idx()
            .is_none()
    );
    assert!(
        app.active_document()
            .completion
            .resolved_indices()
            .is_some_and(|r| r.contains(&0))
    );
    let items = app.active_document().completion.items().unwrap();
    assert_eq!(items[0].detail.as_deref(), Some("macro_rules! println"));
    assert!(items[0].documentation.is_some());
    let text = ui::documentation_to_read_only(items[0].documentation.as_ref().unwrap());
    assert_eq!(text.text(), "Print\nPrints to stdout.\nprintln!(\"hi\");");

    // Calling again does not re-request cached item
    app.request_resolve_selected_completion();
    assert!(lsp_rx.try_recv().is_err());
}

#[test]
fn draw_renders_loading_code_actions_and_completion_docs_panes() {
    use ratatui::{Terminal, backend::TestBackend};

    let (_ui_tx, ui_rx) = mpsc::channel();
    let mut app = App::with_viewport(
        "fn main() {\n    pr\n}\n",
        100,
        30,
        true,
        "src/main.rs".to_string(),
        ui_rx,
    );
    app.active_document_mut().compute_line_starts_with_wrap();
    let version = app.active_document().lsp.version();
    app.active_document_mut().code_actions.begin_fetch(version);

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
    app.active_document_mut().code_actions.close();
    app.active_document_mut().mode = Mode::Insert;
    app.active_document_mut()
        .completion
        .open_for_test(vec![CompletionItem {
            label: "println!".to_string(),
            kind: Some(CompletionItemKind::Function),
            detail: Some("macro_rules!".to_string()),
            documentation: Some(Documentation::String("Writes to stdout.".to_string())),
            ..Default::default()
        }]);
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
    let mut app = App::with_viewport(source, 80, 24, false, "src/main.rs".to_string(), ui_rx);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    let read_start = source.find("    read").unwrap() + 4;
    app.active_viewport_mut().set_cursor_index(read_start + 4);
    app.active_document_mut().mode = Mode::Insert;
    app.active_document_mut()
        .completion
        .open_for_test(vec![CompletionItem {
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
        }]);

    app.accept_selected_completion();
    let mut text = String::new();
    app.active_document().tree().get_text(&mut text);
    assert_eq!(
        text,
        "use std::io::Read;\nuse std::fs;\n\nfn main() {\n    read_to_string\n}\n"
    );

    app.undo();
    text.clear();
    app.active_document().tree().get_text(&mut text);
    assert_eq!(text, source);
}

#[test]
fn selecting_cached_completion_clears_stale_pending_resolve() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let mut app = App::with_viewport(
        "fn main() {}\n",
        80,
        24,
        true,
        "src/main.rs".to_string(),
        ui_rx,
    );
    app.lsp.attach_channel_for_test(lsp_tx);
    app.lsp.set_capabilities_for_test(ServerCapabilities {
        completion_provider: Some(gen_lsp_types::CompletionOptions {
            resolve_provider: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    });
    app.active_document_mut().completion.open_for_test(vec![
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
    ]);

    app.request_resolve_selected_completion();
    let _ = lsp_rx.try_recv().unwrap();
    app.active_document_mut()
        .completion
        .set_selected_for_test(1);
    app.request_resolve_selected_completion();
    assert!(app.active_document().completion.is_open());
    assert!(
        app.active_document()
            .completion
            .pending_resolve_idx()
            .is_none()
    );
    assert!(
        app.active_document()
            .completion
            .resolved_indices()
            .is_some_and(|r| r.contains(&1))
    );
    assert!(!app.active_document().completion.has_resolve_started_at());
    assert!(matches!(
        lsp_rx.try_recv().unwrap(),
        ToLspMessage::Cancel(LspRequestKind::CompletionResolve)
    ));
}

#[test]
fn handle_resize_on_trailing_newline_does_not_loop_or_pad_empty_lines() {
    let (_tx, rx) = mpsc::channel();
    let mut app = App::with_viewport("hello\n", 20, 5, true, "test.txt".to_string(), rx);
    let len = app.active_document().tree().get_tree_len();
    app.active_viewport_mut().set_cursor_index(len);
    app.handle_resize(15, 30);
    // "hello\n" has exactly 1 content line + 1 trailing empty line.
    assert_eq!(app.active_viewport().render_lines().len(), 2);
}

#[test]
fn insert_left_from_after_empty_line_does_not_panic() {
    let (_tx, rx) = mpsc::channel();
    let mut app = App::with_viewport("\nabc", 20, 10, false, "test.txt".to_string(), rx);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.active_document_mut().mode = Mode::Insert;
    app.active_viewport_mut().set_row_column_for_test(1, 0);
    app.active_viewport_mut().set_line_column_for_test(0);
    app.active_viewport_mut().set_cursor_index(1);
    app.handle_key_event(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    assert_eq!(app.active_viewport().cursor_index(), 0);
    assert_eq!(app.active_viewport().row_number(), 0);
}

#[test]
fn zero_width_diagnostic_on_multibyte_char_snaps_to_char_boundary() {
    let (_tx, rx) = mpsc::channel();
    let mut app = App::with_viewport("🦀ok", 20, 10, false, "test.rs".to_string(), rx);
    let uri = app.active_document().lsp.uri().cloned().unwrap();
    app.handle_lsp_diagnostics(
        &uri,
        None,
        vec![Diagnostic {
            range: LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 0)),
            severity: Some(DiagnosticSeverity::Error),
            message: gen_lsp_types::Message::String("err".to_string()),
            ..Default::default()
        }],
    );
    let tree = app.active_document().tree();
    let ranges = app
        .active_document()
        .diagnostics
        .visible_ranges(0, tree.get_tree_len(), tree);
    assert_eq!(ranges.len(), 1);
    assert_eq!(ranges[0].1, 0..4);
    assert!(
        app.active_viewport()
            .window_text()
            .is_char_boundary(ranges[0].1.end)
    );
}

#[test]
fn move_down_scrolled_near_eof_does_not_panic() {
    let content = {
        use std::fmt::Write as _;
        let mut s = String::with_capacity(25 * 7);
        for i in 0..25 {
            // INTENTIONAL: writing to String is infallible.
            let _ = writeln!(s, "line{i}");
        }
        s
    };
    let (_tx, rx) = mpsc::channel();
    let mut app = App::with_viewport(&content, 40, 10, false, "test.txt".to_string(), rx);
    // Simulate scrolled viewport where remaining render_lines < window_height.
    while app.active_viewport().render_lines().len() < 25
        && app.active_document().has_more_hard_lines()
    {
        app.active_document_mut().request_more_lines();
    }
    let pos = app.active_viewport().render_lines().len() - 5;
    app.active_viewport_mut().set_top_pos_for_test(pos);
    app.active_viewport_mut().set_row_column_for_test(4, 0);
    let doc = app.active_document_mut();
    let (viewport, tree) = doc.viewport_and_tree_mut();
    viewport.move_down(tree, CursorMode::Normal);
    assert_eq!(app.active_viewport().row_number(), 4);
}

#[test]
fn noop_insert_and_delete_do_not_desync_undo_states() {
    let mut app = test_app();
    app.insert(0, "hello");
    assert_eq!(app.active_document().undo_len(), 1);
    app.insert(5, "");
    app.delete(5, 3);
    app.delete(0, 0);
    assert_eq!(app.active_document().undo_len(), 1);
    app.undo();
    let mut text = String::new();
    app.active_document().tree().get_text(&mut text);
    assert_eq!(text, "");
}

#[test]
fn save_file_empty_path_errors_and_exiting_does_not_quit() {
    let (_tx, rx) = mpsc::channel();
    let mut app = App::with_viewport("hi", 40, 10, false, String::new(), rx);
    assert!(app.save_file().is_err());

    app.active_document_mut().mode = Mode::Exiting;
    app.handle_key_event(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    assert!(!app.exit);
    assert!(matches!(app.active_document().mode, Mode::Normal));
    assert!(app.active_document().lsp_status_message.is_some());

    app.active_document_mut().mode = Mode::Exiting;
    app.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(app.active_document().mode, Mode::Normal));
}

#[test]
fn single_segment_wrap_marks_line_independent() {
    let (_tx, rx) = mpsc::channel();
    // 2-column wide char with window_width = 1 produces a single wrapped segment.
    let mut app = App::with_viewport("🦀", 1, 10, true, "test.txt".to_string(), rx);
    app.active_document_mut().compute_line_starts_with_wrap();
    assert_eq!(app.active_viewport().render_lines().len(), 1);
    assert!(matches!(
        app.active_viewport().render_lines()[0].line_type,
        LineType::Independent
    ));
}

#[test]
fn stale_lsp_completion_and_failure_events_are_ignored() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let mut app = App::with_viewport(
        "fn main() {\n    p\n}\n",
        80,
        24,
        false,
        "src/main.rs".to_string(),
        ui_rx,
    );
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.active_document_mut().mode = Mode::Insert;
    app.active_viewport_mut()
        .set_cursor_index("fn main() {\n    p".len());
    app.active_document_mut()
        .completion
        .begin_fetch(CompletionTriggerSource::Manual);
    app.lsp
        .insert_pending_request_for_test(LspRequestKind::Completion, 10);

    let stale_items = vec![CompletionItem {
        label: "stale".to_string(),
        ..Default::default()
    }];
    app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::Completions {
        token: 9,
        items: stale_items,
        is_incomplete: false,
    })))
    .unwrap();
    assert!(app.active_document().completion.is_pending());

    app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::RequestFailed {
        token: 9,
        kind: LspRequestKind::Completion,
        message: "old failure".to_string(),
    })))
    .unwrap();
    assert!(app.active_document().completion.is_pending());
    assert!(app.active_document().lsp_status_message.is_none());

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
    app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::Completions {
        token: 10,
        items: fresh_items,
        is_incomplete: false,
    })))
    .unwrap();
    assert!(app.active_document().completion.is_open());
    assert_eq!(
        app.active_document().completion.items().map(<[_]>::len),
        Some(2)
    );
    assert_eq!(app.active_document().completion.selected_index(), Some(0));
}

#[test]
fn completion_refresh_preserves_selection_and_does_not_mix_resolved_items() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let mut app = App::with_viewport(
        "fn main() {\n    \n}\n",
        80,
        24,
        false,
        "src/main.rs".to_string(),
        ui_rx,
    );
    app.active_document_mut().mode = Mode::Insert;
    app.active_viewport_mut()
        .set_cursor_index("fn main() {\n    ".len());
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
    let mut pane =
        FloatingPane::new_read_only("Docs", crate::text::ReadOnlyText::new(""), 40, 10, true);
    pane.view.cursor.index = 3;
    pane.view.top_line = 2;
    app.active_document_mut()
        .completion
        .open_configured_for_test(
            vec![
                CompletionItem {
                    label: "alpha".to_string(),
                    ..Default::default()
                },
                resolved_a,
            ],
            1,
            true,
            false,
            pane,
        );
    app.active_document_mut()
        .completion
        .set_resolved_indices_for_test(HashSet::from([1]));
    app.lsp
        .insert_pending_request_for_test(LspRequestKind::Completion, 21);
    app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::Completions {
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
    })))
    .unwrap();
    assert!(app.active_document().completion.is_open());
    assert_eq!(app.active_document().completion.selected_index(), Some(2));
    let pane = app.active_document().completion.doc_pane().unwrap();
    assert_eq!(pane.view.cursor.index, 3);
    assert_eq!(pane.view.top_line, 2);
    let items = app.active_document().completion.items().unwrap();
    assert!(
        items[1].detail.is_none(),
        "unresolved item with different data must not inherit another item's docs"
    );
    let resolved = app.active_document().completion.resolved_indices().unwrap();
    assert!(!resolved.contains(&1));
    assert_eq!(items[2].detail.as_deref(), Some("resolved docs"));
    assert!(resolved.contains(&2));
}

#[test]
fn horizontal_scrolling_clamps_visible_column_and_handles_short_lines() {
    let (_tx, rx) = mpsc::channel();
    let mut app = App::with_viewport(
        "abcdefghijklmnopqrstuvwxyz",
        10,
        10,
        false,
        "test.txt".to_string(),
        rx,
    );
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.active_viewport_mut().set_line_column_for_test(20);
    app.active_viewport_mut()
        .compute_new_horizontal_start_line();
    assert!(
        app.active_viewport().column_number() <= app.active_viewport().width().saturating_sub(1)
    );
    assert_eq!(
        app.active_viewport().start_of_line() + app.active_viewport().column_number(),
        20
    );

    // A stale start_of_line wider than the line must not underflow.
    app.active_viewport_mut().set_line_column_for_test(0);
    app.active_viewport_mut().set_start_of_line_for_test(100);
    app.active_viewport_mut().set_row_column_for_test(0, 0);
    app.active_viewport_mut().compute_index_from_row_and_col();
    assert_eq!(app.active_viewport().cursor_index(), 0);
    assert_eq!(app.active_viewport().line_column(), 0);

    let (_tx2, rx2) = mpsc::channel();
    let mut wrap_app = App::with_viewport(
        "abcdefghijklmnopqrstuvwxyz",
        5,
        10,
        true,
        "test.txt".to_string(),
        rx2,
    );
    wrap_app
        .active_document_mut()
        .compute_line_starts_with_wrap();
    wrap_app.active_viewport_mut().set_line_column_for_test(12);
    wrap_app
        .active_viewport_mut()
        .compute_new_horizontal_start_line();
    assert_eq!(wrap_app.active_viewport().column_number(), 4);
}

#[test]
fn syntax_reparse_uses_real_edit_points() {
    let (_tx, rx) = mpsc::channel();
    let mut app = App::with_viewport(
        "fn main() {\n}\n",
        80,
        24,
        false,
        "src/main.rs".to_string(),
        rx,
    );
    app.active_document_mut().compute_line_starts_with_no_wrap();
    let insert_at = "fn main() {\n".len();
    app.insert(insert_at, "    let x = 1;\n");
    assert!(
        !app.active_document().syntax().unwrap().has_parse_error(),
        "tree-sitter edit points should keep the tree valid"
    );
}

#[test]
fn grapheme_movement_wide_chars_and_crlf_backspace() {
    let (_tx, rx) = mpsc::channel();
    let mut app = App::with_viewport("e\u{301}x", 20, 10, false, "test.txt".to_string(), rx);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.active_document_mut().mode = Mode::Insert;
    app.active_viewport_mut().set_cursor_index(3); // after "e\u{301}", before "x"
    let doc = app.active_document_mut();
    let (viewport, tree) = doc.viewport_and_tree_mut();
    viewport.compute_position_from_index_due_to_insertion(tree);
    viewport.move_left(tree);
    assert_eq!(app.active_viewport().cursor_index(), 0);
    assert_eq!(app.active_viewport().line_column(), 0);
    let doc = app.active_document_mut();
    let (viewport, tree) = doc.viewport_and_tree_mut();
    viewport.move_right(tree);
    assert_eq!(app.active_viewport().cursor_index(), 3);
    assert_eq!(app.active_viewport().line_column(), 1);

    let (_tx2, rx2) = mpsc::channel();
    let mut wide = App::with_viewport("🦀", 20, 10, false, "test.txt".to_string(), rx2);
    wide.active_document_mut()
        .compute_line_starts_with_no_wrap();
    wide.handle_key_event(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
    assert_eq!(wide.active_viewport().cursor_index(), 0);
    assert_eq!(wide.active_viewport().line_column(), 0);

    let (_tx3, rx3) = mpsc::channel();
    let mut crlf = App::with_viewport("a\r\nb", 20, 10, false, "test.txt".to_string(), rx3);
    crlf.active_document_mut()
        .compute_line_starts_with_no_wrap();
    crlf.active_document_mut().mode = Mode::Insert;
    crlf.active_viewport_mut().set_cursor_index(3); // start of line "b"
    crlf.handle_insert_backspace();
    let mut text = String::new();
    crlf.active_document().tree().get_text(&mut text);
    assert_eq!(text, "ab");
    assert_eq!(crlf.active_viewport().cursor_index(), 1);
}

#[test]
fn vim_paste_visual_delete_and_repeat_keys() {
    let (_tx, rx) = mpsc::channel();
    let mut app = App::with_viewport("ab", 20, 10, false, "test.txt".to_string(), rx);
    app.set_fs(crate::fs::MemoryFs::new());
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.active_document_mut().yank_buffer = "X".to_string();
    app.active_document_mut().yank_is_linewise = false;
    press_key(&mut app, KeyCode::Char('p'));
    let mut text = String::new();
    app.active_document().tree().get_text(&mut text);
    assert_eq!(text, "aXb");

    // Visual delete yanks the selection and leaves Normal cursor on a valid grapheme.
    let (_tx2, rx2) = mpsc::channel();
    let mut visual = App::with_viewport("ab", 20, 10, false, String::new(), rx2);
    visual
        .active_document_mut()
        .compute_line_starts_with_no_wrap();
    visual.active_viewport_mut().set_cursor_index(1);
    visual.active_viewport_mut().set_visual_anchor(Some(1));
    visual.active_document_mut().mode = Mode::Visual;
    press_key(&mut visual, KeyCode::Char('d'));
    let mut text = String::new();
    visual.active_document().tree().get_text(&mut text);
    assert_eq!(text, "a");
    assert_eq!(visual.active_document().yank_buffer, "b");
    assert_eq!(visual.active_viewport().cursor_index(), 0);

    // Linewise yy/p inserts a new line after the current line.
    let (_tx3, rx3) = mpsc::channel();
    let mut linewise = App::with_viewport(
        "one\ntwo\nthree\n",
        20,
        10,
        false,
        "test.txt".to_string(),
        rx3,
    );
    linewise.set_fs(crate::fs::MemoryFs::new());
    linewise
        .active_document_mut()
        .compute_line_starts_with_no_wrap();
    press_key(&mut linewise, KeyCode::Char('y'));
    press_key(&mut linewise, KeyCode::Char('y'));
    press_key(&mut linewise, KeyCode::Char('p'));
    let mut text = String::new();
    linewise.active_document().tree().get_text(&mut text);
    assert_eq!(text, "one\none\ntwo\nthree\n");

    // dd on the last line removes it and clamps the Normal cursor.
    let (_tx4, rx4) = mpsc::channel();
    let mut last = App::with_viewport("a\nb", 20, 10, false, "test.txt".to_string(), rx4);
    last.set_fs(crate::fs::MemoryFs::new());
    last.active_document_mut()
        .compute_line_starts_with_no_wrap();
    last.active_viewport_mut().set_cursor_index(2);
    {
        let doc = last.active_document_mut();
        let (viewport, tree) = doc.viewport_and_tree_mut();
        viewport.compute_position_from_index_due_to_insertion(tree);
    }
    press_key(&mut last, KeyCode::Char('d'));
    press_key(&mut last, KeyCode::Char('d'));
    let mut text = String::new();
    last.active_document().tree().get_text(&mut text);
    assert_eq!(text, "a");
    assert_eq!(last.active_viewport().cursor_index(), 0);

    // Repeat key events are processed in Insert mode.
    let (_tx5, rx5) = mpsc::channel();
    let mut repeat = App::with_viewport("", 20, 10, false, "test.txt".to_string(), rx5);
    repeat
        .active_document_mut()
        .compute_line_starts_with_no_wrap();
    repeat.active_document_mut().mode = Mode::Insert;
    let mut evt = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
    evt.kind = event::KeyEventKind::Repeat;
    repeat.handle_key_event(evt);
    let mut text = String::new();
    repeat.active_document().tree().get_text(&mut text);
    assert_eq!(text, "x");
}

#[test]
fn server_logs_are_capped_close_completion_cancels_and_formatting_detects_indent() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let mut app = App::with_viewport(
        "\tfn main() {}\n",
        80,
        24,
        false,
        "src/main.rs".to_string(),
        ui_rx,
    );
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.lsp.attach_channel_for_test(lsp_tx);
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
        app.lsp
            .push_log(format!("log {i}"), MessageType::Info, None);
    }
    assert_eq!(app.lsp.server_logs_len(), 100);
    assert_eq!(app.lsp.latest_log_message(), Some("log 149"));

    let options = app.detect_formatting_options();
    assert!(!options.insert_spaces);

    let (_t, rx_file) = mpsc::channel();
    let mut unsaved = App::with_viewport("  fn main() {}\n", 80, 24, false, String::new(), rx_file);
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
    let mut app = App::with_viewport(&content, 8, 4, true, "test.txt".to_string(), rx);
    app.active_document_mut().compute_line_starts_with_wrap();
    let full_render_lines = app.active_viewport().render_lines().len();
    assert!(full_render_lines > 100);

    app.active_viewport_mut().set_cursor_index(0);
    app.active_document_mut().mode = Mode::Insert;
    app.insert(0, "X");
    assert!(
        app.active_viewport().render_lines().len() <= 8,
        "refresh should cap wrap work to the viewport, got {}",
        app.active_viewport().render_lines().len()
    );

    app.active_document_mut().mode = Mode::Normal;
    app.active_viewport_mut().set_cursor_index(0);
    app.active_viewport_mut().set_row_column_for_test(2, 0);
    app.active_viewport_mut().set_top_pos_for_test(0);
    app.active_viewport_mut().set_hard_line_pos_for_test(0);
    app.active_viewport_mut().compute_index_from_row_and_col();
    for _ in 0..40 {
        let doc = app.active_document_mut();
        let (viewport, tree) = doc.viewport_and_tree_mut();
        viewport.move_down(tree, CursorMode::Normal);
        assert!(
            app.active_viewport().render_lines().len()
                <= app
                    .active_viewport()
                    .top_visible_line()
                    .pos_into_render_lines
                    + app.active_viewport().height()
                    + 4,
            "render lines should stay roughly viewport-sized while scrolling"
        );
        let mut text = String::new();
        app.active_document().tree().get_text(&mut text);
        assert!(text.starts_with('X'));
        assert_eq!(text.len(), content.len() + 1);
    }
    assert!(app.active_viewport().cursor_index() > 20);
}

#[test]
fn highlight_markdown_and_completion_filter_caches_reuse_and_invalidate() {
    let (_tx, rx) = mpsc::channel();
    let mut app = App::with_viewport(
        "fn main() {\n    let x = 1;\n}\n",
        80,
        24,
        false,
        "src/main.rs".to_string(),
        rx,
    );
    app.active_document_mut().compute_line_starts_with_no_wrap();
    let query_range = app
        .active_document()
        .query_range(app.active_document().visible_start_byte());
    let first_layer = app
        .active_document_mut()
        .highlight_visible_prepared(query_range.clone())
        .unwrap();
    let buf = app.render_to_buffer();
    assert!(buf.area.width > 0 && buf.area.height > 0);
    let second_layer = app
        .active_document_mut()
        .highlight_visible_prepared(query_range)
        .unwrap();
    assert!(
        std::rc::Rc::ptr_eq(&first_layer, &second_layer),
        "unchanged viewport should reuse cached highlight ranges"
    );

    app.insert(0, "// comment\n");
    let _ = app.render_to_buffer();
    let after_edit_range = app
        .active_document()
        .query_range(app.active_document().visible_start_byte());
    let after_edit_layer = app
        .active_document_mut()
        .highlight_visible_prepared(after_edit_range)
        .unwrap();
    assert!(
        !std::rc::Rc::ptr_eq(&first_layer, &after_edit_layer),
        "edit should invalidate cached highlight ranges"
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
    let mut session = CompletionSession::new();
    session.open_for_test(items);
    assert_eq!(session.refilter("pr"), CompletionEditOutcome::Refiltered);
    assert_eq!(session.filtered_indices(), Some([0].as_slice()));
}

#[test]
fn save_file_reports_write_failure_and_keeps_dirty_flag() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let (_tx, rx) = mpsc::channel();
    let mut app = App::with_viewport("hello", 40, 10, false, "/ws/nested/file.rs".to_string(), rx);
    app.set_fs(mem);
    app.active_document_mut().mark_dirty();
    assert!(app.save_file().is_err());
    assert!(app.active_document().is_dirty());
}

#[test]
fn insert_right_across_wrapped_lines_reaches_logical_end() {
    let content = "abcdefghij";
    let (_tx, rx) = mpsc::channel();
    let mut app = App::with_viewport(content, 4, 10, true, "test.txt".to_string(), rx);
    app.active_document_mut().compute_line_starts_with_wrap();
    app.active_document_mut().mode = Mode::Insert;
    app.active_viewport_mut().set_cursor_index(0);
    {
        let doc = app.active_document_mut();
        let (viewport, tree) = doc.viewport_and_tree_mut();
        viewport.compute_position_from_index_due_to_insertion(tree);
    }
    for _ in 0..content.len() + 4 {
        press_key(&mut app, KeyCode::Right);
    }
    assert_eq!(app.active_viewport().cursor_index(), content.len());
}

#[test]
fn init_screen_creates_and_opens_files() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let new_path = "/ws/new_file.txt";
    let existing_path = "/ws/existing.txt";
    mem.add_file(existing_path, "existing content\n");

    let (_tx, rx) = mpsc::channel();
    let mut app = App::new_init(80, 24, rx);
    app.set_fs(mem);
    assert!(app.init_screen().is_some());

    press_key(&mut app, KeyCode::Char('n'));
    for ch in new_path.chars() {
        press_key(&mut app, KeyCode::Char(ch));
    }
    press_key(&mut app, KeyCode::Enter);
    assert_eq!(app.editor().unwrap().len(), 1);
    assert_eq!(app.active_document().file_path, new_path);
    let mut text = String::new();
    app.active_document().tree().get_text(&mut text);
    assert_eq!(text, "");

    // Returning to the init screen and opening an existing file works too.
    let mem2 = crate::fs::MemoryFs::with_cwd("/ws");
    mem2.add_file(existing_path, "existing content\n");
    let (_tx2, rx2) = mpsc::channel();
    let mut app2 = App::new_init(80, 24, rx2);
    app2.set_fs(mem2);
    press_key(&mut app2, KeyCode::Char('o'));
    for ch in existing_path.chars() {
        press_key(&mut app2, KeyCode::Char(ch));
    }
    press_key(&mut app2, KeyCode::Enter);
    assert_eq!(app2.editor().unwrap().len(), 1);
    let mut text2 = String::new();
    app2.active_document().tree().get_text(&mut text2);
    assert_eq!(text2, "existing content\n");
}

#[test]
fn explorer_opens_files_in_tabs_and_tabs_can_switch_and_close() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let first = "/ws/a.txt";
    let second = "/ws/b.txt";
    mem.add_file(first, "aaa\n");
    mem.add_file(second, "bbb\n");

    let (_tx, rx) = mpsc::channel();
    let mut app = App::with_viewport("aaa\n", 80, 24, false, first.to_string(), rx);
    app.set_fs(mem);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.explorer.root = std::path::PathBuf::from("/ws");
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
    assert_eq!(app.editor().unwrap().len(), 2);
    assert_eq!(app.editor().unwrap().active_index(), 1);
    assert_eq!(app.active_document().file_path, second);

    // g t switches to the next tab, wrapping to the first.
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('t'));
    assert_eq!(app.editor().unwrap().active_index(), 0);
    assert_eq!(app.active_document().file_path, first);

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
    assert_eq!(app.editor().unwrap().len(), 1);
    assert_eq!(app.active_document().file_path, second);
}

#[test]
fn closing_dirty_tab_prompts_and_can_be_cancelled_or_discarded() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let first = "/ws/a.txt";
    let second = "/ws/b.txt";
    mem.add_file(first, "aaa\n");
    mem.add_file(second, "bbb\n");

    let (_tx, rx) = mpsc::channel();
    let mut app = App::with_viewport("aaa\n", 80, 24, false, first.to_string(), rx);
    app.set_fs(mem);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.open_file_in_tab(second, OpenMode::ExistingOnly)
        .unwrap();
    assert_eq!(app.editor().unwrap().len(), 2);
    app.active_document_mut().mark_dirty();

    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('c'));
    assert!(app.editor().unwrap().close_tab_confirm());
    press_key(&mut app, KeyCode::Esc);
    assert!(!app.editor().unwrap().close_tab_confirm());
    assert_eq!(app.editor().unwrap().len(), 2);

    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('c'));
    press_key(&mut app, KeyCode::Char('n'));
    assert!(!app.editor().unwrap().close_tab_confirm());
    assert_eq!(app.editor().unwrap().len(), 1);
    assert_eq!(app.active_document().file_path, first);
}

#[test]
fn init_screen_space_e_opens_explorer_sidebar_and_can_open_file() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    mem.add_file("/ws/from_explorer.txt", "explorer content\n");

    let (_tx, rx) = mpsc::channel();
    let mut app = App::new_init(80, 24, rx);
    app.set_fs(mem);
    app.explorer.root = std::path::PathBuf::from("/ws");
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('e'));
    assert!(app.explorer.open);
    assert!(app.init_screen().is_some());

    // Esc closes the sidebar and returns to the init screen.
    press_key(&mut app, KeyCode::Esc);
    assert!(!app.explorer.open);
    assert!(app.init_screen().is_some());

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
    assert_eq!(app.editor().unwrap().len(), 1);
    assert!(!app.explorer.open);
    let mut text = String::new();
    app.active_document().tree().get_text(&mut text);
    assert_eq!(text, "explorer content\n");
}

#[test]
fn goto_definition_and_hover_requests_and_handlers() {
    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let content = "fn foo() {}\nfn main() {\n    foo();\n}\n";
    let mut app = App::with_viewport(content, 80, 24, false, "src/main.rs".to_string(), ui_rx);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.lsp.attach_channel_for_test(lsp_tx);
    app.lsp_did_open();
    let _ = lsp_rx.try_recv().unwrap(); // didOpen

    // Put the cursor on `foo` in `foo();`.
    app.active_viewport_mut()
        .set_cursor_index(content.find("foo();").unwrap());
    {
        let doc = app.active_document_mut();
        let (viewport, tree) = doc.viewport_and_tree_mut();
        viewport.compute_position_from_index_due_to_insertion(tree);
    }

    // gd sends textDocument/definition at the cursor.
    press_key(&mut app, KeyCode::Char('g'));
    assert_eq!(
        app.active_document().input.pending_operator(),
        Some(PendingOperator::Goto { count: None })
    );
    press_key(&mut app, KeyCode::Char('d'));
    assert_eq!(app.active_document().input.pending_operator(), None);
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
    let doc_uri = app.active_document().lsp.uri().cloned().unwrap();
    app.handle_lsp_definition(&[Location::new(
        doc_uri,
        LspRange::new(LspPosition::new(0, 3), LspPosition::new(0, 6)),
    )]);
    assert_eq!(app.active_viewport().cursor_index(), 3);
    assert!(app.active_document().lsp_status_message.is_none());

    // An empty result reports that no definition was found.
    app.handle_lsp_definition(&[]);
    assert_eq!(
        app.active_document()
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
    assert!(app.active_document().lsp_status_message.is_none());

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
        app.active_document()
            .lsp_status_message
            .as_ref()
            .map(|(m, _)| m.as_str()),
        Some("No documentation available")
    );

    // Unsupported capabilities prevent requests.
    app.lsp.set_capabilities_for_test(ServerCapabilities {
        definition_provider: Some(DefinitionProvider::Bool(false)),
        hover_provider: Some(HoverProvider::Bool(false)),
        ..Default::default()
    });
    app.active_document_mut().lsp_status_message = None;
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('d'));
    assert_eq!(
        app.active_document()
            .lsp_status_message
            .as_ref()
            .map(|(m, _)| m.as_str()),
        Some("Definition not supported by server")
    );
    press_key(&mut app, KeyCode::Char('K'));
    assert_eq!(
        app.active_document()
            .lsp_status_message
            .as_ref()
            .map(|(m, _)| m.as_str()),
        Some("Documentation not supported by server")
    );
    assert!(lsp_rx.try_recv().is_err());
}

#[test]
fn goto_definition_opens_other_file_in_tab_and_jumps() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let first = "/ws/a.rs";
    let second = "/ws/b.rs";
    mem.add_file(first, "fn main() {\n    target();\n}\n");
    mem.add_file(second, "fn other() {}\nfn target() {\n    let x = 1;\n}\n");

    let (_ui_tx, ui_rx) = mpsc::channel();
    let mut app = App::with_viewport(
        "fn main() {\n    target();\n}\n",
        80,
        24,
        false,
        first.to_string(),
        ui_rx,
    );
    app.set_fs(mem);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    let second_uri = file_path_to_uri(second).unwrap();
    app.handle_lsp_definition(&[Location::new(
        second_uri,
        LspRange::new(LspPosition::new(1, 3), LspPosition::new(1, 9)),
    )]);

    assert_eq!(app.editor().unwrap().len(), 2);
    assert_eq!(app.editor().unwrap().active_index(), 1);
    assert_eq!(app.active_document().file_path, second);
    let mut text = String::new();
    app.active_document().tree().get_text(&mut text);
    assert_eq!(text, "fn other() {}\nfn target() {\n    let x = 1;\n}\n");
    // Line 1, character 3 is the `target` identifier in b.rs.
    assert_eq!(
        app.active_viewport().cursor_index(),
        text.find("target").unwrap()
    );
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
    let mut app = App::with_viewport(&content, 80, 24, false, "big.txt".to_string(), rx);
    app.active_document_mut().compute_line_starts_with_no_wrap();

    assert_eq!(app.editor_gutter_width(), 7);
    assert_eq!(app.active_viewport().width(), 80);

    press_key(&mut app, KeyCode::Char('G'));
    let buf = app.render_to_buffer();
    let (gutter_rect, _) = app.rendered_editor_rects(buf.area);
    let gutter: Vec<String> = (gutter_rect.y..gutter_rect.bottom())
        .map(|y| {
            (gutter_rect.x..gutter_rect.right())
                .map(|x| buf[(x, y)].symbol())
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
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let path = "/ws/big.rs";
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
    mem.add_file(path, content);

    let (_tx, rx) = mpsc::channel();
    let mut app = App::new_init(100, 24, rx);
    app.set_fs(mem);
    app.open_file_in_tab(path, OpenMode::ExistingOnly).unwrap();

    // Recomputing line starts must be idempotent; the gutter resize performed
    // while opening must not leave a duplicated wrapped layout behind.
    let render_lines = app.active_viewport().render_lines().len();
    app.active_document_mut().refresh_window();
    assert_eq!(app.active_viewport().render_lines().len(), render_lines);

    for _ in 0..1000 {
        press_key(&mut app, KeyCode::Char('j'));
    }

    let top_line = app
        .active_viewport()
        .top_visible_line()
        .hard_line_info
        .hard_line_no;
    let mut expected_line = String::new();
    app.active_document()
        .tree()
        .get_line_text(top_line, &mut expected_line);
    let expected_line = expected_line.trim_end_matches(['\r', '\n']);
    let buf = app.render_to_buffer();
    let (_, text_rect) = app.rendered_editor_rects(buf.area);
    let first_line: String = (text_rect.x..text_rect.right())
        .map(|x| buf[(x, text_rect.y)].symbol())
        .collect();
    assert_eq!(first_line.trim_end(), expected_line);
    assert!(
        (text_rect.x..text_rect.right()).any(|x| {
            let fg = buf[(x, text_rect.y)].fg;
            fg != ratatui::style::Color::Reset && fg != theme::TEXT
        }),
        "visible lines after a long scroll should keep syntax highlighting"
    );

    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('g'));
    assert_eq!(app.active_viewport().cursor_index(), 0);
    assert_eq!(
        app.active_viewport()
            .top_visible_line()
            .hard_line_info
            .hard_line_no,
        0
    );
}

#[test]
fn init_screen_space_e_accepts_shifted_or_repeated_key_events() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let (_tx, rx) = mpsc::channel();
    let mut app = App::new_init(80, 24, rx);
    app.set_fs(mem);
    app.explorer.root = std::path::PathBuf::from("/ws");

    app.handle_key_event(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::SHIFT));
    app.handle_key_event(KeyEvent::new(KeyCode::Char('E'), KeyModifiers::SHIFT));
    assert!(app.explorer.open);
    assert!(app.init_screen().is_some());

    app.handle_key_event(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::SHIFT));
    app.handle_key_event(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
    assert!(!app.explorer.open);
}

#[test]
fn normal_mode_o_opens_line_below_and_enters_insert() {
    let mut app = make_test_app("fn main() {");
    app.active_viewport_mut().set_cursor_index(0);
    {
        let doc = app.active_document_mut();
        let (viewport, tree) = doc.viewport_and_tree_mut();
        viewport.compute_position_from_index_due_to_insertion(tree);
    }

    press_key(&mut app, KeyCode::Char('o'));

    let mut text = String::new();
    app.active_document().tree().get_text(&mut text);
    assert_eq!(text, "fn main() {\n    ");
    assert_eq!(app.active_viewport().cursor_index(), text.len());
    assert!(matches!(app.active_document().mode, Mode::Insert));

    press_key(&mut app, KeyCode::Char('x'));
    text.clear();
    app.active_document().tree().get_text(&mut text);
    assert_eq!(text, "fn main() {\n    x");
}

#[test]
fn normal_mode_o_preserves_crlf_line_endings() {
    let mut app = make_test_app("one\r\ntwo");
    app.active_viewport_mut().set_cursor_index(0);
    {
        let doc = app.active_document_mut();
        let (viewport, tree) = doc.viewport_and_tree_mut();
        viewport.compute_position_from_index_due_to_insertion(tree);
    }

    press_key(&mut app, KeyCode::Char('o'));
    press_key(&mut app, KeyCode::Char('x'));

    let mut text = String::new();
    app.active_document().tree().get_text(&mut text);
    assert_eq!(text, "one\r\nx\r\ntwo");
    assert!(matches!(app.active_document().mode, Mode::Insert));
}

#[test]
fn visual_mode_o_swaps_selection_ends() {
    let mut app = make_test_app("hello");
    app.active_viewport_mut().set_cursor_index(0);
    {
        let doc = app.active_document_mut();
        let (viewport, tree) = doc.viewport_and_tree_mut();
        viewport.compute_position_from_index_due_to_insertion(tree);
    }
    press_key(&mut app, KeyCode::Char('v'));
    press_key(&mut app, KeyCode::Char('l'));
    press_key(&mut app, KeyCode::Char('l'));
    assert_eq!(app.active_viewport().cursor_index(), 2);
    assert_eq!(app.active_viewport().visual_anchor(), Some(0));

    press_key(&mut app, KeyCode::Char('o'));
    assert_eq!(app.active_viewport().cursor_index(), 0);
    assert_eq!(app.active_viewport().visual_anchor(), Some(2));
    assert_eq!(app.visual_selection_range(), Some(0..3));
    assert!(matches!(app.active_document().mode, Mode::Visual));

    // Moving right from the new active end shrinks the selection from the
    // left, just like in Neovim.
    press_key(&mut app, KeyCode::Char('l'));
    assert_eq!(app.active_viewport().cursor_index(), 1);
    assert_eq!(app.active_viewport().visual_anchor(), Some(2));
    assert_eq!(app.visual_selection_range(), Some(1..3));
}

fn press_key_mod(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
    app.handle_key_event(KeyEvent::new(code, modifiers));
}

fn press_ctrl_o(app: &mut App) {
    press_key_mod(app, KeyCode::Char('o'), KeyModifiers::CONTROL);
}

fn press_ctrl_i(app: &mut App) {
    press_key_mod(app, KeyCode::Char('i'), KeyModifiers::CONTROL);
}

fn press_digits(app: &mut App, n: usize) {
    for ch in n.to_string().chars() {
        press_key(app, KeyCode::Char(ch));
    }
}

fn make_numbered_lines(count: usize) -> String {
    (0..count)
        .map(|i| format!("line_{i:03} content"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn jumplist_line_and_paragraph_motions_round_trip_with_head_save_and_tab() {
    let text = [
        "para one line 0",
        "para one line 1",
        "",
        "para two line 3",
        "para two line 4",
        "",
        "para three line 6",
        "para three line 7",
    ]
    .join("\n");
    let mut app = make_test_app(&text);

    // Jump to line 5 (4 + 1 -> 5gg -> hard line 4) from line 0 col 3.
    press_digits(&mut app, 3);
    press_key(&mut app, KeyCode::Char('l'));
    assert_eq!(app.active_document().current_hard_line(), 0);
    let start_offset = app.active_viewport().cursor_index();
    assert_eq!(start_offset, 3);

    press_digits(&mut app, 5);
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('g'));
    assert_eq!(app.active_document().current_hard_line(), 4);

    // Paragraph forward (`}`) -> blank line 5, then `G` -> line 7.
    press_key(&mut app, KeyCode::Char('}'));
    assert_eq!(app.active_document().current_hard_line(), 5);
    press_key(&mut app, KeyCode::Char('G'));
    assert_eq!(app.active_document().current_hard_line(), 7);

    // Move locally right before first Ctrl-o; head position must be preserved.
    press_digits(&mut app, 4);
    press_key(&mut app, KeyCode::Char('l'));
    let head_offset = app.active_viewport().cursor_index();
    assert_eq!(app.active_document().current_hard_line(), 7);

    // Walk backward with Ctrl-o.
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 5);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 4);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_viewport().cursor_index(), start_offset);

    // Walk forward alternating Ctrl-i and plain Tab back to saved head.
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 4);
    press_key(&mut app, KeyCode::Tab);
    assert_eq!(app.active_document().current_hard_line(), 5);
    press_ctrl_i(&mut app);
    assert_eq!(app.active_viewport().cursor_index(), head_offset);

    // Also verify `{` and `{n}G` and `gg` record origins.
    press_digits(&mut app, 2);
    press_key(&mut app, KeyCode::Char('G'));
    assert_eq!(app.active_document().current_hard_line(), 1);
    press_key(&mut app, KeyCode::Char('{'));
    assert_eq!(app.active_document().current_hard_line(), 0);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 1);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_viewport().cursor_index(), head_offset);
}

#[test]
fn jumplist_stack_truncates_forward_history_and_supports_counts_and_boundaries() {
    let mut app = make_test_app(&make_numbered_lines(30));

    // Empty jumplist: Ctrl-o and Ctrl-i / Tab are clean no-ops.
    let initial = app.active_viewport().cursor_index();
    press_ctrl_o(&mut app);
    assert_eq!(app.active_viewport().cursor_index(), initial);
    press_ctrl_i(&mut app);
    assert_eq!(app.active_viewport().cursor_index(), initial);
    press_key(&mut app, KeyCode::Tab);
    assert_eq!(app.active_viewport().cursor_index(), initial);

    // Build history: 0 -> 4 -> 9 -> 14 -> 19 -> 24.
    for one_based in [5, 10, 15, 20, 25] {
        press_digits(&mut app, one_based);
        press_key(&mut app, KeyCode::Char('g'));
        press_key(&mut app, KeyCode::Char('g'));
    }
    assert_eq!(app.active_document().current_hard_line(), 24);

    // 3<C-o> lands on line 9 (24 -> 19 -> 14 -> 9).
    press_digits(&mut app, 3);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 9);

    // 2<C-i> lands on line 19 (9 -> 14 -> 19).
    press_digits(&mut app, 2);
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 19);

    // 2<Tab> clamps at newest (24).
    press_digits(&mut app, 2);
    press_key(&mut app, KeyCode::Tab);
    assert_eq!(app.active_document().current_hard_line(), 24);

    // Ctrl-i at newest is a no-op.
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 24);

    // Large count clamps at oldest (0).
    press_digits(&mut app, 99);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 0);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 0);

    // Step forward twice (line 9), then make a new jump (line 28) -> truncates forward history.
    press_digits(&mut app, 2);
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 9);

    press_digits(&mut app, 29);
    press_key(&mut app, KeyCode::Char('G'));
    assert_eq!(app.active_document().current_hard_line(), 28);

    // Forward is now empty.
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 28);

    // Stepping back returns to 9 -> 4 -> 0.
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 9);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 4);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 0);
}

#[test]
fn jumplist_deduplicates_consecutive_same_line_and_caps_at_100_entries() {
    let mut app = make_test_app(&make_numbered_lines(120));

    // Consecutive same-line dedupe: line 0 -> line 5 (col 4) -> line 10,
    // step back to line 5 (col 4), move to col 2, jump to line 15, then verify
    // line 5 was updated in place without leaving a duplicate entry.
    press_digits(&mut app, 6);
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('g'));
    press_digits(&mut app, 4);
    press_key(&mut app, KeyCode::Char('l'));
    press_digits(&mut app, 11);
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('g'));
    // Go back to line 5 (still col 4), step back to 0 (no duplicate on line 5).
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 5);
    assert_eq!(app.active_viewport().line_column(), 4);
    // While at line 5, move to col 2 and jump to line 15 -> updates line 5 in place.
    press_key(&mut app, KeyCode::Char('0'));
    press_digits(&mut app, 2);
    press_key(&mut app, KeyCode::Char('l'));
    press_digits(&mut app, 16);
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('g'));
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 5);
    assert_eq!(app.active_viewport().line_column(), 2);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 0);

    // Capacity cap: 105 distinct line jumps keep the 100 most recent entries.
    let mut cap_app = make_test_app(&make_numbered_lines(120));
    for one_based in 2..=106 {
        press_digits(&mut cap_app, one_based);
        press_key(&mut cap_app, KeyCode::Char('g'));
        press_key(&mut cap_app, KeyCode::Char('g'));
    }
    assert_eq!(cap_app.active_document().current_hard_line(), 105);

    // Pressing Ctrl-o saves head (line 105) — evicting line 0 — so max backward depth is 99 steps.
    press_digits(&mut cap_app, 200);
    press_ctrl_o(&mut cap_app);
    // Recorded origins were lines 0..=104 (105 entries); saving head 105 drops oldest entries
    // so only 100 entries exist total (lines 6..=105).
    assert_eq!(cap_app.active_document().current_hard_line(), 6);
}

#[test]
fn jumplist_excludes_local_motions_and_noop_jumps() {
    let text = "alpha beta gamma delta\nsecond line here\nthird line here\nfourth line";
    let mut app = make_test_app(text);

    // No-op `gg` at line 0 col 0 does not record anything.
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('g'));

    // Local motions do not record anything.
    for code in [
        KeyCode::Char('l'),
        KeyCode::Char('h'),
        KeyCode::Char('w'),
        KeyCode::Char('b'),
        KeyCode::Char('e'),
        KeyCode::Char('W'),
        KeyCode::Char('B'),
        KeyCode::Char('E'),
        KeyCode::Char('$'),
        KeyCode::Char('^'),
        KeyCode::Char('0'),
        KeyCode::Char('j'),
        KeyCode::Char('k'),
    ] {
        press_key(&mut app, code);
    }
    // f/t find motions.
    press_key(&mut app, KeyCode::Char('f'));
    press_key(&mut app, KeyCode::Char('b'));
    press_key(&mut app, KeyCode::Char('t'));
    press_key(&mut app, KeyCode::Char('d'));
    // Half/full-page scrolling.
    press_key_mod(&mut app, KeyCode::Char('d'), KeyModifiers::CONTROL);
    press_key_mod(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
    press_key_mod(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
    press_key_mod(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);

    let after_local = app.active_viewport().cursor_index();
    press_ctrl_o(&mut app);
    assert_eq!(app.active_viewport().cursor_index(), after_local);

    // Jump to last line, then no-op `G` does not push duplicate/extra entry.
    press_key(&mut app, KeyCode::Char('G'));
    let last_line = app.active_document().current_hard_line();
    assert_eq!(last_line, 3);
    press_key(&mut app, KeyCode::Char('G'));
    press_ctrl_o(&mut app);
    assert_eq!(app.active_viewport().cursor_index(), after_local);
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().current_hard_line(), last_line);
}

#[test]
fn jumplist_scrolls_offscreen_and_clamps_utf8_for_wrapped_and_unwrapped_viewports() {
    let mut lines: Vec<String> = (0..80).map(|i| format!("row {i:02} filler text")).collect();
    lines[2] = "café 🦀 naïve".to_string();
    let content = lines.join("\n");

    for wrap in [false, true] {
        let (_ui_tx, ui_rx) = mpsc::channel();
        let mut app = App::with_viewport(&content, 16, 6, wrap, "utf8.rs".to_string(), ui_rx);
        if wrap {
            app.active_document_mut().compute_line_starts_with_wrap();
        } else {
            app.active_document_mut().compute_line_starts_with_no_wrap();
        }

        // Jump to line 2 ("café 🦀 naïve"), move right onto multi-byte char `🦀`.
        press_digits(&mut app, 3);
        press_key(&mut app, KeyCode::Char('g'));
        press_key(&mut app, KeyCode::Char('g'));
        press_digits(&mut app, 5);
        press_key(&mut app, KeyCode::Char('l'));
        let utf8_offset = app.active_viewport().cursor_index();
        assert_eq!(app.active_document().current_hard_line(), 2);

        // Jump far off-screen to bottom.
        press_key(&mut app, KeyCode::Char('G'));
        assert_eq!(app.active_document().current_hard_line(), 79);

        // Ctrl-o scrolls back so line 2 is visible and cursor is on valid UTF-8 boundary.
        press_ctrl_o(&mut app);
        assert_eq!(app.active_document().current_hard_line(), 2);
        assert_eq!(app.active_viewport().cursor_index(), utf8_offset);
        assert!(
            app.active_viewport().row_number() < app.active_viewport().height(),
            "cursor row must be visible (wrap={wrap})"
        );
        let mut full = String::new();
        app.active_document().tree().get_text(&mut full);
        assert!(full.is_char_boundary(app.active_viewport().cursor_index()));
    }
}

#[test]
fn jumplist_respects_insert_completion_and_overlay_focus_isolation() {
    let mut app = make_test_app("hello\nworld");
    press_key(&mut app, KeyCode::Char('G'));
    assert_eq!(app.active_document().current_hard_line(), 1);

    // Search prompt ignores Ctrl-o / Ctrl-i / Tab without navigating jump list.
    press_key(&mut app, KeyCode::Char('/'));
    assert_eq!(app.focus_target(), FocusTarget::EditorSearch);
    press_ctrl_o(&mut app);
    press_ctrl_i(&mut app);
    press_key(&mut app, KeyCode::Tab);
    assert_eq!(app.focus_target(), FocusTarget::EditorSearch);
    assert_eq!(app.active_document().current_hard_line(), 1);
    press_key(&mut app, KeyCode::Esc);

    // Help popup ignores Ctrl-o / Ctrl-i / Tab.
    press_key(&mut app, KeyCode::F(1));
    assert_eq!(app.focus_target(), FocusTarget::HelpPopup);
    press_ctrl_o(&mut app);
    assert_eq!(app.focus_target(), FocusTarget::HelpPopup);
    assert_eq!(app.active_document().current_hard_line(), 1);
    press_key(&mut app, KeyCode::Esc);

    // Hover popup ignores Ctrl-o / Ctrl-i / Tab.
    app.handle_lsp_hover(Some(Hover::new(
        Contents::MarkupContent(MarkupContent::new(
            MarkupKind::PlainText,
            "doc text".to_string(),
        )),
        None,
    )));
    assert_eq!(app.focus_target(), FocusTarget::HoverPopup);
    press_ctrl_o(&mut app);
    assert_eq!(app.focus_target(), FocusTarget::HoverPopup);
    assert_eq!(app.active_document().current_hard_line(), 1);
    press_key(&mut app, KeyCode::Esc);

    // Insert mode Tab still inserts indentation instead of jumping forward.
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 0);
    press_key(&mut app, KeyCode::Char('i'));
    press_key(&mut app, KeyCode::Tab);
    assert_eq!(app.active_document().current_hard_line(), 0);
    let mut text = String::new();
    app.active_document().tree().get_text(&mut text);
    assert!(
        text.starts_with("    hello"),
        "expected Insert Tab to indent, got {text:?}"
    );

    // Completion list Tab still accepts the selected completion.
    app.active_document_mut()
        .completion
        .open_for_test(vec![CompletionItem {
            label: "foobar".to_string(),
            ..Default::default()
        }]);
    assert_eq!(app.focus_target(), FocusTarget::CompletionList);
    press_key(&mut app, KeyCode::Tab);
    assert_eq!(app.active_document().current_hard_line(), 0);
    text.clear();
    app.active_document().tree().get_text(&mut text);
    assert!(
        text.contains("foobar"),
        "expected Completion Tab to accept item, got {text:?}"
    );

    // Help text documents C-o and C-i / Tab.
    let help = crate::render::decorations::help_read_only_text();
    assert!(help.text().contains("C-o"));
    assert!(help.text().contains("C-i"));
    assert!(help.text().contains("Tab"));
}

fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        press_key(app, KeyCode::Char(ch));
    }
}

#[test]
fn jumplist_records_forward_backward_and_repeated_searches() {
    let text = [
        "start line here",
        "needle one",
        "middle filler",
        "needle two",
        "end needle three",
    ]
    .join("\n");
    let mut app = make_test_app(&text);

    // Forward search `/` -> line 1.
    press_key(&mut app, KeyCode::Char('/'));
    type_text(&mut app, "needle");
    press_key(&mut app, KeyCode::Enter);
    assert_eq!(app.active_document().current_hard_line(), 1);

    // Repeat forward `n` -> line 3, then `n` -> line 4.
    press_key(&mut app, KeyCode::Char('n'));
    assert_eq!(app.active_document().current_hard_line(), 3);
    press_key(&mut app, KeyCode::Char('n'));
    assert_eq!(app.active_document().current_hard_line(), 4);

    // Repeat backward `N` -> line 3.
    press_key(&mut app, KeyCode::Char('N'));
    assert_eq!(app.active_document().current_hard_line(), 3);

    // Walk back through recorded search origins: 3 -> 4 -> 3 -> 1 -> 0.
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 4);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 3);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 1);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 0);

    // Walk forward with Ctrl-i and Tab.
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 1);
    press_key(&mut app, KeyCode::Tab);
    assert_eq!(app.active_document().current_hard_line(), 3);
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 4);
    press_key(&mut app, KeyCode::Tab);
    assert_eq!(app.active_document().current_hard_line(), 3);

    // Backward search `?` from line 0 wraps to line 4.
    let mut bwd_app = make_test_app(&text);
    press_key(&mut bwd_app, KeyCode::Char('?'));
    type_text(&mut bwd_app, "needle");
    press_key(&mut bwd_app, KeyCode::Enter);
    assert_eq!(bwd_app.active_document().current_hard_line(), 4);
    press_ctrl_o(&mut bwd_app);
    assert_eq!(bwd_app.active_document().current_hard_line(), 0);
    press_ctrl_i(&mut bwd_app);
    assert_eq!(bwd_app.active_document().current_hard_line(), 4);
}

#[test]
fn jumplist_records_diagnostic_and_error_navigation() {
    let text = make_numbered_lines(12);
    let mut app = make_test_app(&text);
    app.active_document_mut().diagnostics.replace(vec![
        make_diag(2, 0, 1, DiagnosticSeverity::Warning, "warn 2"),
        make_diag(5, 0, 1, DiagnosticSeverity::Error, "err 5"),
        make_diag(9, 0, 1, DiagnosticSeverity::Warning, "warn 9"),
    ]);

    // `]d` from line 0 -> line 2 (warn).
    press_key(&mut app, KeyCode::Char(']'));
    press_key(&mut app, KeyCode::Char('d'));
    assert_eq!(app.active_document().current_hard_line(), 2);

    // `]e` from line 2 -> line 5 (error).
    press_key(&mut app, KeyCode::Char(']'));
    press_key(&mut app, KeyCode::Char('e'));
    assert_eq!(app.active_document().current_hard_line(), 5);

    // `]d` from line 5 -> line 9 (warn).
    press_key(&mut app, KeyCode::Char(']'));
    press_key(&mut app, KeyCode::Char('d'));
    assert_eq!(app.active_document().current_hard_line(), 9);

    // `[d` from line 9 -> line 5.
    press_key(&mut app, KeyCode::Char('['));
    press_key(&mut app, KeyCode::Char('d'));
    assert_eq!(app.active_document().current_hard_line(), 5);

    // `[e` from line 5 wraps to the only error (same line -> no-op).
    press_key(&mut app, KeyCode::Char('['));
    press_key(&mut app, KeyCode::Char('e'));
    assert_eq!(app.active_document().current_hard_line(), 5);

    // Walk backward: 5 -> 9 -> 5 -> 2 -> 0.
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 9);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 5);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 2);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 0);

    // Step forward with Tab and Ctrl-i.
    press_key(&mut app, KeyCode::Tab);
    assert_eq!(app.active_document().current_hard_line(), 2);
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 5);
}

#[test]
fn jumplist_ignores_noop_search_and_diagnostic_jumps_and_dedupes_same_line() {
    let text = "alpha target alpha\nsecond line\nthird target line\n";
    let mut app = make_test_app(text);

    // Search with no match does not add an entry.
    press_key(&mut app, KeyCode::Char('/'));
    type_text(&mut app, "nonexistent");
    press_key(&mut app, KeyCode::Enter);
    assert_eq!(app.active_viewport().cursor_index(), 0);

    // Diagnostic jump with no diagnostics does not add an entry.
    press_key(&mut app, KeyCode::Char(']'));
    press_key(&mut app, KeyCode::Char('d'));
    assert_eq!(app.active_viewport().cursor_index(), 0);

    // Move to line 2 and search for only occurrence on line 2 (`third`): match is at current offset -> no-op.
    press_digits(&mut app, 3);
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('g'));
    let line2_start = app.active_viewport().cursor_index();
    press_key(&mut app, KeyCode::Char('/'));
    type_text(&mut app, "third");
    press_key(&mut app, KeyCode::Enter);
    assert_eq!(app.active_viewport().cursor_index(), line2_start);

    // Only origin line 0 should be in the jump list.
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 0);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 0);

    // Consecutive same-line search jumps deduplicate on line 0:
    // Start at line 0 col 0, search "alpha" (finds col 13 on same line 0), then search "third" (line 2).
    let mut dedupe_app = make_test_app(text);
    press_key(&mut dedupe_app, KeyCode::Char('/'));
    type_text(&mut dedupe_app, "alpha");
    press_key(&mut dedupe_app, KeyCode::Enter);
    assert_eq!(dedupe_app.active_document().current_hard_line(), 0);
    let col_second_alpha = dedupe_app.active_viewport().line_column();
    assert!(col_second_alpha > 0);
    press_key(&mut dedupe_app, KeyCode::Char('/'));
    type_text(&mut dedupe_app, "third");
    press_key(&mut dedupe_app, KeyCode::Enter);
    assert_eq!(dedupe_app.active_document().current_hard_line(), 2);

    // Stepping back once returns to line 0 at the second jump's origin; another Ctrl-o is a no-op (no duplicate line 0 entry).
    press_ctrl_o(&mut dedupe_app);
    assert_eq!(dedupe_app.active_document().current_hard_line(), 0);
    assert_eq!(dedupe_app.active_viewport().line_column(), col_second_alpha);
    press_ctrl_o(&mut dedupe_app);
    assert_eq!(dedupe_app.active_document().current_hard_line(), 0);
    assert_eq!(dedupe_app.active_viewport().line_column(), col_second_alpha);

    // Single diagnostic at current cursor offset is a no-op.
    let mut diag_app = make_test_app("err line\nother line\n");
    diag_app
        .active_document_mut()
        .diagnostics
        .replace(vec![make_diag(
            0,
            0,
            1,
            DiagnosticSeverity::Error,
            "only error",
        )]);
    press_key(&mut diag_app, KeyCode::Char(']'));
    press_key(&mut diag_app, KeyCode::Char('d'));
    assert_eq!(diag_app.active_viewport().cursor_index(), 0);
    press_ctrl_o(&mut diag_app);
    assert_eq!(diag_app.active_viewport().cursor_index(), 0);

    // Jumping back and searching truncates forward history.
    press_key(&mut app, KeyCode::Char('/'));
    type_text(&mut app, "second");
    press_key(&mut app, KeyCode::Enter);
    assert_eq!(app.active_document().current_hard_line(), 1);
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 1);
}

fn deliver_definition(app: &mut App, locations: Vec<Location>) {
    let token = app.lsp.track_request_for_test(LspRequestKind::Definition);
    app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::Definition {
        token,
        locations,
    })))
    .unwrap();
}

#[test]
fn jumplist_records_same_and_cross_file_lsp_definition_and_ignores_invalid_responses() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let file_a = "/ws/a.rs";
    let file_b = "/ws/b.rs";
    let content_a = "fn call() {\n    local_fn();\n    remote_fn();\n}\nfn local_fn() {}\n";
    let content_b = "fn header() {}\nfn remote_fn() {\n    let x = 1;\n}\n";
    mem.add_file(file_a, content_a);
    mem.add_file(file_b, content_b);

    let (_ui_tx, ui_rx) = mpsc::channel();
    let mut app = App::with_viewport(content_a, 80, 24, false, file_a.to_string(), ui_rx);
    app.set_fs(mem);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    let uri_a = file_path_to_uri(file_a).unwrap();
    let uri_b = file_path_to_uri(file_b).unwrap();
    app.active_document_mut()
        .lsp
        .set_open_for_test(uri_a.clone(), 1);

    // Move to line 1 col 4 (`local_fn()`) via local motions so line 0 is not recorded.
    press_key(&mut app, KeyCode::Char('j'));
    press_digits(&mut app, 4);
    press_key(&mut app, KeyCode::Char('l'));
    let call_site_offset = app.active_viewport().cursor_index();
    assert_eq!(app.active_document().current_hard_line(), 1);

    // Empty, invalid URI, missing file, cancelled, stale token, and same-position gd are no-ops.
    deliver_definition(&mut app, vec![]);
    deliver_definition(
        &mut app,
        vec![Location::new(
            gen_lsp_types::Uri::from("not a valid uri"),
            LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 0)),
        )],
    );
    deliver_definition(
        &mut app,
        vec![Location::new(
            file_path_to_uri("/ws/missing.rs").unwrap(),
            LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 0)),
        )],
    );
    let failed_token = app.lsp.track_request_for_test(LspRequestKind::Definition);
    app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::RequestFailed {
        token: failed_token,
        kind: LspRequestKind::Definition,
        message: "server error".to_string(),
    })))
    .unwrap();
    let cancelled_token = app.lsp.track_request_for_test(LspRequestKind::Definition);
    app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::RequestCancelled {
        token: cancelled_token,
        kind: LspRequestKind::Definition,
    })))
    .unwrap();
    let stale_token = app.lsp.track_request_for_test(LspRequestKind::Definition) + 999;
    app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::Definition {
        token: stale_token,
        locations: vec![Location::new(
            uri_b.clone(),
            LspRange::new(LspPosition::new(1, 3), LspPosition::new(1, 12)),
        )],
    })))
    .unwrap();
    // Same-position definition.
    deliver_definition(
        &mut app,
        vec![Location::new(
            uri_a.clone(),
            LspRange::new(LspPosition::new(1, 4), LspPosition::new(1, 4)),
        )],
    );
    // None of the above should have recorded an entry.
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().file_path, file_a);
    assert_eq!(app.active_viewport().cursor_index(), call_site_offset);

    // Same-file gd to line 4 col 3 (`local_fn`).
    deliver_definition(
        &mut app,
        vec![Location::new(
            uri_a.clone(),
            LspRange::new(LspPosition::new(4, 3), LspPosition::new(4, 11)),
        )],
    );
    assert_eq!(app.active_document().file_path, file_a);
    assert_eq!(app.active_document().current_hard_line(), 4);

    // Cross-file gd opening b.rs at line 1 col 3 (`remote_fn`).
    deliver_definition(
        &mut app,
        vec![Location::new(
            uri_b,
            LspRange::new(LspPosition::new(1, 3), LspPosition::new(1, 12)),
        )],
    );
    assert_eq!(app.editor().unwrap().len(), 2);
    assert_eq!(app.active_document().file_path, file_b);
    assert_eq!(app.active_document().current_hard_line(), 1);
    let remote_offset = app.active_viewport().cursor_index();

    // Ctrl-o switches back to a.rs line 4, then line 1 call site.
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().file_path, file_a);
    assert_eq!(app.active_document().current_hard_line(), 4);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().file_path, file_a);
    assert_eq!(app.active_viewport().cursor_index(), call_site_offset);

    // Ctrl-i / Tab step forward back into b.rs without duplicating entries.
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().file_path, file_a);
    assert_eq!(app.active_document().current_hard_line(), 4);
    press_key(&mut app, KeyCode::Tab);
    assert_eq!(app.active_document().file_path, file_b);
    assert_eq!(app.active_viewport().cursor_index(), remote_offset);

    // Cross-file gd switching to an already-open tab (a.rs) records b.rs origin.
    deliver_definition(
        &mut app,
        vec![Location::new(
            uri_a,
            LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 2)),
        )],
    );
    assert_eq!(app.active_document().file_path, file_a);
    assert_eq!(app.active_document().current_hard_line(), 0);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().file_path, file_b);
    assert_eq!(app.active_viewport().cursor_index(), remote_offset);

    // Explicit gt / gT tab switches and explorer opens do NOT record jumps.
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('t'));
    assert_eq!(app.active_document().file_path, file_a);
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('T'));
    assert_eq!(app.active_document().file_path, file_b);
    press_key(&mut app, KeyCode::Char(' '));
    press_key(&mut app, KeyCode::Char('e'));
    assert_eq!(app.focus_target(), FocusTarget::Explorer);
    press_key(&mut app, KeyCode::Esc);

    // Ctrl-i still goes straight back to a.rs line 0.
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().file_path, file_a);
    assert_eq!(app.active_document().current_hard_line(), 0);
}

#[test]
fn jumplist_reopens_closed_tab_and_rebinds_manually_reopened_tab_by_identity() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let file_a = "/ws/a.rs";
    let file_b = "/ws/b.rs";
    let content_a = "line0\nline1\nline2 target\nline3\n";
    let content_b = "b0\nb1\nb2\n";
    mem.add_file(file_a, content_a);
    mem.add_file(file_b, content_b);

    let (_ui_tx, ui_rx) = mpsc::channel();
    let mut app = App::with_viewport(content_a, 80, 24, false, file_a.to_string(), ui_rx);
    app.set_fs(mem);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    let uri_b = file_path_to_uri(file_b).unwrap();

    // Jump from a.rs line 2 col 6 -> b.rs line 1 col 0.
    press_digits(&mut app, 3);
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('g'));
    press_digits(&mut app, 6);
    press_key(&mut app, KeyCode::Char('l'));
    let a_offset = app.active_viewport().cursor_index();
    deliver_definition(
        &mut app,
        vec![Location::new(
            uri_b,
            LspRange::new(LspPosition::new(1, 0), LspPosition::new(1, 1)),
        )],
    );
    assert_eq!(app.active_document().file_path, file_b);

    // Switch back to a.rs and close it (leaving only b.rs open).
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('T'));
    assert_eq!(app.active_document().file_path, file_a);
    app.close_current_tab();
    assert_eq!(app.editor().unwrap().len(), 1);
    assert_eq!(app.active_document().file_path, file_b);

    // Ctrl-o reopens a.rs from disk (ExistingOnly) and restores line 2 col 6.
    press_ctrl_o(&mut app);
    assert_eq!(app.editor().unwrap().len(), 2);
    assert_eq!(app.active_document().file_path, file_a);
    assert_eq!(app.active_viewport().cursor_index(), a_offset);

    // Ctrl-i returns to b.rs line 1.
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().file_path, file_b);
    assert_eq!(app.active_document().current_hard_line(), 1);

    // Close a.rs, manually reopen a.rs (new BufferId), switch back to b.rs,
    // and verify Ctrl-o reuses the existing tab instead of opening a duplicate.
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('t'));
    assert_eq!(app.active_document().file_path, file_a);
    app.close_current_tab();
    app.open_file_in_tab(file_a, OpenMode::ExistingOnly)
        .unwrap();
    let reopened_id = app.active_document().id();
    // Move to line 0 on the reopened tab, then switch to b.rs.
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('T'));
    assert_eq!(app.active_document().file_path, file_b);
    assert_eq!(app.editor().unwrap().len(), 2);

    press_ctrl_o(&mut app);
    assert_eq!(app.editor().unwrap().len(), 2);
    assert_eq!(app.active_document().file_path, file_a);
    assert_eq!(app.active_document().id(), reopened_id);
    assert_eq!(app.active_viewport().cursor_index(), a_offset);
}

#[test]
fn jumplist_skips_deleted_and_closed_unnamed_entries_and_resets_when_all_tabs_close() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let file_a = "/ws/a.rs";
    let file_del = "/ws/deleted.rs";
    let file_b = "/ws/b.rs";
    mem.add_file(file_a, "a0\na1\na2\n");
    mem.add_file(file_del, "d0\nd1\n");
    mem.add_file(file_b, "b0\nb1\nb2\n");

    let (_ui_tx, ui_rx) = mpsc::channel();
    // Start in an unnamed buffer (empty file_path).
    let mut app = App::with_viewport("u0\nu1\nu2\n", 80, 24, false, String::new(), ui_rx);
    app.set_fs(mem);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    let uri_a = file_path_to_uri(file_a).unwrap();
    let uri_del = file_path_to_uri(file_del).unwrap();
    let uri_b = file_path_to_uri(file_b).unwrap();

    // Chain: unnamed line 1 -> a.rs line 2 -> deleted.rs line 1 -> b.rs line 0.
    press_digits(&mut app, 2);
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('g'));
    deliver_definition(
        &mut app,
        vec![Location::new(
            uri_a.clone(),
            LspRange::new(LspPosition::new(2, 0), LspPosition::new(2, 0)),
        )],
    );
    deliver_definition(
        &mut app,
        vec![Location::new(
            uri_del,
            LspRange::new(LspPosition::new(1, 0), LspPosition::new(1, 0)),
        )],
    );
    deliver_definition(
        &mut app,
        vec![Location::new(
            uri_b,
            LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 0)),
        )],
    );
    assert_eq!(app.active_document().file_path, file_b);

    // Close unnamed buffer and deleted.rs, and remove deleted.rs from the filesystem.
    app.switch_tab(0); // unnamed
    app.close_current_tab();
    app.switch_tab(1); // deleted.rs
    app.close_current_tab();
    let mem_after = crate::fs::MemoryFs::with_cwd("/ws");
    mem_after.add_file(file_a, "a0\na1\na2\n");
    mem_after.add_file(file_b, "b0\nb1\nb2\n");
    app.set_fs(mem_after);

    // Active tab is b.rs. Pressing Ctrl-o skips deleted.rs and lands cleanly on a.rs line 2.
    app.switch_tab(1);
    assert_eq!(app.active_document().file_path, file_b);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().file_path, file_a);
    assert_eq!(app.active_document().current_hard_line(), 2);
    assert!(app.active_document().lsp_status_message.is_none());

    // Pressing Ctrl-o again skips closed unnamed buffer and stays cleanly on a.rs line 2,
    // while keeping cursor positioned at a.rs so Ctrl-i still advances forward to b.rs.
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().file_path, file_a);
    assert_eq!(app.active_document().current_hard_line(), 2);
    assert!(app.active_document().lsp_status_message.is_none());
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().file_path, file_b);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().file_path, file_a);
    assert_eq!(app.active_document().current_hard_line(), 2);

    // Multi-dead backward count while browsing history keeps cursor in bounds
    // even when old cursor exceeds remaining entries.len().
    let (_ui_tx3, ui_rx3) = mpsc::channel();
    let mut multi_dead = App::with_viewport("u0\nu1\n", 80, 24, false, String::new(), ui_rx3);
    let mem_multi = crate::fs::MemoryFs::with_cwd("/ws");
    mem_multi.add_file(file_a, "a0\na1\na2\n");
    mem_multi.add_file(file_del, "d0\nd1\n");
    mem_multi.add_file(file_b, "b0\nb1\nb2\n");
    multi_dead.set_fs(mem_multi);
    multi_dead
        .active_document_mut()
        .compute_line_starts_with_no_wrap();
    // Record 3 dead entries: unnamed:0 -> unnamed:2 -> deleted.rs:0 -> a.rs:1 -> b.rs:2.
    press_key(&mut multi_dead, KeyCode::Char('G'));
    deliver_definition(
        &mut multi_dead,
        vec![Location::new(
            file_path_to_uri(file_del).unwrap(),
            LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 0)),
        )],
    );
    deliver_definition(
        &mut multi_dead,
        vec![Location::new(
            uri_a.clone(),
            LspRange::new(LspPosition::new(1, 0), LspPosition::new(1, 0)),
        )],
    );
    deliver_definition(
        &mut multi_dead,
        vec![Location::new(
            file_path_to_uri(file_b).unwrap(),
            LspRange::new(LspPosition::new(2, 0), LspPosition::new(2, 0)),
        )],
    );
    // Close unnamed and deleted.rs, and remove deleted.rs from the filesystem.
    multi_dead.switch_tab(0); // unnamed
    multi_dead.close_current_tab();
    multi_dead.switch_tab(0); // deleted.rs
    multi_dead.close_current_tab();
    let mem_multi_after = crate::fs::MemoryFs::with_cwd("/ws");
    mem_multi_after.add_file(file_a, "a0\na1\na2\n");
    mem_multi_after.add_file(file_b, "b0\nb1\nb2\n");
    multi_dead.set_fs(mem_multi_after);

    // Open tabs: [a.rs, b.rs]; entries: [unnamed:0(dead), unnamed:2(dead), deleted:0(dead), a.rs:1].
    multi_dead.switch_tab(1); // b.rs
    press_ctrl_o(&mut multi_dead); // lands on a.rs:1 (cursor = 3, head b.rs:2 saved at idx 4)
    assert_eq!(multi_dead.active_document().file_path, file_a);
    assert_eq!(multi_dead.active_document().current_hard_line(), 1);
    press_digits(&mut multi_dead, 2);
    press_ctrl_o(&mut multi_dead); // prunes all 3 dead entries; entries.len() == 2 < old cursor 3
    assert_eq!(multi_dead.active_document().file_path, file_a);
    assert_eq!(multi_dead.active_document().current_hard_line(), 1);
    assert!(multi_dead.active_document().lsp_status_message.is_none());
    press_ctrl_i(&mut multi_dead); // cursor must point at idx 0 (a.rs:1) so Ctrl-i jumps to b.rs:2
    assert_eq!(multi_dead.active_document().file_path, file_b);
    assert_eq!(multi_dead.active_document().current_hard_line(), 2);
    press_ctrl_o(&mut multi_dead); // returns cleanly to a.rs:1
    assert_eq!(multi_dead.active_document().file_path, file_a);
    assert_eq!(multi_dead.active_document().current_hard_line(), 1);

    // Closing all tabs resets the workspace jump list cleanly.
    app.close_current_tab();
    app.close_current_tab();
    assert!(app.editor().is_none());

    app.open_file_in_tab(file_a, OpenMode::ExistingOnly)
        .unwrap();
    assert_eq!(app.active_document().file_path, file_a);
    assert_eq!(app.active_document().current_hard_line(), 0);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().file_path, file_a);
    assert_eq!(app.active_document().current_hard_line(), 0);

    // Verify all-dead backward list leaves no stranded head entry.
    let (_ui_tx2, ui_rx2) = mpsc::channel();
    let mut dead_app = App::with_viewport("u0\nu1\n", 80, 24, false, String::new(), ui_rx2);
    let mem_dead = crate::fs::MemoryFs::with_cwd("/ws");
    mem_dead.add_file(file_a, "a0\na1\na2\n");
    dead_app.set_fs(mem_dead);
    dead_app
        .active_document_mut()
        .compute_line_starts_with_no_wrap();
    deliver_definition(
        &mut dead_app,
        vec![Location::new(
            uri_a,
            LspRange::new(LspPosition::new(2, 0), LspPosition::new(2, 0)),
        )],
    );
    dead_app.switch_tab(0);
    dead_app.close_current_tab();
    assert_eq!(dead_app.active_document().file_path, file_a);
    assert_eq!(dead_app.active_document().current_hard_line(), 2);
    press_ctrl_o(&mut dead_app);
    assert_eq!(dead_app.active_document().current_hard_line(), 2);
    press_ctrl_i(&mut dead_app);
    assert_eq!(dead_app.active_document().current_hard_line(), 2);
    assert!(dead_app.active_document().lsp_status_message.is_none());
}

#[test]
fn jumplist_shifts_marks_on_insert_delete_undo_redo_and_isolates_other_tabs() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let file_a = "/ws/a.rs";
    let file_b = "/ws/b.rs";
    let content_a = (0..12)
        .map(|i| format!("line_{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let content_b = "b0\nb1\nb2\nb3\nb4\n";
    mem.add_file(file_a, &content_a);
    mem.add_file(file_b, content_b);

    let (_ui_tx, ui_rx) = mpsc::channel();
    let mut app = App::with_viewport(&content_a, 80, 24, false, file_a.to_string(), ui_rx);
    app.set_fs(mem);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    let uri_b = file_path_to_uri(file_b).unwrap();

    // Record marks: a.rs line 2, a.rs line 8, b.rs line 3, then jump back to a.rs line 0.
    press_digits(&mut app, 3);
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('g'));
    press_digits(&mut app, 9);
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('g'));
    deliver_definition(
        &mut app,
        vec![Location::new(
            uri_b,
            LspRange::new(LspPosition::new(3, 0), LspPosition::new(3, 0)),
        )],
    );
    assert_eq!(app.active_document().file_path, file_b);
    assert_eq!(app.active_document().current_hard_line(), 3);
    press_ctrl_o(&mut app); // a.rs line 8 (saves b.rs line 3 as forward head)
    assert_eq!(app.active_document().file_path, file_a);
    assert_eq!(app.active_document().current_hard_line(), 8);

    // Insert 2 new lines at line 5 (between mark 2 and mark 8):
    // a.rs line 2 stays at 2; a.rs line 8 shifts to 10; b.rs line 3 stays at 3.
    let line5_off = app.active_document().tree().get_start_offset_of_a_line(5);
    app.insert(line5_off, "ins1\nins2\n");
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().file_path, file_b);
    assert_eq!(app.active_document().current_hard_line(), 3);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().file_path, file_a);
    assert_eq!(app.active_document().current_hard_line(), 10);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().file_path, file_a);
    assert_eq!(app.active_document().current_hard_line(), 2);

    // Undo insert: a.rs line 10 shifts back to 8, line 2 stays at 2.
    press_key(&mut app, KeyCode::Char('u'));
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().file_path, file_a);
    assert_eq!(app.active_document().current_hard_line(), 8);

    // Redo insert: a.rs line 8 shifts back to 10; verify via b.rs round-trip.
    press_key_mod(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().file_path, file_b);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().file_path, file_a);
    assert_eq!(app.active_document().current_hard_line(), 10);

    // Delete 1 line above mark 10 using `dd` at line 5 -> shifts 10 -> 9.
    let ins_off = app.active_document().tree().get_start_offset_of_a_line(5);
    app.active_viewport_mut().set_cursor_index(ins_off);
    {
        let doc = app.active_document_mut();
        let (vp, tree) = doc.viewport_and_tree_mut();
        vp.compute_position_from_index_due_to_deletion(tree);
    }
    press_key(&mut app, KeyCode::Char('d'));
    press_key(&mut app, KeyCode::Char('d'));
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().file_path, file_b);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().file_path, file_a);
    assert_eq!(app.active_document().current_hard_line(), 9);
}

#[test]
fn jumplist_shifts_marks_across_multi_edit_batches_without_diagnostics_and_undo_redo() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let file_path = "/ws/batch.rs";
    let content = (0..15)
        .map(|i| format!("row_{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    mem.add_file(file_path, &content);
    let (_ui_tx, ui_rx) = mpsc::channel();
    let mut app = App::with_viewport(&content, 80, 24, false, file_path.to_string(), ui_rx);
    app.set_fs(mem);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    let doc_uri = file_path_to_uri(file_path).unwrap();
    app.active_document_mut()
        .lsp
        .set_open_for_test(doc_uri.clone(), 1);
    assert!(app.active_document().diagnostics.is_empty());

    // Record origins: line 4 and line 10, ending at line 14.
    press_digits(&mut app, 5);
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('g'));
    press_digits(&mut app, 11);
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('G'));
    assert_eq!(app.active_document().current_hard_line(), 14);

    // Apply a multi-edit formatting batch with NO active diagnostics:
    // - Insert 2 lines at line 1 (delta +2 -> line 4 becomes 6, line 10 becomes 12, line 14 becomes 16)
    // - Insert 1 line at line 7 (delta +1 -> line 10 becomes 13, line 14 becomes 17; line 4 stays 6)
    let fmt_token = app.lsp.track_request_for_test(LspRequestKind::Formatting);
    app.active_document_mut()
        .lsp
        .as_open_mut()
        .unwrap()
        .set_formatting_pending(1);
    app.process_ui_event(UIEvent::Lsp(Box::new(LspEvent::FormattingEdits {
        token: fmt_token,
        edits: vec![
            TextEdit::new(
                LspRange::new(LspPosition::new(1, 0), LspPosition::new(1, 0)),
                "add_a\nadd_b\n".to_string(),
            ),
            TextEdit::new(
                LspRange::new(LspPosition::new(7, 0), LspPosition::new(7, 0)),
                "add_c\n".to_string(),
            ),
        ],
    })))
    .unwrap();

    // Formatting uses PreserveLineCol, so the live cursor stays at line 14 (which becomes the saved head on first Ctrl-o).
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 13);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 6);
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 13);
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 14);

    // Undo the formatting batch: recorded marks revert to 4, 10; saved head 14 shifts to 11.
    press_key(&mut app, KeyCode::Char('u'));
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 10);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 4);
    press_ctrl_i(&mut app);
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 11);

    // Redo the formatting batch: marks shift back to 6, 13, 14.
    press_key_mod(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 13);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 6);
    press_ctrl_i(&mut app);
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 14);

    // Code-action WorkspaceEdit with no diagnostics also shifts marks:
    // delete line 2 (delta -1 -> line 6->5, line 13->12, line 17->16).
    let mut changes = std::collections::HashMap::new();
    changes.insert(
        doc_uri,
        vec![TextEdit::new(
            LspRange::new(LspPosition::new(2, 0), LspPosition::new(3, 0)),
            String::new(),
        )],
    );
    app.apply_workspace_edit(&WorkspaceEdit {
        changes: Some(changes),
        ..Default::default()
    });
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 12);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 5);
}

#[test]
fn jumplist_clamps_deleted_target_line_and_shortened_utf8_line() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let file_path = "/ws/utf8_clamp.rs";
    let text = "l0\nl1\nl2\ncafé 🦀 naïve end\nl4\nl5\nl6\n";
    mem.add_file(file_path, text);
    let (_ui_tx, ui_rx) = mpsc::channel();
    let mut app = App::with_viewport(text, 80, 24, false, file_path.to_string(), ui_rx);
    app.set_fs(mem);
    app.active_document_mut().compute_line_starts_with_no_wrap();

    // Jump to line 3 ("café 🦀 naïve end") and move to near the end of the line.
    press_digits(&mut app, 4);
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('$'));
    assert_eq!(app.active_document().current_hard_line(), 3);
    // Jump to line 6 (recording line 3 near end).
    press_digits(&mut app, 7);
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('g'));
    assert_eq!(app.active_document().current_hard_line(), 6);

    // Shorten line 3 to "café 🦀" (multi-byte UTF-8) while preserving line count.
    let line3_start = app.active_document().tree().get_start_offset_of_a_line(3);
    let line4_start = app.active_document().tree().get_start_offset_of_a_line(4);
    app.apply_byte_edits(
        vec![ByteEdit {
            start: line3_start,
            end: line4_start - 1,
            new_text: "café 🦀".to_string(),
        }],
        CursorPlacement::TrackByteOffset,
    );

    // Jumping back clamps cursor to the last grapheme of "café 🦀" on a valid UTF-8 boundary.
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 3);
    let mut full = String::new();
    app.active_document().tree().get_text(&mut full);
    let cursor = app.active_viewport().cursor_index();
    assert!(full.is_char_boundary(cursor));
    assert_eq!(&full[cursor..cursor + "🦀".len()], "🦀");

    // Record line 3 again, jump to line 6, then delete lines 2..=4 (containing mark at line 3).
    press_key(&mut app, KeyCode::Char('G'));
    let line2_start = app.active_document().tree().get_start_offset_of_a_line(2);
    let line5_start = app.active_document().tree().get_start_offset_of_a_line(5);
    app.delete(line2_start, line5_start - line2_start);
    // `delete` leaves the cursor at line 2; step locally to line 3 so Ctrl-o jumps to the clamped mark at line 2.
    press_key(&mut app, KeyCode::Char('j'));
    assert_eq!(app.active_document().current_hard_line(), 3);

    // Jumping back clamps the deleted mark cleanly to edit start line 2.
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 2);
}

#[test]
fn jumplist_preserves_untouched_line_on_whole_line_replacement_and_dd_undo() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let file_path = "/ws/whole_line.rs";
    let content = (0..8)
        .map(|i| format!("row_{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    mem.add_file(file_path, &content);
    let (_ui_tx, ui_rx) = mpsc::channel();
    let mut app = App::with_viewport(&content, 80, 24, false, file_path.to_string(), ui_rx);
    app.set_fs(mem);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    let doc_uri = file_path_to_uri(file_path).unwrap();
    app.active_document_mut()
        .lsp
        .set_open_for_test(doc_uri.clone(), 1);

    // Jump to line 3 (row_03), then jump to line 7 (row_07) to record line 3.
    press_digits(&mut app, 4);
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('G'));
    assert_eq!(app.active_document().current_hard_line(), 7);

    // Whole-line LSP replacement of line 2 using half-open range (2, 0)..(3, 0) -> "c1\nc2\n".
    // Untouched line 3 (row_03) moves to line 4 and must NOT be clamped to line 2.
    let mut changes = std::collections::HashMap::new();
    changes.insert(
        doc_uri,
        vec![TextEdit::new(
            LspRange::new(LspPosition::new(2, 0), LspPosition::new(3, 0)),
            "c1\nc2\n".to_string(),
        )],
    );
    app.apply_workspace_edit(&WorkspaceEdit {
        changes: Some(changes),
        ..Default::default()
    });
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 4);

    // Undo shifts the mark back to line 3; redo shifts it back to line 4.
    press_ctrl_i(&mut app);
    press_key(&mut app, KeyCode::Char('u'));
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 3);
    press_ctrl_i(&mut app);
    press_key_mod(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 4);

    // Test `dd` + undo on line 2 when a mark sits on line 3.
    let mem_dd = crate::fs::MemoryFs::with_cwd("/ws");
    let dd_path = "/ws/dd_undo.rs";
    mem_dd.add_file(dd_path, &content);
    let (_ui_tx2, ui_rx2) = mpsc::channel();
    let mut dd_app = App::with_viewport(&content, 80, 24, false, dd_path.to_string(), ui_rx2);
    dd_app.set_fs(mem_dd);
    dd_app
        .active_document_mut()
        .compute_line_starts_with_no_wrap();

    // Record line 3 by jumping 4gg -> 7gg (line 6), then step locally 4k to line 2.
    press_digits(&mut dd_app, 4);
    press_key(&mut dd_app, KeyCode::Char('g'));
    press_key(&mut dd_app, KeyCode::Char('g'));
    press_digits(&mut dd_app, 7);
    press_key(&mut dd_app, KeyCode::Char('g'));
    press_key(&mut dd_app, KeyCode::Char('g'));
    for _ in 0..4 {
        press_key(&mut dd_app, KeyCode::Char('k'));
    }
    assert_eq!(dd_app.active_document().current_hard_line(), 2);

    // Delete line 2 (`dd`): row_03 moves to line 2. Move locally 3j so Ctrl-o jumps to line 2.
    press_key(&mut dd_app, KeyCode::Char('d'));
    press_key(&mut dd_app, KeyCode::Char('d'));
    for _ in 0..3 {
        press_key(&mut dd_app, KeyCode::Char('j'));
    }
    press_ctrl_o(&mut dd_app);
    assert_eq!(dd_app.active_document().current_hard_line(), 2);

    // Undo `dd`: row_02 is re-inserted at (2, 0), pushing row_03 (and the mark) back to line 3.
    press_ctrl_i(&mut dd_app);
    press_key(&mut dd_app, KeyCode::Char('u'));
    press_ctrl_o(&mut dd_app);
    assert_eq!(dd_app.active_document().current_hard_line(), 3);

    // Mid-line newline insertion at (line 2, col 2) keeps a mark on line 2 at line 2
    // while shifting a mark on line 3 to line 4.
    let mem_mid = crate::fs::MemoryFs::with_cwd("/ws");
    let mid_path = "/ws/mid_line.rs";
    mem_mid.add_file(mid_path, &content);
    let (_ui_tx3, ui_rx3) = mpsc::channel();
    let mut mid_app = App::with_viewport(&content, 80, 24, false, mid_path.to_string(), ui_rx3);
    mid_app.set_fs(mem_mid);
    mid_app
        .active_document_mut()
        .compute_line_starts_with_no_wrap();

    // Record line 2 and line 3, ending at line 7.
    press_digits(&mut mid_app, 3);
    press_key(&mut mid_app, KeyCode::Char('g'));
    press_key(&mut mid_app, KeyCode::Char('g'));
    press_digits(&mut mid_app, 4);
    press_key(&mut mid_app, KeyCode::Char('g'));
    press_key(&mut mid_app, KeyCode::Char('g'));
    press_key(&mut mid_app, KeyCode::Char('G'));

    let line2_off = mid_app
        .active_document()
        .tree()
        .get_start_offset_of_a_line(2);
    mid_app.insert(line2_off + 2, "\n");

    press_ctrl_o(&mut mid_app);
    assert_eq!(mid_app.active_document().current_hard_line(), 4);
    press_ctrl_o(&mut mid_app);
    assert_eq!(mid_app.active_document().current_hard_line(), 2);
}

#[test]
fn jumplist_eagerly_rebinds_closed_file_on_manual_reopen_before_edits() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let file_a = "/ws/a.rs";
    let file_b = "/ws/b.rs";
    let content_a = (0..10)
        .map(|i| format!("a{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let content_b = (0..5)
        .map(|i| format!("b{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    mem.add_file(file_a, &content_a);
    mem.add_file(file_b, &content_b);

    let (_ui_tx, ui_rx) = mpsc::channel();
    let mut app = App::with_viewport(&content_a, 80, 24, false, file_a.to_string(), ui_rx);
    app.set_fs(mem);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    let uri_b = file_path_to_uri(file_b).unwrap();

    // Jump to a.rs line 4, then gd to b.rs line 2 (records a.rs line 4).
    press_digits(&mut app, 5);
    press_key(&mut app, KeyCode::Char('g'));
    press_key(&mut app, KeyCode::Char('g'));
    assert_eq!(app.active_document().current_hard_line(), 4);
    deliver_definition(
        &mut app,
        vec![Location::new(
            uri_b,
            LspRange::new(LspPosition::new(2, 0), LspPosition::new(2, 0)),
        )],
    );
    assert_eq!(app.active_document().file_path, file_b);
    assert_eq!(app.active_document().current_hard_line(), 2);

    // Close a.rs so only b.rs remains open.
    app.switch_tab(0);
    assert_eq!(app.active_document().file_path, file_a);
    app.close_current_tab();
    assert_eq!(app.active_document().file_path, file_b);

    // Manually reopen a.rs and insert two lines at byte 0 BEFORE any Ctrl-o.
    app.open_file_in_tab(file_a, OpenMode::ExistingOnly)
        .unwrap();
    assert_eq!(app.active_document().file_path, file_a);
    app.insert(0, "ins1\nins2\n");

    // Switch back to b.rs and press Ctrl-o: must land on shifted line 6 (4 + 2).
    app.switch_tab(0);
    assert_eq!(app.active_document().file_path, file_b);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().file_path, file_a);
    assert_eq!(app.active_document().current_hard_line(), 6);

    // Undo the insert in a.rs, jump forward to b.rs, and back: must land on line 4.
    press_key(&mut app, KeyCode::Char('u'));
    press_ctrl_i(&mut app);
    assert_eq!(app.active_document().file_path, file_b);
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().file_path, file_a);
    assert_eq!(app.active_document().current_hard_line(), 4);
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StartedSession {
    language: Language,
    root_path: Option<PathBuf>,
    id: u64,
}

impl StartedSession {
    fn new(language: Language, root_path: Option<&str>, id: u64) -> Self {
        Self {
            language,
            root_path: root_path.map(PathBuf::from),
            id,
        }
    }
}

fn has_lsp_notification(msgs: &[ToLspMessage], method: &str, path: &str) -> bool {
    let expected_uri = file_path_to_uri(path).unwrap().to_string();
    msgs.iter().any(|msg| match msg {
        ToLspMessage::Notification(notif) if notif.method == method => {
            notif.params["textDocument"]["uri"].as_str() == Some(expected_uri.as_str())
        }
        _ => false,
    })
}

fn assert_did_open_sent(msgs: &[ToLspMessage], path: &str) {
    assert!(
        has_lsp_notification(msgs, "textDocument/didOpen", path),
        "expected textDocument/didOpen for {path}, got {msgs:?}"
    );
}

fn assert_no_did_open(msgs: &[ToLspMessage], path: &str) {
    assert!(
        !has_lsp_notification(msgs, "textDocument/didOpen", path),
        "unexpected textDocument/didOpen for {path} in {msgs:?}"
    );
}

fn assert_did_close_sent(msgs: &[ToLspMessage], path: &str) {
    assert!(
        has_lsp_notification(msgs, "textDocument/didClose", path),
        "expected textDocument/didClose for {path}, got {msgs:?}"
    );
}

fn assert_hover_sent(msgs: &[ToLspMessage], path: &str) {
    let expected_uri = file_path_to_uri(path).unwrap().to_string();
    assert!(
        msgs.iter().any(|msg| match msg {
            ToLspMessage::Request {
                method,
                kind: LspRequestKind::Hover,
                params,
                ..
            } if method == "textDocument/hover" => {
                params["textDocument"]["uri"].as_str() == Some(expected_uri.as_str())
            }
            _ => false,
        }),
        "expected textDocument/hover for {path} ({expected_uri}), got {msgs:?}"
    );
}

fn press_close_tab(app: &mut App) {
    press_key(app, KeyCode::Char(' '));
    press_key(app, KeyCode::Char('c'));
}

fn press_next_tab(app: &mut App) {
    press_key(app, KeyCode::Char('g'));
    press_key(app, KeyCode::Char('t'));
}

fn press_prev_tab(app: &mut App) {
    press_key(app, KeyCode::Char('g'));
    press_key(app, KeyCode::Char('T'));
}

struct LspSessionHarness {
    app: App,
    started: Arc<Mutex<Vec<StartedSession>>>,
    outgoing: HashMap<u64, mpsc::Receiver<ToLspMessage>>,
}

impl LspSessionHarness {
    fn new(cwd: &str, files: &[(&str, &str)]) -> Self {
        let mem = MemoryFs::with_cwd(cwd);
        for &(path, content) in files {
            mem.add_file(path, content);
        }
        let (_ui_tx, ui_rx) = mpsc::channel();
        let mut app = App::new_init(80, 24, ui_rx);
        app.set_fs(mem);
        let started: Arc<Mutex<Vec<StartedSession>>> = Arc::new(Mutex::new(Vec::new()));
        let started_for_starter = Arc::clone(&started);
        app.set_lsp_starter(move |language, root_path, session_id| {
            started_for_starter
                .lock()
                .expect("started session log mutex poisoned")
                .push(StartedSession {
                    language,
                    root_path: root_path.map(Path::to_path_buf),
                    id: session_id,
                });
            LspHandle::noop(session_id)
        });
        Self {
            app,
            started,
            outgoing: HashMap::new(),
        }
    }

    fn started_sessions(&self) -> Vec<StartedSession> {
        self.started
            .lock()
            .expect("started session log mutex poisoned")
            .clone()
    }

    fn init_latest_session(&mut self) -> u64 {
        let session_id = self
            .started
            .lock()
            .expect("started session log mutex poisoned")
            .last()
            .expect("expected at least one started LSP session")
            .id;
        let (tx, rx) = mpsc::channel();
        let caps = ServerCapabilities {
            definition_provider: Some(DefinitionProvider::Bool(true)),
            hover_provider: Some(HoverProvider::Bool(true)),
            text_document_sync: Some(TextDocumentSync::Kind(TextDocumentSyncKind::Incremental)),
            ..Default::default()
        };
        self.app
            .process_ui_event(UIEvent::Lsp(Box::new(LspEvent::Initialized {
                session_id,
                sender: tx,
                server_capabilities: Box::new(caps),
                server_info: None,
            })))
            .unwrap();
        self.outgoing.insert(session_id, rx);
        session_id
    }

    fn drain_messages(&self, session_id: u64) -> Vec<ToLspMessage> {
        let rx = self
            .outgoing
            .get(&session_id)
            .expect("session channel initialized");
        let mut msgs = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            msgs.push(msg);
        }
        msgs
    }

    fn publish_diagnostic(&mut self, session_id: u64, file_path: &str, line: u32, message: &str) {
        let uri = file_path_to_uri(file_path).unwrap();
        let diag = Diagnostic::new(
            LspRange::new(LspPosition::new(line, 0), LspPosition::new(line, 4)),
            Some(DiagnosticSeverity::Error),
            None,
            None,
            None,
            Message::String(message.to_string()),
            None,
            None,
            None,
        );
        self.app
            .process_ui_event(UIEvent::Lsp(Box::new(LspEvent::Diagnostics {
                session_id,
                uri,
                version: None,
                diagnostics: vec![diag],
            })))
            .unwrap();
    }

    fn trigger_gd_and_reply(
        &mut self,
        session_id: u64,
        target_path: &str,
        line: u32,
        character: u32,
    ) -> Vec<ToLspMessage> {
        press_key(&mut self.app, KeyCode::Char('g'));
        press_key(&mut self.app, KeyCode::Char('d'));
        let msgs = self.drain_messages(session_id);
        let token = msgs
            .iter()
            .find_map(|msg| match msg {
                ToLspMessage::Request {
                    method,
                    kind: LspRequestKind::Definition,
                    token,
                    ..
                } if method == "textDocument/definition" => Some(*token),
                _ => None,
            })
            .expect("expected textDocument/definition request on active session");
        let target_uri = file_path_to_uri(target_path).unwrap();
        let pos = LspPosition::new(line, character);
        self.app
            .process_ui_event(UIEvent::Lsp(Box::new(LspEvent::Definition {
                token,
                locations: vec![Location::new(target_uri, LspRange::new(pos, pos))],
            })))
            .unwrap();
        self.drain_messages(session_id)
    }

    fn diagnostic_count_for(&self, path: &str) -> usize {
        self.app
            .editor()
            .expect("editor screen active")
            .documents()
            .iter()
            .find(|doc| doc.file_path == path)
            .map_or(0, |doc| doc.diagnostics.len())
    }
}

#[test]
fn gd_into_rust_dep_and_stdlib_reuses_session_preserves_diagnostics_and_supports_hover() {
    let app_main = "/ws/my_app/src/main.rs";
    let dep_a_lib = "/cargo/registry/dep_a/src/lib.rs";
    let dep_b_lib = "/cargo/registry/dep_b/src/lib.rs";
    let std_option = "/rustlib/src/rust/library/core/src/option.rs";
    let mut harness = LspSessionHarness::new(
        "/ws/my_app",
        &[
            ("/ws/my_app/Cargo.toml", "[package]\nname = \"my_app\"\n"),
            (app_main, "fn main() { dep_a::helper(); }\n"),
            (
                "/cargo/registry/dep_a/Cargo.toml",
                "[package]\nname = \"dep_a\"\n",
            ),
            (dep_a_lib, "pub fn helper() { dep_b::inner(); }\n"),
            (
                "/cargo/registry/dep_b/Cargo.toml",
                "[package]\nname = \"dep_b\"\n",
            ),
            (dep_b_lib, "pub fn inner() { Option::Some(1); }\n"),
            (std_option, "pub enum Option<T> { Some(T), None }\n"),
        ],
    );

    harness
        .app
        .open_file_in_tab(app_main, OpenMode::ExistingOnly)
        .unwrap();
    let session_id = harness.init_latest_session();
    let init_msgs = harness.drain_messages(session_id);
    assert_did_open_sent(&init_msgs, app_main);
    assert_eq!(
        harness.started_sessions(),
        vec![StartedSession::new(
            Language::Rust,
            Some("/ws/my_app"),
            session_id
        )],
        "initial session should start at project root"
    );

    harness.publish_diagnostic(session_id, app_main, 0, "unused warning");
    assert_eq!(
        harness.diagnostic_count_for(app_main),
        1,
        "diagnostic should be stored on app_main"
    );

    // Jump from project -> external Cargo registry dep A.
    let gd_dep_a_msgs = harness.trigger_gd_and_reply(session_id, dep_a_lib, 0, 7);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_a_lib,
        "gd should activate dep_a tab"
    );
    assert_eq!(
        harness.started_sessions().len(),
        1,
        "gd into dep_a should reuse active session"
    );
    assert_did_open_sent(&gd_dep_a_msgs, dep_a_lib);
    assert_eq!(
        harness.diagnostic_count_for(app_main),
        1,
        "app_main diagnostics should survive gd into dep_a"
    );

    // Immediate hover on the opened library tab uses the same warm session.
    press_key(&mut harness.app, KeyCode::Char('K'));
    let hover_msgs = harness.drain_messages(session_id);
    assert_hover_sent(&hover_msgs, dep_a_lib);

    // Chained gd from dep A -> dep B (own Cargo.toml) -> Rust stdlib (no Cargo.toml).
    let gd_dep_b_msgs = harness.trigger_gd_and_reply(session_id, dep_b_lib, 0, 7);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_b_lib,
        "chained gd should activate dep_b tab"
    );
    assert_eq!(
        harness.started_sessions().len(),
        1,
        "gd into dep_b should reuse active session"
    );
    assert_did_open_sent(&gd_dep_b_msgs, dep_b_lib);

    let gd_std_msgs = harness.trigger_gd_and_reply(session_id, std_option, 0, 9);
    assert_eq!(
        harness.app.active_document().file_path,
        std_option,
        "chained gd should activate stdlib option.rs tab"
    );
    assert_eq!(
        harness.started_sessions().len(),
        1,
        "gd into stdlib should reuse active session"
    );
    assert_did_open_sent(&gd_std_msgs, std_option);
    assert_eq!(
        harness.diagnostic_count_for(app_main),
        1,
        "app_main diagnostics should survive chained gd jumps"
    );

    // Returning to app_main keeps its LSP open state and diagnostics intact.
    harness.app.switch_tab(0);
    assert_eq!(
        harness.app.active_document().file_path,
        app_main,
        "switch_tab(0) should return to app_main"
    );
    assert_no_did_open(&harness.drain_messages(session_id), app_main);
    assert_eq!(
        harness.diagnostic_count_for(app_main),
        1,
        "app_main diagnostics should remain after switching back"
    );
}

#[test]
fn gd_into_c_system_header_reuses_clangd_session() {
    let c_main = "/ws/c_proj/main.c";
    let stdio_h = "/usr/include/stdio.h";
    let mut harness = LspSessionHarness::new(
        "/ws/c_proj",
        &[
            ("/ws/c_proj/compile_commands.json", "[]\n"),
            (
                c_main,
                "#include <stdio.h>\nint main(void) { printf(\"hi\"); }\n",
            ),
            (stdio_h, "int printf(const char *fmt, ...);\n"),
        ],
    );

    harness
        .app
        .open_file_in_tab(c_main, OpenMode::ExistingOnly)
        .unwrap();
    let session_id = harness.init_latest_session();
    let init_msgs = harness.drain_messages(session_id);
    assert_did_open_sent(&init_msgs, c_main);
    assert_eq!(
        harness.started_sessions(),
        vec![StartedSession::new(
            Language::C,
            Some("/ws/c_proj"),
            session_id
        )],
        "clangd session should start at C project root"
    );

    let gd_msgs = harness.trigger_gd_and_reply(session_id, stdio_h, 0, 4);
    assert_eq!(
        harness.app.active_document().file_path,
        stdio_h,
        "gd should activate system header tab"
    );
    assert_eq!(
        harness.started_sessions().len(),
        1,
        "gd into system header should reuse clangd session"
    );
    assert_did_open_sent(&gd_msgs, stdio_h);

    press_key(&mut harness.app, KeyCode::Char('K'));
    let hover_msgs = harness.drain_messages(session_id);
    assert_hover_sent(&hover_msgs, stdio_h);

    press_ctrl_o(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        c_main,
        "Ctrl-o should return to main.c"
    );
    assert_eq!(
        harness.started_sessions().len(),
        1,
        "Ctrl-o back to main.c should reuse clangd session"
    );
    assert_no_did_open(&harness.drain_messages(session_id), c_main);
}

#[test]
fn js_ts_family_did_open_language_ids_and_gd_into_node_modules_reuses_session() {
    let ts_main = "/ws/web/src/index.ts";
    let tsx_app = "/ws/web/src/App.tsx";
    let js_util = "/ws/web/src/util.js";
    let jsx_widget = "/ws/web/src/Widget.jsx";
    let ext_dts = "/ws/web/node_modules/pkg/index.d.ts";
    let mut harness = LspSessionHarness::new(
        "/ws/web",
        &[
            ("/ws/web/tsconfig.json", "{}\n"),
            (ts_main, "export const value: number = 1;\n"),
            (
                tsx_app,
                "import { helper } from \"pkg\";\nexport const App = () => <div>{helper()}</div>;\n",
            ),
            (js_util, "export const count = 2;\n"),
            (jsx_widget, "export const Widget = () => <span>ok</span>;\n"),
            (
                "/ws/web/node_modules/pkg/package.json",
                "{ \"name\": \"pkg\" }\n",
            ),
            (ext_dts, "export declare function helper(): string;\n"),
        ],
    );

    let assert_did_open_language_id =
        |msgs: &[ToLspMessage], path: &str, expected_lang_id: &str| {
            let expected_uri = file_path_to_uri(path).unwrap().to_string();
            let found = msgs.iter().find_map(|msg| match msg {
                ToLspMessage::Notification(notif)
                    if notif.method == "textDocument/didOpen"
                        && notif.params["textDocument"]["uri"].as_str()
                            == Some(expected_uri.as_str()) =>
                {
                    notif.params["textDocument"]["languageId"]
                        .as_str()
                        .map(str::to_string)
                }
                _ => None,
            });
            assert_eq!(
                found.as_deref(),
                Some(expected_lang_id),
                "expected didOpen languageId {expected_lang_id:?} for {path}, got {msgs:?}"
            );
        };

    harness
        .app
        .open_file_in_tab(ts_main, OpenMode::ExistingOnly)
        .unwrap();
    let session_id = harness.init_latest_session();
    let ts_msgs = harness.drain_messages(session_id);
    assert_did_open_language_id(&ts_msgs, ts_main, "typescript");
    assert_eq!(
        harness.started_sessions(),
        vec![StartedSession::new(
            Language::TypeScript,
            Some("/ws/web"),
            session_id
        )],
        "typescript-language-server session should start at tsconfig.json root"
    );

    // Opening `.tsx`, `.js`, and `.jsx` tabs in the same workspace reuses the active session
    // and sends each language's exact LSP `languageId`.
    for (path, expected_lang_id) in [
        (tsx_app, "typescriptreact"),
        (js_util, "javascript"),
        (jsx_widget, "javascriptreact"),
    ] {
        harness
            .app
            .open_file_in_tab(path, OpenMode::ExistingOnly)
            .unwrap();
        let msgs = harness.drain_messages(session_id);
        assert_did_open_language_id(&msgs, path, expected_lang_id);
        assert_eq!(
            harness.started_sessions().len(),
            1,
            "opening {path} in the same workspace must reuse one typescript-language-server session"
        );
    }

    // Return to `App.tsx` so `gd` jumps into `node_modules/pkg/index.d.ts`.
    harness.app.switch_tab(1);
    assert_eq!(harness.started_sessions().len(), 1);
    assert_no_did_open(&harness.drain_messages(session_id), tsx_app);

    // `gd` into `node_modules/pkg/index.d.ts` (which has its own package.json) must inherit
    // the active `/ws/web` root via `LspRootPolicy::Inherited` and reuse the session.
    let gd_msgs = harness.trigger_gd_and_reply(session_id, ext_dts, 0, 24);
    assert_eq!(
        harness.app.active_document().file_path,
        ext_dts,
        "gd should activate external declaration file tab"
    );
    assert_eq!(
        harness.app.active_document().lsp_root_policy(),
        &LspRootPolicy::Inherited {
            server_command: "typescript-language-server",
            root_path: Some(PathBuf::from("/ws/web")),
        },
        "external definition target must inherit active typescript-language-server root"
    );
    assert_eq!(
        harness.started_sessions().len(),
        1,
        "gd into node_modules/pkg/index.d.ts must reuse typescript-language-server session"
    );
    assert_did_open_language_id(&gd_msgs, ext_dts, "typescript");

    press_key(&mut harness.app, KeyCode::Char('K'));
    assert_hover_sent(&harness.drain_messages(session_id), ext_dts);

    press_ctrl_o(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        tsx_app,
        "Ctrl-o should return to App.tsx"
    );
    assert_eq!(harness.started_sessions().len(), 1);
    assert_no_did_open(&harness.drain_messages(session_id), tsx_app);
}

#[test]
fn tab_switching_and_closing_external_tab_never_restarts_lsp_session() {
    let app_main = "/ws/proj/src/main.rs";
    let dep_lib = "/cargo/registry/dep_a/src/lib.rs";
    let mut harness = LspSessionHarness::new(
        "/ws/proj",
        &[
            ("/ws/proj/Cargo.toml", "[package]\nname = \"proj\"\n"),
            (app_main, "fn main() { dep_a::go(); }\n"),
            (
                "/cargo/registry/dep_a/Cargo.toml",
                "[package]\nname = \"dep_a\"\n",
            ),
            (dep_lib, "pub fn go() {}\n"),
        ],
    );

    harness
        .app
        .open_file_in_tab(app_main, OpenMode::ExistingOnly)
        .unwrap();
    let session_id = harness.init_latest_session();
    let _ = harness.drain_messages(session_id);
    harness.publish_diagnostic(session_id, app_main, 0, "check me");

    let gd_msgs = harness.trigger_gd_and_reply(session_id, dep_lib, 0, 7);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_lib,
        "gd should activate dep_lib tab"
    );
    assert_did_open_sent(&gd_msgs, dep_lib);

    // Ctrl-o / Ctrl-i
    press_ctrl_o(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        app_main,
        "Ctrl-o should jump back to app_main"
    );
    press_ctrl_i(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_lib,
        "Ctrl-i should jump forward to dep_lib"
    );

    // gt / gT
    press_next_tab(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        app_main,
        "gt should wrap to app_main"
    );
    press_prev_tab(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_lib,
        "gT should wrap back to dep_lib"
    );

    // Direct tab switching
    harness.app.switch_tab(0);
    assert_eq!(
        harness.app.active_document().file_path,
        app_main,
        "switch_tab(0) should activate app_main"
    );
    harness.app.switch_tab(1);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_lib,
        "switch_tab(1) should activate dep_lib"
    );

    let switch_msgs = harness.drain_messages(session_id);
    assert_eq!(
        harness.started_sessions().len(),
        1,
        "tab switching should never restart LSP session"
    );
    assert_no_did_open(&switch_msgs, app_main);
    assert_no_did_open(&switch_msgs, dep_lib);
    assert_eq!(
        harness.diagnostic_count_for(app_main),
        1,
        "app_main diagnostics should survive tab switching"
    );

    // Close external library tab via <Space>c
    press_close_tab(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        app_main,
        "closing dep_lib tab should focus app_main"
    );
    assert_eq!(
        harness.started_sessions().len(),
        1,
        "closing dep_lib tab should keep active session running"
    );
    let close_msgs = harness.drain_messages(session_id);
    assert_did_close_sent(&close_msgs, dep_lib);
    assert_no_did_open(&close_msgs, app_main);
    assert_eq!(
        harness.diagnostic_count_for(app_main),
        1,
        "app_main diagnostics should survive closing dep_lib tab"
    );
}

#[test]
fn gd_from_rootless_single_file_reuses_active_session() {
    let solo = "/scratch/solo.rs";
    let dep_lib = "/cargo/registry/dep_a/src/lib.rs";
    let mut harness = LspSessionHarness::new(
        "/scratch",
        &[
            (solo, "fn main() { dep_a::go(); }\n"),
            (
                "/cargo/registry/dep_a/Cargo.toml",
                "[package]\nname = \"dep_a\"\n",
            ),
            (dep_lib, "pub fn go() {}\n"),
        ],
    );

    harness
        .app
        .open_file_in_tab(solo, OpenMode::ExistingOnly)
        .unwrap();
    let session_id = harness.init_latest_session();
    let _ = harness.drain_messages(session_id);
    assert_eq!(
        harness.started_sessions(),
        vec![StartedSession::new(Language::Rust, None, session_id)],
        "rootless single file should start session with root=None"
    );

    let gd_msgs = harness.trigger_gd_and_reply(session_id, dep_lib, 0, 7);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_lib,
        "gd should activate dep_lib tab"
    );
    assert_eq!(
        harness.started_sessions().len(),
        1,
        "gd from rootless file should reuse active session"
    );
    assert_did_open_sent(&gd_msgs, dep_lib);

    press_ctrl_o(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        solo,
        "Ctrl-o should return to rootless file"
    );
    press_ctrl_i(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_lib,
        "Ctrl-i should return to dep_lib"
    );
    assert_eq!(
        harness.started_sessions().len(),
        1,
        "Ctrl-o/Ctrl-i should reuse rootless session"
    );
}

#[test]
fn gd_to_already_open_tab_preserves_existing_root_policy() {
    let ws_a_lib = "/ws/ws_a/src/lib.rs";
    let ws_b_lib = "/ws/ws_b/src/lib.rs";
    let dep_lib = "/cargo/registry/dep_a/src/lib.rs";
    let mut harness = LspSessionHarness::new(
        "/ws",
        &[
            ("/ws/ws_a/Cargo.toml", "[package]\nname = \"ws_a\"\n"),
            (ws_a_lib, "pub fn a() {}\n"),
            ("/ws/ws_b/Cargo.toml", "[package]\nname = \"ws_b\"\n"),
            (ws_b_lib, "pub fn b() {}\n"),
            (
                "/cargo/registry/dep_a/Cargo.toml",
                "[package]\nname = \"dep_a\"\n",
            ),
            (dep_lib, "pub fn dep() {}\n"),
        ],
    );

    // Open ws_a and directly open ws_b (DetectFromPath).
    harness
        .app
        .open_file_in_tab(ws_a_lib, OpenMode::ExistingOnly)
        .unwrap();
    let _ = harness.init_latest_session();
    harness
        .app
        .open_file_in_tab(ws_b_lib, OpenMode::ExistingOnly)
        .unwrap();
    let _ = harness.init_latest_session();

    // Switch back to ws_a (restarts for ws_a).
    harness.app.switch_tab(0);
    let session_a2 = harness.init_latest_session();
    let _ = harness.drain_messages(session_a2);

    // gd targeting already-open ws_b must preserve ws_b's DetectFromPath policy.
    let _ = harness.trigger_gd_and_reply(session_a2, ws_b_lib, 0, 7);
    assert_eq!(
        harness.app.active_document().file_path,
        ws_b_lib,
        "gd should focus already-open ws_b tab"
    );
    assert_eq!(
        harness.started_sessions().last().cloned(),
        Some(StartedSession::new(Language::Rust, Some("/ws/ws_b"), 4)),
        "already-open ws_b should keep DetectFromPath policy and restart at ws_b"
    );

    // Switch back to ws_a, open dep_a via gd (Inherited ws_a), return to ws_a,
    // and gd to already-open dep_a again: zero restarts.
    harness.app.switch_tab(0);
    let session_a3 = harness.init_latest_session();
    let _ = harness.drain_messages(session_a3);
    let _ = harness.trigger_gd_and_reply(session_a3, dep_lib, 0, 7);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_lib,
        "gd should open dep_lib tab"
    );
    let count_after_dep = harness.started_sessions().len();
    assert_eq!(
        count_after_dep, 5,
        "opening dep_lib via gd should reuse ws_a session"
    );

    harness.app.switch_tab(0);
    let _ = harness.trigger_gd_and_reply(session_a3, dep_lib, 0, 7);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_lib,
        "second gd should focus already-open dep_lib tab"
    );
    assert_eq!(
        harness.started_sessions().len(),
        count_after_dep,
        "second gd to already-open dep_lib should not restart LSP"
    );
}

#[test]
fn switching_from_external_rust_lib_to_c_and_back_restarts_at_originating_project_root() {
    let proj_main = "/ws/proj/src/main.rs";
    let dep_lib = "/cargo/registry/dep_a/src/lib.rs";
    let c_main = "/ws/c_proj/main.c";
    let mut harness = LspSessionHarness::new(
        "/ws",
        &[
            ("/ws/proj/Cargo.toml", "[package]\nname = \"proj\"\n"),
            (proj_main, "fn main() { dep_a::go(); }\n"),
            (
                "/cargo/registry/dep_a/Cargo.toml",
                "[package]\nname = \"dep_a\"\n",
            ),
            (dep_lib, "pub fn go() {}\n"),
            ("/ws/c_proj/Makefile", "all:\n"),
            (c_main, "int main(void) { return 0; }\n"),
        ],
    );

    harness
        .app
        .open_file_in_tab(proj_main, OpenMode::ExistingOnly)
        .unwrap();
    let session_1 = harness.init_latest_session();
    let _ = harness.drain_messages(session_1);

    let _ = harness.trigger_gd_and_reply(session_1, dep_lib, 0, 7);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_lib,
        "gd should activate dep_lib tab"
    );
    assert_eq!(
        harness.started_sessions().len(),
        1,
        "gd into dep_lib should reuse rust-analyzer session"
    );

    // Switch to a C file (clangd replaces rust-analyzer).
    harness
        .app
        .open_file_in_tab(c_main, OpenMode::ExistingOnly)
        .unwrap();
    let session_2 = harness.init_latest_session();
    let _ = harness.drain_messages(session_2);

    // Switch back to the external Rust library tab: rust-analyzer must restart at /ws/proj.
    harness.app.switch_tab(1);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_lib,
        "switch_tab(1) should return to dep_lib"
    );
    let session_3 = harness.init_latest_session();
    let restart_msgs = harness.drain_messages(session_3);
    assert_did_open_sent(&restart_msgs, dep_lib);

    assert_eq!(
        harness.started_sessions(),
        vec![
            StartedSession::new(Language::Rust, Some("/ws/proj"), session_1),
            StartedSession::new(Language::C, Some("/ws/c_proj"), session_2),
            StartedSession::new(Language::Rust, Some("/ws/proj"), session_3),
        ],
        "switching back to external Rust lib after C should restart at originating /ws/proj root"
    );
}

#[test]
fn non_lsp_gd_target_keeps_session_and_direct_second_workspace_open_restarts() {
    let ws_a_main = "/ws/ws_a/src/main.rs";
    let readme = "/ws/ws_a/README.md";
    let ws_b_lib = "/ws/ws_b/src/lib.rs";
    let mut harness = LspSessionHarness::new(
        "/ws",
        &[
            ("/ws/ws_a/Cargo.toml", "[package]\nname = \"ws_a\"\n"),
            (ws_a_main, "fn main() {}\n"),
            (readme, "# Docs\n"),
            ("/ws/ws_b/Cargo.toml", "[package]\nname = \"ws_b\"\n"),
            (ws_b_lib, "pub fn b() {}\n"),
        ],
    );

    harness
        .app
        .open_file_in_tab(ws_a_main, OpenMode::ExistingOnly)
        .unwrap();
    let session_1 = harness.init_latest_session();
    let _ = harness.drain_messages(session_1);
    harness.publish_diagnostic(session_1, ws_a_main, 0, "keep me");

    // gd into a non-LSP file leaves active session running and sends no didOpen for README.md.
    let gd_md_msgs = harness.trigger_gd_and_reply(session_1, readme, 0, 0);
    assert_eq!(
        harness.app.active_document().file_path,
        readme,
        "gd should activate README.md tab"
    );
    assert_eq!(
        harness.started_sessions().len(),
        1,
        "non-LSP gd target should keep active session running"
    );
    assert_no_did_open(&gd_md_msgs, readme);
    assert_eq!(
        harness.diagnostic_count_for(ws_a_main),
        1,
        "ws_a_main diagnostics should survive non-LSP gd jump"
    );

    // Returning to ws_a keeps session and diagnostics intact without duplicate didOpen.
    press_ctrl_o(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        ws_a_main,
        "Ctrl-o should return to ws_a_main"
    );
    assert_eq!(
        harness.started_sessions().len(),
        1,
        "returning to ws_a_main should not restart session"
    );
    assert_eq!(
        harness.diagnostic_count_for(ws_a_main),
        1,
        "ws_a_main diagnostics should remain after Ctrl-o"
    );
    assert_no_did_open(&harness.drain_messages(session_1), ws_a_main);

    // Explicitly opening a second same-language workspace directly still restarts LSP.
    harness
        .app
        .open_file_in_tab(ws_b_lib, OpenMode::ExistingOnly)
        .unwrap();
    assert_eq!(
        harness.started_sessions(),
        vec![
            StartedSession::new(Language::Rust, Some("/ws/ws_a"), 1),
            StartedSession::new(Language::Rust, Some("/ws/ws_b"), 2),
        ],
        "direct open of second workspace should restart LSP at /ws/ws_b"
    );
}

#[test]
fn jumplist_reopening_closed_external_tab_via_ctrl_i_reuses_session_and_preserves_diagnostics() {
    let app_main = "/ws/proj/src/main.rs";
    let dep_lib = "/cargo/registry/dep_a/src/lib.rs";
    let mut harness = LspSessionHarness::new(
        "/ws/proj",
        &[
            ("/ws/proj/Cargo.toml", "[package]\nname = \"proj\"\n"),
            (app_main, "fn main() { dep_a::go(); }\n"),
            (
                "/cargo/registry/dep_a/Cargo.toml",
                "[package]\nname = \"dep_a\"\n",
            ),
            (dep_lib, "pub fn header() {}\npub fn go() {}\n"),
        ],
    );

    harness
        .app
        .open_file_in_tab(app_main, OpenMode::ExistingOnly)
        .unwrap();
    let session_id = harness.init_latest_session();
    let _ = harness.drain_messages(session_id);
    harness.publish_diagnostic(session_id, app_main, 0, "keep me");

    // Jump into dep_a line 1 col 7, then Ctrl-o back to main.rs (saves dep_a as live head).
    let gd_msgs = harness.trigger_gd_and_reply(session_id, dep_lib, 1, 7);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_lib,
        "gd should activate dep_lib tab"
    );
    let dep_offset = harness.app.active_viewport().cursor_index();
    assert_did_open_sent(&gd_msgs, dep_lib);

    press_ctrl_o(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        app_main,
        "Ctrl-o should return to app_main"
    );

    // Switch to dep_a and close it via <Space>c.
    press_next_tab(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_lib,
        "gt should switch to dep_lib"
    );
    press_close_tab(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        app_main,
        "closing dep_lib should return focus to app_main"
    );
    let close_msgs = harness.drain_messages(session_id);
    assert_did_close_sent(&close_msgs, dep_lib);
    assert_eq!(
        harness.diagnostic_count_for(app_main),
        1,
        "app_main diagnostics should survive closing dep_lib"
    );

    // Ctrl-i reopens dep_a at saved cursor, reusing session 1 with zero restarts.
    press_ctrl_i(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_lib,
        "Ctrl-i should reopen closed dep_lib tab"
    );
    assert_eq!(
        harness.app.active_viewport().cursor_index(),
        dep_offset,
        "reopened dep_lib should restore saved cursor offset"
    );
    assert_eq!(
        harness.started_sessions(),
        vec![StartedSession::new(
            Language::Rust,
            Some("/ws/proj"),
            session_id
        )],
        "Ctrl-i reopen of dep_lib should reuse originating session"
    );
    let reopen_msgs = harness.drain_messages(session_id);
    assert_did_open_sent(&reopen_msgs, dep_lib);
    assert_eq!(
        harness.diagnostic_count_for(app_main),
        1,
        "app_main diagnostics should survive Ctrl-i reopen"
    );

    // Hover works immediately on reopened dep_a.
    press_key(&mut harness.app, KeyCode::Char('K'));
    assert_hover_sent(&harness.drain_messages(session_id), dep_lib);

    // Subsequent Ctrl-o / Ctrl-i / gt / gT hops keep reusing session 1.
    press_ctrl_o(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        app_main,
        "Ctrl-o should jump back to app_main"
    );
    press_ctrl_i(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_lib,
        "Ctrl-i should jump forward to dep_lib"
    );
    press_next_tab(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        app_main,
        "gt should switch to app_main"
    );
    press_prev_tab(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_lib,
        "gT should switch back to dep_lib"
    );

    let hop_msgs = harness.drain_messages(session_id);
    assert_eq!(
        harness.started_sessions().len(),
        1,
        "subsequent hops after reopen should reuse session"
    );
    assert_no_did_open(&hop_msgs, app_main);
    assert_no_did_open(&hop_msgs, dep_lib);
    assert_eq!(
        harness.diagnostic_count_for(app_main),
        1,
        "app_main diagnostics should remain after hops"
    );
}

#[test]
fn jumplist_reopening_closed_external_tab_via_ctrl_o_reuses_session() {
    let app_main = "/ws/proj/src/main.rs";
    let dep_a_lib = "/cargo/registry/dep_a/src/lib.rs";
    let dep_b_lib = "/cargo/registry/dep_b/src/lib.rs";
    let mut harness = LspSessionHarness::new(
        "/ws/proj",
        &[
            ("/ws/proj/Cargo.toml", "[package]\nname = \"proj\"\n"),
            (app_main, "fn main() { dep_a::go(); }\n"),
            (
                "/cargo/registry/dep_a/Cargo.toml",
                "[package]\nname = \"dep_a\"\n",
            ),
            (dep_a_lib, "pub fn go() { dep_b::inner(); }\n"),
            (
                "/cargo/registry/dep_b/Cargo.toml",
                "[package]\nname = \"dep_b\"\n",
            ),
            (dep_b_lib, "pub fn inner() {}\n"),
        ],
    );

    harness
        .app
        .open_file_in_tab(app_main, OpenMode::ExistingOnly)
        .unwrap();
    let session_1 = harness.init_latest_session();
    let _ = harness.drain_messages(session_1);
    harness.publish_diagnostic(session_1, app_main, 0, "keep diag");

    let _ = harness.trigger_gd_and_reply(session_1, dep_a_lib, 0, 7);
    let _ = harness.trigger_gd_and_reply(session_1, dep_b_lib, 0, 7);
    assert_eq!(
        harness.started_sessions().len(),
        1,
        "chained gd into dep_a and dep_b should reuse session 1"
    );

    // Close dep_a, return focus to dep_b, then Ctrl-o reopens dep_a on session 1.
    harness.app.switch_tab(1);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_a_lib,
        "switch_tab(1) should focus dep_a_lib"
    );
    press_close_tab(&mut harness.app);
    assert_did_close_sent(&harness.drain_messages(session_1), dep_a_lib);

    harness.app.switch_tab(1);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_b_lib,
        "switch_tab(1) after closing dep_a should focus dep_b_lib"
    );
    press_ctrl_o(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_a_lib,
        "Ctrl-o should reopen closed dep_a_lib tab"
    );
    assert_eq!(
        harness.started_sessions().len(),
        1,
        "Ctrl-o reopen of dep_a_lib should reuse session 1"
    );
    assert_did_open_sent(&harness.drain_messages(session_1), dep_a_lib);
    assert_eq!(
        harness.diagnostic_count_for(app_main),
        1,
        "app_main diagnostics should survive Ctrl-o reopen"
    );
}

#[test]
fn jumplist_reopening_closed_external_tab_in_rootless_session_reuses_lsp() {
    let solo = "/scratch/solo.rs";
    let dep_a_lib = "/cargo/registry/dep_a/src/lib.rs";
    let mut harness = LspSessionHarness::new(
        "/scratch",
        &[
            (solo, "fn main() { dep_a::go(); }\n"),
            (
                "/cargo/registry/dep_a/Cargo.toml",
                "[package]\nname = \"dep_a\"\n",
            ),
            (dep_a_lib, "pub fn go() {}\n"),
        ],
    );
    harness
        .app
        .open_file_in_tab(solo, OpenMode::ExistingOnly)
        .unwrap();
    let solo_session = harness.init_latest_session();
    let _ = harness.drain_messages(solo_session);

    let _ = harness.trigger_gd_and_reply(solo_session, dep_a_lib, 0, 7);
    press_ctrl_o(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        solo,
        "Ctrl-o should return to solo.rs"
    );
    press_next_tab(&mut harness.app);
    press_close_tab(&mut harness.app);
    assert_did_close_sent(&harness.drain_messages(solo_session), dep_a_lib);

    press_ctrl_i(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_a_lib,
        "Ctrl-i should reopen closed dep_a_lib tab"
    );
    assert_eq!(
        harness.started_sessions(),
        vec![StartedSession::new(Language::Rust, None, solo_session)],
        "Ctrl-i reopen in rootless session should keep root=None without restarting"
    );
    assert_did_open_sent(&harness.drain_messages(solo_session), dep_a_lib);
}

#[test]
fn jumplist_reopening_closed_independent_workspace_tab_restarts_lsp_for_its_root() {
    let ws_a_lib = "/ws/ws_a/src/lib.rs";
    let ws_b_lib = "/ws/ws_b/src/lib.rs";
    let mut harness = LspSessionHarness::new(
        "/ws",
        &[
            ("/ws/ws_a/Cargo.toml", "[package]\nname = \"ws_a\"\n"),
            (ws_a_lib, "pub fn a() {}\n"),
            ("/ws/ws_b/Cargo.toml", "[package]\nname = \"ws_b\"\n"),
            (ws_b_lib, "pub fn b() {}\n"),
        ],
    );

    let assert_last_ws_b = |harness: &LspSessionHarness| {
        assert_eq!(
            harness
                .started_sessions()
                .last()
                .map(|s| (&s.language, &s.root_path)),
            Some((&Language::Rust, &Some(PathBuf::from("/ws/ws_b")))),
            "expected latest LSP session to be rooted at /ws/ws_b"
        );
    };

    // Open ws_a and independently open ws_b (DetectFromPath).
    harness
        .app
        .open_file_in_tab(ws_a_lib, OpenMode::ExistingOnly)
        .unwrap();
    let _ = harness.init_latest_session();
    harness
        .app
        .open_file_in_tab(ws_b_lib, OpenMode::ExistingOnly)
        .unwrap();
    let _ = harness.init_latest_session();

    // Return to ws_a, gd to already-open ws_b, Ctrl-o back to ws_a, close ws_b, then Ctrl-i.
    harness.app.switch_tab(0);
    let session_a2 = harness.init_latest_session();
    let _ = harness.drain_messages(session_a2);

    let _ = harness.trigger_gd_and_reply(session_a2, ws_b_lib, 0, 7);
    let session_b2 = harness.init_latest_session();
    let _ = harness.drain_messages(session_b2);

    press_ctrl_o(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        ws_a_lib,
        "Ctrl-o should return to ws_a_lib"
    );
    let _ = harness.init_latest_session();

    harness.app.switch_tab(1);
    assert_eq!(
        harness.app.active_document().file_path,
        ws_b_lib,
        "switch_tab(1) should focus ws_b_lib"
    );
    let _ = harness.init_latest_session();
    press_close_tab(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        ws_a_lib,
        "closing ws_b_lib should focus ws_a_lib"
    );
    let _ = harness.init_latest_session();

    let count_before_ctrl_i = harness.started_sessions().len();
    press_ctrl_i(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        ws_b_lib,
        "Ctrl-i should reopen closed ws_b_lib tab"
    );
    assert_eq!(
        harness.started_sessions().len(),
        count_before_ctrl_i + 1,
        "Ctrl-i reopen of independent ws_b should start a new session"
    );
    assert_last_ws_b(&harness);
    let session_b_ctrl_i = harness.init_latest_session();
    assert_did_open_sent(&harness.drain_messages(session_b_ctrl_i), ws_b_lib);

    // From ws_b, gd to already-open ws_a, close ws_b, then Ctrl-o back to ws_b.
    let _ = harness.trigger_gd_and_reply(session_b_ctrl_i, ws_a_lib, 0, 7);
    assert_eq!(
        harness.app.active_document().file_path,
        ws_a_lib,
        "gd from ws_b should focus already-open ws_a_lib"
    );
    let _ = harness.init_latest_session();

    harness.app.switch_tab(1);
    assert_eq!(
        harness.app.active_document().file_path,
        ws_b_lib,
        "switch_tab(1) should focus ws_b_lib"
    );
    let _ = harness.init_latest_session();
    press_close_tab(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        ws_a_lib,
        "closing ws_b_lib should focus ws_a_lib"
    );
    let _ = harness.init_latest_session();

    let count_before_ctrl_o = harness.started_sessions().len();
    press_ctrl_o(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        ws_b_lib,
        "Ctrl-o should reopen closed ws_b_lib tab"
    );
    assert_eq!(
        harness.started_sessions().len(),
        count_before_ctrl_o + 1,
        "Ctrl-o reopen of independent ws_b should start a new session"
    );
    assert_last_ws_b(&harness);
    let session_b_ctrl_o = harness.init_latest_session();
    assert_did_open_sent(&harness.drain_messages(session_b_ctrl_o), ws_b_lib);
}

#[test]
fn closing_last_tab_stops_lsp_and_resets_jumplist_root_affinities() {
    let app_main = "/ws/proj/src/main.rs";
    let dep_lib = "/cargo/registry/dep_a/src/lib.rs";
    let mut harness = LspSessionHarness::new(
        "/ws/proj",
        &[
            ("/ws/proj/Cargo.toml", "[package]\nname = \"proj\"\n"),
            (app_main, "fn main() { dep_a::go(); }\n"),
            (
                "/cargo/registry/dep_a/Cargo.toml",
                "[package]\nname = \"dep_a\"\n",
            ),
            (dep_lib, "pub fn go() {}\n"),
        ],
    );

    harness
        .app
        .open_file_in_tab(app_main, OpenMode::ExistingOnly)
        .unwrap();
    let session_1 = harness.init_latest_session();
    let _ = harness.drain_messages(session_1);

    let _ = harness.trigger_gd_and_reply(session_1, dep_lib, 0, 7);
    press_ctrl_o(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        app_main,
        "Ctrl-o should return to app_main"
    );

    // Close external dep tab, then close the last remaining project tab.
    press_next_tab(&mut harness.app);
    press_close_tab(&mut harness.app);
    press_close_tab(&mut harness.app);

    assert!(
        harness.app.editor().is_none(),
        "closing last tab should leave editor screen"
    );
    assert!(
        !harness.app.lsp.has_session(),
        "closing last tab should stop active LSP session"
    );
    let close_msgs = harness.drain_messages(session_1);
    assert_did_close_sent(&close_msgs, dep_lib);
    assert_did_close_sent(&close_msgs, app_main);

    // Reopening dep_a directly starts a fresh session rooted at /cargo/registry/dep_a.
    harness
        .app
        .open_file_in_tab(dep_lib, OpenMode::ExistingOnly)
        .unwrap();
    assert_eq!(
        harness.started_sessions(),
        vec![
            StartedSession::new(Language::Rust, Some("/ws/proj"), 1),
            StartedSession::new(Language::Rust, Some("/cargo/registry/dep_a"), 2),
        ],
        "opening dep_lib after closing last tab should start fresh at dep_a root"
    );

    // Old jump list history was cleared when closing the last tab.
    press_ctrl_o(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_lib,
        "Ctrl-o should be a no-op after jump list was cleared"
    );
    assert_eq!(
        harness.app.editor().unwrap().len(),
        1,
        "Ctrl-o should not reopen old tabs after reset"
    );
    press_ctrl_i(&mut harness.app);
    assert_eq!(
        harness.app.active_document().file_path,
        dep_lib,
        "Ctrl-i should be a no-op after jump list was cleared"
    );
    assert_eq!(
        harness.app.editor().unwrap().len(),
        1,
        "Ctrl-i should not reopen old tabs after reset"
    );
    assert_eq!(
        harness.started_sessions().len(),
        2,
        "no-op Ctrl-o/Ctrl-i should not restart LSP"
    );
}

#[test]
fn remove_unused_imports_code_action_keeps_cursor_and_viewport_stable() {
    let mut lines = vec![
        "use std::collections::HashMap;".to_string(),
        "use std::io::Write;".to_string(),
        "use std::fmt::Display;".to_string(),
        "".to_string(),
        "fn main() {".to_string(),
    ];
    for i in 0..40 {
        lines.push(format!("    let _x{i} = {i};"));
    }
    lines.push("}".to_string());
    let initial = lines.join("\n") + "\n";

    // Exact multi-edit payload shape emitted by rust-analyzer's "Remove all unused imports"
    // assist when removing `use std::io::Write;`: it rewrites line 1 into `use std::fmt::Display;`,
    // inserts the entire file tail at the end of line 1, and deletes lines 2..46.
    let mut body_insert = String::from("\n\nfn main() {\n");
    for i in 0..40 {
        use std::fmt::Write;
        let _ = writeln!(body_insert, "    let _x{i} = {i};");
    }
    body_insert.push('}');
    let ra_edits = vec![
        TextEdit::new(
            LspRange::new(LspPosition::new(1, 9), LspPosition::new(1, 11)),
            "fmt".to_string(),
        ),
        TextEdit::new(
            LspRange::new(LspPosition::new(1, 13), LspPosition::new(1, 18)),
            "Display".to_string(),
        ),
        TextEdit::new(
            LspRange::new(LspPosition::new(1, 19), LspPosition::new(1, 19)),
            body_insert,
        ),
        TextEdit::new(
            LspRange::new(LspPosition::new(2, 0), LspPosition::new(46, 0)),
            String::new(),
        ),
    ];

    let expected_text = {
        let mut expected_lines = lines.clone();
        expected_lines.remove(1);
        expected_lines.join("\n") + "\n"
    };

    let cases = [
        ("line0_col4", LspPosition::new(0, 4), LspPosition::new(0, 4)),
        (
            "line1_col10",
            LspPosition::new(1, 10),
            LspPosition::new(1, 0),
        ),
        ("line2_col4", LspPosition::new(2, 4), LspPosition::new(1, 4)),
        ("line4_col0", LspPosition::new(4, 0), LspPosition::new(3, 0)),
    ];

    for (name, cursor_pos, expected_pos) in cases {
        let mem = MemoryFs::with_cwd("/ws");
        let file_path = "/ws/main.rs";
        mem.add_file(file_path, &initial);
        let (_ui_tx, ui_rx) = mpsc::channel();
        let (lsp_tx, lsp_rx) = mpsc::channel();
        let mut app = App::with_viewport(&initial, 80, 20, false, file_path.to_string(), ui_rx);
        app.set_fs(mem);
        app.active_document_mut().compute_line_starts_with_no_wrap();
        app.lsp.attach_channel_for_test(lsp_tx);
        app.lsp_did_open();
        let _ = lsp_rx.try_recv().unwrap();
        let doc_uri = app.active_document().lsp.uri().cloned().unwrap();

        let off = app.lsp_position_to_byte_offset(cursor_pos);
        app.jump_to_byte_offset(off);
        let _ = app.render_to_buffer();

        let mut changes = HashMap::new();
        changes.insert(doc_uri, ra_edits.clone());
        let action = CodeActionResponse::CodeAction(CodeAction {
            title: "Remove all unused imports".to_string(),
            kind: Some(gen_lsp_types::CodeActionKind::QuickFix),
            edit: Some(WorkspaceEdit {
                changes: Some(changes),
                ..Default::default()
            }),
            ..Default::default()
        });
        let version = app.active_document().lsp.version();
        app.active_document_mut().code_actions.begin_fetch(version);
        app.handle_lsp_code_actions(vec![action]);
        press_key(&mut app, KeyCode::Enter);
        let _ = app.render_to_buffer();

        let mut actual_text = String::new();
        app.active_document().tree().get_text(&mut actual_text);
        assert_eq!(actual_text, expected_text, "[{name}] buffer text mismatch");

        let after_pos = app.byte_offset_to_lsp_position(app.active_viewport().cursor_index());
        assert_eq!(
            after_pos, expected_pos,
            "[{name}] cursor jumped unexpectedly"
        );
        assert_eq!(
            app.active_viewport()
                .top_visible_line()
                .hard_line_info
                .hard_line_no,
            0,
            "[{name}] viewport should stay anchored at top"
        );
        assert_eq!(
            app.active_viewport().row_number(),
            expected_pos.line as usize,
            "[{name}] visible row should match expected line"
        );
    }
}

#[test]
fn remove_unused_imports_preserves_diagnostics_jumplist_and_multiline_replacement_cursor() {
    // 1. Noisy whole-file rewrite removing two distant unused imports must preserve
    //    diagnostics and jump-list marks on unchanged middle lines.
    let mut lines = vec!["use std::collections::HashMap;".to_string()];
    for i in 0..30 {
        lines.push(format!("fn f_{i}() -> usize {{ {i} }}"));
    }
    lines.push("mod tests {".to_string());
    lines.push("    use std::fmt::Display;".to_string());
    lines.push("    fn t() {}".to_string());
    lines.push("}".to_string());
    let initial = lines.join("\n") + "\n";

    let mut target_lines = lines.clone();
    target_lines.remove(32);
    target_lines.remove(0);
    let target = target_lines.join("\n") + "\n";

    let mem = MemoryFs::with_cwd("/ws");
    let file_path = "/ws/distant.rs";
    mem.add_file(file_path, &initial);
    let (_ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, lsp_rx) = mpsc::channel();
    let mut app = App::with_viewport(&initial, 80, 20, false, file_path.to_string(), ui_rx);
    app.set_fs(mem);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.lsp.attach_channel_for_test(lsp_tx);
    app.lsp_did_open();
    let _ = lsp_rx.try_recv().unwrap();
    let doc_uri = app.active_document().lsp.uri().cloned().unwrap();

    // Place a diagnostic on line 15 (`fn f_14`) and jump-list mark on line 10 (`fn f_9`),
    // then move cursor to line 15.
    app.handle_lsp_diagnostics(
        &doc_uri,
        Some(0),
        vec![make_diag(
            15,
            3,
            7,
            DiagnosticSeverity::Warning,
            "middle warning",
        )],
    );
    let line10_off = app.lsp_position_to_byte_offset(LspPosition::new(10, 3));
    let line15_off = app.lsp_position_to_byte_offset(LspPosition::new(15, 3));
    app.jump_to_byte_offset(line10_off);
    app.jump_to_byte_offset_recording_origin(line15_off);

    let mut changes = HashMap::new();
    changes.insert(
        doc_uri,
        vec![TextEdit::new(
            LspRange::new(LspPosition::new(0, 0), LspPosition::new(35, 0)),
            target,
        )],
    );
    app.apply_workspace_edit(&WorkspaceEdit {
        changes: Some(changes),
        ..Default::default()
    });

    // Cursor stayed on `fn f_14` (now line 14, col 3), diagnostic shifted to line 14,
    // and Ctrl-o jumps back to `fn f_9` (now line 9).
    assert_eq!(
        app.byte_offset_to_lsp_position(app.active_viewport().cursor_index()),
        LspPosition::new(14, 3)
    );
    assert_eq!(
        app.active_document().diagnostics.line_severity(14),
        Some(DiagnosticSeverity::Warning)
    );
    press_ctrl_o(&mut app);
    assert_eq!(app.active_document().current_hard_line(), 9);

    // 2. Even when a WorkspaceEdit genuinely rewrites every line of a 25-line block
    //    containing the cursor, cursor stays at its relative line instead of jumping
    //    to the end of the replacement (bottom of the visible window).
    let mut block_lines = vec!["fn main() {".to_string()];
    for i in 0..25 {
        block_lines.push(format!("    let x_{i} = {i};"));
    }
    block_lines.push("}".to_string());
    let block_initial = block_lines.join("\n") + "\n";
    let mut block_reindented = vec!["fn main() {".to_string()];
    for i in 0..25 {
        block_reindented.push(format!("        let x_{i} = {i};"));
    }
    block_reindented.push("}".to_string());
    let block_after = block_reindented.join("\n") + "\n";

    let mem2 = MemoryFs::with_cwd("/ws");
    let file2 = "/ws/reindent.rs";
    mem2.add_file(file2, &block_initial);
    let (_ui_tx2, ui_rx2) = mpsc::channel();
    let (lsp_tx2, lsp_rx2) = mpsc::channel();
    let mut app2 = App::with_viewport(&block_initial, 80, 15, false, file2.to_string(), ui_rx2);
    app2.set_fs(mem2);
    app2.active_document_mut()
        .compute_line_starts_with_no_wrap();
    app2.lsp.attach_channel_for_test(lsp_tx2);
    app2.lsp_did_open();
    let _ = lsp_rx2.try_recv().unwrap();
    let doc_uri2 = app2.active_document().lsp.uri().cloned().unwrap();

    let cursor_line3 = app2.lsp_position_to_byte_offset(LspPosition::new(3, 4));
    app2.jump_to_byte_offset(cursor_line3);
    let mut changes2 = HashMap::new();
    changes2.insert(
        doc_uri2,
        vec![TextEdit::new(
            LspRange::new(LspPosition::new(0, 0), LspPosition::new(27, 0)),
            block_after,
        )],
    );
    app2.apply_workspace_edit(&WorkspaceEdit {
        changes: Some(changes2),
        ..Default::default()
    });
    assert_eq!(app2.active_document().current_hard_line(), 3);
    assert_eq!(app2.active_viewport().row_number(), 3);
    assert_eq!(
        app2.active_viewport()
            .top_visible_line()
            .hard_line_info
            .hard_line_no,
        0
    );
}

#[test]
fn js_ts_resolved_function_completions_insert_parens_and_position_cursor() {
    use gen_lsp_types::InsertTextFormat;

    for (file_path, prefix, label, resolved_snippet, expected_line, expected_cursor_col) in [
        // 0-arg function: cursor lands after `)`.
        (
            "/ws/src/app.ts",
            "res",
            "resetAll",
            "resetAll()$0",
            "resetAll()\n",
            "resetAll()".len(),
        ),
        // 1-arg function in .js: cursor lands inside `()`.
        (
            "/ws/src/util.js",
            "gre",
            "greet",
            "greet(${1:name})$0",
            "greet()\n",
            "greet(".len(),
        ),
        // Multi-arg function in .tsx: collapses empty placeholders to `()` with cursor inside.
        (
            "/ws/resources/pages/Home.tsx",
            "ren",
            "renderCard",
            "renderCard(${1:title}, ${2:count})$0",
            "renderCard()\n",
            "renderCard(".len(),
        ),
        // Multi-arg function in .jsx: collapses empty placeholders to `()` with cursor inside.
        (
            "/ws/resources/pages/Card.jsx",
            "jsx",
            "jsxFn",
            "jsxFn(${1:label}, ${2:active})$0",
            "jsxFn()\n",
            "jsxFn(".len(),
        ),
    ] {
        let initial = format!("{prefix}\n");
        let (_ui_tx, ui_rx) = mpsc::channel();
        let (lsp_tx, lsp_rx) = mpsc::channel();
        let mut app = App::with_viewport(&initial, 80, 24, false, file_path.to_string(), ui_rx);
        app.active_document_mut().compute_line_starts_with_no_wrap();
        app.active_viewport_mut().set_cursor_index(prefix.len());
        app.active_document_mut().mode = Mode::Insert;
        app.lsp.attach_channel_for_test(lsp_tx);
        app.lsp.set_capabilities_for_test(ServerCapabilities {
            completion_provider: Some(gen_lsp_types::CompletionOptions {
                resolve_provider: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        });
        app.active_document_mut().lsp.mark_opened();

        // Simulate initial completion list from typescript-language-server (insertText not yet attached).
        app.active_document_mut()
            .completion
            .open_for_test(vec![CompletionItem {
                label: label.to_string(),
                kind: Some(CompletionItemKind::Function),
                insert_text_format: Some(InsertTextFormat::Snippet),
                ..Default::default()
            }]);
        app.request_resolve_selected_completion();
        assert!(
            matches!(
                lsp_rx.try_recv().ok(),
                Some(ToLspMessage::Request { ref method, .. }) if method == "completionItem/resolve"
            ),
            "expected completionItem/resolve for {file_path}"
        );

        // Simulate resolved response from typescript-language-server with completeFunctionCalls: true.
        app.handle_lsp_completion_item_resolved(CompletionItem {
            label: label.to_string(),
            kind: Some(CompletionItemKind::Function),
            insert_text: Some(resolved_snippet.to_string()),
            insert_text_format: Some(InsertTextFormat::Snippet),
            ..Default::default()
        });

        app.accept_selected_completion();
        let mut text = String::new();
        app.active_document().tree().get_text(&mut text);
        assert_eq!(text, expected_line, "buffer text mismatch for {file_path}");
        assert_eq!(
            app.active_viewport().cursor_index(),
            expected_cursor_col,
            "cursor position mismatch for {file_path}"
        );
    }
}
