use std::ops::Range;

use gen_lsp_types::{
    Diagnostic, DiagnosticSeverity, Message, Position as LspPosition, Range as LspRange,
};
use ratatui::style::Color;

use crate::{piece_tree::PieceTree, theme};

/// Direction for stepping through diagnostics relative to the cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DiagnosticDirection {
    Next,
    Prev,
}

/// Severity filter for stepping through diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DiagnosticFilter {
    All,
    Errors,
}

impl DiagnosticFilter {
    fn matches(self, diagnostic: &Diagnostic) -> bool {
        match self {
            Self::All => true,
            Self::Errors => matches!(diagnostic.severity, Some(DiagnosticSeverity::Error) | None),
        }
    }
}

/// Sort rank where lower values represent higher severity.
#[must_use]
pub(super) fn severity_rank(severity: Option<DiagnosticSeverity>) -> u8 {
    match severity {
        Some(DiagnosticSeverity::Error) => 0,
        Some(DiagnosticSeverity::Warning) => 1,
        Some(DiagnosticSeverity::Information) => 2,
        Some(DiagnosticSeverity::Hint) => 3,
        Some(DiagnosticSeverity::Custom(_)) | None => 4,
    }
}

/// Display color for a diagnostic severity.
#[must_use]
pub(super) fn severity_color(severity: DiagnosticSeverity) -> Color {
    match severity {
        DiagnosticSeverity::Error => theme::RED,
        DiagnosticSeverity::Warning => theme::YELLOW,
        DiagnosticSeverity::Information => theme::CYAN,
        DiagnosticSeverity::Hint => theme::TEAL,
        DiagnosticSeverity::Custom(_) => theme::TEXT_MUTED,
    }
}

/// Raw message text from a diagnostic.
#[must_use]
pub(super) fn message_text(diag: &Diagnostic) -> &str {
    match &diag.message {
        Message::String(s) => s.as_str(),
        Message::MarkupContent(mc) => mc.value.as_str(),
    }
}

fn shift_line(line: u32, delta: i64) -> Option<u32> {
    let shifted = i64::from(line).checked_add(delta)?;
    u32::try_from(shifted).ok()
}

fn diagnostics_match(a: &Diagnostic, b: &Diagnostic) -> bool {
    a.range == b.range
        && a.severity == b.severity
        && a.code == b.code
        && message_text(a) == message_text(b)
}

fn diagnostics_match_ignoring_range(a: &Diagnostic, b: &Diagnostic) -> bool {
    a.severity == b.severity
        && a.code == b.code
        && a.source == b.source
        && message_text(a) == message_text(b)
}

fn diagnostics_match_exact(a: &Diagnostic, b: &Diagnostic) -> bool {
    a.range == b.range && diagnostics_match_ignoring_range(a, b)
}

/// Returns `true` for diagnostics produced by save-triggered external checks
/// (such as `cargo check` / `clippy` via rust-analyzer flycheck) that servers
/// may replay unchanged on `textDocument/didChange` until the next save check
/// completes.
fn is_save_triggered_diagnostic(diag: &Diagnostic) -> bool {
    matches!(diag.source.as_deref(), Some("rustc" | "clippy"))
}

struct DiagnosticEntry {
    diagnostic: Diagnostic,
    /// Original range last published by the LSP server before local line shifts.
    raw_range: LspRange,
}

struct SuppressedDiagnostic {
    /// Latest diagnostic payload published by the server (at server coordinates).
    raw: Diagnostic,
    /// Diagnostic range at the moment it was removed locally (used by `restore`).
    removed_range: LspRange,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ExternalCheckState {
    #[default]
    Idle,
    AwaitingBegin,
    Running,
}

/// Sorted diagnostics with a prefix-max-end index and cached severity counts.
///
/// Invariants maintained by construction:
/// - `entries` is sorted by `(range.start.line, range.start.character, severity_rank)`.
/// - `prefix_max_end.len() == entries.len()`, where `prefix_max_end[i]` is the maximum
///   `range.end.line` across `entries[..=i]`.
/// - `error_count` counts `Error` and unspecified (`None`) diagnostics; `warning_count`
///   counts `Warning` diagnostics.
/// - `suppressed` tracks save-triggered diagnostics optimistically cleared by local
///   edits or code actions until a fresh external check completes or drops them.
#[derive(Default)]
pub(super) struct DiagnosticsStore {
    entries: Vec<DiagnosticEntry>,
    suppressed: Vec<SuppressedDiagnostic>,
    external_check: ExternalCheckState,
    prefix_max_end: Vec<u32>,
    error_count: usize,
    warning_count: usize,
}

impl DiagnosticsStore {
    #[must_use]
    pub(super) fn new() -> Self {
        Self::default()
    }

    fn rebuild_index(&mut self) {
        self.prefix_max_end.clear();
        self.prefix_max_end.reserve(self.entries.len());
        let mut max_end = 0u32;
        let mut error_count = 0usize;
        let mut warning_count = 0usize;
        for entry in &self.entries {
            let diagnostic = &entry.diagnostic;
            max_end = max_end.max(diagnostic.range.end.line);
            self.prefix_max_end.push(max_end);
            match diagnostic.severity {
                Some(DiagnosticSeverity::Error) | None => error_count += 1,
                Some(DiagnosticSeverity::Warning) => warning_count += 1,
                _ => {}
            }
        }
        self.error_count = error_count;
        self.warning_count = warning_count;
    }

    fn sort_and_rebuild(&mut self) {
        self.entries.sort_by(|a, b| {
            a.diagnostic
                .range
                .start
                .line
                .cmp(&b.diagnostic.range.start.line)
                .then_with(|| {
                    a.diagnostic
                        .range
                        .start
                        .character
                        .cmp(&b.diagnostic.range.start.character)
                })
                .then_with(|| {
                    severity_rank(a.diagnostic.severity).cmp(&severity_rank(b.diagnostic.severity))
                })
        });
        self.rebuild_index();
    }

    fn suppress_entry(&mut self, entry: &DiagnosticEntry) {
        if !is_save_triggered_diagnostic(&entry.diagnostic) {
            return;
        }
        let mut raw = entry.diagnostic.clone();
        raw.range = entry.raw_range;
        let removed_range = entry.diagnostic.range;
        if !self
            .suppressed
            .iter()
            .any(|s| s.removed_range == removed_range && diagnostics_match_exact(&s.raw, &raw))
        {
            self.suppressed
                .push(SuppressedDiagnostic { raw, removed_range });
        }
        self.external_check = ExternalCheckState::AwaitingBegin;
    }

    pub(super) fn replace(&mut self, diagnostics: Vec<Diagnostic>) {
        if self.suppressed.is_empty() {
            self.entries = diagnostics
                .into_iter()
                .map(|diagnostic| DiagnosticEntry {
                    raw_range: diagnostic.range,
                    diagnostic,
                })
                .collect();
            self.sort_and_rebuild();
            return;
        }

        let mut incoming_suppressed = vec![false; diagnostics.len()];
        let mut matched_suppressed: Vec<Option<usize>> = vec![None; self.suppressed.len()];

        // 1-to-1 exact match against the server-published coordinates (`raw.range`).
        for (sup_idx, sup) in self.suppressed.iter().enumerate() {
            if let Some((inc_idx, _)) = diagnostics.iter().enumerate().find(|(i, d)| {
                !incoming_suppressed[*i]
                    && is_save_triggered_diagnostic(d)
                    && diagnostics_match_exact(&sup.raw, d)
            }) {
                incoming_suppressed[inc_idx] = true;
                matched_suppressed[sup_idx] = Some(inc_idx);
            }
        }

        let mut next_suppressed = Vec::with_capacity(self.suppressed.len());
        let mut next_entries = Vec::with_capacity(diagnostics.len());
        let mut incoming_slots: Vec<Option<Diagnostic>> =
            diagnostics.into_iter().map(Some).collect();

        for (sup_idx, mut sup) in self.suppressed.drain(..).enumerate() {
            if let Some(inc_idx) = matched_suppressed[sup_idx]
                && let Some(fresh) = incoming_slots[inc_idx].take()
            {
                sup.raw = fresh;
                next_suppressed.push(sup);
            }
        }
        for diagnostic in incoming_slots.into_iter().flatten() {
            next_entries.push(DiagnosticEntry {
                raw_range: diagnostic.range,
                diagnostic,
            });
        }

        self.suppressed = next_suppressed;
        if self.suppressed.is_empty() {
            self.external_check = ExternalCheckState::Idle;
        }
        self.entries = next_entries;
        self.sort_and_rebuild();
    }

    /// Removes diagnostics overlapping `[start_line, old_end_line]`, shifts
    /// diagnostics strictly after `old_end_line` to stay aligned with the edit,
    /// and returns the removed diagnostics for undo/redo restoration.
    pub(super) fn apply_line_edit(
        &mut self,
        start_line: u32,
        old_end_line: u32,
        new_end_line: u32,
    ) -> Vec<Diagnostic> {
        if self.entries.is_empty() && self.suppressed.is_empty() {
            return Vec::new();
        }
        let line_delta = i64::from(new_end_line) - i64::from(old_end_line);
        if !self.suppressed.is_empty() {
            // Any edit invalidates an in-flight external check until a fresh check starts.
            self.external_check = ExternalCheckState::AwaitingBegin;
        }
        let mut removed = Vec::new();
        let mut changed = false;
        let mut i = 0;
        while i < self.entries.len() {
            let range = self.entries[i].diagnostic.range;
            if range.start.line <= old_end_line && range.end.line >= start_line {
                let entry = self.entries.remove(i);
                self.suppress_entry(&entry);
                removed.push(entry.diagnostic);
                changed = true;
                continue;
            }
            if range.start.line > old_end_line && line_delta != 0 {
                let (Some(new_start), Some(new_end)) = (
                    shift_line(range.start.line, line_delta),
                    shift_line(range.end.line, line_delta),
                ) else {
                    let entry = self.entries.remove(i);
                    self.suppress_entry(&entry);
                    removed.push(entry.diagnostic);
                    changed = true;
                    continue;
                };
                self.entries[i].diagnostic.range.start.line = new_start;
                self.entries[i].diagnostic.range.end.line = new_end;
                changed = true;
            }
            i += 1;
        }
        if changed {
            self.rebuild_index();
        }
        removed
    }

    /// Removes and returns diagnostics matching any entry in `targets`.
    pub(super) fn take_matching(&mut self, targets: &[Diagnostic]) -> Vec<Diagnostic> {
        if self.entries.is_empty() || targets.is_empty() {
            return Vec::new();
        }
        let mut removed = Vec::new();
        let mut i = 0;
        while i < self.entries.len() {
            if targets
                .iter()
                .any(|target| diagnostics_match(&self.entries[i].diagnostic, target))
            {
                let entry = self.entries.remove(i);
                self.suppress_entry(&entry);
                removed.push(entry.diagnostic);
            } else {
                i += 1;
            }
        }
        if !removed.is_empty() {
            self.rebuild_index();
        }
        removed
    }

    /// Removes and returns diagnostics overlapping `[start_line, end_line]`.
    pub(super) fn take_lines(&mut self, start_line: u32, end_line: u32) -> Vec<Diagnostic> {
        if self.entries.is_empty() {
            return Vec::new();
        }
        let mut removed = Vec::new();
        let mut i = 0;
        while i < self.entries.len() {
            let range = self.entries[i].diagnostic.range;
            if range.start.line <= end_line && range.end.line >= start_line {
                let entry = self.entries.remove(i);
                self.suppress_entry(&entry);
                removed.push(entry.diagnostic);
            } else {
                i += 1;
            }
        }
        if !removed.is_empty() {
            self.rebuild_index();
        }
        removed
    }

    /// Reinserts diagnostics previously removed by local edits or code actions,
    /// lifting suppression for any restored save-triggered diagnostics without
    /// discarding other active suppressions.
    pub(super) fn restore(&mut self, diagnostics: Vec<Diagnostic>) {
        if diagnostics.is_empty() {
            return;
        }
        for diagnostic in diagnostics {
            if is_save_triggered_diagnostic(&diagnostic)
                && let Some(pos) = self.suppressed.iter().position(|sup| {
                    diagnostics_match_exact(&sup.raw, &diagnostic)
                        || (sup.removed_range == diagnostic.range
                            && diagnostics_match_ignoring_range(&sup.raw, &diagnostic))
                })
            {
                let sup = self.suppressed.swap_remove(pos);
                self.entries.push(DiagnosticEntry {
                    raw_range: sup.raw.range,
                    diagnostic,
                });
            } else {
                self.entries.push(DiagnosticEntry {
                    raw_range: diagnostic.range,
                    diagnostic,
                });
            }
        }
        if self.suppressed.is_empty() {
            self.external_check = ExternalCheckState::Idle;
        }
        self.sort_and_rebuild();
    }

    /// Marks that a save-triggered external check (e.g. rust-analyzer flycheck)
    /// has begun for the current saved document state.
    pub(super) fn on_external_check_started(&mut self) {
        if !self.suppressed.is_empty() && self.external_check == ExternalCheckState::AwaitingBegin {
            self.external_check = ExternalCheckState::Running;
        }
    }

    /// Promotes any remaining suppressed diagnostics back into the active set once
    /// the in-flight external check finishes, returning `true` if visible diagnostics
    /// changed.
    pub(super) fn on_external_check_finished(&mut self) -> bool {
        if self.external_check != ExternalCheckState::Running {
            return false;
        }
        self.external_check = ExternalCheckState::Idle;
        if self.suppressed.is_empty() {
            return false;
        }
        for sup in self.suppressed.drain(..) {
            self.entries.push(DiagnosticEntry {
                raw_range: sup.raw.range,
                diagnostic: sup.raw,
            });
        }
        self.sort_and_rebuild();
        true
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.suppressed.clear();
        self.external_check = ExternalCheckState::Idle;
        self.prefix_max_end.clear();
        self.error_count = 0;
        self.warning_count = 0;
    }

    #[must_use]
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &Diagnostic> {
        self.entries.iter().map(|entry| &entry.diagnostic)
    }

    #[must_use]
    pub(super) fn counts(&self) -> (usize, usize) {
        (self.error_count, self.warning_count)
    }

    fn first_candidate(&self, line: u32) -> usize {
        self.prefix_max_end
            .partition_point(|&max_end| max_end < line)
    }

    #[must_use]
    pub(super) fn line_severity(&self, line: u32) -> Option<DiagnosticSeverity> {
        if self.entries.is_empty() {
            return None;
        }
        let first_candidate = self.first_candidate(line);
        self.entries[first_candidate..]
            .iter()
            .map(|entry| &entry.diagnostic)
            .take_while(|d| d.range.start.line <= line)
            .filter(|d| d.range.end.line >= line)
            .map(|d| d.severity.unwrap_or(DiagnosticSeverity::Error))
            .min_by_key(|sev| severity_rank(Some(*sev)))
    }

    #[must_use]
    pub(super) fn at_position(&self, cursor_pos: LspPosition) -> Option<&Diagnostic> {
        if self.entries.is_empty() {
            return None;
        }
        let first_candidate = self.first_candidate(cursor_pos.line);
        self.entries[first_candidate..]
            .iter()
            .map(|entry| &entry.diagnostic)
            .take_while(|d| d.range.start.line <= cursor_pos.line)
            .filter(|d| d.range.end.line >= cursor_pos.line)
            .min_by_key(|d| {
                let contains_cursor = (d.range.start.line < cursor_pos.line
                    || d.range.start.character <= cursor_pos.character)
                    && (d.range.end.line > cursor_pos.line
                        || d.range.end.character >= cursor_pos.character);
                (u8::from(!contains_cursor), severity_rank(d.severity))
            })
    }

    #[must_use]
    pub(super) fn visible_ranges(
        &self,
        visible_start: usize,
        visible_end: usize,
        tree: &PieceTree,
    ) -> Vec<(DiagnosticSeverity, Range<usize>)> {
        if self.entries.is_empty() {
            return Vec::new();
        }
        let tree_len = tree.get_tree_len();
        let start_line =
            u32::try_from(tree.get_line_and_offset_at(visible_start).0).unwrap_or(u32::MAX);
        let end_line = u32::try_from(tree.get_line_and_offset_at(visible_end.min(tree_len)).0)
            .unwrap_or(u32::MAX);
        let first_candidate = self.first_candidate(start_line);
        let mut ranges = Vec::new();
        for d in self.entries[first_candidate..]
            .iter()
            .map(|entry| &entry.diagnostic)
            .take_while(|d| d.range.start.line <= end_line)
            .filter(|d| d.range.end.line >= start_line)
        {
            let start = tree.utf16_col_to_byte_offset(
                usize::try_from(d.range.start.line).unwrap_or(usize::MAX),
                d.range.start.character,
            );
            let mut end = tree.utf16_col_to_byte_offset(
                usize::try_from(d.range.end.line).unwrap_or(usize::MAX),
                d.range.end.character,
            );
            if end <= start {
                let rest = tree.get_bytes_starting_at(start);
                let prefix = &rest[..rest.len().min(4)];
                let step = prefix
                    .utf8_chunks()
                    .next()
                    .and_then(|chunk| chunk.valid().chars().next().map(char::len_utf8))
                    .unwrap_or(1);
                end = start.saturating_add(step).min(tree_len);
            }
            if end <= visible_start || start >= visible_end {
                continue;
            }
            let clamped_start = start.max(visible_start);
            let clamped_end = end.min(visible_end);
            if clamped_start < clamped_end {
                ranges.push((
                    d.severity.unwrap_or(DiagnosticSeverity::Error),
                    clamped_start..clamped_end,
                ));
            }
        }
        ranges
    }

    #[must_use]
    pub(super) fn adjacent_position(
        &self,
        cursor_pos: LspPosition,
        direction: DiagnosticDirection,
        filter: DiagnosticFilter,
    ) -> Option<LspPosition> {
        if self.entries.is_empty() {
            return None;
        }
        let cursor_key = (cursor_pos.line, cursor_pos.character);
        match direction {
            DiagnosticDirection::Next => {
                let mut positions = self
                    .entries
                    .iter()
                    .map(|entry| &entry.diagnostic)
                    .filter(|d| filter.matches(d))
                    .map(|d| d.range.start);
                let first = positions.next()?;
                if (first.line, first.character) > cursor_key {
                    Some(first)
                } else {
                    positions
                        .find(|pos| (pos.line, pos.character) > cursor_key)
                        .or(Some(first))
                }
            }
            DiagnosticDirection::Prev => {
                let mut positions = self
                    .entries
                    .iter()
                    .rev()
                    .map(|entry| &entry.diagnostic)
                    .filter(|d| filter.matches(d))
                    .map(|d| d.range.start);
                let last = positions.next()?;
                if (last.line, last.character) < cursor_key {
                    Some(last)
                } else {
                    positions
                        .find(|pos| (pos.line, pos.character) < cursor_key)
                        .or(Some(last))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use gen_lsp_types::{MarkupContent, MarkupKind, Range as LspRange};

    use super::*;

    fn diag(
        start_line: u32,
        start_char: u32,
        end_line: u32,
        end_char: u32,
        severity: Option<DiagnosticSeverity>,
        msg: &str,
    ) -> Diagnostic {
        Diagnostic {
            range: LspRange::new(
                LspPosition::new(start_line, start_char),
                LspPosition::new(end_line, end_char),
            ),
            severity,
            message: Message::String(msg.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn replace_sorts_entries_and_counts_severities() {
        let mut store = DiagnosticsStore::new();
        store.replace(vec![
            diag(2, 0, 2, 4, Some(DiagnosticSeverity::Hint), "hint"),
            diag(1, 5, 1, 8, Some(DiagnosticSeverity::Warning), "warn"),
            diag(1, 5, 1, 8, Some(DiagnosticSeverity::Error), "err-same-pos"),
            diag(0, 1, 0, 3, None, "unspecified-is-error"),
            diag(3, 0, 3, 2, Some(DiagnosticSeverity::Information), "info"),
        ]);

        assert_eq!(store.len(), 5);
        assert!(!store.is_empty());
        assert_eq!(store.counts(), (2, 1));

        let ordered: Vec<&str> = store.iter().map(message_text).collect();
        assert_eq!(
            ordered,
            vec![
                "unspecified-is-error",
                "err-same-pos",
                "warn",
                "hint",
                "info",
            ]
        );
    }

    #[test]
    fn clear_resets_entries_and_counts() {
        let mut store = DiagnosticsStore::new();
        store.replace(vec![
            diag(0, 0, 0, 1, Some(DiagnosticSeverity::Error), "err"),
            diag(1, 0, 1, 1, Some(DiagnosticSeverity::Warning), "warn"),
        ]);
        assert_eq!(store.counts(), (1, 1));

        store.clear();
        assert!(store.is_empty());
        assert_eq!(store.len(), 0);
        assert_eq!(store.counts(), (0, 0));
        assert_eq!(store.line_severity(0), None);
        assert!(store.at_position(LspPosition::new(0, 0)).is_none());
    }

    #[test]
    fn line_severity_handles_multiline_spans_and_highest_priority() {
        let mut store = DiagnosticsStore::new();
        store.replace(vec![
            diag(0, 0, 3, 5, Some(DiagnosticSeverity::Warning), "multiline"),
            diag(2, 0, 2, 4, Some(DiagnosticSeverity::Error), "inner-err"),
            diag(5, 0, 5, 1, Some(DiagnosticSeverity::Information), "info"),
        ]);

        assert_eq!(store.line_severity(0), Some(DiagnosticSeverity::Warning));
        assert_eq!(store.line_severity(1), Some(DiagnosticSeverity::Warning));
        assert_eq!(store.line_severity(2), Some(DiagnosticSeverity::Error));
        assert_eq!(store.line_severity(3), Some(DiagnosticSeverity::Warning));
        assert_eq!(store.line_severity(4), None);
        assert_eq!(
            store.line_severity(5),
            Some(DiagnosticSeverity::Information)
        );
        assert_eq!(store.line_severity(6), None);
    }

    #[test]
    fn at_position_prefers_cursor_containment_then_severity() {
        let mut store = DiagnosticsStore::new();
        store.replace(vec![
            diag(1, 0, 1, 3, Some(DiagnosticSeverity::Error), "line-only-err"),
            diag(
                1,
                5,
                1,
                10,
                Some(DiagnosticSeverity::Warning),
                "cursor-warn",
            ),
            diag(1, 5, 1, 10, Some(DiagnosticSeverity::Hint), "cursor-hint"),
        ]);

        // Inside the warning/hint span beats the higher-severity error elsewhere on line 1.
        let hit = store.at_position(LspPosition::new(1, 7)).unwrap();
        assert_eq!(message_text(hit), "cursor-warn");

        // Outside all spans on line 1 falls back to highest severity on the line.
        let line_fallback = store.at_position(LspPosition::new(1, 20)).unwrap();
        assert_eq!(message_text(line_fallback), "line-only-err");

        assert!(store.at_position(LspPosition::new(0, 0)).is_none());
    }

    #[test]
    fn visible_ranges_snaps_zero_width_multibyte_and_clamps_multiline() {
        let content = "line0\n漢abc\nline2\nline3\n";
        let tree = PieceTree::new(content);
        let mut store = DiagnosticsStore::new();
        store.replace(vec![
            diag(1, 0, 1, 0, Some(DiagnosticSeverity::Error), "zero-width"),
            diag(0, 2, 3, 2, Some(DiagnosticSeverity::Warning), "multiline"),
        ]);

        let line1_start = "line0\n".len();
        let line2_end = "line0\n漢abc\nline2\n".len();
        let ranges = store.visible_ranges(line1_start, line2_end, &tree);

        assert_eq!(
            ranges,
            vec![
                (DiagnosticSeverity::Warning, line1_start..line2_end),
                (
                    DiagnosticSeverity::Error,
                    line1_start..(line1_start + "漢".len()),
                ),
            ]
        );
    }

    #[test]
    fn adjacent_position_wraps_next_and_prev_and_handles_empty() {
        let mut store = DiagnosticsStore::new();
        assert_eq!(
            store.adjacent_position(
                LspPosition::new(0, 0),
                DiagnosticDirection::Next,
                DiagnosticFilter::All,
            ),
            None
        );
        assert_eq!(
            store.adjacent_position(
                LspPosition::new(0, 0),
                DiagnosticDirection::Prev,
                DiagnosticFilter::All,
            ),
            None
        );

        store.replace(vec![
            diag(3, 2, 3, 5, Some(DiagnosticSeverity::Warning), "second"),
            diag(1, 4, 1, 6, Some(DiagnosticSeverity::Error), "first"),
        ]);

        assert_eq!(
            store.adjacent_position(
                LspPosition::new(0, 0),
                DiagnosticDirection::Next,
                DiagnosticFilter::All,
            ),
            Some(LspPosition::new(1, 4))
        );
        assert_eq!(
            store.adjacent_position(
                LspPosition::new(1, 4),
                DiagnosticDirection::Next,
                DiagnosticFilter::All,
            ),
            Some(LspPosition::new(3, 2))
        );
        assert_eq!(
            store.adjacent_position(
                LspPosition::new(3, 2),
                DiagnosticDirection::Next,
                DiagnosticFilter::All,
            ),
            Some(LspPosition::new(1, 4))
        );
        assert_eq!(
            store.adjacent_position(
                LspPosition::new(1, 4),
                DiagnosticDirection::Prev,
                DiagnosticFilter::All,
            ),
            Some(LspPosition::new(3, 2))
        );
        assert_eq!(
            store.adjacent_position(
                LspPosition::new(3, 2),
                DiagnosticDirection::Prev,
                DiagnosticFilter::All,
            ),
            Some(LspPosition::new(1, 4))
        );
    }

    #[test]
    fn adjacent_position_errors_filter_skips_non_errors_and_includes_unspecified() {
        let mut store = DiagnosticsStore::new();
        store.replace(vec![
            diag(0, 0, 0, 2, Some(DiagnosticSeverity::Warning), "warn-only"),
            diag(2, 0, 2, 2, Some(DiagnosticSeverity::Hint), "hint-only"),
        ]);
        assert_eq!(
            store.adjacent_position(
                LspPosition::new(0, 0),
                DiagnosticDirection::Next,
                DiagnosticFilter::Errors,
            ),
            None
        );
        assert_eq!(
            store.adjacent_position(
                LspPosition::new(2, 0),
                DiagnosticDirection::Prev,
                DiagnosticFilter::Errors,
            ),
            None
        );

        store.replace(vec![
            diag(0, 0, 0, 2, Some(DiagnosticSeverity::Warning), "warn-0"),
            diag(1, 4, 1, 6, Some(DiagnosticSeverity::Error), "err-1"),
            diag(2, 0, 2, 2, Some(DiagnosticSeverity::Information), "info-2"),
            diag(3, 2, 3, 5, None, "unspecified-is-err-3"),
            diag(4, 0, 4, 2, Some(DiagnosticSeverity::Hint), "hint-4"),
        ]);

        assert_eq!(
            store.adjacent_position(
                LspPosition::new(0, 0),
                DiagnosticDirection::Next,
                DiagnosticFilter::Errors,
            ),
            Some(LspPosition::new(1, 4))
        );
        assert_eq!(
            store.adjacent_position(
                LspPosition::new(1, 4),
                DiagnosticDirection::Next,
                DiagnosticFilter::Errors,
            ),
            Some(LspPosition::new(3, 2))
        );
        assert_eq!(
            store.adjacent_position(
                LspPosition::new(3, 2),
                DiagnosticDirection::Next,
                DiagnosticFilter::Errors,
            ),
            Some(LspPosition::new(1, 4))
        );
        assert_eq!(
            store.adjacent_position(
                LspPosition::new(4, 0),
                DiagnosticDirection::Prev,
                DiagnosticFilter::Errors,
            ),
            Some(LspPosition::new(3, 2))
        );
        assert_eq!(
            store.adjacent_position(
                LspPosition::new(3, 2),
                DiagnosticDirection::Prev,
                DiagnosticFilter::Errors,
            ),
            Some(LspPosition::new(1, 4))
        );
        assert_eq!(
            store.adjacent_position(
                LspPosition::new(1, 4),
                DiagnosticDirection::Prev,
                DiagnosticFilter::Errors,
            ),
            Some(LspPosition::new(3, 2))
        );
    }

    #[test]
    fn message_text_reads_string_and_markup() {
        let string_diag = diag(0, 0, 0, 1, Some(DiagnosticSeverity::Error), "plain");
        let markup_diag = Diagnostic {
            message: Message::MarkupContent(MarkupContent::new(
                MarkupKind::Markdown,
                "**bold**".to_string(),
            )),
            ..Default::default()
        };
        assert_eq!(message_text(&string_diag), "plain");
        assert_eq!(message_text(&markup_diag), "**bold**");
    }

    #[test]
    fn apply_line_edit_removes_overlapping_and_shifts_trailing_diagnostics() {
        let mut store = DiagnosticsStore::new();
        store.replace(vec![
            diag(0, 0, 0, 2, Some(DiagnosticSeverity::Warning), "before"),
            diag(1, 4, 2, 1, Some(DiagnosticSeverity::Error), "multiline"),
            diag(4, 0, 4, 3, Some(DiagnosticSeverity::Error), "after-err"),
            diag(6, 2, 6, 5, Some(DiagnosticSeverity::Warning), "after-warn"),
        ]);
        assert_eq!(store.counts(), (2, 2));

        // Replace lines 1..=2 with a single line (delta = -1).
        let removed_multiline = store.apply_line_edit(1, 2, 1);
        assert_eq!(removed_multiline.len(), 1);
        assert_eq!(message_text(&removed_multiline[0]), "multiline");
        assert_eq!(store.counts(), (1, 2));
        assert_eq!(store.line_severity(0), Some(DiagnosticSeverity::Warning));
        assert_eq!(store.line_severity(1), None);
        assert_eq!(store.line_severity(2), None);
        assert_eq!(store.line_severity(3), Some(DiagnosticSeverity::Error));
        assert_eq!(store.line_severity(5), Some(DiagnosticSeverity::Warning));

        // Insert two newlines at line 3 (delta = +2): removes line 3, shifts line 5 -> 7.
        let removed_after = store.apply_line_edit(3, 3, 5);
        assert_eq!(removed_after.len(), 1);
        assert_eq!(message_text(&removed_after[0]), "after-err");
        assert_eq!(store.counts(), (0, 2));
        assert_eq!(store.line_severity(3), None);
        assert_eq!(store.line_severity(5), None);
        assert_eq!(store.line_severity(7), Some(DiagnosticSeverity::Warning));

        // Edit on an untouched line with no diagnostics after it is a no-op.
        assert!(store.apply_line_edit(10, 10, 11).is_empty());
        assert_eq!(store.counts(), (0, 2));
    }

    #[test]
    fn remove_matching_clears_exact_diagnostics_and_updates_counts() {
        let d_err = diag(1, 0, 1, 5, Some(DiagnosticSeverity::Error), "fixed error");
        let d_warn = diag(1, 0, 1, 5, Some(DiagnosticSeverity::Warning), "other warn");
        let d_keep = diag(3, 0, 3, 2, Some(DiagnosticSeverity::Error), "keep error");
        let mut store = DiagnosticsStore::new();
        store.replace(vec![d_err.clone(), d_warn, d_keep]);
        assert_eq!(store.counts(), (2, 1));

        assert_eq!(store.take_matching(&[d_err]).len(), 1);
        assert_eq!(store.counts(), (1, 1));
        assert_eq!(store.line_severity(1), Some(DiagnosticSeverity::Warning));
        assert_eq!(store.line_severity(3), Some(DiagnosticSeverity::Error));

        // Non-matching target returns empty and preserves remaining entries.
        assert!(
            store
                .take_matching(&[diag(
                    1,
                    0,
                    1,
                    5,
                    Some(DiagnosticSeverity::Warning),
                    "different message"
                )])
                .is_empty()
        );
        assert_eq!(store.counts(), (1, 1));

        // Restore puts diagnostics back sorted with accurate counts.
        store.restore(vec![diag(
            0,
            0,
            0,
            1,
            Some(DiagnosticSeverity::Error),
            "restored",
        )]);
        assert_eq!(store.counts(), (2, 1));
        assert_eq!(store.line_severity(0), Some(DiagnosticSeverity::Error));
    }

    #[test]
    fn suppressed_save_triggered_diagnostics_survive_stale_republish_and_promote_after_check() {
        let mut rustc_err = diag(2, 4, 2, 10, Some(DiagnosticSeverity::Error), "missing `;`");
        rustc_err.source = Some("rustc".to_string());
        let mut clippy_warn = diag(
            5,
            0,
            5,
            4,
            Some(DiagnosticSeverity::Warning),
            "needless borrow",
        );
        clippy_warn.source = Some("clippy".to_string());
        let mut ra_err = diag(
            2,
            4,
            2,
            10,
            Some(DiagnosticSeverity::Error),
            "Syntax Error: expected SEMICOLON",
        );
        ra_err.source = Some("rust-analyzer".to_string());

        let mut store = DiagnosticsStore::new();
        store.replace(vec![rustc_err.clone(), clippy_warn.clone(), ra_err.clone()]);
        assert_eq!(store.counts(), (2, 1));

        // Insert a blank line at line 0 (shifts line 2 -> 3, line 5 -> 6), then edit line 3.
        assert!(store.apply_line_edit(0, 0, 1).is_empty());
        assert_eq!(store.line_severity(3), Some(DiagnosticSeverity::Error));
        let removed = store.apply_line_edit(3, 3, 3);
        assert_eq!(removed.len(), 2);
        assert_eq!(store.counts(), (0, 1));

        // Stale server republish replays `rustc_err` at its original pre-shift line 2:
        // must stay suppressed while `clippy_warn` remains visible and live `ra_err` is NOT suppressed.
        store.replace(vec![rustc_err.clone(), clippy_warn]);
        assert_eq!(store.counts(), (0, 1));
        assert_eq!(store.line_severity(2), None);

        // Live `rust-analyzer` diagnostic is never suppressed.
        store.replace(vec![rustc_err.clone(), ra_err]);
        assert_eq!(store.counts(), (1, 0));
        assert_eq!(store.line_severity(2), Some(DiagnosticSeverity::Error));

        // Stale End without Begin is ignored.
        assert!(!store.on_external_check_finished());
        store.replace(vec![rustc_err.clone()]);
        assert_eq!(store.counts(), (0, 0));

        // Begin -> edit invalidates in-flight check -> stale End ignored.
        store.on_external_check_started();
        assert!(store.apply_line_edit(0, 0, 0).is_empty());
        assert!(!store.on_external_check_finished());
        assert_eq!(store.counts(), (0, 0));

        // Fresh Begin -> server still reports unfixed `rustc_err` -> End promotes it back.
        store.on_external_check_started();
        store.replace(vec![rustc_err]);
        assert_eq!(store.counts(), (0, 0));
        assert!(store.on_external_check_finished());
        assert_eq!(store.counts(), (1, 0));
    }

    #[test]
    fn severity_color_maps_standard_severities_to_distinct_theme_colors() {
        assert_eq!(severity_color(DiagnosticSeverity::Error), theme::RED);
        assert_eq!(severity_color(DiagnosticSeverity::Warning), theme::YELLOW);
        assert_eq!(severity_color(DiagnosticSeverity::Information), theme::CYAN);
        assert_eq!(severity_color(DiagnosticSeverity::Hint), theme::TEAL);
        assert_eq!(
            severity_color(DiagnosticSeverity::Custom(99)),
            theme::TEXT_MUTED
        );
    }

    #[test]
    fn suppression_is_one_to_one_and_prunes_fixed_diagnostics() {
        let mut err_a = diag(1, 0, 1, 4, Some(DiagnosticSeverity::Error), "missing `;`");
        err_a.source = Some("rustc".to_string());
        let mut err_b = diag(2, 0, 2, 4, Some(DiagnosticSeverity::Error), "missing `;`");
        err_b.source = Some("rustc".to_string());

        let mut store = DiagnosticsStore::new();
        store.replace(vec![err_a.clone(), err_b.clone()]);

        // Clear line 1, then insert a line at 0 so suppressed `err_a.current_range` shifts to line 2.
        assert_eq!(store.apply_line_edit(1, 1, 1).len(), 1);
        assert!(store.apply_line_edit(0, 0, 1).is_empty());

        // Non-remapping server replays both line 1 and line 2: only line 1 is suppressed.
        store.replace(vec![err_a, err_b.clone()]);
        assert_eq!(store.counts(), (1, 0));
        assert_eq!(store.line_severity(1), None);
        assert_eq!(store.line_severity(2), Some(DiagnosticSeverity::Error));

        // Fresh flycheck omits line 1: suppression is pruned so End promotes nothing.
        store.on_external_check_started();
        store.replace(vec![err_b]);
        assert!(!store.on_external_check_finished());
        assert_eq!(store.counts(), (1, 0));
    }
}
