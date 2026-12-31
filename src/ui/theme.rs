//! Semantic color tokens (design doc 6.10): themes change tokens, not component logic.
//!
//! Built-in schemes live here; user schemes are JSON files in
//! `$XDG_CONFIG_HOME/filespace/themes/*.json` (see [`ThemeFile`]). `apply` resolves the scheme
//! for the configured light/dark choice and pushes visuals, text sizes, density spacing,
//! rounding, animation and tooltip settings into both of egui's per-theme styles.

use crate::config::{Config, ThemeChoice};
use crate::desktop::DesktopSettings;
use crate::shell_theme::Parts;
use egui::{Color32, CornerRadius, FontId, Margin, Shadow, Stroke, TextStyle, vec2};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq)]
pub struct Theme {
    pub name: String,
    pub dark: bool,
    /// Window / panel background.
    pub bg: Color32,
    /// Slightly raised surfaces: tab strip, header, footer, sidebar.
    pub surface: Color32,
    /// Popups / menus.
    pub popup: Color32,
    pub text: Color32,
    pub text_dim: Color32,
    pub accent: Color32,
    /// Text on the accent color.
    pub on_accent: Color32,
    /// Selected row/item background.
    pub selection: Color32,
    pub selection_text: Color32,
    /// Cursor (focused item) outline.
    pub cursor: Color32,
    pub hover: Color32,
    pub alt_row: Color32,
    pub separator: Color32,
    pub folder: Color32,
    pub error: Color32,
    pub warning: Color32,
    pub success: Color32,
    /// Storage usage bar fill (and >90% warning uses `warning`).
    pub usage: Color32,
    pub corner_radius: u8,
    /// Of menus and windows inside the app.
    pub menu_radius: u8,
    /// Of dialogs, Options and the command palette. Workspace themes give them the menus' size.
    pub dialog_radius: u8,
    /// How round everything else is, next to its usual shape. 0 is square. See [`Self::round`].
    pub rounding: f32,
    /// What the theme of the Workspace desktop makes of each part. See [`crate::ui::glass`].
    pub parts: Option<Arc<Parts>>,
    /// Row height for Details/List/Tree in points.
    pub row_height: f32,
    /// Window controls from the desktop's button layout (e.g. GNOME "appmenu:close" →
    /// left [], right ["close"]); values: "minimize", "maximize", "close".
    pub window_buttons_left: Vec<String>,
    pub window_buttons_right: Vec<String>,
}

impl Theme {
    /// The corner radius of something that usually has `radius`.
    pub fn round(&self, radius: f32) -> f32 {
        radius * self.rounding
    }

    /// Of labels and marks on the accent color that have had the color of chosen rows. Color
    /// schemes from a file name one for those, but none for this.
    pub fn accent_label(&self) -> Color32 {
        match self.parts {
            Some(_) => self.on_accent,
            None => self.selection_text,
        }
    }

    /// The same on the cursor's color. Where the accent can't be seen, that is the color of text.
    pub fn cursor_label(&self) -> Color32 {
        if self.parts.is_some() && self.cursor != self.accent {
            self.bg
        } else {
            self.accent_label()
        }
    }

    /// The border of menus and dialogs.
    pub fn rim(&self) -> Stroke {
        match &self.parts {
            Some(parts) => parts.menu.border,
            None => Stroke::new(1.0, self.separator),
        }
    }

    /// The chosen row of a sidebar.
    pub fn chosen_row(&self) -> Color32 {
        let parts = self.parts.as_ref();
        parts.map_or(self.selection, |parts| parts.sidebar_row_chosen)
    }

    /// Behind the chosen files of a panel without the keyboard.
    pub fn weaker_selection(&self) -> Color32 {
        self.selection.gamma_multiply(0.7)
    }

    /// Behind text that is chosen, and in the part of a slider before its thumb.
    pub fn chosen_text(&self) -> Color32 {
        let parts = self.parts.as_ref();
        parts.map_or(self.selection, |parts| parts.chosen_text)
    }

    pub fn filespace_dark() -> Theme {
        Theme {
            name: "Filespace Dark".into(),
            dark: true,
            bg: Color32::from_rgb(0x16, 0x19, 0x1d),
            surface: Color32::from_rgb(0x1d, 0x21, 0x26),
            popup: Color32::from_rgb(0x23, 0x28, 0x2e),
            text: Color32::from_rgb(0xd7, 0xdc, 0xe2),
            text_dim: Color32::from_rgb(0x84, 0x8d, 0x97),
            accent: Color32::from_rgb(0x1a, 0x9c, 0xc4),
            on_accent: Color32::WHITE,
            selection: Color32::from_rgb(0x12, 0x7d, 0x9e),
            selection_text: Color32::WHITE,
            cursor: Color32::from_rgb(0x5c, 0xc8, 0xe8),
            hover: Color32::from_rgba_unmultiplied(255, 255, 255, 14),
            alt_row: Color32::from_rgba_unmultiplied(255, 255, 255, 6),
            separator: Color32::from_rgb(0x2b, 0x31, 0x38),
            folder: Color32::from_rgb(0xf2, 0xc0, 0x4b),
            error: Color32::from_rgb(0xe5, 0x5b, 0x5b),
            warning: Color32::from_rgb(0xe8, 0xa3, 0x3d),
            success: Color32::from_rgb(0x5f, 0xbf, 0x77),
            usage: Color32::from_rgb(0x1a, 0x9c, 0xc4),
            corner_radius: 4,
            menu_radius: 12,
            dialog_radius: 8,
            rounding: 1.0,
            parts: None,
            row_height: 22.0,
            window_buttons_left: vec![],
            window_buttons_right: vec!["minimize".into(), "maximize".into(), "close".into()],
        }
    }

    pub fn filespace_light() -> Theme {
        Theme {
            name: "Filespace Light".into(),
            dark: false,
            bg: Color32::from_rgb(0xfa, 0xfb, 0xfc),
            surface: Color32::from_rgb(0xef, 0xf1, 0xf4),
            popup: Color32::WHITE,
            text: Color32::from_rgb(0x1f, 0x24, 0x29),
            text_dim: Color32::from_rgb(0x6a, 0x73, 0x7d),
            accent: Color32::from_rgb(0x0f, 0x7f, 0xa8),
            on_accent: Color32::WHITE,
            selection: Color32::from_rgb(0x1a, 0x9c, 0xc4),
            selection_text: Color32::WHITE,
            cursor: Color32::from_rgb(0x0f, 0x7f, 0xa8),
            hover: Color32::from_rgba_unmultiplied(0, 0, 0, 12),
            alt_row: Color32::from_rgba_unmultiplied(0, 0, 0, 7),
            separator: Color32::from_rgb(0xd9, 0xdd, 0xe2),
            folder: Color32::from_rgb(0xe0, 0xa8, 0x2e),
            error: Color32::from_rgb(0xc9, 0x3c, 0x3c),
            warning: Color32::from_rgb(0xc7, 0x7c, 0x12),
            success: Color32::from_rgb(0x2f, 0x9e, 0x4f),
            usage: Color32::from_rgb(0x0f, 0x7f, 0xa8),
            corner_radius: 4,
            menu_radius: 12,
            dialog_radius: 8,
            rounding: 1.0,
            parts: None,
            row_height: 22.0,
            window_buttons_left: vec![],
            window_buttons_right: vec!["minimize".into(), "maximize".into(), "close".into()],
        }
    }

    /// Deep blue dark scheme with a periwinkle accent.
    pub fn midnight() -> Theme {
        Theme {
            name: "Midnight".into(),
            dark: true,
            bg: Color32::from_rgb(0x0f, 0x13, 0x1e),
            surface: Color32::from_rgb(0x15, 0x1b, 0x2a),
            popup: Color32::from_rgb(0x1b, 0x22, 0x35),
            text: Color32::from_rgb(0xd6, 0xdc, 0xea),
            text_dim: Color32::from_rgb(0x7c, 0x87, 0x9f),
            accent: Color32::from_rgb(0x6c, 0x8e, 0xf5),
            on_accent: Color32::WHITE,
            selection: Color32::from_rgb(0x34, 0x55, 0xb0),
            selection_text: Color32::WHITE,
            cursor: Color32::from_rgb(0x9d, 0xb5, 0xff),
            hover: Color32::from_rgba_unmultiplied(160, 180, 255, 16),
            alt_row: Color32::from_rgba_unmultiplied(160, 180, 255, 7),
            separator: Color32::from_rgb(0x23, 0x2b, 0x40),
            folder: Color32::from_rgb(0xee, 0xc0, 0x5c),
            error: Color32::from_rgb(0xec, 0x6a, 0x74),
            warning: Color32::from_rgb(0xe9, 0xb0, 0x4f),
            success: Color32::from_rgb(0x67, 0xc5, 0x8f),
            usage: Color32::from_rgb(0x6c, 0x8e, 0xf5),
            corner_radius: 4,
            menu_radius: 12,
            dialog_radius: 8,
            rounding: 1.0,
            parts: None,
            row_height: 22.0,
            window_buttons_left: vec![],
            window_buttons_right: vec!["minimize".into(), "maximize".into(), "close".into()],
        }
    }

    /// Neutral charcoal dark scheme, no color cast; muted steel accent.
    pub fn graphite() -> Theme {
        Theme {
            name: "Graphite".into(),
            dark: true,
            bg: Color32::from_rgb(0x19, 0x19, 0x1a),
            surface: Color32::from_rgb(0x21, 0x21, 0x23),
            popup: Color32::from_rgb(0x2a, 0x2a, 0x2d),
            text: Color32::from_rgb(0xdd, 0xdd, 0xdf),
            text_dim: Color32::from_rgb(0x8b, 0x8b, 0x90),
            accent: Color32::from_rgb(0x8f, 0xa8, 0xc8),
            on_accent: Color32::WHITE,
            selection: Color32::from_rgb(0x4a, 0x5a, 0x70),
            selection_text: Color32::WHITE,
            cursor: Color32::from_rgb(0xb4, 0xc8, 0xe2),
            hover: Color32::from_rgba_unmultiplied(255, 255, 255, 13),
            alt_row: Color32::from_rgba_unmultiplied(255, 255, 255, 5),
            separator: Color32::from_rgb(0x30, 0x30, 0x33),
            folder: Color32::from_rgb(0xd8, 0xb4, 0x62),
            error: Color32::from_rgb(0xe0, 0x6c, 0x6c),
            warning: Color32::from_rgb(0xdc, 0xa5, 0x4b),
            success: Color32::from_rgb(0x7c, 0xb8, 0x82),
            usage: Color32::from_rgb(0x8f, 0xa8, 0xc8),
            corner_radius: 4,
            menu_radius: 12,
            dialog_radius: 8,
            rounding: 1.0,
            parts: None,
            row_height: 22.0,
            window_buttons_left: vec![],
            window_buttons_right: vec!["minimize".into(), "maximize".into(), "close".into()],
        }
    }

    /// Warm paper light scheme with a terracotta accent.
    pub fn paper() -> Theme {
        Theme {
            name: "Paper".into(),
            dark: false,
            bg: Color32::from_rgb(0xf8, 0xf5, 0xef),
            surface: Color32::from_rgb(0xee, 0xe9, 0xdf),
            popup: Color32::from_rgb(0xfd, 0xfb, 0xf7),
            text: Color32::from_rgb(0x2c, 0x27, 0x22),
            text_dim: Color32::from_rgb(0x7a, 0x70, 0x65),
            accent: Color32::from_rgb(0xb4, 0x55, 0x2c),
            on_accent: Color32::WHITE,
            selection: Color32::from_rgb(0xc4, 0x67, 0x3c),
            selection_text: Color32::WHITE,
            cursor: Color32::from_rgb(0x95, 0x42, 0x1f),
            hover: Color32::from_rgba_unmultiplied(80, 50, 20, 14),
            alt_row: Color32::from_rgba_unmultiplied(80, 50, 20, 8),
            separator: Color32::from_rgb(0xdc, 0xd4, 0xc6),
            folder: Color32::from_rgb(0xd3, 0x9b, 0x2f),
            error: Color32::from_rgb(0xbf, 0x3b, 0x33),
            warning: Color32::from_rgb(0xb8, 0x74, 0x10),
            success: Color32::from_rgb(0x3d, 0x8a, 0x4a),
            usage: Color32::from_rgb(0xb4, 0x55, 0x2c),
            corner_radius: 4,
            menu_radius: 12,
            dialog_radius: 8,
            rounding: 1.0,
            parts: None,
            row_height: 22.0,
            window_buttons_left: vec![],
            window_buttons_right: vec!["minimize".into(), "maximize".into(), "close".into()],
        }
    }

    /// "System": libadwaita's palette (GNOME 47+ / libadwaita 1.6) with the desktop accent.
    /// Selection is the accent at ~30% over the background with the text unchanged, as in
    /// GTK 4 list views; the focus cursor and accent controls use the accent itself.
    pub fn system(dark: bool, accent: Color32) -> Theme {
        let a = |c: Color32, alpha: f32| {
            Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), (alpha * 255.0).round() as u8)
        };
        let rgb = Color32::from_rgb;
        if dark {
            let bg = rgb(0x1d, 0x1d, 0x20); // view
            let text = Color32::WHITE;
            Theme {
                name: SYSTEM_SCHEME.into(),
                dark: true,
                bg,
                surface: rgb(0x2e, 0x2e, 0x32), // sidebar / headerbar
                popup: rgb(0x36, 0x36, 0x3a),
                text,
                text_dim: mix(bg, text, 0.55),
                accent,
                on_accent: Color32::WHITE,
                selection: a(accent, 0.30),
                selection_text: text,
                cursor: accent,
                hover: a(Color32::WHITE, 0.06),
                alt_row: a(Color32::WHITE, 0.02),
                separator: rgb(0x3a, 0x3a, 0x3e), // ≈ white 10% over the sidebar; opaque so lines look the same on every surface
                folder: rgb(0x43, 0x8d, 0xe6),
                error: rgb(0xff, 0x7b, 0x63),
                warning: rgb(0xf8, 0xe4, 0x5c),
                success: rgb(0x78, 0xe9, 0xab),
                usage: accent,
                corner_radius: 6,
                menu_radius: 12,
                dialog_radius: 8,
                rounding: 1.0,
                parts: None,
                row_height: 36.0,
                window_buttons_left: vec![],
                window_buttons_right: vec!["minimize".into(), "maximize".into(), "close".into()],
            }
        } else {
            let bg = Color32::WHITE; // view
            let text = mix(bg, Color32::BLACK, 0.8); // #000000cc over white
            Theme {
                name: SYSTEM_SCHEME.into(),
                dark: false,
                bg,
                surface: rgb(0xeb, 0xeb, 0xed),
                popup: Color32::WHITE,
                text,
                text_dim: mix(bg, Color32::BLACK, 0.55),
                accent,
                on_accent: Color32::WHITE,
                selection: a(accent, 0.25),
                selection_text: text,
                cursor: accent,
                hover: a(Color32::BLACK, 0.05),
                alt_row: a(Color32::BLACK, 0.025),
                separator: rgb(0xdc, 0xdc, 0xdf), // ≈ black 12% over white
                folder: rgb(0x43, 0x8d, 0xe6),
                error: rgb(0xc0, 0x1c, 0x28),
                warning: rgb(0x9c, 0x6e, 0x03),
                success: rgb(0x1b, 0x85, 0x53),
                usage: accent,
                corner_radius: 6,
                menu_radius: 12,
                dialog_radius: 8,
                rounding: 1.0,
                parts: None,
                row_height: 36.0,
                window_buttons_left: vec![],
                window_buttons_right: vec!["minimize".into(), "maximize".into(), "close".into()],
            }
        }
    }

    /// Built-in schemes (plus any user schemes loaded from the config dir via [`all_schemes`]).
    /// "System" appears twice (dark and light variant) with the default GNOME blue accent;
    /// [`apply`] rebuilds it with the desktop's accent.
    pub fn builtin() -> Vec<Theme> {
        let blue = Color32::from_rgb(0x35, 0x84, 0xe4);
        vec![
            Theme::system(true, blue),
            Theme::filespace_dark(),
            Theme::midnight(),
            Theme::graphite(),
            Theme::system(false, blue),
            Theme::filespace_light(),
            Theme::paper(),
        ]
    }
}

/// Name of the desktop-following scheme (the default for both dark and light mode).
pub const SYSTEM_SCHEME: &str = "System";

// ---------------------------------------------------------------------- user schemes

/// JSON color scheme file. Colors are hex strings ("#rrggbb" or "#rrggbbaa"); any missing
/// color falls back to the built-in scheme named by `base` (default: Filespace Dark/Light by `dark`).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ThemeFile {
    pub name: String,
    pub dark: Option<bool>,
    pub base: Option<String>,
    pub bg: Option<String>,
    pub surface: Option<String>,
    pub popup: Option<String>,
    pub text: Option<String>,
    pub text_dim: Option<String>,
    pub accent: Option<String>,
    pub selection: Option<String>,
    pub selection_text: Option<String>,
    pub cursor: Option<String>,
    pub hover: Option<String>,
    pub alt_row: Option<String>,
    pub separator: Option<String>,
    pub folder: Option<String>,
    pub error: Option<String>,
    pub warning: Option<String>,
    pub success: Option<String>,
    pub usage: Option<String>,
}

/// Parse "#rgb", "#rrggbb" or "#rrggbbaa" (leading '#' optional).
pub fn parse_hex(s: &str) -> Option<Color32> {
    let h = s.trim().trim_start_matches('#');
    let byte = |i: usize| u8::from_str_radix(h.get(i..i + 2)?, 16).ok();
    match h.len() {
        3 => {
            let n = |i: usize| {
                u8::from_str_radix(h.get(i..i + 1)?, 16)
                    .ok()
                    .map(|v| v * 17)
            };
            Some(Color32::from_rgb(n(0)?, n(1)?, n(2)?))
        }
        6 => Some(Color32::from_rgb(byte(0)?, byte(2)?, byte(4)?)),
        8 => Some(Color32::from_rgba_unmultiplied(
            byte(0)?,
            byte(2)?,
            byte(4)?,
            byte(6)?,
        )),
        _ => None,
    }
}

impl ThemeFile {
    /// Build a theme; errors name the offending field.
    pub fn to_theme(&self) -> Result<Theme, String> {
        if self.name.trim().is_empty() {
            return Err("missing \"name\"".into());
        }
        let builtins = Theme::builtin();
        let mut t = match &self.base {
            Some(b) => {
                let named = |t: &&Theme| t.name.eq_ignore_ascii_case(b);
                // "System" exists in both brightnesses: prefer the one matching `dark`
                builtins
                    .iter()
                    .filter(named)
                    .find(|t| self.dark.is_none_or(|d| d == t.dark))
                    .or_else(|| builtins.iter().find(named))
                    .cloned()
                    .ok_or(format!("unknown base \"{b}\""))?
            }
            None if self.dark == Some(false) => Theme::filespace_light(),
            None => Theme::filespace_dark(),
        };
        t.name = self.name.trim().to_string();
        if let Some(d) = self.dark {
            t.dark = d;
        }
        let fields: [(&str, &Option<String>, &mut Color32); 17] = [
            ("bg", &self.bg, &mut t.bg),
            ("surface", &self.surface, &mut t.surface),
            ("popup", &self.popup, &mut t.popup),
            ("text", &self.text, &mut t.text),
            ("text_dim", &self.text_dim, &mut t.text_dim),
            ("accent", &self.accent, &mut t.accent),
            ("selection", &self.selection, &mut t.selection),
            (
                "selection_text",
                &self.selection_text,
                &mut t.selection_text,
            ),
            ("cursor", &self.cursor, &mut t.cursor),
            ("hover", &self.hover, &mut t.hover),
            ("alt_row", &self.alt_row, &mut t.alt_row),
            ("separator", &self.separator, &mut t.separator),
            ("folder", &self.folder, &mut t.folder),
            ("error", &self.error, &mut t.error),
            ("warning", &self.warning, &mut t.warning),
            ("success", &self.success, &mut t.success),
            ("usage", &self.usage, &mut t.usage),
        ];
        for (field, src, dst) in fields {
            if let Some(s) = src {
                *dst = parse_hex(s).ok_or(format!("invalid color for \"{field}\": {s}"))?;
            }
        }
        Ok(t)
    }
}

pub fn themes_dir() -> PathBuf {
    crate::config::config_dir().join("themes")
}

/// Load every `*.json` in the themes dir; invalid files are reported on stderr and skipped.
pub fn load_user_schemes() -> Vec<Theme> {
    let Ok(rd) = std::fs::read_dir(themes_dir()) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        })
        .collect();
    files.sort();
    let mut out = Vec::new();
    for p in files {
        let parsed = std::fs::read_to_string(&p)
            .map_err(|e| e.to_string())
            .and_then(|s| serde_json::from_str::<ThemeFile>(&s).map_err(|e| e.to_string()))
            .and_then(|f| f.to_theme());
        match parsed {
            Ok(t) => out.push(t),
            Err(e) => eprintln!("filespace: ignoring color scheme {}: {e}", p.display()),
        }
    }
    out
}

/// The user's schemes, as they were read last.
struct UserSchemes {
    list: Option<Vec<Theme>>,
    read: Option<Instant>,
    reading: bool,
    /// Counts how often they have changed.
    version: u64,
}

static USER_SCHEMES: Mutex<UserSchemes> = Mutex::new(UserSchemes {
    list: None,
    read: None,
    reading: false,
    version: 0,
});

fn user_schemes() -> MutexGuard<'static, UserSchemes> {
    USER_SCHEMES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Read the user's schemes again on a helper thread, at most every 2 seconds: a slow drive must
/// not hold up the window. If they have changed, the window is drawn again.
pub fn refresh_schemes(ctx: &egui::Context) {
    let mut now = user_schemes();
    let fresh = now
        .read
        .is_some_and(|t| t.elapsed() < Duration::from_secs(2));
    if fresh || now.reading {
        return;
    }
    now.reading = true;
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let list = Some(load_user_schemes());
        let mut now = user_schemes();
        (now.reading, now.read) = (false, Some(Instant::now()));
        if now.list != list {
            now.list = list;
            now.version += 1;
            drop(now);
            crate::ui::wake::request(&ctx);
        }
    });
}

/// Another number whenever the user's schemes have changed.
pub fn schemes_version() -> u64 {
    user_schemes().version
}

/// Built-in + user schemes. Only the first call reads the files; see [`refresh_schemes`].
pub fn all_schemes() -> Vec<Theme> {
    let mut now = user_schemes();
    if now.list.is_none() {
        (now.list, now.read) = (Some(load_user_schemes()), Some(Instant::now()));
    }
    let user = now.list.clone().unwrap_or_default();
    drop(now);
    let mut all = Theme::builtin();
    for t in user {
        // a user scheme with a builtin's name replaces it
        if let Some(slot) = all.iter_mut().find(|b| b.name == t.name) {
            *slot = t;
        } else {
            all.push(t);
        }
    }
    all
}

/// Names of every available scheme (built-ins first, then user schemes), without duplicates.
/// For the Options popup.
#[allow(dead_code)]
pub fn scheme_names() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in all_schemes() {
        if !out.contains(&t.name) {
            out.push(t.name);
        }
    }
    out
}

/// Names of schemes of one brightness (for the separate dark / light scheme options).
#[allow(dead_code)]
pub fn scheme_names_for(dark: bool) -> Vec<String> {
    all_schemes()
        .into_iter()
        .filter(|t| t.dark == dark)
        .map(|t| t.name)
        .collect()
}

/// Find a scheme by name (case-insensitive; the variant of the requested brightness wins),
/// falling back to the System scheme of that brightness.
pub fn find_scheme(name: &str, dark: bool) -> Theme {
    let all = all_schemes();
    let named = |t: &&Theme| t.name.eq_ignore_ascii_case(name);
    all.iter()
        .filter(named)
        .find(|t| t.dark == dark)
        .or_else(|| all.iter().find(named))
        .cloned()
        .unwrap_or_else(|| Theme::system(dark, Color32::from_rgb(0x35, 0x84, 0xe4)))
}

// ---------------------------------------------------------------------- metrics

/// Reference UI font size: GNOME's 11 pt at 96 dpi.
const REF_FONT: f32 = 11.0 * 96.0 / 72.0;

/// Row height for a density (0 compact / 1 normal / 2 comfortable), scaled with the UI font:
/// ≈ 30 / 36 / 42 px at the GNOME default 14.7 px text (Nautilus-like).
pub fn row_height_for(density: u8, font_size: f32) -> f32 {
    let base = match density {
        0 => 30.0,
        1 => 36.0,
        _ => 42.0,
    };
    (base * font_size / REF_FONT).round().max(18.0)
}

/// The UI font size in effect: the desktop's when following the system, else the config's.
pub fn effective_font_size(cfg: &Config, desktop: &DesktopSettings) -> f32 {
    let fs = if cfg.ui_font_follow_system {
        desktop.ui_font_px()
    } else {
        cfg.ui_font_size
    };
    // half-point steps match the Options slider (step 0.5), so opening it never snaps the
    // value and silently turns "Use system font size" off; 14.67 → 14.5 is imperceptible
    ((fs * 2.0).round() / 2.0).clamp(8.0, 32.0)
}

/// Wheel scroll distance per notch in points: about three rows at speed 1.0.
pub fn wheel_step(row_height: f32, speed: f32) -> f32 {
    3.0 * row_height * speed.clamp(0.25, 4.0)
}

/// Linear blend of two colors (alpha included), `t` in 0..=1.
pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let l = |x: u8, y: u8| {
        (x as f32 + (y as f32 - x as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color32::from_rgba_premultiplied(
        l(a.r(), b.r()),
        l(a.g(), b.g()),
        l(a.b(), b.b()),
        l(a.a(), b.a()),
    )
}

/// `c` with opacity `alpha` (0..1), unmultiplied.
fn tint(c: Color32, alpha: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(
        c.r(),
        c.g(),
        c.b(),
        (alpha * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

fn visuals_for(t: &Theme, cfg: &Config) -> egui::Visuals {
    let mut v = if t.dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    let r = CornerRadius::same(t.corner_radius);
    let big_r = CornerRadius::same(t.menu_radius);
    let shade = if t.dark {
        Color32::BLACK
    } else {
        Color32::WHITE
    };
    // libadwaita draws controls as translucent currentColor over whatever is behind them
    let fg = if t.dark {
        Color32::WHITE
    } else {
        Color32::from_rgb(0, 0, 6)
    };

    v.dark_mode = t.dark;
    v.override_text_color = None;
    v.weak_text_color = Some(t.text_dim);
    v.panel_fill = t.bg;
    v.window_fill = t.popup;
    v.window_stroke = Stroke::new(1.0, t.separator);
    v.window_corner_radius = big_r;
    v.menu_corner_radius = big_r;
    v.window_shadow = Shadow {
        offset: [0, 6],
        blur: 24,
        spread: 0,
        color: Color32::from_black_alpha(if t.dark { 110 } else { 40 }),
    };
    v.popup_shadow = Shadow {
        offset: [0, 4],
        blur: 14,
        spread: 0,
        color: Color32::from_black_alpha(if t.dark { 90 } else { 30 }),
    };
    v.window_highlight_topmost = false;
    v.extreme_bg_color = mix(t.bg, shade, if t.dark { 0.28 } else { 0.7 });
    v.text_edit_bg_color = Some(mix(t.bg, fg, if t.dark { 0.08 } else { 0.06 }));
    v.faint_bg_color = mix(t.bg, t.text, 0.03);
    v.code_bg_color = t.surface;
    v.hyperlink_color = t.accent;
    v.warn_fg_color = t.warning;
    v.error_fg_color = t.error;
    v.selection.bg_fill = t.chosen_text();
    v.selection.stroke = Stroke::new(1.0, t.selection_text);
    v.text_cursor.stroke = Stroke::new(2.0, t.cursor);
    v.striped = cfg.alternating_rows;
    v.button_frame = true;
    v.collapsing_header_frame = false;
    v.indent_has_left_vline = false;
    v.slider_trailing_fill = true;
    v.image_loading_spinners = true;
    v.handle_shape = egui::style::HandleShape::Circle;

    let w = &mut v.widgets;
    w.noninteractive.bg_fill = t.surface;
    w.noninteractive.weak_bg_fill = t.surface;
    w.noninteractive.bg_stroke = Stroke::new(1.0, t.separator);
    w.noninteractive.fg_stroke = Stroke::new(1.0, t.text);
    w.noninteractive.corner_radius = r;

    w.inactive.bg_fill = tint(fg, 0.14);
    w.inactive.weak_bg_fill = tint(fg, 0.09);
    w.inactive.bg_stroke = Stroke::NONE;
    w.inactive.fg_stroke = Stroke::new(1.0, t.text);
    w.inactive.corner_radius = r;
    w.inactive.expansion = 0.0;

    w.hovered.bg_fill = tint(fg, 0.20);
    w.hovered.weak_bg_fill = tint(fg, 0.14);
    w.hovered.bg_stroke = Stroke::NONE;
    w.hovered.fg_stroke = Stroke::new(1.5, t.text);
    w.hovered.corner_radius = r;
    w.hovered.expansion = 0.0;

    w.active.bg_fill = t.accent;
    w.active.weak_bg_fill = tint(fg, 0.26);
    w.active.bg_stroke = Stroke::new(1.0, tint(t.accent, 0.6));
    w.active.fg_stroke = Stroke::new(1.5, t.text);
    w.active.corner_radius = r;
    w.active.expansion = 0.0;

    w.open.bg_fill = tint(fg, 0.16);
    w.open.weak_bg_fill = tint(fg, 0.12);
    w.open.bg_stroke = Stroke::NONE;
    w.open.fg_stroke = Stroke::new(1.0, t.text);
    w.open.corner_radius = r;
    if let Some(parts) = &t.parts {
        for (state, part) in [
            (&mut w.inactive, &parts.button),
            (&mut w.hovered, &parts.button_hovered),
            (&mut w.active, &parts.button_pressed),
            (&mut w.open, &parts.button_hovered),
        ] {
            state.weak_bg_fill = part.flat;
            state.bg_stroke = part.border;
        }
        v.window_stroke = parts.menu.border;
        for shadow in [&mut v.window_shadow, &mut v.popup_shadow] {
            shadow.color = Color32::from_black_alpha(36);
        }
        v.text_edit_bg_color = Some(parts.field.flat);
    }
    v
}

/// The shortest handle of a scroll bar. A list can be as low as one row while its bar still fades out, and a longer handle
/// than the bar makes egui panic at a press beside it.
pub const SCROLL_HANDLE: f32 = 24.0;
/// The same in a view of files, which is never that low.
pub const LONG_SCROLL_HANDLE: f32 = 40.0;

/// All scroll bars: thin until the pointer is near them, or always `wide` and in sight. The area that reacts to the pointer
/// is wider than both, and has a place of its own, so it never covers a file or a button.
pub fn scroll_style(wide: bool) -> egui::style::ScrollStyle {
    let thin = egui::style::ScrollStyle {
        bar_width: 12.0,
        floating_allocated_width: 12.0,
        floating_width: 3.0,
        handle_min_length: SCROLL_HANDLE,
        ..egui::style::ScrollStyle::floating()
    };
    if !wide {
        return thin;
    }
    egui::style::ScrollStyle {
        floating_width: 8.0,
        dormant_background_opacity: thin.active_background_opacity,
        dormant_handle_opacity: thin.active_handle_opacity,
        ..thin
    }
}

/// Presses beside the handle of a scroll bar at `x`, right after its list got short, at each height. `show` is told whether
/// the list is long now, and a number for each time. egui panics if the handle is longer than the bar.
#[cfg(test)]
pub fn press_on_a_bar_that_just_got_short(
    ctx: &egui::Context,
    x: f32,
    mut show: impl FnMut(&mut egui::Ui, bool, usize),
) {
    let mut time = 0.0;
    for round in 0..60 {
        let pos = egui::pos2(x, 1.0 + round as f32);
        for (is_long, pressed) in [
            (true, None),
            (true, None),
            (false, None),
            (false, Some(true)),
            (false, Some(false)),
        ] {
            time += 0.02;
            let mut events = vec![egui::Event::PointerMoved(pos)];
            events.extend(pressed.map(|pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            }));
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(300.0, 400.0));
            let input = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| show(ui, is_long, round));
            out.textures_delta.clear();
        }
    }
}

fn configure_style(style: &mut egui::Style, cfg: &Config, t: &Theme, fs: f32, mono: f32) {
    style.text_styles = [
        (TextStyle::Small, FontId::proportional((fs * 0.82).round())),
        (TextStyle::Body, FontId::proportional(fs)),
        (TextStyle::Button, FontId::proportional(fs)),
        (TextStyle::Monospace, FontId::monospace(mono)),
        (
            TextStyle::Heading,
            FontId::proportional((fs * 1.36).round()),
        ),
    ]
    .into();

    // libadwaita-like spacing at 14.7 px text, scaled with the font
    let (item, pad, interact_h, menu_m, win_m, indent) = match cfg.density {
        0 => (vec2(6.0, 4.0), vec2(8.0, 4.0), 28.0, 4, 10, 16.0),
        1 => (vec2(8.0, 6.0), vec2(10.0, 7.0), 32.0, 6, 12, 18.0),
        _ => (vec2(10.0, 8.0), vec2(12.0, 8.0), 36.0, 8, 14, 20.0),
    };
    let scale = fs / REF_FONT;
    let s = &mut style.spacing;
    s.item_spacing = (item * scale).round();
    s.button_padding = (pad * scale).round();
    s.interact_size = vec2((40.0 * scale).round(), (interact_h * scale).round());
    s.menu_margin = Margin::same(menu_m);
    s.window_margin = Margin::same(win_m);
    s.menu_spacing = 4.0;
    s.indent = (indent * scale).round();
    s.icon_width = (16.0 * scale).round();
    s.icon_width_inner = (9.0 * scale).round();
    s.icon_spacing = (6.0 * scale).round();
    s.combo_height = 360.0;
    s.slider_width = (160.0 * scale).round();
    s.combo_width = (160.0 * scale).round();
    s.text_edit_width = (240.0 * scale).round();
    s.scroll = scroll_style(cfg.wide_scroll_bars);

    let animate = cfg.animations;
    style.animation_time = if animate { 1.0 / 10.0 } else { 0.0 };
    style.scroll_animation = if animate {
        egui::style::ScrollAnimation::new(2400.0, egui::Rangef::new(0.08, 0.2))
    } else {
        egui::style::ScrollAnimation::none()
    };

    if cfg.show_tooltips {
        style.interaction.tooltip_delay = 0.5;
        style.interaction.tooltip_grace_time = 0.2;
    } else {
        // egui has no global tooltip switch; an (effectively) endless delay hides them.
        style.interaction.tooltip_delay = 1.0e6;
        style.interaction.tooltip_grace_time = 0.0;
    }
    style.interaction.show_tooltips_only_when_still = true;
    style.compact_menu_style = true;
    style.url_in_tooltip = false;
    style.explanation_tooltips = false;
    style.visuals = visuals_for(t, cfg);
}

/// Finalize a scheme with config-dependent metrics and desktop data.
fn with_metrics(mut t: Theme, cfg: &Config, desktop: &DesktopSettings, fs: f32) -> Theme {
    if t.name == SYSTEM_SCHEME {
        let [r, g, b] = desktop.accent;
        let accent = Color32::from_rgb(r, g, b);
        t = match &desktop.shell_theme {
            Some(shell) if cfg.match_workspace && cfg.theme == ThemeChoice::FollowSystem => {
                shell.theme(t.dark, accent)
            }
            Some(shell) if cfg.match_workspace => shell.theme_in(t.dark, accent),
            _ => Theme::system(t.dark, accent),
        };
        // Signs for folders look like their icons.
        if let Some([light, deep, ..]) = cfg.folder_icons.colors(t.accent) {
            t.folder = if t.dark { light } else { deep };
        }
    }
    if !cfg.rounded_corners {
        (t.corner_radius, t.menu_radius, t.dialog_radius, t.rounding) = (0, 0, 0, 0.0);
    }
    t.row_height = row_height_for(cfg.density, fs);
    t.window_buttons_left = desktop.buttons_left.clone();
    t.window_buttons_right = desktop.buttons_right.clone();
    t
}

/// Whether dark mode is in effect for `cfg` on this desktop.
pub fn resolve_dark(ctx: &egui::Context, cfg: &Config, desktop: &DesktopSettings) -> bool {
    match cfg.theme {
        ThemeChoice::Dark => true,
        ThemeChoice::Light => false,
        ThemeChoice::FollowSystem => desktop.prefer_dark.unwrap_or_else(|| {
            ctx.system_theme()
                .map(|t| t == egui::Theme::Dark)
                .unwrap_or(true)
        }),
    }
}

/// Resolve the theme for the current config + desktop settings and apply egui visuals, font
/// sizes, spacing (density), rounding and wheel scroll speed. Called when either changes.
///
/// Dark mode takes `cfg.dark_scheme` and light mode `cfg.light_scheme`. egui keeps separate
/// dark and light styles, and the active one is set to that of the scheme, so popups/menus and
/// the main window always agree. The "System" scheme takes the desktop's accent color, and on
/// Workspace its whole theme, which can be light in dark mode; every scheme takes the desktop's
/// window-button layout.
pub fn apply(ctx: &egui::Context, cfg: &Config, desktop: &DesktopSettings) -> Theme {
    let dark = resolve_dark(ctx, cfg, desktop);
    let fs = effective_font_size(cfg, desktop);
    let mono = if cfg.ui_font_follow_system && desktop.font_size_pt > 0.0 {
        fs * desktop.mono_size_pt / desktop.font_size_pt
    } else {
        fs - 0.5
    }
    .clamp(8.0, 40.0);
    let name = if dark {
        &cfg.dark_scheme
    } else {
        &cfg.light_scheme
    };
    let t = with_metrics(find_scheme(name, dark), cfg, desktop, fs);
    refresh_schemes(ctx);
    let egui_theme = egui::Theme::from_dark_mode(t.dark);
    ctx.style_mut_of(egui_theme, |s| configure_style(s, cfg, &t, fs, mono));
    ctx.set_theme(egui_theme);
    crate::ui::glass::apply(ctx, &t);
    let step = wheel_step(t.row_height, cfg.scroll_speed);
    let double_click = f64::from(desktop.double_click_ms) / 1000.0;
    ctx.options_mut(|o| {
        o.input_options.line_scroll_speed = step;
        // Never less than egui's own, whatever the desktop says: the second half of a double click
        // must not answer the next question (`palette::answered`).
        o.input_options.max_double_click_delay = double_click.max(0.3);
    });
    ctx.data_mut(|d| d.insert_temp(double_click_id(), double_click));
    t
}

fn double_click_id() -> egui::Id {
    egui::Id::new("double-click-time")
}

/// The desktop's double-click time, in seconds.
pub fn double_click_time(ctx: &egui::Context) -> f64 {
    ctx.data(|d| d.get_temp(double_click_id())).unwrap_or(0.4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_for_folders_have_the_color_of_the_folder_icons() {
        use crate::shell_theme::contrast;
        use crate::ui::folder_icon::FolderIcons;

        let desktop = DesktopSettings {
            accent: [0xed, 0x5b, 0x00],
            ..Default::default()
        };
        for folder_icons in FolderIcons::ALL {
            let cfg = Config {
                folder_icons,
                ..Default::default()
            };
            for dark in [true, false] {
                let t = with_metrics(find_scheme(SYSTEM_SCHEME, dark), &cfg, &desktop, 13.0);
                match folder_icons.colors(t.accent) {
                    Some([light, deep, ..]) => {
                        assert_eq!(t.folder, if dark { light } else { deep });
                        let seen = contrast(t.folder, t.surface);
                        assert!(seen >= 3.0, "{folder_icons:?}, dark {dark}: {seen}");
                    }
                    None => assert_eq!(t.folder, Theme::system(dark, t.accent).folder),
                }
            }
            // The others have a color of their own for them.
            for own in [Theme::midnight(), Theme::paper()] {
                let folder = own.folder;
                assert_eq!(with_metrics(own, &cfg, &desktop, 13.0).folder, folder);
            }
        }
    }

    #[test]
    fn hex_parsing() {
        assert_eq!(parse_hex("#ff8000"), Some(Color32::from_rgb(255, 128, 0)));
        assert_eq!(parse_hex("0a0b0c"), Some(Color32::from_rgb(10, 11, 12)));
        assert_eq!(parse_hex("#fff"), Some(Color32::WHITE));
        assert_eq!(
            parse_hex("#00000080"),
            Some(Color32::from_rgba_unmultiplied(0, 0, 0, 128))
        );
        assert_eq!(parse_hex("#12345"), None);
        assert_eq!(parse_hex("#zzzzzz"), None);
    }

    #[test]
    fn theme_file_falls_back_to_base() {
        let f: ThemeFile =
            serde_json::from_str(r##"{"name":"Mine","dark":false,"accent":"#112233"}"##).unwrap();
        let t = f.to_theme().unwrap();
        assert_eq!(t.name, "Mine");
        assert!(!t.dark);
        assert_eq!(t.accent, Color32::from_rgb(0x11, 0x22, 0x33));
        assert_eq!(t.bg, Theme::filespace_light().bg);
        let bad: ThemeFile = serde_json::from_str(r#"{"name":"X","bg":"nope"}"#).unwrap();
        assert!(bad.to_theme().is_err());
        let based: ThemeFile = serde_json::from_str(r#"{"name":"Y","base":"Paper"}"#).unwrap();
        assert_eq!(based.to_theme().unwrap().surface, Theme::paper().surface);
    }

    #[test]
    fn builtin_names_unique() {
        // unique per brightness ("System" has a dark and a light variant)
        let names: Vec<(String, bool)> = Theme::builtin()
            .into_iter()
            .map(|t| (t.name, t.dark))
            .collect();
        let mut d = names.clone();
        d.sort();
        d.dedup();
        assert_eq!(d.len(), names.len());
        assert_eq!(
            scheme_names()
                .iter()
                .filter(|n| *n == SYSTEM_SCHEME)
                .count(),
            1
        );
    }

    #[test]
    fn system_scheme_by_brightness() {
        assert!(find_scheme("System", true).dark);
        assert!(!find_scheme("system", false).dark);
        assert_eq!(find_scheme("Paper", true).name, "Paper");
        assert!(!find_scheme("no such scheme", false).dark);
        let f: ThemeFile =
            serde_json::from_str(r#"{"name":"Mine","dark":false,"base":"System"}"#).unwrap();
        assert_eq!(
            f.to_theme().unwrap().bg,
            Theme::system(false, Color32::WHITE).bg
        );
    }

    #[test]
    fn row_heights() {
        let fs = 11.0 * 96.0 / 72.0;
        assert_eq!(row_height_for(0, fs), 30.0);
        assert_eq!(row_height_for(1, fs), 36.0);
        assert_eq!(row_height_for(2, fs), 42.0);
        assert!(row_height_for(1, 18.0) > 36.0);
        assert!((wheel_step(36.0, 1.0) - 108.0).abs() < 0.1);
    }

    #[test]
    fn apply_uses_desktop() {
        let ctx = egui::Context::default();
        let desktop = DesktopSettings {
            accent: [0xed, 0x5b, 0x00],
            prefer_dark: Some(false),
            buttons_left: vec![],
            buttons_right: vec!["close".into()],
            ..Default::default()
        };
        let t = apply(&ctx, &Config::default(), &desktop);
        assert!(!t.dark);
        assert_eq!(t.name, SYSTEM_SCHEME);
        assert_eq!(t.accent, Color32::from_rgb(0xed, 0x5b, 0x00));
        assert_eq!(t.window_buttons_right, vec!["close".to_string()]);
        assert_eq!(t.row_height, 36.0);
        assert!(ctx.options(|o| o.input_options.line_scroll_speed) > 100.0);
        let cfg = Config {
            ui_font_follow_system: false,
            ui_font_size: 20.0,
            ..Config::default()
        };
        assert_eq!(effective_font_size(&cfg, &desktop), 20.0);
    }

    #[test]
    fn a_light_workspace_theme_is_light_in_dark_mode_too() {
        let css = ".theshell-settings { background: #ffffea; color: #000000; }";
        let desktop = DesktopSettings {
            prefer_dark: Some(true),
            shell_theme: Some(crate::shell_theme::ShellTheme::parse(css)),
            ..Default::default()
        };
        let paper = Color32::from_rgb(0xff, 0xff, 0xea);
        let system = Config::default();
        let ctx = egui::Context::default();
        for (cfg, light) in [
            (system.clone(), true),
            (
                Config {
                    theme: ThemeChoice::Dark,
                    ..system.clone()
                },
                false,
            ),
            (
                Config {
                    match_workspace: false,
                    ..system.clone()
                },
                false,
            ),
            (
                Config {
                    dark_scheme: "Filespace Dark".into(),
                    ..system.clone()
                },
                false,
            ),
            (system, true),
        ] {
            let t = apply(&ctx, &cfg, &desktop);
            assert_eq!((t.dark, t.bg == paper), (!light, light));
            // egui's own parts go along.
            let visuals = &ctx.global_style().visuals;
            assert_eq!((visuals.dark_mode, visuals.panel_fill), (t.dark, t.bg));
        }
    }

    /// What a bar looks like while the pointer is somewhere else.
    #[test]
    fn scroll_bars_are_always_wide_with_the_option() {
        for (wide, width) in [(false, 3.0), (true, 8.0)] {
            let ctx = egui::Context::default();
            let cfg = Config {
                wide_scroll_bars: wide,
                ..Default::default()
            };
            apply(&ctx, &cfg, &Default::default());
            let mut bars = Vec::new();
            // (it fades in)
            for _ in 0..30 {
                let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(300.0, 200.0));
                let input = egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                };
                let mut out = ctx.run_ui(input, |ui| {
                    let area = egui::ScrollArea::vertical().auto_shrink(false);
                    area.show(ui, |ui| ui.set_min_height(100_000.0));
                });
                out.textures_delta.clear();
                bars = out
                    .shapes
                    .iter()
                    .filter_map(|shape| match &shape.shape {
                        egui::Shape::Rect(bar) if (bar.rect.width() - width).abs() < 0.01 => {
                            Some(bar.clone())
                        }
                        _ => None,
                    })
                    .collect();
            }
            // its background and its handle
            assert_eq!(bars.len(), 2, "{wide}");
            assert_eq!(bars[1].rect.height(), SCROLL_HANDLE, "{wide}");
            assert_eq!(bars.iter().all(|bar| bar.fill.a() > 0), wide);
        }
    }
}
