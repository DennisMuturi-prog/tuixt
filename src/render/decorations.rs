use std::{ops::Range, rc::Rc};

use gen_lsp_types::{Documentation, MarkupKind};
use ratatui::style::{Color, Modifier, Style};

use crate::text::{ReadOnlyText, TextStyleSpan};
use crate::theme;

pub const DOC_TEXT_COLOR: Color = Color::Rgb(208, 216, 244);
pub const DOC_CODE_COLOR: Color = Color::Rgb(158, 207, 255);
pub const DOC_HEADING_COLOR: Color = theme::YELLOW;
pub const DOC_INLINE_CODE_COLOR: Color = Color::Rgb(158, 207, 255);
pub const DOC_INLINE_CODE_BG: Color = Color::Rgb(34, 43, 68);
pub const VISUAL_SELECTION_BG: Color = Color::Rgb(46, 76, 132);

pub fn doc_text_style() -> Style {
    Style::default().fg(DOC_TEXT_COLOR)
}

pub fn doc_code_line_style() -> Style {
    Style::default().fg(DOC_CODE_COLOR)
}

pub fn doc_heading_style() -> Style {
    Style::default()
        .fg(DOC_HEADING_COLOR)
        .add_modifier(Modifier::BOLD)
}

pub fn doc_inline_code_style(base: Style) -> Style {
    base.fg(DOC_INLINE_CODE_COLOR).bg(DOC_INLINE_CODE_BG)
}

/// Underline style used for LSP diagnostics in the editor.
pub fn diagnostic_style(color: Color) -> Style {
    Style::default()
        .add_modifier(Modifier::UNDERLINED)
        .underline_color(color)
}

/// Selection background style used for visual mode.
pub fn visual_selection_style() -> Style {
    Style::default().bg(VISUAL_SELECTION_BG)
}

pub fn syntax_spans(ranges: &[(Style, Range<usize>)]) -> Vec<TextStyleSpan> {
    ranges
        .iter()
        .filter(|(_, range)| range.start < range.end)
        .map(|(style, range)| TextStyleSpan::new(range.clone(), *style))
        .collect()
}

pub fn diagnostic_spans(ranges: &[(Color, Range<usize>)]) -> Vec<TextStyleSpan> {
    ranges
        .iter()
        .filter(|(_, range)| range.start < range.end)
        .map(|(color, range)| TextStyleSpan::new(range.clone(), diagnostic_style(*color)))
        .collect()
}

pub fn visual_selection_spans(range: Range<usize>) -> Vec<TextStyleSpan> {
    if range.start < range.end {
        vec![TextStyleSpan::new(range, visual_selection_style())]
    } else {
        Vec::new()
    }
}

/// Indexed layer of style spans sorted by `range.start` with prefix max-end
/// metadata for O(log N + K) range overlap queries.
#[derive(Clone, Debug, Default)]
pub struct IndexedStyleLayer {
    spans: Vec<TextStyleSpan>,
    prefix_max_end: Vec<usize>,
}

impl IndexedStyleLayer {
    pub fn from_spans(mut spans: Vec<TextStyleSpan>) -> Self {
        let is_sorted = spans
            .windows(2)
            .all(|w| w[0].range.start <= w[1].range.start);
        if !is_sorted {
            spans.sort_by_key(|s| s.range.start);
        }
        let mut prefix_max_end = Vec::with_capacity(spans.len());
        let mut max_end = 0usize;
        for span in &spans {
            max_end = max_end.max(span.range.end);
            prefix_max_end.push(max_end);
        }
        Self {
            spans,
            prefix_max_end,
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    #[inline]
    pub fn first_overlapping_idx(&self, start: usize) -> usize {
        self.prefix_max_end.partition_point(|&m| m <= start)
    }

    #[inline]
    pub fn spans(&self) -> &[TextStyleSpan] {
        &self.spans
    }

    #[inline]
    pub fn as_ptr(&self) -> *const TextStyleSpan {
        self.spans.as_ptr()
    }

    #[inline]
    pub fn overlapping_slice(&self, range: Range<usize>) -> &[TextStyleSpan] {
        if self.spans.is_empty() || range.start >= range.end {
            return &[];
        }
        let first = self.first_overlapping_idx(range.start);
        if first >= self.spans.len() {
            return &[];
        }
        let tail = &self.spans[first..];
        let count = tail.partition_point(|s| s.range.start < range.end);
        &tail[..count]
    }
}

#[derive(Clone, Debug)]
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
#[derive(Clone, Debug, Default)]
pub struct DecorationLayers {
    layers: Vec<LayerStorage>,
}

impl DecorationLayers {
    pub fn new() -> Self {
        Self::default()
    }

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

    pub fn style_at(&self, pos: usize) -> Option<Style> {
        let mut style: Option<Style> = None;
        for storage in &self.layers {
            let layer = storage.as_layer();
            let first = layer.first_overlapping_idx(pos);
            for span in &layer.spans[first..] {
                if span.range.start > pos {
                    break;
                }
                if pos < span.range.end {
                    style = Some(match style {
                        Some(existing) => existing.patch(span.style),
                        None => span.style,
                    });
                }
            }
        }
        style
    }

    /// Collects all spans overlapping `range` in layer/span order into `out_spans`
    /// (as `(local_start, local_end, style)`) and pushes boundary offsets relative
    /// to `range.start` into `out_boundaries`.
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
            for span in layer.overlapping_slice(range.clone()) {
                let start = span.range.start.max(range.start);
                let end = span.range.end.min(range.end);
                if start < end {
                    let local_start = start - range.start;
                    let local_end = end - range.start;
                    out_spans.push((local_start, local_end, span.style));
                    out_boundaries.push(local_start);
                    out_boundaries.push(local_end);
                }
            }
        }
    }

    /// Resolve all layers into non-overlapping spans clipped to `range`.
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
        for pair in boundaries.windows(2) {
            let start = pair[0];
            let end = pair[1];
            if start >= end {
                continue;
            }
            let mut style: Option<Style> = None;
            for &(s, e, sp_style) in &local_spans {
                if s <= start && start < e {
                    style = Some(match style {
                        Some(existing) => existing.patch(sp_style),
                        None => sp_style,
                    });
                }
            }
            if let Some(style) = style {
                out.push(TextStyleSpan::new(
                    range.start + start..range.start + end,
                    style,
                ));
            }
        }
        out
    }
}

/// Incrementally builds styled read-only text with byte-accurate spans.
#[derive(Default)]
pub struct StyledTextBuilder {
    text: String,
    spans: Vec<TextStyleSpan>,
    started: bool,
}

impl StyledTextBuilder {
    pub fn new() -> Self {
        Self::default()
    }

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

    pub fn finish(self) -> ReadOnlyText {
        ReadOnlyText::new(self.text).with_styles(self.spans)
    }
}

/// Append a styled line to a `ReadOnlyText` being constructed.
pub fn push_styled_line(
    text: &mut String,
    spans: &mut Vec<TextStyleSpan>,
    line: &str,
    style: Style,
) {
    if !text.is_empty() {
        text.push('\n');
    }
    let start = text.len();
    text.push_str(line);
    if !line.is_empty() {
        spans.push(TextStyleSpan::new(start..text.len(), style));
    }
}

fn push_inline_markdown_line(
    text: &mut String,
    spans: &mut Vec<TextStyleSpan>,
    line: &str,
    base_style: Style,
) {
    if !text.is_empty() {
        text.push('\n');
    }
    let line_start = text.len();
    let mut rest = line;
    let code_style = doc_inline_code_style(base_style);
    // Build the line in a temporary string first so spans can be emitted
    // without holding a mutable borrow across segments.
    let mut line_text = String::new();
    let mut line_spans: Vec<(usize, usize, Style)> = Vec::new();
    while let Some(start) = rest.find('`') {
        if start > 0 {
            let seg = &rest[..start];
            let s = line_text.len();
            line_text.push_str(seg);
            line_spans.push((s, line_text.len(), base_style));
        }
        let after = &rest[start + 1..];
        if let Some(end) = after.find('`') {
            let seg = &after[..end];
            if !seg.is_empty() {
                let s = line_text.len();
                line_text.push_str(seg);
                line_spans.push((s, line_text.len(), code_style));
            }
            rest = &after[end + 1..];
        } else {
            let s = line_text.len();
            line_text.push_str(&rest[start..]);
            line_spans.push((s, line_text.len(), base_style));
            rest = "";
            break;
        }
    }
    if !rest.is_empty() {
        let s = line_text.len();
        line_text.push_str(rest);
        line_spans.push((s, line_text.len(), base_style));
    }
    text.push_str(&line_text);
    for (start, end, style) in line_spans {
        if start < end {
            spans.push(TextStyleSpan::new(
                line_start + start..line_start + end,
                style,
            ));
        }
    }
}

/// Built-in keybinding reference shown in the floating help buffer.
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
pub fn documentation_to_read_only(doc: &Documentation) -> ReadOnlyText {
    let (raw, is_markdown) = match doc {
        Documentation::String(s) => (s.as_str(), false),
        Documentation::MarkupContent(mc) => (mc.value.as_str(), mc.kind == MarkupKind::Markdown),
    };
    let text_style = doc_text_style();
    let code_line_style = doc_code_line_style();
    let heading_style = doc_heading_style();

    let mut text = String::new();
    let mut spans = Vec::new();
    let mut in_code_block = false;

    for raw_line in raw.lines() {
        if is_markdown && raw_line.trim_start().starts_with("```") {
            in_code_block = !in_code_block;
            continue;
        }
        if in_code_block {
            push_styled_line(&mut text, &mut spans, raw_line, code_line_style);
            continue;
        }
        if is_markdown && let Some(stripped) = raw_line.trim_start().strip_prefix('#') {
            let heading = stripped.trim_start_matches('#').trim_start();
            push_styled_line(&mut text, &mut spans, heading, heading_style);
            continue;
        }
        if is_markdown {
            push_inline_markdown_line(&mut text, &mut spans, raw_line, text_style);
        } else {
            push_styled_line(&mut text, &mut spans, raw_line, text_style);
        }
    }

    ReadOnlyText::new(text).with_styles(spans)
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
                .any(|span| span.style.fg == Some(DOC_CODE_COLOR))
        );
        assert!(
            text.styles()
                .iter()
                .any(|span| span.style.fg == Some(DOC_HEADING_COLOR))
        );
        assert!(
            text.styles()
                .iter()
                .any(|span| span.style.bg == Some(DOC_INLINE_CODE_BG))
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
        assert_eq!(style_at_5.bg, Some(VISUAL_SELECTION_BG));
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
}
