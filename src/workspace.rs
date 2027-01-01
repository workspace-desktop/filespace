//! Workspace model: split tree of panels, each panel holding tabs; each tab owns
//! navigation, view, filter, and selection state. No I/O happens here.

use crate::fs::ops::JobId;
use crate::model::{Listing, ViewPrefs};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
pub fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
pub struct TabId(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
pub struct PanelId(pub u64);

/// Filter/search state of a tab. Changing any field marks the tab's visible list dirty.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Query {
    /// Fuzzy name filter text.
    pub text: String,
    /// Recursively flatten descendants of the location ("expanded" / search mode).
    pub flatten: bool,
    pub show_files: bool,
    pub show_folders: bool,
    /// Allowed lowercase extensions; `None` = all types. "" stands for "no extension", "/" for folders.
    pub types: Option<BTreeSet<String>>,
}

impl Default for Query {
    fn default() -> Self {
        Query {
            text: String::new(),
            flatten: false,
            show_files: true,
            show_folders: true,
            types: None,
        }
    }
}

/// Inline rename editor state (single item).
#[derive(Clone, Debug)]
pub struct InlineRename {
    pub path: PathBuf,
    pub text: String,
    /// Request focus + select the stem on the first frame.
    pub just_started: bool,
}

/// Result of filtering/sorting/grouping the listing, recomputed when `dirty`.
#[derive(Clone, Debug, Default)]
pub struct VisibleItems {
    /// Indices into `listing.entries`, in display order.
    pub order: Vec<usize>,
    /// Group headers: (label, start index into `order`, count). Empty when not grouping.
    pub groups: Vec<(String, usize, usize)>,
    /// Extension -> count, computed before the type filter but after other constraints.
    pub type_counts: Vec<(String, usize)>,
    pub n_dirs: usize,
    pub n_files: usize,
}

#[derive(Clone, Debug)]
pub struct BrowserColumn {
    pub path: PathBuf,
    pub entries: std::sync::Arc<Vec<crate::model::Entry>>,
    pub source: std::sync::Arc<ColumnSource>,
}

/// Retain the projection used by an ancestor column when its directory is rescanned.
#[derive(Debug)]
pub struct ColumnSource {
    pub listing: Listing,
    prefs: ViewPrefs,
    query: Query,
    collapsed: HashSet<String>,
}

impl BrowserColumn {
    pub fn from_tab(tab: &Tab, visible: &VisibleItems) -> Self {
        Self {
            path: tab.location.clone(),
            entries: std::sync::Arc::new(
                visible
                    .order
                    .iter()
                    .map(|&i| tab.listing.entries[i].clone())
                    .collect(),
            ),
            source: std::sync::Arc::new(ColumnSource {
                listing: tab.listing.clone(),
                prefs: tab.prefs.clone(),
                query: tab.query.clone(),
                collapsed: tab.collapsed_groups.clone(),
            }),
        }
    }

    pub fn refresh(
        &mut self,
        listing: Listing,
        cfg: &crate::config::Config,
        stats: &dyn Fn(&Path) -> Option<crate::model::DirStats>,
        arrangements: &crate::fs::arrangements::Arrangements,
    ) {
        let mut tab = Tab::new(self.path.clone(), self.source.prefs.clone());
        tab.query = self.source.query.clone();
        tab.collapsed_groups = self.source.collapsed.clone();
        tab.listing = listing;
        let visible = crate::query::compute_visible(&tab, cfg, stats, arrangements);
        *self = Self::from_tab(&tab, &visible);
    }
}

/// A field to type in that a command opens.
#[derive(Clone, Copy, PartialEq)]
pub enum Field {
    Path,
    Filter,
    /// The list of file types below the files.
    Types,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LastClick {
    /// An item, or `..` for the background.
    pub target: PathBuf,
    pub time: f64,
    /// See [`crate::ui::presses::let_go_count`].
    pub number: u64,
    /// How often in a row.
    pub count: usize,
}

/// The paths that are selected. After each change they have another `version`, so that it is known
/// when to count them again.
#[derive(Clone, Debug, Default)]
pub struct Selection {
    paths: HashSet<PathBuf>,
    version: u64,
}

impl Selection {
    pub fn version(&self) -> u64 {
        self.version
    }
}

impl From<HashSet<PathBuf>> for Selection {
    fn from(paths: HashSet<PathBuf>) -> Selection {
        let version = next_id();
        Selection { paths, version }
    }
}

impl<const N: usize> From<[PathBuf; N]> for Selection {
    fn from(paths: [PathBuf; N]) -> Selection {
        HashSet::from(paths).into()
    }
}

impl FromIterator<PathBuf> for Selection {
    fn from_iter<I: IntoIterator<Item = PathBuf>>(paths: I) -> Selection {
        HashSet::from_iter(paths).into()
    }
}

impl PartialEq for Selection {
    fn eq(&self, other: &Selection) -> bool {
        self.paths == other.paths
    }
}

impl std::ops::Deref for Selection {
    type Target = HashSet<PathBuf>;

    fn deref(&self) -> &HashSet<PathBuf> {
        &self.paths
    }
}

impl std::ops::DerefMut for Selection {
    fn deref_mut(&mut self) -> &mut HashSet<PathBuf> {
        self.version = next_id();
        &mut self.paths
    }
}

/// An end of the files in a view. In List view, the top is on the left and the bottom on the right.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Top,
    Bottom,
}

/// How far a view is scrolled, and how far a jump to the bottom goes. (There can be some empty room below that.)
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scrolled {
    pub offset: f32,
    pub max: f32,
}

impl Scrolled {
    /// (Less than a point is only rounding.)
    pub fn is_at(&self, edge: Edge) -> bool {
        match edge {
            Edge::Top => self.offset < 1.0,
            Edge::Bottom => (self.max - self.offset).abs() < 1.0,
        }
    }
}

#[derive(Debug)]
pub struct Tab {
    pub id: TabId,
    pub column_ancestors: Vec<BrowserColumn>,
    pub column_current: Option<BrowserColumn>,
    pub column_preview: Option<BrowserColumn>,
    pub location: PathBuf,
    pub history: Vec<PathBuf>,
    pub history_pos: usize,
    pub prefs: ViewPrefs,
    /// True when `prefs` was changed in this tab and not saved as a folder rule.
    pub prefs_dirty: bool,
    pub query: Query,
    /// Filter bar has keyboard focus request.
    pub focus_filter: bool,
    /// Open the list of file types below the files.
    pub open_types: bool,
    pub location_edit: Option<(String, bool)>,
    pub new_files: crate::new_files::NewFiles,
    pub listing: Listing,
    /// The listing is still that of the folder before, until the new one is read.
    pub listing_before: bool,
    /// Generation of the most recent load request; results with another generation are dropped.
    pub generation: u64,
    pub visible: VisibleItems,
    /// Includes hidden names. Initialized from the viewport only for a new free layout.
    pub canvas: Option<std::sync::Arc<crate::fs::canvas::Canvas>>,
    pub type_prefix: Option<(String, std::time::Instant)>,
    pub canvas_geometry: Option<crate::ui::views::grid::Geometry>,
    pub canvas_index: Option<(u64, std::sync::Arc<crate::fs::canvas::SpatialIndex>)>,
    pub visible_dirty: bool,
    /// A complete directory snapshot still needs to be reconciled after filters or file jobs.
    pub arrangement_scan: bool,
    /// Bumped whenever `visible` is recomputed (sorting or grouping may reorder in place).
    pub visible_gen: u64,
    pub(crate) label_cache: crate::ui::file_labels::ListingCache,
    /// Group labels collapsed by the user.
    pub collapsed_groups: HashSet<String>,
    // --- selection contract (design doc 6.4): cursor, selection and anchor are independent ---
    pub cursor: Option<PathBuf>,
    /// Where the cursor is in `visible.order`, and which cursor and `visible_gen` that is for.
    cursor_at: RefCell<(Option<PathBuf>, u64, Option<usize>)>,
    pub selection: Selection,
    /// For the bar below the files.
    pub(crate) selection_sums: RefCell<crate::ui::panel::SelectionSums>,
    pub anchor: Option<PathBuf>,
    pub last_click: Option<LastClick>,
    /// Ask the view to scroll the cursor into view next frame.
    pub scroll_to_cursor: bool,
    /// Ask the view to scroll there next frame.
    pub jump: Option<Edge>,
    /// The last one that was done, and how long the view was then.
    pub jumped: Option<(Edge, f32)>,
    /// How far the view is scrolled, if there is anything to scroll.
    pub scrolled: Option<Scrolled>,
    /// After a load completes, put the cursor on this path (e.g. the folder we came up from).
    pub pending_cursor: Option<PathBuf>,
    pub rename: Option<InlineRename>,
    /// Expanded folders in Tree view.
    pub tree_expanded: BTreeSet<PathBuf>,
    /// Listings of expanded tree folders (keyed by folder path).
    pub tree_children: std::collections::HashMap<PathBuf, Listing>,
    pub locked: bool,
    /// Paths explicitly targeted by column navigation or a new-from-template editor.
    pub pending_select: Vec<PathBuf>,
    /// Start an inline rename on the single `pending_select` item (new from template).
    pub pending_rename: bool,
    /// Another program asked to show what is selected, and the user hasn't done anything here since. It stays in
    /// view when something changes its place, such as the sizes of folders.
    pub reveal: bool,
    /// Where that was in the view when it last scrolled there, and how large the view was.
    pub revealed_at: Option<(egui::Rect, egui::Vec2)>,
    /// Visible index the cursor had before its item vanished; the cursor moves to the
    /// nearest surviving neighbor (design doc 6.4).
    pub cursor_hint: Option<usize>,
    /// What is being deleted, and by which job until that is done. It is still shown until its folder has been read again
    /// after that, but can't be next.
    pub going: HashMap<PathBuf, Option<JobId>>,
    /// Cursor last used in each visited folder, restored on Back/Forward and re-entry.
    pub remembered_cursor: std::collections::HashMap<PathBuf, PathBuf>,
    /// Tree view rows (depth, entry) after filtering/sorting; recomputed with `visible`.
    /// Empty unless the tab is in Tree view.
    pub tree_rows: std::sync::Arc<Vec<(usize, crate::model::Entry)>>,
    /// Items one arrow-key press away from the cursor in the current view layout (the
    /// Inspector warms their previews). Maintained by the views.
    pub nav_neighbors: NavNeighbors,
    /// The folder changed during an expanded (flattened) scan: rescan once it finishes.
    pub rescan_pending: bool,
}

/// The cursor and its neighbors, plus the layout signature they were computed for.
#[derive(Debug, Default)]
pub struct NavNeighbors {
    pub(crate) key: u64,
    pub entries: Vec<crate::model::Entry>,
    /// The file that the cursor is on, and its place among the others.
    pub cursor: Option<(crate::model::Entry, usize)>,
    /// Whether the cursor's file was drawn in this frame.
    pub cursor_drawn: bool,
    /// The pass in which screen readers were told that the keys are there.
    pub said_in: Option<u64>,
    /// How many files there are.
    pub count: usize,
}

impl Tab {
    /// Give the keyboard to this field in the next frame. A path that is still being typed ends with
    /// that, as with a click elsewhere: it must not take the keys that are for the other field.
    pub fn type_in(&mut self, field: Field) {
        self.focus_filter = field == Field::Filter;
        self.open_types = field == Field::Types;
        let path = || (self.location.display().to_string(), true);
        self.location_edit = (field == Field::Path).then(path);
    }

    pub fn new(location: PathBuf, mut prefs: ViewPrefs) -> Tab {
        if crate::fs::recent::is_recent(&location) {
            prefs.mode = crate::model::ViewMode::Grid;
            if prefs.sort.key != crate::model::SortKey::Manual {
                prefs.sort = crate::model::SortSpec {
                    key: crate::model::SortKey::Activity,
                    ascending: false,
                };
            }
        }
        Tab {
            id: TabId(next_id()),
            column_ancestors: Vec::new(),
            column_current: None,
            column_preview: None,
            history: vec![location.clone()],
            history_pos: 0,
            location,
            prefs,
            prefs_dirty: false,
            query: Query::default(),
            focus_filter: false,
            open_types: false,
            location_edit: None,
            new_files: Default::default(),
            listing: Listing::default(),
            listing_before: false,
            generation: 0,
            visible: VisibleItems::default(),
            canvas: None,
            canvas_index: None,
            canvas_geometry: None,
            type_prefix: None,
            visible_dirty: true,
            arrangement_scan: true,
            visible_gen: 0,
            label_cache: Default::default(),
            collapsed_groups: HashSet::new(),
            cursor: None,
            cursor_at: Default::default(),
            selection: Default::default(),
            selection_sums: Default::default(),
            anchor: None,
            last_click: None,
            scroll_to_cursor: false,
            jump: None,
            jumped: None,
            scrolled: None,
            pending_cursor: None,
            rename: None,
            tree_expanded: BTreeSet::new(),
            tree_children: Default::default(),
            locked: false,
            pending_select: Vec::new(),
            reveal: false,
            revealed_at: None,
            pending_rename: false,
            cursor_hint: None,
            going: Default::default(),
            remembered_cursor: Default::default(),
            tree_rows: Default::default(),
            nav_neighbors: Default::default(),
            rescan_pending: false,
        }
    }

    /// Show the first or the last files, wherever the cursor is.
    pub fn jump_to(&mut self, edge: Edge) {
        self.jump = Some(edge);
        self.scroll_to_cursor = false;
    }

    pub fn select_prefix(&mut self, typed: &str, now: std::time::Instant) {
        let typed = typed.to_lowercase();
        let prefix = self
            .type_prefix
            .take()
            .filter(|(_, t)| now.saturating_duration_since(*t) < std::time::Duration::from_secs(1))
            .map(|(s, _)| s)
            .unwrap_or_default();
        let extend = !prefix.is_empty() && prefix != typed;
        let needle = if extend { prefix + &typed } else { typed };
        let order = &self.visible.order;
        let start = order
            .iter()
            .position(|&i| self.cursor.as_ref() == Some(&self.listing.entries[i].path))
            .map_or(0, |p| p + usize::from(!extend));
        for &idx in order.iter().cycle().skip(start).take(order.len()) {
            let item = &self.listing.entries[idx];
            if item.name.to_lowercase().starts_with(&needle) {
                self.cursor = Some(item.path.clone());
                self.anchor = self.cursor.clone();
                self.selection = [item.path.clone()].into_iter().collect();
                self.scroll_to_cursor = true;
                break;
            }
        }
        self.type_prefix = Some((needle, now));
    }

    /// Where the cursor is in the order that is shown.
    pub fn cursor_index(&self) -> Option<usize> {
        let cursor = self.cursor.as_ref()?;
        let order = &self.visible.order;
        let is_it = |&i: &usize| {
            let entry = self.listing.entries.get(i);
            entry.is_some_and(|e| &e.path == cursor)
        };
        // (to look for it among all files in each frame takes long in a large folder)
        let mut known = self.cursor_at.borrow_mut();
        let is_right = known.0.as_ref() == Some(cursor)
            && known.1 == self.visible_gen
            && known.2.is_none_or(|at| order.get(at).is_some_and(is_it));
        if !is_right {
            let at = order.iter().position(is_it);
            *known = (Some(cursor.clone()), self.visible_gen, at);
        }
        known.2
    }

    pub fn free_requested(&self) -> bool {
        self.prefs.mode == crate::model::ViewMode::Grid && self.prefs.free_placement
    }

    pub fn free_active(&self) -> bool {
        self.free_requested() && crate::fs::arrangements::unavailable(self).is_none()
    }

    pub fn columns_active(&self) -> bool {
        self.prefs.mode == crate::model::ViewMode::Columns && !self.query.flatten
    }

    pub fn watched_children(&self) -> impl Iterator<Item = &PathBuf> {
        self.tree_expanded.iter().chain(
            self.column_ancestors
                .iter()
                .filter(|_| self.columns_active())
                .map(|c| &c.path),
        )
    }

    /// The last listing of one of the [`watched_children`](Self::watched_children).
    pub fn child_listing(&self, dir: &Path) -> Option<&Listing> {
        self.column_ancestors
            .iter()
            .filter(|_| self.columns_active())
            .find(|c| c.path == dir)
            .map(|c| &c.source.listing)
            .or_else(|| self.tree_children.get(dir))
    }

    pub fn affected_by(&self, dir: &Path) -> bool {
        self.location == dir
            || self.watched_children().any(|d| d == dir)
            || (self.query.flatten && dir.starts_with(&self.location))
    }

    /// Preserve ancestors only for a direct descent; a jump starts a new browser chain.
    pub fn column_navigate(&mut self, next: &Path) {
        let shown = self.column_ancestors.iter().chain(&self.column_preview);
        let shown = shown
            .into_iter()
            .find(|column| column.path == next)
            .cloned();
        if self.columns_active() && next.parent() == Some(self.location.as_path()) {
            if let Some(column) = self.column_current.clone() {
                self.column_ancestors.push(column);
            }
        } else if let Some(index) = self
            .column_ancestors
            .iter()
            .position(|column| column.path == next)
        {
            self.column_ancestors.truncate(index);
        } else {
            self.column_ancestors.clear();
        }
        // (it stays as it is until the folder is read)
        self.column_current = shown;
        self.column_preview = None;
    }

    pub fn title(&self) -> String {
        if crate::fs::recent::is_recent(&self.location) {
            return "Recent".into();
        }
        if crate::fs::starred::is_starred(&self.location) {
            return "Starred".into();
        }
        self.location
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.location.to_string_lossy().into_owned())
    }

    pub fn can_back(&self) -> bool {
        self.history_pos > 0
    }
    pub fn can_forward(&self) -> bool {
        self.history_pos + 1 < self.history.len()
    }

    /// Record a successful navigation in history (truncating forward entries).
    pub fn push_history(&mut self, path: &Path) {
        if self.history.get(self.history_pos).map(|p| p.as_path()) == Some(path) {
            return;
        }
        self.history.truncate(self.history_pos + 1);
        self.history.push(path.to_path_buf());
        self.history_pos = self.history.len() - 1;
        if self.history.len() > 200 {
            self.history.remove(0);
            self.history_pos -= 1;
        }
    }

    /// Paths shown right now, in display order (Tree rows in Tree view).
    pub fn visible_paths(&self) -> Box<dyn Iterator<Item = &PathBuf> + '_> {
        if self.tree_active() {
            Box::new(self.tree_rows.iter().map(|(_, e)| &e.path))
        } else {
            Box::new(
                self.visible
                    .order
                    .iter()
                    .map(|&i| &self.listing.entries[i].path),
            )
        }
    }

    /// Select nothing of what the folder before had, while that is still shown.
    pub fn deselect_before(&mut self) {
        if self.listing_before {
            let is_here = |p: &PathBuf| p.parent() == Some(self.location.as_path());
            self.selection.retain(is_here);
            self.cursor = self.cursor.take().filter(is_here);
        }
    }

    /// Operation targets (design doc 6.4): the visible part of the selection, in display
    /// order. When something is selected but all of it is hidden by filters, nothing is
    /// targeted (no fallback). With no selection, the cursor item if it is visible.
    pub fn targets(&self) -> Vec<PathBuf> {
        if !self.selection.is_empty() {
            return self
                .visible_paths()
                .filter(|p| self.selection.contains(*p))
                .cloned()
                .collect();
        }
        match &self.cursor {
            Some(c) if self.visible_paths().any(|p| p == c) => vec![c.clone()],
            _ => Vec::new(),
        }
    }

    /// Number of selected items currently hidden by filters.
    pub fn hidden_selection_count(&self) -> usize {
        if self.selection.is_empty() {
            return 0;
        }
        let visible = self
            .visible_paths()
            .filter(|p| self.selection.contains(*p))
            .count();
        self.selection.len().saturating_sub(visible)
    }

    pub fn tree_active(&self) -> bool {
        self.prefs.mode == crate::model::ViewMode::Tree && !self.query.flatten
    }

    /// Entry for `path` from the listing, or from an expanded Tree folder.
    pub fn entry(&self, path: &Path) -> Option<&crate::model::Entry> {
        self.listing
            .entries
            .iter()
            .find(|e| e.path == path)
            .or_else(|| {
                let parent = path.parent()?;
                self.tree_children
                    .get(parent)?
                    .entries
                    .iter()
                    .find(|e| e.path == path)
            })
    }

    pub fn cursor_entry(&self) -> Option<&crate::model::Entry> {
        let shown = || {
            let entry = *self.visible.order.get(self.cursor_index()?)?;
            self.listing.entries.get(entry)
        };
        shown().or_else(|| self.entry(self.cursor.as_deref()?))
    }

    /// Serializable snapshot for sessions/layouts and reopen-closed-tab.
    pub fn snapshot(&self) -> TabSnapshot {
        TabSnapshot {
            location: self.location.clone(),
            prefs: self.prefs.clone(),
            query: Query {
                text: String::new(),
                ..self.query.clone()
            },
            locked: self.locked,
        }
    }

    pub fn from_snapshot(s: &TabSnapshot) -> Tab {
        let mut t = Tab::new(s.location.clone(), s.prefs.clone());
        t.query = s.query.clone();
        t.locked = s.locked;
        t
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TabSnapshot {
    #[serde(with = "crate::config::path_text")]
    pub location: PathBuf,
    #[serde(default)]
    pub prefs: ViewPrefs,
    #[serde(default)]
    pub query: Query,
    #[serde(default)]
    pub locked: bool,
}

#[derive(Debug)]
pub struct Panel {
    pub id: PanelId,
    pub tabs: Vec<Tab>,
    pub active: usize,
}

impl Panel {
    pub fn new(tab: Tab) -> Panel {
        Panel {
            id: PanelId(next_id()),
            tabs: vec![tab],
            active: 0,
        }
    }
    pub fn tab(&self) -> &Tab {
        &self.tabs[self.active]
    }
    pub fn tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Axis {
    /// Children side by side (vertical divider).
    Horizontal,
    /// Children stacked (horizontal divider).
    Vertical,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum SplitNode {
    Leaf(PanelId),
    Split {
        axis: Axis,
        ratio: f32,
        a: Box<SplitNode>,
        b: Box<SplitNode>,
    },
}

impl SplitNode {
    pub fn leaves(&self, out: &mut Vec<PanelId>) {
        match self {
            SplitNode::Leaf(p) => out.push(*p),
            SplitNode::Split { a, b, .. } => {
                a.leaves(out);
                b.leaves(out);
            }
        }
    }

    /// Replace leaf `target` with a split of (target, new) along `axis`. `new_first` puts the new panel first.
    pub fn split_leaf(
        &mut self,
        target: PanelId,
        new: PanelId,
        axis: Axis,
        new_first: bool,
    ) -> bool {
        match self {
            SplitNode::Leaf(p) if *p == target => {
                let (a, b) = if new_first {
                    (SplitNode::Leaf(new), SplitNode::Leaf(target))
                } else {
                    (SplitNode::Leaf(target), SplitNode::Leaf(new))
                };
                *self = SplitNode::Split {
                    axis,
                    ratio: 0.5,
                    a: Box::new(a),
                    b: Box::new(b),
                };
                true
            }
            SplitNode::Leaf(_) => false,
            SplitNode::Split { a, b, .. } => {
                a.split_leaf(target, new, axis, new_first)
                    || b.split_leaf(target, new, axis, new_first)
            }
        }
    }

    /// Remove a leaf, collapsing its parent split. Returns false if `id` is the only leaf.
    pub fn remove_leaf(&mut self, id: PanelId) -> bool {
        match self {
            SplitNode::Leaf(_) => false,
            SplitNode::Split { a, b, .. } => {
                if matches!(**a, SplitNode::Leaf(p) if p == id) {
                    *self = (**b).clone();
                    true
                } else if matches!(**b, SplitNode::Leaf(p) if p == id) {
                    *self = (**a).clone();
                    true
                } else {
                    a.remove_leaf(id) || b.remove_leaf(id)
                }
            }
        }
    }
}

/// Where a navigation / open-folder action should land.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Destination {
    CurrentTab,
    NewTab,
    BackgroundTab,
    SplitRight,
    SplitBottom,
    /// Opens another Filespace process at the location.
    NewWindow,
}

#[derive(Debug)]
pub struct Workspace {
    pub root: SplitNode,
    pub panels: Vec<Panel>,
    pub focused: PanelId,
    pub closed_tabs: Vec<TabSnapshot>,
}

impl Workspace {
    pub fn new(start: PathBuf, prefs: ViewPrefs) -> Workspace {
        let panel = Panel::new(Tab::new(start, prefs));
        let id = panel.id;
        Workspace {
            root: SplitNode::Leaf(id),
            panels: vec![panel],
            focused: id,
            closed_tabs: Vec::new(),
        }
    }

    pub fn panel(&self, id: PanelId) -> Option<&Panel> {
        self.panels.iter().find(|p| p.id == id)
    }
    pub fn panel_mut(&mut self, id: PanelId) -> Option<&mut Panel> {
        self.panels.iter_mut().find(|p| p.id == id)
    }
    pub fn focused_panel(&self) -> &Panel {
        self.panel(self.focused).unwrap_or(&self.panels[0])
    }
    pub fn focused_panel_mut(&mut self) -> &mut Panel {
        let id = self.focused;
        let idx = self.panels.iter().position(|p| p.id == id).unwrap_or(0);
        &mut self.panels[idx]
    }
    pub fn tab(&self) -> &Tab {
        self.focused_panel().tab()
    }
    pub fn tab_mut(&mut self) -> &mut Tab {
        self.focused_panel_mut().tab_mut()
    }

    pub fn find_tab_mut(&mut self, id: TabId) -> Option<&mut Tab> {
        self.panels
            .iter_mut()
            .flat_map(|p| p.tabs.iter_mut())
            .find(|t| t.id == id)
    }

    pub fn all_tabs(&self) -> impl Iterator<Item = &Tab> {
        self.panels.iter().flat_map(|p| p.tabs.iter())
    }
    pub fn all_tabs_mut(&mut self) -> impl Iterator<Item = &mut Tab> {
        self.panels.iter_mut().flat_map(|p| p.tabs.iter_mut())
    }

    /// Panels in visual (tree) order.
    pub fn panel_order(&self) -> Vec<PanelId> {
        let mut v = Vec::new();
        self.root.leaves(&mut v);
        v
    }

    /// Insert a new panel holding `tab` next to `target`.
    pub fn split(&mut self, target: PanelId, tab: Tab, axis: Axis, new_first: bool) -> PanelId {
        let panel = Panel::new(tab);
        let id = panel.id;
        self.panels.push(panel);
        if !self.root.split_leaf(target, id, axis, new_first) {
            // target missing: split the root
            let old = std::mem::replace(&mut self.root, SplitNode::Leaf(id));
            self.root = SplitNode::Split {
                axis,
                ratio: 0.5,
                a: Box::new(old),
                b: Box::new(SplitNode::Leaf(id)),
            };
        }
        self.focused = id;
        id
    }

    /// Close a panel (if more than one). Its tabs go to the closed-tabs list.
    pub fn close_panel(&mut self, id: PanelId) -> bool {
        if self.panels.len() <= 1 || !self.root.remove_leaf(id) {
            return false;
        }
        if let Some(idx) = self.panels.iter().position(|p| p.id == id) {
            let p = self.panels.remove(idx);
            for t in &p.tabs {
                self.closed_tabs.push(t.snapshot());
            }
        }
        if self.focused == id {
            self.focused = self.panel_order()[0];
        }
        true
    }

    /// Close the tab at `index` in `panel`. Closing the last tab closes the panel; in the
    /// final panel the last tab is kept (design doc 6.1: documented behavior).
    pub fn close_tab(&mut self, panel: PanelId, index: usize) {
        let single_panel = self.panels.len() <= 1;
        let Some(p) = self.panel_mut(panel) else {
            return;
        };
        if index >= p.tabs.len() {
            return;
        }
        if p.tabs.len() == 1 {
            if !single_panel {
                self.close_panel(panel);
            }
            return;
        }
        let t = p.tabs.remove(index);
        if p.active > index {
            p.active -= 1;
        }
        p.active = p.active.min(p.tabs.len() - 1);
        self.closed_tabs.push(t.snapshot());
        if self.closed_tabs.len() > 50 {
            self.closed_tabs.remove(0);
        }
    }

    /// Move a tab from one panel to another (or reorder within a panel). Never drops a tab:
    /// an unknown destination leaves everything unchanged.
    pub fn move_tab(&mut self, from: PanelId, index: usize, to: PanelId, to_index: usize) {
        if from == to {
            if let Some(p) = self.panel_mut(from)
                && index < p.tabs.len()
            {
                let t = p.tabs.remove(index);
                let i = to_index.min(p.tabs.len());
                p.tabs.insert(i, t);
                p.active = i;
            }
            return;
        }
        if self.panel(to).is_none() || self.panel(from).is_none_or(|p| index >= p.tabs.len()) {
            return;
        }
        let src = self.panel_mut(from).expect("checked");
        let t = src.tabs.remove(index);
        let empty = src.tabs.is_empty();
        if !empty {
            if src.active > index {
                src.active -= 1;
            }
            src.active = src.active.min(src.tabs.len() - 1);
        }
        let dst = self.panel_mut(to).expect("checked");
        let i = to_index.min(dst.tabs.len());
        dst.tabs.insert(i, t);
        dst.active = i;
        self.focused = to;
        if empty && self.root.remove_leaf(from) {
            self.panels.retain(|p| p.id != from);
        }
    }

    /// Remove tab `index` from `panel` for re-homing elsewhere (fixes `active`). Returns `None`
    /// if that would remove the last tab of the only panel.
    pub fn take_tab(&mut self, panel: PanelId, index: usize) -> Option<(Tab, bool)> {
        let single = self.panels.len() <= 1;
        let p = self.panel_mut(panel)?;
        if index >= p.tabs.len() || (single && p.tabs.len() == 1) {
            return None;
        }
        let t = p.tabs.remove(index);
        let empty = p.tabs.is_empty();
        if !empty {
            if p.active > index {
                p.active -= 1;
            }
            p.active = p.active.min(p.tabs.len() - 1);
        }
        Some((t, empty))
    }

    /// Serializable layout for sessions.
    pub fn layout(&self) -> Layout {
        Layout {
            root: self.root.clone(),
            panels: self
                .panels
                .iter()
                .map(|p| LayoutPanel {
                    id: p.id,
                    tabs: p.tabs.iter().map(|t| t.snapshot()).collect(),
                    active: p.active,
                })
                .collect(),
            focused: self.focused,
        }
    }

    pub fn from_layout(l: &Layout) -> Option<Workspace> {
        let mut leaves = Vec::new();
        l.root.leaves(&mut leaves);
        if leaves.is_empty() {
            return None;
        }
        let mut panels = Vec::new();
        for id in &leaves {
            let lp = l.panels.iter().find(|p| p.id == *id)?;
            if lp.tabs.is_empty() {
                return None;
            }
            panels.push(Panel {
                id: *id,
                // an expanded (flattened) view rescans the whole subtree: not on every launch
                tabs: lp
                    .tabs
                    .iter()
                    .map(|s| {
                        let mut t = Tab::from_snapshot(s);
                        t.query.flatten = false;
                        t
                    })
                    .collect(),
                active: lp.active.min(lp.tabs.len() - 1),
            });
        }
        // make sure fresh ids never collide with restored ones
        let max = leaves.iter().map(|p| p.0).max().unwrap_or(0);
        while NEXT_ID.load(Ordering::Relaxed) <= max {
            next_id();
        }
        let focused = if leaves.contains(&l.focused) {
            l.focused
        } else {
            leaves[0]
        };
        Some(Workspace {
            root: l.root.clone(),
            panels,
            focused,
            closed_tabs: Vec::new(),
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LayoutPanel {
    pub id: PanelId,
    pub tabs: Vec<TabSnapshot>,
    pub active: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Layout {
    pub root: SplitNode,
    pub panels: Vec<LayoutPanel>,
    pub focused: PanelId,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws_with(n: usize) -> Workspace {
        let mut ws = Workspace::new("/".into(), Default::default());
        for i in 1..n {
            ws.panels[0]
                .tabs
                .push(Tab::new(format!("/t{i}").into(), Default::default()));
        }
        ws
    }

    #[test]
    fn move_tab_keeps_active_tab() {
        let mut ws = ws_with(4);
        let a = ws.panels[0].id;
        ws.panels[0].active = 2;
        let active_id = ws.panels[0].tabs[2].id;
        let b = ws.split(
            a,
            Tab::new("/x".into(), Default::default()),
            Axis::Horizontal,
            false,
        );
        ws.move_tab(a, 0, b, 0);
        let pa = ws.panel(a).unwrap();
        assert_eq!(pa.tabs[pa.active].id, active_id);
        assert_eq!(ws.panel(b).unwrap().tabs.len(), 2);
    }

    #[test]
    fn move_to_unknown_panel_keeps_tab() {
        let mut ws = ws_with(1);
        let a = ws.panels[0].id;
        ws.move_tab(a, 0, PanelId(999_999), 0);
        assert_eq!(ws.panels.len(), 1);
        assert_eq!(ws.panels[0].tabs.len(), 1);
    }

    #[test]
    fn close_tab_before_active() {
        let mut ws = ws_with(3);
        let a = ws.panels[0].id;
        ws.panels[0].active = 2;
        let id = ws.panels[0].tabs[2].id;
        ws.close_tab(a, 0);
        assert_eq!(ws.panels[0].tabs[ws.panels[0].active].id, id);
    }

    #[test]
    fn the_cursor_is_found_again_after_changes() {
        let entry = |name: &str| {
            let mut entry = crate::model::Entry::from_path(Path::new("/")).unwrap();
            entry.path = Path::new("/").join(name);
            entry
        };
        let mut t = Tab::new("/".into(), Default::default());
        t.listing.entries = ["a", "b", "c"].map(entry).to_vec().into();
        for (order, cursor, at) in [
            (vec![2, 0], "c", Some(0)),
            (vec![2, 0], "a", Some(1)),
            // (these are hidden)
            (vec![2, 0], "b", None),
            (vec![1, 2], "a", None),
            (vec![1, 2], "b", Some(0)),
        ] {
            t.visible_gen += u64::from(order != t.visible.order);
            t.visible.order = order;
            t.cursor = Some(Path::new("/").join(cursor));
            for _ in 0..2 {
                assert_eq!(t.cursor_index(), at);
                assert_eq!(t.cursor_entry().map(|e| &e.path), t.cursor.as_ref());
            }
        }
        // the folder is read again, and is not sorted yet
        t.listing.entries = ["b"].map(entry).to_vec().into();
        assert_eq!(t.cursor_index(), None);
        assert_eq!(t.cursor_entry().map(|e| &e.path), t.cursor.as_ref());
        t.listing.entries = Default::default();
        assert!(t.cursor_entry().is_none());
    }

    #[test]
    fn a_changed_selection_has_another_version() {
        let mut selection: Selection = ["/a".into(), "/b".into()].into();
        let mut versions = HashSet::from([Selection::default().version(), selection.version()]);
        let same = selection.clone();
        selection.remove(Path::new("/a"));
        assert!(versions.insert(selection.version()));
        selection.insert("/a".into());
        assert!(versions.insert(selection.version()));
        // (reading it changes nothing)
        assert!(selection.contains(Path::new("/a")) && selection == same);
        assert!(!versions.insert(selection.version()));
    }

    #[test]
    fn targets_ignore_filtered_selection() {
        let mut t = Tab::new("/".into(), Default::default());
        let mk = |n: &str| {
            crate::model::Entry::from_path(std::path::Path::new("/"))
                .map(|mut e| {
                    e.path = format!("/{n}").into();
                    e.name = n.into();
                    e
                })
                .unwrap()
        };
        t.listing.entries = std::sync::Arc::new(vec![mk("a"), mk("b")]);
        t.visible.order = vec![0];
        t.selection = ["/a".into(), "/b".into()].into_iter().collect();
        assert_eq!(t.targets(), vec![PathBuf::from("/a")]);
        assert_eq!(t.hidden_selection_count(), 1);
        // everything selected is hidden: no fallback to the cursor
        t.selection = ["/b".into()].into_iter().collect();
        t.cursor = Some("/a".into());
        assert!(t.targets().is_empty());
        // no selection: visible cursor is the target, hidden cursor is not
        t.selection.clear();
        assert_eq!(t.targets(), vec![PathBuf::from("/a")]);
        t.cursor = Some("/b".into());
        assert!(t.targets().is_empty());
    }
}
