use std::ops::Range;

use crate::{
    buffer::{Buffer, BufferId},
    piece_tree::PieceTree,
    surface::FloatingPane,
    view::{CursorMode, SearchInput, Viewport},
};

use super::{EditorKeyParser, Mode, PendingOperator, file_state::FileState};

/// Owns all per-tab editor state, including the underlying [`Buffer`] and its
/// [`Viewport`].
///
/// Lockstep invariant: `buffer`'s [`PieceTree`] owns node-snapshot undo/redo
/// stacks while `file` ([`FileState`]) owns the metadata-only `UndoRedoState`
/// stacks (`undo_states`/`redo_states`). Every edit, undo, and redo must keep
/// both stacks in lockstep.
pub(super) struct EditorDocument {
    pub(super) mode: Mode,
    pub(super) viewport: Viewport,
    pub(super) buffer: Buffer,
    pub(super) file: FileState,
    pub(super) yank_buffer: String,
    pub(super) yank_is_linewise: bool,
    pub(super) pending_operator: Option<PendingOperator>,
    pub(super) hover_popup: Option<FloatingPane>,
    pub(super) help_popup: Option<FloatingPane>,
    pub(super) keymap: EditorKeyParser,
    pub(super) search_query: Option<String>,
    pub(super) search_direction_forward: bool,
    pub(super) search_input: Option<SearchInput>,
}

impl EditorDocument {
    pub(super) fn new(
        buffer: Buffer,
        initial_content: &str,
        window_width: usize,
        window_height: usize,
        wrap: bool,
        file_path: String,
    ) -> Self {
        let viewport = Viewport::new(window_width, window_height, wrap);
        let file = FileState::new(initial_content, file_path);
        let mut doc = Self {
            mode: Mode::Normal,
            viewport,
            buffer,
            file,
            yank_buffer: String::new(),
            yank_is_linewise: false,
            pending_operator: None,
            hover_popup: None,
            help_popup: None,
            keymap: EditorKeyParser::default(),
            search_query: None,
            search_direction_forward: true,
            search_input: None,
        };
        doc.refresh_window();
        doc
    }

    pub(super) fn id(&self) -> BufferId {
        self.buffer.id()
    }

    pub(super) fn tree(&self) -> &PieceTree {
        self.buffer.tree()
    }

    pub(super) fn is_dirty(&self) -> bool {
        self.buffer.is_dirty()
    }

    pub(super) fn mark_clean(&mut self) {
        self.buffer.mark_clean();
    }

    pub(super) fn mark_dirty(&mut self) {
        self.buffer.mark_dirty();
    }

    pub(super) fn cursor_mode(&self) -> CursorMode {
        match self.mode {
            Mode::Insert => CursorMode::Insert,
            Mode::Visual => CursorMode::Visual,
            Mode::Normal | Mode::Exiting => CursorMode::Normal,
        }
    }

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

    pub(super) fn visible_start_byte(&self) -> usize {
        self.viewport.visible_start_byte()
    }

    pub(super) fn query_range(&self, start: usize) -> Range<usize> {
        self.viewport
            .query_range(start, self.buffer.tree().get_tree_len())
    }

    #[cfg(test)]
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::LineType;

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
}
