//! egui front-end. UI code reads shared state through [`Shared`] and requests every change
//! to files/workspace structure by pushing an [`Action`]; the app executes actions after the
//! frame is drawn. Per-tab view state (cursor, selection, scroll, inline rename) is mutated
//! directly by the views since it is pure UI state.

pub mod assets;
pub mod batch_rename;
pub mod context_menu;
pub mod dialogs;
pub mod goto;
pub mod icons;
pub mod inspector;
pub mod jobs;
pub mod options;
pub mod palette;
pub mod panel;
pub mod sidebar;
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
pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
    egui_phosphor::add_font_bytes_as_family(&mut fonts, "phosphor-fill", egui_phosphor::Variant::Fill.font_bytes());
    ctx.set_fonts(fonts);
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

/// Payload for dragging a tab (egui `dnd_set_drag_payload`).
#[derive(Clone, Copy, Debug)]
pub struct TabDrag {
    pub panel: PanelId,
    pub index: usize,
}
