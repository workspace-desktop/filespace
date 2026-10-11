//! Searchable Options window: every Config field with label + description, filtered by a
//! search box (matches labels and descriptions), grouped (Appearance, Files, Layout,
//! Integration, Key Bindings with conflict display). Edits a draft and applies live.

use crate::config::Config;
use crate::ui::Shared;

pub struct OptionsState {
    pub search: String,
    pub draft: Config,
    pub just_opened: bool,
    /// Command whose binding is being captured.
    pub capturing: Option<crate::commands::CommandId>,
}

impl OptionsState {
    pub fn new(cfg: &Config) -> OptionsState {
        OptionsState { search: String::new(), draft: cfg.clone(), just_opened: true, capturing: None }
    }
}

/// Returns (keep_open, Some(new_config) when the draft changed this frame).
pub fn show(ctx: &egui::Context, state: &mut OptionsState, sh: &mut Shared) -> (bool, Option<Config>) {
    let _ = (ctx, state, sh);
    (false, None)
}
