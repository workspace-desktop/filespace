//! File clipboard with system interop: on copy/cut we keep an internal copy and also publish
//! `x-special/gnome-copied-files` via `wl-copy` (Wayland) or `xclip` (X11) when available, so
//! Nautilus/Dolphin/Nemo can paste. On paste we read the system clipboard first (so files
//! copied in other file managers paste here), falling back to internal.
//!
//! Items copied in root tabs are not offered to other apps: we publish only a random token
//! under a Cockpit-only type ([`ROOT_TOKEN`]), and paste reads them as root only while the
//! system clipboard still holds that token. File lists are public: anyone can offer the same
//! paths, so their contents can't tell whether they are ours. A token another app copies
//! back only brings back our own last root items, never other paths or another mode.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Default)]
pub struct ClipContents {
    pub paths: Vec<PathBuf>,
    pub cut: bool,
}

pub const GNOME_COPIED_FILES: &str = "x-special/gnome-copied-files";
pub const URI_LIST: &str = "text/uri-list";
/// Type of the token published for items copied in root tabs.
pub const ROOT_TOKEN: &str = "application/x-cockpit-root-clipboard";
const TOOL_TIMEOUT: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    Wayland,
    X11,
}

fn backend() -> Option<Backend> {
    if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()) {
        Some(Backend::Wayland)
    } else if std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()) {
        Some(Backend::X11)
    } else {
        None
    }
}

#[derive(Default)]
pub struct FileClipboard {
    internal: Option<ClipContents>,
    /// Bumped on every set/clear so a finished cut-paste only clears the contents it used.
    generation: u64,
    /// What we last offered on the system clipboard (to recognise our own data on paste).
    published: Option<ClipContents>,
    /// Set with `set_private`: never ours by contents.
    private: bool,
    /// The token published instead of private contents.
    token: Option<String>,
    /// Our clipboard server for the token still runs, i.e. no other client has taken the
    /// clipboard since: the token alone can be read and replayed by anyone.
    serving: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

impl FileClipboard {
    pub fn set(&mut self, paths: Vec<PathBuf>, cut: bool) {
        self.generation += 1;
        let c = ClipContents { paths, cut };
        (self.private, self.token, self.serving) = (false, None, None);
        self.published = publish(GNOME_COPIED_FILES, encode_gnome_copied_files(&c)).then(|| c.clone());
        self.internal = Some(c);
    }

    /// Like `set`, but other apps get only a random token, so the contents count as ours (and
    /// a root tab's paste reads them as root) only while the system clipboard holds it.
    pub fn set_private(&mut self, paths: Vec<PathBuf>, cut: bool) {
        self.generation += 1;
        (self.private, self.published) = (true, None);
        let t = random_token();
        self.serving = serve(ROOT_TOKEN, t.clone());
        self.token = self.serving.is_some().then_some(t);
        self.internal = Some(ClipContents { paths, cut });
    }

    /// Current file clipboard contents (system clipboard preferred), and whether they are
    /// exactly what we set at the current `generation` (false for anything another app put
    /// there). May spawn a short-lived helper process (bounded by a 300 ms timeout); call on
    /// user action, not every frame.
    pub fn get(&mut self) -> Option<(ClipContents, bool)> {
        self.resolve(read_system_state())
    }

    fn resolve(&mut self, sys: SystemClip) -> Option<(ClipContents, bool)> {
        let own = |c: Option<ClipContents>| c.map(|c| (c, true));
        match sys {
            // the token must match and our server must still own the clipboard (a replayed
            // token comes from whoever took it over, which ended our server)
            SystemClip::Token(t) if self.token.as_ref() == Some(&t) && self.serving.as_ref().is_some_and(|s| s.load(std::sync::atomic::Ordering::Acquire)) => {
                own(self.internal.clone())
            }
            // a token of an earlier copy (or another Cockpit's): nothing we can paste
            SystemClip::Token(_) => None,
            SystemClip::Files(sys) => {
                if !self.private && (self.published.as_ref() == Some(&sys) || self.internal.as_ref() == Some(&sys)) {
                    own(self.internal.clone())
                } else {
                    Some((sys, false))
                }
            }
            // Something else (text, an image…) was copied after our files: if we had put our
            // files on the system clipboard, they have been replaced — don't resurrect an old cut.
            SystemClip::Other if self.published.is_some() || self.token.is_some() => {
                self.internal = None;
                self.published = None;
                self.token = None;
                None
            }
            // root items need their token: a read that failed or stalled could hide another
            // app's clipboard, so fail closed (only without any clipboard are they ours)
            SystemClip::Unavailable if self.private => None,
            _ => own(self.internal.clone()),
        }
    }

    /// Changes whenever the contents are set or cleared.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Clear only if the clipboard still holds the contents of `generation`.
    pub fn clear_if(&mut self, generation: u64) {
        if self.generation == generation {
            self.clear();
        }
    }

    /// Internal contents only (cheap; used to dim cut items in views).
    pub fn peek(&self) -> Option<&ClipContents> {
        self.internal.as_ref()
    }

    /// After a cut+paste completes, clear the clipboard (also the system clipboard if it still
    /// holds what we published, so a second paste doesn't try to move vanished files).
    pub fn clear(&mut self) {
        self.generation += 1;
        self.internal = None;
        if let Some(p) = self.published.take() {
            std::thread::spawn(move || {
                if read_system().as_ref() == Some(&p) {
                    clear_system();
                }
            });
        }
        if let Some(t) = self.token.take() {
            std::thread::spawn(move || {
                if backend().and_then(|b| read_type(b, ROOT_TOKEN)).is_some_and(|s| s == t) {
                    clear_system();
                }
            });
        }
    }
}

/// Shell-quote a path for POSIX shells ('...' with embedded quotes escaped).
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

// ---------------------------------------------------------------------------------------------
// Encoding / decoding

fn is_uri_safe(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/' | b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'=' | b':' | b'@')
}

/// Percent-encode raw bytes (keeps unreserved chars, sub-delims, ':', '@' and '/').
pub fn percent_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len());
    for &b in bytes {
        if is_uri_safe(b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

/// Decode `%XX` escapes into raw bytes (invalid escapes are kept literally).
pub fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = |c: u8| (c as char).to_digit(16);
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

/// `file:///abs/path` with percent-encoding. Relative paths are made absolute.
pub fn path_to_uri(p: &Path) -> String {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    format!("file://{}", percent_encode(abs.as_os_str().as_bytes()))
}

/// Parse a `file://` URI (empty host or `localhost`) into a local path.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.trim().strip_prefix("file://")?;
    let path = if rest.starts_with('/') {
        rest
    } else {
        let slash = rest.find('/')?;
        let host = &rest[..slash];
        if !host.eq_ignore_ascii_case("localhost") {
            return None;
        }
        &rest[slash..]
    };
    // drop any query/fragment
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let bytes = percent_decode(path);
    if bytes.is_empty() || bytes.contains(&0) {
        return None;
    }
    Some(PathBuf::from(OsString::from_vec(bytes)))
}

/// `copy\nfile:///a\nfile:///b` (or `cut\n...`), no trailing newline.
pub fn encode_gnome_copied_files(c: &ClipContents) -> String {
    let mut s = String::from(if c.cut { "cut" } else { "copy" });
    for p in &c.paths {
        s.push('\n');
        s.push_str(&path_to_uri(p));
    }
    s
}

/// CRLF-separated URIs.
#[allow(dead_code)] // public helper; not wired into the UI yet
pub fn encode_uri_list(paths: &[PathBuf]) -> String {
    let mut s = String::new();
    for p in paths {
        s.push_str(&path_to_uri(p));
        s.push_str("\r\n");
    }
    s
}

/// Parse `x-special/gnome-copied-files` content. Also accepts the
/// `x-special/nautilus-clipboard\ncopy\n...` text/plain variant.
pub fn parse_gnome_copied_files(s: &str) -> Option<ClipContents> {
    let mut lines = s.lines().map(|l| l.trim_end_matches('\r')).filter(|l| !l.is_empty());
    let mut first = lines.next()?;
    if first == "x-special/nautilus-clipboard" {
        first = lines.next()?;
    }
    let cut = match first.trim() {
        "cut" => true,
        "copy" => false,
        _ => return None,
    };
    let paths: Vec<PathBuf> = lines.filter_map(uri_to_path).collect();
    Some(ClipContents { paths, cut })
}

/// Parse `text/uri-list` (comments skipped, non-file URIs ignored).
pub fn parse_uri_list(s: &str) -> Vec<PathBuf> {
    s.lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(uri_to_path)
        .collect()
}

// ---------------------------------------------------------------------------------------------
// System clipboard helpers

/// 128 random bits, hex.
fn random_token() -> String {
    let mut b = [0u8; 16];
    // SAFETY: valid buffer of the given length
    let n = unsafe { libc::getrandom(b.as_mut_ptr().cast(), b.len(), 0) };
    if n != b.len() as isize {
        // practically unreachable; still distinct per copy and not guessable by content
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        b = (t ^ (std::process::id() as u128) << 64).to_le_bytes();
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Serve `content` as `mime` from a helper kept in the foreground as our child; the flag is
/// true while it runs, which ends when another client takes the clipboard.
fn serve(mime: &str, content: String) -> Option<std::sync::Arc<std::sync::atomic::AtomicBool>> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let b = backend()?;
    let mut cmd = match b {
        Backend::Wayland => {
            let mut c = Command::new("wl-copy");
            c.args(["--foreground", "--type", mime]);
            c
        }
        Backend::X11 => {
            let mut c = Command::new("xclip");
            c.args(["-quiet", "-selection", "clipboard", "-t", mime, "-i"]);
            c
        }
    };
    cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let stdin = child.stdin.take();
    let alive = std::sync::Arc::new(AtomicBool::new(true));
    let flag = alive.clone();
    std::thread::spawn(move || {
        if let Some(mut si) = stdin {
            let _ = si.write_all(content.as_bytes());
        }
        let _ = child.wait();
        flag.store(false, Ordering::Release);
    });
    Some(alive)
}

/// Spawn a helper that serves `content` as `mime`; never waits on the UI thread.
fn publish(mime: &str, content: String) -> bool {
    let Some(b) = backend() else { return false };
    let mut cmd = match b {
        Backend::Wayland => {
            let mut c = Command::new("wl-copy");
            c.args(["--type", mime]);
            c
        }
        Backend::X11 => {
            let mut c = Command::new("xclip");
            c.args(["-selection", "clipboard", "-t", mime, "-i"]);
            c
        }
    };
    cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else { return false };
    let stdin = child.stdin.take();
    std::thread::spawn(move || {
        if let Some(mut si) = stdin {
            let _ = si.write_all(content.as_bytes());
        }
        // wl-copy/xclip fork a server and exit; reap to avoid a zombie.
        let _ = child.wait();
    });
    true
}

fn clear_system() {
    let r = match backend() {
        Some(Backend::Wayland) => Command::new("wl-copy").arg("--clear").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn(),
        Some(Backend::X11) => {
            let r = Command::new("xclip")
                .args(["-selection", "clipboard", "-i"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            // dropping the piped stdin gives xclip an empty selection
            r.map(|mut c| {
                c.stdin.take();
                c
            })
        }
        None => return,
    };
    if let Ok(mut c) = r {
        let _ = c.wait();
    }
}

/// Run a command and capture stdout, killing it after `timeout`. `None` if missing/failed.
fn run_capture(program: &str, args: &[&str], timeout: Duration) -> Option<Vec<u8>> {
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
        let mut buf = Vec::new();
        let _ = out.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    match rx.recv_timeout(timeout) {
        Ok(buf) => {
            let status = child.wait().ok()?;
            status.success().then_some(buf)
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    }
}

fn read_type(b: Backend, mime: &str) -> Option<String> {
    let bytes = match b {
        Backend::Wayland => run_capture("wl-paste", &["--no-newline", "--type", mime], TOOL_TIMEOUT)?,
        Backend::X11 => run_capture("xclip", &["-selection", "clipboard", "-o", "-t", mime], TOOL_TIMEOUT)?,
    };
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Read file contents from the system clipboard. `None` if no tool, no display, or no files.
enum SystemClip {
    /// No clipboard tool or display: nothing else can own the clipboard.
    NoTool,
    /// The tool failed or timed out (another app may own the clipboard).
    Unavailable,
    /// The clipboard holds something that is not a file list.
    Other,
    Files(ClipContents),
    /// A token of items copied in a root tab ([`ROOT_TOKEN`]).
    Token(String),
}

fn read_system_state() -> SystemClip {
    let Some(b) = backend() else { return SystemClip::NoTool };
    let types = match b {
        Backend::Wayland => run_capture("wl-paste", &["--list-types"], TOOL_TIMEOUT),
        Backend::X11 => run_capture("xclip", &["-selection", "clipboard", "-o", "-t", "TARGETS"], TOOL_TIMEOUT),
    };
    let Some(types) = types else { return SystemClip::Unavailable };
    let types = String::from_utf8_lossy(&types);
    if types.trim().is_empty() {
        // empty clipboard (e.g. owner exited): nothing replaced our data
        return SystemClip::Unavailable;
    }
    if types.lines().any(|l| l.trim() == ROOT_TOKEN) {
        return read_type(b, ROOT_TOKEN).map_or(SystemClip::Unavailable, SystemClip::Token);
    }
    match read_system() {
        Some(c) if !c.paths.is_empty() => SystemClip::Files(c),
        _ => SystemClip::Other,
    }
}

fn read_system() -> Option<ClipContents> {
    let b = backend()?;
    let types = match b {
        Backend::Wayland => run_capture("wl-paste", &["--list-types"], TOOL_TIMEOUT)?,
        Backend::X11 => run_capture("xclip", &["-selection", "clipboard", "-o", "-t", "TARGETS"], TOOL_TIMEOUT)?,
    };
    let types = String::from_utf8_lossy(&types);
    let has = |t: &str| types.lines().any(|l| l.trim() == t);
    if has(GNOME_COPIED_FILES)
        && let Some(c) = read_type(b, GNOME_COPIED_FILES).and_then(|s| parse_gnome_copied_files(&s)) {
            return Some(c);
        }
    if has(URI_LIST) {
        let paths = parse_uri_list(&read_type(b, URI_LIST)?);
        return (!paths.is_empty()).then_some(ClipContents { paths, cut: false });
    }
    for t in ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"] {
        if has(t) {
            let s = read_type(b, t)?;
            if s.starts_with("x-special/nautilus-clipboard") {
                return parse_gnome_copied_files(&s);
            }
            return None;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_roundtrip() {
        let p = PathBuf::from("/home/u/My Files/naïve #1%.txt");
        let u = path_to_uri(&p);
        assert_eq!(u, "file:///home/u/My%20Files/na%C3%AFve%20%231%25.txt");
        assert_eq!(uri_to_path(&u), Some(p));
        assert_eq!(uri_to_path("file://localhost/tmp/a%20b"), Some(PathBuf::from("/tmp/a b")));
        assert_eq!(uri_to_path("file://otherhost/tmp/a"), None);
        assert_eq!(uri_to_path("https://example.com/a"), None);
        assert_eq!(uri_to_path("file:///tmp/100%"), Some(PathBuf::from("/tmp/100%")));
    }

    #[test]
    fn non_utf8_roundtrip() {
        let p = PathBuf::from(OsString::from_vec(b"/tmp/\xff\xfe.bin".to_vec()));
        let u = path_to_uri(&p);
        assert_eq!(u, "file:///tmp/%FF%FE.bin");
        assert_eq!(uri_to_path(&u), Some(p));
    }

    #[test]
    fn gnome_format() {
        let c = ClipContents { paths: vec!["/a b".into(), "/c".into()], cut: true };
        let s = encode_gnome_copied_files(&c);
        assert_eq!(s, "cut\nfile:///a%20b\nfile:///c");
        assert_eq!(parse_gnome_copied_files(&s), Some(c.clone()));
        let c2 = ClipContents { cut: false, ..c };
        assert_eq!(encode_gnome_copied_files(&c2), "copy\nfile:///a%20b\nfile:///c");
        assert_eq!(parse_gnome_copied_files("copy\r\nfile:///x\r\n"), Some(ClipContents { paths: vec!["/x".into()], cut: false }));
        assert_eq!(
            parse_gnome_copied_files("x-special/nautilus-clipboard\ncut\nfile:///y\n"),
            Some(ClipContents { paths: vec!["/y".into()], cut: true })
        );
        assert_eq!(parse_gnome_copied_files("hello"), None);
    }

    #[test]
    fn uri_list_format() {
        let paths = vec![PathBuf::from("/a"), PathBuf::from("/b c")];
        let s = encode_uri_list(&paths);
        assert_eq!(s, "file:///a\r\nfile:///b%20c\r\n");
        assert_eq!(parse_uri_list(&s), paths);
        assert_eq!(parse_uri_list("# comment\nhttp://x/y\nfile:///z\n"), vec![PathBuf::from("/z")]);
    }

    #[test]
    fn only_our_own_contents_count_as_ours() {
        let mut cb = FileClipboard::default();
        let paths = vec![PathBuf::from("/etc/a")];
        cb.internal = Some(ClipContents { paths: paths.clone(), cut: false });
        cb.published = cb.internal.clone();
        let ours = Some((ClipContents { paths: paths.clone(), cut: false }, true));
        assert_eq!(cb.resolve(SystemClip::Files(ClipContents { paths: paths.clone(), cut: false })), ours);
        assert_eq!(cb.resolve(SystemClip::Unavailable), ours);
        // another app swapped our copy for a cut of the same paths: not ours
        let cut = ClipContents { paths, cut: true };
        assert_eq!(cb.resolve(SystemClip::Files(cut.clone())), Some((cut, false)));
    }

    #[test]
    fn private_contents_are_ours_only_with_their_token() {
        let mut cb = FileClipboard::default();
        let c = ClipContents { paths: vec![PathBuf::from("/etc/a")], cut: true };
        cb.internal = Some(c.clone());
        (cb.private, cb.token) = (true, Some("t1".into()));
        let serving = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        cb.serving = Some(serving.clone());
        assert_eq!(cb.resolve(SystemClip::Token("t1".into())), Some((c.clone(), true)));
        // another client took the clipboard (our server ended) and replays the token: not ours
        serving.store(false, std::sync::atomic::Ordering::Release);
        assert_eq!(cb.resolve(SystemClip::Token("t1".into())), None);
        serving.store(true, std::sync::atomic::Ordering::Release);
        // a failed or stalled read could hide another app's clipboard: not ours
        assert_eq!(cb.resolve(SystemClip::Unavailable), None);
        // no clipboard at all: nothing could have replaced it
        assert_eq!(cb.resolve(SystemClip::NoTool), Some((c.clone(), true)));
        // another app offering the very same paths and mode: theirs, not ours
        assert_eq!(cb.resolve(SystemClip::Files(c.clone())), Some((c.clone(), false)));
        assert_eq!(cb.resolve(SystemClip::Token("t0".into())), None);
        assert_eq!(cb.internal, Some(c.clone()));
        // replaced by text: gone
        assert_eq!(cb.resolve(SystemClip::Other), None);
        assert_eq!(cb.resolve(SystemClip::Token("t1".into())), None);
        assert_ne!(random_token(), random_token());
        assert_eq!(random_token().len(), 32);
        // the token could not be published: still never ours by contents
        cb.internal = Some(c.clone());
        (cb.private, cb.token) = (true, None);
        assert_eq!(cb.resolve(SystemClip::Files(c.clone())), Some((c.clone(), false)));
        assert_eq!(cb.resolve(SystemClip::Unavailable), None);
        assert_eq!(cb.resolve(SystemClip::NoTool), Some((c, true)));
    }

    #[test]
    fn shell_quoting() {
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }
}
