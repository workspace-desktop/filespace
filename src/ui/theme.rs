//! Semantic color tokens (design doc 6.10): themes change tokens, not component logic.

use crate::config::{Config, ThemeChoice};
use egui::Color32;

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
        }
    }

    /// Built-in schemes (plus any user schemes loaded from the config dir).
    pub fn builtin() -> Vec<Theme> {
        vec![Theme::cockpit_dark(), Theme::cockpit_light()]
    }
}

/// Resolve the theme for the current config + system preference and apply egui visuals,
/// fonts sizes, spacing (density) and rounding. Called when config changes.
pub fn apply(ctx: &egui::Context, cfg: &Config, system_dark: bool) -> Theme {
    let dark = match cfg.theme {
        ThemeChoice::Dark => true,
        ThemeChoice::Light => false,
        ThemeChoice::FollowSystem => system_dark,
    };
    let t = if dark { Theme::cockpit_dark() } else { Theme::cockpit_light() };
    ctx.set_visuals(if dark { egui::Visuals::dark() } else { egui::Visuals::light() });
    t
}
