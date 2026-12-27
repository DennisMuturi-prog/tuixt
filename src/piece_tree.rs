use std::{
    cmp::min,
    collections::{HashMap, HashSet, VecDeque},
    ops::Deref,
    rc::Rc,
};

use crate::text::{SearchDirection, TextSource, find_wrapped_in_str};

#[derive(Debug)]
pub struct PieceTree {
    original: String,
    original_line_starts: Vec<usize>,
    add: String,
    add_line_starts: Vec<usize>,
    root: Option<Rc<Node>>,
    undo_stack: VecDeque<Option<Rc<Node>>>,
    redo_stack: VecDeque<Option<Rc<Node>>>,
    black_leaf: Rc<Node>,
    double_black_leaf: Rc<Node>,
    last_change_in_buffer: BufferPosition,
    add_compaction_threshold: usize,
    batch_edit_depth: usize,
    batch_undo_journal: Vec<UndoJournalOp>,
    batch_redo_journal: Vec<RedoJournalOp>,
}

#[derive(Debug)]
enum UndoJournalOp {
    PushedBack,
    PoppedFront(Option<Rc<Node>>),
    PoppedBack(Option<Rc<Node>>),
}

#[derive(Debug)]
enum RedoJournalOp {
    PushedBack,
    PoppedFront(Option<Rc<Node>>),
    PoppedBack(Option<Rc<Node>>),
    Cleared(VecDeque<Option<Rc<Node>>>),
}
impl Default for PieceTree {
    fn default() -> Self {
        Self::new("")
    }
}

pub const MAX_UNDO_HISTORY: usize = 10_000;
const MAX_ADD_BUFFER_BYTES: usize = 8 * 1024 * 1024;
impl PieceTree {
    pub fn new(original_content: &str) -> Self {
        if original_content.is_empty() {
            Self {
                original: String::new(),
                add: String::new(),
                root: None,
                undo_stack: VecDeque::new(),
                redo_stack: VecDeque::new(),
                original_line_starts: Vec::new(),
                add_line_starts: vec![0],
                double_black_leaf: Rc::new(Node::new_double_black_leaf()),
                black_leaf: Rc::new(Node::new_black_leaf()),
                last_change_in_buffer: BufferPosition::default(),
                add_compaction_threshold: MAX_ADD_BUFFER_BYTES,
                batch_edit_depth: 0,
                batch_undo_journal: Vec::new(),
                batch_redo_journal: Vec::new(),
            }
        } else {
            let mut original_line_starts =
                Vec::with_capacity((original_content.len() / 40).max(16));
            original_line_starts.push(0);
            let start = BufferPosition { line: 0, column: 0 };
            find_line_starts(original_content, 0, &mut original_line_starts);
            let original = String::from(original_content);
            let end = BufferPosition {
                line: original_line_starts.len() - 1,
                column: original.len() - original_line_starts[original_line_starts.len() - 1],
            };
            let line_feed_count =
                calculate_line_feed_count(&original, &original_line_starts, start, end);
            let black_leaf = Rc::new(Node::new_black_leaf());
            let root = Some(Rc::new(Node::new(
                start,
                end,
                line_feed_count,
                original.len(),
                BufferType::Original,
                Color::Black,
                Some(black_leaf.clone()),
                Some(black_leaf.clone()),
            )));

            Self {
                original,
                add: String::new(),
                root,
                undo_stack: VecDeque::new(),
                redo_stack: VecDeque::new(),
                black_leaf,
                double_black_leaf: Rc::new(Node::new_double_black_leaf()),
                last_change_in_buffer: BufferPosition::default(),
                add_compaction_threshold: MAX_ADD_BUFFER_BYTES,
                batch_edit_depth: 0,
                batch_undo_journal: Vec::new(),
                batch_redo_journal: Vec::new(),
                original_line_starts,
                add_line_starts: vec![0],
            }
        }
    }
    #[must_use]
    pub fn len(&self) -> usize {
        self.get_tree_len()
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    #[must_use]
    pub fn floor_char_boundary(&self, offset: usize) -> usize {
        let len = self.len();
        let mut pos = offset.min(len);
        if pos == 0 || pos == len {
            return pos;
        }
        while pos > 0 {
            let Some(&b) = self.get_bytes_starting_at(pos).first() else {
                break;
            };
            if (b & 0xC0) != 0x80 {
                break;
            }
            pos -= 1;
        }
        pos
    }
    #[must_use]
    pub fn ceil_char_boundary(&self, offset: usize) -> usize {
        let len = self.len();
        let mut pos = offset.min(len);
        while pos < len {
            let Some(&b) = self.get_bytes_starting_at(pos).first() else {
                break;
            };
            if (b & 0xC0) != 0x80 {
                break;
            }
            pos += 1;
        }
        pos
    }
    pub fn get_tree_len(&self) -> usize {
        match self.root.as_ref() {
            Some(root) => root.subtree_len,
            None => 0,
        }
    }
    pub fn get_line_feed_count(&self) -> usize {
        match self.root.as_ref() {
            Some(root) => root.subtree_line_feed_count,
            None => 0,
        }
    }
    fn buffer_and_lines(&self, buffer_type: BufferType) -> (&str, &[usize]) {
        match buffer_type {
            BufferType::Original => (&self.original, &self.original_line_starts),
            BufferType::Add => (&self.add, &self.add_line_starts),
        }
    }
    pub fn get_text(&self, content: &mut String) {
        if let Some(root_node) = self.root.as_ref() {
            self.in_order_traversal(root_node, content);
        }
    }
    pub fn get_sub_text(&self, content: &mut String, start_index: usize, length: usize) {
        if let Some(root_node) = self.root.as_ref() {
            if start_index >= root_node.subtree_len {
                return;
            }
            let length = length.min(root_node.subtree_len - start_index);
            self.get_sub_text_helper(root_node, content, start_index, length);
        }
    }
    pub fn get_bytes_starting_at(&self, start_index: usize) -> &[u8] {
        if let Some(root_node) = self.root.as_ref() {
            if start_index >= root_node.subtree_len {
                return &[];
            }
            self.bytes_for_node_at_offset_helper(root_node, start_index)
        } else {
            &[]
        }
    }
    /// Returns the slice of bytes in the piece containing `end_index - 1`,
    /// from the start of that piece up to `end_index`.
    pub fn get_bytes_ending_at(&self, end_index: usize) -> &[u8] {
        if end_index == 0 {
            return &[];
        }
        let Some(root_node) = self.root.as_ref() else {
            return &[];
        };
        let clamped = end_index.min(root_node.subtree_len);
        if clamped == 0 {
            return &[];
        }
        let mut offset = clamped - 1;
        let mut current_node = root_node.deref();
        let black_leaf = self.black_leaf.deref();
        let offset_in_node;
        loop {
            if offset < current_node.left_subtree_len {
                let candidate = current_node.left.as_ref().unwrap().deref();
                if std::ptr::eq(candidate, black_leaf) {
                    offset_in_node = offset.min(current_node.length.saturating_sub(1));
                    break;
                }
                current_node = candidate;
            } else if current_node.left_subtree_len + current_node.length > offset {
                offset_in_node = offset - current_node.left_subtree_len;
                break;
            } else {
                let candidate = current_node.right.as_ref().unwrap().deref();
                if std::ptr::eq(candidate, black_leaf) {
                    offset_in_node = offset.min(current_node.length.saturating_sub(1));
                    break;
                }
                offset -= current_node.left_subtree_len + current_node.length;
                current_node = candidate;
            }
        }
        let (buffer, line_starts) = self.buffer_and_lines(current_node.buffer_type);
        let piece_start = line_starts[current_node.start.line] + current_node.start.column;
        let piece_end = piece_start + (offset_in_node + 1).min(current_node.length);
        &buffer.as_bytes()[piece_start..piece_end]
    }
    /// If the entire document lives in a single piece (or is empty), returns it directly as `&str`.
    #[must_use]
    pub fn as_contiguous_str(&self) -> Option<&str> {
        let Some(root) = self.root.as_ref() else {
            return Some("");
        };
        let black_leaf = self.black_leaf.deref();
        if std::ptr::eq(root.left.as_ref()?.deref(), black_leaf)
            && std::ptr::eq(root.right.as_ref()?.deref(), black_leaf)
        {
            let (buffer, line_starts) = self.buffer_and_lines(root.buffer_type);
            let start = line_starts[root.start.line] + root.start.column;
            let end = line_starts[root.end.line] + root.end.column;
            Some(&buffer[start..end])
        } else {
            None
        }
    }
    /// Finds `(line_number, line_start_byte_offset)` for `byte_offset` in a single
    /// O(log P) tree descent instead of binary-searching line offsets.
    pub fn get_line_and_offset_at(&self, byte_offset: usize) -> (usize, usize) {
        let Some(root_node) = self.root.as_ref() else {
            return (0, 0);
        };
        let clamped = byte_offset.min(root_node.subtree_len);
        if clamped == 0 {
            return (0, 0);
        }
        let mut rem = clamped;
        let mut lines_before = 0usize;
        let mut node_doc_start = 0usize;
        let mut current = root_node.deref();
        let black_leaf = self.black_leaf.deref();
        while !std::ptr::eq(current, black_leaf) {
            if rem < current.left_subtree_len {
                current = current.left.as_ref().unwrap().deref();
            } else if rem <= current.left_subtree_len + current.length {
                lines_before += current.left_subtree_line_feed_count;
                node_doc_start += current.left_subtree_len;
                let offset_in_node = rem - current.left_subtree_len;
                let (_, line_starts) = self.buffer_and_lines(current.buffer_type);
                let piece_buf_start = line_starts[current.start.line] + current.start.column;
                let target_buf_offset = piece_buf_start + offset_in_node;
                let first_lf_idx = current.start.line + 1;
                let end_lf_idx = (first_lf_idx + current.line_feed_count).min(line_starts.len());
                let lf_slice = if first_lf_idx <= end_lf_idx {
                    &line_starts[first_lf_idx..end_lf_idx]
                } else {
                    &[]
                };
                let lfs_before = lf_slice.partition_point(|&ls| ls <= target_buf_offset);
                let line = lines_before + lfs_before;
                let line_start = if lfs_before > 0 {
                    node_doc_start + (lf_slice[lfs_before - 1] - piece_buf_start)
                } else if line == 0 {
                    0
                } else {
                    self.get_start_offset_of_a_line(line)
                };
                return (line, line_start);
            } else {
                rem -= current.left_subtree_len + current.length;
                lines_before += current.left_subtree_line_feed_count + current.line_feed_count;
                node_doc_start += current.left_subtree_len + current.length;
                current = current.right.as_ref().unwrap().deref();
            }
        }
        let total_lines = root_node.subtree_line_feed_count;
        (total_lines, self.get_start_offset_of_a_line(total_lines))
    }
    /// Computes the UTF-16 code unit count of the range `start..end` without allocating.
    #[must_use]
    pub fn utf16_len_in_range(&self, start: usize, end: usize) -> u32 {
        let len = self.len();
        let mut pos = start.min(len);
        let end = end.min(len);
        let mut utf16 = 0u32;
        while pos < end {
            let chunk = self.get_bytes_starting_at(pos);
            if chunk.is_empty() {
                break;
            }
            let take = chunk.len().min(end - pos);
            let slice = &chunk[..take];
            if slice.is_ascii() {
                utf16 = utf16.saturating_add(u32::try_from(take).unwrap_or(u32::MAX));
            } else {
                let mut rest = slice;
                while !rest.is_empty() {
                    match std::str::from_utf8(rest) {
                        Ok(s) => {
                            let count = u32::try_from(s.encode_utf16().count()).unwrap_or(u32::MAX);
                            utf16 = utf16.saturating_add(count);
                            break;
                        }
                        Err(err) => {
                            let valid = err.valid_up_to();
                            if valid > 0 {
                                if let Ok(s) = std::str::from_utf8(&rest[..valid]) {
                                    let count =
                                        u32::try_from(s.encode_utf16().count()).unwrap_or(u32::MAX);
                                    utf16 = utf16.saturating_add(count);
                                }
                                rest = &rest[valid..];
                            } else {
                                let skip =
                                    err.error_len().unwrap_or(rest.len()).min(rest.len()).max(1);
                                rest = &rest[skip..];
                            }
                        }
                    }
                }
            }
            pos += take;
        }
        utf16
    }
    /// Converts a UTF-16 column on `line` to a document byte offset without allocating.
    #[must_use]
    pub fn utf16_col_to_byte_offset(&self, line: usize, target_utf16: u32) -> usize {
        let total_lines = self.get_line_feed_count().saturating_add(1);
        if line >= total_lines {
            return self.len();
        }
        let line_start = self.get_start_offset_of_a_line(line);
        let mut content_end = TextSource::line_end(self, line);
        // Strip only `\n` or `\r\n` terminators; standalone trailing `\r` is ordinary content.
        if content_end > line_start {
            let tail = self.get_bytes_ending_at(content_end);
            if tail.last() == Some(&b'\n') {
                content_end -= 1;
                if content_end > line_start {
                    let prev = if tail.len() >= 2 {
                        tail.get(tail.len() - 2).copied()
                    } else {
                        self.get_bytes_ending_at(content_end).last().copied()
                    };
                    if prev == Some(b'\r') {
                        content_end -= 1;
                    }
                }
            }
        }
        let mut pos = line_start;
        let mut utf16 = 0u32;
        while pos < content_end {
            if utf16 >= target_utf16 {
                return pos;
            }
            let chunk = self.get_bytes_starting_at(pos);
            if chunk.is_empty() {
                break;
            }
            let take = chunk.len().min(content_end - pos);
            let slice = &chunk[..take];
            if slice.is_ascii() {
                let rem = usize::try_from(target_utf16.saturating_sub(utf16)).unwrap_or(usize::MAX);
                if rem <= take {
                    return pos + rem;
                }
                utf16 = utf16.saturating_add(u32::try_from(take).unwrap_or(u32::MAX));
                pos += take;
            } else if let Ok(s) = std::str::from_utf8(slice) {
                for (byte_idx, ch) in s.char_indices() {
                    if utf16 >= target_utf16 {
                        return pos + byte_idx;
                    }
                    utf16 = utf16.saturating_add(u32::try_from(ch.len_utf16()).unwrap_or(u32::MAX));
                }
                pos += take;
            } else {
                break;
            }
        }
        content_end
    }
    /// Searches for `query` forward or backward from `cursor_offset`, wrapping around
    /// the document, without copying the entire document into a `String`.
    #[must_use]
    pub fn find_wrapped(
        &self,
        query: &str,
        cursor_offset: usize,
        direction: SearchDirection,
    ) -> Option<usize> {
        let len = self.len();
        if query.is_empty() || len == 0 {
            return None;
        }
        if let Some(whole) = self.as_contiguous_str() {
            return find_wrapped_in_str(whole, query, cursor_offset, direction);
        }
        let qlen = query.len();
        let qbytes = query.as_bytes();
        match direction {
            SearchDirection::Forward => {
                let from =
                    self.ceil_char_boundary(cursor_offset.min(len).saturating_add(1).min(len));
                if let Some(found) = self.find_forward_in_range(qbytes, from, len) {
                    return Some(found);
                }
                let wrap_end = from.saturating_add(qlen.saturating_sub(1)).min(len);
                self.find_forward_in_range(qbytes, 0, wrap_end)
            }
            SearchDirection::Backward => {
                let from = self.floor_char_boundary(cursor_offset.min(len));
                if from > 0 {
                    let limit = self
                        .floor_char_boundary(from.saturating_add(qlen.saturating_sub(1)).min(len));
                    if let Some(found) = self.find_backward_in_range(qbytes, 0, limit) {
                        return Some(found);
                    }
                }
                self.find_backward_in_range(qbytes, 0, len)
            }
        }
    }
    fn find_forward_in_range(&self, needle: &[u8], start: usize, end: usize) -> Option<usize> {
        let nlen = needle.len();
        if nlen == 0 || end.saturating_sub(start) < nlen {
            return None;
        }
        let mut pos = start;
        let mut overlap: Vec<u8> = Vec::new();
        while pos < end {
            let chunk = self.get_bytes_starting_at(pos);
            if chunk.is_empty() {
                break;
            }
            let take = chunk.len().min(end - pos);
            let slice = &chunk[..take];
            if !overlap.is_empty() {
                let prev_len = overlap.len();
                let head_take = (nlen - 1).min(take);
                overlap.extend_from_slice(&slice[..head_take]);
                if let Some(rel) = find_bytes(&overlap, needle) {
                    return Some(pos - prev_len + rel);
                }
                overlap.truncate(prev_len);
            }
            if let Some(rel) = find_bytes(slice, needle) {
                return Some(pos + rel);
            }
            if nlen > 1 {
                let keep = nlen - 1;
                if take >= keep {
                    overlap.clear();
                    overlap.extend_from_slice(&slice[take - keep..]);
                } else {
                    let combined_len = overlap.len() + take;
                    if combined_len > keep {
                        let drop = combined_len - keep;
                        overlap.drain(..drop);
                    }
                    overlap.extend_from_slice(slice);
                }
            }
            pos += take;
        }
        None
    }
    fn find_backward_in_range(&self, needle: &[u8], start: usize, end: usize) -> Option<usize> {
        let nlen = needle.len();
        if nlen == 0 || end.saturating_sub(start) < nlen {
            return None;
        }
        let mut pos = end;
        let mut right_head: Vec<u8> = Vec::new();
        let mut scratch: Vec<u8> = Vec::new();
        while pos > start {
            let chunk = self.get_bytes_ending_at(pos);
            if chunk.is_empty() {
                break;
            }
            let take = chunk.len().min(pos - start);
            let slice = &chunk[chunk.len() - take..];
            let chunk_start = pos - take;
            if !right_head.is_empty() {
                let tail_take = (nlen - 1).min(take);
                scratch.clear();
                scratch.extend_from_slice(&slice[take - tail_take..]);
                scratch.extend_from_slice(&right_head);
                if let Some(rel) = rfind_bytes(&scratch, needle) {
                    return Some(pos - tail_take + rel);
                }
            }
            if let Some(rel) = rfind_bytes(slice, needle) {
                return Some(chunk_start + rel);
            }
            if nlen > 1 {
                let keep = nlen - 1;
                if take >= keep {
                    right_head.clear();
                    right_head.extend_from_slice(&slice[..keep]);
                } else {
                    scratch.clear();
                    scratch.extend_from_slice(slice);
                    let take_prev = (keep - take).min(right_head.len());
                    scratch.extend_from_slice(&right_head[..take_prev]);
                    std::mem::swap(&mut right_head, &mut scratch);
                }
            }
            pos = chunk_start;
        }
        None
    }
    pub fn get_line_text(&self, line_number: usize, content: &mut String) {
        if let Some(root_node) = self.root.as_ref() {
            let mut descent_to_line = self.node_at_start_of_line(root_node, line_number, content);
            if !descent_to_line.should_continue {
                return;
            }
            let mut has_next = self.next(&mut descent_to_line.path);
            let mut current_node = Self::last(&descent_to_line.path);
            while has_next {
                let (buffer, line_starts) = self.buffer_and_lines(current_node.buffer_type);
                if current_node.line_feed_count == 0 {
                    let line_start =
                        line_starts[current_node.start.line] + current_node.start.column;
                    let line_end = line_starts[current_node.end.line] + current_node.end.column;
                    content.push_str(&buffer[line_start..line_end]);
                    has_next = self.next(&mut descent_to_line.path);
                    current_node = Self::last(&descent_to_line.path);
                } else {
                    let line_start =
                        line_starts[current_node.start.line] + current_node.start.column;
                    let line_end = if current_node.start.line + 1 < line_starts.len() {
                        line_starts[current_node.start.line + 1]
                    } else {
                        buffer.len()
                    };
                    content.push_str(&buffer[line_start..line_end]);
                    break;
                }
            }
        }
    }

    fn node_at_start_of_line<'a>(
        &self,
        root: &'a Node,
        line_number: usize,
        content: &mut String,
    ) -> LineDescent<'a> {
        let mut line_number = line_number;
        let mut current_node = root;
        let mut path = NodePath::new();

        let black_leaf = self.black_leaf.deref();
        if line_number == 0 {
            let mut dest = current_node;
            while !std::ptr::eq(current_node, black_leaf) {
                path.push(current_node);
                dest = current_node;
                current_node = current_node.left.as_ref().unwrap().deref();
            }
            let (buffer, line_starts) = self.buffer_and_lines(dest.buffer_type);
            if dest.line_feed_count == 0 {
                let line_start = line_starts[dest.start.line] + dest.start.column;
                let line_end = line_starts[dest.end.line] + dest.end.column;
                content.push_str(&buffer[line_start..line_end]);
                return LineDescent {
                    should_continue: true,
                    path,
                };
            } else {
                let line_start = line_starts[dest.start.line] + dest.start.column;
                let line_end = if dest.start.line + 1 < line_starts.len() {
                    line_starts[dest.start.line + 1]
                } else {
                    buffer.len()
                };
                content.push_str(&buffer[line_start..line_end]);
                return LineDescent {
                    should_continue: false,
                    path,
                };
            }
        }
        while !std::ptr::eq(current_node, black_leaf) {
            path.push(current_node);
            if line_number <= current_node.left_subtree_line_feed_count {
                current_node = current_node.left.as_ref().unwrap();
            } else if current_node.left_subtree_line_feed_count + current_node.line_feed_count
                >= line_number
            {
                let offset_in_node = line_number - current_node.left_subtree_line_feed_count;
                let line = current_node.start.line + offset_in_node;
                let (buffer, line_starts) = self.buffer_and_lines(current_node.buffer_type);
                if line_number
                    < current_node.left_subtree_line_feed_count + current_node.line_feed_count
                {
                    let line_start = line_starts[line];
                    let line_end = if line + 1 < line_starts.len() {
                        line_starts[line + 1]
                    } else {
                        buffer.len()
                    };
                    content.push_str(&buffer[line_start..line_end]);
                    return LineDescent {
                        should_continue: false,
                        path,
                    };
                } else {
                    let line_start = line_starts[line];
                    let line_end = line_starts[current_node.end.line] + current_node.end.column;
                    content.push_str(&buffer[line_start..line_end]);
                    return LineDescent {
                        should_continue: true,
                        path,
                    };
                }
            } else {
                line_number -=
                    current_node.left_subtree_line_feed_count + current_node.line_feed_count;
                current_node = current_node.right.as_ref().unwrap();
            }
        }

        LineDescent {
            should_continue: false,
            path,
        }
    }

    pub fn get_start_offset_of_a_line(&self, line_number: usize) -> usize {
        if line_number == 0 {
            return 0;
        }
        if let Some(root_node) = self.root.as_ref() {
            let total_lines = root_node.subtree_line_feed_count + 1; // +1 for the last unterminated line
            if line_number >= total_lines {
                return root_node.subtree_len; // out of range — return empty
            }
            self.get_start_offset_of_a_line_helper(root_node, line_number)
        } else {
            0
        }
    }
    fn get_start_offset_of_a_line_helper(&self, root: &Node, line_number: usize) -> usize {
        let mut line_number = line_number;
        let mut current_node = root;
        let mut start_offset = 0;
        let black_leaf = self.black_leaf.deref();
        while !std::ptr::eq(current_node, black_leaf) {
            if line_number <= current_node.left_subtree_line_feed_count {
                current_node = current_node.left.as_ref().unwrap();
            } else if current_node.left_subtree_line_feed_count + current_node.line_feed_count
                >= line_number
            {
                let offset_in_node = line_number - current_node.left_subtree_line_feed_count;
                let line = current_node.start.line + offset_in_node;
                let line_starts = match current_node.buffer_type {
                    BufferType::Original => &self.original_line_starts,
                    BufferType::Add => &self.add_line_starts,
                };
                let start_of_this_node =
                    line_starts[current_node.start.line] + current_node.start.column;
                let start_of_line = line_starts[line];
                let difference = start_of_line - start_of_this_node;
                start_offset += current_node.left_subtree_len + difference;
                return start_offset;
            } else {
                line_number -=
                    current_node.left_subtree_line_feed_count + current_node.line_feed_count;
                start_offset += current_node.left_subtree_len + current_node.length;
                current_node = current_node.right.as_ref().unwrap();
            }
        }
        start_offset
    }
    pub fn get_lines_text(&self, start_line_num: usize, num_of_lines: usize, content: &mut String) {
        if num_of_lines == 0 {
            return;
        }
        if let Some(root_node) = self.root.as_ref() {
            let total_lines = root_node.subtree_line_feed_count + 1; // +1 for the last unterminated line
            if start_line_num >= total_lines {
                return; // out of range — return empty
            }
            // Clamp the requested count to the lines actually remaining. Without
            // this, `get_lines_helper` can overflow when computing
            // `start_line_num + num_of_lines` (e.g. `get_lines_text(1, usize::MAX)`).
            let num_of_lines = num_of_lines.min(total_lines - start_line_num);
            self.get_lines_helper(root_node, content, start_line_num, num_of_lines);
        }
    }
    fn get_lines_helper(
        &self,
        current_node: &Node,
        content: &mut String,
        start_line_num: usize,
        num_of_lines: usize,
    ) {
        if std::ptr::eq(current_node, self.black_leaf.deref()) {
            return;
        }
        let mut start_line_num = start_line_num;
        let mut num_of_lines = num_of_lines;
        if start_line_num == 0 && num_of_lines > current_node.left_subtree_line_feed_count {
            self.in_order_traversal(current_node.left.as_ref().unwrap(), content);
            num_of_lines = num_of_lines.saturating_sub(current_node.left_subtree_line_feed_count);
            start_line_num = current_node.left_subtree_line_feed_count;
        } else if start_line_num <= current_node.left_subtree_line_feed_count {
            self.get_lines_helper(
                current_node.left.as_ref().unwrap(),
                content,
                start_line_num,
                num_of_lines,
            );
            let lines_taken = min(
                current_node.left_subtree_line_feed_count - start_line_num,
                num_of_lines,
            );
            num_of_lines -= lines_taken;
            start_line_num = current_node.left_subtree_line_feed_count;
        }
        if num_of_lines == 0 {
            return;
        }
        if start_line_num
            <= current_node.left_subtree_line_feed_count + current_node.line_feed_count
        {
            let (buffer, line_starts) = self.buffer_and_lines(current_node.buffer_type);
            let offset_in_node = start_line_num - current_node.left_subtree_line_feed_count;
            let start_offset = if offset_in_node == 0 {
                line_starts[current_node.start.line] + current_node.start.column
            } else {
                let line = current_node.start.line + offset_in_node;
                line_starts[line]
            };
            let end_offset = if start_line_num + num_of_lines
                > current_node.left_subtree_line_feed_count + current_node.line_feed_count
            {
                line_starts[current_node.end.line] + current_node.end.column
            } else {
                let line = current_node.start.line + offset_in_node + num_of_lines;
                line_starts[line]
            };
            content.push_str(&buffer[start_offset..end_offset]);
            if num_of_lines <= current_node.line_feed_count - offset_in_node {
                return;
            }
            num_of_lines -= current_node.line_feed_count - offset_in_node;
            start_line_num =
                current_node.left_subtree_line_feed_count + current_node.line_feed_count;
        }
        if num_of_lines == 0 {
            return;
        }

        start_line_num -= current_node.left_subtree_line_feed_count + current_node.line_feed_count;
        let right_subtree_line_feed_count = current_node.subtree_line_feed_count
            - current_node.left_subtree_line_feed_count
            - current_node.line_feed_count;
        if start_line_num == 0 && num_of_lines > right_subtree_line_feed_count {
            self.in_order_traversal(current_node.right.as_ref().unwrap(), content);
        } else {
            self.get_lines_helper(
                current_node.right.as_ref().unwrap(),
                content,
                start_line_num,
                num_of_lines,
            );
        }
    }
    fn get_sub_text_helper(
        &self,
        current_node: &Node,
        content: &mut String,
        index: usize,
        length: usize,
    ) {
        if std::ptr::eq(current_node, self.black_leaf.deref()) {
            return;
        }
        let mut index = index;
        let mut length = length;
        if index == 0 && length >= current_node.left_subtree_len {
            self.in_order_traversal(current_node.left.as_ref().unwrap(), content);
            length = length.saturating_sub(current_node.left_subtree_len);
            index = current_node.left_subtree_len;
        } else if index < current_node.left_subtree_len {
            self.get_sub_text_helper(current_node.left.as_ref().unwrap(), content, index, length);
            let length_taken = min(current_node.left_subtree_len - index, length);
            length -= length_taken;
            index = current_node.left_subtree_len;
        }
        if length == 0 {
            return;
        }
        if index < current_node.left_subtree_len + current_node.length {
            let offset_in_node = index - current_node.left_subtree_len;
            let requested_len_in_node = min(current_node.length - offset_in_node, length);
            let content_str = match current_node.buffer_type {
                BufferType::Original => {
                    let start_offset = self.original_line_starts[current_node.start.line]
                        + current_node.start.column;
                    let start = self
                        .original
                        .floor_char_boundary(start_offset + offset_in_node);
                    let end = self
                        .original
                        .ceil_char_boundary(start_offset + offset_in_node + requested_len_in_node);
                    let end = min(end, start_offset + current_node.length);
                    &self.original[start..end]
                }
                BufferType::Add => {
                    let start_offset =
                        self.add_line_starts[current_node.start.line] + current_node.start.column;
                    let start = self.add.floor_char_boundary(start_offset + offset_in_node);
                    let end = self
                        .add
                        .ceil_char_boundary(start_offset + offset_in_node + requested_len_in_node);
                    let end = min(end, start_offset + current_node.length);
                    &self.add[start..end]
                }
            };
            content.push_str(content_str);
            if length <= requested_len_in_node {
                return;
            }
            length -= requested_len_in_node;
            index = current_node.left_subtree_len + current_node.length;
        }
        if length == 0 {
            return;
        }

        index -= current_node.left_subtree_len + current_node.length;
        let right_subtree_len =
            current_node.subtree_len - current_node.left_subtree_len - current_node.length;
        if index == 0 && length >= right_subtree_len {
            self.in_order_traversal(current_node.right.as_ref().unwrap(), content);
        } else {
            self.get_sub_text_helper(current_node.right.as_ref().unwrap(), content, index, length);
        }
    }
    fn push_undo(&mut self, node: Option<Rc<Node>>) {
        if self.undo_stack.len() >= MAX_UNDO_HISTORY
            && let Some(evicted) = self.undo_stack.pop_front()
            && self.batch_edit_depth > 0
        {
            self.batch_undo_journal
                .push(UndoJournalOp::PoppedFront(evicted));
        }
        self.undo_stack.push_back(node);
        if self.batch_edit_depth > 0 {
            self.batch_undo_journal.push(UndoJournalOp::PushedBack);
        }
    }
    fn push_redo(&mut self, node: Option<Rc<Node>>) {
        if self.redo_stack.len() >= MAX_UNDO_HISTORY
            && let Some(evicted) = self.redo_stack.pop_front()
            && self.batch_edit_depth > 0
        {
            self.batch_redo_journal
                .push(RedoJournalOp::PoppedFront(evicted));
        }
        self.redo_stack.push_back(node);
        if self.batch_edit_depth > 0 {
            self.batch_redo_journal.push(RedoJournalOp::PushedBack);
        }
    }
    fn clear_redo(&mut self) {
        if self.redo_stack.is_empty() {
            return;
        }
        if self.batch_edit_depth > 0 {
            let cleared = std::mem::take(&mut self.redo_stack);
            self.batch_redo_journal
                .push(RedoJournalOp::Cleared(cleared));
        } else {
            self.redo_stack.clear();
        }
    }
    fn rewind_batch_journals(&mut self, saved_undo_len: usize, saved_redo_len: usize) {
        while self.batch_undo_journal.len() > saved_undo_len
            && let Some(op) = self.batch_undo_journal.pop()
        {
            match op {
                UndoJournalOp::PushedBack => {
                    self.undo_stack.pop_back();
                }
                UndoJournalOp::PoppedFront(evicted) => {
                    self.undo_stack.push_front(evicted);
                }
                UndoJournalOp::PoppedBack(popped) => {
                    self.undo_stack.push_back(popped);
                }
            }
        }
        while self.batch_redo_journal.len() > saved_redo_len
            && let Some(op) = self.batch_redo_journal.pop()
        {
            match op {
                RedoJournalOp::PushedBack => {
                    self.redo_stack.pop_back();
                }
                RedoJournalOp::PoppedFront(evicted) => {
                    self.redo_stack.push_front(evicted);
                }
                RedoJournalOp::PoppedBack(popped) => {
                    self.redo_stack.push_back(popped);
                }
                RedoJournalOp::Cleared(cleared) => {
                    self.redo_stack = cleared;
                }
            }
        }
    }
    #[must_use]
    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }
    #[must_use]
    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }
    pub fn undo(&mut self) {
        if let Some(replacement_root) = self.undo_stack.pop_back() {
            if self.batch_edit_depth > 0 {
                self.batch_undo_journal
                    .push(UndoJournalOp::PoppedBack(replacement_root.clone()));
            }
            self.push_redo(self.root.clone());
            self.root = replacement_root;
        };
    }
    pub fn redo(&mut self) {
        if let Some(replacement_root) = self.redo_stack.pop_back() {
            if self.batch_edit_depth > 0 {
                self.batch_redo_journal
                    .push(RedoJournalOp::PoppedBack(replacement_root.clone()));
            }
            self.push_undo(self.root.clone());
            self.root = replacement_root;
        };
    }

    /// Applies multiple edits (e.g. LSP formatting or code actions) as a single undo step.
    pub fn batch_edit<F: FnOnce(&mut Self)>(&mut self, f: F) {
        self.batch_edit_tracked(f);
    }

    pub(crate) fn batch_edit_tracked<R, F: FnOnce(&mut Self) -> R>(&mut self, f: F) -> (R, bool) {
        struct BatchEditGuard<'a> {
            tree: &'a mut PieceTree,
            saved_root: Option<Rc<Node>>,
            saved_undo_journal_len: usize,
            saved_redo_journal_len: usize,
            saved_last_change: BufferPosition,
            saved_add_len: usize,
            completed: bool,
        }

        impl Drop for BatchEditGuard<'_> {
            fn drop(&mut self) {
                if self.completed {
                    return;
                }
                self.tree.batch_edit_depth -= 1;
                self.tree.rewind_batch_journals(
                    self.saved_undo_journal_len,
                    self.saved_redo_journal_len,
                );
                self.tree.root = self.saved_root.take();
                if self.tree.add.len() == self.saved_add_len {
                    self.tree.last_change_in_buffer = self.saved_last_change;
                }
            }
        }

        let saved_root = self.root.clone();
        let saved_undo_journal_len = self.batch_undo_journal.len();
        let saved_redo_journal_len = self.batch_redo_journal.len();
        let saved_last_change = self.last_change_in_buffer;
        let saved_add_len = self.add.len();
        self.batch_edit_depth += 1;

        let mut guard = BatchEditGuard {
            tree: self,
            saved_root,
            saved_undo_journal_len,
            saved_redo_journal_len,
            saved_last_change,
            saved_add_len,
            completed: false,
        };

        let result = f(guard.tree);

        guard.completed = true;
        guard.tree.batch_edit_depth -= 1;
        // Rewind only the undo/redo stack mutations performed inside `f` in O(|ops|)
        // instead of cloning the full history stacks (up to MAX_UNDO_HISTORY).
        guard
            .tree
            .rewind_batch_journals(guard.saved_undo_journal_len, guard.saved_redo_journal_len);

        let root_changed = match (&guard.saved_root, &guard.tree.root) {
            (Some(a), Some(b)) => !Rc::ptr_eq(a, b),
            (None, None) => false,
            _ => true,
        };
        if root_changed {
            guard.tree.push_undo(guard.saved_root.take());
            guard.tree.clear_redo();
        } else if guard.tree.add.len() == guard.saved_add_len {
            guard.tree.last_change_in_buffer = guard.saved_last_change;
        }
        guard.tree.maybe_compact_add();
        (result, root_changed)
    }

    fn maybe_compact_add(&mut self) {
        if self.batch_edit_depth > 0 || self.add.len() < self.add_compaction_threshold {
            return;
        }
        self.compact_add_buffer();
        self.add_compaction_threshold = MAX_ADD_BUFFER_BYTES.max(self.add.len().saturating_mul(2));
    }

    /// Reclaims unreachable bytes from the append-only `add` buffer by compacting
    /// every Add piece referenced by the current tree and undo/redo history.
    fn compact_add_buffer(&mut self) {
        let black_leaf = self.black_leaf.clone();
        let double_black_leaf = self.double_black_leaf.clone();
        let mut intervals: Vec<(usize, usize)> = Vec::new();
        let mut visited: HashSet<*const Node> = HashSet::new();
        let mut stack: Vec<Rc<Node>> = Vec::new();
        if let Some(root) = self.root.as_ref() {
            stack.push(root.clone());
        }
        stack.extend(self.undo_stack.iter().flatten().cloned());
        stack.extend(self.redo_stack.iter().flatten().cloned());

        while let Some(node) = stack.pop() {
            if Rc::ptr_eq(&node, &black_leaf) || Rc::ptr_eq(&node, &double_black_leaf) {
                continue;
            }
            if !visited.insert(Rc::as_ptr(&node)) {
                continue;
            }
            if node.buffer_type == BufferType::Add && node.length > 0 {
                let start = self.add_line_starts[node.start.line] + node.start.column;
                let end = self.add_line_starts[node.end.line] + node.end.column;
                if start < end {
                    intervals.push((start, end));
                }
            }
            if let Some(left) = node.left.as_ref() {
                stack.push(left.clone());
            }
            if let Some(right) = node.right.as_ref() {
                stack.push(right.clone());
            }
        }

        if intervals.is_empty() {
            self.add.clear();
            self.add_line_starts.clear();
            self.add_line_starts.push(0);
            self.last_change_in_buffer = BufferPosition::default();
            return;
        }

        intervals.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(intervals.len());
        for (start, end) in intervals {
            if let Some(last) = merged.last_mut()
                && start <= last.1
            {
                last.1 = last.1.max(end);
                continue;
            }
            merged.push((start, end));
        }

        let total_bytes: usize = merged.iter().map(|(start, end)| end - start).sum();
        let mut new_add = String::with_capacity(total_bytes);
        let mut new_line_starts = vec![0usize];
        let mut segments = Vec::with_capacity(merged.len());
        for (old_start, old_end) in merged {
            let new_start = new_add.len();
            let slice = &self.add[old_start..old_end];
            new_add.push_str(slice);
            find_line_starts(slice, new_start, &mut new_line_starts);
            segments.push((old_start, old_end, new_start));
        }

        let old_line_starts = std::mem::take(&mut self.add_line_starts);
        let old_last_change = self.last_change_in_buffer;
        let old_last_offset = old_line_starts.get(old_last_change.line).and_then(|start| {
            let offset = start.checked_add(old_last_change.column)?;
            (offset <= self.add.len()).then_some(offset)
        });
        let new_last_change = old_last_offset
            .map(|offset| {
                position_for_offset(&new_line_starts, map_compacted_offset(&segments, offset))
            })
            .unwrap_or_default();

        let mut memo: HashMap<*const Node, Rc<Node>> = HashMap::new();
        let mut rewrite = |node: &Rc<Node>| {
            rewrite_node_for_compaction(
                node,
                &black_leaf,
                &double_black_leaf,
                &old_line_starts,
                &segments,
                &new_line_starts,
                &mut memo,
            )
        };
        let new_root = self.root.as_ref().map(&mut rewrite);
        let mut new_undo = VecDeque::with_capacity(self.undo_stack.len());
        for entry in self.undo_stack.iter() {
            new_undo.push_back(entry.as_ref().map(&mut rewrite));
        }
        let mut new_redo = VecDeque::with_capacity(self.redo_stack.len());
        for entry in self.redo_stack.iter() {
            new_redo.push_back(entry.as_ref().map(&mut rewrite));
        }

        self.add = new_add;
        self.add_line_starts = new_line_starts;
        self.root = new_root;
        self.undo_stack = new_undo;
        self.redo_stack = new_redo;
        self.last_change_in_buffer = new_last_change;
    }

    #[cfg(test)]
    pub fn compact_add_for_test(&mut self) {
        self.compact_add_buffer();
    }

    #[cfg(test)]
    pub fn add_buffer_len(&self) -> usize {
        self.add.len()
    }

    #[cfg(test)]
    pub fn force_compact_add_threshold(&mut self, threshold: usize) {
        self.add_compaction_threshold = threshold;
    }

    fn in_order_traversal(&self, node: &Node, content: &mut String) {
        if std::ptr::eq(node, self.black_leaf.deref()) {
            return;
        }
        self.in_order_traversal(node.left.as_ref().unwrap(), content);
        let content_str = match node.buffer_type {
            BufferType::Original => {
                let start_offset = self.original_line_starts[node.start.line] + node.start.column;
                let end_offset = self.original_line_starts[node.end.line] + node.end.column;
                &self.original[start_offset..end_offset]
            }
            BufferType::Add => {
                let start_offset = self.add_line_starts[node.start.line] + node.start.column;
                let end_offset = self.add_line_starts[node.end.line] + node.end.column;
                &self.add[start_offset..end_offset]
            }
        };
        content.push_str(content_str);
        self.in_order_traversal(node.right.as_ref().unwrap(), content);
    }
    fn remove_right_most(&self, node: &Node) -> Rc<Node> {
        if Rc::ptr_eq(node.right.as_ref().unwrap(), &self.black_leaf) {
            let left = node.left.as_ref().unwrap().clone();
            if Rc::ptr_eq(&left, &self.black_leaf) {
                if node.color == Color::Black {
                    return self.double_black_leaf.clone();
                } else {
                    return self.black_leaf.clone();
                }
            } else {
                if node.color == Color::Black {
                    let new_node = Rc::new(Node::new(
                        left.start,
                        left.end,
                        left.line_feed_count,
                        left.length,
                        left.buffer_type,
                        left.color.plus_black(),
                        left.left.clone(),
                        left.right.clone(),
                    ));
                    return new_node;
                } else {
                    return left;
                }
            }
        }
        let new_right = self.remove_right_most(node.right.as_ref().unwrap());
        let new_current_node = Rc::new(Node::new(
            node.start,
            node.end,
            node.line_feed_count,
            node.length,
            node.buffer_type,
            node.color,
            node.left.clone(),
            Some(new_right),
        ));
        self.bubble(new_current_node)
    }
    fn find_right_most(&self, node: &Node) -> NodeInfo {
        let mut current = node;
        let mut dest = current;
        let black_leaf = self.black_leaf.deref();
        while !std::ptr::eq(current, black_leaf) {
            dest = current;
            current = current.right.as_ref().unwrap();
        }
        NodeInfo {
            start: dest.start,
            end: dest.end,
            line_feed_count: dest.line_feed_count,
            length: dest.length,
            buffer_type: dest.buffer_type,
        }
    }

    fn find_node_at<'a>(&self, root: &'a Node, offset: usize) -> (&'a Node, usize, usize) {
        let mut offset = offset;
        let mut start_offset = 0;
        let mut current_node = root;
        let black_leaf = self.black_leaf.deref();
        let mut last_valid = root;
        while !std::ptr::eq(current_node, black_leaf) {
            last_valid = current_node;
            if offset < current_node.left_subtree_len {
                current_node = current_node.left.as_ref().unwrap().deref();
            } else if current_node.left_subtree_len + current_node.length >= offset {
                let offset_in_node = offset - current_node.left_subtree_len;
                return (
                    current_node,
                    start_offset + current_node.left_subtree_len,
                    offset_in_node,
                );
            } else {
                offset -= current_node.left_subtree_len + current_node.length;
                start_offset += current_node.left_subtree_len + current_node.length;
                current_node = current_node.right.as_ref().unwrap().deref();
            }
        }
        (last_valid, start_offset, 0)
    }

    fn node_path_at<'a>(&self, root: &'a Node, offset: usize) -> NodePath<'a> {
        let mut offset = offset;
        let mut current_node = root;
        let mut path = NodePath::new();
        let black_leaf = self.black_leaf.deref();
        while !std::ptr::eq(current_node, black_leaf) {
            path.push(current_node);
            if offset < current_node.left_subtree_len {
                current_node = current_node.left.as_ref().unwrap();
            } else if current_node.left_subtree_len + current_node.length >= offset {
                return path;
            } else {
                offset -= current_node.left_subtree_len + current_node.length;
                current_node = current_node.right.as_ref().unwrap();
            }
        }
        path
    }
    fn bytes_for_node_at_offset_helper<'a>(&'a self, root: &Node, offset: usize) -> &'a [u8] {
        let mut offset = offset;
        let mut current_node = root;
        let black_leaf = &self.black_leaf;
        let offset_in_node;
        loop {
            if offset < current_node.left_subtree_len {
                let candidate_next_node = current_node.left.as_ref().unwrap();
                if Rc::ptr_eq(candidate_next_node, black_leaf) {
                    offset_in_node = offset.min(current_node.length);
                    break;
                } else {
                    current_node = candidate_next_node;
                }
            } else if current_node.left_subtree_len + current_node.length > offset {
                offset_in_node = offset - current_node.left_subtree_len;

                break;
            } else {
                let candidate_next_node = current_node.right.as_ref().unwrap();
                if Rc::ptr_eq(candidate_next_node, black_leaf) {
                    offset_in_node = offset.min(current_node.length);
                    break;
                } else {
                    offset -= current_node.left_subtree_len + current_node.length;
                    current_node = candidate_next_node;
                }
            }
        }
        match current_node.buffer_type {
            BufferType::Original => {
                let start_offset = self.original_line_starts[current_node.start.line]
                    + current_node.start.column
                    + offset_in_node;
                let end_offset =
                    self.original_line_starts[current_node.end.line] + current_node.end.column;
                &self.original.as_bytes()[start_offset..end_offset]
            }
            BufferType::Add => {
                let start_offset = self.add_line_starts[current_node.start.line]
                    + current_node.start.column
                    + offset_in_node;
                let end_offset =
                    self.add_line_starts[current_node.end.line] + current_node.end.column;
                &self.add.as_bytes()[start_offset..end_offset]
            }
        }
    }
    fn insert_at(&self, current_node: &Node, offset: usize, node_to_insert: Rc<Node>) -> Rc<Node> {
        if std::ptr::eq(current_node, self.black_leaf.deref()) {
            return node_to_insert;
        }
        if offset <= current_node.left_subtree_len {
            let left_path =
                self.insert_at(current_node.left.as_ref().unwrap(), offset, node_to_insert);
            let new_current_node = Rc::new(Node::new(
                current_node.start,
                current_node.end,
                current_node.line_feed_count,
                current_node.length,
                current_node.buffer_type,
                current_node.color,
                Some(left_path),
                current_node.right.clone(),
            ));
            Self::rebalance(new_current_node)
        } else {
            let right_offset = offset.checked_sub(current_node.left_subtree_len + current_node.length).expect("in our current insert inserts only happen at boundaries ,so it this is occurring there is an issue");
            let right_path = self.insert_at(
                current_node.right.as_ref().unwrap(),
                right_offset,
                node_to_insert,
            );
            let new_current_node = Rc::new(Node::new(
                current_node.start,
                current_node.end,
                current_node.line_feed_count,
                current_node.length,
                current_node.buffer_type,
                current_node.color,
                current_node.left.clone(),
                Some(right_path),
            ));
            Self::rebalance(new_current_node)
        }
    }
    fn delete_at(&self, current_node: &Node, offset: usize) -> Rc<Node> {
        if offset < current_node.left_subtree_len {
            let left_path = self.delete_at(current_node.left.as_ref().unwrap(), offset);

            self.bubble(Rc::new(Node::new(
                current_node.start,
                current_node.end,
                current_node.line_feed_count,
                current_node.length,
                current_node.buffer_type,
                current_node.color,
                Some(left_path),
                current_node.right.clone(),
            )))
        } else if offset >= current_node.left_subtree_len + current_node.length {
            let right_offset = offset - (current_node.left_subtree_len + current_node.length);
            let right_path = self.delete_at(current_node.right.as_ref().unwrap(), right_offset);

            self.bubble(Rc::new(Node::new(
                current_node.start,
                current_node.end,
                current_node.line_feed_count,
                current_node.length,
                current_node.buffer_type,
                current_node.color,
                current_node.left.clone(),
                Some(right_path),
            )))
        } else {
            self.remove_node(current_node)
        }
    }
    fn remove_node(&self, node: &Node) -> Rc<Node> {
        let left = node.left.as_ref().unwrap();
        let right = node.right.as_ref().unwrap();
        let black_leaf = &self.black_leaf;
        if !Rc::ptr_eq(left, black_leaf) && !Rc::ptr_eq(right, black_leaf) {
            let node_info = self.find_right_most(left);
            let new_left = self.remove_right_most(left);
            let new_node = Rc::new(Node::new(
                node_info.start,
                node_info.end,
                node_info.line_feed_count,
                node_info.length,
                node_info.buffer_type,
                node.color,
                Some(new_left),
                Some(right.clone()),
            ));
            self.bubble(new_node)
        } else if Rc::ptr_eq(left, black_leaf) && Rc::ptr_eq(right, black_leaf) {
            match node.color {
                Color::NegativeBlack => self.black_leaf.clone(),
                Color::Red => self.black_leaf.clone(),
                Color::Black => self.double_black_leaf.clone(),
                Color::DoubleBlack => self.double_black_leaf.clone(),
            }
        } else {
            if Rc::ptr_eq(right, black_leaf) {
                if node.color == Color::Black {
                    Rc::new(Node::new(
                        left.start,
                        left.end,
                        left.line_feed_count,
                        left.length,
                        left.buffer_type,
                        left.color.plus_black(),
                        left.left.clone(),
                        left.right.clone(),
                    ))
                } else {
                    left.clone()
                }
            } else {
                if node.color == Color::Black {
                    Rc::new(Node::new(
                        right.start,
                        right.end,
                        right.line_feed_count,
                        right.length,
                        right.buffer_type,
                        right.color.plus_black(),
                        right.left.clone(),
                        right.right.clone(),
                    ))
                } else {
                    right.clone()
                }
            }
        }
    }
    fn shrink_piece_to_suffix(&self, node: &Node, end_node_pos_remainder: usize) -> NodeInfo {
        let start_offset = match node.buffer_type {
            BufferType::Original => {
                self.original_line_starts[node.start.line]
                    + node.start.column
                    + end_node_pos_remainder
            }
            BufferType::Add => {
                self.add_line_starts[node.start.line] + node.start.column + end_node_pos_remainder
            }
        };
        let (buffer, line_starts) = self.buffer_and_lines(node.buffer_type);
        let start = position_for_offset(line_starts, start_offset);
        let line_feed_count = calculate_line_feed_count(buffer, line_starts, start, node.end);

        NodeInfo {
            start,
            end: node.end,
            line_feed_count,
            length: node.length - end_node_pos_remainder,
            buffer_type: node.buffer_type,
        }
    }
    fn shrink_piece_to_prefix(&self, node: &Node, start_node_pos_remainder: usize) -> NodeInfo {
        let end_offset = match node.buffer_type {
            BufferType::Original => {
                self.original_line_starts[node.start.line]
                    + node.start.column
                    + start_node_pos_remainder
            }
            BufferType::Add => {
                self.add_line_starts[node.start.line] + node.start.column + start_node_pos_remainder
            }
        };
        let (buffer, line_starts) = self.buffer_and_lines(node.buffer_type);
        let end = position_for_offset(line_starts, end_offset);
        let line_feed_count = calculate_line_feed_count(buffer, line_starts, node.start, end);
        NodeInfo {
            start: node.start,
            end,
            line_feed_count,
            length: start_node_pos_remainder,
            buffer_type: node.buffer_type,
        }
    }
    fn expand_piece(&self, node: &Node, start_node_pos_remainder: usize) -> NodeInfo {
        let end_offset = match node.buffer_type {
            BufferType::Original => {
                self.original_line_starts[node.end.line]
                    + node.end.column
                    + start_node_pos_remainder
            }
            BufferType::Add => {
                self.add_line_starts[node.end.line] + node.end.column + start_node_pos_remainder
            }
        };
        let (buffer, line_starts) = self.buffer_and_lines(node.buffer_type);
        let end = position_for_offset(line_starts, end_offset);
        let line_feed_count = calculate_line_feed_count(buffer, line_starts, node.start, end);
        NodeInfo {
            start: node.start,
            end,
            line_feed_count,
            length: node.length + start_node_pos_remainder,
            buffer_type: node.buffer_type,
        }
    }
    fn get_correct_ending_boundary(&self, piece: &Node, remainder: usize) -> usize {
        let buff = match piece.buffer_type {
            BufferType::Original => &self.original,
            BufferType::Add => &self.add,
        };
        let line_starts = match piece.buffer_type {
            BufferType::Original => &self.original_line_starts,
            BufferType::Add => &self.add_line_starts,
        };
        let start_offset = line_starts[piece.start.line] + piece.start.column;
        let offset = start_offset + remainder;
        let current_boundary = buff.ceil_char_boundary(offset);
        current_boundary - start_offset
    }
    fn get_correct_starting_boundary(&self, piece: &Node, remainder: usize) -> usize {
        let buff = match piece.buffer_type {
            BufferType::Original => &self.original,
            BufferType::Add => &self.add,
        };
        let line_starts = match piece.buffer_type {
            BufferType::Original => &self.original_line_starts,
            BufferType::Add => &self.add_line_starts,
        };
        let start_offset = line_starts[piece.start.line] + piece.start.column;
        let offset = start_offset + remainder;
        let current_boundary = buff.floor_char_boundary(offset);
        current_boundary - start_offset
    }
    pub fn delete(&mut self, offset: usize, length: usize) {
        if length == 0 {
            return;
        }
        if let Some(root_node) = self.root.take() {
            if offset >= root_node.subtree_len {
                self.root = Some(root_node);
                return;
            }
            let length = length.min(root_node.subtree_len - offset);
            self.push_undo(Some(root_node.clone()));
            self.clear_redo();
            if offset == 0 && length >= root_node.subtree_len {
                self.root = None;
                return;
            }

            let root_node_deref = root_node.deref();
            let (start_piece, start_piece_offset, start_remainder) =
                self.find_node_at(root_node_deref, offset);
            let (end_piece, end_piece_offset, end_remainder) =
                self.find_node_at(root_node_deref, offset + length);
            if std::ptr::eq(start_piece, end_piece) {
                if start_remainder == 0 && end_remainder == start_piece.length {
                    let new_root = self.delete_at(root_node_deref, offset);
                    self.set_root_from(new_root);
                } else if start_remainder == 0 && end_remainder < start_piece.length {
                    let snapped_remainder =
                        self.get_correct_ending_boundary(end_piece, end_remainder);
                    let suffix = self.shrink_piece_to_suffix(start_piece, snapped_remainder);
                    if suffix.length == 0 {
                        let new_root = self.delete_at(root_node_deref, start_piece_offset);
                        self.set_root_from(new_root);
                    } else {
                        let new_root =
                            Self::replace_at(root_node_deref, start_piece_offset, suffix);
                        self.root = Some(new_root);
                    }
                } else if start_remainder > 0 && end_remainder == start_piece.length {
                    let snapped_remainder =
                        self.get_correct_starting_boundary(start_piece, start_remainder);
                    let prefix = self.shrink_piece_to_prefix(start_piece, snapped_remainder);
                    if prefix.length == 0 {
                        let new_root = self.delete_at(root_node_deref, start_piece_offset);
                        self.set_root_from(new_root);
                    } else {
                        let new_root =
                            Self::replace_at(root_node_deref, start_piece_offset, prefix);
                        self.root = Some(new_root);
                    }
                } else {
                    let snapped_remainder_start =
                        self.get_correct_starting_boundary(start_piece, start_remainder);
                    let prefix = self.shrink_piece_to_prefix(start_piece, snapped_remainder_start);
                    let snapped_remainder_end =
                        self.get_correct_ending_boundary(end_piece, end_remainder);
                    let suffix_info = self.shrink_piece_to_suffix(end_piece, snapped_remainder_end);
                    if prefix.length == 0 && suffix_info.length == 0 {
                        let new_root = self.delete_at(root_node_deref, start_piece_offset);
                        self.set_root_from(new_root);
                    } else if prefix.length == 0 {
                        let new_root =
                            Self::replace_at(root_node_deref, start_piece_offset, suffix_info);
                        self.root = Some(new_root);
                    } else if suffix_info.length == 0 {
                        let new_root =
                            Self::replace_at(root_node_deref, start_piece_offset, prefix);
                        self.root = Some(new_root);
                    } else {
                        let new_root =
                            Self::replace_at(root_node_deref, start_piece_offset, prefix);
                        let suffix = Rc::new(Node::new(
                            suffix_info.start,
                            suffix_info.end,
                            suffix_info.line_feed_count,
                            suffix_info.length,
                            start_piece.buffer_type,
                            Color::Red,
                            Some(self.black_leaf.clone()),
                            Some(self.black_leaf.clone()),
                        ));
                        let new_root = self.insert_at(
                            new_root.deref(),
                            start_piece_offset + snapped_remainder_start,
                            suffix,
                        );
                        self.set_root_from(new_root);
                    }
                }
            } else {
                let mut path = self.node_path_at(root_node_deref, offset);
                let snapped_remainder =
                    self.get_correct_starting_boundary(start_piece, start_remainder);
                let left = self.shrink_piece_to_prefix(start_piece, snapped_remainder);
                let snapped_remainder = self.get_correct_ending_boundary(end_piece, end_remainder);
                let right = self.shrink_piece_to_suffix(end_piece, snapped_remainder);
                let mut between: Vec<usize> = Vec::new();
                let mut at = start_piece_offset + start_piece.length;
                while self.next(&mut path) && !std::ptr::eq(Self::last(&path), end_piece) {
                    between.push(at);
                    at += Self::last(&path).length;
                }
                let mut new_root = if right.length == 0 {
                    self.blacken(self.delete_at(root_node_deref, end_piece_offset))
                } else {
                    Self::replace_at(root_node_deref, end_piece_offset, right)
                };

                for &at in between.iter().rev() {
                    new_root = self.blacken(self.delete_at(new_root.deref(), at));
                }
                let final_root = if left.length == 0 {
                    self.delete_at(new_root.deref(), start_piece_offset)
                } else {
                    Self::replace_at(new_root.deref(), start_piece_offset, left)
                };
                self.set_root_from(final_root);
            }
        }
    }

    fn last<'a>(path: &NodePath<'a>) -> &'a Node {
        path.last()
    }
    fn next<'a>(&self, path: &mut NodePath<'a>) -> bool {
        let mut node = Self::last(path);
        let right = node.right.as_ref().unwrap().deref();
        let black_leaf = self.black_leaf.deref();
        if !std::ptr::eq(right, black_leaf) {
            let mut n = right;
            while !std::ptr::eq(n, black_leaf) {
                path.push(n);
                n = n.left.as_ref().unwrap().deref();
            }
            return true;
        }
        while path.len() > 1 {
            path.pop();
            let parent = Self::last(path);
            if std::ptr::eq(parent.left.as_ref().unwrap().deref(), node) {
                return true;
            }
            node = parent;
        }

        false
    }

    fn replace_at(current_node: &Node, offset: usize, node_that_replaces: NodeInfo) -> Rc<Node> {
        if offset < current_node.left_subtree_len {
            let left_path = Self::replace_at(
                current_node.left.as_ref().unwrap(),
                offset,
                node_that_replaces,
            );

            Rc::new(Node::new(
                current_node.start,
                current_node.end,
                current_node.line_feed_count,
                current_node.length,
                current_node.buffer_type,
                current_node.color,
                Some(left_path),
                current_node.right.clone(),
            ))
        } else if offset >= current_node.left_subtree_len + current_node.length {
            let right_offset = offset - (current_node.left_subtree_len + current_node.length);
            let right_path = Self::replace_at(
                current_node.right.as_ref().unwrap(),
                right_offset,
                node_that_replaces,
            );

            Rc::new(Node::new(
                current_node.start,
                current_node.end,
                current_node.line_feed_count,
                current_node.length,
                current_node.buffer_type,
                current_node.color,
                current_node.left.clone(),
                Some(right_path),
            ))
        } else {
            Rc::new(Node::new(
                node_that_replaces.start,
                node_that_replaces.end,
                node_that_replaces.line_feed_count,
                node_that_replaces.length,
                node_that_replaces.buffer_type,
                current_node.color,
                current_node.left.clone(),
                current_node.right.clone(),
            ))
        }
    }
    fn pre_insert(&mut self, content: &str) -> Rc<Node> {
        let start = BufferPosition {
            line: self.add_line_starts.len() - 1,
            column: self.add.len() - self.add_line_starts[self.add_line_starts.len() - 1],
        };
        find_line_starts(content, self.add.len(), &mut self.add_line_starts);
        self.add.push_str(content);
        let end = BufferPosition {
            line: self.add_line_starts.len() - 1,
            column: self.add.len() - self.add_line_starts[self.add_line_starts.len() - 1],
        };
        let line_feed_count =
            calculate_line_feed_count(&self.add, &self.add_line_starts, start, end);
        Rc::new(Node::new(
            start,
            end,
            line_feed_count,
            content.len(),
            BufferType::Add,
            Color::Red,
            Some(self.black_leaf.clone()),
            Some(self.black_leaf.clone()),
        ))
    }

    pub fn insert(&mut self, content: &str, offset: usize) {
        if content.is_empty() {
            return;
        }
        if let Some(root_node) = self.root.take() {
            let offset = offset.min(root_node.subtree_len);
            self.push_undo(Some(root_node.clone()));
            self.clear_redo();

            let root_node_deref = root_node.deref();
            let (piece, piece_start_offset, piece_remainder) =
                self.find_node_at(root_node_deref, offset);
            let can_coalesce = piece.buffer_type == BufferType::Add
                && piece.end == self.last_change_in_buffer
                && piece_start_offset + piece.length == offset
                && self.add_line_starts[piece.end.line] + piece.end.column == self.add.len();
            if can_coalesce {
                find_line_starts(content, self.add.len(), &mut self.add_line_starts);
                self.add.push_str(content);
                let replacement = self.expand_piece(piece, content.len());
                self.last_change_in_buffer = replacement.end;
                let new_root = Self::replace_at(root_node_deref, piece_start_offset, replacement);
                self.root = Some(self.blacken(new_root));
                self.maybe_compact_add();
                return;
            }
            let node_to_insert = self.pre_insert(content);
            if piece_start_offset + piece.length > offset && offset != piece_start_offset {
                let snapped_remainder = self.get_correct_starting_boundary(piece, piece_remainder);
                if snapped_remainder == 0 {
                    self.last_change_in_buffer = node_to_insert.end;
                    let new_root =
                        self.insert_at(root_node_deref, piece_start_offset, node_to_insert);
                    self.root = Some(self.blacken(new_root));
                } else {
                    let first_part = self.shrink_piece_to_prefix(piece, snapped_remainder);
                    let new_root =
                        Self::replace_at(root_node_deref, piece_start_offset, first_part);

                    let second_part_info = self.shrink_piece_to_suffix(piece, snapped_remainder);
                    let second_part = Rc::new(Node::new(
                        second_part_info.start,
                        second_part_info.end,
                        second_part_info.line_feed_count,
                        second_part_info.length,
                        piece.buffer_type,
                        Color::Red,
                        Some(self.black_leaf.clone()),
                        Some(self.black_leaf.clone()),
                    ));
                    self.last_change_in_buffer = node_to_insert.end;
                    let insert_pos = piece_start_offset + snapped_remainder;
                    let new_root = self.insert_at(new_root.deref(), insert_pos, node_to_insert);
                    let new_root =
                        self.insert_at(new_root.deref(), insert_pos + content.len(), second_part);
                    self.root = Some(self.blacken(new_root));
                }
            } else {
                self.last_change_in_buffer = node_to_insert.end;
                let new_root = self.insert_at(root_node_deref, offset, node_to_insert);
                self.root = Some(self.blacken(new_root));
            }
            self.maybe_compact_add();
        } else {
            self.push_undo(None);
            self.clear_redo();
            let node_to_insert = self.pre_insert(content);
            self.last_change_in_buffer = node_to_insert.end;
            self.root = Some(self.blacken(node_to_insert));
            self.maybe_compact_add();
        }
    }

    fn set_root_from(&mut self, node: Rc<Node>) {
        if Rc::ptr_eq(&node, &self.black_leaf) || Rc::ptr_eq(&node, &self.double_black_leaf) {
            self.root = None;
        } else {
            self.root = Some(self.blacken(node));
        }
    }

    fn blacken(&self, node: Rc<Node>) -> Rc<Node> {
        if node.color == Color::Black {
            return node;
        }
        Rc::new(Node::new(
            node.start,
            node.end,
            node.line_feed_count,
            node.length,
            node.buffer_type,
            Color::Black,
            node.left.clone(),
            node.right.clone(),
        ))
    }

    fn bubble(&self, y: Rc<Node>) -> Rc<Node> {
        if y.left_color() == Color::DoubleBlack || y.right_color() == Color::DoubleBlack {
            let x = self.redder(y.left.as_ref().unwrap());
            let z = self.redder(y.right.as_ref().unwrap());
            let new_y = Rc::new(Node::new(
                y.start,
                y.end,
                y.line_feed_count,
                y.length,
                y.buffer_type,
                y.color.plus_black(),
                Some(x),
                Some(z),
            ));
            let new_y = Self::rebalance(new_y);
            return new_y;
        }
        Self::rebalance(y)
    }
    fn rebalance(z: Rc<Node>) -> Rc<Node> {
        if z.color == Color::Black || z.color == Color::DoubleBlack {
            let z_original_color = z.color;
            if z.left_color() == Color::Red && z.left_right_color() == Color::Red {
                let x = z.left.as_ref().unwrap().clone();
                let y = x.right.as_ref().unwrap().clone();
                let new_x = Rc::new(Node::new(
                    x.start,
                    x.end,
                    x.line_feed_count,
                    x.length,
                    x.buffer_type,
                    Color::Black,
                    x.left.clone(),
                    y.left.clone(),
                ));
                let new_z = Rc::new(Node::new(
                    z.start,
                    z.end,
                    z.line_feed_count,
                    z.length,
                    z.buffer_type,
                    Color::Black,
                    y.right.clone(),
                    z.right.clone(),
                ));
                let new_y_color = if z_original_color == Color::Black {
                    Color::Red
                } else {
                    Color::Black
                };
                let new_y = Rc::new(Node::new(
                    y.start,
                    y.end,
                    y.line_feed_count,
                    y.length,
                    y.buffer_type,
                    new_y_color,
                    Some(new_x),
                    Some(new_z),
                ));
                return new_y;
            } else if z.left_color() == Color::Red && z.left_left_color() == Color::Red {
                let y = z.left.as_ref().unwrap().clone();
                let x = y.left.as_ref().unwrap().clone();
                let new_x = Rc::new(Node::new(
                    x.start,
                    x.end,
                    x.line_feed_count,
                    x.length,
                    x.buffer_type,
                    Color::Black,
                    x.left.clone(),
                    x.right.clone(),
                ));
                let new_z = Rc::new(Node::new(
                    z.start,
                    z.end,
                    z.line_feed_count,
                    z.length,
                    z.buffer_type,
                    Color::Black,
                    y.right.clone(),
                    z.right.clone(),
                ));
                let new_y_color = if z_original_color == Color::Black {
                    Color::Red
                } else {
                    Color::Black
                };
                let new_y = Rc::new(Node::new(
                    y.start,
                    y.end,
                    y.line_feed_count,
                    y.length,
                    y.buffer_type,
                    new_y_color,
                    Some(new_x),
                    Some(new_z),
                ));
                return new_y;
            } else if z.right_color() == Color::Red && z.right_left_color() == Color::Red {
                let x = z;
                let z = x.right.as_ref().unwrap().clone();
                let y = z.left.as_ref().unwrap().clone();
                let new_x = Rc::new(Node::new(
                    x.start,
                    x.end,
                    x.line_feed_count,
                    x.length,
                    x.buffer_type,
                    Color::Black,
                    x.left.clone(),
                    y.left.clone(),
                ));
                let new_z = Rc::new(Node::new(
                    z.start,
                    z.end,
                    z.line_feed_count,
                    z.length,
                    z.buffer_type,
                    Color::Black,
                    y.right.clone(),
                    z.right.clone(),
                ));
                let new_y_color = if z_original_color == Color::Black {
                    Color::Red
                } else {
                    Color::Black
                };
                let new_y = Rc::new(Node::new(
                    y.start,
                    y.end,
                    y.line_feed_count,
                    y.length,
                    y.buffer_type,
                    new_y_color,
                    Some(new_x),
                    Some(new_z),
                ));
                return new_y;
            } else if z.right_color() == Color::Red && z.right_right_color() == Color::Red {
                let x = z;
                let y = x.right.as_ref().unwrap().clone();
                let z = y.right.as_ref().unwrap().clone();
                let new_x = Rc::new(Node::new(
                    x.start,
                    x.end,
                    x.line_feed_count,
                    x.length,
                    x.buffer_type,
                    Color::Black,
                    x.left.clone(),
                    y.left.clone(),
                ));
                let new_z = Rc::new(Node::new(
                    z.start,
                    z.end,
                    z.line_feed_count,
                    z.length,
                    z.buffer_type,
                    Color::Black,
                    z.left.clone(),
                    z.right.clone(),
                ));
                let new_y_color = if z_original_color == Color::Black {
                    Color::Red
                } else {
                    Color::Black
                };
                let new_y = Rc::new(Node::new(
                    y.start,
                    y.end,
                    y.line_feed_count,
                    y.length,
                    y.buffer_type,
                    new_y_color,
                    Some(new_x),
                    Some(new_z),
                ));
                return new_y;
            }
        }
        if z.color == Color::DoubleBlack
            && z.left_color() == Color::NegativeBlack
            && z.left
                .as_ref()
                .unwrap()
                .has_legitimate_black_internal_children()
        {
            let x = z.left.as_ref().unwrap().clone();
            let w = x.left.as_ref().unwrap().clone();
            let y = x.right.as_ref().unwrap().clone();
            let new_w = Rc::new(Node::new(
                w.start,
                w.end,
                w.line_feed_count,
                w.length,
                w.buffer_type,
                Color::Red,
                w.left.clone(),
                w.right.clone(),
            ));
            let new_x = Rc::new(Node::new(
                x.start,
                x.end,
                x.line_feed_count,
                x.length,
                x.buffer_type,
                Color::Black,
                Some(new_w),
                y.left.clone(),
            ));
            let new_x = Self::rebalance(new_x);
            let new_z = Rc::new(Node::new(
                z.start,
                z.end,
                z.line_feed_count,
                z.length,
                z.buffer_type,
                Color::Black,
                y.right.clone(),
                z.right.clone(),
            ));
            let new_y = Rc::new(Node::new(
                y.start,
                y.end,
                y.line_feed_count,
                y.length,
                y.buffer_type,
                Color::Black,
                Some(new_x),
                Some(new_z),
            ));
            return new_y;
        } else if z.color == Color::DoubleBlack
            && z.right_color() == Color::NegativeBlack
            && z.right
                .as_ref()
                .unwrap()
                .has_legitimate_black_internal_children()
        {
            let x = z;
            let z = x.right.as_ref().unwrap().clone();
            let y = z.left.as_ref().unwrap().clone();
            let w = z.right.as_ref().unwrap().clone();
            let new_w = Rc::new(Node::new(
                w.start,
                w.end,
                w.line_feed_count,
                w.length,
                w.buffer_type,
                Color::Red,
                w.left.clone(),
                w.right.clone(),
            ));
            let new_x = Rc::new(Node::new(
                x.start,
                x.end,
                x.line_feed_count,
                x.length,
                x.buffer_type,
                Color::Black,
                x.left.clone(),
                y.left.clone(),
            ));
            let new_z = Rc::new(Node::new(
                z.start,
                z.end,
                z.line_feed_count,
                z.length,
                z.buffer_type,
                Color::Black,
                y.right.clone(),
                Some(new_w),
            ));
            let new_z = Self::rebalance(new_z);
            let new_y = Rc::new(Node::new(
                y.start,
                y.end,
                y.line_feed_count,
                y.length,
                y.buffer_type,
                Color::Black,
                Some(new_x),
                Some(new_z),
            ));
            return new_y;
        }
        z
    }
    fn redder(&self, node: &Rc<Node>) -> Rc<Node> {
        if Rc::ptr_eq(node, &self.black_leaf) {
            return self.black_leaf.clone();
        }
        if Rc::ptr_eq(node, &self.double_black_leaf) {
            return self.black_leaf.clone();
        }

        Rc::new(Node::new(
            node.start,
            node.end,
            node.line_feed_count,
            node.length,
            node.buffer_type,
            node.color.minus_black(),
            node.left.clone(),
            node.right.clone(),
        ))
    }
}
#[derive(Debug)]
struct Node {
    start: BufferPosition,
    end: BufferPosition,
    length: usize,
    buffer_type: BufferType,
    line_feed_count: usize,
    subtree_line_feed_count: usize,
    left_subtree_line_feed_count: usize,
    color: Color,
    left_subtree_len: usize,
    subtree_len: usize,
    left: Option<Rc<Node>>,
    right: Option<Rc<Node>>,
}
#[derive(Clone, Copy, PartialEq, Debug, Default)]
struct BufferPosition {
    line: usize,
    column: usize,
}

impl Node {
    #[expect(
        clippy::too_many_arguments,
        reason = "internal RB-tree node constructor takes all persisted fields directly"
    )]
    fn new(
        start: BufferPosition,
        end: BufferPosition,
        line_feed_count: usize,
        length: usize,
        buffer_type: BufferType,
        color: Color,
        left: Option<Rc<Node>>,
        right: Option<Rc<Node>>,
    ) -> Self {
        let left_subtree_len = match left.as_ref() {
            Some(l) => l.subtree_len,
            None => 0,
        };
        let right_subtree_len = match right.as_ref() {
            Some(r) => r.subtree_len,
            None => 0,
        };
        let left_subtree_line_feed_count = match left.as_ref() {
            Some(l) => l.subtree_line_feed_count,
            None => 0,
        };
        let right_subtree_line_feed_count = match right.as_ref() {
            Some(r) => r.subtree_line_feed_count,
            None => 0,
        };
        let subtree_len = left_subtree_len + length + right_subtree_len;
        let subtree_line_feed_count =
            left_subtree_line_feed_count + line_feed_count + right_subtree_line_feed_count;
        Self {
            start,
            end,
            length,
            line_feed_count,
            subtree_line_feed_count,
            left_subtree_line_feed_count,
            buffer_type,
            color,
            left,
            right,
            left_subtree_len,
            subtree_len,
        }
    }
    fn new_black_leaf() -> Self {
        Self {
            start: BufferPosition::default(),
            length: 0,
            buffer_type: BufferType::Original,
            color: Color::Black,
            left_subtree_len: 0,
            subtree_len: 0,
            left: None,
            right: None,
            end: BufferPosition::default(),
            line_feed_count: 0,
            subtree_line_feed_count: 0,
            left_subtree_line_feed_count: 0,
        }
    }
    fn new_double_black_leaf() -> Self {
        Self {
            start: BufferPosition::default(),
            length: 0,
            buffer_type: BufferType::Original,
            color: Color::DoubleBlack,
            left_subtree_len: 0,
            subtree_len: 0,
            left: None,
            right: None,
            end: BufferPosition::default(),
            line_feed_count: 0,
            subtree_line_feed_count: 0,
            left_subtree_line_feed_count: 0,
        }
    }

    fn left_color(&self) -> Color {
        match self.left.as_ref() {
            Some(l) => l.color,
            None => Color::Black,
        }
    }
    fn left_right_color(&self) -> Color {
        match self.left.as_ref() {
            Some(l) => match l.right.as_ref() {
                Some(lr) => lr.color,
                None => Color::Black,
            },
            None => Color::Black,
        }
    }
    fn left_left_color(&self) -> Color {
        match self.left.as_ref() {
            Some(l) => match l.left.as_ref() {
                Some(ll) => ll.color,
                None => Color::Black,
            },
            None => Color::Black,
        }
    }
    fn right_color(&self) -> Color {
        match self.right.as_ref() {
            Some(r) => r.color,
            None => Color::Black,
        }
    }

    fn right_left_color(&self) -> Color {
        match self.right.as_ref() {
            Some(r) => match r.left.as_ref() {
                Some(rl) => rl.color,
                None => Color::Black,
            },
            None => Color::Black,
        }
    }
    fn right_right_color(&self) -> Color {
        match self.right.as_ref() {
            Some(r) => match r.right.as_ref() {
                Some(rr) => rr.color,
                None => Color::Black,
            },
            None => Color::Black,
        }
    }
    fn has_legitimate_black_internal_children(&self) -> bool {
        let left = match self.left.as_ref() {
            Some(l) => l.left.is_some() && l.right.is_some() && l.color == Color::Black,
            None => false,
        };
        let right = match self.right.as_ref() {
            Some(r) => r.left.is_some() && r.right.is_some() && r.color == Color::Black,
            None => false,
        };
        left && right
    }
}

struct NodeInfo {
    start: BufferPosition,
    end: BufferPosition,
    line_feed_count: usize,
    length: usize,
    buffer_type: BufferType,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum BufferType {
    Original,
    Add,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Color {
    NegativeBlack,
    Red,
    Black,
    DoubleBlack,
}

impl Color {
    fn minus_black(&self) -> Self {
        match self {
            Color::NegativeBlack => {
                panic!("minusing a negative black should not possible")
            }
            Color::Red => Color::NegativeBlack,
            Color::Black => Color::Red,
            Color::DoubleBlack => Color::Black,
        }
    }
    fn plus_black(&self) -> Self {
        match self {
            Color::NegativeBlack => Color::Red,
            Color::Red => Color::Black,
            Color::Black => Color::DoubleBlack,
            Color::DoubleBlack => {
                panic!("plusing a double black should not possible")
            }
        }
    }
}
const INLINE_PATH_CAP: usize = 32;

struct NodePath<'a> {
    inline: [Option<&'a Node>; INLINE_PATH_CAP],
    inline_len: usize,
    overflow: Vec<&'a Node>,
}

impl<'a> NodePath<'a> {
    #[inline]
    fn new() -> Self {
        Self {
            inline: [None; INLINE_PATH_CAP],
            inline_len: 0,
            overflow: Vec::new(),
        }
    }

    #[cfg(test)]
    fn from_slice(nodes: &[&'a Node]) -> Self {
        let mut p = Self::new();
        for &n in nodes {
            p.push(n);
        }
        p
    }

    #[inline]
    fn push(&mut self, node: &'a Node) {
        if self.inline_len < INLINE_PATH_CAP {
            self.inline[self.inline_len] = Some(node);
            self.inline_len += 1;
        } else {
            self.overflow.push(node);
        }
    }

    #[inline]
    fn pop(&mut self) -> Option<&'a Node> {
        if !self.overflow.is_empty() {
            self.overflow.pop()
        } else if self.inline_len > 0 {
            self.inline_len -= 1;
            self.inline[self.inline_len].take()
        } else {
            None
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.inline_len + self.overflow.len()
    }

    #[inline]
    fn last(&self) -> &'a Node {
        if let Some(&n) = self.overflow.last() {
            n
        } else {
            self.inline[self.inline_len - 1].expect("non-empty path")
        }
    }
}

struct LineDescent<'a> {
    should_continue: bool,
    path: NodePath<'a>,
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let nlen = needle.len();
    if nlen == 0 {
        return Some(0);
    }
    if haystack.len() < nlen {
        return None;
    }
    if let (Ok(h), Ok(n)) = (std::str::from_utf8(haystack), std::str::from_utf8(needle)) {
        return h.find(n);
    }
    let first = needle[0];
    let limit = haystack.len() - nlen;
    let mut i = 0;
    while i <= limit {
        if haystack[i] == first && &haystack[i..i + nlen] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn rfind_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let nlen = needle.len();
    if nlen == 0 {
        return Some(haystack.len());
    }
    if haystack.len() < nlen {
        return None;
    }
    if let (Ok(h), Ok(n)) = (std::str::from_utf8(haystack), std::str::from_utf8(needle)) {
        return h.rfind(n);
    }
    let first = needle[0];
    let mut i = haystack.len() - nlen;
    loop {
        if haystack[i] == first && &haystack[i..i + nlen] == needle {
            return Some(i);
        }
        if i == 0 {
            break;
        }
        i -= 1;
    }
    None
}
fn map_compacted_offset(segments: &[(usize, usize, usize)], offset: usize) -> usize {
    if segments.is_empty() {
        return 0;
    }
    let idx = segments.partition_point(|&(old_start, _, _)| old_start <= offset);
    if idx == 0 {
        return segments[0].2;
    }
    let (old_start, old_end, new_start) = segments[idx - 1];
    new_start + offset.min(old_end).saturating_sub(old_start)
}

fn position_for_offset(line_starts: &[usize], offset: usize) -> BufferPosition {
    let line = line_starts
        .partition_point(|&line_start| line_start <= offset)
        .saturating_sub(1)
        .min(line_starts.len().saturating_sub(1));
    BufferPosition {
        line,
        column: offset.saturating_sub(line_starts[line]),
    }
}

fn rewrite_node_for_compaction(
    node: &Rc<Node>,
    black_leaf: &Rc<Node>,
    double_black_leaf: &Rc<Node>,
    old_line_starts: &[usize],
    segments: &[(usize, usize, usize)],
    new_line_starts: &[usize],
    memo: &mut HashMap<*const Node, Rc<Node>>,
) -> Rc<Node> {
    if Rc::ptr_eq(node, black_leaf) || Rc::ptr_eq(node, double_black_leaf) {
        return node.clone();
    }
    let ptr = Rc::as_ptr(node);
    if let Some(existing) = memo.get(&ptr) {
        return existing.clone();
    }
    let left = node.left.as_ref().map(|left| {
        rewrite_node_for_compaction(
            left,
            black_leaf,
            double_black_leaf,
            old_line_starts,
            segments,
            new_line_starts,
            memo,
        )
    });
    let right = node.right.as_ref().map(|right| {
        rewrite_node_for_compaction(
            right,
            black_leaf,
            double_black_leaf,
            old_line_starts,
            segments,
            new_line_starts,
            memo,
        )
    });
    let (start, end) = if node.buffer_type == BufferType::Add {
        let old_start = old_line_starts[node.start.line] + node.start.column;
        let old_end = old_line_starts[node.end.line] + node.end.column;
        (
            position_for_offset(new_line_starts, map_compacted_offset(segments, old_start)),
            position_for_offset(new_line_starts, map_compacted_offset(segments, old_end)),
        )
    } else {
        (node.start, node.end)
    };
    let rewritten = Rc::new(Node::new(
        start,
        end,
        node.line_feed_count,
        node.length,
        node.buffer_type,
        node.color,
        left,
        right,
    ));
    memo.insert(ptr, rewritten.clone());
    rewritten
}

fn find_line_starts(content: &str, offset: usize, line_starts: &mut Vec<usize>) {
    let mut i = 0;
    while let Some(pos) = content[i..].find('\n') {
        i += pos + 1;
        line_starts.push(i + offset);
    }
}

fn calculate_line_feed_count(
    buffer: &str,
    line_starts: &[usize],
    start: BufferPosition,
    end: BufferPosition,
) -> usize {
    if end.column == 0 {
        return end.line - start.line;
    }
    if end.line == line_starts.len() - 1 {
        return end.line - start.line;
    }
    let end_offset = line_starts[end.line] + end.column;
    let previous_char_offset = end_offset.saturating_sub(1);
    if buffer.as_bytes().get(previous_char_offset) == Some(&b'\n') {
        end.line - start.line + 1
    } else {
        end.line - start.line
    }
}

// ============================================================================
// Test-only structural accessors.
//
// These exist so tests can assert the red-black invariants by inspecting the
// tree, instead of only comparing the document text (which is unaffected by
// colors and black heights, and therefore cannot see a broken tree). They are
// compiled only under `cfg(test)` and add no behavior to the library.
// ============================================================================

/// Per-line structural view used by the `get_lines_text` tests.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineSpan {
    /// number of pieces whose document range overlaps this line
    pub pieces: usize,
    /// the line's pieces include one living in the root's left subtree
    pub touches_left: bool,
    /// the line's pieces include the root node's own piece
    pub touches_node: bool,
    /// the line's pieces include one living in the root's right subtree
    pub touches_right: bool,
}

#[cfg(test)]
impl LineSpan {
    /// True when a single line is stitched together from the root's left
    /// subtree, the root node itself, and the root's right subtree.
    pub fn spans_all_regions(&self) -> bool {
        self.touches_left && self.touches_node && self.touches_right
    }
}

#[cfg(test)]
impl PieceTree {
    /// Describes, for every logical line in the document, how many pieces it is
    /// made of and which of the root's three regions those pieces live in.
    ///
    /// The region of a piece is relative to the current root: the root's left
    /// subtree, the root node's own piece, or the root's right subtree. This is
    /// exactly the left/node/right split `get_lines_text` has to stitch back
    /// together, so tests can assert a line genuinely exercises all three.
    pub fn line_spans(&self) -> Vec<LineSpan> {
        let mut text = String::new();
        self.get_text(&mut text);

        let mut line_ranges: Vec<(usize, usize)> = Vec::new();
        if text.is_empty() {
            line_ranges.push((0, 0));
        } else {
            let mut start = 0usize;
            for (i, b) in text.bytes().enumerate() {
                if b == b'\n' {
                    line_ranges.push((start, i + 1));
                    start = i + 1;
                }
            }
            if start < text.len() {
                line_ranges.push((start, text.len()));
            } else if text.ends_with('\n') {
                line_ranges.push((start, start));
            }
        }

        let mut spans = Vec::with_capacity(line_ranges.len());
        for &(line_start, line_end) in &line_ranges {
            let mut span = LineSpan {
                pieces: 0,
                touches_left: false,
                touches_node: false,
                touches_right: false,
            };
            let mut running = 0usize;
            if let Some(root) = self.root.as_ref() {
                self.region_walk(root, 2, true, &mut running, line_start, line_end, &mut span);
            }
            spans.push(span);
        }
        spans
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal piece-tree test helper passes walk state explicitly"
    )]
    fn region_walk(
        &self,
        node: &Rc<Node>,
        region: u8,
        is_root: bool,
        running: &mut usize,
        line_start: usize,
        line_end: usize,
        span: &mut LineSpan,
    ) {
        if Rc::ptr_eq(node, &self.black_leaf) {
            return;
        }
        let left_region = if is_root { 1 } else { region };
        self.region_walk(
            node.left.as_ref().unwrap(),
            left_region,
            false,
            running,
            line_start,
            line_end,
            span,
        );

        let start = *running;
        let end = start + node.length;
        *running = end;
        if node.length > 0 && start < line_end && end > line_start {
            span.pieces += 1;
            match region {
                1 => span.touches_left = true,
                2 => span.touches_node = true,
                _ => span.touches_right = true,
            }
        }

        let right_region = if is_root { 3 } else { region };
        self.region_walk(
            node.right.as_ref().unwrap(),
            right_region,
            false,
            running,
            line_start,
            line_end,
            span,
        );
    }

    /// Verifies the red-black invariants and returns a description of every
    /// violation found (empty when the tree is valid). This catches structural
    /// corruption that document-text comparison cannot: a red child of a red
    /// node, unequal black heights, or a transient `DoubleBlack` /
    /// `NegativeBlack` marker left behind after an edit.
    pub fn check_invariants(&self) -> Vec<String> {
        let mut violations = Vec::new();
        if let Some(root) = self.root.as_ref() {
            if Rc::ptr_eq(root, &self.black_leaf) || Rc::ptr_eq(root, &self.double_black_leaf) {
                violations.push("root points to sentinel leaf instead of None".to_string());
                return violations;
            }
            if root.color != Color::Black {
                violations.push(format!("root is {:?}, expected Black", root.color));
            }
            Self::check_node_invariants(root, self, &mut violations);
        }
        violations
    }

    /// Returns (black height, subtree byte length, subtree line-feed count)
    /// for the subtree rooted at `node`, recording any invariant violations.
    fn check_node_invariants(
        node: &Node,
        tree: &PieceTree,
        violations: &mut Vec<String>,
    ) -> (usize, usize, usize) {
        // A sentinel leaf must be pointer-equal to the plain black leaf.
        if std::ptr::eq(node, tree.black_leaf.as_ref()) {
            if node.color != Color::Black {
                violations.push(format!("leaf has color {:?}, expected Black", node.color));
            }
            return (1, 0, 0);
        }
        if std::ptr::eq(node, tree.double_black_leaf.as_ref()) {
            violations.push("internal node points to double-black leaf".to_string());
            return (1, 0, 0);
        }
        if node.length == 0 {
            violations.push("internal node has zero length (zombie/fake sentinel)".to_string());
        }

        // Transient deletion markers must never survive an edit.
        if node.color == Color::DoubleBlack || node.color == Color::NegativeBlack {
            violations.push(format!(
                "internal node has transient color {:?}",
                node.color
            ));
        }

        let (buffer, line_starts) = match node.buffer_type {
            BufferType::Original => (&tree.original, &tree.original_line_starts),
            BufferType::Add => (&tree.add, &tree.add_line_starts),
        };
        if node.start.line >= line_starts.len() || node.end.line >= line_starts.len() {
            violations.push("node buffer position line out of range".to_string());
        } else {
            let start_offset = line_starts[node.start.line] + node.start.column;
            let end_offset = line_starts[node.end.line] + node.end.column;
            if start_offset > end_offset || end_offset > buffer.len() {
                violations.push("node buffer position out of range".to_string());
            } else if !buffer.is_char_boundary(start_offset) || !buffer.is_char_boundary(end_offset)
            {
                violations.push("node buffer position not on char boundary".to_string());
            } else if end_offset.saturating_sub(start_offset) != node.length {
                violations.push(format!(
                    "node length {} does not match buffer span {}",
                    node.length,
                    end_offset.saturating_sub(start_offset)
                ));
            }
        }

        let Some(left) = node.left.as_ref() else {
            violations.push("internal node has no left child".to_string());
            return (1, node.length, node.line_feed_count);
        };
        let Some(right) = node.right.as_ref() else {
            violations.push("internal node has no right child".to_string());
            return (1, node.length, node.line_feed_count);
        };

        // A red node may not have a red child.
        if node.color == Color::Red {
            if left.color == Color::Red {
                violations.push("red node has a red left child".to_string());
            }
            if right.color == Color::Red {
                violations.push("red node has a red right child".to_string());
            }
        }

        let (left_black_height, left_len, left_lf) =
            Self::check_node_invariants(left, tree, violations);
        let (right_black_height, right_len, right_lf) =
            Self::check_node_invariants(right, tree, violations);
        if left_black_height != right_black_height {
            violations.push(format!(
                "black height mismatch: left {} vs right {}",
                left_black_height, right_black_height
            ));
        }
        let expected_len = left_len + node.length + right_len;
        if node.subtree_len != expected_len {
            violations.push(format!(
                "subtree_len {} does not match children total {}",
                node.subtree_len, expected_len
            ));
        }
        let expected_lf = left_lf + node.line_feed_count + right_lf;
        if node.subtree_line_feed_count != expected_lf {
            violations.push(format!(
                "subtree_line_feed_count {} does not match children total {}",
                node.subtree_line_feed_count, expected_lf
            ));
        }

        (
            left_black_height + if node.color == Color::Black { 1 } else { 0 },
            expected_len,
            expected_lf,
        )
    }
}

impl TextSource for PieceTree {
    fn len(&self) -> usize {
        PieceTree::len(self)
    }

    fn line_count(&self) -> usize {
        self.get_line_feed_count() + 1
    }

    fn line_start(&self, line: usize) -> usize {
        self.get_start_offset_of_a_line(line)
    }

    fn line_end(&self, line: usize) -> usize {
        if let Some(next) = line.checked_add(1)
            && next < self.line_count()
        {
            self.get_start_offset_of_a_line(next)
        } else {
            self.len()
        }
    }

    fn line_content_end(&self, line: usize) -> usize {
        let start = self.line_start(line);
        let mut end = self.line_end(line);
        if end > start {
            let tail = self.get_bytes_ending_at(end);
            if let Some(&last) = tail.last() {
                if last == b'\n' {
                    end -= 1;
                    if end > start {
                        let prev = if tail.len() >= 2 {
                            tail.get(tail.len() - 2).copied()
                        } else {
                            self.get_bytes_ending_at(end).last().copied()
                        };
                        if prev == Some(b'\r') {
                            end -= 1;
                        }
                    }
                } else if last == b'\r' {
                    end -= 1;
                }
            }
        }
        end
    }

    fn copy_range(&self, start: usize, end: usize, out: &mut String) {
        let start = self.floor_char_boundary(start);
        let end = self.floor_char_boundary(end);
        if start < end {
            self.get_sub_text(out, start, end - start);
        }
    }

    fn chunk_at(&self, offset: usize) -> &[u8] {
        self.get_bytes_starting_at(offset)
    }

    fn chunk_ending_at(&self, end_offset: usize) -> &[u8] {
        self.get_bytes_ending_at(end_offset)
    }

    fn line_and_offset_at(&self, byte_offset: usize) -> (usize, usize) {
        self.get_line_and_offset_at(byte_offset)
    }

    fn find_wrapped(
        &self,
        query: &str,
        cursor_offset: usize,
        direction: SearchDirection,
    ) -> Option<usize> {
        PieceTree::find_wrapped(self, query, cursor_offset, direction)
    }

    fn copy_lines(&self, start_line: usize, line_count: usize, out: &mut String) {
        self.get_lines_text(start_line, line_count, out);
    }
}

// ============================================================================
// Tests for node identity.
//
// The tree shares immutable nodes and rebuilds them constantly (e.g. `blacken`
// always allocates a fresh node), so two *distinct* nodes can compare equal
// field-by-field. Successor traversal and deletion must therefore identify
// nodes by pointer, not by structural equality. These tests build trees whose
// children are structurally identical but distinct to pin that down.
// ============================================================================

#[cfg(test)]
mod pointer_identity_tests;
#[cfg(test)]
mod tests;
