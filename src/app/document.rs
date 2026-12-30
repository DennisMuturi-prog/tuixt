use std::{collections::VecDeque, ops::Range, path::Path, rc::Rc};

use gen_lsp_types::{Diagnostic, MessageType, Position as LspPosition, Uri};
use tree_sitter::Point;
use unicode_truncate::UnicodeTruncateStr;

use crate::{
    buffer::{Buffer, BufferId, Editable},
    lsp::path_to_uri,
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

pub(super) fn file_path_to_uri(file_path: &str) -> Option<Uri> {
    if file_path.is_empty() {
        return None;
    }
    path_to_uri(Path::new(file_path))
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

#[derive(Debug)]
pub(super) struct OpenLspDocument {
    uri: Uri,
    version: i32,
    formatting_pending_version: Option<i32>,
}

impl OpenLspDocument {
    #[must_use]
    pub(super) fn uri(&self) -> &Uri {
        &self.uri
    }

    #[must_use]
    pub(super) fn version(&self) -> i32 {
        self.version
    }

    #[must_use]
    pub(super) fn next_version(&self) -> i32 {
        self.version.saturating_add(1)
    }

    pub(super) fn set_version(&mut self, version: i32) {
        self.version = version;
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn formatting_pending_version(&self) -> Option<i32> {
        self.formatting_pending_version
    }

    pub(super) fn set_formatting_pending(&mut self, version: i32) {
        self.formatting_pending_version = Some(version);
    }

    pub(super) fn take_formatting_pending(&mut self) -> Option<i32> {
        self.formatting_pending_version.take()
    }

    pub(super) fn clear_formatting_pending(&mut self) {
        self.formatting_pending_version = None;
    }
}

#[derive(Debug)]
pub(super) enum DocumentLspState {
    NoUri,
    Closed { uri: Uri, version: i32 },
    Open(OpenLspDocument),
}

impl DocumentLspState {
    #[must_use]
    pub(super) fn from_file_path(file_path: &str) -> Self {
        match file_path_to_uri(file_path) {
            Some(uri) => Self::Closed { uri, version: 0 },
            None => Self::NoUri,
        }
    }

    #[must_use]
    pub(super) fn uri(&self) -> Option<&Uri> {
        match self {
            Self::NoUri => None,
            Self::Closed { uri, .. } => Some(uri),
            Self::Open(open) => Some(&open.uri),
        }
    }

    #[must_use]
    pub(super) fn version(&self) -> i32 {
        match self {
            Self::NoUri => 0,
            Self::Closed { version, .. } => *version,
            Self::Open(open) => open.version,
        }
    }

    #[must_use]
    pub(super) fn is_open(&self) -> bool {
        matches!(self, Self::Open(_))
    }

    #[must_use]
    pub(super) fn as_open(&self) -> Option<&OpenLspDocument> {
        match self {
            Self::Open(open) => Some(open),
            Self::NoUri | Self::Closed { .. } => None,
        }
    }

    pub(super) fn as_open_mut(&mut self) -> Option<&mut OpenLspDocument> {
        match self {
            Self::Open(open) => Some(open),
            Self::NoUri | Self::Closed { .. } => None,
        }
    }

    #[must_use]
    pub(super) fn open_params(&self) -> Option<(&Uri, i32)> {
        match self {
            Self::Closed { uri, version } => Some((uri, *version)),
            Self::NoUri | Self::Open(_) => None,
        }
    }

    pub(super) fn mark_opened(&mut self) {
        match std::mem::replace(self, Self::NoUri) {
            Self::Closed { uri, version } => {
                *self = Self::Open(OpenLspDocument {
                    uri,
                    version,
                    formatting_pending_version: None,
                });
            }
            other => *self = other,
        }
    }

    pub(super) fn mark_closed(&mut self) -> Option<Uri> {
        match std::mem::replace(self, Self::NoUri) {
            Self::Open(open) => {
                let closed_uri = open.uri.clone();
                *self = Self::Closed {
                    uri: open.uri,
                    version: open.version,
                };
                Some(closed_uri)
            }
            other => {
                *self = other;
                None
            }
        }
    }

    pub(super) fn clear_formatting_pending(&mut self) {
        if let Some(open) = self.as_open_mut() {
            open.clear_formatting_pending();
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn formatting_pending_version(&self) -> Option<i32> {
        self.as_open()
            .and_then(OpenLspDocument::formatting_pending_version)
    }

    #[cfg(test)]
    pub(super) fn set_open_for_test(&mut self, uri: Uri, version: i32) {
        *self = Self::Open(OpenLspDocument {
            uri,
            version,
            formatting_pending_version: None,
        });
    }

    #[cfg(test)]
    pub(super) fn set_closed_for_test(&mut self, uri: Uri, version: i32) {
        *self = Self::Closed { uri, version };
    }

    #[cfg(test)]
    pub(super) fn set_version_for_test(&mut self, version: i32) {
        match self {
            Self::Closed { version: v, .. } => *v = version,
            Self::Open(open) => open.version = version,
            Self::NoUri => panic!("cannot set version on NoUri document"),
        }
    }
}

/// Whether a line-edit endpoint lies at column 0 of its line (meaning the line
/// itself lies wholly after the edited span) or past column 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EndLineBoundary {
    LineStart,
    WithinLine,
}

impl EndLineBoundary {
    #[must_use]
    const fn from_column(column: usize) -> Self {
        if column == 0 {
            Self::LineStart
        } else {
            Self::WithinLine
        }
    }
}

/// Line-range delta of a single buffer edit in 0-based hard-line coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct LineEdit {
    pub(super) start_line: usize,
    pub(super) old_end_line: usize,
    pub(super) new_end_line: usize,
    pub(super) old_end_boundary: EndLineBoundary,
    pub(super) new_end_boundary: EndLineBoundary,
}

impl LineEdit {
    #[must_use]
    pub(super) const fn new(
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
    pub(super) const fn from_syntax_edit(edit: SyntaxEdit) -> Self {
        Self::new(
            edit.start_position.row,
            edit.old_end_position.row,
            edit.new_end_position.row,
            EndLineBoundary::from_column(edit.old_end_position.column),
            EndLineBoundary::from_column(edit.new_end_position.column),
        )
    }

    #[must_use]
    pub(super) const fn inverted(self) -> Self {
        Self {
            start_line: self.start_line,
            old_end_line: self.new_end_line,
            new_end_line: self.old_end_line,
            old_end_boundary: self.new_end_boundary,
            new_end_boundary: self.old_end_boundary,
        }
    }

    #[must_use]
    pub(super) const fn is_line_count_unchanged(self) -> bool {
        self.old_end_line == self.new_end_line
    }

    fn as_u32_triple(self) -> (u32, u32, u32) {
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
pub(super) enum LineEdits {
    Single(LineEdit),
    Batch(Vec<LineEdit>),
}

/// Outcome of a committed [`EditorDocument`] mutation carrying both optional
/// LSP sync information and exact line-edit deltas for jump-list maintenance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DocumentMutation {
    pub(super) lsp_delta: Option<DocumentEditDelta>,
    pub(super) line_edits: LineEdits,
}

/// Result of attempting to apply a batch of [`ByteEdit`]s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ApplyByteEditsResult {
    Applied(Vec<LineEdit>),
    NoOp,
    OverlappingRejected,
}

#[cfg(test)]
impl ApplyByteEditsResult {
    #[must_use]
    pub(super) const fn outcome(&self) -> ApplyEditsOutcome {
        match self {
            Self::Applied(_) => ApplyEditsOutcome::Applied,
            Self::NoOp => ApplyEditsOutcome::NoOp,
            Self::OverlappingRejected => ApplyEditsOutcome::OverlappingRejected,
        }
    }
}

/// Delta describing an edit committed to an [`EditorDocument`] for optional
/// language-server synchronization.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum DocumentEditDelta {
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
pub(super) struct ByteEdit {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) new_text: String,
}

/// How to reposition the cursor after applying a batch of edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CursorPlacement {
    /// Keep the cursor on the same line and visual column (used for formatting).
    PreserveLineCol,
    /// Shift the cursor byte offset along with preceding edits.
    TrackByteOffset,
}

/// Outcome of attempting to apply a batch of [`ByteEdit`]s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ApplyEditsOutcome {
    Applied,
    NoOp,
    OverlappingRejected,
}

fn byte_offset_to_ts_point(tree: &PieceTree, byte_offset: usize) -> Point {
    let clamped = byte_offset.min(tree.get_tree_len());
    let (line, line_start) = tree.get_line_and_offset_at(clamped);
    Point::new(line, clamped.saturating_sub(line_start))
}

fn byte_offset_to_lsp_position(tree: &PieceTree, byte_offset: usize) -> LspPosition {
    let clamped = byte_offset.min(tree.get_tree_len());
    let (line, line_start) = tree.get_line_and_offset_at(clamped);
    LspPosition::new(
        u32::try_from(line).unwrap_or(u32::MAX),
        tree.utf16_len_in_range(line_start, clamped),
    )
}

fn pre_transition_lsp_range(
    tree: &PieceTree,
    start_byte: usize,
    old_end_byte: usize,
) -> Option<(LspPosition, LspPosition)> {
    let len = tree.get_tree_len();
    if start_byte > old_end_byte || old_end_byte > len {
        return None;
    }
    Some((
        byte_offset_to_lsp_position(tree, start_byte),
        byte_offset_to_lsp_position(tree, old_end_byte),
    ))
}

fn finish_transition_lsp_delta(
    tree: &PieceTree,
    pre_range: Option<(LspPosition, LspPosition)>,
    start_byte: usize,
    new_end_byte: usize,
) -> DocumentEditDelta {
    let Some((start, end)) = pre_range else {
        return DocumentEditDelta::Full;
    };
    let len = tree.get_tree_len();
    if start_byte > new_end_byte || new_end_byte > len {
        return DocumentEditDelta::Full;
    }
    let mut text = String::with_capacity(new_end_byte - start_byte);
    if new_end_byte > start_byte {
        tree.get_sub_text(&mut text, start_byte, new_end_byte - start_byte);
    }
    DocumentEditDelta::Incremental { start, end, text }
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

    fn push_undo_state(&mut self, state: UndoRedoState) {
        if self.undo_states.len() >= MAX_UNDO_HISTORY {
            self.undo_states.pop_front();
        }
        self.undo_states.push_back(state);
    }

    fn push_redo_state(&mut self, state: UndoRedoState) {
        if self.redo_states.len() >= MAX_UNDO_HISTORY {
            self.redo_states.pop_front();
        }
        self.redo_states.push_back(state);
    }

    fn reparse_syntax(&mut self, edit: SyntaxEdit) {
        if let Some(ref mut syntax) = self.syntax {
            syntax.apply_edit(self.buffer.text(), edit);
        }
    }

    fn apply_diagnostics_line_edits(&mut self, line_edits: &LineEdits) -> Vec<Diagnostic> {
        if self.diagnostics.is_empty() {
            return Vec::new();
        }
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
                LspPosition::new(
                    u32::try_from(line).unwrap_or(u32::MAX),
                    tree.utf16_len_in_range(line_start, offset),
                )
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
        self.push_undo_state(snapshot);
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
                    LspPosition::new(
                        u32::try_from(s_line).unwrap_or(u32::MAX),
                        tree.utf16_len_in_range(s_line_start, offset),
                    ),
                    LspPosition::new(
                        u32::try_from(e_line).unwrap_or(u32::MAX),
                        tree.utf16_len_in_range(e_line_start, offset + length),
                    ),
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
        self.push_undo_state(snapshot);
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
        let mut normalized: Vec<(usize, usize, String, usize)> = edits
            .into_iter()
            .enumerate()
            .map(|(idx, e)| {
                let mut start = e.start.min(tree_len);
                let mut end = e.end.min(tree_len);
                if end < start {
                    std::mem::swap(&mut start, &mut end);
                }
                (start, end, e.new_text, idx)
            })
            .collect();

        normalized.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| b.3.cmp(&a.3))
        });

        // Reject overlapping edits rather than corrupting the buffer.
        for pair in normalized.windows(2) {
            if pair[1].1 > pair[0].0 {
                return ApplyByteEditsResult::OverlappingRejected;
            }
        }

        let mut existing = String::new();
        normalized.retain(|(start, end, new_text, _)| {
            if start == end && new_text.is_empty() {
                return false;
            }
            if end - start == new_text.len() {
                existing.clear();
                self.buffer
                    .tree()
                    .get_sub_text(&mut existing, *start, end - start);
                if existing == *new_text {
                    return false;
                }
            }
            true
        });

        if normalized.is_empty() {
            return ApplyByteEditsResult::NoOp;
        }

        let orig_cursor = self.viewport.cursor_index();
        let orig_line = self.current_hard_line();
        let orig_col = self.viewport.line_column();
        let orig_top_line = self.viewport.top_visible_line().hard_line_info.hard_line_no;

        let (Some(min_start), Some(max_old_end)) = (
            normalized.iter().map(|(s, _, _, _)| *s).min(),
            normalized.iter().map(|(_, e, _, _)| *e).max(),
        ) else {
            return ApplyByteEditsResult::NoOp;
        };
        let total_delta: i128 = normalized
            .iter()
            .map(|(s, e, t, _)| {
                let inserted = i128::try_from(t.len()).unwrap_or(i128::MAX);
                let removed = i128::try_from(e.saturating_sub(*s)).unwrap_or(i128::MAX);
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
                .map(|(start, end, new_text, _)| {
                    let (start_line, start_line_off) = tree.get_line_and_offset_at(*start);
                    let (old_end_line, old_end_line_off) = tree.get_line_and_offset_at(*end);
                    let start_col = start.saturating_sub(start_line_off);
                    let old_end_col = end.saturating_sub(old_end_line_off);
                    let added_lines = new_text.bytes().filter(|&b| b == b'\n').count();
                    let new_end_line = start_line.saturating_add(added_lines);
                    let new_end_col = if let Some(last_nl) = new_text.rfind('\n') {
                        new_text.len() - last_nl - 1
                    } else {
                        start_col.saturating_add(new_text.len())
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
        self.buffer.batch_edit(|tree| {
            for (start, end, new_text, _) in &normalized {
                if end > start {
                    tree.delete(*start, end - start);
                }
                if !new_text.is_empty() {
                    tree.insert(new_text, *start);
                }
            }
        });
        batch_byte_edit.new_end_position = byte_offset_to_ts_point(self.buffer.tree(), max_new_end);
        snapshot.edit.new_end_position = batch_byte_edit.new_end_position;
        self.redo_states.clear();

        let new_total_lines = self.buffer.tree().get_line_feed_count() + 1;
        let new_tree_len = self.buffer.tree().get_tree_len();

        let (new_cursor, target_line) = match placement {
            CursorPlacement::PreserveLineCol => {
                let line = orig_line.min(new_total_lines.saturating_sub(1));
                let line_start = self.buffer.tree().get_start_offset_of_a_line(line);
                let mut line_text = String::new();
                self.buffer.tree().get_line_text(line, &mut line_text);
                let trimmed = line_text.trim_end_matches(&['\r', '\n'][..]);
                let (prefix, _) = trimmed.unicode_truncate(orig_col);
                let mut cursor = line_start + prefix.len();
                if !matches!(self.mode, Mode::Insert)
                    && cursor == line_start + trimmed.len()
                    && !trimmed.is_empty()
                {
                    cursor =
                        line_start + trimmed.floor_char_boundary(trimmed.len().saturating_sub(1));
                }
                (cursor.min(new_tree_len), line)
            }
            CursorPlacement::TrackByteOffset => {
                let mut shift: i128 = 0;
                let orig_cursor_i128 = i128::try_from(orig_cursor).unwrap_or(i128::MAX);
                let mut cursor = orig_cursor;
                for (start, end, new_text, _) in normalized.iter().rev() {
                    if *end <= orig_cursor {
                        let inserted = i128::try_from(new_text.len()).unwrap_or(i128::MAX);
                        let removed =
                            i128::try_from(end.saturating_sub(*start)).unwrap_or(i128::MAX);
                        shift = shift.saturating_add(inserted - removed);
                        cursor = usize::try_from(orig_cursor_i128.saturating_add(shift).max(0))
                            .unwrap_or(usize::MAX);
                    } else if *start < orig_cursor {
                        let after_insert = i128::try_from(start.saturating_add(new_text.len()))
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
        };

        self.viewport.reanchor_preserving_top(
            self.buffer.tree(),
            orig_top_line,
            target_line,
            new_cursor,
        );
        self.reparse_syntax(batch_byte_edit);
        let line_edits = LineEdits::Batch(batch_line_edits);
        snapshot.removed_diagnostics = self.apply_diagnostics_line_edits(&line_edits);
        let LineEdits::Batch(batch_line_edits) = line_edits else {
            unreachable!("just constructed LineEdits::Batch");
        };
        snapshot.batch_line_edits.clone_from(&batch_line_edits);
        self.push_undo_state(snapshot);
        ApplyByteEditsResult::Applied(batch_line_edits)
    }

    /// Reverts the most recent edit, keeping undo/redo metadata, viewport,
    /// syntax tree, and diagnostics in lockstep.
    pub(super) fn undo(&mut self) -> Option<DocumentMutation> {
        let previous = self.undo_states.pop_back()?;
        let mut redo_snapshot = self.snapshot(previous.edit);
        let lsp_opened = self.lsp.is_open();
        let pre_range = lsp_opened
            .then(|| {
                pre_transition_lsp_range(
                    self.buffer.tree(),
                    previous.edit.start_byte,
                    previous.edit.new_end_byte,
                )
            })
            .flatten();
        let undone = self.buffer.undo();
        if !undone {
            // Preserve dirty state if UI undo history ever outlived tree history.
            self.buffer.mark_dirty();
        }
        let lsp_delta = lsp_opened.then(|| {
            finish_transition_lsp_delta(
                self.buffer.tree(),
                undone.then_some(pre_range).flatten(),
                previous.edit.start_byte,
                previous.edit.old_end_byte,
            )
        });
        self.viewport.restore_top_and_cursor(
            self.buffer.tree(),
            previous.top_visible_line,
            previous.index,
        );
        let inverse_edit = SyntaxEdit {
            start_byte: previous.edit.start_byte,
            old_end_byte: previous.edit.new_end_byte,
            new_end_byte: previous.edit.old_end_byte,
            start_position: previous.edit.start_position,
            old_end_position: previous.edit.new_end_position,
            new_end_position: previous.edit.old_end_position,
        };
        self.reparse_syntax(inverse_edit);
        let line_edits = if previous.batch_line_edits.is_empty() {
            LineEdits::Single(LineEdit::from_syntax_edit(inverse_edit))
        } else {
            LineEdits::Batch(
                previous
                    .batch_line_edits
                    .iter()
                    .rev()
                    .map(|e| e.inverted())
                    .collect(),
            )
        };
        let redo_removed = self.apply_diagnostics_line_edits(&line_edits);
        self.diagnostics.restore(previous.removed_diagnostics);
        redo_snapshot.removed_diagnostics = redo_removed;
        redo_snapshot.batch_line_edits = previous.batch_line_edits;
        self.push_redo_state(redo_snapshot);
        Some(DocumentMutation {
            lsp_delta,
            line_edits,
        })
    }

    /// Reapplies the most recently undone edit, keeping undo/redo metadata,
    /// viewport, syntax tree, and diagnostics in lockstep.
    pub(super) fn redo(&mut self) -> Option<DocumentMutation> {
        let next = self.redo_states.pop_back()?;
        let mut undo_snapshot = self.snapshot(next.edit);
        let lsp_opened = self.lsp.is_open();
        let pre_range = lsp_opened
            .then(|| {
                pre_transition_lsp_range(
                    self.buffer.tree(),
                    next.edit.start_byte,
                    next.edit.old_end_byte,
                )
            })
            .flatten();
        let redone = self.buffer.redo();
        if !redone {
            // Preserve dirty state if UI redo history ever outlived tree history.
            self.buffer.mark_dirty();
        }
        let lsp_delta = lsp_opened.then(|| {
            finish_transition_lsp_delta(
                self.buffer.tree(),
                redone.then_some(pre_range).flatten(),
                next.edit.start_byte,
                next.edit.new_end_byte,
            )
        });
        self.viewport
            .restore_top_and_cursor(self.buffer.tree(), next.top_visible_line, next.index);
        self.reparse_syntax(next.edit);
        let line_edits = if next.batch_line_edits.is_empty() {
            LineEdits::Single(LineEdit::from_syntax_edit(next.edit))
        } else {
            LineEdits::Batch(next.batch_line_edits.clone())
        };
        let undo_removed = self.apply_diagnostics_line_edits(&line_edits);
        self.diagnostics.restore(next.removed_diagnostics);
        undo_snapshot.removed_diagnostics = undo_removed;
        undo_snapshot.batch_line_edits = next.batch_line_edits;
        self.push_undo_state(undo_snapshot);
        Some(DocumentMutation {
            lsp_delta,
            line_edits,
        })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::LineType;

    fn make_doc(path: &str, content: &str) -> EditorDocument {
        EditorDocument::new(
            Buffer::editable(path, content),
            content,
            40,
            10,
            false,
            path.to_string(),
        )
    }

    fn doc_text(doc: &EditorDocument) -> String {
        let mut s = String::new();
        doc.tree().get_text(&mut s);
        s
    }

    #[test]
    fn new_populates_render_lines_and_queried_count_immediately() {
        let empty = EditorDocument::new(
            Buffer::editable("empty.txt", ""),
            "",
            40,
            5,
            false,
            "empty.txt".to_string(),
        );
        assert_eq!(empty.viewport.render_lines().len(), 1);
        assert_eq!(empty.viewport.render_lines()[0].line_type, LineType::Empty);
        assert_eq!(empty.viewport.no_of_hard_lines_queried(), 0);

        let unwrapped = EditorDocument::new(
            Buffer::editable("nowrap.txt", "alpha\nbeta\ngamma\n"),
            "alpha\nbeta\ngamma\n",
            40,
            5,
            false,
            "nowrap.txt".to_string(),
        );
        assert_eq!(unwrapped.viewport.render_lines().len(), 4);
        assert_eq!(
            unwrapped.viewport.render_lines()[3].line_type,
            LineType::Empty
        );
        assert_eq!(unwrapped.viewport.no_of_hard_lines_queried(), 3);

        let wrapped_text = "word ".repeat(20);
        let wrapped = EditorDocument::new(
            Buffer::editable("wrap.txt", &wrapped_text),
            &wrapped_text,
            10,
            4,
            true,
            "wrap.txt".to_string(),
        );
        assert!(!wrapped.viewport.render_lines().is_empty());
        assert_eq!(wrapped.viewport.no_of_hard_lines_queried(), 1);
    }

    #[test]
    fn insert_delete_undo_redo_maintain_lockstep_and_deltas() {
        let mut doc = make_doc("main.rs", "fn main() {}\n");
        assert!(!doc.is_dirty());
        assert_eq!(doc.undo_len(), 0);
        assert_eq!(doc.redo_len(), 0);

        // Closed document emits no LSP delta, but still reports line edits.
        assert_eq!(doc.insert(0, "// hi\n").unwrap().lsp_delta, None);
        assert!(doc.is_dirty());
        assert_eq!(doc.undo_len(), 1);
        assert_eq!(doc.redo_len(), 0);
        assert_eq!(doc_text(&doc), "// hi\nfn main() {}\n");
        assert_eq!(doc.viewport.cursor_index(), 6);

        // No-op insert/delete do not push undo entries.
        assert_eq!(doc.insert(0, ""), None);
        assert_eq!(doc.delete(0, 0), None);
        assert_eq!(doc.delete(999, 5), None);
        assert_eq!(doc.undo_len(), 1);

        // Open document emits Incremental/Full deltas with UTF-16 positions.
        doc.lsp.mark_opened();
        assert_eq!(
            doc.insert(3, "🦀 ").unwrap().lsp_delta,
            Some(DocumentEditDelta::Incremental {
                start: LspPosition::new(0, 3),
                end: LspPosition::new(0, 3),
                text: "🦀 ".to_string(),
            })
        );
        assert_eq!(doc_text(&doc), "// 🦀 hi\nfn main() {}\n");
        assert_eq!(doc.undo_len(), 2);

        // Deleting after surrogate pair computes UTF-16 end accurately.
        let hi_offset = doc_text(&doc).find("hi").unwrap();
        assert_eq!(
            doc.delete(hi_offset, 2).unwrap().lsp_delta,
            Some(DocumentEditDelta::Incremental {
                start: LspPosition::new(0, 6),
                end: LspPosition::new(0, 8),
                text: String::new(),
            })
        );
        assert_eq!(doc_text(&doc), "// 🦀 \nfn main() {}\n");
        assert_eq!(doc.undo_len(), 3);

        // Undo restores the deleted text via an incremental delta and pushes onto redo stack.
        assert_eq!(
            doc.undo().unwrap().lsp_delta,
            Some(DocumentEditDelta::Incremental {
                start: LspPosition::new(0, 6),
                end: LspPosition::new(0, 6),
                text: "hi".to_string(),
            })
        );
        assert_eq!(doc_text(&doc), "// 🦀 hi\nfn main() {}\n");
        assert_eq!(doc.undo_len(), 2);
        assert_eq!(doc.redo_len(), 1);

        // Redo replays the delete via an incremental delta.
        assert_eq!(
            doc.redo().unwrap().lsp_delta,
            Some(DocumentEditDelta::Incremental {
                start: LspPosition::new(0, 6),
                end: LspPosition::new(0, 8),
                text: String::new(),
            })
        );
        assert_eq!(doc_text(&doc), "// 🦀 \nfn main() {}\n");
        assert_eq!(doc.undo_len(), 3);
        assert_eq!(doc.redo_len(), 0);

        // New edit clears redo stack.
        assert_eq!(
            doc.undo().unwrap().lsp_delta,
            Some(DocumentEditDelta::Incremental {
                start: LspPosition::new(0, 6),
                end: LspPosition::new(0, 6),
                text: "hi".to_string(),
            })
        );
        assert_eq!(doc.redo_len(), 1);
        doc.lsp.mark_closed();
        assert_eq!(doc.insert(0, "/*ok*/").unwrap().lsp_delta, None);
        assert_eq!(doc.redo_len(), 0);

        // Undoing with LSP closed emits no LSP delta; undoing past empty stack returns None cleanly; undo keeps document dirty.
        doc.mark_clean();
        assert!(!doc.is_dirty());
        assert_eq!(doc.undo().unwrap().lsp_delta, None);
        assert!(doc.is_dirty());
        while doc.undo_len() > 0 {
            doc.undo();
        }
        assert_eq!(doc.undo(), None);
        assert_eq!(doc_text(&doc), "fn main() {}\n");
        assert!(doc.is_dirty());
    }

    #[test]
    fn apply_byte_edits_handles_overlap_noop_and_cursor_modes() {
        let mut doc = make_doc("edit.rs", "alpha beta gamma\n");
        doc.mode = Mode::Insert;
        doc.viewport.set_cursor_index(10); // right after "beta"

        // Empty and identical edits are NoOp.
        assert_eq!(
            doc.apply_byte_edits(vec![], CursorPlacement::TrackByteOffset)
                .outcome(),
            ApplyEditsOutcome::NoOp
        );
        assert_eq!(
            doc.apply_byte_edits(
                vec![ByteEdit {
                    start: 0,
                    end: 5,
                    new_text: "alpha".to_string(),
                }],
                CursorPlacement::TrackByteOffset,
            )
            .outcome(),
            ApplyEditsOutcome::NoOp
        );
        assert_eq!(doc.undo_len(), 0);

        // Overlapping edits are rejected without mutating text or undo history.
        assert_eq!(
            doc.apply_byte_edits(
                vec![
                    ByteEdit {
                        start: 0,
                        end: 5,
                        new_text: "AAA".to_string(),
                    },
                    ByteEdit {
                        start: 3,
                        end: 8,
                        new_text: "BBB".to_string(),
                    },
                ],
                CursorPlacement::TrackByteOffset,
            )
            .outcome(),
            ApplyEditsOutcome::OverlappingRejected
        );
        assert_eq!(doc_text(&doc), "alpha beta gamma\n");
        assert_eq!(doc.undo_len(), 0);

        // Same-position inserts preserve original input order and track cursor.
        assert_eq!(
            doc.apply_byte_edits(
                vec![
                    ByteEdit {
                        start: 10,
                        end: 10,
                        new_text: "1".to_string(),
                    },
                    ByteEdit {
                        start: 10,
                        end: 10,
                        new_text: "2".to_string(),
                    },
                ],
                CursorPlacement::TrackByteOffset,
            )
            .outcome(),
            ApplyEditsOutcome::Applied
        );
        assert_eq!(doc_text(&doc), "alpha beta12 gamma\n");
        assert_eq!(doc.viewport.cursor_index(), 12);
        assert_eq!(doc.undo_len(), 1);

        // PreserveLineCol keeps line/column after earlier edit shifts byte offset.
        doc.viewport.set_cursor_index(2);
        let (vp, tree) = doc.viewport_and_tree_mut();
        vp.compute_position_from_index_due_to_insertion(tree);
        assert_eq!(doc.viewport.line_column(), 2);
        assert_eq!(
            doc.apply_byte_edits(
                vec![ByteEdit {
                    start: 0,
                    end: 5,
                    new_text: "ALPHABET".to_string(),
                }],
                CursorPlacement::PreserveLineCol,
            )
            .outcome(),
            ApplyEditsOutcome::Applied
        );
        assert_eq!(doc_text(&doc), "ALPHABET beta12 gamma\n");
        assert_eq!(doc.viewport.line_column(), 2);
        assert_eq!(doc.viewport.cursor_index(), 2);
    }

    #[test]
    fn syntax_reparse_and_highlight_cache_update_on_edit() {
        let mut doc = make_doc("highlight.rs", "fn main() { let x = 1; }\n");
        let range = doc.query_range(doc.visible_start_byte());
        let first = doc
            .highlight_visible_prepared(range.clone())
            .expect("rust syntax");
        let second = doc.highlight_visible_prepared(range).expect("rust syntax");
        assert!(Rc::ptr_eq(&first, &second));

        doc.insert(0, "// comment\n");
        let after_range = doc.query_range(doc.visible_start_byte());
        let after = doc
            .highlight_visible_prepared(after_range)
            .expect("rust syntax");
        assert!(!Rc::ptr_eq(&first, &after));

        // Cursor inside comment is detected accurately after incremental reparse.
        doc.viewport.set_cursor_index(5);
        assert!(doc.is_cursor_in_comment_or_string());
        let fn_pos = doc_text(&doc).find("main").unwrap();
        doc.viewport.set_cursor_index(fn_pos);
        assert!(!doc.is_cursor_in_comment_or_string());
    }

    #[test]
    fn undo_history_is_capped_at_max_undo_history() {
        let mut doc = make_doc("cap.txt", "");
        let edit = SyntaxEdit {
            start_byte: 0,
            old_end_byte: 0,
            new_end_byte: 1,
            start_position: Point::new(0, 0),
            old_end_position: Point::new(0, 0),
            new_end_position: Point::new(0, 1),
        };
        for _ in 0..MAX_UNDO_HISTORY + 5 {
            let state = doc.snapshot(edit);
            doc.push_undo_state(state);
        }
        assert_eq!(doc.undo_len(), MAX_UNDO_HISTORY);
    }

    #[test]
    fn undo_redo_emit_incremental_deltas_for_multiline_batch_and_late_lsp_open() {
        // Edit performed before LSP opens still yields exact incremental deltas once opened.
        let mut doc = make_doc("late.rs", "fn main() {}\n");
        assert_eq!(
            doc.insert(0, "// 🦀 line1\n// line2\n").unwrap().lsp_delta,
            None
        );
        doc.lsp.mark_opened();

        assert_eq!(
            doc.undo().unwrap().lsp_delta,
            Some(DocumentEditDelta::Incremental {
                start: LspPosition::new(0, 0),
                end: LspPosition::new(2, 0),
                text: String::new(),
            })
        );
        assert_eq!(doc_text(&doc), "fn main() {}\n");

        assert_eq!(
            doc.redo().unwrap().lsp_delta,
            Some(DocumentEditDelta::Incremental {
                start: LspPosition::new(0, 0),
                end: LspPosition::new(0, 0),
                text: "// 🦀 line1\n// line2\n".to_string(),
            })
        );
        assert_eq!(doc_text(&doc), "// 🦀 line1\n// line2\nfn main() {}\n");

        // Multi-edit batch undo/redo emits exact bounding-span incremental deltas.
        let mut batch = make_doc("batch.rs", "alpha beta gamma\n");
        batch.lsp.mark_opened();
        assert_eq!(
            batch
                .apply_byte_edits(
                    vec![
                        ByteEdit {
                            start: 0,
                            end: 5,
                            new_text: "ALPHA".to_string(),
                        },
                        ByteEdit {
                            start: 11,
                            end: 16,
                            new_text: "GAMMA".to_string(),
                        },
                    ],
                    CursorPlacement::TrackByteOffset,
                )
                .outcome(),
            ApplyEditsOutcome::Applied
        );
        assert_eq!(doc_text(&batch), "ALPHA beta GAMMA\n");

        assert_eq!(
            batch.undo().unwrap().lsp_delta,
            Some(DocumentEditDelta::Incremental {
                start: LspPosition::new(0, 0),
                end: LspPosition::new(0, 16),
                text: "alpha beta gamma".to_string(),
            })
        );
        assert_eq!(doc_text(&batch), "alpha beta gamma\n");

        assert_eq!(
            batch.redo().unwrap().lsp_delta,
            Some(DocumentEditDelta::Incremental {
                start: LspPosition::new(0, 0),
                end: LspPosition::new(0, 16),
                text: "ALPHA beta GAMMA".to_string(),
            })
        );
        assert_eq!(doc_text(&batch), "ALPHA beta GAMMA\n");
    }
}
