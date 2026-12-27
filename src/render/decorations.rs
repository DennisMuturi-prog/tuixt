use std::{ops::Range, rc::Rc};

use gen_lsp_types::{Documentation, MarkupKind};
use ratatui::style::{Color, Modifier, Style};

use crate::text::{ReadOnlyText, TextStyleSpan};
use crate::theme;

#[must_use]
pub fn doc_text_style() -> Style {
    Style::default().fg(theme::DOC_TEXT)
}

#[must_use]
pub fn doc_code_line_style() -> Style {
    Style::default().fg(theme::DOC_CODE)
}

#[must_use]
pub fn doc_heading_style() -> Style {
    Style::default()
        .fg(theme::YELLOW)
        .add_modifier(Modifier::BOLD)
}

#[must_use]
pub fn doc_inline_code_style(base: Style) -> Style {
    base.fg(theme::DOC_CODE).bg(theme::DOC_INLINE_CODE_BG)
}

/// Underline style used for LSP diagnostics in the editor.
#[must_use]
pub fn diagnostic_style(color: Color) -> Style {
    Style::default()
        .add_modifier(Modifier::UNDERLINED)
        .underline_color(color)
}

/// Selection background style used for visual mode.
#[must_use]
pub fn visual_selection_style() -> Style {
    Style::default().bg(theme::VISUAL_SELECTION_BG)
}

#[must_use]
pub fn syntax_spans(ranges: &[(Style, Range<usize>)]) -> Vec<TextStyleSpan> {
    ranges
        .iter()
        .filter(|(_, range)| range.start < range.end)
        .map(|(style, range)| TextStyleSpan::new(range.clone(), *style))
        .collect()
}

#[must_use]
pub fn diagnostic_spans(ranges: &[(Color, Range<usize>)]) -> Vec<TextStyleSpan> {
    ranges
        .iter()
        .filter(|(_, range)| range.start < range.end)
        .map(|(color, range)| TextStyleSpan::new(range.clone(), diagnostic_style(*color)))
        .collect()
}

#[must_use]
pub fn visual_selection_spans(range: Range<usize>) -> Vec<TextStyleSpan> {
    if range.start < range.end {
        vec![TextStyleSpan::new(range, visual_selection_style())]
    } else {
        Vec::new()
    }
}

/// Indexed layer of style spans sorted by `range.start` with prefix max-end
/// metadata for O(log N + K) range overlap queries while preserving original
/// insertion order for tie-breaking and patching precedence.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct IndexedStyleLayer {
    spans: Vec<TextStyleSpan>,
    /// Original insertion index for each span in `spans` when the input was not
    /// already sorted by `range.start`. Empty when `spans` is already in
    /// insertion order (so `order[i] == i`).
    order: Vec<usize>,
    prefix_max_end: Vec<usize>,
}

impl IndexedStyleLayer {
    #[must_use]
    pub fn from_spans(spans: Vec<TextStyleSpan>) -> Self {
        let is_sorted = spans
            .windows(2)
            .all(|w| w[0].range.start <= w[1].range.start);
        let (spans, order) = if is_sorted {
            (spans, Vec::new())
        } else {
            let mut indexed: Vec<(usize, TextStyleSpan)> = spans.into_iter().enumerate().collect();
            indexed.sort_unstable_by_key(|(idx, s)| (s.range.start, *idx));
            let mut sorted_spans = Vec::with_capacity(indexed.len());
            let mut order = Vec::with_capacity(indexed.len());
            for (idx, span) in indexed {
                sorted_spans.push(span);
                order.push(idx);
            }
            (sorted_spans, order)
        };
        let mut prefix_max_end = Vec::with_capacity(spans.len());
        let mut max_end = 0usize;
        for span in &spans {
            max_end = max_end.max(span.range.end);
            prefix_max_end.push(max_end);
        }
        Self {
            spans,
            order,
            prefix_max_end,
        }
    }

    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    #[inline]
    #[must_use]
    pub fn first_overlapping_idx(&self, start: usize) -> usize {
        self.prefix_max_end.partition_point(|&m| m <= start)
    }

    #[inline]
    #[must_use]
    pub fn spans(&self) -> &[TextStyleSpan] {
        &self.spans
    }

    #[inline]
    #[must_use]
    pub fn as_ptr(&self) -> *const TextStyleSpan {
        self.spans.as_ptr()
    }

    /// Invokes `f` for every span overlapping `range` in original insertion order.
    pub fn for_each_overlapping(&self, range: Range<usize>, mut f: impl FnMut(&TextStyleSpan)) {
        if self.spans.is_empty() || range.start >= range.end {
            return;
        }
        let first = self.first_overlapping_idx(range.start);
        if first >= self.spans.len() {
            return;
        }
        let tail = &self.spans[first..];
        let count = tail.partition_point(|s| s.range.start < range.end);
        let slice = &tail[..count];
        if self.order.is_empty() {
            for span in slice {
                if span.range.end > range.start {
                    f(span);
                }
            }
        } else {
            let orders = &self.order[first..first + count];
            let mut matching: Vec<(usize, usize)> = slice
                .iter()
                .enumerate()
                .filter(|(_, span)| span.range.end > range.start)
                .map(|(i, _)| (orders[i], i))
                .collect();
            if matching.len() > 1 {
                matching.sort_unstable_by_key(|&(ord, _)| ord);
            }
            for (_, i) in matching {
                f(&slice[i]);
            }
        }
    }

    /// Patches `style` with all spans covering `pos` in original insertion order.
    fn patch_style_at(&self, pos: usize, style: &mut Option<Style>) {
        if self.spans.is_empty() {
            return;
        }
        let first = self.first_overlapping_idx(pos);
        if first >= self.spans.len() {
            return;
        }
        if self.order.is_empty() {
            for span in &self.spans[first..] {
                if span.range.start > pos {
                    break;
                }
                if pos < span.range.end {
                    *style = Some(match *style {
                        Some(existing) => existing.patch(span.style),
                        None => span.style,
                    });
                }
            }
        } else {
            let mut matching: Vec<(usize, Style)> = Vec::new();
            for (offset, span) in self.spans[first..].iter().enumerate() {
                if span.range.start > pos {
                    break;
                }
                if pos < span.range.end {
                    matching.push((self.order[first + offset], span.style));
                }
            }
            if matching.len() > 1 {
                matching.sort_unstable_by_key(|&(ord, _)| ord);
            }
            for (_, sp_style) in matching {
                *style = Some(match *style {
                    Some(existing) => existing.patch(sp_style),
                    None => sp_style,
                });
            }
        }
    }
}

/// Reusable scratch buffers for sweep-line span resolution.
#[derive(Debug, Default)]
pub(crate) struct SweepScratch {
    start_order: Vec<usize>,
    active: Vec<(usize, usize, Style)>,
}

/// Resolves overlapping `(start, end, style)` spans in precedence order (later
/// entries in `local_spans` patch over earlier ones) across sorted, deduplicated
/// `boundaries`, invoking `emit(seg_start, seg_end, resolved_style)` for each
/// non-empty segment.
///
/// Uses a sweep-line with active-span tracking for O(S log S + B * A) time
/// instead of O(S * B), where A is the number of simultaneously active spans.
pub(crate) fn sweep_local_spans(
    local_spans: &[(usize, usize, Style)],
    boundaries: &[usize],
    scratch: &mut SweepScratch,
    mut emit: impl FnMut(usize, usize, Option<Style>),
) {
    if boundaries.len() < 2 {
        return;
    }
    if local_spans.is_empty() {
        for pair in boundaries.windows(2) {
            if pair[0] < pair[1] {
                emit(pair[0], pair[1], None);
            }
        }
        return;
    }

    let already_sorted = local_spans.windows(2).all(|w| w[0].0 <= w[1].0);
    if !already_sorted {
        scratch.start_order.clear();
        scratch.start_order.extend(0..local_spans.len());
        scratch
            .start_order
            .sort_unstable_by_key(|&i| (local_spans[i].0, i));
    }
    scratch.active.clear();
    let mut next_span = 0usize;

    for pair in boundaries.windows(2) {
        let seg_start = pair[0];
        let seg_end = pair[1];
        if seg_start >= seg_end {
            continue;
        }
        scratch.active.retain(|&(_, end, _)| end > seg_start);
        let mut added = false;
        while next_span < local_spans.len() {
            let prio = if already_sorted {
                next_span
            } else {
                scratch.start_order[next_span]
            };
            let (ls, le, sp_style) = local_spans[prio];
            if ls > seg_start {
                break;
            }
            next_span += 1;
            if le > seg_start {
                scratch.active.push((prio, le, sp_style));
                added = true;
            }
        }
        if added && scratch.active.len() > 1 {
            scratch.active.sort_unstable_by_key(|&(prio, _, _)| prio);
        }
        let mut style: Option<Style> = None;
        for &(_, _, sp_style) in &scratch.active {
            style = Some(match style {
                Some(existing) => existing.patch(sp_style),
                None => sp_style,
            });
        }
        emit(seg_start, seg_end, style);
    }
}

#[derive(Clone, Debug, PartialEq)]
enum LayerStorage {
    Owned(IndexedStyleLayer),
    Shared(Rc<IndexedStyleLayer>),
}

impl LayerStorage {
    #[inline]
    fn as_layer(&self) -> &IndexedStyleLayer {
        match self {
            Self::Owned(layer) => layer,
            Self::Shared(layer) => layer,
        }
    }
}

/// Ordered stack of style layers in global byte offsets.
///
/// Later layers are patched over earlier ones, so syntax highlighting can be
/// combined with diagnostic underlines and visual selection backgrounds. Both
/// read-only text buffers and the windowed file editor resolve decorations with
/// this type before rendering.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DecorationLayers {
    layers: Vec<LayerStorage>,
}

impl DecorationLayers {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.layers.iter().all(|l| l.as_layer().is_empty())
    }

    pub fn push(&mut self, layer: Vec<TextStyleSpan>) {
        if !layer.is_empty() {
            self.layers
                .push(LayerStorage::Owned(IndexedStyleLayer::from_spans(layer)));
        }
    }

    pub fn push_shared(&mut self, layer: Rc<IndexedStyleLayer>) {
        if !layer.is_empty() {
            self.layers.push(LayerStorage::Shared(layer));
        }
    }

    #[must_use]
    pub fn style_at(&self, pos: usize) -> Option<Style> {
        let mut style: Option<Style> = None;
        for storage in &self.layers {
            storage.as_layer().patch_style_at(pos, &mut style);
        }
        style
    }

    /// Collects all spans overlapping `range` in layer/span insertion order into
    /// `out_spans` (as `(local_start, local_end, style)`) and pushes boundary
    /// offsets relative to `range.start` into `out_boundaries`.
    pub fn collect_local_spans(
        &self,
        range: Range<usize>,
        out_spans: &mut Vec<(usize, usize, Style)>,
        out_boundaries: &mut Vec<usize>,
    ) {
        out_spans.clear();
        out_boundaries.clear();
        let len = range.end.saturating_sub(range.start);
        if len == 0 {
            return;
        }
        out_boundaries.push(0);
        out_boundaries.push(len);
        for storage in &self.layers {
            let layer = storage.as_layer();
            layer.for_each_overlapping(range.clone(), |span| {
                let start = span.range.start.max(range.start);
                let end = span.range.end.min(range.end);
                if start < end {
                    let local_start = start - range.start;
                    let local_end = end - range.start;
                    out_spans.push((local_start, local_end, span.style));
                    out_boundaries.push(local_start);
                    out_boundaries.push(local_end);
                }
            });
        }
    }

    /// Resolve all layers into non-overlapping spans clipped to `range`.
    #[must_use]
    pub fn resolve(&self, range: Range<usize>) -> Vec<TextStyleSpan> {
        if range.start >= range.end || self.is_empty() {
            return Vec::new();
        }
        let mut local_spans = Vec::new();
        let mut boundaries = Vec::new();
        self.collect_local_spans(range.clone(), &mut local_spans, &mut boundaries);
        if local_spans.is_empty() {
            return Vec::new();
        }
        boundaries.sort_unstable();
        boundaries.dedup();
        let mut out = Vec::with_capacity(boundaries.len().saturating_sub(1));
        let mut scratch = SweepScratch::default();
        sweep_local_spans(
            &local_spans,
            &boundaries,
            &mut scratch,
            |start, end, style| {
                if let Some(style) = style {
                    out.push(TextStyleSpan::new(
                        range.start + start..range.start + end,
                        style,
                    ));
                }
            },
        );
        out
    }
}

/// Incrementally builds styled read-only text with byte-accurate spans.
#[derive(Debug, Default)]
pub struct StyledTextBuilder {
    text: String,
    spans: Vec<TextStyleSpan>,
    started: bool,
}

impl StyledTextBuilder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn push_line_segments(&mut self, segments: &[(&str, Style)]) {
        if self.started {
            self.text.push('\n');
        }
        self.started = true;
        for (content, style) in segments {
            let start = self.text.len();
            self.text.push_str(content);
            if !content.is_empty() {
                self.spans
                    .push(TextStyleSpan::new(start..self.text.len(), *style));
            }
        }
    }

    pub fn push_styled_line(&mut self, line: &str, style: Style) {
        self.push_line_segments(&[(line, style)]);
    }

    pub fn push_inline_markdown_line(&mut self, line: &str, base_style: Style) {
        if self.started {
            self.text.push('\n');
        }
        self.started = true;
        let code_style = doc_inline_code_style(base_style);
        let mut rest = line;
        while let Some(start) = rest.find('`') {
            if start > 0 {
                let seg_start = self.text.len();
                self.text.push_str(&rest[..start]);
                self.spans
                    .push(TextStyleSpan::new(seg_start..self.text.len(), base_style));
            }
            let after = &rest[start + 1..];
            if let Some(end) = after.find('`') {
                let seg = &after[..end];
                if !seg.is_empty() {
                    let seg_start = self.text.len();
                    self.text.push_str(seg);
                    self.spans
                        .push(TextStyleSpan::new(seg_start..self.text.len(), code_style));
                }
                rest = &after[end + 1..];
            } else {
                let seg_start = self.text.len();
                self.text.push_str(&rest[start..]);
                self.spans
                    .push(TextStyleSpan::new(seg_start..self.text.len(), base_style));
                return;
            }
        }
        if !rest.is_empty() {
            let seg_start = self.text.len();
            self.text.push_str(rest);
            self.spans
                .push(TextStyleSpan::new(seg_start..self.text.len(), base_style));
        }
    }

    pub fn push_styled_text(&mut self, other: &ReadOnlyText) {
        if self.started {
            self.text.push('\n');
        }
        self.started = true;
        let start = self.text.len();
        self.text.push_str(other.text());
        for span in other.styles() {
            self.spans.push(TextStyleSpan::new(
                start + span.range.start..start + span.range.end,
                span.style,
            ));
        }
    }

    #[must_use]
    pub fn finish(self) -> ReadOnlyText {
        ReadOnlyText::new(self.text).with_styles(self.spans)
    }
}

/// Built-in keybinding reference shown in the floating help buffer.
#[must_use]
pub fn help_read_only_text() -> ReadOnlyText {
    let mut builder = StyledTextBuilder::new();
    builder.push_styled_line("tuixt key reference", doc_heading_style());
    builder.push_styled_line("", doc_text_style());
    builder.push_styled_line("Editing (normal mode)", doc_heading_style());
    for (key, desc) in [
        ("i / a / o / O", "enter insert mode"),
        ("h j k l / arrows", "move cursor; counts such as 3j work"),
        ("w b e W B E", "word motions"),
        ("0 ^ $", "line start / first non-blank / line end"),
        ("gg / G", "document start / end"),
        ("{ }", "previous / next paragraph"),
        ("f c / t c", "find / till character on the line"),
        ("/ ? n N", "search, then repeat forward / backward"),
        ("PgUp/PgDn, C-d/C-u", "page and half-page motions"),
        ("v", "visual mode; motions extend the selection"),
        ("o (visual)", "swap the active end of the selection"),
        ("dd / yy / p", "delete line / yank line / paste"),
        ("u / C-r / C-s", "undo / redo / save"),
        ("gd / K / F1", "definition / hover docs / this help"),
        ("Space e/l/c", "explorer / LSP actions / close tab"),
        ("gt / gT", "next / previous tab"),
    ] {
        builder.push_line_segments(&[
            (format!("  {key:<20}").as_str(), doc_code_line_style()),
            (desc, doc_text_style()),
        ]);
    }
    builder.push_styled_line("", doc_text_style());
    builder.push_styled_line("Documentation and help windows [RO]", doc_heading_style());
    builder.push_styled_line(
        "  h j k l w b e { } f t gg G / ? n N v y q Esc PageUp/PageDown C-d/u",
        doc_code_line_style(),
    );
    builder.push_styled_line("Completion docs", doc_heading_style());
    builder.push_styled_line(
        "  F2 focuses the read-only docs pane; F2 again returns to the completion list",
        doc_text_style(),
    );
    builder.finish()
}

/// Convert LSP hover documentation into the visible, styled text that is shown
/// in the documentation buffer.
#[must_use]
pub fn documentation_to_read_only(doc: &Documentation) -> ReadOnlyText {
    let (raw, is_markdown) = match doc {
        Documentation::String(s) => (s.as_str(), false),
        Documentation::MarkupContent(mc) => (mc.value.as_str(), mc.kind == MarkupKind::Markdown),
    };
    let text_style = doc_text_style();
    let code_line_style = doc_code_line_style();
    let heading_style = doc_heading_style();

    let mut builder = StyledTextBuilder::new();
    let mut in_code_block = false;

    for raw_line in raw.lines() {
        if is_markdown && raw_line.trim_start().starts_with("```") {
            in_code_block = !in_code_block;
            continue;
        }
        if in_code_block {
            builder.push_styled_line(raw_line, code_line_style);
            continue;
        }
        if is_markdown && let Some(stripped) = raw_line.trim_start().strip_prefix('#') {
            let heading = stripped.trim_start_matches('#').trim_start();
            builder.push_styled_line(heading, heading_style);
            continue;
        }
        if is_markdown {
            builder.push_inline_markdown_line(raw_line, text_style);
        } else {
            builder.push_styled_line(raw_line, text_style);
        }
    }

    builder.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::TextSource;
    use gen_lsp_types::{MarkupContent, MarkupKind};

    #[test]
    fn markdown_docs_are_formatted_into_styled_text() {
        let doc = Documentation::MarkupContent(MarkupContent::new(
            MarkupKind::Markdown,
            "```rust\nfn foo()\n```\n\n# Heading\nUse `foo` now.".to_string(),
        ));
        let text = documentation_to_read_only(&doc);
        assert_eq!(text.to_text(), "fn foo()\n\nHeading\nUse foo now.");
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
    fn decoration_layers_patch_and_clip() {
        let mut layers = DecorationLayers::new();
        layers.push(syntax_spans(&[(Style::default().fg(Color::Red), 0..6)]));
        layers.push(diagnostic_spans(&[(Color::Yellow, 2..8)]));
        layers.push(visual_selection_spans(4..10));
        let resolved = layers.resolve(1..9);
        let style_at_5 = resolved
            .iter()
            .find(|span| span.range.start <= 5 && span.range.end > 5)
            .map(|span| span.style)
            .unwrap();
        assert_eq!(style_at_5.fg, Some(Color::Red));
        assert!(style_at_5.add_modifier.contains(Modifier::UNDERLINED));
        assert_eq!(style_at_5.underline_color, Some(Color::Yellow));
        assert_eq!(style_at_5.bg, Some(theme::VISUAL_SELECTION_BG));
        assert_eq!(resolved.first().unwrap().range.start, 1);
        assert_eq!(resolved.last().unwrap().range.end, 9);
    }

    #[test]
    fn help_text_lists_core_bindings() {
        let help = help_read_only_text();
        assert!(help.text().contains("tuixt key reference"));
        assert!(help.text().contains("F2 focuses"));
        assert!(help.styles().len() > 5);
    }

    #[test]
    fn plain_string_docs_preserve_lines() {
        let doc = Documentation::String("hello\nworld".to_string());
        let text = documentation_to_read_only(&doc);
        assert_eq!(text.line_count(), 2);
        assert_eq!(text.line_start(1), 6);
    }

    #[test]
    fn indexed_style_layer_preserves_insertion_precedence_when_unsorted() {
        let mut layers = DecorationLayers::new();
        // Later-pushed span (Blue, 0..6) starts earlier than earlier-pushed span (Red, 2..8).
        layers.push(vec![
            TextStyleSpan::new(2..8, Style::default().fg(Color::Red).bg(Color::Black)),
            TextStyleSpan::new(0..6, Style::default().fg(Color::Blue)),
        ]);

        // In the overlap (2..6), Blue must patch over Red while keeping Black bg.
        let at_3 = layers.style_at(3).unwrap();
        assert_eq!(at_3.fg, Some(Color::Blue));
        assert_eq!(at_3.bg, Some(Color::Black));

        // Before the earlier span (0..2), only Blue applies.
        let at_1 = layers.style_at(1).unwrap();
        assert_eq!(at_1.fg, Some(Color::Blue));
        assert_eq!(at_1.bg, None);

        // After the later span (6..8), only Red/Black applies.
        let at_7 = layers.style_at(7).unwrap();
        assert_eq!(at_7.fg, Some(Color::Red));
        assert_eq!(at_7.bg, Some(Color::Black));

        // resolve() must produce identical precedence to style_at().
        let resolved = layers.resolve(0..8);
        let seg_overlap = resolved
            .iter()
            .find(|s| s.range == (2..6))
            .expect("expected resolved segment 2..6");
        assert_eq!(seg_overlap.style.fg, Some(Color::Blue));
        assert_eq!(seg_overlap.style.bg, Some(Color::Black));
    }

    #[test]
    fn documentation_to_read_only_preserves_leading_blank_lines() {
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
}
