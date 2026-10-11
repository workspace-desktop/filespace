//! Context menus. Item menu: Open, Open With ▸, Open in New Tab/Split/Window, Cut, Copy,
//! Paste, Copy As Path, Rename / Batch Rename, Duplicate, Create Link, Move to Trash, Delete,
//! Compress? (no), Open Terminal Here, Bookmark, Properties. Background menu: New Folder,
//! New Document ▸ (from ~/Templates, Nautilus-style: subfolders as submenus, "Empty File",
//! and "Open Templates Folder" when empty), Paste, Select All, View ▸, Sort ▸, Group ▸,
//! Refresh, Open Terminal Here, Properties. Tab menu: close/other/left/right, duplicate,
//! lock, open in split/window.

use crate::ui::Shared;
use crate::workspace::{PanelId, Tab};

pub fn item_menu(ui: &mut egui::Ui, sh: &mut Shared, tab: &Tab) {
    let _ = (sh, tab);
    ui.label("item");
}

pub fn background_menu(ui: &mut egui::Ui, sh: &mut Shared, tab: &Tab) {
    let _ = (sh, tab);
    ui.label("background");
}

/// "New Document" submenu contents (also used by the palette's New Document command popup).
pub fn templates_menu(ui: &mut egui::Ui, sh: &mut Shared, dir: &std::path::Path) {
    let _ = (sh, dir);
    ui.label("templates");
}

pub fn tab_menu(ui: &mut egui::Ui, sh: &mut Shared, panel: PanelId, index: usize, tab_count: usize) {
    let _ = (sh, panel, index, tab_count);
    ui.label("tab");
}
