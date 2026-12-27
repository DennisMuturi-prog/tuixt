use std::collections::HashMap;

use super::{Buffer, BufferId};

/// Owns buffers by id so multiple views can display the same text.
#[derive(Debug, Default)]
pub struct BufferStore {
    buffers: HashMap<BufferId, Buffer>,
}

impl BufferStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, buffer: Buffer) -> BufferId {
        let id = buffer.id();
        self.buffers.insert(id, buffer);
        id
    }

    #[must_use]
    pub fn get(&self, id: BufferId) -> Option<&Buffer> {
        self.buffers.get(&id)
    }

    #[must_use]
    pub fn get_mut(&mut self, id: BufferId) -> Option<&mut Buffer> {
        self.buffers.get_mut(&id)
    }

    pub fn remove(&mut self, id: BufferId) -> Option<Buffer> {
        self.buffers.remove(&id)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.buffers.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.buffers.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::{BufferView, Motion, ViewMode};

    #[test]
    fn two_views_can_reference_one_buffer() {
        let mut store = BufferStore::new();
        let id = store.insert(Buffer::editable("shared.rs", "abc\ndef"));
        let mut left = BufferView::new(20, 5, true);
        let mut right = BufferView::new(20, 5, true);
        {
            let buffer = store.get(id).unwrap();
            left.apply_motion(buffer.text(), Motion::Down, 1);
            right.mode = ViewMode::Visual;
            right.visual_anchor = Some(0);
            right.cursor.index = 2;
        }
        assert_eq!(left.cursor.index, 4);
        assert_eq!(right.cursor.index, 2);
        assert_eq!(store.get(id).unwrap().text().to_text(), "abc\ndef");
        assert_eq!(store.len(), 1);
        assert!(store.get_mut(id).unwrap().is_modifiable());
        assert!(store.remove(id).is_some());
        assert!(store.is_empty());
    }
}
