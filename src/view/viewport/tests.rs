use std::fmt::Write;

use textwrap::{Options, WrapAlgorithm, wrap};

use super::*;
use crate::{piece_tree::PieceTree, text::ReadOnlyText, view::Motion};

fn wrapped_pieces(vp: &Viewport) -> Vec<&str> {
    vp.render_lines
        .iter()
        .filter(|l| !matches!(l.line_type, LineType::Empty))
        .map(|l| &vp.window_text[l.start_in_buffer..l.start_in_buffer + l.length])
        .collect()
}

fn textwrap_first_fit_pieces(s: &str, width: usize) -> Vec<String> {
    let options = Options::new(width.max(1))
        .wrap_algorithm(WrapAlgorithm::FirstFit)
        .preserve_trailing_space(true);
    wrap(s, &options)
        .into_iter()
        .map(|c| c.into_owned())
        .collect()
}

fn viewport_for(content: &str, width: usize, height: usize, wrap: bool) -> (PieceTree, Viewport) {
    let tree = PieceTree::new(content);
    let mut vp = Viewport::new(width, height, wrap);
    vp.refresh_window(&tree);
    (tree, vp)
}

#[test]
fn refresh_to_append_content_empty_buffer_in_wrap_mode_keeps_empty_sentinel() {
    let initial = ReadOnlyText::new("hello world");
    let mut vp = Viewport::new(5, 10, true);
    vp.refresh_window(&initial);
    assert_eq!(vp.render_lines.len(), 2);

    let empty = ReadOnlyText::new("");
    vp.refresh_to_append(&empty, 0);
    assert_eq!(vp.render_lines.len(), 1);
    assert_eq!(vp.render_lines[0].line_type, LineType::Empty);
    assert_eq!(vp.render_lines[0].start_in_buffer, 0);
    assert_eq!(vp.render_lines[0].length, 0);
    assert_eq!(vp.render_lines[0].width, 0);
}

#[test]
fn refresh_to_append_content_handles_stale_offsets_and_utf8_boundaries() {
    let text = ReadOnlyText::new("日本語テスト");
    let mut vp = Viewport::new(10, 5, true);
    vp.window_text = "日本語".to_string();
    vp.buffer_start_index = 10;
    vp.top_visible_line = TopVisibleLine {
        hard_line_info: HardLineInfo {
            start_idx_in_global_buf: 5,
            ..Default::default()
        },
        ..Default::default()
    };
    // Stale start_idx_in_global_buf < buffer_start_index must not underflow.
    vp.refresh_to_append(&text, 0);
    assert!(!vp.render_lines.is_empty());

    // Stale start_idx_in_global_buf pointing inside a multi-byte char ('日' byte 1).
    vp.window_text = "日本語".to_string();
    vp.buffer_start_index = 0;
    vp.top_visible_line.hard_line_info.start_idx_in_global_buf = 1;
    vp.top_visible_line.hard_line_info.pos_into_render_lines = 0;
    vp.refresh_to_append(&text, 0);
    assert!(!vp.render_lines.is_empty());
    assert_eq!(vp.window_text, "日本語テスト");
}

#[test]
fn wrap_pending_ascii_inline_matches_textwrap_preserve_trailing_space() {
    let cases: &[(&str, &[usize])] = &[
        ("hello world", &[1, 3, 4, 5, 6, 10, 11]),
        ("hello   world", &[1, 4, 5, 6, 7, 8, 12, 13]),
        ("foo     bar     baz  ", &[3, 5, 6, 8, 10]),
        ("   foo bar", &[2, 3, 4, 5, 6, 7, 10]),
        ("       abc", &[3, 5, 7, 10]),
        ("foo-bar", &[1, 3, 4, 5, 6, 7]),
        ("--foo-bar", &[3, 5, 6, 9]),
        ("foo--bar", &[3, 5, 6, 8]),
        ("a-b-cdef", &[2, 4, 5, 8]),
        ("abcde-ghijk", &[5, 6]),
        ("foo- bar", &[3, 4, 5, 8]),
        ("foo-   bar", &[4, 5, 7]),
        ("abcdefgh   xyz", &[4, 5, 8]),
        ("abcdefghij   xyz", &[5]),
        ("a   b", &[1, 2, 3, 4, 5]),
    ];

    for &(sample, widths) in cases {
        let text = ReadOnlyText::new(sample);
        for &width in widths {
            let mut vp = Viewport::new(width, 10, true);
            vp.window_text = sample.to_string();
            vp.compute_line_starts_with_wrap(&text);

            let actual: Vec<String> = wrapped_pieces(&vp)
                .into_iter()
                .map(str::to_string)
                .collect();
            let expected = textwrap_first_fit_pieces(sample, width);
            assert_eq!(actual, expected, "mismatch for {sample:?} at width {width}");
            for line in &vp.render_lines {
                let piece =
                    &vp.window_text[line.start_in_buffer..line.start_in_buffer + line.length];
                assert_eq!(
                    line.width,
                    fast_str_width(piece),
                    "width mismatch for piece {piece:?}"
                );
            }
        }
    }
}

#[test]
fn wrap_pending_ascii_inline_long_lines_and_bounded_chunks_match_textwrap() {
    // Exceeds the 2048-byte bounded_wrap_end threshold so wrapping spans multiple chunks.
    let mut long_line = String::new();
    for i in 0..500 {
        if i % 7 == 0 {
            long_line.push_str("alpha-beta   ");
        } else if i % 5 == 0 {
            long_line.push_str("supercalifragilistic ");
        } else {
            long_line.push_str("hello world ");
        }
    }
    let text = ReadOnlyText::new(&long_line);
    let width = 12;
    let mut vp = Viewport::new(width, 5, true);
    vp.window_text = long_line.clone();
    vp.compute_line_starts_with_wrap_for_height(&text);
    while vp.has_pending_wrap_content() {
        let next_target = vp.render_lines.len() + 7;
        vp.process_wrap_until(next_target, text.len());
    }

    let actual: Vec<String> = wrapped_pieces(&vp)
        .into_iter()
        .map(str::to_string)
        .collect();
    let expected = textwrap_first_fit_pieces(&long_line, width);
    assert_eq!(actual, expected);

    // Degenerate > 2048 space run must not loop infinitely and must stay on one piece.
    let space_run = format!("abc{}def", " ".repeat(3000));
    let space_text = ReadOnlyText::new(&space_run);
    let mut vp2 = Viewport::new(5, 1, true);
    vp2.window_text = space_run.clone();
    vp2.compute_line_starts_with_wrap_for_height(&space_text);
    while vp2.has_pending_wrap_content() {
        let next_target = vp2.render_lines.len() + 1;
        vp2.process_wrap_until(next_target, space_text.len());
    }
    let actual2: Vec<String> = wrapped_pieces(&vp2)
        .into_iter()
        .map(str::to_string)
        .collect();
    assert_eq!(actual2, textwrap_first_fit_pieces(&space_run, 5));
}

#[test]
fn non_ascii_bounded_wrap_matches_full_textwrap_without_broken_rows() {
    // Long non-ASCII line (> 2048 bytes) wrapped in small incremental steps.
    let long_unicode = "日本語 テスト café naïve résumé ".repeat(140);
    let text = ReadOnlyText::new(&long_unicode);
    let width = 10;
    let mut vp = Viewport::new(width, 3, true);
    vp.window_text = long_unicode.clone();
    vp.compute_line_starts_with_wrap_for_height(&text);
    while vp.has_pending_wrap_content() {
        let next_target = vp.render_lines.len() + 4;
        vp.process_wrap_until(next_target, text.len());
    }
    let actual: Vec<String> = wrapped_pieces(&vp)
        .into_iter()
        .map(str::to_string)
        .collect();
    let expected = textwrap_first_fit_pieces(&long_unicode, width);
    assert_eq!(actual, expected);

    // Long zero-width combining run exceeding 2048 bytes so initial bounded slice yields 1 piece.
    let combining_line = format!("e{} 日本語テスト", "\u{0301}".repeat(1500));
    let comb_text = ReadOnlyText::new(&combining_line);
    let mut vp2 = Viewport::new(6, 1, true);
    vp2.window_text = combining_line.clone();
    vp2.compute_line_starts_with_wrap_for_height(&comb_text);
    while vp2.has_pending_wrap_content() {
        let next_target = vp2.render_lines.len() + 2;
        vp2.process_wrap_until(next_target, comb_text.len());
    }
    let actual2: Vec<String> = wrapped_pieces(&vp2)
        .into_iter()
        .map(str::to_string)
        .collect();
    assert_eq!(actual2, textwrap_first_fit_pieces(&combining_line, 6));
}

#[test]
fn trailing_empty_line_start_in_buffer_equals_window_text_len() {
    let content = "first line\nsecond line\n";
    let text = ReadOnlyText::new(content);

    // No-wrap path (`push_trailing_empty_line_if_needed`)
    let mut vp_no_wrap = Viewport::new(20, 10, false);
    vp_no_wrap.window_text = content.to_string();
    vp_no_wrap.compute_line_starts_with_no_wrap(&text);
    let last_no_wrap = vp_no_wrap.render_lines.last().unwrap();
    assert_eq!(last_no_wrap.line_type, LineType::Empty);
    assert_eq!(last_no_wrap.start_in_buffer, vp_no_wrap.window_text.len());

    // Wrap path (EOF branch in `process_wrap_until`)
    let mut vp_wrap = Viewport::new(6, 10, true);
    vp_wrap.window_text = content.to_string();
    vp_wrap.compute_line_starts_with_wrap(&text);
    let last_wrap = vp_wrap.render_lines.last().unwrap();
    assert_eq!(last_wrap.line_type, LineType::Empty);
    assert_eq!(last_wrap.start_in_buffer, vp_wrap.window_text.len());
}

#[test]
fn snap_to_hard_line_start_guards_empty_and_out_of_bounds() {
    let empty_vp = Viewport::default();
    assert_eq!(empty_vp.snap_to_hard_line_start(0), 0);
    assert_eq!(empty_vp.snap_to_hard_line_start(10), 0);

    let text = ReadOnlyText::new("hello world");
    let mut vp = Viewport::new(5, 10, true);
    vp.window_text = "hello world".to_string();
    vp.compute_line_starts_with_wrap(&text);
    assert_eq!(vp.render_lines.len(), 2);
    assert_eq!(vp.snap_to_hard_line_start(1), 0);
    assert_eq!(vp.snap_to_hard_line_start(999), 0);
}

#[test]
fn visible_start_byte_and_query_range_do_not_underflow_or_exceed_text_len() {
    let mut vp = Viewport::new(10, 10, false);
    vp.render_lines = vec![
        TextEditorLine {
            start_in_buffer: 0,
            length: 10,
            line_type: LineType::Start,
            width: 10,
        },
        TextEditorLine {
            start_in_buffer: 10,
            length: 10,
            line_type: LineType::End,
            width: 10,
        },
    ];
    // Inverted pos_into_render_lines < hard_line_info.pos_into_render_lines must not underflow.
    vp.top_visible_line = TopVisibleLine {
        pos_into_render_lines: 0,
        hard_line_info: HardLineInfo {
            start_idx_in_global_buf: 42,
            hard_line_no: 3,
            pos_into_render_lines: 1,
        },
    };
    assert_eq!(vp.visible_start_byte(), 42);

    // query_range must clamp end (and start) to text_len.
    assert_eq!(vp.query_range(5, 12), 5..12);
    assert_eq!(vp.query_range(20, 12), 12..12);
}

#[test]
fn compute_line_starts_with_no_wrap_resets_stale_wrap_state() {
    let text = ReadOnlyText::new("abcdefghij\nklmn");
    let mut vp = Viewport::new(3, 1, true);
    vp.window_text = "abcdefghij\nklmn".to_string();
    vp.compute_line_starts_with_wrap_for_height(&text);
    assert!(vp.wrap_pending_line.is_some());
    assert!(vp.wrap_next_offset < vp.window_text.len());

    vp.wrap = false;
    vp.compute_line_starts_with_no_wrap(&text);
    assert!(vp.wrap_pending_line.is_none());
    assert_eq!(vp.wrap_next_offset, vp.window_text.len());
    assert!(!vp.has_pending_wrap_content());

    // Also verify empty buffer path resets wrap state.
    let empty = ReadOnlyText::new("");
    vp.wrap = true;
    vp.wrap_pending_line = Some(WrapPendingLine {
        content_end: 5,
        ending_len: 1,
    });
    vp.wrap_next_offset = 2;
    vp.window_text.clear();
    vp.compute_line_starts_with_no_wrap(&empty);
    assert!(vp.wrap_pending_line.is_none());
    assert_eq!(vp.wrap_next_offset, 0);
}

#[test]
fn motions_support_counts_words_lines_and_document_bounds() {
    let (tree, mut vp) = viewport_for("alpha beta\ngamma delta\nlast line", 40, 10, false);
    vp.apply_motion(&tree, Motion::Right, 3, CursorMode::Normal);
    assert_eq!(vp.cursor_index(), 3);
    vp.apply_motion(&tree, Motion::WordForward, 1, CursorMode::Normal);
    assert_eq!(vp.cursor_index(), 6);
    vp.apply_motion(&tree, Motion::DocumentStart(None), 1, CursorMode::Normal);
    assert_eq!(vp.cursor_index(), 0);
    vp.apply_motion(&tree, Motion::DocumentEnd(None), 1, CursorMode::Normal);
    assert_eq!(vp.cursor_index(), 23);

    let (tree2, mut indented) = viewport_for("  indented\nnext", 40, 10, false);
    indented.apply_motion(&tree2, Motion::LineEnd, 1, CursorMode::Normal);
    assert_eq!(indented.cursor_index(), 9);
    indented.apply_motion(&tree2, Motion::LineFirstNonBlank, 1, CursorMode::Normal);
    assert_eq!(indented.cursor_index(), 2);
    indented.apply_motion(&tree2, Motion::Right, 2, CursorMode::Normal);
    assert_eq!(indented.cursor_index(), 4);
}

#[test]
fn find_char_and_paragraph_motions_update_cursor_and_position() {
    let (tree, mut vp) = viewport_for("alpha beta\n\ngamma beta\n", 40, 10, false);
    vp.apply_motion(
        &tree,
        Motion::FindChar {
            ch: 'b',
            forward: true,
            till: false,
        },
        1,
        CursorMode::Normal,
    );
    assert_eq!(vp.cursor_index(), 6);

    vp.apply_motion(&tree, Motion::DocumentStart(None), 1, CursorMode::Normal);
    vp.apply_motion(&tree, Motion::ParagraphForward, 1, CursorMode::Normal);
    assert_eq!(vp.cursor_index(), 11);
    vp.apply_motion(&tree, Motion::ParagraphBackward, 1, CursorMode::Normal);
    assert_eq!(vp.cursor_index(), 0);
}

#[test]
fn insert_mode_eol_down_and_up_do_not_jump_past_newline() {
    let (tree, mut vp) = viewport_for("abcd\nef\nghij", 40, 10, false);
    vp.apply_motion(&tree, Motion::LineEnd, 1, CursorMode::Normal);
    vp.step_append_right(&tree);
    assert_eq!(vp.cursor_index(), 4);
    assert_eq!(vp.line_column(), 4);

    // Down onto shorter line 1 ("ef\n", bytes 5..8): cursor must land at EOL (index 7), NOT 8.
    vp.move_down(&tree, CursorMode::Insert);
    assert_eq!(vp.current_hard_line(), 1);
    assert_eq!(vp.cursor_index(), 7);
    assert_eq!(vp.line_column(), 2);

    // Down onto line 2 ("ghij", bytes 8..12): cursor lands at col 4 (index 12).
    vp.move_down(&tree, CursorMode::Insert);
    assert_eq!(vp.current_hard_line(), 2);
    assert_eq!(vp.cursor_index(), 12);

    // Up back onto line 1 ("ef\n"): cursor must stay at index 7 (before '\n'), NOT 8.
    vp.move_up(&tree, CursorMode::Insert);
    assert_eq!(vp.current_hard_line(), 1);
    assert_eq!(vp.cursor_index(), 7);

    // Up back onto line 0 ("abcd\n"): cursor must land at index 4 (before '\n'), NOT 5.
    vp.move_up(&tree, CursorMode::Insert);
    assert_eq!(vp.current_hard_line(), 0);
    assert_eq!(vp.cursor_index(), 4);
}

#[test]
fn backward_jump_from_wrapped_top_line_continuation_row_does_not_underflow() {
    let long_line = "alpha bravo charlie delta echo foxtrot golf hotel india juliet\n";
    let content = format!("{long_line}next1\nnext2\nnext3\nnext4\nnext5\n");
    let (tree, mut vp) = viewport_for(&content, 10, 4, true);

    for _ in 0..5 {
        vp.move_down(&tree, CursorMode::Normal);
    }
    assert_eq!(vp.top_visible_line().hard_line_info.hard_line_no, 0);
    assert!(
        vp.top_visible_line().pos_into_render_lines
            > vp.top_visible_line().hard_line_info.pos_into_render_lines
    );

    vp.apply_motion(&tree, Motion::WordBackward, 1, CursorMode::Normal);
    assert!(vp.cursor_index() < long_line.len());

    for _ in 0..5 {
        vp.move_down(&tree, CursorMode::Normal);
    }
    assert!(vp.top_visible_line().pos_into_render_lines > 0);
    vp.apply_motion(&tree, Motion::DocumentStart(None), 1, CursorMode::Normal);
    assert_eq!(vp.cursor_index(), 0);
    assert_eq!(vp.top_visible_line().pos_into_render_lines, 0);
    assert_eq!(vp.row_number(), 0);
}

#[test]
fn move_up_steps_from_trailing_empty_eof_line_is_exact_and_huge_counts_are_bounded() {
    let content = "line0\nline1\nline2\nline3\nline4\n";
    let (tree, mut vp) = viewport_for(content, 20, 3, true);
    let eof_off = tree.get_start_offset_of_a_line(5);
    vp.buffer_start_index = eof_off;
    vp.top_visible_line = TopVisibleLine {
        pos_into_render_lines: 0,
        hard_line_info: HardLineInfo {
            start_idx_in_global_buf: eof_off,
            hard_line_no: 5,
            pos_into_render_lines: 0,
        },
    };
    vp.row_number = 0;
    vp.refresh_window(&tree);

    vp.move_up_steps(&tree, 2, CursorMode::Normal);
    assert_eq!(vp.current_hard_line(), 3);
    assert_eq!(vp.top_visible_line().hard_line_info.hard_line_no, 3);
    assert_eq!(vp.cursor_index(), 18);

    let mut big = String::new();
    for i in 0..500 {
        let _ = writeln!(big, "line-{i:04}-payload");
    }
    let (big_tree, mut big_vp) = viewport_for(&big, 20, 10, true);
    big_vp.move_down_steps(&big_tree, 10_000_000, CursorMode::Normal);
    assert_eq!(big_vp.current_hard_line(), 500);
    assert_eq!(big_vp.cursor_index(), big.len());
    assert!(big_vp.window_text().len() < big.len() / 2);

    big_vp.move_up_steps(&big_tree, 10_000_000, CursorMode::Normal);
    assert_eq!(big_vp.current_hard_line(), 0);
    assert_eq!(big_vp.cursor_index(), 0);
}

#[test]
fn resize_guards_empty_render_lines() {
    let (tree, mut vp) = viewport_for("hello\nworld\n", 40, 10, false);
    vp.render_lines.clear();
    vp.resize(&tree, 45, 15);
    assert!(!vp.render_lines().is_empty());

    vp.render_lines.clear();
    vp.resize(&tree, 60, 15);
    assert!(!vp.render_lines().is_empty());
}

#[test]
fn move_down_onto_empty_trailing_line_keeps_hard_line_and_offset_synced() {
    for wrap in [false, true] {
        let (tree, mut vp) = viewport_for("a\nb\n", 20, 1, wrap);
        vp.move_down(&tree, CursorMode::Normal);
        assert_eq!(vp.current_hard_line(), 1, "wrap={wrap}");
        assert_eq!(vp.cursor_index(), 2, "wrap={wrap}");

        vp.move_down(&tree, CursorMode::Normal);
        let top = vp.top_visible_line();
        assert_eq!(top.hard_line_info.hard_line_no, 2, "wrap={wrap}");
        assert_eq!(top.hard_line_info.start_idx_in_global_buf, 4, "wrap={wrap}");
        assert_eq!(vp.current_hard_line(), 2, "wrap={wrap}");
        assert_eq!(vp.cursor_index(), 4, "wrap={wrap}");
        assert_eq!(
            vp.render_lines()[top.pos_into_render_lines].line_type,
            LineType::Empty,
            "wrap={wrap}"
        );

        vp.move_up(&tree, CursorMode::Normal);
        assert_eq!(vp.current_hard_line(), 1, "wrap={wrap}");
        assert_eq!(vp.cursor_index(), 2, "wrap={wrap}");
    }
}

#[test]
fn empty_render_lines_do_not_panic_in_movement_or_positioning_helpers() {
    let (tree, mut vp) = viewport_for("hello\nworld\n", 40, 10, false);
    vp.render_lines.clear();

    vp.move_to_col_on_current_line(5);
    vp.apply_motion(&tree, Motion::Right, 1, CursorMode::Normal);
    vp.apply_motion(&tree, Motion::LineFirstNonBlank, 1, CursorMode::Normal);
    vp.apply_motion(
        &tree,
        Motion::FindChar {
            ch: 'l',
            forward: true,
            till: false,
        },
        1,
        CursorMode::Normal,
    );
    vp.compute_next_line_col(CursorMode::Normal);
    vp.compute_index_from_row_and_col();
    vp.compute_new_horizontal_start_line();
    vp.step_top_visible_down_buffered();
    vp.step_top_visible_up_buffered();
    vp.move_down(&tree, CursorMode::Normal);
    vp.move_up(&tree, CursorMode::Normal);

    vp.top_visible_line.pos_into_render_lines = 1;
    vp.step_top_visible_up_buffered();
    assert_eq!(vp.top_visible_line().pos_into_render_lines, 1);
}

#[test]
fn reanchor_to_line_loads_past_initial_window_and_stops_at_eof() {
    let mut content = String::new();
    for i in 0..30 {
        let _ = writeln!(content, "line {i}");
    }
    let (tree, mut vp) = viewport_for(&content, 40, 5, false);
    vp.set_cursor_index(content.len());
    vp.reanchor_to_line(&tree, 0);
    assert_eq!(vp.top_visible_line().hard_line_info.hard_line_no, 0);
    assert_eq!(vp.buffer_start_index(), 0);
    assert_eq!(vp.window_text().len(), content.len());
    assert!(!vp.has_more_hard_lines(&tree));

    vp.reanchor_to_line(&tree, usize::MAX);
    assert_eq!(vp.top_visible_line().hard_line_info.hard_line_no, 30);
    assert!(!vp.has_more_hard_lines(&tree));
    assert_eq!(vp.render_lines().len(), 1);
    assert_eq!(vp.render_lines()[0].line_type, LineType::Empty);
}

#[test]
fn selection_range_respects_cursor_mode_and_grapheme_boundaries() {
    let (tree, mut vp) = viewport_for("e\u{0301}x\r\ny", 20, 5, false);
    vp.set_visual_anchor(Some(0));
    vp.set_cursor_index(0);
    assert_eq!(vp.selection_range(&tree, CursorMode::Normal), None);
    assert_eq!(vp.selection_range(&tree, CursorMode::Insert), None);
    assert_eq!(
        vp.selection_range(&tree, CursorMode::Visual),
        Some(0.."e\u{0301}".len())
    );

    vp.set_visual_anchor(Some(4));
    vp.set_cursor_index(4);
    assert_eq!(vp.selection_range(&tree, CursorMode::Visual), Some(4..6));
}

#[test]
fn sync_after_insertion_and_deletion_and_restore_top_keep_invariants() {
    let mut content = String::new();
    for i in 0..30 {
        let _ = writeln!(content, "line-{i:02}-abcdefghijklmno");
    }
    let (mut tree, mut vp) = viewport_for(&content, 12, 6, true);
    for _ in 0..20 {
        vp.move_down(&tree, CursorMode::Normal);
    }
    let saved_top = vp.top_visible_line();
    let saved_cursor = vp.cursor_index();

    // Insert with newline and sync.
    tree.insert("INSERTED\n", saved_cursor);
    vp.sync_after_insertion(&tree, saved_cursor + 9, 1);
    assert_eq!(vp.cursor_index(), saved_cursor + 9);
    assert!(vp.row_number() < vp.height());

    // Branch 1: delete between buffer_start_index and top_visible_line.start_idx_in_global_buf.
    let del_mid = tree.get_start_offset_of_a_line(1) + 5;
    tree.delete(del_mid, 10);
    vp.sync_after_deletion(&tree, del_mid, 0);
    assert_eq!(vp.cursor_index(), del_mid);
    assert!(
        vp.top_visible_line().pos_into_render_lines + vp.row_number() < vp.render_lines().len()
    );

    // Branch 2: jump deep so buffer_start_index > 0, then delete before buffer_start_index.
    vp.jump_to_document_line(&tree, 20);
    assert!(vp.buffer_start_index() > 0);
    let del_early = tree.get_start_offset_of_a_line(2) + 4;
    tree.delete(del_early, 6);
    vp.sync_after_deletion(&tree, del_early, 0);
    assert_eq!(vp.cursor_index(), del_early);
    assert!(
        vp.top_visible_line().pos_into_render_lines + vp.row_number() < vp.render_lines().len()
    );

    // Restore saved top and cursor.
    vp.restore_top_and_cursor(&tree, saved_top, saved_cursor);
    assert_eq!(vp.cursor_index(), saved_cursor);
    assert!(vp.row_number() < vp.height());
}

#[test]
fn motion_left_with_usize_max_does_not_spin_at_line_start() {
    let (tree, mut vp) = viewport_for("hello world\nsecond line", 40, 10, false);
    assert_eq!(vp.line_column(), 0);
    vp.apply_motion(&tree, Motion::Left, usize::MAX, CursorMode::Normal);
    assert_eq!(vp.cursor_index(), 0);
    assert_eq!(vp.line_column(), 0);
    assert_eq!(vp.col_hint(), 0);

    vp.apply_motion(&tree, Motion::Right, 5, CursorMode::Normal);
    assert_eq!(vp.line_column(), 5);
    vp.apply_motion(&tree, Motion::Left, usize::MAX, CursorMode::Normal);
    assert_eq!(vp.cursor_index(), 0);
    assert_eq!(vp.line_column(), 0);
    assert_eq!(vp.col_hint(), 0);
}

#[test]
fn grapheme_before_cursor_metrics_at_offset_one_on_crlf() {
    let (tree, mut vp) = viewport_for("\r\n", 40, 10, false);
    vp.set_cursor_index(1);
    assert_eq!(
        vp.grapheme_before_cursor_metrics(&tree),
        Some((1, crate::text::fast_str_width("\r")))
    );

    // Exercise the `rel == 0` fallback branch when cursor == 1.
    vp.top_visible_line = TopVisibleLine {
        pos_into_render_lines: 0,
        hard_line_info: HardLineInfo {
            start_idx_in_global_buf: 2,
            hard_line_no: 1,
            pos_into_render_lines: 0,
        },
    };
    assert_eq!(vp.grapheme_before_cursor_metrics(&tree), Some((1, 0)));

    // At cursor == 2 (after "\r\n"), the fallback branch should report 2 bytes.
    vp.buffer_start_index = 2;
    vp.set_cursor_index(2);
    assert_eq!(vp.grapheme_before_cursor_metrics(&tree), Some((2, 0)));
}
