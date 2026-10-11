//! Command palette (design doc 6.9): fuzzy search over command labels, descriptions, and
//! categories and key bindings; shows the shortcut, favorites first (star toggle), disabled
//! commands greyed with the reason. Enter runs; Escape closes.

use crate::ui::Shared;
use crate::workspace::Workspace;

pub struct PaletteState {
    pub text: String,
    pub selected: usize,
    pub just_opened: bool,
}

impl Default for PaletteState {
    fn default() -> Self {
        PaletteState { text: String::new(), selected: 0, just_opened: true }
    }
}

pub fn show(ctx: &egui::Context, state: &mut PaletteState, sh: &mut Shared, ws: &Workspace) -> bool {
    let _ = (ctx, state, sh, ws);
    false
}
