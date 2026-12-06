//! The Monokai palette, in 24-bit colour, and the roles it plays in the UI.
//!
//! Surfaces are anchored to the two dark backgrounds; the bright colours are
//! kept for text, borders and small badges, never for large fills.

use ratatui::style::{Color, Modifier, Style};

/// The main canvas behind the panes.
pub const CANVAS: Color = Color::Rgb(0x27, 0x28, 0x22);
/// Status bars, modals and the header.
pub const ELEVATED: Color = Color::Rgb(0x1E, 0x1F, 0x1C);
/// The selected list item or active row.
pub const SELECTION: Color = Color::Rgb(0x3E, 0x3D, 0x32);
/// Primary text.
pub const TEXT: Color = Color::Rgb(0xF8, 0xF8, 0xF2);
/// Muted text, timestamps and help hints.
pub const MUTED: Color = Color::Rgb(0x75, 0x71, 0x5E);
/// Borders of panes without focus.
pub const BORDER: Color = Color::Rgb(0x49, 0x48, 0x3E);
/// Borders of the focused pane, and section headers.
pub const CYAN: Color = Color::Rgb(0x66, 0xD9, 0xEF);
/// Active tabs and success states; also added lines. A softer sage than
/// classic Monokai's lime (`#A6E22E`), taken from Monokai Pro.
pub const GREEN: Color = Color::Rgb(0xA9, 0xDC, 0x76);
/// Keybinding keys.
pub const ORANGE: Color = Color::Rgb(0xFD, 0x97, 0x1F);
/// Search matches and warnings.
pub const YELLOW: Color = Color::Rgb(0xE6, 0xDB, 0x74);
/// Errors and destructive actions; also removed lines.
pub const PINK: Color = Color::Rgb(0xF9, 0x26, 0x72);
/// Numbers: metrics, counts and line numbers.
pub const PURPLE: Color = Color::Rgb(0xAE, 0x81, 0xFF);

pub const ADDED: Color = GREEN;
pub const REMOVED: Color = PINK;

pub fn text() -> Style {
    Style::new().fg(TEXT)
}

pub fn muted() -> Style {
    Style::new().fg(MUTED)
}

pub fn number() -> Style {
    Style::new().fg(PURPLE)
}

pub fn section() -> Style {
    Style::new().fg(CYAN).add_modifier(Modifier::BOLD)
}

pub fn key() -> Style {
    Style::new().fg(ORANGE).add_modifier(Modifier::BOLD)
}

pub fn warning() -> Style {
    Style::new().fg(YELLOW)
}

pub fn error() -> Style {
    Style::new().fg(PINK)
}

pub fn success() -> Style {
    Style::new().fg(GREEN)
}

/// Selected rows: a warm lift of the background, with bright text.
pub fn selected() -> Style {
    Style::new().bg(SELECTION).fg(TEXT)
}

/// An inline search match, inverted onto the warning colour.
pub fn search_match() -> Style {
    Style::new()
        .fg(CANVAS)
        .bg(YELLOW)
        .add_modifier(Modifier::BOLD)
}

/// A small pill, such as the app name or the focused pane's label.
pub fn badge(color: Color) -> Style {
    Style::new()
        .fg(CANVAS)
        .bg(color)
        .add_modifier(Modifier::BOLD)
}
