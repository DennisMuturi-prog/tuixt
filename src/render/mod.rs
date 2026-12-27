pub mod decorations;
pub mod text_view;

pub use decorations::{
    DecorationLayers, DocFormat, IndexedStyleLayer, diagnostic_spans, syntax_spans,
    visual_selection_spans,
};
pub use text_view::{TextViewOptions, draw_text_view, max_line_width, slice_viewport_row};
