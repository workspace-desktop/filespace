//! Directory service (design doc 7.2 "Directory catalog", "Change monitor", "Metadata service").
//! Worker threads enumerate directories, stream flattened results, watch open folders with
//! inotify (`notify`), and compute recursive folder statistics. Results are generation-tagged;
//! the app drops results whose generation no longer matches the tab.

use crate::model::{DirStats, Listing};
use crate::workspace::TabId;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct LoadRequest {
    pub tab: TabId,
    pub generation: u64,
    pub path: PathBuf,
    /// Recursively list all descendants (flatten / search mode). Entries get `rel_parent` set.
    pub flatten: bool,
    pub show_hidden: bool,
    /// Directory names skipped during flatten (e.g. ".git").
    pub ignore: Vec<String>,
}

#[derive(Clone, Debug)]
pub enum DirEvent {
    /// A (possibly partial) listing for a tab. `listing.state` is Partial while a flatten scan continues.
    Listing { tab: TabId, generation: u64, path: PathBuf, listing: Listing },
    /// Children of a folder expanded in Tree view.
    TreeChildren { tab: TabId, dir: PathBuf, listing: Listing },
    /// A watched directory changed on disk (coalesced, ~150 ms debounce). Reload tabs showing it.
    Changed(PathBuf),
    /// Folder statistics updated (may be sent several times while counting; `done` at the end).
    Stats { dir: PathBuf, stats: DirStats },
}

pub struct DirService {
    _private: (),
}

impl DirService {
    /// `ctx` is used to `request_repaint()` when results arrive.
    pub fn new(ctx: egui::Context) -> DirService {
        let _ = ctx;
        DirService { _private: () }
    }

    /// Start enumerating. A newer request for the same tab cancels the older scan.
    pub fn load(&self, req: LoadRequest) {
        let _ = req;
    }

    /// Enumerate one folder for Tree view (non-recursive).
    pub fn load_children(&self, tab: TabId, dir: PathBuf, show_hidden: bool) {
        let _ = (tab, dir, show_hidden);
    }

    /// Make the set of watched directories equal to `dirs` (non-recursive watches).
    pub fn set_watched(&mut self, dirs: &HashSet<PathBuf>) {
        let _ = dirs;
    }

    /// Queue recursive size/count calculation for `dir` (deduplicated; cached until invalidated).
    pub fn request_stats(&self, dir: &Path) {
        let _ = dir;
    }

    /// Latest known stats for a directory.
    pub fn stats(&self, dir: &Path) -> Option<DirStats> {
        let _ = dir;
        None
    }

    /// Drop cached stats for `dir` and its ancestors (after file operations / changes).
    pub fn invalidate_stats(&self, dir: &Path) {
        let _ = dir;
    }

    /// Drain results produced since the last call. Called once per frame.
    pub fn poll(&mut self) -> Vec<DirEvent> {
        Vec::new()
    }
}
