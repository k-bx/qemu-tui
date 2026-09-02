use std::fs;
use std::path::Path;

use ratatui::style::Color;
use serde::Deserialize;

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub background: Color,
    pub foreground: Color,
    pub accent: Color,
    pub selection: Color,
    pub muted: Color,
    pub green: Color,
    pub yellow: Color,
    pub red: Color,
    pub cyan: Color,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            background: Color::Rgb(26, 27, 38),
            foreground: Color::Rgb(169, 177, 214),
            accent: Color::Rgb(122, 162, 247),
            selection: Color::Rgb(41, 46, 66),
            muted: Color::Rgb(65, 72, 104),
            green: Color::Rgb(158, 206, 106),
            yellow: Color::Rgb(224, 175, 104),
            red: Color::Rgb(247, 118, 142),
            cyan: Color::Rgb(68, 157, 171),
        }
    }
}

#[derive(Debug, Deserialize)]
struct OmarchyColors {
    background: Option<String>,
    foreground: Option<String>,
    accent: Option<String>,
    selection: Option<String>,
    muted: Option<String>,
    green: Option<String>,
    yellow: Option<String>,
    red: Option<String>,
    cyan: Option<String>,
}

impl Theme {
    pub fn load() -> Self {
        let Some(home) = std::env::var_os("HOME") else {
            return Self::default();
        };
        Self::load_from(Path::new(&home).join(".local/state/omarchy/current/theme/colors.toml"))
    }

    pub fn load_from(path: impl AsRef<Path>) -> Self {
        let fallback = Self::default();
        let Ok(contents) = fs::read_to_string(path) else {
            return fallback;
        };
        let Ok(colors) = toml::from_str::<OmarchyColors>(&contents) else {
            return fallback;
        };
        Self {
            background: parse_color(colors.background.as_deref()).unwrap_or(fallback.background),
            foreground: parse_color(colors.foreground.as_deref()).unwrap_or(fallback.foreground),
            accent: parse_color(colors.accent.as_deref()).unwrap_or(fallback.accent),
            selection: parse_color(colors.selection.as_deref()).unwrap_or(fallback.selection),
            muted: parse_color(colors.muted.as_deref()).unwrap_or(fallback.muted),
            green: parse_color(colors.green.as_deref()).unwrap_or(fallback.green),
            yellow: parse_color(colors.yellow.as_deref()).unwrap_or(fallback.yellow),
            red: parse_color(colors.red.as_deref()).unwrap_or(fallback.red),
            cyan: parse_color(colors.cyan.as_deref()).unwrap_or(fallback.cyan),
        }
    }
}

fn parse_color(value: Option<&str>) -> Option<Color> {
    let value = value?.strip_prefix('#')?;
    if value.len() != 6 {
        return None;
    }
    Some(Color::Rgb(
        u8::from_str_radix(&value[0..2], 16).ok()?,
        u8::from_str_radix(&value[2..4], 16).ok()?,
        u8::from_str_radix(&value[4..6], 16).ok()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_omarchy_palette() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        fs::write(
            temp.path(),
            r##"background = "#010203"
accent = "#123456""##,
        )
        .unwrap();
        let theme = Theme::load_from(temp.path());
        assert_eq!(theme.background, Color::Rgb(1, 2, 3));
        assert_eq!(theme.accent, Color::Rgb(18, 52, 86));
    }
}
