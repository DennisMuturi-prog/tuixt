use std::{env, error::Error, fs, io, sync::mpsc, thread};

use crossterm::{
    cursor::SetCursorStyle,
    event::{self, DisableBracketedPaste, EnableBracketedPaste, Event},
    execute,
    terminal::size,
};
use tuixt::{
    app::{App, UIEvent},
    rust_ide_features_setup::{
        find_rust_project_root, path_to_uri, rust_syntax_highlighting_setup, start_rust_lsp,
    },
};

fn main() -> Result<(),Box<dyn Error>>{
    let (file_path, file_contents) = {
        let mut args = env::args();
        match args.nth(1) {
            Some(arg1) => {
                println!("arg is {}", arg1);
                match fs::read_to_string(&arg1) {
                    Ok(source) => (arg1, source),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => (arg1, String::new()),
                    Err(err) => {
                        panic!("the err is {}", err);
                    }
                }
            }
            None => {
                println!("provide the file path or file name");
                ("".to_string(), "".to_string())
            }
        }
    };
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
    let lsp_ui_event_tx=ui_event_tx.clone();
    let (parser, highlights_query, highlights_styles, mut lsp_handle) = if file_path.ends_with(".rs")
    {
        let start = std::env::current_dir().expect("failed to get current directory");
        let root_path = find_rust_project_root(&start);
        let root_uri = root_path.as_deref().and_then(path_to_uri);
        let lsp_handle = start_rust_lsp(root_uri, String::new(), lsp_ui_event_tx);
        let (parser, highlights_query, highlights_styles) =
            rust_syntax_highlighting_setup().map_or((None, None, None), |(parser, query, styles)| {
                (Some(parser), Some(query), Some(styles))
            });
        (parser, highlights_query, highlights_styles, Some(lsp_handle))
    } else {
        (None, None, None, None)
    };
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
    let mut app = App::new(
        &file_contents,
        (initial_window_width - 5) as usize,
        (initial_window_height - 5) as usize,
        true,
        parser,
        file_path,
        highlights_query,
        highlights_styles,
        ui_event_rx,
    );
    ratatui::run(|terminal| app.run(terminal))?;
    execute!(std::io::stdout(), DisableBracketedPaste)?;
    execute!(std::io::stdout(), SetCursorStyle::DefaultUserShape)?;
    if let Some(ref mut handle) = lsp_handle {
        handle.shutdown();
    }
    Ok(())
}
