use std::{
    collections::BTreeMap,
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
    WorkDoneProgressReport, WorkspaceClientCapabilities, WorkspaceFolder, WorkspaceFolders,
    WorkspaceFoldersInitializeParams,
};
use lsp_server::{Message, Notification, Request, RequestId, Response};
use ratatui::style::Style;
use tree_sitter::{Parser, Query};
use url::Url;

pub use crate::lsp_feat::Language;
use crate::{
    app::{LspProgressKind, UIEvent, build_capture_styles},
    lsp_feat::{LspRequestKind, ToLspMessage},
};

/// Time to wait for a graceful LSP `shutdown`/`exit` handshake in `LspHandle::shutdown`.
const HANDLE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
/// Time to wait for the server's response to the `shutdown` request before sending `exit`.
const LSP_SHUTDOWN_ACK_TIMEOUT: Duration = Duration::from_secs(2);
/// Time to poll the child process for clean exit before sending `SIGKILL`.
const CHILD_CLEANUP_TIMEOUT: Duration = Duration::from_secs(1);
/// Polling interval while waiting for the child process to exit cleanly.
const CHILD_CLEANUP_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// Extra time to wait for background threads to finish after force-killing the child.
const POST_KILL_WAIT_TIMEOUT: Duration = Duration::from_millis(500);
/// Maximum character length of a single forwarded stderr log line.
const MAX_STDERR_LINE_CHARS: usize = 2000;

struct LspLifecycle {
    session_id: u64,
    shutdown_requested: AtomicBool,
    to_lsp_tx: Mutex<Option<Sender<ToLspMessage>>>,
    // Holds the unreaped child process so only one caller can signal or take it
    // for reaping, preventing a recycled PGID from being signaled.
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
        *lock.lock().expect("LSP finished lock poisoned") = true;
        cvar.notify_all();
    }

    fn mark_finished_best_effort(&self) {
        let (lock, cvar) = &self.finished;
        if let Ok(mut done) = lock.lock() {
            *done = true;
            cvar.notify_all();
        }
    }

    fn signal_kill_child_nonblocking(&self) {
        if let Ok(mut guard) = self.child.lock()
            && let Some(child) = guard.as_mut()
        {
            send_sigkill_only(child);
        }
    }

    fn kill_child(&self) {
        let child = self.child.lock().expect("LSP child lock poisoned").take();
        if let Some(mut child) = child {
            force_kill_child(&mut child);
        }
    }
}

fn send_sigkill_only(child: &mut Child) {
    #[cfg(unix)]
    {
        if let Ok(pgid) = libc::pid_t::try_from(child.id())
            && pgid > 0
        {
            // SAFETY: `child` has not been reaped yet and was placed in its own
            // process group via `setpgid(0, 0)` in `spawn_lsp_process`.
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
}

fn force_kill_child(child: &mut Child) {
    send_sigkill_only(child);
    let _ = child.wait();
}

pub struct LspHandle {
    lifecycle: Arc<LspLifecycle>,
    join_handle: Option<JoinHandle<()>>,
    shut_down: bool,
}

impl std::fmt::Debug for LspHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LspHandle")
            .field("session_id", &self.lifecycle.session_id)
            .field("shut_down", &self.shut_down)
            .finish()
    }
}

impl LspHandle {
    /// Gracefully shuts down the LSP server (`shutdown` request -> `exit` notification)
    /// and ensures the child process and background threads are cleaned up.
    ///
    /// Callers wanting a graceful LSP handshake should invoke this before dropping
    /// the handle; `Drop` performs immediate non-blocking force termination.
    pub fn shutdown(&mut self) {
        if self.shut_down {
            return;
        }
        self.shut_down = true;
        self.lifecycle
            .shutdown_requested
            .store(true, Ordering::Release);

        let sent_shutdown = {
            let guard = self
                .lifecycle
                .to_lsp_tx
                .lock()
                .expect("LSP lifecycle lock poisoned");
            if let Some(tx) = guard.as_ref() {
                tx.send(ToLspMessage::Shutdown).is_ok()
            } else {
                false
            }
        };

        let mut finished = if sent_shutdown {
            let (lock, cvar) = &self.lifecycle.finished;
            let guard = lock.lock().expect("LSP finished lock poisoned");
            let wait_result = cvar
                .wait_timeout_while(guard, HANDLE_SHUTDOWN_TIMEOUT, |done| !*done)
                .expect("LSP finished lock poisoned");
            *wait_result.0
        } else {
            false
        };

        if !finished {
            self.lifecycle.kill_child();
            let (lock, cvar) = &self.lifecycle.finished;
            let guard = lock.lock().expect("LSP finished lock poisoned");
            let wait_result = cvar
                .wait_timeout_while(guard, POST_KILL_WAIT_TIMEOUT, |done| !*done)
                .expect("LSP finished lock poisoned");
            finished = *wait_result.0;
        }

        if let Some(handle) = self.join_handle.take()
            && finished
        {
            let _ = handle.join();
        }
    }
}

impl Drop for LspHandle {
    fn drop(&mut self) {
        if self.shut_down {
            return;
        }
        self.shut_down = true;
        self.lifecycle
            .shutdown_requested
            .store(true, Ordering::Release);
        self.lifecycle.signal_kill_child_nonblocking();
    }
}

pub fn language_server_command(language_id: &str) -> Option<&'static str> {
    Language::from_id(language_id).map(Language::server_command)
}

pub fn start_lsp_for_session(
    session_id: u64,
    language_id: &str,
    root_uri: Option<Uri>,
    project_name: String,
    ui_event_tx: Sender<UIEvent>,
) -> LspHandle {
    let language = Language::from_id(language_id);
    let language_id = language_id.to_string();
    let lifecycle = Arc::new(LspLifecycle::with_session(session_id));
    let thread_lifecycle = Arc::clone(&lifecycle);
    let join_handle = thread::spawn(move || {
        let Some(language) = language else {
            let _ = ui_event_tx.send(UIEvent::LspSetupFailed {
                session_id,
                message: format!("Unsupported language for LSP: {language_id}"),
            });
            thread_lifecycle.mark_finished();
            return;
        };
        lsp_setup(
            language,
            root_uri,
            project_name,
            ui_event_tx,
            thread_lifecycle,
        );
    });
    LspHandle {
        lifecycle,
        join_handle: Some(join_handle),
        shut_down: false,
    }
}

struct FinishGuard(Arc<LspLifecycle>);

impl Drop for FinishGuard {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.signal_kill_child_nonblocking();
        }
        self.0.mark_finished_best_effort();
    }
}

pub fn syntax_highlighting_setup_for_language(
    language_id: &str,
) -> Option<(Parser, Query, Vec<Style>)> {
    let (language, highlights_query_source): (tree_sitter::Language, &str) =
        match Language::from_id(language_id)? {
            Language::Rust => (
                tree_sitter_rust::LANGUAGE.into(),
                tree_sitter_rust::HIGHLIGHTS_QUERY,
            ),
            Language::C => (
                tree_sitter_c::LANGUAGE.into(),
                tree_sitter_c::HIGHLIGHT_QUERY,
            ),
            // No tree-sitter-cpp grammar is bundled yet.
            Language::Cpp => return None,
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
        workspace: Some(WorkspaceClientCapabilities {
            workspace_folders: Some(true),
            ..Default::default()
        }),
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
                        "additionalTextEdits".to_string(),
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

#[expect(
    deprecated,
    reason = "some language servers still read InitializeParams.root_uri alongside workspace_folders"
)]
fn build_initialize_params(root_uri: Option<Uri>, project_name: String) -> InitializeParams {
    let workspace_folders = root_uri.clone().map(|uri| {
        WorkspaceFolders::WorkspaceFolderList(vec![WorkspaceFolder {
            uri,
            name: project_name,
        }])
    });
    let client_capabilities = build_client_capabilities();
    InitializeParams {
        process_id: i32::try_from(std::process::id()).ok(),
        root_uri,
        workspace_folders_initialize_params: WorkspaceFoldersInitializeParams { workspace_folders },
        capabilities: client_capabilities,
        ..Default::default()
    }
}

struct StderrLogFilter {
    language: Language,
    reported_missing_compile_db: bool,
}

impl StderrLogFilter {
    fn new(language: Language) -> Self {
        Self {
            language,
            reported_missing_compile_db: false,
        }
    }

    fn filter_line(&mut self, line: &str) -> Option<(String, gen_lsp_types::MessageType)> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let (raw, severity) = match self.language {
            Language::C | Language::Cpp => self.filter_clangd_line(trimmed)?,
            Language::Rust => Self::filter_generic_line(trimmed)?,
        };
        let message = truncate_chars(raw, MAX_STDERR_LINE_CHARS);
        (!message.is_empty()).then_some((message, severity))
    }

    fn filter_clangd_line<'a>(
        &mut self,
        line: &'a str,
    ) -> Option<(&'a str, gen_lsp_types::MessageType)> {
        let (level, body) = parse_clangd_log_prefix(line)?;
        if body.is_empty() || is_protocol_trace(body) {
            return None;
        }
        match level {
            'E' => Some((body, gen_lsp_types::MessageType::Error)),
            'W' => Some((body, gen_lsp_types::MessageType::Warning)),
            'I' if body.starts_with("Failed to find compilation database for ") => {
                if self.reported_missing_compile_db {
                    return None;
                }
                self.reported_missing_compile_db = true;
                Some((
                    "No compilation database found; using fallback flags",
                    gen_lsp_types::MessageType::Warning,
                ))
            }
            _ => None,
        }
    }

    fn filter_generic_line(line: &str) -> Option<(&str, gen_lsp_types::MessageType)> {
        if is_protocol_trace(line) || line.starts_with("Content-Length:") {
            return None;
        }
        if line.starts_with("[ERROR")
            || line.starts_with("ERROR ")
            || line.starts_with("error:")
            || line.contains("panicked at ")
        {
            return Some((line, gen_lsp_types::MessageType::Error));
        }
        if line.starts_with("[WARN") || line.starts_with("WARN ") || line.starts_with("warning:") {
            return Some((line, gen_lsp_types::MessageType::Warning));
        }
        None
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => s[..byte_idx].to_string(),
        None => s.to_string(),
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
    let level = match line.as_bytes().first()? {
        b'E' => 'E',
        b'W' => 'W',
        b'I' => 'I',
        b'V' => 'V',
        _ => return None,
    };
    let rest = line.get(1..)?.strip_prefix('[')?;
    let (timestamp, body) = rest.split_once(']')?;
    if timestamp.is_empty()
        || !timestamp
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b':' || b == b'.')
    {
        return None;
    }
    Some((level, body.trim()))
}

fn read_stderr_logs<R: Read>(
    stderr: R,
    language: Language,
    session_id: u64,
    ui_event_tx: &Sender<UIEvent>,
) {
    use std::io::BufRead;
    let mut reader = BufReader::new(stderr);
    let mut filter = StderrLogFilter::new(language);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {
                while matches!(buf.last(), Some(b'\n' | b'\r')) {
                    buf.pop();
                }
                let line = String::from_utf8_lossy(&buf);
                if let Some((message, severity)) = filter.filter_line(&line) {
                    let _ = ui_event_tx.send(UIEvent::LspLogs {
                        session_id,
                        message,
                        severity,
                    });
                }
            }
            Err(_) => break,
        }
    }
}

fn spawn_stderr_logger(
    stderr: std::process::ChildStderr,
    language: Language,
    session_id: u64,
    ui_event_tx: Sender<UIEvent>,
) {
    thread::spawn(move || {
        read_stderr_logs(stderr, language, session_id, &ui_event_tx);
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
    let mut cmd = Command::new(command);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setpgid(0, 0)` is async-signal-safe and places the spawned
        // LSP server into its own process group so grandchildren can be killed
        // together on shutdown.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    match cmd.spawn() {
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
    init_result: gen_lsp_types::InitializeResult,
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

    let mut init_result = None;
    let mut setup_failed_sent = false;
    let mut read_error = None;
    loop {
        match Message::read(&mut reader) {
            Ok(Some(msg)) => {
                if lifecycle.shutdown_requested.load(Ordering::Acquire) {
                    break;
                }
                match msg {
                    Message::Request(request) => {
                        handle_handshake_request(
                            lifecycle.session_id,
                            request,
                            ui_event_tx,
                            &mut writer,
                        );
                    }
                    Message::Response(response) => {
                        if lifecycle.shutdown_requested.load(Ordering::Acquire) {
                            break;
                        }
                        if response.id != RequestId::from(0) {
                            continue;
                        }
                        let Some(parsed) =
                            parse_initialize_response(lifecycle.session_id, response, ui_event_tx)
                        else {
                            setup_failed_sent = true;
                            break;
                        };
                        let Ok(initialized_params) =
                            serde_json::to_value(InitializedParams::default())
                        else {
                            let _ = ui_event_tx.send(UIEvent::LspSetupFailed {
                                session_id: lifecycle.session_id,
                                message: "Failed to serialize initialized params".to_string(),
                            });
                            setup_failed_sent = true;
                            break;
                        };
                        let notification = Notification {
                            method: "initialized".to_string(),
                            params: initialized_params,
                        };
                        if let Err(err) =
                            write_and_flush(&mut writer, Message::Notification(notification))
                        {
                            let _ = ui_event_tx.send(UIEvent::LspSetupFailed {
                                session_id: lifecycle.session_id,
                                message: err.to_string(),
                            });
                            setup_failed_sent = true;
                            break;
                        }
                        init_result = Some(parsed);
                        break;
                    }
                    Message::Notification(notification) => {
                        handle_notification(lifecycle.session_id, ui_event_tx, notification);
                    }
                }
            }
            Ok(None) => break,
            Err(err) => {
                read_error = Some(err);
                break;
            }
        }
    }

    let Some(init_result) = init_result else {
        if !setup_failed_sent && !lifecycle.shutdown_requested.load(Ordering::Acquire) {
            let message = match read_error {
                Some(err) => format!("LSP initialization failed: {err}"),
                None => "LSP server exited during initialization".to_string(),
            };
            let _ = ui_event_tx.send(UIEvent::LspSetupFailed {
                session_id: lifecycle.session_id,
                message,
            });
        }
        let _ = send_exit_notification(&mut writer);
        return None;
    };

    if lifecycle.shutdown_requested.load(Ordering::Acquire) {
        let _ = send_exit_notification(&mut writer);
        return None;
    }

    Some(LspConnection {
        writer,
        reader,
        to_lsp_tx,
        to_lsp_rx,
        init_result,
    })
}

fn handle_handshake_request<W: Write>(
    session_id: u64,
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
        handle_request(session_id, request, ui_event_tx, |resp| {
            let _ = write_and_flush(writer, Message::Response(resp));
        });
    }
}

fn install_connection_and_notify(
    lifecycle: &LspLifecycle,
    to_lsp_tx: &Sender<ToLspMessage>,
    init_result: gen_lsp_types::InitializeResult,
    ui_event_tx: &Sender<UIEvent>,
) -> bool {
    let mut tx_guard = lifecycle
        .to_lsp_tx
        .lock()
        .expect("LSP lifecycle lock poisoned");
    if lifecycle.shutdown_requested.load(Ordering::Acquire) {
        return false;
    }
    *tx_guard = Some(to_lsp_tx.clone());
    drop(tx_guard);
    let _ = ui_event_tx.send(UIEvent::LspInitialized {
        session_id: lifecycle.session_id,
        sender: to_lsp_tx.clone(),
        server_capabilities: Box::new(init_result.capabilities),
        server_info: init_result.server_info,
    });
    true
}

fn lsp_setup(
    language: Language,
    root_uri: Option<Uri>,
    project_name: String,
    ui_event_tx: Sender<UIEvent>,
    lifecycle: Arc<LspLifecycle>,
) {
    let _finish_guard = FinishGuard(Arc::clone(&lifecycle));

    if lifecycle.shutdown_requested.load(Ordering::Acquire) {
        return;
    }

    let Some(mut child) = spawn_lsp_process(
        &ui_event_tx,
        language.server_command(),
        lifecycle.session_id,
    ) else {
        return;
    };
    let child_stdin = child
        .stdin
        .take()
        .expect("stdin configured as Stdio::piped()");
    let child_stdout = child
        .stdout
        .take()
        .expect("stdout configured as Stdio::piped()");
    if let Some(child_stderr) = child.stderr.take() {
        spawn_stderr_logger(
            child_stderr,
            language,
            lifecycle.session_id,
            ui_event_tx.clone(),
        );
    }
    *lifecycle.child.lock().expect("LSP child lock poisoned") = Some(child);

    if lifecycle.shutdown_requested.load(Ordering::Acquire) {
        lifecycle.kill_child();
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

    if !install_connection_and_notify(
        &lifecycle,
        &connection.to_lsp_tx,
        connection.init_result,
        &ui_event_tx,
    ) {
        cleanup_child(&lifecycle);
        return;
    }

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
    pending_requests: Arc<Mutex<BTreeMap<RequestId, (LspRequestKind, u64)>>>,
    reader_exited: Arc<AtomicBool>,
}

impl LspThreadState {
    fn new(lifecycle: Arc<LspLifecycle>) -> Self {
        Self {
            lifecycle,
            pending_shutdown_id: Arc::new(Mutex::new(None)),
            shutdown_ack: Arc::new((Mutex::new(false), Condvar::new())),
            pending_requests: Arc::new(Mutex::new(BTreeMap::new())),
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
                    .expect("LSP pending_requests lock poisoned")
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
                        .expect("LSP pending_requests lock poisoned")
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
                    .expect("LSP shutdown lock poisoned") = Some(shutdown_id.clone());

                let shutdown_req = Request {
                    id: shutdown_id,
                    method: "shutdown".to_string(),
                    params: serde_json::Value::Null,
                };
                if write_and_flush(&mut writer, Message::Request(shutdown_req)).is_ok() {
                    let (lock, cvar) = &*state.shutdown_ack;
                    let guard = lock.lock().expect("LSP shutdown lock poisoned");
                    let _ =
                        cvar.wait_timeout_while(guard, LSP_SHUTDOWN_ACK_TIMEOUT, |acked| !*acked);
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
                    handle_request(state.lifecycle.session_id, request, &ui_event_tx, |resp| {
                        let _ = to_lsp_tx.send(ToLspMessage::Response(resp));
                    });
                }
                Message::Response(response) => {
                    let is_shutdown_resp = state
                        .pending_shutdown_id
                        .lock()
                        .expect("LSP shutdown lock poisoned")
                        .as_ref()
                        == Some(&response.id);
                    if is_shutdown_resp {
                        let (lock, cvar) = &*state.shutdown_ack;
                        *lock.lock().expect("LSP shutdown lock poisoned") = true;
                        cvar.notify_all();
                    } else if let Some((kind, token)) = state
                        .pending_requests
                        .lock()
                        .expect("LSP pending_requests lock poisoned")
                        .remove(&response.id)
                    {
                        handle_pending_response(kind, response, token, &ui_event_tx);
                    }
                }
                Message::Notification(notification) => {
                    handle_notification(state.lifecycle.session_id, &ui_event_tx, notification);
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
        *lock.lock().expect("LSP shutdown lock poisoned") = true;
        cvar.notify_all();
    }
    *state
        .lifecycle
        .to_lsp_tx
        .lock()
        .expect("LSP lifecycle lock poisoned") = None;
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
    pending_requests: &Mutex<BTreeMap<RequestId, (LspRequestKind, u64)>>,
    writer: &mut BufWriter<W>,
    kind: LspRequestKind,
) -> std::io::Result<()> {
    let stale_ids: Vec<RequestId> = {
        let mut pending = pending_requests
            .lock()
            .expect("LSP pending_requests lock poisoned");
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
    let deadline = Instant::now() + CHILD_CLEANUP_TIMEOUT;
    loop {
        let child_to_kill = {
            let mut guard = lifecycle.child.lock().expect("LSP child lock poisoned");
            let Some(child) = guard.as_mut() else {
                return;
            };
            match child.try_wait() {
                Ok(Some(_)) => {
                    *guard = None;
                    return;
                }
                Ok(None) if Instant::now() < deadline => None,
                Ok(None) | Err(_) => guard.take(),
            }
        };
        if let Some(mut child) = child_to_kill {
            force_kill_child(&mut child);
            return;
        }
        thread::sleep(CHILD_CLEANUP_POLL_INTERVAL);
    }
}

fn handle_request(
    session_id: u64,
    request: Request,
    ui_event_tx: &Sender<UIEvent>,
    send_response: impl FnOnce(Response),
) {
    if request.method == "window/showMessageRequest" {
        match serde_json::from_value::<gen_lsp_types::ShowMessageRequestParams>(request.params) {
            Ok(p) => {
                let _ = ui_event_tx.send(UIEvent::LspShowMessageRequest {
                    session_id,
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
    let val = match response.response_result {
        Ok(val) => val,
        Err(err) if err.code == LSP_REQUEST_CANCELLED => {
            let _ = ui_event_tx.send(UIEvent::LspRequestCancelled { token, kind });
            return;
        }
        Err(err) => {
            let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                token,
                kind,
                message: err.message,
            });
            return;
        }
    };

    match kind {
        LspRequestKind::Completion => {
            if val.is_null() {
                let _ = ui_event_tx.send(UIEvent::LspCompletions {
                    token,
                    items: Vec::new(),
                    is_incomplete: false,
                });
                return;
            }
            match serde_json::from_value::<CompletionResponse>(val) {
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
            }
        }
        LspRequestKind::CompletionResolve => {
            if val.is_null() {
                let _ = ui_event_tx.send(UIEvent::LspRequestCancelled { token, kind });
                return;
            }
            match serde_json::from_value::<CompletionItem>(val) {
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
            }
        }
        LspRequestKind::CodeAction => {
            if val.is_null() {
                let _ = ui_event_tx.send(UIEvent::LspCodeActions {
                    token,
                    actions: Vec::new(),
                });
                return;
            }
            match serde_json::from_value::<Vec<CodeActionResponse>>(val) {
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
            }
        }
        LspRequestKind::CodeActionResolve => {
            if val.is_null() {
                let _ = ui_event_tx.send(UIEvent::LspRequestCancelled { token, kind });
                return;
            }
            match serde_json::from_value::<CodeAction>(val) {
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
            }
        }
        LspRequestKind::Formatting => {
            if val.is_null() {
                let _ = ui_event_tx.send(UIEvent::LspFormattingEdits {
                    token,
                    edits: Vec::new(),
                });
                return;
            }
            match serde_json::from_value::<Vec<TextEdit>>(val) {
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
            }
        }
        LspRequestKind::ExecuteCommand => {
            let _ = ui_event_tx.send(UIEvent::LspRequestCancelled { token, kind });
        }
        LspRequestKind::Definition => {
            if val.is_null() {
                let _ = ui_event_tx.send(UIEvent::LspDefinition {
                    token,
                    locations: Vec::new(),
                });
                return;
            }
            match serde_json::from_value::<DefinitionResponse>(val) {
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
                            .map(|link| Location::new(link.target_uri, link.target_selection_range))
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
            }
        }
        LspRequestKind::Hover => {
            if val.is_null() {
                let _ = ui_event_tx.send(UIEvent::LspHover { token, hover: None });
                return;
            }
            match serde_json::from_value::<Hover>(val) {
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
            }
        }
    }
}

fn parse_initialize_response(
    session_id: u64,
    response: Response,
    ui_event_tx: &Sender<UIEvent>,
) -> Option<gen_lsp_types::InitializeResult> {
    match response.response_result {
        Ok(response_result) => {
            match serde_json::from_value::<gen_lsp_types::InitializeResult>(response_result) {
                Ok(init_result) => Some(init_result),
                Err(err) => {
                    let _ = ui_event_tx.send(UIEvent::LspSetupFailed {
                        session_id,
                        message: format!("Failed to parse initialize result: {err}"),
                    });
                    None
                }
            }
        }
        Err(err) => {
            let _ = ui_event_tx.send(UIEvent::LspSetupFailed {
                session_id,
                message: err.message,
            });
            None
        }
    }
}

fn handle_notification(session_id: u64, ui_event_tx: &Sender<UIEvent>, notification: Notification) {
    match notification.method.as_str() {
        "window/showMessage" => {
            match serde_json::from_value::<gen_lsp_types::ShowMessageParams>(notification.params) {
                Ok(params) => {
                    let _ = ui_event_tx.send(UIEvent::LspLogs {
                        session_id,
                        message: params.message,
                        severity: params.kind,
                    });
                }
                Err(err) => {
                    let _ = ui_event_tx.send(UIEvent::LspLogs {
                        session_id,
                        message: format!("Failed to parse window/showMessage: {err}"),
                        severity: gen_lsp_types::MessageType::Warning,
                    });
                }
            }
        }
        "window/logMessage" => {
            // Internal server log output is intentionally not shown in the UI footer.
        }
        "$/progress" => match serde_json::from_value::<ProgressParams>(notification.params) {
            Ok(progress) => {
                if let Some(kind) = parse_work_done_progress(progress.value) {
                    let _ = ui_event_tx.send(UIEvent::LspProgress {
                        session_id,
                        token: progress.token,
                        kind,
                    });
                }
            }
            Err(err) => {
                let _ = ui_event_tx.send(UIEvent::LspLogs {
                    session_id,
                    message: format!("Failed to parse $/progress: {err}"),
                    severity: gen_lsp_types::MessageType::Warning,
                });
            }
        },
        "textDocument/publishDiagnostics" => {
            match serde_json::from_value::<PublishDiagnosticsParams>(notification.params) {
                Ok(params) => {
                    let _ = ui_event_tx.send(UIEvent::LspDiagnostics {
                        session_id,
                        uri: params.uri,
                        version: params.version,
                        diagnostics: params.diagnostics,
                    });
                }
                Err(err) => {
                    let _ = ui_event_tx.send(UIEvent::LspLogs {
                        session_id,
                        message: format!("Failed to parse textDocument/publishDiagnostics: {err}"),
                        severity: gen_lsp_types::MessageType::Warning,
                    });
                }
            }
        }
        _ => {}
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
    // For files that do not exist yet (e.g. a new file being saved), canonicalize
    // the nearest existing ancestor directory and join the remaining tail so symlinks
    // in the workspace root still match `root_uri`.
    let abs_path = match std::fs::canonicalize(path) {
        Ok(canonical) => canonical,
        Err(_) => {
            let lexical_abs = if path.is_absolute() {
                path.to_path_buf()
            } else {
                std::env::current_dir().ok()?.join(path)
            };
            let mut tail = Vec::new();
            let mut cursor = lexical_abs.as_path();
            let mut resolved = None;
            while let Some(name) = cursor.file_name() {
                tail.push(name.to_os_string());
                let Some(parent) = cursor.parent() else {
                    break;
                };
                if let Ok(canonical_parent) = std::fs::canonicalize(parent) {
                    let mut full = canonical_parent;
                    for comp in tail.into_iter().rev() {
                        full.push(comp);
                    }
                    resolved = Some(full);
                    break;
                }
                cursor = parent;
            }
            resolved.unwrap_or(lexical_abs)
        }
    };
    let url = Url::from_file_path(abs_path).ok()?;
    Some(Uri::from(url.to_string()))
}

#[cfg(test)]
mod tests;
