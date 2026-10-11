//! Semantic color tokens (design doc 6.10): themes change tokens, not component logic.
//!
//! Built-in schemes live here; user schemes are JSON files in
//! `$XDG_CONFIG_HOME/cockpit/themes/*.json` (see [`ThemeFile`]). `apply` resolves the scheme
//! for the configured light/dark choice and pushes visuals, text sizes, density spacing,
//! rounding, animation and tooltip settings into both of egui's per-theme styles.

use crate::config::{Config, ThemeChoice};
use egui::{Color32, CornerRadius, FontId, Margin, Shadow, Stroke, TextStyle, vec2};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Mutex;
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
    /// Row height for Details/List/Tree in points.
    pub row_height: f32,
    /// Window controls from the desktop's button layout (e.g. GNOME "appmenu:close" →
    /// left [], right ["close"]); values: "minimize", "maximize", "close".
    pub window_buttons_left: Vec<String>,
    pub window_buttons_right: Vec<String>,
}

impl Theme {
    pub fn cockpit_dark() -> Theme {
        Theme {
            name: "Cockpit Dark".into(),
            dark: true,
            bg: Color32::from_rgb(0x16, 0x19, 0x1d),
            surface: Color32::from_rgb(0x1d, 0x21, 0x26),
            popup: Color32::from_rgb(0x23, 0x28, 0x2e),
            text: Color32::from_rgb(0xd7, 0xdc, 0xe2),
            text_dim: Color32::from_rgb(0x84, 0x8d, 0x97),
            accent: Color32::from_rgb(0x1a, 0x9c, 0xc4),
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
            row_height: 22.0,
            window_buttons_left: vec![],
            window_buttons_right: vec!["minimize".into(), "maximize".into(), "close".into()],
        }
    }

    pub fn cockpit_light() -> Theme {
        Theme {
            name: "Cockpit Light".into(),
            dark: false,
            bg: Color32::from_rgb(0xfa, 0xfb, 0xfc),
            surface: Color32::from_rgb(0xef, 0xf1, 0xf4),
            popup: Color32::WHITE,
            text: Color32::from_rgb(0x1f, 0x24, 0x29),
            text_dim: Color32::from_rgb(0x6a, 0x73, 0x7d),
            accent: Color32::from_rgb(0x0f, 0x7f, 0xa8),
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
            row_height: 22.0,
            window_buttons_left: vec![],
            window_buttons_right: vec!["minimize".into(), "maximize".into(), "close".into()],
        }
    }

    /// Built-in schemes (plus any user schemes loaded from the config dir via [`all_schemes`]).
    pub fn builtin() -> Vec<Theme> {
        vec![Theme::cockpit_dark(), Theme::midnight(), Theme::graphite(), Theme::cockpit_light(), Theme::paper()]
    }
}

// ---------------------------------------------------------------------- user schemes

/// JSON color scheme file. Colors are hex strings ("#rrggbb" or "#rrggbbaa"); any missing
/// color falls back to the built-in scheme named by `base` (default: Cockpit Dark/Light by `dark`).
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
            let n = |i: usize| u8::from_str_radix(h.get(i..i + 1)?, 16).ok().map(|v| v * 17);
            Some(Color32::from_rgb(n(0)?, n(1)?, n(2)?))
        }
        6 => Some(Color32::from_rgb(byte(0)?, byte(2)?, byte(4)?)),
        8 => Some(Color32::from_rgba_unmultiplied(byte(0)?, byte(2)?, byte(4)?, byte(6)?)),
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
            Some(b) => builtins.iter().find(|t| t.name.eq_ignore_ascii_case(b)).cloned().ok_or(format!("unknown base \"{b}\""))?,
            None if self.dark == Some(false) => Theme::cockpit_light(),
            None => Theme::cockpit_dark(),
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
            ("selection_text", &self.selection_text, &mut t.selection_text),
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
    let Ok(rd) = std::fs::read_dir(themes_dir()) else { return Vec::new() };
    let mut files: Vec<PathBuf> =
        rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("json"))).collect();
    files.sort();
    let mut out = Vec::new();
    for p in files {
        let parsed = std::fs::read_to_string(&p)
            .map_err(|e| e.to_string())
            .and_then(|s| serde_json::from_str::<ThemeFile>(&s).map_err(|e| e.to_string()))
            .and_then(|f| f.to_theme());
        match parsed {
            Ok(t) => out.push(t),
            Err(e) => eprintln!("cockpit: ignoring color scheme {}: {e}", p.display()),
        }
    }
    out
}

static USER_SCHEMES: Mutex<Option<(Instant, Vec<Theme>)>> = Mutex::new(None);

/// Built-in + user schemes. User files are re-read at most every 2 seconds.
pub fn all_schemes() -> Vec<Theme> {
    let mut guard = USER_SCHEMES.lock().unwrap_or_else(|e| e.into_inner());
    let fresh = matches!(&*guard, Some((t, _)) if t.elapsed() < Duration::from_secs(2));
    if !fresh {
        *guard = Some((Instant::now(), load_user_schemes()));
    }
    let user = guard.as_ref().map(|(_, v)| v.clone()).unwrap_or_default();
    drop(guard);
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

/// Names of every available scheme (built-ins first, then user schemes). For the Options popup.
#[allow(dead_code)]
pub fn scheme_names() -> Vec<String> {
    all_schemes().into_iter().map(|t| t.name).collect()
}

/// Names of schemes of one brightness (for the separate dark / light scheme options).
#[allow(dead_code)]
pub fn scheme_names_for(dark: bool) -> Vec<String> {
    all_schemes().into_iter().filter(|t| t.dark == dark).map(|t| t.name).collect()
}

/// Find a scheme by name (case-insensitive), falling back to the default of that brightness.
pub fn find_scheme(name: &str, dark: bool) -> Theme {
    all_schemes()
        .into_iter()
        .find(|t| t.name.eq_ignore_ascii_case(name))
        .unwrap_or_else(|| if dark { Theme::cockpit_dark() } else { Theme::cockpit_light() })
}

// ---------------------------------------------------------------------- metrics

/// Row height for a density (0 compact / 1 normal / 2 comfortable), scaled with the UI font.
pub fn row_height_for(density: u8, font_size: f32) -> f32 {
    let base = match density {
        0 => 20.0,
        1 => 22.0,
        _ => 26.0,
    };
    (base + (font_size - 13.0) * 1.4).round().max(16.0)
}

/// Linear blend of two colors (alpha included), `t` in 0..=1.
pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round().clamp(0.0, 255.0) as u8;
    Color32::from_rgba_premultiplied(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()), l(a.a(), b.a()))
}

fn visuals_for(t: &Theme, cfg: &Config) -> egui::Visuals {
    let mut v = if t.dark { egui::Visuals::dark() } else { egui::Visuals::light() };
    let r = if cfg.rounded_corners { CornerRadius::same(t.corner_radius.max(3)) } else { CornerRadius::ZERO };
    let big_r = if cfg.rounded_corners { CornerRadius::same(6) } else { CornerRadius::ZERO };
    let shade = if t.dark { Color32::BLACK } else { Color32::WHITE };

    v.dark_mode = t.dark;
    v.override_text_color = None;
    v.weak_text_color = Some(t.text_dim);
    v.panel_fill = t.bg;
    v.window_fill = t.popup;
    v.window_stroke = Stroke::new(1.0, t.separator);
    v.window_corner_radius = big_r;
    v.menu_corner_radius = big_r;
    v.window_shadow = Shadow { offset: [0, 6], blur: 18, spread: 0, color: Color32::from_black_alpha(if t.dark { 90 } else { 35 }) };
    v.popup_shadow = Shadow { offset: [0, 3], blur: 10, spread: 0, color: Color32::from_black_alpha(if t.dark { 70 } else { 25 }) };
    v.window_highlight_topmost = false;
    v.extreme_bg_color = mix(t.bg, shade, if t.dark { 0.28 } else { 0.7 });
    v.text_edit_bg_color = Some(v.extreme_bg_color);
    v.faint_bg_color = mix(t.bg, t.text, 0.03);
    v.code_bg_color = t.surface;
    v.hyperlink_color = t.accent;
    v.warn_fg_color = t.warning;
    v.error_fg_color = t.error;
    v.selection.bg_fill = t.selection;
    v.selection.stroke = Stroke::new(1.0, t.selection_text);
    v.text_cursor.stroke = Stroke::new(2.0, t.cursor);
    v.striped = cfg.alternating_rows;
    v.button_frame = true;
    v.collapsing_header_frame = false;
    v.indent_has_left_vline = false;
    v.slider_trailing_fill = true;
    v.image_loading_spinners = true;

    let w = &mut v.widgets;
    w.noninteractive.bg_fill = t.surface;
    w.noninteractive.weak_bg_fill = t.surface;
    w.noninteractive.bg_stroke = Stroke::new(1.0, t.separator);
    w.noninteractive.fg_stroke = Stroke::new(1.0, t.text);
    w.noninteractive.corner_radius = r;

    w.inactive.bg_fill = mix(t.surface, t.text, 0.10);
    w.inactive.weak_bg_fill = mix(t.surface, t.text, 0.06);
    w.inactive.bg_stroke = Stroke::NONE;
    w.inactive.fg_stroke = Stroke::new(1.0, t.text);
    w.inactive.corner_radius = r;
    w.inactive.expansion = 0.0;

    w.hovered.bg_fill = mix(t.surface, t.text, 0.16);
    w.hovered.weak_bg_fill = mix(t.surface, t.text, 0.12);
    w.hovered.bg_stroke = Stroke::new(1.0, mix(t.separator, t.text, 0.25));
    w.hovered.fg_stroke = Stroke::new(1.5, mix(t.text, Color32::from_gray(if t.dark { 255 } else { 0 }), 0.3));
    w.hovered.corner_radius = r;
    w.hovered.expansion = 0.0;

    w.active.bg_fill = mix(t.surface, t.accent, 0.45);
    w.active.weak_bg_fill = mix(t.surface, t.text, 0.18);
    w.active.bg_stroke = Stroke::new(1.0, t.accent);
    w.active.fg_stroke = Stroke::new(1.5, t.text);
    w.active.corner_radius = r;
    w.active.expansion = 0.0;

    w.open.bg_fill = mix(t.surface, t.text, 0.12);
    w.open.weak_bg_fill = mix(t.surface, t.text, 0.10);
    w.open.bg_stroke = Stroke::new(1.0, t.separator);
    w.open.fg_stroke = Stroke::new(1.0, t.text);
    w.open.corner_radius = r;
    v
}

fn configure_style(style: &mut egui::Style, cfg: &Config, t: &Theme) {
    let fs = cfg.ui_font_size.clamp(8.0, 32.0);
    style.text_styles = [
        (TextStyle::Small, FontId::proportional((fs * 0.82).round())),
        (TextStyle::Body, FontId::proportional(fs)),
        (TextStyle::Button, FontId::proportional(fs)),
        (TextStyle::Monospace, FontId::monospace((fs - 0.5).max(8.0))),
        (TextStyle::Heading, FontId::proportional((fs * 1.3).round())),
    ]
    .into();

    let (item, pad, interact_h, menu_m, win_m, indent) = match cfg.density {
        0 => (vec2(6.0, 2.0), vec2(5.0, 1.0), 18.0, 4, 8, 14.0),
        1 => (vec2(8.0, 3.0), vec2(6.0, 2.0), 20.0, 5, 10, 16.0),
        _ => (vec2(8.0, 5.0), vec2(8.0, 4.0), 24.0, 7, 12, 18.0),
    };
    let scale = fs / 13.0;
    let s = &mut style.spacing;
    s.item_spacing = item;
    s.button_padding = pad;
    s.interact_size = vec2(36.0 * scale, (interact_h * scale).round());
    s.menu_margin = Margin::same(menu_m);
    s.window_margin = Margin::same(win_m);
    s.indent = indent;
    s.icon_width = (14.0 * scale).round();
    s.icon_width_inner = (8.0 * scale).round();
    s.icon_spacing = 4.0;
    s.combo_height = 300.0;

    let animate = cfg.animations;
    style.animation_time = if animate { 1.0 / 12.0 } else { 0.0 };
    style.scroll_animation = if animate { egui::style::ScrollAnimation::default() } else { egui::style::ScrollAnimation::none() };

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

/// Finalize a scheme with config-dependent metrics.
fn with_metrics(mut t: Theme, cfg: &Config) -> Theme {
    t.corner_radius = if cfg.rounded_corners { t.corner_radius.max(3) } else { 0 };
    t.row_height = row_height_for(cfg.density, cfg.ui_font_size);
    t
}

/// Resolve the theme for the current config + system preference and apply egui visuals,
/// fonts sizes, spacing (density) and rounding. Called when config changes.
///
/// egui keeps separate dark and light styles: the dark one receives `cfg.dark_scheme`, the
/// light one `cfg.light_scheme`, and the active egui theme is set to the resolved choice so
/// popups/menus and the main window always agree.
pub fn apply(ctx: &egui::Context, cfg: &Config, system_dark: bool) -> Theme {
    let dark = match cfg.theme {
        ThemeChoice::Dark => true,
        ThemeChoice::Light => false,
        ThemeChoice::FollowSystem => system_dark,
    };
    let dark_t = with_metrics(find_scheme(&cfg.dark_scheme, true), cfg);
    let light_t = with_metrics(find_scheme(&cfg.light_scheme, false), cfg);
    ctx.style_mut_of(egui::Theme::Dark, |s| configure_style(s, cfg, &dark_t));
    ctx.style_mut_of(egui::Theme::Light, |s| configure_style(s, cfg, &light_t));
    ctx.set_theme(if dark { egui::Theme::Dark } else { egui::Theme::Light });
    if dark { dark_t } else { light_t }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_parsing() {
        assert_eq!(parse_hex("#ff8000"), Some(Color32::from_rgb(255, 128, 0)));
        assert_eq!(parse_hex("0a0b0c"), Some(Color32::from_rgb(10, 11, 12)));
        assert_eq!(parse_hex("#fff"), Some(Color32::WHITE));
        assert_eq!(parse_hex("#00000080"), Some(Color32::from_rgba_unmultiplied(0, 0, 0, 128)));
        assert_eq!(parse_hex("#12345"), None);
        assert_eq!(parse_hex("#zzzzzz"), None);
    }

    #[test]
    fn theme_file_falls_back_to_base() {
        let f: ThemeFile = serde_json::from_str(r##"{"name":"Mine","dark":false,"accent":"#112233"}"##).unwrap();
        let t = f.to_theme().unwrap();
        assert_eq!(t.name, "Mine");
        assert!(!t.dark);
        assert_eq!(t.accent, Color32::from_rgb(0x11, 0x22, 0x33));
        assert_eq!(t.bg, Theme::cockpit_light().bg);
        let bad: ThemeFile = serde_json::from_str(r#"{"name":"X","bg":"nope"}"#).unwrap();
        assert!(bad.to_theme().is_err());
        let based: ThemeFile = serde_json::from_str(r#"{"name":"Y","base":"Paper"}"#).unwrap();
        assert_eq!(based.to_theme().unwrap().surface, Theme::paper().surface);
    }

    #[test]
    fn builtin_names_unique() {
        let names: Vec<String> = Theme::builtin().into_iter().map(|t| t.name).collect();
        let mut d = names.clone();
        d.sort();
        d.dedup();
        assert_eq!(d.len(), names.len());
    }

    #[test]
    fn row_heights() {
        assert_eq!(row_height_for(0, 13.0), 20.0);
        assert_eq!(row_height_for(1, 13.0), 22.0);
        assert_eq!(row_height_for(2, 13.0), 26.0);
        assert!(row_height_for(1, 18.0) > 22.0);
    }
}
