//! Operation service (design doc 6.8): copy, move, link, trash, delete, rename, create.
//! Requests are planned (preflight) and executed on a worker thread with per-item results.
//! State machine: Preparing → Running ⇄ AwaitingDecision → Completed / Partial / Failed / Canceled.
//! Cancel stops pending work but never erases evidence of completed work. A cross-device move
//! only deletes a source after its copy fully succeeded.

use std::path::{Path, PathBuf};

pub type JobId = u64;

#[derive(Clone, Debug, PartialEq)]
pub enum OpRequest {
    Copy { sources: Vec<PathBuf>, dest_dir: PathBuf },
    Move { sources: Vec<PathBuf>, dest_dir: PathBuf },
    /// Create symlinks in `dest_dir` pointing at the sources.
    Link { sources: Vec<PathBuf>, dest_dir: PathBuf },
    /// Copy each source next to itself as "name (copy).ext".
    Duplicate { sources: Vec<PathBuf> },
    Trash { paths: Vec<PathBuf> },
    Delete { paths: Vec<PathBuf> },
    /// (old path, new file name in the same folder). Handles swaps/cycles via temp staging
    /// and case-only renames.
    Rename { items: Vec<(PathBuf, String)> },
    CreateDir { path: PathBuf },
    CreateFile { path: PathBuf },
    FromTemplate { template: PathBuf, dest_dir: PathBuf },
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
        matches!(self, JobState::Completed | JobState::Partial | JobState::Failed(_) | JobState::Canceled)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Conflict {
    pub source: PathBuf,
    pub dest: PathBuf,
    pub source_is_dir: bool,
    pub dest_is_dir: bool,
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
    pub total_bytes: u64,
    pub done_bytes: u64,
    pub total_items: u64,
    pub done_items: u64,
    /// Item currently being processed.
    pub current: String,
    /// Per-item failures (path, message).
    pub errors: Vec<(PathBuf, String)>,
    pub skipped: Vec<PathBuf>,
}

/// Record that allows reversing a finished operation (design doc: app-level undo is optional;
/// we support rename, move, link/create, and trash-restore where possible).
#[derive(Clone, Debug, PartialEq)]
pub enum UndoRecord {
    /// (current path, original path) pairs to rename back.
    Renames(Vec<(PathBuf, PathBuf)>),
    /// (current path, original path) pairs to move back.
    Moves(Vec<(PathBuf, PathBuf)>),
    /// Paths created by the op; undo trashes them.
    Created(Vec<PathBuf>),
    /// Original paths that were trashed; undo restores them from the trash.
    Trashed(Vec<PathBuf>),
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
        undo: Option<UndoRecord>,
    },
}

pub struct OpService {
    _private: (),
}

impl OpService {
    pub fn new(ctx: egui::Context) -> OpService {
        let _ = ctx;
        OpService { _private: () }
    }

    /// Queue an operation; returns immediately. Jobs run one at a time in submission order
    /// (so a rename then a move stay ordered), with progress in `jobs()`.
    pub fn submit(&mut self, req: OpRequest) -> JobId {
        let _ = req;
        0
    }

    /// Queue the reversal of a finished operation.
    pub fn undo(&mut self, rec: UndoRecord) -> JobId {
        let _ = rec;
        0
    }

    /// Snapshot of active and recently finished jobs (finished ones linger until dismissed).
    pub fn jobs(&self) -> Vec<JobStatus> {
        Vec::new()
    }

    pub fn cancel(&self, id: JobId) {
        let _ = id;
    }

    /// Resolve the pending conflict of a job. `apply_to_all` reuses the choice for later conflicts.
    pub fn resolve(&self, id: JobId, choice: ConflictChoice, apply_to_all: bool) {
        let _ = (id, choice, apply_to_all);
    }

    /// Remove a finished job from `jobs()`.
    pub fn dismiss(&mut self, id: JobId) {
        let _ = id;
    }

    /// Drain completion events. Called once per frame.
    pub fn poll(&mut self) -> Vec<OpEvent> {
        Vec::new()
    }
}

/// Validate proposed renames before commit. Returns one entry per item: `None` = OK, or an
/// error message (empty name, contains '/', "." or "..", NUL, duplicate within the batch,
/// collides with an existing file not itself being renamed, too long (>255 bytes)).
pub fn validate_renames(items: &[(PathBuf, String)]) -> Vec<Option<String>> {
    items.iter().map(|_| None).collect()
}

/// Is `inner` equal to or inside `outer`? (Used to reject copying a folder into itself.)
pub fn is_within(inner: &Path, outer: &Path) -> bool {
    inner.starts_with(outer)
}
