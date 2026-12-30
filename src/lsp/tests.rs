use serde_json::json;

use super::*;

fn event_sink_channel() -> (LspEventSink, mpsc::Receiver<LspEvent>) {
    let (tx, rx) = mpsc::channel();
    let sink: LspEventSink = Arc::new(move |ev| {
        let _ = tx.send(ev);
    });
    (sink, rx)
}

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
    let (sink, rx) = event_sink_channel();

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
        &sink,
    );
    match rx.try_recv().unwrap() {
        LspEvent::CodeActions { actions, .. } => assert_eq!(actions.len(), 2),
        _ => panic!("expected CodeActions"),
    }

    handle_pending_response(
        LspRequestKind::Formatting,
        Response::new_ok(2.into(), serde_json::Value::Null),
        1,
        &sink,
    );
    match rx.try_recv().unwrap() {
        LspEvent::FormattingEdits { edits, .. } => assert!(edits.is_empty()),
        _ => panic!("expected empty FormattingEdits"),
    }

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
        &sink,
    );
    match rx.try_recv().unwrap() {
        LspEvent::FormattingEdits { edits, .. } => {
            assert_eq!(edits.len(), 1);
            assert_eq!(edits[0].new_text, "let x");
        }
        _ => panic!("expected FormattingEdits"),
    }

    handle_pending_response(
        LspRequestKind::Formatting,
        Response::new_err(4.into(), -32800, "cancelled".to_string()),
        1,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::RequestCancelled {
            token: 1,
            kind: LspRequestKind::Formatting
        }
    ));
}

struct TempTestDir(std::path::PathBuf);

impl TempTestDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "{prefix}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        // INTENTIONAL: best-effort test directory cleanup.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn path_to_uri_supports_existing_and_nonexistent_paths() {
    let base = TempTestDir::new("tuixt_uri_test");
    let existing = base.path().join("existing.rs");
    std::fs::write(&existing, "").unwrap();
    let missing = base.path().join("missing.rs");

    let existing_uri = path_to_uri(&existing).unwrap();
    let missing_uri = path_to_uri(&missing).unwrap();
    assert!(existing_uri.0.as_str().starts_with("file://"));
    assert!(missing_uri.0.as_str().starts_with("file://"));
    assert!(existing_uri.0.as_str().ends_with("/existing.rs"));
    assert!(missing_uri.0.as_str().ends_with("/missing.rs"));
}

#[test]
fn cancel_pending_requests_removes_matching_entries_and_notifies_server() {
    let pending = Arc::new(Mutex::new(
        BTreeMap::<RequestId, (LspRequestKind, u64)>::new(),
    ));
    {
        let mut map = pending.lock().unwrap();
        map.insert(10.into(), (LspRequestKind::Completion, 100));
        map.insert(2.into(), (LspRequestKind::CompletionResolve, 22));
        map.insert(3.into(), (LspRequestKind::Completion, 33));
        map.insert(1.into(), (LspRequestKind::Completion, 11));
        map.insert(5.into(), (LspRequestKind::Completion, 55));
    }
    let mut writer = BufWriter::new(Vec::<u8>::new());
    cancel_pending_requests(&pending, &mut writer, LspRequestKind::Completion).unwrap();

    let remaining = pending.lock().unwrap();
    assert_eq!(remaining.len(), 1);
    assert!(remaining.contains_key(&RequestId::from(2)));
    drop(remaining);

    let bytes = writer.into_inner().unwrap();
    let mut cursor = io::Cursor::new(bytes);
    let mut cancelled_ids = Vec::new();
    while let Some(msg) = Message::read(&mut cursor).unwrap() {
        match msg {
            Message::Notification(n) if n.method == "$/cancelRequest" => {
                cancelled_ids.push(n.params["id"].as_i64().unwrap());
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }
    assert_eq!(cancelled_ids, vec![1, 3, 5, 10]);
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

    let (sink, rx) = event_sink_channel();
    let lifecycle = LspLifecycle::with_session(0);
    let connection = UninitializedLspWire::new(
        BufWriter::new(Vec::<u8>::new()),
        BufReader::new(io::Cursor::new(server_input)),
    )
    .initialize(
        Language::Rust,
        None,
        "test-project".to_string(),
        &sink,
        &lifecycle,
    )
    .expect("initialize should succeed");

    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    assert!(
        connection
            .init_result
            .capabilities
            .completion_provider
            .is_some()
    );

    let output = connection.writer.into_inner().unwrap();
    let text = String::from_utf8_lossy(&output);
    assert!(text.contains("\"initialized\""));
    assert!(text.contains("\"result\":null"));
}

#[test]
fn install_and_split_skips_initialized_event_when_shutdown_requested() {
    let (sink, rx) = event_sink_channel();
    let lifecycle = LspLifecycle::with_session(99);
    lifecycle.shutdown_requested.store(true, Ordering::Relaxed);

    let wire = InitializedLspWire {
        writer: BufWriter::new(Vec::<u8>::new()),
        reader: BufReader::new(io::Cursor::new(Vec::<u8>::new())),
        init_result: InitializeResult::default(),
    };
    let installed = wire.install_and_split(&lifecycle, &sink);
    assert!(installed.is_none());
    assert!(lifecycle.to_lsp_tx.lock().unwrap().is_none());
    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));

    let lifecycle_ok = LspLifecycle::with_session(100);
    let wire_ok = InitializedLspWire {
        writer: BufWriter::new(Vec::<u8>::new()),
        reader: BufReader::new(io::Cursor::new(Vec::<u8>::new())),
        init_result: InitializeResult::default(),
    };
    let installed_ok = wire_ok.install_and_split(&lifecycle_ok, &sink);
    assert!(installed_ok.is_some());
    assert!(lifecycle_ok.to_lsp_tx.lock().unwrap().is_some());
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::Initialized {
            session_id: 100,
            ..
        }
    ));
}

#[test]
fn initialize_lsp_aborts_when_shutdown_already_requested() {
    let (sink, rx) = event_sink_channel();
    let lifecycle = LspLifecycle::with_session(0);
    lifecycle.shutdown_requested.store(true, Ordering::Relaxed);
    let result = UninitializedLspWire::new(
        BufWriter::new(Vec::<u8>::new()),
        BufReader::new(io::Cursor::new(Vec::<u8>::new())),
    )
    .initialize(
        Language::Rust,
        None,
        "test-project".to_string(),
        &sink,
        &lifecycle,
    );
    assert!(result.is_none());
    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
}

struct FailingReader;

impl Read for FailingReader {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"))
    }
}

#[test]
fn reader_loop_reports_eof_and_read_errors() {
    let (sink, rx) = event_sink_channel();
    let (to_lsp_tx, to_lsp_rx) = mpsc::channel();
    let lifecycle = Arc::new(LspLifecycle::with_session(0));
    let (sender, _sender_rx) = mpsc::channel();
    *lifecycle.to_lsp_tx.lock().unwrap() = Some(sender);
    let state = LspThreadState::new(Arc::clone(&lifecycle));
    reader_loop(
        BufReader::new(io::Cursor::new(Vec::<u8>::new())),
        &to_lsp_tx,
        &sink,
        &state,
    );
    assert!(state.inner.reader_exited.load(Ordering::Relaxed));
    assert!(lifecycle.to_lsp_tx.lock().unwrap().is_none());
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::SetupFailed { session_id: 0, message } if message.contains("exited unexpectedly")
    ));
    assert!(matches!(
        to_lsp_rx.try_recv().unwrap(),
        ToLspMessage::Shutdown
    ));

    let (sink, rx) = event_sink_channel();
    let (to_lsp_tx, _to_lsp_rx) = mpsc::channel();
    let lifecycle = Arc::new(LspLifecycle::with_session(0));
    let state = LspThreadState::new(Arc::clone(&lifecycle));
    reader_loop(BufReader::new(FailingReader), &to_lsp_tx, &sink, &state);
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::SetupFailed { session_id: 0, message }
            if message.contains("connection lost") && message.contains("pipe closed")
    ));
}

#[test]
fn writer_loop_issues_requests_cancels_stale_ones_and_exits_on_close() {
    let (tx, rx) = mpsc::channel();
    let lifecycle = Arc::new(LspLifecycle::with_session(0));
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

    writer_loop(BufWriter::new(Vec::<u8>::new()), rx, &state);
    let pending = state.inner.pending_requests.lock().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        *pending.values().next().unwrap(),
        (LspRequestKind::Completion, 2)
    );
    assert!(!state.inner.reader_exited.load(Ordering::Relaxed));
}

#[test]
fn writer_loop_capture_contains_requests_cancel_and_exit() {
    struct SharedCapture(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedCapture {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let captured = Arc::new(Mutex::new(Vec::new()));
    let (tx, rx) = mpsc::channel();
    let state = LspThreadState::new(Arc::new(LspLifecycle::with_session(0)));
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
        &state,
    );
    let text = String::from_utf8_lossy(&captured.lock().unwrap()).to_string();
    assert!(text.contains("textDocument/completion"));
    assert!(text.contains("$/cancelRequest"));
    assert!(text.contains("exit"));
}

#[test]
fn handle_notification_forwards_show_message_progress_and_diagnostics() {
    let (sink, rx) = event_sink_channel();
    handle_notification(
        42,
        &sink,
        Notification {
            method: "window/showMessage".to_string(),
            params: json!({ "type": 1, "message": "show only" }),
        },
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::Log {
            session_id: 42,
            message,
            severity
        } if message == "show only" && severity == MessageType::Error
    ));
    handle_notification(
        42,
        &sink,
        Notification {
            method: "window/logMessage".to_string(),
            params: json!({ "type": 3, "message": "log only" }),
        },
    );
    assert!(rx.try_recv().is_err());
    handle_notification(
        42,
        &sink,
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
        LspEvent::Progress { session_id: 42, .. }
    ));
}

#[test]
fn stderr_filter_hides_clangd_noise_and_formats_useful_messages() {
    let mut filter = StderrLogFilter::new(Language::C);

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
        assert_eq!(
            filter.filter_line(noisy),
            None,
            "expected drop for: {noisy}"
        );
    }

    assert_eq!(
        filter.filter_line("I[13:50:11.393] Failed to find compilation database for /tmp/main.c"),
        Some((
            "No compilation database found; using fallback flags".to_string(),
            MessageType::Warning,
        ))
    );
    assert_eq!(
        filter.filter_line("I[13:50:12.000] Failed to find compilation database for /tmp/other.c"),
        None
    );

    assert_eq!(
        filter.filter_line("W[13:50:11.500] Could not determine driver for main.c"),
        Some((
            "Could not determine driver for main.c".to_string(),
            MessageType::Warning,
        ))
    );
    assert_eq!(
        filter.filter_line("E[13:50:11.501] Failed to parse .clangd config"),
        Some((
            "Failed to parse .clangd config".to_string(),
            MessageType::Error,
        ))
    );
}

#[test]
fn stderr_filter_for_other_servers_surfaces_only_errors_and_warnings() {
    let mut filter = StderrLogFilter::new(Language::Rust);
    assert_eq!(filter.filter_line("INFO starting server"), None);
    assert_eq!(filter.filter_line("DEBUG loading crate"), None);
    assert_eq!(
        filter.filter_line("--> textDocument/publishDiagnostics"),
        None
    );
    assert_eq!(filter.filter_line("Content-Length: 42"), None);
    assert_eq!(
        filter.filter_line("WARN failed to load optional config"),
        Some((
            "WARN failed to load optional config".to_string(),
            MessageType::Warning,
        ))
    );
    assert_eq!(
        filter.filter_line("thread 'main' panicked at src/main.rs:10"),
        Some((
            "thread 'main' panicked at src/main.rs:10".to_string(),
            MessageType::Error,
        ))
    );

    let mut go_filter = StderrLogFilter::new(Language::Go);
    assert_eq!(
        go_filter.filter_line("2026/12/30 13:14:28 go/packages.Load"),
        None
    );
    assert_eq!(
        go_filter.filter_line("panic: runtime error: invalid memory address"),
        Some((
            "panic: runtime error: invalid memory address".to_string(),
            MessageType::Error,
        ))
    );
    assert_eq!(
        go_filter.filter_line("fatal error: concurrent map writes"),
        Some((
            "fatal error: concurrent map writes".to_string(),
            MessageType::Error,
        ))
    );

    for lang in [
        Language::TypeScript,
        Language::Tsx,
        Language::JavaScript,
        Language::Jsx,
    ] {
        let mut ts_filter = StderrLogFilter::new(lang);
        assert_eq!(
            ts_filter.filter_line("INFO typescript-language-server starting"),
            None
        );
        assert_eq!(
            ts_filter.filter_line("--> textDocument/publishDiagnostics"),
            None
        );
        assert_eq!(
            ts_filter.filter_line("WARN tsconfig.json not found"),
            Some((
                "WARN tsconfig.json not found".to_string(),
                MessageType::Warning,
            ))
        );
        assert_eq!(
            ts_filter.filter_line("ERROR tsserver exited unexpectedly"),
            Some((
                "ERROR tsserver exited unexpectedly".to_string(),
                MessageType::Error,
            ))
        );
    }

    for lang in [Language::Html, Language::Css, Language::Dotenv] {
        let mut syntax_only_filter = StderrLogFilter::new(lang);
        assert_eq!(syntax_only_filter.filter_line("INFO idle"), None);
        assert_eq!(
            syntax_only_filter.filter_line("ERROR unexpected stderr"),
            Some(("ERROR unexpected stderr".to_string(), MessageType::Error))
        );
    }
}

#[test]
fn handles_definition_and_hover_responses() {
    let (sink, rx) = event_sink_channel();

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
        &sink,
    );
    match rx.try_recv().unwrap() {
        LspEvent::Definition { token, locations } => {
            assert_eq!(token, 1);
            assert_eq!(locations.len(), 1);
            assert_eq!(locations[0].uri, Uri::from("file:///tmp/main.rs"));
            assert_eq!(locations[0].range.start, gen_lsp_types::Position::new(1, 4));
        }
        _ => panic!("expected Definition"),
    }

    handle_pending_response(
        LspRequestKind::Definition,
        Response::new_ok(11.into(), serde_json::Value::Null),
        2,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::Definition { token: 2, locations } if locations.is_empty()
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
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::Hover {
            token: 3,
            hover: Some(_)
        }
    ));

    handle_pending_response(
        LspRequestKind::Hover,
        Response::new_ok(13.into(), serde_json::Value::Null),
        4,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::Hover {
            token: 4,
            hover: None
        }
    ));
}

#[test]
fn initialize_lsp_emits_setup_failed_on_eof_or_read_error() {
    let (sink, rx) = event_sink_channel();
    let lifecycle = LspLifecycle::with_session(9);
    let result = UninitializedLspWire::new(
        BufWriter::new(Vec::<u8>::new()),
        BufReader::new(io::Cursor::new(Vec::<u8>::new())),
    )
    .initialize(
        Language::Rust,
        None,
        "test-project".to_string(),
        &sink,
        &lifecycle,
    );
    assert!(result.is_none());
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::SetupFailed { session_id: 9, message }
            if message.contains("exited during initialization")
    ));
    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));

    let (sink, rx) = event_sink_channel();
    let lifecycle = LspLifecycle::with_session(10);
    let result = UninitializedLspWire::new(
        BufWriter::new(Vec::<u8>::new()),
        BufReader::new(FailingReader),
    )
    .initialize(
        Language::Rust,
        None,
        "test-project".to_string(),
        &sink,
        &lifecycle,
    );
    assert!(result.is_none());
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::SetupFailed { session_id: 10, message }
            if message.contains("initialization failed") && message.contains("pipe closed")
    ));
    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));

    let mut err_input = Vec::new();
    Message::Response(Response::new_err(0.into(), -32603, "init err".to_string()))
        .write(&mut err_input)
        .unwrap();
    let (sink, rx) = event_sink_channel();
    let lifecycle = LspLifecycle::with_session(11);
    let result = UninitializedLspWire::new(
        BufWriter::new(Vec::<u8>::new()),
        BufReader::new(io::Cursor::new(err_input)),
    )
    .initialize(
        Language::Rust,
        None,
        "test-project".to_string(),
        &sink,
        &lifecycle,
    );
    assert!(result.is_none());
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::SetupFailed { session_id: 11, message } if message == "init err"
    ));
    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
}

#[test]
fn stderr_logger_continues_after_non_utf8_bytes() {
    let mut raw = Vec::new();
    raw.extend_from_slice(b"WARN invalid utf8 \xff\xfe bytes\r\n");
    raw.extend_from_slice(b"ERROR valid line after bad bytes\n");

    let (sink, rx) = event_sink_channel();
    read_stderr_logs(io::Cursor::new(raw), Language::Rust, 5, &sink);

    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::Log {
            session_id: 5,
            message,
            severity: MessageType::Warning,
        } if message.starts_with("WARN invalid utf8")
    ));
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::Log {
            session_id: 5,
            message,
            severity: MessageType::Error,
        } if message == "ERROR valid line after bad bytes"
    ));
    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
}

#[cfg(unix)]
#[test]
fn spawn_stderr_logger_survives_non_utf8_pipe_output() {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg("printf 'WARN bad \\377\\376 bytes\\nERROR after bad bytes\\n' >&2")
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn sh");
    let stderr = child.stderr.take().expect("stderr piped");
    let (sink, rx) = event_sink_channel();
    spawn_stderr_logger(Box::new(stderr), Language::Rust, 17, sink);
    let status = child.wait().expect("wait sh");
    assert!(status.success(), "child should not die from SIGPIPE");

    let first = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("first log event");
    let second = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("second log event");
    assert!(matches!(
        first,
        LspEvent::Log {
            session_id: 17,
            severity: MessageType::Warning,
            ..
        }
    ));
    assert!(matches!(
        second,
        LspEvent::Log {
            session_id: 17,
            message,
            severity: MessageType::Error,
        } if message == "ERROR after bad bytes"
    ));
}

#[test]
#[expect(
    deprecated,
    reason = "verifies InitializeParams.root_uri compatibility alongside workspace_folders"
)]
fn build_client_capabilities_and_initialize_params_advertise_workspace_and_resolve_edits() {
    let caps = build_client_capabilities();
    assert_eq!(
        caps.workspace
            .as_ref()
            .and_then(|workspace| workspace.workspace_folders),
        Some(true)
    );
    let completion_item_caps = caps
        .text_document
        .as_ref()
        .and_then(|td| td.completion.as_ref())
        .and_then(|c| c.completion_item.as_ref());
    assert_eq!(
        completion_item_caps.and_then(|item| item.snippet_support),
        Some(true)
    );
    let resolve_props = completion_item_caps
        .and_then(|item| item.resolve_support.as_ref())
        .map(|rs| rs.properties.clone())
        .unwrap_or_default();
    assert!(resolve_props.iter().any(|p| p == "additionalTextEdits"));
    assert!(resolve_props.iter().any(|p| p == "documentation"));
    assert!(resolve_props.iter().any(|p| p == "detail"));
    assert!(resolve_props.iter().any(|p| p == "insertText"));
    assert!(resolve_props.iter().any(|p| p == "insertTextFormat"));
    assert!(resolve_props.iter().any(|p| p == "insertTextMode"));
    assert!(resolve_props.iter().any(|p| p == "textEdit"));

    let root_uri = Uri::from("file:///tmp/workspace");
    let params = build_initialize_params(
        Language::Rust,
        Some(root_uri.clone()),
        "workspace".to_string(),
    );
    assert_eq!(params.root_uri, Some(root_uri.clone()));
    assert_eq!(
        params.initialization_options,
        Some(json!({
            "completion": {
                "callable": {
                    "snippets": "add_parentheses"
                }
            }
        }))
    );
    for lang in [
        Language::C,
        Language::Go,
        Language::TypeScript,
        Language::Tsx,
        Language::JavaScript,
        Language::Jsx,
        Language::Html,
        Language::Css,
        Language::Dotenv,
    ] {
        assert_eq!(
            build_initialize_params(lang, Some(root_uri.clone()), "workspace".to_string())
                .initialization_options,
            None,
            "expected no custom initialization_options for {lang:?}"
        );
    }
    match params.workspace_folders_initialize_params.workspace_folders {
        Some(WorkspaceFolders::WorkspaceFolderList(folders)) => {
            assert_eq!(folders.len(), 1);
            assert_eq!(folders[0].uri, root_uri);
            assert_eq!(folders[0].name, "workspace");
        }
        other => panic!("expected WorkspaceFolderList, got {other:?}"),
    }
}

#[cfg(unix)]
#[test]
fn path_to_uri_canonicalizes_parent_dir_for_nonexistent_file_under_symlink() {
    use std::os::unix::fs::symlink;

    let base = TempTestDir::new("tuixt_symlink_uri_test");
    let real_ws = base.path().join("real_workspace");
    let link_ws = base.path().join("link_workspace");
    std::fs::create_dir_all(&real_ws).unwrap();
    symlink(&real_ws, &link_ws).unwrap();

    let canonical_ws = std::fs::canonicalize(&real_ws).unwrap();
    let expected_uri = path_to_uri(&canonical_ws.join("unsaved.rs")).unwrap();
    let symlink_unsaved_uri = path_to_uri(&link_ws.join("unsaved.rs")).unwrap();
    assert_eq!(symlink_unsaved_uri, expected_uri);
}

#[cfg(unix)]
#[test]
fn shutdown_during_initialize_kills_process_group_promptly_without_hanging() {
    let (sink, _rx) = event_sink_channel();
    let lifecycle = Arc::new(LspLifecycle::with_session(33));
    let thread_lifecycle = Arc::clone(&lifecycle);

    let spawned = Arc::new(AtomicBool::new(false));
    let thread_spawned = Arc::clone(&spawned);
    let join_handle = thread::spawn(move || {
        let _finish_guard = FinishGuard(Arc::clone(&thread_lifecycle));
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg("sleep 60 & wait")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let spawned_child = ProcessChildControl::spawn_isolated(&mut cmd).expect("spawn sh");
        let child_stdin = spawned_child.stdin.unwrap();
        let child_stdout = spawned_child.stdout.unwrap();
        thread_lifecycle.set_child_control(Arc::new(spawned_child.control));
        thread_spawned.store(true, Ordering::Release);

        let _ =
            UninitializedLspWire::new(BufWriter::new(child_stdin), BufReader::new(child_stdout))
                .initialize(
                    Language::Rust,
                    None,
                    "hang-test".to_string(),
                    &sink,
                    &thread_lifecycle,
                );
        thread_lifecycle.cleanup_child();
    });

    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while !spawned.load(Ordering::Acquire) && Instant::now() < wait_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(spawned.load(Ordering::Acquire));

    let handle = LspHandle {
        lifecycle,
        join_handle: Some(join_handle),
        shut_down: false,
    };
    let start = Instant::now();
    handle.shutdown();
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "shutdown during initialize should kill immediately instead of waiting 3s; took {elapsed:?}"
    );
}

#[test]
fn cleanup_child_clears_slot_so_subsequent_kill_child_is_noop() {
    #[cfg(unix)]
    let mut cmd = Command::new("true");
    #[cfg(windows)]
    let mut cmd = {
        let mut c = Command::new("cmd");
        c.args(["/C", "exit 0"]);
        c
    };
    let control = ProcessChildControl::spawn_isolated(&mut cmd)
        .expect("spawn child")
        .control;

    control.cleanup();
    assert!(
        control
            .child
            .lock()
            .expect("LSP child lock poisoned")
            .is_none(),
        "cleanup should clear child slot after reaping"
    );
    control.signal_kill_nonblocking();
}

#[test]
fn lsp_handle_shutdown_does_not_panic_when_lifecycle_mutexes_are_poisoned() {
    let lifecycle = Arc::new(LspLifecycle::with_session(57));
    let poison_lifecycle = Arc::clone(&lifecycle);
    let _ = thread::spawn(move || {
        let _tx = poison_lifecycle.to_lsp_tx.lock().unwrap();
        let _finished = poison_lifecycle.finished.0.lock().unwrap();
        let _child = poison_lifecycle.child_control.lock().unwrap();
        panic!("poison lifecycle mutexes");
    })
    .join();
    assert!(lifecycle.to_lsp_tx.is_poisoned());
    assert!(lifecycle.finished.0.is_poisoned());
    assert!(lifecycle.child_control.is_poisoned());

    let handle = LspHandle {
        lifecycle: Arc::clone(&lifecycle),
        join_handle: None,
        shut_down: false,
    };
    handle.shutdown();
    assert!(lifecycle.shutdown_requested.load(Ordering::Relaxed));
}

#[test]
fn lsp_handle_drop_does_not_panic_when_child_mutex_is_poisoned() {
    let lifecycle = Arc::new(LspLifecycle::with_session(55));
    let poison_lifecycle = Arc::clone(&lifecycle);
    let _ = thread::spawn(move || {
        let _guard = poison_lifecycle.child_control.lock().unwrap();
        panic!("poison child control mutex");
    })
    .join();
    assert!(lifecycle.child_control.is_poisoned());

    let handle = LspHandle {
        lifecycle: Arc::clone(&lifecycle),
        join_handle: None,
        shut_down: false,
    };
    drop(handle);
    assert!(lifecycle.shutdown_requested.load(Ordering::Relaxed));
}

#[test]
fn finish_guard_drop_does_not_panic_when_mutexes_are_poisoned() {
    let lifecycle = Arc::new(LspLifecycle::with_session(56));
    let poison_lifecycle = Arc::clone(&lifecycle);
    let _ = thread::spawn(move || {
        let _finished = poison_lifecycle.finished.0.lock().unwrap();
        let _child = poison_lifecycle.child_control.lock().unwrap();
        panic!("poison lifecycle mutexes");
    })
    .join();
    assert!(lifecycle.finished.0.is_poisoned());
    assert!(lifecycle.child_control.is_poisoned());

    let guard = FinishGuard(lifecycle);
    drop(guard);
}

#[test]
fn code_action_resolve_null_emits_cancelled() {
    let (sink, rx) = event_sink_channel();
    handle_pending_response(
        LspRequestKind::CodeActionResolve,
        Response::new_ok(99.into(), serde_json::Value::Null),
        42,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::RequestCancelled {
            token: 42,
            kind: LspRequestKind::CodeActionResolve
        }
    ));
}

#[test]
fn handle_notification_forwards_parse_errors_as_warnings() {
    let (sink, rx) = event_sink_channel();
    for (method, expected_substr) in [
        ("window/showMessage", "window/showMessage"),
        ("$/progress", "$/progress"),
        (
            "textDocument/publishDiagnostics",
            "textDocument/publishDiagnostics",
        ),
    ] {
        handle_notification(
            7,
            &sink,
            Notification {
                method: method.to_string(),
                params: json!({ "invalid": true }),
            },
        );
        match rx.try_recv().unwrap() {
            LspEvent::Log {
                session_id,
                message,
                severity,
            } => {
                assert_eq!(session_id, 7);
                assert_eq!(severity, MessageType::Warning);
                assert!(
                    message.contains(expected_substr),
                    "expected {expected_substr:?} in {message:?}"
                );
            }
            other => panic!("expected LspEvent::Log warning for {method}, got {other:?}"),
        }
    }
}

#[test]
fn stderr_filter_truncates_long_lines_by_chars() {
    let mut filter = StderrLogFilter::new(Language::Rust);
    let long_line = format!("WARN {}", "é".repeat(MAX_STDERR_LINE_CHARS + 50));
    let (msg, severity) = filter.filter_line(&long_line).expect("should emit warning");
    assert_eq!(severity, MessageType::Warning);
    assert_eq!(msg.chars().count(), MAX_STDERR_LINE_CHARS);
}

#[test]
fn in_memory_transport_runs_full_handshake_request_and_shutdown() {
    let (client_to_server_w, server_r) = in_memory_pipe();
    let (server_w, client_from_server_r) = in_memory_pipe();

    let server_thread = thread::spawn(move || {
        let mut reader = BufReader::new(server_r);
        let mut writer = BufWriter::new(server_w);

        let init = match Message::read(&mut reader).unwrap().unwrap() {
            Message::Request(req) => req,
            other => panic!("expected initialize request, got {other:?}"),
        };
        assert_eq!(init.method, "initialize");
        Message::Response(Response::new_ok(
            init.id,
            json!({ "capabilities": { "hoverProvider": true } }),
        ))
        .write(&mut writer)
        .unwrap();
        writer.flush().unwrap();

        let initialized = match Message::read(&mut reader).unwrap().unwrap() {
            Message::Notification(n) => n,
            other => panic!("expected initialized notification, got {other:?}"),
        };
        assert_eq!(initialized.method, "initialized");

        let hover_req = match Message::read(&mut reader).unwrap().unwrap() {
            Message::Request(req) => req,
            other => panic!("expected hover request, got {other:?}"),
        };
        assert_eq!(hover_req.method, "textDocument/hover");
        Message::Response(Response::new_ok(
            hover_req.id,
            json!({ "contents": { "kind": "plaintext", "value": "fn main()" } }),
        ))
        .write(&mut writer)
        .unwrap();
        writer.flush().unwrap();

        let shutdown_req = match Message::read(&mut reader).unwrap().unwrap() {
            Message::Request(req) => req,
            other => panic!("expected shutdown request, got {other:?}"),
        };
        assert_eq!(shutdown_req.method, "shutdown");
        Message::Response(Response::new_ok(shutdown_req.id, serde_json::Value::Null))
            .write(&mut writer)
            .unwrap();
        writer.flush().unwrap();

        let exit_notif = match Message::read(&mut reader).unwrap().unwrap() {
            Message::Notification(n) => n,
            other => panic!("expected exit notification, got {other:?}"),
        };
        assert_eq!(exit_notif.method, "exit");
    });

    let (sink, rx) = event_sink_channel();
    let transport = InMemoryTransport::new(client_to_server_w, client_from_server_r);
    let handle = start_lsp_with_transport(
        77,
        Language::Rust,
        None,
        "mem-test".to_string(),
        transport,
        move |ev| sink(ev),
    );

    let sender = match rx
        .recv_timeout(Duration::from_secs(2))
        .expect("initialized")
    {
        LspEvent::Initialized {
            session_id,
            sender,
            server_capabilities,
            ..
        } => {
            assert_eq!(session_id, 77);
            assert!(server_capabilities.hover_provider.is_some());
            sender
        }
        other => panic!("expected LspEvent::Initialized, got {other:?}"),
    };

    sender
        .send(ToLspMessage::Request {
            method: "textDocument/hover".to_string(),
            params: json!({}),
            kind: LspRequestKind::Hover,
            token: 9,
        })
        .unwrap();

    match rx.recv_timeout(Duration::from_secs(2)).expect("hover") {
        LspEvent::Hover {
            token: 9,
            hover: Some(_),
        } => {}
        other => panic!("expected LspEvent::Hover, got {other:?}"),
    }

    handle.shutdown();
    server_thread.join().expect("fake server exited cleanly");
}

#[test]
fn handle_request_routes_known_invalid_and_unknown_methods() {
    let (sink, rx) = event_sink_channel();

    // Valid window/showMessageRequest emits ShowMessageRequest without replying immediately.
    let mut replied = false;
    handle_request(
        11,
        Request {
            id: 1.into(),
            method: "window/showMessageRequest".to_string(),
            params: json!({
                "type": 2,
                "message": "Proceed?",
                "actions": [{ "title": "Yes" }]
            }),
        },
        &sink,
        |_| replied = true,
    );
    assert!(!replied);
    match rx.try_recv().unwrap() {
        LspEvent::ShowMessageRequest {
            session_id: 11,
            message,
            severity: MessageType::Warning,
            actions: Some(actions),
            ..
        } => {
            assert_eq!(message, "Proceed?");
            assert_eq!(actions.len(), 1);
            assert_eq!(actions[0].title, "Yes");
        }
        other => panic!("expected ShowMessageRequest, got {other:?}"),
    }

    // Invalid params for window/showMessageRequest replies JSONRPC_INVALID_PARAMS.
    let mut resp = None;
    handle_request(
        11,
        Request {
            id: 2.into(),
            method: "window/showMessageRequest".to_string(),
            params: json!({ "bad": true }),
        },
        &sink,
        |r| resp = Some(r),
    );
    assert_eq!(
        resp.unwrap().response_result.unwrap_err().code,
        JSONRPC_INVALID_PARAMS
    );

    // Valid window/workDoneProgress/create replies ok(Null).
    let mut resp = None;
    handle_request(
        11,
        Request {
            id: 3.into(),
            method: "window/workDoneProgress/create".to_string(),
            params: json!({ "token": "tok-1" }),
        },
        &sink,
        |r| resp = Some(r),
    );
    assert_eq!(
        resp.unwrap().response_result.unwrap(),
        serde_json::Value::Null
    );

    // Invalid window/workDoneProgress/create replies JSONRPC_INVALID_PARAMS.
    let mut resp = None;
    handle_request(
        11,
        Request {
            id: 4.into(),
            method: "window/workDoneProgress/create".to_string(),
            params: json!({}),
        },
        &sink,
        |r| resp = Some(r),
    );
    assert_eq!(
        resp.unwrap().response_result.unwrap_err().code,
        JSONRPC_INVALID_PARAMS
    );

    // Unknown server request replies JSONRPC_METHOD_NOT_FOUND.
    let mut resp = None;
    handle_request(
        11,
        Request {
            id: 5.into(),
            method: "workspace/applyEdit".to_string(),
            params: json!({}),
        },
        &sink,
        |r| resp = Some(r),
    );
    assert_eq!(
        resp.unwrap().response_result.unwrap_err().code,
        JSONRPC_METHOD_NOT_FOUND
    );
}

#[test]
fn handle_pending_response_covers_all_request_kinds_and_errors() {
    let (sink, rx) = event_sink_channel();

    // Error responses: cancelled vs general failure.
    handle_pending_response(
        LspRequestKind::Hover,
        Response::new_err(1.into(), LSP_REQUEST_CANCELLED, "cancelled".to_string()),
        1,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::RequestCancelled {
            token: 1,
            kind: LspRequestKind::Hover
        }
    ));

    handle_pending_response(
        LspRequestKind::Hover,
        Response::new_err(2.into(), -32603, "boom".to_string()),
        2,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::RequestFailed { token: 2, kind: LspRequestKind::Hover, message }
        if message == "boom"
    ));

    // Completion: null, list, completion list (is_incomplete), parse error.
    handle_pending_response(
        LspRequestKind::Completion,
        Response::new_ok(3.into(), serde_json::Value::Null),
        3,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::Completions { token: 3, items, is_incomplete: false } if items.is_empty()
    ));

    handle_pending_response(
        LspRequestKind::Completion,
        Response::new_ok(4.into(), json!([{ "label": "foo" }])),
        4,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::Completions { token: 4, items, is_incomplete: false }
        if items.len() == 1 && items[0].label == "foo"
    ));

    handle_pending_response(
        LspRequestKind::Completion,
        Response::new_ok(
            5.into(),
            json!({ "isIncomplete": true, "items": [{ "label": "bar" }] }),
        ),
        5,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::Completions { token: 5, items, is_incomplete: true }
        if items.len() == 1 && items[0].label == "bar"
    ));

    handle_pending_response(
        LspRequestKind::Completion,
        Response::new_ok(6.into(), json!("not-completions")),
        6,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::RequestFailed {
            token: 6,
            kind: LspRequestKind::Completion,
            ..
        }
    ));

    // CompletionResolve: null, ok, parse error.
    handle_pending_response(
        LspRequestKind::CompletionResolve,
        Response::new_ok(7.into(), serde_json::Value::Null),
        7,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::RequestCancelled {
            token: 7,
            kind: LspRequestKind::CompletionResolve
        }
    ));

    handle_pending_response(
        LspRequestKind::CompletionResolve,
        Response::new_ok(8.into(), json!({ "label": "resolved" })),
        8,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::CompletionItemResolved { token: 8, item } if item.label == "resolved"
    ));

    handle_pending_response(
        LspRequestKind::CompletionResolve,
        Response::new_ok(9.into(), json!(123)),
        9,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::RequestFailed {
            token: 9,
            kind: LspRequestKind::CompletionResolve,
            ..
        }
    ));

    // CodeAction: null, ok, parse error.
    handle_pending_response(
        LspRequestKind::CodeAction,
        Response::new_ok(10.into(), serde_json::Value::Null),
        10,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::CodeActions { token: 10, actions } if actions.is_empty()
    ));

    handle_pending_response(
        LspRequestKind::CodeAction,
        Response::new_ok(11.into(), json!([{ "title": "Fix it" }])),
        11,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::CodeActions { token: 11, actions } if actions.len() == 1
    ));

    handle_pending_response(
        LspRequestKind::CodeAction,
        Response::new_ok(12.into(), json!("bad")),
        12,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::RequestFailed {
            token: 12,
            kind: LspRequestKind::CodeAction,
            ..
        }
    ));

    // CodeActionResolve: ok, parse error (null already covered).
    handle_pending_response(
        LspRequestKind::CodeActionResolve,
        Response::new_ok(13.into(), json!({ "title": "Resolved action" })),
        13,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::CodeActionResolved { token: 13, action } if action.title == "Resolved action"
    ));

    handle_pending_response(
        LspRequestKind::CodeActionResolve,
        Response::new_ok(14.into(), json!(false)),
        14,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::RequestFailed {
            token: 14,
            kind: LspRequestKind::CodeActionResolve,
            ..
        }
    ));

    // Formatting: null, ok, parse error.
    handle_pending_response(
        LspRequestKind::Formatting,
        Response::new_ok(15.into(), serde_json::Value::Null),
        15,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::FormattingEdits { token: 15, edits } if edits.is_empty()
    ));

    let edit_json = json!([{
        "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } },
        "newText": "X"
    }]);
    handle_pending_response(
        LspRequestKind::Formatting,
        Response::new_ok(16.into(), edit_json),
        16,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::FormattingEdits { token: 16, edits } if edits.len() == 1 && edits[0].new_text == "X"
    ));

    handle_pending_response(
        LspRequestKind::Formatting,
        Response::new_ok(17.into(), json!({})),
        17,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::RequestFailed {
            token: 17,
            kind: LspRequestKind::Formatting,
            ..
        }
    ));

    // ExecuteCommand always emits RequestCancelled on completion.
    handle_pending_response(
        LspRequestKind::ExecuteCommand,
        Response::new_ok(18.into(), serde_json::Value::Null),
        18,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::RequestCancelled {
            token: 18,
            kind: LspRequestKind::ExecuteCommand
        }
    ));

    // Definition: null, single Location, LocationList, DefinitionLinkList, parse error.
    let loc_json = json!({
        "uri": "file:///ws/a.rs",
        "range": { "start": { "line": 1, "character": 2 }, "end": { "line": 1, "character": 5 } }
    });
    handle_pending_response(
        LspRequestKind::Definition,
        Response::new_ok(19.into(), serde_json::Value::Null),
        19,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::Definition { token: 19, locations } if locations.is_empty()
    ));

    handle_pending_response(
        LspRequestKind::Definition,
        Response::new_ok(20.into(), loc_json.clone()),
        20,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::Definition { token: 20, locations } if locations.len() == 1
    ));

    handle_pending_response(
        LspRequestKind::Definition,
        Response::new_ok(21.into(), json!([loc_json])),
        21,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::Definition { token: 21, locations } if locations.len() == 1
    ));

    let link_json = json!([{
        "targetUri": "file:///ws/b.rs",
        "targetRange": { "start": { "line": 0, "character": 0 }, "end": { "line": 2, "character": 0 } },
        "targetSelectionRange": { "start": { "line": 1, "character": 0 }, "end": { "line": 1, "character": 4 } }
    }]);
    handle_pending_response(
        LspRequestKind::Definition,
        Response::new_ok(22.into(), link_json),
        22,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::Definition { token: 22, locations }
        if locations.len() == 1 && locations[0].range.start.line == 1
    ));

    handle_pending_response(
        LspRequestKind::Definition,
        Response::new_ok(23.into(), json!(42)),
        23,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::RequestFailed {
            token: 23,
            kind: LspRequestKind::Definition,
            ..
        }
    ));

    // Hover: null, parse error (valid hover already tested in end-to-end test).
    handle_pending_response(
        LspRequestKind::Hover,
        Response::new_ok(24.into(), serde_json::Value::Null),
        24,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::Hover {
            token: 24,
            hover: None
        }
    ));

    handle_pending_response(
        LspRequestKind::Hover,
        Response::new_ok(25.into(), json!("bad-hover")),
        25,
        &sink,
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::RequestFailed {
            token: 25,
            kind: LspRequestKind::Hover,
            ..
        }
    ));
}

#[test]
fn parse_initialize_response_debug_impls_and_setup_failure_paths() {
    let (sink, rx) = event_sink_channel();

    // Malformed initialize result emits SetupFailed.
    assert!(
        parse_initialize_response(
            3,
            Response::new_ok(1.into(), json!("not-init-result")),
            &sink
        )
        .is_none()
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::SetupFailed { session_id: 3, message } if message.contains("parse initialize")
    ));

    // Error initialize response emits SetupFailed with server error message.
    assert!(
        parse_initialize_response(
            4,
            Response::new_err(2.into(), -32603, "init denied".to_string()),
            &sink
        )
        .is_none()
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::SetupFailed { session_id: 4, message } if message == "init denied"
    ));

    // Debug impls on LspConnectionIo and LspHandle + NoopChildControl::signal_kill_nonblocking.
    let (w, r) = in_memory_pipe();
    let io = LspConnectionIo {
        writer: Box::new(w),
        reader: Box::new(r),
        stderr: None,
        child_control: Arc::new(NoopChildControl),
    };
    io.child_control.signal_kill_nonblocking();
    assert!(format!("{io:?}").contains("LspConnectionIo"));
    let noop = LspHandle::noop(99);
    assert!(format!("{noop:?}").contains("99"));

    // Failing transport emits SetupFailed through lsp_setup.
    struct FailingTransport;
    impl LspTransport for FailingTransport {
        fn connect(self, _language: Language) -> Result<LspConnectionIo, String> {
            Err("spawn failed".to_string())
        }
    }
    let lifecycle = Arc::new(LspLifecycle::with_session(12));
    lsp_setup(
        Language::Rust,
        None,
        "fail-test".to_string(),
        FailingTransport,
        Arc::clone(&sink),
        Arc::clone(&lifecycle),
    );
    assert!(matches!(
        rx.try_recv().unwrap(),
        LspEvent::SetupFailed { session_id: 12, message } if message == "spawn failed"
    ));

    // Early shutdown flag before connect exits immediately without calling connect.
    let lifecycle_early = Arc::new(LspLifecycle::with_session(13));
    lifecycle_early
        .shutdown_requested
        .store(true, Ordering::Relaxed);
    lsp_setup(
        Language::Rust,
        None,
        "early-shutdown".to_string(),
        FailingTransport,
        Arc::clone(&sink),
        Arc::clone(&lifecycle_early),
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn process_transport_connect_rejects_language_without_server_command() {
    for lang in [Language::Html, Language::Css, Language::Dotenv] {
        let err = ProcessTransport
            .connect(lang)
            .expect_err("syntax-only language must fail cleanly without spawning");
        assert!(
            err.contains("no LSP server"),
            "expected descriptive error message for {lang:?}, got: {err:?}"
        );
    }
}

#[test]
fn js_ts_handshake_sends_did_change_configuration_enabling_complete_function_calls() {
    for lang in [
        Language::TypeScript,
        Language::Tsx,
        Language::JavaScript,
        Language::Jsx,
    ] {
        let (client_to_server_w, client_to_server_r) = in_memory_pipe();
        let (server_to_client_w, server_to_client_r) = in_memory_pipe();
        let transport = InMemoryTransport::new(client_to_server_w, server_to_client_r);

        let (events_tx, events_rx) = mpsc::channel();
        let handle = start_lsp_with_transport(
            1,
            lang,
            Some(Uri::from("file:///tmp/web")),
            "web",
            transport,
            move |ev| {
                let _ = events_tx.send(ev);
            },
        );

        let mut server_reader = BufReader::new(client_to_server_r);
        let mut server_writer = BufWriter::new(server_to_client_w);

        let init_req = match Message::read(&mut server_reader).unwrap().unwrap() {
            Message::Request(req) => req,
            other => panic!("expected initialize request for {lang:?}, got {other:?}"),
        };
        assert_eq!(init_req.method, "initialize");

        let init_resp = Response::new_ok(
            init_req.id,
            serde_json::to_value(InitializeResult::default()).unwrap(),
        );
        write_and_flush(&mut server_writer, &Message::Response(init_resp)).unwrap();

        let initialized = match Message::read(&mut server_reader).unwrap().unwrap() {
            Message::Notification(n) => n,
            other => panic!("expected initialized notification for {lang:?}, got {other:?}"),
        };
        assert_eq!(initialized.method, "initialized");

        let config_notif = match Message::read(&mut server_reader).unwrap().unwrap() {
            Message::Notification(n) => n,
            other => panic!(
                "expected workspace/didChangeConfiguration notification for {lang:?}, got {other:?}"
            ),
        };
        assert_eq!(config_notif.method, "workspace/didChangeConfiguration");
        assert_eq!(
            config_notif.params,
            json!({
                "settings": {
                    "completions": {
                        "completeFunctionCalls": true
                    }
                }
            }),
            "unexpected config payload for {lang:?}"
        );

        let init_ev = events_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected Initialized event");
        assert!(matches!(init_ev, LspEvent::Initialized { .. }));

        drop(server_writer);
        handle.shutdown();
    }
}
