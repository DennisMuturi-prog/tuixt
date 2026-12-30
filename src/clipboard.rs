//! System clipboard abstraction for yank and paste operations.

#[cfg(test)]
use std::{cell::RefCell, rc::Rc};
use std::{
    env,
    io::{self, IsTerminal, Write},
    process::{Command, Stdio},
};

/// System clipboard seam used by the editor for yank and paste operations.
pub trait Clipboard {
    /// Writes `text` to the system clipboard.
    ///
    /// # Errors
    ///
    /// Returns an error if no clipboard backend is available or writing fails.
    fn write_text(&self, text: &str) -> io::Result<()>;

    /// Reads the current text from the system clipboard.
    ///
    /// Returns `Ok(None)` when the clipboard is empty or contains non-text
    /// content.
    ///
    /// # Errors
    ///
    /// Returns an error if no readable clipboard backend is available or
    /// reading fails.
    fn read_text(&self) -> io::Result<Option<String>>;
}

/// Production [`Clipboard`] backed by native OS clipboard utilities with an
/// OSC 52 terminal write fallback when no native clipboard command is usable.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClipboard;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CommandSpec {
    program: &'static str,
    args: &'static [&'static str],
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct ClipboardEnv {
    wayland_display: bool,
    x11_display: bool,
    wsl: bool,
    tmux: bool,
    screen: bool,
}

impl ClipboardEnv {
    fn from_process() -> Self {
        let has_var = |name: &str| env::var_os(name).is_some_and(|value| !value.is_empty());
        let tmux = has_var("TMUX");
        let screen = !tmux
            && (has_var("STY")
                || env::var("TERM")
                    .ok()
                    .is_some_and(|term| term.starts_with("screen")));
        Self {
            wayland_display: has_var("WAYLAND_DISPLAY"),
            x11_display: has_var("DISPLAY"),
            wsl: has_var("WSL_DISTRO_NAME") || has_var("WSL_INTEROP"),
            tmux,
            screen,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Osc52Multiplexer {
    Plain,
    Tmux,
    Screen,
}

#[derive(Debug)]
enum CommandReadOutcome {
    Value(Option<String>),
    Unavailable(io::Error),
}

const fn osc52_multiplexer(env: &ClipboardEnv) -> Osc52Multiplexer {
    if env.tmux {
        Osc52Multiplexer::Tmux
    } else if env.screen {
        Osc52Multiplexer::Screen
    } else {
        Osc52Multiplexer::Plain
    }
}

#[cfg(target_os = "macos")]
fn select_write_backends(_env: &ClipboardEnv) -> Vec<CommandSpec> {
    vec![CommandSpec {
        program: "pbcopy",
        args: &[],
    }]
}

#[cfg(target_os = "macos")]
fn select_read_backends(_env: &ClipboardEnv) -> Vec<CommandSpec> {
    vec![CommandSpec {
        program: "pbpaste",
        args: &[],
    }]
}

#[cfg(target_os = "windows")]
fn select_write_backends(_env: &ClipboardEnv) -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            program: "win32yank.exe",
            args: &["-i", "--crlf"],
        },
        CommandSpec {
            program: "clip.exe",
            args: &[],
        },
    ]
}

#[cfg(target_os = "windows")]
fn select_read_backends(_env: &ClipboardEnv) -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            program: "win32yank.exe",
            args: &["-o", "--lf"],
        },
        CommandSpec {
            program: "powershell.exe",
            args: &["-NoProfile", "-Command", "Get-Clipboard -Raw"],
        },
    ]
}

#[cfg(all(unix, not(target_os = "macos")))]
fn select_write_backends(env: &ClipboardEnv) -> Vec<CommandSpec> {
    let mut backends = Vec::with_capacity(5);
    if env.wayland_display {
        backends.push(CommandSpec {
            program: "wl-copy",
            args: &["--type", "text/plain"],
        });
    }
    if env.x11_display {
        backends.push(CommandSpec {
            program: "xsel",
            args: &["-i", "-b"],
        });
        backends.push(CommandSpec {
            program: "xclip",
            args: &["-i", "-selection", "clipboard"],
        });
    }
    if env.wsl {
        backends.push(CommandSpec {
            program: "win32yank.exe",
            args: &["-i", "--crlf"],
        });
        backends.push(CommandSpec {
            program: "clip.exe",
            args: &[],
        });
    }
    backends
}

#[cfg(all(unix, not(target_os = "macos")))]
fn select_read_backends(env: &ClipboardEnv) -> Vec<CommandSpec> {
    let mut backends = Vec::with_capacity(4);
    if env.wayland_display {
        backends.push(CommandSpec {
            program: "wl-paste",
            args: &["--no-newline", "--type", "text"],
        });
    }
    if env.x11_display {
        backends.push(CommandSpec {
            program: "xsel",
            args: &["-o", "-b"],
        });
        backends.push(CommandSpec {
            program: "xclip",
            args: &["-o", "-selection", "clipboard"],
        });
    }
    if env.wsl {
        backends.push(CommandSpec {
            program: "win32yank.exe",
            args: &["-o", "--lf"],
        });
    }
    backends
}

#[cfg(not(any(unix, target_os = "windows")))]
fn select_write_backends(_env: &ClipboardEnv) -> Vec<CommandSpec> {
    Vec::new()
}

#[cfg(not(any(unix, target_os = "windows")))]
fn select_read_backends(_env: &ClipboardEnv) -> Vec<CommandSpec> {
    Vec::new()
}

fn run_write_command(spec: CommandSpec, text: &str) -> io::Result<()> {
    // Keep stdout/stderr attached to null so clipboard daemons that fork to
    // own the Wayland/X11 selection (wl-copy, xsel, xclip) do not keep pipes
    // open and hang the editor.
    let mut child = Command::new(spec.program)
        .args(spec.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;

    let write_res = if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes())
    } else {
        Ok(())
    };

    let status = child.wait()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "{} exited with {status}",
            spec.program
        )));
    }
    write_res
}

fn is_empty_or_non_text_stderr(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("nothing is copied")
        || lower.contains("no suitable type")
        || lower.contains("target string not available")
        || lower.contains("target utf8_string not available")
        || lower.contains("clipboard is empty")
}

fn run_read_command(spec: CommandSpec) -> CommandReadOutcome {
    let output = match Command::new(spec.program)
        .args(spec.args)
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) => output,
        Err(err) => return CommandReadOutcome::Unavailable(err),
    };

    if output.status.success() {
        if output.stdout.is_empty() {
            return CommandReadOutcome::Value(None);
        }
        return match String::from_utf8(output.stdout) {
            Ok(text) => CommandReadOutcome::Value(Some(text)),
            Err(_) => CommandReadOutcome::Value(None),
        };
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    if is_empty_or_non_text_stderr(&stderr) {
        return CommandReadOutcome::Value(None);
    }

    let detail = stderr.trim();
    let msg = if detail.is_empty() {
        format!("{} exited with {}", spec.program, output.status)
    } else {
        format!("{} failed: {detail}", spec.program)
    };
    CommandReadOutcome::Unavailable(io::Error::other(msg))
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);

        out.push(TABLE[usize::from(b0 >> 2)] as char);
        out.push(TABLE[usize::from(((b0 & 0x03) << 4) | (b1 >> 4))] as char);
        if chunk.len() > 1 {
            out.push(TABLE[usize::from(((b1 & 0x0f) << 2) | (b2 >> 6))] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[usize::from(b2 & 0x3f)] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn format_osc52(text: &str, multiplexer: Osc52Multiplexer) -> String {
    let encoded = encode_base64(text.as_bytes());
    match multiplexer {
        Osc52Multiplexer::Plain => format!("\x1b]52;c;{encoded}\x07"),
        Osc52Multiplexer::Tmux => format!("\x1bPtmux;\x1b\x1b]52;c;{encoded}\x07\x1b\\"),
        Osc52Multiplexer::Screen => format!("\x1bP\x1b]52;c;{encoded}\x07\x1b\\"),
    }
}

fn write_osc52(text: &str, multiplexer: Osc52Multiplexer) -> io::Result<()> {
    let mut stdout = io::stdout();
    if !stdout.is_terminal() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no system clipboard backend available",
        ));
    }
    let sequence = format_osc52(text, multiplexer);
    stdout.write_all(sequence.as_bytes())?;
    stdout.flush()
}

impl Clipboard for SystemClipboard {
    fn write_text(&self, text: &str) -> io::Result<()> {
        let env = ClipboardEnv::from_process();
        let mut last_err = None;
        for spec in select_write_backends(&env) {
            match run_write_command(spec, text) {
                Ok(()) => return Ok(()),
                Err(err) => last_err = Some(err),
            }
        }
        match write_osc52(text, osc52_multiplexer(&env)) {
            Ok(()) => Ok(()),
            Err(osc_err) => Err(last_err.unwrap_or(osc_err)),
        }
    }

    fn read_text(&self) -> io::Result<Option<String>> {
        let env = ClipboardEnv::from_process();
        let mut last_err = None;
        for spec in select_read_backends(&env) {
            match run_read_command(spec) {
                CommandReadOutcome::Value(text) => return Ok(text),
                CommandReadOutcome::Unavailable(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "no system clipboard backend available",
            )
        }))
    }
}

#[cfg(test)]
#[derive(Debug, Default)]
struct MemoryClipboardState {
    contents: Option<String>,
    writes: Vec<String>,
    write_error: Option<String>,
    read_error: Option<String>,
}

/// In-memory [`Clipboard`] test double supporting external updates and
/// simulated I/O failures without touching the host system clipboard.
#[cfg(test)]
#[derive(Debug, Clone, Default)]
pub struct MemoryClipboard {
    state: Rc<RefCell<MemoryClipboardState>>,
}

#[cfg(test)]
impl MemoryClipboard {
    /// Creates an empty in-memory clipboard.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the current clipboard contents, if any.
    #[must_use]
    pub fn contents(&self) -> Option<String> {
        self.state.borrow().contents.clone()
    }

    /// Returns every payload written through [`Clipboard::write_text`] in order.
    #[must_use]
    pub fn write_history(&self) -> Vec<String> {
        self.state.borrow().writes.clone()
    }

    /// Simulates an external application copying `text` to the system clipboard.
    pub fn set_contents(&self, text: impl Into<String>) {
        self.state.borrow_mut().contents = Some(text.into());
    }

    /// Clears the simulated clipboard contents.
    pub fn clear(&self) {
        self.state.borrow_mut().contents = None;
    }

    /// Configures [`Clipboard::write_text`] to return an error with `message`.
    pub fn fail_writes(&self, message: impl Into<String>) {
        self.state.borrow_mut().write_error = Some(message.into());
    }

    /// Configures [`Clipboard::read_text`] to return an error with `message`.
    pub fn fail_reads(&self, message: impl Into<String>) {
        self.state.borrow_mut().read_error = Some(message.into());
    }
}

#[cfg(test)]
impl Clipboard for MemoryClipboard {
    fn write_text(&self, text: &str) -> io::Result<()> {
        let mut state = self.state.borrow_mut();
        if let Some(ref message) = state.write_error {
            return Err(io::Error::other(message.clone()));
        }
        let owned = text.to_string();
        state.writes.push(owned.clone());
        state.contents = Some(owned);
        Ok(())
    }

    fn read_text(&self) -> io::Result<Option<String>> {
        let state = self.state.borrow();
        if let Some(ref message) = state.read_error {
            return Err(io::Error::other(message.clone()));
        }
        Ok(state.contents.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_encoding_matches_rfc_4648_vectors() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(encode_base64("🦀\n".as_bytes()), "8J+mgAo=");
    }

    #[test]
    fn osc52_formats_plain_tmux_and_screen_sequences() {
        assert_eq!(
            format_osc52("hi", Osc52Multiplexer::Plain),
            "\x1b]52;c;aGk=\x07"
        );
        assert_eq!(
            format_osc52("hi", Osc52Multiplexer::Tmux),
            "\x1bPtmux;\x1b\x1b]52;c;aGk=\x07\x1b\\"
        );
        assert_eq!(
            format_osc52("hi", Osc52Multiplexer::Screen),
            "\x1bP\x1b]52;c;aGk=\x07\x1b\\"
        );
    }

    #[test]
    fn osc52_multiplexer_prioritizes_tmux_over_screen() {
        assert_eq!(
            osc52_multiplexer(&ClipboardEnv::default()),
            Osc52Multiplexer::Plain
        );
        assert_eq!(
            osc52_multiplexer(&ClipboardEnv {
                tmux: true,
                screen: true,
                ..ClipboardEnv::default()
            }),
            Osc52Multiplexer::Tmux
        );
        assert_eq!(
            osc52_multiplexer(&ClipboardEnv {
                screen: true,
                ..ClipboardEnv::default()
            }),
            Osc52Multiplexer::Screen
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn unix_backend_selection_prefers_wayland_then_x11_then_wsl() {
        let env = ClipboardEnv {
            wayland_display: true,
            x11_display: true,
            wsl: true,
            tmux: false,
            screen: false,
        };
        let write_progs: Vec<&str> = select_write_backends(&env)
            .into_iter()
            .map(|spec| spec.program)
            .collect();
        assert_eq!(
            write_progs,
            vec!["wl-copy", "xsel", "xclip", "win32yank.exe", "clip.exe"]
        );

        let read_progs: Vec<&str> = select_read_backends(&env)
            .into_iter()
            .map(|spec| spec.program)
            .collect();
        assert_eq!(
            read_progs,
            vec!["wl-paste", "xsel", "xclip", "win32yank.exe"]
        );

        let headless = ClipboardEnv::default();
        assert!(select_write_backends(&headless).is_empty());
        assert!(select_read_backends(&headless).is_empty());
    }

    #[test]
    fn stderr_classifier_distinguishes_empty_clipboard_from_connection_errors() {
        assert!(is_empty_or_non_text_stderr("Nothing is copied\n"));
        assert!(is_empty_or_non_text_stderr(
            "No suitable type of content copied\n"
        ));
        assert!(is_empty_or_non_text_stderr(
            "Error: target STRING not available\n"
        ));
        assert!(!is_empty_or_non_text_stderr(
            "Failed to connect to a Wayland server: No such file or directory\n"
        ));
        assert!(!is_empty_or_non_text_stderr("Can't open display: :0\n"));
    }

    #[test]
    fn memory_clipboard_tracks_writes_external_updates_and_errors() {
        let clip = MemoryClipboard::new();
        assert_eq!(clip.read_text().expect("read empty"), None);

        clip.write_text("first").expect("write first");
        assert_eq!(clip.contents().as_deref(), Some("first"));
        assert_eq!(
            clip.read_text().expect("read first").as_deref(),
            Some("first")
        );

        clip.set_contents("external");
        assert_eq!(
            clip.read_text().expect("read external").as_deref(),
            Some("external")
        );
        assert_eq!(clip.write_history(), vec!["first".to_string()]);

        clip.fail_writes("denied");
        let write_err = clip.write_text("blocked").expect_err("write should fail");
        assert!(write_err.to_string().contains("denied"));

        clip.fail_reads("disconnected");
        let read_err = clip.read_text().expect_err("read should fail");
        assert!(read_err.to_string().contains("disconnected"));
    }
}
