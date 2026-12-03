//! freedesktop.org Trash management: list, restore, purge and empty, plus mapping a file
//! inside a `Trash/files` folder back to its `.trashinfo` record.
//!
//! The set of trash folders (home trash plus `.Trash/$UID` / `.Trash-$UID` on mounted
//! volumes) comes from the `trash` crate; `.trashinfo` files are parsed here (tolerantly, so a
//! malformed record is skipped instead of aborting the listing). Restoring goes through
//! `trash::os_limited::restore_all`, which never overwrites an existing file.
#![allow(dead_code)]

use std::ffi::OsString;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{Local, NaiveDateTime, TimeZone};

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
}

/// Parsed content of a `.trashinfo` file.
#[derive(Clone, Debug, PartialEq)]
pub struct TrashInfo {
    pub original_path: PathBuf,
    pub deleted_at: Option<SystemTime>,
}

/// All items in all of the user's trash folders, newest first.
pub fn list() -> Result<Vec<TrashItem>, String> {
    let mut out = Vec::new();
    for folder in trash_folders()? {
        let Ok(rd) = fs::read_dir(folder.join("info")) else {
            continue;
        };
        for ent in rd.flatten() {
            let info = ent.path();
            if info.extension().is_some_and(|e| e == "trashinfo")
                && let Some(item) = item_from_info(&folder, &info)
            {
                out.push(item);
            }
        }
    }
    out.sort_by(|a, b| {
        b.deleted_at
            .cmp(&a.deleted_at)
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(out)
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
        let Some(parent) = it.original_path.parent() else {
            errors.push(format!(
                "Cannot restore “{}”: invalid original location",
                it.name
            ));
            continue;
        };
        let crate_item = trash::TrashItem {
            id: it.info_path.clone().into_os_string(),
            name: it
                .original_path
                .file_name()
                .map(|n| n.to_os_string())
                .unwrap_or_default(),
            original_parent: parent.to_path_buf(),
            time_deleted: it
                .deleted_at
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(-1, |d| d.as_secs() as i64),
        };
        match trash::os_limited::restore_all([crate_item]) {
            Ok(()) => {}
            Err(trash::Error::RestoreCollision { path, .. }) => {
                errors.push(conflict_msg(it, &path))
            }
            Err(e) => errors.push(format!("Cannot restore “{}”: {}", it.name, trash_err(&e))),
        }
    }
    summarize(errors)
}

/// Permanently delete every item in every trash folder. Returns how many items were removed.
pub fn empty() -> Result<usize, String> {
    let items = list()?;
    purge(&items)
}

/// Permanently delete `items` (their files and their `.trashinfo` records). Returns how many
/// were removed; on partial failure the error describes what was left.
pub fn purge(items: &[TrashItem]) -> Result<usize, String> {
    let mut done = 0;
    let mut errors = Vec::new();
    for it in items {
        match remove_tree_force(&it.trashed_path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                errors.push(format!("Cannot delete “{}”: {e}", it.name));
                continue;
            }
        }
        match fs::remove_file(&it.info_path) {
            Ok(()) => done += 1,
            Err(e) if e.kind() == ErrorKind::NotFound => done += 1,
            Err(e) => errors.push(format!("Cannot delete the record of “{}”: {e}", it.name)),
        }
    }
    summarize(errors).map(|()| done)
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
    item_from_info(trash_root, &trash_root.join("info").join(info_name))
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

fn uid() -> u32 {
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

fn item_from_info(trash_root: &Path, info_path: &Path) -> Option<TrashItem> {
    let text = fs::read(info_path).ok()?;
    let info = parse_trashinfo(&String::from_utf8_lossy(&text), topdir_of(trash_root))?;
    let stem = info_path.file_stem()?;
    let trashed_path = trash_root.join("files").join(stem);
    let meta = fs::symlink_metadata(&trashed_path).ok();
    let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
    let size = meta.as_ref().filter(|m| !m.is_dir()).map(|m| m.len());
    let name = info
        .original_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    Some(TrashItem {
        info_path: info_path.to_path_buf(),
        trashed_path,
        name,
        original_path: info.original_path,
        deleted_at: info.deleted_at,
        size,
        is_dir,
    })
}

fn trash_folders() -> Result<Vec<PathBuf>, String> {
    match trash::os_limited::trash_folders() {
        Ok(set) => {
            let mut v: Vec<PathBuf> = set.into_iter().collect();
            v.sort();
            Ok(v)
        }
        // no home trash and no volume trash yet: nothing has ever been trashed
        Err(_) if home_trash().is_none_or(|h| !h.exists()) => Ok(Vec::new()),
        Err(e) => Err(format!("Could not read the Trash: {}", trash_err(&e))),
    }
}

fn trash_err(e: &trash::Error) -> String {
    match e {
        trash::Error::FileSystem { path, source } => format!("{}: {source}", path.display()),
        trash::Error::Unknown { description } => description.clone(),
        other => format!("{other:?}"),
    }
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

/// Remove a file, symlink or folder tree (never following symlinks), making read-only
/// folders writable when needed.
fn remove_tree_force(p: &Path) -> io::Result<()> {
    let m = fs::symlink_metadata(p)?;
    if !m.is_dir() {
        return fs::remove_file(p);
    }
    match fs::remove_dir_all(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            make_dirs_writable(p);
            fs::remove_dir_all(p)
        }
        Err(e) => Err(e),
    }
}

fn make_dirs_writable(p: &Path) {
    let Ok(m) = fs::symlink_metadata(p) else {
        return;
    };
    if !m.is_dir() {
        return;
    }
    let _ = fs::set_permissions(
        p,
        fs::Permissions::from_mode(m.permissions().mode() | 0o700),
    );
    if let Ok(rd) = fs::read_dir(p) {
        for e in rd.flatten() {
            make_dirs_writable(&e.path());
        }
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
            std::env::temp_dir().join(format!("cockpit-trash-{tag}-{}-{n}", std::process::id()));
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
        fs::create_dir_all(root.join("files/dir/inner")).unwrap();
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

        // restore of a free location (through the trash crate, on this fake volume trash)
        restore(std::slice::from_ref(&a)).unwrap();
        assert_eq!(
            fs::read_to_string(vol.join("docs/a b.txt")).unwrap(),
            "hello"
        );
        assert!(!a.info_path.exists() && !a.trashed_path.exists());

        assert_eq!(purge(std::slice::from_ref(&d)).unwrap(), 1);
        assert!(!d.trashed_path.exists() && !d.info_path.exists());
        fs::remove_dir_all(&vol).unwrap();
    }
}
