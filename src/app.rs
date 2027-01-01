//! Application controller: owns the workspace and services, routes keys to commands,
//! lays out the window, and executes actions emitted by the UI after each frame.

use crate::commands::{Action, Chord, CommandId};
use crate::config::{self, Config, FolderRule, Session, UserData};
use crate::fs::archive::{self, ArchiveFormat};
use crate::fs::arrangements::{self, Arrangements};
use crate::fs::canvas::Canvas;
use crate::fs::clipboard::{FileClipboard, shell_quote};
use crate::fs::dirload::{DirEvent, DirService, LoadRequest};
use crate::fs::ops::{JobId, JobState, OpEvent, OpRequest, OpService, SelectedSources, UndoRecord};
use crate::fs::templates::TemplateNode;
use crate::fs::{launch, mounts, templates};
use crate::model::{GroupBy, Mount, ScanState, SortKey, ViewMode};
use crate::ui::dialogs::{Dialog, PromptKind};
use crate::ui::inspector::InspectorState;
use crate::ui::tips::Tip;
use crate::ui::{self, Popup, Shared, Theme};
use crate::workspace::{Axis, Destination, Edge, Field, PanelId, Tab, TabId, Workspace};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Result slot for work done on a helper thread, with an in-flight guard so a hung
/// filesystem can't make us pile up threads.
pub struct Background<T> {
    slot: Arc<Mutex<Option<T>>>,
    busy: Arc<std::sync::atomic::AtomicBool>,
}

impl<T: Send + 'static> Background<T> {
    fn new() -> Self {
        Background {
            slot: Arc::new(Mutex::new(None)),
            busy: Arc::new(Default::default()),
        }
    }

    /// Run `f` on a helper thread unless a previous run is still in flight.
    fn spawn(&self, ctx: &egui::Context, f: impl FnOnce() -> T + Send + 'static) {
        use std::sync::atomic::Ordering;
        if self.busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let (slot, busy, ctx) = (self.slot.clone(), self.busy.clone(), ctx.clone());
        std::thread::spawn(move || {
            let v = f();
            if let Ok(mut s) = slot.lock() {
                *s = Some(v);
            }
            busy.store(false, Ordering::Release);
            crate::ui::wake::request(&ctx);
        });
    }

    fn take(&self) -> Option<T> {
        self.slot.try_lock().ok().and_then(|mut s| s.take())
    }
}

pub struct Toast {
    pub text: String,
    pub until: Instant,
    pub error: bool,
}

pub struct FilespaceApp {
    arrangements: Arrangements,
    arrangement_writer: arrangements::Writer,
    pub ws: Workspace,
    pub cfg: Config,
    pub user: UserData,
    pub theme: Theme,
    pub dirs: DirService,
    pub ops: OpService,
    pub assets: ui::assets::AssetCache,
    pub diagnostics: ui::diagnostics::Diagnostics,
    pub clipboard: FileClipboard,
    pub inspector: InspectorState,
    pub popup: Option<Popup>,
    /// Questions waiting for the open dialog to close.
    prompts: std::collections::VecDeque<Dialog>,
    /// Move / Copy / Link menu at the pointer after a drop ([`Action::AskDrop`]).
    drop_menu: Option<DropMenu>,
    /// Further drop menus waiting (drops from other apps can arrive while one is open).
    queued_menus: std::collections::VecDeque<DropMenu>,
    /// When the last one was answered (in egui's time).
    drop_answered: f64,
    /// Target of a native drop released while its uri list is still being read.
    pending_drops: Vec<PendingDrop>,
    landing_jobs: std::collections::HashMap<JobId, DropPlacement>,
    pub actions: Vec<Action>,
    pub toasts: Vec<Toast>,
    pub templates: Vec<TemplateNode>,
    pub templates_scanned: Option<Instant>,
    mounts_bg: Background<Vec<Mount>>,
    templates_bg: Background<(PathBuf, Vec<TemplateNode>, bool)>,
    /// Where they are, as of the last scan: finding out reads a file.
    templates_dir: Option<PathBuf>,
    templates_dir_exists: bool,
    scripts_bg: Background<Vec<crate::fs::scripts::ScriptNode>>,
    scripts_scanned: Option<Instant>,
    /// Messages from helper threads (trash restore/empty): (text, is_error, folders to reload).
    bg_tx: crossbeam_channel::Sender<(String, bool, Vec<PathBuf>)>,
    bg_rx: crossbeam_channel::Receiver<(String, bool, Vec<PathBuf>)>,
    /// Files that a helper thread could not open: (path, opened alone, why).
    failed_tx: crossbeam_channel::Sender<(PathBuf, bool, String)>,
    failed_rx: crossbeam_channel::Receiver<(PathBuf, bool, String)>,
    egui_ctx: egui::Context,
    egui_fonts: bool,
    pub mounts_cache: Vec<Mount>,
    pub mounts_refreshed: Option<Instant>,
    pub places: Vec<(String, PathBuf)>,
    pub undo_stack: Vec<UndoRecord>,
    pub bindings: Vec<(Chord, CommandId)>,
    /// Config + desktop settings + egui system-dark + version of the user's schemes the theme was last applied for.
    applied_cfg: Option<(Config, crate::desktop::DesktopSettings, bool, u64)>,
    /// Latest desktop appearance (fonts, icon theme, accent, dark mode, window buttons).
    pub desktop: crate::desktop::DesktopSettings,
    desktop_watcher: crate::desktop::DesktopWatcher,
    user_dirty: bool,
    cfg_dirty: bool,
    last_save: Instant,
    stores: config::Stores,
    /// Templates enter inline rename. Convert and Trim select their outputs.
    result_tabs: std::collections::HashMap<JobId, (TabId, bool)>,
    /// What each job that isn't done yet deletes. It is still shown, in any tab, but can't be next.
    deleting: std::collections::HashMap<JobId, HashSet<PathBuf>>,
    /// A pinned Inspector follows its conversion even if the output extension changes.
    pinned_conversions: std::collections::HashMap<JobId, (PathBuf, PathBuf)>,
    /// Move jobs created by pasting a cut, with the clipboard generation they consumed;
    /// that clipboard content is cleared only if the move completes.
    cut_jobs: std::collections::HashMap<JobId, u64>,
    watched: HashSet<PathBuf>,
    /// Tabs alive last frame; scans of tabs that disappear are cancelled.
    known_tabs: HashSet<TabId>,
    automation: Option<crate::automation::Automation>,
    /// Wayland drag and drop with other applications (None on X11 or if unavailable).
    native_dnd: Option<crate::native_dnd::NativeDnd>,
    window_title: String,
    /// The field that had the keyboard at the end of the last pass.
    keyboard_was_at: Option<egui::Id>,
    started: Instant,
    reported_ready: bool,
}

impl FilespaceApp {
    /// Show a web address given on the command line.
    pub fn open_web(&mut self, address: crate::fs::web::Address) {
        self.actions.push(Action::OpenWeb(address));
    }

    /// Select these files, each in a tab with the folder that it is in. The one of the first file is open already, and
    /// still being read.
    pub fn select_at_start(&mut self, mut files: Vec<PathBuf>) {
        // (which folder a ".." means isn't known if the one before it isn't there)
        let mut unknown = Vec::new();
        files.retain(|file| match crate::launch_args::split_after_dots(file) {
            Some([folder, _]) if unknown.contains(&folder) => false,
            Some([folder, _]) => {
                unknown.push(folder);
                false
            }
            None => true,
        });
        for folder in unknown {
            let why = "it isn't there, or doesn't respond";
            self.toast_err(format!("Cannot open {}: {why}", folder.display()));
        }
        let mut folders: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
        for file in files {
            let folder = file.parent().unwrap_or(&file);
            match folders.iter_mut().find(|(known, _)| known == folder) {
                Some((_, files)) => files.push(file),
                None => folders.push((folder.into(), vec![file])),
            }
        }
        let paths: Vec<_> = folders.iter().map(|(folder, _)| folder.clone()).collect();
        for ((folder, files), is_dir) in folders.into_iter().zip(probe_dirs(&paths)) {
            if self.ws.tab().location == folder {
                let tab = self.ws.tab_mut();
                (tab.pending_select, tab.reveal) = (files, true);
                continue;
            }
            let why = match is_dir {
                Ok(true) => {
                    // (not with `navigate`: if this is a file by now, it is an error in the tab)
                    let prefs = self.prefs_for_new_location(&folder, Some(self.ws.tab().id));
                    let mut tab = Tab::new(folder, prefs);
                    (tab.pending_select, tab.reveal) = (files, true);
                    let id = tab.id;
                    self.ws.focused_panel_mut().tabs.push(tab);
                    self.load_tab(id);
                    continue;
                }
                Ok(false) => "it is not a folder".into(),
                Err(why) => why,
            };
            self.toast_err(format!("Cannot open {}: {why}", folder.display()));
        }
    }

    pub fn new(cc: &eframe::CreationContext<'_>, start: Option<PathBuf>) -> FilespaceApp {
        let mut app = Self::new_with_context(cc.egui_ctx.clone(), start, true);
        app.native_dnd = crate::native_dnd::NativeDnd::new(cc);
        if let Some(window) = cc.winit_window() {
            ui::outside::install(&cc.egui_ctx, window);
        }
        app
    }

    /// Shared controller initialization. A native frontend can reuse the services without
    /// creating an egui window, font atlas, tessellator, or GPU renderer.
    pub fn new_with_context(
        ctx: egui::Context,
        start: Option<PathBuf>,
        egui_fonts: bool,
    ) -> FilespaceApp {
        let (stores, cfg_loaded, user_loaded, session_loaded) =
            config::Stores::open(&config::config_dir());
        let mut cfg = cfg_loaded.value;
        let cfg_migrated = cfg.migrate_appearance();
        // the first reading takes a few ms; waiting briefly avoids a flash of the fallback theme
        let mut desktop_watcher = crate::desktop::DesktopWatcher::new(ctx.clone());
        let desktop = desktop_watcher
            .wait_first(Duration::from_millis(300))
            .unwrap_or_default();
        let user = user_loaded.value;
        let session = session_loaded.value;

        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        let ws = match (
            &start,
            session.layout.as_ref().and_then(Workspace::from_layout),
        ) {
            (None, Some(ws)) => ws,
            (Some(p), _) => Workspace::new(p.clone(), user.prefs_for(p, &cfg.default_view)),
            (None, None) => Workspace::new(home.clone(), user.prefs_for(&home, &cfg.default_view)),
        };

        let bg_channel = crossbeam_channel::unbounded();
        let failed_channel = crossbeam_channel::unbounded();
        let mut app = FilespaceApp {
            arrangement_writer: Default::default(),
            arrangements: arrangements::path()
                .map(|p| Arrangements::load(&p))
                .unwrap_or_default(),
            dirs: DirService::new(ctx.clone()),
            ops: OpService::new(ctx.clone()),
            diagnostics: Default::default(),
            assets: ui::assets::AssetCache::new(ctx.clone(), cfg.asset_cache_mb),
            theme: Theme::filespace_dark(),
            ws,
            cfg,
            user,
            clipboard: FileClipboard::default(),
            inspector: InspectorState {
                fit: true,
                zoom: 1.0,
                show_properties: true,
                ..Default::default()
            },
            popup: None,
            prompts: Default::default(),
            drop_menu: None,
            queued_menus: Default::default(),
            drop_answered: f64::NEG_INFINITY,
            pending_drops: Vec::new(),
            landing_jobs: Default::default(),
            actions: Vec::new(),
            toasts: Vec::new(),
            templates: Vec::new(),
            templates_scanned: None,
            mounts_bg: Background::new(),
            templates_bg: Background::new(),
            templates_dir: None,
            templates_dir_exists: false,
            scripts_bg: Background::new(),
            scripts_scanned: None,
            bg_tx: bg_channel.0,
            bg_rx: bg_channel.1,
            failed_tx: failed_channel.0,
            failed_rx: failed_channel.1,
            egui_ctx: ctx.clone(),
            egui_fonts,
            mounts_cache: Vec::new(),
            mounts_refreshed: None,
            places: mounts::user_places(),
            undo_stack: Vec::new(),
            bindings: Vec::new(),
            applied_cfg: None,
            desktop: desktop.clone(),
            desktop_watcher,
            user_dirty: user_loaded.rewrite,
            cfg_dirty: cfg_migrated || cfg_loaded.rewrite,
            last_save: Instant::now(),
            stores,
            result_tabs: Default::default(),
            deleting: Default::default(),
            pinned_conversions: Default::default(),
            cut_jobs: Default::default(),
            watched: HashSet::new(),
            known_tabs: HashSet::new(),
            automation: if egui_fonts {
                crate::automation::Automation::from_env()
            } else {
                None
            },
            native_dnd: None,
            window_title: String::new(),
            keyboard_was_at: None,
            started: Instant::now(),
            reported_ready: false,
        };
        ctx.add_plugin(ui::presses::Presses::default());
        // parse .desktop files off the UI thread so the first "Open With" is instant
        std::thread::spawn(launch::warm_cache);
        if egui_fonts {
            ui::install_desktop_fonts(&ctx, &desktop);
        }
        app.assets.icons.set_theme(&desktop.icon_theme);
        for err in [
            cfg_loaded.message,
            user_loaded.message,
            session_loaded.message,
        ]
        .into_iter()
        .flatten()
        {
            app.toast_err(err);
        }
        app.load_all_probed();
        app
    }

    /// Drain background work and actions without drawing any egui widgets.
    #[allow(dead_code)] // consumed by the optional GPUI binary
    pub fn native_tick(&mut self) {
        let ctx = self.egui_ctx.clone();
        self.apply_config(&ctx);
        self.process_events();
        self.refresh_mounts();
        self.refresh_templates(false);
        self.refresh_scripts();
        while let Ok((msg, err, reload)) = self.bg_rx.try_recv() {
            if err {
                self.toast_err(msg)
            } else {
                self.toast(msg)
            }
            let ids: Vec<_> = self
                .ws
                .all_tabs()
                .filter(|t| reload.iter().any(|d| t.affected_by(d)))
                .map(|t| t.id)
                .collect();
            for id in ids {
                self.refresh_tab(id);
            }
        }
        // actions index listings through `visible`; bring it up to date with new listings first
        self.recompute_visible();
        for _ in 0..8 {
            if self.actions.is_empty() {
                break;
            }
            for action in std::mem::take(&mut self.actions) {
                self.execute(&ctx, action);
            }
        }
        self.recompute_visible();
        self.update_watches();
        self.save_state(false);
        self.toasts.retain(|t| t.until > Instant::now());
    }

    #[allow(dead_code)] // consumed by the optional GPUI binary
    pub fn native_config_changed(&mut self) {
        let reload = self.applied_cfg.as_ref().is_some_and(|(old, ..)| {
            old.show_hidden != self.cfg.show_hidden || old.search_ignore != self.cfg.search_ignore
        });
        self.cfg_dirty = true;
        if reload {
            self.reload_all();
        }
    }
    #[allow(dead_code)] // consumed by the optional GPUI binary
    pub fn native_save(&mut self) {
        self.save_state(true);
    }

    // ------------------------------------------------------------------ helpers

    pub fn toast(&mut self, text: impl Into<String>) {
        self.toasts.push(Toast {
            text: text.into(),
            until: Instant::now() + Duration::from_secs(4),
            error: false,
        });
    }
    pub fn toast_err(&mut self, text: impl Into<String>) {
        self.toasts.push(Toast {
            text: text.into(),
            until: Instant::now() + Duration::from_secs(7),
            error: true,
        });
    }

    fn tab_mut(&mut self, id: TabId) -> Option<&mut Tab> {
        self.ws.find_tab_mut(id)
    }

    fn load_tab(&mut self, id: TabId) {
        self.request_listing(id, false);
    }

    fn refresh_tab(&mut self, id: TabId) {
        self.request_listing(id, true);
    }

    fn request_listing(&mut self, id: TabId, refresh: bool) {
        let show_hidden = self.cfg.show_hidden;
        let ignore = self.cfg.search_ignore.clone();
        let highlight = self.egui_fonts
            && self.cfg.highlight_new_files
            && self.ws.panels.iter().any(|panel| panel.tab().id == id);
        let Some(tab) = self.ws.find_tab_mut(id) else {
            return;
        };
        crate::new_files::NewFiles::begin_load(tab, refresh, highlight);
        tab.generation += 1;
        // A ready directory remains usable while its replacement is being enumerated.
        if !(refresh && tab.listing.state == ScanState::Done && !tab.query.flatten) {
            tab.listing.state = ScanState::Loading;
        }
        tab.rescan_pending = false;
        // keep old tree children visible until the fresh replies replace them
        let generation = tab.generation;
        let req = LoadRequest {
            tab: tab.id,
            generation: tab.generation,
            path: tab.location.clone(),
            flatten: tab.query.flatten,
            show_hidden,
            ignore,
            starred: self.user.starred.to_vec(),
        };
        let expanded: Vec<PathBuf> =
            if matches!(tab.prefs.mode, ViewMode::Tree | ViewMode::Columns) && !tab.query.flatten {
                tab.watched_children().cloned().collect()
            } else {
                vec![]
            };
        self.dirs.load(req);
        for d in expanded {
            self.dirs.load_children(id, generation, d, show_hidden);
        }
    }

    fn reload_all(&mut self) {
        let ids: Vec<TabId> = self.ws.all_tabs().map(|t| t.id).collect();
        for id in ids {
            self.load_tab(id);
        }
    }

    /// Load every tab of a restored session or layout. Locations are probed first (in
    /// parallel, 400 ms at most) so a tab on a dead network mount shows an error instead of
    /// tying up a load worker.
    fn load_all_probed(&mut self) {
        let tabs: Vec<(TabId, PathBuf)> = self
            .ws
            .all_tabs()
            .map(|t| (t.id, t.location.clone()))
            .collect();
        let paths: Vec<PathBuf> = tabs
            .iter()
            .map(|(_, p)| p.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let probed: std::collections::HashMap<PathBuf, Result<bool, String>> =
            paths.iter().cloned().zip(probe_dirs(&paths)).collect();
        for (id, path) in tabs {
            match &probed[&path] {
                Err(e) if e == NOT_RESPONDING => {
                    if let Some(t) = self.tab_mut(id) {
                        t.listing.state =
                            ScanState::Error(format!("{} is not responding", path.display()));
                    }
                }
                _ => self.load_tab(id),
            }
        }
    }

    fn other_panel(&self) -> Option<PanelId> {
        let order = self.ws.panel_order();
        if order.len() < 2 {
            return None;
        }
        let i = order
            .iter()
            .position(|p| *p == self.ws.focused)
            .unwrap_or(0);
        Some(order[(i + 1) % order.len()])
    }

    /// Navigate according to design doc 6.2: validate first, never wipe a usable panel.
    /// Returns the tab that now shows the location.
    fn navigate(
        &mut self,
        tab: Option<TabId>,
        path: PathBuf,
        mut dest: Destination,
    ) -> Option<TabId> {
        let path = normalize(&path);
        let is_dir = match probe_dir(&path) {
            Ok(d) => d,
            Err(e) => {
                self.toast_err(format!("Cannot open {}: {e}", path.display()));
                return None;
            }
        };
        if !is_dir {
            // A file: open its folder and put the cursor on it.
            let parent = path.parent()?.to_path_buf();
            let changed = self.navigate(tab, parent, dest)?;
            if let Some(t) = self.tab_mut(changed) {
                t.pending_cursor = Some(path.clone());
                set_cursor_if_present(t, &path);
            }
            return Some(changed);
        }
        let tab_id = tab
            .filter(|id| self.ws.all_tabs().any(|t| t.id == *id))
            .unwrap_or_else(|| self.ws.tab().id);
        let (locked, same) = self
            .ws
            .all_tabs()
            .find(|t| t.id == tab_id)
            .map(|t| (t.locked, t.location == path && !t.query.flatten))
            .unwrap_or((false, false));
        if dest == Destination::CurrentTab {
            if same {
                if crate::fs::starred::is_virtual(&path) {
                    self.load_tab(tab_id);
                }
                return Some(tab_id);
            }
            if locked {
                dest = Destination::NewTab;
            }
        }
        let prefs = self.prefs_for_new_location(&path, Some(tab_id));
        let result = match dest {
            Destination::CurrentTab => {
                let t = self.tab_mut(tab_id)?;
                let came_from = t.location.clone();
                remember_cursor(t);
                t.column_navigate(&path);
                t.location = path.clone();
                t.push_history(&path);
                reset_for_location(t, prefs);
                t.pending_cursor = t.remembered_cursor.get(&path).cloned();
                // going up: put the cursor on the folder we came from
                if came_from.parent() == Some(path.as_path()) {
                    t.pending_cursor = Some(came_from);
                }
                self.load_tab(tab_id);
                Some(tab_id)
            }
            Destination::NewTab | Destination::BackgroundTab => {
                let t = Tab::new(path.clone(), prefs);
                let id = t.id;
                // open next to the originating tab, in its panel
                let pidx = self
                    .ws
                    .panels
                    .iter()
                    .position(|p| p.tabs.iter().any(|t| t.id == tab_id))
                    .unwrap_or_else(|| {
                        self.ws
                            .panels
                            .iter()
                            .position(|p| p.id == self.ws.focused)
                            .unwrap_or(0)
                    });
                let p = &mut self.ws.panels[pidx];
                let at = p
                    .tabs
                    .iter()
                    .position(|t| t.id == tab_id)
                    .map(|i| i + 1)
                    .unwrap_or(p.active + 1)
                    .min(p.tabs.len());
                p.tabs.insert(at, t);
                if p.active >= at && dest == Destination::BackgroundTab {
                    p.active += 1;
                }
                if dest == Destination::NewTab {
                    p.active = at;
                    self.ws.focused = p.id;
                }
                self.load_tab(id);
                Some(id)
            }
            Destination::SplitRight | Destination::SplitBottom => {
                let axis = if dest == Destination::SplitRight {
                    Axis::Horizontal
                } else {
                    Axis::Vertical
                };
                let t = Tab::new(path.clone(), prefs);
                let id = t.id;
                let target = self
                    .ws
                    .panels
                    .iter()
                    .find(|p| p.tabs.iter().any(|t| t.id == tab_id))
                    .map(|p| p.id)
                    .unwrap_or(self.ws.focused);
                self.ws.split(target, t, axis, false);
                self.load_tab(id);
                Some(id)
            }
            Destination::NewWindow => {
                if let Err(e) = launch::new_window(&path) {
                    self.toast_err(format!("Could not open window: {e}"));
                }
                None
            }
        };
        if self.cfg.track_recents && !crate::fs::starred::is_virtual(&path) {
            self.user.push_recent(&path);
            self.user_dirty = true;
        }
        result
    }

    /// View for a folder being opened: its saved view if any; otherwise, per the
    /// "Display newly opened folders as" option, the view of the tab we come from or a
    /// fixed mode.
    fn prefs_for_new_location(&self, path: &Path, from: Option<TabId>) -> crate::model::ViewPrefs {
        if crate::fs::recent::is_recent(path) {
            let mut prefs = self.cfg.default_view.clone();
            prefs.mode = ViewMode::Grid;
            let source = from.and_then(|id| self.ws.all_tabs().find(|t| t.id == id));
            prefs.free_placement = source.map_or(prefs.free_placement, Tab::free_requested);
            let manual = source.map_or(prefs.sort.key, |t| t.prefs.sort.key) == SortKey::Manual;
            prefs.sort = crate::model::SortSpec {
                key: if manual {
                    SortKey::Manual
                } else {
                    SortKey::Activity
                },
                ascending: manual,
            };
            return prefs;
        }
        if let Some(saved) = self.user.rule_for(path) {
            return saved;
        }
        let current = from
            .and_then(|id| self.ws.all_tabs().find(|t| t.id == id))
            .map(|t| t.prefs.clone());
        match self.cfg.new_folder_view.mode() {
            None => current.unwrap_or_else(|| self.cfg.default_view.clone()),
            Some(mode) => {
                let mut p = current.unwrap_or_else(|| self.cfg.default_view.clone());
                p.mode = mode;
                p
            }
        }
    }

    /// Back/Forward. Skips history entries that no longer exist; a locked tab opens the
    /// target in a new tab instead of moving.
    fn history_step(&mut self, delta: isize) {
        let t = self.ws.tab();
        let tab_id = t.id;
        let locked = t.locked;
        let mut pos = t.history_pos as isize;
        let entries = t.history.clone();
        // each probe of an unresponsive folder blocks this frame for 400 ms: give up after a few
        let mut slow = 0;
        let mut dead: HashSet<&PathBuf> = HashSet::new();
        let target = loop {
            pos += delta;
            if pos < 0 || pos as usize >= entries.len() {
                if entries.len() > 1 {
                    self.toast("No more history in that direction");
                }
                return;
            }
            let p = &entries[pos as usize];
            if dead.contains(p) {
                continue;
            }
            match probe_dir(p) {
                Ok(true) => break p.clone(),
                Err(e) if e == NOT_RESPONDING => {
                    slow += 1;
                    if slow >= 3 {
                        self.toast_err(format!("{} is not responding", p.display()));
                        return;
                    }
                }
                _ => {}
            }
            dead.insert(p);
        };
        if locked {
            self.navigate(Some(tab_id), target, Destination::NewTab);
            return;
        }
        let prefs = self.prefs_for_new_location(&target, Some(tab_id));
        let t = self.ws.tab_mut();
        let came_from = t.location.clone();
        remember_cursor(t);
        t.history_pos = pos as usize;
        t.column_navigate(&target);
        t.location = target.clone();
        reset_for_location(t, prefs);
        t.pending_cursor = t.remembered_cursor.get(&target).cloned();
        if t.pending_cursor.is_none() && came_from.parent() == Some(target.as_path()) {
            t.pending_cursor = Some(came_from);
        }
        self.load_tab(tab_id);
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
        let group = t.prefs.group;
        f(&mut t.prefs);
        if (t.prefs.sort.key == SortKey::Manual || t.free_requested())
            && t.prefs.group != GroupBy::None
            && t.prefs.group != group
        {
            // (icons that flow because of a filter are sorted by what was chosen)
            if t.prefs.sort.key == SortKey::Manual || t.free_active() {
                t.prefs.sort = Default::default();
            }
            t.prefs.free_placement = false;
        }
        t.prefs_dirty = true;
        t.visible_dirty = true;
        t.scroll_to_cursor = true;
        let reload = before != t.prefs.mode && t.prefs.mode == ViewMode::Tree;
        let id = t.id;
        if reload {
            self.load_tab(id);
        }
    }

    fn reorder(&mut self, id: TabId, paths: Vec<PathBuf>, before: Option<PathBuf>) {
        let Some(t) = self.ws.find_tab_mut(id) else {
            return;
        };
        if t.free_requested()
            || t.prefs.sort.key != SortKey::Manual
            || arrangements::unavailable(t).is_some()
        {
            return;
        }
        if self
            .arrangements
            .reorder(&t.location, &t.listing.entries, &paths, before.as_deref())
        {
            t.scroll_to_cursor = true;
            for t in self.ws.all_tabs_mut() {
                t.visible_dirty = true;
            }
        }
    }

    fn move_selection(&mut self, earlier: bool) {
        let t = self.ws.tab();
        if t.free_requested() || t.prefs.sort.key != SortKey::Manual {
            self.toast("Choose Manual order first.");
            return;
        }
        if let Some(reason) = arrangements::unavailable(t) {
            self.toast(reason);
            return;
        }
        if !matches!(
            t.prefs.mode,
            ViewMode::Details | ViewMode::List | ViewMode::Grid
        ) {
            self.toast("Use Details, List or Icons to reorder items.");
            return;
        }
        let paths = t.targets();
        let selected: HashSet<_> = paths.iter().map(PathBuf::as_path).collect();
        let order: Vec<_> = t
            .visible
            .order
            .iter()
            .map(|&i| t.listing.entries[i].path.as_path())
            .collect();
        let gap = if earlier {
            order
                .iter()
                .position(|p| selected.contains(p))
                .and_then(|i| i.checked_sub(1))
        } else {
            order
                .iter()
                .rposition(|p| selected.contains(p))
                .filter(|&i| i + 1 < order.len())
                .map(|i| i + 2)
        };
        if let Some(gap) = gap {
            self.reorder(t.id, paths, order.get(gap).map(|p| p.to_path_buf()));
        }
    }

    fn clean_canvas(&mut self, cmd: CommandId) {
        let t = self.ws.tab_mut();
        if !t.free_active() {
            self.toast("Choose Free placement in an unfiltered icon grid.");
            return;
        }
        let Some(current) = t.canvas.as_ref() else {
            return;
        };
        let mut canvas = (**current).clone();
        match cmd {
            CommandId::SnapIcons => {
                canvas.snap = !canvas.snap;
                if canvas.snap {
                    canvas.clean();
                }
                // A preference change alone needn't materialize a new folder layout.
                if self.arrangements.canvas(&t.location).is_none() {
                    t.canvas = Some(Arc::new(canvas));
                    t.visible_dirty = true;
                    return;
                }
            }
            CommandId::CleanIconsByName => {
                canvas.points.clear();
                if let Some(geometry) = &t.canvas_geometry {
                    canvas.columns = geometry.columns;
                }
                canvas.reconcile(&t.listing.entries, self.cfg.show_hidden);
            }
            _ => canvas.clean(),
        }
        if *current.as_ref() != canvas {
            self.arrangements.set_canvas(&t.location, canvas);
            for t in self.ws.all_tabs_mut() {
                t.visible_dirty = true;
            }
        }
    }

    fn toggle_sort(&mut self, key: SortKey) {
        let tab = self.ws.tab_mut();
        crate::query::sort_by(tab, crate::query::sorted_by(tab, key));
        self.set_view(|_| {});
    }

    fn copy_text(&mut self, ctx: &egui::Context, text: String) {
        let n = text.lines().count();
        ctx.copy_text(text);
        self.toast(if n == 1 {
            "Copied path".to_string()
        } else {
            format!("Copied {n} paths")
        });
    }

    // ------------------------------------------------------------------ commands

    fn run(&mut self, ctx: &egui::Context, id: CommandId) {
        use CommandId::*;
        if crate::fs::starred::is_virtual(&self.current_dir())
            && matches!(
                id,
                NewFolder
                    | NewFile
                    | NewFromTemplate
                    | Paste
                    | OpenTerminal
                    | AddBookmark
                    | ExtractHere
                    | Compress
                    | ToggleExpand
            )
        {
            self.toast("Choose a folder for this action; Recent is a collection of files.");
            return;
        }
        match id {
            GoBack => self.history_step(-1),
            GoForward => self.history_step(1),
            GoUp => {
                let loc = self.current_dir();
                if crate::fs::starred::is_virtual(&loc) {
                    if let Some(home) = dirs::home_dir() {
                        self.navigate(None, home, Destination::CurrentTab);
                    }
                } else if let Some(p) = loc.parent() {
                    self.navigate(None, p.to_path_buf(), Destination::CurrentTab);
                }
            }
            GoHome => {
                if let Some(h) = dirs::home_dir() {
                    self.navigate(None, h, Destination::CurrentTab);
                }
            }
            GoTo => {
                if self.egui_fonts && !self.cfg.breadcrumb_popup {
                    self.ws.tab_mut().type_in(Field::Path);
                } else {
                    self.popup = Some(Popup::GoTo(ui::goto::GoToState::new(self.current_dir())));
                }
            }
            JumpToTop => self.ws.tab_mut().jump_to(Edge::Top),
            JumpToBottom => self.ws.tab_mut().jump_to(Edge::Bottom),
            OpenItem => {
                let targets = self.targets();
                let alone = targets.len() == 1;
                let dest = if alone {
                    Destination::CurrentTab
                } else {
                    Destination::BackgroundTab
                };
                let Some(dirs) = self.are_dirs(&targets) else {
                    return;
                };
                for (p, is_dir) in targets.into_iter().zip(dirs) {
                    if is_dir {
                        self.navigate(None, p, dest);
                    } else {
                        self.open_file(&p, alone);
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
                let mut target = self
                    .ws
                    .tab()
                    .cursor
                    .clone()
                    .unwrap_or_else(|| self.current_dir());
                let Some(is_dir) = self.are_dirs(std::slice::from_ref(&target)) else {
                    return;
                };
                if is_dir == [false] {
                    target = target.parent().map(Path::to_path_buf).unwrap_or(target);
                }
                self.navigate(None, target, dest);
            }
            OpenContainingFolder => {
                if let Some(c) = self.ws.tab().cursor.clone() {
                    self.actions.push(Action::Reveal {
                        path: c,
                        dest: Destination::CurrentTab,
                    });
                }
            }
            Refresh => {
                let t = self.ws.tab();
                let id = t.id;
                let loc = t.location.clone();
                self.assets.retry_unfinished();
                self.dirs.invalidate_stats_tree(&loc);
                self.templates_scanned = None;
                self.refresh_tab(id);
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
                p.active = if id == NextTab {
                    (p.active + 1) % n
                } else {
                    (p.active + n - 1) % n
                };
            }
            MoveTabLeft | MoveTabRight => {
                let p = self.ws.focused_panel_mut();
                let i = p.active;
                let j = if id == MoveTabLeft {
                    i.checked_sub(1)
                } else {
                    Some(i + 1).filter(|j| *j < p.tabs.len())
                };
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
                    if close && !t.locked {
                        closed.push(t.snapshot())
                    } else {
                        kept.push(t)
                    }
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
                self.popup = Some(Popup::Dialog(Dialog::SearchTabs {
                    text: String::new(),
                    selected: 0,
                    just_opened: true,
                }))
            }
            SplitRight | SplitBottom => {
                let loc = self.current_dir();
                let d = if id == SplitRight {
                    Destination::SplitRight
                } else {
                    Destination::SplitBottom
                };
                self.navigate(None, loc, d);
            }
            ClosePanel => {
                let f = self.ws.focused;
                self.ws.close_panel(f);
            }
            FocusNextPanel | FocusPrevPanel => {
                let order = self.ws.panel_order();
                let i = order
                    .iter()
                    .position(|p| *p == self.ws.focused)
                    .unwrap_or(0);
                let n = order.len();
                self.ws.focused = order[if id == FocusNextPanel {
                    (i + 1) % n
                } else {
                    (i + n - 1) % n
                }];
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
            ViewColumns => self.set_view(|p| p.mode = ViewMode::Columns),
            ToggleDiagnostics => {
                self.cfg.show_diagnostics = !self.cfg.show_diagnostics;
                self.cfg_dirty = true;
            }
            ViewTree => self.set_view(|p| p.mode = ViewMode::Tree),
            ZoomIn => self.set_view(|p| p.zoom = (p.zoom * 1.25).min(256.0)),
            ZoomOut => self.set_view(|p| p.zoom = (p.zoom / 1.25).max(16.0)),
            ZoomReset => {
                let z = self.cfg.default_view.zoom;
                self.set_view(|p| p.zoom = z)
            }
            FreePlacement => {
                let t = self.ws.tab();
                if t.prefs.mode != ViewMode::Grid {
                    self.toast("Choose Icons to use free placement.");
                } else if let Some(reason) = arrangements::unavailable(t) {
                    self.toast(reason);
                } else {
                    self.set_view(|p| {
                        p.free_placement = !p.free_placement;
                        if p.free_placement {
                            p.group = GroupBy::None
                        }
                    });
                }
            }
            SnapIcons | CleanIcons | CleanIconsByName => self.clean_canvas(id),
            SortManual => {
                if let Some(reason) = arrangements::unavailable(self.ws.tab()) {
                    self.toast(reason);
                } else {
                    self.set_view(|p| {
                        p.free_placement = false;
                        p.group = GroupBy::None;
                        p.sort = crate::model::SortSpec {
                            key: SortKey::Manual,
                            ascending: true,
                        };
                    });
                }
            }
            MoveEarlier | MoveLater => self.move_selection(id == MoveEarlier),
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
                let s = if self.cfg.show_hidden {
                    "Showing hidden files"
                } else {
                    "Hiding hidden files"
                };
                self.toast(s);
            }
            ToggleHighlightNewFiles => {
                self.cfg.highlight_new_files = !self.cfg.highlight_new_files;
                self.cfg_dirty = true;
            }
            ToggleFoldersFirst => {
                self.cfg.folders_first = !self.cfg.folders_first;
                self.cfg_dirty = true;
            }
            ToggleExtensions => {
                self.cfg.show_extensions = !self.cfg.show_extensions;
                self.cfg_dirty = true;
            }
            ToggleSharedBeginnings => {
                self.cfg.shorten_shared_beginnings = !self.cfg.shorten_shared_beginnings;
                self.cfg_dirty = true;
            }
            ToggleLongNames => {
                use crate::config::LongNames::*;
                self.cfg.long_names = match self.cfg.long_names {
                    CutEnd => CutMiddle,
                    CutMiddle => CutEnd,
                };
                self.cfg_dirty = true;
            }
            SharedBeginningThresholds => {
                let mut options = ui::options::OptionsState::new(&self.cfg);
                options.category = ui::options::Category::Files;
                options.search = "Shared beginning: minimum".into();
                self.popup = Some(Popup::Options(Box::new(options)));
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
                if !self.cfg.show_inspector {
                    self.inspector.stop_playback();
                }
                self.cfg_dirty = true;
            }
            AudioViewNone | AudioViewWaveform | AudioViewSpectrogram => {
                self.cfg.inspector_audio_view = match id {
                    AudioViewWaveform => ui::audio_visual::AudioView::Waveform,
                    AudioViewSpectrogram => ui::audio_visual::AudioView::Spectrogram,
                    _ => ui::audio_visual::AudioView::None,
                };
                self.cfg_dirty = true;
            }
            ModuleViewPattern | ModuleViewSamples | ModuleViewAudio => {
                self.cfg.inspector_module_view = match id {
                    ModuleViewSamples => ui::audio_visual::ModuleView::Samples,
                    ModuleViewAudio => ui::audio_visual::ModuleView::Audio,
                    _ => ui::audio_visual::ModuleView::Pattern,
                };
                self.cfg_dirty = true;
            }
            ToggleModuleCompact => {
                self.cfg.inspector_module_compact = !self.cfg.inspector_module_compact;
                self.cfg_dirty = true;
            }
            ToggleModuleFit => {
                self.cfg.inspector_module_fit = !self.cfg.inspector_module_fit;
                self.cfg_dirty = true;
            }
            ToggleOrientationGizmo => {
                self.cfg.show_orientation_gizmo = !self.cfg.show_orientation_gizmo;
                self.cfg_dirty = true;
            }
            ToggleInspectorFollowPlayhead => {
                let resumed = self.inspector.playback.resume_follow();
                self.cfg.inspector_follow_playhead = resumed || !self.cfg.inspector_follow_playhead;
                self.cfg_dirty = true;
            }
            ToggleInspectorKeepPlaying => {
                self.cfg.inspector_keep_playing = !self.cfg.inspector_keep_playing;
                self.cfg_dirty = true;
            }
            ToggleInspectorMarkdown => {
                self.cfg.inspector_markdown = !self.cfg.inspector_markdown;
                self.cfg_dirty = true;
            }
            ToggleInspectorKeepView => {
                self.cfg.inspector_keep_view = !self.cfg.inspector_keep_view;
                self.cfg_dirty = true;
            }
            TogglePreloadAudioViews => {
                self.cfg.preload_audio_views = !self.cfg.preload_audio_views;
                self.cfg_dirty = true;
            }
            TogglePreloadAudioNeighbors => {
                self.cfg.preload_audio_neighbors = !self.cfg.preload_audio_neighbors;
                self.cfg_dirty = true;
            }
            TogglePreloadOnHover => {
                self.cfg.preload_on_hover = !self.cfg.preload_on_hover;
                self.cfg_dirty = true;
            }
            TogglePreloadAroundCursor => {
                self.cfg.preload_around_cursor = !self.cfg.preload_around_cursor;
                self.cfg_dirty = true;
            }
            TogglePreloadFolderPreviews => {
                self.cfg.preload_folder_previews = !self.cfg.preload_folder_previews;
                self.cfg_dirty = true;
            }
            ToggleInspectorTrim => {
                if self.cfg.show_inspector {
                    self.inspector.toggle_trim(ctx);
                }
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
                self.user.folder_rules.insert(
                    loc,
                    FolderRule {
                        prefs,
                        recursive: id == SaveFolderViewTree,
                    },
                );
                self.user_dirty = true;
                self.toast("View saved for this folder");
            }
            ResetFolderView => {
                let loc = self.current_dir();
                self.user.folder_rules.remove(&loc);
                self.user_dirty = true;
                let prefs = self.user.prefs_for(&loc, &self.cfg.default_view);
                let t = self.ws.tab_mut();
                t.type_prefix = None;
                t.canvas = None;
                t.canvas_index = None;
                t.canvas_geometry = None;
                t.prefs = prefs;
                t.prefs_dirty = false;
                t.visible_dirty = true;
            }
            Filter => self.ws.tab_mut().type_in(Field::Filter),
            ToggleExpand => {
                let t = self.ws.tab_mut();
                t.query.flatten = !t.query.flatten;
                if t.query.flatten {
                    t.type_in(Field::Filter);
                }
                // (the tree has another order, and the files take a while to come)
                t.visible_dirty = true;
                let id = t.id;
                self.load_tab(id);
            }
            TypeFilter => self.ws.tab_mut().type_in(Field::Types),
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
                let paths: Vec<PathBuf> = t
                    .visible
                    .order
                    .iter()
                    .map(|&i| t.listing.entries[i].path.clone())
                    .collect();
                t.selection = paths.into_iter().collect();
            }
            SelectNone => self.ws.tab_mut().selection.clear(),
            InvertSelection => {
                let t = self.ws.tab_mut();
                let all: HashSet<PathBuf> = t
                    .visible
                    .order
                    .iter()
                    .map(|&i| t.listing.entries[i].path.clone())
                    .collect();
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
                    self.toast(format!(
                        "{} {n} item{}",
                        if id == Cut { "Cut" } else { "Copied" },
                        plural(n)
                    ));
                }
            }
            Paste => {
                if let Some(c) = self.clipboard.get() {
                    let dest_dir = self.current_dir();
                    if c.cut {
                        let clip_gen = self.clipboard.generation();
                        let job = self.ops.submit(OpRequest::Move {
                            sources: c.paths,
                            dest_dir,
                        });
                        self.cut_jobs.insert(job, clip_gen);
                    } else {
                        self.ops.submit(OpRequest::Copy {
                            sources: c.paths,
                            dest_dir,
                        });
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
                        CopyName => p
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default(),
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
                let dest_dir = self
                    .ws
                    .panel(other)
                    .map(|p| p.tab().location.clone())
                    .unwrap_or_default();
                let sources = self.targets();
                if sources.is_empty() {
                    return;
                }
                self.ops.submit(if id == CopyToOtherPanel {
                    OpRequest::Copy { sources, dest_dir }
                } else {
                    OpRequest::Move { sources, dest_dir }
                });
            }
            Rename => {
                let targets = self.targets();
                if targets.len() > 1 {
                    self.batch_rename(targets);
                } else if let Some(p) = targets.into_iter().next() {
                    if p.file_name().is_some_and(|n| n.to_str().is_none()) {
                        self.toast_err("This name is not valid UTF-8 and cannot be edited here");
                        return;
                    }
                    let name = p
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let t = self.ws.tab_mut();
                    t.cursor = Some(p.clone());
                    t.rename = Some(crate::workspace::InlineRename {
                        path: p,
                        text: name,
                        just_started: true,
                    });
                    t.scroll_to_cursor = true;
                }
            }
            BatchRename => {
                let mut targets = self.targets();
                if targets.len() <= 1 {
                    // batch-rename everything visible when nothing (or one) is selected
                    let t = self.ws.tab();
                    targets = t
                        .visible
                        .order
                        .iter()
                        .map(|&i| t.listing.entries[i].path.clone())
                        .collect();
                }
                if !targets.is_empty() {
                    self.batch_rename(targets);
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
                        then: Box::new(Action::TrashPaths(SelectedSources::capture(targets))),
                    });
                } else {
                    self.actions
                        .push(Action::TrashPaths(SelectedSources::capture(targets)));
                }
            }
            DeletePermanently => {
                let targets = self.targets();
                if targets.is_empty() {
                    return;
                }
                if !self.cfg.confirm_delete {
                    self.actions
                        .push(Action::DeletePaths(SelectedSources::capture(targets)));
                    return;
                }
                let n = targets.len();
                let what = if n == 1 {
                    format!(
                        "\"{}\"",
                        targets[0].file_name().unwrap_or_default().to_string_lossy()
                    )
                } else {
                    format!("{n} items")
                };
                self.actions.push(Action::Confirm {
                    title: "Delete Permanently".into(),
                    message: format!("Permanently delete {what}? This cannot be undone."),
                    then: Box::new(Action::DeletePaths(SelectedSources::capture(targets))),
                });
            }
            NewFolder | NewFile => {
                let dir = self.current_dir();
                let (title, kind, text) = if id == NewFolder {
                    ("New Folder", PromptKind::NewFolder { dir }, "New Folder")
                } else {
                    ("New Empty File", PromptKind::NewFile { dir }, "New File")
                };
                self.popup = Some(Popup::Dialog(Dialog::Prompt {
                    title: title.into(),
                    text: text.into(),
                    kind,
                    just_opened: true,
                }));
            }
            NewFromTemplate => {
                self.refresh_templates(true);
                self.popup = Some(Popup::Dialog(Dialog::NewDocument {
                    dir: self.current_dir(),
                }));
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
                    self.ops.submit(OpRequest::Link { sources, dest_dir });
                }
            }
            Duplicate => {
                let sources = self.targets();
                if !sources.is_empty() {
                    self.ops.submit(OpRequest::Duplicate { sources });
                }
            }
            ExtractHere | ExtractToOtherPanel => {
                let t = self.ws.tab();
                let archives: Vec<PathBuf> = t
                    .targets()
                    .into_iter()
                    .filter(|p| {
                        archive::is_archive(p)
                            && !t.entry(p).map_or_else(|| p.is_dir(), |e| e.is_dir())
                    })
                    .collect();
                if archives.is_empty() {
                    self.toast("Select an archive to extract");
                    return;
                }
                let dest_dir = if id == ExtractHere {
                    self.current_dir()
                } else {
                    match self
                        .other_panel()
                        .and_then(|o| self.ws.panel(o))
                        .map(|p| p.tab().location.clone())
                    {
                        Some(d) => d,
                        None => {
                            self.toast("Split the workspace first to extract into the other panel");
                            return;
                        }
                    }
                };
                self.actions.push(Action::Extract { archives, dest_dir });
            }
            ConvertMedia => {
                if let Some(reason) = ui::convert::disabled(self.ws.tab()) {
                    self.toast(reason);
                } else {
                    self.popup = Some(Popup::Convert(ui::convert::Dialog::new(
                        self.targets(),
                        self.cfg.media_convert,
                        ctx.clone(),
                    )));
                }
            }
            Compress => {
                let sources = self.targets();
                let Some(dir) = sources
                    .first()
                    .and_then(|p| p.parent())
                    .map(Path::to_path_buf)
                else {
                    return;
                };
                if sources.iter().any(|p| p.parent() != Some(dir.as_path())) {
                    self.toast("Items to compress must be in the same folder");
                    return;
                }
                let tools = archive::available_tools();
                let Some(format) = ArchiveFormat::ALL
                    .into_iter()
                    .find(|&f| tools.can_compress(f))
                else {
                    self.toast_err("No archive program found (install zip, tar or 7-Zip)");
                    return;
                };
                let name = archive::default_archive_stem(&sources);
                self.popup = Some(Popup::Dialog(Dialog::Compress {
                    sources,
                    dir,
                    name,
                    format,
                    just_opened: true,
                }));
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
                if !self.answers(&dir) {
                    return;
                }
                if let Err(e) = launch::open_terminal(&dir, &self.cfg.terminal) {
                    self.toast_err(format!("Could not open a terminal: {e}"));
                }
            }
            OpenWith => {
                let targets = self.targets();
                let Some(dirs) = self.are_dirs(&targets) else {
                    return;
                };
                let files = targets.into_iter().zip(dirs).filter(|(_, is_dir)| !is_dir);
                let paths: Vec<PathBuf> = files.map(|(p, _)| p).collect();
                if !paths.is_empty() {
                    self.popup = Some(Popup::Dialog(Dialog::OpenWith {
                        paths,
                        show_all: false,
                        filter: String::new(),
                    }));
                }
            }
            OpenInSystemFileManager => {
                let dir = self.current_dir();
                let mut gio = std::process::Command::new("gio");
                gio.arg("open").arg(&dir);
                let mut xdg = std::process::Command::new("xdg-open");
                xdg.arg(&dir);
                let r = launch::spawn_command(gio).or_else(|_| launch::spawn_command(xdg));
                if let Err(e) = r {
                    self.toast_err(format!("Could not launch file manager: {e}"));
                }
            }
            ToggleStar => {
                let paths = self.ws.tab().targets();
                let starred = !paths.iter().all(|p| self.user.starred.contains(p));
                self.actions.push(Action::SetStarred { paths, starred });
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
            OpenScriptsFolder => {
                let dir = crate::fs::scripts::scripts_dirs()
                    .into_iter()
                    .next()
                    .unwrap_or_default();
                if let Err(e) = std::fs::create_dir_all(&dir) {
                    self.toast_err(format!("Cannot create {}: {e}", dir.display()));
                    return;
                }
                self.scripts_scanned = None;
                self.navigate(None, dir, Destination::NewTab);
            }
            RestoreFromTrash => {
                let items: Vec<_> = self
                    .targets()
                    .iter()
                    .filter_map(|p| crate::fs::trash::item_for_trashed_path(p))
                    .collect();
                if items.is_empty() {
                    self.toast("Select items inside the trash to restore them");
                    return;
                }
                let mut reload: Vec<PathBuf> = items
                    .iter()
                    .filter_map(|i| i.original_path.parent().map(Path::to_path_buf))
                    .collect();
                reload.push(self.current_dir());
                let n = items.len();
                self.trash_task(
                    move || {
                        crate::fs::trash::restore(&items)
                            .map(|_| format!("Restored {n} item{}", plural(n)))
                    },
                    reload,
                );
            }
            EmptyTrash => {
                self.actions.push(Action::Confirm {
                    title: "Empty Trash".into(),
                    message: "Permanently delete all items in the trash? This cannot be undone."
                        .into(),
                    then: Box::new(Action::EmptyTrashNow(crate::fs::ops::InTrash::read(
                        crate::fs::trash::contents,
                    ))),
                });
            }
            ClearRecents => {
                self.user.clear_recents();
                self.user_dirty = true;
                self.toast("Recent locations cleared");
            }
            About => self.popup = Some(Popup::Dialog(Dialog::About { copied: false })),
            KeyboardShortcuts => {
                self.popup = Some(Popup::Dialog(Dialog::Shortcuts(Default::default())))
            }
            Options => {
                self.popup = Some(Popup::Options(Box::new(ui::options::OptionsState::new(
                    &self.cfg,
                ))))
            }
            ToggleTheme => {
                let dark = self.theme.dark;
                self.cfg.theme = if dark {
                    config::ThemeChoice::Light
                } else {
                    config::ThemeChoice::Dark
                };
                self.cfg_dirty = true;
            }
            Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
        }
    }

    /// To ask before this thread reads something at `path`. If the drive is gone, says so.
    fn answers(&mut self, path: &Path) -> bool {
        mounts::answers(path).map_err(|e| self.toast_err(e)).is_ok()
    }

    /// Which of `paths` are folders. The listing knows those in it; if there are others and their
    /// drive doesn't answer, says so.
    fn are_dirs(&mut self, paths: &[PathBuf]) -> Option<Vec<bool>> {
        let tab = self.ws.tab();
        let listings = std::iter::once(&tab.listing).chain(tab.tree_children.values());
        let listed: std::collections::HashMap<&Path, bool> = listings
            .flat_map(|l| l.entries.iter())
            .map(|e| (&*e.path, e.is_dir()))
            .collect();
        let known: Option<Vec<bool>> = paths.iter().map(|p| listed.get(&**p).copied()).collect();
        known.or_else(|| {
            let looked = mounts::look(paths, Path::is_dir);
            looked.map_err(|e| self.toast_err(e)).ok()
        })
    }

    fn batch_rename(&mut self, targets: Vec<PathBuf>) {
        match ui::batch_rename::BatchRenameState::new(targets) {
            Ok(state) => self.popup = Some(Popup::BatchRename(state)),
            Err(e) => self.toast_err(e),
        }
    }

    /// Open the file `p`, or ask what to do with it: a program may run, and a script or a launcher
    /// too if it is opened `alone`. (Several files are opened to look at them.)
    fn open_file(&mut self, p: &Path, alone: bool) {
        if !self.answers(p) {
            return;
        }
        let (approved, own) = (&self.user.approved_programs, &self.cfg.terminal);
        let scripts = alone && self.cfg.ask_scripts;
        match launch::open_default(p, approved, scripts, own, self.not_opened(p, alone)) {
            Ok(None) => {}
            Ok(Some(file)) => {
                let script = file.kind == launch::Kind::Script;
                let says_itself = matches!(file.kind, launch::Kind::Launcher(_));
                self.egui_ctx.request_repaint();
                // (queued: several programs opened together are asked about one after another)
                self.prompts.push_back(Dialog::Run {
                    // without one, nothing shows what a script prints, or asks
                    terminal: (!says_itself && launch::has_terminal(own)).then_some(script),
                    remember: !script,
                    file,
                    just_opened: true,
                });
            }
            Err(e) => self.toast_err(format!("Could not open {}: {e}", p.display())),
        }
    }

    /// Takes the reason why the file `path` could not be opened, also from another thread.
    fn not_opened(&self, path: &Path, alone: bool) -> impl FnOnce(String) + Send + use<> {
        let (tx, ctx, path) = (
            self.failed_tx.clone(),
            self.egui_ctx.clone(),
            path.to_owned(),
        );
        move |why| {
            let _ = tx.send((path, alone, why));
            crate::ui::wake::request(&ctx);
        }
    }

    /// Open the next question that came up by itself, once no other is on the screen. What a helper
    /// thread could not open comes first: that can be one.
    pub(crate) fn next_prompt(&mut self) {
        while let Ok((path, alone, why)) = self.failed_rx.try_recv() {
            if alone && why == launch::NO_APP {
                self.prompts.push_back(Dialog::OpenWith {
                    paths: vec![path],
                    show_all: true,
                    filter: String::new(),
                });
            } else {
                self.toast_err(format!("Could not open {}: {why}", path.display()));
            }
        }
        if self.prompts.is_empty() || self.popup.is_some() || self.drop_menu.is_some() {
            return;
        }
        if !self.is_asking() {
            self.popup = self.prompts.pop_front().map(Popup::Dialog);
        }
    }

    /// Execute actions emitted during drawing (actions may enqueue more actions).
    fn execute_all(&mut self, ctx: &egui::Context) {
        let mut guard = 0;
        while !self.actions.is_empty() && guard < 8 {
            guard += 1;
            for a in std::mem::take(&mut self.actions) {
                self.execute(ctx, a);
            }
        }
    }

    fn execute(&mut self, ctx: &egui::Context, action: Action) {
        let destination = match &action {
            Action::Copy { dest_dir, .. }
            | Action::Move { dest_dir, .. }
            | Action::Link { dest_dir, .. }
            | Action::Extract { dest_dir, .. } => Some(dest_dir.as_path()),
            Action::CreateFolder { dir, .. }
            | Action::CreateFile { dir, .. }
            | Action::CreateFromTemplate { dir, .. } => Some(dir.as_path()),
            Action::AddBookmark(path) => Some(path.as_path()),
            _ => None,
        };
        if destination.is_some_and(crate::fs::starred::is_virtual) {
            self.toast("Choose a folder for this action; Recent is a collection of files.");
            return;
        }
        match action {
            Action::SetCanvas { tab, dir, canvas } => {
                if self
                    .ws
                    .find_tab_mut(tab)
                    .is_some_and(|t| t.location == dir && t.free_active())
                {
                    self.arrangements
                        .set_canvas(&dir, Arc::unwrap_or_clone(canvas));
                    for t in self.ws.all_tabs_mut() {
                        t.visible_dirty = true;
                    }
                }
            }
            Action::Reorder { tab, paths, before } => self.reorder(tab, paths, before),
            Action::Run(id) => self.run(ctx, id),
            Action::RunOnFiles(id) => {
                if !self.dialog_open(ctx) && !self.typing(ctx) {
                    self.run(ctx, id);
                }
            }
            Action::Navigate { tab, path, dest } => {
                self.navigate(tab, path, dest);
            }
            Action::SelectColumnItem { tab, dir, path } => {
                let last_click = self.tab_mut(tab).and_then(|t| t.last_click.take());
                if let Some(id) = self.navigate(Some(tab), dir, Destination::CurrentTab)
                    && let Some(t) = self.tab_mut(id)
                {
                    // (it stays under the pointer, and the next click can be the second one on it)
                    t.last_click = last_click;
                    t.pending_cursor = Some(path.clone());
                    t.pending_select = vec![path.clone()];
                    if t.listing.entries.iter().any(|entry| entry.path == path) {
                        t.cursor = Some(path.clone());
                        t.selection.clear();
                        t.selection.insert(path);
                    }
                }
            }
            Action::Open { path, dest } => {
                let Some(is_dir) = self.are_dirs(std::slice::from_ref(&path)) else {
                    return;
                };
                if is_dir == [true] {
                    self.navigate(None, path, dest);
                } else {
                    self.open_file(&path, true);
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
            Action::OpenWeb(address) => {
                self.cfg_dirty |= !self.cfg.show_inspector;
                self.cfg.show_inspector = true;
                self.inspector.open_web(address);
            }
            Action::OpenInBrowser(address) => {
                if let Err(e) = crate::fs::launch::open_with_desktop(address.as_str()) {
                    self.toast_err(e);
                }
            }
            Action::SetWebAccess(access) => {
                self.cfg.web_access = access;
                self.cfg_dirty = true;
            }
            Action::SetNewFolderView(v) => {
                self.cfg.new_folder_view = v;
                if let Some(m) = v.mode() {
                    self.cfg.default_view.mode = m;
                }
                self.cfg_dirty = true;
            }
            Action::EmptyTrashNow(what) => {
                self.ops.empty_trash(what);
            }
            Action::RunScript(script) => {
                let targets = self.targets();
                let dir = self.current_dir();
                if !self.answers(&dir) {
                    return;
                }
                if let Err(e) = crate::fs::scripts::run(&script, &targets, &dir) {
                    self.toast_err(format!("Could not run {}: {e}", script.display()));
                }
            }
            Action::OpenWithApp { paths, desktop_id } => {
                if let Err(e) = launch::launch_app(&desktop_id, &paths) {
                    self.toast_err(format!("Could not launch: {e}"));
                }
            }
            Action::FocusPanel(id) => self.ws.focused = id,
            Action::ActivateTab { panel, index } => {
                if let Some(p) = self.ws.panel_mut(panel)
                    && index < p.tabs.len()
                {
                    p.active = index;
                }
                self.ws.focused = panel;
            }
            Action::CloseTabAt { panel, index } => self.ws.close_tab(panel, index),
            Action::MoveTab {
                from,
                index,
                to,
                to_index,
            } => self.ws.move_tab(from, index, to, to_index),
            Action::SplitWithTab {
                from,
                index,
                target,
                axis,
                new_first,
            } => {
                if from == target && self.ws.panel(from).is_some_and(|p| p.tabs.len() == 1) {
                    return;
                }
                if self.ws.panel(target).is_none() {
                    return;
                }
                if let Some((t, empty)) = self.ws.take_tab(from, index) {
                    self.ws.split(target, t, axis, new_first);
                    if empty && self.ws.root.remove_leaf(from) {
                        self.ws.panels.retain(|p| p.id != from);
                    }
                }
            }
            Action::Copy { sources, dest_dir } => {
                self.ops.submit(OpRequest::Copy { sources, dest_dir });
            }
            Action::Move { sources, dest_dir } => {
                self.ops.submit(OpRequest::Move { sources, dest_dir });
            }
            Action::Link { sources, dest_dir } => {
                self.ops.submit(OpRequest::Link { sources, dest_dir });
            }
            Action::TrashPaths(paths) => {
                self.delete(paths, |paths| OpRequest::Trash { paths });
            }
            Action::DeletePaths(paths) => {
                self.delete(paths, |paths| OpRequest::Delete { paths });
            }
            Action::RenameMany(items) => {
                let items: Vec<_> = items
                    .into_iter()
                    .filter(|(p, n)| {
                        p.file_name()
                            .map(|f| f.to_string_lossy() != n.as_str())
                            .unwrap_or(true)
                    })
                    .collect();
                if !items.is_empty() {
                    self.ops.submit(OpRequest::Rename { items });
                }
            }
            Action::CreateFolder { dir, name } => {
                self.ops.submit(OpRequest::CreateDir {
                    path: dir.join(&name),
                });
            }
            Action::CreateFile { dir, name } => {
                self.ops.submit(OpRequest::CreateFile {
                    path: dir.join(&name),
                });
            }
            Action::CreateFromTemplate { template, dir } => {
                let job = self.ops.submit(OpRequest::FromTemplate {
                    template,
                    dest_dir: dir,
                });
                self.result_tabs.insert(job, (self.ws.tab().id, true));
            }
            Action::Extract { archives, dest_dir } => {
                self.ops.submit(OpRequest::Extract { archives, dest_dir });
            }
            Action::ConvertMedia {
                selected,
                jobs,
                settings,
            } => {
                if let Some(settings) = settings {
                    self.cfg.media_convert = settings;
                    self.cfg_dirty = true;
                }
                let pinned = jobs
                    .iter()
                    .find(|job| {
                        job.save == crate::fs::media_edit::Save::ReplaceOriginal
                            && self.inspector.pinned.as_ref() == Some(&job.source)
                    })
                    .map(|job| (job.source.clone(), job.replace_path()));
                let id = self
                    .ops
                    .submit_selected(selected, |_| OpRequest::Convert { jobs });
                self.result_tabs.insert(id, (self.ws.tab().id, false));
                if let Some(paths) = pinned {
                    self.pinned_conversions.insert(id, paths);
                }
            }
            Action::Compress {
                sources,
                dest,
                format,
            } => {
                self.ops.submit(OpRequest::Compress {
                    sources,
                    dest,
                    format,
                });
            }
            Action::SetStarred { paths, starred } => {
                for path in paths {
                    if crate::fs::starred::is_virtual(&path) {
                        continue;
                    }
                    if starred {
                        self.user.starred.add(path);
                    } else {
                        self.user.starred.remove(&path);
                    }
                }
                self.user_dirty = true;
                let tabs: Vec<_> = self
                    .ws
                    .all_tabs()
                    .filter(|t| crate::fs::starred::is_starred(&t.location))
                    .map(|t| t.id)
                    .collect();
                for tab in tabs {
                    self.load_tab(tab);
                }
            }
            Action::AddBookmark(p) => {
                if !self.user.is_bookmarked(&p) {
                    self.user.bookmarks.push(config::Bookmark {
                        path: p.clone(),
                        label: None,
                    });
                    self.user_dirty = true;
                    self.toast(format!("Bookmarked {}", p.display()));
                }
            }
            Action::HidePlace(p) => {
                if !self.cfg.hidden_places.contains(&p) {
                    self.cfg.hidden_places.push(p);
                    self.cfg_dirty = true;
                }
            }
            Action::AskDrop {
                placement,
                sources,
                dest_dir,
                offer,
                pos,
            } => {
                let pos = pos
                    .or_else(|| ctx.pointer_latest_pos())
                    .unwrap_or_else(|| ctx.content_rect().center());
                let since = ctx.input(|i| i.time) - self.drop_answered;
                let menu = DropMenu {
                    id: crate::workspace::next_id(),
                    placement,
                    sources: SelectedSources::capture(sources),
                    dest_dir,
                    pos,
                    offer,
                    follows: since < DropMenu::unread_for(ctx),
                    shown: (None, None),
                    ready: None,
                    pressed: vec![],
                };
                if self.drop_menu.is_some() {
                    self.queued_menus.push_back(menu);
                } else {
                    self.drop_menu = Some(menu);
                }
                ctx.request_repaint();
            }
            Action::SetShowRecentLocations(show) => {
                self.cfg.show_recent_locations = show;
                self.cfg_dirty = true;
                if !show {
                    self.toast("Recent locations hidden. Show them again in Options → Files.");
                }
            }
            Action::RemoveBookmark(p) => {
                self.user.bookmarks.retain(|b| b.path != p);
                self.user_dirty = true;
            }
            Action::LoadLayout(name) => {
                if let Some(ws) = self
                    .user
                    .layouts
                    .get(&name)
                    .and_then(Workspace::from_layout)
                {
                    self.ws = ws;
                    self.load_all_probed();
                }
            }
            Action::DeleteLayout(name) => {
                if self.user.layouts.remove(&name).is_some() {
                    self.user_dirty = true;
                    self.toast(format!("Deleted layout \"{name}\""));
                }
            }
            Action::SaveLayout(name) => {
                self.user.layouts.insert(name.clone(), self.ws.layout());
                self.user_dirty = true;
                self.toast(format!("Saved layout \"{name}\""));
            }
            Action::RunProgram {
                file,
                terminal,
                remember,
            } => {
                let path = file.file.path.clone();
                if !self.answers(&path) {
                    return;
                }
                match launch::run(&file, terminal.then_some(&*self.cfg.terminal)) {
                    Ok(stamp) if remember => {
                        // (marking it as executable has changed the stamp)
                        let file = launch::Runnable {
                            file: stamp,
                            ..file
                        };
                        self.user.approved_programs.approve(&file, terminal);
                        self.user_dirty = true;
                    }
                    // (it can have been remembered with a terminal that is gone)
                    Ok(_) => self.user_dirty |= self.user.approved_programs.forget(&path),
                    Err(e) => self.toast_err(format!("Could not run {}: {e}", path.display())),
                }
            }
            Action::OpenInApp { path, choose: true } => {
                self.popup = Some(Popup::Dialog(Dialog::OpenWith {
                    paths: vec![path],
                    show_all: false,
                    filter: String::new(),
                }));
            }
            Action::OpenInApp { path, .. } => {
                if !self.answers(&path) {
                    return;
                }
                launch::open_in_app(&path, self.not_opened(&path, true));
            }
            Action::Confirm {
                title,
                message,
                then,
            } => {
                self.popup = Some(Popup::Dialog(Dialog::Confirm {
                    title,
                    message,
                    then: *then,
                    enter: true,
                }));
            }
            Action::Toast(s) => self.toast(s),
        }
    }

    /// Design doc 6.4: deleting the current item moves the cursor to the nearest survivor.
    fn delete(
        &mut self,
        removed: SelectedSources,
        request: impl FnOnce(Vec<PathBuf>) -> OpRequest,
    ) {
        let paths = removed.paths().iter().cloned().collect();
        let job = self.ops.submit_selected(removed, request);
        self.deleting.insert(job, paths);
        let deleting = &self.deleting;
        let t = self.ws.tab_mut();
        // (in the tree, what is in a folder goes with it)
        let is_gone = |path: &Path| {
            let is_waiting = |path| deleting.values().any(|paths| paths.contains(path));
            path.ancestors()
                .any(|path| is_waiting(path) || t.deleted.contains(path))
        };
        t.selection.retain(|path| !is_gone(path));
        // (deleting one of these would also delete what the filter hides)
        let only_around = crate::query::only_around(t);
        // (once nothing that is selected is shown, the next Delete can be for the cursor)
        let is_selected = t.visible_paths().any(|path| t.selection.contains(path));
        let is_next = |cur: &Path| !is_selected && only_around.contains(cur);
        let Some(cur) = t.cursor.clone().filter(|cur| is_gone(cur) || is_next(cur)) else {
            return;
        };
        let order: Vec<&PathBuf> = t.visible_paths().collect();
        // (it can be in a folder that is collapsed by now)
        let shown = |path: &Path| order.iter().position(|p| *p == path);
        let next = cur.ancestors().find_map(shown).and_then(|pos| {
            let (before, after) = order.split_at(pos);
            let mut nearest = after.iter().chain(before.iter().rev());
            let next = nearest.find(|p| !is_gone(p) && !only_around.contains(p.as_path()));
            next.map(|p| (*p).clone())
        });
        t.cursor = next;
    }

    // ------------------------------------------------------------------ background events

    fn process_events(&mut self) {
        for ev in self.dirs.poll() {
            match ev {
                DirEvent::Listing {
                    tab,
                    generation,
                    path,
                    listing,
                } => {
                    let Some(t) = self.ws.find_tab_mut(tab) else {
                        continue;
                    };
                    if t.generation != generation || t.location != path {
                        continue;
                    }
                    // a rescan of an expanded tab keeps showing the previous result until it is done
                    if listing.state == ScanState::Partial
                        && t.query.flatten
                        && t.listing.state == ScanState::Loading
                        && t.listing
                            .entries
                            .first()
                            .is_some_and(|e| e.rel_parent.is_some())
                    {
                        continue;
                    }
                    let finished = matches!(listing.state, ScanState::Done | ScanState::Error(_));
                    let done = listed_ok(&listing);
                    // remember where the cursor was so it can fall to the nearest survivor
                    let old_cursor_index = t.cursor.as_ref().and_then(|c| {
                        t.visible
                            .order
                            .iter()
                            .position(|&i| t.listing.entries.get(i).is_some_and(|e| &e.path == c))
                    });
                    t.new_files.replacing(&path, &t.listing, &listing);
                    t.listing = listing;
                    t.listing_before = false;
                    t.arrangement_scan = true;
                    t.visible_dirty = true;
                    if !finished {
                        continue;
                    }
                    if self.egui_fonts {
                        let loc = t.location.to_string_lossy();
                        ui::ensure_fonts_for_iter(
                            &self.egui_ctx,
                            std::iter::once(loc.as_ref())
                                .chain(t.listing.entries.iter().map(|e| e.name.as_str())),
                        );
                    }
                    ui::trim_heap();
                    let present: HashSet<&Path> =
                        t.listing.entries.iter().map(|e| e.path.as_path()).collect();
                    // items inside expanded Tree folders are reconciled when their children arrive
                    let expanded = &t.tree_expanded;
                    let in_expanded = |p: &Path| p.parent().is_some_and(|d| expanded.contains(d));
                    let keep = |p: &Path| present.contains(p) || in_expanded(p);
                    t.deleted.retain(|p| {
                        let waits = !t.query.flatten && in_expanded(p);
                        // (collapsed before it was read again, what is kept of it still has the file)
                        if !waits && let Some(dir) = p.parent() {
                            t.tree_children.remove(dir);
                        }
                        waits
                    });
                    t.selection.retain(|p| keep(p));
                    if let Some(pc) = t.pending_cursor.take()
                        && present.contains(pc.as_path())
                    {
                        t.cursor = Some(pc);
                        t.scroll_to_cursor = true;
                    }
                    if t.cursor.as_deref().is_some_and(|c| !keep(c)) {
                        t.cursor = None;
                        t.cursor_hint = old_cursor_index;
                    }
                    if t.reveal && !t.pending_select.is_empty() && !t.selection.is_empty() {
                        // (the user has selected something else meanwhile)
                        t.pending_select.clear();
                        t.reveal = false;
                    }
                    if !t.pending_select.is_empty() {
                        let mut found: Vec<PathBuf> = t
                            .pending_select
                            .iter()
                            .filter(|p| present.contains(p.as_path()))
                            .cloned()
                            .collect();
                        // the cursor goes to the first one, and has to be on one that is shown
                        if !self.cfg.show_hidden {
                            let hidden = t.listing.entries.iter().filter(|e| e.hidden);
                            let hidden: HashSet<_> = hidden.map(|e| &e.path).collect();
                            found.sort_by_key(|p| hidden.contains(p));
                        }
                        if !found.is_empty() {
                            t.selection = found.iter().cloned().collect();
                            t.cursor = Some(found[0].clone());
                            t.anchor = Some(found[0].clone());
                            t.scroll_to_cursor = true;
                            if t.pending_rename
                                && found.len() == 1
                                && let Some(name) = found[0].file_name().and_then(|n| n.to_str())
                            {
                                t.rename = Some(crate::workspace::InlineRename {
                                    path: found[0].clone(),
                                    text: name.to_string(),
                                    just_started: true,
                                });
                            }
                        }
                        t.pending_select.clear();
                        t.pending_rename = false;
                    }
                    let rescan = std::mem::take(&mut t.rescan_pending);
                    self.rewatch_if_lost(done, &path);
                    if rescan {
                        self.refresh_tab(tab);
                    }
                }
                DirEvent::TreeChildren {
                    tab,
                    generation,
                    dir,
                    listing,
                } => {
                    if let Some(t) = self.ws.find_tab_mut(tab) {
                        if t.generation != generation {
                            continue;
                        }
                        if self.egui_fonts {
                            ui::ensure_fonts_for_iter(
                                &self.egui_ctx,
                                listing.entries.iter().map(|e| e.name.as_str()),
                            );
                        }
                        let done = listed_ok(&listing);
                        if t.columns_active()
                            && let Some(column) =
                                t.column_ancestors.iter_mut().find(|c| c.path == dir)
                        {
                            t.new_files
                                .replacing(&dir, &column.source.listing, &listing);
                            t.arrangement_scan = true;
                            column.refresh(
                                listing,
                                &self.cfg,
                                &|p| self.dirs.stats(p),
                                &self.arrangements,
                            );
                            t.visible_dirty = true;
                            self.rewatch_if_lost(done, &dir);
                        } else if t.tree_expanded.contains(&dir) && dir.starts_with(&t.location) {
                            if let Some(old) = t.tree_children.get(&dir) {
                                t.new_files.replacing(&dir, old, &listing);
                            }
                            t.arrangement_scan = true;
                            t.deleted.retain(|p| p.parent() != Some(&dir));
                            t.tree_children.insert(dir.clone(), listing);
                            t.visible_dirty = true;
                            self.rewatch_if_lost(done, &dir);
                        }
                    }
                }
                DirEvent::Changed(dir) => {
                    self.dirs.invalidate_stats(&dir);
                    let templates = self.templates_dir.as_ref();
                    if templates.is_some_and(|t| dir.starts_with(t)) {
                        self.templates_scanned = None;
                    }
                    let ids: Vec<TabId> = self
                        .ws
                        .all_tabs()
                        .filter(|t| t.affected_by(&dir))
                        .map(|t| t.id)
                        .collect();
                    for id in ids {
                        // an expanded tab finishes its scan and then rescans once: restarting on
                        // every change would never finish while something keeps writing below it
                        if let Some(t) = self.ws.find_tab_mut(id)
                            && t.query.flatten
                            && matches!(t.listing.state, ScanState::Loading | ScanState::Partial)
                        {
                            t.rescan_pending = true;
                            continue;
                        }
                        self.refresh_tab(id);
                    }
                }
                DirEvent::Stats { dir, stats } => {
                    // re-sort only on final totals so rows don't jitter while counting
                    if !stats.done {
                        continue;
                    }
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
            let OpEvent::Finished {
                id,
                state,
                touched_dirs,
                created,
                remapped,
                undo,
            } = ev;
            if let Some((source, dest)) = self.pinned_conversions.remove(&id)
                && self.inspector.pinned.as_ref() == Some(&source)
                && created.contains(&dest)
            {
                self.inspector.pinned = Some(dest);
            }
            if self
                .inspector
                .pinned
                .as_ref()
                .is_some_and(|p| created.contains(p))
            {
                self.inspector.refresh_pin();
            }
            self.arrangements.remap(&remapped);
            if self.user.starred.remap(&remapped) {
                self.user_dirty = true;
            }
            if let Some(p) = self.landing_jobs.remove(&id)
                && created.iter().any(|o| o.parent() == Some(&p.dir))
            {
                let mut canvas = self
                    .arrangements
                    .canvas(&p.dir)
                    .cloned()
                    .unwrap_or_else(|| Arc::unwrap_or_clone(p.seed));
                canvas.land(&p.dir, &created, p.point);
                self.arrangements.set_canvas(&p.dir, canvas);
            }
            if let Some(u) = undo {
                if let UndoRecord::Renames(pairs) = &u {
                    let renamed: std::collections::HashMap<_, _> =
                        pairs.iter().map(|(new, old)| (old, new)).collect();
                    for t in self.ws.all_tabs_mut() {
                        t.selection = t
                            .selection
                            .drain()
                            .map(|p| renamed.get(&p).copied().cloned().unwrap_or(p))
                            .collect();
                        for path in [&mut t.cursor, &mut t.anchor].into_iter().flatten() {
                            if let Some(&new) = renamed.get(path) {
                                path.clone_from(new);
                            }
                        }
                    }
                }
                self.undo_stack.push(u);
                if self.undo_stack.len() > 50 {
                    self.undo_stack.remove(0);
                }
            }
            if let Some(clip_gen) = self.cut_jobs.remove(&id)
                && state == JobState::Completed
            {
                self.clipboard.clear_if(clip_gen);
            }
            let origin = self.result_tabs.remove(&id);
            if let Some((tab, rename)) = origin
                && !created.is_empty()
                && let Some(t) = self.ws.find_tab_mut(tab)
                && (!rename || (created.len() == 1 && created[0].parent() == Some(&t.location)))
            {
                t.pending_select = created;
                t.pending_rename = rename;
                t.reveal = false;
            }
            for d in &touched_dirs {
                self.dirs.invalidate_stats(d);
            }
            let done = self.deleting.remove(&id).unwrap_or_default();
            let touched: HashSet<&Path> = touched_dirs.iter().map(PathBuf::as_path).collect();
            for t in self.ws.all_tabs_mut() {
                // (what is collapsed isn't read again below, but when it is expanded)
                let expanded = &t.tree_expanded;
                t.tree_children
                    .retain(|dir, _| expanded.contains(dir) || !touched.contains(dir.as_path()));
                let is_virtual = crate::fs::starred::is_virtual(&t.location);
                let mut shown = touched.clone();
                shown.retain(|dir| is_virtual || t.affected_by(dir));
                let is_shown = |path: &&PathBuf| path.parent().is_some_and(|d| shown.contains(d));
                t.deleted.extend(done.iter().filter(is_shown).cloned());
            }
            // Reload affected tabs right away (inotify would catch it too, but this is immediate).
            let ids: Vec<TabId> = self
                .ws
                .all_tabs()
                .filter(|t| {
                    crate::fs::starred::is_virtual(&t.location)
                        || touched_dirs.iter().any(|d| t.affected_by(d))
                        || origin.is_some_and(|(id, _)| id == t.id && !t.pending_select.is_empty())
                })
                .map(|t| t.id)
                .collect();
            for tid in ids {
                self.refresh_tab(tid);
            }
            let job = self.ops.jobs().into_iter().find(|j| j.id == id);
            if let Some(job) = &job {
                self.offer_deletion(job.no_trash.clone());
            }
            match state {
                JobState::Failed(msg) => self.toast_err(msg),
                JobState::Partial => {
                    let (errs, skipped) = job
                        .map(|j| (j.errors.len(), j.skipped.len()))
                        .unwrap_or((0, 0));
                    let mut parts = Vec::new();
                    if errs > 0 {
                        parts.push(format!("{errs} failed"));
                    }
                    if skipped > 0 {
                        parts.push(format!("{skipped} skipped"));
                    }
                    self.toast_err(format!(
                        "Operation finished with problems: {}",
                        parts.join(", ")
                    ));
                }
                JobState::Canceled => {
                    self.toast("Operation canceled; what was already done stays that way")
                }
                _ => {}
            }
        }
        self.assets.poll();
    }

    /// Offer to delete `items` permanently, because they cannot go to the Trash.
    fn offer_deletion(&mut self, items: SelectedSources) {
        let what = match items.paths() {
            [] => return,
            [one] => format!(
                "\"{}\"",
                one.file_name().unwrap_or_default().to_string_lossy()
            ),
            many => format!("{} items", many.len()),
        };
        self.prompts.push_back(Dialog::Confirm {
            title: "Delete Permanently".into(),
            message: format!("{what} cannot be moved to the Trash on this drive. Delete permanently? This cannot be undone."),
            then: Action::DeletePaths(items),
            enter: false,
        });
    }

    /// Rescan ~/Templates in the background (on demand, on change, and every 30 s).
    fn refresh_templates(&mut self, force: bool) {
        if let Some((dir, nodes, exists)) = self.templates_bg.take() {
            self.templates_dir = Some(dir);
            self.templates = nodes;
            self.templates_dir_exists = exists;
        }
        let stale = self
            .templates_scanned
            .is_none_or(|t| t.elapsed() > Duration::from_secs(30));
        if force || stale {
            self.templates_scanned = Some(Instant::now());
            self.templates_bg.spawn(&self.egui_ctx, || {
                let dir = mounts::templates_dir();
                let (nodes, exists) = (templates::scan(&dir), dir.is_dir());
                (dir, nodes, exists)
            });
        }
    }

    /// Rescan user scripts in the background every 30 s and publish them for the menus.
    fn refresh_scripts(&mut self) {
        if let Some(nodes) = self.scripts_bg.take() {
            crate::fs::scripts::set_cached(nodes);
        }
        if self
            .scripts_scanned
            .is_none_or(|t| t.elapsed() > Duration::from_secs(30))
        {
            self.scripts_scanned = Some(Instant::now());
            self.scripts_bg
                .spawn(&self.egui_ctx, crate::fs::scripts::scan);
        }
    }

    /// Run trash work on a helper thread; report back through `bg_rx`.
    fn trash_task(
        &self,
        f: impl FnOnce() -> Result<String, String> + Send + 'static,
        reload: Vec<PathBuf>,
    ) {
        let (tx, ctx) = (self.bg_tx.clone(), self.egui_ctx.clone());
        std::thread::spawn(move || {
            let msg = match f() {
                Ok(m) => (m, false, reload),
                Err(e) => (e, true, reload),
            };
            let _ = tx.send(msg);
            crate::ui::wake::request(&ctx);
        });
    }

    fn refresh_mounts(&mut self) {
        if let Some(m) = self.mounts_bg.take()
            && m != self.mounts_cache
        {
            self.mounts_cache = m;
        }
        if self
            .mounts_refreshed
            .is_none_or(|t| t.elapsed() > Duration::from_secs(3))
        {
            self.mounts_refreshed = Some(Instant::now());
            // statvfs can hang on dead network mounts: never call it on the UI thread.
            self.mounts_bg.spawn(&self.egui_ctx, mounts::list_mounts);
        }
    }

    /// A folder that listed fine but has no live watch (deleted and recreated, or the watch
    /// failed earlier) is dropped from the sent set so the next `update_watches` retries it.
    fn rewatch_if_lost(&mut self, done: bool, dir: &Path) {
        if done && self.watched.contains(dir) && !self.dirs.is_watched(dir) {
            self.watched.remove(dir);
        }
    }

    fn update_watches(&mut self) {
        // Only folders that listed successfully get a new watch (adding one stats the folder,
        // which hangs on a dead mount); one being reloaded keeps its watch.
        let watched = &self.watched;
        let watchable = |dir: &Path, listing: Option<&crate::model::Listing>| match listing {
            Some(l) if listed_ok(l) || l.state == ScanState::Partial => true,
            Some(l) if matches!(l.state, ScanState::Error(_)) => false,
            _ => watched.contains(dir),
        };
        let mut want: HashSet<PathBuf> = HashSet::new();
        let mut children = HashSet::new();
        for t in self.ws.all_tabs() {
            if !crate::fs::starred::is_virtual(&t.location)
                && watchable(&t.location, Some(&t.listing))
            {
                want.insert(t.location.clone());
            }
            for d in t.watched_children() {
                children.insert((t.id, d.clone()));
                if watchable(d, t.child_listing(d)) {
                    want.insert(d.clone());
                }
            }
        }
        self.dirs.set_children_wanted(children);
        if self.templates_dir_exists {
            want.extend(self.templates_dir.clone());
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
        let now = Instant::now();
        for (t, visible) in self.ws.panels.iter_mut().flat_map(|panel| {
            let active = panel.active;
            panel
                .tabs
                .iter_mut()
                .enumerate()
                .map(move |(i, tab)| (tab, i == active))
        }) {
            if t.arrangement_scan
                && !self.ops.has_pending_completions()
                && arrangements::unavailable(t).is_none()
            {
                self.arrangements.reconcile(&t.location, &t.listing.entries);
                for (dir, l) in t.tree_children.iter().chain(
                    t.column_ancestors
                        .iter()
                        .map(|c| (&c.path, &c.source.listing)),
                ) {
                    if l.state == ScanState::Done && l.error_count == 0 {
                        self.arrangements.reconcile(dir, &l.entries);
                    }
                }
                t.arrangement_scan = false;
                t.visible_dirty = true;
            }
            let changed = t.visible_dirty;
            if t.visible_dirty {
                if t.free_active() {
                    if let Some(canvas) = self.arrangements.canvas(&t.location) {
                        t.canvas = Some(Arc::new(canvas.clone()));
                    } else if let Some(canvas) = &mut t.canvas {
                        Arc::make_mut(canvas).reconcile(&t.listing.entries, cfg.show_hidden);
                    }
                }
                t.visible = crate::query::compute_visible(t, cfg, &stats, &self.arrangements);
                t.visible_gen += 1;
                t.tree_rows = if t.tree_active() {
                    std::sync::Arc::new(crate::query::tree_rows(t, cfg, &stats, &self.arrangements))
                } else {
                    Default::default()
                };
                t.visible_dirty = false;
                if let Some(i) = t.cursor_hint.take()
                    && t.cursor.is_none()
                    && !t.visible.order.is_empty()
                {
                    let idx = t.visible.order[i.min(t.visible.order.len() - 1)];
                    t.cursor = Some(t.listing.entries[idx].path.clone());
                }
            }
            crate::ui::views::columns::prepare(t, cfg, dirs, changed, &self.arrangements);
            crate::new_files::NewFiles::update(t, changed, self.egui_fonts && visible, cfg, now);
        }
    }

    // ------------------------------------------------------------------ input

    /// Is something open that the keyboard belongs to: a dialog, a menu, or a question like the
    /// one about a name conflict?
    fn dialog_open(&self, ctx: &egui::Context) -> bool {
        self.popup.is_some()
            || self.drop_menu.is_some()
            || egui::Popup::is_any_open(ctx)
            || !ctx.memory(|m| m.is_above_modal_layer(egui::LayerId::background()))
    }

    /// Does a job wait for an answer, such as about a name conflict?
    fn is_asking(&self) -> bool {
        let jobs = self.ops.jobs();
        jobs.iter()
            .any(|j| matches!(j.state, JobState::AwaitingDecision(_)))
    }

    /// Is "Go to" or the list of shortcuts open? There, one press comes after the other as it does in a folder: what is
    /// typed, or where the keyboard goes, changes what Enter is for. (But not in the menu for a drop, which can be over it:
    /// the next one can come right after an answer.)
    fn in_list(&self) -> bool {
        let is_list =
            |popup: &Popup| matches!(popup, Popup::GoTo(_) | Popup::Dialog(Dialog::Shortcuts(_)));
        self.popup.as_ref().is_some_and(is_list) && self.drop_menu.is_none()
    }

    /// Is the keyboard for a text field, or for one that a command has just opened?
    fn typing(&self, ctx: &egui::Context) -> bool {
        let tab = self.ws.tab();
        ctx.text_edit_focused()
            || tab.rename.is_some()
            || tab.focus_filter
            || tab.open_types
            || matches!(tab.location_edit, Some((_, true)))
    }

    fn handle_keys(&mut self, ctx: &egui::Context) {
        let acts = |event: &egui::Event| {
            use egui::Event::{Key, MouseWheel, PointerButton};
            matches!(
                event,
                MouseWheel { .. } | PointerButton { pressed: true, .. } | Key { pressed: true, .. }
            )
        };
        if ctx.input(|i| i.events.iter().any(acts)) {
            for tab in self.ws.panels.iter_mut().map(|panel| panel.tab_mut()) {
                tab.reveal &= !tab.pending_select.is_empty();
            }
        }
        ui::views::return_keyboard(ctx);
        if self.dialog_open(ctx) {
            return;
        }
        if self.inspector.trimming()
            && ui::palette::take_chord(ctx, false, false, false, egui::Key::Escape)
        {
            self.inspector.cancel_trim();
        }
        // While typing (filter box, inline rename, any text field) only a few global
        // commands fire; everything else belongs to the text field (design doc 6.4/6.9).
        let restricted = self.typing(ctx);
        let trim_widget_focused = self.inspector.trimming() && ctx.egui_wants_keyboard_input();
        // Selected text is copied instead, for example in the Inspector. egui does so for Ctrl+X
        // too.
        let text_selected =
            ctx.with_plugin(|labels: &mut egui::text_selection::LabelSelectionState| {
                labels.has_selection()
            }) == Some(true);
        let mut fired: Vec<CommandId> = Vec::new();
        let mut typed = String::new();
        let bindings = &self.bindings;
        ctx.input_mut(|i| {
            let mut keep = Vec::with_capacity(i.events.len());
            let mut key_consumed = false;
            // the text event of a key follows it (see `crate::window`)
            let mut text_too = true;
            for ev in i.events.drain(..) {
                let mut consumed = false;
                match &ev {
                    egui::Event::Copy | egui::Event::Cut | egui::Event::Paste(_) => {
                        consumed = !text_too;
                    }
                    egui::Event::Key {
                        key,
                        pressed: true,
                        repeat,
                        modifiers,
                        ..
                    } => {
                        text_too = true;
                        let ctrl = modifiers.ctrl || modifiers.command;
                        let hit = bindings.iter().find(|(c, _)| {
                            c.ctrl == ctrl
                                && c.alt == modifiers.alt
                                && (c.shift == modifiers.shift || c.ignores_shift())
                                && key_matches(&c.key, *key)
                        });
                        let widget_activation = trim_widget_focused
                            && !ctrl
                            && !modifiers.alt
                            && matches!(key, egui::Key::Enter | egui::Key::Space);
                        if let Some((_, id)) = hit
                            && !widget_activation
                            && (!restricted || allowed_while_typing(*id))
                            && !(text_selected && matches!(id, CommandId::Copy | CommandId::Cut))
                        {
                            consumed = true;
                            key_consumed = true;
                            text_too = false;
                            if !*repeat || repeatable(*id) {
                                fired.push(*id);
                            }
                        }
                    }
                    egui::Event::PointerButton {
                        button,
                        pressed: true,
                        modifiers,
                        ..
                    } if !restricted => {
                        let ctrl = modifiers.ctrl || modifiers.command;
                        let name = match button {
                            egui::PointerButton::Extra1 => "Mouse4",
                            egui::PointerButton::Extra2 => "Mouse5",
                            _ => "",
                        };
                        if !name.is_empty()
                            && let Some((_, id)) = bindings.iter().find(|(c, _)| {
                                c.ctrl == ctrl
                                    && c.alt == modifiers.alt
                                    && c.shift == modifiers.shift
                                    && c.key == name
                            })
                        {
                            fired.push(*id);
                        }
                    }
                    egui::Event::Text(t) if !restricted => {
                        // type-to-filter: printable text that is not part of a command chord
                        if key_consumed
                            || i.modifiers.ctrl
                            || i.modifiers.alt
                            || i.modifiers.command
                        {
                            consumed = key_consumed;
                        } else if !t.trim().is_empty() {
                            typed.push_str(t);
                            consumed = true;
                        }
                    }
                    // (a letter can be a key as well)
                    egui::Event::Text(_) => consumed = !text_too,
                    _ => {}
                }
                if !consumed {
                    keep.push(ev);
                }
            }
            i.events = keep;
        });
        for id in fired {
            self.actions.push(match id {
                CommandId::Copy | CommandId::Cut | CommandId::Paste => Action::RunOnFiles(id),
                _ => Action::Run(id),
            });
        }
        if !typed.is_empty() {
            if self.ws.tab().free_active() {
                // a listing that arrived in this frame has other items than the shown order
                self.recompute_visible();
                self.ws.tab_mut().select_prefix(&typed, Instant::now());
                return;
            }
            let t = self.ws.tab_mut();
            t.query.text.push_str(&typed);
            t.type_in(Field::Filter);
            t.visible_dirty = true;
        }
    }

    /// Take new desktop settings (from the watcher): fonts and icon theme are reloaded only
    /// when they changed; the theme is re-applied by `apply_config` (its key includes them).
    fn set_desktop(&mut self, ctx: &egui::Context, d: crate::desktop::DesktopSettings) {
        if self.egui_fonts
            && (d.font_family != self.desktop.font_family
                || d.mono_family != self.desktop.mono_family)
        {
            ui::install_desktop_fonts(ctx, &d);
        }
        if d.icon_theme != self.desktop.icon_theme {
            self.assets.icons.set_theme(&d.icon_theme);
        }
        self.desktop = d;
    }

    fn apply_config(&mut self, ctx: &egui::Context) {
        if !self.cfg.show_inspector {
            self.inspector.stop_playback();
        }
        if let Some(d) = self.desktop_watcher.poll()
            && d != self.desktop
        {
            self.set_desktop(ctx, d);
        }
        // while following the desktop, cfg.ui_font_size mirrors the effective size so every
        // reader of it (sidebar, inspector, Options slider) sees the real value
        if self.cfg.ui_font_follow_system {
            self.cfg.ui_font_size = ui::theme::effective_font_size(&self.cfg, &self.desktop);
        }
        let system_dark = ctx
            .system_theme()
            .map(|t| t == egui::Theme::Dark)
            .unwrap_or(true);
        let mut cfg = self.cfg.clone();
        // panel sizes change while dragging; they don't affect styling or listings
        cfg.sidebar_width = 0.0;
        cfg.inspector_size = 0.0;
        let schemes = ui::theme::schemes_version();
        let key = (cfg, self.desktop.clone(), system_dark, schemes);
        if self.applied_cfg.as_ref() != Some(&key) {
            self.theme = ui::theme::apply(ctx, &self.cfg, &self.desktop);
            self.bindings = self.cfg.keymap.bindings();
            self.assets.set_budget(self.cfg.asset_cache_mb);
            ui::outside::set_on(ctx, self.cfg.menus_past_window);
            for t in self.ws.all_tabs_mut() {
                t.visible_dirty = true;
            }
            self.applied_cfg = Some(key);
        }
    }

    /// Writes run on a background thread (see `config::Store`); `force` (exit) waits for them.
    fn save_state(&mut self, force: bool) {
        self.finish_saves(force);
        if !force && self.last_save.elapsed() < Duration::from_secs(5) {
            if self.arrangements.dirty || self.arrangement_writer.busy() {
                self.egui_ctx.request_repaint_after(
                    Duration::from_secs(5).saturating_sub(self.last_save.elapsed()),
                );
            }
            return;
        }
        self.last_save = Instant::now();
        if (self.arrangements.dirty || self.arrangement_writer.busy())
            && let Some(path) = arrangements::path()
            && let Err(e) = self
                .arrangement_writer
                .flush(&mut self.arrangements, &path, force)
        {
            self.toast_err(format!("Could not save arrangements: {e}"));
        }
        if self.arrangement_writer.busy() {
            self.egui_ctx.request_repaint_after(Duration::from_secs(5));
        }
        // dirty flags are set again if a write fails, so failures are retried
        if self.cfg_dirty && self.stores.config.start(&self.cfg) {
            self.cfg_dirty = false;
        }
        if self.user_dirty && self.stores.user.start(&self.user) {
            self.user_dirty = false;
        }
        let session = Session {
            layout: Some(self.ws.layout()),
        };
        if *self.stores.session.base() != session {
            self.stores.session.start(&session);
        }
        if force {
            self.finish_saves(true);
        }
    }

    fn finish_saves(&mut self, wait: bool) {
        if let Some(Err(e)) = self.stores.config.finish(wait) {
            self.cfg_dirty = true;
            self.toast_err(format!("Could not save options: {e}"));
        }
        if let Some(Err(e)) = self.stores.user.finish(wait) {
            self.user_dirty = true;
            self.toast_err(format!("Could not save bookmarks: {e}"));
        }
        // a failed session write is retried while the layout differs from the saved one
        let _ = self.stores.session.finish(wait);
    }

    // ------------------------------------------------------------------ drawing

    fn draw(&mut self, ui: &mut egui::Ui) {
        self.next_prompt();
        let ctx = ui.ctx().clone();
        // One continuous backing surface covers fractional-pixel dock/split seams.
        ui.painter().rect_filled(
            ctx.content_rect(),
            ui::chrome::corners(&ctx, ctx.content_rect()),
            self.theme.bg,
        );
        let mut open_popup: Option<Popup> = None;
        let mounts = std::mem::take(&mut self.mounts_cache);
        let mut sizes: (Option<f32>, Option<f32>) = (None, None);
        {
            let FilespaceApp {
                ws,
                cfg,
                user,
                theme,
                dirs,
                assets,
                clipboard,
                inspector,
                actions,
                templates,
                places,
                ..
            } = self;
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

            // window chrome (ui::chrome): the sidebar and a right-docked inspector get a header-bar
            // segment on top; surfaces touching a window corner are rounded
            use ui::chrome::{Dock, Side, corners_at, docked, panel_edge, side_header};
            let side = sh.cfg.show_sidebar;
            let insp_right =
                sh.cfg.show_inspector && sh.cfg.inspector_dock == config::InspectorDock::Right;
            let insp_bottom = sh.cfg.show_inspector && !insp_right;
            if side {
                let room = ui.available_width() - 320.0 - if insp_right { 264.0 } else { 0.0 };
                let limits = egui::Rangef::new(140.0, room.max(0.0));
                let panel = egui::Panel::left("sidebar").frame(egui::Frame::new());
                let width = sh.cfg.sidebar_width;
                sizes.0 = Some(docked(ui, "sidebar", width, limits, panel, |ui| {
                    side_header(ui, &mut sh, Side::Sidebar);
                    // On Workspace a border can go all around it, below the header.
                    let part = sh.theme.parts.as_ref().map(|parts| &parts.sidebar);
                    let radius = corners_at(&ctx, false, false, true, false);
                    egui::Frame::new()
                        .fill(part.map_or(sh.theme.surface, |part| part.flat))
                        .stroke(part.map(|part| part.border).unwrap_or_default())
                        .corner_radius(radius)
                        // The list ends above the round corner of the window: where it goes on, egui
                        // paints a strip of color, which would reach out of the corner.
                        .inner_margin(egui::Margin {
                            bottom: radius.sw as i8,
                            ..Default::default()
                        })
                        .show(ui, |ui| ui::sidebar::show(ui, &mut sh, ws))
                }));
            }
            if sh.cfg.show_inspector {
                let right = insp_right;
                let (panel, name, min, room) = if right {
                    let room = ui.available_width() - 320.0;
                    let name = "inspector-right";
                    (egui::Panel::right(name), name, 240.0, room)
                } else {
                    let room = ui.available_height() - 220.0;
                    let name = "inspector-bottom";
                    (egui::Panel::bottom(name), name, 160.0, room)
                };
                let limits = egui::Rangef::new(min, room.max(0.0));
                let radius = if right {
                    corners_at(&ctx, false, true, false, true)
                } else {
                    corners_at(&ctx, false, false, !side, true)
                };
                let panel = panel.frame(egui::Frame::new().fill(sh.theme.bg).corner_radius(radius));
                let size = sh.cfg.inspector_size;
                sizes.1 = Some(docked(ui, name, size, limits, panel, |ui| {
                    if right {
                        side_header(ui, &mut sh, Side::Inspector);
                    }
                    ui::inspector::show(ui, inspector, &mut sh, ws);
                    ui::inspector::properties_edge(ui, inspector, sh.theme);
                }));
            }
            let radius = corners_at(
                &ctx,
                !side,
                !insp_right,
                !side && !insp_bottom,
                !insp_right && !insp_bottom,
            );
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(sh.theme.bg).corner_radius(radius))
                .show(ui, |ui| ui::workspace_view::show(ui, ws, &mut sh));
            // Short on the left, where the panes have their scroll bars.
            if side {
                panel_edge(ui, sh.theme, "sidebar", Dock::Left, [2.0, 5.0]);
            }
            if insp_right {
                panel_edge(ui, sh.theme, "inspector-right", Dock::Right, [2.0, 5.0]);
            } else if insp_bottom {
                panel_edge(ui, sh.theme, "inspector-bottom", Dock::Bottom, [4.0, 4.0]);
            }
            ui::views::note_keyboard(&ctx);

            // popups
            let mut close = false;
            let mut new_cfg = None;
            let mut new_favs: Option<Vec<CommandId>> = None;
            match &mut self.popup {
                Some(Popup::GoTo(s)) => close = !ui::goto::show(&ctx, s, &mut sh, ws),
                Some(Popup::Palette(s)) => {
                    close = !ui::palette::show(&ctx, s, &mut sh, ws);
                    new_favs = s.favorites_changed.clone();
                }
                Some(Popup::Options(s)) => {
                    // The sizes that the panels have by now, so only a slider changes them.
                    s.draft.sidebar_width = sh.cfg.sidebar_width;
                    s.draft.inspector_size = sh.cfg.inspector_size;
                    let (keep, c) = ui::options::show(&ctx, s, &mut sh);
                    close = !keep;
                    new_cfg = c;
                }
                Some(Popup::BatchRename(s)) => close = !ui::batch_rename::show(&ctx, s, &mut sh),
                Some(Popup::Convert(d)) => close = !d.show(&ctx, &mut sh),
                Some(Popup::Dialog(d)) => close = !ui::dialogs::show(&ctx, d, &mut sh, ws),
                None => {}
            }
            if close {
                self.popup = None;
            }
            if let Some(f) = new_favs.filter(|f| *f != self.cfg.favorite_commands) {
                self.cfg.favorite_commands = f;
                self.cfg_dirty = true;
            }
            if let Some(c) = new_cfg {
                let hidden_changed = c.show_hidden != self.cfg.show_hidden;
                if c.inspector_follow_playhead != self.cfg.inspector_follow_playhead {
                    self.inspector.playback.resume_follow();
                }
                use ui::chrome::set_panel_size;
                if c.sidebar_width != self.cfg.sidebar_width {
                    set_panel_size(&ctx, "sidebar", c.sidebar_width);
                    sizes.0 = None; // (it had that one before)
                }
                if c.inspector_size != self.cfg.inspector_size {
                    let panel = match c.inspector_dock {
                        config::InspectorDock::Right => "inspector-right",
                        config::InspectorDock::Bottom => "inspector-bottom",
                    };
                    set_panel_size(&ctx, panel, c.inspector_size);
                    sizes.1 = None;
                }
                self.cfg = c;
                self.cfg_dirty = true;
                if hidden_changed {
                    self.reload_all();
                }
            }
        }
        self.mounts_cache = mounts;
        if let Some(w) = sizes.0.filter(|w| (w - self.cfg.sidebar_width).abs() > 0.5) {
            self.cfg.sidebar_width = w;
            self.cfg_dirty = true;
        }
        if let Some(h) = sizes
            .1
            .filter(|h| (h - self.cfg.inspector_size).abs() > 0.5)
        {
            self.cfg.inspector_size = h;
            self.cfg_dirty = true;
        }
        if let Some(p) = open_popup {
            if matches!(p, Popup::Dialog(Dialog::NewDocument { .. })) {
                self.refresh_templates(true);
            }
            self.popup = Some(p);
        }

        ui::jobs::show(&ctx, &mut self.ops, &self.theme);
        self.draw_toasts(&ctx);
        ui::chrome::window_frame(ui, &self.theme);
    }

    /// Resolve the tab or panel under the release position. On X11 the pointer position
    /// can be unavailable, in which case the focused panel receives the drop.
    fn external_drop_target(
        &self,
        ctx: &egui::Context,
        chips: &[ui::DropTab],
        at: Option<egui::Pos2>,
    ) -> Option<ExternalTarget> {
        let Some(pos) = at.or_else(|| ctx.input(|i| i.pointer.latest_pos())) else {
            return Some(self.current_dir().into());
        };
        if let Some(chip) = chips.iter().find(|chip| chip.rect.contains(pos)) {
            return chip.destination(&self.ws).map(Into::into);
        }
        self.ws
            .panels
            .iter()
            .find(|p| {
                ctx.data(|d| d.get_temp::<egui::Rect>(ui::panel_rect_id(p.id)))
                    .is_some_and(|rect| rect.contains(pos))
            })
            .map(|p| {
                let t = p.tab();
                if t.free_active()
                    && let Some(canvas) = &t.canvas
                    && let Some((point, folder)) =
                        t.canvas_geometry.as_ref().and_then(|g| g.external(pos))
                {
                    if let Some(dir) = folder {
                        return dir.into();
                    }
                    return ExternalTarget {
                        dir: t.location.clone(),
                        placement: Some(DropPlacement {
                            dir: t.location.clone(),
                            seed: canvas.clone(),
                            point,
                        }),
                    };
                }
                t.location.clone().into()
            })
    }

    fn settle_drop(&self, offer: Option<crate::native_dnd::DropOffer>, submitted: bool) {
        if let (Some(offer), Some(dnd)) = (offer, &self.native_dnd) {
            dnd.settle_drop(offer, submitted);
        }
    }

    /// Files dropped from another app onto `target`. The other app names the paths, so
    /// Filespace doesn't act on them silently: unless "When dropping files" is Copy, the Move /
    /// Copy / Link menu (which shows where they come from) decides; Alt links. A move
    /// (`move_`: Shift, or the source negotiated Move) always asks. A held `offer` is finished
    /// only when the submitted local operation is Copy.
    pub(crate) fn external_drop(
        &mut self,
        sources: Vec<PathBuf>,
        target: Option<ExternalTarget>,
        move_: bool,
        alt: bool,
        pos: Option<egui::Pos2>,
        offer: Option<crate::native_dnd::DropOffer>,
    ) {
        let (target, placement) = target
            .map(|t| (Some(t.dir), t.placement))
            .unwrap_or_default();
        match target {
            None => {
                self.settle_drop(offer, false);
                self.toast("Drop files onto a folder view to copy them there");
            }
            Some(dest_dir)
                if crate::fs::trash::is_trash_dir(&dest_dir)
                    || crate::fs::starred::is_virtual(&dest_dir) =>
            {
                self.settle_drop(offer, false);
                self.toast("Drop files from other apps onto a regular folder");
            }
            Some(dest_dir) if alt => {
                let job = self.ops.submit(OpRequest::Link { sources, dest_dir });
                if let Some(p) = placement {
                    self.landing_jobs.insert(job, p);
                }
                self.settle_drop(offer, false);
            }
            Some(dest_dir) if !move_ && self.cfg.drop_action == config::DropChoice::Copy => {
                let job = self.ops.submit(OpRequest::Copy { sources, dest_dir });
                if let Some(p) = placement {
                    self.landing_jobs.insert(job, p);
                }
                self.settle_drop(offer, true);
            }
            Some(dest_dir) => self.actions.push(Action::AskDrop {
                placement,
                sources,
                dest_dir,
                offer,
                pos,
            }),
        }
    }

    fn draw_drop_menu(&mut self, ctx: &egui::Context) {
        use ui::menu::{self, Row};
        use ui::views::DropOp;
        let Some(m) = &mut self.drop_menu else { return };
        let (id, now) = (egui::Id::new("drop-menu"), ctx.input(|i| i.time));
        // (the very first one is drawn for a frame only to measure it, and nobody sees that)
        if egui::AreaState::load(ctx, id).is_some() && now > *m.shown.0.get_or_insert(now) {
            m.shown.1.get_or_insert(now);
        }
        // If files are dropped twice, the second menu comes right after an answer to the first. What is left of
        // that (half of a double click, a button or a key that is still down) is not for this one.
        let wait = if m.follows {
            DropMenu::unread_for(ctx)
        } else {
            0.0
        };
        let left = m.shown.1.map_or(0.0, |shown| shown + wait - now);
        let is_ready = m.shown.1.is_some() && left <= 0.0;
        if is_ready {
            m.ready.get_or_insert(now);
        } else {
            ctx.request_repaint_after(Duration::from_secs_f64(left.max(0.0)));
        }
        // (what comes with the first frame of that has happened before it)
        let read = m.ready.is_some_and(|ready| now > ready);
        let clicked = ctx.input_mut(|i| {
            use egui::{Event, Key};
            i.events.retain(|e| {
                let Event::Key { key, repeat, .. } = e else {
                    return true;
                };
                !(*repeat && [Key::Escape, Key::Enter, Key::Space].contains(key))
            });
            let mut clicked = vec![];
            for event in &i.events {
                let Event::PointerButton {
                    button, pressed, ..
                } = event
                else {
                    continue;
                };
                let before = m.pressed.len();
                m.pressed.retain(|b| b != button);
                if *pressed && read {
                    m.pressed.push(*button);
                } else if !pressed && m.pressed.len() < before {
                    clicked.push(*button);
                }
            }
            clicked
        });
        let answers = |row: egui::Response| {
            let by = egui::PointerButton::Primary;
            let counts = match row.clicked_by(by) {
                true => clicked.contains(&by),
                false => read,
            };
            row.clicked() && counts
        };
        let t = &self.theme;
        let mut pick: Option<Option<DropOp>> = None;
        let sources = m.sources.paths();
        let what = match sources {
            [one] => format!(
                "“{}”",
                one.file_name()
                    .map(|n| n.to_string_lossy())
                    .unwrap_or_default()
            ),
            many => format!("{} items", many.len()),
        };
        let into = m
            .dest_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| m.dest_dir.display().to_string());
        let menu = egui::Area::new(id)
            .order(egui::Order::Foreground)
            // the pointer rests on the menu's title, so whatever was under it loses hover
            // (no tooltip on top of the menu) and the first item is right below it
            .fixed_pos(m.pos - egui::vec2(16.0, 12.0))
            .constrain(true);
        // (a click beside it puts the window behind it in front, which would then take the next one)
        ctx.move_to_top(menu.layer());
        ctx.memory_mut(|m| m.set_modal_layer(menu.layer()));
        let area = menu.show(ctx, |ui| {
            menu::style(ui.style_mut());
            egui::Frame::menu(ui.style()).show(ui, |ui| {
                // (a press or the focus on a row of the one before isn't for this one)
                ui.push_id(m.id, |ui| {
                    ui.set_width(220.0);
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!("{what} → {into}"))
                                .small()
                                .color(t.text_dim),
                        )
                        .truncate(),
                    );
                    // where the files come from (drops from other apps name arbitrary paths)
                    let from = match sources.first().and_then(|p| p.parent()) {
                        Some(dir) if sources.iter().all(|p| p.parent() == Some(dir)) => tilde(dir),
                        _ => "several folders".into(),
                    };
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!("from {from}"))
                                .small()
                                .color(t.text_dim),
                        )
                        .truncate()
                        // (the list has the whole paths)
                        .show_tooltip_when_elided(false),
                    )
                    .on_hover_ui(|ui| {
                        const SHOWN: usize = 12;
                        for p in sources.iter().take(SHOWN) {
                            let path = p.display().to_string();
                            let style = egui::TextStyle::Body;
                            ui.label(ui::dialogs::no_lone_word_in(ui, &path, style));
                        }
                        if sources.len() > SHOWN {
                            ui.label(
                                egui::RichText::new(format!("and {} more", sources.len() - SHOWN))
                                    .color(t.text_dim),
                            );
                        }
                    });
                    ui.add_space(2.0);
                    if m.follows && !is_ready {
                        ui.disable();
                    }
                    for (op, icon, text) in [
                        (
                            DropOp::Move,
                            egui_phosphor::regular::ARROW_SQUARE_IN,
                            "Move Here",
                        ),
                        (DropOp::Copy, egui_phosphor::regular::COPY, "Copy Here"),
                        (DropOp::Link, egui_phosphor::regular::LINK, "Link Here"),
                    ] {
                        if answers(ui.add(Row::new(icon, text))) {
                            pick = Some(Some(op));
                        }
                    }
                    menu::separator(ui);
                    let cancel = Row::new(egui_phosphor::regular::X, "Cancel");
                    if answers(ui.add(cancel)) {
                        pick = Some(None);
                    }
                });
            });
        });
        let escape = read && ctx.input(|i| i.key_pressed(egui::Key::Escape));
        if escape || !clicked.is_empty() && area.response.clicked_elsewhere() {
            pick.get_or_insert(None);
        }
        if let Some(op) = pick {
            self.drop_answered = now;
            self.close_drop_menu(op);
        }
    }

    #[cfg(feature = "gpui-ui")]
    #[allow(dead_code)] // consumed by the optional GPUI binary
    pub(crate) fn drop_menu_paths(&self) -> Option<(&[PathBuf], &Path)> {
        self.drop_menu
            .as_ref()
            .map(|m| (m.sources.paths(), m.dest_dir.as_path()))
    }

    pub(crate) fn close_drop_menu(&mut self, op: Option<ui::views::DropOp>) {
        use ui::views::DropOp;
        let Some(m) = self.drop_menu.take() else {
            return;
        };
        self.drop_menu = self.queued_menus.pop_front();
        if let Some(next) = &mut self.drop_menu {
            next.follows = true;
        }
        if let Some(op) = op {
            let dest_dir = m.dest_dir;
            let job = self.ops.submit_selected(m.sources, |sources| match op {
                DropOp::Copy => OpRequest::Copy { sources, dest_dir },
                DropOp::Move => OpRequest::Move { sources, dest_dir },
                DropOp::Link => OpRequest::Link { sources, dest_dir },
            });
            if let Some(p) = m.placement {
                self.landing_jobs.insert(job, p);
            }
        }
        self.settle_drop(m.offer, op == Some(DropOp::Copy));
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
                        .stroke(egui::Stroke::new(
                            1.0,
                            if t.error {
                                theme.error
                            } else {
                                theme.separator
                            },
                        ))
                        .corner_radius(theme.round(6.0))
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.colored_label(
                                if t.error { theme.error } else { theme.text },
                                ui::dialogs::no_lone_word_in(ui, &t.text, egui::TextStyle::Body),
                            );
                        });
                    ui.add_space(4.0);
                }
            });
        ctx.request_repaint_after(Duration::from_millis(250));
    }
}

impl eframe::App for FilespaceApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let frame_start = Instant::now();
        let _frame_timer = FrameTimer(frame_start, std::env::var_os("FILESPACE_TIMING").is_some());
        if std::env::var_os("FILESPACE_DEBUG_REPAINT").is_some() {
            let causes = ctx.repaint_causes();
            if !causes.is_empty() {
                eprintln!("repaint: {causes:?}");
            }
        }
        self.apply_config(&ctx);
        let was_in_list = self.in_list();
        if ui::presses::lost(&ctx) && !was_in_list {
            // (what is pressed next is for what this click was meant for, and not for these)
            let tab = self.ws.tab_mut();
            tab.selection.clear();
            tab.cursor = None;
        }
        self.ws.tab_mut().deselect_before();
        // (This can select another file. What was pressed is for the one that was on the screen.)
        if !ui::presses::aimed(&ctx) {
            self.process_events();
        }
        self.refresh_mounts();
        self.refresh_templates(false);
        self.refresh_scripts();
        for msg in ui::sidebar::take_eject_messages() {
            self.toast(msg);
        }
        while let Ok((msg, err, reload)) = self.bg_rx.try_recv() {
            if err {
                self.toast_err(msg)
            } else {
                self.toast(msg)
            }
            let ids: Vec<TabId> = self
                .ws
                .all_tabs()
                .filter(|t| reload.iter().any(|d| t.affected_by(d)))
                .map(|t| t.id)
                .collect();
            for id in ids {
                self.refresh_tab(id);
            }
        }
        self.handle_keys(&ctx);
        if let Some(auto) = self.automation.as_mut() {
            let ready = self
                .ws
                .all_tabs()
                .all(|t| matches!(t.listing.state, ScanState::Done | ScanState::Error(_)));
            for a in auto.tick(&ctx, ready) {
                match a {
                    crate::automation::AutoAction::OpenDir(path) => {
                        self.actions.push(Action::Navigate {
                            tab: Some(self.ws.tab().id),
                            path,
                            dest: Destination::CurrentTab,
                        })
                    }
                    crate::automation::AutoAction::Trim(step) => {
                        self.inspector.automation_trim(step)
                    }
                    crate::automation::AutoAction::Play(playing) => {
                        self.inspector.automation_play(playing)
                    }
                    crate::automation::AutoAction::Report(path) => {
                        let report = serde_json::json!({"location": self.ws.tab().location,
                            "cursor": self.ws.tab().cursor, "filter": self.ws.tab().query.text, "visible": self.ws.tab().visible.order.len(),
                            "inspector": self.cfg.show_inspector,
                            "preview": self.inspector.preview_kind(), "playhead": self.inspector.playhead(), "trim": self.inspector.trimming(), "image_zoom": self.inspector.zoom, "image_fit": self.inspector.fit,
                            "image_dimensions": self.ws.tab().cursor.as_ref().and_then(|p| self.assets.image_dims(p)),
                            "location_edit": self.ws.tab().location_edit.as_ref().map(|(text, _)| text),
                            "goto_popup": matches!(self.popup, Some(Popup::GoTo(_))),
                            "content_bytes": ui::diagnostics::content_bytes(&self.ws, &ctx) + self.inspector.content_bytes()});
                        if let Err(error) =
                            std::fs::write(path, serde_json::to_vec(&report).unwrap())
                        {
                            eprintln!("Benchmark report failed: {error}");
                        }
                    }
                    crate::automation::AutoAction::Run(id) => self.actions.push(Action::Run(id)),
                    crate::automation::AutoAction::Select(name) => {
                        let t = self.ws.tab_mut();
                        if let Some(e) = t.listing.entries.iter().find(|e| e.name == name) {
                            let p = e.path.clone();
                            t.selection = [p.clone()].into_iter().collect();
                            t.anchor = Some(p.clone());
                            t.cursor = Some(p);
                            t.scroll_to_cursor = true;
                        }
                    }
                    crate::automation::AutoAction::Filter(text) => {
                        let t = self.ws.tab_mut();
                        t.query.text = text;
                        t.visible_dirty = true;
                    }
                }
            }
        }
        self.recompute_visible();
        // (while more is to come, the button may be down for something else by now)
        if let Some(dnd) = &self.native_dnd
            && !ui::presses::waiting(&ctx)
        {
            dnd.update(&ctx);
        }

        // External drops (files dragged in from other apps) land in the folder of the tab or
        // panel under the pointer (focused panel if unknown); see `external_drop`.
        // the tab chip under the pointer last frame (the tab strips record it while drawing)
        let chips = ctx
            .data_mut(|d| d.remove_temp::<Vec<ui::DropTab>>(ui::drop_tab_id()))
            .unwrap_or_default();
        let (shift, alt) = ctx.input(|i| (i.modifiers.shift, i.modifiers.alt));
        if let Some(dnd) = &self.native_dnd {
            // a native drop fixes its target at release (reading its uri list may take a
            // while, and drops may overlap): targets are kept per drop id
            let (begun, drops) = (dnd.take_drops_begun(&ctx), dnd.take_drops());
            for (id, at) in begun {
                let target = self.external_drop_target(&ctx, &chips, Some(at));
                self.pending_drops.push(PendingDrop {
                    id,
                    pos: at,
                    target,
                    shift,
                    alt,
                });
            }
            for d in drops {
                // target and modifiers as they were at release
                let pending = self
                    .pending_drops
                    .iter()
                    .position(|p| p.id == d.id)
                    .map(|i| self.pending_drops.swap_remove(i));
                let files = match d.files {
                    Ok(files) => files,
                    Err(message) => {
                        self.toast_err(message);
                        continue;
                    }
                };
                let Some(p) = pending.filter(|_| !files.paths.is_empty()) else {
                    self.settle_drop(files.offer, false);
                    continue;
                };
                self.external_drop(
                    files.paths,
                    p.target,
                    files.moved || p.shift,
                    p.alt,
                    Some(p.pos),
                    files.offer,
                );
            }
        }
        // drops delivered by winit (X11)
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if !dropped.is_empty() {
            let target = self.external_drop_target(&ctx, &chips, None);
            self.external_drop(dropped, target, shift, alt, ctx.pointer_latest_pos(), None);
        }

        // the Move / Copy menu is modal for the keyboard: Escape cancels it, nothing else
        // reaches the views or the shortcuts underneath
        if self.drop_menu.is_some() {
            self.draw_drop_menu(&ctx);
            ctx.input_mut(|i| {
                i.events.retain(|e| {
                    !matches!(
                        e,
                        egui::Event::Key { .. }
                            | egui::Event::Text(_)
                            | egui::Event::Copy
                            | egui::Event::Cut
                            | egui::Event::Paste(_)
                    )
                })
            });
        }
        let folders = self.ws.all_tabs().map(|tab| (tab.id, &tab.location));
        let folders = egui::Id::new(folders.collect::<Vec<_>>());
        ui::presses::shows(&ctx, folders.value());
        self.draw(ui);
        if self.cfg.show_diagnostics {
            self.diagnostics.frame();
            if self.diagnostics.due() {
                let content =
                    ui::diagnostics::content_bytes(&self.ws, &ctx) + self.inspector.content_bytes();
                self.diagnostics.sample(content);
            }
            egui::Area::new(egui::Id::new("performance-overlay"))
                .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-12., -48.))
                .order(egui::Order::Tooltip)
                .show(&ctx, |ui| {
                    egui::Frame::new()
                        .fill(self.theme.popup)
                        .stroke(egui::Stroke::new(1., self.theme.separator))
                        .corner_radius(self.theme.round(6.0))
                        .inner_margin(10)
                        .show(ui, |ui| {
                            for line in self.diagnostics.lines() {
                                ui.add(
                                    egui::Label::new(egui::RichText::new(line).monospace())
                                        .extend(),
                                );
                            }
                        })
                        .response
                        .hover_text(ui::diagnostics::EXPLANATION);
                });
            ctx.request_repaint_after(Duration::from_secs(1));
        }
        if !self.reported_ready && std::env::var_os("FILESPACE_TIMING").is_some() {
            let t = self.ws.tab();
            if t.listing.state == ScanState::Done && !t.visible_dirty {
                self.reported_ready = true;
                eprintln!(
                    "filespace: first listing drawn {:.1} ms after start ({} entries)",
                    self.started.elapsed().as_secs_f64() * 1000.0,
                    t.listing.entries.len()
                );
            }
        }

        self.execute_all(&ctx);
        self.recompute_visible();
        self.update_watches();
        // (what comes after the keys for the list of file types is typed into its search; a list that was open goes on, but not
        // under the question of a job, which could be answered before anybody has seen it)
        let types = ui::panel::type_search_id(self.ws.tab().id);
        let in_list = was_in_list && self.in_list() && !self.is_asking();
        let goes_on = in_list || ctx.memory(|m| m.has_focus(types));
        // (nothing that comes after the key that has just closed a dialog is for the files)
        if (was_in_list || self.dialog_open(&ctx)) && !goes_on {
            ui::presses::forget(&ctx);
        }

        // only on change: every viewport command also schedules a repaint
        let title = format!("{} — Filespace", self.ws.tab().location.display());
        let tab = self.ws.tab();
        let said = &tab.nav_neighbors;
        // (a click on a tab may just have shown another one, or a key another folder)
        let is_new = self.window_title != title || said.said_in != Some(ctx.cumulative_pass_nr());
        // What gives the keyboard back to the files can move the cursor after they are drawn, such as Down in the filter.
        let field = ctx.memory(|memory| memory.focused());
        let is_back =
            std::mem::replace(&mut self.keyboard_was_at, field).is_some() && field.is_none();
        let said = said.cursor.as_ref().map(|(file, _)| &file.path);
        let is_late = is_back && tab.cursor.is_some() && tab.cursor.as_ref() != said;
        let told = ctx.accesskit_node_builder(egui::accesskit_root_id(), |window| {
            window.set_label(title.as_str());
            if is_new || is_late {
                window.clear_active_descendant();
            }
        });
        if is_late && told.is_some() {
            ctx.request_discard("the cursor moved after the files were drawn");
        }
        if self.window_title != title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.window_title = title;
        }
        self.save_state(false);

        let busy = self
            .ws
            .all_tabs()
            .any(|t| matches!(t.listing.state, ScanState::Loading | ScanState::Partial))
            || self.ops.jobs().iter().any(|j| !j.state.is_finished());
        if busy {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        // A field can get the keyboard in a frame that doesn't draw it. AccessKit panics without a node for it.
        if let Some(field) = ctx.memory(|memory| memory.focused()) {
            ctx.accesskit_node_builder(field, |_| ());
        }
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        ui::chrome::clear_color()
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        ui::chrome::release_after_grab(ctx, raw_input);
        crate::window::return_keys(raw_input);
        ui::views::end_wheel_turn(ctx, raw_input);
        if let Some(dnd) = &self.native_dnd {
            dnd.inject(ctx, raw_input);
        }
        ui::outside::inject(ctx, raw_input);
        if let Some(a) = self.automation.as_mut() {
            a.inject(raw_input);
        }
        ui::presses::together(ctx, self.dialog_open(ctx) && !self.in_list());
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_state(true);
        ui::outside::close(&self.egui_ctx);
        crate::native_dnd::join_detached();
    }
}

// ---------------------------------------------------------------------- free helpers

/// `path` with the home folder shown as `~`.
fn tilde(path: &Path) -> String {
    match dirs::home_dir().and_then(|h| path.strip_prefix(&h).ok().map(Path::to_path_buf)) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// A drop from another app released but not read yet: its target and modifiers at release.
#[derive(Clone, Debug)]
pub(crate) struct DropPlacement {
    dir: PathBuf,
    seed: Arc<Canvas>,
    point: crate::fs::canvas::Point,
}

pub(crate) struct ExternalTarget {
    dir: PathBuf,
    placement: Option<DropPlacement>,
}
impl From<PathBuf> for ExternalTarget {
    fn from(dir: PathBuf) -> Self {
        Self {
            dir,
            placement: None,
        }
    }
}

struct PendingDrop {
    pos: egui::Pos2,
    id: u64,
    target: Option<ExternalTarget>,
    shift: bool,
    alt: bool,
}

/// Pending drop waiting for the user to pick Move / Copy / Link.
struct DropMenu {
    id: u64,
    placement: Option<DropPlacement>,
    sources: SelectedSources,
    dest_dir: PathBuf,
    pos: egui::Pos2,
    /// Negotiated Copy offer awaiting the user's choice.
    offer: Option<crate::native_dnd::DropOffer>,
    /// When the first frame with it began, and the one after that. By then, it is on the screen.
    shown: (Option<f64>, Option<f64>),
    /// It came up right after an answer to another one.
    follows: bool,
    /// The first frame in which it could be answered.
    ready: Option<f64>,
    /// The buttons that went down since then, and are still down.
    pressed: Vec<egui::PointerButton>,
}

impl DropMenu {
    /// How long nobody has read one that came up under their hand: at least until the second half of a double
    /// click is over.
    fn unread_for(ctx: &egui::Context) -> f64 {
        ctx.options(|o| o.input_options.max_double_click_delay)
            .max(0.5)
    }
}

/// Logs slow frames (> 8 ms) when FILESPACE_TIMING is set.
struct FrameTimer(Instant, bool);

impl Drop for FrameTimer {
    fn drop(&mut self) {
        let ms = self.0.elapsed().as_secs_f64() * 1000.0;
        if self.1 && ms > 8.0 {
            eprintln!("filespace: slow frame {ms:.1} ms");
        }
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn reset_for_location(t: &mut Tab, prefs: crate::model::ViewPrefs) {
    t.canvas = None;
    t.canvas_index = None;
    t.canvas_geometry = None;
    t.prefs = prefs;
    t.prefs_dirty = false;
    t.query.text.clear();
    t.query.flatten = false;
    t.listing_before = true;
    t.selection.clear();
    t.cursor = None;
    t.anchor = None;
    t.rename = None;
    t.location_edit = None;
    t.pending_cursor = None;
    t.pending_select.clear();
    t.pending_rename = false;
    t.reveal = false;
    t.jump = None;
    t.jumped = None;
    t.last_click = None;
    t.tree_expanded.clear();
    t.tree_children.clear();
    t.deleted.clear();
    t.collapsed_groups.clear();
    t.visible_dirty = true;
}

/// Remember the tab's cursor for its current folder (restored on Back/Forward).
fn remember_cursor(t: &mut Tab) {
    if let Some(c) = t.cursor.clone() {
        t.remembered_cursor.insert(t.location.clone(), c);
        if t.remembered_cursor.len() > 256 {
            t.remembered_cursor.clear();
        }
    }
}

/// The folder was read: a complete listing, or a capped flatten result (an error state that
/// still carries entries).
fn listed_ok(l: &crate::model::Listing) -> bool {
    match l.state {
        ScanState::Done => true,
        ScanState::Error(_) => !l.entries.is_empty(),
        _ => false,
    }
}

/// `probe_dir` error for a path that did not answer in time.
const NOT_RESPONDING: &str = "not responding";

/// Check a path without risking a UI freeze on a hung network mount: the stat runs on a
/// helper thread and we give up after 400 ms. Ok(true) = readable directory.
fn probe_dir(path: &Path) -> Result<bool, String> {
    probe_dirs(std::slice::from_ref(&path.to_path_buf()))
        .pop()
        .unwrap_or(Ok(false))
}

/// `probe_dir` for several paths in parallel, sharing one 400 ms deadline.
fn probe_dirs(paths: &[PathBuf]) -> Vec<Result<bool, String>> {
    let probe = |path: &Path| {
        if crate::fs::starred::is_virtual(path) {
            return Ok(true);
        }
        let is_dir = std::fs::metadata(path).map(|m| m.is_dir());
        let listed = |dir: bool| {
            if dir {
                std::fs::read_dir(path)?;
            }
            Ok(dir)
        };
        is_dir.and_then(listed).map_err(|e| e.to_string())
    };
    let answers = mounts::look_each(paths, probe).into_iter();
    answers
        .map(|answer| answer.unwrap_or_else(|| Err(NOT_RESPONDING.into())))
        .collect()
}

/// Commands that still fire while a text field has focus.
fn allowed_while_typing(id: CommandId) -> bool {
    matches!(
        id,
        CommandId::CommandPalette
            | CommandId::GoTo
            | CommandId::Quit
            | CommandId::Options
            | CommandId::KeyboardShortcuts
            | CommandId::FocusNextPanel
    )
}

/// Commands that may auto-repeat while their key is held.
fn repeatable(id: CommandId) -> bool {
    matches!(
        id,
        CommandId::ZoomIn | CommandId::ZoomOut | CommandId::NextTab | CommandId::PrevTab
    )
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
    if crate::fs::starred::is_virtual(p) {
        return p.to_path_buf();
    }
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
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        out
    }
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

#[cfg(test)]
#[path = "app/name_tests.rs"]
mod name_tests;

#[cfg(test)]
#[path = "app/refresh_tests.rs"]
mod refresh_tests;
#[cfg(test)]
#[path = "app/tooltip_tests.rs"]
mod tooltip_tests;

#[cfg(test)]
#[path = "app/program_tests.rs"]
mod program_tests;

#[cfg(test)]
#[path = "app/press_tests.rs"]
mod press_tests;
