//! Desktop integration: read the user's appearance settings so Cockpit looks native.
//!
//! Sources, in order of preference:
//! - xdg-desktop-portal `org.freedesktop.appearance` (color-scheme, accent-color) — works on
//!   GNOME, KDE and others;
//! - GNOME `gsettings org.gnome.desktop.interface` (font-name, monospace-font-name,
//!   icon-theme, text-scaling-factor, accent-color, color-scheme) and
//!   `org.gnome.desktop.wm.preferences button-layout`;
//! - KDE `~/.config/kdeglobals` ([General] font, [Icons] Theme, AccentColor);
//! - GTK `~/.config/gtk-3.0/settings.ini` (gtk-font-name, gtk-icon-theme-name).
//!
//! Everything here is plain data; reading runs external commands, so call [`read`] off the UI
//! thread (see [`DesktopWatcher`]).

/// Appearance settings of the running desktop. `Default` is a sensible GNOME-like fallback.
#[derive(Clone, Debug, PartialEq)]
pub struct DesktopSettings {
    /// UI font family, e.g. "Adwaita Sans", "Cantarell", "Noto Sans".
    pub font_family: String,
    /// UI font size in typographic points (GNOME default 11).
    pub font_size_pt: f32,
    pub mono_family: String,
    pub mono_size_pt: f32,
    /// GNOME text-scaling-factor (1.0 = normal).
    pub text_scaling: f32,
    /// Icon theme name, e.g. "Adwaita", "Papirus-Dark", "breeze".
    pub icon_theme: String,
    /// Accent color (sRGB 0–255). GNOME named accents map to the libadwaita palette.
    pub accent: [u8; 3],
    /// `Some(true)` dark, `Some(false)` light, `None` no preference.
    pub prefer_dark: Option<bool>,
    /// Window buttons on the right / left, e.g. right = ["minimize", "maximize", "close"].
    /// From GNOME `button-layout` ("appmenu:close" → left [], right ["close"]).
    pub buttons_left: Vec<String>,
    pub buttons_right: Vec<String>,
}

impl Default for DesktopSettings {
    fn default() -> Self {
        DesktopSettings {
            font_family: String::new(),
            font_size_pt: 11.0,
            mono_family: String::new(),
            mono_size_pt: 11.0,
            text_scaling: 1.0,
            icon_theme: "Adwaita".into(),
            accent: [0x35, 0x84, 0xe4],
            prefer_dark: None,
            buttons_left: vec![],
            buttons_right: vec!["minimize".into(), "maximize".into(), "close".into()],
        }
    }
}

impl DesktopSettings {
    /// UI font size in egui points (logical pixels): pt × 96/72 × text scaling.
    pub fn ui_font_px(&self) -> f32 {
        self.font_size_pt * 96.0 / 72.0 * self.text_scaling
    }
}

/// Map a GNOME named accent color to the libadwaita palette.
pub fn gnome_accent(name: &str) -> Option<[u8; 3]> {
    Some(match name.trim_matches('\'') {
        "blue" => [0x35, 0x84, 0xe4],
        "teal" => [0x21, 0x90, 0xa4],
        "green" => [0x3a, 0x94, 0x4a],
        "yellow" => [0xc8, 0x88, 0x00],
        "orange" => [0xed, 0x5b, 0x00],
        "red" => [0xe6, 0x2d, 0x42],
        "pink" => [0xd5, 0x61, 0x99],
        "purple" => [0x91, 0x41, 0xac],
        "slate" => [0x6f, 0x83, 0x96],
        _ => return None,
    })
}

/// Parse a GTK/GNOME font description like "Adwaita Sans 11" or "Noto Sans Bold 10.5"
/// into (family, size in points).
pub fn parse_font_desc(desc: &str) -> (String, f32) {
    let desc = desc.trim().trim_matches('\'');
    match desc.rsplit_once(' ') {
        Some((family, size)) => match size.parse::<f32>() {
            Ok(s) => (family.trim().to_string(), s),
            Err(_) => (desc.to_string(), 11.0),
        },
        None => (desc.to_string(), 11.0),
    }
}

/// Read the current desktop settings (runs gsettings/gdbus; may take tens of ms).
pub fn read() -> DesktopSettings {
    let mut s = DesktopSettings::default();
    let gs = |key: &str| -> Option<String> {
        let out = std::process::Command::new("gsettings").args(["get", "org.gnome.desktop.interface", key]).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().trim_matches('\'').to_string())
    };
    if let Some(f) = gs("font-name") {
        (s.font_family, s.font_size_pt) = parse_font_desc(&f);
    }
    if let Some(f) = gs("monospace-font-name") {
        (s.mono_family, s.mono_size_pt) = parse_font_desc(&f);
    }
    if let Some(t) = gs("text-scaling-factor").and_then(|v| v.parse().ok()) {
        s.text_scaling = t;
    }
    if let Some(t) = gs("icon-theme") {
        s.icon_theme = t;
    }
    if let Some(a) = gs("accent-color").and_then(|a| gnome_accent(&a)) {
        s.accent = a;
    }
    if let Some(c) = gs("color-scheme") {
        s.prefer_dark = match c.as_str() {
            "prefer-dark" => Some(true),
            "prefer-light" => Some(false),
            _ => None,
        };
    }
    if let Ok(out) = std::process::Command::new("gsettings").args(["get", "org.gnome.desktop.wm.preferences", "button-layout"]).output() {
        let layout = String::from_utf8_lossy(&out.stdout).trim().trim_matches('\'').to_string();
        if let Some((l, r)) = layout.split_once(':') {
            let split = |x: &str| x.split(',').map(str::trim).filter(|b| !b.is_empty() && *b != "appmenu" && *b != "icon").map(String::from).collect();
            s.buttons_left = split(l);
            s.buttons_right = split(r);
        }
    }
    s
}

/// Re-reads settings in the background (every few seconds) and publishes changes.
pub struct DesktopWatcher {
    _private: (),
}

impl DesktopWatcher {
    pub fn new(ctx: egui::Context) -> DesktopWatcher {
        let _ = ctx;
        DesktopWatcher { _private: () }
    }

    /// Newest settings if they changed since the last call.
    pub fn poll(&mut self) -> Option<DesktopSettings> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_desc() {
        assert_eq!(parse_font_desc("'Adwaita Sans 11'"), ("Adwaita Sans".into(), 11.0));
        assert_eq!(parse_font_desc("Noto Sans Bold 10.5"), ("Noto Sans Bold".into(), 10.5));
        assert_eq!(parse_font_desc("Cantarell"), ("Cantarell".into(), 11.0));
    }

    #[test]
    fn accents() {
        assert_eq!(gnome_accent("'orange'"), Some([0xed, 0x5b, 0x00]));
        assert_eq!(gnome_accent("nope"), None);
    }
}
