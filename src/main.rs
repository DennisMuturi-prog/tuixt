use std::{
    env,
    error::Error,
    fmt, fs,
    io::{self, BufWriter},
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use crossterm::{
    cursor::SetCursorStyle,
    event::{self, DisableBracketedPaste, EnableBracketedPaste, Event},
    execute,
    terminal::size,
};
use ratatui::{Terminal, backend::CrosstermBackend};
use tuixt::{
    app::{App, MIN_TERMINAL_SIZE, UIEvent},
    lsp::{path_to_uri, start_lsp_for_session},
};

#[derive(Debug)]
struct InitFileError {
    path: String,
    source: io::Error,
}

impl fmt::Display for InitFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "failed to open '{}': {}", self.path, self.source)
    }
}

impl Error for InitFileError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.source)
    }
}

#[derive(Debug)]
enum StartupError {
    InitFile(InitFileError),
    TerminalSize(io::Error),
    TerminalTooSmall { width: u16, height: u16 },
    Runtime(Box<dyn Error>),
}

impl fmt::Display for StartupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InitFile(err) => write!(f, "{err}"),
            Self::TerminalSize(err) => write!(f, "could not find window dimensions: {err}"),
            Self::TerminalTooSmall { width, height } => write!(
                f,
                "terminal too small ({width}x{height}); \
                 resize to at least {MIN_TERMINAL_SIZE}x{MIN_TERMINAL_SIZE} and start again"
            ),
            Self::Runtime(err) => write!(f, "{err}"),
        }
    }
}

impl Error for StartupError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InitFile(err) => Some(err),
            Self::TerminalSize(err) => Some(err),
            Self::TerminalTooSmall { .. } => None,
            Self::Runtime(err) => Some(err.as_ref()),
        }
    }
}

impl From<InitFileError> for StartupError {
    fn from(err: InitFileError) -> Self {
        Self::InitFile(err)
    }
}

#[must_use = "dropping TerminalExtrasGuard immediately disables bracketed paste and resets cursor style"]
struct TerminalExtrasGuard;

impl TerminalExtrasGuard {
    fn enter() -> io::Result<Self> {
        execute!(io::stdout(), EnableBracketedPaste)?;
        Ok(Self)
    }
}

impl Drop for TerminalExtrasGuard {
    fn drop(&mut self) {
        // INTENTIONAL: terminal teardown is best-effort during exit or unwinding.
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            SetCursorStyle::DefaultUserShape
        );
    }
}

#[must_use = "dropping InputThreadGuard immediately stops and joins the input thread"]
struct InputThreadGuard {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl InputThreadGuard {
    fn spawn(tx: mpsc::Sender<UIEvent>) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("tuixt-input".to_string())
            .spawn(move || {
                while !thread_stop.load(Ordering::Relaxed) {
                    match event::poll(Duration::from_millis(50)) {
                        Ok(true) => {
                            if thread_stop.load(Ordering::Relaxed) {
                                break;
                            }
                            match event::read() {
                                Ok(io_evt) => {
                                    if !forward_terminal_event(&tx, io_evt) {
                                        break;
                                    }
                                }
                                Err(err) => {
                                    // INTENTIONAL: UI receiver may already be dropped during shutdown.
                                    let _ = tx.send(UIEvent::InputError(err));
                                    break;
                                }
                            }
                        }
                        Ok(false) => {}
                        Err(err) => {
                            // INTENTIONAL: UI receiver may already be dropped during shutdown.
                            let _ = tx.send(UIEvent::InputError(err));
                            break;
                        }
                    }
                }
            })?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for InputThreadGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            // INTENTIONAL: ignore input thread panic on teardown so terminal restores cleanly.
            let _ = handle.join();
        }
    }
}

fn forward_terminal_event(tx: &mpsc::Sender<UIEvent>, evt: Event) -> bool {
    let ui_event = match evt {
        Event::Key(key) => UIEvent::KeyPressEvent(key),
        Event::Paste(pasted_string) => UIEvent::PasteEvent(pasted_string),
        Event::Resize(width, height) => UIEvent::ResizeEvent { width, height },
        _ => return true,
    };
    tx.send(ui_event).is_ok()
}

fn load_initial_file(file_arg: Option<String>) -> Result<(String, String), InitFileError> {
    match file_arg {
        Some(arg1) => match fs::read_to_string(&arg1) {
            Ok(source) => Ok((arg1, source)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok((arg1, String::new())),
            Err(source) => Err(InitFileError { path: arg1, source }),
        },
        None => Ok((String::new(), String::new())),
    }
}

fn run() -> Result<(), StartupError> {
    let file_arg = env::args().nth(1);
    let (file_path, file_contents) = load_initial_file(file_arg)?;
    let received_file = !file_path.is_empty();
    let (initial_window_width, initial_window_height) =
        size().map_err(StartupError::TerminalSize)?;
    if initial_window_height < MIN_TERMINAL_SIZE || initial_window_width < MIN_TERMINAL_SIZE {
        return Err(StartupError::TerminalTooSmall {
            width: initial_window_width,
            height: initial_window_height,
        });
    }

    let (ui_event_tx, ui_event_rx) = mpsc::channel::<UIEvent>();
    let term_ui_event_tx = ui_event_tx.clone();
    let mut app = if received_file {
        App::new(
            &file_contents,
            initial_window_width,
            initial_window_height,
            true,
            file_path,
            ui_event_rx,
        )
    } else {
        App::new_init(initial_window_width, initial_window_height, ui_event_rx)
    };
    let lsp_ui_event_tx = ui_event_tx;
    app.set_lsp_starter(move |language, root_path, session_id| {
        let project_name = root_path
            .and_then(|p| p.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let root_uri = root_path.and_then(path_to_uri);
        let tx = lsp_ui_event_tx.clone();
        start_lsp_for_session(session_id, language, root_uri, project_name, move |ev| {
            // INTENTIONAL: UI receiver may already be dropped during shutdown.
            let _ = tx.send(UIEvent::Lsp(Box::new(ev)));
        })
    });
    ratatui::run(|_default_terminal| -> Result<(), Box<dyn Error>> {
        let _terminal_extras = TerminalExtrasGuard::enter()?;
        let _input_guard = InputThreadGuard::spawn(term_ui_event_tx)?;
        let backend = CrosstermBackend::new(BufWriter::with_capacity(64 * 1024, io::stdout()));
        let mut terminal = Terminal::new(backend)?;
        app.run(&mut terminal)
    })
    .map_err(StartupError::Runtime)?;
    Ok(())
}

fn main() -> ExitCode { 
    if let Err(err) = run() {
        eprintln!("error: {err}");
        let mut source = err.source();
        while let Some(cause) = source {
            eprintln!("  caused by: {cause}");
            source = cause.source();
        }
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;

    struct TempTestDir(PathBuf);

    impl TempTestDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = env::temp_dir().join(format!(
                "tuixt_main_test_{}_{}_{}",
                std::process::id(),
                label,
                id
            ));
            fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            // INTENTIONAL: best-effort test directory cleanup.
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn load_initial_file_handles_none_and_missing_file() {
        let (path, contents) = load_initial_file(None).expect("None should succeed");
        assert!(path.is_empty());
        assert!(contents.is_empty());

        let dir = TempTestDir::new("missing");
        let missing = dir.path().join("does_not_exist.txt");
        let missing_str = missing.to_string_lossy().into_owned();

        let (path, contents) =
            load_initial_file(Some(missing_str.clone())).expect("missing file should succeed");
        assert_eq!(path, missing_str);
        assert!(contents.is_empty());
    }

    #[test]
    fn load_initial_file_reads_existing_utf8_file() {
        let dir = TempTestDir::new("existing");
        let file = dir.path().join("sample.txt");
        fs::write(&file, "hello tuixt\n").expect("write sample file");
        let file_str = file.to_string_lossy().into_owned();

        let (path, contents) =
            load_initial_file(Some(file_str.clone())).expect("existing file should succeed");
        assert_eq!(path, file_str);
        assert_eq!(contents, "hello tuixt\n");
    }

    #[test]
    fn load_initial_file_returns_err_for_directory_without_panicking() {
        let dir = TempTestDir::new("dir_err");
        let dir_str = dir.path().to_string_lossy().into_owned();

        let err = load_initial_file(Some(dir_str.clone()))
            .expect_err("opening a directory should return Err");
        assert!(
            err.to_string().contains(&dir_str),
            "error should mention target path: {err}"
        );
        assert!(
            err.source().is_some(),
            "error should expose underlying io::Error"
        );
    }

    #[test]
    fn load_initial_file_returns_err_for_invalid_utf8_without_panicking() {
        let dir = TempTestDir::new("invalid_utf8");
        let file = dir.path().join("binary.bin");
        fs::write(&file, [0xff, 0xfe, 0xfd]).expect("write invalid utf8 bytes");
        let file_str = file.to_string_lossy().into_owned();

        let err = load_initial_file(Some(file_str.clone()))
            .expect_err("invalid UTF-8 file should return Err");
        assert!(
            err.to_string().contains(&file_str),
            "error should mention target path: {err}"
        );
    }

    #[test]
    fn forward_terminal_event_handles_disconnected_receiver_without_panicking() {
        let (tx, rx) = mpsc::channel::<UIEvent>();
        assert!(forward_terminal_event(
            &tx,
            Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE))
        ));
        assert!(forward_terminal_event(&tx, Event::Paste("hi".to_string())));
        assert!(forward_terminal_event(&tx, Event::Resize(80, 24)));
        assert!(forward_terminal_event(&tx, Event::FocusGained));
        assert!(matches!(rx.try_recv(), Ok(UIEvent::KeyPressEvent(_))));
        assert!(matches!(rx.try_recv(), Ok(UIEvent::PasteEvent(s)) if s == "hi"));
        assert!(matches!(
            rx.try_recv(),
            Ok(UIEvent::ResizeEvent {
                width: 80,
                height: 24
            })
        ));

        drop(rx);
        assert!(!forward_terminal_event(
            &tx,
            Event::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE))
        ));
        assert!(!forward_terminal_event(
            &tx,
            Event::Paste("bye".to_string())
        ));
        assert!(!forward_terminal_event(&tx, Event::Resize(100, 40)));
        assert!(forward_terminal_event(&tx, Event::FocusLost));
    }
}
