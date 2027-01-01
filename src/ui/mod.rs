//! egui front-end. UI code reads shared state through [`Shared`] and requests every change
//! to files/workspace structure by pushing an [`Action`]; the app executes actions after the
//! frame is drawn. Per-tab view state (cursor, selection, scroll, inline rename) is mutated
//! directly by the views since it is pure UI state.

pub mod about;
pub mod assets;
pub mod batch_rename;
pub mod chrome;
pub mod context_menu;
pub mod convert;
pub mod diagnostics;
pub mod dialogs;
pub mod file_icon;
pub(crate) mod file_labels;
pub mod folder_icon;
pub mod folder_preview;
pub mod glass;
pub mod goto;
pub mod icons;
pub mod inspector;
pub mod jobs;
pub mod markdown;
pub mod media;
pub mod menu;
mod name_elision;
pub mod options;
pub mod outside;
pub mod palette;
pub mod panel;
pub mod playlist_view;
pub mod preload;
pub mod presses;
pub mod shortcuts;
pub mod sidebar;
pub mod source_control;
pub mod sysicons;
pub mod theme;
pub mod tips;
pub mod views;
pub mod wake;
pub mod web_media;
pub mod workspace_view;

use crate::commands::{Action, CommandId};
use crate::config::{Config, UserData};
use crate::fs::clipboard::FileClipboard;
use crate::fs::dirload::DirService;
use crate::fs::templates::TemplateNode;
use crate::model::Mount;
use crate::workspace::PanelId;
use std::path::PathBuf;

pub use theme::Theme;

// ---------------------------------------------------------------------- allocator

/// Tune glibc's malloc to limit per-thread arenas and return large temporary buffers
/// (image decodes, font files, audio chunks) directly to the OS instead of retaining them
/// across fragmented thread arenas.
pub fn configure_allocator() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 128 * 1024);
    }
}

/// Ask glibc to return unused heap pages back to the OS.
pub fn trim_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::malloc_trim(0);
    }
}

// ---------------------------------------------------------------------- fonts

/// Font family with the bold weight of the UI font (falls back to the regular chain).
pub const BOLD_FAMILY: &str = "bold";

/// Fonts loaded in the background; every `set_fonts` call composes all of them so the
/// desktop fonts and the per-script fallbacks never overwrite each other.
#[derive(Default)]
struct FontState {
    /// Shared with egui font definitions: cloning an owned FontData copies the entire
    /// font file (about 19 MiB for the CJK collection alone).
    /// Per-script fallbacks loaded lazily only when text using that script is displayed.
    fallback: Vec<(String, std::sync::Arc<egui::FontData>)>,
    /// Font `(file, index)` pairs already loaded, so shared collections (such as
    /// NotoSansCJK) are only read once even when multiple scripts resolve to them.
    fallback_files: Vec<(String, u32)>,
    /// Fontconfig language tags already requested or loaded.
    requested_langs: std::collections::HashSet<&'static str>,
    /// Set when `fc-match` is unavailable on this machine.
    no_fontconfig: bool,
    /// Requested desktop (UI family, mono family) and the fonts loaded for it.
    desktop_key: Option<(String, String)>,
    desktop: DesktopFonts,
}

#[derive(Default, Clone)]
struct DesktopFonts {
    ui: Option<std::sync::Arc<egui::FontData>>,
    ui_bold: Option<std::sync::Arc<egui::FontData>>,
    mono: Option<std::sync::Arc<egui::FontData>>,
}

static FONTS: std::sync::Mutex<Option<FontState>> = std::sync::Mutex::new(None);

fn with_font_state<R>(f: impl FnOnce(&mut FontState) -> R) -> R {
    let mut g = FONTS.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(FontState::default))
}

/// Default fonts plus Phosphor icons (the regular variant as a fallback in every
/// proportional font, the fill variant as the named family `phosphor-fill`) and the
/// desktop's UI / monospace fonts once [`install_desktop_fonts`] has loaded them.
/// Large script fallbacks (CJK, Arabic, Thai, Devanagari, …) are loaded lazily via
/// [`ensure_fonts_for_text`] only when such text is actually displayed, avoiding tens of
/// megabytes of unused font data in RAM at startup.
pub fn install_fonts(ctx: &egui::Context) {
    ctx.set_fonts(compose_fonts());
    file_labels::fonts_changed(ctx);
}

/// Fontconfig language tag for a non-Latin character that may need a fallback font.
/// ASCII and Latin characters return `None` so common Latin UIs incur no font lookup.
pub fn script_lang_for_char(ch: char) -> Option<&'static str> {
    let cp = ch as u32;
    if cp < 0x0370 {
        return None;
    }
    match cp {
        0x0370..=0x03FF | 0x1F00..=0x1FFF => Some("el"),
        0x0530..=0x058F => Some("hy"),
        0x0590..=0x05FF => Some("he"),
        0x0600..=0x06FF | 0x0750..=0x077F | 0x08A0..=0x08FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF => {
            Some("ar")
        }
        0x0900..=0x097F => Some("hi"),
        0x0980..=0x09FF => Some("bn"),
        0x0B80..=0x0BFF => Some("ta"),
        0x0E00..=0x0E7F => Some("th"),
        0x10A0..=0x10FF | 0x1C90..=0x1CBF | 0x2D00..=0x2D2F => Some("ka"),
        0x1200..=0x139F => Some("am"),
        0x1100..=0x11FF | 0x3130..=0x318F | 0xA960..=0xA97F | 0xAC00..=0xD7AF | 0xD7B0..=0xD7FF => {
            Some("ko")
        }
        0x3040..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9F => Some("ja"),
        0x2E80..=0x303F
        | 0x31C0..=0x31EF
        | 0x3200..=0x9FFF
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE4F
        | 0xFF00..=0xFF65
        | 0x20000..=0x323AF => Some("zh-cn"),
        _ => None,
    }
}

/// Lazily load system fallback fonts for any non-Latin scripts present in `text`.
/// Fast no-op for ASCII / Latin text.
pub fn ensure_fonts_for_text(ctx: &egui::Context, text: &str) {
    ensure_fonts_for_iter(ctx, std::iter::once(text));
}

/// Lazily load system fallback fonts for any non-Latin scripts present across `texts`.
pub fn ensure_fonts_for_iter<'a>(ctx: &egui::Context, texts: impl IntoIterator<Item = &'a str>) {
    let mut found: Vec<&'static str> = Vec::new();
    for text in texts {
        if text.is_ascii() {
            continue;
        }
        for ch in text.chars() {
            if let Some(lang) = script_lang_for_char(ch)
                && !found.contains(&lang)
            {
                found.push(lang);
            }
        }
    }
    if found.is_empty() {
        return;
    }
    let to_load: Vec<&'static str> = with_font_state(|s| {
        if s.no_fontconfig {
            return Vec::new();
        }
        found
            .into_iter()
            .filter(|&lang| s.requested_langs.insert(lang))
            .collect()
    });
    if to_load.is_empty() {
        return;
    }
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let mut added = false;
        for lang in to_load {
            let Some(text) = crate::desktop::run(
                "fc-match",
                &[
                    "-f",
                    "%{file}\t%{index}",
                    &format!("sans-serif:lang={lang}"),
                ],
            ) else {
                with_font_state(|s| s.no_fontconfig = true);
                break;
            };
            let Some((file, index)) = text.split_once('\t') else {
                continue;
            };
            let index: u32 = index.trim().parse().unwrap_or(0);
            if file.is_empty() {
                continue;
            }
            let already = with_font_state(|s| {
                s.fallback_files
                    .iter()
                    .any(|(f, i)| f == file && *i == index)
            });
            if already {
                continue;
            }
            let ext = std::path::Path::new(file)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if !matches!(ext.as_str(), "ttf" | "otf" | "ttc" | "otc") {
                continue;
            }
            if let Ok(bytes) = std::fs::read(file) {
                let face = index & 0xffff;
                if !sfnt_ok(&bytes, face) {
                    continue;
                }
                let mut data = egui::FontData::from_owned(bytes);
                data.index = face;
                let inserted = with_font_state(|s| {
                    if s.fallback_files
                        .iter()
                        .any(|(f, i)| f == file && *i == index)
                    {
                        return false;
                    }
                    s.fallback_files.push((file.to_string(), index));
                    s.fallback
                        .push((format!("system-fallback-{lang}"), std::sync::Arc::new(data)));
                    true
                });
                added |= inserted;
            }
        }
        if added {
            ctx.set_fonts(compose_fonts());
            file_labels::fonts_changed(&ctx);
            ctx.request_repaint();
        }
        trim_heap();
    });
}

/// Use the desktop's UI font as the first proportional font and its monospace font as the
/// first monospace font (egui's own fonts stay as fallbacks). Files are resolved with
/// fontconfig and read on a background thread; `set_fonts` happens when they are ready.
/// Cheap to call again with unchanged families.
pub fn install_desktop_fonts(ctx: &egui::Context, desktop: &crate::desktop::DesktopSettings) {
    let key = (desktop.font_family.clone(), desktop.mono_family.clone());
    let changed = with_font_state(|s| {
        if s.desktop_key.as_ref() == Some(&key) {
            return false;
        }
        s.desktop_key = Some(key.clone());
        true
    });
    if !changed {
        return;
    }
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let (ui_family, mono_family) = &key;
        let loaded = DesktopFonts {
            ui: load_system_font(ui_family, false).map(std::sync::Arc::new),
            ui_bold: load_system_font(ui_family, true).map(std::sync::Arc::new),
            mono: load_system_font(mono_family, false).map(std::sync::Arc::new),
        };
        let current = with_font_state(|s| {
            let current = s.desktop_key.as_ref() == Some(&key);
            if current {
                s.desktop = loaded;
            }
            current
        });
        if current {
            ctx.set_fonts(compose_fonts());
            file_labels::fonts_changed(&ctx);
            ctx.request_repaint();
        }
        trim_heap();
    });
}

fn compose_fonts() -> egui::FontDefinitions {
    use egui::FontFamily;
    let mut fonts = egui::FontDefinitions::default();
    egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
    egui_phosphor::add_font_bytes_as_family(
        &mut fonts,
        "phosphor-fill",
        egui_phosphor::Variant::Fill.font_bytes(),
    );
    let (desktop, fallback) = with_font_state(|s| (s.desktop.clone(), s.fallback.clone()));
    if let Some(ui) = desktop.ui {
        fonts.font_data.insert("system-ui".into(), ui);
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "system-ui".into());
    }
    if let Some(mono) = desktop.mono {
        fonts.font_data.insert("system-mono".into(), mono);
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .insert(0, "system-mono".into());
    }
    for (name, data) in fallback {
        fonts.font_data.insert(name.clone(), data);
        for fam in [FontFamily::Proportional, FontFamily::Monospace] {
            fonts.families.entry(fam).or_default().push(name.clone());
        }
    }
    let mut bold = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    if let Some(b) = desktop.ui_bold {
        fonts.font_data.insert("system-ui-bold".into(), b);
        bold.insert(0, "system-ui-bold".into());
    }
    fonts
        .families
        .insert(FontFamily::Name(BOLD_FAMILY.into()), bold);
    fonts
}

/// Resolve a family to a font file with fontconfig and load it. Variable fonts get their
/// weight set through variation coordinates (fontconfig reports named instances as
/// `index | instance << 16`, which egui can't open directly).
fn load_system_font(family: &str, bold: bool) -> Option<egui::FontData> {
    if family.trim().is_empty() {
        return None;
    }
    let style = if bold { "Bold" } else { "Regular" };
    let pattern = format!("{family}:style={style}");
    let out = crate::desktop::run(
        "fc-match",
        &["-f", "%{file}\t%{index}\t%{family}", &pattern],
    )?;
    let mut parts = out.split('\t');
    let file = parts.next()?.trim();
    let index: u32 = parts.next()?.trim().parse().unwrap_or(0);
    let matched_family = parts.next().unwrap_or("");
    // fontconfig substitutes a default font for unknown families: keep egui's own then
    if !matched_family
        .split(',')
        .any(|f| f.trim().eq_ignore_ascii_case(family.trim()))
    {
        return None;
    }
    let ext = std::path::Path::new(file)
        .extension()?
        .to_str()?
        .to_ascii_lowercase();
    if !matches!(ext.as_str(), "ttf" | "otf" | "ttc" | "otc") {
        return None;
    }
    let mut bytes = std::fs::read(file).ok()?;
    let face = index & 0xffff;
    if !sfnt_ok(&bytes, face) {
        return None;
    }
    // the system font comes before Phosphor in the chain: its Private Use Area glyphs
    // (Inter/Adwaita Sans have some) would otherwise shadow the icon glyphs
    strip_private_use(&mut bytes, face);
    let mut data = egui::FontData::from_owned(bytes);
    data.index = face;
    let want = if bold { 700.0 } else { 400.0 };
    if let Some(axis) = data.variation_axes().into_iter().find(|a| a.tag == "wght") {
        if (axis.default - want).abs() > 1.0 && axis.range.contains(want) {
            data.tweak.coords = egui::epaint::text::VariationCoords::new([("wght", want)]);
        }
    } else if bold && index > 0xffff {
        return None; // a named instance we can't select: the regular face is used instead
    }
    Some(data)
}

/// Sanity-check an OpenType/TrueType file (or collection member) before handing it to egui,
/// which panics on fonts it cannot parse.
fn sfnt_ok(b: &[u8], index: u32) -> bool {
    let u32_at = |o: usize| {
        b.get(o..o + 4)
            .map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    };
    let u16_at = |o: usize| {
        b.get(o..o + 2)
            .map(|s| u16::from_be_bytes([s[0], s[1]]) as usize)
    };
    let offset = match b.get(0..4) {
        Some(b"ttcf") => {
            let Some(n) = u32_at(8) else { return false };
            if index >= n {
                return false;
            }
            match u32_at(12 + 4 * index as usize) {
                Some(o) => o as usize,
                None => return false,
            }
        }
        Some([0, 1, 0, 0]) | Some(b"OTTO") | Some(b"true") if index == 0 => 0,
        _ => return false,
    };
    if !matches!(
        b.get(offset..offset + 4),
        Some([0, 1, 0, 0]) | Some(b"OTTO") | Some(b"true")
    ) {
        return false;
    }
    let Some(num_tables) = u16_at(offset + 4) else {
        return false;
    };
    if num_tables == 0 {
        return false;
    }
    (0..num_tables).all(|i| {
        let rec = offset + 12 + 16 * i;
        match (u32_at(rec + 8), u32_at(rec + 12)) {
            (Some(off), Some(len)) => (off as usize)
                .checked_add(len as usize)
                .is_some_and(|end| end <= b.len()),
            _ => false,
        }
    })
}

fn sfnt_face_offset(b: &[u8], index: u32) -> Option<usize> {
    let u32_at = |o: usize| {
        b.get(o..o + 4)
            .map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    };
    if b.get(0..4)? == b"ttcf" {
        Some(u32_at(12 + 4 * index as usize)? as usize)
    } else {
        Some(0)
    }
}

/// Unmap the Private Use Area (U+E000–U+F8FF) in the font's cmap format 4 and 12 subtables,
/// in place. Ranges fully inside the PUA are reduced to one code point mapped to glyph 0
/// (= missing); ranges overlapping it are trimmed. Sorting of the ranges is preserved, so
/// binary-search lookups of other characters are unaffected.
fn strip_private_use(b: &mut [u8], index: u32) {
    const P0: u32 = 0xE000;
    const P1: u32 = 0xF8FF;
    fn rd16(b: &[u8], o: usize) -> Option<u32> {
        b.get(o..o + 2)
            .map(|s| u16::from_be_bytes([s[0], s[1]]) as u32)
    }
    fn rd32(b: &[u8], o: usize) -> Option<u32> {
        b.get(o..o + 4)
            .map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn wr16(b: &mut [u8], o: usize, v: u32) {
        if let Some(s) = b.get_mut(o..o + 2) {
            s.copy_from_slice(&(v as u16).to_be_bytes());
        }
    }
    fn wr32(b: &mut [u8], o: usize, v: u32) {
        if let Some(s) = b.get_mut(o..o + 4) {
            s.copy_from_slice(&v.to_be_bytes());
        }
    }
    let Some(face) = sfnt_face_offset(b, index) else {
        return;
    };
    let Some(num_tables) = rd16(b, face + 4) else {
        return;
    };
    let cmap = (0..num_tables as usize).find_map(|i| {
        let rec = face + 12 + 16 * i;
        (b.get(rec..rec + 4)? == b"cmap")
            .then(|| rd32(b, rec + 8))
            .flatten()
    });
    let Some(cmap) = cmap.map(|c| c as usize) else {
        return;
    };
    let Some(n_sub) = rd16(b, cmap + 2) else {
        return;
    };
    let mut done: Vec<usize> = Vec::new();
    for i in 0..n_sub as usize {
        let Some(off) = rd32(b, cmap + 4 + 8 * i + 4) else {
            return;
        };
        let sub = cmap + off as usize;
        if done.contains(&sub) {
            continue; // several encoding records may share a subtable
        }
        done.push(sub);
        match rd16(b, sub) {
            Some(4) => {
                let Some(seg_x2) = rd16(b, sub + 6).map(|v| v as usize) else {
                    continue;
                };
                let ends = sub + 14;
                let starts = ends + seg_x2 + 2;
                let deltas = starts + seg_x2;
                let ranges = deltas + seg_x2;
                for s in 0..seg_x2 / 2 {
                    let (Some(start), Some(end), Some(ro)) = (
                        rd16(b, starts + 2 * s),
                        rd16(b, ends + 2 * s),
                        rd16(b, ranges + 2 * s),
                    ) else {
                        break;
                    };
                    if end < P0 || start > P1 || (start < P0 && end > P1) {
                        continue;
                    }
                    if start >= P0 && end <= P1 {
                        wr16(b, starts + 2 * s, end);
                        wr16(b, deltas + 2 * s, 0x10000 - end);
                        wr16(b, ranges + 2 * s, 0);
                    } else if start < P0 {
                        wr16(b, ends + 2 * s, P0 - 1);
                    } else {
                        let shift = P1 + 1 - start;
                        wr16(b, starts + 2 * s, P1 + 1);
                        if ro != 0 {
                            wr16(b, ranges + 2 * s, ro + 2 * shift);
                        }
                    }
                }
            }
            Some(12) => {
                let Some(n) = rd32(b, sub + 12) else { continue };
                for g in 0..n as usize {
                    let o = sub + 16 + 12 * g;
                    let (Some(start), Some(end), Some(gid)) =
                        (rd32(b, o), rd32(b, o + 4), rd32(b, o + 8))
                    else {
                        break;
                    };
                    if end < P0 || start > P1 || (start < P0 && end > P1) {
                        continue;
                    }
                    if start >= P0 && end <= P1 {
                        wr32(b, o, end);
                        wr32(b, o + 8, 0);
                    } else if start < P0 {
                        wr32(b, o + 4, P0 - 1);
                    } else {
                        wr32(b, o, P1 + 1);
                        wr32(b, o + 8, gid + (P1 + 1 - start));
                    }
                }
            }
            _ => {}
        }
    }
}

/// Everything UI code may read, plus the outgoing action queue.
pub struct Shared<'a> {
    pub cfg: &'a Config,
    pub user: &'a UserData,
    pub theme: &'a Theme,
    pub dirs: &'a DirService,
    pub clipboard: &'a FileClipboard,
    /// Scanned ~/Templates tree (refreshed when the menu opens or the folder changes).
    pub templates: &'a [TemplateNode],
    pub mounts: &'a [Mount],
    /// XDG places (label, path).
    pub places: &'a [(String, PathBuf)],
    pub assets: &'a mut assets::AssetCache,
    pub actions: &'a mut Vec<Action>,
    /// Set to open a modal popup after this frame.
    pub open_popup: &'a mut Option<Popup>,
    /// The focused panel (keyboard target).
    pub focused_panel: PanelId,
}

impl Shared<'_> {
    pub fn act(&mut self, a: Action) {
        self.actions.push(a);
    }
    pub fn run(&mut self, id: CommandId) {
        self.actions.push(Action::Run(id));
    }
    /// Drop files dragged inside Filespace into `dest_dir`: modifiers or the "When dropping files"
    /// option pick the operation, otherwise a Move / Copy / Link menu opens at the pointer.
    pub fn drop_paths(
        &mut self,
        sources: Vec<std::path::PathBuf>,
        dest_dir: std::path::PathBuf,
        mods: &egui::Modifiers,
    ) {
        if let Some(action) = views::internal_drop_action(sources, dest_dir, mods, self.cfg) {
            self.act(action);
        }
    }
    /// What the views show on the file `path` if it has a star.
    pub fn star(&self, path: &std::path::Path) -> Option<icons::StarShape> {
        let shown = self.cfg.show_stars && self.user.starred.contains(path);
        shown.then_some(icons::StarShape::Star)
    }
    /// The first keys that run a command ("" if there are none).
    pub fn shortcut(&self, id: CommandId) -> String {
        shortcut_text(self.cfg, id)
    }
}

pub fn shortcut_text(cfg: &Config, id: CommandId) -> String {
    let keys = cfg.keymap.working_keys(id);
    keys.into_iter().next().unwrap_or_default()
}

/// Modal/popup surfaces. Only one is open at a time; Escape closes and returns focus to the panel.
pub enum Popup {
    GoTo(goto::GoToState),
    Palette(palette::PaletteState),
    Options(Box<options::OptionsState>),
    BatchRename(batch_rename::BatchRenameState),
    Convert(convert::Dialog),
    Dialog(dialogs::Dialog),
}

/// Payload for internal drag-and-drop of files (egui `dnd_set_drag_payload`).
#[derive(Clone, Debug)]
pub struct FileDrag {
    pub anchor_path: PathBuf,
    pub grab_fraction: egui::Vec2,
    pub from_tab: crate::workspace::TabId,
    pub paths: Vec<PathBuf>,
    pub from_panel: PanelId,
}

/// Destination and bounds of a tab chip at paint time.
#[derive(Clone)]
pub struct DropTab {
    pub panel: PanelId,
    pub tab: crate::workspace::TabId,
    pub rect: egui::Rect,
    pub location: PathBuf,
}

impl DropTab {
    pub fn destination(&self, ws: &crate::workspace::Workspace) -> Option<PathBuf> {
        ws.panel(self.panel)?
            .tabs
            .iter()
            .find(|t| t.id == self.tab && t.location == self.location)
            .map(|t| t.location.clone())
    }
}

#[test]
fn navigated_tab_rejects_drop_on_old_chip() {
    let mut ws = crate::workspace::Workspace::new("/a".into(), Default::default());
    let chip = DropTab {
        panel: ws.focused,
        tab: ws.tab().id,
        rect: egui::Rect::ZERO,
        location: ws.tab().location.clone(),
    };
    assert_eq!(chip.destination(&ws), Some("/a".into()));
    ws.tab_mut().location = "/b".into();
    assert_eq!(chip.destination(&ws), None);
}

/// Visible tab chips recorded by the last paint pass.
pub fn drop_tab_id() -> egui::Id {
    egui::Id::new("filespace_tab_under_pointer")
}

/// egui temp-memory key holding a panel's on-screen rect (set by `workspace_view`).
pub fn panel_rect_id(panel: PanelId) -> egui::Id {
    egui::Id::new(("filespace_panel_rect", panel))
}

/// Payload for dragging a tab (egui `dnd_set_drag_payload`).
#[derive(Clone, Copy, Debug)]
pub struct TabDrag {
    pub panel: PanelId,
    pub index: usize,
}

#[cfg(test)]
mod font_tests {
    #[test]
    fn system_fonts_load_when_present() {
        // only meaningful where fontconfig knows the family; must never panic
        for (fam, bold) in [
            ("Adwaita Sans", false),
            ("Adwaita Sans", true),
            ("Adwaita Mono", false),
            ("DejaVu Sans", true),
        ] {
            if let Some(d) = super::load_system_font(fam, bold) {
                assert!(d.index < 0x10000);
                eprintln!(
                    "{fam} bold={bold}: index {} axes {:?} coords {:?}",
                    d.index,
                    d.variation_axes()
                        .iter()
                        .map(|a| (a.tag.to_string(), a.default))
                        .collect::<Vec<_>>(),
                    d.tweak.coords
                );
            }
        }
        assert!(super::load_system_font("No Such Font Family", false).is_none());
        assert!(!super::sfnt_ok(b"garbage", 0));
    }

    /// The system font must not cover Phosphor's Private Use Area code points (Adwaita Sans
    /// maps some), while ordinary text still resolves to it.
    #[test]
    fn system_font_leaves_icons_to_phosphor() {
        use egui::FontFamily;
        let Some(data) = super::load_system_font("Adwaita Sans", false) else {
            return;
        };
        let mut fonts = egui::FontDefinitions::empty();
        fonts
            .font_data
            .insert("t".into(), std::sync::Arc::new(data));
        egui_phosphor::add_font_bytes_as_family(
            &mut fonts,
            "phosphor",
            egui_phosphor::Variant::Regular.font_bytes(),
        );
        fonts.families.insert(
            FontFamily::Proportional,
            vec!["t".into(), "phosphor".into()],
        );
        fonts
            .families
            .insert(FontFamily::Name("t-only".into()), vec!["t".into()]);
        let ctx = egui::Context::default();
        ctx.set_fonts(fonts);
        for _ in 0..2 {
            let mut out = ctx.run_ui(Default::default(), |_| {});
            out.textures_delta.clear();
        }
        let chain = egui::FontId::proportional(20.0);
        let icon_only = egui::FontId::new(20.0, FontFamily::Name("phosphor".into()));
        let text_only = egui::FontId::new(20.0, FontFamily::Name("t-only".into()));
        let icons = [
            egui_phosphor::regular::HARD_DRIVES,
            egui_phosphor::regular::HOUSE,
            egui_phosphor::regular::FOLDER,
        ];
        let (icon_w, text_w) = ctx.fonts_mut(|f| {
            let icon_w: Vec<(f32, f32)> = icons
                .iter()
                .map(|i| i.chars().next().unwrap())
                .map(|c| (f.glyph_width(&chain, c), f.glyph_width(&icon_only, c)))
                .collect();
            let text_w: Vec<(f32, f32)> = "Agé→"
                .chars()
                .map(|c| (f.glyph_width(&chain, c), f.glyph_width(&text_only, c)))
                .collect();
            (icon_w, text_w)
        });
        for (a, b) in icon_w.into_iter().chain(text_w) {
            assert_eq!(a, b);
        }
    }

    #[test]
    fn lazy_fallback_script_detection() {
        for ch in "Hello, world! 0123 éüñ".chars() {
            assert_eq!(super::script_lang_for_char(ch), None);
        }
        assert_eq!(super::script_lang_for_char('あ'), Some("ja"));
        assert_eq!(super::script_lang_for_char('漢'), Some("zh-cn"));
        assert_eq!(super::script_lang_for_char('한'), Some("ko"));
        assert_eq!(super::script_lang_for_char('م'), Some("ar"));
        assert_eq!(super::script_lang_for_char('ש'), Some("he"));
        assert_eq!(super::script_lang_for_char('ก'), Some("th"));
        assert_eq!(super::script_lang_for_char('अ'), Some("hi"));
        assert_eq!(super::script_lang_for_char('Ω'), Some("el"));
    }
}

pub mod audio_visual;
pub mod tracker_view;

pub mod model_preview;
