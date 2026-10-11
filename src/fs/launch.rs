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

/// MIME type for a path: "inode/directory" for folders, otherwise by extension (mime_guess),
/// falling back to "application/octet-stream" (or "text/plain" if the head is valid UTF-8).
pub fn mime_of(path: &Path) -> String {
    match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => return "inode/directory".into(),
        _ => {}
    }
    if let Some(m) = mime_guess::from_path(path).first_raw() {
        return m.to_string();
    }
    if sniff_text(path) { "text/plain".into() } else { "application/octet-stream".into() }
}

/// Is the head of the file valid UTF-8 without NUL bytes?
fn sniff_text(path: &Path) -> bool {
    let Ok(f) = std::fs::File::open(path) else { return false };
    let mut buf = Vec::with_capacity(4096);
    if f.take(4096).read_to_end(&mut buf).is_err() {
        return false;
    }
    if buf.contains(&0) {
        return false;
    }
    match std::str::from_utf8(&buf) {
        Ok(_) => true,
        // a multi-byte sequence cut off by the 4 KiB window is fine
        Err(e) => e.error_len().is_none(),
    }
}

/// Open with the default application (xdg-open / gio open). Never blocks the UI.
pub fn open_default(path: &Path) -> Result<(), String> {
    let p = path.to_string_lossy().into_owned();
    match spawn_detached(&["xdg-open".to_string(), p.clone()], None) {
        Ok(()) => Ok(()),
        Err(e1) => spawn_detached(&["gio".to_string(), "open".to_string(), p], None).map_err(|e2| format!("{e1}; {e2}")),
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
    let entry = db.entries.iter().find(|e| e.id == desktop_id).ok_or_else(|| format!("Application {desktop_id} not found"))?;
    let invocations = expand_exec(&entry.exec, files, &entry.name, entry.icon.as_deref(), Some(&entry.file))?;
    let cwd = entry.path.as_deref().filter(|p| p.is_dir());
    let term = if entry.terminal { Some(detect_terminal().ok_or("No terminal emulator found")?) } else { None };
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
    let d = dir.to_string_lossy();
    let argv = if !configured.trim().is_empty() {
        let toks = split_command(configured)?;
        toks.into_iter().map(|t| t.replace("{dir}", &d)).collect::<Vec<_>>()
    } else {
        detect_terminal().ok_or("No terminal emulator found (set one in Options)")?.open_argv(dir)
    };
    if argv.is_empty() {
        return Err("Empty terminal command".into());
    }
    spawn_detached(&argv, Some(dir))
}

/// Start a new Cockpit process showing `dir`.
pub fn new_window(dir: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    std::process::Command::new(exe).arg(dir).spawn().map(|_| ()).map_err(|e| e.to_string())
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
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }
    let mut child = cmd.spawn().map_err(|e| format!("{prog}: {e}"))?;
    let _ = std::thread::Builder::new().name("reaper".into()).stack_size(64 * 1024).spawn(move || {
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
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| is_executable(p))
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
    match Path::new(prog).file_name().and_then(|n| n.to_str()).unwrap_or(prog) {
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
            TermKind::Ghostty | TermKind::GnomeTerminal | TermKind::Xfce4 => v.push(format!("--working-directory={d}")),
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
            TermKind::Alacritty | TermKind::Ghostty | TermKind::Konsole | TermKind::Generic => v.push("-e".into()),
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
            && find_in_path(prog).is_some() {
                return Some(Terminal { kind: term_kind(prog), base });
            }
    }
    TERMINALS
        .iter()
        .find(|t| find_in_path(t).is_some())
        .map(|t| Terminal { base: vec![t.to_string()], kind: term_kind(t) })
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

/// Expand an Exec value into one argv per process to start.
/// `%f`/`%u` → one process per file; `%F`/`%U` → one process with all files;
/// `%i` → `--icon <icon>`; `%c` → name; `%k` → desktop file path; `%%` → `%`.
/// Deprecated codes are dropped. With no file field code, files are appended (one process per file).
pub fn expand_exec(exec: &str, files: &[PathBuf], name: &str, icon: Option<&str>, desktop_file: Option<&Path>) -> Result<Vec<Vec<String>>, String> {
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
    let groups: Vec<&[PathBuf]> = if has_list || files.is_empty() { vec![files] } else { files.chunks(1).collect() };
    let as_path = |p: &PathBuf| p.to_string_lossy().into_owned();
    let as_uri = |p: &PathBuf| crate::fs::clipboard::path_to_uri(p);
    let kpath = desktop_file.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();

    let mut out = Vec::new();
    for group in groups {
        let mut argv: Vec<String> = Vec::new();
        for tok in &tokens {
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
                                    'f' | 'F' => s.push_str(&group.iter().map(as_path).collect::<Vec<_>>().join(" ")),
                                    'u' | 'U' => s.push_str(&group.iter().map(as_uri).collect::<Vec<_>>().join(" ")),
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
        DesktopApp { id: self.id.clone(), name: self.name.clone(), exec: self.exec.clone(), icon: self.icon.clone(), terminal: self.terminal, is_default }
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
static FOR_MIME: std::sync::LazyLock<Mutex<HashMap<String, Vec<DesktopApp>>>> = std::sync::LazyLock::new(Default::default);
static XDG_DEFAULTS: std::sync::LazyLock<Mutex<HashMap<String, Option<String>>>> = std::sync::LazyLock::new(Default::default);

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
    std::env::var_os(var).filter(|v| !v.is_empty()).map(PathBuf::from).filter(|p| p.is_absolute())
}

fn env_paths(var: &str, default: &str) -> Vec<PathBuf> {
    let v = std::env::var(var).ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| default.to_string());
    v.split(':').filter(|s| !s.is_empty()).map(PathBuf::from).filter(|p| p.is_absolute()).collect()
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
    std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().split(':').filter(|s| !s.is_empty()).map(|s| s.to_string()).collect()
}

fn locale_keys() -> Vec<String> {
    let raw = ["LC_ALL", "LC_MESSAGES", "LANG"].iter().find_map(|v| std::env::var(v).ok().filter(|s| !s.is_empty())).unwrap_or_default();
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
            map.entry(k.trim().to_string()).or_insert_with(|| v.trim().to_string());
        }
    }
    map
}

fn parse_list(v: &str) -> Vec<String> {
    v.split(';').map(|s| s.trim()).filter(|s| !s.is_empty()).map(|s| s.to_string()).collect()
}

/// Parse a desktop file into an entry. `None` when not a launchable application;
/// `Some(Err(()))` when it exists but must hide entries of the same id (Hidden / TryExec fail).
fn parse_entry(id: &str, file: &Path, text: &str, locales: &[String], desktops: &[String]) -> Option<Result<AppEntry, ()>> {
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
    if let Some(te) = g.get("TryExec").map(|s| unescape_value(s)).filter(|s| !s.is_empty())
        && find_in_path(&te).is_none() {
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
        if !only.iter().any(|d| desktops.iter().any(|c| c.eq_ignore_ascii_case(d))) {
            no_display = true;
        }
    }
    if let Some(not) = g.get("NotShowIn")
        && parse_list(not).iter().any(|d| desktops.iter().any(|c| c.eq_ignore_ascii_case(d))) {
            no_display = true;
        }
    Some(Ok(AppEntry {
        id: id.to_string(),
        name,
        exec,
        icon: g.get("Icon").map(|s| unescape_value(s)).filter(|s| !s.is_empty()),
        terminal: is_true("Terminal"),
        no_display,
        mime_types: g.get("MimeType").map(|s| parse_list(s)).unwrap_or_default(),
        file: file.to_path_buf(),
        path: g.get("Path").map(|s| unescape_value(s)).filter(|s| !s.is_empty()).map(PathBuf::from),
    }))
}

fn collect_desktop_files(base: &Path, dir: &Path, depth: usize, out: &mut Vec<(String, PathBuf)>) {
    if depth > 6 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut items: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    items.sort();
    for p in items {
        if p.is_dir() {
            collect_desktop_files(base, &p, depth + 1, out);
        } else if p.extension().is_some_and(|e| e == "desktop")
            && let Ok(rel) = p.strip_prefix(base) {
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
            let Ok(text) = std::fs::read_to_string(&file) else { continue };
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
                    db.aliases.entry(a.to_string()).or_insert_with(|| c.to_string());
                }
            }
        }
    }
    db.mimeapps = load_mimeapps(&dirs, &desktops);
    let mut all: Vec<DesktopApp> = db.entries.iter().filter(|e| !e.no_display).map(|e| e.to_app(false)).collect();
    all.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.id.cmp(&b.id)));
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
        let Ok(text) = std::fs::read_to_string(&f) else { continue };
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
            ma.removed.entry(mime.clone()).or_default().extend(parse_list(v));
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
    let canon = db.aliases.get(mime).cloned().unwrap_or_else(|| mime.to_string());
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
    let v = run_capture("xdg-mime", &["query", "default", mime], Duration::from_millis(500)).filter(|s| s.ends_with(".desktop"));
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
            && let Some(e) = ids.iter().find_map(|id| installed(id)) {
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
                    && seen.insert(e.id.clone()) {
                        out.push(e.to_app(false));
                    }
            }
        }
        let mut group: Vec<&AppEntry> = db
            .entries
            .iter()
            .filter(|e| !e.no_display && e.mime_types.iter().any(|t| t == m) && !removed(m, &e.id) && !seen.contains(&e.id))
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

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn split_exec_quoting() {
        assert_eq!(split_exec("gedit %U").unwrap(), s(&["gedit", "%U"]));
        assert_eq!(split_exec(r#""/opt/My App/bin" --flag  %f"#).unwrap(), s(&["/opt/My App/bin", "--flag", "%f"]));
        assert_eq!(split_exec(r#"sh -c "echo \"hi\" \$HOME \\ \`x\`""#).unwrap(), s(&["sh", "-c", r#"echo "hi" $HOME \ `x`"#]));
        assert_eq!(split_exec(r#"a "" b"#).unwrap(), s(&["a", "", "b"]));
        assert_eq!(split_exec("a 'b c'").unwrap(), s(&["a", "b c"]));
        assert!(split_exec(r#"a "unterminated"#).is_err());
    }

    #[test]
    fn unescape_general() {
        assert_eq!(unescape_value(r"a\sb\\c\td"), "a b\\c\td");
        // general unescape happens before exec quoting: `\\"` in the file becomes `\"`
        let raw = r#"sh -c "echo \\"x\\"""#;
        assert_eq!(split_exec(&unescape_value(raw)).unwrap(), s(&["sh", "-c", r#"echo "x""#]));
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
        assert_eq!(r, vec![s(&["app", "/tmp/a b.txt"]), s(&["app", "/tmp/c.txt"])]);
        // %U: URIs
        let r = expand_exec("app %U", &files, "App", None, None).unwrap();
        assert_eq!(r, vec![s(&["app", "file:///tmp/a%20b.txt", "file:///tmp/c.txt"])]);
        // %u with no files: code removed
        let r = expand_exec("app %u", &[], "App", None, None).unwrap();
        assert_eq!(r, vec![s(&["app"])]);
        // %i, %c, %k, %%, deprecated codes
        let r = expand_exec("app %i --name=%c --k %k 100%% %d %F", &files[..1], "My App", Some("app-icon"), Some(&df)).unwrap();
        assert_eq!(
            r,
            vec![s(&["app", "--icon", "app-icon", "--name=My App", "--k", "/usr/share/applications/x.desktop", "100%", "/tmp/a b.txt"])]
        );
        // %i without icon is dropped
        let r = expand_exec("app %i", &[], "App", None, None).unwrap();
        assert_eq!(r, vec![s(&["app"])]);
        // embedded %f
        let r = expand_exec("app --file=%f", &files[1..], "App", None, None).unwrap();
        assert_eq!(r, vec![s(&["app", "--file=/tmp/c.txt"])]);
        // no field codes: files appended, one per process
        let r = expand_exec("app", &files, "App", None, None).unwrap();
        assert_eq!(r, vec![s(&["app", "/tmp/a b.txt"]), s(&["app", "/tmp/c.txt"])]);
        assert!(expand_exec("", &files, "App", None, None).is_err());
    }

    #[test]
    fn parse_desktop_entry() {
        let text = "[Desktop Entry]\nType=Application\nName=Editor\nName[de]=Bearbeiter\nExec=editor %F\nIcon=ed\nMimeType=text/plain;text/x-c;\nTerminal=false\n\n[Desktop Action new]\nName=Other\nExec=other\n";
        let e = parse_entry("ed.desktop", Path::new("/x/ed.desktop"), text, &s(&["de_DE", "de"]), &[]).unwrap().unwrap();
        assert_eq!(e.name, "Bearbeiter");
        assert_eq!(e.exec, "editor %F");
        assert_eq!(e.mime_types, s(&["text/plain", "text/x-c"]));
        assert!(!e.terminal && !e.no_display);
        let hidden = "[Desktop Entry]\nType=Application\nName=H\nExec=h\nHidden=true\n";
        assert!(matches!(parse_entry("h.desktop", Path::new("/h"), hidden, &[], &[]), Some(Err(()))));
        let tryexec = "[Desktop Entry]\nType=Application\nName=T\nExec=t\nTryExec=/nonexistent/cockpit-test-binary\n";
        assert!(matches!(parse_entry("t.desktop", Path::new("/t"), tryexec, &[], &[]), Some(Err(()))));
        let only = "[Desktop Entry]\nType=Application\nName=K\nExec=k\nOnlyShowIn=KDE;\n";
        let e = parse_entry("k.desktop", Path::new("/k"), only, &[], &s(&["GNOME"])).unwrap().unwrap();
        assert!(e.no_display);
    }

    #[test]
    fn mime_parents() {
        let mut db = AppDb::default();
        db.subclasses.insert("application/x-shellscript".into(), vec!["application/x-executable".into(), "text/plain".into()]);
        db.aliases.insert("text/x-markdown".into(), "text/markdown".into());
        let c = mime_chain(&db, "application/x-shellscript");
        assert_eq!(c, s(&["application/x-shellscript", "application/x-executable", "text/plain"]));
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
        let mut db = AppDb::default();
        db.entries = vec![mk("b.desktop", "Bravo", &["text/plain"]), mk("a.desktop", "Alpha", &["text/plain"]), mk("r.desktop", "Rusty", &["text/x-rust"])];
        for (i, e) in db.entries.iter().enumerate() {
            db.by_id.insert(e.id.clone(), i);
        }
        db.mimeapps.defaults.insert("text/plain".into(), s(&["missing.desktop", "b.desktop"]));
        let apps = compute_apps_for_mime(&db, "text/x-rust");
        let ids: Vec<_> = apps.iter().map(|a| (a.id.as_str(), a.is_default)).collect();
        assert_eq!(ids, vec![("b.desktop", true), ("r.desktop", false), ("a.desktop", false)]);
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
        let t = Terminal { base: s(&["kitty"]), kind: TermKind::Kitty };
        assert_eq!(t.exec_argv(&s(&["htop"])), s(&["kitty", "--", "htop"]));
        assert_eq!(t.open_argv(Path::new("/tmp")), s(&["kitty", "--directory", "/tmp"]));
        let g = Terminal { base: s(&["xterm"]), kind: term_kind("/usr/bin/xterm") };
        assert_eq!(g.exec_argv(&s(&["vim", "f"])), s(&["xterm", "-e", "vim", "f"]));
    }

    /// Manual check against the host's installed applications:
    /// `cargo test real_system -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_system_apps() {
        let t = std::time::Instant::now();
        let all = all_apps();
        println!("{} visible apps loaded in {:?}", all.len(), t.elapsed());
        for m in ["text/plain", "text/x-rust", "image/png", "inode/directory", "application/pdf"] {
            let apps = apps_for_mime(m);
            println!("{m}: {:?}", apps.iter().map(|a| (a.id.as_str(), a.is_default)).take(6).collect::<Vec<_>>());
        }
    }
}
