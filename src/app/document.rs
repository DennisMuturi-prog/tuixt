use std::ops::Range;

use crate::{
    buffer::{Buffer, BufferId},
    piece_tree::PieceTree,
    surface::FloatingPane,
    view::{BufferView, HardLineInfo, NormalKeyParser, SearchInput, TopVisibleLine, Viewport},
};

use super::{Mode, PendingOperator, file_state::FileState};

/// Owns all per-tab editor state, including the underlying [`Buffer`] and its
/// [`Viewport`].
///
/// Lockstep invariant: `buffer`'s [`PieceTree`] owns node-snapshot undo/redo
/// stacks while `file` ([`FileState`]) owns the metadata-only `UndoRedoState`
/// stacks (`undo_states`/`redo_states`). Every edit, undo, and redo must keep
/// both stacks in lockstep.
pub(super) struct EditorDocument {
    pub(super) mode: Mode,
    pub(super) view: BufferView,
    pub(super) viewport: Viewport,
    pub(super) buffer: Buffer,
    pub(super) file: FileState,
    pub(super) yank_buffer: String,
    pub(super) yank_is_linewise: bool,
    pub(super) pending_operator: Option<PendingOperator>,
    pub(super) hover_popup: Option<FloatingPane>,
    pub(super) help_popup: Option<FloatingPane>,
    pub(super) keymap: NormalKeyParser,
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
        let window_width = window_width.max(1);
        let window_height = window_height.max(1);
        let mut viewport = Viewport::default();
        viewport
            .window_text
            .reserve(window_height.saturating_mul(window_width).min(64 * 1024));
        let file = FileState::new(initial_content, file_path);
        let mut doc = Self {
            mode: Mode::Normal,
            view: BufferView::new(window_width, window_height, wrap),
            viewport,
            buffer,
            file,
            yank_buffer: String::new(),
            yank_is_linewise: false,
            pending_operator: None,
            hover_popup: None,
            help_popup: None,
            keymap: NormalKeyParser::default(),
            search_query: None,
            search_direction_forward: true,
            search_input: None,
        };
        doc.refresh_content_for_current_visible_window();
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

    pub(super) fn snap_to_hard_line_start(&self, i: usize) -> usize {
        self.viewport.snap_to_hard_line_start(i)
    }

    pub(super) fn current_hard_line(&self) -> usize {
        self.viewport.current_hard_line()
    }

    pub(super) fn prev_byte_is_cr(&self, index: usize) -> bool {
        index
            .checked_sub(1)
            .and_then(|i| self.buffer.tree().get_bytes_starting_at(i).first().copied())
            == Some(b'\r')
    }

    #[cfg(test)]
    pub(super) fn compute_line_starts_with_no_wrap(&mut self) {
        self.viewport
            .compute_line_starts_with_no_wrap(self.buffer.tree());
    }

    #[cfg(test)]
    pub(super) fn compute_line_starts_with_wrap(&mut self) {
        self.viewport
            .compute_line_starts_with_wrap(self.buffer.tree(), self.view.width);
    }

    pub(super) fn refresh_content_for_current_visible_window(&mut self) {
        self.viewport.refresh_content_for_current_visible_window(
            self.buffer.tree(),
            self.view.width,
            self.view.height,
            self.view.wrap,
        );
    }

    pub(super) fn refresh_to_append_content(&mut self, new_hard_lines_created: usize) {
        self.viewport.refresh_to_append_content(
            self.buffer.tree(),
            new_hard_lines_created,
            self.view.width,
            self.view.height,
            self.view.wrap,
            self.view.cursor.index,
        );
    }

    pub(super) fn visible_start_byte(&self) -> usize {
        self.viewport.visible_start_byte()
    }

    pub(super) fn query_range(&self, start: usize) -> Range<usize> {
        self.viewport
            .query_range(start, self.buffer.tree().get_tree_len(), self.view.height)
    }

    pub(super) fn has_more_hard_lines(&self) -> bool {
        self.viewport.has_more_hard_lines(self.buffer.tree())
    }

    pub(super) fn has_more_render_lines_available(&self) -> bool {
        self.viewport
            .has_more_render_lines_available(self.buffer.tree(), self.view.wrap)
    }

    pub(super) fn ensure_wrap_covers_offset(&mut self, relative_offset: usize) {
        let text_len = self.buffer.tree().get_tree_len();
        self.viewport.ensure_wrap_covers_offset(
            relative_offset,
            self.view.width,
            self.view.height,
            text_len,
        );
    }

    pub(super) fn fill_render_lines_for_viewport(&mut self) {
        self.viewport.fill_render_lines_for_viewport(
            self.buffer.tree(),
            self.view.width,
            self.view.height,
            self.view.wrap,
        );
    }

    pub(super) fn request_more_lines(&mut self) {
        self.viewport.request_more_lines(
            self.buffer.tree(),
            self.view.width,
            self.view.height,
            self.view.wrap,
        );
    }

    /// Re-anchors the viewport top to `top_hard_line` (clamped to valid lines),
    /// refreshes the window, loads additional hard lines if the cursor is at or
    /// past the loaded window end, and ensures wrapping covers the cursor.
    pub(super) fn reanchor_viewport_to_line(&mut self, top_hard_line: usize) {
        let tree = self.buffer.tree();
        let total_lines = tree.get_line_feed_count() + 1;
        let clamped_top = top_hard_line.min(total_lines.saturating_sub(1));
        let start_offset = tree.get_start_offset_of_a_line(clamped_top);
        self.viewport.buffer_start_index = start_offset;
        self.viewport.top_visible_line = TopVisibleLine {
            pos_into_render_lines: 0,
            hard_line_info: HardLineInfo {
                start_idx_in_global_buf: start_offset,
                hard_line_no: clamped_top,
                pos_into_render_lines: 0,
            },
        };
        self.refresh_content_for_current_visible_window();
        while self.view.cursor.index
            >= self.viewport.buffer_start_index + self.viewport.window_text.len()
            && self.has_more_hard_lines()
        {
            let prev_len = self.viewport.window_text.len();
            self.request_more_lines();
            if self.viewport.window_text.len() == prev_len {
                break;
            }
        }
        if self.view.wrap && self.view.cursor.index >= self.viewport.buffer_start_index {
            self.ensure_wrap_covers_offset(
                self.view.cursor.index - self.viewport.buffer_start_index,
            );
        }
    }

    /// Extends loaded/wrapped render lines until the viewport height is filled
    /// or no more render lines are available.
    pub(super) fn fill_viewport_height(&mut self) {
        while self
            .viewport
            .render_lines
            .len()
            .saturating_sub(self.viewport.top_visible_line.pos_into_render_lines)
            < self.view.height
            && self.has_more_render_lines_available()
        {
            let prev_buffer_len = self.viewport.window_text.len();
            let prev_render_len = self.viewport.render_lines.len();
            self.fill_render_lines_for_viewport();
            if self.viewport.window_text.len() == prev_buffer_len
                && self.viewport.render_lines.len() == prev_render_len
            {
                break;
            }
        }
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
        assert_eq!(empty.viewport.render_lines.len(), 1);
        assert_eq!(empty.viewport.render_lines[0].line_type, LineType::Empty);
        assert_eq!(empty.viewport.no_of_hard_lines_queried, 0);

        let unwrapped = EditorDocument::new(
            Buffer::editable("nowrap.txt", "alpha\nbeta\ngamma\n"),
            "alpha\nbeta\ngamma\n",
            40,
            5,
            false,
            "nowrap.txt".to_string(),
        );
        assert_eq!(unwrapped.viewport.render_lines.len(), 4);
        assert_eq!(
            unwrapped.viewport.render_lines[3].line_type,
            LineType::Empty
        );
        assert_eq!(unwrapped.viewport.no_of_hard_lines_queried, 3);

        let wrapped_text = "word ".repeat(20);
        let wrapped = EditorDocument::new(
            Buffer::editable("wrap.txt", &wrapped_text),
            &wrapped_text,
            10,
            4,
            true,
            "wrap.txt".to_string(),
        );
        assert!(!wrapped.viewport.render_lines.is_empty());
        assert_eq!(wrapped.viewport.no_of_hard_lines_queried, 1);
    }

    #[test]
    fn reanchor_viewport_to_line_loads_past_initial_window_and_stops_at_eof() {
        let content: String = (0..30).map(|i| format!("line {i}\n")).collect();
        let cursor_at_last = content.len();
        let mut doc = EditorDocument::new(
            Buffer::editable("many.txt", &content),
            &content,
            40,
            5,
            false,
            "many.txt".to_string(),
        );
        doc.view.cursor.index = cursor_at_last;
        doc.reanchor_viewport_to_line(0);
        assert_eq!(doc.viewport.top_visible_line.hard_line_info.hard_line_no, 0);
        assert_eq!(doc.viewport.buffer_start_index, 0);
        assert_eq!(doc.viewport.window_text.len(), content.len());
        assert!(!doc.has_more_hard_lines());

        // Passing an out-of-range line clamps cleanly to the last line.
        doc.reanchor_viewport_to_line(usize::MAX);
        assert_eq!(
            doc.viewport.top_visible_line.hard_line_info.hard_line_no,
            30
        );
        assert!(!doc.has_more_hard_lines());
        assert_eq!(doc.viewport.render_lines.len(), 1);
        assert_eq!(doc.viewport.render_lines[0].line_type, LineType::Empty);
    }
}
