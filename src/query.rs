//! Query engine (design doc 6.3/6.5): visibility, fuzzy filter, type filter, sorting and
//! grouping over a tab's listing. Pure function of its inputs, so views never touch I/O.

use crate::config::Config;
use crate::fs::arrangements::{self, Arrangements};
use crate::fs::search::Fuzzy;
use crate::model::{DirStats, Entry, GroupBy, SortKey, SortSpec, ViewMode};
use crate::workspace::{Query, Tab, VisibleItems};
use rayon::prelude::*;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

/// Above this many entries filtering/sorting runs on the rayon pool.
const PAR_THRESHOLD: usize = 8_000;

/// Whether the files that match the filter best come first, instead of the order of their names.
/// (The tree keeps that order, so that files stay below their folder.)
pub fn best_match_first(tab: &Tab) -> bool {
    matches_first(tab, tab.prefs.sort.key)
}

/// The same, if the files were sorted by `key`.
pub fn matches_first(tab: &Tab, key: SortKey) -> bool {
    key == SortKey::Name && !tab.query.text.trim().is_empty() && !tab.tree_active()
}

/// The order after a click on the heading of `key`. That turns it around if the files are in this order already.
pub fn sorted_by(tab: &Tab, key: SortKey) -> SortSpec {
    let now = tab.prefs.sort;
    let ascending = if now.key != key {
        key.starts_ascending()
    } else if tab.free_active() || best_match_first(tab) {
        now.ascending
    } else {
        !now.ascending
    };
    SortSpec { key, ascending }
}

/// Sort the files by what was chosen. Freely placed icons flow from then on, but they stay where they
/// were put if they only flow because of a filter: without it, they are back there.
pub fn sort_by(tab: &mut Tab, sort: SortSpec) {
    tab.prefs.free_placement &= tab.free_requested() && arrangements::filtered(tab);
    tab.prefs.sort = sort;
}

/// What people are told while the best match comes first.
pub const BEST_MATCH_FIRST: &str = "The best match comes first while the filter has text";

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
///
/// Details:
/// - `type_counts` keys are "/" for folders, "" for files without extension, else the
///   lowercase extension; sorted by count (descending), then key.
/// - `n_dirs` / `n_files` count every item passing all filters (including items inside
///   collapsed groups).
/// - In the Details view, groups whose label is in `tab.collapsed_groups` keep their header with
///   the full count, but their items are omitted from `order` (so `start` may equal the next
///   group's `start`).
pub fn compute_visible(
    tab: &Tab,
    cfg: &Config,
    stats: &dyn Fn(&Path) -> Option<DirStats>,
    arrangements: &Arrangements,
) -> VisibleItems {
    let entries: &[Entry] = &tab.listing.entries;
    let q = &tab.query;
    let text = q.text.trim();
    let flatten = q.flatten;

    // 1. visibility + fuzzy filter -> (index, score)
    let filter_one = |fz: &mut Fuzzy, i: usize| -> Option<(usize, u32)> {
        let e = &entries[i];
        // (until the folder is read again after Expand, what was below it is still there)
        if !base_visible(e, cfg.show_hidden, q) || !flatten && is_from_below(e) {
            return None;
        }
        let score = if text.is_empty() {
            0
        } else {
            match_score(fz, text, e, flatten)?
        };
        Some((i, score))
    };
    // One matcher per fixed-size chunk: nucleo's Matcher owns a large scratch buffer, so
    // creating one per rayon split (map_init) dominated the cost on big folders.
    let matched: Vec<(usize, u32)> = if entries.len() > PAR_THRESHOLD {
        const CHUNK: usize = 8192;
        let chunks: Vec<Vec<(usize, u32)>> = (0..entries.len().div_ceil(CHUNK))
            .into_par_iter()
            .map(|c| {
                let mut fz = Fuzzy::default();
                (c * CHUNK..((c + 1) * CHUNK).min(entries.len()))
                    .filter_map(|i| filter_one(&mut fz, i))
                    .collect()
            })
            .collect();
        chunks.concat()
    } else {
        let mut fz = Fuzzy::default();
        (0..entries.len())
            .filter_map(|i| filter_one(&mut fz, i))
            .collect()
    };

    // 2. type counts (before the type filter)
    let mut counts: HashMap<String, usize> = HashMap::new();
    for &(i, _) in &matched {
        *counts.entry(type_key(&entries[i])).or_default() += 1;
    }
    let mut type_counts: Vec<(String, usize)> = counts.into_iter().collect();
    type_counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    // 3. type filter
    let matched: Vec<(usize, u32)> = match &q.types {
        Some(set) => matched
            .into_iter()
            .filter(|&(i, _)| set.contains(&type_key(&entries[i])))
            .collect(),
        None => matched,
    };
    let n_dirs = matched
        .iter()
        .filter(|&&(i, _)| entries[i].is_dir())
        .count();
    let n_files = matched.len() - n_dirs;

    // 4. group assignment
    // (where icons can't be placed, such as with a filter, they flow in the order that is chosen for that)
    let manual = tab.prefs.sort.key == SortKey::Manual || tab.free_active();
    // (the icons have no headings there, so nobody could open a group that is collapsed)
    let grouper = Grouper::new(if manual || tab.free_requested() {
        GroupBy::None
    } else {
        tab.prefs.group
    });
    let mut labels: Vec<(u32, String)> = Vec::new();
    let mut label_ids: HashMap<(u32, String), usize> = HashMap::new();
    let need_sizes = tab.prefs.sort.key == SortKey::Size;
    let mut items: Vec<Item> = matched
        .into_iter()
        .map(|(idx, score)| {
            let e = &entries[idx];
            let group = if grouper.by == GroupBy::None {
                0
            } else {
                let key = grouper.key(e);
                let n = label_ids.len();
                *label_ids.entry(key.clone()).or_insert_with(|| {
                    labels.push(key);
                    n
                })
            };
            let size = if need_sizes { size_key(e, stats) } else { None };
            Item {
                idx,
                group,
                score,
                size,
            }
        })
        .collect();
    // rank groups by (rank, label) and remap ids to their display position
    let mut group_order: Vec<usize> = (0..labels.len()).collect();
    group_order.sort_by(|&a, &b| {
        labels[a]
            .0
            .cmp(&labels[b].0)
            .then_with(|| natural_cmp(&labels[a].1, &labels[b].1))
    });
    let mut rank_of = vec![0usize; labels.len()];
    for (pos, &g) in group_order.iter().enumerate() {
        rank_of[g] = pos;
    }
    for it in &mut items {
        if !labels.is_empty() {
            it.group = rank_of[it.group];
        }
    }

    // 5. sort
    let by_score = best_match_first(tab);
    let spec = tab.prefs.sort;
    let ff = cfg.folders_first;
    let cmp = |a: &Item, b: &Item| {
        a.group
            .cmp(&b.group)
            .then_with(|| compare(entries, a, b, spec, ff, by_score))
    };
    let cacheable =
        !by_score && labels.is_empty() && spec.key != SortKey::Size && items.len() > PAR_THRESHOLD;
    if manual {
        manual_sort(&mut items, entries, &tab.location, tab, arrangements);
    } else if cacheable {
        // Big folder, plain sort: reuse the full sorted order of this listing (cached per
        // listing + sort spec) and keep only the matching items — a linear pass instead of
        // a 100k-element sort on every filter keystroke.
        let rank = sorted_rank(&tab.listing.entries, spec, ff);
        items.par_sort_unstable_by_key(|it| rank[it.idx]);
    } else if items.len() > PAR_THRESHOLD {
        items.par_sort_unstable_by(cmp);
    } else {
        items.sort_unstable_by(cmp);
    }

    // 6. order + group headers
    let mut order = Vec::with_capacity(items.len());
    let mut groups = Vec::new();
    if labels.is_empty() {
        order.extend(items.iter().map(|it| it.idx));
    } else {
        let mut k = 0;
        while k < items.len() {
            let g = items[k].group;
            let mut end = k;
            while end < items.len() && items[end].group == g {
                end += 1;
            }
            let label = labels[group_order[g]].1.clone();
            let collapsed = is_collapsed(tab, &label);
            groups.push((label, order.len(), end - k));
            if !collapsed {
                order.extend(items[k..end].iter().map(|it| it.idx));
            }
            k = end;
        }
    }

    VisibleItems {
        order,
        groups,
        type_counts,
        n_dirs,
        n_files,
    }
}

fn manual_sort(items: &mut [Item], entries: &[Entry], dir: &Path, tab: &Tab, store: &Arrangements) {
    if tab.free_active()
        && let Some(canvas) = &tab.canvas
    {
        items.sort_by_cached_key(|i| {
            let p = canvas.point(&entries[i.idx].path).unwrap_or_default();
            (p.1, p.0)
        });
        // Stable reading order for overlapping icons, independent of read_dir order.
        items
            .chunk_by_mut(|a, b| {
                canvas.point(&entries[a.idx].path) == canvas.point(&entries[b.idx].path)
            })
            .for_each(|group| {
                if group.len() > 1 {
                    group.sort_by(|a, b| {
                        natural_cmp(&entries[a.idx].name, &entries[b.idx].name)
                            .then_with(|| entries[a.idx].path.cmp(&entries[b.idx].path))
                    });
                }
            });
        return;
    }
    let ranks = if !tab.free_requested()
        && arrangements::unavailable(tab).is_none()
        && entries.len() <= arrangements::MAX_ITEMS
    {
        store.ranks(dir)
    } else {
        HashMap::new()
    };
    for item in items.iter_mut() {
        item.score = entries[item.idx]
            .path
            .file_name()
            .and_then(|n| ranks.get(Path::new(n)))
            .copied()
            .map_or(u32::MAX, |v| v as u32);
    }
    items.sort_unstable_by(|a, b| {
        a.score
            .cmp(&b.score)
            .then_with(|| natural_cmp(&entries[a.idx].name, &entries[b.idx].name))
            .then_with(|| entries[a.idx].path.cmp(&entries[b.idx].path))
    });
}

/// Rows of the inline Tree view (design doc 6.3), as `(depth, entry)` in display order: the
/// depth-first flattening of the root listing plus `tab.tree_children` for every folder in
/// `tab.tree_expanded`. Each level is sorted with the same comparator as `compute_visible`
/// (no grouping, no score ordering). Hidden/files/folders/type constraints apply at every
/// level; filter text matches names at any depth and keeps the ancestors of matches visible
/// (folders are also kept when they contain visible descendants). In flatten mode this just
/// returns the flat listing at depth 0 in `compute_visible` order.
pub fn tree_rows(
    tab: &Tab,
    cfg: &Config,
    stats: &dyn Fn(&Path) -> Option<DirStats>,
    arrangements: &Arrangements,
) -> Vec<(usize, Entry)> {
    if tab.query.flatten || tab.prefs.mode != ViewMode::Tree {
        let v = compute_visible(tab, cfg, stats, arrangements);
        return v
            .order
            .iter()
            .map(|&i| (0, tab.listing.entries[i].clone()))
            .collect();
    }
    let mut ctx = TreeCtx {
        arrangements,
        tab,
        cfg,
        stats,
        fz: Fuzzy::default(),
        text: tab.query.text.trim().to_string(),
        out: Vec::new(),
    };
    ctx.level(&tab.location, &tab.listing.entries, 0);
    ctx.out
}

/// Only in the Details view and with Expand: nobody could open a group that is collapsed without its heading.
pub fn can_collapse(tab: &Tab) -> bool {
    tab.query.flatten || tab.prefs.mode == ViewMode::Details
}

pub fn is_collapsed(tab: &Tab, group: &str) -> bool {
    can_collapse(tab) && tab.collapsed_groups.contains(group)
}

/// Whether Expand has found this in a folder below. (What is starred or recent has a whole path there.)
fn is_from_below(e: &Entry) -> bool {
    let parent = e.rel_parent.as_deref().unwrap_or_default();
    !parent.is_empty() && Path::new(parent).is_relative()
}

/// What the tree only shows for what is in it: folders that don't pass the filter themselves.
pub fn only_around(tab: &Tab) -> HashSet<&Path> {
    if !tab.tree_active() {
        return HashSet::new();
    }
    let (mut fz, text) = (Fuzzy::default(), tab.query.text.trim());
    let rows = tab.tree_rows.iter().map(|(_, e)| e);
    rows.filter(|e| !self_passes(&tab.query, &mut fz, text, e))
        .map(|e| e.path.as_path())
        .collect()
}

fn self_passes(q: &Query, fz: &mut Fuzzy, text: &str, e: &Entry) -> bool {
    if e.is_dir() && !q.show_folders || !e.is_dir() && !q.show_files {
        return false;
    }
    if let Some(t) = &q.types
        && !t.contains(&type_key(e))
    {
        return false;
    }
    text.is_empty() || fz.score(text, &e.name).is_some()
}

struct TreeCtx<'a> {
    arrangements: &'a Arrangements,
    tab: &'a Tab,
    cfg: &'a Config,
    stats: &'a dyn Fn(&Path) -> Option<DirStats>,
    fz: Fuzzy,
    text: String,
    out: Vec<(usize, Entry)>,
}

impl TreeCtx<'_> {
    /// Emit rows for one level; returns whether anything was emitted.
    fn level(&mut self, dir: &Path, entries: &[Entry], depth: usize) -> bool {
        if depth > 256 {
            return false;
        }
        let need_sizes = self.tab.prefs.sort.key == SortKey::Size;
        let mut items: Vec<Item> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| self.cfg.show_hidden || !e.hidden)
            // (see `compute_visible`)
            .filter(|(_, e)| !is_from_below(e))
            .map(|(idx, e)| Item {
                idx,
                group: 0,
                score: 0,
                size: if need_sizes {
                    size_key(e, self.stats)
                } else {
                    None
                },
            })
            .collect();
        let spec = self.tab.prefs.sort;
        let ff = self.cfg.folders_first;
        if spec.key == SortKey::Manual {
            manual_sort(&mut items, entries, dir, self.tab, self.arrangements);
        } else {
            items.sort_unstable_by(|a, b| compare(entries, a, b, spec, ff, false));
        }
        let mut any = false;
        for it in items {
            let e = &entries[it.idx];
            let passes = self_passes(&self.tab.query, &mut self.fz, &self.text, e);
            if e.is_dir() {
                let start = self.out.len();
                self.out.push((depth, e.clone()));
                let mut child_visible = false;
                if self.tab.tree_expanded.contains(&e.path)
                    && let Some(l) = self.tab.tree_children.get(&e.path)
                {
                    let children = l.entries.clone();
                    child_visible = self.level(&e.path, &children, depth + 1);
                }
                if passes || child_visible {
                    any = true;
                } else {
                    self.out.truncate(start);
                }
            } else if passes {
                self.out.push((depth, e.clone()));
                any = true;
            }
        }
        any
    }
}

/// Natural, case-insensitive comparison ("file2" < "file10").
/// Digit runs compare by numeric value (arbitrary length); other characters compare
/// case-insensitively. Fully equal strings are ordered by fewer leading zeros, then by a
/// case-sensitive byte comparison, so the result is a total order.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0usize, 0usize);
    let mut zeros_tiebreak = Ordering::Equal;
    while i < ab.len() && j < bb.len() {
        if ab[i].is_ascii_digit() && bb[j].is_ascii_digit() {
            let (si, sj) = (i, j);
            while i < ab.len() && ab[i].is_ascii_digit() {
                i += 1;
            }
            while j < bb.len() && bb[j].is_ascii_digit() {
                j += 1;
            }
            let da = a[si..i].trim_start_matches('0');
            let db = b[sj..j].trim_start_matches('0');
            let o = da.len().cmp(&db.len()).then_with(|| da.cmp(db));
            if o != Ordering::Equal {
                return o;
            }
            if zeros_tiebreak == Ordering::Equal {
                zeros_tiebreak = (i - si).cmp(&(j - sj));
            }
            continue;
        }
        let (ca, la) = next_char(a, i);
        let (cb, lb) = next_char(b, j);
        if ca != cb {
            let o = fold(ca).cmp(&fold(cb));
            if o != Ordering::Equal {
                return o;
            }
        }
        i += la;
        j += lb;
    }
    (ab.len() - i)
        .cmp(&(bb.len() - j))
        .then(zeros_tiebreak)
        .then_with(|| a.cmp(b))
}

#[inline]
fn next_char(s: &str, i: usize) -> (char, usize) {
    let b = s.as_bytes()[i];
    if b.is_ascii() {
        (b as char, 1)
    } else {
        let c = s[i..].chars().next().unwrap_or('\0');
        (c, c.len_utf8())
    }
}

#[inline]
fn fold(c: char) -> char {
    if c.is_ascii() {
        c.to_ascii_lowercase()
    } else {
        c.to_lowercase().next().unwrap_or(c)
    }
}

/// Human-readable byte size ("1.4 MB"), base 1000 like GNOME.
/// Below 1000 bytes: "999 B"; otherwise one decimal under 100 units ("1.4 MB", "12.0 KB")
/// and none above ("123 MB").
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["KB", "MB", "GB", "TB", "PB", "EB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64 / 1000.0;
    let mut u = 0;
    while v >= 999.5 && u + 1 < UNITS.len() {
        v /= 1000.0;
        u += 1;
    }
    if v < 99.95 {
        format!("{v:.1} {}", UNITS[u])
    } else {
        format!("{v:.0} {}", UNITS[u])
    }
}

// ---------------------------------------------------------------------------------------------

/// Position of every entry in the full sorted order of a listing, cached for the most
/// recent few (listing, sort spec) combinations. The cache holds a `Weak` to each listing,
/// which keeps its allocation reserved: a new listing can never reuse a cached address.
fn sorted_rank(listing: &Arc<Vec<Entry>>, spec: SortSpec, folders_first: bool) -> Arc<Vec<u32>> {
    type Key = (std::sync::Weak<Vec<Entry>>, SortKey, bool, bool);
    static CACHE: std::sync::Mutex<Vec<(Key, Arc<Vec<u32>>)>> = std::sync::Mutex::new(Vec::new());
    let entries: &[Entry] = listing;
    let key: Key = (
        Arc::downgrade(listing),
        spec.key,
        spec.ascending,
        folders_first,
    );
    let same = |a: &Key, b: &Key| a.0.ptr_eq(&b.0) && (a.1, a.2, a.3) == (b.1, b.2, b.3);
    if let Some(hit) = CACHE.lock().ok().and_then(|c| {
        c.iter()
            .find(|(k, _)| same(k, &key))
            .map(|(_, v)| v.clone())
    }) {
        return hit;
    }
    let mut all: Vec<Item> = (0..entries.len())
        .map(|idx| Item {
            idx,
            group: 0,
            score: 0,
            size: None,
        })
        .collect();
    all.par_sort_unstable_by(|a, b| compare(entries, a, b, spec, folders_first, false));
    let mut rank = vec![0u32; entries.len()];
    for (pos, it) in all.iter().enumerate() {
        rank[it.idx] = pos as u32;
    }
    let rank = Arc::new(rank);
    if let Ok(mut c) = CACHE.lock() {
        c.retain(|(k, _)| !same(k, &key));
        c.insert(0, (key, rank.clone()));
        c.truncate(6);
    }
    rank
}

#[derive(Clone, Copy)]
struct Item {
    idx: usize,
    group: usize,
    score: u32,
    size: Option<u64>,
}

/// Type key used by `Query::types` and `type_counts`: "/" folders, "" no extension, else ext.
pub fn type_key(e: &Entry) -> String {
    if e.is_dir() { "/".to_string() } else { e.ext() }
}

fn hidden_in_tree(e: &Entry) -> bool {
    // (what is in a folder that a crash left behind is only listed if the folder is)
    let hides = |c: &str| c.starts_with('.') && crate::fs::ops::temp_name_owner(c).is_none();
    e.hidden
        || e.rel_parent
            .as_deref()
            .is_some_and(|rp| rp.split('/').any(hides))
}

fn base_visible(e: &Entry, show_hidden: bool, q: &Query) -> bool {
    if !show_hidden && hidden_in_tree(e) {
        return false;
    }
    if e.is_dir() {
        q.show_folders
    } else {
        q.show_files
    }
}

fn match_score(fz: &mut Fuzzy, text: &str, e: &Entry, flatten: bool) -> Option<u32> {
    let by_name = fz.score(text, &e.name);
    let by_path = match (&e.rel_parent, flatten) {
        (Some(rp), true) if !rp.is_empty() => fz.score(text, &format!("{rp}/{}", e.name)),
        _ => None,
    };
    by_name.max(by_path)
}

fn size_key(e: &Entry, stats: &dyn Fn(&Path) -> Option<DirStats>) -> Option<u64> {
    if e.is_dir() {
        stats(&e.path).map(|s| s.bytes)
    } else {
        e.size
    }
}

/// `Some` before `None` regardless of direction; `Some` values ordered by `asc`.
fn opt_cmp<T: Ord>(a: Option<T>, b: Option<T>, asc: bool) -> Ordering {
    match (a, b) {
        (Some(x), Some(y)) => {
            if asc {
                x.cmp(&y)
            } else {
                y.cmp(&x)
            }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn dir_rank(e: &Entry) -> u8 {
    if e.is_dir() { 0 } else { 1 }
}

fn compare(
    entries: &[Entry],
    a: &Item,
    b: &Item,
    spec: SortSpec,
    folders_first: bool,
    by_score: bool,
) -> Ordering {
    let (ea, eb) = (&entries[a.idx], &entries[b.idx]);
    if folders_first {
        let o = dir_rank(ea).cmp(&dir_rank(eb));
        if o != Ordering::Equal {
            return o;
        }
    }
    let asc = spec.ascending;
    let dir = |o: Ordering| if asc { o } else { o.reverse() };
    let primary = if by_score {
        b.score.cmp(&a.score)
    } else {
        match spec.key {
            SortKey::Name | SortKey::Manual => dir(natural_cmp(&ea.name, &eb.name)),
            SortKey::Size => opt_cmp(a.size, b.size, asc),
            SortKey::Activity => opt_cmp(
                crate::fs::recent::activity(ea),
                crate::fs::recent::activity(eb),
                asc,
            ),
            SortKey::Modified => opt_cmp(ea.modified, eb.modified, asc),
            SortKey::Created => opt_cmp(ea.created, eb.created, asc),
            SortKey::Type => dir(dir_rank(ea)
                .cmp(&dir_rank(eb))
                .then_with(|| ea.ext().cmp(&eb.ext()))),
        }
    };
    primary
        .then_with(|| {
            let n = natural_cmp(&ea.name, &eb.name);
            if spec.key == SortKey::Name && !by_score {
                dir(n)
            } else {
                n
            }
        })
        .then_with(|| natural_cmp(&ea.path.to_string_lossy(), &eb.path.to_string_lossy()))
        .then(a.idx.cmp(&b.idx))
}

struct Grouper {
    by: GroupBy,
    today: chrono::NaiveDate,
}

impl Grouper {
    fn new(by: GroupBy) -> Grouper {
        Grouper {
            by,
            today: chrono::Local::now().date_naive(),
        }
    }

    /// (rank, label): groups are displayed by rank, then naturally by label.
    fn key(&self, e: &Entry) -> (u32, String) {
        match self.by {
            GroupBy::None => (0, String::new()),
            GroupBy::Type => type_group(e),
            GroupBy::Modified => {
                let (r, l) = modified_group(e.modified, self.today);
                (r, l.to_string())
            }
            GroupBy::Size => {
                let (r, l) = size_group(e);
                (r, l.to_string())
            }
        }
    }
}

fn type_group(e: &Entry) -> (u32, String) {
    if e.is_dir() {
        return (0, "Folders".into());
    }
    let ext = e.ext();
    if ext.is_empty() {
        (2, "No extension".into())
    } else {
        (1, ext.to_uppercase())
    }
}

/// Date bucket relative to `today` (local time). Future dates count as "Today".
pub fn modified_group(t: Option<SystemTime>, today: chrono::NaiveDate) -> (u32, &'static str) {
    use chrono::Datelike;
    let Some(t) = t else { return (6, "Unknown") };
    let d = chrono::DateTime::<chrono::Local>::from(t).date_naive();
    if d >= today {
        return (0, "Today");
    }
    if Some(d) == today.pred_opt() {
        return (1, "Yesterday");
    }
    let week_start = today - chrono::Days::new(today.weekday().num_days_from_monday() as u64);
    if d >= week_start {
        (2, "Earlier this week")
    } else if d.year() == today.year() && d.month() == today.month() {
        (3, "Earlier this month")
    } else if d.year() == today.year() {
        (4, "Earlier this year")
    } else {
        (5, "Older")
    }
}

fn size_group(e: &Entry) -> (u32, &'static str) {
    if e.is_dir() {
        return (0, "Folders");
    }
    match e.size.unwrap_or(0) {
        0 => (1, "Empty (0 B)"),
        s if s < 16_000 => (2, "Tiny (< 16 KB)"),
        s if s < 1_000_000 => (3, "Small (< 1 MB)"),
        s if s < 128_000_000 => (4, "Medium (< 128 MB)"),
        s if s < 1_000_000_000 => (5, "Large (< 1 GB)"),
        _ => (6, "Huge (≥ 1 GB)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EntryKind, Listing, ScanState, ViewPrefs};
    use std::collections::BTreeSet;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    fn ent(name: &str, kind: EntryKind, size: u64) -> Entry {
        Entry {
            path: PathBuf::from("/r").join(name),
            name: name.to_string(),
            kind,
            size: if kind == EntryKind::Dir {
                None
            } else {
                Some(size)
            },
            modified: None,
            created: None,
            accessed: None,
            mode: 0o644,
            uid: 0,
            gid: 0,
            dev_ino: (0, 0),
            hidden: name.starts_with('.'),
            is_symlink: false,
            link_target: None,
            rel_parent: None,
        }
    }
    fn file(name: &str, size: u64) -> Entry {
        ent(name, EntryKind::File, size)
    }
    fn dir(name: &str) -> Entry {
        ent(name, EntryKind::Dir, 0)
    }

    #[test]
    fn sorted_rank_is_per_listing_not_per_address() {
        let spec = SortSpec {
            key: SortKey::Name,
            ascending: true,
        };
        let a = Arc::new(vec![file("b", 1), file("a", 1)]);
        assert_eq!(*sorted_rank(&a, spec, false), vec![1, 0]);
        drop(a);
        // same length, freed predecessor: must not get the cached order
        let b = Arc::new(vec![file("a", 1), file("b", 1)]);
        assert_eq!(*sorted_rank(&b, spec, false), vec![0, 1]);
    }

    fn tab_with(entries: Vec<Entry>) -> Tab {
        let mut t = Tab::new(PathBuf::from("/r"), ViewPrefs::default());
        t.listing = Listing {
            entries: Arc::new(entries),
            state: ScanState::Done,
            error_count: 0,
        };
        t
    }

    fn names(t: &Tab, v: &VisibleItems) -> Vec<String> {
        v.order
            .iter()
            .map(|&i| t.listing.entries[i].name.clone())
            .collect()
    }

    fn no_stats(_: &Path) -> Option<DirStats> {
        None
    }

    fn run(t: &Tab, cfg: &Config) -> Vec<String> {
        names(t, &compute_visible(t, cfg, &no_stats, &Default::default()))
    }

    #[test]
    fn manual_order_respects_folder_slots_and_survives_filtered_fallback() {
        let mut tab = tab_with(vec![dir("zinc"), file("zebra", 1), file("zoom", 2)]);
        tab.prefs.sort = SortSpec {
            key: SortKey::Manual,
            ascending: false,
        };
        tab.prefs.group = GroupBy::Type;
        let mut store = Arrangements::default();
        let cfg = Config {
            folders_first: true,
            ..Default::default()
        };
        let visible = |tab: &Tab, store: &Arrangements| {
            names(tab, &compute_visible(tab, &cfg, &no_stats, store))
        };
        assert_eq!(visible(&tab, &store), ["zebra", "zinc", "zoom"]);
        store.reorder(
            &tab.location,
            &tab.listing.entries,
            &[tab.location.join("zoom")],
            Some(&tab.location.join("zebra")),
        );
        assert_eq!(visible(&tab, &store), ["zoom", "zebra", "zinc"]);
        tab.query.text = "z".into();
        assert_eq!(visible(&tab, &store), ["zebra", "zinc", "zoom"]);
        tab.query.text.clear();
        assert_eq!(visible(&tab, &store), ["zoom", "zebra", "zinc"]);
        tab.location = crate::fs::starred::location();
        assert!(arrangements::unavailable(&tab).is_some());
        assert_eq!(visible(&tab, &store), ["zebra", "zinc", "zoom"]);
    }

    #[test]
    fn free_grid_ranges_and_type_selection_follow_reading_order_after_filtering() {
        use crate::fs::canvas::{Canvas, Point};
        let mut tab = tab_with(vec![file("alpha", 2), file("alpine", 3), dir("zulu")]);
        tab.prefs.mode = ViewMode::Grid;
        tab.prefs.sort.key = SortKey::Size;
        tab.prefs.free_placement = true;
        let mut canvas = Canvas::empty(5, 1.0);
        canvas.points.extend([
            ("zulu".into(), Point(0, 0)),
            ("alpine".into(), Point(256, 0)),
            ("alpha".into(), Point(0, 256)),
        ]);
        tab.canvas = Some(Arc::new(canvas));
        let visible =
            |t: &Tab| compute_visible(t, &Config::default(), &no_stats, &Arrangements::default());
        tab.visible = visible(&tab);
        assert_eq!(names(&tab, &tab.visible), ["zulu", "alpine", "alpha"]);
        let t = std::time::Instant::now();
        tab.select_prefix("a", t);
        assert_eq!(tab.cursor, Some("/r/alpine".into()));
        tab.select_prefix("a", t + Duration::from_millis(100));
        assert_eq!(tab.cursor, Some("/r/alpha".into()));
        tab.query.text = "al".into();
        assert_eq!(names(&tab, &visible(&tab)), ["alpha", "alpine"]);
        tab.query.text.clear();
        assert_eq!(names(&tab, &visible(&tab)), ["zulu", "alpine", "alpha"]);
    }

    #[test]
    fn natural_order() {
        let mut v = vec![
            "file10", "file2", "File1", "file02", "a", "B", "file1b", "file1a",
        ];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            v,
            vec![
                "a", "B", "File1", "file1a", "file1b", "file2", "file02", "file10"
            ]
        );
        assert_eq!(
            natural_cmp("x99999999999999999999999", "x100000000000000000000000"),
            Ordering::Less
        );
        assert_eq!(natural_cmp("abc", "abc"), Ordering::Equal);
        assert_eq!(natural_cmp("abc", "abcd"), Ordering::Less);
        assert_ne!(natural_cmp("abc", "ABC"), Ordering::Equal);
        assert_eq!(natural_cmp("Äpfel", "äpfel2"), Ordering::Less);
        assert_eq!(natural_cmp("img 9.png", "img 10.png"), Ordering::Less);
    }

    #[test]
    fn sizes_format() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(999), "999 B");
        assert_eq!(format_size(1000), "1.0 KB");
        assert_eq!(format_size(1_400_000), "1.4 MB");
        assert_eq!(format_size(123_456_789), "123 MB");
        assert_eq!(format_size(999_999), "1.0 MB");
        assert_eq!(format_size(5_000_000_000_000), "5.0 TB");
        assert_eq!(format_size(u64::MAX), "18.4 EB");
    }

    #[test]
    fn name_sort_folders_first_and_hidden() {
        let t = tab_with(vec![
            file("b.txt", 1),
            dir("zdir"),
            file("a10.txt", 1),
            file("a9.txt", 1),
            dir("Adir"),
            file(".hid", 1),
        ]);
        let mut cfg = Config::default();
        assert_eq!(
            run(&t, &cfg),
            vec!["Adir", "zdir", "a9.txt", "a10.txt", "b.txt"]
        );
        cfg.folders_first = false;
        assert_eq!(
            run(&t, &cfg),
            vec!["a9.txt", "a10.txt", "Adir", "b.txt", "zdir"]
        );
        cfg.show_hidden = true;
        assert_eq!(run(&t, &cfg)[0], ".hid");
    }

    #[test]
    fn descending_and_size_sort() {
        let mut t = tab_with(vec![
            file("a", 5),
            file("b", 50),
            file("c", 5),
            dir("d1"),
            dir("d2"),
            dir("d3"),
        ]);
        let cfg = Config::default();
        t.prefs.sort = SortSpec {
            key: SortKey::Name,
            ascending: false,
        };
        assert_eq!(run(&t, &cfg), vec!["d3", "d2", "d1", "c", "b", "a"]);
        t.prefs.sort = SortSpec {
            key: SortKey::Size,
            ascending: false,
        };
        let stats = |p: &Path| -> Option<DirStats> {
            match p.file_name()?.to_str()? {
                "d1" => Some(DirStats {
                    bytes: 10,
                    ..Default::default()
                }),
                "d3" => Some(DirStats {
                    bytes: 99,
                    done: true,
                    ..Default::default()
                }),
                _ => None,
            }
        };
        let v = compute_visible(&t, &cfg, &stats, &Default::default());
        // pending folder (d2) sorts last among folders; equal sizes tie-break by name
        assert_eq!(names(&t, &v), vec!["d3", "d1", "d2", "b", "a", "c"]);
        t.prefs.sort.ascending = true;
        let v = compute_visible(&t, &cfg, &stats, &Default::default());
        assert_eq!(names(&t, &v), vec!["d1", "d3", "d2", "a", "c", "b"]);
    }

    #[test]
    fn a_click_turns_only_an_order_around_that_is_there() {
        let mut t = tab_with(vec![file("a", 0)]);
        let ascending = |t: &Tab, key| {
            let sort = sorted_by(t, key);
            assert_eq!(sort.key, key);
            sort.ascending
        };
        assert!(!ascending(&t, SortKey::Name));
        assert!(!ascending(&t, SortKey::Size));
        assert!(ascending(&t, SortKey::Type));
        t.query.text = "a".into();
        assert!(ascending(&t, SortKey::Name));
        t.prefs.sort.ascending = false;
        assert!(!ascending(&t, SortKey::Name));
        t.query.text.clear();
        assert!(ascending(&t, SortKey::Name));
        t.prefs.mode = ViewMode::Grid;
        t.prefs.free_placement = true;
        assert!(!ascending(&t, SortKey::Name));
    }

    /// The tree isn't sorted by how well a file matches.
    #[test]
    fn a_click_turns_the_filtered_tree_around() {
        let mut t = tab_with(vec![file("ba", 0), file("a", 0), file("ab", 0)]);
        t.prefs.mode = ViewMode::Tree;
        t.query.text = "a".into();
        let shown = |t: &Tab| {
            let (cfg, store) = (Config::default(), Arrangements::default());
            let rows = tree_rows(t, &cfg, &no_stats, &store);
            rows.into_iter().map(|(_, e)| e.name).collect::<Vec<_>>()
        };
        assert_eq!(shown(&t), ["a", "ab", "ba"]);
        t.prefs.sort = sorted_by(&t, SortKey::Name);
        assert_eq!(shown(&t), ["ba", "ab", "a"]);
        t.query.flatten = true;
        assert!(best_match_first(&t));
    }

    /// Without a filter, the icons are where they were put.
    #[test]
    fn free_icons_are_sorted_while_they_flow() {
        let mut t = tab_with(vec![file("ab", 1), file("b", 3), file("b2", 2)]);
        t.prefs.mode = ViewMode::Grid;
        t.prefs.free_placement = true;
        t.prefs.sort.key = SortKey::Size;
        t.prefs.sort.ascending = false;
        let shown = |t: &Tab| {
            let (cfg, store) = (Config::default(), Arrangements::default());
            names(t, &compute_visible(t, &cfg, &no_stats, &store))
        };
        assert!(t.free_active());
        assert_eq!(shown(&t), ["ab", "b", "b2"]);
        t.query.text = "b".into();
        assert_eq!(shown(&t), ["b", "b2", "ab"]);
        // A group that was collapsed in another view hides nothing.
        t.prefs.group = GroupBy::Size;
        let (cfg, store) = (Config::default(), Arrangements::default());
        t.prefs.mode = ViewMode::Details;
        let groups = compute_visible(&t, &cfg, &no_stats, &store).groups;
        t.collapsed_groups = groups.into_iter().map(|(label, ..)| label).collect();
        assert!(shown(&t).is_empty());
        t.prefs.mode = ViewMode::Grid;
        assert_eq!(shown(&t), ["b", "b2", "ab"]);
        t.prefs.sort.key = SortKey::Name;
        assert_eq!(shown(&t)[2], "ab");
    }

    #[test]
    fn modified_sort_unknown_last() {
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let mut a = file("a", 0);
        a.modified = Some(base);
        let mut b = file("b", 0);
        b.modified = Some(base + Duration::from_secs(10));
        let c = file("c", 0);
        let mut t = tab_with(vec![c, b, a]);
        t.prefs.sort = SortSpec {
            key: SortKey::Modified,
            ascending: true,
        };
        let cfg = Config::default();
        assert_eq!(run(&t, &cfg), vec!["a", "b", "c"]);
        t.prefs.sort.ascending = false;
        assert_eq!(run(&t, &cfg), vec!["b", "a", "c"]);
    }

    #[test]
    fn type_sort() {
        let mut t = tab_with(vec![
            file("z.png", 0),
            file("a.txt", 0),
            file("b.png", 0),
            file("noext", 0),
            dir("d"),
        ]);
        t.prefs.sort = SortSpec {
            key: SortKey::Type,
            ascending: true,
        };
        let cfg = Config {
            folders_first: false,
            ..Config::default()
        };
        assert_eq!(run(&t, &cfg), vec!["d", "noext", "b.png", "z.png", "a.txt"]);
    }

    #[test]
    fn files_folders_toggles_and_type_counts() {
        let mut t = tab_with(vec![
            file("a.png", 0),
            file("b.PNG", 0),
            file("c.txt", 0),
            file("Makefile", 0),
            dir("src"),
            file(".x.png", 0),
        ]);
        let cfg = Config::default();
        let v = compute_visible(&t, &cfg, &no_stats, &Default::default());
        assert_eq!(v.n_dirs, 1);
        assert_eq!(v.n_files, 4);
        assert_eq!(
            v.type_counts,
            vec![
                ("png".to_string(), 2),
                ("".to_string(), 1),
                ("/".to_string(), 1),
                ("txt".to_string(), 1)
            ]
        );
        // type filter does not change counts
        t.query.types = Some(BTreeSet::from(["png".to_string(), "/".to_string()]));
        let v = compute_visible(&t, &cfg, &no_stats, &Default::default());
        assert_eq!(names(&t, &v), vec!["src", "a.png", "b.PNG"]);
        assert_eq!(v.type_counts.len(), 4);
        t.query.types = None;
        t.query.show_folders = false;
        assert_eq!(run(&t, &cfg), vec!["a.png", "b.PNG", "c.txt", "Makefile"]);
        t.query.show_folders = true;
        t.query.show_files = false;
        let v = compute_visible(&t, &cfg, &no_stats, &Default::default());
        assert_eq!(names(&t, &v), vec!["src"]);
        assert_eq!(v.type_counts, vec![("/".to_string(), 1)]);
    }

    #[test]
    fn fuzzy_filter_orders_by_score() {
        let mut t = tab_with(vec![
            file("my_animation.rs", 0),
            file("main.rs", 0),
            file("lib.rs", 0),
            dir("maintenance"),
        ]);
        let cfg = Config::default();
        t.query.text = "main".into();
        let got = run(&t, &cfg);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], "maintenance"); // folders first still applies
        assert_eq!(got[1], "main.rs");
        assert!(!got.contains(&"lib.rs".to_string()));
        // non-name sort keeps the sort key, filter only
        t.prefs.sort = SortSpec {
            key: SortKey::Name,
            ascending: true,
        };
        t.query.text = "zzz".into();
        assert!(run(&t, &cfg).is_empty());
    }

    /// It stays in the listing until the folder is read again. What is starred or recent has a whole path as its place.
    #[test]
    fn what_expand_has_found_below_is_only_shown_with_it() {
        let places = [
            ("a", None),
            ("b", Some("")),
            ("c", Some("x")),
            ("d", Some("/x")),
        ];
        let all = places.map(|(name, place)| {
            let mut entry = file(name, 0);
            entry.rel_parent = place.map(str::to_owned);
            entry
        });
        let (mut t, cfg) = (tab_with(all.into()), Config::default());
        for mode in [
            ViewMode::Details,
            ViewMode::Grid,
            ViewMode::Columns,
            ViewMode::Tree,
        ] {
            t.prefs.mode = mode;
            for (flatten, shown) in [(true, &["a", "b", "c", "d"][..]), (false, &["a", "b", "d"])] {
                t.query.flatten = flatten;
                let v = compute_visible(&t, &cfg, &no_stats, &Default::default());
                assert_eq!(names(&t, &v), shown, "{mode:?}");
                assert_eq!(v.n_files, shown.len(), "{mode:?}");
                let rows = tree_rows(&t, &cfg, &no_stats, &Default::default());
                let rows: Vec<_> = rows.iter().map(|(_, e)| &e.name).collect();
                assert_eq!(rows, shown, "{mode:?}");
            }
        }
    }

    #[test]
    fn flatten_matches_rel_parent_and_hides_hidden_ancestors() {
        let mut a = file("notes.txt", 0);
        a.rel_parent = Some("projects/filespace".into());
        a.path = "/r/projects/filespace/notes.txt".into();
        let mut b = file("notes.txt", 0);
        b.rel_parent = Some("other".into());
        b.path = "/r/other/notes.txt".into();
        let mut c = file("config", 0);
        c.rel_parent = Some(".cache/x".into());
        c.path = "/r/.cache/x/config".into();
        let mut left_behind = file("photo", 0);
        left_behind.rel_parent = Some("x/.photos.filespace-12-3".into());
        let mut t = tab_with(vec![a, b, c, left_behind]);
        t.query.flatten = true;
        let mut cfg = Config::default();
        let v = compute_visible(&t, &cfg, &no_stats, &Default::default());
        assert_eq!(v.order.len(), 3);
        t.query.text = "filespace notes".into();
        let v = compute_visible(&t, &cfg, &no_stats, &Default::default());
        assert_eq!(v.order.len(), 1);
        assert_eq!(
            t.listing.entries[v.order[0]].path,
            PathBuf::from("/r/projects/filespace/notes.txt")
        );
        t.query.text = "config".into();
        assert!(
            compute_visible(&t, &cfg, &no_stats, &Default::default())
                .order
                .is_empty()
        );
        cfg.show_hidden = true;
        assert_eq!(
            compute_visible(&t, &cfg, &no_stats, &Default::default())
                .order
                .len(),
            1
        );
    }

    #[test]
    fn group_by_type_with_collapse() {
        let mut t = tab_with(vec![
            file("b.png", 0),
            file("a.txt", 0),
            file("c.png", 0),
            dir("d"),
            file("README", 0),
        ]);
        t.prefs.group = GroupBy::Type;
        let cfg = Config::default();
        let v = compute_visible(&t, &cfg, &no_stats, &Default::default());
        let labels: Vec<_> = v.groups.iter().map(|g| (g.0.as_str(), g.1, g.2)).collect();
        assert_eq!(
            labels,
            vec![
                ("Folders", 0, 1),
                ("PNG", 1, 2),
                ("TXT", 3, 1),
                ("No extension", 4, 1)
            ]
        );
        assert_eq!(
            names(&t, &v),
            vec!["d", "b.png", "c.png", "a.txt", "README"]
        );
        t.collapsed_groups.insert("PNG".into());
        let v = compute_visible(&t, &cfg, &no_stats, &Default::default());
        let labels: Vec<_> = v.groups.iter().map(|g| (g.0.as_str(), g.1, g.2)).collect();
        assert_eq!(
            labels,
            vec![
                ("Folders", 0, 1),
                ("PNG", 1, 2),
                ("TXT", 1, 1),
                ("No extension", 2, 1)
            ]
        );
        assert_eq!(names(&t, &v), vec!["d", "a.txt", "README"]);
        assert_eq!(v.n_files, 4);
        // The other views have no headings, and with Expand they all look like this one.
        for mode in [ViewMode::Grid, ViewMode::List, ViewMode::Columns] {
            t.prefs.mode = mode;
            let all = ["d", "b.png", "c.png", "a.txt", "README"];
            for (flatten, shown) in [(false, &all[..]), (true, &["d", "a.txt", "README"])] {
                t.query.flatten = flatten;
                let v = compute_visible(&t, &cfg, &no_stats, &Default::default());
                assert_eq!(names(&t, &v), shown, "{mode:?} {flatten}");
            }
        }
    }

    #[test]
    fn group_by_size() {
        let mut t = tab_with(vec![
            file("huge", 2_000_000_000),
            file("empty", 0),
            file("tiny", 100),
            file("small", 500_000),
            file("medium", 5_000_000),
            file("large", 500_000_000),
            dir("dir"),
        ]);
        t.prefs.group = GroupBy::Size;
        let v = compute_visible(&t, &Config::default(), &no_stats, &Default::default());
        let labels: Vec<_> = v.groups.iter().map(|g| g.0.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "Folders",
                "Empty (0 B)",
                "Tiny (< 16 KB)",
                "Small (< 1 MB)",
                "Medium (< 128 MB)",
                "Large (< 1 GB)",
                "Huge (≥ 1 GB)"
            ]
        );
    }

    #[test]
    fn group_by_modified_buckets() {
        use chrono::{Local, NaiveDate, TimeZone};
        // Wednesday 2026-10-14
        let today = NaiveDate::from_ymd_opt(2026, 10, 14).unwrap();
        let at = |y, m, d| -> Option<SystemTime> {
            Some(
                Local
                    .with_ymd_and_hms(y, m, d, 12, 0, 0)
                    .single()
                    .unwrap()
                    .into(),
            )
        };
        assert_eq!(modified_group(at(2026, 10, 14), today).1, "Today");
        assert_eq!(modified_group(at(2026, 10, 20), today).1, "Today");
        assert_eq!(modified_group(at(2026, 10, 13), today).1, "Yesterday");
        assert_eq!(
            modified_group(at(2026, 10, 12), today).1,
            "Earlier this week"
        );
        assert_eq!(
            modified_group(at(2026, 10, 11), today).1,
            "Earlier this month"
        );
        assert_eq!(modified_group(at(2026, 2, 1), today).1, "Earlier this year");
        assert_eq!(modified_group(at(2025, 12, 31), today).1, "Older");
        assert_eq!(modified_group(None, today).1, "Unknown");

        let mut t = tab_with(vec![file("old", 0), file("new", 0)]);
        let entries = Arc::make_mut(&mut t.listing.entries);
        entries[0].modified = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(86400));
        entries[1].modified = Some(SystemTime::now());
        t.prefs.group = GroupBy::Modified;
        let v = compute_visible(&t, &Config::default(), &no_stats, &Default::default());
        let labels: Vec<_> = v.groups.iter().map(|g| g.0.as_str()).collect();
        assert_eq!(labels, vec!["Today", "Older"]);
    }

    #[test]
    fn large_listing_parallel_path() {
        let entries: Vec<Entry> = (0..20_000)
            .rev()
            .map(|i| file(&format!("f{i}.dat"), i))
            .collect();
        let mut t = tab_with(entries);
        let cfg = Config::default();
        let v = compute_visible(&t, &cfg, &no_stats, &Default::default());
        assert_eq!(v.order.len(), 20_000);
        assert_eq!(t.listing.entries[v.order[0]].name, "f0.dat");
        assert_eq!(t.listing.entries[v.order[19_999]].name, "f19999.dat");
        t.query.text = "f1999".into();
        let v = compute_visible(&t, &cfg, &no_stats, &Default::default());
        assert!(v.order.len() >= 11);
    }

    #[test]
    fn tree_rows_depth_first_and_filter_keeps_ancestors() {
        let mut t = tab_with(vec![dir("a"), dir("b"), file("top.txt", 0)]);
        t.prefs.mode = ViewMode::Tree;
        let mut a_child = dir("inner");
        a_child.path = "/r/a/inner".into();
        let mut a_file = file("x.rs", 0);
        a_file.path = "/r/a/x.rs".into();
        let mut deep = file("needle.rs", 0);
        deep.path = "/r/a/inner/needle.rs".into();
        let l = |v: Vec<Entry>| Listing {
            entries: Arc::new(v),
            state: ScanState::Done,
            error_count: 0,
        };
        t.tree_expanded.insert("/r/a".into());
        t.tree_expanded.insert("/r/a/inner".into());
        t.tree_children
            .insert("/r/a".into(), l(vec![a_file, a_child]));
        t.tree_children.insert("/r/a/inner".into(), l(vec![deep]));
        let cfg = Config::default();
        let rows: Vec<(usize, String)> = tree_rows(&t, &cfg, &no_stats, &Default::default())
            .into_iter()
            .map(|(d, e)| (d, e.name))
            .collect();
        assert_eq!(
            rows,
            vec![
                (0, "a".into()),
                (1, "inner".into()),
                (2, "needle.rs".into()),
                (1, "x.rs".into()),
                (0, "b".into()),
                (0, "top.txt".into())
            ]
        );
        t.query.text = "needle".into();
        let rows: Vec<(usize, String)> = tree_rows(&t, &cfg, &no_stats, &Default::default())
            .into_iter()
            .map(|(d, e)| (d, e.name))
            .collect();
        assert_eq!(
            rows,
            vec![
                (0, "a".into()),
                (1, "inner".into()),
                (2, "needle.rs".into())
            ]
        );
    }

    /// `cargo test --release perf_100k -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn perf_100k() {
        let entries: Vec<Entry> = (0..100_000)
            .map(|i| {
                let mut e = if i % 10 == 0 {
                    dir(&format!("dir_{i}"))
                } else {
                    file(&format!("file_{i}_{}.txt", i % 97), i)
                };
                e.dev_ino = (0, i);
                e
            })
            .collect();
        let mut t = tab_with(entries);
        let cfg = Config::default();
        for text in ["", "f12", "file 99"] {
            t.query.text = text.into();
            let t0 = std::time::Instant::now();
            let v = compute_visible(&t, &cfg, &no_stats, &Default::default());
            eprintln!("{text:?}: {} items in {:?}", v.order.len(), t0.elapsed());
        }
    }
}
