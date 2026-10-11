//! Quick Access sidebar: Places (XDG dirs), Bookmarks (drag folders in, reorder, remove,
//! offline indicator), Drives (usage bars, eject), Recents (optional), Trash.

use crate::ui::Shared;
use crate::workspace::Workspace;

pub fn show(ui: &mut egui::Ui, sh: &mut Shared, ws: &Workspace) {
    let _ = (sh, ws);
    ui.label("Quick Access");
}
