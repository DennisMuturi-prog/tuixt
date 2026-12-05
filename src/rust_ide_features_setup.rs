use std::{
    collections::HashMap,
    io::{BufReader, BufWriter},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        mpsc::{self, Sender},
    },
    thread,
};

use gen_lsp_types::{
    ClientCapabilities, InitializeParams, InitializedParams, Uri, WorkspaceFolder,
    WorkspaceFolders, WorkspaceFoldersInitializeParams,
};
use lsp_server::{Message, Notification, Request, RequestId, Response};
use ratatui::style::Style;
use tree_sitter::{Parser, Query};
use url::Url;

use crate::{
    app::{UIEvent, build_rust_capture_styles},
    lsp_feat::PendingLspRequest,
};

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

pub fn rust_lsp_setup(root_uri: Option<Uri>, project_name: String, ui_event_tx: Sender<UIEvent>) {
    let mut child = match Command::new("rust-analyzer")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child_p) => child_p,
        Err(err) => {
            ui_event_tx
                .send(UIEvent::LspSetupFailed(err.to_string()))
                .unwrap();
            return;
        }
    };
    let child_stdin = child.stdin.take().unwrap();
    let child_stdout = child.stdout.take().unwrap();
    let (to_lsp_tx, to_lsp_rx) = mpsc::channel::<PendingLspRequest>();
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
    let initialize_params = InitializeParams {
        process_id: Some(std::process::id() as i32),
        workspace_folders_initialize_params: WorkspaceFoldersInitializeParams { workspace_folders },
        capabilities: ClientCapabilities::default(),
        ..Default::default()
    };
    let req = Request {
        id: 0.into(),
        method: "initialize".to_string(),
        params: serde_json::to_value(initialize_params).unwrap(),
    };
    let message_req = Message::Request(req);
    if let Err(err) = message_req.write(&mut to_lsp_stdin_writer) {
        ui_event_tx
            .send(UIEvent::LspSetupFailed(err.to_string()))
            .unwrap();
        return;
    };

    let mut from_lsp_stdout_reader = BufReader::new(child_stdout);

    while let Ok(Some(msg)) = Message::read(&mut from_lsp_stdout_reader) {
        match msg {
            Message::Request(request) => {
                handle_window_show_msg_req(request, &ui_event_tx);
            }
            Message::Response(response) => {
                handle_initialized_response(to_lsp_tx.clone(), response, &ui_event_tx);
                let notification = Notification {
                    method: "initialized".to_string(),
                    params: serde_json::to_value(InitializedParams::default()).unwrap(),
                };
                let message_notif = Message::Notification(notification);
                if let Err(err) = message_notif.write(&mut to_lsp_stdin_writer) {
                    ui_event_tx
                        .send(UIEvent::LspSetupFailed(err.to_string()))
                        .unwrap();
                    return;
                };
                break;
            }
            Message::Notification(notification) => {
                handle_notification(&ui_event_tx, notification);
            }
        }
    }

    thread::spawn(move || {
        let pending = Arc::new(Mutex::new(HashMap::<RequestId, PendingLspRequest>::new()));
        let mut id = 1;

        while let Ok(msg) = to_lsp_rx.recv() {
            id += 1;
            pending
                .lock()
                .unwrap()
                .insert(id.into(), PendingLspRequest::Initialize);
        }
    });
    thread::spawn(move || {
        while let Ok(Some(msg)) = Message::read(&mut from_lsp_stdout_reader) {
            match msg {
                Message::Request(request) => {
                    handle_window_show_msg_req(request, &ui_event_tx);
                }
                Message::Response(response) => {
                    handle_initialized_response(to_lsp_tx.clone(), response, &ui_event_tx);
                    break;
                }
                Message::Notification(notification) => {
                    handle_notification(&ui_event_tx, notification);
                }
            }
        }
    });
}

fn handle_response(pending_request: PendingLspRequest) {}
fn handle_window_show_msg_req(request: Request, ui_event_tx: &Sender<UIEvent>) {
    if request.method == "window/showMessageRequest" {
        if let Ok(p) =
            serde_json::from_value::<gen_lsp_types::ShowMessageRequestParams>(request.params)
        {
            ui_event_tx
                .send(UIEvent::LspShowMessageRequest {
                    id: request.id,
                    message: p.message,
                    severity: p.kind,
                    actions: p.actions,
                })
                .unwrap();
        }
    }
}

fn handle_initialized_response(
    to_lsp_sender_tx: Sender<PendingLspRequest>,
    response: Response,
    ui_event_tx: &Sender<UIEvent>,
) {
    match response.response_result {
        Ok(response_result) => {
            if let Ok(p) =
                serde_json::from_value::<gen_lsp_types::InitializeResult>(response_result)
            {
                ui_event_tx
                    .send(UIEvent::LspInitialized {
                        sender: to_lsp_sender_tx,
                        server_capabilities: p.capabilities,
                        server_info: p.server_info,
                    })
                    .unwrap();
            }
        }
        Err(err) => {
            ui_event_tx
                .send(UIEvent::LspSetupFailed(err.message))
                .unwrap();
        }
    }
}
fn handle_notification(ui_event_tx: &Sender<UIEvent>, notification: Notification) {
    if notification.method == "window/showMessage" {
        if let Ok(p) =
            serde_json::from_value::<gen_lsp_types::ShowMessageParams>(notification.params)
        {
            ui_event_tx
                .send(UIEvent::LspLogs {
                    message: p.message,
                    severity: p.kind,
                })
                .unwrap();
        }
    } else if notification.method == "window/logMessage" {
        if let Ok(p) =
            serde_json::from_value::<gen_lsp_types::LogMessageParams>(notification.params)
        {
            ui_event_tx
                .send(UIEvent::LspLogs {
                    message: p.message,
                    severity: p.kind,
                })
                .unwrap();
        }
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
