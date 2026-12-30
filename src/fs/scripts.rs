//! Nautilus-compatible user scripts ("Scripts ▸" menu).
//!
//! Scripts live in `$XDG_DATA_HOME/filespace/scripts` and `$XDG_DATA_HOME/nautilus/scripts`
//! (both are scanned, Filespace's first; an entry with the same relative path in the Nautilus
//! folder is shadowed by the Filespace one, folders with the same name are merged). Every
//! executable regular file (or symlink to one) is a script; sub-folders become submenus;
//! hidden files and `*~` backups are skipped. Folders come first, then natural name order.
//!
//! [`run`] executes a script directly (never through a shell) as a detached process with the
//! same arguments and environment Nautilus provides:
//!
//! - argv: the selected files, relative to the current folder when inside it, else absolute;
//! - `NAUTILUS_SCRIPT_SELECTED_FILE_PATHS`: newline-terminated absolute paths;
//! - `NAUTILUS_SCRIPT_SELECTED_URIS`: newline-terminated `file://` URIs;
//! - `NAUTILUS_SCRIPT_CURRENT_URI`: `file://` URI of the current folder;
//! - `FILESPACE_SELECTED_FILES`: same as `NAUTILUS_SCRIPT_SELECTED_FILE_PATHS`.
#![allow(dead_code)]

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::fs::launch;
use crate::query::natural_cmp;

/// One entry of the scripts menu tree.
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptNode {
    /// Menu label: the file or folder name.
    pub label: String,
    /// Absolute path of the script (or of the first folder providing this submenu).
    pub path: PathBuf,
    /// Submenu entries (empty for scripts). Folders without any script are omitted.
    pub children: Vec<ScriptNode>,
    pub is_dir: bool,
}

const MAX_DEPTH: usize = 8;

/// The script folders in priority order: `$XDG_DATA_HOME/filespace/scripts`, then
/// `$XDG_DATA_HOME/nautilus/scripts`. They are returned whether or not they exist (the first
/// one is the place to create new scripts in).
static CACHE: std::sync::Mutex<Option<std::sync::Arc<Vec<ScriptNode>>>> =
    std::sync::Mutex::new(None);

/// Last scanned script tree (empty until the app's background scan publishes one).
pub fn cached() -> std::sync::Arc<Vec<ScriptNode>> {
    CACHE
        .lock()
        .ok()
        .and_then(|c| c.clone())
        .unwrap_or_default()
}

/// Publish a freshly scanned script tree for menus to read.
pub fn set_cached(nodes: Vec<ScriptNode>) {
    if let Ok(mut c) = CACHE.lock() {
        *c = Some(std::sync::Arc::new(nodes));
    }
}

pub fn scripts_dirs() -> Vec<PathBuf> {
    let data = dirs::data_dir().unwrap_or_else(|| {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("/"))
            .join(".local/share")
    });
    vec![
        data.join("filespace").join("scripts"),
        data.join("nautilus").join("scripts"),
    ]
}

/// Scan all script folders (see [`scripts_dirs`]) into a merged menu tree.
pub fn scan() -> Vec<ScriptNode> {
    scan_dirs(&scripts_dirs())
}

/// Scan and merge `dirs` (earlier folders win on identical relative paths).
pub fn scan_dirs(dirs: &[PathBuf]) -> Vec<ScriptNode> {
    scan_level(dirs, 0)
}

fn scan_level(dirs: &[PathBuf], depth: usize) -> Vec<ScriptNode> {
    if depth >= MAX_DEPTH {
        return Vec::new();
    }
    // name -> either the winning script, or every folder of that name (in priority order)
    enum Slot {
        Script(PathBuf),
        Dirs(Vec<PathBuf>),
    }
    let mut order: Vec<String> = Vec::new();
    let mut slots: HashMap<String, Slot> = HashMap::new();
    for dir in dirs {
        let Ok(rd) = fs::read_dir(dir) else { continue };
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || name.ends_with('~') {
                continue;
            }
            let path = ent.path();
            // follow symlinks (to scripts and to folders)
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            match slots.get_mut(&name) {
                Some(Slot::Script(_)) => {} // shadowed by a higher-priority script
                Some(Slot::Dirs(v)) => {
                    if meta.is_dir() {
                        v.push(path);
                    }
                }
                None => {
                    let slot = if meta.is_dir() {
                        Slot::Dirs(vec![path])
                    } else if meta.is_file() && launch::is_executable(&path) {
                        Slot::Script(path)
                    } else {
                        continue;
                    };
                    order.push(name.clone());
                    slots.insert(name, slot);
                }
            }
        }
    }
    let mut out = Vec::new();
    for name in order {
        match slots.remove(&name) {
            Some(Slot::Script(path)) => out.push(ScriptNode {
                label: name,
                path,
                children: Vec::new(),
                is_dir: false,
            }),
            Some(Slot::Dirs(paths)) => {
                let children = scan_level(&paths, depth + 1);
                if !children.is_empty() {
                    out.push(ScriptNode {
                        label: name,
                        path: paths[0].clone(),
                        children,
                        is_dir: true,
                    });
                }
            }
            None => {}
        }
    }
    out.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| natural_cmp(&a.label, &b.label))
    });
    out
}

/// Run `script` on `selection` with `current_dir` as working directory. The script is executed
/// directly (no shell), detached in its own process group with stdin/stdout/stderr on
/// /dev/null; this returns as soon as it has started. Relative `selection` entries are taken
/// relative to `current_dir`.
pub fn run(script: &Path, selection: &[PathBuf], current_dir: &Path) -> Result<(), String> {
    let script = if script.is_absolute() {
        script.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join(script)
    };
    if !launch::is_executable(&script) {
        return Err(format!("“{}” is not an executable file", script.display()));
    }
    if !current_dir.is_dir() {
        return Err(format!("“{}” is not a folder", current_dir.display()));
    }
    let inv = Invocation::new(selection, current_dir);
    let mut cmd = Command::new(&script);
    cmd.args(&inv.args)
        .envs(inv.env.iter().map(|(k, v)| (k, v)))
        .current_dir(current_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let name = script
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Could not run “{name}”: {e}"))?;
    let _ = std::thread::Builder::new()
        .name("script-reaper".into())
        .stack_size(64 * 1024)
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

/// Arguments and extra environment for one script invocation.
#[derive(Debug, PartialEq)]
struct Invocation {
    args: Vec<OsString>,
    env: Vec<(&'static str, OsString)>,
}

impl Invocation {
    fn new(selection: &[PathBuf], current_dir: &Path) -> Invocation {
        let mut args = Vec::with_capacity(selection.len());
        let mut paths = Vec::new();
        let mut uris = Vec::new();
        for p in selection {
            let abs = if p.is_absolute() {
                p.clone()
            } else {
                current_dir.join(p)
            };
            let arg = match abs.strip_prefix(current_dir) {
                // `./-rf`, so a file name can't be read as an option
                Ok(rel) if rel.as_os_str().as_bytes().starts_with(b"-") => {
                    Path::new(".").join(rel).into_os_string()
                }
                Ok(rel) if !rel.as_os_str().is_empty() => rel.as_os_str().to_os_string(),
                _ => abs.as_os_str().to_os_string(),
            };
            args.push(arg);
            paths.extend_from_slice(abs.as_os_str().as_bytes());
            paths.push(b'\n');
            uris.extend_from_slice(file_uri(&abs).as_bytes());
            uris.push(b'\n');
        }
        let paths = OsString::from_vec(paths);
        let env = vec![
            ("NAUTILUS_SCRIPT_SELECTED_FILE_PATHS", paths.clone()),
            ("NAUTILUS_SCRIPT_SELECTED_URIS", OsString::from_vec(uris)),
            (
                "NAUTILUS_SCRIPT_CURRENT_URI",
                OsString::from(file_uri(current_dir)),
            ),
            ("FILESPACE_SELECTED_FILES", paths),
        ];
        Invocation { args, env }
    }
}

/// `file://` URI for an absolute path; every byte except unreserved characters and `/` is
/// percent-encoded (so non-UTF-8 names round-trip).
pub fn file_uri(path: &Path) -> String {
    let mut s = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    fn os(s: &str) -> &OsStr {
        OsStr::new(s)
    }
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::{Duration, Instant};

    fn tmpdir(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!(
            "filespace-scripts-{tag}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn script(p: &Path, body: &str) {
        if let Some(par) = p.parent() {
            fs::create_dir_all(par).unwrap();
        }
        fs::write(p, body).unwrap();
        fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn labels(v: &[ScriptNode]) -> Vec<&str> {
        v.iter().map(|n| n.label.as_str()).collect()
    }

    #[test]
    fn scan_merges_and_filters() {
        let root = tmpdir("scan");
        let a = root.join("filespace");
        let b = root.join("nautilus");
        script(&a.join("item10"), "#!/bin/sh\n");
        script(&a.join("item2"), "#!/bin/sh\n");
        script(&a.join("Shared"), "#!/bin/sh\n");
        script(&a.join(".hidden"), "#!/bin/sh\n");
        script(&a.join("backup~"), "#!/bin/sh\n");
        fs::write(a.join("not-exec"), "x").unwrap();
        script(&a.join("Tools/one"), "#!/bin/sh\n");
        fs::create_dir_all(a.join("Empty")).unwrap();
        script(&b.join("Shared"), "#!/bin/sh\n"); // shadowed
        script(&b.join("Tools/two"), "#!/bin/sh\n"); // merged into Tools
        script(&b.join("Tools/one"), "#!/bin/sh\n"); // shadowed
        script(&b.join("nautilus-only"), "#!/bin/sh\n");
        symlink(a.join("item2"), b.join("linked")).unwrap();
        symlink(root.join("missing"), b.join("dangling")).unwrap();

        let tree = scan_dirs(&[a.clone(), b.clone(), root.join("does-not-exist")]);
        assert_eq!(
            labels(&tree),
            [
                "Tools",
                "item2",
                "item10",
                "linked",
                "nautilus-only",
                "Shared"
            ]
        );
        let shared = tree.iter().find(|n| n.label == "Shared").unwrap();
        assert_eq!(shared.path, a.join("Shared"));
        let tools = &tree[0];
        assert!(tools.is_dir);
        assert_eq!(tools.path, a.join("Tools"));
        assert_eq!(labels(&tools.children), ["one", "two"]);
        assert_eq!(tools.children[0].path, a.join("Tools/one"));
        assert_eq!(tools.children[1].path, b.join("Tools/two"));
        assert!(tree.iter().all(|n| n.label != "Empty"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn dirs_order() {
        let d = scripts_dirs();
        assert_eq!(d.len(), 2);
        assert!(d[0].ends_with("filespace/scripts"));
        assert!(d[1].ends_with("nautilus/scripts"));
    }

    #[test]
    fn uri_encoding() {
        assert_eq!(
            file_uri(Path::new("/a b/ü#%.txt")),
            "file:///a%20b/%C3%BC%23%25.txt"
        );
        assert_eq!(
            file_uri(Path::new(OsStr::from_bytes(b"/x\xff"))),
            "file:///x%FF"
        );
    }

    #[test]
    fn invocation_args_and_env() {
        let cwd = Path::new("/home/u/dir");
        let sel = vec![
            PathBuf::from("/home/u/dir/a b.txt"),
            PathBuf::from("/home/u/dir/sub/c"),
            PathBuf::from("/etc/x"),
            PathBuf::from("rel"),
        ];
        let inv = Invocation::new(&sel, cwd);
        assert_eq!(
            inv.args,
            [os("a b.txt"), os("sub/c"), os("/etc/x"), os("rel")]
        );
        let get = |k: &str| inv.env.iter().find(|(n, _)| *n == k).unwrap().1.clone();
        let paths = "/home/u/dir/a b.txt\n/home/u/dir/sub/c\n/etc/x\n/home/u/dir/rel\n";
        assert_eq!(get("NAUTILUS_SCRIPT_SELECTED_FILE_PATHS"), os(paths));
        assert_eq!(get("FILESPACE_SELECTED_FILES"), os(paths));
        assert_eq!(
            get("NAUTILUS_SCRIPT_SELECTED_URIS"),
            os(
                "file:///home/u/dir/a%20b.txt\nfile:///home/u/dir/sub/c\nfile:///etc/x\nfile:///home/u/dir/rel\n"
            )
        );
        assert_eq!(get("NAUTILUS_SCRIPT_CURRENT_URI"), os("file:///home/u/dir"));
        let dashed = Invocation::new(
            &[
                PathBuf::from("/home/u/dir/-rf"),
                PathBuf::from("/home/u/dir/sub/-n"),
            ],
            cwd,
        );
        assert_eq!(dashed.args, [os("./-rf"), os("sub/-n")]);
        let empty = Invocation::new(&[], cwd);
        assert!(empty.args.is_empty());
        assert_eq!(empty.env[0].1, os(""));
    }

    #[test]
    fn run_executes_directly() {
        let root = tmpdir("run");
        let work = root.join("work dir");
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("-x"), "").unwrap();
        let out = root.join("out.txt");
        let s = root.join("dump");
        script(
            &s,
            &format!(
                "#!/bin/sh\n{{ pwd; for a in \"$@\"; do echo \"arg:$a\"; done; printf %s \"$NAUTILUS_SCRIPT_SELECTED_FILE_PATHS\"; echo \"$NAUTILUS_SCRIPT_CURRENT_URI\"; }} > '{0}.part' && mv '{0}.part' '{0}'\n",
                out.display()
            ),
        );
        run(&s, &[work.join("-x"), PathBuf::from("/tmp")], &work).unwrap();
        let start = Instant::now();
        while !out.exists() && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let text = fs::read_to_string(&out).unwrap();
        let expected = format!(
            "{w}\narg:./-x\narg:/tmp\n{w}/-x\n/tmp\n{u}\n",
            w = fs::canonicalize(&work).unwrap().display(),
            u = file_uri(&work)
        );
        assert_eq!(text, expected);
        assert!(run(&root.join("nope"), &[], &work).is_err());
        fs::write(root.join("plain"), "x").unwrap();
        assert!(run(&root.join("plain"), &[], &work).is_err());
        fs::remove_dir_all(&root).unwrap();
    }
}
