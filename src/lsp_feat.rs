use lsp_server::{Notification, Response};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LspRequestKind {
    Completion,
    CompletionResolve,
    CodeAction,
    CodeActionResolve,
    Formatting,
    ExecuteCommand,
    Definition,
    Hover,
}

pub enum ToLspMessage {
    Request {
        method: String,
        params: serde_json::Value,
        kind: LspRequestKind,
        token: u64,
    },
    Cancel(LspRequestKind),
    Response(Response),
    Notification(Notification),
    Shutdown,
}