//! Durable path-based favourites, exposed as a virtual collection.
use std::collections::HashSet;
use std::ops::Deref;
use std::path::{Path, PathBuf};

/// All files and folders with a star, in the order in which they got it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stars {
    paths: Vec<PathBuf>,
    /// The same ones. The views ask in every frame for each file that they draw.
    known: HashSet<PathBuf>,
}

impl From<Vec<PathBuf>> for Stars {
    fn from(paths: Vec<PathBuf>) -> Stars {
        let known = paths.iter().cloned().collect();
        Stars { paths, known }
    }
}

impl Deref for Stars {
    type Target = [PathBuf];
    fn deref(&self) -> &[PathBuf] {
        &self.paths
    }
}

impl Stars {
    pub fn contains(&self, path: &Path) -> bool {
        self.known.contains(path)
    }

    pub fn add(&mut self, path: PathBuf) {
        if self.known.insert(path.clone()) {
            self.paths.push(path);
        }
    }

    pub fn remove(&mut self, path: &Path) {
        if self.known.remove(path) {
            self.paths.retain(|p| p != path);
        }
    }

    /// See [`remap`].
    pub fn remap(&mut self, moves: &[(PathBuf, PathBuf)]) -> bool {
        let changed = remap(&mut self.paths, moves);
        if changed {
            self.known = self.paths.iter().cloned().collect();
        }
        changed
    }
}

pub fn location() -> PathBuf {
    PathBuf::from("starred://")
}
pub fn is_starred(path: &Path) -> bool {
    path == Path::new("starred://")
}
pub fn is_virtual(path: &Path) -> bool {
    is_starred(path) || super::recent::is_recent(path)
}

/// Operation undo pairs contain (new path, old path); update once to handle rename swaps.
pub fn remap(starred: &mut Vec<PathBuf>, moves: &[(PathBuf, PathBuf)]) -> bool {
    let mut changed = false;
    for path in starred.iter_mut() {
        if let Some((to, from)) = moves
            .iter()
            .filter(|(_, from)| path.starts_with(from))
            .max_by_key(|(_, from)| from.components().count())
        {
            *path = super::ops::at(to, path.strip_prefix(from).unwrap());
            changed = true;
        }
    }
    let mut seen = std::collections::HashSet::new();
    starred.retain(|p| seen.insert(p.clone()));
    changed
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keeps_stars_when_files_or_parents_move() {
        let mut paths = vec![PathBuf::from("/a/file"), PathBuf::from("/other")];
        assert!(remap(&mut paths, &[("/b".into(), "/a".into())]));
        assert_eq!(
            paths,
            vec![PathBuf::from("/b/file"), PathBuf::from("/other")]
        );
        assert!(is_virtual(&location()));
        assert!(!is_virtual(Path::new("/home")));
    }
    #[test]
    fn a_renamed_file_gets_no_slash_at_the_end() {
        // (paths with and without a slash at the end are equal, but not for the system)
        let mut stars = Stars::from(vec!["/a".into(), "/dir/b".into()]);
        assert!(stars.remap(&[("/new".into(), "/a".into()), ("/c".into(), "/dir".into())]));
        let texts: Vec<_> = stars.iter().map(|p| p.to_str().unwrap()).collect();
        assert_eq!(texts, ["/new", "/c/b"]);
    }
    #[test]
    fn a_star_is_known_where_the_list_has_it() {
        let [a, b, moved] = ["/a", "/b", "/moved"].map(PathBuf::from);
        let mut stars = Stars::from(vec![a.clone()]);
        stars.add(b.clone());
        stars.add(b.clone());
        assert_eq!(stars[..], [a.clone(), b.clone()]);
        assert!(stars.remap(&[(moved.clone(), a.clone())]));
        assert_eq!(stars[..], [moved.clone(), b.clone()]);
        assert!(stars.contains(&moved) && !stars.contains(&a));
        stars.remove(&b);
        assert!(!stars.contains(&b));
        assert_eq!(stars, Stars::from(vec![moved]));
    }
}
