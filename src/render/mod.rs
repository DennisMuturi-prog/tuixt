pub mod decorations;
pub mod text_view;
pub mod viewport;

pub use decorations::{
    DecorationLayers, DocFormat, IndexedStyleLayer, diagnostic_spans, syntax_spans,
    visual_selection_spans,
};
pub use text_view::{TextViewOptions, draw_text_view, max_line_width, slice_viewport_row};
pub use viewport::{
    ActiveLineHighlight, EditorRenderScratch, EditorViewportOptions, decimal_digits,
    draw_editor_viewport, draw_editor_viewport_with_scratch,
};
