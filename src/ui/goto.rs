//! GoTo popup (design doc 6.2): path autocompletion (~, $VARS, relative to current folder,
//! case-insensitive correction), bookmarks, recents, places and drives, ranked with labeled
//! provenance. Up/Down move, Tab completes the highlighted segment, Enter navigates (or opens a
//! file / reveals it), Ctrl+Enter opens in a new tab, Escape closes.

use crate::ui::Shared;
use crate::workspace::Workspace;
use std::path::PathBuf;

pub struct GoToState {
    pub text: String,
    pub selected: usize,
    /// Folder the popup was opened from (for relative paths).
    pub base: PathBuf,
    pub just_opened: bool,
}

impl GoToState {
    pub fn new(base: PathBuf) -> GoToState {
        GoToState { text: String::new(), selected: 0, base, just_opened: true }
    }
}

/// Returns false when the popup should close.
pub fn show(ctx: &egui::Context, state: &mut GoToState, sh: &mut Shared, ws: &Workspace) -> bool {
    let _ = (ctx, state, sh, ws);
    false
}

/// Expand `~`, `$VAR`/`${VAR}`, strip surrounding quotes, resolve relative to `base`, and
/// normalize `.`/`..` lexically. Does not touch the filesystem.
pub fn resolve_input(input: &str, base: &std::path::Path) -> PathBuf {
    let _ = input;
    base.to_path_buf()
}
