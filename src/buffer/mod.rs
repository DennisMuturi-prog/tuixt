pub mod store;

pub use store::BufferStore;

use std::sync::atomic::{AtomicU64, Ordering};

use crate::{
    piece_tree::PieceTree,
    text::{ReadOnlyText, TextSource, TextStyleSpan},
};

static NEXT_BUFFER_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BufferId(pub(crate) u64);

impl BufferId {
    pub(crate) fn next() -> Self {
        Self(NEXT_BUFFER_ID.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BufferCapabilities {
    pub modifiable: bool,
}

impl BufferCapabilities {
    pub const READ_ONLY: Self = Self { modifiable: false };
    pub const EDITABLE: Self = Self { modifiable: true };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BufferError {
    NotModifiable,
    InvalidRange {
        start: usize,
        end: usize,
        len: usize,
    },
}

impl std::fmt::Display for BufferError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotModifiable => write!(f, "buffer is not modifiable"),
            Self::InvalidRange { start, end, len } => {
                write!(f, "invalid range {start}..{end} for buffer of length {len}")
            }
        }
    }
}

impl std::error::Error for BufferError {}

#[derive(Debug)]
enum BufferText {
    ReadOnly(ReadOnlyText),
    Editable(PieceTree),
}

/// A buffer owns text and its modification capability.
///
/// Files can use the editable piece-tree backend; documentation and other
/// generated panes use the read-only string backend. Read-onlyness is enforced
/// here rather than only in the key handler.
#[derive(Debug)]
pub struct Buffer {
    id: BufferId,
    title: String,
    text: BufferText,
    capabilities: BufferCapabilities,
    dirty: bool,
}

impl Buffer {
    #[must_use]
    pub fn read_only(title: impl Into<String>, text: ReadOnlyText) -> Self {
        Self {
            id: BufferId::next(),
            title: title.into(),
            text: BufferText::ReadOnly(text),
            capabilities: BufferCapabilities::READ_ONLY,
            dirty: false,
        }
    }

    #[must_use]
    pub fn read_only_str(title: impl Into<String>, text: impl Into<String>) -> Self {
        Self::read_only(title, ReadOnlyText::new(text))
    }

    #[must_use]
    pub fn editable(title: impl Into<String>, content: &str) -> Self {
        Self {
            id: BufferId::next(),
            title: title.into(),
            text: BufferText::Editable(PieceTree::new(content)),
            capabilities: BufferCapabilities::EDITABLE,
            dirty: false,
        }
    }

    #[must_use]
    pub fn id(&self) -> BufferId {
        self.id
    }

    #[must_use]
    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn set_title(&mut self, title: impl Into<String>) {
        self.title = title.into();
    }

    #[must_use]
    pub fn capabilities(&self) -> BufferCapabilities {
        self.capabilities
    }

    #[must_use]
    pub fn is_modifiable(&self) -> bool {
        self.capabilities.modifiable
    }

    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn mark_clean(&mut self) {
        self.dirty = false;
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Access the editable piece-tree backend.
    ///
    /// # Panics
    ///
    /// Panics if called on a read-only buffer.
    #[must_use]
    pub fn tree(&self) -> &PieceTree {
        self.editable_tree()
            .expect("tree() called on a read-only buffer")
    }

    /// Mutably access the editable piece-tree backend.
    ///
    /// # Panics
    ///
    /// Panics if called on a read-only buffer.
    #[must_use]
    pub fn tree_mut(&mut self) -> &mut PieceTree {
        self.editable_tree_mut()
            .expect("tree_mut() called on a read-only buffer")
    }

    #[must_use]
    pub fn text(&self) -> &dyn TextSource {
        match &self.text {
            BufferText::ReadOnly(text) => text,
            BufferText::Editable(tree) => tree,
        }
    }

    #[must_use]
    pub fn styles(&self) -> &[TextStyleSpan] {
        match &self.text {
            BufferText::ReadOnly(text) => text.styles(),
            BufferText::Editable(_) => &[],
        }
    }

    #[must_use]
    pub fn read_only_text(&self) -> Option<&ReadOnlyText> {
        match &self.text {
            BufferText::ReadOnly(text) => Some(text),
            BufferText::Editable(_) => None,
        }
    }

    #[must_use]
    pub fn editable_tree(&self) -> Option<&PieceTree> {
        match &self.text {
            BufferText::Editable(tree) => Some(tree),
            BufferText::ReadOnly(_) => None,
        }
    }

    #[must_use]
    pub fn editable_tree_mut(&mut self) -> Option<&mut PieceTree> {
        if !self.is_modifiable() {
            return None;
        }
        match &mut self.text {
            BufferText::Editable(tree) => Some(tree),
            BufferText::ReadOnly(_) => None,
        }
    }

    pub fn undo(&mut self) -> Result<bool, BufferError> {
        if !self.is_modifiable() {
            return Err(BufferError::NotModifiable);
        }
        let BufferText::Editable(tree) = &mut self.text else {
            return Err(BufferError::NotModifiable);
        };
        if !tree.can_undo() {
            return Ok(false);
        }
        tree.undo();
        self.dirty = true;
        Ok(true)
    }

    pub fn redo(&mut self) -> Result<bool, BufferError> {
        if !self.is_modifiable() {
            return Err(BufferError::NotModifiable);
        }
        let BufferText::Editable(tree) = &mut self.text else {
            return Err(BufferError::NotModifiable);
        };
        if !tree.can_redo() {
            return Ok(false);
        }
        tree.redo();
        self.dirty = true;
        Ok(true)
    }

    pub fn batch_edit<R>(&mut self, f: impl FnOnce(&mut PieceTree) -> R) -> Result<R, BufferError> {
        if !self.is_modifiable() {
            return Err(BufferError::NotModifiable);
        }
        let BufferText::Editable(tree) = &mut self.text else {
            return Err(BufferError::NotModifiable);
        };
        let (result, changed) = tree.batch_edit_tracked(f);
        if changed {
            self.dirty = true;
        }
        Ok(result)
    }

    pub fn insert_text(&mut self, offset: usize, content: &str) -> Result<(), BufferError> {
        if !self.is_modifiable() {
            return Err(BufferError::NotModifiable);
        }
        let len = self.text().len();
        if offset > len {
            return Err(BufferError::InvalidRange {
                start: offset,
                end: offset,
                len,
            });
        }
        let BufferText::Editable(tree) = &mut self.text else {
            return Err(BufferError::NotModifiable);
        };
        tree.insert(content, offset);
        if !content.is_empty() {
            self.dirty = true;
        }
        Ok(())
    }

    pub fn delete_range(&mut self, start: usize, end: usize) -> Result<(), BufferError> {
        if !self.is_modifiable() {
            return Err(BufferError::NotModifiable);
        }
        let len = self.text().len();
        if start > end || end > len {
            return Err(BufferError::InvalidRange { start, end, len });
        }
        let BufferText::Editable(tree) = &mut self.text else {
            return Err(BufferError::NotModifiable);
        };
        if start < end {
            tree.delete(start, end - start);
            self.dirty = true;
        }
        Ok(())
    }

    pub fn replace_range(
        &mut self,
        start: usize,
        end: usize,
        replacement: &str,
    ) -> Result<(), BufferError> {
        if !self.is_modifiable() {
            return Err(BufferError::NotModifiable);
        }
        let len = self.text().len();
        if start > end || end > len {
            return Err(BufferError::InvalidRange { start, end, len });
        }
        let BufferText::Editable(tree) = &mut self.text else {
            return Err(BufferError::NotModifiable);
        };
        let snapped_start = tree.floor_char_boundary(start);
        let snapped_end = if start < end {
            tree.ceil_char_boundary(end)
        } else {
            snapped_start
        };
        if snapped_start < snapped_end || !replacement.is_empty() {
            tree.batch_edit(|tree| {
                if snapped_start < snapped_end {
                    tree.delete(snapped_start, snapped_end - snapped_start);
                }
                if !replacement.is_empty() {
                    tree.insert(replacement, snapped_start);
                }
            });
            self.dirty = true;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_buffer_rejects_mutations() {
        let mut buffer = Buffer::read_only_str("Docs", "hello");
        assert!(!buffer.is_modifiable());
        assert_eq!(buffer.insert_text(0, "x"), Err(BufferError::NotModifiable));
        assert_eq!(buffer.delete_range(0, 1), Err(BufferError::NotModifiable));
        assert_eq!(
            buffer.replace_range(0, 1, "x"),
            Err(BufferError::NotModifiable)
        );
        assert_eq!(buffer.text().to_text(), "hello");
    }

    #[test]
    fn editable_buffer_applies_edits() {
        let mut buffer = Buffer::editable("test.rs", "fn main() {}");
        assert!(buffer.is_modifiable());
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
    fn editable_tree_mut_respects_modifiable_capability() {
        let mut buffer = Buffer::editable("locked.rs", "hello");
        buffer.capabilities = BufferCapabilities::READ_ONLY;
        assert!(!buffer.is_modifiable());
        assert!(buffer.editable_tree_mut().is_none());
    }

    #[test]
    fn buffer_undo_redo_batch_edit_respect_modifiability_and_dirty() {
        let mut ro = Buffer::read_only_str("Docs", "hello");
        assert_eq!(ro.undo(), Err(BufferError::NotModifiable));
        assert_eq!(ro.redo(), Err(BufferError::NotModifiable));
        assert_eq!(ro.batch_edit(|t| t.len()), Err(BufferError::NotModifiable));
        assert!(!ro.is_dirty());

        let mut buf = Buffer::editable("edit.rs", "abc");
        assert_eq!(buf.undo(), Ok(false));
        assert_eq!(buf.redo(), Ok(false));
        assert!(!buf.is_dirty());

        // No-op batch edit returns its value without marking dirty.
        assert_eq!(buf.batch_edit(|t| t.len()), Ok(3));
        assert!(!buf.is_dirty());

        // Mutating batch edit marks dirty and returns closure output.
        let new_len = buf
            .batch_edit(|t| {
                t.insert("def", 3);
                t.len()
            })
            .unwrap();
        assert_eq!(new_len, 6);
        assert!(buf.is_dirty());
        assert_eq!(buf.text().to_text(), "abcdef");

        buf.mark_clean();
        assert_eq!(buf.undo(), Ok(true));
        assert!(buf.is_dirty());
        assert_eq!(buf.text().to_text(), "abc");

        buf.mark_clean();
        assert_eq!(buf.undo(), Ok(false));
        assert!(!buf.is_dirty());

        assert_eq!(buf.redo(), Ok(true));
        assert!(buf.is_dirty());
        assert_eq!(buf.text().to_text(), "abcdef");

        buf.mark_clean();
        assert_eq!(buf.redo(), Ok(false));
        assert!(!buf.is_dirty());
    }
}
