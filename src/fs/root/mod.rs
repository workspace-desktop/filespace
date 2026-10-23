//! Open as Root (Nautilus admin:// / Dolphin kio-admin style). The GUI stays unprivileged;
//! root tabs list folders and run file operations through a privileged helper process:
//! Cockpit's own binary started as `pkexec <exe> --root-helper`, speaking the line-based
//! JSON protocol of [`protocol`] over its stdin/stdout (no sockets). It has no window and
//! never launches programs; it exits when its stdin closes, i.e. with the GUI or when the
//! last root tab closes.
//!
//! Routing: an operation goes to the helper when its sources or its destination are in a
//! root tab ([`Elevation`], [`route`]). When the helper writes into a folder that is not a
//! root location, what it places is handed over to the user (`owner`), so no root-owned
//! files end up in the user's folders.
//!
//! The file operation engine works on paths, so for now root only operates where no one but
//! root can change the folders along those paths ([`guard`], enforced by the helper; the GUI
//! explains refusals up front with [`route_checked`]). Otherwise a program running as the
//! user could swap a folder for a symlink between the check and the operation and redirect
//! root. Listings, folder sizes and watching stay unrestricted: they only report names and
//! metadata to the GUI, which the person who authenticated may see anyway.

pub mod client;
pub mod helper;
pub mod protocol;

use crate::fs::ops::OpRequest;
use std::ffi::OsString;
use std::fs::{self, Metadata};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

/// Command-line flag that runs the binary as the root helper.
pub const HELPER_ARG: &str = "--root-helper";
/// Launcher override for tests and headless runs: a command prefix used instead of pkexec
/// (empty: start the helper directly, as the same user). Release builds accept only the
/// empty prefix, since the override skips the check of the binary pkexec would run.
pub const LAUNCHER_ENV: &str = "COCKPIT_ROOT_HELPER_LAUNCHER";

/// Which sides of an operation are in root tabs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Elevation {
    pub src: bool,
    pub dst: bool,
}

impl Elevation {
    /// An operation inside one tab (create, rename, delete, duplicate…).
    pub fn tab(root: bool) -> Elevation {
        Elevation { src: root, dst: root }
    }
    pub fn any(self) -> bool {
        self.src || self.dst
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    /// Run in the GUI process as the user.
    User,
    /// Run in the root helper; hand placed items to `owner` (a user folder is written).
    Helper { owner: Option<u32> },
    /// Not available in root tabs.
    Refuse(String),
}

/// Where an operation runs. `uid` is the user's (the owner of items the helper places in
/// folders outside root tabs).
pub fn route(op: &OpRequest, e: Elevation, uid: u32) -> Route {
    if !e.any() {
        return Route::User;
    }
    match op {
        // root has no sensible user trash: root tabs delete permanently, after confirming
        OpRequest::Trash { .. } => Route::Refuse("Root tabs have no Trash; items are deleted permanently instead".into()),
        // these run archive programs, which the helper never does
        OpRequest::Extract { .. } | OpRequest::Compress { .. } => {
            Route::Refuse("Archives cannot be extracted or created in root tabs; copy them somewhere you own first".into())
        }
        _ => Route::Helper { owner: owner_for(e, uid) },
    }
}

/// `route` with the rule the helper enforces ([`guard`]) applied up front, as far as the
/// user can see the folders, so a refusal comes with a plain explanation instead of from the
/// helper. A copy out of a root tab into a folder the user can write runs as the user when
/// the user can read every source: it needs no root. `helper_uid`: the helper's uid (0
/// under pkexec).
pub fn route_checked(op: &OpRequest, e: Elevation, uid: u32, helper_uid: u32) -> Route {
    let r = route(op, e, uid);
    if !matches!(r, Route::Helper { .. }) {
        return r;
    }
    if let OpRequest::Copy { sources, dest_dir } = op
        && e.src
        && !e.dst
        && can_access(dest_dir, libc::W_OK | libc::X_OK)
        && sources.iter().all(|s| user_can_read(s))
    {
        return Route::User;
    }
    let mut checks = checks(op);
    // where it writes first: that decides which explanation fits
    checks.sort_by_key(|c| c.source);
    for c in checks {
        // what the user cannot look into is left to the helper
        if let Chain::Untrusted(why) = chain(&c.path, c.whole, helper_uid) {
            return Route::Refuse(refusal(op, e, &c, &why));
        }
    }
    r
}

/// The explanation for an operation `route_checked` refuses (`c` failed with `why`).
fn refusal(op: &OpRequest, e: Elevation, c: &Check, why: &str) -> String {
    const LATER: &str = "isn't supported yet";
    let out = e.src && !e.dst && !c.source;
    match op {
        OpRequest::Move { .. } if out => format!("Moving items out of a root tab into folders you can change {LATER}. Copy them instead."),
        OpRequest::Copy { sources, .. } if out => match sources.iter().find(|s| !user_can_read(s)) {
            Some(s) => format!("Only root can read {}. Copying root-only items into folders you can change {LATER}.", name(s)),
            None => format!("{why}, so root can't safely copy into it. Copying as root into folders that can be changed without root {LATER}."),
        },
        _ if c.source => format!(
            "{why}, so root can't safely use {}. Root operations on items in folders that can be changed without root {LATER}.",
            name(&c.path)
        ),
        _ => format!("{why}, so root can't safely change things there. Root operations in folders that can be changed without root {LATER}."),
    }
}

fn name(p: &Path) -> String {
    p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned())
}

/// Whether the user can read `p` well enough to copy it: a symlink is copied as a link, a
/// folder must be listable (unreadable items inside are reported by the job).
fn user_can_read(p: &Path) -> bool {
    match fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_symlink() => true,
        Ok(m) if m.is_dir() => can_access(p, libc::R_OK | libc::X_OK),
        Ok(_) => can_access(p, libc::R_OK),
        Err(_) => false,
    }
}

/// `access(2)` as the real user.
fn can_access(p: &Path, mode: libc::c_int) -> bool {
    std::ffi::CString::new(p.as_os_str().as_bytes())
        // SAFETY: valid NUL-terminated path
        .is_ok_and(|c| unsafe { libc::access(c.as_ptr(), mode) } == 0)
}

/// Whether root can rely on the folders along a path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Chain {
    Trusted,
    /// Something along it can be changed by someone other than root or the helper's user.
    Untrusted(String),
    /// A folder along it can't be looked into from here (the helper decides).
    Unknown,
}

/// Whether nothing along `path` can be changed by anyone but root or `uid` (the helper's
/// effective uid), checked from `/` down without following symlinks: every folder up to
/// `path`'s parent, and `path` itself when `whole`, must be a real folder (not a symlink)
/// owned by root or `uid` that no one else may write to (mode bits, which include an ACL's
/// mask). A sticky folder others may write to (`/tmp`) passes only where the next component
/// along the path exists and is owned by root or `uid`: nobody else can rename or replace it
/// there. What passes stays so, since only root or `uid` could change any of it.
pub fn chain(path: &Path, whole: bool, uid: u32) -> Chain {
    let mut steps: Vec<PathBuf> = Vec::new();
    let mut cur = PathBuf::new();
    for c in path.components() {
        match c {
            Component::RootDir => cur.push("/"),
            Component::Normal(n) => cur.push(n),
            Component::CurDir => continue,
            Component::ParentDir | Component::Prefix(_) => return Chain::Untrusted(format!("{} is not a plain path", path.display())),
        }
        steps.push(cur.clone());
    }
    if steps.first().is_none_or(|s| s != Path::new("/")) {
        return Chain::Untrusted(format!("{} is not an absolute path", path.display()));
    }
    let dirs = if whole { steps.len() } else { steps.len() - 1 };
    for (i, d) in steps[..dirs].iter().enumerate() {
        let m = match fs::symlink_metadata(d) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return Chain::Unknown,
            Err(e) => return Chain::Untrusted(format!("{} can't be checked ({e})", d.display())),
        };
        let sticky_ok = || match steps.get(i + 1).map(|n| (n, fs::symlink_metadata(n))) {
            Some((_, Ok(nm))) if trusted(nm.uid(), uid) => Ok(()),
            Some((n, Ok(nm))) => Err(format!("{} belongs to {}", n.display(), user_label(nm.uid()))),
            _ => Err(format!("{} is shared with other users", d.display())),
        };
        if let Err(why) = folder_risk(d, &m, uid, sticky_ok) {
            return Chain::Untrusted(why);
        }
    }
    Chain::Trusted
}

fn trusted(owner: u32, uid: u32) -> bool {
    owner == 0 || owner == uid
}

/// Why folder `d` (`m`: its own metadata) can be changed by someone other than root or
/// `uid`. Others may write to a sticky folder only when `sticky_ok` vouches for the entries
/// the operation goes through.
fn folder_risk(d: &Path, m: &Metadata, uid: u32, sticky_ok: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    if m.file_type().is_symlink() {
        return Err(format!("{} is a symbolic link", d.display()));
    }
    if !m.is_dir() {
        return Err(format!("{} is not a folder", d.display()));
    }
    if !trusted(m.uid(), uid) {
        return Err(format!("{} belongs to {}", d.display(), user_label(m.uid())));
    }
    match m.mode() {
        mode if mode & 0o022 == 0 => Ok(()),
        mode if mode & 0o1000 != 0 => sticky_ok(),
        _ => Err(format!("{} can be changed by other users", d.display())),
    }
}

/// Like `chain` for what root reads while copying `p`: `p` itself and everything inside it.
/// Folders must pass the same test without the sticky exception (the copy goes through every
/// entry, including ones others add after this check); files and other items must be root's
/// or `uid`'s and writable by no one else, or their contents could change while root copies
/// them. Symlinks are copied as links, not followed.
fn tree_risk(p: &Path, uid: u32) -> Result<(), String> {
    let mut stack = match fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => vec![(p.to_path_buf(), m)],
        Ok(m) if m.file_type().is_symlink() => return Ok(()),
        Ok(m) => return item_risk(p, &m, uid),
        // a missing source is the job's to report
        Err(_) => return Ok(()),
    };
    while let Some((d, m)) = stack.pop() {
        folder_risk(&d, &m, uid, || Err(format!("{} can be changed by other users", d.display())))?;
        // unreadable folders can't be copied either: the job reports them
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            // `DirEntry::metadata` doesn't follow symlinks: links are copied as links, not walked
            match e.metadata() {
                Ok(em) if em.is_dir() => stack.push((e.path(), em)),
                Ok(em) if !em.file_type().is_symlink() => item_risk(&e.path(), &em, uid)?,
                _ => {}
            }
        }
    }
    Ok(())
}

/// Why item `p` (not a folder or symlink) can be changed by someone other than root or `uid`.
fn item_risk(p: &Path, m: &Metadata, uid: u32) -> Result<(), String> {
    if !trusted(m.uid(), uid) {
        Err(format!("{} belongs to {}", p.display(), user_label(m.uid())))
    } else if m.mode() & 0o022 != 0 {
        Err(format!("{} can be changed by other users", p.display()))
    } else {
        Ok(())
    }
}

/// A path the helper relies on for an operation: `whole`: the path itself is a folder the
/// operation works in (else only its folders up to the parent); `source`: an item the
/// operation reads or removes (else where it writes).
#[derive(Debug)]
struct Check {
    path: PathBuf,
    whole: bool,
    source: bool,
}

fn checks(op: &OpRequest) -> Vec<Check> {
    let src = |p: &Path| Check { path: p.to_path_buf(), whole: false, source: true };
    let into = |p: &Path| Check { path: p.to_path_buf(), whole: true, source: false };
    let target = |p: &Path| Check { path: p.to_path_buf(), whole: false, source: false };
    let mut v = Vec::new();
    match op {
        OpRequest::Copy { sources, dest_dir } | OpRequest::Move { sources, dest_dir } => {
            v.extend(sources.iter().map(|s| src(s)));
            v.push(into(dest_dir));
        }
        // a link only records the source path: root never opens it
        OpRequest::Link { dest_dir, .. } => v.push(into(dest_dir)),
        OpRequest::Duplicate { sources } => {
            for s in sources {
                v.push(src(s));
                if let Some(d) = s.parent() {
                    v.push(into(d));
                }
            }
        }
        OpRequest::Delete { paths } => v.extend(paths.iter().map(|p| src(p))),
        OpRequest::Rename { items } => {
            for (p, new) in items {
                v.push(src(p));
                v.push(target(&p.with_file_name(new)));
            }
        }
        OpRequest::CreateDir { path } | OpRequest::CreateFile { path } => v.push(target(path)),
        OpRequest::FromTemplate { template, dest_dir } => {
            v.push(src(template));
            v.push(into(dest_dir));
        }
        // refused anyway
        OpRequest::Trash { .. } | OpRequest::Extract { .. } | OpRequest::Compress { .. } => v.extend(op.paths().into_iter().map(src)),
    }
    v
}

/// The helper's rule, checked before it runs `op` as `uid` (its effective uid): every folder
/// the operation resolves must be one only root or `uid` can change ([`chain`]): the
/// folders above each source and above a created or renamed item, each destination folder
/// itself, and the folders inside what it copies (copy, move, duplicate, templates; deleting
/// a folder goes through descriptors already) and what they copy itself. Every path must be
/// plainly spelled ([`valid_path`]) and name an item, not `/` (destination folders aside).
/// `Err`: why the whole operation is refused.
pub fn guard(op: &OpRequest, uid: u32) -> Result<(), String> {
    const LATER: &str = "root operations through folders that can be changed without root aren't supported yet";
    if let Some(p) = op.paths().into_iter().find(|p| !valid_path(p)) {
        return Err(format!("{} is not a plain absolute path", p.display()));
    }
    if let OpRequest::Rename { items } = op
        && let Some((_, n)) = items.iter().find(|(_, n)| n.is_empty() || n == "." || n == ".." || n.contains(['/', '\0']))
    {
        return Err(format!("“{n}” is not a valid name"));
    }
    let checks = checks(op);
    if checks.iter().any(|c| !c.whole && c.path.parent().is_none()) {
        return Err("root operations can't work on the root folder / itself".into());
    }
    for c in checks {
        match chain(&c.path, c.whole, uid) {
            Chain::Trusted => {}
            Chain::Untrusted(why) => return Err(format!("{why}; {LATER}")),
            Chain::Unknown => return Err(format!("a folder above {} can't be checked; {LATER}", c.path.display())),
        }
    }
    let trees: Vec<&PathBuf> = match op {
        OpRequest::Copy { sources, .. } | OpRequest::Move { sources, .. } | OpRequest::Duplicate { sources } => sources.iter().collect(),
        OpRequest::FromTemplate { template, .. } => vec![template],
        _ => Vec::new(),
    };
    for t in trees {
        tree_risk(t, uid).map_err(|why| format!("{why}; {LATER}"))?;
    }
    Ok(())
}

/// The user gets what the helper places unless the destination is a root location (or the
/// user is root anyway).
pub fn owner_for(e: Elevation, uid: u32) -> Option<u32> {
    (e.any() && !e.dst && uid != 0).then_some(uid)
}

/// The owner a helper may hand items to: only the user who started it through pkexec
/// (`PKEXEC_UID`), or itself when started without pkexec (tests: chown to self is a no-op).
pub fn allowed_owner(requested: Option<u32>, pkexec_uid: Option<u32>, my_uid: u32) -> Result<Option<u32>, String> {
    match (requested, pkexec_uid) {
        (None, _) => Ok(None),
        (Some(u), Some(p)) if u == p => Ok(Some(u)),
        (Some(u), None) if u == my_uid => Ok(Some(u)),
        (Some(u), _) => Err(format!("refusing to hand items to uid {u}")),
    }
}

/// Paths the helper works on: `/`, or absolute and plainly spelled: no NUL bytes, no `.` or
/// `..` components, no empty one (doubled or trailing separator). `Path::components` hides a
/// final `.` and a trailing `/`, but the kernel resolves `/bin/.` and `/bin/` through the
/// `/bin` symlink, which the checks treat as a link.
pub fn valid_path(p: &Path) -> bool {
    let b = p.as_os_str().as_bytes();
    b == b"/" || b.strip_prefix(b"/").is_some_and(|rest| rest.split(|&c| c == b'/').all(|s| !s.is_empty() && s != b"." && s != b".." && !s.contains(&0)))
}

/// Program and arguments that start the helper: `pkexec <exe> --root-helper`, or with the
/// [`LAUNCHER_ENV`] override `<prefix…> <exe> --root-helper` (empty prefix: the exe itself).
pub fn launch_command(exe: &Path, launcher: Option<&str>) -> (OsString, Vec<OsString>) {
    let mut words: Vec<OsString> = match launcher {
        Some(l) => l.split_whitespace().map(OsString::from).collect(),
        None => vec![if Path::new("/usr/bin/pkexec").exists() { "/usr/bin/pkexec".into() } else { "pkexec".into() }],
    };
    words.push(exe.as_os_str().to_owned());
    words.push(HELPER_ARG.into());
    let program = words.remove(0);
    (program, words)
}

/// Why `exe` must not be handed to pkexec: it, or a folder above it, can be changed by
/// someone other than root, so a program running as the user could swap it between starting
/// Cockpit and typing the password, and the password would run that program as root.
pub fn exe_tamper_risk(exe: &Path) -> Option<String> {
    let exe = match exe.canonicalize() {
        Ok(p) => p,
        Err(e) => return Some(format!("can't resolve {}: {e}", exe.display())),
    };
    let mut cur = Some(exe.as_path());
    while let Some(p) = cur {
        let unsafe_owner = match std::fs::metadata(p) {
            Ok(m) => m.uid() != 0 || m.mode() & 0o022 != 0,
            Err(_) => true,
        };
        if unsafe_owner {
            return Some(format!(
                "{} can be changed without root. Install Cockpit where only root can write (e.g. /usr/local/bin) to use Open as Root",
                p.display()
            ));
        }
        cur = p.parent();
    }
    None
}

/// Primary group of `uid` from the user database.
pub fn primary_gid(uid: u32) -> Option<u32> {
    passwd(uid, |pw| pw.pw_gid)
}

/// `uid`'s user name for messages ("user 1234" when unknown).
fn user_label(uid: u32) -> String {
    // SAFETY: pw_name of a found entry is a valid C string
    passwd(uid, |pw| unsafe { std::ffi::CStr::from_ptr(pw.pw_name) }.to_string_lossy().into_owned()).unwrap_or_else(|| format!("user {uid}"))
}

fn passwd<T>(uid: u32, f: impl FnOnce(&libc::passwd) -> T) -> Option<T> {
    let mut buf = vec![0u8; 16 * 1024];
    // SAFETY: zeroed passwd is a valid out-parameter; buffer and result pointers are valid
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    let r = unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr().cast(), buf.len(), &mut out) };
    (r == 0 && !out.is_null() && !pw.pw_name.is_null()).then(|| f(&pw))
}

pub fn current_uid() -> u32 {
    // SAFETY: getuid never fails
    unsafe { libc::getuid() }
}

/// The effective uid, whose folders the helper trusts besides root's ([`guard`]).
pub fn effective_uid() -> u32 {
    // SAFETY: geteuid never fails
    unsafe { libc::geteuid() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn copy() -> OpRequest {
        OpRequest::Copy { sources: vec!["/a".into()], dest_dir: "/b".into() }
    }

    struct Tmp(PathBuf);
    impl Tmp {
        /// A fresh folder directly in `/tmp` (sticky and root's), as the tests' user.
        fn new(tag: &str) -> Tmp {
            let p = Path::new("/tmp").join(format!("cockpit-chain-{tag}-{}-{}", std::process::id(), crate::workspace::next_id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir(&p).unwrap();
            set_mode(&p, 0o755);
            Tmp(p)
        }
        fn dir(&self, rel: &str, mode: u32) -> PathBuf {
            let p = self.0.join(rel);
            fs::create_dir_all(&p).unwrap();
            set_mode(&p, mode);
            p
        }
        fn file(&self, rel: &str) -> PathBuf {
            let p = self.0.join(rel);
            fs::write(&p, "x").unwrap();
            p
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::process::Command::new("chmod").arg("-R").arg("u+rwx").arg(&self.0).status();
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn set_mode(p: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn untrusted(c: Chain, what: &str) {
        assert!(matches!(&c, Chain::Untrusted(why) if why.contains(what)), "{c:?} should mention {what:?}");
    }

    /// `/tmp` as tests expect it: root's, sticky, writable by everyone.
    fn tmp_is_shared() -> bool {
        fs::symlink_metadata("/tmp").is_ok_and(|m| m.is_dir() && m.uid() == 0 && m.mode() & 0o1777 == 0o1777)
    }

    #[test]
    fn folder_chains() {
        if !tmp_is_shared() {
            return;
        }
        let me = effective_uid();
        let t = Tmp::new("pred");
        let ok = t.dir("a/b", 0o755);
        let f = t.file("a/b/f");
        // our own folders below root's sticky /tmp: fine for a helper running as us
        assert_eq!(chain(&ok, true, me), Chain::Trusted);
        assert_eq!(chain(&f, false, me), Chain::Trusted);
        assert_eq!(chain(&ok.join("new"), false, me), Chain::Trusted);
        assert_eq!(chain(Path::new("/usr"), true, me), Chain::Trusted);
        if me != 0 {
            // a folder of the user, seen by a helper that is someone else (root, really):
            // /tmp is sticky, but the next component belongs to another user
            untrusted(chain(&ok, true, me + 1), "belongs to");
            untrusted(chain(&f, false, me + 1), &t.0.display().to_string());
        }
        // writable by the group (or others)
        let shared = t.dir("a/shared", 0o775);
        untrusted(chain(&shared.join("x"), false, me), "can be changed by other users");
        untrusted(chain(&shared, true, me), "can be changed by other users");
        assert_eq!(chain(&shared, false, me), Chain::Trusted);
        // a sticky folder of ours: only through entries that are ours (or root's)
        let sticky = t.dir("a/sticky", 0o1777);
        let mine = t.file("a/sticky/mine");
        assert_eq!(chain(&mine, false, me), Chain::Trusted);
        untrusted(chain(&sticky.join("missing"), false, me), "shared with other users");
        untrusted(chain(&sticky, true, me), "shared with other users");
        // a symlink anywhere along the way
        std::os::unix::fs::symlink(&ok, t.0.join("a/link")).unwrap();
        untrusted(chain(&t.0.join("a/link/f"), false, me), "symbolic link");
        assert_eq!(chain(&t.0.join("a/link"), false, me), Chain::Trusted);
        untrusted(chain(&f, true, me), "not a folder");
        untrusted(chain(Path::new("relative/x"), false, me), "absolute");
        untrusted(chain(&t.0.join("gone/x"), false, me), "can't be checked");
        if me != 0 {
            // a folder we can't look into: the helper decides
            let closed = t.dir("a/closed/inner", 0o755);
            set_mode(&t.0.join("a/closed"), 0o000);
            assert_eq!(chain(&closed.join("x"), false, me), Chain::Unknown);
        }
    }

    #[test]
    fn guard_checks_every_folder_an_operation_goes_through() {
        if !tmp_is_shared() {
            return;
        }
        let me = effective_uid();
        let t = Tmp::new("guard");
        let src = t.dir("src", 0o755);
        let f = t.file("src/f");
        let dst = t.dir("dst", 0o755);
        let open = t.dir("open", 0o777);
        let g = t.file("open/g");
        let copy = |s: &Path, d: &Path| OpRequest::Copy { sources: vec![s.to_path_buf()], dest_dir: d.to_path_buf() };
        assert_eq!(guard(&copy(&f, &dst), me), Ok(()));
        assert!(guard(&copy(&g, &dst), me).is_err());
        assert!(guard(&copy(&f, &open), me).is_err());
        assert!(guard(&OpRequest::Move { sources: vec![g.clone()], dest_dir: dst.clone() }, me).is_err());
        assert!(guard(&OpRequest::Delete { paths: vec![g.clone()] }, me).is_err());
        assert_eq!(guard(&OpRequest::Delete { paths: vec![open.clone()] }, me), Ok(()));
        assert!(guard(&OpRequest::CreateDir { path: open.join("n") }, me).is_err());
        assert!(guard(&OpRequest::CreateFile { path: open.join("n") }, me).is_err());
        assert!(guard(&OpRequest::Rename { items: vec![(g.clone(), "h".into())] }, me).is_err());
        assert_eq!(guard(&OpRequest::Rename { items: vec![(f.clone(), "h".into())] }, me), Ok(()));
        assert!(guard(&OpRequest::Duplicate { sources: vec![g.clone()] }, me).is_err());
        assert!(guard(&OpRequest::FromTemplate { template: g.clone(), dest_dir: dst.clone() }, me).is_err());
        assert!(guard(&OpRequest::Link { sources: vec![f.clone()], dest_dir: open.clone() }, me).is_err());
        // a link only records the source's path
        assert_eq!(guard(&OpRequest::Link { sources: vec![g.clone()], dest_dir: dst.clone() }, me), Ok(()));
        // copies read through every folder inside their sources
        t.dir("src/deep/wide", 0o777);
        let err = guard(&copy(&src, &dst), me).unwrap_err();
        assert!(err.contains("wide") && err.contains("can be changed by other users"), "{err}");
        assert!(guard(&OpRequest::Move { sources: vec![src.clone()], dest_dir: dst.clone() }, me).is_err());
        assert_eq!(guard(&copy(&f, &dst), me), Ok(()));
        // inside a copied tree even a sticky folder is refused: others may add entries later
        let tree = t.dir("tree/sticky", 0o1777);
        assert!(guard(&copy(tree.parent().unwrap(), &dst), me).is_err());
        // symlinks inside are copied as links, not walked
        let linked = t.dir("linked", 0o755);
        std::os::unix::fs::symlink(&open, linked.join("to-open")).unwrap();
        assert_eq!(guard(&copy(&linked, &dst), me), Ok(()));
        // what is copied itself: someone else's, or writable by others
        let shared_file = t.file("src/shared");
        set_mode(&shared_file, 0o664);
        let err = guard(&copy(&shared_file, &dst), me).unwrap_err();
        assert!(err.contains("shared") && err.contains("can be changed by other users"), "{err}");
        assert!(guard(&OpRequest::FromTemplate { template: shared_file.clone(), dest_dir: dst.clone() }, me).is_err());
        assert!(guard(&OpRequest::Duplicate { sources: vec![shared_file.clone()] }, me).is_err());
        assert!(guard(&copy(&src, &dst), me).is_err());
        set_mode(&shared_file, 0o644);
        if me != 0 {
            let err = guard(&copy(&f, &dst), me + 1).unwrap_err();
            assert!(err.contains("belongs to"), "{err}");
        }
        // deleting or renaming it doesn't read it
        set_mode(&shared_file, 0o666);
        assert_eq!(guard(&OpRequest::Delete { paths: vec![shared_file.clone()] }, me), Ok(()));
        // the root folder, and spellings that go through a final symlink
        for op in [
            OpRequest::Delete { paths: vec!["/".into()] },
            OpRequest::Copy { sources: vec!["/".into()], dest_dir: dst.clone() },
            OpRequest::Duplicate { sources: vec!["/".into()] },
            OpRequest::Rename { items: vec![("/".into(), "x".into())] },
            OpRequest::CreateDir { path: "/".into() },
            OpRequest::Delete { paths: vec![PathBuf::from(format!("{}/", src.display()))] },
            OpRequest::Delete { paths: vec![src.join(".")] },
            OpRequest::Copy { sources: vec![f.clone()], dest_dir: PathBuf::from(format!("{}/.", dst.display())) },
            OpRequest::Rename { items: vec![(f.clone(), "../x".into())] },
            OpRequest::Rename { items: vec![(f.clone(), "..".into())] },
        ] {
            assert!(guard(&op, me).is_err(), "{op:?}");
        }
        // `/` as a destination folder is fine (as far as the folder rules go)
        assert_eq!(guard(&OpRequest::Link { sources: vec![f.clone()], dest_dir: "/".into() }, me), Ok(()));
    }

    #[test]
    fn up_front_routing() {
        if !tmp_is_shared() || effective_uid() == 0 {
            return;
        }
        let me = current_uid();
        // a helper that trusts only root's folders, as under pkexec
        let root = me + 1;
        let t = Tmp::new("route");
        let f = t.file("f");
        let home = t.dir("home", 0o755);
        let from_root = Elevation { src: true, dst: false };
        let into_root = Elevation { src: false, dst: true };
        let refused = |r: Route, what: &str| assert!(matches!(&r, Route::Refuse(m) if m.contains(what)), "{r:?} should mention {what:?}");
        let copy = |s: &Path, d: &Path| OpRequest::Copy { sources: vec![s.to_path_buf()], dest_dir: d.to_path_buf() };

        // readable items copied out of a root tab into the user's folder: no root needed
        assert_eq!(route_checked(&copy(&f, &home), from_root, me, root), Route::User);
        assert_eq!(route_checked(&copy(&home, &t.0), from_root, me, root), Route::User);
        // root-only items into a folder the user can change
        let secret = t.file("secret");
        set_mode(&secret, 0o000);
        refused(route_checked(&copy(&secret, &home), from_root, me, root), "Only root can read secret");
        // moves out of root tabs
        let mv = OpRequest::Move { sources: vec![f.clone()], dest_dir: home.clone() };
        refused(route_checked(&mv, from_root, me, root), "Moving items out of a root tab");
        // the user's items into a root location
        refused(route_checked(&copy(&f, Path::new("/usr")), into_root, me, root), "root can't safely use f");
        let mv = OpRequest::Move { sources: vec![f.clone()], dest_dir: "/usr".into() };
        refused(route_checked(&mv, into_root, me, root), "root can't safely use f");
        // links only point at them
        let link = OpRequest::Link { sources: vec![f.clone()], dest_dir: "/usr".into() };
        assert_eq!(route_checked(&link, into_root, me, root), Route::Helper { owner: None });
        // a root tab in a folder the user can change: nothing changes there as root
        let inside = Elevation::tab(true);
        refused(route_checked(&OpRequest::CreateDir { path: home.join("n") }, inside, me, root), "can't safely change things there");
        refused(route_checked(&OpRequest::Delete { paths: vec![f.clone()] }, inside, me, root), "isn't supported yet");
        refused(route_checked(&copy(&f, &home), inside, me, root), "isn't supported yet");
        // root locations stay the helper's
        assert_eq!(route_checked(&OpRequest::CreateDir { path: "/usr/cockpit-nonexistent".into() }, inside, me, root), Route::Helper { owner: None });
        // and the base rules still apply first
        assert!(matches!(route_checked(&OpRequest::Trash { paths: vec![f.clone()] }, inside, me, root), Route::Refuse(m) if m.contains("Trash")));
        assert_eq!(route_checked(&copy(&f, &home), Elevation::default(), me, root), Route::User);
    }

    #[test]
    fn routing_decisions() {
        let user = Elevation::default();
        let from_root = Elevation { src: true, dst: false };
        let into_root = Elevation { src: false, dst: true };
        let inside = Elevation::tab(true);
        assert_eq!(route(&copy(), user, 1000), Route::User);
        assert_eq!(route(&OpRequest::Trash { paths: vec!["/a".into()] }, user, 1000), Route::User);
        // root → user folder: the helper copies and hands the result to the user
        assert_eq!(route(&copy(), from_root, 1000), Route::Helper { owner: Some(1000) });
        // user → root folder, and anything inside a root tab: root keeps ownership
        assert_eq!(route(&copy(), into_root, 1000), Route::Helper { owner: None });
        let move_ = OpRequest::Move { sources: vec!["/a".into()], dest_dir: "/b".into() };
        assert_eq!(route(&move_, from_root, 1000), Route::Helper { owner: Some(1000) });
        for op in [
            OpRequest::Delete { paths: vec!["/a".into()] },
            OpRequest::Rename { items: vec![("/a".into(), "b".into())] },
            OpRequest::CreateDir { path: "/a".into() },
            OpRequest::CreateFile { path: "/a".into() },
            OpRequest::Duplicate { sources: vec!["/a".into()] },
            OpRequest::FromTemplate { template: "/t".into(), dest_dir: "/a".into() },
        ] {
            assert_eq!(route(&op, inside, 1000), Route::Helper { owner: None }, "{op:?}");
            assert_eq!(route(&op, user, 1000), Route::User);
        }
        assert!(matches!(route(&OpRequest::Trash { paths: vec!["/a".into()] }, inside, 1000), Route::Refuse(_)));
        let ex = OpRequest::Extract { archives: vec!["/a.zip".into()], dest_dir: "/b".into() };
        assert!(matches!(route(&ex, from_root, 1000), Route::Refuse(_)));
        assert_eq!(route(&ex, user, 1000), Route::User);
    }

    #[test]
    fn chown_decisions() {
        assert_eq!(owner_for(Elevation { src: true, dst: false }, 1000), Some(1000));
        assert_eq!(owner_for(Elevation { src: false, dst: true }, 1000), None);
        assert_eq!(owner_for(Elevation::tab(true), 1000), None);
        assert_eq!(owner_for(Elevation::default(), 1000), None);
        // the GUI itself runs as root: nothing to hand over
        assert_eq!(owner_for(Elevation { src: true, dst: false }, 0), None);
        // helper side: only the pkexec caller (or itself without pkexec)
        assert_eq!(allowed_owner(None, Some(1000), 0), Ok(None));
        assert_eq!(allowed_owner(Some(1000), Some(1000), 0), Ok(Some(1000)));
        assert!(allowed_owner(Some(0), Some(1000), 0).is_err());
        assert!(allowed_owner(Some(1001), Some(1000), 0).is_err());
        assert_eq!(allowed_owner(Some(1000), None, 1000), Ok(Some(1000)));
        assert!(allowed_owner(Some(1000), None, 0).is_err());
    }

    #[test]
    fn user_writable_binaries_are_refused() {
        let dir = std::env::temp_dir().join(format!("cockpit-exe-risk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("cockpit");
        std::fs::write(&exe, "").unwrap();
        // owned by the test user (tests don't run as root)
        assert!(exe_tamper_risk(&exe).is_some());
        assert!(exe_tamper_risk(&dir.join("missing")).is_some());
        let _ = std::fs::remove_dir_all(dir);
        // a root-owned binary in root-owned folders passes
        if let Some(sh) = ["/usr/bin/sh", "/bin/sh"].iter().map(Path::new).find(|p| p.exists()) {
            assert_eq!(exe_tamper_risk(sh), None);
        }
    }

    #[test]
    fn pkexec_invocation() {
        let exe = Path::new("/opt/cockpit/bin/cockpit");
        let (prog, args) = launch_command(exe, None);
        assert!(prog == "pkexec" || prog == "/usr/bin/pkexec");
        assert_eq!(args, vec![OsString::from("/opt/cockpit/bin/cockpit"), OsString::from("--root-helper")]);
        let (prog, args) = launch_command(exe, Some(""));
        assert_eq!(prog, "/opt/cockpit/bin/cockpit");
        assert_eq!(args, vec![OsString::from("--root-helper")]);
        let (prog, args) = launch_command(exe, Some("env  X=1"));
        assert_eq!(prog, "env");
        assert_eq!(args, vec![OsString::from("X=1"), OsString::from("/opt/cockpit/bin/cockpit"), OsString::from("--root-helper")]);
    }

    #[test]
    fn path_validation() {
        use std::os::unix::ffi::OsStringExt;
        assert!(valid_path(Path::new("/etc/x y")));
        assert!(!valid_path(Path::new("etc")));
        assert!(!valid_path(Path::new("/etc/../root")));
        assert!(!valid_path(Path::new("starred://")));
        assert!(!valid_path(&PathBuf::from(OsString::from_vec(b"/etc/a\0b".to_vec()))));
        assert!(valid_path(Path::new("/")));
        // spellings that resolve a final symlink, or hide components from `Path::components`
        for p in ["/bin/", "/bin/.", "/bin/./x", "/etc//x", "//etc", "/.", "/etc/.."] {
            assert!(!valid_path(Path::new(p)), "{p}");
        }
    }
}
