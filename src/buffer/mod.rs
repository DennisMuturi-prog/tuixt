pub mod store;

pub use store::BufferStore;

use std::sync::atomic::{AtomicU64, Ordering};

use crate::{
    piece_tree::PieceTree,
    text::{ReadOnlyText, TextSource, TextStyleSpan},
};

static NEXT_BUFFER_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BufferId(pub(crate) u64);

impl BufferId {
    pub(crate) fn next() -> Self {
        Self(NEXT_BUFFER_ID.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

pub enum BufferText {
    ReadOnly(ReadOnlyText),
    Editable(PieceTree),
}

/// A buffer owns text and its modification capability.
///
/// Files can use the editable piece-tree backend; documentation and other
/// generated panes use the read-only string backend. Read-onlyness is enforced
/// here rather than only in the key handler.
pub struct Buffer {
    id: BufferId,
    title: String,
    text: BufferText,
    capabilities: BufferCapabilities,
    dirty: bool,
}

impl Buffer {
    pub fn read_only(title: impl Into<String>, text: ReadOnlyText) -> Self {
        Self {
            id: BufferId::next(),
            title: title.into(),
            text: BufferText::ReadOnly(text),
            capabilities: BufferCapabilities::READ_ONLY,
            dirty: false,
        }
    }

    pub fn read_only_str(title: impl Into<String>, text: impl Into<String>) -> Self {
        Self::read_only(title, ReadOnlyText::new(text))
    }

    pub fn editable(title: impl Into<String>, content: &str) -> Self {
        Self {
            id: BufferId::next(),
            title: title.into(),
            text: BufferText::Editable(PieceTree::new(content)),
            capabilities: BufferCapabilities::EDITABLE,
            dirty: false,
        }
    }

    pub fn id(&self) -> BufferId {
        self.id
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn set_title(&mut self, title: impl Into<String>) {
        self.title = title.into();
    }

    pub fn capabilities(&self) -> BufferCapabilities {
        self.capabilities
    }

    pub fn is_modifiable(&self) -> bool {
        self.capabilities.modifiable
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn mark_clean(&mut self) {
        self.dirty = false;
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Access the editable piece-tree backend. Panics for read-only buffers.
    pub fn tree(&self) -> &PieceTree {
        self.editable_tree()
            .expect("tree() called on a read-only buffer")
    }

    pub fn tree_mut(&mut self) -> &mut PieceTree {
        assert!(
            self.is_modifiable(),
            "tree_mut() called on a read-only buffer"
        );
        self.editable_tree_mut()
            .expect("tree_mut() called on a read-only buffer")
    }

    pub fn text(&self) -> &dyn TextSource {
        match &self.text {
            BufferText::ReadOnly(text) => text,
            BufferText::Editable(tree) => tree,
        }
    }

    pub fn styles(&self) -> &[TextStyleSpan] {
        match &self.text {
            BufferText::ReadOnly(text) => text.styles(),
            BufferText::Editable(_) => &[],
        }
    }

    pub fn read_only_text(&self) -> Option<&ReadOnlyText> {
        match &self.text {
            BufferText::ReadOnly(text) => Some(text),
            BufferText::Editable(_) => None,
        }
    }

    pub fn editable_tree(&self) -> Option<&PieceTree> {
        match &self.text {
            BufferText::Editable(tree) => Some(tree),
            BufferText::ReadOnly(_) => None,
        }
    }

    pub fn editable_tree_mut(&mut self) -> Option<&mut PieceTree> {
        match &mut self.text {
            BufferText::Editable(tree) => Some(tree),
            BufferText::ReadOnly(_) => None,
        }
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
        if start < end {
            tree.delete(start, end - start);
        }
        if !replacement.is_empty() {
            tree.insert(replacement, start);
        }
        if start != end || !replacement.is_empty() {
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
}
