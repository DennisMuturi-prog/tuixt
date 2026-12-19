use std::{
    collections::HashMap,
    io::{BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use gen_lsp_types::{
    ClientCapabilities, ClientCodeActionKindOptions, ClientCodeActionLiteralOptions,
    ClientCodeActionResolveOptions, ClientCompletionItemOptions,
    ClientCompletionItemResolveOptions, CodeAction, CodeActionClientCapabilities, CodeActionKind,
    CodeActionResponse, CompletionClientCapabilities, CompletionItem, CompletionItemTag,
    CompletionItemTagOptions, CompletionResponse, DocumentFormattingClientCapabilities,
    InitializeParams, InitializedParams, MarkupKind, ProgressParams,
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
    app::{LspProgressKind, UIEvent, build_rust_capture_styles},
    lsp_feat::{LspRequestKind, ToLspMessage},
};

struct LspLifecycle {
    shutdown_requested: AtomicBool,
    to_lsp_tx: Mutex<Option<Sender<ToLspMessage>>>,
    child: Mutex<Option<Child>>,
    finished: (Mutex<bool>, Condvar),
}

impl LspLifecycle {
    fn new() -> Self {
        Self {
            shutdown_requested: AtomicBool::new(false),
            to_lsp_tx: Mutex::new(None),
            child: Mutex::new(None),
            finished: (Mutex::new(false), Condvar::new()),
        }
    }

    fn mark_finished(&self) {
        let (lock, cvar) = &self.finished;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }

    fn kill_child(&self) {
        if let Some(mut child) = self.child.lock().unwrap().take() {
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

        if let Some(tx) = self.lifecycle.to_lsp_tx.lock().unwrap().as_ref() {
            let _ = tx.send(ToLspMessage::Shutdown);
        }

        let (lock, cvar) = &self.lifecycle.finished;
        let guard = lock.lock().unwrap();
        let wait_result = cvar
            .wait_timeout_while(guard, Duration::from_secs(3), |done| !*done)
            .unwrap();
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

pub fn start_rust_lsp(
    root_uri: Option<Uri>,
    project_name: String,
    ui_event_tx: Sender<UIEvent>,
) -> LspHandle {
    let lifecycle = Arc::new(LspLifecycle::new());
    let thread_lifecycle = Arc::clone(&lifecycle);
    let join_handle = thread::spawn(move || {
        rust_lsp_setup(root_uri, project_name, ui_event_tx, thread_lifecycle);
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
        self.0.mark_finished();
    }
}

pub fn rust_syntax_highlighting_setup() -> (Option<Parser>, Option<Query>, Option<Vec<Style>>) {
    let language = tree_sitter_rust::LANGUAGE.into();
    let mut parser = Parser::new();
    parser
        .set_language(&language)
        .expect("Error loading Rust grammar");
    let highlights_query = Query::new(&language, tree_sitter_rust::HIGHLIGHTS_QUERY).unwrap();
    let highlights_styles = build_rust_capture_styles(&highlights_query);
    (
        Some(parser),
        Some(highlights_query),
        Some(highlights_styles),
    )
}

fn rust_lsp_setup(
    root_uri: Option<Uri>,
    project_name: String,
    ui_event_tx: Sender<UIEvent>,
    lifecycle: Arc<LspLifecycle>,
) {
    let _finish_guard = FinishGuard(Arc::clone(&lifecycle));

    let mut child = match Command::new("rust-analyzer")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child_p) => child_p,
        Err(err) => {
            let _ = ui_event_tx.send(UIEvent::LspSetupFailed(err.to_string()));
            return;
        }
    };
    let child_stdin = child.stdin.take().unwrap();
    let child_stdout = child.stdout.take().unwrap();
    *lifecycle.child.lock().unwrap() = Some(child);

    let (to_lsp_tx, to_lsp_rx) = mpsc::channel::<ToLspMessage>();
    *lifecycle.to_lsp_tx.lock().unwrap() = Some(to_lsp_tx.clone());

    let mut to_lsp_stdin_writer = BufWriter::new(child_stdin);
    let workspace_folders = match root_uri {
        Some(root_uri) => Some(WorkspaceFolders::WorkspaceFolderList(vec![
            WorkspaceFolder {
                uri: root_uri,
                name: project_name,
            },
        ])),
        None => None,
    };
    let client_capabilities = ClientCapabilities {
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
            publish_diagnostics: Some(PublishDiagnosticsClientCapabilities::default()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let initialize_params = InitializeParams {
        process_id: Some(std::process::id() as i32),
        workspace_folders_initialize_params: WorkspaceFoldersInitializeParams { workspace_folders },
        capabilities: client_capabilities,
        ..Default::default()
    };
    let req = Request {
        id: 0.into(),
        method: "initialize".to_string(),
        params: serde_json::to_value(initialize_params).unwrap(),
    };
    let message_req = Message::Request(req);
    if let Err(err) = message_req
        .write(&mut to_lsp_stdin_writer)
        .and_then(|()| to_lsp_stdin_writer.flush())
    {
        let _ = ui_event_tx.send(UIEvent::LspSetupFailed(err.to_string()));
        cleanup_child(&lifecycle);
        return;
    };

    let mut from_lsp_stdout_reader = BufReader::new(child_stdout);
    let mut initialized = false;

    while let Ok(Some(msg)) = Message::read(&mut from_lsp_stdout_reader) {
        if lifecycle.shutdown_requested.load(Ordering::Acquire) {
            break;
        }
        match msg {
            Message::Request(request) => {
                handle_request(request, &ui_event_tx, |resp| {
                    let _ = Message::Response(resp).write(&mut to_lsp_stdin_writer);
                    let _ = to_lsp_stdin_writer.flush();
                });
            }
            Message::Response(response) => {
                if lifecycle.shutdown_requested.load(Ordering::Acquire) {
                    break;
                }
                handle_initialized_response(to_lsp_tx.clone(), response, &ui_event_tx);
                let notification = Notification {
                    method: "initialized".to_string(),
                    params: serde_json::to_value(InitializedParams::default()).unwrap(),
                };
                let message_notif = Message::Notification(notification);
                if let Err(err) = message_notif
                    .write(&mut to_lsp_stdin_writer)
                    .and_then(|()| to_lsp_stdin_writer.flush())
                {
                    let _ = ui_event_tx.send(UIEvent::LspSetupFailed(err.to_string()));
                    cleanup_child(&lifecycle);
                    return;
                };
                initialized = true;
                break;
            }
            Message::Notification(notification) => {
                handle_notification(&ui_event_tx, notification);
            }
        }
    }

    if !initialized || lifecycle.shutdown_requested.load(Ordering::Acquire) {
        let _ = send_exit_notification(&mut to_lsp_stdin_writer);
        drop(to_lsp_stdin_writer);
        cleanup_child(&lifecycle);
        return;
    }

    let pending_shutdown_id = Arc::new(Mutex::new(None::<RequestId>));
    let shutdown_ack = Arc::new((Mutex::new(false), Condvar::new()));
    let pending_requests = Arc::new(Mutex::new(HashMap::<RequestId, LspRequestKind>::new()));

    let writer_pending_shutdown_id = Arc::clone(&pending_shutdown_id);
    let writer_shutdown_ack = Arc::clone(&shutdown_ack);
    let writer_pending_requests = Arc::clone(&pending_requests);
    let writer_handle = thread::spawn(move || {
        let mut next_request_id: i32 = 1;
        let mut shutdown_sent = false;

        while let Ok(msg) = to_lsp_rx.recv() {
            match msg {
                ToLspMessage::Request {
                    method,
                    params,
                    kind,
                } => {
                    if matches!(
                        kind,
                        LspRequestKind::Completion
                            | LspRequestKind::CompletionResolve
                            | LspRequestKind::CodeAction
                            | LspRequestKind::Formatting
                    ) {
                        if cancel_pending_requests(
                            &writer_pending_requests,
                            &mut to_lsp_stdin_writer,
                            kind,
                        )
                        .is_err()
                        {
                            break;
                        }
                    }
                    let req_id: RequestId = next_request_id.into();
                    next_request_id += 1;
                    writer_pending_requests
                        .lock()
                        .unwrap()
                        .insert(req_id.clone(), kind);
                    let req = Request {
                        id: req_id.clone(),
                        method,
                        params,
                    };
                    if write_and_flush(&mut to_lsp_stdin_writer, Message::Request(req)).is_err() {
                        writer_pending_requests.lock().unwrap().remove(&req_id);
                        break;
                    }
                }
                ToLspMessage::Cancel(kind) => {
                    if cancel_pending_requests(
                        &writer_pending_requests,
                        &mut to_lsp_stdin_writer,
                        kind,
                    )
                    .is_err()
                    {
                        break;
                    }
                }
                ToLspMessage::Response(resp) => {
                    if write_and_flush(&mut to_lsp_stdin_writer, Message::Response(resp)).is_err() {
                        break;
                    }
                }
                ToLspMessage::Notification(notif) => {
                    if write_and_flush(&mut to_lsp_stdin_writer, Message::Notification(notif))
                        .is_err()
                    {
                        break;
                    }
                }
                ToLspMessage::Shutdown => {
                    let shutdown_id: RequestId = next_request_id.into();
                    *writer_pending_shutdown_id.lock().unwrap() = Some(shutdown_id.clone());

                    let shutdown_req = Request {
                        id: shutdown_id,
                        method: "shutdown".to_string(),
                        params: serde_json::Value::Null,
                    };
                    if write_and_flush(&mut to_lsp_stdin_writer, Message::Request(shutdown_req))
                        .is_ok()
                    {
                        let (lock, cvar) = &*writer_shutdown_ack;
                        let guard = lock.lock().unwrap();
                        let _ = cvar.wait_timeout_while(
                            guard,
                            Duration::from_secs(2),
                            |acked| !*acked,
                        );
                        let _ = send_exit_notification(&mut to_lsp_stdin_writer);
                    }
                    shutdown_sent = true;
                    break;
                }
            }
        }

        if !shutdown_sent {
            let _ = send_exit_notification(&mut to_lsp_stdin_writer);
        }
        drop(to_lsp_stdin_writer);
    });

    let reader_pending_shutdown_id = Arc::clone(&pending_shutdown_id);
    let reader_shutdown_ack = Arc::clone(&shutdown_ack);
    let reader_pending_requests = Arc::clone(&pending_requests);
    let reader_handle = thread::spawn(move || {
        while let Ok(Some(msg)) = Message::read(&mut from_lsp_stdout_reader) {
            match msg {
                Message::Request(request) => {
                    handle_request(request, &ui_event_tx, |resp| {
                        let _ = to_lsp_tx.send(ToLspMessage::Response(resp));
                    });
                }
                Message::Response(response) => {
                    let is_shutdown_resp = reader_pending_shutdown_id
                        .lock()
                        .unwrap()
                        .as_ref()
                        == Some(&response.id);
                    if is_shutdown_resp {
                        let (lock, cvar) = &*reader_shutdown_ack;
                        *lock.lock().unwrap() = true;
                        cvar.notify_all();
                    } else if let Some(kind) =
                        reader_pending_requests.lock().unwrap().remove(&response.id)
                    {
                        handle_pending_response(kind, response, &ui_event_tx);
                    }
                }
                Message::Notification(notification) => {
                    handle_notification(&ui_event_tx, notification);
                }
            }
        }
    });

    let _ = writer_handle.join();
    cleanup_child(&lifecycle);
    let _ = reader_handle.join();
}

fn cancel_pending_requests(
    pending_requests: &Arc<Mutex<HashMap<RequestId, LspRequestKind>>>,
    writer: &mut BufWriter<ChildStdin>,
    kind: LspRequestKind,
) -> std::io::Result<()> {
    let stale_ids: Vec<RequestId> = {
        let mut pending = pending_requests.lock().unwrap();
        let ids: Vec<RequestId> = pending
            .iter()
            .filter_map(|(id, k)| (*k == kind).then(|| id.clone()))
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

fn write_and_flush(writer: &mut BufWriter<ChildStdin>, msg: Message) -> std::io::Result<()> {
    msg.write(writer)?;
    writer.flush()
}

fn send_exit_notification(writer: &mut BufWriter<ChildStdin>) -> std::io::Result<()> {
    let exit_notif = Notification {
        method: "exit".to_string(),
        params: serde_json::Value::Null,
    };
    write_and_flush(writer, Message::Notification(exit_notif))
}

fn cleanup_child(lifecycle: &LspLifecycle) {
    let Some(mut child) = lifecycle.child.lock().unwrap().take() else {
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
        if let Ok(p) =
            serde_json::from_value::<gen_lsp_types::ShowMessageRequestParams>(request.params)
        {
            let _ = ui_event_tx.send(UIEvent::LspShowMessageRequest {
                id: request.id,
                message: p.message,
                severity: p.kind,
                actions: p.actions,
            });
        }
    } else if request.method == "window/workDoneProgress/create" {
        if serde_json::from_value::<WorkDoneProgressCreateParams>(request.params).is_ok() {
            send_response(Response::new_ok(request.id, serde_json::Value::Null));
        }
    }
}

fn handle_pending_response(
    kind: LspRequestKind,
    response: Response,
    ui_event_tx: &Sender<UIEvent>,
) {
    match kind {
        LspRequestKind::Completion => {
            let (items, is_incomplete): (Vec<CompletionItem>, bool) = match response.response_result
            {
                Ok(val) if !val.is_null() => {
                    match serde_json::from_value::<CompletionResponse>(val) {
                        Ok(CompletionResponse::CompletionItemList(items)) => (items, false),
                        Ok(CompletionResponse::CompletionList(list)) => {
                            (list.items, list.is_incomplete)
                        }
                        Err(_) => (Vec::new(), false),
                    }
                }
                _ => (Vec::new(), false),
            };
            let _ = ui_event_tx.send(UIEvent::LspCompletions {
                items,
                is_incomplete,
            });
        }
        LspRequestKind::CompletionResolve => match response.response_result {
            Ok(val) if !val.is_null() => {
                if let Ok(item) = serde_json::from_value::<CompletionItem>(val) {
                    let _ = ui_event_tx.send(UIEvent::LspCompletionItemResolved(item));
                }
            }
            Ok(_) => {}
            Err(err) if err.code == -32800 => {}
            Err(err) => {
                let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                    kind,
                    message: err.message,
                });
            }
        },
        LspRequestKind::CodeAction => match response.response_result {
            Ok(val) if val.is_null() => {
                let _ = ui_event_tx.send(UIEvent::LspCodeActions {
                    actions: Vec::new(),
                });
            }
            Ok(val) => match serde_json::from_value::<Vec<CodeActionResponse>>(val) {
                Ok(actions) => {
                    let _ = ui_event_tx.send(UIEvent::LspCodeActions { actions });
                }
                Err(err) => {
                    let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                        kind,
                        message: format!("Failed to parse code actions: {err}"),
                    });
                }
            },
            Err(err) if err.code == -32800 => {}
            Err(err) => {
                let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                    kind,
                    message: err.message,
                });
            }
        },
        LspRequestKind::CodeActionResolve => match response.response_result {
            Ok(val) => match serde_json::from_value::<CodeAction>(val) {
                Ok(action) => {
                    let _ = ui_event_tx.send(UIEvent::LspCodeActionResolved(action));
                }
                Err(err) => {
                    let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                        kind,
                        message: format!("Failed to parse resolved code action: {err}"),
                    });
                }
            },
            Err(err) if err.code == -32800 => {}
            Err(err) => {
                let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                    kind,
                    message: err.message,
                });
            }
        },
        LspRequestKind::Formatting => match response.response_result {
            Ok(val) if val.is_null() => {
                let _ = ui_event_tx.send(UIEvent::LspFormattingEdits { edits: Vec::new() });
            }
            Ok(val) => match serde_json::from_value::<Vec<TextEdit>>(val) {
                Ok(edits) => {
                    let _ = ui_event_tx.send(UIEvent::LspFormattingEdits { edits });
                }
                Err(err) => {
                    let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                        kind,
                        message: format!("Failed to parse formatting edits: {err}"),
                    });
                }
            },
            Err(err) if err.code == -32800 => {}
            Err(err) => {
                let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                    kind,
                    message: err.message,
                });
            }
        },
        LspRequestKind::ExecuteCommand => {
            if let Err(err) = response.response_result {
                let _ = ui_event_tx.send(UIEvent::LspRequestFailed {
                    kind,
                    message: err.message,
                });
            }
        }
    }
}

fn handle_initialized_response(
    to_lsp_sender_tx: Sender<ToLspMessage>,
    response: Response,
    ui_event_tx: &Sender<UIEvent>,
) {
    match response.response_result {
        Ok(response_result) => {
            if let Ok(p) =
                serde_json::from_value::<gen_lsp_types::InitializeResult>(response_result)
            {
                let _ = ui_event_tx.send(UIEvent::LspInitialized {
                    sender: to_lsp_sender_tx,
                    server_capabilities: p.capabilities,
                    server_info: p.server_info,
                });
            }
        }
        Err(err) => {
            let _ = ui_event_tx.send(UIEvent::LspSetupFailed(err.message));
        }
    }
}
fn handle_notification(ui_event_tx: &Sender<UIEvent>, notification: Notification) {
    if notification.method == "window/showMessage" {
        if let Ok(p) =
            serde_json::from_value::<gen_lsp_types::ShowMessageParams>(notification.params)
        {
            let _ = ui_event_tx.send(UIEvent::LspLogs {
                message: p.message,
                severity: p.kind,
            });
        }
    } else if notification.method == "window/logMessage" {
        if let Ok(p) =
            serde_json::from_value::<gen_lsp_types::LogMessageParams>(notification.params)
        {
            let _ = ui_event_tx.send(UIEvent::LspLogs {
                message: p.message,
                severity: p.kind,
            });
        }
    } else if notification.method == "$/progress" {
        if let Ok(progress) = serde_json::from_value::<ProgressParams>(notification.params)
            && let Some(kind) = parse_work_done_progress(progress.value)
        {
            let _ = ui_event_tx.send(UIEvent::LspProgress {
                token: progress.token,
                kind,
            });
        }
    } else if notification.method == "textDocument/publishDiagnostics" {
        if let Ok(params) = serde_json::from_value::<PublishDiagnosticsParams>(notification.params) {
            let _ = ui_event_tx.send(UIEvent::LspDiagnostics {
                uri: params.uri,
                version: params.version,
                diagnostics: params.diagnostics,
            });
        }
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
pub fn find_rust_project_root(start_path: &Path) -> Option<PathBuf> {
    let mut current = if start_path.is_file() {
        start_path.parent()?
    } else {
        start_path
    };

    let mut found_manifest_dir: Option<PathBuf> = None;

    loop {
        let manifest_path = current.join("Cargo.toml");
        if manifest_path.is_file() {
            if found_manifest_dir.is_none() {
                found_manifest_dir = Some(current.to_path_buf());
            }

            // If this Cargo.toml declares a workspace, treat it as the workspace root.
            if let Ok(contents) = std::fs::read_to_string(&manifest_path) {
                if contents.contains("[workspace]") {
                    return Some(current.to_path_buf());
                }
            }
        }

        match current.parent() {
            Some(parent) if parent != current => current = parent,
            _ => break,
        }
    }

    found_manifest_dir
}

pub fn path_to_uri(path: &Path) -> Option<Uri> {
    // Canonicalize so the path is absolute (e.g., resolves "." or relative paths)
    let abs_path = std::fs::canonicalize(path).ok()?;
    let url = Url::from_file_path(abs_path).ok()?;
    Some(Uri::from(url.to_string()))
}

#[cfg(test)]
#[path = "../tests/old/rust_ide_features_setup_tests.rs"]
mod tests;
