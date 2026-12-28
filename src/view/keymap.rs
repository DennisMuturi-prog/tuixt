use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::motion::Motion;
use crate::text::SearchDirection;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FindKind {
    On,
    Till,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PendingPrefix {
    #[default]
    None,
    G,
    Find {
        direction: SearchDirection,
        kind: FindKind,
    },
}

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
#[derive(Clone, Debug, PartialEq, Eq)]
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
    #[must_use]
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
                query: std::mem::take(&mut self.query),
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NormalKeyParser {
    count: Option<usize>,
    pending: PendingPrefix,
}

impl NormalKeyParser {
    pub fn clear(&mut self) {
        self.count = None;
        self.pending = PendingPrefix::None;
    }

    #[must_use]
    pub fn is_pending(&self) -> bool {
        self.count.is_some() || self.pending != PendingPrefix::None
    }

    #[must_use]
    pub fn has_pending_find(&self) -> bool {
        matches!(self.pending, PendingPrefix::Find { .. })
    }

    /// Takes any accumulated numeric count and clears pending prefix state.
    pub fn take_pending_count(&mut self) -> Option<usize> {
        self.pending = PendingPrefix::None;
        self.count.take()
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

        if let PendingPrefix::Find { direction, kind } = self.pending {
            self.pending = PendingPrefix::None;
            if !ctrl
                && !alt
                && let KeyCode::Char(ch) = key.code
            {
                let count = self.take_count();
                return NormalAction::Motion(
                    Motion::FindChar {
                        ch,
                        forward: direction.is_forward(),
                        till: kind == FindKind::Till,
                    },
                    count,
                );
            }
            self.clear();
            return NormalAction::Unhandled;
        }

        if alt && matches!(key.code, KeyCode::Char(_)) {
            self.clear();
            return NormalAction::Unhandled;
        }

        if let KeyCode::Char(ch) = key.code
            && !ctrl
            && ch.is_ascii_digit()
        {
            if self.pending == PendingPrefix::G {
                self.clear();
            }
            if ch == '0' && self.count.is_none() {
                return NormalAction::Motion(Motion::LineStart, 1);
            }
            self.push_digit(usize::from((ch as u8) - b'0'));
            return NormalAction::Pending;
        }

        if ctrl {
            self.pending = PendingPrefix::None;
            let count = self.take_count();
            return match key.code {
                KeyCode::Char('d') => NormalAction::Motion(Motion::HalfPageDown, count),
                KeyCode::Char('u') => NormalAction::Motion(Motion::HalfPageUp, count),
                KeyCode::Char('f') => NormalAction::Motion(Motion::PageDown, count),
                KeyCode::Char('b') => NormalAction::Motion(Motion::PageUp, count),
                _ => NormalAction::Unhandled,
            };
        }

        if self.pending == PendingPrefix::G {
            self.pending = PendingPrefix::None;
            if matches!(key.code, KeyCode::Char('g')) {
                let line = self.count.take();
                return NormalAction::Motion(Motion::DocumentStart(line), 1);
            }
            self.clear();
            return NormalAction::Unhandled;
        }

        match key.code {
            KeyCode::Char('g') => {
                self.pending = PendingPrefix::G;
                NormalAction::Pending
            }
            KeyCode::Char('G') => {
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
            KeyCode::Home => {
                let count = self.take_count();
                NormalAction::Motion(Motion::LineStart, count)
            }
            KeyCode::Char('^') => {
                let count = self.take_count();
                NormalAction::Motion(Motion::LineFirstNonBlank, count)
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
            KeyCode::Char('w') => {
                let count = self.take_count();
                NormalAction::Motion(Motion::WordForward, count)
            }
            KeyCode::Char('W') => {
                let count = self.take_count();
                NormalAction::Motion(Motion::WordForwardBig, count)
            }
            KeyCode::Char('b') => {
                let count = self.take_count();
                NormalAction::Motion(Motion::WordBackward, count)
            }
            KeyCode::Char('B') => {
                let count = self.take_count();
                NormalAction::Motion(Motion::WordBackwardBig, count)
            }
            KeyCode::Char('e') => {
                let count = self.take_count();
                NormalAction::Motion(Motion::WordEnd, count)
            }
            KeyCode::Char('E') => {
                let count = self.take_count();
                NormalAction::Motion(Motion::WordEndBig, count)
            }
            KeyCode::Char('v') => {
                self.clear();
                NormalAction::ToggleVisual
            }
            KeyCode::Char('y') => {
                self.clear();
                NormalAction::Yank
            }
            KeyCode::Char('f') => {
                self.pending = PendingPrefix::Find {
                    direction: SearchDirection::Forward,
                    kind: FindKind::On,
                };
                NormalAction::Pending
            }
            KeyCode::Char('F') => {
                self.pending = PendingPrefix::Find {
                    direction: SearchDirection::Backward,
                    kind: FindKind::On,
                };
                NormalAction::Pending
            }
            KeyCode::Char('t') => {
                self.pending = PendingPrefix::Find {
                    direction: SearchDirection::Forward,
                    kind: FindKind::Till,
                };
                NormalAction::Pending
            }
            KeyCode::Char('T') => {
                self.pending = PendingPrefix::Find {
                    direction: SearchDirection::Backward,
                    kind: FindKind::Till,
                };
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
            KeyCode::Char('n') => {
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

    #[test]
    fn pending_g_does_not_swallow_digits_or_spurious_gg() {
        let mut parser = NormalKeyParser::default();
        // g, 3, j should not swallow 3j
        assert_eq!(parser.feed(&key(KeyCode::Char('g'))), NormalAction::Pending);
        assert_eq!(parser.feed(&key(KeyCode::Char('3'))), NormalAction::Pending);
        assert_eq!(
            parser.feed(&key(KeyCode::Char('j'))),
            NormalAction::Motion(Motion::Down, 3)
        );

        // g, 3, g should not jump to line 3
        assert_eq!(parser.feed(&key(KeyCode::Char('g'))), NormalAction::Pending);
        assert_eq!(parser.feed(&key(KeyCode::Char('3'))), NormalAction::Pending);
        assert_eq!(parser.feed(&key(KeyCode::Char('g'))), NormalAction::Pending);
        // Only a second 'g' completes 3gg
        assert_eq!(
            parser.feed(&key(KeyCode::Char('g'))),
            NormalAction::Motion(Motion::DocumentStart(Some(3)), 1)
        );

        // 3gg continues to work normally
        assert_eq!(parser.feed(&key(KeyCode::Char('3'))), NormalAction::Pending);
        assert_eq!(parser.feed(&key(KeyCode::Char('g'))), NormalAction::Pending);
        assert_eq!(
            parser.feed(&key(KeyCode::Char('g'))),
            NormalAction::Motion(Motion::DocumentStart(Some(3)), 1)
        );
    }

    #[test]
    fn pending_find_ctrl_cancels_and_alt_chars_unhandled() {
        let mut parser = NormalKeyParser::default();
        // f + Ctrl+c aborts instead of finding 'c'
        assert_eq!(parser.feed(&key(KeyCode::Char('f'))), NormalAction::Pending);
        assert_eq!(
            parser.feed(&KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            NormalAction::Unhandled
        );
        // Parser state is clean afterwards
        assert_eq!(
            parser.feed(&key(KeyCode::Char('j'))),
            NormalAction::Motion(Motion::Down, 1)
        );

        // f + Alt+x also aborts
        assert_eq!(parser.feed(&key(KeyCode::Char('f'))), NormalAction::Pending);
        assert_eq!(
            parser.feed(&KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT)),
            NormalAction::Unhandled
        );

        // g + Alt+g does not trigger gg
        assert_eq!(parser.feed(&key(KeyCode::Char('g'))), NormalAction::Pending);
        assert_eq!(
            parser.feed(&KeyEvent::new(KeyCode::Char('g'), KeyModifiers::ALT)),
            NormalAction::Unhandled
        );

        // Alt+char motions are unhandled across all character bindings
        for ch in [
            'h', 'j', 'k', 'l', '^', '$', 'W', 'B', 'E', 'F', 'T', '{', '}', '/', '?', 'N',
        ] {
            assert_eq!(
                parser.feed(&KeyEvent::new(KeyCode::Char(ch), KeyModifiers::ALT)),
                NormalAction::Unhandled,
                "Alt+{ch} should be unhandled"
            );
        }
    }

    #[test]
    fn is_pending_and_has_pending_find_reflect_parser_state() {
        let mut parser = NormalKeyParser::default();
        assert!(!parser.is_pending());
        assert!(!parser.has_pending_find());

        // Count alone is pending, not find
        assert_eq!(parser.feed(&key(KeyCode::Char('3'))), NormalAction::Pending);
        assert!(parser.is_pending());
        assert!(!parser.has_pending_find());

        // `g` prefix is pending, not find
        assert_eq!(parser.feed(&key(KeyCode::Char('g'))), NormalAction::Pending);
        assert!(parser.is_pending());
        assert!(!parser.has_pending_find());
        assert_eq!(
            parser.feed(&key(KeyCode::Char('g'))),
            NormalAction::Motion(Motion::DocumentStart(Some(3)), 1)
        );
        assert!(!parser.is_pending());
        assert!(!parser.has_pending_find());

        // Each find prefix sets both is_pending and has_pending_find
        for prefix in ['f', 'F', 't', 'T'] {
            assert_eq!(
                parser.feed(&key(KeyCode::Char(prefix))),
                NormalAction::Pending
            );
            assert!(parser.is_pending());
            assert!(parser.has_pending_find());
            let _ = parser.feed(&key(KeyCode::Char('x')));
            assert!(!parser.is_pending());
            assert!(!parser.has_pending_find());
        }
    }
}
