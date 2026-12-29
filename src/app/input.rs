use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Color;

use crate::{
    theme,
    view::{NormalAction, NormalKeyParser},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OperatorContext {
    Normal,
    Visual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PendingOperator {
    Delete,
    Yank,
    NextBracket,
    PrevBracket,
    Leader,
    LeaderLsp,
    Goto { count: Option<usize> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EditorInputAction {
    None,
    RequestHover,
    ToggleExplorer,
    RequestCodeActions,
    RequestFormatting,
    CloseTab,
    GotoDefinition,
    NextTab,
    PrevTab,
    DeleteLine,
    YankLine,
    NextDiagnostic,
    PrevDiagnostic,
    NextError,
    PrevError,
    GotoLine { count: Option<usize> },
    JumpBack(usize),
    JumpForward(usize),
    Normal(NormalAction),
}

pub(super) fn has_ctrl_or_alt(key: &KeyEvent) -> bool {
    key.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

pub(super) fn is_hover_key(key: &KeyEvent) -> bool {
    !has_ctrl_or_alt(key)
        && (matches!(key.code, KeyCode::Char('K'))
            || (matches!(key.code, KeyCode::Char('k'))
                && key.modifiers.contains(KeyModifiers::SHIFT)))
}

fn pending_operator_hint(op: PendingOperator) -> (&'static str, Color) {
    match op {
        PendingOperator::Leader => (
            "<Space> ... (e) explorer / (l) lsp / (c) close tab",
            theme::YELLOW,
        ),
        PendingOperator::Goto { .. } => (
            "g ... (d) definition / (t) next tab / (T) previous tab",
            theme::YELLOW,
        ),
        PendingOperator::LeaderLsp => ("<Space>l ... (a) actions / (f) format", theme::YELLOW),
        PendingOperator::Delete => ("d ... (d) delete line", theme::YELLOW),
        PendingOperator::Yank => ("y ... (y) yank line", theme::YELLOW),
        PendingOperator::NextBracket => {
            ("] ... (d) next diagnostic / (e) next error", theme::YELLOW)
        }
        PendingOperator::PrevBracket => (
            "[ ... (d) previous diagnostic / (e) previous error",
            theme::YELLOW,
        ),
    }
}

/// Parses Normal- and Visual-mode key sequences, keeping prefix ordering
/// (`f`/`F`/`t`/`T` targets checked before `<Space>`, `g`, and hover) and
/// pending operator state strictly encapsulated.
#[derive(Debug, Default)]
pub(super) struct EditorInputParser {
    inner: NormalKeyParser,
    pending_operator: Option<PendingOperator>,
}

impl EditorInputParser {
    #[must_use]
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn clear(&mut self) {
        self.inner.clear();
        self.pending_operator = None;
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn pending_operator(&self) -> Option<PendingOperator> {
        self.pending_operator
    }

    #[must_use]
    pub(super) fn pending_hint(&self) -> Option<(&'static str, Color)> {
        self.pending_operator.map(pending_operator_hint)
    }

    pub(super) fn feed(&mut self, key: &KeyEvent, ctx: OperatorContext) -> EditorInputAction {
        if let Some(op) = self.pending_operator.take() {
            return self.resolve_pending_operator(op, key, ctx);
        }

        // Find targets must be checked before intercepting leader, goto, or hover keys
        // so `f `, `fg`, and `fK` complete their find motion instead of hijacking it.
        let pending_find = self.inner.has_pending_find();
        if !pending_find && key.modifiers.is_empty() && key.code == KeyCode::Char(' ') {
            self.inner.clear();
            self.pending_operator = Some(PendingOperator::Leader);
            return EditorInputAction::None;
        }
        if !pending_find && key.modifiers.is_empty() && key.code == KeyCode::Char('g') {
            let count = self.inner.take_pending_count();
            self.pending_operator = Some(PendingOperator::Goto { count });
            return EditorInputAction::None;
        }
        if ctx == OperatorContext::Normal && !pending_find && is_hover_key(key) {
            self.inner.clear();
            return EditorInputAction::RequestHover;
        }
        if !pending_find {
            let is_jump_back =
                key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('o');
            let is_jump_forward = (key.modifiers == KeyModifiers::CONTROL
                && key.code == KeyCode::Char('i'))
                || (key.modifiers.is_empty() && key.code == KeyCode::Tab);
            if is_jump_back || is_jump_forward {
                let count = self.inner.take_pending_count().unwrap_or(1).max(1);
                return if ctx == OperatorContext::Normal {
                    if is_jump_back {
                        EditorInputAction::JumpBack(count)
                    } else {
                        EditorInputAction::JumpForward(count)
                    }
                } else {
                    EditorInputAction::Normal(NormalAction::Unhandled)
                };
            }
        }

        match self.inner.feed(key) {
            NormalAction::Yank if ctx == OperatorContext::Normal => {
                self.pending_operator = Some(PendingOperator::Yank);
                EditorInputAction::None
            }
            NormalAction::Unhandled if ctx == OperatorContext::Normal && !has_ctrl_or_alt(key) => {
                match key.code {
                    KeyCode::Char('d') => {
                        self.pending_operator = Some(PendingOperator::Delete);
                        EditorInputAction::None
                    }
                    KeyCode::Char(']') => {
                        self.pending_operator = Some(PendingOperator::NextBracket);
                        EditorInputAction::None
                    }
                    KeyCode::Char('[') => {
                        self.pending_operator = Some(PendingOperator::PrevBracket);
                        EditorInputAction::None
                    }
                    _ => EditorInputAction::Normal(NormalAction::Unhandled),
                }
            }
            action => EditorInputAction::Normal(action),
        }
    }

    fn resolve_pending_operator(
        &mut self,
        op: PendingOperator,
        key: &KeyEvent,
        ctx: OperatorContext,
    ) -> EditorInputAction {
        let plain = !has_ctrl_or_alt(key);
        match (op, key.code) {
            (PendingOperator::Delete, KeyCode::Char('d'))
                if plain && ctx == OperatorContext::Normal =>
            {
                EditorInputAction::DeleteLine
            }
            (PendingOperator::Yank, KeyCode::Char('y'))
                if plain && ctx == OperatorContext::Normal =>
            {
                EditorInputAction::YankLine
            }
            (PendingOperator::NextBracket, KeyCode::Char('d'))
                if plain && ctx == OperatorContext::Normal =>
            {
                EditorInputAction::NextDiagnostic
            }
            (PendingOperator::PrevBracket, KeyCode::Char('d'))
                if plain && ctx == OperatorContext::Normal =>
            {
                EditorInputAction::PrevDiagnostic
            }
            (PendingOperator::NextBracket, KeyCode::Char('e'))
                if plain && ctx == OperatorContext::Normal =>
            {
                EditorInputAction::NextError
            }
            (PendingOperator::PrevBracket, KeyCode::Char('e'))
                if plain && ctx == OperatorContext::Normal =>
            {
                EditorInputAction::PrevError
            }
            (PendingOperator::Leader, KeyCode::Char('l')) if plain => {
                self.pending_operator = Some(PendingOperator::LeaderLsp);
                EditorInputAction::None
            }
            (PendingOperator::Leader, KeyCode::Char('e')) if plain => {
                EditorInputAction::ToggleExplorer
            }
            (PendingOperator::Leader, KeyCode::Char('c')) if plain => EditorInputAction::CloseTab,
            (PendingOperator::LeaderLsp, KeyCode::Char('a')) if plain => {
                EditorInputAction::RequestCodeActions
            }
            (PendingOperator::LeaderLsp, KeyCode::Char('f')) if plain => {
                EditorInputAction::RequestFormatting
            }
            (PendingOperator::Goto { .. }, KeyCode::Char('d')) if plain => {
                EditorInputAction::GotoDefinition
            }
            (PendingOperator::Goto { count }, KeyCode::Char('g')) if key.modifiers.is_empty() => {
                EditorInputAction::GotoLine { count }
            }
            (PendingOperator::Goto { .. }, KeyCode::Char('t')) if plain => {
                EditorInputAction::NextTab
            }
            (PendingOperator::Goto { .. }, KeyCode::Char('T')) if plain => {
                EditorInputAction::PrevTab
            }
            _ => {
                self.clear();
                EditorInputAction::None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::Motion;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn key_mod(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn find_targets_are_not_hijacked_by_goto_leader_hover_or_operators() {
        let mut parser = EditorInputParser::new();

        // `f ` completes find-char instead of entering Leader.
        assert_eq!(
            parser.feed(&key(KeyCode::Char('f')), OperatorContext::Normal),
            EditorInputAction::Normal(NormalAction::Pending)
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char(' ')), OperatorContext::Normal),
            EditorInputAction::Normal(NormalAction::Motion(
                Motion::FindChar {
                    ch: ' ',
                    forward: true,
                    till: false,
                },
                1
            ))
        );
        assert_eq!(parser.pending_operator(), None);

        // `fg` completes find-char instead of entering Goto.
        assert_eq!(
            parser.feed(&key(KeyCode::Char('f')), OperatorContext::Normal),
            EditorInputAction::Normal(NormalAction::Pending)
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('g')), OperatorContext::Normal),
            EditorInputAction::Normal(NormalAction::Motion(
                Motion::FindChar {
                    ch: 'g',
                    forward: true,
                    till: false,
                },
                1
            ))
        );
        assert_eq!(parser.pending_operator(), None);

        // `fK` completes find-char instead of requesting hover.
        assert_eq!(
            parser.feed(&key(KeyCode::Char('f')), OperatorContext::Normal),
            EditorInputAction::Normal(NormalAction::Pending)
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('K')), OperatorContext::Normal),
            EditorInputAction::Normal(NormalAction::Motion(
                Motion::FindChar {
                    ch: 'K',
                    forward: true,
                    till: false,
                },
                1
            ))
        );
        assert_eq!(parser.pending_operator(), None);

        // `2fd`, `fy`, `f]`, `f[` stay find motions and never enter operators.
        assert_eq!(
            parser.feed(&key(KeyCode::Char('2')), OperatorContext::Normal),
            EditorInputAction::Normal(NormalAction::Pending)
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('f')), OperatorContext::Normal),
            EditorInputAction::Normal(NormalAction::Pending)
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('d')), OperatorContext::Normal),
            EditorInputAction::Normal(NormalAction::Motion(
                Motion::FindChar {
                    ch: 'd',
                    forward: true,
                    till: false,
                },
                2
            ))
        );
        assert_eq!(parser.pending_operator(), None);
        for target in ['y', ']', '['] {
            let _ = parser.feed(&key(KeyCode::Char('f')), OperatorContext::Normal);
            assert_eq!(
                parser.feed(&key(KeyCode::Char(target)), OperatorContext::Normal),
                EditorInputAction::Normal(NormalAction::Motion(
                    Motion::FindChar {
                        ch: target,
                        forward: true,
                        till: false,
                    },
                    1
                ))
            );
            assert_eq!(parser.pending_operator(), None);
        }
    }

    #[test]
    fn goto_sequences_preserve_and_consume_counts() {
        let mut parser = EditorInputParser::new();

        // `2gg`
        assert_eq!(
            parser.feed(&key(KeyCode::Char('2')), OperatorContext::Normal),
            EditorInputAction::Normal(NormalAction::Pending)
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('g')), OperatorContext::Normal),
            EditorInputAction::None
        );
        assert_eq!(
            parser.pending_operator(),
            Some(PendingOperator::Goto { count: Some(2) })
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('g')), OperatorContext::Normal),
            EditorInputAction::GotoLine { count: Some(2) }
        );
        assert_eq!(parser.pending_operator(), None);

        // Subsequent `j` has count 1 (count was consumed).
        assert_eq!(
            parser.feed(&key(KeyCode::Char('j')), OperatorContext::Normal),
            EditorInputAction::Normal(NormalAction::Motion(Motion::Down, 1))
        );

        // `gg`
        assert_eq!(
            parser.feed(&key(KeyCode::Char('g')), OperatorContext::Normal),
            EditorInputAction::None
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('g')), OperatorContext::Normal),
            EditorInputAction::GotoLine { count: None }
        );

        // `gd`, `gt`, `gT`
        assert_eq!(
            parser.feed(&key(KeyCode::Char('g')), OperatorContext::Normal),
            EditorInputAction::None
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('d')), OperatorContext::Normal),
            EditorInputAction::GotoDefinition
        );

        assert_eq!(
            parser.feed(&key(KeyCode::Char('g')), OperatorContext::Normal),
            EditorInputAction::None
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('t')), OperatorContext::Normal),
            EditorInputAction::NextTab
        );

        assert_eq!(
            parser.feed(&key(KeyCode::Char('g')), OperatorContext::Normal),
            EditorInputAction::None
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('T')), OperatorContext::Normal),
            EditorInputAction::PrevTab
        );

        // `Ctrl+g` and `Alt+g` do not enter Goto.
        assert_eq!(
            parser.feed(
                &key_mod(KeyCode::Char('g'), KeyModifiers::CONTROL),
                OperatorContext::Normal
            ),
            EditorInputAction::Normal(NormalAction::Unhandled)
        );
        assert_eq!(parser.pending_operator(), None);
        assert_eq!(
            parser.feed(
                &key_mod(KeyCode::Char('g'), KeyModifiers::ALT),
                OperatorContext::Normal
            ),
            EditorInputAction::Normal(NormalAction::Unhandled)
        );
        assert_eq!(parser.pending_operator(), None);
    }

    #[test]
    fn leader_sequences_dispatch_expected_actions() {
        let mut parser = EditorInputParser::new();

        // <Space>e
        assert_eq!(
            parser.feed(&key(KeyCode::Char(' ')), OperatorContext::Normal),
            EditorInputAction::None
        );
        assert_eq!(parser.pending_operator(), Some(PendingOperator::Leader));
        assert!(parser.pending_hint().is_some());
        assert_eq!(
            parser.feed(&key(KeyCode::Char('e')), OperatorContext::Normal),
            EditorInputAction::ToggleExplorer
        );
        assert_eq!(parser.pending_operator(), None);

        // <Space>la
        assert_eq!(
            parser.feed(&key(KeyCode::Char(' ')), OperatorContext::Normal),
            EditorInputAction::None
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('l')), OperatorContext::Normal),
            EditorInputAction::None
        );
        assert_eq!(parser.pending_operator(), Some(PendingOperator::LeaderLsp));
        assert_eq!(
            parser.feed(&key(KeyCode::Char('a')), OperatorContext::Normal),
            EditorInputAction::RequestCodeActions
        );
        assert_eq!(parser.pending_operator(), None);

        // <Space>lf
        assert_eq!(
            parser.feed(&key(KeyCode::Char(' ')), OperatorContext::Normal),
            EditorInputAction::None
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('l')), OperatorContext::Normal),
            EditorInputAction::None
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('f')), OperatorContext::Normal),
            EditorInputAction::RequestFormatting
        );
        assert_eq!(parser.pending_operator(), None);

        // <Space>c
        assert_eq!(
            parser.feed(&key(KeyCode::Char(' ')), OperatorContext::Normal),
            EditorInputAction::None
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('c')), OperatorContext::Normal),
            EditorInputAction::CloseTab
        );
        assert_eq!(parser.pending_operator(), None);
    }

    #[test]
    fn normal_mode_operators_and_hover() {
        let mut parser = EditorInputParser::new();

        // dd
        assert_eq!(
            parser.feed(&key(KeyCode::Char('d')), OperatorContext::Normal),
            EditorInputAction::None
        );
        assert_eq!(parser.pending_operator(), Some(PendingOperator::Delete));
        assert_eq!(
            parser.feed(&key(KeyCode::Char('d')), OperatorContext::Normal),
            EditorInputAction::DeleteLine
        );

        // yy
        assert_eq!(
            parser.feed(&key(KeyCode::Char('y')), OperatorContext::Normal),
            EditorInputAction::None
        );
        assert_eq!(parser.pending_operator(), Some(PendingOperator::Yank));
        assert_eq!(
            parser.feed(&key(KeyCode::Char('y')), OperatorContext::Normal),
            EditorInputAction::YankLine
        );

        // ]d
        assert_eq!(
            parser.feed(&key(KeyCode::Char(']')), OperatorContext::Normal),
            EditorInputAction::None
        );
        assert_eq!(
            parser.pending_operator(),
            Some(PendingOperator::NextBracket)
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('d')), OperatorContext::Normal),
            EditorInputAction::NextDiagnostic
        );

        // [d
        assert_eq!(
            parser.feed(&key(KeyCode::Char('[')), OperatorContext::Normal),
            EditorInputAction::None
        );
        assert_eq!(
            parser.pending_operator(),
            Some(PendingOperator::PrevBracket)
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('d')), OperatorContext::Normal),
            EditorInputAction::PrevDiagnostic
        );

        // ]e
        assert_eq!(
            parser.feed(&key(KeyCode::Char(']')), OperatorContext::Normal),
            EditorInputAction::None
        );
        assert_eq!(
            parser.pending_operator(),
            Some(PendingOperator::NextBracket)
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('e')), OperatorContext::Normal),
            EditorInputAction::NextError
        );

        // [e
        assert_eq!(
            parser.feed(&key(KeyCode::Char('[')), OperatorContext::Normal),
            EditorInputAction::None
        );
        assert_eq!(
            parser.pending_operator(),
            Some(PendingOperator::PrevBracket)
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('e')), OperatorContext::Normal),
            EditorInputAction::PrevError
        );

        // K and Shift+k request hover in Normal mode.
        assert_eq!(
            parser.feed(&key(KeyCode::Char('K')), OperatorContext::Normal),
            EditorInputAction::RequestHover
        );
        assert_eq!(
            parser.feed(
                &key_mod(KeyCode::Char('k'), KeyModifiers::SHIFT),
                OperatorContext::Normal
            ),
            EditorInputAction::RequestHover
        );
    }

    #[test]
    fn visual_mode_does_not_enter_normal_only_operators_or_hover() {
        let mut parser = EditorInputParser::new();

        // `d`, `]`, `[`, `K` pass through as unhandled in Visual mode.
        for ch in ['d', ']', '[', 'K'] {
            assert_eq!(
                parser.feed(&key(KeyCode::Char(ch)), OperatorContext::Visual),
                EditorInputAction::Normal(NormalAction::Unhandled),
                "Visual {ch:?} must not enter a Normal-only operator"
            );
            assert_eq!(parser.pending_operator(), None);
        }

        // `y` returns NormalAction::Yank immediately instead of entering PendingOperator::Yank.
        assert_eq!(
            parser.feed(&key(KeyCode::Char('y')), OperatorContext::Visual),
            EditorInputAction::Normal(NormalAction::Yank)
        );
        assert_eq!(parser.pending_operator(), None);

        // Leader and Goto sequences remain available in Visual mode.
        assert_eq!(
            parser.feed(&key(KeyCode::Char(' ')), OperatorContext::Visual),
            EditorInputAction::None
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('e')), OperatorContext::Visual),
            EditorInputAction::ToggleExplorer
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('g')), OperatorContext::Visual),
            EditorInputAction::None
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('d')), OperatorContext::Visual),
            EditorInputAction::GotoDefinition
        );
    }

    #[test]
    fn cancel_invalid_second_key_and_clear_reset_state_atomically() {
        let mut parser = EditorInputParser::new();

        // Esc cancels pending operator without leaving stale state.
        assert_eq!(
            parser.feed(&key(KeyCode::Char(' ')), OperatorContext::Normal),
            EditorInputAction::None
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Esc), OperatorContext::Normal),
            EditorInputAction::None
        );
        assert_eq!(parser.pending_operator(), None);
        assert_eq!(parser.pending_hint(), None);

        // Invalid second key after <Space>l resets cleanly.
        let _ = parser.feed(&key(KeyCode::Char(' ')), OperatorContext::Normal);
        let _ = parser.feed(&key(KeyCode::Char('l')), OperatorContext::Normal);
        assert_eq!(parser.pending_operator(), Some(PendingOperator::LeaderLsp));
        assert_eq!(
            parser.feed(&key(KeyCode::Char('x')), OperatorContext::Normal),
            EditorInputAction::None
        );
        assert_eq!(parser.pending_operator(), None);

        // Invalid second key after counted `3g` resets pending Goto cleanly.
        let _ = parser.feed(&key(KeyCode::Char('3')), OperatorContext::Normal);
        let _ = parser.feed(&key(KeyCode::Char('g')), OperatorContext::Normal);
        assert_eq!(
            parser.feed(&key(KeyCode::Char('x')), OperatorContext::Normal),
            EditorInputAction::None
        );
        assert_eq!(parser.pending_operator(), None);
        let _ = parser.feed(&key(KeyCode::Char('g')), OperatorContext::Normal);
        assert_eq!(
            parser.feed(&key(KeyCode::Char('g')), OperatorContext::Normal),
            EditorInputAction::GotoLine { count: None }
        );

        // clear() resets pending find and pending operator atomically.
        let _ = parser.feed(&key(KeyCode::Char('5')), OperatorContext::Normal);
        let _ = parser.feed(&key(KeyCode::Char('g')), OperatorContext::Normal);
        assert_eq!(
            parser.pending_operator(),
            Some(PendingOperator::Goto { count: Some(5) })
        );
        parser.clear();
        assert_eq!(parser.pending_operator(), None);
        assert_eq!(parser.pending_hint(), None);
        let _ = parser.feed(&key(KeyCode::Char('g')), OperatorContext::Normal);
        assert_eq!(
            parser.feed(&key(KeyCode::Char('g')), OperatorContext::Normal),
            EditorInputAction::GotoLine { count: None }
        );

        let _ = parser.feed(&key(KeyCode::Char('f')), OperatorContext::Normal);
        parser.clear();
        assert_eq!(
            parser.feed(&key(KeyCode::Char('g')), OperatorContext::Normal),
            EditorInputAction::None
        );
        assert_eq!(
            parser.pending_operator(),
            Some(PendingOperator::Goto { count: None })
        );

        // Esc with no pending operator forwards Cancel.
        parser.clear();
        assert_eq!(
            parser.feed(&key(KeyCode::Esc), OperatorContext::Normal),
            EditorInputAction::Normal(NormalAction::Cancel)
        );
    }

    #[test]
    fn pending_hint_reports_active_operator_only() {
        let mut parser = EditorInputParser::new();
        assert_eq!(parser.pending_hint(), None);

        let prefixes: &[(KeyCode, &str)] = &[
            (KeyCode::Char(' '), "<Space>"),
            (KeyCode::Char('g'), "g ..."),
            (KeyCode::Char('d'), "d ..."),
            (KeyCode::Char('y'), "y ..."),
            (KeyCode::Char(']'), "] ..."),
            (KeyCode::Char('['), "[ ..."),
        ];
        for &(code, expected_prefix) in prefixes {
            parser.clear();
            let _ = parser.feed(&key(code), OperatorContext::Normal);
            let (text, color) = parser.pending_hint().expect("expected pending hint");
            assert!(
                text.starts_with(expected_prefix),
                "expected hint for {code:?} to start with {expected_prefix:?}, got {text:?}"
            );
            assert_eq!(color, theme::YELLOW);
        }

        parser.clear();
        let _ = parser.feed(&key(KeyCode::Char(' ')), OperatorContext::Normal);
        let _ = parser.feed(&key(KeyCode::Char('l')), OperatorContext::Normal);
        let (text, color) = parser.pending_hint().expect("expected LeaderLsp hint");
        assert!(text.starts_with("<Space>l"));
        assert_eq!(color, theme::YELLOW);
    }

    #[test]
    fn jumplist_keys_parse_counts_and_respect_context_and_modifiers() {
        let mut parser = EditorInputParser::new();

        // Plain Ctrl-o, Ctrl-i, and Tab in Normal mode.
        assert_eq!(
            parser.feed(
                &key_mod(KeyCode::Char('o'), KeyModifiers::CONTROL),
                OperatorContext::Normal
            ),
            EditorInputAction::JumpBack(1)
        );
        assert_eq!(
            parser.feed(
                &key_mod(KeyCode::Char('i'), KeyModifiers::CONTROL),
                OperatorContext::Normal
            ),
            EditorInputAction::JumpForward(1)
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Tab), OperatorContext::Normal),
            EditorInputAction::JumpForward(1)
        );

        // Numeric counts are consumed.
        assert_eq!(
            parser.feed(&key(KeyCode::Char('3')), OperatorContext::Normal),
            EditorInputAction::Normal(NormalAction::Pending)
        );
        assert_eq!(
            parser.feed(
                &key_mod(KeyCode::Char('o'), KeyModifiers::CONTROL),
                OperatorContext::Normal
            ),
            EditorInputAction::JumpBack(3)
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('2')), OperatorContext::Normal),
            EditorInputAction::Normal(NormalAction::Pending)
        );
        assert_eq!(
            parser.feed(
                &key_mod(KeyCode::Char('i'), KeyModifiers::CONTROL),
                OperatorContext::Normal
            ),
            EditorInputAction::JumpForward(2)
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Char('2')), OperatorContext::Normal),
            EditorInputAction::Normal(NormalAction::Pending)
        );
        assert_eq!(
            parser.feed(&key(KeyCode::Tab), OperatorContext::Normal),
            EditorInputAction::JumpForward(2)
        );

        // Visual mode ignores Ctrl-o, Ctrl-i, and Tab (and clears any pending count).
        for ev in [
            key_mod(KeyCode::Char('o'), KeyModifiers::CONTROL),
            key_mod(KeyCode::Char('i'), KeyModifiers::CONTROL),
            key(KeyCode::Tab),
        ] {
            parser.clear();
            let _ = parser.feed(&key(KeyCode::Char('2')), OperatorContext::Visual);
            assert_eq!(
                parser.feed(&ev, OperatorContext::Visual),
                EditorInputAction::Normal(NormalAction::Unhandled),
                "visual mode should ignore {ev:?}"
            );
            assert_eq!(
                parser.feed(&key(KeyCode::Char('l')), OperatorContext::Visual),
                EditorInputAction::Normal(NormalAction::Motion(Motion::Right, 1)),
                "pending count should be cleared after visual {ev:?}"
            );
        }

        // Pending find does not trigger jumps.
        for ev in [
            key_mod(KeyCode::Char('o'), KeyModifiers::CONTROL),
            key_mod(KeyCode::Char('i'), KeyModifiers::CONTROL),
            key(KeyCode::Tab),
        ] {
            parser.clear();
            assert_eq!(
                parser.feed(&key(KeyCode::Char('f')), OperatorContext::Normal),
                EditorInputAction::Normal(NormalAction::Pending)
            );
            let action = parser.feed(&ev, OperatorContext::Normal);
            assert!(
                !matches!(
                    action,
                    EditorInputAction::JumpBack(_) | EditorInputAction::JumpForward(_)
                ),
                "pending find should not trigger jump for {ev:?}, got {action:?}"
            );
        }

        // Pending operators do not trigger jumps.
        for (prefix, ev) in [
            (
                KeyCode::Char('g'),
                key_mod(KeyCode::Char('o'), KeyModifiers::CONTROL),
            ),
            (KeyCode::Char('d'), key(KeyCode::Tab)),
            (
                KeyCode::Char(' '),
                key_mod(KeyCode::Char('i'), KeyModifiers::CONTROL),
            ),
        ] {
            parser.clear();
            assert_eq!(
                parser.feed(&key(prefix), OperatorContext::Normal),
                EditorInputAction::None
            );
            assert_eq!(
                parser.feed(&ev, OperatorContext::Normal),
                EditorInputAction::None,
                "pending operator {prefix:?} should cancel on {ev:?}"
            );
            assert_eq!(parser.pending_operator(), None);
        }

        // Modified variants do not trigger jumps.
        for ev in [
            key_mod(KeyCode::Tab, KeyModifiers::ALT),
            key_mod(KeyCode::Tab, KeyModifiers::CONTROL),
            key_mod(KeyCode::BackTab, KeyModifiers::SHIFT),
            key_mod(
                KeyCode::Char('o'),
                KeyModifiers::CONTROL | KeyModifiers::ALT,
            ),
            key_mod(
                KeyCode::Char('O'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
        ] {
            parser.clear();
            let action = parser.feed(&ev, OperatorContext::Normal);
            assert!(
                !matches!(
                    action,
                    EditorInputAction::JumpBack(_) | EditorInputAction::JumpForward(_)
                ),
                "modified key {ev:?} should not trigger jump, got {action:?}"
            );
        }
    }
}
