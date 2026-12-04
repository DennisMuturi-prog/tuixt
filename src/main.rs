use std::{env, fs, io, sync::mpsc};

use crossterm::{
    cursor::SetCursorStyle,
    event::{DisableBracketedPaste, EnableBracketedPaste},
    execute,
    terminal::size,
};
use tuixt::{app::{App, UIEvent}, rust_ide_features_setup::rust_syntax_highlighting_setup};

fn main() -> io::Result<()> {
    let (file_path,file_contents) = {
        let mut args = env::args();
        match args.nth(1) {
            Some(arg1) => {
                println!("arg is {}", arg1);
                match fs::read_to_string(&arg1){
                    Ok(source) =>{
                        (arg1,source)
                    },
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        (arg1, String::new())
                    }
                    Err(err) => {
                        panic!("the err is {}",err);
                    },
                }
            }
            None => {
                println!("provide the file path or file name");
                ("".to_string(),"".to_string())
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
    if initial_window_height < 11  || initial_window_width <11 {
        println!("not enough port view ,resize then start again");
        return Ok(());
    }
    execute!(std::io::stdout(), EnableBracketedPaste)?;
    
    let (ui_event_tx,ui_event_rx) = mpsc::channel::<UIEvent>();
    let (parser, highlights_query, highlights_styles) = if file_path.ends_with(".rs") {
       rust_syntax_highlighting_setup() 
    } else {
        (None, None, None)
    };
    let mut app = App::new(
        &file_contents,
        (initial_window_width - 5) as usize,
        (initial_window_height - 6) as usize,
        true,
        parser,
        file_path,
        highlights_query,
        highlights_styles,
    );
    ratatui::run(|terminal| app.run(terminal))?;
    execute!(std::io::stdout(), DisableBracketedPaste)?;
    execute!(std::io::stdout(), SetCursorStyle::DefaultUserShape)
}
