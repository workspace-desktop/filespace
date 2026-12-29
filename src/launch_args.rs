use crate::app::normalize;
use crate::fs::clipboard::percent_decode;
use crate::fs::mounts::look_each;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Component, Path, PathBuf};

/// What the first window shows.
#[derive(Debug, Default, PartialEq)]
pub struct Start {
    pub folder: Option<PathBuf>,
    /// These are selected, each in the folder that it is in.
    pub select: Vec<PathBuf>,
}

impl Start {
    /// `cockpit FOLDER`, or `cockpit --select FILE…`, which another program can use to show where a file is.
    pub fn new(mut args: impl Iterator<Item = OsString>) -> Start {
        let path = |arg| {
            let path = std::env::current_dir().unwrap_or_default();
            path.join(arg_to_path(arg))
        };
        let first = args.next();
        if first.as_ref().is_some_and(|arg| arg == "--select") {
            let select: Vec<_> = args.map(|arg| without_dots(&path(arg))).collect();
            let first = select.first();
            let folder = first.map(|file| file.parent().unwrap_or(file).to_path_buf());
            return Start { folder, select };
        }
        Start {
            folder: first.map(|arg| normalize(&path(arg))),
            select: Vec::new(),
        }
    }
}

/// The path without "." and "..". Behind a link to a folder, ".." is not the folder that the link is in, but the one
/// above the other folder. A link that is the last part of the path stays.
fn without_dots(path: &Path) -> PathBuf {
    if !path.components().any(|part| part == Component::ParentDir) {
        return normalize(path);
    }
    // (a drive that doesn't answer can't hold this up)
    let real = |path: &Path| look_each(&[path.into()], |path| path.canonicalize().ok()).pop()??;
    let found = match (path.parent(), path.file_name()) {
        (Some(folder), Some(name)) => real(folder).map(|folder| folder.join(name)),
        _ => real(path),
    };
    found.unwrap_or_else(|| normalize(path))
}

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
                &["--select", "file:///a/b%20c", "/a/../d/e/"],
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
        for (arg, file) in [
            ("work/link/x", "work/link/x"),
            ("work/link/../x", "data/x"),
            ("work/link/../gone", "data/gone"),
            ("work/link/..", "data"),
            ("work/gone/../x", "work/x"),
            ("work/../data/x", "data/x"),
        ] {
            let args = ["--select".into(), d.join(arg).into_os_string()];
            let start = Start::new(args.into_iter());
            assert_eq!(start.select, [d.join(file)], "{arg}");
            assert_eq!(start.folder.as_deref(), d.join(file).parent(), "{arg}");
        }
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
