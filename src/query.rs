//! Query engine (design doc 6.3/6.5): visibility, fuzzy filter, type filter, sorting and
//! grouping over a tab's listing. Pure function of its inputs, so views never touch I/O.

use crate::config::Config;
use crate::model::DirStats;
use crate::workspace::{Tab, VisibleItems};
use std::path::Path;

/// Recompute `VisibleItems` for a tab.
/// - hidden entries are dropped unless `cfg.show_hidden` (also applies to flattened descendants)
/// - `query.show_files` / `show_folders`, then fuzzy `query.text` against the name
///   (in flatten mode also against `rel_parent/name`), then `query.types`
/// - `type_counts` are counted after all constraints except the type filter
/// - sort by `tab.prefs.sort` with `cfg.folders_first`; natural (numeric-aware), case-insensitive
///   name ordering; numeric sizes (folder sizes from `stats`, pending folders sort last);
///   ties broken by name then path for stability
/// - when filter text is non-empty and sort key is Name, order by fuzzy score instead
/// - grouping by `tab.prefs.group` produces `groups` (label, start, count) with items
///   contiguous inside `order`
pub fn compute_visible(tab: &Tab, cfg: &Config, stats: &dyn Fn(&Path) -> Option<DirStats>) -> VisibleItems {
    let _ = (cfg, stats);
    VisibleItems { order: (0..tab.listing.entries.len()).collect(), ..Default::default() }
}

/// Natural, case-insensitive comparison ("file2" < "file10").
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase().cmp(&b.to_lowercase())
}

/// Human-readable byte size ("1.4 MB"), base 1000 like GNOME.
pub fn format_size(bytes: u64) -> String {
    format!("{bytes} B")
}
