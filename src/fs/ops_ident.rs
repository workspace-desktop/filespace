//! Low-level helpers for the operation engine (`ops`): object identity, containment by
//! identity, extended attributes, durability and file-system capability probes.
//! Everything here is a thin, side-effect-explicit wrapper over `lstat`/libc calls.

use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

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
            && (self.is_dir || (self.mtime == m.mtime() && self.mtime_nsec == m.mtime_nsec() && self.size == m.size()))
    }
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

/// The first folder at or below the folder `root` that is on another file system than its
/// parent (an active mount point, or a btrfs subvolume), or `None`. A recursive delete would
/// descend into such a folder and erase the other file system's contents. A folder that cannot
/// be read is an error: it could hide a mount point, and nothing may be deleted before the
/// whole tree has been checked.
pub fn other_fs_inside(root: &Path) -> io::Result<Option<std::path::PathBuf>> {
    let dev = fs::symlink_metadata(root)?.dev();
    let parent = root.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    if fs::metadata(parent).is_ok_and(|m| m.dev() != dev) {
        return Ok(Some(root.to_path_buf()));
    }
    for e in walkdir::WalkDir::new(root).min_depth(1).follow_links(false) {
        let e = e.map_err(|e| {
            let path = e.path().map(|p| p.display().to_string()).unwrap_or_default();
            let kind = e.io_error().map_or(ErrorKind::Other, |x| x.kind());
            io::Error::new(
                kind,
                format!("“{path}” could not be checked: {}", e.io_error().map_or(e.to_string(), super::ops::io_msg)),
            )
        })?;
        if e.file_type().is_dir() && e.metadata()?.dev() != dev {
            return Ok(Some(e.into_path()));
        }
    }
    Ok(None)
}

/// fsync a directory so the entries created in it are durable.
///
/// EINVAL/EOPNOTSUPP mean the file system cannot sync directories at all (some FUSE
/// file systems); there is nothing more we can do there, so that is not treated as a failure.
pub fn sync_dir(p: &Path) -> io::Result<()> {
    match File::open(p)?.sync_all() {
        Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL) | Some(libc::EOPNOTSUPP)) => Ok(()),
        r => r,
    }
}

/// Does the file system holding `p` lack Unix permission bits (FAT, exFAT, NTFS via the
/// kernel driver)? There `chmod` fails or is meaningless by design, which is not a
/// preservation failure worth reporting (every file manager loses the mode on a FAT stick).
pub fn lacks_unix_perms(p: &Path) -> bool {
    const MSDOS_SUPER_MAGIC: i64 = 0x4d44;
    const EXFAT_SUPER_MAGIC: i64 = 0x2011_BAB0;
    const NTFS_SB_MAGIC: i64 = 0x5346_544e;
    let Ok(c) = CString::new(p.as_os_str().as_bytes()) else { return false };
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: valid C string and a properly sized, writable statfs struct.
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return false;
    }
    matches!(st.f_type as i64, MSDOS_SUPER_MAGIC | EXFAT_SUPER_MAGIC | NTFS_SB_MAGIC)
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
            XEnd::Path(p) => libc::lsetxattr(p.as_ptr(), name.as_ptr(), val.as_ptr().cast(), val.len(), 0),
        }
    };
    if r == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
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
        Err(e) if matches!(e.raw_os_error(), Some(libc::EOPNOTSUPP) | Some(libc::ENOSYS)) => return Vec::new(),
        Err(e) => return vec![format!("Extended attributes could not be read: {}", super::ops::io_msg(&e))],
    };
    let mut failed: Vec<String> = Vec::new();
    let mut reason = String::new();
    for raw in names.split(|&b| b == 0).filter(|n| !n.is_empty()) {
        let Ok(name) = CString::new(raw) else { continue };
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
        vec![format!("Extended attributes not copied ({}): {reason}", failed.join(", "))]
    }
}

/// Path → C string for the `l*xattr` calls.
pub fn cpath(p: &Path) -> io::Result<CString> {
    CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::new(ErrorKind::InvalidInput, "path contains NUL"))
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
