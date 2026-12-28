use std::fmt::Write as _;
use std::hint::black_box;
use std::sync::mpsc;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend};

use super::*;
use crate::piece_tree::PieceTree;
use crate::syntax::SyntaxWindow;
use crate::text::SearchDirection;
use crate::view::CursorMode;

fn generate_rust_source(num_functions: usize) -> String {
    let mut s = String::with_capacity(num_functions * 220);
    for i in 0..num_functions {
        writeln!(
            s,
            "/// Documentation comment for function_{i}\n\
             pub fn function_{i}(alpha: usize, beta: &str) -> usize {{\n\
                 let mut total = alpha + {i};\n\
                 for idx in 0..beta.len() {{\n\
                     total = total.wrapping_add(idx * 3);\n\
                 }}\n\
                 total\n\
             }}\n"
        )
        .expect("writing to String cannot fail");
    }
    s
}

fn bench_op(label: &str, ops: usize, unit: &str, f: impl FnOnce()) {
    let t0 = Instant::now();
    f();
    let elapsed = t0.elapsed();
    let per_op_us = elapsed.as_secs_f64() * 1_000_000.0 / ops.max(1) as f64;
    println!(
        "{label:<33}{:>10.3} ms ({per_op_us:.2} us/{unit})",
        elapsed.as_secs_f64() * 1000.0,
    );
}

fn make_rust_app(source: &str, width: usize, height: usize, wrap: bool) -> App {
    let (_tx, rx) = mpsc::channel();
    let mut app = App::with_viewport(source, width, height, wrap, "src/bench.rs".to_string(), rx);
    if wrap {
        app.active_document_mut().compute_line_starts_with_wrap();
    } else {
        app.active_document_mut().compute_line_starts_with_no_wrap();
    }
    app
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[test]
#[ignore = "manual performance benchmark; run with `cargo test --release -- --ignored --nocapture`"]
fn run_perf_benchmarks() {
    // 2,000 functions = ~18,000 lines, ~440 KB of Rust code
    let source = generate_rust_source(2_000);
    println!(
        "\n=== tuixt Performance Benchmarks ({} lines, {} KB) ===",
        source.lines().count(),
        source.len() / 1024
    );

    // 1. Word motions ('w', 'b', 'e') in a large file
    {
        let mut app = make_rust_app(&source, 100, 40, true);
        let iters = 20;
        bench_op("word_motion (40x w/b):", iters * 2, "op", || {
            for _ in 0..iters {
                app.handle_key_event(key(KeyCode::Char('w')));
            }
            for _ in 0..iters {
                app.handle_key_event(key(KeyCode::Char('b')));
            }
            black_box(app.active_viewport().cursor_index());
        });
    }

    // 2. Find char ('f') on current line in a large file
    {
        let mut app = make_rust_app(&source, 100, 40, true);
        let iters = 20;
        bench_op("find_char (20x f+0):", iters, "op", || {
            for _ in 0..iters {
                app.apply_editor_motion(
                    Motion::FindChar {
                        ch: 'f',
                        forward: true,
                        till: false,
                    },
                    1,
                );
                app.apply_editor_motion(Motion::LineStart, 1);
            }
            black_box(app.active_viewport().cursor_index());
        });
    }

    // 3. Paragraph motion ('}' / '{') in a large file
    {
        let mut app = make_rust_app(&source, 100, 40, true);
        let iters = 20;
        bench_op("paragraph_motion (40x }/{):", iters * 2, "op", || {
            for _ in 0..iters {
                app.handle_key_event(key(KeyCode::Char('}')));
            }
            for _ in 0..iters {
                app.handle_key_event(key(KeyCode::Char('{')));
            }
            black_box(app.active_viewport().cursor_index());
        });
    }

    // 4. Search ('/function_1500') in a large file
    {
        let mut app = make_rust_app(&source, 100, 40, true);
        let iters = 10;
        bench_op("search (20x fwd/bwd):", iters * 2, "op", || {
            for _ in 0..iters {
                app.run_editor_search("function_1500", SearchDirection::Forward);
                app.run_editor_search("function_10", SearchDirection::Backward);
            }
            black_box(app.active_viewport().cursor_index());
        });
    }

    // 5. Full frame draw (with syntax highlighting + gutter + chrome)
    {
        let mut app = make_rust_app(&source, 120, 45, true);
        let mut terminal = Terminal::new(TestBackend::new(125, 50)).unwrap();
        // Warm cache once
        terminal.draw(|f| app.draw(f)).unwrap();
        let iters = 200;
        bench_op("draw_frame cached (200x):", iters, "frame", || {
            for _ in 0..iters {
                terminal.draw(|f| app.draw(f)).unwrap();
            }
            black_box(terminal.backend().buffer());
        });
    }

    // 6. Scroll down + draw frame (uncached syntax highlight query)
    {
        let mut app = make_rust_app(&source, 120, 45, true);
        let mut terminal = Terminal::new(TestBackend::new(125, 50)).unwrap();
        let iters = 100;
        bench_op("scroll_down+draw (100x j+draw):", iters, "frame", || {
            for _ in 0..iters {
                app.handle_key_event(key(KeyCode::Char('j')));
                terminal.draw(|f| app.draw(f)).unwrap();
            }
            black_box(terminal.backend().buffer());
        });
    }

    // 7. PageUp / PageDown scrolling
    {
        let mut app = make_rust_app(&source, 120, 45, true);
        app.jump_to_document_line(5000);
        let iters = 30;
        bench_op("page_scroll (60x PgUp/PgDn):", iters * 2, "op", || {
            for _ in 0..iters {
                app.apply_editor_motion(Motion::PageUp, 1);
            }
            for _ in 0..iters {
                app.apply_editor_motion(Motion::PageDown, 1);
            }
            black_box(app.active_viewport().cursor_index());
        });
    }

    // 8. Typing characters in insert mode (with tree-sitter reparse + viewport refresh + draw)
    {
        let mut app = make_rust_app(&source, 120, 45, true);
        let mut terminal = Terminal::new(TestBackend::new(125, 50)).unwrap();
        app.active_document_mut().mode = Mode::Insert;
        let iters = 100;
        bench_op("insert_char+draw (100x):", iters, "key", || {
            for i in 0..iters {
                let ch = (b'a' + (i % 26) as u8) as char;
                app.handle_insert_char(ch);
                terminal.draw(|f| app.draw(f)).unwrap();
            }
            black_box(terminal.backend().buffer());
        });
    }

    // 9. Horizontal cursor movement ('l' / 'h')
    {
        let mut app = make_rust_app(&source, 120, 45, false);
        let iters = 500;
        bench_op("horiz_move (1000x l/h):", iters * 2, "op", || {
            for _ in 0..iters {
                app.apply_editor_motion(Motion::Right, 1);
            }
            for _ in 0..iters {
                app.apply_editor_motion(Motion::Left, 1);
            }
            black_box(app.active_viewport().cursor_index());
        });
    }

    // 10. byte_offset_to_lsp_position / byte_offset_to_ts_point
    {
        let app = make_rust_app(&source, 120, 45, false);
        let len = app.active_document().tree().get_tree_len();
        let iters = 5_000;
        bench_op("offset_to_pos (5000x lsp+ts):", iters, "pair", || {
            let mut acc = 0usize;
            for i in 0..iters {
                let off = (i * 997) % len;
                let p = app.byte_offset_to_lsp_position(off);
                let pt = app.active_document().byte_offset_to_ts_point(off);
                acc += p.line as usize + p.character as usize + pt.row + pt.column;
            }
            black_box(acc);
        });
    }

    // 11. Scrolling a single very long wrapped line (100 KB single line)
    {
        let long_line = "word ".repeat(20_000);
        let (_tx, rx) = mpsc::channel();
        let mut app = App::with_viewport(&long_line, 80, 30, true, "long.txt".to_string(), rx);
        let t0 = Instant::now();
        app.active_document_mut().compute_line_starts_with_wrap();
        for _ in 0..50 {
            let doc = app.active_document_mut();
            let (viewport, tree) = doc.viewport_and_tree_mut();
            viewport.move_down(tree, CursorMode::Normal);
        }
        black_box(app.active_viewport().cursor_index());
        let elapsed = t0.elapsed();
        println!(
            "long_wrapped_line (100KB+50j):   {:>10.3} ms",
            elapsed.as_secs_f64() * 1000.0
        );
    }

    // 12. PieceTree heavy editing + batch_edit with deep undo history
    {
        let mut tree = PieceTree::new(&source);
        let t0 = Instant::now();
        for i in 0..2_000 {
            let pos = (i * 173) % tree.get_tree_len().max(1);
            tree.insert("xyz", pos);
        }
        for i in 0..50 {
            tree.batch_edit(|t| {
                let pos = (i * 97) % t.get_tree_len().max(1);
                t.insert("abc", pos);
                t.delete(pos, 1);
            });
        }
        black_box(tree.get_tree_len());
        let elapsed = t0.elapsed();
        println!(
            "piece_tree (2000 ins + 50 batch):{:>10.3} ms",
            elapsed.as_secs_f64() * 1000.0
        );
    }

    // Breakdown of draw_frame and insert_char to pinpoint exact bottlenecks
    {
        let mut app = make_rust_app(&source, 120, 45, true);
        let mut terminal = Terminal::new(TestBackend::new(125, 50)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();

        let area = terminal
            .size()
            .map(|s| ratatui::layout::Rect::new(0, 0, s.width, s.height))
            .unwrap();
        let t0 = Instant::now();
        for _ in 0..200 {
            let _ = std::hint::black_box(app.prepare_frame(area));
        }
        let prep = t0.elapsed();

        let prepared = app.prepare_frame(area);
        let app_ref: &App = &app;
        let t0 = Instant::now();
        for _ in 0..200 {
            terminal.draw(|f| app_ref.render(f, &prepared)).unwrap();
        }
        let render_only = t0.elapsed();

        let t0 = Instant::now();
        for _ in 0..200 {
            terminal.draw(|f| app.draw(f)).unwrap();
        }
        let full_draw = t0.elapsed();

        // Now measure insert_char at byte 0 vs inside function body (valid Rust)
        app.active_document_mut().mode = Mode::Insert;
        let t0 = Instant::now();
        for i in 0..20 {
            let ch = (b'a' + (i % 26) as u8) as char;
            app.handle_insert_char(ch);
        }
        let ins_at_0 = t0.elapsed();

        let mut app2 = make_rust_app(&source, 120, 45, true);
        let inside_pos = source.find("let mut total").unwrap() + 10;
        app2.jump_to_byte_offset(inside_pos);
        app2.active_document_mut().mode = Mode::Insert;
        let t0 = Instant::now();
        for i in 0..20 {
            let ch = (b'a' + (i % 26) as u8) as char;
            app2.handle_insert_char(ch);
        }
        let ins_valid = t0.elapsed();

        // Measure insert WITHOUT syntax highlighter (just piece_tree + viewport refresh)
        let mut app3 = make_rust_app(&source, 120, 45, true);
        app3.active_document_mut().disable_syntax();
        app3.active_document_mut().mode = Mode::Insert;
        let t0 = Instant::now();
        for i in 0..20 {
            let ch = (b'a' + (i % 26) as u8) as char;
            app3.handle_insert_char(ch);
        }
        let ins_no_ts = t0.elapsed();

        println!("\n--- Breakdown ---");
        println!(
            "prepare_frame (cached):          {:>10.2} us/frame",
            prep.as_secs_f64() * 1e6 / 200.0
        );
        println!(
            "render (&self, prepared):        {:>10.2} us/frame",
            render_only.as_secs_f64() * 1e6 / 200.0
        );
        println!(
            "terminal.draw(app.draw):         {:>10.2} us/frame",
            full_draw.as_secs_f64() * 1e6 / 200.0
        );
        println!(
            "handle_insert_char @ byte 0:     {:>10.2} us/key",
            ins_at_0.as_secs_f64() * 1e6 / 20.0
        );
        println!(
            "handle_insert_char @ valid stmt: {:>10.2} us/key",
            ins_valid.as_secs_f64() * 1e6 / 20.0
        );
        println!(
            "handle_insert_char (no ts):      {:>10.2} us/key",
            ins_no_ts.as_secs_f64() * 1e6 / 20.0
        );
    }
}

#[test]
fn piece_tree_fast_paths_match_reference_across_multi_piece_unicode() {
    let mut tree = PieceTree::new("alpha\nbeta 🦀 gamma\r\nfinal line");
    tree.insert("INSERTED_", 6);
    tree.insert("MIDDLE\n", 18);
    tree.delete(2, 1);

    let mut full = String::new();
    tree.get_text(&mut full);

    // Verify get_line_and_offset_at at every single char boundary
    let mut expected_line = 0usize;
    let mut expected_line_start = 0usize;
    for (idx, ch) in full.char_indices() {
        assert_eq!(
            tree.get_line_and_offset_at(idx),
            (expected_line, expected_line_start),
            "mismatch at byte {idx}"
        );
        let utf16_expected = full[expected_line_start..idx].encode_utf16().count() as u32;
        assert_eq!(
            tree.utf16_len_in_range(expected_line_start, idx),
            utf16_expected
        );
        if ch != '\r' && ch != '\n' {
            assert_eq!(
                tree.utf16_col_to_byte_offset(expected_line, utf16_expected),
                idx
            );
        }
        if ch == '\n' {
            expected_line += 1;
            expected_line_start = idx + 1;
        }
    }
    assert_eq!(
        tree.get_line_and_offset_at(full.len()),
        (expected_line, expected_line_start)
    );

    // Verify cross-piece find_wrapped forward and backward
    let needle = "TED_b";
    let expected_pos = full.find(needle).unwrap();
    assert_eq!(
        tree.find_wrapped(needle, 0, crate::text::SearchDirection::Forward),
        Some(expected_pos)
    );
    assert_eq!(
        tree.find_wrapped(
            needle,
            expected_pos + 1,
            crate::text::SearchDirection::Forward
        ),
        Some(expected_pos)
    );
    assert_eq!(
        tree.find_wrapped(needle, full.len(), crate::text::SearchDirection::Backward),
        Some(expected_pos)
    );
    assert_eq!(
        tree.find_wrapped(needle, expected_pos, crate::text::SearchDirection::Backward),
        Some(expected_pos)
    );
    assert_eq!(
        tree.find_wrapped("nonexistent", 0, crate::text::SearchDirection::Forward),
        None
    );
}

#[test]
fn windowed_syntax_highlighting_and_direct_draw_work_on_large_files() {
    // > 60 KB Rust source exercises the windowed tree-sitter path
    let source = generate_rust_source(400);
    assert!(source.len() > 48 * 1024);
    let mut app = make_rust_app(&source, 100, 30, true);
    assert!(matches!(
        app.active_document().syntax().unwrap().window(),
        SyntaxWindow::Window { .. }
    ));

    let mut terminal = Terminal::new(TestBackend::new(106, 35)).unwrap();
    terminal.draw(|f| app.draw(f)).unwrap();

    // Jump deep into the file, draw, and verify syntax window shifted and rendered colors
    app.jump_to_document_line(2500);
    terminal.draw(|f| app.draw(f)).unwrap();
    let SyntaxWindow::Window {
        start: win_start,
        end: win_end,
    } = app.active_document().syntax().unwrap().window()
    else {
        panic!("expected windowed syntax state after jumping deep into large file");
    };
    let vis_start = app.active_document().visible_start_byte();
    assert!(vis_start >= win_start && vis_start < win_end);

    let buf = terminal.backend().buffer();
    let rendered: String = buf.content().iter().map(|c| c.symbol()).collect();
    assert!(rendered.contains("function_"));

    // Edit inside the large file and redraw
    app.active_document_mut().mode = Mode::Insert;
    app.handle_insert_char('x');
    assert!(app.active_document().syntax().unwrap().is_dirty());
    terminal.draw(|f| app.draw(f)).unwrap();
    assert!(!app.active_document().syntax().unwrap().is_dirty());
}
