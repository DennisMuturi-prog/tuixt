//! Cohesive colour palette and styling helpers shared by every screen.
//!
//! The palette is an Everforest Dark theme with deep forest-slate surfaces,
//! warm cream text, and soft moss green, warm sand, eucalyptus aqua, and coral
//! accents. Keeping it in one place makes the editor, launcher, sidebar and
//! floating surfaces feel like one polished product.

use ratatui::style::{Color, Modifier, Style};

// Base surfaces
pub const BG_DEEP: Color = Color::Rgb(27, 32, 35);
pub const BG: Color = Color::Rgb(36, 43, 47);
pub const BG_HEADER: Color = Color::Rgb(45, 53, 58);
pub const BG_BREADCRUMB: Color = Color::Rgb(40, 48, 52);
pub const BG_GUTTER: Color = Color::Rgb(32, 38, 42);
pub const BG_ACTIVE_LINE: Color = Color::Rgb(48, 58, 60);
pub const BG_ACTIVE_GUTTER: Color = Color::Rgb(44, 53, 55);
pub const SURFACE: Color = Color::Rgb(42, 50, 54);
pub const SURFACE_HI: Color = Color::Rgb(56, 67, 70);
pub const OVERLAY: Color = Color::Rgb(46, 55, 59);
pub const SHADOW: Color = Color::Rgb(20, 24, 26);

// Lines and borders
pub const BORDER: Color = Color::Rgb(79, 91, 88);
pub const BORDER_SOFT: Color = Color::Rgb(60, 71, 71);
pub const BORDER_FOCUS: Color = Color::Rgb(147, 178, 126);

// Text
pub const TEXT: Color = Color::Rgb(211, 198, 170);
pub const TEXT_BRIGHT: Color = Color::Rgb(236, 226, 204);
pub const TEXT_MUTED: Color = Color::Rgb(157, 169, 160);
pub const TEXT_DIM: Color = Color::Rgb(122, 132, 120);

// Accents
pub const ACCENT: Color = Color::Rgb(167, 192, 128);
pub const ACCENT_BRIGHT: Color = Color::Rgb(196, 217, 159);
pub const CYAN: Color = Color::Rgb(127, 187, 179);
pub const TEAL: Color = Color::Rgb(118, 184, 168);
pub const GREEN: Color = Color::Rgb(131, 192, 146);
pub const YELLOW: Color = Color::Rgb(219, 188, 127);
pub const ORANGE: Color = Color::Rgb(230, 152, 117);
pub const RED: Color = Color::Rgb(230, 126, 128);
pub const PURPLE: Color = Color::Rgb(214, 153, 182);
pub const PINK: Color = Color::Rgb(227, 148, 167);

// Selection / highlights
pub const SELECTION_BG: Color = Color::Rgb(60, 76, 67);
pub const VISUAL_SELECTION_BG: Color = Color::Rgb(67, 88, 76);
pub const TAB_ACTIVE_BG: Color = Color::Rgb(58, 71, 66);
pub const BADGE_BG: Color = Color::Rgb(55, 66, 65);

// Documentation surfaces
pub const DOC_TEXT: Color = Color::Rgb(216, 205, 180);
pub const DOC_CODE: Color = Color::Rgb(131, 192, 146);
pub const DOC_INLINE_CODE_BG: Color = Color::Rgb(54, 65, 64);

/// Default foreground style for uncaptured syntax tokens.
pub const DEFAULT_SYNTAX_STYLE: Style = Style::new().fg(Color::Rgb(0xDC, 0xD0, 0xB8));

#[must_use]
pub const fn overlay_style() -> Style {
    Style::new().bg(OVERLAY).fg(TEXT)
}

/// Maps a tree-sitter highlight capture name to a terminal [`Style`].
#[must_use]
pub fn style_for_capture(name: &str) -> Style {
    match name {
        "comment" => Style::new()
            .fg(Color::Rgb(0x85, 0x92, 0x89))
            .add_modifier(Modifier::ITALIC),
        "comment.documentation" => Style::new()
            .fg(Color::Rgb(0x9D, 0xA9, 0xA0))
            .add_modifier(Modifier::ITALIC),
        "keyword" => Style::new()
            .fg(Color::Rgb(0xE6, 0x7E, 0x80))
            .add_modifier(Modifier::BOLD),
        "function" | "function.method" => Style::new().fg(Color::Rgb(0xA7, 0xC0, 0x80)),
        "function.builtin" => Style::new().fg(Color::Rgb(0x83, 0xC0, 0x92)),
        "function.macro" | "function.special" => Style::new().fg(Color::Rgb(0x7F, 0xBB, 0xB3)),
        "type" | "type.builtin" => Style::new().fg(Color::Rgb(0xDB, 0xBC, 0x7F)),
        "constructor" | "variable.builtin" => Style::new().fg(Color::Rgb(0xD6, 0x99, 0xB6)),
        "constant" | "constant.builtin" | "number" => Style::new().fg(Color::Rgb(0xE6, 0x98, 0x75)),
        "string" => Style::new().fg(Color::Rgb(0x83, 0xC0, 0x92)),
        "escape" | "attribute" | "punctuation.special" => {
            Style::new().fg(Color::Rgb(0xD6, 0x99, 0xB6))
        }
        "property" => Style::new().fg(Color::Rgb(0x7F, 0xBB, 0xB3)),
        "variable.parameter" => Style::new()
            .fg(Color::Rgb(0xDF, 0xB8, 0x99))
            .add_modifier(Modifier::ITALIC),
        "label" => Style::new()
            .fg(Color::Rgb(0xE6, 0x98, 0x75))
            .add_modifier(Modifier::ITALIC),
        "operator" => Style::new().fg(Color::Rgb(0xE6, 0x98, 0x75)),
        "delimiter" | "punctuation.bracket" | "punctuation.delimiter" => {
            Style::new().fg(Color::Rgb(0x9D, 0xA9, 0xA0))
        }
        _ => match name.split('.').next() {
            Some(base) if base != name => style_for_capture(base),
            _ => DEFAULT_SYNTAX_STYLE,
        },
    }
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
