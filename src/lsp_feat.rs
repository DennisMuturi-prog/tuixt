use lsp_server::{Notification, Response};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LspRequestKind {
    Completion,
}

pub enum ToLspMessage {
    Request {
        method: String,
        params: serde_json::Value,
        kind: LspRequestKind,
    },
    Response(Response),
    Notification(Notification),
    Shutdown,
}