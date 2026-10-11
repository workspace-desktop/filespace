//! Small modal dialogs.

use crate::commands::Action;
use crate::ui::Shared;
use crate::workspace::Workspace;
use std::path::PathBuf;

pub enum PromptKind {
    NewFolder { dir: PathBuf },
    NewFile { dir: PathBuf },
    SaveLayout,
}

pub enum Dialog {
    Confirm { title: String, message: String, then: Action },
    /// Single-line text prompt (new folder name, layout name…). Validates as you type.
    Prompt { title: String, text: String, kind: PromptKind, just_opened: bool },
    /// Properties of one or more items: name, location, type/mime, size (+ recursive stats for
    /// folders), counts, dates, permissions (rwx grid, editable via chmod), owner/group, link target.
    Properties { paths: Vec<PathBuf> },
    /// Choose an application for the given files (apps_for_mime + "show all").
    OpenWith { paths: Vec<PathBuf>, show_all: bool, filter: String },
    /// Search open and recently closed tabs.
    SearchTabs { text: String, selected: usize, just_opened: bool },
    /// Pick / delete saved layouts.
    Layouts { selected: usize },
    /// Pick a template to instantiate (palette "New Document").
    NewDocument { dir: PathBuf },
    /// Plain message with OK.
    Message { title: String, message: String },
}

/// Returns false when the dialog should close.
pub fn show(ctx: &egui::Context, dialog: &mut Dialog, sh: &mut Shared, ws: &Workspace) -> bool {
    let _ = (ctx, dialog, sh, ws);
    false
}
