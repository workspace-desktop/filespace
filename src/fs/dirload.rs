//! Directory service (design doc 7.2 "Directory catalog", "Change monitor", "Metadata service").
//! Worker threads enumerate directories, stream flattened results, watch open folders with
//! inotify (`notify`), and compute recursive folder statistics. Results are generation-tagged;
//! the app drops results whose generation no longer matches the tab.

use crate::fs::mounts::FORGIVEN;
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
/// More are started while all of them are busy, up to this many: a folder on a drive that
/// doesn't answer blocks its thread, and must not keep other folders waiting.
const LOAD_WORKERS_MAX: usize = 32;
/// The additional ones end after this long without work.
const LOAD_WORKER_IDLE: Duration = Duration::from_secs(10);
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
/// A flatten scan stops after this many entries (shown as a warning in the footer).
const FLATTEN_MAX_ENTRIES: usize = 250_000;
/// Cancelled marker stored in a tab's generation slot.
const CANCELLED: u64 = u64::MAX;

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
    pub starred: Vec<PathBuf>,
}

#[derive(Clone, Debug)]
pub enum DirEvent {
    /// A (possibly partial) listing for a tab. `listing.state` is Partial while a flatten scan continues.
    Listing {
        tab: TabId,
        generation: u64,
        path: PathBuf,
        listing: Listing,
    },
    /// Children of a folder expanded in Tree view.
    /// `generation` echoes the tab generation passed to `load_children`.
    TreeChildren {
        tab: TabId,
        generation: u64,
        dir: PathBuf,
        listing: Listing,
    },
    /// A watched directory changed on disk (coalesced, ~150 ms debounce). Reload tabs showing it.
    Changed(PathBuf),
    /// Folder statistics updated (may be sent several times while counting; `done` at the end).
    Stats { dir: PathBuf, stats: DirStats },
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
    Load {
        run: u64,
        req: LoadRequest,
        latest: Arc<AtomicU64>,
    },
    Children {
        run: u64,
        tab: TabId,
        generation: u64,
        dir: PathBuf,
        latest: Arc<AtomicU64>,
    },
}

/// Loads queued or running per (tab, folder). A repeated load of the same folder waits for the
/// one in flight instead of taking another worker, so a hung mount ties up few of them.
type InFlight<T> = Mutex<HashMap<(TabId, PathBuf), Running<T>>>;

struct Running<T> {
    /// Tells it from one that hung, whose place it took, and that may still end.
    run: u64,
    since: Instant,
    /// The newest request that arrived meanwhile.
    next: Option<T>,
}

#[derive(Default)]
struct LoadPool {
    workers: usize,
    /// Jobs waiting or running.
    jobs: usize,
}

/// State shared by the load workers.
#[derive(Default)]
struct LoadShared {
    inflight: InFlight<(LoadRequest, Arc<AtomicU64>)>,
    /// (With the generation of the request.)
    children_inflight: InFlight<(u64, Arc<AtomicU64>)>,
    last_run: AtomicU64,
    pool: Mutex<LoadPool>,
    /// Tree/Columns folders still expanded; children jobs for anything else are skipped.
    children_wanted: Mutex<HashSet<(TabId, PathBuf)>>,
}

impl LoadShared {
    /// Let `next` run right after the load of this folder in flight. Gives it back, with a number,
    /// if it has to be started now: there is none, or it hangs. (It is superseded, and would have
    /// stopped. Its drive may have been connected anew, which it never notices.)
    fn park<T>(
        &self,
        inflight: &InFlight<T>,
        folder: (TabId, PathBuf),
        next: T,
    ) -> Option<(u64, T)> {
        // a drive that stays gone must not take the workers of all others
        let few_left = self.pool.lock().jobs >= LOAD_WORKERS_MAX / 2;
        let mut inflight = inflight.lock();
        if let Some(running) = inflight.get_mut(&folder)
            && (few_left || running.since.elapsed() < FORGIVEN)
        {
            running.next = Some(next);
            return None;
        }
        let run = self.last_run.fetch_add(1, Ordering::Relaxed);
        let running = Running {
            run,
            since: Instant::now(),
            next: None,
        };
        inflight.insert(folder, running);
        Some((run, next))
    }

    /// The load `run` of this folder is over: the one to run now, if any.
    fn unpark<T>(&self, inflight: &InFlight<T>, folder: &(TabId, PathBuf), run: u64) -> Option<T> {
        let mut inflight = inflight.lock();
        let running = inflight.get_mut(folder).filter(|r| r.run == run)?;
        running.since = Instant::now();
        let next = running.next.take();
        if next.is_none() {
            inflight.remove(folder);
        }
        next
    }
}

#[derive(Default)]
struct StatsState {
    cache: HashMap<PathBuf, DirStats>,
    /// LIFO: most recent requests are computed first.
    stack: Vec<PathBuf>,
    queued: HashSet<PathBuf>,
    /// Running calculations and their cancel flags.
    inflight: HashMap<PathBuf, Arc<AtomicBool>>,
    /// Counts how often `cache` has changed.
    version: u64,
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
    job_rx: Receiver<Job>,
    /// Latest requested generation per tab; workers abort when theirs is superseded.
    latest: Mutex<HashMap<TabId, Arc<AtomicU64>>>,
    loads: Arc<LoadShared>,
    /// Desired watch set for the watch thread (`watch()` can block on a hung mount, so it
    /// never runs on the UI thread). `None` when inotify is unavailable.
    watch_tx: Option<Sender<HashSet<PathBuf>>>,
    /// Directories actually being watched (maintained by the watch thread).
    watched: Arc<Mutex<HashSet<PathBuf>>>,
    stats: Arc<StatsShared>,
}

impl DirService {
    /// `ctx` is used to `request_repaint()` when results arrive.
    pub fn new(ctx: egui::Context) -> DirService {
        let (tx, rx) = unbounded();
        let out = Out { tx, ctx };

        let (jobs, job_rx) = unbounded::<Job>();
        let loads = Arc::new(LoadShared::default());
        loads.pool.lock().workers = LOAD_WORKERS;
        for _ in 0..LOAD_WORKERS {
            start_load_worker(&job_rx, &out, &loads, None);
        }

        let stats = Arc::new(StatsShared::default());
        for i in 0..STATS_WORKERS {
            let shared = stats.clone();
            let out = out.clone();
            let _ = std::thread::Builder::new()
                .name(format!("filespace-dirstats-{i}"))
                .spawn(move || stats_worker(&shared, &out));
        }

        let watched: Arc<Mutex<HashSet<PathBuf>>> = Arc::default();
        let (ntx, nrx) = unbounded::<notify::Result<notify::Event>>();
        let watcher = notify::recommended_watcher(move |res| {
            let _ = ntx.send(res);
        })
        .ok();
        let mut watch_tx = None;
        if let Some(watcher) = watcher {
            let (wtx, wrx) = unbounded::<HashSet<PathBuf>>();
            let w = watched.clone();
            let spawned = std::thread::Builder::new()
                .name("filespace-dirwatch-set".into())
                .spawn(move || watch_loop(watcher, &wrx, &w))
                .is_ok();
            if spawned {
                watch_tx = Some(wtx);
                let watched = watched.clone();
                let out = out.clone();
                let _ = std::thread::Builder::new()
                    .name("filespace-dirwatch".into())
                    .spawn(move || debounce_loop(&nrx, &watched, &out));
            }
        }

        DirService {
            out,
            rx,
            jobs: Some(jobs),
            job_rx,
            latest: Mutex::new(HashMap::new()),
            loads,
            watch_tx,
            watched,
            stats,
        }
    }

    /// Start enumerating. A newer request for the same tab cancels the older scan.
    pub fn load(&self, req: LoadRequest) {
        let latest = {
            let mut map = self.latest.lock();
            let slot = map
                .entry(req.tab)
                .or_insert_with(|| Arc::new(AtomicU64::new(0)));
            slot.store(req.generation, Ordering::SeqCst);
            slot.clone()
        };
        let folder = (req.tab, req.path.clone());
        let now = self.loads.park(&self.loads.inflight, folder, (req, latest));
        if let Some((run, (req, latest))) = now {
            self.submit(Job::Load { run, req, latest });
        }
    }

    /// Cancel any running scan for `tab` (e.g. when the tab closes). New pub item.
    pub fn cancel(&self, tab: TabId) {
        if let Some(slot) = self.latest.lock().remove(&tab) {
            slot.store(CANCELLED, Ordering::SeqCst);
        }
    }

    /// Enumerate one folder for Tree view (non-recursive).
    /// All entries are listed (hidden ones too); the query layer filters them.
    /// `generation` is the tab's current generation; replies carry it so stale ones are dropped.
    /// The request is skipped before it reaches the disk if the tab reloads meanwhile or the
    /// folder is no longer in the set passed to `set_children_wanted`.
    pub fn load_children(&self, tab: TabId, generation: u64, dir: PathBuf, show_hidden: bool) {
        let _ = show_hidden;
        let latest = self
            .latest
            .lock()
            .entry(tab)
            .or_insert_with(|| Arc::new(AtomicU64::new(generation)))
            .clone();
        self.loads.children_wanted.lock().insert((tab, dir.clone()));
        let inflight = &self.loads.children_inflight;
        let folder = (tab, dir.clone());
        let now = self.loads.park(inflight, folder, (generation, latest));
        if let Some((run, (generation, latest))) = now {
            self.submit(Job::Children {
                run,
                tab,
                generation,
                dir,
                latest,
            });
        }
    }

    /// Folders whose children are still wanted (expanded in Tree/Columns view), per tab.
    pub fn set_children_wanted(&self, wanted: HashSet<(TabId, PathBuf)>) {
        *self.loads.children_wanted.lock() = wanted;
    }

    fn submit(&self, job: Job) {
        let Some(jobs) = &self.jobs else {
            return;
        };
        let more = {
            let mut pool = self.loads.pool.lock();
            pool.jobs += 1;
            let more = pool.jobs > pool.workers && pool.workers < LOAD_WORKERS_MAX;
            pool.workers += usize::from(more);
            more
        };
        let _ = jobs.send(job);
        if more {
            start_load_worker(&self.job_rx, &self.out, &self.loads, Some(LOAD_WORKER_IDLE));
        }
    }

    /// Make the set of watched directories equal to `dirs` (non-recursive watches). Applied
    /// asynchronously by the watch thread; folders that fail to watch are retried on the
    /// next call.
    pub fn set_watched(&mut self, dirs: &HashSet<PathBuf>) {
        if let Some(tx) = &self.watch_tx {
            let _ = tx.send(dirs.clone());
        }
    }

    /// Whether `dir` currently has a live watch.
    pub fn is_watched(&self, dir: &Path) -> bool {
        self.watched.lock().contains(dir)
    }

    /// Queue recursive size/count calculation for `dir` (deduplicated; cached until invalidated).
    /// Requests are served most-recent-first, so folders that just became visible win over
    /// older backlog. Cheap enough to call every frame for visible folders.
    pub fn request_stats(&self, dir: &Path) {
        let mut st = self.stats.st.lock();
        if st.cache.get(dir).is_some_and(|s| s.done) || st.inflight.contains_key(dir) {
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

    /// How many bytes are in these folders, as far as that is known, and a number for that state of things.
    /// `before` is what this has returned for them before.
    pub fn bytes_in(&self, dirs: &[PathBuf], before: Option<(u64, u64)>) -> (u64, u64) {
        let st = self.stats.st.lock();
        before
            .filter(|(_, version)| *version == st.version)
            .unwrap_or_else(|| {
                let counted = dirs.iter().filter_map(|dir| st.cache.get(dir));
                (counted.map(|stats| stats.bytes).sum(), st.version)
            })
    }

    /// Drop cached stats for `dir` and its ancestors (after file operations / changes).
    /// Running calculations for them are cancelled.
    pub fn invalidate_stats(&self, dir: &Path) {
        let mut st = self.stats.st.lock();
        st.version += 1;
        for p in dir.ancestors() {
            st.cache.remove(p);
            if let Some(f) = st.inflight.remove(p) {
                f.store(true, Ordering::SeqCst);
            }
        }
    }

    /// Like `invalidate_stats`, and also drop everything below `dir` (explicit refresh).
    pub fn invalidate_stats_tree(&self, dir: &Path) {
        self.invalidate_stats(dir);
        let mut st = self.stats.st.lock();
        st.version += 1;
        st.cache.retain(|p, _| !p.starts_with(dir));
        st.inflight.retain(|p, f| {
            let keep = !p.starts_with(dir);
            if !keep {
                f.store(true, Ordering::SeqCst);
            }
            keep
        });
    }

    /// Drain results produced since the last call. Called once per frame.
    pub fn poll(&mut self) -> Vec<DirEvent> {
        self.rx.try_iter().collect()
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

/// Start a worker already counted in the pool. With `idle` it ends after that long without work.
fn start_load_worker(
    jobs: &Receiver<Job>,
    out: &Out,
    loads: &Arc<LoadShared>,
    idle: Option<Duration>,
) {
    let (jobs, out, shared) = (jobs.clone(), out.clone(), loads.clone());
    let started = std::thread::Builder::new()
        .name("filespace-dirload".into())
        .spawn(move || {
            loop {
                let job = match idle {
                    Some(t) => jobs.recv_timeout(t),
                    None => jobs.recv().map_err(|_| RecvTimeoutError::Disconnected),
                };
                match job {
                    Ok(job) => {
                        run_job(job, &out, &shared);
                        shared.pool.lock().jobs -= 1;
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        let mut pool = shared.pool.lock();
                        // (else a job submitted just now counts on this worker)
                        if pool.jobs < pool.workers {
                            pool.workers -= 1;
                            return;
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
        });
    if started.is_err() {
        loads.pool.lock().workers -= 1;
    }
}

/// A crash ends only this one load: the folder can be loaded again, and the worker goes on.
fn contained<T>(load: impl FnOnce() -> T) -> Option<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(load)).ok()
}

fn run_job(job: Job, out: &Out, loads: &LoadShared) {
    match job {
        Job::Load {
            run,
            mut req,
            mut latest,
        } => loop {
            contained(|| run_load(&req, &latest, out));
            // pick up a newer request for the same folder that arrived while this one ran
            match loads.unpark(&loads.inflight, &(req.tab, req.path), run) {
                Some(next) => (req, latest) = next,
                None => return,
            }
        },
        Job::Children {
            run,
            tab,
            mut generation,
            dir,
            mut latest,
        } => loop {
            let key = (tab, dir.clone());
            let stale = || {
                latest.load(Ordering::Relaxed) != generation
                    || !loads.children_wanted.lock().contains(&key)
            };
            contained(|| {
                if !stale()
                    && let Some(listing) = list_dir(&dir, &stale)
                    // One that hung may have an old list, after the load that took its place.
                    && let inflight = loads.children_inflight.lock()
                    && inflight.get(&key).is_some_and(|r| r.run == run)
                {
                    out.send(DirEvent::TreeChildren {
                        tab,
                        generation,
                        dir: dir.clone(),
                        listing,
                    });
                }
            });
            match loads.unpark(&loads.children_inflight, &key, run) {
                Some(next) => (generation, latest) = next,
                None => return,
            }
        },
    }
}

fn run_load(req: &LoadRequest, latest: &AtomicU64, out: &Out) {
    let generation = req.generation;
    let cancelled = || latest.load(Ordering::Relaxed) != generation;
    if cancelled() {
        return;
    }
    let send = |listing: Listing| {
        if !cancelled() {
            out.send(DirEvent::Listing {
                tab: req.tab,
                generation,
                path: req.path.clone(),
                listing,
            });
        }
    };
    if crate::fs::starred::is_starred(&req.path) {
        let mut entries = Vec::new();
        let mut errors = 0;
        for path in &req.starred {
            if cancelled() {
                return;
            }
            // (without the slash that versions up to 1 Alpha 2 saved after a renamed file)
            let path = path.components().as_path();
            match Entry::from_path(path) {
                Ok(mut e) => {
                    e.rel_parent = path.parent().map(|p| p.display().to_string());
                    entries.push(e);
                }
                Err(_) => errors += 1,
            }
        }
        send(Listing {
            entries: Arc::new(entries),
            state: ScanState::Done,
            error_count: errors,
        });
    } else if crate::fs::recent::is_recent(&req.path) {
        if let Some(home) = dirs::home_dir() {
            crate::fs::recent::scan(&home, req.show_hidden, &req.ignore, &cancelled, &send);
        } else {
            send(Listing {
                entries: Arc::default(),
                state: ScanState::Error("Home folder unavailable".into()),
                error_count: 0,
            });
        }
    } else if req.flatten {
        flatten_scan(req, &cancelled, &send);
    } else if let Some(listing) = list_dir(&req.path, &cancelled) {
        send(listing);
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
            return Some(Listing {
                entries: Arc::default(),
                state: ScanState::Error(friendly_error(&e)),
                error_count: 0,
            });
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
    Some(Listing {
        entries: Arc::new(entries),
        state: ScanState::Done,
        error_count: errors,
    })
}

/// Breadth-first recursive listing with periodic `Partial` publishes. Directory symlinks are
/// listed but never followed (no cycles); hidden entries are skipped unless `show_hidden`;
/// folders named in `ignore` or on another filesystem (/proc, network mounts...) are listed
/// but not descended into. Stops with a warning after `max_entries`.
fn flatten_scan(req: &LoadRequest, cancelled: &dyn Fn() -> bool, send: &dyn Fn(Listing)) {
    flatten_scan_max(req, FLATTEN_MAX_ENTRIES, cancelled, send)
}

fn flatten_scan_max(
    req: &LoadRequest,
    max_entries: usize,
    cancelled: &dyn Fn() -> bool,
    send: &dyn Fn(Listing),
) {
    let opened =
        std::fs::metadata(&req.path).and_then(|m| Ok((m.dev(), std::fs::read_dir(&req.path)?)));
    let (root_dev, root_rd) = match opened {
        Ok(v) => v,
        Err(e) => {
            send(Listing {
                entries: Arc::default(),
                state: ScanState::Error(friendly_error(&e)),
                error_count: 0,
            });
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
        send(Listing {
            entries: snapshot,
            state: ScanState::Partial,
            error_count: errors,
        });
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
            let leave_out = !req.show_hidden && name.starts_with('.');
            // (only for these the name doesn't tell everything)
            if leave_out && super::ops::temp_name_owner(&name).is_none() {
                continue;
            }
            let Some(e) = entry_from_dirent(&de, Some(&rel)) else {
                errors += 1;
                continue;
            };
            if leave_out && e.hidden {
                continue;
            }
            if e.kind == EntryKind::Dir
                && !e.is_symlink
                && e.dev_ino.0 == root_dev
                && !req.ignore.iter().any(|ig| *ig == *name)
            {
                let child_rel = if rel.is_empty() {
                    name.into_owned()
                } else {
                    format!("{rel}/{name}")
                };
                queue.push_back((e.path.clone(), child_rel));
            }
            entries.push(e);
            if entries.len() >= max_entries {
                if !cancelled() {
                    let msg = format!("Showing the first {max_entries} items");
                    send(Listing {
                        entries: Arc::new(entries),
                        state: ScanState::Error(msg),
                        error_count: errors,
                    });
                }
                return;
            }
        }
        maybe_publish(&entries, errors);
    }
    if !cancelled() {
        send(Listing {
            entries: Arc::new(entries),
            state: ScanState::Done,
            error_count: errors,
        });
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
    let target = if is_symlink {
        std::fs::metadata(&path).ok()
    } else {
        None
    };
    let (meta, kind) = match (&target, is_symlink) {
        (Some(m), _) => (m, kind_of(m)),
        (None, true) => (&lmeta, EntryKind::BrokenLink),
        (None, false) => (&lmeta, kind_of(&lmeta)),
    };
    Some(Entry {
        hidden: crate::model::is_hidden(&name, &lmeta),
        kind,
        size: if kind == EntryKind::Dir {
            None
        } else {
            Some(meta.len())
        },
        modified: meta.modified().ok(),
        created: meta.created().ok(),
        accessed: meta.accessed().ok(),
        mode: meta.mode() & 0o7777,
        uid: meta.uid(),
        gid: meta.gid(),
        dev_ino: (meta.dev(), meta.ino()),
        is_symlink,
        link_target: if is_symlink {
            std::fs::read_link(&path).ok()
        } else {
            None
        },
        rel_parent: rel_parent.map(str::to_string),
        name,
        path,
    })
}

// ------------------------------------------------------------------------------ watching

/// Whether something changed, rather than was read.
pub fn relevant(ev: &notify::Event) -> bool {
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

/// Owns the watcher and applies the newest desired watch set. `watch()` stats the path, which
/// can block for a long time on a dead network mount; only this thread waits for it.
fn watch_loop(
    mut w: notify::RecommendedWatcher,
    rx: &Receiver<HashSet<PathBuf>>,
    watched: &Mutex<HashSet<PathBuf>>,
) {
    while let Ok(mut want) = rx.recv() {
        while let Ok(newer) = rx.try_recv() {
            want = newer;
        }
        let removed: Vec<PathBuf> = watched.lock().difference(&want).cloned().collect();
        for p in removed {
            let _ = w.unwatch(&p);
            watched.lock().remove(&p);
        }
        for p in want {
            if !watched.lock().contains(&p)
                && w.watch(&p, notify::RecursiveMode::NonRecursive).is_ok()
            {
                watched.lock().insert(p);
            }
        }
    }
}

fn debounce_loop(
    rx: &Receiver<notify::Result<notify::Event>>,
    watched: &Mutex<HashSet<PathBuf>>,
    out: &Out,
) {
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
                    let mut w = watched.lock();
                    affected_dirs(&ev, &w, &mut dirs);
                    // a deleted watched folder lost its watch; forget it so a recreated folder
                    // is watched again after its next successful load
                    if matches!(ev.kind, notify::EventKind::Remove(_)) {
                        for p in &ev.paths {
                            w.remove(p);
                        }
                    }
                    drop(w);
                    let now = Instant::now();
                    for d in dirs.drain(..) {
                        pending
                            .entry(d)
                            .and_modify(|e| e.1 = now)
                            .or_insert((now, now));
                    }
                }
            }
            Ok(Err(_)) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let now = Instant::now();
        let due: Vec<PathBuf> = pending
            .iter()
            .filter(|(_, (first, last))| {
                now >= *last + DEBOUNCE_QUIET || now >= *first + DEBOUNCE_MAX
            })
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
        compute_stats(&dir, &flag, &mut |s: DirStats| {
            publish_stats(shared, out, &dir, &flag, s)
        });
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
        st.version += 1;
        if s.done {
            st.inflight.remove(dir);
        }
    }
    out.send(DirEvent::Stats {
        dir: dir.to_path_buf(),
        stats: s,
    });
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
    use std::os::unix::process::parent_id;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let p = std::env::temp_dir().join(format!(
                "filespace-dirload-{tag}-{}-{}",
                std::process::id(),
                crate::workspace::next_id()
            ));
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

    fn wait_for(
        svc: &mut DirService,
        timeout: Duration,
        mut f: impl FnMut(&DirEvent) -> bool,
    ) -> Vec<DirEvent> {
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
        LoadRequest {
            tab,
            generation,
            path: path.to_path_buf(),
            flatten,
            show_hidden: false,
            ignore: vec!["node_modules".into()],
            starred: vec![],
        }
    }

    #[test]
    fn plain_listing() {
        let t = TempDir::new("plain");
        tree(&t.0);
        // (the process with that number is not Filespace)
        let leftover = format!(".top.txt.filespace-{}-7", parent_id());
        fs::write(t.0.join(&leftover), b"123").unwrap();
        let mut svc = DirService::new(egui::Context::default());
        svc.load(req(TabId(1), 1, &t.0, false));
        let evs = wait_for(&mut svc, Duration::from_secs(5), |e| {
            matches!(e, DirEvent::Listing { .. })
        });
        let DirEvent::Listing {
            listing,
            generation,
            ..
        } = evs
            .into_iter()
            .find(|e| matches!(e, DirEvent::Listing { .. }))
            .unwrap()
        else {
            unreachable!()
        };
        assert_eq!(generation, 1);
        assert_eq!(listing.state, ScanState::Done);
        let mut names: Vec<_> = listing.entries.iter().map(|e| e.name.clone()).collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                ".hidden",
                &leftover,
                "a",
                "dangling",
                "node_modules",
                "top.txt"
            ]
        );
        let hidden = listing.entries.iter().filter(|e| e.hidden);
        assert_eq!(hidden.map(|e| &*e.name).collect::<Vec<_>>(), [".hidden"]);
        let dangling = listing
            .entries
            .iter()
            .find(|e| e.name == "dangling")
            .unwrap();
        assert_eq!(dangling.kind, EntryKind::BrokenLink);
        assert!(dangling.is_symlink);
        let top = listing
            .entries
            .iter()
            .find(|e| e.name == "top.txt")
            .unwrap();
        assert_eq!(top.size, Some(5));
        assert!(top.rel_parent.is_none());
    }

    #[test]
    fn a_star_saved_with_a_slash_at_the_end_is_listed() {
        let t = TempDir::new("starred");
        let file = t.0.join("file");
        fs::write(&file, "").unwrap();
        let mut svc = DirService::new(egui::Context::default());
        let mut load = req(TabId(1), 1, &crate::fs::starred::location(), false);
        load.starred = vec![file.join("")];
        svc.load(load);
        let found = wait_for(&mut svc, Duration::from_secs(5), |e| {
            matches!(e, DirEvent::Listing { .. })
        });
        let [DirEvent::Listing { listing, .. }] = &found[..] else {
            panic!("{found:?}");
        };
        // (as text, because paths with and without the slash are equal)
        let [entry] = &listing.entries[..] else {
            panic!("{listing:?}");
        };
        assert_eq!(entry.path.as_os_str(), file.as_os_str());
    }

    #[test]
    fn error_listing() {
        let t = TempDir::new("err");
        let mut svc = DirService::new(egui::Context::default());
        svc.load(req(TabId(1), 1, &t.0.join("nope"), false));
        let evs = wait_for(&mut svc, Duration::from_secs(5), |e| {
            matches!(e, DirEvent::Listing { .. })
        });
        assert!(evs.iter().any(|e| matches!(e, DirEvent::Listing { listing, .. } if matches!(listing.state, ScanState::Error(_)))));
    }

    #[test]
    fn flatten_listing() {
        let t = TempDir::new("flat");
        tree(&t.0);
        // left behind by a process with this number, which is not Filespace
        let leftover = &format!(".photos.filespace-{}-7", parent_id());
        fs::create_dir(t.0.join("a").join(leftover)).unwrap();
        fs::write(t.0.join("a").join(leftover).join("photo"), "").unwrap();
        // one of a copy that is still being made
        let id = std::process::id();
        fs::write(t.0.join(format!("a/.new.filespace-{id}-{}", u64::MAX)), "").unwrap();
        let mut svc = DirService::new(egui::Context::default());
        svc.load(req(TabId(2), 7, &t.0, true));
        let evs = wait_for(
            &mut svc,
            Duration::from_secs(5),
            |e| matches!(e, DirEvent::Listing { listing, .. } if listing.state == ScanState::Done),
        );
        let listing = evs
            .into_iter()
            .find_map(|e| match e {
                DirEvent::Listing { listing, .. } if listing.state == ScanState::Done => {
                    Some(listing)
                }
                _ => None,
            })
            .unwrap();
        let mut got: Vec<(String, String)> = listing
            .entries
            .iter()
            .map(|e| (e.rel_parent.clone().unwrap(), e.name.clone()))
            .collect();
        got.sort();
        let want: Vec<(String, String)> = [
            ("", "a"),
            ("", "dangling"),
            ("", "node_modules"),
            ("", "top.txt"),
            ("a", leftover),
            ("a", "b"),
            ("a", "loop"),
            ("a", "one.rs"),
            (&format!("a/{leftover}"), "photo"),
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
        let evs = wait_for(&mut svc, Duration::from_secs(5), |e| {
            matches!(e, DirEvent::Listing { generation: 2, .. })
        });
        std::thread::sleep(Duration::from_millis(100));
        let late = svc.poll();
        // generation 1 may only have been published before generation 2 was requested;
        // after that, nothing from it should arrive
        assert!(
            !late
                .iter()
                .any(|e| matches!(e, DirEvent::Listing { generation: 1, .. }))
        );
        let _ = evs;
    }

    #[test]
    fn tree_children() {
        let t = TempDir::new("tree");
        tree(&t.0);
        let mut svc = DirService::new(egui::Context::default());
        svc.load_children(TabId(4), 1, t.0.join("a"), false);
        let evs = wait_for(&mut svc, Duration::from_secs(5), |e| {
            matches!(e, DirEvent::TreeChildren { .. })
        });
        let DirEvent::TreeChildren { dir, listing, .. } = &evs[0] else {
            panic!()
        };
        assert_eq!(dir, &t.0.join("a"));
        assert_eq!(listing.entries.len(), 3);
    }

    #[test]
    fn folder_stats_and_invalidation() {
        let t = TempDir::new("stats");
        tree(&t.0);
        let mut svc = DirService::new(egui::Context::default());
        svc.request_stats(&t.0);
        svc.request_stats(&t.0); // dedup
        wait_for(
            &mut svc,
            Duration::from_secs(5),
            |e| matches!(e, DirEvent::Stats { stats, .. } if stats.done),
        );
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
        wait_for(
            &mut svc,
            Duration::from_secs(5),
            |e| matches!(e, DirEvent::Stats { stats, .. } if stats.done),
        );
        assert_eq!(svc.stats(&t.0).unwrap().files, 7);
    }

    #[test]
    fn watch_reports_changes() {
        let t = TempDir::new("watch");
        let mut svc = DirService::new(egui::Context::default());
        if svc.watch_tx.is_none() {
            return;
        }
        let set: HashSet<PathBuf> = [t.0.clone()].into_iter().collect();
        svc.set_watched(&set);
        wait_until(|| svc.is_watched(&t.0));
        // listing the directory (open/read) must not count as a change
        let _ = fs::read_dir(&t.0).unwrap().count();
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            svc.poll()
                .iter()
                .all(|e| !matches!(e, DirEvent::Changed(_)))
        );
        fs::write(t.0.join("new.txt"), b"x").unwrap();
        fs::write(t.0.join("new2.txt"), b"x").unwrap();
        let evs = wait_for(&mut svc, Duration::from_secs(5), |e| {
            matches!(e, DirEvent::Changed(_))
        });
        assert!(
            evs.iter()
                .any(|e| matches!(e, DirEvent::Changed(d) if *d == t.0))
        );
        std::thread::sleep(Duration::from_millis(300));
        let more = svc.poll();
        // coalesced: at most one more trailing event
        assert!(
            more.iter()
                .filter(|e| matches!(e, DirEvent::Changed(_)))
                .count()
                <= 1
        );
        svc.set_watched(&HashSet::new());
        wait_until(|| svc.watched.lock().is_empty());
    }

    fn wait_until(mut f: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !f() {
            assert!(Instant::now() < deadline, "timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn deleted_watched_dir_is_forgotten() {
        let t = TempDir::new("watchdel");
        let sub = t.0.join("build");
        fs::create_dir(&sub).unwrap();
        let mut svc = DirService::new(egui::Context::default());
        if svc.watch_tx.is_none() {
            return;
        }
        let set: HashSet<PathBuf> = [sub.clone()].into_iter().collect();
        svc.set_watched(&set);
        wait_until(|| svc.is_watched(&sub));
        fs::remove_dir(&sub).unwrap();
        wait_until(|| !svc.is_watched(&sub));
        // recreated: re-sending the same desired set watches it again
        fs::create_dir(&sub).unwrap();
        svc.set_watched(&set);
        wait_until(|| svc.is_watched(&sub));
    }

    #[test]
    fn repeated_loads_of_one_folder_share_a_slot() {
        let t = TempDir::new("dedupe");
        tree(&t.0);
        let mut svc = DirService::new(egui::Context::default());
        for g in 1..=20 {
            svc.load(req(TabId(6), g, &t.0, false));
        }
        wait_for(&mut svc, Duration::from_secs(5), |e| {
            matches!(e, DirEvent::Listing { generation: 20, .. })
        });
        wait_until(|| svc.loads.inflight.lock().is_empty());
    }

    /// A load that never ends.
    fn hangs<T>(since: Instant) -> Running<T> {
        Running {
            run: u64::MAX,
            since,
            next: None,
        }
    }

    #[test]
    fn repeated_children_requests_share_a_slot() {
        let t = TempDir::new("childdedupe");
        tree(&t.0);
        let mut svc = DirService::new(egui::Context::default());
        let key = (TabId(9), t.0.join("a"));
        // as if a job for this folder hung
        let mut inflight = svc.loads.children_inflight.lock();
        inflight.insert(key.clone(), hangs(Instant::now()));
        drop(inflight);
        for g in 1..=20 {
            svc.load_children(key.0, g, key.1.clone(), false);
        }
        assert_eq!(svc.loads.pool.lock().jobs, 0);
        let waiting = svc.loads.children_inflight.lock()[&key].next.clone();
        assert_eq!(waiting.unwrap().0, 20);

        svc.loads.children_inflight.lock().clear();
        for g in 21..=40 {
            svc.load(req(key.0, g, &t.0, false));
            svc.load_children(key.0, g, key.1.clone(), false);
        }
        wait_for(&mut svc, Duration::from_secs(5), |e| {
            matches!(e, DirEvent::TreeChildren { generation: 40, .. })
        });
        wait_until(|| svc.loads.children_inflight.lock().is_empty());
        wait_until(|| svc.loads.pool.lock().jobs == 0);
    }

    #[test]
    fn a_folder_can_be_loaded_again_after_its_load_hung() {
        let t = TempDir::new("again");
        tree(&t.0);
        let mut svc = DirService::new(egui::Context::default());
        let (tab, sub) = (TabId(9), t.0.join("a"));
        let request = |svc: &DirService, generation| {
            // as if both had hung for a while
            let since = Instant::now() - FORGIVEN;
            let mut inflight = svc.loads.inflight.lock();
            inflight.insert((tab, t.0.clone()), hangs(since));
            drop(inflight);
            let mut inflight = svc.loads.children_inflight.lock();
            inflight.insert((tab, sub.clone()), hangs(since));
            drop(inflight);
            svc.load(req(tab, generation, &t.0, false));
            svc.load_children(tab, generation, sub.clone(), false);
        };
        request(&svc, 1);
        let (mut listed, mut children) = (false, false);
        wait_for(&mut svc, Duration::from_secs(5), |e| {
            listed |= matches!(e, DirEvent::Listing { generation: 1, .. });
            children |= matches!(e, DirEvent::TreeChildren { generation: 1, .. });
            listed && children
        });
        wait_until(|| svc.loads.pool.lock().jobs == 0);
        assert!(svc.loads.inflight.lock().is_empty());

        // not if that took the workers of the other folders
        svc.loads.pool.lock().jobs = LOAD_WORKERS_MAX / 2;
        request(&svc, 2);
        assert_eq!(svc.loads.pool.lock().jobs, LOAD_WORKERS_MAX / 2);
        assert!(
            svc.loads.inflight.lock()[&(tab, t.0.clone())]
                .next
                .is_some()
        );
    }

    #[test]
    fn a_hung_load_that_ends_leaves_the_new_one_alone() {
        let (loads, inflight) = (LoadShared::default(), InFlight::default());
        let folder = (TabId(1), PathBuf::from("/slow"));
        let park = |next| loads.park(&inflight, folder.clone(), next);
        let (hung, first) = park("first").unwrap();
        assert_eq!((first, park("second")), ("first", None));
        inflight.lock().get_mut(&folder).unwrap().since -= FORGIVEN;
        let (again, third) = park("third").unwrap();
        assert_eq!((third, park("fourth")), ("third", None));

        assert_eq!(loads.unpark(&inflight, &folder, hung), None);
        assert_eq!(park("fifth"), None, "the third is still running");
        assert_eq!(loads.unpark(&inflight, &folder, again), Some("fifth"));
        assert_eq!(loads.unpark(&inflight, &folder, again), None);
        assert!(inflight.lock().is_empty());
    }

    #[test]
    fn a_crashed_load_can_be_repeated() {
        let t = TempDir::new("crash");
        tree(&t.0);
        let ctx = egui::Context::default();
        let crash = Arc::new(AtomicBool::new(false));
        let once = crash.clone();
        ctx.set_request_repaint_callback(move |_| {
            assert!(!once.swap(false, Ordering::SeqCst), "a crash on purpose");
        });
        let mut svc = DirService::new(ctx.clone());
        let (tab, sub) = (TabId(8), t.0.join("a"));
        for (generation, crashes) in [(1, true), (2, false)] {
            for load in 0..2 {
                // (egui calls back only while no other repaint is due)
                while ctx.has_requested_repaint() {
                    let mut frame = ctx.run_ui(Default::default(), |_| {});
                    frame.textures_delta.clear();
                }
                crash.store(crashes, Ordering::SeqCst);
                match load {
                    0 => svc.load(req(tab, generation, &t.0, false)),
                    _ => svc.load_children(tab, generation, sub.clone(), false),
                }
                wait_until(|| svc.loads.pool.lock().jobs == 0);
                assert!(!crash.load(Ordering::SeqCst), "it came that far");
                wait_for(&mut svc, Duration::from_secs(5), |e| match e {
                    DirEvent::Listing { generation: g, .. } => load == 0 && *g == generation,
                    DirEvent::TreeChildren { generation: g, .. } => load == 1 && *g == generation,
                    _ => false,
                });
            }
        }
    }

    #[test]
    fn hung_folders_leave_a_worker_for_others() {
        let t = TempDir::new("hung");
        tree(&t.0);
        let mut svc = DirService::new(egui::Context::default());
        // children jobs block on this lock like they would on a drive that doesn't answer
        let loads = svc.loads.clone();
        let hang = loads.children_wanted.lock();
        for i in 0..2 * LOAD_WORKERS as u64 {
            svc.submit(Job::Children {
                run: i,
                tab: TabId(10 + i),
                generation: 1,
                dir: t.0.join("a"),
                latest: Arc::new(AtomicU64::new(1)),
            });
        }
        svc.load(req(TabId(9), 1, &t.0, false));
        wait_for(&mut svc, Duration::from_secs(5), |e| {
            matches!(e, DirEvent::Listing { .. })
        });
        assert!(svc.loads.pool.lock().workers > LOAD_WORKERS);
        drop(hang);
        wait_until(|| svc.loads.pool.lock().jobs == 0);
    }

    fn test_out() -> (Out, Receiver<DirEvent>) {
        let (tx, rx) = unbounded();
        (
            Out {
                tx,
                ctx: egui::Context::default(),
            },
            rx,
        )
    }

    #[test]
    fn stale_children_jobs_skip_the_disk() {
        let t = TempDir::new("stalechildren");
        tree(&t.0);
        let (out, rx) = test_out();
        let loads = LoadShared::default();
        let dir = t.0.join("a");
        let folder = (TabId(7), dir.clone());
        let job = |generation: u64, latest: u64| {
            let latest = Arc::new(AtomicU64::new(latest));
            let next = (generation, latest);
            let next = loads.park(&loads.children_inflight, folder.clone(), next);
            let (run, (generation, latest)) = next.unwrap();
            Job::Children {
                run,
                tab: folder.0,
                generation,
                dir: dir.clone(),
                latest,
            }
        };
        // not wanted (folder collapsed / Columns cursor moved on)
        run_job(job(1, 1), &out, &loads);
        assert!(rx.try_recv().is_err());
        loads.children_wanted.lock().insert(folder.clone());
        // tab reloaded meanwhile
        run_job(job(1, 2), &out, &loads);
        assert!(rx.try_recv().is_err());
        run_job(job(2, 2), &out, &loads);
        assert!(matches!(
            rx.try_recv(),
            Ok(DirEvent::TreeChildren { generation: 2, .. })
        ));
        // it hung, and another load took its place: before it ends, and after that has ended
        for ended in [false, true] {
            let hung = job(3, 3);
            let mut inflight = loads.children_inflight.lock();
            inflight.get_mut(&folder).unwrap().since -= FORGIVEN;
            drop(inflight);
            let again = job(3, 3);
            if ended {
                run_job(again, &out, &loads);
                assert!(rx.try_recv().is_ok());
                run_job(hung, &out, &loads);
            } else {
                run_job(hung, &out, &loads);
                assert!(rx.try_recv().is_err());
                run_job(again, &out, &loads);
                assert!(rx.try_recv().is_ok());
            }
            assert!(rx.try_recv().is_err());
            assert!(loads.children_inflight.lock().is_empty());
        }
    }

    #[test]
    fn flatten_stops_at_the_entry_cap() {
        let t = TempDir::new("flatcap");
        tree(&t.0);
        let got = Mutex::new(Vec::new());
        flatten_scan_max(&req(TabId(8), 1, &t.0, true), 3, &|| false, &|l| {
            got.lock().push(l)
        });
        let last = got.into_inner().pop().unwrap();
        assert_eq!(last.entries.len(), 3);
        assert!(matches!(last.state, ScanState::Error(_)));
    }

    #[test]
    fn refresh_drops_descendant_stats() {
        let t = TempDir::new("statstree");
        tree(&t.0);
        let a = t.0.join("a");
        let mut svc = DirService::new(egui::Context::default());
        svc.request_stats(&a);
        wait_for(
            &mut svc,
            Duration::from_secs(5),
            |e| matches!(e, DirEvent::Stats { stats, .. } if stats.done),
        );
        assert!(svc.stats(&a).is_some());
        svc.invalidate_stats(&t.0);
        assert!(svc.stats(&a).is_some());
        svc.invalidate_stats_tree(&t.0);
        assert!(svc.stats(&a).is_none());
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
        let evs = wait_for(
            &mut svc,
            Duration::from_secs(20),
            |e| matches!(e, DirEvent::Listing { listing, .. } if listing.state == ScanState::Done),
        );
        let done = evs
            .iter()
            .find_map(|e| match e {
                DirEvent::Listing { listing, .. } if listing.state == ScanState::Done => {
                    Some(listing)
                }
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
