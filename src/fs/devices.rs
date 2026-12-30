//! Phones and cameras, as gvfs (GNOME's network folders) shows them.
//!
//! gvfs only finds what is there by its exact name. But a phone takes "photo.jpg" and "Photo.jpg" for the
//! same name, and Android empties the file that already has the name of a new one. So a copy called
//! "Photo.jpg" would replace "photo.jpg". And nothing would be left of "photo.jpg" if it only gets the name
//! "Photo.jpg": gvfs makes a copy and removes the original, which are the same file by then. That's why
//! Cockpit looks for the names there by itself, and lets the phone rename things.

use icu_normalizer::DecomposingNormalizerBorrowed;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The real path of the folder `dir` if it is on a phone or camera.
fn real_dir(dir: &Path) -> Option<PathBuf> {
    let dir = fs::canonicalize(dir).ok()?;
    let is_device = |part: &OsStr| {
        let part = part.as_bytes();
        part.starts_with(b"mtp:host=") || part.starts_with(b"gphoto2:host=")
    };
    // (the second one asks the server if it is a network drive, and this is done for each file)
    (dir.iter().any(is_device) && super::ops_ident::is_fuse(&dir)).then_some(dir)
}

/// Whether the folder `dir` is on a phone or camera. What is copied there gets no permissions or dates.
pub fn is_on_device(dir: &Path) -> bool {
    real_dir(dir).is_some()
}

/// Whether some devices make "_" of this character: what Windows doesn't allow in a name, and ";".
fn is_changed(c: char) -> bool {
    c.is_control() || matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | ';')
}

/// The same text for all names that a phone takes for one. (And for some more: they aren't all alike.)
fn key(name: &OsStr) -> String {
    let name = name.to_string_lossy();
    let name: String = name.chars().filter(|c| !is_ignored(*c)).collect();
    // ("é" can be one character, or an "e" and an accent)
    let name = DecomposingNormalizerBorrowed::new_nfd().normalize(&name);
    // (the upper case of "ß" is "SS")
    let lower = name.chars().flat_map(char::to_lowercase);
    let upper = lower.flat_map(char::to_uppercase);
    let key: String = upper.flat_map(char::to_lowercase).collect();
    let key = key.trim_start_matches(' ');
    key.trim_end_matches(['.', ' ']).to_owned()
}

/// Unicode's "Default_Ignorable_Code_Point", which phones ignore in names, too.
fn is_ignored(c: char) -> bool {
    matches!(u32::from(c), 0xad | 0x34f | 0x61c | 0x115f | 0x1160 | 0x17b4 | 0x17b5 | 0x180b..=0x180f
        | 0x200b..=0x200f | 0x202a..=0x202e | 0x2060..=0x206f | 0x3164 | 0xfe00..=0xfe0f | 0xfeff | 0xffa0
        | 0xfff0..=0xfff8 | 0x1bca0..=0x1bca3 | 0x1d173..=0x1d17a | 0xe0000..=0xe0fff)
}

/// Whether a device may give another name than this one to a new item.
fn is_odd(name: &OsStr) -> bool {
    let is_odd = |c| is_changed(c) || c > '\u{ffff}';
    let has_odd_end = |name: &str| name.starts_with(' ') || name.ends_with(['.', ' ']);
    let name = name.to_str();
    name.is_none_or(|name| has_odd_end(name) || name.contains(is_odd))
}

/// The names in a folder, each with its key.
type Names = Vec<(String, OsString)>;

/// What was in some folders a few seconds ago. To list thousands of files takes long, and for each one that is
/// copied there, all have to be known. (It does no harm if something is gone by now, see `taken`. So only what is
/// new has to be added.)
fn known() -> MutexGuard<'static, HashMap<PathBuf, (Instant, Names)>> {
    static KNOWN: LazyLock<Mutex<HashMap<PathBuf, (Instant, Names)>>> =
        LazyLock::new(Mutex::default);
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    known.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(10));
    known
}

/// Look at the names in the folder `dir`.
fn with_names<T>(dir: &Path, look: impl FnOnce(&Names) -> T) -> io::Result<T> {
    let mut known = known();
    if !known.contains_key(dir) {
        #[cfg(test)]
        tests::note_list(dir);
        let names = fs::read_dir(dir)?.map(|entry| {
            let name = entry?.file_name();
            Ok((key(&name), name))
        });
        let names = names.collect::<io::Result<Names>>()?;
        known.insert(dir.to_path_buf(), (Instant::now(), names));
    }
    Ok(look(&known[dir].1))
}

/// Something new in the folder `dir` is called `name`.
fn add(dir: &Path, name: &OsStr) {
    let mut known = known();
    // (what was in a folder that had this name isn't in the new one)
    let new = dir.join(name);
    known.retain(|at, _| !at.starts_with(&new));
    if let Some((_, names)) = known.get_mut(dir) {
        names.push((key(name), name.to_owned()));
    }
}

/// Something was renamed to `p`.
pub fn note_new(p: &Path) {
    if known().is_empty() {
        return;
    }
    if let (Some(dir), Some(name)) = (p.parent().and_then(real_dir), p.file_name()) {
        add(&dir, name);
    }
}

/// What in the folder `dir` has a name that the device takes for `name`.
fn taken(dir: &Path, name: &OsStr) -> io::Result<Option<OsString>> {
    let key = key(name);
    let changed = key.replace(is_changed, "_");
    let find = |names: &Names| {
        let mut names = names.iter();
        let same = names.find(|(other, _)| *other == key || *other == changed);
        same.map(|(_, as_is)| as_is.clone())
    };
    if with_names(dir, find)?.is_none() {
        return Ok(None);
    }
    // (it can be gone by now)
    known().remove(dir);
    with_names(dir, find)
}

/// What is there, on a phone or camera, that has the name of `p` in another way of writing.
pub fn taken_by(p: &Path) -> Option<PathBuf> {
    let (dir, name) = (real_dir(p.parent()?)?, p.file_name()?);
    let other = taken(&dir, name).ok()??;
    (other != name).then(|| p.with_file_name(other))
}

/// Whether nothing is called `p`, also not in another way of writing.
pub fn is_free(p: &Path) -> bool {
    fs::symlink_metadata(p).is_err() && taken_by(p).is_none()
}

/// What the new item `name` in the folder `dir` is really called, if it is there.
fn name_of_new(dir: &Path, name: &OsStr) -> io::Result<Option<OsString>> {
    add(dir, name);
    if !is_odd(name) {
        return Ok(Some(name.to_owned()));
    }
    // (it is in the list now, so this looks at the folder again)
    taken(dir, name)
}

/// Why a new item isn't called what it should be.
fn changed_name(now: Option<&OsStr>) -> String {
    match now {
        Some(now) => format!("This device makes “{}” of that name", now.to_string_lossy()),
        None => "This device doesn't take that name".into(),
    }
}

/// Make a new item called `p` with `make`. On a phone or camera, that is an error if it would replace another
/// one, or doesn't get this name.
pub fn make<T>(p: &Path, make: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let dir = p.parent().and_then(real_dir);
    let (Some(dir), Some(name)) = (dir, p.file_name()) else {
        return make();
    };
    if let Some(other) = taken(&dir, name)? {
        if other == name {
            return Err(ErrorKind::AlreadyExists.into());
        }
        let other = other.to_string_lossy();
        return Err(io::Error::other(format!(
            "“{other}” is there already, and for this device, both names are the same"
        )));
    }
    let made = make();
    #[cfg(test)]
    let made = tests::changed(p, made);
    // (gvfs doesn't find a new folder that has another name, so that can be an error)
    let now = name_of_new(&dir, name)?;
    if now.as_deref() == Some(name) {
        return made;
    }
    let why = format!("{}. Rename it first", changed_name(now.as_deref()));
    let Some(now) = now else {
        return made.and(Err(io::Error::other(why)));
    };
    // Nothing was called like that before, so this is the new item.
    drop(made);
    let new = dir.join(now);
    if fs::remove_dir(&new).is_err() && fs::symlink_metadata(&new).is_ok_and(|m| m.len() == 0) {
        let _ = super::ops::remove_new(&new);
    }
    Err(io::Error::other(why))
}

/// Let a phone or camera rename `from` to `to`, unless something there has that name, also `from` itself in
/// another way of writing. Returns false if it can't do that, or isn't one: then it has to be done like elsewhere.
pub fn rename(from: &Path, to: &Path) -> io::Result<bool> {
    let dir = to.parent().and_then(real_dir);
    let (Some(dir), Some(old), Some(new)) = (dir, from.file_name(), to.file_name()) else {
        return Ok(false);
    };
    if taken(&dir, new)?.is_some() {
        return Err(ErrorKind::AlreadyExists.into());
    }
    if from.parent().map(fs::canonicalize).transpose()?.as_ref() == Some(&dir) {
        // (`gio` takes a name with a dash in front for an option)
        let said = match new.as_bytes() {
            [b'-', ..] => Err(io::Error::other("A name there can't start with “-”")),
            _ => gio_rename(&dir.join(old), new),
        };
        let why = match said {
            Ok(said) if said.status.success() => {
                let now = name_of_new(&dir, new)?;
                if now.as_deref() == Some(new) {
                    return Ok(true);
                }
                if let Some(now) = &now {
                    let _ = gio_rename(&dir.join(now), old);
                    add(&dir, old);
                }
                return Err(io::Error::other(changed_name(now.as_deref())));
            }
            Ok(said) => String::from_utf8_lossy(&said.stderr)
                .trim()
                .replace("gio: ", ""),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                "To rename this on a phone, Cockpit needs the program “gio”".into()
            }
            Err(e) => e.to_string(),
        };
        // gvfs would copy a file and remove the original. It can't do that with folders.
        if fs::symlink_metadata(from)?.is_dir() {
            return Err(io::Error::other(why));
        }
    }
    #[cfg(test)]
    tests::is_on_same_drive(from, &dir)?;
    Ok(false)
}

fn gio_rename(from: &Path, to: &OsStr) -> io::Result<Output> {
    #[cfg(test)]
    if let Some(said) = tests::gio_rename(from, to) {
        return said;
    }
    let mut gio = std::process::Command::new("gio");
    gio.arg("rename").arg(from).arg(to);
    gio.stdin(std::process::Stdio::null()).output()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    #[derive(Clone, Copy, PartialEq)]
    pub enum Phone {
        Usual,
        /// `gio` isn't installed.
        NoGio,
        /// It refuses to rename anything.
        Fixed,
        /// It makes "_" of some characters. Then gvfs doesn't find a new folder.
        Changes,
    }
    /// Stand in for phones, and note what they have renamed.
    static PHONES: Mutex<Vec<StandIn>> = Mutex::new(vec![]);
    struct StandIn {
        folder: PathBuf,
        kind: Phone,
        renamed: Vec<(String, String)>,
        /// How often it had to list this folder.
        listed: usize,
    }

    /// A folder on a phone, in the folder `dir`.
    pub fn phone(dir: &Path, kind: Phone) -> PathBuf {
        let folder = dir.join("gvfs/mtp:host=Phone_1/Internal storage");
        fs::create_dir_all(&folder).unwrap();
        crate::fs::ops_ident::tests::stand_in(dir.join("gvfs"), "fuse.gvfsd-fuse");
        PHONES.lock().unwrap().push(StandIn {
            folder: folder.clone(),
            kind,
            renamed: vec![],
            listed: 0,
        });
        folder
    }
    /// What the phone with the folder `p` has renamed.
    pub fn renamed(p: &Path) -> Vec<(String, String)> {
        let phones = PHONES.lock().unwrap();
        let phone = phones.iter().find(|phone| p == phone.folder);
        phone.unwrap().renamed.clone()
    }

    /// How often the folder `p` of a phone was listed.
    pub fn listed(p: &Path) -> usize {
        let phones = PHONES.lock().unwrap();
        phones
            .iter()
            .find(|phone| p == phone.folder)
            .unwrap()
            .listed
    }
    pub fn note_list(p: &Path) {
        let mut phones = PHONES.lock().unwrap();
        if let Some(phone) = phones.iter_mut().find(|phone| p == phone.folder) {
            phone.listed += 1;
        }
    }

    pub fn gio_rename(from: &Path, to: &OsStr) -> Option<io::Result<Output>> {
        let mut phones = PHONES.lock().unwrap();
        let phone = phones
            .iter_mut()
            .find(|phone| from.starts_with(&phone.folder))?;
        let (status, stderr) = match phone.kind {
            Phone::NoGio => return Some(Err(ErrorKind::NotFound.into())),
            Phone::Fixed => (256, "gio: libmtp error:  could not set object string.\n"),
            _ => (0, ""),
        };
        if status == 0 {
            let to = &match phone.kind {
                Phone::Changes => name_there(to),
                _ => to.to_owned(),
            };
            fs::rename(from, from.with_file_name(to)).unwrap();
            let old = from.file_name().unwrap();
            let names = [old, &**to].map(|name| name.to_str().unwrap().to_owned());
            phone.renamed.push(names.into());
        }
        Some(Ok(Output {
            status: ExitStatus::from_raw(status),
            stdout: vec![],
            stderr: stderr.into(),
        }))
    }

    /// Nothing can be renamed from another drive to the phone with the folder `dir`.
    pub fn is_on_same_drive(from: &Path, dir: &Path) -> io::Result<()> {
        let from = fs::canonicalize(from.parent().unwrap())?;
        let phones = PHONES.lock().unwrap();
        let phone = phones.iter().find(|phone| dir.starts_with(&phone.folder));
        match phone.is_none_or(|phone| from.starts_with(&phone.folder)) {
            true => Ok(()),
            false => Err(io::Error::from_raw_os_error(libc::EXDEV)),
        }
    }

    /// What a phone makes of this name.
    fn name_there(name: &OsStr) -> OsString {
        let name = name.to_str().unwrap();
        let name = name.trim_start_matches(' ').trim_end_matches(['.', ' ']);
        name.replace(is_changed, "_").into()
    }

    /// The new item `p`, with what the phone makes of its name.
    pub fn changed<T>(p: &Path, made: io::Result<T>) -> io::Result<T> {
        let phones = PHONES.lock().unwrap();
        let phone = phones.iter().find(|phone| p.starts_with(&phone.folder));
        let changes = phone.is_some_and(|phone| phone.kind == Phone::Changes);
        let name = p.file_name().unwrap();
        let other = name_there(name);
        if made.is_err() || other == name || !changes {
            return made;
        }
        fs::rename(p, p.with_file_name(&other)).unwrap();
        if p.with_file_name(other).is_dir() {
            return Err(ErrorKind::NotFound.into());
        }
        made
    }

    #[test]
    fn only_what_gvfs_shows_is_a_device() {
        let dir = tempfile::tempdir().unwrap();
        let phone = phone(dir.path(), Phone::Usual);
        let camera = dir.path().join("gvfs/gphoto2:host=Camera_1/DCIM");
        let server = dir.path().join("gvfs/smb-share:server=nas,share=a");
        let local = dir.path().join("mtp:host=Phone_1/Internal storage");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&phone, &link).unwrap();
        for (at, is_device) in [
            (phone, true),
            (link, true),
            (camera, true),
            (server, false),
            (local, false),
        ] {
            fs::create_dir_all(&at).unwrap();
            assert_eq!(is_on_device(&at), is_device, "{at:?}");
        }
    }

    #[test]
    fn an_item_is_not_in_its_own_way() {
        let dir = tempfile::tempdir().unwrap();
        let phone = phone(dir.path(), Phone::Usual);
        let [file, other, free] = ["a.txt", "A.TXT", "b.txt"].map(|name| phone.join(name));
        fs::write(&file, "text").unwrap();
        assert_eq!(taken_by(&other), Some(file.clone()));
        assert_eq!((taken_by(&file), taken_by(&free)), (None, None));
        assert_eq!(
            [&file, &other, &free].map(|p| is_free(p)),
            [false, false, true]
        );
        // (the first error is the one of every drive: some look for it, and take another name then)
        assert_eq!(
            [&file, &other, &free].map(|p| make(p, || Ok(())).map_err(|e| e.kind())),
            [Err(ErrorKind::AlreadyExists), Err(ErrorKind::Other), Ok(())]
        );
    }

    #[test]
    fn a_new_name_is_taken_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let phone = phone(dir.path(), Phone::Usual);
        let [old, new, other] = ["old", "new", "NEW"].map(|name| phone.join(name));
        fs::write(&old, "text").unwrap();
        assert!(is_free(&other));
        assert!(rename(&old, &new).unwrap());
        assert_eq!(taken_by(&other), Some(new));
        assert!(is_free(&old));
    }

    #[test]
    fn what_was_in_a_folder_is_only_remembered_for_a_moment() {
        let dir = tempfile::tempdir().unwrap();
        let phone = phone(dir.path(), Phone::Usual);
        let new = phone.join("Photo.jpg");
        assert!(is_free(&new));
        // Something else makes a file there.
        fs::write(phone.join("photo.jpg"), "text").unwrap();
        let dir = phone.canonicalize().unwrap();
        for (seconds, free) in [(8, true), (3, false)] {
            known().get_mut(&dir).unwrap().0 -= Duration::from_secs(seconds);
            assert_eq!(is_free(&new), free, "{seconds}");
        }
    }

    #[test]
    fn what_a_phone_calls_otherwise_is_given_up() {
        let dir = tempfile::tempdir().unwrap();
        let phone = phone(dir.path(), Phone::Changes);
        let file = phone.join("a.txt");
        fs::write(&file, "text").unwrap();
        // It has its old name again, and that one is taken.
        assert!(rename(&file, &phone.join("b?")).is_err());
        assert!(file.exists() && !is_free(&phone.join("A.TXT")));
        // Only something empty is removed.
        for (name, text) in [("empty?", ""), ("full?", "text")] {
            let new = phone.join(name);
            assert!(make(&new, || fs::write(&new, text)).is_err());
            let there = phone.join(name.replace('?', "_"));
            assert_eq!(there.exists(), !text.is_empty());
        }
    }

    /// A moment later, another folder can have its name.
    #[test]
    fn what_was_in_a_folder_is_not_in_the_next_one() {
        let dir = tempfile::tempdir().unwrap();
        let phone = phone(dir.path(), Phone::Usual);
        let [music, old, other] = ["Music", "Old", "Other"].map(|name| phone.join(name));
        for (folder, name) in [(&music, "song"), (&other, "photo.jpg")] {
            fs::create_dir_all(folder.join("sub")).unwrap();
            for file in [folder.join(name), folder.join("sub").join(name)] {
                fs::write(file, name).unwrap();
            }
        }
        let new = ["Photo.jpg", "sub/Photo.jpg"].map(|name| music.join(name));
        let are_free = || new.each_ref().map(|p| is_free(p));
        assert_eq!(are_free(), [true; 2]);
        assert!(rename(&music, &old).unwrap());
        assert!(rename(&other, &music).unwrap());
        assert_eq!(are_free(), [false; 2]);
        // The same if gvfs renames them.
        fs::rename(&music, &other).unwrap();
        fs::rename(&old, &music).unwrap();
        assert_eq!(are_free(), [true; 2]);
        fs::rename(&music, &old).unwrap();
        fs::rename(&other, &music).unwrap();
        note_new(&music);
        assert_eq!(are_free(), [false; 2]);
    }

    #[test]
    fn gio_renames_an_item() {
        let dir = tempfile::tempdir().unwrap();
        let [old, new] = ["a b.txt", "c?.txt"].map(|name| dir.path().join(name));
        fs::write(&old, "text").unwrap();
        match super::gio_rename(&old, new.file_name().unwrap()) {
            Err(e) if e.kind() == ErrorKind::NotFound => return eprintln!("skipped: no gio"),
            said => assert!(said.as_ref().unwrap().status.success(), "{said:?}"),
        }
        assert_eq!(fs::read_to_string(&new).unwrap(), "text");
        assert!(!old.exists());
    }

    #[test]
    fn a_phone_ignores_the_case_and_how_a_character_is_written() {
        let same = |a: &str, b: &str| key(a.as_ref()) == key(b.as_ref());
        for (a, b) in [
            ("photo.jpg", "Photo.JPG"),
            ("\u{e9}t\u{e9}", "E\u{301}te\u{301}"),
            ("stra\u{df}e", "STRASSE"),
            ("\u{1e9e}", "\u{df}"),
            ("\u{3c3}\u{3c2}", "\u{3a3}\u{3a3}"),
            ("\u{2764}\u{fe0f}", "\u{2764}"),
            ("end", "end. ."),
            ("  x", "x"),
            ("end.\u{200b}", "end"),
            ("a\u{301}\u{200d}\u{323}", "a\u{323}\u{301}"),
        ] {
            assert!(same(a, b), "{a:?}, {b:?}");
        }
        for (a, b) in [("\u{e9}", "e"), ("a b", "ab"), (".a", "a"), ("a?", "a")] {
            assert!(!same(a, b), "{a:?}, {b:?}");
        }
    }
}
