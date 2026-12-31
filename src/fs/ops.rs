//! Operation service (design doc 6.8): copy, move, link, trash, delete, rename, create.
//! Requests are planned (preflight) and executed on a worker thread with per-item results.
//! State machine: Preparing → Running ⇄ AwaitingDecision → Completed / Partial / Failed / Canceled.
//! Cancel stops pending work but never erases evidence of completed work.
//!
//! Jobs run strictly one at a time, in submission order, on a single worker thread. Progress
//! is published into a shared `Vec<JobStatus>` (throttled to ~30 Hz) and the UI is woken with
//! `request_repaint`. A name conflict parks the worker until `resolve` (or `cancel`) is called.
//!
//! Safety rules (each one guards against a way of losing data):
//! - **Source identity.** `submit` records the `lstat` identity of every item the user acted
//!   on. Before an item is mutated (moved, renamed, trashed, deleted, linked) the worker checks
//!   it is still the same object, unmodified; otherwise the item is skipped ("changed since it
//!   was selected"). A drive that takes long to answer holds up neither the window nor
//!   cancelling the job: a thread of its own goes on reading, and the job waits for it.
//! - **Never replace by accident.** Every rename that is not an explicit user-chosen overwrite
//!   is a no-replace rename (`renameat2(RENAME_NOREPLACE)`, or link+unlink / an empty item that
//!   reserves the name on file systems without it); every copied file/folder is created
//!   exclusively.
//! - **A name stands for a whole item.** A copy is made under a hidden temporary name and gets its
//!   own once it is whole, so that a crash can't leave a part of it that looks finished. Where new
//!   items can't be renamed, or need their name from the start, it is made in place.
//! - **Receipts.** Only paths this job verifiably created (exclusive create succeeded) are
//!   recorded as created / undoable.
//! - **Cross-device move = copy, sync, verified cleanup.** The copy is fsynced (files and the
//!   directory entries) before anything is removed from the source, and only entries that were
//!   copied and are still identical (dev, inode, mtime, size) are removed, bottom-up. Anything
//!   that changed, appeared meanwhile, or whose permissions/timestamps could not be preserved
//!   is kept and reported. (But a phone keeps none of them, and SMB in GNOME's network folders no
//!   permissions.) On a network drive that is up to its server, and not to what this computer
//!   remembers (`ident::LastLook`).
//! - **Overwrite is undoable.** A replaced destination goes to the Trash (exact entry recorded)
//!   so Undo can bring it back. Where there is none, the user has to agree to delete it for good.

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded, unbounded};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use crate::fs::archive::{self, ArchiveFormat};
use crate::fs::mounts::{PATIENCE, statvfs};
use crate::fs::ops_ident::{self as ident, Drive, Ident, XEnd};
use crate::fs::{devices, media_edit, templates, trash};

pub type JobId = u64;

#[derive(Clone, Debug, PartialEq)]
pub enum OpRequest {
    Convert {
        jobs: Vec<media_edit::Job>,
    },
    Copy {
        sources: Vec<PathBuf>,
        dest_dir: PathBuf,
    },
    Move {
        sources: Vec<PathBuf>,
        dest_dir: PathBuf,
    },
    /// Create symlinks in `dest_dir` pointing at the sources.
    Link {
        sources: Vec<PathBuf>,
        dest_dir: PathBuf,
    },
    /// Copy each source next to itself as "name (copy).ext".
    Duplicate {
        sources: Vec<PathBuf>,
    },
    Trash {
        paths: Vec<PathBuf>,
    },
    Delete {
        paths: Vec<PathBuf>,
    },
    /// (old path, new file name in the same folder). Handles swaps/cycles via temp staging
    /// and case-only renames.
    Rename {
        items: Vec<(PathBuf, String)>,
    },
    CreateDir {
        path: PathBuf,
    },
    CreateFile {
        path: PathBuf,
    },
    FromTemplate {
        template: PathBuf,
        dest_dir: PathBuf,
    },
    /// Extract each archive into `dest_dir` (smart extraction, see `archive::extract`).
    Extract {
        archives: Vec<PathBuf>,
        dest_dir: PathBuf,
    },
    /// Create the archive `dest` (made unique if taken) from `sources`, which share a folder.
    Compress {
        sources: Vec<PathBuf>,
        dest: PathBuf,
        format: ArchiveFormat,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum JobState {
    Preparing,
    Running,
    /// Waiting for the user to resolve a name conflict.
    AwaitingDecision(Conflict),
    Completed,
    /// Some items failed or were skipped.
    Partial,
    Failed(String),
    Canceled,
}

impl JobState {
    pub fn is_finished(&self) -> bool {
        matches!(
            self,
            JobState::Completed | JobState::Partial | JobState::Failed(_) | JobState::Canceled
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Conflict {
    pub source: PathBuf,
    pub dest: PathBuf,
    pub source_is_dir: bool,
    pub dest_is_dir: bool,
    /// The existing item cannot go to the Trash (its drive has none we can use): choosing
    /// `Overwrite` deletes it for good, so the user must be told.
    pub permanent: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictChoice {
    Overwrite,
    Skip,
    /// Rename the incoming item ("name (2).ext").
    KeepBoth,
    /// Merge directories (only offered when both are folders).
    Merge,
    Cancel,
}

#[derive(Clone, Debug)]
pub struct JobStatus {
    pub id: JobId,
    /// Human title, e.g. "Copying 12 items to Documents".
    pub title: String,
    pub state: JobState,
    /// Encoded fraction of the current media item.
    pub item_fraction: Option<f32>,
    pub total_bytes: u64,
    pub done_bytes: u64,
    pub total_items: u64,
    pub done_items: u64,
    /// Item currently being processed.
    pub current: String,
    /// Per-item failures and warnings (path, message).
    pub errors: Vec<(PathBuf, String)>,
    pub skipped: Vec<PathBuf>,
    /// Items that were to be moved to the Trash and stayed, because their drive has no usable one
    /// (also among the errors), as they were selected. The UI offers to delete them permanently.
    pub(crate) no_trash: SelectedSources,
}

/// The exact trash entry an item went to (recorded at trash time), so undo restores that
/// entry and not merely the newest one with the same original path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrashRef {
    /// Where the item lived (canonical parent + name, the way the trash stores it).
    pub original: PathBuf,
    /// Trash-specific entry id (on Linux: the path of its `.trashinfo` file).
    pub id: OsString,
}

/// Record that allows reversing a finished operation (design doc: app-level undo is optional;
/// we support rename, move, link/create, trash-restore and overwrite where possible).
#[derive(Clone, Debug, PartialEq)]
pub enum UndoRecord {
    /// (current path, original path) pairs to rename back.
    Renames(Vec<(PathBuf, PathBuf)>),
    /// (current path, original path) pairs to move back, and the folders a merge has emptied, or a part of them.
    /// `in_part`: which items those are whose originals could not be removed completely.
    Moves {
        moves: Vec<(PathBuf, PathBuf)>,
        folders: Vec<GoneFolder>,
        in_part: Vec<(PathBuf, Ident)>,
    },
    /// Created paths and their identities after creation; undo trashes unchanged items.
    Created(Vec<(PathBuf, Ident)>),
    /// Exact trash entries created by the op (trash jobs); undo restores exactly these,
    /// never merely the newest entry with the same original path.
    TrashEntries(Vec<TrashRef>),
    /// A copy/move/replacement that overwrote or replaced existing items (whose old versions
    /// went to the Trash). Undo moves `moves` back, creating `folders`, and trashes `created` first,
    /// then restores `replaced`. `remapped` holds `(new, old)` path changes for replacements whose path changed.
    Replaced {
        moves: Vec<(PathBuf, PathBuf)>,
        folders: Vec<GoneFolder>,
        in_part: Vec<(PathBuf, Ident)>,
        created: Vec<(PathBuf, Ident)>,
        replaced: Vec<TrashRef>,
        remapped: Vec<(PathBuf, PathBuf)>,
    },
}

/// A folder whose contents were merged into another one: all of them, after which it was removed, or
/// a part.
#[derive(Clone, Debug, PartialEq)]
pub struct GoneFolder {
    path: PathBuf,
    access: ident::Access,
    /// If it is still there: which one it is, whose, and since when it exists, if the drive knows.
    kept: Option<(Ident, u32, Option<SystemTime>)>,
    /// How many of the moves were done before.
    after: usize,
}

/// A folder that a merge empties or that Undo has brought back, held open: its contents belong to
/// exactly this one, whatever gets its name meanwhile.
struct OpenFolder {
    path: PathBuf,
    dir: File,
}

impl OpenFolder {
    fn open_path(&self) -> PathBuf {
        ident::open_path(&self.dir)
    }

    /// Where `p` is, seen from the closest of the open folders around it, if there is one.
    fn real(open: &[OpenFolder], p: &Path) -> PathBuf {
        let around = open.iter().filter(|o| p.starts_with(&o.path));
        around
            .max_by_key(|o| o.path.components().count())
            .and_then(|o| Some(o.open_path().join(p.strip_prefix(&o.path).ok()?)))
            .unwrap_or_else(|| p.to_path_buf())
    }

    /// The way back from [`OpenFolder::real`], for each of the open folders.
    fn named(open: &[OpenFolder], p: &Path) -> PathBuf {
        let inside = |o: &OpenFolder| Some(o.path.join(p.strip_prefix(o.open_path()).ok()?));
        let found = open.iter().rev().find_map(inside);
        found.unwrap_or_else(|| p.to_path_buf())
    }
}

#[derive(Clone, Debug)]
pub enum OpEvent {
    Finished {
        id: JobId,
        state: JobState,
        /// Directories whose contents changed (to refresh/invalidate stats).
        touched_dirs: Vec<PathBuf>,
        /// Newly created paths (cursor/select them after a refresh).
        created: Vec<PathBuf>,
        remapped: Vec<(PathBuf, PathBuf)>,
        undo: Option<UndoRecord>,
    },
}

/// Finished jobs that completed cleanly disappear from `jobs()` after this long.
const AUTO_EXPIRE: Duration = Duration::from_secs(6);
/// Minimum interval between progress publications (~30 Hz).
const FLUSH_INTERVAL: Duration = Duration::from_millis(33);
const COPY_BUF: usize = 1 << 20;
pub(super) const CHANGED_MSG: &str = "This item changed since it was selected; skipped";
const REPLACED: &str = "Another program has replaced the copy while it was being made";
const CHANGED_UNDO_MSG: &str = "This item changed after the operation; Undo left it alone";

/// Internal work items (requests plus undo-only tasks).
#[derive(Clone, Debug)]
enum Task {
    Req(OpRequest),
    /// Rename (current → original, same folder) back; names are kept byte for byte.
    RenameBack(Vec<(PathBuf, PathBuf)>),
    /// Move (current → original) back and create these folders again, last things first.
    MoveBack(Vec<(PathBuf, PathBuf)>, Vec<GoneFolder>),
    /// Restore exactly these trash entries.
    RestoreExact(Vec<TrashRef>),
    /// Delete what was in the Trash when the user said so.
    EmptyTrash(Arc<OnceLock<trash::Contents>>),
    /// Undo of an overwriting copy/move/replacement (see `UndoRecord::Replaced`).
    UndoReplaced {
        moves: Vec<(PathBuf, PathBuf)>,
        folders: Vec<GoneFolder>,
        created: Vec<PathBuf>,
        replaced: Vec<TrashRef>,
        remapped: Vec<(PathBuf, PathBuf)>,
    },
}

/// `lstat` identity of each item the task will act on, taken when the user acted.
/// `None` = the item did not exist (or could not be examined) at that moment.
type Selection = HashMap<PathBuf, Option<Ident>>;

/// A [`Selection`] that is complete at once, except on a network mount that takes long to answer
/// or is gone: a thread of its own is still reading that one.
#[derive(Clone, Debug)]
struct Reading(Arc<OnceLock<Selection>>);

impl Default for Reading {
    /// Nothing to read.
    fn default() -> Self {
        Self(Arc::new(OnceLock::from(Selection::new())))
    }
}

impl Reading {
    /// Those in `known` were recorded earlier.
    fn start(paths: Vec<PathBuf>, known: Selection) -> Self {
        let slot = Arc::new(OnceLock::new());
        let reading = Self(slot.clone());
        let (done, complete) = bounded(1);
        std::thread::spawn(move || {
            let read = |p: PathBuf| {
                let identity = Ident::lstat(&p).ok();
                (p, identity)
            };
            let mut selection: Selection = paths.into_iter().map(read).collect();
            selection.extend(known);
            let _ = slot.set(selection);
            done.send(())
        });
        let _ = complete.recv_timeout(PATIENCE);
        reading
    }
}

/// Files offered for a later user decision, with their identities at the time of the offer.
#[derive(Clone, Debug, Default)]
pub(crate) struct SelectedSources {
    paths: Vec<PathBuf>,
    identities: Reading,
}

impl SelectedSources {
    pub(crate) fn capture(paths: Vec<PathBuf>) -> Self {
        Self {
            identities: Reading::start(paths.clone(), Selection::new()),
            paths,
        }
    }

    fn push(&mut self, path: PathBuf, identity: Option<Ident>) {
        if let Some(known) = Arc::make_mut(&mut self.identities.0).get_mut() {
            known.insert(path.clone(), identity);
        }
        self.paths.push(path);
    }

    pub(crate) fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// Whether it is recorded which items these are. A slow drive may still have to say so.
    pub(crate) fn recorded(&self) -> bool {
        self.identities.0.get().is_some()
    }

    /// Items on a drive that has not answered yet.
    #[cfg(test)]
    pub(crate) fn unanswered(paths: Vec<PathBuf>) -> Self {
        let identities = Reading(Arc::default());
        Self { paths, identities }
    }
}

/// What is in the Trash when the user is asked whether to delete it for good. A thread of its own is still reading that.
#[derive(Clone, Debug)]
pub struct InTrash {
    contents: Arc<OnceLock<trash::Contents>>,
    selected: Reading,
}

impl InTrash {
    /// `list` says what that is.
    pub fn read(list: impl FnOnce() -> trash::Contents + Send + 'static) -> Self {
        let (contents, selected) = (Arc::new(OnceLock::new()), Arc::new(OnceLock::new()));
        let this = Self {
            contents: contents.clone(),
            selected: Reading(selected.clone()),
        };
        std::thread::spawn(move || {
            // (other jobs would wait for one that never gets an answer)
            let read = || {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(list))
                    .unwrap_or_else(|_| Err("The Trash could not be read".into()))
            };
            let found = contents
                .get_or_init(read)
                .iter()
                .flat_map(|(items, _)| items);
            let _ = selected.set(found.map(|i| (i.trashed_path.clone(), i.found)).collect());
        });
        this
    }

    /// Whether all of it is known.
    pub fn recorded(&self) -> bool {
        self.selected.0.get().is_some()
    }
}

/// Read the identities of the items the task will act on, except those already `known`.
fn capture_selection(task: &Task, known: Selection) -> Reading {
    let paths: Vec<&PathBuf> = match task {
        Task::Req(r) => match r {
            OpRequest::Copy { sources, .. }
            | OpRequest::Move { sources, .. }
            | OpRequest::Link { sources, .. }
            | OpRequest::Duplicate { sources }
            | OpRequest::Compress { sources, .. } => sources.iter().collect(),
            OpRequest::Convert { jobs } => jobs.iter().map(|j| &j.source).collect(),
            OpRequest::Extract { archives, .. } => archives.iter().collect(),
            OpRequest::Trash { paths } | OpRequest::Delete { paths } => paths.iter().collect(),
            OpRequest::Rename { items } => items.iter().map(|(p, _)| p).collect(),
            OpRequest::CreateDir { .. }
            | OpRequest::CreateFile { .. }
            | OpRequest::FromTemplate { .. } => Vec::new(),
        },
        Task::RenameBack(pairs) | Task::MoveBack(pairs, _) => {
            pairs.iter().map(|(cur, _)| cur).collect()
        }
        Task::UndoReplaced { moves, created, .. } => moves
            .iter()
            .map(|(cur, _)| cur)
            .chain(created.iter())
            .collect(),
        Task::RestoreExact(_) | Task::EmptyTrash(_) => Vec::new(),
    };
    let unknown = paths.into_iter().filter(|p| !known.contains_key(*p));
    Reading::start(unknown.cloned().collect(), known)
}

/// The folder the task will put something into (when undoing, the first one).
fn destination(task: &Task) -> Option<&Path> {
    match task {
        Task::Req(
            OpRequest::Copy { dest_dir, .. }
            | OpRequest::Move { dest_dir, .. }
            | OpRequest::Link { dest_dir, .. }
            | OpRequest::Extract { dest_dir, .. }
            | OpRequest::FromTemplate { dest_dir, .. },
        ) => Some(dest_dir),
        Task::Req(
            OpRequest::CreateDir { path }
            | OpRequest::CreateFile { path }
            | OpRequest::Compress { dest: path, .. },
        ) => path.parent(),
        Task::MoveBack(moves, _) | Task::UndoReplaced { moves, .. } => moves.first()?.1.parent(),
        Task::RestoreExact(refs) => refs.first()?.original.parent(),
        _ => None,
    }
}

struct Job {
    id: JobId,
    task: Task,
    /// Produce an undo record (false for undo jobs themselves).
    record_undo: bool,
    selected: Reading,
    cancel: Arc<AtomicBool>,
    decisions: Receiver<(ConflictChoice, bool)>,
}

struct Slot {
    status: JobStatus,
    cancel: Arc<AtomicBool>,
    decide: Sender<(ConflictChoice, bool)>,
    finished_at: Option<Instant>,
}

#[derive(Default)]
struct Shared {
    jobs: Mutex<Vec<Slot>>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Vec<Slot>> {
        self.jobs.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct OpService {
    shared: Arc<Shared>,
    tx: Option<Sender<Job>>,
    events: Receiver<OpEvent>,
    next_id: JobId,
    pending_completions: usize,
}

impl OpService {
    pub fn new(ctx: egui::Context) -> OpService {
        LazyLock::force(&STARTED);
        let shared = Arc::new(Shared::default());
        let (tx, rx) = unbounded::<Job>();
        let (etx, erx) = unbounded::<OpEvent>();
        let sh = shared.clone();
        std::thread::Builder::new()
            .name("filespace-ops".into())
            .spawn(move || {
                for job in rx {
                    let id = job.id;
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        Runner::run(job, &sh, &ctx, &etx)
                    }));
                    if r.is_err() {
                        // keep the queue alive; report the job as failed
                        let state = JobState::Failed("Internal error during the operation".into());
                        if let Some(s) = sh.lock().iter_mut().find(|s| s.status.id == id) {
                            s.status.state = state.clone();
                            s.finished_at = Some(Instant::now());
                        }
                        let _ = etx.send(OpEvent::Finished {
                            id,
                            state,
                            touched_dirs: Vec::new(),
                            created: Vec::new(),
                            remapped: Vec::new(),
                            undo: None,
                        });
                        crate::ui::wake::request(&ctx);
                    }
                }
            })
            .expect("spawn ops worker");
        OpService {
            shared,
            tx: Some(tx),
            events: erx,
            next_id: 1,
            pending_completions: 0,
        }
    }

    fn enqueue(&mut self, task: Task, record_undo: bool, selected: Reading) -> JobId {
        let title = title_for(&task, !record_undo);
        let id = self.next_id;
        self.next_id += 1;
        self.pending_completions += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        let (dtx, drx) = unbounded();
        let status = JobStatus {
            id,
            title,
            state: JobState::Preparing,
            item_fraction: None,
            total_bytes: 0,
            done_bytes: 0,
            total_items: 0,
            done_items: 0,
            current: String::new(),
            errors: Vec::new(),
            skipped: Vec::new(),
            no_trash: Default::default(),
        };
        self.shared.lock().push(Slot {
            status,
            cancel: cancel.clone(),
            decide: dtx,
            finished_at: None,
        });
        if let Some(tx) = &self.tx {
            let _ = tx.send(Job {
                id,
                task,
                record_undo,
                selected,
                cancel,
                decisions: drx,
            });
        }
        id
    }

    /// Queue an operation; returns immediately. Jobs run one at a time in submission order
    /// (so a rename then a move stay ordered), with progress in `jobs()`. The identity of
    /// every source is recorded now; items that change before the job reaches them are skipped.
    pub fn submit(&mut self, req: OpRequest) -> JobId {
        let task = Task::Req(req);
        let selected = capture_selection(&task, Selection::new());
        self.enqueue(task, true, selected)
    }

    /// Delete this for good, and nothing that has come into the Trash since.
    pub fn empty_trash(&mut self, what: InTrash) -> JobId {
        self.enqueue(Task::EmptyTrash(what.contents), true, what.selected)
    }

    /// Keep the original selection across a menu or confirmation dialog.
    pub(crate) fn submit_selected(
        &mut self,
        selected: SelectedSources,
        request: impl FnOnce(Vec<PathBuf>) -> OpRequest,
    ) -> JobId {
        self.enqueue(
            Task::Req(request(selected.paths)),
            true,
            selected.identities,
        )
    }

    /// Queue the reversal of a finished operation.
    pub fn undo(&mut self, rec: UndoRecord) -> JobId {
        let mut pinned = Vec::new();
        let task = match rec {
            UndoRecord::Renames(pairs) => {
                let same_dir = pairs
                    .iter()
                    .all(|(cur, orig)| cur.parent() == orig.parent() && orig.file_name().is_some());
                if same_dir {
                    Task::RenameBack(pairs)
                } else {
                    Task::MoveBack(pairs, Vec::new())
                }
            }
            UndoRecord::Moves {
                moves,
                folders,
                in_part,
            } => {
                pinned = in_part;
                Task::MoveBack(moves, folders)
            }
            UndoRecord::Created(items) => {
                let paths = items.iter().map(|(path, _)| path.clone()).collect();
                pinned = items;
                Task::Req(OpRequest::Trash { paths })
            }
            UndoRecord::TrashEntries(refs) => Task::RestoreExact(refs),
            UndoRecord::Replaced {
                moves,
                folders,
                in_part,
                created,
                replaced,
                remapped,
            } => {
                let paths = created.iter().map(|(path, _)| path.clone()).collect();
                pinned = [in_part, created].concat();
                Task::UndoReplaced {
                    moves,
                    folders,
                    created: paths,
                    replaced,
                    remapped,
                }
            }
        };
        // Undo must use the identities recorded by the original operation.
        let pinned = pinned
            .into_iter()
            .map(|(path, identity)| (path, Some(identity)));
        let selected = capture_selection(&task, pinned.collect());
        self.enqueue(task, false, selected)
    }

    /// Snapshot of active and recently finished jobs (finished ones linger until dismissed;
    /// cleanly completed ones expire after 6 s).
    pub fn jobs(&self) -> Vec<JobStatus> {
        let mut jobs = self.shared.lock();
        jobs.retain(|s| !expired(s));
        jobs.iter().map(|s| s.status.clone()).collect()
    }

    pub fn cancel(&self, id: JobId) {
        let jobs = self.shared.lock();
        if let Some(s) = jobs.iter().find(|s| s.status.id == id)
            && !s.status.state.is_finished()
        {
            s.cancel.store(true, Ordering::SeqCst);
            // wake a worker parked on a conflict
            let _ = s.decide.send((ConflictChoice::Cancel, false));
        }
    }

    /// Resolve the pending conflict of a job. `apply_to_all` reuses the choice for later conflicts.
    pub fn resolve(&self, id: JobId, choice: ConflictChoice, apply_to_all: bool) {
        let jobs = self.shared.lock();
        if let Some(s) = jobs.iter().find(|s| s.status.id == id)
            && matches!(s.status.state, JobState::AwaitingDecision(_))
        {
            let _ = s.decide.send((choice, apply_to_all));
        }
    }

    /// Remove a finished job from `jobs()`.
    pub fn dismiss(&mut self, id: JobId) {
        self.shared
            .lock()
            .retain(|s| !(s.status.id == id && s.status.state.is_finished()));
    }

    /// Folder arrangements must wait until all operation remaps have been delivered.
    pub fn has_pending_completions(&self) -> bool {
        self.pending_completions != 0
    }

    /// Drain completion events. Called once per frame.
    pub fn poll(&mut self) -> Vec<OpEvent> {
        let events: Vec<_> = self.events.try_iter().collect();
        self.pending_completions -= events.len();
        events
    }
}

impl Drop for OpService {
    fn drop(&mut self) {
        // stop the worker promptly; it is detached (never joined) so the UI can't hang on exit
        for s in self.shared.lock().iter() {
            s.cancel.store(true, Ordering::SeqCst);
            let _ = s.decide.send((ConflictChoice::Cancel, false));
        }
        self.tx = None;
        // Give a running encoder time to reap its process group and unlink its staging
        // file on ordinary shutdown. A hung filesystem must not hold the window open.
        let deadline = Instant::now() + Duration::from_secs(1);
        while self
            .shared
            .lock()
            .iter()
            .any(|s| s.status.item_fraction.is_some() && !s.status.state.is_finished())
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn expired(s: &Slot) -> bool {
    s.status.state == JobState::Completed
        && s.status.errors.is_empty()
        && s.status.skipped.is_empty()
        && s.finished_at.is_some_and(|t| t.elapsed() >= AUTO_EXPIRE)
}

// ---------------------------------------------------------------------------------------------
// Titles

fn display_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string_lossy().into_owned())
}

fn what(paths: &[PathBuf]) -> String {
    match paths {
        [one] => format!("“{}”", display_name(one)),
        many => format!("{} items", many.len()),
    }
}

fn extracting(archives: &[PathBuf]) -> String {
    format!("Extracting {}", what(archives))
}

fn title_for(task: &Task, undo: bool) -> String {
    let t = match task {
        Task::Req(r) => match r {
            OpRequest::Copy { sources, dest_dir } => {
                format!("Copying {} to {}", what(sources), display_name(dest_dir))
            }
            OpRequest::Move { sources, dest_dir } => {
                format!("Moving {} to {}", what(sources), display_name(dest_dir))
            }
            OpRequest::Link { sources, dest_dir } => {
                format!("Linking {} in {}", what(sources), display_name(dest_dir))
            }
            OpRequest::Duplicate { sources } => format!("Duplicating {}", what(sources)),
            OpRequest::Trash { paths } => format!("Moving {} to Trash", what(paths)),
            OpRequest::Delete { paths } => format!("Deleting {}", what(paths)),
            OpRequest::Rename { items } => {
                let p: Vec<PathBuf> = items.iter().map(|(p, _)| p.clone()).collect();
                format!("Renaming {}", what(&p))
            }
            OpRequest::CreateDir { path } => format!("Creating folder “{}”", display_name(path)),
            OpRequest::CreateFile { path } => format!("Creating “{}”", display_name(path)),
            OpRequest::FromTemplate { template, .. } => {
                format!("Creating “{}”", display_name(template))
            }
            OpRequest::Extract { archives, .. } => extracting(archives),
            OpRequest::Convert { jobs } => match jobs.as_slice() {
                [one] => format!("Converting “{}”", display_name(&one.source)),
                many => format!("Converting {} files", many.len()),
            },
            OpRequest::Compress { sources, dest, .. } => {
                format!("Compressing {} to “{}”", what(sources), display_name(dest))
            }
        },
        Task::RenameBack(pairs) => {
            let p: Vec<PathBuf> = pairs.iter().map(|(c, _)| c.clone()).collect();
            format!("Renaming {}", what(&p))
        }
        Task::MoveBack(pairs, folders) => {
            let folders = folders.iter().filter(|_| pairs.is_empty());
            let folders = folders.map(|f| f.path.clone());
            let p: Vec<PathBuf> = pairs
                .iter()
                .map(|(c, _)| c.clone())
                .chain(folders)
                .collect();
            format!("Moving {} back", what(&p))
        }
        Task::RestoreExact(refs) => {
            let p: Vec<PathBuf> = refs.iter().map(|r| r.original.clone()).collect();
            format!("Restoring {} from Trash", what(&p))
        }
        Task::UndoReplaced { replaced, .. } => {
            let p: Vec<PathBuf> = replaced.iter().map(|r| r.original.clone()).collect();
            format!("Restoring replaced {}", what(&p))
        }
        Task::EmptyTrash(_) => "Emptying the Trash".into(),
    };
    if undo { format!("Undo: {t}") } else { t }
}

// ---------------------------------------------------------------------------------------------
// Trash access. Tests use an in-process fake so they never touch the user's real trash (only the
// random test uses the real code, on drives of its own).

mod real_trash {
    use super::{TrashRef, io_msg};
    use std::path::Path;

    /// Never copies across drives (see `fs::trash::put`).
    pub fn delete(p: &Path) -> Result<(), String> {
        crate::fs::trash::put(p)
    }

    pub fn can_put(p: &Path) -> bool {
        crate::fs::trash::can_put(p)
    }

    pub fn list() -> Result<Vec<TrashRef>, String> {
        Ok(crate::fs::trash::records()?
            .into_iter()
            .map(|(info, original)| TrashRef {
                original,
                id: info.into(),
            })
            .collect())
    }

    /// Restore exactly this entry with a no-replace rename, so an existing item is never
    /// replaced and a failure leaves nothing behind (see `fs::trash::restore_entry`).
    pub fn restore(item: &TrashRef) -> Result<(), String> {
        let info = Path::new(&item.id);
        let (Some(root), Some(stem)) = (info.parent().and_then(Path::parent), info.file_stem())
        else {
            return Err("Invalid Trash entry".into());
        };
        crate::fs::trash::restore_entry(&root.join("files").join(stem), info, &item.original)
            .map_err(|e| io_msg(&e))
    }
}

#[cfg(not(test))]
use real_trash as trash_bk;
#[cfg(test)]
use tests::test_trash as trash_bk;

/// The path an item is recorded under in the trash (canonical parent + name).
fn trash_path_of(p: &Path) -> PathBuf {
    match (p.parent(), p.file_name()) {
        (Some(par), Some(n)) => fs::canonicalize(if par.as_os_str().is_empty() {
            Path::new(".")
        } else {
            par
        })
        .map(|c| c.join(n))
        .unwrap_or_else(|_| p.to_path_buf()),
        _ => p.to_path_buf(),
    }
}

fn trash_ids(items: &[TrashRef]) -> HashSet<OsString> {
    items.iter().map(|it| it.id.clone()).collect()
}

/// For each of `originals`, the id of the single trash entry that is new since `before` (by
/// entry id) and was trashed from exactly that path. `None` when there is no such entry or
/// more than one (e.g. another program trashed an item of the same name concurrently): then
/// we cannot know which one is ours, and guessing could restore someone else's item.
fn match_new_entries(
    before: &HashSet<OsString>,
    after: &[TrashRef],
    originals: &[PathBuf],
) -> Vec<Option<OsString>> {
    originals
        .iter()
        .map(|orig| {
            let mut found = after
                .iter()
                .filter(|it| !before.contains(&it.id) && it.original == *orig);
            match (found.next(), found.next()) {
                (Some(it), None) => Some(it.id.clone()),
                _ => None,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Worker

/// Outcome of placing one item: `complete` = the whole item arrived at its destination.
struct Placed {
    complete: bool,
    at: Option<PathBuf>,
}

impl Placed {
    fn failed() -> Placed {
        Placed {
            complete: false,
            at: None,
        }
    }
}

/// One entry a copy created, with the identity of the source object it was copied from
/// (taken when it was read). Recorded parents first, so reverse order is bottom-up.
struct Copied {
    /// Path relative to the copy root ("" = the root itself).
    rel: PathBuf,
    src: Ident,
    /// How much was written into it, if it is a file.
    size: u64,
    /// What was made there, once it was finished (a folder: once it was there). None if it isn't
    /// there any more, or can't be told from what is.
    made: Option<fs::Metadata>,
    kind: fs::FileType,
    /// Metadata (permissions/timestamps) could not be preserved: a move must keep the source.
    keep: bool,
}

#[derive(Default)]
struct Manifest {
    entries: Vec<Copied>,
    /// Identity of the folder created for the copy, if the source is one. Without it a failed
    /// copy isn't cleaned up.
    folder: Option<(u64, u64)>,
    /// The drive that the copy is on.
    drive: Drive,
}

impl Manifest {
    /// Is what is there `now` still what was made for the entry `e`, and whole? Where the drive can't
    /// tell the first, the size has to do.
    fn is_there(&self, e: &Copied, now: &fs::Metadata) -> bool {
        let is_whole = now.file_type() == e.kind && (!now.is_file() || now.len() == e.size);
        let is_same = |made| self.drive.is_same(made, now);
        is_whole && (self.drive == Drive::ByName || e.made.as_ref().is_some_and(is_same))
    }
}

struct CopyOut {
    /// Everything under the source was copied.
    complete: bool,
    /// This job created the destination root (exclusive create succeeded). Only then may it
    /// be reported as created, recorded for undo, or cleaned up.
    created_root: bool,
    man: Manifest,
}

/// Result of putting a staged item in place of an existing destination.
#[derive(PartialEq)]
enum Swap {
    /// The destination had disappeared meanwhile; nothing was replaced.
    Fresh,
    /// The old destination is in the Trash and recorded for undo.
    Recoverable,
    /// The old destination could not be preserved (agreed to beforehand, or reported).
    Lost,
}

/// `root` joined with `rel`, where an empty `rel` means `root` itself (`join("")` would add a
/// trailing slash, which makes `lstat` of a file fail with ENOTDIR).
pub(super) fn at(root: &Path, rel: &Path) -> PathBuf {
    if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    }
}

/// Items by path and by identity (on a drive that ignores upper and lower case, one item answers
/// to several paths).
#[derive(Default)]
struct Items {
    paths: HashSet<PathBuf>,
    ids: HashSet<(u64, u64)>,
}

impl Items {
    fn add(&mut self, p: &Path) {
        self.paths.insert(p.to_path_buf());
        if let Ok(m) = fs::symlink_metadata(p) {
            self.ids.insert((m.dev(), m.ino()));
        }
    }

    fn has(&self, p: &Path) -> bool {
        self.paths.contains(p)
            || fs::symlink_metadata(p).is_ok_and(|m| self.ids.contains(&(m.dev(), m.ino())))
    }
}

struct Runner<'a> {
    shared: &'a Shared,
    ctx: &'a egui::Context,
    cancel: Arc<AtomicBool>,
    decisions: Receiver<(ConflictChoice, bool)>,
    st: JobStatus,
    last_flush: Instant,
    /// The choice for all remaining conflicts, and whether it was made knowing that the
    /// existing item is deleted for good (`Conflict::permanent`).
    apply_all: Option<(ConflictChoice, bool)>,
    /// What this job has put at its destination, and existing folders it added something to.
    placed: Items,
    merged: Items,
    /// The folders whose contents are being merged into others or moved back by Undo, each in the
    /// one before.
    open: Vec<OpenFolder>,
    record_undo: bool,
    selected: Selection,
    touched: Vec<PathBuf>,
    created: Vec<PathBuf>,
    undo_created: Vec<(PathBuf, Ident)>,
    undo_moves: Vec<(PathBuf, PathBuf)>,
    /// The old paths of those that are still there in part. What belongs to them stays with that.
    moved_in_part: HashMap<PathBuf, Ident>,
    undo_folders: Vec<GoneFolder>,
    undo_renames: Vec<(PathBuf, PathBuf)>,
    /// Non-move path remappings `(new, old)` (e.g. replacement conversions changing extension).
    remapped: Vec<(PathBuf, PathBuf)>,
    /// Old destinations that an overwrite moved to the trash.
    undo_replaced: Vec<TrashRef>,
    trashed: Vec<TrashRef>,
    /// Anything at all was changed on disk (for Failed vs Partial).
    progressed: bool,
    /// Sources whose bytes are already part of `total_bytes`.
    counted: Vec<PathBuf>,
    /// How much longer the longest path in one of them is than that of the source itself.
    longest: usize,
    /// What `can_rename` found for a folder, for files and for folders in it.
    renames: HashMap<(PathBuf, bool), bool>,
    last_look: ident::LastLook,
    /// Whether a finished copy didn't get its name, although it was tried for a while.
    refused: bool,
    /// fsync every copied file (copies that are the first half of a cross-device move).
    durable: bool,
    buf: Vec<u8>,
}

impl<'a> Runner<'a> {
    fn new(job: &Job, shared: &'a Shared, ctx: &'a egui::Context, st: JobStatus) -> Runner<'a> {
        Runner {
            shared,
            ctx,
            cancel: job.cancel.clone(),
            decisions: job.decisions.clone(),
            st,
            last_flush: Instant::now(),
            apply_all: None,
            placed: Items::default(),
            merged: Items::default(),
            open: Vec::new(),
            record_undo: job.record_undo,
            selected: Selection::new(),
            touched: Vec::new(),
            created: Vec::new(),
            undo_created: Vec::new(),
            undo_moves: Vec::new(),
            moved_in_part: HashMap::new(),
            undo_folders: Vec::new(),
            undo_renames: Vec::new(),
            remapped: Vec::new(),
            undo_replaced: Vec::new(),
            trashed: Vec::new(),
            progressed: false,
            counted: Vec::new(),
            longest: 0,
            renames: HashMap::new(),
            last_look: Default::default(),
            refused: false,
            durable: false,
            buf: Vec::new(),
        }
    }

    fn run(job: Job, shared: &'a Shared, ctx: &'a egui::Context, events: &Sender<OpEvent>) {
        let Some(st) = shared
            .lock()
            .iter()
            .find(|s| s.status.id == job.id)
            .map(|s| s.status.clone())
        else {
            return;
        };
        let mut r = Runner::new(&job, shared, ctx, st);
        let fatal = match r.await_drives(&job) {
            Ok(()) => r.execute(&job.task),
            Err(why) => why,
        };
        devices::settle();
        let state = r.final_state(fatal);
        let undo = if job.record_undo {
            r.undo_record(&job.task)
        } else {
            None
        };
        r.st.state = state.clone();
        r.st.current.clear();
        {
            let mut jobs = shared.lock();
            if let Some(s) = jobs.iter_mut().find(|s| s.status.id == job.id) {
                s.status = r.st.clone();
                s.finished_at = Some(Instant::now());
            }
        }
        let mut touched = Vec::new();
        for d in r.touched.drain(..) {
            if !touched.contains(&d) {
                touched.push(d);
            }
        }
        let mut created = Vec::new();
        for c in r.created.drain(..) {
            if !created.contains(&c) {
                created.push(c);
            }
        }
        let _ = events.send(OpEvent::Finished {
            id: job.id,
            state,
            touched_dirs: touched,
            created,
            remapped: r
                .undo_moves
                .into_iter()
                .filter(|(_, old)| !r.moved_in_part.contains_key(old))
                .chain(r.undo_renames)
                .chain(r.remapped)
                .collect(),
            undo,
        });
        crate::ui::wake::request(ctx);
    }

    fn canceled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// Wait until the drives the job needs have answered. One that is gone would otherwise block
    /// this thread, and with it every other job, until it comes back. `Err` if the job must not
    /// run: with the reason, unless the user cancels.
    fn await_drives(&mut self, job: &Job) -> Result<(), Option<String>> {
        let selected = job.selected.0.clone();
        let dest = destination(&job.task).map(Path::to_path_buf);
        let (answered, answer) = bounded(1);
        std::thread::spawn(move || {
            let selection = selected.wait().clone();
            let folders: HashSet<&Path> = selection.keys().filter_map(|p| p.parent()).collect();
            for folder in folders.into_iter().chain(dest.as_deref()) {
                // asks the drive in any case, unlike what the system remembers about its files
                let _ = statvfs(folder);
            }
            answered.send(selection)
        });
        while !self.canceled() {
            match answer.recv_timeout(Duration::from_millis(50)) {
                Err(RecvTimeoutError::Timeout) if self.st.current.is_empty() => {
                    self.st.current = "Waiting for the drive to answer".into();
                    self.flush(true);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Ok(selection) => {
                    self.selected = selection;
                    self.st.current.clear();
                    return Ok(());
                }
                // Without these nothing would notice that another file has taken a name.
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(Some("The files could not be examined".into()));
                }
            }
        }
        Err(None)
    }

    fn flush(&mut self, force: bool) {
        if !force && self.last_flush.elapsed() < FLUSH_INTERVAL {
            return;
        }
        self.last_flush = Instant::now();
        {
            let mut jobs = self.shared.lock();
            if let Some(s) = jobs.iter_mut().find(|s| s.status.id == self.st.id) {
                s.status = self.st.clone();
            }
        }
        crate::ui::wake::request(self.ctx);
    }

    fn set_state(&mut self, s: JobState) {
        self.st.state = s;
        self.flush(true);
    }

    fn set_current(&mut self, p: &Path) {
        self.st.current = display_name(p);
        self.flush(false);
    }

    /// The path of `p` for the user and for Undo: what is in an open folder is only reached through
    /// its handle.
    fn named(&self, p: &Path) -> PathBuf {
        OpenFolder::named(&self.open, p)
    }

    fn err(&mut self, p: &Path, msg: impl Into<String>) {
        self.st.errors.push((self.named(p), msg.into()));
        self.flush(false);
    }

    fn io_err(&mut self, p: &Path, e: &io::Error) {
        self.err(p, io_msg(e));
    }

    fn skip(&mut self, p: &Path) {
        self.st.skipped.push(self.named(p));
        self.flush(false);
    }

    fn touch(&mut self, dir: Option<&Path>) {
        if let Some(d) = dir
            && !d.as_os_str().is_empty()
        {
            self.touched.push(d.to_path_buf());
        }
    }

    fn item_done(&mut self) {
        self.st.done_items += 1;
        self.flush(false);
    }

    /// Is `p` still the object the user selected? Only paths captured at submit time are
    /// checked. `strict` additionally requires unchanged content (mtime + size) for
    /// non-directories; it is used before mutating the item. Reports and returns false on
    /// mismatch. A selected item that has since vanished passes: the operation itself then
    /// reports "No such file or folder".
    fn verify(&mut self, p: &Path, strict: bool) -> bool {
        self.verify_as(p, fs::symlink_metadata(p).ok(), strict, None)
    }

    /// [`Self::verify`] for what was found at `p` by now. An item in a folder that is merged was not
    /// selected itself; it still has to be the one that was `seen` before the user was asked.
    fn verify_as(
        &mut self,
        p: &Path,
        now: Option<fs::Metadata>,
        strict: bool,
        seen: Option<Ident>,
    ) -> bool {
        let selected = self.selected.get(&self.named(p)).copied();
        let strict = strict && selected.is_some();
        let Some(expected) = selected.or(seen.map(Some)) else {
            return true;
        };
        let ok = match (expected, &now) {
            (Some(e), Some(m)) => {
                if strict {
                    e.unchanged(m)
                } else {
                    e.same_object(m)
                }
            }
            (None, Some(_)) => false, // appeared after the user acted
            (_, None) => true,
        };
        if !ok {
            self.err(
                p,
                if self.record_undo {
                    CHANGED_MSG
                } else {
                    CHANGED_UNDO_MSG
                },
            );
        }
        ok
    }

    /// Capture identity when an item is created, not when Undo is requested.
    /// Directories are compared by identity; their contents are trashed together.
    fn note_created(&mut self, path: &Path) {
        match Ident::lstat(path) {
            Ok(identity) => self.undo_created.push((path.to_path_buf(), identity)),
            Err(error) => self.err(
                path,
                format!(
                    "Created, but it could not be examined ({}); Undo will not remove it",
                    io_msg(&error)
                ),
            ),
        }
    }

    /// Remember the finished copy `out` for Undo, if that is what is at `path`.
    fn note_copy(&mut self, path: &Path, out: &CopyOut) {
        #[cfg(test)]
        tests::meanwhile(path, path);
        if let [root, ..] = &out.man.entries[..]
            && !ident::look_anew(path).is_ok_and(|now| out.man.is_there(root, &now))
        {
            let why =
                "Copied, but another program has changed or replaced it; Undo will not remove it";
            return self.err(path, why);
        }
        self.note_created(path);
    }

    fn final_state(&self, fatal: Option<String>) -> JobState {
        if let Some(msg) = fatal {
            return JobState::Failed(msg);
        }
        if self.canceled() {
            return JobState::Canceled;
        }
        if self.st.errors.is_empty() && self.st.skipped.is_empty() {
            return JobState::Completed;
        }
        if !self.progressed
            && let Some((p, m)) = self.st.errors.first()
        {
            return JobState::Failed(format!("{}: {m}", display_name(p)));
        }
        JobState::Partial
    }

    fn undo_record(&self, task: &Task) -> Option<UndoRecord> {
        let in_part = || {
            let known = |(now, old): &(PathBuf, PathBuf)| {
                Some((now.clone(), *self.moved_in_part.get(old)?))
            };
            self.undo_moves.iter().filter_map(known).collect()
        };
        let replaced = || UndoRecord::Replaced {
            moves: self.undo_moves.clone(),
            folders: self.undo_folders.clone(),
            in_part: in_part(),
            created: self.undo_created.clone(),
            replaced: self.undo_replaced.clone(),
            remapped: self.remapped.clone(),
        };
        let rec = match task {
            Task::Req(OpRequest::Copy { .. })
            | Task::Req(OpRequest::Link { .. })
            | Task::Req(OpRequest::Duplicate { .. })
            | Task::Req(OpRequest::CreateDir { .. })
            | Task::Req(OpRequest::CreateFile { .. })
            | Task::Req(OpRequest::FromTemplate { .. })
            | Task::Req(OpRequest::Extract { .. })
            | Task::Req(OpRequest::Convert { .. })
            | Task::Req(OpRequest::Compress { .. }) => {
                if self.undo_replaced.is_empty() {
                    UndoRecord::Created(self.undo_created.clone())
                } else {
                    replaced()
                }
            }
            Task::Req(OpRequest::Move { .. }) | Task::MoveBack(..) => {
                if self.undo_replaced.is_empty() {
                    UndoRecord::Moves {
                        moves: self.undo_moves.clone(),
                        folders: self.undo_folders.clone(),
                        in_part: in_part(),
                    }
                } else {
                    replaced()
                }
            }
            Task::Req(OpRequest::Rename { .. }) | Task::RenameBack(_) => {
                UndoRecord::Renames(self.undo_renames.clone())
            }
            Task::Req(OpRequest::Trash { .. }) => UndoRecord::TrashEntries(self.trashed.clone()),
            Task::Req(OpRequest::Delete { .. })
            | Task::RestoreExact(_)
            | Task::EmptyTrash(_)
            | Task::UndoReplaced { .. } => {
                return None;
            }
        };
        let empty = match &rec {
            UndoRecord::Renames(v) => v.is_empty(),
            UndoRecord::Moves { moves, folders, .. } => moves.is_empty() && folders.is_empty(),
            UndoRecord::Created(v) => v.is_empty(),
            UndoRecord::TrashEntries(v) => v.is_empty(),
            UndoRecord::Replaced {
                moves,
                created,
                replaced,
                ..
            } => moves.is_empty() && created.is_empty() && replaced.is_empty(),
        };
        (!empty).then_some(rec)
    }

    /// Run the task. Returns `Some(msg)` for a job-level failure (nothing attempted).
    fn execute(&mut self, task: &Task) -> Option<String> {
        match task.clone() {
            Task::Req(OpRequest::Copy { sources, dest_dir }) => {
                self.transfer_all(&sources, &dest_dir, false)
            }
            Task::Req(OpRequest::Move { sources, dest_dir }) => {
                self.transfer_all(&sources, &dest_dir, true)
            }
            Task::Req(OpRequest::Link { sources, dest_dir }) => self.link_all(&sources, &dest_dir),
            Task::Req(OpRequest::Duplicate { sources }) => {
                self.duplicate_all(&sources);
                None
            }
            Task::Req(OpRequest::Trash { paths }) => {
                self.trash_all(&paths);
                None
            }
            Task::Req(OpRequest::Delete { paths }) => {
                self.delete_all(&paths);
                None
            }
            Task::Req(OpRequest::Rename { items }) => {
                self.rename_all(&items);
                None
            }
            Task::RenameBack(pairs) => {
                let targets: Vec<(PathBuf, Result<PathBuf, String>)> = pairs
                    .into_iter()
                    .map(|(cur, orig)| (cur, Ok(orig)))
                    .collect();
                self.rename_to(&targets);
                None
            }
            Task::Req(OpRequest::CreateDir { path }) => self.create(&path, true),
            Task::Req(OpRequest::CreateFile { path }) => self.create(&path, false),
            Task::Req(OpRequest::FromTemplate { template, dest_dir }) => {
                self.st.total_items = 1;
                self.set_state(JobState::Running);
                self.touch(Some(&dest_dir));
                match templates::instantiate(&template, &dest_dir) {
                    Ok(p) => {
                        self.progressed = true;
                        self.created.push(p.clone());
                        self.note_created(&p);
                    }
                    Err(e) => {
                        return Some(format!(
                            "Could not create “{}”: {}",
                            display_name(&template),
                            io_msg(&e)
                        ));
                    }
                }
                self.item_done();
                None
            }
            Task::Req(OpRequest::Extract { archives, dest_dir }) => {
                self.extract_all(&archives, &dest_dir)
            }
            Task::Req(OpRequest::Convert { jobs }) => {
                self.convert(&jobs);
                None
            }
            Task::Req(OpRequest::Compress {
                sources,
                dest,
                format,
            }) => self.compress(&sources, &dest, format),
            Task::MoveBack(pairs, folders) => {
                self.move_back(&pairs, &folders);
                None
            }
            Task::RestoreExact(refs) => {
                self.restore_exact(&refs);
                None
            }
            Task::EmptyTrash(contents) => match contents.wait() {
                Ok((items, unknown)) => {
                    self.empty_trash(items);
                    for why in unknown {
                        self.err(Path::new("Trash"), why);
                    }
                    None
                }
                Err(why) => Some(why.clone()),
            },
            Task::UndoReplaced {
                moves,
                folders,
                created,
                replaced,
                remapped,
            } => {
                // vacate the destinations first, then bring the replaced items back
                self.move_back(&moves, &folders);
                if !created.is_empty() && !self.canceled() {
                    self.trash_all(&created);
                }
                if !self.canceled() {
                    let rev: Vec<TrashRef> = replaced.into_iter().rev().collect();
                    self.restore_exact(&rev);
                }
                for (new, old) in remapped {
                    if !exists_nofollow(&new) && exists_nofollow(&old) {
                        self.remapped.push((old, new));
                    }
                }
                None
            }
        }
    }

    // ----- conflicts ---------------------------------------------------------------------

    /// Ask (or reuse "apply to all") how to resolve a conflict. Blocks the worker.
    fn ask(&mut self, c: Conflict) -> ConflictChoice {
        let valid =
            |ch: ConflictChoice| ch != ConflictChoice::Merge || (c.source_is_dir && c.dest_is_dir);
        // "Overwrite all" chosen for items that go to the Trash does not cover one that cannot
        if let Some((ch, _)) = self.apply_all.filter(|&(ch, permanent)| {
            valid(ch) && (ch != ConflictChoice::Overwrite || !c.permanent || permanent)
        }) {
            return ch;
        }
        if self.canceled() {
            return ConflictChoice::Cancel;
        }
        // discard stale messages (e.g. a resolve that raced with an earlier decision)
        while self.decisions.try_recv().is_ok() {}
        if self.canceled() {
            return ConflictChoice::Cancel;
        }
        self.set_state(JobState::AwaitingDecision(c.clone()));
        let choice = loop {
            match self.decisions.recv() {
                Ok((ch, all)) => {
                    if ch == ConflictChoice::Cancel || self.canceled() {
                        break ConflictChoice::Cancel;
                    }
                    if !valid(ch) {
                        continue; // Merge for non-folders: keep waiting for a valid answer
                    }
                    if all {
                        self.apply_all = Some((ch, c.permanent));
                    }
                    break ch;
                }
                Err(_) => break ConflictChoice::Cancel,
            }
        };
        if choice == ConflictChoice::Cancel {
            self.cancel.store(true, Ordering::SeqCst);
        }
        self.set_state(JobState::Running);
        choice
    }

    // ----- copy / move -------------------------------------------------------------------

    fn transfer_all(&mut self, sources: &[PathBuf], dest_dir: &Path, mv: bool) -> Option<String> {
        let dest_meta = match fs::metadata(dest_dir) {
            Ok(m) if m.is_dir() => m,
            Ok(_) => return Some(format!("“{}” is not a folder", display_name(dest_dir))),
            Err(_) => {
                return Some(format!(
                    "Destination folder “{}” does not exist",
                    dest_dir.display()
                ));
            }
        };
        let dest_id = (dest_meta.dev(), dest_meta.ino());
        self.touch(Some(dest_dir));
        self.st.total_items += sources.len() as u64;
        // preflight: totals (only bytes that will actually be copied)
        for s in sources {
            if self.canceled() {
                return None;
            }
            let same_dev = fs::symlink_metadata(s).ok().map(|m| m.dev()) == Some(dest_meta.dev());
            if !mv || !same_dev {
                let n = self.tree_size(s);
                self.st.total_bytes += n;
                self.counted.push(s.clone());
                self.flush(false);
            }
        }
        self.set_state(JobState::Running);
        for src in sources {
            if self.canceled() {
                break;
            }
            self.set_current(src);
            self.touch(src.parent());
            let lmeta = match fs::symlink_metadata(src) {
                Ok(m) => m,
                Err(e) => {
                    self.io_err(src, &e);
                    self.item_done();
                    continue;
                }
            };
            let Some(name) = src.file_name().map(|n| n.to_os_string()) else {
                self.err(src, "Cannot copy the root folder");
                self.item_done();
                continue;
            };
            // a move mutates the source: it must be exactly what was selected; a copy only
            // needs to be the same object
            if !self.verify(src, mv) {
                self.item_done();
                continue;
            }
            if lmeta.is_dir() {
                match ident::dir_is_ancestor_of((lmeta.dev(), lmeta.ino()), dest_dir) {
                    Ok(false) => {}
                    Ok(true) => {
                        self.err(
                            src,
                            format!(
                                "Cannot {} a folder into itself",
                                if mv { "move" } else { "copy" }
                            ),
                        );
                        self.item_done();
                        continue;
                    }
                    Err(e) => {
                        self.err(
                            src,
                            format!("Could not check the destination folder: {}", io_msg(&e)),
                        );
                        self.item_done();
                        continue;
                    }
                }
            }
            let parent = match src.parent() {
                Some(p) if !p.as_os_str().is_empty() => p,
                _ => Path::new("."),
            };
            let same_parent = fs::metadata(parent).is_ok_and(|m| (m.dev(), m.ino()) == dest_id);
            if same_parent {
                if mv {
                    // moving into the folder it already lives in: nothing to do
                    self.item_done();
                    continue;
                }
                self.copy_beside(src, dest_dir, &name, lmeta.is_dir());
                self.item_done();
                continue;
            }
            let placed = self.transfer(src, &dest_dir.join(&name), mv);
            if let Some(at) = placed.at {
                self.created.push(at);
            }
            self.item_done();
        }
        None
    }

    /// Copy `src` into the folder `dir` that it is in, as "name (copy)".
    fn copy_beside(&mut self, src: &Path, dir: &Path, name: &OsStr, is_dir: bool) {
        let name = name.to_string_lossy();
        let mut dst = copy_name(dir, &name, is_dir);
        let Some(tmp) = self.staging(src, &dst, false) else {
            return;
        };
        let out = self.copy_tree(src, &tmp, false);
        if !out.created_root {
            return;
        }
        let mut tries = 0;
        while tmp != dst
            && let Err(e) = self.name_copy(&tmp, &dst)
        {
            // (somebody else has just taken that name)
            if e.kind() != ErrorKind::AlreadyExists || tries == 10 {
                self.got_no_name(src, &dst, &e);
                return self.discard(&tmp, &out);
            }
            tries += 1;
            dst = copy_name(dir, &name, is_dir);
        }
        self.progressed = true;
        self.placed.add(&dst);
        self.note_copy(&dst, &out);
        self.created.push(dst);
    }

    /// Where `src` is copied to before the copy gets its name `dst`: to a hidden name beside it, as
    /// a copy that a crash cut off must not look like a whole one. If things can't get another name
    /// there, a copy is made at `dst` right away. (Not when moving: what is there of it is deleted if
    /// it doesn't get whole, and at `dst` others could have added something meanwhile. That can't be with
    /// a file, though, and some phones only rename one by copying it once more.)
    fn staging(&mut self, src: &Path, dst: &Path, mv: bool) -> Option<PathBuf> {
        if let Err(e) = fs::symlink_metadata(dst)
            && e.kind() != ErrorKind::NotFound
        {
            // (such as a name that is too long for this drive)
            self.io_err(src, &e);
            return None;
        }
        let dir = dst.parent().unwrap_or(Path::new("/"));
        let folder = fs::symlink_metadata(src).is_ok_and(|m| m.is_dir());
        let tmp = temp_name(dir, dst);
        // (with everything that is in a folder, as its paths get longer, too)
        let fits = |more| tmp.as_os_str().len() + more < libc::PATH_MAX as usize;
        let all_fit = || match folder {
            true => fits(self.longest) || fits(self.longest_in(src)),
            false => fits(0),
        };
        let in_place = !folder && devices::is_on_device(dir);
        Some(
            if mv && !in_place || all_fit() && self.can_rename(dir, folder) {
                tmp
            } else {
                dst.to_path_buf()
            },
        )
    }

    /// How much longer than the path of the folder `root` the longest one in it is.
    fn longest_in(&self, root: &Path) -> usize {
        let items = walkdir::WalkDir::new(root).into_iter().flatten();
        let items = items.take_while(|_| !self.canceled());
        items.map(|item| longer(&item, root)).max().unwrap_or(0)
    }

    /// Give the finished copy `tmp` its name. A Windows server refuses that while something, such
    /// as a virus scanner, has a file in it open. That mostly passes, and all would have to be
    /// copied again otherwise.
    fn name_copy(&mut self, tmp: &Path, dst: &Path) -> io::Result<()> {
        const LONGEST: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
        let started = Instant::now();
        loop {
            let named = rename_noreplace(tmp, dst);
            let refused = named.as_ref().is_err_and(|e| {
                let refusals = [libc::EACCES, libc::EPERM, libc::EBUSY, libc::ETXTBSY];
                e.raw_os_error().is_some_and(|e| refusals.contains(&e))
            });
            if !refused || self.canceled() || self.refused {
                return named;
            }
            // (no need to wait like that for each of many files)
            self.refused = started.elapsed() > LONGEST;
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Report that the finished copy of `src` is discarded, because it can't be called `dst`.
    fn got_no_name(&mut self, src: &Path, dst: &Path, e: &io::Error) {
        let (name, why) = (display_name(dst), io_msg(e));
        self.err(src, format!("The copy could not be named “{name}”: {why}"));
    }

    /// Can a new file or `folder` in `dir` get another name there, without a loss?
    fn can_rename(&mut self, dir: &Path, folder: bool) -> bool {
        let key = (dir.to_path_buf(), folder);
        if let Some(can) = self.renames.get(&key) {
            return *can;
        }
        let can = !names_matter(dir) && {
            let [from, to] = [(); 2].map(|()| temp_name(dir, Path::new("name")));
            let made = if folder {
                fs::create_dir(&from)
            } else {
                File::create_new(&from).map(drop)
            };
            if made.is_err() {
                // Copying will say why, unless the drive only refuses hidden names. (It is tried
                // again for the next item: a drive that is full now can have space by then.)
                return false;
            }
            let (made, drive) = (fs::symlink_metadata(&from), Drive::of(dir));
            #[cfg(test)]
            tests::meanwhile(&from, &from);
            let renamed = rename_noreplace(&from, &to).is_ok();
            let can = renamed && !exists_nofollow(&from);
            // (another program can have put something else there)
            let is_ours = |at: &PathBuf| {
                let (Ok(made), Ok(now)) = (&made, fs::symlink_metadata(at)) else {
                    return false;
                };
                let is_same = drive != Drive::Exact || Ident::of(made).same_object(&now);
                is_same && made.file_type() == now.file_type() && (folder || now.len() == 0)
            };
            for at in [from, to].into_iter().filter(is_ours) {
                let _ = if folder {
                    fs::remove_dir(at)
                } else {
                    fs::remove_file(at)
                };
            }
            can
        };
        self.renames.insert(key, can);
        can
    }

    /// Remove a copy that got no name, as far as it was made.
    fn discard(&mut self, tmp: &Path, out: &CopyOut) {
        // (from now on, others can have something under a name like that)
        if !made_up_names().remove(tmp) && is_temp_name(tmp) {
            return self.err(
                tmp,
                "It was left there, as it can be from another program by now",
            );
        }
        if out.created_root
            && let Err(e) = remove_staging(tmp, out)
        {
            self.err(
                tmp,
                format!("The incomplete copy could not be removed: {}", io_msg(&e)),
            );
        }
    }

    /// Bytes of regular files under `p` (symlinks not followed). Notes the longest path as well.
    fn tree_size(&mut self, p: &Path) -> u64 {
        let mut total = 0;
        for e in walkdir::WalkDir::new(p)
            .follow_links(false)
            .into_iter()
            .flatten()
        {
            if self.canceled() {
                break;
            }
            self.longest = self.longest.max(longer(&e, p));
            if e.file_type().is_file() {
                total += e.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
        total
    }

    /// Move/copy `src` to `dst`, resolving a name conflict if `dst` exists.
    fn transfer(&mut self, src: &Path, dst: &Path, mv: bool) -> Placed {
        let Ok(smeta) = fs::symlink_metadata(src) else {
            self.err(src, "No such file or folder");
            return Placed::failed();
        };
        let Ok(dmeta) = fs::symlink_metadata(dst) else {
            // (or it is there, with another way of writing the same name)
            if let Some(there) = devices::taken_by(dst) {
                return self.transfer(src, &there, mv);
            }
            let new = self.place_new(src, dst, mv);
            return self.remember(new);
        };
        if smeta.dev() == dmeta.dev() && smeta.ino() == dmeta.ino() {
            self.err(src, "Source and destination are the same item");
            return Placed::failed();
        }
        let seen = Ident::of(&smeta);
        let c = Conflict {
            source: self.named(src),
            dest: self.named(dst),
            source_is_dir: smeta.is_dir(),
            dest_is_dir: dmeta.is_dir(),
            permanent: !trash_bk::can_put(dst),
        };
        let permanent = c.permanent;
        let choice = if self.is_ours(dst) {
            // Several selected items have the same name. "Overwrite" is about what was there
            // before; it must not cost the user what this job has just put there.
            match self.apply_all {
                Some((ConflictChoice::Skip, _)) => ConflictChoice::Skip,
                Some((ConflictChoice::Merge, _)) if c.source_is_dir && c.dest_is_dir => {
                    ConflictChoice::Merge
                }
                _ => ConflictChoice::KeepBoth,
            }
        } else {
            self.ask(c)
        };
        // the decision may have taken long: the source must still be what the user acted on
        // (`merge` looks at the folder that it has opened)
        let acts = matches!(choice, ConflictChoice::KeepBoth | ConflictChoice::Overwrite);
        if acts && !self.verify_as(src, fs::symlink_metadata(src).ok(), mv, Some(seen)) {
            return Placed::failed();
        }
        match choice {
            ConflictChoice::Cancel => Placed::failed(),
            ConflictChoice::Skip => {
                self.skip(src);
                Placed::failed()
            }
            ConflictChoice::KeepBoth => {
                let parent = dst.parent().unwrap_or(Path::new("/"));
                let name = dst
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let alt = if smeta.is_dir() {
                    unique_dir_name(parent, &name)
                } else {
                    templates::unique_name(parent, &name)
                };
                let new = self.place_new(src, &alt, mv);
                self.remember(new)
            }
            ConflictChoice::Merge => self.merge(src, dst, mv, seen),
            ConflictChoice::Overwrite => {
                // replacing a folder that contains the source would destroy the source too
                if dmeta.is_dir() {
                    let src_parent = src
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or(Path::new("."));
                    match ident::dir_is_ancestor_of((dmeta.dev(), dmeta.ino()), src_parent) {
                        Ok(false) => {}
                        Ok(true) => {
                            self.err(src, "Cannot replace a folder that contains the item itself");
                            return Placed::failed();
                        }
                        Err(e) => {
                            self.err(
                                src,
                                format!(
                                    "Could not check the folder to be replaced: {}",
                                    io_msg(&e)
                                ),
                            );
                            return Placed::failed();
                        }
                    }
                }
                let new = self.replace(src, dst, mv, &dmeta, permanent);
                self.remember(new)
            }
        }
    }

    fn remember(&mut self, new: Placed) -> Placed {
        if let Some(at) = &new.at {
            self.placed.add(at);
        }
        new
    }

    /// Would replacing `dst` lose something this job put there?
    fn is_ours(&self, dst: &Path) -> bool {
        self.merged.has(dst) || dst.ancestors().any(|p| self.placed.has(p))
    }

    /// Place `src` at the free path `dst`.
    fn place_new(&mut self, src: &Path, dst: &Path, mv: bool) -> Placed {
        if mv {
            match rename_noreplace(src, dst) {
                Ok(()) => {
                    self.progressed = true;
                    self.undo_moves.push((dst.to_path_buf(), self.named(src)));
                    return Placed {
                        complete: true,
                        at: Some(dst.to_path_buf()),
                    };
                }
                Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {}
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    return self.transfer_again(src, dst, mv);
                }
                Err(e) => {
                    self.io_err(src, &e);
                    return Placed::failed();
                }
            }
            self.count_uncounted(src);
        }
        // Something is moved to another drive by copying it (durably). Only once the copy is in
        // place, what was verifiably copied is removed.
        let Some(tmp) = self.staging(src, dst, mv) else {
            return Placed::failed();
        };
        let out = self.copy_tree(src, &tmp, mv);
        // A copy stays as far as it got. When moving, the source stays instead, untouched.
        if !out.created_root || mv && !out.complete {
            self.discard(&tmp, &out);
            return Placed::failed();
        }
        if tmp != dst
            && let Err(e) = self.name_copy(&tmp, dst)
        {
            self.discard(&tmp, &out);
            if e.kind() == ErrorKind::AlreadyExists && !self.canceled() {
                return self.transfer_again(src, dst, mv);
            }
            self.got_no_name(src, dst, &e);
            return Placed::failed();
        }
        self.progressed = true;
        let at = Some(dst.to_path_buf());
        if !mv {
            self.note_copy(dst, &out);
            return Placed {
                complete: out.complete,
                at,
            };
        }
        let named = ident::look_anew(dst).ok();
        let complete = self.finish_move(src, &out.man, dst);
        self.note_move(src, dst, &out.man, named, complete);
        Placed { complete, at }
    }

    /// `src` was moved to `dst` by copying it. Both places have a part of it if some of the original could
    /// not be removed (`!complete`). Undo leaves it as it is then, but has to know about it to say so. If the
    /// rest of the original is gone by then, it only moves back what the job has put there. `named` is what
    /// was there when it had just got its name: not every drive can tell later on what the job has made.
    fn note_move(
        &mut self,
        src: &Path,
        dst: &Path,
        man: &Manifest,
        named: Option<fs::Metadata>,
        complete: bool,
    ) {
        let old = self.named(src);
        if !complete {
            let is_ours = |now: &fs::Metadata| {
                let root = man.entries.first();
                let is_named = named.is_some_and(|named| match man.drive {
                    Drive::ByName => Ident::of(&named).unchanged(now),
                    // (the date can get rounded meanwhile)
                    _ => Ident::of(&named).same_object(now),
                });
                root.is_some_and(|root| man.is_there(root, now))
                    && (is_named || man.drive == Drive::Exact)
            };
            let now = ident::look_anew(dst).ok().filter(is_ours);
            // (Undo leaves everything alone that isn't known to be ours)
            let now = now.map_or(Ident::NONE, |now| Ident::of(&now));
            self.moved_in_part.insert(old.clone(), now);
        }
        self.undo_moves.push((dst.to_path_buf(), old));
    }

    /// An item appeared at `dst` since we looked: go through conflict resolution again.
    fn transfer_again(&mut self, src: &Path, dst: &Path, mv: bool) -> Placed {
        // A server keeps the name of a deleted file while somebody still has the file open, but
        // shows nothing there. That can last, and every try could mean to copy everything again.
        let is_there = || exists_nofollow(dst) || devices::taken_by(dst).is_some();
        let started = Instant::now();
        while !is_there() {
            let is_free = devices::is_free(dst);
            // (for a second, the system still remembers that nothing was there on a phone)
            if is_free || started.elapsed().as_millis() > 1500 {
                let name = display_name(dst);
                let why = match is_free {
                    true => "it was deleted, but seems to be open somewhere",
                    false => "something has it that can't be read",
                };
                self.err(src, format!("“{name}” cannot be used as the name: {why}"));
                return Placed::failed();
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        self.transfer(src, dst, mv)
    }

    /// Add `src`'s bytes to the total unless the preflight already counted it (moves only
    /// count sources on another device up front; an unexpected EXDEV — bind mounts,
    /// subvolumes — or an overwrite that must copy adds them here).
    fn count_uncounted(&mut self, src: &Path) {
        let name = self.named(src);
        if !self.counted.iter().any(|c| name.starts_with(c)) {
            let n = self.tree_size(src);
            self.st.total_bytes += n;
            self.counted.push(name);
        }
    }

    /// Merge folder `src`, which was `seen` there, into existing folder `dst` (children may conflict in
    /// turn).
    fn merge(&mut self, src: &Path, dst: &Path, mv: bool, seen: Ident) -> Placed {
        // Someone who may change the folder around it can put another one in its place, so what is in
        // it is only reached through its handle.
        let opened = open_dir(src).and_then(|dir| {
            let from = ident::open_path(&dir);
            let inside = fs::read_dir(&from)?;
            Ok((dir, from, inside))
        });
        let (dir, from, rd) = match opened {
            Ok(opened) => opened,
            Err(e) => {
                self.io_err(src, &e);
                return Placed::failed();
            }
        };
        if !self.verify_as(src, dir.metadata().ok(), mv, Some(seen)) {
            return Placed::failed();
        }
        self.merged.add(dst);
        let mut complete = true;
        let mut names = Vec::new();
        for e in rd {
            match e {
                Ok(e) => names.push(e.file_name()),
                Err(e) => {
                    // an unreadable entry is not merged: never treat the folder as done
                    self.io_err(src, &e);
                    complete = false;
                }
            }
        }
        names.sort();
        let path = self.named(src);
        self.open.push(OpenFolder { path, dir });
        let before = (self.undo_moves.len(), self.undo_folders.len());
        for n in names {
            if self.canceled() {
                complete = false;
                break;
            }
            let p = self.transfer(&from.join(&n), &dst.join(&n), mv);
            complete &= p.complete;
        }
        let merged = self.open.pop();
        if let Some(OpenFolder { dir, .. }) = merged.filter(|_| mv) {
            let access = ident::Access::of(&dir).unwrap_or_else(|_| ident::Access::private());
            let which = |m: fs::Metadata| (Ident::of(&m), m.uid(), m.created().ok());
            let mut kept = dir.metadata().ok().map(which);
            // Only an empty folder is removed: anything that arrived meanwhile keeps it. Another
            // folder that has its name by now stays.
            let is_there = || is_at(&dir, src);
            let removed = if complete && is_there() {
                fs::remove_dir(src)
            } else {
                Ok(())
            };
            match removed {
                _ if !complete => {}
                Err(e) if is_there() => {
                    let why = if is_not_empty(&e) {
                        "Folder kept: it contains items added after the move started".to_string()
                    } else {
                        let why = io_msg(&e);
                        format!("Merged, but the original folder could not be removed: {why}")
                    };
                    self.err(src, why);
                }
                _ => {
                    self.progressed = true;
                    kept = None;
                }
            }
            // (what was moved out of it must not get into another one, either)
            if kept.is_none() || (self.undo_moves.len(), self.undo_folders.len()) != before {
                self.undo_folders.push(GoneFolder {
                    path: self.named(src),
                    access,
                    kept,
                    after: self.undo_moves.len(),
                });
            }
        }
        Placed {
            complete,
            at: Some(dst.to_path_buf()),
        }
    }

    /// Overwrite `dst` (whose metadata the user saw in the conflict: `dmeta`) with `src`. The
    /// incoming item is staged next to `dst` first, so the old item is only moved away once
    /// its replacement is fully in place. `permanent`: the user was told that it is deleted
    /// for good.
    fn replace(
        &mut self,
        src: &Path,
        dst: &Path,
        mv: bool,
        dmeta: &fs::Metadata,
        permanent: bool,
    ) -> Placed {
        let parent = dst.parent().unwrap_or(Path::new("/")).to_path_buf();
        let old = Ident::of(dmeta);
        if mv {
            let tmp = temp_name(&parent, dst);
            match rename_noreplace(src, &tmp) {
                Ok(()) => {
                    return match self.swap_in(&tmp, dst, &old, permanent) {
                        Ok(_) => {
                            self.progressed = true;
                            self.undo_moves.push((dst.to_path_buf(), self.named(src)));
                            Placed {
                                complete: true,
                                at: Some(dst.to_path_buf()),
                            }
                        }
                        Err(e) => {
                            let mut msg = io_msg(&e);
                            if rename_noreplace(&tmp, src).is_err() {
                                let at = show_again(&tmp, dst);
                                self.placed.add(&at); // (the next item can have this name)
                                let at = self.named(&at);
                                msg = format!("{msg} (left as “{}”)", at.display());
                            }
                            self.err(src, msg);
                            Placed::failed()
                        }
                    };
                }
                Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {}
                Err(e) => {
                    self.io_err(src, &e);
                    return Placed::failed();
                }
            }
        }
        // stage a full copy next to the destination
        let tmp = temp_name(&parent, dst);
        if mv {
            self.count_uncounted(src);
        }
        let out = self.copy_tree(src, &tmp, mv);
        if !out.complete {
            self.discard(&tmp, &out);
            return Placed::failed();
        }
        let swap = match self.swap_in(&tmp, dst, &old, permanent) {
            Ok(s) => s,
            Err(e) => {
                self.discard(&tmp, &out);
                self.io_err(src, &e);
                return Placed::failed();
            }
        };
        self.progressed = true;
        let mut complete = true;
        if mv {
            let named = ident::look_anew(dst).ok();
            complete = self.finish_move(src, &out.man, dst);
            self.note_move(src, dst, &out.man, named, complete);
        } else if swap != Swap::Lost {
            // the incoming copy is ours: undo trashes it (and then restores the old item)
            self.note_copy(dst, &out);
        }
        Placed {
            complete,
            at: Some(dst.to_path_buf()),
        }
    }

    /// Put the staged `tmp` at `dst`, replacing the item there — which must still be the one
    /// the user agreed to replace (`old`). The old item is moved to the Trash (exact entry
    /// recorded for undo). If that fails, nothing is replaced, unless the user agreed to have
    /// the old item deleted for good (`permanent`).
    fn swap_in(
        &mut self,
        tmp: &Path,
        dst: &Path,
        old: &Ident,
        permanent: bool,
    ) -> io::Result<Swap> {
        let changed = || {
            let why = "The item to be replaced changed in the meantime; nothing was replaced";
            io::Error::other(why)
        };
        match fs::symlink_metadata(dst) {
            Ok(_) if devices::is_gone(dst) => {
                rename_noreplace(tmp, dst)?;
                return Ok(Swap::Fresh);
            }
            Ok(m) if old.unchanged(&m) => {}
            Ok(_) => {
                return Err(changed());
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                rename_noreplace(tmp, dst)?;
                return Ok(Swap::Fresh);
            }
            Err(e) => return Err(e),
        }
        match self.trash_one(dst) {
            Ok(entry) => {
                if let Err(e) = rename_noreplace(tmp, dst) {
                    // put the old item back where it was
                    let back = match &entry {
                        Some(r) => self.restore_ref(r).is_ok(),
                        None => false,
                    };
                    let note = if back {
                        ""
                    } else {
                        " (the item to be replaced is in the Trash)"
                    };
                    return Err(io::Error::other(format!("{}{note}", io_msg(&e))));
                }
                match entry {
                    Some(r) => {
                        self.undo_replaced.push(r);
                        Ok(Swap::Recoverable)
                    }
                    None => {
                        self.err(dst, "The replaced item is in the Trash, but Undo cannot restore it automatically");
                        Ok(Swap::Lost)
                    }
                }
            }
            Err(msg) if !permanent => Err(io::Error::other(format!(
                "The existing item could not be moved to the Trash ({msg}); nothing was replaced"
            ))),
            Err(_) => {
                // agreed to in the conflict dialog: replace without keeping the old item
                let tmeta = fs::symlink_metadata(tmp)?;
                let (mut backup, dmeta) = self.take(dst)?;
                if !old.unchanged(&dmeta) {
                    self.put_back(&backup, dst);
                    return Err(changed());
                }
                // (gvfs would delete the old one on a phone, and then copy the new one again)
                let on_device = dst.parent().is_some_and(devices::is_on_device);
                if !dmeta.is_dir() && !tmeta.is_dir() && backup == dst && !on_device {
                    // explicit user-chosen overwrite: an atomic replacing rename is intended
                    fs::rename(tmp, dst)?;
                    got_name(tmp, dst);
                } else {
                    if dmeta.is_dir() {
                        refuse_other_fs(dst, dst, &|| true)?;
                    }
                    // (as long as it is open, nothing else gets its number)
                    let before = on_device.then(|| pin(dst)).transpose()?;
                    if backup == dst {
                        backup = temp_name(dst.parent().unwrap_or(Path::new("/")), dst);
                        rename_noreplace(dst, &backup)?;
                    }
                    let pinned = on_device.then(|| {
                        #[cfg(test)]
                        tests::hidden(&backup);
                        let file = pin(&backup)?;
                        let now = file.metadata()?;
                        // If gvfs has renamed it, it still has its number, but can have another date, because that
                        // can be a copy. If the phone has done it by itself, that is the other way round.
                        let is_same = (now.dev(), now.ino()) == (dmeta.dev(), dmeta.ino())
                            || now.file_type() == dmeta.file_type()
                                && now.modified()? == dmeta.modified()?
                                && now.len() == dmeta.len();
                        match is_same {
                            true => Ok((file, now)),
                            false => Err(changed()),
                        }
                    });
                    drop(before);
                    let (pinned, placed) = match pinned.transpose() {
                        Ok(pinned) => (pinned, rename_noreplace(tmp, dst)),
                        Err(e) => (None, Err(e)),
                    };
                    if let Err(e) = placed {
                        if rename_noreplace(&backup, dst).is_ok() {
                            return Err(e);
                        }
                        let at = show_again(&backup, dst);
                        self.placed.add(&at);
                        return Err(io::Error::other(format!(
                            "{} (the item to be replaced is now “{}”)",
                            io_msg(&e),
                            display_name(&at)
                        )));
                    }
                    #[cfg(test)]
                    tests::before_removal(&backup);
                    let expected = match &pinned {
                        None => Ok(*old),
                        Some((file, now)) => match is_pinned(&backup, file) {
                            Ok(true) => Ok(Ident::of(now)),
                            Ok(false) => Err(io::Error::other(ident::TAKEN)),
                            Err(e) => Err(e),
                        },
                    };
                    // (already out of sight, so read-only folders in it must not keep it)
                    let removed = expected.and_then(|old| remove_tree(&backup, Some(old), true));
                    if let Err(e) = removed {
                        self.err(
                            &backup,
                            format!("Could not remove the replaced item: {}", io_msg(&e)),
                        );
                    }
                }
                Ok(Swap::Lost)
            }
        }
    }

    /// Recursively copy `src` to the free path `dst`. `durable`: fsync each copied file (the
    /// copy is the first half of a move). Never replaces anything at `dst`.
    fn copy_tree(&mut self, src: &Path, dst: &Path, durable: bool) -> CopyOut {
        let prev = std::mem::replace(&mut self.durable, durable);
        let mut man = Manifest {
            drive: Drive::of(dst.parent().unwrap_or(Path::new("/"))),
            ..Default::default()
        };
        let (complete, created_root) = self.copy_rec(src, dst, Path::new(""), &mut man);
        self.durable = prev;
        CopyOut {
            complete,
            created_root,
            man,
        }
    }

    /// Returns (everything copied, this call created `dst`).
    fn copy_rec(&mut self, src: &Path, dst: &Path, rel: &Path, man: &mut Manifest) -> (bool, bool) {
        if self.canceled() {
            return (false, false);
        }
        // (a move takes along what another computer has saved just now)
        let looked = if self.durable {
            self.last_look.at(src)
        } else {
            fs::symlink_metadata(src)
        };
        let meta = match looked {
            Ok(m) => m,
            Err(e) => {
                self.io_err(src, &e);
                return (false, false);
            }
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            let made = fs::read_link(src).and_then(|t| {
                std::os::unix::fs::symlink(&t, dst)?;
                Ok((t, fs::symlink_metadata(dst).ok()))
            });
            let (target, made) = match made {
                Ok(made) => made,
                Err(e) => {
                    self.io_err(src, &e);
                    return (false, false);
                }
            };
            #[cfg(test)]
            tests::meanwhile(dst, dst);
            let ok = self.finish_meta(src, dst, &meta, None);
            let is_same = |now: &fs::Metadata| {
                let is_same = made.is_some_and(|made| Ident::of(&made).same_object(now));
                (is_same || man.drive != Drive::Exact) && fs::read_link(dst).ok() == Some(target)
            };
            let made = fs::symlink_metadata(dst).ok().filter(is_same);
            if made.is_none() && man.drive != Drive::ByName {
                self.err(src, REPLACED);
                return (false, false);
            }
            man.entries.push(Copied {
                rel: rel.to_path_buf(),
                src: Ident::of(&meta),
                size: 0,
                made,
                kind: ft,
                keep: !ok,
            });
            return (true, true);
        }
        if ft.is_dir() {
            if let Err(e) = devices::make(dst, |dst| fs::create_dir(dst)) {
                self.io_err(src, &e);
                return (false, false);
            }
            if rel.as_os_str().is_empty() {
                match ident::made_dir(dst) {
                    Ok((_, id)) => man.folder = Some(id),
                    Err(e) => {
                        self.io_err(src, &e);
                        return (false, false);
                    }
                }
            }
            // make sure we can fill it even if the source folder is read-only
            let _ = ident::set_dir_mode(dst, 0o700);
            let idx = man.entries.len();
            man.entries.push(Copied {
                rel: rel.to_path_buf(),
                src: Ident::of(&meta),
                size: 0,
                made: fs::symlink_metadata(dst).ok(),
                kind: ft,
                keep: false,
            });
            let mut complete = true;
            match fs::read_dir(src) {
                Ok(rd) => {
                    let mut names: Vec<_> = Vec::new();
                    for e in rd {
                        match e {
                            Ok(e) => names.push(e.file_name()),
                            Err(e) => {
                                self.io_err(src, &e);
                                complete = false;
                            }
                        }
                    }
                    names.sort();
                    for n in names {
                        if self.canceled() {
                            complete = false;
                            break;
                        }
                        complete &= self
                            .copy_rec(&src.join(&n), &dst.join(&n), &rel.join(&n), man)
                            .0;
                    }
                }
                Err(e) => {
                    self.io_err(src, &e);
                    complete = false;
                }
            }
            if !self.finish_meta(src, dst, &meta, None) {
                man.entries[idx].keep = true;
            }
            return (complete, true);
        }
        if ft.is_file() {
            return match self.copy_file(src, dst, &meta, man.drive) {
                Ok((_, _, None, _)) if man.drive != Drive::ByName => {
                    self.err(src, REPLACED);
                    (false, false)
                }
                Ok((id, size, made, meta_ok)) => {
                    man.entries.push(Copied {
                        rel: rel.to_path_buf(),
                        src: id,
                        size,
                        made,
                        kind: ft,
                        keep: !meta_ok,
                    });
                    (true, true)
                }
                Err(e) => {
                    if !self.canceled() {
                        self.io_err(src, &e);
                    }
                    (false, false)
                }
            };
        }
        self.err(
            src,
            "Special files (sockets, pipes, devices) cannot be copied",
        );
        (false, false)
    }

    /// Copy one regular file to the free path `dst`. Returns the identity of the source as it
    /// was read, how much was written, the copy (none if another program has replaced it by now), and
    /// whether its permissions/timestamps were preserved. On error nothing is left at `dst`.
    fn copy_file(
        &mut self,
        src: &Path,
        dst: &Path,
        lmeta: &fs::Metadata,
        drive: Drive,
    ) -> io::Result<(Ident, u64, Option<fs::Metadata>, bool)> {
        self.set_current(src);
        // O_NOFOLLOW + identity check: read exactly the object that was enumerated
        let mut r = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(src)?;
        let before = r.metadata()?;
        if !Ident::of(lmeta).same_object(&before) {
            return Err(io::Error::other(
                "The file was replaced while it was being copied",
            ));
        }
        // create_new: never replaces anything; success is our receipt that this job created `dst`
        let mut new = OpenOptions::new();
        new.write(true).create_new(true).mode(0o600);
        let mut w = devices::make(dst, |dst| new.open(dst))?;
        let mut buf = std::mem::take(&mut self.buf);
        if buf.len() < COPY_BUF {
            buf = vec![0; COPY_BUF];
        }
        let mut size = 0;
        let res = (|| -> io::Result<()> {
            loop {
                if self.canceled() {
                    return Err(io::Error::new(ErrorKind::Interrupted, "Canceled"));
                }
                let n = match r.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                };
                w.write_all(&buf[..n])?;
                size += n as u64;
                self.st.done_bytes += n as u64;
                self.flush(false);
            }
            w.flush()?;
            // a file written to while we read it would yield an inconsistent copy
            let after = r.metadata()?;
            if !Ident::of(&before).unchanged(&after) {
                return Err(io::Error::other(
                    "The file changed while it was being copied",
                ));
            }
            Ok(())
        })();
        self.buf = buf;
        if let Err(e) = res {
            self.remove_unfinished(dst, w, drive);
            return Err(e);
        }
        let meta_ok = self.finish_meta(src, dst, &before, Some((&r, &w)));
        let whole = match self.durable {
            true => w.sync_all().map_err(|e| {
                let why = format!("The copy could not be flushed to disk: {}", io_msg(&e));
                io::Error::new(e.kind(), why)
            }),
            false => ident::written(&w),
        };
        if let Err(e) = whole {
            self.remove_unfinished(dst, w, drive);
            return Err(e);
        }
        #[cfg(test)]
        tests::meanwhile(dst, dst);
        let made = still_there(dst, &w, drive).ok().flatten();
        Ok((Ident::of(&before), size, made, meta_ok))
    }

    /// Like the function `remove_unfinished`. An unfinished copy that stays is reported: it looks like a whole one.
    fn remove_unfinished(&mut self, dst: &Path, w: File, drive: Drive) {
        if let Err(e) = remove_unfinished(dst, w, drive) {
            let why = format!("The incomplete copy could not be removed: {}", io_msg(&e));
            self.err(dst, why);
        }
    }

    /// Copy extended attributes, permissions and timestamps from `meta`/`src` onto the fresh
    /// copy `dst` (`files`: the open source and destination of a regular file). Failures are
    /// reported as warnings. Returns false if permissions or timestamps were not preserved.
    fn finish_meta(
        &mut self,
        src: &Path,
        dst: &Path,
        meta: &fs::Metadata,
        files: Option<(&File, &File)>,
    ) -> bool {
        // (they keep nothing of that)
        if dst.parent().is_some_and(devices::is_on_device) {
            return true;
        }
        // xattrs first: setting an ACL before the final chmod keeps mode and ACL mask consistent
        let copy = |src, dst| ident::copy_xattrs(src, dst, meta.mode());
        let warns = match files {
            Some((r, w)) => copy(XEnd::Fd(r.as_raw_fd()), XEnd::Fd(w.as_raw_fd())),
            None => match (ident::cpath(src), ident::cpath(dst)) {
                (Ok(s), Ok(d)) => copy(XEnd::Path(&s), XEnd::Path(&d)),
                _ => Vec::new(),
            },
        };
        for w in warns {
            self.err(src, w);
        }
        let mut ok = true;
        if !meta.file_type().is_symlink() {
            let mode = meta.mode() & 0o7777;
            let r = match files {
                Some((_, w)) => w.set_permissions(fs::Permissions::from_mode(mode)),
                None => ident::set_dir_mode(dst, mode),
            };
            if let Err(e) = r
                && !ident::has_no_perms(&e)
                && !ident::lacks_unix_perms(dst)
            {
                self.err(
                    src,
                    format!("Permissions could not be preserved: {}", io_msg(&e)),
                );
                ok = false;
            }
        }
        let r = match files {
            Some((_, w)) => w.set_times(file_times(meta)),
            None if meta.is_symlink() && dst.parent().is_some_and(ident::dates_follow_links) => {
                Ok(())
            }
            None => set_times_nofollow(dst, meta),
        };
        if let Err(e) = r {
            self.err(
                src,
                format!("Timestamps could not be preserved: {}", io_msg(&e)),
            );
            ok = false;
        }
        ok
    }

    /// Cross-device move, final phase: make the copy durable, then delete from the source only
    /// the entries that were verifiably copied, bottom-up. Anything that changed or appeared
    /// since it was copied, or whose metadata could not be preserved, is kept (and reported).
    /// Returns true if the whole source is gone.
    fn finish_move(&mut self, src_root: &Path, man: &Manifest, dst_root: &Path) -> bool {
        // 1. durability: files were fsynced as they were written; now persist the directory
        //    entries. Every copied entry lives in dst_root's parent or in a copied folder.
        let mut dirs = vec![dst_root.parent().unwrap_or(Path::new("/")).to_path_buf()];
        dirs.extend(
            man.entries
                .iter()
                .filter(|e| e.src.is_dir)
                .map(|e| at(dst_root, &e.rel)),
        );
        for d in &dirs {
            if let Err(e) = ident::sync_dir(d) {
                self.err(src_root, format!("Copied, but the copy could not be flushed to disk ({}); the original was kept", io_msg(&e)));
                return false;
            }
        }
        // 2. remove copied entries, children before their parents
        let mut all = true;
        for e in man.entries.iter().rev() {
            let p = at(src_root, &e.rel);
            if e.keep {
                all = false; // reported when the metadata failed
                continue;
            }
            let unknown = |r: &mut Self, x: io::Error| {
                let why = io_msg(&x);
                r.err(
                    &p,
                    format!("The original could not be checked ({why}); it was kept"),
                );
            };
            let m = match ident::look_anew(&p) {
                Ok(m) => m,
                Err(x) if x.kind() == ErrorKind::NotFound => continue, // already gone
                Err(x) => {
                    unknown(self, x);
                    all = false;
                    continue;
                }
            };
            // (asked first: what is written until the file is closed shows up as a change below)
            let written = if m.is_file() {
                ident::open_for_writing(&p)
            } else {
                Ok(false)
            };
            let why = match written {
                Ok(false) => None,
                Ok(true) => Some("Another program is still writing to this file".into()),
                // (sshfs still knew it)
                Err(x) if x.kind() == ErrorKind::NotFound => continue,
                Err(x) => Some(format!(
                    "The original could not be checked ({})",
                    io_msg(&x)
                )),
            };
            if let Some(why) = why {
                self.err(&p, format!("{why}; the original was kept"));
                all = false;
                continue;
            }
            // (now, because the drive can have taken its time for that)
            let copy = at(dst_root, &e.rel);
            #[cfg(test)]
            tests::meanwhile(&copy, &copy);
            let is_there = |now: fs::Metadata| man.is_there(e, &now);
            if !e.src.is_dir && !self.last_look.at(&copy).is_ok_and(is_there) {
                self.err(
                    &p,
                    "Another program has changed or replaced the copy; the original was kept",
                );
                all = false;
                continue;
            }
            let (taken, now) = match self.take(&p) {
                Ok(taken) => taken,
                Err(x) if x.kind() == ErrorKind::NotFound => continue,
                Err(x) => {
                    unknown(self, x);
                    all = false;
                    continue;
                }
            };
            if !e.src.unchanged(&now) {
                self.put_back(&taken, &p);
                self.err(&p, "Changed after it was copied; the original was kept");
                all = false;
                continue;
            }
            let r = if e.src.is_dir {
                fs::remove_dir(&taken)
            } else {
                fs::remove_file(&taken)
            };
            // (it can be gone all the same: if only the answer of a server got lost)
            if let Err(x) = r
                && self.put_back(&taken, &p)
            {
                all = false;
                if e.src.is_dir && is_not_empty(&x) {
                    // something inside was kept; only explain the folder itself if nothing
                    // inside it has been reported already
                    let name = self.named(&p);
                    if !self.st.errors.iter().any(|(q, _)| q.starts_with(&name)) {
                        self.err(
                            &p,
                            "Folder kept: it contains items added after the move started",
                        );
                    }
                } else {
                    self.err(
                        &p,
                        format!(
                            "Copied, but the original could not be removed: {}",
                            io_msg(&x)
                        ),
                    );
                }
            }
        }
        all
    }

    /// The last look at `p` before it is removed for good, and where it is by then. sshfs goes by what it
    /// knew up to 20 seconds ago. When a file is opened, it asks the server again, but it forgets the answer
    /// if anything was written to the drive meanwhile, and a link can't be opened. About a new name it has to
    /// ask, so the item gets a temporary one. ([`Self::put_back`] takes that back.) No empty file reserves
    /// that name: if the answer of the server gets lost, nobody could tell the item from it.
    fn take(&mut self, p: &Path) -> io::Result<(PathBuf, fs::Metadata)> {
        #[cfg(not(test))]
        use fs::rename;
        #[cfg(test)]
        use tests::rename;
        if !self.last_look.is_on_sshfs(p)? || fs::symlink_metadata(p)?.is_dir() {
            return Ok((p.to_path_buf(), self.last_look.at_last(p)?));
        }
        let aside = passing_name(p.parent().unwrap_or(Path::new("/")), p);
        let renamed = rename(p, &aside);
        match (renamed, ident::look_anew(&aside)) {
            (Ok(()), Ok(now)) => Ok((aside, now)),
            (Err(why), Err(e)) if e.kind() == ErrorKind::NotFound && is_refusal(&why) => {
                // (what sshfs says about the old name can be outdated, so nothing is removed)
                self.last_look.at(p)?;
                // (it is there, so nobody must take that for the end of it)
                Err(match why.kind() {
                    ErrorKind::NotFound => io::Error::other(why.to_string()),
                    _ => why,
                })
            }
            // (It can be done all the same, if only the answer of the server got lost. But sshfs takes it
            // for another item then.)
            (Err(e), _) | (_, Err(e)) => {
                if !self.put_back(&aside, p) {
                    // (it still has its name, or it is gone)
                    self.last_look.at(p)?;
                } else if e.kind() == ErrorKind::NotFound {
                    // (nobody must take that for the end of it)
                    let why = "The drive has no such item, but has just renamed it";
                    return Err(io::Error::other(why));
                }
                Err(e)
            }
        }
    }

    /// Give `p` its name back, if [`Self::take`] has given it the one of `taken`. False if it is gone.
    fn put_back(&mut self, taken: &Path, p: &Path) -> bool {
        if taken == p {
            // (a drive that is gone, or a folder that is closed by now, doesn't tell)
            let look = fs::symlink_metadata(p).map_err(|e| e.kind());
            return !matches!(look, Err(ErrorKind::NotFound));
        }
        let note = match give_back(taken, p) {
            Ok(at) if at == p => return true,
            // (a server can also refuse the rename like that)
            Err(e) if e.kind() == ErrorKind::NotFound && self.is_gone(taken) => return false,
            Ok(at) => format!(
                "It is called “{}” now, because another item has taken its name",
                display_name(&at)
            ),
            Err(e) => format!(
                "It may be called “{}” now ({})",
                display_name(taken),
                io_msg(&e)
            ),
        };
        self.err(p, note);
        true
    }

    fn is_gone(&mut self, p: &Path) -> bool {
        let now = self.last_look.at(p);
        now.is_err_and(|e| e.kind() == ErrorKind::NotFound)
    }

    // ----- duplicate / link --------------------------------------------------------------

    fn duplicate_all(&mut self, sources: &[PathBuf]) {
        self.st.total_items += sources.len() as u64;
        for s in sources {
            self.st.total_bytes += self.tree_size(s);
        }
        self.set_state(JobState::Running);
        for src in sources {
            if self.canceled() {
                break;
            }
            self.set_current(src);
            let (Some(parent), Some(name)) = (src.parent(), src.file_name()) else {
                self.err(src, "Cannot duplicate this item");
                self.item_done();
                continue;
            };
            self.touch(Some(parent));
            let Ok(m) = fs::symlink_metadata(src) else {
                self.err(src, "No such file or folder");
                self.item_done();
                continue;
            };
            if !self.verify(src, false) {
                self.item_done();
                continue;
            }
            self.copy_beside(src, parent, name, m.is_dir());
            self.item_done();
        }
    }

    fn link_all(&mut self, sources: &[PathBuf], dest_dir: &Path) -> Option<String> {
        if !dest_dir.is_dir() {
            return Some(format!(
                "Destination folder “{}” does not exist",
                dest_dir.display()
            ));
        }
        self.st.total_items += sources.len() as u64;
        self.set_state(JobState::Running);
        self.touch(Some(dest_dir));
        for src in sources {
            if self.canceled() {
                break;
            }
            self.set_current(src);
            let Some(name) = src.file_name() else {
                self.err(src, "Cannot link to this item");
                self.item_done();
                continue;
            };
            if !self.verify(src, true) {
                self.item_done();
                continue;
            }
            let target = std::path::absolute(src).unwrap_or_else(|_| src.clone());
            let mut done = false;
            for _ in 0..100 {
                let dst = templates::unique_name(dest_dir, &name.to_string_lossy());
                match std::os::unix::fs::symlink(&target, &dst) {
                    Ok(()) => {
                        self.progressed = true;
                        self.created.push(dst.clone());
                        self.note_created(&dst);
                        done = true;
                        break;
                    }
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                    Err(e) => {
                        self.io_err(src, &e);
                        done = true;
                        break;
                    }
                }
            }
            if !done {
                self.err(src, "Could not find a free name");
            }
            self.item_done();
        }
        None
    }

    // ----- trash / delete / restore ------------------------------------------------------

    fn trash_all(&mut self, paths: &[PathBuf]) {
        self.st.total_items += paths.len() as u64;
        self.set_state(JobState::Running);
        // snapshot of the trash so the entries this job creates can be told apart exactly
        let before = if self.record_undo {
            trash_bk::list().map(|v| trash_ids(&v))
        } else {
            Err(String::new())
        };
        let mut done: Vec<(PathBuf, PathBuf)> = Vec::new();
        for p in paths {
            if self.canceled() {
                break;
            }
            self.set_current(p);
            self.touch(p.parent());
            if !exists_nofollow(p) {
                self.err(p, "No such file or folder");
            } else if self.verify(p, true) {
                // record the path the way the trash stores it (canonical parent + name)
                let recorded = trash_path_of(p);
                match trash_bk::delete(p) {
                    Ok(()) => {
                        self.progressed = true;
                        done.push((p.clone(), recorded));
                    }
                    Err(m) if m.starts_with(crate::fs::trash::NO_TRASH_ON_DRIVE) => {
                        // (what is at `p` when the user answers can be another file by then)
                        let selected = self.selected.get(p).copied().flatten();
                        self.st.no_trash.push(p.clone(), selected);
                        self.err(p, m);
                    }
                    Err(m) => self.err(p, format!("Could not move to Trash: {m}")),
                }
            }
            self.item_done();
        }
        if !self.record_undo || done.is_empty() {
            return;
        }
        let after = trash_bk::list();
        match (before, after) {
            (Ok(before), Ok(after)) => {
                let originals: Vec<PathBuf> = done.iter().map(|(_, r)| r.clone()).collect();
                let ids = match_new_entries(&before, &after, &originals);
                for ((p, original), id) in done.into_iter().zip(ids) {
                    match id {
                        Some(id) => self.trashed.push(TrashRef { original, id }),
                        None => self.err(&p, "Moved to Trash, but its Trash entry could not be identified; Undo will not restore it"),
                    }
                }
            }
            (Err(m), _) | (_, Err(m)) => {
                for (p, _) in done {
                    self.err(&p, format!("Moved to Trash, but the Trash could not be read ({m}); Undo will not restore it"));
                }
            }
        }
    }

    /// Move `p` to the trash and identify the exact entry created for it. `Ok(None)`: it is
    /// in the trash, but which entry is ours could not be determined.
    fn trash_one(&mut self, p: &Path) -> Result<Option<TrashRef>, String> {
        self.trash_one_checked(p, None)
    }

    fn trash_one_checked(
        &mut self,
        p: &Path,
        expected: Option<Ident>,
    ) -> Result<Option<TrashRef>, String> {
        let original = trash_path_of(p);
        let before = trash_bk::list().map(|v| trash_ids(&v));
        if let Some(expected) = expected {
            if let Err(e) = &before {
                return Err(format!("Cannot read Trash ({e})"));
            }
            if !fs::symlink_metadata(p).is_ok_and(|m| expected.unchanged(&m)) {
                return Err("Source changed during conversion".into());
            }
        }
        trash_bk::delete(p)?;
        let (Ok(before), Ok(after)) = (before, trash_bk::list()) else {
            return Ok(None);
        };
        Ok(
            match_new_entries(&before, &after, std::slice::from_ref(&original))
                .pop()
                .flatten()
                .map(|id| TrashRef { original, id }),
        )
    }

    /// Restore one exact trash entry to its original path (never replacing anything there).
    fn restore_ref(&mut self, r: &TrashRef) -> Result<(), String> {
        let items = trash_bk::list().map_err(|m| format!("Could not read the Trash: {m}"))?;
        let Some(it) = items.iter().find(|it| it.id == r.id) else {
            return Err("Not found in the Trash".into());
        };
        if it.original != r.original {
            return Err("The Trash entry no longer matches this item".into());
        }
        if exists_nofollow(&r.original) {
            return Err("An item with this name already exists".into());
        }
        trash_bk::restore(it).map_err(|m| format!("Could not restore: {m}"))
    }

    fn delete_all(&mut self, paths: &[PathBuf]) {
        self.st.total_items += paths.len() as u64;
        self.set_state(JobState::Running);
        for p in paths {
            if self.canceled() {
                break;
            }
            self.set_current(p);
            self.touch(p.parent());
            // (even if there is nothing: on sshfs, that can come from a new link there that leads nowhere)
            let (taken, now) = match self.take(p) {
                Ok(taken) => taken,
                Err(e) => {
                    self.io_err(p, &e);
                    self.item_done();
                    continue;
                }
            };
            let selected = self.selected.get(p).copied().flatten();
            let removed = self
                .verify_as(p, Some(now), true, None)
                .then(|| remove_tree(&taken, selected, false));
            match removed {
                Some(Err(e)) if self.put_back(&taken, p) => self.io_err(p, &e),
                Some(_) => self.progressed = true,
                None => {
                    self.put_back(&taken, p);
                }
            }
            self.item_done();
        }
    }

    /// Delete these items of the Trash with their records. A folder can have very many files, so it says how many are
    /// gone. If the user cancels, the rest of it stays.
    fn empty_trash(&mut self, items: &[trash::TrashItem]) {
        self.st.total_items += items.len() as u64;
        self.set_state(JobState::Running);
        for item in items {
            let path = &item.trashed_path;
            #[cfg(test)]
            tests::before_purge(path, &self.st.current, &self.cancel);
            if self.canceled() {
                break;
            }
            self.st.current = item.name.clone();
            // (it takes a while until something in a large folder is gone)
            self.flush(item.is_dir);
            self.touch(path.parent());
            if self.verify(path, true) {
                let job = RefCell::new((&mut *self, 0_u64, false));
                let gone = |found: &fs::Metadata| {
                    let (this, files, any) = &mut *job.borrow_mut();
                    *any = true;
                    if !found.is_dir() {
                        *files += 1;
                        this.st.current = format!("{} · {files} deleted", item.name);
                        this.flush(false);
                    }
                };
                let purged = trash::purge(item, &gone, &|| {
                    let (this, ..) = &*job.borrow();
                    #[cfg(test)]
                    tests::before_purge(path, &this.st.current, &this.cancel);
                    !this.canceled()
                });
                let any = job.into_inner().2;
                self.progressed |= any || purged.is_ok() || !exists_nofollow(path);
                match purged {
                    Err(e) if e.kind() == ErrorKind::Interrupted && self.canceled() => {
                        if any {
                            self.err(path, "Only a part of it was deleted");
                        }
                        break;
                    }
                    Err(e) => self.io_err(path, &e),
                    Ok(()) => {}
                }
            }
            self.item_done();
        }
    }

    /// Restore exactly the recorded trash entries.
    fn restore_exact(&mut self, refs: &[TrashRef]) {
        self.st.total_items += refs.len() as u64;
        self.set_state(JobState::Running);
        for r in refs {
            if self.canceled() {
                break;
            }
            self.set_current(&r.original);
            self.touch(r.original.parent());
            match self.restore_ref(r) {
                Ok(()) => {
                    self.progressed = true;
                    self.created.push(r.original.clone());
                }
                Err(m) => self.err(&r.original, m),
            }
            self.item_done();
        }
    }

    /// Undo moves and merges in the exact reverse order: a folder that was removed must be back
    /// before its contents, but only after a folder above it that was moved away later.
    fn move_back(&mut self, pairs: &[(PathBuf, PathBuf)], folders: &[GoneFolder]) {
        self.st.total_items += pairs.len() as u64;
        self.set_state(JobState::Running);
        enum Step<'a> {
            Folder(&'a GoneFolder),
            Item(&'a (PathBuf, PathBuf)),
        }
        let mut steps = Vec::with_capacity(pairs.len() + folders.len());
        let mut later = folders.iter().rev().peekable();
        for done in (0..=pairs.len()).rev() {
            steps.extend(
                std::iter::from_fn(|| later.next_if(|f| f.after >= done)).map(Step::Folder),
            );
            steps.extend(done.checked_sub(1).map(|i| Step::Item(&pairs[i])));
        }
        // When the last thing in each folder comes back, or the folder itself if nothing does. (There can be
        // others between them.) There can be more folders than a program may have open files.
        let mut needed: HashMap<&Path, usize> =
            folders.iter().map(|f| (f.path.as_path(), 0)).collect();
        for (i, step) in steps.iter().enumerate() {
            let (Step::Folder(GoneFolder { path, .. }) | Step::Item((_, path))) = step;
            for folder in path.ancestors() {
                if let Some(last) = needed.get_mut(folder) {
                    *last = i;
                }
            }
        }
        // what could not be restored: if it is a folder, everything in it stays as it is
        let mut lost: HashSet<&Path> = HashSet::new();
        let within = |p: &Path, lost: &HashSet<&Path>| p.ancestors().any(|a| lost.contains(a));
        for (i, step) in steps.into_iter().enumerate() {
            if self.canceled() {
                break;
            }
            let is_needed =
                |o: &OpenFolder| needed.get(o.path.as_path()).is_some_and(|last| *last >= i);
            self.open.retain(is_needed);
            let (cur, orig) = match step {
                Step::Item(pair) => pair,
                Step::Folder(folder) => {
                    if within(&folder.path, &lost) {
                        continue;
                    }
                    let to = OpenFolder::real(&self.open, &folder.path);
                    match self.bring_back(folder, &to) {
                        // (if nothing belongs into it, it is closed again before the next step)
                        Some(dir) => self.open.push(OpenFolder {
                            path: folder.path.clone(),
                            dir,
                        }),
                        None => {
                            lost.insert(&folder.path);
                        }
                    }
                    continue;
                }
            };
            self.set_current(cur);
            self.touch(cur.parent());
            self.touch(orig.parent());
            let to = OpenFolder::real(&self.open, orig);
            // (one look for all: the drive can fail to answer the next one)
            let now = fs::symlink_metadata(cur);
            let mut back = None;
            if within(orig, &lost) {
                self.err(cur, "Left here, because its folder could not be restored");
            } else if !devices::is_free(&to) {
                let folder = display_name(orig.parent().unwrap_or(orig));
                self.err(
                    cur,
                    format!("Left here, because “{folder}” has an item with its name"),
                );
            } else if let Err(e) = &now {
                self.err(cur, io_msg(e));
            } else if self.verify_as(cur, now.ok(), true, None) {
                if let Some(par) = to.parent() {
                    let _ = fs::create_dir_all(par);
                }
                let known = self.undo_moves.len();
                let at = self.place_new(cur, &to, true).at;
                for (now, _) in &mut self.undo_moves[known..] {
                    *now = OpenFolder::named(&self.open, now);
                }
                back = at.map(|at| self.named(&at));
                self.created.extend(back.clone());
            }
            if back.as_ref() != Some(orig) {
                lost.insert(orig);
            }
            self.item_done();
        }
        self.open.clear();
    }

    /// Create a folder that a merge has removed, as closed to others as it was, at `to` (its path
    /// or [`OpenFolder::real`]). Returns it, or the one that is still there, if its contents may go
    /// back into it.
    fn bring_back(&mut self, folder: &GoneFolder, to: &Path) -> Option<File> {
        let GoneFolder {
            path, access, kept, ..
        } = folder;
        let me = crate::fs::trash::uid();
        self.touch(path.parent());
        let mut taken = || {
            let why = "The folder could not be restored: another item has its name";
            self.err(path, why);
            None
        };
        if exists_nofollow(to) {
            // Someone else's, or one that lets others in, must not get what was in this one. (Its
            // number alone doesn't tell: a new one can get it. So does a time that isn't known.)
            let is_kept = |dir: &File| {
                let (Some((kept, owner, Some(since))), Ok(now)) = (kept, dir.metadata()) else {
                    return false;
                };
                let same = kept.same_object(&now) && *owner == now.uid();
                same && now.created().is_ok_and(|now| now == *since)
            };
            let is_alike = |dir: &File| ident::Access::of(dir).is_ok_and(|a| a == *access);
            return match open_dir(to) {
                Ok(dir) if is_kept(&dir) => Some(dir),
                Ok(dir) if is_alike(&dir) && is_own(&dir, me).unwrap_or(false) => Some(dir),
                _ => taken(),
            };
        }
        if let Some(par) = to.parent() {
            let _ = fs::create_dir_all(par);
        }
        let made = fs::DirBuilder::new().mode(0o700).create(to);
        let dir = match made.and_then(|()| open_dir(to)) {
            Ok(dir) => dir,
            Err(e) => {
                self.io_err(path, &e);
                return None;
            }
        };
        // Another user may have put something else there already.
        let empty = fs::read_dir(ident::open_path(&dir)).is_ok_and(|mut i| i.next().is_none());
        if !empty || !is_own(&dir, me).unwrap_or(false) {
            return taken();
        }
        self.progressed = true;
        // It is the user's own now, who could do all of this in it before, maybe as one of its group:
        // nothing else could have been moved out of it.
        let mut access = access.clone();
        access.mode |= 0o700;
        if let Err(e) = access.give_to(&dir)
            && !ident::lacks_unix_perms(to)
        {
            // (it is only open to the user then)
            self.err(
                path,
                format!("Permissions could not be preserved: {}", io_msg(&e)),
            );
        }
        Some(dir)
    }

    // ----- rename ------------------------------------------------------------------------

    fn rename_all(&mut self, items: &[(PathBuf, String)]) {
        let errs = validate_renames(items);
        let targets: Vec<(PathBuf, Result<PathBuf, String>)> = items
            .iter()
            .zip(errs)
            .map(|((src, name), e)| {
                (
                    src.clone(),
                    match e {
                        Some(msg) => Err(msg),
                        None => Ok(src.with_file_name(name)),
                    },
                )
            })
            .collect();
        self.rename_to(&targets);
    }

    /// Rename each item to its target path in the same folder (or report its validation
    /// error). Occupied targets go through temporary names, so swaps and cycles work.
    fn rename_to(&mut self, items: &[(PathBuf, Result<PathBuf, String>)]) {
        self.st.total_items += items.len() as u64;
        self.set_state(JobState::Running);
        struct Plan {
            src: PathBuf,
            cur: PathBuf,
            dst: PathBuf,
            staged: bool,
            failed: bool,
        }
        let mut plan: Vec<Plan> = Vec::new();
        for (src, target) in items {
            self.touch(src.parent());
            let dst = match target {
                Ok(dst) => dst.clone(),
                Err(msg) => {
                    self.err(src, msg.clone());
                    self.item_done();
                    continue;
                }
            };
            if dst == *src {
                self.item_done();
                continue;
            }
            if !exists_nofollow(src) {
                self.err(src, "No such file or folder");
                self.item_done();
                continue;
            }
            if !self.verify(src, true) {
                self.item_done();
                continue;
            }
            plan.push(Plan {
                src: src.clone(),
                cur: src.clone(),
                dst,
                staged: false,
                failed: false,
            });
        }
        if self.canceled() {
            return;
        }
        // phase 1: move items whose target is occupied (by another batch item, or by the item
        // itself for case-only renames on case-insensitive filesystems) to temporary names
        for p in plan.iter_mut() {
            if !devices::is_free(&p.dst) {
                let parent = p.src.parent().unwrap_or(Path::new("/"));
                let tmp = temp_name(parent, &p.src);
                match rename_noreplace(&p.src, &tmp) {
                    Ok(()) => {
                        p.cur = tmp;
                        p.staged = true;
                    }
                    Err(e) => {
                        self.st.errors.push((p.src.clone(), io_msg(&e)));
                        p.failed = true;
                    }
                }
            }
        }
        // phase 2: direct renames first (their targets are free), then the staged ones
        for staged_pass in [false, true] {
            for p in plan
                .iter_mut()
                .filter(|p| p.staged == staged_pass && !p.failed)
            {
                self.st.current = display_name(&p.src);
                match rename_noreplace(&p.cur, &p.dst) {
                    Ok(()) => {
                        self.progressed = true;
                        self.undo_renames.push((p.dst.clone(), p.src.clone()));
                        self.created.push(p.dst.clone());
                    }
                    Err(e) => {
                        let mut msg = io_msg(&e);
                        if e.kind() == ErrorKind::AlreadyExists {
                            msg = format!("“{}” already exists", display_name(&p.dst));
                        }
                        if p.staged && rename_noreplace(&p.cur, &p.src).is_err() {
                            let at = show_again(&p.cur, &p.src);
                            msg = format!("{msg} (left as “{}”)", display_name(&at));
                            self.undo_renames.push((at.clone(), p.src.clone()));
                            self.created.push(at);
                        }
                        self.st.errors.push((p.src.clone(), msg));
                    }
                }
                self.st.done_items += 1;
                self.flush(false);
            }
        }
        self.st.done_items = self.st.total_items;
    }

    // ----- archives ----------------------------------------------------------------------

    /// Record a path an archive tool run produced. `archive::extract` / `compress` only ever
    /// return a path they placed with a no-replace rename, i.e. one this job created.
    fn note_produced(&mut self, p: PathBuf) {
        self.progressed = true;
        self.created.push(p.clone());
        self.note_created(&p);
    }

    fn convert(&mut self, jobs: &[media_edit::Job]) {
        self.st.total_items = jobs.len() as u64;
        self.set_state(JobState::Running);
        for job in jobs {
            if self.canceled() {
                break;
            }
            self.st.item_fraction = Some(0.);
            self.set_current(&job.source);
            self.flush(true);
            let result = self.convert_one(job);
            match result {
                Ok((path, id)) => {
                    self.touch(path.parent());
                    self.progressed = true;
                    self.undo_created.push((path.clone(), id));
                    if let Some(dir) = path.parent()
                        && let Err(e) = ident::sync_dir(dir)
                    {
                        self.err(
                            dir,
                            format!("Converted file published; could not sync its folder ({e})"),
                        );
                    }
                    self.created.push(path);
                }
                Err(message) if !self.canceled() => self.err(&job.source, message),
                Err(_) => break,
            }
            self.st.item_fraction = Some(0.);
            self.item_done();
        }
    }

    fn convert_one(&mut self, job: &media_edit::Job) -> Result<(PathBuf, Ident), String> {
        let id = self
            .selected
            .get(&job.source)
            .copied()
            .flatten()
            .ok_or(CHANGED_MSG)?;
        let stage = media_edit::encode(job, id, &self.cancel.clone(), |fraction| {
            self.st.item_fraction = Some(fraction);
            self.flush(false);
        })?;
        if self.canceled() {
            return Err("Canceled".into());
        }
        // (written privately until now)
        if let Err(e) = stage.restore_source_permissions()
            && !ident::lacks_unix_perms(stage.path())
        {
            self.err(
                &job.source,
                format!("Permissions could not be preserved: {}", io_msg(&e)),
            );
        }
        let output_id = stage.output_identity().map_err(|e| io_msg(&e))?;
        if job.save == media_edit::Save::ReplaceOriginal {
            let dest = job.replace_path();
            let replacement = if dest != job.source && exists_nofollow(&dest) {
                Err("The destination name is occupied".into())
            } else {
                self.trash_one_checked(&job.source, Some(stage.source_id))
            };
            match replacement {
                Ok(receipt) => {
                    self.progressed = true;
                    self.touch(job.source.parent());
                    let published = stage.publish(&dest);
                    if let Some(r) = receipt {
                        if published.is_ok() || self.restore_ref(&r).is_err() {
                            self.undo_replaced.push(r);
                        }
                    } else {
                        self.err(&job.source,"Original is in the Trash; restore it manually because its entry could not be identified");
                    }
                    match published {
                        Ok(()) => {
                            if dest != job.source {
                                self.remapped.push((dest.clone(), job.source.clone()));
                            }
                            return Ok((dest, output_id));
                        }
                        Err(e) => self.err(
                            &dest,
                            format!("Could not publish replacement ({e}); saving a new copy"),
                        ),
                    }
                }
                Err(e) => self.err(
                    &job.source,
                    format!("{e}. Original kept; saving a new copy"),
                ),
            }
        }
        stage
            .publish_copy(job)
            .map(|p| (p, output_id))
            .map_err(|e| io_msg(&e))
    }

    fn extract_all(&mut self, archives: &[PathBuf], dest_dir: &Path) -> Option<String> {
        if !fs::metadata(dest_dir).is_ok_and(|m| m.is_dir()) {
            return Some(format!(
                "Destination folder “{}” does not exist",
                dest_dir.display()
            ));
        }
        // (it asks the files, which can take long)
        let archives = archive::one_per_set(archives.to_vec());
        self.st.title = extracting(&archives);
        self.st.total_items += archives.len() as u64;
        let sizes: Vec<u64> = archives
            .iter()
            .map(|a| fs::metadata(a).map_or(0, |m| m.len()))
            .collect();
        self.st.total_bytes += sizes.iter().sum::<u64>();
        self.touch(Some(dest_dir));
        self.set_state(JobState::Running);
        for (a, size) in archives.iter().zip(sizes) {
            if self.canceled() {
                break;
            }
            self.set_current(a);
            self.flush(true); // a tool run can take long: show which archive it is on
            // extraction only reads the archive: it must be the same object, not unmodified
            if self.verify(a, false) {
                // the job's cancel flag is the tool runner's: canceling kills the running tool
                let cancel = self.cancel.clone();
                let chosen = self.selected.get(a).copied().flatten();
                match archive::extract(a, chosen, dest_dir, &cancel) {
                    Ok(p) => self.note_produced(p),
                    Err(_) if self.canceled() => break,
                    Err(e) => self.err(a, e),
                }
            }
            self.st.done_bytes += size;
            self.item_done();
        }
        None
    }

    fn compress(
        &mut self,
        sources: &[PathBuf],
        dest: &Path,
        format: ArchiveFormat,
    ) -> Option<String> {
        let Some(dest_dir) = dest.parent().filter(|d| !d.as_os_str().is_empty()) else {
            return Some(format!("Invalid archive name “{}”", dest.display()));
        };
        if !fs::metadata(dest_dir).is_ok_and(|m| m.is_dir()) {
            return Some(format!(
                "Destination folder “{}” does not exist",
                dest_dir.display()
            ));
        }
        self.st.total_items = 1;
        self.touch(Some(dest_dir));
        self.set_state(JobState::Running);
        self.set_current(dest);
        self.flush(true);
        for s in sources {
            // reading only: same object suffices (a copy's rule)
            if !self.verify(s, false) {
                return None; // reported; an archive is all-or-nothing
            }
            // the archive (and its temp file) must not be written inside a folder it reads
            if let Ok(m) = fs::symlink_metadata(s)
                && m.is_dir()
            {
                match ident::dir_is_ancestor_of((m.dev(), m.ino()), dest_dir) {
                    Ok(false) => {}
                    Ok(true) => {
                        return Some(format!(
                            "Cannot put an archive of “{}” inside it",
                            display_name(s)
                        ));
                    }
                    Err(e) => {
                        return Some(format!(
                            "Could not check the destination folder: {}",
                            io_msg(&e)
                        ));
                    }
                }
            }
        }
        let cancel = self.cancel.clone();
        match archive::compress(sources, dest, format, &cancel) {
            Ok(p) => self.note_produced(p),
            Err(_) if self.canceled() => {}
            Err(e) => return Some(e),
        }
        self.item_done();
        None
    }

    // ----- create ------------------------------------------------------------------------

    fn create(&mut self, path: &Path, dir: bool) -> Option<String> {
        self.st.total_items = 1;
        self.set_state(JobState::Running);
        self.touch(path.parent());
        let name = display_name(path);
        let mut new = OpenOptions::new();
        new.write(true).create_new(true);
        let r = devices::make(path, |path| match dir {
            true => fs::create_dir(path),
            false => new.open(path).map(drop),
        });
        match r {
            Ok(()) => {
                self.progressed = true;
                self.created.push(path.to_path_buf());
                self.note_created(path);
                self.item_done();
                None
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                Some(format!("“{name}” already exists"))
            }
            Err(e) => Some(format!("Could not create “{name}”: {}", io_msg(&e))),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Helpers

fn exists_nofollow(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok()
}

fn is_not_empty(e: &io::Error) -> bool {
    e.kind() == ErrorKind::DirectoryNotEmpty
        || matches!(e.raw_os_error(), Some(libc::ENOTEMPTY) | Some(libc::EEXIST))
}

/// Human message for an I/O error (without the "(os error N)" suffix).
pub fn io_msg(e: &io::Error) -> String {
    let s = match e.kind() {
        ErrorKind::PermissionDenied => "Permission denied".to_string(),
        ErrorKind::NotFound => "No such file or folder".to_string(),
        ErrorKind::AlreadyExists => "Already exists".to_string(),
        ErrorKind::StorageFull => "No space left on device".to_string(),
        ErrorKind::ReadOnlyFilesystem => "Read-only file system".to_string(),
        ErrorKind::DirectoryNotEmpty => "Folder is not empty".to_string(),
        _ => e.to_string(),
    };
    match s.find(" (os error") {
        Some(i) => s[..i].to_string(),
        None => s,
    }
}

/// Remove a file, symlink or folder tree; a folder only if it is still the `expected` one. A
/// folder that is, or contains, another mounted file system is refused: deleting through it
/// would erase that file system's contents. `force`: also if folders in it are read-only.
fn remove_tree(p: &Path, expected: Option<Ident>, force: bool) -> io::Result<()> {
    if !fs::symlink_metadata(p)?.is_dir() {
        return fs::remove_file(p);
    }
    ident::remove_dir_tree(p, expected.map(|i| (i.dev, i.ino)), force)
}

/// How much longer the path of an item in the folder `root` is than that of the folder itself.
fn longer(item: &walkdir::DirEntry, root: &Path) -> usize {
    // (some paths from other programs end in a slash already)
    let inside = item.path().strip_prefix(root).unwrap_or(item.path());
    match inside.as_os_str().len() {
        0 => 0,
        len => 1 + len,
    }
}

/// Open the item `p` only for its number: until this is closed, nothing else on its drive gets that.
pub(super) fn pin(p: &Path) -> io::Result<File> {
    let mut file = File::options();
    let file = file.read(true);
    file.custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(p)
}

/// Is the item at `p` the one that was opened with [`pin`]?
fn is_pinned(p: &Path, pinned: &File) -> io::Result<bool> {
    let (now, made) = (fs::symlink_metadata(p)?, pinned.metadata()?);
    Ok((now.dev(), now.ino()) == (made.dev(), made.ino()))
}

/// Remove the file `p`, unless it is another one than the unfinished copy `w`.
pub(crate) fn remove_unfinished(p: &Path, w: File, drive: Drive) -> io::Result<()> {
    #[cfg(test)]
    tests::meanwhile(p, p);
    let pinned = pin(p);
    if still_there(p, &w, drive)?.is_none() {
        return Ok(());
    }
    // (another file can look like it, but as long as both are open, each has a number of its own)
    let (pinned, made) = (pinned?, w.metadata()?);
    let now = pinned.metadata()?;
    if (now.dev(), now.ino()) != (made.dev(), made.ino()) {
        return Err(io::Error::other(ident::TAKEN));
    }
    drop(w);
    remove_new(p, &pinned)
}

/// Remove our own unfinished copy `out` at `tmp`. It has the permissions of the original
/// already, so its folders may be read-only. What others have put into it or changed stays.
fn remove_staging(tmp: &Path, out: &CopyOut) -> io::Result<()> {
    let made = out.man.entries.iter();
    let made: HashMap<_, _> = made
        .filter_map(|e| Some((e.rel.as_path(), e.made.as_ref()?)))
        .collect();
    let is_ours = |rel: &Path, now: &fs::Metadata| {
        made.get(rel).is_some_and(|m| out.man.drive.is_same(m, now))
    };
    let pinned = pin(tmp);
    match out.man.folder {
        Some(id) => ident::remove_own_tree(tmp, id, &is_ours),
        None if is_ours(Path::new(""), &ident::look_anew(tmp)?) => remove_new(tmp, &pinned?),
        None => Err(io::Error::other(format!(
            "{}; nothing was deleted",
            ident::TAKEN
        ))),
    }
}

/// Remove a file that this run has made and closed just now, if it is still there. `made`: see [`pin`].
pub(crate) fn remove_new(p: &Path, made: &File) -> io::Result<()> {
    // A drive of a program (FUSE) can hear a moment later that a file was closed. If it takes it for an open
    // one, it only gives it a hidden name, and on a phone, that means to copy it.
    let started = Instant::now();
    let mut waited = ident::is_fuse(p);
    if waited {
        std::thread::sleep(Duration::from_millis(20));
    }
    let remove = |waited| {
        // (another program can have saved something here meanwhile)
        if waited && !is_pinned(p, made)? {
            return Ok(false);
        }
        #[cfg(test)]
        tests::is_closed(p)?;
        fs::remove_file(p).map(|()| true)
    };
    loop {
        match remove(waited) {
            Ok(true) => return Ok(()),
            Ok(false) => return Err(io::Error::other(ident::TAKEN)),
            Err(e) if e.kind() == ErrorKind::NotFound && was_removed(p, made) => return Ok(()),
            Err(e) if started.elapsed() > Duration::from_millis(500) => return Err(e),
            Err(_) => {}
        }
        std::thread::sleep(Duration::from_millis(50));
        waited = true;
    }
}

/// Nothing is at `p`. Was the file `made` removed? The whole drive can be gone, for example if the cable of a phone was
/// pulled, or the folder can have another path now. Then it is still there.
fn was_removed(p: &Path, made: &File) -> bool {
    made.metadata().is_ok_and(|m| m.nlink() == 0) || p.parent().is_some_and(exists_nofollow)
}

/// Error if the folder `p` is or contains a mount point (`inside` and `go_on`: see `ops_ident::other_fs_inside`).
pub(crate) fn refuse_other_fs(p: &Path, inside: &Path, go_on: &dyn Fn() -> bool) -> io::Result<()> {
    match ident::other_fs_inside(p, inside, go_on)? {
        None => Ok(()),
        Some(m) => Err(io::Error::other(format!(
            "“{}” is another mounted file system (or subvolume); nothing was deleted. Unmount it first",
            m.display()
        ))),
    }
}

fn cstr(p: &Path) -> io::Result<CString> {
    CString::new(p.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "path contains NUL"))
}

/// Rename that never replaces an existing destination.
pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let set_aside = is_temp_name(to) && !made_up_names().contains(from);
    let hidden = set_aside && ident::is_hidden_on_windows(from);
    let result = rename_to_free(from, to);
    if result.is_err() && set_aside {
        // (it can be there all the same, if only the answer of a server got lost)
        made_up_names().remove(to);
    }
    result?;
    if set_aside {
        items_set_aside().push((to.to_path_buf(), hidden));
    }
    got_name(from, to);
    Ok(())
}

/// What this run has given a temporary name, unlike the copies it makes under such a name, and whether
/// Windows didn't show it before, either.
fn items_set_aside() -> MutexGuard<'static, Vec<(PathBuf, bool)>> {
    static ITEMS: Mutex<Vec<(PathBuf, bool)>> = Mutex::new(vec![]);
    ITEMS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Something that was called `from` is now called `to`. If the first was a temporary name, Windows
/// must not go on hiding it.
fn got_name(from: &Path, to: &Path) {
    if !is_temp_name(from) {
        return;
    }
    made_up_names().remove(from);
    let mut items = items_set_aside();
    let item = items.iter().position(|(p, _)| p == from);
    let item = item.map(|i| items.swap_remove(i));
    drop(items);
    let dotted = to
        .file_name()
        .is_some_and(|name| name.as_bytes().starts_with(b"."));
    if !item.is_some_and(|(_, hidden)| hidden) && !dotted {
        ident::show_on_windows(to);
    }
}

/// The paths that [`temp_name`] has made up, until what is there gets another name. (Another Filespace can
/// use names of the same form, also with the number of this process if it is on another computer.)
fn made_up_names() -> MutexGuard<'static, HashSet<PathBuf>> {
    static NAMES: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);
    NAMES.lock().unwrap_or_else(|e| e.into_inner())
}

fn is_temp_name(p: &Path) -> bool {
    let name = p.file_name().and_then(|name| name.to_str());
    name.is_some_and(|name| temp_name_owner(name).is_some())
}

/// What is at `p`, if that still is the open file `made`. (As long as it is open, no other file on the
/// same drive gets its number, unless there is one for each name.) It is an error if nobody can say.
fn still_there(p: &Path, made: &File, drive: Drive) -> io::Result<Option<fs::Metadata>> {
    let now = match fs::symlink_metadata(p) {
        Err(e) if e.kind() == ErrorKind::NotFound && was_removed(p, made) => return Ok(None),
        now => now?,
    };
    let made = made.metadata()?;
    let is_same = match drive {
        Drive::ByName => drive.is_same(&made, &now),
        _ => Ident::of(&made).same_object(&now),
    };
    Ok(is_same.then_some(now))
}

/// `renameat2(RENAME_NOREPLACE)`, or on file systems without that flag (NFS, sshfs and other FUSE
/// file systems) the fallback below. A phone does it by itself.
fn rename_to_free(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    match tests::no_rename(from, to) {
        Some(0) => return Ok(()),
        Some(libc::EINVAL) => return rename_noreplace_fallback(from, to),
        Some(error) => return Err(io::Error::from_raw_os_error(error)),
        None => {}
    }
    if devices::rename(from, to)? {
        return Ok(());
    }
    match renameat2(from, to) {
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)
            ) =>
        {
            rename_noreplace_fallback(from, to)
        }
        done => done,
    }
}

/// Rename `from` to `to`, unless that is taken. Not all drives can do that.
pub(super) fn renameat2(from: &Path, to: &Path) -> io::Result<()> {
    let cf = cstr(from)?;
    let ct = cstr(to)?;
    // SAFETY: both pointers are valid NUL-terminated C strings for the duration of the call.
    let r = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            cf.as_ptr(),
            libc::AT_FDCWD,
            ct.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    match r {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// No-replace rename without kernel support for the flag. A check-then-rename would replace
/// an item created between the check and the rename, so instead:
/// - non-directories are hard-linked at the new name (`link` fails atomically with EEXIST if
///   the name is taken), then the old name is unlinked;
/// - files on FUSE file systems with odd hard links get a hidden name in between: [`rename_in_steps`];
/// - directories, everything on drives without hard links, on FUSE file systems links, and special files if
///   hard links are odd, and on NFS all but new copies get the new name reserved by creating an empty item there, which `rename` then
///   replaces.
fn rename_noreplace_fallback(from: &Path, to: &Path) -> io::Result<()> {
    let m = fs::symlink_metadata(from)?;
    if m.is_dir() {
        // EINVAL also means "folder moved into itself": say so instead of a generic error
        let to_parent = to
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if ident::dir_is_ancestor_of((m.dev(), m.ino()), to_parent).unwrap_or(false) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "Cannot move a folder into itself",
            ));
        }
        // (rename(2) can only replace an empty folder. What remains is a race in which another
        // process swaps our reservation for its own *empty* folder right before the rename:
        // that folder is then replaced, which loses no file data.)
        fs::create_dir(to)?;
        return rename_to_reserved(from, to);
    }
    let reserve = || rename_to_empty_file(from, to);
    let on = |kind: fn(&Path) -> bool| from.parent().is_some_and(kind);
    // On NFS, it takes a while until we know what another computer has saved under the old name, and it
    // would be removed with that name. A rename takes it along. (An item that was given a temporary
    // name can already be such a newer one, and a link would still lead to the old one.)
    // On sshfs, some servers (Macs) would give the new name to the file that a link leads to.
    let is_new_copy =
        made_up_names().contains(from) && !items_set_aside().iter().any(|(p, _)| p == from);
    if !is_new_copy && on(ident::can_be_nfs) {
        return reserve();
    }
    if on(ident::can_be_fuse) {
        if m.is_symlink() {
            return reserve();
        }
        match links_at(to) {
            Links::Usual => {}
            links @ (Links::Odd | Links::Windows | Links::Unknown) if m.is_file() => {
                return rename_in_steps(from, to, links);
            }
            _ => return reserve(),
        }
    }
    if let Err(e) = link(from, to) {
        return if has_no_links(&e) { reserve() } else { Err(e) };
    }
    #[cfg(test)]
    tests::meanwhile(to, to);
    // (another program can have put something else there already)
    let drive = Drive::of(to.parent().unwrap_or(Path::new("/")));
    let linked = fs::symlink_metadata(to).ok();
    let linked = linked.filter(|now| drive.is_same(&m, now));
    #[cfg(test)]
    tests::meanwhile(from, to);
    // remove the old name only if it still is the object we just linked
    let number = |p| fs::symlink_metadata(p).map(|m| (m.dev(), m.ino()));
    let remove = || match fs::remove_file(from) {
        // (somebody else has done that, or a server at our first request)
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    };
    let removed = match (number(from), number(to)) {
        (Ok(a), Ok(b)) if a == b => remove(),
        (Ok(_), Ok(_)) if on(ident::can_be_fuse) => match remove_old_name(from, to) {
            // One of them was replaced. Its size and date tell which one, unless they are the same, or both
            // were replaced, or the server doesn't answer. Then nothing here may count as ours any more.
            Ok(false) => {
                let is_it = |p| match ident::look_anew(p) {
                    Ok(now) => Some(drive.is_same(&m, &now)),
                    Err(e) => (e.kind() == ErrorKind::NotFound).then_some(false),
                };
                match (is_it(from), is_it(to)) {
                    (Some(false), Some(true)) => Ok(()),
                    (Some(true), Some(false)) => Err(ErrorKind::AlreadyExists.into()),
                    _ => {
                        made_up_names().remove(from);
                        Err(io::Error::other(
                            "Another program has just saved something here; look at both items",
                        ))
                    }
                }
            }
            done => done.map(|_| ()),
        },
        // what we have linked was replaced: that name is taken
        (Ok(a), Ok(_)) if linked.is_none() && a == (m.dev(), m.ino()) => {
            Err(ErrorKind::AlreadyExists.into())
        }
        // `from` was replaced meanwhile: our object now lives at `to`; leave the newcomer alone
        _ => Ok(()),
    };
    // Undoing the link loses nothing if that was refused. (After other errors, the old name can be
    // gone all the same: if only the answer of a server got lost.)
    if let Err(e) = &removed
        && e.kind() == ErrorKind::PermissionDenied
    {
        if on(ident::can_be_fuse) {
            // (there, only this can tell whether it still is what we have linked)
            let _ = remove_old_name(to, from);
        } else if let Some(linked) = linked {
            unlink_again(to, &Ident::of(&linked));
        }
    }
    removed
}

/// Whether this error of [`link`] means that a file can't get a second name.
fn has_no_links(e: &io::Error) -> bool {
    const ENOTSUPP: i32 = 524; // (what the kernel makes of an NFS server's answer)
    // (EACCES is what sshfs makes of a server's EPERM. If the folder can't be written to, nothing else can be done either.)
    let no = [
        libc::EPERM,
        libc::EACCES,
        libc::EMLINK,
        libc::EOPNOTSUPP,
        libc::ENOSYS,
        ENOTSUPP,
    ];
    e.raw_os_error().is_some_and(|e| no.contains(&e))
}

/// Rename an item that isn't a folder, and reserve its new name with an empty file first.
fn rename_to_empty_file(from: &Path, to: &Path) -> io::Result<()> {
    // (Here the race could cost another process the file that it puts in the place of our
    // reservation right before the rename. No system call prevents that.)
    #[cfg(test)]
    if tests::is_odd(to, "full") {
        return Err(ErrorKind::StorageFull.into());
    }
    File::create_new(to)?;
    #[cfg(test)]
    tests::meanwhile(from, to);
    rename_to_reserved(from, to)
}

/// Give a file, or a link itself, a second name.
fn link(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    if let Some(done) = tests::odd_link(from, to) {
        return done;
    }
    #[cfg(test)]
    if let Some(error) = tests::answer(to, from) {
        return Err(io::Error::from_raw_os_error(error));
    }
    fs::hard_link(from, to)
}

/// Rename a file, also to another name of the same file.
fn rename_over(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    tests::before_odd_rename(from, to);
    fs::rename(from, to)
}

/// Rename a file where a second name can be given to it, but not be checked as in [`remove_old_name`]. It gets a hidden
/// name first, where nothing else replaces it. Then a link takes the name `to`, unless something has that. If this is
/// interrupted, the file can still have the hidden name.
fn rename_in_steps(from: &Path, to: &Path, links: Links) -> io::Result<()> {
    // (A new copy has one already. What only looks like one can be anybody's.)
    let is_own = made_up_names().contains(from);
    let hidden = if is_own {
        from.to_path_buf()
    } else {
        temp_name(from.parent().unwrap_or(Path::new("/")), from)
    };
    let _forget = Forget((!is_own).then(|| hidden.clone()));
    if links == Links::Unknown && !is_own && !can_have(from, &hidden)? {
        return rename_to_empty_file(from, to);
    }
    let first_step = match is_own {
        true => Ok(()),
        false => rename_aside(from, &hidden),
    };
    if let Err(e) = &first_step
        && e.kind() == ErrorKind::InvalidFilename
    {
        return rename_to_empty_file(from, to); // (the path would get too long)
    }
    let was_renamed = !is_own && first_step.is_ok();
    let was_refused = first_step.as_ref().is_err_and(is_refusal);
    #[cfg(test)]
    if was_renamed {
        tests::meanwhile(from, &hidden);
    }
    let result = match first_step.and_then(|()| rename_through(&hidden, to, links)) {
        Ok(false) => Ok(()),
        Ok(true) => match remove_name(&hidden) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                let (name, hidden) = (display_name(to), display_name(&hidden));
                Err(format!(
                    "{}. It is called “{name}” now, but also has the hidden name “{hidden}”",
                    io_msg(&e)
                ))
            }
            _ => Ok(()),
        },
        Err(e) => {
            let now = fs::symlink_metadata(&hidden);
            let isnt_there = now.is_err_and(|e| e.kind() == ErrorKind::NotFound);
            // (Another error of the first step can also be a lost answer of a server, and then this computer can still
            // remember that nothing had the hidden name.)
            if is_own || isnt_there && was_refused {
                return Err(e);
            }
            let where_now = match (!isnt_there).then(|| give_back(&hidden, from)) {
                // (somebody has renamed the folder around it, for example)
                None => {
                    let has = if was_renamed { "had" } else { "may have" };
                    let hidden = display_name(&hidden);
                    format!("It {has} the hidden name “{hidden}” after that")
                }
                Some(Ok(at)) if at == from => return Err(e),
                Some(Ok(at)) => format!(
                    "Another item has its old name, so it is called “{}” now",
                    display_name(&at)
                ),
                Some(Err(_)) => {
                    let has = if was_renamed { "has" } else { "may have" };
                    format!("It {has} the hidden name “{}” now", display_name(&hidden))
                }
            };
            Err(format!("{}. {where_now}", io_msg(&e)))
        }
    };
    // (Whoever gets a usual error may go on with `from`. So this says something else if that isn't this file any more.)
    result.map_err(io::Error::other)
}

/// Whether this file can have a second name, `hidden`, where that couldn't be tried with another one. Better as long as it
/// has its own name: maybe nothing new can be made there.
fn can_have(from: &Path, hidden: &Path) -> io::Result<bool> {
    if fs::symlink_metadata(from)?.permissions().readonly() {
        return Ok(false); // (Windows wouldn't remove that name again)
    }
    let linked = link(from, hidden);
    match &linked {
        // (or the path would get too long)
        Err(e) if has_no_links(e) || e.kind() == ErrorKind::InvalidFilename => return Ok(false),
        // (nothing was made, so what has the name by now is somebody else's)
        Err(e) if is_refusal(e) => return linked.map(|()| true),
        _ => {}
    }
    // After any other error, only the answer to the link can have got lost. Then the name is removed as well, but this
    // computer can still remember that nothing had it.
    match remove_name(hidden) {
        Err(e) if linked.is_err() || e.kind() != ErrorKind::NotFound => {
            let (why, hidden) = (
                io_msg(linked.as_ref().err().unwrap_or(&e)),
                display_name(hidden),
            );
            let has = format!("{why}. It can also have the hidden name “{hidden}” now");
            Err(io::Error::other(has))
        }
        _ => linked.map(|()| true),
    }
}

fn rename_aside(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    return tests::rename(from, to);
    #[cfg(not(test))]
    fs::rename(from, to)
}

/// Take a name out of [`made_up_names`] in the end.
struct Forget(Option<PathBuf>);
impl Drop for Forget {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            made_up_names().remove(p);
        }
    }
}

/// The steps of [`rename_in_steps`] between the first and the last one. Returns whether the file still has the name `hidden`
/// as well. After an error, the file isn't at `to`, or an answer of a server got lost.
fn rename_through(hidden: &Path, to: &Path, links: Links) -> io::Result<bool> {
    // (Another program can just have replaced it. Windows removes no name of a file that is only read.)
    let file = ident::look_anew(hidden)?;
    if !file.is_file() || links != Links::Odd && file.permissions().readonly() {
        return rename_to_empty_file(hidden, to).map(|()| false);
    }
    match link(hidden, to) {
        // (this one can't get a second name, for example because it is another user's)
        Err(e) if has_no_links(&e) => return rename_to_empty_file(hidden, to).map(|()| false),
        // (after other errors, it can be there all the same)
        done => done?,
    }
    #[cfg(test)]
    tests::meanwhile(to, to);
    // The file has its new name now. Who writes to it, replaces or removes it from here on would do so after any other
    // rename, too. But its last name must not go if a link has taken the new one: that can lead to an old name.
    match ident::look_anew(to) {
        Ok(now) if !now.is_file() => Err(ErrorKind::AlreadyExists.into()),
        Err(e) if e.kind() == ErrorKind::NotFound => Err(e),
        _ => Ok(true),
    }
}

/// Remove a name of a file that has another one.
fn remove_name(p: &Path) -> io::Result<()> {
    #[cfg(test)]
    if tests::keeps_name(p) {
        return Err(ErrorKind::PermissionDenied.into());
    }
    fs::remove_file(p)
}

/// What hard links do on a drive.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Links {
    /// What POSIX says, so that [`remove_old_name`] can go by them.
    Usual,
    /// A file can get a second name, but not all is as usual.
    Odd,
    /// A rename to another name of the same file removes the first one.
    Windows,
    /// There are none.
    None,
    /// It couldn't be tried.
    Unknown,
}

/// What hard links do on the FUSE drive with the folder of `file`. With sshfs, that is up to the server: on Windows, a
/// rename to another name of the same file removes the first name, and Macs make a second name of the file that a link
/// leads to, not of the link. This is tried in a hidden folder of our own.
fn links_at(file: &Path) -> Links {
    /// When it was tried, how long that took, and what came out.
    type Known = (Instant, Duration, Links);
    static KNOWN: LazyLock<Mutex<HashMap<(u64, PathBuf), Known>>> = LazyLock::new(Mutex::default);
    let known = || KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    let dir = file.parent().unwrap_or(Path::new("/"));
    // (A server can have a drive of another kind in any folder, and the path can lead through a folder that is only open
    // now. Without a number for the mount, which can be another one by the next time, it is tried each time.)
    let key = ident::mount_number(dir).zip(fs::canonicalize(dir).ok());
    let is_new = |(at, took, _): &Known| at.elapsed() < (*took * 20).max(Duration::from_secs(10));
    if let Some(key) = &key
        && let Some((.., links)) = known().get(key).filter(|known| is_new(known))
    {
        return *links;
    }
    let start = Instant::now();
    let own = passing_name(dir, Path::new("links"));
    #[cfg(test)]
    if tests::is_odd(dir, "full") {
        return Links::Unknown;
    }
    if fs::DirBuilder::new().mode(0o700).create(&own).is_err() {
        return Links::Unknown;
    }
    // (In the order in which they are removed: with an option of sshfs, a link without its file can't be. Nothing else has
    // these names, even if somebody puts another folder in the place of this one.)
    let number = own.file_name().unwrap_or_default().to_string_lossy();
    let names = ["link again", "link", "second", "first"].map(|name| format!("{name} of {number}"));
    let names = names.map(|name| own.join(name));
    let [link_again, link_to_it, second, first] = &names;
    // (what has something in it isn't from here)
    let is_ours = |m: &fs::Metadata| m.is_symlink() || m.is_file() && m.len() == 0;
    let remove = |name: &PathBuf| match fs::symlink_metadata(name)? {
        now if is_ours(&now) => fs::remove_file(name),
        _ => Err(ErrorKind::AlreadyExists.into()),
    };
    let is_made = || {
        #[cfg(test)]
        if tests::is_odd(first, "closed") {
            return false;
        }
        File::create_new(first).is_ok()
    };
    let try_out = || -> io::Result<Links> {
        rename_over(first, second)?;
        // (nothing should have happened, so both names are still there)
        match remove(first) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Links::Windows),
            done => done?,
        }
        std::os::unix::fs::symlink(second.file_name().unwrap_or_default(), link_to_it)?;
        link(link_to_it, link_again)?;
        let is_link = fs::symlink_metadata(link_again)?.is_symlink();
        Ok(if is_link { Links::Usual } else { Links::Odd })
    };
    let links = if is_made() {
        #[cfg(test)]
        tests::meanwhile(first, first);
        match link(first, second) {
            Ok(()) => try_out().unwrap_or(Links::Odd),
            Err(e) if has_no_links(&e) => Links::None,
            Err(_) => Links::Unknown,
        }
    } else {
        Links::Unknown
    };
    for name in &names {
        // (one can be there although the drive said no when it was made)
        let _ = remove(name);
    }
    let _ = fs::remove_dir(&own);
    if let Some(key) = key {
        let mut known = known();
        known.retain(|_, known| is_new(known));
        known.insert(key, (Instant::now(), start.elapsed(), links));
    }
    links
}

/// Remove the name `to`, which we have just given to the file `linked`, unless another program has
/// saved something there in the meantime.
fn unlink_again(to: &Path, linked: &Ident) {
    if ident::look_anew(to).is_ok_and(|now| linked.unchanged(&now)) {
        let _ = fs::remove_file(to);
    }
}

/// Remove the old name `from` of a file that is also called `to` now, unless another program has
/// replaced it in the meantime. On sshfs and some other FUSE file systems, each name has a number of
/// its own, which doesn't tell. But renaming does nothing if both names are of the same file. That is
/// tried with two temporary names, so that nothing is replaced or removed under a name of others.
/// Returns whether the old name is gone.
fn remove_old_name(from: &Path, to: &Path) -> io::Result<bool> {
    let dir = from.parent().unwrap_or(Path::new("/"));
    let [old, new] = [(); 2].map(|()| passing_name(dir, from));
    link(to, &new)?;
    if let Err(e) = fs::rename(from, &old) {
        let _ = fs::remove_file(&new);
        let is_gone = e.kind() == ErrorKind::NotFound;
        return if is_gone { Ok(true) } else { Err(e) };
    }
    if rename_over(&old, &new).is_err() {
        // (such as a folder, which has replaced the file)
        if give_back(&old, from).is_ok() {
            let _ = fs::remove_file(&new);
        }
    } else if fs::remove_file(&old).is_ok() {
        // the same file: both names were still there
        let _ = fs::remove_file(&new);
        return Ok(true);
    } else {
        // another one, which has replaced `new`
        let _ = give_back(&new, from);
    }
    Ok(false)
}

/// Give what another program has saved its name back. If that program has already saved the next version
/// there, it gets a name like a copy has, so that it doesn't stay hidden. Returns where it is now.
pub(super) fn give_back(item: &Path, name: &Path) -> io::Result<PathBuf> {
    let is_dir = fs::symlink_metadata(item).is_ok_and(|m| m.is_dir());
    let dir = name.parent().unwrap_or(Path::new("/"));
    let old = name.file_name().unwrap_or_default().to_string_lossy();
    let mut to = name.to_path_buf();
    for n in 0..10 {
        match rename_to_free(item, &to) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                // (sshfs can still know an item by this name that isn't there any more)
                let now = ident::LastLook::default().at(&to);
                let is_free = now.is_err_and(|e| e.kind() == ErrorKind::NotFound);
                if n > 0 || !is_free {
                    to = copy_name(dir, &old, is_dir);
                }
            }
            result => return result.map(|()| to),
        }
    }
    Err(ErrorKind::AlreadyExists.into())
}

/// Whether this error of a rename says that nothing was renamed, unlike a lost connection.
fn is_refusal(e: &io::Error) -> bool {
    use ErrorKind::*;
    matches!(
        e.kind(),
        NotFound
            | PermissionDenied
            | AlreadyExists
            | NotADirectory
            | IsADirectory
            | StaleNetworkFileHandle
            | DirectoryNotEmpty
            | InvalidInput
            | Unsupported
            | CrossesDevices
            | ResourceBusy
            | ExecutableFileBusy
            | ReadOnlyFilesystem
            | StorageFull
            | QuotaExceeded
    )
}

/// Rename `from` to `to`, where this process has just created an empty item. If that isn't there
/// any more, or the rename is refused, the name is given up again.
fn rename_to_reserved(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(not(test))]
    use fs::rename;
    #[cfg(test)]
    use tests::rename;
    // (without its number: sshfs has one for each name)
    let looks = |m: &fs::Metadata| {
        let ident = Ident {
            ino: 0,
            ..Ident::of(m)
        };
        (ident, m.file_type())
    };
    let before = ident::look_anew(from).map(|m| looks(&m));
    let reserved = fs::symlink_metadata(to)?;
    let is_ours = |now: &fs::Metadata| {
        now.dev() == reserved.dev()
            && now.ino() == reserved.ino()
            && (now.is_dir() || now.len() == 0)
    };
    // (first, as sshfs only asks its server when a file is opened)
    let has_writer = !reserved.is_dir() && ident::has_writer_here(to);
    match ident::look_anew(to) {
        Ok(now) if is_ours(&now) && !has_writer => {}
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e), // (no connection)
        _ => {
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                "Another item took this name meanwhile",
            ));
        }
    }
    let Err(e) = rename(from, to) else {
        return Ok(());
    };
    // It can be done all the same: if only the answer of a server got lost.
    let mut last_look = ident::LastLook::default();
    let now = last_look.at(to);
    if !now.as_ref().is_ok_and(is_ours) {
        let is_gone = last_look
            .at(from)
            .is_err_and(|e| e.kind() == ErrorKind::NotFound);
        let is_there = now.is_ok_and(|now| before.is_ok_and(|before| before == looks(&now)));
        return if is_gone && is_there { Ok(()) } else { Err(e) };
    }
    // Even now it can be the renamed file, as sshfs remembers the empty one for a while, or a slow
    // server can be about to do it. So it stays, unless the error says that nothing was renamed.
    if is_refusal(&e) {
        let _ = if reserved.is_dir() {
            fs::remove_dir(to) // (only an empty one)
        } else {
            fs::remove_file(to)
        };
    }
    Err(e)
}

fn file_times(meta: &fs::Metadata) -> FileTimes {
    let mut times = FileTimes::new();
    if let Ok(t) = meta.modified() {
        times = times.set_modified(t);
    }
    if let Ok(t) = meta.accessed() {
        times = times.set_accessed(t);
    }
    times
}

/// Set atime/mtime of `p` (not following symlinks) from `meta`.
fn set_times_nofollow(p: &Path, meta: &fs::Metadata) -> io::Result<()> {
    let c = cstr(p)?;
    let ts = [
        libc::timespec {
            tv_sec: meta.atime() as libc::time_t,
            tv_nsec: meta.atime_nsec() as _,
        },
        libc::timespec {
            tv_sec: meta.mtime() as libc::time_t,
            tv_nsec: meta.mtime_nsec() as _,
        },
    ];
    // SAFETY: valid C string and a 2-element timespec array as required by utimensat.
    if unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c.as_ptr(),
            ts.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
    {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A free hidden temporary name in `dir` derived from `like`'s file name. (Used with exclusive creation or
/// renames that replace nothing, so a race cannot clobber anything. sshfs has no such renames. But the
/// name has the number of this process in it and the microsecond in which that started, so nobody else
/// comes to it by accident.)
pub(super) fn temp_name(dir: &Path, like: &Path) -> PathBuf {
    let p = passing_name(dir, like);
    made_up_names().insert(p.clone());
    p
}

/// A [`temp_name`] for a moment, which isn't remembered: there can be one for each file of a large job.
pub(super) fn passing_name(dir: &Path, like: &Path) -> PathBuf {
    let base = like
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // (Samba can be set up to refuse all names that start with "._", which macOS gives)
    let base = base.trim_start_matches(['.', '_']);
    // counted in bytes, as the limit for a file name (255) is
    let base: String = base
        .char_indices()
        .take_while(|(i, c)| i + c.len_utf8() <= 100)
        .map(|(_, c)| c)
        .collect();
    loop {
        let n = first_number() + TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let p = dir.join(format!(".{base}.filespace-{}-{n}", std::process::id()));
        if !exists_nofollow(&p) {
            return p;
        }
    }
}

/// The number of the process that gave something this name and that of the name, if it is one of
/// [`temp_name`].
pub(crate) fn temp_name_owner(name: &str) -> Option<(u32, u64)> {
    temp_name_parts(name).map(|(_, pid, n)| (pid, n))
}

/// The same with what is in front of the numbers. (Before its first release, Filespace was called Cockpit.)
fn temp_name_parts(name: &str) -> Option<(&'static str, u32, u64)> {
    let name = name.strip_prefix('.')?;
    [".filespace-", COCKPIT].into_iter().find_map(|mark| {
        let (_, numbers) = name.rsplit_once(mark)?;
        let (pid, n) = numbers.split_once('-')?;
        Some((mark, pid.parse().ok()?, n.parse().ok()?))
    })
}
const COCKPIT: &str = ".cockpit-";

/// Whether `name` is a temporary one that was never changed back, because Filespace crashed or the
/// computer did. It can be all there is of a file that was being replaced.
pub(crate) fn is_leftover(name: &str, meta: &fs::Metadata) -> bool {
    let Some((mark, pid, n)) = temp_name_parts(name) else {
        return false;
    };
    let program = |process: String| fs::read(format!("/proc/{process}/comm")).ok();
    if mark == COCKPIT {
        let its = [&b"cockpit\n"[..], b"cockpit-gpui\n"];
        return program(pid.to_string()).is_none_or(|name| !its.contains(&&name[..]));
    }
    if pid == std::process::id() {
        // Each run can have the same number if it has a container of its own, as with Flatpak. (The
        // time alone doesn't tell: on FAT and sshfs, it is the one that a copy has from its original.)
        return n < first_number() && meta.ctime() < STARTED.as_secs() as i64;
    }
    program(pid.to_string()).is_none_or(|name| Some(name) != program("self".into()))
}

/// When this process started to work with files, since 1970.
static STARTED: LazyLock<Duration> = LazyLock::new(|| {
    let time = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    time.unwrap_or_default()
});

/// Where the numbers in the temporary names of this process start: after those of any earlier one.
fn first_number() -> u64 {
    STARTED.as_micros() as u64
}

/// Whether what is made in the folder `dir` should have its final name from the start. gvfs renames
/// files on phones, cameras and OneDrive by copying them once more. And with SELinux, items get a
/// label by their name when they are made in the home folder, without which “.ssh” doesn't work, for
/// example.
fn names_matter(dir: &Path) -> bool {
    let dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.into());
    let mut parts = dir.iter().map(OsStrExt::as_bytes);
    let on_device =
        parts.any(|part| part.starts_with(b"onedrive:host=")) || devices::is_on_device(&dir);
    let is_home = || dirs::home_dir().and_then(|home| fs::canonicalize(home).ok()) == Some(dir);
    on_device || Path::new("/sys/fs/selinux/enforce").exists() && is_home()
}

/// Does this open folder belong to the user with the number `user`? On some drives, everything of
/// theirs has another owner; a file that is created in it for a moment tells which. `Err` if there
/// is no room for that. (Who may not create one doesn't own it.)
pub(super) fn is_own(dir: &File, user: u32) -> io::Result<bool> {
    let owner = |f: &File| f.metadata().map(|m| m.uid());
    let uid = owner(dir)?;
    if uid == user {
        return Ok(true);
    }
    let probe = temp_name(&ident::open_path(dir), Path::new("owner"));
    let file = File::create_new(&probe);
    #[cfg(test)]
    let file = match fs::read_link(ident::open_path(dir)) {
        Ok(at) if FULL.lock().contains(&at) => {
            fs::remove_file(&probe)?;
            Err(io::Error::from_raw_os_error(libc::ENOSPC))
        }
        _ => file,
    };
    let file = match file {
        Ok(file) => file,
        Err(e) if matches!(e.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded) => {
            return Err(e);
        }
        Err(_) => return Ok(false),
    };
    let same = owner(&file).map(|user| user == uid);
    drop(file); // (NFS only renames one that is still open)
    let _ = fs::remove_file(&probe);
    same
}

/// Folders in which tests can't create anything more.
#[cfg(test)]
pub(super) static FULL: parking_lot::Mutex<Vec<PathBuf>> = parking_lot::Mutex::new(Vec::new());

/// Open the folder `p` itself, not one that a symlink leads to.
pub(super) fn open_dir(p: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(p)
}

/// Is the open folder `dir` still the one at `p`?
fn is_at(dir: &File, p: &Path) -> bool {
    let known = dir.metadata().map(|m| Ident::of(&m));
    known.is_ok_and(|dir| fs::symlink_metadata(p).is_ok_and(|now| dir.same_object(&now)))
}

/// Give `tmp`, an item of the user stuck under a hidden temporary name, a visible one derived from
/// `like`'s file name. Returns where it is now.
fn show_again(tmp: &Path, like: &Path) -> PathBuf {
    let dir = tmp.parent().unwrap_or(Path::new("/"));
    let name = like.file_name().unwrap_or_default().to_string_lossy();
    let name = templates::tagged(&name, "", ""); // (a replaced invalid byte is longer)
    for _ in 0..10 {
        let to = templates::unique_name(dir, &name);
        match rename_noreplace(tmp, &to) {
            Ok(()) => return to,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {} // (taken just now)
            Err(_) => break,
        }
    }
    tmp.to_path_buf()
}

/// Like `templates::unique_name` but without splitting an "extension" off folder names.
fn unique_dir_name(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if devices::is_free(&first) {
        return first;
    }
    (2u64..)
        .map(|n| dir.join(templates::tagged(name, &format!(" ({n})"), "")))
        .find(|p| devices::is_free(p))
        .unwrap()
}

/// "name (copy).ext", then "name (copy 2).ext", ... in `dir`. An existing "(copy N)" suffix
/// on the source name is replaced rather than stacked.
pub fn copy_name(dir: &Path, name: &str, is_dir: bool) -> PathBuf {
    let (stem, ext) = if is_dir {
        (name, "")
    } else {
        templates::split_name(name)
    };
    let base = strip_copy_suffix(stem);
    let first = dir.join(templates::tagged(base, " (copy)", ext));
    if devices::is_free(&first) {
        return first;
    }
    (2u64..)
        .map(|n| dir.join(templates::tagged(base, &format!(" (copy {n})"), ext)))
        .find(|p| devices::is_free(p))
        .unwrap()
}

fn strip_copy_suffix(stem: &str) -> &str {
    if let Some(s) = stem.strip_suffix(" (copy)") {
        return s;
    }
    if let Some(rest) = stem.strip_suffix(')')
        && let Some(i) = rest.rfind(" (copy ")
        && rest[i + 7..].chars().all(|c| c.is_ascii_digit())
        && i + 7 < rest.len()
    {
        return &stem[..i];
    }
    stem
}

/// Absolute, lexically cleaned path with its longest existing prefix canonicalized.
#[allow(dead_code)] // public helper kept for path-level checks (see `is_within`)
pub fn normalize(p: &Path) -> PathBuf {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let mut clean = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::ParentDir => {
                clean.pop();
            }
            Component::CurDir => {}
            other => clean.push(other.as_os_str()),
        }
    }
    let mut existing = clean.clone();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(c) = fs::canonicalize(&existing) {
            let mut out = c;
            for r in rest.iter().rev() {
                out.push(r);
            }
            return out;
        }
        match existing.file_name() {
            Some(n) => rest.push(n.to_os_string()),
            None => return clean,
        }
        if !existing.pop() {
            return clean;
        }
    }
}

/// Validate proposed renames before commit. Returns one entry per item: `None` = OK, or an
/// error message (empty name, contains '/', "." or "..", NUL, duplicate within the batch,
/// collides with an existing file not itself being renamed, too long (>255 bytes)).
pub fn validate_renames(items: &[(PathBuf, String)]) -> Vec<Option<String>> {
    let mut errs: Vec<Option<String>> = items
        .iter()
        .map(|(_, name)| {
            if name.trim().is_empty() {
                Some("Name cannot be empty".to_string())
            } else if name == "." || name == ".." {
                Some("“.” and “..” are reserved names".to_string())
            } else if name.contains('/') {
                Some("Name cannot contain “/”".to_string())
            } else if name.contains('\0') {
                Some("Name cannot contain NUL characters".to_string())
            } else if name.len() > 255 {
                Some(format!("Name is too long ({} bytes, max 255)", name.len()))
            } else {
                None
            }
        })
        .collect();
    let targets: Vec<PathBuf> = items.iter().map(|(p, n)| p.with_file_name(n)).collect();
    // duplicates within the batch (among items with otherwise valid names)
    let basic_ok: Vec<bool> = errs.iter().map(|e| e.is_none()).collect();
    for i in 0..items.len() {
        if !basic_ok[i] {
            continue;
        }
        if (0..items.len()).any(|j| j != i && basic_ok[j] && targets[j] == targets[i]) {
            errs[i] = Some(format!("Another item would also be named “{}”", items[i].1));
        }
    }
    // collisions with existing items that stay where they are (iterate: an item that fails
    // keeps its name, which may in turn block another rename)
    loop {
        let mut changed = false;
        for i in 0..items.len() {
            if errs[i].is_some() {
                continue;
            }
            let (src, name) = &items[i];
            let dst = &targets[i];
            if dst == src {
                continue;
            }
            let Ok(dm) = fs::symlink_metadata(dst) else {
                continue;
            };
            let vacated = items
                .iter()
                .enumerate()
                .any(|(j, (s, _))| j != i && s == dst && errs[j].is_none() && targets[j] != *s);
            if vacated {
                continue;
            }
            // case-only rename on a case-insensitive filesystem: the "existing" item is itself
            let same = fs::symlink_metadata(src)
                .is_ok_and(|sm| sm.dev() == dm.dev() && sm.ino() == dm.ino());
            if same {
                continue;
            }
            errs[i] = Some(format!("“{name}” already exists"));
            changed = true;
        }
        if !changed {
            break;
        }
    }
    errs
}

/// Is `inner` equal to or inside `outer`, by path? Compares normalized paths (absolute, `..`
/// resolved, symlinks of existing parts resolved). The engine itself uses the identity-based
/// `ops_ident::dir_is_ancestor_of` (bind-mount aliases, symlinks before `..`); this remains for
/// path-level UI checks.
#[allow(dead_code)] // kept for API compatibility; the engine uses the identity walk
pub fn is_within(inner: &Path, outer: &Path) -> bool {
    normalize(inner).starts_with(normalize(outer))
}

#[cfg(test)]
pub mod tests {
    mod media;
    mod random;
    use super::*;
    use crate::fs::devices::tests::{Phone, phone};
    use std::os::unix::fs::symlink;
    use std::os::unix::process::parent_id;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let t = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let p = std::env::temp_dir().join(format!(
                "filespace-ops-{tag}-{}-{n}-{t}",
                std::process::id()
            ));
            fs::create_dir(&p).unwrap();
            TempDir(fs::canonicalize(&p).unwrap())
        }
        fn p(&self, rel: &str) -> PathBuf {
            self.0.join(rel)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write(p: &Path, s: &str) {
        if let Some(d) = p.parent() {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(p, s).unwrap();
    }

    fn read(p: &Path) -> String {
        fs::read_to_string(p).unwrap()
    }

    fn svc() -> OpService {
        OpService::new(egui::Context::default())
    }

    struct Done {
        state: JobState,
        status: JobStatus,
        touched: Vec<PathBuf>,
        created: Vec<PathBuf>,
        remapped: Vec<(PathBuf, PathBuf)>,
        undo: Option<UndoRecord>,
    }

    /// Wait for job `id`, answering conflicts with `answers` in order.
    fn wait_with(s: &mut OpService, id: JobId, answers: &[(ConflictChoice, bool)]) -> Done {
        // (each file has to reach the disk, and other programs can keep that busy)
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut answers = answers.iter();
        let mut asked: Option<Conflict> = None;
        loop {
            assert!(Instant::now() < deadline, "job timed out");
            let status = s
                .jobs()
                .into_iter()
                .find(|j| j.id == id)
                .expect("job present");
            if let JobState::AwaitingDecision(c) = &status.state {
                if asked.as_ref() != Some(c) {
                    asked = Some(c.clone());
                    // (no answer left: the test cancels or the deadline catches it)
                    if let Some(&(ch, all)) = answers.next() {
                        s.resolve(id, ch, all);
                    }
                }
            } else {
                asked = None;
            }
            if status.state.is_finished() {
                for ev in s.poll() {
                    let OpEvent::Finished {
                        id: eid,
                        state,
                        touched_dirs,
                        created,
                        undo,
                        remapped,
                    } = ev;
                    if eid == id {
                        return Done {
                            state,
                            status,
                            touched: touched_dirs,
                            created,
                            remapped,
                            undo,
                        };
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn run(s: &mut OpService, req: OpRequest) -> Done {
        let id = s.submit(req);
        wait_with(s, id, &[])
    }

    #[test]
    fn undo_created_files_preserves_edits_and_replacements() {
        let t = TempDir::new("undo-identities");
        for name in ["edited", "replaced", "unchanged"] {
            write(&t.p(&format!("src/{name}")), "original");
        }
        fs::create_dir(t.p("dst")).unwrap();
        let mut s = svc();
        let d = run(
            &mut s,
            OpRequest::Copy {
                sources: ["edited", "replaced", "unchanged"]
                    .map(|name| t.p(&format!("src/{name}")))
                    .to_vec(),
                dest_dir: t.p("dst"),
            },
        );
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        write(&t.p("dst/edited"), "user edits after the copy");
        let modified = fs::metadata(t.p("dst/replaced"))
            .unwrap()
            .modified()
            .unwrap();
        // Keep the old inode allocated; give its replacement the same size and mtime.
        fs::rename(t.p("dst/replaced"), t.p("saved-copy")).unwrap();
        write(&t.p("dst/replaced"), "original");
        File::open(t.p("dst/replaced"))
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let id = s.undo(d.undo.unwrap());
        let d = wait_with(&mut s, id, &[]);
        assert_eq!(read(&t.p("dst/edited")), "user edits after the copy");
        assert_eq!(read(&t.p("dst/replaced")), "original");
        assert!(!t.p("dst/unchanged").exists());
        assert_eq!(d.state, JobState::Partial);
        assert_eq!(d.status.errors.len(), 2, "{:?}", d.status.errors);
    }

    #[test]
    fn undo_overwritten_copy_preserves_later_edits_and_original_trash_entry() {
        let t = TempDir::new("undo-overwrite-identity");
        write(&t.p("src/file"), "incoming");
        write(&t.p("dst/file"), "original destination");
        let mut s = svc();
        let id = s.submit(OpRequest::Copy {
            sources: vec![t.p("src/file")],
            dest_dir: t.p("dst"),
        });
        let d = wait_with(&mut s, id, &[(ConflictChoice::Overwrite, false)]);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        let Some(UndoRecord::Replaced { replaced, .. }) = &d.undo else {
            panic!("expected overwrite undo")
        };
        let original = replaced[0].clone();
        write(&t.p("dst/file"), "edited after overwriting");
        let id = s.undo(d.undo.unwrap());
        let d = wait_with(&mut s, id, &[]);
        assert_eq!(read(&t.p("dst/file")), "edited after overwriting");
        assert!(!d.status.errors.is_empty());
        assert!(
            trash_bk::list()
                .unwrap()
                .iter()
                .any(|item| item.id == original.id)
        );
        // The original destination remains recoverable after the refused undo.
        fs::rename(t.p("dst/file"), t.p("saved-edits")).unwrap();
        let id = s.undo(UndoRecord::TrashEntries(vec![original]));
        let restored = wait_with(&mut s, id, &[]);
        assert_eq!(
            restored.state,
            JobState::Completed,
            "{:?}",
            restored.status.errors
        );
        assert_eq!(read(&t.p("dst/file")), "original destination");
        assert_eq!(read(&t.p("saved-edits")), "edited after overwriting");
    }

    #[test]
    fn copy_tree_preserves_content_mode_mtime_and_links() {
        let t = TempDir::new("copy");
        write(&t.p("src/a.txt"), "hello");
        write(&t.p("src/sub/b.bin"), &"x".repeat(3 << 20));
        fs::set_permissions(t.p("src/a.txt"), fs::Permissions::from_mode(0o750)).unwrap();
        symlink("a.txt", t.p("src/link")).unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        File::options()
            .write(true)
            .open(t.p("src/a.txt"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        fs::create_dir(t.p("dest")).unwrap();

        let mut s = svc();
        let d = run(
            &mut s,
            OpRequest::Copy {
                sources: vec![t.p("src")],
                dest_dir: t.p("dest"),
            },
        );
        assert_eq!(d.state, JobState::Completed);
        assert_eq!(read(&t.p("dest/src/a.txt")), "hello");
        assert_eq!(
            fs::metadata(t.p("dest/src/sub/b.bin")).unwrap().len(),
            3 << 20
        );
        assert_eq!(
            fs::metadata(t.p("dest/src/a.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o750
        );
        assert_eq!(
            fs::metadata(t.p("dest/src/a.txt"))
                .unwrap()
                .modified()
                .unwrap(),
            old
        );
        assert_eq!(
            fs::read_link(t.p("dest/src/link")).unwrap(),
            PathBuf::from("a.txt")
        );
        assert_eq!(d.status.done_bytes, d.status.total_bytes);
        assert_eq!(d.status.total_bytes, 5 + (3 << 20));
        assert_eq!(d.created, vec![t.p("dest/src")]);
        assert!(d.touched.contains(&t.p("dest")) && d.touched.contains(&t.0));
        assert_eq!(
            d.undo,
            Some(UndoRecord::Created(vec![(
                t.p("dest/src"),
                Ident::lstat(&t.p("dest/src")).unwrap()
            )]))
        );
        assert!(t.p("src/a.txt").exists());
    }

    #[test]
    fn copy_into_itself_rejected() {
        let t = TempDir::new("self");
        write(&t.p("a/f"), "1");
        fs::create_dir(t.p("a/inner")).unwrap();
        let mut s = svc();
        let d = run(
            &mut s,
            OpRequest::Copy {
                sources: vec![t.p("a")],
                dest_dir: t.p("a/inner"),
            },
        );
        match d.state {
            JobState::Failed(m) => assert!(m.contains("into itself"), "{m}"),
            other => panic!("{other:?}"),
        }
        let d = run(
            &mut s,
            OpRequest::Move {
                sources: vec![t.p("a")],
                dest_dir: t.p("a/./inner/.."),
            },
        );
        assert!(matches!(d.state, JobState::Failed(_)));
        assert!(t.p("a/f").exists());
        let d = run(
            &mut s,
            OpRequest::Copy {
                sources: vec![t.p("a/f")],
                dest_dir: t.p("missing"),
            },
        );
        match d.state {
            JobState::Failed(m) => assert!(m.contains("does not exist"), "{m}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn copy_into_same_dir_makes_copy_names() {
        let t = TempDir::new("samedir");
        write(&t.p("doc.txt"), "x");
        fs::create_dir(t.p("folder.v2")).unwrap();
        let mut s = svc();
        let d = run(
            &mut s,
            OpRequest::Copy {
                sources: vec![t.p("doc.txt"), t.p("folder.v2")],
                dest_dir: t.0.clone(),
            },
        );
        assert_eq!(d.state, JobState::Completed);
        assert!(t.p("doc (copy).txt").exists());
        assert!(t.p("folder.v2 (copy)").is_dir());
        let d = run(
            &mut s,
            OpRequest::Duplicate {
                sources: vec![t.p("doc.txt"), t.p("doc (copy).txt")],
            },
        );
        assert_eq!(d.state, JobState::Completed);
        assert!(t.p("doc (copy 2).txt").exists());
        assert!(t.p("doc (copy 3).txt").exists());
        assert_eq!(
            d.created,
            vec![t.p("doc (copy 2).txt"), t.p("doc (copy 3).txt")]
        );
    }

    /// Filespace could crash at any moment, and an unfinished copy must not look like a whole one.
    #[test]
    fn a_copy_gets_its_name_when_it_is_whole() {
        let t = TempDir::new("whole");
        for i in 0..200 {
            write(&t.p(&format!("src/folder/sub/{i}")), "some text");
        }
        fs::write(t.p("src/file"), vec![7; 20 << 20]).unwrap();
        fs::create_dir_all(t.p("dst")).unwrap();
        let size = |p: &Path| -> u64 {
            let items = walkdir::WalkDir::new(p).into_iter().map(Result::unwrap);
            let files = items.filter(|e| e.file_type().is_file());
            files.map(|e| e.metadata().unwrap().len()).sum()
        };
        let sources = || vec![t.p("src/folder"), t.p("src/file")];
        let copy = OpRequest::Copy {
            sources: sources(),
            dest_dir: t.p("dst"),
        };
        let duplicate = OpRequest::Duplicate { sources: sources() };
        for (request, names) in [
            (copy, ["dst/folder", "dst/file"]),
            (duplicate, ["src/folder (copy)", "src/file (copy)"]),
        ] {
            let mut s = svc();
            let id = s.submit(request);
            let deadline = Instant::now() + Duration::from_secs(20);
            for (name, src) in names.into_iter().zip(sources()) {
                while !t.p(name).exists() {
                    assert!(Instant::now() < deadline, "no {name}");
                }
                assert_eq!(size(&t.p(name)), size(&src), "{name}");
            }
            let d = wait_with(&mut s, id, &[]);
            assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
            assert_eq!(d.created, names.map(|name| t.p(name)));
        }
        assert_eq!(fs::read_dir(t.p("dst")).unwrap().count(), 2);
        assert_eq!(fs::read_dir(t.p("src")).unwrap().count(), 4);
    }

    /// Another program takes the name of a copy that is still being made.
    #[test]
    fn a_name_taken_while_copying_is_left_alone() {
        let t = TempDir::new("taken");
        fs::create_dir_all(t.p("src")).unwrap();
        fs::create_dir_all(t.p("dst")).unwrap();
        fs::write(t.p("src/f"), vec![7; 20 << 20]).unwrap();
        let sources = || vec![t.p("src/f")];
        let copy = OpRequest::Copy {
            sources: sources(),
            dest_dir: t.p("dst"),
        };
        let duplicate = OpRequest::Duplicate { sources: sources() };
        for (request, name, next) in [
            (copy, "dst/f", "dst/f (2)"),
            (duplicate, "src/f (copy)", "src/f (copy 2)"),
        ] {
            let (name, next) = (t.p(name), t.p(next));
            let is_copy = |e: fs::DirEntry| e.file_name().as_bytes().starts_with(b".f");
            let is_copying = || {
                let mut items = fs::read_dir(name.parent().unwrap()).unwrap().flatten();
                items.any(is_copy)
            };
            // (the copying takes long enough for the other program, nearly always)
            let done = (0..20).find_map(|_| {
                let over = AtomicBool::new(false);
                let (d, was_first) = std::thread::scope(|scope| {
                    let other = scope.spawn(|| {
                        while !is_copying() && !over.load(Ordering::Relaxed) {
                            std::hint::spin_loop();
                        }
                        let file = File::create_new(&name);
                        file.is_ok_and(|mut f| f.write_all(b"other").is_ok())
                    });
                    let mut s = svc();
                    let id = s.submit(request.clone());
                    let d = wait_with(&mut s, id, &[(ConflictChoice::KeepBoth, false)]);
                    over.store(true, Ordering::Relaxed);
                    (d, other.join().unwrap())
                });
                if !was_first {
                    fs::remove_file(&name).unwrap();
                }
                was_first.then_some(d)
            });
            let d = done.expect("the other program was always late");
            assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
            assert_eq!(read(&name), "other");
            assert_eq!(fs::metadata(&next).unwrap().len(), 20 << 20);
            assert_eq!(d.created, [next]);
            assert!(!is_copying());
        }
    }

    #[test]
    fn duplicate_naming() {
        let t = TempDir::new("dupname");
        assert_eq!(copy_name(&t.0, "a.tar.gz", false), t.p("a (copy).tar.gz"));
        write(&t.p("a (copy).tar.gz"), "");
        assert_eq!(copy_name(&t.0, "a.tar.gz", false), t.p("a (copy 2).tar.gz"));
        assert_eq!(
            copy_name(&t.0, "a (copy).tar.gz", false),
            t.p("a (copy 2).tar.gz")
        );
        assert_eq!(copy_name(&t.0, ".bashrc", false), t.p(".bashrc (copy)"));
        assert_eq!(copy_name(&t.0, "Dir.d", true), t.p("Dir.d (copy)"));
        assert_eq!(strip_copy_suffix("x (copy 12)"), "x");
        assert_eq!(strip_copy_suffix("x (copy me)"), "x (copy me)");
        assert_eq!(strip_copy_suffix("x (copy )"), "x (copy )");
    }

    #[test]
    fn move_same_fs_and_undo() {
        let t = TempDir::new("move");
        write(&t.p("a/one.txt"), "1");
        write(&t.p("a/dir/two.txt"), "2");
        fs::create_dir(t.p("b")).unwrap();
        let mut s = svc();
        let d = run(
            &mut s,
            OpRequest::Move {
                sources: vec![t.p("a/one.txt"), t.p("a/dir")],
                dest_dir: t.p("b"),
            },
        );
        assert_eq!(d.state, JobState::Completed);
        assert!(!t.p("a/one.txt").exists() && !t.p("a/dir").exists());
        assert_eq!(read(&t.p("b/dir/two.txt")), "2");
        assert_eq!(d.created, vec![t.p("b/one.txt"), t.p("b/dir")]);
        assert_eq!(
            d.remapped,
            vec![
                (t.p("b/one.txt"), t.p("a/one.txt")),
                (t.p("b/dir"), t.p("a/dir"))
            ]
        );
        let undo = d.undo.expect("undo");
        assert_eq!(
            undo,
            UndoRecord::Moves {
                moves: vec![
                    (t.p("b/one.txt"), t.p("a/one.txt")),
                    (t.p("b/dir"), t.p("a/dir"))
                ],
                folders: vec![],
                in_part: vec![]
            }
        );
        let id = s.undo(undo);
        let d = wait_with(&mut s, id, &[]);
        assert_eq!(d.state, JobState::Completed);
        assert_eq!(
            d.remapped,
            vec![
                (t.p("a/dir"), t.p("b/dir")),
                (t.p("a/one.txt"), t.p("b/one.txt"))
            ]
        );
        assert!(d.undo.is_none());
        assert_eq!(read(&t.p("a/one.txt")), "1");
        assert_eq!(read(&t.p("a/dir/two.txt")), "2");
        // moving into the folder it is already in is a no-op
        let d = run(
            &mut s,
            OpRequest::Move {
                sources: vec![t.p("a/one.txt")],
                dest_dir: t.p("a"),
            },
        );
        assert_eq!(d.state, JobState::Completed);
        assert!(t.p("a/one.txt").exists());
        assert!(d.undo.is_none());
    }

    #[test]
    fn conflict_keep_both_skip_overwrite() {
        let t = TempDir::new("conflict");
        write(&t.p("src/f.txt"), "new");
        write(&t.p("src/g.txt"), "new-g");
        write(&t.p("dst/f.txt"), "old");
        write(&t.p("dst/g.txt"), "old-g");
        let mut s = svc();
        let id = s.submit(OpRequest::Copy {
            sources: vec![t.p("src/f.txt"), t.p("src/g.txt")],
            dest_dir: t.p("dst"),
        });
        let d = wait_with(
            &mut s,
            id,
            &[
                (ConflictChoice::KeepBoth, false),
                (ConflictChoice::Skip, false),
            ],
        );
        assert_eq!(d.state, JobState::Partial);
        assert_eq!(read(&t.p("dst/f.txt")), "old");
        assert_eq!(read(&t.p("dst/f (2).txt")), "new");
        assert_eq!(read(&t.p("dst/g.txt")), "old-g");
        assert_eq!(d.status.skipped, vec![t.p("src/g.txt")]);
        assert_eq!(d.created, vec![t.p("dst/f (2).txt")]);

        // overwrite with apply-to-all: one question for two conflicts
        let id = s.submit(OpRequest::Copy {
            sources: vec![t.p("src/f.txt"), t.p("src/g.txt")],
            dest_dir: t.p("dst"),
        });
        let d = wait_with(&mut s, id, &[(ConflictChoice::Overwrite, true)]);
        assert_eq!(d.state, JobState::Completed);
        assert_eq!(read(&t.p("dst/f.txt")), "new");
        assert_eq!(read(&t.p("dst/g.txt")), "new-g");
        // the old versions went to the (fake) trash; undo trashes the incoming copies and
        // brings the old versions back
        let Some(UndoRecord::Replaced {
            moves,
            created,
            replaced,
            ..
        }) = d.undo.clone()
        else {
            panic!("{:?}", d.undo)
        };
        assert!(moves.is_empty());
        let created_paths: Vec<_> = created.iter().map(|(path, _)| path.clone()).collect();
        assert_eq!(created_paths, vec![t.p("dst/f.txt"), t.p("dst/g.txt")]);
        assert_eq!(
            replaced
                .iter()
                .map(|r| r.original.clone())
                .collect::<Vec<_>>(),
            created_paths
        );
        // no temp files left behind
        let names: Vec<_> = fs::read_dir(t.p("dst"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(names.len(), 3, "{names:?}");
        let id = s.undo(d.undo.unwrap());
        let d = wait_with(&mut s, id, &[]);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert_eq!(read(&t.p("dst/f.txt")), "old");
        assert_eq!(read(&t.p("dst/g.txt")), "old-g");
    }

    #[test]
    fn conflict_cancel_and_merge() {
        let t = TempDir::new("merge");
        write(&t.p("src/d/a.txt"), "A");
        write(&t.p("src/d/same.txt"), "new");
        write(&t.p("dst/d/b.txt"), "B");
        write(&t.p("dst/d/same.txt"), "old");
        let mut s = svc();
        let id = s.submit(OpRequest::Copy {
            sources: vec![t.p("src/d")],
            dest_dir: t.p("dst"),
        });
        let d = wait_with(&mut s, id, &[(ConflictChoice::Cancel, false)]);
        assert_eq!(d.state, JobState::Canceled);
        assert!(!t.p("dst/d/a.txt").exists());

        // merge (move): nested conflict answered with Overwrite
        let id = s.submit(OpRequest::Move {
            sources: vec![t.p("src/d")],
            dest_dir: t.p("dst"),
        });
        let d = wait_with(
            &mut s,
            id,
            &[
                (ConflictChoice::Merge, false),
                (ConflictChoice::Overwrite, false),
            ],
        );
        assert_eq!(d.state, JobState::Completed);
        assert_eq!(read(&t.p("dst/d/a.txt")), "A");
        assert_eq!(read(&t.p("dst/d/b.txt")), "B");
        assert_eq!(read(&t.p("dst/d/same.txt")), "new");
        assert!(!t.p("src/d").exists());
    }

    #[test]
    fn overwrite_dir_with_file_and_merge_skip_keeps_source() {
        let t = TempDir::new("ow");
        write(&t.p("src/x"), "file");
        write(&t.p("dst/x/inner"), "dir");
        write(&t.p("src/m/keep.txt"), "k");
        write(&t.p("dst/m/keep.txt"), "other");
        let mut s = svc();
        let id = s.submit(OpRequest::Move {
            sources: vec![t.p("src/x"), t.p("src/m")],
            dest_dir: t.p("dst"),
        });
        let d = wait_with(
            &mut s,
            id,
            &[
                (ConflictChoice::Overwrite, false),
                (ConflictChoice::Merge, false),
                (ConflictChoice::Skip, false),
            ],
        );
        assert_eq!(d.state, JobState::Partial);
        assert_eq!(read(&t.p("dst/x")), "file");
        // the skipped child stays in the source; its folder is not deleted
        assert_eq!(read(&t.p("src/m/keep.txt")), "k");
        assert_eq!(read(&t.p("dst/m/keep.txt")), "other");
    }

    #[test]
    fn rename_swap_cycle_and_undo() {
        let t = TempDir::new("swap");
        write(&t.p("A"), "a");
        write(&t.p("B"), "b");
        write(&t.p("C"), "c");
        let mut s = svc();
        // A→B, B→A (swap) and C→D
        let d = run(
            &mut s,
            OpRequest::Rename {
                items: vec![
                    (t.p("A"), "B".into()),
                    (t.p("B"), "A".into()),
                    (t.p("C"), "D".into()),
                ],
            },
        );
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert_eq!(read(&t.p("B")), "a");
        assert_eq!(read(&t.p("A")), "b");
        assert_eq!(read(&t.p("D")), "c");
        let names: Vec<_> = fs::read_dir(&t.0)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(names.len(), 3, "{names:?}");
        let undo = d.undo.expect("undo");
        let id = s.undo(undo);
        let d = wait_with(&mut s, id, &[]);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert_eq!(read(&t.p("A")), "a");
        assert_eq!(read(&t.p("B")), "b");
        assert_eq!(read(&t.p("C")), "c");
        assert!(!t.p("D").exists());

        // chain A→B, B→C, C→D... with D free
        let d = run(
            &mut s,
            OpRequest::Rename {
                items: vec![
                    (t.p("A"), "B".into()),
                    (t.p("B"), "C".into()),
                    (t.p("C"), "D".into()),
                ],
            },
        );
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert_eq!(
            (read(&t.p("B")), read(&t.p("C")), read(&t.p("D"))),
            ("a".into(), "b".into(), "c".into())
        );
    }

    #[test]
    fn rename_errors_partial() {
        let t = TempDir::new("renerr");
        write(&t.p("a"), "a");
        write(&t.p("b"), "b");
        write(&t.p("taken"), "t");
        let mut s = svc();
        let d = run(
            &mut s,
            OpRequest::Rename {
                items: vec![(t.p("a"), "taken".into()), (t.p("b"), "b2".into())],
            },
        );
        assert_eq!(d.state, JobState::Partial);
        assert_eq!(d.status.errors.len(), 1);
        assert!(t.p("b2").exists() && t.p("a").exists());
        let d = run(
            &mut s,
            OpRequest::Rename {
                items: vec![(t.p("a"), "x/y".into())],
            },
        );
        assert!(matches!(d.state, JobState::Failed(ref m) if m.contains("/")));
    }

    #[test]
    fn validation_messages() {
        let t = TempDir::new("valid");
        write(&t.p("a"), "");
        write(&t.p("b"), "");
        write(&t.p("c"), "");
        write(&t.p("existing"), "");
        let v = validate_renames(&[
            (t.p("a"), "".into()),
            (t.p("a"), "x/y".into()),
            (t.p("a"), "..".into()),
            (t.p("a"), "nul\0".into()),
            (t.p("a"), "n".repeat(256)),
            (t.p("a"), "existing".into()),
        ]);
        assert!(v[0].as_ref().unwrap().contains("empty"));
        assert!(v[1].as_ref().unwrap().contains("/"));
        assert!(v[2].as_ref().unwrap().contains("reserved"));
        assert!(v[3].as_ref().unwrap().contains("NUL"));
        assert!(v[4].as_ref().unwrap().contains("too long"));
        assert!(v[5].as_ref().unwrap().contains("already exists"));
        // duplicates within the batch
        let v = validate_renames(&[
            (t.p("a"), "z".into()),
            (t.p("b"), "z".into()),
            (t.p("c"), "c".into()),
        ]);
        assert!(v[0].as_ref().unwrap().contains("Another item"));
        assert!(v[1].is_some());
        assert!(v[2].is_none());
        // swap is fine; rename onto an item that is itself renamed is fine
        let v = validate_renames(&[(t.p("a"), "b".into()), (t.p("b"), "a".into())]);
        assert_eq!(v, vec![None, None]);
        // ... unless that item's own rename is invalid (it stays put)
        let v = validate_renames(&[(t.p("a"), "b".into()), (t.p("b"), "".into())]);
        assert!(v[0].as_ref().unwrap().contains("already exists"));
        assert_eq!(validate_renames(&[(t.p("a"), "n".repeat(255))]), vec![None]);
    }

    #[test]
    fn within_checks() {
        let t = TempDir::new("within");
        fs::create_dir_all(t.p("a/b")).unwrap();
        symlink(t.p("a"), t.p("alias")).unwrap();
        assert!(is_within(&t.p("a/b"), &t.p("a")));
        assert!(is_within(&t.p("a"), &t.p("a")));
        assert!(!is_within(&t.p("ab"), &t.p("a")));
        assert!(is_within(&t.p("alias/b"), &t.p("a")));
        assert!(is_within(&t.p("a/b/../b/new"), &t.p("a")));
        assert!(!is_within(&t.p("a/.."), &t.p("a")));
    }

    /// How often a file in these folders still counts as open after it was closed. If never, somebody else has
    /// removed it already.
    static STILL_OPEN: Mutex<Vec<(PathBuf, usize)>> = Mutex::new(vec![]);
    pub(super) fn is_closed(p: &Path) -> io::Result<()> {
        let mut open = STILL_OPEN.lock().unwrap();
        let open = open.iter_mut().find(|(dir, _)| p.starts_with(dir));
        match open {
            Some((_, times @ 1..)) => *times -= 1,
            Some(_) => return fs::remove_file(p),
            _ => return Ok(()),
        }
        meanwhile(p, p);
        Err(io::Error::from_raw_os_error(libc::EIO))
    }

    #[test]
    fn a_cut_off_copy_is_removed_or_named() {
        let mut s = svc();
        for (times, stays) in [(0, false), (2, false), (usize::MAX, true)] {
            let t = TempDir::new("cut-off");
            let phone = phone(&t.0, Phone::Usual);
            write(&t.p("file"), "text");
            ident::tests::fill(&phone);
            STILL_OPEN.lock().unwrap().push((phone.clone(), times));
            let (sources, dest_dir) = (vec![t.p("file")], phone.clone());
            let d = run(&mut s, OpRequest::Copy { sources, dest_dir });
            let why = "The incomplete copy could not be removed: Input/output error";
            let mut errors = vec![(phone.join("file"), why.to_owned())];
            errors.truncate(stays.into());
            errors.push((t.p("file"), "No space left on device".into()));
            assert_eq!(d.status.errors, errors);
            assert_eq!(phone.join("file").exists(), stays);

            let (template, dest_dir) = (t.p("file"), phone.clone());
            let d = run(&mut s, OpRequest::FromTemplate { template, dest_dir });
            let mut why = "Could not create “file”: No space left on device".to_owned();
            if stays {
                why += ". The incomplete file could not be removed: Input/output error";
            }
            assert_eq!(d.state, JobState::Failed(why));
            assert_eq!(phone.join("file (2)").exists(), stays);

            // An overwritten file stays, and the new one has a hidden name if it can't be removed.
            write(&phone.join("old"), "old");
            write(&t.p("pc/old"), "new");
            let (sources, dest_dir) = (vec![t.p("pc/old")], phone.clone());
            let id = s.submit(OpRequest::Copy { sources, dest_dir });
            let d = wait_with(&mut s, id, &[(ConflictChoice::Overwrite, false)]);
            assert_eq!(d.status.errors.len(), 1 + usize::from(stays));
            assert_eq!(read(&phone.join("old")), "old");
            let names = contents(&phone).into_iter().map(|(name, _)| name);
            let hidden = names.filter(|name| name.contains(".filespace-")).count();
            assert_eq!(hidden, usize::from(stays), "{:?}", d.status.errors);
        }
    }

    /// As on a network drive that is full: it takes the data, and only says so when the file is closed.
    #[test]
    fn a_copy_that_does_not_fit_is_not_there() {
        let t = TempDir::new("full");
        for name in ["file", "folder/a", "folder/sub/b"] {
            write(&t.p("src").join(name), "new");
        }
        write(&t.p("out/file"), "old");
        ident::tests::fill(&t.p("out"));
        let mut s = svc();
        for name in ["file", "folder"] {
            let id = s.submit(OpRequest::Copy {
                sources: vec![t.p("src").join(name)],
                dest_dir: t.p("out"),
            });
            let d = wait_with(&mut s, id, &[(ConflictChoice::Overwrite, true)]);
            assert_ne!(d.state, JobState::Completed);
            for (_, why) in &d.status.errors {
                assert_eq!(why, "No space left on device");
            }
            assert_eq!(d.status.errors.len(), if name == "file" { 1 } else { 2 });
        }
        assert_eq!(read(&t.p("out/file")), "old");
        let all = walkdir::WalkDir::new(t.p("out")).into_iter().flatten();
        let files = all.filter(|e| e.file_type().is_file());
        assert_eq!(files.count(), 1);
    }

    #[test]
    fn a_copied_link_changes_nothing_where_it_leads_to() {
        let t = TempDir::new("links");
        fs::create_dir_all(t.p("src/d")).unwrap();
        write(&t.p("file"), "file");
        symlink(t.p("file"), t.p("src/d/link")).unwrap();
        symlink("nothing", t.p("src/d/dangling")).unwrap();
        let old = fs::metadata("/usr").unwrap();
        let time = |p: &str| fs::symlink_metadata(t.p(p)).unwrap().mtime();
        for item in ["src/d/link", "src/d/dangling", "src/d"] {
            set_times_nofollow(&t.p(item), &old).unwrap();
        }
        let before = time("file");
        let mut s = svc();
        // (sshfs gives the time of a link to the file that it leads to)
        ident::tests::stand_in(t.p("sshfs"), "fuse.sshfs");
        ident::tests::stand_in(t.p("bindfs"), "fuse.bindfs");
        // (nor does it get lost where it isn't known whether it is that)
        ident::tests::stand_in(t.p("unknown"), "?");
        ident::tests::stand_in(t.p("program"), "fuse?");
        for (dest, is_kept) in [
            ("other", true),
            ("bindfs", true),
            ("sshfs", false),
            ("unknown", false),
            ("program", false),
        ] {
            fs::create_dir(t.p(dest)).unwrap();
            let request = OpRequest::Copy {
                sources: vec![t.p("src/d")],
                dest_dir: t.p(dest),
            };
            let d = run(&mut s, request);
            assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
            for link in ["link", "dangling"] {
                let link = format!("{dest}/d/{link}");
                assert_eq!(time(&link) == old.mtime(), is_kept, "{link}");
            }
            assert_eq!(time(&format!("{dest}/d")), old.mtime());
        }
        assert_eq!(time("file"), before);
    }

    #[test]
    fn create_link_template() {
        let t = TempDir::new("create");
        let mut s = svc();
        let d = run(
            &mut s,
            OpRequest::CreateDir {
                path: t.p("New Folder"),
            },
        );
        assert_eq!(d.state, JobState::Completed);
        assert!(t.p("New Folder").is_dir());
        assert_eq!(
            d.undo,
            Some(UndoRecord::Created(vec![(
                t.p("New Folder"),
                Ident::lstat(&t.p("New Folder")).unwrap()
            )]))
        );
        let d = run(
            &mut s,
            OpRequest::CreateDir {
                path: t.p("New Folder"),
            },
        );
        assert!(matches!(d.state, JobState::Failed(ref m) if m.contains("already exists")));
        let d = run(
            &mut s,
            OpRequest::CreateFile {
                path: t.p("note.txt"),
            },
        );
        assert_eq!(d.state, JobState::Completed);
        let d = run(
            &mut s,
            OpRequest::CreateFile {
                path: t.p("note.txt"),
            },
        );
        assert!(matches!(d.state, JobState::Failed(_)));

        let d = run(
            &mut s,
            OpRequest::Link {
                sources: vec![t.p("note.txt")],
                dest_dir: t.0.clone(),
            },
        );
        assert_eq!(d.state, JobState::Completed);
        assert_eq!(fs::read_link(t.p("note (2).txt")).unwrap(), t.p("note.txt"));
        assert_eq!(d.created, vec![t.p("note (2).txt")]);

        write(&t.p("tpl/Report.md"), "# Title\n");
        let d = run(
            &mut s,
            OpRequest::FromTemplate {
                template: t.p("tpl/Report.md"),
                dest_dir: t.p("New Folder"),
            },
        );
        assert_eq!(d.state, JobState::Completed);
        assert_eq!(read(&t.p("New Folder/Report.md")), "# Title\n");
        assert_eq!(d.created, vec![t.p("New Folder/Report.md")]);
        assert_eq!(d.touched, vec![t.p("New Folder")]);
    }

    #[test]
    fn delete_and_partial_failure() {
        let t = TempDir::new("del");
        write(&t.p("d/x"), "1");
        write(&t.p("f"), "2");
        let mut s = svc();
        let d = run(
            &mut s,
            OpRequest::Delete {
                paths: vec![t.p("d"), t.p("f"), t.p("missing")],
            },
        );
        assert_eq!(d.state, JobState::Partial);
        assert_eq!(d.status.errors.len(), 1);
        assert!(!t.p("d").exists() && !t.p("f").exists());
        assert!(d.undo.is_none());
    }

    #[test]
    fn jobs_lifecycle_and_dismiss() {
        let t = TempDir::new("life");
        let mut s = svc();
        let d = run(
            &mut s,
            OpRequest::Delete {
                paths: vec![t.p("nope")],
            },
        );
        assert!(matches!(d.state, JobState::Failed(_)));
        assert_eq!(d.status.title, "Deleting “nope”");
        let id = d.status.id;
        assert!(s.jobs().iter().any(|j| j.id == id));
        s.dismiss(id);
        assert!(!s.jobs().iter().any(|j| j.id == id));
        assert_eq!(
            title_for(
                &Task::Req(OpRequest::Copy {
                    sources: vec!["/a".into(), "/b".into(), "/c".into()],
                    dest_dir: "/home/u/Documents".into()
                }),
                false
            ),
            "Copying 3 items to Documents"
        );
    }

    #[test]
    fn move_cross_device_copies_then_deletes() {
        let shm = Path::new("/dev/shm");
        let t = TempDir::new("xdev");
        let same =
            fs::metadata(shm).map(|m| m.dev()).ok() == fs::metadata(&t.0).map(|m| m.dev()).ok();
        if !shm.is_dir() || same {
            return; // no second filesystem available
        }
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let other = shm.join(format!("filespace-ops-xdev-{}-{n}", std::process::id()));
        fs::create_dir_all(&other).unwrap();
        let _guard = TempDir(other.clone());
        write(&t.p("tree/a.txt"), "A");
        write(&t.p("tree/sub/b.txt"), "B");
        symlink("a.txt", t.p("tree/l")).unwrap();
        let mut s = svc();
        let d = run(
            &mut s,
            OpRequest::Move {
                sources: vec![t.p("tree")],
                dest_dir: other.clone(),
            },
        );
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert!(!t.p("tree").exists());
        assert_eq!(read(&other.join("tree/sub/b.txt")), "B");
        assert_eq!(
            fs::read_link(other.join("tree/l")).unwrap(),
            PathBuf::from("a.txt")
        );
        assert_eq!(d.status.total_bytes, 2);
        assert_eq!(d.status.done_bytes, 2);
        // undo moves it back across the device boundary
        let id = s.undo(d.undo.unwrap());
        let d = wait_with(&mut s, id, &[]);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert_eq!(read(&t.p("tree/a.txt")), "A");
        assert!(!other.join("tree").exists());

        // an unreadable file: the source must survive the failed copy
        write(&t.p("bad/ok.txt"), "ok");
        write(&t.p("bad/secret.txt"), "s");
        fs::set_permissions(t.p("bad/secret.txt"), fs::Permissions::from_mode(0o000)).unwrap();
        if File::open(t.p("bad/secret.txt")).is_ok() {
            return; // running as root
        }
        // (read-only, as its copy then is too)
        fs::set_permissions(t.p("bad"), fs::Permissions::from_mode(0o555)).unwrap();
        let d = run(
            &mut s,
            OpRequest::Move {
                sources: vec![t.p("bad")],
                dest_dir: other.clone(),
            },
        );
        // nothing changed anywhere: the incomplete copy was removed again
        assert!(
            matches!(d.state, JobState::Failed(ref m) if m.contains("Permission denied")),
            "{:?}",
            d.state
        );
        assert!(t.p("bad/secret.txt").exists() && t.p("bad/ok.txt").exists());
        // the incomplete copy is not left behind (under any name)
        let left: Vec<_> = fs::read_dir(&other)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert!(left.is_empty(), "{left:?}");
        assert!(d.created.is_empty() && d.undo.is_none());
        fs::set_permissions(t.p("bad"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(t.p("bad/secret.txt"), fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn items_of_the_same_name_never_replace_each_other() {
        let t = TempDir::new("samename");
        // ("notrash": what is replaced there is gone for good)
        for d in ["one", "two", "three"] {
            write(&t.p(&format!("{d}/notrash.txt")), d);
            write(&t.p(&format!("{d}/notrash/{d}")), d);
        }
        write(&t.p("dst/notrash.txt"), "old");
        write(&t.p("dst/notrash/old"), "old");
        let sources = |name: &str| ["one", "two", "three"].map(|d| t.p(d).join(name)).to_vec();
        let mut s = svc();
        for mv in [false, true] {
            let id = s.submit(if mv {
                OpRequest::Move {
                    sources: sources("notrash.txt"),
                    dest_dir: t.p("dst"),
                }
            } else {
                OpRequest::Copy {
                    sources: sources("notrash.txt"),
                    dest_dir: t.p("dst"),
                }
            });
            let d = wait_with(&mut s, id, &[(ConflictChoice::Overwrite, true)]);
            assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        }
        // the old one was replaced as agreed (by the copy, then that one by the move)
        let mut found: Vec<String> = fs::read_dir(t.p("dst"))
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_file())
            .map(|e| read(&e.path()))
            .collect();
        found.sort();
        assert_eq!(found, ["one", "three", "three", "two", "two"]);

        // the first folder is merged into the old one, which nothing replaces after that: the others
        // get a number, without a question
        let id = s.submit(OpRequest::Move {
            sources: sources("notrash"),
            dest_dir: t.p("dst"),
        });
        let d = wait_with(&mut s, id, &[(ConflictChoice::Merge, false)]);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        for f in [
            "notrash/old",
            "notrash/one",
            "notrash (2)/two",
            "notrash (3)/three",
        ] {
            assert!(t.p("dst").join(f).is_file(), "{f}");
        }
    }

    #[test]
    fn a_stuck_item_gets_a_visible_name() {
        let t = TempDir::new("stuck");
        write(&t.p("a.txt"), "new");
        let tmp = temp_name(&t.0, &t.p("a.txt"));
        write(&tmp, "old");
        assert_eq!(show_again(&tmp, &t.p("a.txt")), t.p("a (2).txt"));
        assert_eq!(read(&t.p("a (2).txt")), "old");
        assert_eq!(read(&t.p("a.txt")), "new");
        // the longest possible names, one of them not UTF-8
        for taken in [vec![b'n'; 255], vec![b'\xff'; 255]] {
            let taken = t.0.join(std::ffi::OsStr::from_bytes(&taken));
            write(&taken, "new");
            let tmp = temp_name(&t.0, &taken);
            write(&tmp, "old");
            let at = show_again(&tmp, &taken);
            assert!(!display_name(&at).starts_with('.'), "{at:?}");
            assert_eq!((read(&at), read(&taken)), ("old".into(), "new".into()));
        }
    }

    #[test]
    fn a_copy_beside_its_original_is_not_replaced_by_the_next_item() {
        let t = TempDir::new("beside");
        for (p, text) in [
            ("dst/notrash.txt", "old"),
            ("dst/a.txt", "a"),
            ("other/notrash.txt", "new"),
            ("other/a (copy).txt", "another"),
        ] {
            write(&t.p(p), text);
        }
        let mut s = svc();
        let id = s.submit(OpRequest::Copy {
            sources: ["other/notrash.txt", "dst/a.txt", "other/a (copy).txt"]
                .map(|p| t.p(p))
                .to_vec(),
            dest_dir: t.p("dst"),
        });
        let d = wait_with(&mut s, id, &[(ConflictChoice::Overwrite, true)]);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert_eq!(read(&t.p("dst/notrash.txt")), "new");
        assert_eq!(read(&t.p("dst/a (copy).txt")), "a");
        assert_eq!(read(&t.p("dst/a (copy) (2).txt")), "another");
    }

    #[test]
    fn a_file_still_being_written_is_not_moved_away() {
        let shm = Path::new("/dev/shm");
        let t = TempDir::new("writer");
        if !shm.is_dir() || fs::metadata(shm).unwrap().dev() == fs::metadata(&t.0).unwrap().dev() {
            return; // no second filesystem available
        }
        let other = tempfile::tempdir_in(shm).unwrap();
        let mut download = File::create(t.p("download")).unwrap();
        download.write_all(b"first half").unwrap();
        write(&t.p("closed"), "x");
        assert!(ident::open_for_writing(&t.p("download")).unwrap());
        assert!(!ident::open_for_writing(&t.p("closed")).unwrap());
        let mut s = svc();
        let d = run(
            &mut s,
            OpRequest::Move {
                sources: vec![t.p("download"), t.p("closed")],
                dest_dir: other.path().to_path_buf(),
            },
        );
        assert_eq!(d.state, JobState::Partial);
        assert!(d.status.errors[0].1.contains("still writing"));
        // (a star stays with the original)
        let moved = (other.path().join("closed"), t.p("closed"));
        assert_eq!(d.remapped, [moved]);
        download.write_all(b", second half").unwrap();
        assert_eq!(read(&t.p("download")), "first half, second half");
        assert!(!t.p("closed").exists() && other.path().join("closed").exists());
        // one that may not be opened any more can't be checked
        fs::set_permissions(t.p("download"), fs::Permissions::from_mode(0o200)).unwrap();
        let checked = ident::open_for_writing(&t.p("download"));
        assert!(checked.is_err() || crate::fs::trash::uid() == 0);
        fs::set_permissions(t.p("download"), fs::Permissions::from_mode(0o600)).unwrap();
        drop(download);
        assert!(!ident::open_for_writing(&t.p("download")).unwrap());
        // so it is kept, also if that is only so once it was copied
        let (shared, ctx) = (Shared::default(), egui::Context::default());
        let mut r = test_runner(&shared, &ctx);
        let (from, to) = (t.p("download"), other.path().join("again"));
        let out = r.copy_tree(&from, &to, true);
        assert!(out.complete);
        fs::set_permissions(&from, fs::Permissions::from_mode(0o200)).unwrap();
        let is_gone = r.finish_move(&from, &out.man, &to);
        assert!((!is_gone && from.exists()) || crate::fs::trash::uid() == 0);
    }

    /// Some of the original could not be removed, so both places have a part of it.
    #[test]
    fn undo_says_that_it_leaves_what_was_only_moved_in_part() {
        let shm = Path::new("/dev/shm");
        let t = TempDir::new("inpart");
        if !shm.is_dir() || fs::metadata(shm).unwrap().dev() == fs::metadata(&t.0).unwrap().dev() {
            return; // no second filesystem available
        }
        let other = tempfile::tempdir_in(shm).unwrap();
        let mode = |p: &Path, mode| fs::set_permissions(p, fs::Permissions::from_mode(mode));
        for (name, answers) in [
            ("new", &[][..]),
            ("old", &[(ConflictChoice::Overwrite, false)][..]),
        ] {
            let (from, to) = (other.path().join(name), t.p(name)); // (the tests' Trash is next to `t`)
            write(&from.join("a"), "A");
            write(&from.join("locked/b"), "B");
            if !answers.is_empty() {
                write(&to, "replaced");
            }
            mode(&from.join("locked"), 0o555).unwrap();
            if File::create(from.join("locked/probe")).is_ok() {
                return; // running as root: permissions are not enforced
            }
            let mut s = svc();
            let id = s.submit(OpRequest::Move {
                sources: vec![from.clone()],
                dest_dir: t.0.clone(),
            });
            let d = wait_with(&mut s, id, answers);
            assert_eq!(d.state, JobState::Partial, "{name}");
            assert!(!from.join("a").exists() && from.join("locked/b").exists());
            assert_eq!(d.remapped, [], "{name}");
            let undo = d.undo.expect("nothing to undo");
            let id = s.undo(undo.clone());
            let d = wait_with(&mut s, id, &[]);
            let folder = display_name(other.path());
            let said = format!("Left here, because “{folder}” has an item with its name");
            assert_eq!(d.status.errors[0], (to.clone(), said), "{name}");
            assert!(
                matches!(d.state, JobState::Failed(_)),
                "{name} {:?}",
                d.state
            );
            assert_eq!(read(&to.join("a")) + &read(&to.join("locked/b")), "AB");
            for p in [&from, &to] {
                mode(&p.join("locked"), 0o755).unwrap();
            }
            fs::remove_dir_all(&from).unwrap();
            // without the rest of the original, something else that has its name stays
            let aside = t.p("aside");
            fs::rename(&to, &aside).unwrap();
            write(&to, "theirs");
            let id = s.undo(undo.clone());
            let d = wait_with(&mut s, id, &[]);
            assert_eq!(d.status.errors[0], (to.clone(), CHANGED_UNDO_MSG.into()));
            assert!(read(&to) == "theirs" && !from.exists(), "{name}");
            fs::remove_file(&to).unwrap();
            fs::rename(&aside, &to).unwrap();
            // and all of it comes back
            let id = s.undo(undo);
            let d = wait_with(&mut s, id, &[]);
            assert_eq!(d.state, JobState::Completed, "{name} {:?}", d.status.errors);
            assert_eq!(read(&from.join("a")) + &read(&from.join("locked/b")), "AB");
            assert_eq!(d.remapped, [(from.clone(), to.clone())], "{name}");
            assert_eq!(to.exists(), !answers.is_empty());
        }
    }

    /// What has taken the place of the part that was moved isn't for Undo.
    #[test]
    fn only_the_part_that_was_moved_can_be_undone() {
        let t = TempDir::new("partof");
        write(&t.p("a"), "old");
        let (shared, ctx) = (Shared::default(), egui::Context::default());
        let mut r = test_runner(&shared, &ctx);
        let mut copy = r.copy_tree(&t.p("a"), &t.p("b"), false);
        fs::rename(t.p("b"), t.p("d")).unwrap();
        for drive in [Drive::Exact, Drive::Rounding, Drive::ByName] {
            copy.man.drive = drive;
            let named = ident::look_anew(&t.p("d")).ok();
            let ours = Ident::lstat(&t.p("d")).unwrap();
            // it can't be looked at, or something else has its place, also something as long
            for there in ["ours", "", "theirs", "new"] {
                if there != "ours" {
                    let _ = fs::rename(t.p("d"), t.p(if there.is_empty() { "e" } else { "f" }));
                }
                if there == "theirs" || there == "new" {
                    write(&t.p("d"), there);
                }
                r.note_move(&t.p("a"), &t.p("d"), &copy.man, named.clone(), false);
                let known = if there == "ours" { ours } else { Ident::NONE };
                assert_eq!(r.moved_in_part[&t.p("a")], known, "{drive:?} {there}");
            }
            fs::rename(t.p("e"), t.p("d")).unwrap();
        }
        // (on FUSE, the number is that of the name)
        let was = ident::look_anew(&t.p("d")).unwrap();
        write(&t.p("d"), "new");
        r.note_move(&t.p("a"), &t.p("d"), &copy.man, Some(was.clone()), false);
        assert_eq!(r.moved_in_part[&t.p("a")], Ident::NONE);
        let file = File::options().write(true).open(t.p("d")).unwrap();
        file.set_modified(was.modified().unwrap()).unwrap();
        // (only the first kind can tell by itself)
        let kinds = [Drive::Exact, Drive::Rounding, Drive::ByName];
        for (drive, is_known) in kinds.into_iter().zip([true, false, false]) {
            copy.man.drive = drive;
            r.note_move(&t.p("a"), &t.p("d"), &copy.man, None, false);
            assert_eq!(r.moved_in_part[&t.p("a")] != Ident::NONE, is_known);
        }
        // each time, Undo has something to say, so it doesn't go on to what was done before
        assert_eq!(r.undo_moves.len(), 16);
        // and it leaves what isn't known to be ours
        let mut s = svc();
        fs::remove_file(t.p("a")).unwrap();
        let id = s.undo(UndoRecord::Moves {
            moves: vec![(t.p("d"), t.p("a"))],
            folders: vec![],
            in_part: vec![(t.p("d"), Ident::NONE)],
        });
        let d = wait_with(&mut s, id, &[]);
        assert_eq!(d.status.errors[0], (t.p("d"), CHANGED_UNDO_MSG.into()));
        assert!(t.p("d").exists() && !t.p("a").exists());
    }

    #[test]
    fn undo_says_why_an_item_cannot_be_looked_at() {
        let t = TempDir::new("undolook");
        write(&t.p("closed/a"), "a");
        let chmod = |mode| fs::set_permissions(t.p("closed"), fs::Permissions::from_mode(mode));
        let mut s = svc();
        for (item, why) in [
            ("closed/a", "Permission denied"),
            ("gone", "No such file or folder"),
        ] {
            chmod(0o000).unwrap();
            if fs::symlink_metadata(t.p(item)).is_ok() {
                chmod(0o755).unwrap();
                continue; // running as root: permissions are not enforced
            }
            let id = s.undo(UndoRecord::Moves {
                moves: vec![(t.p(item), t.p("b"))],
                folders: vec![],
                in_part: vec![],
            });
            let d = wait_with(&mut s, id, &[]);
            chmod(0o755).unwrap();
            assert_eq!(d.status.errors, [(t.p(item), why.into())]);
        }
        assert!(t.p("closed/a").exists() && !t.p("b").exists());
    }

    /// Only a new name shows what is there by now. So an item stays if it can't get one.
    #[test]
    fn what_cannot_be_renamed_on_sshfs_is_not_deleted() {
        let t = TempDir::new("fixedlink");
        ident::tests::stand_in(t.p("sshfs"), "fuse.sshfs");
        fs::create_dir(t.p("sshfs")).unwrap();
        for (is_link, error, said) in [
            (false, libc::EACCES, "Permission denied"),
            (true, libc::EACCES, "Permission denied"),
            (true, libc::ENOENT, "No such file"),
        ] {
            let item = t.p("sshfs/notrash");
            match is_link {
                true => symlink("x", &item).unwrap(),
                false => write(&item, "x"),
            }
            let (shared, ctx) = (Shared::default(), egui::Context::default());
            let mut r = test_runner(&shared, &ctx);
            let was = Ident::lstat(&item).unwrap();
            r.selected.insert(item.clone(), Some(was));
            let refused = (item.clone(), error, NOTHING);
            ANSWERS.lock().unwrap().push(refused);
            r.delete_all(std::slice::from_ref(&item));
            assert!(exists_nofollow(&item));
            let [(_, why)] = &r.st.errors[..] else {
                panic!("{:?}", r.st.errors);
            };
            assert!(why.contains(said), "{why}");
            fs::remove_file(&item).unwrap();
        }
        // no name that an item had for a moment is remembered
        write(&t.p("sshfs/notrash"), "x");
        let (shared, ctx) = (Shared::default(), egui::Context::default());
        let mut r = test_runner(&shared, &ctx);
        r.delete_all(&[t.p("sshfs/notrash")]);
        assert!(!exists_nofollow(&t.p("sshfs/notrash")), "{:?}", r.st.errors);
        write(&t.p("sshfs/a"), "x");
        fs::hard_link(t.p("sshfs/a"), t.p("sshfs/b")).unwrap();
        assert!(remove_old_name(&t.p("sshfs/a"), &t.p("sshfs/b")).unwrap());
        assert!(read(&t.p("sshfs/b")) == "x" && !t.p("sshfs/a").exists());
        assert!(made_up_names().iter().all(|p| !p.starts_with(&t.0)));
    }

    /// Its folder is closed to the user, or its drive is gone, after it could not be deleted.
    #[test]
    fn what_cannot_be_looked_at_does_not_count_as_deleted() {
        let t = TempDir::new("closed");
        let file = t.p("dir/file");
        write(&file, "x");
        let mode = |mode| fs::set_permissions(t.p("dir"), fs::Permissions::from_mode(mode));
        let (shared, ctx) = (Shared::default(), egui::Context::default());
        let mut r = test_runner(&shared, &ctx);
        mode(0o600).unwrap();
        let known = exists_nofollow(&file); // (root may look into any folder)
        let there = r.put_back(&file, &file);
        mode(0o700).unwrap();
        assert!(there, "{known}");
        fs::remove_file(&file).unwrap();
        assert!(!r.put_back(&file, &file));
    }

    #[test]
    fn cancel_while_awaiting_decision() {
        let t = TempDir::new("cancel");
        write(&t.p("src/f"), "1");
        write(&t.p("dst/f"), "2");
        let mut s = svc();
        let id = s.submit(OpRequest::Copy {
            sources: vec![t.p("src/f")],
            dest_dir: t.p("dst"),
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while !s
            .jobs()
            .iter()
            .any(|j| j.id == id && matches!(j.state, JobState::AwaitingDecision(_)))
        {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        s.cancel(id);
        let d = wait_with(&mut s, id, &[]);
        assert_eq!(d.state, JobState::Canceled);
        assert_eq!(read(&t.p("dst/f")), "2");
    }

    // ----- fake trash -----------------------------------------------------------------------

    /// In-process stand-in for the system trash (tests must never touch the user's trash).
    /// Items are moved into a per-process folder under the temp dir; ids mimic `.trashinfo`
    /// paths. Items whose name contains "notrash" are refused, to exercise fallbacks.
    pub(super) mod test_trash {
        use super::super::{TrashRef, real_trash};
        use super::fake_trash;
        use std::path::Path;
        use std::sync::atomic::{AtomicBool, Ordering};

        pub static REAL: AtomicBool = AtomicBool::new(false);

        fn real() -> bool {
            REAL.load(Ordering::SeqCst)
        }
        pub fn can_put(p: &Path) -> bool {
            if real() {
                real_trash::can_put(p)
            } else {
                fake_trash::can_put(p)
            }
        }
        pub fn delete(p: &Path) -> Result<(), String> {
            if real() {
                real_trash::delete(p)
            } else {
                fake_trash::delete(p)
            }
        }
        pub fn list() -> Result<Vec<TrashRef>, String> {
            if real() {
                real_trash::list()
            } else {
                fake_trash::list()
            }
        }
        pub fn restore(item: &TrashRef) -> Result<(), String> {
            if real() {
                real_trash::restore(item)
            } else {
                fake_trash::restore(item)
            }
        }
    }

    pub(super) mod fake_trash {
        use super::super::{TrashRef, io_msg, rename_noreplace};
        use std::fs;
        use std::path::{Path, PathBuf};
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicU64, Ordering};

        static ITEMS: Mutex<Vec<(TrashRef, PathBuf)>> = Mutex::new(Vec::new());
        static N: AtomicU64 = AtomicU64::new(0);

        /// Stand in for other programs: what they do as soon as it turns out that there is no Trash
        /// for this item.
        pub static MEANWHILE: Mutex<Vec<Other>> = Mutex::new(Vec::new());
        type Other = (PathBuf, fn(&Path));

        /// Inside the test's own temp dir (cleaned up with it) when there is one.
        fn root(p: &Path) -> PathBuf {
            match p.ancestors().find(|a| {
                a.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("filespace-ops-"))
            }) {
                Some(t) => t.join(".faketrash"),
                None => std::env::temp_dir()
                    .join(format!("filespace-ops-faketrash-{}", std::process::id())),
            }
        }

        fn items() -> std::sync::MutexGuard<'static, Vec<(TrashRef, PathBuf)>> {
            ITEMS.lock().unwrap_or_else(|e| e.into_inner())
        }

        /// "notrash" in the name: the drive has no Trash; "trashfails": moving it there fails
        /// although it was expected to work.
        pub fn can_put(p: &Path) -> bool {
            p.file_name()
                .is_some_and(|n| !n.to_string_lossy().contains("notrash"))
        }

        pub fn delete(p: &Path) -> Result<(), String> {
            let name = p.file_name().ok_or("no name")?.to_os_string();
            if !can_put(p) {
                super::meanwhile(p, p);
                let mut all = MEANWHILE.lock().unwrap_or_else(|e| e.into_inner());
                let other = all.iter().position(|(at, _)| at == p);
                let other = other.map(|i| all.swap_remove(i).1);
                drop(all);
                if let Some(other) = other {
                    other(p);
                }
                return Err(format!("{} (test)", crate::fs::trash::NO_TRASH_ON_DRIVE));
            }
            if name.to_string_lossy().contains("trashfails") {
                return Err("Trash unavailable (test)".into());
            }
            let parent =
                fs::canonicalize(p.parent().ok_or("no parent")?).map_err(|e| io_msg(&e))?;
            let root = root(&parent);
            fs::create_dir_all(&root).map_err(|e| io_msg(&e))?;
            let n = N.fetch_add(1, Ordering::Relaxed);
            let stored = root.join(n.to_string());
            fs::rename(p, &stored).map_err(|e| io_msg(&e))?;
            let id = root.join(format!("{n}.trashinfo")).into_os_string();
            items().push((
                TrashRef {
                    id,
                    original: parent.join(name),
                },
                stored,
            ));
            Ok(())
        }

        pub fn list() -> Result<Vec<TrashRef>, String> {
            Ok(items().iter().map(|(i, _)| i.clone()).collect())
        }

        pub fn restore(item: &TrashRef) -> Result<(), String> {
            let mut items = items();
            let i = items
                .iter()
                .position(|(it, _)| it.id == item.id)
                .ok_or("not in the trash")?;
            rename_noreplace(&items[i].1, &item.original).map_err(|e| io_msg(&e))?;
            items.remove(i);
            Ok(())
        }
    }

    /// A runner outside the worker thread, to drive internal steps directly.
    fn test_runner<'a>(shared: &'a Shared, ctx: &'a egui::Context) -> Runner<'a> {
        let job = Job {
            id: 0,
            task: Task::RestoreExact(Vec::new()),
            record_undo: true,
            selected: Reading::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            decisions: unbounded().1,
        };
        let st = JobStatus {
            id: 0,
            title: String::new(),
            state: JobState::Running,
            item_fraction: None,
            total_bytes: 0,
            done_bytes: 0,
            total_items: 0,
            done_items: 0,
            current: String::new(),
            errors: Vec::new(),
            skipped: Vec::new(),
            no_trash: Default::default(),
        };
        Runner::new(&job, shared, ctx, st)
    }

    fn wait_state(s: &OpService, id: JobId, pred: impl Fn(&JobState) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !s.jobs().iter().any(|j| j.id == id && pred(&j.state)) {
            assert!(Instant::now() < deadline, "timed out waiting for job state");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    // ----- 1. source identity ------------------------------------------------------------------

    #[test]
    fn move_from_drop_menu_skips_a_replaced_source() {
        let t = TempDir::new("drop-menu");
        let src = t.p("item");
        write(&src, "dragged file");
        let dest_dir = t.p("out");
        fs::create_dir(&dest_dir).unwrap();
        let sources = vec![src.clone()];
        let selected = SelectedSources::capture(sources);
        fs::rename(&src, t.p("original")).unwrap();
        write(&src, "replacement");
        let mut ops = OpService::new(egui::Context::default());
        let job = ops.submit_selected(selected, |sources| OpRequest::Move { sources, dest_dir });
        assert!(matches!(
            wait_with(&mut ops, job, &[]).state,
            JobState::Failed(_)
        ));
        assert_eq!(read(&src), "replacement");
        assert!(!t.p("out/item").exists());
    }

    #[test]
    fn permanent_delete_confirmation_skips_a_replaced_file() {
        let t = TempDir::new("delete-confirmation");
        let path = t.p("item");
        write(&path, "selected");
        let selected = SelectedSources::capture(vec![path.clone()]);
        fs::rename(&path, t.p("original")).unwrap();
        write(&path, "replacement");

        let mut ops = svc();
        let job = ops.submit_selected(selected, |paths| OpRequest::Delete { paths });
        let result = wait_with(&mut ops, job, &[]);
        assert!(matches!(result.state, JobState::Failed(msg) if msg.contains(CHANGED_MSG)));
        assert_eq!(read(&path), "replacement");
    }

    /// The Trash `t` with these in it, each with its record.
    fn trash_items(t: &TempDir, names: &[&str]) -> Vec<trash::TrashItem> {
        let item = |name: &&str| {
            let info_path = t.p(&format!("info/{name}.trashinfo"));
            let original = t.p(name);
            let record = format!("[Trash Info]\nPath={}\n", original.display());
            write(&info_path, &record);
            let trashed_path = t.p(&format!("files/{name}"));
            let found = Ident::lstat(&trashed_path).ok();
            trash::TrashItem {
                info_path,
                trashed_path,
                name: format!("{name} before"),
                original_path: original,
                deleted_at: None,
                size: None,
                is_dir: found.is_some_and(|f| f.is_dir),
                found,
                record: Ident::lstat(&t.p(&format!("info/{name}.trashinfo"))).unwrap(),
            }
        };
        names.iter().map(item).collect()
    }

    /// What is in the Trash `t`, and which records.
    fn in_trash(t: &TempDir) -> [Vec<String>; 2] {
        ["files", "info"].map(|dir| {
            let all = fs::read_dir(t.p(dir)).unwrap().map(|e| e.unwrap());
            let mut names: Vec<_> = all
                .map(|e| e.file_name().into_string().unwrap())
                .map(|n| n.trim_end_matches(".trashinfo").to_string())
                .collect();
            names.sort();
            names
        })
    }

    #[test]
    fn empty_trash_deletes_what_was_there_when_the_user_said_so() {
        let t = TempDir::new("empty-trash");
        write(&t.p("files/folder/locked/a"), "1");
        write(&t.p("files/folder/b"), "2");
        write(&t.p("files/file"), "3");
        let locked = fs::Permissions::from_mode(0o500);
        fs::set_permissions(t.p("files/folder/locked"), locked).unwrap();
        let items = trash_items(&t, &["folder", "file", "only-a-record"]);

        // another job is first
        let mut s = svc();
        let first = Task::Req(OpRequest::CreateDir { path: t.p("new") });
        let first = s.enqueue(first, true, Reading(Arc::new(OnceLock::new())));
        let (go, goes) = bounded::<()>(1);
        let what = InTrash::read(move || {
            let _ = goes.recv_timeout(Duration::from_secs(10));
            Ok((items, vec!["One drive could not be checked".into()]))
        });
        // (a yes is for what is in there by then)
        let yes = crate::commands::Action::EmptyTrashNow(what.clone());
        assert!(!yes.can_be_confirmed());
        drop(go);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !yes.can_be_confirmed() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        // (while the user is still asked)
        write(&t.p("files/later"), "4");
        trash_items(&t, &["later"]);
        let id = s.empty_trash(what);
        assert_eq!(s.jobs()[1].title, "Emptying the Trash");
        assert_eq!(in_trash(&t)[0], ["file", "folder", "later"]);
        s.cancel(first);

        let done = wait_with(&mut s, id, &[]);
        assert_eq!(done.state, JobState::Partial);
        let errors: Vec<_> = done.status.errors.iter().map(|(_, why)| &**why).collect();
        assert_eq!(errors, ["One drive could not be checked"]);
        assert_eq!((done.status.done_items, done.status.total_items), (3, 3));
        assert_eq!(in_trash(&t), [["later"], ["later"]]);
        assert_eq!(done.touched, [t.p("files")]);
        assert!(done.undo.is_none());

        let failures: [(fn() -> trash::Contents, _); 2] = [
            (|| Err("Could not read it".into()), "Could not read it"),
            (|| panic!("in a test"), "The Trash could not be read"),
        ];
        for (list, why) in failures {
            let id = s.empty_trash(InTrash::read(list));
            let done = wait_with(&mut s, id, &[]);
            assert_eq!(done.state, JobState::Failed(why.into()));
        }
    }

    /// Others can put something else there under the same name, such as a file that they are still trashing.
    #[test]
    fn empty_trash_leaves_what_has_been_replaced() {
        let t = TempDir::new("empty-trash-replaced");
        write(&t.p("files/file"), "old");
        write(&t.p("files/same"), "old");
        write(&t.p("files/gone"), "old");
        write(&t.p("files/edited"), "old");
        let items = trash_items(&t, &["file", "came", "same", "gone", "edited"]);
        // (what is gone was restored, but its record can still be there)
        fs::rename(t.p("files/gone"), t.p("gone")).unwrap();
        fs::rename(t.p("files/file"), t.p("restored")).unwrap();
        write(&t.p("files/file"), "new");
        write(&t.p("files/came"), "new");
        write(&t.p("files/edited"), "newer");
        let done = empty(items);
        assert_eq!(done.state, JobState::Partial);
        let errors: Vec<_> = done
            .status
            .errors
            .iter()
            .map(|(p, why)| (&**p, &**why))
            .collect();
        let changed = ["file", "came", "edited"].map(|name| t.p(&format!("files/{name}")));
        assert_eq!(errors, changed.each_ref().map(|p| (&**p, CHANGED_MSG)));
        assert_eq!(in_trash(&t), [["came", "edited", "file"]; 2]);
        assert_eq!(changed.map(|p| read(&p)), ["new", "new", "newer"]);
    }

    /// What happens each time the job that deletes this item of the Trash asks whether to go on. It gets what the job says.
    /// With the path of its record: before the "item" and before the "record" is removed.
    type During = Box<dyn FnMut(&str, &AtomicBool) + Send>;
    static DURING_PURGE: Mutex<Vec<(PathBuf, During)>> = Mutex::new(vec![]);
    pub(in crate::fs) fn before_purge(path: &Path, says: &str, cancel: &AtomicBool) {
        for (p, happens) in DURING_PURGE.lock().unwrap().iter_mut() {
            if p == path {
                happens(says, cancel);
            }
        }
    }
    fn during_purge(path: PathBuf, happens: impl FnMut(&str, &AtomicBool) + Send + 'static) {
        let mut all = DURING_PURGE.lock().unwrap();
        all.push((path, Box::new(happens)));
    }

    /// A folder with two times three files, between two files.
    fn full_trash(tag: &str) -> (TempDir, Vec<trash::TrashItem>) {
        let t = TempDir::new(tag);
        for n in 0..3 {
            write(&t.p(&format!("files/folder/{n}")), "1");
            write(&t.p(&format!("files/folder/sub/{n}")), "1");
        }
        write(&t.p("files/file"), "1");
        write(&t.p("files/next"), "1");
        let items = trash_items(&t, &["file", "folder", "next"]);
        (t, items)
    }

    fn empty(items: Vec<trash::TrashItem>) -> Done {
        let mut s = svc();
        let id = s.empty_trash(InTrash::read(move || Ok((items, vec![]))));
        wait_with(&mut s, id, &[])
    }

    fn files_in(dir: &Path) -> usize {
        let all = walkdir::WalkDir::new(dir).into_iter();
        all.filter(|e| e.as_ref().unwrap().file_type().is_file())
            .count()
    }

    /// A folder can take minutes.
    #[test]
    fn empty_trash_can_be_cancelled_in_a_folder() {
        for (at, when, left, errors) in [
            ("files/folder", "folder before", 6, 0),
            ("files/folder", "folder before · 2 deleted", 4, 1),
            ("files/next", "folder before · 6 deleted", 0, 0),
            // (right before it goes)
            ("files/next", "next before", 0, 0),
        ] {
            let (t, items) = full_trash("empty-trash-cancel");
            during_purge(t.p(at), move |says, cancel| {
                cancel.fetch_or(says == when, Ordering::SeqCst);
            });
            let done = empty(items);
            assert_eq!(done.state, JobState::Canceled);
            if left == 0 {
                assert_eq!(done.status.done_items, 2);
                assert_eq!(in_trash(&t), [["next"], ["next"]]);
                assert!(done.status.errors.is_empty());
                continue;
            }
            assert_eq!(done.status.done_items, 1);
            assert_eq!(in_trash(&t), [["folder", "next"], ["folder", "next"]]);
            let folder = t.p("files/folder");
            assert_eq!(files_in(&folder), left);
            let told = vec![(folder, "Only a part of it was deleted".to_string()); errors];
            assert_eq!(done.status.errors, told);
        }

        // an empty folder in it is a part, too
        let t = TempDir::new("empty-trash-cancel-folders");
        let folder = t.p("files/folder");
        for name in ["a", "b", "c"] {
            fs::create_dir_all(folder.join(name)).unwrap();
        }
        let left = |folder: &Path| fs::read_dir(folder).unwrap().count();
        let of = folder.clone();
        during_purge(folder.clone(), move |_, cancel| {
            cancel.fetch_or(left(&of) == 2, Ordering::SeqCst);
        });
        let done = empty(trash_items(&t, &["folder"]));
        assert_eq!((done.state, left(&folder)), (JobState::Canceled, 2));
        let told = [(folder, "Only a part of it was deleted".to_string())];
        assert_eq!(done.status.errors, told);
    }

    /// It takes a while until something in a large folder is gone.
    #[test]
    fn empty_trash_says_at_once_which_folder_it_is_at() {
        let (t, mut items) = full_trash("empty-trash-name");
        items.retain(|item| item.is_dir);
        let ((said, says), (go, goes)) = (bounded(1), bounded::<()>(1));
        during_purge(t.p("files/folder"), move |now, _| {
            let _ = said.try_send(now.to_string());
            let _ = goes.recv_timeout(Duration::from_secs(10));
        });
        let mut s = svc();
        let id = s.empty_trash(InTrash::read(move || Ok((items, vec![]))));
        says.recv_timeout(Duration::from_secs(10)).unwrap();
        // (the first time is before it says anything)
        go.send(()).unwrap();
        assert_eq!(
            says.recv_timeout(Duration::from_secs(10)).unwrap(),
            "folder before"
        );
        assert_eq!(s.jobs()[0].current, "folder before");
        drop(go);
        assert_eq!(wait_with(&mut s, id, &[]).state, JobState::Completed);
    }

    /// The open folder would be emptied where it is now.
    #[test]
    fn empty_trash_keeps_what_is_restored_meanwhile() {
        const AT: &str = "folder before · 2 deleted";
        // by another program
        let (t, mut items) = full_trash("empty-trash-restored");
        items.retain(|item| item.is_dir);
        let (folder, back) = (t.p("files/folder"), t.p("folder"));
        let (from, to) = (folder.clone(), back.clone());
        during_purge(folder.clone(), move |says, _| {
            if says == AT && !to.exists() {
                fs::rename(&from, &to).unwrap();
                // (and puts something else there)
                write(&from.join("new"), "1");
            }
        });
        let done = empty(items);
        assert_eq!(done.state, JobState::Partial);
        let [(path, why)] = &done.status.errors[..] else {
            panic!("{:?}", done.status.errors)
        };
        assert_eq!(*path, folder);
        assert!(why.starts_with("Another program has moved"), "{why}");
        assert_eq!(files_in(&back), 4);
        assert_eq!(in_trash(&t), [["file", "folder", "next"]; 2]);
        assert_eq!(files_in(&folder), 1);

        // Filespace itself refuses it, but not for the next one
        let (t, items) = full_trash("empty-trash-restore");
        let [_, folder, next] = items.clone().try_into().unwrap();
        let (said, says) = unbounded();
        during_purge(t.p("files/folder"), move |now, _| {
            if now == AT {
                let _ =
                    said.send([&folder, &next].map(|i| trash::restore(std::slice::from_ref(i))));
            }
        });
        let done = empty(items);
        assert_eq!(done.state, JobState::Completed);
        let [first, second] = says.recv_timeout(Duration::from_secs(10)).unwrap();
        let why = first.unwrap_err();
        assert!(
            why.contains("“folder before”: it is being deleted"),
            "{why}"
        );
        second.unwrap();
        assert_eq!(in_trash(&t), [[""; 0]; 2]);
        assert!(!t.p("folder").exists() && t.p("next").exists());
    }

    /// A file is the same one after that, with the same date.
    #[test]
    fn empty_trash_leaves_what_is_restored_and_trashed_again() {
        let t = TempDir::new("empty-trash-again");
        let names = ["again", "file", "no-record", "other"];
        for name in names {
            write(&t.p(&format!("files/{name}")), "1");
        }
        let items = trash_items(&t, &names);
        let [again, _, none, other] = names.map(|name| t.p(&format!("info/{name}.trashinfo")));
        let same = read(&again);
        // (also if it is in the same second; and it isn't the same file)
        fs::rename(&again, t.p("old")).unwrap();
        write(&again, &same);
        fs::rename(&none, t.p("record")).unwrap();
        // (some drives give out the same number again, and only know the second)
        let (date, record) = (fs::metadata(&other).unwrap().modified(), read(&other));
        write(&other, &record.replace("other", "OTHER"));
        let file = File::options().write(true).open(&other).unwrap();
        file.set_modified(date.unwrap()).unwrap();
        let done = empty(items);
        assert_eq!(done.state, JobState::Partial);
        let left = ["again", "no-record", "other"].map(|name| t.p(&format!("files/{name}")));
        let told = left.map(|path| (path, "Another item has taken its place".to_string()));
        assert_eq!(done.status.errors, told);
        let all = [vec!["again", "no-record", "other"], vec!["again", "other"]];
        assert_eq!(in_trash(&t), all);
    }

    /// The open folder is still the same one.
    #[test]
    fn empty_trash_leaves_what_is_restored_and_trashed_again_meanwhile() {
        // (the program that does it can be quick, or slow)
        for looks_between in [false, true] {
            let (t, mut items) = full_trash("empty-trash-again-meanwhile");
            items.retain(|item| item.is_dir);
            let (folder, record) = (t.p("files/folder"), t.p("info/folder.trashinfo"));
            let (at, again) = (folder.clone(), record.clone());
            let mut same = Some(read(&record));
            let back = t.p("folder");
            during_purge(folder.clone(), move |says, _| {
                if says == "folder before · 2 deleted"
                    && let Some(text) = same.take()
                {
                    fs::rename(&at, &back).unwrap();
                    fs::remove_file(&again).unwrap();
                    fs::rename(&back, &at).unwrap();
                    if !looks_between {
                        write(&again, &text);
                    }
                } else if !again.exists() {
                    write(&again, "[Trash Info]\nPath=/new\n");
                }
            });
            let done = empty(items);
            assert_eq!(done.state, JobState::Partial);
            let (_, why) = &done.status.errors[0];
            assert!(why.starts_with("Another program has moved"), "{why}");
            assert_eq!(files_in(&folder), 4);
            assert_eq!(record.exists(), !looks_between);
        }
    }

    /// The record is open meanwhile, so that no other file gets its number.
    #[test]
    fn empty_trash_leaves_a_file_that_is_another_one_meanwhile() {
        let t = TempDir::new("empty-trash-again-file");
        let names = ["again", "file", "replaced"];
        for name in names {
            write(&t.p(&format!("files/{name}")), "1");
        }
        let items = trash_items(&t, &names);
        let is_open = |path: &Path| {
            let all = fs::read_dir("/proc/self/fd").unwrap();
            let mut all = all.flat_map(|open| fs::read_link(open.unwrap().path()));
            all.any(|open| open == path)
        };
        for name in names {
            let (at, back) = (t.p(&format!("files/{name}")), t.p(name));
            let record = t.p(&format!("info/{name}.trashinfo"));
            during_purge(record.clone(), move |now, _| {
                assert!(is_open(&record));
                if now == "item" && name == "again" {
                    // (restored, and in the Trash again)
                    let same = read(&record);
                    fs::rename(&at, &back).unwrap();
                    fs::remove_file(&record).unwrap();
                    fs::rename(&back, &at).unwrap();
                    write(&record, &same);
                } else if now == "item" && name == "replaced" {
                    write(&back, "new");
                    fs::rename(&back, &at).unwrap();
                }
            });
        }
        let done = empty(items);
        assert_eq!(done.state, JobState::Partial);
        let left = ["again", "replaced"];
        assert_eq!(done.status.errors.len(), 2);
        for ((path, why), name) in done.status.errors.iter().zip(left) {
            assert_eq!(*path, t.p(&format!("files/{name}")));
            assert!(why.starts_with("Another program has moved"), "{why}");
        }
        assert_eq!(in_trash(&t), [left; 2]);
        assert_eq!(read(&t.p("files/replaced")), "new");
    }

    /// It would be in the Trash without a record then, and could not be restored.
    #[test]
    fn empty_trash_leaves_the_record_if_another_item_has_come() {
        let t = TempDir::new("empty-trash-new-item");
        write(&t.p("files/file"), "1");
        write(&t.p("files/next"), "1");
        let items = trash_items(&t, &["file", "next"]);
        let at = t.p("files/file");
        during_purge(t.p("info/file.trashinfo"), move |now, _| {
            if now == "record" {
                write(&at, "new");
            }
        });
        // (this one comes with its record first)
        let next = t.p("info/next.trashinfo");
        during_purge(next.clone(), move |now, _| {
            if now == "record" {
                fs::remove_file(&next).unwrap();
                write(&next, "new");
            }
        });
        let done = empty(items);
        let [(path, why)] = &done.status.errors[..] else {
            panic!("{:?}", done.status.errors)
        };
        assert_eq!(*path, t.p("files/file"));
        let said = "It is deleted, but its record in the Trash is not: Another item has taken";
        assert!(why.starts_with(said), "{why}");
        assert_eq!(in_trash(&t), [vec!["file"], vec!["file", "next"]]);
        assert_eq!(read(&t.p("files/file")), "new");
        assert_eq!(read(&t.p("info/next.trashinfo")), "new");
    }

    /// Then nothing can be found there, which doesn't mean that it is deleted.
    #[test]
    fn empty_trash_says_so_if_the_drive_goes_meanwhile() {
        for (when, is_deleted) in [("item", false), ("record", true)] {
            let t = TempDir::new("empty-trash-unplugged");
            write(&t.p("files/file"), "1");
            let items = trash_items(&t, &["file"]);
            let dirs = ["files", "info"].map(|name| (t.p(name), t.p(&format!("{name}-gone"))));
            during_purge(t.p("info/file.trashinfo"), move |now, _| {
                if now == when {
                    dirs.iter()
                        .for_each(|(at, gone)| fs::rename(at, gone).unwrap());
                }
            });
            let done = empty(items);
            let (_, why) = &done.status.errors[0];
            let start = match is_deleted {
                true => "It is deleted, but its record in the Trash is not: Its Trash isn't",
                false => "Its Trash isn't there",
            };
            assert!(why.starts_with(start), "{why}");
            assert_eq!(t.p("files-gone/file").exists(), !is_deleted);
            assert!(t.p("info-gone/file.trashinfo").exists());
        }
    }

    /// It would be emptied at its new place, as it is still open.
    #[test]
    fn empty_trash_leaves_a_folder_that_is_moved_out_of_another_one() {
        for (moved, says_so, has_other) in [
            ("sub", "sub", false),
            ("sub", "deep", false),
            ("sub/deep", "deep", false),
            ("sub", "sub", true),
        ] {
            let t = TempDir::new("empty-trash-moved");
            let (folder, to) = (t.p("files/folder"), t.p("moved"));
            for n in 0..3 {
                write(&folder.join(format!("sub/{n}")), "1");
                write(&folder.join(format!("sub/deep/{n}")), "1");
            }
            // one is gone in there already
            let at = if says_so == "sub" { 1 } else { 4 };
            let (from, moved_to) = (folder.join(moved), to.clone());
            let other = folder.join(moved).join("other");
            during_purge(folder.clone(), move |says, _| {
                if says == format!("folder before · {at} deleted") && !moved_to.exists() {
                    fs::rename(&from, &moved_to).unwrap();
                    if has_other {
                        write(&from.join("other"), "1");
                    }
                }
            });
            let done = empty(trash_items(&t, &["folder"]));
            assert_eq!(files_in(&to), 6 - at, "{moved} {says_so}");
            assert_eq!(other.exists(), has_other);
            let [(path, why)] = &done.status.errors[..] else {
                panic!("{:?}", done.status.errors)
            };
            assert_eq!(*path, folder);
            assert!(why.starts_with("Another program has moved"), "{why}");
            assert_eq!(in_trash(&t), [["folder"]; 2]);
        }
    }

    /// If it is only away for a moment, for example because the server of a drive doesn't answer.
    #[test]
    fn empty_trash_stops_for_good_if_it_loses_a_folder() {
        let mut stops = 0;
        for at in 1.. {
            let (t, mut items) = full_trash("empty-trash-lost");
            items.retain(|item| item.is_dir);
            let (folder, away) = (t.p("files/folder"), t.p("away"));
            let left = Arc::new(AtomicU64::new(9));
            let (f, a, l) = (folder.clone(), away.clone(), left.clone());
            let mut asked = 0;
            during_purge(folder.clone(), move |_, _| {
                // (the first time is before it looks at the folder at all)
                if asked == at {
                    l.store(files_in(&f) as u64, Ordering::SeqCst);
                    fs::rename(&f, &a).unwrap();
                } else if a.exists() {
                    fs::rename(&a, &f).unwrap();
                }
                asked += 1;
            });
            let done = empty(items);
            let left = left.load(Ordering::SeqCst) as usize;
            if left == 9 {
                // (it asks fewer times than that)
                assert_eq!(done.state, JobState::Completed);
                break;
            }
            stops += 1;
            assert_eq!(files_in(&away), left, "{at}");
            let (_, why) = &done.status.errors[0];
            assert!(why.starts_with("Another program has moved"), "{at} {why}");
        }
        // (before all files and folders in it, each time that it looks at them)
        assert!(stops > 20, "{stops}");
    }

    #[test]
    fn empty_trash_keeps_the_record_of_what_is_still_there() {
        // something in the folder is gone when it is looked at, but not the folder
        let t = TempDir::new("empty-trash-inside");
        let (folder, sub) = (t.p("files/folder"), t.p("files/folder/sub"));
        fs::create_dir_all(&sub).unwrap();
        let mut asked = 0;
        during_purge(folder, move |_, _| {
            asked += 1;
            // (the first time is before it looks at the folder at all)
            if asked == 2 {
                fs::remove_dir(&sub).unwrap();
            }
        });
        let done = empty(trash_items(&t, &["folder"]));
        assert!(
            matches!(done.state, JobState::Failed(_)),
            "{:?}",
            done.state
        );
        assert_eq!(in_trash(&t), [["folder"]; 2]);

        // and the other way round, it says so
        let t = TempDir::new("empty-trash-record");
        write(&t.p("files/file"), "1");
        let items = trash_items(&t, &["file"]);
        let writable = |yes| {
            let mode = fs::Permissions::from_mode(if yes { 0o700 } else { 0o500 });
            fs::set_permissions(t.p("info"), mode).unwrap();
        };
        writable(false);
        if File::create(t.p("info/x")).is_ok() {
            return eprintln!("skipped: root can write everywhere");
        }
        let done = empty(items);
        writable(true);
        assert_eq!(done.state, JobState::Partial);
        let (_, why) = &done.status.errors[0];
        assert!(why.starts_with("It is deleted, but its record"), "{why}");
        assert_eq!(in_trash(&t), [vec![], vec!["file".to_string()]]);

        // if nobody can tell whether it still is its record, it isn't deleted
        write(&t.p("files/file"), "1");
        let items = trash_items(&t, &["file"]);
        let mode = |mode| fs::set_permissions(t.p("info"), fs::Permissions::from_mode(mode));
        mode(0o000).unwrap();
        let done = empty(items.clone());
        mode(0o700).unwrap();
        assert_eq!(
            done.state,
            JobState::Failed("file: Permission denied".into()),
            "{:?}",
            done.status.errors
        );
        assert_eq!(in_trash(&t), [["file"]; 2]);

        // and a drive that is gone takes everything with it
        for name in ["files", "info"] {
            fs::rename(t.p(name), t.p(&format!("{name}-gone"))).unwrap();
        }
        let done = empty(items);
        let (_, why) = &done.status.errors[0];
        assert!(why.starts_with("Its Trash isn't there"), "{why}");
        assert!(t.p("files-gone/file").exists());
    }

    /// As on a network mount that is gone: what the job wants to know about the item doesn't come.
    #[test]
    fn a_job_that_waits_for_its_drive_can_be_cancelled() {
        let t = TempDir::new("silent");
        let file = t.p("file");
        write(&file, "1");
        let mut s = svc();
        let delete = || {
            Task::Req(OpRequest::Delete {
                paths: vec![file.clone()],
            })
        };
        let silent = Reading(Arc::new(OnceLock::new()));
        let waiting = s.enqueue(delete(), true, silent);
        let next = s.submit(OpRequest::CreateDir { path: t.p("next") });
        let deadline = Instant::now() + Duration::from_secs(10);
        while !s.jobs().iter().any(|j| j.current.starts_with("Waiting")) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        s.cancel(waiting);
        wait_state(&s, waiting, |st| *st == JobState::Canceled);
        wait_state(&s, next, |st| *st == JobState::Completed);
        assert!(file.exists() && t.p("next").is_dir());

        // an answer that takes long: the job goes on with it
        let slow = Reading(Arc::new(OnceLock::new()));
        let id = s.enqueue(delete(), true, slow.clone());
        std::thread::sleep(Duration::from_millis(100));
        assert!(file.exists());
        let identity = Ident::lstat(&file).ok();
        slow.0.set([(file.clone(), identity)].into()).unwrap();
        wait_state(&s, id, |st| *st == JobState::Completed);
        assert!(!file.exists());
    }

    #[test]
    fn items_changed_after_selection_are_skipped() {
        let t = TempDir::new("ident");
        write(&t.p("blk/src/f"), "1");
        write(&t.p("blk/dst/f"), "2");
        write(&t.p("victim.txt"), "original");
        write(&t.p("moved.txt"), "m");
        write(&t.p("ren.txt"), "r");
        fs::create_dir(t.p("out")).unwrap();
        let mut s = svc();
        // park the worker on a conflict so the next jobs are queued, not run
        let blocker = s.submit(OpRequest::Copy {
            sources: vec![t.p("blk/src/f")],
            dest_dir: t.p("blk/dst"),
        });
        wait_state(&s, blocker, |st| {
            matches!(st, JobState::AwaitingDecision(_))
        });
        let del = s.submit(OpRequest::Delete {
            paths: vec![t.p("victim.txt")],
        });
        let mv = s.submit(OpRequest::Move {
            sources: vec![t.p("moved.txt")],
            dest_dir: t.p("out"),
        });
        let ren = s.submit(OpRequest::Rename {
            items: vec![(t.p("ren.txt"), "renamed.txt".into())],
        });
        let appeared = s.submit(OpRequest::Trash {
            paths: vec![t.p("later.txt")],
        });
        // meanwhile: the selected file is replaced, another modified, one appears
        fs::remove_file(t.p("victim.txt")).unwrap();
        write(&t.p("victim.txt"), "someone else's new file");
        write(&t.p("moved.txt"), "modified after selection");
        write(&t.p("ren.txt"), "also modified");
        write(&t.p("later.txt"), "appeared");
        s.resolve(blocker, ConflictChoice::Skip, false);
        // (wait_with drops other jobs' events, so wait for all, then collect them at once)
        for id in [blocker, del, mv, ren, appeared] {
            wait_state(&s, id, |st| st.is_finished());
        }
        let events = s.poll();
        for id in [del, mv, ren, appeared] {
            let ev = events
                .iter()
                .find(|OpEvent::Finished { id: e, .. }| *e == id)
                .expect("event");
            let OpEvent::Finished { state, undo, .. } = ev;
            match state {
                JobState::Failed(m) => assert!(m.contains("changed since it was selected"), "{m}"),
                other => panic!("{other:?}"),
            }
            assert!(undo.is_none());
        }
        assert_eq!(read(&t.p("victim.txt")), "someone else's new file");
        assert_eq!(read(&t.p("moved.txt")), "modified after selection");
        assert!(!t.p("out/moved.txt").exists());
        assert!(t.p("ren.txt").exists() && !t.p("renamed.txt").exists());
        assert!(t.p("later.txt").exists());
    }

    // ----- 2 + 11. cross-device move cleanup -----------------------------------------------------

    #[test]
    fn move_cleanup_removes_only_verified_copies() {
        let t = TempDir::new("cleanup");
        write(&t.p("src/keep/a.txt"), "a");
        write(&t.p("src/keep/b.txt"), "b");
        write(&t.p("src/sub/c.txt"), "c");
        write(&t.p("src/top.txt"), "top");
        let shared = Shared::default();
        let ctx = egui::Context::default();
        let mut r = test_runner(&shared, &ctx);
        let out = r.copy_tree(&t.p("src"), &t.p("dst"), true);
        assert!(out.complete && out.created_root, "{:?}", r.st.errors);
        // after the copy (before cleanup): one file is modified, one appears
        write(&t.p("src/keep/a.txt"), "changed!");
        write(&t.p("src/sub/new.txt"), "new");
        assert!(!r.finish_move(&t.p("src"), &out.man, &t.p("dst")));
        // changed and new entries (and the folders holding them) are kept
        assert_eq!(read(&t.p("src/keep/a.txt")), "changed!");
        assert_eq!(read(&t.p("src/sub/new.txt")), "new");
        // verified copies are removed
        assert!(!t.p("src/keep/b.txt").exists());
        assert!(!t.p("src/sub/c.txt").exists());
        assert!(!t.p("src/top.txt").exists());
        // the copy is intact
        assert_eq!(read(&t.p("dst/keep/a.txt")), "a");
        assert_eq!(read(&t.p("dst/sub/c.txt")), "c");
        let msgs: Vec<(PathBuf, String)> = r.st.errors.clone();
        assert_eq!(msgs.len(), 2, "{msgs:?}");
        assert!(
            msgs.iter()
                .any(|(p, m)| *p == t.p("src/keep/a.txt")
                    && m.contains("Changed after it was copied"))
        );
        assert!(
            msgs.iter()
                .any(|(p, m)| *p == t.p("src/sub") && m.contains("Folder kept"))
        );

        // a single file whose copy is still identical is removed
        write(&t.p("one.txt"), "1");
        let out = r.copy_tree(&t.p("one.txt"), &t.p("dst/one.txt"), true);
        assert!(r.finish_move(&t.p("one.txt"), &out.man, &t.p("dst/one.txt")));
        assert!(!t.p("one.txt").exists());
        assert_eq!(read(&t.p("dst/one.txt")), "1");
    }

    // ----- 3. creation receipts ------------------------------------------------------------------

    #[test]
    fn failed_copy_never_claims_existing_destination() {
        let t = TempDir::new("receipt");
        write(&t.p("src.txt"), "new");
        write(&t.p("theirs.txt"), "someone else's");
        write(&t.p("srcdir/x"), "x");
        write(&t.p("theirdir/y"), "y");
        let shared = Shared::default();
        let ctx = egui::Context::default();
        let mut r = test_runner(&shared, &ctx);
        // the destination appeared between choosing the name and copying
        let p = r.place_new(&t.p("src.txt"), &t.p("theirs.txt"), false);
        assert!(!p.complete && p.at.is_none());
        let out = r.copy_tree(&t.p("srcdir"), &t.p("theirdir"), false);
        assert!(!out.complete && !out.created_root);
        r.discard(&t.p("theirdir"), &out);
        assert!(r.undo_created.is_empty() && r.created.is_empty() && !r.progressed);
        assert_eq!(read(&t.p("theirs.txt")), "someone else's");
        assert_eq!(read(&t.p("theirdir/y")), "y");
        assert!(!t.p("theirdir/x").exists());
    }

    // ----- 4. containment by identity --------------------------------------------------------------

    #[test]
    fn containment_resolves_symlinks_before_dotdot() {
        let t = TempDir::new("contain");
        write(&t.p("a/f"), "1");
        fs::create_dir(t.p("a/inner")).unwrap();
        symlink(t.p("a/inner"), t.p("l")).unwrap();
        symlink(t.p("a"), t.p("alias")).unwrap();
        // "l/.." is really "a" (the symlink's target's parent), not the temp dir
        let id = |p: &Path| {
            let m = fs::symlink_metadata(p).unwrap();
            (m.dev(), m.ino())
        };
        assert!(ident::dir_is_ancestor_of(id(&t.p("a")), &t.p("l/..")).unwrap());
        assert!(ident::dir_is_ancestor_of(id(&t.p("a")), &t.p("alias/inner")).unwrap());
        assert!(ident::dir_is_ancestor_of(id(&t.p("a")), &t.p("a")).unwrap());
        assert!(!ident::dir_is_ancestor_of(id(&t.p("a")), &t.0).unwrap());
        let mut s = svc();
        let d = run(
            &mut s,
            OpRequest::Copy {
                sources: vec![t.p("a")],
                dest_dir: t.p("l/.."),
            },
        );
        match d.state {
            JobState::Failed(m) => assert!(m.contains("into itself"), "{m}"),
            other => panic!("{other:?}"),
        }
        assert!(!t.p("a/a").exists());
        let d = run(
            &mut s,
            OpRequest::Move {
                sources: vec![t.p("a")],
                dest_dir: t.p("alias/inner"),
            },
        );
        assert!(matches!(d.state, JobState::Failed(ref m) if m.contains("into itself")));
        assert!(t.p("a/f").exists());
    }

    // ----- 8. no-replace rename fallback ---------------------------------------------------------

    #[test]
    fn noreplace_fallback_never_overwrites() {
        let t = TempDir::new("fallback");
        write(&t.p("a"), "A");
        write(&t.p("b"), "B");
        let e = rename_noreplace_fallback(&t.p("a"), &t.p("b")).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::AlreadyExists);
        assert_eq!((read(&t.p("a")), read(&t.p("b"))), ("A".into(), "B".into()));
        rename_noreplace_fallback(&t.p("a"), &t.p("c")).unwrap();
        assert!(!t.p("a").exists());
        assert_eq!(read(&t.p("c")), "A");
        assert_eq!(fs::metadata(t.p("c")).unwrap().nlink(), 1);
        // where the numbers of two names don't tell whether they are of the same file
        let names = || {
            let mut names: Vec<_> = fs::read_dir(&t.0).unwrap().flatten().collect();
            names.sort_by_key(|e| e.file_name());
            let names = names.iter().map(|e| e.file_name().into_string().unwrap());
            names.collect::<Vec<_>>().join(" ")
        };
        fs::hard_link(t.p("c"), t.p("c2")).unwrap();
        assert!(remove_old_name(&t.p("c"), &t.p("c2")).unwrap());
        assert_eq!((read(&t.p("c2")), names()), ("A".into(), "b c2".into()));
        // what has replaced the old name meanwhile stays: a file that looks the same, or a folder
        let c2 = fs::metadata(t.p("c2")).unwrap();
        write(&t.p("c"), "X");
        set_times_nofollow(&t.p("c"), &c2).unwrap();
        assert!(!remove_old_name(&t.p("c"), &t.p("c2")).unwrap());
        assert_eq!(
            (read(&t.p("c")), read(&t.p("c2"))),
            ("X".into(), "A".into())
        );
        assert_eq!(names(), "b c c2");
        fs::remove_file(t.p("c")).unwrap();
        fs::create_dir(t.p("c")).unwrap();
        assert!(!remove_old_name(&t.p("c"), &t.p("c2")).unwrap());
        assert!(t.p("c").is_dir() && read(&t.p("c2")) == "A" && names() == "b c c2");
        // or gets another name if its own is taken once more
        let taken = [("c", 2), ("c (copy)", 1)].map(|(name, n)| (t.p(name), libc::EEXIST, n));
        KEPT_NAMES.lock().unwrap().extend(taken);
        assert!(!remove_old_name(&t.p("c"), &t.p("c2")).unwrap());
        assert!(t.p("c (copy)").is_dir() && names() == "b c (copy) c2");
        fs::remove_dir(t.p("c (copy)")).unwrap();
        write(&t.p("c"), "X");
        KEPT_NAMES.lock().unwrap().push((t.p("c"), libc::EEXIST, 2));
        assert!(!remove_old_name(&t.p("c"), &t.p("c2")).unwrap());
        assert_eq!(
            (read(&t.p("c (copy)")), names()),
            ("X".into(), "b c (copy) c2".into())
        );
        // the old name can be gone already
        fs::remove_file(t.p("c (copy)")).unwrap();
        assert!(remove_old_name(&t.p("c"), &t.p("c2")).unwrap());
        assert_eq!((read(&t.p("c2")), names()), ("A".into(), "b c2".into()));
        // it stays the only one if it can't be removed
        write(&t.p("ro/c"), "C");
        fs::set_permissions(t.p("ro"), fs::Permissions::from_mode(0o555)).unwrap();
        let e = rename_noreplace_fallback(&t.p("ro/c"), &t.p("c")).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::PermissionDenied);
        fs::hard_link(t.p("ro/c"), t.p("c")).unwrap();
        let e = remove_old_name(&t.p("ro/c"), &t.p("c")).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::PermissionDenied);
        fs::set_permissions(t.p("ro"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            (read(&t.p("ro/c")), names()),
            ("C".into(), "b c c2 ro".into())
        );
        fs::rename(t.p("c2"), t.p("c")).unwrap();
        assert!(!ident::can_be_fuse(&t.0));
        symlink("nowhere", t.p("ln")).unwrap();
        rename_noreplace_fallback(&t.p("ln"), &t.p("ln2")).unwrap();
        assert_eq!(fs::read_link(t.p("ln2")).unwrap(), PathBuf::from("nowhere"));
        assert!(!exists_nofollow(&t.p("ln")));
        // folders: reserved with mkdir, then renamed onto the empty reservation
        write(&t.p("d/inner"), "i");
        rename_noreplace_fallback(&t.p("d"), &t.p("e")).unwrap();
        assert!(!t.p("d").exists());
        assert_eq!(read(&t.p("e/inner")), "i");
        // a taken name (even an empty folder) is never replaced
        fs::create_dir(t.p("empty")).unwrap();
        let e = rename_noreplace_fallback(&t.p("e"), &t.p("empty")).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::AlreadyExists);
        assert!(t.p("e/inner").exists() && t.p("empty").is_dir());
        // into itself: a clear message, nothing left behind
        let e = rename_noreplace_fallback(&t.p("e"), &t.p("e/sub")).unwrap_err();
        assert!(e.to_string().contains("into itself"), "{e}");
        assert!(!t.p("e/sub").exists());
        // the destination folder is missing: the error is reported, the source stays
        assert!(rename_noreplace_fallback(&t.p("e"), &t.p("missing/e")).is_err());
        assert!(t.p("e/inner").exists());
        // without hard links, an empty file reserves the name
        File::create_new(t.p("g")).unwrap();
        rename_to_reserved(&t.p("c"), &t.p("g")).unwrap();
        assert!(read(&t.p("g")) == "A" && !t.p("c").exists());
        // it is given up if there is nothing to rename, but not once somebody has written to it
        File::create_new(t.p("h")).unwrap();
        assert!(rename_to_reserved(&t.p("c"), &t.p("h")).is_err());
        assert!(!t.p("h").exists());
        write(&t.p("h"), "H");
        let e = rename_to_reserved(&t.p("g"), &t.p("h")).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::AlreadyExists);
        assert_eq!((read(&t.p("g")), read(&t.p("h"))), ("A".into(), "H".into()));
        // nor while somebody is about to
        let mut theirs = File::create_new(t.p("i")).unwrap();
        let e = rename_to_reserved(&t.p("g"), &t.p("i")).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::AlreadyExists);
        theirs.write_all(b"I").unwrap();
        assert_eq!((read(&t.p("g")), read(&t.p("i"))), ("A".into(), "I".into()));
    }

    #[test]
    fn what_replaces_an_item_while_it_is_copied_is_not_removed_with_the_copy() {
        let t = TempDir::new("replacedcopy");
        write(&t.p("src/file"), "old");
        write(&t.p("src/other"), "other");
        symlink("nowhere", t.p("src/link")).unwrap();
        for name in ["file", "link"] {
            let saved = (t.p("dst").join(name), "new".into());
            MEANWHILE.lock().unwrap().push(saved);
        }
        let (shared, ctx) = (Arc::default(), egui::Context::default());
        let mut r = test_runner(&shared, &ctx);
        let out = r.copy_tree(&t.p("src"), &t.p("dst"), false);
        // neither counts as copied
        let errors: Vec<_> = r.st.errors.iter().map(|(p, e)| (p.clone(), &**e)).collect();
        let mut names = errors.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, ["file", "link"].map(|name| t.p("src").join(name)));
        assert!(errors.iter().all(|(_, e)| *e == REPLACED) && !out.complete);
        r.discard(&t.p("dst"), &out);
        assert_eq!(
            (read(&t.p("dst/file")), read(&t.p("dst/link"))),
            ("new".into(), "new".into())
        );
        assert!(!t.p("dst/other").exists());
    }

    #[test]
    fn a_copy_that_is_replaced_once_it_has_its_name_is_not_ours() {
        let t = TempDir::new("notours");
        for name in ["a", "b", "c"] {
            write(&t.p("src").join(name), name);
        }
        fs::create_dir(t.p("dst")).unwrap();
        // Undo would remove it
        MEANWHILE.lock().unwrap().push((t.p("dst/a"), "new".into()));
        let mut s = svc();
        let sources = ["a", "b"].map(|name| t.p("src").join(name)).to_vec();
        let dest_dir = t.p("dst");
        let done = run(&mut s, OpRequest::Copy { sources, dest_dir });
        assert_eq!(done.state, JobState::Partial);
        assert_eq!(done.status.errors.len(), 1, "{:?}", done.status.errors);
        assert_eq!(done.status.errors[0].0, t.p("dst/a"));
        s.undo(done.undo.unwrap());
        let started = Instant::now();
        while t.p("dst/b").exists() {
            assert!(started.elapsed() < Duration::from_secs(30));
            s.poll();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(read(&t.p("dst/a")), "new");
        // a move would remove the original
        let (shared, ctx) = (Arc::default(), egui::Context::default());
        let mut r = test_runner(&shared, &ctx);
        let out = r.copy_tree(&t.p("src"), &t.p("moved"), true);
        write(&t.p("new"), "new");
        fs::rename(t.p("new"), t.p("moved/a")).unwrap();
        fs::write(t.p("moved/b"), "changed").unwrap();
        assert!(out.complete && !r.finish_move(&t.p("src"), &out.man, &t.p("moved")));
        assert_eq!(
            (read(&t.p("src/a")), read(&t.p("src/b"))),
            ("a".into(), "b".into())
        );
        assert!(!t.p("src/c").exists() && read(&t.p("moved/c")) == "c");
        // also where a drive tells nothing but the size
        let mut out = r.copy_tree(&t.p("src"), &t.p("sizes"), true);
        out.man.drive = Drive::ByName;
        out.man.entries.iter_mut().for_each(|e| e.made = None);
        fs::write(t.p("sizes/a"), "").unwrap();
        assert!(!r.finish_move(&t.p("src"), &out.man, &t.p("sizes")));
        assert!(t.p("src/a").exists() && !t.p("src/b").exists());
        // or where the copy was already cut short when it was looked at for the first time
        for drive in [Drive::Exact, Drive::ByName] {
            write(&t.p("src/b"), "b");
            let mut out = r.copy_tree(&t.p("src"), &t.p("cut"), true);
            fs::write(t.p("cut/a"), "").unwrap();
            out.man.drive = drive;
            for e in &mut out.man.entries {
                e.made = fs::symlink_metadata(at(&t.p("cut"), &e.rel)).ok();
            }
            assert!(!r.finish_move(&t.p("src"), &out.man, &t.p("cut")));
            assert!(t.p("src/a").exists() && !t.p("src/b").exists());
            fs::remove_dir_all(t.p("cut")).unwrap();
        }
        // or the kind, and what happens while it is found out whether somebody writes to the original
        for name in ["b", "c", "d"] {
            write(&t.p("src").join(name), name);
        }
        let mut out = r.copy_tree(&t.p("src"), &t.p("kinds"), true);
        out.man.drive = Drive::ByName;
        out.man.entries.iter_mut().for_each(|e| e.made = None);
        for name in ["a", "b"] {
            fs::remove_file(t.p("kinds").join(name)).unwrap();
        }
        fs::create_dir(t.p("kinds/a")).unwrap();
        std::os::unix::fs::symlink("elsewhere", t.p("kinds/b")).unwrap();
        let late = (t.p("kinds/c"), "changed".into());
        MEANWHILE.lock().unwrap().push(late);
        assert!(!r.finish_move(&t.p("src"), &out.man, &t.p("kinds")));
        let is_left = ["a", "b", "c", "d"].map(|name| t.p("src").join(name).exists());
        assert_eq!(is_left, [true, true, true, false]);
    }

    #[test]
    fn what_replaces_a_trial_file_is_not_removed_with_it() {
        let t = TempDir::new("trialfile");
        fs::create_dir(t.p("d")).unwrap();
        MEANWHILE.lock().unwrap().push((t.p("d"), "new".into()));
        let (shared, ctx) = (Arc::default(), egui::Context::default());
        test_runner(&shared, &ctx).can_rename(&t.p("d"), false);
        let left = fs::read_dir(t.p("d")).unwrap();
        let left: Vec<_> = left.map(|e| read(&e.unwrap().path())).collect();
        assert_eq!(left, ["new"]);
    }

    #[test]
    fn what_is_saved_under_the_new_name_stays_if_the_old_one_does() {
        let t = TempDir::new("oldstays");
        write(&t.p("closed/a"), "old");
        let mode = |mode| {
            fs::set_permissions(t.p("closed"), fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(0o500);
        let result = rename_noreplace_fallback(&t.p("closed/a"), &t.p("b"));
        mode(0o700);
        assert_eq!(result.unwrap_err().kind(), ErrorKind::PermissionDenied);
        assert!(read(&t.p("closed/a")) == "old" && !t.p("b").exists());
        // if that has happened before, the name is taken
        ident::tests::stand_in(t.p("sshfs"), "fuse.sshfs");
        write(&t.p("sshfs/a"), "old");
        for (from, to) in [("closed/a", "c"), ("sshfs/a", "sshfs/c")] {
            MEANWHILE.lock().unwrap().push((t.p(to), "saved".into()));
            let e = rename_noreplace_fallback(&t.p(from), &t.p(to)).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::AlreadyExists, "{from}");
            let both = (read(&t.p(from)), read(&t.p(to)));
            assert_eq!(both, ("old".into(), "saved".into()), "{from}");
        }
        // It can also look like ours. Then nothing is removed, and nothing counts as renamed.
        write(&t.p("sshfs/closed/a"), "old");
        let mode = |mode| {
            let mode = fs::Permissions::from_mode(mode);
            fs::set_permissions(t.p("sshfs/closed"), mode).unwrap();
        };
        mode(0o500);
        for (from, saved, expected) in [
            ("sshfs/closed/a", None, ErrorKind::PermissionDenied),
            ("sshfs/closed/a", Some("new"), ErrorKind::PermissionDenied),
            ("sshfs/a", Some("new"), ErrorKind::Other),
        ] {
            let to = t.p("sshfs/d");
            if let Some(text) = saved {
                MEANWHILE.lock().unwrap().push((to.clone(), text.into()));
            }
            let e = rename_noreplace_fallback(&t.p(from), &to).unwrap_err();
            MEANWHILE.lock().unwrap().retain(|(p, _)| *p != to);
            assert_eq!(e.kind(), expected, "{from} {saved:?}: {e}");
            assert_eq!(read(&t.p(from)), "old");
            assert_eq!(fs::read_to_string(&to).ok().as_deref(), saved);
            let _ = fs::remove_file(&to);
        }
        mode(0o700);
        assert_eq!(fs::read_dir(t.p("sshfs")).unwrap().count(), 3);
        // nor if a server doesn't answer, or if something else has both names by now
        let [from, to] = ["sshfs/a", "sshfs/d"].map(|name| t.p(name));
        for (saved, is_silent, left) in [
            ([Some("newer"), None], true, ("newer", "old")),
            ([None, Some("newest")], true, ("old", "newest")),
            ([Some("newer"), Some("newest")], false, ("newer", "newest")),
        ] {
            write(&from, "old");
            for (p, text) in [&from, &to].into_iter().zip(saved) {
                let saved = text.map(|text| (p.clone(), text.into()));
                MEANWHILE.lock().unwrap().extend(saved);
            }
            if is_silent {
                let silent = (to.clone(), from.join("below"), usize::MAX);
                ident::tests::OUTDATED.lock().unwrap().push(silent);
            }
            let e = rename_noreplace_fallback(&from, &to).unwrap_err();
            let mine = |p: &PathBuf| *p == from || *p == to;
            MEANWHILE.lock().unwrap().retain(|(p, _)| !mine(p));
            let mut outdated = ident::tests::OUTDATED.lock().unwrap();
            outdated.retain(|(p, ..)| !mine(p));
            drop(outdated);
            assert_eq!(e.kind(), ErrorKind::Other, "{saved:?}: {e}");
            assert_eq!((&*read(&from), &*read(&to)), left);
            fs::remove_file(&to).unwrap();
        }
        assert_eq!(fs::read_dir(t.p("sshfs")).unwrap().count(), 3);
        // the same if another program has replaced it by then
        fs::hard_link(t.p("closed/a"), t.p("b")).unwrap();
        let linked = Ident::of(&fs::symlink_metadata(t.p("b")).unwrap());
        write(&t.p("new"), "saved");
        fs::rename(t.p("new"), t.p("b")).unwrap();
        unlink_again(&t.p("b"), &linked);
        assert_eq!(read(&t.p("b")), "saved");
        // or if a server doesn't answer
        fs::remove_file(t.p("b")).unwrap();
        fs::hard_link(t.p("closed/a"), t.p("b")).unwrap();
        let outdated = (t.p("b"), t.p("gone"), 1);
        ident::tests::OUTDATED.lock().unwrap().push(outdated);
        unlink_again(&t.p("b"), &linked);
        assert_eq!(read(&t.p("b")), "old");
    }

    /// Whose file has which name can stay unclear on sshfs. Then the copy stays, too.
    #[test]
    fn a_copy_is_only_removed_while_its_hidden_name_is_ours() {
        let t = TempDir::new("unclear");
        ident::tests::stand_in(t.p("sshfs"), "fuse.sshfs");
        fs::create_dir(t.p("sshfs")).unwrap();
        let (src, dst) = (t.p("src/a"), t.p("sshfs/a"));
        for mv in [false, true] {
            let (shared, ctx) = (Shared::default(), egui::Context::default());
            let mut r = test_runner(&shared, &ctx);
            // (with the same size and about the same date as what is saved there, also if that takes long)
            write(&src, "old");
            let soon = std::time::SystemTime::now() + Duration::from_secs(2);
            let file = File::options().write(true).open(&src).unwrap();
            file.set_modified(soon).unwrap();
            drop(file);
            let errors = [libc::EXDEV, libc::EINVAL];
            let errors = errors[usize::from(!mv)..].iter();
            let errors = errors.map(|error| (dst.clone(), *error, 1));
            KEPT_NAMES.lock().unwrap().extend(errors);
            MEANWHILE.lock().unwrap().push((dst.clone(), "new".into()));
            let placed = r.place_new(&src, &dst, mv);
            MEANWHILE.lock().unwrap().retain(|(p, _)| *p != dst);
            assert!(!placed.complete && placed.at.is_none());
            assert_eq!((read(&src), read(&dst)), ("old".into(), "new".into()));
            fs::remove_file(&dst).unwrap();
            let left = fs::read_dir(t.p("sshfs")).unwrap();
            let left: Vec<_> = left.map(|e| e.unwrap().path()).collect();
            assert!(left.len() == 1 && is_temp_name(&left[0]), "{left:?}");
            assert_eq!(read(&left[0]), "old");
            let said: Vec<_> = r.st.errors.iter().map(|(p, why)| (p, &**why)).collect();
            assert!(said[0].0 == &left[0] && said[0].1.contains("left there"));
            assert!(said[1].0 == &src && said[1].1.contains("look at both items"));
            assert_eq!(said.len(), 2, "{said:?}");
            assert!(!made_up_names().contains(&left[0]));
            fs::remove_file(&left[0]).unwrap();
        }
    }

    /// Another program saves something in a copy that isn't whole yet, which then gets no name.
    #[test]
    fn what_others_have_put_into_a_copy_is_not_removed_with_it() {
        let t = TempDir::new("addedto");
        write(&t.p("src/d/e/f"), "f");
        write(&t.p("src/d/g"), "g");
        write(&t.p("src/d/h/i"), "i");
        fs::set_permissions(t.p("src/d/e"), fs::Permissions::from_mode(0o500)).unwrap();
        let (shared, ctx) = (Shared::default(), egui::Context::default());
        let mut r = test_runner(&shared, &ctx);
        let tmp = temp_name(&t.0, Path::new("d"));
        let out = r.copy_tree(&t.p("src/d"), &tmp, false);
        assert!(out.complete);
        fs::set_permissions(tmp.join("e"), fs::Permissions::from_mode(0o700)).unwrap();
        write(&tmp.join("e/theirs"), "theirs");
        write(&tmp.join("h/theirs"), "theirs");
        write(&tmp.join("new/theirs"), "theirs");
        fs::set_permissions(tmp.join("new"), fs::Permissions::from_mode(0o500)).unwrap();
        r.discard(&tmp, &out);
        let mode = fs::symlink_metadata(tmp.join("new")).unwrap().mode();
        assert_eq!(mode & 0o777, 0o500);
        let left = walkdir::WalkDir::new(&tmp).sort_by_file_name();
        let left = left.into_iter().map(|e| e.unwrap().into_path());
        let left: Vec<_> = left.filter(|p| p.is_file()).collect();
        assert_eq!(left, ["e", "h", "new"].map(|p| tmp.join(p).join("theirs")));
        assert_eq!(r.st.errors.len(), 1, "{:?}", r.st.errors);
        assert_eq!(r.st.errors[0].0, tmp);
        // the usual case
        let tmp = temp_name(&t.0, Path::new("d"));
        let out = r.copy_tree(&t.p("src/d"), &tmp, false);
        r.discard(&tmp, &out);
        assert!(!exists_nofollow(&tmp) && r.st.errors.len() == 1);
        // what has taken the place of something that was copied, or was written into it
        write(&t.p("src/d/h/j"), "j");
        std::os::unix::fs::symlink("g", t.p("src/d/k")).unwrap();
        let tmp = temp_name(&t.0, Path::new("d"));
        let out = r.copy_tree(&t.p("src/d"), &tmp, false);
        fs::write(t.p("theirs"), "g").unwrap();
        fs::rename(t.p("theirs"), tmp.join("g")).unwrap();
        fs::write(tmp.join("h/i"), "theirs").unwrap();
        let open = fs::Permissions::from_mode(0o700);
        fs::set_permissions(tmp.join("e"), open.clone()).unwrap();
        fs::rename(tmp.join("e"), t.p("e")).unwrap();
        write(&tmp.join("e/f"), "f");
        fs::remove_file(tmp.join("k")).unwrap();
        std::os::unix::fs::symlink("theirs", tmp.join("k")).unwrap();
        r.discard(&tmp, &out);
        for (name, text) in [("g", "g"), ("h/i", "theirs"), ("e/f", "f")] {
            assert_eq!(read(&tmp.join(name)), text, "{name}");
        }
        assert_eq!(fs::read_link(tmp.join("k")).unwrap(), Path::new("theirs"));
        assert!(!tmp.join("h/j").exists());
        assert_eq!(r.st.errors.len(), 2, "{:?}", r.st.errors);
        // the same for a single file
        for taken in [true, false] {
            let tmp = temp_name(&t.0, Path::new("g"));
            let out = r.copy_tree(&t.p("src/d/g"), &tmp, false);
            if taken {
                fs::write(t.p("theirs"), "g").unwrap();
                fs::rename(t.p("theirs"), &tmp).unwrap();
            }
            r.discard(&tmp, &out);
            // (nothing is ours any more under this name, whatever comes there)
            assert!(tmp.exists() == taken && !made_up_names().contains(&tmp));
            assert_eq!(r.st.errors.len(), 3, "{:?}", r.st.errors);
        }
        // and one that is not even finished
        for drive in [Drive::Exact, Drive::Rounding, Drive::ByName] {
            let unfinished = || {
                let mut file = File::create_new(t.p("half")).unwrap();
                file.write_all(b"half").unwrap();
                file
            };
            let file = unfinished();
            fs::rename(t.p("half"), t.p("ours")).unwrap();
            write(&t.p("half"), "theirs");
            r.remove_unfinished(&t.p("half"), file, drive);
            assert_eq!(read(&t.p("half")), "theirs", "{drive:?}");
            fs::remove_file(t.p("half")).unwrap();
            // (also if it looks like ours)
            let file = unfinished();
            fs::rename(t.p("half"), t.p("ours")).unwrap();
            write(&t.p("half"), "HALF");
            r.remove_unfinished(&t.p("half"), file, drive);
            assert_eq!(read(&t.p("half")), "HALF", "{drive:?}");
            fs::remove_file(t.p("half")).unwrap();
            // (where each name has a number of its own, that tells nothing)
            let file = unfinished();
            let date = file.metadata().unwrap().modified().unwrap();
            write(&t.p("other"), "half");
            let other = File::open(t.p("other")).unwrap();
            other.set_modified(date).unwrap();
            let is_there =
                still_there(&t.p("other"), &file, drive).is_ok_and(|there| there.is_some());
            assert_eq!(is_there, drive == Drive::ByName);
            fs::remove_file(t.p("half")).unwrap();
            r.remove_unfinished(&t.p("half"), unfinished(), drive);
            assert!(!t.p("half").exists(), "{drive:?}");
            fs::remove_file(t.p("ours")).unwrap();
        }
        fs::set_permissions(t.p("src/d/e"), open).unwrap();
    }

    /// If the cable of a phone is pulled, nothing is found there any more, but a part of the copy is still on it.
    #[test]
    fn an_unfinished_copy_that_is_not_found_is_only_gone_if_it_was_removed() {
        let t = TempDir::new("cut-off");
        let half = t.p("dir/half");
        for drive in [Drive::Exact, Drive::Rounding, Drive::ByName] {
            for (what, is_gone) in [
                ("nothing", true),
                ("file", true),
                ("other name", true),
                ("dir", true),
                ("moved", false),
            ] {
                fs::create_dir(t.p("dir")).unwrap();
                write(&half, "half");
                let open = |p: &Path| File::options().append(true).open(p).unwrap();
                let (file, pinned) = (open(&half), pin(&half).unwrap());
                match what {
                    "file" => fs::remove_file(&half).unwrap(),
                    "other name" => fs::rename(&half, t.p("dir/other")).unwrap(),
                    "dir" => fs::remove_dir_all(t.p("dir")).unwrap(),
                    "moved" => fs::rename(t.p("dir"), t.p("moved")).unwrap(),
                    _ => {}
                }
                let removed = [
                    remove_unfinished(&half, file, drive),
                    remove_new(&half, &pinned),
                ];
                assert_eq!(
                    removed.map(|r| r.is_ok()),
                    [is_gone; 2],
                    "{what}, {drive:?}"
                );
                assert!(!half.exists());
                assert_eq!(t.p("moved/half").exists(), !is_gone);
                for dir in ["dir", "moved"] {
                    let _ = fs::remove_dir_all(t.p(dir));
                }
            }
        }
    }

    /// Stand in for another program: it removes the second folder just before something gets the
    /// first name.
    static REMOVED: Mutex<Vec<(PathBuf, PathBuf)>> = Mutex::new(vec![]);
    /// Stand in for names that a server doesn't give to anything, with its error and how often.
    static KEPT_NAMES: Mutex<Vec<(PathBuf, i32, usize)>> = Mutex::new(vec![]);
    /// Stand in for folders where things can be made, but not renamed.
    static NO_RENAMES: Mutex<Vec<PathBuf>> = Mutex::new(vec![]);
    /// Stand in for folders where a file that gets another name keeps its old one as well.
    static OLD_NAMES_STAY: Mutex<Vec<PathBuf>> = Mutex::new(vec![]);
    /// Stand in for folders where another program always takes a new name first.
    static TAKEN_NAMES: Mutex<Vec<PathBuf>> = Mutex::new(vec![]);
    /// Stand in for another program: what it saves under these names as soon as the new one is
    /// taken ("" if it deletes the file), and what the new one shows it then.
    pub(in crate::fs) static MEANWHILE: Mutex<Vec<(PathBuf, String)>> = Mutex::new(vec![]);
    /// It renames the folder around it instead.
    const MOVES_FOLDER: &str = "(the folder)";
    /// It moves the file "x" in there to the folder "B" beside it, on a phone.
    const MOVES_X: &str = "(x)";
    pub(super) fn meanwhile(from: &Path, to: &Path) {
        let mut all = MEANWHILE.lock().unwrap();
        let moves_folder = |(p, text): &(PathBuf, String)| p == from && text == MOVES_FOLDER;
        if let Some(i) = all.iter().position(moves_folder) {
            all.swap_remove(i);
            let dir = from.parent().unwrap();
            return fs::rename(dir, dir.with_extension("moved")).unwrap();
        }
        let moves_x = |(p, text): &(PathBuf, String)| from.parent() == Some(p) && text == MOVES_X;
        if let Some(i) = all.iter().position(moves_x) {
            let (dir, _) = all.swap_remove(i);
            return devices::tests::moved_by_others(&dir.join("x"), &dir.with_file_name("B/x"));
        }
        // (or in a folder, whatever the name there, or in the one for a trial of links in it)
        let is_there = |p: &PathBuf| {
            let trial = from.parent().filter(|dir| is_temp_name(dir));
            p == from || [from.parent(), trial.and_then(Path::parent)].contains(&Some(&**p))
        };
        if let Some((_, text)) = all.iter_mut().find(|(p, _)| is_there(p)) {
            if text.is_empty() {
                fs::remove_file(from).unwrap();
            } else {
                write(&from.with_extension("new"), text);
                fs::rename(from.with_extension("new"), from).unwrap();
            }
            *text = read(to);
        }
    }

    /// Stand in for servers with hard links of their own kind: a "mac" or "windows".
    static ODD_LINKS: Mutex<Vec<(PathBuf, &str)>> = Mutex::new(vec![]);
    pub(super) fn is_odd(p: &Path, kind: &str) -> bool {
        let all = ODD_LINKS.lock().unwrap();
        let real = |dir: &Path| fs::canonicalize(dir).ok();
        let is_in = |dir| {
            real(p.parent().unwrap())
                .zip(real(dir))
                .is_some_and(|(p, dir)| p.starts_with(dir))
        };
        all.iter().any(|(dir, k)| *k == kind && is_in(dir))
    }
    /// A Mac follows links. Also, somebody there puts a link to the old name in the place of each new one that
    /// isn't hidden. There and on Linux, a file that is only read can't get one: that stands in for one of another user.
    pub(super) fn odd_link(from: &Path, to: &Path) -> Option<io::Result<()>> {
        let is_others = || fs::metadata(from).is_ok_and(|m| m.mode() & 0o777 == 0o400);
        let answers = [("linux", libc::EACCES), ("mac", libc::EPERM)];
        let answer = answers.iter().find(|(server, _)| is_odd(from, server));
        if let Some((_, e)) = answer.filter(|_| is_others()) {
            return Some(Err(io::Error::from_raw_os_error(*e)));
        }
        if is_odd(from, "lost") {
            fs::hard_link(from, to).unwrap();
            return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
        }
        if is_odd(from, "full") {
            return Some(Err(io::Error::from_raw_os_error(libc::EPERM)));
        }
        if !is_odd(from, "mac") {
            return None;
        }
        let done = fs::canonicalize(from).and_then(|file| fs::hard_link(file, to));
        let is_hidden = |p: &Path| is_temp_name(p) || p.parent().is_some_and(is_temp_name);
        if done.is_ok() && !is_hidden(from) && !is_hidden(to) {
            fs::remove_file(to).unwrap();
            symlink(from, to).unwrap();
        }
        Some(done)
    }
    /// Windows removes no name of a file that is only read.
    pub(super) fn keeps_name(p: &Path) -> bool {
        let is_read_only = || fs::metadata(p).is_ok_and(|m| m.permissions().readonly());
        is_odd(p, "windows") && is_read_only()
    }
    /// Windows removes the first of two names of the same file.
    pub(super) fn before_odd_rename(from: &Path, to: &Path) {
        let number = |p| fs::symlink_metadata(p).ok().map(|m| m.ino());
        if is_odd(from, "windows") && number(from) == number(to) {
            let aside = from.with_extension("aside");
            fs::rename(to, &aside).unwrap();
            fs::remove_file(aside).unwrap();
        }
    }

    #[test]
    fn a_server_with_odd_hard_links_loses_nothing() {
        let t = TempDir::new("oddlinks");
        for (server, links) in [
            ("linux", Links::Usual),
            ("mac", Links::Odd),
            ("windows", Links::Windows),
        ] {
            let dir = t.p(server);
            fs::create_dir(&dir).unwrap();
            ident::tests::stand_in(dir.clone(), "fuse.sshfs");
            ODD_LINKS.lock().unwrap().push((dir.clone(), server));
            let names = || {
                let names = fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name());
                let mut names: Vec<_> = names.map(|n| n.into_string().unwrap()).collect();
                names.sort();
                names.join(" ")
            };
            write(&dir.join("a"), "A");
            assert_eq!(links_at(&dir.join("a")), links, "{server}");
            assert_eq!(names(), "a", "{server}");
            rename_noreplace_fallback(&dir.join("a"), &dir.join("b")).unwrap();
            assert_eq!(names(), "b", "{server}");
            let is_link = fs::symlink_metadata(dir.join("b")).unwrap().is_symlink();
            assert!(!is_link && read(&dir.join("b")) == "A", "{server}");
            // a name that is taken stays that
            write(&dir.join("c"), "C");
            let e = rename_noreplace_fallback(&dir.join("b"), &dir.join("c")).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::AlreadyExists, "{server}");
            assert_eq!(read(&dir.join("b")) + &read(&dir.join("c")), "AC");
            assert_eq!(names(), "b c", "{server}");
            // What somebody else saves under the new name as soon as that is taken stays. (Where hard links are odd,
            // the file already has that name then, as after any rename.)
            let saved = (dir.join("d"), "saved".into());
            MEANWHILE.lock().unwrap().push(saved);
            let done = rename_noreplace_fallback(&dir.join("b"), &dir.join("d"));
            assert_eq!(done.is_err(), links == Links::Usual, "{server}: {done:?}");
            assert_eq!(read(&dir.join("d")), "saved", "{server}");
            if done.is_ok() {
                assert_eq!(names(), "c d", "{server}");
                write(&dir.join("b"), "A");
            }
            assert_eq!(read(&dir.join("b")), "A", "{server}");
            assert_eq!(names(), "b c d", "{server}");
            // a copy has a hidden name from the start
            let copy = temp_name(&dir, Path::new("e"));
            write(&copy, "E");
            rename_noreplace_fallback(&copy, &dir.join("e")).unwrap();
            assert_eq!(
                (names(), read(&dir.join("e"))),
                ("b c d e".into(), "E".into())
            );
            // what can't get a second name is renamed all the same, also a special file
            fs::set_permissions(dir.join("e"), fs::Permissions::from_mode(0o400)).unwrap();
            let _socket = std::os::unix::net::UnixListener::bind(dir.join("f")).unwrap();
            for (from, to, all) in [("e", "g", "b c d f g"), ("f", "h", "b c d g h")] {
                let [from, to] = [from, to].map(|name| dir.join(name));
                let e = rename_noreplace_fallback(&from, &dir.join("c")).unwrap_err();
                assert_eq!(e.kind(), ErrorKind::AlreadyExists, "{server}");
                assert!(exists_nofollow(&from), "{server}: {}", names());
                rename_noreplace_fallback(&from, &to).unwrap();
                assert_eq!(names(), all, "{server}");
            }
            assert_eq!(read(&dir.join("g")) + &read(&dir.join("c")), "EC");
            // What somebody else saves under the old name meanwhile stays, also if that only looks like a hidden one.
            let old = dir.join("i.filespace-1-2");
            write(&old, "I");
            MEANWHILE.lock().unwrap().push((old.clone(), "new".into()));
            rename_noreplace_fallback(&old, &dir.join("i")).unwrap();
            assert_eq!(read(&old) + &read(&dir.join("i")), "newI", "{server}");
            // Then the file can't get the old name back. That isn't an error after which `from` can be tried again.
            let from = dir.join("k");
            write(&from, "K");
            MEANWHILE.lock().unwrap().push((from.clone(), "new".into()));
            let to = dir.join("c");
            let done = rename_noreplace_fallback(&from, &to);
            if links != Links::Usual {
                let e = done.unwrap_err();
                assert_eq!(e.kind(), ErrorKind::Other, "{server}: {e}");
                assert!(io_msg(&e).contains("k (copy)"), "{server}: {e}");
                assert_eq!(read(&from) + &read(&dir.join("k (copy)")), "newK");
            }
            assert_eq!(read(&to), "C", "{server}");
            MEANWHILE.lock().unwrap().retain(|(p, _)| *p != from);
            // There can be no room in the path for a hidden name. (4,095 bytes are the most.)
            let mut deep = dir.join("deep");
            while deep.as_os_str().len() < 4_090 {
                let room = 4_092 - deep.as_os_str().len();
                deep.push("x".repeat(if room > 220 { 200 } else { room - 1 }));
            }
            fs::create_dir_all(&deep).unwrap();
            write(&deep.join("a"), "A");
            write(&deep.join("b"), "B");
            let e = rename_noreplace_fallback(&deep.join("a"), &deep.join("b")).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::AlreadyExists, "{server}: {e}");
            fs::remove_file(deep.join("b")).unwrap();
            rename_noreplace_fallback(&deep.join("a"), &deep.join("b")).unwrap();
            assert_eq!(read(&deep.join("b")), "A", "{server}");
            assert_eq!(fs::read_dir(&deep).unwrap().count(), 1, "{server}");
            // If the answer to the link gets lost, that isn't a taken name: the file can have it by then.
            let sub = dir.join("sub");
            fs::create_dir(&sub).unwrap();
            let [from, to] = ["a", "b"].map(|name| sub.join(name));
            write(&from, "A");
            if server == "windows" {
                const LINKED: Deed = |to, from| fs::hard_link(from, to).unwrap();
                ANSWERS
                    .lock()
                    .unwrap()
                    .push((to.clone(), libc::EIO, LINKED));
                let e = rename_noreplace_fallback(&from, &to).unwrap_err();
                assert_eq!(e.raw_os_error(), Some(libc::EIO), "{e}");
                assert_eq!(read(&from) + &read(&to), "AA");
                assert_eq!(fs::read_dir(&sub).unwrap().count(), 2);
                fs::remove_file(&to).unwrap();
            }
            // If the folder gets another name meanwhile, the error says how the file is called in there.
            let moves = (from.clone(), MOVES_FOLDER.into());
            if links != Links::Usual {
                MEANWHILE.lock().unwrap().push(moves);
                let e = rename_noreplace_fallback(&from, &to).unwrap_err();
                let left: Vec<_> = fs::read_dir(dir.join("sub.moved")).unwrap().collect();
                let [Ok(left)] = &left[..] else {
                    panic!("{left:?}")
                };
                assert_eq!(read(&left.path()), "A", "{server}");
                let name = left.file_name().into_string().unwrap();
                assert!(io_msg(&e).contains(&name), "{server}: {e}");
                assert_eq!(e.kind(), ErrorKind::Other, "{server}: {e}");
            }
        }
        // A trial that can't make its files says nothing about links.
        fs::create_dir(t.p("rules")).unwrap();
        ODD_LINKS.lock().unwrap().push((t.p("rules"), "closed"));
        assert_eq!(links_at(&t.p("rules/a")), Links::Unknown);
        assert_eq!(fs::read_dir(t.p("rules")).unwrap().count(), 0);
        // The files there have links all the same, or the drive is full: then they keep their names.
        fs::create_dir(t.p("full")).unwrap();
        ODD_LINKS.lock().unwrap().push((t.p("full"), "full"));
        for (dir, name) in [("rules", "b"), ("full", "a")] {
            let dir = t.p(dir);
            ident::tests::stand_in(dir.clone(), "fuse.sshfs");
            for mode in [0o644, 0o444] {
                write(&dir.join("a"), "A");
                let made = fs::set_permissions(dir.join("a"), fs::Permissions::from_mode(mode));
                made.unwrap();
                let done = rename_noreplace_fallback(&dir.join("a"), &dir.join("b"));
                assert_eq!(done.is_ok(), name == "b", "{dir:?}: {done:?}");
                assert_eq!(read(&dir.join(name)), "A");
                assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "{dir:?}");
                fs::remove_file(dir.join(name)).unwrap();
            }
        }
        // If the answer to the link gets lost there, no second name stays.
        let dir = t.p("lost");
        fs::create_dir(&dir).unwrap();
        ident::tests::stand_in(dir.clone(), "fuse.sshfs");
        ODD_LINKS.lock().unwrap().push((dir.clone(), "lost"));
        let [from, to] = ["a", "b"].map(|name| dir.join(name));
        write(&from, "A");
        let e = rename_noreplace_fallback(&from, &to).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EIO), "{e}");
        assert_eq!(read(&from), "A");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        // If that name isn't seen, the error says it. After a refusal, it is somebody else's.
        for (error, kind) in [
            (libc::EIO, ErrorKind::Other),
            (libc::EEXIST, ErrorKind::AlreadyExists),
        ] {
            let hidden = temp_name(&dir, Path::new("a"));
            if error == libc::EEXIST {
                write(&hidden, "theirs");
            }
            ODD_LINKS.lock().unwrap().retain(|(p, _)| *p != dir);
            ANSWERS
                .lock()
                .unwrap()
                .push((hidden.clone(), error, NOTHING));
            let e = can_have(&from, &hidden).unwrap_err();
            assert_eq!(e.kind(), kind, "{e}");
            let says_name = e.to_string().contains(&display_name(&hidden));
            assert_eq!(says_name, error == libc::EIO, "{e}");
            assert_eq!(hidden.exists(), error == libc::EEXIST);
            assert_eq!(read(&from), "A");
        }
        // If the answer to the first step gets lost, the file gets its old name back. If nothing has the hidden name, as
        // far as this computer knows, the error says that name.
        let [from, to] = ["mac/m", "mac/n"].map(|name| t.p(name));
        write(&from, "M");
        ANSWERS
            .lock()
            .unwrap()
            .push((from.clone(), libc::EIO, RENAMED));
        let e = rename_noreplace_fallback(&from, &to).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EIO), "{e}");
        assert_eq!(read(&from), "M");
        const UNSEEN: Deed = |from, _| fs::rename(from, from.with_extension("unseen")).unwrap();
        ANSWERS
            .lock()
            .unwrap()
            .push((from.clone(), libc::EIO, UNSEEN));
        let e = io_msg(&rename_noreplace_fallback(&from, &to).unwrap_err());
        assert!(e.contains("may have the hidden name “.m.filespace-"), "{e}");
        // (a refusal says that nothing was renamed)
        write(&from, "M");
        ANSWERS
            .lock()
            .unwrap()
            .push((from.clone(), libc::EACCES, NOTHING));
        let e = rename_noreplace_fallback(&from, &to).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::PermissionDenied, "{e}");
        assert_eq!(read(&from), "M");
        // The path of an open folder can be that of another one later.
        let [linux, mac] = ["linux", "mac"].map(|server| File::open(t.p(server)).unwrap());
        let open = ident::open_path(&linux).join("a");
        assert_eq!(links_at(&open), Links::Usual);
        // SAFETY: both are open, and the first one's number stays its own.
        assert!(unsafe { libc::dup2(mac.as_raw_fd(), linux.as_raw_fd()) } >= 0);
        assert_eq!(links_at(&open), Links::Odd);
        // Where nothing can be tried, nothing is known, and it is tried again later.
        let dir = t.p("closed");
        write(&dir.join("a"), "A");
        for (mode, links) in [(0o555, Links::Unknown), (0o755, Links::Usual)] {
            fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
            if links == Links::Unknown && File::create(dir.join("probe")).is_ok() {
                continue; // running as root: permissions are not enforced
            }
            assert_eq!(links_at(&dir.join("a")), links);
        }
        // What another program saves in the place of a file for that stays.
        let dir = t.p("busy");
        fs::create_dir(&dir).unwrap();
        MEANWHILE.lock().unwrap().push((dir.clone(), "new".into()));
        assert_eq!(links_at(&dir.join("a")), Links::Odd);
        let in_dir = |dir: &Path| -> Vec<_> {
            let all = fs::read_dir(dir).unwrap();
            all.map(|e| e.unwrap().path()).collect()
        };
        let [own] = &in_dir(&dir)[..] else { panic!() };
        let left: Vec<_> = in_dir(own).iter().map(|p| read(p)).collect();
        assert!(
            !left.is_empty() && left.iter().all(|text| text == "new"),
            "{left:?}"
        );
    }

    #[test]
    fn what_is_saved_during_a_rename_stays() {
        let t = TempDir::new("saved");
        ident::tests::stand_in(t.p("nfs"), "nfs4");
        ident::tests::stand_in(t.p("sshfs"), "fuse.sshfs");
        write(&t.p("file"), "old");
        fs::create_dir(t.p("sshfs")).unwrap();
        let own_name = temp_name(&t.0, Path::new("a"));
        let tmp = temp_name(&t.p("nfs"), Path::new("a"));
        let tmp = tmp.file_name().unwrap().to_str().unwrap();
        // (what this run uses in another folder)
        let elsewhere = own_name.file_name().unwrap().to_str().unwrap();
        write(&t.p("nfs/a"), "old");
        let aside = temp_name(&t.p("nfs"), Path::new("a"));
        rename_noreplace(&t.p("nfs/a"), &aside).unwrap();
        let set_aside = aside.file_name().unwrap().to_str().unwrap();
        // (this one as well, but the server's answer got lost)
        write(&t.p("nfs/a"), "old");
        let lost = temp_name(&t.p("nfs"), Path::new("a"));
        let answer = (t.p("nfs/a"), libc::EIO, RENAMED);
        ANSWERS.lock().unwrap().push(answer);
        assert!(rename_noreplace(&t.p("nfs/a"), &lost).is_err() && lost.exists());
        let lost = lost.file_name().unwrap().to_str().unwrap();
        ident::tests::stand_in(t.p("unknown"), "?");
        let link = temp_name(&t.p("unknown"), Path::new("link"));
        let link = link.file_name().unwrap().to_str().unwrap();
        // (numbers that this run could have given, but hasn't)
        let pid = std::process::id();
        let not_given = [first_number() + (1 << 30), u64::MAX];
        let [later, last] = not_given.map(|n| format!(".a.filespace-{pid}-{n}"));
        for (from, old, new, seen) in [
            // what is there by then gets the new name
            (&*format!("nfs/{later}"), None, "new", ""),
            (&format!("nfs/{elsewhere}"), None, "new", ""),
            ("nfs/a", None, "new", ""),
            ("nfs/.a.filespace-1-2", None, "new", ""),
            (&format!("nfs/{set_aside}"), None, "new", ""),
            (&format!("nfs/{lost}"), None, "new", ""),
            ("sshfs/link", None, "new", ""),
            // (that could be NFS)
            ("unknown/a", None, "new", ""),
            // (or sshfs)
            (&format!("unknown/{link}"), None, "new", ""),
            // or it stays, as it isn't the same file any more
            ("sshfs/a", Some("newer"), "old", "old"),
            ("a", Some("new"), "old", "old"),
            (".a.filespace-1-2", Some("new"), "old", "old"),
            (&*later, Some("new"), "old", "old"),
            (&*last, Some("new"), "old", "old"),
            ("link", Some("new"), "old", "old"),
            // (a copy that this run has made: the new name shows it as a whole at once)
            (&format!("nfs/{tmp}"), Some("new"), "old", "old"),
        ] {
            let is_link = from.contains("link");
            let (from, to) = (t.p(from), t.p(from).with_file_name("b"));
            if is_link {
                symlink(t.p("file"), &from).unwrap();
            } else {
                write(&from, "old");
            }
            let saved = old.unwrap_or(new);
            MEANWHILE.lock().unwrap().push((from.clone(), saved.into()));
            rename_noreplace_fallback(&from, &to).unwrap();
            assert_eq!(fs::read_to_string(&from).ok().as_deref(), old, "{from:?}");
            assert_eq!(read(&to), new, "{from:?}");
            let mut all = MEANWHILE.lock().unwrap();
            let i = all.iter().position(|(p, _)| *p == from).unwrap();
            assert_eq!(all.swap_remove(i).1, seen);
            drop(all);
            fs::remove_file(&to).unwrap();
        }
        assert_eq!(fs::read_dir(t.p("nfs")).unwrap().count(), 1);
        assert_eq!(fs::read_dir(t.p("sshfs")).unwrap().count(), 1);
        let is_known = || items_set_aside().iter().any(|(p, _)| *p == aside);
        assert!(is_known());
        got_name(&aside, &t.p("nfs/b"));
        assert!(!is_known());
        // so is what a crash has left under such a name, once it is set aside
        write(&t.p("nfs/.a.filespace-1-2"), "old");
        rename_noreplace(&t.p("nfs/.a.filespace-1-2"), &aside).unwrap();
        assert!(is_known());
        // but a name of our own is no longer that once the copy has another one
        let is_ours = || made_up_names().contains(&own_name);
        write(&own_name, "copy");
        assert!(is_ours());
        rename_noreplace(&own_name, &t.p("copy")).unwrap();
        assert!(!is_ours());
        // the old name can be gone by then
        fs::rename(t.p("file"), &own_name).unwrap();
        let deleted = (own_name.clone(), String::new());
        MEANWHILE.lock().unwrap().push(deleted);
        rename_noreplace_fallback(&own_name, &t.p("b")).unwrap();
        assert!(!exists_nofollow(&own_name) && read(&t.p("b")) == "old");
    }

    #[test]
    fn what_another_computer_has_saved_is_not_removed() {
        for kind in ["nfs", "nfs4", "fuse.sshfs", "cifs"] {
            let t = TempDir::new("elsewhere");
            ident::tests::stand_in(t.0.clone(), kind);
            let (shared, ctx) = (Shared::default(), egui::Context::default());
            let mut r = test_runner(&shared, &ctx);
            // this computer doesn't know yet that the old version has another name now
            let save = |p: &Path, times| {
                let old = p.with_extension("old");
                fs::rename(p, &old).unwrap();
                if old.is_symlink() {
                    symlink("new", p).unwrap();
                } else {
                    write(p, "new");
                }
                let outdated = (p.to_path_buf(), old, times);
                ident::tests::OUTDATED.lock().unwrap().push(outdated);
            };
            // (sshfs doesn't always remember what it is told when a file is opened, and on SMB, the old
            // version is still open here)
            let is_smb = kind == "cifs";
            let is_known = !is_smb && kind != "fuse.sshfs";
            let times = if is_known { 1 } else { usize::MAX };
            let [first, moved, link, log, deleted, new] =
                ["first", "moved", "link", "log", "deleted", "new"].map(|name| t.p(name));
            // a move takes it along if it was saved before
            if !is_smb {
                write(&first, "old");
                save(&first, 1);
                assert!(r.copy_tree(&first, &t.p("newest"), true).complete, "{kind}");
                assert_eq!(read(&t.p("newest")), "new", "{kind}");
            }
            write(&moved, "old");
            write(&new, "old");
            symlink("gone", &link).unwrap();
            write(&log, "old");
            const NOT_CHECKED: &str = "The original could not be checked (This item has just";
            let all = [
                (&moved, times, "Changed after"),
                (&link, times, "Changed after"),
                (&log, usize::MAX, NOT_CHECKED),
            ];
            let all = match kind {
                "nfs4" => &all[..],
                "cifs" => &[(&moved, times, NOT_CHECKED)], // (a link can't be opened)
                _ => &all[..2],                            // (these know after the first time)
            };
            for (n, &(p, times, why)) in all.iter().enumerate() {
                let copy = r.copy_tree(p, &t.p(&format!("copy{n}")), true);
                ident::tests::keep_lists(&mut r.last_look);
                save(p, times);
                assert!(!r.finish_move(p, &copy.man, &t.p(&format!("copy{n}"))));
                assert_eq!(r.st.errors.len(), 1 + n, "{kind}");
                assert!(r.st.errors[n].1.starts_with(why), "{:?}", r.st.errors);
            }
            // or the copy has been replaced there
            if !is_smb {
                let (kept, copy) = (t.p("kept"), t.p("copy of it"));
                write(&kept, "older");
                let made = r.copy_tree(&kept, &copy, true);
                ident::tests::keep_lists(&mut r.last_look);
                save(&copy, 1);
                assert!(!r.finish_move(&kept, &made.man, &copy), "{kind}");
                let error = &r.st.errors.pop().unwrap().1;
                assert!(error.starts_with("Another program has changed"), "{kind}");
            }
            // what this computer takes for gone isn't deleted, either (sshfs has to ask then)
            if kind != "fuse.sshfs" {
                write(&t.p("back"), "new");
                let selected = Ident::lstat(&t.p("back")).ok();
                r.selected.insert(t.p("back"), selected);
                let outdated = (t.p("back"), t.p("gone"), usize::MAX);
                ident::tests::OUTDATED.lock().unwrap().push(outdated);
                r.delete_all(&[t.p("back")]);
                assert_eq!(r.st.errors.pop().unwrap().1, "No such file or folder");
                assert!(t.p("back").exists(), "{kind}");
            }
            for (times, why) in [(times, CHANGED_MSG), (usize::MAX, "maybe on another")] {
                if kind != "nfs4" && (why == CHANGED_MSG) == is_smb {
                    continue;
                }
                write(&deleted, "old");
                let selected = Ident::lstat(&deleted).ok();
                r.selected.insert(deleted.clone(), selected);
                r.last_look.at(&deleted).unwrap();
                ident::tests::keep_lists(&mut r.last_look);
                save(&deleted, times);
                r.delete_all(std::slice::from_ref(&deleted));
                assert!(r.st.errors.last().unwrap().1.contains(why), "{kind}");
                assert_eq!(read(&deleted), "new", "{kind}");
            }

            // (saved while Filespace finds out that there is no Trash)
            let taken = t.p("notrash");
            write(&taken, "old");
            let [seen, old] = [t.p("notrash.old"), taken.clone()];
            fs::hard_link(&old, &seen).unwrap();
            let old = Ident::lstat(&old).unwrap();
            r.last_look.at(&taken).unwrap();
            ident::tests::keep_lists(&mut r.last_look);
            MEANWHILE
                .lock()
                .unwrap()
                .push((taken.clone(), "new".into()));
            let outdated = (taken.clone(), seen, times);
            ident::tests::OUTDATED.lock().unwrap().push(outdated);
            assert!(r.swap_in(&new, &taken, &old, true).is_err());
            for p in [&moved, &taken] {
                assert_eq!(read(p), "new", "{kind}: {p:?}");
            }
            if !is_smb {
                assert_eq!(fs::read_link(&link).unwrap(), Path::new("new"), "{kind}");
            }
            let names = fs::read_dir(&t.0).unwrap().flatten();
            assert!(names.map(|e| e.path()).all(|p| !is_temp_name(&p)));
        }
    }

    #[test]
    fn what_has_not_changed_is_removed() {
        for kind in ["nfs4", "fuse.sshfs", "cifs"] {
            let t = TempDir::new("unchanged");
            ident::tests::stand_in(t.0.clone(), kind);
            for name in ["src/notrash", "dst/notrash", "src/a", "away/a"] {
                write(&t.p(name), name);
            }
            symlink("a", t.p("src/link")).unwrap();
            let mut s = svc();
            let id = s.submit(OpRequest::Move {
                sources: vec![t.p("src/notrash")],
                dest_dir: t.p("dst"),
            });
            let d = wait_with(&mut s, id, &[(ConflictChoice::Overwrite, true)]);
            assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
            assert_eq!(read(&t.p("dst/notrash")), "src/notrash", "{kind}");
            let paths = ["src/a", "src/link"].map(|name| t.p(name)).to_vec();
            let d = run(&mut s, OpRequest::Delete { paths });
            assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
            let (shared, ctx) = (Shared::default(), egui::Context::default());
            let mut r = test_runner(&shared, &ctx);
            let copy = r.copy_tree(&t.p("away"), &t.p("copy"), true);
            assert!(r.finish_move(&t.p("away"), &copy.man, &t.p("copy")));
            let items = walkdir::WalkDir::new(&t.0).sort_by_file_name();
            let items = items.into_iter().flatten().skip(1).map(|e| e.into_path());
            let left = ["copy", "copy/a", "dst", "dst/notrash", "src"].map(|name| t.p(name));
            assert_eq!(items.collect::<Vec<_>>(), left, "{kind}");
        }
    }

    /// Stand in for servers: the error that they answer the next rename of this with, or the next hard link with
    /// this name, and what they have done by then.
    pub static ANSWERS: Mutex<Vec<(PathBuf, i32, Deed)>> = Mutex::new(vec![]);
    type Deed = fn(&Path, &Path);
    pub const NOTHING: Deed = |_, _| {};
    pub const RENAMED: Deed = |from, to| fs::rename(from, to).unwrap();
    pub(super) fn answer(from: &Path, to: &Path) -> Option<i32> {
        let mut answers = ANSWERS.lock().unwrap();
        let i = answers.iter().position(|(p, ..)| p == from)?;
        let (_, error, done) = answers.swap_remove(i);
        drop(answers);
        done(from, to);
        Some(error)
    }
    pub(super) fn rename(from: &Path, to: &Path) -> io::Result<()> {
        match answer(from, to) {
            Some(error) => Err(io::Error::from_raw_os_error(error)),
            None => fs::rename(from, to),
        }
    }

    #[test]
    fn a_lost_answer_costs_no_file() {
        fn file(item: &Path) -> PathBuf {
            match item.is_dir() {
                true => item.join("file"),
                false => item.to_path_buf(),
            }
        }
        const TAKEN: Deed = |_, to| write(&file(to), "theirs");
        const GONE: Deed = |from, to| {
            for item in [from, to] {
                fs::rename(item, item.with_extension("gone")).unwrap();
            }
        };
        const GONE_AND_TAKEN: Deed = |from, to| {
            fs::rename(from, from.with_extension("gone")).unwrap();
            TAKEN(from, to);
        };
        const COPIED: Deed = |from, to| {
            fs::copy(file(from), file(to)).unwrap();
            set_times_nofollow(to, &fs::symlink_metadata(from).unwrap()).unwrap();
        };
        // on sshfs, it has another number with its new name
        const RENUMBERED: Deed = |from, to| {
            let [old, new] = ["old", "new"].map(|name| from.with_extension(name));
            fs::rename(from, &old).unwrap();
            if old.is_dir() {
                fs::create_dir(&new).unwrap();
            }
            COPIED(&old, &new);
            fs::rename(&new, to).unwrap();
        };
        for (error, done, is_ok, left) in [
            // it is done, only the answer got lost
            (libc::ENOENT, RENAMED, true, [None, Some("ours")]),
            (libc::EIO, RENAMED, true, [None, Some("ours")]),
            (libc::EIO, RENUMBERED, true, [None, Some("ours")]),
            // it is refused: the new name is free again, unless somebody else has taken it
            (libc::EACCES, NOTHING, false, [Some("ours"), None]),
            (libc::EXDEV, NOTHING, false, [Some("ours"), None]),
            (libc::ETXTBSY, NOTHING, false, [Some("ours"), None]),
            (libc::ESTALE, NOTHING, false, [Some("ours"), None]),
            (libc::ENOTDIR, NOTHING, false, [Some("ours"), None]),
            (libc::EISDIR, NOTHING, false, [Some("ours"), None]),
            (libc::EACCES, TAKEN, false, [Some("ours"), Some("theirs")]),
            // nobody knows, and nothing is removed
            (libc::EIO, NOTHING, false, [Some("ours"), Some("")]),
            (libc::ENOENT, GONE, false, [None, None]),
            // what is there isn't ours, or a copy that somebody else has made
            (libc::ENOENT, GONE_AND_TAKEN, false, [None, Some("theirs")]),
            (libc::EACCES, COPIED, false, [Some("ours"), Some("ours")]),
        ] {
            for is_dir in [false, true] {
                let t = TempDir::new("answer");
                let items = [t.p("a"), t.p("b")];
                for (item, text) in items.iter().zip(["ours", ""]) {
                    if is_dir {
                        fs::create_dir(item).unwrap();
                    }
                    if !is_dir || !text.is_empty() {
                        write(&file(item), text);
                    }
                }
                let [from, to] = &items;
                ANSWERS.lock().unwrap().push((from.clone(), error, done));
                let r = rename_to_reserved(from, to);
                let text = |item: &PathBuf| {
                    let there = exists_nofollow(item);
                    there.then(|| fs::read_to_string(file(item)).unwrap_or_default())
                };
                let now = items.each_ref().map(text);
                let left = left.map(|text| text.map(str::to_owned));
                assert_eq!((r.is_ok(), now), (is_ok, left), "{error} {is_dir}");
            }
        }
        // a file isn't the renamed link, even with its size and date
        let t = TempDir::new("otherkind");
        let [from, to] = ["a", "b"].map(|name| t.p(name));
        symlink("ours", &from).unwrap();
        write(&to, "");
        let replaced: Deed = |from, to| {
            let link = fs::symlink_metadata(from).unwrap();
            fs::remove_file(from).unwrap();
            write(to, "them");
            set_times_nofollow(to, &link).unwrap();
        };
        let answer = (from.clone(), libc::ENOENT, replaced);
        ANSWERS.lock().unwrap().push(answer);
        assert!(rename_to_reserved(&from, &to).is_err());
        assert_eq!(read(&to), "them");
        // an NFS server can still have the empty file as well, if a program there has opened it
        let t = TempDir::new("opened");
        ident::tests::stand_in(t.0.clone(), "nfs4");
        let [from, to, opened] = ["a", "b", "opened"].map(|name| t.p(name));
        write(&from, "ours");
        write(&to, "");
        fs::hard_link(&to, &opened).unwrap();
        let outdated = (to.clone(), opened, 1);
        ident::tests::OUTDATED.lock().unwrap().push(outdated);
        let answer = (from.clone(), libc::ENOENT, RENAMED);
        ANSWERS.lock().unwrap().push(answer);
        rename_to_reserved(&from, &to).unwrap();
        assert_eq!(read(&to), "ours");
        // no answer isn't the same as a name that is taken, or one that somebody else has removed
        for (name, seen, kind) in [
            ("c", "c/x", ErrorKind::NotADirectory),
            ("d", "gone", ErrorKind::AlreadyExists),
        ] {
            write(&from, "ours");
            write(&t.p(name), "");
            let outdated = (t.p(name), t.p(seen), 1);
            ident::tests::OUTDATED.lock().unwrap().push(outdated);
            let e = rename_to_reserved(&from, &t.p(name)).unwrap_err();
            assert_eq!(e.kind(), kind);
            assert_eq!(read(&from), "ours");
        }
    }

    /// On sshfs, a file gets a temporary name before it is removed for good.
    #[test]
    fn a_lost_answer_hides_no_file() {
        const GONE: Deed = |from, to| {
            let seen = from.with_extension("seen");
            RENAMED(from, &seen);
            let outdated = (to.to_path_buf(), seen, usize::MAX);
            ident::tests::OUTDATED.lock().unwrap().push(outdated);
        };
        const UNSEEN: Deed = |from, to| {
            RENAMED(from, to);
            let outdated = (to.to_path_buf(), to.join("x"), usize::MAX);
            ident::tests::OUTDATED.lock().unwrap().push(outdated);
        };
        const CHANGED: Deed = |from, to| {
            RENAMED(from, to);
            write(to, "changed");
        };
        const TAKEN: Deed = |from, to| {
            CHANGED(from, to);
            write(from, "theirs");
        };
        const IO: &str = "Input/output error";
        for (what, error, done, left, messages) in [
            (
                "refused",
                libc::EACCES,
                NOTHING,
                Some("old"),
                &["Permission denied"][..],
            ),
            (
                "no such",
                libc::ENOENT,
                NOTHING,
                Some("old"),
                &["No such file"],
            ),
            ("unknown", libc::EIO, NOTHING, Some("old"), &[IO]),
            // it is done, and only the answer got lost
            ("done", libc::EIO, RENAMED, Some("old"), &[IO]),
            ("known", libc::EIO, RENAMED, Some("old"), &[IO]),
            ("unseen", libc::EIO, UNSEEN, Some("old"), &[IO]),
            // the server says something else than what it does
            (
                "denied",
                libc::ENOENT,
                RENAMED,
                Some("old"),
                &["has just renamed it"],
            ),
            // it is removed by then, by somebody else or without an answer
            ("gone", libc::EIO, GONE, None, &[]),
            // it can't get its name back
            (
                "taken",
                libc::EIO,
                TAKEN,
                Some("theirs"),
                &["“notrash (copy)” now, because another", IO],
            ),
            (
                "kept",
                libc::EIO,
                CHANGED,
                None,
                &["may be called “.notrash.filespace-", IO],
            ),
            (
                "kept, no such",
                libc::EIO,
                CHANGED,
                None,
                &["may be called “.notrash.filespace-", IO],
            ),
        ] {
            for act in ["replace", "move", "delete"] {
                if act == "replace" && what == "gone" {
                    continue; // (that it couldn't be removed is what it says)
                }
                let case = format!("{what} {act}");
                let is_missed = what == "gone" && act == "delete";
                let messages = if is_missed {
                    &["No such file"][..]
                } else {
                    messages
                };
                let t = TempDir::new("hidden");
                let dir = t.p("sshfs");
                ident::tests::stand_in(dir.clone(), "fuse.sshfs");
                let [item, new] = ["notrash", "new"].map(|name| dir.join(name));
                write(&item, "old");
                write(&new, "new");
                let was = Ident::lstat(&item).unwrap();
                let (shared, ctx) = (Shared::default(), egui::Context::default());
                let mut r = test_runner(&shared, &ctx);
                let copy = r.copy_tree(&item, &t.p("copy"), true);
                ANSWERS.lock().unwrap().push((item.clone(), error, done));
                // (sshfs still knows the item by its old name)
                let kept = [
                    ("kept", libc::EIO),
                    ("kept, no such", libc::ENOENT),
                    ("known", libc::EEXIST),
                ];
                if let Some((_, error)) = kept.iter().find(|(case, _)| *case == what) {
                    let kept = (item.clone(), *error, 1);
                    KEPT_NAMES.lock().unwrap().push(kept);
                }
                let is_done = match act {
                    "replace" => match r.swap_in(&new, &item, &was, true) {
                        Ok(_) => true,
                        Err(e) => {
                            r.io_err(&item, &e);
                            false
                        }
                    },
                    "move" => r.finish_move(&item, &copy.man, &t.p("copy")),
                    _ => {
                        r.selected.insert(item.clone(), Some(was));
                        r.delete_all(std::slice::from_ref(&item));
                        r.progressed
                    }
                };
                assert_eq!(is_done, messages.is_empty(), "{case}");
                let text = |p: &Path| fs::read_to_string(p).ok();
                let left = left.or((is_done && act == "replace").then_some("new"));
                assert_eq!(text(&item).as_deref(), left, "{case}");
                let said: Vec<_> = r.st.errors.iter().map(|(_, why)| why).collect();
                assert_eq!(said.len(), messages.len(), "{case}: {said:?}");
                for part in messages {
                    let is_said = said.iter().any(|why| why.contains(part));
                    assert!(is_said, "{case}: {said:?}");
                }
                let items = fs::read_dir(&dir).unwrap().flatten().map(|e| e.path());
                let is_changed = |p: &PathBuf| text(p).as_deref() == Some("changed");
                let (hidden, items): (Vec<_>, Vec<_>) = items.partition(|p| is_temp_name(p));
                let named = items.iter().filter(|p| is_changed(p)).count();
                let is_hidden = hidden.iter().any(is_changed);
                let expected = (usize::from(what == "taken"), what.starts_with("kept"));
                assert_eq!((named, is_hidden), expected, "{case}");
                assert_eq!(hidden.len(), usize::from(is_hidden), "{case}");
            }
        }
        // what is gone, but still known here, needs no removal
        for kind in ["fuse.sshfs", "ext4"] {
            let t = TempDir::new("gone");
            ident::tests::stand_in(t.0.clone(), kind);
            let item = t.p("item");
            write(&item, "old");
            let (shared, ctx) = (Shared::default(), egui::Context::default());
            let mut r = test_runner(&shared, &ctx);
            let copy = r.copy_tree(&item, &t.p("copy"), true);
            fs::rename(&item, t.p("seen")).unwrap();
            let outdated = (item.clone(), t.p("seen"), usize::MAX);
            ident::tests::OUTDATED.lock().unwrap().push(outdated);
            assert!(r.finish_move(&item, &copy.man, &t.p("copy")), "{kind}");
            assert!(r.st.errors.is_empty(), "{kind}: {:?}", r.st.errors);
            r.delete_all(std::slice::from_ref(&item));
            // (sshfs says so when it is asked for it)
            let errors: Vec<_> = r.st.errors.iter().map(|(_, why)| why.as_str()).collect();
            let gone = ["No such file or folder"];
            let expected = if kind == "ext4" { &[][..] } else { &gone };
            assert_eq!(errors, expected, "{kind}");
            // but what can't be removed does
            let kept = t.p("locked/kept");
            write(&kept, "old");
            let mode = |mode| fs::Permissions::from_mode(mode);
            fs::set_permissions(t.p("locked"), mode(0o555)).unwrap();
            if fs::rename(&kept, t.p("locked/x")).is_err() {
                (r.st.errors, r.progressed) = (vec![], false);
                r.delete_all(std::slice::from_ref(&kept));
                assert_eq!(r.st.errors, [(kept.clone(), "Permission denied".into())]);
                assert!(!r.progressed && read(&kept) == "old", "{kind}");
            }
            fs::set_permissions(t.p("locked"), mode(0o755)).unwrap();
        }
    }

    /// Stand in for folders on SMB shares, where a file that gets a temporary name is hidden for good.
    static SHARES: Mutex<Vec<PathBuf>> = Mutex::new(vec![]);
    const DOS_ATTRIBUTES: &str = "user.cifs.dosattrib";
    /// The error of a rename there, or 0 if it is done.
    pub(super) fn no_rename(from: &Path, to: &Path) -> Option<i32> {
        for (_, folder) in REMOVED
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == to)
        {
            fs::remove_dir(folder).unwrap();
        }
        let mut kept = KEPT_NAMES.lock().unwrap();
        let kept = kept
            .iter_mut()
            .find(|(name, _, times)| name == to && *times > 0);
        if let Some((_, error, times)) = kept {
            *times -= 1;
            return Some(*error);
        }
        if let Some(error) = answer(from, to) {
            return Some(error);
        }
        let dir = from.parent()?;
        let is_in = |all: &Mutex<Vec<PathBuf>>| all.lock().unwrap().iter().any(|p| p == dir);
        if is_in(&OLD_NAMES_STAY) {
            return Some(fs::hard_link(from, to).map_or(libc::EPERM, |()| 0));
        }
        if is_in(&TAKEN_NAMES) {
            write(to, "theirs");
            return Some(libc::EEXIST);
        }
        if is_in(&SHARES) && is_temp_name(to) {
            fs::rename(from, to).unwrap();
            ident::set_xattr_for_test(to, DOS_ATTRIBUTES, &0x22_u32.to_ne_bytes()).unwrap();
            return Some(0);
        }
        is_in(&NO_RENAMES).then_some(libc::EPERM)
    }

    #[test]
    fn where_nothing_can_be_renamed_a_copy_is_made_in_place() {
        let t = TempDir::new("norename");
        write(&t.p("src/folder/sub/a"), "a");
        write(&t.p("src/b"), "b");
        fs::create_dir_all(t.p("dst")).unwrap();
        NO_RENAMES.lock().unwrap().extend([t.p("src"), t.p("dst")]);
        let sources = || vec![t.p("src/folder"), t.p("src/b")];
        let mut s = svc();
        for (request, names) in [
            (
                OpRequest::Copy {
                    sources: sources(),
                    dest_dir: t.p("dst"),
                },
                ["dst/folder", "dst/b"],
            ),
            (
                OpRequest::Duplicate { sources: sources() },
                ["src/folder (copy)", "src/b (copy)"],
            ),
        ] {
            let d = run(&mut s, request);
            assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
            assert_eq!(d.created, names.map(|name| t.p(name)));
            assert_eq!(read(&t.p(names[0]).join("sub/a")), "a");
            assert_eq!(read(&t.p(names[1])), "b");
        }
        // what tried that is gone
        assert_eq!(fs::read_dir(t.p("dst")).unwrap().count(), 2);
        assert_eq!(fs::read_dir(t.p("src")).unwrap().count(), 4);
        // Something that is moved there stays where it was, as before.
        let request = OpRequest::Move {
            sources: vec![t.p("src/b")],
            dest_dir: t.p("dst/folder"),
        };
        let d = run(&mut s, request);
        assert!(matches!(d.state, JobState::Failed(_)), "{:?}", d.state);
        assert_eq!(read(&t.p("src/b")), "b");
        // The same where the old name stays, and nothing else does.
        fs::create_dir(t.p("both")).unwrap();
        OLD_NAMES_STAY.lock().unwrap().push(t.p("both"));
        let request = OpRequest::Copy {
            sources: vec![t.p("src/b")],
            dest_dir: t.p("both"),
        };
        let d = run(&mut s, request);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert_eq!(fs::read_dir(t.p("both")).unwrap().count(), 1);
        assert_eq!(read(&t.p("both/b")), "b");
        // What another program has given the new name to stays.
        fs::create_dir(t.p("taken")).unwrap();
        TAKEN_NAMES.lock().unwrap().push(t.p("taken"));
        let request = OpRequest::Copy {
            sources: vec![t.p("src/b")],
            dest_dir: t.p("taken"),
        };
        let d = run(&mut s, request);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        let items = fs::read_dir(t.p("taken")).unwrap().flatten();
        let mut items: Vec<_> = items.map(|item| read(&item.path())).collect();
        items.sort();
        assert_eq!(items, ["b", "theirs"]);
    }

    #[test]
    fn what_a_crash_left_behind_is_shown() {
        let t = TempDir::new("leftover");
        LazyLock::force(&STARTED);
        // the number of a process that has ended
        let mut child = std::process::Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        let own = temp_name(&t.0, Path::new("a-1.txt"));
        let own = own.file_name().unwrap().to_str().unwrap().to_string();
        // An earlier run can have had the same number, which only an older item can be from. (The copy
        // of an old file can look old as well.)
        let pid = std::process::id();
        let earlier = format!(".a-1.txt.filespace-{pid}-7");
        let old = fs::metadata("/usr").unwrap();
        assert!(is_leftover(&earlier, &old) && !is_leftover(&own, &old));
        // programs with the old names that still run
        let [mut cockpit, mut gpui] = ["cockpit", "cockpit-gpui"].map(|name| {
            std::os::unix::fs::symlink("/bin/sh", t.p(name)).unwrap();
            std::process::Command::new(t.p(name))
                .args(["-c", "read line"])
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        });
        for (name, hidden) in [
            (format!(".a-1.txt.filespace-{}-7", child.id()), false),
            (format!(".a-1.txt.cockpit-{}-7", child.id()), false),
            (format!(".a-1.txt.cockpit-{pid}-7"), false),
            (format!(".a-1.txt.cockpit-{}-7", cockpit.id()), true),
            (format!(".a-1.txt.cockpit-{}-7", gpui.id()), true),
            (format!(".a.filespace-1.cockpit-{}-7", cockpit.id()), true),
            (format!(".a.filespace-1.cockpit-{pid}-7"), false),
            (format!(".a-1.txt.filespace-{}-7", cockpit.id()), false),
            // (another program has this number now)
            (format!(".a-1.txt.filespace-{}-7", parent_id()), false),
            (earlier, true),
            (own, true),
            (".a-1.txt.filespace-7".into(), true),
            (".a-1.txt.filespace-x-7".into(), true),
            (".a-1.txt".into(), true),
            ("a.filespace-x".into(), false),
        ] {
            write(&t.p(&name), "x");
            let entry = crate::model::Entry::from_path(&t.p(&name)).unwrap();
            assert_eq!(entry.hidden, hidden, "{name}");
        }
        for old in [&mut cockpit, &mut gpui] {
            drop(old.stdin.take());
            old.wait().unwrap();
        }
    }

    #[test]
    fn copies_to_a_phone_are_made_in_place() {
        let t = TempDir::new("phone");
        let phone = phone(&t.0, Phone::Usual);
        symlink(&phone, t.p("link")).unwrap();
        assert!(names_matter(&phone) && names_matter(&t.p("link")));
        assert!(!names_matter(&t.p("gvfs")));
        let cloud = t.p("gvfs/onedrive:host=example.org,user=a");
        fs::create_dir(&cloud).unwrap();
        assert!(names_matter(&cloud));
        let (shared, ctx) = (Shared::default(), egui::Context::default());
        let mut r = test_runner(&shared, &ctx);
        for folder in [false, true] {
            assert!(!r.can_rename(&phone, folder) && r.can_rename(&t.p("gvfs"), folder));
        }
    }

    /// What is in the folder `dir`: the names, with what is in the files.
    fn contents(dir: &Path) -> Vec<(String, String)> {
        let items = fs::read_dir(dir).unwrap().map(|e| e.unwrap());
        let mut items: Vec<_> = items
            .map(|item| {
                let is_dir = item.path().is_dir();
                let text = if is_dir {
                    "/".into()
                } else {
                    read(&item.path())
                };
                (item.file_name().into_string().unwrap(), text)
            })
            .collect();
        items.sort();
        items
    }
    fn texts<const N: usize>(items: [(&str, &str); N]) -> Vec<(String, String)> {
        items.map(|(a, b)| (a.into(), b.into())).to_vec()
    }

    #[test]
    fn what_a_phone_takes_for_the_same_is_only_replaced_on_request() {
        use ConflictChoice::*;
        let mut s = svc();
        for mv in [false, true] {
            for (n, (new, choice, there)) in [
                ("Photo.JPG", Skip, texts([("photo.jpg", "old")])),
                (
                    "Photo.JPG",
                    KeepBoth,
                    texts([("photo (2).jpg", "new"), ("photo.jpg", "old")]),
                ),
                ("Photo.JPG", Overwrite, texts([("photo.jpg", "new")])),
                // (there is no Trash for this one)
                ("NoTrash", Overwrite, texts([("notrash", "new")])),
                // Some phones make "_" of these.
                ("a:b?", Skip, texts([("A_B_", "old")])),
                ("a:b?", Skip, texts([("A:B?", "old")])),
            ]
            .into_iter()
            .enumerate()
            {
                let t = TempDir::new("same-name");
                let phone = phone(&t.0, Phone::Usual);
                let old = &there[there.len() - 1].0;
                write(&phone.join(old), "old");
                write(&t.p("pc").join(new), "new");
                let (sources, dest_dir) = (vec![t.p("pc").join(new)], phone.clone());
                let id = s.submit(match mv {
                    true => OpRequest::Move { sources, dest_dir },
                    false => OpRequest::Copy { sources, dest_dir },
                });
                let d = wait_with(&mut s, id, &[(choice, false)]);
                assert!(d.status.errors.is_empty(), "{n}: {:?}", d.status.errors);
                assert_eq!(contents(&phone), there, "{n}");
                let is_moved = mv && choice != Skip;
                assert_eq!(t.p("pc").join(new).exists(), !is_moved, "{n}");
                // gvfs would copy the file once more, over the old one.
                let renamed = devices::tests::renamed(&phone);
                let times = if new == "NoTrash" {
                    2
                } else {
                    usize::from(choice == Overwrite)
                };
                assert_eq!(renamed.len(), times, "{n}: {renamed:?}");
            }
        }
    }

    #[test]
    fn names_that_a_phone_takes_for_the_same_can_not_be_in_one_folder() {
        let mut s = svc();
        for mv in [false, true] {
            let t = TempDir::new("both-names");
            let phone = phone(&t.0, Phone::Usual);
            for (file, text) in [("A.txt", "1"), ("a.txt", "2"), ("b.txt", "3")] {
                write(&t.p("pc/both").join(file), text);
            }
            write(&t.p("pc/one/c"), "4");
            write(&t.p("pc/two/C"), "5");
            let sources = ["pc/both", "pc/one/c", "pc/two/C"];
            let sources = sources.map(|p| t.p(p)).to_vec();
            let dest_dir = phone.clone();
            let request = match mv {
                true => OpRequest::Move { sources, dest_dir },
                false => OpRequest::Copy { sources, dest_dir },
            };
            let d = run(&mut s, request);
            let why = "“A.txt” is there already, and for this device, both names are the same";
            assert_eq!(d.status.errors, [(t.p("pc/both/a.txt"), why.to_owned())]);
            // What was chosen together never replaces each other.
            let mut there = texts([("c", "4"), ("c (2)", "5")]);
            if !mv {
                there.insert(0, ("both".into(), "/".into()));
                let both = texts([("A.txt", "1"), ("b.txt", "3")]);
                assert_eq!(contents(&phone.join("both")), both);
            }
            assert_eq!(contents(&phone), there);
            assert_eq!(contents(&t.p("pc/both")).len(), 3);
        }
    }

    #[test]
    fn a_folder_goes_into_the_one_that_a_phone_takes_for_the_same() {
        let t = TempDir::new("same-folder");
        let phone = phone(&t.0, Phone::Usual);
        for (file, text) in [("pc/Music/A.mp3", "new"), ("pc/Music/b.mp3", "b")] {
            write(&t.p(file), text);
        }
        write(&phone.join("music/a.mp3"), "old");
        let mut s = svc();
        let id = s.submit(OpRequest::Move {
            sources: vec![t.p("pc/Music")],
            dest_dir: phone.clone(),
        });
        let answers = [ConflictChoice::Merge, ConflictChoice::Skip].map(|choice| (choice, false));
        let d = wait_with(&mut s, id, &answers);
        assert!(d.status.errors.is_empty(), "{:?}", d.status.errors);
        assert_eq!(contents(&phone), texts([("music", "/")]));
        let there = contents(&phone.join("music"));
        assert_eq!(there, texts([("a.mp3", "old"), ("b.mp3", "b")]));
        assert_eq!(contents(&t.p("pc/Music")), texts([("A.mp3", "new")]));
    }

    #[test]
    fn a_phone_renames_things_by_itself() {
        let mut s = svc();
        let (e, e_with_accent) = ("\u{e9}", "e\u{301}");
        for (kind, old, new, error) in [
            (Phone::Usual, "photo.jpg", "Photo.jpg", None),
            (Phone::Usual, "folder", "FOLDER", None),
            (Phone::Usual, "photo.jpg", "x", None),
            (Phone::Usual, "folder", "x", None),
            (
                Phone::Usual,
                "photo.jpg",
                "OTHER.JPG",
                Some("“OTHER.JPG” already exists"),
            ),
            (
                Phone::Usual,
                "folder",
                "Other.jpg",
                Some("“Other.jpg” already exists"),
            ),
            (
                Phone::Usual,
                "photo.jpg",
                e_with_accent,
                Some("“e\u{301}” already exists"),
            ),
            (
                Phone::Usual,
                "photo.jpg",
                "a?b",
                Some("“a?b” already exists"),
            ),
            (
                Phone::Usual,
                "folder",
                "-x",
                Some("A name there can't start with “-”"),
            ),
            (
                Phone::NoGio,
                "folder",
                "x",
                Some("To rename this on a phone, Filespace needs the program “gio”"),
            ),
            (
                Phone::Changes,
                "folder",
                "what?",
                Some("This device makes “what_” of that name"),
            ),
            (
                Phone::Changes,
                "photo.jpg",
                "what. ",
                Some("This device makes “what” of that name"),
            ),
            (
                Phone::Fixed,
                "folder",
                "x",
                Some("libmtp error:  could not set object string."),
            ),
        ] {
            let t = TempDir::new("phone-renames");
            let phone = phone(&t.0, kind);
            for name in ["photo.jpg", "other.jpg", e, "a_b"] {
                write(&phone.join(name), name);
            }
            fs::create_dir(phone.join("folder")).unwrap();
            let before = contents(&phone);
            let items = vec![(phone.join(old), new.to_owned())];
            let d = run(&mut s, OpRequest::Rename { items });
            let errors: Vec<_> = error
                .iter()
                .map(|e| (phone.join(old), e.to_string()))
                .collect();
            assert_eq!(d.status.errors, errors, "{old}, {new}");
            let mut after = before.clone();
            if error.is_none() {
                after.iter_mut().find(|(name, _)| name == old).unwrap().0 = new.into();
                after.sort();
                let mut renamed = devices::tests::renamed(&phone);
                if new != "x" {
                    // (the phone could take that for the name that it has)
                    let hidden = renamed[0].1.clone();
                    assert!(hidden.contains(".filespace-"), "{hidden}");
                    renamed = vec![(renamed.remove(0).0, renamed.remove(0).1)];
                }
                assert_eq!(renamed, texts([(old, new)]));
            }
            assert_eq!(contents(&phone), after, "{old}, {new}");
        }
        // Where the phone doesn't do it, gvfs can still copy a file that gets another name.
        for (kind, new) in [
            (Phone::NoGio, "x"),
            (Phone::Fixed, "x"),
            (Phone::Fixed, "Photo.jpg"),
            (Phone::Usual, "-x"),
        ] {
            let t = TempDir::new("phone-copies");
            let phone = phone(&t.0, kind);
            write(&phone.join("photo.jpg"), "photo");
            let items = vec![(phone.join("photo.jpg"), new.to_owned())];
            let d = run(&mut s, OpRequest::Rename { items });
            assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
            assert_eq!(contents(&phone), texts([(new, "photo")]));
            // (what it has now is known)
            let path = phone.join(new.to_uppercase());
            let d = run(&mut s, OpRequest::CreateFile { path });
            assert!(matches!(d.state, JobState::Failed(_)), "{:?}", d.state);
        }
    }

    /// It can do so by itself, or gvfs copies things.
    #[test]
    fn nothing_is_lost_if_something_is_moved_within_a_phone() {
        use ConflictChoice::*;
        let mut s = svc();
        for kind in [Phone::Usual, Phone::Moves, Phone::MovesOld] {
            for (choice, is_dir) in [(KeepBoth, false), (KeepBoth, true), (Overwrite, false)] {
                let t = TempDir::new("within-phone");
                let phone = phone(&t.0, kind);
                let inside = if is_dir { "/in" } else { "" };
                let second = if is_dir {
                    "photo.jpg (2)"
                } else {
                    "photo (2).jpg"
                };
                let [other, second] = [
                    format!("A/{}", second.replacen('p', "P", 1)),
                    format!("B/{second}"),
                ];
                for (name, text) in [
                    ("A/Photo.jpg", "new"),
                    (&other, "other"),
                    ("A/dir/y", "y"),
                    ("B/photo.jpg", "old"),
                ] {
                    write(&phone.join(format!("{name}{inside}")), text);
                }
                let all = || {
                    let items = walkdir::WalkDir::new(&phone).into_iter().flatten();
                    let files = items.filter(|item| !item.file_type().is_dir());
                    let files = files.map(|item| {
                        let name = item.path().strip_prefix(&phone).unwrap().to_str().unwrap();
                        (name.replace("/in", ""), read(item.path()))
                    });
                    let mut files: Vec<_> = files.collect();
                    files.sort();
                    files
                };
                let before = all();
                let id = s.submit(OpRequest::Move {
                    sources: ["A/Photo.jpg", "A/dir"].map(|p| phone.join(p)).to_vec(),
                    dest_dir: phone.join("B"),
                });
                let d = wait_with(&mut s, id, &[(choice, false)]);
                assert!(d.status.errors.is_empty(), "{:?}", d.status.errors);
                let there = match choice {
                    Overwrite => vec![("B/dir/y", "y"), ("B/photo.jpg", "new")],
                    _ => vec![("B/dir/y", "y"), (&second, "new"), ("B/photo.jpg", "old")],
                };
                let there = [vec![(&*other, "other")], there].concat();
                let there = there.iter().map(|(p, text)| ((*p).into(), (*text).into()));
                let mut there: Vec<_> = there.collect();
                there.sort();
                assert_eq!(all(), there, "{kind:?}, {is_dir}");
                if choice == KeepBoth {
                    // (gvfs has forgotten the old paths by now)
                    let id = s.undo(d.undo.unwrap());
                    let d = wait_with(&mut s, id, &[]);
                    assert!(d.status.errors.is_empty(), "{:?}", d.status.errors);
                    assert_eq!(all(), before, "{kind:?}, {is_dir}");
                }
            }
        }
    }

    /// gvfs goes on to find something by its old path after another program has moved it.
    #[test]
    fn what_was_moved_away_is_not_replaced() {
        for when in ["before", "while it asks", "while it copies"] {
            let t = TempDir::new("moved-away");
            let phone = phone(&t.0, Phone::Moves);
            write(&phone.join("A/x"), "theirs");
            fs::create_dir(phone.join("B")).unwrap();
            write(&t.p("x"), "new");
            let is_moved = || {
                devices::tests::moved_by_others(&phone.join("A/x"), &phone.join("B/x"));
                assert!(exists_nofollow(&phone.join("A/x")));
            };
            match when {
                "before" => is_moved(),
                "while it copies" => MEANWHILE
                    .lock()
                    .unwrap()
                    .push((phone.join("A"), MOVES_X.into())),
                _ => {}
            }
            let mut s = svc();
            let id = s.submit(OpRequest::Copy {
                sources: vec![t.p("x")],
                dest_dir: phone.join("A"),
            });
            if when == "while it asks" {
                let deadline = Instant::now() + Duration::from_secs(60);
                let is_asked =
                    |s: &OpService| matches!(s.jobs()[0].state, JobState::AwaitingDecision(_));
                while !is_asked(&s) {
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(5));
                }
                is_moved();
            }
            let d = wait_with(&mut s, id, &[(ConflictChoice::Overwrite, false)]);
            assert!(d.status.errors.is_empty(), "{when}: {:?}", d.status.errors);
            assert_eq!(contents(&phone.join("A")), texts([("x", "new")]), "{when}");
            assert_eq!(
                contents(&phone.join("B")),
                texts([("x", "theirs")]),
                "{when}"
            );
            assert_eq!(devices::tests::renamed(&phone).len(), 1);
        }
    }

    #[test]
    fn what_was_moved_away_is_not_in_the_way_of_undo() {
        let t = TempDir::new("not-in-the-way");
        let phone = phone(&t.0, Phone::Moves);
        let [old, theirs] = ["A/x", "B/x"].map(|name| phone.join(name));
        write(&old, "mine");
        fs::create_dir(phone.join("B")).unwrap();
        fs::create_dir(t.p("here")).unwrap();
        let mut s = svc();
        let request = OpRequest::Move {
            sources: vec![old.clone()],
            dest_dir: t.p("here"),
        };
        let d = run(&mut s, request);
        assert_eq!(read(&t.p("here/x")), "mine");
        write(&old, "theirs");
        devices::tests::moved_by_others(&old, &theirs);
        assert!(exists_nofollow(&old));

        let id = s.undo(d.undo.unwrap());
        let d = wait_with(&mut s, id, &[]);
        assert!(d.status.errors.is_empty(), "{:?}", d.status.errors);
        assert_eq!(contents(&phone.join("A")), texts([("x", "mine")]));
        assert_eq!(contents(&phone.join("B")), texts([("x", "theirs")]));
        assert_eq!(contents(&t.p("here")), texts([]));
    }

    /// Another program saves something under the hidden name of what was replaced in these folders.
    static SAVED_THERE: Mutex<Vec<PathBuf>> = Mutex::new(vec![]);
    pub(super) fn before_removal(p: &Path) {
        let dirs = SAVED_THERE.lock().unwrap();
        if dirs.iter().any(|dir| p.starts_with(dir)) {
            fs::remove_file(p).unwrap();
            write(p, "theirs");
        }
    }

    /// Something else with this text takes the place of what was replaced in the folder, just after that has got a
    /// hidden name. It has the same date if this is true. (Without a text, the old item only gets another date.)
    static REPLACED_THERE: Mutex<Vec<(PathBuf, Option<&str>, bool)>> = Mutex::new(vec![]);
    pub(super) fn hidden(p: &Path) {
        let there = REPLACED_THERE.lock().unwrap();
        let Some((_, text, is_as_old)) = there.iter().find(|(dir, ..)| p.starts_with(dir)) else {
            return;
        };
        let date = fs::metadata(p).unwrap().modified().unwrap();
        if let Some(text) = text {
            if p.is_dir() {
                fs::remove_dir_all(p).unwrap();
                write(&p.join("y"), text);
            } else {
                fs::remove_file(p).unwrap();
                write(p, text);
            }
        }
        let date = if *is_as_old { date } else { SystemTime::now() };
        File::open(p).unwrap().set_modified(date).unwrap();
    }

    /// Another window can do that, because this takes several steps on a phone.
    #[test]
    fn what_others_have_replaced_meanwhile_is_not_removed() {
        for (file, other, is_replaced) in [
            ("notrash", None, true),
            ("notrash", Some((Some("theirs"), true)), false),
            ("notrash", Some((Some("old"), false)), false),
            // (The stand-in doesn't change the number of what it renames, or the date of what it copies.)
            ("notrash", Some((Some("old"), true)), true),
            ("notrash", Some((None, false)), true),
            ("notrash/y", None, true),
            ("notrash/y", Some((Some("old"), false)), false),
            ("notrash/y", Some((Some("old"), true)), true),
        ] {
            let t = TempDir::new("replaced-meanwhile");
            let phone = phone(&t.0, Phone::Usual);
            write(&phone.join(file), "old");
            write(&t.p("notrash"), "new");
            let item = File::open(phone.join("notrash")).unwrap();
            let an_hour_ago = SystemTime::now() - Duration::from_secs(3600);
            item.set_modified(an_hour_ago).unwrap();
            if let Some((text, is_as_old)) = other {
                let there = (phone.clone(), text, is_as_old);
                REPLACED_THERE.lock().unwrap().push(there);
            }
            let mut s = svc();
            let id = s.submit(OpRequest::Copy {
                sources: vec![t.p("notrash")],
                dest_dir: phone.clone(),
            });
            let d = wait_with(&mut s, id, &[(ConflictChoice::Overwrite, false)]);
            let errors: Vec<_> = d.status.errors.iter().map(|(_, e)| e.clone()).collect();
            if is_replaced {
                assert!(errors.is_empty(), "{file}, {other:?}: {errors:?}");
                assert_eq!(read(&phone.join("notrash")), "new");
            } else {
                let why = "The item to be replaced changed in the meantime; nothing was replaced";
                assert_eq!(errors, [why], "{file}, {other:?}");
                assert_eq!(read(&phone.join(file)), other.unwrap().0.unwrap());
            }
            let left = fs::read_dir(&phone).unwrap().count();
            assert_eq!(left, 1, "{file}, {other:?}");
        }
    }

    /// A copy that isn't whole is removed a moment later, and so is what was replaced on a phone.
    #[test]
    fn what_others_have_saved_meanwhile_is_not_removed() {
        let t = TempDir::new("saved-meanwhile");
        let phone = phone(&t.0, Phone::Usual);
        let part = phone.join("part");
        write(&part, "ours");
        let pinned = pin(&part).unwrap();
        STILL_OPEN.lock().unwrap().push((phone.clone(), 1));
        MEANWHILE
            .lock()
            .unwrap()
            .push((part.clone(), "theirs".into()));
        let e = remove_new(&part, &pinned).unwrap_err();
        assert_eq!(
            (e.to_string(), read(&part)),
            (ident::TAKEN.into(), "theirs".into())
        );
        let pinned = pin(&part).unwrap();
        assert!(remove_new(&part, &pinned).is_ok() && !part.exists());

        for (name, text) in [("other/notrash", "old"), ("other/dir/y", "old")] {
            write(&phone.join(name), text);
        }
        write(&t.p("notrash"), "new");
        let other = phone.join("other");
        SAVED_THERE.lock().unwrap().push(other.clone());
        let mut s = svc();
        let id = s.submit(OpRequest::Copy {
            sources: vec![t.p("notrash")],
            dest_dir: other.clone(),
        });
        let d = wait_with(&mut s, id, &[(ConflictChoice::Overwrite, false)]);
        let why = format!("Could not remove the replaced item: {}", ident::TAKEN);
        let errors: Vec<_> = d.status.errors.iter().map(|(_, e)| e.clone()).collect();
        assert_eq!(errors, [why]);
        let mut there = contents(&other);
        there.retain(|(name, _)| !name.starts_with('.') || !name.contains(".filespace-"));
        assert_eq!(there, texts([("dir", "/"), ("notrash", "new")]));
        let texts: Vec<_> = contents(&other).into_iter().map(|(_, text)| text).collect();
        assert!(texts.contains(&"theirs".to_owned()), "{texts:?}");
    }

    #[test]
    fn another_folder_with_the_same_name_has_other_files() {
        let t = TempDir::new("phone-folders");
        let phone = phone(&t.0, Phone::Usual);
        write(&phone.join("Music/song"), "song");
        write(&phone.join("Other/photo.jpg"), "old");
        for name in ["x", "Photo.jpg"] {
            write(&t.p(name), "new");
        }
        let mut s = svc();
        let copy = |name| OpRequest::Copy {
            sources: vec![t.p(name)],
            dest_dir: phone.join("Music"),
        };
        let rename = |old, new: &str| OpRequest::Rename {
            items: vec![(phone.join(old), new.to_owned())],
        };
        for request in [copy("x"), rename("Music", "Old"), rename("Other", "Music")] {
            let d = run(&mut s, request);
            assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        }
        let id = s.submit(copy("Photo.jpg"));
        wait_with(&mut s, id, &[(ConflictChoice::Skip, false)]);
        let there = contents(&phone.join("Music"));
        assert_eq!(there, texts([("photo.jpg", "old")]));
    }

    /// (Each time, a folder from another drive would be copied again.)
    #[test]
    fn what_can_not_be_looked_at_is_not_tried_for_ever() {
        let t = TempDir::new("phone-unread");
        let phone = phone(&t.0, Phone::Usual);
        for (name, text) in [("A/x", "new"), ("B/x", "old")] {
            write(&phone.join(name), text);
        }
        let mode = |mode| fs::set_permissions(phone.join("B"), fs::Permissions::from_mode(mode));
        // (the list has it, but nothing more is known)
        mode(0o400).unwrap();
        let mut s = svc();
        let d = run(
            &mut s,
            OpRequest::Move {
                sources: vec![phone.join("A/x")],
                dest_dir: phone.join("B"),
            },
        );
        mode(0o700).unwrap();
        let errors: Vec<_> = d.status.errors.iter().map(|(_, e)| e.clone()).collect();
        let why = "“x” cannot be used as the name: something has it that can't be read";
        assert_eq!(errors, [why]);
        assert_eq!(
            read(&phone.join("A/x")) + &read(&phone.join("B/x")),
            "newold"
        );
    }

    /// That takes long if there are thousands of files.
    #[test]
    fn a_folder_on_a_phone_is_not_listed_for_each_file() {
        let mut s = svc();
        for mv in [false, true] {
            let t = TempDir::new("phone-lists");
            let phone = phone(&t.0, Phone::Full);
            let sources: Vec<_> = (0..40).map(|n| t.p("pc").join(n.to_string())).collect();
            sources.iter().for_each(|p| write(p, "text"));
            let dest_dir = phone.clone();
            let d = run(
                &mut s,
                match mv {
                    true => OpRequest::Move { sources, dest_dir },
                    false => OpRequest::Copy { sources, dest_dir },
                },
            );
            assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
            assert_eq!(contents(&phone).len(), 40);
            // (again if this computer was very slow, or if another test has changed something just then)
            let listed = devices::tests::listed(&phone);
            assert!((1..=20).contains(&listed), "{listed}");
        }
    }

    #[test]
    fn nothing_new_replaces_what_a_phone_takes_for_the_same() {
        let t = TempDir::new("phone-new");
        let phone = phone(&t.0, Phone::Usual);
        write(&phone.join("letter.txt"), "old");
        write(&t.p("Letter.txt"), "new");
        let mut s = svc();
        let path = phone.join("LETTER.txt");
        for new in [
            OpRequest::CreateFile { path: path.clone() },
            OpRequest::CreateDir { path },
        ] {
            let d = run(&mut s, new);
            let why = "Could not create “LETTER.txt”: “letter.txt” is there already, and for this device, both names are the same";
            assert_eq!(d.state, JobState::Failed(why.into()));
        }
        let d = run(
            &mut s,
            OpRequest::FromTemplate {
                template: t.p("Letter.txt"),
                dest_dir: phone.clone(),
            },
        );
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        let there = texts([("Letter (2).txt", "new"), ("letter.txt", "old")]);
        assert_eq!(contents(&phone), there);
    }

    #[test]
    fn a_new_item_has_its_name_on_a_phone_or_is_not_there() {
        let mut s = svc();
        for (kind, name) in [
            (Phone::Usual, "what?"),
            (Phone::Changes, "what?"),
            (Phone::Changes, " what;"),
            (Phone::Changes, "what. "),
            (Phone::Changes, "  what"),
            (Phone::Changes, "what"),
        ] {
            let t = TempDir::new("phone-odd");
            let phone = phone(&t.0, kind);
            write(&t.p("pc").join(name), "text");
            fs::create_dir(t.p("folder")).unwrap();
            write(&t.p("folder").join(name).join("file"), "inside");
            for (source, there) in [(t.p("pc"), "text"), (t.p("folder"), "/")] {
                let d = run(
                    &mut s,
                    OpRequest::Copy {
                        sources: vec![source.join(name)],
                        dest_dir: phone.clone(),
                    },
                );
                let other = match name.contains(['?', ';']) {
                    true => "what_",
                    false => "what",
                };
                if kind == Phone::Usual || name == "what" {
                    assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
                    assert_eq!(contents(&phone), texts([(name, there)]));
                    remove_tree(&phone.join(name), None, true).unwrap();
                    continue;
                }
                let why = format!("This device makes “{other}” of that name. Rename it first");
                assert_eq!(d.status.errors, [(source.join(name), why)]);
                assert!(contents(&phone).is_empty(), "{:?}", contents(&phone));
            }
        }
    }

    #[test]
    fn a_second_name_is_free_on_a_phone_too() {
        let t = TempDir::new("phone-second");
        let phone = phone(&t.0, Phone::Usual);
        for name in ["A.TXT", "a (2).TXT", "A (Copy).txt", "a (COPY 2).txt"] {
            write(&phone.join(name), name);
        }
        for name in ["Dir", "DIR (2)", "Dir (copy)", "DIR (copy 2)"] {
            fs::create_dir(phone.join(name)).unwrap();
        }
        for (found, name) in [
            (templates::unique_name(&phone, "a.txt"), "a (3).txt"),
            (unique_dir_name(&phone, "dir"), "dir (3)"),
            (copy_name(&phone, "a.txt", false), "a (copy 3).txt"),
            (copy_name(&phone, "dir", true), "dir (copy 3)"),
        ] {
            assert_eq!(found, phone.join(name));
        }
    }

    #[test]
    fn what_is_moved_to_a_phone_leaves_its_permissions_behind() {
        let mut s = svc();
        for (kind, names, error) in [
            (Phone::Usual, ["file", "folder"], None),
            // A file has its name from the start.
            (
                Phone::Fixed,
                ["file", "folder"],
                Some(
                    "The copy could not be named “folder”: libmtp error:  could not set object string.",
                ),
            ),
        ] {
            let t = TempDir::new("phone-move");
            let phone = phone(&t.0, kind);
            write(&t.p("pc/file"), "file");
            write(&t.p("pc/folder/inside"), "inside");
            let mode = fs::Permissions::from_mode(0o444);
            fs::set_permissions(t.p("pc/file"), mode).unwrap();
            let d = run(
                &mut s,
                OpRequest::Move {
                    sources: names.map(|name| t.p("pc").join(name)).to_vec(),
                    dest_dir: phone.clone(),
                },
            );
            let errors: Vec<_> = error
                .iter()
                .map(|e| (t.p("pc/folder"), e.to_string()))
                .collect();
            assert_eq!(d.status.errors, errors);
            let mode = fs::metadata(phone.join("file"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
            let (there, left) = match kind {
                Phone::Usual => (texts([("file", "file"), ("folder", "/")]), vec![]),
                _ => (texts([("file", "file")]), texts([("folder", "/")])),
            };
            assert_eq!((contents(&phone), contents(&t.p("pc"))), (there, left));
        }
    }

    #[test]
    fn copies_are_made_in_place_where_no_other_name_fits() {
        let t = TempDir::new("deep");
        write(&t.p("src/f"), "f");
        write(&t.p("src/d/g"), "g");
        let long = "f".repeat(60);
        write(&t.p(&format!("src/{long}")), "long");
        let inside = format!("e/{long}");
        write(&t.p(&format!("src/{inside}")), "inside");
        let (shared, ctx) = (Arc::default(), egui::Context::default());
        let r = test_runner(&shared, &ctx);
        let longest = ["f", "e", "e/", "d"].map(|name| r.longest_in(&t.p("src").join(name)));
        assert_eq!(longest, [0, 61, 61, 2]);
        // The longest path has 4,095 bytes. In the first folder "d/g" fits, but nothing longer. In the
        // others the long name fits, but not with anything added, be it to the folder around it.
        let folder = |length: usize| {
            let mut dst = t.p(&length.to_string());
            fs::create_dir(&dst).unwrap();
            while dst.as_os_str().len() < length {
                let left = length - dst.as_os_str().len();
                dst.push("x".repeat(if left > 250 { 200 } else { left }));
                fs::create_dir(&dst).unwrap();
            }
            dst
        };
        for (length, names, other) in [
            (4_090, ["f", "d"], "d/g"),
            (4_030, ["f", &long], &long),
            (4_031, ["e", "f"], &inside),
            // (some programs give the path of a folder with a slash, which changes nothing)
            (4_029, ["e/", "f"], &inside),
        ] {
            let dst = folder(length);
            // only what is in a folder makes its path too long, and nothing else in the same job
            let shared = Shared::default();
            let ctx = egui::Context::default();
            let mut r = test_runner(&shared, &ctx);
            r.longest = 4_000;
            let staged = |r: &mut Runner, name: &str| {
                let item = t.p("src").join(name);
                let to = dst.join(name.trim_end_matches('/'));
                r.staging(&item, &to, false).unwrap() != to
            };
            let tmp = temp_name(&dst, Path::new("f")).as_os_str().len();
            for (name, inside) in [("f", 0), ("e", 61), ("e/", 61), ("d/", 2)] {
                let fits = tmp + inside < libc::PATH_MAX as usize;
                assert_eq!(staged(&mut r, name), fits, "{length} {name}");
            }
            let request = OpRequest::Copy {
                sources: names.map(|name| t.p("src").join(name)).to_vec(),
                dest_dir: dst.clone(),
            };
            let d = run(&mut svc(), request);
            assert!(d.status.errors.is_empty(), "{:?}", d.status.errors);
            assert_eq!(read(&dst.join("f")), "f");
            assert_eq!(fs::read_dir(&dst).unwrap().count(), 2);
            assert_eq!(read(&dst.join(other)), read(&t.p("src").join(other)));
        }
    }

    #[test]
    fn windows_sees_what_had_a_hidden_name_for_a_moment() {
        let t = TempDir::new("dosattrib");
        let name = DOS_ATTRIBUTES;
        // Items on a share have this attribute, with a 2 in it if the name has a dot in front. On
        // other drives it is an ordinary one, which is copied.
        let put = |item: &str, flags: u32, mode: u32| {
            let p = t.p(item);
            if !p.is_dir() {
                write(&p, item);
            }
            let is_set = ident::set_xattr_for_test(&p, name, &flags.to_ne_bytes()).is_ok();
            fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
            is_set
        };
        let check = |item: &str, flags: u32, mode: u32| {
            let now = ident::get_xattr_for_test(&t.p(item), name).unwrap();
            assert_eq!(now, flags.to_ne_bytes(), "{item}");
            let now = fs::metadata(t.p(item)).unwrap().mode();
            assert_eq!(now & 0o777, mode, "{item}");
        };
        // before, after, permissions
        let items = [
            ("folder/x", 0x22, 0x22, 0o444), // (always has its name)
            ("folder", 0x13, 0x11, 0o555),
            ("file", 0x23, 0x21, 0o444),
            (".dotted", 0x22, 0x22, 0o444),
            ("writable", 0x22, 0x20, 0o644),
            ("bare", 0x2, 0x80, 0o644),
        ];
        for (item, flags, _, mode) in items {
            if !put(&format!("src/{item}"), flags, mode) {
                eprintln!("skipped: no user attributes here");
                return;
            }
        }
        fs::create_dir(t.p("copied")).unwrap();
        let names = ["folder", "file", ".dotted", "writable", "bare"];
        let request = OpRequest::Copy {
            sources: names.map(|name| t.p("src").join(name)).to_vec(),
            dest_dir: t.p("copied"),
        };
        let mut s = svc();
        let d = run(&mut s, request);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        for (item, _, flags, mode) in items {
            check(&format!("copied/{item}"), flags, mode);
        }
        // Moved over something that goes to the Trash or for good. ("hidden" is so on purpose.)
        SHARES.lock().unwrap().extend([t.p("src"), t.p("dst")]);
        let moved = [("again", 0x20), ("notrash", 0x20), ("hidden", 0x22)];
        for (name, flags) in moved {
            put(&format!("src/{name}"), flags, 0o644);
            write(&t.p(&format!("dst/{name}")), "old");
        }
        let id = s.submit(OpRequest::Move {
            sources: moved.map(|(name, _)| t.p("src").join(name)).to_vec(),
            dest_dir: t.p("dst"),
        });
        let d = wait_with(&mut s, id, &[(ConflictChoice::Overwrite, false); 3]);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        for (name, flags) in moved {
            assert_eq!(read(&t.p(&format!("dst/{name}"))), format!("src/{name}"));
            check(&format!("dst/{name}"), flags, 0o644);
        }
        // With names exchanged, so that two of them have a temporary one at the same time.
        let names = moved.map(|(name, _)| name);
        for _ in names {
            let next = [names[1], names[2], names[0]];
            let items = names.iter().zip(next);
            let request = OpRequest::Rename {
                items: items
                    .map(|(from, to)| (t.p("dst").join(from), to.into()))
                    .collect(),
            };
            let d = run(&mut s, request);
            assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
            for name in names {
                let on_purpose = read(&t.p("dst").join(name)) == "src/hidden";
                let flags = if on_purpose { 0x22 } else { 0x20 };
                check(&format!("dst/{name}"), flags, 0o644);
            }
        }
        // A name that only ends like a temporary one is somebody's own.
        for (from, to) in [
            ("a.filespace-1-2", "a"),
            ("a.cockpit-1-2", "b"),
            (".filespace-1-2", "c"),
            ("a", ".cockpit-1-2"),
        ] {
            put(&format!("dst/{from}"), 0x22, 0o644);
            let request = OpRequest::Rename {
                items: vec![(t.p("dst").join(from), to.into())],
            };
            let d = run(&mut s, request);
            assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
            check(&format!("dst/{to}"), 0x22, 0o644);
        }
        assert!(!items_set_aside().iter().any(|(p, _)| p.starts_with(&t.0)));
        for folder in ["src/folder", "copied/folder"] {
            fs::set_permissions(t.p(folder), fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn a_finished_copy_waits_for_its_name() {
        let t = TempDir::new("refused");
        write(&t.p("src/folder/a"), "a");
        write(&t.p("src/f"), "f");
        let sources = || vec![t.p("src/folder"), t.p("src/f")];
        let mut places = vec![tempfile::tempdir_in(&t.0).unwrap()];
        places.extend(tempfile::tempdir_in("/dev/shm"));
        let mut s = svc();
        for dst in places.iter().map(|d| d.path()) {
            let refuse = |times| {
                let names = ["folder", "f"].map(|name| (dst.join(name), libc::EACCES, times));
                KEPT_NAMES.lock().unwrap().extend(names);
            };
            // something has a file in them open for a moment
            refuse(3);
            let dest_dir = dst.to_path_buf();
            let request = OpRequest::Copy {
                sources: sources(),
                dest_dir,
            };
            let d = run(&mut s, request.clone());
            assert!(d.status.errors.is_empty(), "{:?}", d.status.errors);
            assert_eq!(
                (read(&dst.join("folder/a")), read(&dst.join("f"))),
                ("a".into(), "f".into())
            );
            let kept = (dst.join("f (copy)"), libc::EBUSY, 3);
            KEPT_NAMES.lock().unwrap().push(kept);
            let sources = vec![dst.join("f")];
            let d = run(&mut s, OpRequest::Duplicate { sources });
            assert!(d.status.errors.is_empty(), "{:?}", d.status.errors);
            assert_eq!(read(&dst.join("f (copy)")), "f");
            for name in ["f", "f (copy)", "folder/a"] {
                fs::remove_file(dst.join(name)).unwrap();
            }
            fs::remove_dir(dst.join("folder")).unwrap();
            // it stays that way: only the first one waits, and no copy stays behind
            refuse(usize::MAX);
            let d = run(&mut s, request);
            let kept = KEPT_NAMES.lock().unwrap();
            let tries = ["folder", "f"].map(|name| {
                let times = kept.iter().rev().find(|kept| kept.0 == dst.join(name));
                usize::MAX - times.unwrap().2
            });
            drop(kept);
            assert!(tries[0] > 1 && tries[1] == 1, "{tries:?}");
            assert_eq!(d.status.errors.len(), 2, "{:?}", d.status.errors);
            let why = &d.status.errors[1].1;
            assert!(why.starts_with("The copy could not be named “f”"), "{why}");
            assert_eq!(fs::read_dir(dst).unwrap().count(), 0);
        }
    }

    #[test]
    fn a_name_kept_by_the_server_is_given_up() {
        let t = TempDir::new("kept");
        write(&t.p("src/f"), "new");
        write(&t.p("src/g"), "other");
        let mut places = vec![tempfile::tempdir_in(&t.0).unwrap()];
        // (on another drive the file is copied first)
        places.extend(tempfile::tempdir_in("/dev/shm"));
        let mut s = svc();
        for (dst, mv) in places
            .iter()
            .map(|d| d.path())
            .flat_map(|d| [(d, false), (d, true)])
        {
            let kept = (dst.join("f"), libc::EEXIST, usize::MAX);
            KEPT_NAMES.lock().unwrap().push(kept);
            let sources = vec![t.p("src/f"), t.p("src/g")];
            let dest_dir = dst.to_path_buf();
            let request = if mv {
                OpRequest::Move { sources, dest_dir }
            } else {
                OpRequest::Copy { sources, dest_dir }
            };
            let d = run(&mut s, request);
            let [(at, why)] = &d.status.errors[..] else {
                panic!("{:?}", d.status.errors);
            };
            assert!(
                *at == t.p("src/f") && why.contains("open somewhere"),
                "{why}"
            );
            assert_eq!(read(&t.p("src/f")), "new");
            // the others get there, and no copy stays behind
            assert_eq!(fs::read_dir(dst).unwrap().count(), 1);
            fs::remove_file(dst.join("g")).unwrap();
            write(&t.p("src/g"), "other");
        }
        let kept = (t.p("src/f (copy)"), libc::EEXIST, usize::MAX);
        KEPT_NAMES.lock().unwrap().push(kept);
        let sources = vec![t.p("src/f")];
        let d = run(&mut s, OpRequest::Duplicate { sources });
        assert!(matches!(d.state, JobState::Failed(_)), "{:?}", d.state);
        assert_eq!(fs::read_dir(t.p("src")).unwrap().count(), 2);
    }

    // ----- 12. extended attributes -----------------------------------------------------------------

    #[test]
    fn copy_preserves_user_xattrs() {
        let t = TempDir::new("xattr");
        write(&t.p("src/f"), "x");
        if ident::set_xattr_for_test(&t.p("src/f"), "user.filespace.test", b"file").is_err()
            || ident::set_xattr_for_test(&t.p("src"), "user.filespace.test", b"dir").is_err()
        {
            return; // the temp file system has no user xattrs
        }
        fs::create_dir(t.p("dst")).unwrap();
        let mut s = svc();
        let d = run(
            &mut s,
            OpRequest::Copy {
                sources: vec![t.p("src")],
                dest_dir: t.p("dst"),
            },
        );
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert_eq!(
            ident::get_xattr_for_test(&t.p("dst/src/f"), "user.filespace.test").unwrap(),
            b"file"
        );
        assert_eq!(
            ident::get_xattr_for_test(&t.p("dst/src"), "user.filespace.test").unwrap(),
            b"dir"
        );
    }

    // ----- 13. overwrite keeps the old item recoverable --------------------------------------------

    #[test]
    fn move_overwrite_undo_restores_both() {
        let t = TempDir::new("owundo");
        write(&t.p("src/f.txt"), "incoming");
        write(&t.p("dst/f.txt"), "old");
        write(&t.p("src/d/x"), "new-dir");
        write(&t.p("dst/d/y"), "old-dir");
        let mut s = svc();
        let id = s.submit(OpRequest::Move {
            sources: vec![t.p("src/d"), t.p("src/f.txt")],
            dest_dir: t.p("dst"),
        });
        let d = wait_with(&mut s, id, &[(ConflictChoice::Overwrite, true)]);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert_eq!(read(&t.p("dst/f.txt")), "incoming");
        assert_eq!(read(&t.p("dst/d/x")), "new-dir");
        assert!(!t.p("dst/d/y").exists() && !t.p("src/f.txt").exists());
        let Some(UndoRecord::Replaced {
            moves,
            created,
            replaced,
            ..
        }) = d.undo.clone()
        else {
            panic!("{:?}", d.undo)
        };
        assert_eq!(moves.len(), 2);
        assert!(created.is_empty());
        assert_eq!(replaced.len(), 2);
        let id = s.undo(d.undo.unwrap());
        let d = wait_with(&mut s, id, &[]);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert_eq!(read(&t.p("src/f.txt")), "incoming");
        assert_eq!(read(&t.p("dst/f.txt")), "old");
        assert_eq!(read(&t.p("src/d/x")), "new-dir");
        assert_eq!(read(&t.p("dst/d/y")), "old-dir");
    }

    #[test]
    fn overwrite_without_trash_only_after_saying_so() {
        let t = TempDir::new("notrash");
        write(&t.p("src/notrash.txt"), "new");
        write(&t.p("dst/notrash.txt"), "old");
        write(&t.p("src/notrash dir/new"), "new");
        write(&t.p("dst/notrash dir/old"), "old");
        let mut s = svc();
        let id = s.submit(OpRequest::Copy {
            sources: vec![t.p("src/notrash.txt"), t.p("src/notrash dir")],
            dest_dir: t.p("dst"),
        });
        // the dialog knows that the existing item is deleted for good
        wait_state(
            &s,
            id,
            |st| matches!(st, JobState::AwaitingDecision(c) if c.permanent),
        );
        let d = wait_with(&mut s, id, &[(ConflictChoice::Overwrite, true)]);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert_eq!(read(&t.p("dst/notrash.txt")), "new");
        assert_eq!(read(&t.p("dst/notrash dir/new")), "new");
        assert!(!t.p("dst/notrash dir/old").exists());
        assert_eq!(fs::read_dir(t.p("dst")).unwrap().count(), 2);
        assert!(d.undo.is_none());
    }

    /// The Trash was expected to take the old item but did not: it must stay.
    #[test]
    fn overwrite_keeps_the_old_item_when_the_trash_fails() {
        for mv in [false, true] {
            let t = TempDir::new("trashfails");
            write(&t.p("src/trashfails.txt"), "new");
            write(&t.p("dst/trashfails.txt"), "old");
            write(&t.p("src/trashfails dir/new"), "new");
            write(&t.p("dst/trashfails dir/old"), "old");
            let mut s = svc();
            let (sources, dest_dir) = (
                vec![t.p("src/trashfails.txt"), t.p("src/trashfails dir")],
                t.p("dst"),
            );
            let id = s.submit(if mv {
                OpRequest::Move { sources, dest_dir }
            } else {
                OpRequest::Copy { sources, dest_dir }
            });
            let d = wait_with(&mut s, id, &[(ConflictChoice::Overwrite, true)]);
            assert!(matches!(d.state, JobState::Failed(_)), "{:?}", d.state);
            assert_eq!(d.status.errors.len(), 2, "{:?}", d.status.errors);
            assert!(
                d.status
                    .errors
                    .iter()
                    .all(|(_, m)| m.contains("nothing was replaced"))
            );
            assert_eq!(read(&t.p("dst/trashfails.txt")), "old");
            assert_eq!(read(&t.p("dst/trashfails dir/old")), "old");
            assert_eq!(read(&t.p("src/trashfails.txt")), "new");
            assert_eq!(read(&t.p("src/trashfails dir/new")), "new");
            // no staged copies left on either side
            assert_eq!(fs::read_dir(t.p("dst")).unwrap().count(), 2);
            assert_eq!(fs::read_dir(t.p("src")).unwrap().count(), 2);
            assert!(d.undo.is_none());
        }
    }

    /// "Overwrite all" said while the old items go to the Trash asks again for one that can't.
    #[test]
    fn overwrite_all_asks_again_before_deleting_for_good() {
        let t = TempDir::new("owall");
        for n in ["a.txt", "b.txt", "c notrash.txt"] {
            write(&t.p(&format!("src/{n}")), "new");
            write(&t.p(&format!("dst/{n}")), "old");
        }
        let mut s = svc();
        let id = s.submit(OpRequest::Copy {
            sources: ["a.txt", "b.txt", "c notrash.txt"]
                .iter()
                .map(|n| t.p(&format!("src/{n}")))
                .collect(),
            dest_dir: t.p("dst"),
        });
        wait_state(
            &s,
            id,
            |st| matches!(st, JobState::AwaitingDecision(c) if !c.permanent),
        );
        s.resolve(id, ConflictChoice::Overwrite, true);
        wait_state(
            &s,
            id,
            |st| matches!(st, JobState::AwaitingDecision(c) if c.permanent),
        );
        let d = wait_with(&mut s, id, &[(ConflictChoice::Skip, false)]);
        assert_eq!(read(&t.p("dst/a.txt")), "new");
        assert_eq!(read(&t.p("dst/b.txt")), "new");
        assert_eq!(read(&t.p("dst/c notrash.txt")), "old");
        assert_eq!(d.status.skipped.len(), 1);
    }

    /// Both names of a moved file can be taken by the time that it can't replace the other one. Then it
    /// gets a new name, which the next item can have, too.
    #[test]
    fn an_item_that_got_another_name_is_not_replaced_by_the_next_one() {
        let t = TempDir::new("owstuck");
        write(&t.p("src/notrash"), "first");
        write(&t.p("src/notrash (2)"), "second");
        write(&t.p("dst/notrash"), "old");
        let meanwhile = |dst: &Path| {
            write(dst, "changed");
            write(&dst.with_file_name("../src/notrash"), "another");
        };
        let mut all = fake_trash::MEANWHILE.lock().unwrap();
        all.push((t.p("dst/notrash"), meanwhile));
        drop(all);
        let mut s = svc();
        let id = s.submit(OpRequest::Move {
            sources: vec![t.p("src/notrash"), t.p("src/notrash (2)")],
            dest_dir: t.p("dst"),
        });
        let d = wait_with(&mut s, id, &[(ConflictChoice::Overwrite, true)]);
        let [(_, why)] = &d.status.errors[..] else {
            panic!("{:?}", d.status.errors);
        };
        assert!(why.contains("(left as “"), "{why}");
        for (name, text) in [
            ("src/notrash", "another"),
            ("dst/notrash", "changed"),
            ("dst/notrash (2)", "first"),
            ("dst/notrash (2) (2)", "second"),
        ] {
            assert_eq!(read(&t.p(name)), text, "{name}");
        }
    }

    #[test]
    fn overwrite_refuses_when_destination_changed_after_decision() {
        let t = TempDir::new("owchanged");
        write(&t.p("src/f"), "new");
        write(&t.p("dst/f"), "old");
        let shared = Shared::default();
        let ctx = egui::Context::default();
        let mut r = test_runner(&shared, &ctx);
        let seen = fs::symlink_metadata(t.p("dst/f")).unwrap();
        write(&t.p("dst/f"), "edited meanwhile");
        let p = r.replace(&t.p("src/f"), &t.p("dst/f"), false, &seen, false);
        assert!(!p.complete);
        assert_eq!(read(&t.p("dst/f")), "edited meanwhile");
        assert!(r.undo_replaced.is_empty());
        // no staging leftovers
        assert_eq!(fs::read_dir(t.p("dst")).unwrap().count(), 1);
    }

    // ----- 14. exact trash entries ---------------------------------------------------------------

    #[test]
    fn trash_undo_restores_the_exact_entry() {
        let t = TempDir::new("trashexact");
        write(&t.p("f.txt"), "first");
        let mut s = svc();
        let d = run(
            &mut s,
            OpRequest::Trash {
                paths: vec![t.p("f.txt")],
            },
        );
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        let Some(UndoRecord::TrashEntries(refs)) = d.undo.clone() else {
            panic!("{:?}", d.undo)
        };
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].original, t.p("f.txt"));
        // later, another item with the same path is trashed (a newer entry)
        write(&t.p("f.txt"), "second");
        fake_trash::delete(&t.p("f.txt")).unwrap();
        let id = s.undo(d.undo.unwrap());
        let d = wait_with(&mut s, id, &[]);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert_eq!(read(&t.p("f.txt")), "first");
        assert!(
            fake_trash::list()
                .unwrap()
                .iter()
                .any(|it| it.original == t.p("f.txt"))
        );
    }

    #[test]
    fn trash_entry_matching_is_unambiguous() {
        let item = |id: &str, parent: &str, name: &str| TrashRef {
            id: id.into(),
            original: Path::new(parent).join(name),
        };
        let before: HashSet<OsString> = ["old".into()].into_iter().collect();
        let after = vec![
            item("old", "/d", "a"),
            item("n1", "/d", "a"),
            item("n2", "/d", "b"),
            item("n3", "/d", "b"),
        ];
        let got = match_new_entries(
            &before,
            &after,
            &["/d/a".into(), "/d/b".into(), "/d/c".into()],
        );
        // "a": only the new entry counts; "b": two new candidates → unknown; "c": none
        assert_eq!(got, vec![Some(OsString::from("n1")), None, None]);
    }

    // ----- 15. merge errors ------------------------------------------------------------------------

    #[test]
    fn undoing_a_merge_brings_back_the_folders_as_they_were() {
        let t = TempDir::new("mergeundo");
        write(&t.p("src/d/private/f"), "secret");
        fs::create_dir_all(t.p("src/d/private/empty")).unwrap();
        fs::create_dir_all(t.p("src/none")).unwrap();
        fs::create_dir_all(t.p("dst/d/private/empty")).unwrap();
        fs::create_dir_all(t.p("dst/none")).unwrap();
        for (p, m) in [("src/d/private", 0o700), ("src/none", 0o750)] {
            fs::set_permissions(t.p(p), fs::Permissions::from_mode(m)).unwrap();
        }
        // A list that lets user 12345 in. "none" has it and must get it back. "src" gives it to all
        // that is created in it from now on, but the others didn't have it and must not keep it.
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, mode, id) in [
            (1u16, 7u16, u32::MAX),
            (2, 5, 12345),
            (4, 0, u32::MAX),
            (0x10, 5, u32::MAX),
            (0x20, 0, u32::MAX),
        ] {
            acl.extend(tag.to_le_bytes());
            acl.extend(mode.to_le_bytes());
            acl.extend(id.to_le_bytes());
        }
        // (where the file system has such lists)
        for (p, name) in [
            ("src/none", "system.posix_acl_access"),
            ("src/none", "system.posix_acl_default"),
            ("src", "system.posix_acl_default"),
        ] {
            let _ = ident::set_xattr_for_test(&t.p(p), name, &acl);
        }
        let access = |p: &str| ident::Access::of(&open_dir(&t.p(p)).unwrap()).unwrap();
        let before = (access("src/d/private"), access("src/none"));
        assert_eq!((before.0.mode, before.1.mode), (0o700, 0o750));
        let mut s = svc();
        for sources in [vec!["src/d", "src/none"], vec!["src/none"]] {
            let id = s.submit(OpRequest::Move {
                sources: sources.iter().map(|p| t.p(p)).collect(),
                dest_dir: t.p("dst"),
            });
            let d = wait_with(&mut s, id, &[(ConflictChoice::Merge, true)]);
            assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
            assert!(sources.iter().all(|p| !t.p(p).exists()));
            let id = s.undo(d.undo.unwrap());
            let d = wait_with(&mut s, id, &[]);
            assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
            assert_eq!(read(&t.p("src/d/private/f")), "secret");
            assert!(t.p("src/d/private/empty").is_dir());
            assert!(t.p("dst/d/private/empty").is_dir() && !t.p("dst/d/private/f").exists());
            assert_eq!((access("src/d/private"), access("src/none")), before);
        }
        // Another user, who only let their group write to these folders, made them. This one gets them
        // back as their own, and can still write to them.
        write(&t.p("src/group/sub/f"), "theirs");
        fs::create_dir_all(t.p("dst/group/sub")).unwrap();
        let id = s.submit(OpRequest::Move {
            sources: vec![t.p("src/group")],
            dest_dir: t.p("dst"),
        });
        let d = wait_with(&mut s, id, &[(ConflictChoice::Merge, true)]);
        let Some(UndoRecord::Moves {
            moves,
            mut folders,
            in_part,
        }) = d.undo
        else {
            panic!("{:?}", d.undo);
        };
        for (folder, mode) in folders.iter_mut().zip([0o570, 0o070]) {
            folder.access.mode = mode;
        }
        let id = s.undo(UndoRecord::Moves {
            moves,
            folders,
            in_part,
        });
        let d = wait_with(&mut s, id, &[]);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert_eq!(read(&t.p("src/group/sub/f")), "theirs");
        for dir in ["src/group", "src/group/sub"] {
            assert_eq!(access(dir).mode, 0o770);
        }
        // It is there again: with the same access it gets its contents back, but not when it lets
        // others in (or is theirs).
        let around = access("src/d");
        for (mode, fits) in [(0o700, true), (0o755, false)] {
            let id = s.submit(OpRequest::Move {
                sources: vec![t.p("src/d")],
                dest_dir: t.p("dst"),
            });
            let d = wait_with(&mut s, id, &[(ConflictChoice::Merge, true)]);
            for (p, access) in [("src/d", &around), ("src/d/private", &before.0)] {
                fs::create_dir(t.p(p)).unwrap();
                access.give_to(&open_dir(&t.p(p)).unwrap()).unwrap();
            }
            let mode = fs::Permissions::from_mode(mode);
            fs::set_permissions(t.p("src/d/private"), mode).unwrap();
            let id = s.undo(d.undo.unwrap());
            let d = wait_with(&mut s, id, &[]);
            assert_eq!(d.state == JobState::Completed, fits, "{:?}", d.state);
            let at = if fits { "src" } else { "dst" };
            assert_eq!(read(&t.p(&format!("{at}/d/private/f"))), "secret");
            assert_eq!(t.p("src/d/private/empty").exists(), fits);
        }
        assert!(!t.p("src/d/private/f").exists());
        // Another user exchanges the folder as soon as it is back.
        let count = 20;
        let theirs = t.p("src/theirs");
        for _ in 0..30 {
            for i in 0..count {
                write(&t.p(&format!("src/m/f{i}")), "secret");
            }
            fs::create_dir_all(t.p("dst/m")).unwrap();
            let id = s.submit(OpRequest::Move {
                sources: vec![t.p("src/m")],
                dest_dir: t.p("dst"),
            });
            let d = wait_with(&mut s, id, &[(ConflictChoice::Merge, true)]);
            assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
            write(&theirs.join("theirs"), ""); // (the test can't make it belong to someone else)
            let (m, aside) = (t.p("src/m"), t.p("src/aside"));
            let stop = AtomicBool::new(false);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        if fs::rename(&m, &aside).is_ok() {
                            fs::rename(&theirs, &m).unwrap();
                            break;
                        }
                    }
                });
                let id = s.undo(d.undo.unwrap());
                wait_with(&mut s, id, &[]);
                stop.store(true, Ordering::Relaxed);
            });
            let files = |dir: &Path| {
                let inside = fs::read_dir(dir).into_iter().flatten().flatten();
                inside.filter(|e| e.file_name() != "theirs").count()
            };
            if aside.exists() {
                assert_eq!(files(&m), 0, "in the wrong folder");
            }
            let safe = files(&aside) + files(&t.p("dst/m")) + files(&m);
            assert_eq!(safe, count);
            for dir in [&m, &aside, &theirs, &t.p("dst/m")] {
                let _ = fs::remove_dir_all(dir);
            }
        }
        // a file has taken the name of the removed folder
        let id = s.submit(OpRequest::Move {
            sources: vec![t.p("src/none")],
            dest_dir: t.p("dst"),
        });
        let d = wait_with(&mut s, id, &[(ConflictChoice::Merge, true)]);
        write(&t.p("src/none"), "new");
        let id = s.undo(d.undo.unwrap());
        let d = wait_with(&mut s, id, &[]);
        assert!(matches!(d.state, JobState::Failed(_)), "{:?}", d.state);
        assert_eq!(read(&t.p("src/none")), "new");
    }

    #[test]
    fn a_folder_of_someone_else_is_not_the_users() {
        let t = TempDir::new("owner");
        let me = crate::fs::trash::uid();
        // (for a user with another number, this is a drive where all they make belongs to `me`)
        for user in [me, me + 1] {
            let own = |p: &Path| is_own(&open_dir(p).unwrap(), user).unwrap();
            assert!(own(&t.p("")));
            if me == 0 {
                return; // these belong to root
            }
            assert!(!own(Path::new("/")) && !own(Path::new("/tmp")));
        }
        let probe = format!(".owner.filespace-{}-", std::process::id());
        for dir in [&t.p(""), Path::new("/tmp")] {
            let mut left = fs::read_dir(dir).unwrap().flatten();
            assert!(!left.any(|e| e.file_name().to_string_lossy().starts_with(&probe)));
        }
    }

    /// What is in a merged folder is only reached through its handle, but messages and Undo need the
    /// path.
    #[test]
    fn a_merge_across_drives_tells_paths_and_can_be_undone() {
        use ConflictChoice::{Merge, Overwrite};
        let shm = Path::new("/dev/shm");
        let t = TempDir::new("xdevmerge");
        if !shm.is_dir() || fs::metadata(shm).unwrap().dev() == fs::metadata(&t.0).unwrap().dev() {
            return; // no second filesystem available
        }
        let other = tempfile::tempdir_in(shm).unwrap();
        let (from, to) = (other.path().join("d"), t.p("d"));
        let start = |s: &mut OpService| {
            for file in ["both", "sub/both"] {
                write(&from.join(file), "mine");
                write(&to.join(file), "old");
            }
            for file in ["new", "sub/new", "sub/whole/one", "sub/whole/two"] {
                write(&from.join(file), "mine");
            }
            s.submit(OpRequest::Move {
                sources: vec![from.clone()],
                dest_dir: t.0.clone(),
            })
        };
        let answers = [Merge, Overwrite, Merge, Overwrite].map(|choice| (choice, false));
        let mut s = svc();
        let id = start(&mut s);
        let d = wait_with(&mut s, id, &answers);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert_eq!((d.status.done_bytes, d.status.total_bytes), (24, 24));
        assert!(!from.exists());
        let id = s.undo(d.undo.unwrap());
        let d = wait_with(&mut s, id, &[]);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        for file in ["both", "sub/both", "new", "sub/new", "sub/whole/one"] {
            assert_eq!(read(&from.join(file)), "mine", "{file}");
        }
        assert_eq!(read(&to.join("sub/both")), "old");
        assert!(!to.join("sub/new").exists());

        // a file that another program still writes to stays, and so do the folders that it is in
        for open in ["sub/whole/one", "sub/both"].map(|file| from.join(file)) {
            fs::remove_dir_all(&to).unwrap();
            write(&open, "");
            let writer = OpenOptions::new().append(true).open(&open).unwrap();
            let id = start(&mut s);
            let d = wait_with(&mut s, id, &answers);
            let [(at, why)] = &d.status.errors[..] else {
                panic!("{:?}", d.status.errors);
            };
            assert_eq!(*at, open);
            assert!(why.contains("still writing"), "{why}");
            assert!(open.exists() && !from.join("both").exists());
            drop(writer);
        }
    }

    /// Someone who may change the folder around a merged one, or that one itself, puts something else
    /// in the place of what the user was asked about.
    #[test]
    fn a_folder_in_place_of_a_merged_one_is_not_used() {
        use ConflictChoice::{KeepBoth, Merge, Overwrite, Skip};
        const FILES: [&str; 3] = ["a", "sub/b", "z"];
        let t = TempDir::new("mergeswap");
        let has = |dir: &str, text: &str| FILES.iter().all(|f| read(&t.p(dir).join(f)) == text);
        let private = |p: &str| fs::metadata(t.p(p)).unwrap().mode() & 0o777 == 0o700;
        let swap = |a: &str, b: &str| {
            for (from, to) in [(a, "aside"), (b, a), ("aside", b)] {
                fs::rename(t.p(from), t.p(to)).unwrap();
            }
        };
        let start = |s: &mut OpService, sources: &[&str]| {
            for (dir, text, mode) in [
                ("src/d", "mine", 0o700),
                ("src/other", "other", 0o777),
                ("dst/d", "old", 0o755),
            ] {
                let _ = fs::remove_dir_all(t.p(dir));
                for file in FILES {
                    write(&t.p(dir).join(file), text);
                }
                for dir in [&t.p(dir).join("sub"), &t.p(dir)] {
                    fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
                }
            }
            s.submit(OpRequest::Move {
                sources: sources.iter().map(|p| t.p(p)).collect(),
                dest_dir: t.p("dst"),
            })
        };
        // Answers the question about this item once `before` is done.
        let answer = |s: &OpService, id, about: &str, choice, before: &dyn Fn()| {
            let about = t.p(about);
            let is_asked = |st: &JobState| match st {
                JobState::AwaitingDecision(c) => c.source == about,
                _ => false,
            };
            wait_state(s, id, is_asked);
            before();
            s.resolve(id, choice, false);
        };
        let undo = |s: &mut OpService, d: Done| {
            let id = s.undo(d.undo.unwrap());
            wait_with(s, id, &[])
        };
        let mut s = svc();

        // before it is opened
        let id = start(&mut s, &["src/d"]);
        answer(&s, id, "src/d", Merge, &|| swap("src/d", "src/other"));
        let d = wait_with(&mut s, id, &[]);
        assert!(matches!(d.state, JobState::Failed(ref m) if m.contains("changed since")));
        assert!(has("dst/d", "old") && has("src/d", "other"));

        // later: all that is moved is still from the first one
        for stays in [true, false] {
            let id = start(&mut s, &["src/d"]);
            answer(&s, id, "src/d", Merge, &|| ());
            answer(&s, id, "src/d/a", Overwrite, &|| swap("src/d", "src/other"));
            answer(&s, id, "src/d/sub", Merge, &|| ());
            answer(&s, id, "src/d/sub/b", Overwrite, &|| ());
            answer(&s, id, "src/d/z", Overwrite, &|| {
                if !stays {
                    // (an empty one could be removed)
                    fs::remove_dir_all(t.p("src/d")).unwrap();
                    fs::create_dir(t.p("src/d")).unwrap();
                }
            });
            let d = wait_with(&mut s, id, &[]);
            assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
            assert!(has("dst/d", "mine") && t.p("src/d").exists());
            assert_eq!(fs::read_dir(t.p("src/other")).unwrap().count(), 0);
            // Undo doesn't put it into the other one, which lets everybody in.
            if !stays {
                fs::remove_dir(t.p("src/d")).unwrap();
            }
            let d = undo(&mut s, d);
            if stays {
                assert!(matches!(d.state, JobState::Failed(_)), "{:?}", d.state);
                assert!(has("dst/d", "mine") && has("src/d", "other"));
            } else {
                assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
                assert!(has("src/d", "mine") && has("dst/d", "old"));
                assert!(private("src/d") && private("src/d/sub"));
            }
        }

        // what is in the merged folder
        let (folder, file) = ("src/d/sub", "src/d/z");
        for (item, choice) in [(folder, Merge), (file, Overwrite), (file, KeepBoth)] {
            let id = start(&mut s, &["src/d"]);
            answer(&s, id, "src/d", Merge, &|| ());
            answer(&s, id, "src/d/a", Skip, &|| ());
            for asked in [folder, file] {
                if asked == item {
                    let other = item.replace("src/d", "src/other");
                    answer(&s, id, item, choice, &|| swap(item, &other));
                } else {
                    answer(&s, id, asked, Skip, &|| ());
                }
            }
            let status = wait_with(&mut s, id, &[]).status;
            assert!(status.skipped.contains(&t.p("src/d/a")));
            let errors = status.errors;
            let [(at, why)] = &errors[..] else {
                panic!("{item}: {errors:?}");
            };
            assert_eq!(*at, t.p(item));
            assert!(why.contains("changed since"), "{why}");
            assert!(has("dst/d", "old"), "{item}");
            assert_eq!(fs::read_dir(t.p("dst/d")).unwrap().count(), 3);
        }

        // a part of it stays there: what was moved only goes back into that one
        for (is_swapped, is_new) in [(true, false), (false, false), (false, true)] {
            let id = start(&mut s, &["src/d"]);
            fs::remove_file(t.p("src/other/z")).unwrap();
            answer(&s, id, "src/d", Merge, &|| ());
            answer(&s, id, "src/d/a", Skip, &|| {
                if is_swapped {
                    swap("src/d", "src/other");
                }
            });
            answer(&s, id, "src/d/sub", Skip, &|| ());
            answer(&s, id, "src/d/z", Overwrite, &|| ());
            let mut d = wait_with(&mut s, id, &[]);
            assert_eq!(read(&t.p("dst/d/z")), "mine", "{:?}", d.status.errors);
            if !is_swapped {
                // (the user can let others in meanwhile)
                fs::set_permissions(t.p("src/d"), fs::Permissions::from_mode(0o755)).unwrap();
            }
            if is_new {
                let Some(UndoRecord::Replaced { folders, .. }) = &mut d.undo else {
                    panic!("{:?}", d.undo);
                };
                // (as if a new one had got its number)
                let (.., since) = folders[0].kept.as_mut().unwrap();
                *since = since.map(|t| t - Duration::from_secs(1));
            }
            let is_other = is_swapped || is_new;
            let d = undo(&mut s, d);
            assert_eq!(t.p("src/d/z").exists(), !is_other);
            let (at, errors) = if is_other {
                ("dst/d/z", 3) // (the folder, the file, and the one it has replaced)
            } else {
                ("src/d/z", 0)
            };
            assert_eq!(read(&t.p(at)), "mine");
            assert_eq!(d.status.errors.len(), errors, "{:?}", d.status.errors);
        }

        // one that was selected itself as well must not even have changed
        let id = start(&mut s, &["src/d", file]);
        answer(&s, id, "src/d", Merge, &|| write(&t.p(file), "changed"));
        answer(&s, id, "src/d/a", Skip, &|| ());
        answer(&s, id, folder, Skip, &|| ());
        answer(&s, id, file, Overwrite, &|| ());
        let errors = wait_with(&mut s, id, &[]).status.errors;
        let is_told =
            |(at, why): &(PathBuf, String)| *at == t.p(file) && why.contains("changed since");
        assert!(
            errors.len() == 2 && errors.iter().all(is_told),
            "{errors:?}"
        );
        assert!(has("dst/d", "old"));
    }

    /// The merged folder was in one that was moved as a whole after it.
    #[test]
    fn undoing_a_merge_waits_for_the_folder_around_it() {
        let t = TempDir::new("mergeorder");
        write(&t.p("src/parent/child/a"), "A");
        write(&t.p("src/parent/b"), "B");
        write(&t.p("dst/child/c"), "C");
        let mut s = svc();
        let id = s.submit(OpRequest::Move {
            sources: vec![t.p("src/parent/child"), t.p("src/parent")],
            dest_dir: t.p("dst"),
        });
        let d = wait_with(&mut s, id, &[(ConflictChoice::Merge, true)]);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert_eq!(read(&t.p("dst/child/a")), "A");
        assert_eq!(read(&t.p("dst/parent/b")), "B");
        let id = s.undo(d.undo.unwrap());
        let d = wait_with(&mut s, id, &[]);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert_eq!(read(&t.p("src/parent/child/a")), "A");
        assert_eq!(read(&t.p("src/parent/b")), "B");
        assert_eq!(read(&t.p("dst/child/c")), "C");
        assert!(!t.p("dst/parent").exists() && !t.p("dst/child/a").exists());
    }

    /// What is in a folder that is held open has another path there, which tells the user nothing.
    #[test]
    fn a_question_names_the_folder_and_not_its_handle() {
        let t = TempDir::new("handles");
        write(&t.p("a/b/f"), "taken");
        write(&t.p("back/f"), "back");
        let (shared, ctx) = (Shared::default(), egui::Context::default());
        let mut r = test_runner(&shared, &ctx);
        let (decide, decisions) = unbounded();
        r.decisions = decisions;
        shared.lock().push(Slot {
            status: r.st.clone(),
            cancel: r.cancel.clone(),
            decide: decide.clone(),
            finished_at: None,
        });
        for name in ["a", "a/b"] {
            let dir = open_dir(&OpenFolder::real(&r.open, &t.p(name))).unwrap();
            let path = t.p(name);
            r.open.push(OpenFolder { path, dir });
        }
        let to = OpenFolder::real(&r.open, &t.p("a/b/f"));
        assert!(!to.starts_with(&t.0) && read(&to) == "taken");
        let asked = std::thread::scope(|scope| {
            let user = scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(20);
                while Instant::now() < deadline {
                    let state = shared.lock()[0].status.state.clone();
                    if let JobState::AwaitingDecision(asked) = state {
                        decide.send((ConflictChoice::Skip, false)).unwrap();
                        return Some(asked);
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                None
            });
            r.transfer(&t.p("back/f"), &to, true);
            user.join().unwrap().expect("no question")
        });
        assert_eq!([asked.source, asked.dest], [t.p("back/f"), t.p("a/b/f")]);
        // the same for a message, and for the folder around it
        r.err(&to, "!");
        let around = r.open[0].open_path().join("x");
        r.err(&around, "!");
        let names: Vec<PathBuf> = r.st.errors.into_iter().map(|(path, _)| path).collect();
        assert_eq!(names, [t.p("a/b/f"), t.p("a/x")]);
    }

    /// A folder that Undo has brought back is the one that gets its contents, also if something else
    /// comes back before them. If it is gone by then, no other one is made for them.
    #[test]
    fn undoing_a_merge_keeps_hold_of_the_folders() {
        for (removed, file) in [(false, true), (true, true), (true, false)] {
            let t = TempDir::new("mergehold");
            fs::create_dir_all(t.p("src/parent/in/child")).unwrap();
            if file {
                write(&t.p("src/parent/in/child/a"), "A");
            }
            write(&t.p("src/other"), "O");
            fs::create_dir_all(t.p("dst/child")).unwrap();
            fs::create_dir_all(t.p("dst/parent/in")).unwrap();
            let mode = |p| fs::metadata(t.p(p)).unwrap().mode() & 0o777;
            let private = fs::Permissions::from_mode(0o700);
            fs::set_permissions(t.p("src/parent/in"), private).unwrap();
            let mut s = svc();
            let id = s.submit(OpRequest::Move {
                sources: ["src/parent/in/child", "src/other", "src/parent"]
                    .map(|p| t.p(p))
                    .into(),
                dest_dir: t.p("dst"),
            });
            let d = wait_with(&mut s, id, &[(ConflictChoice::Merge, true)]);
            assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
            assert!(!t.p("src/parent").exists());
            if removed {
                let both = (t.p("src/other"), t.p("src/parent/in"));
                REMOVED.lock().unwrap().push(both);
            }
            let id = s.undo(d.undo.unwrap());
            let d = wait_with(&mut s, id, &[]);
            assert_eq!(read(&t.p("src/other")), "O");
            if removed {
                assert_eq!(d.state, JobState::Partial, "{:?}", d.status.errors);
                assert_eq!(fs::read_dir(t.p("src/parent")).unwrap().count(), 0);
                assert_eq!(t.p("dst/child/a").exists(), file);
            } else {
                assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
                assert_eq!(mode("src/parent/in"), 0o700);
                assert_eq!(read(&t.p("src/parent/in/child/a")), "A");
            }
        }
    }

    /// Nothing gets into a folder that has taken the place of one that Undo could not bring back.
    #[test]
    fn undoing_a_merge_stays_out_of_other_folders() {
        // one that was moved as a whole
        let t = TempDir::new("mergeother");
        write(&t.p("src/parent/child/a"), "A");
        write(&t.p("src/parent/b"), "B");
        write(&t.p("dst/child/c"), "C");
        let mut s = svc();
        let id = s.submit(OpRequest::Move {
            sources: vec![t.p("src/parent/child"), t.p("src/parent")],
            dest_dir: t.p("dst"),
        });
        let d = wait_with(&mut s, id, &[(ConflictChoice::Merge, true)]);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        fs::create_dir(t.p("src/parent")).unwrap();
        let id = s.undo(d.undo.unwrap());
        let d = wait_with(&mut s, id, &[]);
        assert!(matches!(d.state, JobState::Failed(_)), "{:?}", d.state);
        assert_eq!(fs::read_dir(t.p("src/parent")).unwrap().count(), 0);
        assert_eq!(read(&t.p("dst/child/a")), "A");
        assert_eq!(read(&t.p("dst/parent/b")), "B");

        // one from which only empty folders were taken
        let t = TempDir::new("mergeempty");
        fs::create_dir_all(t.p("src/d/a")).unwrap();
        write(&t.p("src/d/z"), "Z");
        fs::create_dir_all(t.p("dst/d/a")).unwrap();
        write(&t.p("dst/d/z"), "old");
        let id = s.submit(OpRequest::Move {
            sources: vec![t.p("src/d")],
            dest_dir: t.p("dst"),
        });
        let answers = [
            (ConflictChoice::Merge, false),
            (ConflictChoice::Merge, false),
            (ConflictChoice::Cancel, false),
        ];
        let d = wait_with(&mut s, id, &answers);
        assert_eq!(d.state, JobState::Canceled);
        assert!(!t.p("src/d/a").exists() && t.p("src/d/z").exists());
        fs::rename(t.p("src/d"), t.p("aside")).unwrap();
        fs::create_dir(t.p("src/d")).unwrap();
        fs::set_permissions(t.p("src/d"), fs::Permissions::from_mode(0o777)).unwrap();
        let id = s.undo(d.undo.unwrap());
        let d = wait_with(&mut s, id, &[]);
        assert!(matches!(d.state, JobState::Failed(_)), "{:?}", d.state);
        assert_eq!(fs::read_dir(t.p("src/d")).unwrap().count(), 0);
    }

    #[test]
    fn merge_reports_unremovable_source_folder() {
        let t = TempDir::new("mergeerr");
        write(&t.p("ro/d/a.txt"), "A");
        write(&t.p("dst/d/b.txt"), "B");
        fs::set_permissions(t.p("ro"), fs::Permissions::from_mode(0o555)).unwrap();
        if File::create(t.p("ro/probe")).is_ok() {
            fs::set_permissions(t.p("ro"), fs::Permissions::from_mode(0o755)).unwrap();
            return; // running as root: permissions are not enforced
        }
        let mut s = svc();
        let id = s.submit(OpRequest::Move {
            sources: vec![t.p("ro/d")],
            dest_dir: t.p("dst"),
        });
        let d = wait_with(&mut s, id, &[(ConflictChoice::Merge, false)]);
        fs::set_permissions(t.p("ro"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(d.state, JobState::Partial);
        assert!(
            d.status
                .errors
                .iter()
                .any(|(p, m)| *p == t.p("ro/d") && m.contains("could not be removed")),
            "{:?}",
            d.status.errors
        );
        assert_eq!(read(&t.p("dst/d/a.txt")), "A");
        assert!(t.p("ro/d").is_dir());
    }

    // ----- 17. undo only removes what is still exactly what the operation created --------------------

    #[test]
    fn undo_of_create_skips_items_changed_since() {
        let t = TempDir::new("undochg");
        write(&t.p("src/a.txt"), "a");
        write(&t.p("src/b.txt"), "b");
        write(&t.p("src/c.txt"), "c");
        fs::create_dir(t.p("dst")).unwrap();
        let mut s = svc();
        let d = run(
            &mut s,
            OpRequest::Copy {
                sources: vec![t.p("src/a.txt"), t.p("src/b.txt"), t.p("src/c.txt")],
                dest_dir: t.p("dst"),
            },
        );
        assert_eq!(d.state, JobState::Completed);
        // after the copy: one copy is edited in place, one is replaced by another file
        write(&t.p("dst/a.txt"), "edited by the user");
        fs::remove_file(t.p("dst/b.txt")).unwrap();
        write(&t.p("dst/b.txt"), "a different file");
        let id = s.undo(d.undo.unwrap());
        let d = wait_with(&mut s, id, &[]);
        assert_eq!(d.state, JobState::Partial);
        assert_eq!(read(&t.p("dst/a.txt")), "edited by the user");
        assert_eq!(read(&t.p("dst/b.txt")), "a different file");
        assert!(!t.p("dst/c.txt").exists()); // untouched copy: undone
        assert_eq!(d.status.errors.len(), 2, "{:?}", d.status.errors);
        assert!(d.status.errors.iter().all(|(_, m)| m == CHANGED_UNDO_MSG));
    }

    #[test]
    fn source_replaced_while_conflict_is_open_is_not_moved() {
        let t = TempDir::new("conflictident");
        write(&t.p("src/f"), "selected");
        write(&t.p("dst/f"), "existing");
        let mut s = svc();
        let id = s.submit(OpRequest::Move {
            sources: vec![t.p("src/f")],
            dest_dir: t.p("dst"),
        });
        wait_state(&s, id, |st| matches!(st, JobState::AwaitingDecision(_)));
        fs::remove_file(t.p("src/f")).unwrap();
        write(&t.p("src/f"), "someone else's file");
        let d = wait_with(&mut s, id, &[(ConflictChoice::KeepBoth, false)]);
        assert!(
            matches!(d.state, JobState::Failed(ref m) if m.contains("changed since")),
            "{:?}",
            d.state
        );
        assert_eq!(read(&t.p("src/f")), "someone else's file");
        assert_eq!(read(&t.p("dst/f")), "existing");
        assert!(!t.p("dst/f (2)").exists());
    }

    // ----- 18. rename undo keeps names byte for byte ---------------------------------------------------

    #[test]
    fn rename_undo_restores_non_utf8_name() {
        let t = TempDir::new("ren8");
        let odd = t.0.join(std::ffi::OsStr::from_bytes(b"caf\xe9.txt"));
        fs::write(&odd, "x").unwrap();
        let mut s = svc();
        let d = run(
            &mut s,
            OpRequest::Rename {
                items: vec![(odd.clone(), "plain.txt".into())],
            },
        );
        assert_eq!(d.state, JobState::Completed);
        let id = s.undo(d.undo.unwrap());
        let d = wait_with(&mut s, id, &[]);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert_eq!(read(&odd), "x");
        assert!(!t.p("plain.txt").exists());
    }

    #[test]
    fn items_without_a_trash_are_reported_for_the_offer_to_delete_them() {
        let t = TempDir::new("offer");
        for name in ["src/notrash.txt", "src/a.txt", "dst/notrash.txt"] {
            write(&t.p(name), "x");
        }
        let mut s = svc();
        // (that one was asked about before)
        let id = s.submit(OpRequest::Copy {
            sources: vec![t.p("src/notrash.txt")],
            dest_dir: t.p("dst"),
        });
        let d = wait_with(&mut s, id, &[(ConflictChoice::Overwrite, false)]);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert!(d.status.no_trash.paths.is_empty());
        let paths = vec![t.p("src/notrash.txt"), t.p("src/a.txt")];
        let d = run(&mut s, OpRequest::Trash { paths });
        assert_eq!(d.status.no_trash.paths, [t.p("src/notrash.txt")]);
        assert_eq!(d.status.errors.len(), 1);
        assert!(t.p("src/notrash.txt").exists() && !t.p("src/a.txt").exists());
        // the offer is about that file, not about one that takes its place later
        let offered = d.status.no_trash;
        let delete = |s: &mut OpService| {
            let id = s.submit_selected(offered.clone(), |paths| OpRequest::Delete { paths });
            wait_with(s, id, &[])
        };
        fs::rename(t.p("src/notrash.txt"), t.p("src/kept.txt")).unwrap();
        write(&t.p("src/notrash.txt"), "new");
        let d = delete(&mut s);
        assert!(d.status.errors[0].1.contains(CHANGED_MSG));
        assert_eq!(read(&t.p("src/notrash.txt")), "new");
        fs::rename(t.p("src/kept.txt"), t.p("src/notrash.txt")).unwrap();
        assert_eq!(delete(&mut s).state, JobState::Completed);
        assert!(!t.p("src/notrash.txt").exists());
    }

    // ----- 19. recursive deletion never crosses into another file system ----------------------------

    #[test]
    fn delete_refuses_mount_points() {
        let t = TempDir::new("mnt");
        write(&t.p("d/sub/f"), "f");
        let inside = |p: &Path| ident::other_fs_inside(p, p, &|| true).unwrap();
        assert_eq!(inside(&t.p("d")), None);
        // /dev/shm is normally its own mount below /dev: it is reported (and not walked)
        let shm = Path::new("/dev/shm");
        if shm.is_dir() && fs::metadata(shm).unwrap().dev() != fs::metadata("/dev").unwrap().dev() {
            assert_eq!(inside(shm), Some(shm.to_path_buf()));
            let e = refuse_other_fs(shm, shm, &|| true).unwrap_err();
            assert!(e.to_string().contains("mounted file system"), "{e}");
        }
        assert!(remove_tree(&t.p("d"), None, false).is_ok() && !t.p("d").exists());
        // an unreadable folder could hide a mount: nothing is deleted before it is checked
        write(&t.p("e/sibling"), "s");
        fs::create_dir(t.p("e/locked")).unwrap();
        fs::set_permissions(t.p("e/locked"), fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(t.p("e/locked")).is_err() {
            assert!(remove_tree(&t.p("e"), None, false).is_err());
            assert_eq!(read(&t.p("e/sibling")), "s");
        }
        fs::set_permissions(t.p("e/locked"), fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn only_the_expected_folder_is_deleted() {
        let t = TempDir::new("pinned");
        let (tmp, theirs) = (t.p("tmp"), t.p("theirs"));
        write(&theirs.join("sub/f"), "keep");
        assert!(ident::made_dir(&theirs).is_err()); // (not empty: not the one just created)
        fs::create_dir(&tmp).unwrap();
        let (_, id) = ident::made_dir(&tmp).unwrap();
        write(&tmp.join("ro/f"), "ours");
        fs::set_permissions(tmp.join("ro"), fs::Permissions::from_mode(0o555)).unwrap();
        // something else has the name now
        fs::rename(&tmp, t.p("aside")).unwrap();
        fs::rename(&theirs, &tmp).unwrap();
        assert!(ident::remove_dir_tree(&tmp, Some(id), true).is_err());
        fs::rename(&tmp, &theirs).unwrap();
        symlink(&theirs, &tmp).unwrap();
        assert!(ident::remove_dir_tree(&tmp, None, true).is_err());
        assert_eq!(read(&theirs.join("sub/f")), "keep");
        ident::remove_dir_tree(&t.p("aside"), Some(id), true).unwrap();
        assert!(!t.p("aside").exists());
    }

    fn exchange(a: &CString, b: &CString) {
        // SAFETY: valid NUL-terminated strings that outlive the call
        unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                a.as_ptr(),
                libc::AT_FDCWD,
                b.as_ptr(),
                libc::RENAME_EXCHANGE,
            )
        };
    }

    /// Another user of a shared folder can exchange the names of two folders at any moment.
    #[test]
    fn a_folder_exchanged_while_deleting_survives() {
        let count = |dir: &Path, content: &[u8]| {
            walkdir::WalkDir::new(dir)
                .into_iter()
                .flatten()
                .filter(|e| e.file_type().is_file())
                .filter(|e| fs::read(e.path()).is_ok_and(|c| c == content))
                .count()
        };
        let mut deleted = 0;
        for _ in 0..150 {
            let t = TempDir::new("exchange");
            let (tmp, theirs) = (t.p("tmp"), t.p("theirs"));
            for i in 0..20 {
                write(&tmp.join(format!("d{i}/f")), "ours");
                write(&theirs.join(format!("d{i}/f")), "keep");
            }
            let m = fs::symlink_metadata(&tmp).unwrap();
            let (a, b) = (cstr(&tmp).unwrap(), cstr(&theirs).unwrap());
            let stop = AtomicBool::new(false);
            std::thread::scope(|s| {
                s.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        exchange(&a, &b);
                    }
                });
                std::thread::sleep(Duration::from_micros(200)); // (the exchanging has begun)
                let _ = ident::remove_dir_tree(&tmp, Some((m.dev(), m.ino())), true);
                stop.store(true, Ordering::Relaxed);
            });
            assert_eq!(count(&t.0, b"keep"), 20);
            deleted += usize::from(count(&t.0, b"ours") == 0);
        }
        assert!(deleted > 0, "never deleted anything");
    }

    /// Another user of a shared folder can put a link in the place of a folder at any moment.
    #[test]
    fn permissions_are_not_changed_through_links() {
        let mode = |p: &Path| fs::metadata(p).unwrap().mode() & 0o777;
        let chmod = |p: &Path, mode| fs::set_permissions(p, fs::Permissions::from_mode(mode));
        let t = TempDir::new("links");
        let private = t.p("private");
        fs::create_dir(&private).unwrap();
        chmod(&private, 0o500).unwrap();
        symlink(&private, t.p("link")).unwrap();
        assert!(ident::set_dir_mode(&t.p("link"), 0o755).is_err());
        assert_eq!(mode(&private), 0o500);

        for round in 0..150 {
            let (tmp, link) = (t.p(&format!("tmp{round}")), t.p(&format!("link{round}")));
            let child = tmp.join("child");
            fs::create_dir_all(&child).unwrap();
            chmod(&child, 0o777).unwrap();
            symlink(&private, &link).unwrap();
            let (a, b) = (cstr(&child).unwrap(), cstr(&link).unwrap());
            let stop = AtomicBool::new(false);
            std::thread::scope(|s| {
                s.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        exchange(&a, &b);
                    }
                });
                std::thread::sleep(Duration::from_micros(200)); // (the exchanging has begun)
                let _ = ident::remove_dir_tree(&tmp, None, true);
                stop.store(true, Ordering::Relaxed);
            });
            assert_eq!(mode(&private), 0o500);
        }
    }

    #[test]
    fn temporary_names_can_be_used_everywhere() {
        let t = TempDir::new("longname");
        // 240 bytes: a valid name, but too long with anything added
        let long = ["漢".repeat(80), "x".repeat(255)];
        let short = ["short", "_config.yml", "__", "._a", ".a"].map(String::from);
        for name in long.into_iter().chain(short) {
            let tmp = temp_name(&t.0, Path::new(&name));
            fs::write(&tmp, "").unwrap();
            let tmp = tmp.file_name().unwrap().to_str().unwrap();
            assert!(tmp.starts_with('.') && !tmp.starts_with("._"), "{tmp}");
            let (owner, n) = temp_name_owner(tmp).unwrap();
            assert!(owner == std::process::id() && n >= first_number());
        }
    }

    #[test]
    fn mounts_inside_a_folder_are_found_by_whole_names() {
        let m = ["/", "/a/bc", "/a/b/x y/z"].map(PathBuf::from);
        let inside = |root: &str| ident::mount_inside(Path::new(root), &m);
        assert_eq!(inside("/a/b"), Some(PathBuf::from("/a/b/x y/z")));
        assert_eq!(inside("/a/bc"), Some(PathBuf::from("/a/bc")));
        assert_eq!(inside("/a/b/x"), None);
        assert_eq!(inside("/a/b/x y/z/deeper"), None);
    }

    /// A bind mount of the same drive has the same device number as the folder around it.
    /// Runs again inside a private mount namespace, where the test may mount things.
    #[test]
    fn delete_refuses_bind_mounts_of_the_same_drive() {
        const DIR: &str = "FILESPACE_TEST_BIND_DIR";
        if let Some(dir) = std::env::var_os(DIR).map(PathBuf::from) {
            let (d, kept) = (dir.join("d"), dir.join("kept"));
            let dev = |p: &Path| fs::metadata(p).unwrap().dev();
            assert_eq!(dev(&d), dev(&d.join("sub/mnt")));
            assert_eq!(
                ident::other_fs_inside(&d, &d, &|| true).unwrap(),
                Some(d.join("sub/mnt"))
            );
            assert!(
                remove_tree(&d, None, false).is_err()
                    && remove_tree(&d.join("sub/mnt"), None, false).is_err()
            );
            assert_eq!(read(&kept.join("f")), "keep");
            assert_eq!(read(&d.join("sibling")), "s");
            // Another user exchanges the folder with one without a mount all the time, so that
            // the check may look at the wrong one.
            let other = dir.join("other");
            fs::create_dir(&other).unwrap();
            let (a, b) = (cstr(&d).unwrap(), cstr(&other).unwrap());
            let stop = AtomicBool::new(false);
            std::thread::scope(|s| {
                s.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        exchange(&a, &b);
                    }
                });
                for _ in 0..2000 {
                    let _ = ident::remove_dir_tree(&d, None, true);
                    let _ = fs::create_dir(&other).or_else(|_| fs::create_dir(&d));
                }
                stop.store(true, Ordering::Relaxed);
            });
            assert_eq!(read(&kept.join("f")), "keep");
            return;
        }
        let t = TempDir::new("bind");
        write(&t.p("kept/f"), "keep");
        write(&t.p("d/sibling"), "s");
        fs::create_dir_all(t.p("d/sub/mnt")).unwrap();
        // (`starts_with` compares whole names: a mount at "d2" is not inside "d")
        fs::create_dir(t.p("d2")).unwrap();
        let script = r#"mount --bind "$1/d2" "$1/d2" && mount --bind "$1/kept" "$1/d/sub/mnt" || exit 77
exec "$2" --exact fs::ops::tests::delete_refuses_bind_mounts_of_the_same_drive"#;
        let out = std::process::Command::new("unshare")
            .args(["-rm", "sh", "-c", script, "sh"])
            .arg(&t.0)
            .arg(std::env::current_exe().unwrap())
            .env(DIR, &t.0)
            .output();
        match out {
            Ok(o) if o.status.success() => {
                let text = String::from_utf8_lossy(&o.stdout);
                assert!(text.contains("1 passed"), "{text}");
            }
            Ok(o) if String::from_utf8_lossy(&o.stdout).contains("running 1 test") => {
                panic!("{}", String::from_utf8_lossy(&o.stdout))
            }
            _ => eprintln!("skipped: no private mount namespace here"),
        }
        assert_eq!(read(&t.p("kept/f")), "keep");
        // without the mount the folder is an ordinary one again
        assert!(remove_tree(&t.p("d"), None, false).is_ok());
    }

    /// Undo of a merge brings back more folders than Filespace may have open files, in any order: next to each
    /// other, within each other, and with files between them.
    #[test]
    fn many_empty_folders_come_back() {
        const DIR: &str = "FILESPACE_TEST_MANY_FOLDERS";
        let Some(dir) = std::env::var_os(DIR).map(PathBuf::from) else {
            let t = TempDir::new("many-folders");
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "fs::ops::tests::many_empty_folders_come_back",
                    "--nocapture",
                ])
                .env(DIR, &t.0)
                .status()
                .unwrap();
            assert!(status.success());
            return;
        };
        let empty = |i: usize| match i % 3 {
            0 => format!("d/{i}"),
            1 => format!("d/within/{i}/a/b"),
            _ => format!("d/{i}/last"),
        };
        for i in 0..300 {
            for side in ["src", "dst"] {
                fs::create_dir_all(dir.join(side).join(empty(i))).unwrap();
            }
        }
        for i in [0, 100, 200] {
            write(&dir.join(format!("src/d/{i}/f")), "x");
        }
        write(&dir.join("src/d/within/f"), "x");
        let all = || {
            let mut all: Vec<_> = walkdir::WalkDir::new(dir.join("src"))
                .into_iter()
                .map(|e| e.unwrap().into_path())
                .collect();
            all.sort();
            all
        };
        let before = all();
        let mut s = svc();
        let id = s.submit(OpRequest::Move {
            sources: vec![dir.join("src/d")],
            dest_dir: dir.join("dst"),
        });
        let d = wait_with(&mut s, id, &[(ConflictChoice::Merge, true)]);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert!(!dir.join("src/d").exists());
        let limit = libc::rlimit {
            rlim_cur: 64,
            rlim_max: 64,
        };
        // SAFETY: only reads `limit`.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
        let id = s.undo(d.undo.unwrap());
        let d = wait_with(&mut s, id, &[]);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert_eq!(all(), before);
    }

    // ----- 16. archives ----------------------------------------------------------------------------

    /// A format some installed tool can create (zip preferred), or `None` to skip.
    fn archive_format() -> Option<ArchiveFormat> {
        let f = ArchiveFormat::ALL
            .into_iter()
            .find(|&f| archive::available_tools().can_compress(f));
        if f.is_none() {
            eprintln!("skipping: no archive tool installed");
        }
        f
    }

    #[test]
    fn compress_extract_roundtrip_and_undo() {
        let Some(format) = archive_format() else {
            return;
        };
        let t = TempDir::new("arc");
        write(&t.p("src/a/f.txt"), "hello");
        write(&t.p("src/b.txt"), "bee");
        fs::create_dir_all(t.p("out")).unwrap();
        let mut s = svc();
        let dest = t.p(&format!("out/Pack{}", format.extension()));
        let d = run(
            &mut s,
            OpRequest::Compress {
                sources: vec![t.p("src/a"), t.p("src/b.txt")],
                dest: dest.clone(),
                format,
            },
        );
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert_eq!(d.created, vec![dest.clone()]);
        assert_eq!(d.touched, vec![t.p("out")]);
        assert_eq!(
            d.undo,
            Some(UndoRecord::Created(vec![(
                dest.clone(),
                Ident::lstat(&dest).unwrap()
            )]))
        );
        assert!(
            d.status.title.starts_with("Compressing 2 items to “Pack"),
            "{}",
            d.status.title
        );
        // a taken name is made unique, never replaced
        let d2 = run(
            &mut s,
            OpRequest::Compress {
                sources: vec![t.p("src/b.txt")],
                dest: dest.clone(),
                format,
            },
        );
        assert_eq!(d2.state, JobState::Completed);
        assert_eq!(d2.created.len(), 1);
        assert_ne!(d2.created[0], dest);

        // several entries: extracted into a folder named after the archive
        let d = run(
            &mut s,
            OpRequest::Extract {
                archives: vec![dest.clone()],
                dest_dir: t.p("out"),
            },
        );
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert_eq!(d.created, vec![t.p("out/Pack")]);
        assert_eq!(read(&t.p("out/Pack/a/f.txt")), "hello");
        assert_eq!(read(&t.p("out/Pack/b.txt")), "bee");
        assert_eq!(
            d.undo,
            Some(UndoRecord::Created(vec![(
                t.p("out/Pack"),
                Ident::lstat(&t.p("out/Pack")).unwrap()
            )]))
        );
        assert!(
            d.status.title.starts_with("Extracting “Pack"),
            "{}",
            d.status.title
        );

        // undo removes exactly what was produced
        let uid = s.undo(d.undo.clone().unwrap());
        let d = wait_with(&mut s, uid, &[]);
        assert_eq!(d.state, JobState::Completed);
        assert!(!t.p("out/Pack").exists());
        assert!(dest.exists());
    }

    #[test]
    fn several_parts_of_an_archive_are_one() {
        let Some(format) = archive_format() else {
            return;
        };
        let t = TempDir::new("arcparts");
        write(&t.p("one.txt"), "1");
        fs::create_dir(t.p("out")).unwrap();
        let mut s = svc();
        let whole = t.p(&format!("set{}", format.extension()));
        let compress = OpRequest::Compress {
            sources: vec![t.p("one.txt")],
            dest: whole.clone(),
            format,
        };
        assert_eq!(run(&mut s, compress).state, JobState::Completed);
        let bytes = fs::read(&whole).unwrap();
        let (one, two) = bytes.split_at(bytes.len() / 2);
        let parts = [("001", one), ("002", two)].map(|(n, bytes)| {
            let part = t.p(&format!("set{}.{n}", format.extension()));
            fs::write(&part, bytes).unwrap();
            part
        });
        let d = run(
            &mut s,
            OpRequest::Extract {
                archives: parts.to_vec(),
                dest_dir: t.p("out"),
            },
        );
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        assert_eq!(d.created, vec![t.p("out/one.txt")]);
        assert_eq!((d.status.total_items, d.status.done_items), (1, 1));
        let title = format!("Extracting “{}”", display_name(&parts[0]));
        assert_eq!(d.status.title, title);
    }

    #[test]
    fn extract_reports_per_archive_errors() {
        let Some(format) = archive_format() else {
            return;
        };
        let t = TempDir::new("arcerr");
        write(&t.p("one.txt"), "1");
        let mut s = svc();
        let good = t.p(&format!("good{}", format.extension()));
        assert_eq!(
            run(
                &mut s,
                OpRequest::Compress {
                    sources: vec![t.p("one.txt")],
                    dest: good.clone(),
                    format
                }
            )
            .state,
            JobState::Completed
        );
        let bad = t.p(&format!("bad{}", format.extension()));
        write(&bad, "this is not an archive");
        fs::create_dir_all(t.p("out")).unwrap();
        let d = run(
            &mut s,
            OpRequest::Extract {
                archives: vec![bad.clone(), good.clone()],
                dest_dir: t.p("out"),
            },
        );
        assert_eq!(d.state, JobState::Partial);
        assert_eq!(d.status.errors.len(), 1);
        assert_eq!(d.status.errors[0].0, bad);
        assert_eq!(d.created, vec![t.p("out/one.txt")]);
        assert_eq!(read(&t.p("out/one.txt")), "1");
        // nothing left behind by the failed one (no temp folders)
        assert_eq!(fs::read_dir(t.p("out")).unwrap().count(), 1);
        // only failures: Failed, no undo
        let d = run(
            &mut s,
            OpRequest::Extract {
                archives: vec![bad],
                dest_dir: t.p("out"),
            },
        );
        assert!(matches!(d.state, JobState::Failed(_)), "{:?}", d.state);
        assert!(d.undo.is_none() && d.created.is_empty());
        // missing destination
        let d = run(
            &mut s,
            OpRequest::Extract {
                archives: vec![good],
                dest_dir: t.p("missing"),
            },
        );
        assert!(matches!(d.state, JobState::Failed(_)));
    }

    #[test]
    fn compress_refuses_archive_inside_source_and_changed_sources() {
        let Some(format) = archive_format() else {
            return;
        };
        let t = TempDir::new("arcself");
        write(&t.p("d/f.txt"), "x");
        let mut s = svc();
        let d = run(
            &mut s,
            OpRequest::Compress {
                sources: vec![t.p("d")],
                dest: t.p(&format!("d/self{}", format.extension())),
                format,
            },
        );
        assert!(matches!(d.state, JobState::Failed(_)), "{:?}", d.state);
        assert_eq!(fs::read_dir(t.p("d")).unwrap().count(), 1);
        // a source replaced after selection is not archived
        let ctx = egui::Context::default();
        let shared = Shared::default();
        let mut r = test_runner(&shared, &ctx);
        r.selected
            .insert(t.p("d/f.txt"), Ident::lstat(&t.p("d/f.txt")).ok());
        write(&t.p("d/g.txt"), "other");
        fs::rename(t.p("d/g.txt"), t.p("d/f.txt")).unwrap(); // a different object (no inode reuse)
        assert!(
            r.compress(
                &[t.p("d/f.txt")],
                &t.p(&format!("x{}", format.extension())),
                format
            )
            .is_none()
        );
        assert!(r.st.errors.iter().any(|(_, m)| m == CHANGED_MSG));
        assert!(r.created.is_empty() && !t.p(&format!("x{}", format.extension())).exists());
    }
}
