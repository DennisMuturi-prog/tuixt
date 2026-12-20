use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::motion::Motion;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NormalAction {
    Pending,
    Motion(Motion, usize),
    ToggleVisual,
    Yank,
    SearchStart { forward: bool },
    SearchNext { reverse: bool },
    Cancel,
    Unhandled,
}

/// Incremental state for a `/` or `?` search prompt.
#[derive(Clone, Debug)]
pub struct SearchInput {
    pub forward: bool,
    pub query: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchInputOutcome {
    Pending,
    Submit { forward: bool, query: String },
    Cancel,
}

impl SearchInput {
    pub fn new(forward: bool) -> Self {
        Self {
            forward,
            query: String::new(),
        }
    }

    pub fn handle_key(&mut self, key: &KeyEvent) -> SearchInputOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => SearchInputOutcome::Cancel,
            KeyCode::Enter => SearchInputOutcome::Submit {
                forward: self.forward,
                query: self.query.clone(),
            },
            KeyCode::Backspace => {
                self.query.pop();
                SearchInputOutcome::Pending
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                self.query.push(c);
                SearchInputOutcome::Pending
            }
            _ => SearchInputOutcome::Pending,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct NormalKeyParser {
    count: Option<usize>,
    pending_g: bool,
    pending_find: Option<(bool, bool)>,
}

impl NormalKeyParser {
    pub fn clear(&mut self) {
        self.count = None;
        self.pending_g = false;
        self.pending_find = None;
    }

    fn take_count(&mut self) -> usize {
        self.count.take().unwrap_or(1).max(1)
    }

    fn push_digit(&mut self, digit: usize) {
        let current = self.count.unwrap_or(0);
        self.count = Some(current.saturating_mul(10).saturating_add(digit));
    }

    pub fn feed(&mut self, key: &KeyEvent) -> NormalAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        if key.code == KeyCode::Esc {
            self.clear();
            return NormalAction::Cancel;
        }

        if let Some((forward, till)) = self.pending_find.take() {
            if let KeyCode::Char(ch) = key.code {
                let count = self.take_count();
                return NormalAction::Motion(Motion::FindChar { ch, forward, till }, count);
            }
            self.clear();
            return NormalAction::Unhandled;
        }

        if let KeyCode::Char(ch) = key.code
            && !ctrl
            && !alt
            && ch.is_ascii_digit()
        {
            if ch == '0' && self.count.is_none() {
                self.pending_g = false;
                return NormalAction::Motion(Motion::LineStart, 1);
            }
            self.push_digit(ch.to_digit(10).unwrap_or(0) as usize);
            return NormalAction::Pending;
        }

        if ctrl {
            self.pending_g = false;
            let count = self.take_count();
            return match key.code {
                KeyCode::Char('d') => NormalAction::Motion(Motion::HalfPageDown, count),
                KeyCode::Char('u') => NormalAction::Motion(Motion::HalfPageUp, count),
                KeyCode::Char('f') => NormalAction::Motion(Motion::PageDown, count),
                KeyCode::Char('b') => NormalAction::Motion(Motion::PageUp, count),
                _ => NormalAction::Unhandled,
            };
        }

        if self.pending_g {
            self.pending_g = false;
            if matches!(key.code, KeyCode::Char('g')) {
                let line = self.count.take();
                return NormalAction::Motion(Motion::DocumentStart(line), 1);
            }
            self.clear();
            return NormalAction::Unhandled;
        }

        match key.code {
            KeyCode::Char('g') if !alt => {
                self.pending_g = true;
                NormalAction::Pending
            }
            KeyCode::Char('G') if !alt => {
                let line = self.count.take();
                NormalAction::Motion(Motion::DocumentEnd(line), 1)
            }
            KeyCode::Left | KeyCode::Char('h') => {
                let count = self.take_count();
                NormalAction::Motion(Motion::Left, count)
            }
            KeyCode::Right | KeyCode::Char('l') => {
                let count = self.take_count();
                NormalAction::Motion(Motion::Right, count)
            }
            KeyCode::Up | KeyCode::Char('k') => {
                let count = self.take_count();
                NormalAction::Motion(Motion::Up, count)
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let count = self.take_count();
                NormalAction::Motion(Motion::Down, count)
            }
            KeyCode::Home | KeyCode::Char('^') => {
                let count = self.take_count();
                let motion = if matches!(key.code, KeyCode::Char('^')) {
                    Motion::LineFirstNonBlank
                } else {
                    Motion::LineStart
                };
                NormalAction::Motion(motion, count)
            }
            KeyCode::End | KeyCode::Char('$') => {
                let count = self.take_count();
                NormalAction::Motion(Motion::LineEnd, count)
            }
            KeyCode::PageUp => {
                let count = self.take_count();
                NormalAction::Motion(Motion::PageUp, count)
            }
            KeyCode::PageDown => {
                let count = self.take_count();
                NormalAction::Motion(Motion::PageDown, count)
            }
            KeyCode::Char('w') if !alt => {
                let count = self.take_count();
                NormalAction::Motion(Motion::WordForward, count)
            }
            KeyCode::Char('W') => {
                let count = self.take_count();
                NormalAction::Motion(Motion::WordForwardBig, count)
            }
            KeyCode::Char('b') if !alt => {
                let count = self.take_count();
                NormalAction::Motion(Motion::WordBackward, count)
            }
            KeyCode::Char('B') => {
                let count = self.take_count();
                NormalAction::Motion(Motion::WordBackwardBig, count)
            }
            KeyCode::Char('e') if !alt => {
                let count = self.take_count();
                NormalAction::Motion(Motion::WordEnd, count)
            }
            KeyCode::Char('E') => {
                let count = self.take_count();
                NormalAction::Motion(Motion::WordEndBig, count)
            }
            KeyCode::Char('v') if !alt => {
                self.clear();
                NormalAction::ToggleVisual
            }
            KeyCode::Char('y') if !alt => {
                self.clear();
                NormalAction::Yank
            }
            KeyCode::Char('f') if !alt => {
                self.pending_find = Some((true, false));
                NormalAction::Pending
            }
            KeyCode::Char('F') => {
                self.pending_find = Some((false, false));
                NormalAction::Pending
            }
            KeyCode::Char('t') if !alt => {
                self.pending_find = Some((true, true));
                NormalAction::Pending
            }
            KeyCode::Char('T') => {
                self.pending_find = Some((false, true));
                NormalAction::Pending
            }
            KeyCode::Char('}') => {
                let count = self.take_count();
                NormalAction::Motion(Motion::ParagraphForward, count)
            }
            KeyCode::Char('{') => {
                let count = self.take_count();
                NormalAction::Motion(Motion::ParagraphBackward, count)
            }
            KeyCode::Char('/') => {
                self.clear();
                NormalAction::SearchStart { forward: true }
            }
            KeyCode::Char('?') => {
                self.clear();
                NormalAction::SearchStart { forward: false }
            }
            KeyCode::Char('n') if !alt => {
                self.clear();
                NormalAction::SearchNext { reverse: false }
            }
            KeyCode::Char('N') => {
                self.clear();
                NormalAction::SearchNext { reverse: true }
            }
            _ => {
                self.clear();
                NormalAction::Unhandled
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn parses_counts_and_motions() {
        let mut parser = NormalKeyParser::default();
        assert_eq!(parser.feed(&key(KeyCode::Char('3'))), NormalAction::Pending);
        assert_eq!(
            parser.feed(&key(KeyCode::Char('j'))),
            NormalAction::Motion(Motion::Down, 3)
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('w'))),
            NormalAction::Motion(Motion::WordForward, 1)
        );
    }

    #[test]
    fn parses_gg_g_and_count_g() {
        let mut parser = NormalKeyParser::default();
        assert_eq!(parser.feed(&key(KeyCode::Char('g'))), NormalAction::Pending);
        assert_eq!(
            parser.feed(&key(KeyCode::Char('g'))),
            NormalAction::Motion(Motion::DocumentStart(None), 1)
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('G'))),
            NormalAction::Motion(Motion::DocumentEnd(None), 1)
        );
        assert_eq!(parser.feed(&key(KeyCode::Char('1'))), NormalAction::Pending);
        assert_eq!(parser.feed(&key(KeyCode::Char('2'))), NormalAction::Pending);
        assert_eq!(
            parser.feed(&key(KeyCode::Char('G'))),
            NormalAction::Motion(Motion::DocumentEnd(Some(12)), 1)
        );
    }

    #[test]
    fn parses_find_paragraph_and_search_keys() {
        let mut parser = NormalKeyParser::default();
        assert_eq!(parser.feed(&key(KeyCode::Char('f'))), NormalAction::Pending);
        assert_eq!(
            parser.feed(&key(KeyCode::Char('x'))),
            NormalAction::Motion(
                Motion::FindChar {
                    ch: 'x',
                    forward: true,
                    till: false
                },
                1
            )
        );
        assert_eq!(parser.feed(&key(KeyCode::Char('t'))), NormalAction::Pending);
        assert_eq!(
            parser.feed(&key(KeyCode::Char('y'))),
            NormalAction::Motion(
                Motion::FindChar {
                    ch: 'y',
                    forward: true,
                    till: true
                },
                1
            )
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('}'))),
            NormalAction::Motion(Motion::ParagraphForward, 1)
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('{'))),
            NormalAction::Motion(Motion::ParagraphBackward, 1)
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('/'))),
            NormalAction::SearchStart { forward: true }
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('?'))),
            NormalAction::SearchStart { forward: false }
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('n'))),
            NormalAction::SearchNext { reverse: false }
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('N'))),
            NormalAction::SearchNext { reverse: true }
        );
    }

    #[test]
    fn parses_ctrl_scrolling_and_visual() {
        let mut parser = NormalKeyParser::default();
        assert_eq!(
            parser.feed(&KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            NormalAction::Motion(Motion::HalfPageDown, 1)
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('v'))),
            NormalAction::ToggleVisual
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('0'))),
            NormalAction::Motion(Motion::LineStart, 1)
        );
    }
}
