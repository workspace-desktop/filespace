//! One panel: tab strip (drag to reorder/move/split, middle-click close, + button, tab menu),
//! location header (back/forward/up/history, breadcrumbs with compact mode, bookmark toggle,
//! panel menu), the active view, and the footer (filter box, expand toggle, type filter popup,
//! folder/file counts, selection size, zoom/view popup).

use crate::ui::Shared;
use crate::workspace::Panel;

pub fn show(ui: &mut egui::Ui, panel: &mut Panel, sh: &mut Shared, focused: bool) {
    let _ = (sh, focused);
    ui.label(panel.tab().location.display().to_string());
}
