//! Minimal-diff canonicalization for noisy multi-edit LSP `WorkspaceEdit` batches.
//!
//! Language servers such as `rust-analyzer` implement assists like "Remove all
//! unused imports" by diffing the entire modified `SourceFile` AST against the
//! original text. That often emits cascading edits that re-insert and delete
//! the entire unchanged tail of the file. Re-diffing the combined pre/post span
//! into minimal hunks keeps cursor tracking, diagnostics, jump-list marks,
//! syntax reparsing, and `didChange` deltas localized to the lines that
//! actually changed.

use crate::piece_tree::PieceTree;

use super::edits::NormalizedEdit;

/// Upper bound on the byte span we materialize for edit minimization so
/// pathological multi-megabyte edits fall back to applying the raw batch.
const MAX_DIFF_SPAN_BYTES: usize = 2 * 1024 * 1024;

/// Maximum Myers edit distance (in lines) before falling back to a single
/// line-trimmed replacement hunk.
const MAX_MYERS_D: usize = 512;

/// Canonicalizes a validated, non-overlapping, descending-sorted batch of edits
/// against `tree` into minimal hunks when doing so reduces total byte churn.
///
/// The returned edits remain non-overlapping, non-noop, and sorted descending
/// by `(start, end, orig_idx)`, and applying them produces byte-for-byte
/// identical text to applying `edits`.
#[must_use]
pub(super) fn minimize_normalized_edits(
    tree: &PieceTree,
    edits: Vec<NormalizedEdit>,
) -> Vec<NormalizedEdit> {
    if edits.is_empty() {
        return edits;
    }
    if edits.len() == 1 && (edits[0].start == edits[0].end || edits[0].new_text.is_empty()) {
        return edits;
    }

    let touches_line_boundary = edits.iter().any(|edit| {
        if edit.new_text.contains('\n') {
            return true;
        }
        if edit.end > edit.start {
            let start_line = tree.get_line_and_offset_at(edit.start).0;
            let end_line = tree.get_line_and_offset_at(edit.end).0;
            if start_line != end_line {
                return true;
            }
        }
        false
    });
    let has_adjacent_edits = edits.windows(2).any(|pair| pair[1].end == pair[0].start);

    if !touches_line_boundary && !has_adjacent_edits {
        return trim_isolated_edits(tree, edits);
    }

    let min_start = edits.iter().map(|e| e.start).min().unwrap_or(0);
    let max_old_end = edits.iter().map(|e| e.end).max().unwrap_or(0);

    let (start_line, _) = tree.get_line_and_offset_at(min_start);
    let span_start = tree.get_start_offset_of_a_line(start_line);

    let (end_line, end_line_start) = tree.get_line_and_offset_at(max_old_end);
    let span_end = if max_old_end == end_line_start {
        max_old_end
    } else if end_line < tree.get_line_feed_count() {
        tree.get_start_offset_of_a_line(end_line + 1)
    } else {
        tree.get_tree_len()
    };

    let old_span_len = span_end.saturating_sub(span_start);
    if old_span_len > MAX_DIFF_SPAN_BYTES {
        return edits;
    }

    let mut old_span = String::with_capacity(old_span_len);
    if old_span_len > 0 {
        tree.get_sub_text(&mut old_span, span_start, old_span_len);
    }

    let new_span = apply_edits_to_span(&old_span, span_start, &edits);
    if old_span == new_span {
        return Vec::new();
    }

    let candidates = diff_spans_to_edits(span_start, &old_span, &new_span);
    let orig_churn = total_churn(&edits);
    let cand_churn = total_churn(&candidates);
    if cand_churn < orig_churn || (cand_churn == orig_churn && candidates.len() < edits.len()) {
        candidates
    } else {
        edits
    }
}

fn total_churn(edits: &[NormalizedEdit]) -> usize {
    edits
        .iter()
        .map(|e| {
            e.end
                .saturating_sub(e.start)
                .saturating_add(e.new_text.len())
        })
        .fold(0usize, usize::saturating_add)
}

fn trim_isolated_edits(tree: &PieceTree, edits: Vec<NormalizedEdit>) -> Vec<NormalizedEdit> {
    let mut old_buf = String::new();
    let mut out = Vec::with_capacity(edits.len());
    for mut edit in edits {
        if edit.end > edit.start && !edit.new_text.is_empty() {
            old_buf.clear();
            tree.get_sub_text(&mut old_buf, edit.start, edit.end - edit.start);
            let (prefix, suffix) = common_prefix_suffix_bytes(&old_buf, &edit.new_text);
            if prefix > 0 || suffix > 0 {
                let new_end_in_text = edit.new_text.len() - suffix;
                edit.start += prefix;
                edit.end -= suffix;
                edit.new_text = edit.new_text[prefix..new_end_in_text].to_string();
            }
        }
        if edit.start != edit.end || !edit.new_text.is_empty() {
            out.push(edit);
        }
    }
    out
}

fn apply_edits_to_span(old_span: &str, span_start: usize, edits: &[NormalizedEdit]) -> String {
    let total_inserted: usize = edits.iter().map(|e| e.new_text.len()).sum();
    let total_removed: usize = edits.iter().map(|e| e.end.saturating_sub(e.start)).sum();
    let approx_len = old_span
        .len()
        .saturating_add(total_inserted)
        .saturating_sub(total_removed);
    let mut new_span = String::with_capacity(approx_len);
    let mut pos = span_start;
    for edit in edits.iter().rev() {
        let rel_pos = pos - span_start;
        let rel_start = edit.start - span_start;
        new_span.push_str(&old_span[rel_pos..rel_start]);
        new_span.push_str(&edit.new_text);
        pos = edit.end;
    }
    new_span.push_str(&old_span[pos - span_start..]);
    new_span
}

/// Returns `(prefix_bytes, suffix_bytes)` of matching UTF-8 char-boundary-aligned
/// prefix and non-overlapping suffix between `old` and `new`.
fn common_prefix_suffix_bytes(old: &str, new: &str) -> (usize, usize) {
    let raw_prefix = old
        .as_bytes()
        .iter()
        .zip(new.as_bytes())
        .take_while(|(a, b)| a == b)
        .count();
    let prefix = old.floor_char_boundary(raw_prefix);

    let old_rem = &old[prefix..];
    let new_rem = &new[prefix..];
    let raw_suffix = old_rem
        .as_bytes()
        .iter()
        .rev()
        .zip(new_rem.as_bytes().iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let suffix_start_in_old = old_rem.ceil_char_boundary(old_rem.len() - raw_suffix);
    let suffix = old_rem.len() - suffix_start_in_old;
    (prefix, suffix)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LineHunk {
    old_start: usize,
    old_end: usize,
    new_start: usize,
    new_end: usize,
}

fn diff_spans_to_edits(span_start: usize, old_span: &str, new_span: &str) -> Vec<NormalizedEdit> {
    let old_lines: Vec<&str> = old_span.split_inclusive('\n').collect();
    let new_lines: Vec<&str> = new_span.split_inclusive('\n').collect();

    let prefix_lines = old_lines
        .iter()
        .zip(&new_lines)
        .take_while(|(a, b)| a == b)
        .count();
    let max_suffix = old_lines
        .len()
        .saturating_sub(prefix_lines)
        .min(new_lines.len().saturating_sub(prefix_lines));
    let suffix_lines = old_lines
        .iter()
        .rev()
        .zip(new_lines.iter().rev())
        .take(max_suffix)
        .take_while(|(a, b)| a == b)
        .count();

    let prefix_bytes: usize = old_lines[..prefix_lines].iter().map(|s| s.len()).sum();
    let old_mid = &old_lines[prefix_lines..old_lines.len() - suffix_lines];
    let new_mid = &new_lines[prefix_lines..new_lines.len() - suffix_lines];

    let hunks = if old_mid.is_empty() && new_mid.is_empty() {
        return Vec::new();
    } else if old_mid.is_empty() || new_mid.is_empty() {
        vec![LineHunk {
            old_start: 0,
            old_end: old_mid.len(),
            new_start: 0,
            new_end: new_mid.len(),
        }]
    } else {
        myers_line_hunks(old_mid, new_mid, MAX_MYERS_D).unwrap_or_else(|| {
            vec![LineHunk {
                old_start: 0,
                old_end: old_mid.len(),
                new_start: 0,
                new_end: new_mid.len(),
            }]
        })
    };

    let mut old_line_offsets = Vec::with_capacity(old_mid.len() + 1);
    let mut acc = prefix_bytes;
    old_line_offsets.push(acc);
    for line in old_mid {
        acc += line.len();
        old_line_offsets.push(acc);
    }

    let mut result = Vec::with_capacity(hunks.len());
    for (orig_idx, hunk) in hunks.into_iter().enumerate() {
        let rel_start = old_line_offsets[hunk.old_start];
        let rel_end = old_line_offsets[hunk.old_end];
        let new_len: usize = new_mid[hunk.new_start..hunk.new_end]
            .iter()
            .map(|s| s.len())
            .sum();
        let mut new_text = String::with_capacity(new_len);
        for line in &new_mid[hunk.new_start..hunk.new_end] {
            new_text.push_str(line);
        }

        let mut start = span_start + rel_start;
        let mut end = span_start + rel_end;
        // Keep pure line deletions/insertions aligned on exact line boundaries;
        // trim intra-line common prefix/suffix when both sides are non-empty.
        if end > start && !new_text.is_empty() {
            let old_hunk = &old_span[rel_start..rel_end];
            let (p, s) = common_prefix_suffix_bytes(old_hunk, &new_text);
            if p > 0 || s > 0 {
                let new_text_end = new_text.len() - s;
                start += p;
                end -= s;
                new_text = new_text[p..new_text_end].to_string();
            }
        }
        if start != end || !new_text.is_empty() {
            result.push(NormalizedEdit {
                start,
                end,
                new_text,
                orig_idx,
            });
        }
    }

    // Return in descending order to match `apply_byte_edits`'s invariant.
    result.reverse();
    result
}

/// Computes minimal coalesced line hunks using Myers' O((N + M) * D) shortest
/// edit script, returning `None` if the distance exceeds `max_d`.
fn myers_line_hunks(old: &[&str], new: &[&str], max_d: usize) -> Option<Vec<LineHunk>> {
    let n = old.len();
    let m = new.len();
    let limit = max_d.min(n.saturating_add(m));
    let offset = limit;
    let mut v = vec![0usize; 2 * limit + 1];
    let mut trace: Vec<Vec<usize>> = Vec::new();
    let mut found_d = None;

    'outer: for d in 0..=limit {
        let mut snapshot = Vec::with_capacity(2 * d + 1);
        snapshot.extend_from_slice(&v[offset - d..=offset + d]);
        trace.push(snapshot);

        for step in 0..=d {
            let k_idx = offset - d + 2 * step;
            let k_is_neg_d = step == 0;
            let k_is_pos_d = step == d;
            let mut x = if d == 0 {
                0
            } else if k_is_neg_d || (!k_is_pos_d && v[k_idx - 1] < v[k_idx + 1]) {
                v[k_idx + 1]
            } else {
                v[k_idx - 1] + 1
            };
            let mut y = (x + offset).saturating_sub(k_idx);
            while x < n && y < m && old[x] == new[y] {
                x += 1;
                y += 1;
            }
            v[k_idx] = x;
            if x >= n && y >= m {
                found_d = Some(d);
                break 'outer;
            }
        }
    }

    let d_final = found_d?;
    let mut steps: Vec<LineHunk> = Vec::with_capacity(d_final);
    let mut x = n;
    let mut y = m;

    for d in (1..=d_final).rev() {
        let prev_v = &trace[d];
        let d_isize = isize::try_from(d).ok()?;
        let k = isize::try_from(x).ok()? - isize::try_from(y).ok()?;
        let k_pos = usize::try_from(k + d_isize).ok()?;
        let prev_k = if k == -d_isize || (k != d_isize && prev_v[k_pos - 1] < prev_v[k_pos + 1]) {
            k + 1
        } else {
            k - 1
        };
        let prev_k_pos = usize::try_from(prev_k + d_isize).ok()?;
        let prev_x = prev_v[prev_k_pos];
        let prev_y = usize::try_from(isize::try_from(prev_x).ok()? - prev_k).ok()?;

        while x > prev_x && y > prev_y {
            x -= 1;
            y -= 1;
        }
        steps.push(LineHunk {
            old_start: prev_x,
            old_end: x,
            new_start: prev_y,
            new_end: y,
        });
        x = prev_x;
        y = prev_y;
    }

    steps.reverse();
    let mut hunks: Vec<LineHunk> = Vec::new();
    for step in steps {
        if let Some(last) = hunks.last_mut()
            && last.old_end == step.old_start
            && last.new_end == step.new_start
        {
            last.old_end = step.old_end;
            last.new_end = step.new_end;
        } else {
            hunks.push(step);
        }
    }
    Some(hunks)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply_normalized(text: &str, edits: &[NormalizedEdit]) -> String {
        let mut tree = PieceTree::new(text);
        for edit in edits {
            if edit.end > edit.start {
                tree.delete(edit.start, edit.end - edit.start);
            }
            if !edit.new_text.is_empty() {
                tree.insert(&edit.new_text, edit.start);
            }
        }
        let mut out = String::new();
        tree.get_text(&mut out);
        out
    }

    fn sort_desc(mut edits: Vec<NormalizedEdit>) -> Vec<NormalizedEdit> {
        edits.sort_by(|a, b| {
            b.start
                .cmp(&a.start)
                .then_with(|| b.end.cmp(&a.end))
                .then_with(|| b.orig_idx.cmp(&a.orig_idx))
        });
        edits
    }

    #[test]
    fn collapses_rust_analyzer_tail_rewrite_into_single_line_deletion() {
        let initial = "use std::collections::HashMap;\nuse std::io::Write;\nuse std::fmt::Display;\n\nfn main() {\n    let _x = 1;\n}\n";
        let tree = PieceTree::new(initial);
        let line1_start = initial.find("use std::io::Write;").unwrap();
        let line2_start = initial.find("use std::fmt::Display;").unwrap();
        let body_tail = "\n\nfn main() {\n    let _x = 1;\n}";

        let raw = sort_desc(vec![
            NormalizedEdit {
                start: line1_start + 9,
                end: line1_start + 11,
                new_text: "fmt".to_string(),
                orig_idx: 0,
            },
            NormalizedEdit {
                start: line1_start + 13,
                end: line1_start + 18,
                new_text: "Display".to_string(),
                orig_idx: 1,
            },
            NormalizedEdit {
                start: line1_start + 19,
                end: line1_start + 19,
                new_text: body_tail.to_string(),
                orig_idx: 2,
            },
            NormalizedEdit {
                start: line2_start,
                end: initial.len(),
                new_text: String::new(),
                orig_idx: 3,
            },
        ]);

        let expected_text = apply_normalized(initial, &raw);
        let minimized = minimize_normalized_edits(&tree, raw);
        assert_eq!(apply_normalized(initial, &minimized), expected_text);
        assert_eq!(minimized.len(), 1);
        assert_eq!(minimized[0].start, line1_start);
        assert_eq!(minimized[0].end, line2_start);
        assert!(minimized[0].new_text.is_empty());
    }

    #[test]
    fn splits_whole_file_rewrite_removing_two_distant_imports_into_two_deletions() {
        let mut lines = vec!["use std::collections::HashMap;".to_string()];
        for i in 0..30 {
            lines.push(format!("fn f_{i}() -> usize {{ {i} }}"));
        }
        lines.push("mod tests {".to_string());
        lines.push("    use std::fmt::Display;".to_string());
        lines.push("    fn t() {}".to_string());
        lines.push("}".to_string());
        let initial = lines.join("\n") + "\n";

        let mut target_lines = lines.clone();
        target_lines.remove(32);
        target_lines.remove(0);
        let target = target_lines.join("\n") + "\n";

        let tree = PieceTree::new(&initial);
        let raw = vec![NormalizedEdit {
            start: 0,
            end: initial.len(),
            new_text: target.clone(),
            orig_idx: 0,
        }];

        let minimized = minimize_normalized_edits(&tree, raw);
        assert_eq!(apply_normalized(&initial, &minimized), target);
        assert_eq!(minimized.len(), 2);
        // Descending order: second deletion first, first deletion second.
        let import2_start = initial.find("    use std::fmt::Display;\n").unwrap();
        let import2_end = import2_start + "    use std::fmt::Display;\n".len();
        assert_eq!(minimized[0].start, import2_start);
        assert_eq!(minimized[0].end, import2_end);
        assert!(minimized[0].new_text.is_empty());

        assert_eq!(minimized[1].start, 0);
        assert_eq!(minimized[1].end, "use std::collections::HashMap;\n".len());
        assert!(minimized[1].new_text.is_empty());
    }

    #[test]
    fn cancels_self_negating_multi_edit_to_empty() {
        let initial = "alpha\nbeta\ngamma\n";
        let tree = PieceTree::new(initial);
        let raw = sort_desc(vec![
            NormalizedEdit {
                start: 0,
                end: 6,
                new_text: "alpha\nbeta\n".to_string(),
                orig_idx: 0,
            },
            NormalizedEdit {
                start: 6,
                end: 11,
                new_text: String::new(),
                orig_idx: 1,
            },
        ]);
        let minimized = minimize_normalized_edits(&tree, raw);
        assert!(minimized.is_empty());
    }

    #[test]
    fn trims_utf8_boundaries_safely_without_splitting_codepoints() {
        for (old, new) in [
            ("aé\n", "aè\n"),
            ("🦀\n", "🦊\n"),
            ("𝐀\n", "𝄀\n"),
            ("prefix 🦀 suffix", "prefix 🦊 suffix"),
            ("line1\r\nline2\r\nline3\r\n", "line1\r\nline3\r\n"),
        ] {
            let tree = PieceTree::new(old);
            let raw = vec![NormalizedEdit {
                start: 0,
                end: old.len(),
                new_text: new.to_string(),
                orig_idx: 0,
            }];
            let minimized = minimize_normalized_edits(&tree, raw);
            assert_eq!(
                apply_normalized(old, &minimized),
                new,
                "roundtrip failed for {old:?} -> {new:?}"
            );
            for edit in &minimized {
                assert!(old.is_char_boundary(edit.start));
                assert!(old.is_char_boundary(edit.end));
            }
        }
    }

    #[test]
    fn preserves_already_minimal_disjoint_intraline_edits() {
        let initial = "use std::{collections::HashMap, io::Write};\n";
        let tree = PieceTree::new(initial);
        let raw = sort_desc(vec![
            NormalizedEdit {
                start: 9,
                end: 10,
                new_text: String::new(),
                orig_idx: 0,
            },
            NormalizedEdit {
                start: 10,
                end: 32,
                new_text: String::new(),
                orig_idx: 1,
            },
            NormalizedEdit {
                start: 41,
                end: 42,
                new_text: String::new(),
                orig_idx: 2,
            },
        ]);
        let expected_text = apply_normalized(initial, &raw);
        let minimized = minimize_normalized_edits(&tree, raw.clone());
        assert_eq!(apply_normalized(initial, &minimized), expected_text);
        assert!(total_churn(&minimized) <= total_churn(&raw));
    }
}
