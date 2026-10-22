//! Nautilus-style "New Document" templates from the XDG templates folder (~/Templates).
//! Every regular file (or symlink to one) is a template; sub-folders become submenus;
//! hidden files and backup files (`~` suffix) are skipped. The menu label is the file name
//! without its extension; creating copies the template into the target folder under the
//! template's file name, made unique ("Name (2).ext") if it already exists.

use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
pub struct TemplateNode {
    /// Menu label (file stem for files, folder name for folders).
    pub label: String,
    pub path: PathBuf,
    /// Empty for files. Folders with no usable templates are omitted.
    pub children: Vec<TemplateNode>,
    pub is_dir: bool,
}

const MAX_DEPTH: usize = 8;

/// Scan `dir` recursively (depth limit 8, sorted case-insensitively, folders first).
pub fn scan(dir: &Path) -> Vec<TemplateNode> {
    scan_level(dir, 0)
}

fn scan_level(dir: &Path, depth: usize) -> Vec<TemplateNode> {
    if depth >= MAX_DEPTH {
        return Vec::new();
    }
    let Ok(rd) = fs::read_dir(dir) else { return Vec::new() };
    let mut out = Vec::new();
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name.ends_with('~') {
            continue;
        }
        let path = ent.path();
        // follow symlinks (to files and folders)
        let Ok(meta) = fs::metadata(&path) else { continue };
        if meta.is_dir() {
            let children = scan_level(&path, depth + 1);
            if !children.is_empty() {
                out.push(TemplateNode { label: name, path, children, is_dir: true });
            }
        } else if meta.is_file() {
            out.push(TemplateNode { label: label_for(&name), path, children: Vec::new(), is_dir: false });
        }
    }
    out.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
            .then_with(|| a.label.cmp(&b.label))
    });
    out
}

/// Menu label: file name minus its last extension (full name if that would leave nothing).
fn label_for(name: &str) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 => name[..i].to_string(),
        _ => name.to_string(),
    }
}

/// Copy `template` into `dest_dir`, choosing a unique name. Returns the created path.
/// Bytes and the permission bits in `mask` are copied (executable script templates stay
/// executable; the root helper masks out setuid/setgid, which are then never set at all).
pub fn instantiate(template: &Path, dest_dir: &Path, mask: u32) -> io::Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let meta = fs::metadata(template)?;
    if !meta.is_file() {
        return Err(io::Error::new(ErrorKind::InvalidInput, "template is not a regular file"));
    }
    if !fs::metadata(dest_dir)?.is_dir() {
        return Err(io::Error::new(ErrorKind::NotADirectory, "destination is not a folder"));
    }
    let name = template
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "template has no file name"))?;
    let mut src = fs::File::open(template)?;
    // create_new guards against a racing creator; retry with the next free name.
    for _ in 0..1000 {
        let dest = unique_name(dest_dir, &name);
        let mut out = match OpenOptions::new().write(true).create_new(true).open(&dest) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let res = io::copy(&mut src, &mut out).and_then(|_| out.set_permissions(fs::Permissions::from_mode(meta.permissions().mode() & mask)));
        if let Err(e) = res {
            drop(out);
            let _ = fs::remove_file(&dest);
            return Err(e);
        }
        return Ok(dest);
    }
    Err(io::Error::new(ErrorKind::AlreadyExists, "could not find a free name"))
}

/// Double extensions that are kept together when making names unique.
const DOUBLE_EXTS: &[&str] = &["tar.gz", "tar.bz2", "tar.xz", "tar.zst", "tar.lz", "tar.lzma", "tar.Z", "tar.lz4", "tar.br"];

/// Split a file name into (stem, extension-with-dot). Hidden names without a further dot
/// (".bashrc") and names without a dot have an empty extension; `.tar.gz`-style double
/// extensions are kept together.
pub fn split_name(name: &str) -> (&str, &str) {
    let lower = name.to_ascii_lowercase();
    for ext in DOUBLE_EXTS {
        let dotted = format!(".{}", ext.to_ascii_lowercase());
        if lower.ends_with(&dotted) && name.len() > dotted.len() {
            let i = name.len() - dotted.len();
            return (&name[..i], &name[i..]);
        }
    }
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

fn exists_nofollow(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok()
}

/// `dir/name` if free, else `dir/stem (2).ext`, `(3)`, ... (`.tar.gz`-style double extensions kept together).
pub fn unique_name(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !exists_nofollow(&first) {
        return first;
    }
    let (stem, ext) = split_name(name);
    for n in 2u64.. {
        let cand = dir.join(format!("{stem} ({n}){ext}"));
        if !exists_nofollow(&cand) {
            return cand;
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cockpit-tpl-{tag}-{}-{}", std::process::id(), rand_suffix()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn rand_suffix() -> u128 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    }

    #[test]
    fn split_names() {
        assert_eq!(split_name("a.txt"), ("a", ".txt"));
        assert_eq!(split_name("a.tar.gz"), ("a", ".tar.gz"));
        assert_eq!(split_name(".bashrc"), (".bashrc", ""));
        assert_eq!(split_name(".config.json"), (".config", ".json"));
        assert_eq!(split_name("noext"), ("noext", ""));
        assert_eq!(split_name("trailing."), ("trailing.", ""));
        assert_eq!(split_name("x.TAR.GZ"), ("x", ".TAR.GZ"));
    }

    #[test]
    fn unique_names() {
        let d = tmpdir("uniq");
        assert_eq!(unique_name(&d, "a.txt"), d.join("a.txt"));
        fs::write(d.join("a.txt"), "").unwrap();
        assert_eq!(unique_name(&d, "a.txt"), d.join("a (2).txt"));
        fs::write(d.join("a (2).txt"), "").unwrap();
        assert_eq!(unique_name(&d, "a.txt"), d.join("a (3).txt"));
        fs::write(d.join("b.tar.gz"), "").unwrap();
        assert_eq!(unique_name(&d, "b.tar.gz"), d.join("b (2).tar.gz"));
        // dangling symlinks count as taken
        std::os::unix::fs::symlink(d.join("nowhere"), d.join("link")).unwrap();
        assert_eq!(unique_name(&d, "link"), d.join("link (2)"));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn scan_tree() {
        let d = tmpdir("scan");
        fs::write(d.join("Text File.txt"), "hi").unwrap();
        fs::write(d.join("alpha.md"), "").unwrap();
        fs::write(d.join(".hidden.txt"), "").unwrap();
        fs::write(d.join("backup.txt~"), "").unwrap();
        fs::write(d.join("Makefile"), "").unwrap();
        fs::create_dir(d.join("Empty")).unwrap();
        fs::create_dir_all(d.join("Office/Deeper")).unwrap();
        fs::write(d.join("Office/Sheet.ods"), "").unwrap();
        fs::create_dir(d.join("b-folder")).unwrap();
        fs::write(d.join("b-folder/x.sh"), "").unwrap();
        std::os::unix::fs::symlink(d.join("alpha.md"), d.join("zlink.md")).unwrap();
        std::os::unix::fs::symlink(d.join("missing"), d.join("dangling.md")).unwrap();

        let nodes = scan(&d);
        let labels: Vec<_> = nodes.iter().map(|n| n.label.as_str()).collect();
        assert_eq!(labels, vec!["b-folder", "Office", "alpha", "Makefile", "Text File", "zlink"]);
        let office = &nodes[1];
        assert!(office.is_dir);
        assert_eq!(office.children.len(), 1);
        assert_eq!(office.children[0].label, "Sheet");
        assert_eq!(office.children[0].path, d.join("Office/Sheet.ods"));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn masked_instantiate_never_sets_setuid() {
        let d = tmpdir("mask");
        fs::create_dir_all(d.join("dest")).unwrap();
        let tpl = d.join("Tool");
        fs::write(&tpl, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&tpl, fs::Permissions::from_mode(0o4755)).unwrap();
        let a = instantiate(&tpl, &d.join("dest"), 0o1777).unwrap();
        assert_eq!(fs::metadata(&a).unwrap().permissions().mode() & 0o7777, 0o755);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn instantiate_copies_bytes_and_mode() {
        let d = tmpdir("inst");
        let tpl_dir = d.join("tpl");
        let dest = d.join("dest");
        fs::create_dir_all(&tpl_dir).unwrap();
        fs::create_dir_all(&dest).unwrap();
        let tpl = tpl_dir.join("Script.sh");
        fs::write(&tpl, "#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(&tpl, fs::Permissions::from_mode(0o755)).unwrap();

        let a = instantiate(&tpl, &dest, 0o7777).unwrap();
        assert_eq!(a, dest.join("Script.sh"));
        assert_eq!(fs::read_to_string(&a).unwrap(), "#!/bin/sh\necho hi\n");
        assert_eq!(fs::metadata(&a).unwrap().permissions().mode() & 0o777, 0o755);
        let b = instantiate(&tpl, &dest, 0o7777).unwrap();
        assert_eq!(b, dest.join("Script (2).sh"));
        assert!(instantiate(&tpl_dir, &dest, 0o7777).is_err());
        fs::remove_dir_all(&d).unwrap();
    }
}
