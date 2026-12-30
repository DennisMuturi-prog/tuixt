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

    // Open document emits incremental deltas with UTF-16 positions.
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
fn history_stacks_are_capped_at_max_undo_history() {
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
        let undo_state = doc.snapshot(edit);
        doc.push_history(HistoryDirection::Undo, undo_state);
        let redo_state = doc.snapshot(edit);
        doc.push_history(HistoryDirection::Redo, redo_state);
    }
    assert_eq!(doc.undo_len(), MAX_UNDO_HISTORY);
    assert_eq!(doc.redo_len(), MAX_UNDO_HISTORY);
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

fn syntax_edit_bytes(start_byte: usize, old_end_byte: usize, new_end_byte: usize) -> SyntaxEdit {
    SyntaxEdit {
        start_byte,
        old_end_byte,
        new_end_byte,
        start_position: Point::new(0, 0),
        old_end_position: Point::new(0, 0),
        new_end_position: Point::new(0, 0),
    }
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
            pre_transition_lsp_range(tree, syntax_edit_bytes(offset, offset, offset)),
            Some((pos, pos)),
            "empty pre_transition_lsp_range at offset {offset}"
        );
    }

    // Non-empty valid range spanning surrogate pair and newline.
    assert_eq!(
        pre_transition_lsp_range(tree, syntax_edit_bytes(3, len, 3)),
        Some((LspPosition::new(0, 3), LspPosition::new(1, 4)))
    );

    // Inverted and out-of-bounds ranges (including out-of-bounds empty ranges) return None.
    assert_eq!(
        pre_transition_lsp_range(tree, syntax_edit_bytes(after_crab, 3, 3)),
        None
    );
    assert_eq!(
        pre_transition_lsp_range(tree, syntax_edit_bytes(0, len + 1, 0)),
        None
    );
    assert_eq!(
        pre_transition_lsp_range(tree, syntax_edit_bytes(len + 1, len + 1, len + 1)),
        None
    );
}

#[test]
fn post_transition_lsp_delta_extracts_text_and_validates_bounds() {
    let content = "hi 🦀!\nnext";
    let doc = make_doc("delta.rs", content);
    let tree = doc.tree();
    let len = tree.get_tree_len();
    let pre = (LspPosition::new(0, 3), LspPosition::new(0, 5));

    // Empty post-span produces a pure deletion delta.
    assert_eq!(
        post_transition_lsp_delta(tree, pre, syntax_edit_bytes(3, 7, 3)),
        Some(DocumentEditDelta::Incremental {
            start: pre.0,
            end: pre.1,
            text: String::new(),
        })
    );

    // Non-empty post-span extracts UTF-8 text including surrogate pair and newline.
    assert_eq!(
        post_transition_lsp_delta(tree, pre, syntax_edit_bytes(3, 3, len)),
        Some(DocumentEditDelta::Incremental {
            start: pre.0,
            end: pre.1,
            text: "🦀!\nnext".to_string(),
        })
    );

    // Inverted and out-of-bounds post-spans return None.
    assert_eq!(
        post_transition_lsp_delta(tree, pre, syntax_edit_bytes(8, 8, 3)),
        None
    );
    assert_eq!(
        post_transition_lsp_delta(tree, pre, syntax_edit_bytes(0, 0, len + 1)),
        None
    );
    assert_eq!(
        post_transition_lsp_delta(tree, pre, syntax_edit_bytes(len + 1, len + 1, len + 1)),
        None
    );
}

#[test]
fn capture_lsp_transition_handles_closed_noop_and_out_of_bounds_fallback() {
    let mut doc = make_doc("capture.rs", "abc");

    // Closed LSP skips range computation and returns (mutated, None).
    assert_eq!(
        doc.capture_lsp_transition(syntax_edit_bytes(99, 100, 101), |_| true),
        (true, None)
    );
    assert_eq!(
        doc.capture_lsp_transition(syntax_edit_bytes(99, 100, 101), |_| false),
        (false, None)
    );

    // Open LSP with a no-op mutation returns (false, None) without tripping OOB checks.
    doc.lsp.mark_opened();
    assert_eq!(
        doc.capture_lsp_transition(syntax_edit_bytes(0, 99, 99), |_| false),
        (false, None)
    );

    // Open LSP with a committed mutation whose edit coordinates exceed buffer length
    // trips debug_assert in debug builds and falls back to Full in release builds.
    let oob_edit = syntax_edit_bytes(0, 0, 99);
    #[cfg(debug_assertions)]
    {
        let panic_payload = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            doc.capture_lsp_transition(oob_edit, |_| true)
        }))
        .expect_err("out-of-bounds LSP transition must panic under debug_assertions");
        let msg = panic_payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic_payload.downcast_ref::<&str>().copied())
            .unwrap_or("");
        assert!(
            msg.contains("LSP transition coordinates out of bounds"),
            "unexpected OOB panic message: {msg:?}"
        );
    }
    #[cfg(not(debug_assertions))]
    {
        assert_eq!(
            doc.capture_lsp_transition(oob_edit, |_| true),
            (true, Some(DocumentEditDelta::Full))
        );
    }
}

fn make_diagnostic(line: u32, message: &str) -> Diagnostic {
    Diagnostic {
        range: gen_lsp_types::Range::new(LspPosition::new(line, 0), LspPosition::new(line, 4)),
        message: gen_lsp_types::Message::String(message.to_string()),
        ..Default::default()
    }
}

#[test]
fn history_step_does_not_mutate_secondary_state_when_buffer_cannot_step() {
    for direction in [HistoryDirection::Undo, HistoryDirection::Redo] {
        let mut doc = make_doc("lockstep.rs", "fn main() {}\nlet x = 1;\n");
        doc.lsp.mark_opened();
        doc.diagnostics
            .replace(vec![make_diagnostic(1, "existing diagnostic")]);
        doc.viewport.set_cursor_index(3);
        let range = doc.query_range(doc.visible_start_byte());
        let before_hl = doc
            .highlight_visible_prepared(range.clone())
            .expect("rust syntax");

        let mut stale = doc.snapshot(SyntaxEdit {
            start_byte: 0,
            old_end_byte: 0,
            new_end_byte: 13,
            start_position: Point::new(0, 0),
            old_end_position: Point::new(0, 0),
            new_end_position: Point::new(1, 0),
        });
        stale.index = 0;
        stale
            .removed_diagnostics
            .push(make_diagnostic(0, "should not be restored"));
        doc.push_history(direction, stale);
        assert!(!doc.is_dirty());

        #[cfg(debug_assertions)]
        {
            let panic_payload =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match direction {
                    HistoryDirection::Undo => doc.undo(),
                    HistoryDirection::Redo => doc.redo(),
                }))
                .expect_err("lockstep violation must panic under debug_assertions");
            let msg = panic_payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic_payload.downcast_ref::<&str>().copied())
                .unwrap_or("");
            assert!(
                msg.contains("history lockstep violated"),
                "unexpected lockstep panic message: {msg:?}"
            );
        }
        #[cfg(not(debug_assertions))]
        {
            let result = match direction {
                HistoryDirection::Undo => doc.undo(),
                HistoryDirection::Redo => doc.redo(),
            };
            assert_eq!(result, None);
        }

        // Secondary state must remain completely untouched after a failed buffer step.
        assert_eq!(doc_text(&doc), "fn main() {}\nlet x = 1;\n");
        assert!(!doc.is_dirty());
        assert_eq!(doc.undo_len(), 0);
        assert_eq!(doc.redo_len(), 0);
        assert_eq!(doc.viewport.cursor_index(), 3);
        let diags: Vec<&Diagnostic> = doc.diagnostics.iter().collect();
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].range.start.line, 1);
        let after_hl = doc.highlight_visible_prepared(range).expect("rust syntax");
        assert!(Rc::ptr_eq(&before_hl, &after_hl));
    }
}

#[test]
fn undo_redo_document_mutations_emit_exact_incremental_deltas_and_line_edits() {
    // 1. Single-line insert & delete with UTF-16 surrogate pairs.
    let mut doc = make_doc("seam.rs", "let a = \"🦀\";\n");
    doc.lsp.mark_opened();

    let emoji_end = "let a = \"🦀".len();
    let inserted = doc.insert(emoji_end, "😀!").expect("insert mutation");
    assert_eq!(
        inserted,
        DocumentMutation {
            lsp_delta: Some(DocumentEditDelta::Incremental {
                start: LspPosition::new(0, 11),
                end: LspPosition::new(0, 11),
                text: "😀!".to_string(),
            }),
            line_edits: LineEdits::Single(LineEdit::new(
                0,
                0,
                0,
                EndLineBoundary::WithinLine,
                EndLineBoundary::WithinLine,
            )),
        }
    );
    assert_eq!(doc_text(&doc), "let a = \"🦀😀!\";\n");

    let undone_insert = doc.undo().expect("undo insert");
    assert_eq!(
        undone_insert,
        DocumentMutation {
            lsp_delta: Some(DocumentEditDelta::Incremental {
                start: LspPosition::new(0, 11),
                end: LspPosition::new(0, 14),
                text: String::new(),
            }),
            line_edits: LineEdits::Single(LineEdit::new(
                0,
                0,
                0,
                EndLineBoundary::WithinLine,
                EndLineBoundary::WithinLine,
            )),
        }
    );
    assert_eq!(doc_text(&doc), "let a = \"🦀\";\n");

    let redone_insert = doc.redo().expect("redo insert");
    assert_eq!(redone_insert, inserted);
    assert_eq!(doc_text(&doc), "let a = \"🦀😀!\";\n");

    // 2. Multiline delete undo/redo reports exact multiline LSP range and LineEdit.
    let mut multi = make_doc("multi.rs", "l0 🦀\nl1\nl2\n");
    multi.lsp.mark_opened();
    let del_start = "l0 ".len();
    let del_len = "🦀\nl1\n".len();
    let deleted = multi.delete(del_start, del_len).expect("multiline delete");
    assert_eq!(
        deleted,
        DocumentMutation {
            lsp_delta: Some(DocumentEditDelta::Incremental {
                start: LspPosition::new(0, 3),
                end: LspPosition::new(2, 0),
                text: String::new(),
            }),
            line_edits: LineEdits::Single(LineEdit::new(
                0,
                2,
                0,
                EndLineBoundary::LineStart,
                EndLineBoundary::WithinLine,
            )),
        }
    );
    assert_eq!(doc_text(&multi), "l0 l2\n");

    let undone_del = multi.undo().expect("undo multiline delete");
    assert_eq!(
        undone_del,
        DocumentMutation {
            lsp_delta: Some(DocumentEditDelta::Incremental {
                start: LspPosition::new(0, 3),
                end: LspPosition::new(0, 3),
                text: "🦀\nl1\n".to_string(),
            }),
            line_edits: LineEdits::Single(LineEdit::new(
                0,
                0,
                2,
                EndLineBoundary::WithinLine,
                EndLineBoundary::LineStart,
            )),
        }
    );
    assert_eq!(doc_text(&multi), "l0 🦀\nl1\nl2\n");

    let redone_del = multi.redo().expect("redo multiline delete");
    assert_eq!(redone_del, deleted);
    assert_eq!(doc_text(&multi), "l0 l2\n");

    // 3. Multi-edit batch undo/redo preserves reversed+inverted batch line edits on undo
    //    and forward descending batch line edits on redo, alongside incremental LSP deltas.
    let mut batch = make_doc("batch_lines.rs", "one\ntwo\nthree\n");
    batch.lsp.mark_opened();
    let line0_end = "one".len();
    let line2_start = "one\ntwo\n".len();
    let line2_end = "one\ntwo\nthree".len();
    let ApplyByteEditsResult::Applied(applied_batch) = batch.apply_byte_edits(
        vec![
            ByteEdit {
                start: 0,
                end: line0_end,
                new_text: "ONE\nextra".to_string(),
            },
            ByteEdit {
                start: line2_start,
                end: line2_end,
                new_text: "THREE".to_string(),
            },
        ],
        CursorPlacement::TrackByteOffset,
    ) else {
        panic!("expected batch edits to apply");
    };
    assert_eq!(doc_text(&batch), "ONE\nextra\ntwo\nTHREE\n");
    assert_eq!(
        applied_batch.lsp_delta,
        Some(DocumentEditDelta::Incremental {
            start: LspPosition::new(0, 0),
            end: LspPosition::new(2, 5),
            text: "ONE\nextra\ntwo\nTHREE".to_string(),
        })
    );
    let LineEdits::Batch(applied_batch_lines) = applied_batch.line_edits.clone() else {
        panic!("expected batch line edits");
    };

    let undone_batch = batch.undo().expect("undo batch");
    assert_eq!(
        undone_batch.lsp_delta,
        Some(DocumentEditDelta::Incremental {
            start: LspPosition::new(0, 0),
            end: LspPosition::new(3, 5),
            text: "one\ntwo\nthree".to_string(),
        })
    );
    let expected_undo_lines: Vec<LineEdit> = applied_batch_lines
        .iter()
        .rev()
        .map(|e| e.inverted())
        .collect();
    assert_eq!(
        undone_batch.line_edits,
        LineEdits::Batch(expected_undo_lines)
    );
    assert_eq!(doc_text(&batch), "one\ntwo\nthree\n");

    let redone_batch = batch.redo().expect("redo batch");
    assert_eq!(redone_batch, applied_batch);
    assert_eq!(doc_text(&batch), "ONE\nextra\ntwo\nTHREE\n");
}

#[test]
fn apply_byte_edits_emits_document_mutation_for_closed_utf16_and_undo_redo_symmetry() {
    // 1. When LSP is closed, apply_byte_edits emits lsp_delta: None with exact batch line edits.
    let mut closed = make_doc("closed_batch.rs", "alpha\nbeta\n");
    let ApplyByteEditsResult::Applied(closed_mutation) = closed.apply_byte_edits(
        vec![ByteEdit {
            start: 0,
            end: "alpha".len(),
            new_text: "ALPHA\nadded".to_string(),
        }],
        CursorPlacement::TrackByteOffset,
    ) else {
        panic!("expected closed batch edit to apply");
    };
    assert_eq!(closed_mutation.lsp_delta, None);
    assert_eq!(
        closed_mutation.line_edits,
        LineEdits::Batch(vec![LineEdit::new(
            0,
            0,
            1,
            EndLineBoundary::WithinLine,
            EndLineBoundary::WithinLine,
        )])
    );
    assert_eq!(doc_text(&closed), "ALPHA\nadded\nbeta\n");

    // 2. Multibyte UTF-8 and UTF-16 surrogate pairs: exact bounding-span incremental delta
    //    and symmetric undo/redo deltas.
    let initial = "é 🦀 foo\nmid\nbar 🦀!\ntail\n";
    let mut doc = make_doc("utf16_batch.rs", initial);
    doc.lsp.mark_opened();
    let foo_start = initial.find("foo").unwrap();
    let bar_start = initial.find("bar").unwrap();

    let ApplyByteEditsResult::Applied(applied) = doc.apply_byte_edits(
        vec![
            ByteEdit {
                start: foo_start,
                end: foo_start + "foo".len(),
                new_text: "FOO😀\nextra".to_string(),
            },
            ByteEdit {
                start: bar_start,
                end: bar_start + "bar".len(),
                new_text: "BAR".to_string(),
            },
        ],
        CursorPlacement::TrackByteOffset,
    ) else {
        panic!("expected utf16 batch edits to apply");
    };
    assert_eq!(doc_text(&doc), "é 🦀 FOO😀\nextra\nmid\nBAR 🦀!\ntail\n");
    assert_eq!(
        applied,
        DocumentMutation {
            lsp_delta: Some(DocumentEditDelta::Incremental {
                start: LspPosition::new(0, 5),
                end: LspPosition::new(2, 3),
                text: "FOO😀\nextra\nmid\nBAR".to_string(),
            }),
            line_edits: LineEdits::Batch(vec![
                LineEdit::new(
                    2,
                    2,
                    2,
                    EndLineBoundary::WithinLine,
                    EndLineBoundary::WithinLine,
                ),
                LineEdit::new(
                    0,
                    0,
                    1,
                    EndLineBoundary::WithinLine,
                    EndLineBoundary::WithinLine,
                ),
            ]),
        }
    );

    let undone = doc.undo().expect("undo utf16 batch");
    assert_eq!(
        undone.lsp_delta,
        Some(DocumentEditDelta::Incremental {
            start: LspPosition::new(0, 5),
            end: LspPosition::new(3, 3),
            text: "foo\nmid\nbar".to_string(),
        })
    );
    assert_eq!(doc_text(&doc), initial);

    let redone = doc.redo().expect("redo utf16 batch");
    assert_eq!(redone, applied);
    assert_eq!(doc_text(&doc), "é 🦀 FOO😀\nextra\nmid\nBAR 🦀!\ntail\n");

    // 3. Same-position pure inserts preserve order and emit empty pre-range incremental delta.
    let mut ins = make_doc("same_pos.rs", "é 🦀\n");
    ins.lsp.mark_opened();
    let after_e_space = "é ".len();
    let ApplyByteEditsResult::Applied(ins_applied) = ins.apply_byte_edits(
        vec![
            ByteEdit {
                start: after_e_space,
                end: after_e_space,
                new_text: "A".to_string(),
            },
            ByteEdit {
                start: after_e_space,
                end: after_e_space,
                new_text: "🦀".to_string(),
            },
        ],
        CursorPlacement::TrackByteOffset,
    ) else {
        panic!("expected same-position batch inserts to apply");
    };
    assert_eq!(doc_text(&ins), "é A🦀🦀\n");
    assert_eq!(
        ins_applied.lsp_delta,
        Some(DocumentEditDelta::Incremental {
            start: LspPosition::new(0, 2),
            end: LspPosition::new(0, 2),
            text: "A🦀".to_string(),
        })
    );
    assert_eq!(
        ins.undo().expect("undo same-pos").lsp_delta,
        Some(DocumentEditDelta::Incremental {
            start: LspPosition::new(0, 2),
            end: LspPosition::new(0, 5),
            text: String::new(),
        })
    );
    assert_eq!(ins.redo().expect("redo same-pos"), ins_applied);

    // 4. Disjoint pure deletions preserve middle surrogate pair in bounding delta.
    let mut del = make_doc("disjoint_del.rs", "a🦀c\n");
    del.lsp.mark_opened();
    let c_start = "a🦀".len();
    let ApplyByteEditsResult::Applied(del_applied) = del.apply_byte_edits(
        vec![
            ByteEdit {
                start: 0,
                end: 1,
                new_text: String::new(),
            },
            ByteEdit {
                start: c_start,
                end: c_start + 1,
                new_text: String::new(),
            },
        ],
        CursorPlacement::TrackByteOffset,
    ) else {
        panic!("expected disjoint deletions to apply");
    };
    assert_eq!(doc_text(&del), "🦀\n");
    assert_eq!(
        del_applied.lsp_delta,
        Some(DocumentEditDelta::Incremental {
            start: LspPosition::new(0, 0),
            end: LspPosition::new(0, 4),
            text: "🦀".to_string(),
        })
    );
    assert_eq!(
        del.undo().expect("undo disjoint del").lsp_delta,
        Some(DocumentEditDelta::Incremental {
            start: LspPosition::new(0, 0),
            end: LspPosition::new(0, 2),
            text: "a🦀c".to_string(),
        })
    );
    assert_eq!(del.redo().expect("redo disjoint del"), del_applied);
}
