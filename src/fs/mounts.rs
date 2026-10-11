//! Drives and well-known places for Quick Access / GoTo.

use crate::model::Mount;
use std::path::PathBuf;

/// Real mounted filesystems (from /proc/self/mountinfo), excluding pseudo filesystems
/// (proc, sysfs, cgroup, tmpfs except /tmp?, overlay internals, snaps, etc.), with statvfs usage.
pub fn list_mounts() -> Vec<Mount> {
    Vec::new()
}

/// XDG user directories in display order: Home, Desktop, Documents, Downloads, Music,
/// Pictures, Videos, Templates, Public — only those that exist. Parses ~/.config/user-dirs.dirs.
pub fn user_places() -> Vec<(String, PathBuf)> {
    Vec::new()
}

/// The XDG templates directory (XDG_TEMPLATES_DIR, default ~/Templates), even if missing.
pub fn templates_dir() -> PathBuf {
    dirs::template_dir().unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join("Templates"))
}

/// Unmount/eject a removable mount (udisksctl / gio mount -e). Runs synchronously.
pub fn eject(mount: &Mount) -> Result<(), String> {
    let _ = mount;
    Err("not implemented".into())
}
