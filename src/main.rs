use std::{env, error::Error, fs, io, sync::mpsc, thread};

use crossterm::{
    cursor::SetCursorStyle,
    event::{self, DisableBracketedPaste, EnableBracketedPaste, Event},
    execute,
    terminal::size,
};
use tuixt::{
    app::{App, UIEvent, language_id_for_path},
    rust_ide_features_setup::{
        find_c_project_root, find_rust_project_root, path_to_uri, start_lsp_for_session,
        syntax_highlighting_setup_for_language,
    },
};

fn main() -> Result<(),Box<dyn Error>>{
    let file_arg = env::args().nth(1);
    let mut ede = String::new();
    let (file_path, file_contents) = match file_arg {
        Some(arg1) => match fs::read_to_string(&arg1) {
            Ok(source) => (arg1, source),
            Err(err) if err.kind() == io::ErrorKind::NotFound => (arg1, String::new()),
            Err(err) => {
                panic!("the err is {}", err);
            }
        },
        None => (String::new(), String::new()),
    };
    let received_file = !file_path.is_empty();
    let (initial_window_width, initial_window_height) = match size() {
        Ok(dimensions) => dimensions,
        Err(err) => {
            println!("error occurred could not find window dimensions");
            return Err(Box::new(err));
        }
    };
    if initial_window_height < 11 || initial_window_width < 11 {
        println!("not enough port view ,resize then start again");
        return Ok(());
    }
    execute!(std::io::stdout(), EnableBracketedPaste)?;

    let (ui_event_tx, ui_event_rx) = mpsc::channel::<UIEvent>();
    let (parser, highlights_query, highlights_styles) = language_id_for_path(&file_path)
        .and_then(syntax_highlighting_setup_for_language)
        .map_or((None, None, None), |(parser, query, styles)| {
            (Some(parser), Some(query), Some(styles))
        });
    let term_ui_event_tx=ui_event_tx.clone();
    thread::spawn(move || {
        while let Ok(io_evt) = event::read() {
            match io_evt {
                Event::Key(key) => {
                    term_ui_event_tx.send(UIEvent::KeyPressEvent(key)).unwrap();
                }
                Event::Paste(pasted_string) => {
                    term_ui_event_tx
                        .send(UIEvent::PasteEvent(pasted_string))
                        .unwrap();
                }
                Event::Resize(width, height) => {
                    term_ui_event_tx
                        .send(UIEvent::ResizeEvent { width, height })
                        .unwrap();
                }
                _ => (),
            }
        }
    });
    let mut app = if received_file {
        App::new(
            &file_contents,
            (initial_window_width - 5) as usize,
            (initial_window_height - 5) as usize,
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
    let lsp_ui_event_tx = ui_event_tx.clone();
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
    ratatui::run(|terminal| app.run(terminal))?;
    execute!(std::io::stdout(), DisableBracketedPaste)?;
    execute!(std::io::stdout(), SetCursorStyle::DefaultUserShape)?;
    Ok(())
}
