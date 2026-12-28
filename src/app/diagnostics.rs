use std::ops::Range;

use gen_lsp_types::{Diagnostic, DiagnosticSeverity, Message, Position as LspPosition};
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
        DiagnosticSeverity::Hint | DiagnosticSeverity::Custom(_) => theme::TEXT_MUTED,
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

/// Sorted diagnostics with a prefix-max-end index and cached severity counts.
///
/// Invariants maintained by construction:
/// - `entries` is sorted by `(range.start.line, range.start.character, severity_rank)`.
/// - `prefix_max_end.len() == entries.len()`, where `prefix_max_end[i]` is the maximum
///   `range.end.line` across `entries[..=i]`.
/// - `error_count` counts `Error` and unspecified (`None`) diagnostics; `warning_count`
///   counts `Warning` diagnostics.
#[derive(Default)]
pub(super) struct DiagnosticsStore {
    entries: Vec<Diagnostic>,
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
        for diagnostic in &self.entries {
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

    pub(super) fn replace(&mut self, mut diagnostics: Vec<Diagnostic>) {
        diagnostics.sort_by(|a, b| {
            a.range
                .start
                .line
                .cmp(&b.range.start.line)
                .then_with(|| a.range.start.character.cmp(&b.range.start.character))
                .then_with(|| severity_rank(a.severity).cmp(&severity_rank(b.severity)))
        });
        self.entries = diagnostics;
        self.rebuild_index();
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
        if self.entries.is_empty() {
            return Vec::new();
        }
        let line_delta = i64::from(new_end_line) - i64::from(old_end_line);
        let mut removed = Vec::new();
        let mut changed = false;
        let mut i = 0;
        while i < self.entries.len() {
            let d = &mut self.entries[i];
            if d.range.start.line <= old_end_line && d.range.end.line >= start_line {
                removed.push(self.entries.remove(i));
                changed = true;
                continue;
            }
            if d.range.start.line > old_end_line && line_delta != 0 {
                let (Some(new_start), Some(new_end)) = (
                    shift_line(d.range.start.line, line_delta),
                    shift_line(d.range.end.line, line_delta),
                ) else {
                    removed.push(self.entries.remove(i));
                    changed = true;
                    continue;
                };
                d.range.start.line = new_start;
                d.range.end.line = new_end;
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
                .any(|target| diagnostics_match(&self.entries[i], target))
            {
                removed.push(self.entries.remove(i));
            } else {
                i += 1;
            }
        }
        if !removed.is_empty() {
            self.rebuild_index();
        }
        removed
    }

    /// Reinserts diagnostics previously removed by [`Self::take_matching`].
    pub(super) fn restore(&mut self, diagnostics: Vec<Diagnostic>) {
        if diagnostics.is_empty() {
            return;
        }
        let mut entries = std::mem::take(&mut self.entries);
        entries.extend(diagnostics);
        self.replace(entries);
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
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

    pub(super) fn iter(&self) -> std::slice::Iter<'_, Diagnostic> {
        self.entries.iter()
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
}
