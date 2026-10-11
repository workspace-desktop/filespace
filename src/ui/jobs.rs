//! File-operation progress overlay (bottom-right) and conflict resolution dialog.

use crate::fs::ops::OpService;
use crate::ui::Theme;

pub fn show(ctx: &egui::Context, ops: &mut OpService, theme: &Theme) {
    let _ = (ctx, ops, theme);
}
