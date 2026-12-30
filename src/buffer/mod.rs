use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::{
    piece_tree::PieceTree,
    text::{ReadOnlyText, TextSource, TextStyleSpan},
};

static NEXT_BUFFER_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BufferId(pub(crate) NonZeroU64);

impl BufferId {
    pub(crate) fn next() -> Self {
        let raw = NEXT_BUFFER_ID.fetch_add(1, Ordering::Relaxed);
        Self(NonZeroU64::new(raw).expect("BUG: BufferId counter wrapped to 0"))
    }

    #[cfg(test)]
    pub(crate) const fn from_raw(raw: NonZeroU64) -> Self {
        Self(raw)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferError {
    InvalidRange {
        start: usize,
        end: usize,
        len: usize,
    },
}

impl std::fmt::Display for BufferError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRange { start, end, len } => {
                write!(f, "invalid range {start}..{end} for buffer of length {len}")
            }
        }
    }
}

impl std::error::Error for BufferError {}

/// Editable piece-tree backing state for a [`Buffer`].
#[derive(Debug)]
pub struct Editable {
    tree: PieceTree,
    dirty: bool,
}

/// Immutable read-only backing state for a [`Buffer`].
#[derive(Debug)]
pub struct ReadOnly {
    text: ReadOnlyText,
}

/// Sealed trait implemented by [`Buffer`] backing states.
pub trait BufferBacking: private::Sealed {
    /// Returns a read-only view of the underlying text source.
    fn text(&self) -> &dyn TextSource;
}

mod private {
    pub trait Sealed {}
}

impl private::Sealed for Editable {}
impl private::Sealed for ReadOnly {}

impl BufferBacking for Editable {
    fn text(&self) -> &dyn TextSource {
        &self.tree
    }
}

impl BufferBacking for ReadOnly {
    fn text(&self) -> &dyn TextSource {
        &self.text
    }
}

/// A buffer owns text and encodes its mutability at compile time via `S`.
///
/// Files use `Buffer<Editable>` (piece-tree backend); documentation and other
/// generated panes use `Buffer<ReadOnly>` (immutable string backend).
#[derive(Debug)]
pub struct Buffer<S> {
    id: BufferId,
    title: String,
    state: S,
}

/// Alias for an editable piece-tree-backed [`Buffer`].
pub type EditableBuffer = Buffer<Editable>;
/// Alias for an immutable string-backed [`Buffer`].
pub type ReadOnlyBuffer = Buffer<ReadOnly>;

impl<S> Buffer<S> {
    /// Returns this buffer's unique identifier.
    #[must_use]
    pub const fn id(&self) -> BufferId {
        self.id
    }

    /// Returns this buffer's display title.
    #[must_use]
    pub fn title(&self) -> &str {
        &self.title
    }
}

impl<S: BufferBacking> Buffer<S> {
    /// Returns a read-only view of the buffer's text content.
    #[must_use]
    pub fn text(&self) -> &dyn TextSource {
        self.state.text()
    }
}

impl Buffer<ReadOnly> {
    /// Creates a read-only buffer backed by `text`.
    #[must_use]
    pub fn read_only(title: impl Into<String>, text: ReadOnlyText) -> Self {
        Self {
            id: BufferId::next(),
            title: title.into(),
            state: ReadOnly { text },
        }
    }

    /// Creates a read-only buffer from plain unstyled text.
    #[must_use]
    pub fn read_only_str(title: impl Into<String>, text: impl Into<String>) -> Self {
        Self::read_only(title, ReadOnlyText::new(text))
    }

    /// Returns style spans attached to this read-only buffer.
    #[must_use]
    pub fn styles(&self) -> &[TextStyleSpan] {
        self.state.text.styles()
    }
}

impl Buffer<Editable> {
    /// Creates a clean editable buffer initialized with `content`.
    #[must_use]
    pub fn editable(title: impl Into<String>, content: &str) -> Self {
        Self {
            id: BufferId::next(),
            title: title.into(),
            state: Editable {
                tree: PieceTree::new(content),
                dirty: false,
            },
        }
    }

    /// Returns `true` if the buffer has unsaved edits.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.state.dirty
    }

    /// Marks the buffer as having no unsaved edits.
    pub fn mark_clean(&mut self) {
        self.state.dirty = false;
    }

    /// Marks the buffer as having unsaved edits.
    pub fn mark_dirty(&mut self) {
        self.state.dirty = true;
    }

    /// Access the editable piece-tree backend.
    #[must_use]
    pub fn tree(&self) -> &PieceTree {
        &self.state.tree
    }

    /// Mutably access the editable piece-tree backend.
    #[must_use]
    pub fn tree_mut(&mut self) -> &mut PieceTree {
        &mut self.state.tree
    }

    /// Reverts the most recent edit, returning `true` if the buffer changed.
    pub fn undo(&mut self) -> bool {
        if !self.state.tree.can_undo() {
            return false;
        }
        self.state.tree.undo();
        self.state.dirty = true;
        true
    }

    /// Reapplies the most recently undone edit, returning `true` if the buffer changed.
    pub fn redo(&mut self) -> bool {
        if !self.state.tree.can_redo() {
            return false;
        }
        self.state.tree.redo();
        self.state.dirty = true;
        true
    }

    /// Runs `f` as a single undoable transaction, marking the buffer dirty if it changed.
    pub fn batch_edit<R>(&mut self, f: impl FnOnce(&mut PieceTree) -> R) -> R {
        let (result, changed) = self.state.tree.batch_edit_tracked(f);
        if changed {
            self.state.dirty = true;
        }
        result
    }

    /// Inserts `content` at byte `offset`.
    ///
    /// # Errors
    ///
    /// Returns [`BufferError::InvalidRange`] if `offset` exceeds the buffer length.
    pub fn insert_text(&mut self, offset: usize, content: &str) -> Result<(), BufferError> {
        let len = self.state.tree.len();
        if offset > len {
            return Err(BufferError::InvalidRange {
                start: offset,
                end: offset,
                len,
            });
        }
        self.state.tree.insert(content, offset);
        if !content.is_empty() {
            self.state.dirty = true;
        }
        Ok(())
    }

    /// Deletes bytes in `start..end`.
    ///
    /// # Errors
    ///
    /// Returns [`BufferError::InvalidRange`] if `start > end` or `end` exceeds the buffer length.
    pub fn delete_range(&mut self, start: usize, end: usize) -> Result<(), BufferError> {
        let len = self.state.tree.len();
        if start > end || end > len {
            return Err(BufferError::InvalidRange { start, end, len });
        }
        if start < end {
            self.state.tree.delete(start, end - start);
            self.state.dirty = true;
        }
        Ok(())
    }

    /// Replaces bytes in `start..end` with `replacement`, snapping interior
    /// UTF-8 offsets outward to char boundaries as a single undo step.
    ///
    /// # Errors
    ///
    /// Returns [`BufferError::InvalidRange`] if `start > end` or `end` exceeds the buffer length.
    pub fn replace_range(
        &mut self,
        start: usize,
        end: usize,
        replacement: &str,
    ) -> Result<(), BufferError> {
        let len = self.state.tree.len();
        if start > end || end > len {
            return Err(BufferError::InvalidRange { start, end, len });
        }
        let snapped_start = self.state.tree.floor_char_boundary(start);
        let snapped_end = if start < end {
            self.state.tree.ceil_char_boundary(end)
        } else {
            snapped_start
        };
        if snapped_start < snapped_end || !replacement.is_empty() {
            self.state.tree.batch_edit(|tree| {
                if snapped_start < snapped_end {
                    tree.delete(snapped_start, snapped_end - snapped_start);
                }
                if !replacement.is_empty() {
                    tree.insert(replacement, snapped_start);
                }
            });
            self.state.dirty = true;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_buffer_exposes_text_and_styles() {
        let buffer: ReadOnlyBuffer = Buffer::read_only_str("Docs", "hello");
        assert_eq!(buffer.title(), "Docs");
        assert_eq!(buffer.text().to_text(), "hello");
        assert!(buffer.styles().is_empty());
    }

    #[test]
    fn editable_buffer_applies_edits() {
        let mut buffer: EditableBuffer = Buffer::editable("test.rs", "fn main() {}");
        buffer.insert_text(3, "x").unwrap();
        assert_eq!(buffer.text().to_text(), "fn xmain() {}");
        buffer.delete_range(2, 4).unwrap();
        assert_eq!(buffer.text().to_text(), "fnmain() {}");
        buffer.replace_range(2, 2, " ").unwrap();
        assert_eq!(buffer.text().to_text(), "fn main() {}");
        assert!(buffer.is_dirty());
    }

    #[test]
    fn editable_buffer_validates_ranges() {
        let mut buffer = Buffer::editable("test.rs", "abc");
        assert!(matches!(
            buffer.insert_text(4, "x"),
            Err(BufferError::InvalidRange { .. })
        ));
        assert!(matches!(
            buffer.delete_range(2, 1),
            Err(BufferError::InvalidRange { .. })
        ));
        assert!(matches!(
            buffer.delete_range(0, 4),
            Err(BufferError::InvalidRange { .. })
        ));
    }

    #[test]
    fn replace_range_is_atomic_in_undo_history() {
        let mut buffer = Buffer::editable("test.rs", "hello world");
        buffer.replace_range(6, 11, "rust").unwrap();
        assert_eq!(buffer.text().to_text(), "hello rust");

        buffer.tree_mut().undo();
        assert_eq!(buffer.text().to_text(), "hello world");

        buffer.tree_mut().redo();
        assert_eq!(buffer.text().to_text(), "hello rust");
    }

    #[test]
    fn replace_range_handles_mid_utf8_boundaries() {
        let mut buffer = Buffer::editable("utf8.txt", "éa");
        buffer.replace_range(1, 2, "x").unwrap();
        assert_eq!(buffer.text().to_text(), "xa");
        buffer.tree_mut().undo();
        assert_eq!(buffer.text().to_text(), "éa");

        let mut emoji = Buffer::editable("emoji.txt", "🦀a");
        emoji.replace_range(1, 2, "x").unwrap();
        assert_eq!(emoji.text().to_text(), "xa");
        emoji.tree_mut().undo();
        assert_eq!(emoji.text().to_text(), "🦀a");

        let mut empty_mid = Buffer::editable("empty_mid.txt", "éa");
        empty_mid.replace_range(1, 1, "x").unwrap();
        assert_eq!(empty_mid.text().to_text(), "xéa");
    }

    #[test]
    fn buffer_undo_redo_batch_edit_track_dirty() {
        let mut buf = Buffer::editable("edit.rs", "abc");
        assert!(!buf.undo());
        assert!(!buf.redo());
        assert!(!buf.is_dirty());

        // No-op batch edit returns its value without marking dirty.
        assert_eq!(buf.batch_edit(|t| t.len()), 3);
        assert!(!buf.is_dirty());

        // Mutating batch edit marks dirty and returns closure output.
        let new_len = buf.batch_edit(|t| {
            t.insert("def", 3);
            t.len()
        });
        assert_eq!(new_len, 6);
        assert!(buf.is_dirty());
        assert_eq!(buf.text().to_text(), "abcdef");

        buf.mark_clean();
        assert!(buf.undo());
        assert!(buf.is_dirty());
        assert_eq!(buf.text().to_text(), "abc");

        buf.mark_clean();
        assert!(!buf.undo());
        assert!(!buf.is_dirty());

        assert!(buf.redo());
        assert!(buf.is_dirty());
        assert_eq!(buf.text().to_text(), "abcdef");

        buf.mark_clean();
        assert!(!buf.redo());
        assert!(!buf.is_dirty());
    }

    #[test]
    fn buffer_edge_cases_styles_dirty_flags_and_exact_range_boundaries() {
        // Non-empty styles on ReadOnlyBuffer are exposed via `styles()`.
        let span = TextStyleSpan::new(0..2, ratatui::style::Style::default());
        let styled = Buffer::read_only(
            "Styled",
            ReadOnlyText::new("hello").with_styles(vec![span.clone()]),
        );
        assert_eq!(styled.styles(), &[span]);

        // `tree()` exposes the actual backing PieceTree, and `mark_dirty()` sets dirty.
        let mut buf = Buffer::editable("edge.rs", "abcdef");
        assert_eq!(buf.tree().to_text(), "abcdef");
        assert!(!buf.is_dirty());
        buf.mark_dirty();
        assert!(buf.is_dirty());
        buf.mark_clean();
        assert!(!buf.is_dirty());

        // `insert_text` with empty string keeps buffer clean; inserting at exact `offset == len` succeeds.
        buf.insert_text(0, "").unwrap();
        assert!(!buf.is_dirty());
        buf.insert_text(6, "!").unwrap();
        assert!(buf.is_dirty());
        assert_eq!(buf.tree().to_text(), "abcdef!");

        // `delete_range` with empty range (`start == end`) succeeds and does not mark dirty.
        buf.mark_clean();
        buf.delete_range(2, 2).unwrap();
        assert!(!buf.is_dirty());
        assert_eq!(buf.tree().to_text(), "abcdef!");

        // `delete_range` up to exact `end == len` with `end - start != end / start` (7 - 4 = 3 vs 7 / 4 = 1).
        buf.delete_range(4, 7).unwrap();
        assert!(buf.is_dirty());
        assert_eq!(buf.tree().to_text(), "abcd");

        // `replace_range` rejects `start > end` (with `end <= len`) and `end > len` (with `start <= end`).
        assert!(matches!(
            buf.replace_range(3, 1, "x"),
            Err(BufferError::InvalidRange {
                start: 3,
                end: 1,
                len: 4
            })
        ));
        assert!(matches!(
            buf.replace_range(0, 5, "x"),
            Err(BufferError::InvalidRange {
                start: 0,
                end: 5,
                len: 4
            })
        ));

        // No-op `replace_range(2, 2, "")` keeps buffer clean and unchanged.
        buf.mark_clean();
        buf.replace_range(2, 2, "").unwrap();
        assert!(!buf.is_dirty());
        assert_eq!(buf.tree().to_text(), "abcd");

        // Pure insertion via `replace_range(1, 1, "Z")` marks dirty and deletes nothing.
        buf.replace_range(1, 1, "Z").unwrap();
        assert!(buf.is_dirty());
        assert_eq!(buf.tree().to_text(), "aZbcd");

        // Pure deletion via `replace_range(1, 4, "")` (4 - 1 = 3 vs 4 + 1 = 5) marks dirty and deletes 3 bytes.
        buf.mark_clean();
        buf.replace_range(1, 4, "").unwrap();
        assert!(buf.is_dirty());
        assert_eq!(buf.tree().to_text(), "ad");
    }
}
