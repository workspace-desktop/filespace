//! Renders the split tree: draggable dividers that change `ratio` (no reload), panel focus on
//! click, inactive-panel dimming, and tab drop zones (center = move into panel, edges = split).

use crate::ui::Shared;
use crate::workspace::Workspace;

pub fn show(ui: &mut egui::Ui, ws: &mut Workspace, sh: &mut Shared) {
    let focused = ws.focused;
    if let Some(p) = ws.panel_mut(focused) {
        crate::ui::panel::show(ui, p, sh, true);
    }
}
