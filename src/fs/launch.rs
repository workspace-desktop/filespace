//! Launching: default apps, "Open With" (freedesktop .desktop entries + mimeinfo), terminals.
//!
//! Desktop entries are parsed once and cached (see [`refresh_apps`] / [`warm_cache`]); the
//! per-MIME application lists are cached too, so `apps_for_mime` is cheap after the first call.
//! Every launch spawns a detached process (own process group) and never waits for it; a tiny
//! reaper thread collects the exit status so no zombies are left behind.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

/// Is the head of the (regular) file valid UTF-8 without NUL bytes?
fn sniff_text(path: &Path) -> bool {
    let Ok(f) = open_regular_file(path) else {
        return false;
    };
    let mut buf = Vec::with_capacity(SNIFF_BYTES as usize);
    if f.take(SNIFF_BYTES).read_to_end(&mut buf).is_err() {
        return false;
    }
    if buf.contains(&0) {
        return false;
    }
    match std::str::from_utf8(&buf) {
        Ok(_) => true,
        // a multi-byte sequence cut off by the sniff window is fine
        Err(e) => e.error_len().is_none(),
    }
}

/// What Cockpit runs itself instead of looking for an application: `*.AppImage` (any case), and
/// compiled programs whose name doesn't claim to be another kind of file. (A program called
/// `photo.jpg` opens like any `.jpg`, a script in the text editor.)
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
    use std::os::unix::fs::FileExt;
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

/// Identity and version of a regular file (device, inode, size, mtime, ctime), to tie a
/// confirmation to the exact file shown: replacing it changes the inode, rewriting it in
/// place changes size, mtime or ctime (ctime can't be set back by an unprivileged writer).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStamp([i64; 7]);

impl FileStamp {
    fn of(m: &std::fs::Metadata) -> FileStamp {
        use std::os::unix::fs::MetadataExt;
        FileStamp([
            m.dev() as i64,
            m.ino() as i64,
            m.size() as i64,
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        ])
    }
}

pub fn file_id(path: &Path) -> Option<FileStamp> {
    Some(FileStamp::of(
        &open_regular_file(path).ok()?.metadata().ok()?,
    ))
}

/// Make the program the user confirmed executable and run exactly that file: the opened
/// descriptor must still match `expected` (same file, unchanged); it is then chmodded
/// (fchmod) and executed through `/proc/self/fd` so a later path swap cannot redirect it.
/// Returns the stamp of the file that was run, so it is not asked about again.
pub fn enable_and_run(path: &Path, expected: FileStamp) -> Result<Option<ProgramStamp>, String> {
    let f = open_regular_file(path).map_err(|e| e.to_string())?;
    let m = f.metadata().map_err(|e| e.to_string())?;
    if FileStamp::of(&m) != expected {
        return Err("the file changed after you confirmed, so it was not run".into());
    }
    let mode = m.permissions().mode();
    // Enabling execute must never activate dormant set-user-ID or set-group-ID bits.
    let new = (mode & !0o6000) | (mode & 0o444) >> 2;
    if new & 0o111 == 0 {
        return Err("the file is not readable".into());
    }
    f.set_permissions(std::fs::Permissions::from_mode(new))
        .map_err(|e| e.to_string())?;
    let path = std::path::absolute(path).map_err(|e| e.to_string())?;
    // (read again: changing the permissions changed its time)
    let stamp = f.metadata().ok().map(|m| ProgramStamp::new(&path, &m));
    run_open_file(&f, &path)?;
    Ok(stamp)
}

/// Run the program `f`, opened from the absolute `path`, through its descriptor: exactly the file
/// that was checked, whatever `path` names by now.
fn run_open_file(f: &std::fs::File, path: &Path) -> Result<(), String> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::process::CommandExt;
    // above the standard descriptors, which the spawn points at /dev/null (if Cockpit was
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

/// Identity of a program file the user agreed to run: its absolute path plus device, inode and
/// change time, so a moved, replaced or modified file (even with its mtime reset) asks again.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProgramStamp {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
    pub ctime: i64,
    pub ctime_nsec: i64,
}

impl ProgramStamp {
    /// `None` when the file is missing.
    pub fn of(path: &Path) -> Option<Self> {
        let path = std::path::absolute(path).ok()?;
        Some(Self::new(&path, &std::fs::metadata(&path).ok()?))
    }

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

/// Programs the user has confirmed running, oldest first, bounded to [`MAX_APPROVED`].
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct ApprovedPrograms(#[serde(serialize_with = "savable")] Vec<ProgramStamp>);

const MAX_APPROVED: usize = 256;

/// JSON can't hold a path that is not UTF-8: such a program is asked about again next time.
fn savable<S: serde::Serializer>(programs: &[ProgramStamp], to: S) -> Result<S::Ok, S::Error> {
    to.collect_seq(programs.iter().filter(|p| p.path.to_str().is_some()))
}

impl ApprovedPrograms {
    pub fn contains(&self, stamp: &ProgramStamp) -> bool {
        self.0.contains(stamp)
    }

    /// Remember `stamp`, replacing any earlier approval for the same path.
    pub fn approve(&mut self, stamp: ProgramStamp) {
        self.0.retain(|s| s.path != stamp.path);
        self.0.push(stamp);
        let excess = self.0.len().saturating_sub(MAX_APPROVED);
        self.0.drain(..excess);
    }

    /// Three-way merge for `userdata.json` written by several windows: approvals either side
    /// added survive, ones dropped by the cap on either side stay dropped, still bounded.
    pub fn merge(base: &Self, ours: &Self, theirs: &Self) -> Self {
        let keep =
            |s: &ProgramStamp| !base.0.contains(s) || (ours.0.contains(s) && theirs.0.contains(s));
        let mut out: Vec<ProgramStamp> = theirs.0.iter().filter(|s| keep(s)).cloned().collect();
        for s in &ours.0 {
            if keep(s) && !out.contains(s) {
                out.push(s.clone());
            }
        }
        let excess = out.len().saturating_sub(MAX_APPROVED);
        out.drain(..excess);
        ApprovedPrograms(out)
    }
}

/// What the user has to agree to before a program runs.
#[derive(Debug, PartialEq)]
pub enum Ask {
    Run(ProgramStamp),
    /// It lacks the execute bit, like most downloaded programs.
    EnableAndRun(FileStamp),
}

/// Run programs directly (see [`is_program`]), but only once `approved` holds them; open other
/// files with the default application. Never waits for the child. When there is something to ask
/// first, nothing runs.
pub fn open_default(path: &Path, approved: &ApprovedPrograms) -> Result<Option<Ask>, String> {
    if is_program(path) {
        if !is_executable(path) {
            let id = file_id(path).ok_or("it can't be read as a regular file")?;
            return Ok(Some(Ask::EnableAndRun(id)));
        }
        // Keep the original OS path intact (including spaces and non-UTF-8 bytes).
        // An absolute program path is essential when also setting its working directory.
        let path = std::path::absolute(path).map_err(|e| e.to_string())?;
        // Checked on the open file, after the execute bit, and that same file is run: one made
        // executable, replaced or modified since the user was asked has a different stamp.
        let failed = |e: std::io::Error| format!("{}: {e}", path.display());
        let f = open_regular_file(&path).map_err(failed)?;
        let stamp = ProgramStamp::new(&path, &f.metadata().map_err(failed)?);
        if !approved.contains(&stamp) {
            return Ok(Some(Ask::Run(stamp)));
        }
        return run_open_file(&f, &path).map(|()| None);
    }
    open_with_desktop(&path.to_string_lossy()).map(|()| None)
}

/// Open a file or web address with the desktop's default application.
pub fn open_with_desktop(target: &str) -> Result<(), String> {
    let p = target.to_owned();
    match spawn_detached(&["xdg-open".to_string(), p.clone()], None) {
        Ok(()) => Ok(()),
        Err(e1) => spawn_detached(&["gio".to_string(), "open".to_string(), p], None)
            .map_err(|e2| format!("{e1}; {e2}")),
    }
}

/// Applications that declare support for `mime` (default first), from XDG_DATA_DIRS/applications.
/// Parent types (shared-mime-info subclasses, and text/* → text/plain) are included.
pub fn apps_for_mime(mime: &str) -> Vec<DesktopApp> {
    if let Some(v) = lock(&FOR_MIME).get(mime) {
        return v.clone();
    }
    let db = db();
    let v = compute_apps_for_mime(&db, mime);
    lock(&FOR_MIME).insert(mime.to_string(), v.clone());
    v
}

/// All visible applications (for "Other application…").
pub fn all_apps() -> Vec<DesktopApp> {
    db().all.clone()
}

/// Drop the cached desktop entries / associations (e.g. after installing an app).
#[allow(dead_code)] // public helper; not wired into the UI yet
pub fn refresh_apps() {
    *lock(&DB) = None;
    lock(&FOR_MIME).clear();
    lock(&XDG_DEFAULTS).clear();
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
    let invocations = expand_exec(
        &entry.exec,
        files,
        &entry.name,
        entry.icon.as_deref(),
        Some(&entry.file),
    )?;
    let cwd = entry.path.as_deref().filter(|p| p.is_dir());
    let term = if entry.terminal {
        Some(detect_terminal().ok_or("No terminal emulator found")?)
    } else {
        None
    };
    for argv in invocations {
        let argv = match &term {
            Some(t) => t.exec_argv(&argv),
            None => argv,
        };
        spawn_detached(&argv, cwd)?;
    }
    Ok(())
}

/// Open a terminal in `dir`. `configured` is the user's command template ("" = auto-detect;
/// `{dir}` placeholder). Auto-detect order: $TERMINAL, xdg-terminal-exec, kitty, alacritty,
/// foot, wezterm, ghostty, gnome-terminal, konsole, xfce4-terminal, xterm.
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
fn terminal_template_argv(configured: &str, dir: &Path) -> Result<Vec<String>, String> {
    let toks = split_command(configured)?;
    let script = shell_context(&toks).and_then(|s| s.script);
    let d = dir.to_string_lossy();
    Ok(toks
        .iter()
        .enumerate()
        .map(|(k, t)| {
            let after_c = k > 0 && toks[k - 1] == "-c";
            if t == "{dir}" && Some(k) != script && !after_c {
                d.to_string()
            } else {
                t.replace("{dir}", ".")
            }
        })
        .collect())
}

/// Start a new Cockpit process showing `dir`.
pub fn new_window(dir: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(exe);
    cmd.arg(dir);
    spawn_command(cmd)
}

/// Is the file executable (and not a directory)?
pub fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

// ---------------------------------------------------------------------------------------------
// Process helpers

/// Spawn `argv` detached (own process group, null stdio) and reap it on a tiny thread.
pub fn spawn_detached(argv: &[String], cwd: Option<&Path>) -> Result<(), String> {
    let (prog, args) = argv.split_first().ok_or("Empty command")?;
    let mut cmd = Command::new(prog);
    cmd.args(args);
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }
    spawn_command(cmd).map_err(|e| format!("{prog}: {e}"))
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
    if name.is_empty() {
        return None;
    }
    if name.contains('/') {
        let p = PathBuf::from(name);
        return is_executable(&p).then_some(p);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| is_executable(p))
}

/// Run a command with a timeout, returning trimmed stdout on success.
fn run_capture(program: &str, args: &[&str], timeout: Duration) -> Option<String> {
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
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        let _ = tx.send(s);
    });
    match rx.recv_timeout(timeout) {
        Ok(s) => {
            let ok = child.wait().ok()?.success();
            ok.then(|| s.trim().to_string())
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
    Konsole,
    Xfce4,
    Generic,
}

#[derive(Clone, Debug)]
struct Terminal {
    /// Program and its fixed leading arguments (e.g. from $TERMINAL="kitty -1").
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
        "konsole" => TermKind::Konsole,
        "xfce4-terminal" => TermKind::Xfce4,
        _ => TermKind::Generic,
    }
}

impl Terminal {
    fn open_argv(&self, dir: &Path) -> Vec<String> {
        let d = dir.to_string_lossy().into_owned();
        let mut v = self.base.clone();
        match self.kind {
            TermKind::Kitty => v.extend(["--directory".into(), d]),
            TermKind::Alacritty => v.extend(["--working-directory".into(), d]),
            TermKind::Foot => v.push(format!("--working-directory={d}")),
            TermKind::WezTerm => v.extend(["start".into(), "--cwd".into(), d]),
            TermKind::Ghostty | TermKind::GnomeTerminal | TermKind::Xfce4 => {
                v.push(format!("--working-directory={d}"))
            }
            TermKind::Konsole => v.extend(["--workdir".into(), d]),
            // inherit current_dir
            TermKind::XdgTerminalExec | TermKind::Generic => {}
        }
        v
    }

    fn exec_argv(&self, cmd: &[String]) -> Vec<String> {
        let mut v = self.base.clone();
        match self.kind {
            TermKind::XdgTerminalExec | TermKind::Foot => {}
            TermKind::Kitty | TermKind::GnomeTerminal => v.push("--".into()),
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
    "konsole",
    "xfce4-terminal",
    "xterm",
];

fn detect_terminal() -> Option<Terminal> {
    if let Ok(t) = std::env::var("TERMINAL") {
        let base: Vec<String> = split_command(&t).unwrap_or_default();
        if let Some(prog) = base.first()
            && find_in_path(prog).is_some()
        {
            return Some(Terminal {
                kind: term_kind(prog),
                base,
            });
        }
    }
    TERMINALS
        .iter()
        .find(|t| find_in_path(t).is_some())
        .map(|t| Terminal {
            base: vec![t.to_string()],
            kind: term_kind(t),
        })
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
) -> Result<Vec<Vec<String>>, String> {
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
    let as_path = |p: &PathBuf| p.to_string_lossy().into_owned();
    let as_uri = |p: &PathBuf| crate::fs::clipboard::path_to_uri(p);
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
        let mut argv: Vec<String> = Vec::new();
        for (k, tok) in tokens.iter().enumerate() {
            if let Some((sk, s, _)) = &script
                && *sk == k
            {
                argv.push(s.clone());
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
                    let mut s = String::new();
                    let mut had_code = false;
                    let mut it = tok.chars();
                    while let Some(c) = it.next() {
                        if c != '%' {
                            s.push(c);
                            continue;
                        }
                        match it.next() {
                            Some('%') => s.push('%'),
                            None => s.push('%'),
                            Some(code) => {
                                had_code = true;
                                match code {
                                    'f' | 'F' => s.push_str(
                                        &group.iter().map(as_path).collect::<Vec<_>>().join(" "),
                                    ),
                                    'u' | 'U' => s.push_str(
                                        &group.iter().map(as_uri).collect::<Vec<_>>().join(" "),
                                    ),
                                    'c' => s.push_str(name),
                                    'k' => s.push_str(&kpath),
                                    'i' => s.push_str(icon.unwrap_or("")),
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
            argv.push(sh.prog.clone());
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
}

impl AppEntry {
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
    /// Visible apps sorted by name.
    all: Vec<DesktopApp>,
}

static DB: Mutex<Option<Arc<AppDb>>> = Mutex::new(None);
static FOR_MIME: std::sync::LazyLock<Mutex<HashMap<String, Vec<DesktopApp>>>> =
    std::sync::LazyLock::new(Default::default);
static XDG_DEFAULTS: std::sync::LazyLock<Mutex<HashMap<String, Option<String>>>> =
    std::sync::LazyLock::new(Default::default);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn db() -> Arc<AppDb> {
    if let Some(d) = lock(&DB).as_ref() {
        return d.clone();
    }
    let d = Arc::new(load_db());
    lock(&DB).get_or_insert(d).clone()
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
/// `Some(Err(()))` when it exists but must hide entries of the same id (Hidden / TryExec fail).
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
    if let Some(te) = g
        .get("TryExec")
        .map(|s| unescape_value(s))
        .filter(|s| !s.is_empty())
        && find_in_path(&te).is_none()
    {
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
    }))
}

fn collect_desktop_files(base: &Path, dir: &Path, depth: usize, out: &mut Vec<(String, PathBuf)>) {
    if depth > 6 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    items.sort();
    for p in items {
        if p.is_dir() {
            collect_desktop_files(base, &p, depth + 1, out);
        } else if p.extension().is_some_and(|e| e == "desktop")
            && let Ok(rel) = p.strip_prefix(base)
        {
            let id = rel.to_string_lossy().replace('/', "-");
            out.push((id, p));
        }
    }
}

fn load_db() -> AppDb {
    let locales = locale_keys();
    let desktops = current_desktops();
    let mut db = AppDb::default();
    let mut seen: HashSet<String> = HashSet::new();
    let dirs = data_dirs();
    for d in &dirs {
        let apps = d.join("applications");
        let mut files = Vec::new();
        collect_desktop_files(&apps, &apps, 0, &mut files);
        for (id, file) in files {
            if !seen.insert(id.clone()) {
                continue; // shadowed by a higher-precedence dir
            }
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            if let Some(Ok(e)) = parse_entry(&id, &file, &text, &locales, &desktops) {
                db.by_id.insert(id, db.entries.len());
                db.entries.push(e);
            }
        }
    }
    // shared-mime-info: subclasses and aliases (higher precedence dirs first)
    for d in &dirs {
        if let Ok(t) = std::fs::read_to_string(d.join("mime/subclasses")) {
            for line in t.lines() {
                if let Some((c, p)) = line.split_once(' ') {
                    let v = db.subclasses.entry(c.to_string()).or_default();
                    if !v.iter().any(|x| x == p) {
                        v.push(p.to_string());
                    }
                }
            }
        }
        if let Ok(t) = std::fs::read_to_string(d.join("mime/aliases")) {
            for line in t.lines() {
                if let Some((a, c)) = line.split_once(' ') {
                    db.aliases
                        .entry(a.to_string())
                        .or_insert_with(|| c.to_string());
                }
            }
        }
    }
    db.mimeapps = load_mimeapps(&dirs, &desktops);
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

fn load_mimeapps(data_dirs: &[PathBuf], desktops: &[String]) -> MimeApps {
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
    let mut ma = MimeApps::default();
    for f in files {
        let Ok(text) = std::fs::read_to_string(&f) else {
            continue;
        };
        for (mime, v) in parse_group(&text, "Default Applications") {
            let list = ma.defaults.entry(mime).or_default();
            for id in parse_list(&v) {
                if !list.contains(&id) {
                    list.push(id);
                }
            }
        }
        let removed_here = parse_group(&text, "Removed Associations");
        for (mime, v) in &removed_here {
            ma.removed
                .entry(mime.clone())
                .or_default()
                .extend(parse_list(v));
        }
        for (mime, v) in parse_group(&text, "Added Associations") {
            let removed = ma.removed.get(&mime).cloned().unwrap_or_default();
            let list = ma.added.entry(mime).or_default();
            for id in parse_list(&v) {
                if !removed.contains(&id) && !list.contains(&id) {
                    list.push(id);
                }
            }
        }
    }
    ma
}

/// MIME type plus its ancestors (aliases resolved; text/* → text/plain).
fn mime_chain(db: &AppDb, mime: &str) -> Vec<String> {
    let canon = db
        .aliases
        .get(mime)
        .cloned()
        .unwrap_or_else(|| mime.to_string());
    let mut out = vec![canon.clone()];
    if canon != mime {
        out.push(mime.to_string());
    }
    let mut i = 0;
    while i < out.len() && out.len() < 32 {
        let m = out[i].clone();
        if let Some(ps) = db.subclasses.get(&m) {
            for p in ps {
                let p = db.aliases.get(p).cloned().unwrap_or_else(|| p.clone());
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
        i += 1;
    }
    if canon.starts_with("text/") && !out.iter().any(|m| m == "text/plain") {
        out.push("text/plain".into());
    }
    out
}

fn xdg_mime_default(mime: &str) -> Option<String> {
    if let Some(v) = lock(&XDG_DEFAULTS).get(mime) {
        return v.clone();
    }
    let v = run_capture(
        "xdg-mime",
        &["query", "default", mime],
        Duration::from_millis(500),
    )
    .filter(|s| s.ends_with(".desktop"));
    lock(&XDG_DEFAULTS).insert(mime.to_string(), v.clone());
    v
}

fn compute_apps_for_mime(db: &AppDb, mime: &str) -> Vec<DesktopApp> {
    let chain = mime_chain(db, mime);
    let installed = |id: &str| db.by_id.get(id).map(|&i| &db.entries[i]);
    let removed = |m: &str, id: &str| db.mimeapps.removed.get(m).is_some_and(|s| s.contains(id));

    let mut default: Option<&AppEntry> = None;
    for m in &chain {
        if let Some(ids) = db.mimeapps.defaults.get(m)
            && let Some(e) = ids.iter().find_map(|id| installed(id))
        {
            default = Some(e);
            break;
        }
    }
    if default.is_none() {
        default = xdg_mime_default(mime).and_then(|id| installed(&id));
    }

    let mut out: Vec<DesktopApp> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    if let Some(e) = default {
        seen.insert(e.id.clone());
        out.push(e.to_app(true));
    }
    for m in &chain {
        if let Some(ids) = db.mimeapps.added.get(m) {
            for id in ids {
                if let Some(e) = installed(id)
                    && seen.insert(e.id.clone())
                {
                    out.push(e.to_app(false));
                }
            }
        }
        let mut group: Vec<&AppEntry> = db
            .entries
            .iter()
            .filter(|e| {
                !e.no_display
                    && e.mime_types.iter().any(|t| t == m)
                    && !removed(m, &e.id)
                    && !seen.contains(&e.id)
            })
            .collect();
        group.sort_by_key(|a| a.name.to_lowercase());
        for e in group {
            seen.insert(e.id.clone());
            out.push(e.to_app(false));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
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
        assert_eq!(r, vec![s(&["app", "--new", "/tmp/a b.txt", "/tmp/c.txt"])]);
        // %f: one process per file
        let r = expand_exec("app %f", &files, "App", None, None).unwrap();
        assert_eq!(
            r,
            vec![s(&["app", "/tmp/a b.txt"]), s(&["app", "/tmp/c.txt"])]
        );
        // %U: URIs
        let r = expand_exec("app %U", &files, "App", None, None).unwrap();
        assert_eq!(
            r,
            vec![s(&["app", "file:///tmp/a%20b.txt", "file:///tmp/c.txt"])]
        );
        // %u with no files: code removed
        let r = expand_exec("app %u", &[], "App", None, None).unwrap();
        assert_eq!(r, vec![s(&["app"])]);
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
            vec![s(&[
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
        assert_eq!(r, vec![s(&["app"])]);
        // embedded %f
        let r = expand_exec("app --file=%f", &files[1..], "App", None, None).unwrap();
        assert_eq!(r, vec![s(&["app", "--file=/tmp/c.txt"])]);
        // no field codes: files appended, one per process
        let r = expand_exec("app", &files, "App", None, None).unwrap();
        assert_eq!(
            r,
            vec![s(&["app", "/tmp/a b.txt"]), s(&["app", "/tmp/c.txt"])]
        );
        assert!(expand_exec("", &files, "App", None, None).is_err());
    }

    /// File names that would break out of naive shell splicing.
    fn nasty_files() -> Vec<PathBuf> {
        [
            "/tmp/it's here.txt",
            "/tmp/say \"hi\".txt",
            "/tmp/a; touch /tmp/cockpit-pwned; .txt",
            "/tmp/$(touch /tmp/cockpit-pwned).txt",
            "/tmp/`touch /tmp/cockpit-pwned`.txt",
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
                vec![vec![
                    "sh".to_string(),
                    "-c".into(),
                    r#"printf '<%s>' "$1""#.into(),
                    "sh".into(),
                    p.clone()
                ]]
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
            assert_eq!(r[0], s(&["bash", "-lc", r#"echo "file: $1""#, "bash", &p]));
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
                vec![s(&[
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
            assert_eq!(r[0], s(&["sh", "/opt/run.sh", &p]));
            for argv in expand_exec(r#"sh -c "printf '<%%s>' %f""#, fs, "App", None, None).unwrap()
            {
                assert!(
                    argv.iter().filter(|a| a.contains(&p)).all(|a| a == &p),
                    "name spliced: {argv:?}"
                );
            }
        }
        assert!(!Path::new("/tmp/cockpit-pwned").exists());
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
            s(&[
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
            s(&["sh", "-c", "echo My App"])
        );
        // non-shell programs keep embedded codes (nothing interprets them)
        let r = expand_exec("app --file=%f", &f, "App", None, None).unwrap();
        assert_eq!(r[0], s(&["app", "--file=/tmp/x';rm -rf ~;'.txt"]));
    }

    #[test]
    fn terminal_template_dir() {
        let dir = Path::new("/tmp/we'ird $(dir); `x`");
        let d = dir.to_string_lossy().into_owned();
        assert_eq!(
            terminal_template_argv("kitty --directory {dir}", dir).unwrap(),
            s(&["kitty", "--directory", &d])
        );
        // embedded: replaced by "." (the terminal starts in `dir`)
        assert_eq!(
            terminal_template_argv("foot --working-directory={dir}", dir).unwrap(),
            s(&["foot", "--working-directory=."])
        );
        assert_eq!(
            terminal_template_argv(r#"sh -c "cd {dir} && exec xterm""#, dir).unwrap(),
            s(&["sh", "-c", "cd . && exec xterm"])
        );
        // a whole-argument {dir} as a shell script is not substituted either
        assert_eq!(
            terminal_template_argv("sh -c {dir}", dir).unwrap(),
            s(&["sh", "-c", "."])
        );
        assert_eq!(terminal_template_argv("xterm", dir).unwrap(), s(&["xterm"]));
    }

    #[test]
    fn special_files_are_not_opened() {
        let d = std::env::temp_dir().join(format!("cockpit-fifo-{}", std::process::id()));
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
        let tryexec = "[Desktop Entry]\nType=Application\nName=T\nExec=t\nTryExec=/nonexistent/cockpit-test-binary\n";
        assert!(matches!(
            parse_entry("t.desktop", Path::new("/t"), tryexec, &[], &[]),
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
        assert_eq!(c, s(&["text/markdown", "text/x-markdown", "text/plain"]));
    }

    #[test]
    fn apps_order_default_first() {
        let mk = |id: &str, name: &str, mimes: &[&str]| AppEntry {
            id: id.into(),
            name: name.into(),
            exec: "x %f".into(),
            icon: None,
            terminal: false,
            no_display: false,
            mime_types: s(mimes),
            file: PathBuf::new(),
            path: None,
        };
        let mut db = AppDb {
            entries: vec![
                mk("b.desktop", "Bravo", &["text/plain"]),
                mk("a.desktop", "Alpha", &["text/plain"]),
                mk("r.desktop", "Rusty", &["text/x-rust"]),
            ],
            ..Default::default()
        };
        for (i, e) in db.entries.iter().enumerate() {
            db.by_id.insert(e.id.clone(), i);
        }
        db.mimeapps
            .defaults
            .insert("text/plain".into(), s(&["missing.desktop", "b.desktop"]));
        let apps = compute_apps_for_mime(&db, "text/x-rust");
        let ids: Vec<_> = apps.iter().map(|a| (a.id.as_str(), a.is_default)).collect();
        assert_eq!(
            ids,
            vec![
                ("b.desktop", true),
                ("r.desktop", false),
                ("a.desktop", false)
            ]
        );
    }

    #[test]
    fn executable_appimage_runs_directly_with_literal_path_and_parent_cwd() {
        let dir = std::env::temp_dir().join(format!("cockpit-appimage-{}", std::process::id()));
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
        let id = file_id(&app).unwrap();
        assert_eq!(
            open_default(&app, &approved),
            Ok(Some(Ask::EnableAndRun(id)))
        );
        enable_and_run(&app, id).unwrap();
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
        let id = file_id(&app).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&app, "#!/bin/sh\ntouch rewritten\n").unwrap();
        assert!(enable_and_run(&app, id).unwrap_err().contains("changed"));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!dir.join("rewritten").exists());
        // a file swapped in after the prompt is not run
        let other = dir.join("other");
        std::fs::write(&other, "#!/bin/sh\ntouch swapped\n").unwrap();
        std::fs::rename(&other, &app).unwrap();
        assert!(enable_and_run(&app, id).unwrap_err().contains("changed"));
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
        // Not approved yet: nothing runs, the caller gets the stamp to ask about.
        let Ok(Some(Ask::Run(stamp))) = open_default(&app, &approved) else {
            panic!("not asked");
        };
        std::thread::sleep(Duration::from_millis(200));
        assert!(!dir.join("launched").exists());
        approved.approve(stamp);
        assert_eq!(open_default(&app, &approved).unwrap(), None);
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
        let dir = std::env::temp_dir().join(format!("cockpit-programs-{}", std::process::id()));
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
    fn program_approval_is_per_file_identity() {
        let dir = std::env::temp_dir().join(format!("cockpit-approve-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = dir.join("tool.AppImage");
        std::fs::write(&app, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut approved = ApprovedPrograms::default();
        let stamp = ProgramStamp::of(&app).unwrap();
        assert!(!approved.contains(&stamp));
        approved.approve(stamp.clone());
        approved.approve(stamp.clone());
        assert!(approved.contains(&ProgramStamp::of(&app).unwrap()));
        assert_eq!(approved.0.len(), 1);
        // Survives a save/load round trip.
        let json = serde_json::to_string(&approved).unwrap();
        assert_eq!(
            serde_json::from_str::<ApprovedPrograms>(&json).unwrap(),
            approved
        );

        // A path that JSON can't hold counts until Cockpit is closed; the others are still saved.
        let mut odd = approved.clone();
        let stamp = ProgramStamp {
            path: dir.join(OsStr::from_bytes(b"caf\xe9.AppImage")),
            ..stamp
        };
        odd.approve(stamp.clone());
        assert!(odd.contains(&stamp));
        assert_eq!(serde_json::to_string(&odd).unwrap(), json);

        // Modified in place (ctime changes), or replaced by another file at the same path: ask again.
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&app, "#!/bin/sh\necho changed\n").unwrap();
        assert!(!approved.contains(&ProgramStamp::of(&app).unwrap()));
        let other = dir.join("other");
        std::fs::write(&other, "#!/bin/sh\n").unwrap();
        std::fs::rename(&other, &app).unwrap();
        assert!(!approved.contains(&ProgramStamp::of(&app).unwrap()));
        // Re-approving replaces the stale entry for that path.
        approved.approve(ProgramStamp::of(&app).unwrap());
        assert_eq!(approved.0.len(), 1);
        assert!(ProgramStamp::of(&dir.join("missing")).is_none());

        // Bounded, dropping the oldest approvals first.
        for i in 0..MAX_APPROVED + 10 {
            approved.approve(ProgramStamp {
                path: format!("/x/{i}").into(),
                dev: 0,
                ino: i as u64,
                ctime: 0,
                ctime_nsec: 0,
            });
        }
        assert_eq!(approved.0.len(), MAX_APPROVED);
        assert_eq!(approved.0[0].path, Path::new("/x/10"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn program_approvals_merge_across_windows() {
        let s = |i: u64| ProgramStamp {
            path: format!("/x/{i}").into(),
            dev: 0,
            ino: i,
            ctime: 0,
            ctime_nsec: 0,
        };
        let base = ApprovedPrograms(vec![s(1), s(2)]);
        let mut ours = base.clone();
        ours.approve(s(3));
        let mut theirs = base.clone();
        theirs.approve(s(4));
        theirs.0.retain(|p| p.ino != 1);
        let merged = ApprovedPrograms::merge(&base, &ours, &theirs);
        // Both windows' approvals survive; one dropped on disk stays dropped.
        assert_eq!(merged.0, vec![s(2), s(4), s(3)]);
        let big = ApprovedPrograms((0..MAX_APPROVED as u64).map(s).collect());
        let mut more = big.clone();
        more.approve(s(9999));
        assert_eq!(
            ApprovedPrograms::merge(&ApprovedPrograms::default(), &more, &big)
                .0
                .len(),
            MAX_APPROVED
        );
    }

    #[test]
    fn mime_detection() {
        let d = std::env::temp_dir().join(format!("cockpit-mime-{}", std::process::id()));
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
        assert_eq!(t.exec_argv(&s(&["htop"])), s(&["kitty", "--", "htop"]));
        assert_eq!(
            t.open_argv(Path::new("/tmp")),
            s(&["kitty", "--directory", "/tmp"])
        );
        let g = Terminal {
            base: s(&["xterm"]),
            kind: term_kind("/usr/bin/xterm"),
        };
        assert_eq!(
            g.exec_argv(&s(&["vim", "f"])),
            s(&["xterm", "-e", "vim", "f"])
        );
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
