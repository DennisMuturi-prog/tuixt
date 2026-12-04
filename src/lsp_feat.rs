use gen_lsp_types::InitializeResult;

pub struct LspEvent{}

pub enum PendingRequest {
    Initialize,
    Shutdown
}