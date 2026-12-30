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

#[test]
fn move_up_from_top_of_viewport_loads_preceding_single_and_wrapped_hard_lines() {
    // Build enough lines that jumping past the initial window reanchors with
    // `row_number == 0` and `pos_into_render_lines == 0`.
    let mut content = String::new();
    for i in 0..20 {
        let _ = writeln!(content, "row{i:02}");
    }
    content.push_str("short\nabcdefghijklmnop\ntail\n");
    let (tree, mut vp) = viewport_for(&content, 6, 3, true);

    // Reanchor directly to line 22 ("tail") so `row_number == 0` and `pos_into_render_lines == 0`.
    let line22_off = tree.get_start_offset_of_a_line(22);
    vp.set_cursor_index(line22_off);
    vp.reanchor_to_line(&tree, 22);
    assert_eq!(vp.row_number(), 0);
    assert_eq!(vp.top_visible_line().pos_into_render_lines, 0);
    assert_eq!(vp.top_visible_line().hard_line_info.hard_line_no, 22);

    // Moving up loads line 21 (wrapped) and lands on its `LineType::End` row.
    vp.move_up(&tree, CursorMode::Normal);
    assert_eq!(vp.top_visible_line().hard_line_info.hard_line_no, 21);
    assert!(vp.top_visible_line().pos_into_render_lines > 0);
    assert_eq!(vp.row_number(), 0);

    // Step up through the buffered rows of line 21 back to row 0 of line 21.
    while vp.top_visible_line().pos_into_render_lines > 0 {
        vp.move_up(&tree, CursorMode::Normal);
    }
    assert_eq!(vp.top_visible_line().hard_line_info.hard_line_no, 21);

    // One more `move_up` loads line 20 (single Independent line).
    vp.move_up(&tree, CursorMode::Normal);
    assert_eq!(vp.top_visible_line().hard_line_info.hard_line_no, 20);
    assert_eq!(vp.top_visible_line().pos_into_render_lines, 0);
    assert_eq!(vp.cursor_index(), tree.get_start_offset_of_a_line(20));
}

#[test]
fn move_up_and_down_steps_cover_unwrapped_and_wrapped_fast_paths() {
    // 1) Unwrapped paths: 0 steps, in-viewport, out-of-viewport down and up.
    let mut unwrapped_doc = String::new();
    for i in 0..30 {
        let _ = writeln!(unwrapped_doc, "line {i:02} content");
    }
    let (tree, mut vp) = viewport_for(&unwrapped_doc, 40, 5, false);
    vp.move_down_steps(&tree, 0, CursorMode::Normal);
    vp.move_up_steps(&tree, 0, CursorMode::Normal);
    assert_eq!(vp.cursor_index(), 0);

    vp.move_down_steps(&tree, 3, CursorMode::Normal);
    assert_eq!(vp.row_number(), 3);
    vp.move_down_steps(&tree, 20, CursorMode::Normal);
    assert_eq!(
        vp.top_visible_line().hard_line_info.hard_line_no + vp.row_number(),
        23
    );
    vp.move_up_steps(&tree, 2, CursorMode::Normal);
    assert_eq!(
        vp.top_visible_line().hard_line_info.hard_line_no + vp.row_number(),
        21
    );
    vp.move_up_steps(&tree, 15, CursorMode::Normal);
    assert_eq!(
        vp.top_visible_line().hard_line_info.hard_line_no + vp.row_number(),
        6
    );

    // 2) Wrapped paths: moderate down, huge jump-to-EOF down, batch backward up
    //    landing on both `sub_row > 0` and `sub_row == 0`, and huge up clamping to 0.
    let mut wrapped_doc = String::new();
    for i in 0..20 {
        let _ = writeln!(wrapped_doc, "L{i:02}_abcdefghijklmno");
    }
    let (wtree, mut wvp) = viewport_for(&wrapped_doc, 8, 4, true);

    // Moderate wrapped scroll past viewport height.
    wvp.move_down_steps(&wtree, 10, CursorMode::Normal);
    assert!(wvp.cursor_index() > 0);

    // Huge wrapped scroll triggers jump-to-EOF fast path.
    wvp.move_down_steps(&wtree, wtree.get_tree_len() + 50, CursorMode::Normal);
    assert_eq!(
        wvp.cursor_index(),
        wtree.get_start_offset_of_a_line(wtree.get_line_feed_count())
    );

    // Jump to trailing empty EOF line (line 20) so `move_up_steps` hits the
    // trailing-empty-EOF pop branch and lands inside a wrapped hard line (`sub_row > 0`).
    wvp.jump_to_document_line(&wtree, wtree.get_line_feed_count());
    wvp.move_up_steps(&wtree, 4, CursorMode::Normal);
    assert!(wvp.top_visible_line().hard_line_info.hard_line_no < wtree.get_line_feed_count());
    assert!(wvp.cursor_index() < wtree.get_tree_len());

    // Step down a couple rows inside buffered window, then step up across buffered + unbuffered.
    wvp.move_down_steps(&wtree, 3, CursorMode::Normal);
    wvp.move_up_steps(&wtree, 8, CursorMode::Normal);
    assert!(wvp.cursor_index() < wtree.get_tree_len());

    // Huge wrapped `move_up_steps` clamps straight to `(0, 0)`.
    wvp.move_up_steps(&wtree, wtree.get_tree_len() + 100, CursorMode::Normal);
    assert_eq!(wvp.top_visible_line().hard_line_info.hard_line_no, 0);
    assert_eq!(wvp.top_visible_line().pos_into_render_lines, 0);
    assert_eq!(wvp.row_number(), 0);
    assert_eq!(wvp.cursor_index(), 0);
}

#[test]
fn step_insert_left_and_right_cross_hard_crlf_and_wrapped_boundaries() {
    let content = "ab\r\ncdefghij\nkl\nmn\nop\n";
    let (tree, mut vp) = viewport_for(content, 5, 2, true);

    // `step_insert_left` at start of document is a no-op.
    vp.step_insert_left(&tree);
    assert_eq!(vp.cursor_index(), 0);

    // Walk all the way to EOF with `step_insert_right`, exercising mid-line,
    // CRLF line ending, wrapped soft break, and bottom-of-viewport scrolling.
    for _ in 0..80 {
        let before = (
            vp.cursor_index(),
            vp.top_visible_line().pos_into_render_lines,
            vp.row_number(),
            vp.line_column(),
        );
        vp.step_insert_right(&tree);
        let after = (
            vp.cursor_index(),
            vp.top_visible_line().pos_into_render_lines,
            vp.row_number(),
            vp.line_column(),
        );
        if after == before {
            break;
        }
    }
    assert_eq!(vp.cursor_index(), tree.get_tree_len());
    // Extra call at EOF is a no-op.
    vp.step_insert_right(&tree);
    assert_eq!(vp.cursor_index(), tree.get_tree_len());

    // Walk all the way back to offset 0 with `step_insert_left`, crossing hard
    // lines, wrapped rows, buffered scroll-up, and CRLF.
    for _ in 0..80 {
        let before = (
            vp.cursor_index(),
            vp.top_visible_line().pos_into_render_lines,
            vp.row_number(),
            vp.line_column(),
        );
        vp.step_insert_left(&tree);
        let after = (
            vp.cursor_index(),
            vp.top_visible_line().pos_into_render_lines,
            vp.row_number(),
            vp.line_column(),
        );
        if after == before {
            break;
        }
    }
    assert_eq!(vp.cursor_index(), 0);

    // Also test unbuffered `step_insert_left` (`row == 0 && pos == 0 && hard_line > 0`)
    // onto both a wrapped preceding line and a single preceding line.
    let mut big = String::new();
    for i in 0..20 {
        let _ = writeln!(big, "l{i:02}");
    }
    big.push_str("ab\r\ncdefghij\nkl\n");
    let (btree, mut bvp) = viewport_for(&big, 5, 2, true);

    bvp.set_cursor_index(btree.get_start_offset_of_a_line(22));
    bvp.reanchor_to_line(&btree, 22);
    assert_eq!(bvp.top_visible_line().pos_into_render_lines, 0);
    bvp.step_insert_left(&btree);
    assert_eq!(bvp.top_visible_line().hard_line_info.hard_line_no, 21);

    bvp.set_cursor_index(btree.get_start_offset_of_a_line(21));
    bvp.reanchor_to_line(&btree, 21);
    assert_eq!(bvp.top_visible_line().pos_into_render_lines, 0);
    bvp.step_insert_left(&btree);
    assert_eq!(bvp.top_visible_line().hard_line_info.hard_line_no, 20);
    assert_eq!(bvp.cursor_index(), btree.get_start_offset_of_a_line(20) + 2); // right before "\r\n"
}

#[test]
fn insertion_deletion_backward_reposition_and_wide_horizontal_scroll() {
    // 1) Insertion delegating to deletion path & deletion walking back over wrapped lines.
    let content = "line0\n0123456789abcdef\nline2\n";
    let (tree, mut vp) = viewport_for(content, 6, 3, true);
    // Scroll down into buffered lines so `buffer_start_index == 0` while `hard_line_no == 2`.
    vp.move_down_steps(&tree, 5, CursorMode::Normal);
    assert!(vp.top_visible_line().hard_line_info.start_idx_in_global_buf > 0);
    assert_eq!(vp.buffer_start_index(), 0);

    // Place cursor earlier than `hard_line_info.start_idx_in_global_buf` (>= buffer_start_index)
    // and call `compute_position_from_index_due_to_insertion` -> delegates to deletion backward walk.
    vp.set_cursor_index(2);
    vp.compute_position_from_index_due_to_insertion(&tree);
    assert_eq!(vp.top_visible_line().hard_line_info.hard_line_no, 0);
    assert_eq!(vp.cursor_index(), 2);

    // 2) Horizontal scrolling over wide CJK characters in unwrapped mode exercises
    //    `fast_unicode_truncate_start` column adjustment in `compute_new_horizontal_start_line`
    //    and `compute_index_from_row_and_col`.
    let wide = "あいうえおかきくけこ\n";
    let (wtree, mut wvp) = viewport_for(wide, 5, 3, false);
    for _ in 0..8 {
        wvp.move_right_and_sync(&wtree);
    }
    assert!(wvp.start_of_line() > 0);
    assert!(wvp.column_number() < wvp.width());
    wvp.compute_index_from_row_and_col();
    assert!(wvp.cursor_index() <= wtree.get_tree_len());
    for _ in 0..8 {
        wvp.move_left_and_sync(&wtree);
    }
    assert_eq!(wvp.cursor_index(), 0);
    assert_eq!(wvp.start_of_line(), 0);
}

#[test]
fn wrap_crlf_no_wrap_incremental_non_ascii_and_ensure_first_hard_line() {
    // 1) `scan_no_wrap_from` handles CRLF endings accurately (2-byte ending).
    let (crlf_tree, crlf_vp) = viewport_for("ab\r\ncd\r\n", 40, 5, false);
    assert_eq!(crlf_vp.render_lines().len(), 3);
    assert_eq!(crlf_vp.render_lines()[0].start_in_buffer, 0);
    assert_eq!(crlf_vp.render_lines()[0].length, 4);
    assert_eq!(crlf_vp.render_lines()[1].start_in_buffer, 4);
    assert_eq!(crlf_vp.render_lines()[1].length, 4);
    assert_eq!(crlf_vp.render_lines()[2].line_type, LineType::Empty);
    assert_eq!(crlf_tree.get_tree_len(), 8);

    // 2) `ensure_first_hard_line_wrapped` completes wrapping a long first line (> 70 rows)
    //    when initial viewport height only wrapped a prefix.
    let long_first = format!("{}\nsecond\n", "word ".repeat(80));
    let (ltree, mut lvp) = viewport_for(&long_first, 6, 3, true);
    assert!(lvp.wrap_pending_line.is_some());
    assert!(
        !lvp.render_lines()
            .iter()
            .any(|l| matches!(l.line_type, LineType::End))
    );
    lvp.ensure_first_hard_line_wrapped(ltree.get_tree_len());
    let end_idx = lvp
        .render_lines()
        .iter()
        .position(|l| matches!(l.line_type, LineType::End))
        .expect("first hard line should wrap to its End row");
    assert!(end_idx > 10);
    // The End row must include the '\n' terminator byte.
    let first_line_total: usize = lvp.render_lines()[..=end_idx]
        .iter()
        .map(|l| l.length)
        .sum();
    assert_eq!(first_line_total, long_first.find('\n').unwrap() + 1);

    // 3) Incremental non-ASCII wrapping with CRLF ending and bounded lookahead (> 2500 bytes).
    let long_unicode = format!("{}終\r\n次\r\n", "日本語テスト ".repeat(140));
    assert!(long_unicode.len() > 2500);
    let (utree, mut uvp) = viewport_for(&long_unicode, 10, 2, true);
    assert!(uvp.wrap_pending_line.is_some());
    assert_eq!(uvp.render_lines()[0].line_type, LineType::Start);
    // Advance incrementally to exercise pending non-ASCII continuation + `append_ending_to_last_line`.
    uvp.process_wrap_until(8, utree.get_tree_len());
    assert!(uvp.render_lines().len() >= 8);
    uvp.process_wrap_until(usize::MAX, utree.get_tree_len());
    assert!(uvp.wrap_pending_line.is_none());
    let u_end = uvp
        .render_lines()
        .iter()
        .position(|l| matches!(l.line_type, LineType::End))
        .expect("unicode line should finish with End");
    let u_first_len: usize = uvp.render_lines()[..=u_end].iter().map(|l| l.length).sum();
    assert_eq!(u_first_len, long_unicode.find("\r\n").unwrap() + 2);
    assert_eq!(
        uvp.render_lines().last().map(|l| l.line_type),
        Some(LineType::Empty)
    );

    // 4) Bounded ASCII lookahead (> 2048 bytes) with spaces, tabs, and hyphenation across continuation.
    let mut long_ascii = String::new();
    for i in 0..220 {
        let _ = write!(long_ascii, "alpha-beta{i:03} ");
    }
    long_ascii.push('\n');
    assert!(long_ascii.len() > 2500);
    let (atree, mut avp) = viewport_for(&long_ascii, 12, 3, true);
    assert!(avp.wrap_pending_line.is_some());
    avp.process_wrap_until(usize::MAX, atree.get_tree_len());
    let expected = textwrap_first_fit_pieces(long_ascii.trim_end_matches('\n'), 12);
    let got: Vec<&str> = wrapped_pieces(&avp)
        .into_iter()
        .map(|s| s.trim_end_matches('\n'))
        .collect();
    assert_eq!(got, expected);
}
