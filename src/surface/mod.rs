use crossterm::event::{KeyCode, KeyEvent};

use crate::{
    buffer::Buffer,
    text::ReadOnlyText,
    view::{
        BufferView, Motion, NormalAction, NormalKeyParser, SearchDirection, SearchInput,
        SearchInputOutcome, ViewMode,
    },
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
#[derive(Debug)]
pub struct FloatingPane {
    pub buffer: Buffer,
    pub view: BufferView,
    pub title: String,
    keymap: NormalKeyParser,
    search_query: Option<String>,
    search_direction: SearchDirection,
    search_input: Option<SearchInput>,
}

impl FloatingPane {
    #[must_use]
    pub fn new_read_only(
        title: impl Into<String>,
        text: ReadOnlyText,
        width: usize,
        height: usize,
        wrap: bool,
    ) -> Self {
        let title = title.into();
        let buffer = Buffer::read_only(title.clone(), text);
        Self::from_buffer(title, buffer, width, height, wrap)
    }

    #[must_use]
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
            search_direction: SearchDirection::Forward,
            search_input: None,
        }
    }

    /// Currently active search prompt (query, forward) for rendering.
    #[must_use]
    pub fn search_prompt(&self) -> Option<(&str, bool)> {
        self.search_input
            .as_ref()
            .map(|input| (input.query.as_str(), input.forward))
    }

    fn run_search(&mut self, direction: SearchDirection) {
        let Some(query) = self.search_query.as_deref() else {
            return;
        };
        self.view.search(self.buffer.text(), query, direction);
    }

    pub fn resize(&mut self, width: usize, height: usize) {
        self.view.resize(width, height);
        self.view.ensure_visible(self.buffer.text());
    }

    pub fn clear_keymap(&mut self) {
        self.keymap.clear();
    }

    pub fn reset_view(&mut self) {
        self.view = BufferView::new(self.view.width, self.view.height, self.view.wrap);
        self.keymap.clear();
        self.search_query = None;
        self.search_direction = SearchDirection::Forward;
        self.search_input = None;
    }

    pub fn set_read_only_text(&mut self, text: ReadOnlyText) {
        self.buffer = Buffer::read_only(self.title.clone(), text);
        self.view.ensure_visible(self.buffer.text());
    }

    pub fn scroll_motion(&mut self, motion: Motion, count: usize) {
        self.view.apply_motion(self.buffer.text(), motion, count);
    }

    /// Appends sanitized single-line pasted text to an active search prompt.
    /// Returns `true` if the search query changed.
    pub fn handle_paste(&mut self, text: &str) -> bool {
        let Some(ref mut input) = self.search_input else {
            return false;
        };
        let before = input.query.len();
        input.query.extend(text.chars().filter(|c| !c.is_control()));
        input.query.len() > before
    }

    pub fn handle_key(&mut self, key: &KeyEvent) -> PaneKeyOutcome {
        self.handle_key_inner(key, true)
    }

    /// Handles a key for a floating pane embedded inside another input context
    /// (such as completion documentation), returning [`PaneKeyOutcome::Unhandled`]
    /// for idle unrecognized keys (including `'q'`) so the caller can unfocus
    /// and forward the key.
    pub fn handle_embedded_key(&mut self, key: &KeyEvent) -> PaneKeyOutcome {
        self.handle_key_inner(key, false)
    }

    fn handle_key_inner(&mut self, key: &KeyEvent, standalone: bool) -> PaneKeyOutcome {
        if let Some(input) = self.search_input.as_mut() {
            match input.handle_key(key) {
                SearchInputOutcome::Pending => {}
                SearchInputOutcome::Cancel => {
                    self.search_input = None;
                }
                SearchInputOutcome::Submit { forward, query } => {
                    self.search_input = None;
                    let direction = if forward {
                        SearchDirection::Forward
                    } else {
                        SearchDirection::Backward
                    };
                    if !query.is_empty() {
                        self.search_direction = direction;
                        self.search_query = Some(query);
                    }
                    self.run_search(direction);
                }
            }
            return PaneKeyOutcome::Handled;
        }
        if self.view.mode == ViewMode::Visual {
            let action = self.keymap.feed(key);
            return match action {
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
                    let direction = if reverse {
                        self.search_direction.reversed()
                    } else {
                        self.search_direction
                    };
                    self.run_search(direction);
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

        let was_pending = self.keymap.is_pending();
        let action = self.keymap.feed(key);
        match action {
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
                let direction = if reverse {
                    self.search_direction.reversed()
                } else {
                    self.search_direction
                };
                self.run_search(direction);
                PaneKeyOutcome::Handled
            }
            NormalAction::Cancel => {
                if !was_pending && key.modifiers.is_empty() {
                    PaneKeyOutcome::Close
                } else {
                    PaneKeyOutcome::Handled
                }
            }
            NormalAction::Unhandled => {
                if standalone {
                    if !was_pending && key.code == KeyCode::Char('q') && key.modifiers.is_empty() {
                        PaneKeyOutcome::Close
                    } else {
                        PaneKeyOutcome::Handled
                    }
                } else {
                    PaneKeyOutcome::Unhandled
                }
            }
            NormalAction::Pending => PaneKeyOutcome::Handled,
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

    #[test]
    fn find_q_moves_to_q_instead_of_closing() {
        let text = ReadOnlyText::new("alpha quiz");
        let mut pane = FloatingPane::new_read_only("Docs", text, 20, 5, true);
        assert_eq!(
            press(&mut pane, KeyCode::Char('f')),
            PaneKeyOutcome::Handled
        );
        assert_eq!(
            press(&mut pane, KeyCode::Char('q')),
            PaneKeyOutcome::Handled
        );
        assert_eq!(pane.view.cursor.index, 6);
    }

    #[test]
    fn modified_q_does_not_close_pane() {
        let text = ReadOnlyText::new("hello");
        let mut pane = FloatingPane::new_read_only("Docs", text, 20, 5, true);
        assert_eq!(
            pane.handle_key(&KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)),
            PaneKeyOutcome::Handled
        );
        assert_eq!(
            pane.handle_key(&KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT)),
            PaneKeyOutcome::Handled
        );
        assert_eq!(press(&mut pane, KeyCode::Char('q')), PaneKeyOutcome::Close);
    }

    #[test]
    fn esc_cancels_pending_sequence_before_closing_when_idle() {
        let text = ReadOnlyText::new("abcdefghij");
        let mut pane = FloatingPane::new_read_only("Docs", text, 20, 5, true);

        // `5` + `Esc` cancels the pending count instead of closing.
        assert_eq!(
            press(&mut pane, KeyCode::Char('5')),
            PaneKeyOutcome::Handled
        );
        assert_eq!(press(&mut pane, KeyCode::Esc), PaneKeyOutcome::Handled);
        // Subsequent `l` moves by 1, proving the count was cancelled.
        assert_eq!(
            press(&mut pane, KeyCode::Char('l')),
            PaneKeyOutcome::Handled
        );
        assert_eq!(pane.view.cursor.index, 1);

        // `f` + `Esc` and `g` + `Esc` cancel prefixes instead of closing.
        assert_eq!(
            press(&mut pane, KeyCode::Char('f')),
            PaneKeyOutcome::Handled
        );
        assert_eq!(press(&mut pane, KeyCode::Esc), PaneKeyOutcome::Handled);
        assert_eq!(
            press(&mut pane, KeyCode::Char('g')),
            PaneKeyOutcome::Handled
        );
        assert_eq!(press(&mut pane, KeyCode::Esc), PaneKeyOutcome::Handled);

        // Plain `Esc` closes when idle.
        assert_eq!(press(&mut pane, KeyCode::Esc), PaneKeyOutcome::Close);
    }

    #[test]
    fn visual_mode_esc_exits_visual_without_closing() {
        let text = ReadOnlyText::new("hello world");
        let mut pane = FloatingPane::new_read_only("Docs", text, 20, 5, true);
        assert_eq!(
            press(&mut pane, KeyCode::Char('v')),
            PaneKeyOutcome::Handled
        );
        assert_eq!(pane.view.mode, ViewMode::Visual);
        assert_eq!(press(&mut pane, KeyCode::Esc), PaneKeyOutcome::Handled);
        assert_eq!(pane.view.mode, ViewMode::Normal);
        assert_eq!(pane.view.visual_anchor, None);
    }
}
