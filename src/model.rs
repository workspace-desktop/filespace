//! Core data types shared by every module: filesystem entries and view enums.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EntryKind {
    Dir,
    File,
    /// Symlink whose target could not be resolved (dangling).
    BrokenLink,
    /// Sockets, fifos, devices.
    Special,
}

/// One filesystem item as seen in a listing. Cheap to clone (paths are the only heap data).
#[derive(Clone, Debug)]
pub struct Entry {
    pub path: PathBuf,
    pub name: String,
    pub kind: EntryKind,
    /// Logical size in bytes for files; `None` for directories until stats arrive.
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
    pub created: Option<SystemTime>,
    pub accessed: Option<SystemTime>,
    /// Unix permission bits (st_mode & 0o7777).
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    /// (st_dev, st_ino) — stable identity on Linux while the file exists.
    #[allow(dead_code)]
    pub dev_ino: (u64, u64),
    /// Name starts with '.'.
    pub hidden: bool,
    pub is_symlink: bool,
    pub link_target: Option<PathBuf>,
    /// For flattened/search results: path of the containing directory relative to the search root.
    pub rel_parent: Option<String>,
}

impl Entry {
    pub fn is_dir(&self) -> bool {
        self.kind == EntryKind::Dir
    }

    /// Lowercased extension without the dot ("" for none / directories).
    pub fn ext(&self) -> String {
        if self.is_dir() {
            return String::new();
        }
        ext_of(&self.name)
    }

    /// Build an entry from a path using `symlink_metadata` (+ `metadata` for link targets).
    pub fn from_path(path: &Path) -> std::io::Result<Entry> {
        use std::os::unix::fs::MetadataExt;
        let lmeta = std::fs::symlink_metadata(path)?;
        let is_symlink = lmeta.file_type().is_symlink();
        let (meta, kind) = if is_symlink {
            match std::fs::metadata(path) {
                Ok(m) => {
                    let k = kind_of(&m);
                    (m, k)
                }
                Err(_) => (lmeta.clone(), EntryKind::BrokenLink),
            }
        } else {
            let k = kind_of(&lmeta);
            (lmeta.clone(), k)
        };
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        Ok(Entry {
            hidden: is_hidden(&name, &lmeta),
            name,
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
                std::fs::read_link(path).ok()
            } else {
                None
            },
            rel_parent: None,
            path: path.to_path_buf(),
        })
    }
}

/// Whether a listing leaves this out unless it shows hidden files. That goes by the dot in front of
/// the name, but what a crash of Filespace left behind must not go unnoticed.
pub fn is_hidden(name: &str, meta: &std::fs::Metadata) -> bool {
    name.starts_with('.') && !crate::fs::ops::is_leftover(name, meta)
}

fn kind_of(m: &std::fs::Metadata) -> EntryKind {
    let ft = m.file_type();
    if ft.is_dir() {
        EntryKind::Dir
    } else if ft.is_file() {
        EntryKind::File
    } else {
        EntryKind::Special
    }
}

pub fn ext_of(name: &str) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => name[i + 1..].to_lowercase(),
        _ => String::new(),
    }
}

/// Immutable directory snapshot published by the directory service.
#[derive(Clone, Debug, Default)]
pub struct Listing {
    pub entries: Arc<Vec<Entry>>,
    pub state: ScanState,
    /// Non-fatal errors (e.g. unreadable descendants during flatten).
    pub error_count: usize,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum ScanState {
    #[default]
    Idle,
    Loading,
    /// Partial results are available; scan continues (flatten/search).
    Partial,
    Done,
    Error(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ViewMode {
    #[default]
    Details,
    /// Vertical columns of names (wrapping left-to-right).
    List,
    /// Icon / thumbnail grid.
    Grid,
    /// Inline expandable tree.
    Tree,
    /// Finder-style hierarchy, one directory per column.
    Columns,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum SortKey {
    #[default]
    Name,
    Size,
    Modified,
    Activity,
    Created,
    Type,
    Manual,
}

impl SortKey {
    /// The direction that it starts with: sizes and dates are most useful largest/newest first.
    pub fn starts_ascending(self) -> bool {
        matches!(self, Self::Name | Self::Type | Self::Manual)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum GroupBy {
    #[default]
    None,
    Type,
    Modified,
    Size,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SortSpec {
    pub key: SortKey,
    pub ascending: bool,
}

impl Default for SortSpec {
    fn default() -> Self {
        SortSpec {
            key: SortKey::Name,
            ascending: true,
        }
    }
}

/// Per-folder view preferences (also stored as folder view rules).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ViewPrefs {
    pub mode: ViewMode,
    pub sort: SortSpec,
    pub group: GroupBy,
    /// Grid icon size in points (also scales list/details row icons a bit).
    pub zoom: f32,
    #[serde(default)]
    pub free_placement: bool,
}

impl Default for ViewPrefs {
    fn default() -> Self {
        ViewPrefs {
            mode: ViewMode::Details,
            sort: SortSpec::default(),
            group: GroupBy::None,
            zoom: 96.0,
            free_placement: false,
        }
    }
}

/// Aggregate statistics for a directory (computed in background).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DirStats {
    pub bytes: u64,
    pub files: u64,
    pub dirs: u64,
    pub done: bool,
    pub errors: u64,
}

/// A mounted filesystem shown in Quick Access.
#[derive(Clone, Debug, PartialEq)]
pub struct Mount {
    pub mount_point: PathBuf,
    pub device: String,
    pub fs_type: String,
    pub label: String,
    pub total: u64,
    pub free: u64,
    pub removable: bool,
}

impl Mount {
    pub fn used_fraction(&self) -> f32 {
        if self.total == 0 {
            0.0
        } else {
            1.0 - self.free as f32 / self.total as f32
        }
    }
}
