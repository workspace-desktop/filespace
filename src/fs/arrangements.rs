//! Folder-local item order. The vector of folders runs from least to most recently used.
use crate::model::{Entry, ScanState};
use crate::workspace::Tab;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

const MAX_FOLDERS: usize = 2_000;
pub const MAX_ITEMS: usize = 20_000;
const MAX_BYTES: u64 = 96 << 20;

pub fn path() -> Option<PathBuf> {
    Some(dirs::data_dir()?.join("cockpit/arrangements.json"))
}

// Common UTF-8 paths stay human readable. Hex-escape the entire name if it
// starts with our sentinel or contains bytes that JSON strings cannot represent.
fn key(p: &OsStr) -> String {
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
        return Some(s.into());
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
    Some(std::ffi::OsString::from_vec(bytes).into())
}

pub fn unavailable(tab: &Tab) -> Option<&'static str> {
    if super::starred::is_virtual(&tab.location) || super::trash::is_trash_dir(&tab.location) {
        Some("Choose a regular folder to arrange items.")
    } else if tab.query.flatten
        || !tab.query.text.trim().is_empty()
        || tab.query.types.is_some()
        || !tab.query.show_files
        || !tab.query.show_folders
    {
        Some("Clear the filters and turn off Expand to arrange items.")
    } else if tab.listing.entries.len() > MAX_ITEMS {
        Some("Arrangements support up to 20,000 items per folder.")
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

impl Default for Arrangements {
    fn default() -> Self {
        Self {
            version: 1,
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
            let f = std::fs::File::open(path).ok()?;
            if f.metadata().ok()?.len() > MAX_BYTES {
                return None;
            }
            let mut s = Vec::new();
            f.take(MAX_BYTES + 1).read_to_end(&mut s).ok()?;
            if s.len() as u64 > MAX_BYTES {
                return None;
            }
            #[derive(Deserialize)]
            struct Version {
                version: u32,
            }
            if serde_json::from_slice::<Version>(&s).ok()?.version != 1 {
                return Some(Self {
                    newer: true,
                    ..Default::default()
                });
            }
            let mut store: Self = serde_json::from_slice(&s).ok()?;
            let mut seen = HashSet::new();
            store.folders.retain(|f| {
                f.order.len() <= MAX_ITEMS
                    && decode(&f.path).is_some_and(|p| p.is_absolute())
                    && seen.insert(f.path.clone())
                    && f.order
                        .iter()
                        .all(|n| decode(n).is_some_and(|p| p.file_name() == Some(p.as_os_str())))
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
        // Separate Cockpit windows may edit different folders between flushes.
        let lock = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("lock"))?;
        lock.lock()?;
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
                count += f.order.len();
                bytes <= 12 << 20 && count <= 200_000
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
        let next = reconcile(&f.order, entries);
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
        if let Some(i) = idx {
            self.folders.remove(i);
        }
        self.edited.insert(key(dir.as_os_str()));
        self.folders.push(Folder {
            path: key(dir.as_os_str()),
            order: next,
        });
        self.trim();
        self.dirty = true;
        true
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
        for f in &mut self.folders {
            let dir = decode(&f.path).unwrap();
            let dest = mapped(&dir).unwrap_or_else(|| dir.clone());
            if dest != dir {
                self.edited.insert(f.path.clone());
                f.path = key(dest.as_os_str());
                self.edited.insert(f.path.clone());
                self.dirty = true;
            }
            if !parents.contains(dir.as_path()) {
                continue;
            }
            let mut slot = 0;
            f.order.retain_mut(|n| {
                let from = dir.join(decode(n).unwrap());
                let index = slot;
                slot += 1;
                let Some(to) = map.get(from.as_path()) else {
                    return true;
                };
                let (Some(parent), Some(name)) = (to.parent(), to.file_name()) else {
                    return true;
                };
                self.dirty = true;
                self.edited.insert(f.path.clone());
                if parent == dest {
                    *n = key(name);
                    true
                } else {
                    incoming.push((parent.to_owned(), index, key(name)));
                    false
                }
            });
        }
        incoming.sort_by_key(|(_, slot, _)| *slot);
        for (dir, slot, name) in incoming {
            if let Some(i) = self.index(&dir) {
                self.edited.insert(self.folders[i].path.clone());
                let order = &mut self.folders[i].order;
                order.retain(|n| n != &name);
                if order.len() < MAX_ITEMS {
                    order.insert(slot.min(order.len()), name);
                }
            }
        }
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
