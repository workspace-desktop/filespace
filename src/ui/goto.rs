//! GoTo popup (design doc 6.2): path autocompletion (~, $VARS, relative to current folder,
//! case-insensitive correction), bookmarks, recents, places and drives, ranked with labeled
//! provenance. Up/Down move, Tab completes the highlighted segment, Enter navigates (or opens a
//! file / reveals it), Ctrl+Enter opens in a new tab, Escape closes.

use crate::commands::Action;
use crate::fs::search::Fuzzy;
use crate::model::{Entry, EntryKind};
use crate::ui::palette::{self, row_colors};
use crate::ui::{Shared, Theme, icons, tips::Tip};
use crate::workspace::{Destination, Workspace};
use crossbeam_channel::{Receiver, Sender};
use egui::{Color32, Id, Modifiers, vec2};
use egui_phosphor::regular as ph;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Maximum directory entries read for completion.
const MAX_DIR_ENTRIES: usize = 2000;
/// Maximum completion rows shown.
const MAX_COMPLETIONS: usize = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    /// Typed-path completions.
    Paths,
    Bookmarks,
    Recents,
    Places,
    Drives,
}

impl Section {
    fn label(self) -> &'static str {
        match self {
            Section::Paths => "Paths",
            Section::Bookmarks => "Bookmarks",
            Section::Recents => "Recent",
            Section::Places => "Places",
            Section::Drives => "Drives",
        }
    }
    fn icon(self) -> &'static str {
        match self {
            Section::Paths => ph::PATH,
            Section::Bookmarks => ph::BOOKMARK_SIMPLE,
            Section::Recents => ph::CLOCK_COUNTER_CLOCKWISE,
            Section::Places => ph::HOUSE,
            Section::Drives => ph::HARD_DRIVES,
        }
    }
}

#[derive(Clone, Debug)]
pub struct GoItem {
    pub section: Section,
    pub label: String,
    /// Dim detail (path display, drive usage…).
    pub detail: String,
    pub path: PathBuf,
    pub is_dir: bool,
    /// Highlighted char indices in `label`.
    pub hl: Vec<usize>,
    /// For completions: the text to put in the box on Tab.
    pub complete_to: Option<String>,
}

impl GoItem {
    /// No other row has the same.
    fn id(&self) -> (&'static str, &Path) {
        (self.section.label(), &self.path)
    }
}

/// One cached directory listing: (name, is_dir).
type DirList = Arc<Vec<(String, bool)>>;

/// Directory listings are reused for this long by the completion worker.
const DIR_CACHE_TTL: Duration = Duration::from_secs(3);
/// How long the UI thread waits for fresh completions right after a keystroke (avoids a frame
/// of stale rows for local folders; a slow folder just shows the previous results).
const COMPLETION_WAIT: Duration = if cfg!(test) {
    Duration::from_secs(5)
} else {
    Duration::from_millis(15)
};
/// Enter on a typed path: give up checking that it exists after this long.
const VALIDATE_TIMEOUT: Duration = Duration::from_millis(300);
/// A completion request outstanding for this long marks the worker as stuck (hung mount); the
/// next request goes to a fresh worker.
const WORKER_STUCK_AFTER: Duration = Duration::from_secs(1);
/// Upper bound on completion worker threads alive at once (stuck ones included).
const MAX_WORKERS: usize = 4;

static LIVE_WORKERS: AtomicUsize = AtomicUsize::new(0);

/// Background path completion: the worker owns the directory cache, serves only the newest
/// request (the queue is drained and coalesced), and tags every answer with its generation so
/// the UI ignores stale ones.
struct Completer {
    tx: Sender<CompletionReq>,
    rx: Receiver<CompletionResp>,
}

struct CompletionReq {
    generation: u64,
    query: String,
    base: PathBuf,
    show_hidden: bool,
}

struct CompletionResp {
    generation: u64,
    items: Vec<GoItem>,
}

struct Pending {
    generation: u64,
    since: Instant,
}

impl Completer {
    fn spawn(ctx: &egui::Context) -> Option<Completer> {
        let (tx, req_rx) = crossbeam_channel::unbounded::<CompletionReq>();
        let (resp_tx, rx) = crossbeam_channel::unbounded::<CompletionResp>();
        let ctx = ctx.clone();
        LIVE_WORKERS.fetch_add(1, Ordering::SeqCst);
        let spawned = std::thread::Builder::new()
            .name("goto-complete".into())
            .spawn(move || {
                completion_worker(req_rx, resp_tx, ctx);
                LIVE_WORKERS.fetch_sub(1, Ordering::SeqCst);
            });
        if spawned.is_err() {
            LIVE_WORKERS.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Completer { tx, rx })
    }
}

fn completion_worker(rx: Receiver<CompletionReq>, tx: Sender<CompletionResp>, ctx: egui::Context) {
    let mut cache = DirCache::default();
    let mut fuzzy = Fuzzy::default();
    while let Ok(mut req) = rx.recv() {
        while let Ok(newer) = rx.try_recv() {
            req = newer; // only the latest request matters
        }
        let items = completions(
            &mut cache,
            &mut fuzzy,
            &req.query,
            &req.base,
            req.show_hidden,
        );
        if tx
            .send(CompletionResp {
                generation: req.generation,
                items,
            })
            .is_err()
        {
            return; // popup closed
        }
        crate::ui::wake::request(&ctx);
    }
}

/// Per-worker cache of directory listings with a short TTL.
#[derive(Default)]
struct DirCache {
    map: HashMap<PathBuf, (Instant, Option<DirList>)>,
}

impl DirCache {
    fn list(&mut self, dir: &Path) -> Option<DirList> {
        if let Some((t, v)) = self.map.get(dir)
            && t.elapsed() < DIR_CACHE_TTL
        {
            return v.clone();
        }
        let v = std::fs::read_dir(dir).ok().map(|rd| {
            let mut out: Vec<(String, bool)> = Vec::new();
            for e in rd.flatten().take(MAX_DIR_ENTRIES) {
                let name = e.file_name().to_string_lossy().into_owned();
                let is_dir = match e.file_type() {
                    Ok(ft) if ft.is_symlink() => e.path().is_dir(),
                    Ok(ft) => ft.is_dir(),
                    Err(_) => false,
                };
                out.push((name, is_dir));
            }
            Arc::new(out)
        });
        if self.map.len() > 64 {
            self.map.retain(|_, (t, _)| t.elapsed() < DIR_CACHE_TTL);
        }
        self.map
            .insert(dir.to_path_buf(), (Instant::now(), v.clone()));
        v
    }
}

/// Run `f` on a helper thread and wait at most `timeout` for it (`None` = timed out; the
/// helper finishes in the background).
fn with_timeout<T: Send + 'static>(
    timeout: Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = crossbeam_channel::bounded(1);
    std::thread::Builder::new()
        .name("goto-check".into())
        .spawn(move || {
            let _ = tx.send(f());
        })
        .ok()?;
    rx.recv_timeout(timeout).ok()
}

pub struct GoToState {
    pub text: String,
    pub selected: usize,
    /// Folder the popup was opened from (for relative paths).
    pub base: PathBuf,
    pub just_opened: bool,
    /// Inline error ("No such file or folder").
    pub error: Option<String>,
    items: Vec<GoItem>,
    computed_for: Option<String>,
    /// Latest typed-path completions received from the worker (shown until newer ones arrive).
    path_items: Vec<GoItem>,
    completer: Option<Completer>,
    next_generation: u64,
    pending: Option<Pending>,
    fuzzy: Fuzzy,
    scroll: bool,
    /// Put the cursor at the end of the text next frame (after Tab completion).
    cursor_to_end: bool,
    /// The number of this frame, and of the last one in which the highlighted row was gone.
    frame: u64,
    lost_in: Option<u64>,
}

impl GoToState {
    pub fn new(base: PathBuf) -> GoToState {
        GoToState {
            text: String::new(),
            selected: 0,
            base,
            just_opened: true,
            error: None,
            items: Vec::new(),
            computed_for: None,
            path_items: Vec::new(),
            completer: None,
            next_generation: 0,
            pending: None,
            fuzzy: Fuzzy::default(),
            scroll: true,
            cursor_to_end: false,
            frame: 0,
            lost_in: None,
        }
    }

    /// From now on, the folders are on a drive that doesn't answer.
    #[cfg(test)]
    pub(crate) fn hang(&mut self) {
        let (tx, requests) = crossbeam_channel::unbounded();
        std::mem::forget(requests);
        // (a test needn't wait for an answer of this one)
        let (_, rx) = crossbeam_channel::unbounded();
        self.completer = Some(Completer { tx, rx });
    }

    /// The highlighted row, unless that is only the first one.
    fn chosen(&self) -> Option<&GoItem> {
        self.items.get(self.selected).filter(|_| self.selected > 0)
    }

    /// Ask the worker for completions of the current text (or clear them for empty text).
    fn request_completions(&mut self, ctx: &egui::Context, show_hidden: bool) {
        let q = self.text.trim().to_string();
        if q.is_empty() {
            self.path_items.clear();
            self.pending = None;
            return;
        }
        // a worker stuck on a hung mount is abandoned (it exits once unblocked)
        let stuck = self
            .pending
            .as_ref()
            .is_some_and(|p| p.since.elapsed() > WORKER_STUCK_AFTER);
        if stuck && LIVE_WORKERS.load(Ordering::SeqCst) < MAX_WORKERS {
            self.completer = None;
        }
        if self.completer.is_none() {
            self.completer = Completer::spawn(ctx);
        }
        let Some(c) = &self.completer else { return };
        self.next_generation += 1;
        let req = CompletionReq {
            generation: self.next_generation,
            query: q,
            base: self.base.clone(),
            show_hidden,
        };
        if c.tx.send(req).is_ok() {
            let since = if stuck {
                Instant::now()
            } else {
                self.pending
                    .as_ref()
                    .map(|p| p.since)
                    .unwrap_or_else(Instant::now)
            };
            self.pending = Some(Pending {
                generation: self.next_generation,
                since,
            });
        } else {
            self.completer = None;
        }
    }

    /// Take the newest completions if they arrived (waiting up to `wait`). True when updated.
    fn poll_completions(&mut self, wait: Duration) -> bool {
        let (Some(c), Some(want)) = (&self.completer, self.pending.as_ref().map(|p| p.generation))
        else {
            return false;
        };
        let deadline = Instant::now() + wait;
        let mut changed = false;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let resp = if left.is_zero() {
                c.rx.try_recv().ok()
            } else {
                c.rx.recv_timeout(left).ok()
            };
            let Some(resp) = resp else { return changed };
            self.path_items = resp.items;
            changed = true;
            if resp.generation == want {
                self.pending = None;
                return true;
            }
            // an older answer (shown until the newest arrives); the worker is alive
            if let Some(p) = &mut self.pending {
                p.since = Instant::now();
            }
        }
    }

    /// Drive the shared completion worker from an alternate native frontend.
    #[allow(dead_code)] // consumed by the optional GPUI binary
    pub(crate) fn native_items(
        &mut self,
        text: &str,
        ctx: &egui::Context,
        show_hidden: bool,
        user: &crate::config::UserData,
        places: &[(String, PathBuf)],
        mounts: &[crate::model::Mount],
    ) -> Vec<GoItem> {
        if self.text != text {
            self.text = text.to_owned();
            self.request_completions(ctx, show_hidden);
        }
        self.poll_completions(std::time::Duration::ZERO);
        recompute_sources(self, user, places, mounts);
        self.items.clone()
    }

    /// Completions are outstanding for longer than a moment (slow or hung folder).
    fn completion_slow(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|p| p.since.elapsed() > Duration::from_millis(500))
    }
}

/// List what there is for the text, if that is another one than before.
fn follow_text(ctx: &egui::Context, state: &mut GoToState, sh: &Shared) -> bool {
    if state.computed_for.as_deref() == Some(state.text.as_str()) {
        return false;
    }
    state.computed_for = Some(state.text.clone());
    state.selected = 0;
    state.scroll = true;
    state.request_completions(ctx, sh.cfg.show_hidden);
    state.poll_completions(COMPLETION_WAIT);
    recompute(state, sh);
    true
}

/// Returns false when the popup should close.
pub fn show(ctx: &egui::Context, state: &mut GoToState, sh: &mut Shared, ws: &Workspace) -> bool {
    let _ = ws;
    let theme = sh.theme.clone();
    state.frame = ctx.cumulative_frame_nr();
    // Alt+Up: go to the typed folder's parent.
    if palette::take_chord(ctx, false, false, true, egui::Key::ArrowUp) {
        parent_text(state);
    }
    if !follow_text(ctx, state, sh) && state.poll_completions(Duration::ZERO) {
        recompute(state, sh);
    }

    let keys = palette::list_keys(ctx, &mut state.selected, state.items.len());
    if keys.moved {
        state.scroll = true;
    }
    if keys.escape {
        return false;
    }
    if keys.tab {
        complete(state, sh);
        // (screen readers would say a row for the text before)
        follow_text(ctx, state, sh);
    }
    if state.pending.is_some() {
        ctx.request_repaint_after(Duration::from_millis(100));
    }
    if let Some(m) = keys.accept
        && accept(state, sh, m)
    {
        return false;
    }

    let just_opened = std::mem::replace(&mut state.just_opened, false);
    if std::mem::take(&mut state.cursor_to_end) {
        palette::set_text_cursor(ctx, Id::new("filespace_goto").with("q"), &state.text, false);
    }
    let scroll = std::mem::replace(&mut state.scroll, false);
    let id = Id::new("filespace_goto");
    let mut clicked: Option<(usize, Modifiers)> = None;
    let mut up_clicked = false;
    let (_, outside) = palette::popup_shell(ctx, id, &theme, palette::POPUP_WIDTH, |ui| {
        ui.horizontal(|ui| {
            let w = ui.available_width() - 30.0;
            ui.allocate_ui(vec2(w, 30.0), |ui| {
                let r = palette::search_field_with_icon(
                    ui,
                    &theme,
                    id.with("q"),
                    &mut state.text,
                    "Open or expand a folder…  (~, $VAR, relative paths)",
                    just_opened,
                    ph::FOLDER_OPEN,
                );
                palette::keep_focus(&r);
                if r.changed() {
                    state.error = None;
                }
            });
            if ui
                .add(
                    egui::Button::new(egui::RichText::new(ph::ARROW_UP).color(theme.text_dim))
                        .frame(false),
                )
                .named("Parent folder")
                .tip("Parent folder (Alt+Up)")
                .clicked()
            {
                up_clicked = true;
            }
        });
        if let Some(e) = &state.error {
            ui.horizontal(|ui| {
                ui.add_space(8.0);
                ui.colored_label(theme.error, format!("{} {e}", ph::WARNING_CIRCLE));
            });
        } else if state.completion_slow() {
            ui.horizontal(|ui| {
                ui.add_space(8.0);
                ui.add(egui::Spinner::new().size(12.0).color(theme.text_dim));
                ui.label(
                    egui::RichText::new("Folder not responding…")
                        .small()
                        .color(theme.text_dim),
                );
            });
        }
        palette::list_area(ui, "goto_list", palette::max_list_height(ctx), |ui| {
            if state.items.is_empty() {
                let web = crate::fs::web::Address::parse(&state.text).is_some();
                let text = if web {
                    "Press Enter to open this address in the Inspector"
                } else {
                    "No matches"
                };
                palette::no_matches_row(ui, &theme, text);
                return;
            }
            let body = egui::TextStyle::Body.resolve(ui.style());
            let small = egui::TextStyle::Small.resolve(ui.style());
            let mut last: Option<Section> = None;
            for (i, it) in state.items.iter().enumerate() {
                if last != Some(it.section) {
                    palette::section_header(ui, &theme, it.section.label(), it.section.icon());
                    last = Some(it.section);
                }
                let sel = i == state.selected;
                // (a click is for the row that was on the screen, see `crate::ui::presses`)
                let (resp, rect) =
                    palette::list_row(ui, &theme, (it.id(), &it.label), sel, 24.0, scroll);
                let resp = resp.described(&it.detail);
                if sel && is_for_older_text(state, it) {
                    palette::unsay_row(ui);
                }
                if ui.is_rect_visible(rect) {
                    let (text, dim) = row_colors(&theme, sel);
                    let (glyph, color) = item_icon(it, &theme);
                    let x0 = rect.left() + 10.0;
                    ui.painter().text(
                        egui::pos2(x0 + 7.0, rect.center().y),
                        egui::Align2::CENTER_CENTER,
                        glyph,
                        body.clone(),
                        if sel { theme.selection_text } else { color },
                    );
                    let x1 = x0 + 22.0;
                    let hl = if sel {
                        theme.selection_text
                    } else {
                        theme.accent
                    };
                    let lr = palette::paint_job_centered(
                        ui,
                        &resp,
                        rect,
                        x1,
                        palette::highlight_job(&it.label, &it.hl, body.clone(), text, hl),
                        (rect.right() - x1 - 8.0) * 0.6,
                    );
                    if !it.detail.is_empty() {
                        let x2 = lr.right() + 10.0;
                        palette::paint_job_centered(
                            ui,
                            &resp,
                            rect,
                            x2,
                            palette::plain_job(&it.detail, small.clone(), dim),
                            rect.right() - x2 - 8.0,
                        );
                    }
                }
                if resp.clicked() {
                    clicked = Some((i, ui.input(|i| i.modifiers)));
                }
                if resp.middle_clicked() {
                    clicked = Some((i, Modifiers::CTRL));
                }
            }
        });
        palette::key_hints(
            ui,
            &theme,
            &[
                ("Up Down", "navigate"),
                ("Enter", "open"),
                ("Tab", "expand"),
                ("Ctrl+Enter", "new tab"),
                ("Shift+Enter", "split"),
                ("Escape", "dismiss"),
            ],
        );
    });
    if up_clicked {
        parent_text(state);
    }
    if let Some((i, m)) = clicked {
        state.selected = i;
        if let Some(it) = state.items.get(i).cloned() {
            open_item(sh, &it.path, it.is_dir, m);
            return false;
        }
    }
    !outside
}

fn item_icon(it: &GoItem, theme: &Theme) -> (&'static str, Color32) {
    match it.section {
        Section::Drives => (ph::HARD_DRIVE, theme.text_dim),
        Section::Places if it.is_dir => (place_icon(&it.label), theme.folder),
        _ => icons::icon_for(&fake_entry(&it.path, it.is_dir), theme),
    }
}

fn place_icon(label: &str) -> &'static str {
    match label.to_lowercase().as_str() {
        "home" => ph::HOUSE,
        "desktop" => ph::DESKTOP,
        "downloads" => ph::DOWNLOAD_SIMPLE,
        "music" => ph::MUSIC_NOTES,
        "pictures" => ph::IMAGE,
        "videos" => ph::FILM_STRIP,
        "documents" => ph::FILE_TEXT,
        _ => ph::FOLDER,
    }
}

/// A metadata-free `Entry` for icon lookup (no stat).
pub fn fake_entry(path: &Path, is_dir: bool) -> Entry {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    Entry {
        path: path.to_path_buf(),
        hidden: name.starts_with('.'),
        name,
        kind: if is_dir {
            EntryKind::Dir
        } else {
            EntryKind::File
        },
        size: None,
        modified: None,
        created: None,
        accessed: None,
        mode: 0,
        uid: 0,
        gid: 0,
        dev_ino: (0, 0),
        is_symlink: false,
        link_target: None,
        rel_parent: None,
    }
}

fn destination(m: Modifiers) -> Destination {
    if m.ctrl || m.command {
        Destination::NewTab
    } else if m.shift {
        Destination::SplitRight
    } else {
        Destination::CurrentTab
    }
}

fn open_item(sh: &mut Shared, path: &Path, is_dir: bool, m: Modifiers) {
    let dest = destination(m);
    if is_dir {
        sh.act(Action::Navigate {
            tab: None,
            path: path.to_path_buf(),
            dest,
        });
    } else {
        sh.act(Action::Reveal {
            path: path.to_path_buf(),
            dest,
        });
    }
}

/// Whether the highlighted entry may belong to an older text. Until the worker has answered, that is any typed-path row. If
/// the text is a folder, that folder will be the first row, so another one that is there now isn't meant.
fn is_for_older_text(state: &GoToState, highlighted: &GoItem) -> bool {
    let will_be_folder = state.selected == 0 && state.text.trim().ends_with('/');
    state.pending.is_some() && (will_be_folder || highlighted.section == Section::Paths)
}

/// The highlighted entry, but none that may belong to an older text, and not the first row if the one that was on the
/// screen is gone.
fn highlighted(state: &mut GoToState, sh: &Shared) -> Option<GoItem> {
    if state.pending.is_some() && state.poll_completions(VALIDATE_TIMEOUT / 2) {
        recompute(state, sh);
    }
    let is_gone = state.lost_in == Some(state.frame);
    let it = state.items.get(state.selected)?;
    (!is_gone && !is_for_older_text(state, it)).then(|| it.clone())
}

/// Enter: the highlighted entry, or the typed path when it exists and nothing is listed.
/// Returns true when the popup should close.
/// Typed-path rows that may belong to an older text are not opened by Enter; the typed path
/// is validated instead (on a helper thread, giving up after [`VALIDATE_TIMEOUT`]).
fn accept(state: &mut GoToState, sh: &mut Shared, m: Modifiers) -> bool {
    if let Some(address) = crate::fs::web::Address::parse(&state.text) {
        sh.act(Action::OpenWeb(address));
        return true;
    }
    if let Some(it) = highlighted(state, sh) {
        open_item(sh, &it.path, it.is_dir, m);
        return true;
    }
    if state.text.trim().is_empty() {
        return false;
    }
    let p = resolve_input(&state.text, &state.base);
    let p2 = p.clone();
    let found = with_timeout(VALIDATE_TIMEOUT, move || {
        correct_case(&p2).map(|real| {
            let is_dir = real.is_dir();
            (real, is_dir)
        })
    });
    match found {
        Some(Some((real, is_dir))) => {
            open_item(sh, &real, is_dir, m);
            true
        }
        Some(None) => {
            state.error = Some(format!("No such file or folder: {}", display_path(&p)));
            false
        }
        None => {
            state.error = Some(format!("Not responding: {}", display_path(&p)));
            false
        }
    }
}

/// Tab: replace the text with the highlighted entry (folders get a trailing '/').
fn complete(state: &mut GoToState, sh: &Shared) {
    let Some(it) = highlighted(state, sh) else {
        return;
    };
    let mut t = match &it.complete_to {
        Some(c) => c.clone(),
        None => display_path(&it.path),
    };
    if it.is_dir && !t.ends_with('/') {
        t.push('/');
    }
    state.text = t;
    state.selected = 0;
    state.cursor_to_end = true;
    state.scroll = true;
}

/// Replace the text with the parent of the typed folder (or of the base folder).
fn parent_text(state: &mut GoToState) {
    let cur = if state.text.trim().is_empty() {
        state.base.clone()
    } else {
        let p = resolve_input(&state.text, &state.base);
        if state.text.ends_with('/') {
            p
        } else {
            p.parent().map(Path::to_path_buf).unwrap_or(p)
        }
    };
    let parent = cur.parent().map(Path::to_path_buf).unwrap_or(cur);
    let mut t = display_path(&parent);
    if !t.ends_with('/') {
        t.push('/');
    }
    state.text = t;
    state.selected = 0;
    state.cursor_to_end = true;
}

/// Home-relative display ("~/Documents").
pub fn display_path(p: &Path) -> String {
    if let Some(home) = dirs::home_dir() {
        if p == home {
            return "~".into();
        }
        if let Ok(rest) = p.strip_prefix(&home) {
            return format!("~/{}", rest.display());
        }
    }
    p.display().to_string()
}

/// Rebuild the rows: the worker's latest typed-path completions, then bookmarks / recents /
/// places / drives filtered by the current text (no filesystem access here). If one was chosen,
/// that stays so, wherever it is now.
fn recompute(state: &mut GoToState, sh: &Shared) {
    let chosen = state.chosen().cloned();
    recompute_sources(state, sh.user, sh.places, sh.mounts);
    let row_of = |chosen: &GoItem| state.items.iter().position(|it| it.id() == chosen.id());
    let row = chosen.as_ref().and_then(row_of);
    if chosen.is_some() && row.is_none() {
        state.lost_in = Some(state.frame);
    }
    let row = row.unwrap_or(0);
    state.scroll |= row != state.selected;
    state.selected = row;
}
fn recompute_sources(
    state: &mut GoToState,
    user: &crate::config::UserData,
    places: &[(String, PathBuf)],
    mounts: &[crate::model::Mount],
) {
    let text = state.text.clone();
    let q = text.trim();
    let mut items: Vec<GoItem> = Vec::new();

    // ---- typed-path completions (from the background worker)
    if !q.is_empty() {
        items.extend(state.path_items.iter().cloned());
    }

    // ---- bookmarks / recents / places / drives (fuzzy over label + path)
    let filter = !q.is_empty();
    let pattern = q.to_string();
    let add = |items: &mut Vec<GoItem>,
               fz: &mut Fuzzy,
               section: Section,
               label: String,
               path: &Path,
               detail: String,
               cap: usize| {
        if items.iter().filter(|i| i.section == section).count() >= cap {
            return;
        }
        if items
            .iter()
            .any(|i| i.path == path && i.section != Section::Paths)
        {
            return;
        }
        let hl = if filter {
            let shown = display_path(path);
            match fz.indices(&pattern, &label) {
                Some((_, hl)) => hl,
                None => {
                    if fz.score(&pattern, &shown).is_none()
                        && fz.score(&pattern, &path.to_string_lossy()).is_none()
                    {
                        return;
                    }
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        items.push(GoItem {
            section,
            label,
            detail,
            path: path.to_path_buf(),
            is_dir: true,
            hl,
            complete_to: None,
        });
    };
    let cap = if filter { 6 } else { 50 };
    for b in &user.bookmarks {
        let label = b.label.clone().unwrap_or_else(|| name_of(&b.path));
        add(
            &mut items,
            &mut state.fuzzy,
            Section::Bookmarks,
            label,
            &b.path,
            display_path(&b.path),
            cap,
        );
    }
    for r in user.recents.iter().take(if filter { 50 } else { 10 }) {
        add(
            &mut items,
            &mut state.fuzzy,
            Section::Recents,
            name_of(r),
            r,
            display_path(r),
            cap,
        );
    }
    for (label, p) in places {
        add(
            &mut items,
            &mut state.fuzzy,
            Section::Places,
            label.clone(),
            p,
            display_path(p),
            cap,
        );
    }
    for m in mounts {
        let label = if m.label.is_empty() {
            m.mount_point.display().to_string()
        } else {
            m.label.clone()
        };
        let detail = if m.total > 0 {
            format!(
                "{} · {} free of {}",
                m.mount_point.display(),
                fmt_size(m.free),
                fmt_size(m.total)
            )
        } else {
            m.mount_point.display().to_string()
        };
        add(
            &mut items,
            &mut state.fuzzy,
            Section::Drives,
            label,
            &m.mount_point,
            detail,
            cap,
        );
    }
    state.items = items;
}

fn name_of(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

/// Human size; same formatting as the file lists.
pub fn fmt_size(b: u64) -> String {
    crate::query::format_size(b)
}

/// Split typed text into (folder part as typed incl. trailing '/', last segment).
fn split_typed(q: &str) -> (Option<&str>, &str) {
    match q.rfind('/') {
        Some(i) => (Some(&q[..=i]), &q[i + 1..]),
        None => (None, q),
    }
}

/// Typed-path completions for `q`. Touches the filesystem (read_dir / stat), so it only runs
/// on the completion worker.
fn completions(
    cache: &mut DirCache,
    fuzzy: &mut Fuzzy,
    q: &str,
    base: &Path,
    show_hidden: bool,
) -> Vec<GoItem> {
    let mut out = Vec::new();
    let unquoted = strip_quotes(q);
    if unquoted.starts_with("file://") {
        // a URI: offer the decoded path itself
        let p = resolve_input(q, base);
        if let Some(real) = correct_case(&p) {
            let is_dir = real.is_dir();
            out.push(GoItem {
                section: Section::Paths,
                label: name_of(&real),
                detail: display_path(&real),
                complete_to: Some(display_path(&real)),
                is_dir,
                path: real,
                hl: vec![],
            });
        }
        return out;
    }
    let (dir_part, seg) = split_typed(unquoted);
    // "~" or "$VAR" alone: offer the resolved folder itself
    if dir_part.is_none() && (seg == "~" || seg.starts_with('$')) {
        let p = resolve_input(seg, base);
        if p.is_dir() {
            out.push(GoItem {
                section: Section::Paths,
                label: display_path(&p),
                detail: String::new(),
                complete_to: Some(format!("{seg}/")),
                is_dir: true,
                path: p,
                hl: vec![],
            });
        }
        return out;
    }
    let dir = match dir_part {
        Some(d) => resolve_input(d, base),
        None => base.to_path_buf(),
    };
    let Some(dir) = correct_case(&dir) else {
        return out;
    };
    let Some(list) = cache.list(&dir) else {
        return out;
    };
    let typed_prefix = dir_part.unwrap_or("").to_string();
    if dir_part.is_some() && seg.is_empty() {
        // "folder/": the folder itself comes first so Enter opens it; Down moves into children
        out.push(GoItem {
            section: Section::Paths,
            label: display_path(&dir),
            detail: "open this folder".into(),
            complete_to: Some(typed_prefix.clone()),
            is_dir: true,
            path: dir.clone(),
            hl: vec![],
        });
    }
    let seg_l = seg.to_lowercase();
    let want_hidden = show_hidden || seg.starts_with('.');
    // (rank, is_dir, score, name, hl): rank 0 exact, 1 prefix, 2 fuzzy
    let mut scored: Vec<(u8, bool, u32, String, Vec<usize>)> = Vec::new();
    for (name, is_dir) in list.iter() {
        if name.starts_with('.') && !want_hidden {
            continue;
        }
        if seg.is_empty() {
            scored.push((1, *is_dir, 0, name.clone(), vec![]));
            continue;
        }
        let nl = name.to_lowercase();
        if nl == seg_l {
            scored.push((
                0,
                *is_dir,
                0,
                name.clone(),
                (0..name.chars().count()).collect(),
            ));
        } else if nl.starts_with(&seg_l) {
            scored.push((
                1,
                *is_dir,
                0,
                name.clone(),
                (0..seg.chars().count()).collect(),
            ));
        } else if let Some((s, hl)) = fuzzy.indices(seg, name) {
            scored.push((2, *is_dir, s, name.clone(), hl));
        }
    }
    scored.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(b.1.cmp(&a.1))
            .then(b.2.cmp(&a.2))
            .then_with(|| a.3.to_lowercase().cmp(&b.3.to_lowercase()))
    });
    for (_, is_dir, _, name, hl) in scored.into_iter().take(MAX_COMPLETIONS) {
        let path = dir.join(&name);
        out.push(GoItem {
            section: Section::Paths,
            detail: String::new(),
            complete_to: Some(format!("{typed_prefix}{name}")),
            label: name,
            path,
            is_dir,
            hl,
        });
    }
    out
}

/// If `p` does not exist, try to fix the casing of each missing component by a unique
/// case-insensitive match in its parent. Returns the existing path (or `None`).
pub fn correct_case(p: &Path) -> Option<PathBuf> {
    if p.exists() {
        return Some(p.to_path_buf());
    }
    let mut cur = PathBuf::new();
    for c in p.components() {
        match c {
            Component::RootDir | Component::Prefix(_) => cur.push(c.as_os_str()),
            Component::Normal(name) => {
                let cand = cur.join(name);
                if cand.exists() {
                    cur = cand;
                    continue;
                }
                let want = name.to_string_lossy().to_lowercase();
                let rd = std::fs::read_dir(if cur.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    &cur
                })
                .ok()?;
                let mut found: Option<PathBuf> = None;
                for e in rd.flatten().take(MAX_DIR_ENTRIES * 4) {
                    if e.file_name().to_string_lossy().to_lowercase() == want {
                        if found.is_some() {
                            return None; // ambiguous
                        }
                        found = Some(e.path());
                    }
                }
                cur = found?;
            }
            _ => cur.push(c.as_os_str()),
        }
    }
    cur.exists().then_some(cur)
}

fn strip_quotes(s: &str) -> &str {
    let s = s.trim();
    for q in ['"', '\''] {
        if s.len() >= 2 && s.starts_with(q) && s.ends_with(q) {
            return &s[1..s.len() - 1];
        }
    }
    // an unterminated leading quote while typing
    s.strip_prefix('"')
        .or_else(|| s.strip_prefix('\''))
        .unwrap_or(s)
}

fn percent_decode(s: &str) -> std::ffi::OsString {
    use std::os::unix::ffi::OsStringExt;
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let h = std::str::from_utf8(&b[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok());
            if let Some(v) = h {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    std::ffi::OsString::from_vec(out)
}

fn expand_vars(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '$' {
            if chars.get(i + 1) == Some(&'{') {
                if let Some(end) = chars[i + 2..].iter().position(|c| *c == '}') {
                    let name: String = chars[i + 2..i + 2 + end].iter().collect();
                    match std::env::var(&name) {
                        Ok(v) if !name.is_empty() => out.push_str(&v),
                        _ => out.extend(&chars[i..i + 3 + end]),
                    }
                    i += 3 + end;
                    continue;
                }
            } else {
                let mut j = i + 1;
                while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                    j += 1;
                }
                if j > i + 1 {
                    let name: String = chars[i + 1..j].iter().collect();
                    match std::env::var(&name) {
                        Ok(v) => out.push_str(&v),
                        Err(_) => out.extend(&chars[i..j]),
                    }
                    i = j;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Lexically normalize `.`/`..` (never above the root).
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !out.has_root() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        out
    }
}

/// Expand `~`, `$VAR`/`${VAR}`, strip surrounding quotes, resolve relative to `base`, and
/// normalize `.`/`..` lexically. Does not touch the filesystem.
pub fn resolve_input(input: &str, base: &std::path::Path) -> PathBuf {
    let s = strip_quotes(input);
    if s.is_empty() {
        return base.to_path_buf();
    }
    if let Some(rest) = s.strip_prefix("file://") {
        let rest = rest.strip_prefix("localhost").unwrap_or(rest);
        let rest = rest.split(['?', '#']).next().unwrap_or(rest);
        return normalize(Path::new(&percent_decode(rest)));
    }
    let home = || dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
    let expanded: PathBuf = if s == "~" {
        home()
    } else if let Some(rest) = s.strip_prefix("~/") {
        home().join(expand_vars(rest))
    } else {
        PathBuf::from(expand_vars(s))
    };
    let abs = if expanded.is_absolute() {
        expanded
    } else {
        base.join(expanded)
    };
    normalize(&abs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::palette::smoke::Env;

    fn home() -> PathBuf {
        PathBuf::from(std::env::var("HOME").unwrap())
    }

    #[test]
    fn tilde() {
        let b = Path::new("/base");
        assert_eq!(resolve_input("~", b), home());
        assert_eq!(resolve_input("~/x", b), home().join("x"));
        assert_eq!(resolve_input("  ~/x/  ", b), home().join("x"));
    }

    #[test]
    fn env_vars() {
        let b = Path::new("/base");
        assert_eq!(resolve_input("$HOME", b), home());
        assert_eq!(resolve_input("${HOME}/a", b), home().join("a"));
        assert_eq!(resolve_input("$HOME/a/b", b), home().join("a/b"));
        // unknown variables stay literal (relative to base)
        assert_eq!(
            resolve_input("$NO_SUCH_VAR_FILESPACE/x", b),
            PathBuf::from("/base/$NO_SUCH_VAR_FILESPACE/x")
        );
    }

    #[test]
    fn quotes() {
        let b = Path::new("/base");
        assert_eq!(resolve_input("\"/tmp/a b\"", b), PathBuf::from("/tmp/a b"));
        assert_eq!(resolve_input("'/tmp/x'", b), PathBuf::from("/tmp/x"));
        assert_eq!(resolve_input("'~/q'", b), home().join("q"));
    }

    #[test]
    fn relative_and_dots() {
        let b = Path::new("/base/dir");
        assert_eq!(resolve_input("sub", b), PathBuf::from("/base/dir/sub"));
        assert_eq!(
            resolve_input("./sub/./x", b),
            PathBuf::from("/base/dir/sub/x")
        );
        assert_eq!(resolve_input("..", b), PathBuf::from("/base"));
        assert_eq!(resolve_input("../../..", b), PathBuf::from("/"));
        assert_eq!(resolve_input("/a/b/../c", b), PathBuf::from("/a/c"));
        assert_eq!(resolve_input("", b), PathBuf::from("/base/dir"));
    }

    #[test]
    fn trailing_slash() {
        let b = Path::new("/base");
        assert_eq!(resolve_input("/tmp/", b), PathBuf::from("/tmp"));
        assert_eq!(resolve_input("/", b), PathBuf::from("/"));
    }

    #[test]
    fn file_uri() {
        let b = Path::new("/base");
        assert_eq!(
            resolve_input("file:///tmp/a%20b/%C3%A9", b),
            PathBuf::from("/tmp/a b/é")
        );
        assert_eq!(
            resolve_input("file://localhost/etc/hosts", b),
            PathBuf::from("/etc/hosts")
        );
        assert_eq!(resolve_input("'file:///x/y/'", b), PathBuf::from("/x/y"));
        assert_eq!(resolve_input("file:///a/100%", b), PathBuf::from("/a/100%"));
    }

    #[test]
    fn split() {
        assert_eq!(split_typed("~/Doc"), (Some("~/"), "Doc"));
        assert_eq!(split_typed("abc"), (None, "abc"));
        assert_eq!(split_typed("/usr/"), (Some("/usr/"), ""));
    }

    #[test]
    fn background_completion_latest_wins() {
        let dir = std::env::temp_dir().join(format!("filespace-goto-bg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Apple")).unwrap();
        std::fs::create_dir_all(dir.join("Banana")).unwrap();
        let ctx = egui::Context::default();
        let mut st = GoToState::new(dir.clone());
        // several keystrokes in a row: only the latest generation is applied
        for t in ["a", "ap", "b", "ba"] {
            st.text = t.into();
            st.request_completions(&ctx, false);
        }
        let t0 = Instant::now();
        while st.pending.is_some() {
            st.poll_completions(Duration::from_millis(50));
            assert!(t0.elapsed() < Duration::from_secs(5));
        }
        assert_eq!(
            st.path_items.first().map(|i| i.label.as_str()),
            Some("Banana")
        );
        // empty text clears immediately, without the worker
        st.text.clear();
        st.request_completions(&ctx, false);
        assert!(st.path_items.is_empty() && st.pending.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The answer of the worker can come between a key and what that does.
    #[test]
    fn the_chosen_row_stays_so_in_a_new_list() {
        let dir = PathBuf::from("/files");
        let mut env = Env::new(&dir);
        env.user.bookmarks = ["first", "second"]
            .map(|name| crate::config::Bookmark {
                path: dir.join(name),
                label: None,
            })
            .into();
        let rows = |names: &[&str]| -> Vec<_> {
            let row = |name: &&str| GoItem {
                section: Section::Paths,
                label: name.to_string(),
                detail: String::new(),
                path: dir.join(name),
                is_dir: true,
                hl: vec![],
                complete_to: None,
            };
            names.iter().map(row).collect()
        };
        for (old, selected, new, expected) in [
            (&[][..], 1, &["a", "b"][..], Some("second")),
            (&["a", "b"], 3, &[], Some("second")),
            (&["a", "b"], 1, &["b"], Some("b")),
            // (that one is gone)
            (&["a", "b"], 1, &["a", "c"], None),
            // the first one is the best one, whichever that is
            (&["a", "b"], 0, &["b", "a"], Some("b")),
            (&[], 0, &["a"], Some("a")),
        ] {
            // (the answer can also be there before the key, or before one that comes later in the same frame)
            for before in [false, true] {
                let mut state = GoToState::new(dir.clone());
                state.text = "/files/".into();
                state.computed_for = Some(state.text.clone());
                let (tx, _requests) = crossbeam_channel::unbounded();
                let (answers, rx) = crossbeam_channel::unbounded();
                state.completer = Some(Completer { tx, rx });
                state.path_items = rows(old);
                env.frame(vec![], |_, sh, _| recompute(&mut state, sh));
                state.selected = selected;
                state.pending = Some(Pending {
                    generation: 1,
                    since: Instant::now(),
                });
                let answer = CompletionResp {
                    generation: 1,
                    items: rows(new),
                };
                answers.send(answer).unwrap();
                let mut row = |shows: bool| {
                    env.frame(vec![], |ctx, sh, ws| {
                        assert!(!shows || show(ctx, &mut state, sh, ws));
                        highlighted(&mut state, sh).map(|row| row.path)
                    })
                };
                let expected = expected.map(|name| dir.join(name));
                assert_eq!(row(before), expected, "{old:?} {selected} {before}");
                // by the next frame, the new list was on the screen
                let first = dir.join(new.first().unwrap_or(&"first"));
                assert_eq!(row(true), Some(expected.unwrap_or(first)));
            }
        }
    }

    /// Enter wouldn't open such a row.
    #[test]
    fn a_row_for_an_older_text_is_not_said() {
        let dir = PathBuf::from("/files");
        let mut env = Env::new(&dir);
        env.ctx.enable_accesskit();
        let row = |name: &str| GoItem {
            section: Section::Paths,
            label: name.into(),
            detail: String::new(),
            path: dir.join(name),
            is_dir: true,
            hl: vec![],
            complete_to: None,
        };
        let mut state = GoToState::new(dir.clone());
        state.text = "/files/n".into();
        state.computed_for = Some(state.text.clone());
        let (tx, _requests) = crossbeam_channel::unbounded();
        let (answers, rx) = crossbeam_channel::unbounded();
        state.completer = Some(Completer { tx, rx });
        state.path_items = vec![row("old")];
        state.pending = Some(Pending {
            generation: 1,
            since: Instant::now(),
        });
        let mut said = |key: Option<egui::Key>| {
            let press = key.map(|key| egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            });
            env.frame(Vec::from_iter(press), |ctx, sh, ws| {
                if state.items.is_empty() {
                    recompute(&mut state, sh);
                }
                assert!(show(ctx, &mut state, sh, ws));
            });
            env.said.clone()
        };
        assert_eq!(said(None), None);
        assert_eq!(said(Some(egui::Key::Home)), None);
        let items = vec![row("new")];
        answers
            .send(CompletionResp {
                generation: 1,
                items,
            })
            .unwrap();
        assert_eq!(said(None).unwrap(), "new");
    }

    /// Tab takes the folder over that the keys are at, and the list is the one of that folder at once.
    #[test]
    fn tab_does_not_say_a_row_of_the_list_before() {
        let tmp = tempfile::tempdir().unwrap();
        for folder in ["one/first", "two/second"] {
            std::fs::create_dir_all(tmp.path().join(folder)).unwrap();
        }
        let mut env = Env::new(tmp.path());
        env.ctx.enable_accesskit();
        let mut state = GoToState::new(tmp.path().into());
        state.text = format!("{}/", tmp.path().display());
        let mut said = |key: Option<egui::Key>| {
            let press = key.map(|key| egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            });
            env.frame(Vec::from_iter(press), |ctx, sh, ws| {
                assert!(show(ctx, &mut state, sh, ws));
            });
            (env.said.clone(), state.text.clone())
        };
        let start = Instant::now();
        // (the row that is chosen first is the folder itself)
        while said(Some(egui::Key::End)).0.as_deref() != Some("two") {
            assert!(start.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(5));
        }
        let (row, text) = said(Some(egui::Key::Tab));
        assert!(text.ends_with("/two/"), "{text}");
        assert_eq!(row, Some(display_path(&tmp.path().join("two"))));
    }

    #[test]
    fn dir_cache_ttl() {
        let dir = std::env::temp_dir().join(format!("filespace-goto-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut c = DirCache::default();
        assert_eq!(c.list(&dir).unwrap().len(), 0);
        std::fs::write(dir.join("x"), "").unwrap();
        assert_eq!(c.list(&dir).unwrap().len(), 0, "cached within the TTL");
        c.map.get_mut(&dir).unwrap().0 -= DIR_CACHE_TTL;
        assert_eq!(c.list(&dir).unwrap().len(), 1, "refreshed after the TTL");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn validation_times_out() {
        assert_eq!(with_timeout(Duration::from_millis(300), || 7), Some(7));
        let t = Instant::now();
        let r = with_timeout(Duration::from_millis(50), || {
            std::thread::sleep(Duration::from_secs(2))
        });
        assert!(r.is_none());
        assert!(t.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn case_correction() {
        let dir = std::env::temp_dir().join(format!("filespace-goto-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("MixedCase/Inner")).unwrap();
        let typed = dir.join("mixedcase/inner");
        assert_eq!(correct_case(&typed), Some(dir.join("MixedCase/Inner")));
        assert_eq!(correct_case(&dir.join("nope")), None);
        let _ = std::fs::remove_dir_all(dir);
    }
}
