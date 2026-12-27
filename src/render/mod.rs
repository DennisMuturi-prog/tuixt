pub mod decorations;
pub mod text_view;

pub use decorations::{
    DecorationLayers, IndexedStyleLayer, diagnostic_spans, syntax_spans, visual_selection_spans,
};
pub use text_view::{
    TextViewOptions, draw_lines, draw_text_view, max_line_width, slice_viewport_row, viewport_lines,
};
