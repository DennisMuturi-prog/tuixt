use lsp_server::{Notification, Response};

/// Supported programming languages for LSP and syntax-highlighting routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    Rust,
    C,
    Cpp,
}

impl Language {
    /// Parses a language identifier string (e.g. `"rust"`, `"c"`, `"cpp"`).
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "rust" => Some(Self::Rust),
            "c" => Some(Self::C),
            "cpp" => Some(Self::Cpp),
            _ => None,
        }
    }

    /// Returns the LSP `languageId` string for this language.
    #[must_use]
    pub const fn lsp_id(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::C => "c",
            Self::Cpp => "cpp",
        }
    }

    /// Returns the default language server executable name for this language.
    #[must_use]
    pub const fn server_command(self) -> &'static str {
        match self {
            Self::Rust => "rust-analyzer",
            Self::C | Self::Cpp => "clangd",
        }
    }
}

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

#[derive(Debug)]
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
