use super::*;
use crate::{
    lsp::{ToLspMessage, path_to_uri},
    syntax::SyntaxWindow,
    view::CursorMode,
};
use gen_lsp_types::{CompletionItem, DefinitionProvider, Documentation, ServerCapabilities};
use std::{fmt::Write as _, path::PathBuf, sync::mpsc};

fn test_app(content: &str) -> App {
    let (_tx, rx) = mpsc::channel();
    let mut app = App::with_viewport(content, 80, 24, false, "test.txt".to_string(), rx);
    app.set_fs(crate::fs::MemoryFs::new());
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app
}

fn press(app: &mut App, code: KeyCode) {
    app.handle_key_event(KeyEvent::new(code, KeyModifiers::NONE));
}

fn drain_lsp_notifications(rx: &mpsc::Receiver<ToLspMessage>) -> Vec<lsp_server::Notification> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|msg| match msg {
            ToLspMessage::Notification(n) => Some(n),
            _ => None,
        })
        .collect()
}

#[test]
fn f1_toggles_navigable_help_surface() {
    let mut app = test_app("fn main() {}");
    press(&mut app, KeyCode::F(1));
    assert!(app.active_document().help_popup.is_some());
    press(&mut app, KeyCode::Char('j'));
    assert!(
        app.active_document()
            .help_popup
            .as_ref()
            .unwrap()
            .view
            .cursor
            .index
            > 0
    );
    press(&mut app, KeyCode::Esc);
    assert!(app.active_document().help_popup.is_none());
    press(&mut app, KeyCode::F(1));
    assert!(app.active_document().help_popup.is_some());
    press(&mut app, KeyCode::F(1));
    assert!(app.active_document().help_popup.is_none());
}

#[test]
fn f2_focuses_completion_docs_and_routes_motions_to_doc_view() {
    let mut app = test_app("fn main() {}");
    app.active_document_mut().mode = Mode::Insert;
    app.active_document_mut()
        .completion
        .open_configured_for_test(
            vec![CompletionItem {
                label: "println!".to_string(),
                documentation: Some(Documentation::String(
                    "first line\nsecond line\nthird line".to_string(),
                )),
                ..Default::default()
            }],
            0,
            false,
            false,
            FloatingPane::new_read_only("Docs", crate::text::ReadOnlyText::new(""), 20, 3, true),
        );

    press(&mut app, KeyCode::F(2));
    assert!(app.active_document().completion.is_open());
    assert!(app.active_document().completion.is_docs_focused());

    press(&mut app, KeyCode::Char('G'));
    assert!(app.active_document().completion.is_open());
    assert!(
        app.active_document()
            .completion
            .doc_pane()
            .is_some_and(|p| p.view.cursor.index > 0)
    );
    assert!(app.active_document().completion.is_docs_focused());

    press(&mut app, KeyCode::Esc);
    assert!(app.active_document().completion.is_open());
    assert!(!app.active_document().completion.is_docs_focused());

    press(&mut app, KeyCode::F(2));
    press(&mut app, KeyCode::Char('x'));
    let mut text = String::new();
    app.active_document().tree().get_text(&mut text);
    assert!(
        text.contains('x'),
        "unhandled docs key should fall back to insert"
    );
    assert!(!app.active_document().completion.is_docs_focused());
}

#[test]
fn esc_on_open_completion_with_pending_resolve_cancels_once() {
    let mut app = test_app("fn main() {}");
    let (lsp_tx, lsp_rx) = mpsc::channel();
    app.lsp.attach_channel_for_test(lsp_tx);
    app.active_document_mut().mode = Mode::Insert;
    app.active_document_mut()
        .completion
        .open_for_test(vec![CompletionItem {
            label: "alpha".to_string(),
            ..Default::default()
        }]);
    let token = app
        .lsp
        .track_request_for_test(LspRequestKind::CompletionResolve);
    assert!(token > 0);
    app.active_document_mut()
        .completion
        .set_pending_resolve_for_test(Some(0));

    press(&mut app, KeyCode::Esc);

    assert!(!app.active_document().completion.is_active());
    assert!(
        !app.lsp
            .has_pending_request(LspRequestKind::CompletionResolve)
    );
    assert!(matches!(
        lsp_rx.try_recv().unwrap(),
        ToLspMessage::Cancel(LspRequestKind::CompletionResolve)
    ));
    assert!(
        lsp_rx.try_recv().is_err(),
        "Esc must emit Cancel(CompletionResolve) exactly once"
    );
}

#[test]
fn moving_to_normal_mode_autosaves_dirty_file_only_when_appropriate() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let file_path = Path::new("/ws/note.txt");
    mem.add_file(file_path, "hello\n");

    let (lsp_tx, lsp_rx) = mpsc::channel();
    let (_ui_tx, ui_rx) = mpsc::channel();
    let mut app = App::with_viewport(
        "hello\n",
        80,
        24,
        false,
        file_path.to_string_lossy().to_string(),
        ui_rx,
    );
    app.set_fs(mem);
    app.lsp.attach_channel_for_test(lsp_tx);
    app.active_document_mut()
        .lsp
        .set_open_for_test(path_to_uri(file_path).unwrap(), 0);
    app.active_document_mut().compute_line_starts_with_no_wrap();

    // Clean buffer exiting insert mode does not set Saved status or send didSave.
    app.active_document_mut().mode = Mode::Insert;
    press(&mut app, KeyCode::Esc);
    assert!(matches!(app.active_document().mode, Mode::Normal));
    assert!(app.active_document().lsp_status_message.is_none());
    assert!(lsp_rx.try_recv().is_err());

    // Dirty buffer exiting insert mode autosaves, clears dirty flag, and sends didSave.
    app.active_document_mut().mode = Mode::Insert;
    press(&mut app, KeyCode::Char('!'));
    assert!(app.active_document().is_dirty());
    let _ = drain_lsp_notifications(&lsp_rx);
    press(&mut app, KeyCode::Esc);
    assert!(matches!(app.active_document().mode, Mode::Normal));
    assert!(!app.active_document().is_dirty());
    assert_eq!(app.fs.read_to_string(file_path).unwrap(), "!hello\n");
    assert_eq!(
        app.active_document()
            .lsp_status_message
            .as_ref()
            .map(|(m, _)| m.as_str()),
        Some("Saved")
    );
    assert!(
        drain_lsp_notifications(&lsp_rx)
            .iter()
            .any(|n| n.method == "textDocument/didSave"),
        "expected textDocument/didSave notification"
    );

    // Cancelling quit (Exiting -> Normal) does NOT autosave.
    app.active_document_mut().mode = Mode::Insert;
    press(&mut app, KeyCode::Char('?'));
    assert!(app.active_document().is_dirty());
    app.active_document_mut().mode = Mode::Exiting;
    press(&mut app, KeyCode::Esc);
    assert!(matches!(app.active_document().mode, Mode::Normal));
    assert!(app.active_document().is_dirty());
    assert_eq!(app.fs.read_to_string(file_path).unwrap(), "!hello\n");

    // Exiting visual mode after deleting selection autosaves.
    press(&mut app, KeyCode::Char('v'));
    press(&mut app, KeyCode::Char('d'));
    assert!(matches!(app.active_document().mode, Mode::Normal));
    assert!(!app.active_document().is_dirty());
    assert_eq!(app.fs.read_to_string(file_path).unwrap(), "?hello\n");

    // Existing status message is preserved on autosave.
    app.active_document_mut().mode = Mode::Visual;
    app.active_document_mut().mark_dirty();
    app.set_lsp_status("Applied: Fix", MessageType::Info);
    app.enter_normal_mode();
    assert!(!app.active_document().is_dirty());
    assert_eq!(
        app.active_document()
            .lsp_status_message
            .as_ref()
            .map(|(m, _)| m.as_str()),
        Some("Applied: Fix")
    );

    // Save failure keeps dirty flag and surfaces error message.
    app.active_document_mut().file_path = "/ws/missing-dir/file.txt".to_string();
    app.active_document_mut().lsp_status_message = None;
    app.active_document_mut().mark_dirty();
    app.enter_normal_mode();
    assert!(app.active_document().is_dirty());
    assert!(matches!(
        app.active_document().lsp_status_message,
        Some((ref msg, MessageType::Error)) if msg.starts_with("Save failed:")
    ));

    // Unnamed buffer does not error on exiting insert mode.
    app.active_document_mut().file_path.clear();
    app.active_document_mut().lsp_status_message = None;
    app.active_document_mut().mode = Mode::Insert;
    press(&mut app, KeyCode::Esc);
    assert!(matches!(app.active_document().mode, Mode::Normal));
    assert!(app.active_document().lsp_status_message.is_none());
}

fn press_mod(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
    app.handle_key_event(KeyEvent::new(code, modifiers));
}

fn buffer_text(app: &App) -> String {
    let mut s = String::new();
    app.active_document().tree().get_text(&mut s);
    s
}

fn temp_test_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tuixt-{prefix}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn scrolled_undo_and_redo_normalize_viewport_and_mark_dirty() {
    let mut content = String::new();
    for i in 0..40 {
        let _ = writeln!(content, "line-{i:02}-content");
    }
    for wrap in [false, true] {
        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport(&content, 20, 8, wrap, "scrolled.txt".to_string(), rx);
        app.active_document_mut().refresh_window();

        // Scroll well past the initial viewport so top_visible_line.pos_into_render_lines > 0.
        for _ in 0..25 {
            let doc = app.active_document_mut();
            let (viewport, tree) = doc.viewport_and_tree_mut();
            viewport.move_down(tree, CursorMode::Normal);
        }
        assert!(
            app.active_viewport()
                .top_visible_line()
                .pos_into_render_lines
                > 0,
            "expected scrolled viewport with non-zero pos_into_render_lines (wrap={wrap})"
        );
        let pre_edit_cursor = app.active_viewport().cursor_index();
        let pre_edit_line = app.active_document().current_hard_line();

        // Perform an edit while scrolled down.
        app.insert(pre_edit_cursor, "EDITED_");
        let post_edit_cursor = app.active_viewport().cursor_index();
        assert!(buffer_text(&app).contains("EDITED_"));

        // Simulate saved state so we can prove undo() marks the buffer dirty.
        app.active_document_mut().mark_clean();
        assert!(!app.active_document().is_dirty());

        app.undo();
        assert!(
            app.active_document().is_dirty(),
            "undo must mark buffer dirty (wrap={wrap})"
        );
        assert_eq!(app.active_viewport().cursor_index(), pre_edit_cursor);
        assert_eq!(app.active_document().current_hard_line(), pre_edit_line);
        assert_eq!(buffer_text(&app), content);
        assert!(
            app.active_viewport()
                .top_visible_line()
                .pos_into_render_lines
                + app.active_viewport().row_number()
                < app.active_viewport().render_lines().len()
        );

        // Simulate saved state again so we can prove redo() marks the buffer dirty.
        app.active_document_mut().mark_clean();
        assert!(!app.active_document().is_dirty());

        app.redo();
        assert!(
            app.active_document().is_dirty(),
            "redo must mark buffer dirty (wrap={wrap})"
        );
        assert_eq!(app.active_viewport().cursor_index(), post_edit_cursor);
        assert!(buffer_text(&app).contains("EDITED_"));
        assert!(
            app.active_viewport()
                .top_visible_line()
                .pos_into_render_lines
                + app.active_viewport().row_number()
                < app.active_viewport().render_lines().len()
        );
        // Rendering through the production seam must not panic after scrolled undo/redo.
        let buf = app.render_to_buffer();
        assert!(buf.area.width > 0 && buf.area.height > 0);
    }
}

#[test]
fn delete_before_top_visible_line_and_before_buffer_start_keeps_viewport_consistent() {
    let mut content = String::new();
    for i in 0..30 {
        let _ = writeln!(content, "line-{i:02}-abcdefghijklmno");
    }
    let (_tx, rx) = mpsc::channel();
    let mut app = App::with_viewport(&content, 12, 6, true, "del_scroll.txt".to_string(), rx);
    app.active_document_mut().refresh_window();

    // Scroll down while buffer_start_index remains 0, so
    // buffer_start_index < top_visible_line.hard_line_info.start_idx_in_global_buf.
    for _ in 0..20 {
        let doc = app.active_document_mut();
        let (viewport, tree) = doc.viewport_and_tree_mut();
        viewport.move_down(tree, CursorMode::Normal);
    }
    let top_start = app
        .active_viewport()
        .top_visible_line()
        .hard_line_info
        .start_idx_in_global_buf;
    assert!(top_start > app.active_viewport().buffer_start_index());

    // Branch 1: buffer_start_index <= offset < top_visible_line.hard_line_info.start_idx_in_global_buf.
    let del_offset = app.active_document().tree().get_start_offset_of_a_line(1) + 5;
    assert!(del_offset >= app.active_viewport().buffer_start_index());
    assert!(del_offset < top_start);
    app.delete(del_offset, 10);
    assert_eq!(app.active_viewport().cursor_index(), del_offset);
    assert!(
        app.active_viewport()
            .top_visible_line()
            .pos_into_render_lines
            + app.active_viewport().row_number()
            < app.active_viewport().render_lines().len()
    );
    let buf = app.render_to_buffer();
    assert!(buf.area.width > 0 && buf.area.height > 0);

    // Branch 2: offset < buffer_start_index (jump far down so buffer_start_index > 0).
    app.jump_to_document_line(20);
    assert!(app.active_viewport().buffer_start_index() > 0);
    let earlier_offset = app.active_document().tree().get_start_offset_of_a_line(2) + 8;
    assert!(earlier_offset < app.active_viewport().buffer_start_index());
    app.delete(earlier_offset, 6);
    assert_eq!(app.active_viewport().cursor_index(), earlier_offset);
    assert!(
        app.active_viewport()
            .top_visible_line()
            .pos_into_render_lines
            + app.active_viewport().row_number()
            < app.active_viewport().render_lines().len()
    );
    let buf = app.render_to_buffer();
    assert!(buf.area.width > 0 && buf.area.height > 0);
}

#[test]
fn multi_tab_dirty_quit_save_all_discard_and_cancel() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let file0 = "/ws/tab0.txt";
    let file1 = "/ws/tab1.txt";
    mem.add_file(file0, "tab0 original\n");
    mem.add_file(file1, "tab1 original\n");

    let (_tx, rx) = mpsc::channel();
    let mut app = App::with_viewport("tab0 original\n", 80, 24, false, file0.to_string(), rx);
    app.set_fs(mem);
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.open_file_in_tab(file1, OpenMode::ExistingOnly).unwrap();
    assert_eq!(app.editor().unwrap().active_index(), 1);

    // Make Tab 0 dirty while Tab 1 (active) stays clean.
    app.switch_tab(0);
    app.insert(0, "DIRTY ");
    assert!(app.active_document().is_dirty());
    app.switch_tab(1);
    assert!(!app.active_document().is_dirty());
    assert_eq!(app.dirty_tab_count(), 1);

    // Pressing `q` on clean Tab 1 must enter Mode::Exiting because Tab 0 is dirty.
    press(&mut app, KeyCode::Char('q'));
    assert!(!app.exit);
    assert!(matches!(app.active_document().mode, Mode::Exiting));

    // Pressing `Esc` cancels exit and preserves dirty Tab 0.
    press(&mut app, KeyCode::Esc);
    assert!(!app.exit);
    assert!(matches!(app.active_document().mode, Mode::Normal));
    assert_eq!(app.dirty_tab_count(), 1);
    assert_eq!(
        app.fs.read_to_string(Path::new(file0)).unwrap(),
        "tab0 original\n"
    );

    // Pressing `q` then `y` saves all dirty tabs, preserves active tab, and exits.
    press(&mut app, KeyCode::Char('q'));
    assert!(matches!(app.active_document().mode, Mode::Exiting));
    press(&mut app, KeyCode::Char('y'));
    assert!(app.exit);
    assert_eq!(app.editor().unwrap().active_index(), 1);
    assert_eq!(app.dirty_tab_count(), 0);
    assert_eq!(
        app.fs.read_to_string(Path::new(file0)).unwrap(),
        "DIRTY tab0 original\n"
    );

    // Reset exit flag, dirty Tab 0 again, and verify `q` -> `n` discards all and exits.
    app.exit = false;
    app.active_document_mut().mode = Mode::Normal;
    app.switch_tab(0);
    app.insert(0, "UNSAVED ");
    app.switch_tab(1);
    assert_eq!(app.dirty_tab_count(), 1);
    press(&mut app, KeyCode::Char('q'));
    assert!(matches!(app.active_document().mode, Mode::Exiting));
    press(&mut app, KeyCode::Char('n'));
    assert!(app.exit);
    assert_eq!(
        app.fs.read_to_string(Path::new(file0)).unwrap(),
        "DIRTY tab0 original\n"
    );

    // Unnamed dirty Tab 0 causes `q` -> `Enter` to fail save, switch to Tab 0, and NOT exit.
    app.exit = false;
    app.active_document_mut().mode = Mode::Normal;
    app.editor_mut()
        .unwrap()
        .get_mut(0)
        .unwrap()
        .file_path
        .clear();
    app.switch_tab(1);
    press(&mut app, KeyCode::Char('q'));
    assert!(matches!(app.active_document().mode, Mode::Exiting));
    press(&mut app, KeyCode::Enter);
    assert!(!app.exit);
    assert_eq!(app.editor().unwrap().active_index(), 0);
    assert!(matches!(app.active_document().mode, Mode::Normal));
    assert!(matches!(
        app.editor().unwrap().get(1).unwrap().mode,
        Mode::Normal
    ));
    assert!(matches!(
        app.active_document().lsp_status_message,
        Some((ref msg, MessageType::Error)) if msg.starts_with("Save failed:")
    ));
}

#[cfg(unix)]
#[test]
fn save_file_preserves_unix_permissions_and_symlinks() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = temp_test_dir("save-perms-symlink");
    let secret = dir.join("secret.key");
    let script = dir.join("run.sh");
    let real_dir = dir.join("real");
    std::fs::create_dir_all(&real_dir).unwrap();
    let target_file = real_dir.join("target.txt");
    let link_file = dir.join("link.txt");

    std::fs::write(&secret, "old secret\n").unwrap();
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();

    std::fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    std::fs::write(&target_file, "via target\n").unwrap();
    std::fs::set_permissions(&target_file, std::fs::Permissions::from_mode(0o640)).unwrap();
    symlink(&target_file, &link_file).unwrap();

    let (_tx, rx) = mpsc::channel();
    let mut app = App::with_viewport(
        "old secret\n",
        80,
        24,
        false,
        secret.to_string_lossy().to_string(),
        rx,
    );
    app.active_document_mut().compute_line_starts_with_no_wrap();
    app.insert(0, "new ");
    app.save_file().unwrap();
    assert_eq!(
        std::fs::read_to_string(&secret).unwrap(),
        "new old secret\n"
    );
    assert_eq!(
        std::fs::metadata(&secret).unwrap().permissions().mode() & 0o777,
        0o600
    );

    app.open_file_in_tab(&script.to_string_lossy(), OpenMode::ExistingOnly)
        .unwrap();
    app.insert(0, "# updated\n");
    app.save_file().unwrap();
    assert_eq!(
        std::fs::metadata(&script).unwrap().permissions().mode() & 0o777,
        0o755
    );

    app.open_file_in_tab(&link_file.to_string_lossy(), OpenMode::ExistingOnly)
        .unwrap();
    app.insert(0, "edited ");
    app.save_file().unwrap();
    assert!(
        std::fs::symlink_metadata(&link_file)
            .unwrap()
            .file_type()
            .is_symlink(),
        "save_file must preserve symlinks instead of replacing them with regular files"
    );
    assert_eq!(
        std::fs::read_to_string(&target_file).unwrap(),
        "edited via target\n"
    );
    assert_eq!(
        std::fs::metadata(&target_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o640
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reparse_syntax_tree_fallback_forces_fresh_parse_without_stale_ast() {
    let (_tx, rx) = mpsc::channel();
    let mut app = App::with_viewport(
        "fn alpha() {\n    let x = 1;\n}\n",
        80,
        24,
        false,
        "grow.rs".to_string(),
        rx,
    );
    app.active_document_mut().compute_line_starts_with_no_wrap();
    assert_eq!(
        app.active_document().syntax().unwrap().window(),
        SyntaxWindow::FullDocument
    );

    // Grow the file past FULL_SYNTAX_PARSE_LIMIT in a single edit.
    let mut big_chunk = String::new();
    while big_chunk.len() <= crate::syntax::FULL_SYNTAX_PARSE_LIMIT {
        big_chunk.push_str("fn filler() { let count = 42; }\n");
    }
    let end = app.active_document().tree().get_tree_len();
    app.insert(end, &big_chunk);

    // Fallback must invalidate the window rather than reuse un-edited old_tree.
    let syntax = app.active_document().syntax().unwrap();
    assert_eq!(syntax.window(), SyntaxWindow::Invalidated);
    assert!(syntax.is_dirty());

    // Jump back to line 0 and verify next viewport refresh performs a fresh parse
    // (`old_tree = None`) with valid highlights.
    app.jump_to_document_line(0);
    let query_range = app
        .active_document()
        .query_range(app.active_document().visible_start_byte());
    let _ = app
        .active_document_mut()
        .highlight_visible_prepared(query_range);
    let syntax = app.active_document().syntax().unwrap();
    assert!(!syntax.is_dirty());
    let SyntaxWindow::Window {
        start: w_start,
        end: w_end,
        ..
    } = syntax.window()
    else {
        panic!("expected syntax window after reparsing large file");
    };
    assert!(w_end > w_start);
    assert!(
        !syntax.has_parse_error(),
        "freshly parsed syntax tree after growth fallback should have no parse errors"
    );
    let buf = app.render_to_buffer();
    let (_, text_rect) = app.rendered_editor_rects(buf.area);
    let expected_kw = theme::style_for_capture("keyword");
    let row0: String = (text_rect.x..text_rect.right())
        .map(|x| buf[(x, text_rect.y)].symbol())
        .collect();
    let fn_col = row0
        .find("fn")
        .unwrap_or_else(|| panic!("expected 'fn' on row 0, got {row0:?}"));
    let fn_x = text_rect.x + row0[..fn_col].chars().count() as u16;
    assert_eq!(buf[(fn_x, text_rect.y)].fg, expected_kw.fg.unwrap());
    assert_eq!(buf[(fn_x, text_rect.y)].modifier, expected_kw.add_modifier);
    assert_eq!(buf[(fn_x + 1, text_rect.y)].fg, expected_kw.fg.unwrap());
    assert_eq!(
        buf[(fn_x + 1, text_rect.y)].modifier,
        expected_kw.add_modifier
    );

    // Now edit completely outside the current syntax_window and verify fallback invalidates again.
    let far_offset = app.active_document().tree().get_tree_len();
    assert!(far_offset > w_end);
    app.insert(far_offset, "fn tail_fn() -> usize { 99 }\n");
    let syntax = app.active_document().syntax().unwrap();
    assert_eq!(syntax.window(), SyntaxWindow::Invalidated);
    assert!(syntax.is_dirty());

    let last_line = app
        .active_document()
        .tree()
        .get_line_feed_count()
        .saturating_sub(1);
    app.jump_to_document_line(last_line);
    let query_range = app
        .active_document()
        .query_range(app.active_document().visible_start_byte());
    let _ = app
        .active_document_mut()
        .highlight_visible_prepared(query_range);
    let syntax = app.active_document().syntax().unwrap();
    assert!(!syntax.is_dirty());
    assert!(
        !syntax.has_parse_error(),
        "freshly parsed syntax tree after out-of-window edit should have no parse errors"
    );
    let tail_buf = app.render_to_buffer();
    let (_, tail_rect) = app.rendered_editor_rects(tail_buf.area);
    let tail_row0: String = (tail_rect.x..tail_rect.right())
        .map(|x| tail_buf[(x, tail_rect.y)].symbol())
        .collect();
    let tail_fn_col = tail_row0
        .find("fn")
        .unwrap_or_else(|| panic!("expected 'fn' on tail row 0, got {tail_row0:?}"));
    let tail_fn_x = tail_rect.x + tail_row0[..tail_fn_col].chars().count() as u16;
    assert_eq!(
        tail_buf[(tail_fn_x, tail_rect.y)].fg,
        expected_kw.fg.unwrap()
    );
    assert_eq!(
        tail_buf[(tail_fn_x, tail_rect.y)].modifier,
        expected_kw.add_modifier
    );
    assert_eq!(
        tail_buf[(tail_fn_x + 1, tail_rect.y)].fg,
        expected_kw.fg.unwrap()
    );
    assert_eq!(
        tail_buf[(tail_fn_x + 1, tail_rect.y)].modifier,
        expected_kw.add_modifier
    );
}

#[test]
fn normal_mode_find_targets_and_counted_gg_do_not_leak_keymap_state() {
    let mut content = String::from("abc g def K ghi\n");
    for i in 2..=12 {
        use std::fmt::Write as _;
        let _ = writeln!(content, "line {i}");
    }
    let mut app = test_app(&content);

    // `f ` must find the space (col 3), not enter PendingOperator::Leader.
    press(&mut app, KeyCode::Char('f'));
    press(&mut app, KeyCode::Char(' '));
    assert!(app.active_document().input.pending_operator().is_none());
    assert_eq!(app.active_viewport().cursor_index(), 3);

    // `fg` must find `'g'` (col 4), not enter PendingOperator::Goto.
    press(&mut app, KeyCode::Char('f'));
    press(&mut app, KeyCode::Char('g'));
    assert!(app.active_document().input.pending_operator().is_none());
    assert_eq!(app.active_viewport().cursor_index(), 4);

    // `fK` must find `'K'` (col 10), not trigger hover.
    press(&mut app, KeyCode::Char('f'));
    press(&mut app, KeyCode::Char('K'));
    assert!(app.active_document().input.pending_operator().is_none());
    assert_eq!(app.active_viewport().cursor_index(), 10);

    // `Ctrl+g` and `Alt+g` must NOT enter PendingOperator::Goto.
    press_mod(&mut app, KeyCode::Char('g'), KeyModifiers::CONTROL);
    assert!(app.active_document().input.pending_operator().is_none());
    press_mod(&mut app, KeyCode::Char('g'), KeyModifiers::ALT);
    assert!(app.active_document().input.pending_operator().is_none());

    // `5gg` jumps to 1-based line 5 (0-based line 4) and consumes the count.
    press(&mut app, KeyCode::Char('5'));
    press(&mut app, KeyCode::Char('g'));
    press(&mut app, KeyCode::Char('g'));
    assert_eq!(app.active_document().current_hard_line(), 4);

    // Subsequent `j` must move by 1 line (not 5!).
    press(&mut app, KeyCode::Char('j'));
    assert_eq!(app.active_document().current_hard_line(), 5);

    // Unhandled `gx` clears pending_g so a later `gg` works cleanly.
    press(&mut app, KeyCode::Char('g'));
    press(&mut app, KeyCode::Char('x'));
    assert!(app.active_document().input.pending_operator().is_none());
    press(&mut app, KeyCode::Char('g'));
    press(&mut app, KeyCode::Char('g'));
    assert_eq!(app.active_document().current_hard_line(), 0);
}

#[test]
fn visual_ctrl_r_and_change_clear_visual_anchor_safely() {
    let mut app = test_app("héllo world\n");
    app.set_fs(crate::fs::MemoryFs::new());
    // Create a redo entry that replaces ASCII with multibyte text.
    app.insert(0, "🦀");
    app.undo();
    assert!(app.active_document().redo_len() > 0);

    // Enter Visual mode, move cursor, then press Ctrl+r followed by `o`.
    press(&mut app, KeyCode::Char('v'));
    press(&mut app, KeyCode::Char('l'));
    assert!(app.active_viewport().visual_anchor().is_some());
    press_mod(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
    assert!(matches!(app.active_document().mode, Mode::Normal));
    assert!(app.active_viewport().visual_anchor().is_none());
    // Pressing `o` after Ctrl+r must not panic on a stale/mid-UTF-8 visual_anchor.
    press(&mut app, KeyCode::Char('o'));
    assert!(matches!(app.active_document().mode, Mode::Insert));

    // Return to Normal, enter Visual mode, and press `c` -> clears visual_anchor.
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Char('g'));
    press(&mut app, KeyCode::Char('g'));
    press(&mut app, KeyCode::Char('v'));
    press(&mut app, KeyCode::Char('l'));
    assert!(app.active_viewport().visual_anchor().is_some());
    press(&mut app, KeyCode::Char('c'));
    assert!(matches!(app.active_document().mode, Mode::Insert));
    assert!(app.active_viewport().visual_anchor().is_none());
}

#[test]
fn insert_ctrl_alt_guards_right_key_and_visual_grapheme_selection() {
    // 1. Ctrl+c and Alt+x in Insert mode must not insert literal characters.
    let mut app = test_app("abc");
    app.active_document_mut().mode = Mode::Insert;
    press_mod(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
    press_mod(&mut app, KeyCode::Char('x'), KeyModifiers::ALT);
    assert_eq!(buffer_text(&app), "abc");

    // 2. KeyCode::Right in Insert mode closes completion popup.
    app.active_document_mut()
        .completion
        .open_for_test(vec![CompletionItem {
            label: "alpha".to_string(),
            ..Default::default()
        }]);
    press(&mut app, KeyCode::Right);
    assert!(!app.active_document().completion.is_active());

    // 3. KeyCode::Right across a lone `\r` at EOF never advances past tree_len or panics.
    let mut cr_app = test_app("a\n\r");
    cr_app.active_document_mut().mode = Mode::Insert;
    let tree_len = cr_app.active_document().tree().get_tree_len();
    for _ in 0..6 {
        press(&mut cr_app, KeyCode::Right);
        assert!(cr_app.active_viewport().cursor_index() <= tree_len);
    }
    assert_eq!(cr_app.active_viewport().cursor_index(), tree_len);

    // 4. visual_selection_range keeps multi-codepoint graphemes ("e\u{0301}") and `\r\n` intact.
    let mut combining = test_app("e\u{0301}x");
    combining.enter_visual_mode();
    assert_eq!(
        combining.visual_selection_range(),
        Some(0.."e\u{0301}".len())
    );

    let mut zwj = test_app("👨‍👩‍👧‍👦z");
    zwj.enter_visual_mode();
    assert_eq!(zwj.visual_selection_range(), Some(0.."👨‍👩‍👧‍👦".len()));

    let mut crlf = test_app("a\r\nb");
    crlf.active_viewport_mut().set_cursor_index(1);
    crlf.enter_visual_mode();
    assert_eq!(crlf.visual_selection_range(), Some(1..3));
}

#[test]
fn insert_left_right_handles_zero_width_chars_without_panic_or_utf8_split() {
    for content in ["\tfoo", "\u{feff}foo", "\u{200b}foo", "\t\nbar"] {
        let mut app = test_app(content);
        app.active_document_mut().mode = Mode::Insert;
        let text_len = content.len();

        for _ in 0..10 {
            press(&mut app, KeyCode::Right);
            let idx = app.active_viewport().cursor_index();
            assert!(idx <= text_len, "cursor out of range for {content:?}");
            assert!(
                content.is_char_boundary(idx),
                "cursor split UTF-8 at {idx} for {content:?}"
            );
            let expected_line = app.active_document().tree().get_line_and_offset_at(idx).0;
            assert_eq!(
                app.active_document().current_hard_line(),
                expected_line,
                "row desynced moving right in {content:?}"
            );
        }
        assert_eq!(app.active_viewport().cursor_index(), text_len);

        for _ in 0..10 {
            press(&mut app, KeyCode::Left);
            let idx = app.active_viewport().cursor_index();
            assert!(
                content.is_char_boundary(idx),
                "cursor split UTF-8 at {idx} for {content:?}"
            );
            let expected_line = app.active_document().tree().get_line_and_offset_at(idx).0;
            assert_eq!(
                app.active_document().current_hard_line(),
                expected_line,
                "row desynced moving left in {content:?}"
            );
        }
        assert_eq!(app.active_viewport().cursor_index(), 0);
    }

    // Regression: pressing Left immediately after moving past leading `\t` must not underflow.
    let mut tab_app = test_app("\tfoo");
    tab_app.active_document_mut().mode = Mode::Insert;
    press(&mut tab_app, KeyCode::Right);
    assert_eq!(tab_app.active_viewport().cursor_index(), 1);
    assert_eq!(tab_app.active_viewport().row_number(), 0);
    press(&mut tab_app, KeyCode::Left);
    assert_eq!(tab_app.active_viewport().cursor_index(), 0);
    assert_eq!(tab_app.active_viewport().row_number(), 0);

    // Regression: pressing Right at `\t\n` steps past `\t` before crossing `\n`.
    let mut tab_nl = test_app("\t\n");
    tab_nl.active_document_mut().mode = Mode::Insert;
    press(&mut tab_nl, KeyCode::Right);
    assert_eq!(tab_nl.active_viewport().cursor_index(), 1);
    assert_eq!(tab_nl.active_document().current_hard_line(), 0);
    press(&mut tab_nl, KeyCode::Right);
    assert_eq!(tab_nl.active_viewport().cursor_index(), 2);
    assert_eq!(tab_nl.active_document().current_hard_line(), 1);
}

#[test]
fn ctrl_and_alt_modifiers_do_not_trigger_plain_char_bindings() {
    // Ctrl+c in Visual mode must NOT delete the selection or yank/change it.
    let mut visual_app = test_app("hello world");
    press(&mut visual_app, KeyCode::Char('v'));
    press(&mut visual_app, KeyCode::Char('l'));
    press_mod(&mut visual_app, KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(buffer_text(&visual_app), "hello world");
    assert!(matches!(visual_app.active_document().mode, Mode::Visual));

    // Ctrl+q and Alt+q in Normal mode must NOT quit.
    let mut normal_app = test_app("hello");
    press_mod(&mut normal_app, KeyCode::Char('q'), KeyModifiers::CONTROL);
    assert!(!normal_app.exit);
    press_mod(&mut normal_app, KeyCode::Char('q'), KeyModifiers::ALT);
    assert!(!normal_app.exit);
    assert!(matches!(normal_app.active_document().mode, Mode::Normal));

    // Plain `q` on clean buffer still quits.
    press(&mut normal_app, KeyCode::Char('q'));
    assert!(normal_app.exit);
}

#[test]
fn normal_undo_and_redo_clamp_cursor_off_newline() {
    let mut app = test_app("ab\ncd");
    app.set_fs(crate::fs::MemoryFs::new());
    // Insert at end of line 0 (byte offset 2, right before '\n').
    app.active_viewport_mut().set_cursor_index(2);
    app.insert(2, "XYZ");
    assert_eq!(buffer_text(&app), "abXYZ\ncd");
    assert_eq!(app.active_viewport().cursor_index(), 5);

    // Undo restores cursor to byte 2 ('\n'), so Normal-mode undo must clamp it onto 'b' (byte 1).
    press(&mut app, KeyCode::Char('u'));
    assert_eq!(buffer_text(&app), "ab\ncd");
    assert_eq!(app.active_viewport().cursor_index(), 1);

    // Redo restores cursor to byte 5 ('\n'), so Normal-mode Ctrl+r must clamp it onto 'Z' (byte 4).
    press_mod(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
    assert_eq!(buffer_text(&app), "abXYZ\ncd");
    assert_eq!(app.active_viewport().cursor_index(), 4);
}

#[test]
fn normal_and_visual_undo_redo_sync_lsp_and_autosave() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let file_path = Path::new("/ws/sample.rs");
    mem.add_file(file_path, "fn main() {}\n");

    let (lsp_tx, lsp_rx) = mpsc::channel();
    let (_ui_tx, ui_rx) = mpsc::channel();
    let mut app = App::with_viewport(
        "fn main() {}\n",
        80,
        24,
        false,
        file_path.to_string_lossy().to_string(),
        ui_rx,
    );
    app.set_fs(mem);
    app.lsp.attach_channel_for_test(lsp_tx);
    app.active_document_mut()
        .lsp
        .set_open_for_test(path_to_uri(file_path).unwrap(), 0);
    app.active_document_mut().compute_line_starts_with_no_wrap();

    // Make an edit, drain pending notifications, then press `u` in Normal mode.
    app.insert(0, "// hi\n");
    let _ = drain_lsp_notifications(&lsp_rx);
    press(&mut app, KeyCode::Char('u'));
    assert!(!app.active_document().is_dirty());
    assert_eq!(app.fs.read_to_string(file_path).unwrap(), "fn main() {}\n");
    let undo_notifs = drain_lsp_notifications(&lsp_rx);
    let undo_methods: Vec<&str> = undo_notifs.iter().map(|n| n.method.as_str()).collect();
    assert_eq!(
        undo_methods,
        vec!["textDocument/didChange", "textDocument/didSave"]
    );
    let undo_change = &undo_notifs[0].params["contentChanges"][0];
    assert_eq!(
        undo_change["range"],
        serde_json::json!({
            "start": { "line": 0, "character": 0 },
            "end": { "line": 1, "character": 0 },
        })
    );
    assert_eq!(undo_change["text"], "");

    // Press `Ctrl-r` in Normal mode -> sends incremental didChange + saves + sends didSave.
    press_mod(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
    assert!(!app.active_document().is_dirty());
    assert_eq!(
        app.fs.read_to_string(file_path).unwrap(),
        "// hi\nfn main() {}\n"
    );
    let redo_notifs = drain_lsp_notifications(&lsp_rx);
    let redo_methods: Vec<&str> = redo_notifs.iter().map(|n| n.method.as_str()).collect();
    assert_eq!(
        redo_methods,
        vec!["textDocument/didChange", "textDocument/didSave"]
    );
    let redo_change = &redo_notifs[0].params["contentChanges"][0];
    assert_eq!(
        redo_change["range"],
        serde_json::json!({
            "start": { "line": 0, "character": 0 },
            "end": { "line": 0, "character": 0 },
        })
    );
    assert_eq!(redo_change["text"], "// hi\n");

    // Undo again, enter Visual mode, press `Ctrl-r` -> sends incremental didChange + saves + sends didSave.
    press(&mut app, KeyCode::Char('u'));
    let _ = drain_lsp_notifications(&lsp_rx);
    press(&mut app, KeyCode::Char('v'));
    press_mod(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
    assert!(matches!(app.active_document().mode, Mode::Normal));
    assert!(!app.active_document().is_dirty());
    assert_eq!(
        app.fs.read_to_string(file_path).unwrap(),
        "// hi\nfn main() {}\n"
    );
    let visual_redo_notifs = drain_lsp_notifications(&lsp_rx);
    let visual_redo_methods: Vec<&str> = visual_redo_notifs
        .iter()
        .map(|n| n.method.as_str())
        .collect();
    assert_eq!(
        visual_redo_methods,
        vec!["textDocument/didChange", "textDocument/didSave"]
    );
    let visual_redo_change = &visual_redo_notifs[0].params["contentChanges"][0];
    assert_eq!(
        visual_redo_change["range"],
        serde_json::json!({
            "start": { "line": 0, "character": 0 },
            "end": { "line": 0, "character": 0 },
        })
    );
    assert_eq!(visual_redo_change["text"], "// hi\n");
}

#[test]
fn normal_dd_and_p_sync_lsp_and_autosave() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    let file_path = Path::new("/ws/sample.rs");
    mem.add_file(file_path, "fn main() {\n    let bad\n}\n");

    let (lsp_tx, lsp_rx) = mpsc::channel();
    let (_ui_tx, ui_rx) = mpsc::channel();
    let mut app = App::with_viewport(
        "fn main() {\n    let bad\n}\n",
        80,
        24,
        false,
        file_path.to_string_lossy().to_string(),
        ui_rx,
    );
    app.set_fs(mem);
    app.lsp.attach_channel_for_test(lsp_tx);
    app.active_document_mut()
        .lsp
        .set_open_for_test(path_to_uri(file_path).unwrap(), 0);
    app.active_document_mut().compute_line_starts_with_no_wrap();

    // Move to line 1 (`let bad`) and delete it with `dd`: must autosave + emit didChange & didSave.
    press(&mut app, KeyCode::Char('j'));
    type_chars(&mut app, "dd");
    assert!(!app.active_document().is_dirty());
    assert_eq!(
        app.fs.read_to_string(file_path).unwrap(),
        "fn main() {\n}\n"
    );
    let dd_methods: Vec<String> = drain_lsp_notifications(&lsp_rx)
        .into_iter()
        .map(|n| n.method)
        .collect();
    assert_eq!(
        dd_methods,
        vec!["textDocument/didChange", "textDocument/didSave"]
    );

    // Paste with `p`: must autosave + emit didChange & didSave.
    press(&mut app, KeyCode::Char('k'));
    press(&mut app, KeyCode::Char('p'));
    assert!(!app.active_document().is_dirty());
    assert_eq!(
        app.fs.read_to_string(file_path).unwrap(),
        "fn main() {\n    let bad\n}\n"
    );
    let paste_methods: Vec<String> = drain_lsp_notifications(&lsp_rx)
        .into_iter()
        .map(|n| n.method)
        .collect();
    assert_eq!(
        paste_methods,
        vec!["textDocument/didChange", "textDocument/didSave"]
    );
}

#[test]
fn unified_keymap_handles_find_space_g_k_and_gg_gd_gt() {
    let mut app = test_app("ab gK line0\nline1\nline2\nline3\n");
    // `f ` finds the space instead of entering Leader.
    press(&mut app, KeyCode::Char('f'));
    press(&mut app, KeyCode::Char(' '));
    assert_eq!(app.active_viewport().cursor_index(), 2);
    assert!(app.active_document().input.pending_operator().is_none());

    // `fg` finds 'g' instead of entering Goto.
    press(&mut app, KeyCode::Char('f'));
    press(&mut app, KeyCode::Char('g'));
    assert_eq!(app.active_viewport().cursor_index(), 3);
    assert!(app.active_document().input.pending_operator().is_none());

    // `fK` finds 'K' instead of triggering hover.
    press(&mut app, KeyCode::Char('f'));
    press(&mut app, KeyCode::Char('K'));
    assert_eq!(app.active_viewport().cursor_index(), 4);
    assert!(app.active_document().hover_popup.is_none());

    // `3gg` jumps to line 3 (0-indexed line 2); `gg` returns to line 0.
    press(&mut app, KeyCode::Char('3'));
    press(&mut app, KeyCode::Char('g'));
    assert_eq!(
        app.active_document().input.pending_operator(),
        Some(input::PendingOperator::Goto { count: Some(3) })
    );
    press(&mut app, KeyCode::Char('g'));
    assert_eq!(app.active_document().current_hard_line(), 2);
    press(&mut app, KeyCode::Char('g'));
    press(&mut app, KeyCode::Char('g'));
    assert_eq!(app.active_document().current_hard_line(), 0);

    // `gd` invokes definition request (and reports unsupported capability when disabled).
    let (lsp_tx, _lsp_rx) = mpsc::channel();
    app.lsp.attach_channel_for_test(lsp_tx);
    app.active_document_mut().lsp.set_open_for_test(
        path_to_uri(&std::env::temp_dir().join("test.txt")).unwrap(),
        0,
    );
    app.lsp.set_capabilities_for_test(ServerCapabilities {
        definition_provider: Some(DefinitionProvider::Bool(false)),
        ..Default::default()
    });
    press(&mut app, KeyCode::Char('g'));
    press(&mut app, KeyCode::Char('d'));
    assert_eq!(
        app.active_document()
            .lsp_status_message
            .as_ref()
            .map(|(m, _)| m.as_str()),
        Some("Definition not supported by server")
    );

    // `gt` cycles to the next tab.
    let second_doc = EditorDocument::new(
        Buffer::editable("second.txt".to_string(), "two\n"),
        "two\n",
        80,
        24,
        false,
        "second.txt".to_string(),
    );
    app.editor_mut().unwrap().push(second_doc);
    assert_eq!(app.editor().unwrap().active_index(), 0);
    press(&mut app, KeyCode::Char('g'));
    press(&mut app, KeyCode::Char('t'));
    assert_eq!(app.editor().unwrap().active_index(), 1);
}

fn type_chars(app: &mut App, text: &str) {
    for ch in text.chars() {
        press(app, KeyCode::Char(ch));
    }
}

#[test]
fn editor_shared_search_keymap_and_visual_yank() {
    let mut search = test_app("one two one two");
    press(&mut search, KeyCode::Char('/'));
    type_chars(&mut search, "one");
    press(&mut search, KeyCode::Enter);
    assert_eq!(search.active_viewport().cursor_index(), 8);
    press(&mut search, KeyCode::Char('n'));
    assert_eq!(search.active_viewport().cursor_index(), 0);
    press(&mut search, KeyCode::Char('N'));
    assert_eq!(search.active_viewport().cursor_index(), 8);

    let mut visual = test_app("abcdef");
    press(&mut visual, KeyCode::Char('v'));
    assert!(matches!(visual.active_document().mode, Mode::Visual));
    type_chars(&mut visual, "2l");
    assert_eq!(visual.active_viewport().cursor_index(), 2);
    press(&mut visual, KeyCode::Char('y'));
    assert!(matches!(visual.active_document().mode, Mode::Normal));
    assert_eq!(visual.active_document().yank_buffer, "abc");
    assert!(!visual.active_document().yank_is_linewise);
}

#[test]
fn normal_mode_empty_line_navigation_and_insert_stays_on_empty_line() {
    let mut app = test_app("abc\n\ndef");
    press(&mut app, KeyCode::Char('j'));
    assert_eq!(app.active_viewport().cursor_index(), 4);
    assert_eq!(app.active_document().current_hard_line(), 1);

    for key in ['0', '$', '^'] {
        press(&mut app, KeyCode::Char(key));
        assert_eq!(
            app.active_viewport().cursor_index(),
            4,
            "pressing '{key}' on empty line must not advance past '\\n'"
        );
        assert_eq!(app.active_document().current_hard_line(), 1);
    }

    press(&mut app, KeyCode::Char('i'));
    press(&mut app, KeyCode::Char('X'));
    assert_eq!(buffer_text(&app), "abc\nX\ndef");
    assert_eq!(app.active_viewport().cursor_index(), 5);

    let mut crlf = test_app("abc\r\n\r\ndef");
    press(&mut crlf, KeyCode::Char('j'));
    assert_eq!(crlf.active_viewport().cursor_index(), 5);
    press(&mut crlf, KeyCode::Char('$'));
    assert_eq!(crlf.active_viewport().cursor_index(), 5);
    press(&mut crlf, KeyCode::Char('i'));
    press(&mut crlf, KeyCode::Char('Y'));
    assert_eq!(buffer_text(&crlf), "abc\r\nY\r\ndef");
}

#[test]
fn enter_and_open_line_at_bottom_row_preserve_hard_line_queried_invariant() {
    let mut content = String::new();
    for i in 0..50 {
        let _ = writeln!(content, "line-{i:02}");
    }
    let mut app = test_app(&content);

    for _ in 0..23 {
        press(&mut app, KeyCode::Char('j'));
    }
    assert_eq!(app.active_document().current_hard_line(), 23);
    assert_eq!(app.active_viewport().row_number(), 23);

    press(&mut app, KeyCode::Char('o'));
    assert_eq!(app.active_document().current_hard_line(), 24);
    assert_eq!(app.active_viewport().row_number(), 0);

    let vp = app.active_viewport();
    let remaining_render = vp
        .render_lines()
        .len()
        .saturating_sub(vp.top_visible_line().pos_into_render_lines);
    assert!(
        remaining_render >= vp.height(),
        "expected viewport to be filled below row 0, got only {remaining_render} rows"
    );
    let top_hard = vp.top_visible_line().hard_line_info.hard_line_no;
    assert_eq!(top_hard, 24);
    assert_eq!(top_hard + vp.no_of_hard_lines_queried(), 49);

    app.set_fs(crate::fs::MemoryFs::new());
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Char('j'));
    assert_eq!(app.active_document().current_hard_line(), 25);
    let (_, line_text, _) = app.current_line_parts();
    assert_eq!(line_text, "line-24\n");

    let mut app2 = test_app(&content);
    for _ in 0..23 {
        press(&mut app2, KeyCode::Char('j'));
    }
    press(&mut app2, KeyCode::Char('$'));
    press(&mut app2, KeyCode::Char('a'));
    press(&mut app2, KeyCode::Enter);
    assert_eq!(app2.active_document().current_hard_line(), 24);
    press(&mut app2, KeyCode::Down);
    assert_eq!(app2.active_document().current_hard_line(), 25);
    let (_, line_text2, _) = app2.current_line_parts();
    assert_eq!(line_text2, "line-24\n");
}

#[test]
fn paste_yank_handles_last_line_linewise_and_empty_line_charwise() {
    let mut app = test_app("first\nsecond");
    press(&mut app, KeyCode::Char('j'));
    type_chars(&mut app, "yy");
    press(&mut app, KeyCode::Char('p'));
    assert_eq!(buffer_text(&app), "first\nsecond\nsecond");
    assert_eq!(app.active_document().current_hard_line(), 2);
    assert_eq!(app.active_viewport().cursor_index(), 13);

    let mut many = String::new();
    for i in 0..12 {
        let _ = writeln!(many, "row{i:02}");
    }
    let (_tx, rx) = mpsc::channel();
    let mut scroll_app = App::with_viewport(&many, 40, 5, false, "scroll.txt".to_string(), rx);
    scroll_app.set_fs(crate::fs::MemoryFs::new());
    scroll_app
        .active_document_mut()
        .compute_line_starts_with_no_wrap();
    type_chars(&mut scroll_app, "yy");
    for _ in 0..4 {
        press(&mut scroll_app, KeyCode::Char('j'));
    }
    assert_eq!(scroll_app.active_document().current_hard_line(), 4);
    press(&mut scroll_app, KeyCode::Char('p'));
    assert_eq!(scroll_app.active_document().current_hard_line(), 5);
    let (_, pasted_line, rel) = scroll_app.current_line_parts();
    assert_eq!(pasted_line, "row00\n");
    assert_eq!(rel, 0);

    let mut empty_app = test_app("abc\n\ndef");
    press(&mut empty_app, KeyCode::Char('v'));
    press(&mut empty_app, KeyCode::Char('y'));
    assert_eq!(empty_app.active_document().yank_buffer, "a");
    assert!(!empty_app.active_document().yank_is_linewise);
    press(&mut empty_app, KeyCode::Char('j'));
    assert_eq!(empty_app.active_viewport().cursor_index(), 4);
    press(&mut empty_app, KeyCode::Char('p'));
    assert_eq!(buffer_text(&empty_app), "abc\na\ndef");
    assert_eq!(empty_app.active_document().current_hard_line(), 1);
    assert_eq!(empty_app.active_viewport().cursor_index(), 4);

    let mut crlf_app = test_app("abc\r\n\r\ndef");
    press(&mut crlf_app, KeyCode::Char('v'));
    press(&mut crlf_app, KeyCode::Char('y'));
    press(&mut crlf_app, KeyCode::Char('j'));
    assert_eq!(crlf_app.active_viewport().cursor_index(), 5);
    press(&mut crlf_app, KeyCode::Char('p'));
    assert_eq!(buffer_text(&crlf_app), "abc\r\na\r\ndef");
    assert_eq!(crlf_app.active_document().current_hard_line(), 1);
    assert_eq!(crlf_app.active_viewport().cursor_index(), 5);
}

#[test]
fn paste_yank_preserves_yank_buffer_without_cloning() {
    let mut linewise = test_app("alpha\nbeta");
    type_chars(&mut linewise, "yy");
    press(&mut linewise, KeyCode::Char('p'));
    assert_eq!(linewise.active_document().yank_buffer, "alpha\n");
    assert_eq!(buffer_text(&linewise), "alpha\nalpha\nbeta");

    let mut last_line = test_app("alpha\nbeta");
    press(&mut last_line, KeyCode::Char('j'));
    type_chars(&mut last_line, "yy");
    press(&mut last_line, KeyCode::Char('p'));
    assert_eq!(last_line.active_document().yank_buffer, "beta\n");
    assert_eq!(buffer_text(&last_line), "alpha\nbeta\nbeta");

    let mut charwise = test_app("abc");
    press(&mut charwise, KeyCode::Char('v'));
    press(&mut charwise, KeyCode::Char('y'));
    press(&mut charwise, KeyCode::Char('p'));
    assert_eq!(charwise.active_document().yank_buffer, "a");
    assert_eq!(buffer_text(&charwise), "aabc");
}

#[test]
fn delete_last_line_in_crlf_file_removes_preceding_crlf() {
    let mut app = test_app("first\r\nsecond");
    press(&mut app, KeyCode::Char('j'));
    type_chars(&mut app, "dd");
    assert_eq!(buffer_text(&app), "first");
    assert_eq!(app.active_document().yank_buffer, "second\n");
    assert!(app.active_document().yank_is_linewise);
}

#[test]
fn delete_last_line_after_empty_preceding_line_handles_crlf_and_lf_cleanly() {
    // Multi-line CRLF file where the line before the last line is empty.
    let mut app = test_app("first\r\n\r\nlast");
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Char('j'));
    type_chars(&mut app, "dd");
    assert_eq!(buffer_text(&app), "first\r\n");
    assert_eq!(app.active_document().yank_buffer, "last\n");
    assert!(app.active_document().yank_is_linewise);

    // Two-line CRLF file where line 0 is empty (`\r\n` at byte 0..2).
    let mut leading_empty_crlf = test_app("\r\nlast");
    press(&mut leading_empty_crlf, KeyCode::Char('j'));
    type_chars(&mut leading_empty_crlf, "dd");
    assert_eq!(buffer_text(&leading_empty_crlf), "");
    assert_eq!(leading_empty_crlf.active_document().yank_buffer, "last\n");
    assert!(leading_empty_crlf.active_document().yank_is_linewise);
    assert_eq!(leading_empty_crlf.active_viewport().cursor_index(), 0);

    // Two-line LF file where line 0 is empty (`\n` at byte 0) exercises the
    // `checked_sub(1) == None` boundary without underflow.
    let mut leading_empty_lf = test_app("\nlast");
    press(&mut leading_empty_lf, KeyCode::Char('j'));
    type_chars(&mut leading_empty_lf, "dd");
    assert_eq!(buffer_text(&leading_empty_lf), "");
    assert_eq!(leading_empty_lf.active_document().yank_buffer, "last\n");
    assert!(leading_empty_lf.active_document().yank_is_linewise);
    assert_eq!(leading_empty_lf.active_viewport().cursor_index(), 0);
}

#[test]
fn accepting_function_snippet_inserts_parens_and_places_cursor_by_arguments() {
    use gen_lsp_types::{
        CompletionItemKind, CompletionItemTextEdit, InsertTextFormat, Position as LspPosition,
        Range as LspRange, TextEdit,
    };

    // 1. 0-arg function (`new()$0`): inserts `new()` with cursor after `)`.
    let source = "fn main() {\n    let s = String::ne\n}\n";
    let mut app = test_app(source);
    app.active_document_mut().mode = Mode::Insert;
    let cursor = source.find("String::ne").unwrap() + "String::ne".len();
    app.active_viewport_mut().set_cursor_index(cursor);
    app.active_document_mut()
        .completion
        .open_for_test(vec![CompletionItem {
            label: "new()".to_string(),
            kind: Some(CompletionItemKind::Function),
            insert_text_format: Some(InsertTextFormat::Snippet),
            text_edit: Some(CompletionItemTextEdit::TextEdit(TextEdit::new(
                LspRange::new(LspPosition::new(1, 20), LspPosition::new(1, 22)),
                "new()$0".to_string(),
            ))),
            ..Default::default()
        }]);
    app.accept_selected_completion();
    let expected = "fn main() {\n    let s = String::new()\n}\n";
    assert_eq!(buffer_text(&app), expected);
    assert_eq!(
        app.active_viewport().cursor_index(),
        expected.find("new()").unwrap() + "new()".len()
    );

    // 2. Function needing arguments (`with_capacity($0)`): inserts `with_capacity()`
    //    with cursor inside `()`, and immediate typing + overtyping `)` works smoothly.
    let source = "fn main() {\n    let s = String::wi\n}\n";
    let mut app = test_app(source);
    app.active_document_mut().mode = Mode::Insert;
    let cursor = source.find("String::wi").unwrap() + "String::wi".len();
    app.active_viewport_mut().set_cursor_index(cursor);
    app.active_document_mut()
        .completion
        .open_for_test(vec![CompletionItem {
            label: "with_capacity(…)".to_string(),
            kind: Some(CompletionItemKind::Function),
            insert_text_format: Some(InsertTextFormat::Snippet),
            text_edit: Some(CompletionItemTextEdit::TextEdit(TextEdit::new(
                LspRange::new(LspPosition::new(1, 20), LspPosition::new(1, 22)),
                "with_capacity($0)".to_string(),
            ))),
            ..Default::default()
        }]);
    app.accept_selected_completion();
    let expected = "fn main() {\n    let s = String::with_capacity()\n}\n";
    assert_eq!(buffer_text(&app), expected);
    assert_eq!(
        app.active_viewport().cursor_index(),
        expected.find("with_capacity(").unwrap() + "with_capacity(".len()
    );
    // Typing `16)` inserts `16` inside `()` and overtypes the closing `)`.
    type_chars(&mut app, "16);");
    assert_eq!(
        buffer_text(&app),
        "fn main() {\n    let s = String::with_capacity(16);\n}\n"
    );

    // 3. gopls-style `${1:}` and clangd-style `${1:int x}` both place cursor inside `()`.
    for snippet in ["one(${1:})", "one(${1:int x})"] {
        let src = "fn main() {\n    on\n}\n";
        let mut app = test_app(src);
        app.active_document_mut().mode = Mode::Insert;
        let cur = src.find("on").unwrap() + 2;
        app.active_viewport_mut().set_cursor_index(cur);
        app.active_document_mut()
            .completion
            .open_for_test(vec![CompletionItem {
                label: "one".to_string(),
                kind: Some(CompletionItemKind::Function),
                insert_text_format: Some(InsertTextFormat::Snippet),
                insert_text: Some(snippet.to_string()),
                ..Default::default()
            }]);
        app.accept_selected_completion();
        let want = "fn main() {\n    one()\n}\n";
        assert_eq!(buffer_text(&app), want, "snippet {snippet:?}");
        assert_eq!(
            app.active_viewport().cursor_index(),
            want.find("one(").unwrap() + "one(".len(),
            "snippet {snippet:?}"
        );
    }
}

#[test]
fn accepting_function_snippet_with_auto_import_keeps_cursor_inside_parens_and_undoes() {
    use gen_lsp_types::{
        CompletionItemKind, CompletionItemTextEdit, InsertTextFormat, Position as LspPosition,
        Range as LspRange, TextEdit,
    };

    let source = "use std::fs;\n\nfn main() {\n    read\n}\n";
    let mut app = test_app(source);
    app.active_document_mut().mode = Mode::Insert;
    let read_end = source.find("    read").unwrap() + "    read".len();
    app.active_viewport_mut().set_cursor_index(read_end);
    app.active_document_mut()
        .completion
        .open_for_test(vec![CompletionItem {
            label: "read_to_string(…)".to_string(),
            kind: Some(CompletionItemKind::Function),
            insert_text_format: Some(InsertTextFormat::Snippet),
            text_edit: Some(CompletionItemTextEdit::TextEdit(TextEdit::new(
                LspRange::new(LspPosition::new(3, 4), LspPosition::new(3, 8)),
                "read_to_string($0)".to_string(),
            ))),
            additional_text_edits: Some(vec![TextEdit::new(
                LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 0)),
                "use std::io::Read;\n".to_string(),
            )]),
            ..Default::default()
        }]);

    app.accept_selected_completion();
    let expected = "use std::io::Read;\nuse std::fs;\n\nfn main() {\n    read_to_string()\n}\n";
    assert_eq!(buffer_text(&app), expected);
    assert_eq!(
        app.active_viewport().cursor_index(),
        expected.find("read_to_string(").unwrap() + "read_to_string(".len()
    );

    // Undo reverts both the function snippet and the auto-import atomically.
    app.undo();
    assert_eq!(buffer_text(&app), source);
    assert_eq!(app.active_viewport().cursor_index(), read_end);
}

#[test]
fn accepting_multiline_snippet_indents_continuation_lines_and_positions_cursor() {
    use gen_lsp_types::{
        CompletionItemKind, CompletionItemTextEdit, InsertTextFormat, Position as LspPosition,
        Range as LspRange, TextEdit,
    };

    let source = "fn main() {\n    lo\n}\n";
    let mut app = test_app(source);
    app.active_document_mut().mode = Mode::Insert;
    let cur = source.find("lo").unwrap() + 2;
    app.active_viewport_mut().set_cursor_index(cur);
    app.active_document_mut()
        .completion
        .open_for_test(vec![CompletionItem {
            label: "loop".to_string(),
            kind: Some(CompletionItemKind::Keyword),
            insert_text_format: Some(InsertTextFormat::Snippet),
            text_edit: Some(CompletionItemTextEdit::TextEdit(TextEdit::new(
                LspRange::new(LspPosition::new(1, 4), LspPosition::new(1, 6)),
                "loop {\n    $0\n}".to_string(),
            ))),
            ..Default::default()
        }]);

    app.accept_selected_completion();
    let expected = "fn main() {\n    loop {\n        \n    }\n}\n";
    assert_eq!(buffer_text(&app), expected);
    assert_eq!(
        app.active_viewport().cursor_index(),
        expected.find("        \n").unwrap() + "        ".len()
    );
}

#[test]
fn yank_and_delete_operations_write_to_system_clipboard() {
    let clip = crate::clipboard::MemoryClipboard::new();
    let mut app = test_app("alpha\nbeta\ngamma\ndelta\nepsilon\n");
    app.set_clipboard(clip.clone());

    // yy writes linewise yank to the system clipboard.
    type_chars(&mut app, "yy");
    assert_eq!(clip.contents().as_deref(), Some("alpha\n"));

    // dd writes the deleted line to the system clipboard.
    press(&mut app, KeyCode::Char('j'));
    type_chars(&mut app, "dd");
    assert_eq!(clip.contents().as_deref(), Some("beta\n"));

    // Visual y writes selection to the system clipboard.
    press(&mut app, KeyCode::Char('v'));
    type_chars(&mut app, "2l");
    press(&mut app, KeyCode::Char('y'));
    assert_eq!(clip.contents().as_deref(), Some("gam"));

    // Visual d writes deleted selection to the system clipboard.
    press(&mut app, KeyCode::Char('0'));
    press(&mut app, KeyCode::Char('v'));
    press(&mut app, KeyCode::Char('l'));
    press(&mut app, KeyCode::Char('d'));
    assert_eq!(clip.contents().as_deref(), Some("ga"));

    // Visual c writes changed selection to the system clipboard.
    press(&mut app, KeyCode::Char('v'));
    press(&mut app, KeyCode::Char('l'));
    press(&mut app, KeyCode::Char('c'));
    assert_eq!(clip.contents().as_deref(), Some("mm"));
    press(&mut app, KeyCode::Esc);

    // Visual Backspace writes deleted selection to the system clipboard.
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Char('0'));
    press(&mut app, KeyCode::Char('v'));
    press(&mut app, KeyCode::Char('l'));
    press(&mut app, KeyCode::Backspace);
    assert_eq!(clip.contents().as_deref(), Some("de"));

    assert_eq!(
        clip.write_history(),
        vec!["alpha\n", "beta\n", "gam", "ga", "mm", "de"]
    );
}

#[test]
fn floating_pane_and_completion_docs_yank_write_to_system_clipboard() {
    let clip = crate::clipboard::MemoryClipboard::new();
    let mut app = test_app("fn main() {}\n");
    app.set_clipboard(clip.clone());

    // Hover popup visual yank writes to system clipboard.
    app.active_document_mut().hover_popup = Some(FloatingPane::new_read_only(
        "Hover",
        crate::text::ReadOnlyText::new("hover_token\n"),
        20,
        3,
        true,
    ));
    press(&mut app, KeyCode::Char('v'));
    type_chars(&mut app, "4l");
    press(&mut app, KeyCode::Char('y'));
    assert_eq!(clip.contents().as_deref(), Some("hover"));
    press(&mut app, KeyCode::Esc);

    // Completion docs visual yank writes to system clipboard.
    app.active_document_mut().mode = Mode::Insert;
    app.active_document_mut()
        .completion
        .open_configured_for_test(
            vec![CompletionItem {
                label: "demo".to_string(),
                documentation: Some(Documentation::String("doc_sample\n".to_string())),
                ..Default::default()
            }],
            0,
            false,
            false,
            FloatingPane::new_read_only(
                "Docs",
                crate::text::ReadOnlyText::new("doc_sample\n"),
                20,
                3,
                true,
            ),
        );
    press(&mut app, KeyCode::F(2));
    press(&mut app, KeyCode::Char('G'));
    press(&mut app, KeyCode::Char('v'));
    type_chars(&mut app, "2l");
    press(&mut app, KeyCode::Char('y'));
    assert_eq!(clip.contents().as_deref(), Some("doc"));
}

#[test]
fn normal_paste_reads_external_clipboard_and_preserves_editor_yank_style() {
    let clip = crate::clipboard::MemoryClipboard::new();
    let mut app = test_app("abc\ndef\n");
    app.set_clipboard(clip.clone());

    // External charwise text (no trailing newline) inserts after cursor.
    clip.set_contents("XYZ");
    press(&mut app, KeyCode::Char('p'));
    assert_eq!(buffer_text(&app), "aXYZbc\ndef\n");

    // External CRLF text ending with newline normalizes and pastes linewise.
    clip.set_contents("inserted\r\n");
    press(&mut app, KeyCode::Char('p'));
    assert_eq!(buffer_text(&app), "aXYZbc\ninserted\ndef\n");

    // Charwise visual yank that ends with a newline stays charwise on paste.
    let mut char_nl = test_app("hi\n\nxy");
    let clip2 = crate::clipboard::MemoryClipboard::new();
    char_nl.set_clipboard(clip2.clone());
    press(&mut char_nl, KeyCode::Char('v'));
    press(&mut char_nl, KeyCode::Char('j'));
    press(&mut char_nl, KeyCode::Char('y'));
    assert_eq!(clip2.contents().as_deref(), Some("hi\n\n"));
    press(&mut char_nl, KeyCode::Char('j'));
    press(&mut char_nl, KeyCode::Char('p'));
    assert_eq!(buffer_text(&char_nl), "hi\n\nxhi\n\ny");
}

#[test]
fn clipboard_failure_falls_back_to_internal_yank_and_warns_user() {
    let clip = crate::clipboard::MemoryClipboard::new();
    clip.fail_writes("no display");
    clip.fail_reads("no display");

    let mut app = test_app("first\nsecond\n");
    app.set_clipboard(clip);

    // Failed clipboard write warns but still populates the internal yank buffer.
    type_chars(&mut app, "yy");
    assert_eq!(app.active_document().yank_buffer, "first\n");
    assert!(matches!(
        app.active_document().lsp_status_message,
        Some((ref msg, MessageType::Warning)) if msg.contains("Clipboard unavailable")
    ));

    // Failed clipboard read still pastes cleanly from the internal yank buffer.
    press(&mut app, KeyCode::Char('p'));
    assert_eq!(buffer_text(&app), "first\nfirst\nsecond\n");

    // Failed clipboard read with no internal yank surfaces a warning.
    let failing_empty = crate::clipboard::MemoryClipboard::new();
    failing_empty.fail_reads("no display");
    let mut empty_app = test_app("only\n");
    empty_app.set_clipboard(failing_empty);
    press(&mut empty_app, KeyCode::Char('p'));
    assert_eq!(buffer_text(&empty_app), "only\n");
    assert!(matches!(
        empty_app.active_document().lsp_status_message,
        Some((ref msg, MessageType::Warning)) if msg.contains("Clipboard unavailable")
    ));
}

#[test]
fn yank_in_one_tab_pastes_linewise_in_another_tab() {
    let mem = crate::fs::MemoryFs::with_cwd("/ws");
    mem.add_file("/ws/a.txt", "from_a\nother\n");
    mem.add_file("/ws/b.txt", "in_b\n");
    let clip = crate::clipboard::MemoryClipboard::new();

    let (_tx, rx) = mpsc::channel();
    let mut app = App::with_viewport(
        "from_a\nother\n",
        80,
        24,
        false,
        "/ws/a.txt".to_string(),
        rx,
    );
    app.set_fs(mem);
    app.set_clipboard(clip.clone());
    app.active_document_mut().compute_line_starts_with_no_wrap();

    app.open_file_in_tab("/ws/b.txt", OpenMode::ExistingOnly)
        .expect("open second tab");
    app.switch_tab(0);

    type_chars(&mut app, "yy");
    assert_eq!(clip.contents().as_deref(), Some("from_a\n"));

    app.switch_tab(1);
    press(&mut app, KeyCode::Char('p'));
    assert_eq!(buffer_text(&app), "in_b\nfrom_a\n");

    // Even if clipboard reads fail (e.g. write-only OSC 52), cross-tab paste falls back to last_yank.
    clip.fail_reads("write-only");
    press(&mut app, KeyCode::Char('p'));
    assert_eq!(buffer_text(&app), "in_b\nfrom_a\nfrom_a\n");
}

#[test]
fn visual_paste_replaces_selection_from_system_clipboard_without_clobbering_it() {
    let clip = crate::clipboard::MemoryClipboard::new();
    let mut app = test_app("hello world and earth!\n");
    app.set_clipboard(clip.clone());
    clip.set_contents("Mars");

    // Highlight "world" forward and press `p`.
    press(&mut app, KeyCode::Char('w'));
    press(&mut app, KeyCode::Char('v'));
    press(&mut app, KeyCode::Char('e'));
    press(&mut app, KeyCode::Char('p'));
    assert!(matches!(app.active_document().mode, Mode::Normal));
    assert_eq!(app.active_viewport().visual_anchor(), None);
    assert_eq!(buffer_text(&app), "hello Mars and earth!\n");
    assert_eq!(
        clip.contents().as_deref(),
        Some("Mars"),
        "visual paste must not clobber the system clipboard"
    );

    // Highlight "earth" in reverse and press `P` to reuse the same clipboard content.
    press(&mut app, KeyCode::Char('$'));
    press(&mut app, KeyCode::Char('h'));
    press(&mut app, KeyCode::Char('v'));
    press(&mut app, KeyCode::Char('b'));
    press(&mut app, KeyCode::Char('P'));
    assert!(matches!(app.active_document().mode, Mode::Normal));
    assert_eq!(buffer_text(&app), "hello Mars and Mars!\n");

    // Single undo reverts the visual paste atomically.
    press(&mut app, KeyCode::Char('u'));
    assert_eq!(buffer_text(&app), "hello Mars and earth!\n");

    // External CRLF multiline clipboard content normalizes cleanly when replacing a selection.
    clip.set_contents("alpha\r\nbeta");
    press(&mut app, KeyCode::Char('0'));
    press(&mut app, KeyCode::Char('v'));
    press(&mut app, KeyCode::Char('e'));
    press(&mut app, KeyCode::Char('p'));
    assert_eq!(buffer_text(&app), "alpha\nbeta Mars and earth!\n");
}

#[test]
fn visual_paste_handles_clipboard_failure_and_empty_clipboard_gracefully() {
    let clip = crate::clipboard::MemoryClipboard::new();
    clip.fail_reads("no display");

    // When clipboard fails and there is no internal yank, selection is preserved and warning shown.
    let mut app = test_app("keep me\n");
    app.set_clipboard(clip);
    press(&mut app, KeyCode::Char('v'));
    press(&mut app, KeyCode::Char('e'));
    press(&mut app, KeyCode::Char('p'));
    assert_eq!(buffer_text(&app), "keep me\n");
    assert!(matches!(app.active_document().mode, Mode::Visual));
    assert!(matches!(
        app.active_document().lsp_status_message,
        Some((ref msg, MessageType::Warning)) if msg.contains("Clipboard unavailable")
    ));

    // When an internal yank exists, visual paste falls back to it cleanly.
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Char('0'));
    press(&mut app, KeyCode::Char('v'));
    press(&mut app, KeyCode::Char('e'));
    press(&mut app, KeyCode::Char('y'));
    press(&mut app, KeyCode::Char('w'));
    press(&mut app, KeyCode::Char('v'));
    press(&mut app, KeyCode::Char('e'));
    press(&mut app, KeyCode::Char('p'));
    assert_eq!(buffer_text(&app), "keep keep\n");
    assert!(matches!(app.active_document().mode, Mode::Normal));
}
