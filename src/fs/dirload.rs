//! Directory service (design doc 7.2 "Directory catalog", "Change monitor", "Metadata service").
//! Worker threads enumerate directories, stream flattened results, watch open folders with
//! inotify (`notify`), and compute recursive folder statistics. Results are generation-tagged;
//! the app drops results whose generation no longer matches the tab.

use crate::model::{DirStats, Entry, EntryKind, Listing, ScanState};
use crate::workspace::TabId;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use notify::Watcher;
use parking_lot::{Condvar, Mutex};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Listing / tree-children worker threads.
const LOAD_WORKERS: usize = 4;
/// Folder statistics worker threads.
const STATS_WORKERS: usize = 2;
/// Pending stats requests beyond this are dropped (oldest first); views re-request visible ones.
const STATS_QUEUE_MAX: usize = 4096;
/// Minimum interval between partial flatten publishes (grows with listing size).
const PARTIAL_INTERVAL: Duration = Duration::from_millis(50);
/// Publish the first partial flatten batch early once this many entries were found.
const PARTIAL_FIRST_BATCH: usize = 5000;
/// Change events for a directory are emitted after this much quiet time...
const DEBOUNCE_QUIET: Duration = Duration::from_millis(150);
/// ...or at the latest this long after the first event (continuous writes).
const DEBOUNCE_MAX: Duration = Duration::from_millis(1000);
const STATS_INTERVAL: Duration = Duration::from_millis(100);
/// A remote stats request without any reply for this long is asked again (if still visible):
/// the remote may have dropped it from its queue.
const REMOTE_STATS_RETRY: Duration = Duration::from_secs(5);
/// Cancelled marker stored in a tab's generation slot.
const CANCELLED: u64 = u64::MAX;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct LoadRequest {
    pub tab: TabId,
    pub generation: u64,
    #[serde(with = "crate::wire::path")]
    pub path: PathBuf,
    /// Recursively list all descendants (flatten / search mode). Entries get `rel_parent` set.
    pub flatten: bool,
    pub show_hidden: bool,
    /// Directory names skipped during flatten (e.g. ".git").
    pub ignore: Vec<String>,
    #[serde(with = "crate::wire::paths")]
    pub starred: Vec<PathBuf>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum DirEvent {
    /// A (possibly partial) listing for a tab. `listing.state` is Partial while a flatten scan continues.
    Listing {
        tab: TabId,
        generation: u64,
        #[serde(with = "crate::wire::path")]
        path: PathBuf,
        listing: Listing,
    },
    /// Children of a folder expanded in Tree view.
    /// `generation` echoes the tab generation passed to `load_children`.
    TreeChildren {
        tab: TabId,
        generation: u64,
        #[serde(with = "crate::wire::path")]
        dir: PathBuf,
        listing: Listing,
    },
    /// A watched directory changed on disk (coalesced, ~150 ms debounce). Reload tabs showing it.
    Changed(#[serde(with = "crate::wire::path")] PathBuf),
    /// Folder statistics updated (may be sent several times while counting; `done` at the end).
    Stats {
        #[serde(with = "crate::wire::path")]
        dir: PathBuf,
        stats: DirStats,
    },
}

/// Where root tabs get their listings: the root helper (`fs::root`). Requests of tabs
/// registered with [`DirService::set_remote`] go there; its replies come back through a
/// [`DirSink`] into the same event queue.
pub trait RemoteDirs: Send + Sync {
    fn load(&self, req: LoadRequest);
    fn load_children(&self, tab: TabId, generation: u64, dir: PathBuf);
    fn cancel(&self, tab: TabId);
    fn request_stats(&self, dir: &Path);
    fn invalidate_stats(&self, dir: &Path);
}

/// Remote listing source, the tabs it serves, the folders whose item stats it computes, and
/// the locations of flattened remote tabs (stats of all their descendants).
pub type RemoteRoute = (Arc<dyn RemoteDirs>, HashSet<TabId>, HashSet<PathBuf>, HashSet<PathBuf>);

struct Remote {
    dirs: Arc<dyn RemoteDirs>,
    tabs: HashSet<TabId>,
    /// Locations shown in remote tabs: folder statistics of their items come from the remote.
    roots: HashSet<PathBuf>,
    /// Locations of flattened remote tabs: all their descendants can be visible.
    deep: HashSet<PathBuf>,
    /// Statistics requested from the remote and not finished yet, with their last request or
    /// progress (expired ones are asked again).
    asked: Mutex<HashMap<PathBuf, Instant>>,
}

/// Injects events produced elsewhere (the root helper) into a [`DirService`]'s queue.
#[derive(Clone)]
pub struct DirSink {
    out: Out,
    stats: Arc<StatsShared>,
}

impl Remote {
    fn routes(&self, dir: &Path) -> bool {
        self.roots.contains(dir) || dir.parent().is_some_and(|p| self.roots.contains(p)) || self.deep.iter().any(|d| dir.starts_with(d))
    }
}

impl DirSink {
    pub fn send(&self, ev: DirEvent) {
        if let DirEvent::Stats { dir, stats } = &ev {
            let mut st = self.stats.st.lock();
            st.cache.insert(dir.clone(), *stats);
            st.privileged.insert(dir.clone());
        }
        self.out.send(ev);
    }
}

/// Event sink shared by all workers: queue + repaint request.
#[derive(Clone)]
struct Out {
    tx: Sender<DirEvent>,
    ctx: egui::Context,
}

impl Out {
    fn send(&self, ev: DirEvent) {
        if self.tx.send(ev).is_ok() {
            crate::ui::wake::request(&self.ctx);
        }
    }
}

enum Job {
    Load { req: LoadRequest, latest: Arc<AtomicU64> },
    Children { tab: TabId, generation: u64, dir: PathBuf },
}

#[derive(Default)]
struct StatsState {
    cache: HashMap<PathBuf, DirStats>,
    /// Stats asked from or sent by the remote (root helper). They serve local requests too;
    /// local results never serve remote ones.
    privileged: HashSet<PathBuf>,
    /// LIFO: most recent requests are computed first.
    stack: Vec<PathBuf>,
    queued: HashSet<PathBuf>,
    /// Running calculations and their cancel flags.
    inflight: HashMap<PathBuf, Arc<AtomicBool>>,
    shutdown: bool,
}

#[derive(Default)]
struct StatsShared {
    st: Mutex<StatsState>,
    cv: Condvar,
}

pub struct DirService {
    out: Out,
    rx: Receiver<DirEvent>,
    jobs: Option<Sender<Job>>,
    /// Latest requested generation per tab; workers abort when theirs is superseded.
    latest: Mutex<HashMap<TabId, Arc<AtomicU64>>>,
    watcher: Option<notify::RecommendedWatcher>,
    watched: Arc<Mutex<HashSet<PathBuf>>>,
    stats: Arc<StatsShared>,
    remote: Option<Remote>,
}

impl DirService {
    /// `ctx` is used to `request_repaint()` when results arrive.
    pub fn new(ctx: egui::Context) -> DirService {
        let (tx, rx) = unbounded();
        let out = Out { tx, ctx };

        let (jobs, job_rx) = unbounded::<Job>();
        for i in 0..LOAD_WORKERS {
            let job_rx = job_rx.clone();
            let out = out.clone();
            let _ = std::thread::Builder::new().name(format!("cockpit-dirload-{i}")).spawn(move || {
                for job in job_rx.iter() {
                    run_job(job, &out);
                }
            });
        }

        let stats = Arc::new(StatsShared::default());
        for i in 0..STATS_WORKERS {
            let shared = stats.clone();
            let out = out.clone();
            let _ = std::thread::Builder::new()
                .name(format!("cockpit-dirstats-{i}"))
                .spawn(move || stats_worker(&shared, &out));
        }

        let watched: Arc<Mutex<HashSet<PathBuf>>> = Arc::default();
        let (ntx, nrx) = unbounded::<notify::Result<notify::Event>>();
        let watcher = notify::recommended_watcher(move |res| {
            let _ = ntx.send(res);
        })
        .ok();
        if watcher.is_some() {
            let watched = watched.clone();
            let out = out.clone();
            let _ = std::thread::Builder::new()
                .name("cockpit-dirwatch".into())
                .spawn(move || debounce_loop(&nrx, &watched, &out));
        }

        DirService { out, rx, jobs: Some(jobs), latest: Mutex::new(HashMap::new()), watcher, watched, stats, remote: None }
    }

    /// Handle for injecting events from another source (see [`RemoteDirs`]).
    pub fn sink(&self) -> DirSink {
        DirSink { out: self.out.clone(), stats: self.stats.clone() }
    }

    /// Route the requests of `tabs` (and stats of items in `roots`) to `dirs`; `None` stops
    /// routing. Cheap to call every frame with unchanged sets.
    pub fn set_remote(&mut self, remote: Option<RemoteRoute>) {
        match (remote, self.remote.as_mut()) {
            (None, _) => {
                // root access ended: its results go, local workers measure again
                if self.remote.take().is_some() {
                    let mut st = self.stats.st.lock();
                    for p in std::mem::take(&mut st.privileged) {
                        st.cache.remove(&p);
                    }
                }
            }
            (Some((dirs, tabs, roots, deep)), Some(r)) if Arc::ptr_eq(&dirs, &r.dirs) => {
                // tabs leaving the route (closed) stop their remote scans: later cancels go local
                for gone in r.tabs.difference(&tabs) {
                    r.dirs.cancel(*gone);
                }
                r.tabs = tabs;
                r.roots = roots;
                r.deep = deep;
            }
            (Some((dirs, tabs, roots, deep)), _) => self.remote = Some(Remote { dirs, tabs, roots, deep, asked: Mutex::default() }),
        }
    }

    fn remote_for(&self, tab: TabId) -> Option<&Arc<dyn RemoteDirs>> {
        self.remote.as_ref().filter(|r| r.tabs.contains(&tab)).map(|r| &r.dirs)
    }

    /// Start enumerating. A newer request for the same tab cancels the older scan.
    pub fn load(&self, req: LoadRequest) {
        if let Some(r) = self.remote_for(req.tab) {
            return r.load(req);
        }
        let latest = {
            let mut map = self.latest.lock();
            let slot = map.entry(req.tab).or_insert_with(|| Arc::new(AtomicU64::new(0)));
            slot.store(req.generation, Ordering::SeqCst);
            slot.clone()
        };
        self.submit(Job::Load { req, latest });
    }

    /// Cancel any running scan for `tab` (e.g. when the tab closes). New pub item.
    pub fn cancel(&self, tab: TabId) {
        if let Some(r) = self.remote_for(tab) {
            r.cancel(tab);
        }
        if let Some(slot) = self.latest.lock().remove(&tab) {
            slot.store(CANCELLED, Ordering::SeqCst);
        }
    }

    /// Enumerate one folder for Tree view (non-recursive).
    /// All entries are listed (hidden ones too); the query layer filters them.
    /// `generation` is the tab's current generation; replies carry it so stale ones are dropped.
    pub fn load_children(&self, tab: TabId, generation: u64, dir: PathBuf, show_hidden: bool) {
        let _ = show_hidden;
        if let Some(r) = self.remote_for(tab) {
            return r.load_children(tab, generation, dir);
        }
        self.submit(Job::Children { tab, generation, dir });
    }

    fn submit(&self, job: Job) {
        if let Some(j) = &self.jobs {
            let _ = j.send(job);
        }
    }

    /// Make the set of watched directories equal to `dirs` (non-recursive watches).
    pub fn set_watched(&mut self, dirs: &HashSet<PathBuf>) {
        let Some(w) = self.watcher.as_mut() else { return };
        let mut cur = self.watched.lock();
        let removed: Vec<PathBuf> = cur.difference(dirs).cloned().collect();
        for p in removed {
            let _ = w.unwatch(&p);
            cur.remove(&p);
        }
        for p in dirs {
            if !cur.contains(p) && w.watch(p, notify::RecursiveMode::NonRecursive).is_ok() {
                cur.insert(p.clone());
            }
        }
    }

    /// Queue recursive size/count calculation for `dir` (deduplicated; cached until invalidated).
    /// Requests are served most-recent-first, so folders that just became visible win over
    /// older backlog. Cheap enough to call every frame for visible folders.
    pub fn request_stats(&self, dir: &Path) {
        let mut st = self.stats.st.lock();
        if let Some(r) = self.remote.as_ref().filter(|r| r.routes(dir)) {
            if st.privileged.contains(dir) && st.cache.get(dir).is_some_and(|s| s.done) {
                return;
            }
            // a local (unprivileged) result or calculation doesn't count for a root tab
            if st.privileged.insert(dir.to_path_buf()) {
                st.cache.remove(dir);
            }
            if let Some(f) = st.inflight.remove(dir) {
                f.store(true, Ordering::SeqCst);
            }
            if st.queued.remove(dir) {
                st.stack.retain(|p| p != dir);
            }
            drop(st);
            let mut asked = r.asked.lock();
            let now = Instant::now();
            if asked.get(dir).is_none_or(|t| now.duration_since(*t) >= REMOTE_STATS_RETRY) {
                asked.insert(dir.to_path_buf(), now);
                drop(asked);
                r.dirs.request_stats(dir);
            }
            return;
        }
        // (late helper replies may still arrive once root access ended: they don't block us)
        if st.cache.get(dir).is_some_and(|s| s.done) || st.inflight.contains_key(dir) || (self.remote.is_some() && st.privileged.contains(dir)) {
            return;
        }
        if st.queued.contains(dir) {
            // bump to the top of the LIFO stack
            if st.stack.last().map(|p| p.as_path()) != Some(dir)
                && let Some(pos) = st.stack.iter().rposition(|p| p == dir)
            {
                let p = st.stack.remove(pos);
                st.stack.push(p);
            }
            return;
        }
        st.stack.push(dir.to_path_buf());
        st.queued.insert(dir.to_path_buf());
        if st.stack.len() > STATS_QUEUE_MAX {
            let drop_n = st.stack.len() - STATS_QUEUE_MAX;
            let dropped: Vec<PathBuf> = st.stack.drain(..drop_n).collect();
            for p in dropped {
                st.queued.remove(&p);
            }
        }
        drop(st);
        self.stats.cv.notify_one();
    }

    /// Latest known stats for a directory.
    pub fn stats(&self, dir: &Path) -> Option<DirStats> {
        self.stats.st.lock().cache.get(dir).copied()
    }

    /// Drop cached stats for `dir` and its ancestors (after file operations / changes).
    /// Running calculations for them are cancelled.
    pub fn invalidate_stats(&self, dir: &Path) {
        let mut st = self.stats.st.lock();
        for p in dir.ancestors() {
            st.cache.remove(p);
            st.privileged.remove(p);
            if let Some(f) = st.inflight.remove(p) {
                f.store(true, Ordering::SeqCst);
            }
        }
        drop(st);
        if let Some(r) = &self.remote {
            r.asked.lock().retain(|p, _| !dir.starts_with(p));
            r.dirs.invalidate_stats(dir);
        }
    }

    /// Drain results produced since the last call. Called once per frame.
    pub fn poll(&mut self) -> Vec<DirEvent> {
        let evs: Vec<DirEvent> = self.rx.try_iter().collect();
        if let Some(r) = &self.remote {
            let mut asked = r.asked.lock();
            let now = Instant::now();
            for ev in &evs {
                if let DirEvent::Stats { dir, stats } = ev {
                    if stats.done {
                        asked.remove(dir);
                    } else if let Some(t) = asked.get_mut(dir) {
                        *t = now;
                    }
                }
            }
            // unanswered ones (dropped by the remote, or no longer shown) don't stay pending
            asked.retain(|_, t| now.duration_since(*t) < REMOTE_STATS_RETRY);
        }
        evs
    }
}

impl Drop for DirService {
    fn drop(&mut self) {
        for slot in self.latest.lock().values() {
            slot.store(CANCELLED, Ordering::SeqCst);
        }
        self.jobs = None;
        {
            let mut st = self.stats.st.lock();
            st.shutdown = true;
            for f in st.inflight.values() {
                f.store(true, Ordering::SeqCst);
            }
        }
        self.stats.cv.notify_all();
        let _ = &self.out;
    }
}

// ------------------------------------------------------------------------------ enumeration

fn run_job(job: Job, out: &Out) {
    match job {
        Job::Load { req, latest } => {
            let generation = req.generation;
            let cancelled = || latest.load(Ordering::Relaxed) != generation;
            if cancelled() {
                return;
            }
            let dir = if crate::fs::starred::is_virtual(&req.path) { None } else { Entry::from_path(&req.path).ok() };
            let send = |listing: Listing| {
                if !cancelled() {
                    let listing = Listing { dir: dir.clone(), ..listing };
                    out.send(DirEvent::Listing { tab: req.tab, generation, path: req.path.clone(), listing });
                }
            };
            if crate::fs::starred::is_starred(&req.path) {
                let mut entries = Vec::new(); let mut errors = 0;
                for path in &req.starred {
                    if cancelled() { return; }
                    match Entry::from_path(path) {
                        Ok(mut e) => { e.rel_parent = path.parent().map(|p| p.display().to_string()); entries.push(e); }
                        Err(_) => errors += 1,
                    }
                }
                send(Listing { entries: Arc::new(entries), state: ScanState::Done, error_count: errors , dir: None });
            } else if crate::fs::recent::is_recent(&req.path) {
                if let Some(home) = dirs::home_dir() {
                    crate::fs::recent::scan(&home, req.show_hidden, &req.ignore, &cancelled, &send);
                } else {
                    send(Listing { entries: Arc::default(), state: ScanState::Error("Home folder unavailable".into()), error_count: 0 , dir: None });
                }
            } else if req.flatten {
                flatten_scan(&req, &cancelled, &send);
            } else if let Some(listing) = list_dir(&req.path, &cancelled) {
                send(listing);
            }
        }
        Job::Children { tab, generation, dir } => {
            if let Some(listing) = list_dir(&dir, &|| false) {
                out.send(DirEvent::TreeChildren { tab, generation, dir, listing });
            }
        }
    }
}

fn friendly_error(e: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    match e.kind() {
        NotFound => "Folder not found".into(),
        PermissionDenied => "Permission denied".into(),
        NotADirectory => "Not a folder".into(),
        _ => e.to_string(),
    }
}

/// Non-recursive listing of `dir` (all entries, hidden included). `None` when cancelled.
fn list_dir(dir: &Path, cancelled: &dyn Fn() -> bool) -> Option<Listing> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) => {
            return Some(Listing { entries: Arc::default(), state: ScanState::Error(friendly_error(&e)), error_count: 0 , dir: None });
        }
    };
    let mut entries = Vec::new();
    let mut errors = 0;
    for (i, de) in rd.enumerate() {
        if i % 256 == 0 && cancelled() {
            return None;
        }
        match de.ok().and_then(|de| entry_from_dirent(&de, None)) {
            Some(e) => entries.push(e),
            None => errors += 1,
        }
    }
    Some(Listing { entries: Arc::new(entries), state: ScanState::Done, error_count: errors , dir: None })
}

/// Breadth-first recursive listing with periodic `Partial` publishes. Directory symlinks are
/// listed but never followed (no cycles); hidden entries are skipped unless `show_hidden`;
/// folders named in `ignore` are listed but not descended into.
fn flatten_scan(req: &LoadRequest, cancelled: &dyn Fn() -> bool, send: &dyn Fn(Listing)) {
    let root_rd = match std::fs::read_dir(&req.path) {
        Ok(rd) => rd,
        Err(e) => {
            send(Listing { entries: Arc::default(), state: ScanState::Error(friendly_error(&e)), error_count: 0 , dir: None });
            return;
        }
    };
    let mut entries: Vec<Entry> = Vec::new();
    let mut errors = 0usize;
    let mut queue: VecDeque<(PathBuf, String)> = VecDeque::new();
    let mut first = Some(root_rd);
    queue.push_back((req.path.clone(), String::new()));

    let mut last_pub = Instant::now();
    let mut interval = PARTIAL_INTERVAL;
    let mut published = 0usize;
    let mut maybe_publish = |entries: &Vec<Entry>, errors: usize| {
        let n = entries.len();
        if n == published {
            return;
        }
        let due = last_pub.elapsed() >= interval || (published == 0 && n >= PARTIAL_FIRST_BATCH);
        if !due {
            return;
        }
        let t0 = Instant::now();
        let snapshot = Arc::new(entries.clone());
        // keep snapshot copying well below the scan time for huge listings
        interval = PARTIAL_INTERVAL.max(t0.elapsed() * 8);
        send(Listing { entries: snapshot, state: ScanState::Partial, error_count: errors , dir: None });
        published = n;
        last_pub = Instant::now();
    };

    while let Some((dir, rel)) = queue.pop_front() {
        if cancelled() {
            return;
        }
        let rd = match first.take() {
            Some(rd) => rd,
            None => match std::fs::read_dir(&dir) {
                Ok(rd) => rd,
                Err(_) => {
                    errors += 1;
                    continue;
                }
            },
        };
        for (i, de) in rd.enumerate() {
            if i % 64 == 63 {
                if cancelled() {
                    return;
                }
                maybe_publish(&entries, errors);
            }
            let Ok(de) = de else {
                errors += 1;
                continue;
            };
            let name_os = de.file_name();
            let name = name_os.to_string_lossy();
            if !req.show_hidden && name.starts_with('.') {
                continue;
            }
            let Some(e) = entry_from_dirent(&de, Some(&rel)) else {
                errors += 1;
                continue;
            };
            if e.kind == EntryKind::Dir && !e.is_symlink && !req.ignore.iter().any(|ig| *ig == *name) {
                let child_rel = if rel.is_empty() { name.into_owned() } else { format!("{rel}/{name}") };
                queue.push_back((e.path.clone(), child_rel));
            }
            entries.push(e);
        }
        maybe_publish(&entries, errors);
    }
    if !cancelled() {
        send(Listing { entries: Arc::new(entries), state: ScanState::Done, error_count: errors , dir: None });
    }
}

fn kind_of(m: &Metadata) -> EntryKind {
    let ft = m.file_type();
    if ft.is_dir() {
        EntryKind::Dir
    } else if ft.is_file() {
        EntryKind::File
    } else {
        EntryKind::Special
    }
}

/// Build an `Entry` from a directory entry: `lstat` relative to the open directory, plus
/// `stat`/`readlink` for symlinks (kind follows the link). Mirrors `Entry::from_path`.
fn entry_from_dirent(de: &std::fs::DirEntry, rel_parent: Option<&str>) -> Option<Entry> {
    let lmeta = de.metadata().ok()?;
    let path = de.path();
    let name = de.file_name().to_string_lossy().into_owned();
    let is_symlink = lmeta.file_type().is_symlink();
    let target = if is_symlink { std::fs::metadata(&path).ok() } else { None };
    let (meta, kind) = match (&target, is_symlink) {
        (Some(m), _) => (m, kind_of(m)),
        (None, true) => (&lmeta, EntryKind::BrokenLink),
        (None, false) => (&lmeta, kind_of(&lmeta)),
    };
    Some(Entry {
        hidden: name.starts_with('.'),
        kind,
        size: if kind == EntryKind::Dir { None } else { Some(meta.len()) },
        modified: meta.modified().ok(),
        created: meta.created().ok(),
        accessed: meta.accessed().ok(),
        mode: meta.mode() & 0o7777,
        uid: meta.uid(),
        gid: meta.gid(),
        dev_ino: (meta.dev(), meta.ino()),
        is_symlink,
        link_target: if is_symlink { std::fs::read_link(&path).ok() } else { None },
        rel_parent: rel_parent.map(str::to_string),
        name,
        path,
    })
}

// ------------------------------------------------------------------------------ watching

fn relevant(ev: &notify::Event) -> bool {
    use notify::EventKind;
    use notify::event::{AccessKind, AccessMode};
    match ev.kind {
        // opens/reads (including our own scans) must not trigger reloads; finished writes do
        EventKind::Access(AccessKind::Close(AccessMode::Write)) => true,
        EventKind::Access(_) => false,
        _ => true,
    }
}

/// Directories affected by an event: watched paths themselves and watched parents.
fn affected_dirs(ev: &notify::Event, watched: &HashSet<PathBuf>, out: &mut Vec<PathBuf>) {
    if ev.need_rescan() {
        out.extend(watched.iter().cloned());
        return;
    }
    for p in &ev.paths {
        if watched.contains(p) {
            out.push(p.clone());
        }
        if let Some(parent) = p.parent()
            && watched.contains(parent)
        {
            out.push(parent.to_path_buf());
        }
    }
}

fn debounce_loop(rx: &Receiver<notify::Result<notify::Event>>, watched: &Mutex<HashSet<PathBuf>>, out: &Out) {
    // dir -> (first event, last event)
    let mut pending: HashMap<PathBuf, (Instant, Instant)> = HashMap::new();
    let mut dirs = Vec::new();
    loop {
        let timeout = pending
            .values()
            .map(|&(first, last)| (last + DEBOUNCE_QUIET).min(first + DEBOUNCE_MAX))
            .min()
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
            .unwrap_or(Duration::from_secs(3600));
        match rx.recv_timeout(timeout) {
            Ok(Ok(ev)) => {
                if relevant(&ev) {
                    dirs.clear();
                    affected_dirs(&ev, &watched.lock(), &mut dirs);
                    let now = Instant::now();
                    for d in dirs.drain(..) {
                        pending.entry(d).and_modify(|e| e.1 = now).or_insert((now, now));
                    }
                }
            }
            Ok(Err(_)) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let now = Instant::now();
        let due: Vec<PathBuf> = pending
            .iter()
            .filter(|(_, (first, last))| now >= *last + DEBOUNCE_QUIET || now >= *first + DEBOUNCE_MAX)
            .map(|(d, _)| d.clone())
            .collect();
        for d in due {
            pending.remove(&d);
            out.send(DirEvent::Changed(d));
        }
    }
}

// ------------------------------------------------------------------------------ folder stats

fn stats_worker(shared: &StatsShared, out: &Out) {
    loop {
        let (dir, flag) = {
            let mut st = shared.st.lock();
            loop {
                if st.shutdown {
                    return;
                }
                if let Some(d) = st.stack.pop() {
                    st.queued.remove(&d);
                    if st.cache.get(&d).is_some_and(|s| s.done) || st.inflight.contains_key(&d) {
                        continue;
                    }
                    let flag = Arc::new(AtomicBool::new(false));
                    st.inflight.insert(d.clone(), flag.clone());
                    break (d, flag);
                }
                shared.cv.wait(&mut st);
            }
        };
        compute_stats(&dir, &flag, &mut |s: DirStats| publish_stats(shared, out, &dir, &flag, s));
    }
}

/// Store + announce stats unless the calculation was cancelled (checked under the lock so an
/// invalidation can never be overwritten by a stale result).
fn publish_stats(shared: &StatsShared, out: &Out, dir: &Path, flag: &AtomicBool, s: DirStats) {
    {
        let mut st = shared.st.lock();
        if flag.load(Ordering::SeqCst) {
            return;
        }
        st.cache.insert(dir.to_path_buf(), s);
        if s.done {
            st.inflight.remove(dir);
        }
    }
    out.send(DirEvent::Stats { dir: dir.to_path_buf(), stats: s });
}

/// Recursive bytes/files/dirs of `dir` without following symlinks or leaving its device.
/// Calls `publish` every ~100 ms and once at the end with `done: true` (unless cancelled).
fn compute_stats(dir: &Path, cancel: &AtomicBool, publish: &mut dyn FnMut(DirStats)) {
    let mut s = DirStats::default();
    let dev = match std::fs::symlink_metadata(dir) {
        Ok(m) => m.dev(),
        Err(_) => {
            s.errors = 1;
            s.done = true;
            publish(s);
            return;
        }
    };
    let mut stack = vec![dir.to_path_buf()];
    let mut last = Instant::now();
    while let Some(d) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let Ok(rd) = std::fs::read_dir(&d) else {
            s.errors += 1;
            continue;
        };
        for (i, de) in rd.enumerate() {
            if i % 256 == 255 && cancel.load(Ordering::Relaxed) {
                return;
            }
            let Some(m) = de.ok().and_then(|de| de.metadata().ok().map(|m| (de, m))) else {
                s.errors += 1;
                continue;
            };
            let (de, m) = m;
            if m.file_type().is_dir() {
                s.dirs += 1;
                if m.dev() == dev {
                    stack.push(de.path());
                }
            } else {
                s.files += 1;
                s.bytes += m.len();
            }
        }
        if last.elapsed() >= STATS_INTERVAL {
            publish(s);
            last = Instant::now();
        }
    }
    if !cancel.load(Ordering::Relaxed) {
        s.done = true;
        publish(s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let p = std::env::temp_dir().join(format!("cockpit-dirload-{tag}-{}-{}", std::process::id(), crate::workspace::next_id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn wait_for(svc: &mut DirService, timeout: Duration, mut f: impl FnMut(&DirEvent) -> bool) -> Vec<DirEvent> {
        let deadline = Instant::now() + timeout;
        let mut all = Vec::new();
        while Instant::now() < deadline {
            let evs = svc.poll();
            let hit = evs.iter().any(&mut f);
            all.extend(evs);
            if hit {
                return all;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out; got {all:?}");
    }

    fn tree(root: &Path) {
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::create_dir_all(root.join(".hidden")).unwrap();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::write(root.join("top.txt"), b"12345").unwrap();
        fs::write(root.join("a/one.rs"), b"1").unwrap();
        fs::write(root.join("a/b/deep.rs"), b"22").unwrap();
        fs::write(root.join(".hidden/secret"), b"x").unwrap();
        fs::write(root.join("node_modules/pkg/index.js"), b"x").unwrap();
        std::os::unix::fs::symlink(root, root.join("a/loop")).unwrap();
        std::os::unix::fs::symlink(root.join("missing"), root.join("dangling")).unwrap();
    }

    fn req(tab: TabId, generation: u64, path: &Path, flatten: bool) -> LoadRequest {
        LoadRequest { tab, generation, path: path.to_path_buf(), flatten, show_hidden: false, ignore: vec!["node_modules".into()], starred: vec![] }
    }

    #[test]
    fn plain_listing() {
        let t = TempDir::new("plain");
        tree(&t.0);
        let mut svc = DirService::new(egui::Context::default());
        svc.load(req(TabId(1), 1, &t.0, false));
        let evs = wait_for(&mut svc, Duration::from_secs(5), |e| matches!(e, DirEvent::Listing { .. }));
        let DirEvent::Listing { listing, generation, .. } = evs.into_iter().find(|e| matches!(e, DirEvent::Listing { .. })).unwrap()
        else {
            unreachable!()
        };
        assert_eq!(generation, 1);
        assert_eq!(listing.state, ScanState::Done);
        // the folder itself comes along (Properties of a root tab's background)
        assert!(listing.dir.as_ref().is_some_and(|d| d.path == t.0 && d.is_dir()));
        let mut names: Vec<_> = listing.entries.iter().map(|e| e.name.clone()).collect();
        names.sort();
        assert_eq!(names, vec![".hidden", "a", "dangling", "node_modules", "top.txt"]);
        let dangling = listing.entries.iter().find(|e| e.name == "dangling").unwrap();
        assert_eq!(dangling.kind, EntryKind::BrokenLink);
        assert!(dangling.is_symlink);
        let top = listing.entries.iter().find(|e| e.name == "top.txt").unwrap();
        assert_eq!(top.size, Some(5));
        assert!(top.rel_parent.is_none());
    }

    #[test]
    fn error_listing() {
        let t = TempDir::new("err");
        let mut svc = DirService::new(egui::Context::default());
        svc.load(req(TabId(1), 1, &t.0.join("nope"), false));
        let evs = wait_for(&mut svc, Duration::from_secs(5), |e| matches!(e, DirEvent::Listing { .. }));
        assert!(evs.iter().any(|e| matches!(e, DirEvent::Listing { listing, .. } if matches!(listing.state, ScanState::Error(_)))));
    }

    #[test]
    fn flatten_listing() {
        let t = TempDir::new("flat");
        tree(&t.0);
        let mut svc = DirService::new(egui::Context::default());
        svc.load(req(TabId(2), 7, &t.0, true));
        let evs = wait_for(&mut svc, Duration::from_secs(5), |e| {
            matches!(e, DirEvent::Listing { listing, .. } if listing.state == ScanState::Done)
        });
        let listing = evs
            .into_iter()
            .find_map(|e| match e {
                DirEvent::Listing { listing, .. } if listing.state == ScanState::Done => Some(listing),
                _ => None,
            })
            .unwrap();
        let mut got: Vec<(String, String)> =
            listing.entries.iter().map(|e| (e.rel_parent.clone().unwrap(), e.name.clone())).collect();
        got.sort();
        let want: Vec<(String, String)> = [
            ("", "a"),
            ("", "dangling"),
            ("", "node_modules"),
            ("", "top.txt"),
            ("a", "b"),
            ("a", "loop"),
            ("a", "one.rs"),
            ("a/b", "deep.rs"),
        ]
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
        assert_eq!(got, want);
        let lp = listing.entries.iter().find(|e| e.name == "loop").unwrap();
        assert_eq!(lp.kind, EntryKind::Dir);
        assert!(lp.is_symlink);
    }

    #[test]
    fn newer_request_cancels_older() {
        let t = TempDir::new("cancel");
        tree(&t.0);
        let mut svc = DirService::new(egui::Context::default());
        svc.load(req(TabId(3), 1, &t.0, true));
        svc.load(req(TabId(3), 2, &t.0.join("a"), false));
        let evs = wait_for(&mut svc, Duration::from_secs(5), |e| matches!(e, DirEvent::Listing { generation: 2, .. }));
        std::thread::sleep(Duration::from_millis(100));
        let late = svc.poll();
        // generation 1 may only have been published before generation 2 was requested;
        // after that, nothing from it should arrive
        assert!(!late.iter().any(|e| matches!(e, DirEvent::Listing { generation: 1, .. })));
        let _ = evs;
    }

    #[test]
    fn tree_children() {
        let t = TempDir::new("tree");
        tree(&t.0);
        let mut svc = DirService::new(egui::Context::default());
        svc.load_children(TabId(4), 1, t.0.join("a"), false);
        let evs = wait_for(&mut svc, Duration::from_secs(5), |e| matches!(e, DirEvent::TreeChildren { .. }));
        let DirEvent::TreeChildren { dir, listing, .. } = &evs[0] else { panic!() };
        assert_eq!(dir, &t.0.join("a"));
        assert_eq!(listing.entries.len(), 3);
    }

    /// Records what is routed to it.
    #[derive(Default)]
    struct FakeRemote {
        stats: Mutex<Vec<PathBuf>>,
        cancels: Mutex<Vec<TabId>>,
    }
    impl RemoteDirs for FakeRemote {
        fn load(&self, _: LoadRequest) {}
        fn load_children(&self, _: TabId, _: u64, _: PathBuf) {}
        fn cancel(&self, tab: TabId) {
            self.cancels.lock().push(tab);
        }
        fn request_stats(&self, dir: &Path) {
            self.stats.lock().push(dir.to_path_buf());
        }
        fn invalidate_stats(&self, _: &Path) {}
    }

    #[test]
    fn root_stats_ignore_local_results_and_cover_flattened_descendants() {
        let t = TempDir::new("rootstats");
        tree(&t.0);
        let mut svc = DirService::new(egui::Context::default());
        // a normal tab already measured the folder (as the user)
        svc.request_stats(&t.0.join("a"));
        wait_for(&mut svc, Duration::from_secs(5), |e| matches!(e, DirEvent::Stats { stats, .. } if stats.done));
        let fake = Arc::new(FakeRemote::default());
        let route = |deep: &[&Path]| {
            let tabs: HashSet<TabId> = [TabId(9)].into_iter().collect();
            Some((fake.clone() as Arc<dyn RemoteDirs>, tabs, [t.0.clone()].into_iter().collect(), deep.iter().map(|p| p.to_path_buf()).collect()))
        };
        svc.set_remote(route(&[]));
        svc.request_stats(&t.0.join("a"));
        assert_eq!(svc.stats(&t.0.join("a")), None, "the user's result is not shown as final");
        svc.request_stats(&t.0.join("a")); // dedup while asked
        svc.request_stats(&t.0.join("a/b")); // not shown by an unflattened root tab: local
        assert_eq!(*fake.stats.lock(), vec![t.0.join("a")]);
        // the helper's answer is kept and not asked for again
        let done = DirStats { bytes: 1, files: 1, dirs: 0, done: true, errors: 0 };
        svc.sink().send(DirEvent::Stats { dir: t.0.join("a"), stats: done });
        let _ = svc.poll();
        svc.request_stats(&t.0.join("a"));
        assert_eq!(fake.stats.lock().len(), 1);
        assert_eq!(svc.stats(&t.0.join("a")), Some(done));
        // flattened: every descendant is measured by the helper
        svc.set_remote(route(&[&t.0]));
        svc.request_stats(&t.0.join("a/b"));
        assert_eq!(fake.stats.lock().last(), Some(&t.0.join("a/b")));
        // a tab leaving the route has its remote scan cancelled
        svc.set_remote(Some((fake.clone() as Arc<dyn RemoteDirs>, HashSet::new(), HashSet::new(), HashSet::new())));
        assert_eq!(*fake.cancels.lock(), vec![TabId(9)]);
        // root access ended: the helper's results are dropped and measured locally again
        svc.set_remote(None);
        assert_eq!(svc.stats(&t.0.join("a")), None);
        svc.request_stats(&t.0.join("a"));
        wait_for(&mut svc, Duration::from_secs(5), |e| matches!(e, DirEvent::Stats { stats, .. } if stats.done));
        assert_ne!(svc.stats(&t.0.join("a")), Some(done));
    }

    #[test]
    fn unanswered_root_stats_are_asked_again() {
        let t = TempDir::new("rootretry");
        tree(&t.0);
        let mut svc = DirService::new(egui::Context::default());
        let fake = Arc::new(FakeRemote::default());
        let tabs: HashSet<TabId> = [TabId(9)].into_iter().collect();
        svc.set_remote(Some((fake.clone() as Arc<dyn RemoteDirs>, tabs, [t.0.clone()].into_iter().collect(), HashSet::new())));
        let a = t.0.join("a");
        let age = |svc: &DirService| {
            let old = Instant::now().checked_sub(REMOTE_STATS_RETRY).unwrap();
            svc.remote.as_ref().unwrap().asked.lock().values_mut().for_each(|t| *t = old);
        };
        svc.request_stats(&a);
        svc.request_stats(&a);
        assert_eq!(fake.stats.lock().len(), 1);
        // progress keeps it pending; silence (dropped by the helper) lets it be asked again
        age(&svc);
        svc.sink().send(DirEvent::Stats { dir: a.clone(), stats: DirStats::default() });
        let _ = svc.poll();
        svc.request_stats(&a);
        assert_eq!(fake.stats.lock().len(), 1);
        age(&svc);
        let _ = svc.poll();
        assert!(svc.remote.as_ref().unwrap().asked.lock().is_empty());
        svc.request_stats(&a);
        assert_eq!(fake.stats.lock().len(), 2);
    }

    #[test]
    fn folder_stats_and_invalidation() {
        let t = TempDir::new("stats");
        tree(&t.0);
        let mut svc = DirService::new(egui::Context::default());
        svc.request_stats(&t.0);
        svc.request_stats(&t.0); // dedup
        wait_for(&mut svc, Duration::from_secs(5), |e| matches!(e, DirEvent::Stats { stats, .. } if stats.done));
        let s = svc.stats(&t.0).unwrap();
        // files: top.txt(5) one.rs(1) deep.rs(2) secret(1) index.js(1) + 2 symlinks
        assert_eq!(s.files, 7);
        assert_eq!(s.dirs, 5);
        assert!(s.bytes >= 10);
        assert!(s.done);
        svc.invalidate_stats(&t.0.join("a/b"));
        assert!(svc.stats(&t.0).is_none());
        // cached result is reused after recompute
        svc.request_stats(&t.0);
        wait_for(&mut svc, Duration::from_secs(5), |e| matches!(e, DirEvent::Stats { stats, .. } if stats.done));
        assert_eq!(svc.stats(&t.0).unwrap().files, 7);
    }

    #[test]
    fn watch_reports_changes() {
        let t = TempDir::new("watch");
        let mut svc = DirService::new(egui::Context::default());
        if svc.watcher.is_none() {
            return;
        }
        let set: HashSet<PathBuf> = [t.0.clone()].into_iter().collect();
        svc.set_watched(&set);
        // listing the directory (open/read) must not count as a change
        let _ = fs::read_dir(&t.0).unwrap().count();
        std::thread::sleep(Duration::from_millis(300));
        assert!(svc.poll().iter().all(|e| !matches!(e, DirEvent::Changed(_))));
        fs::write(t.0.join("new.txt"), b"x").unwrap();
        fs::write(t.0.join("new2.txt"), b"x").unwrap();
        let evs = wait_for(&mut svc, Duration::from_secs(5), |e| matches!(e, DirEvent::Changed(_)));
        assert!(evs.iter().any(|e| matches!(e, DirEvent::Changed(d) if *d == t.0)));
        std::thread::sleep(Duration::from_millis(300));
        let more = svc.poll();
        // coalesced: at most one more trailing event
        assert!(more.iter().filter(|e| matches!(e, DirEvent::Changed(_))).count() <= 1);
        svc.set_watched(&HashSet::new());
        assert!(svc.watched.lock().is_empty());
    }

    #[test]
    fn large_flatten_streams_partials() {
        let t = TempDir::new("big");
        for d in 0..20 {
            let dir = t.0.join(format!("d{d}"));
            fs::create_dir(&dir).unwrap();
            for f in 0..400 {
                fs::write(dir.join(format!("f{f}")), b"").unwrap();
            }
        }
        let mut svc = DirService::new(egui::Context::default());
        svc.load(req(TabId(5), 1, &t.0, true));
        let evs = wait_for(&mut svc, Duration::from_secs(20), |e| {
            matches!(e, DirEvent::Listing { listing, .. } if listing.state == ScanState::Done)
        });
        let done = evs
            .iter()
            .find_map(|e| match e {
                DirEvent::Listing { listing, .. } if listing.state == ScanState::Done => Some(listing),
                _ => None,
            })
            .unwrap();
        assert_eq!(done.entries.len(), 20 * 401);
        // partial listings are monotonically growing snapshots
        let mut prev = 0;
        for e in &evs {
            if let DirEvent::Listing { listing, .. } = e {
                assert!(listing.entries.len() >= prev);
                prev = listing.entries.len();
            }
        }
    }
}
