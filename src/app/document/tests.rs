use super::*;
use crate::view::LineType;

fn make_doc(path: &str, content: &str) -> EditorDocument {
    EditorDocument::new(
        Buffer::editable(path, content),
        content,
        40,
        10,
        false,
        path.to_string(),
    )
}

fn doc_text(doc: &EditorDocument) -> String {
    let mut s = String::new();
    doc.tree().get_text(&mut s);
    s
}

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

#[test]
fn insert_delete_undo_redo_maintain_lockstep_and_deltas() {
    let mut doc = make_doc("main.rs", "fn main() {}\n");
    assert!(!doc.is_dirty());
    assert_eq!(doc.undo_len(), 0);
    assert_eq!(doc.redo_len(), 0);

    // Closed document emits no LSP delta, but still reports line edits.
    assert_eq!(doc.insert(0, "// hi\n").unwrap().lsp_delta, None);
    assert!(doc.is_dirty());
    assert_eq!(doc.undo_len(), 1);
    assert_eq!(doc.redo_len(), 0);
    assert_eq!(doc_text(&doc), "// hi\nfn main() {}\n");
    assert_eq!(doc.viewport.cursor_index(), 6);

    // No-op insert/delete do not push undo entries.
    assert_eq!(doc.insert(0, ""), None);
    assert_eq!(doc.delete(0, 0), None);
    assert_eq!(doc.delete(999, 5), None);
    assert_eq!(doc.undo_len(), 1);

    // Open document emits Incremental/Full deltas with UTF-16 positions.
    doc.lsp.mark_opened();
    assert_eq!(
        doc.insert(3, "🦀 ").unwrap().lsp_delta,
        Some(DocumentEditDelta::Incremental {
            start: LspPosition::new(0, 3),
            end: LspPosition::new(0, 3),
            text: "🦀 ".to_string(),
        })
    );
    assert_eq!(doc_text(&doc), "// 🦀 hi\nfn main() {}\n");
    assert_eq!(doc.undo_len(), 2);

    // Deleting after surrogate pair computes UTF-16 end accurately.
    let hi_offset = doc_text(&doc).find("hi").unwrap();
    assert_eq!(
        doc.delete(hi_offset, 2).unwrap().lsp_delta,
        Some(DocumentEditDelta::Incremental {
            start: LspPosition::new(0, 6),
            end: LspPosition::new(0, 8),
            text: String::new(),
        })
    );
    assert_eq!(doc_text(&doc), "// 🦀 \nfn main() {}\n");
    assert_eq!(doc.undo_len(), 3);

    // Undo restores the deleted text via an incremental delta and pushes onto redo stack.
    assert_eq!(
        doc.undo().unwrap().lsp_delta,
        Some(DocumentEditDelta::Incremental {
            start: LspPosition::new(0, 6),
            end: LspPosition::new(0, 6),
            text: "hi".to_string(),
        })
    );
    assert_eq!(doc_text(&doc), "// 🦀 hi\nfn main() {}\n");
    assert_eq!(doc.undo_len(), 2);
    assert_eq!(doc.redo_len(), 1);

    // Redo replays the delete via an incremental delta.
    assert_eq!(
        doc.redo().unwrap().lsp_delta,
        Some(DocumentEditDelta::Incremental {
            start: LspPosition::new(0, 6),
            end: LspPosition::new(0, 8),
            text: String::new(),
        })
    );
    assert_eq!(doc_text(&doc), "// 🦀 \nfn main() {}\n");
    assert_eq!(doc.undo_len(), 3);
    assert_eq!(doc.redo_len(), 0);

    // New edit clears redo stack.
    assert_eq!(
        doc.undo().unwrap().lsp_delta,
        Some(DocumentEditDelta::Incremental {
            start: LspPosition::new(0, 6),
            end: LspPosition::new(0, 6),
            text: "hi".to_string(),
        })
    );
    assert_eq!(doc.redo_len(), 1);
    doc.lsp.mark_closed();
    assert_eq!(doc.insert(0, "/*ok*/").unwrap().lsp_delta, None);
    assert_eq!(doc.redo_len(), 0);

    // Undoing with LSP closed emits no LSP delta; undoing past empty stack returns None cleanly; undo keeps document dirty.
    doc.mark_clean();
    assert!(!doc.is_dirty());
    assert_eq!(doc.undo().unwrap().lsp_delta, None);
    assert!(doc.is_dirty());
    while doc.undo_len() > 0 {
        doc.undo();
    }
    assert_eq!(doc.undo(), None);
    assert_eq!(doc_text(&doc), "fn main() {}\n");
    assert!(doc.is_dirty());
}

#[test]
fn apply_byte_edits_handles_overlap_noop_and_cursor_modes() {
    let mut doc = make_doc("edit.rs", "alpha beta gamma\n");
    doc.mode = Mode::Insert;
    doc.viewport.set_cursor_index(10); // right after "beta"

    // Empty and identical edits are NoOp.
    assert_eq!(
        doc.apply_byte_edits(vec![], CursorPlacement::TrackByteOffset)
            .outcome(),
        ApplyEditsOutcome::NoOp
    );
    assert_eq!(
        doc.apply_byte_edits(
            vec![ByteEdit {
                start: 0,
                end: 5,
                new_text: "alpha".to_string(),
            }],
            CursorPlacement::TrackByteOffset,
        )
        .outcome(),
        ApplyEditsOutcome::NoOp
    );
    assert_eq!(doc.undo_len(), 0);

    // Overlapping edits are rejected without mutating text or undo history.
    assert_eq!(
        doc.apply_byte_edits(
            vec![
                ByteEdit {
                    start: 0,
                    end: 5,
                    new_text: "AAA".to_string(),
                },
                ByteEdit {
                    start: 3,
                    end: 8,
                    new_text: "BBB".to_string(),
                },
            ],
            CursorPlacement::TrackByteOffset,
        )
        .outcome(),
        ApplyEditsOutcome::OverlappingRejected
    );
    assert_eq!(doc_text(&doc), "alpha beta gamma\n");
    assert_eq!(doc.undo_len(), 0);

    // Same-position inserts preserve original input order and track cursor.
    assert_eq!(
        doc.apply_byte_edits(
            vec![
                ByteEdit {
                    start: 10,
                    end: 10,
                    new_text: "1".to_string(),
                },
                ByteEdit {
                    start: 10,
                    end: 10,
                    new_text: "2".to_string(),
                },
            ],
            CursorPlacement::TrackByteOffset,
        )
        .outcome(),
        ApplyEditsOutcome::Applied
    );
    assert_eq!(doc_text(&doc), "alpha beta12 gamma\n");
    assert_eq!(doc.viewport.cursor_index(), 12);
    assert_eq!(doc.undo_len(), 1);

    // PreserveLineCol keeps line/column after earlier edit shifts byte offset.
    doc.viewport.set_cursor_index(2);
    let (vp, tree) = doc.viewport_and_tree_mut();
    vp.compute_position_from_index_due_to_insertion(tree);
    assert_eq!(doc.viewport.line_column(), 2);
    assert_eq!(
        doc.apply_byte_edits(
            vec![ByteEdit {
                start: 0,
                end: 5,
                new_text: "ALPHABET".to_string(),
            }],
            CursorPlacement::PreserveLineCol,
        )
        .outcome(),
        ApplyEditsOutcome::Applied
    );
    assert_eq!(doc_text(&doc), "ALPHABET beta12 gamma\n");
    assert_eq!(doc.viewport.line_column(), 2);
    assert_eq!(doc.viewport.cursor_index(), 2);
}

#[test]
fn syntax_reparse_and_highlight_cache_update_on_edit() {
    let mut doc = make_doc("highlight.rs", "fn main() { let x = 1; }\n");
    let range = doc.query_range(doc.visible_start_byte());
    let first = doc
        .highlight_visible_prepared(range.clone())
        .expect("rust syntax");
    let second = doc.highlight_visible_prepared(range).expect("rust syntax");
    assert!(Rc::ptr_eq(&first, &second));

    doc.insert(0, "// comment\n");
    let after_range = doc.query_range(doc.visible_start_byte());
    let after = doc
        .highlight_visible_prepared(after_range)
        .expect("rust syntax");
    assert!(!Rc::ptr_eq(&first, &after));

    // Cursor inside comment is detected accurately after incremental reparse.
    doc.viewport.set_cursor_index(5);
    assert!(doc.is_cursor_in_comment_or_string());
    let fn_pos = doc_text(&doc).find("main").unwrap();
    doc.viewport.set_cursor_index(fn_pos);
    assert!(!doc.is_cursor_in_comment_or_string());
}

#[test]
fn undo_history_is_capped_at_max_undo_history() {
    let mut doc = make_doc("cap.txt", "");
    let edit = SyntaxEdit {
        start_byte: 0,
        old_end_byte: 0,
        new_end_byte: 1,
        start_position: Point::new(0, 0),
        old_end_position: Point::new(0, 0),
        new_end_position: Point::new(0, 1),
    };
    for _ in 0..MAX_UNDO_HISTORY + 5 {
        let state = doc.snapshot(edit);
        doc.push_undo_state(state);
    }
    assert_eq!(doc.undo_len(), MAX_UNDO_HISTORY);
}

#[test]
fn undo_redo_emit_incremental_deltas_for_multiline_batch_and_late_lsp_open() {
    // Edit performed before LSP opens still yields exact incremental deltas once opened.
    let mut doc = make_doc("late.rs", "fn main() {}\n");
    assert_eq!(
        doc.insert(0, "// 🦀 line1\n// line2\n").unwrap().lsp_delta,
        None
    );
    doc.lsp.mark_opened();

    assert_eq!(
        doc.undo().unwrap().lsp_delta,
        Some(DocumentEditDelta::Incremental {
            start: LspPosition::new(0, 0),
            end: LspPosition::new(2, 0),
            text: String::new(),
        })
    );
    assert_eq!(doc_text(&doc), "fn main() {}\n");

    assert_eq!(
        doc.redo().unwrap().lsp_delta,
        Some(DocumentEditDelta::Incremental {
            start: LspPosition::new(0, 0),
            end: LspPosition::new(0, 0),
            text: "// 🦀 line1\n// line2\n".to_string(),
        })
    );
    assert_eq!(doc_text(&doc), "// 🦀 line1\n// line2\nfn main() {}\n");

    // Multi-edit batch undo/redo emits exact bounding-span incremental deltas.
    let mut batch = make_doc("batch.rs", "alpha beta gamma\n");
    batch.lsp.mark_opened();
    assert_eq!(
        batch
            .apply_byte_edits(
                vec![
                    ByteEdit {
                        start: 0,
                        end: 5,
                        new_text: "ALPHA".to_string(),
                    },
                    ByteEdit {
                        start: 11,
                        end: 16,
                        new_text: "GAMMA".to_string(),
                    },
                ],
                CursorPlacement::TrackByteOffset,
            )
            .outcome(),
        ApplyEditsOutcome::Applied
    );
    assert_eq!(doc_text(&batch), "ALPHA beta GAMMA\n");

    assert_eq!(
        batch.undo().unwrap().lsp_delta,
        Some(DocumentEditDelta::Incremental {
            start: LspPosition::new(0, 0),
            end: LspPosition::new(0, 16),
            text: "alpha beta gamma".to_string(),
        })
    );
    assert_eq!(doc_text(&batch), "alpha beta gamma\n");

    assert_eq!(
        batch.redo().unwrap().lsp_delta,
        Some(DocumentEditDelta::Incremental {
            start: LspPosition::new(0, 0),
            end: LspPosition::new(0, 16),
            text: "ALPHA beta GAMMA".to_string(),
        })
    );
    assert_eq!(doc_text(&batch), "ALPHA beta GAMMA\n");
}

#[test]
fn byte_offset_to_lsp_position_handles_empty_multibyte_surrogates_and_clamping() {
    let empty = make_doc("empty.rs", "");
    assert_eq!(
        byte_offset_to_lsp_position(empty.tree(), 0),
        LspPosition::new(0, 0)
    );
    assert_eq!(
        byte_offset_to_lsp_position(empty.tree(), 42),
        LspPosition::new(0, 0)
    );

    // Line 0: 'é' (2 UTF-8 bytes, 1 UTF-16 unit), '中' (3 UTF-8 bytes, 1 UTF-16 unit),
    //         '🦀' (4 UTF-8 bytes, 2 UTF-16 units).
    // Line 1: "a🦀b" (6 UTF-8 bytes, 4 UTF-16 units).
    // Line 2: empty trailing line after '\n'.
    let content = "é中🦀\na🦀b\n";
    let doc = make_doc("unicode.rs", content);
    let tree = doc.tree();

    let after_e_acute = "é".len();
    let after_cjk = "é中".len();
    let after_crab = "é中🦀".len();
    let line1_start = "é中🦀\n".len();
    let line1_after_crab = line1_start + "a🦀".len();
    let line1_end = line1_start + "a🦀b".len();
    let eof = content.len();

    let expected = [
        (0, LspPosition::new(0, 0)),
        (after_e_acute, LspPosition::new(0, 1)),
        (after_cjk, LspPosition::new(0, 2)),
        (after_crab, LspPosition::new(0, 4)),
        (line1_start, LspPosition::new(1, 0)),
        (line1_after_crab, LspPosition::new(1, 3)),
        (line1_end, LspPosition::new(1, 4)),
        (eof, LspPosition::new(2, 0)),
    ];

    for (offset, want) in expected {
        assert_eq!(
            byte_offset_to_lsp_position(tree, offset),
            want,
            "byte_offset_to_lsp_position mismatch at byte offset {offset}"
        );
        let (line, line_start) = tree.get_line_and_offset_at(offset);
        assert_eq!(
            lsp_position_on_line(tree, line, line_start, offset),
            want,
            "lsp_position_on_line mismatch at byte offset {offset}"
        );
    }

    // Offsets past EOF clamp to the end of the document.
    assert_eq!(
        byte_offset_to_lsp_position(tree, eof + 100),
        LspPosition::new(2, 0)
    );
    assert_eq!(
        byte_offset_to_lsp_position(tree, usize::MAX),
        LspPosition::new(2, 0)
    );
}

#[test]
fn pre_transition_lsp_range_short_circuits_empty_range_and_validates_bounds() {
    let content = "hi 🦀!\nnext";
    let doc = make_doc("range.rs", content);
    let tree = doc.tree();
    let len = tree.get_tree_len();

    // Empty ranges at start, after surrogate pair, and at EOF return identical endpoints.
    let after_crab = "hi 🦀".len();
    for offset in [0, after_crab, len] {
        let pos = byte_offset_to_lsp_position(tree, offset);
        assert_eq!(
            pre_transition_lsp_range(tree, offset, offset),
            Some((pos, pos)),
            "empty pre_transition_lsp_range at offset {offset}"
        );
    }

    // Non-empty valid range spanning surrogate pair and newline.
    assert_eq!(
        pre_transition_lsp_range(tree, 3, len),
        Some((LspPosition::new(0, 3), LspPosition::new(1, 4)))
    );

    // Inverted and out-of-bounds ranges (including out-of-bounds empty ranges) return None.
    assert_eq!(pre_transition_lsp_range(tree, after_crab, 3), None);
    assert_eq!(pre_transition_lsp_range(tree, 0, len + 1), None);
    assert_eq!(pre_transition_lsp_range(tree, len + 1, len + 1), None);
}
