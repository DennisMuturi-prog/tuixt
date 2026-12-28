use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use gen_lsp_types::{CodeAction, CodeActionKind, CodeActionResponse, Command, MessageType};
use ratatui::{
    Frame,
    layout::{Alignment, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, List, ListItem, Paragraph},
};

use super::{
    App,
    editing::{POPUP_MAX_VISIBLE, clamp_popup_scroll},
};
use crate::{lsp::LspRequestKind, text::fast_str_width, theme};

/// Whether the popup is waiting on initial code-action fetch or resolving a selected action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CodeActionPendingKind {
    Fetching,
    Resolving,
}

/// Whether the language server currently reports active background work (e.g. indexing).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LspActivity {
    Idle,
    Indexing,
}

/// Whether the editor mode currently permits opening the code-action menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MenuAvailability {
    Allowed,
    Blocked,
}

/// Result of handling a `textDocument/codeAction` response.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum CodeActionReceiveOutcome {
    Opened,
    ClosedWithStatus {
        message: &'static str,
        severity: MessageType,
    },
    Closed,
    Ignored,
}

/// Result of handling a `codeAction/resolve` response.
#[derive(Debug)]
pub(super) enum CodeActionResolveOutcome {
    Execute(Box<CodeAction>),
    StaleVersion,
    Ignored,
}

/// Action selected by the user from an open code-action list.
#[derive(Debug)]
pub(super) enum CodeActionSelection {
    ExecuteAction(Box<CodeAction>),
    ExecuteCommand(Box<Command>),
    Resolve(Box<CodeAction>),
    Disabled(String),
    StaleVersion,
    None,
}

/// Outcome of routing a key event to the code-action menu.
#[derive(Debug)]
pub(super) enum CodeActionKeyOutcome {
    None,
    Close,
    CancelPending(LspRequestKind),
    Select(CodeActionSelection),
}

#[derive(Default)]
enum CodeActionUiState {
    #[default]
    Closed,
    Pending {
        version: i32,
        kind: CodeActionPendingKind,
    },
    Open(CodeActionList),
}

struct CodeActionList {
    actions: Vec<CodeActionResponse>,
    selected: usize,
    scroll_offset: usize,
    version: i32,
}

impl CodeActionList {
    fn move_selection_down(&mut self) {
        let len = self.actions.len();
        if len > 0 {
            self.selected = (self.selected + 1) % len;
            clamp_popup_scroll(self.selected, &mut self.scroll_offset, POPUP_MAX_VISIBLE);
        }
    }

    fn move_selection_up(&mut self) {
        let len = self.actions.len();
        if len > 0 {
            self.selected = if self.selected == 0 {
                len - 1
            } else {
                self.selected - 1
            };
            clamp_popup_scroll(self.selected, &mut self.scroll_offset, POPUP_MAX_VISIBLE);
        }
    }
}

/// Self-contained state machine, input handler, and renderer for the LSP code-action popup.
#[derive(Default)]
pub(super) struct CodeActionMenu {
    state: CodeActionUiState,
}

impl CodeActionMenu {
    #[must_use]
    pub(super) fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub(super) fn is_active(&self) -> bool {
        !matches!(self.state, CodeActionUiState::Closed)
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn is_open(&self) -> bool {
        matches!(self.state, CodeActionUiState::Open(_))
    }

    #[must_use]
    pub(super) fn pending_kind(&self) -> Option<CodeActionPendingKind> {
        match self.state {
            CodeActionUiState::Pending { kind, .. } => Some(kind),
            CodeActionUiState::Closed | CodeActionUiState::Open(_) => None,
        }
    }

    #[must_use]
    pub(super) fn is_resolving(&self) -> bool {
        matches!(
            self.state,
            CodeActionUiState::Pending {
                kind: CodeActionPendingKind::Resolving,
                ..
            }
        )
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn selected_index(&self) -> Option<usize> {
        match self.state {
            CodeActionUiState::Open(ref list) => Some(list.selected),
            CodeActionUiState::Closed | CodeActionUiState::Pending { .. } => None,
        }
    }

    #[must_use]
    pub(super) fn footer_hint(&self) -> (&'static str, Color) {
        match self.state {
            CodeActionUiState::Open(_) => (
                "(j/k/↑/↓) select / (Enter) apply / (Esc) close",
                theme::PURPLE,
            ),
            CodeActionUiState::Pending { .. } => ("(Esc) cancel", theme::YELLOW),
            CodeActionUiState::Closed => ("", theme::ACCENT),
        }
    }

    pub(super) fn begin_fetch(&mut self, version: i32) {
        self.state = CodeActionUiState::Pending {
            version,
            kind: CodeActionPendingKind::Fetching,
        };
    }

    pub(super) fn begin_resolve(&mut self, version: i32) {
        self.state = CodeActionUiState::Pending {
            version,
            kind: CodeActionPendingKind::Resolving,
        };
    }

    /// Closes the menu, returning `true` if it was previously open or pending.
    pub(super) fn close(&mut self) -> bool {
        !matches!(
            std::mem::replace(&mut self.state, CodeActionUiState::Closed),
            CodeActionUiState::Closed
        )
    }

    /// Closes the menu and returns the in-flight LSP request kind to cancel, if any.
    pub(super) fn close_returning_cancel(&mut self) -> Option<LspRequestKind> {
        match std::mem::replace(&mut self.state, CodeActionUiState::Closed) {
            CodeActionUiState::Pending {
                kind: CodeActionPendingKind::Fetching,
                ..
            } => Some(LspRequestKind::CodeAction),
            CodeActionUiState::Pending {
                kind: CodeActionPendingKind::Resolving,
                ..
            } => Some(LspRequestKind::CodeActionResolve),
            CodeActionUiState::Open(_) | CodeActionUiState::Closed => None,
        }
    }

    pub(super) fn on_actions_received(
        &mut self,
        actions: Vec<CodeActionResponse>,
        current_version: i32,
        lsp_activity: LspActivity,
        availability: MenuAvailability,
    ) -> CodeActionReceiveOutcome {
        let CodeActionUiState::Pending {
            version: pending_version,
            kind: CodeActionPendingKind::Fetching,
        } = self.state
        else {
            return CodeActionReceiveOutcome::Ignored;
        };
        if pending_version != current_version || availability == MenuAvailability::Blocked {
            self.state = CodeActionUiState::Closed;
            return CodeActionReceiveOutcome::Closed;
        }
        if actions.is_empty() {
            self.state = CodeActionUiState::Closed;
            let message = match lsp_activity {
                LspActivity::Idle => "No code actions available",
                LspActivity::Indexing => "No code actions yet (LSP still indexing...)",
            };
            return CodeActionReceiveOutcome::ClosedWithStatus {
                message,
                severity: MessageType::Info,
            };
        }
        let selected = actions
            .iter()
            .position(|a| code_action_disabled_reason(a).is_none())
            .unwrap_or(0);
        self.state = CodeActionUiState::Open(CodeActionList {
            actions,
            selected,
            scroll_offset: 0,
            version: pending_version,
        });
        CodeActionReceiveOutcome::Opened
    }

    pub(super) fn on_resolved(
        &mut self,
        action: CodeAction,
        current_version: i32,
    ) -> CodeActionResolveOutcome {
        let CodeActionUiState::Pending {
            version: pending_version,
            kind: CodeActionPendingKind::Resolving,
        } = self.state
        else {
            return CodeActionResolveOutcome::Ignored;
        };
        self.state = CodeActionUiState::Closed;
        if pending_version != current_version {
            return CodeActionResolveOutcome::StaleVersion;
        }
        CodeActionResolveOutcome::Execute(Box::new(action))
    }

    pub(super) fn select_current(&mut self, current_version: i32) -> CodeActionSelection {
        let old = std::mem::replace(&mut self.state, CodeActionUiState::Closed);
        let CodeActionUiState::Open(list) = old else {
            return CodeActionSelection::None;
        };
        if list.version != current_version {
            return CodeActionSelection::StaleVersion;
        }
        let Some(action) = list.actions.into_iter().nth(list.selected) else {
            return CodeActionSelection::None;
        };
        if let Some(reason) = code_action_disabled_reason(&action) {
            return CodeActionSelection::Disabled(format!("Action disabled: {reason}"));
        }
        match action {
            CodeActionResponse::Command(cmd) => CodeActionSelection::ExecuteCommand(Box::new(cmd)),
            CodeActionResponse::CodeAction(ca) => {
                if ca.edit.is_none() && ca.command.is_none() && ca.data.is_some() {
                    CodeActionSelection::Resolve(Box::new(ca))
                } else {
                    CodeActionSelection::ExecuteAction(Box::new(ca))
                }
            }
        }
    }

    pub(super) fn handle_key(
        &mut self,
        key: KeyEvent,
        current_version: i32,
    ) -> CodeActionKeyOutcome {
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match self.state {
            CodeActionUiState::Open(ref mut list) => match key.code {
                KeyCode::Down | KeyCode::Char('j')
                    if matches!(key.code, KeyCode::Down) || plain =>
                {
                    list.move_selection_down();
                    CodeActionKeyOutcome::None
                }
                KeyCode::Up | KeyCode::Char('k') if matches!(key.code, KeyCode::Up) || plain => {
                    list.move_selection_up();
                    CodeActionKeyOutcome::None
                }
                KeyCode::Enter => {
                    CodeActionKeyOutcome::Select(self.select_current(current_version))
                }
                KeyCode::Esc | KeyCode::Char('q') if matches!(key.code, KeyCode::Esc) || plain => {
                    self.state = CodeActionUiState::Closed;
                    CodeActionKeyOutcome::Close
                }
                _ => CodeActionKeyOutcome::None,
            },
            CodeActionUiState::Pending { .. }
                if matches!(key.code, KeyCode::Esc)
                    || (plain && matches!(key.code, KeyCode::Char('q'))) =>
            {
                match self.close_returning_cancel() {
                    Some(kind) => CodeActionKeyOutcome::CancelPending(kind),
                    None => CodeActionKeyOutcome::None,
                }
            }
            CodeActionUiState::Pending { .. } | CodeActionUiState::Closed => {
                CodeActionKeyOutcome::None
            }
        }
    }

    pub(super) fn draw(&self, frame: &mut Frame, area: Rect, progress_summary: Option<&str>) {
        match self.state {
            CodeActionUiState::Closed => {}
            CodeActionUiState::Pending { kind, .. } => {
                draw_loading_popup(frame, area, kind, progress_summary);
            }
            CodeActionUiState::Open(ref list) => {
                draw_list_popup(frame, area, list);
            }
        }
    }
}

fn code_action_title(action: &CodeActionResponse) -> &str {
    match action {
        CodeActionResponse::Command(cmd) => cmd.title.as_str(),
        CodeActionResponse::CodeAction(ca) => ca.title.as_str(),
    }
}

fn code_action_kind_label(action: &CodeActionResponse) -> Option<&str> {
    let CodeActionResponse::CodeAction(ca) = action else {
        return Some("command");
    };
    match ca.kind.as_ref()? {
        CodeActionKind::Empty => None,
        CodeActionKind::QuickFix => Some("quickfix"),
        CodeActionKind::Refactor => Some("refactor"),
        CodeActionKind::RefactorExtract => Some("refactor.extract"),
        CodeActionKind::RefactorInline => Some("refactor.inline"),
        CodeActionKind::RefactorMove => Some("refactor.move"),
        CodeActionKind::RefactorRewrite => Some("refactor.rewrite"),
        CodeActionKind::Source => Some("source"),
        CodeActionKind::SourceOrganizeImports => Some("source.organizeImports"),
        CodeActionKind::SourceFixAll => Some("source.fixAll"),
        CodeActionKind::Notebook => Some("notebook"),
        CodeActionKind::Custom(s) => Some(s.as_ref()),
    }
}

fn code_action_disabled_reason(action: &CodeActionResponse) -> Option<&str> {
    match action {
        CodeActionResponse::CodeAction(ca) => ca.disabled.as_ref().map(|d| d.reason.as_str()),
        CodeActionResponse::Command(_) => None,
    }
}

fn is_code_action_preferred(action: &CodeActionResponse) -> bool {
    matches!(action, CodeActionResponse::CodeAction(ca) if ca.is_preferred == Some(true))
}

fn draw_loading_popup(
    frame: &mut Frame,
    area: Rect,
    kind: CodeActionPendingKind,
    progress_summary: Option<&str>,
) {
    let loading_text = match kind {
        CodeActionPendingKind::Resolving => "Applying code action...",
        CodeActionPendingKind::Fetching => "Loading code actions...",
    };
    let mut lines = vec![Line::from(Span::styled(
        loading_text,
        Style::default()
            .fg(theme::ACCENT_BRIGHT)
            .add_modifier(Modifier::BOLD),
    ))];
    if let Some(summary) = progress_summary {
        lines.push(Line::from(Span::styled(
            summary,
            Style::default().fg(theme::TEXT_MUTED),
        )));
    }
    lines.push(Line::from(Span::styled(
        "Press Esc to cancel",
        Style::default().fg(theme::TEXT_DIM),
    )));

    let max_line_w = u16::try_from(
        lines
            .iter()
            .map(Line::width)
            .max()
            .unwrap_or(24)
            .clamp(26, 60),
    )
    .unwrap_or(60);
    let popup_width = max_line_w.saturating_add(4).min(area.width);
    let popup_height = u16::try_from(lines.len().saturating_add(2))
        .unwrap_or(u16::MAX)
        .min(area.height);
    let x = area.x + (area.width.saturating_sub(popup_width)) / 2;
    let y = area.y + (area.height.saturating_sub(popup_height)) / 2;
    let popup_rect = Rect::new(x, y, popup_width, popup_height);

    let widget = Paragraph::new(lines)
        .alignment(Alignment::Center)
        .style(theme::overlay_style())
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(theme::BORDER_FOCUS))
                .title(Span::styled(
                    " Code Actions ",
                    Style::default()
                        .fg(theme::ACCENT_BRIGHT)
                        .add_modifier(Modifier::BOLD),
                ))
                .style(theme::overlay_style()),
        );
    App::popup_shadow(frame, popup_rect);
    frame.render_widget(Clear, popup_rect);
    frame.render_widget(widget, popup_rect);
}

fn draw_list_popup(frame: &mut Frame, area: Rect, list: &CodeActionList) {
    if list.actions.is_empty() {
        return;
    }
    let visible_count = list.actions.len().min(POPUP_MAX_VISIBLE);
    let popup_height = u16::try_from(visible_count.saturating_add(2))
        .unwrap_or(u16::MAX)
        .min(area.height);

    let max_row_width = u16::try_from(
        list.actions
            .iter()
            .skip(list.scroll_offset)
            .take(visible_count)
            .map(|action| {
                let kind_w = code_action_kind_label(action).map_or(0, |k| {
                    let sanitized = App::sanitize_single_line(k);
                    if sanitized.is_empty() {
                        0
                    } else {
                        fast_str_width(&sanitized) + 3
                    }
                });
                let title_w = fast_str_width(&App::sanitize_single_line(code_action_title(action)));
                let pref_w = usize::from(is_code_action_preferred(action)) * 2;
                let disabled_w = code_action_disabled_reason(action)
                    .map_or(0, |r| fast_str_width(&App::sanitize_single_line(r)) + 13);
                kind_w + title_w + pref_w + disabled_w
            })
            .max()
            .unwrap_or(24)
            .clamp(28, 76),
    )
    .unwrap_or(76);
    let popup_width = max_row_width.saturating_add(4).min(area.width);

    let x = area.x + (area.width.saturating_sub(popup_width)) / 2;
    let y = area.y + (area.height.saturating_sub(popup_height)) / 2;
    let popup_rect = Rect::new(x, y, popup_width, popup_height);

    let items: Vec<ListItem> = list
        .actions
        .iter()
        .enumerate()
        .skip(list.scroll_offset)
        .take(visible_count)
        .map(|(idx, action)| {
            let is_selected = idx == list.selected;
            let disabled = code_action_disabled_reason(action);
            let mut spans = Vec::with_capacity(4);
            let row_bg = if is_selected {
                theme::SELECTION_BG
            } else {
                theme::OVERLAY
            };
            if let Some(kind) = code_action_kind_label(action) {
                let kind = App::sanitize_single_line(kind);
                if !kind.is_empty() {
                    let kind_color = if is_selected {
                        theme::ACCENT_BRIGHT
                    } else if kind.starts_with("quickfix") {
                        theme::YELLOW
                    } else if kind.starts_with("refactor") {
                        theme::PURPLE
                    } else {
                        theme::CYAN
                    };
                    let kind_style = Style::default()
                        .fg(kind_color)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD);
                    spans.push(Span::styled("[", kind_style));
                    spans.push(Span::styled(kind, kind_style));
                    spans.push(Span::styled("] ", kind_style));
                }
            }
            let title_style = if disabled.is_some() {
                Style::default().fg(theme::TEXT_DIM).bg(row_bg)
            } else if is_selected {
                Style::default()
                    .fg(theme::TEXT_BRIGHT)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme::TEXT).bg(row_bg)
            };
            spans.push(Span::styled(
                App::sanitize_single_line(code_action_title(action)),
                title_style,
            ));
            if is_code_action_preferred(action) {
                spans.push(Span::styled(
                    " ★",
                    Style::default().fg(theme::GREEN).bg(row_bg),
                ));
            }
            if let Some(reason) = disabled {
                let reason = App::sanitize_single_line(reason);
                let disabled_style = Style::default().fg(theme::TEXT_DIM).bg(row_bg);
                spans.push(Span::styled(" (disabled: ", disabled_style));
                spans.push(Span::styled(reason, disabled_style));
                spans.push(Span::styled(")", disabled_style));
            }
            let row_style = Style::default().bg(row_bg).fg(if is_selected {
                theme::TEXT_BRIGHT
            } else {
                theme::TEXT
            });
            ListItem::new(Line::from(spans)).style(row_style)
        })
        .collect();

    let title = format!(" Code Actions ({}) ", list.actions.len());
    let widget = List::new(items).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme::BORDER_FOCUS))
            .title(Span::styled(
                title,
                Style::default()
                    .fg(theme::ACCENT_BRIGHT)
                    .add_modifier(Modifier::BOLD),
            ))
            .style(theme::overlay_style()),
    );
    App::popup_shadow(frame, popup_rect);
    frame.render_widget(Clear, popup_rect);
    frame.render_widget(widget, popup_rect);
}

#[cfg(test)]
mod tests {
    use gen_lsp_types::{CodeActionDisabled, WorkspaceEdit};
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};

    use super::*;

    fn buffer_all_text(buf: &Buffer) -> String {
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn plain_action(title: &str) -> CodeActionResponse {
        CodeActionResponse::CodeAction(CodeAction {
            title: title.to_string(),
            edit: Some(WorkspaceEdit::default()),
            ..Default::default()
        })
    }

    fn disabled_action(title: &str, reason: &str) -> CodeActionResponse {
        CodeActionResponse::CodeAction(CodeAction {
            title: title.to_string(),
            disabled: Some(CodeActionDisabled::new(reason.to_string())),
            ..Default::default()
        })
    }

    fn lazy_action(title: &str) -> CodeActionResponse {
        CodeActionResponse::CodeAction(CodeAction {
            title: title.to_string(),
            data: Some(serde_json::json!({ "id": 1 })),
            ..Default::default()
        })
    }

    fn command_action(title: &str, cmd: &str) -> CodeActionResponse {
        CodeActionResponse::Command(Command::new(title.to_string(), None, cmd.to_string(), None))
    }

    #[test]
    fn default_menu_is_closed_and_inert() {
        let mut menu = CodeActionMenu::new();
        assert!(!menu.is_active());
        assert!(!menu.is_open());
        assert_eq!(menu.pending_kind(), None);
        assert!(!menu.is_resolving());
        assert_eq!(menu.selected_index(), None);
        assert_eq!(menu.footer_hint().0, "");
        assert!(!menu.close());
        assert_eq!(menu.close_returning_cancel(), None);
        assert!(matches!(
            menu.handle_key(key(KeyCode::Esc), 0),
            CodeActionKeyOutcome::None
        ));
    }

    #[test]
    fn pending_transitions_and_cancel_kinds() {
        let mut menu = CodeActionMenu::new();
        menu.begin_fetch(3);
        assert!(menu.is_active());
        assert!(!menu.is_open());
        assert_eq!(menu.pending_kind(), Some(CodeActionPendingKind::Fetching));
        assert!(!menu.is_resolving());
        assert_eq!(menu.footer_hint().0, "(Esc) cancel");

        // Ctrl+q is ignored while pending.
        let ctrl_q = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL);
        assert!(matches!(
            menu.handle_key(ctrl_q, 3),
            CodeActionKeyOutcome::None
        ));
        assert!(menu.is_active());

        // Plain q cancels fetching.
        assert!(matches!(
            menu.handle_key(key(KeyCode::Char('q')), 3),
            CodeActionKeyOutcome::CancelPending(LspRequestKind::CodeAction)
        ));
        assert!(!menu.is_active());

        // Esc cancels resolving.
        menu.begin_resolve(4);
        assert!(menu.is_resolving());
        assert_eq!(menu.pending_kind(), Some(CodeActionPendingKind::Resolving));
        assert!(matches!(
            menu.handle_key(key(KeyCode::Esc), 4),
            CodeActionKeyOutcome::CancelPending(LspRequestKind::CodeActionResolve)
        ));
        assert!(!menu.is_active());
    }

    #[test]
    fn on_actions_received_handles_empty_stale_blocked_and_disabled_selection() {
        let mut menu = CodeActionMenu::new();

        // Ignored when closed.
        assert_eq!(
            menu.on_actions_received(vec![], 0, LspActivity::Idle, MenuAvailability::Allowed),
            CodeActionReceiveOutcome::Ignored
        );

        // Stale version closes without status.
        menu.begin_fetch(1);
        assert_eq!(
            menu.on_actions_received(
                vec![plain_action("a")],
                2,
                LspActivity::Idle,
                MenuAvailability::Allowed
            ),
            CodeActionReceiveOutcome::Closed
        );
        assert!(!menu.is_active());

        // Blocked editor mode closes without status.
        menu.begin_fetch(2);
        assert_eq!(
            menu.on_actions_received(
                vec![plain_action("a")],
                2,
                LspActivity::Idle,
                MenuAvailability::Blocked
            ),
            CodeActionReceiveOutcome::Closed
        );
        assert!(!menu.is_active());

        // Empty while idle.
        menu.begin_fetch(2);
        assert_eq!(
            menu.on_actions_received(vec![], 2, LspActivity::Idle, MenuAvailability::Allowed),
            CodeActionReceiveOutcome::ClosedWithStatus {
                message: "No code actions available",
                severity: MessageType::Info,
            }
        );

        // Empty while indexing.
        menu.begin_fetch(2);
        assert_eq!(
            menu.on_actions_received(vec![], 2, LspActivity::Indexing, MenuAvailability::Allowed),
            CodeActionReceiveOutcome::ClosedWithStatus {
                message: "No code actions yet (LSP still indexing...)",
                severity: MessageType::Info,
            }
        );

        // Skips disabled items for initial selection.
        menu.begin_fetch(5);
        assert_eq!(
            menu.on_actions_received(
                vec![
                    disabled_action("First", "nope"),
                    plain_action("Second"),
                    plain_action("Third"),
                ],
                5,
                LspActivity::Idle,
                MenuAvailability::Allowed,
            ),
            CodeActionReceiveOutcome::Opened
        );
        assert!(menu.is_open());
        assert_eq!(menu.selected_index(), Some(1));
        assert_eq!(
            menu.footer_hint().0,
            "(j/k/↑/↓) select / (Enter) apply / (Esc) close"
        );

        // All disabled falls back to index 0.
        menu.begin_fetch(6);
        assert_eq!(
            menu.on_actions_received(
                vec![disabled_action("Only", "nope")],
                6,
                LspActivity::Idle,
                MenuAvailability::Allowed,
            ),
            CodeActionReceiveOutcome::Opened
        );
        assert_eq!(menu.selected_index(), Some(0));
    }

    #[test]
    fn navigation_selection_and_resolve_outcomes() {
        let mut menu = CodeActionMenu::new();
        let actions: Vec<CodeActionResponse> = (0..12)
            .map(|i| plain_action(&format!("Action {i}")))
            .collect();
        menu.begin_fetch(1);
        menu.on_actions_received(actions, 1, LspActivity::Idle, MenuAvailability::Allowed);

        // Wrap upward from 0 -> 11.
        menu.handle_key(key(KeyCode::Char('k')), 1);
        assert_eq!(menu.selected_index(), Some(11));

        // Wrap downward from 11 -> 0.
        menu.handle_key(key(KeyCode::Down), 1);
        assert_eq!(menu.selected_index(), Some(0));

        // Ctrl+j ignored.
        menu.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL), 1);
        assert_eq!(menu.selected_index(), Some(0));

        // Stale Enter returns StaleVersion and closes.
        assert!(matches!(
            menu.handle_key(key(KeyCode::Enter), 2),
            CodeActionKeyOutcome::Select(CodeActionSelection::StaleVersion)
        ));
        assert!(!menu.is_active());

        // Disabled, Command, Resolve, Execute selections.
        menu.begin_fetch(1);
        menu.on_actions_received(
            vec![
                disabled_action("Dis", "blocked"),
                command_action("Cmd", "run.it"),
                lazy_action("Lazy"),
                plain_action("Immediate"),
            ],
            1,
            LspActivity::Idle,
            MenuAvailability::Allowed,
        );
        // Starts at index 1 (Cmd). Move up -> 0 (Dis).
        menu.handle_key(key(KeyCode::Up), 1);
        assert!(matches!(
            menu.handle_key(key(KeyCode::Enter), 1),
            CodeActionKeyOutcome::Select(CodeActionSelection::Disabled(ref msg))
                if msg == "Action disabled: blocked"
        ));

        // Command selection.
        menu.begin_fetch(1);
        menu.on_actions_received(
            vec![command_action("Cmd", "run.it")],
            1,
            LspActivity::Idle,
            MenuAvailability::Allowed,
        );
        assert!(matches!(
            menu.handle_key(key(KeyCode::Enter), 1),
            CodeActionKeyOutcome::Select(CodeActionSelection::ExecuteCommand(ref c))
                if c.command == "run.it"
        ));

        // Lazy action returns Resolve and stays Closed until caller calls begin_resolve.
        menu.begin_fetch(1);
        menu.on_actions_received(
            vec![lazy_action("Lazy")],
            1,
            LspActivity::Idle,
            MenuAvailability::Allowed,
        );
        assert!(matches!(
            menu.handle_key(key(KeyCode::Enter), 1),
            CodeActionKeyOutcome::Select(CodeActionSelection::Resolve(ref ca))
                if ca.title == "Lazy"
        ));
        assert!(!menu.is_active());

        // on_resolved outcomes.
        assert!(matches!(
            menu.on_resolved(
                CodeAction {
                    title: "Lazy".to_string(),
                    ..Default::default()
                },
                1
            ),
            CodeActionResolveOutcome::Ignored
        ));
        menu.begin_resolve(1);
        assert!(matches!(
            menu.on_resolved(
                CodeAction {
                    title: "Lazy".to_string(),
                    ..Default::default()
                },
                2
            ),
            CodeActionResolveOutcome::StaleVersion
        ));
        menu.begin_resolve(2);
        assert!(matches!(
            menu.on_resolved(
                CodeAction {
                    title: "Lazy".to_string(),
                    ..Default::default()
                },
                2
            ),
            CodeActionResolveOutcome::Execute(ca) if ca.title == "Lazy"
        ));
        assert!(!menu.is_active());
    }

    #[test]
    fn metadata_helpers_cover_variants() {
        let cmd = command_action("Run", "cmd.run");
        assert_eq!(code_action_title(&cmd), "Run");
        assert_eq!(code_action_kind_label(&cmd), Some("command"));
        assert_eq!(code_action_disabled_reason(&cmd), None);
        assert!(!is_code_action_preferred(&cmd));

        let empty_kind = CodeActionResponse::CodeAction(CodeAction {
            title: "T".to_string(),
            kind: Some(CodeActionKind::Empty),
            is_preferred: Some(true),
            disabled: Some(CodeActionDisabled::new("why".to_string())),
            ..Default::default()
        });
        assert_eq!(code_action_kind_label(&empty_kind), None);
        assert_eq!(code_action_disabled_reason(&empty_kind), Some("why"));
        assert!(is_code_action_preferred(&empty_kind));

        let qf = CodeActionResponse::CodeAction(CodeAction {
            kind: Some(CodeActionKind::QuickFix),
            ..Default::default()
        });
        assert_eq!(code_action_kind_label(&qf), Some("quickfix"));

        let custom = CodeActionResponse::CodeAction(CodeAction {
            kind: Some(CodeActionKind::Custom("custom.fix".into())),
            ..Default::default()
        });
        assert_eq!(code_action_kind_label(&custom), Some("custom.fix"));
    }

    #[test]
    fn draw_renders_loading_and_sanitized_list_and_scrolling() {
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        let mut menu = CodeActionMenu::new();

        // Fetching with progress summary.
        menu.begin_fetch(0);
        terminal
            .draw(|f| menu.draw(f, f.area(), Some("Indexing 50%")))
            .unwrap();
        let text = buffer_all_text(terminal.backend().buffer());
        assert!(text.contains("Loading code actions..."), "got:\n{text}");
        assert!(text.contains("Indexing 50%"), "got:\n{text}");
        assert!(text.contains("Press Esc to cancel"), "got:\n{text}");

        // Resolving without progress summary.
        menu.begin_resolve(0);
        terminal.draw(|f| menu.draw(f, f.area(), None)).unwrap();
        let text = buffer_all_text(terminal.backend().buffer());
        assert!(text.contains("Applying code action..."), "got:\n{text}");

        // Sanitized list rendering.
        menu.begin_fetch(0);
        menu.on_actions_received(
            vec![CodeActionResponse::CodeAction(CodeAction {
                title: "Import\t\x1b[33mfoo\x1b[0m\nsecond".to_string(),
                kind: Some(CodeActionKind::Custom("quickfix\x1b[31m\nnext".into())),
                is_preferred: Some(true),
                disabled: Some(CodeActionDisabled::new(
                    "bad\x1b[31m\x07reason\nline2".to_string(),
                )),
                ..Default::default()
            })],
            0,
            LspActivity::Idle,
            MenuAvailability::Allowed,
        );
        terminal.draw(|f| menu.draw(f, f.area(), None)).unwrap();
        let text = buffer_all_text(terminal.backend().buffer());
        assert!(text.contains("Code Actions (1)"), "got:\n{text}");
        assert!(text.contains("[quickfix]"), "got:\n{text}");
        assert!(text.contains("Import foo"), "got:\n{text}");
        assert!(text.contains('★'), "got:\n{text}");
        assert!(text.contains("(disabled: badreason)"), "got:\n{text}");
        assert!(!text.contains('\x1b'));
        assert!(!text.contains("line2"));

        // Scrolling renders latest item when moving past POPUP_MAX_VISIBLE.
        let many: Vec<CodeActionResponse> = (0..14)
            .map(|i| plain_action(&format!("Item {i:02}")))
            .collect();
        menu.begin_fetch(1);
        menu.on_actions_received(many, 1, LspActivity::Idle, MenuAvailability::Allowed);
        menu.handle_key(key(KeyCode::Up), 1); // wraps to 13
        terminal.draw(|f| menu.draw(f, f.area(), None)).unwrap();
        let text = buffer_all_text(terminal.backend().buffer());
        assert!(text.contains("Code Actions (14)"), "got:\n{text}");
        assert!(text.contains("Item 13"), "got:\n{text}");
        assert!(!text.contains("Item 00"), "got:\n{text}");
    }
}
