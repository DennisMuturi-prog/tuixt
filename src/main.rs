use std::{
    env,
    error::Error,
    fmt, fs, io,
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
use tuixt::{
    app::{App, EDITOR_CHROME_ROWS, MIN_TERMINAL_SIZE, UIEvent, language_id_for_path},
    rust_ide_features_setup::{
        find_c_project_root, find_rust_project_root, path_to_uri, start_lsp_for_session,
        syntax_highlighting_setup_for_language,
    },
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

struct TerminalExtrasGuard;

impl TerminalExtrasGuard {
    fn enter() -> io::Result<Self> {
        execute!(io::stdout(), EnableBracketedPaste)?;
        Ok(Self)
    }
}

impl Drop for TerminalExtrasGuard {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            SetCursorStyle::DefaultUserShape
        );
    }
}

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
                while !thread_stop.load(Ordering::Acquire) {
                    match event::poll(Duration::from_millis(50)) {
                        Ok(true) => {
                            if thread_stop.load(Ordering::Acquire) {
                                break;
                            }
                            match event::read() {
                                Ok(io_evt) => {
                                    if !forward_terminal_event(&tx, io_evt) {
                                        break;
                                    }
                                }
                                Err(err) => {
                                    let _ = tx.send(UIEvent::InputError(err));
                                    break;
                                }
                            }
                        }
                        Ok(false) => {}
                        Err(err) => {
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
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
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

fn main() -> Result<(), Box<dyn Error>> {
    let file_arg = env::args().nth(1);
    let (file_path, file_contents) = load_initial_file(file_arg)?;
    let received_file = !file_path.is_empty();
    let (initial_window_width, initial_window_height) = match size() {
        Ok(dimensions) => dimensions,
        Err(err) => {
            eprintln!("error occurred: could not find window dimensions: {err}");
            return Err(Box::new(err));
        }
    };
    if initial_window_height < MIN_TERMINAL_SIZE || initial_window_width < MIN_TERMINAL_SIZE {
        let msg = format!(
            "terminal too small ({initial_window_width}x{initial_window_height}); \
             resize to at least {MIN_TERMINAL_SIZE}x{MIN_TERMINAL_SIZE} and start again"
        );
        eprintln!("{msg}");
        return Err(msg.into());
    }

    let (ui_event_tx, ui_event_rx) = mpsc::channel::<UIEvent>();
    let (parser, highlights_query, highlights_styles) = language_id_for_path(&file_path)
        .and_then(syntax_highlighting_setup_for_language)
        .map_or((None, None, None), |(parser, query, styles)| {
            (Some(parser), Some(query), Some(styles))
        });
    let term_ui_event_tx = ui_event_tx.clone();
    let mut app = if received_file {
        App::new(
            &file_contents,
            usize::from(initial_window_width - EDITOR_CHROME_ROWS),
            usize::from(initial_window_height - EDITOR_CHROME_ROWS),
            true,
            parser,
            file_path,
            highlights_query,
            highlights_styles,
            ui_event_rx,
        )
    } else {
        App::new_init(initial_window_width, initial_window_height, ui_event_rx)
    };
    let lsp_ui_event_tx = ui_event_tx;
    app.set_lsp_starter(Box::new(move |language_id, file_path, session_id| {
        let file_path = std::path::Path::new(file_path);
        let start = if file_path.as_os_str().is_empty() {
            std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
        } else {
            file_path.to_path_buf()
        };
        let root_path = match language_id {
            "c" | "cpp" => find_c_project_root(&start),
            _ => find_rust_project_root(&start),
        };
        let project_name = root_path
            .as_deref()
            .and_then(|p| p.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let root_uri = root_path.as_deref().and_then(path_to_uri);
        start_lsp_for_session(
            session_id,
            language_id,
            root_uri,
            project_name,
            lsp_ui_event_tx.clone(),
        )
    }));
    ratatui::run(|terminal| -> Result<(), Box<dyn Error>> {
        let _terminal_extras = TerminalExtrasGuard::enter()?;
        let _input_guard = InputThreadGuard::spawn(term_ui_event_tx)?;
        app.run(terminal)
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;

    fn unique_temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "tuixt_main_test_{}_{}_{}",
            std::process::id(),
            label,
            id
        ));
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn load_initial_file_handles_none_and_missing_file() {
        let (path, contents) = load_initial_file(None).expect("None should succeed");
        assert!(path.is_empty());
        assert!(contents.is_empty());

        let dir = unique_temp_dir("missing");
        let missing = dir.join("does_not_exist.txt");
        let missing_str = missing.to_string_lossy().into_owned();

        let (path, contents) =
            load_initial_file(Some(missing_str.clone())).expect("missing file should succeed");
        assert_eq!(path, missing_str);
        assert!(contents.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_initial_file_reads_existing_utf8_file() {
        let dir = unique_temp_dir("existing");
        let file = dir.join("sample.txt");
        fs::write(&file, "hello tuixt\n").expect("write sample file");
        let file_str = file.to_string_lossy().into_owned();

        let (path, contents) =
            load_initial_file(Some(file_str.clone())).expect("existing file should succeed");
        assert_eq!(path, file_str);
        assert_eq!(contents, "hello tuixt\n");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_initial_file_returns_err_for_directory_without_panicking() {
        let dir = unique_temp_dir("dir_err");
        let dir_str = dir.to_string_lossy().into_owned();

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

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_initial_file_returns_err_for_invalid_utf8_without_panicking() {
        let dir = unique_temp_dir("invalid_utf8");
        let file = dir.join("binary.bin");
        fs::write(&file, [0xff, 0xfe, 0xfd]).expect("write invalid utf8 bytes");
        let file_str = file.to_string_lossy().into_owned();

        let err = load_initial_file(Some(file_str.clone()))
            .expect_err("invalid UTF-8 file should return Err");
        assert!(
            err.to_string().contains(&file_str),
            "error should mention target path: {err}"
        );

        let _ = fs::remove_dir_all(&dir);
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
