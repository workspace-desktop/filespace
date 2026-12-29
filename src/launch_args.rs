use crate::fs::clipboard::percent_decode;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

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
            crate::app::normalize(&path.join(arg_to_path(arg)))
        };
        let first = args.next();
        if first.as_ref().is_some_and(|arg| arg == "--select") {
            let select: Vec<_> = args.map(path).collect();
            let folder = select.first().and_then(|file| file.parent());
            return Start {
                folder: folder.map(Path::to_path_buf),
                select,
            };
        }
        Start {
            folder: first.map(path),
            select: Vec::new(),
        }
    }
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
            (&["--select", "/"], None, &["/"]),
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
