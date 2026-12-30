//! Desktop integration: read the user's appearance settings so Filespace looks native.
//!
//! The desktop is detected from `XDG_CURRENT_DESKTOP` / `DESKTOP_SESSION`; each source is
//! layered over the previous one (later wins):
//! 1. defaults (GNOME-like);
//! 2. GTK `~/.config/gtk-3.0/settings.ini`, then `gtk-4.0/settings.ini` (any desktop);
//! 3. the desktop's own settings:
//!    - GNOME / Budgie / Pantheon / Unity / other: `gsettings org.gnome.desktop.interface` and
//!      `org.gnome.desktop.wm.preferences button-layout`;
//!    - Cinnamon: GNOME keys, then `org.cinnamon.desktop.interface` / `.wm.preferences`;
//!    - MATE: GNOME keys, then `org.mate.interface` / `org.mate.Marco.general`;
//!    - KDE Plasma: `~/.config/kdeglobals` and `~/.config/kwinrc`;
//!    - XFCE: `xfconf-query -c xsettings` and `-c xfwm4`;
//!    - LXQt: `~/.config/lxqt/lxqt.conf`;
//!    - Workspace: GNOME keys, then its theme file (see [`ShellTheme`]);
//! 4. xdg-desktop-portal `org.freedesktop.appearance` (color-scheme, accent-color), the
//!    cross-desktop baseline for dark mode and accent.
//!
//! Every subprocess runs with a short timeout. Reading runs external commands, so call
//! [`read`] off the UI thread (see [`DesktopWatcher`]).

use crate::shell_theme::{self, ShellTheme};
use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

/// Appearance settings of the running desktop. `Default` is a sensible GNOME-like fallback.
#[derive(Clone, Debug, PartialEq)]
pub struct DesktopSettings {
    /// UI font family, e.g. "Adwaita Sans", "Cantarell", "Noto Sans". Empty = unknown.
    pub font_family: String,
    /// UI font size in typographic points (GNOME default 11).
    pub font_size_pt: f32,
    pub mono_family: String,
    pub mono_size_pt: f32,
    /// GNOME text-scaling-factor (1.0 = normal).
    pub text_scaling: f32,
    /// Longest time between the clicks of a double click, in milliseconds.
    pub double_click_ms: u32,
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
    /// The theme of the Workspace desktop, when it is the one running.
    pub shell_theme: Option<ShellTheme>,
}

impl Default for DesktopSettings {
    fn default() -> Self {
        DesktopSettings {
            font_family: String::new(),
            font_size_pt: 11.0,
            mono_family: String::new(),
            mono_size_pt: 11.0,
            text_scaling: 1.0,
            double_click_ms: 400,
            icon_theme: "Adwaita".into(),
            accent: [0x35, 0x84, 0xe4],
            prefer_dark: None,
            buttons_left: vec![],
            buttons_right: vec!["minimize".into(), "maximize".into(), "close".into()],
            shell_theme: None,
        }
    }
}

impl DesktopSettings {
    /// UI font size in egui points (logical pixels): pt × 96/72 × text scaling.
    pub fn ui_font_px(&self) -> f32 {
        (self.font_size_pt * 96.0 / 72.0 * self.text_scaling).clamp(8.0, 40.0)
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

/// Parse a GTK/GNOME font description like "Adwaita Sans 11", "Noto Sans Bold 10.5" or
/// "Fira Sans,  10" into (family, size in points).
pub fn parse_font_desc(desc: &str) -> (String, f32) {
    let desc = desc.trim().trim_matches('\'').trim_matches('"').trim();
    let clean = |f: &str| f.trim().trim_end_matches(',').trim().to_string();
    match desc.rsplit_once(' ') {
        Some((family, size)) => match size.trim_end_matches("px").parse::<f32>() {
            Ok(s) if s > 0.0 => (clean(family), s),
            _ => (clean(desc), 11.0),
        },
        None => (clean(desc), 11.0),
    }
}

/// Parse a Qt font string ("Noto Sans,10,-1,5,50,0,0,0,0,0") into (family, size in points).
/// A point size of -1 means the third field is a pixel size.
pub fn parse_qt_font(s: &str) -> Option<(String, f32)> {
    let s = s.trim().trim_matches('"');
    let mut parts = s.split(',');
    let family = parts.next()?.trim().to_string();
    if family.is_empty() {
        return None;
    }
    let pt: f32 = parts
        .next()
        .and_then(|p| p.trim().parse().ok())
        .unwrap_or(-1.0);
    if pt > 0.0 {
        return Some((family, pt));
    }
    let px: f32 = parts
        .next()
        .and_then(|p| p.trim().parse().ok())
        .unwrap_or(-1.0);
    Some((family, if px > 0.0 { px * 72.0 / 96.0 } else { 10.0 }))
}

// ---------------------------------------------------------------------- subprocesses

const CMD_TIMEOUT: Duration = Duration::from_millis(500);

/// Run a command with a timeout; stdout on success.
pub(crate) fn run(cmd: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    // read on a helper thread so large output can't fill the pipe and stall the child
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + CMD_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(3)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let out = reader.join().ok()?;
    status
        .filter(|s| s.success())
        .map(|_| String::from_utf8_lossy(&out).into_owned())
}

// ---------------------------------------------------------------------- desktop detection

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Desktop {
    Gnome,
    Kde,
    Xfce,
    Cinnamon,
    Mate,
    Lxqt,
    Workspace,
    Other,
}

impl Desktop {
    /// Whether its own windows are light as long as no color scheme was chosen.
    fn is_light_by_default(self) -> bool {
        matches!(self, Desktop::Gnome | Desktop::Workspace)
    }
}

/// Classify `XDG_CURRENT_DESKTOP` + `DESKTOP_SESSION` (colon/space separated, any case).
pub fn parse_desktop(s: &str) -> Desktop {
    let tokens: Vec<String> = s
        .split([':', ';', ' ', '/'])
        .filter(|t| !t.is_empty())
        .map(|t| t.to_ascii_lowercase())
        .collect();
    let has = |names: &[&str]| tokens.iter().any(|t| names.contains(&t.as_str()));
    if has(&["kde", "plasma", "plasmawayland", "plasmax11"]) {
        Desktop::Kde
    } else if has(&["xfce", "xfce4", "xubuntu"]) {
        Desktop::Xfce
    } else if has(&["x-cinnamon", "cinnamon"]) {
        Desktop::Cinnamon
    } else if has(&["mate"]) {
        Desktop::Mate
    } else if has(&["lxqt"]) {
        Desktop::Lxqt
    } else if has(&["workspace"]) {
        Desktop::Workspace
    } else if has(&[
        "gnome",
        "gnome-classic",
        "gnome-flashback",
        "budgie",
        "budgie-desktop",
        "pantheon",
        "unity",
        "ubuntu",
        "pop",
        "cosmic",
    ]) {
        Desktop::Gnome
    } else {
        Desktop::Other
    }
}

pub fn detect_desktop() -> Desktop {
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    parse_desktop(&format!(
        "{}:{}",
        env("XDG_CURRENT_DESKTOP"),
        env("DESKTOP_SESSION")
    ))
}

// ---------------------------------------------------------------------- parsers

/// Minimal INI parser: section → key → value. KDE key suffixes like `[$e]` are stripped.
pub fn parse_ini(text: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut out: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut section = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].to_string();
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let k = k.trim();
            let k = k.split_once("[$").map(|(a, _)| a).unwrap_or(k).trim();
            out.entry(section.clone())
                .or_default()
                .insert(k.to_string(), v.trim().to_string());
        }
    }
    out
}

fn ini_get<'a>(
    ini: &'a BTreeMap<String, BTreeMap<String, String>>,
    section: &str,
    key: &str,
) -> Option<&'a str> {
    ini.get(section)?
        .get(key)
        .map(String::as_str)
        .filter(|v| !v.is_empty())
}

/// Parse "r,g,b" (0–255).
fn parse_rgb_triplet(s: &str) -> Option<[u8; 3]> {
    let v: Vec<u8> = s
        .split(',')
        .filter_map(|p| p.trim().parse::<u16>().ok())
        .map(|x| x.min(255) as u8)
        .collect();
    (v.len() >= 3).then(|| [v[0], v[1], v[2]])
}

fn luminance(c: [u8; 3]) -> f32 {
    0.2126 * c[0] as f32 + 0.7152 * c[1] as f32 + 0.0722 * c[2] as f32
}

/// Parse `gsettings list-recursively <schema>` output ("schema key value" lines) into
/// key → value with GVariant string quotes removed.
pub fn parse_gsettings_list(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let mut it = line.splitn(3, ' ');
        let (Some(_schema), Some(key), Some(val)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        out.insert(key.to_string(), unquote_gvariant(val));
    }
    out
}

/// "'Adwaita Sans 11'" → "Adwaita Sans 11"; "uint32 1" → "1"; others unchanged.
fn unquote_gvariant(v: &str) -> String {
    let v = v.trim();
    let v = v
        .strip_prefix("uint32 ")
        .or_else(|| v.strip_prefix("int32 "))
        .unwrap_or(v);
    if v.len() >= 2
        && ((v.starts_with('\'') && v.ends_with('\'')) || (v.starts_with('"') && v.ends_with('"')))
    {
        v[1..v.len() - 1].to_string()
    } else {
        v.to_string()
    }
}

/// Split a GNOME/Marco/GTK button layout ("appmenu:minimize,close") into (left, right).
pub fn parse_gnome_layout(layout: &str) -> Option<(Vec<String>, Vec<String>)> {
    let layout = layout.trim().trim_matches('\'');
    let (l, r) = layout.split_once(':')?;
    let split = |x: &str| {
        x.split(',')
            .map(str::trim)
            .filter(|b| matches!(*b, "minimize" | "maximize" | "close"))
            .map(String::from)
            .collect()
    };
    Some((split(l), split(r)))
}

/// KWin button letters (X close, I minimize, A maximize; others ignored).
pub fn parse_kwin_buttons(letters: &str) -> Vec<String> {
    letters
        .chars()
        .filter_map(|c| match c {
            'X' => Some("close"),
            'I' => Some("minimize"),
            'A' => Some("maximize"),
            _ => None,
        })
        .map(String::from)
        .collect()
}

/// xfwm4 button layout ("O|HMC": H minimize, M maximize, C close, `|` the title).
pub fn parse_xfwm_layout(layout: &str) -> (Vec<String>, Vec<String>) {
    let map = |s: &str| -> Vec<String> {
        s.chars()
            .filter_map(|c| match c {
                'H' => Some("minimize"),
                'M' => Some("maximize"),
                'C' => Some("close"),
                _ => None,
            })
            .map(String::from)
            .collect()
    };
    match layout.trim().split_once('|') {
        Some((l, r)) => (map(l), map(r)),
        None => (vec![], map(layout)),
    }
}

/// Parse `xfconf-query -c <channel> -lv` output ("/Prop/Name   value" lines).
pub fn parse_xfconf_list(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| {
            let l = l.trim();
            let i = l.find(char::is_whitespace)?;
            Some((l[..i].to_string(), l[i..].trim().to_string()))
        })
        .collect()
}

/// Accent from a portal `ReadOne` reply: "(<(0.929, 0.357, 0.0)>,)". Out-of-range = unset.
pub fn parse_portal_accent(out: &str) -> Option<[u8; 3]> {
    let start = out.rfind('(')?;
    let end = start + out[start..].find(')')?;
    let v: Vec<f32> = out[start + 1..end]
        .split(',')
        .filter_map(|p| p.trim().parse::<f32>().ok())
        .collect();
    if v.len() != 3 || v.iter().any(|x| !(0.0..=1.0).contains(x)) {
        return None;
    }
    let b = |x: f32| (x * 255.0).round() as u8;
    Some([b(v[0]), b(v[1]), b(v[2])])
}

/// Color scheme from a portal `ReadOne` reply: "(<uint32 1>,)" → 1 dark, 2 light, 0 none.
pub fn parse_portal_scheme(out: &str) -> Option<bool> {
    let i = out.find("uint32")? + "uint32".len();
    let n: String = out[i..]
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    match n.parse::<u32>().ok()? {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

fn theme_name_is_dark(name: &str) -> bool {
    name.to_ascii_lowercase().contains("dark")
}

// ---------------------------------------------------------------------- sources

fn config_home() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| dirs::home_dir().map(|h| h.join(".config")))
        .unwrap_or_else(|| PathBuf::from("/nonexistent"))
}

/// Settings files read for the current desktop (watched by mtime for live updates).
fn watched_files(desktop: Desktop) -> Vec<PathBuf> {
    let c = config_home();
    let mut v = vec![
        c.join("gtk-3.0/settings.ini"),
        c.join("gtk-4.0/settings.ini"),
    ];
    match desktop {
        Desktop::Kde => v.extend([c.join("kdeglobals"), c.join("kwinrc")]),
        Desktop::Lxqt => v.push(c.join("lxqt/lxqt.conf")),
        Desktop::Workspace => v.push(shell_theme::path(&c)),
        Desktop::Xfce => v.extend([
            c.join("xfce4/xfconf/xfce-perchannel-xml/xsettings.xml"),
            c.join("xfce4/xfconf/xfce-perchannel-xml/xfwm4.xml"),
        ]),
        _ => {}
    }
    v
}

/// Take over the double-click time in `value`, unless it makes no sense.
fn apply_double_click(s: &mut DesktopSettings, value: Option<&str>) {
    let ms = value.and_then(|v| v.trim().parse().ok());
    if let Some(ms) = ms.filter(|ms| (50..=5000).contains(ms)) {
        s.double_click_ms = ms;
    }
}

fn apply_gtk_ini(s: &mut DesktopSettings, text: &str) {
    let ini = parse_ini(text);
    let get = |k: &str| ini_get(&ini, "Settings", k);
    apply_double_click(s, get("gtk-double-click-time"));
    if let Some(f) = get("gtk-font-name") {
        (s.font_family, s.font_size_pt) = parse_font_desc(f);
    }
    if let Some(t) = get("gtk-icon-theme-name") {
        s.icon_theme = t.to_string();
    }
    if let Some(d) = get("gtk-application-prefer-dark-theme")
        && matches!(d, "1" | "true" | "TRUE" | "True")
    {
        s.prefer_dark = Some(true);
    }
    if s.prefer_dark.is_none() && get("gtk-theme-name").is_some_and(theme_name_is_dark) {
        s.prefer_dark = Some(true);
    }
    if let Some((l, r)) = get("gtk-decoration-layout").and_then(parse_gnome_layout) {
        (s.buttons_left, s.buttons_right) = (l, r);
    }
}

/// Apply GNOME-style interface keys (shared by GNOME, Cinnamon and MATE schemas).
fn apply_interface_keys(
    s: &mut DesktopSettings,
    m: &BTreeMap<String, String>,
    default_is_light: bool,
) {
    if let Some(f) = m.get("font-name").filter(|v| !v.is_empty()) {
        (s.font_family, s.font_size_pt) = parse_font_desc(f);
    }
    if let Some(f) = m.get("monospace-font-name").filter(|v| !v.is_empty()) {
        (s.mono_family, s.mono_size_pt) = parse_font_desc(f);
    }
    if let Some(t) = m
        .get("text-scaling-factor")
        .and_then(|v| v.parse::<f32>().ok())
        .filter(|t| *t > 0.2 && *t < 5.0)
    {
        s.text_scaling = t;
    }
    if let Some(t) = m.get("icon-theme").filter(|v| !v.is_empty()) {
        s.icon_theme = t.clone();
    }
    if let Some(a) = m.get("accent-color").and_then(|a| gnome_accent(a)) {
        s.accent = a;
    }
    let scheme = m.get("color-scheme").map(|c| match c.as_str() {
        "prefer-dark" => Some(true),
        "prefer-light" => Some(false),
        _ if default_is_light => Some(false),
        _ => None,
    });
    match scheme.flatten() {
        Some(d) => s.prefer_dark = Some(d),
        None => {
            if m.get("gtk-theme").is_some_and(|t| theme_name_is_dark(t)) {
                s.prefer_dark = Some(true);
            }
        }
    }
}

fn gsettings_schema(schema: &str) -> Option<BTreeMap<String, String>> {
    run("gsettings", &["list-recursively", schema])
        .map(|t| parse_gsettings_list(&t))
        .filter(|m| !m.is_empty())
}

fn apply_mouse_schema(s: &mut DesktopSettings, schema: &str) {
    let value = run("gsettings", &["get", schema, "double-click"]);
    apply_double_click(s, value.as_deref());
}

/// Returns false if gsettings isn't usable.
fn apply_gnome(s: &mut DesktopSettings, default_is_light: bool) -> bool {
    let Some(m) = gsettings_schema("org.gnome.desktop.interface") else {
        return false;
    };
    apply_interface_keys(s, &m, default_is_light);
    apply_mouse_schema(s, "org.gnome.desktop.peripherals.mouse");
    if let Some((l, r)) = run(
        "gsettings",
        &["get", "org.gnome.desktop.wm.preferences", "button-layout"],
    )
    .and_then(|t| parse_gnome_layout(&t))
    {
        (s.buttons_left, s.buttons_right) = (l, r);
    }
    true
}

fn apply_cinnamon(s: &mut DesktopSettings) {
    apply_gnome(s, false);
    if let Some(m) = gsettings_schema("org.cinnamon.desktop.interface") {
        apply_interface_keys(s, &m, false);
    }
    apply_mouse_schema(s, "org.cinnamon.desktop.peripherals.mouse");
    if let Some((l, r)) = run(
        "gsettings",
        &[
            "get",
            "org.cinnamon.desktop.wm.preferences",
            "button-layout",
        ],
    )
    .and_then(|t| parse_gnome_layout(&t))
    {
        (s.buttons_left, s.buttons_right) = (l, r);
    }
}

fn apply_mate(s: &mut DesktopSettings) {
    apply_gnome(s, false);
    if let Some(m) = gsettings_schema("org.mate.interface") {
        apply_interface_keys(s, &m, false);
    }
    apply_mouse_schema(s, "org.mate.peripherals-mouse");
    if let Some((l, r)) = run(
        "gsettings",
        &["get", "org.mate.Marco.general", "button-layout"],
    )
    .and_then(|t| parse_gnome_layout(&t))
    {
        (s.buttons_left, s.buttons_right) = (l, r);
    }
}

/// KDE: kdeglobals text (fonts, icons, accent, scheme) and kwinrc text (buttons).
fn apply_kde(s: &mut DesktopSettings, kdeglobals: Option<&str>, kwinrc: Option<&str>) {
    // Plasma defaults when the keys are absent
    s.font_family = "Noto Sans".into();
    s.font_size_pt = 10.0;
    s.mono_family = "Hack".into();
    s.mono_size_pt = 10.0;
    s.icon_theme = "breeze".into();
    s.accent = [0x3d, 0xae, 0xe9];
    let ini = parse_ini(kdeglobals.unwrap_or(""));
    if let Some((f, pt)) = ini_get(&ini, "General", "font").and_then(parse_qt_font) {
        (s.font_family, s.font_size_pt) = (f, pt);
    }
    if let Some((f, pt)) = ini_get(&ini, "General", "fixed").and_then(parse_qt_font) {
        (s.mono_family, s.mono_size_pt) = (f, pt);
    }
    apply_double_click(s, ini_get(&ini, "KDE", "DoubleClickInterval"));
    if let Some(a) = ini_get(&ini, "General", "AccentColor").and_then(parse_rgb_triplet) {
        s.accent = a;
    } else if let Some(a) =
        ini_get(&ini, "Colors:Selection", "BackgroundNormal").and_then(parse_rgb_triplet)
    {
        s.accent = a;
    }
    let window_bg = ini_get(&ini, "Colors:Window", "BackgroundNormal").and_then(parse_rgb_triplet);
    s.prefer_dark = match (ini_get(&ini, "General", "ColorScheme"), window_bg) {
        (_, Some(bg)) => Some(luminance(bg) < 128.0),
        (Some(name), None) => Some(theme_name_is_dark(name)),
        (None, None) => s.prefer_dark,
    };
    match ini_get(&ini, "Icons", "Theme") {
        Some(t) => s.icon_theme = t.to_string(),
        None if s.prefer_dark == Some(true) => s.icon_theme = "breeze-dark".into(),
        None => {}
    }
    let rc = parse_ini(kwinrc.unwrap_or(""));
    // an empty value means "no buttons on that side", so don't use `ini_get` (skips empties)
    let deco = rc.get("org.kde.kdecoration2");
    let left = deco
        .and_then(|m| m.get("ButtonsOnLeft"))
        .map(String::as_str)
        .unwrap_or("MS");
    let right = deco
        .and_then(|m| m.get("ButtonsOnRight"))
        .map(String::as_str)
        .unwrap_or("HIAX");
    s.buttons_left = parse_kwin_buttons(left);
    s.buttons_right = parse_kwin_buttons(right);
}

fn apply_xfce(s: &mut DesktopSettings) {
    if let Some(m) = run("xfconf-query", &["-c", "xsettings", "-lv"]).map(|t| parse_xfconf_list(&t))
    {
        if let Some(f) = m.get("/Gtk/FontName").filter(|v| !v.is_empty()) {
            (s.font_family, s.font_size_pt) = parse_font_desc(f);
        }
        if let Some(f) = m.get("/Gtk/MonospaceFontName").filter(|v| !v.is_empty()) {
            (s.mono_family, s.mono_size_pt) = parse_font_desc(f);
        }
        if let Some(t) = m.get("/Net/IconThemeName").filter(|v| !v.is_empty()) {
            s.icon_theme = t.clone();
        }
        let double_click = m.get("/Net/DoubleClickTime");
        apply_double_click(s, double_click.map(String::as_str));
        if let Some(t) = m.get("/Net/ThemeName") {
            s.prefer_dark = Some(theme_name_is_dark(t));
        }
    }
    if let Some(layout) = run(
        "xfconf-query",
        &["-c", "xfwm4", "-p", "/general/button_layout"],
    ) {
        (s.buttons_left, s.buttons_right) = parse_xfwm_layout(&layout);
    }
}

fn apply_lxqt(s: &mut DesktopSettings, text: &str) {
    let ini = parse_ini(text);
    if let Some(t) = ini_get(&ini, "General", "icon_theme") {
        s.icon_theme = t.to_string();
    }
    if let Some((f, pt)) = ini_get(&ini, "Qt", "font")
        .or_else(|| ini_get(&ini, "General", "font"))
        .and_then(parse_qt_font)
    {
        (s.font_family, s.font_size_pt) = (f, pt);
    }
    apply_double_click(s, ini_get(&ini, "Qt", "doubleClickInterval"));
    if let Some(t) = ini_get(&ini, "General", "theme")
        && theme_name_is_dark(t)
    {
        s.prefer_dark = Some(true);
    }
}

fn portal_read(key: &str) -> Option<String> {
    run(
        "gdbus",
        &[
            "call",
            "--session",
            "--timeout",
            "1",
            "--dest",
            "org.freedesktop.portal.Desktop",
            "--object-path",
            "/org/freedesktop/portal/desktop",
            "--method",
            "org.freedesktop.portal.Settings.ReadOne",
            "org.freedesktop.appearance",
            key,
        ],
    )
}

fn apply_portal(s: &mut DesktopSettings) {
    if let Some(dark) = portal_read("color-scheme").and_then(|o| parse_portal_scheme(&o)) {
        s.prefer_dark = Some(dark);
    }
    if let Some(a) = portal_read("accent-color").and_then(|o| parse_portal_accent(&o)) {
        s.accent = a;
    }
}

fn read_file(p: &Path) -> Option<String> {
    std::fs::read_to_string(p).ok()
}

/// Read the current desktop settings (runs gsettings/gdbus/xfconf-query; may take tens of ms).
pub fn read() -> DesktopSettings {
    let desktop = detect_desktop();
    let is_light = desktop.is_light_by_default();
    let c = config_home();
    let mut s = DesktopSettings::default();
    for f in ["gtk-3.0/settings.ini", "gtk-4.0/settings.ini"] {
        if let Some(t) = read_file(&c.join(f)) {
            apply_gtk_ini(&mut s, &t);
        }
    }
    match desktop {
        Desktop::Gnome => {
            apply_gnome(&mut s, is_light);
        }
        Desktop::Cinnamon => apply_cinnamon(&mut s),
        Desktop::Mate => apply_mate(&mut s),
        Desktop::Kde => apply_kde(
            &mut s,
            read_file(&c.join("kdeglobals")).as_deref(),
            read_file(&c.join("kwinrc")).as_deref(),
        ),
        Desktop::Xfce => apply_xfce(&mut s),
        Desktop::Lxqt => {
            if let Some(t) = read_file(&c.join("lxqt/lxqt.conf")) {
                apply_lxqt(&mut s, &t);
            }
        }
        Desktop::Workspace => {
            apply_gnome(&mut s, is_light);
            s.shell_theme = Some(ShellTheme::load(&shell_theme::path(&c)));
        }
        Desktop::Other => {
            // window managers without a settings daemon: GTK apps still read gsettings
            apply_gnome(&mut s, is_light);
        }
    }
    apply_portal(&mut s);
    s
}

// ---------------------------------------------------------------------- watcher

/// Re-reads settings in the background and publishes changes.
///
/// Changes are noticed through `gsettings monitor` (GNOME-family desktops), `gdbus monitor`
/// on the portal (accent / color scheme on any desktop), mtime polling of the settings
/// files (KDE, XFCE, LXQt, GTK) and a watch on the theme file of Workspace. Without a monitor
/// the settings are re-read every 5 s; with one, every 30 s as a safety net.
pub struct DesktopWatcher {
    rx: crossbeam_channel::Receiver<DesktopSettings>,
    stop: Arc<AtomicBool>,
}

impl DesktopWatcher {
    pub fn new(ctx: egui::Context) -> DesktopWatcher {
        let (tx, rx) = crossbeam_channel::unbounded();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let _ = std::thread::Builder::new()
            .name("desktop-watcher".into())
            .spawn(move || watch_loop(ctx, tx, stop2));
        DesktopWatcher { rx, stop }
    }

    /// Block up to `timeout` for the first reading (avoids a flash of the fallback theme).
    pub fn wait_first(&mut self, timeout: Duration) -> Option<DesktopSettings> {
        let first = self.rx.recv_timeout(timeout).ok()?;
        Some(self.poll().unwrap_or(first))
    }

    /// Newest settings if they changed since the last call.
    pub fn poll(&mut self) -> Option<DesktopSettings> {
        self.rx.try_iter().last()
    }
}

impl Drop for DesktopWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Spawn a long-running monitor process; every stdout line pings `notify`.
fn spawn_monitor(cmd: &str, args: &[&str], notify: crossbeam_channel::Sender<()>) -> Option<Child> {
    use std::io::BufRead as _;
    use std::os::unix::process::CommandExt as _;
    let mut command = Command::new(cmd);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: prctl is async-signal-safe; the child dies with the watcher thread.
    unsafe {
        command.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    let mut child = command.spawn().ok()?;
    let stdout = child.stdout.take()?;
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout).lines() {
            if line.is_err() || notify.send(()).is_err() {
                break;
            }
        }
    });
    Some(child)
}

/// Pings `notify` as soon as `file` changes, also when another file takes its place.
fn watch_file(
    file: PathBuf,
    notify: crossbeam_channel::Sender<()>,
) -> Option<notify::RecommendedWatcher> {
    use notify::Watcher as _;
    let dir = file.parent()?.to_path_buf();
    let changed = move |event: notify::Result<notify::Event>| {
        if event.is_ok_and(|e| crate::fs::dirload::relevant(&e) && e.paths.contains(&file)) {
            let _ = notify.send(());
        }
    };
    let mut watcher = notify::recommended_watcher(changed).ok()?;
    let mode = notify::RecursiveMode::NonRecursive;
    watcher.watch(&dir, mode).ok()?;
    Some(watcher)
}

fn mtimes(files: &[PathBuf]) -> Vec<Option<SystemTime>> {
    files
        .iter()
        .map(|f| std::fs::metadata(f).and_then(|m| m.modified()).ok())
        .collect()
}

fn watch_loop(
    ctx: egui::Context,
    tx: crossbeam_channel::Sender<DesktopSettings>,
    stop: Arc<AtomicBool>,
) {
    let desktop = detect_desktop();
    let mut last = read();
    if tx.send(last.clone()).is_err() {
        return;
    }
    crate::ui::wake::request(&ctx);

    let (ntx, nrx) = crossbeam_channel::unbounded::<()>();
    let mut children: Vec<Child> = Vec::new();
    let schemas: &[&str] = match desktop {
        Desktop::Gnome | Desktop::Workspace | Desktop::Other => &[
            "org.gnome.desktop.interface",
            "org.gnome.desktop.wm.preferences",
            "org.gnome.desktop.peripherals.mouse",
        ],
        Desktop::Cinnamon => &[
            "org.gnome.desktop.interface",
            "org.cinnamon.desktop.interface",
            "org.cinnamon.desktop.wm.preferences",
            "org.cinnamon.desktop.peripherals.mouse",
        ],
        Desktop::Mate => &[
            "org.gnome.desktop.interface",
            "org.mate.interface",
            "org.mate.Marco.general",
            "org.mate.peripherals-mouse",
        ],
        _ => &[],
    };
    for schema in schemas {
        children.extend(spawn_monitor(
            "gsettings",
            &["monitor", schema],
            ntx.clone(),
        ));
    }
    let gsettings_ok = !children.is_empty();
    children.extend(spawn_monitor(
        "gdbus",
        &[
            "monitor",
            "--session",
            "--dest",
            "org.freedesktop.portal.Desktop",
            "--object-path",
            "/org/freedesktop/portal/desktop",
        ],
        ntx.clone(),
    ));
    // Polling below finds the changes that this misses, such as those behind a link.
    let theme_file = (desktop == Desktop::Workspace).then(|| shell_theme::path(&config_home()));
    let _theme_watcher = theme_file
        .clone()
        .and_then(|file| watch_file(file, ntx.clone()));
    drop(ntx);
    // the file-based desktops are covered by mtime polling; gsettings ones need a monitor
    let monitored = gsettings_ok || schemas.is_empty();
    let full_every = if monitored {
        Duration::from_secs(30)
    } else {
        Duration::from_secs(5)
    };

    let files = watched_files(desktop);
    let mut stamps = mtimes(&files);
    let mut last_full = Instant::now();
    let tick = Duration::from_secs(2);
    while !stop.load(Ordering::Relaxed) {
        let mut changed = match nrx.recv_timeout(tick) {
            Ok(()) => true,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => false,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                // all monitors gone: plain polling
                std::thread::sleep(tick);
                false
            }
        };
        let now_stamps = mtimes(&files);
        if now_stamps != stamps {
            stamps = now_stamps;
            changed = true;
        }
        if last_full.elapsed() >= full_every {
            changed = true;
        }
        if !changed {
            continue;
        }
        // debounce: settings apps write several keys in a burst
        std::thread::sleep(Duration::from_millis(150));
        while nrx.try_recv().is_ok() {}
        last_full = Instant::now();
        // The commands that `read` runs can take a second, so a new theme comes first.
        let theme = theme_file.as_deref().map(ShellTheme::load);
        if theme != last.shell_theme {
            last.shell_theme = theme;
            if tx.send(last.clone()).is_err() {
                break;
            }
            crate::ui::wake::request(&ctx);
        }
        let s = read();
        if s != last {
            last = s.clone();
            if tx.send(s).is_err() {
                break;
            }
            crate::ui::wake::request(&ctx);
        }
    }
    for mut c in children {
        let _ = c.kill();
        let _ = c.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changed_file_is_noticed_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("theme.css");
        let other = dir.path().join("other.css");
        std::fs::write(&file, "old").unwrap();
        let (tx, rx) = crossbeam_channel::unbounded();
        let _watcher = watch_file(file.clone(), tx).unwrap();
        let soon = Duration::from_secs(1);
        // As Workspace does it: a new file takes the place of the old one.
        std::fs::write(&other, "new").unwrap();
        std::fs::rename(&other, &file).unwrap();
        rx.recv_timeout(soon).unwrap();
        while rx.recv_timeout(Duration::from_millis(100)).is_ok() {}
        std::fs::write(&file, "in place").unwrap();
        rx.recv_timeout(soon).unwrap();
        while rx.recv_timeout(Duration::from_millis(100)).is_ok() {}
        // Reading it, or a change to its neighbors, is no change.
        std::fs::read(&file).unwrap();
        std::fs::write(&other, "x").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        assert!(
            watch_file(
                dir.path().join("none/theme.css"),
                crossbeam_channel::unbounded().0
            )
            .is_none()
        );
    }

    #[test]
    fn font_desc() {
        assert_eq!(
            parse_font_desc("'Adwaita Sans 11'"),
            ("Adwaita Sans".into(), 11.0)
        );
        assert_eq!(
            parse_font_desc("Noto Sans Bold 10.5"),
            ("Noto Sans Bold".into(), 10.5)
        );
        assert_eq!(parse_font_desc("Cantarell"), ("Cantarell".into(), 11.0));
        assert_eq!(
            parse_font_desc("Fira Sans,  10"),
            ("Fira Sans".into(), 10.0)
        );
    }

    #[test]
    fn accents() {
        assert_eq!(gnome_accent("'orange'"), Some([0xed, 0x5b, 0x00]));
        assert_eq!(gnome_accent("nope"), None);
    }

    #[test]
    fn portal_replies() {
        assert_eq!(
            parse_portal_accent("(<(0.92941176891326904, 0.35686275362968445, 0.0)>,)\n"),
            Some([237, 91, 0])
        );
        assert_eq!(parse_portal_accent("(<(-1.0, -1.0, -1.0)>,)"), None);
        assert_eq!(parse_portal_accent("garbage"), None);
        assert_eq!(parse_portal_scheme("(<uint32 1>,)\n"), Some(true));
        assert_eq!(parse_portal_scheme("(<uint32 2>,)"), Some(false));
        assert_eq!(parse_portal_scheme("(<uint32 0>,)"), None);
        assert_eq!(parse_portal_scheme(""), None);
    }

    #[test]
    fn gsettings_list() {
        let m = parse_gsettings_list(
            "org.gnome.desktop.interface font-name 'Adwaita Sans 11'\norg.gnome.desktop.interface scaling-factor uint32 0\norg.gnome.desktop.interface text-scaling-factor 1.25\n",
        );
        assert_eq!(m["font-name"], "Adwaita Sans 11");
        assert_eq!(m["scaling-factor"], "0");
        let mut s = DesktopSettings::default();
        apply_interface_keys(&mut s, &m, true);
        assert_eq!(s.font_family, "Adwaita Sans");
        assert_eq!(s.text_scaling, 1.25);
    }

    #[test]
    fn layouts() {
        assert_eq!(
            parse_gnome_layout("'appmenu:close'"),
            Some((vec![], vec!["close".into()]))
        );
        assert_eq!(
            parse_gnome_layout("close,minimize:menu"),
            Some((vec!["close".into(), "minimize".into()], vec![]))
        );
        assert_eq!(
            parse_kwin_buttons("HIAX"),
            vec!["minimize", "maximize", "close"]
        );
        assert_eq!(parse_kwin_buttons("MS"), Vec::<String>::new());
        assert_eq!(
            parse_xfwm_layout("O|HMC"),
            (
                vec![],
                vec!["minimize".into(), "maximize".into(), "close".into()]
            )
        );
        assert_eq!(
            parse_xfwm_layout("CMH|O"),
            (
                vec!["close".into(), "maximize".into(), "minimize".into()],
                vec![]
            )
        );
    }

    #[test]
    fn qt_fonts() {
        assert_eq!(
            parse_qt_font("Noto Sans,10,-1,5,50,0,0,0,0,0"),
            Some(("Noto Sans".into(), 10.0))
        );
        assert_eq!(
            parse_qt_font("Inter,11,-1,5,400,0,0,0,0,0,0,0,0,0,0,1"),
            Some(("Inter".into(), 11.0))
        );
        assert_eq!(
            parse_qt_font("Hack,-1,16,5,50,0,0,0,0,0"),
            Some(("Hack".into(), 12.0))
        );
        assert_eq!(parse_qt_font(""), None);
    }

    #[test]
    fn kdeglobals() {
        let kg = "[General]\nColorScheme=BreezeDark\nfont=Inter,11,-1,5,50,0,0,0,0,0\nfixed=JetBrains Mono,10,-1,5,50,0,0,0,0,0\nAccentColor=61,174,233\n\n[Icons]\nTheme[$e]=Papirus-Dark\n\n[KDE]\nDoubleClickInterval=900\n";
        let rc = "[org.kde.kdecoration2]\nButtonsOnLeft=XIA\nButtonsOnRight=\n";
        let mut s = DesktopSettings::default();
        apply_kde(&mut s, Some(kg), Some(rc));
        assert_eq!((s.font_family.as_str(), s.font_size_pt), ("Inter", 11.0));
        assert_eq!(s.mono_family, "JetBrains Mono");
        assert_eq!(s.accent, [61, 174, 233]);
        assert_eq!(s.prefer_dark, Some(true));
        assert_eq!(s.icon_theme, "Papirus-Dark");
        assert_eq!(s.double_click_ms, 900);
        assert_eq!(s.buttons_left, vec!["close", "minimize", "maximize"]);
        assert!(s.buttons_right.is_empty());

        let mut s = DesktopSettings::default();
        apply_kde(
            &mut s,
            Some(
                "[Colors:Window]\nBackgroundNormal=239,240,241\n[Colors:Selection]\nBackgroundNormal=1,2,3\n",
            ),
            None,
        );
        assert_eq!(s.prefer_dark, Some(false));
        assert_eq!(s.accent, [1, 2, 3]);
        assert_eq!(s.icon_theme, "breeze");
        assert_eq!(s.double_click_ms, 400);
        for nonsense in ["0", "-400", "100000", "often", ""] {
            apply_double_click(&mut s, Some(nonsense));
            assert_eq!(s.double_click_ms, 400);
        }
        assert_eq!(s.font_family, "Noto Sans");
        assert_eq!(s.buttons_left, Vec::<String>::new());
    }

    #[test]
    fn gtk_settings_ini() {
        let mut s = DesktopSettings::default();
        apply_gtk_ini(
            &mut s,
            "[Settings]\ngtk-font-name=Fira Sans,  10\ngtk-icon-theme-name=Papirus\ngtk-theme-name=Arc-Dark\ngtk-decoration-layout=close:\ngtk-double-click-time=250\n",
        );
        assert_eq!(s.double_click_ms, 250);
        assert_eq!(
            (s.font_family.as_str(), s.font_size_pt),
            ("Fira Sans", 10.0)
        );
        assert_eq!(s.icon_theme, "Papirus");
        assert_eq!(s.prefer_dark, Some(true));
        assert_eq!(s.buttons_left, vec!["close"]);
        assert!(s.buttons_right.is_empty());
    }

    #[test]
    fn xfconf_and_lxqt() {
        let m = parse_xfconf_list(
            "/Gtk/FontName                  Sans 10\n/Net/IconThemeName             elementary-xfce-dark\n",
        );
        assert_eq!(m["/Gtk/FontName"], "Sans 10");
        assert_eq!(m["/Net/IconThemeName"], "elementary-xfce-dark");
        let mut s = DesktopSettings::default();
        apply_lxqt(
            &mut s,
            "[General]\nicon_theme=Papirus\ntheme=kvantum-dark\n\n[Qt]\nfont=\"Noto Sans,11,-1,5,50,0,0,0,0,0\"\ndoubleClickInterval=700\n",
        );
        assert_eq!(s.double_click_ms, 700);
        assert_eq!(s.icon_theme, "Papirus");
        assert_eq!(
            (s.font_family.as_str(), s.font_size_pt),
            ("Noto Sans", 11.0)
        );
        assert_eq!(s.prefer_dark, Some(true));
    }

    #[test]
    fn desktop_detection() {
        assert_eq!(parse_desktop("GNOME:gnome"), Desktop::Gnome);
        assert_eq!(parse_desktop("ubuntu:GNOME:ubuntu"), Desktop::Gnome);
        assert_eq!(parse_desktop("KDE:plasma"), Desktop::Kde);
        assert_eq!(parse_desktop(":plasmawayland"), Desktop::Kde);
        assert_eq!(parse_desktop("XFCE:xfce"), Desktop::Xfce);
        assert_eq!(parse_desktop("X-Cinnamon:cinnamon"), Desktop::Cinnamon);
        assert_eq!(parse_desktop("MATE:mate"), Desktop::Mate);
        assert_eq!(parse_desktop("LXQt:lxqt"), Desktop::Lxqt);
        assert_eq!(parse_desktop("Budgie:GNOME"), Desktop::Gnome);
        assert_eq!(parse_desktop("Workspace"), Desktop::Workspace);
        assert_eq!(parse_desktop("sway:"), Desktop::Other);
        let is_light = |name| parse_desktop(name).is_light_by_default();
        assert!(is_light("GNOME") && is_light("Workspace"));
        assert!(!is_light("sway:") && !is_light("MATE"));
    }

    #[test]
    fn subprocess_timeout_and_monitor() {
        assert_eq!(run("sh", &["-c", "echo hi"]).as_deref(), Some("hi\n"));
        assert_eq!(run("sh", &["-c", "exit 3"]), None);
        let t = Instant::now();
        assert_eq!(run("sleep", &["30"]), None);
        assert!(t.elapsed() < Duration::from_secs(20));
        assert_eq!(run("/nonexistent/cmd", &[]), None);

        let (tx, rx) = crossbeam_channel::unbounded();
        let mut child = spawn_monitor("sh", &["-c", "echo a; echo b; sleep 5"], tx).unwrap();
        for _ in 0..2 {
            rx.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}
