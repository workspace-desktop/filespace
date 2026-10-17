//! Durable path-based favourites, exposed as a virtual collection.
use std::path::{Path, PathBuf};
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
            *path = to.join(path.strip_prefix(from).unwrap());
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
}
