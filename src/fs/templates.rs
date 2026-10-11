//! Nautilus-style "New Document" templates from the XDG templates folder (~/Templates).
//! Every regular file (or symlink to one) is a template; sub-folders become submenus;
//! hidden files and backup files (`~` suffix) are skipped. The menu label is the file name
//! without its extension; creating copies the template into the target folder under the
//! template's file name, made unique ("Name (2).ext") if it already exists.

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

/// Scan `dir` recursively (depth limit 8, sorted case-insensitively, folders first).
pub fn scan(dir: &Path) -> Vec<TemplateNode> {
    let _ = dir;
    Vec::new()
}

/// Copy `template` into `dest_dir`, choosing a unique name. Returns the created path.
pub fn instantiate(template: &Path, dest_dir: &Path) -> std::io::Result<PathBuf> {
    let _ = (template, dest_dir);
    Err(std::io::Error::other("not implemented"))
}

/// `dir/name` if free, else `dir/stem (2).ext`, `(3)`, ... (`.tar.gz`-style double extensions kept together).
pub fn unique_name(dir: &Path, name: &str) -> PathBuf {
    dir.join(name)
}
