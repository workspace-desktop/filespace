//! Low-level helpers for the operation engine (`ops`): object identity, containment by
//! identity, extended attributes, durability and file-system capability probes.
//! Everything here is a thin, side-effect-explicit wrapper over `lstat`/libc calls.

use std::collections::{HashMap, hash_map::Entry};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, IntoRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirEntryExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// What we know about a file-system object at one moment (from `lstat`/`fstat`).
///
/// `same_object` compares only (dev, ino): "is this still the thing I looked at?".
/// `unchanged` additionally compares mtime and size for non-directories: "…and has its content
/// not been modified since?". Directory mtimes change whenever an entry is added or removed, so
/// they are compared by object only; their contents are verified entry by entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ident {
    pub dev: u64,
    pub ino: u64,
    pub is_dir: bool,
    pub mtime: i64,
    pub mtime_nsec: i64,
    pub size: u64,
}

impl Ident {
    /// For something that can't be told from others: no item has it.
    pub const NONE: Ident = Ident {
        dev: 0,
        ino: 0,
        is_dir: false,
        mtime: 0,
        mtime_nsec: 0,
        size: 0,
    };

    pub fn of(m: &fs::Metadata) -> Ident {
        Ident {
            dev: m.dev(),
            ino: m.ino(),
            is_dir: m.is_dir(),
            mtime: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
            size: m.size(),
        }
    }

    /// `lstat` of `p` (symlinks are not followed).
    pub fn lstat(p: &Path) -> io::Result<Ident> {
        fs::symlink_metadata(p).map(|m| Ident::of(&m))
    }

    pub fn same_object(&self, m: &fs::Metadata) -> bool {
        self.dev == m.dev() && self.ino == m.ino() && self.is_dir == m.is_dir()
    }

    pub fn unchanged(&self, m: &fs::Metadata) -> bool {
        self.same_object(m)
            && (self.is_dir
                || (self.mtime == m.mtime()
                    && self.mtime_nsec == m.mtime_nsec()
                    && self.size == m.size()))
    }
}

/// What a drive says about its items.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Drive {
    /// A number of its own for each item, and the exact date it was given.
    #[default]
    Exact,
    /// FAT and SMB: the number can change by itself, or the date gets rounded.
    Rounding,
    /// FUSE, such as sshfs: there can be a number for each name, and anything as a date.
    ByName,
}

impl Drive {
    /// The one that has the folder `dir`.
    pub fn of(dir: &Path) -> Drive {
        const SMB: [i64; 2] = [0xFF53_4D42, 0xFE53_4D42];
        match fs_kind(dir) {
            _ if is_fuse(dir) => Drive::ByName,
            Some(kind) if SMB.contains(&kind) => Drive::Rounding,
            _ if lacks_unix_perms(dir) => Drive::Rounding,
            _ => Drive::Exact,
        }
    }

    /// Is `now` still what was `made` on this drive, unchanged, though maybe with another name? What is
    /// in a folder doesn't count.
    pub fn is_same(self, made: &fs::Metadata, now: &fs::Metadata) -> bool {
        let (was, is) = (Ident::of(made), Ident::of(now));
        if self == Drive::Exact {
            return made.file_type() == now.file_type() && was.unchanged(now);
        }
        let is_close = (was.mtime - is.mtime).abs() <= 2;
        let is_dated = is_close || self == Drive::Rounding && was.same_object(now);
        made.file_type() == now.file_type() && (is.is_dir || was.size == is.size && is_dated)
    }
}

/// Is another program still writing to the regular file `p`? `Err` if that can't be found out, for
/// example because its permissions have changed.
pub fn open_for_writing(p: &Path) -> io::Result<bool> {
    // (a program that has just closed the file keeps it open for a moment longer if it was
    // starting another program at that time)
    for n in 0..5 {
        std::thread::sleep(Duration::from_millis(10 * n));
        // (it is closed again before the next look: a network drive only asks its server when it opens a
        // file that isn't open already)
        let writer = has_writer(&open_to_look(p)?);
        match writer {
            Some(true) => {}
            Some(false) => return Ok(false),
            None => return still_changes(p),
        }
    }
    Ok(true)
}

fn open_to_look(p: &Path) -> io::Result<File> {
    open_with(p, 0)
}

fn open_with(p: &Path, flags: i32) -> io::Result<File> {
    #[cfg(test)]
    if flags != 0 && !tests::is_open(p) && tests::seen(p) != p {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | flags)
        .open(p)
}

/// Has any program the file `f` open for writing? `None` if the kernel can't tell: the file belongs to
/// someone else, or it is on a drive without leases or on a network drive.
fn has_writer(f: &File) -> Option<bool> {
    let fd = f.as_raw_fd();
    const F_SETSIG: libc::c_int = 10; // (missing in the libc crate)
    // A read lease is refused while there is a writer. A program that opens the file for writing
    // while we hold it makes the kernel send us a signal: SIGURG, which has no effect, instead of
    // SIGIO, which would end Filespace.
    // SAFETY: plain fcntl calls on a descriptor we own
    let refused = unsafe {
        if libc::fcntl(fd, F_SETSIG, libc::SIGURG) == -1 {
            return None;
        }
        if libc::fcntl(fd, libc::F_SETLEASE, libc::F_RDLCK) != -1 {
            libc::fcntl(fd, libc::F_SETLEASE, libc::F_UNLCK);
            return Some(false);
        }
        io::Error::last_os_error().raw_os_error()
    };
    // NFS and SMB also say EAGAIN when the server hasn't promised us that nobody else writes
    const NFS: i64 = 0x6969;
    const SMB: [i64; 2] = [0xFF53_4D42, 0xFE53_4D42];
    // SAFETY: a descriptor we own and a properly sized, writable struct
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    let known = unsafe { libc::fstatfs(fd, &mut st) } == 0;
    let kind = st.f_type as i64;
    (refused == Some(libc::EAGAIN) && known && kind != NFS && !SMB.contains(&kind)).then_some(true)
}

/// Does another program of this computer have `p` open for writing? No, if the drive doesn't tell.
pub fn has_writer_here(p: &Path) -> bool {
    // (more than once, see `open_for_writing`)
    (0..5).all(|n| {
        std::thread::sleep(Duration::from_millis(10 * n));
        open_to_look(p).is_ok_and(|f| has_writer(&f) == Some(true))
    })
}

/// Found out by watching: was the file changed just now, and does it change again?
fn still_changes(p: &Path) -> io::Result<bool> {
    const QUIET: Duration = Duration::from_secs(2);
    // (opening the file makes a network drive ask its server for the current state)
    let modified = || {
        look_anew(p)?;
        open_to_look(p)?.metadata()?.modified()
    };
    let before = modified()?;
    let age = before.elapsed().unwrap_or_else(|ahead| ahead.duration());
    if age >= QUIET {
        return Ok(false);
    }
    std::thread::sleep(QUIET);
    Ok(modified()? != before)
}

/// Is the directory identified by `dir` (dev, ino) the folder `dest` itself or one of its
/// ancestors? `dest` is canonicalized first, so symlinks are resolved *before* `..` is applied
/// (lexical cleaning would turn "link/.." into the link's parent, not the target's). Each
/// ancestor is then compared by identity rather than by path, which also catches bind-mount
/// aliases of the same folder (they share dev and inode).
pub fn dir_is_ancestor_of(dir: (u64, u64), dest: &Path) -> io::Result<bool> {
    let canon = fs::canonicalize(dest)?;
    for anc in canon.ancestors() {
        let m = fs::symlink_metadata(anc)?;
        if (m.dev(), m.ino()) == dir {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The first folder at or below the folder `p` that is on another file system than its
/// parent (an active mount point, or a btrfs subvolume), or `None`. A recursive delete would
/// descend into such a folder and erase the other file system's contents. Bind mounts of the
/// same file system share its device number, so the mount table is checked as well. A folder
/// that cannot be read is an error: it could hide a mount point, and nothing may be deleted
/// before the whole tree has been checked. `inside`: a path to the same folder, which can be one
/// from [`pin_dir`]; the result is named as seen from `p`. `go_on`: see [`remove_dir_tree_while`].
pub fn other_fs_inside(
    p: &Path,
    inside: &Path,
    go_on: &dyn Fn() -> bool,
) -> io::Result<Option<PathBuf>> {
    let dev = fs::metadata(inside)?.dev();
    if fs::metadata(inside.join("..")).is_ok_and(|m| m.dev() != dev) {
        return Ok(Some(p.to_path_buf()));
    }
    let mounts = super::trash::mount_points().map_err(|e| {
        let why = super::ops::io_msg(&e);
        io::Error::new(
            e.kind(),
            format!("the list of mounted drives could not be read: {why}"),
        )
    })?;
    if let Some(m) = mount_inside(&fs::canonicalize(inside)?, &mounts) {
        return Ok(Some(m));
    }
    let named = |q: &Path| match q.strip_prefix(inside) {
        Ok(rel) if !rel.as_os_str().is_empty() => p.join(rel),
        _ => p.to_path_buf(),
    };
    for e in walkdir::WalkDir::new(inside)
        .min_depth(1)
        .follow_links(false)
    {
        may_go_on(go_on)?;
        let e = e.map_err(|e| {
            let path = named(e.path().unwrap_or(inside));
            let kind = e.io_error().map_or(ErrorKind::Other, |x| x.kind());
            io::Error::new(
                kind,
                format!(
                    "“{}” could not be checked: {}",
                    path.display(),
                    e.io_error().map_or(e.to_string(), super::ops::io_msg)
                ),
            )
        })?;
        if e.file_type().is_dir() && e.metadata()?.dev() != dev {
            return Ok(Some(named(e.path())));
        }
    }
    Ok(None)
}

/// The first of `mounts` that is the folder `root` or below it.
pub(super) fn mount_inside(root: &Path, mounts: &[PathBuf]) -> Option<PathBuf> {
    mounts.iter().find(|m| m.starts_with(root)).cloned()
}

/// The folder just created at `p`, opened, and its identity (device, inode). In a folder others can
/// write to, something else could have taken the name already: only an empty folder can be ours.
/// Whatever it is, it must not be used if this fails, and goes if it is empty. (On some network drives,
/// new folders belong to somebody else, and the user can't do anything with them.)
pub fn made_dir(p: &Path) -> io::Result<(File, (u64, u64))> {
    let open = || {
        let (dir, inside) = pin_dir(p)?;
        if fs::read_dir(&inside)?.next().is_some() {
            return Err(io::Error::other(TAKEN));
        }
        let m = dir.metadata()?;
        Ok((dir, (m.dev(), m.ino())))
    };
    open().inspect_err(|_| {
        let _ = fs::remove_dir(p);
    })
}

/// Delete the folder `p` with everything in it, but only if it is the folder `expected` (device,
/// inode). In a folder others can write to, another folder of the user could get its name at any
/// moment: the folder is opened once, and checked and deleted through the open folder. Refused
/// if another file system is mounted in it. `force`: read-only folders in it don't prevent it.
pub fn remove_dir_tree(p: &Path, expected: Option<(u64, u64)>, force: bool) -> io::Result<()> {
    clear(p, expected, force, &|_, _| true, &|_| (), &|| true, None)?;
    // (never removes a folder that has something in it)
    fs::remove_dir(p)
}

/// [`remove_dir_tree`] with `force`, but asked `go_on` before each look at an item: if not, nothing more is done, and this
/// is an [`ErrorKind::Interrupted`]. `gone` is told of what has been deleted in it. If another program moves it, or a
/// folder in it, somewhere else, that keeps the rest, too.
pub fn remove_dir_tree_while(
    p: &Path,
    expected: (u64, u64),
    gone: &dyn Fn(&fs::Metadata),
    go_on: &dyn Fn() -> bool,
) -> io::Result<()> {
    let root = Name {
        around: None,
        path: p.into(),
        id: expected,
    };
    clear(
        p,
        Some(expected),
        true,
        &|_, _| true,
        gone,
        go_on,
        Some(&root),
    )?;
    may_go_on(go_on)?;
    root.is_kept()?;
    fs::remove_dir(p)
}

fn may_go_on(go_on: &dyn Fn() -> bool) -> io::Result<()> {
    if go_on() {
        Ok(())
    } else {
        Err(ErrorKind::Interrupted.into())
    }
}

/// [`remove_own_tree`], but the folder `p` itself is kept.
pub fn clear_own_tree(
    p: &Path,
    expected: (u64, u64),
    is_ours: &dyn Fn(&Path, &fs::Metadata) -> bool,
) -> io::Result<()> {
    clear(p, Some(expected), true, is_ours, &|_| (), &|| true, None)
}

/// Remove the folder `p`, which this job has made, with all that `is_ours`, which gets the path in it and what is there. If
/// others have added something, that stays, and the folders around it: then this is an error.
///
/// (Another program could still replace an item right between the look at it and its removal. No system
/// call does both, and to move each item aside first would take what others save from its name, for good
/// if Filespace ended at that moment.)
pub fn remove_own_tree(
    p: &Path,
    expected: (u64, u64),
    is_ours: &dyn Fn(&Path, &fs::Metadata) -> bool,
) -> io::Result<()> {
    clear(p, Some(expected), true, is_ours, &|_| (), &|| true, None)?;
    fs::remove_dir(p)
}

fn clear(
    p: &Path,
    expected: Option<(u64, u64)>,
    force: bool,
    is_ours: &dyn Fn(&Path, &fs::Metadata) -> bool,
    gone: &dyn Fn(&fs::Metadata),
    go_on: &dyn Fn() -> bool,
    here: Option<&Name>,
) -> io::Result<()> {
    let (dir, inside) = pin_dir(p)?;
    let m = dir.metadata()?;
    if expected.is_some_and(|e| e != (m.dev(), m.ino())) {
        return Err(io::Error::other(format!("{TAKEN}; nothing was deleted")));
    }
    let on = Place::of(&dir)?;
    // The whole tree is checked for mounts before anything goes. With `force`, folders are then
    // made writable (on the item's own file system only) unless a mount (or another error) was
    // found, and the check is repeated over the folders that were unreadable before.
    match super::ops::refuse_other_fs(p, &inside, go_on) {
        Err(e) if force && e.kind() == ErrorKind::PermissionDenied => {}
        r => r?,
    }
    if force {
        make_dirs_writable(&dir, &inside, on, Path::new(""), is_ours, go_on, here)?;
        super::ops::refuse_other_fs(p, &inside, go_on)?;
    }
    empty_dir(&inside, on, Path::new(""), is_ours, gone, go_on, here)
}

/// The name of an open folder in the one around it, which is open as well: so the whole path can be as long as it likes.
struct Name<'a> {
    around: Option<&'a Name<'a>>,
    path: PathBuf,
    id: (u64, u64),
}

impl Name<'_> {
    /// An error unless the folder and all those around it still have their names.
    fn is_kept(&self) -> io::Result<()> {
        self.around.map_or(Ok(()), Name::is_kept)?;
        match fs::symlink_metadata(&self.path) {
            Ok(now) if (now.dev(), now.ino()) == self.id => Ok(()),
            Err(e) if !matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Err(e),
            _ => Err(io::Error::other(MOVED)),
        }
    }
}

/// Where a folder is: on which file system, and in which mount. A bind mount has the device
/// number of the drive it shows, a btrfs subvolume the mount of the drive it is on.
#[derive(Clone, Copy, PartialEq)]
struct Place {
    dev: u64,
    mount: u64,
}

impl Place {
    fn of(dir: &File) -> io::Result<Place> {
        let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", dir.as_raw_fd()))?;
        let mount = info.lines().find_map(|l| l.strip_prefix("mnt_id:"));
        Ok(Place {
            dev: dir.metadata()?.dev(),
            mount: mount.and_then(|id| id.trim().parse().ok()).ok_or_else(|| {
                io::Error::other("The drive of the folder could not be found out")
            })?,
        })
    }
}

/// Delete everything that `is_ours` in the open folder that `inside` leads to (see [`pin_dir`]), which is
/// at `rel` in the whole tree. Every folder in
/// it is opened from the one around it and must be in the same place `on`: whatever names are
/// exchanged or drives are mounted meanwhile, nothing on another drive is deleted. `here`: the name that it has to
/// keep, or the rest isn't deleted.
fn empty_dir(
    inside: &Path,
    on: Place,
    rel: &Path,
    is_ours: &dyn Fn(&Path, &fs::Metadata) -> bool,
    gone: &dyn Fn(&fs::Metadata),
    go_on: &dyn Fn() -> bool,
    here: Option<&Name>,
) -> io::Result<()> {
    let may_go_on = |here: Option<&Name>| {
        may_go_on(go_on)?;
        here.map_or(Ok(()), Name::is_kept)
    };
    let unless_gone = |r: io::Result<()>| match r {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        r => r,
    };
    let mut folders = Vec::new();
    for e in fs::read_dir(inside)? {
        may_go_on(here)?;
        let e = e?;
        let rel = rel.join(e.file_name());
        let meta = match e.metadata() {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            r => r?,
        };
        if !is_ours(&rel, &meta) {
            continue;
        }
        if meta.is_dir() {
            folders.push((e.path(), rel));
        } else {
            unless_gone(fs::remove_file(e.path()))?;
            gone(&meta);
        }
    }
    for (folder, rel) in folders {
        may_go_on(here)?;
        let (dir, path) = match pin_dir(&folder) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            r => r?,
        };
        if Place::of(&dir)? != on {
            return Err(io::Error::other(
                "Another drive was mounted in it meanwhile; the rest was not deleted",
            ));
        }
        let meta = dir.metadata()?;
        if !is_ours(&rel, &meta) {
            continue;
        }
        let sub = here.map(|_| Name {
            around: here,
            path: folder.clone(),
            id: (meta.dev(), meta.ino()),
        });
        empty_dir(&path, on, &rel, is_ours, gone, go_on, sub.as_ref())?;
        may_go_on(sub.as_ref())?;
        match unless_gone(fs::remove_dir(&folder)) {
            // (what others have put there, so the rest can still go)
            Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => {}
            result => {
                result?;
                gone(&meta);
            }
        }
    }
    Ok(())
}

/// Open the folder `p` (not through a symlink) and return it with a path that leads to exactly
/// this folder, whatever `p` names later.
pub fn pin_dir(p: &Path) -> io::Result<(File, PathBuf)> {
    let dir = File::options()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(p)?;
    let inside = open_path(&dir);
    Ok((dir, inside))
}

/// A path that leads to exactly this open folder, whatever has its name by now.
pub fn open_path(dir: &File) -> std::path::PathBuf {
    format!("/proc/self/fd/{}", dir.as_raw_fd()).into()
}

pub const TAKEN: &str = "Another item has taken its place";
pub const MOVED: &str =
    "Another program has moved or deleted it meanwhile; a part of it can be gone";

/// Set the permissions of the folder `p`, but not of a folder that a symlink in its place leads to.
pub fn set_dir_mode(p: &Path, mode: u32) -> io::Result<()> {
    let (_dir, inside) = pin_dir(p)?;
    fs::set_permissions(inside, fs::Permissions::from_mode(mode))
}

/// Make the open folder `dir` (reached by `path`, see [`pin_dir`]) and the folders below it in the
/// same place `on` writable, if they are ours (see [`empty_dir`]). Each is opened first, so nothing that
/// takes its place is changed. `here`: the name that it has to keep, or it stays as it is.
fn make_dirs_writable(
    dir: &File,
    path: &Path,
    on: Place,
    rel: &Path,
    is_ours: &dyn Fn(&Path, &fs::Metadata) -> bool,
    go_on: &dyn Fn() -> bool,
    here: Option<&Name>,
) -> io::Result<()> {
    let Ok(mode) = mode_now(dir) else {
        return Ok(());
    };
    here.map_or(Ok(()), Name::is_kept)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700));
    for e in fs::read_dir(path).into_iter().flatten().flatten() {
        may_go_on(go_on)?;
        let rel = rel.join(e.file_name());
        if let Ok((sub, path)) = pin_dir(&e.path())
            && Place::of(&sub).is_ok_and(|place| place == on)
            && let Ok(meta) = sub.metadata()
            && is_ours(&rel, &meta)
        {
            let name = here.map(|_| Name {
                around: here,
                path: e.path(),
                id: (meta.dev(), meta.ino()),
            });
            make_dirs_writable(&sub, &path, on, &rel, is_ours, go_on, name.as_ref())?;
        }
    }
    Ok(())
}

/// The permissions of the open file, asked for anew on a network drive. The kernel goes by the
/// last answer of an SMB server: a folder that was made read-only a moment ago still counts as
/// writable, and making it writable again would do nothing.
pub fn mode_now(f: &File) -> io::Result<u32> {
    match ask_anew(f.as_raw_fd(), c"") {
        Ok(mode) => Ok(mode),
        Err(_) => f.metadata().map(|m| m.permissions().mode()),
    }
}

/// Have the kernel ask the server for the state of the item at `path` below `dir`, and get its mode.
fn ask_anew(dir: RawFd, path: &CStr) -> io::Result<u32> {
    let flags = libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW | libc::AT_STATX_FORCE_SYNC;
    // SAFETY: all fields of `statx` are plain numbers.
    let mut now: libc::statx = unsafe { std::mem::zeroed() };
    // SAFETY: the path is a C string, and `now` can be written to.
    let r = unsafe { libc::statx(dir, path.as_ptr(), flags, libc::STATX_BASIC_STATS, &mut now) };
    if r == 0 {
        Ok(now.stx_mode.into())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The number of the mount with the folder `dir`, which no other one gets until the computer starts again. Linux has
/// that since 6.8.
pub fn mount_number(dir: &Path) -> Option<u64> {
    let dir = cpath(&dir.join(".")).ok()?;
    let what = libc::STATX_MNT_ID_UNIQUE;
    // SAFETY: all fields of `statx` are plain numbers.
    let mut now: libc::statx = unsafe { std::mem::zeroed() };
    // SAFETY: the path is a C string, and `now` can be written to.
    let r = unsafe { libc::statx(libc::AT_FDCWD, dir.as_ptr(), 0, what, &mut now) };
    (r == 0 && now.stx_mask & what != 0).then_some(now.stx_mnt_id)
}

/// The state of the item at `p`, asked for anew on a network drive. For some seconds, the kernel goes
/// by a server's last answer, about what is in a folder as well, or by the time at which a file was closed.
/// That isn't good enough before something is removed, so it is an error if there is no answer now.
pub fn look_anew(p: &Path) -> io::Result<fs::Metadata> {
    #[cfg(test)]
    let p = &tests::seen(p);
    // (with a dot, because the folder's own path can be a link)
    for p in [p.parent().unwrap_or(p).join("."), p.to_path_buf()] {
        if let Err(e) = ask_anew(libc::AT_FDCWD, &cpath(&p)?) {
            match e.raw_os_error() {
                // (an old kernel or a sandbox that doesn't know this call)
                Some(libc::EINVAL | libc::ENOSYS | libc::EPERM) => {}
                _ => return Err(e),
            }
        }
    }
    fs::symlink_metadata(p)
}

/// Have the kernel ask an NFS server which item is called `p`. As long as the folder hasn't changed, it
/// goes by what it knows, and that can be out of date. When a file gets another name here, it takes the old
/// one along, even if that is another file's by now. And Linux 7.1 overlooks a change if the server
/// promises, along with the folder's state, to tell about those that follow. But it does ask before
/// something new gets a name. This always fails: a folder can't have a second name.
fn ask_by_name(p: &Path) -> io::Result<()> {
    let (cwd, folder, c) = (libc::AT_FDCWD, c"/", cpath(p)?);
    // SAFETY: both paths are C strings.
    if unsafe { libc::linkat(cwd, folder.as_ptr(), cwd, c.as_ptr(), 0) } != 0 {
        let e = io::Error::last_os_error();
        if !has_asked(&e, p) {
            let why = format!("The server could not be asked whether it has changed: {e}");
            return Err(io::Error::new(e.kind(), why));
        }
    }
    #[cfg(test)]
    if tests::kind(p) == Some("nfs") {
        tests::refreshed(p);
    }
    Ok(())
}

/// Whether the error of the call above comes from after the kernel's look at the name.
fn has_asked(e: &io::Error, p: &Path) -> bool {
    match e.raw_os_error() {
        // (it is taken, or free but on another drive or a read-only one, or its folder is gone)
        Some(libc::EEXIST | libc::EXDEV | libc::EROFS | libc::ENOENT) => true,
        // (free, and on the same drive as `/`. A sandbox can forbid the call as well.)
        Some(libc::EPERM) => {
            fs::symlink_metadata(p).is_err_and(|e| e.kind() == ErrorKind::NotFound)
        }
        _ => false,
    }
}

/// The last look at files before they are removed for good, or copied for that. Another computer can have
/// saved a newer one under the same name, and `look_anew` doesn't always find that on network drives.
#[derive(Default)]
pub struct LastLook {
    /// The kinds of the drives, by number.
    drives: HashMap<u64, String>,
    lists: HashMap<PathBuf, List>,
}

/// The items in a folder.
struct List {
    /// Their numbers, by name.
    numbers: HashMap<OsString, u64>,
    /// When some of them had last changed before that, by number.
    changed: HashMap<u64, (i64, i64)>,
    asked: Instant,
    took: Duration,
}

impl List {
    /// Read it, after a look at `item`. `old` is an earlier list of this folder.
    fn of(dir: &Path, item: &fs::Metadata, old: Option<List>) -> io::Result<List> {
        let asked = Instant::now();
        let mut changed = HashMap::new();
        if let Some(old) = old {
            // This seems to be about several items here, and one list should do for as many as possible.
            // (There can be very many of them, so looking at them takes no longer than the last list did.)
            changed = old.changed;
            for other in fs::read_dir(dir)?.flatten() {
                if asked.elapsed() > old.took {
                    break;
                }
                let is_new = !changed.contains_key(&other.ino());
                if is_new
                    && other.file_type().is_ok_and(|kind| !kind.is_dir())
                    && let Ok(m) = other.metadata()
                {
                    changed.insert(m.ino(), last_change(&m));
                }
            }
        }
        changed.insert(item.ino(), last_change(item));
        // (With the mount option `nocto`, the server isn't asked for the folder's state when that is opened.)
        look_anew(&dir.join("."))?;
        let number = |item: io::Result<fs::DirEntry>| item.map(|i| (i.file_name(), i.ino()));
        let numbers = fs::read_dir(dir)?.map(number).collect::<io::Result<_>>()?;
        #[cfg(test)]
        tests::refreshed(dir);
        Ok(List {
            numbers,
            changed,
            asked,
            took: asked.elapsed(),
        })
    }

    /// Does `item` still have this name? If it had lost it since then, it would have changed as well. (Only
    /// FAT drives don't note that. The folder's own time doesn't tell: along with a promise like the one
    /// below, Linux 7.1 goes by what it knew before, or by the clock of this computer.)
    fn goes_for(&self, name: &OsStr, item: &fs::Metadata) -> bool {
        let number = item.ino();
        let changed = self.changed.get(&number);
        self.numbers.get(name) == Some(&number) && changed == Some(&last_change(item))
    }
}

/// When the item itself last changed, which includes its names.
fn last_change(m: &fs::Metadata) -> (i64, i64) {
    (m.ctime(), m.ctime_nsec())
}

/// The kind of a drive that has the folder `dir`. If the system only says a part of it, it is one that
/// needs all the care there is.
fn kind_of(known: Option<String>, dir: &Path) -> io::Result<String> {
    if let Some(known) = known {
        return Ok(known);
    }
    let kind = match fs_kind(dir) {
        Some(NFS_SUPER_MAGIC) => "nfs4",
        Some(FUSE_SUPER_MAGIC) => "fuse.sshfs",
        Some(_) => "",
        None => {
            return Err(io::Error::other(
                "The system doesn't say what drive it is on",
            ));
        }
    };
    Ok(kind.into())
}

impl LastLook {
    pub fn at(&mut self, p: &Path) -> io::Result<fs::Metadata> {
        let drive = self.drive(p)?;
        #[cfg(test)]
        let drive = tests::kind(p).unwrap_or(drive);
        let [is_sshfs, is_nfs3, is_nfs4] = ["fuse.sshfs", "nfs", "nfs4"].map(|kind| drive == kind);
        if is_nfs3 || is_nfs4 {
            ask_by_name(p)?;
        }
        let now = look_anew(p)?;
        if is_nfs4 && !now.is_dir() {
            return self.by_list(p, now);
        }
        if !is_sshfs || !now.is_file() {
            return Ok(now);
        }
        // sshfs goes by what it knew up to 20 seconds ago, but it asks again for a file that is opened (and
        // mostly remembers the answer: see `Runner::take`). The kernel can refuse that by what it knew, too.
        if let Err(e) = open_to_look(p) {
            if e.kind() == ErrorKind::NotFound {
                return Err(e);
            }
            let why = format!("It can't be opened to find out whether it has changed: {e}");
            return Err(io::Error::new(e.kind(), why));
        }
        #[cfg(test)]
        tests::refreshed(p);
        look_anew(p)
    }

    /// The very last one, right before `p` is removed. On SMB, a file stays open for a second after it was
    /// read here, and this computer goes by that one, whoever has its name now. The server tells about what
    /// other computers do, but not about its own programs. If the file is opened in a way in which it wasn't
    /// lately, this computer has to ask for the one that has the name now, and it is an error if that is
    /// another one.
    pub fn at_last(&mut self, p: &Path) -> io::Result<fs::Metadata> {
        let now = self.at(p)?;
        let drive = self.drive(p)?;
        #[cfg(test)]
        let drive = tests::kind(p).unwrap_or(drive);
        if !["cifs", "smb3"].contains(&drive) || !now.is_file() {
            return Ok(now);
        }
        match open_with(p, libc::O_DSYNC).map_err(|e| (e.kind(), e)) {
            Err((ErrorKind::InvalidInput | ErrorKind::StaleNetworkFileHandle, _)) => {
                Err(just_changed())
            }
            // (what can't be read wasn't open either)
            Ok(_) | Err((ErrorKind::PermissionDenied, _)) => look_anew(p),
            Err((_, e)) => Err(e),
        }
    }

    pub fn is_on_sshfs(&mut self, p: &Path) -> io::Result<bool> {
        #[cfg(test)]
        if let Some(kind) = tests::kind(p) {
            return Ok(kind == "fuse.sshfs");
        }
        Ok(self.drive(p)? == "fuse.sshfs")
    }

    fn drive(&mut self, p: &Path) -> io::Result<&str> {
        let dir = p.parent().unwrap_or(p).join(".");
        let number = fs::metadata(&dir)?.dev();
        Ok(match self.drives.entry(number) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(new) => new.insert(kind_of(super::mounts::fs_type(number), &dir)?),
        })
    }

    /// An NFS 4 server can promise to tell before a file that was opened here is changed. While it does, this
    /// computer never asks for the file's name again, although another one can have renamed the file just
    /// before that and saved the next version under the old name. Only the list of the folder shows it.
    fn by_list(&mut self, p: &Path, mut now: fs::Metadata) -> io::Result<fs::Metadata> {
        let (dir, name) = (p.parent().unwrap_or(p), p.file_name().unwrap_or_default());
        // (A list is used again for a while, so that they take a twentieth of the time at most.)
        let is_new = |list: &List| list.asked.elapsed() < list.took * 20;
        let mut list = self.lists.remove(dir);
        let known = list.as_ref().filter(|list| is_new(list));
        let mut is_right = known.is_some_and(|list| list.goes_for(name, &now));
        for _ in 0..3 {
            if is_right {
                break;
            }
            let new = List::of(dir, &now, list)?;
            // The list can be out of date as well. A new one usually corrects the name, too.
            ask_by_name(p)?;
            now = look_anew(p)?;
            is_right = new.goes_for(name, &now);
            list = Some(new);
        }
        let listed = list.as_ref().and_then(|list| list.numbers.get(name));
        let is_listed = listed.is_some();
        self.lists.retain(|_, list| is_new(list));
        if let Some(list) = list {
            self.lists.insert(dir.to_path_buf(), list);
        }
        if is_right {
            return Ok(now);
        }
        // (For some servers, A is the same as a. Then the list has only one of them, and doesn't tell.)
        Err(match is_listed {
            true => just_changed(),
            false => io::Error::other(
                "The server has no item with exactly this name in its list; load the folder again",
            ),
        })
    }
}

fn just_changed() -> io::Error {
    io::Error::other("This item has just changed, maybe on another computer; try again later")
}

/// fsync a directory so the entries created in it are durable.
///
/// EINVAL/EOPNOTSUPP mean the file system cannot sync directories at all (some FUSE
/// file systems); there is nothing more we can do there, so that is not treated as a failure.
pub fn sync_dir(p: &Path) -> io::Result<()> {
    match File::open(p)?.sync_all() {
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(libc::EINVAL) | Some(libc::EOPNOTSUPP)
            ) =>
        {
            Ok(())
        }
        r => r,
    }
}

/// Whether everything was written that went into this file. A network drive can still run out of space after it
/// took the data; that it did is only said when the file is closed.
pub fn written(file: &File) -> io::Result<()> {
    #[cfg(test)]
    tests::has_room(&open_path(file))?;
    let again = file.try_clone()?.into_raw_fd();
    // SAFETY: it was just made, and nothing else has it
    match unsafe { libc::close(again) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

const NOT_CHECKED: &str = "It can't be checked whether the drive took everything";

/// The same for what other programs write to a drive. Some of them (bsdtar, unzip) don't look whether a file
/// could be closed, and say that all went well.
pub struct WriteCheck {
    is_fuse: bool,
    /// The folder, open since before they started, if it is on a network drive.
    open: Option<File>,
}

impl WriteCheck {
    /// For what they write into this folder from now on.
    pub fn start(folder: &Path) -> io::Result<WriteCheck> {
        let kind = super::mounts::fs_type(fs::metadata(folder)?.dev());
        #[cfg(test)]
        let kind = tests::kind(&fs::canonicalize(folder).unwrap())
            .map(str::to_owned)
            .or(kind);
        let kind = kind.unwrap_or_default();
        // (Not on local drives, which are "fuseblk" with FUSE: they say at once what doesn't fit, and would have to
        // write out everything that other programs have saved there.)
        // (virtiofs: a folder of the computer that this one runs in)
        let is_remote = [
            "nfs", "nfs4", "cifs", "smb3", "ceph", "9p", "afs", "virtiofs",
        ]
        .contains(&&*kind);
        let check = WriteCheck {
            is_fuse: kind == "fuse" || kind.starts_with("fuse."),
            open: is_remote.then(|| File::open(folder)).transpose()?,
        };
        // (an error from before that nobody has asked for would come now)
        let _ = check.errors();
        Ok(check)
    }

    /// The error of a write to the network drive since this was last asked, if there was one. The kernel keeps
    /// it for everyone who had something open there.
    fn errors(&self) -> io::Result<()> {
        let Some(open) = &self.open else {
            return Ok(());
        };
        // SAFETY: the file is open.
        match unsafe { libc::syncfs(open.as_raw_fd()) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    /// Whether the drive took everything. `folders`: files can be made in one of these there.
    pub fn finish(self, folders: &[&Path]) -> io::Result<()> {
        self.errors()?;
        #[cfg(test)]
        if self.open.is_some() {
            tests::has_room(folders[0])?;
        }
        if !self.is_fuse {
            return Ok(());
        }
        // With sshfs, the error is gone. But where something didn't fit, this doesn't either.
        let mut data = vec![0; 256 << 10];
        File::open("/dev/urandom")?.read_exact(&mut data)?;
        let mut result = Err(io::Error::other(NOT_CHECKED));
        for folder in folders {
            let p = super::ops::temp_name(folder, "room".as_ref());
            #[cfg(not(test))]
            let file = File::create_new(&p);
            #[cfg(test)]
            let file = tests::create_new(&p);
            let mut file = match file.map_err(|e| (e.raw_os_error(), e)) {
                Ok(file) => file,
                // (folders may be made there, but no files)
                Err((Some(libc::EACCES), _)) => continue,
                // (that is what sshfs makes of all other errors of the server. Some drives are so full that
                // not even an empty file fits.)
                Err((Some(libc::EPERM), _)) => {
                    let full = "The drive takes no more files, so it may be full";
                    result = Err(io::Error::other(full));
                    continue;
                }
                Err((_, e)) => return Err(e),
            };
            let fits = file.write_all(&data).and_then(|()| written(&file));
            super::ops::remove_unfinished(&p, file, Drive::ByName)?;
            return fits;
        }
        result
    }
}

const FUSE_SUPER_MAGIC: i64 = 0x6573_5546;
const NFS_SUPER_MAGIC: i64 = 0x6969;

/// The number of the kind of file system that holds `p`.
fn fs_kind(p: &Path) -> Option<i64> {
    #[cfg(test)]
    if let Some(kind) = tests::kind(p) {
        return match kind {
            "?" => None,
            _ if kind.starts_with("fuse") => Some(FUSE_SUPER_MAGIC),
            _ if kind.starts_with("nfs") => Some(NFS_SUPER_MAGIC),
            "vfat" => Some(0x4d44),
            _ => Some(0),
        };
    }
    let c = cpath(p).ok()?;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: valid C string and a properly sized, writable statfs struct.
    let known = unsafe { libc::statfs(c.as_ptr(), &mut st) } == 0;
    known.then_some(st.f_type as i64)
}

/// Does the file system holding `p` lack Unix permission bits (FAT, exFAT, NTFS via the
/// kernel driver)? There `chmod` fails or is meaningless by design, which is not a
/// preservation failure worth reporting (every file manager loses the mode on a FAT stick).
pub fn lacks_unix_perms(p: &Path) -> bool {
    const MSDOS_SUPER_MAGIC: i64 = 0x4d44;
    const EXFAT_SUPER_MAGIC: i64 = 0x2011_BAB0;
    const NTFS_SB_MAGIC: i64 = 0x5346_544e;
    matches!(
        fs_kind(p),
        Some(MSDOS_SUPER_MAGIC | EXFAT_SUPER_MAGIC | NTFS_SB_MAGIC)
    )
}

/// Does this error say that a drive has no permissions? That is so for phones and SMB in GNOME's network
/// folders.
pub fn has_no_perms(e: &io::Error) -> bool {
    e.raw_os_error() == Some(libc::EOPNOTSUPP)
}

/// Is the file system holding `p` a program (FUSE)?
pub fn is_fuse(p: &Path) -> bool {
    fs_kind(p) == Some(FUSE_SUPER_MAGIC)
}

/// The same, or the system doesn't say.
pub fn can_be_fuse(p: &Path) -> bool {
    fs_kind(p).is_none_or(|kind| kind == FUSE_SUPER_MAGIC)
}

/// Is `p` on an NFS server, as far as we know?
pub fn can_be_nfs(p: &Path) -> bool {
    fs_kind(p).is_none_or(|kind| kind == NFS_SUPER_MAGIC)
}

/// Does a file get the date that is meant for a link to it, on the drive with the folder `dir`? That is
/// so with SFTP: these programs pass on the path of the link, and the server follows it. (If the system
/// doesn't say what it is, that could be one.)
pub fn dates_follow_links(dir: &Path) -> bool {
    if fs_kind(dir).is_some_and(|kind| kind != FUSE_SUPER_MAGIC) {
        return false;
    }
    mounted_as(dir).is_none_or(|kind| {
        ["fuse.sshfs", "fuse.gvfsd-fuse", "fuse.kio-fuse"].contains(&kind.as_str())
    })
}

/// Which program (FUSE) provides the drive with the folder `dir`, such as "fuse.sshfs".
pub fn fuse_kind(dir: &Path) -> Option<String> {
    is_fuse(dir).then(|| mounted_as(dir)).flatten()
}

/// What the drive with the folder `dir` was mounted as, if the system says so.
fn mounted_as(dir: &Path) -> Option<String> {
    let kind = fs::metadata(dir).ok();
    let kind = kind.and_then(|m| super::mounts::fs_type(m.dev()));
    #[cfg(test)]
    let kind = match tests::kind(dir) {
        Some(known) => Some(known.to_owned()).filter(|kind| !kind.ends_with('?')),
        None => kind,
    };
    kind
}

// ---------------------------------------------------------------------------------------------
// Extended attributes

/// One end of an xattr copy: an open file descriptor (regular files, race-free) or a path
/// accessed with the `l*` calls (directories, symlinks; never follows a final symlink).
#[derive(Clone, Copy)]
pub enum XEnd<'a> {
    Fd(RawFd),
    Path(&'a CStr),
}

/// Call a size-probing libc function (`*listxattr`, `*getxattr`) until the buffer fits.
fn read_var(mut f: impl FnMut(*mut libc::c_void, usize) -> isize) -> io::Result<Vec<u8>> {
    for _ in 0..8 {
        let n = f(std::ptr::null_mut(), 0);
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buf = vec![0u8; n as usize];
        if n == 0 {
            return Ok(buf);
        }
        let m = f(buf.as_mut_ptr().cast(), buf.len());
        if m < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::ERANGE) {
                continue; // grew between the two calls
            }
            return Err(e);
        }
        buf.truncate(m as usize);
        return Ok(buf);
    }
    Err(io::Error::from_raw_os_error(libc::ERANGE))
}

fn list(end: XEnd) -> io::Result<Vec<u8>> {
    // SAFETY (all branches): fd/path are valid for the call; buffer pointer and length match.
    read_var(|buf, len| unsafe {
        match end {
            XEnd::Fd(fd) => libc::flistxattr(fd, buf.cast(), len),
            XEnd::Path(p) => libc::llistxattr(p.as_ptr(), buf.cast(), len),
        }
    })
}

fn get(end: XEnd, name: &CStr) -> io::Result<Vec<u8>> {
    read_var(|buf, len| unsafe {
        match end {
            XEnd::Fd(fd) => libc::fgetxattr(fd, name.as_ptr(), buf, len),
            XEnd::Path(p) => libc::lgetxattr(p.as_ptr(), name.as_ptr(), buf, len),
        }
    })
}

fn set(end: XEnd, name: &CStr, val: &[u8]) -> io::Result<()> {
    // SAFETY: valid fd/path and name; `val` is a live slice of the given length.
    let r = unsafe {
        match end {
            XEnd::Fd(fd) => libc::fsetxattr(fd, name.as_ptr(), val.as_ptr().cast(), val.len(), 0),
            XEnd::Path(p) => {
                libc::lsetxattr(p.as_ptr(), name.as_ptr(), val.as_ptr().cast(), val.len(), 0)
            }
        }
    };
    if r == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The attributes that Windows sees, for items on SMB shares. An item with `HIDDEN` isn't shown there.
const DOS_ATTRIBUTES: &CStr = c"user.cifs.dosattrib";
const HIDDEN: u32 = 0x2;

/// Those of the item at `path`, if it is on such a share, and its mode.
fn dos_attributes(path: &CStr) -> Option<(u32, u32)> {
    let known = || {
        let known = get(XEnd::Path(path), DOS_ATTRIBUTES).ok()?;
        Some(u32::from_ne_bytes(known.try_into().ok()?))
    };
    // On other drives nothing has them. On a share, they can have changed with the name.
    known()?;
    let mode = ask_anew(libc::AT_FDCWD, path).ok()?;
    Some((known()?, mode))
}

pub fn is_hidden_on_windows(p: &Path) -> bool {
    let path = cpath(p).ok();
    let attributes = path.and_then(|path| dos_attributes(&path));
    attributes.is_some_and(|(now, _)| now & HIDDEN != 0)
}

/// Let Windows show the item `p` again, which had a dot in front of its name for a moment. Samba hides
/// such names from Windows, and two kinds of items stay hidden when they get another one: files that
/// already were on the share, and whatever was made read-only meanwhile.
pub fn show_on_windows(p: &Path) {
    const NORMAL: u32 = 0x80; // (nothing else)
    let Ok(path) = cpath(p) else { return };
    let (now, mode) = match dos_attributes(&path) {
        Some((now, mode)) if now & HIDDEN != 0 => (now, mode),
        _ => return,
    };
    let shown = match now & !HIDDEN {
        0 => NORMAL,
        rest => rest,
    };
    // (those of a read-only item can't be changed)
    let set_mode = |mode: u32| {
        let mode = fs::Permissions::from_mode(mode & 0o7777);
        let _ = open_to_look(p).and_then(|item| item.set_permissions(mode));
    };
    let read_only = mode & 0o222 == 0;
    if read_only {
        set_mode(mode | 0o200);
    }
    let _ = set(XEnd::Path(&path), DOS_ATTRIBUTES, &shown.to_ne_bytes());
    if read_only {
        set_mode(mode);
    }
}

/// Attributes whose loss is worth a warning: user data (`user.*`) and POSIX ACLs and other
/// `system.*` attributes. `security.*` (SELinux/SMACK labels, capabilities) and `trusted.*`
/// are attempted but failures are expected for unprivileged users and policy-dependent, so
/// they are not reported. `value`: what it says, if that could be read. `mode`: gives that of the item,
/// if it says all about who may use the copy.
fn matters(name: &[u8], value: Option<&[u8]>, mode: impl Fn() -> Option<u32>) -> bool {
    let says_more = |start: usize| {
        let list = value.and_then(|value| value.get(start..));
        list.and_then(|list| is_only_the_mode(list, mode()?)) != Some(true)
    };
    match name {
        // An NFS 4 server lists one for every file, and other drives don't take them.
        b"system.nfs4_acl" => says_more(0),
        // (the same with flags in front, and what the server logs)
        b"system.nfs4_dacl" => says_more(4),
        b"system.nfs4_sacl" => false,
        _ => name.starts_with(b"user.") || name.starts_with(b"system."),
    }
}

/// Whether an access list of NFS 4 (RFC 7530, 6.2.1) says no more than the permission bits in `mode`.
/// A list can also name somebody, say what new items in a folder get, allow just a part of what a bit
/// allows, such as to append, or be about something that no bit is about. `None`: it is cut off.
fn is_only_the_mode(list: &[u8], mode: u32) -> Option<bool> {
    const DENY: u32 = 1; // (0 allows, others log)
    const GROUP: u32 = 0x40;
    const INHERITED: u32 = 0x80;
    const READ: u32 = 0x1;
    const WRITE: u32 = 0x2 | 0x4; // (0x4: append)
    const RUN: u32 = 0x20;
    const DELETE_IN_IT: u32 = 0x40;
    // To read the attributes and the list, which everyone may, and to wait until something is saved.
    const ALWAYS: u32 = 0x8 | 0x80 | 0x2_0000 | 0x10_0000;
    // To write the attributes and change the list, which its owner may.
    const OF_THE_OWNER: u32 = 0x10 | 0x100 | 0x4_0000;
    const BITS: u32 = READ | WRITE | RUN | DELETE_IN_IT;
    let number = |at: usize| Some(u32::from_be_bytes(*list.get(at..)?.first_chunk()?));
    // For the owner, the group and everyone. The first entry about a right counts.
    let (mut decided, mut allowed) = ([0; 3], [0; 3]);
    let mut at = 4;
    for _ in 0..number(0)? {
        let [kind, flags, rights] = [number(at)?, number(at + 4)?, number(at + 8)?];
        let length = number(at + 12)? as usize;
        // (No bit is about anything else, such as deleting the item.)
        let (whose, usual) = match list.get(at + 16..)?.get(..length)? {
            b"OWNER@" => (0..1, BITS | ALWAYS | OF_THE_OWNER),
            b"GROUP@" => (1..2, BITS | ALWAYS),
            b"EVERYONE@" => (0..3, BITS | ALWAYS),
            _ => return Some(false),
        };
        let usual = if kind == DENY { BITS } else { usual };
        if rights & !usual != 0 || kind > DENY || flags & !(GROUP | INHERITED) != 0 {
            return Some(false);
        }
        for who in whose {
            if kind != DENY {
                allowed[who] |= rights & !decided[who];
            }
            decided[who] |= rights;
        }
        at += 16 + length.next_multiple_of(4);
    }
    Some((0..3).all(|who| {
        let bits = mode >> (6 - 3 * who);
        let fits = |bit, right| allowed[who] & right == if bits & bit != 0 { right } else { 0 };
        // Who may write into a folder may also delete what is in it if the list doesn't mention that.
        let deleting = decided[who] & DELETE_IN_IT == 0 || fits(0o2, DELETE_IN_IT);
        fits(0o4, READ) && fits(0o2, WRITE) && fits(0o1, RUN) && deleting
    }))
}

/// Give the copy `dst` this attribute of an item that has `mode`. Returns why that didn't work, if it
/// matters.
fn put(dst: XEnd, name: &CStr, val: &[u8], mode: u32) -> Option<io::Error> {
    let e = set(dst, name, val).err()?;
    let has_none = |name| matches!(get(dst, name), Err(e) if no_acl(&e));
    // The mode says it all if the drive has no lists like that one, and if the copy didn't get one of
    // another kind from its folder: that one can let others in.
    let mode = || (no_acl(&e) && has_none(ACL) && has_none(DEFAULT_ACL)).then_some(mode);
    matters(name.to_bytes(), Some(val), mode).then_some(e)
}

/// Copy all extended attributes from `src`, which has `mode`, to `dst`. Returns a human-readable
/// warning per failure class that matters (empty = everything relevant was copied).
pub fn copy_xattrs(src: XEnd, dst: XEnd, mode: u32) -> Vec<String> {
    let names = match list(src) {
        Ok(n) => n,
        // the source file system has no xattrs at all: nothing to copy
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(libc::EOPNOTSUPP) | Some(libc::ENOSYS)
            ) =>
        {
            return Vec::new();
        }
        Err(e) => {
            return vec![format!(
                "Extended attributes could not be read: {}",
                super::ops::io_msg(&e)
            )];
        }
    };
    let mut failed: Vec<String> = Vec::new();
    let mut reason = String::new();
    for raw in names.split(|&b| b == 0).filter(|n| !n.is_empty()) {
        let Ok(name) = CString::new(raw) else {
            continue;
        };
        let val = match get(src, &name) {
            Ok(v) => v,
            Err(e) if e.raw_os_error() == Some(libc::ENODATA) => continue, // removed meanwhile
            Err(e) => {
                if matters(raw, None, || None) {
                    failed.push(String::from_utf8_lossy(raw).into_owned());
                    reason = super::ops::io_msg(&e);
                }
                continue;
            }
        };
        if let Some(e) = put(dst, &name, &val, mode) {
            failed.push(String::from_utf8_lossy(raw).into_owned());
            reason = if e.raw_os_error() == Some(libc::EOPNOTSUPP) {
                "not supported by the destination".to_string()
            } else {
                super::ops::io_msg(&e)
            };
        }
    }
    if failed.is_empty() {
        Vec::new()
    } else {
        vec![format!(
            "Extended attributes not copied ({}): {reason}",
            failed.join(", ")
        )]
    }
}

const ACL: &CStr = c"system.posix_acl_access";
const DEFAULT_ACL: &CStr = c"system.posix_acl_default";

/// The access ACL of an open file, if it has more access rules than its permission bits.
pub fn access_acl(file: &File) -> io::Result<Option<Vec<u8>>> {
    read_acl(file, ACL)
}

fn read_acl(f: &File, name: &CStr) -> io::Result<Option<Vec<u8>>> {
    match get(XEnd::Fd(f.as_raw_fd()), name) {
        Ok(acl) => Ok(Some(acl)),
        Err(e) if no_acl(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Who may do what with a file or folder: permission bits, the group they mean, and access control
/// lists.
#[derive(Clone, Debug, PartialEq)]
pub struct Access {
    pub mode: u32,
    /// `None`: nobody but the owner has access.
    group: Option<u32>,
    acl: Option<Vec<u8>>,
    /// (what new items in a folder get)
    default_acl: Option<Vec<u8>>,
}

impl Access {
    pub fn of(f: &File) -> io::Result<Access> {
        let meta = f.metadata()?;
        Ok(Access {
            mode: meta.mode() & 0o7777,
            group: Some(meta.gid()),
            acl: access_acl(f)?,
            default_acl: read_acl(f, DEFAULT_ACL)?,
        })
    }

    /// Only the owner.
    pub fn private() -> Access {
        Access {
            mode: 0o700,
            group: None,
            acl: None,
            default_acl: None,
        }
    }

    /// Give `f` exactly this access, also without the lists it may have got from its folder. When
    /// a part of it can't be kept, `f` is left with narrower permissions, never with wider ones,
    /// and the reason is returned.
    pub fn give_to(&self, f: &File) -> io::Result<()> {
        let chmod = |mode| f.set_permissions(fs::Permissions::from_mode(mode));
        // private until everything is in place (this also masks a list from the folder)
        let owner = self.mode & 0o700;
        chmod(owner | 0o600)?;
        let only_owner = |e: io::Error| chmod(owner).and(Err(e));

        let group = match self.group {
            Some(group) if f.metadata()?.gid() != group => {
                std::os::unix::fs::fchown(f, None, Some(group))
            }
            _ => Ok(()),
        };
        let group = match group {
            // (the lists have rights for the group, too)
            Err(e) if self.acl.is_some() || self.default_acl.is_some() => return only_owner(e),
            group => group,
        };
        for (name, list) in [(DEFAULT_ACL, &self.default_acl), (ACL, &self.acl)] {
            let done = match list {
                Some(list) => set(XEnd::Fd(f.as_raw_fd()), name, list),
                // SAFETY: valid open descriptor and NUL-terminated name.
                None => match unsafe { libc::fremovexattr(f.as_raw_fd(), name.as_ptr()) } {
                    0 => Ok(()),
                    _ => Err(io::Error::last_os_error()),
                },
            };
            match done {
                Err(e) if list.is_some() || !no_acl(&e) => return only_owner(e),
                _ => {}
            }
        }
        match group {
            Err(e) if without_group(self.mode) != self.mode => {
                chmod(without_group(self.mode)).and(Err(e))
            }
            // (or it could do no more and no less than everyone)
            _ => chmod(self.mode),
        }
    }
}

/// Give the file `dst` the access rules of the file `src`, but not setuid, setgid and sticky.
pub fn copy_access(src: &File, dst: &File) -> io::Result<()> {
    dst.set_permissions(fs::Permissions::from_mode(0o600))?;
    let mut access = Access::of(src)?;
    access.mode &= 0o777;
    access.give_to(dst)
}

/// Permission bits for a file whose group could not be kept. Members of the old group now
/// count as "others" and members of the new group did before, so both get only what both had.
/// (In a folder with the sticky bit, they can't remove what isn't theirs.)
fn without_group(mode: u32) -> u32 {
    let both = (mode >> 3) & mode & 0o7;
    mode & 0o1700 | both << 3 | both
}

/// Neither this file nor (maybe) its file system has access control lists.
fn no_acl(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::ENODATA | libc::EOPNOTSUPP | libc::ENOSYS)
    )
}

/// Path → C string for the `l*xattr` calls.
pub fn cpath(p: &Path) -> io::Result<CString> {
    CString::new(p.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "path contains NUL"))
}

#[cfg(test)]
pub fn set_xattr_for_test(p: &Path, name: &str, val: &[u8]) -> io::Result<()> {
    let c = cpath(p)?;
    let n = CString::new(name).unwrap();
    set(XEnd::Path(&c), &n, val)
}

#[cfg(test)]
pub fn get_xattr_for_test(p: &Path, name: &str) -> io::Result<Vec<u8>> {
    let c = cpath(p)?;
    let n = CString::new(name).unwrap();
    get(XEnd::Path(&c), &n)
}

/// An ACL with these entries (tag, permission bits, user or group).
#[cfg(test)]
pub fn acl_for_test(entries: &[(u16, u16, u32)]) -> Vec<u8> {
    let mut v = 2u32.to_le_bytes().to_vec();
    for (tag, perm, id) in entries {
        v.extend(tag.to_le_bytes());
        v.extend(perm.to_le_bytes());
        v.extend(id.to_le_bytes());
    }
    v
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Stand in for folders on drives of another kind ("fuse…", or NFS).
    static KINDS: std::sync::Mutex<Vec<(PathBuf, &str)>> = std::sync::Mutex::new(vec![]);
    pub(super) fn kind(p: &Path) -> Option<&'static str> {
        let real = fs::canonicalize(p).unwrap_or_default();
        let kinds = KINDS.lock().unwrap();
        // (the way into an open folder)
        let open = p.parent().filter(|dir| dir.starts_with("/proc/self/fd"));
        let open = open.and_then(|dir| fs::read_link(dir).ok());
        let p = open.as_deref().unwrap_or(p);
        let is_in = |dir: &PathBuf| p.starts_with(dir) || real.starts_with(dir);
        let known = kinds.iter().find(|(dir, _)| is_in(dir));
        known.map(|(_, kind)| *kind)
    }
    pub fn stand_in(dir: PathBuf, kind: &'static str) {
        KINDS.lock().unwrap().push((dir, kind));
    }

    /// It can get too long by a move to the Trash.
    #[test]
    fn a_folder_with_a_path_that_is_too_long_is_deleted() {
        // (or one of the folders in it is moved away as soon as something in the last one is gone)
        for moves in [false, true] {
            let name = format!("filespace-long-{}-{}", std::process::id(), "x".repeat(100));
            let dir = std::env::temp_dir().join(name);
            let away = dir.with_extension("away");
            let _ = [&dir, &away].map(fs::remove_dir_all);
            fs::create_dir(&dir).unwrap();
            // (it can still be read through the open folder)
            let name = "x".repeat(201);
            let mut at = pin_dir(&dir).unwrap();
            for _ in 0..20 {
                fs::create_dir(at.1.join(&name)).unwrap();
                at = pin_dir(&at.1.join(&name)).unwrap();
                for file in ["a", "b"] {
                    fs::write(at.1.join(file), "").unwrap();
                }
            }
            let left = || fs::read_dir(&at.1).unwrap().count();
            let found = fs::metadata(&dir).unwrap();
            let gone = std::cell::Cell::new(0);
            let count = |_: &fs::Metadata| {
                gone.set(gone.get() + 1);
                if moves && left() == 1 {
                    fs::rename(dir.join(&name), &away).unwrap();
                }
            };
            let done = remove_dir_tree_while(&dir, (found.dev(), found.ino()), &count, &|| true);
            if moves {
                assert_eq!(done.unwrap_err().to_string(), MOVED);
                assert_eq!((gone.get(), left()), (2 * 20 - 1, 1));
                remove_dir_tree(&away, None, false).unwrap();
                fs::remove_dir(&dir).unwrap();
            } else {
                done.unwrap();
                assert_eq!(gone.get(), 3 * 20);
                assert!(!dir.exists());
            }
        }
    }

    /// Even if it is empty, as the folder is by then.
    #[test]
    fn what_takes_the_place_of_a_folder_just_before_it_is_removed_stays() {
        for replaced in ["", "sub"] {
            let dir = std::env::temp_dir().join(format!("filespace-last-{}", std::process::id()));
            let away = dir.with_extension("away");
            let _ = [&dir, &away].map(fs::remove_dir_all);
            fs::create_dir_all(dir.join("sub")).unwrap();
            fs::write(dir.join("sub/file"), "").unwrap();
            let found = fs::metadata(&dir).unwrap();
            let at = dir.join(replaced);
            let gone = |last: &fs::Metadata| {
                if last.is_dir() == replaced.is_empty() {
                    fs::rename(&at, &away).unwrap();
                    fs::create_dir(&at).unwrap();
                }
            };
            let done = remove_dir_tree_while(&dir, (found.dev(), found.ino()), &gone, &|| true);
            assert_eq!(done.unwrap_err().to_string(), MOVED);
            assert!(at.exists() && away.exists());
            for dir in [&dir, &away] {
                fs::remove_dir_all(dir).unwrap();
            }
        }
    }

    /// It isn't for sure any more that it is to be deleted.
    #[test]
    fn a_folder_that_is_moved_away_stays_read_only() {
        let dir = std::env::temp_dir().join(format!("filespace-locked-{}", std::process::id()));
        let away = dir.with_extension("away");
        // (the folder itself, and one in it)
        for moved in ["", "a"] {
            let locked = |f: &Path, mode| fs::set_permissions(f, fs::Permissions::from_mode(mode));
            fs::create_dir_all(dir.join("a/b/c")).unwrap();
            for folder in ["a/b/c", "a/b", "a"].map(|f| dir.join(f)) {
                locked(&folder, 0o500).unwrap();
            }
            let found = fs::metadata(&dir).unwrap();
            let at = dir.join(moved);
            let mode = |f: PathBuf| fs::metadata(f).unwrap().mode() & 0o777;
            let go_on = || {
                // (it looks at what is in this one next)
                if !away.exists() && mode(dir.join("a")) == 0o700 {
                    fs::rename(&at, &away).unwrap();
                }
                true
            };
            let done = remove_dir_tree_while(&dir, (found.dev(), found.ino()), &|_| (), &go_on);
            assert_eq!(done.unwrap_err().to_string(), MOVED);
            let a = away.join(if moved.is_empty() { "a" } else { "" });
            assert_eq!(["b", "b/c"].map(|f| mode(a.join(f))), [0o500; 2], "{moved}");
            for folder in ["", "b", "b/c"].map(|f| a.join(f)) {
                locked(&folder, 0o700).unwrap();
            }
            fs::remove_dir_all(&away).unwrap();
            let _ = fs::remove_dir_all(&dir);
        }
    }

    /// On a slow drive, even a look at the rest of a large folder can take minutes.
    #[test]
    fn a_folder_is_not_looked_at_any_further_once_the_user_cancels() {
        use std::cell::Cell;
        let dir = std::env::temp_dir().join(format!("filespace-stop-{}", std::process::id()));
        for stop_at in 1.. {
            let _ = fs::remove_dir_all(&dir);
            for folder in ["", "a", "a/b"].map(|f| dir.join(f)) {
                for n in 0..5 {
                    fs::create_dir_all(folder.join(format!("empty {n}"))).unwrap();
                    fs::write(folder.join(n.to_string()), "").unwrap();
                }
            }
            let count = || walkdir::WalkDir::new(&dir).into_iter().count();
            let made = count();
            let (asked, told, left) = (Cell::new(0), Cell::new(0), Cell::new(made));
            let said = |found: &fs::Metadata| (found.is_dir(), found.ino());
            let inside = walkdir::WalkDir::new(&dir).min_depth(1).into_iter();
            let all: std::collections::HashSet<_> = inside
                .map(|e| said(&e.unwrap().metadata().unwrap()))
                .collect();
            let deleted = std::cell::RefCell::new(all.clone());
            deleted.borrow_mut().clear();
            let go_on = || {
                asked.set(asked.get() + 1);
                // (the last thing in a folder, and the folder)
                assert!(left.replace(count()) <= count() + 2);
                asked.get() < stop_at
            };
            let gone = |found: &fs::Metadata| {
                assert!(deleted.borrow_mut().insert(said(found)));
                told.set(told.get() + 1);
                assert_eq!(count(), made - told.get());
            };
            let found = fs::metadata(&dir).unwrap();
            let id = (found.dev(), found.ino());
            let result = remove_dir_tree_while(&dir, id, &gone, &go_on);
            if asked.get() < stop_at {
                result.unwrap();
                assert!(!dir.exists());
                assert_eq!(*deleted.borrow(), all);
                // It looks at everything in it for another drive, for closed folders, for another drive in those, and
                // to delete it, and then at the folders again, before and after it empties them, and at last at itself.
                let inside = made - 1;
                let folders = inside - 3 * 5;
                assert_eq!(asked.get(), 4 * inside + 2 * folders + 1);
                return;
            }
            assert_eq!(result.unwrap_err().kind(), ErrorKind::Interrupted);
            assert_eq!(count(), left.get());
            // (it can be in a folder of a folder of the folder)
            let more = asked.get() - stop_at;
            assert!(more < 4, "{more} more after {stop_at}");
        }
    }

    /// Stand in for folders on network drives that are full.
    static FULL: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(vec![]);
    pub fn fill(dir: &Path) {
        FULL.lock().unwrap().push(fs::canonicalize(dir).unwrap());
    }
    pub(super) fn has_room(p: &Path) -> io::Result<()> {
        let p = fs::canonicalize(p)?;
        match FULL.lock().unwrap().iter().any(|dir| p.starts_with(dir)) {
            true => Err(io::Error::from_raw_os_error(libc::ENOSPC)),
            false => Ok(()),
        }
    }

    /// Stand in for folders in which a server makes no more files, without the right reason.
    static NO_FILES: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(vec![]);
    pub(super) fn create_new(p: &Path) -> io::Result<File> {
        let dir = fs::canonicalize(p.parent().unwrap())?;
        match NO_FILES.lock().unwrap().contains(&dir) {
            true => Err(io::Error::from_raw_os_error(libc::EPERM)),
            false => File::create_new(p),
        }
    }

    /// Stand in for names that this computer takes for those of other files, until it has opened them,
    /// asked an NFS 3 server for them or listed their folder that often.
    pub static OUTDATED: std::sync::Mutex<Vec<(PathBuf, PathBuf, usize)>> =
        std::sync::Mutex::new(vec![]);
    pub(super) fn seen(p: &Path) -> PathBuf {
        let all = OUTDATED.lock().unwrap();
        let other = all.iter().find(|(name, ..)| name == p);
        other.map_or(p, |(_, other, _)| other).to_path_buf()
    }
    pub(super) fn refreshed(p: &Path) {
        let mut all = OUTDATED.lock().unwrap();
        for (_, _, times) in all.iter_mut().filter(|(name, ..)| name.starts_with(p)) {
            *times -= 1;
        }
        all.retain(|(_, _, times)| *times > 0);
        drop(all);
        let deeds = MEANWHILE.lock().unwrap().clone();
        for (name, done) in deeds.iter().filter(|(name, _)| name.parent() == Some(p)) {
            done(name);
        }
    }

    /// Stand in for files on SMB that are still open here, because this isn't the first time that they are
    /// opened in this way.
    static OPEN: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(vec![]);
    pub(super) fn is_open(p: &Path) -> bool {
        let mut all = OPEN.lock().unwrap();
        let is_open = all.iter().any(|name| name == p);
        all.push(p.to_path_buf());
        is_open
    }

    /// Stand in for what another computer does to a file each time its folder is listed.
    pub static MEANWHILE: std::sync::Mutex<Vec<Deed>> = std::sync::Mutex::new(vec![]);
    type Deed = (PathBuf, fn(&Path));

    const LONG: Duration = Duration::from_secs(60);

    /// Have all lists used again, as if they had taken long.
    pub fn keep_lists(look: &mut LastLook) {
        for list in look.lists.values_mut() {
            list.took = LONG;
        }
    }

    #[test]
    fn a_last_look_finds_what_another_computer_has_saved() {
        let temp = tempfile::tempdir().unwrap();
        const NEVER: usize = usize::MAX;
        for (kind, times, is_found) in [
            ("nfs", 1, true),
            ("nfs4", 1, true),
            ("nfs4", NEVER, false),
            ("fuse.sshfs", 1, true),
            ("cifs", NEVER, false),
        ] {
            let dir = temp.path().join(format!("{kind}{times}"));
            fs::create_dir(&dir).unwrap();
            stand_in(dir.clone(), kind);
            let [a, old, link, folder] = ["a", "a~", "link", "folder"].map(|name| dir.join(name));
            fs::write(&old, "old").unwrap();
            fs::write(&a, "new").unwrap();
            std::os::unix::fs::symlink("gone", &link).unwrap();
            fs::create_dir(&folder).unwrap();
            let mut look = LastLook::default();
            let mut number = |p: &Path| look.at_last(p).map(|m| m.ino());
            let is = |p: &Path| fs::symlink_metadata(p).unwrap().ino();
            // (some don't let us open them)
            if kind == "cifs" {
                fs::set_permissions(&old, fs::Permissions::from_mode(0o000)).unwrap();
            }
            for p in [&a, &old, &link, &folder] {
                assert_eq!(number(p).unwrap(), is(p), "{kind}");
            }
            OUTDATED
                .lock()
                .unwrap()
                .push((a.clone(), old.clone(), times));
            assert_eq!(look_anew(&a).unwrap().ino(), is(&old));
            // (after a second)
            OPEN.lock().unwrap().retain(|name| *name != a);
            assert_eq!(number(&a).ok(), is_found.then(|| is(&a)), "{kind}");
            // gone, or a name that an NFS server takes for another one (sshfs only remembers it, and on SMB
            // it would have to be the file that was opened)
            let [gone, other] = ["b", "A"].map(|name| dir.join(name));
            let outdated = (other.clone(), old.clone(), NEVER);
            OUTDATED.lock().unwrap().push(outdated);
            let kinds = [gone, other].map(|p| number(&p).map_err(|e| e.kind()));
            let other = match kind {
                "nfs" => Ok(is(&old)),
                "fuse.sshfs" => Err(ErrorKind::NotFound),
                // (the list of the server has another one)
                _ => Err(ErrorKind::Other),
            };
            assert_eq!(kinds, [Err(ErrorKind::NotFound), other], "{kind}");
            // or one that can't be opened, which sshfs doesn't ask for again
            if kind == "fuse.sshfs" {
                fs::set_permissions(&a, fs::Permissions::from_mode(0o200)).unwrap();
                let outdated = (a.clone(), old.clone(), 1);
                OUTDATED.lock().unwrap().push(outdated);
                let e = number(&a).unwrap_err();
                assert_eq!(e.kind(), ErrorKind::PermissionDenied);
                assert!(e.to_string().contains("find out whether"), "{e}");
            }
        }
    }

    #[test]
    fn a_name_counts_as_asked_for_only_if_the_kernel_has_looked() {
        let temp = tempfile::tempdir().unwrap();
        let [there, gone] = ["there", "gone"].map(|name| temp.path().join(name));
        fs::write(&there, "").unwrap();
        for p in [&there, &gone] {
            ask_by_name(p).unwrap();
        }
        assert!(!gone.exists());
        let e = ask_by_name(&there.join("below")).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::NotADirectory);
        for (error, if_there, if_gone) in [
            (libc::EEXIST, true, true),
            (libc::EXDEV, true, true),
            (libc::EROFS, true, true),
            (libc::ENOENT, true, true),
            (libc::EPERM, false, true),
            (libc::EIO, false, false),
            (libc::EACCES, false, false),
            (libc::ENOSYS, false, false),
        ] {
            let e = io::Error::from_raw_os_error(error);
            let asked = [&there, &gone].map(|p| has_asked(&e, p));
            assert_eq!(asked, [if_there, if_gone], "{e}");
        }
        // and a drive of an unknown kind is looked at the most careful way
        for (is, kind) in [("nfs", "nfs4"), ("fuse", "fuse.sshfs")] {
            let dir = temp.path().join(is);
            stand_in(dir.clone(), is);
            assert_eq!(kind_of(None, &dir).unwrap(), kind);
            assert_eq!(kind_of(Some("nfs".into()), &dir).unwrap(), "nfs");
        }
        assert_eq!(kind_of(None, temp.path()).unwrap(), "");
        // (nothing is removed from one that nobody knows)
        stand_in(temp.path().join("none"), "?");
        assert!(kind_of(None, &temp.path().join("none")).is_err());
    }

    #[test]
    fn a_list_goes_for_files_that_have_not_changed_since() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("nfs");
        stand_in(dir.clone(), "nfs4");
        fs::create_dir_all(dir.join("folder")).unwrap();
        let mut look = LastLook::default();
        look.at(&dir.join("folder")).unwrap();
        assert!(look.lists.is_empty());

        let a = dir.join("a");
        fs::write(&a, "").unwrap();
        let now = fs::symlink_metadata(&a).unwrap();
        let (number, changed) = (Some(now.ino()), Some(last_change(&now)));
        let earlier = changed.map(|(sec, nsec)| (sec - 1, nsec));
        for (number, changed, took, is_used) in [
            (number, changed, LONG, true),
            (number, changed, Duration::ZERO, false),
            (number, earlier, LONG, false),
            (number, None, LONG, false),
            (Some(1), changed, LONG, false),
            (None, changed, LONG, false),
        ] {
            let list = |took| List {
                numbers: number
                    .map(|number| ("a".into(), number))
                    .into_iter()
                    .collect(),
                changed: changed
                    .map(|changed| (now.ino(), changed))
                    .into_iter()
                    .collect(),
                asked: Instant::now(),
                took,
            };
            look.lists.insert(temp.path().into(), list(Duration::ZERO));
            look.lists.insert(dir.clone(), list(took));
            let asked = look.lists[&dir].asked;
            assert_eq!(look.at(&a).unwrap().ino(), now.ino());
            let case = (number, changed, took);
            assert_eq!(look.lists[&dir].asked == asked, is_used, "{case:?}");
            assert_eq!(look.lists.len(), 1, "{case:?}");
        }

        // the second list is good for all files there, if there is time for a look at them
        for name in ["b", "c", "d"] {
            fs::write(dir.join(name), "").unwrap();
        }
        for (took, lists, seen) in [(LONG, 2, 4), (Duration::ZERO, 4, 2)] {
            let (mut look, mut count) = (LastLook::default(), 0);
            for name in ["a", "b", "c", "d"] {
                look.at(&dir.join(name)).unwrap();
                let list = look.lists.get_mut(&dir).unwrap();
                count += usize::from(list.took != took);
                list.took = took;
                if name == "b" {
                    assert_eq!(list.changed.len(), seen, "{took:?}");
                }
            }
            assert_eq!(count, lists, "{took:?}");
        }

        // Another computer saves a file with a backup, and this one doesn't see that until it lists the
        // folder again. (What a drive's clock says can be some milliseconds old.)
        const TICK: Duration = Duration::from_millis(20);
        let save = |p: &Path| {
            let old = p.with_extension("old");
            if !old.exists() {
                fs::rename(p, &old).unwrap();
                std::thread::sleep(TICK);
                fs::write(p, "new").unwrap();
                OUTDATED.lock().unwrap().push((p.to_path_buf(), old, 1));
            }
        };
        for is_meanwhile in [false, true] {
            let p = dir.join(format!("saved {is_meanwhile}"));
            fs::write(&p, "").unwrap();
            let mut look = LastLook::default();
            look.at(&a).unwrap();
            keep_lists(&mut look);
            if is_meanwhile {
                MEANWHILE.lock().unwrap().push((p.clone(), save));
            }
            look.at(&dir.join("b")).unwrap();
            keep_lists(&mut look);
            save(&p);
            assert_eq!(look.at(&p).unwrap().len(), 3, "{p:?}");
        }
        // it can also write to the same file, once or all the time
        let [written, log] = ["written", "log"].map(|name| dir.join(name));
        for p in [&written, &log] {
            fs::write(p, "").unwrap();
        }
        let write = |p: &Path| {
            std::thread::sleep(TICK);
            if p.ends_with("log") || fs::metadata(p).unwrap().len() == 0 {
                fs::write(p, "new").unwrap();
            }
        };
        for p in [&written, &log] {
            MEANWHILE.lock().unwrap().push((p.clone(), write));
        }
        assert_eq!(LastLook::default().at(&written).unwrap().len(), 3);
        assert!(LastLook::default().at(&log).is_err());
        // (the drive is asked about the folder right before that is listed)
        let gone = (dir.clone(), temp.path().join("gone"), usize::MAX);
        OUTDATED.lock().unwrap().push(gone);
        let error = LastLook::default().at(&a).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn only_a_real_loss_is_reported() {
        for (name, is_reported) in [
            ("user.comment", true),
            ("system.posix_acl_access", true),
            ("system.nfs4_acl", true), // (it can't be read)
            ("security.selinux", false),
        ] {
            let is = matters(name.as_bytes(), None, || None);
            assert_eq!(is, is_reported, "{name}");
        }
    }

    /// Whether it is full can't be seen where the user may only make folders.
    #[test]
    fn a_drive_that_takes_no_test_file_is_an_error() {
        let dir = std::env::temp_dir().join(format!("filespace-no-files-{}", std::process::id()));
        let inner = dir.join("extracted");
        fs::create_dir_all(&inner).unwrap();
        stand_in(fs::canonicalize(&dir).unwrap(), "fuse.sshfs");
        fill(&inner);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        let check = |folders: &[&Path]| WriteCheck::start(&dir).unwrap().finish(folders);
        // (root may make files everywhere)
        let is_root = File::create_new(dir.join("file")).is_ok();
        let not_checked = |folders: &[&Path]| {
            let error = check(folders).map_err(|e| e.to_string());
            assert!(is_root || error == Err(NOT_CHECKED.into()), "{error:?}");
        };
        not_checked(&[&dir]);
        // it can be seen in the folder that was made
        let full = check(&[&dir, &inner]).map_err(|e| e.raw_os_error());
        assert!(is_root || full == Err(Some(libc::ENOSPC)), "{full:?}");
        assert!(fs::read_dir(&inner).unwrap().next().is_none());
        // (what another program puts in its place stays)
        let deed = (inner.clone(), "theirs".to_string());
        super::super::ops::tests::MEANWHILE
            .lock()
            .unwrap()
            .push(deed);
        assert!(check(&[&inner]).is_err());
        let left = fs::read_dir(&inner)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(fs::read(&left).unwrap(), b"theirs");
        fs::remove_file(left).unwrap();
        // (unless the archive has closed that, too)
        fs::set_permissions(&inner, fs::Permissions::from_mode(0o500)).unwrap();
        not_checked(&[&dir, &inner]);
        for folder in [&dir, &inner] {
            fs::set_permissions(folder, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// With sshfs, that is only "Operation not permitted".
    #[test]
    fn a_drive_on_which_not_even_an_empty_file_fits_is_full() {
        let dir = std::env::temp_dir().join(format!("filespace-no-room-{}", std::process::id()));
        let [refuses, also, full, takes] =
            ["refuses", "also", "full", "takes"].map(|name| dir.join(name));
        for folder in [&refuses, &also, &full, &takes] {
            fs::create_dir_all(folder).unwrap();
        }
        stand_in(fs::canonicalize(&dir).unwrap(), "fuse.sshfs");
        fill(&full);
        let refusing = [&refuses, &also].map(|folder| fs::canonicalize(folder).unwrap());
        NO_FILES.lock().unwrap().extend(refusing);
        let check = |folders: &[&Path]| {
            let result = WriteCheck::start(&dir).unwrap().finish(folders);
            result.map_err(|e| super::super::ops::io_msg(&e))
        };
        let no_files = Err("The drive takes no more files, so it may be full".to_string());
        assert_eq!(check(&[&refuses]), no_files);
        assert_eq!(check(&[&refuses, &also]), no_files);
        assert_eq!(check(&[&refuses, &takes]), Ok(()));
        let no_space = Err("No space left on device".to_string());
        assert_eq!(check(&[&refuses, &full]), no_space);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn where_nobody_can_ask_the_drive_that_is_an_error() {
        let dir = std::env::temp_dir().join(format!("filespace-not-asked-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        stand_in(fs::canonicalize(&dir).unwrap(), "nfs4");
        assert!(WriteCheck::start(&dir).is_ok());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o300)).unwrap();
        // (root can open everything)
        assert_eq!(WriteCheck::start(&dir).is_ok(), File::open(&dir).is_ok());
        fs::remove_dir(&dir).unwrap();
        assert!(WriteCheck::start(&dir).is_err());
    }

    /// What a Linux server lists for a file with the mode 0644.
    const NFS4_LIST: &[u8] = b"\0\0\0\x03\
        \0\0\0\0\0\0\0\0\0\x16\x01\x87\0\0\0\x06OWNER@\0\0\
        \0\0\0\0\0\0\0\0\0\x12\0\x81\0\0\0\x06GROUP@\0\0\
        \0\0\0\0\0\0\0\0\0\x12\0\x81\0\0\0\x09EVERYONE@\0\0\0";

    #[test]
    fn a_list_that_the_copy_got_from_its_folder_is_more_than_the_mode() {
        const ANY: u32 = u32::MAX;
        let temp = tempfile::tempdir().unwrap();
        let usual = [(1, 6, ANY), (4, 4, ANY), (0x20, 4, ANY)];
        let one_more = [
            (1, 6, ANY),
            (2, 4, 65534),
            (4, 4, ANY),
            (0x10, 4, ANY),
            (0x20, 4, ANY),
        ];
        for (name, list, file_is_reported, folder_is_reported) in [
            ("none", None, false, false),
            // (new files only get the bits, but new folders keep it for what is created in them)
            ("usual", Some(&usual[..]), false, true),
            ("one more", Some(&one_more[..]), true, true),
        ] {
            let dir = temp.path().join(name);
            fs::create_dir(&dir).unwrap();
            if let Some(list) = list {
                let list = acl_for_test(list);
                match set_xattr_for_test(&dir, "system.posix_acl_default", &list) {
                    Err(e) if no_acl(&e) => {
                        eprintln!("skipped: no ACLs on this file system");
                        continue;
                    }
                    set => set.unwrap(),
                }
            }
            let (file, folder) = (dir.join("file"), dir.join("folder"));
            fs::write(&file, "x").unwrap();
            fs::create_dir(&folder).unwrap();
            for (item, is_reported) in [(file, file_is_reported), (folder, folder_is_reported)] {
                let item = cpath(&item).unwrap();
                let lost = put(XEnd::Path(&item), c"system.nfs4_acl", NFS4_LIST, 0o644);
                let error = lost.and_then(|e| e.raw_os_error());
                let expected = is_reported.then_some(libc::EOPNOTSUPP);
                assert_eq!(error, expected, "{item:?}");
            }
        }
        // Another error doesn't say that the drive has no such lists. (More than 64 KB are refused everywhere.)
        let long = [&3000u32.to_be_bytes(), &NFS4_LIST[4..].repeat(1000)[..]].concat();
        assert_eq!(is_only_the_mode(&long, 0o644), Some(true));
        let file = cpath(&temp.path().join("none/file")).unwrap();
        let lost = put(XEnd::Path(&file), c"system.nfs4_acl", &long, 0o644);
        assert_eq!(lost.unwrap().raw_os_error(), Some(libc::E2BIG));
    }

    /// The first three are what a Linux server says about files with these modes.
    #[test]
    fn a_list_only_matters_if_it_says_more_than_the_mode() {
        // `A` allows and `D` denies, as `nfs4_getfacl` writes it: flags, name, rights
        let list = |entries: &str| {
            let entries: Vec<_> = entries.split_whitespace().collect();
            let mut list = (entries.len() as u32).to_be_bytes().to_vec();
            for entry in entries {
                let [kind, flags, name, rights] = entry.split(':').collect::<Vec<_>>()[..] else {
                    panic!("{entry}");
                };
                let kind = "ADU".find(kind).unwrap() as u32;
                let [flags, rights] = [flags, rights].map(|n| u32::from_str_radix(n, 16).unwrap());
                let numbers = [kind, flags, rights, name.len() as u32];
                list.extend(numbers.map(u32::to_be_bytes).as_flattened());
                list.extend(name.as_bytes());
                list.resize(list.len().next_multiple_of(4), 0);
            }
            list
        };
        let plain = "A:0:OWNER@:160187 A:0:GROUP@:120081 A:0:EVERYONE@:120081";
        assert_eq!(list(plain), NFS4_LIST);
        let with = |more: &str| format!("{plain} {more}");
        for (entries, mode, is_reported) in [
            (plain, 0o644, false),
            (
                "A:0:OWNER@:160187 A:0:GROUP@:120080 D:0:GROUP@:1 A:0:EVERYONE@:120081",
                0o604,
                false,
            ),
            (
                "D:0:OWNER@:7 A:0:OWNER@:160180 A:0:GROUP@:120081 D:0:GROUP@:6 A:0:EVERYONE@:120087",
                0o046,
                false,
            ),
            ("A:80:OWNER@:1601a7 A:c0:GROUP@:1200a1", 0o4750, false),
            // (everyone is also the owner and the group)
            ("A:0:OWNER@:6 A:0:EVERYONE@:1", 0o644, false),
            ("", 0, false),
            // the bits say something else
            (plain, 0o640, true),
            (plain, 0o664, true),
            (plain, 0o744, true),
            ("A:0:EVERYONE@:1 D:0:GROUP@:1", 0o404, true),
            // the owner may only append
            (
                "A:0:OWNER@:160185 A:0:GROUP@:120081 A:0:EVERYONE@:120081",
                0o444,
                true,
            ),
            (
                "A:0:OWNER@:160185 A:0:GROUP@:120081 A:0:EVERYONE@:120081",
                0o644,
                true,
            ),
            // somebody else, or another group, has other rights
            (&with("D:0:1001:1"), 0o644, true),
            (&with("A:40:staff:1"), 0o644, true),
            // deleting the item, or what is in a folder
            (&with("D:0:EVERYONE@:10000"), 0o644, true),
            (&with("A:0:OWNER@:10000"), 0o644, true),
            (&with("D:0:OWNER@:40"), 0o644, true),
            (&with("A:0:GROUP@:40"), 0o644, true),
            (&with("A:0:OWNER@:40 D:0:EVERYONE@:40"), 0o644, false),
            // others may change its permissions or its owner, or nobody may look at them
            (&with("A:0:GROUP@:40000"), 0o644, true),
            (&with("A:0:EVERYONE@:80000"), 0o644, true),
            // (on Linux, not even its owner may give it away)
            (&with("A:0:OWNER@:80000"), 0o644, true),
            (&with("D:0:EVERYONE@:20000"), 0o644, true),
            // or change its dates or attributes, which its owner may
            (&with("A:0:EVERYONE@:100"), 0o644, true),
            (&with("A:0:GROUP@:10"), 0o644, true),
            (&with("A:0:OWNER@:110"), 0o644, false),
            (&with("A:0:EVERYONE@:8"), 0o644, false),
            // or something that this doesn't know
            (&with("A:0:OWNER@:200"), 0o644, true),
            // new items in the folder get this
            (&with("A:b:OWNER@:160187"), 0o644, true),
            // the server logs who reads it
            (&with("U:0:EVERYONE@:1"), 0o644, true),
        ] {
            let list = list(entries);
            for (name, value) in [("acl", list.clone()), ("dacl", [vec![0; 4], list].concat())] {
                let name = format!("system.nfs4_{name}");
                let known = || Some(0o100000 | mode);
                let reported = |value| matters(name.as_bytes(), Some(value), known);
                assert_eq!(reported(&value), is_reported, "{name} {entries} {mode:o}");
                let cut_off = &value[..value.len() - 4];
                assert!(reported(cut_off), "{name} {entries} {mode:o}");
            }
        }
    }

    #[test]
    fn a_copy_is_told_from_another_file_as_well_as_the_drive_can() {
        let temp = tempfile::tempdir().unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(3600);
        let make = |name: &str, text: &str, seconds| {
            let path = temp.path().join(name);
            fs::write(&path, text).unwrap();
            let time = old + Duration::from_millis(seconds);
            File::open(&path).unwrap().set_modified(time).unwrap();
            fs::symlink_metadata(path).unwrap()
        };
        let made = make("made", "text", 0);
        let of = |now: &fs::Metadata| {
            [Drive::Exact, Drive::Rounding, Drive::ByName].map(|drive| drive.is_same(&made, now))
        };
        assert_eq!(of(&made), [true; 3]);
        for (text, later, same) in [
            ("text", 0, [false, true, true]),
            ("text", 1000, [false, true, true]),
            ("text", 60_000, [false; 3]),
            ("texts", 0, [false; 3]),
        ] {
            assert_eq!(of(&make("other", text, later)), same, "{text}, {later}");
        }
        // the same file, dated anew or written to
        assert_eq!(of(&make("made", "text", 60_000)), [false, true, false]);
        assert_eq!(of(&make("made", "texts", 0)), [false; 3]);
        // a folder, whatever has been put into it
        let folder = temp.path().join("folder");
        fs::create_dir(&folder).unwrap();
        let was = fs::symlink_metadata(&folder).unwrap();
        fs::write(folder.join("file"), "").unwrap();
        let now = fs::symlink_metadata(&folder).unwrap();
        for drive in [Drive::Exact, Drive::Rounding, Drive::ByName] {
            assert!(drive.is_same(&was, &now) && !drive.is_same(&made, &now));
        }
    }

    #[test]
    fn a_file_that_keeps_changing_counts_as_being_written() {
        let temp = tempfile::tempdir().unwrap();
        let (old, done, download) = (
            temp.path().join("old"),
            temp.path().join("done"),
            temp.path().join("download"),
        );
        let hour = Duration::from_secs(3600);
        for (p, at) in [
            (&old, std::time::SystemTime::now() - hour),
            (&done, std::time::SystemTime::now() + hour), // (a camera's clock)
        ] {
            File::create(p).unwrap().set_modified(at).unwrap();
        }
        let started = std::time::Instant::now();
        assert!(!still_changes(&old).unwrap() && !still_changes(&done).unwrap());
        assert!(still_changes(&temp.path().join("gone")).is_err());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "waited for nothing"
        );

        fs::write(&done, "x").unwrap();
        let mut f = File::create(&download).unwrap();
        std::thread::scope(|s| {
            let watched = s.spawn(|| still_changes(&download).unwrap());
            let finished = s.spawn(|| still_changes(&done).unwrap());
            while !watched.is_finished() {
                std::io::Write::write_all(&mut f, b"more").unwrap();
                std::thread::sleep(Duration::from_millis(50));
            }
            assert!(watched.join().unwrap() && !finished.join().unwrap());
        });
    }

    #[test]
    fn access_rules_are_kept_and_never_widened() {
        const ANY: u32 = u32::MAX;
        const ACCESS: &str = "system.posix_acl_access";
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let (src, dst) = (dir.join("src"), dir.join("dst"));
        let make = |p: &Path, mode| {
            let _ = fs::remove_file(p);
            let f = File::create_new(p).unwrap();
            f.set_permissions(fs::Permissions::from_mode(mode)).unwrap();
            f
        };
        let mode = |f: &File| f.metadata().unwrap().mode() & 0o7777;

        // plain permission bits; setuid and friends are not taken over
        let (s, d) = (make(&src, 0o4754), make(&dst, 0o600));
        copy_access(&s, &d).unwrap();
        assert_eq!(mode(&d), 0o754);

        // the owning group is denied, one user may read: the mode alone (0640) hides that
        let named = acl_for_test(&[
            (1, 6, ANY),
            (2, 4, 65534),
            (4, 0, ANY),
            (0x10, 4, ANY),
            (0x20, 0, ANY),
        ]);
        let (s, d) = (make(&src, 0o600), make(&dst, 0o600));
        match set_xattr_for_test(&src, ACCESS, &named) {
            Err(e) if e.raw_os_error() == Some(libc::EOPNOTSUPP) => {
                eprintln!("skipped: no ACLs on this file system")
            }
            r => {
                r.unwrap();
                assert_eq!(mode(&s), 0o640);
                copy_access(&s, &d).unwrap();
                assert_eq!(get_xattr_for_test(&dst, ACCESS).unwrap(), named);
                assert_eq!(mode(&d), 0o640);

                // a folder that lets an extra user in by default: not for this file
                set_xattr_for_test(dir, "system.posix_acl_default", &named).unwrap();
                let (s, d) = (make(&src, 0o600), make(&dst, 0o600));
                assert!(get_xattr_for_test(&dst, ACCESS).is_ok());
                // SAFETY: valid descriptor and name.
                unsafe { libc::fremovexattr(s.as_raw_fd(), c"system.posix_acl_access".as_ptr()) };
                s.set_permissions(fs::Permissions::from_mode(0o640))
                    .unwrap();
                copy_access(&s, &d).unwrap();
                assert!(get_xattr_for_test(&dst, ACCESS).is_err());
                assert_eq!(mode(&d), 0o640);
            }
        }

        // the group could not be kept
        assert_eq!(without_group(0o640), 0o600);
        assert_eq!(without_group(0o644), 0o644);
        assert_eq!(without_group(0o604), 0o600);
        assert_eq!(without_group(0o775), 0o755);
        assert_eq!(without_group(0o1777), 0o1777);
        assert_eq!(without_group(0o7770), 0o1700);
    }

    /// A group that the user is in, but that new files don't get, and one that they are not in.
    fn other_groups(own: u32) -> (Option<u32>, u32) {
        // SAFETY: with 0 it only returns how many there are.
        let n = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
        let mut groups = vec![0; usize::try_from(n).unwrap()];
        // SAFETY: the list has room for `n`.
        assert_eq!(unsafe { libc::getgroups(n, groups.as_mut_ptr()) }, n);
        // (in a sandbox, 65534 stands for the groups that only exist outside: no file in there can get them)
        let member = groups.iter().copied().find(|g| *g != own && *g != 65534);
        // SAFETY: always succeeds.
        groups.extend([own, unsafe { libc::getegid() }]);
        (member, (0..).find(|g| !groups.contains(g)).unwrap())
    }

    /// Only phones and the like say that there are no permissions at all.
    #[test]
    fn a_drive_without_permissions_is_told_from_an_error() {
        let is_one = |error| has_no_perms(&io::Error::from_raw_os_error(error));
        assert!(is_one(libc::EOPNOTSUPP));
        assert!(
            ![libc::EPERM, libc::EACCES, libc::EIO, libc::EROFS]
                .map(is_one)
                .contains(&true)
        );
    }

    #[test]
    fn a_copy_is_readable_by_the_group_of_the_source_or_by_none() {
        let dir = tempfile::tempdir().unwrap();
        let new = |name: &str| {
            let mut options = File::options();
            let options = options.create_new(true).write(true).mode(0o600);
            options.open(dir.path().join(name)).unwrap()
        };
        let now = |f: &File| f.metadata().map(|m| (m.gid(), m.mode() & 0o777)).unwrap();
        let own = now(&new("own")).0;
        let (member, foreign) = other_groups(own);
        if let Some(other) = member {
            let source = new("source");
            std::os::unix::fs::fchown(&source, None, Some(other)).unwrap();
            source
                .set_permissions(fs::Permissions::from_mode(0o640))
                .unwrap();
            let copy = new("copy");
            copy_access(&source, &copy).unwrap();
            assert_eq!(now(&copy), (other, 0o640));
        }
        // SAFETY: always succeeds.
        if unsafe { libc::geteuid() } == 0 {
            return; // may set any group
        }
        // One that the user is not in: everyone gets only what both that group and others had.
        for (mode, is) in [
            (0o640, 0o600),
            (0o604, 0o600),
            (0o775, 0o755),
            (0o2755, 0o755),
            (0o644, 0o644),
            (0o600, 0o600),
        ] {
            let access = Access {
                mode,
                group: Some(foreign),
                acl: None,
                default_acl: None,
            };
            let copy = new(&format!("{mode:o}"));
            assert_eq!(access.give_to(&copy).is_ok(), is == mode, "{mode:o}");
            assert_eq!(now(&copy), (own, is), "{mode:o}");
        }
    }
}
