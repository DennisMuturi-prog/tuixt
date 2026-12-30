//! Language Server Protocol client runtime behind a transport seam.
//!
//! This module has zero dependency on `crate::app`: callers supply an
//! [`LspTransport`] (production child process or in-memory test pipe) and an
//! event callback receiving [`LspEvent`].

#[cfg(test)]
use std::collections::VecDeque;
use std::{
    collections::BTreeMap,
    fmt,
    io::{self, BufRead, BufReader, BufWriter, Read, Write},
    path::Path,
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
    DefinitionResponse, Diagnostic, DocumentFormattingClientCapabilities, Hover,
    HoverClientCapabilities, InitializeParams, InitializeResult, InitializedParams, Location,
    MarkupKind, MessageActionItem, MessageType, ProgressParams, ProgressToken,
    PublishDiagnosticsClientCapabilities, PublishDiagnosticsParams, ServerCapabilities, ServerInfo,
    ShowMessageParams, ShowMessageRequestParams, TextDocumentClientCapabilities,
    TextDocumentSyncClientCapabilities, TextEdit, Uri, WindowClientCapabilities,
    WorkDoneProgressBegin, WorkDoneProgressCreateParams, WorkDoneProgressEnd,
    WorkDoneProgressReport, WorkspaceClientCapabilities, WorkspaceFolder, WorkspaceFolders,
    WorkspaceFoldersInitializeParams,
};
use lsp_server::{Message, Notification, Request, RequestId, Response};
use url::Url;

use crate::language::Language;

/// Time to wait for a graceful LSP `shutdown`/`exit` handshake in [`LspHandle::shutdown`].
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

const JSONRPC_METHOD_NOT_FOUND: i32 = -32601;
const JSONRPC_INVALID_PARAMS: i32 = -32602;
const LSP_REQUEST_CANCELLED: i32 = -32800;

/// Categories of outgoing LSP requests tracked for cancellation and response correlation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LspRequestKind {
    /// `textDocument/completion` request.
    Completion,
    /// `completionItem/resolve` request.
    CompletionResolve,
    /// `textDocument/codeAction` request.
    CodeAction,
    /// `codeAction/resolve` request.
    CodeActionResolve,
    /// `textDocument/formatting` request.
    Formatting,
    /// `workspace/executeCommand` request.
    ExecuteCommand,
    /// `textDocument/definition` request.
    Definition,
    /// `textDocument/hover` request.
    Hover,
}

impl LspRequestKind {
    /// Request kinds that cancel earlier in-flight requests of the same kind and on tab switch.
    pub const AUTO_CANCEL_KINDS: [Self; 7] = [
        Self::Completion,
        Self::CompletionResolve,
        Self::CodeAction,
        Self::CodeActionResolve,
        Self::Formatting,
        Self::Definition,
        Self::Hover,
    ];

    /// Returns true when issuing a new request of this kind supersedes any previous one.
    #[must_use]
    pub const fn cancels_previous(self) -> bool {
        !matches!(self, Self::ExecuteCommand)
    }
}

/// Commands sent from the editor to the LSP writer thread.
#[derive(Debug)]
pub enum ToLspMessage {
    /// Send a JSON-RPC request correlated by `kind` and `token`.
    Request {
        /// LSP method name.
        method: String,
        /// Serialized JSON-RPC request parameters.
        params: serde_json::Value,
        /// Request category used for cancellation and response dispatch.
        kind: LspRequestKind,
        /// Caller-supplied token echoed back on the corresponding event.
        token: u64,
    },
    /// Cancel any in-flight request of the given kind.
    Cancel(LspRequestKind),
    /// Send a response to a server-initiated request.
    Response(Response),
    /// Send a one-way notification to the server.
    Notification(Notification),
    /// Initiate graceful LSP shutdown and exit the writer loop.
    Shutdown,
}

/// Work-done progress notification state emitted by the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LspProgressKind {
    /// Start of a progress task.
    Begin {
        /// Human-readable task title.
        title: String,
        /// Optional initial status message.
        message: Option<String>,
        /// Optional completion percentage (`0..=100`).
        percentage: Option<u32>,
    },
    /// Incremental progress update.
    Report {
        /// Optional updated status message.
        message: Option<String>,
        /// Optional completion percentage (`0..=100`).
        percentage: Option<u32>,
    },
    /// Completion of a progress task.
    End {
        /// Optional final status message.
        message: Option<String>,
    },
}

/// Events emitted by an LSP session toward its caller.
#[derive(Debug)]
pub enum LspEvent {
    /// Handshake completed and the session is ready for requests.
    Initialized {
        /// Session identifier supplied when starting the LSP.
        session_id: u64,
        /// Channel sender for outgoing messages to the writer thread.
        sender: Sender<ToLspMessage>,
        /// Capabilities advertised by the server.
        server_capabilities: Box<ServerCapabilities>,
        /// Optional server name and version metadata.
        server_info: Option<ServerInfo>,
    },
    /// Startup, connection, or background thread failed.
    SetupFailed {
        /// Session identifier supplied when starting the LSP.
        session_id: u64,
        /// Human-readable failure description.
        message: String,
    },
    /// Log or showMessage notification from the server or stderr.
    Log {
        /// Session identifier supplied when starting the LSP.
        session_id: u64,
        /// Log message text.
        message: String,
        /// LSP message severity.
        severity: MessageType,
    },
    /// Server-initiated `window/showMessageRequest` awaiting a user response.
    ShowMessageRequest {
        /// Session identifier supplied when starting the LSP.
        session_id: u64,
        /// JSON-RPC request ID to reply to.
        id: RequestId,
        /// Prompt message shown to the user.
        message: String,
        /// LSP message severity.
        severity: MessageType,
        /// Optional selectable action items.
        actions: Option<Vec<MessageActionItem>>,
    },
    /// Work-done progress update from the server.
    Progress {
        /// Session identifier supplied when starting the LSP.
        session_id: u64,
        /// Progress token identifying the task.
        token: ProgressToken,
        /// Progress lifecycle payload.
        kind: LspProgressKind,
    },
    /// Diagnostics published for a document URI.
    Diagnostics {
        /// Session identifier supplied when starting the LSP.
        session_id: u64,
        /// Document URI.
        uri: Uri,
        /// Optional document version associated with the diagnostics.
        version: Option<i32>,
        /// Diagnostic entries for the document.
        diagnostics: Vec<Diagnostic>,
    },
    /// Response to a completion request.
    Completions {
        /// Request token echoed from [`ToLspMessage::Request`].
        token: u64,
        /// Returned completion items.
        items: Vec<CompletionItem>,
        /// Whether more items may be available on further typing.
        is_incomplete: bool,
    },
    /// Response to a `completionItem/resolve` request.
    CompletionItemResolved {
        /// Request token echoed from [`ToLspMessage::Request`].
        token: u64,
        /// Resolved completion item.
        item: Box<CompletionItem>,
    },
    /// Response to a `textDocument/codeAction` request.
    CodeActions {
        /// Request token echoed from [`ToLspMessage::Request`].
        token: u64,
        /// Returned code actions or commands.
        actions: Vec<CodeActionResponse>,
    },
    /// Response to a `codeAction/resolve` request.
    CodeActionResolved {
        /// Request token echoed from [`ToLspMessage::Request`].
        token: u64,
        /// Resolved code action.
        action: Box<CodeAction>,
    },
    /// Response to a `textDocument/formatting` request.
    FormattingEdits {
        /// Request token echoed from [`ToLspMessage::Request`].
        token: u64,
        /// Text edits returned by the formatter.
        edits: Vec<TextEdit>,
    },
    /// Response to a `textDocument/definition` request.
    Definition {
        /// Request token echoed from [`ToLspMessage::Request`].
        token: u64,
        /// Resolved definition locations.
        locations: Vec<Location>,
    },
    /// Response to a `textDocument/hover` request.
    Hover {
        /// Request token echoed from [`ToLspMessage::Request`].
        token: u64,
        /// Optional hover payload.
        hover: Option<Hover>,
    },
    /// Request was cancelled by the server or superseded locally.
    RequestCancelled {
        /// Request token echoed from [`ToLspMessage::Request`].
        token: u64,
        /// Category of the cancelled request.
        kind: LspRequestKind,
    },
    /// Request failed with a JSON-RPC or decode error.
    RequestFailed {
        /// Request token echoed from [`ToLspMessage::Request`].
        token: u64,
        /// Category of the failed request.
        kind: LspRequestKind,
        /// Human-readable error message.
        message: String,
    },
}

/// Callback receiving [`LspEvent`]s from an active LSP session.
type LspEventSink = Arc<dyn Fn(LspEvent) + Send + Sync>;

/// Lifecycle control for the process or fake server backing an [`LspConnectionIo`].
pub trait LspChildControl: Send + Sync {
    /// Signals immediate non-blocking termination (called from `Drop` and panic guards).
    fn signal_kill_nonblocking(&self);
    /// Waits briefly for clean exit and force-terminates if still running.
    fn cleanup(&self);
}

/// Transport-provided bidirectional byte streams and lifecycle hook.
pub struct LspConnectionIo {
    /// Outgoing byte stream to the language server's stdin.
    pub writer: Box<dyn Write + Send>,
    /// Incoming byte stream from the language server's stdout.
    pub reader: Box<dyn Read + Send>,
    /// Optional stderr stream forwarded as log events.
    pub stderr: Option<Box<dyn Read + Send>>,
    /// Lifecycle handle used to signal and reap the server process.
    pub child_control: Arc<dyn LspChildControl>,
}

impl fmt::Debug for LspConnectionIo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LspConnectionIo")
            .field("has_stderr", &self.stderr.is_some())
            .finish_non_exhaustive()
    }
}

/// Seam supplying byte streams for an LSP session (child process in prod, in-memory pipe in tests).
pub trait LspTransport: Send + 'static {
    /// Connects to a language server for `language`, consuming the transport.
    ///
    /// # Errors
    ///
    /// Returns a human-readable message when the underlying server cannot be started.
    fn connect(self, language: Language) -> Result<LspConnectionIo, String>;
}

struct NoopChildControl;

impl LspChildControl for NoopChildControl {
    fn signal_kill_nonblocking(&self) {}
    fn cleanup(&self) {}
}

#[cfg(unix)]
fn isolate_process_group(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    let setup = || {
        // SAFETY: `setpgid(0, 0)` has no memory-safety preconditions and is
        // async-signal-safe per POSIX.
        if unsafe { libc::setpgid(0, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    };
    // SAFETY: `setup` only invokes `libc::setpgid(0, 0)` and
    // `io::Error::last_os_error()` (reads errno without allocating or locking),
    // both async-signal-safe between `fork` and `exec`.
    unsafe {
        cmd.pre_exec(setup);
    }
}

struct SpawnedIsolatedChild {
    stdin: Option<std::process::ChildStdin>,
    stdout: Option<std::process::ChildStdout>,
    stderr: Option<std::process::ChildStderr>,
    control: ProcessChildControl,
}

struct ProcessChildControl {
    // Holds the unreaped child process so only one caller can signal or take it
    // for reaping, preventing a recycled PGID from being signaled.
    // INVARIANT: on Unix, `child` was spawned via `spawn_isolated` so it leads
    // its own process group (`pgid == child.id()`).
    child: Mutex<Option<Child>>,
}

impl ProcessChildControl {
    fn spawn_isolated(cmd: &mut Command) -> io::Result<SpawnedIsolatedChild> {
        #[cfg(unix)]
        isolate_process_group(cmd);
        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        Ok(SpawnedIsolatedChild {
            stdin,
            stdout,
            stderr,
            control: Self {
                child: Mutex::new(Some(child)),
            },
        })
    }
}

impl LspChildControl for ProcessChildControl {
    fn signal_kill_nonblocking(&self) {
        if let Ok(mut guard) = self.child.lock()
            && let Some(child) = guard.as_mut()
        {
            send_sigkill_only(child);
        }
    }

    fn cleanup(&self) {
        let deadline = Instant::now().checked_add(CHILD_CLEANUP_TIMEOUT);
        loop {
            let child_to_kill = {
                // Recover poisoned lock so child reaping always completes during teardown.
                let mut guard = self
                    .child
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(child) = guard.as_mut() else {
                    return;
                };
                match child.try_wait() {
                    Ok(Some(_)) => {
                        *guard = None;
                        return;
                    }
                    Ok(None) if deadline.is_some_and(|d| Instant::now() < d) => None,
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
}

/// Production [`LspTransport`] spawning the language server executable in its own process group.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessTransport;

impl LspTransport for ProcessTransport {
    fn connect(self, language: Language) -> Result<LspConnectionIo, String> {
        let Some(server_command) = language.server_command() else {
            return Err(format!(
                "no LSP server configured for {}",
                language.display_label()
            ));
        };
        let mut cmd = Command::new(server_command);
        cmd.args(language.server_args())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let spawned =
            ProcessChildControl::spawn_isolated(&mut cmd).map_err(|err| err.to_string())?;
        let stdin = spawned
            .stdin
            .expect("BUG: stdin configured as Stdio::piped()");
        let stdout = spawned
            .stdout
            .expect("BUG: stdout configured as Stdio::piped()");
        let stderr = spawned.stderr.map(|s| Box::new(s) as Box<dyn Read + Send>);
        Ok(LspConnectionIo {
            writer: Box::new(stdin),
            reader: Box::new(stdout),
            stderr,
            child_control: Arc::new(spawned.control),
        })
    }
}

#[cfg(test)]
#[derive(Debug, Default)]
struct PipeState {
    buf: VecDeque<u8>,
    closed: bool,
}

/// Write half of an in-memory blocking byte pipe.
#[cfg(test)]
#[derive(Clone, Debug)]
pub struct PipeWriter {
    state: Arc<(Mutex<PipeState>, Condvar)>,
}

/// Read half of an in-memory blocking byte pipe.
#[cfg(test)]
#[derive(Debug)]
pub struct PipeReader {
    state: Arc<(Mutex<PipeState>, Condvar)>,
}

#[cfg(test)]
impl Write for PipeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let (lock, cvar) = &*self.state;
        let mut state = lock.lock().expect("pipe lock poisoned");
        if state.closed {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"));
        }
        state.buf.extend(buf);
        drop(state);
        cvar.notify_all();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
impl Drop for PipeWriter {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        if let Ok(mut state) = lock.lock() {
            state.closed = true;
            cvar.notify_all();
        }
    }
}

#[cfg(test)]
impl Read for PipeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let (lock, cvar) = &*self.state;
        let mut state = lock.lock().expect("pipe lock poisoned");
        while state.buf.is_empty() && !state.closed {
            state = cvar.wait(state).expect("pipe lock poisoned");
        }
        if state.buf.is_empty() {
            return Ok(0);
        }
        let n = buf.len().min(state.buf.len());
        for slot in &mut buf[..n] {
            *slot = state.buf.pop_front().expect("checked non-empty");
        }
        drop(state);
        Ok(n)
    }
}

#[cfg(test)]
impl Drop for PipeReader {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        if let Ok(mut state) = lock.lock() {
            state.closed = true;
            cvar.notify_all();
        }
    }
}

/// Creates a connected in-memory blocking `(writer, reader)` pipe pair.
#[cfg(test)]
#[must_use]
pub fn in_memory_pipe() -> (PipeWriter, PipeReader) {
    let state = Arc::new((Mutex::new(PipeState::default()), Condvar::new()));
    (
        PipeWriter {
            state: Arc::clone(&state),
        },
        PipeReader { state },
    )
}

/// In-memory [`LspTransport`] adapter for deterministic end-to-end LSP tests.
#[cfg(test)]
#[derive(Debug)]
pub struct InMemoryTransport {
    io: LspConnectionIo,
}

#[cfg(test)]
impl InMemoryTransport {
    /// Wraps the client-facing halves of two [`in_memory_pipe`] pairs.
    #[must_use]
    pub fn new(writer: PipeWriter, reader: PipeReader) -> Self {
        Self {
            io: LspConnectionIo {
                writer: Box::new(writer),
                reader: Box::new(reader),
                stderr: None,
                child_control: Arc::new(NoopChildControl),
            },
        }
    }
}

#[cfg(test)]
impl LspTransport for InMemoryTransport {
    fn connect(self, _language: Language) -> Result<LspConnectionIo, String> {
        Ok(self.io)
    }
}

struct LspLifecycle {
    session_id: u64,
    shutdown_requested: AtomicBool,
    to_lsp_tx: Mutex<Option<Sender<ToLspMessage>>>,
    child_control: Mutex<Arc<dyn LspChildControl>>,
    finished: (Mutex<bool>, Condvar),
}

impl LspLifecycle {
    fn with_session(session_id: u64) -> Self {
        Self {
            session_id,
            shutdown_requested: AtomicBool::new(false),
            to_lsp_tx: Mutex::new(None),
            child_control: Mutex::new(Arc::new(NoopChildControl)),
            finished: (Mutex::new(false), Condvar::new()),
        }
    }

    fn set_child_control(&self, control: Arc<dyn LspChildControl>) {
        *self
            .child_control
            .lock()
            .expect("LSP child control lock poisoned") = control;
    }

    fn signal_kill_nonblocking(&self) {
        if let Ok(guard) = self.child_control.lock() {
            guard.signal_kill_nonblocking();
        }
    }

    fn cleanup_child(&self) {
        // Recover poisoned lock so child cleanup always runs during teardown.
        let control = self
            .child_control
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        control.cleanup();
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
}

fn send_sigkill_only(child: &mut Child) {
    #[cfg(unix)]
    {
        if let Ok(pgid) = libc::pid_t::try_from(child.id())
            && pgid > 0
        {
            // SAFETY: `child` has not been reaped yet and was placed in its own
            // process group via `ProcessChildControl::spawn_isolated` (`setpgid(0, 0)`).
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
    }
    // INTENTIONAL: best-effort kill; process may have already exited.
    let _ = child.kill();
}

fn force_kill_child(child: &mut Child) {
    send_sigkill_only(child);
    // INTENTIONAL: best-effort reap during force termination; exit status is irrelevant.
    let _ = child.wait();
}

/// Owns the background threads and lifecycle of one LSP session.
#[must_use = "dropping LspHandle immediately force-kills the LSP server"]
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
    /// Creates an already-finished handle without spawning any threads (for tests).
    pub fn noop(session_id: u64) -> Self {
        let lifecycle = Arc::new(LspLifecycle::with_session(session_id));
        lifecycle.mark_finished();
        Self {
            lifecycle,
            join_handle: None,
            shut_down: true,
        }
    }

    /// Gracefully shuts down the LSP server (`shutdown` request -> `exit` notification),
    /// consuming this handle and ensuring the child process and background threads are cleaned up.
    ///
    /// Callers wanting a graceful LSP handshake should invoke this instead of dropping
    /// the handle; [`Drop`] performs immediate non-blocking force termination if the
    /// handle is dropped without calling `shutdown`.
    pub fn shutdown(mut self) {
        if self.shut_down {
            return;
        }
        self.shut_down = true;
        self.lifecycle
            .shutdown_requested
            .store(true, Ordering::Relaxed);

        let sent_shutdown = {
            // Recover poisoned lock so shutdown never panics during teardown.
            let guard = self
                .lifecycle
                .to_lsp_tx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .as_ref()
                .is_some_and(|tx| tx.send(ToLspMessage::Shutdown).is_ok())
        };

        let mut finished = if sent_shutdown {
            let (lock, cvar) = &self.lifecycle.finished;
            *cvar
                .wait_timeout_while(
                    lock.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                    HANDLE_SHUTDOWN_TIMEOUT,
                    |done| !*done,
                )
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0
        } else {
            false
        };

        if !finished {
            self.lifecycle.signal_kill_nonblocking();
            self.lifecycle.cleanup_child();
            let (lock, cvar) = &self.lifecycle.finished;
            finished = *cvar
                .wait_timeout_while(
                    lock.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                    POST_KILL_WAIT_TIMEOUT,
                    |done| !*done,
                )
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }

        if let Some(handle) = self.join_handle.take()
            && finished
        {
            // INTENTIONAL: background thread panics are reported via SetupFailed; do not propagate on shutdown.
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
            .store(true, Ordering::Relaxed);
        self.lifecycle.signal_kill_nonblocking();
    }
}

#[must_use = "dropping FinishGuard immediately marks the LSP session finished"]
struct FinishGuard(Arc<LspLifecycle>);

impl Drop for FinishGuard {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.signal_kill_nonblocking();
        }
        self.0.mark_finished_best_effort();
    }
}

/// Starts an LSP session backed by a spawned language server process.
pub fn start_lsp_for_session(
    session_id: u64,
    language: Language,
    root_uri: Option<Uri>,
    project_name: impl Into<String>,
    event_sink: impl Fn(LspEvent) + Send + Sync + 'static,
) -> LspHandle {
    start_lsp_with_transport(
        session_id,
        language,
        root_uri,
        project_name,
        ProcessTransport,
        event_sink,
    )
}

/// Starts an LSP session using a custom [`LspTransport`] adapter.
pub fn start_lsp_with_transport(
    session_id: u64,
    language: Language,
    root_uri: Option<Uri>,
    project_name: impl Into<String>,
    transport: impl LspTransport,
    event_sink: impl Fn(LspEvent) + Send + Sync + 'static,
) -> LspHandle {
    let project_name = project_name.into();
    let sink: LspEventSink = Arc::new(event_sink);
    let lifecycle = Arc::new(LspLifecycle::with_session(session_id));
    let thread_lifecycle = Arc::clone(&lifecycle);
    let thread_sink = Arc::clone(&sink);
    let spawn_result = thread::Builder::new()
        .name("tuixt-lsp-setup".to_string())
        .spawn(move || {
            lsp_setup(
                language,
                root_uri,
                project_name,
                transport,
                thread_sink,
                thread_lifecycle,
            );
        });
    let join_handle = match spawn_result {
        Ok(handle) => Some(handle),
        Err(err) => {
            sink(LspEvent::SetupFailed {
                session_id,
                message: format!("failed to spawn LSP setup thread: {err}"),
            });
            lifecycle.mark_finished();
            None
        }
    };
    LspHandle {
        lifecycle,
        join_handle,
        shut_down: false,
    }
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
                    snippet_support: Some(true),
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
                        "insertText".to_string(),
                        "insertTextFormat".to_string(),
                        "insertTextMode".to_string(),
                        "textEdit".to_string(),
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
fn build_initialize_params(
    language: Language,
    root_uri: Option<Uri>,
    project_name: String,
) -> InitializeParams {
    let workspace_folders = root_uri.clone().map(|uri| {
        WorkspaceFolders::WorkspaceFolderList(vec![WorkspaceFolder {
            uri,
            name: project_name,
        }])
    });
    let initialization_options = match language {
        Language::Rust => Some(serde_json::json!({
            "completion": {
                "callable": {
                    "snippets": "add_parentheses"
                }
            }
        })),
        Language::C
        | Language::Cpp
        | Language::Go
        | Language::TypeScript
        | Language::Tsx
        | Language::JavaScript
        | Language::Jsx
        | Language::Html
        | Language::Css
        | Language::Dotenv => None,
    };
    InitializeParams {
        process_id: i32::try_from(std::process::id()).ok(),
        root_uri,
        initialization_options,
        workspace_folders_initialize_params: WorkspaceFoldersInitializeParams { workspace_folders },
        capabilities: build_client_capabilities(),
        ..Default::default()
    }
}

fn build_post_initialize_configuration(language: Language) -> Option<serde_json::Value> {
    match language {
        Language::TypeScript | Language::Tsx | Language::JavaScript | Language::Jsx => {
            Some(serde_json::json!({
                "completions": {
                    "completeFunctionCalls": true
                }
            }))
        }
        Language::Rust
        | Language::C
        | Language::Cpp
        | Language::Go
        | Language::Html
        | Language::Css
        | Language::Dotenv => None,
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

    fn filter_line(&mut self, line: &str) -> Option<(String, MessageType)> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let (raw, severity) = match self.language {
            Language::C | Language::Cpp => self.filter_clangd_line(trimmed)?,
            Language::Rust
            | Language::Go
            | Language::TypeScript
            | Language::Tsx
            | Language::JavaScript
            | Language::Jsx
            | Language::Html
            | Language::Css
            | Language::Dotenv => Self::filter_generic_line(trimmed)?,
        };
        let message = truncate_chars(raw, MAX_STDERR_LINE_CHARS);
        (!message.is_empty()).then_some((message, severity))
    }

    fn filter_clangd_line<'a>(&mut self, line: &'a str) -> Option<(&'a str, MessageType)> {
        let (level, body) = parse_clangd_log_prefix(line)?;
        if body.is_empty() || is_protocol_trace(body) {
            return None;
        }
        match level {
            'E' => Some((body, MessageType::Error)),
            'W' => Some((body, MessageType::Warning)),
            'I' if body.starts_with("Failed to find compilation database for ") => {
                if self.reported_missing_compile_db {
                    return None;
                }
                self.reported_missing_compile_db = true;
                Some((
                    "No compilation database found; using fallback flags",
                    MessageType::Warning,
                ))
            }
            _ => None,
        }
    }

    fn filter_generic_line(line: &str) -> Option<(&str, MessageType)> {
        if is_protocol_trace(line) || line.starts_with("Content-Length:") {
            return None;
        }
        if line.starts_with("[ERROR")
            || line.starts_with("ERROR ")
            || line.starts_with("error:")
            || line.starts_with("panic:")
            || line.starts_with("fatal error:")
            || line.contains("panicked at ")
        {
            return Some((line, MessageType::Error));
        }
        if line.starts_with("[WARN") || line.starts_with("WARN ") || line.starts_with("warning:") {
            return Some((line, MessageType::Warning));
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

fn read_stderr_logs<R: Read>(stderr: R, language: Language, session_id: u64, sink: &LspEventSink) {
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
                    sink(LspEvent::Log {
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
    stderr: Box<dyn Read + Send>,
    language: Language,
    session_id: u64,
    sink: LspEventSink,
) -> Option<JoinHandle<()>> {
    thread::Builder::new()
        .name("tuixt-lsp-stderr".to_string())
        .spawn(move || {
            read_stderr_logs(stderr, language, session_id, &sink);
        })
        .ok()
}

struct UninitializedLspWire<W: Write, R> {
    writer: BufWriter<W>,
    reader: BufReader<R>,
}

struct InitializedLspWire<W: Write, R> {
    writer: BufWriter<W>,
    reader: BufReader<R>,
    init_result: InitializeResult,
}

impl<W: Write, R: Read> UninitializedLspWire<W, R> {
    fn new(writer: BufWriter<W>, reader: BufReader<R>) -> Self {
        Self { writer, reader }
    }

    fn initialize(
        mut self,
        language: Language,
        root_uri: Option<Uri>,
        project_name: String,
        sink: &LspEventSink,
        lifecycle: &LspLifecycle,
    ) -> Option<InitializedLspWire<W, R>> {
        if lifecycle.shutdown_requested.load(Ordering::Relaxed) {
            return None;
        }

        let initialize_params = build_initialize_params(language, root_uri, project_name);
        let Ok(initialize_params) = serde_json::to_value(initialize_params) else {
            sink(LspEvent::SetupFailed {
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
        if let Err(err) = write_and_flush(&mut self.writer, &Message::Request(req)) {
            sink(LspEvent::SetupFailed {
                session_id: lifecycle.session_id,
                message: err.to_string(),
            });
            return None;
        }

        let mut init_result = None;
        let mut setup_failed_sent = false;
        let mut read_error = None;
        loop {
            match Message::read(&mut self.reader) {
                Ok(Some(msg)) => {
                    if lifecycle.shutdown_requested.load(Ordering::Relaxed) {
                        break;
                    }
                    match msg {
                        Message::Request(request) => {
                            Self::handle_handshake_request(
                                lifecycle.session_id,
                                request,
                                sink,
                                &mut self.writer,
                            );
                        }
                        Message::Response(response) => {
                            if lifecycle.shutdown_requested.load(Ordering::Relaxed) {
                                break;
                            }
                            if response.id != RequestId::from(0) {
                                continue;
                            }
                            let Some(parsed) =
                                parse_initialize_response(lifecycle.session_id, response, sink)
                            else {
                                setup_failed_sent = true;
                                break;
                            };
                            let Ok(initialized_params) =
                                serde_json::to_value(InitializedParams::default())
                            else {
                                sink(LspEvent::SetupFailed {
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
                            if let Err(err) = write_and_flush(
                                &mut self.writer,
                                &Message::Notification(notification),
                            ) {
                                sink(LspEvent::SetupFailed {
                                    session_id: lifecycle.session_id,
                                    message: err.to_string(),
                                });
                                setup_failed_sent = true;
                                break;
                            }
                            if let Some(settings) = build_post_initialize_configuration(language) {
                                let config_notification = Notification {
                                    method: "workspace/didChangeConfiguration".to_string(),
                                    params: serde_json::json!({ "settings": settings }),
                                };
                                if let Err(err) = write_and_flush(
                                    &mut self.writer,
                                    &Message::Notification(config_notification),
                                ) {
                                    sink(LspEvent::SetupFailed {
                                        session_id: lifecycle.session_id,
                                        message: err.to_string(),
                                    });
                                    setup_failed_sent = true;
                                    break;
                                }
                            }
                            init_result = Some(parsed);
                            break;
                        }
                        Message::Notification(notification) => {
                            handle_notification(lifecycle.session_id, sink, notification);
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
            if !setup_failed_sent && !lifecycle.shutdown_requested.load(Ordering::Relaxed) {
                let message = match read_error {
                    Some(err) => format!("LSP initialization failed: {err}"),
                    None => "LSP server exited during initialization".to_string(),
                };
                sink(LspEvent::SetupFailed {
                    session_id: lifecycle.session_id,
                    message,
                });
            }
            // INTENTIONAL: best-effort exit notification when initialization fails.
            let _ = send_exit_notification(&mut self.writer);
            return None;
        };

        if lifecycle.shutdown_requested.load(Ordering::Relaxed) {
            // INTENTIONAL: best-effort exit notification when shutdown races initialization.
            let _ = send_exit_notification(&mut self.writer);
            return None;
        }

        Some(InitializedLspWire {
            writer: self.writer,
            reader: self.reader,
            init_result,
        })
    }

    fn handle_handshake_request(
        session_id: u64,
        request: Request,
        sink: &LspEventSink,
        writer: &mut BufWriter<W>,
    ) {
        if request.method == "window/showMessageRequest" {
            let resp = if serde_json::from_value::<ShowMessageRequestParams>(request.params).is_ok()
            {
                Response::new_ok(request.id, serde_json::Value::Null)
            } else {
                Response::new_err(
                    request.id,
                    JSONRPC_INVALID_PARAMS,
                    "Invalid params for window/showMessageRequest".to_string(),
                )
            };
            // INTENTIONAL: write failure is detected by the surrounding read loop on EOF/error.
            let _ = write_and_flush(writer, &Message::Response(resp));
        } else {
            handle_request(session_id, request, sink, |resp| {
                // INTENTIONAL: write failure is detected by the surrounding read loop on EOF/error.
                let _ = write_and_flush(writer, &Message::Response(resp));
            });
        }
    }
}

struct LspWireParts<W: Write, R> {
    writer: BufWriter<W>,
    reader: BufReader<R>,
    to_lsp_tx: Sender<ToLspMessage>,
    to_lsp_rx: Receiver<ToLspMessage>,
}

impl<W: Write, R> InitializedLspWire<W, R> {
    fn install_and_split(
        self,
        lifecycle: &LspLifecycle,
        sink: &LspEventSink,
    ) -> Option<LspWireParts<W, R>> {
        let (to_lsp_tx, to_lsp_rx) = mpsc::channel::<ToLspMessage>();
        let mut tx_guard = lifecycle
            .to_lsp_tx
            .lock()
            .expect("LSP lifecycle lock poisoned");
        if lifecycle.shutdown_requested.load(Ordering::Relaxed) {
            return None;
        }
        *tx_guard = Some(to_lsp_tx.clone());
        drop(tx_guard);
        sink(LspEvent::Initialized {
            session_id: lifecycle.session_id,
            sender: to_lsp_tx.clone(),
            server_capabilities: Box::new(self.init_result.capabilities),
            server_info: self.init_result.server_info,
        });
        Some(LspWireParts {
            writer: self.writer,
            reader: self.reader,
            to_lsp_tx,
            to_lsp_rx,
        })
    }
}

fn lsp_setup(
    language: Language,
    root_uri: Option<Uri>,
    project_name: String,
    transport: impl LspTransport,
    sink: LspEventSink,
    lifecycle: Arc<LspLifecycle>,
) {
    let _finish_guard = FinishGuard(Arc::clone(&lifecycle));

    if lifecycle.shutdown_requested.load(Ordering::Relaxed) {
        return;
    }

    let io = match transport.connect(language) {
        Ok(io) => io,
        Err(message) => {
            sink(LspEvent::SetupFailed {
                session_id: lifecycle.session_id,
                message,
            });
            return;
        }
    };
    lifecycle.set_child_control(io.child_control);
    let stderr_handle = io.stderr.and_then(|stderr| {
        spawn_stderr_logger(stderr, language, lifecycle.session_id, Arc::clone(&sink))
    });

    if lifecycle.shutdown_requested.load(Ordering::Relaxed) {
        lifecycle.signal_kill_nonblocking();
        lifecycle.cleanup_child();
        if let Some(handle) = stderr_handle {
            // INTENTIONAL: ignore stderr logger thread panic during shutdown.
            let _ = handle.join();
        }
        return;
    }

    let wire = UninitializedLspWire::new(BufWriter::new(io.writer), BufReader::new(io.reader));
    let Some(initialized) = wire.initialize(language, root_uri, project_name, &sink, &lifecycle)
    else {
        lifecycle.cleanup_child();
        if let Some(handle) = stderr_handle {
            // INTENTIONAL: ignore stderr logger thread panic during failed setup.
            let _ = handle.join();
        }
        return;
    };

    let Some(parts) = initialized.install_and_split(&lifecycle, &sink) else {
        lifecycle.cleanup_child();
        if let Some(handle) = stderr_handle {
            // INTENTIONAL: ignore stderr logger thread panic during shutdown.
            let _ = handle.join();
        }
        return;
    };

    let state = LspThreadState::new(Arc::clone(&lifecycle));
    let writer_state = state.clone();
    let writer_spawn = thread::Builder::new()
        .name("tuixt-lsp-writer".to_string())
        .spawn(move || {
            writer_loop(parts.writer, parts.to_lsp_rx, &writer_state);
        });
    let writer_handle = match writer_spawn {
        Ok(handle) => handle,
        Err(err) => {
            sink(LspEvent::SetupFailed {
                session_id: lifecycle.session_id,
                message: format!("failed to spawn LSP writer thread: {err}"),
            });
            lifecycle.cleanup_child();
            if let Some(handle) = stderr_handle {
                let _ = handle.join();
            }
            return;
        }
    };

    let reader_state = state;
    let join_sink = Arc::clone(&sink);
    let reader_spawn = thread::Builder::new()
        .name("tuixt-lsp-reader".to_string())
        .spawn(move || {
            reader_loop(parts.reader, &parts.to_lsp_tx, &sink, &reader_state);
        });
    let reader_handle = match reader_spawn {
        Ok(handle) => handle,
        Err(err) => {
            join_sink(LspEvent::SetupFailed {
                session_id: lifecycle.session_id,
                message: format!("failed to spawn LSP reader thread: {err}"),
            });
            lifecycle.signal_kill_nonblocking();
            lifecycle.cleanup_child();
            let _ = writer_handle.join();
            if let Some(handle) = stderr_handle {
                let _ = handle.join();
            }
            return;
        }
    };

    if writer_handle.join().is_err() {
        join_sink(LspEvent::SetupFailed {
            session_id: lifecycle.session_id,
            message: "LSP writer thread panicked".to_string(),
        });
    }
    lifecycle.cleanup_child();
    if reader_handle.join().is_err() {
        join_sink(LspEvent::SetupFailed {
            session_id: lifecycle.session_id,
            message: "LSP reader thread panicked".to_string(),
        });
    }
    if let Some(handle) = stderr_handle {
        // INTENTIONAL: ignore stderr logger thread panic after child is already reaped.
        let _ = handle.join();
    }
}

struct LspThreadStateInner {
    pending_shutdown_id: Mutex<Option<RequestId>>,
    shutdown_ack: (Mutex<bool>, Condvar),
    pending_requests: Mutex<BTreeMap<RequestId, (LspRequestKind, u64)>>,
    reader_exited: AtomicBool,
}

#[derive(Clone)]
struct LspThreadState {
    lifecycle: Arc<LspLifecycle>,
    inner: Arc<LspThreadStateInner>,
}

impl LspThreadState {
    fn new(lifecycle: Arc<LspLifecycle>) -> Self {
        Self {
            lifecycle,
            inner: Arc::new(LspThreadStateInner {
                pending_shutdown_id: Mutex::new(None),
                shutdown_ack: (Mutex::new(false), Condvar::new()),
                pending_requests: Mutex::new(BTreeMap::new()),
                reader_exited: AtomicBool::new(false),
            }),
        }
    }
}

fn writer_loop<W: Write>(
    mut writer: BufWriter<W>,
    to_lsp_rx: Receiver<ToLspMessage>,
    state: &LspThreadState,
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
                if kind.cancels_previous()
                    && cancel_pending_requests(&state.inner.pending_requests, &mut writer, kind)
                        .is_err()
                {
                    break;
                }
                let req_id: RequestId = next_request_id.into();
                next_request_id = next_request_id.wrapping_add(1);
                if next_request_id <= 0 {
                    next_request_id = 1;
                }
                state
                    .inner
                    .pending_requests
                    .lock()
                    .expect("LSP pending_requests lock poisoned")
                    .insert(req_id.clone(), (kind, token));
                let req = Request {
                    id: req_id.clone(),
                    method,
                    params,
                };
                if write_and_flush(&mut writer, &Message::Request(req)).is_err() {
                    state
                        .inner
                        .pending_requests
                        .lock()
                        .expect("LSP pending_requests lock poisoned")
                        .remove(&req_id);
                    break;
                }
            }
            ToLspMessage::Cancel(kind) => {
                if cancel_pending_requests(&state.inner.pending_requests, &mut writer, kind)
                    .is_err()
                {
                    break;
                }
            }
            ToLspMessage::Response(resp) => {
                if write_and_flush(&mut writer, &Message::Response(resp)).is_err() {
                    break;
                }
            }
            ToLspMessage::Notification(notif) => {
                if write_and_flush(&mut writer, &Message::Notification(notif)).is_err() {
                    break;
                }
            }
            ToLspMessage::Shutdown => {
                if state.inner.reader_exited.load(Ordering::Relaxed) {
                    shutdown_sent = true;
                    break;
                }
                let shutdown_id: RequestId = next_request_id.into();
                *state
                    .inner
                    .pending_shutdown_id
                    .lock()
                    .expect("LSP shutdown lock poisoned") = Some(shutdown_id.clone());

                let shutdown_req = Request {
                    id: shutdown_id,
                    method: "shutdown".to_string(),
                    params: serde_json::Value::Null,
                };
                if write_and_flush(&mut writer, &Message::Request(shutdown_req)).is_ok() {
                    let (lock, cvar) = &state.inner.shutdown_ack;
                    // INTENTIONAL: proceed to exit notification whether acked or timed out.
                    let _ = cvar.wait_timeout_while(
                        lock.lock().expect("LSP shutdown lock poisoned"),
                        LSP_SHUTDOWN_ACK_TIMEOUT,
                        |acked| !*acked,
                    );
                    if !state.inner.reader_exited.load(Ordering::Relaxed) {
                        // INTENTIONAL: best-effort exit notification during shutdown.
                        let _ = send_exit_notification(&mut writer);
                    }
                }
                shutdown_sent = true;
                break;
            }
        }
    }

    if !shutdown_sent && !state.inner.reader_exited.load(Ordering::Relaxed) {
        // INTENTIONAL: best-effort exit notification when channel closes without explicit shutdown.
        let _ = send_exit_notification(&mut writer);
    }
    drop(writer);
}

fn reader_loop<R: Read>(
    mut reader: BufReader<R>,
    to_lsp_tx: &Sender<ToLspMessage>,
    sink: &LspEventSink,
    state: &LspThreadState,
) {
    let mut read_error = None;
    loop {
        match Message::read(&mut reader) {
            Ok(Some(msg)) => match msg {
                Message::Request(request) => {
                    handle_request(state.lifecycle.session_id, request, sink, |resp| {
                        // INTENTIONAL: writer channel may already be closed during shutdown.
                        let _ = to_lsp_tx.send(ToLspMessage::Response(resp));
                    });
                }
                Message::Response(response) => {
                    let is_shutdown_resp = state
                        .inner
                        .pending_shutdown_id
                        .lock()
                        .expect("LSP shutdown lock poisoned")
                        .as_ref()
                        == Some(&response.id);
                    if is_shutdown_resp {
                        let (lock, cvar) = &state.inner.shutdown_ack;
                        *lock.lock().expect("LSP shutdown lock poisoned") = true;
                        cvar.notify_all();
                    } else if let Some((kind, token)) = state
                        .inner
                        .pending_requests
                        .lock()
                        .expect("LSP pending_requests lock poisoned")
                        .remove(&response.id)
                    {
                        handle_pending_response(kind, response, token, sink);
                    }
                }
                Message::Notification(notification) => {
                    handle_notification(state.lifecycle.session_id, sink, notification);
                }
            },
            Ok(None) => break,
            Err(err) => {
                read_error = Some(err);
                break;
            }
        }
    }

    state.inner.reader_exited.store(true, Ordering::Relaxed);
    {
        let (lock, cvar) = &state.inner.shutdown_ack;
        *lock.lock().expect("LSP shutdown lock poisoned") = true;
        cvar.notify_all();
    }
    *state
        .lifecycle
        .to_lsp_tx
        .lock()
        .expect("LSP lifecycle lock poisoned") = None;
    if !state.lifecycle.shutdown_requested.load(Ordering::Relaxed) {
        let message = match read_error {
            Some(err) => format!("LSP connection lost: {err}"),
            None => "LSP server exited unexpectedly".to_string(),
        };
        sink(LspEvent::SetupFailed {
            session_id: state.lifecycle.session_id,
            message,
        });
    }
    // INTENTIONAL: writer thread may have already exited.
    let _ = to_lsp_tx.send(ToLspMessage::Shutdown);
}

fn cancel_pending_requests<W: Write>(
    pending_requests: &Mutex<BTreeMap<RequestId, (LspRequestKind, u64)>>,
    writer: &mut BufWriter<W>,
    kind: LspRequestKind,
) -> io::Result<()> {
    let stale_ids: Vec<RequestId> = pending_requests
        .lock()
        .expect("LSP pending_requests lock poisoned")
        .extract_if(.., |_, (k, _)| *k == kind)
        .map(|(id, _)| id)
        .collect();
    for old_id in stale_ids {
        let cancel = Notification {
            method: "$/cancelRequest".to_string(),
            params: serde_json::json!({ "id": old_id }),
        };
        write_and_flush(writer, &Message::Notification(cancel))?;
    }
    Ok(())
}

fn write_and_flush<W: Write>(writer: &mut BufWriter<W>, msg: &Message) -> io::Result<()> {
    msg.write(writer)?;
    writer.flush()
}

fn send_exit_notification<W: Write>(writer: &mut BufWriter<W>) -> io::Result<()> {
    let exit_notif = Notification {
        method: "exit".to_string(),
        params: serde_json::Value::Null,
    };
    write_and_flush(writer, &Message::Notification(exit_notif))
}

fn handle_request(
    session_id: u64,
    request: Request,
    sink: &LspEventSink,
    send_response: impl FnOnce(Response),
) {
    if request.method == "window/showMessageRequest" {
        match serde_json::from_value::<ShowMessageRequestParams>(request.params) {
            Ok(p) => {
                sink(LspEvent::ShowMessageRequest {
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
    sink: &LspEventSink,
) {
    let val = match response.response_result {
        Ok(val) => val,
        Err(err) if err.code == LSP_REQUEST_CANCELLED => {
            sink(LspEvent::RequestCancelled { token, kind });
            return;
        }
        Err(err) => {
            sink(LspEvent::RequestFailed {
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
                sink(LspEvent::Completions {
                    token,
                    items: Vec::new(),
                    is_incomplete: false,
                });
                return;
            }
            match serde_json::from_value::<CompletionResponse>(val) {
                Ok(CompletionResponse::CompletionItemList(items)) => {
                    sink(LspEvent::Completions {
                        token,
                        items,
                        is_incomplete: false,
                    });
                }
                Ok(CompletionResponse::CompletionList(list)) => {
                    sink(LspEvent::Completions {
                        token,
                        items: list.items,
                        is_incomplete: list.is_incomplete,
                    });
                }
                Err(err) => {
                    sink(LspEvent::RequestFailed {
                        token,
                        kind,
                        message: format!("Failed to parse completions: {err}"),
                    });
                }
            }
        }
        LspRequestKind::CompletionResolve => {
            if val.is_null() {
                sink(LspEvent::RequestCancelled { token, kind });
                return;
            }
            match serde_json::from_value::<CompletionItem>(val) {
                Ok(item) => {
                    sink(LspEvent::CompletionItemResolved {
                        token,
                        item: Box::new(item),
                    });
                }
                Err(err) => {
                    sink(LspEvent::RequestFailed {
                        token,
                        kind,
                        message: format!("Failed to parse resolved completion: {err}"),
                    });
                }
            }
        }
        LspRequestKind::CodeAction => {
            if val.is_null() {
                sink(LspEvent::CodeActions {
                    token,
                    actions: Vec::new(),
                });
                return;
            }
            match serde_json::from_value::<Vec<CodeActionResponse>>(val) {
                Ok(actions) => sink(LspEvent::CodeActions { token, actions }),
                Err(err) => {
                    sink(LspEvent::RequestFailed {
                        token,
                        kind,
                        message: format!("Failed to parse code actions: {err}"),
                    });
                }
            }
        }
        LspRequestKind::CodeActionResolve => {
            if val.is_null() {
                sink(LspEvent::RequestCancelled { token, kind });
                return;
            }
            match serde_json::from_value::<CodeAction>(val) {
                Ok(action) => {
                    sink(LspEvent::CodeActionResolved {
                        token,
                        action: Box::new(action),
                    });
                }
                Err(err) => {
                    sink(LspEvent::RequestFailed {
                        token,
                        kind,
                        message: format!("Failed to parse resolved code action: {err}"),
                    });
                }
            }
        }
        LspRequestKind::Formatting => {
            if val.is_null() {
                sink(LspEvent::FormattingEdits {
                    token,
                    edits: Vec::new(),
                });
                return;
            }
            match serde_json::from_value::<Vec<TextEdit>>(val) {
                Ok(edits) => sink(LspEvent::FormattingEdits { token, edits }),
                Err(err) => {
                    sink(LspEvent::RequestFailed {
                        token,
                        kind,
                        message: format!("Failed to parse formatting edits: {err}"),
                    });
                }
            }
        }
        LspRequestKind::ExecuteCommand => {
            sink(LspEvent::RequestCancelled { token, kind });
        }
        LspRequestKind::Definition => {
            if val.is_null() {
                sink(LspEvent::Definition {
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
                    sink(LspEvent::Definition { token, locations });
                }
                Err(err) => {
                    sink(LspEvent::RequestFailed {
                        token,
                        kind,
                        message: format!("Failed to parse definition: {err}"),
                    });
                }
            }
        }
        LspRequestKind::Hover => {
            if val.is_null() {
                sink(LspEvent::Hover { token, hover: None });
                return;
            }
            match serde_json::from_value::<Hover>(val) {
                Ok(hover) => {
                    sink(LspEvent::Hover {
                        token,
                        hover: Some(hover),
                    });
                }
                Err(err) => {
                    sink(LspEvent::RequestFailed {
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
    sink: &LspEventSink,
) -> Option<InitializeResult> {
    match response.response_result {
        Ok(response_result) => match serde_json::from_value::<InitializeResult>(response_result) {
            Ok(init_result) => Some(init_result),
            Err(err) => {
                sink(LspEvent::SetupFailed {
                    session_id,
                    message: format!("Failed to parse initialize result: {err}"),
                });
                None
            }
        },
        Err(err) => {
            sink(LspEvent::SetupFailed {
                session_id,
                message: err.message,
            });
            None
        }
    }
}

fn handle_notification(session_id: u64, sink: &LspEventSink, notification: Notification) {
    match notification.method.as_str() {
        "window/showMessage" => {
            match serde_json::from_value::<ShowMessageParams>(notification.params) {
                Ok(params) => {
                    sink(LspEvent::Log {
                        session_id,
                        message: params.message,
                        severity: params.kind,
                    });
                }
                Err(err) => {
                    sink(LspEvent::Log {
                        session_id,
                        message: format!("Failed to parse window/showMessage: {err}"),
                        severity: MessageType::Warning,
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
                    sink(LspEvent::Progress {
                        session_id,
                        token: progress.token,
                        kind,
                    });
                }
            }
            Err(err) => {
                sink(LspEvent::Log {
                    session_id,
                    message: format!("Failed to parse $/progress: {err}"),
                    severity: MessageType::Warning,
                });
            }
        },
        "textDocument/publishDiagnostics" => {
            match serde_json::from_value::<PublishDiagnosticsParams>(notification.params) {
                Ok(params) => {
                    sink(LspEvent::Diagnostics {
                        session_id,
                        uri: params.uri,
                        version: params.version,
                        diagnostics: params.diagnostics,
                    });
                }
                Err(err) => {
                    sink(LspEvent::Log {
                        session_id,
                        message: format!("Failed to parse textDocument/publishDiagnostics: {err}"),
                        severity: MessageType::Warning,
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

/// Converts a filesystem path into a canonical `file://` [`Uri`].
#[must_use]
pub fn path_to_uri(path: &Path) -> Option<Uri> {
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
