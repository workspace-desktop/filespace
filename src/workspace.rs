//! Workspace model: split tree of panels, each panel holding tabs; each tab owns
//! navigation, view, filter, and selection state. No I/O happens here.

use crate::model::{Listing, ViewPrefs};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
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
        Query { text: String::new(), flatten: false, show_files: true, show_folders: true, types: None }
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

#[derive(Debug)]
pub struct Tab {
    pub id: TabId,
    pub location: PathBuf,
    pub history: Vec<PathBuf>,
    pub history_pos: usize,
    pub prefs: ViewPrefs,
    /// True when `prefs` was changed in this tab and not saved as a folder rule.
    pub prefs_dirty: bool,
    pub query: Query,
    /// Filter bar has keyboard focus request.
    pub focus_filter: bool,
    pub listing: Listing,
    /// Generation of the most recent load request; results with another generation are dropped.
    pub generation: u64,
    pub visible: VisibleItems,
    pub visible_dirty: bool,
    /// Group labels collapsed by the user.
    pub collapsed_groups: HashSet<String>,
    // --- selection contract (design doc 6.4): cursor, selection and anchor are independent ---
    pub cursor: Option<PathBuf>,
    pub selection: HashSet<PathBuf>,
    pub anchor: Option<PathBuf>,
    /// Ask the view to scroll the cursor into view next frame.
    pub scroll_to_cursor: bool,
    /// After a load completes, put the cursor on this path (e.g. the folder we came up from).
    pub pending_cursor: Option<PathBuf>,
    pub rename: Option<InlineRename>,
    /// Expanded folders in Tree view.
    pub tree_expanded: BTreeSet<PathBuf>,
    /// Listings of expanded tree folders (keyed by folder path).
    pub tree_children: std::collections::HashMap<PathBuf, Listing>,
    pub locked: bool,
}

impl Tab {
    pub fn new(location: PathBuf, prefs: ViewPrefs) -> Tab {
        Tab {
            id: TabId(next_id()),
            history: vec![location.clone()],
            history_pos: 0,
            location,
            prefs,
            prefs_dirty: false,
            query: Query::default(),
            focus_filter: false,
            listing: Listing::default(),
            generation: 0,
            visible: VisibleItems::default(),
            visible_dirty: true,
            collapsed_groups: HashSet::new(),
            cursor: None,
            selection: HashSet::new(),
            anchor: None,
            scroll_to_cursor: false,
            pending_cursor: None,
            rename: None,
            tree_expanded: BTreeSet::new(),
            tree_children: Default::default(),
            locked: false,
        }
    }

    pub fn title(&self) -> String {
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

    /// Paths of the explicit selection, or the cursor item if nothing is selected.
    pub fn targets(&self) -> Vec<PathBuf> {
        if !self.selection.is_empty() {
            let mut v: Vec<PathBuf> = Vec::with_capacity(self.selection.len());
            // keep display order where possible
            for &i in &self.visible.order {
                let p = &self.listing.entries[i].path;
                if self.selection.contains(p) {
                    v.push(p.clone());
                }
            }
            for p in &self.selection {
                if !v.contains(p) {
                    v.push(p.clone());
                }
            }
            v
        } else {
            self.cursor.iter().cloned().collect()
        }
    }

    pub fn entry(&self, path: &Path) -> Option<&crate::model::Entry> {
        self.listing.entries.iter().find(|e| e.path == path)
    }

    pub fn cursor_entry(&self) -> Option<&crate::model::Entry> {
        self.cursor.as_deref().and_then(|p| self.entry(p))
    }

    /// Serializable snapshot for sessions/layouts and reopen-closed-tab.
    pub fn snapshot(&self) -> TabSnapshot {
        TabSnapshot {
            location: self.location.clone(),
            prefs: self.prefs.clone(),
            query: Query { text: String::new(), ..self.query.clone() },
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
    pub location: PathBuf,
    pub prefs: ViewPrefs,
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
        Panel { id: PanelId(next_id()), tabs: vec![tab], active: 0 }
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
    Split { axis: Axis, ratio: f32, a: Box<SplitNode>, b: Box<SplitNode> },
}

impl SplitNode {
    pub fn contains(&self, id: PanelId) -> bool {
        match self {
            SplitNode::Leaf(p) => *p == id,
            SplitNode::Split { a, b, .. } => a.contains(id) || b.contains(id),
        }
    }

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
    pub fn split_leaf(&mut self, target: PanelId, new: PanelId, axis: Axis, new_first: bool) -> bool {
        match self {
            SplitNode::Leaf(p) if *p == target => {
                let (a, b) = if new_first {
                    (SplitNode::Leaf(new), SplitNode::Leaf(target))
                } else {
                    (SplitNode::Leaf(target), SplitNode::Leaf(new))
                };
                *self = SplitNode::Split { axis, ratio: 0.5, a: Box::new(a), b: Box::new(b) };
                true
            }
            SplitNode::Leaf(_) => false,
            SplitNode::Split { a, b, .. } => {
                a.split_leaf(target, new, axis, new_first) || b.split_leaf(target, new, axis, new_first)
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
    /// Opens another Cockpit process at the location.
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
        Workspace { root: SplitNode::Leaf(id), panels: vec![panel], focused: id, closed_tabs: Vec::new() }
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
        self.panels.iter_mut().flat_map(|p| p.tabs.iter_mut()).find(|t| t.id == id)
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
            self.root = SplitNode::Split { axis, ratio: 0.5, a: Box::new(old), b: Box::new(SplitNode::Leaf(id)) };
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
        let Some(p) = self.panel_mut(panel) else { return };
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
        if p.active >= p.tabs.len() || p.active > index {
            p.active = p.active.saturating_sub(1).min(p.tabs.len() - 1);
        }
        self.closed_tabs.push(t.snapshot());
        if self.closed_tabs.len() > 50 {
            self.closed_tabs.remove(0);
        }
    }

    /// Move a tab from one panel to another (or reorder within a panel).
    pub fn move_tab(&mut self, from: PanelId, index: usize, to: PanelId, to_index: usize) {
        if from == to {
            if let Some(p) = self.panel_mut(from) {
                if index < p.tabs.len() {
                    let t = p.tabs.remove(index);
                    let i = to_index.min(p.tabs.len());
                    p.tabs.insert(i, t);
                    p.active = i;
                }
            }
            return;
        }
        let Some(src) = self.panel_mut(from) else { return };
        if index >= src.tabs.len() {
            return;
        }
        let t = src.tabs.remove(index);
        let empty = src.tabs.is_empty();
        if !empty {
            src.active = src.active.min(src.tabs.len() - 1);
        }
        if let Some(dst) = self.panel_mut(to) {
            let i = to_index.min(dst.tabs.len());
            dst.tabs.insert(i, t);
            dst.active = i;
            self.focused = to;
        }
        if empty {
            self.root.remove_leaf(from);
            self.panels.retain(|p| p.id != from);
        }
    }

    /// Serializable layout for sessions.
    pub fn layout(&self) -> Layout {
        Layout {
            root: self.root.clone(),
            panels: self
                .panels
                .iter()
                .map(|p| LayoutPanel { id: p.id, tabs: p.tabs.iter().map(|t| t.snapshot()).collect(), active: p.active })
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
                tabs: lp.tabs.iter().map(Tab::from_snapshot).collect(),
                active: lp.active.min(lp.tabs.len() - 1),
            });
        }
        // make sure fresh ids never collide with restored ones
        let max = leaves.iter().map(|p| p.0).max().unwrap_or(0);
        while NEXT_ID.load(Ordering::Relaxed) <= max {
            next_id();
        }
        let focused = if leaves.contains(&l.focused) { l.focused } else { leaves[0] };
        Some(Workspace { root: l.root.clone(), panels, focused, closed_tabs: Vec::new() })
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
