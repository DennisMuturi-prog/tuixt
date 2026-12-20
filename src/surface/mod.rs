use crossterm::event::{KeyCode, KeyEvent};

use crate::{
    buffer::Buffer,
    text::ReadOnlyText,
    view::{BufferView, NormalAction, NormalKeyParser, SearchInput, SearchInputOutcome, ViewMode},
};

/// Outcome of a key sent to a floating read-only surface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneKeyOutcome {
    Handled,
    Close,
    Yank(String),
    Unhandled,
}

/// A floating pane backed by a buffer and a navigable view. Documentation
/// panes are read-only instances of the same view machinery used for files.
pub struct FloatingPane {
    pub buffer: Buffer,
    pub view: BufferView,
    pub title: String,
    keymap: NormalKeyParser,
    search_query: Option<String>,
    search_direction_forward: bool,
    search_input: Option<SearchInput>,
}

impl FloatingPane {
    pub fn new_read_only(
        title: impl Into<String>,
        text: ReadOnlyText,
        width: usize,
        height: usize,
        wrap: bool,
    ) -> Self {
        let title = title.into();
        let buffer = Buffer::read_only(title.clone(), text);
        Self {
            buffer,
            view: BufferView::new(width, height, wrap),
            title,
            keymap: NormalKeyParser::default(),
            search_query: None,
            search_direction_forward: true,
            search_input: None,
        }
    }

    pub fn from_buffer(
        title: impl Into<String>,
        buffer: Buffer,
        width: usize,
        height: usize,
        wrap: bool,
    ) -> Self {
        let title = title.into();
        Self {
            buffer,
            view: BufferView::new(width, height, wrap),
            title,
            keymap: NormalKeyParser::default(),
            search_query: None,
            search_direction_forward: true,
            search_input: None,
        }
    }

    /// Currently active search prompt (query, forward) for rendering.
    pub fn search_prompt(&self) -> Option<(&str, bool)> {
        self.search_input
            .as_ref()
            .map(|input| (input.query.as_str(), input.forward))
    }

    fn run_search(&mut self, forward: bool) {
        let Some(query) = self.search_query.clone() else {
            return;
        };
        self.view.search(self.buffer.text(), &query, forward);
    }

    fn handle_search_input(&mut self, key: &KeyEvent) -> PaneKeyOutcome {
        let Some(input) = self.search_input.as_mut() else {
            return PaneKeyOutcome::Handled;
        };
        match input.handle_key(key) {
            SearchInputOutcome::Pending => {}
            SearchInputOutcome::Cancel => {
                self.search_input = None;
            }
            SearchInputOutcome::Submit { forward, query } => {
                self.search_input = None;
                if !query.is_empty() {
                    self.search_direction_forward = forward;
                    self.search_query = Some(query.clone());
                }
                if let Some(query) = self.search_query.clone() {
                    self.view.search(self.buffer.text(), &query, forward);
                }
            }
        }
        PaneKeyOutcome::Handled
    }

    pub fn resize(&mut self, width: usize, height: usize) {
        self.view.resize(width, height);
        self.view.ensure_visible(self.buffer.text());
    }

    pub fn handle_key(&mut self, key: &KeyEvent) -> PaneKeyOutcome {
        if self.search_input.is_some() {
            return self.handle_search_input(key);
        }
        if self.view.mode == ViewMode::Visual {
            if key.code == KeyCode::Esc {
                self.view.mode = ViewMode::Normal;
                self.view.visual_anchor = None;
                self.keymap.clear();
                return PaneKeyOutcome::Handled;
            }
            return match self.keymap.feed(key) {
                NormalAction::ToggleVisual => {
                    self.view.mode = ViewMode::Normal;
                    self.view.visual_anchor = None;
                    PaneKeyOutcome::Handled
                }
                NormalAction::Yank => {
                    let range = self.view.selection_range(self.buffer.text());
                    self.view.mode = ViewMode::Normal;
                    self.view.visual_anchor = None;
                    if let Some(range) = range {
                        let mut copied = String::new();
                        self.buffer
                            .text()
                            .copy_range(range.start, range.end, &mut copied);
                        PaneKeyOutcome::Yank(copied)
                    } else {
                        PaneKeyOutcome::Handled
                    }
                }
                NormalAction::Motion(motion, count) => {
                    self.view.apply_motion(self.buffer.text(), motion, count);
                    PaneKeyOutcome::Handled
                }
                NormalAction::SearchStart { forward } => {
                    self.search_input = Some(SearchInput::new(forward));
                    PaneKeyOutcome::Handled
                }
                NormalAction::SearchNext { reverse } => {
                    let forward = if reverse {
                        !self.search_direction_forward
                    } else {
                        self.search_direction_forward
                    };
                    self.run_search(forward);
                    PaneKeyOutcome::Handled
                }
                NormalAction::Cancel => {
                    self.view.mode = ViewMode::Normal;
                    self.view.visual_anchor = None;
                    PaneKeyOutcome::Handled
                }
                NormalAction::Pending | NormalAction::Unhandled => PaneKeyOutcome::Handled,
            };
        }

        if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
            self.keymap.clear();
            return PaneKeyOutcome::Close;
        }

        match self.keymap.feed(key) {
            NormalAction::Motion(motion, count) => {
                self.view.apply_motion(self.buffer.text(), motion, count);
                PaneKeyOutcome::Handled
            }
            NormalAction::ToggleVisual => {
                self.view.mode = ViewMode::Visual;
                self.view.visual_anchor = Some(self.view.cursor.index);
                PaneKeyOutcome::Handled
            }
            NormalAction::Yank => PaneKeyOutcome::Handled,
            NormalAction::SearchStart { forward } => {
                self.search_input = Some(SearchInput::new(forward));
                PaneKeyOutcome::Handled
            }
            NormalAction::SearchNext { reverse } => {
                let forward = if reverse {
                    !self.search_direction_forward
                } else {
                    self.search_direction_forward
                };
                self.run_search(forward);
                PaneKeyOutcome::Handled
            }
            NormalAction::Cancel => PaneKeyOutcome::Close,
            NormalAction::Pending | NormalAction::Unhandled => PaneKeyOutcome::Handled,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn press(pane: &mut FloatingPane, code: KeyCode) -> PaneKeyOutcome {
        pane.handle_key(&KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn read_only_pane_navigates_with_vim_motions() {
        let text = ReadOnlyText::new("alpha beta\ngamma delta\n");
        let mut pane = FloatingPane::new_read_only("Docs", text, 20, 5, true);
        assert_eq!(
            press(&mut pane, KeyCode::Char('j')),
            PaneKeyOutcome::Handled
        );
        assert_eq!(pane.view.cursor.index, text_line_start(&pane, 1));
        assert_eq!(
            press(&mut pane, KeyCode::Char('w')),
            PaneKeyOutcome::Handled
        );
        assert!(pane.view.cursor.index > text_line_start(&pane, 1));
        assert_eq!(
            press(&mut pane, KeyCode::Char('g')),
            PaneKeyOutcome::Handled
        );
        assert_eq!(
            press(&mut pane, KeyCode::Char('g')),
            PaneKeyOutcome::Handled
        );
        assert_eq!(pane.view.cursor.index, 0);
        assert_eq!(
            press(&mut pane, KeyCode::Char('G')),
            PaneKeyOutcome::Handled
        );
        assert_eq!(press(&mut pane, KeyCode::Char('q')), PaneKeyOutcome::Close);
    }

    fn text_line_start(pane: &FloatingPane, line: usize) -> usize {
        pane.buffer.text().line_start(line)
    }

    #[test]
    fn visual_yank_copies_selection() {
        let text = ReadOnlyText::new("hello world");
        let mut pane = FloatingPane::new_read_only("Docs", text, 20, 5, true);
        assert_eq!(
            press(&mut pane, KeyCode::Char('v')),
            PaneKeyOutcome::Handled
        );
        press(&mut pane, KeyCode::Char('l'));
        press(&mut pane, KeyCode::Char('l'));
        assert_eq!(
            press(&mut pane, KeyCode::Char('y')),
            PaneKeyOutcome::Yank("hel".to_string())
        );
        assert_eq!(pane.view.mode, ViewMode::Normal);
    }

    #[test]
    fn search_prompt_and_repeat_find_matches() {
        let text = ReadOnlyText::new("alpha beta alpha beta");
        let mut pane = FloatingPane::new_read_only("Docs", text, 20, 5, true);
        assert_eq!(
            press(&mut pane, KeyCode::Char('/')),
            PaneKeyOutcome::Handled
        );
        for ch in "alpha".chars() {
            assert_eq!(press(&mut pane, KeyCode::Char(ch)), PaneKeyOutcome::Handled);
        }
        assert!(pane.search_prompt().is_some());
        assert_eq!(press(&mut pane, KeyCode::Enter), PaneKeyOutcome::Handled);
        assert!(pane.search_prompt().is_none());
        assert_eq!(pane.view.cursor.index, 11);
        assert_eq!(
            press(&mut pane, KeyCode::Char('n')),
            PaneKeyOutcome::Handled
        );
        assert_eq!(pane.view.cursor.index, 0);
        assert_eq!(
            press(&mut pane, KeyCode::Char('N')),
            PaneKeyOutcome::Handled
        );
        assert_eq!(pane.view.cursor.index, 11);
    }

    #[test]
    fn find_char_and_paragraph_work_in_read_only_pane() {
        let text = ReadOnlyText::new("alpha beta\n\ngamma beta\n");
        let mut pane = FloatingPane::new_read_only("Docs", text, 20, 6, true);
        press(&mut pane, KeyCode::Char('f'));
        press(&mut pane, KeyCode::Char('b'));
        assert_eq!(pane.view.cursor.index, 6);
        press(&mut pane, KeyCode::Char('}'));
        assert_eq!(pane.view.cursor.index, text_line_start(&pane, 1));
        press(&mut pane, KeyCode::Char('{'));
        assert_eq!(pane.view.cursor.index, 0);
    }

    #[test]
    fn counts_work_in_read_only_pane() {
        let text = ReadOnlyText::new("abcdefghij");
        let mut pane = FloatingPane::new_read_only("Docs", text, 20, 5, true);
        press(&mut pane, KeyCode::Char('5'));
        press(&mut pane, KeyCode::Char('l'));
        assert_eq!(pane.view.cursor.index, 5);
    }
}
