//! The theme of the Workspace desktop, `~/.config/theshell/theme.css`.
//!
//! Workspace gives GTK and Qt apps a palette made from that file (`appPalette` in its
//! `app-styles.js`). This makes the same one, so Cockpit looks like the apps next to it.
use crate::ui::Theme;
use crate::ui::theme::{mix, parse_hex};
use egui::Color32;
use std::path::{Path, PathBuf};

/// What Cockpit takes from a theme file. Colors are for light and for dark mode.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShellTheme {
    background: [Option<Color32>; 2],
    text: [Option<Color32>; 2],
    accent: [Option<Color32>; 2],
    /// Corners of buttons, for the themes that Workspace itself gives one.
    radius: Option<u8>,
    menu_radius: Option<u8>,
    /// Workspace's default theme, whose windows are lit. See [`crate::ui::glass`].
    glass: bool,
}

pub fn path(config_home: &Path) -> PathBuf {
    std::env::var_os("THESHELL_THEME")
        .filter(|path| !path.is_empty())
        .map_or_else(|| config_home.join("theshell/theme.css"), PathBuf::from)
}

impl ShellTheme {
    pub fn parse(css: &str) -> Self {
        // Themes start with a comment that starts with their name. Workspace was called
        // Bouncepad until December 2026.
        let name = css.trim_start().strip_prefix("/*").unwrap_or_default();
        let mut words = name.trim_start().split(|c: char| !c.is_alphanumeric());
        let (radius, glass) = match words.next() {
            Some("Garden") => (Some(18), false),
            Some("Workspace" | "Bouncepad") => (Some(9), true),
            _ => (None, false),
        };
        let css = without_comments(css);
        let pair = |token| [false, true].map(|dark| color(&css, token, dark));
        let (panel, surface) = (pair("panel-tint"), pair("surface-tint"));
        Self {
            background: [panel[0].or(surface[0]), panel[1].or(surface[1])],
            text: pair("panel-fg"),
            accent: pair("accent"),
            radius,
            menu_radius: menu_radius(&css),
            glass,
        }
    }

    pub fn theme(&self, dark: bool, accent: Color32) -> Theme {
        let rgb = Color32::from_rgb;
        let mode = usize::from(dark);
        // A dark theme such as Nord only gives its accent to apps in light mode.
        let fits = |color: &Color32| (luminance(*color) < 0.18) == dark;
        let plain = if dark {
            rgb(0x22, 0x22, 0x26)
        } else {
            rgb(0xfa, 0xfa, 0xfb)
        };
        let window = self.background[mode].filter(fits).unwrap_or(plain);
        let text = self.text[mode]
            .filter(|text| contrast(*text, window) >= 7.0)
            .unwrap_or(if dark {
                Color32::WHITE
            } else {
                rgb(0x20, 0x20, 0x24)
            });
        let mut accent = self.accent[mode].unwrap_or(accent);
        if contrast(accent, window) < 2.0 {
            accent = readable(accent, window, text);
        }
        let mut theme = Theme::system(dark, accent);
        (theme.bg, theme.surface, theme.popup) = if dark {
            (
                mix(window, Color32::BLACK, 0.18),
                mix(window, text, 0.05),
                mix(window, text, 0.1),
            )
        } else {
            (
                mix(window, Color32::WHITE, 0.7),
                mix(window, text, 0.055),
                mix(window, Color32::WHITE, 0.85),
            )
        };
        // Someone who recolored the default theme gets their color, without the light.
        let default = if dark {
            rgb(0x13, 0x15, 0x1b)
        } else {
            rgb(0xfa, 0xfa, 0xfa)
        };
        if self.glass && window == default {
            theme.take_layers();
        }
        // Like the labels on Workspace's own buttons, which are stricter on glass.
        let least = if theme.glass { 4.5 } else { 3.0 };
        if contrast(Color32::WHITE, accent) < least {
            theme.on_accent = Color32::BLACK;
        }
        theme.text = text;
        theme.selection_text = text;
        theme.text_dim = readable(mix(text, window, 0.45), window, text);
        theme.separator = mix(theme.bg, text, if theme.glass { 0.09 } else { 0.12 });
        let usual = f32::from(theme.corner_radius);
        if let Some(menu) = self.menu_radius {
            (theme.menu_radius, theme.dialog_radius) = (menu, menu);
            theme.corner_radius = theme.corner_radius.min(menu);
        }
        if let Some(radius) = self.radius {
            theme.corner_radius = radius;
        }
        theme.rounding = f32::from(theme.corner_radius) / usual;
        theme
    }
}

fn without_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut parts = css.split("/*");
    out.push_str(parts.next().unwrap_or_default());
    for part in parts {
        out.push_str(part.split_once("*/").map_or("", |(_, rest)| rest));
    }
    out
}

/// The value of `--theshell-<token>`, or of `theshell_<token>` in older themes. Like
/// Workspace for other apps, this takes the first `#rrggbb` or `light-dark(#rrggbb, #rrggbb)`.
fn color(css: &str, token: &str, dark: bool) -> Option<Color32> {
    let old_token = token.replace('-', "_");
    css.split("theshell").skip(1).find_map(|rest| {
        let value = match rest.strip_prefix('-') {
            Some(rest) => rest.strip_prefix(token)?.trim_start().strip_prefix(':')?,
            None => rest
                .strip_prefix('_')?
                .strip_prefix(&*old_token)?
                .strip_prefix(char::is_whitespace)?,
        };
        let value = value.split([';', '}']).next()?.trim();
        let value = match value.strip_prefix("light-dark(") {
            Some(pair) => pair
                .strip_suffix(')')?
                .split(',')
                .nth(usize::from(dark))?
                .trim(),
            None => value,
        };
        (value.len() == 7 && value.starts_with('#')).then(|| parse_hex(value))?
    })
}

fn menu_radius(css: &str) -> Option<u8> {
    let rules = css.split('}').filter_map(|rule| rule.rsplit_once('{'));
    rules
        .filter(|(selectors, _)| {
            // Statements such as `@define-color` can stand before the rule, or it is in a block.
            let selectors = selectors.rsplit([';', '{']).next().unwrap_or_default();
            selectors.split(',').any(|s| s.trim() == ".theshell-menu")
        })
        .filter_map(|(_, body)| {
            let mut declarations = body.rsplit(';').filter_map(|line| line.split_once(':'));
            let (_, value) = declarations.find(|(name, _)| name.trim() == "border-radius")?;
            let digits = value.trim().split(|c: char| !c.is_ascii_digit()).next()?;
            digits.parse::<u8>().ok()
        })
        .next_back()
}

fn luminance(color: Color32) -> f32 {
    let [r, g, b] = [color.r(), color.g(), color.b()].map(egui::ecolor::linear_f32_from_gamma_u8);
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// WCAG contrast, 1 to 21.
pub fn contrast(a: Color32, b: Color32) -> f32 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// `color` moved toward `text` until it can be read on `background`.
fn readable(color: Color32, background: Color32, text: Color32) -> Color32 {
    (0..10)
        .map(|step| mix(color, text, step as f32 / 10.0))
        .find(|color| contrast(*color, background) >= 4.5)
        .unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLUE: Color32 = Color32::from_rgb(0x35, 0x84, 0xe4);

    fn hex(color: Color32) -> String {
        format!("#{:02x}{:02x}{:02x}", color.r(), color.g(), color.b())
    }

    /// Expected colors are from Workspace's own `appPalette`.
    #[test]
    fn colors_are_those_of_other_apps() {
        let nord = ShellTheme::parse(
            "/* Nord: arctic blues */
            :root { --theshell-surface-tint: #2e3440; }
            :root { --theshell-panel-tint: #2e3440; }
            .theshell-menu, .toast { border-radius: 14px; }",
        );
        let dark = nord.theme(true, BLUE);
        assert_eq!(hex(dark.bg), "#262b34");
        assert_eq!(hex(dark.popup), "#434853");
        assert_eq!(hex(dark.text_dim), "#a1a4a9");
        assert_eq!((dark.corner_radius, dark.menu_radius), (6, 14));
        assert_eq!(dark.dialog_radius, 14);
        assert_eq!(dark.round(8.0), 8.0);
        // Too dark for light mode, which keeps a light background.
        let light = nord.theme(false, BLUE);
        assert_eq!(hex(light.bg), "#fefefe");
        assert_eq!(light.accent, BLUE);
        assert!(!dark.glass && !light.glass);
    }

    #[test]
    fn new_and_old_files_and_pairs_are_read() {
        let garden = ShellTheme::parse(
            "/* Garden. Flat. */
            :root {
              --theshell-panel-tint: light-dark(#ffffff, #303030);
              --theshell-panel-fg: light-dark(#191919, #FFFFFF);
              --theshell-accent-fg: #123456;
            }
            .qs-pill { border-radius: 99px; }
            @media all { .magic .sheet, .theshell-menu { --x-border-radius: 3px; border-radius : 20px; } }",
        );
        let light = garden.theme(false, BLUE);
        assert_eq!(hex(light.text), "#191919");
        assert_eq!(light.accent, BLUE);
        assert_eq!((light.corner_radius, light.menu_radius), (18, 20));
        assert_eq!(light.dialog_radius, 20);
        assert_eq!(light.round(8.0), 24.0);

        let old = ShellTheme::parse(
            "@define-color theshell_accent_fg #000000;
            /* @define-color theshell_accent #111111; */
            @define-color theshell_accent #ff8800;
            :root { --theshell-accent: #222222; }
            .link { color: @theshell_accent ; }
            @define-color theshell_surface_tint #101114;
            .theshell-menu { border-radius: 0; }",
        );
        let dark = old.theme(true, BLUE);
        assert_eq!(hex(dark.accent), "#ff8800");
        assert_eq!(hex(dark.bg), "#0d0e10");
        assert_eq!((dark.corner_radius, dark.menu_radius), (0, 0));
        assert_eq!(dark.dialog_radius, 0);
        assert_eq!(dark.round(8.0), 0.0);
    }

    #[test]
    fn only_the_unchanged_default_theme_is_lit() {
        let css = "/* Workspace. Panes of glass */
            :root { --theshell-panel-tint: light-dark(#fafafa, #13151b); }";
        let default = ShellTheme::parse(css);
        for dark in [false, true] {
            let theme = default.theme(dark, BLUE);
            assert!(theme.glass);
            assert_eq!(theme.corner_radius, 9);
        }
        let green = ShellTheme::parse(&css.replace("#13151b", "#102010"));
        assert!(green.theme(false, BLUE).glass);
        assert!(!green.theme(true, BLUE).glass);
    }

    #[test]
    fn labels_on_the_accent_can_be_read() {
        let on = |css: &str, accent: &str| {
            let accent = parse_hex(accent).unwrap();
            let theme = ShellTheme::parse(css).theme(true, accent);
            assert_eq!(theme.accent, accent);
            theme.on_accent
        };
        let glass = "/* Workspace */ :root { --theshell-panel-tint: #13151b; }";
        let nord = "/* Nord */ :root { --theshell-panel-tint: #2e3440; }";
        for (css, accent, label) in [
            (nord, "#88c0d0", Color32::BLACK),
            (nord, "#ffff00", Color32::BLACK),
            (nord, "#3584e4", Color32::WHITE),
            (glass, "#3584e4", Color32::BLACK),
            (glass, "#1c71d8", Color32::WHITE),
        ] {
            assert_eq!(on(css, accent), label, "{accent}");
        }
    }

    #[test]
    fn a_missing_or_broken_file_gives_plain_colors() {
        for css in ["", "/*", "}}{", ":root { --theshell-panel-tint", "é*/ü{"] {
            let theme = ShellTheme::parse(css).theme(true, Color32::BLACK);
            assert_eq!(hex(theme.surface), "#2d2d31");
            assert!(contrast(theme.accent, theme.bg) >= 4.5);
        }
    }
}
