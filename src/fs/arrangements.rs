//! Folder-local item order. The vector of folders runs from least to most recently used.
use super::canvas::Canvas;
use crate::model::{Entry, ScanState};
use crate::workspace::Tab;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

const MAX_FOLDERS: usize = 2_000;
pub const MAX_ITEMS: usize = 20_000;
const MAX_BYTES: u64 = 192 << 20;

pub fn path() -> Option<PathBuf> {
    Some(dirs::data_dir()?.join("filespace/arrangements.json"))
}

// Common UTF-8 paths stay human readable. Hex-escape the entire name if it
// starts with our sentinel or contains bytes that JSON strings cannot represent.
pub(super) fn key(p: &OsStr) -> String {
    if let Some(s) = p.to_str()
        && !s.starts_with('#')
    {
        return s.into();
    }
    use std::fmt::Write;
    let mut s = String::from("#");
    for b in p.as_bytes() {
        write!(s, "{b:02x}").unwrap();
    }
    s
}

fn decode(s: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let Some(hex) = s.strip_prefix('#') else {
        return (!s.as_bytes().contains(&0)).then(|| s.into());
    };
    let bytes = hex
        .as_bytes()
        .chunks(2)
        .map(|p| {
            if p.len() != 2 {
                return None;
            }
            u8::from_str_radix(std::str::from_utf8(p).ok()?, 16).ok()
        })
        .collect::<Option<Vec<_>>>()?;
    if bytes.contains(&0) {
        return None;
    }
    let path: PathBuf = std::ffi::OsString::from_vec(bytes).into();
    // Reject aliases that cannot match the keys produced for directory entries.
    (key(path.as_os_str()) == s).then_some(path)
}

pub(super) fn valid_name(s: &str) -> bool {
    decode(s).is_some_and(|p| p.file_name() == Some(p.as_os_str()))
}

/// Whether other files are shown than those of the folder, or only some of them.
pub fn filtered(tab: &Tab) -> bool {
    tab.query.flatten
        || !tab.query.text.trim().is_empty()
        || tab.query.types.is_some()
        || !tab.query.show_files
        || !tab.query.show_folders
}

pub fn unavailable(tab: &Tab) -> Option<&'static str> {
    if super::starred::is_virtual(&tab.location) || super::trash::is_trash_dir(&tab.location) {
        Some("Choose a regular folder to arrange items.")
    } else if filtered(tab) {
        Some("Clear the filters and turn off Expand to arrange items.")
    } else if tab.listing.entries.len() > MAX_ITEMS {
        Some(
            "This folder has more than 20,000 files and folders, so free placement and manual order \
             don't work here.",
        )
    } else if tab.listing.state != ScanState::Done || tab.listing.error_count != 0 {
        Some("A complete folder listing is needed to arrange items.")
    } else {
        None
    }
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
struct Folder {
    path: String,
    order: Vec<String>,
    /// Source slots carried into a folder before its first complete listing.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    slots: BTreeMap<String, usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    canvas: Option<Canvas>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Arrangements {
    version: u32,
    folders: Vec<Folder>,
    #[serde(skip)]
    pub dirty: bool,
    #[serde(skip)]
    newer: bool,
    #[serde(skip)]
    edited: HashSet<String>,
    #[serde(skip)]
    accessed: HashSet<String>,
}

/// Keep fsync, backup and cross-window locking off the rendering thread.
#[derive(Default)]
pub struct Writer {
    pending: Option<PendingWrite>,
}

struct PendingWrite {
    worker: std::thread::JoinHandle<io::Result<()>>,
    edited: HashSet<String>,
    accessed: HashSet<String>,
}

impl Writer {
    pub fn flush(&mut self, store: &mut Arrangements, path: &Path, wait: bool) -> io::Result<()> {
        if self
            .pending
            .as_ref()
            .is_some_and(|p| wait || p.worker.is_finished())
        {
            let p = self.pending.take().unwrap();
            let result = p
                .worker
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("arrangement writer stopped")));
            if let Err(e) = result {
                store.edited.extend(p.edited);
                store.accessed.extend(p.accessed);
                store.dirty = true;
                if !wait {
                    return Err(e);
                }
            }
        }
        if !store.dirty || self.pending.is_some() {
            return Ok(());
        }
        if wait {
            return store.save(path);
        }
        let folders = store
            .folders
            .iter()
            .filter_map(|f| {
                if store.edited.contains(&f.path) {
                    Some(f.clone())
                } else if store.accessed.contains(&f.path) {
                    Some(Folder {
                        path: f.path.clone(),
                        ..Default::default()
                    })
                } else {
                    None
                }
            })
            .collect();
        let mut batch = Arrangements {
            folders,
            edited: store.edited.clone(),
            accessed: store.accessed.clone(),
            newer: store.newer,
            ..Default::default()
        };
        let path = path.to_owned();
        let worker = std::thread::Builder::new()
            .name("filespace-arrangements".into())
            .spawn(move || batch.save(&path))?;
        self.pending = Some(PendingWrite {
            worker,
            edited: std::mem::take(&mut store.edited),
            accessed: std::mem::take(&mut store.accessed),
        });
        store.dirty = false;
        Ok(())
    }

    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }
}

impl Default for Arrangements {
    fn default() -> Self {
        Self {
            version: 2,
            folders: vec![],
            dirty: false,
            newer: false,
            edited: Default::default(),
            accessed: Default::default(),
        }
    }
}

impl Arrangements {
    pub fn load(path: &Path) -> Self {
        let read = || -> Option<Self> {
            let meta = std::fs::symlink_metadata(path).ok()?;
            if !meta.is_file() || meta.len() > MAX_BYTES {
                return None;
            }
            let f = std::fs::File::open(path).ok()?;
            let mut s = Vec::new();
            f.take(MAX_BYTES + 1).read_to_end(&mut s).ok()?;
            if s.len() as u64 > MAX_BYTES {
                return None;
            }
            #[derive(Deserialize)]
            struct Version {
                version: u32,
            }
            if !matches!(serde_json::from_slice::<Version>(&s).ok()?.version, 1 | 2) {
                return Some(Self {
                    newer: true,
                    ..Default::default()
                });
            }
            let mut store: Self = serde_json::from_slice(&s).ok()?;
            store.version = 2;
            let mut seen = HashSet::new();
            store.folders.retain(|f| {
                f.order.len() + f.slots.len() <= MAX_ITEMS
                    && f.slots.iter().all(|(n, i)| valid_name(n) && *i < MAX_ITEMS)
                    && decode(&f.path).is_some_and(|p| p.is_absolute())
                    && f.order.iter().all(|n| valid_name(n))
                    && f.canvas.as_ref().is_none_or(Canvas::valid)
                    && seen.insert(f.path.clone())
            });
            store.trim();
            Some(store)
        };
        read().unwrap_or_default()
    }

    pub fn save(&mut self, path: &Path) -> io::Result<()> {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("missing arrangements directory"))?;
        std::fs::create_dir_all(parent)?;
        // Separate Filespace windows may edit different folders between flushes.
        let lock = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("lock"))?;
        lock.lock()?;
        if std::fs::symlink_metadata(path).is_ok_and(|m| !m.is_file() || m.len() > MAX_BYTES) {
            return Err(io::Error::other(
                "existing arrangements file exceeds limits or is not a regular file",
            ));
        }
        let mut disk = Self::load(path);
        if self.newer || disk.newer {
            return Err(io::Error::other(
                "a newer version of the arrangements file exists",
            ));
        }
        disk.folders.retain(|f| !self.edited.contains(&f.path));
        for local in &self.folders {
            if self.edited.contains(&local.path) {
                disk.folders.push(local.clone());
            } else if self.accessed.contains(&local.path)
                && let Some(i) = disk.folders.iter().position(|f| f.path == local.path)
            {
                let f = disk.folders.remove(i);
                disk.folders.push(f);
            }
        }
        disk.trim();
        crate::config::save_json(path, &disk)?;
        *self = disk;
        Ok(())
    }

    fn trim(&mut self) {
        // Bound total memory and pretty-printed JSON size as well as each folder.
        let (mut bytes, mut count) = (0, 0);
        let keep = self
            .folders
            .iter()
            .rev()
            .take(MAX_FOLDERS)
            .take_while(|f| {
                bytes += f.path.len() + f.order.iter().map(String::len).sum::<usize>();
                count += f.order.len() + f.slots.len();
                bytes += f.slots.keys().map(String::len).sum::<usize>();
                if let Some(canvas) = &f.canvas {
                    count += canvas.points.len();
                    bytes += canvas.points.keys().map(String::len).sum::<usize>();
                }
                bytes <= 24 << 20 && count <= 200_000
            })
            .count();
        self.folders.drain(..self.folders.len() - keep);
    }

    fn index(&self, dir: &Path) -> Option<usize> {
        let path = key(dir.as_os_str());
        self.folders.iter().position(|f| f.path == path)
    }

    pub fn ranks(&self, dir: &Path) -> HashMap<PathBuf, usize> {
        self.index(dir)
            .into_iter()
            .flat_map(|i| self.folders[i].order.iter().enumerate())
            .filter_map(|(i, n)| Some((decode(n)?, i)))
            .collect()
    }

    pub fn reconcile(&mut self, dir: &Path, entries: &[Entry]) {
        let Some(i) = self.index(dir) else { return };
        if entries.len() > MAX_ITEMS {
            return;
        }
        let mut f = self.folders.remove(i);
        let mut next = if f.order.is_empty() && f.slots.is_empty() {
            vec![]
        } else {
            reconcile(&f.order, entries)
        };
        if !f.slots.is_empty() {
            let mut placed = Vec::new();
            next.retain(|n| {
                if let Some(&slot) = f.slots.get(n) {
                    placed.push((slot, n.clone()));
                    false
                } else {
                    true
                }
            });
            placed.sort_unstable();
            for (slot, n) in placed {
                next.insert(slot.min(next.len()), n);
            }
            f.slots.clear();
            self.dirty = true;
            self.edited.insert(f.path.clone());
        }
        if let Some(canvas) = &mut f.canvas
            && canvas.reconcile(entries, true)
        {
            self.edited.insert(f.path.clone());
            self.dirty = true;
        }
        if next != f.order {
            self.edited.insert(f.path.clone());
            self.dirty = true;
        }
        if i != self.folders.len() {
            self.accessed.insert(f.path.clone());
            self.dirty = true;
        }
        f.order = next;
        self.folders.push(f);
        self.trim();
    }

    /// The anchor is the next visible item, or None for the end. Hidden names
    /// retain their relative order even when they are absent from the view.
    pub fn reorder(
        &mut self,
        dir: &Path,
        entries: &[Entry],
        paths: &[PathBuf],
        before: Option<&Path>,
    ) -> bool {
        if entries.len() > MAX_ITEMS
            || paths.is_empty()
            || paths.iter().any(|p| p.parent() != Some(dir))
        {
            return false;
        }
        let idx = self.index(dir);
        let order = reconcile(
            idx.map_or(&[], |i| self.folders[i].order.as_slice()),
            entries,
        );
        let selected = paths
            .iter()
            .filter_map(|p| p.file_name().map(key))
            .collect();
        let anchor = before.and_then(Path::file_name).map(key);
        let next = insert(&order, &selected, anchor.as_deref());
        if next == order {
            return false;
        }
        let canvas = idx.and_then(|i| self.folders.remove(i).canvas);
        self.edited.insert(key(dir.as_os_str()));
        self.folders.push(Folder {
            path: key(dir.as_os_str()),
            order: next,
            slots: Default::default(),
            canvas,
        });
        self.trim();
        self.dirty = true;
        true
    }

    pub fn canvas(&self, dir: &Path) -> Option<&Canvas> {
        self.folders.get(self.index(dir)?)?.canvas.as_ref()
    }

    pub fn set_canvas(&mut self, dir: &Path, canvas: Canvas) {
        if self.canvas(dir) == Some(&canvas) || !canvas.valid() {
            return;
        }
        let mut f = self
            .index(dir)
            .map(|i| self.folders.remove(i))
            .unwrap_or_else(|| Folder {
                path: key(dir.as_os_str()),
                ..Default::default()
            });
        f.canvas = Some(canvas);
        self.edited.insert(f.path.clone());
        self.folders.push(f);
        self.trim();
        self.dirty = true;
    }

    /// Apply a batch simultaneously, including swaps and arrangements in descendants.
    pub fn remap(&mut self, moves: &[(PathBuf, PathBuf)]) {
        if moves.is_empty() || self.folders.is_empty() {
            return;
        }
        let map: HashMap<&Path, &Path> = moves
            .iter()
            .map(|(to, from)| (from.as_path(), to.as_path()))
            .collect();
        let mapped = |p: &Path| {
            p.ancestors().find_map(|parent| {
                let to = *map.get(parent)?;
                if p == parent {
                    Some(to.to_owned())
                } else {
                    Some(to.join(p.strip_prefix(parent).ok()?))
                }
            })
        };
        let parents: HashSet<_> = map.keys().filter_map(|p| p.parent()).collect();
        let destinations: HashSet<_> = map.values().copied().collect();
        let destination_parents: HashSet<_> =
            destinations.iter().filter_map(|p| p.parent()).collect();
        // load validates every retained folder path and every name in order,
        // slots and canvas.points. In-memory edits encode filesystem names with key.
        self.folders.retain(|f| {
            let path = decode(&f.path).unwrap();
            let replaced =
                path.ancestors().any(|a| destinations.contains(a)) && mapped(&path).is_none();
            if replaced {
                self.edited.insert(f.path.clone());
                self.dirty = true;
            }
            !replaced
        });
        let mut incoming = Vec::new();
        let mut incoming_points = BTreeMap::<PathBuf, (Canvas, Vec<_>)>::new();
        for f in &mut self.folders {
            let dir = decode(&f.path).unwrap();
            let dest = mapped(&dir).unwrap_or_else(|| dir.clone());
            if dest != dir {
                self.edited.insert(f.path.clone());
                f.path = key(dest.as_os_str());
                self.edited.insert(f.path.clone());
                self.dirty = true;
            }
            if !parents.contains(dir.as_path()) && !destination_parents.contains(dest.as_path()) {
                continue;
            }
            enum ItemChange<'a> {
                Keep,
                Overwritten,
                Move(&'a Path, &'a OsStr),
            }
            let mut changed = false;
            let mut item_change = |n: &str| {
                let name = decode(n).unwrap();
                // Look up the original source first: a destination in a swap or
                // chain still owns its slot until its own move is applied.
                let change = match map.get(dir.join(&name).as_path()) {
                    Some(to) => match (to.parent(), to.file_name()) {
                        (Some(parent), Some(name)) => ItemChange::Move(parent, name),
                        _ => ItemChange::Keep,
                    },
                    None if destinations.contains(dest.join(name).as_path()) => {
                        ItemChange::Overwritten
                    }
                    None => ItemChange::Keep,
                };
                changed |= !matches!(change, ItemChange::Keep);
                change
            };
            if let Some(canvas) = &mut f.canvas {
                let mut renamed = Vec::new();
                canvas.points.retain(|n, point| {
                    let (parent, name) = match item_change(n) {
                        ItemChange::Keep => return true,
                        ItemChange::Overwritten => return false,
                        ItemChange::Move(parent, name) => (parent, name),
                    };
                    if parent == dest {
                        renamed.push((key(name), *point));
                    } else {
                        let (_, points) =
                            incoming_points.entry(parent.to_owned()).or_insert_with(|| {
                                let mut base = Canvas::empty(canvas.columns, canvas.stretch);
                                base.snap = canvas.snap;
                                (base, Vec::new())
                            });
                        points.push((key(name), *point));
                    }
                    false
                });
                canvas.points.extend(renamed);
            }
            let mut renamed = BTreeMap::new();
            f.slots.retain(|n, slot| {
                let (parent, name) = match item_change(n) {
                    ItemChange::Keep => return true,
                    ItemChange::Overwritten => return false,
                    ItemChange::Move(parent, name) => (parent, name),
                };
                if parent == dest {
                    renamed.insert(key(name), *slot);
                } else {
                    incoming.push((parent.to_owned(), *slot, key(name)));
                }
                false
            });
            f.slots.extend(renamed);
            let mut slot = 0;
            f.order.retain_mut(|n| {
                let index = slot;
                slot += 1;
                let (parent, name) = match item_change(n) {
                    ItemChange::Keep => return true,
                    ItemChange::Overwritten => return false,
                    ItemChange::Move(parent, name) => (parent, name),
                };
                if parent == dest {
                    *n = key(name);
                    true
                } else {
                    incoming.push((parent.to_owned(), index, key(name)));
                    false
                }
            });
            if changed {
                self.edited.insert(f.path.clone());
                self.dirty = true;
            }
        }
        for (dir, (base, points)) in incoming_points {
            let f = self.folder_for_move(&dir);
            f.canvas.get_or_insert(base).receive(points);
        }
        incoming.sort_by_key(|(_, slot, _)| *slot);
        for (dir, slot, name) in incoming {
            let f = self.folder_for_move(&dir);
            if f.order.is_empty() {
                if f.slots.len() < MAX_ITEMS {
                    f.slots.insert(name, slot);
                }
            } else if f.order.len() < MAX_ITEMS {
                f.order.retain(|n| n != &name);
                f.order.insert(slot.min(f.order.len()), name);
            }
        }
        self.trim();
    }

    fn folder_for_move(&mut self, dir: &Path) -> &mut Folder {
        let path = key(dir.as_os_str());
        self.edited.insert(path.clone());
        let i = self.index(dir).unwrap_or_else(|| {
            self.folders.push(Folder {
                path,
                ..Default::default()
            });
            self.folders.len() - 1
        });
        &mut self.folders[i]
    }
}

fn reconcile(old: &[String], entries: &[Entry]) -> Vec<String> {
    let mut names: HashMap<_, _> = entries
        .iter()
        .filter_map(|e| Some((key(e.path.file_name()?), e)))
        .collect();
    let mut order: Vec<_> = old
        .iter()
        .filter(|n| names.remove(*n).is_some())
        .cloned()
        .collect();
    let mut new: Vec<_> = names.into_iter().collect();
    new.sort_unstable_by(|(_, a), (_, b)| {
        crate::query::natural_cmp(&a.name, &b.name).then_with(|| a.path.cmp(&b.path))
    });
    order.extend(new.into_iter().map(|(name, _)| name));
    order
}

fn insert(order: &[String], selected: &HashSet<String>, anchor: Option<&str>) -> Vec<String> {
    let gap = anchor
        .and_then(|a| order.iter().position(|n| n == a))
        .unwrap_or(order.len());
    let keep = |n: &&String| !selected.contains(*n);
    order[..gap]
        .iter()
        .filter(keep)
        .chain(order.iter().filter(|n| selected.contains(*n)))
        .chain(order[gap..].iter().filter(keep))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn listing(dir: &Path) -> Vec<Entry> {
        fs::read_dir(dir)
            .unwrap()
            .map(|ent| Entry::from_path(&ent.unwrap().path()).unwrap())
            .collect()
    }

    fn names(store: &Arrangements, dir: &Path) -> Vec<String> {
        store.folders[store.index(dir).unwrap()].order.clone()
    }

    #[test]
    fn a_folder_with_too_many_files_cannot_be_arranged() {
        let entry = Entry::from_path(Path::new("/")).unwrap();
        let mut tab = Tab::new("/".into(), Default::default());
        tab.listing.state = ScanState::Done;
        for (count, too_many) in [(MAX_ITEMS, false), (MAX_ITEMS + 1, true)] {
            tab.listing.entries = vec![entry.clone(); count].into();
            let reason = unavailable(&tab).unwrap_or_default();
            assert_eq!(reason.contains("more than 20,000 files"), too_many);
            assert_eq!(!reason.is_empty(), too_many);
        }
    }

    #[test]
    fn reconcile_is_lazy_and_appends_new_names_after_the_survivors() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        for n in ["a", "b", "c", "d"] {
            fs::write(dir.join(n), "").unwrap();
        }
        let entries = listing(dir);
        let mut store = Arrangements::default();
        store.reconcile(dir, &entries);
        assert!(store.folders.is_empty());
        assert!(!store.reorder(dir, &entries, &[dir.join("a")], Some(&dir.join("b"))));
        assert!(store.reorder(
            dir,
            &entries,
            &[dir.join("d"), dir.join("b")],
            Some(&dir.join("a"))
        ));
        assert_eq!(names(&store, dir), ["b", "d", "a", "c"]);
        fs::remove_file(dir.join("a")).unwrap();
        for n in ["x11", "x2"] {
            fs::write(dir.join(n), "").unwrap();
        }
        store.reconcile(dir, &listing(dir));
        assert_eq!(names(&store, dir), ["b", "d", "c", "x2", "x11"]);
    }

    #[test]
    fn atomic_merge_roundtrip_limits_and_future_versions() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store.json");
        let mut first = Arrangements::load(&path);
        let mut second = Arrangements::load(&path);
        for (dir, store) in [("one", &mut first), ("two", &mut second)] {
            let dir = tmp.path().join(dir);
            fs::create_dir(&dir).unwrap();
            let raw = OsStr::from_bytes(b"bad\xff");
            for n in [raw, OsStr::new("#x")] {
                fs::write(dir.join(n), "").unwrap();
            }
            assert!(store.reorder(
                &dir,
                &listing(&dir),
                &[dir.join(raw)],
                Some(&dir.join("#x"))
            ));
            store.save(&path).unwrap();
        }
        let restored = Arrangements::load(&path);
        assert_eq!(restored.folders.len(), 2);
        assert_eq!(
            restored.ranks(&tmp.path().join("one"))[Path::new(OsStr::from_bytes(b"bad\xff"))],
            0
        );
        let future = br#"{"version":42,"other":"preserve me"}"#;
        fs::write(&path, future).unwrap();
        assert!(Arrangements::load(&path).folders.is_empty());
        assert!(first.save(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), future);
        fs::write(&path, b"{").unwrap();
        assert!(Arrangements::load(&path).folders.is_empty());
        let mut store = Arrangements {
            folders: (0..=MAX_FOLDERS)
                .map(|i| Folder {
                    path: format!("/{i}"),
                    order: vec![],
                    slots: Default::default(),
                    canvas: None,
                })
                .collect(),
            ..Default::default()
        };
        store.trim();
        assert_eq!(store.folders.len(), MAX_FOLDERS);
        assert_eq!(store.folders[0].path, "/1");
        store.folders[0].order = vec!["x".into(); MAX_ITEMS + 1];
        fs::write(&path, serde_json::to_vec(&store).unwrap()).unwrap();
        assert!(Arrangements::load(&path).index(Path::new("/1")).is_none());
    }

    #[test]
    fn load_discards_invalid_folder_records_before_remap() {
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("store.json");
        let good = json!({"path": "/good", "order": ["x"]});
        let canvas = json!({"columns": 1, "stretch": 1.0, "snap": true, "points": {"a": [0,0]}});
        let base = json!({"path": "/bad", "order": ["a"], "canvas": canvas});
        for (field, invalid) in [
            ("/path", json!("#xz")),
            ("/path", json!("relative")),
            ("/path", json!("/bad\0path")),
            ("/order/0", json!("#f")),
            ("/order/0", json!("a/b")),
            ("/order/0", json!("#00")),
            ("/canvas/points", json!({"#xx": [0,0]})),
            ("/canvas/points", json!({"a": [1,0]})),
            ("/canvas/points", json!({"a": [0,0], "b": [0,0]})),
            ("/canvas/columns", json!(0)),
            ("/canvas/columns", json!(MAX_ITEMS + 1)),
            ("/canvas/stretch", json!(2.0)),
        ] {
            let mut bad = base.clone();
            *bad.pointer_mut(field).unwrap() = invalid;
            fs::write(
                &path,
                json!({"version": 2, "folders": [bad, good]}).to_string(),
            )
            .unwrap();
            let mut store = Arrangements::load(&path);
            assert_eq!(store.folders.len(), 1, "{field}");
            store.remap(&[
                ("/good/y".into(), "/good/x".into()),
                ("/bad/b".into(), "/bad/a".into()),
            ]);
            assert_eq!(names(&store, Path::new("/good")), ["y"]);
        }
        for slots in [json!({"#qq": 0}), json!({"a": MAX_ITEMS})] {
            let mut bad = base.clone();
            bad["slots"] = slots;
            fs::write(&path, json!({"version": 2, "folders": [bad]}).to_string()).unwrap();
            let mut store = Arrangements::load(&path);
            assert!(store.folders.is_empty());
            store.remap(&[("/bad/b".into(), "/bad/a".into())]);
        }
    }

    #[test]
    fn extreme_stored_points_clamp_and_wrap_at_the_last_cell() {
        use super::super::canvas::{Point, SpatialIndex, UNIT};
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("store.json");
        let dir = temp.path().join("folder");
        fs::create_dir(&dir).unwrap();
        for n in ["a", "b", "c"] {
            fs::write(dir.join(n), "").unwrap();
        }
        let json = serde_json::json!({"version": 2, "folders": [{
            "path": dir, "order": [], "canvas": {"columns": 1, "stretch": 1.0, "snap": true,
                "points": {"a": [i32::MIN, i32::MAX], "b": [i32::MAX, i32::MIN]}}
        }]});
        fs::write(&file, json.to_string()).unwrap();
        let mut store = Arrangements::load(&file);
        store.reconcile(&dir, &listing(&dir));
        let canvas = store.canvas(&dir).unwrap();
        let last = Point::from_cells(f32::MAX, f32::MAX);
        assert!(canvas.valid());
        assert_eq!(canvas.points["a"], Point(0, last.1));
        assert_eq!(canvas.points["b"], Point(last.0, 0));
        assert_eq!(canvas.points["c"], Point(0, 0));
        let index = SpatialIndex::new(canvas.points.values().copied().collect());
        assert_eq!(index.extent, Point(last.0 + UNIT, last.1 + UNIT));
        assert_eq!(index.intersect(Point(0, 0), last).len(), 3);
    }

    #[test]
    fn mutated_files_survive_load_reconcile_and_remap() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("store.json");
        let dir = temp.path().join("folder");
        fs::create_dir(&dir).unwrap();
        for n in ["a", "b"] {
            fs::write(dir.join(n), "").unwrap();
        }
        let entries = listing(&dir);
        let moves = [(dir.join("b"), dir.join("a"))];
        let seed = serde_json::json!({"version": 2, "folders": [{
            "path": dir, "order": ["b", "a"], "slots": {},
            "canvas": {"columns": 8, "snap": false, "stretch": 1.2, "points": {"a": [100, 0]}}
        }]})
        .to_string()
        .into_bytes();
        let mut state = 0x7d45_u32;
        let mut next = || {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            state >> 8
        };
        let mut loaded = 0;
        for _ in 0..256 {
            let mut bytes = seed.clone();
            for _ in 0..1 + next() % 3 {
                let i = next() as usize % bytes.len();
                bytes[i] = match next() % 3 {
                    0 => b'0' + (next() % 10) as u8,
                    1 => b'a' + (next() % 26) as u8,
                    _ => next() as u8,
                };
            }
            fs::write(&file, bytes).unwrap();
            let mut store = Arrangements::load(&file);
            loaded += usize::from(store.index(&dir).is_some());
            store.reconcile(&dir, &entries);
            store.remap(&moves);
        }
        assert!(
            (1..256).contains(&loaded),
            "exercise both accepted and rejected records"
        );
    }

    #[test]
    fn closing_flushes_changes_made_while_a_background_save_was_pending() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("store.json");
        let dir = Path::new("/album");
        let mut s = Arrangements::default();
        let mut writer = Writer::default();
        let mut c = Canvas::empty(3, 1.);
        c.points
            .insert("a".into(), super::super::canvas::Point(0, 0));
        s.set_canvas(dir, c.clone());
        writer.flush(&mut s, &file, false).unwrap();
        c.points
            .insert("a".into(), super::super::canvas::Point(256, 0));
        s.set_canvas(dir, c.clone());
        writer.flush(&mut s, &file, true).unwrap();
        assert_eq!(Arrangements::load(&file).canvas(dir), Some(&c));
        assert!(!writer.busy());
    }

    #[test]
    fn move_to_unvisited_folder_and_back_preserves_source_slot_and_coordinates() {
        use super::super::canvas::Point;
        let temp = tempfile::tempdir().unwrap();
        let other = temp.path().join("elsewhere");
        std::fs::create_dir(&other).unwrap();
        let origin = temp.path().join("origin");
        std::fs::create_dir(&origin).unwrap();
        for n in ["a", "b", "c"] {
            std::fs::write(origin.join(n), "").unwrap();
        }
        let mut s = Arrangements::default();
        s.reorder(
            &origin,
            &listing(&origin),
            &[origin.join("c")],
            Some(&origin.join("b")),
        );
        let mut canvas = Canvas::empty(4, 1.);
        canvas.points.insert("c".into(), Point(512, 256));
        s.set_canvas(&origin, canvas);
        s.remap(&[(other.join("c"), origin.join("c"))]);
        assert_eq!(s.canvas(&other).unwrap().points["c"], Point(512, 256));
        s.remap(&[(origin.join("c"), other.join("c"))]);
        assert_eq!(names(&s, &origin), ["a", "c", "b"]);
        assert_eq!(s.canvas(&origin).unwrap().points["c"], Point(512, 256));
        std::fs::rename(origin.join("c"), other.join("c")).unwrap();
        s.remap(&[(other.join("c"), origin.join("c"))]);
        for n in ["x", "z"] {
            std::fs::write(other.join(n), "").unwrap();
        }
        s.reconcile(&other, &listing(&other));
        assert_eq!(names(&s, &other), ["x", "c", "z"]);
    }

    #[test]
    fn version_one_migrates_on_edit_and_folder_positions_follow_a_rename() {
        use super::super::canvas::Point;
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("arrangements.json");
        std::fs::write(
            &file,
            br#"{"version":1,"folders":[{"path":"/r","order":["b","a"]}]}"#,
        )
        .unwrap();
        let mut store = Arrangements::load(&file);
        let mut c = Canvas::empty(4, 1.);
        c.snap = false;
        c.points.insert("a".into(), Point(100, 300));
        store.set_canvas(Path::new("/r"), c);
        store.remap(&[("/r/c".into(), "/r/a".into())]);
        store.remap(&[("/moved".into(), "/r".into())]);
        store.save(&file).unwrap();
        let store = Arrangements::load(&file);
        assert_eq!(store.version, 2);
        assert_eq!(names(&store, Path::new("/moved")), ["b", "c"]);
        assert_eq!(
            store.canvas(Path::new("/moved")).unwrap().points["c"],
            Point(100, 300)
        );
        assert!(store.canvas(Path::new("/r")).is_none());
    }

    #[test]
    fn overwrites_swaps_and_chains_carry_the_sources_order_and_points() {
        use super::super::canvas::Point;
        let dir = Path::new("/album");
        let a = Point(35, 18);
        let b = Point(12, 22);
        let c = Point(77, 41);
        for (moves, survivors) in [
            (vec![("a", "b")], vec![("c", c), ("b", a)]),
            (
                vec![("a", "b"), ("b", "a")],
                vec![("a", b), ("c", c), ("b", a)],
            ),
            (vec![("a", "b"), ("b", "c")], vec![("c", b), ("b", a)]),
        ] {
            let mut canvas = Canvas::empty(3, 1.);
            canvas.snap = false;
            canvas.points = [("a".into(), a), ("b".into(), b), ("c".into(), c)].into();
            let mut store = Arrangements::default();
            store.folders.push(Folder {
                path: key(dir.as_os_str()),
                order: ["b", "c", "a"].map(String::from).into(),
                canvas: Some(canvas),
                ..Default::default()
            });
            store.remap(
                &moves
                    .iter()
                    .map(|(from, to)| (dir.join(to), dir.join(from)))
                    .collect::<Vec<_>>(),
            );
            assert_eq!(
                names(&store, dir),
                survivors.iter().map(|(n, _)| *n).collect::<Vec<_>>()
            );
            assert_eq!(
                store.canvas(dir).unwrap().points,
                survivors.into_iter().map(|(n, p)| (n.into(), p)).collect()
            );
        }
    }

    #[test]
    fn cross_folder_overwrites_use_original_slots_and_discard_untracked_destinations() {
        use super::super::canvas::Point;
        let mut store = Arrangements::default();
        for (dir, order) in [
            ("/one", vec!["b", "a", "x"]),
            ("/two", vec!["x", "y", "z", "w", "v"]),
        ] {
            let mut canvas = Canvas::empty(3, 1.);
            canvas.snap = false;
            for (i, &n) in order.iter().enumerate() {
                canvas.points.insert(n.into(), Point(i as i32, 12));
            }
            store.folders.push(Folder {
                path: dir.into(),
                order: order.into_iter().map(String::from).collect(),
                canvas: Some(canvas),
                ..Default::default()
            });
        }
        let one = Path::new("/one");
        let two = Path::new("/two");
        store.remap(&[
            (one.join("b"), one.join("a")),
            (two.join("x"), one.join("x")),
            (two.join("y"), PathBuf::from("/untracked/y")),
        ]);
        assert_eq!(names(&store, one), ["b"]);
        assert_eq!(names(&store, two), ["z", "w", "x", "v"]);
        assert_eq!(
            store.canvas(one).unwrap().points,
            [("b".into(), Point(1, 12))].into()
        );
        assert_eq!(
            store.canvas(two).unwrap().points,
            [
                ("z".into(), Point(2, 12)),
                ("w".into(), Point(3, 12)),
                ("v".into(), Point(4, 12)),
                ("x".into(), Point(2, 12))
            ]
            .into()
        );
        assert!(store.dirty);
    }

    #[test]
    fn remap_swaps_preserve_slots_and_folder_moves_carry_descendants() {
        let mut s = Arrangements::default();
        for (p, names) in [
            ("/a", vec!["y", "x"]),
            ("/a/x", vec!["file"]),
            ("/a/x/sub", vec!["leaf"]),
            ("/b", vec!["last"]),
        ] {
            s.folders.push(Folder {
                path: p.into(),
                order: names.into_iter().map(String::from).collect(),
                slots: Default::default(),
                canvas: None,
            });
        }
        s.remap(&[
            ("/a/x".into(), "/a/y".into()),
            ("/a/y".into(), "/a/x".into()),
        ]);
        assert_eq!(names(&s, Path::new("/a")), ["x", "y"]);
        s.remap(&[("/b/moved".into(), "/a/y".into())]);
        assert_eq!(names(&s, Path::new("/b/moved/sub")), ["leaf"]);
        assert_eq!(names(&s, Path::new("/b")), ["last", "moved"]);
        s.remap(&[("/a/y".into(), "/b/moved".into())]);
        assert_eq!(names(&s, Path::new("/a")), ["x", "y"]);
        assert_eq!(names(&s, Path::new("/a/y")), ["file"]);
    }
}
