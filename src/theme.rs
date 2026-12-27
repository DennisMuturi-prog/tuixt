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

#[must_use]
pub fn base_bg() -> Style {
    Style::default().bg(BG)
}

#[must_use]
pub fn surface_style() -> Style {
    Style::default().bg(SURFACE).fg(TEXT)
}

#[must_use]
pub fn overlay_style() -> Style {
    Style::default().bg(OVERLAY).fg(TEXT)
}

#[must_use]
pub fn muted_style() -> Style {
    Style::default().fg(TEXT_MUTED)
}

#[must_use]
pub fn accent_style() -> Style {
    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
}

/// A small "keycap" style used in hints and confirmation dialogs.
#[must_use]
pub fn key_style(accent: Color) -> Style {
    Style::default()
        .fg(accent)
        .bg(BADGE_BG)
        .add_modifier(Modifier::BOLD)
}
