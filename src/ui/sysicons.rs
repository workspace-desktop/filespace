//! Native icons from the user's freedesktop icon theme (Adwaita, Breeze, Papirus, …).
//!
//! Lookup follows the Icon Theme spec: the requested theme, then its `Inherits=` chain
//! (depth first, cycles ignored), then `hicolor`, then the unthemed `/usr/share/pixmaps`;
//! base directories are `~/.icons`, `$XDG_DATA_HOME/icons` and every `$XDG_DATA_DIRS/icons`.
//! `index.theme` `Directories` + `ScaledDirectories` with Size/MinSize/MaxSize/Threshold/Scale/
//! Type are honoured with the spec's exact-match-then-closest-distance algorithm. Every theme
//! directory is listed once on a background thread into a name → files index, so lookups on
//! the UI thread are pure hash-map work. Symlinked icons (Papirus) and symlinked directories
//! (Breeze `16@2x -> 16`) are followed by the OS when the file is read.
//!
//! File icons come from the MIME type: shared-mime-info `globs2` (extension / literal name →
//! type, then `mime_guess`), `icons` and `generic-icons`, giving the GIO candidate list
//! `<icon>`, `media-subtype`, `<generic>` / `media-x-generic`. Folders use `folder` or the XDG
//! special-folder names (`folder-download`, `user-home`, …) like Nautilus.
//!
//! SVGs are rasterized with resvg (PNGs decoded with `image`) on two LIFO worker threads at
//! the physical pixel size; textures are cached per (file, pixel size) with an LRU bound.
//! Icons whose file name ends in `-symbolic` are rendered as white alpha masks so callers tint
//! them (`SysIcon::symbolic`); themes without a symbolic variant fall back to the colored icon.

use crate::model::{Entry, EntryKind};
use crate::ui::file_icon::FileIcon;
use crate::ui::folder_icon::{self, Colors};
use crossbeam_channel::{Receiver, Sender};
use parking_lot::{Condvar, Mutex};
use std::collections::{HashMap, HashSet, hash_map};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Upper bound of cached icon textures (LRU).
const MAX_TEXTURES: usize = 160;
/// Beyond this many pixels (4 MiB), those of Filespace's own icons that were not on screen for
/// longest are dropped.
const MAX_OWN_PIXELS: u32 = 1 << 20;
/// Own icons to draw in one frame if others can stand in, in pixels: about 3 ms.
const OWN_DRAWN_PER_FRAME: u32 = 4 * 256 * 256;
/// Physical pixel sizes icons are rasterized at (requests round up to the next one).
const BUCKETS: [u32; 15] = [
    16, 20, 24, 28, 32, 40, 48, 64, 96, 128, 192, 256, 384, 512, 768,
];
const WORKERS: usize = 1;
/// Icon files larger than this are not loaded.
const MAX_ICON_BYTES: u64 = 8 * 1024 * 1024;

// ---------------------------------------------------------------------------- theme index

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirType {
    Fixed,
    Scalable,
    Threshold,
}

/// One icon directory of a theme as described by its `index.theme` section.
#[derive(Clone, Debug)]
pub struct DirInfo {
    pub size: u32,
    pub min: u32,
    pub max: u32,
    pub threshold: u32,
    pub scale: u32,
    pub kind: DirType,
}

impl DirInfo {
    /// Spec `DirectoryMatchesSize`.
    fn matches(&self, size: u32, scale: u32) -> bool {
        if self.scale != scale {
            return false;
        }
        match self.kind {
            DirType::Fixed => self.size == size,
            DirType::Scalable => self.min <= size && size <= self.max,
            DirType::Threshold => {
                self.size.saturating_sub(self.threshold) <= size
                    && size <= self.size + self.threshold
            }
        }
    }

    /// Spec `DirectorySizeDistance` (in physical pixels).
    fn distance(&self, size: u32, scale: u32) -> u32 {
        let want = size * scale;
        let (lo, hi) = match self.kind {
            DirType::Fixed => (self.size, self.size),
            DirType::Scalable => (self.min, self.max),
            DirType::Threshold => (
                self.size.saturating_sub(self.threshold),
                self.size + self.threshold,
            ),
        };
        let (lo, hi) = (lo * self.scale, hi * self.scale);
        if want < lo {
            lo - want
        } else {
            want.saturating_sub(hi)
        }
    }
}

#[derive(Clone, Debug)]
struct IconFile {
    dir: u32,
    path: Arc<Path>,
}

#[derive(Debug, Default)]
struct ThemeData {
    name: String,
    dirs: Vec<DirInfo>,
    /// icon name → files in (directory order, base-dir order).
    icons: HashMap<String, Vec<IconFile>>,
}

impl ThemeData {
    /// Spec `LookupIcon` within one theme: first directory matching the size exactly, else
    /// the closest one (first wins on ties).
    fn lookup(&self, name: &str, size: u32, scale: u32) -> Option<Arc<Path>> {
        let files = self.icons.get(name)?;
        if let Some(f) = files
            .iter()
            .find(|f| self.dirs[f.dir as usize].matches(size, scale))
        {
            return Some(f.path.clone());
        }
        files
            .iter()
            .min_by_key(|f| self.dirs[f.dir as usize].distance(size, scale))
            .map(|f| f.path.clone())
    }
}

/// Name → file index of a theme and its inheritance chain (ending with hicolor), plus the
/// unthemed pixmaps fallback.
#[derive(Debug, Default)]
pub struct ThemeIndex {
    /// The theme actually used (the requested one, or a fallback if it is not installed).
    pub name: String,
    themes: Vec<ThemeData>,
    pixmaps: HashMap<String, Arc<Path>>,
}

impl ThemeIndex {
    /// Index `requested` (or Adwaita / breeze / hicolor if it is not installed) with the
    /// standard search path.
    pub fn build(requested: &str) -> ThemeIndex {
        Self::build_in(
            requested,
            &icon_base_dirs(),
            Some(Path::new("/usr/share/pixmaps")),
        )
    }

    pub fn build_in(requested: &str, bases: &[PathBuf], pixmaps: Option<&Path>) -> ThemeIndex {
        let name = resolve_theme_name(requested, bases);
        let mut visited = HashSet::new();
        let mut themes = Vec::new();
        add_theme_chain(&name, bases, &mut visited, &mut themes, 0);
        if !visited.contains("hicolor")
            && let Some((t, _)) = load_theme("hicolor", bases)
        {
            themes.push(t);
        }
        let mut px = HashMap::new();
        if let Some(dir) = pixmaps
            && let Ok(rd) = std::fs::read_dir(dir)
        {
            for e in rd.flatten() {
                let p = e.path();
                if let Some((stem, _)) = icon_file_name(&e.file_name().to_string_lossy()) {
                    px.entry(stem.to_string())
                        .or_insert_with(|| Arc::from(p.as_path()));
                }
            }
        }
        px.shrink_to_fit();
        themes.shrink_to_fit();
        ThemeIndex {
            name,
            themes,
            pixmaps: px,
        }
    }

    /// Best file for `name` at `size` logical px and integer `scale` (spec FindIcon).
    #[allow(dead_code)]
    pub fn lookup(&self, name: &str, size: u32, scale: u32) -> Option<Arc<Path>> {
        self.lookup_first(&[name], size, scale)
    }

    /// First of `names` found, GTK order: for each theme in the chain, try every name; then
    /// the unthemed pixmaps.
    pub fn lookup_first<S: AsRef<str>>(
        &self,
        names: &[S],
        size: u32,
        scale: u32,
    ) -> Option<Arc<Path>> {
        for t in &self.themes {
            for n in names {
                if let Some(p) = t.lookup(n.as_ref(), size, scale) {
                    return Some(p);
                }
            }
        }
        names
            .iter()
            .find_map(|n| self.pixmaps.get(n.as_ref()).cloned())
    }

    /// First of the symbolic `names` found in any theme, or else the colored icon of the same name.
    /// (Some themes only have folders in another color, and inherit the symbolic ones.)
    fn lookup_symbolic(&self, names: &[&str], size: u32, scale: u32) -> Option<Arc<Path>> {
        let colored: Vec<_> = names
            .iter()
            .filter_map(|n| n.strip_suffix("-symbolic"))
            .collect();
        self.lookup_first(names, size, scale)
            .or_else(|| self.lookup_first(&colored, size, scale))
    }

    /// Names of the themes searched, in order.
    #[allow(dead_code)]
    pub fn chain(&self) -> Vec<&str> {
        self.themes.iter().map(|t| t.name.as_str()).collect()
    }
}

/// `~/.icons`, `$XDG_DATA_HOME/icons`, `$XDG_DATA_DIRS/icons` (default /usr/local/share:/usr/share).
pub fn icon_base_dirs() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(h) = dirs::home_dir() {
        v.push(h.join(".icons"));
    }
    for d in data_dirs() {
        v.push(d.join("icons"));
    }
    v
}

/// `$XDG_DATA_HOME` followed by `$XDG_DATA_DIRS`, in precedence order.
fn data_dirs() -> Vec<PathBuf> {
    let mut v = Vec::new();
    match std::env::var_os("XDG_DATA_HOME").filter(|s| !s.is_empty()) {
        Some(d) => v.push(PathBuf::from(d)),
        None => {
            if let Some(h) = dirs::home_dir() {
                v.push(h.join(".local/share"));
            }
        }
    }
    let dd = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    for d in dd.split(':').filter(|d| !d.is_empty()) {
        let p = PathBuf::from(d);
        if !v.contains(&p) {
            v.push(p);
        }
    }
    v
}

fn theme_exists(name: &str, bases: &[PathBuf]) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && bases
            .iter()
            .any(|b| b.join(name).join("index.theme").is_file())
}

/// The requested theme if installed, else the first installed of Adwaita / breeze / hicolor.
fn resolve_theme_name(requested: &str, bases: &[PathBuf]) -> String {
    if theme_exists(requested, bases) {
        return requested.to_string();
    }
    ["Adwaita", "breeze", "hicolor"]
        .into_iter()
        .find(|n| theme_exists(n, bases))
        .unwrap_or("hicolor")
        .to_string()
}

/// Depth-first inheritance; hicolor is skipped here and appended last by the caller.
fn add_theme_chain(
    name: &str,
    bases: &[PathBuf],
    visited: &mut HashSet<String>,
    out: &mut Vec<ThemeData>,
    depth: usize,
) {
    if depth > 16 || (name == "hicolor" && depth > 0) || !visited.insert(name.to_string()) {
        return;
    }
    let Some((t, inherits)) = load_theme(name, bases) else {
        return;
    };
    out.push(t);
    for parent in inherits {
        add_theme_chain(&parent, bases, visited, out, depth + 1);
    }
}

/// `(stem, is_svg)` for icon file names we can render (png, svg, svgz).
fn icon_file_name(file: &str) -> Option<(&str, bool)> {
    let (stem, ext) = file.rsplit_once('.')?;
    if stem.is_empty() {
        return None;
    }
    match ext {
        "png" => Some((stem, false)),
        "svg" | "svgz" => Some((stem, true)),
        _ => None,
    }
}

/// Minimal INI parser: section → key → value (first occurrence wins, localized keys kept as-is).
fn parse_ini(text: &str) -> HashMap<String, HashMap<String, String>> {
    let mut out: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut cur: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(s) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            cur = Some(s.to_string());
            out.entry(s.to_string()).or_default();
            continue;
        }
        let (Some(sec), Some((k, v))) = (&cur, line.split_once('=')) else {
            continue;
        };
        out.entry(sec.clone())
            .or_default()
            .entry(k.trim().to_string())
            .or_insert_with(|| v.trim().to_string());
    }
    out
}

fn parse_dir_info(sec: &HashMap<String, String>) -> Option<DirInfo> {
    let num = |k: &str| sec.get(k).and_then(|v| v.parse::<u32>().ok());
    let size = num("Size")?;
    let kind = match sec.get("Type").map(String::as_str) {
        Some("Fixed") => DirType::Fixed,
        Some("Scalable") => DirType::Scalable,
        _ => DirType::Threshold,
    };
    Some(DirInfo {
        size,
        min: num("MinSize").unwrap_or(size),
        max: num("MaxSize").unwrap_or(size),
        threshold: num("Threshold").unwrap_or(2),
        scale: num("Scale").unwrap_or(1).max(1),
        kind,
    })
}

/// Parse the theme's index.theme (first base dir that has one) and list its directories in
/// every base dir. Returns the theme and its `Inherits` list.
fn load_theme(name: &str, bases: &[PathBuf]) -> Option<(ThemeData, Vec<String>)> {
    let index = bases
        .iter()
        .map(|b| b.join(name).join("index.theme"))
        .find(|p| p.is_file())?;
    let ini = parse_ini(&std::fs::read_to_string(index).ok()?);
    let head = ini.get("Icon Theme")?;
    let list = |k: &str| -> Vec<String> {
        head.get(k)
            .map(|v| {
                v.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    };
    let inherits = list("Inherits");
    let mut subdirs = list("Directories");
    for d in list("ScaledDirectories") {
        if !subdirs.contains(&d) {
            subdirs.push(d);
        }
    }
    let mut t = ThemeData {
        name: name.to_string(),
        ..Default::default()
    };
    for sd in &subdirs {
        let Some(info) = ini.get(sd).and_then(parse_dir_info) else {
            continue;
        };
        let idx = t.dirs.len() as u32;
        t.dirs.push(info);
        for base in bases {
            let Ok(rd) = std::fs::read_dir(base.join(name).join(sd)) else {
                continue;
            };
            for e in rd.flatten() {
                let fname = e.file_name();
                let fname = fname.to_string_lossy();
                if let Some((stem, _)) = icon_file_name(&fname) {
                    t.icons.entry(stem.to_string()).or_default().push(IconFile {
                        dir: idx,
                        path: Arc::from(e.path().as_path()),
                    });
                }
            }
        }
    }
    for files in t.icons.values_mut() {
        files.shrink_to_fit();
    }
    t.icons.shrink_to_fit();
    t.dirs.shrink_to_fit();
    Some((t, inherits))
}

// ---------------------------------------------------------------------------- MIME → icon names

/// The parts of the shared-mime-info database needed for icons.
#[derive(Debug, Default)]
pub struct MimeDb {
    /// `*.ext` globs (lowercased, may contain dots: "tar.gz") → (weight, type).
    ext: HashMap<String, (u32, String)>,
    /// Literal file-name globs (lowercased: "makefile") → type.
    names: HashMap<String, String>,
    icons: HashMap<String, String>,
    generic: HashMap<String, String>,
    aliases: HashMap<String, String>,
}

impl MimeDb {
    pub fn load() -> MimeDb {
        let mut db = MimeDb::default();
        for d in data_dirs() {
            let m = d.join("mime");
            if let Ok(t) = std::fs::read_to_string(m.join("globs2")) {
                db.add_globs2(&t);
            }
            if let Ok(t) = std::fs::read_to_string(m.join("icons")) {
                add_pairs(&mut db.icons, &t, ':');
            }
            if let Ok(t) = std::fs::read_to_string(m.join("generic-icons")) {
                add_pairs(&mut db.generic, &t, ':');
            }
            if let Ok(t) = std::fs::read_to_string(m.join("aliases")) {
                add_pairs(&mut db.aliases, &t, ' ');
            }
        }
        db.ext.shrink_to_fit();
        db.names.shrink_to_fit();
        db.icons.shrink_to_fit();
        db.generic.shrink_to_fit();
        db.aliases.shrink_to_fit();
        db
    }

    /// `weight:type:glob[:flags]` lines; simple `*.ext` and literal globs only.
    pub fn add_globs2(&mut self, text: &str) {
        for line in text.lines() {
            if line.starts_with('#') {
                continue;
            }
            let mut it = line.splitn(4, ':');
            let (Some(w), Some(mime), Some(glob)) = (it.next(), it.next(), it.next()) else {
                continue;
            };
            let Ok(w) = w.parse::<u32>() else { continue };
            if mime.is_empty() || glob.is_empty() || glob == "__NOGLOBS__" {
                continue;
            }
            let glob = glob.to_lowercase();
            if let Some(ext) = glob.strip_prefix("*.") {
                if !ext.is_empty() && !ext.contains(['*', '?', '[']) {
                    let slot = self
                        .ext
                        .entry(ext.to_string())
                        .or_insert((w, mime.to_string()));
                    if w > slot.0 {
                        *slot = (w, mime.to_string());
                    }
                }
            } else if !glob.contains(['*', '?', '[']) {
                self.names.entry(glob).or_insert_with(|| mime.to_string());
            }
        }
    }

    fn canonical(&self, mime: String) -> String {
        self.aliases.get(&mime).cloned().unwrap_or(mime)
    }

    /// Type of a lowercased name suffix ("tar.gz" tries "tar.gz", then "gz"), via globs then
    /// `mime_guess` on the last extension.
    pub fn mime_for_suffix(&self, suffix: &str) -> Option<String> {
        let mut s = suffix;
        loop {
            if let Some((_, m)) = self.ext.get(s) {
                return Some(self.canonical(m.clone()));
            }
            match s.split_once('.') {
                Some((_, rest)) if !rest.is_empty() => s = rest,
                _ => break,
            }
        }
        let last = suffix.rsplit('.').next().unwrap_or(suffix);
        mime_guess::from_ext(last)
            .first()
            .map(|m| self.canonical(m.essence_str().to_string()))
    }

    /// GIO's candidate names for a type: `icons` entry, `media-subtype`, `generic-icons` entry
    /// or `media-x-generic`, then text-x-generic / application-x-generic.
    pub fn icon_names(&self, mime: &str) -> Vec<String> {
        let mut v: Vec<String> = Vec::with_capacity(4);
        let mut push = |s: String| {
            if !v.contains(&s) {
                v.push(s);
            }
        };
        if let Some(i) = self.icons.get(mime) {
            push(i.clone());
        }
        push(mime.replace('/', "-"));
        let media = mime.split('/').next().unwrap_or("application");
        match self.generic.get(mime) {
            Some(g) => push(g.clone()),
            None => push(format!("{media}-x-generic")),
        }
        push(if media == "text" {
            "text-x-generic".into()
        } else {
            "application-x-generic".into()
        });
        v
    }
}

fn add_pairs(map: &mut HashMap<String, String>, text: &str, sep: char) {
    for line in text.lines() {
        if line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once(sep) {
            let (k, v) = (k.trim(), v.trim());
            if !k.is_empty() && !v.is_empty() {
                map.entry(k.to_string()).or_insert_with(|| v.to_string());
            }
        }
    }
}

/// Theme icon name of an XDG place as labelled by `crate::fs::mounts::user_places`.
pub fn special_folder_icon(label: &str) -> Option<&'static str> {
    Some(match label {
        "Home" => "user-home",
        "Desktop" => "user-desktop",
        "Documents" => "folder-documents",
        "Downloads" => "folder-download",
        "Music" => "folder-music",
        "Pictures" => "folder-pictures",
        "Videos" => "folder-videos",
        "Templates" => "folder-templates",
        "Public" => "folder-publicshare",
        "Trash" => "user-trash",
        _ => return None,
    })
}

/// Network filesystems whose mount points get `folder-remote`.
pub fn is_network_fs(fs_type: &str) -> bool {
    let t = fs_type.strip_prefix("fuse.").unwrap_or(fs_type);
    matches!(
        t,
        "nfs"
            | "nfs4"
            | "cifs"
            | "smb3"
            | "smbfs"
            | "sshfs"
            | "davfs"
            | "davfs2"
            | "9p"
            | "afs"
            | "ceph"
            | "glusterfs"
            | "rclone"
            | "gvfsd-fuse"
            | "s3fs"
            | "ftpfs"
            | "curlftpfs"
    )
}

/// Cache key describing everything that decides an entry's icon names (see [`names_for_key`]).
pub fn entry_key(entry: &Entry, db: &MimeDb, special: Option<&str>, remote: bool) -> String {
    match entry.kind {
        EntryKind::Dir => match (special, remote) {
            (Some(s), _) => format!("d{s}"),
            (None, true) => "r".into(),
            (None, false) => "dfolder".into(),
        },
        EntryKind::BrokenLink => "b".into(),
        EntryKind::Special => "s".into(),
        EntryKind::File => {
            // a link to a file shows the target's type (like GIO)
            let target = entry
                .link_target
                .as_deref()
                .filter(|_| entry.is_symlink)
                .and_then(Path::file_name);
            let lower = match target {
                Some(t) => t.to_string_lossy().to_lowercase(),
                None => entry.name.to_lowercase(),
            };
            // (a part of an archive looks like the whole)
            let lower = match crate::fs::archive::numbered_part(&lower) {
                Some((whole, _)) => whole.to_string(),
                None => lower,
            };
            let exec = (entry.mode & 0o111 != 0) as u8;
            if db.names.contains_key(&lower) {
                return format!("n{lower}");
            }
            match lower.find('.') {
                Some(i) if i + 1 < lower.len() => format!("e{exec}{}", &lower[i + 1..]),
                _ => format!("x{exec}{lower}"),
            }
        }
    }
}

/// Candidate theme icon names for a key from [`entry_key`], most specific first.
pub fn names_for_key(key: &str, db: &MimeDb) -> Vec<String> {
    let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let (tag, rest) = key.split_at(
        key.char_indices()
            .nth(1)
            .map(|(i, _)| i)
            .unwrap_or(key.len()),
    );
    match tag {
        "d" => {
            let mut v = s(&[rest, "folder", "inode-directory"]);
            v.dedup();
            v
        }
        "r" => s(&["folder-remote", "folder", "inode-directory"]),
        "b" => s(&[
            "inode-symlink",
            "emblem-unreadable",
            "application-x-generic",
        ]),
        "s" => s(&["inode-x-generic", "application-x-generic"]),
        "n" => match db.names.get(rest) {
            Some(m) => db.icon_names(&db.canonical(m.clone())),
            None => s(&["text-x-generic"]),
        },
        "e" | "x" => {
            let exec = rest.starts_with('1');
            let suffix = &rest[1.min(rest.len())..];
            let mime = if tag == "e" {
                db.mime_for_suffix(suffix)
            } else {
                None
            };
            match mime {
                Some(m) if m != "application/octet-stream" || !exec => db.icon_names(&m),
                _ if exec => s(&["application-x-executable", "application-x-generic"]),
                _ if tag == "x" => s(&["text-x-generic", "application-x-generic"]),
                _ => {
                    let ext = suffix.rsplit('.').next().unwrap_or(suffix);
                    if FileIcon::of_ext(ext).is_some_and(FileIcon::is_text) {
                        s(&["text-x-generic"])
                    } else {
                        s(&["application-x-generic"])
                    }
                }
            }
        }
        _ => s(&["application-x-generic"]),
    }
}

// ---------------------------------------------------------------------------- rasterization

/// Colors substituted into KDE-style stylesheet icons (`.ColorScheme-Text`, `-Highlight`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub text: egui::Color32,
    pub highlight: egui::Color32,
}

/// Replace the declarations of `.{class}` rules in an SVG's embedded CSS with `color:{hex}`
/// (how KDE recolors Breeze / Papirus monochrome icons).
fn recolor_css(svg: &str, class: &str, color: egui::Color32) -> String {
    let needle = format!(".{class}");
    let hex = format!("#{:02x}{:02x}{:02x}", color.r(), color.g(), color.b());
    let mut out = String::with_capacity(svg.len());
    let mut rest = svg;
    while let Some(i) = rest.find(&needle) {
        let after = &rest[i + needle.len()..];
        let boundary = after
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || c == '{' || c == ',');
        let block = after
            .find('{')
            .and_then(|o| after[o..].find('}').map(|c| (o, o + c)));
        out.push_str(&rest[..i + needle.len()]);
        match (boundary, block) {
            (true, Some((open, close))) => {
                out.push_str(&after[..open]);
                out.push_str(&format!("{{ color:{hex}; }}"));
                rest = &after[close + 1..];
            }
            _ => rest = after,
        }
    }
    out.push_str(rest);
    out
}

/// Read and rasterize an icon so its longest side is `px` pixels. `mask`: white + alpha.
/// SVGs using KDE color-scheme classes are recolored with `palette` (then the flag is true).
pub fn rasterize(
    path: &Path,
    px: u32,
    mask: bool,
    palette: Option<Palette>,
) -> Result<(egui::ColorImage, bool), String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > MAX_ICON_BYTES {
        return Err("not an icon file".into());
    }
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    let svg = icon_file_name(&name).is_some_and(|(_, svg)| svg);
    let mut recolored = false;
    let mut img = if svg {
        match (mask, palette, std::str::from_utf8(&data)) {
            (false, Some(pal), Ok(text)) if text.contains(".ColorScheme-") => {
                recolored = true;
                let t = recolor_css(text, "ColorScheme-Text", pal.text);
                let t = recolor_css(&t, "ColorScheme-Highlight", pal.highlight);
                render_svg(t.as_bytes(), px)?
            }
            _ => render_svg(&data, px)?,
        }
    } else {
        decode_raster(&data, px)?
    };
    if mask {
        for p in img.pixels.iter_mut() {
            *p = egui::Color32::from_white_alpha(p.a());
        }
    }
    Ok((img, recolored))
}

fn render_svg(data: &[u8], px: u32) -> Result<egui::ColorImage, String> {
    let tree = super::assets::parse_svg(data, &super::assets::svg_options())?;
    let pm = super::assets::render_svg(&tree, px)?;
    Ok(egui::ColorImage::from_rgba_premultiplied(
        [pm.width() as usize, pm.height() as usize],
        pm.data(),
    ))
}

fn decode_raster(data: &[u8], px: u32) -> Result<egui::ColorImage, String> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(data))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let mut img = reader.decode().map_err(|e| e.to_string())?;
    if img.width().max(img.height()) != px {
        img = img.resize(px, px, image::imageops::FilterType::Lanczos3);
    }
    let rgba = img.to_rgba8();
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    ))
}

fn is_symbolic_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| icon_file_name(n))
        .is_some_and(|(stem, _)| stem.ends_with("-symbolic"))
}

/// Physical pixel bucket for `px` logical pixels.
fn bucket_for(phys: f32) -> u32 {
    let p = phys.round().max(1.0) as u32;
    BUCKETS
        .iter()
        .copied()
        .find(|b| *b >= p)
        .unwrap_or(BUCKETS[BUCKETS.len() - 1])
}

// ---------------------------------------------------------------------------- service

/// An icon of Filespace itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OwnIcon {
    Folder(Colors),
    File(FileIcon),
    /// The one that the desktop shows for Filespace.
    App,
}

impl OwnIcon {
    fn render(self, px: u32) -> Result<egui::ColorImage, String> {
        match self {
            Self::Folder(colors) => render_svg(folder_icon::svg(colors).as_bytes(), px),
            Self::File(icon) => render_svg(icon.svg().as_bytes(), px),
            Self::App => render_svg(include_bytes!("../../packaging/filespace.svg"), px),
        }
    }
}

/// A ready theme icon. `symbolic` icons are white masks: paint them with a tint color.
#[derive(Clone)]
pub struct SysIcon {
    pub tex: egui::TextureHandle,
    pub symbolic: bool,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct TexKey {
    path: Arc<Path>,
    px: u32,
    mask: bool,
}

enum Slot {
    Loading,
    Ready {
        icon: SysIcon,
        last_used: u64,
        recolored: bool,
    },
    Failed,
}

struct Job {
    key: TexKey,
    epoch: u64,
    palette: Option<Palette>,
    palette_ver: u64,
}

struct Done {
    key: TexKey,
    epoch: u64,
    palette_ver: u64,
    image: Result<(egui::ColorImage, bool), String>,
}

struct Queue {
    jobs: Mutex<Vec<Job>>,
    cv: Condvar,
    shutdown: AtomicBool,
    epoch: AtomicU64,
}

/// What the background threads of [`SystemIcons::load`] send back.
enum Loaded {
    /// The icon theme of this epoch.
    Index(u64, ThemeIndex),
    Specials(HashMap<PathBuf, &'static str>),
    Mime(MimeDb),
}

/// Cache key → resolved icon file (`None`: the theme has no icon).
type Resolved = HashMap<String, Option<Arc<Path>>>;

pub struct SystemIcons {
    ctx: egui::Context,
    requested: String,
    epoch: u64,
    index: Option<Arc<ThemeIndex>>,
    /// Only loaded for files with icons from the desktop theme.
    mime: MimeDb,
    mime_requested: bool,
    specials: HashMap<PathBuf, &'static str>,
    loaded_tx: Sender<Loaded>,
    loaded_rx: Receiver<Loaded>,
    queue: Arc<Queue>,
    done_rx: Receiver<Done>,
    /// (size, scale) → cache key → resolved file.
    resolved: HashMap<(u32, u32), Resolved>,
    textures: HashMap<TexKey, Slot>,
    ready: usize,
    ppp: f32,
    tick: u64,
    palette: Option<Palette>,
    palette_ver: u64,
    /// Filespace's own icons by physical size, with the tick of their last use.
    own: HashMap<(OwnIcon, u32), (egui::TextureHandle, u64)>,
    /// Pixels of own icons drawn since the last frame.
    own_drawn: u32,
}

impl Drop for SystemIcons {
    fn drop(&mut self) {
        self.queue.shutdown.store(true, Ordering::Relaxed);
        self.queue.cv.notify_all();
    }
}

impl SystemIcons {
    /// Starts indexing `theme_name` (falls back to Adwaita / breeze / hicolor when it is not
    /// installed) on a background thread.
    pub fn new(ctx: egui::Context, theme_name: &str) -> SystemIcons {
        let queue = Arc::new(Queue {
            jobs: Mutex::new(Vec::new()),
            cv: Condvar::new(),
            shutdown: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
        });
        let (done_tx, done_rx) = crossbeam_channel::unbounded();
        for i in 0..WORKERS {
            let q = queue.clone();
            let tx = done_tx.clone();
            let c = ctx.clone();
            let _ = std::thread::Builder::new()
                .name(format!("filespace-icons-{i}"))
                .spawn(move || worker(q, tx, c));
        }
        let (loaded_tx, loaded_rx) = crossbeam_channel::unbounded();
        let ppp = ctx.pixels_per_point();
        let s = SystemIcons {
            ctx,
            requested: theme_name.to_string(),
            epoch: 0,
            index: None,
            mime: MimeDb::default(),
            mime_requested: false,
            specials: HashMap::new(),
            loaded_tx,
            loaded_rx,
            queue,
            done_rx,
            resolved: HashMap::new(),
            textures: HashMap::new(),
            ready: 0,
            ppp,
            tick: 0,
            palette: None,
            palette_ver: 0,
            own: HashMap::new(),
            own_drawn: 0,
        };
        s.load(|| {
            let places = crate::fs::mounts::user_places().into_iter();
            let icon = |(label, path): (String, _)| Some((path, special_folder_icon(&label)?));
            Loaded::Specials(places.filter_map(icon).collect())
        });
        s.load_index();
        s
    }

    fn load(&self, job: impl FnOnce() -> Loaded + Send + 'static) {
        let (tx, ctx) = (self.loaded_tx.clone(), self.ctx.clone());
        let _ = std::thread::Builder::new()
            .name("filespace-icon-index".into())
            .spawn(move || {
                let loaded = job();
                crate::ui::trim_heap();
                if tx.send(loaded).is_ok() {
                    crate::ui::wake::request(&ctx);
                }
            });
    }

    fn load_index(&self) {
        let (name, epoch) = (self.requested.clone(), self.epoch);
        self.load(move || Loaded::Index(epoch, ThemeIndex::build(&name)));
    }

    /// Switch icon theme (re-indexed in the background; textures are dropped once it is ready).
    #[allow(dead_code)] // called from app.rs once desktop settings are wired
    pub fn set_theme(&mut self, theme_name: &str) {
        if theme_name.is_empty() || theme_name == self.requested {
            return;
        }
        self.requested = theme_name.to_string();
        self.epoch += 1;
        self.load_index();
    }

    /// Colors for icons that use KDE color-scheme classes (Breeze / Papirus monochrome icons):
    /// the view's text and accent colors. Cheap to call every frame; on change those icons
    /// are re-rendered.
    pub fn set_palette(&mut self, text: egui::Color32, highlight: egui::Color32) {
        let p = Some(Palette { text, highlight });
        if p == self.palette {
            return;
        }
        self.palette = p;
        self.palette_ver += 1;
        let mut removed = 0;
        self.textures.retain(|_, s| match s {
            Slot::Ready {
                recolored: true, ..
            } => {
                removed += 1;
                false
            }
            _ => true,
        });
        self.ready -= removed;
    }

    /// Name of the theme in use (after fallback), once indexed.
    #[allow(dead_code)]
    pub fn theme_name(&self) -> Option<&str> {
        self.index.as_ref().map(|i| i.name.as_str())
    }

    /// Theme icon name (`folder-download` …) when `path` is home or one of the user's XDG folders.
    pub fn special_folder(&self, path: &Path) -> Option<&'static str> {
        self.specials.get(path).copied()
    }

    /// Icon for a file or folder at `px` logical pixels (rendered at px × pixels_per_point).
    /// `None` while loading or when the theme has no icon: draw a fallback glyph.
    /// `remote` marks a network mount point (`folder-remote`).
    pub fn entry_icon(&mut self, entry: &Entry, px: f32, remote: bool) -> Option<SysIcon> {
        self.index.as_ref()?;
        if entry.kind == EntryKind::File && !self.mime_requested {
            self.mime_requested = true;
            self.load(|| Loaded::Mime(MimeDb::load()));
        }
        let special = if entry.is_dir() {
            self.special_folder(&entry.path)
        } else {
            None
        };
        let key = entry_key(entry, &self.mime, special, remote);
        self.resolve_and_load(&key, px, |index, db, size, scale| {
            index.lookup_first(&names_for_key(&key, db), size, scale)
        })
    }

    /// One of Filespace's own icons. Drawn at once: each is one small SVG. Only when many large
    /// ones change size together, as while zooming, some are stretched for a few frames.
    pub fn own(&mut self, icon: OwnIcon, px: f32) -> Option<&egui::TextureHandle> {
        let mut px = bucket_for(px * self.ppp);
        if self.own_drawn > OWN_DRAWN_PER_FRAME && !self.own.contains_key(&(icon, px)) {
            let other = |size: &&u32| self.own.contains_key(&(icon, **size));
            if let Some(size) = BUCKETS.iter().rev().find(other) {
                px = *size;
                self.ctx.request_repaint();
            }
        }
        let (tex, last_used) = match self.own.entry((icon, px)) {
            hash_map::Entry::Occupied(e) => e.into_mut(),
            hash_map::Entry::Vacant(e) => {
                let image = icon.render(px).ok()?;
                self.own_drawn += px * px;
                let linear = egui::TextureOptions::LINEAR;
                let tex = self.ctx.load_texture("filespace-icon", image, linear);
                e.insert((tex, 0))
            }
        };
        *last_used = self.tick;
        Some(tex)
    }

    /// Icon by freedesktop name (e.g. "user-home-symbolic", "folder-download").
    /// Symbolic icons come back as white masks — paint them with a tint.
    #[allow(dead_code)]
    pub fn named(&mut self, name: &str, px: f32) -> Option<egui::TextureHandle> {
        self.named_icon(&[name], px).map(|i| i.tex)
    }

    /// First available of `names`; a missing `*-symbolic` name falls back to the regular icon
    /// of the same name (then `SysIcon::symbolic` is false: paint it untinted).
    pub fn named_icon(&mut self, names: &[&str], px: f32) -> Option<SysIcon> {
        self.index.as_ref()?;
        let key = format!("@{}", names.join("|"));
        self.resolve_and_load(&key, px, |index, _, size, scale| {
            index.lookup_symbolic(names, size, scale)
        })
    }

    fn resolve_and_load(
        &mut self,
        key: &str,
        px: f32,
        lookup: impl FnOnce(&ThemeIndex, &MimeDb, u32, u32) -> Option<Arc<Path>>,
    ) -> Option<SysIcon> {
        let index = self.index.clone()?;
        let size = px.round().max(1.0) as u32;
        let scale = self.ppp.ceil().max(1.0) as u32;
        let map = self.resolved.entry((size, scale)).or_default();
        let path = match map.get(key) {
            Some(p) => p.clone(),
            None => {
                if map.len() > 8192 {
                    map.clear();
                }
                let p = lookup(&index, &self.mime, size, scale);
                map.insert(key.to_string(), p.clone());
                p
            }
        }?;
        self.texture(path, bucket_for(px * self.ppp))
    }

    fn texture(&mut self, path: Arc<Path>, px: u32) -> Option<SysIcon> {
        let mask = is_symbolic_file(&path);
        let key = TexKey { path, px, mask };
        let tick = self.tick;
        match self.textures.get_mut(&key) {
            Some(Slot::Ready {
                icon, last_used, ..
            }) => {
                *last_used = tick;
                return Some(icon.clone());
            }
            Some(Slot::Failed) => return None,
            Some(Slot::Loading) => {}
            None => {
                self.textures.insert(key.clone(), Slot::Loading);
                let job = Job {
                    key: key.clone(),
                    epoch: self.epoch,
                    palette: self.palette,
                    palette_ver: self.palette_ver,
                };
                self.queue.jobs.lock().push(job);
                self.queue.cv.notify_one();
            }
        }
        // meanwhile, any other size of the same icon
        for b in BUCKETS {
            if b == px {
                continue;
            }
            let k = TexKey {
                path: key.path.clone(),
                px: b,
                mask,
            };
            if let Some(Slot::Ready {
                icon, last_used, ..
            }) = self.textures.get_mut(&k)
            {
                *last_used = tick;
                return Some(icon.clone());
            }
        }
        None
    }

    /// Upload finished rasterizations. Called once per frame (from `AssetCache::poll`).
    pub fn poll(&mut self) {
        self.ppp = self.ctx.pixels_per_point();
        self.tick += 1;
        self.own_drawn = 0;
        while let Ok(loaded) = self.loaded_rx.try_recv() {
            match loaded {
                Loaded::Specials(specials) => self.specials = specials,
                Loaded::Mime(mime) => self.mime = mime,
                Loaded::Index(epoch, _) if epoch != self.epoch => continue,
                Loaded::Index(_, index) => {
                    self.index = Some(Arc::new(index));
                    self.textures.clear();
                    self.ready = 0;
                    self.queue.jobs.lock().clear();
                    self.queue.epoch.store(self.epoch, Ordering::Relaxed);
                }
            }
            self.resolved.clear();
        }
        while let Ok(d) = self.done_rx.try_recv() {
            if d.epoch != self.epoch || !matches!(self.textures.get(&d.key), Some(Slot::Loading)) {
                continue;
            }
            match d.image {
                Ok((_, true)) if d.palette_ver != self.palette_ver => {
                    // rendered with an outdated palette: request again
                    self.textures.remove(&d.key);
                }
                Ok((img, recolored)) => {
                    let name = format!("sysicon:{}@{}", d.key.path.display(), d.key.px);
                    let tex = self
                        .ctx
                        .load_texture(name, img, egui::TextureOptions::LINEAR);
                    let icon = SysIcon {
                        tex,
                        symbolic: d.key.mask,
                    };
                    self.textures.insert(
                        d.key,
                        Slot::Ready {
                            icon,
                            last_used: self.tick,
                            recolored,
                        },
                    );
                    self.ready += 1;
                }
                Err(_) => {
                    self.textures.insert(d.key, Slot::Failed);
                }
            }
        }
        self.evict();
    }

    fn evict_own(&mut self) {
        let pixels = |(_, px): &(OwnIcon, u32)| px * px;
        let mut total: u32 = self.own.keys().map(pixels).sum();
        if total <= MAX_OWN_PIXELS {
            return;
        }
        let last_frame = self.tick.saturating_sub(1);
        let unused = self.own.iter().filter(|(_, (_, used))| *used < last_frame);
        let mut unused: Vec<_> = unused.map(|(key, (_, used))| (*used, *key)).collect();
        unused.sort_unstable_by_key(|(used, _)| *used);
        for (_, key) in unused {
            if total <= MAX_OWN_PIXELS {
                break;
            }
            total -= pixels(&key);
            self.own.remove(&key);
        }
    }

    /// LRU: keep at most [`MAX_TEXTURES`] ready textures (never ones used in the last frame).
    fn evict(&mut self) {
        self.evict_own();
        if self.ready <= MAX_TEXTURES {
            return;
        }
        let mut ready: Vec<(u64, TexKey)> = self
            .textures
            .iter()
            .filter_map(|(k, s)| match s {
                Slot::Ready { last_used, .. } => Some((*last_used, k.clone())),
                _ => None,
            })
            .collect();
        ready.sort_by_key(|(t, _)| *t);
        let keep_after = self.tick.saturating_sub(1);
        let target = MAX_TEXTURES * 9 / 10;
        for (t, k) in ready {
            if self.ready <= target || t >= keep_after {
                break;
            }
            self.textures.remove(&k);
            self.ready -= 1;
        }
    }
}

fn worker(q: Arc<Queue>, tx: Sender<Done>, ctx: egui::Context) {
    loop {
        let job = {
            let mut jobs = q.jobs.lock();
            loop {
                if q.shutdown.load(Ordering::Relaxed) {
                    return;
                }
                if let Some(j) = jobs.pop() {
                    break j;
                }
                q.cv.wait(&mut jobs);
            }
        };
        if job.epoch < q.epoch.load(Ordering::Relaxed) {
            continue;
        }
        let image = super::assets::contained(|| {
            rasterize(&job.key.path, job.key.px, job.key.mask, job.palette)
        });
        if tx
            .send(Done {
                key: job.key,
                epoch: job.epoch,
                palette_ver: job.palette_ver,
                image,
            })
            .is_err()
        {
            return;
        }
        crate::ui::wake::request(&ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("filespace-sysicons-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn touch(p: &Path) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"x").unwrap();
    }

    fn file(p: &Option<Arc<Path>>) -> String {
        let p = p.as_ref().expect("icon not found");
        let parts: Vec<_> = p
            .iter()
            .rev()
            .take(4)
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        parts.into_iter().rev().collect::<Vec<_>>().join("/")
    }

    /// Adwaita-like: Fixed 16x16 PNG dirs + Scalable SVG + symbolic, inheriting a legacy
    /// theme (which inherits the first one back: cycle) and hicolor.
    #[test]
    fn lookup_adwaita_like() {
        let root = tmp("adw");
        let user = root.join("user");
        let sys = root.join("sys");
        std::fs::create_dir_all(&user).unwrap();
        let adw = sys.join("Adw");
        std::fs::write(
            adw.join("index.theme").tap_dir(),
            "[Icon Theme]\nName=Adw\nInherits=Legacy,hicolor\nDirectories=16x16/places,scalable/places,symbolic/places,scalable/mimetypes\n\n\
             [16x16/places]\nSize=16\nType=Fixed\n\n[scalable/places]\nSize=128\nMinSize=8\nMaxSize=512\nType=Scalable\n\n\
             [symbolic/places]\nSize=16\nMinSize=8\nMaxSize=512\nType=Scalable\n\n[scalable/mimetypes]\nSize=128\nMinSize=8\nMaxSize=512\nType=Scalable\n",
        )
        .unwrap();
        touch(&adw.join("16x16/places/folder.png"));
        touch(&adw.join("scalable/places/folder.svg"));
        touch(&adw.join("scalable/places/folder-download.svg"));
        touch(&adw.join("symbolic/places/folder-symbolic.svg"));
        touch(&adw.join("scalable/mimetypes/text-x-generic.svg"));
        let legacy = sys.join("Legacy");
        std::fs::write(
            legacy.join("index.theme").tap_dir(),
            "[Icon Theme]\nName=Legacy\nInherits=Adw,hicolor\nDirectories=48x48/apps,32x32/mimetypes\n[48x48/apps]\nSize=48\nType=Threshold\n[32x32/mimetypes]\nSize=32\nType=Fixed\n",
        )
        .unwrap();
        touch(&legacy.join("48x48/apps/editor.png"));
        touch(&legacy.join("32x32/mimetypes/text-x-rust.png"));
        let hi = sys.join("hicolor");
        std::fs::write(hi.join("index.theme").tap_dir(), "[Icon Theme]\nName=Hicolor\nDirectories=scalable/apps\n[scalable/apps]\nSize=64\nMinSize=1\nMaxSize=256\nType=Scalable\n").unwrap();
        touch(&hi.join("scalable/apps/filespace.svg"));
        // a user-local addition to the system theme's directory is found too
        touch(&user.join("Adw/scalable/places/folder-music.svg"));
        let pix = root.join("pixmaps");
        touch(&pix.join("oldapp.png"));

        let idx = ThemeIndex::build_in("Adw", &[user.clone(), sys.clone()], Some(&pix));
        assert_eq!(idx.chain(), vec!["Adw", "Legacy", "hicolor"]);
        // exact Fixed match wins at 16@1 (first directory)
        assert_eq!(
            file(&idx.lookup("folder", 16, 1)),
            "Adw/16x16/places/folder.png"
        );
        // no Scale=2 dirs: closest distance -> the scalable SVG (distance 0) beats 16px PNG
        assert_eq!(
            file(&idx.lookup("folder", 16, 2)),
            "Adw/scalable/places/folder.svg"
        );
        assert_eq!(
            file(&idx.lookup("folder", 64, 1)),
            "Adw/scalable/places/folder.svg"
        );
        assert_eq!(
            file(&idx.lookup("folder-symbolic", 16, 1)),
            "Adw/symbolic/places/folder-symbolic.svg"
        );
        assert!(
            idx.lookup("folder-music", 32, 1)
                .unwrap()
                .starts_with(&user)
        );
        // inherited: Threshold 48±2, used for any size as closest
        assert_eq!(
            file(&idx.lookup("editor", 50, 1)),
            "Legacy/48x48/apps/editor.png"
        );
        assert_eq!(
            file(&idx.lookup("editor", 16, 1)),
            "Legacy/48x48/apps/editor.png"
        );
        assert_eq!(
            file(&idx.lookup("filespace", 32, 1)),
            "hicolor/scalable/apps/filespace.svg"
        );
        assert!(
            idx.lookup("oldapp", 32, 1)
                .unwrap()
                .ends_with("pixmaps/oldapp.png")
        );
        assert!(idx.lookup("nope", 16, 1).is_none());
        // GTK order: the main theme's generic icon beats a specific one in a parent theme
        assert_eq!(
            file(&idx.lookup_first(&["text-x-rust", "text-x-generic"], 32, 1)),
            "Adw/scalable/mimetypes/text-x-generic.svg"
        );
        assert_eq!(
            file(&idx.lookup_first(&["text-x-rust", "nothing"], 32, 1)),
            "Legacy/32x32/mimetypes/text-x-rust.png"
        );
        // a theme that only has folders in another color
        let sand = sys.join("Sand");
        std::fs::write(
            sand.join("index.theme").tap_dir(),
            "[Icon Theme]\nName=Sand\nInherits=Adw,hicolor\nDirectories=places/16\n[places/16]\nSize=16\nType=Fixed\n",
        )
        .unwrap();
        touch(&sand.join("places/16/folder.png"));
        touch(&sand.join("places/16/user-home.png"));
        let sand = ThemeIndex::build_in("Sand", std::slice::from_ref(&sys), None);
        for (names, found) in [
            (
                &["folder-symbolic"][..],
                "Adw/symbolic/places/folder-symbolic.svg",
            ),
            (
                &["folder-music-symbolic", "folder-symbolic"],
                "Adw/symbolic/places/folder-symbolic.svg",
            ),
            (&["user-home-symbolic"], "Sand/places/16/user-home.png"),
        ] {
            assert_eq!(file(&sand.lookup_symbolic(names, 16, 1)), found);
        }
        // missing theme falls back to an installed default (none here) -> hicolor
        let idx = ThemeIndex::build_in("NotInstalled", std::slice::from_ref(&sys), None);
        assert_eq!(idx.name, "hicolor");
        let _ = std::fs::remove_dir_all(root);
    }

    /// Breeze-like: per-size Fixed/Threshold dirs, `ScaledDirectories` with `@2x` symlinked
    /// to the 1x dir, `mimetypes/64` Scalable 64..256, icons that are symlinks (Papirus).
    #[test]
    fn lookup_breeze_like() {
        let root = tmp("breeze");
        let b = root.join("Brz");
        std::fs::write(
            b.join("index.theme").tap_dir(),
            "[Icon Theme]\nName=Brz\nInherits=hicolor\nDirectories=places/16,places/32,places/64,mimetypes/16,mimetypes/64\n\
             ScaledDirectories=places/16@2x,mimetypes/16@2x\n\
             [places/16]\nSize=16\nType=Fixed\n[places/16@2x]\nSize=16\nScale=2\nType=Fixed\n\
             [places/32]\nSize=32\nType=Threshold\nThreshold=4\n[places/64]\nSize=64\nType=Fixed\n\
             [mimetypes/16]\nSize=16\nType=Fixed\n[mimetypes/16@2x]\nSize=16\nScale=2\nType=Fixed\n\
             [mimetypes/64]\nSize=64\nMinSize=64\nMaxSize=256\nType=Scalable\n",
        )
        .unwrap();
        touch(&b.join("places/16/folder.svg"));
        std::os::unix::fs::symlink("16", b.join("places/16@2x")).unwrap();
        touch(&b.join("places/32/folder.svg"));
        touch(&b.join("places/64/folder.svg"));
        touch(&b.join("mimetypes/16/text-plain.svg"));
        std::os::unix::fs::symlink("16", b.join("mimetypes/16@2x")).unwrap();
        touch(&b.join("mimetypes/64/text-plain.svg"));
        std::os::unix::fs::symlink("text-plain.svg", b.join("mimetypes/64/text-x-generic.svg"))
            .unwrap();
        let idx = ThemeIndex::build_in("Brz", std::slice::from_ref(&root), None);
        assert_eq!(idx.chain(), vec!["Brz"]); // no hicolor installed in this fake root
        assert_eq!(
            file(&idx.lookup("folder", 16, 1)),
            "Brz/places/16/folder.svg"
        );
        assert_eq!(
            file(&idx.lookup("folder", 16, 2)),
            "Brz/places/16@2x/folder.svg"
        );
        // Threshold 32±4
        assert_eq!(
            file(&idx.lookup("folder", 35, 1)),
            "Brz/places/32/folder.svg"
        );
        // 40: no exact; distances 32-dir: 4, 64-dir: 24
        assert_eq!(
            file(&idx.lookup("folder", 40, 1)),
            "Brz/places/32/folder.svg"
        );
        assert_eq!(
            file(&idx.lookup("folder", 96, 1)),
            "Brz/places/64/folder.svg"
        );
        assert_eq!(
            file(&idx.lookup("text-plain", 128, 1)),
            "Brz/mimetypes/64/text-plain.svg"
        );
        assert_eq!(
            file(&idx.lookup("text-plain", 24, 1)),
            "Brz/mimetypes/16/text-plain.svg"
        );
        assert_eq!(
            file(&idx.lookup("text-x-generic", 64, 1)),
            "Brz/mimetypes/64/text-x-generic.svg"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// Smoke test against the installed themes (skipped when they are absent).
    #[test]
    fn installed_themes() {
        let bases = icon_base_dirs();
        for theme in ["Adwaita", "breeze", "Papirus"] {
            if !theme_exists(theme, &bases) {
                continue;
            }
            let idx = ThemeIndex::build(theme);
            assert_eq!(idx.name, theme);
            assert_eq!(idx.chain().last(), Some(&"hicolor"));
            for name in ["folder", "text-x-generic", "folder-download"] {
                for (size, scale) in [(16, 1), (16, 2), (64, 1), (96, 2)] {
                    assert!(
                        idx.lookup(name, size, scale).is_some(),
                        "{theme}: {name} @{size}x{scale}"
                    );
                }
            }
            let p = idx.lookup("folder", 64, 1).unwrap();
            assert!(rasterize(&p, 64, false, None).is_ok(), "{}", p.display());
        }
    }

    #[test]
    fn dir_distance() {
        let d = DirInfo {
            size: 48,
            min: 48,
            max: 48,
            threshold: 2,
            scale: 1,
            kind: DirType::Threshold,
        };
        assert!(d.matches(46, 1) && d.matches(50, 1) && !d.matches(51, 1) && !d.matches(48, 2));
        assert_eq!(d.distance(40, 1), 6);
        let f = DirInfo {
            size: 16,
            min: 16,
            max: 16,
            threshold: 2,
            scale: 2,
            kind: DirType::Fixed,
        };
        assert_eq!(f.distance(16, 2), 0);
        assert_eq!(f.distance(16, 1), 16);
    }

    fn db() -> MimeDb {
        let mut db = MimeDb::default();
        db.add_globs2(
            "# comment\n50:text/rust:*.rs\n50:application/x-compressed-tar:*.tar.gz\n50:application/gzip:*.gz\n\
             50:text/x-makefile:makefile\n50:image/png:*.png\n10:text/x-readme:readme*\n50:application/pdf:*.pdf\n\
             50:application/x-shellscript:*.sh\n",
        );
        add_pairs(
            &mut db.generic,
            "application/x-compressed-tar:package-x-generic\napplication/pdf:x-office-document\napplication/x-shellscript:text-x-script\n",
            ':',
        );
        add_pairs(&mut db.icons, "application/x-special:special-icon\n", ':');
        add_pairs(&mut db.aliases, "application/x-pdf application/pdf\n", ' ');
        db
    }

    fn entry(name: &str, kind: EntryKind, mode: u32) -> Entry {
        let mut e =
            crate::ui::goto::fake_entry(Path::new(&format!("/x/{name}")), kind == EntryKind::Dir);
        e.kind = kind;
        e.mode = mode;
        e
    }

    fn names(e: &Entry, db: &MimeDb) -> Vec<String> {
        names_for_key(&entry_key(e, db, None, false), db)
    }

    #[test]
    fn mime_candidates() {
        let db = db();
        assert_eq!(db.icon_names("text/rust"), ["text-rust", "text-x-generic"]);
        assert_eq!(
            db.icon_names("application/pdf"),
            [
                "application-pdf",
                "x-office-document",
                "application-x-generic"
            ]
        );
        assert_eq!(
            db.icon_names("application/x-special"),
            [
                "special-icon",
                "application-x-special",
                "application-x-generic"
            ]
        );
        assert_eq!(
            db.icon_names("image/png"),
            ["image-png", "image-x-generic", "application-x-generic"]
        );
        let f = |n: &str| names(&entry(n, EntryKind::File, 0o644), &db);
        assert_eq!(f("main.RS"), ["text-rust", "text-x-generic"]);
        assert_eq!(
            f("a.tar.gz"),
            [
                "application-x-compressed-tar",
                "package-x-generic",
                "application-x-generic"
            ]
        );
        assert_eq!(f("b.gz"), ["application-gzip", "application-x-generic"]);
        assert_eq!(f("Makefile"), ["text-x-makefile", "text-x-generic"]);
        assert_eq!(
            f("run.sh"),
            [
                "application-x-shellscript",
                "text-x-script",
                "application-x-generic"
            ]
        );
        // mime_guess fallback for types missing from globs
        assert_eq!(f("song.mp3")[0], "audio-mpeg");
        // unknown types: no extension -> text, executable -> application-x-executable
        assert_eq!(f("LICENSE"), ["text-x-generic", "application-x-generic"]);
        assert_eq!(
            names(&entry("tool", EntryKind::File, 0o755), &db)[0],
            "application-x-executable"
        );
        assert_eq!(
            names(&entry("blob.zzqx", EntryKind::File, 0o644), &db),
            ["application-x-generic"]
        );
        assert_eq!(
            names(&entry("dangling", EntryKind::BrokenLink, 0), &db)[0],
            "inode-symlink"
        );
        assert_eq!(
            names(&entry("dir", EntryKind::Dir, 0o755), &db),
            ["folder", "inode-directory"]
        );
        // keys are shared per type, not per name
        assert_eq!(
            entry_key(&entry("x.rs", EntryKind::File, 0), &db, None, false),
            entry_key(&entry("y.rs", EntryKind::File, 0), &db, None, false)
        );
    }

    #[test]
    fn special_folders() {
        let db = db();
        assert_eq!(special_folder_icon("Downloads"), Some("folder-download"));
        assert_eq!(special_folder_icon("Home"), Some("user-home"));
        assert_eq!(special_folder_icon("Public"), Some("folder-publicshare"));
        assert_eq!(special_folder_icon("Trash"), Some("user-trash"));
        assert_eq!(special_folder_icon("Stuff"), None);
        let d = entry("Downloads", EntryKind::Dir, 0o755);
        assert_eq!(
            names_for_key(&entry_key(&d, &db, Some("folder-download"), false), &db),
            ["folder-download", "folder", "inode-directory"]
        );
        assert_eq!(
            names_for_key(&entry_key(&d, &db, None, true), &db)[0],
            "folder-remote"
        );
        assert!(is_network_fs("fuse.sshfs") && is_network_fs("nfs4") && !is_network_fs("ext4"));
    }

    #[test]
    fn own_icons_stand_in_for_other_sizes_and_the_oldest_are_dropped() {
        let ctx = egui::Context::default();
        let mut icons = SystemIcons::new(ctx.clone(), "none");
        let files = &FileIcon::ALL[..12];
        let draw = |icons: &mut SystemIcons, px: u32| -> Vec<usize> {
            icons.poll();
            let mut size = |(file, _): &(FileIcon, _)| {
                icons.own(OwnIcon::File(*file), px as f32).unwrap().size()[0]
            };
            files.iter().map(&mut size).collect()
        };
        // The first view is sharp at once, whatever it takes.
        assert_eq!(draw(&mut icons, 192), [192; 12]);
        // After zooming, the others follow within a few frames.
        let first = draw(&mut icons, 256);
        assert!(first.contains(&256) && first.contains(&192), "{first:?}");
        for _ in 0..3 {
            draw(&mut icons, 256);
        }
        assert_eq!(draw(&mut icons, 256), [256; 12]);
        // What is on screen stays, even above the limit. All others went.
        icons.poll();
        let sizes: Vec<u32> = icons.own.keys().map(|(_, px)| *px).collect();
        assert!(
            sizes.iter().filter(|px| **px == 256).count() == 12,
            "{sizes:?}"
        );
        // Then the oldest go until the rest fits.
        draw(&mut icons, 16);
        icons.poll();
        icons.poll();
        let pixels: u32 = icons.own.keys().map(|(_, px)| px * px).sum();
        assert!(
            (MAX_OWN_PIXELS / 2..=MAX_OWN_PIXELS).contains(&pixels),
            "{pixels}"
        );
        let small = icons.own.keys().filter(|(_, px)| *px == 16).count();
        assert_eq!(small, 12);
        ctx.tex_manager().write().take_delta().clear();
    }

    #[test]
    fn rasterizes_svg_and_masks_symbolic() {
        let d = tmp("raster");
        let p = d.join("x-symbolic.svg");
        std::fs::write(&p, r##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="8"><rect width="16" height="8" fill="#2e3436"/></svg>"##).unwrap();
        assert!(is_symbolic_file(&p));
        let (img, _) = rasterize(&p, 32, true, None).unwrap();
        assert_eq!(img.size, [32, 16]);
        assert_eq!(img.pixels[40], egui::Color32::WHITE);
        let (img, recolored) = rasterize(&p, 32, false, None).unwrap();
        assert!(!recolored);
        assert_eq!(img.pixels[40], egui::Color32::from_rgb(0x2e, 0x34, 0x36));
        // Breeze-style stylesheet icon: ColorScheme-Text recolored with the palette
        let k = d.join("folder.svg");
        std::fs::write(
            &k,
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><defs><style type="text/css" id="current-color-scheme">
            .ColorScheme-Text { color:#232629; } .ColorScheme-NegativeText { color:#da4453; }</style></defs>
            <rect width="16" height="16" style="fill:currentColor" class="ColorScheme-Text"/></svg>"##,
        )
        .unwrap();
        let pal = Palette {
            text: egui::Color32::from_rgb(200, 210, 220),
            highlight: egui::Color32::BLUE,
        };
        let (img, recolored) = rasterize(&k, 16, false, Some(pal)).unwrap();
        assert!(recolored);
        assert_eq!(img.pixels[20], pal.text);
        assert!(
            recolor_css(
                ".ColorScheme-NegativeText{color:red}",
                "ColorScheme-Text",
                pal.text
            )
            .contains("red")
        );
        assert_eq!(bucket_for(17.0), 20);
        assert_eq!(bucket_for(16.0), 16);
        assert_eq!(bucket_for(5000.0), 768);
        let _ = std::fs::remove_dir_all(d);
    }

    trait TapDir {
        fn tap_dir(self) -> Self;
    }
    impl TapDir for PathBuf {
        /// Create the parent directory, return self.
        fn tap_dir(self) -> Self {
            std::fs::create_dir_all(self.parent().unwrap()).unwrap();
            self
        }
    }
}
