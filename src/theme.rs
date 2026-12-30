//! Cohesive colour palette and styling helpers shared by every screen.
//!
//! Defaults to the official Catppuccin Mocha palette (cool slate-indigo
//! surfaces, crisp lavender-white text, and pastel mauve, blue, peach, green,
//! and sky accents), while preserving Everforest Dark as a built-in preset.

use ratatui::style::{Color, Modifier, Style};

/// Built-in editor colour themes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Theme {
    /// Official Catppuccin Mocha dark palette (default).
    #[default]
    CatppuccinMocha,
    /// Everforest Dark palette.
    EverforestDark,
}

impl Theme {
    /// Returns the colour palette for this theme.
    #[must_use]
    pub const fn palette(self) -> &'static ThemePalette {
        match self {
            Self::CatppuccinMocha => &CATPPUCCIN_MOCHA,
            Self::EverforestDark => &EVERFOREST_DARK,
        }
    }
}

/// Tree-sitter syntax highlight colours for a [`ThemePalette`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyntaxPalette {
    pub default_fg: Color,
    pub comment: Color,
    pub comment_doc: Color,
    pub keyword: Color,
    pub function: Color,
    pub function_builtin: Color,
    pub function_macro: Color,
    pub ty: Color,
    pub constructor: Color,
    pub variable_builtin: Color,
    pub constant: Color,
    pub string: Color,
    pub escape: Color,
    pub attribute: Color,
    pub punctuation_special: Color,
    pub property: Color,
    pub parameter: Color,
    pub label: Color,
    pub operator: Color,
    pub punctuation: Color,
    pub tag: Color,
}

/// Complete UI and syntax colour palette for the editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemePalette {
    // Base surfaces
    pub bg_deep: Color,
    pub bg: Color,
    pub bg_header: Color,
    pub bg_breadcrumb: Color,
    pub bg_gutter: Color,
    pub bg_active_line: Color,
    pub bg_active_gutter: Color,
    pub surface: Color,
    pub surface_hi: Color,
    pub overlay: Color,
    pub shadow: Color,

    // Lines and borders
    pub border: Color,
    pub border_soft: Color,
    pub border_focus: Color,

    // Text
    pub text: Color,
    pub text_bright: Color,
    pub text_muted: Color,
    pub text_dim: Color,

    // Accents
    pub accent: Color,
    pub accent_bright: Color,
    pub cyan: Color,
    pub teal: Color,
    pub green: Color,
    pub yellow: Color,
    pub orange: Color,
    pub red: Color,
    pub purple: Color,
    pub pink: Color,

    // Selection / highlights
    pub selection_bg: Color,
    pub visual_selection_bg: Color,
    pub tab_active_bg: Color,
    pub badge_bg: Color,

    // Documentation surfaces
    pub doc_text: Color,
    pub doc_code: Color,
    pub doc_inline_code_bg: Color,

    // Syntax highlighting
    pub syntax: SyntaxPalette,
}

impl ThemePalette {
    /// Default foreground style for uncaptured syntax tokens.
    #[must_use]
    pub const fn default_syntax_style(&self) -> Style {
        Style::new().fg(self.syntax.default_fg)
    }

    /// Maps a tree-sitter highlight capture name to a terminal [`Style`].
    #[must_use]
    pub fn style_for_capture(&self, name: &str) -> Style {
        match name {
            "comment" => Style::new()
                .fg(self.syntax.comment)
                .add_modifier(Modifier::ITALIC),
            "comment.documentation" => Style::new()
                .fg(self.syntax.comment_doc)
                .add_modifier(Modifier::ITALIC),
            "keyword" => Style::new()
                .fg(self.syntax.keyword)
                .add_modifier(Modifier::BOLD),
            "function" | "function.method" => Style::new().fg(self.syntax.function),
            "function.builtin" => Style::new().fg(self.syntax.function_builtin),
            "function.macro" | "function.special" => Style::new().fg(self.syntax.function_macro),
            "type" | "type.builtin" => Style::new().fg(self.syntax.ty),
            "constructor" => Style::new().fg(self.syntax.constructor),
            "variable.builtin" => Style::new().fg(self.syntax.variable_builtin),
            "constant" | "constant.builtin" | "number" => Style::new().fg(self.syntax.constant),
            "string" => Style::new().fg(self.syntax.string),
            "escape" => Style::new().fg(self.syntax.escape),
            "attribute" => Style::new().fg(self.syntax.attribute),
            "punctuation.special" => Style::new().fg(self.syntax.punctuation_special),
            "property" => Style::new().fg(self.syntax.property),
            "variable.parameter" => Style::new()
                .fg(self.syntax.parameter)
                .add_modifier(Modifier::ITALIC),
            "label" => Style::new()
                .fg(self.syntax.label)
                .add_modifier(Modifier::ITALIC),
            "operator" => Style::new().fg(self.syntax.operator),
            "delimiter" | "punctuation.bracket" | "punctuation.delimiter" | "tag.delimiter" => {
                Style::new().fg(self.syntax.punctuation)
            }
            "tag" => Style::new().fg(self.syntax.tag),
            "tag.attribute" => Style::new().fg(self.syntax.attribute),
            _ => match name.split('.').next() {
                Some(base) if base != name => self.style_for_capture(base),
                _ => self.default_syntax_style(),
            },
        }
    }
}

/// Official Catppuccin Mocha palette.
pub const CATPPUCCIN_MOCHA: ThemePalette = ThemePalette {
    // Base surfaces (Crust #11111b, Mantle #181825, Base #1e1e2e, Surface0 #313244)
    bg_deep: Color::Rgb(0x11, 0x11, 0x1B),
    bg: Color::Rgb(0x1E, 0x1E, 0x2E),
    bg_header: Color::Rgb(0x18, 0x18, 0x25),
    bg_breadcrumb: Color::Rgb(0x1B, 0x1B, 0x29),
    bg_gutter: Color::Rgb(0x18, 0x18, 0x25),
    bg_active_line: Color::Rgb(0x2A, 0x2B, 0x3C),
    bg_active_gutter: Color::Rgb(0x26, 0x27, 0x38),
    surface: Color::Rgb(0x18, 0x18, 0x25),
    surface_hi: Color::Rgb(0x31, 0x32, 0x44),
    overlay: Color::Rgb(0x25, 0x26, 0x37),
    shadow: Color::Rgb(0x11, 0x11, 0x1B),

    // Lines and borders (Surface2 #585b70, Surface0 #313244, Lavender #b4befe)
    border: Color::Rgb(0x58, 0x5B, 0x70),
    border_soft: Color::Rgb(0x31, 0x32, 0x44),
    border_focus: Color::Rgb(0xB4, 0xBE, 0xFE),

    // Text (Text #cdd6f4, Rosewater #f5e0dc, Subtext0 #a6adc8, Overlay0 #6c7086)
    text: Color::Rgb(0xCD, 0xD6, 0xF4),
    text_bright: Color::Rgb(0xF5, 0xE0, 0xDC),
    text_muted: Color::Rgb(0xA6, 0xAD, 0xC8),
    text_dim: Color::Rgb(0x6C, 0x70, 0x86),

    // Accents (Mauve, Lavender, Sky, Teal, Green, Yellow, Peach, Red, Mauve, Pink)
    accent: Color::Rgb(0xCB, 0xA6, 0xF7),
    accent_bright: Color::Rgb(0xB4, 0xBE, 0xFE),
    cyan: Color::Rgb(0x89, 0xDC, 0xEB),
    teal: Color::Rgb(0x94, 0xE2, 0xD5),
    green: Color::Rgb(0xA6, 0xE3, 0xA1),
    yellow: Color::Rgb(0xF9, 0xE2, 0xAF),
    orange: Color::Rgb(0xFA, 0xB3, 0x87),
    red: Color::Rgb(0xF3, 0x8B, 0xA8),
    purple: Color::Rgb(0xCB, 0xA6, 0xF7),
    pink: Color::Rgb(0xF5, 0xC2, 0xE7),

    // Selection / highlights (Surface1 #45475a, Surface0 #313244)
    selection_bg: Color::Rgb(0x45, 0x47, 0x5A),
    visual_selection_bg: Color::Rgb(0x45, 0x47, 0x5A),
    tab_active_bg: Color::Rgb(0x31, 0x32, 0x44),
    badge_bg: Color::Rgb(0x31, 0x32, 0x44),

    // Documentation surfaces
    doc_text: Color::Rgb(0xCD, 0xD6, 0xF4),
    doc_code: Color::Rgb(0xA6, 0xE3, 0xA1),
    doc_inline_code_bg: Color::Rgb(0x31, 0x32, 0x44),

    // Official Catppuccin Mocha syntax roles
    syntax: SyntaxPalette {
        default_fg: Color::Rgb(0xCD, 0xD6, 0xF4),          // Text
        comment: Color::Rgb(0x93, 0x99, 0xB2),             // Overlay 2
        comment_doc: Color::Rgb(0xA6, 0xAD, 0xC8),         // Subtext 0
        keyword: Color::Rgb(0xCB, 0xA6, 0xF7),             // Mauve
        function: Color::Rgb(0x89, 0xB4, 0xFA),            // Blue
        function_builtin: Color::Rgb(0xFA, 0xB3, 0x87),    // Peach
        function_macro: Color::Rgb(0xF5, 0xC2, 0xE7),      // Pink
        ty: Color::Rgb(0xF9, 0xE2, 0xAF),                  // Yellow
        constructor: Color::Rgb(0x74, 0xC7, 0xEC),         // Sapphire
        variable_builtin: Color::Rgb(0xF3, 0x8B, 0xA8),    // Red
        constant: Color::Rgb(0xFA, 0xB3, 0x87),            // Peach
        string: Color::Rgb(0xA6, 0xE3, 0xA1),              // Green
        escape: Color::Rgb(0xF5, 0xC2, 0xE7),              // Pink
        attribute: Color::Rgb(0xF9, 0xE2, 0xAF),           // Yellow
        punctuation_special: Color::Rgb(0xF5, 0xC2, 0xE7), // Pink
        property: Color::Rgb(0xB4, 0xBE, 0xFE),            // Lavender
        parameter: Color::Rgb(0xEB, 0xA0, 0xAC),           // Maroon
        label: Color::Rgb(0x74, 0xC7, 0xEC),               // Sapphire
        operator: Color::Rgb(0x89, 0xDC, 0xEB),            // Sky
        punctuation: Color::Rgb(0x93, 0x99, 0xB2),         // Overlay 2
        tag: Color::Rgb(0x89, 0xB4, 0xFA),                 // Blue
    },
};

/// Everforest Dark palette.
pub const EVERFOREST_DARK: ThemePalette = ThemePalette {
    // Base surfaces
    bg_deep: Color::Rgb(27, 32, 35),
    bg: Color::Rgb(36, 43, 47),
    bg_header: Color::Rgb(45, 53, 58),
    bg_breadcrumb: Color::Rgb(40, 48, 52),
    bg_gutter: Color::Rgb(32, 38, 42),
    bg_active_line: Color::Rgb(48, 58, 60),
    bg_active_gutter: Color::Rgb(44, 53, 55),
    surface: Color::Rgb(42, 50, 54),
    surface_hi: Color::Rgb(56, 67, 70),
    overlay: Color::Rgb(46, 55, 59),
    shadow: Color::Rgb(20, 24, 26),

    // Lines and borders
    border: Color::Rgb(79, 91, 88),
    border_soft: Color::Rgb(60, 71, 71),
    border_focus: Color::Rgb(147, 178, 126),

    // Text
    text: Color::Rgb(211, 198, 170),
    text_bright: Color::Rgb(236, 226, 204),
    text_muted: Color::Rgb(157, 169, 160),
    text_dim: Color::Rgb(122, 132, 120),

    // Accents
    accent: Color::Rgb(167, 192, 128),
    accent_bright: Color::Rgb(196, 217, 159),
    cyan: Color::Rgb(127, 187, 179),
    teal: Color::Rgb(118, 184, 168),
    green: Color::Rgb(131, 192, 146),
    yellow: Color::Rgb(219, 188, 127),
    orange: Color::Rgb(230, 152, 117),
    red: Color::Rgb(230, 126, 128),
    purple: Color::Rgb(214, 153, 182),
    pink: Color::Rgb(227, 148, 167),

    // Selection / highlights
    selection_bg: Color::Rgb(60, 76, 67),
    visual_selection_bg: Color::Rgb(67, 88, 76),
    tab_active_bg: Color::Rgb(58, 71, 66),
    badge_bg: Color::Rgb(55, 66, 65),

    // Documentation surfaces
    doc_text: Color::Rgb(216, 205, 180),
    doc_code: Color::Rgb(131, 192, 146),
    doc_inline_code_bg: Color::Rgb(54, 65, 64),

    // Syntax highlighting
    syntax: SyntaxPalette {
        default_fg: Color::Rgb(0xDC, 0xD0, 0xB8),
        comment: Color::Rgb(0x85, 0x92, 0x89),
        comment_doc: Color::Rgb(0x9D, 0xA9, 0xA0),
        keyword: Color::Rgb(0xE6, 0x7E, 0x80),
        function: Color::Rgb(0xA7, 0xC0, 0x80),
        function_builtin: Color::Rgb(0x83, 0xC0, 0x92),
        function_macro: Color::Rgb(0x7F, 0xBB, 0xB3),
        ty: Color::Rgb(0xDB, 0xBC, 0x7F),
        constructor: Color::Rgb(0xD6, 0x99, 0xB6),
        variable_builtin: Color::Rgb(0xD6, 0x99, 0xB6),
        constant: Color::Rgb(0xE6, 0x98, 0x75),
        string: Color::Rgb(0x83, 0xC0, 0x92),
        escape: Color::Rgb(0xD6, 0x99, 0xB6),
        attribute: Color::Rgb(0xD6, 0x99, 0xB6),
        punctuation_special: Color::Rgb(0xD6, 0x99, 0xB6),
        property: Color::Rgb(0x7F, 0xBB, 0xB3),
        parameter: Color::Rgb(0xDF, 0xB8, 0x99),
        label: Color::Rgb(0xE6, 0x98, 0x75),
        operator: Color::Rgb(0xE6, 0x98, 0x75),
        punctuation: Color::Rgb(0x9D, 0xA9, 0xA0),
        tag: Color::Rgb(0xE6, 0x98, 0x75),
    },
};

/// Active default palette used across the editor.
pub const DEFAULT_THEME: ThemePalette = CATPPUCCIN_MOCHA;

// Base surfaces
pub const BG_DEEP: Color = DEFAULT_THEME.bg_deep;
pub const BG: Color = DEFAULT_THEME.bg;
pub const BG_HEADER: Color = DEFAULT_THEME.bg_header;
pub const BG_BREADCRUMB: Color = DEFAULT_THEME.bg_breadcrumb;
pub const BG_GUTTER: Color = DEFAULT_THEME.bg_gutter;
pub const BG_ACTIVE_LINE: Color = DEFAULT_THEME.bg_active_line;
pub const BG_ACTIVE_GUTTER: Color = DEFAULT_THEME.bg_active_gutter;
pub const SURFACE: Color = DEFAULT_THEME.surface;
pub const SURFACE_HI: Color = DEFAULT_THEME.surface_hi;
pub const OVERLAY: Color = DEFAULT_THEME.overlay;
pub const SHADOW: Color = DEFAULT_THEME.shadow;

// Lines and borders
pub const BORDER: Color = DEFAULT_THEME.border;
pub const BORDER_SOFT: Color = DEFAULT_THEME.border_soft;
pub const BORDER_FOCUS: Color = DEFAULT_THEME.border_focus;

// Text
pub const TEXT: Color = DEFAULT_THEME.text;
pub const TEXT_BRIGHT: Color = DEFAULT_THEME.text_bright;
pub const TEXT_MUTED: Color = DEFAULT_THEME.text_muted;
pub const TEXT_DIM: Color = DEFAULT_THEME.text_dim;

// Accents
pub const ACCENT: Color = DEFAULT_THEME.accent;
pub const ACCENT_BRIGHT: Color = DEFAULT_THEME.accent_bright;
pub const CYAN: Color = DEFAULT_THEME.cyan;
pub const TEAL: Color = DEFAULT_THEME.teal;
pub const GREEN: Color = DEFAULT_THEME.green;
pub const YELLOW: Color = DEFAULT_THEME.yellow;
pub const ORANGE: Color = DEFAULT_THEME.orange;
pub const RED: Color = DEFAULT_THEME.red;
pub const PURPLE: Color = DEFAULT_THEME.purple;
pub const PINK: Color = DEFAULT_THEME.pink;

// Selection / highlights
pub const SELECTION_BG: Color = DEFAULT_THEME.selection_bg;
pub const VISUAL_SELECTION_BG: Color = DEFAULT_THEME.visual_selection_bg;
pub const TAB_ACTIVE_BG: Color = DEFAULT_THEME.tab_active_bg;
pub const BADGE_BG: Color = DEFAULT_THEME.badge_bg;

// Documentation surfaces
pub const DOC_TEXT: Color = DEFAULT_THEME.doc_text;
pub const DOC_CODE: Color = DEFAULT_THEME.doc_code;
pub const DOC_INLINE_CODE_BG: Color = DEFAULT_THEME.doc_inline_code_bg;

/// Default foreground style for uncaptured syntax tokens.
pub const DEFAULT_SYNTAX_STYLE: Style = DEFAULT_THEME.default_syntax_style();

/// Base background and foreground style for floating overlays.
#[must_use]
pub const fn overlay_style() -> Style {
    Style::new().bg(OVERLAY).fg(TEXT)
}

/// Maps a tree-sitter highlight capture name to a terminal [`Style`] in [`DEFAULT_THEME`].
#[must_use]
pub fn style_for_capture(name: &str) -> Style {
    DEFAULT_THEME.style_for_capture(name)
}

/// Builds a capture-index-aligned style table for a compiled tree-sitter query.
#[must_use]
pub fn build_capture_styles(capture_names: &[&str]) -> Vec<Style> {
    capture_names
        .iter()
        .map(|name| style_for_capture(name))
        .collect()
}

/// A small "keycap" style used in hints and confirmation dialogs.
#[must_use]
pub const fn key_style(accent: Color) -> Style {
    Style::new()
        .fg(accent)
        .bg(BADGE_BG)
        .add_modifier(Modifier::BOLD)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_theme_is_catppuccin_mocha() {
        assert_eq!(Theme::default(), Theme::CatppuccinMocha);
        assert_eq!(*Theme::default().palette(), CATPPUCCIN_MOCHA);
        assert_eq!(DEFAULT_THEME, CATPPUCCIN_MOCHA);
        assert_eq!(BG, Color::Rgb(0x1E, 0x1E, 0x2E));
        assert_eq!(TEXT, Color::Rgb(0xCD, 0xD6, 0xF4));
        assert_eq!(BORDER_FOCUS, Color::Rgb(0xB4, 0xBE, 0xFE));
    }

    #[test]
    fn capture_styles_use_catppuccin_mocha_and_fall_back_on_dotted_names() {
        assert_eq!(
            style_for_capture("keyword"),
            Style::new()
                .fg(Color::Rgb(0xCB, 0xA6, 0xF7))
                .add_modifier(Modifier::BOLD)
        );
        assert_eq!(
            style_for_capture("keyword.control"),
            style_for_capture("keyword")
        );
        assert_eq!(
            style_for_capture("function"),
            Style::new().fg(Color::Rgb(0x89, 0xB4, 0xFA))
        );
        assert_eq!(
            style_for_capture("string"),
            Style::new().fg(Color::Rgb(0xA6, 0xE3, 0xA1))
        );
        assert_eq!(style_for_capture("unknown.capture"), DEFAULT_SYNTAX_STYLE);
    }

    #[test]
    fn everforest_dark_preset_remains_available() {
        let everforest = Theme::EverforestDark.palette();
        assert_eq!(everforest.bg, Color::Rgb(36, 43, 47));
        assert_eq!(
            everforest.style_for_capture("keyword"),
            Style::new()
                .fg(Color::Rgb(0xE6, 0x7E, 0x80))
                .add_modifier(Modifier::BOLD)
        );
    }

    #[test]
    fn build_capture_styles_maps_each_capture_in_order() {
        let styles = build_capture_styles(&["comment", "string", "unknown"]);
        assert_eq!(
            styles,
            vec![
                style_for_capture("comment"),
                style_for_capture("string"),
                DEFAULT_SYNTAX_STYLE,
            ]
        );
    }

    #[test]
    fn markup_tag_capture_styles_are_distinct_and_preserve_dotted_fallback() {
        for theme in [Theme::CatppuccinMocha, Theme::EverforestDark] {
            let palette = theme.palette();
            let default = palette.default_syntax_style();
            let tag = palette.style_for_capture("tag");
            let tag_attr = palette.style_for_capture("tag.attribute");
            let tag_delim = palette.style_for_capture("tag.delimiter");

            assert_eq!(tag, Style::new().fg(palette.syntax.tag), "{theme:?} tag");
            assert_eq!(
                tag_attr,
                Style::new().fg(palette.syntax.attribute),
                "{theme:?} tag.attribute"
            );
            assert_eq!(
                tag_delim,
                Style::new().fg(palette.syntax.punctuation),
                "{theme:?} tag.delimiter"
            );

            assert_ne!(tag, default, "{theme:?} tag must be non-default");
            assert_ne!(
                tag_attr, default,
                "{theme:?} tag.attribute must be non-default"
            );
            assert_ne!(
                tag_delim, default,
                "{theme:?} tag.delimiter must be non-default"
            );
            assert_ne!(tag, tag_attr, "{theme:?} tag vs tag.attribute");
            assert_ne!(tag, tag_delim, "{theme:?} tag vs tag.delimiter");
            assert_ne!(
                tag_attr, tag_delim,
                "{theme:?} tag.attribute vs tag.delimiter"
            );

            assert_eq!(
                palette.style_for_capture("tag.builtin"),
                tag,
                "{theme:?} dotted fallback tag.builtin -> tag"
            );
        }
    }
}
