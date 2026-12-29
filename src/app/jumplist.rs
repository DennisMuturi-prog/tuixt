use super::{
    document::{EndLineBoundary, LineEdit},
    lsp_coordinator::LspRootPolicy,
};
use crate::buffer::BufferId;

/// Maximum number of entries retained in the workspace jump list.
const MAX_JUMP_ENTRIES: usize = 100;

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
    pub(super) lsp_root_policy: LspRootPolicy,
}

#[derive(Debug, PartialEq, Eq)]
enum HeadUpdate {
    None,
    Pushed { evicted_oldest: Option<JumpEntry> },
    SameLineCol(usize),
}

/// In-flight jump-list traversal returned by [`JumpList::begin_step`].
///
/// Must be finalized with either [`JumpList::commit_step`] or
/// [`JumpList::abort_step`] so `entries` and `cursor` remain consistent.
#[must_use = "call commit_step or abort_step to finalize an in-flight jump step"]
#[derive(Debug, PartialEq, Eq)]
pub(super) struct JumpStep {
    direction: JumpDirection,
    origin_idx: usize,
    target_idx: usize,
    head_update: HeadUpdate,
}

impl JumpStep {
    #[must_use]
    pub(super) fn target_idx(&self) -> usize {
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

    fn push_bounded(&mut self, entry: JumpEntry) -> Option<JumpEntry> {
        let evicted = (self.entries.len() == MAX_JUMP_ENTRIES).then(|| self.entries.remove(0));
        self.entries.push(entry);
        evicted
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
            last.lsp_root_policy = entry.lsp_root_policy;
        } else {
            let _ = self.push_bounded(entry);
        }
        self.cursor = self.entries.len();
    }

    #[must_use]
    pub(super) fn begin_step(
        &mut self,
        direction: JumpDirection,
        count: usize,
        current: JumpEntry,
    ) -> Option<JumpStep> {
        let count = count.max(1);
        match direction {
            JumpDirection::Backward => {
                let (origin_idx, head_update) = if self.cursor == self.entries.len() {
                    let last = self.entries.last()?;
                    if last.buffer_id == current.buffer_id && last.line == current.line {
                        if self.entries.len() == 1 {
                            return None;
                        }
                        (
                            self.entries.len() - 1,
                            HeadUpdate::SameLineCol(current.byte_col),
                        )
                    } else {
                        let evicted_oldest = self.push_bounded(current);
                        (
                            self.entries.len() - 1,
                            HeadUpdate::Pushed { evicted_oldest },
                        )
                    }
                } else {
                    if self.cursor == 0 {
                        return None;
                    }
                    (self.cursor, HeadUpdate::None)
                };
                let target_idx = origin_idx.saturating_sub(count);
                Some(JumpStep {
                    direction,
                    origin_idx,
                    target_idx,
                    head_update,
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
                    head_update: HeadUpdate::None,
                })
            }
        }
    }

    #[must_use]
    pub(super) fn entry(&self, idx: usize) -> Option<&JumpEntry> {
        self.entries.get(idx)
    }

    pub(super) fn commit_step(&mut self, step: JumpStep) {
        if let HeadUpdate::SameLineCol(col) = step.head_update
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
        match step.head_update {
            HeadUpdate::Pushed { evicted_oldest } => {
                self.entries.pop();
                if let Some(evicted) = evicted_oldest {
                    self.entries.insert(0, evicted);
                }
                self.cursor = self.entries.len();
            }
            HeadUpdate::SameLineCol(_) => {
                self.cursor = self.entries.len();
            }
            HeadUpdate::None => {
                self.cursor = step.origin_idx.min(self.entries.len());
            }
        }
    }

    pub(super) fn rebind_matching(
        &mut self,
        new_id: BufferId,
        new_policy: &LspRootPolicy,
        mut matches: impl FnMut(&JumpEntry) -> bool,
    ) {
        for entry in &mut self.entries {
            if entry.buffer_id != new_id && matches(entry) {
                entry.buffer_id = new_id;
                entry.lsp_root_policy = new_policy.clone();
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
            let is_after_edit = match edit.old_end_boundary {
                EndLineBoundary::LineStart => entry.line >= edit.old_end_line,
                EndLineBoundary::WithinLine => entry.line > edit.old_end_line,
            };
            if is_after_edit {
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
