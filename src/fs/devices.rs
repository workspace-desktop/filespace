//! Phones and cameras, as gvfs (GNOME's network folders) shows them.
//!
//! gvfs only finds what is there by its exact name. But a phone takes "photo.jpg" and "Photo.jpg" for the
//! same name, and Android empties the file that already has the name of a new one. So a copy called
//! "Photo.jpg" would replace "photo.jpg". That's why Filespace looks for the names there by itself.
//!
//! What gvfs does if something gets another name or folder depends on the phone:
//! - Some phones can't move anything. Then gvfs makes a copy and removes the original. If only the name is
//!   another one, nothing would be left of "photo.jpg" after that: the copy called "Photo.jpg" is the same file.
//! - Others can. If the name is another one as well, gvfs first changes it in the old folder, where something
//!   else can have it. Up to version 1.57, it forgets about it, and something in the new folder can have the old name.
//!
//! So Filespace lets the phone change names (with `gio`), and never asks gvfs for both at once.

use icu_normalizer::DecomposingNormalizerBorrowed;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The real path of the folder `dir`, and that of the phone or camera which it is on, if it is.
fn place(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let dir = fs::canonicalize(dir).ok()?;
    let is_named = |at: &Path| {
        let name = at.file_name().unwrap_or_default().as_bytes();
        name.starts_with(b"mtp:host=") || name.starts_with(b"gphoto2:host=")
    };
    // (Something on a server can have such a name, too. If the system doesn't say what it is, this is one.)
    let is_gvfs = |at: &Path| {
        let kind = || super::ops_ident::fuse_kind(at);
        super::ops_ident::is_fuse(at) && kind().is_none_or(|kind| kind == "fuse.gvfsd-fuse")
    };
    let is_top = |at: &Path| is_gvfs(at) && !at.parent().is_some_and(is_gvfs);
    let is_device = |at: &&Path| is_named(at) && at.parent().is_some_and(is_top);
    let device = dir.ancestors().find(is_device)?.to_path_buf();
    Some((dir, device))
}

/// The real path of the folder `dir` if it is on a phone or camera.
fn real_dir(dir: &Path) -> Option<PathBuf> {
    place(dir).map(|(dir, _)| dir)
}

/// Whether the folder `dir` is on a phone or camera. What is copied there gets no permissions or dates.
pub fn is_on_device(dir: &Path) -> bool {
    place(dir).is_some()
}

/// Whether some devices make "_" of this character: what Windows doesn't allow in a name, and ";".
fn is_changed(c: char) -> bool {
    c.is_control() || matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | ';')
}

/// The same text for all names that a phone takes for one. (And for some more: they aren't all alike.)
fn key(name: &OsStr) -> String {
    let name = name.to_string_lossy();
    let name = name.chars().filter(|c| !is_ignored(*c));
    // (the upper case of "ß" is "SS")
    let upper = name
        .flat_map(char::to_lowercase)
        .flat_map(char::to_uppercase);
    let key: String = upper.flat_map(char::to_lowercase).collect();
    // ("é" can be one character, or an "e" and an accent. That comes last, as in Linux: the Greek "ͅ" is an accent,
    // but becomes a letter, and then the accents behind it belong to that one.)
    let key = DecomposingNormalizerBorrowed::new_nfd().normalize(&key);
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
#[derive(Default)]
struct Known {
    /// (with the time until which each of them counts)
    folders: HashMap<PathBuf, (Instant, Names)>,
    /// Goes up with each change. A list that was begun before one doesn't count any more.
    changes: u64,
}

fn known() -> MutexGuard<'static, Known> {
    static KNOWN: LazyLock<Mutex<Known>> = LazyLock::new(Mutex::default);
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    known
        .folders
        .retain(|_, (until, _)| Instant::now() < *until);
    known
}

/// How long the names in a folder are remembered. Another program or the phone itself can add something in that time,
/// and MTP can't be told not to replace it. While the folder is listed, that can happen as well, so it wouldn't help
/// much to look again even sooner. (The first list takes long. For the next ones, gvfs still knows the old files.)
fn how_long(took: Duration) -> Duration {
    took.clamp(Duration::from_millis(50), Duration::from_secs(10))
}

/// Forget what was in the folders for which `is_old` is true.
fn forget(is_old: impl Fn(&Path) -> bool) {
    let mut known = known();
    known.changes += 1;
    known.folders.retain(|dir, _| !is_old(dir));
}

/// List the folder `dir`. gvfs also learns from that what isn't there any more.
fn list(dir: &Path) -> io::Result<Names> {
    #[cfg(test)]
    tests::note_list(dir)?;
    let names = fs::read_dir(dir)?.map(|entry| {
        let name = entry?.file_name();
        Ok((key(&name), name))
    });
    names.collect()
}

/// Look at the names in the folder `dir`.
fn with_names<T>(dir: &Path, look: impl FnOnce(&Names) -> T) -> io::Result<T> {
    let changes = {
        let known = known();
        if let Some((_, names)) = known.folders.get(dir) {
            return Ok(look(names));
        }
        known.changes
    };
    // (this can take a while, and others only want to look at another drive)
    let began = Instant::now();
    let names = list(dir)?;
    let until = Instant::now() + how_long(began.elapsed());
    let found = look(&names);
    let mut known = known();
    if known.changes == changes {
        known.folders.insert(dir.to_path_buf(), (until, names));
    }
    Ok(found)
}

/// Something new in the folder `dir` is called `name`, and nothing is called `old` any more.
fn add(dir: &Path, name: &OsStr, old: Option<&OsStr>) {
    // (what was in a folder that had this name isn't in the new one)
    let new = dir.join(name);
    forget(|at| at.starts_with(&new));
    if let Some((_, names)) = known().folders.get_mut(dir) {
        names.retain(|(_, name)| Some(name.as_os_str()) != old);
        names.push((key(name), name.to_owned()));
    }
}

/// Another window is another program, which can have added something to a folder since this one has looked.
/// So only one of them at a time looks at some folders and adds something to them, as long as it has the files
/// that this returns. They say which one did so the last time. `is_all`: also at all other folders, because one
/// with everything in it gets another path.
fn take_turn(dirs: &[&Path], is_all: bool) -> io::Result<Vec<File>> {
    static ME: LazyLock<String> = LazyLock::new(|| {
        let now = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
        format!("{}-{}", std::process::id(), now.as_nanos())
    });
    let take = |number| {
        // (like gvfs, which has its folder there)
        #[cfg(not(test))]
        let own = dirs::runtime_dir().or_else(dirs::cache_dir);
        #[cfg(test)]
        let own = Some(tests::runtime_dir());
        #[cfg(test)]
        let own = own.filter(|_| !dirs.iter().any(|dir| dir.ends_with("no turns")));
        let dir = own.ok_or(ErrorKind::NotFound)?.join("filespace-phones");
        fs::create_dir_all(&dir)?;
        let mut file = File::options();
        let file = file.read(true).write(true).create(true).truncate(false);
        let mut file = file.open(dir.join(format!("{number}")))?;
        while let Err(e) = file.lock() {
            if e.kind() != ErrorKind::Interrupted {
                return Err(e);
            }
        }
        let mut last = String::new();
        if file.read_to_string(&mut last).is_err() || last != *ME {
            forget(|dir| turn_of(dir) == number);
            file.set_len(0)?;
            file.write_all_at(ME.as_bytes(), 0)?;
        }
        Ok::<_, io::Error>(file)
    };
    // (in the same order everywhere, or two could wait for each other)
    let mut numbers: Vec<u32> = match is_all {
        true => (0..TURNS).collect(),
        false => dirs.iter().map(|dir| turn_of(dir)).collect(),
    };
    numbers.sort_unstable();
    numbers.dedup();
    let turn = numbers.into_iter().map(take).collect::<io::Result<_>>();
    turn.map_err(|e| {
        let why = super::ops::io_msg(&e);
        io::Error::other(format!(
            "Other windows of Filespace can't be kept away from this device: {why}"
        ))
    })
}

/// (Not one file for each folder: there can be thousands.)
const TURNS: u32 = 64;

/// Which of the files of [`take_turn`] is for the folder `dir`.
fn turn_of(dir: &Path) -> u32 {
    let bytes = dir.as_os_str().as_bytes().iter();
    bytes.fold(7u32, |n, byte| n.wrapping_mul(31) + u32::from(*byte)) % TURNS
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
    look_twice(dir, find)
}

/// What `find` finds in the folder `dir`, if it still is there.
fn look_twice(
    dir: &Path,
    find: impl Fn(&Names) -> Option<OsString>,
) -> io::Result<Option<OsString>> {
    let was_known = known().folders.contains_key(dir);
    let found = with_names(dir, &find)?;
    if found.is_none() || !was_known {
        return Ok(found);
    }
    forget(|at| at == dir);
    with_names(dir, find)
}

/// Whether something in the folder `dir` is called exactly `name`, as far as we know.
fn has(dir: &Path, name: &OsStr) -> io::Result<bool> {
    with_names(dir, |names| names.iter().any(|(_, there)| there == name))
}

/// The parts of a short name as FAT has them: "ALONGN~1.TXT" can also be "a long name.txt". Memory cards find a
/// file by both.
fn parts_of_short(name: &str) -> Option<(&str, &str, &str)> {
    let (base, ending) = name.rsplit_once('.').unwrap_or((name, ""));
    let (start, number) = base.rsplit_once('~')?;
    let is_number = !number.is_empty() && number.bytes().all(|c| c.is_ascii_digit());
    let is_short = base.chars().count() <= 8 && ending.chars().count() <= 3;
    (is_number && is_short).then_some((start, number, ending))
}

/// Whether a memory card can have given `long` the short name with these parts.
fn can_be_short_for((start, number, ending): (&str, &str, &str), long: &OsStr) -> bool {
    let long = long.to_string_lossy();
    let name = long.trim_start_matches('.');
    let (base, end) = name.rsplit_once('.').unwrap_or((name, ""));
    // What is short already keeps its name.
    let is_usual = |c: char| c.is_ascii_graphic() && !".+,;=[]".contains(c);
    let fits = |part: &str, most| part.len() <= most && part.chars().all(is_usual);
    if name == long && fits(base, 8) && fits(end, 3) {
        return false;
    }
    // (each system has its own way with the others: they are left out, or get a "_")
    let letters = |part: &str| {
        let usual = part.chars().filter(|c| is_usual(*c) && *c != '_');
        usual.collect::<String>().to_ascii_uppercase()
    };
    let end: String = end.chars().filter(|c| *c != ' ').take(3).collect();
    let count = base.chars().filter(|c| !matches!(c, ' ' | '.')).count();
    let (base, end) = (letters(base), letters(&end));
    // The beginning, or if there are many like that, two letters and four digits.
    let is_cut = start.chars().count() + number.len() >= 7;
    let is_start = match letters(start) {
        start if is_cut => base.starts_with(&start),
        start => base == start,
    };
    let is_mixed = || {
        let (at, _) = start.char_indices().rev().nth(3)?;
        let (start, digits) = start.split_at(at);
        let is_long = start.chars().count() == count.min(2);
        let is_mixed = digits.bytes().all(|c| c.is_ascii_hexdigit()) && is_long;
        (is_mixed && base.starts_with(&letters(start))).then_some(())
    };
    end == letters(ending) && (is_start || is_mixed().is_some())
}

/// What in the folder `dir` can have `name` as its short name.
fn long_name(dir: &Path, name: &OsStr) -> io::Result<Option<OsString>> {
    // (the card leaves out what is behind it)
    let short = name.to_string_lossy().replace(is_changed, "_");
    let short = short.trim_start_matches(' ').trim_end_matches(['.', ' ']);
    let Some(parts) = parts_of_short(short) else {
        return Ok(None);
    };
    look_twice(dir, |names| {
        let mut names = names.iter().map(|(_, name)| name);
        names.find(|long| can_be_short_for(parts, long)).cloned()
    })
}

/// Error if a new item in the folder `dir` can't be called `name`, because something else can have it as a short
/// name.
fn refuse_short(dir: &Path, name: &OsStr) -> io::Result<()> {
    match long_name(dir, name)? {
        None => Ok(()),
        Some(long) => Err(io::Error::other(format!(
            "“{}” can be the short name of “{}” on this device. Rename it first",
            name.to_string_lossy(),
            long.to_string_lossy()
        ))),
    }
}

/// What is there, on a phone or camera, that has the name of `p` in another way of writing.
pub fn taken_by(p: &Path) -> Option<PathBuf> {
    let (dir, name) = (real_dir(p.parent()?)?, p.file_name()?);
    let other = taken(&dir, name).ok()??;
    (other != name).then(|| p.with_file_name(other))
}

/// Whether nothing is called `p`, also not in another way of writing.
pub fn is_free(p: &Path) -> bool {
    match (p.parent().and_then(real_dir), p.file_name()) {
        // (for a moment, the system can still remember what was there)
        (Some(dir), Some(name)) => {
            // (if the device doesn't answer, `make` says so)
            let is_taken = |by| matches!(by, Ok(Some(_)));
            !is_taken(taken(&dir, name)) && !is_taken(long_name(&dir, name))
        }
        _ => fs::symlink_metadata(p).is_err(),
    }
}

/// Whether `p` is on a phone or camera, and only seems to be there. gvfs goes on to find what was moved by its old
/// path, and would take the wrong one if that is replaced.
pub fn is_gone(p: &Path) -> bool {
    let (Some(dir), Some(name)) = (p.parent().and_then(real_dir), p.file_name()) else {
        return false;
    };
    forget(|at| at == dir);
    has(&dir, name).is_ok_and(|is_there| !is_there)
}

/// What the new item `name` in the folder `dir`, called `old` before, has as its name now, if it is there.
fn name_of_new(dir: &Path, name: &OsStr, old: Option<&OsStr>) -> io::Result<Option<OsString>> {
    add(dir, name, old);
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

/// The error `e` came up before it was clear what the item in the folder `dir` that should be `name` is really called.
fn unsure_name(e: &io::Error, dir: &Path, name: &OsStr) -> io::Error {
    let (name, dir) = (name.to_string_lossy(), dir.display());
    let more = "this device can have made another name of";
    and_then(e, &format!("It is in “{dir}” now, but {more} “{name}”"))
}

/// Make a new item called `p` with `make`, which gets the path to use. On a phone or camera, that is an error if it
/// would replace another one, or doesn't get this name.
pub fn make<T>(p: &Path, make: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    let dir = p.parent().and_then(real_dir);
    let (Some(dir), Some(name)) = (dir, p.file_name()) else {
        return make(p);
    };
    let _turn = take_turn(&[&dir], false)?;
    if let Some(other) = taken(&dir, name)? {
        if other == name {
            return Err(ErrorKind::AlreadyExists.into());
        }
        let other = other.to_string_lossy();
        return Err(io::Error::other(format!(
            "“{other}” is there already, and for this device, both names are the same"
        )));
    }
    refuse_short(&dir, name)?;
    // (in the folder that was looked at: a link can lead to another one by now)
    let made = make(&dir.join(name));
    #[cfg(test)]
    let made = tests::changed(p, made);
    // (gvfs doesn't find a new folder that has another name, so that can be an error)
    let now = match name_of_new(&dir, name, None) {
        Err(e) if made.is_ok() => {
            let why = super::ops::io_msg(&e);
            let why = format!("{why}. Something new and empty can be there now");
            return Err(io::Error::other(why));
        }
        Err(_) => return made,
        Ok(now) => now,
    };
    if now.as_deref() == Some(name) {
        return made;
    }
    let why = format!("{}. Rename it first", changed_name(now.as_deref()));
    let Some(now) = now else {
        return made.and(Err(io::Error::other(why)));
    };
    // Nothing was called like that before, so this is the new item.
    let new = dir.join(now);
    let pinned = super::ops::pin(&new);
    drop(made);
    if fs::remove_dir(&new).is_err()
        && let Ok(pinned) = pinned
        && pinned.metadata().is_ok_and(|m| m.len() == 0)
    {
        let _ = super::ops::remove_new(&new, &pinned);
    }
    Err(io::Error::other(why))
}

/// Let a phone or camera give `from` the name or place `to`, unless something there has that name, also `from`
/// itself in another way of writing. Returns false if `to` isn't on one: then it has to be done like elsewhere.
pub fn rename(from: &Path, to: &Path) -> io::Result<bool> {
    let to_place = to.parent().and_then(place);
    let (Some((dir, device)), Some(old), Some(new)) = (to_place, from.file_name(), to.file_name())
    else {
        return Ok(false);
    };
    // (from another drive, gvfs would copy it, without a look at the names)
    let Some((source, _)) = from
        .parent()
        .and_then(place)
        .filter(|(_, at)| *at == device)
    else {
        return Err(io::Error::from_raw_os_error(libc::EXDEV));
    };
    // (another window can know what was in a folder that had this path before)
    let is_folder = !fs::symlink_metadata(source.join(old)).is_ok_and(|m| !m.is_dir());
    let _turn = take_turn(&[&source, &dir], is_folder)?;
    if taken(&dir, new)?.is_some() {
        return Err(ErrorKind::AlreadyExists.into());
    }
    refuse_short(&dir, new)?;
    if source == dir {
        return rename_in(&dir, old, new).map(|()| true).map_err(|e| e.why);
    }
    // It has the same name in both folders while it is moved: one that is free there.
    let is_free =
        || Ok::<_, io::Error>(taken(&source, new)?.or(long_name(&source, new)?).is_none());
    let hidden = super::ops::passing_name(&dir, from);
    let name = match old == new || is_free()? {
        true => new,
        false => hidden.file_name().unwrap_or(new),
    };
    if name != old {
        rename_in(&source, old, name).map_err(|e| e.why)?;
    }
    let give_back = |e| {
        // (gvfs finds it by its old path wherever it is, so it could get that name in the other folder)
        forget(|at| at == source);
        if !has(&source, name).unwrap_or(false) {
            return Err(is_called(&e, name, &[&source, &dir]));
        }
        if name == old {
            return Err(e);
        }
        match rename_in(&source, name, old) {
            Ok(()) => Err(e),
            Err(back) => {
                let e = match back.keeps {
                    true => is_called(&e, name, &[&source]),
                    false => e,
                };
                Err(and_then(&e, &back.why.to_string()))
            }
        }
    };
    if let Err(e) = move_to(&source, &dir, name) {
        return give_back(e);
    }
    // (it can only have got another name if gvfs has copied it)
    match name_of_new(&dir, name, None) {
        Ok(now) if now.as_deref() == Some(name) => {}
        Ok(now) => {
            let (why, dir) = (changed_name(now.as_deref()), dir.display());
            return Err(io::Error::other(format!("{why}. It is in “{dir}” now")));
        }
        Err(e) => return Err(unsure_name(&e, &dir, name)),
    }
    if name != new
        && let Err(e) = rename_in(&dir, name, new)
    {
        if !e.keeps {
            return Err(e.why);
        }
        // (gvfs still finds it at its old path, too, and wouldn't put it there)
        let _ = list(&source);
        let _ = move_to(&dir, &source, name);
        return give_back(e.why);
    }
    Ok(true)
}

/// Why something didn't get its new name.
struct NotDone {
    why: io::Error,
    /// It surely still has its old name. Otherwise, `why` also says what it can be called now.
    keeps: bool,
}

/// The error `e`, and what else there is to say.
fn and_then(e: &io::Error, more: &str) -> io::Error {
    io::Error::other(format!("{}. {more}", super::ops::io_msg(e)))
}

/// After the error `e`, something has the name `name` in one of these folders.
fn is_called(e: &io::Error, name: &OsStr, dirs: &[&Path]) -> io::Error {
    let mut at = dirs.to_vec();
    at.retain(|dir| has(dir, name).unwrap_or(false));
    // (if the device doesn't answer any more, it can be in each of them)
    if at.is_empty() {
        at.extend(dirs);
    }
    let at: Vec<_> = at
        .iter()
        .map(|dir| format!("“{}”", dir.display()))
        .collect();
    let name = name.to_string_lossy();
    let now = format!("It is called “{name}” in {} now", at.join(" or "));
    and_then(e, &now)
}

/// The error `e` came up while gvfs may have been copying something to `new` in the folder `dir`, where nothing was
/// before.
fn with_rest(e: io::Error, dir: &Path, new: &OsStr) -> io::Error {
    // (if the device doesn't answer any more, it can be there)
    if has(dir, new).is_ok_and(|is_there| !is_there) {
        return e;
    }
    let (new, dir) = (new.to_string_lossy(), dir.display());
    let more = format!("“{new}” in “{dir}” can be an incomplete copy of it");
    and_then(&e, &more)
}

/// Rename `old` in the folder `dir` to `new`, which is free. (`gio` and gvfs don't look at that again, but the phone
/// refuses a name that something has in exactly this way of writing.)
fn rename_in(dir: &Path, old: &OsStr, new: &OsStr) -> Result<(), NotDone> {
    // After the error `why`: it still is called `old`, or one of these.
    let is_one_of = |why: &io::Error, names: &[&OsStr]| {
        let names = names
            .iter()
            .map(|name| format!("“{}”", name.to_string_lossy()));
        let (names, dir) = (names.collect::<Vec<_>>().join(" or "), dir.display());
        let more = format!("It is called {names} in “{dir}” now");
        let why = and_then(why, &more);
        NotDone { why, keeps: false }
    };
    let from = dir.join(old);
    let is_folder = || fs::symlink_metadata(&from).is_ok_and(|m| m.is_dir());
    // (it can have the new name after an error, too)
    let was_folder = is_folder();
    // (`gio` takes a name with a dash in front for an option)
    let gio_rename = |from: &Path, new: &OsStr| match new.as_bytes() {
        [b'-', ..] => Err(io::Error::other("A name there can't start with “-”")),
        _ => gio_rename(from, new),
    };
    let why = match gio_rename(&from, new) {
        Ok(said) if said.status.success() => None,
        Ok(said) => Some(
            String::from_utf8_lossy(&said.stderr)
                .trim()
                .replace("gio: ", ""),
        ),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            Some("To rename this on a phone, Filespace needs the program “gio”".into())
        }
        Err(e) => Some(e.to_string()),
    };
    let now = match &why {
        None => name_of_new(dir, new, Some(old)),
        Some(why) => {
            // gvfs copies a file and removes the original. It can't do that with folders. (And another program can
            // have put one there meanwhile.)
            let done = match was_folder || is_folder() {
                true => Err(io::Error::other(&**why)),
                false => by_gvfs(&from, &dir.join(new)),
            };
            // (another folder can have had the new name before)
            forget(|at| at.starts_with(dir));
            // (either of them can have done it, but say that it hasn't)
            match done {
                Ok(()) => taken(dir, new),
                Err(e) => {
                    let has_old = has(dir, old);
                    let now = match has_old {
                        Ok(false) => taken(dir, new).unwrap_or(None),
                        _ => None,
                    };
                    if now.is_none() {
                        let why = match was_folder {
                            true => e,
                            false => with_rest(e, dir, new),
                        };
                        return Err(match has_old {
                            Ok(true) => NotDone { why, keeps: true },
                            _ => is_one_of(&why, &[old, new]),
                        });
                    }
                    Ok(now)
                }
            }
        }
    };
    let now = match now {
        Ok(now) if now.as_deref() == Some(new) => return Ok(()),
        // (if the device doesn't answer any more, it has done it all the same)
        Err(_) if !is_odd(new) => return Ok(()),
        Err(e) => {
            let why = unsure_name(&e, dir, new);
            return Err(NotDone { why, keeps: false });
        }
        Ok(now) => now,
    };
    let why = io::Error::other(changed_name(now.as_deref()));
    if let Some(now) = &now {
        // (this can be done as well although there is an error)
        let _ = gio_rename(&dir.join(now), old);
        forget(|at| at.starts_with(dir));
    }
    Err(match (has(dir, old), &now) {
        (Ok(true), _) => NotDone { why, keeps: true },
        (Ok(false), Some(now)) => is_one_of(&why, &[now]),
        (Err(_), Some(now)) => is_one_of(&why, &[now, old]),
        (_, None) => NotDone {
            why: unsure_name(&why, dir, new),
            keeps: false,
        },
    })
}

/// The folders from which something was moved, see [`settle`].
static LEFT: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

/// Move `name` from the folder `dir` to the folder `to` on the same device, where that name is free.
fn move_to(dir: &Path, to: &Path, name: &OsStr) -> io::Result<()> {
    if let Err(e) = by_gvfs(&dir.join(name), &to.join(name)) {
        // (if the phone can move things, gvfs can have done it, but says that it hasn't)
        forget(|at| at.starts_with(dir) || at.starts_with(to));
        let is_moved = !has(dir, name).unwrap_or(true) && has(to, name).unwrap_or(false);
        if !is_moved {
            return Err(with_rest(e, to, name));
        }
    }
    let mut left = LEFT.lock().unwrap_or_else(|e| e.into_inner());
    left.get_or_insert_default().insert(dir.to_path_buf());
    drop(left);
    forget(|at| at.starts_with(dir.join(name)));
    if let Some((_, names)) = known().folders.get_mut(dir) {
        names.retain(|(_, there)| there != name);
    }
    Ok(())
}

/// To be called when a job is done: gvfs goes on to find what was moved by its old path, until it lists the folder
/// that it was in. (Not after each item, because that takes long with many files.)
pub fn settle() {
    // (another job that comes to its end now waits until this is done)
    let mut left = LEFT.lock().unwrap_or_else(|e| e.into_inner());
    for dir in left.take().into_iter().flatten() {
        // (it can be gone itself)
        let _ = list(&dir);
    }
}

fn by_gvfs(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    if let Some(done) = tests::move_away(from, to) {
        return done;
    }
    let started = Instant::now();
    loop {
        let done = super::ops::renameat2(from, to);
        match done.as_ref().map_err(|e| (e.kind(), e.raw_os_error())) {
            // (for a second, the system still remembers what was there before)
            Err((ErrorKind::AlreadyExists, _)) if started.elapsed().as_millis() < 1500 => {
                std::thread::sleep(Duration::from_millis(100));
            }
            // (gvfs up to 1.44 doesn't know how not to replace something)
            Err((_, Some(libc::EINVAL | libc::ENOSYS))) => return fs::rename(from, to),
            _ => return done,
        }
    }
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

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub enum Phone {
        Usual,
        /// It has thousands of files, and takes a while to list them.
        Full,
        /// `gio` isn't installed.
        NoGio,
        /// It refuses to rename anything.
        Fixed,
        /// The same, and another program puts a folder in the place of the item meanwhile.
        Swapped,
        /// It makes "_" of some characters. Then gvfs doesn't find a new folder.
        Changes,
        /// The same without `gio`.
        ChangesNoGio,
        /// `gio` isn't installed, and gvfs renames things, but says that it hasn't.
        Unsure,
        /// It does everything, but gvfs says that it hasn't.
        Late,
        /// The same, and it doesn't answer any more after it has moved something to another folder.
        Silent,
        /// It moves things by itself, with gvfs from 1.58 on.
        Moves,
        /// The same with an older one.
        MovesOld,
        /// It moves things by itself, and makes "_" of some characters.
        MovesChanges,
        /// It moves nothing to another folder.
        Stuck,
        /// It renames things in the folder "B", says that it hasn't, and doesn't answer any more.
        Mute,
        /// It makes "_" of some characters, but says that it hasn't.
        ChangesLate,
        /// It makes "_" of some characters, and doesn't answer any more after it has renamed or moved something.
        ChangesSilent,
        /// It moves nothing. What it has renamed gets its old name back, but then it doesn't answer any more.
        StuckMute,
        /// `gio` isn't installed, and what gvfs copies breaks off.
        Breaks,
        /// The same, and it doesn't answer any more after that.
        BreaksSilent,
    }
    /// Stand in for phones, and note what they have renamed.
    static PHONES: Mutex<Vec<StandIn>> = Mutex::new(vec![]);
    struct StandIn {
        folder: PathBuf,
        kind: Phone,
        renamed: Vec<(String, String)>,
        /// How often it had to list this folder.
        listed: usize,
        /// Where gvfs still finds what was moved. (They are links here.)
        old_paths: Vec<PathBuf>,
        is_silent: bool,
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
            old_paths: vec![],
            is_silent: false,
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
    pub fn note_list(p: &Path) -> io::Result<()> {
        let mut phones = PHONES.lock().unwrap();
        if let Some(phone) = phones.iter_mut().find(|phone| p.starts_with(&phone.folder)) {
            phone.listed += usize::from(p == phone.folder);
            let gone = phone.old_paths.extract_if(.., |old| old.starts_with(p));
            for old in gone {
                let _ = fs::remove_file(old);
            }
            let (is_full, is_silent) = (phone.kind == Phone::Full, phone.is_silent);
            drop(phones);
            if is_full {
                std::thread::sleep(Duration::from_secs(1));
            }
            if is_silent {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
        }
        Ok(())
    }

    /// As the program for the stand-ins of all tests.
    pub fn runtime_dir() -> PathBuf {
        std::env::temp_dir().join(format!("filespace-runtime-{}", std::process::id()))
    }

    /// The phone renames a file or folder, and finds everything that has the same name for it.
    fn rename_there(from: &Path, to: &Path) {
        let key = key(to.file_name().unwrap());
        for item in fs::read_dir(to.parent().unwrap()).unwrap() {
            let item = item.unwrap();
            if item.path() != from && super::key(&item.file_name()) == key {
                let _ = fs::remove_dir_all(item.path());
                let _ = fs::remove_file(item.path());
            }
        }
        fs::rename(from, to).unwrap();
    }

    /// What gvfs does if something gets another folder or name through its files, if that isn't what every drive does.
    pub fn move_away(from: &Path, to: &Path) -> Option<io::Result<()>> {
        let mut phones = PHONES.lock().unwrap();
        let mut phones = phones.iter_mut();
        let phone = phones.find(|phone| from.starts_with(&phone.folder))?;
        let (dir, new_dir) = (from.parent().unwrap(), to.parent().unwrap());
        let [old, new] = [from, to].map(|p| p.file_name().unwrap());
        let mut at = from.to_path_buf();
        let name = match phone.kind {
            Phone::ChangesNoGio => {
                fs::rename(from, to.with_file_name(name_there(new))).unwrap();
                return Some(Ok(()));
            }
            Phone::Unsure | Phone::Late | Phone::Silent => {
                if fs::symlink_metadata(from).is_err() {
                    return Some(Err(ErrorKind::NotFound.into()));
                }
                rename_there(from, to);
                phone.is_silent = phone.kind == Phone::Silent && dir != new_dir;
                return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
            }
            Phone::Stuck | Phone::StuckMute if dir != new_dir => {
                return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
            }
            Phone::ChangesSilent => {
                phone.is_silent = true;
                return None;
            }
            Phone::Breaks | Phone::BreaksSilent => {
                phone.is_silent = phone.kind == Phone::BreaksSilent;
                fs::write(to, "a part").unwrap();
                return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
            }
            Phone::Moves | Phone::MovesChanges if dir != new_dir => new,
            Phone::MovesOld if dir != new_dir => old,
            _ => return None,
        };
        if fs::symlink_metadata(to).is_ok() {
            return Some(Err(ErrorKind::AlreadyExists.into()));
        }
        if name != old {
            at = dir.join(name);
            rename_there(from, &at);
        }
        rename_there(&at, &new_dir.join(name));
        std::os::unix::fs::symlink(new_dir.join(name), from).unwrap();
        phone.old_paths.push(from.to_path_buf());
        Some(Ok(()))
    }

    /// Another program moves the item `from` within a phone.
    pub fn moved_by_others(from: &Path, to: &Path) {
        move_away(from, to).unwrap().unwrap();
    }

    pub fn gio_rename(from: &Path, to: &OsStr) -> Option<io::Result<Output>> {
        let mut phones = PHONES.lock().unwrap();
        let phone = phones
            .iter_mut()
            .find(|phone| from.starts_with(&phone.folder))?;
        let is_mute = match phone.kind {
            Phone::Mute => from.parent().unwrap().ends_with("B"),
            Phone::StuckMute => !phone.renamed.is_empty(),
            _ => false,
        };
        phone.is_silent |= is_mute || phone.kind == Phone::ChangesSilent;
        let is_late = is_mute || [Phone::Late, Phone::ChangesLate].contains(&phone.kind);
        let (status, stderr) = match phone.kind {
            Phone::NoGio
            | Phone::ChangesNoGio
            | Phone::Unsure
            | Phone::Breaks
            | Phone::BreaksSilent => {
                return Some(Err(ErrorKind::NotFound.into()));
            }
            Phone::Fixed | Phone::Swapped => {
                (256, "gio: libmtp error:  could not set object string.\n")
            }
            _ if is_late => (256, "gio: libmtp error:  no answer.\n"),
            _ => (0, ""),
        };
        if phone.kind == Phone::Swapped {
            fs::remove_file(from).unwrap();
            fs::create_dir(from).unwrap();
        } else if phone.kind != Phone::Fixed {
            let to = &match phone.kind {
                Phone::Changes
                | Phone::MovesChanges
                | Phone::ChangesLate
                | Phone::ChangesSilent => name_there(to),
                _ => to.to_owned(),
            };
            let old = from.file_name().unwrap();
            // (a real one says that it has done this, too)
            if key(old) != key(to) {
                rename_there(from, &from.with_file_name(to));
            }
            let names = [old, &**to].map(|name| name.to_str().unwrap().to_owned());
            phone.renamed.push(names.into());
        }
        Some(Ok(Output {
            status: ExitStatus::from_raw(status),
            stdout: vec![],
            stderr: stderr.into(),
        }))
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
        let kinds = [Phone::Changes, Phone::ChangesNoGio];
        let changes = phone.is_some_and(|phone| kinds.contains(&phone.kind));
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
        // (a server can have a folder with such a name)
        let on_server = server.join("mtp:host=Phone_1/a");
        let mounted = dir.path().join("sshfs/mtp:host=Phone_1/a");
        crate::fs::ops_ident::tests::stand_in(dir.path().join("sshfs"), "fuse.sshfs");
        let on_phone = phone.join("mtp:host=Phone_2/a");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&phone, &link).unwrap();
        for (at, is_device) in [
            (phone, true),
            (link, true),
            (camera, true),
            (server, false),
            (local, false),
            (on_server, false),
            (mounted, false),
            (on_phone, true),
        ] {
            fs::create_dir_all(&at).unwrap();
            assert_eq!(is_on_device(&at), is_device, "{at:?}");
        }
        let device = dir.path().canonicalize().unwrap();
        let device = device.join("gvfs/mtp:host=Phone_1");
        let at = device.join("Internal storage/mtp:host=Phone_2/a");
        assert_eq!(place(&at), Some((at.clone(), device)));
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
            [&file, &other, &free].map(|p| make(p, |_| Ok(())).map_err(|e| e.kind())),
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
        // (it has to be right without another look)
        let real = phone.canonicalize().unwrap();
        let has = |name: &str| has(&real, name.as_ref()).unwrap();
        assert_eq!([has("old"), has("new")], [false, true]);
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
        for (seconds, free) in [(60, true), (0, false)] {
            let until = Instant::now() + Duration::from_secs(seconds);
            known().folders.insert(dir.clone(), (until, vec![]));
            assert_eq!(is_free(&new), free, "{seconds}");
        }
        for (took, remembered) in [(0, 50), (4, 50), (160, 160), (30_000, 10_000)] {
            let took = how_long(Duration::from_millis(took));
            assert_eq!(took.as_millis(), remembered);
        }
        forget(|at| at == dir);
        with_names(&dir, |_| ()).unwrap();
        let until = known().folders.get(&dir).map(|(until, _)| *until);
        assert!(until.is_none_or(|until| until < Instant::now() + Duration::from_secs(9)));
        // (and not at all if something has changed while the folder was listed)
        forget(|at| at == dir);
        with_names(&dir, |_| forget(|_| false)).unwrap();
        assert!(!known().folders.contains_key(&dir));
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
            assert!(make(&new, |new| fs::write(new, text)).is_err());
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
    }

    /// The phone has given it that name, but says that it hasn't.
    #[test]
    fn what_was_in_a_folder_is_not_in_the_next_one_after_an_error() {
        for (from, kind) in [
            ("A", Phone::Late),
            ("Other", Phone::Late),
            ("Other", Phone::Silent),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let phone = phone(dir.path(), kind).canonicalize().unwrap();
            let music = phone.join("A/Music");
            let other = phone.join(from).join("x");
            for folder in [&other, &phone.join("A")] {
                fs::create_dir_all(folder).unwrap();
            }
            fs::write(other.join("photo.jpg"), "text").unwrap();
            // (a moment ago, an empty folder had that name)
            let until = Instant::now() + Duration::from_secs(60);
            known().folders.insert(music.clone(), (until, vec![]));
            let done = rename(&other, &music);
            assert_eq!(done.is_ok(), kind == Phone::Late, "{from}: {done:?}");
            assert!(!known().folders.contains_key(&music), "{from}, {kind:?}");
            // (if it doesn't answer, `make` says so)
            assert_eq!(is_free(&music.join("Photo.jpg")), done.is_err());
        }
    }

    /// It has one name in both folders while it is moved, and nothing else loses that.
    #[test]
    fn a_phone_moves_something_or_it_stays() {
        let kinds = [
            Phone::Usual,
            Phone::NoGio,
            Phone::Fixed,
            Phone::Stuck,
            Phone::Unsure,
            Phone::Late,
        ];
        let kinds = kinds.into_iter().chain([Phone::Moves, Phone::MovesOld]);
        for (kind, is_dir) in kinds.flat_map(|kind| [(kind, false), (kind, true)]) {
            // (what else is in the old and in the new folder)
            for (old, new, others, there) in [
                ("x", "x", vec![], vec![]),
                ("x", "x", vec!["y"], vec!["y"]),
                ("x", "Y", vec![], vec!["X"]),
                ("x", "Y", vec!["y"], vec![]),
                ("x", "Y", vec!["y"], vec!["X"]),
                ("x", "X", vec![], vec![]),
                (
                    "longname.jpeg",
                    "LONGNA~1.JPE",
                    vec![],
                    vec!["LongName.jpeg2"],
                ),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let phone = phone(dir.path(), kind);
                let [a, b] = ["A", "B"].map(|name| phone.join(name));
                let put = |dir: &Path, name: &str, text: &str| {
                    fs::create_dir_all(dir).unwrap();
                    let mut file = dir.join(name);
                    if is_dir {
                        fs::create_dir(&file).unwrap();
                        file.push("in");
                    }
                    fs::write(file, text).unwrap();
                };
                put(&a, old, "it");
                fs::create_dir(&b).unwrap();
                others.iter().for_each(|name| put(&a, name, name));
                there.iter().for_each(|name| put(&b, name, name));
                let all = || {
                    settle();
                    let list = |dir: &Path| {
                        let items = fs::read_dir(dir).unwrap().map(|item| {
                            let p = item.unwrap().path();
                            let file = if is_dir { p.join("in") } else { p.clone() };
                            (
                                p.strip_prefix(&phone).unwrap().to_owned(),
                                fs::read_to_string(file).unwrap(),
                            )
                        });
                        items.collect::<Vec<_>>()
                    };
                    let mut all = [list(&a), list(&b)].concat();
                    all.sort();
                    all
                };
                let what = format!("{kind:?}, {is_dir}, {old}, {new}, {others:?}, {there:?}");
                let before = all();
                let done = rename(&a.join(old), &b.join(new));
                let is_short = new.contains('~') && !there.is_empty();
                let is_refused = kind == Phone::Stuck
                    || is_short
                    || old != new
                        && is_dir
                        && [Phone::NoGio, Phone::Fixed, Phone::Unsure].contains(&kind);
                assert_eq!(done.is_err(), is_refused, "{what}: {done:?}");
                let mut after = before.clone();
                if !is_refused {
                    let it = after.iter_mut().find(|(_, text)| text == "it").unwrap();
                    it.0 = Path::new("B").join(new);
                    after.sort();
                }
                // (what comes next goes by that, without a new look)
                let is_known = |dir: &Path, name: &str| {
                    let dir = dir.canonicalize().unwrap();
                    has(&dir, name.as_ref()).unwrap()
                };
                assert_eq!(is_known(&a, old), is_refused, "{what}");
                assert_eq!(is_known(&a, new), is_refused && old == new, "{what}");
                assert_eq!(is_known(&b, new), !is_refused, "{what}");
                assert_eq!(all(), after, "{what}: {done:?}");
                // (and back again at once)
                if !is_refused {
                    assert!(is_free(&a.join(old)), "{what}");
                    assert!(rename(&b.join(new), &a.join(old)).unwrap(), "{what}");
                    assert_eq!(all(), before, "{what}");
                }
            }
        }
        // From elsewhere, it has to be copied.
        let dir = tempfile::tempdir().unwrap();
        let phone = phone(dir.path(), Phone::Usual);
        let camera = dir.path().join("gvfs/gphoto2:host=Camera_1");
        fs::create_dir(&camera).unwrap();
        for from in [dir.path(), &camera] {
            fs::write(from.join("x"), "").unwrap();
            let e = rename(&from.join("x"), &phone.join("x")).unwrap_err();
            assert_eq!(e.raw_os_error(), Some(libc::EXDEV));
        }
        assert!(!rename(&phone.join("x"), &dir.path().join("y")).unwrap());
    }

    #[test]
    fn what_gets_no_name_in_the_other_folder_goes_back() {
        for kind in [Phone::Changes, Phone::MovesChanges] {
            let dir = tempfile::tempdir().unwrap();
            let phone = phone(dir.path(), kind);
            let [a, b] = ["A", "B"].map(|name| phone.join(name));
            for folder in [&a, &b] {
                fs::create_dir(folder).unwrap();
            }
            // (so it can't have the new name before it is there)
            for name in ["x", "b_"] {
                fs::write(a.join(name), name).unwrap();
            }
            let e = rename(&a.join("x"), &b.join("b?")).unwrap_err();
            assert_eq!(e.to_string(), "This device makes “b_” of that name");
            for name in ["x", "b_"] {
                assert_eq!(fs::read_to_string(a.join(name)).unwrap(), name);
            }
            settle();
            let left = [&a, &b].map(|dir| fs::read_dir(dir).unwrap().count());
            assert_eq!(left, [2, 0], "{kind:?}");
        }
    }

    /// gvfs would find it by its old path, and could give it a name there that something else has.
    #[test]
    fn what_can_be_in_the_other_folder_gets_no_other_name() {
        for (old, others) in [("x", vec![]), ("X", vec!["b"])] {
            let dir = tempfile::tempdir().unwrap();
            let phone = phone(dir.path(), Phone::Silent);
            let [a, b] = ["A", "B"].map(|name| phone.join(name));
            for folder in [&a, &b] {
                fs::create_dir(folder).unwrap();
            }
            fs::write(a.join(old), "it").unwrap();
            fs::write(b.join("x"), "theirs").unwrap();
            others
                .iter()
                .for_each(|name| fs::write(a.join(name), "").unwrap());
            let e = rename(&a.join(old), &b.join("B")).unwrap_err().to_string();
            let names = renamed(&phone);
            assert_eq!(names.len(), 1, "{names:?}");
            assert!(
                e.contains(&format!("It is called “{}” in “", names[0].1)),
                "{e}"
            );
            assert!(e.contains("/A” or “") && e.ends_with("/B” now"), "{e}");
            let text = |name: &str| fs::read_to_string(b.join(name)).unwrap();
            assert_eq!([text(&names[0].1), text("x")], ["it", "theirs"]);
        }
    }

    #[test]
    fn both_names_are_told_if_it_can_have_each_of_them() {
        for (from, is_dir) in [("A/x", false), ("B/x", false), ("A/x", true), ("B/x", true)] {
            let dir = tempfile::tempdir().unwrap();
            let phone = phone(dir.path(), Phone::Mute).canonicalize().unwrap();
            for folder in ["A", "B"] {
                fs::create_dir(phone.join(folder)).unwrap();
            }
            // (so it can't have the new name before it is there)
            fs::write(phone.join("A/y"), "").unwrap();
            match is_dir {
                true => fs::create_dir(phone.join(from)).unwrap(),
                false => fs::write(phone.join(from), "").unwrap(),
            }
            let e = rename(&phone.join(from), &phone.join("B/y")).unwrap_err();
            let e = e.to_string().replace(phone.to_str().unwrap(), "");
            let old = match renamed(&phone).as_slice() {
                [(old, _)] | [_, (old, _)] => old.clone(),
                names => panic!("{names:?}"),
            };
            let now = format!(". It is called “{old}” or “y” in “/B” now");
            assert!(e.ends_with(&now), "{from}, {is_dir}: {e}");
            // (gvfs copies files, but not folders)
            assert_eq!(e.contains("incomplete copy"), !is_dir, "{from}: {e}");
            assert_eq!(old == "x", from == "B/x");
            assert!(phone.join("B/y").exists());
        }
    }

    /// The old name comes back, but the phone says that it doesn't.
    #[test]
    fn a_name_that_came_back_is_not_free() {
        let dir = tempfile::tempdir().unwrap();
        let phone = phone(dir.path(), Phone::ChangesLate);
        for name in ["a", "b"] {
            fs::write(phone.join(name), name).unwrap();
        }
        let e = rename(&phone.join("a"), &phone.join("c?")).unwrap_err();
        assert_eq!(e.to_string(), "This device makes “c_” of that name");
        // (what comes next at once goes by that)
        let next = rename(&phone.join("b"), &phone.join("A"));
        assert_eq!(next.unwrap_err().kind(), ErrorKind::AlreadyExists);
        for name in ["a", "b"] {
            assert_eq!(fs::read_to_string(phone.join(name)).unwrap(), name);
        }
    }

    #[test]
    fn a_folder_that_comes_in_the_place_of_a_file_stays_there() {
        let dir = tempfile::tempdir().unwrap();
        let phone = phone(dir.path(), Phone::Swapped);
        let [old, new] = ["a", "b"].map(|name| phone.join(name));
        fs::write(&old, "text").unwrap();
        let e = rename(&old, &new).unwrap_err().to_string();
        assert_eq!(e, "libmtp error:  could not set object string.");
        assert!(old.is_dir() && !new.exists());
    }

    /// A phone doesn't answer any more, or makes only a part of a copy.
    #[test]
    fn what_is_not_sure_is_said() {
        use Phone::*;
        // (gvfs has tried it after `gio` then)
        let not_found = crate::fs::ops::io_msg(&ErrorKind::NotFound.into());
        let changed = |dir, name| {
            let more = "this device can have made another name of";
            format!("It is in “{dir}” now, but {more} “{name}”")
        };
        let part = |dir, name| format!("“{name}” in “{dir}” can be an incomplete copy of it");
        let one_of = |e: &str, names, dirs| format!("{e}. It is called {names} in {dirs} now");
        let back = format!("{not_found}. {}", part("/A", "x"));
        for (kind, old, new, why) in [
            (StuckMute, "A/x", "B/y", one_of(&back, "“y” or “x”", "“/A”")),
            (ChangesSilent, "A/x", "A/y?", changed("/A", "y?")),
            (ChangesSilent, "A/😀", "B/😀", changed("/B", "😀")),
            (Breaks, "A/x", "A/y", part("/A", "y")),
            (Breaks, "A/x", "B/x", part("/B", "x")),
            (
                BreaksSilent,
                "A/x",
                "A/y",
                one_of(&part("/A", "y"), "“x” or “y”", "“/A”"),
            ),
            (
                BreaksSilent,
                "A/x",
                "B/x",
                one_of(&part("/B", "x"), "“x”", "“/A” or “/B”"),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let phone = phone(dir.path(), kind).canonicalize().unwrap();
            for folder in ["A", "B"] {
                fs::create_dir(phone.join(folder)).unwrap();
            }
            fs::write(phone.join(old), "it").unwrap();
            let e = rename(&phone.join(old), &phone.join(new)).unwrap_err();
            let said = e.to_string().replace(phone.to_str().unwrap(), "");
            let eio = crate::fs::ops::io_msg(&io::Error::from_raw_os_error(libc::EIO));
            assert_eq!(said, format!("{eio}. {why}"), "{kind:?}");
            let both = [old, new].map(|p| phone.join(p).exists());
            assert_eq!(both == [true; 2], [Breaks, BreaksSilent].contains(&kind));
        }
    }

    /// A link to a folder on a phone can lead to another folder by the time something is made there.
    #[test]
    fn new_items_come_to_the_folder_that_was_looked_at() {
        let dir = tempfile::tempdir().unwrap();
        let phone = phone(dir.path(), Phone::Usual);
        let [a, b, link] = [phone.join("A"), phone.join("B"), dir.path().join("link")];
        for folder in [&a, &b] {
            fs::create_dir(folder).unwrap();
        }
        std::os::unix::fs::symlink(&a, &link).unwrap();
        let made = make(&link.join("photo.jpg"), |p| {
            fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(&b, &link).unwrap();
            fs::write(p, "new")
        });
        made.unwrap();
        assert!(a.join("photo.jpg").exists() && !b.join("photo.jpg").exists());
    }

    #[test]
    fn what_can_not_go_back_is_found_by_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let phone = phone(dir.path(), Phone::Usual).canonicalize().unwrap();
        let [a, b] = ["A", "B"].map(|name| phone.join(name));
        for folder in [&a, &b] {
            fs::create_dir(folder).unwrap();
        }
        let said = || {
            let e = io::Error::from_raw_os_error(libc::EIO);
            forget(|at| at.starts_with(&phone));
            let e = is_called(&e, "x".as_ref(), &[&a, &b]).to_string();
            e.replace(phone.to_str().unwrap(), "")
        };
        let both = said();
        assert!(both.ends_with(". It is called “x” in “/A” or “/B” now"));
        for (folder, name) in [(&a, "/A"), (&b, "/B")] {
            fs::write(folder.join("x"), "x").unwrap();
            assert_eq!(said(), both.replace("“/A” or “/B”", &format!("“{name}”")));
            fs::remove_file(folder.join("x")).unwrap();
        }
        fs::remove_dir(&b).unwrap();
        assert_eq!(said(), both);
    }

    #[test]
    fn a_name_that_gvfs_can_not_give_is_said() {
        let dir = tempfile::tempdir().unwrap();
        let phone = phone(dir.path(), Phone::ChangesNoGio);
        let phone = phone.canonicalize().unwrap();
        fs::write(phone.join("a.txt"), "text").unwrap();
        let e = rename(&phone.join("a.txt"), &phone.join("b?")).unwrap_err();
        let why = "This device makes “b_” of that name. It is called “b_” in";
        let why = format!("{why} “{}” now", phone.display());
        assert_eq!(e.to_string(), why);
        assert!(phone.join("b_").exists() && !is_free(&phone.join("B_")));
        // (or it has given it, and doesn't say so)
        let dir = tempfile::tempdir().unwrap();
        let phone = super::tests::phone(dir.path(), Phone::Unsure);
        fs::write(phone.join("a.txt"), "text").unwrap();
        assert!(rename(&phone.join("a.txt"), &phone.join("b")).unwrap());
        assert!(!phone.join("a.txt").exists() && !is_free(&phone.join("B")));
    }

    #[test]
    fn what_another_program_has_moved_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let phone = phone(dir.path(), Phone::Moves);
        let [a, b] = ["A", "B"].map(|name| phone.join(name));
        for folder in [&a, &b] {
            fs::create_dir(folder).unwrap();
        }
        fs::write(a.join("x"), "x").unwrap();
        assert!(is_free(&a.join("y")) && !is_gone(&a.join("x")));
        moved_by_others(&a.join("x"), &b.join("x"));
        assert!(fs::symlink_metadata(a.join("x")).is_ok());
        assert!(is_gone(&a.join("x")) && !is_gone(&b.join("x")));
        // (elsewhere, there is nothing to find out)
        assert!(!is_gone(&dir.path().join("x")));
    }

    /// It has a list of its own.
    #[test]
    fn what_another_window_has_made_is_seen() {
        let dir = tempfile::tempdir().unwrap();
        let phone = phone(dir.path(), Phone::Usual).canonicalize().unwrap();
        let [a, new, old] = ["a", "Photo.jpg", "photo.jpg"].map(|name| phone.join(name));
        fs::write(&a, "a").unwrap();
        make(&phone.join("b"), |_| Ok(())).unwrap();
        assert!(is_free(&new));
        let turn = take_turn(&[&phone], false).unwrap();
        assert_eq!(turn.len(), 1);
        fs::write(&old, "old").unwrap();
        turn[0].write_all_at(b"another", 0).unwrap();
        // (it is still looking)
        let made = std::thread::spawn({
            let new = new.clone();
            move || (make(&new, |_| Ok(())).is_err(), rename(&a, &new).is_err())
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(!made.is_finished());
        drop(turn);
        assert_eq!(made.join().unwrap(), (true, true));
        assert_eq!(fs::read(&old).unwrap(), b"old");
        // (two folders at a time, in any order)
        let [a, b] = ["A", "B"].map(|name| phone.join(name));
        std::thread::scope(|scope| {
            scope.spawn(|| (0..20).for_each(|_| drop(take_turn(&[&b], true))));
            for dirs in [[&a, &b], [&b, &a], [&a, &a]] {
                scope.spawn(move || {
                    (0..200).for_each(|_| drop(take_turn(&dirs.map(|dir| &**dir), false)))
                });
            }
        });
    }

    /// What another window knows about the folders in it isn't right any more.
    #[test]
    fn a_folder_only_gets_another_path_if_no_window_looks_at_any() {
        let dir = tempfile::tempdir().unwrap();
        let phone = phone(dir.path(), Phone::Usual).canonicalize().unwrap();
        fs::create_dir(phone.join("Music")).unwrap();
        fs::write(phone.join("x"), "x").unwrap();
        // (one that has nothing to do with the folder that both are in)
        let mut others = (0..).map(|n| phone.join(format!("Music/{n}")));
        let other = others.find(|p| turn_of(p) != turn_of(&phone)).unwrap();
        let turn = take_turn(&[&other], false).unwrap();
        assert!(rename(&phone.join("x"), &phone.join("y")).unwrap());
        let renamed = std::thread::spawn({
            let [from, to] = ["Music", "Old"].map(|name| phone.join(name));
            move || rename(&from, &to).unwrap()
        });
        std::thread::sleep(Duration::from_millis(100));
        assert!(!renamed.is_finished() && phone.join("Music").exists());
        turn[0].write_all_at(b"another", 0).unwrap();
        drop(turn);
        assert!(renamed.join().unwrap() && phone.join("Old").exists());
        assert_eq!(take_turn(&[], true).unwrap().len(), TURNS as usize);
    }

    /// Two of them could make the same thing there otherwise.
    #[test]
    fn nothing_is_made_if_other_windows_can_not_be_kept_away() {
        let dir = tempfile::tempdir().unwrap();
        let phone = phone(dir.path(), Phone::Usual).join("no turns");
        fs::create_dir(&phone).unwrap();
        fs::write(phone.join("x"), "x").unwrap();
        let new = phone.join("new");
        let e = make(&new, |new| fs::write(new, "new")).unwrap_err();
        let why = "Other windows of Filespace can't be kept away from this device: No such file or folder";
        assert_eq!(e.to_string(), why);
        assert_eq!(rename(&phone.join("x"), &new).unwrap_err().to_string(), why);
        assert!(phone.join("x").exists() && !new.exists());
    }

    #[test]
    fn a_short_name_of_a_memory_card_is_refused() {
        let can_be = |short: &str, long: &str| {
            parts_of_short(short).is_some_and(|parts| can_be_short_for(parts, long.as_ref()))
        };
        for (short, long) in [
            ("LONGFI~1.TXT", "longfilename.txt"),
            ("longfi~2.txt", "Long File Name.TXT"),
            ("LONGF~12.TXT", "longfilename.txt"),
            ("LO3F7A~1.TXT", "longfilename.txt"),
            ("AB~1.HTM", "a b.html"),
            ("A_B~1", "a+b"),
            ("ARCHIV~1.GZ", "archive.tar.gz"),
            ("NOMEDI~1", ".nomedia"),
            ("GR__E~1.TEX", "gr\u{fc}\u{df}e.text"),
            ("GR\u{dc}E~1.TXT", "gr\u{fc} e.txt"),
            ("__3F7A~1.TEX", "\u{65e5}\u{672c}.text"),
        ] {
            assert!(can_be(short, long), "{short}, {long}");
        }
        for (short, long) in [
            ("LONGFI~1.TXT", "longfi~1.txt"),
            ("LONGFI~1.TXT", "LONGFI~2.TXT"),
            ("LONGFI~1.TXT", "longfile.txt"),
            ("LONGFI~1.TXT", "longfilename.jpg"),
            ("LONGFI~1.TXT", "long.txt"),
            ("LO~1.TXT", "longfilename.txt"),
            ("LONGFI~X.TXT", "longfilename.txt"),
            ("LONGFI~.TXT", "longfilename.txt"),
            ("LONGFIL~.TXT", "longfilename.txt"),
            ("LONGFILE~1.TXT", "longfilename.txt"),
            ("LOXYZW~1.TXT", "longfilename.txt"),
            ("longfilename.txt", "longfilename2.txt"),
            ("BEEF~1.TXT", "longfilename.txt"),
        ] {
            assert!(!can_be(short, long), "{short}, {long}");
        }
        let dir = tempfile::tempdir().unwrap();
        let phone = phone(dir.path(), Phone::Usual);
        let [long, short, x] =
            ["longfilename.txt", "LONGFI~1.TXT", "x"].map(|name| phone.join(name));
        for file in [&long, &x] {
            fs::write(file, "text").unwrap();
        }
        assert!(!is_free(&short) && taken_by(&short).is_none());
        let why = "“LONGFI~1.TXT” can be the short name of “longfilename.txt” on this device. Rename it first";
        assert_eq!(make(&short, |_| Ok(())).unwrap_err().to_string(), why);
        fs::write(phone.join("longfilename.tx+"), "text").unwrap();
        for name in ["LONGFI~1.TXT.", " longfi~1.txt . ", "LONGFI~1.TX?"] {
            assert!(!is_free(&phone.join(name)), "{name}");
            assert!(make(&phone.join(name), |_| Ok(())).is_err(), "{name}");
        }
        assert_eq!(rename(&x, &short).unwrap_err().to_string(), why);
        fs::remove_file(&long).unwrap();
        assert!(rename(&x, &short).unwrap());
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

    /// For a moment, the system still remembers what had the name before.
    #[test]
    fn a_name_that_has_just_become_free_can_be_used() {
        let dir = tempfile::tempdir().unwrap();
        let [from, to] = ["from", "to"].map(|name| dir.path().join(name));
        fs::write(&from, "text").unwrap();
        fs::write(&to, "old").unwrap();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(200));
                fs::remove_file(&to).unwrap();
            });
            by_gvfs(&from, &to).unwrap();
        });
        assert_eq!(fs::read_to_string(&to).unwrap(), "text");
        // what stays there is not replaced
        fs::write(&from, "new").unwrap();
        let refused = by_gvfs(&from, &to).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&to).unwrap(), "text");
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
            // (some signs of Greek are a letter and an accent)
            ("\u{3b1}\u{345}\u{301}", "\u{3b1}\u{3b9}\u{301}"),
            ("\u{1fc2}\u{5b0}", "\u{1fca}\u{399}\u{5b0}"),
            ("\u{1f80}", "\u{1f08}\u{399}"),
        ] {
            assert!(same(a, b), "{a:?}, {b:?}");
        }
        for (a, b) in [("\u{e9}", "e"), ("a b", "ab"), (".a", "a"), ("a?", "a")] {
            assert!(!same(a, b), "{a:?}, {b:?}");
        }
    }
}
