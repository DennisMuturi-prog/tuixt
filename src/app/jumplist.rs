use super::document::LineEdit;
use crate::buffer::BufferId;

/// Maximum number of entries retained in the workspace jump list.
pub(super) const MAX_JUMP_ENTRIES: usize = 100;

/// Direction of navigation through a [`JumpList`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum JumpDirection {
    Backward,
    Forward,
}

/// Recorded cursor location in the workspace jump list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct JumpEntry {
    pub(super) buffer_id: BufferId,
    pub(super) file_path: String,
    pub(super) line: usize,
    pub(super) byte_col: usize,
}

/// In-flight jump-list traversal returned by [`JumpList::begin_step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct JumpStep {
    direction: JumpDirection,
    origin_idx: usize,
    target_idx: usize,
    pushed_head: bool,
    head_same_line_col: Option<usize>,
}

impl JumpStep {
    #[must_use]
    pub(super) fn target_idx(self) -> usize {
        self.target_idx
    }
}

/// Workspace-wide, Neovim-style jump list with stack truncation on new jumps,
/// consecutive same-line deduplication, and bounded history.
///
/// Invariants:
/// - `entries.len() <= MAX_JUMP_ENTRIES`.
/// - `cursor <= entries.len()`, where `cursor == entries.len()` represents the
///   live head (not currently browsing older entries).
#[derive(Debug, Default)]
pub(super) struct JumpList {
    entries: Vec<JumpEntry>,
    cursor: usize,
}

impl JumpList {
    #[must_use]
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn record(&mut self, entry: JumpEntry) {
        if self.cursor < self.entries.len() {
            self.entries.truncate(self.cursor + 1);
        }
        if let Some(last) = self.entries.last_mut()
            && last.buffer_id == entry.buffer_id
            && last.line == entry.line
        {
            last.byte_col = entry.byte_col;
            last.file_path = entry.file_path;
        } else {
            if self.entries.len() == MAX_JUMP_ENTRIES {
                self.entries.remove(0);
            }
            self.entries.push(entry);
        }
        self.cursor = self.entries.len();
    }

    pub(super) fn begin_step(
        &mut self,
        direction: JumpDirection,
        count: usize,
        current: JumpEntry,
    ) -> Option<JumpStep> {
        let count = count.max(1);
        match direction {
            JumpDirection::Backward => {
                let (origin_idx, pushed_head, head_same_line_col) =
                    if self.cursor == self.entries.len() {
                        let last = self.entries.last()?;
                        if last.buffer_id == current.buffer_id && last.line == current.line {
                            if self.entries.len() == 1 {
                                return None;
                            }
                            (self.entries.len() - 1, false, Some(current.byte_col))
                        } else {
                            if self.entries.len() == MAX_JUMP_ENTRIES {
                                self.entries.remove(0);
                            }
                            self.entries.push(current);
                            (self.entries.len() - 1, true, None)
                        }
                    } else {
                        if self.cursor == 0 {
                            return None;
                        }
                        (self.cursor, false, None)
                    };
                let target_idx = origin_idx.saturating_sub(count);
                Some(JumpStep {
                    direction,
                    origin_idx,
                    target_idx,
                    pushed_head,
                    head_same_line_col,
                })
            }
            JumpDirection::Forward => {
                if self.cursor.saturating_add(1) >= self.entries.len() {
                    return None;
                }
                let target_idx = self
                    .cursor
                    .saturating_add(count)
                    .min(self.entries.len() - 1);
                Some(JumpStep {
                    direction,
                    origin_idx: self.cursor,
                    target_idx,
                    pushed_head: false,
                    head_same_line_col: None,
                })
            }
        }
    }

    #[must_use]
    pub(super) fn entry(&self, idx: usize) -> Option<&JumpEntry> {
        self.entries.get(idx)
    }

    pub(super) fn commit_step(&mut self, step: JumpStep) {
        if let Some(col) = step.head_same_line_col
            && let Some(head) = self.entries.get_mut(step.origin_idx)
        {
            head.byte_col = col;
        }
        self.cursor = step.target_idx;
    }

    /// Removes the dead target entry referenced by `step` and advances toward the
    /// next candidate in `step`'s direction. Returns `true` if another candidate
    /// exists, or `false` if the caller should call [`Self::abort_step`].
    pub(super) fn discard_dead_and_advance(&mut self, step: &mut JumpStep) -> bool {
        self.entries.remove(step.target_idx);
        match step.direction {
            JumpDirection::Backward => {
                step.origin_idx = step.origin_idx.saturating_sub(1);
                if step.target_idx > 0 {
                    step.target_idx -= 1;
                }
                step.target_idx < step.origin_idx
            }
            JumpDirection::Forward => {
                if step.target_idx >= self.entries.len() {
                    step.target_idx = self.entries.len().saturating_sub(1);
                }
                step.target_idx > step.origin_idx && step.target_idx < self.entries.len()
            }
        }
    }

    pub(super) fn abort_step(&mut self, step: JumpStep) {
        if step.pushed_head {
            self.entries.pop();
            self.cursor = self.entries.len();
        } else if step.head_same_line_col.is_some() {
            self.cursor = self.entries.len();
        }
    }

    pub(super) fn rebind_buffer_id(&mut self, old_id: BufferId, new_id: BufferId) {
        if old_id == new_id {
            return;
        }
        for entry in &mut self.entries {
            if entry.buffer_id == old_id {
                entry.buffer_id = new_id;
            }
        }
    }

    pub(super) fn apply_line_edit(&mut self, buffer_id: BufferId, edit: LineEdit) {
        if edit.is_line_count_unchanged() {
            return;
        }
        for entry in &mut self.entries {
            if entry.buffer_id != buffer_id {
                continue;
            }
            if entry.line > edit.old_end_line {
                if edit.new_end_line >= edit.old_end_line {
                    entry.line = entry
                        .line
                        .saturating_add(edit.new_end_line - edit.old_end_line);
                } else {
                    entry.line = entry
                        .line
                        .saturating_sub(edit.old_end_line - edit.new_end_line);
                }
            } else if entry.line >= edit.start_line {
                entry.line = edit.start_line;
            }
        }
    }
}
