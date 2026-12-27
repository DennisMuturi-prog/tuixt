//! Cohesive colour palette and styling helpers shared by every screen.
//!
//! The palette is a deep midnight blue theme with soft, high-contrast syntax
//! accents. Keeping it in one place makes the editor, launcher, sidebar and
//! floating surfaces feel like one polished product.

use ratatui::style::{Color, Modifier, Style};

// Base surfaces
pub const BG_DEEP: Color = Color::Rgb(11, 13, 21);
pub const BG: Color = Color::Rgb(15, 17, 26);
pub const BG_HEADER: Color = Color::Rgb(21, 24, 38);
pub const BG_BREADCRUMB: Color = Color::Rgb(17, 20, 32);
pub const BG_GUTTER: Color = Color::Rgb(13, 15, 23);
pub const BG_ACTIVE_LINE: Color = Color::Rgb(25, 30, 48);
pub const BG_ACTIVE_GUTTER: Color = Color::Rgb(21, 26, 42);
pub const SURFACE: Color = Color::Rgb(22, 26, 40);
pub const SURFACE_HI: Color = Color::Rgb(30, 35, 55);
pub const OVERLAY: Color = Color::Rgb(23, 27, 43);
pub const SHADOW: Color = Color::Rgb(7, 9, 15);

// Lines and borders
pub const BORDER: Color = Color::Rgb(43, 50, 74);
pub const BORDER_SOFT: Color = Color::Rgb(31, 37, 56);
pub const BORDER_FOCUS: Color = Color::Rgb(98, 134, 214);

// Text
pub const TEXT: Color = Color::Rgb(192, 202, 245);
pub const TEXT_BRIGHT: Color = Color::Rgb(232, 238, 255);
pub const TEXT_MUTED: Color = Color::Rgb(132, 142, 176);
pub const TEXT_DIM: Color = Color::Rgb(83, 92, 126);

// Accents
pub const ACCENT: Color = Color::Rgb(122, 162, 247);
pub const ACCENT_BRIGHT: Color = Color::Rgb(168, 194, 255);
pub const CYAN: Color = Color::Rgb(125, 207, 255);
pub const TEAL: Color = Color::Rgb(115, 218, 202);
pub const GREEN: Color = Color::Rgb(158, 206, 106);
pub const YELLOW: Color = Color::Rgb(224, 175, 104);
pub const ORANGE: Color = Color::Rgb(255, 158, 100);
pub const RED: Color = Color::Rgb(247, 118, 142);
pub const PURPLE: Color = Color::Rgb(187, 154, 247);
pub const PINK: Color = Color::Rgb(243, 139, 168);

// Selection / highlights
pub const SELECTION_BG: Color = Color::Rgb(42, 61, 102);
pub const SELECTION_BG_SOFT: Color = Color::Rgb(32, 45, 78);
pub const VISUAL_SELECTION_BG: Color = Color::Rgb(46, 76, 132);
pub const TAB_ACTIVE_BG: Color = Color::Rgb(35, 48, 82);
pub const BADGE_BG: Color = Color::Rgb(35, 44, 72);

// Documentation surfaces
pub const DOC_TEXT: Color = Color::Rgb(208, 216, 244);
pub const DOC_CODE: Color = Color::Rgb(158, 207, 255);
pub const DOC_INLINE_CODE_BG: Color = Color::Rgb(34, 43, 68);

/// Default foreground style for uncaptured syntax tokens.
pub const DEFAULT_SYNTAX_STYLE: Style = Style::new().fg(Color::Rgb(0xCD, 0xD6, 0xF4));

#[must_use]
pub fn overlay_style() -> Style {
    Style::default().bg(OVERLAY).fg(TEXT)
}

/// Maps a tree-sitter highlight capture name to a terminal [`Style`].
#[must_use]
pub fn style_for_capture(name: &str) -> Style {
    match name {
        "comment" => Style::new()
            .fg(Color::Rgb(0x6C, 0x70, 0x86))
            .add_modifier(Modifier::ITALIC),
        "comment.documentation" => Style::new()
            .fg(Color::Rgb(0xA6, 0xAD, 0xC8))
            .add_modifier(Modifier::ITALIC),
        "keyword" => Style::new()
            .fg(Color::Rgb(0xCB, 0xA6, 0xF7))
            .add_modifier(Modifier::BOLD),
        "function" | "function.method" => Style::new().fg(Color::Rgb(0x89, 0xB4, 0xFA)),
        "function.builtin" => Style::new().fg(Color::Rgb(0x74, 0xC7, 0xEC)),
        "function.macro" | "function.special" => Style::new().fg(Color::Rgb(0x94, 0xE2, 0xD5)),
        "type" | "type.builtin" => Style::new().fg(Color::Rgb(0xF9, 0xE2, 0xAF)),
        "constructor" | "variable.builtin" => Style::new().fg(Color::Rgb(0xF3, 0x8B, 0xA8)),
        "constant" | "constant.builtin" | "number" => Style::new().fg(Color::Rgb(0xFA, 0xB3, 0x87)),
        "string" => Style::new().fg(Color::Rgb(0xA6, 0xE3, 0xA1)),
        "escape" | "attribute" | "punctuation.special" => {
            Style::new().fg(Color::Rgb(0xF5, 0xC2, 0xE7))
        }
        "property" => Style::new().fg(Color::Rgb(0xB4, 0xBE, 0xFE)),
        "variable.parameter" => Style::new()
            .fg(Color::Rgb(0xEB, 0xA0, 0xAC))
            .add_modifier(Modifier::ITALIC),
        "label" => Style::new()
            .fg(Color::Rgb(0xF2, 0xCD, 0xCD))
            .add_modifier(Modifier::ITALIC),
        "operator" => Style::new().fg(Color::Rgb(0x89, 0xDC, 0xEB)),
        "delimiter" | "punctuation.bracket" | "punctuation.delimiter" => {
            Style::new().fg(Color::Rgb(0x93, 0x99, 0xB2))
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
pub fn key_style(accent: Color) -> Style {
    Style::default()
        .fg(accent)
        .bg(BADGE_BG)
        .add_modifier(Modifier::BOLD)
}
