use std::{env, fs, io, sync::mpsc, thread};

use crossterm::{
    cursor::SetCursorStyle,
    event::{self, DisableBracketedPaste, EnableBracketedPaste, Event},
    execute,
    terminal::size,
};
use tuixt::{
    app::{App, UIEvent}, rust_ide_features_setup::{rust_lsp_setup, rust_syntax_highlighting_setup},
};

fn main() -> io::Result<()> {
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
            return Err(err);
        }
    };
    if initial_window_height < 11 || initial_window_width < 11 {
        println!("not enough port view ,resize then start again");
        return Ok(());
    }
    execute!(std::io::stdout(), EnableBracketedPaste)?;

    let (ui_event_tx, ui_event_rx) = mpsc::channel::<UIEvent>();
    let (parser, highlights_query, highlights_styles) = if file_path.ends_with(".rs") {
        thread::spawn(move || {
            let path = env::current_dir().unwrap();
            rust_lsp_setup(root_uri, project_name, ui_event_tx);
        });
        rust_syntax_highlighting_setup()
    } else {
        (None, None, None)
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
        (initial_window_height - 6) as usize,
        true,
        parser,
        file_path,
        highlights_query,
        highlights_styles,
        ui_event_rx,
        None,
    );
    ratatui::run(|terminal| app.run(terminal))?;
    execute!(std::io::stdout(), DisableBracketedPaste)?;
    execute!(std::io::stdout(), SetCursorStyle::DefaultUserShape)
}
