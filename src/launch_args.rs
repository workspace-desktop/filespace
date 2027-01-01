use crate::app::normalize;
use crate::fs::clipboard::percent_decode;
use crate::fs::mounts::look_each;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStringExt;
use std::path::{Component, Path, PathBuf};

/// What the first window shows.
#[derive(Debug, Default, PartialEq)]
pub struct Start {
    pub folder: Option<PathBuf>,
    /// These are selected, each in the folder that it is in. If there is a ".." in one, that folder wasn't found.
    pub select: Vec<PathBuf>,
}

impl Start {
    /// `filespace FOLDER`, or `filespace --select FILE…`, which another program can use to show where a file is. That
    /// is also what `filespace FILE` does.
    pub fn new(mut args: impl Iterator<Item = OsString>) -> Start {
        let path = |arg| {
            let path = std::env::current_dir().unwrap_or_default();
            path.join(arg_to_path(arg))
        };
        let select = match args.next() {
            None => return Start::default(),
            Some(arg) if arg == "--select" => args.map(path).collect(),
            Some(arg) => {
                let path = path(arg);
                if look_each(std::slice::from_ref(&path), is_no_folder) != [Some(true)] {
                    return Start {
                        folder: Some(normalize(&path)),
                        select: Vec::new(),
                    };
                }
                vec![path]
            }
        };
        let select = without_dots(select);
        let first = select.iter().find(|file| !has_parent_dir(file));
        let folder = first.map(|file| file.parent().unwrap_or(file).to_path_buf());
        Start { folder, select }
    }
}

/// Whether something is there, and not a folder.
fn is_no_folder(path: &Path) -> bool {
    path.symlink_metadata().is_ok() && !path.is_dir()
}

/// Whether there is a ".." in the path.
fn has_parent_dir(path: &Path) -> bool {
    path.components().any(|part| part == Component::ParentDir)
}

/// The part of a path up to its last "..", and the rest.
pub fn split_after_dots(path: &Path) -> Option<[PathBuf; 2]> {
    let parts: Vec<_> = path.components().collect();
    let last = parts
        .iter()
        .rposition(|part| *part == Component::ParentDir)?;
    let (front, rest) = parts.split_at(last + 1);
    Some([front, rest].map(|parts| parts.iter().collect()))
}

/// The paths without "." and "..". Behind a link to a folder, ".." is not the folder that the link is in, but the one
/// above the other folder. Links behind that stay. A path whose ".." leads nowhere stays as it is.
fn without_dots(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let fronts = paths.iter().filter_map(|path| split_after_dots(path));
    let mut fronts: Vec<_> = fronts.map(|[front, _]| front).collect();
    fronts.sort();
    fronts.dedup();
    // (a drive that doesn't answer can't hold this up)
    let real = look_each(&fronts, |front| front.canonicalize().ok());
    let real: HashMap<_, _> = fronts.into_iter().zip(real).collect();
    let without = |path: PathBuf| match split_after_dots(&path) {
        None => normalize(&path),
        Some([front, rest]) => match &real[&front] {
            Some(Some(real)) => normalize(&real.join(rest)),
            _ => path,
        },
    };
    paths.into_iter().map(without).collect()
}

/// The version of the program as people read it.
pub fn version() -> String {
    readable(env!("CARGO_PKG_VERSION"))
}

/// 1.0.0-alpha.2 is "1 Alpha 2".
fn readable(version: &str) -> String {
    let (number, stage) = version.split_once('-').unwrap_or((version, ""));
    let number = number.trim_end_matches(".0");
    let stage = stage.replace('.', " ");
    let stage = stage.replace("alpha", " Alpha").replace("beta", " Beta");
    format!("{number}{stage}")
}

/// What the program prints instead of opening a window.
pub fn answer(arg: &OsStr) -> Option<String> {
    let version = format!("Filespace {}", version());
    match arg.to_str()? {
        "-V" | "--version" => Some(version),
        "-h" | "--help" => Some(format!("{version}\n{HELP}")),
        _ => None,
    }
}

const HELP: &str = "\
A fast, keyboard- and mouse-friendly file manager for Linux

Usage: filespace [FOLDER | FILE | ADDRESS]
       filespace --select FILE...

  FOLDER         Open this folder instead of the last session
  FILE           Open the folder that this file is in, and select it there
  ADDRESS        Show a picture, video, stream or text from the web in the Inspector

  --select       The same for several files, and for a folder
  -h, --help     Print this help
  -V, --version  Print the version";

/// Accept plain paths and `file://` URIs (desktop launchers pass `%U`).
pub fn arg_to_path(arg: OsString) -> PathBuf {
    let s = arg.to_string_lossy();
    if let Some(rest) = s.strip_prefix("file://") {
        // strip an optional host ("file://localhost/x")
        let path = rest.find('/').map(|i| &rest[i..]).unwrap_or(rest);
        return OsString::from_vec(percent_decode(path)).into();
    }
    PathBuf::from(arg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_and_help_are_printed() {
        let answer = |arg: &str| answer(arg.as_ref());
        let version = answer("--version").unwrap();
        assert!(version.starts_with("Filespace "));
        for (version, expected) in [
            ("1.0.0-alpha", "1 Alpha"),
            ("1.0.0-alpha.2", "1 Alpha 2"),
            ("1.0.0-beta.10", "1 Beta 10"),
            ("1.0.0", "1"),
            ("1.1.0", "1.1"),
            ("10.20.0", "10.20"),
        ] {
            assert_eq!(readable(version), expected);
        }
        assert_eq!(answer("-V"), Some(version.clone()));
        assert!(answer("--help").unwrap().starts_with(&version));
        assert_eq!(answer("-h"), answer("--help"));
        assert_eq!(answer("./--help"), None);
    }

    #[test]
    fn a_folder_or_files_to_select() {
        let start = |args: &[&str]| Start::new(args.iter().map(OsString::from));
        let paths = |all: &[&str]| all.iter().map(PathBuf::from).collect::<Vec<_>>();
        for (args, folder, select) in [
            (&[][..], None, &[][..]),
            (&["/a/b"], Some("/a/b"), &[]),
            (&["file:///a/b%20c"], Some("/a/b c"), &[]),
            (&["--select"], None, &[]),
            (&["--select", "/a/b"], Some("/a"), &["/a/b"]),
            (
                &["--select", "file:///a/b%20c", "/usr/../d/e/"],
                Some("/a"),
                &["/a/b c", "/d/e"],
            ),
            (&["--select", "/"], Some("/"), &["/"]),
        ] {
            let expected = Start {
                folder: folder.map(PathBuf::from),
                select: paths(select),
            };
            assert_eq!(start(args), expected, "{args:?}");
        }
        let here = std::env::current_dir().unwrap();
        assert_eq!(start(&["x"]).folder, Some(here.join("x")));
        assert_eq!(start(&["--select", "x"]).folder, Some(here));
    }

    #[test]
    fn a_file_is_selected_in_its_folder() {
        let d = tempfile::tempdir().unwrap();
        let d = d.path().canonicalize().unwrap();
        std::fs::create_dir(d.join("folder")).unwrap();
        std::fs::write(d.join("a b.txt"), "").unwrap();
        for (link, to) in [
            ("to-folder", "folder"),
            ("to-file", "a b.txt"),
            ("broken", "x"),
        ] {
            std::os::unix::fs::symlink(d.join(to), d.join(link)).unwrap();
        }
        let start = |arg: String| Start::new(std::iter::once(arg.into()));
        let at = d.to_str().unwrap();
        for (arg, file) in [
            (format!("{at}/a b.txt"), "a b.txt"),
            (format!("file://{at}/a%20b.txt"), "a b.txt"),
            (format!("{at}/folder/../a b.txt"), "a b.txt"),
            (format!("{at}/to-file"), "to-file"),
            (format!("{at}/broken"), "broken"),
        ] {
            let expected = Start {
                folder: Some(d.clone()),
                select: vec![d.join(file)],
            };
            assert_eq!(start(arg), expected);
        }
        for folder in ["folder", "to-folder", "gone"] {
            let expected = Start {
                folder: Some(d.join(folder)),
                select: vec![],
            };
            assert_eq!(start(format!("{at}/{folder}")), expected);
        }
    }

    /// `link/..` is the folder above the one that the link leads to.
    #[test]
    fn a_file_to_select_behind_a_link() {
        let d = tempfile::tempdir().unwrap();
        let d = d.path().canonicalize().unwrap();
        std::fs::create_dir_all(d.join("data/sub")).unwrap();
        std::fs::create_dir(d.join("work")).unwrap();
        for link in ["work/link", "data/x"] {
            std::os::unix::fs::symlink(d.join("data/sub"), d.join(link)).unwrap();
        }
        let files = [
            // (it isn't guessed what is meant by these)
            ("work/gone/../x", "work/gone/../x"),
            ("work/link/../gone/../x", "work/link/../gone/../x"),
            ("work/link/x", "work/link/x"),
            ("work/link/../x", "data/x"),
            ("work/link/../x/y", "data/x/y"),
            ("work/link/../gone", "data/gone"),
            ("work/link/../work/x", "data/work/x"),
            ("work/link/..", "data"),
            ("work/../data/./x", "data/x"),
        ];
        let start = |files: &[(&str, &str)]| {
            let files = files.iter().map(|(arg, _)| d.join(arg).into_os_string());
            Start::new(std::iter::once("--select".into()).chain(files))
        };
        for (arg, file) in files {
            let start = start(&[(arg, file)]);
            assert_eq!(start.select, [d.join(file)], "{arg}");
            let folder = d.join(file).parent().map(PathBuf::from);
            let folder = folder.filter(|_| !file.contains(".."));
            assert_eq!(start.folder, folder, "{arg}");
        }
        // all of them at once
        let start = start(&files);
        assert_eq!(start.select, files.map(|(_, file)| d.join(file)));
        assert_eq!(start.folder, Some(d.join("work/link")));
    }

    #[test]
    fn file_uri_args() {
        assert_eq!(
            arg_to_path("file:///home/a%20b".into()),
            PathBuf::from("/home/a b")
        );
        assert_eq!(
            arg_to_path("file://localhost/tmp".into()),
            PathBuf::from("/tmp")
        );
        assert_eq!(arg_to_path("/x/%41".into()), PathBuf::from("/x/%41"));
        for name in ["/x%", "/x%4", "/x%aé", "/x%+5"] {
            let uri = format!("file://{name}");
            assert_eq!(arg_to_path(uri.into()), PathBuf::from(name));
        }
    }
}
