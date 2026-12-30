use std::{collections::VecDeque, ops::Range, rc::Rc};

use gen_lsp_types::{Diagnostic, MessageType, Position as LspPosition};
use tree_sitter::Point;
use unicode_truncate::UnicodeTruncateStr;

use crate::{
    buffer::{Buffer, BufferId, Editable},
    piece_tree::{MAX_UNDO_HISTORY, PieceTree},
    render::IndexedStyleLayer,
    surface::FloatingPane,
    syntax::{SyntaxEdit, SyntaxHighlighter},
    view::{CursorMode, SearchInput, TopVisibleLine, Viewport},
};

use super::{
    DocLinesCache, EditorInputParser, Mode, code_actions::CodeActionMenu,
    completion::CompletionSession, diagnostics::DiagnosticsStore, lsp_coordinator::LspRootPolicy,
};

mod diff;
mod edits;
mod lsp;

#[cfg(test)]
mod tests;

pub(super) use edits::{
    ApplyByteEditsResult, ApplyEditsOutcome, ByteEdit, CursorPlacement, DocumentEditDelta,
    DocumentMutation, EndLineBoundary, LineEdit, LineEdits, byte_offset_to_lsp_position,
};
pub(super) use lsp::DocumentLspState;
#[cfg(test)]
pub(super) use lsp::file_path_to_uri;

use edits::{
    NormalizedEdit, byte_offset_to_ts_point, lsp_position_on_line, post_transition_lsp_delta,
    pre_transition_lsp_range,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HistoryDirection {
    Undo,
    Redo,
}

impl HistoryDirection {
    #[must_use]
    const fn opposite(self) -> Self {
        match self {
            Self::Undo => Self::Redo,
            Self::Redo => Self::Undo,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum LspTransition {
    Unchanged,
    Committed(Option<DocumentEditDelta>),
}

struct UndoRedoState {
    top_visible_line: TopVisibleLine,
    index: usize,
    edit: SyntaxEdit,
    removed_diagnostics: Vec<Diagnostic>,
    /// Exact per-edit line ranges in descending byte order for multi-edit
    /// batches. Empty for single-range edits, which derive their line span
    /// from `edit`.
    batch_line_edits: Vec<LineEdit>,
}

/// Owns all per-tab editor state, including the private [`Buffer`], undo/redo
/// metadata stacks, and [`SyntaxHighlighter`].
///
/// Enforced invariant: because `buffer`, `undo_states`, `redo_states`, and
/// `syntax` are private, every mutation flows through [`EditorDocument::insert`],
/// [`EditorDocument::delete`], [`EditorDocument::apply_byte_edits`],
/// [`EditorDocument::undo`], and [`EditorDocument::redo`], keeping the piece
/// tree, dirty flag, undo/redo stacks, viewport, and syntax tree in lockstep.
pub(super) struct EditorDocument {
    buffer: Buffer<Editable>,
    undo_states: VecDeque<UndoRedoState>,
    redo_states: VecDeque<UndoRedoState>,
    syntax: Option<SyntaxHighlighter>,
    pub(super) mode: Mode,
    pub(super) viewport: Viewport,
    pub(super) yank_buffer: String,
    pub(super) yank_is_linewise: bool,
    pub(super) hover_popup: Option<FloatingPane>,
    pub(super) help_popup: Option<FloatingPane>,
    pub(super) input: EditorInputParser,
    pub(super) search_query: Option<String>,
    pub(super) search_direction_forward: bool,
    pub(super) search_input: Option<SearchInput>,
    pub(super) doc_lines_cache: Option<DocLinesCache>,
    pub(super) file_path: String,
    pub(super) lsp: DocumentLspState,
    lsp_root_policy: LspRootPolicy,
    pub(super) completion: CompletionSession,
    pub(super) code_actions: CodeActionMenu,
    pub(super) lsp_status_message: Option<(String, MessageType)>,
    pub(super) diagnostics: DiagnosticsStore,
}

impl EditorDocument {
    pub(super) fn new(
        buffer: Buffer<Editable>,
        initial_content: &str,
        window_width: usize,
        window_height: usize,
        wrap: bool,
        file_path: String,
    ) -> Self {
        let viewport = Viewport::new(window_width, window_height, wrap);
        let syntax = SyntaxHighlighter::for_path(&file_path, initial_content);
        let lsp = DocumentLspState::from_file_path(&file_path);
        let mut doc = Self {
            buffer,
            undo_states: VecDeque::with_capacity(100),
            redo_states: VecDeque::with_capacity(100),
            syntax,
            mode: Mode::Normal,
            viewport,
            yank_buffer: String::new(),
            yank_is_linewise: false,
            hover_popup: None,
            help_popup: None,
            input: EditorInputParser::new(),
            search_query: None,
            search_direction_forward: true,
            search_input: None,
            doc_lines_cache: None,
            file_path,
            lsp,
            lsp_root_policy: LspRootPolicy::DetectFromPath,
            completion: CompletionSession::new(),
            code_actions: CodeActionMenu::new(),
            lsp_status_message: None,
            diagnostics: DiagnosticsStore::new(),
        };
        doc.refresh_window();
        doc
    }

    #[must_use]
    pub(super) fn id(&self) -> BufferId {
        self.buffer.id()
    }

    /// Attaches the [`LspRootPolicy`] used when starting or reusing an LSP session.
    #[must_use]
    pub(super) fn with_lsp_root_policy(mut self, policy: LspRootPolicy) -> Self {
        self.lsp_root_policy = policy;
        self
    }

    /// Returns this document's [`LspRootPolicy`].
    #[must_use]
    pub(super) fn lsp_root_policy(&self) -> &LspRootPolicy {
        &self.lsp_root_policy
    }

    #[must_use]
    pub(super) fn tree(&self) -> &PieceTree {
        self.buffer.tree()
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn text(&self) -> &dyn crate::text::TextSource {
        self.buffer.text()
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn title(&self) -> &str {
        self.buffer.title()
    }

    #[must_use]
    pub(super) fn is_dirty(&self) -> bool {
        self.buffer.is_dirty()
    }

    pub(super) fn mark_clean(&mut self) {
        self.buffer.mark_clean();
    }

    #[cfg(test)]
    pub(super) fn mark_dirty(&mut self) {
        self.buffer.mark_dirty();
    }

    /// Split-borrow accessor giving mutable viewport access alongside a read-only
    /// view of the underlying [`PieceTree`].
    pub(super) fn viewport_and_tree_mut(&mut self) -> (&mut Viewport, &PieceTree) {
        (&mut self.viewport, self.buffer.tree())
    }

    #[must_use]
    pub(super) fn cursor_mode(&self) -> CursorMode {
        match self.mode {
            Mode::Insert => CursorMode::Insert,
            Mode::Visual => CursorMode::Visual,
            Mode::Normal | Mode::Exiting => CursorMode::Normal,
        }
    }

    #[must_use]
    pub(super) fn current_hard_line(&self) -> usize {
        self.viewport.current_hard_line()
    }

    #[cfg(test)]
    pub(super) fn compute_line_starts_with_no_wrap(&mut self) {
        self.viewport
            .compute_line_starts_with_no_wrap(self.buffer.tree());
    }

    #[cfg(test)]
    pub(super) fn compute_line_starts_with_wrap(&mut self) {
        self.viewport
            .compute_line_starts_with_wrap(self.buffer.tree());
    }

    pub(super) fn refresh_window(&mut self) {
        self.viewport.refresh_window(self.buffer.tree());
    }

    #[must_use]
    pub(super) fn visible_start_byte(&self) -> usize {
        self.viewport.visible_start_byte()
    }

    #[must_use]
    pub(super) fn query_range(&self, start: usize) -> Range<usize> {
        self.viewport
            .query_range(start, self.buffer.tree().get_tree_len())
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn has_more_hard_lines(&self) -> bool {
        self.viewport.has_more_hard_lines(self.buffer.tree())
    }

    #[cfg(test)]
    pub(super) fn request_more_lines(&mut self) {
        self.viewport.request_more_lines(self.buffer.tree());
    }

    pub(super) fn resize_viewport(&mut self, width: usize, height: usize) {
        self.viewport.resize(self.buffer.tree(), width, height);
    }

    fn snapshot(&self, edit: SyntaxEdit) -> UndoRedoState {
        UndoRedoState {
            index: self.viewport.cursor_index(),
            top_visible_line: self.viewport.top_visible_line(),
            edit,
            removed_diagnostics: Vec::new(),
            batch_line_edits: Vec::new(),
        }
    }

    fn history_stack_mut(&mut self, direction: HistoryDirection) -> &mut VecDeque<UndoRedoState> {
        match direction {
            HistoryDirection::Undo => &mut self.undo_states,
            HistoryDirection::Redo => &mut self.redo_states,
        }
    }

    fn push_history(&mut self, direction: HistoryDirection, state: UndoRedoState) {
        let stack = self.history_stack_mut(direction);
        if stack.len() >= MAX_UNDO_HISTORY {
            stack.pop_front();
        }
        stack.push_back(state);
    }

    /// Runs `mutate` against the document buffer and, when LSP is open and
    /// `mutate` reports a committed change, captures the [`DocumentEditDelta`]
    /// for `edit`.
    ///
    /// `edit` must be oriented in the direction of the transition:
    /// `start_byte..old_end_byte` describes the pre-transition span and
    /// `start_byte..new_end_byte` describes the post-transition span.
    fn capture_lsp_transition(
        &mut self,
        edit: SyntaxEdit,
        mutate: impl FnOnce(&mut Buffer<Editable>) -> bool,
    ) -> LspTransition {
        if !self.lsp.is_open() {
            return if mutate(&mut self.buffer) {
                LspTransition::Committed(None)
            } else {
                LspTransition::Unchanged
            };
        }
        let pre_len = self.buffer.tree().get_tree_len();
        let pre_range = pre_transition_lsp_range(self.buffer.tree(), edit);
        if !mutate(&mut self.buffer) {
            return LspTransition::Unchanged;
        }
        let delta =
            pre_range.and_then(|range| post_transition_lsp_delta(self.buffer.tree(), range, edit));
        debug_assert!(
            delta.is_some(),
            "LSP transition coordinates out of bounds: start_byte={}, old_end_byte={}, new_end_byte={}, pre_len={pre_len}, post_len={}",
            edit.start_byte,
            edit.old_end_byte,
            edit.new_end_byte,
            self.buffer.tree().get_tree_len(),
        );
        LspTransition::Committed(Some(delta.unwrap_or(DocumentEditDelta::Full)))
    }

    fn reparse_syntax(&mut self, edit: SyntaxEdit) {
        if let Some(ref mut syntax) = self.syntax {
            syntax.apply_edit(self.buffer.text(), edit);
        }
    }

    fn apply_diagnostics_line_edits(&mut self, line_edits: &LineEdits) -> Vec<Diagnostic> {
        match line_edits {
            LineEdits::Single(line_edit) => {
                let (start_l, old_end_l, new_end_l) = line_edit.as_u32_triple();
                self.diagnostics
                    .apply_line_edit(start_l, old_end_l, new_end_l)
            }
            LineEdits::Batch(edits) => {
                let mut removed = Vec::new();
                for &line_edit in edits {
                    let (start_l, old_end_l, new_end_l) = line_edit.as_u32_triple();
                    removed.extend(
                        self.diagnostics
                            .apply_line_edit(start_l, old_end_l, new_end_l),
                    );
                }
                removed
            }
        }
    }

    pub(super) fn is_cursor_in_comment_or_string(&mut self) -> bool {
        let Some(ref mut syntax) = self.syntax else {
            return false;
        };
        let cursor_index = self.viewport.cursor_index();
        syntax.is_in_comment_or_string(self.buffer.text(), cursor_index)
    }

    #[must_use]
    pub(super) fn highlight_visible_prepared(
        &mut self,
        query_range: Range<usize>,
    ) -> Option<Rc<IndexedStyleLayer>> {
        let syntax = self.syntax.as_mut()?;
        let text = self.buffer.text();
        Some(syntax.prepare_window(text, query_range).highlight(text))
    }

    /// Inserts `new_content` at byte `offset` (clamped to the end of the buffer).
    ///
    /// Returns a [`DocumentMutation`] carrying line-edit deltas and an optional
    /// incremental [`DocumentEditDelta`] when `lsp.is_open()` is true.
    pub(super) fn insert(&mut self, offset: usize, new_content: &str) -> Option<DocumentMutation> {
        if new_content.is_empty() {
            return None;
        }
        let lsp_opened = self.lsp.is_open();
        let (offset, start_pos, start_position) = {
            let tree = self.buffer.tree();
            let offset = offset.min(tree.get_tree_len());
            let (line, line_start) = tree.get_line_and_offset_at(offset);
            let start_position = Point::new(line, offset.saturating_sub(line_start));
            let start_pos = if lsp_opened {
                lsp_position_on_line(tree, line, line_start, offset)
            } else {
                LspPosition::default()
            };
            (offset, start_pos, start_position)
        };
        let new_end_position = if let Some(last_nl) = new_content.rfind('\n') {
            let newlines = new_content.bytes().filter(|&b| b == b'\n').count();
            Point::new(
                start_position.row + newlines,
                new_content.len() - last_nl - 1,
            )
        } else {
            Point::new(
                start_position.row,
                start_position.column + new_content.len(),
            )
        };
        let edit = SyntaxEdit {
            start_byte: offset,
            old_end_byte: offset,
            new_end_byte: offset + new_content.len(),
            start_position,
            old_end_position: start_position,
            new_end_position,
        };
        let mut snapshot = self.snapshot(edit);
        self.redo_states.clear();
        self.buffer.mark_dirty();
        let previous_lf_count = self.buffer.tree().get_line_feed_count();
        self.buffer
            .insert_text(offset, new_content)
            .expect("offset clamped to buffer length");
        let current_lf_count = self.buffer.tree().get_line_feed_count();
        let new_hard_lines_added = current_lf_count - previous_lf_count;
        self.viewport.sync_after_insertion(
            self.buffer.tree(),
            offset + new_content.len(),
            new_hard_lines_added,
        );
        self.reparse_syntax(edit);
        let line_edits = LineEdits::Single(LineEdit::from_syntax_edit(edit));
        snapshot.removed_diagnostics = self.apply_diagnostics_line_edits(&line_edits);
        self.push_history(HistoryDirection::Undo, snapshot);
        Some(DocumentMutation {
            lsp_delta: lsp_opened.then(|| DocumentEditDelta::Incremental {
                start: start_pos,
                end: start_pos,
                text: new_content.to_string(),
            }),
            line_edits,
        })
    }

    /// Deletes up to `length` bytes starting at byte `offset`.
    ///
    /// Returns a [`DocumentMutation`] carrying line-edit deltas and an optional
    /// incremental [`DocumentEditDelta`] when `lsp.is_open()` is true.
    pub(super) fn delete(&mut self, offset: usize, length: usize) -> Option<DocumentMutation> {
        let tree_len = self.buffer.tree().get_tree_len();
        if length == 0 || offset >= tree_len {
            return None;
        }
        let length = length.min(tree_len - offset);
        let lsp_opened = self.lsp.is_open();
        let (start_pos, end_pos, start_position, old_end_position) = {
            let tree = self.buffer.tree();
            let (s_line, s_line_start) = tree.get_line_and_offset_at(offset);
            let start_position = Point::new(s_line, offset.saturating_sub(s_line_start));
            let (e_line, e_line_start) =
                if length == 1 && tree.get_bytes_starting_at(offset).first() != Some(&b'\n') {
                    (s_line, s_line_start)
                } else {
                    tree.get_line_and_offset_at(offset + length)
                };
            let old_end_position =
                Point::new(e_line, (offset + length).saturating_sub(e_line_start));
            let (start_pos, end_pos) = if lsp_opened {
                (
                    lsp_position_on_line(tree, s_line, s_line_start, offset),
                    lsp_position_on_line(tree, e_line, e_line_start, offset + length),
                )
            } else {
                (LspPosition::default(), LspPosition::default())
            };
            (start_pos, end_pos, start_position, old_end_position)
        };
        let edit = SyntaxEdit {
            start_byte: offset,
            old_end_byte: offset + length,
            new_end_byte: offset,
            start_position,
            old_end_position,
            new_end_position: start_position,
        };
        let mut snapshot = self.snapshot(edit);
        self.redo_states.clear();
        self.buffer.mark_dirty();
        let previous_lf_count = self.buffer.tree().get_line_feed_count();
        self.buffer
            .delete_range(offset, offset + length)
            .expect("offset clamped to buffer length");
        let current_lf_count = self.buffer.tree().get_line_feed_count();
        let removed_lines_count = previous_lf_count - current_lf_count;
        self.viewport
            .sync_after_deletion(self.buffer.tree(), offset, removed_lines_count);
        self.reparse_syntax(edit);
        let line_edits = LineEdits::Single(LineEdit::from_syntax_edit(edit));
        snapshot.removed_diagnostics = self.apply_diagnostics_line_edits(&line_edits);
        self.push_history(HistoryDirection::Undo, snapshot);
        Some(DocumentMutation {
            lsp_delta: lsp_opened.then(|| DocumentEditDelta::Incremental {
                start: start_pos,
                end: end_pos,
                text: String::new(),
            }),
            line_edits,
        })
    }

    /// Applies a batch of non-overlapping UTF-8 [`ByteEdit`]s as a single undo step.
    ///
    /// Returns [`ApplyByteEditsResult::OverlappingRejected`] without modifying the document
    /// if any two edit ranges overlap.
    pub(super) fn apply_byte_edits(
        &mut self,
        edits: Vec<ByteEdit>,
        placement: CursorPlacement,
    ) -> ApplyByteEditsResult {
        if edits.is_empty() {
            return ApplyByteEditsResult::NoOp;
        }
        let tree_len = self.buffer.tree().get_tree_len();
        let mut normalized: Vec<NormalizedEdit> = edits
            .into_iter()
            .enumerate()
            .map(|(orig_idx, e)| {
                let mut start = e.start.min(tree_len);
                let mut end = e.end.min(tree_len);
                if end < start {
                    std::mem::swap(&mut start, &mut end);
                }
                NormalizedEdit {
                    start,
                    end,
                    new_text: e.new_text,
                    orig_idx,
                }
            })
            .collect();

        normalized.sort_by(|a, b| {
            b.start
                .cmp(&a.start)
                .then_with(|| b.end.cmp(&a.end))
                .then_with(|| b.orig_idx.cmp(&a.orig_idx))
        });

        // Reject overlapping edits rather than corrupting the buffer.
        for pair in normalized.windows(2) {
            if pair[1].end > pair[0].start {
                return ApplyByteEditsResult::OverlappingRejected;
            }
        }

        let edit_cursor_target = match placement {
            CursorPlacement::EditOffset {
                edit_index,
                byte_offset,
            } => normalized
                .iter()
                .find(|edit| edit.orig_idx == edit_index)
                .map(|edit| {
                    (
                        edit.start,
                        edit.end,
                        edit.orig_idx,
                        byte_offset.min(edit.new_text.len()),
                    )
                }),
            CursorPlacement::PreserveLineCol
            | CursorPlacement::TrackByteOffset
            | CursorPlacement::WorkspaceEdit => None,
        };

        let mut existing = String::new();
        normalized.retain(|edit| {
            if edit.start == edit.end && edit.new_text.is_empty() {
                return false;
            }
            if edit.end - edit.start == edit.new_text.len() {
                existing.clear();
                self.buffer
                    .tree()
                    .get_sub_text(&mut existing, edit.start, edit.end - edit.start);
                if existing == edit.new_text {
                    return false;
                }
            }
            true
        });

        if matches!(placement, CursorPlacement::WorkspaceEdit) {
            normalized = diff::minimize_normalized_edits(self.buffer.tree(), normalized);
        }

        if normalized.is_empty() {
            return ApplyByteEditsResult::NoOp;
        }

        let orig_cursor = self.viewport.cursor_index();
        let orig_line = self.current_hard_line();
        let orig_col = self.viewport.line_column();
        let orig_top_line = self.viewport.top_visible_line().hard_line_info.hard_line_no;
        let containing_edit_start_line = match placement {
            CursorPlacement::WorkspaceEdit => normalized
                .iter()
                .rev()
                .find(|edit| edit.start < orig_cursor && orig_cursor < edit.end)
                .map(|edit| self.buffer.tree().get_line_and_offset_at(edit.start).0),
            CursorPlacement::PreserveLineCol
            | CursorPlacement::TrackByteOffset
            | CursorPlacement::EditOffset { .. } => None,
        };

        let (Some(min_start), Some(max_old_end)) = (
            normalized.iter().map(|e| e.start).min(),
            normalized.iter().map(|e| e.end).max(),
        ) else {
            return ApplyByteEditsResult::NoOp;
        };
        let total_delta: i128 = normalized
            .iter()
            .map(|e| {
                let inserted = i128::try_from(e.new_text.len()).unwrap_or(i128::MAX);
                let removed = i128::try_from(e.end.saturating_sub(e.start)).unwrap_or(i128::MAX);
                inserted - removed
            })
            .fold(0i128, i128::saturating_add);
        let max_old_end_i128 = i128::try_from(max_old_end).unwrap_or(i128::MAX);
        let min_start_i128 = i128::try_from(min_start).unwrap_or(i128::MAX);
        let max_new_end = usize::try_from(
            max_old_end_i128
                .saturating_add(total_delta)
                .max(min_start_i128),
        )
        .unwrap_or(usize::MAX);
        let mut batch_byte_edit = SyntaxEdit {
            start_byte: min_start,
            old_end_byte: max_old_end,
            new_end_byte: max_new_end,
            start_position: byte_offset_to_ts_point(self.buffer.tree(), min_start),
            old_end_position: byte_offset_to_ts_point(self.buffer.tree(), max_old_end),
            new_end_position: Point::new(0, 0),
        };

        let batch_line_edits: Vec<LineEdit> = {
            let tree = self.buffer.tree();
            normalized
                .iter()
                .map(|edit| {
                    let (start_line, start_line_off) = tree.get_line_and_offset_at(edit.start);
                    let (old_end_line, old_end_line_off) = tree.get_line_and_offset_at(edit.end);
                    let start_col = edit.start.saturating_sub(start_line_off);
                    let old_end_col = edit.end.saturating_sub(old_end_line_off);
                    let added_lines = edit.new_text.bytes().filter(|&b| b == b'\n').count();
                    let new_end_line = start_line.saturating_add(added_lines);
                    let new_end_col = if let Some(last_nl) = edit.new_text.rfind('\n') {
                        edit.new_text.len() - last_nl - 1
                    } else {
                        start_col.saturating_add(edit.new_text.len())
                    };
                    LineEdit::new(
                        start_line,
                        old_end_line,
                        new_end_line,
                        EndLineBoundary::from_column(old_end_col),
                        EndLineBoundary::from_column(new_end_col),
                    )
                })
                .collect()
        };

        let mut snapshot = self.snapshot(batch_byte_edit);
        let LspTransition::Committed(lsp_delta) =
            self.capture_lsp_transition(batch_byte_edit, |buffer| {
                buffer.batch_edit(|tree| {
                    for edit in &normalized {
                        if edit.end > edit.start {
                            tree.delete(edit.start, edit.end - edit.start);
                        }
                        if !edit.new_text.is_empty() {
                            tree.insert(&edit.new_text, edit.start);
                        }
                    }
                });
                true
            })
        else {
            return ApplyByteEditsResult::NoOp;
        };
        batch_byte_edit.new_end_position = byte_offset_to_ts_point(self.buffer.tree(), max_new_end);
        snapshot.edit.new_end_position = batch_byte_edit.new_end_position;
        self.redo_states.clear();

        let new_total_lines = self.buffer.tree().get_line_feed_count() + 1;
        let new_tree_len = self.buffer.tree().get_tree_len();

        let (new_cursor, target_line) = match placement {
            CursorPlacement::PreserveLineCol => {
                let line = orig_line.min(new_total_lines.saturating_sub(1));
                let cursor = self.cursor_at_line_and_visual_col(line, orig_col, new_tree_len);
                (cursor, line)
            }
            CursorPlacement::TrackByteOffset => {
                let mut shift: i128 = 0;
                let orig_cursor_i128 = i128::try_from(orig_cursor).unwrap_or(i128::MAX);
                let mut cursor = orig_cursor;
                for edit in normalized.iter().rev() {
                    if edit.end <= orig_cursor {
                        let inserted = i128::try_from(edit.new_text.len()).unwrap_or(i128::MAX);
                        let removed = i128::try_from(edit.end.saturating_sub(edit.start))
                            .unwrap_or(i128::MAX);
                        shift = shift.saturating_add(inserted - removed);
                        cursor = usize::try_from(orig_cursor_i128.saturating_add(shift).max(0))
                            .unwrap_or(usize::MAX);
                    } else if edit.start < orig_cursor {
                        let after_insert =
                            i128::try_from(edit.start.saturating_add(edit.new_text.len()))
                                .unwrap_or(i128::MAX);
                        cursor = usize::try_from(after_insert.saturating_add(shift).max(0))
                            .unwrap_or(usize::MAX);
                        break;
                    } else {
                        break;
                    }
                }
                let cursor = cursor.min(new_tree_len);
                let (line, _) = self.buffer.tree().get_line_and_offset_at(cursor);
                (cursor, line)
            }
            CursorPlacement::WorkspaceEdit => {
                let mut shift: i128 = 0;
                let orig_cursor_i128 = i128::try_from(orig_cursor).unwrap_or(i128::MAX);
                let mut inside_edit: Option<(usize, usize, bool)> = None;
                for edit in normalized.iter().rev() {
                    if edit.end <= orig_cursor {
                        let inserted = i128::try_from(edit.new_text.len()).unwrap_or(i128::MAX);
                        let removed = i128::try_from(edit.end.saturating_sub(edit.start))
                            .unwrap_or(i128::MAX);
                        shift = shift.saturating_add(inserted - removed);
                    } else if edit.start < orig_cursor {
                        let new_start = usize::try_from(
                            i128::try_from(edit.start)
                                .unwrap_or(i128::MAX)
                                .saturating_add(shift)
                                .max(0),
                        )
                        .unwrap_or(usize::MAX)
                        .min(new_tree_len);
                        let new_end = new_start
                            .saturating_add(edit.new_text.len())
                            .min(new_tree_len);
                        inside_edit = Some((new_start, new_end, edit.new_text.is_empty()));
                        break;
                    } else {
                        break;
                    }
                }
                if let Some((new_start, new_end, is_pure_deletion)) = inside_edit {
                    if is_pure_deletion {
                        let cursor = self.buffer.tree().floor_char_boundary(new_start);
                        let (line, _) = self.buffer.tree().get_line_and_offset_at(cursor);
                        (cursor, line)
                    } else {
                        let (new_start_line, _) =
                            self.buffer.tree().get_line_and_offset_at(new_start);
                        let (new_end_line, _) = self.buffer.tree().get_line_and_offset_at(new_end);
                        let rel_line = orig_line
                            .saturating_sub(containing_edit_start_line.unwrap_or(orig_line));
                        let line = new_start_line
                            .saturating_add(rel_line)
                            .min(new_end_line)
                            .min(new_total_lines.saturating_sub(1));
                        let cursor =
                            self.cursor_at_line_and_visual_col(line, orig_col, new_tree_len);
                        (cursor, line)
                    }
                } else {
                    let raw_cursor = usize::try_from(orig_cursor_i128.saturating_add(shift).max(0))
                        .unwrap_or(usize::MAX)
                        .min(new_tree_len);
                    let cursor = self.buffer.tree().floor_char_boundary(raw_cursor);
                    let (line, _) = self.buffer.tree().get_line_and_offset_at(cursor);
                    (cursor, line)
                }
            }
            CursorPlacement::EditOffset { .. } => {
                let raw_cursor = if let Some((target_start, target_end, target_idx, byte_offset)) =
                    edit_cursor_target
                {
                    let mut shift: i128 = 0;
                    for edit in normalized.iter().rev() {
                        if (edit.start, edit.end, edit.orig_idx)
                            < (target_start, target_end, target_idx)
                        {
                            let inserted = i128::try_from(edit.new_text.len()).unwrap_or(i128::MAX);
                            let removed = i128::try_from(edit.end.saturating_sub(edit.start))
                                .unwrap_or(i128::MAX);
                            shift = shift.saturating_add(inserted - removed);
                        } else {
                            break;
                        }
                    }
                    let base = i128::try_from(target_start)
                        .unwrap_or(i128::MAX)
                        .saturating_add(shift)
                        .max(0);
                    usize::try_from(base)
                        .unwrap_or(usize::MAX)
                        .saturating_add(byte_offset)
                        .min(new_tree_len)
                } else {
                    orig_cursor.min(new_tree_len)
                };
                let cursor = self.buffer.tree().floor_char_boundary(raw_cursor);
                let (line, _) = self.buffer.tree().get_line_and_offset_at(cursor);
                (cursor, line)
            }
        };

        self.viewport.reanchor_preserving_top(
            self.buffer.tree(),
            orig_top_line,
            target_line,
            new_cursor,
        );
        self.reparse_syntax(batch_byte_edit);
        snapshot.batch_line_edits = batch_line_edits.clone();
        let line_edits = LineEdits::Batch(batch_line_edits);
        snapshot.removed_diagnostics = self.apply_diagnostics_line_edits(&line_edits);
        self.push_history(HistoryDirection::Undo, snapshot);
        ApplyByteEditsResult::Applied(DocumentMutation {
            lsp_delta,
            line_edits,
        })
    }

    fn cursor_at_line_and_visual_col(
        &self,
        line: usize,
        visual_col: usize,
        tree_len: usize,
    ) -> usize {
        let line_start = self.buffer.tree().get_start_offset_of_a_line(line);
        let mut line_text = String::new();
        self.buffer.tree().get_line_text(line, &mut line_text);
        let trimmed = line_text.trim_end_matches(&['\r', '\n'][..]);
        let (prefix, _) = trimmed.unicode_truncate(visual_col);
        let mut cursor = line_start + prefix.len();
        if !matches!(self.mode, Mode::Insert)
            && cursor == line_start + trimmed.len()
            && !trimmed.is_empty()
        {
            cursor = line_start + trimmed.floor_char_boundary(trimmed.len().saturating_sub(1));
        }
        cursor.min(tree_len)
    }

    fn apply_history_step(&mut self, direction: HistoryDirection) -> Option<DocumentMutation> {
        let entry = self.history_stack_mut(direction).pop_back()?;
        let mut opposite_snapshot = self.snapshot(entry.edit);
        let applied_edit = match direction {
            HistoryDirection::Undo => entry.edit.inverted(),
            HistoryDirection::Redo => entry.edit,
        };
        let LspTransition::Committed(lsp_delta) =
            self.capture_lsp_transition(applied_edit, |buffer| match direction {
                HistoryDirection::Undo => buffer.undo(),
                HistoryDirection::Redo => buffer.redo(),
            })
        else {
            debug_assert!(
                false,
                "history lockstep violated on {direction:?}: metadata stack had an entry but buffer history could not step"
            );
            return None;
        };
        self.viewport.restore_top_and_cursor(
            self.buffer.tree(),
            entry.top_visible_line,
            entry.index,
        );
        self.reparse_syntax(applied_edit);
        let line_edits = if entry.batch_line_edits.is_empty() {
            LineEdits::Single(LineEdit::from_syntax_edit(applied_edit))
        } else {
            match direction {
                HistoryDirection::Undo => LineEdits::Batch(
                    entry
                        .batch_line_edits
                        .iter()
                        .rev()
                        .map(|e| e.inverted())
                        .collect(),
                ),
                HistoryDirection::Redo => LineEdits::Batch(entry.batch_line_edits.clone()),
            }
        };
        let opposite_removed = self.apply_diagnostics_line_edits(&line_edits);
        self.diagnostics.restore(entry.removed_diagnostics);
        opposite_snapshot.removed_diagnostics = opposite_removed;
        opposite_snapshot.batch_line_edits = entry.batch_line_edits;
        self.push_history(direction.opposite(), opposite_snapshot);
        Some(DocumentMutation {
            lsp_delta,
            line_edits,
        })
    }

    /// Reverts the most recent edit, keeping undo/redo metadata, viewport,
    /// syntax tree, and diagnostics in lockstep.
    pub(super) fn undo(&mut self) -> Option<DocumentMutation> {
        self.apply_history_step(HistoryDirection::Undo)
    }

    /// Reapplies the most recently undone edit, keeping undo/redo metadata,
    /// viewport, syntax tree, and diagnostics in lockstep.
    pub(super) fn redo(&mut self) -> Option<DocumentMutation> {
        self.apply_history_step(HistoryDirection::Redo)
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn byte_offset_to_ts_point(&self, byte_offset: usize) -> Point {
        byte_offset_to_ts_point(self.buffer.tree(), byte_offset)
    }

    #[cfg(test)]
    pub(super) fn disable_syntax(&mut self) {
        self.syntax = None;
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn syntax(&self) -> Option<&SyntaxHighlighter> {
        self.syntax.as_ref()
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn undo_len(&self) -> usize {
        self.undo_states.len()
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn redo_len(&self) -> usize {
        self.redo_states.len()
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn last_undo_edit(&self) -> Option<SyntaxEdit> {
        self.undo_states.back().map(|s| s.edit)
    }
}
