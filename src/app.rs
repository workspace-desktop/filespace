//! Application controller: owns the workspace and services, routes keys to commands,
//! lays out the window, and executes actions emitted by the UI after each frame.

use crate::commands::{Action, Chord, CommandId};
use crate::config::{self, Config, FolderRule, Session, UserData};
use crate::fs::clipboard::{FileClipboard, shell_quote};
use crate::fs::dirload::{DirEvent, DirService, LoadRequest};
use crate::fs::ops::{OpEvent, OpRequest, OpService, UndoRecord};
use crate::fs::templates::TemplateNode;
use crate::fs::{launch, mounts, templates};
use crate::model::{GroupBy, Mount, ScanState, SortKey, ViewMode};
use crate::ui::dialogs::{Dialog, PromptKind};
use crate::ui::inspector::InspectorState;
use crate::ui::{self, Popup, Shared, Theme};
use crate::workspace::{Axis, Destination, PanelId, Tab, TabId, Workspace};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct Toast {
    pub text: String,
    pub until: Instant,
    pub error: bool,
}

pub struct CockpitApp {
    pub ws: Workspace,
    pub cfg: Config,
    pub user: UserData,
    pub theme: Theme,
    pub dirs: DirService,
    pub ops: OpService,
    pub assets: ui::assets::AssetCache,
    pub clipboard: FileClipboard,
    pub inspector: InspectorState,
    pub popup: Option<Popup>,
    pub actions: Vec<Action>,
    pub toasts: Vec<Toast>,
    pub templates: Vec<TemplateNode>,
    pub templates_scanned: Option<Instant>,
    pub mounts: Arc<Mutex<Vec<Mount>>>,
    pub mounts_cache: Vec<Mount>,
    pub mounts_refreshed: Option<Instant>,
    pub places: Vec<(String, PathBuf)>,
    pub undo_stack: Vec<UndoRecord>,
    pub bindings: Vec<(Chord, CommandId)>,
    applied_cfg: Option<(Config, bool)>,
    user_dirty: bool,
    cfg_dirty: bool,
    last_save: Instant,
    last_layout: Option<crate::workspace::Layout>,
    /// Paths to select once the listing containing them arrives (after create/paste).
    select_after_load: Vec<PathBuf>,
    /// Tab whose next listing should start an inline rename on `select_after_load[0]`.
    rename_after_load: Option<TabId>,
    watched: HashSet<PathBuf>,
    /// Tabs alive last frame; scans of tabs that disappear are cancelled.
    known_tabs: HashSet<TabId>,
}

impl CockpitApp {
    pub fn new(cc: &eframe::CreationContext<'_>, start: Option<PathBuf>) -> CockpitApp {
        let ctx = cc.egui_ctx.clone();
        let (cfg, cfg_err): (Config, _) = config::load_json(&config::config_path());
        let (user, user_err): (UserData, _) = config::load_json(&config::userdata_path());
        let (session, _): (Session, _) = config::load_json(&config::session_path());

        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        let ws = match (&start, session.layout.as_ref().and_then(Workspace::from_layout)) {
            (None, Some(ws)) => ws,
            (Some(p), _) => Workspace::new(p.clone(), user.prefs_for(p, &cfg.default_view)),
            (None, None) => Workspace::new(home.clone(), user.prefs_for(&home, &cfg.default_view)),
        };

        let mut app = CockpitApp {
            dirs: DirService::new(ctx.clone()),
            ops: OpService::new(ctx.clone()),
            assets: ui::assets::AssetCache::new(ctx.clone(), cfg.asset_cache_mb),
            theme: Theme::cockpit_dark(),
            ws,
            cfg,
            user,
            clipboard: FileClipboard::default(),
            inspector: InspectorState { fit: true, zoom: 1.0, show_properties: true, ..Default::default() },
            popup: None,
            actions: Vec::new(),
            toasts: Vec::new(),
            templates: Vec::new(),
            templates_scanned: None,
            mounts: Arc::new(Mutex::new(Vec::new())),
            mounts_cache: Vec::new(),
            mounts_refreshed: None,
            places: mounts::user_places(),
            undo_stack: Vec::new(),
            bindings: Vec::new(),
            applied_cfg: None,
            user_dirty: false,
            cfg_dirty: false,
            last_save: Instant::now(),
            last_layout: None,
            select_after_load: Vec::new(),
            rename_after_load: None,
            watched: HashSet::new(),
            known_tabs: HashSet::new(),
        };
        // parse .desktop files off the UI thread so the first "Open With" is instant
        std::thread::spawn(launch::warm_cache);
        for err in [cfg_err, user_err].into_iter().flatten() {
            app.toast_err(err);
        }
        let ids: Vec<TabId> = app.ws.all_tabs().map(|t| t.id).collect();
        for id in ids {
            app.load_tab(id);
        }
        app
    }

    // ------------------------------------------------------------------ helpers

    pub fn toast(&mut self, text: impl Into<String>) {
        self.toasts.push(Toast { text: text.into(), until: Instant::now() + Duration::from_secs(4), error: false });
    }
    pub fn toast_err(&mut self, text: impl Into<String>) {
        self.toasts.push(Toast { text: text.into(), until: Instant::now() + Duration::from_secs(7), error: true });
    }

    fn tab_mut(&mut self, id: TabId) -> Option<&mut Tab> {
        self.ws.find_tab_mut(id)
    }

    /// (Re)load a tab's location. Keeps the old listing visible until results arrive.
    fn load_tab(&mut self, id: TabId) {
        let show_hidden = self.cfg.show_hidden;
        let ignore = self.cfg.search_ignore.clone();
        let Some(tab) = self.ws.find_tab_mut(id) else { return };
        tab.generation += 1;
        tab.listing.state = ScanState::Loading;
        tab.tree_children.clear();
        let req = LoadRequest {
            tab: tab.id,
            generation: tab.generation,
            path: tab.location.clone(),
            flatten: tab.query.flatten,
            show_hidden,
            ignore,
        };
        let expanded: Vec<PathBuf> = if tab.prefs.mode == ViewMode::Tree && !tab.query.flatten {
            tab.tree_expanded.iter().cloned().collect()
        } else {
            vec![]
        };
        self.dirs.load(req);
        for d in expanded {
            self.dirs.load_children(id, d, show_hidden);
        }
    }

    fn reload_all(&mut self) {
        let ids: Vec<TabId> = self.ws.all_tabs().map(|t| t.id).collect();
        for id in ids {
            self.load_tab(id);
        }
    }

    fn other_panel(&self) -> Option<PanelId> {
        let order = self.ws.panel_order();
        if order.len() < 2 {
            return None;
        }
        let i = order.iter().position(|p| *p == self.ws.focused).unwrap_or(0);
        Some(order[(i + 1) % order.len()])
    }

    /// Navigate according to design doc 6.2: validate first, never wipe a usable panel.
    fn navigate(&mut self, tab: Option<TabId>, path: PathBuf, mut dest: Destination) {
        let path = normalize(&path);
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                self.toast_err(format!("Cannot open {}: {e}", path.display()));
                return;
            }
        };
        if !meta.is_dir() {
            // A file: reveal it in its folder.
            if let Some(parent) = path.parent() {
                let parent = parent.to_path_buf();
                self.navigate(tab, parent, dest);
                let tid = tab.unwrap_or(self.ws.tab().id);
                let target = if dest == Destination::CurrentTab { tid } else { self.ws.tab().id };
                if let Some(t) = self.tab_mut(target) {
                    t.pending_cursor = Some(path.clone());
                    set_cursor_if_present(t, &path);
                }
            }
            return;
        }
        if let Err(e) = std::fs::read_dir(&path) {
            self.toast_err(format!("Cannot open {}: {e}", path.display()));
            return;
        }
        let tab_id = tab.unwrap_or_else(|| self.ws.tab().id);
        if dest == Destination::CurrentTab && self.ws.all_tabs().any(|t| t.id == tab_id && t.locked) {
            dest = Destination::NewTab;
        }
        let prefs = self.user.prefs_for(&path, &self.cfg.default_view);
        match dest {
            Destination::CurrentTab => {
                let Some(t) = self.tab_mut(tab_id) else { return };
                if t.location == path && !t.query.flatten {
                    return;
                }
                let came_from = t.location.clone();
                t.location = path.clone();
                t.push_history(&path);
                reset_for_location(t, prefs);
                // going up: put the cursor on the folder we came from
                if came_from.parent() == Some(path.as_path()) {
                    t.pending_cursor = Some(came_from);
                }
                self.load_tab(tab_id);
            }
            Destination::NewTab | Destination::BackgroundTab => {
                let t = Tab::new(path.clone(), prefs);
                let id = t.id;
                let p = self.ws.focused_panel_mut();
                let at = (p.active + 1).min(p.tabs.len());
                p.tabs.insert(at, t);
                if dest == Destination::NewTab {
                    p.active = at;
                }
                self.load_tab(id);
            }
            Destination::SplitRight | Destination::SplitBottom => {
                let axis = if dest == Destination::SplitRight { Axis::Horizontal } else { Axis::Vertical };
                let t = Tab::new(path.clone(), prefs);
                let id = t.id;
                let focused = self.ws.focused;
                self.ws.split(focused, t, axis, false);
                self.load_tab(id);
            }
            Destination::NewWindow => {
                if let Err(e) = launch::new_window(&path) {
                    self.toast_err(format!("Could not open window: {e}"));
                }
            }
        }
        if self.cfg.track_recents {
            self.user.push_recent(&path);
            self.user_dirty = true;
        }
    }

    fn history_step(&mut self, delta: isize) {
        let t = self.ws.tab_mut();
        let new = t.history_pos as isize + delta;
        if new < 0 || new as usize >= t.history.len() {
            return;
        }
        let path = t.history[new as usize].clone();
        if !path.is_dir() {
            self.toasts.push(Toast {
                text: format!("{} is not available", path.display()),
                until: Instant::now() + Duration::from_secs(5),
                error: true,
            });
            return;
        }
        let prefs = self.user.prefs_for(&path, &self.cfg.default_view);
        let t = self.ws.tab_mut();
        let came_from = t.location.clone();
        t.history_pos = new as usize;
        t.location = path.clone();
        reset_for_location(t, prefs);
        if came_from.parent() == Some(path.as_path()) {
            t.pending_cursor = Some(came_from);
        }
        let id = t.id;
        self.load_tab(id);
    }

    fn submit(&mut self, req: OpRequest) {
        self.ops.submit(req);
    }

    fn current_dir(&self) -> PathBuf {
        self.ws.tab().location.clone()
    }

    /// Selected items, or the cursor item.
    fn targets(&self) -> Vec<PathBuf> {
        self.ws.tab().targets()
    }

    fn set_view(&mut self, f: impl FnOnce(&mut crate::model::ViewPrefs)) {
        let t = self.ws.tab_mut();
        let before = t.prefs.mode;
        f(&mut t.prefs);
        t.prefs_dirty = true;
        t.visible_dirty = true;
        t.scroll_to_cursor = true;
        let reload = before != t.prefs.mode && t.prefs.mode == ViewMode::Tree;
        let id = t.id;
        if reload {
            self.load_tab(id);
        }
    }

    fn toggle_sort(&mut self, key: SortKey) {
        self.set_view(|p| {
            if p.sort.key == key {
                p.sort.ascending = !p.sort.ascending;
            } else {
                p.sort.key = key;
                // sizes and dates are most useful largest/newest first
                p.sort.ascending = matches!(key, SortKey::Name | SortKey::Type);
            }
        });
    }

    fn copy_text(&mut self, ctx: &egui::Context, text: String) {
        let n = text.lines().count();
        ctx.copy_text(text);
        self.toast(if n == 1 { "Copied path".to_string() } else { format!("Copied {n} paths") });
    }

    // ------------------------------------------------------------------ commands

    fn run(&mut self, ctx: &egui::Context, id: CommandId) {
        use CommandId::*;
        match id {
            GoBack => self.history_step(-1),
            GoForward => self.history_step(1),
            GoUp => {
                let loc = self.current_dir();
                if let Some(p) = loc.parent() {
                    self.navigate(None, p.to_path_buf(), Destination::CurrentTab);
                }
            }
            GoHome => {
                if let Some(h) = dirs::home_dir() {
                    self.navigate(None, h, Destination::CurrentTab);
                }
            }
            GoTo => self.popup = Some(Popup::GoTo(ui::goto::GoToState::new(self.current_dir()))),
            OpenItem => {
                let targets = self.targets();
                if targets.len() == 1 && targets[0].is_dir() {
                    self.navigate(None, targets[0].clone(), Destination::CurrentTab);
                } else {
                    for p in targets {
                        if p.is_dir() {
                            self.navigate(None, p, Destination::BackgroundTab);
                        } else {
                            self.open_file(&p);
                        }
                    }
                }
            }
            OpenInNewTab | OpenInSplitRight | OpenInSplitBottom | OpenInNewWindow => {
                let dest = match id {
                    OpenInNewTab => Destination::NewTab,
                    OpenInSplitRight => Destination::SplitRight,
                    OpenInSplitBottom => Destination::SplitBottom,
                    _ => Destination::NewWindow,
                };
                let mut target = self.ws.tab().cursor.clone().unwrap_or_else(|| self.current_dir());
                if !target.is_dir() {
                    target = target.parent().map(Path::to_path_buf).unwrap_or(target);
                }
                self.navigate(None, target, dest);
            }
            OpenContainingFolder => {
                if let Some(c) = self.ws.tab().cursor.clone() {
                    self.actions.push(Action::Reveal { path: c, dest: Destination::CurrentTab });
                }
            }
            Refresh => {
                let t = self.ws.tab();
                let id = t.id;
                let loc = t.location.clone();
                self.assets.clear();
                self.dirs.invalidate_stats(&loc);
                self.templates_scanned = None;
                self.load_tab(id);
            }
            NewTab => {
                let loc = self.current_dir();
                self.navigate(None, loc, Destination::NewTab);
            }
            CloseTab => {
                let p = self.ws.focused_panel();
                let (pid, idx) = (p.id, p.active);
                self.ws.close_tab(pid, idx);
            }
            ReopenClosedTab => {
                if let Some(s) = self.ws.closed_tabs.pop() {
                    let t = Tab::from_snapshot(&s);
                    let id = t.id;
                    let p = self.ws.focused_panel_mut();
                    p.tabs.push(t);
                    p.active = p.tabs.len() - 1;
                    self.load_tab(id);
                }
            }
            NextTab | PrevTab => {
                let p = self.ws.focused_panel_mut();
                let n = p.tabs.len();
                p.active = if id == NextTab { (p.active + 1) % n } else { (p.active + n - 1) % n };
            }
            MoveTabLeft | MoveTabRight => {
                let p = self.ws.focused_panel_mut();
                let i = p.active;
                let j = if id == MoveTabLeft { i.checked_sub(1) } else { Some(i + 1).filter(|j| *j < p.tabs.len()) };
                if let Some(j) = j {
                    p.tabs.swap(i, j);
                    p.active = j;
                }
            }
            CloseOtherTabs | CloseTabsLeft | CloseTabsRight => {
                let p = self.ws.focused_panel_mut();
                let active = p.active;
                let active_id = p.tabs[active].id;
                let mut closed = Vec::new();
                let mut kept = Vec::new();
                for (i, t) in p.tabs.drain(..).enumerate() {
                    let close = match id {
                        CloseOtherTabs => i != active,
                        CloseTabsLeft => i < active,
                        _ => i > active,
                    };
                    if close && !t.locked { closed.push(t.snapshot()) } else { kept.push(t) }
                }
                p.tabs = kept;
                p.active = p.tabs.iter().position(|t| t.id == active_id).unwrap_or(0);
                self.ws.closed_tabs.extend(closed);
            }
            DuplicateTab => {
                let loc = self.current_dir();
                let snap = self.ws.tab().snapshot();
                let mut t = Tab::from_snapshot(&snap);
                t.location = loc;
                let id = t.id;
                let p = self.ws.focused_panel_mut();
                p.tabs.insert(p.active + 1, t);
                p.active += 1;
                self.load_tab(id);
            }
            ToggleTabLock => {
                let t = self.ws.tab_mut();
                t.locked = !t.locked;
            }
            SearchTabs => {
                self.popup = Some(Popup::Dialog(Dialog::SearchTabs { text: String::new(), selected: 0, just_opened: true }))
            }
            SplitRight | SplitBottom => {
                let loc = self.current_dir();
                let d = if id == SplitRight { Destination::SplitRight } else { Destination::SplitBottom };
                self.navigate(None, loc, d);
            }
            ClosePanel => {
                let f = self.ws.focused;
                self.ws.close_panel(f);
            }
            FocusNextPanel | FocusPrevPanel => {
                let order = self.ws.panel_order();
                let i = order.iter().position(|p| *p == self.ws.focused).unwrap_or(0);
                let n = order.len();
                self.ws.focused = order[if id == FocusNextPanel { (i + 1) % n } else { (i + n - 1) % n }];
            }
            SaveLayout => {
                self.popup = Some(Popup::Dialog(Dialog::Prompt {
                    title: "Save Layout".into(),
                    text: String::new(),
                    kind: PromptKind::SaveLayout,
                    just_opened: true,
                }))
            }
            LoadLayout => self.popup = Some(Popup::Dialog(Dialog::Layouts { selected: 0 })),
            ViewDetails => self.set_view(|p| p.mode = ViewMode::Details),
            ViewList => self.set_view(|p| p.mode = ViewMode::List),
            ViewGrid => self.set_view(|p| p.mode = ViewMode::Grid),
            ViewTree => self.set_view(|p| p.mode = ViewMode::Tree),
            ZoomIn => self.set_view(|p| p.zoom = (p.zoom * 1.25).min(256.0)),
            ZoomOut => self.set_view(|p| p.zoom = (p.zoom / 1.25).max(16.0)),
            ZoomReset => {
                let z = self.cfg.default_view.zoom;
                self.set_view(|p| p.zoom = z)
            }
            SortByName => self.toggle_sort(SortKey::Name),
            SortBySize => self.toggle_sort(SortKey::Size),
            SortByModified => self.toggle_sort(SortKey::Modified),
            SortByType => self.toggle_sort(SortKey::Type),
            GroupNone => self.set_view(|p| p.group = GroupBy::None),
            GroupByType => self.set_view(|p| p.group = GroupBy::Type),
            GroupByDate => self.set_view(|p| p.group = GroupBy::Modified),
            GroupBySize => self.set_view(|p| p.group = GroupBy::Size),
            ToggleHidden => {
                self.cfg.show_hidden = !self.cfg.show_hidden;
                self.cfg_dirty = true;
                self.reload_all();
                let s = if self.cfg.show_hidden { "Showing hidden files" } else { "Hiding hidden files" };
                self.toast(s);
            }
            ToggleExtensions => {
                self.cfg.show_extensions = !self.cfg.show_extensions;
                self.cfg_dirty = true;
            }
            ToggleFiles | ToggleFolders => {
                let t = self.ws.tab_mut();
                if id == ToggleFiles {
                    t.query.show_files = !t.query.show_files;
                } else {
                    t.query.show_folders = !t.query.show_folders;
                }
                t.visible_dirty = true;
            }
            ToggleInspector => {
                self.cfg.show_inspector = !self.cfg.show_inspector;
                self.cfg_dirty = true;
            }
            ToggleInspectorDock => {
                self.cfg.inspector_dock = match self.cfg.inspector_dock {
                    config::InspectorDock::Right => config::InspectorDock::Bottom,
                    config::InspectorDock::Bottom => config::InspectorDock::Right,
                };
                self.cfg.show_inspector = true;
                self.cfg_dirty = true;
            }
            ToggleSidebar => {
                self.cfg.show_sidebar = !self.cfg.show_sidebar;
                self.cfg_dirty = true;
            }
            SaveFolderView | SaveFolderViewTree => {
                let t = self.ws.tab_mut();
                t.prefs_dirty = false;
                let (loc, prefs) = (t.location.clone(), t.prefs.clone());
                self.user.folder_rules.insert(loc, FolderRule { prefs, recursive: id == SaveFolderViewTree });
                self.user_dirty = true;
                self.toast("View saved for this folder");
            }
            ResetFolderView => {
                let loc = self.current_dir();
                self.user.folder_rules.remove(&loc);
                self.user_dirty = true;
                let prefs = self.user.prefs_for(&loc, &self.cfg.default_view);
                let t = self.ws.tab_mut();
                t.prefs = prefs;
                t.prefs_dirty = false;
                t.visible_dirty = true;
            }
            Filter => self.ws.tab_mut().focus_filter = true,
            ToggleExpand => {
                let t = self.ws.tab_mut();
                t.query.flatten = !t.query.flatten;
                t.focus_filter = t.query.flatten;
                let id = t.id;
                self.load_tab(id);
            }
            TypeFilter => self.ws.tab_mut().focus_filter = true,
            ClearFilter => {
                let t = self.ws.tab_mut();
                let was_flat = t.query.flatten;
                t.query = Default::default();
                t.visible_dirty = true;
                let id = t.id;
                if was_flat {
                    self.load_tab(id);
                }
            }
            SelectAll => {
                let t = self.ws.tab_mut();
                let paths: Vec<PathBuf> = t.visible.order.iter().map(|&i| t.listing.entries[i].path.clone()).collect();
                t.selection = paths.into_iter().collect();
            }
            SelectNone => self.ws.tab_mut().selection.clear(),
            InvertSelection => {
                let t = self.ws.tab_mut();
                let all: HashSet<PathBuf> = t.visible.order.iter().map(|&i| t.listing.entries[i].path.clone()).collect();
                t.selection = all.difference(&t.selection).cloned().collect();
            }
            ToggleCursorSelection => {
                let t = self.ws.tab_mut();
                if let Some(c) = t.cursor.clone() {
                    if !t.selection.remove(&c) {
                        t.selection.insert(c.clone());
                    }
                    t.anchor = Some(c);
                }
            }
            Copy | Cut => {
                let targets = self.targets();
                if !targets.is_empty() {
                    let n = targets.len();
                    self.clipboard.set(targets, id == Cut);
                    self.toast(format!("{} {n} item{}", if id == Cut { "Cut" } else { "Copied" }, plural(n)));
                }
            }
            Paste => {
                if let Some(c) = self.clipboard.get() {
                    let dest_dir = self.current_dir();
                    if c.cut {
                        self.submit(OpRequest::Move { sources: c.paths, dest_dir });
                        self.clipboard.clear();
                    } else {
                        self.submit(OpRequest::Copy { sources: c.paths, dest_dir });
                    }
                }
            }
            CopyPath | CopyPathQuoted | CopyName => {
                let mut targets = self.targets();
                if targets.is_empty() {
                    targets.push(self.current_dir());
                }
                let lines: Vec<String> = targets
                    .iter()
                    .map(|p| match id {
                        CopyName => p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                        CopyPathQuoted => shell_quote(&p.to_string_lossy()),
                        _ => p.to_string_lossy().into_owned(),
                    })
                    .collect();
                self.copy_text(ctx, lines.join("\n"));
            }
            CopyToOtherPanel | MoveToOtherPanel => {
                let Some(other) = self.other_panel() else {
                    self.toast("Split the workspace first to copy between panels");
                    return;
                };
                let dest_dir = self.ws.panel(other).map(|p| p.tab().location.clone()).unwrap_or_default();
                let sources = self.targets();
                if sources.is_empty() {
                    return;
                }
                self.submit(if id == CopyToOtherPanel {
                    OpRequest::Copy { sources, dest_dir }
                } else {
                    OpRequest::Move { sources, dest_dir }
                });
            }
            Rename => {
                let targets = self.targets();
                if targets.len() > 1 {
                    self.popup = Some(Popup::BatchRename(ui::batch_rename::BatchRenameState::new(targets)));
                } else if let Some(p) = targets.into_iter().next() {
                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let t = self.ws.tab_mut();
                    t.cursor = Some(p.clone());
                    t.rename = Some(crate::workspace::InlineRename { path: p, text: name, just_started: true });
                    t.scroll_to_cursor = true;
                }
            }
            BatchRename => {
                let mut targets = self.targets();
                if targets.len() <= 1 {
                    // batch-rename everything visible when nothing (or one) is selected
                    let t = self.ws.tab();
                    targets = t.visible.order.iter().map(|&i| t.listing.entries[i].path.clone()).collect();
                }
                if !targets.is_empty() {
                    self.popup = Some(Popup::BatchRename(ui::batch_rename::BatchRenameState::new(targets)));
                }
            }
            Trash => {
                let targets = self.targets();
                if targets.is_empty() {
                    return;
                }
                if self.cfg.confirm_trash {
                    let n = targets.len();
                    self.actions.push(Action::Confirm {
                        title: "Move to Trash".into(),
                        message: format!("Move {n} item{} to the trash?", plural(n)),
                        then: Box::new(Action::TrashPaths(targets)),
                    });
                } else {
                    self.actions.push(Action::TrashPaths(targets));
                }
            }
            DeletePermanently => {
                let targets = self.targets();
                if targets.is_empty() {
                    return;
                }
                let n = targets.len();
                let what = if n == 1 {
                    format!("\"{}\"", targets[0].file_name().unwrap_or_default().to_string_lossy())
                } else {
                    format!("{n} items")
                };
                self.actions.push(Action::Confirm {
                    title: "Delete Permanently".into(),
                    message: format!("Permanently delete {what}? This cannot be undone."),
                    then: Box::new(Action::DeletePaths(targets)),
                });
            }
            NewFolder | NewFile => {
                let dir = self.current_dir();
                let (title, kind, text) = if id == NewFolder {
                    ("New Folder", PromptKind::NewFolder { dir }, "New Folder")
                } else {
                    ("New Empty File", PromptKind::NewFile { dir }, "New File")
                };
                self.popup = Some(Popup::Dialog(Dialog::Prompt { title: title.into(), text: text.into(), kind, just_opened: true }));
            }
            NewFromTemplate => {
                self.refresh_templates(true);
                self.popup = Some(Popup::Dialog(Dialog::NewDocument { dir: self.current_dir() }));
            }
            OpenTemplatesFolder => {
                let dir = mounts::templates_dir();
                if let Err(e) = std::fs::create_dir_all(&dir) {
                    self.toast_err(format!("Cannot create {}: {e}", dir.display()));
                    return;
                }
                self.navigate(None, dir, Destination::NewTab);
            }
            CreateSymlink => {
                let sources = self.targets();
                if !sources.is_empty() {
                    let dest_dir = self.current_dir();
                    self.submit(OpRequest::Link { sources, dest_dir });
                }
            }
            Duplicate => {
                let sources = self.targets();
                if !sources.is_empty() {
                    self.submit(OpRequest::Duplicate { sources });
                }
            }
            Properties => {
                let mut paths = self.targets();
                if paths.is_empty() {
                    paths.push(self.current_dir());
                }
                self.popup = Some(Popup::Dialog(Dialog::Properties { paths }));
            }
            Undo => match self.undo_stack.pop() {
                Some(rec) => {
                    self.ops.undo(rec);
                }
                None => self.toast("Nothing to undo"),
            },
            CommandPalette => self.popup = Some(Popup::Palette(Default::default())),
            OpenTerminal => {
                let dir = self.current_dir();
                if let Err(e) = launch::open_terminal(&dir, &self.cfg.terminal) {
                    self.toast_err(format!("Could not open a terminal: {e}"));
                }
            }
            OpenWith => {
                let paths: Vec<PathBuf> = self.targets().into_iter().filter(|p| !p.is_dir()).collect();
                if !paths.is_empty() {
                    self.popup = Some(Popup::Dialog(Dialog::OpenWith { paths, show_all: false, filter: String::new() }));
                }
            }
            OpenInSystemFileManager => {
                let dir = self.current_dir();
                let r = std::process::Command::new("gio")
                    .args(["open"])
                    .arg(&dir)
                    .spawn()
                    .or_else(|_| std::process::Command::new("xdg-open").arg(&dir).spawn());
                if let Err(e) = r {
                    self.toast_err(format!("Could not launch file manager: {e}"));
                }
            }
            AddBookmark => {
                let t = self.ws.tab();
                let target = match t.cursor_entry() {
                    Some(e) if e.is_dir() && t.selection.contains(&e.path) => e.path.clone(),
                    _ => t.location.clone(),
                };
                if self.user.is_bookmarked(&target) {
                    self.actions.push(Action::RemoveBookmark(target));
                } else {
                    self.actions.push(Action::AddBookmark(target));
                }
            }
            Options => self.popup = Some(Popup::Options(ui::options::OptionsState::new(&self.cfg))),
            ToggleTheme => {
                let dark = self.theme.dark;
                self.cfg.theme = if dark { config::ThemeChoice::Light } else { config::ThemeChoice::Dark };
                self.cfg_dirty = true;
            }
            Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
        }
    }

    fn open_file(&mut self, p: &Path) {
        if let Err(e) = launch::open_default(p) {
            self.toast_err(format!("Could not open {}: {e}", p.display()));
        }
    }

    fn execute(&mut self, ctx: &egui::Context, action: Action) {
        match action {
            Action::Run(id) => self.run(ctx, id),
            Action::Navigate { tab, path, dest } => self.navigate(tab, path, dest),
            Action::Open { path, dest } => {
                if path.is_dir() {
                    self.navigate(None, path, dest);
                } else {
                    self.open_file(&path);
                }
            }
            Action::Reveal { path, dest } => {
                if let Some(parent) = path.parent() {
                    let parent = parent.to_path_buf();
                    // leave flatten mode when revealing from search results
                    if dest == Destination::CurrentTab {
                        let t = self.ws.tab_mut();
                        if t.query.flatten && t.location == parent {
                            t.query = Default::default();
                            let id = t.id;
                            self.load_tab(id);
                        }
                    }
                    self.navigate(None, parent, dest);
                    let t = self.ws.tab_mut();
                    t.pending_cursor = Some(path.clone());
                    set_cursor_if_present(t, &path);
                }
            }
            Action::OpenWithApp { paths, desktop_id } => {
                if let Err(e) = launch::launch_app(&desktop_id, &paths) {
                    self.toast_err(format!("Could not launch: {e}"));
                }
            }
            Action::FocusPanel(id) => self.ws.focused = id,
            Action::ActivateTab { panel, index } => {
                if let Some(p) = self.ws.panel_mut(panel) {
                    if index < p.tabs.len() {
                        p.active = index;
                    }
                }
                self.ws.focused = panel;
            }
            Action::CloseTabAt { panel, index } => self.ws.close_tab(panel, index),
            Action::MoveTab { from, index, to, to_index } => self.ws.move_tab(from, index, to, to_index),
            Action::SplitWithTab { from, index, target, axis, new_first } => {
                let Some(src) = self.ws.panel_mut(from) else { return };
                if index >= src.tabs.len() || (from == target && src.tabs.len() == 1) {
                    return;
                }
                let t = src.tabs.remove(index);
                src.active = src.active.min(src.tabs.len().saturating_sub(1));
                let empty = src.tabs.is_empty();
                self.ws.split(target, t, axis, new_first);
                if empty {
                    self.ws.root.remove_leaf(from);
                    self.ws.panels.retain(|p| p.id != from);
                }
            }
            Action::Copy { sources, dest_dir } => self.submit(OpRequest::Copy { sources, dest_dir }),
            Action::Move { sources, dest_dir } => self.submit(OpRequest::Move { sources, dest_dir }),
            Action::Link { sources, dest_dir } => self.submit(OpRequest::Link { sources, dest_dir }),
            Action::TrashPaths(paths) => {
                self.move_cursor_off(&paths);
                self.submit(OpRequest::Trash { paths })
            }
            Action::DeletePaths(paths) => {
                self.move_cursor_off(&paths);
                self.submit(OpRequest::Delete { paths })
            }
            Action::RenameMany(items) => {
                let items: Vec<_> = items
                    .into_iter()
                    .filter(|(p, n)| p.file_name().map(|f| f.to_string_lossy() != n.as_str()).unwrap_or(true))
                    .collect();
                if !items.is_empty() {
                    // keep the cursor on the renamed item
                    if let Some((p, n)) = items.first() {
                        if let Some(parent) = p.parent() {
                            self.select_after_load = vec![parent.join(n)];
                        }
                    }
                    self.submit(OpRequest::Rename { items });
                }
            }
            Action::CreateFolder { dir, name } => {
                let path = dir.join(&name);
                self.select_after_load = vec![path.clone()];
                self.submit(OpRequest::CreateDir { path });
            }
            Action::CreateFile { dir, name } => {
                let path = dir.join(&name);
                self.select_after_load = vec![path.clone()];
                self.submit(OpRequest::CreateFile { path });
            }
            Action::CreateFromTemplate { template, dir } => {
                self.rename_after_load = Some(self.ws.tab().id);
                self.submit(OpRequest::FromTemplate { template, dest_dir: dir });
            }
            Action::AddBookmark(p) => {
                if !self.user.is_bookmarked(&p) {
                    self.user.bookmarks.push(config::Bookmark { path: p.clone(), label: None });
                    self.user_dirty = true;
                    self.toast(format!("Bookmarked {}", p.display()));
                }
            }
            Action::RemoveBookmark(p) => {
                self.user.bookmarks.retain(|b| b.path != p);
                self.user_dirty = true;
            }
            Action::LoadLayout(name) => {
                if let Some(ws) = self.user.layouts.get(&name).and_then(Workspace::from_layout) {
                    self.ws = ws;
                    self.reload_all();
                }
            }
            Action::SaveLayout(name) => {
                self.user.layouts.insert(name.clone(), self.ws.layout());
                self.user_dirty = true;
                self.toast(format!("Saved layout \"{name}\""));
            }
            Action::Confirm { title, message, then } => {
                self.popup = Some(Popup::Dialog(Dialog::Confirm { title, message, then: *then }));
            }
            Action::Toast(s) => self.toast(s),
        }
    }

    /// Design doc 6.4: deleting the current item moves the cursor to the nearest survivor.
    fn move_cursor_off(&mut self, removed: &[PathBuf]) {
        let t = self.ws.tab_mut();
        let Some(cur) = t.cursor.clone() else { return };
        if !removed.contains(&cur) {
            return;
        }
        let order: Vec<&PathBuf> = t.visible.order.iter().map(|&i| &t.listing.entries[i].path).collect();
        let pos = order.iter().position(|p| **p == cur).unwrap_or(0);
        let next = order[pos..]
            .iter()
            .chain(order[..pos].iter().rev())
            .find(|p| !removed.contains(p))
            .map(|p| (*p).clone());
        t.cursor = next;
        for r in removed {
            t.selection.remove(r);
        }
    }

    // ------------------------------------------------------------------ background events

    fn process_events(&mut self) {
        for ev in self.dirs.poll() {
            match ev {
                DirEvent::Listing { tab, generation, path, listing } => {
                    let select = std::mem::take(&mut self.select_after_load);
                    let rename = self.rename_after_load;
                    let Some(t) = self.ws.find_tab_mut(tab) else { continue };
                    if t.generation != generation || t.location != path {
                        self.select_after_load = select;
                        continue;
                    }
                    let done = listing.state == ScanState::Done;
                    t.listing = listing;
                    t.visible_dirty = true;
                    if done {
                        let present: HashSet<&Path> = t.listing.entries.iter().map(|e| e.path.as_path()).collect();
                        t.selection.retain(|p| present.contains(p.as_path()));
                        if let Some(pc) = t.pending_cursor.take() {
                            if present.contains(pc.as_path()) {
                                t.cursor = Some(pc);
                                t.scroll_to_cursor = true;
                            }
                        }
                        if t.cursor.as_deref().is_some_and(|c| !present.contains(c)) {
                            t.cursor = None;
                        }
                        let found: Vec<PathBuf> = select.iter().filter(|p| present.contains(p.as_path())).cloned().collect();
                        if !found.is_empty() {
                            t.selection = found.iter().cloned().collect();
                            t.cursor = Some(found[0].clone());
                            t.anchor = Some(found[0].clone());
                            t.scroll_to_cursor = true;
                            if rename == Some(tab) && found.len() == 1 {
                                let name = found[0].file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                                t.rename = Some(crate::workspace::InlineRename { path: found[0].clone(), text: name, just_started: true });
                                self.rename_after_load = None;
                            }
                        } else {
                            self.select_after_load = select;
                        }
                    } else {
                        self.select_after_load = select;
                    }
                }
                DirEvent::TreeChildren { tab, dir, listing } => {
                    if let Some(t) = self.ws.find_tab_mut(tab) {
                        t.tree_children.insert(dir, listing);
                        t.visible_dirty = true;
                    }
                }
                DirEvent::Changed(dir) => {
                    self.dirs.invalidate_stats(&dir);
                    if dir == mounts::templates_dir() || dir.starts_with(mounts::templates_dir()) {
                        self.templates_scanned = None;
                    }
                    let ids: Vec<TabId> = self
                        .ws
                        .all_tabs()
                        .filter(|t| (t.location == dir && !t.query.flatten) || t.tree_expanded.contains(&dir))
                        .map(|t| t.id)
                        .collect();
                    for id in ids {
                        self.load_tab(id);
                    }
                }
                DirEvent::Stats { dir, .. } => {
                    for t in self.ws.all_tabs_mut() {
                        if (t.prefs.sort.key == SortKey::Size || t.prefs.group == GroupBy::Size)
                            && dir.parent() == Some(t.location.as_path())
                        {
                            t.visible_dirty = true;
                        }
                    }
                }
            }
        }
        for ev in self.ops.poll() {
            let OpEvent::Finished { state, touched_dirs, created, undo, .. } = ev;
            if let Some(u) = undo {
                self.undo_stack.push(u);
                if self.undo_stack.len() > 50 {
                    self.undo_stack.remove(0);
                }
            }
            if !created.is_empty() {
                self.select_after_load = created;
            }
            for d in &touched_dirs {
                self.dirs.invalidate_stats(d);
            }
            // Reload affected tabs right away (inotify would catch it too, but this is immediate).
            let ids: Vec<TabId> = self
                .ws
                .all_tabs()
                .filter(|t| touched_dirs.iter().any(|d| *d == t.location || (t.query.flatten && d.starts_with(&t.location))))
                .map(|t| t.id)
                .collect();
            for id in ids {
                self.load_tab(id);
            }
            if let crate::fs::ops::JobState::Failed(msg) = state {
                self.toast_err(msg);
            }
        }
        self.assets.poll();
    }

    fn refresh_templates(&mut self, force: bool) {
        let stale = self.templates_scanned.is_none_or(|t| t.elapsed() > Duration::from_secs(10));
        if force || stale {
            self.templates = templates::scan(&mounts::templates_dir());
            self.templates_scanned = Some(Instant::now());
        }
    }

    fn refresh_mounts(&mut self) {
        if self.mounts_refreshed.is_none_or(|t| t.elapsed() > Duration::from_secs(3)) {
            self.mounts_refreshed = Some(Instant::now());
            let slot = self.mounts.clone();
            // statvfs can hang on dead network mounts: never call it on the UI thread.
            std::thread::spawn(move || {
                let m = mounts::list_mounts();
                if let Ok(mut s) = slot.lock() {
                    *s = m;
                }
            });
        }
        if let Ok(m) = self.mounts.try_lock() {
            if *m != self.mounts_cache {
                self.mounts_cache = m.clone();
            }
        }
    }

    fn update_watches(&mut self) {
        let mut want: HashSet<PathBuf> = HashSet::new();
        for t in self.ws.all_tabs() {
            if !t.query.flatten {
                want.insert(t.location.clone());
            }
            want.extend(t.tree_expanded.iter().cloned());
        }
        let tdir = mounts::templates_dir();
        if tdir.is_dir() {
            want.insert(tdir);
        }
        let alive: HashSet<TabId> = self.ws.all_tabs().map(|t| t.id).collect();
        for gone in self.known_tabs.difference(&alive) {
            self.dirs.cancel(*gone);
        }
        self.known_tabs = alive;
        if want != self.watched {
            self.dirs.set_watched(&want);
            self.watched = want;
        }
    }

    fn recompute_visible(&mut self) {
        let cfg = &self.cfg;
        let dirs = &self.dirs;
        let stats = |p: &Path| dirs.stats(p);
        for t in self.ws.all_tabs_mut() {
            if t.visible_dirty {
                t.visible = crate::query::compute_visible(t, cfg, &stats);
                t.visible_dirty = false;
            }
        }
    }

    // ------------------------------------------------------------------ input

    fn handle_keys(&mut self, ctx: &egui::Context) {
        if self.popup.is_some() {
            return;
        }
        let text_focus = ctx.memory(|m| m.focused().is_some()) && ctx.egui_wants_keyboard_input();
        let renaming = self.ws.tab().rename.is_some();
        let mut fired: Vec<CommandId> = Vec::new();
        let mut typed = String::new();
        let bindings = &self.bindings;
        ctx.input_mut(|i| {
            let mut keep = Vec::with_capacity(i.events.len());
            for ev in i.events.drain(..) {
                let mut consumed = false;
                match &ev {
                    egui::Event::Key { key, pressed: true, modifiers, .. } if !renaming => {
                        let ctrl = modifiers.ctrl || modifiers.command;
                        if !text_focus || is_global_chord(ctrl, modifiers.alt, *key) {
                            for (c, id) in bindings {
                                if c.ctrl == ctrl && c.shift == modifiers.shift && c.alt == modifiers.alt && key_matches(&c.key, *key) {
                                    fired.push(*id);
                                    consumed = true;
                                    break;
                                }
                            }
                        }
                    }
                    egui::Event::PointerButton { button, pressed: true, .. } if !renaming => {
                        let name = match button {
                            egui::PointerButton::Extra1 => "Mouse4",
                            egui::PointerButton::Extra2 => "Mouse5",
                            _ => "",
                        };
                        if !name.is_empty() {
                            if let Some((_, id)) = bindings.iter().find(|(c, _)| !c.ctrl && !c.alt && !c.shift && c.key == name) {
                                fired.push(*id);
                            }
                        }
                    }
                    egui::Event::Text(t) if !text_focus && !renaming => {
                        // type-to-filter: printable text with no command chord starts filtering
                        if !t.trim().is_empty() && !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.command {
                            typed.push_str(t);
                            consumed = true;
                        }
                    }
                    _ => {}
                }
                if !consumed {
                    keep.push(ev);
                }
            }
            i.events = keep;
        });
        for id in fired {
            self.actions.push(Action::Run(id));
        }
        if !typed.is_empty() {
            let t = self.ws.tab_mut();
            t.query.text.push_str(&typed);
            t.focus_filter = true;
            t.visible_dirty = true;
        }
    }

    fn apply_config(&mut self, ctx: &egui::Context) {
        let system_dark = ctx.system_theme().map(|t| t == egui::Theme::Dark).unwrap_or(true);
        let key = (self.cfg.clone(), system_dark);
        if self.applied_cfg.as_ref() != Some(&key) {
            self.theme = ui::theme::apply(ctx, &self.cfg, system_dark);
            self.bindings = self.cfg.keymap.bindings();
            self.assets.set_budget(self.cfg.asset_cache_mb);
            for t in self.ws.all_tabs_mut() {
                t.visible_dirty = true;
            }
            self.applied_cfg = Some(key);
        }
    }

    fn save_state(&mut self, force: bool) {
        if !force && self.last_save.elapsed() < Duration::from_secs(5) {
            return;
        }
        self.last_save = Instant::now();
        if self.cfg_dirty {
            if let Err(e) = config::save_json(&config::config_path(), &self.cfg) {
                self.toast_err(format!("Could not save options: {e}"));
            }
            self.cfg_dirty = false;
        }
        if self.user_dirty {
            if let Err(e) = config::save_json(&config::userdata_path(), &self.user) {
                self.toast_err(format!("Could not save bookmarks: {e}"));
            }
            self.user_dirty = false;
        }
        let layout = self.ws.layout();
        if self.last_layout.as_ref() != Some(&layout) {
            let _ = config::save_json(&config::session_path(), &Session { layout: Some(layout.clone()) });
            self.last_layout = Some(layout);
        }
    }

    // ------------------------------------------------------------------ drawing

    fn draw(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let mut open_popup: Option<Popup> = None;
        let mounts = std::mem::take(&mut self.mounts_cache);
        {
            let CockpitApp { ws, cfg, user, theme, dirs, assets, clipboard, inspector, actions, templates, places, .. } = self;
            let mut sh = Shared {
                cfg,
                user,
                theme,
                dirs,
                clipboard,
                templates,
                mounts: &mounts,
                places,
                assets,
                actions,
                open_popup: &mut open_popup,
                focused_panel: ws.focused,
            };

            if sh.cfg.show_sidebar {
                egui::Panel::left("sidebar")
                    .resizable(true)
                    .default_size(sh.cfg.sidebar_width)
                    .frame(egui::Frame::new().fill(sh.theme.surface))
                    .show(ui, |ui| ui::sidebar::show(ui, &mut sh, ws));
            }
            if sh.cfg.show_inspector {
                let panel = match sh.cfg.inspector_dock {
                    config::InspectorDock::Right => egui::Panel::right("inspector"),
                    config::InspectorDock::Bottom => egui::Panel::bottom("inspector"),
                };
                panel
                    .resizable(true)
                    .default_size(sh.cfg.inspector_size)
                    .frame(egui::Frame::new().fill(sh.theme.bg))
                    .show(ui, |ui| ui::inspector::show(ui, inspector, &mut sh, ws));
            }
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(sh.theme.bg))
                .show(ui, |ui| ui::workspace_view::show(ui, ws, &mut sh));

            // popups
            let mut close = false;
            let mut new_cfg = None;
            match &mut self.popup {
                Some(Popup::GoTo(s)) => close = !ui::goto::show(&ctx, s, &mut sh, ws),
                Some(Popup::Palette(s)) => close = !ui::palette::show(&ctx, s, &mut sh, ws),
                Some(Popup::Options(s)) => {
                    let (keep, c) = ui::options::show(&ctx, s, &mut sh);
                    close = !keep;
                    new_cfg = c;
                }
                Some(Popup::BatchRename(s)) => close = !ui::batch_rename::show(&ctx, s, &mut sh),
                Some(Popup::Dialog(d)) => close = !ui::dialogs::show(&ctx, d, &mut sh, ws),
                None => {}
            }
            if close {
                self.popup = None;
            }
            if let Some(c) = new_cfg {
                let hidden_changed = c.show_hidden != self.cfg.show_hidden;
                self.cfg = c;
                self.cfg_dirty = true;
                if hidden_changed {
                    self.reload_all();
                }
            }
        }
        self.mounts_cache = mounts;
        if let Some(p) = open_popup {
            if matches!(p, Popup::Dialog(Dialog::NewDocument { .. })) {
                self.refresh_templates(true);
            }
            self.popup = Some(p);
        }

        ui::jobs::show(&ctx, &mut self.ops, &self.theme);
        self.draw_toasts(&ctx);
    }

    fn draw_toasts(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        self.toasts.retain(|t| t.until > now);
        if self.toasts.is_empty() {
            return;
        }
        let theme = &self.theme;
        egui::Area::new(egui::Id::new("toasts"))
            .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -48.0))
            .order(egui::Order::Tooltip)
            .interactable(false)
            .show(ctx, |ui| {
                for t in self.toasts.iter().rev().take(4).rev() {
                    egui::Frame::new()
                        .fill(theme.popup)
                        .stroke(egui::Stroke::new(1.0, if t.error { theme.error } else { theme.separator }))
                        .corner_radius(6)
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.colored_label(if t.error { theme.error } else { theme.text }, &t.text);
                        });
                    ui.add_space(4.0);
                }
            });
        ctx.request_repaint_after(Duration::from_millis(250));
    }
}

impl eframe::App for CockpitApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.apply_config(&ctx);
        self.process_events();
        self.refresh_mounts();
        self.refresh_templates(false);
        self.handle_keys(&ctx);
        self.recompute_visible();

        // external drops (files dragged in from other apps) copy into the focused folder
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        if !dropped.is_empty() {
            let dest_dir = self.current_dir();
            self.submit(OpRequest::Copy { sources: dropped, dest_dir });
        }

        self.draw(ui);

        // execute actions emitted during drawing (actions may enqueue more actions)
        let mut guard = 0;
        while !self.actions.is_empty() && guard < 8 {
            guard += 1;
            for a in std::mem::take(&mut self.actions) {
                self.execute(&ctx, a);
            }
        }
        self.recompute_visible();
        self.update_watches();

        let title = format!("{} — Cockpit", self.ws.tab().location.display());
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        self.save_state(false);

        let busy = self.ws.all_tabs().any(|t| matches!(t.listing.state, ScanState::Loading | ScanState::Partial))
            || self.ops.jobs().iter().any(|j| !j.state.is_finished());
        if busy {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn on_exit(&mut self) {
        self.save_state(true);
    }
}

// ---------------------------------------------------------------------- free helpers

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn reset_for_location(t: &mut Tab, prefs: crate::model::ViewPrefs) {
    t.prefs = prefs;
    t.prefs_dirty = false;
    t.query.text.clear();
    t.query.flatten = false;
    t.selection.clear();
    t.cursor = None;
    t.anchor = None;
    t.rename = None;
    t.pending_cursor = None;
    t.tree_expanded.clear();
    t.tree_children.clear();
    t.collapsed_groups.clear();
    t.visible_dirty = true;
}

fn set_cursor_if_present(t: &mut Tab, path: &Path) {
    if t.listing.entries.iter().any(|e| e.path == path) {
        t.cursor = Some(path.to_path_buf());
        t.selection = [path.to_path_buf()].into_iter().collect();
        t.anchor = Some(path.to_path_buf());
        t.scroll_to_cursor = true;
    }
}

/// Lexically normalize `.` and `..` components (no symlink resolution).
pub fn normalize(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() { PathBuf::from("/") } else { out }
}

/// Chords that still fire while a text field has focus (navigation/global commands, not text editing).
fn is_global_chord(ctrl: bool, alt: bool, key: egui::Key) -> bool {
    use egui::Key::*;
    if matches!(key, F1 | F2 | F3 | F4 | F5 | F6 | F7 | F8 | F9 | F10 | F11 | F12) {
        return true;
    }
    if alt {
        return true;
    }
    ctrl && !matches!(key, A | C | V | X | Z | Y | ArrowLeft | ArrowRight | Home | End | Backspace | Delete | Space)
}

fn key_matches(name: &str, key: egui::Key) -> bool {
    let n = name.to_ascii_lowercase();
    let alias = match n.as_str() {
        "enter" | "return" => Some(egui::Key::Enter),
        "left" => Some(egui::Key::ArrowLeft),
        "right" => Some(egui::Key::ArrowRight),
        "up" => Some(egui::Key::ArrowUp),
        "down" => Some(egui::Key::ArrowDown),
        "del" | "delete" => Some(egui::Key::Delete),
        "esc" | "escape" => Some(egui::Key::Escape),
        "plus" => Some(egui::Key::Plus),
        "equals" => Some(egui::Key::Equals),
        "minus" => Some(egui::Key::Minus),
        "comma" => Some(egui::Key::Comma),
        "space" => Some(egui::Key::Space),
        "pageup" => Some(egui::Key::PageUp),
        "pagedown" => Some(egui::Key::PageDown),
        _ => None,
    };
    if let Some(a) = alias {
        return a == key;
    }
    key.name().eq_ignore_ascii_case(name) || key.symbol_or_name().eq_ignore_ascii_case(name)
}
