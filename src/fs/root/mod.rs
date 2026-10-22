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

pub mod client;
pub mod helper;
pub mod protocol;

use crate::fs::ops::OpRequest;
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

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
    Refuse(&'static str),
}

/// Where an operation runs. `uid` is the user's (the owner of items the helper places in
/// folders outside root tabs).
pub fn route(op: &OpRequest, e: Elevation, uid: u32) -> Route {
    if !e.any() {
        return Route::User;
    }
    match op {
        // root has no sensible user trash: root tabs delete permanently, after confirming
        OpRequest::Trash { .. } => Route::Refuse("Root tabs have no Trash; items are deleted permanently instead"),
        // these run archive programs, which the helper never does
        OpRequest::Extract { .. } | OpRequest::Compress { .. } => {
            Route::Refuse("Archives cannot be extracted or created in root tabs; copy them somewhere you own first")
        }
        _ => Route::Helper { owner: owner_for(e, uid) },
    }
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

/// Paths the helper works on: absolute, no NUL bytes, no `..` components.
pub fn valid_path(p: &Path) -> bool {
    p.is_absolute() && !p.as_os_str().as_bytes().contains(&0) && !p.components().any(|c| c == Component::ParentDir)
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
    use std::os::unix::fs::MetadataExt;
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
    let mut buf = vec![0u8; 16 * 1024];
    // SAFETY: zeroed passwd is a valid out-parameter; buffer and result pointers are valid
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    let r = unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr().cast(), buf.len(), &mut out) };
    (r == 0 && !out.is_null()).then_some(pw.pw_gid)
}

pub fn current_uid() -> u32 {
    // SAFETY: getuid never fails
    unsafe { libc::getuid() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn copy() -> OpRequest {
        OpRequest::Copy { sources: vec!["/a".into()], dest_dir: "/b".into() }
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
    }
}
