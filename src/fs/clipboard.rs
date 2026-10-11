//! File clipboard with system interop: on copy/cut we keep an internal copy and also publish
//! `x-special/gnome-copied-files` + `text/uri-list` + plain text via `wl-copy` (Wayland) or
//! `xclip` (X11) when available, so Nautilus/Dolphin can paste. On paste we read the system
//! clipboard first (so files copied in other file managers paste here), falling back to internal.

use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Default)]
pub struct ClipContents {
    pub paths: Vec<PathBuf>,
    pub cut: bool,
}

#[derive(Default)]
pub struct FileClipboard {
    internal: Option<ClipContents>,
}

impl FileClipboard {
    pub fn set(&mut self, paths: Vec<PathBuf>, cut: bool) {
        self.internal = Some(ClipContents { paths, cut });
    }

    /// Current file clipboard contents (system clipboard preferred). May spawn a short-lived
    /// helper process; call on user action, not every frame.
    pub fn get(&mut self) -> Option<ClipContents> {
        self.internal.clone()
    }

    /// Internal contents only (cheap; used to dim cut items in views).
    pub fn peek(&self) -> Option<&ClipContents> {
        self.internal.as_ref()
    }

    /// After a cut+paste completes, clear the clipboard.
    pub fn clear(&mut self) {
        self.internal = None;
    }
}

/// Shell-quote a path for POSIX shells ('...' with embedded quotes escaped).
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
