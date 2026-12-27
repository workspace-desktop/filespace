//! Low-level helpers for the operation engine (`ops`): object identity, containment by
//! identity, extended attributes, durability and file-system capability probes.
//! Everything here is a thin, side-effect-explicit wrapper over `lstat`/libc calls.

use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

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
    File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)
}

/// Has any program the file `f` open for writing? `None` if the kernel can't tell: the file belongs to
/// someone else, or it is on a drive without leases or on a network drive.
fn has_writer(f: &File) -> Option<bool> {
    let fd = f.as_raw_fd();
    const F_SETSIG: libc::c_int = 10; // (missing in the libc crate)
    // A read lease is refused while there is a writer. A program that opens the file for writing
    // while we hold it makes the kernel send us a signal: SIGURG, which has no effect, instead of
    // SIGIO, which would end Cockpit.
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
    let modified = || open_to_look(p)?.metadata()?.modified();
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
/// from [`pin_dir`]; the result is named as seen from `p`.
pub fn other_fs_inside(p: &Path, inside: &Path) -> io::Result<Option<PathBuf>> {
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

/// Identity (device, inode) of the folder just created at `p`. In a folder others can write to,
/// something else could have taken the name already: only an empty folder can be ours. Whatever
/// it is, it must not be used if this fails.
pub fn made_dir(p: &Path) -> io::Result<(u64, u64)> {
    let (dir, inside) = pin_dir(p)?;
    if fs::read_dir(&inside)?.next().is_some() {
        return Err(io::Error::other(TAKEN));
    }
    dir.metadata().map(|m| (m.dev(), m.ino()))
}

/// Delete the folder `p` with everything in it, but only if it is the folder `expected` (device,
/// inode). In a folder others can write to, another folder of the user could get its name at any
/// moment: the folder is opened once, and checked and deleted through the open folder. Refused
/// if another file system is mounted in it. `force`: read-only folders in it don't prevent it.
pub fn remove_dir_tree(p: &Path, expected: Option<(u64, u64)>, force: bool) -> io::Result<()> {
    clear(p, expected, force, &|_, _| true)?;
    // (never removes a folder that has something in it)
    fs::remove_dir(p)
}

/// [`remove_dir_tree`], but the folder `p` itself is kept.
pub fn clear_dir_tree(p: &Path, expected: Option<(u64, u64)>, force: bool) -> io::Result<()> {
    clear(p, expected, force, &|_, _| true)
}

/// Remove the folder `p`, which this job has made, with all that `is_ours`, which gets the path in it and what is there. If
/// others have added something, that stays, and the folders around it: then this is an error.
///
/// (Another program could still replace an item right between the look at it and its removal. No system
/// call does both, and to move each item aside first would take what others save from its name, for good
/// if Cockpit ended at that moment.)
pub fn remove_own_tree(
    p: &Path,
    expected: (u64, u64),
    is_ours: &dyn Fn(&Path, &fs::Metadata) -> bool,
) -> io::Result<()> {
    clear(p, Some(expected), true, is_ours)?;
    fs::remove_dir(p)
}

fn clear(
    p: &Path,
    expected: Option<(u64, u64)>,
    force: bool,
    is_ours: &dyn Fn(&Path, &fs::Metadata) -> bool,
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
    match super::ops::refuse_other_fs(p, &inside) {
        Err(e) if force && e.kind() == ErrorKind::PermissionDenied => {}
        r => r?,
    }
    if force {
        make_dirs_writable(&dir, &inside, on, Path::new(""), is_ours);
        super::ops::refuse_other_fs(p, &inside)?;
    }
    empty_dir(&inside, on, Path::new(""), is_ours)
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
/// exchanged or drives are mounted meanwhile, nothing on another drive is deleted.
fn empty_dir(
    inside: &Path,
    on: Place,
    rel: &Path,
    is_ours: &dyn Fn(&Path, &fs::Metadata) -> bool,
) -> io::Result<()> {
    let unless_gone = |r: io::Result<()>| match r {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        r => r,
    };
    let mut folders = Vec::new();
    for e in fs::read_dir(inside)? {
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
        }
    }
    for (folder, rel) in folders {
        let (dir, path) = match pin_dir(&folder) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            r => r?,
        };
        if Place::of(&dir)? != on {
            return Err(io::Error::other(
                "Another drive was mounted in it meanwhile; the rest was not deleted",
            ));
        }
        if !is_ours(&rel, &dir.metadata()?) {
            continue;
        }
        empty_dir(&path, on, &rel, is_ours)?;
        match unless_gone(fs::remove_dir(&folder)) {
            // (what others have put there, so the rest can still go)
            Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => {}
            result => result?,
        }
    }
    Ok(())
}

/// Open the folder `p` (not through a symlink) and return it with a path that leads to exactly
/// this folder, whatever `p` names later.
fn pin_dir(p: &Path) -> io::Result<(File, PathBuf)> {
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

/// Set the permissions of the folder `p`, but not of a folder that a symlink in its place leads to.
pub fn set_dir_mode(p: &Path, mode: u32) -> io::Result<()> {
    let (_dir, inside) = pin_dir(p)?;
    fs::set_permissions(inside, fs::Permissions::from_mode(mode))
}

/// Make the open folder `dir` (reached by `path`, see [`pin_dir`]) and the folders below it in the
/// same place `on` writable, if they are ours (see [`empty_dir`]). Each is opened first, so nothing that
/// takes its place is changed.
fn make_dirs_writable(
    dir: &File,
    path: &Path,
    on: Place,
    rel: &Path,
    is_ours: &dyn Fn(&Path, &fs::Metadata) -> bool,
) {
    let Ok(mode) = mode_now(dir) else { return };
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700));
    for e in fs::read_dir(path).into_iter().flatten().flatten() {
        let rel = rel.join(e.file_name());
        if let Ok((sub, path)) = pin_dir(&e.path())
            && Place::of(&sub).is_ok_and(|place| place == on)
            && sub.metadata().is_ok_and(|m| is_ours(&rel, &m))
        {
            make_dirs_writable(&sub, &path, on, &rel, is_ours);
        }
    }
}

/// The permissions of the open file, asked for anew on a network drive. The kernel goes by the
/// last answer of an SMB server: a folder that was made read-only a moment ago still counts as
/// writable, and making it writable again would do nothing.
fn mode_now(f: &File) -> io::Result<u32> {
    match ask_anew(f.as_raw_fd(), c"") {
        Some(mode) => Ok(mode),
        None => f.metadata().map(|m| m.permissions().mode()),
    }
}

/// `lstat`, asked for anew on a network drive. (For a moment after a file on an SMB drive was closed, the
/// kernel can have the time of that as its date.)
pub fn look_anew(p: &Path) -> io::Result<fs::Metadata> {
    ask_anew(libc::AT_FDCWD, &cpath(p)?);
    fs::symlink_metadata(p)
}

/// Have the kernel ask the server for the state of the item at `path` below `dir`, and get its mode.
fn ask_anew(dir: RawFd, path: &CStr) -> Option<u32> {
    let flags = libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW | libc::AT_STATX_FORCE_SYNC;
    // SAFETY: all fields of `statx` are plain numbers.
    let mut now: libc::statx = unsafe { std::mem::zeroed() };
    // SAFETY: the path is a C string, and `now` can be written to.
    let r = unsafe { libc::statx(dir, path.as_ptr(), flags, libc::STATX_BASIC_STATS, &mut now) };
    (r == 0).then_some(now.stx_mode.into())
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

/// The number of the kind of file system that holds `p`.
fn fs_kind(p: &Path) -> Option<i64> {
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

/// Is the file system holding `p` a program (FUSE)?
pub fn is_fuse(p: &Path) -> bool {
    const FUSE_SUPER_MAGIC: i64 = 0x6573_5546;
    fs_kind(p) == Some(FUSE_SUPER_MAGIC)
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
    let mode = ask_anew(libc::AT_FDCWD, path)?;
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
/// they are not reported.
fn matters(name: &[u8]) -> bool {
    name.starts_with(b"user.") || name.starts_with(b"system.")
}

/// Copy all extended attributes from `src` to `dst`. Returns a human-readable warning per
/// failure class that matters (empty = everything relevant was copied).
pub fn copy_xattrs(src: XEnd, dst: XEnd) -> Vec<String> {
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
                if matters(raw) {
                    failed.push(String::from_utf8_lossy(raw).into_owned());
                    reason = super::ops::io_msg(&e);
                }
                continue;
            }
        };
        if let Err(e) = set(dst, &name, &val)
            && matters(raw)
        {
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
        let read = |name| match get(XEnd::Fd(f.as_raw_fd()), name) {
            Ok(v) => Ok(Some(v)),
            Err(e) if no_acl(&e) => Ok(None),
            Err(e) => Err(e),
        };
        let meta = f.metadata()?;
        Ok(Access {
            mode: meta.mode() & 0o7777,
            group: Some(meta.gid()),
            acl: read(ACL)?,
            default_acl: read(DEFAULT_ACL)?,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn acl(entries: &[(u16, u16, u32)]) -> Vec<u8> {
        let mut v = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in entries {
            v.extend(tag.to_le_bytes());
            v.extend(perm.to_le_bytes());
            v.extend(id.to_le_bytes());
        }
        v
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
        let named = acl(&[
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
