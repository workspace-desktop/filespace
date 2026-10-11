//! Launching: default apps, "Open With" (freedesktop .desktop entries + mimeinfo), terminals.

use std::path::{Path, PathBuf};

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
    let _ = path;
    "application/octet-stream".into()
}

/// Open with the default application (xdg-open / gio open). Never blocks the UI.
pub fn open_default(path: &Path) -> Result<(), String> {
    let _ = path;
    Err("not implemented".into())
}

/// Applications that declare support for `mime` (default first), from XDG_DATA_DIRS/applications.
pub fn apps_for_mime(mime: &str) -> Vec<DesktopApp> {
    let _ = mime;
    Vec::new()
}

/// All visible applications (for "Other application…").
pub fn all_apps() -> Vec<DesktopApp> {
    Vec::new()
}

/// Launch a desktop app id with files (expands %f %F %u %U %i %c %k).
pub fn launch_app(desktop_id: &str, files: &[PathBuf]) -> Result<(), String> {
    let _ = (desktop_id, files);
    Err("not implemented".into())
}

/// Open a terminal in `dir`. `configured` is the user's command template ("" = auto-detect;
/// `{dir}` placeholder). Auto-detect order: $TERMINAL, xdg-terminal-exec, kitty, alacritty,
/// foot, wezterm, ghostty, gnome-terminal, konsole, xfce4-terminal, xterm.
pub fn open_terminal(dir: &Path, configured: &str) -> Result<(), String> {
    let _ = (dir, configured);
    Err("not implemented".into())
}

/// Start a new Cockpit process showing `dir`.
pub fn new_window(dir: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    std::process::Command::new(exe).arg(dir).spawn().map(|_| ()).map_err(|e| e.to_string())
}

/// Is the file executable (and not a directory)?
pub fn is_executable(path: &Path) -> bool {
    let _ = path;
    false
}
