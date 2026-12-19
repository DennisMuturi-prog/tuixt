use serde_json::json;

use super::*;

#[test]
fn parses_work_done_progress_variants() {
    let begin = parse_work_done_progress(json!({
        "kind": "begin",
        "title": "Fetching",
        "message": "crates.io",
        "percentage": 10
    }));
    assert_eq!(
        begin,
        Some(LspProgressKind::Begin {
            title: "Fetching".to_string(),
            message: Some("crates.io".to_string()),
            percentage: Some(10),
        })
    );

    let report = parse_work_done_progress(json!({
        "kind": "report",
        "percentage": 75
    }));
    assert_eq!(
        report,
        Some(LspProgressKind::Report {
            message: None,
            percentage: Some(75),
        })
    );

    let end = parse_work_done_progress(json!({
        "kind": "end",
        "message": "finished"
    }));
    assert_eq!(
        end,
        Some(LspProgressKind::End {
            message: Some("finished".to_string()),
        })
    );

    assert_eq!(parse_work_done_progress(json!({"kind": "other"})), None);
}

#[test]
fn handles_code_action_and_formatting_responses() {
    let (tx, rx) = mpsc::channel();

    // CodeAction list response
    handle_pending_response(
        LspRequestKind::CodeAction,
        Response::new_ok(
            1.into(),
            json!([
                {
                    "title": "Add semicolon",
                    "kind": "quickfix",
                    "isPreferred": true
                },
                {
                    "title": "Run tests",
                    "command": "rust-analyzer.runSingle"
                }
            ]),
        ),
        &tx,
    );
    match rx.try_recv().unwrap() {
        UIEvent::LspCodeActions { actions } => assert_eq!(actions.len(), 2),
        _ => panic!("expected LspCodeActions"),
    }

    // Formatting null response -> empty edits
    handle_pending_response(
        LspRequestKind::Formatting,
        Response::new_ok(2.into(), serde_json::Value::Null),
        &tx,
    );
    match rx.try_recv().unwrap() {
        UIEvent::LspFormattingEdits { edits } => assert!(edits.is_empty()),
        _ => panic!("expected empty LspFormattingEdits"),
    }

    // Formatting edits response
    handle_pending_response(
        LspRequestKind::Formatting,
        Response::new_ok(
            3.into(),
            json!([{
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 0, "character": 5 }
                },
                "newText": "let x"
            }]),
        ),
        &tx,
    );
    match rx.try_recv().unwrap() {
        UIEvent::LspFormattingEdits { edits } => {
            assert_eq!(edits.len(), 1);
            assert_eq!(edits[0].new_text, "let x");
        }
        _ => panic!("expected LspFormattingEdits"),
    }

    // Cancelled error (-32800) is silently ignored
    handle_pending_response(
        LspRequestKind::Formatting,
        Response::new_err(4.into(), -32800, "cancelled".to_string()),
        &tx,
    );
    assert!(rx.try_recv().is_err());

    // Real error emits LspRequestFailed
    handle_pending_response(
        LspRequestKind::Formatting,
        Response::new_err(5.into(), -32603, "rustfmt failed".to_string()),
        &tx,
    );
    match rx.try_recv().unwrap() {
        UIEvent::LspRequestFailed { kind, message } => {
            assert_eq!(kind, LspRequestKind::Formatting);
            assert_eq!(message, "rustfmt failed");
        }
        _ => panic!("expected LspRequestFailed"),
    }
}

#[test]
fn handles_completion_resolve_response_and_cancel() {
    let (tx, rx) = mpsc::channel();

    handle_pending_response(
        LspRequestKind::CompletionResolve,
        Response::new_ok(
            10.into(),
            json!({
                "label": "println!",
                "detail": "macro_rules! println",
                "documentation": {
                    "kind": "markdown",
                    "value": "Prints to stdout."
                }
            }),
        ),
        &tx,
    );
    match rx.try_recv().unwrap() {
        UIEvent::LspCompletionItemResolved(item) => {
            assert_eq!(item.label, "println!");
            assert_eq!(item.detail.as_deref(), Some("macro_rules! println"));
            assert!(item.documentation.is_some());
        }
        _ => panic!("expected LspCompletionItemResolved"),
    }

    // Cancelled error (-32800) is silently ignored
    handle_pending_response(
        LspRequestKind::CompletionResolve,
        Response::new_err(11.into(), -32800, "cancelled".to_string()),
        &tx,
    );
    assert!(rx.try_recv().is_err());
}
