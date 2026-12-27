use std::cmp::{max, min};

use ratatui::{
    Frame,
    layout::{Alignment, Position},
    prelude::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, List, ListItem, Paragraph, Wrap},
};
use unicode_truncate::UnicodeTruncateStr;

use crate::{
    render::decorations::{SweepScratch, sweep_local_spans},
    scheduler::DOC_LOADING_DELAY,
    text::{fast_str_width, fast_unicode_truncate, fast_unicode_truncate_start},
};

use super::*;

/// Maximum inner content width (excluding border padding) for the hover popup.
pub(super) const HOVER_MAX_INNER_WIDTH: usize = 76;
/// Maximum height in rows for the hover popup.
pub(super) const HOVER_MAX_HEIGHT: usize = 14;
/// Maximum inner content width (excluding border padding) for the help popup.
pub(super) const HELP_MAX_INNER_WIDTH: usize = 78;
/// Maximum height in rows for the help popup.
pub(super) const HELP_MAX_HEIGHT: usize = 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CursorVisibility {
    Visible,
    Hidden,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DocLoadingState {
    Idle,
    Loading,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CodeActionPendingKind {
    Fetching,
    Resolving,
}

struct ConfirmDialog<'a> {
    title: &'a str,
    question: &'a str,
    save_key: &'a str,
    save_label: &'a str,
    discard_key: &'a str,
    discard_label: &'a str,
    accent: Color,
}

fn pending_operator_hint(op: PendingOperator) -> (&'static str, Color) {
    match op {
        PendingOperator::Leader => (
            "<Space> ... (e) explorer / (l) lsp / (c) close tab",
            theme::YELLOW,
        ),
        PendingOperator::Goto => (
            "g ... (d) definition / (t) next tab / (T) previous tab",
            theme::YELLOW,
        ),
        PendingOperator::LeaderLsp => ("<Space>l ... (a) actions / (f) format", theme::YELLOW),
        PendingOperator::Delete => ("d ... (d) delete line", theme::YELLOW),
        PendingOperator::Yank => ("y ... (y) yank line", theme::YELLOW),
        PendingOperator::NextBracket => ("] ... (d) next diagnostic", theme::YELLOW),
        PendingOperator::PrevBracket => ("[ ... (d) previous diagnostic", theme::YELLOW),
    }
}

/// Writes a slice of text directly to a single row of `ratatui::buffer::Buffer`,
/// using a zero-overhead ASCII slice fast path and falling back to
/// `Buffer::set_stringn` for non-ASCII / wide Unicode text. Returns the new `x`.
#[inline]
fn write_str_to_row(
    buf: &mut ratatui::buffer::Buffer,
    x: u16,
    y: u16,
    max_x: u16,
    text: &str,
    style: Style,
) -> u16 {
    if text.is_empty() || y < buf.area.y || y >= buf.area.bottom() {
        return x;
    }
    let clamped_max_x = max_x.min(buf.area.right());
    if x >= clamped_max_x {
        return x;
    }
    let bytes = text.as_bytes();
    if bytes.iter().all(|&b| (0x20..=0x7e).contains(&b)) {
        let start_x = x.max(buf.area.x);
        let skip = (start_x - x) as usize;
        if skip >= bytes.len() {
            return x
                .saturating_add(u16::try_from(bytes.len()).unwrap_or(u16::MAX))
                .min(clamped_max_x);
        }
        let count = (bytes.len() - skip).min((clamped_max_x - start_x) as usize);
        let row_start =
            (y - buf.area.y) as usize * buf.area.width as usize + (start_x - buf.area.x) as usize;
        let cells = &mut buf.content[row_start..row_start + count];
        for (cell, &b) in cells.iter_mut().zip(&bytes[skip..skip + count]) {
            if b != b' ' || cell.symbol() != " " {
                cell.set_char(b as char);
            }
            cell.set_style(style);
        }
        start_x.saturating_add(u16::try_from(count).unwrap_or(u16::MAX))
    } else if x < buf.area.x {
        // Clip leading columns before calling set_stringn because ratatui
        // panics if (x, y) is outside buf.area.
        let clip_cols = (buf.area.x - x) as usize;
        let total_w = fast_str_width(text);
        if total_w <= clip_cols {
            return x
                .saturating_add(u16::try_from(total_w).unwrap_or(u16::MAX))
                .min(clamped_max_x);
        }
        let suffix_width = total_w - clip_cols;
        let (suffix, suffix_w) = fast_unicode_truncate_start(text, suffix_width);
        let pad = suffix_width
            .saturating_sub(suffix_w)
            .min((clamped_max_x - buf.area.x) as usize);
        let draw_x = buf
            .area
            .x
            .saturating_add(u16::try_from(pad).unwrap_or(u16::MAX));
        if pad > 0 {
            fill_row_rest(buf, buf.area.x, y, draw_x, style);
        }
        if draw_x >= clamped_max_x || suffix.is_empty() {
            return draw_x;
        }
        let rem = (clamped_max_x - draw_x) as usize;
        let (next_x, _) = buf.set_stringn(draw_x, y, suffix, rem, style);
        next_x
    } else {
        let remaining = (clamped_max_x - x) as usize;
        let (next_x, _) = buf.set_stringn(x, y, text, remaining, style);
        next_x
    }
}

/// Fills `x..max_x` on row `y` with spaces using `style`, using direct slice
/// iteration and avoiding `CompactString` writes on cells already holding `" "`.
#[inline]
fn fill_row_rest(buf: &mut ratatui::buffer::Buffer, x: u16, y: u16, max_x: u16, style: Style) {
    if y < buf.area.y || y >= buf.area.bottom() {
        return;
    }
    let start_x = x.max(buf.area.x);
    let end_x = max_x.min(buf.area.right());
    if start_x >= end_x {
        return;
    }
    let count = (end_x - start_x) as usize;
    let row_start =
        (y - buf.area.y) as usize * buf.area.width as usize + (start_x - buf.area.x) as usize;
    let cells = &mut buf.content[row_start..row_start + count];
    for cell in cells {
        if cell.symbol() != " " {
            cell.set_char(' ');
        }
        cell.set_style(style);
    }
}

/// Renders a single-line slice of `Span`s directly to `buf` and fills the rest
/// of the row with `bg`.
fn render_spans_row(buf: &mut ratatui::buffer::Buffer, area: Rect, spans: &[Span<'_>], bg: Color) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let y = area.y;
    let max_x = area.x + area.width;
    let base = Style::default().bg(bg);
    let mut x = area.x;
    for span in spans {
        if x >= max_x {
            break;
        }
        let style = base.patch(span.style);
        x = write_str_to_row(buf, x, y, max_x, span.content.as_ref(), style);
    }
    fill_row_rest(buf, x, y, max_x, base);
}

/// Formats `n` right-aligned into `width` ASCII bytes in `out` without heap allocation.
#[inline]
fn format_right_aligned_usize(mut n: usize, width: usize, out: &mut [u8; 20]) -> usize {
    let w = width.min(out.len());
    out[..w].fill(b' ');
    let mut idx = w;
    loop {
        if idx == 0 {
            break;
        }
        idx -= 1;
        out[idx] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    w
}

/// Computes the number of visual rows `text` occupies when word-wrapped to
/// `max_width` terminal columns (matching `Paragraph::wrap(Wrap { trim: false })`).
fn wrapped_line_count(text: &str, max_width: usize) -> usize {
    if max_width == 0 || text.is_empty() {
        return 1;
    }
    let mut rows = 1usize;
    let mut col = 0usize;
    let mut pending_spaces = 0usize;
    let mut word_chars: Vec<usize> = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            pending_spaces += 1;
            continue;
        }
        word_chars.clear();
        let mut word_w = 0usize;
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() {
                break;
            }
            chars.next();
            let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
            word_chars.push(cw);
            word_w += cw;
        }
        let place_word = |rows: &mut usize, col: &mut usize, word_chars: &[usize]| {
            for &cw in word_chars {
                if *col > 0 && *col + cw > max_width {
                    *rows += 1;
                    *col = cw;
                } else {
                    *col += cw;
                }
            }
        };
        if col == 0 {
            let lead = if rows == 1 { pending_spaces } else { 0 };
            pending_spaces = 0;
            if lead + word_w <= max_width {
                col = lead + word_w;
            } else {
                col = lead.min(max_width);
                place_word(&mut rows, &mut col, &word_chars);
            }
        } else if col + pending_spaces + word_w <= max_width {
            col += pending_spaces + word_w;
            pending_spaces = 0;
        } else {
            rows += 1;
            col = 0;
            pending_spaces = 0;
            place_word(&mut rows, &mut col, &word_chars);
        }
    }
    rows
}

/// Finds the byte boundary in `label` whose `.to_lowercase()` expansion matches
/// `prefix_lower` exactly, handling non-1:1 Unicode case folding (such as `'İ'`).
fn prefix_highlight_split_byte(label: &str, prefix_lower: &str) -> Option<usize> {
    if prefix_lower.is_empty() {
        return None;
    }
    let target = prefix_lower.as_bytes();
    let mut matched = 0usize;
    let mut buf = [0u8; 4];
    for (byte_idx, ch) in label.char_indices() {
        if matched == target.len() {
            return Some(byte_idx);
        }
        for lower_ch in ch.to_lowercase() {
            let encoded = lower_ch.encode_utf8(&mut buf).as_bytes();
            if matched + encoded.len() > target.len()
                || &target[matched..matched + encoded.len()] != encoded
            {
                return None;
            }
            matched += encoded.len();
        }
    }
    if matched == target.len() {
        Some(label.len())
    } else {
        None
    }
}

struct EditorLayout {
    top: Rect,
    explorer: Option<Rect>,
    gutter: Rect,
    text: Rect,
    footer: Rect,
}

/// Pre-computed per-frame state produced by [`App::prepare_frame`] so
/// [`App::render`] can remain strictly immutable (`&self`).
pub(super) struct PreparedFrame {
    area: Rect,
    editor_decorations: Option<crate::render::DecorationLayers>,
    completion_doc_rect: Option<Rect>,
}

fn documentation_parts(doc: &Documentation) -> (&str, crate::render::DocFormat) {
    match doc {
        Documentation::String(s) => (s.as_str(), crate::render::DocFormat::Plain),
        Documentation::MarkupContent(mc) => (
            mc.value.as_str(),
            if mc.kind == MarkupKind::Markdown {
                crate::render::DocFormat::Markdown
            } else {
                crate::render::DocFormat::Plain
            },
        ),
    }
}

/// Convert LSP hover documentation into the visible, styled text that is shown
/// in the documentation buffer.
pub(super) fn documentation_to_read_only(doc: &Documentation) -> crate::text::ReadOnlyText {
    let (raw, format) = documentation_parts(doc);
    crate::render::decorations::format_doc_to_read_only(raw, format)
}

fn formatted_doc_text_cached_in(
    doc_lines_cache: &mut Option<DocLinesCache>,
    doc: &Documentation,
) -> Rc<crate::text::ReadOnlyText> {
    let (raw, format) = documentation_parts(doc);
    if let Some(cached) = doc_lines_cache.as_ref()
        && cached.raw == raw
        && cached.format == format
    {
        return Rc::clone(&cached.text);
    }
    let text = Rc::new(crate::render::decorations::format_doc_to_read_only(
        raw, format,
    ));
    *doc_lines_cache = Some(DocLinesCache {
        raw: raw.to_string(),
        format,
        text: Rc::clone(&text),
    });
    text
}

fn cached_completion_doc_entry_in(
    doc_lines_cache: &mut Option<DocLinesCache>,
    completion_doc_cache: &mut Option<file_state::CompletionDocCacheEntry>,
    next_generation: &mut u64,
    item: &CompletionItem,
    loading_state: DocLoadingState,
    inner_width: usize,
) -> (Rc<crate::text::ReadOnlyText>, u64) {
    let show_loading = loading_state == DocLoadingState::Loading;
    let (badge, badge_color) = App::completion_kind_badge(item.kind);
    let doc_key = item.documentation.as_ref().map(documentation_parts);
    if let Some(entry) = completion_doc_cache.as_ref() {
        let k = &entry.key;
        let doc_matches = match (&k.doc, doc_key) {
            (None, None) => true,
            (Some((cached_raw, cached_md)), Some((raw, md))) => {
                cached_raw.as_str() == raw && *cached_md == md
            }
            _ => false,
        };
        if k.badge == badge
            && k.badge_color == badge_color
            && k.label == item.label
            && k.detail == item.detail
            && doc_matches
            && k.show_loading == show_loading
            && k.inner_width == inner_width
        {
            return (Rc::clone(&entry.text), entry.generation);
        }
    }
    let formatted_doc = item
        .documentation
        .as_ref()
        .map(|doc| formatted_doc_text_cached_in(doc_lines_cache, doc));
    let text = Rc::new(App::build_completion_doc_buffer_with_formatted(
        item,
        formatted_doc.as_deref(),
        loading_state,
        inner_width,
    ));
    let generation = *next_generation;
    *next_generation = next_generation.wrapping_add(1).max(1);
    *completion_doc_cache = Some(file_state::CompletionDocCacheEntry {
        key: file_state::CompletionDocCacheKey {
            badge,
            badge_color,
            label: item.label.clone(),
            detail: item.detail.clone(),
            doc: doc_key.map(|(raw, md)| (raw.to_string(), md)),
            show_loading,
            inner_width,
        },
        text: Rc::clone(&text),
        generation,
    });
    (text, generation)
}

impl App {
    pub(super) fn sync_active_completion_doc_pane(
        &mut self,
        inner_width: usize,
        inner_height: usize,
    ) -> bool {
        let file = self.active_file_mut();
        let CompletionUiState::Open(ref mut completion) = file.completion else {
            return false;
        };
        let Some(&item_idx) = completion.filtered_indices.get(completion.selected) else {
            return false;
        };
        let Some(item) = completion.all_items.get(item_idx) else {
            return false;
        };
        let is_resolving = completion.pending_resolve_idx == Some(item_idx);
        let show_loading = is_resolving
            && file
                .completion_resolve_started_at
                .is_some_and(|started| started.elapsed() >= DOC_LOADING_DELAY);
        if item.documentation.is_none() && item.detail.is_none() && !show_loading {
            return false;
        }
        let loading_state = if show_loading {
            DocLoadingState::Loading
        } else {
            DocLoadingState::Idle
        };
        let (text, generation) = cached_completion_doc_entry_in(
            &mut file.doc_lines_cache,
            &mut file.completion_doc_cache,
            &mut file.next_completion_doc_gen,
            item,
            loading_state,
            inner_width,
        );
        if completion.doc_pane_gen != Some(generation) {
            completion.doc_pane.set_read_only_text((*text).clone());
            completion.doc_pane_gen = Some(generation);
        }
        completion.doc_pane.resize(inner_width, inner_height);
        true
    }

    pub(super) fn draw_synchronized(&mut self, terminal: &mut DefaultTerminal) -> io::Result<()> {
        let desired_cursor_style = self.desired_cursor_style();
        let sync_cursor = self.last_cursor_style != Some(desired_cursor_style);
        execute!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
        let cursor_res = if sync_cursor {
            execute!(terminal.backend_mut(), desired_cursor_style)
        } else {
            Ok(())
        };
        if cursor_res.is_ok() {
            self.last_cursor_style = Some(desired_cursor_style);
        }
        let res = terminal
            .draw(|frame| {
                let prepared = self.prepare_frame(frame.area());
                self.render(frame, &prepared);
            })
            .map(|_| ());
        let end_res = execute!(terminal.backend_mut(), EndSynchronizedUpdate);
        cursor_res.and(res).and(end_res)
    }

    #[cfg(test)]
    pub(super) fn draw(&mut self, frame: &mut Frame) {
        let prepared = self.prepare_frame(frame.area());
        self.render(frame, &prepared);
    }

    #[cfg(test)]
    pub(super) fn render_to_buffer(&mut self) -> ratatui::buffer::Buffer {
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(
            self.terminal_width,
            self.terminal_height,
        ))
        .unwrap();
        terminal.draw(|frame| self.draw(frame)).unwrap();
        terminal.backend().buffer().clone()
    }

    #[cfg(test)]
    pub(super) fn rendered_editor_rects(&self, area: Rect) -> (Rect, Rect) {
        let layout = self.editor_layout(area);
        (layout.gutter, layout.text)
    }

    fn editor_layout(&self, area: Rect) -> EditorLayout {
        let top = Rect::new(area.x, area.y, area.width, 2);
        let middle_h = area.height.saturating_sub(EDITOR_CHROME_ROWS);
        let middle = Rect::new(area.x, area.y + 2, area.width, middle_h);
        let footer = Rect::new(area.x, area.y + 2 + middle_h, area.width, 3);
        let (explorer, editor_area) = if self.explorer.open {
            let explorer_width = explorer_width_for(middle.width, 12);
            if explorer_width > 0 {
                (
                    Some(Rect::new(middle.x, middle.y, explorer_width, middle.height)),
                    Rect::new(
                        middle.x + explorer_width,
                        middle.y,
                        middle.width.saturating_sub(explorer_width),
                        middle.height,
                    ),
                )
            } else {
                (None, middle)
            }
        } else {
            (None, middle)
        };
        let gutter_width = self.editor_gutter_width().min(editor_area.width);
        let gutter = Rect::new(
            editor_area.x,
            editor_area.y,
            gutter_width,
            editor_area.height,
        );
        let text = Rect::new(
            editor_area.x + gutter_width,
            editor_area.y,
            editor_area.width.saturating_sub(gutter_width),
            editor_area.height,
        );
        EditorLayout {
            top,
            explorer,
            gutter,
            text,
            footer,
        }
    }

    fn floating_pane_rect(
        area: Rect,
        pane: &FloatingPane,
        max_width: usize,
        max_height: usize,
    ) -> Rect {
        let max_content_w =
            crate::render::max_line_width(pane.buffer.text()).clamp(28, max_width) as u16;
        let body_height =
            crate::text::TextSource::line_count(pane.buffer.text()).clamp(1, max_height) as u16;
        let popup_width = (max_content_w + 4).min(area.width);
        let popup_height = (body_height + 2).min(area.height);
        let x = area.x + (area.width.saturating_sub(popup_width)) / 2;
        let y = area.y + (area.height.saturating_sub(popup_height)) / 2;
        Rect::new(x, y, popup_width, popup_height)
    }

    fn completion_popup_rect(&self, area: Rect, text_area: Rect) -> Option<Rect> {
        if area.width == 0 || area.height == 0 {
            return None;
        }
        let CompletionUiState::Open(ref completion) = self.active_file().completion else {
            return None;
        };
        if completion.filtered_indices.is_empty() {
            return None;
        }
        const MAX_VISIBLE: usize = 10;
        let visible_count = completion.filtered_indices.len().min(MAX_VISIBLE);
        let popup_height = u16::try_from(visible_count.saturating_add(2))
            .unwrap_or(u16::MAX)
            .min(area.height);

        let max_inner_width = u16::try_from(
            self.active_file()
                .completion_popup_inner_width
                .unwrap_or_else(|| {
                    completion
                        .filtered_indices
                        .iter()
                        .skip(completion.scroll_offset)
                        .take(visible_count)
                        .filter_map(|&idx| completion.all_items.get(idx))
                        .map(Self::completion_item_inner_width)
                        .max()
                        .unwrap_or(18)
                        .clamp(22, 62)
                }),
        )
        .unwrap_or(u16::MAX);
        let popup_width = max_inner_width.saturating_add(2).min(area.width);

        let cursor_x = text_area.x.saturating_add(
            u16::try_from(self.active_viewport().column_number).unwrap_or(u16::MAX),
        );
        let cursor_y = text_area
            .y
            .saturating_add(u16::try_from(self.active_viewport().row_number).unwrap_or(u16::MAX));

        let area_right = area.x.saturating_add(area.width);
        let area_bottom = area.y.saturating_add(area.height);
        let max_x = area_right.saturating_sub(popup_width);
        let max_y = area_bottom.saturating_sub(popup_height);
        let x = cursor_x.clamp(area.x, max_x);
        let raw_y = if cursor_y.saturating_add(1).saturating_add(popup_height) <= area_bottom {
            cursor_y.saturating_add(1)
        } else {
            cursor_y.saturating_sub(popup_height)
        };
        let y = raw_y.clamp(area.y, max_y);

        Some(Rect::new(x, y, popup_width, popup_height))
    }

    fn completion_doc_rect(area: Rect, popup_rect: Rect) -> Option<Rect> {
        let area_right = area.x + area.width;
        let area_bottom = area.y + area.height;
        let space_right = area_right.saturating_sub(popup_rect.x + popup_rect.width);
        let space_left = popup_rect.x.saturating_sub(area.x);
        let space_below = area_bottom.saturating_sub(popup_rect.y + popup_rect.height);
        let space_above = popup_rect.y.saturating_sub(area.y);

        if space_right >= 28 {
            let width = space_right.min(54);
            let height = (area_bottom.saturating_sub(popup_rect.y)).min(18).max(
                popup_rect
                    .height
                    .min(area_bottom.saturating_sub(popup_rect.y)),
            );
            Some(Rect::new(
                popup_rect.x + popup_rect.width,
                popup_rect.y,
                width,
                height,
            ))
        } else if space_left >= 28 {
            let width = space_left.min(54);
            let height = (area_bottom.saturating_sub(popup_rect.y)).min(18).max(
                popup_rect
                    .height
                    .min(area_bottom.saturating_sub(popup_rect.y)),
            );
            Some(Rect::new(
                popup_rect.x.saturating_sub(width),
                popup_rect.y,
                width,
                height,
            ))
        } else if space_below >= 5 {
            let height = space_below.min(10);
            Some(Rect::new(
                popup_rect.x,
                popup_rect.y + popup_rect.height,
                popup_rect
                    .width
                    .max(36)
                    .min(area_right.saturating_sub(popup_rect.x)),
                height,
            ))
        } else if space_above >= 5 {
            let height = space_above.min(10);
            Some(Rect::new(
                popup_rect.x,
                popup_rect.y.saturating_sub(height),
                popup_rect
                    .width
                    .max(36)
                    .min(area_right.saturating_sub(popup_rect.x)),
                height,
            ))
        } else {
            None
        }
    }

    pub(super) fn prepare_frame(&mut self, area: Rect) -> PreparedFrame {
        if area.width < MIN_TERMINAL_SIZE || area.height < MIN_TERMINAL_SIZE {
            return PreparedFrame {
                area,
                editor_decorations: None,
                completion_doc_rect: None,
            };
        }
        if area.width != self.terminal_width || area.height != self.terminal_height {
            self.terminal_width = area.width;
            self.terminal_height = area.height;
        }
        if self.screen != Screen::Editor || self.documents.is_empty() {
            return PreparedFrame {
                area,
                editor_decorations: None,
                completion_doc_rect: None,
            };
        }

        // Line-number thresholds can change the gutter width while editing.
        self.sync_active_document_size();
        self.ensure_syntax_window_for_viewport();
        let editor_decorations = Some(self.editor_decoration_layers());

        let layout = self.editor_layout(area);
        if let Some(ref mut pane) = self.active_document_mut().hover_popup {
            let rect =
                Self::floating_pane_rect(area, pane, HOVER_MAX_INNER_WIDTH, HOVER_MAX_HEIGHT);
            pane.resize(
                rect.width.saturating_sub(2).max(1) as usize,
                rect.height.saturating_sub(2).max(1) as usize,
            );
        }
        if let Some(ref mut pane) = self.active_document_mut().help_popup {
            let rect = Self::floating_pane_rect(area, pane, HELP_MAX_INNER_WIDTH, HELP_MAX_HEIGHT);
            pane.resize(
                rect.width.saturating_sub(2).max(1) as usize,
                rect.height.saturating_sub(2).max(1) as usize,
            );
        }

        let mut completion_doc_rect = None;
        if self.completion_popup_visible()
            && let Some(popup_rect) = self.completion_popup_rect(area, layout.text)
            && let Some(doc_rect) = Self::completion_doc_rect(area, popup_rect)
        {
            let inner_width = doc_rect.width.saturating_sub(2).max(1) as usize;
            let inner_height = doc_rect.height.saturating_sub(2).max(1) as usize;
            if self.sync_active_completion_doc_pane(inner_width, inner_height) {
                completion_doc_rect = Some(doc_rect);
            }
        }

        PreparedFrame {
            area,
            editor_decorations,
            completion_doc_rect,
        }
    }

    pub(super) fn render(&self, frame: &mut Frame, prepared: &PreparedFrame) {
        let area = prepared.area;
        if area.width < MIN_TERMINAL_SIZE || area.height < MIN_TERMINAL_SIZE {
            frame.render_widget(
                Block::default().style(Style::default().bg(theme::BG_DEEP).fg(theme::TEXT)),
                area,
            );
            let msg = Paragraph::new(vec![
                Line::from(Span::styled(
                    "◇ tuixt",
                    Style::default()
                        .fg(theme::ACCENT)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "Terminal too small",
                    Style::default()
                        .fg(theme::TEXT_BRIGHT)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    "Please resize the window",
                    Style::default().fg(theme::TEXT_MUTED),
                )),
            ])
            .alignment(Alignment::Center);
            frame.render_widget(msg, area);
            return;
        }
        if self.screen == Screen::Init || self.documents.is_empty() {
            if self.explorer.open {
                let explorer_width = explorer_width_for(area.width, 24);
                if explorer_width > 0 {
                    let exp_rect = Rect::new(area.x, area.y, explorer_width, area.height);
                    let init_rect = Rect::new(
                        area.x + explorer_width,
                        area.y,
                        area.width.saturating_sub(explorer_width),
                        area.height,
                    );
                    self.explorer.draw(frame, exp_rect);
                    self.init_screen.draw(frame, init_rect);
                    return;
                }
            }
            self.init_screen.draw(frame, area);
            return;
        }

        let focus = self.focus_target();
        let layout = self.editor_layout(area);
        self.draw_top_bar(frame, layout.top);
        if let Some(exp_area) = layout.explorer {
            self.explorer.draw(frame, exp_area);
        }

        let empty_layers = crate::render::DecorationLayers::new();
        let layers = prepared
            .editor_decorations
            .as_ref()
            .unwrap_or(&empty_layers);
        self.render_editor_gutter_and_text(frame, layout.gutter, layout.text, layers);

        if matches!(focus, FocusTarget::Editor | FocusTarget::CompletionList)
            && layout.text.width > 0
            && layout.text.height > 0
        {
            let col_u16 = u16::try_from(self.active_viewport().column_number).unwrap_or(u16::MAX);
            let row_u16 = u16::try_from(self.active_viewport().row_number).unwrap_or(u16::MAX);
            let cursor_x = layout
                .text
                .x
                .saturating_add(col_u16)
                .min(layout.text.right().saturating_sub(1))
                .min(area.right().saturating_sub(1));
            let cursor_y = layout
                .text
                .y
                .saturating_add(row_u16)
                .min(layout.text.bottom().saturating_sub(1))
                .min(area.bottom().saturating_sub(1));
            frame.set_cursor_position(Position::new(cursor_x, cursor_y));
        }

        let current_line = self.active_document().current_hard_line() + 1;
        let current_col = self.active_viewport().line_column + 1;
        self.draw_footer(frame, layout.footer, current_line, current_col);

        if self.completion_popup_visible() {
            let doc_cursor = if focus == FocusTarget::CompletionDocs {
                CursorVisibility::Visible
            } else {
                CursorVisibility::Hidden
            };
            self.draw_completion_popup(
                frame,
                area,
                layout.text,
                prepared.completion_doc_rect,
                doc_cursor,
            );
        }

        if matches!(self.active_document().mode, Mode::Normal | Mode::Visual) {
            match self.active_file().code_actions {
                CodeActionUiState::Open(ref state) => {
                    self.draw_code_actions_popup(frame, area, state);
                }
                CodeActionUiState::Pending { resolving, .. } => {
                    let kind = if resolving {
                        CodeActionPendingKind::Resolving
                    } else {
                        CodeActionPendingKind::Fetching
                    };
                    self.draw_code_actions_loading_popup(frame, area, kind);
                }
                _ => {}
            }
        }
        if self.active_document().hover_popup.is_some() {
            let cursor = if focus == FocusTarget::HoverPopup {
                CursorVisibility::Visible
            } else {
                CursorVisibility::Hidden
            };
            self.draw_hover_popup(frame, area, cursor);
        }

        if let Mode::Exiting = self.active_document().mode {
            let dirty_count = self.dirty_tab_count();
            if dirty_count > 1 {
                let question = format!("{dirty_count} unsaved files. Save all before exiting?");
                Self::draw_confirm_dialog(
                    frame,
                    area,
                    ConfirmDialog {
                        title: " Exit ",
                        question: &question,
                        save_key: "(y)",
                        save_label: "Save all & quit",
                        discard_key: "(n/q)",
                        discard_label: "Discard all & quit",
                        accent: theme::RED,
                    },
                );
            } else {
                Self::draw_confirm_dialog(
                    frame,
                    area,
                    ConfirmDialog {
                        title: " Exit ",
                        question: "Save changes before exiting?",
                        save_key: "(y)",
                        save_label: "Save & quit",
                        discard_key: "(n/q)",
                        discard_label: "Discard & quit",
                        accent: theme::RED,
                    },
                );
            }
        }

        if self.active_document().help_popup.is_some() {
            let cursor = if focus == FocusTarget::HelpPopup {
                CursorVisibility::Visible
            } else {
                CursorVisibility::Hidden
            };
            self.draw_help_popup(frame, area, cursor);
        }
        if let Some(ref request) = self.show_message_request {
            self.draw_show_message_popup(frame, area, request);
        }
        if self.close_tab_confirm {
            Self::draw_confirm_dialog(
                frame,
                area,
                ConfirmDialog {
                    title: " Close Tab ",
                    question: "Save changes before closing this tab?",
                    save_key: "(y)",
                    save_label: "Save & close",
                    discard_key: "(n/q)",
                    discard_label: "Discard & close",
                    accent: theme::ORANGE,
                },
            );
        }
    }

    /// Direct zero-allocation renderer for the editor gutter and text viewport.
    /// Writes directly into `frame.buffer_mut()`, avoiding per-token `String`,
    /// `Span`, `Line`, and `Paragraph` allocations and redundant background fills.
    fn render_editor_gutter_and_text(
        &self,
        frame: &mut Frame,
        gutter_rect: Rect,
        text_rect: Rect,
        layers: &crate::render::DecorationLayers,
    ) {
        let viewport = self.active_viewport();
        let view = self.active_view();
        let window_text = &viewport.window_text;
        let active_row = viewport.row_number;
        let show_active = !self.explorer.open;
        let number_width = (gutter_rect.width as usize).saturating_sub(1);
        let mut line_number_display = viewport.top_visible_line.hard_line_info.hard_line_no + 1;
        let has_diagnostics = !self.active_file().diagnostics.is_empty();

        let base_text_style = Style::default().fg(theme::TEXT).bg(theme::BG);
        let gutter_bg_style = Style::default().bg(theme::BG_GUTTER);
        let text_bg_style = Style::default().bg(theme::BG);
        let active_bg_style = Style::default().bg(theme::BG_ACTIVE_LINE);
        let text_max_x = text_rect.x.saturating_add(text_rect.width);
        let gutter_max_x = gutter_rect.x.saturating_add(gutter_rect.width);

        let mut local_spans: Vec<(usize, usize, Style)> = Vec::with_capacity(32);
        let mut boundaries: Vec<usize> = Vec::with_capacity(64);
        let mut sweep_scratch = SweepScratch::default();
        let mut num_buf = [b' '; 20];

        let top_idx = viewport.top_visible_line.pos_into_render_lines;
        let max_rows = (text_rect.height as usize).min(view.height);
        let render_slice = if top_idx < viewport.render_lines.len() {
            let end = (top_idx + max_rows).min(viewport.render_lines.len());
            &viewport.render_lines[top_idx..end]
        } else {
            &[]
        };

        let buf = frame.buffer_mut();

        for (visible_idx, line) in render_slice.iter().enumerate() {
            let y = text_rect
                .y
                .saturating_add(u16::try_from(visible_idx).unwrap_or(u16::MAX));
            let row_in_bounds = y >= buf.area.y && y < buf.area.bottom();
            let is_current = show_active && visible_idx == active_row;

            // ── Gutter cell write ──────────────────────────────────────
            if gutter_rect.width > 0 {
                let row_bg = if is_current {
                    theme::BG_ACTIVE_GUTTER
                } else {
                    theme::BG_GUTTER
                };
                let diag_style = if has_diagnostics {
                    self.line_diagnostic_severity(line_number_display - 1)
                        .map(|sev| {
                            Style::default()
                                .fg(Self::diagnostic_color(sev))
                                .bg(row_bg)
                                .add_modifier(Modifier::BOLD)
                        })
                } else {
                    None
                };
                let number_style = diag_style.unwrap_or_else(|| {
                    if is_current {
                        Style::default()
                            .fg(theme::ACCENT_BRIGHT)
                            .bg(row_bg)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(theme::TEXT_DIM).bg(row_bg)
                    }
                });
                let (show_num, next_line) = match line.line_type {
                    LineType::Independent | LineType::Empty => {
                        (true, Some(line_number_display + 1))
                    }
                    LineType::Start => (true, None),
                    LineType::Between => (false, None),
                    LineType::End => (false, Some(line_number_display + 1)),
                };
                let mut gx = gutter_rect.x;
                if show_num && number_width > 0 {
                    let w =
                        format_right_aligned_usize(line_number_display, number_width, &mut num_buf);
                    let count = w.min(number_width);
                    let count_u16 = u16::try_from(count).unwrap_or(u16::MAX);
                    if row_in_bounds {
                        let draw_start = gx.max(buf.area.x);
                        let draw_end = gx
                            .saturating_add(count_u16)
                            .min(buf.area.right())
                            .min(gutter_max_x);
                        if draw_start < draw_end {
                            let skip = (draw_start - gx) as usize;
                            let len = (draw_end - draw_start) as usize;
                            let g_start = (y - buf.area.y) as usize * buf.area.width as usize
                                + (draw_start - buf.area.x) as usize;
                            for (cell, &b) in buf.content[g_start..g_start + len]
                                .iter_mut()
                                .zip(&num_buf[skip..skip + len])
                            {
                                if b != b' ' || cell.symbol() != " " {
                                    cell.set_char(b as char);
                                }
                                cell.set_style(number_style);
                            }
                        }
                    }
                    gx = gx.saturating_add(count_u16);
                } else {
                    let blank_style = Style::default().bg(row_bg).fg(theme::TEXT_DIM);
                    let end_gx = gutter_rect
                        .x
                        .saturating_add(u16::try_from(number_width).unwrap_or(u16::MAX))
                        .min(gutter_max_x);
                    fill_row_rest(buf, gx, y, end_gx, blank_style);
                    gx = end_gx;
                }
                if gx < gutter_max_x {
                    if row_in_bounds && gx >= buf.area.x && gx < buf.area.right() {
                        let sep = if is_current { '▌' } else { '│' };
                        let sep_style = if is_current {
                            Style::default()
                                .fg(theme::ACCENT)
                                .bg(row_bg)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(theme::BORDER).bg(row_bg)
                        };
                        let cell = &mut buf[(gx, y)];
                        cell.set_char(sep);
                        cell.set_style(sep_style);
                    }
                    gx = gx.saturating_add(1);
                }
                if gx < gutter_max_x {
                    fill_row_rest(buf, gx, y, gutter_max_x, Style::default().bg(row_bg));
                }
                if let Some(next) = next_line {
                    line_number_display = next;
                }
            }

            // ── Text cells write ───────────────────────────────────────
            let tail_style = if is_current {
                active_bg_style
            } else {
                text_bg_style
            };
            let Some((content, rel_start, pad_cols)) = crate::render::slice_viewport_row(
                window_text,
                *line,
                view.wrap,
                viewport.start_of_line,
                view.width,
            ) else {
                fill_row_rest(buf, text_rect.x, y, text_max_x, tail_style);
                continue;
            };

            let mut x = text_rect.x;
            if pad_cols > 0 && x < text_max_x {
                let pad_end = x
                    .saturating_add(u16::try_from(pad_cols).unwrap_or(u16::MAX))
                    .min(text_max_x);
                fill_row_rest(buf, x, y, pad_end, tail_style);
                x = pad_end;
            }
            if !content.is_empty() && x < text_max_x {
                if layers.is_empty() {
                    x = write_str_to_row(buf, x, y, text_max_x, content, base_text_style);
                } else {
                    let global_start = viewport.buffer_start_index.saturating_add(rel_start);
                    let global_end = global_start.saturating_add(content.len());
                    layers.collect_local_spans(
                        global_start..global_end,
                        &mut local_spans,
                        &mut boundaries,
                    );
                    if local_spans.is_empty() {
                        x = write_str_to_row(buf, x, y, text_max_x, content, base_text_style);
                    } else {
                        boundaries.sort_unstable();
                        boundaries.dedup();
                        sweep_local_spans(
                            &local_spans,
                            &boundaries,
                            &mut sweep_scratch,
                            |seg_start, seg_end, resolved_style| {
                                if x >= text_max_x
                                    || !content.is_char_boundary(seg_start)
                                    || !content.is_char_boundary(seg_end)
                                {
                                    return;
                                }
                                let style = match resolved_style {
                                    Some(sp_style) => base_text_style.patch(sp_style),
                                    None => base_text_style,
                                };
                                x = write_str_to_row(
                                    buf,
                                    x,
                                    y,
                                    text_max_x,
                                    &content[seg_start..seg_end],
                                    style,
                                );
                            },
                        );
                    }
                }
            }
            if x < text_max_x {
                fill_row_rest(buf, x, y, text_max_x, tail_style);
            }
        }

        // Fill any remaining rows below the last document line.
        for row in render_slice.len()..text_rect.height as usize {
            let y = text_rect
                .y
                .saturating_add(u16::try_from(row).unwrap_or(u16::MAX));
            fill_row_rest(buf, gutter_rect.x, y, gutter_max_x, gutter_bg_style);
            fill_row_rest(buf, text_rect.x, y, text_max_x, text_bg_style);
        }
    }

    fn draw_top_bar(&self, frame: &mut Frame, area: Rect) {
        if area.height < 2 || area.width == 0 {
            return;
        }
        let tab_area = Rect::new(area.x, area.y, area.width, 1);
        let crumb_area = Rect::new(area.x, area.y + 1, area.width, 1);
        let width = tab_area.width as usize;

        // ── Tab strip ──────────────────────────────────────────────────
        let mut spans = vec![
            Span::styled(
                "  ◆ ",
                Style::default()
                    .fg(theme::ACCENT)
                    .bg(theme::BG_HEADER)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "tuixt",
                Style::default()
                    .fg(theme::TEXT_BRIGHT)
                    .bg(theme::BG_HEADER)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "  │  ",
                Style::default().fg(theme::BORDER).bg(theme::BG_HEADER),
            ),
        ];
        spans.extend(self.tab_bar_spans());
        let left_width: usize = spans.iter().map(|s| fast_str_width(&s.content)).sum();

        let lang = Self::language_label(&self.active_file().file_path);
        let tab_count = self.documents.len();
        let right = vec![
            Span::styled(
                format!(" {lang} "),
                Style::default()
                    .fg(theme::CYAN)
                    .bg(theme::BADGE_BG)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    "  {} tab{}  ",
                    tab_count,
                    if tab_count == 1 { "" } else { "s" }
                ),
                Style::default().fg(theme::TEXT_MUTED).bg(theme::BG_HEADER),
            ),
        ];
        let right_width: usize = right.iter().map(|s| fast_str_width(&s.content)).sum();
        if left_width + right_width <= width {
            let gap = width - left_width - right_width;
            if gap > 0 {
                spans.push(Span::styled(
                    spaces(gap),
                    Style::default().bg(theme::BG_HEADER),
                ));
            }
            spans.extend(right);
        }
        render_spans_row(frame.buffer_mut(), tab_area, &spans, theme::BG_HEADER);

        // ── Breadcrumb / context strip ─────────────────────────────────
        let mut crumbs = vec![Span::styled(
            "  ",
            Style::default().bg(theme::BG_BREADCRUMB),
        )];
        let file_path = &self.active_file().file_path;
        if file_path.is_empty() {
            crumbs.push(Span::styled(
                "untitled",
                Style::default()
                    .fg(theme::TEXT_BRIGHT)
                    .bg(theme::BG_BREADCRUMB)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            let path = Path::new(file_path);
            let mut count = 0usize;
            for component in path.components() {
                if !matches!(
                    component,
                    std::path::Component::RootDir | std::path::Component::CurDir
                ) {
                    count += 1;
                }
            }
            if count == 0 {
                crumbs.push(Span::styled(
                    file_path.as_str(),
                    Style::default()
                        .fg(theme::TEXT_BRIGHT)
                        .bg(theme::BG_BREADCRUMB)
                        .add_modifier(Modifier::BOLD),
                ));
            } else {
                let mut idx = 0usize;
                for component in path.components() {
                    if matches!(
                        component,
                        std::path::Component::RootDir | std::path::Component::CurDir
                    ) {
                        continue;
                    }
                    let is_last = idx + 1 == count;
                    if idx > 0 {
                        crumbs.push(Span::styled(
                            "  ›  ",
                            Style::default().fg(theme::BORDER).bg(theme::BG_BREADCRUMB),
                        ));
                    }
                    let style = if is_last {
                        Style::default()
                            .fg(theme::TEXT_BRIGHT)
                            .bg(theme::BG_BREADCRUMB)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                            .fg(theme::TEXT_MUTED)
                            .bg(theme::BG_BREADCRUMB)
                    };
                    crumbs.push(Span::styled(component.as_os_str().to_string_lossy(), style));
                    idx += 1;
                }
            }
        }
        let dirty = self.active_document().is_dirty();
        if dirty {
            crumbs.push(Span::styled(
                "  ● unsaved",
                Style::default()
                    .fg(theme::ORANGE)
                    .bg(theme::BG_BREADCRUMB)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        let crumb_left: usize = crumbs.iter().map(|s| fast_str_width(&s.content)).sum();
        let mut right = Vec::new();
        if let Some(ref info) = self.server_info {
            let server_name = Self::sanitize_single_line(&info.name);
            if !server_name.is_empty() {
                right.push(Span::styled(
                    "● ",
                    Style::default().fg(theme::GREEN).bg(theme::BG_BREADCRUMB),
                ));
                right.push(Span::styled(
                    server_name,
                    Style::default()
                        .fg(theme::TEXT_MUTED)
                        .bg(theme::BG_BREADCRUMB),
                ));
                right.push(Span::styled(
                    "   ",
                    Style::default().bg(theme::BG_BREADCRUMB),
                ));
            }
        }
        right.push(Span::styled(
            "UTF-8  ·  LF  ",
            Style::default()
                .fg(theme::TEXT_DIM)
                .bg(theme::BG_BREADCRUMB),
        ));
        let right_width: usize = right.iter().map(|s| fast_str_width(&s.content)).sum();
        let width = crumb_area.width as usize;
        if crumb_left + right_width <= width {
            let gap = width - crumb_left - right_width;
            if gap > 0 {
                crumbs.push(Span::styled(
                    spaces(gap),
                    Style::default().bg(theme::BG_BREADCRUMB),
                ));
            }
            crumbs.extend(right);
        }
        render_spans_row(
            frame.buffer_mut(),
            crumb_area,
            &crumbs,
            theme::BG_BREADCRUMB,
        );
    }

    pub(super) fn language_label(path: &str) -> &'static str {
        crate::language::Language::display_label_for_path(path)
    }

    fn draw_footer(&self, frame: &mut Frame, area: Rect, current_line: usize, current_col: usize) {
        if area.height < 3 || area.width == 0 {
            return;
        }
        let status_area = Rect::new(area.x, area.y, area.width, 1);
        let message_area = Rect::new(area.x, area.y + 1, area.width, 1);
        let hint_area = Rect::new(area.x, area.y + 2, area.width, 1);
        let width = area.width as usize;

        // ── Status line ────────────────────────────────────────────────
        let (mode_label, mode_color) = match self.active_document().mode {
            Mode::Normal => (" NORMAL ", theme::ACCENT),
            Mode::Insert => (" INSERT ", theme::GREEN),
            Mode::Visual => (" VISUAL ", theme::PURPLE),
            Mode::Exiting => (" EXITING ", theme::RED),
        };
        let mut left = vec![
            Span::styled(
                mode_label,
                Style::default()
                    .fg(theme::BG_DEEP)
                    .bg(mode_color)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("  ", Style::default().bg(theme::BG_HEADER)),
        ];
        let file_name: &str = if self.active_file().file_path.is_empty() {
            "untitled"
        } else {
            Path::new(&self.active_file().file_path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&self.active_file().file_path)
        };
        left.push(Span::styled(
            file_name,
            Style::default()
                .fg(theme::TEXT_BRIGHT)
                .bg(theme::BG_HEADER)
                .add_modifier(Modifier::BOLD),
        ));
        if self.active_document().is_dirty() {
            left.push(Span::styled(
                " ●",
                Style::default()
                    .fg(theme::ORANGE)
                    .bg(theme::BG_HEADER)
                    .add_modifier(Modifier::BOLD),
            ));
        }

        let (errors, warnings) = self.diagnostic_counts();
        let mut right = Vec::new();
        if errors > 0 {
            right.push(Span::styled(
                format!("✖ {errors}"),
                Style::default()
                    .fg(theme::RED)
                    .bg(theme::BG_HEADER)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        if warnings > 0 {
            if !right.is_empty() {
                right.push(Span::styled("  ", Style::default().bg(theme::BG_HEADER)));
            }
            right.push(Span::styled(
                format!("▲ {warnings}"),
                Style::default()
                    .fg(theme::YELLOW)
                    .bg(theme::BG_HEADER)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        if right.is_empty() {
            right.push(Span::styled(
                "✓ clean",
                Style::default().fg(theme::GREEN).bg(theme::BG_HEADER),
            ));
        }
        right.push(Span::styled(
            "  │  ",
            Style::default().fg(theme::BORDER).bg(theme::BG_HEADER),
        ));
        right.push(Span::styled(
            format!("Ln {current_line}, Col {current_col}"),
            Style::default().fg(theme::TEXT).bg(theme::BG_HEADER),
        ));
        right.push(Span::styled(
            "  │  ",
            Style::default().fg(theme::BORDER).bg(theme::BG_HEADER),
        ));
        right.push(Span::styled(
            format!("{}  ", Self::language_label(&self.active_file().file_path)),
            Style::default().fg(theme::CYAN).bg(theme::BG_HEADER),
        ));

        let left_width: usize = left.iter().map(|s| fast_str_width(&s.content)).sum();
        let right_width: usize = right.iter().map(|s| fast_str_width(&s.content)).sum();
        if left_width + right_width <= width {
            let gap = width - left_width - right_width;
            if gap > 0 {
                left.push(Span::styled(
                    spaces(gap),
                    Style::default().bg(theme::BG_HEADER),
                ));
            }
            left.extend(right);
        }
        render_spans_row(frame.buffer_mut(), status_area, &left, theme::BG_HEADER);

        // ── Message / diagnostics line ─────────────────────────────────
        let logs = self.build_logs_footer();
        let mut message_spans = vec![Span::styled("  ", Style::default().bg(theme::SURFACE))];
        if logs.spans.is_empty() {
            message_spans.push(Span::styled(
                "Ready",
                Style::default()
                    .fg(theme::TEXT_DIM)
                    .bg(theme::SURFACE)
                    .add_modifier(Modifier::ITALIC),
            ));
        } else {
            message_spans.extend(logs.spans);
        }
        render_spans_row(
            frame.buffer_mut(),
            message_area,
            &message_spans,
            theme::SURFACE,
        );

        // ── Key hints line ─────────────────────────────────────────────
        self.render_footer_hint_row(frame.buffer_mut(), hint_area);
    }

    fn render_footer_hint_row(&self, buf: &mut ratatui::buffer::Buffer, area: Rect) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let y = area.y;
        let max_x = area.x + area.width;
        let bg = theme::BG_BREADCRUMB;
        let (text, accent): (&'static str, Color) = match self.focus_target() {
            FocusTarget::EditorSearch => {
                if let Some(input) = &self.active_document().search_input {
                    let prefix = if input.forward { "/ " } else { "? " };
                    let mut x =
                        write_str_to_row(buf, area.x, y, max_x, "  ", Style::default().bg(bg));
                    x = write_str_to_row(
                        buf,
                        x,
                        y,
                        max_x,
                        prefix,
                        Style::default()
                            .fg(theme::YELLOW)
                            .bg(bg)
                            .add_modifier(Modifier::BOLD),
                    );
                    x = write_str_to_row(
                        buf,
                        x,
                        y,
                        max_x,
                        &input.query,
                        Style::default().fg(theme::TEXT_BRIGHT).bg(bg),
                    );
                    x = write_str_to_row(
                        buf,
                        x,
                        y,
                        max_x,
                        "▏",
                        Style::default().fg(theme::YELLOW).bg(bg),
                    );
                    fill_row_rest(buf, x, y, max_x, Style::default().bg(bg));
                    return;
                }
                return;
            }
            FocusTarget::Explorer => (
                "(j/k) move / (Enter) open / (h/l) collapse/expand / (Space e/Esc) close",
                theme::CYAN,
            ),
            FocusTarget::CloseTabConfirm => (
                "(y) save & close / (n/q) discard / (Esc) cancel",
                theme::RED,
            ),
            FocusTarget::ShowMessageRequest => (
                "(j/k/1-9) select / (Enter) confirm / (Esc/q) dismiss",
                theme::CYAN,
            ),
            FocusTarget::HelpPopup => (
                "(h/j/k/l/w/b) move / (gg/G) ends / (v/y) visual-yank / (/) search / (q/Esc/F1) close",
                theme::CYAN,
            ),
            FocusTarget::HoverPopup => (
                "(h/j/k/l/w/b) move / (gg/G) ends / (v/y) visual-yank / (/) search / (f/t/{/}) / (q/Esc) close",
                theme::CYAN,
            ),
            FocusTarget::CodeActions => match self.active_file().code_actions {
                CodeActionUiState::Open(_) => (
                    "(j/k/↑/↓) select / (Enter) apply / (Esc) close",
                    theme::PURPLE,
                ),
                CodeActionUiState::Pending { .. } => ("(Esc) cancel", theme::YELLOW),
                CodeActionUiState::Closed => ("", theme::ACCENT),
            },
            FocusTarget::CompletionDocs => (
                "(h/j/k/l/w/b) move / (gg/G) ends / (v/y) yank / (/) search / (Enter/Tab) accept / (F2/Esc) list",
                theme::YELLOW,
            ),
            FocusTarget::CompletionList => (
                "(↑/↓) select / (F2) focus docs / (Enter/Tab) accept / (Esc) close",
                theme::CYAN,
            ),
            FocusTarget::ModeExiting => ("(y) save & quit / (n/q) quit", theme::RED),
            FocusTarget::Editor => match self.active_document().mode {
                Mode::Normal => match self.active_document().pending_operator {
                    Some(op) => pending_operator_hint(op),
                    None => (
                        "(i) insert / (v) visual / (<Space>e) files / (gt) tabs / (C-s) save",
                        theme::ACCENT,
                    ),
                },
                Mode::Insert => ("(Esc) normal / (Ctrl+Space) complete", theme::GREEN),
                Mode::Exiting => ("(y) save & quit / (n/q) quit", theme::RED),
                Mode::Visual => match self.active_document().pending_operator {
                    Some(op) => pending_operator_hint(op),
                    None => (
                        "(d) delete / (y) yank / (c) change / (<Space>l) lsp / (Esc) normal",
                        theme::PURPLE,
                    ),
                },
            },
            FocusTarget::InitInput | FocusTarget::InitMenu => {
                return;
            }
        };

        Self::render_hint_text_row(buf, area, text, accent, bg);
    }

    fn render_hint_text_row(
        buf: &mut ratatui::buffer::Buffer,
        area: Rect,
        text: &str,
        accent: Color,
        bg: Color,
    ) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let y = area.y;
        let max_x = area.x + area.width;
        let key_style = Style::default()
            .fg(accent)
            .bg(bg)
            .add_modifier(Modifier::BOLD);
        let desc_style = Style::default().fg(theme::TEXT_MUTED).bg(bg);
        let mut x = write_str_to_row(buf, area.x, y, max_x, "  ", Style::default().bg(bg));
        let mut rest = text;
        while !rest.is_empty() && x < max_x {
            let Some(pos) = rest.find(['(', '<']) else {
                x = write_str_to_row(buf, x, y, max_x, rest, desc_style);
                break;
            };
            if pos > 0 {
                x = write_str_to_row(buf, x, y, max_x, &rest[..pos], desc_style);
            }
            let close = if rest.as_bytes()[pos] == b'(' {
                ')'
            } else {
                '>'
            };
            if let Some(rel_end) = rest[pos + 1..].find(close) {
                let end = pos + 1 + rel_end + 1;
                x = write_str_to_row(buf, x, y, max_x, &rest[pos..end], key_style);
                rest = &rest[end..];
            } else {
                x = write_str_to_row(buf, x, y, max_x, &rest[pos..], desc_style);
                break;
            }
        }
        fill_row_rest(buf, x, y, max_x, Style::default().bg(bg));
    }

    pub(super) fn popup_shadow(frame: &mut Frame, rect: Rect) {
        let area = frame.area();
        let x = rect.x.saturating_add(1);
        let y = rect.y.saturating_add(1);
        let max_x = area.x.saturating_add(area.width);
        let max_y = area.y.saturating_add(area.height);
        if x >= max_x || y >= max_y || rect.width == 0 || rect.height == 0 {
            return;
        }
        let width = rect.width.min(max_x.saturating_sub(x));
        let height = rect.height.min(max_y.saturating_sub(y));
        if width > 0 && height > 0 {
            frame.render_widget(
                Block::default().style(Style::default().bg(theme::SHADOW)),
                Rect::new(x, y, width, height),
            );
        }
    }

    fn draw_confirm_dialog(frame: &mut Frame, area: Rect, dialog: ConfirmDialog<'_>) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let ConfirmDialog {
            title,
            question,
            save_key,
            save_label,
            discard_key,
            discard_label,
            accent,
        } = dialog;
        let hint = "Enter / Y confirm   ·   N / Q discard   ·   Esc cancel";
        let actions_w = fast_str_width(save_key)
            + fast_str_width(save_label)
            + fast_str_width(discard_key)
            + fast_str_width(discard_label)
            + 12;
        let content_w = fast_str_width(question)
            .max(actions_w)
            .max(fast_str_width(hint));
        let max_w = area.width.saturating_sub(2).max(1).min(area.width);
        let popup_width = u16::try_from(content_w.saturating_add(10).clamp(20, 68))
            .unwrap_or(68)
            .min(max_w);
        let popup_height = 8u16.min(area.height);
        let x = area.x + area.width.saturating_sub(popup_width) / 2;
        let y = area.y + area.height.saturating_sub(popup_height) / 2;
        let popup_rect = Rect::new(x, y, popup_width, popup_height);
        Self::popup_shadow(frame, popup_rect);

        let lines = vec![
            Line::from(""),
            Line::from(Span::styled(
                question.to_string(),
                Style::default()
                    .fg(theme::TEXT_BRIGHT)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(vec![
                Span::styled(format!(" {save_key} "), theme::key_style(theme::GREEN)),
                Span::styled(
                    format!(" {save_label}     "),
                    Style::default().fg(theme::TEXT),
                ),
                Span::styled(format!(" {discard_key} "), theme::key_style(theme::YELLOW)),
                Span::styled(
                    format!(" {discard_label} "),
                    Style::default().fg(theme::TEXT),
                ),
            ]),
            Line::from(""),
            Line::from(Span::styled(hint, Style::default().fg(theme::TEXT_DIM))),
        ];
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(accent))
            .title(Span::styled(
                title.to_string(),
                Style::default().fg(accent).add_modifier(Modifier::BOLD),
            ))
            .style(Style::default().bg(theme::OVERLAY));
        let paragraph = Paragraph::new(lines)
            .alignment(Alignment::Center)
            .block(block)
            .wrap(Wrap { trim: false });
        frame.render_widget(Clear, popup_rect);
        frame.render_widget(paragraph, popup_rect);
    }

    fn completion_popup_visible(&self) -> bool {
        matches!(self.active_document().mode, Mode::Insert)
            && !self.explorer.open
            && matches!(self.active_file().completion, CompletionUiState::Open(_))
    }

    pub(super) fn draw_hover_popup(&self, frame: &mut Frame, area: Rect, cursor: CursorVisibility) {
        if let Some(ref pane) = self.active_document().hover_popup {
            Self::draw_read_only_surface(
                frame,
                area,
                pane,
                "Documentation",
                HOVER_MAX_INNER_WIDTH,
                HOVER_MAX_HEIGHT,
                cursor,
            );
        }
    }
    pub(super) fn draw_help_popup(&self, frame: &mut Frame, area: Rect, cursor: CursorVisibility) {
        if let Some(ref pane) = self.active_document().help_popup {
            Self::draw_read_only_surface(
                frame,
                area,
                pane,
                "Help",
                HELP_MAX_INNER_WIDTH,
                HELP_MAX_HEIGHT,
                cursor,
            );
        }
    }
    fn draw_read_only_surface(
        frame: &mut Frame,
        area: Rect,
        pane: &FloatingPane,
        label: &str,
        max_width: usize,
        max_height: usize,
        cursor: CursorVisibility,
    ) {
        let popup_rect = Self::floating_pane_rect(area, pane, max_width, max_height);
        let title = match pane.search_prompt() {
            Some((query, forward)) => {
                format!(
                    " {label} [RO]  {}{} ",
                    if forward { '/' } else { '?' },
                    query
                )
            }
            None => format!(" {label} [RO] "),
        };
        Self::popup_shadow(frame, popup_rect);
        let options = crate::render::TextViewOptions {
            title: Some(title),
            border: true,
            border_style: Style::default().fg(theme::BORDER_FOCUS),
            title_style: Style::default()
                .fg(theme::ACCENT_BRIGHT)
                .bg(theme::OVERLAY)
                .add_modifier(Modifier::BOLD),
            background: Some(theme::OVERLAY),
            base_style: crate::render::decorations::doc_text_style().bg(theme::OVERLAY),
            show_cursor: cursor == CursorVisibility::Visible,
            clear: true,
            line_numbers: false,
        };
        if let Some(position) = crate::render::draw_text_view(
            frame,
            popup_rect,
            &pane.view,
            pane.buffer.text(),
            pane.buffer.styles(),
            &options,
        ) && area.width > 0
            && area.height > 0
        {
            frame.set_cursor_position(Position::new(
                position.x.clamp(area.x, area.right().saturating_sub(1)),
                position.y.clamp(area.y, area.bottom().saturating_sub(1)),
            ));
        }
    }
    pub(super) fn tab_bar_spans(&self) -> Vec<Span<'static>> {
        let mut spans = Vec::new();
        for (idx, doc) in self.documents.iter().enumerate() {
            let name = if doc.file.file_path.is_empty() {
                "untitled".to_string()
            } else {
                Path::new(&doc.file.file_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| doc.file.file_path.clone())
            };
            let (truncated, _) = name.unicode_truncate(22);
            let name = if truncated.len() < name.len() {
                format!("{truncated}…")
            } else {
                name
            };
            let dirty = doc.is_dirty();
            if idx == self.active_document {
                spans.push(Span::styled(
                    "▌",
                    Style::default()
                        .fg(theme::ACCENT)
                        .bg(theme::TAB_ACTIVE_BG)
                        .add_modifier(Modifier::BOLD),
                ));
                spans.push(Span::styled(
                    format!(" {name} "),
                    Style::default()
                        .fg(theme::TEXT_BRIGHT)
                        .bg(theme::TAB_ACTIVE_BG)
                        .add_modifier(Modifier::BOLD),
                ));
                if dirty {
                    spans.push(Span::styled(
                        "●",
                        Style::default()
                            .fg(theme::YELLOW)
                            .bg(theme::TAB_ACTIVE_BG)
                            .add_modifier(Modifier::BOLD),
                    ));
                }
                spans.push(Span::styled(" ", Style::default().bg(theme::TAB_ACTIVE_BG)));
            } else {
                spans.push(Span::styled(
                    format!("  {name} "),
                    Style::default().fg(theme::TEXT_MUTED).bg(theme::BG_HEADER),
                ));
                if dirty {
                    spans.push(Span::styled(
                        "●",
                        Style::default().fg(theme::ORANGE).bg(theme::BG_HEADER),
                    ));
                }
            }
            spans.push(Span::styled(" ", Style::default().bg(theme::BG_HEADER)));
        }
        spans
    }
    pub(super) fn completion_kind_badge(kind: Option<CompletionItemKind>) -> (&'static str, Color) {
        match kind {
            Some(CompletionItemKind::Function) => ("fn ", theme::ACCENT),
            Some(CompletionItemKind::Method) => ("mth", theme::CYAN),
            Some(CompletionItemKind::Constructor) => ("new", theme::TEAL),
            Some(CompletionItemKind::Field) => ("fld", theme::PURPLE),
            Some(CompletionItemKind::Property) => ("prp", theme::PURPLE),
            Some(CompletionItemKind::EnumMember) => ("mem", theme::PURPLE),
            Some(CompletionItemKind::Variable) => ("var", theme::GREEN),
            Some(CompletionItemKind::Constant) => ("cst", theme::TEAL),
            Some(CompletionItemKind::Value) => ("val", theme::GREEN),
            Some(CompletionItemKind::Struct) => ("str", theme::YELLOW),
            Some(CompletionItemKind::Class) => ("cls", theme::YELLOW),
            Some(CompletionItemKind::Interface) => ("trt", theme::YELLOW),
            Some(CompletionItemKind::Enum) => ("enm", theme::YELLOW),
            Some(CompletionItemKind::TypeParameter) => ("typ", theme::ORANGE),
            Some(CompletionItemKind::Module) => ("mod", theme::CYAN),
            Some(CompletionItemKind::File) => ("fil", theme::CYAN),
            Some(CompletionItemKind::Folder) => ("dir", theme::CYAN),
            Some(CompletionItemKind::Keyword) => ("kw ", theme::RED),
            Some(CompletionItemKind::Operator) => ("op ", theme::RED),
            Some(CompletionItemKind::Snippet) => ("snp", theme::TEAL),
            Some(CompletionItemKind::Unit) => ("unt", theme::TEXT_MUTED),
            Some(CompletionItemKind::Color) => ("clr", theme::PINK),
            Some(CompletionItemKind::Reference) => ("ref", theme::TEXT_MUTED),
            Some(CompletionItemKind::Event) => ("evt", theme::ORANGE),
            Some(CompletionItemKind::Text) => ("txt", theme::TEXT_MUTED),
            Some(CompletionItemKind::Custom(_)) | None => (" · ", theme::TEXT_DIM),
        }
    }
    pub(super) fn is_completion_deprecated(item: &CompletionItem) -> bool {
        item.tags
            .as_ref()
            .is_some_and(|tags| tags.contains(&CompletionItemTag::Deprecated))
    }
    pub(super) fn completion_inline_detail(item: &CompletionItem) -> Option<&str> {
        item.detail.as_deref().or_else(|| {
            item.label_details
                .as_ref()
                .and_then(|ld| ld.description.as_deref())
        })
    }
    pub(super) fn formatted_doc_text_cached(
        &mut self,
        doc: &Documentation,
    ) -> Rc<crate::text::ReadOnlyText> {
        formatted_doc_text_cached_in(&mut self.active_file_mut().doc_lines_cache, doc)
    }
    pub(super) fn completion_item_inner_width(item: &CompletionItem) -> usize {
        let label_w = fast_str_width(&Self::sanitize_single_line(&item.label));
        let label_detail_w = item
            .label_details
            .as_ref()
            .and_then(|ld| ld.detail.as_deref())
            .map(|d| fast_str_width(&Self::sanitize_single_line(d)))
            .unwrap_or(0);
        let detail_w = Self::completion_inline_detail(item)
            .map(|d| {
                let sanitized = Self::sanitize_single_line(d);
                if sanitized.is_empty() {
                    0
                } else {
                    fast_str_width(&sanitized).min(28) + 2
                }
            })
            .unwrap_or(0);
        // 1 left pad + 3 badge + 1 space + label + label_details + detail + 1 right pad
        1 + 3 + 1 + label_w + label_detail_w + detail_w + 1
    }
    pub(super) fn compute_completion_popup_inner_width(
        items: &[CompletionItem],
        indices: &[usize],
    ) -> usize {
        indices
            .iter()
            .filter_map(|&idx| items.get(idx))
            .map(Self::completion_item_inner_width)
            .max()
            .unwrap_or(18)
            .clamp(22, 62)
    }
    pub(super) fn draw_completion_popup(
        &self,
        frame: &mut Frame,
        area: Rect,
        text_area: Rect,
        completion_doc_rect: Option<Rect>,
        doc_cursor: CursorVisibility,
    ) {
        let Some(popup_rect) = self.completion_popup_rect(area, text_area) else {
            return;
        };
        let CompletionUiState::Open(ref completion) = self.active_file().completion else {
            return;
        };
        const MAX_VISIBLE: usize = 10;
        let surface_bg = theme::OVERLAY;
        let selected_bg = theme::SELECTION_BG;
        let border_color = theme::BORDER_FOCUS;
        let prefix = self.identifier_prefix_at_cursor();
        let prefix_lower = prefix.to_lowercase();
        let visible_count = completion.filtered_indices.len().min(MAX_VISIBLE);
        let inner_width = popup_rect.width.saturating_sub(2) as usize;
        let items: Vec<ListItem> = completion
            .filtered_indices
            .iter()
            .enumerate()
            .skip(completion.scroll_offset)
            .take(visible_count)
            .filter_map(|(vis_idx, &item_idx)| {
                let item = completion.all_items.get(item_idx)?;
                let is_selected = vis_idx == completion.selected;
                let deprecated = Self::is_completion_deprecated(item);
                let row_bg = if is_selected { selected_bg } else { surface_bg };
                let (badge, badge_color) = Self::completion_kind_badge(item.kind);
                let mut base_fg = if is_selected {
                    theme::TEXT_BRIGHT
                } else {
                    theme::TEXT
                };
                let mut label_style = Style::default().bg(row_bg).fg(base_fg);
                if deprecated {
                    base_fg = theme::TEXT_DIM;
                    label_style = Style::default()
                        .bg(row_bg)
                        .fg(base_fg)
                        .add_modifier(Modifier::CROSSED_OUT);
                } else if is_selected {
                    label_style = label_style.add_modifier(Modifier::BOLD);
                }

                let lead = if is_selected { "▌" } else { " " };
                let lead_color = if is_selected {
                    theme::ACCENT_BRIGHT
                } else {
                    theme::TEXT_DIM
                };
                let mut spans = vec![
                    Span::styled(
                        lead,
                        Style::default()
                            .bg(row_bg)
                            .fg(lead_color)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        badge,
                        Style::default()
                            .bg(row_bg)
                            .fg(badge_color)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(" ", Style::default().bg(row_bg)),
                ];

                let mut used_width = 5usize;
                let sanitized_label = Self::sanitize_single_line(&item.label);
                used_width += fast_str_width(&sanitized_label);
                if !deprecated
                    && let Some(split_byte) =
                        prefix_highlight_split_byte(&sanitized_label, &prefix_lower)
                {
                    let highlight_fg = if is_selected {
                        theme::YELLOW
                    } else {
                        theme::CYAN
                    };
                    spans.push(Span::styled(
                        sanitized_label[..split_byte].to_string(),
                        Style::default()
                            .bg(row_bg)
                            .fg(highlight_fg)
                            .add_modifier(Modifier::BOLD),
                    ));
                    if split_byte < sanitized_label.len() {
                        spans.push(Span::styled(
                            sanitized_label[split_byte..].to_string(),
                            label_style,
                        ));
                    }
                } else {
                    spans.push(Span::styled(sanitized_label, label_style));
                }

                if let Some(ref ld) = item.label_details
                    && let Some(ref ld_detail) = ld.detail
                {
                    let sanitized_ld_detail = Self::sanitize_single_line(ld_detail);
                    if !sanitized_ld_detail.is_empty() {
                        let muted = Style::default().bg(row_bg).fg(if is_selected {
                            theme::TEXT
                        } else {
                            theme::TEXT_MUTED
                        });
                        used_width += fast_str_width(&sanitized_ld_detail);
                        spans.push(Span::styled(sanitized_ld_detail, muted));
                    }
                }

                if let Some(detail) = Self::completion_inline_detail(item) {
                    let sanitized_detail = Self::sanitize_single_line(detail);
                    if !sanitized_detail.is_empty() {
                        let max_detail_w = inner_width.saturating_sub(used_width + 3).min(28);
                        if max_detail_w >= 4 {
                            let (shown, shown_w) = sanitized_detail.unicode_truncate(max_detail_w);
                            let pad = inner_width.saturating_sub(used_width + shown_w + 1).max(1);
                            let detail_fg = if is_selected {
                                theme::TEXT_MUTED
                            } else {
                                theme::TEXT_DIM
                            };
                            spans.push(Span::styled(" ".repeat(pad), Style::default().bg(row_bg)));
                            spans.push(Span::styled(
                                shown.to_string(),
                                Style::default().bg(row_bg).fg(detail_fg),
                            ));
                        }
                    }
                }

                Some(ListItem::new(Line::from(spans)).style(Style::default().bg(row_bg)))
            })
            .collect();

        let title = format!(
            " Completions ({}/{}) ",
            completion.selected + 1,
            completion.filtered_indices.len()
        );
        let list = List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(border_color))
                .title(Span::styled(
                    title,
                    Style::default()
                        .fg(theme::ACCENT_BRIGHT)
                        .bg(surface_bg)
                        .add_modifier(Modifier::BOLD),
                ))
                .style(Style::default().bg(surface_bg)),
        );
        Self::popup_shadow(frame, popup_rect);
        frame.render_widget(Clear, popup_rect);
        frame.render_widget(list, popup_rect);

        if let Some(doc_rect) = completion_doc_rect {
            self.draw_completion_doc_pane(frame, area, doc_rect, doc_cursor);
        }
    }
    fn build_completion_doc_buffer_with_formatted(
        item: &CompletionItem,
        formatted_doc: Option<&crate::text::ReadOnlyText>,
        loading_state: DocLoadingState,
        inner_width: usize,
    ) -> crate::text::ReadOnlyText {
        use crate::render::decorations::StyledTextBuilder;
        let mut builder = StyledTextBuilder::new();
        let (badge, badge_color) = Self::completion_kind_badge(item.kind);
        let badge_style = Style::default()
            .fg(badge_color)
            .add_modifier(Modifier::BOLD);
        let label_style = Style::default()
            .fg(theme::TEXT_BRIGHT)
            .add_modifier(Modifier::BOLD);
        let sanitized_label = Self::sanitize_single_line(&item.label);
        builder.push_line_segments(&[
            (badge, badge_style),
            (" ", Style::default()),
            (sanitized_label.as_str(), label_style),
        ]);
        if let Some(ref detail) = item.detail {
            let sanitized_detail = Self::sanitize_single_line(detail);
            if !sanitized_detail.is_empty() {
                builder
                    .push_styled_line(&sanitized_detail, Style::default().fg(theme::ACCENT_BRIGHT));
            }
        }
        let divider_style = Style::default().fg(theme::BORDER);
        if let Some(formatted) = formatted_doc {
            if inner_width > 0 {
                builder.push_styled_line(&"─".repeat(inner_width), divider_style);
            }
            builder.push_styled_text(formatted);
        } else if let Some(ref doc) = item.documentation {
            if inner_width > 0 {
                builder.push_styled_line(&"─".repeat(inner_width), divider_style);
            }
            let formatted = documentation_to_read_only(doc);
            builder.push_styled_text(&formatted);
        } else if loading_state == DocLoadingState::Loading {
            if inner_width > 0 {
                builder.push_styled_line(&"─".repeat(inner_width), divider_style);
            }
            builder.push_styled_line(
                "Loading documentation...",
                Style::default()
                    .fg(theme::TEXT_DIM)
                    .add_modifier(Modifier::ITALIC),
            );
        }
        builder.finish()
    }
    #[cfg(test)]
    pub(super) fn cached_completion_doc_buffer(
        &mut self,
        item: &CompletionItem,
        loading_state: DocLoadingState,
        inner_width: usize,
    ) -> Rc<crate::text::ReadOnlyText> {
        let file = self.active_file_mut();
        cached_completion_doc_entry_in(
            &mut file.doc_lines_cache,
            &mut file.completion_doc_cache,
            &mut file.next_completion_doc_gen,
            item,
            loading_state,
            inner_width,
        )
        .0
    }
    fn draw_completion_doc_pane(
        &self,
        frame: &mut Frame,
        area: Rect,
        doc_rect: Rect,
        cursor: CursorVisibility,
    ) {
        let CompletionUiState::Open(ref completion) = self.active_file().completion else {
            return;
        };
        let surface_bg = theme::OVERLAY;
        let border_color = theme::BORDER_FOCUS;
        let doc_focused = completion.doc_focused;
        let title = match completion.doc_pane.search_prompt() {
            Some((query, forward)) => {
                format!("Docs [RO] {}{}", if forward { '/' } else { '?' }, query)
            }
            None if doc_focused => "Docs [RO] (focused)".to_string(),
            None => "Docs [RO]".to_string(),
        };
        let options = crate::render::TextViewOptions {
            title: Some(title),
            border: true,
            border_style: Style::default().fg(if doc_focused {
                theme::YELLOW
            } else {
                border_color
            }),
            title_style: Style::default()
                .fg(theme::ACCENT_BRIGHT)
                .bg(surface_bg)
                .add_modifier(Modifier::BOLD),
            background: Some(surface_bg),
            base_style: crate::render::decorations::doc_text_style().bg(surface_bg),
            show_cursor: doc_focused && cursor == CursorVisibility::Visible,
            clear: true,
            line_numbers: false,
        };
        Self::popup_shadow(frame, doc_rect);
        if let Some(position) = crate::render::draw_text_view(
            frame,
            doc_rect,
            &completion.doc_pane.view,
            completion.doc_pane.buffer.text(),
            completion.doc_pane.buffer.styles(),
            &options,
        ) && area.width > 0
            && area.height > 0
        {
            frame.set_cursor_position(Position::new(
                position.x.clamp(area.x, area.right().saturating_sub(1)),
                position.y.clamp(area.y, area.bottom().saturating_sub(1)),
            ));
        }
    }
    pub(super) fn draw_show_message_popup(
        &self,
        frame: &mut Frame,
        area: Rect,
        request: &ShowMessageRequestState,
    ) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        const MAX_VISIBLE: usize = 8;
        let msg = Self::sanitize_single_line(&request.message);
        let hint = "Enter: choose / Esc: dismiss / j,k or 1-9: navigate";
        let sanitized_actions: Vec<String> = request
            .actions
            .iter()
            .map(|action| Self::sanitize_single_line(&action.title))
            .collect();
        let selected = if sanitized_actions.is_empty() {
            0
        } else {
            request.selected.min(sanitized_actions.len() - 1)
        };
        let initial_visible = sanitized_actions.len().min(MAX_VISIBLE);
        let initial_start = selected
            .saturating_sub(initial_visible.saturating_sub(1))
            .min(sanitized_actions.len().saturating_sub(initial_visible));
        let max_w = u16::try_from(
            std::iter::once(fast_str_width(&msg))
                .chain(std::iter::once(fast_str_width(hint)))
                .chain(
                    sanitized_actions
                        .iter()
                        .enumerate()
                        .skip(initial_start)
                        .take(initial_visible)
                        .map(|(idx, title)| {
                            let prefix_w = (idx + 1).to_string().len() + 2;
                            prefix_w + fast_str_width(title)
                        }),
                )
                .max()
                .unwrap_or(32)
                .clamp(32, 76),
        )
        .unwrap_or(76);
        let popup_width = max_w.saturating_add(4).min(area.width);
        let inner_width = popup_width.saturating_sub(2).max(1) as usize;
        let msg_rows = wrapped_line_count(&msg, inner_width);
        let hint_rows = wrapped_line_count(hint, inner_width);
        let max_inner_height = area.height.saturating_sub(2) as usize;
        let fixed_rows = msg_rows
            .saturating_add(1 /* blank */)
            .saturating_add(hint_rows);
        let visible_count = sanitized_actions
            .len()
            .min(MAX_VISIBLE)
            .min(max_inner_height.saturating_sub(fixed_rows));
        let popup_height =
            u16::try_from(fixed_rows.saturating_add(visible_count).saturating_add(2))
                .unwrap_or(u16::MAX)
                .min(area.height);
        let x = area.x + (area.width.saturating_sub(popup_width)) / 2;
        let y = area.y + (area.height.saturating_sub(popup_height)) / 2;
        let popup_rect = Rect::new(x, y, popup_width, popup_height);
        let mut lines = vec![
            Line::from(Span::styled(msg, Style::default().fg(theme::TEXT_BRIGHT))),
            Line::from(""),
        ];
        let start = if visible_count == 0 {
            0
        } else {
            selected
                .saturating_sub(visible_count.saturating_sub(1))
                .min(sanitized_actions.len().saturating_sub(visible_count))
        };
        for (offset, title) in sanitized_actions
            .iter()
            .skip(start)
            .take(visible_count)
            .enumerate()
        {
            let idx = start + offset;
            let style = if idx == selected {
                Style::default()
                    .bg(theme::SELECTION_BG)
                    .fg(theme::TEXT_BRIGHT)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme::TEXT).bg(theme::OVERLAY)
            };
            let raw_row = format!(" {} {}", idx + 1, title);
            let (row, _) = fast_unicode_truncate(&raw_row, inner_width);
            lines.push(Line::from(Span::styled(row.to_string(), style)));
        }
        lines.push(Line::from(Span::styled(
            hint,
            Style::default().fg(theme::TEXT_DIM),
        )));
        let widget = Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(theme::BORDER_FOCUS))
                    .title(Span::styled(
                        " LSP Message ",
                        Style::default()
                            .fg(theme::ACCENT_BRIGHT)
                            .add_modifier(Modifier::BOLD),
                    ))
                    .style(theme::overlay_style()),
            )
            .style(theme::overlay_style())
            .wrap(Wrap { trim: false });
        Self::popup_shadow(frame, popup_rect);
        frame.render_widget(Clear, popup_rect);
        frame.render_widget(widget, popup_rect);
    }
    pub(super) fn draw_code_actions_loading_popup(
        &self,
        frame: &mut Frame,
        area: Rect,
        kind: CodeActionPendingKind,
    ) {
        let loading_text = match kind {
            CodeActionPendingKind::Resolving => "Applying code action...",
            CodeActionPendingKind::Fetching => "Loading code actions...",
        };
        let mut lines = vec![Line::from(Span::styled(
            loading_text,
            Style::default()
                .fg(theme::ACCENT_BRIGHT)
                .add_modifier(Modifier::BOLD),
        ))];
        if let Some(item) = self.lsp_progress.first() {
            lines.push(Line::from(Span::styled(
                Self::format_progress_item(item),
                Style::default().fg(theme::TEXT_MUTED),
            )));
        }
        lines.push(Line::from(Span::styled(
            "Press Esc to cancel",
            Style::default().fg(theme::TEXT_DIM),
        )));

        let max_line_w = u16::try_from(
            lines
                .iter()
                .map(|l| l.width())
                .max()
                .unwrap_or(24)
                .clamp(26, 60),
        )
        .unwrap_or(60);
        let popup_width = max_line_w.saturating_add(4).min(area.width);
        let popup_height = u16::try_from(lines.len().saturating_add(2))
            .unwrap_or(u16::MAX)
            .min(area.height);
        let x = area.x + (area.width.saturating_sub(popup_width)) / 2;
        let y = area.y + (area.height.saturating_sub(popup_height)) / 2;
        let popup_rect = Rect::new(x, y, popup_width, popup_height);

        let widget = Paragraph::new(lines)
            .alignment(Alignment::Center)
            .style(theme::overlay_style())
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(theme::BORDER_FOCUS))
                    .title(Span::styled(
                        " Code Actions ",
                        Style::default()
                            .fg(theme::ACCENT_BRIGHT)
                            .add_modifier(Modifier::BOLD),
                    ))
                    .style(theme::overlay_style()),
            );
        Self::popup_shadow(frame, popup_rect);
        frame.render_widget(Clear, popup_rect);
        frame.render_widget(widget, popup_rect);
    }
    pub(super) fn draw_code_actions_popup(
        &self,
        frame: &mut Frame,
        area: Rect,
        state: &CodeActionState,
    ) {
        if state.actions.is_empty() {
            return;
        }
        const MAX_VISIBLE: usize = 10;
        let visible_count = state.actions.len().min(MAX_VISIBLE);
        let popup_height = (visible_count as u16 + 2).min(area.height);

        let max_row_width = state
            .actions
            .iter()
            .skip(state.scroll_offset)
            .take(visible_count)
            .map(|action| {
                let kind_w = Self::code_action_kind_label(action)
                    .map(|k| {
                        let sanitized = Self::sanitize_single_line(k);
                        if sanitized.is_empty() {
                            0
                        } else {
                            fast_str_width(&sanitized) + 3
                        }
                    })
                    .unwrap_or(0);
                let title_w =
                    fast_str_width(&Self::sanitize_single_line(Self::code_action_title(action)));
                let pref_w = if Self::is_code_action_preferred(action) {
                    2
                } else {
                    0
                };
                let disabled_w = Self::code_action_disabled_reason(action)
                    .map(|r| fast_str_width(&Self::sanitize_single_line(r)) + 13)
                    .unwrap_or(0);
                kind_w + title_w + pref_w + disabled_w
            })
            .max()
            .unwrap_or(24)
            .clamp(28, 76) as u16;
        let popup_width = (max_row_width + 4).min(area.width);

        let x = area.x + (area.width.saturating_sub(popup_width)) / 2;
        let y = area.y + (area.height.saturating_sub(popup_height)) / 2;
        let popup_rect = Rect::new(x, y, popup_width, popup_height);

        let items: Vec<ListItem> = state
            .actions
            .iter()
            .enumerate()
            .skip(state.scroll_offset)
            .take(visible_count)
            .map(|(idx, action)| {
                let is_selected = idx == state.selected;
                let disabled = Self::code_action_disabled_reason(action);
                let mut spans = Vec::new();
                let row_bg = if is_selected {
                    theme::SELECTION_BG
                } else {
                    theme::OVERLAY
                };
                if let Some(kind) = Self::code_action_kind_label(action) {
                    let kind = Self::sanitize_single_line(kind);
                    if !kind.is_empty() {
                        let kind_color = if is_selected {
                            theme::ACCENT_BRIGHT
                        } else if kind.starts_with("quickfix") {
                            theme::YELLOW
                        } else if kind.starts_with("refactor") {
                            theme::PURPLE
                        } else {
                            theme::CYAN
                        };
                        spans.push(Span::styled(
                            format!("[{kind}] "),
                            Style::default()
                                .fg(kind_color)
                                .bg(row_bg)
                                .add_modifier(Modifier::BOLD),
                        ));
                    }
                }
                let title_style = if disabled.is_some() {
                    Style::default().fg(theme::TEXT_DIM).bg(row_bg)
                } else if is_selected {
                    Style::default()
                        .fg(theme::TEXT_BRIGHT)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme::TEXT).bg(row_bg)
                };
                spans.push(Span::styled(
                    Self::sanitize_single_line(Self::code_action_title(action)),
                    title_style,
                ));
                if Self::is_code_action_preferred(action) {
                    spans.push(Span::styled(
                        " ★",
                        Style::default().fg(theme::GREEN).bg(row_bg),
                    ));
                }
                if let Some(reason) = disabled {
                    let reason = Self::sanitize_single_line(reason);
                    spans.push(Span::styled(
                        format!(" (disabled: {reason})"),
                        Style::default().fg(theme::TEXT_DIM).bg(row_bg),
                    ));
                }
                let row_style = Style::default().bg(row_bg).fg(if is_selected {
                    theme::TEXT_BRIGHT
                } else {
                    theme::TEXT
                });
                ListItem::new(Line::from(spans)).style(row_style)
            })
            .collect();

        let title = format!(" Code Actions ({}) ", state.actions.len());
        let list = List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(theme::BORDER_FOCUS))
                .title(Span::styled(
                    title,
                    Style::default()
                        .fg(theme::ACCENT_BRIGHT)
                        .add_modifier(Modifier::BOLD),
                ))
                .style(theme::overlay_style()),
        );
        Self::popup_shadow(frame, popup_rect);
        frame.render_widget(Clear, popup_rect);
        frame.render_widget(list, popup_rect);
    }
    pub(super) fn diagnostic_severity_rank(severity: Option<DiagnosticSeverity>) -> u8 {
        match severity {
            Some(DiagnosticSeverity::Error) => 0,
            Some(DiagnosticSeverity::Warning) => 1,
            Some(DiagnosticSeverity::Information) => 2,
            Some(DiagnosticSeverity::Hint) => 3,
            Some(DiagnosticSeverity::Custom(_)) | None => 4,
        }
    }
    pub(super) fn diagnostic_color(severity: DiagnosticSeverity) -> Color {
        match severity {
            DiagnosticSeverity::Error => Color::Red,
            DiagnosticSeverity::Warning => Color::Yellow,
            DiagnosticSeverity::Information => Color::Cyan,
            DiagnosticSeverity::Hint | DiagnosticSeverity::Custom(_) => Color::DarkGray,
        }
    }
    pub(super) fn diagnostic_message_text(diag: &Diagnostic) -> &str {
        match &diag.message {
            gen_lsp_types::Message::String(s) => s.as_str(),
            gen_lsp_types::Message::MarkupContent(mc) => mc.value.as_str(),
        }
    }
    pub(super) fn line_diagnostic_severity(&self, line_no: usize) -> Option<DiagnosticSeverity> {
        if self.active_file().diagnostics.is_empty() {
            return None;
        }
        let line_u32 = u32::try_from(line_no).unwrap_or(u32::MAX);
        let first_candidate = self.first_diagnostic_candidate(line_u32);
        self.active_file().diagnostics[first_candidate..]
            .iter()
            .take_while(|d| d.range.start.line <= line_u32)
            .filter(|d| d.range.end.line >= line_u32)
            .map(|d| d.severity.unwrap_or(DiagnosticSeverity::Error))
            .min_by_key(|sev| Self::diagnostic_severity_rank(Some(*sev)))
    }
    pub(super) fn diagnostic_at_cursor_or_line(&self) -> Option<&Diagnostic> {
        if self.active_file().diagnostics.is_empty() {
            return None;
        }
        let cursor_pos = self.byte_offset_to_lsp_position(self.active_view().cursor.index);
        let first_candidate = self.first_diagnostic_candidate(cursor_pos.line);
        self.active_file().diagnostics[first_candidate..]
            .iter()
            .take_while(|d| d.range.start.line <= cursor_pos.line)
            .filter(|d| {
                d.range.start.line <= cursor_pos.line && d.range.end.line >= cursor_pos.line
            })
            .min_by_key(|d| {
                let contains_cursor = (d.range.start.line < cursor_pos.line
                    || d.range.start.character <= cursor_pos.character)
                    && (d.range.end.line > cursor_pos.line
                        || d.range.end.character >= cursor_pos.character);
                (
                    u8::from(!contains_cursor),
                    Self::diagnostic_severity_rank(d.severity),
                )
            })
    }
    pub(super) fn diagnostic_counts(&self) -> (usize, usize) {
        let file = self.active_file();
        if file.diagnostics.is_empty() {
            return (0, 0);
        }
        if file.diagnostic_prefix_max_end.len() == file.diagnostics.len() {
            return (file.diagnostic_error_count, file.diagnostic_warning_count);
        }
        let mut errors = 0;
        let mut warnings = 0;
        for d in &file.diagnostics {
            match d.severity {
                Some(DiagnosticSeverity::Error) | None => errors += 1,
                Some(DiagnosticSeverity::Warning) => warnings += 1,
                _ => {}
            }
        }
        (errors, warnings)
    }
    pub(super) fn visible_diagnostic_ranges(
        &self,
        visible_start: usize,
        visible_end: usize,
    ) -> Vec<(DiagnosticSeverity, Range<usize>)> {
        if self.active_file().diagnostics.is_empty() {
            return Vec::new();
        }
        let tree_len = self.active_buffer().tree().get_tree_len();
        let start_line = u32::try_from(
            self.active_buffer()
                .tree()
                .get_line_and_offset_at(visible_start)
                .0,
        )
        .unwrap_or(u32::MAX);
        let end_line = u32::try_from(
            self.active_buffer()
                .tree()
                .get_line_and_offset_at(visible_end.min(tree_len))
                .0,
        )
        .unwrap_or(u32::MAX);
        let first_candidate = self.first_diagnostic_candidate(start_line);
        let mut ranges = Vec::new();
        for d in self.active_file().diagnostics[first_candidate..]
            .iter()
            .take_while(|d| d.range.start.line <= end_line)
            .filter(|d| d.range.end.line >= start_line)
        {
            let start = self.lsp_position_to_byte_offset(d.range.start);
            let mut end = self.lsp_position_to_byte_offset(d.range.end);
            if end <= start {
                let rest = self.active_buffer().tree().get_bytes_starting_at(start);
                let prefix = &rest[..rest.len().min(4)];
                let step = prefix
                    .utf8_chunks()
                    .next()
                    .and_then(|chunk| chunk.valid().chars().next().map(char::len_utf8))
                    .unwrap_or(1);
                end = min(start.saturating_add(step), tree_len);
            }
            if end <= visible_start || start >= visible_end {
                continue;
            }
            let clamped_start = max(start, visible_start);
            let clamped_end = min(end, visible_end);
            if clamped_start < clamped_end {
                ranges.push((
                    d.severity.unwrap_or(DiagnosticSeverity::Error),
                    clamped_start..clamped_end,
                ));
            }
        }
        ranges
    }
    pub(super) fn sanitize_single_line(text: &str) -> String {
        let first = text
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("");
        let mut out = String::with_capacity(first.len());
        let mut chars = first.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\x1b' => match chars.peek().copied() {
                    Some('[') => {
                        chars.next();
                        for c in chars.by_ref() {
                            if ('@'..='~').contains(&c) {
                                break;
                            }
                        }
                    }
                    Some(']') => {
                        chars.next();
                        while let Some(c) = chars.next() {
                            if c == '\x07' {
                                break;
                            }
                            if c == '\x1b' && chars.peek() == Some(&'\\') {
                                chars.next();
                                break;
                            }
                        }
                    }
                    _ => {}
                },
                '\t' => out.push(' '),
                c if c.is_control() => {}
                c => out.push(c),
            }
        }
        out
    }
    pub(super) fn logs_footer_shows_server_logs(&self) -> bool {
        if self.documents.is_empty() {
            return false;
        }
        self.active_file().lsp_status_message.is_none()
            && self.lsp_progress.is_empty()
            && self.diagnostic_at_cursor_or_line().is_none()
    }
    pub(super) fn format_progress_item(item: &LspProgressItem) -> String {
        use std::fmt::Write as _;

        let mut out = Self::sanitize_single_line(&item.title);
        if let Some(pct) = item.percentage {
            let _ = write!(out, " {pct}%");
        }
        if let Some(ref msg) = item.message {
            let clean_msg = Self::sanitize_single_line(msg);
            if !clean_msg.is_empty() {
                out.push_str(": ");
                out.push_str(&clean_msg);
            }
        }
        out
    }
    pub(super) fn build_logs_footer(&self) -> Line<'_> {
        let mut spans = Vec::with_capacity(6);
        let (errors, warnings) = self.diagnostic_counts();
        if errors > 0 || warnings > 0 {
            if errors > 0 {
                spans.push(Span::styled(
                    format!("E:{errors}"),
                    Style::default().fg(theme::RED).add_modifier(Modifier::BOLD),
                ));
            }
            if warnings > 0 {
                if !spans.is_empty() {
                    spans.push(Span::raw(" "));
                }
                spans.push(Span::styled(
                    format!("W:{warnings}"),
                    Style::default()
                        .fg(theme::YELLOW)
                        .add_modifier(Modifier::BOLD),
                ));
            }
        }

        if let Some((ref msg, severity)) = self.active_file().lsp_status_message {
            if !spans.is_empty() {
                spans.push(Span::raw(" | "));
            }
            let color = match severity {
                MessageType::Error => theme::RED,
                MessageType::Warning => theme::YELLOW,
                MessageType::Info | MessageType::Log | MessageType::Custom(_) => theme::GREEN,
                MessageType::Debug => theme::ACCENT,
            };
            let single_line_msg = Self::sanitize_single_line(msg);
            spans.push(Span::styled(single_line_msg, Style::default().fg(color)));
            return Line::from(spans);
        }

        if self.lsp_progress.is_empty()
            && let Some(diag) = self.diagnostic_at_cursor_or_line()
        {
            if !spans.is_empty() {
                spans.push(Span::raw(" | "));
            }
            let color = match diag.severity.unwrap_or(DiagnosticSeverity::Error) {
                DiagnosticSeverity::Error => theme::RED,
                DiagnosticSeverity::Warning => theme::YELLOW,
                DiagnosticSeverity::Information => theme::CYAN,
                DiagnosticSeverity::Hint | DiagnosticSeverity::Custom(_) => theme::TEXT_MUTED,
            };
            let msg_text = Self::diagnostic_message_text(diag);
            let single_line_msg = Self::sanitize_single_line(msg_text);
            spans.push(Span::styled(single_line_msg, Style::default().fg(color)));
            return Line::from(spans);
        }

        if !self.lsp_progress.is_empty() {
            if !spans.is_empty() {
                spans.push(Span::raw(" | "));
            }
            let progress_text = self
                .lsp_progress
                .iter()
                .map(Self::format_progress_item)
                .collect::<Vec<_>>()
                .join(" | ");
            spans.push(Span::styled(
                progress_text,
                Style::default().fg(theme::CYAN),
            ));
            return Line::from(spans);
        }

        if let Some(ref server_info) = self.server_info {
            let server_name = Self::sanitize_single_line(&server_info.name);
            if !server_name.is_empty() {
                if !spans.is_empty() {
                    spans.push(Span::raw(" | "));
                }
                spans.push(Span::styled(server_name, Style::default().fg(theme::GREEN)));
            }
        }

        if let Some(log) = self.latest_visible_server_log() {
            if !spans.is_empty() {
                spans.push(Span::raw(" | "));
            }
            let color = match log.severity {
                MessageType::Error => theme::RED,
                MessageType::Warning => theme::YELLOW,
                MessageType::Info | MessageType::Log | MessageType::Custom(_) => theme::GREEN,
                MessageType::Debug => theme::ACCENT,
            };
            let single_line_log = Self::sanitize_single_line(&log.message);
            spans.push(Span::styled(single_line_log, Style::default().fg(color)));
        } else if spans.is_empty() && Language::from_path(&self.active_file().file_path).is_some() {
            spans.push(Span::styled(
                "LSP starting...",
                Style::default().fg(theme::YELLOW),
            ));
        }

        Line::from(spans)
    }
    fn editor_decoration_layers(&self) -> crate::render::DecorationLayers {
        let mut layers = crate::render::DecorationLayers::new();
        let visible_start = self.active_document().visible_start_byte();
        let visible_end =
            self.active_viewport().buffer_start_index + self.active_viewport().window_text.len();
        if !self.explorer.open {
            let line_range = self.current_line_byte_range();
            let start = max(line_range.start, visible_start);
            let end = min(line_range.end, visible_end);
            if start < end {
                layers.push(vec![crate::text::TextStyleSpan::new(
                    start..end,
                    Style::default().bg(theme::BG_ACTIVE_LINE),
                )]);
            }
        }
        let query_range = self.active_document().query_range(visible_start);
        if let Some(ref syntax) = self.active_file().syntax {
            layers.push_shared(syntax.highlight_range(self.active_buffer().text(), query_range));
        }
        if !self.active_file().diagnostics.is_empty() {
            let diagnostics: Vec<(Color, Range<usize>)> = self
                .visible_diagnostic_ranges(visible_start, visible_end)
                .into_iter()
                .map(|(severity, range)| (Self::diagnostic_color(severity), range))
                .collect();
            layers.push(crate::render::diagnostic_spans(&diagnostics));
        }
        if let Some(range) = self.visual_selection_range() {
            layers.push(crate::render::visual_selection_spans(range));
        }
        layers
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use gen_lsp_types::{
        CodeActionDisabled, CompletionItemLabelDetails, MarkupContent, MarkupKind,
        MessageActionItem,
    };
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};

    use super::*;

    fn ui_test_app(content: &str, width: usize, height: usize) -> App {
        let (_tx, rx) = mpsc::channel();
        App::with_viewport(content, width, height, true, "src/main.rs".to_string(), rx)
    }

    fn buffer_all_text(buf: &Buffer) -> String {
        let area = buf.area;
        let mut out = String::new();
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn buffer_row_text(buf: &Buffer, y: u16) -> String {
        let area = buf.area;
        let mut out = String::new();
        for x in area.x..area.right() {
            out.push_str(buf[(x, y)].symbol());
        }
        out
    }

    #[test]
    fn draw_confirm_dialog_small_terminal_does_not_overflow_and_pluralizes_multi_dirty_tabs() {
        let mut app = ui_test_app("first\n", 80, 24);
        // Dirty tab 1
        app.active_buffer_mut().insert_text(0, "x").unwrap();
        // Add a second dirty tab
        let mut buf2 = crate::buffer::Buffer::editable("src/other.rs".to_string(), "second\n");
        buf2.insert_text(0, "y").unwrap();
        let doc2 = EditorDocument::new(buf2, "ysecond\n", 75, 19, true, "src/other.rs".to_string());
        app.documents.push(doc2);
        app.active_document_mut().mode = Mode::Exiting;
        assert_eq!(app.dirty_tab_count(), 2);

        // 12x11 terminal must not panic or overflow width
        let mut tiny = Terminal::new(TestBackend::new(12, 11)).unwrap();
        tiny.draw(|frame| app.draw(frame)).unwrap();

        // Standard terminal renders plural "Save all" wording
        let mut normal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        normal.draw(|frame| app.draw(frame)).unwrap();
        let text = buffer_all_text(normal.backend().buffer());
        assert!(
            text.contains("2 unsaved files. Save all before exiting?"),
            "expected plural quit question, got:\n{text}"
        );
        assert!(
            text.contains("Save all & quit"),
            "expected 'Save all & quit' label, got:\n{text}"
        );
        assert!(
            text.contains("Discard all & quit"),
            "expected 'Discard all & quit' label, got:\n{text}"
        );

        // When only 1 tab is dirty, keep singular wording
        app.documents[1].mark_clean();
        assert_eq!(app.dirty_tab_count(), 1);
        normal.draw(|frame| app.draw(frame)).unwrap();
        let singular_text = buffer_all_text(normal.backend().buffer());
        assert!(
            singular_text.contains("Save changes before exiting?"),
            "expected singular quit question, got:\n{singular_text}"
        );
        assert!(
            singular_text.contains("Save & quit"),
            "expected singular 'Save & quit', got:\n{singular_text}"
        );
    }

    #[test]
    fn draw_show_message_popup_long_wrapped_message_preserves_actions_and_hint() {
        let mut app = ui_test_app("fn main() {}\n", 80, 24);
        let long_msg = "rust-analyzer encountered a workspace configuration mismatch across multiple crates and requires you to select how to reload the project metadata now.";
        app.show_message_request = Some(ShowMessageRequestState {
            id: RequestId::from(1),
            message: long_msg.to_string(),
            actions: vec![
                MessageActionItem {
                    title: "Reload workspace".to_string(),
                    properties: Default::default(),
                },
                MessageActionItem {
                    title: "Ignore for now".to_string(),
                    properties: Default::default(),
                },
                MessageActionItem {
                    title: "Open settings".to_string(),
                    properties: Default::default(),
                },
            ],
            selected: 1,
        });

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let text = buffer_all_text(terminal.backend().buffer());
        assert!(
            text.contains("Reload workspace"),
            "expected first action visible, got:\n{text}"
        );
        assert!(
            text.contains("Open settings"),
            "expected last action visible, got:\n{text}"
        );
        assert!(
            text.contains("Enter: choose / Esc: dismiss / j,k or 1-9: navigate"),
            "expected hint line visible without clipping, got:\n{text}"
        );
    }

    #[test]
    fn lsp_strings_are_sanitized_in_widgets() {
        let mut app = ui_test_app("fn main() {\n    foo\n}\n", 80, 24);
        app.server_info = Some(ServerInfo {
            name: "rust-\x1b[31manalyzer\x1b[0m\nsecond".to_string(),
            version: None,
        });

        // 1. Top bar server info + completion popup items
        app.active_document_mut().mode = Mode::Insert;
        app.active_file_mut().completion = CompletionUiState::Open(Box::new(CompletionState {
            all_items: vec![CompletionItem {
                label: "foo\x1b[31m_bar\x1b[0m\nbad".to_string(),
                detail: Some("fn()\t\x07->\r ()\nmore".to_string()),
                label_details: Some(CompletionItemLabelDetails {
                    detail: Some("(\x1b[1mx\x1b[0m)\nnext".to_string()),
                    description: Some("\x1b[32mdesc\x1b[0m".to_string()),
                }),
                ..Default::default()
            }],
            filtered_indices: vec![0],
            lowercase_filter_keys: vec!["foo_bar".to_string()],
            is_incomplete: false,
            selected: 0,
            scroll_offset: 0,
            triggered_by_char: false,
            doc_pane: default_completion_doc_pane(),
            doc_focused: false,
            doc_pane_gen: None,
            pending_resolve_idx: None,
            resolved_indices: HashSet::new(),
        }));

        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let comp_text = buffer_all_text(terminal.backend().buffer());
        assert!(comp_text.contains("rust-analyzer"), "got:\n{comp_text}");
        assert!(comp_text.contains("foo_bar"), "got:\n{comp_text}");
        assert!(!comp_text.contains('\x1b'));
        assert!(!comp_text.contains('\x07'));
        assert!(!comp_text.contains("[31m"));
        assert!(!comp_text.contains("bad"));

        // 2. Code actions popup
        app.active_file_mut().completion = CompletionUiState::Closed;
        app.active_document_mut().mode = Mode::Normal;
        app.active_file_mut().code_actions = CodeActionUiState::Open(CodeActionState {
            actions: vec![CodeActionResponse::CodeAction(CodeAction {
                title: "Import\t\x1b[33mfoo\x1b[0m\nsecond".to_string(),
                kind: Some(CodeActionKind::Custom("quickfix\x1b[31m\nnext".into())),
                disabled: Some(CodeActionDisabled::new(
                    "bad\x1b[31m\x07reason\nline2".to_string(),
                )),
                ..Default::default()
            })],
            selected: 0,
            scroll_offset: 0,
            version: 0,
        });
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let ca_text = buffer_all_text(terminal.backend().buffer());
        assert!(ca_text.contains("[quickfix]"), "got:\n{ca_text}");
        assert!(ca_text.contains("Import foo"), "got:\n{ca_text}");
        assert!(ca_text.contains("(disabled: badreason)"), "got:\n{ca_text}");
        assert!(!ca_text.contains('\x1b'));
        assert!(!ca_text.contains("[33m"));
        assert!(!ca_text.contains("line2"));

        // 3. Show message request action titles
        app.active_file_mut().code_actions = CodeActionUiState::Closed;
        app.show_message_request = Some(ShowMessageRequestState {
            id: RequestId::from(2),
            message: "Choose\x1b[31m action\x1b[0m".to_string(),
            actions: vec![MessageActionItem {
                title: "Apply\t\x1b[32mnow\x1b[0m\nignored".to_string(),
                properties: Default::default(),
            }],
            selected: 0,
        });
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let msg_text = buffer_all_text(terminal.backend().buffer());
        assert!(msg_text.contains("Choose action"), "got:\n{msg_text}");
        assert!(msg_text.contains("1 Apply now"), "got:\n{msg_text}");
        assert!(!msg_text.contains('\x1b'));
        assert!(!msg_text.contains("ignored"));
    }

    #[test]
    fn top_bar_and_footer_render_right_section_on_exact_fit() {
        let app = ui_test_app("hello\n", 80, 24);

        // Compute exact widths for top bar tab strip and breadcrumb strip
        let tab_left_w = "  ◆ tuixt  │  ".chars().count()
            + app
                .tab_bar_spans()
                .iter()
                .map(|s| fast_str_width(&s.content))
                .sum::<usize>();
        let tab_right_w = fast_str_width(" RUST ") + fast_str_width("  1 tab  ");
        let exact_tab_w = (tab_left_w + tab_right_w) as u16;

        let mut tab_term = Terminal::new(TestBackend::new(exact_tab_w, 2)).unwrap();
        tab_term
            .draw(|frame| app.draw_top_bar(frame, frame.area()))
            .unwrap();
        let tab_row = buffer_row_text(tab_term.backend().buffer(), 0);
        assert!(
            tab_row.contains("RUST") && tab_row.contains("1 tab"),
            "expected right section on exact-fit tab strip (w={exact_tab_w}), got: {tab_row:?}"
        );

        // Exact fit for breadcrumb strip: "  src  ›  main.rs" + "UTF-8  ·  LF  "
        let crumb_left_w = fast_str_width("  src  ›  main.rs");
        let crumb_right_w = fast_str_width("UTF-8  ·  LF  ");
        let exact_crumb_w = (crumb_left_w + crumb_right_w) as u16;
        let mut crumb_term = Terminal::new(TestBackend::new(exact_crumb_w, 2)).unwrap();
        crumb_term
            .draw(|frame| app.draw_top_bar(frame, frame.area()))
            .unwrap();
        let crumb_row = buffer_row_text(crumb_term.backend().buffer(), 1);
        assert!(
            crumb_row.contains("UTF-8  ·  LF"),
            "expected right section on exact-fit breadcrumb strip (w={exact_crumb_w}), got: {crumb_row:?}"
        );

        // Exact fit for footer status row: " NORMAL   main.rs" + "✓ clean  │  Ln 1, Col 1  │  RUST  "
        let status_left_w = fast_str_width(" NORMAL ") + 2 + fast_str_width("main.rs");
        let status_right_w = fast_str_width("✓ clean  │  Ln 1, Col 1  │  RUST  ");
        let exact_footer_w = (status_left_w + status_right_w) as u16;
        let mut footer_term = Terminal::new(TestBackend::new(exact_footer_w, 3)).unwrap();
        footer_term
            .draw(|frame| app.draw_footer(frame, frame.area(), 1, 1))
            .unwrap();
        let status_row = buffer_row_text(footer_term.backend().buffer(), 0);
        assert!(
            status_row.contains("✓ clean") && status_row.contains("RUST"),
            "expected right section on exact-fit footer (w={exact_footer_w}), got: {status_row:?}"
        );
    }

    #[test]
    fn render_hint_text_row_does_not_duplicate_prefix_on_unmatched_delimiter() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 50, 1));
        App::render_hint_text_row(
            &mut buf,
            Rect::new(0, 0, 50, 1),
            "prefix (unclosed",
            theme::ACCENT,
            theme::BG_BREADCRUMB,
        );
        let row = buffer_row_text(&buf, 0);
        assert_eq!(row.trim_end(), "  prefix (unclosed");

        let mut buf2 = Buffer::empty(Rect::new(0, 0, 50, 1));
        App::render_hint_text_row(
            &mut buf2,
            Rect::new(0, 0, 50, 1),
            "(ok) mid <unclosed",
            theme::ACCENT,
            theme::BG_BREADCRUMB,
        );
        let row2 = buffer_row_text(&buf2, 0);
        assert_eq!(row2.trim_end(), "  (ok) mid <unclosed");
    }

    #[test]
    fn cursor_hidden_when_show_message_request_or_search_input_active() {
        let mut app = ui_test_app("hello world\n", 80, 24);

        // Baseline: editor cursor is shown in Normal mode
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        // Verify TestBackend cursor was shown by checking position was updated to text area
        let base_pos = terminal.get_cursor_position().unwrap();
        assert!(base_pos.y >= 2);

        // When show_message_request is active, hardware cursor must NOT be shown/moved
        let mut msg_term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        app.show_message_request = Some(ShowMessageRequestState {
            id: RequestId::from(9),
            message: "Alert".to_string(),
            actions: vec![],
            selected: 0,
        });
        let frame_cursor = {
            let mut cursor_was_set = false;
            msg_term
                .draw(|frame| {
                    app.draw(frame);
                    // In ratatui, set_cursor_position updates the backend only when set on frame;
                    // we inspect via TestBackend cursor position after moving it to a sentinel first.
                    cursor_was_set = true;
                })
                .unwrap();
            cursor_was_set
        };
        assert!(frame_cursor);
        assert_eq!(
            msg_term.get_cursor_position().unwrap(),
            Position::new(0, 0),
            "hardware cursor must remain untouched/hidden while show_message_request is active"
        );

        // When search_input is active, hardware cursor must NOT be shown/moved
        app.show_message_request = None;
        app.active_document_mut().search_input = Some(SearchInput {
            query: "hello".to_string(),
            forward: true,
        });
        let mut search_term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        search_term.draw(|frame| app.draw(frame)).unwrap();
        assert_eq!(
            search_term.get_cursor_position().unwrap(),
            Position::new(0, 0),
            "hardware cursor must remain untouched/hidden while search_input is active"
        );
    }

    #[test]
    fn cursor_and_completion_popup_clamp_safely_on_shrink_lag() {
        let mut app = ui_test_app("fn main() {\n    println!();\n}\n", 80, 24);
        app.active_document_mut().mode = Mode::Insert;
        app.active_viewport_mut().row_number = 50;
        app.active_viewport_mut().column_number = 200;
        app.active_file_mut().completion = CompletionUiState::Open(Box::new(CompletionState {
            all_items: vec![CompletionItem {
                label: "println!".to_string(),
                ..Default::default()
            }],
            filtered_indices: vec![0],
            lowercase_filter_keys: vec!["println!".to_string()],
            is_incomplete: false,
            selected: 0,
            scroll_offset: 0,
            triggered_by_char: false,
            doc_pane: default_completion_doc_pane(),
            doc_focused: false,
            doc_pane_gen: None,
            pending_resolve_idx: None,
            resolved_indices: HashSet::new(),
        }));

        // Draw onto a smaller frame without prior ResizeEvent
        let mut small = Terminal::new(TestBackend::new(20, 12)).unwrap();
        small.draw(|frame| app.draw(frame)).unwrap();
        let pos = small.get_cursor_position().unwrap();
        assert!(pos.x < 20 && pos.y < 12, "cursor out of bounds: {pos:?}");

        // Direct draw_completion_popup with huge viewport row/col must clamp inside area
        app.active_viewport_mut().row_number = 999;
        app.active_viewport_mut().column_number = 999;
        small
            .draw(|frame| {
                let area = frame.area();
                app.draw_completion_popup(
                    frame,
                    area,
                    Rect::new(4, 2, 16, 7),
                    None,
                    CursorVisibility::Hidden,
                );
            })
            .unwrap();
    }

    #[test]
    fn prefix_highlight_handles_non_1_to_1_unicode_case_folding() {
        // 'İ' (U+0130, 2 bytes) lowercases to "i\u{0307}" (2 chars, 3 bytes)
        let label = "İnfo";
        let prefix_lower: String = "i\u{0307}n"
            .chars()
            .flat_map(|c| c.to_lowercase())
            .collect();
        let split = prefix_highlight_split_byte(label, &prefix_lower);
        assert_eq!(split, Some("İn".len()));
        assert_eq!(&label[..split.unwrap()], "İn");
        assert_eq!(&label[split.unwrap()..], "fo");

        // Reverse direction: label has decomposed "i\u{0307}nfo", prefix has "İn"
        let label2 = "i\u{0307}nfo";
        let prefix_lower2: String = "İn".chars().flat_map(|c| c.to_lowercase()).collect();
        let split2 = prefix_highlight_split_byte(label2, &prefix_lower2);
        assert_eq!(split2, Some("i\u{0307}n".len()));
        assert_eq!(&label2[..split2.unwrap()], "i\u{0307}n");

        // Partial match inside multi-char lowercase expansion safely returns None
        assert_eq!(prefix_highlight_split_byte("İnfo", "i"), None);
    }

    #[test]
    fn cached_completion_doc_buffer_reuses_rc_across_frames() {
        let mut app = ui_test_app("fn main() {}\n", 80, 24);
        let item = CompletionItem {
            label: "println!".to_string(),
            detail: Some("macro_rules! println".to_string()),
            documentation: Some(Documentation::MarkupContent(MarkupContent {
                kind: MarkupKind::Markdown,
                value: "# Title\n\nPrints to `stdout`.".to_string(),
            })),
            ..Default::default()
        };

        let first = app.cached_completion_doc_buffer(&item, DocLoadingState::Idle, 40);
        let second = app.cached_completion_doc_buffer(&item, DocLoadingState::Idle, 40);
        assert!(Rc::ptr_eq(&first, &second));

        let resized = app.cached_completion_doc_buffer(&item, DocLoadingState::Idle, 30);
        assert!(!Rc::ptr_eq(&first, &resized));
    }

    #[test]
    fn render_editor_gutter_and_text_preserves_alignment_across_split_wide_char() {
        for (content, expected_row) in [("漢abc\n", " abc"), ("😀xy\n", " xy ")] {
            let mut app = ui_test_app(content, 20, 6);
            app.active_view_mut().wrap = false;
            app.active_document_mut().compute_line_starts_with_no_wrap();
            app.active_viewport_mut().start_of_line = 1;

            let gutter_rect = Rect::new(0, 0, 3, 2);
            let text_rect = Rect::new(3, 0, 4, 2);
            let layers = app.editor_decoration_layers();
            let mut terminal = Terminal::new(TestBackend::new(7, 2)).unwrap();
            terminal
                .draw(|frame| {
                    app.render_editor_gutter_and_text(frame, gutter_rect, text_rect, &layers);
                })
                .unwrap();

            let buf = terminal.backend().buffer();
            let rendered_text: String = (text_rect.x..text_rect.right())
                .map(|x| buf[(x, 0)].symbol())
                .collect();
            assert_eq!(
                rendered_text, expected_row,
                "expected pad_cols alignment for {content:?}, got {rendered_text:?}"
            );
        }
    }

    #[test]
    fn write_str_to_row_and_fill_row_rest_clip_out_of_bounds_without_panicking() {
        let mut buf = Buffer::empty(Rect::new(2, 3, 5, 2));
        let style = Style::default().fg(theme::TEXT).bg(theme::BG);

        // Out-of-bounds rows must be no-ops.
        assert_eq!(write_str_to_row(&mut buf, 2, 0, 7, "hello", style), 2);
        assert_eq!(write_str_to_row(&mut buf, 2, 5, 7, "hello", style), 2);
        fill_row_rest(&mut buf, 0, 0, 10, style);
        fill_row_rest(&mut buf, 0, 5, 10, style);

        // Out-of-bounds x and max_x on ASCII text clip cleanly to buf.area.
        let next_x = write_str_to_row(&mut buf, 0, 3, 20, "abcdef", style);
        assert_eq!(next_x, 6);
        let row3: String = (2..7).map(|x| buf[(x, 3)].symbol()).collect();
        assert_eq!(row3, "cdef ");

        // Out-of-bounds x on wide Unicode text splits wide char safely without panicking.
        let next_wide_x = write_str_to_row(&mut buf, 1, 4, 20, "漢ab", style);
        assert_eq!(next_wide_x, 5);
        let row4: String = (2..7).map(|x| buf[(x, 4)].symbol()).collect();
        assert_eq!(row4, " ab  ");

        // fill_row_rest clamps both ends to buf.area.
        fill_row_rest(&mut buf, 0, 3, 100, style);
        let cleared: String = (2..7).map(|x| buf[(x, 3)].symbol()).collect();
        assert_eq!(cleared, "     ");
    }

    #[test]
    fn draw_show_message_popup_clamps_huge_wrapped_height_instead_of_wrapping_u16() {
        let app = ui_test_app("fn main() {}\n", 80, 24);
        let hint = "Enter: choose / Esc: dismiss / j,k or 1-9: navigate";
        let hint_rows = wrapped_line_count(hint, 1);
        let word_count = (u16::MAX as usize + 1).saturating_sub(hint_rows + 3);
        let message = "a ".repeat(word_count);
        let request = ShowMessageRequestState {
            id: RequestId::from(42),
            message,
            actions: Vec::new(),
            selected: 0,
        };

        let mut terminal = Terminal::new(TestBackend::new(3, 50)).unwrap();
        terminal
            .draw(|frame| {
                app.draw_show_message_popup(frame, frame.area(), &request);
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        assert_eq!(
            buf[(0, 0)].symbol(),
            "╭",
            "expected popup top border at y=0 (height must clamp to area.height, not wrap u16)"
        );
        assert_eq!(
            buf[(0, 49)].symbol(),
            "╰",
            "expected popup bottom border at y=49 (height must clamp to area.height, not wrap u16)"
        );
    }

    #[test]
    fn zero_width_diagnostic_spans_full_multibyte_utf8_character() {
        for (content, expected_len) in [("漢abc\n", "漢".len()), ("😀x\n", "😀".len())] {
            let mut app = ui_test_app(content, 40, 10);
            app.active_file_mut().diagnostics.push(Diagnostic {
                range: LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 0)),
                severity: Some(DiagnosticSeverity::Error),
                message: gen_lsp_types::Message::String("zero-width".to_string()),
                ..Default::default()
            });
            let ranges = app.visible_diagnostic_ranges(0, content.len());
            assert_eq!(
                ranges,
                vec![(DiagnosticSeverity::Error, 0..expected_len)],
                "zero-width diagnostic on {content:?} should span full UTF-8 char"
            );
        }
    }

    #[test]
    fn markdown_docs_are_formatted_into_styled_text() {
        let doc = Documentation::MarkupContent(MarkupContent::new(
            MarkupKind::Markdown,
            "```rust\nfn foo()\n```\n\n# Heading\nUse `foo` now.".to_string(),
        ));
        let text = documentation_to_read_only(&doc);
        assert_eq!(
            crate::text::TextSource::to_text(&text),
            "fn foo()\n\nHeading\nUse foo now."
        );
        assert!(
            text.styles()
                .iter()
                .any(|span| span.style.fg == Some(theme::DOC_CODE))
        );
        assert!(
            text.styles()
                .iter()
                .any(|span| span.style.fg == Some(theme::YELLOW))
        );
        assert!(
            text.styles()
                .iter()
                .any(|span| span.style.bg == Some(theme::DOC_INLINE_CODE_BG))
        );
    }

    #[test]
    fn plain_string_docs_preserve_lines() {
        use crate::text::TextSource;

        let doc = Documentation::String("hello\nworld".to_string());
        let text = documentation_to_read_only(&doc);
        assert_eq!(text.line_count(), 2);
        assert_eq!(text.line_start(1), 6);
    }

    #[test]
    fn documentation_to_read_only_preserves_leading_blank_lines() {
        use crate::text::TextSource;

        let plain = Documentation::String("\n\nhello".to_string());
        let plain_text = documentation_to_read_only(&plain);
        assert_eq!(plain_text.to_text(), "\n\nhello");
        assert_eq!(plain_text.line_count(), 3);
        assert_eq!(plain_text.line_text(0), "");
        assert_eq!(plain_text.line_text(1), "");
        assert_eq!(plain_text.line_text(2), "hello");

        let md = Documentation::MarkupContent(MarkupContent::new(
            MarkupKind::Markdown,
            "\n\nhello `world`".to_string(),
        ));
        let md_text = documentation_to_read_only(&md);
        assert_eq!(md_text.to_text(), "\n\nhello world");
        assert_eq!(md_text.line_count(), 3);

        let fenced = Documentation::MarkupContent(MarkupContent::new(
            MarkupKind::Markdown,
            "```rust\n\nfn main() {}\n```".to_string(),
        ));
        let fenced_text = documentation_to_read_only(&fenced);
        assert_eq!(fenced_text.to_text(), "\nfn main() {}");
        assert_eq!(fenced_text.line_count(), 2);
    }

    #[test]
    fn render_seam_is_strictly_immutable_after_prepare_frame() {
        let mut app = ui_test_app("fn main() {\n    let x = 1;\n}\n", 80, 24);
        let area = Rect::new(0, 0, 80, 24);
        let prepared = app.prepare_frame(area);
        let app_ref: &App = &app;
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        terminal
            .draw(|frame| app_ref.render(frame, &prepared))
            .unwrap();
        let text = buffer_all_text(terminal.backend().buffer());
        assert!(text.contains("fn main()"));
        assert!(text.contains("let x = 1;"));
    }

    #[test]
    fn footer_hints_follow_focus_target_precedence() {
        let hint_row = |app: &App| -> String {
            let mut buf = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 120, 1));
            app.render_footer_hint_row(&mut buf, Rect::new(0, 0, 120, 1));
            buffer_row_text(&buf, 0)
        };

        let mut app = ui_test_app("hello\n", 80, 24);
        // Active search_input shows search prompt when focused.
        app.active_document_mut().search_input = Some(SearchInput {
            forward: true,
            query: "hidden".to_string(),
        });
        assert!(hint_row(&app).contains("/ hidden"));

        // Overlays with higher precedence MUST NOT be overridden by hidden search_input.
        app.active_file_mut().code_actions = CodeActionUiState::Pending {
            version: 0,
            resolving: false,
        };
        let ca_hint = hint_row(&app);
        assert!(ca_hint.contains("(Esc) cancel"), "got: {ca_hint}");
        assert!(!ca_hint.contains("hidden"), "got: {ca_hint}");

        app.active_document_mut().hover_popup = Some(default_completion_doc_pane());
        let hover_hint = hint_row(&app);
        assert!(hover_hint.contains("(f/t/{/})"), "got: {hover_hint}");
        assert!(!hover_hint.contains("hidden"), "got: {hover_hint}");

        app.active_document_mut().help_popup = Some(default_completion_doc_pane());
        let help_hint = hint_row(&app);
        assert!(help_hint.contains("(q/Esc/F1) close"), "got: {help_hint}");
        assert!(!help_hint.contains("hidden"), "got: {help_hint}");

        app.show_message_request = Some(ShowMessageRequestState {
            id: 1.into(),
            message: "Alert".to_string(),
            actions: vec![],
            selected: 0,
        });
        let msg_hint = hint_row(&app);
        assert!(msg_hint.contains("(j/k/1-9) select"), "got: {msg_hint}");
        assert!(!msg_hint.contains("hidden"), "got: {msg_hint}");

        app.explorer.open = true;
        let exp_hint = hint_row(&app);
        assert!(exp_hint.contains("collapse/expand"), "got: {exp_hint}");
        assert!(!exp_hint.contains("hidden"), "got: {exp_hint}");

        app.close_tab_confirm = true;
        let close_hint = hint_row(&app);
        assert!(close_hint.contains("save & close"), "got: {close_hint}");
        assert!(!close_hint.contains("hidden"), "got: {close_hint}");

        // CompletionDocs hint
        app.close_tab_confirm = false;
        app.explorer.open = false;
        app.show_message_request = None;
        app.active_document_mut().help_popup = None;
        app.active_document_mut().hover_popup = None;
        app.active_file_mut().code_actions = CodeActionUiState::Closed;
        app.active_document_mut().search_input = None;
        app.active_document_mut().mode = Mode::Insert;
        app.active_file_mut().completion = CompletionUiState::Open(Box::new(CompletionState {
            all_items: vec![CompletionItem {
                label: "foo".to_string(),
                ..Default::default()
            }],
            filtered_indices: vec![0],
            lowercase_filter_keys: vec!["foo".to_string()],
            is_incomplete: false,
            selected: 0,
            scroll_offset: 0,
            triggered_by_char: false,
            doc_pane: default_completion_doc_pane(),
            doc_focused: true,
            doc_pane_gen: None,
            pending_resolve_idx: None,
            resolved_indices: HashSet::new(),
        }));
        let docs_hint = hint_row(&app);
        assert!(docs_hint.contains("(F2/Esc) list"), "got: {docs_hint}");
    }
}
