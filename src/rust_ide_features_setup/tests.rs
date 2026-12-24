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
        1,
        &tx,
    );
    match rx.try_recv().unwrap() {
        UIEvent::LspCodeActions { actions, .. } => assert_eq!(actions.len(), 2),
        _ => panic!("expected LspCodeActions"),
    }

    // Formatting null response -> empty edits
    handle_pending_response(
        LspRequestKind::Formatting,
        Response::new_ok(2.into(), serde_json::Value::Null),
        1,
        &tx,
    );
    match rx.try_recv().unwrap() {
        UIEvent::LspFormattingEdits { edits, .. } => assert!(edits.is_empty()),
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
        1,
        &tx,
    );
    match rx.try_recv().unwrap() {
        UIEvent::LspFormattingEdits { edits, .. } => {
            assert_eq!(edits.len(), 1);
            assert_eq!(edits[0].new_text, "let x");
        }
        _ => panic!("expected LspFormattingEdits"),
    }

    // Cancelled error (-32800) is silently ignored
    handle_pending_response(
        LspRequestKind::Formatting,
        Response::new_err(4.into(), -32800, "cancelled".to_string()),
        1,
        &tx,
    );
    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));

    // Real error emits LspRequestFailed
    handle_pending_response(
        LspRequestKind::Formatting,
        Response::new_err(5.into(), -32603, "rustfmt failed".to_string()),
        1,
        &tx,
    );
    match rx.try_recv().unwrap() {
        UIEvent::LspRequestFailed { kind, message, .. } => {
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
        1,
        &tx,
    );
    match rx.try_recv().unwrap() {
        UIEvent::LspCompletionItemResolved { item, .. } => {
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
        1,
        &tx,
    );
    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
}

#[test]
fn handle_initialized_response_reports_errors_and_parse_failures() {
    let (ui_tx, ui_rx) = mpsc::channel();
    let (lsp_tx, _lsp_rx) = mpsc::channel();

    assert!(!handle_initialized_response(
        7,
        lsp_tx.clone(),
        Response::new_err(0.into(), -32603, "boom".to_string()),
        &ui_tx,
    ));
    assert!(matches!(
        ui_rx.try_recv().unwrap(),
        UIEvent::LspSetupFailed { session_id: 7, message } if message == "boom"
    ));

    assert!(!handle_initialized_response(
        7,
        lsp_tx,
        Response::new_ok(0.into(), json!({ "not_capabilities": true })),
        &ui_tx,
    ));
    assert!(matches!(
        ui_rx.try_recv().unwrap(),
        UIEvent::LspSetupFailed { session_id: 7, message } if message.contains("Failed to parse")
    ));
}

#[test]
fn handle_request_sends_jsonrpc_error_responses() {
    let (ui_tx, _ui_rx) = mpsc::channel();
    let mut captured = None;
    handle_request(
        Request {
            id: 1.into(),
            method: "unknown/method".to_string(),
            params: json!({}),
        },
        &ui_tx,
        |resp| captured = Some(resp),
    );
    match captured.unwrap().response_result {
        Err(err) => assert_eq!(err.code, JSONRPC_METHOD_NOT_FOUND),
        Ok(_) => panic!("expected MethodNotFound error"),
    }

    let mut captured2 = None;
    handle_request(
        Request {
            id: 2.into(),
            method: "window/workDoneProgress/create".to_string(),
            params: json!({ "bad": true }),
        },
        &ui_tx,
        |resp| captured2 = Some(resp),
    );
    match captured2.unwrap().response_result {
        Err(err) => assert_eq!(err.code, JSONRPC_INVALID_PARAMS),
        Ok(_) => panic!("expected InvalidParams error"),
    }
}

#[test]
fn handles_completion_and_execute_command_errors_and_cancels() {
    let (tx, rx) = mpsc::channel();

    // Completion cancel (-32800) must not emit empty completions or error
    handle_pending_response(
        LspRequestKind::Completion,
        Response::new_err(20.into(), -32800, "cancelled".to_string()),
        1,
        &tx,
    );
    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));

    // Completion parse error emits LspRequestFailed
    handle_pending_response(
        LspRequestKind::Completion,
        Response::new_ok(21.into(), json!({ "invalid": 1 })),
        1,
        &tx,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        UIEvent::LspRequestFailed {
            kind: LspRequestKind::Completion,
            ..
        }
    ));

    // CompletionResolve parse error emits LspRequestFailed
    handle_pending_response(
        LspRequestKind::CompletionResolve,
        Response::new_ok(22.into(), json!({ "missing_label": true })),
        1,
        &tx,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        UIEvent::LspRequestFailed {
            kind: LspRequestKind::CompletionResolve,
            ..
        }
    ));

    // ExecuteCommand cancel (-32800) is ignored
    handle_pending_response(
        LspRequestKind::ExecuteCommand,
        Response::new_err(23.into(), -32800, "cancelled".to_string()),
        1,
        &tx,
    );
    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
}

#[test]
fn find_rust_project_root_ignores_workspace_in_comments() {
    let dir = std::env::temp_dir().join(format!("tuixt_ws_test_{}", std::process::id()));
    let sub = dir.join("crate_a").join("src");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(
        dir.join("Cargo.toml"),
        "# [workspace]\n[package]\nname = \"outer\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("crate_a").join("Cargo.toml"),
        "[package]\nname = \"inner\"\n",
    )
    .unwrap();
    let file = sub.join("lib.rs");
    std::fs::write(&file, "").unwrap();

    let root = find_rust_project_root(&file).unwrap();
    assert_eq!(root, std::fs::canonicalize(dir.join("crate_a")).unwrap());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pending_response_events_carry_request_token() {
    let (tx, rx) = mpsc::channel();
    handle_pending_response(
        LspRequestKind::CodeAction,
        Response::new_ok(1.into(), json!([])),
        77,
        &tx,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        UIEvent::LspCodeActions { token: 77, .. }
    ));
}

#[test]
fn workspace_header_matching_rejects_comments_and_strings() {
    assert!(is_workspace_table_header("[workspace]"));
    assert!(is_workspace_table_header("  [workspace] # root"));
    assert!(is_workspace_table_header("[ workspace ]"));
    assert!(!is_workspace_table_header("# [workspace]"));
    assert!(!is_workspace_table_header("name = \"[workspace]\""));
    assert!(!is_workspace_table_header("[workspace.package]"));
}

#[test]
fn rust_syntax_setup_returns_some() {
    let setup = rust_syntax_highlighting_setup();
    assert!(setup.is_some());
}

#[test]
fn c_syntax_setup_returns_some_and_unknown_returns_none() {
    assert!(c_syntax_highlighting_setup().is_some());
    assert!(syntax_highlighting_setup_for_language("c").is_some());
    assert!(syntax_highlighting_setup_for_language("rust").is_some());
    assert!(syntax_highlighting_setup_for_language("unknown").is_none());
}


#[test]
fn path_to_uri_supports_existing_and_nonexistent_paths() {
    let base = std::env::temp_dir().join(format!(
        "tuixt_uri_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&base).unwrap();
    let existing = base.join("existing.rs");
    std::fs::write(&existing, "").unwrap();
    let missing = base.join("missing.rs");

    let existing_uri = path_to_uri(&existing).unwrap();
    let missing_uri = path_to_uri(&missing).unwrap();
    assert!(existing_uri.0.as_str().starts_with("file://"));
    assert!(missing_uri.0.as_str().starts_with("file://"));
    assert!(existing_uri.0.as_str().ends_with("/existing.rs"));
    assert!(missing_uri.0.as_str().ends_with("/missing.rs"));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn find_rust_project_root_handles_bare_relative_path() {
    let cwd = std::fs::canonicalize(".").unwrap();
    let root = find_rust_project_root(Path::new("main.rs")).unwrap();
    assert_eq!(root, cwd);
}

#[test]
fn language_server_commands_cover_rust_and_c_family() {
    assert_eq!(language_server_command("rust"), Some("rust-analyzer"));
    assert_eq!(language_server_command("c"), Some("clangd"));
    assert_eq!(language_server_command("cpp"), Some("clangd"));
    assert_eq!(language_server_command("python"), None);
}

#[test]
fn find_c_project_root_finds_build_markers_and_ignores_unrelated_files() {
    let dir = std::env::temp_dir().join(format!(
        "tuixt_c_root_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let src = dir.join("src").join("nested");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(dir.join("CMakeLists.txt"), "project(demo C)\n").unwrap();
    let file = src.join("main.c");
    std::fs::write(&file, "").unwrap();

    let root = find_c_project_root(&file).unwrap();
    assert_eq!(root, std::fs::canonicalize(&dir).unwrap());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn find_c_project_root_ignores_makefile_directory_and_accepts_git_dir() {
    let dir = std::env::temp_dir().join(format!(
        "tuixt_c_root_dir_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let sub = dir.join("sub");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::create_dir_all(sub.join("Makefile")).unwrap();
    let file = sub.join("main.c");
    std::fs::write(&file, "").unwrap();

    let root = find_c_project_root(&file).unwrap();
    assert_eq!(root, std::fs::canonicalize(&dir).unwrap());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cancel_pending_requests_removes_matching_entries_and_notifies_server() {
    let pending = Arc::new(Mutex::new(HashMap::<RequestId, (LspRequestKind, u64)>::new()));
    {
        let mut map = pending.lock().unwrap();
        map.insert(1.into(), (LspRequestKind::Completion, 11));
        map.insert(2.into(), (LspRequestKind::CompletionResolve, 22));
        map.insert(3.into(), (LspRequestKind::Completion, 33));
    }
    let mut writer = BufWriter::new(Vec::<u8>::new());
    cancel_pending_requests(&pending, &mut writer, LspRequestKind::Completion).unwrap();

    let remaining = pending.lock().unwrap();
    assert_eq!(remaining.len(), 1);
    assert!(remaining.contains_key(&RequestId::from(2)));
    drop(remaining);

    let bytes = writer.into_inner().unwrap();
    let mut cursor = std::io::Cursor::new(bytes);
    let mut cancelled_ids = Vec::new();
    while let Some(msg) = Message::read(&mut cursor).unwrap() {
        match msg {
            Message::Notification(n) if n.method == "$/cancelRequest" => {
                cancelled_ids.push(n.params["id"].as_i64().unwrap());
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }
    cancelled_ids.sort_unstable();
    assert_eq!(cancelled_ids, vec![1, 3]);
}

#[test]
fn initialize_lsp_completes_handshake_and_writes_initialized_notification() {
    let show_request = Request {
        id: 5.into(),
        method: "window/showMessageRequest".to_string(),
        params: json!({
            "type": 3,
            "message": "hello",
            "actions": []
        }),
    };
    let init_response = Response::new_ok(
        0.into(),
        json!({
            "capabilities": {
                "completionProvider": { "resolveProvider": true }
            }
        }),
    );
    let mut server_input = Vec::new();
    Message::Request(show_request)
        .write(&mut server_input)
        .unwrap();
    Message::Response(init_response)
        .write(&mut server_input)
        .unwrap();

    let (ui_tx, ui_rx) = mpsc::channel();
    let lifecycle = LspLifecycle::new();
    let connection = initialize_lsp(
        BufWriter::new(Vec::<u8>::new()),
        BufReader::new(std::io::Cursor::new(server_input)),
        None,
        "test-project".to_string(),
        &ui_tx,
        &lifecycle,
    )
    .expect("initialize should succeed");

    assert!(matches!(
        ui_rx.try_recv().unwrap(),
        UIEvent::LspInitialized { .. }
    ));
    assert!(matches!(ui_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));

    let output = connection.writer.into_inner().unwrap();
    let text = String::from_utf8_lossy(&output);
    assert!(text.contains("\"initialized\""));
    assert!(text.contains("\"result\":null"));
}

#[test]
fn initialize_lsp_aborts_when_shutdown_already_requested() {
    let (ui_tx, ui_rx) = mpsc::channel();
    let lifecycle = LspLifecycle::new();
    lifecycle.shutdown_requested.store(true, Ordering::Release);
    let result = initialize_lsp(
        BufWriter::new(Vec::<u8>::new()),
        BufReader::new(std::io::Cursor::new(Vec::<u8>::new())),
        None,
        "test-project".to_string(),
        &ui_tx,
        &lifecycle,
    );
    assert!(result.is_none());
    assert!(matches!(ui_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
}

struct FailingReader;

impl std::io::Read for FailingReader {
    fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "pipe closed",
        ))
    }
}

#[test]
fn reader_loop_reports_eof_and_read_errors() {
    let (ui_tx, ui_rx) = mpsc::channel();
    let (to_lsp_tx, to_lsp_rx) = mpsc::channel();
    let lifecycle = Arc::new(LspLifecycle::new());
    let (sender, _sender_rx) = mpsc::channel();
    *lifecycle.to_lsp_tx.lock().unwrap() = Some(sender);
    let state = LspThreadState::new(Arc::clone(&lifecycle));
    reader_loop(
        BufReader::new(std::io::Cursor::new(Vec::<u8>::new())),
        to_lsp_tx,
        ui_tx,
        state.clone(),
    );
    assert!(state.reader_exited.load(Ordering::Acquire));
    assert!(lifecycle.to_lsp_tx.lock().unwrap().is_none());
    assert!(matches!(
        ui_rx.try_recv().unwrap(),
        UIEvent::LspSetupFailed { session_id: 0, message } if message.contains("exited unexpectedly")
    ));
    assert!(matches!(
        to_lsp_rx.try_recv().unwrap(),
        ToLspMessage::Shutdown
    ));

    let (ui_tx, ui_rx) = mpsc::channel();
    let (to_lsp_tx, _to_lsp_rx) = mpsc::channel();
    let lifecycle = Arc::new(LspLifecycle::new());
    let state = LspThreadState::new(Arc::clone(&lifecycle));
    reader_loop(
        BufReader::new(FailingReader),
        to_lsp_tx,
        ui_tx,
        state,
    );
    assert!(matches!(
        ui_rx.try_recv().unwrap(),
        UIEvent::LspSetupFailed { session_id: 0, message } if message.contains("connection lost") && message.contains("pipe closed")
    ));
}

#[test]
fn writer_loop_issues_requests_cancels_stale_ones_and_exits_on_close() {
    let (tx, rx) = mpsc::channel();
    let lifecycle = Arc::new(LspLifecycle::new());
    let state = LspThreadState::new(Arc::clone(&lifecycle));

    tx.send(ToLspMessage::Request {
        method: "textDocument/completion".to_string(),
        params: json!({}),
        kind: LspRequestKind::Completion,
        token: 1,
    })
    .unwrap();
    tx.send(ToLspMessage::Request {
        method: "textDocument/completion".to_string(),
        params: json!({}),
        kind: LspRequestKind::Completion,
        token: 2,
    })
    .unwrap();
    tx.send(ToLspMessage::Notification(Notification {
        method: "textDocument/didChange".to_string(),
        params: json!({}),
    }))
    .unwrap();
    drop(tx);

    writer_loop(BufWriter::new(Vec::<u8>::new()), rx, state.clone());
    let pending = state.pending_requests.lock().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(*pending.values().next().unwrap(), (LspRequestKind::Completion, 2));
    assert!(!state.reader_exited.load(Ordering::Acquire));
}

#[test]
fn writer_loop_capture_contains_requests_cancel_and_exit() {
    struct SharedCapture(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedCapture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let captured = Arc::new(Mutex::new(Vec::new()));
    let (tx, rx) = mpsc::channel();
    let state = LspThreadState::new(Arc::new(LspLifecycle::new()));
    tx.send(ToLspMessage::Request {
        method: "textDocument/completion".to_string(),
        params: json!({}),
        kind: LspRequestKind::Completion,
        token: 1,
    })
    .unwrap();
    tx.send(ToLspMessage::Cancel(LspRequestKind::Completion))
        .unwrap();
    drop(tx);
    writer_loop(
        BufWriter::new(SharedCapture(Arc::clone(&captured))),
        rx,
        state,
    );
    let text = String::from_utf8_lossy(&captured.lock().unwrap()).to_string();
    assert!(text.contains("textDocument/completion"));
    assert!(text.contains("$/cancelRequest"));
    assert!(text.contains("exit"));
}

#[test]
fn handle_notification_forwards_show_message_progress_and_diagnostics() {
    let (tx, rx) = mpsc::channel();
    handle_notification(
        &tx,
        Notification {
            method: "window/showMessage".to_string(),
            params: json!({ "type": 1, "message": "show only" }),
        },
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        UIEvent::LspLogs { message, severity }
            if message == "show only" && severity == gen_lsp_types::MessageType::Error
    ));
    handle_notification(
        &tx,
        Notification {
            method: "window/logMessage".to_string(),
            params: json!({ "type": 3, "message": "log only" }),
        },
    );
    assert!(rx.try_recv().is_err());
    handle_notification(
        &tx,
        Notification {
            method: "$/progress".to_string(),
            params: json!({
                "token": "idx",
                "value": { "kind": "begin", "title": "Indexing" }
            }),
        },
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        UIEvent::LspProgress { .. }
    ));
}

#[test]
fn stderr_filter_hides_clangd_noise_and_formats_useful_messages() {
    let mut filter = StderrLogFilter::new("clangd");

    for noisy in [
        "",
        "I[13:50:11.392] clangd version 23.1.6 (Fedora 23.1.6-1.fc45)",
        "I[13:50:11.392] Features: linux",
        "I[13:50:11.392] PID: 74293",
        "I[13:50:11.392] Working directory: /home/user/project",
        "I[13:50:11.392] argv[0]: clangd",
        "I[13:50:11.392] <-- initialize(0)",
        "I[13:50:11.393] --> reply:initialize(0) 0 ms",
        "I[13:50:11.393] <-- textDocument/didOpen",
        "I[13:50:11.408] --> textDocument/publishDiagnostics",
        "I[13:50:11.400] Built preamble of size 243464 for file /tmp/main.c version 1 in 0.01 seconds",
        "I[13:50:11.467] Indexed c17 standard library: 2994 symbols, 12 filtered",
        "[/tmp]",
        "/usr/bin/clang -resource-dir=/usr/bin/../lib/clang/23 -- /tmp/main.c",
        "V[13:50:11.408] internal verbose detail",
        "E[13:50:11.408] --> textDocument/publishDiagnostics",
    ] {
        assert_eq!(filter.filter_line(noisy), None, "expected drop for: {noisy}");
    }

    assert_eq!(
        filter.filter_line("I[13:50:11.393] Failed to find compilation database for /tmp/main.c"),
        Some((
            "No compilation database found; using fallback flags".to_string(),
            gen_lsp_types::MessageType::Warning,
        ))
    );
    // Deduplicated per LSP session.
    assert_eq!(
        filter.filter_line("I[13:50:12.000] Failed to find compilation database for /tmp/other.c"),
        None
    );

    assert_eq!(
        filter.filter_line("W[13:50:11.500] Could not determine driver for main.c"),
        Some((
            "Could not determine driver for main.c".to_string(),
            gen_lsp_types::MessageType::Warning,
        ))
    );
    assert_eq!(
        filter.filter_line("E[13:50:11.501] Failed to parse .clangd config"),
        Some((
            "Failed to parse .clangd config".to_string(),
            gen_lsp_types::MessageType::Error,
        ))
    );
}

#[test]
fn stderr_filter_for_other_servers_surfaces_only_errors_and_warnings() {
    let mut filter = StderrLogFilter::new("rust-analyzer");
    assert_eq!(filter.filter_line("INFO starting server"), None);
    assert_eq!(filter.filter_line("DEBUG loading crate"), None);
    assert_eq!(filter.filter_line("--> textDocument/publishDiagnostics"), None);
    assert_eq!(filter.filter_line("Content-Length: 42"), None);
    assert_eq!(
        filter.filter_line("WARN failed to load optional config"),
        Some((
            "WARN failed to load optional config".to_string(),
            gen_lsp_types::MessageType::Warning,
        ))
    );
    assert_eq!(
        filter.filter_line("thread 'main' panicked at src/main.rs:10"),
        Some((
            "thread 'main' panicked at src/main.rs:10".to_string(),
            gen_lsp_types::MessageType::Error,
        ))
    );
}

#[test]
fn handles_definition_and_hover_responses() {
    let (tx, rx) = mpsc::channel();

    handle_pending_response(
        LspRequestKind::Definition,
        Response::new_ok(
            10.into(),
            json!({
                "uri": "file:///tmp/main.rs",
                "range": {
                    "start": { "line": 1, "character": 4 },
                    "end": { "line": 1, "character": 8 }
                }
            }),
        ),
        1,
        &tx,
    );
    match rx.try_recv().unwrap() {
        UIEvent::LspDefinition { token, locations } => {
            assert_eq!(token, 1);
            assert_eq!(locations.len(), 1);
            assert_eq!(locations[0].uri, Uri::from("file:///tmp/main.rs"));
            assert_eq!(locations[0].range.start, gen_lsp_types::Position::new(1, 4));
        }
        _ => panic!("expected LspDefinition"),
    }

    handle_pending_response(
        LspRequestKind::Definition,
        Response::new_ok(11.into(), serde_json::Value::Null),
        2,
        &tx,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        UIEvent::LspDefinition { token: 2, locations } if locations.is_empty()
    ));

    handle_pending_response(
        LspRequestKind::Hover,
        Response::new_ok(
            12.into(),
            json!({
                "contents": {
                    "kind": "markdown",
                    "value": "```rust\nfn main()\n```"
                }
            }),
        ),
        3,
        &tx,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        UIEvent::LspHover { token: 3, hover: Some(_) }
    ));

    handle_pending_response(
        LspRequestKind::Hover,
        Response::new_ok(13.into(), serde_json::Value::Null),
        4,
        &tx,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        UIEvent::LspHover { token: 4, hover: None }
    ));
}
