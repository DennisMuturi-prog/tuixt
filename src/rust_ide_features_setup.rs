use std::{
    collections::HashMap,
    io::{BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use gen_lsp_types::{
    ClientCapabilities, ClientCodeActionKindOptions, ClientCodeActionLiteralOptions,
    ClientCodeActionResolveOptions, ClientCompletionItemOptions,
    ClientCompletionItemResolveOptions, CodeAction, CodeActionClientCapabilities, CodeActionKind,
    CodeActionResponse, CompletionClientCapabilities, CompletionItem, CompletionItemTag,
    CompletionItemTagOptions, CompletionResponse, Definition, DefinitionClientCapabilities,
    DefinitionResponse, DocumentFormattingClientCapabilities, Hover, HoverClientCapabilities,
    InitializeParams, InitializedParams, Location, MarkupKind, ProgressParams,
    PublishDiagnosticsClientCapabilities, PublishDiagnosticsParams, TextDocumentClientCapabilities,
    TextDocumentSyncClientCapabilities, TextEdit, Uri, WindowClientCapabilities,
    WorkDoneProgressBegin, WorkDoneProgressCreateParams, WorkDoneProgressEnd,
    WorkDoneProgressReport, WorkspaceFolder, WorkspaceFolders, WorkspaceFoldersInitializeParams,
};
use lsp_server::{Message, Notification, Request, RequestId, Response};
use ratatui::style::Style;
use tree_sitter::{Parser, Query};
use url::Url;

use crate::{
    app::{LspProgressKind, UIEvent, build_capture_styles},
    lsp_feat::{LspRequestKind, ToLspMessage},
};

struct LspLifecycle {
    session_id: u64,
    shutdown_requested: AtomicBool,
    to_lsp_tx: Mutex<Option<Sender<ToLspMessage>>>,
    child: Mutex<Option<Child>>,
    finished: (Mutex<bool>, Condvar),
}

impl LspLifecycle {
    #[cfg(test)]
    fn new() -> Self {
        Self::with_session(0)
    }

    fn with_session(session_id: u64) -> Self {
        Self {
            session_id,
            shutdown_requested: AtomicBool::new(false),
            to_lsp_tx: Mutex::new(None),
            child: Mutex::new(None),
            finished: (Mutex::new(false), Condvar::new()),
        }
    }

    fn mark_finished(&self) {
        let (lock, cvar) = &self.finished;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cvar.notify_all();
    }

    fn kill_child(&self) {
        if let Some(mut child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub struct LspHandle {
    lifecycle: Arc<LspLifecycle>,
    join_handle: Option<JoinHandle<()>>,
    shut_down: bool,
}

impl LspHandle {
    /// Gracefully shuts down the LSP server (`shutdown` request -> `exit` notification)
    /// and ensures the child process and background threads are cleaned up.
    pub fn shutdown(&mut self) {
        if self.shut_down {
            return;
        }
        self.shut_down = true;
        self.lifecycle
            .shutdown_requested
            .store(true, Ordering::Release);

        if let Some(tx) = self
            .lifecycle
            .to_lsp_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            let _ = tx.send(ToLspMessage::Shutdown);
        }

        let (lock, cvar) = &self.lifecycle.finished;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let wait_result = cvar
            .wait_timeout_while(guard, Duration::from_secs(3), |done| !*done)
            .unwrap_or_else(|e| e.into_inner());
        let timed_out = !*wait_result.0;
        drop(wait_result.0);

        if timed_out {
            self.lifecycle.kill_child();
        }

        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for LspHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn language_server_command(language_id: &str) -> Option<&'static str> {
    match language_id {
        "rust" => Some("rust-analyzer"),
        "c" | "cpp" => Some("clangd"),
        _ => None,
    }
}

pub fn start_lsp_for_session(
    session_id: u64,
    language_id: &str,
    root_uri: Option<Uri>,
    project_name: String,
    ui_event_tx: Sender<UIEvent>,
) -> LspHandle {
    let command = language_server_command(language_id);
    let language_id = language_id.to_string();
    let lifecycle = Arc::new(LspLifecycle::with_session(session_id));
    let thread_lifecycle = Arc::clone(&lifecycle);
    let join_handle = thread::spawn(move || {
        let Some(command) = command else {
            let _ = ui_event_tx.send(UIEvent::LspSetupFailed {
                session_id,
                message: format!("Unsupported language for LSP: {language_id}"),
            });
            thread_lifecycle.mark_finished();
            return;
        };
        lsp_setup(command, root_uri, project_name, ui_event_tx, thread_lifecycle);
    });
    LspHandle {
        lifecycle,
        join_handle: Some(join_handle),
        shut_down: false,
    }
}

pub fn start_lsp_for_language(
    language_id: &str,
    root_uri: Option<Uri>,
    project_name: String,
    ui_event_tx: Sender<UIEvent>,
) -> LspHandle {
    start_lsp_for_session(0, language_id, root_uri, project_name, ui_event_tx)
}

pub fn start_rust_lsp(
    root_uri: Option<Uri>,
    project_name: String,
    ui_event_tx: Sender<UIEvent>,
) -> LspHandle {
    start_lsp_for_language("rust", root_uri, project_name, ui_event_tx)
}

pub fn start_c_lsp(
    root_uri: Option<Uri>,
    project_name: String,
    ui_event_tx: Sender<UIEvent>,
) -> LspHandle {
    start_lsp_for_language("c", root_uri, project_name, ui_event_tx)
}

struct FinishGuard(Arc<LspLifecycle>);

impl Drop for FinishGuard {
    fn drop(&mut self) {
        self.0.mark_finished();
    }
}

pub fn syntax_highlighting_setup_for_language(
    language_id: &str,
) -> Option<(Parser, Query, Vec<Style>)> {
    let (language, highlights_query_source): (tree_sitter::Language, &str) = match language_id {
        "rust" => (
            tree_sitter_rust::LANGUAGE.into(),
            tree_sitter_rust::HIGHLIGHTS_QUERY,
        ),
        "c" => (
            tree_sitter_c::LANGUAGE.into(),
            tree_sitter_c::HIGHLIGHT_QUERY,
        ),
        _ => return None,
    };
    let mut parser = Parser::new();
    parser.set_language(&language).ok()?;
    let highlights_query = Query::new(&language, highlights_query_source).ok()?;
    let highlights_styles = build_capture_styles(&highlights_query);
    Some((parser, highlights_query, highlights_styles))
}

pub fn rust_syntax_highlighting_setup() -> Option<(Parser, Query, Vec<Style>)> {
    syntax_highlighting_setup_for_language("rust")
}

pub fn c_syntax_highlighting_setup() -> Option<(Parser, Query, Vec<Style>)> {
    syntax_highlighting_setup_for_language("c")
}

fn build_client_capabilities() -> ClientCapabilities {
    ClientCapabilities {
        window: Some(WindowClientCapabilities {
            work_done_progress: Some(true),
            ..Default::default()
        }),
        text_document: Some(TextDocumentClientCapabilities {
            synchronization: Some(TextDocumentSyncClientCapabilities {
                dynamic_registration: Some(false),
                will_save: Some(false),
                will_save_wait_until: Some(false),
                did_save: Some(true),
            }),
            completion: Some(CompletionClientCapabilities {
                dynamic_registration: Some(false),
                completion_item: Some(ClientCompletionItemOptions {
                    snippet_support: Some(false),
                    documentation_format: Some(vec![MarkupKind::Markdown, MarkupKind::PlainText]),
                    deprecated_support: Some(true),
                    tag_support: Some(CompletionItemTagOptions::new(vec![
                        CompletionItemTag::Deprecated,
                    ])),
                    insert_replace_support: Some(false),
                    resolve_support: Some(ClientCompletionItemResolveOptions::new(vec![
                        "documentation".to_string(),
                        "detail".to_string(),
                    ])),
                    label_details_support: Some(true),
                    ..Default::default()
                }),
                context_support: Some(true),
                ..Default::default()
            }),
            code_action: Some(CodeActionClientCapabilities {
                dynamic_registration: Some(false),
                code_action_literal_support: Some(ClientCodeActionLiteralOptions {
                    code_action_kind: ClientCodeActionKindOptions {
                        value_set: vec![
                            CodeActionKind::Empty,
                            CodeActionKind::QuickFix,
                            CodeActionKind::Refactor,
                            CodeActionKind::RefactorExtract,
                            CodeActionKind::RefactorInline,
                            CodeActionKind::RefactorRewrite,
                            CodeActionKind::Source,
                            CodeActionKind::SourceOrganizeImports,
                            CodeActionKind::SourceFixAll,
                        ],
                    },
                }),
                is_preferred_support: Some(true),
                disabled_support: Some(true),
                data_support: Some(true),
                resolve_support: Some(ClientCodeActionResolveOptions::new(vec![
                    "edit".to_string(),
                ])),
                ..Default::default()
            }),
            formatting: Some(DocumentFormattingClientCapabilities {
                dynamic_registration: Some(false),
            }),
            hover: Some(HoverClientCapabilities {
                dynamic_registration: Some(false),
                content_format: Some(vec![MarkupKind::Markdown, MarkupKind::PlainText]),
            }),
            definition: Some(DefinitionClientCapabilities {
                dynamic_registration: Some(false),
                link_support: Some(true),
            }),
            publish_diagnostics: Some(PublishDiagnosticsClientCapabilities::default()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn build_initialize_params(root_uri: Option<Uri>, project_name: String) -> InitializeParams {
    let workspace_folders = root_uri.map(|root_uri| {
        WorkspaceFolders::WorkspaceFolderList(vec![WorkspaceFolder {
            uri: root_uri,
            name: project_name,
        }])
    });
    let client_capabilities = build_client_capabilities();
    InitializeParams {
        process_id: i32::try_from(std::process::id()).ok(),
        workspace_folders_initialize_params: WorkspaceFoldersInitializeParams { workspace_folders },
        capabilities: client_capabilities,
        ..Default::default()
    }
}

struct StderrLogFilter {
    is_clangd: bool,
    reported_missing_compile_db: bool,
}

impl StderrLogFilter {
    fn new(command: &str) -> Self {
        Self {
            is_clangd: command == "clangd",
            reported_missing_compile_db: false,
        }
    }

    fn filter_line(&mut self, line: &str) -> Option<(String, gen_lsp_types::MessageType)> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let filtered = if self.is_clangd {
            self.filter_clangd_line(trimmed)?
        } else {
            Self::filter_generic_line(trimmed)?
        };
        let message: String = filtered.0.chars().take(2000).collect();
        (!message.is_empty()).then_some((message, filtered.1))
    }

    fn filter_clangd_line(&mut self, line: &str) -> Option<(String, gen_lsp_types::MessageType)> {
        let (level, body) = parse_clangd_log_prefix(line)?;
        if body.is_empty() || is_protocol_trace(body) {
            return None;
        }
        match level {
            'E' => Some((body.to_string(), gen_lsp_types::MessageType::Error)),
            'W' => Some((body.to_string(), gen_lsp_types::MessageType::Warning)),
            'I' if body.starts_with("Failed to find compilation database for ") => {
                if self.reported_missing_compile_db {
                    return None;
                }
                self.reported_missing_compile_db = true;
                Some((
                    "No compilation database found; using fallback flags".to_string(),
                    gen_lsp_types::MessageType::Warning,
                ))
            }
            _ => None,
        }
    }

    fn filter_generic_line(line: &str) -> Option<(String, gen_lsp_types::MessageType)> {
        if is_protocol_trace(line) || line.starts_with("Content-Length:") {
            return None;
        }
        if line.starts_with("[ERROR")
            || line.starts_with("ERROR ")
            || line.starts_with("error:")
            || line.contains("panicked at ")
        {
            return Some((line.to_string(), gen_lsp_types::MessageType::Error));
        }
        if line.starts_with("[WARN")
            || line.starts_with("WARN ")
            || line.starts_with("warning:")
        {
            return Some((line.to_string(), gen_lsp_types::MessageType::Warning));
        }
        None
    }
}

fn is_protocol_trace(message: &str) -> bool {
    message.starts_with("<-- ")
        || message.starts_with("--> ")
        || message.starts_with("textDocument/")
        || message.starts_with("window/logMessage")
        || message.starts_with("$/")
}

fn parse_clangd_log_prefix(line: &str) -> Option<(char, &str)> {
    let mut chars = line.chars();
    let level = chars.next()?;
    if !matches!(level, 'E' | 'W' | 'I' | 'V') {
        return None;
    }
    if chars.next()? != '[' {
        return None;
    }
    let rest = &line[2..];
    let close_idx = rest.find(']')?;
    let timestamp = &rest[..close_idx];
    if timestamp.is_empty()
        || !timestamp
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b':' || b == b'.')
    {
        return None;
    }
    let body = rest[close_idx + 1..].trim();
    Some((level, body))
}

fn spawn_stderr_logger(
    stderr: std::process::ChildStderr,
    command: &'static str,
    ui_event_tx: Sender<UIEvent>,
) {
    thread::spawn(move || {
        use std::io::BufRead;
        let reader = BufReader::new(stderr);
        let mut filter = StderrLogFilter::new(command);
        for line in reader.lines().map_while(Result::ok) {
            if let Some((message, severity)) = filter.filter_line(&line) {
                let _ = ui_event_tx.send(UIEvent::LspLogs { message, severity });
            }
        }
    });
}

const JSONRPC_METHOD_NOT_FOUND: i32 = -32601;
const JSONRPC_INVALID_PARAMS: i32 = -32602;
const LSP_REQUEST_CANCELLED: i32 = -32800;

fn spawn_lsp_process(
    ui_event_tx: &Sender<UIEvent>,
    command: &str,
    session_id: u64,
) -> Option<Child> {
    match Command::new(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => Some(child),
        Err(err) => {
            let _ = ui_event_tx.send(UIEvent::LspSetupFailed {
                session_id,
                message: err.to_string(),
            });
            None
        }
    }
}

struct LspConnection<W: Write, R: Read> {
    writer: BufWriter<W>,
    reader: BufReader<R>,
    to_lsp_tx: Sender<ToLspMessage>,
    to_lsp_rx: Receiver<ToLspMessage>,
}

fn initialize_lsp<W: Write, R: Read>(
    mut writer: BufWriter<W>,
    mut reader: BufReader<R>,
    root_uri: Option<Uri>,
    project_name: String,
    ui_event_tx: &Sender<UIEvent>,
    lifecycle: &LspLifecycle,
) -> Option<LspConnection<W, R>> {
    if lifecycle.shutdown_requested.load(Ordering::Acquire) {
        return None;
    }

    let (to_lsp_tx, to_lsp_rx) = mpsc::channel::<ToLspMessage>();
    *lifecycle
        .to_lsp_tx
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(to_lsp_tx.clone());

    let initialize_params = build_initialize_params(root_uri, project_name);
    let Ok(initialize_params) = serde_json::to_value(initialize_params) else {
        let _ = ui_event_tx.send(UIEvent::LspSetupFailed {
            session_id: lifecycle.session_id,
            message: "Failed to serialize initialize params".to_string(),
        });
        return None;
    };
    let req = Request {
        id: 0.into(),
        method: "initialize".to_string(),
        params: initialize_params,
    };
    if let Err(err) = write_and_flush(&mut writer, Message::Request(req)) {
        let _ = ui_event_tx.send(UIEvent::LspSetupFailed {
            session_id: lifecycle.session_id,
            message: err.to_string(),
        });
        return None;
    }

    let mut initialized = false;
    while let Ok(Some(msg)) = Message::read(&mut reader) {
        if lifecycle.shutdown_requested.load(Ordering::Acquire) {
            break;
        }
        match msg {
            Message::Request(request) => {
                handle_handshake_request(request, ui_event_tx, &mut writer);
            }
            Message::Response(response) => {
                if lifecycle.shutdown_requested.load(Ordering::Acquire) {
                    break;
                }
                if response.id != RequestId::from(0) {
                    continue;
                }
                if !handle_initialized_response(
                    lifecycle.session_id,
                    to_lsp_tx.clone(),
                    response,
                    ui_event_tx,
                ) {
                    break;
                }
                let Ok(initialized_params) = serde_json::to_value(InitializedParams::default())
                else {
                    let _ = ui_event_tx.send(UIEvent::LspSetupFailed {
                        session_id: lifecycle.session_id,
                        message: "Failed to serialize initialized params".to_string(),
                    });
                    break;
                };
                let notification = Notification {
                    method: "initialized".to_string(),
                    params: initialized_params,
                };
                if let Err(err) = write_and_flush(&mut writer, Message::Notification(notification))
                {
                    let _ = ui_event_tx.send(UIEvent::LspSetupFailed {
                        session_id: lifecycle.session_id,
                        message: err.to_string(),
                    });
                    break;
                }
                initialized = true;
                break;
            }
            Message::Notification(notification) => {
                handle_notification(ui_event_tx, notification);
            }
        }
    }

    if !initialized || lifecycle.shutdown_requested.load(Ordering::Acquire) {
        let _ = send_exit_notification(&mut writer);
        return None;
    }

    Some(LspConnection {
        writer,
        reader,
        to_lsp_tx,
        to_lsp_rx,
    })
}

fn handle_handshake_request<W: Write>(
    request: Request,
    ui_event_tx: &Sender<UIEvent>,
    writer: &mut BufWriter<W>,
) {
    if request.method == "window/showMessageRequest" {
        // UI does not have `to_lsp_tx` yet during handshake, so answer immediately
        // to avoid stalling the server on startup.
        let resp =
            if serde_json::from_value::<gen_lsp_types::ShowMessageRequestParams>(request.params)
                .is_ok()
            {
                Response::new_ok(request.id, serde_json::Value::Null)
            } else {
                Response::new_err(
                    request.id,
                    JSONRPC_INVALID_PARAMS,
                    "Invalid params for window/showMessageRequest".to_string(),
                )
            };
        let _ = write_and_flush(writer, Message::Response(resp));
    } else {
        handle_request(request, ui_event_tx, |resp| {
            let _ = write_and_flush(writer, Message::Response(resp));
        });
    }
}

fn lsp_setup(
    command: &'static str,
    root_uri: Option<Uri>,
    project_name: String,
    ui_event_tx: Sender<UIEvent>,
    lifecycle: Arc<LspLifecycle>,
) {
    let _finish_guard = FinishGuard(Arc::clone(&lifecycle));

    if lifecycle.shutdown_requested.load(Ordering::Acquire) {
        return;
    }

    let Some(mut child) = spawn_lsp_process(&ui_event_tx, command, lifecycle.session_id) else {
        return;
    };
    let child_stdin = child.stdin.take().unwrap();
    let child_stdout = child.stdout.take().unwrap();
    if let Some(child_stderr) = child.stderr.take() {
        spawn_stderr_logger(child_stderr, command, ui_event_tx.clone());
    }
    *lifecycle.child.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);

    if lifecycle.shutdown_requested.load(Ordering::Acquire) {
        cleanup_child(&lifecycle);
        return;
    }

    let writer = BufWriter::new(child_stdin);
    let reader = BufReader::new(child_stdout);
    let Some(connection) = initialize_lsp(
        writer,
        reader,
        root_uri,
        project_name,
        &ui_event_tx,
        &lifecycle,
    ) else {
        cleanup_child(&lifecycle);
        return;
    };

    let state = LspThreadState::new(Arc::clone(&lifecycle));
    let writer_state = state.clone();
    let writer_handle = thread::spawn(move || {
        writer_loop(connection.writer, connection.to_lsp_rx, writer_state);
    });

    let reader_state = state;
    let join_ui_event_tx = ui_event_tx.clone();
    let reader_handle = thread::spawn(move || {
        reader_loop(
            connection.reader,
            connection.to_lsp_tx,
            ui_event_tx,
            reader_state,
        );
    });

    if writer_handle.join().is_err() {
        let _ = join_ui_event_tx.send(UIEvent::LspSetupFailed {
            session_id: lifecycle.session_id,
            message: "LSP writer thread panicked".to_string(),
        });
    }
    cleanup_child(&lifecycle);
    if reader_handle.join().is_err() {
        let _ = join_ui_event_tx.send(UIEvent::LspSetupFailed {
            session_id: lifecycle.session_id,
            message: "LSP reader thread panicked".to_string(),
        });
    }
}

#[derive(Clone)]
struct LspThreadState {
    lifecycle: Arc<LspLifecycle>,
    pending_shutdown_id: Arc<Mutex<Option<RequestId>>>,
    shutdown_ack: Arc<(Mutex<bool>, Condvar)>,
    pending_requests: Arc<Mutex<HashMap<RequestId, (LspRequestKind, u64)>>>,
    reader_exited: Arc<AtomicBool>,
}

impl LspThreadState {
    fn new(lifecycle: Arc<LspLifecycle>) -> Self {
        Self {
            lifecycle,
            pending_shutdown_id: Arc::new(Mutex::new(None)),
            shutdown_ack: Arc::new((Mutex::new(false), Condvar::new())),
            pending_requests: Arc::new(Mutex::new(HashMap::new())),
            reader_exited: Arc::new(AtomicBool::new(false)),
        }
    }
}

fn writer_loop<W: Write>(
    mut writer: BufWriter<W>,
    to_lsp_rx: Receiver<ToLspMessage>,
    state: LspThreadState,
) {
    let mut next_request_id: i32 = 1;
    let mut shutdown_sent = false;

    while let Ok(msg) = to_lsp_rx.recv() {
        match msg {
            ToLspMessage::Request {
                method,
                params,
                kind,
                token,
            } => {
                if matches!(
                    kind,
                    LspRequestKind::Completion
                        | LspRequestKind::CompletionResolve
                        | LspRequestKind::CodeAction
                        | LspRequestKind::CodeActionResolve
                        | LspRequestKind::Formatting
                        | LspRequestKind::Definition
                        | LspRequestKind::Hover
                ) && cancel_pending_requests(&state.pending_requests, &mut writer, kind).is_err()
                {
                    break;
                }
                let req_id: RequestId = next_request_id.into();
                next_request_id = next_request_id.wrapping_add(1);
                if next_request_id <= 0 {
                    next_request_id = 1;
                }
                state
                    .pending_requests
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(req_id.clone(), (kind, token));
                let req = Request {
                    id: req_id.clone(),
                    method,
                    params,
                };
                if write_and_flush(&mut writer, Message::Request(req)).is_err() {
                    state
                        .pending_requests
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&req_id);
                    break;
                }
            }
            ToLspMessage::Cancel(kind) => {
                if cancel_pending_requests(&state.pending_requests, &mut writer, kind).is_err() {
                    break;
                }
            }
            ToLspMessage::Response(resp) => {
                if write_and_flush(&mut writer, Message::Response(resp)).is_err() {
                    break;
                }
            }
            ToLspMessage::Notification(notif) => {
                if write_and_flush(&mut writer, Message::Notification(notif)).is_err() {
                    break;
                }
            }
            ToLspMessage::Shutdown => {
                if state.reader_exited.load(Ordering::Acquire) {
                    shutdown_sent = true;
                    break;
                }
                let shutdown_id: RequestId = next_request_id.into();
                *state
                    .pending_shutdown_id
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(shutdown_id.clone());

                let shutdown_req = Request {
                    id: shutdown_id,
                    method: "shutdown".to_string(),
                    params: serde_json::Value::Null,
                };
                if write_and_flush(&mut writer, Message::Request(shutdown_req)).is_ok() {
                    let (lock, cvar) = &*state.shutdown_ack;
                    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = cvar.wait_timeout_while(guard, Duration::from_secs(2), |acked| !*acked);
                    if !state.reader_exited.load(Ordering::Acquire) {
                        let _ = send_exit_notification(&mut writer);
                    }
                }
                shutdown_sent = true;
                break;
            }
        }
    }

    if !shutdown_sent && !state.reader_exited.load(Ordering::Acquire) {
        let _ = send_exit_notification(&mut writer);
    }
    drop(writer);
}

fn reader_loop<R: Read>(
    mut reader: BufReader<R>,
    to_lsp_tx: Sender<ToLspMessage>,
    ui_event_tx: Sender<UIEvent>,
    state: LspThreadState,
) {
    let mut read_error = None;
    loop {
        match Message::read(&mut reader) {
            Ok(Some(msg)) => match msg {
                Message::Request(request) => {
                    handle_request(request, &ui_event_tx, |resp| {
                        let _ = to_lsp_tx.send(ToLspMessage::Response(resp));
                    });
                }
                Message::Response(response) => {
                    let is_shutdown_resp = state
                        .pending_shutdown_id
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_ref()
                        == Some(&response.id);
                    if is_shutdown_resp {
                        let (lock, cvar) = &*state.shutdown_ack;
                        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                        cvar.notify_all();
                    } else if let Some((kind, token)) = state
                        .pending_requests
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&response.id)
                    {
                        handle_pending_response(kind, response, token, &ui_event_tx);
                    }
                }
                Message::Notification(notification) => {
                    handle_notification(&ui_event_tx, notification);
                }
            },
            Ok(None) => break,
            Err(err) => {
                read_error = Some(err);
                break;
            }
        }
    }

    state.reader_exited.store(true, Ordering::Release);
    {
        let (lock, cvar) = &*state.shutdown_ack;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cvar.notify_all();
    }
    *state
        .lifecycle
        .to_lsp_tx
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
    if !state.lifecycle.shutdown_requested.load(Ordering::Acquire) {
        let message = match read_error {
            Some(err) => format!("LSP connection lost: {err}"),
            None => "LSP server exited unexpectedly".to_string(),
        };
        let _ = ui_event_tx.send(UIEvent::LspSetupFailed {
            session_id: state.lifecycle.session_id,
            message,
        });
    }
    // Wake writer_loop so it exits and cleanup_child reaps the process promptly.
    let _ = to_lsp_tx.send(ToLspMessage::Shutdown);
}

fn cancel_pending_requests<W: Write>(
    pending_requests: &Arc<Mutex<HashMap<RequestId, (LspRequestKind, u64)>>>,
    writer: &mut BufWriter<W>,
    kind: LspRequestKind,
) -> std::io::Result<()> {
    let stale_ids: Vec<RequestId> = {
        let mut pending = pending_requests.lock().unwrap_or_else(|e| e.into_inner());
        let ids: Vec<RequestId> = pending
            .iter()
            .filter(|(_, (k, _))| *k == kind)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &ids {
            pending.remove(id);
        }
        ids
    };
    for old_id in stale_ids {
        let cancel = Notification {
            method: "$/cancelRequest".to_string(),
            params: serde_json::json!({ "id": old_id }),
        };
        write_and_flush(writer, Message::Notification(cancel))?;
    }
    Ok(())
}

fn write_and_flush<W: Write>(writer: &mut BufWriter<W>, msg: Message) -> std::io::Result<()> {
    msg.write(writer)?;
    writer.flush()
}

fn send_exit_notification<W: Write>(writer: &mut BufWriter<W>) -> std::io::Result<()> {
    let exit_notif = Notification {
        method: "exit".to_string(),
        params: serde_json::Value::Null,
    };
    write_and_flush(writer, Message::Notification(exit_notif))
}

fn cleanup_child(lifecycle: &LspLifecycle) {
    let Some(mut child) = lifecycle
        .child
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    else {
        return;
    };
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
    }
}

fn handle_request(
    request: Request,
    ui_event_tx: &Sender<UIEvent>,
    send_response: impl FnOnce(Response),
) {
    if request.method == "window/showMessageRequest" {
        match serde_json::from_value::<gen_lsp_types::ShowMessageRequestParams>(request.params) {
            Ok(p) => {
                let _ = ui_event_tx.send(UIEvent::LspShowMessageRequest {
                    id: request.id,
                    message: p.message,
                    severity: p.kind,
                    actions: p.actions,
                });
            }
            Err(err) => {
                send_response(Response::new_err(
                    request.id,
                    JSONRPC_INVALID_PARAMS,
                    format!("Invalid params for window/showMessageRequest: {err}"),
                ));
            }
        }
    } else if request.method == "window/workDoneProgress/create" {
        match serde_json::from_value::<WorkDoneProgressCreateParams>(request.params) {
            Ok(_) => {
                send_response(Response::new_ok(request.id, serde_json::Value::Null));
            }
            Err(err) => {
                send_response(Response::new_err(
                    request.id,
                    JSONRPC_INVALID_PARAMS,
                    format!("Invalid params for window/workDoneProgress/create: {err}"),
                ));
            }
        }
    } else {
        send_response(Response::new_err(
            request.id,
            JSONRPC_METHOD_NOT_FOUND,
            format!("Method not found: {}", request.method),
        ));
    }
}

fn handle_pending_response(
    kind: LspRequestKind,
    response: Response,
    token: u64,
    ui_event_tx: &Sender<UIEvent>,
) {
    match kind {
        LspRequestKind::Completion => match response.response_result {
            Ok(val) if val.is_null() => {
                let _ = ui_event_tx.send(UIEvent::LspCompletions {
                    token,
                    items: Vec::new(),
                    is_incomplete: false,
                });
            }
            Ok(val) => match serde_json::from_value::<CompletionResponse>(val) {
                Ok(CompletionResponse::CompletionItemList(items)) => {
                    let _ = ui_event_tx.send(UIEvent::LspCompletions {
                        token,
                        items,
                        is_incomplete: false,
                    });
                }
                Ok(CompletionResponse::CompletionList(list)) => {
                    let _ = ui_event_tx.send(UIEvent::LspCompletions {
                        token,
                        items: list.items,
                        is_incomplete: list.is_incomplete,
                    });
                }
                Err(err) => {
                    let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                        token,
                        kind,
                        message: format!("Failed to parse completions: {err}"),
                    });
                }
            },
            Err(err) if err.code == LSP_REQUEST_CANCELLED => {}
            Err(err) => {
                let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                    token,
                    kind,
                    message: err.message,
                });
            }
        },
        LspRequestKind::CompletionResolve => match response.response_result {
            Ok(val) if !val.is_null() => match serde_json::from_value::<CompletionItem>(val) {
                Ok(item) => {
                    let _ = ui_event_tx.send(UIEvent::LspCompletionItemResolved {
                        token,
                        item: Box::new(item),
                    });
                }
                Err(err) => {
                    let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                        token,
                        kind,
                        message: format!("Failed to parse resolved completion: {err}"),
                    });
                }
            },
            Ok(_) => {}
            Err(err) if err.code == LSP_REQUEST_CANCELLED => {}
            Err(err) => {
                let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                    token,
                    kind,
                    message: err.message,
                });
            }
        },
        LspRequestKind::CodeAction => match response.response_result {
            Ok(val) if val.is_null() => {
                let _ = ui_event_tx.send(UIEvent::LspCodeActions {
                    token,
                    actions: Vec::new(),
                });
            }
            Ok(val) => match serde_json::from_value::<Vec<CodeActionResponse>>(val) {
                Ok(actions) => {
                    let _ = ui_event_tx.send(UIEvent::LspCodeActions { token, actions });
                }
                Err(err) => {
                    let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                        token,
                        kind,
                        message: format!("Failed to parse code actions: {err}"),
                    });
                }
            },
            Err(err) if err.code == LSP_REQUEST_CANCELLED => {}
            Err(err) => {
                let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                    token,
                    kind,
                    message: err.message,
                });
            }
        },
        LspRequestKind::CodeActionResolve => match response.response_result {
            Ok(val) => match serde_json::from_value::<CodeAction>(val) {
                Ok(action) => {
                    let _ = ui_event_tx.send(UIEvent::LspCodeActionResolved {
                        token,
                        action: Box::new(action),
                    });
                }
                Err(err) => {
                    let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                        token,
                        kind,
                        message: format!("Failed to parse resolved code action: {err}"),
                    });
                }
            },
            Err(err) if err.code == LSP_REQUEST_CANCELLED => {}
            Err(err) => {
                let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                    token,
                    kind,
                    message: err.message,
                });
            }
        },
        LspRequestKind::Formatting => match response.response_result {
            Ok(val) if val.is_null() => {
                let _ = ui_event_tx.send(UIEvent::LspFormattingEdits {
                    token,
                    edits: Vec::new(),
                });
            }
            Ok(val) => match serde_json::from_value::<Vec<TextEdit>>(val) {
                Ok(edits) => {
                    let _ = ui_event_tx.send(UIEvent::LspFormattingEdits { token, edits });
                }
                Err(err) => {
                    let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                        token,
                        kind,
                        message: format!("Failed to parse formatting edits: {err}"),
                    });
                }
            },
            Err(err) if err.code == LSP_REQUEST_CANCELLED => {}
            Err(err) => {
                let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                    token,
                    kind,
                    message: err.message,
                });
            }
        },
        LspRequestKind::ExecuteCommand => match response.response_result {
            Ok(_) => {}
            Err(err) if err.code == LSP_REQUEST_CANCELLED => {}
            Err(err) => {
                let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                    token,
                    kind,
                    message: err.message,
                });
            }
        },
        LspRequestKind::Definition => match response.response_result {
            Ok(val) if val.is_null() => {
                let _ = ui_event_tx.send(UIEvent::LspDefinition {
                    token,
                    locations: Vec::new(),
                });
            }
            Ok(val) => match serde_json::from_value::<DefinitionResponse>(val) {
                Ok(response) => {
                    let locations = match response {
                        DefinitionResponse::Definition(Definition::Location(location)) => {
                            vec![location]
                        }
                        DefinitionResponse::Definition(Definition::LocationList(locations)) => {
                            locations
                        }
                        DefinitionResponse::DefinitionLinkList(links) => links
                            .into_iter()
                            .map(|link| {
                                Location::new(link.target_uri, link.target_selection_range)
                            })
                            .collect(),
                    };
                    let _ = ui_event_tx.send(UIEvent::LspDefinition { token, locations });
                }
                Err(err) => {
                    let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                        token,
                        kind,
                        message: format!("Failed to parse definition: {err}"),
                    });
                }
            },
            Err(err) if err.code == LSP_REQUEST_CANCELLED => {}
            Err(err) => {
                let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                    token,
                    kind,
                    message: err.message,
                });
            }
        },
        LspRequestKind::Hover => match response.response_result {
            Ok(val) if val.is_null() => {
                let _ = ui_event_tx.send(UIEvent::LspHover { token, hover: None });
            }
            Ok(val) => match serde_json::from_value::<Hover>(val) {
                Ok(hover) => {
                    let _ = ui_event_tx.send(UIEvent::LspHover {
                        token,
                        hover: Some(hover),
                    });
                }
                Err(err) => {
                    let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                        token,
                        kind,
                        message: format!("Failed to parse hover: {err}"),
                    });
                }
            },
            Err(err) if err.code == LSP_REQUEST_CANCELLED => {}
            Err(err) => {
                let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                    token,
                    kind,
                    message: err.message,
                });
            }
        },
    }
}

fn handle_initialized_response(
    session_id: u64,
    to_lsp_sender_tx: Sender<ToLspMessage>,
    response: Response,
    ui_event_tx: &Sender<UIEvent>,
) -> bool {
    match response.response_result {
        Ok(response_result) => {
            match serde_json::from_value::<gen_lsp_types::InitializeResult>(response_result) {
                Ok(p) => {
                    let _ = ui_event_tx.send(UIEvent::LspInitialized {
                        session_id,
                        sender: to_lsp_sender_tx,
                        server_capabilities: Box::new(p.capabilities),
                        server_info: p.server_info,
                    });
                    true
                }
                Err(err) => {
                    let _ = ui_event_tx.send(UIEvent::LspSetupFailed {
                        session_id,
                        message: format!("Failed to parse initialize result: {err}"),
                    });
                    false
                }
            }
        }
        Err(err) => {
            let _ = ui_event_tx.send(UIEvent::LspSetupFailed {
                session_id,
                message: err.message,
            });
            false
        }
    }
}
fn handle_notification(ui_event_tx: &Sender<UIEvent>, notification: Notification) {
    if notification.method == "window/showMessage" {
        if let Ok(params) =
            serde_json::from_value::<gen_lsp_types::ShowMessageParams>(notification.params)
        {
            let _ = ui_event_tx.send(UIEvent::LspLogs {
                message: params.message,
                severity: params.kind,
            });
        }
    } else if notification.method == "window/logMessage" {
        // Internal server log output is intentionally not shown in the UI footer.
    } else if notification.method == "$/progress" {
        if let Ok(progress) = serde_json::from_value::<ProgressParams>(notification.params)
            && let Some(kind) = parse_work_done_progress(progress.value)
        {
            let _ = ui_event_tx.send(UIEvent::LspProgress {
                token: progress.token,
                kind,
            });
        }
    } else if notification.method == "textDocument/publishDiagnostics"
        && let Ok(params) = serde_json::from_value::<PublishDiagnosticsParams>(notification.params)
    {
        let _ = ui_event_tx.send(UIEvent::LspDiagnostics {
            uri: params.uri,
            version: params.version,
            diagnostics: params.diagnostics,
        });
    }
}

fn parse_work_done_progress(value: serde_json::Value) -> Option<LspProgressKind> {
    match value.get("kind").and_then(|k| k.as_str())? {
        "begin" => {
            let begin = serde_json::from_value::<WorkDoneProgressBegin>(value).ok()?;
            Some(LspProgressKind::Begin {
                title: begin.title,
                message: begin.message,
                percentage: begin.percentage,
            })
        }
        "report" => {
            let report = serde_json::from_value::<WorkDoneProgressReport>(value).ok()?;
            Some(LspProgressKind::Report {
                message: report.message,
                percentage: report.percentage,
            })
        }
        "end" => {
            let end = serde_json::from_value::<WorkDoneProgressEnd>(value).ok()?;
            Some(LspProgressKind::End {
                message: end.message,
            })
        }
        _ => None,
    }
}
fn is_workspace_table_header(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.starts_with('#') {
        return false;
    }
    let trimmed = trimmed.split('#').next().unwrap_or("").trim();
    trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .is_some_and(|table| table.trim() == "workspace")
}

pub fn find_rust_project_root(start_path: &Path) -> Option<PathBuf> {
    let mut current = project_search_start(start_path)?;
    let mut found_manifest_dir: Option<PathBuf> = None;

    loop {
        let manifest_path = current.join("Cargo.toml");
        if manifest_path.is_file() {
            if found_manifest_dir.is_none() {
                found_manifest_dir = Some(current.clone());
            }

            // If this Cargo.toml declares a `[workspace]` table header, treat it as root.
            if let Ok(contents) = std::fs::read_to_string(&manifest_path)
                && contents.lines().any(is_workspace_table_header)
            {
                return Some(current);
            }
        }

        match current.parent() {
            Some(parent) if parent != current.as_path() && !parent.as_os_str().is_empty() => {
                current = parent.to_path_buf();
            }
            _ => break,
        }
    }

    found_manifest_dir
}

const C_PROJECT_MARKERS: &[&str] = &[
    "compile_commands.json",
    "compile_flags.txt",
    "CMakeLists.txt",
    "Makefile",
    "makefile",
    "GNUmakefile",
    "meson.build",
    ".clangd",
    ".git",
];

fn project_search_start(start_path: &Path) -> Option<PathBuf> {
    let absolute_start = if start_path.is_absolute() {
        start_path.to_path_buf()
    } else {
        std::env::current_dir()
            .ok()
            .map(|cwd| cwd.join(start_path))
            .unwrap_or_else(|| start_path.to_path_buf())
    };
    let resolved = std::fs::canonicalize(&absolute_start).unwrap_or(absolute_start);
    if resolved.is_file() || (!resolved.exists() && resolved.extension().is_some()) {
        let parent = resolved.parent()?;
        if parent.as_os_str().is_empty() {
            Some(PathBuf::from("."))
        } else {
            Some(parent.to_path_buf())
        }
    } else if resolved.as_os_str().is_empty() {
        Some(PathBuf::from("."))
    } else {
        Some(resolved)
    }
}

pub fn find_c_project_root(start_path: &Path) -> Option<PathBuf> {
    let mut current = project_search_start(start_path)?;
    loop {
        if C_PROJECT_MARKERS.iter().any(|marker| {
            let candidate = current.join(marker);
            if *marker == ".git" {
                candidate.exists()
            } else {
                candidate.is_file()
            }
        }) {
            return Some(current);
        }
        match current.parent() {
            Some(parent) if parent != current.as_path() && !parent.as_os_str().is_empty() => {
                current = parent.to_path_buf();
            }
            _ => break,
        }
    }
    None
}

pub fn path_to_uri(path: &Path) -> Option<Uri> {
    // Prefer canonicalization so existing relative paths resolve symlinks and `.`.
    // For files that do not exist yet (e.g. a new file being saved), fall back to
    // an absolute lexical path so the document still gets a valid `file:` URI.
    let abs_path = match std::fs::canonicalize(path) {
        Ok(canonical) => canonical,
        Err(_) if path.is_absolute() => path.to_path_buf(),
        Err(_) => std::env::current_dir().ok()?.join(path),
    };
    let url = Url::from_file_path(abs_path).ok()?;
    Some(Uri::from(url.to_string()))
}

#[cfg(test)]
mod tests;
