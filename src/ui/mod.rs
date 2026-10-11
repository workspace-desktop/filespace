//! egui front-end. UI code reads shared state through [`Shared`] and requests every change
//! to files/workspace structure by pushing an [`Action`]; the app executes actions after the
//! frame is drawn. Per-tab view state (cursor, selection, scroll, inline rename) is mutated
//! directly by the views since it is pure UI state.

pub mod assets;
pub mod batch_rename;
pub mod context_menu;
pub mod dialogs;
pub mod folder_preview;
pub mod goto;
pub mod icons;
pub mod inspector;
pub mod jobs;
pub mod options;
pub mod palette;
pub mod panel;
pub mod sidebar;
pub mod sysicons;
pub mod theme;
pub mod views;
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

/// Default fonts plus Phosphor icons: the regular variant as a fallback in every
/// proportional font, and the fill variant as the named family `phosphor-fill`.
/// System fallback fonts for other scripts (CJK, Thai, Devanagari, …) are located with
/// fontconfig and added in the background, so startup isn't delayed by large font files.
pub fn install_fonts(ctx: &egui::Context) {
    ctx.set_fonts(base_fonts());
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let extra = system_fallback_fonts();
        if extra.is_empty() {
            return;
        }
        let mut fonts = base_fonts();
        for (name, data) in extra {
            fonts.font_data.insert(name.clone(), std::sync::Arc::new(data));
            for fam in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                fonts.families.entry(fam).or_default().push(name.clone());
            }
        }
        ctx.set_fonts(fonts);
        ctx.request_repaint();
    });
}

fn base_fonts() -> egui::FontDefinitions {
    let mut fonts = egui::FontDefinitions::default();
    egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
    egui_phosphor::add_font_bytes_as_family(&mut fonts, "phosphor-fill", egui_phosphor::Variant::Fill.font_bytes());
    fonts
}

/// Ask fontconfig for the best font per script; returns (unique name, font data).
fn system_fallback_fonts() -> Vec<(String, egui::FontData)> {
    let mut seen: Vec<(String, u32)> = Vec::new();
    let mut out = Vec::new();
    for lang in ["ja", "ko", "zh-cn", "zh-tw", "ar", "he", "th", "hi", "bn", "ta", "el", "hy", "ka", "am"] {
        let Ok(o) = std::process::Command::new("fc-match")
            .args(["-f", "%{file}\t%{index}", &format!("sans-serif:lang={lang}")])
            .output()
        else {
            return out; // no fontconfig
        };
        let text = String::from_utf8_lossy(&o.stdout).into_owned();
        let Some((file, index)) = text.split_once('\t') else { continue };
        let index: u32 = index.trim().parse().unwrap_or(0);
        if file.is_empty() || seen.iter().any(|(f, i)| f == file && *i == index) {
            continue;
        }
        seen.push((file.to_string(), index));
        if let Ok(bytes) = std::fs::read(file) {
            let mut data = egui::FontData::from_owned(bytes);
            data.index = index;
            out.push((format!("system-fallback-{lang}"), data));
        }
    }
    out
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
    /// Display text of the first key binding of a command ("" if unbound).
    pub fn shortcut(&self, id: CommandId) -> String {
        shortcut_text(self.cfg, id)
    }
}

pub fn shortcut_text(cfg: &Config, id: CommandId) -> String {
    cfg.keymap.keys_for(id).first().cloned().unwrap_or_default()
}

/// Modal/popup surfaces. Only one is open at a time; Escape closes and returns focus to the panel.
pub enum Popup {
    GoTo(goto::GoToState),
    Palette(palette::PaletteState),
    Options(options::OptionsState),
    BatchRename(batch_rename::BatchRenameState),
    Dialog(dialogs::Dialog),
}

/// Payload for internal drag-and-drop of files (egui `dnd_set_drag_payload`).
#[derive(Clone, Debug)]
pub struct FileDrag {
    pub paths: Vec<PathBuf>,
    pub from_panel: PanelId,
}

/// egui temp-memory key holding a panel's on-screen rect (set by `workspace_view`).
pub fn panel_rect_id(panel: PanelId) -> egui::Id {
    egui::Id::new(("cockpit_panel_rect", panel))
}

/// Payload for dragging a tab (egui `dnd_set_drag_payload`).
#[derive(Clone, Copy, Debug)]
pub struct TabDrag {
    pub panel: PanelId,
    pub index: usize,
}
