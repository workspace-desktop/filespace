//! Inspector (design doc 6.6): follows the focused panel's cursor unless pinned. Previews
//! images (fit / 1:1, zoom + pan, checkerboard for alpha, overview), text (bounded read,
//! line-ending aware, virtualized), folders (child listing), plus a properties table.

use crate::ui::Shared;
use crate::workspace::Workspace;
use std::path::PathBuf;

#[derive(Default)]
pub struct InspectorState {
    pub pinned: Option<PathBuf>,
    pub zoom: f32,
    pub pan: egui::Vec2,
    /// Fit-to-panel mode (false = manual zoom / 1:1).
    pub fit: bool,
    pub show_properties: bool,
}

pub fn show(ui: &mut egui::Ui, state: &mut InspectorState, sh: &mut Shared, ws: &Workspace) {
    let _ = (state, sh, ws);
    ui.label("Inspector");
}
