//! Drives and well-known places for Quick Access / GoTo.

use crate::model::Mount;
use crossbeam_channel::Receiver;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, Instant};

/// A drive that takes longer than this for one answer counts as gone.
pub(crate) const PATIENCE: Duration = Duration::from_millis(400);

/// After this long a path that didn't answer is asked again. Its drive may have been connected
/// anew, which an access that hangs on the old connection never notices.
pub(crate) const FORGIVEN: Duration = Duration::from_secs(10);

/// A path that a helper of [`look`] still waits for. To ask again would only leave another one
/// behind.
struct Silent {
    path: PathBuf,
    since: Instant,
    /// Gone as soon as the path has answered.
    waiting: Weak<()>,
}

static SILENT: Mutex<Vec<Silent>> = Mutex::new(Vec::new());

/// Look at `paths` one after the other for the UI thread, on a helper thread: a file access on a
/// network mount that is gone never returns. `Err` says which one doesn't answer. Many items on
/// a slow drive may take longer together.
pub fn look<T: Send + 'static>(
    paths: &[PathBuf],
    at: impl Fn(&Path) -> T + Send + 'static,
) -> Result<Vec<T>, String> {
    look_within(PATIENCE, paths, at)
}

/// [`look`] with this much patience for each of them.
pub fn look_within<T: Send + 'static>(
    patience: Duration,
    paths: &[PathBuf],
    at: impl Fn(&Path) -> T + Send + 'static,
) -> Result<Vec<T>, String> {
    let mut silent = SILENT.lock();
    silent.retain(|s| s.waiting.strong_count() > 0 && s.since.elapsed() < FORGIVEN);
    let known = paths.iter().find(|p| silent.iter().any(|s| s.path == **p));
    drop(silent);
    let gone = |path: &PathBuf| format!("{} is not responding", path.display());
    if let Some(path) = known {
        return Err(gone(path));
    }

    let unanswered: Vec<_> = paths.iter().map(|_| Arc::new(())).collect();
    let waiting: Vec<_> = unanswered.iter().map(Arc::downgrade).collect();
    let asked = paths.to_vec();
    let (tx, rx) = crossbeam_channel::unbounded();
    std::thread::spawn(move || {
        let mut asked = asked.iter().zip(unanswered);
        asked.all(|(path, _unanswered)| tx.send(at(path)).is_ok())
    });
    let answer = |(path, waiting): (&PathBuf, Weak<()>)| {
        rx.recv_timeout(patience).map_err(|_| {
            SILENT.lock().push(Silent {
                path: path.clone(),
                since: Instant::now(),
                waiting,
            });
            gone(path)
        })
    };
    paths.iter().zip(waiting).map(answer).collect()
}

/// Whether the drive that holds `path` answers. It is asked for its free space: the system never
/// remembers that for a network drive, and a disk that sleeps needn't wake up for it.
pub fn answers(path: &Path) -> Result<(), String> {
    look(&[path.to_path_buf()], statvfs).map(|_| ())
}

/// The answer to come from a thread of its own.
fn ask<T: Send + 'static>(path: &Path, at: fn(&Path) -> T) -> Receiver<T> {
    let (path, (tx, rx)) = (path.to_path_buf(), crossbeam_channel::bounded(1));
    std::thread::spawn(move || tx.send(at(&path)));
    rx
}

/// [`look`] at a few paths at once, each on a thread of its own. `None` if one doesn't answer.
pub fn look_each<T: Send + 'static>(paths: &[PathBuf], at: fn(&Path) -> T) -> Vec<Option<T>> {
    let asked: Vec<_> = paths.iter().map(|path| ask(path, at)).collect();
    let deadline = Instant::now() + PATIENCE;
    let answer = |rx: Receiver<T>| rx.recv_deadline(deadline).ok();
    asked.into_iter().map(answer).collect()
}

/// Total and free bytes.
type Space = Option<(u64, u64)>;

/// What a drive last said about its space, and the answer it still owes.
#[derive(Default)]
struct Drive {
    space: Space,
    asked: Option<Receiver<Space>>,
}

/// The space on each drive. One that is gone doesn't hold up the others, and isn't asked again
/// before it answers. What a slow one says counts from the next time on.
fn spaces(
    known: &mut HashMap<PathBuf, Drive>,
    drives: &[PathBuf],
    at: fn(&Path) -> Space,
) -> Vec<Space> {
    known.retain(|path, _| drives.contains(path));
    for path in drives {
        let drive = known.entry(path.clone()).or_default();
        drive.asked.get_or_insert_with(|| ask(path, at));
    }
    let deadline = Instant::now() + PATIENCE;
    let answer = |path| {
        let drive = known.get_mut(path)?;
        if let Ok(space) = drive.asked.as_ref()?.recv_deadline(deadline) {
            *drive = Drive { space, asked: None };
        }
        drive.space
    };
    drives.iter().map(answer).collect()
}

/// One parsed line of /proc/self/mountinfo.
#[derive(Clone, Debug, PartialEq)]
struct MountInfo {
    /// "major:minor"
    dev: String,
    /// Root of the mount within its filesystem (btrfs subvolume, bind source).
    root: String,
    mount_point: String,
    fs_type: String,
    source: String,
}

/// Real mounted filesystems (from /proc/self/mountinfo), excluding pseudo filesystems
/// (proc, sysfs, cgroup, tmpfs except /tmp?, overlay internals, snaps, etc.), with statvfs usage.
///
/// Policy: whitelisted filesystem types only; system paths (/proc, /sys, /dev, /run except
/// /run/media, /snap, /var/lib/docker, …) and paths with hidden components are dropped.
/// Mounts of the same device are shown once: "/" wins, then the mount of the filesystem root,
/// then the shortest mount point. Waits a moment for slow drives — call off the UI thread.
pub fn list_mounts() -> Vec<Mount> {
    static KNOWN: LazyLock<Mutex<HashMap<PathBuf, Drive>>> = LazyLock::new(Default::default);
    let Ok(text) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return Vec::new();
    };
    let mounts = select_mounts(parse_mountinfo(&text));
    let drives: Vec<_> = mounts.iter().map(|mi| (&mi.mount_point).into()).collect();
    let spaces = spaces(&mut KNOWN.lock(), &drives, statvfs);
    mounts
        .into_iter()
        .zip(spaces)
        .map(|(mi, space)| {
            let (total, free) = space.unwrap_or_default();
            let removable = is_removable(&mi);
            Mount {
                label: label_for(&mi.mount_point),
                mount_point: PathBuf::from(&mi.mount_point),
                device: mi.source.clone(),
                fs_type: mi.fs_type.clone(),
                total,
                free,
                removable,
            }
        })
        .collect()
}

/// The kind of the file system with the device number `dev`, such as "fuse.sshfs".
pub fn fs_type(dev: u64) -> Option<String> {
    let dev = format!("{}:{}", libc::major(dev), libc::minor(dev));
    let text = std::fs::read("/proc/self/mountinfo").ok()?;
    let mounts = parse_mountinfo(&String::from_utf8_lossy(&text));
    let mount = mounts.into_iter().find(|mount| mount.dev == dev);
    mount.map(|mount| mount.fs_type)
}

fn label_for(mount_point: &str) -> String {
    if mount_point == "/" {
        return "File System".into();
    }
    Path::new(mount_point)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| mount_point.to_string())
}

/// Decode the octal escapes used by the kernel in mountinfo (`\040` space, `\011` tab,
/// `\012` newline, `\134` backslash).
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let v = (b[i + 1] - b'0') as u32 * 64
                + (b[i + 2] - b'0') as u32 * 8
                + (b[i + 3] - b'0') as u32;
            if v <= 255 {
                out.push(v as u8);
                i += 4;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_mountinfo(text: &str) -> Vec<MountInfo> {
    let mut v = Vec::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split(' ').collect();
        // id parent maj:min root mount_point options [optional...] - fstype source superopts
        let Some(sep) = fields.iter().position(|f| *f == "-") else {
            continue;
        };
        if fields.len() < 6 || sep < 6 || fields.len() < sep + 3 {
            continue;
        }
        v.push(MountInfo {
            dev: fields[2].to_string(),
            root: unescape(fields[3]),
            mount_point: unescape(fields[4]),
            fs_type: fields[sep + 1].to_string(),
            source: unescape(fields[sep + 2]),
        });
    }
    v
}

fn real_fs(fs: &str) -> bool {
    const REAL: &[&str] = &[
        "ext2", "ext3", "ext4", "btrfs", "xfs", "f2fs", "vfat", "msdos", "exfat", "ntfs", "ntfs3",
        "fuseblk", "nfs", "nfs4", "cifs", "smb3", "smbfs", "zfs", "iso9660", "udf", "bcachefs",
        "jfs", "reiserfs", "hfs", "hfsplus", "apfs", "nilfs2", "ceph", "9p", "virtiofs", "erofs",
    ];
    if REAL.contains(&fs) {
        return true;
    }
    if let Some(sub) = fs.strip_prefix("fuse.") {
        const PSEUDO_FUSE: &[&str] = &[
            "portal",
            "gvfsd-fuse",
            "lxcfs",
            "snapfuse",
            "xdg-document-portal",
            "kio-fuse",
            "doc",
            "flatpak",
        ];
        let l = sub.to_ascii_lowercase();
        return !PSEUDO_FUSE.contains(&l.as_str()) && !l.contains("appimage");
    }
    false
}

fn system_path(mp: &str) -> bool {
    if mp == "/" {
        return false;
    }
    let under = |p: &str| mp == p || mp.starts_with(&format!("{p}/"));
    if under("/run") {
        return !mp.starts_with("/run/media/");
    }
    const SYSTEM: &[&str] = &[
        "/proc",
        "/sys",
        "/dev",
        "/snap",
        "/var/lib/docker",
        "/var/lib/containers",
        "/var/snap",
        "/var/lib/snapd",
        "/var/lib/flatpak",
        "/tmp",
        "/var/tmp",
        "/var/cache",
        "/var/log",
        "/.snapshots",
        "/efi/EFI",
    ];
    if SYSTEM.iter().any(|p| under(p)) {
        return true;
    }
    // hidden components (AppImage mounts, ~/.cache/…, snapshots)
    mp.split('/').any(|c| c.starts_with('.'))
}

fn select_mounts(all: Vec<MountInfo>) -> Vec<MountInfo> {
    let candidates: Vec<MountInfo> = all
        .into_iter()
        .filter(|m| real_fs(&m.fs_type) && !system_path(&m.mount_point))
        .collect();
    // dedupe by device; preference: "/" > filesystem root > shortest mount point
    let pref = |m: &MountInfo| (m.mount_point != "/", m.root != "/", m.mount_point.len());
    let mut best: HashMap<String, MountInfo> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for m in candidates {
        let key = if m.fs_type == "btrfs" {
            // openSUSE's kernel gives each subvolume a device number of its own
            m.source.clone()
        } else {
            // network filesystems share anonymous device numbers per mount; key them by source too
            format!(
                "{}|{}",
                m.dev,
                if m.source.starts_with('/') {
                    ""
                } else {
                    m.source.as_str()
                }
            )
        };
        match best.get(&key) {
            Some(cur) if pref(cur) <= pref(&m) => {}
            Some(_) => {
                best.insert(key, m);
            }
            None => {
                order.push(key.clone());
                best.insert(key, m);
            }
        }
    }
    let mut out: Vec<MountInfo> = order.into_iter().filter_map(|k| best.remove(&k)).collect();
    // "/" first, then by mount point
    out.sort_by(|a, b| {
        (a.mount_point != "/")
            .cmp(&(b.mount_point != "/"))
            .then_with(|| a.mount_point.cmp(&b.mount_point))
    });
    out
}

/// (total, free-for-unprivileged) bytes.
pub(crate) fn statvfs(p: &Path) -> Space {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: valid NUL-terminated path and a properly sized out-struct.
    let r = unsafe { libc::statvfs(c.as_ptr(), &mut s) };
    if r != 0 {
        return None;
    }
    let frsize = if s.f_frsize > 0 {
        s.f_frsize as u64
    } else {
        s.f_bsize as u64
    };
    Some((s.f_blocks as u64 * frsize, s.f_bavail as u64 * frsize))
}

fn is_removable(mi: &MountInfo) -> bool {
    let mp = &mi.mount_point;
    if mp.starts_with("/run/media/")
        || mp.starts_with("/media/")
        || mp.starts_with("/mnt/")
        || mp == "/media"
        || mp == "/mnt"
    {
        return true;
    }
    // /sys/dev/block/MAJ:MIN -> …/block/sdb/sdb1; partitions inherit the disk's flag.
    let Ok(sys) = std::fs::canonicalize(format!("/sys/dev/block/{}", mi.dev)) else {
        return false;
    };
    let dir = if sys.join("partition").exists() {
        sys.parent().map(Path::to_path_buf).unwrap_or(sys)
    } else {
        sys
    };
    std::fs::read_to_string(dir.join("removable"))
        .map(|s| s.trim() == "1")
        .unwrap_or(false)
}

/// XDG user directories in display order: Home, Desktop, Documents, Downloads, Music,
/// Pictures, Videos, Templates, Public — only those that exist. Parses ~/.config/user-dirs.dirs.
/// "Trash" (~/.local/share/Trash/files) is appended when it exists.
pub fn user_places() -> Vec<(String, PathBuf)> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let cfg = dirs::config_dir()
        .unwrap_or_else(|| home.join(".config"))
        .join("user-dirs.dirs");
    let xdg = std::fs::read_to_string(cfg)
        .map(|t| parse_user_dirs(&t, &home))
        .unwrap_or_default();
    let fallback = |key: &str| -> Option<PathBuf> {
        match key {
            "DESKTOP" => dirs::desktop_dir(),
            "DOCUMENTS" => dirs::document_dir(),
            "DOWNLOAD" => dirs::download_dir(),
            "MUSIC" => dirs::audio_dir(),
            "PICTURES" => dirs::picture_dir(),
            "VIDEOS" => dirs::video_dir(),
            "TEMPLATES" => dirs::template_dir(),
            "PUBLICSHARE" => dirs::public_dir(),
            _ => None,
        }
    };
    let mut places = Vec::new();
    for (key, label) in [
        ("DESKTOP", "Desktop"),
        ("DOCUMENTS", "Documents"),
        ("DOWNLOAD", "Downloads"),
        ("MUSIC", "Music"),
        ("PICTURES", "Pictures"),
        ("VIDEOS", "Videos"),
        ("TEMPLATES", "Templates"),
        ("PUBLICSHARE", "Public"),
    ] {
        let path = xdg
            .get(key)
            .cloned()
            .or_else(|| fallback(key))
            .or_else(|| Some(home.join(label)));
        // xdg-user-dirs sets disabled entries to $HOME itself
        if let Some(p) = path.filter(|p| *p != home) {
            places.push((label.to_string(), p));
        }
    }
    #[cfg(target_os = "linux")]
    places.push(("Applications".into(), home.join("Applications")));
    let data = dirs::data_dir().unwrap_or_else(|| home.join(".local/share"));
    places.push(("Trash".into(), data.join("Trash/files")));
    let paths: Vec<PathBuf> = places.iter().map(|(_, path)| path.clone()).collect();
    // one on a drive that doesn't answer stays: opening it says so
    let there = look_each(&paths, Path::is_dir).into_iter();
    let there = there.map(|is_dir| is_dir.unwrap_or(true));
    let mut out = vec![("Home".to_string(), home)];
    out.extend(
        places
            .into_iter()
            .zip(there)
            .filter_map(|(place, there)| there.then_some(place)),
    );
    out
}

/// Parse `XDG_<KEY>_DIR="$HOME/…"` lines into KEY -> path.
fn parse_user_dirs(text: &str, home: &Path) -> HashMap<String, PathBuf> {
    let mut m = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let Some(key) = k
            .trim()
            .strip_prefix("XDG_")
            .and_then(|k| k.strip_suffix("_DIR"))
        else {
            continue;
        };
        let v = v.trim();
        let v = v
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(v);
        // shell-escaped: drop backslashes before the escaped character
        let mut val = String::with_capacity(v.len());
        let mut chars = v.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(n) = chars.next() {
                    val.push(n);
                }
            } else {
                val.push(c);
            }
        }
        let path = if let Some(rest) = val.strip_prefix("$HOME") {
            home.join(rest.trim_start_matches('/'))
        } else if val.starts_with('/') {
            PathBuf::from(val)
        } else {
            continue;
        };
        m.insert(key.to_string(), path);
    }
    m
}

/// The XDG templates directory (XDG_TEMPLATES_DIR, default ~/Templates), even if missing.
pub fn templates_dir() -> PathBuf {
    dirs::template_dir().unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join("Templates"))
}

/// Unmount/eject a removable mount (udisksctl / gio mount -e). Runs synchronously.
/// Tries `udisksctl unmount -b <device>` (+ best-effort `power-off`), then falls back to
/// `gio mount -e <mount point>`. Returns the last stderr on failure.
pub fn eject(mount: &Mount) -> Result<(), String> {
    use std::process::Command;
    let run = |cmd: &mut Command| -> Result<(), String> {
        match cmd.output() {
            Ok(o) if o.status.success() => Ok(()),
            Ok(o) => {
                let e = String::from_utf8_lossy(&o.stderr).trim().to_string();
                Err(if e.is_empty() {
                    format!("exited with {}", o.status)
                } else {
                    e
                })
            }
            Err(e) => Err(e.to_string()),
        }
    };
    let mut err = String::new();
    if mount.device.starts_with("/dev/") {
        match run(Command::new("udisksctl").args(["unmount", "-b", &mount.device])) {
            Ok(()) => {
                let _ = run(Command::new("udisksctl").args(["power-off", "-b", &mount.device]));
                return Ok(());
            }
            Err(e) => err = e,
        }
    }
    match run(Command::new("gio")
        .arg("mount")
        .arg("-e")
        .arg(&mount.mount_point))
    {
        Ok(()) => Ok(()),
        Err(e) => Err(if err.is_empty() {
            e
        } else {
            format!("{err}\n{e}")
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
26 1 0:35 /@ / rw,relatime shared:1 - btrfs /dev/mapper/luks-9ea6 rw,ssd
27 26 0:27 / /dev/pts rw shared:2 - devpts devpts rw
28 26 0:5 / /proc rw shared:3 - proc proc rw
60 26 0:35 /@home /home rw,relatime shared:30 - btrfs /dev/mapper/luks-9ea6 rw
61 26 0:35 /@log /var/log rw,relatime shared:31 - btrfs /dev/mapper/luks-9ea6 rw
62 26 259:3 / /boot rw,relatime shared:32 - vfat /dev/nvme0n1p1 rw
63 26 253:1 /tmp /tmp rw,relatime shared:33 - xfs /dev/mapper/scratch rw
64 26 253:1 / /mnt/scratch rw,relatime shared:34 - xfs /dev/mapper/scratch rw
65 26 253:1 /t3 /home/u/.t3/worktrees rw,relatime shared:35 - xfs /dev/mapper/scratch rw
66 26 0:78 / /var/lib/docker/rootfs/overlayfs/6f9c overlay overlay rw
67 26 0:105 / /mnt/nas rw shared:40 - nfs 192.168.1.2:/data rw
68 26 0:119 / /run/user/1000/gvfs rw shared:41 - fuse.gvfsd-fuse gvfsd-fuse rw
69 26 0:110 / /tmp/.mount_T3 ro shared:42 - fuse.T3-Code.AppImage T3 ro
70 26 8:17 / /run/media/u/My\\040Stick rw shared:43 - exfat /dev/sdb1 rw
71 26 0:120 / /home/u/remote rw shared:44 - fuse.sshfs u@host: rw
72 26 0:25 / /tmp rw shared:45 - tmpfs tmpfs rw
";

    #[test]
    fn a_drive_that_does_not_answer_is_given_up() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let paths = ["/drives/here", "/drives/gone", "/drives/later"].map(PathBuf::from);
        let asked = Arc::new(AtomicUsize::new(0));
        let (back, gone) = crossbeam_channel::bounded::<()>(0);
        let count = asked.clone();
        let at = move |path: &Path| {
            count.fetch_add(1, Ordering::SeqCst);
            if path.ends_with("gone") {
                let _ = gone.recv();
            }
            path.to_path_buf()
        };
        let silent = "/drives/gone is not responding";
        assert_eq!(look(&paths, at.clone()).unwrap_err(), silent);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        // known by now: nobody waits for it once more, and the others can still be used
        assert_eq!(look(&paths, at.clone()).unwrap_err(), silent);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        assert_eq!(look(&paths[..1], at.clone()).unwrap(), paths[..1]);
        // after a while it is asked again
        for silent in SILENT.lock().iter_mut().filter(|s| s.path == paths[1]) {
            silent.since -= FORGIVEN;
        }
        assert_eq!(look(&paths[1..], at.clone()).unwrap_err(), silent);
        assert_eq!(asked.load(Ordering::SeqCst), 4);
        // it is back
        drop(back);
        let deadline = Instant::now() + Duration::from_secs(10);
        while look(&paths, at.clone()).as_deref() != Ok(&paths[..]) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }

        let at = |path: &Path| {
            if path.ends_with("gone") {
                std::thread::sleep(Duration::from_secs(5));
            }
        };
        assert_eq!(look_each(&paths, at), [Some(()), None, Some(())]);
    }

    /// It answers just after it was given up, and the next one hangs.
    #[test]
    fn a_late_answer_is_an_answer() {
        let paths = ["/late/first", "/late/second"].map(PathBuf::from);
        let (asking, asked) = crossbeam_channel::unbounded();
        let (answer, late) = crossbeam_channel::bounded::<()>(0);
        let (_back, gone) = crossbeam_channel::bounded::<()>(0);
        let at = move |path: &Path| {
            asking.send(path.to_path_buf()).unwrap();
            let _ = match path.ends_with("first") {
                true => late.recv(),
                false => gone.recv(),
            };
        };
        let both = paths.clone();
        let caller = std::thread::spawn(move || look(&both, at));
        assert_eq!(asked.recv().unwrap(), paths[0]);
        // the caller gives up, but can't write that down yet
        let silent = SILENT.lock();
        std::thread::sleep(PATIENCE * 2);
        drop(answer);
        assert_eq!(asked.recv().unwrap(), paths[1]);
        drop(silent);
        assert!(caller.join().unwrap().is_err());
        assert_eq!(look(&paths[..1], |_| ()), Ok(vec![()]));
    }

    #[test]
    fn a_slow_drive_does_not_hold_up_the_list_of_drives() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static ASKED: AtomicUsize = AtomicUsize::new(0);
        let at = |path: &Path| {
            if path.ends_with("slow") {
                ASKED.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(PATIENCE * 3);
            }
            Some((2, 1))
        };
        let drives = ["/drives/one", "/drives/slow", "/drives/two"].map(PathBuf::from);
        let mut known = HashMap::new();
        let mut list = || spaces(&mut known, &drives, at);
        assert_eq!(list(), [Some((2, 1)), None, Some((2, 1))]);
        assert_eq!(list(), [Some((2, 1)), None, Some((2, 1))]);
        assert_eq!(ASKED.load(Ordering::SeqCst), 1);
        std::thread::sleep(PATIENCE * 3);
        assert_eq!(list(), [Some((2, 1)); 3]);
        // From now on the last answer counts until the next one comes.
        assert_eq!(list(), [Some((2, 1)); 3]);
        assert_eq!(ASKED.load(Ordering::SeqCst), 2);
        spaces(&mut known, &drives[..1], at);
        assert_eq!(known.len(), 1);
    }

    #[test]
    fn unescape_octal() {
        assert_eq!(
            unescape("/run/media/u/My\\040Stick"),
            "/run/media/u/My Stick"
        );
        assert_eq!(unescape("a\\011b\\134c"), "a\tb\\c");
        assert_eq!(unescape("trailing\\04"), "trailing\\04");
        assert_eq!(unescape("plain"), "plain");
    }

    #[test]
    fn selects_real_mounts() {
        let got: Vec<String> = select_mounts(parse_mountinfo(SAMPLE))
            .into_iter()
            .map(|m| m.mount_point)
            .collect();
        assert_eq!(
            got,
            vec![
                "/",
                "/boot",
                "/home/u/remote",
                "/mnt/nas",
                "/mnt/scratch",
                "/run/media/u/My Stick"
            ]
        );
    }

    /// From openSUSE Leap 16.1. Its subvolumes have a device number each.
    #[test]
    fn btrfs_subvolumes_are_one_drive() {
        let text = "\
75 2 0:35 /@/.snapshots/1/snapshot / rw,relatime shared:1 - btrfs /dev/sda2 rw,subvolid=266
100 75 0:43 /@/opt /opt rw,relatime shared:46 - btrfs /dev/sda2 rw,subvolid=263
103 75 0:41 /@/boot/grub2/i386-pc /boot/grub2/i386-pc rw shared:48 - btrfs /dev/sda2 rw
112 75 0:42 /@/home /home rw,relatime shared:58 - btrfs /dev/sda2 rw,subvolid=264
130 75 0:51 / /mnt/data rw,relatime shared:60 - btrfs /dev/sdb1 rw,subvolid=5
131 75 0:52 /photos /mnt/photos rw,relatime shared:61 - btrfs /dev/sdb1 rw,subvolid=256
";
        let mounts = select_mounts(parse_mountinfo(text));
        let shown: Vec<_> = mounts.iter().map(|m| m.mount_point.as_str()).collect();
        assert_eq!(shown, ["/", "/mnt/data"]);
    }

    #[test]
    fn parses_fields() {
        let all = parse_mountinfo(SAMPLE);
        let m = all.iter().find(|m| m.mount_point == "/mnt/nas").unwrap();
        assert_eq!(m.fs_type, "nfs");
        assert_eq!(m.source, "192.168.1.2:/data");
        assert_eq!(m.dev, "0:105");
        assert_eq!(label_for("/"), "File System");
        assert_eq!(label_for("/run/media/u/My Stick"), "My Stick");
        let proc = std::fs::metadata("/proc").unwrap();
        let proc = std::os::unix::fs::MetadataExt::dev(&proc);
        assert_eq!(fs_type(proc).as_deref(), Some("proc"));
    }

    #[test]
    fn user_dirs_parsing() {
        let text = r#"
# comment
XDG_DESKTOP_DIR="$HOME/Desktop"
XDG_DOWNLOAD_DIR="$HOME/My\ Downloads"
XDG_MUSIC_DIR="/data/music"
XDG_BAD_DIR="relative"
XDG_PUBLICSHARE_DIR="$HOME/"
"#;
        let m = parse_user_dirs(text, Path::new("/home/u"));
        assert_eq!(m["DESKTOP"], PathBuf::from("/home/u/Desktop"));
        assert_eq!(m["DOWNLOAD"], PathBuf::from("/home/u/My Downloads"));
        assert_eq!(m["MUSIC"], PathBuf::from("/data/music"));
        assert!(!m.contains_key("BAD"));
        assert_eq!(m["PUBLICSHARE"], PathBuf::from("/home/u/"));
    }

    #[test]
    fn live_system_smoke() {
        let places = user_places();
        if dirs::home_dir().is_some() {
            assert_eq!(places[0].0, "Home");
        }
        eprintln!("{places:?}");
        for m in list_mounts() {
            eprintln!("{m:?}");
            assert!(m.mount_point.is_absolute());
        }
    }
}
