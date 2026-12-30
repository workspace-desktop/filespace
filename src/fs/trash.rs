//! freedesktop.org Trash management: list, restore, purge and empty, plus mapping a file
//! inside a `Trash/files` folder back to its `.trashinfo` record.
//!
//! The trash folders are the home trash plus `.Trash/$UID` and `.Trash-$UID` on mounted volumes.
//! `.trashinfo` files are parsed tolerantly: a malformed record (any program can leave one) is
//! skipped instead of aborting the listing. Moving items into the trash ([`put`]) and back out
//! ([`restore_entry`]) is done with no-replace renames only: never a copy, never an overwrite,
//! and a failure leaves the item where it was.
#![allow(dead_code)]

use std::cell::RefCell;
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io::{self, ErrorKind, Read, Seek, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::ops::{is_own, open_dir};
use super::ops_ident::{Ident, MOVED, TAKEN, remove_dir_tree_while};
use chrono::{Local, NaiveDateTime, TimeZone};
use parking_lot::Mutex;

/// One item in a trash folder.
#[derive(Clone, Debug, PartialEq)]
pub struct TrashItem {
    /// Absolute path of the item's `.trashinfo` file; this is the handle used by
    /// [`restore`] and [`purge`].
    pub info_path: PathBuf,
    /// Where the item currently lives (`<trash>/files/<name>`).
    pub trashed_path: PathBuf,
    /// Display name (the original file name).
    pub name: String,
    /// Absolute path the item was deleted from.
    pub original_path: PathBuf,
    /// `DeletionDate` from the info file (local time), if present and valid.
    pub deleted_at: Option<SystemTime>,
    /// Size in bytes for files and symlinks; `None` for folders and missing items.
    pub size: Option<u64>,
    pub is_dir: bool,
    /// What was there when it was listed.
    pub found: Option<Ident>,
    /// Its `.trashinfo` file. An item that is restored and trashed again gets another one.
    pub record: Ident,
}

/// Parsed content of a `.trashinfo` file.
#[derive(Clone, Debug, PartialEq)]
pub struct TrashInfo {
    pub original_path: PathBuf,
    pub deleted_at: Option<SystemTime>,
}

/// All items in all of the user's trash folders, newest first.
pub fn list() -> Result<Vec<TrashItem>, String> {
    list_with(&mut Vec::new())
}

/// [`list`], with a message in `unknown` for each folder that may be another one, and for what can't be read.
fn list_with(unknown: &mut Vec<String>) -> Result<Vec<TrashItem>, String> {
    let mut out = items_of(record_paths(false, unknown)?, unknown);
    out.sort_by(|a, b| {
        b.deleted_at
            .cmp(&a.deleted_at)
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(out)
}

fn items_of(records: Vec<(PathBuf, PathBuf)>, unknown: &mut Vec<String>) -> Vec<TrashItem> {
    let mut out = Vec::new();
    for (folder, info) in records {
        match item_from_info(&folder, &info) {
            Ok(item) => out.extend(item),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => unknown.push(unreadable(&info, &e)),
        }
    }
    out
}

fn unreadable(path: &Path, e: &io::Error) -> String {
    let why = super::ops::io_msg(e);
    format!("“{}” could not be read: {why}", path.display())
}

/// The path of every record in the user's trash folders, and where its item came from. On a drive
/// that is mounted in several places, for each of them.
pub fn records() -> Result<Vec<(PathBuf, PathBuf)>, String> {
    Ok(record_paths(true, &mut Vec::new())?
        .into_iter()
        .filter_map(|(folder, info)| {
            let original = read_info(&folder, &info).ok()??.original_path;
            Some((info, original))
        })
        .collect())
}

/// Every trash folder with each of its `.trashinfo` files. For the rest see [`list_with`] and [`trash_folders`].
fn record_paths(
    all_paths: bool,
    unknown: &mut Vec<String>,
) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let mounts = mount_points().map_err(|e| format!("Could not read the Trash: {e}"))?;
    let mut out = Vec::new();
    for folder in trash_folders(home_trash(), &mounts, uid(), all_paths, unknown) {
        let infos = records_in(&folder, unknown).into_iter();
        out.extend(infos.map(|info| (folder.clone(), info)));
    }
    Ok(out)
}

/// The `.trashinfo` files in the trash folder `trash`.
fn records_in(trash: &Path, unknown: &mut Vec<String>) -> Vec<PathBuf> {
    let folder = trash.join("info");
    let mut unread = |e: io::Error| unknown.push(unreadable(&folder, &e));
    let all = match fs::read_dir(&folder) {
        Err(e) if e.kind() == ErrorKind::NotFound => return vec![],
        all => all.map_err(&mut unread).into_iter().flatten(),
    };
    // (one at a time, as there can be very many other files)
    let all = all.filter_map(|item| item.map_err(&mut unread).ok());
    let is_record = |info: &PathBuf| {
        // (the item of one called `...trashinfo` would be the trash folder itself)
        info.extension().is_some_and(|e| e == "trashinfo")
            && info.file_stem().is_some_and(|s| s != "." && s != "..")
    };
    all.map(|item| item.path()).filter(is_record).collect()
}

/// Restore `items` to their original locations. Nothing is ever overwritten: an item whose
/// original path is taken is left in the trash and reported. All other items are still
/// restored; the error lists what could not be restored (conflicts name the blocking path).
/// Missing parent folders are recreated.
pub fn restore(items: &[TrashItem]) -> Result<(), String> {
    let mut errors = Vec::new();
    for it in items {
        if fs::symlink_metadata(&it.original_path).is_ok() {
            errors.push(conflict_msg(it, &it.original_path));
            continue;
        }
        match restore_entry(&it.trashed_path, &it.info_path, &it.original_path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                errors.push(conflict_msg(it, &it.original_path))
            }
            Err(e) => errors.push(format!(
                "Cannot restore “{}”: {}",
                it.name,
                super::ops::io_msg(&e)
            )),
        }
    }
    summarize(errors)
}

/// Move the trashed item `trashed` back to `original` with a no-replace rename, then remove its
/// record `info`. Missing parent folders are recreated. A failure leaves nothing at `original`:
/// e.g. a trashed symlink to a folder, or an item whose original place is on another drive.
pub fn restore_entry(trashed: &Path, info: &Path, original: &Path) -> io::Result<()> {
    let Some(parent) = original.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "invalid original location",
        ));
    };
    let _busy = Busy::with(&fs::symlink_metadata(trashed)?)?;
    fs::create_dir_all(parent)?;
    match super::ops::rename_noreplace(trashed, original) {
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            return Err(io::Error::other(
                "its original location is on another drive than the Trash",
            ));
        }
        r => r?,
    }
    // the item is back; a record that cannot be removed only lingers as a stale entry
    let _ = fs::remove_file(info);
    Ok(())
}

/// Error text of [`put`] when the item's drive has no usable Trash: the item would have to be
/// copied to the Trash on another drive. The item is untouched; when it was to be moved to the
/// Trash, the UI offers to delete it permanently instead (as other file managers do).
pub const NO_TRASH_ON_DRIVE: &str = "Cannot move to Trash on this drive";

/// Move `p` into the trash: the home trash when `p` is on the same mount as the home trash,
/// otherwise the volume's `$topdir/.Trash/$UID` (if valid) or `$topdir/.Trash-$UID` (created
/// when missing). The item is moved with a no-replace rename only. Where that is impossible
/// (another file system, e.g. a btrfs subvolume, or a volume trash that cannot be created) it
/// fails with [`NO_TRASH_ON_DRIVE`]; copying the item into the home trash and deleting the
/// original could leave a half-deleted original and an orphaned copy.
pub fn put(p: &Path) -> Result<(), String> {
    let home = home_trash().ok_or("Could not find the Trash folder (no home folder)")?;
    put_with(p, &home, &mount_points().unwrap_or_default(), uid())
}

fn put_with(p: &Path, home: &Path, mounts: &[PathBuf], uid: u32) -> Result<(), String> {
    let io_msg = super::ops::io_msg;
    let abs = std::path::absolute(p).map_err(|e| io_msg(&e))?;
    let (Some(parent), Some(name)) = (abs.parent(), abs.file_name()) else {
        return Err("This item cannot be moved to the Trash".into());
    };
    // the canonical parent, as listings report it
    let parent = fs::canonicalize(parent).map_err(|e| io_msg(&e))?;
    let item = parent.join(name);
    fs::symlink_metadata(&item).map_err(|e| io_msg(&e))?;
    let home = canonical_or_parents(home);
    let top = topdir(&parent, mounts);
    let on_volume = top != topdir(&home, mounts);
    let trash = if on_volume {
        volume_trash(top, uid)?
    } else {
        home
    };
    // on a volume relative to its top folder: it may be mounted somewhere else next time
    let recorded = if on_volume {
        item.strip_prefix(top).unwrap_or(&item)
    } else {
        &item
    };
    let files = trash.join("files");
    let info = trash.join("info");
    for d in [&files, &info] {
        // private: a file from a private folder must not become readable for others here
        if let Err(e) = fs::DirBuilder::new().recursive(true).mode(0o700).create(d) {
            return Err(if on_volume {
                format!(
                    "{NO_TRASH_ON_DRIVE} (its Trash folder is not usable: {})",
                    io_msg(&e)
                )
            } else {
                format!("The Trash folder is not usable: {}", io_msg(&e))
            });
        }
    }
    let record = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        percent_encode_path(recorded),
        Local::now().format("%Y-%m-%dT%H:%M:%S")
    );
    // Names in the Trash leave room for ".10000" and ".trashinfo" within the 255 bytes of a
    // file name; the full name is in the record.
    let short = OsString::from_vec(shortened(name.as_bytes(), 239).to_vec());
    for n in 1..=10_000u32 {
        let mut stored = short.clone();
        if n > 1 {
            stored.push(format!(".{n}"));
        }
        let mut info_name = stored.clone();
        info_name.push(".trashinfo");
        let info_path = info.join(info_name);
        // the record is created exclusively first: it reserves the name in the trash
        let mut f = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&info_path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("The Trash could not be written: {}", io_msg(&e))),
        };
        let done = f.write_all(record.as_bytes());
        if let Err(e) = done.and_then(|()| super::ops_ident::written(&f)) {
            let drive = super::ops_ident::Drive::of(&info);
            let _ = super::ops::remove_unfinished(&info_path, f, drive);
            return Err(format!("The Trash could not be written: {}", io_msg(&e)));
        }
        drop(f);
        let stored = files.join(&stored);
        match super::ops::rename_noreplace(&item, &stored) {
            Ok(()) => return Ok(()),
            Err(e) => {
                // (it can be there all the same, if only the answer of a server got lost: then it
                // needs its record)
                let there = super::ops_ident::look_anew(&stored);
                let is_free = there.is_err_and(|e| e.kind() == ErrorKind::NotFound);
                if is_free || e.kind() == ErrorKind::AlreadyExists {
                    let _ = fs::remove_file(&info_path);
                }
                if e.kind() == ErrorKind::AlreadyExists {
                    continue;
                }
                match e.raw_os_error() {
                    Some(libc::EXDEV) => {
                        return Err(format!(
                            "{NO_TRASH_ON_DRIVE} (it is on another file system than the Trash)"
                        ));
                    }
                    _ => return Err(io_msg(&e)),
                }
            }
        }
    }
    Err("Could not find a free name in the Trash".into())
}

/// At most `max` bytes of `name`, without half a character at the end: some drives refuse those.
fn shortened(name: &[u8], max: usize) -> &[u8] {
    if name.len() <= max {
        return name;
    }
    // (a character has up to four bytes, and all but the first look like this)
    let inside = |i: &usize| name[*i] & 0xC0 == 0x80;
    let end = (max.saturating_sub(3)..=max).rev().find(|i| !inside(i));
    &name[..end.unwrap_or(max)]
}

/// Whether [`put`] can be expected to work for `p`: asked before something is replaced, so the
/// user can be told when the old item would be gone for good. Leaves nothing changed.
pub fn can_put(p: &Path) -> bool {
    home_trash()
        .is_some_and(|home| can_put_with(p, &home, &mount_points().unwrap_or_default(), uid()))
}

fn can_put_with(p: &Path, home: &Path, mounts: &[PathBuf], uid: u32) -> bool {
    let Some(parent) = std::path::absolute(p)
        .ok()
        .and_then(|p| fs::canonicalize(p.parent()?).ok())
    else {
        return false;
    };
    let home = canonical_or_parents(home);
    let top = topdir(&parent, mounts);
    let Ok(dev) = fs::metadata(&parent).map(|m| m.dev()) else {
        return false;
    };
    // (it says that everyone may write to its topmost folder, but nothing can be made there)
    if super::ops_ident::fuse_kind(&parent).as_deref() == Some("fuse.gvfsd-fuse") {
        return false;
    }
    // the folder itself, or the closest one above it (where it would be created)
    let usable = |trash: &Path| {
        ["files", "info"].iter().all(|sub| {
            trash
                .join(sub)
                .ancestors()
                .find_map(|a| fs::metadata(a).ok().map(|m| (a, m)))
                .is_some_and(|(a, m)| m.is_dir() && m.dev() == dev && writable(a))
        })
    };
    if top == topdir(&home, mounts) {
        return usable(&home);
    }
    match existing_volume_trash(top, uid) {
        Ok(Some(t)) => return usable(&t),
        Ok(None) => {}
        Err(_) => return false,
    }
    // where `volume_trash` would create it (not where something that isn't ours is in the way)
    let own = top.join(format!(".Trash-{uid}"));
    shared_trash(top)
        .map(|admin| admin.join(uid.to_string()))
        .into_iter()
        .chain([own])
        .any(|t| fs::symlink_metadata(&t).is_err() && usable(&t))
}

/// May this user create entries in the folder `p`?
pub(super) fn writable(p: &Path) -> bool {
    let Ok(c) = super::ops_ident::cpath(p) else {
        return false;
    };
    // SAFETY: `c` is a valid NUL-terminated string that outlives the call.
    unsafe { libc::access(c.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

/// The `.Trash` an administrator set up for all users of the volume mounted at `topdir`: it must
/// be a real folder (not a symlink) with the sticky bit.
fn shared_trash(topdir: &Path) -> Option<PathBuf> {
    let admin = topdir.join(".Trash");
    fs::symlink_metadata(&admin)
        .is_ok_and(|m| m.is_dir() && m.permissions().mode() & 0o1000 != 0)
        .then_some(admin)
}

/// The trash folder of the volume mounted at `topdir`.
fn existing_volume_trash(topdir: &Path, uid: u32) -> Result<Option<PathBuf>, String> {
    volume_trashes(topdir, uid).next().transpose()
}

/// [`is_own`] for the trash folder `trash`. Once it is known to be the user's, it is also found when
/// its drive is full, where that can't be found out again.
fn is_ours(trash: &Path, uid: u32) -> io::Result<bool> {
    static KNOWN: Mutex<Vec<(u64, u64, u32, u32)>> = Mutex::new(Vec::new());
    let Ok(dir) = open_dir(trash) else {
        return Ok(false);
    };
    let m = dir.metadata()?;
    let this = (m.dev(), m.ino(), m.uid(), uid);
    let own = is_own(&dir, uid);
    let mut known = KNOWN.lock();
    let is_known = known.contains(&this);
    if matches!(own, Ok(true)) && !is_known {
        known.push(this);
    }
    own.or_else(|e| if is_known { Ok(true) } else { Err(e) })
}

/// The user's trash folders on the volume mounted at `topdir`, the one to use first. Each must be
/// a real folder of the user ([`is_own`]; another user could have planted it, e.g. as a symlink to a
/// folder they can read), and so must `files` and `info` in it be real ones: Empty Trash deletes
/// what is in there, wherever a link leads. [`volume_trash`] must not create one that isn't found
/// here: Undo and Empty Trash look here too. `Err` for one that may be the user's or not.
fn volume_trashes(topdir: &Path, uid: u32) -> impl Iterator<Item = Result<PathBuf, String>> {
    shared_trash(topdir)
        .map(|admin| admin.join(uid.to_string()))
        .into_iter()
        .chain([topdir.join(format!(".Trash-{uid}"))])
        .filter_map(move |trash| {
            let inside = |d| match fs::symlink_metadata(trash.join(d)) {
                Ok(m) => m.is_dir(),
                Err(e) => e.kind() == ErrorKind::NotFound,
            };
            if !inside("files") || !inside("info") {
                return None;
            }
            match is_ours(&trash, uid) {
                Ok(ours) => ours.then_some(Ok(trash)),
                Err(e) => Some(Err(format!(
                    "The Trash folder “{}” could not be checked: {}",
                    trash.display(),
                    super::ops::io_msg(&e)
                ))),
            }
        })
}

/// [`existing_volume_trash`], created when missing: in the shared `.Trash` if there is one (the
/// volume's top folder is often not writable then), else as `.Trash-$UID`.
fn volume_trash(topdir: &Path, uid: u32) -> Result<PathBuf, String> {
    if let Some(t) = existing_volume_trash(topdir, uid)? {
        return Ok(t);
    }
    // What is put into it can be what fills the drive: so it is found out before that whether it is
    // the user's ([`is_ours`]).
    let create = |new: &Path| -> io::Result<()> {
        fs::DirBuilder::new().mode(0o700).create(new)?;
        let ours = is_ours(new, uid);
        if !matches!(ours, Ok(true)) {
            let _ = fs::remove_dir(new);
        }
        ours?
            .then_some(())
            .ok_or_else(|| ErrorKind::PermissionDenied.into())
    };
    let is_there =
        |t: &Path| existing_volume_trash(topdir, uid).is_ok_and(|now| now.as_deref() == Some(t));
    if let Some(mine) = shared_trash(topdir).map(|admin| admin.join(uid.to_string())) {
        // (or another program created it in the meantime)
        if create(&mine).is_ok() || is_there(&mine) {
            return Ok(mine);
        }
    }
    let own = topdir.join(format!(".Trash-{uid}"));
    let unusable = |why: String| Err(format!("{NO_TRASH_ON_DRIVE} ({why})"));
    match create(&own) {
        Ok(()) => Ok(own),
        // (another program created it in the meantime)
        Err(e) if e.kind() == ErrorKind::AlreadyExists && is_there(&own) => Ok(own),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            unusable(format!("“{}” is not a folder of yours", own.display()))
        }
        Err(e) => unusable(format!(
            "its Trash folder could not be created: {}",
            super::ops::io_msg(&e)
        )),
    }
}

/// Mount points from the mount table, longest first.
pub(super) fn mount_points() -> io::Result<Vec<PathBuf>> {
    let text = fs::read("/proc/mounts").or_else(|_| fs::read("/etc/mtab"))?;
    let mut v: Vec<PathBuf> = text
        .split(|&b| b == b'\n')
        .filter_map(|line| {
            line.split(|b| b.is_ascii_whitespace())
                .filter(|f| !f.is_empty())
                .nth(1)
        })
        .map(|dir| PathBuf::from(OsString::from_vec(unescape_octal(dir))))
        .collect();
    // (scripts/file-safety-test.sh must not touch the real drives)
    #[cfg(test)]
    if let Some(root) = std::env::var_os("FILESPACE_FILE_TEST") {
        v.retain(|dir| dir.starts_with(&root));
    }
    v.sort_by_key(|p| std::cmp::Reverse(p.as_os_str().len()));
    Ok(v)
}

/// The mount point (from `mounts`, longest first) that contains `p`.
fn topdir<'a>(p: &Path, mounts: &'a [PathBuf]) -> &'a Path {
    mounts
        .iter()
        .map(PathBuf::as_path)
        .find(|m| p.starts_with(m))
        .unwrap_or(Path::new("/"))
}

/// Decode the mount table's `\NNN` octal escapes (space, tab, newline, backslash).
fn unescape_octal(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'\\'
            && i + 3 < s.len()
            && s[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let v = (s[i + 1] - b'0') as u32 * 64
                + (s[i + 2] - b'0') as u32 * 8
                + (s[i + 3] - b'0') as u32;
            if v <= 255 {
                out.push(v as u8);
                i += 4;
                continue;
            }
        }
        out.push(s[i]);
        i += 1;
    }
    out
}

/// `p` canonicalized, or its longest existing ancestor canonicalized plus the rest.
fn canonical_or_parents(p: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut cur = p;
    loop {
        if let Ok(c) = fs::canonicalize(cur) {
            return rest
                .iter()
                .rev()
                .fold(c, |acc: PathBuf, n: &&std::ffi::OsStr| acc.join(n));
        }
        match (cur.file_name(), cur.parent()) {
            (Some(n), Some(par)) => {
                rest.push(n);
                cur = par;
            }
            _ => return p.to_path_buf(),
        }
    }
}

/// `Path=` value of a `.trashinfo`: each name percent-encoded (all but `A-Za-z0-9-._~`).
fn percent_encode_path(p: &Path) -> String {
    let mut out = String::new();
    for c in p.components() {
        if let Component::Normal(n) = c {
            if !out.is_empty() || p.is_absolute() {
                out.push('/');
            }
            for &b in n.as_bytes() {
                if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                    out.push(b as char);
                } else {
                    out.push_str(&format!("%{b:02X}"));
                }
            }
        }
    }
    if out.is_empty() { "/".into() } else { out }
}

/// All that Empty Trash deletes, with a message for each folder that may be another one, and for what can't be read.
pub type Contents = Result<(Vec<TrashItem>, Vec<String>), String>;

pub fn contents() -> Contents {
    let mut unknown = Vec::new();
    list_with(&mut unknown).map(|items| (items, unknown))
}

/// An item that is deleted or restored right now. If a folder went back to its old place meanwhile, whoever deletes it
/// would go on there: an open folder stays the same one.
struct Busy((u64, u64));

static BUSY: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

impl Busy {
    fn with(item: &fs::Metadata) -> io::Result<Busy> {
        let this = (item.dev(), item.ino());
        let mut all = BUSY.lock();
        if all.contains(&this) {
            return Err(io::Error::other(
                "it is being deleted or restored right now",
            ));
        }
        all.push(this);
        Ok(Busy(this))
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        BUSY.lock().retain(|other| *other != self.0);
    }
}

/// Permanently delete `item` (its file or folder and its `.trashinfo` record), if both are still what was listed. `gone`
/// is told of everything in a folder that has been deleted. Once `go_on` says no, the rest of a folder stays, and it is
/// an error.
pub fn purge(
    item: &TrashItem,
    gone: &dyn Fn(&fs::Metadata),
    go_on: &dyn Fn() -> bool,
) -> io::Result<()> {
    let look = |path: &Path| match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        found => found.map(Some),
    };
    let (path, info) = (&item.trashed_path, &item.info_path);
    let infos = info.parent().ok_or(ErrorKind::InvalidInput)?;
    let folder = infos.parent().ok_or(ErrorKind::InvalidInput)?;
    let is_record = || Ok::<_, io::Error>(look(info)?.is_some_and(|m| item.record.unchanged(&m)));
    // (some drives only know the second in which it was written)
    let is_its = |file: &fs::File| {
        if !item.record.unchanged(&file.metadata()?) || !is_record()? {
            return Ok(false);
        }
        let says = read_open_info(folder, file)?.map(|now| (now.original_path, now.deleted_at));
        Ok::<_, io::Error>(says == Some((item.original_path.clone(), item.deleted_at)))
    };
    // As long as it is open, no other file gets its number.
    let open_record = || match open_info(info) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Ok(Some(file)) if is_its(&file)? => Ok(Some(file)),
        result => result.map(|_| None),
    };
    // (without its drive, nothing can be found)
    let is_here = || match look(infos)? {
        None => Err(io::Error::other("Its Trash isn't there any more")),
        Some(_) => Ok(()),
    };
    let is_it = |now: &fs::Metadata| item.found.is_some_and(|listed| listed.unchanged(now));
    let record = if let Some(now) = look(path)? {
        let _busy = Busy::with(&now)?;
        let record = match is_it(&now) {
            true => open_record()?,
            false => None,
        };
        let Some(record) = record else {
            return Err(io::Error::other(TAKEN));
        };
        // (other programs can restore it, too, and even trash it again: then it has another record)
        let lost = RefCell::new(None);
        let is_there = || match look(path)? {
            Some(now) if is_it(&now) && is_record()? => Ok(()),
            _ => is_here().and(Err(io::Error::other(MOVED))),
        };
        let go_on = || {
            // (not every step ends all of it)
            if lost.borrow().is_some() || !go_on() {
                return false;
            }
            is_there().map_err(|e| lost.replace(Some(e))).is_ok()
        };
        #[cfg(test)]
        super::ops::tests::before_purge(info, "item", &false.into());
        let deleted = if now.is_dir() {
            remove_dir_tree_while(path, (now.dev(), now.ino()), gone, &go_on)
        } else if go_on() {
            fs::remove_file(path)
        } else {
            Err(ErrorKind::Interrupted.into())
        };
        match lost.take().map_or(deleted, Err) {
            // (it can also be something in it that was not found)
            Err(e) if e.kind() == ErrorKind::NotFound && look(path)?.is_none() => is_here()?,
            result => result?,
        }
        Ok(Some(record))
    } else {
        is_here()?;
        open_record()
    };
    #[cfg(test)]
    super::ops::tests::before_purge(info, "record", &false.into());
    // (once an item is gone, another one can get its name)
    let removed = record.and_then(|record| match record {
        Some(file) if is_its(&file)? => {
            if look(path)?.is_some() {
                return Err(io::Error::other(TAKEN));
            }
            // (a drive on a network would keep an open file, under another name)
            drop(file);
            fs::remove_file(info)
        }
        _ => Err(ErrorKind::NotFound.into()),
    });
    let removed = match removed {
        Err(e) if e.kind() == ErrorKind::NotFound => is_here(),
        removed => removed,
    };
    removed.map_err(|e| {
        io::Error::other(format!(
            "It is deleted, but its record in the Trash is not: {}",
            super::ops::io_msg(&e)
        ))
    })
}

/// Is `path` the `files` folder of a trash: `$XDG_DATA_HOME/Trash/files`,
/// `<mount>/.Trash-$UID/files` or `<mount>/.Trash/$UID/files`? (Lexical check.)
pub fn is_trash_dir(path: &Path) -> bool {
    is_trash_dir_with(path, home_trash().as_deref(), uid())
}

/// Map a top-level entry of a trash `files` folder back to its trash record (original
/// location, deletion date). `None` for anything else, including entries nested deeper
/// inside a trashed folder, or when the `.trashinfo` file is missing or invalid.
pub fn item_for_trashed_path(path: &Path) -> Option<TrashItem> {
    let files = path.parent()?;
    if !is_trash_dir(files) {
        return None;
    }
    let trash_root = files.parent()?;
    let mut info_name = path.file_name()?.to_os_string();
    info_name.push(".trashinfo");
    let item = item_from_info(trash_root, &trash_root.join("info").join(info_name));
    item.ok().flatten()
}

/// Parse `.trashinfo` content. Relative `Path=` values are resolved against `topdir` (the
/// mount point of the volume holding the trash); without one they are rejected.
pub fn parse_trashinfo(text: &str, topdir: Option<&Path>) -> Option<TrashInfo> {
    let mut in_group = false;
    let mut path = None;
    let mut date = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            in_group = line == "[Trash Info]";
            continue;
        }
        if !in_group {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        match k.trim() {
            "Path" if path.is_none() => path = Some(v.trim().to_string()),
            "DeletionDate" if date.is_none() => date = Some(v.trim().to_string()),
            _ => {}
        }
    }
    let raw = PathBuf::from(OsString::from_vec(percent_decode(&path?)));
    let original_path = if raw.is_absolute() {
        raw
    } else {
        topdir?.join(raw)
    };
    // must name an item (not "/" or "..")
    if !matches!(
        original_path.components().next_back(),
        Some(Component::Normal(_))
    ) {
        return None;
    }
    Some(TrashInfo {
        original_path,
        deleted_at: date.as_deref().and_then(parse_deletion_date),
    })
}

/// Decode `%XX` escapes; malformed escapes are kept literally.
pub fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push(h << 4 | l);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Internals

fn hex(c: u8) -> Option<u8> {
    (c as char).to_digit(16).map(|d| d as u8)
}

/// `YYYY-MM-DDThh:mm:ss` in local time (fractional seconds tolerated).
fn parse_deletion_date(s: &str) -> Option<SystemTime> {
    let naive = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f").ok()?;
    let t = Local.from_local_datetime(&naive).earliest()?;
    let secs = t.timestamp();
    let nanos = t.timestamp_subsec_nanos();
    if secs >= 0 {
        Some(UNIX_EPOCH + Duration::new(secs as u64, nanos))
    } else {
        UNIX_EPOCH
            .checked_sub(Duration::from_secs(secs.unsigned_abs()))
            .map(|t| t + Duration::from_nanos(nanos as u64))
    }
}

pub(super) fn uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

fn home_trash() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("Trash"))
}

fn is_trash_dir_with(path: &Path, home_trash: Option<&Path>, uid: u32) -> bool {
    let path: PathBuf = path.components().collect(); // drops trailing slashes and "." parts
    if path.file_name().is_none_or(|n| n != "files") {
        return false;
    }
    let Some(root) = path.parent() else {
        return false;
    };
    if home_trash.is_some_and(|h| h.components().eq(root.components())) {
        return true;
    }
    let Some(name) = root.file_name() else {
        return false;
    };
    if name.as_bytes() == format!(".Trash-{uid}").as_bytes() {
        return true;
    }
    name.as_bytes() == uid.to_string().as_bytes()
        && root
            .parent()
            .and_then(|p| p.file_name())
            .is_some_and(|n| n == ".Trash")
}

/// The volume top directory for a trash folder (for relative `Path=` values).
fn topdir_of(trash_root: &Path) -> Option<&Path> {
    let name = trash_root.file_name()?.to_string_lossy();
    if name.starts_with(".Trash-") {
        return trash_root.parent();
    }
    let parent = trash_root.parent()?;
    if parent.file_name().is_some_and(|n| n == ".Trash") {
        return parent.parent();
    }
    None
}

fn read_info(trash_root: &Path, info_path: &Path) -> io::Result<Option<TrashInfo>> {
    match open_info(info_path)? {
        Some(file) => read_open_info(trash_root, &file),
        None => Ok(None),
    }
}

/// The open file at `info_path`, if it is one.
fn open_info(info_path: &Path) -> io::Result<Option<fs::File>> {
    // (reading a pipe somebody has put there would never end)
    let file = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(info_path);
    let file = match file {
        // (a link, or a socket)
        Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENXIO)) => return Ok(None),
        file => file?,
    };
    Ok(file.metadata()?.is_file().then_some(file))
}

/// [`read_info`] of an open file, always from its start.
fn read_open_info(trash_root: &Path, mut file: &fs::File) -> io::Result<Option<TrashInfo>> {
    file.rewind()?;
    // (a path takes some kilobytes at most)
    const MOST: usize = 1 << 16;
    let mut text = Vec::new();
    file.take(MOST as u64 + 1).read_to_end(&mut text)?;
    if text.len() > MOST {
        // (the last line can be a part of a path, which would be another one)
        let end = text.iter().rposition(|c| *c == b'\n');
        text.truncate(end.unwrap_or(0));
    }
    let text = String::from_utf8_lossy(&text);
    Ok(parse_trashinfo(&text, topdir_of(trash_root)))
}

fn item_from_info(trash_root: &Path, info_path: &Path) -> io::Result<Option<TrashItem>> {
    // (first, so that one that comes in its place meanwhile is another one)
    let record = Ident::lstat(info_path)?;
    let Some(info) = read_info(trash_root, info_path)? else {
        return Ok(None);
    };
    let Some(stem) = info_path.file_stem() else {
        return Ok(None);
    };
    let trashed_path = trash_root.join("files").join(stem);
    let meta = fs::symlink_metadata(&trashed_path).ok();
    let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
    let size = meta.as_ref().filter(|m| !m.is_dir()).map(|m| m.len());
    let name = info
        .original_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(Some(TrashItem {
        info_path: info_path.to_path_buf(),
        trashed_path,
        name,
        original_path: info.original_path,
        deleted_at: info.deleted_at,
        size,
        is_dir,
        found: meta.as_ref().map(Ident::of),
        record,
    }))
}

/// All of the user's trash folders. One that is reachable through several mounts (a bind mount)
/// is listed once, or with `all_paths` under each of its paths. `unknown` gets a message for each
/// folder that may be another one.
fn trash_folders(
    home: Option<PathBuf>,
    mounts: &[PathBuf],
    uid: u32,
    all_paths: bool,
    unknown: &mut Vec<String>,
) -> Vec<PathBuf> {
    let (mut paths, mut folders) = (HashSet::new(), HashSet::new());
    home.into_iter()
        .map(Ok)
        .chain(mounts.iter().flat_map(|top| volume_trashes(top, uid)))
        .filter_map(|t| t.map_err(|why| unknown.push(why)).ok())
        .filter(|t| {
            fs::metadata(t).is_ok_and(|m| {
                let new = folders.insert((m.dev(), m.ino()));
                // (mounts can also be stacked in one place)
                m.is_dir() && paths.insert(t.clone()) && (new || all_paths)
            })
        })
        .collect()
}

fn conflict_msg(it: &TrashItem, blocking: &Path) -> String {
    format!(
        "Cannot restore “{}”: “{}” already exists",
        it.name,
        blocking.display()
    )
}

fn summarize(errors: Vec<String>) -> Result<(), String> {
    match errors.len() {
        0 => Ok(()),
        1 => Err(errors.into_iter().next().unwrap()),
        n => Err(format!("{} (and {} more)", errors[0], n - 1)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Datelike};

    fn tmpdir(tag: &str) -> PathBuf {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d =
            std::env::temp_dir().join(format!("filespace-trash-{tag}-{}-{n}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn local_string(t: SystemTime) -> String {
        DateTime::<Local>::from(t)
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string()
    }

    #[test]
    fn decode() {
        assert_eq!(percent_decode("/a%20b/%C3%BC"), "/a b/ü".as_bytes());
        assert_eq!(percent_decode("100%"), b"100%");
        assert_eq!(percent_decode("%zz%4"), b"%zz%4");
        assert_eq!(percent_decode("%ff"), b"\xff");
        assert_eq!(percent_decode("%41%"), b"A%");
    }

    #[test]
    fn parse_info() {
        let text = "[Trash Info]\nPath=/home/u/My%20Docs/r%C3%A9sum%C3%A9.pdf\nDeletionDate=2024-03-05T14:07:09\n";
        let info = parse_trashinfo(text, None).unwrap();
        assert_eq!(info.original_path, Path::new("/home/u/My Docs/résumé.pdf"));
        let t = info.deleted_at.unwrap();
        assert_eq!(local_string(t), "2024-03-05T14:07:09");
        assert_eq!(DateTime::<Local>::from(t).year(), 2024);

        // tolerant: comments, blank lines, other groups, missing/invalid date, CRLF
        let text = "# c\n\n[Other]\nPath=/wrong\n[Trash Info]\r\nPath = /x/y\r\nDeletionDate=garbage\r\n\n";
        let info = parse_trashinfo(text, None).unwrap();
        assert_eq!(info.original_path, Path::new("/x/y"));
        assert_eq!(info.deleted_at, None);

        // relative paths need a topdir
        let text = "[Trash Info]\nPath=photos/a.jpg\n";
        assert_eq!(parse_trashinfo(text, None), None);
        assert_eq!(
            parse_trashinfo(text, Some(Path::new("/media/usb")))
                .unwrap()
                .original_path,
            Path::new("/media/usb/photos/a.jpg")
        );

        assert_eq!(
            parse_trashinfo("[Trash Info]\nDeletionDate=2024-01-01T00:00:00\n", None),
            None
        );
        assert_eq!(parse_trashinfo("Path=/a\n", None), None);
        assert_eq!(parse_trashinfo("[Trash Info]\nPath=/\n", None), None);
        assert_eq!(parse_trashinfo("[Trash Info]\nPath=/a/..\n", None), None);
    }

    #[test]
    fn trash_dir_detection() {
        let home = Path::new("/home/u/.local/share/Trash");
        let f = |p: &str| is_trash_dir_with(Path::new(p), Some(home), 1000);
        assert!(f("/home/u/.local/share/Trash/files"));
        assert!(f("/home/u/.local/share/Trash/files/"));
        assert!(f("/media/usb/.Trash-1000/files"));
        assert!(f("/media/usb/.Trash/1000/files"));
        assert!(f("/.Trash-1000/files"));
        assert!(!f("/home/u/.local/share/Trash"));
        assert!(!f("/home/u/.local/share/Trash/info"));
        assert!(!f("/home/u/.local/share/Trash/files/sub"));
        assert!(!f("/media/usb/.Trash-1001/files"));
        assert!(!f("/media/usb/.Trash/1001/files"));
        assert!(!f("/media/usb/Trash/1000/files"));
        assert!(!f("/media/usb/1000/files"));
        assert!(!f("/files"));
        assert!(!f("files"));
        assert!(is_trash_dir(&home_trash().unwrap().join("files")));
    }

    #[test]
    fn topdirs() {
        assert_eq!(
            topdir_of(Path::new("/m/.Trash-1000")),
            Some(Path::new("/m"))
        );
        assert_eq!(
            topdir_of(Path::new("/m/.Trash/1000")),
            Some(Path::new("/m"))
        );
        assert_eq!(topdir_of(Path::new("/home/u/.local/share/Trash")), None);
    }

    #[test]
    fn folders_and_damaged_records() {
        let t = tmpdir("records");
        let (home, usb) = (t.join("home/Trash"), t.join("usb"));
        let own = usb.join(format!(".Trash-{}", uid()));
        let shared = usb.join(".Trash").join(uid().to_string());
        for d in [&home, &own, &shared] {
            fs::create_dir_all(d.join("info")).unwrap();
        }
        let alias = t.join("the same drive");
        std::os::unix::fs::symlink(&usb, &alias).unwrap();
        let mounts = [usb.clone(), t.join("gone"), alias.clone(), usb.clone()];
        let folders = || trash_folders(Some(home.clone()), &mounts, uid(), false, &mut vec![]);
        // a shared folder without the sticky bit is not trusted
        assert_eq!(folders(), [home.clone(), own.clone()]);
        fs::set_permissions(usb.join(".Trash"), fs::Permissions::from_mode(0o1777)).unwrap();
        assert_eq!(folders(), [home.clone(), shared.clone(), own.clone()]);
        // a link that somebody put in the place of the trashed files leads to other files
        std::os::unix::fs::symlink(&t, shared.join("files")).unwrap();
        assert_eq!(folders(), [home.clone(), own.clone()]);
        fs::remove_file(shared.join("files")).unwrap();
        // Undo looks for the path that an item was moved from, which can be any of them.
        let all = trash_folders(None, &mounts, uid(), true, &mut vec![]);
        let tops: Vec<_> = all.iter().map(|trash| topdir_of(trash).unwrap()).collect();
        assert_eq!(tops, [&usb, &usb, &alias, &alias]);

        // records other programs damaged or were still writing
        for (i, text) in [
            "",
            "[Trash Info]",
            "[Trash Info]\nPath",
            "[Trash Info]\nPath=/\n",
        ]
        .iter()
        .enumerate()
        {
            let info = own.join(format!("info/{i}.trashinfo"));
            fs::write(&info, text).unwrap();
            assert_eq!(read_info(&own, &info).unwrap(), None, "{text:?}");
        }
        let info = own.join("info/good.trashinfo");
        for rest in ["", "\nDeletionDa"] {
            fs::write(&info, format!("[Trash Info]\nPath=a{rest}")).unwrap();
            assert_eq!(
                read_info(&own, &info).unwrap().unwrap().original_path,
                usb.join("a")
            );
        }
        // nor does something that isn't a file hold anything up, or one that is larger than the memory
        let file = fs::File::options().write(true).open(&info).unwrap();
        file.set_len(1 << 40).unwrap();
        assert_eq!(
            read_info(&own, &info).unwrap().unwrap().original_path,
            usb.join("a")
        );
        // the last path of a long one is whole, or it doesn't count
        for (more, found) in [(0, None), (6, Some("b"))] {
            let start = "[Trash Info]\n";
            let path = "Path=b\n";
            let length = (1 << 16) - start.len() - path.len() + 1;
            let comment = "#".repeat(length - more) + "\n";
            fs::write(&info, format!("{start}{comment}Path=b%2Fc\nX=y")).unwrap();
            let read = read_info(&own, &info)
                .unwrap()
                .map(|info| info.original_path);
            assert_eq!(read, found.map(|name| usb.join(name).join("c")), "{more}");
        }
        let pipe = own.join("info/pipe.trashinfo");
        let name = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid C string.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let link = own.join("info/link.trashinfo");
        std::os::unix::fs::symlink(&info, &link).unwrap();
        for other in [&pipe, &link, &own.join("info")] {
            assert_eq!(read_info(&own, other).unwrap(), None, "{}", other.display());
        }
        // Empty Trash has to say which ones it doesn't know, but not those that are gone meanwhile.
        fs::set_permissions(&info, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&info).is_ok() {
            return eprintln!("skipped: root can read everything");
        }
        let mut unknown = vec![];
        let records = [&info, &link, &own.join("info/gone.trashinfo")];
        let records = records.map(|info| (own.clone(), info.clone())).to_vec();
        assert_eq!(items_of(records, &mut unknown), []);
        let infos = own.join("info");
        let mode = |mode| fs::set_permissions(&infos, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o000);
        assert!(records_in(&own, &mut unknown).is_empty());
        mode(0o700);
        let told = [&info, &infos].map(|path| {
            let path = path.display();
            format!("“{path}” could not be read: Permission denied")
        });
        assert_eq!(unknown, told);
        fs::remove_dir_all(&t).unwrap();
    }

    /// On some drives, all that the user makes belongs to somebody else: to "nobody" on a server
    /// that knows only one user, or to root on a stick that was mounted without `uid=`.
    #[test]
    fn a_drive_where_everything_has_another_owner() {
        let t = fs::canonicalize(tmpdir("owners")).unwrap();
        let home = t.join("home/Trash");
        // (the user in this test has another number than all they make)
        let me = uid() + 1;
        for shared in [false, true] {
            let vol = t.join(format!("vol {shared}"));
            let trash = if shared {
                fs::create_dir_all(vol.join(".Trash")).unwrap();
                let mode = fs::Permissions::from_mode(0o1777);
                fs::set_permissions(vol.join(".Trash"), mode).unwrap();
                vol.join(format!(".Trash/{me}"))
            } else {
                fs::create_dir(&vol).unwrap();
                vol.join(format!(".Trash-{me}"))
            };
            let mounts = [vol.clone(), PathBuf::from("/")];
            let folders =
                |unknown: &mut Vec<String>| trash_folders(None, &mounts, me, false, unknown);
            let full = |now: bool| {
                let mut all = super::super::ops::FULL.lock();
                all.retain(|dir| *dir != trash);
                all.extend(now.then(|| trash.clone()));
            };
            // nothing is put into a new one that would not be found again
            if !shared {
                fs::write(vol.join("a"), "a").unwrap();
                full(true);
                put_with(&vol.join("a"), &home, &mounts, me).unwrap_err();
                assert!(vol.join("a").exists() && !trash.exists());
                full(false);
            }
            // the second one finds the folder that the first one has made
            for name in ["a", "b"] {
                fs::write(vol.join(name), name).unwrap();
                assert!(can_put_with(&vol.join(name), &home, &mounts, me));
                put_with(&vol.join(name), &home, &mounts, me).unwrap();
                assert_eq!(
                    fs::read_to_string(trash.join("files").join(name)).unwrap(),
                    name
                );
                // (also if that has filled the drive)
                full(true);
                assert_eq!(folders(&mut vec![]), std::slice::from_ref(&trash));
                full(false);
            }
            // so do Undo and Empty Trash
            assert_eq!(folders(&mut vec![]), std::slice::from_ref(&trash));
            // and what tells who the owner is doesn't stay there
            assert_eq!(fs::read_dir(&trash).unwrap().count(), 2);
            // Where it can't be told, the folder may be somebody else's.
            fs::set_permissions(&trash, fs::Permissions::from_mode(0o500)).unwrap();
            assert!(uid() == 0 || folders(&mut vec![]).is_empty());
            fs::set_permissions(&trash, fs::Permissions::from_mode(0o700)).unwrap();
            // On a full drive it can't be told either: this one is known to be the user's.
            let mut unknown = vec![];
            full(true);
            assert_eq!(folders(&mut unknown), std::slice::from_ref(&trash));
            assert!(unknown.is_empty());
            // (one that isn't known is told, and not used)
            fs::rename(&trash, vol.join("before")).unwrap();
            fs::create_dir(&trash).unwrap();
            assert!(folders(&mut unknown).is_empty());
            assert!(unknown[0].contains("No space left"), "{unknown:?}");
            fs::write(vol.join("c"), "c").unwrap();
            assert!(!can_put_with(&vol.join("c"), &home, &mounts, me));
            let error = put_with(&vol.join("c"), &home, &mounts, me).unwrap_err();
            assert!(!error.contains(NO_TRASH_ON_DRIVE), "{error}");
            assert!(vol.join("c").exists());
        }
        fs::remove_dir_all(&t).unwrap();
    }

    /// Builds a fake volume trash (`<tmp>/.Trash-$UID`) and exercises lookup, purge and the
    /// restore conflict check without touching the real trash.
    #[test]
    fn trashed_path_lookup_and_purge() {
        let vol = tmpdir("vol");
        let root = vol.join(format!(".Trash-{}", uid()));
        fs::create_dir_all(root.join("files")).unwrap();
        fs::create_dir_all(root.join("info")).unwrap();
        fs::write(root.join("files/a b.txt"), "hello").unwrap();
        fs::write(
            root.join("info/a b.txt.trashinfo"),
            "[Trash Info]\nPath=docs/a%20b.txt\nDeletionDate=2023-12-31T23:59:58\n",
        )
        .unwrap();
        // (these are not about an item in there, but about the folders)
        for odd in ["..", "."] {
            let info = root.join(format!("info/{odd}.trashinfo"));
            fs::write(info, "[Trash Info]\nPath=x\n").unwrap();
        }
        let mut unknown = vec![];
        let infos = records_in(&root, &mut unknown);
        assert!(records_in(&root.join("missing"), &mut unknown).is_empty() && unknown.is_empty());
        assert_eq!(infos, [root.join("info/a b.txt.trashinfo")]);
        fs::create_dir_all(root.join("files/dir/inner/locked")).unwrap();
        fs::set_permissions(
            root.join("files/dir/inner/locked"),
            fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        fs::set_permissions(
            root.join("files/dir/inner"),
            fs::Permissions::from_mode(0o500),
        )
        .unwrap();
        fs::write(
            root.join("info/dir.trashinfo"),
            format!("[Trash Info]\nPath={}\n", vol.join("taken").display()),
        )
        .unwrap();
        fs::create_dir_all(vol.join("taken")).unwrap();
        fs::write(root.join("files/orphan"), "").unwrap();

        assert!(is_trash_dir(&root.join("files")));
        let a = item_for_trashed_path(&root.join("files/a b.txt")).unwrap();
        assert_eq!(a.name, "a b.txt");
        assert_eq!(a.original_path, vol.join("docs/a b.txt"));
        assert_eq!(a.trashed_path, root.join("files/a b.txt"));
        assert_eq!(a.info_path, root.join("info/a b.txt.trashinfo"));
        assert_eq!(a.size, Some(5));
        assert!(!a.is_dir);
        assert_eq!(local_string(a.deleted_at.unwrap()), "2023-12-31T23:59:58");

        let d = item_for_trashed_path(&root.join("files/dir")).unwrap();
        assert!(d.is_dir);
        assert_eq!(d.size, None);
        assert_eq!(d.deleted_at, None);

        assert_eq!(item_for_trashed_path(&root.join("files/orphan")), None);
        assert_eq!(item_for_trashed_path(&root.join("files/dir/inner")), None);
        assert_eq!(item_for_trashed_path(&vol.join("taken")), None);

        // restore refuses to overwrite and names the blocking path; nothing moves
        let err = restore(std::slice::from_ref(&d)).unwrap_err();
        assert!(
            err.contains(&vol.join("taken").display().to_string()),
            "{err}"
        );
        assert!(d.trashed_path.exists());

        // restore of a free location
        restore(std::slice::from_ref(&a)).unwrap();
        assert_eq!(
            fs::read_to_string(vol.join("docs/a b.txt")).unwrap(),
            "hello"
        );
        assert!(!a.info_path.exists() && !a.trashed_path.exists());

        purge(&d, &|_| (), &|| true).unwrap();
        assert!(!d.trashed_path.exists() && !d.info_path.exists());

        // a readable but read-only folder (nothing unreadable inside) is purged too
        fs::create_dir_all(root.join("files/ro/sub")).unwrap();
        fs::write(root.join("files/ro/sub/f"), "").unwrap();
        fs::write(root.join("files/ro/w"), "").unwrap();
        fs::set_permissions(root.join("files/ro/sub"), fs::Permissions::from_mode(0o500)).unwrap();
        fs::write(
            root.join("info/ro.trashinfo"),
            format!("[Trash Info]\nPath={}\n", vol.join("ro").display()),
        )
        .unwrap();
        let ro = item_for_trashed_path(&root.join("files/ro")).unwrap();
        purge(&ro, &|_| (), &|| true).unwrap();
        assert!(!ro.trashed_path.exists() && !ro.info_path.exists());

        // but not what others have put there since
        for folder in [false, true] {
            let (path, info) = (root.join("files/x"), root.join("info/x.trashinfo"));
            let put = || match folder {
                true => fs::create_dir(&path).unwrap(),
                false => fs::write(&path, "x").unwrap(),
            };
            put();
            fs::write(&info, "[Trash Info]\nPath=old\n").unwrap();
            let old = item_for_trashed_path(&path).unwrap();
            fs::rename(&path, vol.join("restored")).unwrap();
            put();
            let e = purge(&old, &|_| (), &|| true).unwrap_err();
            assert_eq!(e.to_string(), TAKEN);
            assert!(path.exists() && info.exists());
            // (a record that belongs to something else)
            fs::rename(&path, vol.join("elsewhere")).unwrap();
            fs::rename(&info, vol.join("record")).unwrap();
            fs::write(&info, "[Trash Info]\nPath=new\n").unwrap();
            purge(&old, &|_| (), &|| true).unwrap();
            assert!(info.exists());
            fs::rename(vol.join("record"), &info).unwrap();
            purge(&old, &|_| (), &|| true).unwrap();
            assert!(!info.exists());
            for path in ["restored", "elsewhere"].map(|name| vol.join(name)) {
                match folder {
                    true => fs::remove_dir(path).unwrap(),
                    false => fs::remove_file(path).unwrap(),
                }
            }
        }
        fs::remove_dir_all(&vol).unwrap();
    }

    /// A trashed symlink to a folder comes back as the symlink, and a failed restore leaves
    /// no placeholder at the original path.
    #[test]
    fn restore_symlink_to_folder_and_failure_leaves_nothing() {
        let vol = fs::canonicalize(tmpdir("restore")).unwrap();
        let root = vol.join(format!(".Trash-{}", uid()));
        fs::create_dir_all(root.join("files")).unwrap();
        fs::create_dir_all(root.join("info")).unwrap();
        fs::create_dir(vol.join("target")).unwrap();
        std::os::unix::fs::symlink(vol.join("target"), root.join("files/link")).unwrap();
        fs::write(
            root.join("info/link.trashinfo"),
            format!("[Trash Info]\nPath={}\n", vol.join("link").display()),
        )
        .unwrap();
        let it = item_for_trashed_path(&root.join("files/link")).unwrap();
        restore(std::slice::from_ref(&it)).unwrap();
        assert!(
            fs::symlink_metadata(vol.join("link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_link(vol.join("link")).unwrap(), vol.join("target"));
        assert!(!it.info_path.exists());
        // the trashed item is gone: the error is reported and nothing appears at its path
        fs::write(
            root.join("info/gone.trashinfo"),
            format!("[Trash Info]\nPath={}\n", vol.join("gone").display()),
        )
        .unwrap();
        let err = restore_entry(
            &root.join("files/gone"),
            &root.join("info/gone.trashinfo"),
            &vol.join("gone"),
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
        assert!(fs::symlink_metadata(vol.join("gone")).is_err());
        fs::remove_dir_all(&vol).unwrap();
    }

    /// After an error, the item can be in the Trash all the same: if only the answer of a server got
    /// lost. Then it keeps its record.
    #[test]
    fn what_is_in_the_trash_has_a_record() {
        use super::super::ops::tests::{ANSWERS, MEANWHILE, NOTHING, RENAMED};
        let base = fs::canonicalize(tmpdir("answer")).unwrap();
        let home = base.join("home/.local/share/Trash");
        let item = base.join("a");
        let names = |dir: &str| {
            let dir = fs::read_dir(home.join(dir)).unwrap();
            let names = dir.map(|e| e.unwrap().file_name().into_string().unwrap());
            let mut names: Vec<_> = names.collect();
            names.sort();
            names.join(" ")
        };
        for (error, done, files, info) in [
            (libc::EACCES, NOTHING, "", ""),
            (libc::EIO, RENAMED, "a", "a.trashinfo"),
        ] {
            fs::write(&item, "a").unwrap();
            ANSWERS.lock().unwrap().push((item.clone(), error, done));
            put_with(&item, &home, &["/".into()], uid()).unwrap_err();
            assert_eq!([names("files"), names("info")], [files, info]);
        }
        // what is there without a record isn't ours
        fs::write(home.join("files/b"), "another").unwrap();
        fs::write(base.join("b"), "b").unwrap();
        put_with(&base.join("b"), &home, &["/".into()], uid()).unwrap();
        assert_eq!(names("files"), "a b b.2");
        assert_eq!(names("info"), "a.trashinfo b.2.trashinfo");
        // nor is what takes the name on a drive that has to give the item a second one for a moment
        fs::write(base.join("c"), "c").unwrap();
        let step = (base.join("c"), libc::EINVAL, NOTHING);
        ANSWERS.lock().unwrap().push(step);
        let theirs = (home.join("files/c"), "another".to_owned());
        MEANWHILE.lock().unwrap().push(theirs);
        put_with(&base.join("c"), &home, &["/".into()], uid()).unwrap();
        assert_eq!(names("files"), "a b b.2 c c.2");
        assert_eq!(names("info"), "a.trashinfo b.2.trashinfo c.2.trashinfo");
        assert_eq!(fs::read(home.join("files/c.2")).unwrap(), b"c");
        assert!(!base.join("c").exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn nothing_goes_to_the_trash_if_its_record_does_not_fit() {
        let base = fs::canonicalize(tmpdir("full")).unwrap();
        let home = base.join("home/.local/share/Trash");
        fs::create_dir_all(home.join("info")).unwrap();
        super::super::ops_ident::tests::fill(&home.join("info"));
        fs::write(base.join("a"), "a").unwrap();
        let error = put_with(&base.join("a"), &home, &["/".into()], uid()).unwrap_err();
        assert_eq!(
            error,
            "The Trash could not be written: No space left on device"
        );
        assert_eq!(fs::read_to_string(base.join("a")).unwrap(), "a");
        for dir in ["files", "info"] {
            assert!(fs::read_dir(home.join(dir)).unwrap().next().is_none());
        }
        // (what another program has put in the place of the record stays)
        let record = home.join("info/a.trashinfo");
        let deed = (record.clone(), "theirs".to_string());
        super::super::ops::tests::MEANWHILE
            .lock()
            .unwrap()
            .push(deed);
        assert!(put_with(&base.join("a"), &home, &["/".into()], uid()).is_err());
        assert_eq!(fs::read_to_string(record).unwrap(), "theirs");
        fs::remove_dir_all(&base).unwrap();
    }

    /// `put` picks the home trash or the volume's own trash like the crate, records the
    /// original path, and never copies: other file system → refused, item untouched.
    #[test]
    fn put_moves_without_copying() {
        let base = fs::canonicalize(tmpdir("put")).unwrap();
        let home = base.join("home/.local/share/Trash");
        let vol = base.join("vol");
        fs::create_dir_all(&vol).unwrap();
        let mounts = vec![vol.clone(), PathBuf::from("/")];
        let me = uid();

        // (`can_put` must say beforehand what `put` then does, without creating anything)
        assert!(can_put_with(&base.join("x"), &home, &mounts, me));
        assert!(can_put_with(&vol.join("x"), &home, &mounts, me));
        assert!(!home.exists() && fs::read_dir(&vol).unwrap().next().is_none());

        // same mount as the home trash → home trash (created on demand), name kept
        fs::write(base.join("a b%.txt"), "a").unwrap();
        put_with(&base.join("a b%.txt"), &home, &mounts, me).unwrap();
        assert!(!base.join("a b%.txt").exists());
        for d in [&home, &home.join("files"), &home.join("info")] {
            assert_eq!(fs::metadata(d).unwrap().permissions().mode() & 0o777, 0o700);
        }
        assert_eq!(
            fs::read_to_string(home.join("files/a b%.txt")).unwrap(),
            "a"
        );
        let it = item_from_info(&home, &home.join("info/a b%.txt.trashinfo"))
            .unwrap()
            .unwrap();
        assert_eq!(it.original_path, base.join("a b%.txt"));
        assert!(
            fs::read_to_string(&it.info_path)
                .unwrap()
                .contains("a%20b%25.txt")
        );
        // a second item of the same name gets a new entry
        fs::write(base.join("a b%.txt"), "a2").unwrap();
        put_with(&base.join("a b%.txt"), &home, &mounts, me).unwrap();
        assert_eq!(
            fs::read_to_string(home.join("files/a b%.txt.2")).unwrap(),
            "a2"
        );

        // the longest possible name: stored shortened, restored in full
        let long = base.join("漢".repeat(85));
        fs::write(&long, "long").unwrap();
        put_with(&long, &home, &mounts, me).unwrap();
        assert!(!long.exists());
        for e in fs::read_dir(home.join("files")).unwrap() {
            assert!(
                e.unwrap().file_name().to_str().is_some(),
                "half a character"
            );
        }
        let info = fs::read_dir(home.join("info"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.as_os_str().len() > 200)
            .unwrap();
        let it = item_from_info(&home, &info).unwrap().unwrap();
        assert_eq!(it.original_path, long);
        restore(std::slice::from_ref(&it)).unwrap();
        assert_eq!(fs::read_to_string(&long).unwrap(), "long");

        // on another "mount" → its own .Trash-$UID (a folder, moved whole)
        fs::create_dir_all(vol.join("d/sub")).unwrap();
        put_with(&vol.join("d"), &home, &mounts, me).unwrap();
        let vt = vol.join(format!(".Trash-{me}"));
        assert!(vt.join("files/d/sub").is_dir() && vt.join("info/d.trashinfo").is_file());
        assert_eq!(
            fs::metadata(&vt).unwrap().permissions().mode() & 0o777,
            0o700
        );

        // restored on the drive, also when it is mounted somewhere else by then
        let record = fs::read_to_string(vt.join("info/d.trashinfo")).unwrap();
        assert!(record.contains("\nPath=d\n"), "{record}");
        let moved = base.join("mounted elsewhere");
        fs::rename(&vol, &moved).unwrap();
        let vt = moved.join(format!(".Trash-{me}"));
        let it = item_from_info(&vt, &vt.join("info/d.trashinfo"))
            .unwrap()
            .unwrap();
        restore(std::slice::from_ref(&it)).unwrap();
        assert!(moved.join("d/sub").is_dir() && !vol.exists());

        // a planted `.Trash-$UID` (here a symlink) is not used
        let v2 = base.join("v2");
        fs::create_dir_all(v2.join("elsewhere")).unwrap();
        fs::write(v2.join("f"), "keep").unwrap();
        std::os::unix::fs::symlink(v2.join("elsewhere"), v2.join(format!(".Trash-{me}"))).unwrap();
        assert!(!can_put_with(
            &v2.join("f"),
            &home,
            &[v2.clone(), PathBuf::from("/")],
            me
        ));
        let err =
            put_with(&v2.join("f"), &home, &[v2.clone(), PathBuf::from("/")], me).unwrap_err();
        assert!(err.starts_with(NO_TRASH_ON_DRIVE), "{err}");
        assert_eq!(fs::read_to_string(v2.join("f")).unwrap(), "keep");
        assert_eq!(fs::read_dir(v2.join("elsewhere")).unwrap().count(), 0);

        // a volume whose trash cannot be created: refused, nothing moved or copied
        let ro = base.join("ro");
        fs::create_dir_all(&ro).unwrap();
        fs::write(ro.join("f"), "keep").unwrap();
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
        if fs::create_dir(ro.join("probe")).is_err() {
            let mounts = vec![ro.clone(), PathBuf::from("/")];
            assert!(!can_put_with(&ro.join("f"), &home, &mounts, me));
            let err = put_with(&ro.join("f"), &home, &mounts, me).unwrap_err();
            assert!(err.starts_with(NO_TRASH_ON_DRIVE), "{err}");
            assert_eq!(fs::read_to_string(ro.join("f")).unwrap(), "keep");
        }
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o755)).unwrap();

        // gvfs says that everyone may write to its topmost folder, but nothing can be made there
        let gvfs = base.join("gvfs");
        fs::create_dir_all(gvfs.join("share")).unwrap();
        let mounts = vec![gvfs.clone(), PathBuf::from("/")];
        assert!(can_put_with(&gvfs.join("share/f"), &home, &mounts, me));
        crate::fs::ops_ident::tests::stand_in(gvfs.clone(), "fuse.gvfsd-fuse");
        assert!(!can_put_with(&gvfs.join("share/f"), &home, &mounts, me));

        // the same volume with a shared `.Trash`: this user's folder is created inside it
        fs::create_dir(ro.join(".Trash")).unwrap();
        fs::set_permissions(ro.join(".Trash"), fs::Permissions::from_mode(0o1777)).unwrap();
        fs::write(ro.join("g"), "g").unwrap();
        fs::write(ro.join("h"), "h").unwrap();
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
        let mounts = vec![ro.clone(), PathBuf::from("/")];
        assert!(can_put_with(&ro.join("g"), &home, &mounts, me));
        assert!(!ro.join(format!(".Trash/{me}")).exists());
        assert_eq!(
            volume_trash(&ro, me).unwrap(),
            ro.join(format!(".Trash/{me}"))
        );
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o755)).unwrap();
        put_with(&ro.join("g"), &home, &mounts, me).unwrap();
        assert!(ro.join(format!(".Trash/{me}/files/g")).is_file());
        assert!(!ro.join(format!(".Trash-{me}")).exists());
        // something planted under the user's name in it is not used
        fs::remove_dir_all(ro.join(format!(".Trash/{me}"))).unwrap();
        fs::create_dir(ro.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(ro.join("elsewhere"), ro.join(format!(".Trash/{me}"))).unwrap();
        put_with(&ro.join("h"), &home, &mounts, me).unwrap();
        assert!(ro.join(format!(".Trash-{me}/files/h")).is_file());
        assert_eq!(fs::read_dir(ro.join("elsewhere")).unwrap().count(), 0);

        // another file system than the chosen trash (EXDEV): refused, not copied
        let shm = Path::new("/dev/shm");
        if shm.is_dir() && fs::metadata(shm).unwrap().dev() != fs::metadata(&base).unwrap().dev() {
            let other = shm.join(format!("filespace-trash-put-{}", std::process::id()));
            fs::create_dir_all(other.join("tree")).unwrap();
            fs::write(other.join("tree/x"), "x").unwrap();
            assert!(!can_put_with(
                &other.join("tree"),
                &home,
                &[PathBuf::from("/")],
                me
            ));
            let err = put_with(&other.join("tree"), &home, &[PathBuf::from("/")], me).unwrap_err();
            assert!(err.starts_with(NO_TRASH_ON_DRIVE), "{err}");
            assert_eq!(fs::read_to_string(other.join("tree/x")).unwrap(), "x");
            assert!(
                !home.join("files/tree").exists() && !home.join("info/tree.trashinfo").exists()
            );
            fs::remove_dir_all(&other).unwrap();
        }
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn mount_table_helpers() {
        assert_eq!(
            unescape_octal(br"/media/My\040Disk\134x"),
            b"/media/My Disk\\x"
        );
        assert_eq!(unescape_octal(br"/a\04"), br"/a\04");
        let m = vec![
            PathBuf::from("/media/usb"),
            PathBuf::from("/home"),
            PathBuf::from("/"),
        ];
        assert_eq!(
            topdir(Path::new("/media/usb/x"), &m),
            Path::new("/media/usb")
        );
        assert_eq!(topdir(Path::new("/media/usb2/x"), &m), Path::new("/"));
        assert_eq!(topdir(Path::new("/home/u"), &m), Path::new("/home"));
        assert_eq!(
            percent_encode_path(Path::new("/a b/r\u{e9}s~u.txt")),
            "/a%20b/r%C3%A9s~u.txt"
        );
    }
}
