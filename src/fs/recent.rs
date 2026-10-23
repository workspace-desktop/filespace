//! Virtual Recent location: bounded results, cancellable background filesystem scan.
use crate::model::{Entry, Listing, ScanState};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

pub const LIMIT: usize = 1000;
pub fn location() -> PathBuf {
    PathBuf::from("recent://")
}
pub fn is_recent(path: &Path) -> bool {
    path == Path::new("recent://")
}
pub fn activity(entry: &Entry) -> Option<SystemTime> {
    [entry.created, entry.modified, entry.accessed]
        .into_iter()
        .flatten()
        .max()
}

fn newest(entries: &mut Vec<Entry>) {
    entries.sort_unstable_by(|a, b| {
        activity(b)
            .cmp(&activity(a))
            .then_with(|| a.path.cmp(&b.path))
    });
    entries.truncate(LIMIT);
}

// Recent is a user-file collection, not a feed of every write under Home.
// In particular, Show Hidden must not turn application storage into recent documents.
fn application_roots(root: &Path) -> Vec<PathBuf> {
    [
        ("XDG_CACHE_HOME", ".cache"),
        ("XDG_CONFIG_HOME", ".config"),
        ("XDG_DATA_HOME", ".local/share"),
        ("XDG_STATE_HOME", ".local/state"),
    ]
    .into_iter()
    .map(|(key, fallback)| {
        std::env::var_os(key)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| root.join(fallback))
    })
    .filter(|p| p != root)
    .collect()
}

fn generated_directory(path: &Path, name: &str) -> bool {
    if matches!(name, "node_modules" | "__pycache__" | "bower_components") {
        return true;
    }
    let parent = path.parent().unwrap_or(path);
    match name {
        "target" => parent.join("Cargo.toml").is_file(),
        "venv" | "env" => path.join("pyvenv.cfg").is_file(),
        "build" | "dist" => {
            [
                "package.json",
                "pyproject.toml",
                "setup.py",
                "CMakeLists.txt",
                "build.gradle",
                "build.gradle.kts",
            ]
            .iter()
            .any(|marker| parent.join(marker).is_file())
                || path.join("CMakeCache.txt").is_file()
        }
        _ => false,
    }
}

fn generated_file(name: &str) -> bool {
    name.ends_with('~')
        || name.starts_with("~$")
        || name.starts_with(".~lock.")
        || name.ends_with(".log")
        || name.rsplit_once(".log.").is_some_and(|(_, suffix)| {
            !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit())
        })
        || [
            ".vbox-prev",
            ".nvram",
            ".swp",
            ".swo",
            ".tmp",
            ".part",
            ".crdownload",
            ".db-wal",
            ".db-shm",
            ".sqlite-wal",
            ".sqlite-shm",
            ".sqlite3-wal",
            ".sqlite3-shm",
        ]
        .iter()
        .any(|suffix| name.ends_with(suffix))
}

fn include(
    path: &Path,
    directory: bool,
    _hidden: bool,
    ignore: &[String],
    app_roots: &[PathBuf],
) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    if ignore.iter().any(|ignored| name == ignored.as_str())
        || app_roots.iter().any(|root| path.starts_with(root))
    {
        return false;
    }
    if directory {
        !name.starts_with('.') && !generated_directory(path, &name)
    } else {
        !name.starts_with('.') && !generated_file(&name)
    }
}

pub fn scan(
    root: &Path,
    hidden: bool,
    ignore: &[String],
    cancelled: &dyn Fn() -> bool,
    send: &dyn Fn(Listing),
) {
    let cutoff = SystemTime::now() - Duration::from_secs(30 * 24 * 60 * 60);
    let mut entries = Vec::new();
    let mut errors = 0;
    let mut published = Instant::now();
    // Do not follow symlinks or cross into mounted filesystems while browsing Recent.
    let app_roots = application_roots(root);
    let walk = walkdir::WalkDir::new(root)
        .follow_links(false)
        .same_file_system(true)
        .into_iter()
        .filter_entry(|e| {
            e.depth() == 0 || include(e.path(), e.file_type().is_dir(), hidden, ignore, &app_roots)
        });
    for result in walk {
        if cancelled() {
            return;
        }
        match result {
            Ok(de) if de.file_type().is_file() => match Entry::from_path(de.path()) {
                Ok(mut entry) if activity(&entry).is_some_and(|time| time >= cutoff) => {
                    entry.rel_parent = entry.path.parent().map(|p| p.display().to_string());
                    entries.push(entry);
                    if entries.len() >= LIMIT * 2 {
                        newest(&mut entries);
                    }
                }
                Ok(_) => {}
                Err(_) => errors += 1,
            },
            Err(_) => errors += 1,
            _ => {}
        }
        if published.elapsed() >= Duration::from_millis(250) {
            newest(&mut entries);
            send(Listing {
                entries: Arc::new(entries.clone()),
                state: ScanState::Partial,
                error_count: errors,
                dir: None,
            });
            published = Instant::now();
        }
    }
    if cancelled() {
        return;
    }
    newest(&mut entries);
    send(Listing {
        entries: Arc::new(entries),
        state: ScanState::Done,
        error_count: errors,
        dir: None,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recent_scan_excludes_directories_hidden_and_symlinks() {
        let root = std::env::temp_dir().join(format!("cockpit-recent-{}", std::process::id()));
        std::fs::create_dir_all(root.join("nested")).unwrap();
        std::fs::write(root.join("nested/fresh.txt"), "file").unwrap();
        std::fs::write(root.join(".hidden"), "hidden").unwrap();
        std::os::unix::fs::symlink(root.join("nested"), root.join("loop")).unwrap();
        let results = std::cell::RefCell::new(Vec::new());
        scan(&root, false, &[], &|| false, &|listing| {
            *results.borrow_mut() = listing.entries.as_ref().clone()
        });
        let results = results.into_inner();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "fresh.txt");
        let mut e = results[0].clone();
        e.modified = Some(SystemTime::UNIX_EPOCH);
        e.created = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1));
        e.accessed = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(2));
        assert_eq!(activity(&e), e.accessed);
        let mut many: Vec<_> = (0..LIMIT + 10)
            .map(|n| {
                let mut item = e.clone();
                item.accessed = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(n as u64));
                item
            })
            .collect();
        newest(&mut many);
        assert_eq!(many.len(), LIMIT);
        assert!(activity(&many[0]) > activity(many.last().unwrap()));
        scan(&root, false, &[], &|| true, &|_| {
            panic!("cancelled scan published")
        });
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod filtering_tests {
    use super::*;
    #[test]
    fn hidden_visibility_never_includes_application_storage_or_build_output() {
        let root =
            std::env::temp_dir().join(format!("cockpit-recent-filter-{}", std::process::id()));
        let keep = [
            "Pictures/screenshot.png",
            "Documents/report.txt",
            "Projects/demo/src/main.rs",
            "Projects/demo/Cargo.toml",
            "Projects/web/package.json",
            "Documents/data.sqlite",
            "Documents/build/notes.txt",
            "Documents/dist/plan.txt",
        ];
        let skip = [
            "Documents/.notes.txt",
            ".claude.json",
            "VMs/example/Logs/VBox.log",
            "VMs/example/Logs/VBox.log.1",
            "Projects/demo/app.log",
            ".local/share/recently-used.xbel",
            ".local/share/app/meta.db-wal",
            ".config/pulse/stream-properties",
            ".cache/browser/data.sqlite",
            ".agents/log.txt",
            "Projects/demo/target/debug/program",
            "Projects/web/node_modules/pkg/index.js",
            "Projects/web/dist/bundle.js",
            "Projects/demo/__pycache__/script.pyc",
            "Documents/report.txt~",
            "Documents/~$report.docx",
            "Downloads/movie.part",
        ];
        for relative in keep.iter().chain(skip.iter()) {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "test").unwrap();
        }
        let found = std::cell::RefCell::new(Vec::new());
        scan(&root, true, &[], &|| false, &|listing| {
            *found.borrow_mut() = listing
                .entries
                .iter()
                .map(|e| e.path.strip_prefix(&root).unwrap().to_path_buf())
                .collect();
        });
        let mut expected: Vec<_> = keep.iter().map(PathBuf::from).collect();
        expected.sort();
        found.borrow_mut().sort();
        assert_eq!(*found.borrow(), expected);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn relocated_application_dirs_are_excluded_without_extension_blacklists() {
        let roots = [PathBuf::from("/home/test/AppData")];
        assert!(!include(
            Path::new("/home/test/AppData"),
            true,
            true,
            &[],
            &roots
        ));
        assert!(!include(
            Path::new("/home/test/AppData/program/state"),
            false,
            true,
            &[],
            &roots
        ));
        assert!(include(
            Path::new("/home/test/Documents/data.sqlite"),
            false,
            true,
            &[],
            &roots
        ));
        assert!(!include(
            Path::new("/home/test/Documents/server.log"),
            false,
            true,
            &[],
            &roots
        ));
        assert!(include(
            Path::new("/home/test/AppDatabase/notes.txt"),
            false,
            true,
            &[],
            &roots
        ));
        assert!(!include(
            Path::new("/home/test/Documents/.note"),
            false,
            false,
            &[],
            &roots
        ));
    }
}
