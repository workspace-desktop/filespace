//! Launching: default apps, "Open With" (freedesktop .desktop entries + mimeinfo), terminals.
//!
//! Desktop entries are parsed once and cached (see [`refresh_apps`] / [`warm_cache`]); the
//! per-MIME application lists are cached too, so `apps_for_mime` is cheap after the first call.
//! Every launch spawns a detached process (own process group) and never waits for it; a tiny
//! reaper thread collects the exit status so no zombies are left behind.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};

#[derive(Clone, Debug, PartialEq)]
pub struct DesktopApp {
    /// Desktop file id, e.g. "org.gnome.TextEditor.desktop".
    pub id: String,
    pub name: String,
    /// Exec line with field codes.
    pub exec: String,
    pub icon: Option<String>,
    pub terminal: bool,
    pub is_default: bool,
}

/// MIME type for a path: "inode/directory" for folders, `inode/fifo` / `inode/socket` /
/// `inode/chardevice` / `inode/blockdevice` for special files (which are never opened),
/// otherwise by extension (mime_guess), falling back to "application/octet-stream" (or
/// "text/plain" if the first [`SNIFF_BYTES`] bytes are valid UTF-8). Tracker modules are
/// recognized by their header and reported as "audio/x-mod".
pub fn mime_of(path: &Path) -> String {
    let meta = std::fs::metadata(path).ok();
    if let Some(m) = &meta {
        if m.is_dir() {
            return "inode/directory".into();
        }
        if let Some(special) = special_mime(&m.file_type()) {
            return special.into();
        }
    }
    let guess = mime_guess::from_path(path).first_raw();
    if meta.is_some() && (guess.is_none() || guess == Some("video/mpeg")) {
        // The MIME table calls every `.mod` an MPEG video and has no entry for most other
        // tracker formats. `go.mod` is text.
        let named_mod = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("mod"));
        if (guess.is_none() || named_mod) && crate::fs::tracker::is_module_file(path) {
            return "audio/x-mod".into();
        }
        if named_mod && sniff_text(path) {
            return "text/plain".into();
        }
    }
    if let Some(m) = guess {
        return m.to_string();
    }
    if meta.is_some() && sniff_text(path) {
        "text/plain".into()
    } else {
        "application/octet-stream".into()
    }
}

/// shared-mime-info type of a non-regular, non-directory file; `None` for files and folders.
pub fn special_mime(ft: &std::fs::FileType) -> Option<&'static str> {
    use std::os::unix::fs::FileTypeExt;
    if ft.is_file() || ft.is_dir() {
        None
    } else if ft.is_fifo() {
        Some("inode/fifo")
    } else if ft.is_socket() {
        Some("inode/socket")
    } else if ft.is_char_device() {
        Some("inode/chardevice")
    } else if ft.is_block_device() {
        Some("inode/blockdevice")
    } else {
        Some("application/octet-stream")
    }
}

/// Bytes read when sniffing a file's content type.
pub const SNIFF_BYTES: u64 = 512;

/// Open `path` for reading only if it is a regular file (symlinks followed). Never opens FIFOs,
/// sockets or devices: the type is checked before opening, the file is opened with
/// `O_NONBLOCK | O_NOCTTY` (defense in depth against a FIFO/device swapped in between check and
/// open), and the type is re-checked with `fstat` on the open descriptor.
pub fn open_regular_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let not_regular =
        || std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file");
    if !std::fs::metadata(path)?.file_type().is_file() {
        return Err(not_regular());
    }
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    if !f.metadata()?.file_type().is_file() {
        return Err(not_regular());
    }
    Ok(f)
}

/// Lower the address-space limit to `bytes`, never above an inherited hard limit (raising
/// it would fail). For `pre_exec`: getrlimit/setrlimit are async-signal-safe.
pub(crate) fn cap_address_space(bytes: u64) -> std::io::Result<()> {
    let mut cur = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: valid out-pointer
    if unsafe { libc::getrlimit(libc::RLIMIT_AS, &mut cur) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let cap = (bytes as libc::rlim_t).min(cur.rlim_max);
    // never loosen either limit: a lower inherited soft limit stays
    let limit = libc::rlimit {
        rlim_cur: cap.min(cur.rlim_cur),
        rlim_max: cap,
    };
    // SAFETY: valid pointer to an initialized rlimit
    if unsafe { libc::setrlimit(libc::RLIMIT_AS, &limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// The head of a (regular) file, at most that many bytes.
fn head_of(path: &Path, most: u64) -> Option<Vec<u8>> {
    let mut head = Vec::new();
    let file = open_regular_file(path).ok()?;
    file.take(most).read_to_end(&mut head).ok()?;
    Some(head)
}

/// Is this head of a file valid UTF-8 without NUL bytes?
fn is_utf8(head: &[u8]) -> bool {
    // (a multi-byte sequence cut off at its end is fine)
    let valid = std::str::from_utf8(head).map_or_else(|e| e.error_len().is_none(), |_| true);
    valid && !head.contains(&0)
}

fn sniff_text(path: &Path) -> bool {
    head_of(path, SNIFF_BYTES).is_some_and(|head| is_utf8(&head))
}

/// Whether the file looks like a text: its head is UTF-8, or in whatever encoding, but without
/// control characters. (`gio` goes by those as well, but looks at less.)
fn looks_like_text(path: &Path) -> bool {
    // Some are usual in texts: those for bold letters on old printers, the end of texts of DOS, and
    // colors.
    let usual = |b: &u8| {
        !b.is_ascii_control() || b.is_ascii_whitespace() || matches!(b, b'\x08' | b'\x1a' | b'\x1b')
    };
    head_of(path, 1 << 16).is_some_and(|head| is_utf8(&head) || head.iter().all(usual))
}

/// What Filespace runs itself instead of looking for an application: `*.AppImage` (any case), and
/// compiled programs whose name doesn't claim to be another kind of file. (A program called
/// `photo.jpg` opens like any `.jpg`. For scripts see [`is_script`].)
fn is_program(path: &Path) -> bool {
    let has_ending = |e: &str| path.extension().is_some_and(|x| x.eq_ignore_ascii_case(e));
    if has_ending("AppImage") {
        return !path.is_dir();
    }
    // (the table knows `.run`, the usual ending of installers, but not what is in one)
    let kind = mime_guess::from_path(path).first_raw();
    (kind.is_none_or(|k| k == "application/octet-stream") || has_ending("run"))
        && open_regular_file(path).is_ok_and(|f| is_elf_program(&f).unwrap_or(false))
}

/// Machine numbers of the programs this computer runs, 32-bit ones included. Empty: not known.
const MACHINES: &[u64] = if cfg!(target_arch = "x86_64") {
    &[62, 3]
} else if cfg!(target_arch = "aarch64") {
    &[183, 40]
} else {
    &[]
};

/// Whether `f` is an ELF file made to be started on this computer. Most programs have the same
/// type as shared libraries, so they can be loaded anywhere; unlike those they name the loader
/// that starts them, or carry a flag if they need none.
fn is_elf_program(f: &std::fs::File) -> std::io::Result<bool> {
    const EXEC: u64 = 2;
    const DYN: u64 = 3;
    const PT_DYNAMIC: u64 = 2;
    const PT_INTERP: u64 = 3;
    const DT_FLAGS_1: u64 = 0x6fff_fffb;
    const DF_1_PIE: u64 = 0x0800_0000;

    // up to `len` bytes from `at` (both may come from the file; real ones are far below the limit)
    let read = |at: u64, len: u64| -> std::io::Result<Vec<u8>> {
        let mut buf = vec![0; len.min(64 * 1024) as usize];
        let n = f.read_at(&mut buf, at)?;
        buf.truncate(n);
        Ok(buf)
    };
    // the little-endian number of `len` bytes at `at`, 0 where the data ends
    let num = |b: &[u8], at: usize, len: usize| {
        let bytes = b.get(at..at + len).unwrap_or_default();
        bytes.iter().rev().fold(0, |n, b| n << 8 | u64::from(*b))
    };
    let head = read(0, 64)?;
    if !head.starts_with(b"\x7fELF")
        || !(MACHINES.is_empty() || MACHINES.contains(&num(&head, 18, 2)))
    {
        return Ok(false);
    }
    match num(&head, 16, 2) {
        EXEC => return Ok(true),
        DYN => {}
        _ => return Ok(false),
    }
    // the size of addresses; where the list of segments is, the size of an entry and their number
    let (word, list, size, count) = if num(&head, 4, 1) == 2 {
        (8, num(&head, 32, 8), num(&head, 54, 2), num(&head, 56, 2))
    } else {
        (4, num(&head, 28, 4), num(&head, 42, 2), num(&head, 44, 2))
    };
    for segment in read(list, size * count)?.chunks(size.max(1) as usize) {
        let started = match num(segment, 0, 4) {
            PT_INTERP => true,
            PT_DYNAMIC => {
                let (at, len) = (num(segment, word, word), num(segment, word * 4, word));
                read(at, len)?
                    .chunks(word * 2)
                    .any(|e| num(e, 0, word) == DT_FLAGS_1 && num(e, word, word) & DF_1_PIE != 0)
            }
            _ => false,
        };
        if started {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Endings of scripts that the type table knows. (`.bash`, `.rb` and many more it doesn't.)
const SCRIPTS: &[&str] = &[
    "coffee", "csh", "dart", "js", "lua", "mjs", "php", "pl", "py", "rs", "run", "sh", "tcl", "tk",
    "ts",
];

/// A script that can run: a file whose first line names the program for it (`#!`). It is marked as
/// executable, which only what people download to run may lack; a marked `.sh` may lack the line.
/// As in [`is_program`], a name that says it is something else counts.
fn is_script(path: &Path) -> bool {
    let ending = path.extension().unwrap_or_default().to_ascii_lowercase();
    let ending = ending.to_str().unwrap_or_default();
    let kind = mime_guess::from_path(path).first_raw();
    // (some launchers name `xdg-open` in their first line, see [`launcher`])
    if !(kind.is_none_or(|k| k == "application/octet-stream") || SCRIPTS.contains(&ending))
        || ending == "desktop"
    {
        return false;
    }
    let Ok(f) = open_regular_file(path) else {
        return false;
    };
    let named = first_line(&f).is_some();
    if f.metadata()
        .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
    {
        named || ending == "sh"
    } else {
        named && matches!(ending, "sh" | "bash" | "run" | "bin")
    }
}

/// What follows `#!` in the first line of `f`, without space around it. (`#![…]` is Rust.)
fn first_line(f: &std::fs::File) -> Option<Vec<u8>> {
    let mut head = [0; SNIFF_BYTES as usize];
    let len = f.read_at(&mut head, 0).ok()?;
    let line = head[..len].strip_prefix(b"#!")?.split(|b| *b == b'\n');
    let line = line.into_iter().next()?.trim_ascii();
    (!line.starts_with(b"[")).then(|| line.to_vec())
}

/// The command that runs the script `f` from `path`. Like the system does it: the program its first
/// line names, then all that follows there as one argument, then the file. That needs no mark on
/// the file, and works on drives that can't have one. (Only the system wants the whole path of the
/// program there.)
fn script_command(f: &std::fs::File, path: &Path) -> Vec<OsString> {
    let line = first_line(f).unwrap_or_default();
    let words = line.splitn(2, |b| b" \t".contains(b));
    let words = words.map(<[u8]>::trim_ascii).filter(|w| !w.is_empty());
    let mut command: Vec<OsString> = words.map(|w| OsStr::from_bytes(w).into()).collect();
    if command.is_empty() {
        command.push(SH.into());
    }
    command.push(path.into());
    command
}

/// A `.desktop` file that names a program.
struct Launcher {
    entry: AppEntry,
    /// The folder it wants to run in, if that is there.
    folder: Option<PathBuf>,
    /// The command it runs, all of it, written as for a shell, so that no two look the same.
    command: String,
}

/// The launcher `f`, opened from the absolute `path`, if that is one and the user can be shown its
/// command. What it names can be on a drive that is gone, which must not hold up the window.
fn launcher(f: &std::fs::File, path: &Path) -> Result<Option<Launcher>, String> {
    let f = f.try_clone().map_err(|e| e.to_string())?;
    let found = super::mounts::look(&[path.to_owned()], move |path| read_launcher(&f, path));
    let found = found.map_err(|_| "it needs a drive that is not responding")?;
    found.into_iter().next().unwrap_or(Ok(None))
}

fn read_launcher(f: &std::fs::File, path: &Path) -> Result<Option<Launcher>, String> {
    const MOST: u64 = 1 << 20;
    let mut text = String::new();
    if f.take(MOST + 1).read_to_string(&mut text).is_err() {
        return Ok(None);
    }
    // (a part of its command could be another one)
    if text.len() as u64 > MOST {
        return Err("it is too large for a file that starts a program".into());
    }
    Ok(parse_launcher(&text, path))
}

fn parse_launcher(text: &str, path: &Path) -> Option<Launcher> {
    let id = path.file_name()?.to_string_lossy();
    let entry = parse_entry(&id, path, text, &locale_keys(), &current_desktops())?.ok()?;
    if let Some(wanted) = &entry.wanted {
        find_in_path(wanted)?;
    }
    let word = |word: &str| {
        if shell_safe(word) && !word.is_empty() && !word.contains(' ') {
            word.to_owned()
        } else {
            super::clipboard::shell_quote(word)
        }
    };
    let words = entry.commands(&[]).ok()?.concat();
    let words_shown = words.iter().map(|w| w.to_str().map(word));
    let mut command = words_shown.collect::<Option<Vec<_>>>()?.join(" ");
    let folder = entry.folder().map(Path::to_owned);
    if let Some(folder) = &folder {
        command = format!("cd {} && {command}", word(&folder.to_string_lossy()));
    }
    // (to start it would wait for its drive as well)
    let from = folder.as_deref().unwrap_or(Path::new(""));
    find_from(from, OsStr::new(words.first()?));
    (command.len() <= 5000).then_some(Launcher {
        entry,
        folder,
        command,
    })
}

/// Run the program `f`, opened from the absolute `path`, through its descriptor: exactly the file
/// that was checked, whatever `path` names by now.
fn run_open_file(f: &std::fs::File, path: &Path) -> Result<(), String> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::process::CommandExt;
    // above the standard descriptors, which the spawn points at /dev/null (if Filespace was
    // started with one closed, the file itself could have been opened as 0, 1 or 2)
    // SAFETY: F_DUPFD_CLOEXEC on a valid descriptor returns a new one we own
    let dup = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
    if dup < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    // SAFETY: `dup` is a fresh descriptor owned by nobody else
    let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(dup) };
    let fd = owned.as_raw_fd();
    let mut cmd = Command::new(format!("/proc/self/fd/{fd}"));
    cmd.arg0(path);
    if let Some(parent) = path.parent() {
        cmd.current_dir(parent);
    }
    // the child keeps the descriptor across exec, so an interpreter (#!) can open it too
    // SAFETY: fcntl on an inherited descriptor is async-signal-safe
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    spawn_command(cmd).map_err(|e| format!("{}: {e}", path.display()))
}

/// Identity of a file the user is asked about or agreed to run: its absolute path plus device, inode
/// and change time, so a moved, replaced or modified file (even with its mtime reset) asks again.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProgramStamp {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
    pub ctime: i64,
    pub ctime_nsec: i64,
}

impl ProgramStamp {
    fn new(absolute: &Path, m: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        ProgramStamp {
            path: absolute.to_owned(),
            dev: m.dev(),
            ino: m.ino(),
            ctime: m.ctime(),
            ctime_nsec: m.ctime_nsec(),
        }
    }
}

/// A file that runs without a question.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct Approved {
    #[serde(flatten)]
    file: ProgramStamp,
    /// In a terminal window.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    terminal: bool,
    /// What a launcher runs. (Its name can be a part of that, and depends on the language.)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    command: Option<String>,
}

/// What the user has agreed to run from now on, oldest first, bounded to [`MAX_APPROVED`].
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct ApprovedPrograms(#[serde(serialize_with = "savable")] Vec<Approved>);

const MAX_APPROVED: usize = 256;

/// Without those whose path is not UTF-8: such a program is asked about again next time.
fn savable<S: serde::Serializer>(programs: &[Approved], to: S) -> Result<S::Ok, S::Error> {
    to.collect_seq(programs.iter().filter(|p| p.file.path.to_str().is_some()))
}

impl ApprovedPrograms {
    /// Whether `asked` runs without a question: `Some(true)` in a terminal window.
    pub fn get(&self, asked: &Runnable) -> Option<bool> {
        let mut all = self.0.iter();
        let found = all.find(|a| a.file == asked.file && a.command.as_ref() == asked.command());
        found.map(|a| a.terminal)
    }

    /// Remember `asked`, replacing any earlier approval for the same path.
    pub fn approve(&mut self, asked: &Runnable, terminal: bool) {
        self.0.retain(|a| a.file.path != asked.file.path);
        self.0.push(Approved {
            file: asked.file.clone(),
            terminal,
            command: asked.command().cloned(),
        });
        let excess = self.0.len().saturating_sub(MAX_APPROVED);
        self.0.drain(..excess);
    }

    /// Ask about the file at `path` again. Returns whether it was remembered.
    pub fn forget(&mut self, path: &Path) -> bool {
        let before = self.0.len();
        self.0.retain(|a| a.file.path != path);
        self.0.len() < before
    }

    /// Three-way merge for `userdata.json` written by several windows: approvals either side
    /// added survive, ones dropped by the cap on either side stay dropped, still bounded.
    pub fn merge(base: &Self, ours: &Self, theirs: &Self) -> Self {
        let keep =
            |a: &Approved| !base.0.contains(a) || (ours.0.contains(a) && theirs.0.contains(a));
        let mut out: Vec<Approved> = theirs.0.iter().filter(|a| keep(a)).cloned().collect();
        for s in &ours.0 {
            if keep(s) && !out.contains(s) {
                // (both may hold the file, with and without a terminal window: the later one counts)
                out.retain(|a| a.file != s.file);
                out.push(s.clone());
            }
        }
        let excess = out.len().saturating_sub(MAX_APPROVED);
        out.drain(..excess);
        ApprovedPrograms(out)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    /// An AppImage or a compiled program.
    Program,
    Script,
    /// A `.desktop` file, with the command it runs.
    Launcher(String),
}

/// A file that can be run, as it was when the user was asked about it.
#[derive(Clone, Debug, PartialEq)]
pub struct Runnable {
    pub file: ProgramStamp,
    pub kind: Kind,
    /// A program that lacks the execute bit, like most downloaded ones.
    pub enable: bool,
}

impl Runnable {
    fn command(&self) -> Option<&String> {
        match &self.kind {
            Kind::Launcher(command) => Some(command),
            _ => None,
        }
    }
}

/// Open a file. Programs run if `approved` holds them, and are returned to ask about if not; nothing
/// runs then. The same goes for scripts and launchers, with `scripts`. The rest goes to the default
/// application ([`open_in_app`]), or `not_opened` gets the reason. Never waits for the child.
/// `terminal` is the user's (see [`open_terminal`]).
pub fn open_default(
    path: &Path,
    approved: &ApprovedPrograms,
    scripts: bool,
    terminal: &str,
    not_opened: impl FnOnce(String) + Send + 'static,
) -> Result<Option<Runnable>, String> {
    // Keep the original OS path intact (including spaces and non-UTF-8 bytes).
    // An absolute program path is essential when also setting its working directory.
    let path = std::path::absolute(path).map_err(|e| e.to_string())?;
    let mut in_terminal = false;
    let kind = if is_program(&path) {
        Kind::Program
    } else if scripts && is_script(&path) {
        Kind::Script
    } else if scripts
        && path.extension().is_some_and(|e| e == "desktop")
        && let Ok(f) = open_regular_file(&path)
        && let Some(launcher) = launcher(&f, &path)?
    {
        in_terminal = launcher.entry.terminal;
        Kind::Launcher(launcher.command)
    } else {
        open_in_app(&path, not_opened);
        return Ok(None);
    };
    let failed = |e: std::io::Error| format!("{}: {e}", path.display());
    let m = open_regular_file(&path).map_err(failed)?.metadata();
    let m = m.map_err(failed)?;
    let asked = Runnable {
        file: ProgramStamp::new(&path, &m),
        enable: kind == Kind::Program && m.permissions().mode() & 0o111 == 0,
        kind,
    };
    match approved.get(&asked) {
        // (without a terminal, a launcher that wants one can still be opened as a text)
        _ if in_terminal && detect_terminal().is_none() => Ok(Some(asked)),
        Some(window) if !asked.enable && (!window || has_terminal(terminal)) => {
            run(&asked, window.then_some(terminal)).map(|_| None)
        }
        _ => Ok(Some(asked)),
    }
}

/// Run the file the user agreed to, if it is still the one they were asked about: one replaced or
/// modified since then has a different stamp. With `terminal`, the user's (see [`open_terminal`]),
/// in a window of it. Returns the stamp of what runs, which marking it as executable changes.
pub fn run(asked: &Runnable, terminal: Option<&str>) -> Result<ProgramStamp, String> {
    const CHANGED: &str = "it changed after you were asked; open it again to confirm";
    let path = &asked.file.path;
    let f = open_regular_file(path).map_err(|e| e.to_string())?;
    let m = f.metadata().map_err(|e| e.to_string())?;
    if ProgramStamp::new(path, &m) != asked.file {
        return Err(CHANGED.into());
    }
    if let Kind::Launcher(command) = &asked.kind {
        // (read again, so it has to be the command that was shown)
        let launcher = launcher(&f, path)?.filter(|now| now.command == *command);
        let Launcher { entry, folder, .. } = launcher.ok_or(CHANGED)?;
        let started = entry.launch(&[], folder.as_deref());
        return started.map(|()| asked.file.clone());
    }
    let terminal = match terminal.map(command_terminal) {
        Some(None) => return Err("No terminal emulator found (set one in Options)".into()),
        found => found.flatten(),
    };
    let folder = path.parent().unwrap_or(path);
    let command = match asked.kind {
        Kind::Script => script_command(&f, path), // (by its path: many look for files beside it)
        _ => vec![path.into()],
    };
    if asked.kind == Kind::Script && terminal.is_none() {
        // To start it would wait for its drive. (This can take a moment, so it comes before the last
        // look at the file.)
        find_at_once(folder, &command[0])?;
    }
    #[cfg(test)]
    tests::meanwhile(path);
    let now = || f.metadata().map_err(|e| e.to_string());
    if ProgramStamp::new(path, &now()?) != asked.file {
        return Err(CHANGED.into());
    }
    let stamp = if asked.enable {
        let mode = m.permissions().mode();
        // Enabling execute must never activate dormant set-user-ID or set-group-ID bits.
        let new = (mode & !0o6000) | (mode & 0o444) >> 2;
        if new & 0o111 == 0 {
            return Err("the file is not readable".into());
        }
        f.set_permissions(std::fs::Permissions::from_mode(new))
            .map_err(|e| e.to_string())?;
        // (nothing else may have changed)
        let content = |m: &std::fs::Metadata| (m.len(), m.modified().ok());
        let now = now()?;
        if content(&now) != content(&m) {
            return Err(CHANGED.into());
        }
        ProgramStamp::new(path, &now)
    } else {
        asked.file.clone()
    };
    match terminal {
        Some(terminal) => terminal.run(&command, folder, &stamp)?,
        // the very file that was checked, whatever `path` names by now
        None if asked.kind == Kind::Program => run_open_file(&f, path)?,
        None => {
            let mut cmd = Command::new(&command[0]);
            cmd.args(&command[1..]).current_dir(folder);
            let program = command[0].to_string_lossy();
            spawn_command(cmd).map_err(|e| format!("{program}: {e}"))?;
        }
    }
    Ok(stamp)
}

/// Why a file could not be opened: it would have to know the application first.
pub const NO_APP: &str = "no application is set up for files like this";

/// Open a file in its default application, on a thread: other programs are asked about it, which
/// takes a moment. If it can't be opened, `failed` gets the reason there.
pub fn open_in_app(path: &Path, failed: impl FnOnce(String) + Send + 'static) {
    let path = path.to_owned();
    std::thread::spawn(move || find_and_open(&path).unwrap_or_else(failed));
}

/// `xdg-open` has the desktop open a file, but only the desktops it knows. On others it tries just
/// the applications for the very type, without a terminal if they need one, and then the web
/// browser. So Filespace looks for the application there, and for launchers on all of them.
fn find_and_open(path: &Path) -> Result<(), String> {
    let launcher = may_be_launcher(path);
    if desktop_opens_files() && !launcher {
        // (an address can have any name in it)
        let address = || super::clipboard::path_to_uri(path);
        return open_with_desktop(&path.to_str().map_or_else(address, str::to_owned));
    }
    refresh_apps();
    // (The default comes first. What the user has removed for one of its types stays out for the next.)
    let mut before = Vec::new();
    let mut first = |mime: String| {
        let apps = match before[..] {
            [] => apps_for_mime(&mime),
            _ => compute_apps_for_mime(&db(), &mime, &before).0,
        };
        before.push(mime);
        apps.into_iter().next()
    };
    let mut app = None;
    if !launcher {
        app = first(content_type(path, path));
        if app.is_none()
            && let Ok(file) = open_regular_file(path)
        {
            // (The name can be that of a copy, such as `notes.bak`. Without it, the content counts.)
            let unnamed = format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd());
            app = first(content_type(Path::new(&unnamed), path));
        }
    }
    // Any text can be edited: some have a type of their own without an application, such as scenes
    // of Godot. (A script can have an archive behind it, which only `gio` takes for a script.)
    if app.is_none() && (launcher || is_script(path) || looks_like_text(path)) {
        app = first("text/plain".into());
    }
    launch_app(&app.ok_or(NO_APP)?.id, &[path.to_path_buf()])
}

/// Whether this can be a launcher, also one that [`launcher`] can't make sense of. Some desktops
/// would start it without a question. So they don't get it, nor do applications for launchers, as
/// that of Xfce adds them to the panel: it opens as a text.
fn may_be_launcher(path: &Path) -> bool {
    const MOST: u64 = 1 << 20;
    const STARTS: [&[u8]; 2] = [b"Exec", b"DBusActivatable"];
    // (this is all that Xfce looks at, so a file that is just called `.desktop` counts, too)
    let name = path.as_os_str().as_bytes().to_ascii_lowercase();
    let names_program = |text: Vec<u8>| {
        let mut lines = text.split(|b| *b == b'\n').map(<[u8]>::trim_ascii_start);
        let starts = |line: &[u8]| STARTS.iter().any(|key| line.starts_with(key));
        lines.any(starts) || text.len() as u64 == MOST
    };
    // (others are links to websites, for example)
    name.ends_with(b".desktop") && head_of(path, MOST).is_none_or(names_program)
}

fn desktop_opens_files() -> bool {
    use crate::desktop::{Desktop, detect_desktop};
    let name = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    // (looks like GNOME, but has nothing of its own that opens files)
    let cosmic = name.split(':').any(|n| n.eq_ignore_ascii_case("COSMIC"));
    let known = matches!(
        detect_desktop(),
        Desktop::Gnome
            | Desktop::Kde
            | Desktop::Xfce
            | Desktop::Cinnamon
            | Desktop::Mate
            | Desktop::Lxqt
    );
    known && !cosmic
}

/// The type of a file as the applications know it: by its name and what is in it. `path` can also be
/// that of the open file, which has no name. `real` has one.
fn content_type(path: &Path, real: &Path) -> String {
    const KEY: &str = "standard::content-type";
    if is_other_text(path) {
        return "text/plain".into();
    }
    let args = ["info", "-a", KEY, "--"].map(OsStr::new);
    let args = args.into_iter().chain([path.as_os_str()]);
    let info = run_capture("gio", args, ANSWER_TIME);
    // (from the end: before it comes the path, which can have such a line in it)
    let mut lines = info.iter().flat_map(|text| text.lines()).rev();
    let found = lines.find_map(|l| l.trim().strip_prefix(KEY)?.strip_prefix(": "));
    if let Some(found) = found {
        return found.to_owned();
    }
    let guess = mime_of(path);
    // (without an ending that is known, `text/plain` only says that it is some text)
    let is_some_text = guess == "text/plain" && mime_guess::from_path(path).is_empty();
    if guess != "application/octet-stream" && !is_some_text {
        return guess;
    }
    // (`xdg-open` goes by this one. Its errors look like answers. It never looks at the name, and its
    // sandbox keeps it from what another program has open.)
    let args = ["--brief", "--dereference", "--mime-type", "--"].map(OsStr::new);
    let args = args.into_iter().chain([real.as_os_str()]);
    let is_type = |text: &String| text.contains('/') && !text.contains(char::is_whitespace);
    let found = run_capture("file", args, ANSWER_TIME).filter(is_type);
    found.unwrap_or(guess)
}

/// Whether the file is a text whose name the desktops only know for something else: TypeScript for
/// translations and maps (which are XML) or videos, `go.mod` for music, `.mdx` pages for games, keys
/// (`.key`, `.pub`) for presentations and publications, `.ks` settings for a store of keys,
/// `COPYING.LIB` for an archive, snapshots of tests (`.snap`) for packages, resources of Windows
/// (`.rc`) for menus of KDE and Standard ML (`.sml`) for presentations (both XML, too).
fn is_other_text(path: &Path) -> bool {
    const NAMES: &[&str] = &[
        "key", "ks", "lib", "mdx", "mod", "mts", "pub", "rc", "sml", "snap", "ts", "tsx",
    ];
    const XML: &[&[u8]] = &[b"<?xml", b"<!DOCTYPE", b"<TS", b"<smil", b"<tileset"];
    let ending = path.extension().unwrap_or_default().to_ascii_lowercase();
    if !NAMES.iter().any(|name| ending == *name) || !sniff_text(path) {
        return false;
    }
    let mut start = Vec::new();
    let file = open_regular_file(path);
    let read = file.and_then(|f| f.take(SNIFF_BYTES).read_to_end(&mut start));
    // (it may have a mark for the order of bytes)
    let start = start.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&start);
    let start = start.trim_ascii_start();
    read.is_ok() && !XML.iter().any(|xml| start.starts_with(xml))
}

/// Open a file or web address with the desktop's default application.
pub fn open_with_desktop(target: &str) -> Result<(), String> {
    let p = OsStr::new(target);
    match spawn_detached(&["xdg-open".into(), p.into()], None) {
        Ok(()) => Ok(()),
        Err(e1) => spawn_detached(&["gio".into(), "open".into(), p.into()], None)
            .map_err(|e2| format!("{e1}; {e2}")),
    }
}

/// Applications that declare support for `mime` (default first), from XDG_DATA_DIRS/applications.
/// Parent types (shared-mime-info subclasses, and text/* → text/plain) are included.
pub fn apps_for_mime(mime: &str) -> Vec<DesktopApp> {
    let db = db();
    // (somebody else can ask for it by another name)
    let mime = real_type(&db.aliases, mime);
    if let Some((known, _)) = lock(&db.for_mime).get(&mime) {
        return known.clone();
    }
    let (apps, answers) = compute_apps_for_mime(&db, &mime, &[]);
    let mut lists = lock(&db.for_mime);
    // (if that took too long, somebody else can have got better answers by now)
    if let Some((known, theirs)) = lists.get(&mime)
        && *theirs > answers
    {
        return known.clone();
    }
    lists.insert(mime, (apps.clone(), answers));
    apps
}

/// All visible applications (for "Other application…").
pub fn all_apps() -> Vec<DesktopApp> {
    db().all.clone()
}

/// Read the desktop entries and associations, unless they are known and haven't changed since, for
/// example because an application was installed. That takes a moment. If one of these files is on a
/// drive that is gone, the last list has to do.
pub fn refresh_apps() {
    let (done, is_done) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        read_apps();
        drop(done);
    });
    // (nothing is ever sent, it only ends)
    while is_done.recv_timeout(READING_TIME) == Err(mpsc::RecvTimeoutError::Timeout) {
        // (at the start there is none, but somebody else can have read one in the meantime)
        if lock(&DB).is_some() {
            return;
        }
    }
}

/// (A little longer than a program on a drive that is gone is waited for.)
const READING_TIME: Duration = Duration::from_millis(ANSWER_TIME.as_millis() as u64 * 3 / 2);

fn read_apps() {
    // (one after the other, or a list that was read earlier could replace a newer one)
    static READING: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    let _reading = loop {
        if let Some(reading) = READING.try_lock_for(READING_TIME) {
            break reading;
        }
        if lock(&DB).is_some() {
            return; // (nobody waits for this any more)
        }
    };
    let known = lock(&DB).clone();
    let current = |db: &Arc<AppDb>| {
        let programs: Vec<_> = db.programs.keys().cloned().collect();
        db.sources.iter().all(|was| source(&was.0) == *was)
            && look_for(&programs).is_none_or(|now| now == db.programs)
    };
    if !known.as_ref().is_some_and(current) {
        // (without the lock on the list: these files can be on a slow drive)
        let new = load_db(known.as_deref());
        *lock(&DB) = Some(Arc::new(new));
    }
}

/// Parse desktop entries on a background thread so the first "Open With" is instant.
#[allow(dead_code)] // public helper; not wired into the UI yet
pub fn warm_cache() {
    std::thread::spawn(|| {
        let _ = db();
    });
}

/// Launch a desktop app id with files (expands %f %F %u %U %i %c %k).
pub fn launch_app(desktop_id: &str, files: &[PathBuf]) -> Result<(), String> {
    let db = db();
    let entry = db
        .entries
        .iter()
        .find(|e| e.id == desktop_id)
        .ok_or_else(|| format!("Application {desktop_id} not found"))?;
    entry.launch(files, entry.folder())
}

/// Open a terminal in `dir`. `configured` is the user's command template ("" = auto-detect;
/// `{dir}` placeholder). Auto-detect order: $TERMINAL, then [`TERMINALS`].
pub fn open_terminal(dir: &Path, configured: &str) -> Result<(), String> {
    if !dir.is_dir() {
        return Err(format!("{} is not a folder", dir.display()));
    }
    let argv = if !configured.trim().is_empty() {
        terminal_template_argv(configured, dir)?
    } else {
        detect_terminal()
            .ok_or("No terminal emulator found (set one in Options)")?
            .open_argv(dir)
    };
    if argv.is_empty() {
        return Err("Empty terminal command".into());
    }
    spawn_detached(&argv, Some(dir))
}

/// Expand a user terminal template. `{dir}` is substituted only when it is an entire argument
/// (and not a shell script, i.e. not the argument of `-c`); a `{dir}` embedded in a larger
/// argument (`--working-directory={dir}`, `sh -c "cd {dir}; …"`) becomes `.`, which means the
/// same thing because the terminal is started with `dir` as its working directory. The folder
/// name is therefore never spliced into text that a shell could interpret.
fn terminal_template_argv(configured: &str, dir: &Path) -> Result<Vec<OsString>, String> {
    let toks = split_command(configured)?;
    let script = shell_context(&toks).and_then(|s| s.script);
    Ok(toks
        .iter()
        .enumerate()
        .map(|(k, t)| {
            let after_c = k > 0 && toks[k - 1] == "-c";
            if t == "{dir}" && Some(k) != script && !after_c {
                dir.into()
            } else {
                t.replace("{dir}", ".").into()
            }
        })
        .collect())
}

/// Start a new Filespace process showing `dir`.
pub fn new_window(dir: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(exe);
    cmd.arg(dir);
    spawn_command(cmd)
}

/// Is the file executable (and not a directory)?
pub fn is_executable(path: &Path) -> bool {
    #[cfg(test)]
    tests::ask_drive(path);
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

// ---------------------------------------------------------------------------------------------
// Process helpers

/// Spawn `argv` detached (own process group, null stdio) and reap it on a tiny thread.
pub fn spawn_detached(argv: &[OsString], cwd: Option<&Path>) -> Result<(), String> {
    let (prog, args) = argv.split_first().ok_or("Empty command")?;
    let mut cmd = Command::new(prog);
    cmd.args(args);
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }
    spawn_command(cmd).map_err(|e| format!("{}: {e}", prog.display()))
}

/// Spawn `cmd` detached (own process group, null stdio) and reap it on a tiny thread.
pub fn spawn_command(mut cmd: Command) -> Result<(), String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let _ = std::thread::Builder::new()
        .name("reaper".into())
        .stack_size(64 * 1024)
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

/// Find an executable by name in $PATH (or check an explicit path).
pub fn find_in_path(name: &str) -> Option<PathBuf> {
    find_from(Path::new(""), OsStr::new(name))
}

/// [`find_in_path`] for a program that is started in `folder`.
fn find_from(folder: &Path, name: &OsStr) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    if name.as_bytes().contains(&b'/') {
        let p = folder.join(name);
        return is_executable(&p).then_some(p);
    }
    // (without a `$PATH`, the system looks there)
    let path = std::env::var_os("PATH").unwrap_or_else(|| "/bin:/usr/bin".into());
    std::env::split_paths(&path)
        .map(|d| folder.join(d).join(name))
        .find(|p| is_executable(p))
}

/// How long another program can take for an answer. (Only what was asked for waits for it, never the
/// window. The first answer can take a while on a slow drive, and without it a file can open in the
/// wrong application. Tests start many programs at once.)
const ANSWER_TIME: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 2 });

/// What [`find_from`] finds. `Err` if that needs a drive that is gone, which must not hold up the
/// window.
fn find_at_once(folder: &Path, name: &OsStr) -> Result<Option<PathBuf>, String> {
    let (from, program) = (folder.to_owned(), name.to_owned());
    let find = move |_: &Path| find_from(&from, &program);
    let found = super::mounts::look(&[folder.join(name)], find)?;
    Ok(found.into_iter().next().flatten())
}

/// Run a command with a timeout, returning trimmed stdout on success. (That can have the name of a
/// file in it, which can be in any encoding.)
fn run_capture(
    program: &str,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    timeout: Duration,
) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;
    let (tx, rx) = crossbeam_channel::bounded(1);
    std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = out.read_to_end(&mut s);
        let _ = tx.send(s);
    });
    match rx.recv_timeout(timeout) {
        Ok(s) => {
            let ok = child.wait().ok()?.success();
            ok.then(|| String::from_utf8_lossy(&s).trim().to_string())
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Terminals

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TermKind {
    XdgTerminalExec,
    Kitty,
    Alacritty,
    Foot,
    WezTerm,
    Ghostty,
    GnomeTerminal,
    Ptyxis,
    Konsole,
    Xfce4,
    Generic,
}

#[derive(Clone, Debug)]
struct Terminal {
    /// Program (see [`from_anywhere`]) and its fixed leading arguments (e.g. from $TERMINAL="kitty -1").
    base: Vec<String>,
    kind: TermKind,
}

fn term_kind(prog: &str) -> TermKind {
    match Path::new(prog)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(prog)
    {
        "xdg-terminal-exec" => TermKind::XdgTerminalExec,
        "kitty" => TermKind::Kitty,
        "alacritty" => TermKind::Alacritty,
        "foot" | "footclient" => TermKind::Foot,
        "wezterm" => TermKind::WezTerm,
        "ghostty" => TermKind::Ghostty,
        "gnome-terminal" | "kgx" | "gnome-console" => TermKind::GnomeTerminal,
        "ptyxis" => TermKind::Ptyxis,
        "konsole" => TermKind::Konsole,
        "xfce4-terminal" => TermKind::Xfce4,
        _ => TermKind::Generic,
    }
}

/// The shell for Filespace's own scripts. Never looked for in $PATH, which can lead into the folder that a
/// command runs in.
const SH: &str = "/bin/sh";

/// Gets a file, its device, inode and time of change (the nanoseconds by themselves), a folder and a
/// command, which it runs in that folder if the file is still the same. (The window may take seconds
/// to open, and many are opened by another process, which can't be handed the open file.) If the
/// command is the file itself, the one that was compared runs, whatever has its name by then, as far
/// as the shell can start it under that name (`exec -a`). Then it keeps the window open to read what
/// the command printed, if that is not named [`STAYS`]. Ctrl+C ends the command, not this.
const IN_TERMINAL: &str = r#"trap : INT
cd / # (where "." in $PATH leads to no program of others)
{
    case $(stat -Lc '%d %i %Z %z' /proc/self/fd/9) in
    "$2 "*".$3 "*)
        file=$1
        cd -- "$4" && shift 4 && if [ "$1" = "$file" ] && (exec -a sh /bin/sh -c :) 2> /dev/null; then
            shift
            (exec -a "$file" /proc/self/fd/9 "$@")
        else
            "$@" 9<&-
        fi
        ;;
    *)
        echo 'The file has changed in the meantime. Open it again to confirm.'
        false
        ;;
    esac
} 9< "$1"
code=$?
trap - INT
case $code in 0) end=Finished ;; *) end="Ended with error code $code" ;; esac
printf '\n%s.' "$end"
[ "$0" = stays ] || { printf ' Press Enter to close this window. '; read -r _; }"#;
const STAYS: &str = "stays";

impl Terminal {
    /// Run `command` in a new window, in `folder`, if `file` is still the same by then.
    fn run(&self, command: &[OsString], folder: &Path, file: &ProgramStamp) -> Result<(), String> {
        // The GNOME Console keeps its window open in any case, even after Enter.
        let stays = ["kgx", "gnome-console"].contains(&base_name(&self.base[0]));
        let name = if stays { STAYS } else { "sh" };
        // (the `sh` of Debian and Ubuntu has no `exec -a`)
        let bash = "/bin/bash";
        let shell = if Path::new(bash).exists() { bash } else { SH };
        let argv = self.exec_argv(&[shell, "-c", IN_TERMINAL, name].map(OsString::from));
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..]).arg(&file.path);
        cmd.arg(format!("{} {} {}", file.dev, file.ino, file.ctime));
        cmd.arg(format!("{:09}", file.ctime_nsec));
        // (some terminals start the command elsewhere, so it goes to the folder by itself as well)
        cmd.arg(folder).args(command);
        cmd.current_dir(folder);
        spawn_command(cmd).map_err(|e| format!("{}: {e}", argv[0].display()))
    }

    fn argv(&self) -> Vec<OsString> {
        self.base.iter().map(OsString::from).collect()
    }

    fn open_argv(&self, dir: &Path) -> Vec<OsString> {
        let d = dir.as_os_str().to_owned();
        let option = || [OsStr::new("--working-directory"), &d].join(OsStr::new("="));
        let mut v = self.argv();
        match self.kind {
            TermKind::Kitty => v.extend(["--directory".into(), d]),
            TermKind::Alacritty => v.extend(["--working-directory".into(), d]),
            TermKind::WezTerm => v.extend(["start".into(), "--cwd".into(), d]),
            TermKind::Foot | TermKind::Ghostty | TermKind::GnomeTerminal | TermKind::Xfce4 => {
                v.push(option())
            }
            // (which ignores the folder without the first)
            TermKind::Ptyxis => v.extend(["--new-window".into(), option()]),
            TermKind::Konsole => v.extend(["--workdir".into(), d]),
            // inherit current_dir
            TermKind::XdgTerminalExec | TermKind::Generic => {}
        }
        v
    }

    fn exec_argv(&self, cmd: &[OsString]) -> Vec<OsString> {
        let mut v = self.argv();
        match self.kind {
            TermKind::XdgTerminalExec | TermKind::Foot => {}
            TermKind::Kitty | TermKind::GnomeTerminal | TermKind::Ptyxis => v.push("--".into()),
            TermKind::WezTerm => v.extend(["start".into(), "--".into()]),
            TermKind::Xfce4 => v.push("-x".into()),
            TermKind::Alacritty | TermKind::Ghostty | TermKind::Konsole | TermKind::Generic => {
                v.push("-e".into())
            }
        }
        v.extend(cmd.iter().cloned());
        v
    }
}

const TERMINALS: &[&str] = &[
    "xdg-terminal-exec",
    "kitty",
    "alacritty",
    "foot",
    "wezterm",
    "ghostty",
    "gnome-terminal",
    "ptyxis",
    "kgx",
    "konsole",
    "xfce4-terminal",
    "x-terminal-emulator",
    "xterm",
];

/// More that take a command after `-e`.
const LIKE_XTERM: &[&str] = &[
    "uxterm",
    "lxterm",
    "rxvt",
    "urxvt",
    "urxvtc",
    "st",
    "stterm",
    "rio",
    "cool-retro-term",
    "qterminal",
];

/// A program that was found, by a name that means the same in every folder.
fn from_anywhere(program: &Path) -> Option<String> {
    let program = std::path::absolute(program).ok()?;
    program.into_os_string().into_string().ok()
}

/// The first terminal there is. One on a drive that is gone counts as none.
fn detect_terminal() -> Option<Terminal> {
    let found = super::mounts::look(&[PathBuf::from("terminal")], |_| find_terminal());
    found.ok()?.pop()?
}

fn find_terminal() -> Option<Terminal> {
    if let Ok(t) = std::env::var("TERMINAL") {
        let mut base: Vec<String> = split_command(&t).unwrap_or_default();
        if let Some(prog) = base.first_mut()
            && let Some(found) = find_in_path(prog)
            && let Some(found) = from_anywhere(&found)
        {
            let kind = term_kind(prog);
            *prog = found;
            return Some(Terminal { base, kind });
        }
    }
    TERMINALS.iter().find_map(|t| {
        Some(Terminal {
            base: vec![from_anywhere(&find_in_path(t)?)?],
            kind: term_kind(t),
        })
    })
}

/// The terminal to run a command in: that of the user's template (see [`open_terminal`]) if it is one
/// Filespace knows to hand a command to, or else the one found.
fn command_terminal(own: &str) -> Option<Terminal> {
    let own = split_command(own).ok().and_then(|v| v.into_iter().next());
    let own = own.and_then(|own| {
        let (kind, name) = (term_kind(&own), base_name(&own));
        // (a template can also start a terminal through another program, such as `sh`)
        let known =
            kind != TermKind::Generic || TERMINALS.contains(&name) || LIKE_XTERM.contains(&name);
        let found = known.then(|| find_at_once(Path::new(""), OsStr::new(&own)));
        let base = vec![from_anywhere(&found?.ok()??)?];
        Some(Terminal { base, kind })
    });
    own.or_else(detect_terminal)
}

/// Whether there is a terminal to run something in (see [`run`]).
pub fn has_terminal(own: &str) -> bool {
    command_terminal(own).is_some()
}

// ---------------------------------------------------------------------------------------------
// Exec parsing (Desktop Entry Specification, "The Exec key")

/// Undo the general string escapes of desktop-entry values (`\s \n \t \r \\`).
pub fn unescape_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(o) => {
                out.push('\\');
                out.push(o);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Split an (already unescaped) Exec value into arguments. Double-quoted arguments may
/// contain whitespace; inside them `\"`, `` \` ``, `\$` and `\\` are escapes. Single quotes
/// are accepted as a common extension.
pub fn split_exec(s: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_arg = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' => {
                if in_arg {
                    args.push(std::mem::take(&mut cur));
                    in_arg = false;
                }
            }
            '"' => {
                in_arg = true;
                loop {
                    match chars.next() {
                        None => return Err("Unterminated quote in Exec".into()),
                        Some('"') => break,
                        Some('\\') => match chars.peek() {
                            Some(&n @ ('"' | '`' | '$' | '\\')) => {
                                cur.push(n);
                                chars.next();
                            }
                            _ => cur.push('\\'),
                        },
                        Some(o) => cur.push(o),
                    }
                }
            }
            '\'' => {
                in_arg = true;
                loop {
                    match chars.next() {
                        None => return Err("Unterminated quote in Exec".into()),
                        Some('\'') => break,
                        Some(o) => cur.push(o),
                    }
                }
            }
            '\\' => {
                in_arg = true;
                match chars.next() {
                    Some(n) => cur.push(n),
                    None => cur.push('\\'),
                }
            }
            o => {
                in_arg = true;
                cur.push(o);
            }
        }
    }
    if in_arg {
        args.push(cur);
    }
    Ok(args)
}

/// Shell-like splitting for user command templates (same rules as Exec).
pub fn split_command(s: &str) -> Result<Vec<String>, String> {
    split_exec(s)
}

/// Field codes present in an argument (`%%` excluded).
fn field_codes(tok: &str) -> Vec<char> {
    let mut v = Vec::new();
    let mut it = tok.chars();
    while let Some(c) = it.next() {
        if c == '%' {
            match it.next() {
                Some('%') | None => {}
                Some(code) => v.push(code),
            }
        }
    }
    v
}

/// Interpreter family of an Exec line whose arguments may be evaluated as code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShellKind {
    /// sh / bash / dash / zsh / ksh …: a `-c` script can take files as positional parameters.
    Posix,
    /// fish, csh, `python -c`, `env -S` …: embedded field codes cannot be made safe.
    Other,
}

/// An Exec line that runs a shell / interpreter. Embedded file codes are only ever rewritten
/// for the `-c` script of a POSIX shell; for [`ShellKind::Other`] `script` is `None`, so they
/// are refused.
struct ShellCtx {
    /// `$0` for the script (the shell's base name).
    prog: String,
    /// Token index of the `-c` script (POSIX shells only).
    script: Option<usize>,
}

const POSIX_SHELLS: &[&str] = &[
    "sh", "bash", "rbash", "dash", "zsh", "ksh", "mksh", "lksh", "oksh", "pdksh", "ash", "yash",
    "posh",
];
const OTHER_SHELLS: &[&str] = &[
    "fish", "csh", "tcsh", "nu", "elvish", "xonsh", "rc", "es", "ion", "pwsh", "osh", "ysh",
];

fn base_name(s: &str) -> &str {
    s.rsplit('/').next().unwrap_or(s)
}

/// `-c`, `-lc`, `-ec` …: a short-option cluster that includes `c`.
fn is_c_flag(t: &str) -> bool {
    t.len() >= 2
        && t.starts_with('-')
        && !t.starts_with("--")
        && t[1..].chars().all(|c| c.is_ascii_alphabetic())
        && t[1..].contains('c')
}

/// Does this argv run a shell (directly, via `env`/`busybox`), or pass `-c` to anything?
fn shell_context(tokens: &[String]) -> Option<ShellCtx> {
    let mut i = 0;
    let mut split_string = false;
    while let Some(t) = tokens.get(i) {
        match base_name(t) {
            "env" => {
                i += 1;
                while let Some(a) = tokens.get(i) {
                    if a.starts_with("-S")
                        || a.starts_with("--split-string")
                        || (a.starts_with('-') && !a.starts_with("--") && a.contains('S'))
                    {
                        split_string = true;
                    }
                    if a.starts_with('-') || a.contains('=') {
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
            "busybox" | "toybox" => i += 1,
            _ => break,
        }
    }
    let prog = tokens
        .get(i)
        .map(|t| base_name(t).to_string())
        .unwrap_or_default();
    let kind = if split_string {
        ShellKind::Other
    } else if POSIX_SHELLS.contains(&prog.as_str()) {
        ShellKind::Posix
    } else if OTHER_SHELLS.contains(&prog.as_str()) || tokens.iter().skip(i + 1).any(|t| t == "-c")
    {
        ShellKind::Other
    } else {
        return None;
    };
    let mut script = None;
    if kind == ShellKind::Posix {
        // options come before the script; the first operand ends option parsing
        let mut k = i + 1;
        while let Some(t) = tokens.get(k) {
            if is_c_flag(t) {
                script = Some(k + 1).filter(|&s| s < tokens.len());
                break;
            }
            if t == "-o" || t == "+o" {
                k += 2;
            } else if t.starts_with('-') || t.starts_with('+') {
                k += 1;
            } else {
                break;
            }
        }
    }
    Some(ShellCtx { prog, script })
}

fn unsafe_exec() -> String {
    "unsafe Exec line: a file field code is embedded in shell code".into()
}

/// Values spliced into shell code (`%c`, `%k`, `%i`) must not contain shell syntax.
fn shell_safe(v: &str) -> bool {
    v.chars()
        .all(|c| c.is_alphanumeric() || " ._+,:@/=-".contains(c))
}

/// Rewrite the field codes of a POSIX `-c` script so that files are passed as positional
/// parameters (`%f`/`%u` → `"$1"`, `%F`/`%U` → `"$@"`; without the extra quotes inside a
/// double-quoted string). Returns the script and `Some(uri)` when file codes were present.
/// Refuses codes inside single quotes, scripts mixing path and URI codes, and `%c`/`%k`/`%i`
/// values with shell metacharacters.
fn rewrite_script(
    script: &str,
    name: &str,
    icon: Option<&str>,
    kpath: &str,
) -> Result<(String, Option<bool>), String> {
    #[derive(Clone, Copy, PartialEq)]
    enum Q {
        Normal,
        Single,
        Double,
    }
    let mut st = Q::Normal;
    let mut out = String::with_capacity(script.len() + 8);
    let mut uri: Option<bool> = None;
    let mut it = script.chars();
    while let Some(c) = it.next() {
        if c == '%' {
            match it.next() {
                None | Some('%') => out.push('%'),
                Some(code @ ('f' | 'F' | 'u' | 'U')) => {
                    let is_uri = matches!(code, 'u' | 'U');
                    if uri.is_some_and(|u| u != is_uri) || st == Q::Single {
                        return Err(unsafe_exec());
                    }
                    uri = Some(is_uri);
                    let var = if matches!(code, 'f' | 'u') {
                        "$1"
                    } else {
                        "$@"
                    };
                    if st == Q::Double {
                        out.push_str(var);
                    } else {
                        out.push('"');
                        out.push_str(var);
                        out.push('"');
                    }
                }
                Some(code @ ('c' | 'k' | 'i')) => {
                    let v = match code {
                        'c' => name,
                        'k' => kpath,
                        _ => icon.unwrap_or(""),
                    };
                    if !shell_safe(v) {
                        return Err(unsafe_exec());
                    }
                    out.push_str(v);
                }
                Some(_) => {} // deprecated codes are dropped
            }
            continue;
        }
        out.push(c);
        match (st, c) {
            (Q::Single, '\'') | (Q::Double, '"') => st = Q::Normal,
            (Q::Normal, '\'') => st = Q::Single,
            (Q::Normal, '"') => st = Q::Double,
            (Q::Normal | Q::Double, '\\') => {
                if let Some(n) = it.next() {
                    out.push(n);
                }
            }
            _ => {}
        }
    }
    Ok((out, uri))
}

/// Expand an Exec value into one argv per process to start.
/// `%f`/`%u` → one process per file; `%F`/`%U` → one process with all files;
/// `%i` → `--icon <icon>`; `%c` → name; `%k` → desktop file path; `%%` → `%`.
/// Deprecated codes are dropped. With no file field code, files are appended (one process per file).
///
/// Shell safety: file names are only ever passed as whole arguments. When the program is a
/// shell (or any argument is `-c`) and a file code is embedded in a larger argument, the
/// file names are never spliced into it: a POSIX `sh -c 'script'` gets the files as positional
/// parameters (`sh -c '… "$1" …' sh FILE`); anything else is refused ("unsafe Exec line").
pub fn expand_exec(
    exec: &str,
    files: &[PathBuf],
    name: &str,
    icon: Option<&str>,
    desktop_file: Option<&Path>,
) -> Result<Vec<Vec<OsString>>, String> {
    let mut tokens = split_exec(exec)?;
    if tokens.is_empty() {
        return Err("Empty Exec line".into());
    }
    let codes: Vec<char> = tokens.iter().flat_map(|t| field_codes(t)).collect();
    let has_list = codes.iter().any(|c| matches!(c, 'F' | 'U'));
    let has_single = codes.iter().any(|c| matches!(c, 'f' | 'u'));
    if !has_list && !has_single && !files.is_empty() {
        tokens.push("%f".into());
    }
    let groups: Vec<&[PathBuf]> = if has_list || files.is_empty() {
        vec![files]
    } else {
        files.chunks(1).collect()
    };
    let as_path = |p: &PathBuf| p.clone().into_os_string();
    let as_uri = |p: &PathBuf| OsString::from(crate::fs::clipboard::path_to_uri(p));
    let kpath = desktop_file
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    // Shell context: validate up front and pre-rewrite the `-c` script.
    let shell = shell_context(&tokens);
    let mut script: Option<(usize, String, Option<bool>)> = None;
    if let Some(sh) = &shell {
        let is_file_code = |c: &char| matches!(c, 'f' | 'F' | 'u' | 'U');
        for (k, t) in tokens.iter().enumerate() {
            let tcodes = field_codes(t);
            let whole = matches!(t.as_str(), "%f" | "%F" | "%u" | "%U" | "%i");
            if Some(k) == sh.script {
                if whole {
                    return Err(unsafe_exec()); // `sh -c %f`: the value itself would be the script
                }
                if tcodes.is_empty() {
                    continue;
                }
                let (s, uri) = rewrite_script(t, name, icon, &kpath)?;
                if uri.is_some() && k + 1 != tokens.len() {
                    return Err(unsafe_exec()); // later arguments already occupy $0, $1 …
                }
                script = Some((k, s, uri));
            } else if whole {
                if k > 0 && tokens[k - 1] == "-c" {
                    return Err(unsafe_exec()); // `python -c %f`
                }
            } else if tcodes.iter().any(is_file_code) {
                return Err(unsafe_exec());
            } else {
                // `%c` / `%k` / `%i` embedded in an argument of a shell-like program
                let unsafe_value = tcodes.iter().any(|c| match c {
                    'c' => !shell_safe(name),
                    'k' => !shell_safe(&kpath),
                    'i' => !shell_safe(icon.unwrap_or("")),
                    _ => false,
                });
                if unsafe_value {
                    return Err(unsafe_exec());
                }
            }
        }
    }

    let mut out = Vec::new();
    for group in groups {
        let mut argv: Vec<OsString> = Vec::new();
        for (k, tok) in tokens.iter().enumerate() {
            if let Some((sk, s, _)) = &script
                && *sk == k
            {
                argv.push(s.into());
                continue;
            }
            match tok.as_str() {
                "%F" => argv.extend(group.iter().map(as_path)),
                "%U" => argv.extend(group.iter().map(as_uri)),
                "%f" => argv.extend(group.first().map(as_path)),
                "%u" => argv.extend(group.first().map(as_uri)),
                "%i" => {
                    if let Some(i) = icon.filter(|i| !i.is_empty()) {
                        argv.push("--icon".into());
                        argv.push(i.into());
                    }
                }
                _ => {
                    let mut s = OsString::new();
                    let mut had_code = false;
                    let mut it = tok.chars();
                    let space = OsStr::new(" ");
                    while let Some(c) = it.next() {
                        if c != '%' {
                            s.push(c.to_string());
                            continue;
                        }
                        match it.next() {
                            Some('%') | None => s.push("%"),
                            Some(code) => {
                                had_code = true;
                                match code {
                                    'f' | 'F' => s.push(
                                        group.iter().map(as_path).collect::<Vec<_>>().join(space),
                                    ),
                                    'u' | 'U' => s.push(
                                        group.iter().map(as_uri).collect::<Vec<_>>().join(space),
                                    ),
                                    'c' => s.push(name),
                                    'k' => s.push(&kpath),
                                    'i' => s.push(icon.unwrap_or("")),
                                    _ => {}
                                }
                            }
                        }
                    }
                    if !(had_code && s.is_empty()) {
                        argv.push(s);
                    }
                }
            }
        }
        // `sh -c 'script' sh FILE…`: the script reads the files from "$1" / "$@"
        if let (Some((_, _, Some(uri))), Some(sh)) = (&script, &shell) {
            argv.push((&sh.prog).into());
            argv.extend(
                group
                    .iter()
                    .map(|p| if *uri { as_uri(p) } else { as_path(p) }),
            );
        }
        if argv.is_empty() {
            return Err("Exec line expands to nothing".into());
        }
        out.push(argv);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Desktop entry database

#[derive(Clone, Debug)]
struct AppEntry {
    id: String,
    name: String,
    exec: String,
    icon: Option<String>,
    terminal: bool,
    no_display: bool,
    mime_types: Vec<String>,
    /// The .desktop file.
    file: PathBuf,
    /// Working directory (Path key).
    path: Option<PathBuf>,
    /// The program that it says to look for (TryExec key).
    wanted: Option<String>,
}

/// A program that an entry needs: the folder that it wants to run in, and the name.
type Program = (PathBuf, OsString);

impl AppEntry {
    /// The programs that it needs. An application that was removed can leave its entry behind.
    fn programs(&self) -> impl Iterator<Item = Program> {
        let words = split_exec(&self.exec).unwrap_or_default();
        let start = words.first().map(|word| word.replace("%%", "%"));
        // (one like `./start` is in that folder, and so are those in a part of `$PATH` like `bin`)
        let folder = self.path.clone().unwrap_or_default();
        let start = (folder, start.unwrap_or_default().into());
        let wanted = self.wanted.iter().map(|name| (PathBuf::new(), name.into()));
        wanted.chain([start])
    }

    /// Its commands to open `files`.
    fn commands(&self, files: &[PathBuf]) -> Result<Vec<Vec<OsString>>, String> {
        let icon = self.icon.as_deref();
        expand_exec(&self.exec, files, &self.name, icon, Some(&self.file))
    }

    /// The folder it wants to run in.
    fn folder(&self) -> Option<&Path> {
        #[cfg(test)]
        self.path.iter().for_each(|p| tests::ask_drive(p));
        self.path.as_deref().filter(|p| p.is_dir())
    }

    fn launch(&self, files: &[PathBuf], cwd: Option<&Path>) -> Result<(), String> {
        let commands = self.commands(files)?;
        let term = if self.terminal {
            Some(detect_terminal().ok_or("No terminal emulator found")?)
        } else {
            None
        };
        for mut argv in commands {
            if let Some(t) = &term {
                // (some terminals start the command elsewhere)
                if let Some(folder) = cwd.and_then(from_anywhere) {
                    const IN_FOLDER: &str = r#"cd -- "$0" && exec "$@""#;
                    let start = [SH, "-c", IN_FOLDER, &folder].map(OsString::from);
                    argv.splice(0..0, start);
                }
                argv = t.exec_argv(&argv);
            }
            spawn_detached(&argv, cwd)?;
        }
        Ok(())
    }

    fn to_app(&self, is_default: bool) -> DesktopApp {
        DesktopApp {
            id: self.id.clone(),
            name: self.name.clone(),
            exec: self.exec.clone(),
            icon: self.icon.clone(),
            terminal: self.terminal,
            is_default,
        }
    }
}

#[derive(Default)]
struct MimeApps {
    /// mime → ordered default candidates (highest precedence first).
    defaults: HashMap<String, Vec<String>>,
    added: HashMap<String, Vec<String>>,
    removed: HashMap<String, HashSet<String>>,
}

#[derive(Default)]
struct AppDb {
    /// Installed, non-hidden entries (including NoDisplay ones).
    entries: Vec<AppEntry>,
    by_id: HashMap<String, usize>,
    mimeapps: MimeApps,
    subclasses: HashMap<String, Vec<String>>,
    aliases: HashMap<String, String>,
    /// What the applications call each type, its real name first.
    names: HashMap<String, Vec<String>>,
    /// Visible apps sorted by name.
    all: Vec<DesktopApp>,
    sources: Vec<Source>,
    /// The programs that the entries need, and whether each was there.
    programs: HashMap<Program, bool>,
    /// The applications for the types that were asked for so far.
    for_mime: Mutex<HashMap<String, (Vec<DesktopApp>, Answers)>>,
    /// Its answers. One that says that there is no default is empty.
    xdg_defaults: Mutex<HashMap<String, Option<String>>>,
}

/// How far `xdg-mime` had answers in time when the applications for a type were put together.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Answers {
    /// Not all, and the default is only the first one.
    Missing,
    /// Not all, but the default comes from one.
    Enough,
    All,
}

/// A folder or file that an [`AppDb`] comes from, when it was last changed before that, and its
/// size. (Two changes right after each other can have the same time.)
type Source = (PathBuf, Option<(SystemTime, u64)>);

fn source(path: &Path) -> Source {
    let state = |m: std::fs::Metadata| Ok((m.modified()?, m.len()));
    (path.to_owned(), path.metadata().and_then(state).ok())
}

fn read_source(file: &Path, sources: &mut Vec<Source>) -> std::io::Result<String> {
    sources.push(source(file));
    std::fs::read_to_string(file)
}

static DB: Mutex<Option<Arc<AppDb>>> = Mutex::new(None);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn db() -> Arc<AppDb> {
    if lock(&DB).is_none() {
        refresh_apps();
    }
    lock(&DB).clone().unwrap_or_default()
}

fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

fn env_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

fn env_paths(var: &str, default: &str) -> Vec<PathBuf> {
    let v = std::env::var(var)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.to_string());
    v.split(':')
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .collect()
}

/// XDG data dirs in precedence order: data home, XDG_DATA_DIRS, flatpak exports.
fn data_dirs() -> Vec<PathBuf> {
    let mut v = vec![env_path("XDG_DATA_HOME").unwrap_or_else(|| home().join(".local/share"))];
    v.extend(env_paths("XDG_DATA_DIRS", "/usr/local/share:/usr/share"));
    v.push(home().join(".local/share/flatpak/exports/share"));
    v.push(PathBuf::from("/var/lib/flatpak/exports/share"));
    let mut seen = HashSet::new();
    v.retain(|p| seen.insert(p.clone()));
    v
}

fn current_desktops() -> Vec<String> {
    std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

fn locale_keys() -> Vec<String> {
    let raw = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|v| std::env::var(v).ok().filter(|s| !s.is_empty()))
        .unwrap_or_default();
    if raw.is_empty() || raw == "C" || raw == "POSIX" {
        return Vec::new();
    }
    let (rest, modifier) = match raw.split_once('@') {
        Some((a, m)) => (a.to_string(), Some(m.to_string())),
        None => (raw.clone(), None),
    };
    let rest = rest.split('.').next().unwrap_or("").to_string();
    let (lang, country) = match rest.split_once('_') {
        Some((l, c)) => (l.to_string(), Some(c.to_string())),
        None => (rest, None),
    };
    let mut keys = Vec::new();
    if let (Some(c), Some(m)) = (&country, &modifier) {
        keys.push(format!("{lang}_{c}@{m}"));
    }
    if let Some(c) = &country {
        keys.push(format!("{lang}_{c}"));
    }
    if let Some(m) = &modifier {
        keys.push(format!("{lang}@{m}"));
    }
    keys.push(lang);
    keys
}

/// Keys of the `[Desktop Entry]` group (raw values, localized keys kept as `Key[xx]`).
fn parse_group(text: &str, group: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut in_group = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            in_group = line == format!("[{group}]");
            continue;
        }
        if !in_group {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            map.entry(k.trim().to_string())
                .or_insert_with(|| v.trim().to_string());
        }
    }
    map
}

fn parse_list(v: &str) -> Vec<String> {
    v.split(';')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

/// Parse a desktop file into an entry. `None` when not a launchable application;
/// `Some(Err(()))` when it exists but must hide entries of the same id (Hidden).
fn parse_entry(
    id: &str,
    file: &Path,
    text: &str,
    locales: &[String],
    desktops: &[String],
) -> Option<Result<AppEntry, ()>> {
    let g = parse_group(text, "Desktop Entry");
    if g.is_empty() {
        return None;
    }
    let is_true = |k: &str| g.get(k).is_some_and(|v| v == "true" || v == "1");
    if is_true("Hidden") {
        return Some(Err(()));
    }
    if g.get("Type").map(|s| s.as_str()) != Some("Application") {
        return Some(Err(()));
    }
    let exec = g.get("Exec").map(|s| unescape_value(s)).unwrap_or_default();
    if exec.trim().is_empty() {
        return Some(Err(()));
    }
    let name = locales
        .iter()
        .find_map(|l| g.get(&format!("Name[{l}]")))
        .or_else(|| g.get("Name"))
        .map(|s| unescape_value(s))
        .unwrap_or_else(|| id.trim_end_matches(".desktop").to_string());
    let mut no_display = is_true("NoDisplay");
    if let Some(only) = g.get("OnlyShowIn") {
        let only = parse_list(only);
        if !only
            .iter()
            .any(|d| desktops.iter().any(|c| c.eq_ignore_ascii_case(d)))
        {
            no_display = true;
        }
    }
    if let Some(not) = g.get("NotShowIn")
        && parse_list(not)
            .iter()
            .any(|d| desktops.iter().any(|c| c.eq_ignore_ascii_case(d)))
    {
        no_display = true;
    }
    Some(Ok(AppEntry {
        id: id.to_string(),
        name,
        exec,
        icon: g
            .get("Icon")
            .map(|s| unescape_value(s))
            .filter(|s| !s.is_empty()),
        terminal: is_true("Terminal"),
        no_display,
        mime_types: g.get("MimeType").map(|s| parse_list(s)).unwrap_or_default(),
        file: file.to_path_buf(),
        path: g
            .get("Path")
            .map(|s| unescape_value(s))
            .filter(|s| !s.is_empty())
            .map(PathBuf::from),
        wanted: g
            .get("TryExec")
            .map(|s| unescape_value(s))
            .filter(|s| !s.is_empty()),
    }))
}

/// Whether each of these programs is there. No answer if one is on a network drive that is gone: a
/// look at it never ends.
fn look_for(programs: &[Program]) -> Option<HashMap<Program, bool>> {
    let paths: Vec<_> = programs
        .iter()
        .map(|(folder, name)| folder.join(name))
        .collect();
    // (they are asked for in this order)
    let asked = programs.to_vec();
    let asked = Mutex::new(asked.into_iter());
    let there = move |_: &Path| {
        let (folder, name) = lock(&asked).next()?;
        // (it starts in Filespace's own if that one isn't there)
        let folder = Some(folder).filter(|folder| folder.is_dir());
        find_from(&folder.unwrap_or_default(), &name)
    };
    let found = super::mounts::look_within(ANSWER_TIME, &paths, there).ok()?;
    let found = found.iter().map(Option::is_some);
    Some(programs.iter().cloned().zip(found).collect())
}

fn collect_desktop_files(
    base: &Path,
    dir: &Path,
    depth: usize,
    out: &mut Vec<(String, PathBuf)>,
    sources: &mut Vec<Source>,
) {
    if depth > 6 {
        return;
    }
    sources.push(source(dir));
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    items.sort();
    for p in items {
        if p.is_dir() {
            collect_desktop_files(base, &p, depth + 1, out, sources);
        } else if p.extension().is_some_and(|e| e == "desktop")
            && let Ok(rel) = p.strip_prefix(base)
        {
            let id = rel.to_string_lossy().replace('/', "-");
            out.push((id, p));
        }
    }
}

/// Read all entries. `before` is the last list, if there is one.
fn load_db(before: Option<&AppDb>) -> AppDb {
    let locales = locale_keys();
    let desktops = current_desktops();
    let mut db = AppDb::default();
    let dirs = data_dirs();
    let lists = mimeapps_lists(&dirs, &desktops);
    db.sources = lists.iter().map(|list| source(list)).collect();
    let mut found = Vec::new();
    for d in &dirs {
        let apps = d.join("applications");
        let mut files = Vec::new();
        collect_desktop_files(&apps, &apps, 0, &mut files, &mut db.sources);
        for (id, file) in files {
            if let Ok(text) = read_source(&file, &mut db.sources)
                && let Some(entry) = parse_entry(&id, &file, &text, &locales, &desktops)
            {
                found.push((id, entry.ok()));
            }
        }
    }
    let entries = found.iter().filter_map(|(_, entry)| entry.as_ref());
    let programs: HashSet<_> = entries.flat_map(AppEntry::programs).collect();
    let programs: Vec<_> = programs.into_iter().collect();
    // (without an answer, it stays as it was, and new ones count as there)
    let was_there = |program: &Program| before.and_then(|db| db.programs.get(program).copied());
    let known = |program: &Program| (program.clone(), was_there(program).unwrap_or(true));
    let known = || programs.iter().map(known).collect();
    db.programs = look_for(&programs).unwrap_or_else(known);
    let mut seen: HashSet<String> = HashSet::new();
    for (id, entry) in found {
        // One hides those with its name in later folders, unless its program is gone.
        let there = |program| db.programs[&program];
        let there = entry.iter().flat_map(AppEntry::programs).all(there);
        if there
            && seen.insert(id.clone())
            && let Some(entry) = entry
        {
            db.by_id.insert(id, db.entries.len());
            db.entries.push(entry);
        }
    }
    // shared-mime-info: subclasses and aliases (higher precedence dirs first)
    for d in &dirs {
        if let Ok(t) = read_source(&d.join("mime/subclasses"), &mut db.sources) {
            for line in t.lines() {
                if let Some((c, p)) = line.split_once(' ') {
                    let v = db.subclasses.entry(c.to_string()).or_default();
                    if !v.iter().any(|x| x == p) {
                        v.push(p.to_string());
                    }
                }
            }
        }
        if let Ok(t) = read_source(&d.join("mime/aliases"), &mut db.sources) {
            for line in t.lines() {
                let Some((name, real)) = line.split_once(' ') else {
                    continue;
                };
                // (the real one can have another name itself, or be another name of this one)
                let real = real_type(&db.aliases, real);
                if real == name || db.aliases.contains_key(name) {
                    continue;
                }
                for known in db.aliases.values_mut().filter(|known| *known == name) {
                    known.clone_from(&real);
                }
                db.aliases.insert(name.to_owned(), real);
            }
        }
    }
    for mime in db.entries.iter_mut().flat_map(|e| &mut e.mime_types) {
        let real = real_type(&db.aliases, mime);
        let name = std::mem::replace(mime, real.clone());
        let names = db.names.entry(real).or_default();
        if !names.contains(&name) {
            names.push(name);
        }
    }
    for (real, names) in &mut db.names {
        names.sort_by_key(|name| name != real);
    }
    db.mimeapps = load_mimeapps(&lists, &db.aliases);
    let mut all: Vec<DesktopApp> = db
        .entries
        .iter()
        .filter(|e| !e.no_display)
        .map(|e| e.to_app(false))
        .collect();
    all.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    db.all = all;
    db
}

/// Where defaults and associations can be, highest precedence first.
fn mimeapps_lists(data_dirs: &[PathBuf], desktops: &[String]) -> Vec<PathBuf> {
    let config_home = env_path("XDG_CONFIG_HOME").unwrap_or_else(|| home().join(".config"));
    let mut cfg_dirs = vec![config_home];
    cfg_dirs.extend(env_paths("XDG_CONFIG_DIRS", "/etc/xdg"));
    let mut files: Vec<PathBuf> = Vec::new();
    let push_dir = |files: &mut Vec<PathBuf>, d: &Path| {
        for de in desktops {
            files.push(d.join(format!("{}-mimeapps.list", de.to_lowercase())));
        }
        files.push(d.join("mimeapps.list"));
    };
    for d in &cfg_dirs {
        push_dir(&mut files, d);
    }
    for d in data_dirs {
        push_dir(&mut files, &d.join("applications"));
    }
    for d in data_dirs {
        files.push(d.join("applications/defaults.list"));
    }
    files
}

fn load_mimeapps(files: &[PathBuf], aliases: &HashMap<String, String>) -> MimeApps {
    let mut ma = MimeApps::default();
    for f in files {
        let Ok(text) = std::fs::read_to_string(f) else {
            continue;
        };
        let group = |title| {
            let mut found: Vec<_> = parse_group(&text, title).into_iter().collect();
            // (a type can be there by several names: its real one goes first)
            found.sort_by_key(|(name, _)| (real_type(aliases, name) != *name, name.clone()));
            let found = found.into_iter();
            found.map(|(name, ids)| (real_type(aliases, &name), parse_list(&ids)))
        };
        for (mime, ids) in group("Default Applications") {
            let list = ma.defaults.entry(mime).or_default();
            for id in ids {
                if !list.contains(&id) {
                    list.push(id);
                }
            }
        }
        for (mime, ids) in group("Removed Associations") {
            ma.removed.entry(mime).or_default().extend(ids);
        }
        for (mime, ids) in group("Added Associations") {
            let removed = ma.removed.get(&mime).cloned().unwrap_or_default();
            let list = ma.added.entry(mime).or_default();
            for id in ids {
                if !removed.contains(&id) && !list.contains(&id) {
                    list.push(id);
                }
            }
        }
    }
    ma
}

/// Many types have several names. Like the desktops, Filespace takes them all for the same.
fn real_type(aliases: &HashMap<String, String>, mime: &str) -> String {
    // (desktops know the type that [`mime_of`] gives shell scripts only by its other names)
    let known = match mime {
        "application/x-sh" => "text/x-sh",
        _ => mime,
    };
    let real = aliases.get(known).map_or(known, |name| name);
    real.to_owned()
}

/// MIME type plus its ancestors, by their real names (text/* → text/plain).
fn mime_chain(db: &AppDb, mime: &str) -> Vec<String> {
    let canon = real_type(&db.aliases, mime);
    let mut out = vec![canon.clone()];
    let mut i = 0;
    while i < out.len() && out.len() < 32 {
        let m = out[i].clone();
        if let Some(ps) = db.subclasses.get(&m) {
            for p in ps {
                let p = real_type(&db.aliases, p);
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
        i += 1;
    }
    // (an empty file can become anything, most likely a text)
    let text = canon.starts_with("text/") || canon == "application/x-zerosize";
    if text && !out.iter().any(|m| m == "text/plain") {
        out.push("text/plain".into());
    }
    out
}

/// What `xdg-mime` says about a type. `None` if it had no answer in time.
fn xdg_mime_default(db: &AppDb, mime: &str) -> Option<String> {
    if let Some(known) = lock(&db.xdg_defaults).get(mime) {
        return known.clone();
    }
    let answer = run_capture("xdg-mime", ["query", "default", mime], ANSWER_TIME);
    let mut answers = lock(&db.xdg_defaults);
    let known = answers.entry(mime.to_string()).or_default();
    // (somebody else can have got one in the meantime)
    if answer.is_some() {
        *known = answer;
    }
    known.clone()
}

/// The applications for a type, the default one first. What the user has removed for one of the
/// types `before` isn't among them, unless the user has chosen it for this one.
fn compute_apps_for_mime(db: &AppDb, mime: &str, before: &[String]) -> (Vec<DesktopApp>, Answers) {
    let all_answered = std::cell::Cell::new(true);
    let mut is_known = false;
    let ask = |name: &String| {
        let answer = xdg_mime_default(db, name);
        all_answered.set(all_answered.get() && answer.is_some());
        answer.filter(|id| id.ends_with(".desktop"))
    };
    let installed = |id: &String| db.by_id.get(id).map(|&i| &db.entries[i]);
    let listed = |lists: &HashMap<String, Vec<String>>, m: &String| -> Vec<&AppEntry> {
        let ids = lists.get(m).into_iter().flatten();
        ids.filter_map(installed).collect()
    };
    let removed_for = |m: &String| db.mimeapps.removed.get(m).into_iter().flatten();
    let before = before.iter().flat_map(|mime| mime_chain(db, mime));
    let mut removed: HashSet<&String> = before.flat_map(|m| removed_for(&m)).collect();

    let mut default: Option<&AppEntry> = None;
    let mut all: Vec<&AppEntry> = Vec::new();
    let types = mime_chain(db, mime);
    for m in &types {
        let chosen = listed(&db.mimeapps.defaults, m);
        // (Like the desktops: what was removed for a type doesn't come back for a more general one.)
        let mut added = listed(&db.mimeapps.added, m);
        added.retain(|e| !removed.contains(&e.id));
        removed.extend(removed_for(m));
        let declared = |e: &&AppEntry| e.mime_types.contains(m) && !removed.contains(&e.id);
        let mut declared: Vec<_> = db.entries.iter().filter(declared).collect();
        declared.sort_by_key(|e| (e.no_display, e.name.to_lowercase()));
        // Like the desktops: an application for the very type goes before the user's choice for a
        // more general one. Except for those in a terminal, which claim nearly every kind of text.
        if default.is_none() {
            // (Some have an entry for each type, which is in no menu.)
            let windows = added.iter().chain(&declared).filter(|e| !e.terminal);
            let windows: Vec<_> = windows.copied().collect();
            default = chosen.first().copied().or_else(|| match windows[..] {
                [] | [_] => windows.first().copied(),
                // the one that other programs take
                [first, ..] => {
                    // (`xdg-mime` knows a type only by the names that they use. If it has no
                    // answer in time for one, it isn't asked for the others.)
                    let start = Instant::now();
                    let names = db.names.get(m).into_iter().flatten();
                    let mut names = names.take_while(|_| {
                        let in_time = start.elapsed() < ANSWER_TIME;
                        all_answered.set(all_answered.get() && in_time);
                        in_time
                    });
                    let usual = names.find_map(ask);
                    let usual = windows.into_iter().find(|e| usual.as_ref() == Some(&e.id));
                    is_known = usual.is_some();
                    usual.or(Some(first))
                }
            });
        }
        all.extend(chosen);
        all.extend(added);
        all.extend(declared.into_iter().filter(|e| !e.no_display));
    }
    // (`xdg-mime` doesn't know what the user has removed)
    let usual = || ask(&types[0]).filter(|id| !removed.contains(id));
    let default = default.or_else(|| installed(&usual()?));

    let mut seen: HashSet<&str> = HashSet::new();
    let default = default.into_iter().map(|e| (e, true));
    let apps = default
        .chain(all.into_iter().map(|e| (e, false)))
        .filter(|(e, _)| seen.insert(&e.id))
        .map(|(e, is_default)| e.to_app(is_default))
        .collect();
    let answers = match all_answered.get() {
        true => Answers::All,
        false if is_known => Answers::Enough,
        false => Answers::Missing,
    };
    (apps, answers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn os(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    #[test]
    fn split_exec_quoting() {
        assert_eq!(split_exec("gedit %U").unwrap(), s(&["gedit", "%U"]));
        assert_eq!(
            split_exec(r#""/opt/My App/bin" --flag  %f"#).unwrap(),
            s(&["/opt/My App/bin", "--flag", "%f"])
        );
        assert_eq!(
            split_exec(r#"sh -c "echo \"hi\" \$HOME \\ \`x\`""#).unwrap(),
            s(&["sh", "-c", r#"echo "hi" $HOME \ `x`"#])
        );
        assert_eq!(split_exec(r#"a "" b"#).unwrap(), s(&["a", "", "b"]));
        assert_eq!(split_exec("a 'b c'").unwrap(), s(&["a", "b c"]));
        assert!(split_exec(r#"a "unterminated"#).is_err());
    }

    #[test]
    fn unescape_general() {
        assert_eq!(unescape_value(r"a\sb\\c\td"), "a b\\c\td");
        // general unescape happens before exec quoting: `\\"` in the file becomes `\"`
        let raw = r#"sh -c "echo \\"x\\"""#;
        assert_eq!(
            split_exec(&unescape_value(raw)).unwrap(),
            s(&["sh", "-c", r#"echo "x""#])
        );
    }

    #[test]
    fn expand_field_codes() {
        let files = vec![PathBuf::from("/tmp/a b.txt"), PathBuf::from("/tmp/c.txt")];
        let df = PathBuf::from("/usr/share/applications/x.desktop");
        // %F: one process with all files
        let r = expand_exec("app --new %F", &files, "App", None, None).unwrap();
        assert_eq!(r, vec![os(&["app", "--new", "/tmp/a b.txt", "/tmp/c.txt"])]);
        // %f: one process per file
        let r = expand_exec("app %f", &files, "App", None, None).unwrap();
        assert_eq!(
            r,
            vec![os(&["app", "/tmp/a b.txt"]), os(&["app", "/tmp/c.txt"])]
        );
        // %U: URIs
        let r = expand_exec("app %U", &files, "App", None, None).unwrap();
        assert_eq!(
            r,
            vec![os(&["app", "file:///tmp/a%20b.txt", "file:///tmp/c.txt"])]
        );
        // %u with no files: code removed
        let r = expand_exec("app %u", &[], "App", None, None).unwrap();
        assert_eq!(r, vec![os(&["app"])]);
        // %i, %c, %k, %%, deprecated codes
        let r = expand_exec(
            "app %i --name=%c --k %k 100%% %d %F",
            &files[..1],
            "My App",
            Some("app-icon"),
            Some(&df),
        )
        .unwrap();
        assert_eq!(
            r,
            vec![os(&[
                "app",
                "--icon",
                "app-icon",
                "--name=My App",
                "--k",
                "/usr/share/applications/x.desktop",
                "100%",
                "/tmp/a b.txt"
            ])]
        );
        // %i without icon is dropped
        let r = expand_exec("app %i", &[], "App", None, None).unwrap();
        assert_eq!(r, vec![os(&["app"])]);
        // embedded %f
        let r = expand_exec("app --file=%f", &files[1..], "App", None, None).unwrap();
        assert_eq!(r, vec![os(&["app", "--file=/tmp/c.txt"])]);
        // no field codes: files appended, one per process
        let r = expand_exec("app", &files, "App", None, None).unwrap();
        assert_eq!(
            r,
            vec![os(&["app", "/tmp/a b.txt"]), os(&["app", "/tmp/c.txt"])]
        );
        assert!(expand_exec("", &files, "App", None, None).is_err());
        // names can be in any encoding
        let old = [PathBuf::from(OsStr::from_bytes(b"/tmp/M\xe4rz"))];
        for (exec, last) in [
            ("app %f", &b"/tmp/M\xe4rz"[..]),
            ("app %F", b"/tmp/M\xe4rz"),
            ("app --file=%f", b"--file=/tmp/M\xe4rz"),
            ("app %U", b"file:///tmp/M%E4rz"),
            (r#"sh -c "app %f""#, b"/tmp/M\xe4rz"),
        ] {
            let r = expand_exec(exec, &old, "App", None, None).unwrap();
            assert_eq!(r[0].last().unwrap().as_bytes(), last, "{exec}");
        }
    }

    /// File names that would break out of naive shell splicing.
    fn nasty_files() -> Vec<PathBuf> {
        [
            "/tmp/it's here.txt",
            "/tmp/say \"hi\".txt",
            "/tmp/a; touch /tmp/filespace-pwned; .txt",
            "/tmp/$(touch /tmp/filespace-pwned).txt",
            "/tmp/`touch /tmp/filespace-pwned`.txt",
            "/tmp/line\nbreak.txt",
            "/tmp/$HOME & | > < * ? \\ ~.txt",
        ]
        .iter()
        .map(PathBuf::from)
        .collect()
    }

    #[test]
    fn shell_exec_passes_files_as_positional_args() {
        for f in nasty_files() {
            let fs = std::slice::from_ref(&f);
            let p = f.to_string_lossy().into_owned();
            // embedded %f in a sh -c script: the script gets "$1", the file is a separate argument
            let r = expand_exec(r#"sh -c "printf '<%%s>' %f""#, fs, "App", None, None).unwrap();
            assert_eq!(
                r,
                vec![os(&["sh", "-c", r#"printf '<%s>' "$1""#, "sh", &p])]
            );
            // ... and really runs without interpreting the name
            let out = Command::new(&r[0][0]).args(&r[0][1..]).output().unwrap();
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                format!("<{p}>"),
                "{p:?}"
            );
            // inside a double-quoted string the quotes are not doubled
            let r = expand_exec(r#"bash -lc 'echo "file: %f"'"#, fs, "App", None, None).unwrap();
            assert_eq!(r[0], os(&["bash", "-lc", r#"echo "file: $1""#, "bash", &p]));
            // env wrapper + %F → "$@"
            let r = expand_exec(
                r#"/usr/bin/env FOO=1 dash -c "cat -- %F""#,
                &[f.clone(), f.clone()],
                "App",
                None,
                None,
            )
            .unwrap();
            assert_eq!(
                r,
                vec![os(&[
                    "/usr/bin/env",
                    "FOO=1",
                    "dash",
                    "-c",
                    r#"cat -- "$@""#,
                    "dash",
                    &p,
                    &p
                ])]
            );
            // whole-argument codes stay plain argv entries (no shell involved in the name)
            let r = expand_exec("sh /opt/run.sh %f", fs, "App", None, None).unwrap();
            assert_eq!(r[0], os(&["sh", "/opt/run.sh", &p]));
            for argv in expand_exec(r#"sh -c "printf '<%%s>' %f""#, fs, "App", None, None).unwrap()
            {
                assert!(
                    argv.iter()
                        .map(|a| a.to_str().unwrap())
                        .filter(|a| a.contains(&p))
                        .all(|a| a == p),
                    "name spliced: {argv:?}"
                );
            }
        }
        assert!(!Path::new("/tmp/filespace-pwned").exists());
    }

    #[test]
    fn unsafe_exec_lines_are_refused() {
        let f = vec![PathBuf::from("/tmp/x';rm -rf ~;'.txt")];
        let bad = [
            r#"sh -c "foo '%f'""#,                        // inside single quotes
            r#"fish -c "open %f""#,                       // not a POSIX shell
            r#"python3 -c "import os; os.system('%f')""#, // any -c interpreter
            r#"sh -c "foo %f" extra"#,                    // positional parameters already taken
            "sh -c %f",                                   // the file name would be the script
            r#"bash --rcfile=%f"#,                        // embedded in another shell argument
            r#"env -S "sh -c 'cat %f'""#,                 // env split-string
            r#"sh -c "x %f %u""#,                         // mixed path / URI
        ];
        for exec in &bad {
            let r = expand_exec(exec, &f, "App", None, None);
            assert!(
                r.as_ref().is_err_and(|e| e.contains("unsafe Exec line")),
                "{exec}: {r:?}"
            );
        }
        // busybox sh is a POSIX shell: rewritten, not refused
        let r = expand_exec(r#"busybox sh -c "cat %f""#, &f, "App", None, None).unwrap();
        assert_eq!(
            r[0],
            os(&[
                "busybox",
                "sh",
                "-c",
                r#"cat "$1""#,
                "sh",
                "/tmp/x';rm -rf ~;'.txt"
            ])
        );
        // %c with metacharacters inside a script is refused; a plain name is fine
        assert!(expand_exec(r#"sh -c "echo %c""#, &[], "$(id)", None, None).is_err());
        assert_eq!(
            expand_exec(r#"sh -c "echo %c""#, &[], "My App", None, None).unwrap()[0],
            os(&["sh", "-c", "echo My App"])
        );
        // non-shell programs keep embedded codes (nothing interprets them)
        let r = expand_exec("app --file=%f", &f, "App", None, None).unwrap();
        assert_eq!(r[0], os(&["app", "--file=/tmp/x';rm -rf ~;'.txt"]));
    }

    #[test]
    fn terminal_template_dir() {
        let dir = Path::new("/tmp/we'ird $(dir); `x`");
        let d = dir.to_string_lossy().into_owned();
        assert_eq!(
            terminal_template_argv("kitty --directory {dir}", dir).unwrap(),
            os(&["kitty", "--directory", &d])
        );
        // embedded: replaced by "." (the terminal starts in `dir`)
        assert_eq!(
            terminal_template_argv("foot --working-directory={dir}", dir).unwrap(),
            os(&["foot", "--working-directory=."])
        );
        assert_eq!(
            terminal_template_argv(r#"sh -c "cd {dir} && exec xterm""#, dir).unwrap(),
            os(&["sh", "-c", "cd . && exec xterm"])
        );
        // a whole-argument {dir} as a shell script is not substituted either
        assert_eq!(
            terminal_template_argv("sh -c {dir}", dir).unwrap(),
            os(&["sh", "-c", "."])
        );
        assert_eq!(
            terminal_template_argv("xterm", dir).unwrap(),
            os(&["xterm"])
        );
        // names can be in any encoding
        let old = OsStr::from_bytes(b"/tmp/M\xe4rz");
        let argv = terminal_template_argv("kitty --directory {dir}", old.as_ref()).unwrap();
        assert_eq!(argv[2], old);
    }

    #[test]
    fn special_files_are_not_opened() {
        let d = std::env::temp_dir().join(format!("filespace-fifo-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let fifo = d.join("pipe");
        let c = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let t = std::time::Instant::now();
        assert_eq!(mime_of(&fifo), "inode/fifo");
        assert!(open_regular_file(&fifo).is_err());
        // an extension does not make it sniffable / openable either
        let fifo_txt = d.join("pipe.txt");
        let c = std::ffi::CString::new(fifo_txt.to_string_lossy().as_bytes()).unwrap();
        // SAFETY: as above.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert_eq!(mime_of(&fifo_txt), "inode/fifo");
        assert!(
            t.elapsed() < Duration::from_secs(1),
            "opening a FIFO must not block"
        );
        assert_eq!(mime_of(Path::new("/dev/null")), "inode/chardevice");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn parse_desktop_entry() {
        let text = "[Desktop Entry]\nType=Application\nName=Editor\nName[de]=Bearbeiter\nExec=editor %F\nIcon=ed\nMimeType=text/plain;text/x-c;\nTerminal=false\n\n[Desktop Action new]\nName=Other\nExec=other\n";
        let e = parse_entry(
            "ed.desktop",
            Path::new("/x/ed.desktop"),
            text,
            &s(&["de_DE", "de"]),
            &[],
        )
        .unwrap()
        .unwrap();
        assert_eq!(e.name, "Bearbeiter");
        assert_eq!(e.exec, "editor %F");
        assert_eq!(e.mime_types, s(&["text/plain", "text/x-c"]));
        assert!(!e.terminal && !e.no_display);
        let hidden = "[Desktop Entry]\nType=Application\nName=H\nExec=h\nHidden=true\n";
        assert!(matches!(
            parse_entry("h.desktop", Path::new("/h"), hidden, &[], &[]),
            Some(Err(()))
        ));
        let only = "[Desktop Entry]\nType=Application\nName=K\nExec=k\nOnlyShowIn=KDE;\n";
        let e = parse_entry("k.desktop", Path::new("/k"), only, &[], &s(&["GNOME"]))
            .unwrap()
            .unwrap();
        assert!(e.no_display);
    }

    #[test]
    fn mime_parents() {
        let mut db = AppDb::default();
        db.subclasses.insert(
            "application/x-shellscript".into(),
            vec!["application/x-executable".into(), "text/plain".into()],
        );
        db.aliases
            .insert("text/x-markdown".into(), "text/markdown".into());
        let c = mime_chain(&db, "application/x-shellscript");
        assert_eq!(
            c,
            s(&[
                "application/x-shellscript",
                "application/x-executable",
                "text/plain"
            ])
        );
        let c = mime_chain(&db, "text/x-markdown");
        assert_eq!(c, s(&["text/markdown", "text/plain"]));
        // shell scripts, with older and newer type tables
        let types = ["application/x-executable", "text/plain"];
        for known in ["application/x-shellscript", "text/x-shellscript"] {
            db.aliases.insert("text/x-sh".into(), known.into());
            db.subclasses.insert(known.into(), s(&types));
            let all = [known, types[0], types[1]];
            assert_eq!(mime_chain(&db, &mime_of(Path::new("a.sh"))), s(&all));
        }
    }

    #[test]
    fn choices_hold_for_all_names_of_a_type() {
        let tmp = tempfile::tempdir().unwrap();
        let aliases = HashMap::from([("x/old", "x/real"), ("x/older", "x/real")]);
        let aliases = aliases.iter().map(|(a, b)| (a.to_string(), b.to_string()));
        let lists = [
            "[Default Applications]\nx/older=c;\nx/old=b;a\nx/real=a\n\
             [Removed Associations]\nx/old=r;\n",
            "[Default Applications]\nx/real=d;b\n[Added Associations]\nx/old=r;e;\nx/real=f;\n",
        ];
        let files = [tmp.path().join("own"), tmp.path().join("system")];
        for (file, list) in files.iter().zip(lists) {
            std::fs::write(file, list).unwrap();
        }
        let found = load_mimeapps(&files, &aliases.collect());
        // its real name goes first, but the user's list before others
        assert_eq!(found.defaults["x/real"], s(&["a", "b", "c", "d"]));
        assert_eq!(found.added["x/real"], s(&["f", "e"]));
        assert_eq!(found.removed["x/real"].len(), 1);
        assert_eq!((found.defaults.len(), found.added.len()), (1, 1));
    }

    #[test]
    fn apps_order_default_first() {
        let mk = |id: &str, name: &str, terminal, mimes: &[&str]| AppEntry {
            id: id.into(),
            name: name.into(),
            exec: "x %f".into(),
            icon: None,
            terminal,
            no_display: name.starts_with('.'),
            mime_types: s(mimes),
            file: PathBuf::new(),
            path: None,
            wanted: None,
        };
        let mut db = AppDb {
            entries: vec![
                mk("b.desktop", "Bravo", false, &["text/plain"]),
                mk("a.desktop", "Alpha", false, &["text/plain"]),
                mk("r.desktop", "Rusty", false, &["text/x-rust"]),
                mk(
                    "t.desktop",
                    "Terminal",
                    true,
                    &["text/x-rust", "text/x-c", "a/b"],
                ),
                mk("u.desktop", "Under", true, &["a/b"]),
                mk("z.desktop", "Zip", false, &["x/zip"]),
                mk("h.desktop", ".Hidden", false, &["x/book", "x/zip"]),
            ],
            ..Default::default()
        };
        db.subclasses.insert("x/book".into(), s(&["x/zip"]));
        for (i, e) in db.entries.iter().enumerate() {
            db.by_id.insert(e.id.clone(), i);
        }
        db.mimeapps
            .defaults
            .insert("text/plain".into(), s(&["missing.desktop", "b.desktop"]));
        // each application once, and the default is marked
        let ids = |db: &AppDb, mime| -> String {
            let (apps, _) = compute_apps_for_mime(db, mime, &[]);
            let one = |a: &DesktopApp| match a.is_default {
                true => format!("[{}]", &a.id[..1]),
                false => a.id[..1].to_owned(),
            };
            apps.iter().map(one).collect::<Vec<_>>().join(" ")
        };
        // the one for the very type, then the user's choice for any text, if no window has it
        assert_eq!(ids(&db, "text/x-rust"), "[r] t b a");
        assert_eq!(ids(&db, "text/x-c"), "[b] t a");
        // in a terminal only if there is nothing else, or by choice
        assert_eq!(ids(&db, "a/b"), "t u");
        let mut choose = |mime: &str, id| db.mimeapps.defaults.insert(mime.into(), s(&[id]));
        choose("text/x-c", "t.desktop");
        choose("a/b", "u.desktop");
        assert_eq!(ids(&db, "text/x-c"), "[t] b a");
        assert_eq!(ids(&db, "a/b"), "[u] t");
        // the first one, if the user has made no choice
        db.mimeapps.defaults.clear();
        assert_eq!(ids(&db, "text/plain"), "[a] b");
        // which can take an application from the list, or add one
        let removed = HashSet::from(["a.desktop".to_owned()]);
        db.mimeapps.removed.insert("text/plain".into(), removed);
        db.mimeapps
            .added
            .insert("text/plain".into(), s(&["u.desktop"]));
        assert_eq!(ids(&db, "text/plain"), "[b] u");
        assert_eq!(ids(&db, "application/x-zerosize"), "[b] u");
        assert_eq!(ids(&db, "c/d"), "");
        // one that is in no menu, but for this very type
        assert_eq!(ids(&db, "x/book"), "[h] z");
        assert_eq!(ids(&db, "x/zip"), "[z]");
        // one that other programs take, unless the user has removed it, which they don't know
        for (removed, listed) in [("u.desktop", "[t]"), ("t.desktop", "u")] {
            let removed = HashSet::from([removed.to_owned()]);
            db.mimeapps.removed.insert("a/b".into(), removed);
            lock(&db.xdg_defaults).insert("a/b".into(), Some("t.desktop".into()));
            assert_eq!(ids(&db, "a/b"), listed);
        }
        db.mimeapps.removed.remove("a/b");
        // one that was removed for a type doesn't come back for a more general one, or a later look
        let removed = ["h.desktop", "z.desktop"].map(str::to_owned).into();
        db.mimeapps.removed.insert("x/book".into(), removed);
        let later = |db: &AppDb| compute_apps_for_mime(db, "x/zip", &["x/book".into()]).0;
        for added in ["z.desktop", "u.desktop"] {
            db.mimeapps.added.insert("x/zip".into(), s(&[added]));
            let listed = if added == "z.desktop" { "" } else { "u" };
            assert_eq!(ids(&db, "x/book"), listed);
            assert_eq!(later(&db).len(), listed.len());
        }
        db.mimeapps.added.remove("x/zip");
        // unless the user has chosen it for that one
        db.mimeapps
            .defaults
            .insert("x/zip".into(), s(&["z.desktop"]));
        assert_eq!(ids(&db, "x/book"), "[z]");
        assert_eq!(later(&db)[0].id, "z.desktop");
        db.mimeapps.defaults.remove("x/zip");
        // nor what was removed for the more general one
        let of_parent = db.mimeapps.removed.remove("x/book").unwrap();
        db.mimeapps.removed.insert("x/zip".into(), of_parent);
        db.mimeapps
            .removed
            .insert("x/book".into(), ["h.desktop".to_owned()].into());
        lock(&db.xdg_defaults).insert("x/book".into(), Some("z.desktop".into()));
        assert_eq!(ids(&db, "x/book"), "");
        db.mimeapps.removed.clear();
        // (which also counts for a later look)
        db.mimeapps
            .removed
            .insert("x/zip".into(), ["u.desktop".to_owned()].into());
        let later = compute_apps_for_mime(&db, "a/b", &["x/book".into()]).0;
        assert_eq!(later.len(), 1);
        assert_eq!(later[0].id, "t.desktop");
        db.mimeapps.removed.clear();
        // or that other programs take, if it is one of these
        db.names.insert("x/zip".into(), s(&["x/zip"]));
        for (program, listed) in [("h.desktop", "[h] z"), ("a.desktop", "[z]")] {
            lock(&db.xdg_defaults).insert("x/zip".into(), Some(program.into()));
            assert_eq!(ids(&db, "x/zip"), listed);
        }
        // which can know the type only by one of its other names
        let names = ["x/zip", "x/pack", "x/zipped"];
        db.names.insert("x/zip".into(), s(&names));
        for (known, listed) in [
            ([None, None, Some("h.desktop")], "[h] z"),
            ([None, Some("z.desktop"), Some("h.desktop")], "[z]"),
            ([Some("z.desktop"), Some("h.desktop"), None], "[z]"),
            ([None, None, None], "[z]"),
        ] {
            for (name, program) in names.into_iter().zip(known) {
                let program = program.map(str::to_owned);
                lock(&db.xdg_defaults).insert(name.into(), program);
            }
            assert_eq!(ids(&db, "x/zip"), listed);
        }
        // one that the user added goes before those that name the type themselves
        db.mimeapps.added.insert("x/zip".into(), s(&["r.desktop"]));
        assert_eq!(ids(&db, "x/zip"), "[r] z");
        // and if there is none with a window, the one that other programs take
        lock(&db.xdg_defaults).insert("a/b".into(), Some("u.desktop".into()));
        assert_eq!(ids(&db, "a/b"), "[u] t");
    }

    #[test]
    fn texts_are_told_from_other_files_with_their_names() {
        let tmp = tempfile::tempdir().unwrap();
        for (name, content, text) in [
            ("app.ts", &b"import { a } from \"b\";"[..], true),
            ("APP.TS", b"const x = 1;", true),
            ("new.ts", b"", true),
            ("de.ts", b"<?xml version=\"1.0\"?>\n<!DOCTYPE TS>", false),
            ("old.ts", b"<!DOCTYPE TS><TS>", false),
            ("short.ts", b"\n<TS version=\"2.1\">", false),
            ("film.ts", b"G@\0\x10\0\0\xb0\r", false),
            ("app.mts", b"export {}", true),
            ("film.mts", b"\0\0\0\0G@", false),
            ("app.tsx", b"import", true),
            ("box.tsx", b"<T,>(x: T) => x", true),
            ("tiles.tsx", b"\n<tileset", false),
            ("more.tsx", b"\xef\xbb\xbf<?xml", false),
            ("go.mod", b"module example.org/a", true),
            ("song.mod", b"title\0", false),
            ("page.mdx", b"# Title", true),
            ("game.mdx", b"\0", false),
            ("id_ed25519.pub", b"ssh-ed25519 AAAA", true),
            ("paper.pub", b"\xd0\xcf\x11\xe0", false),
            ("server.key", b"-----BEGIN PRIVATE KEY-----", true),
            ("talk.key", b"PK\x03\x04\0", false),
            ("setup.ks", b"lang en_US", true),
            ("store.ks", b"\xfe\xed\xfe\xed", false),
            ("COPYING.LIB", b"GNU LIBRARY", true),
            ("math.lib", b"!<arch>\n/ 0 `\n\0", false),
            ("app.snap", b"// Jest Snapshot v1", true),
            ("game.snap", b"hsqs\x07\0", false),
            ("app.rc", b"#include <windows.h>", true),
            ("menu.rc", b"<!DOCTYPE gui>", false),
            ("list.sml", b"fun f x = x", true),
            ("show.sml", b"<smil>", false),
            // the desktops know what these are
            ("table.csv", b"a,b", false),
            ("ts", b"text", false),
        ] {
            let path = tmp.path().join(name);
            std::fs::write(&path, content).unwrap();
            assert_eq!(is_other_text(&path), text, "{name}");
        }
        assert!(!is_other_text(&tmp.path().join("gone.ts")));
    }

    #[test]
    fn a_text_can_be_in_any_encoding() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("file");
        let header = [b' '; 2880]; // (which `.fits` pictures start with)
        // (a sign can be cut off where the look ends)
        let long = ["\x07", &"a".repeat((1 << 16) - 2), "\u{e4}"].concat();
        for (content, text) in [
            (&b""[..], true),
            (b"M\xe4rz\r\n\t\x0c", true),
            ("M\u{e4}rz".as_bytes(), true),
            (b"b\x08b \x1b[1mM\xe4rz\x1b[0m\n\x1a", true),
            // (with others only in UTF-8: these are the bold letters of chats, and a bell)
            ("\x02M\u{e4}rz\x02\x07".as_bytes(), true),
            (b"\x02M\xe4rz\x02\x07", false),
            (&header, true),
            (&[&header, &b"\0\0"[..]].concat(), false),
            (b"d6:pieces20:\x07\xe4a", false),
            (b"\x7fELF\x02\x01\x01\0", false),
            (long.as_bytes(), true),
        ] {
            std::fs::write(&file, content).unwrap();
            let start = &content[..content.len().min(40)];
            assert_eq!(looks_like_text(&file), text, "{start:?}");
        }
        assert!(!looks_like_text(tmp.path()));
        assert!(!looks_like_text(&tmp.path().join("gone")));
    }

    #[test]
    fn executable_appimage_runs_directly_with_literal_path_and_parent_cwd() {
        let dir = std::env::temp_dir().join(format!("filespace-appimage-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = dir.join(OsStr::from_bytes(
            b"My app $(not-a-command); 'caf\xe9'.aPpImAgE",
        ));
        std::fs::write(
            &app,
            "#!/bin/sh\nprintf '%s\\n' \"$PWD\" \"$#\" \"${0%/*}\" > launched.tmp && mv launched.tmp launched\n",
        )
        .unwrap();
        std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o6644)).unwrap();
        let mut approved = ApprovedPrograms::default();
        // the confirmed file runs through its descriptor, with its own path and folder
        let ask =
            |approved: &ApprovedPrograms| open_default(&app, approved, false, "", drop).unwrap();
        let asked = ask(&approved).expect("not asked");
        assert_eq!((&asked.kind, asked.enable), (&Kind::Program, true));
        run(&asked, None).unwrap();
        assert_eq!(
            std::fs::metadata(&app).unwrap().permissions().mode() & 0o7777,
            0o755
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !dir.join("launched").exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            std::fs::read_to_string(dir.join("launched")).unwrap(),
            format!("{}\n0\n/proc/self/fd\n", dir.display())
        );
        std::fs::remove_file(dir.join("launched")).unwrap();
        // a file rewritten in place after the prompt is not run
        let asked = ask(&approved).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&app, "#!/bin/sh\ntouch rewritten\n").unwrap();
        assert!(run(&asked, None).unwrap_err().contains("changed"));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!dir.join("rewritten").exists());
        // a file swapped in after the prompt is not run
        let other = dir.join("other");
        std::fs::write(&other, "#!/bin/sh\ntouch swapped\n").unwrap();
        std::fs::rename(&other, &app).unwrap();
        assert!(run(&asked, None).unwrap_err().contains("changed"));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!dir.join("swapped").exists());
        std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(
            &app,
            "#!/bin/sh\nprintf '%s\\n' \"$PWD\" \"$#\" \"${0%/*}\" > launched.tmp && mv launched.tmp launched\n",
        )
        .unwrap();
        assert!(!dir.join("launched").exists());
        std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Not approved yet: nothing runs, the caller gets the file to ask about.
        let asked = ask(&approved).expect("not asked");
        assert!(!asked.enable);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!dir.join("launched").exists());
        approved.approve(&asked, false);
        assert_eq!(ask(&approved), None);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !dir.join("launched").exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            std::fs::read_to_string(dir.join("launched")).unwrap(),
            format!("{}\n0\n/proc/self/fd\n", dir.display())
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An ELF file of the given type and machine that names a loader, or has a dynamic section
    /// with these flags.
    fn elf(wide: bool, machine: u64, kind: u64, loader: bool, flags: Option<u64>) -> Vec<u8> {
        let (word, head, entry) = if wide { (8, 64, 56) } else { (4, 52, 32) };
        let number = |v: &mut Vec<u8>, at: usize, len: usize, n: u64| {
            v[at..at + len].copy_from_slice(&n.to_le_bytes()[..len]);
        };
        let mut v = vec![0; head + 3 * entry];
        v[..6].copy_from_slice(&[0x7f, b'E', b'L', b'F', if wide { 2 } else { 1 }, 1]);
        number(&mut v, 16, 2, kind);
        number(&mut v, 18, 2, machine);
        number(&mut v, if wide { 32 } else { 28 }, word, head as u64);
        number(&mut v, if wide { 54 } else { 42 }, 2, entry as u64);
        number(&mut v, if wide { 56 } else { 44 }, 2, 3);
        // first a segment to load, which says nothing
        number(&mut v, head, 4, 1);
        number(&mut v, head + entry, 4, if loader { 3 } else { 1 });
        let dynamic = head + 2 * entry;
        number(&mut v, dynamic, 4, 2);
        let at = v.len() as u64;
        number(&mut v, dynamic + word, word, at);
        number(&mut v, dynamic + word * 4, word, 3 * 2 * word as u64);
        for (tag, value) in [(1, 7), (0x6fff_fffb, flags.unwrap_or(0)), (0, 0)] {
            let at = v.len();
            v.resize(at + 2 * word, 0);
            number(&mut v, at, word, if flags.is_none() { 1 } else { tag });
            number(&mut v, at + word, word, value);
        }
        v
    }

    #[test]
    fn programs_are_told_by_name_and_contents() {
        const NOW: Option<u64> = Some(1);
        const NOW_PIE: Option<u64> = Some(0x0800_0001);
        let dir = std::env::temp_dir().join(format!("filespace-programs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let program = |name: &str, bytes: &[u8]| {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            is_program(&path)
        };
        let ours = |wide: bool| match (MACHINES, wide) {
            ([wide, _], true) => *wide,
            ([_, narrow], false) => *narrow,
            _ => 62,
        };
        for wide in [true, false] {
            let elf = |kind, loader, flags| elf(wide, ours(wide), kind, loader, flags);
            assert!(program("fixed address", &elf(2, false, None)));
            assert!(program("any address", &elf(3, true, NOW)));
            // (the segments can have any order)
            let mut loader_last = elf(3, true, NOW);
            let (head, entry) = if wide { (64, 56) } else { (52, 32) };
            let (first, last) = loader_last[head + entry..].split_at_mut(entry);
            first.swap_with_slice(&mut last[..entry]);
            assert!(program("loader last", &loader_last));
            assert!(program("static, any address", &elf(3, false, NOW_PIE)));
            assert!(!program("library", &elf(3, false, NOW)));
            assert!(!program("library.so.6", &elf(3, false, None)));
            assert!(!program("module.ko", &elf(1, false, None)));
            assert!(!program("core", &elf(4, false, None)));
            // damaged ones are not programs, or are taken for one, but nothing worse
            let whole = elf(3, false, NOW_PIE);
            for i in 0..whole.len() {
                program("cut", &whole[..i]);
                let mut wrong = whole.clone();
                wrong[i] = 0xff;
                program("damaged", &wrong);
            }
            assert!(!program("cut", &whole[..whole.len() / 2]));
        }
        if !MACHINES.is_empty() {
            // a game for a console, which its emulator opens
            assert!(!program("game.elf", &elf(false, 8, 2, false, None)));
        }

        let tool = elf(true, ours(true), 2, false, None);
        for name in [
            "Tool",
            "tool-1.2.3",
            "game.x86_64",
            "setup.run",
            "setup.bin",
        ] {
            assert!(program(name, &tool), "{name}");
        }
        for name in ["photo.jpg", "invoice.pdf", "notes.txt", "page.html"] {
            assert!(!program(name, &tool), "{name}");
        }
        assert!(!program("script", b"#!/bin/sh\n"));
        assert!(!program("installer.run", b"#!/bin/sh\n"));
        assert!(!program("empty", b""));
        assert!(program("any.AppImage", b"#!/bin/sh\n"));
        std::os::unix::fs::symlink("Tool", dir.join("link")).unwrap();
        assert!(is_program(&dir.join("link")));
        assert!(is_program(&std::env::current_exe().unwrap()));
        let folder = dir.join("folder.AppImage");
        std::fs::create_dir(&folder).unwrap();
        assert!(!is_program(&folder) && !is_program(&dir) && !is_program(&dir.join("missing")));
        // nobody writes into this pipe: opening it would wait forever
        let pipe = std::ffi::CString::new(dir.join("pipe").as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid path
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o700) }, 0);
        assert!(!is_program(&dir.join("pipe")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn scripts_are_told_by_name_mark_and_first_line() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        const LINE: &str = "#!/usr/bin/env python3\n";
        let is = |name: &str, text: &str, mode: u32| {
            let path = dir.join(name);
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            is_script(&path)
        };
        // marked as executable: whatever the language
        for name in [
            "start",
            "configure",
            "tool-1.2",
            "a.sh",
            "a.SH",
            "a.bash",
            "a.zsh",
            "a.fish",
            "a.csh",
            "a.py",
            "a.pl",
            "a.rb",
            "a.lua",
            "a.js",
            "a.mjs",
            "a.ts",
            "a.php",
            "a.tcl",
            "a.awk",
            "a.R",
            "a.jl",
            "a.rs",
            "setup.run",
            "setup.bin",
            "Game.x86_64",
            ".hidden",
        ] {
            assert!(is(name, LINE, 0o755), "{name}");
        }
        // not marked: only what people download to run
        for (name, script) in [
            ("a.sh", true),
            ("a.bash", true),
            ("setup.run", true),
            ("setup.bin", true),
            ("start", false),
            ("a.py", false),
            ("a.js", false),
            ("a.zsh", false),
        ] {
            assert_eq!(is(name, LINE, 0o644), script, "{name}");
        }
        // without that line only a shell script marked as executable, not a part of one
        assert!(is("a.sh", "java -jar server.jar\n", 0o755));
        assert!(!is("a.sh", "java -jar server.jar\n", 0o644));
        for (name, text) in [
            ("a.py", "import os\n"),
            ("start", ""),
            ("a.bash", " #!/bin/sh\n"),
            // (this is no program's name, but Rust)
            ("a.rs", "#![allow(dead_code)]\n"),
        ] {
            assert!(!is(name, text, 0o755), "{name}");
        }
        // a name that says it is something else counts, on drives where every file is marked too
        for name in [
            "photo.jpg",
            "song.mp3",
            "notes.txt",
            "page.html",
            "readme.md",
            "a.json",
            "a.csv",
            "App.desktop",
        ] {
            assert!(!is(name, LINE, 0o755), "{name}");
        }
        assert!(!is_script(dir) && !is_script(&dir.join("missing")));
        let pipe = std::ffi::CString::new(dir.join("pipe").as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid path
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o755) }, 0);
        assert!(!is_script(&dir.join("pipe")));
    }

    #[test]
    fn a_script_gets_the_command_of_its_first_line() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a b");
        let of = |text: &[u8]| {
            std::fs::write(&path, text).unwrap();
            let mut command = script_command(&open_regular_file(&path).unwrap(), &path);
            assert_eq!(command.pop().unwrap(), path);
            let command = command.iter().map(|w| w.to_string_lossy().into_owned());
            command.collect::<Vec<_>>()
        };
        for (text, command) in [
            ("#!/bin/sh\necho", &["/bin/sh"][..]),
            ("#!/bin/sh", &["/bin/sh"]),
            ("#! /bin/bash -eu \n", &["/bin/bash", "-eu"]),
            // all the rest is one argument
            (
                "#!/usr/bin/env -S python3 -u\n",
                &["/usr/bin/env", "-S python3 -u"],
            ),
            ("#!\t/usr/bin/env\t python3\n", &["/usr/bin/env", "python3"]),
            // written on Windows
            (
                "#!/usr/bin/env python3\r\nimport os\r\n",
                &["/usr/bin/env", "python3"],
            ),
            ("#!\necho", &["/bin/sh"]),
            ("echo", &["/bin/sh"]),
            ("", &["/bin/sh"]),
        ] {
            assert_eq!(of(text.as_bytes()), command, "{text:?}");
        }
        of(&[b"#!/bin/sh ".as_slice(), &[b'x'; 5000]].concat());
        of(b"#!\xff\xfe\0\n");
    }

    #[test]
    fn an_entry_needs_its_program() {
        let tmp = tempfile::tempdir().unwrap();
        for (name, mode) in [("start", 0o755), ("100%", 0o755), ("notes", 0o644)] {
            std::fs::write(tmp.path().join(name), "").unwrap();
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(tmp.path().join(name), mode).unwrap();
        }
        let [start, percent] = ["start", "100%%"].map(|name| tmp.path().join(name));
        let [start, percent] = [start, percent].map(|path| path.display().to_string());
        let folder = format!("Path={}\n", tmp.path().display());
        // (that folder isn't there, so it starts in this one)
        let gone = "Path=/nowhere\n";
        for (exec, more, there) in [
            ("sh -c \"a %f\"", "", true),
            ("env A=b nowhere", "", true),
            (&start, "", true),
            (&percent, "", true),
            ("nowhere %f", "", false),
            ("/nowhere/app %f", "", false),
            ("\"/no where/app\" %f", "", false),
            ("a \"", "", false),
            // in the folder where it wants to run
            ("./start %f", &folder, true),
            ("./start %f", "", false),
            ("./notes %f", &folder, false),
            ("start %f", &folder, false),
            ("sh", gone, true),
            ("src/../src/start", gone, false),
            // it can say which one to look for
            ("sh", "TryExec=env\n", true),
            ("sh", "TryExec=\n", true),
            ("sh", "TryExec=nowhere\n", false),
        ] {
            let text = format!("[Desktop Entry]\nType=Application\nExec={exec}\n{more}");
            let entry = parse_entry("a.desktop", Path::new("/a"), &text, &[], &[]);
            let programs: Vec<_> = entry.unwrap().unwrap().programs().collect();
            let found = look_for(&programs).unwrap();
            assert_eq!(found.values().all(|found| *found), there, "{exec} {more}");
        }
    }

    /// The script for these tests: it notes where it runs, how it was started and its arguments.
    const NOTES: &str = "printf '%s\\n' \"$PWD\" \"$0\" \"$#\" > notes.tmp && mv notes.tmp notes\n";

    fn written(path: &Path) -> Option<String> {
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(30) {
            if let Ok(text) = std::fs::read_to_string(path) {
                std::fs::remove_file(path).unwrap();
                return Some(text);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }

    #[test]
    fn a_launcher_is_a_desktop_file_that_names_a_program() {
        let tmp = tempfile::tempdir().unwrap();
        let command = |name: &str, text: &str| {
            let path = tmp.path().join(name);
            std::fs::write(&path, text).unwrap();
            let f = open_regular_file(&path).unwrap();
            launcher(&f, &path).unwrap().map(|found| found.command)
        };
        const GAME: &str =
            "#!/usr/bin/env xdg-open\n[Desktop Entry]\nType=Application\nName=Game\n";
        for (name, rest, expected) in [
            // (without the place for files to open)
            (
                "Game.desktop",
                "Exec=\"/opt/My Game/run\" --at 50%% %U\n",
                Some("'/opt/My Game/run' --at '50%'"),
            ),
            (
                "command.desktop",
                "Exec=sh -c \"touch a; touch b\" \"\"\n",
                Some("sh -c 'touch a; touch b' ''"),
            ),
            (
                "folder.desktop",
                "Exec=./game\nPath=/usr/share\n",
                Some("cd /usr/share && ./game"),
            ),
            // (then it runs without one)
            (
                "moved.desktop",
                "Exec=./game\nPath=/nowhere\n",
                Some("./game"),
            ),
            // nothing to run
            ("none.desktop", "", None),
            ("damaged.desktop", "Exec=game \"\n", None),
            ("hidden.desktop", "Exec=game\nHidden=true\n", None),
            ("gone.desktop", "Exec=game\nTryExec=/nowhere/game\n", None),
        ] {
            let found = command(name, &format!("{GAME}{rest}"));
            assert_eq!(found.as_deref(), expected, "{name}");
        }
        // too much to show
        for (words, shown) in [(2450, true), (2550, false)] {
            let found = command(
                "long.desktop",
                &format!("{GAME}Exec=a{}\n", " b".repeat(words)),
            );
            assert_eq!(found.is_some(), shown, "{words}");
        }
        let link = "[Desktop Entry]\nType=Link\nName=Site\nURL=https://example.org\n";
        assert_eq!(command("link.desktop", link), None);
        assert_eq!(command("text.desktop", "just text\n"), None);
    }

    /// Stand in for a drive that is gone, which holds up whoever asks for something on it.
    pub(super) fn ask_drive(path: &Path) {
        if path.ends_with("changes-script") {
            let script = path.with_file_name("script.sh");
            std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let link = path.ends_with("Game/link/start");
        if link || path.components().any(|c| c.as_os_str() == "gone-drive") {
            std::thread::sleep(Duration::from_secs(8));
        }
    }

    #[test]
    fn a_launcher_never_waits_for_a_drive_that_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let start = std::time::Instant::now();
        let game = tmp.path().join("Game");
        std::fs::create_dir(&game).unwrap();
        // (a link to it, as the program finds it from its folder)
        let link = format!("Exec=./link/start\nPath={}\n", game.display());
        for (name, rest) in [
            ("folder", "Exec=game\nPath=/gone-drive\n"),
            ("try", "Exec=game\nTryExec=/gone-drive/game\n"),
            ("program", "Exec=/gone-drive/game\n"),
            ("link", &link),
        ] {
            let text = format!("[Desktop Entry]\nType=Application\nName=Game\n{rest}");
            let path = tmp.path().join(format!("{name}.desktop"));
            std::fs::write(&path, &text).unwrap();
            let error =
                open_default(&path, &ApprovedPrograms::default(), true, "", drop).unwrap_err();
            assert!(error.contains("not responding"), "{name}: {error}");
            // It has gone since the question. (A path that didn't answer isn't asked again.)
            let path = tmp.path().join(format!("{name}-later.desktop"));
            std::fs::write(&path, &text).unwrap();
            let asked = Runnable {
                file: ProgramStamp::new(&path, &path.metadata().unwrap()),
                kind: Kind::Launcher("game".into()),
                enable: false,
            };
            let error = run(&asked, None).unwrap_err();
            assert!(error.contains("not responding"), "{name}: {error}");
        }
        assert!(start.elapsed() < Duration::from_secs(8));
    }

    #[test]
    fn a_program_never_waits_for_a_drive_that_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let start = std::time::Instant::now();
        let path = tmp.path().join("script.sh");
        std::fs::write(&path, "#!/gone-drive/python -u\n").unwrap();
        let asked = Runnable {
            file: ProgramStamp::new(&path, &path.metadata().unwrap()),
            kind: Kind::Script,
            enable: false,
        };
        let error = run(&asked, None).unwrap_err();
        assert!(error.contains("not responding"), "{error}");
        has_terminal("/gone-drive/kitty --directory {dir}");
        assert!(start.elapsed() < Duration::from_secs(8));
    }

    #[test]
    fn a_terminal_never_waits_for_a_drive_that_is_gone() {
        const DIR: &str = "FILESPACE_TEST_TERMINAL";
        if let Some(dir) = std::env::var_os(DIR).map(PathBuf::from) {
            let start = std::time::Instant::now();
            let terminal = Terminal {
                base: vec!["kitty".into()],
                kind: TermKind::Kitty,
            };
            let file = dir.join("bin/kitty");
            let stamp = ProgramStamp::new(&file, &file.metadata().unwrap());
            terminal.run(&["true".into()], &dir, &stamp).unwrap();
            assert!(start.elapsed() < Duration::from_secs(8));
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::os::unix::fs::symlink("/bin/true", bin.join("kitty")).unwrap();
        let path = std::env::var_os("PATH").unwrap_or_default();
        let before = [bin, "/gone-drive".into()].into_iter();
        let path = std::env::join_paths(before.chain(std::env::split_paths(&path))).unwrap();
        let name = "fs::launch::tests::a_terminal_never_waits_for_a_drive_that_is_gone";
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(DIR, tmp.path())
            .env("PATH", path)
            .status();
        assert!(status.unwrap().success());
    }

    #[test]
    fn a_terminal_is_the_one_that_was_found_and_a_launcher_runs_in_the_folder_shown() {
        const DIR: &str = "FILESPACE_TEST_RELATIVE_TERMINAL";
        if let Some(dir) = std::env::var_os(DIR).map(PathBuf::from) {
            let kitty = dir.join("tools/kitty").to_str().unwrap().to_owned();
            for own in ["./tools/kitty", "kitty", "kitty {dir}"] {
                let found = command_terminal(own).unwrap();
                assert_eq!(
                    (found.kind, &found.base),
                    (TermKind::Kitty, &vec![kitty.clone()])
                );
            }
            let found = detect_terminal().unwrap();
            if std::env::var_os("TERMINAL").is_some_and(|own| own.is_empty()) {
                let first = dir.join("tools").join(TERMINALS[0]);
                assert_eq!(found.base, [first.to_str().unwrap()]);
                return;
            }
            assert_eq!(found.base[0], kitty);
            let folder = dir.join("game");
            let ran = || written(&folder.join("ran"));
            let expected = format!("{}\n", folder.display());
            for (name, terminal) in [
                ("script.sh", Some("./tools/kitty")),
                ("plain.sh", Some("./tools/kitty")),
                ("plain.sh", None),
                ("Game.desktop", None),
                ("program", Some("./tools/kitty")),
            ] {
                let asked = open_default(
                    &folder.join(name),
                    &ApprovedPrograms::default(),
                    true,
                    "",
                    drop,
                );
                run(&asked.unwrap().expect("not asked"), terminal).unwrap();
                if name != "program" {
                    assert_eq!(ran().as_ref(), Some(&expected), "{name}");
                }
                if (name, terminal) != ("plain.sh", None) {
                    assert!(written(&dir.join("tools/closed")).is_some(), "{name}");
                }
            }
            // $PATH leads into that folder too, but no program there has taken the place of the shell
            assert!(!dir.join("bad").exists());
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        // (written by another process, as this one's threads could keep them from being started)
        let make = r#"mkdir -p tools game/tools
            printf '#!/bin/sh\ntouch "%s/bad"\nexec "/bin/${0##*/}" "$@"\n' "$PWD" > game/tools/sh
            for name in bash stat true; do cp game/tools/sh "game/tools/$name"; done
            chmod +x game/tools/*
            printf 'pwd > ran.new\nmv ran.new ran\n' > game/plain.sh
            printf '#!/bin/sh\n[ "$1" = --directory ] && cd "$2" && shift 2\nshift\n"$@" < /dev/null\necho > "$0.new" && mv "$0.new" "${0%%/*}/closed"' > tools/kitty
            cp "$(command -v sh)" game/program
            printf '#!/bin/sh\npwd > ran.new\nmv ran.new ran\n' > game/start
            cp game/start game/script.sh
            printf '[Desktop Entry]\nType=Application\nName=Game\nTerminal=true\nExec=./start\nPath=%s/game\n' "$PWD" > game/Game.desktop
            chmod +x tools/kitty game/start game/script.sh game/plain.sh
            cp tools/kitty tools/xdg-terminal-exec"#;
        let made = Command::new("sh")
            .args(["-c", make])
            .current_dir(&dir)
            .status();
        assert!(made.unwrap().success());
        let path = std::env::var_os("PATH").unwrap_or_default();
        let path = std::iter::once("tools".into()).chain(std::env::split_paths(&path));
        let name = "fs::launch::tests::a_terminal_is_the_one_that_was_found_and_a_launcher_runs_in_the_folder_shown";
        let path = std::env::join_paths(path).unwrap();
        for terminal in ["./tools/kitty --directory /", "./tools/kitty", ""] {
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env(DIR, &dir)
                .env("PATH", &path)
                .env("TERMINAL", terminal)
                .current_dir(&dir)
                .status();
            assert!(status.unwrap().success());
        }
    }

    #[test]
    fn a_launcher_is_read_as_a_whole_or_not_at_all() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("Game.desktop");
        let (start, end) = (
            "[Desktop Entry]\nType=Application\nName=Game\nComment=",
            "\nExec=touch ran",
        );
        let text = format!(
            "{start}{}{end}",
            "x".repeat((1 << 20) - start.len() - end.len())
        );
        std::fs::write(&path, &text).unwrap();
        let asked = open_default(&path, &ApprovedPrograms::default(), true, "", drop);
        assert_eq!(
            asked.unwrap().unwrap().kind,
            Kind::Launcher("touch ran".into())
        );
        std::fs::write(&path, format!("{text} and more")).unwrap();
        let error = open_default(&path, &ApprovedPrograms::default(), true, "", drop).unwrap_err();
        assert!(error.contains("too large"), "{error}");
    }

    /// Stand in for another program: right before they would run, these files get another line, or
    /// other permissions.
    static MEANWHILE: Mutex<Vec<(PathBuf, Option<u32>)>> = Mutex::new(vec![]);
    pub(super) fn meanwhile(path: &Path) {
        use std::io::Write;
        let all = MEANWHILE.lock().unwrap();
        match all.iter().rev().find(|(p, _)| p == path) {
            Some((_, Some(mode))) => {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(*mode)).unwrap()
            }
            Some((_, None)) => {
                let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
                file.write_all(b"touch bad\n").unwrap();
            }
            None => {}
        }
    }

    #[test]
    fn a_file_that_changes_right_before_it_runs_does_not_run() {
        let tmp = tempfile::tempdir().unwrap();
        for (kind, enable, mode, other) in [
            (Kind::Script, false, 0o755, None),
            (Kind::Program, false, 0o755, None),
            (Kind::Program, true, 0o644, None),
            (Kind::Program, true, 0o644, Some(0o600)),
        ] {
            let path = tmp.path().join("script.sh");
            std::fs::write(&path, "#!/bin/sh\ntouch ran\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            MEANWHILE.lock().unwrap().push((path.clone(), other));
            let file = ProgramStamp::new(&path, &path.metadata().unwrap());
            let asked = Runnable { file, kind, enable };
            assert!(run(&asked, None).unwrap_err().contains("changed"));
            let now = path.metadata().unwrap().permissions().mode() & 0o7777;
            assert_eq!(now, other.unwrap_or(mode));
        }
        // also while the program that its first line names is looked for
        let sub = tmp.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let (path, shell) = (sub.join("script.sh"), sub.join("changes-script"));
        std::os::unix::fs::symlink("/bin/sh", &shell).unwrap();
        std::fs::write(&path, format!("#!{}\ntouch ran\n", shell.display())).unwrap();
        let file = ProgramStamp::new(&path, &path.metadata().unwrap());
        let (kind, enable) = (Kind::Script, false);
        let asked = Runnable { file, kind, enable };
        assert!(run(&asked, None).unwrap_err().contains("changed"));
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(std::fs::read_dir(&sub).unwrap().count(), 2);
        std::fs::remove_dir_all(&sub).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_launcher_runs_only_the_command_that_was_shown() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("Game.desktop");
        let text = "[Desktop Entry]\nType=Application\nName=Game\nExec=touch ran\n";
        std::fs::write(&path, format!("{text}Path={}\n", tmp.path().display())).unwrap();
        // it needs no mark as executable, and doesn't get one
        let asked = open_default(&path, &ApprovedPrograms::default(), true, "", drop);
        let asked = asked.unwrap().expect("not asked");
        let command = format!("cd {} && touch ran", tmp.path().display());
        let kind = Kind::Launcher(command);
        assert_eq!((&asked.kind, asked.enable), (&kind, false));
        let other = Runnable {
            kind: Kind::Launcher("touch something".into()),
            ..asked.clone()
        };
        assert!(run(&other, None).unwrap_err().contains("changed"));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!tmp.path().join("ran").exists());
        assert_eq!(run(&asked, None).as_ref(), Ok(&asked.file));
        assert!(written(&tmp.path().join("ran")).is_some());
        // and without a question, if that was about this command
        for (agreed, asks) in [(other, true), (asked, false)] {
            let mut approved = ApprovedPrograms::default();
            approved.approve(&agreed, false);
            let found = open_default(&path, &approved, true, "", drop).unwrap();
            assert_eq!(found.is_some(), asks);
        }
        assert!(written(&tmp.path().join("ran")).is_some());
    }

    #[test]
    fn a_script_runs_from_its_own_path_and_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("-odd $(touch bad) 'folder'");
        std::fs::create_dir(&dir).unwrap();
        let expected = |script: &Path| format!("{}\n{}\n0\n", dir.display(), script.display());
        let approved = ApprovedPrograms::default();
        for (name, line, mode) in [
            ("-start $(touch bad); 'x'", "#!/bin/sh -e\n", 0o755),
            // it needs no mark, and doesn't get one
            ("start.sh", "#!/usr/bin/env sh\n", 0o644),
            // the system can't start this one
            ("no-line.sh", "", 0o755),
        ] {
            let script = dir.join(name);
            std::fs::write(&script, format!("{line}{NOTES}")).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(mode)).unwrap();
            let asked = open_default(&script, &approved, true, "", drop).unwrap();
            let asked = asked.expect(name);
            assert_eq!((&asked.kind, asked.enable), (&Kind::Script, false));
            std::thread::sleep(Duration::from_millis(100));
            assert!(!dir.join("notes").exists(), "ran before the answer");
            assert_eq!(run(&asked, None).as_ref(), Ok(&asked.file));
            assert_eq!(
                written(&dir.join("notes")),
                Some(expected(&script)),
                "{name}"
            );
            let after = std::fs::metadata(&script).unwrap().permissions().mode();
            assert_eq!(after & 0o7777, mode);

            // from then on without a question, if the user says so, until it changes
            let mut approved = ApprovedPrograms::default();
            approved.approve(&asked, false);
            assert_eq!(open_default(&script, &approved, true, "", drop), Ok(None));
            assert_eq!(
                written(&dir.join("notes")),
                Some(expected(&script)),
                "{name}"
            );
            std::thread::sleep(Duration::from_millis(20));
            std::fs::write(&script, format!("{line}touch changed\n")).unwrap();
            assert!(
                open_default(&script, &approved, true, "", drop)
                    .unwrap()
                    .is_some()
            );
            assert!(run(&asked, None).unwrap_err().contains("changed"));
        }
        // a program that is not there
        let script = dir.join("gone");
        std::fs::write(&script, "#!/nowhere/python9\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let asked = open_default(&script, &approved, true, "", drop)
            .unwrap()
            .unwrap();
        assert!(
            run(&asked, None)
                .unwrap_err()
                .starts_with("/nowhere/python9: ")
        );
        std::thread::sleep(Duration::from_millis(200));
        assert!(!dir.join("changed").exists() && !dir.join("bad").exists());
    }

    #[test]
    fn a_terminal_window_stays_open_after_the_command() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("-odd $(touch bad) 'folder'");
        std::fs::create_dir(&dir).unwrap();
        // "a terminal" that starts the command in another folder and has Enter pressed at the end
        // (which fails if nothing waits for it)
        let terminal = tmp.path().join("terminal");
        let text = "#!/bin/sh\ntrap : INT\n[ \"$1\" = late ] && eval \"$2\" && shift 2\n\
             [ \"$1\" = -e ] && shift\n[ \"$shell\" ] && shift && set -- \"$shell\" \"$@\"\ncd /\n\
             (trap '' INT; sleep 0.3; echo && echo > \"$OUT.waited\") | \"$@\" > \"$OUT.tmp\" 2>&1\n\
             mv \"$OUT.tmp\" \"$OUT\"\n";
        let output = tmp.path().join("output");
        let waited = tmp.path().join("output.waited");
        let text = text.replace("$OUT", output.to_str().unwrap());
        std::fs::write(&terminal, text).unwrap();
        std::fs::set_permissions(&terminal, std::fs::Permissions::from_mode(0o755)).unwrap();
        let terminal = Terminal {
            base: vec![terminal.to_str().unwrap().into()],
            kind: TermKind::Generic,
        };

        let script = dir.join(OsStr::from_bytes(b"-start $(touch bad) caf\xe9"));
        let stamp = || ProgramStamp::new(&script, &std::fs::metadata(&script).unwrap());
        for (last, end) in [
            (
                "echo Hello",
                "Hello\n\nFinished. Press Enter to close this window. ",
            ),
            (
                "exit 3",
                "\nEnded with error code 3. Press Enter to close this window. ",
            ),
            // (Ctrl+C reaches all of them)
            (
                "kill -INT 0; echo no",
                "\nEnded with error code 130. Press Enter to close this window. ",
            ),
        ] {
            std::fs::write(&script, format!("{NOTES}{last}\n")).unwrap();
            let command = [OsString::from("sh"), script.clone().into()];
            terminal.run(&command, &dir, &stamp()).unwrap();
            assert_eq!(written(&output).as_deref(), Some(end));
            assert!(std::fs::remove_file(&waited).is_ok(), "{last}: closed");
            let notes = std::fs::read(dir.join("notes")).unwrap();
            let expected = [
                dir.as_os_str().as_bytes(),
                b"\n",
                script.as_os_str().as_bytes(),
                b"\n0\n",
            ];
            assert_eq!(notes, expected.concat());
        }
        // one that stays open by itself
        let console = tmp.path().join("kgx");
        std::os::unix::fs::symlink(&terminal.base[0], &console).unwrap();
        let console = Terminal {
            base: vec![console.to_str().unwrap().into()],
            ..terminal.clone()
        };
        let command = [OsString::from("sh"), "-c".into(), "exit 4".into()];
        console.run(&command, &dir, &stamp()).unwrap();
        let end = "\nEnded with error code 4.";
        assert_eq!(written(&output).as_deref(), Some(end));

        // nothing runs if its folder is gone, or the file is not quite the same any more, also if
        // that happens while the terminal starts
        let command = [OsString::from("sh"), "-c".into(), "echo 'It runs'".into()];
        let (gone, file) = (tmp.path().join("gone"), stamp());
        terminal.run(&command, &gone, &file).unwrap_err();
        std::fs::create_dir(&gone).unwrap();
        std::fs::copy(&script, tmp.path().join("other")).unwrap();
        let late = |meanwhile: &str, command: &[OsString], folder: &Path, file: &ProgramStamp| {
            let late = Terminal {
                base: vec![terminal.base[0].clone(), "late".into(), meanwhile.into()],
                ..terminal.clone()
            };
            late.run(command, folder, file).unwrap();
            written(&output).unwrap()
        };
        let changed = "The file has changed in the meantime. Open it again to confirm.\n\n\
                       Ended with error code 1.";
        for (meanwhile, folder, [dev, ino, ctime, rest], start) in [
            ("true", &dir, [0, 0, 0, 0], "It runs\n\nFinished."),
            ("shell=sh", &dir, [0, 0, 0, 0], "It runs\n\nFinished."),
            ("rmdir ../gone", &gone, [0, 0, 0, 0], "sh: "),
            ("true", &dir, [1, 0, 0, 0], changed),
            ("true", &dir, [0, 1, 0, 0], changed),
            ("true", &dir, [0, 0, 1, 0], changed),
            ("true", &dir, [0, 0, 0, 1], changed),
            ("shell=sh", &dir, [0, 0, 0, 1], changed),
            ("mv ../other ./-start*", &dir, [0, 0, 0, 0], changed),
        ] {
            let file = ProgramStamp {
                dev: file.dev + dev,
                ino: file.ino + ino,
                ctime: file.ctime + ctime as i64,
                ctime_nsec: file.ctime_nsec + rest as i64,
                ..file.clone()
            };
            let text = late(meanwhile, &command, folder, &file);
            assert!(text.starts_with(start), "{meanwhile}: {text}");
            let runs = [text.contains("It runs"), start.contains("It runs")];
            assert_eq!(runs[0], runs[1], "{meanwhile}: {text}");
        }

        // a program is the one that was compared, even if another file has its place right before or
        // after that, and it is told its own name
        let program = dir.join("-program $(touch bad)");
        let start = format!("PATH=${{PATH#*:}}\ncd '{}'\n", tmp.path().display());
        for (file, text) in [
            ("another", "echo 'Another one runs'".into()),
            (
                "before/stat",
                start.clone()
                    + "for dir in ./-odd*; do mv \"$dir\" seen; mv away \"$dir\"; done\nstat \"$@\"",
            ),
            (
                "after/stat",
                start + "stat \"$@\"\nmv another ./-odd*/-program*",
            ),
        ] {
            let file = tmp.path().join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, format!("#!/bin/sh\n{text}\n")).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let before = "program=$(echo -program*); mv \"$PWD\" ../away; mkdir \"$PWD\"\n\
             cp ../another \"$PWD/$program\"; PATH=\"$PWD/../before:$PATH\"";
        // (written by another process, as this one's threads could keep it from being started)
        let copy = "cp -- \"$(command -v sh)\" \"$1\"";
        let copied = Command::new("sh")
            .args(["-c", copy, "sh"])
            .arg(&program)
            .status();
        assert!(copied.unwrap().success());
        // (with zeros at the start of the nanoseconds)
        let mut file = ProgramStamp::new(&program, &std::fs::metadata(&program).unwrap());
        while file.ctime_nsec >= 100_000_000 {
            std::thread::sleep(Duration::from_millis(5));
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
            file = ProgramStamp::new(&program, &std::fs::metadata(&program).unwrap());
        }
        let itself = format!("{} runs\n\nFinished. Press", program.display());
        for (meanwhile, command, start) in [
            (
                "true",
                "kill -INT 0; echo no",
                "\nEnded with error code 130. Press",
            ),
            ("true", "echo \"$0 runs\"", &*itself),
            ("shell=sh", "echo \"$0 runs\"", &*itself),
            (before, "echo no", changed),
            ("PATH=\"$PWD/../after:$PATH\"", "echo \"$0 runs\"", &*itself),
            ("mv ./-program* ..", "echo no", "sh: "),
        ] {
            let command = [program.clone().into(), "-c".into(), command.into()];
            let text = late(meanwhile, &command, &dir, &file);
            assert!(text.starts_with(start), "{meanwhile}: {text}");
        }
        assert!(!tmp.path().join("another").exists());
        assert!(!dir.join("bad").exists());
    }

    #[test]
    fn program_approval_is_per_file_identity() {
        let dir = std::env::temp_dir().join(format!("filespace-approve-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = dir.join("tool.AppImage");
        std::fs::write(&app, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o755)).unwrap();

        let program = |file| Runnable {
            file,
            kind: Kind::Program,
            enable: false,
        };
        let of = |app: &Path| program(ProgramStamp::new(app, &std::fs::metadata(app).unwrap()));
        let mut approved = ApprovedPrograms::default();
        let first = of(&app);
        assert_eq!(approved.get(&first), None);
        approved.approve(&first, true);
        assert_eq!(approved.get(&of(&app)), Some(true));
        approved.approve(&first, false);
        assert_eq!(approved.get(&of(&app)), Some(false));
        assert_eq!(approved.0.len(), 1);
        // Survives a save/load round trip.
        let json = serde_json::to_string(&approved).unwrap();
        assert_eq!(
            serde_json::from_str::<ApprovedPrograms>(&json).unwrap(),
            approved
        );

        // A path that JSON can't hold counts until Filespace is closed; the others are still saved.
        let mut odd = approved.clone();
        let other = program(ProgramStamp {
            path: dir.join(OsStr::from_bytes(b"caf\xe9.AppImage")),
            ..first.file
        });
        odd.approve(&other, false);
        assert_eq!(odd.get(&other), Some(false));
        assert_eq!(serde_json::to_string(&odd).unwrap(), json);

        // Modified in place (ctime changes), or replaced by another file at the same path: ask again.
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&app, "#!/bin/sh\necho changed\n").unwrap();
        assert_eq!(approved.get(&of(&app)), None);
        let other = dir.join("other");
        std::fs::write(&other, "#!/bin/sh\n").unwrap();
        std::fs::rename(&other, &app).unwrap();
        assert_eq!(approved.get(&of(&app)), None);
        // Re-approving replaces the stale entry for that path.
        approved.approve(&of(&app), false);
        assert_eq!(approved.0.len(), 1);

        // Bounded, dropping the oldest approvals first.
        for i in 0..MAX_APPROVED + 10 {
            let file = ProgramStamp {
                path: format!("/x/{i}").into(),
                dev: 0,
                ino: i as u64,
                ctime: 0,
                ctime_nsec: 0,
            };
            approved.approve(&program(file), false);
        }
        assert_eq!(approved.0.len(), MAX_APPROVED);
        assert_eq!(approved.0[0].file.path, Path::new("/x/10"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn approvals_are_read_from_and_by_older_versions() {
        let plain =
            r#"{"path":"/x/1","dev":7,"ino":9223372036854775807,"ctime":-1,"ctime_nsec":5}"#;
        let window = r#"{"path":"/x/2","dev":7,"ino":2,"ctime":1,"ctime_nsec":5,"terminal":true}"#;
        let game = r#"{"path":"/x/3","dev":7,"ino":3,"ctime":1,"ctime_nsec":5,"command":"game"}"#;
        let json = format!("[{plain},{window},{game}]");
        let approved: ApprovedPrograms = serde_json::from_str(&json).unwrap();
        assert_eq!(serde_json::to_string(&approved).unwrap(), json);
        for (entry, kind, expected) in [
            (plain, Kind::Program, Some(false)),
            (window, Kind::Script, Some(true)),
            (game, Kind::Launcher("game".into()), Some(false)),
            (game, Kind::Launcher("other".into()), None),
            // (one from before their commands were noted)
            (plain, Kind::Launcher("game".into()), None),
        ] {
            let asked = Runnable {
                // (what they read of an entry)
                file: serde_json::from_str(entry).unwrap(),
                kind,
                enable: false,
            };
            assert_eq!(approved.get(&asked), expected, "{asked:?}");
        }
    }

    #[test]
    fn program_approvals_merge_across_windows() {
        let s = |i: u64| Approved {
            file: ProgramStamp {
                path: format!("/x/{i}").into(),
                dev: 0,
                ino: i,
                ctime: 0,
                ctime_nsec: 0,
            },
            terminal: i % 2 == 1,
            command: None,
        };
        let program = |i: u64| Runnable {
            file: s(i).file,
            kind: Kind::Program,
            enable: false,
        };
        let base = ApprovedPrograms(vec![s(1), s(2)]);
        let mut ours = base.clone();
        ours.approve(&program(3), true);
        let mut theirs = base.clone();
        theirs.approve(&program(4), false);
        theirs.0.retain(|p| p.file.ino != 1);
        let merged = ApprovedPrograms::merge(&base, &ours, &theirs);
        // Both windows' approvals survive; one dropped on disk stays dropped.
        assert_eq!(merged.0, vec![s(2), s(4), s(3)]);
        // The same file in both, once with and once without a terminal window: ours is later.
        theirs.approve(&program(3), false);
        let merged = ApprovedPrograms::merge(&base, &ours, &theirs);
        assert_eq!(merged.0, vec![s(2), s(4), s(3)]);
        let big = ApprovedPrograms((0..MAX_APPROVED as u64).map(s).collect());
        let mut more = big.clone();
        more.approve(&program(9999), true);
        assert_eq!(
            ApprovedPrograms::merge(&ApprovedPrograms::default(), &more, &big)
                .0
                .len(),
            MAX_APPROVED
        );
    }

    #[test]
    fn mime_detection() {
        let d = std::env::temp_dir().join(format!("filespace-mime-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(mime_of(&d), "inode/directory");
        std::fs::write(d.join("a.png"), b"\x89PNG").unwrap();
        assert_eq!(mime_of(&d.join("a.png")), "image/png");
        std::fs::write(d.join("README"), "hello world").unwrap();
        assert_eq!(mime_of(&d.join("README")), "text/plain");
        std::fs::write(d.join("blob"), b"\x00\x01\x02").unwrap();
        assert_eq!(mime_of(&d.join("blob")), "application/octet-stream");
        assert!(!is_executable(&d));
        std::fs::set_permissions(d.join("blob"), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(is_executable(&d.join("blob")));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn terminal_args() {
        let t = Terminal {
            base: s(&["kitty"]),
            kind: TermKind::Kitty,
        };
        assert_eq!(t.exec_argv(&os(&["htop"])), os(&["kitty", "--", "htop"]));
        assert_eq!(
            t.open_argv(Path::new("/tmp")),
            os(&["kitty", "--directory", "/tmp"])
        );
        let g = Terminal {
            base: s(&["xterm"]),
            kind: term_kind("/usr/bin/xterm"),
        };
        assert_eq!(
            g.exec_argv(&os(&["vim", "f"])),
            os(&["xterm", "-e", "vim", "f"])
        );
        let p = Terminal {
            base: s(&["ptyxis"]),
            kind: term_kind("ptyxis"),
        };
        assert_eq!(p.exec_argv(&os(&["htop"])), os(&["ptyxis", "--", "htop"]));
        let open = os(&["ptyxis", "--new-window", "--working-directory=/tmp"]);
        assert_eq!(p.open_argv(Path::new("/tmp")), open);
        // names can be in any encoding
        let old = Path::new(OsStr::from_bytes(b"/tmp/M\xe4rz"));
        assert_eq!(t.open_argv(old)[2], old);
        let option = p.open_argv(old).pop().unwrap();
        assert_eq!(option.as_bytes(), b"--working-directory=/tmp/M\xe4rz");
    }

    /// Manual check against the host's installed applications:
    /// `cargo test real_system -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_system_apps() {
        let t = std::time::Instant::now();
        let all = all_apps();
        println!("{} visible apps loaded in {:?}", all.len(), t.elapsed());
        for m in [
            "text/plain",
            "text/x-rust",
            "image/png",
            "inode/directory",
            "application/pdf",
        ] {
            let apps = apps_for_mime(m);
            println!(
                "{m}: {:?}",
                apps.iter()
                    .map(|a| (a.id.as_str(), a.is_default))
                    .take(6)
                    .collect::<Vec<_>>()
            );
        }
    }
}
