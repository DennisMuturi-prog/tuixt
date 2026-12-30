use gen_lsp_types::Position as LspPosition;
use tree_sitter::Point;

use crate::{piece_tree::PieceTree, syntax::SyntaxEdit};

/// Whether a line-edit endpoint lies at column 0 of its line (meaning the line
/// itself lies wholly after the edited span) or past column 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum EndLineBoundary {
    LineStart,
    WithinLine,
}

impl EndLineBoundary {
    #[must_use]
    pub(super) const fn from_column(column: usize) -> Self {
        if column == 0 {
            Self::LineStart
        } else {
            Self::WithinLine
        }
    }
}

/// Line-range delta of a single buffer edit in 0-based hard-line coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) struct LineEdit {
    pub(in crate::app) start_line: usize,
    pub(in crate::app) old_end_line: usize,
    pub(in crate::app) new_end_line: usize,
    pub(in crate::app) old_end_boundary: EndLineBoundary,
    pub(in crate::app) new_end_boundary: EndLineBoundary,
}

impl LineEdit {
    #[must_use]
    pub(in crate::app) const fn new(
        start_line: usize,
        old_end_line: usize,
        new_end_line: usize,
        old_end_boundary: EndLineBoundary,
        new_end_boundary: EndLineBoundary,
    ) -> Self {
        Self {
            start_line,
            old_end_line,
            new_end_line,
            old_end_boundary,
            new_end_boundary,
        }
    }

    #[must_use]
    pub(in crate::app) const fn from_syntax_edit(edit: SyntaxEdit) -> Self {
        Self::new(
            edit.start_position.row,
            edit.old_end_position.row,
            edit.new_end_position.row,
            EndLineBoundary::from_column(edit.old_end_position.column),
            EndLineBoundary::from_column(edit.new_end_position.column),
        )
    }

    #[must_use]
    pub(in crate::app) const fn inverted(self) -> Self {
        Self {
            start_line: self.start_line,
            old_end_line: self.new_end_line,
            new_end_line: self.old_end_line,
            old_end_boundary: self.new_end_boundary,
            new_end_boundary: self.old_end_boundary,
        }
    }

    #[must_use]
    pub(in crate::app) const fn is_line_count_unchanged(self) -> bool {
        self.old_end_line == self.new_end_line
    }

    #[must_use]
    pub(super) fn as_u32_triple(self) -> (u32, u32, u32) {
        (
            u32::try_from(self.start_line).unwrap_or(u32::MAX),
            u32::try_from(self.old_end_line).unwrap_or(u32::MAX),
            u32::try_from(self.new_end_line).unwrap_or(u32::MAX),
        )
    }
}

/// Line-edit payload emitted by committed document mutations.
///
/// `Single` avoids heap allocation; `Batch` carries per-edit deltas in
/// application order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) enum LineEdits {
    Single(LineEdit),
    Batch(Vec<LineEdit>),
}

/// Outcome of a committed [`EditorDocument`](super::EditorDocument) mutation
/// carrying both optional LSP sync information and exact line-edit deltas for
/// jump-list maintenance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) struct DocumentMutation {
    pub(in crate::app) lsp_delta: Option<DocumentEditDelta>,
    pub(in crate::app) line_edits: LineEdits,
}

/// Result of attempting to apply a batch of [`ByteEdit`]s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) enum ApplyByteEditsResult {
    Applied(DocumentMutation),
    NoOp,
    OverlappingRejected,
}

#[cfg(test)]
impl ApplyByteEditsResult {
    #[must_use]
    pub(in crate::app) const fn outcome(&self) -> ApplyEditsOutcome {
        match self {
            Self::Applied(_) => ApplyEditsOutcome::Applied,
            Self::NoOp => ApplyEditsOutcome::NoOp,
            Self::OverlappingRejected => ApplyEditsOutcome::OverlappingRejected,
        }
    }
}

/// Delta describing an edit committed to an [`EditorDocument`](super::EditorDocument)
/// for optional language-server synchronization.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) enum DocumentEditDelta {
    /// Pre-edit UTF-16 range and replacement text (emitted when `lsp.is_open()` is true).
    Incremental {
        start: LspPosition,
        end: LspPosition,
        text: String,
    },
    /// Fallback full-document sync when an incremental range cannot be derived.
    Full,
}

/// A single replacement edit expressed in native UTF-8 byte offsets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) struct ByteEdit {
    pub(in crate::app) start: usize,
    pub(in crate::app) end: usize,
    pub(in crate::app) new_text: String,
}

/// Clamped, validated replacement edit retaining its original batch index for
/// stable same-position ordering and `EditOffset` lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct NormalizedEdit {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) new_text: String,
    pub(super) orig_idx: usize,
}

/// How to reposition the cursor after applying a batch of edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum CursorPlacement {
    /// Keep the cursor on the same line and visual column (used for formatting).
    PreserveLineCol,
    /// Shift the cursor byte offset along with preceding edits.
    TrackByteOffset,
    /// Minimize noisy multi-line LSP edit batches, shift the cursor across
    /// preceding edits, and preserve relative line/column when the cursor lies
    /// inside a replacement edit (used for LSP `WorkspaceEdit` code actions).
    WorkspaceEdit,
    /// Place the cursor at `byte_offset` bytes inside the replacement text of `edits[edit_index]`.
    EditOffset {
        edit_index: usize,
        byte_offset: usize,
    },
}

/// Outcome of attempting to apply a batch of [`ByteEdit`]s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum ApplyEditsOutcome {
    Applied,
    NoOp,
    OverlappingRejected,
}

#[must_use]
pub(super) fn byte_offset_to_ts_point(tree: &PieceTree, byte_offset: usize) -> Point {
    let clamped = byte_offset.min(tree.get_tree_len());
    let (line, line_start) = tree.get_line_and_offset_at(clamped);
    Point::new(line, clamped.saturating_sub(line_start))
}

/// Computes an LSP UTF-16 [`LspPosition`] when the caller has already resolved
/// the containing `line` and `line_start` byte offset for `byte_offset`.
#[must_use]
pub(super) fn lsp_position_on_line(
    tree: &PieceTree,
    line: usize,
    line_start: usize,
    byte_offset: usize,
) -> LspPosition {
    LspPosition::new(
        u32::try_from(line).unwrap_or(u32::MAX),
        tree.utf16_len_in_range(line_start, byte_offset),
    )
}

/// Converts a UTF-8 byte offset (clamped to the document length) into an LSP
/// UTF-16 [`LspPosition`].
#[must_use]
pub(in crate::app) fn byte_offset_to_lsp_position(
    tree: &PieceTree,
    byte_offset: usize,
) -> LspPosition {
    let clamped = byte_offset.min(tree.get_tree_len());
    let (line, line_start) = tree.get_line_and_offset_at(clamped);
    lsp_position_on_line(tree, line, line_start, clamped)
}

/// Computes the pre-transition UTF-16 LSP range covered by `edit.start_byte..edit.old_end_byte`.
///
/// Returns `None` if `edit`'s pre-transition byte span is inverted or out of bounds.
#[must_use]
pub(super) fn pre_transition_lsp_range(
    tree: &PieceTree,
    edit: SyntaxEdit,
) -> Option<(LspPosition, LspPosition)> {
    let len = tree.get_tree_len();
    if edit.start_byte > edit.old_end_byte || edit.old_end_byte > len {
        return None;
    }
    let start = byte_offset_to_lsp_position(tree, edit.start_byte);
    if edit.start_byte == edit.old_end_byte {
        return Some((start, start));
    }
    Some((start, byte_offset_to_lsp_position(tree, edit.old_end_byte)))
}

/// Extracts an incremental LSP delta from `tree` after applying `edit`, pairing
/// `pre_range` with the post-transition text in `edit.start_byte..edit.new_end_byte`.
///
/// Returns `None` if `edit`'s post-transition byte span is inverted or out of bounds.
#[must_use]
pub(super) fn post_transition_lsp_delta(
    tree: &PieceTree,
    (start, end): (LspPosition, LspPosition),
    edit: SyntaxEdit,
) -> Option<DocumentEditDelta> {
    let len = tree.get_tree_len();
    if edit.start_byte > edit.new_end_byte || edit.new_end_byte > len {
        return None;
    }
    let mut text = String::with_capacity(edit.new_end_byte - edit.start_byte);
    if edit.new_end_byte > edit.start_byte {
        tree.get_sub_text(
            &mut text,
            edit.start_byte,
            edit.new_end_byte - edit.start_byte,
        );
    }
    Some(DocumentEditDelta::Incremental { start, end, text })
}
