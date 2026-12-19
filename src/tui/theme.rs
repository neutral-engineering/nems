//! The web UI's look in a terminal: one accent, and only `<mark>`s get a
//! background.
//!
//! Everything else keeps the terminal's own colours (`Color::Reset`), so its
//! light or dark theme is the user's light or dark mode; muted text is DIM,
//! which reads in both.

use ratatui::style::{Color, Modifier, Style};

/// `#fcc21b`, the only accent.
const YELLOW: Color = Color::Rgb(252, 194, 27);
/// Text on yellow is always `#111`.
const INK: Color = Color::Rgb(17, 17, 17);
/// The 256-colour cube's nearest: `#ffd700` and `#121212`. The grey ramp,
/// unlike colours 0-15, isn't re-tinted by terminal themes.
const YELLOW_256: Color = Color::Indexed(220);
const INK_256: Color = Color::Indexed(233);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Palette {
    TrueColor,
    Indexed,
    /// `NO_COLOR`: reverse video does the marking.
    Mono,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    pub palette: Palette,
}

impl Theme {
    pub fn from_env() -> Self {
        Self::detect(
            std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()),
            std::env::var("COLORTERM").ok().as_deref(),
        )
    }

    /// <https://no-color.org>: set and non-empty means no colour.
    pub fn detect(no_color: bool, colorterm: Option<&str>) -> Self {
        let palette = if no_color {
            Palette::Mono
        } else {
            match colorterm.map(str::to_ascii_lowercase).as_deref() {
                Some("truecolor" | "24bit") => Palette::TrueColor,
                _ => Palette::Indexed,
            }
        };
        Self { palette }
    }

    /// The `<mark>`: black on yellow.
    pub fn mark(self) -> Style {
        match self.palette {
            Palette::TrueColor => Style::new().fg(INK).bg(YELLOW),
            Palette::Indexed => Style::new().fg(INK_256).bg(YELLOW_256),
            Palette::Mono => Style::new().add_modifier(Modifier::REVERSED),
        }
    }

    /// Yellow ink on the terminal's own background: progress fill, the
    /// "the playing track is in here" marker.
    pub fn accent(self) -> Style {
        match self.palette {
            Palette::TrueColor => Style::new().fg(YELLOW),
            Palette::Indexed => Style::new().fg(YELLOW_256),
            Palette::Mono => Style::new(),
        }
    }

    pub fn muted(self) -> Style {
        Style::new().add_modifier(Modifier::DIM)
    }

    pub fn strong(self) -> Style {
        Style::new().add_modifier(Modifier::BOLD)
    }

    /// DESIGN's `#a00`; plain red follows the terminal's palette.
    pub fn error(self) -> Style {
        match self.palette {
            Palette::TrueColor | Palette::Indexed => Style::new().fg(Color::Red),
            Palette::Mono => Style::new().add_modifier(Modifier::BOLD),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_palette() {
        assert_eq!(
            Theme::detect(false, Some("truecolor")).palette,
            Palette::TrueColor
        );
        assert_eq!(
            Theme::detect(false, Some("24bit")).palette,
            Palette::TrueColor
        );
        assert_eq!(Theme::detect(false, None).palette, Palette::Indexed);
        assert_eq!(
            Theme::detect(true, Some("truecolor")).palette,
            Palette::Mono
        );
        assert_eq!(
            Theme::detect(true, None).mark(),
            Style::new().add_modifier(Modifier::REVERSED)
        );
    }
}
