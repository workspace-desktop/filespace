//! details view.

use crate::ui::Shared;
use crate::workspace::Tab;

pub fn show(ui: &mut egui::Ui, tab: &mut Tab, sh: &mut Shared, focused: bool) {
    let _ = (tab, sh, focused);
    ui.label("details view");
}
