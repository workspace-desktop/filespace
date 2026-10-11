//! Batch rename (design doc 6.7): an edit session separate from the filesystem operation.
//! Each entry has original + proposed name. Tools: find/replace (optional regex-free literal),
//! remove first/last N chars, insert text at position (start/end/before extension), case
//! (lower/UPPER/Title), trim whitespace, numbering token with padding/start/step, date tokens
//! (modified/created/now with format), unique id; extension protected unless "include
//! extension" is checked. Per-row editable names with live validation (fs::ops::validate_renames)
//! and status; text-edit undo/redo of the session. Commit emits Action::RenameMany.

use crate::ui::Shared;
use std::path::PathBuf;

pub struct BatchRenameState {
    /// (original path, proposed name)
    pub items: Vec<(PathBuf, String)>,
    pub just_opened: bool,
}

impl BatchRenameState {
    pub fn new(paths: Vec<PathBuf>) -> BatchRenameState {
        let items = paths
            .into_iter()
            .map(|p| {
                let n = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                (p, n)
            })
            .collect();
        BatchRenameState { items, just_opened: true }
    }
}

pub fn show(ctx: &egui::Context, state: &mut BatchRenameState, sh: &mut Shared) -> bool {
    let _ = (ctx, state, sh);
    false
}
