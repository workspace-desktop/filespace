//! Opt-in, read-only local source-control inspection. Never fetches or changes revisions.
use std::os::unix::{ffi::OsStrExt, process::CommandExt};
use std::{
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum System {
    Git,
    Jj,
    Breezy,
    Hg,
}
impl System {
    fn name(self) -> &'static str {
        match self {
            Self::Git => "Git",
            Self::Jj => "Jujutsu",
            Self::Breezy => "Breezy",
            Self::Hg => "Mercurial",
        }
    }
    fn command(self) -> &'static str {
        match self {
            Self::Git => "git",
            Self::Jj => "jj",
            Self::Breezy => "brz",
            Self::Hg => "hg",
        }
    }
}
#[derive(Clone, Debug)]
pub struct Repository {
    pub system: String,
    pub root: PathBuf,
    pub branch: String,
    pub state: String,
    pub details: String,
    pub selection: String,
}
impl Repository {
    pub fn summary(&self) -> String {
        format!("{} · {} · {}", self.system, self.branch, self.state)
    }
    pub fn tooltip(&self) -> String {
        format!(
            "{}\n{}\n{}\n{}",
            self.summary(),
            self.root.display(),
            self.details,
            self.selection
        )
    }
}

fn discover(path: &Path, enabled: [bool; 4]) -> Option<(PathBuf, System)> {
    let path = path.canonicalize().ok()?;
    let dir = if path.is_dir() {
        path.as_path()
    } else {
        path.parent()?
    };
    for root in dir.ancestors() {
        // Prefer jj for colocated repositories, but allow Git when jj is disabled.
        for (on, marker, system) in [
            (enabled[1], ".jj", System::Jj),
            (enabled[0], ".git", System::Git),
            (enabled[2], ".bzr", System::Breezy),
            (enabled[3], ".hg", System::Hg),
        ] {
            if on && root.join(marker).exists() {
                return Some((root.to_owned(), system));
            }
        }
    }
    None
}

/// Bound both wall time and stored output, including helpers spawned by a CLI.
fn run(system: System, root: &Path, args: &[&str]) -> Result<String, String> {
    let mut command = Command::new(system.command());
    if system == System::Hg {
        // Even `identify` can run Git in a subrepo, bypassing our Git safety args.
        command.args(["--config", "subrepos.allowed=False"]);
    }
    command
        .current_dir(root)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("LC_ALL", "C")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env(GIT_EMPTY, "")
        .env("HGPLAIN", "1")
        // Hooks and extensions in .hg/hgrc are repository-controlled code.
        .env("HGRCSKIPREPO", "1")
        .env("PAGER", "cat")
        .process_group(0);
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        command.env_remove(key);
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("{} unavailable: {e}", system.command()))?;
    fn drain(mut pipe: impl Read) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0; 4096];
        while let Ok(n) = pipe.read(&mut buf) {
            if n == 0 {
                break;
            }
            let keep = n.min(65537usize.saturating_sub(out.len()));
            out.extend_from_slice(&buf[..keep]);
        }
        out
    }
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let out = std::thread::spawn(move || drain(stdout));
    let err = std::thread::spawn(move || drain(stderr));
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if start.elapsed() < Duration::from_secs(4) => {
                std::thread::sleep(Duration::from_millis(20))
            }
            _ => break None,
        }
    };
    // Also close pipes inherited by helper processes after the main command exits.
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.wait();
    let out = out.join().unwrap_or_default();
    let err = err.join().unwrap_or_default();
    let Some(status) = status else {
        return Err("Status check timed out".into());
    };
    if !status.success() {
        return Err(String::from_utf8_lossy(&err).chars().take(600).collect());
    }
    if out.len() > 65536 {
        return Err("Status output exceeds 64 KiB; repository is too large to summarize".into());
    }
    Ok(String::from_utf8_lossy(&out).trim_end().to_owned())
}

const GIT_EMPTY: &str = "FILESPACE_GIT_EMPTY";

fn git_skips_lazy_fetch() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let version = run(System::Git, Path::new("/"), &["--version"]).unwrap_or_default();
        let mut parts = version
            .trim_start_matches("git version ")
            .split('.')
            .map(|n| n.parse::<u32>().unwrap_or(0));
        (parts.next().unwrap_or(0), parts.next().unwrap_or(0)) >= (2, 44)
    })
}

/// Options that keep `git status` from running commands named in repository config:
/// `core.fsmonitor`, clean/process filters, and lazy fetches in partial clones.
/// Filters configured globally are disabled too: Git LFS, for one, runs commands named
/// in repository config (`lfs.extension.*`).
fn git_safety_args(root: &Path) -> Result<Vec<String>, String> {
    let config = run(System::Git, root, &["config", "--list", "-z"])?;
    let mut filters = std::collections::BTreeSet::new();
    let mut promisor = false;
    for entry in config.split('\0') {
        let key = entry.split_once('\n').map_or(entry, |(key, _)| key);
        promisor |= key == "extensions.partialclone"
            || (key.starts_with("remote.")
                && (key.ends_with(".promisor") || key.ends_with(".partialclonefilter")));
        if let Some(name) = key.strip_prefix("filter.").and_then(|k| {
            k.strip_suffix(".clean")
                .or_else(|| k.strip_suffix(".process"))
        }) {
            // Output is decoded lossily, so such a name can't be addressed.
            if name.contains(char::REPLACEMENT_CHARACTER) {
                return Err("Not checked: a Git filter name is not valid UTF-8".into());
            }
            filters.insert(name);
        }
    }
    if promisor && !git_skips_lazy_fetch() {
        return Err(
            "Not checked: partial clones need Git 2.44 or newer to check status without fetching"
                .into(),
        );
    }
    let mut args = vec!["-c".to_owned(), "core.fsmonitor=false".to_owned()];
    // --config-env, unlike -c, accepts driver names containing '='. An empty value
    // disables the driver; `required` is cleared so status doesn't fail instead.
    for name in filters {
        for key in ["clean", "process", "required"] {
            args.push(format!("--config-env=filter.{name}.{key}={GIT_EMPTY}"));
        }
    }
    Ok(args)
}

/// Whether resolving `path` passes through /proc, whose `self` links lead elsewhere
/// for Filespace than for the command it runs (different working directory and pid).
fn via_proc(path: &Path) -> bool {
    use std::path::Component;
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let push = |rest: &mut Vec<_>, path: &Path| {
        for c in path.components().rev() {
            rest.push(c.as_os_str().to_owned());
        }
    };
    push(&mut rest, path);
    let (mut resolved, mut links) = (PathBuf::from("/"), 0);
    while let Some(part) = rest.pop() {
        match Path::new(&part).components().next() {
            Some(Component::RootDir) => resolved = PathBuf::from("/"),
            Some(Component::ParentDir) => {
                resolved.pop();
            }
            Some(Component::Normal(name)) => {
                let next = resolved.join(name);
                if next.starts_with("/proc") {
                    return true;
                }
                match std::fs::read_link(&next) {
                    Ok(target) => {
                        links += 1;
                        if links > 40 {
                            return true;
                        }
                        push(&mut rest, &target);
                    }
                    Err(_) => resolved = next,
                }
            }
            _ => {}
        }
    }
    false
}

/// Reads a small regular file without blocking on a FIFO or opening a device.
/// `Ok(None)` if it doesn't exist.
fn read_regular(path: &Path) -> Result<Option<Vec<u8>>, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let unsupported = || {
        format!(
            "Not checked: {} is not a small regular file",
            path.display()
        )
    };
    if via_proc(path) {
        return Err(unsupported());
    }
    match std::fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Ok(meta) if meta.is_file() && meta.len() <= 65536 => {}
        _ => return Err(unsupported()),
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| unsupported())?;
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return Err(unsupported());
    }
    let mut bytes = Vec::new();
    file.take(65537)
        .read_to_end(&mut bytes)
        .map_err(|_| unsupported())?;
    if bytes.len() > 65536 {
        return Err(unsupported());
    }
    Ok(Some(bytes))
}

/// jj loads, and migrates into the user's config, a legacy repo or workspace config
/// file found inside `.jj`. Files jj migrated itself are symlinks into that directory.
fn jj_check_config(root: &Path) -> Result<(), String> {
    let dot_jj = root.join(".jj");
    // A secondary workspace names its repository in `.jj/repo`, read verbatim by jj.
    let repo = match dot_jj.join("repo") {
        dir if dir.is_dir() && !via_proc(&dir) => dir,
        file => match read_regular(&file)? {
            Some(target) => dot_jj.join(std::ffi::OsStr::from_bytes(&target)),
            None => file,
        },
    };
    let trusted = dirs::config_dir().and_then(|dir| dir.join("jj").canonicalize().ok());
    for file in [
        repo.join("config.toml"),
        dot_jj.join("workspace-config.toml"),
    ] {
        let trusted_symlink = || {
            file.canonicalize()
                .ok()
                .zip(trusted.as_ref())
                .is_some_and(|(target, dir)| target.starts_with(dir))
        };
        if via_proc(&file) || file.symlink_metadata().is_ok() && !trusted_symlink() {
            return Err(format!(
                "Not checked: jj would load config stored in the repository ({})",
                file.display()
            ));
        }
    }
    Ok(())
}

/// Breezy opens the branch a checkout refers to, a bound branch's master and a stacked
/// branch's fallback even for `status`, and those may be remote (ssh, http, bzr://).
/// Only plainly local chains are checked: `file:///` URLs as Breezy writes them, in
/// branch.conf files without quoting, comments after values, sections or expansion.
fn breezy_check_locations(root: &Path) -> Result<(), String> {
    fn refuse(what: impl std::fmt::Display) -> Result<(), String> {
        Err(format!("Not checked: Breezy {what}"))
    }
    /// The local path for a URL Breezy would resolve to the same directory.
    fn local(url: &str) -> Option<PathBuf> {
        let path = url.strip_prefix("file:///")?;
        let mut out = std::ffi::OsString::from("/");
        for (i, segment) in path
            .strip_suffix('/')
            .unwrap_or(path)
            .split('/')
            .enumerate()
        {
            let (mut bytes, mut rest) = (Vec::new(), segment.as_bytes());
            while let Some((&b, tail)) = rest.split_first() {
                if b == b'%' {
                    let hex = tail
                        .get(..2)
                        .filter(|h| h.iter().all(u8::is_ascii_hexdigit))?;
                    let byte = u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?;
                    if byte == 0 || byte == b'/' {
                        return None;
                    }
                    bytes.push(byte);
                    rest = &tail[2..];
                } else if b.is_ascii_alphanumeric() || b"-._~+@".contains(&b) {
                    bytes.push(b);
                    rest = tail;
                } else {
                    return None;
                }
            }
            // Breezy decodes escapes as UTF-8, replacing invalid sequences.
            if std::str::from_utf8(&bytes).is_err()
                || matches!(bytes.as_slice(), b"" | b"." | b"..")
            {
                return None;
            }
            if i > 0 {
                out.push("/");
            }
            out.push(std::ffi::OsStr::from_bytes(&bytes));
        }
        Some(out.into())
    }
    fn plain_conf(text: &str) -> Option<std::collections::HashMap<&str, &str>> {
        // ConfigObj also splits lines at '\r' and Unicode separators, even in comments.
        if text.contains(|c: char| {
            (c.is_control() && c != '\n' && c != '\t') || "\u{2028}\u{2029}\u{feff}".contains(c)
        }) {
            return None;
        }
        let mut values = std::collections::HashMap::new();
        for line in text.split('\n') {
            let line = line.trim_matches([' ', '\t']);
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, value) = line.split_once('=')?;
            let (key, value) = (
                key.trim_matches([' ', '\t']),
                value.trim_matches([' ', '\t']),
            );
            let plain_key = key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b));
            let plain_value = !value.contains(|c: char| {
                c.is_control() || "\"'#\\=[]{}\u{2028}\u{2029}\u{feff}".contains(c)
            });
            if key.is_empty() || !plain_key || !plain_value || values.insert(key, value).is_some() {
                return None;
            }
        }
        Some(values)
    }
    let mut pending = vec![root.to_owned()];
    let mut seen = std::collections::HashSet::new();
    while let Some(dir) = pending.pop() {
        if !seen.insert(dir.clone()) {
            continue;
        }
        if seen.len() > 32 {
            return refuse("branch references nest too deeply");
        }
        let mut branches = vec![dir.join(".bzr/branch")];
        if via_proc(&dir) {
            return refuse(format!("branch location {} is not stable", dir.display()));
        }
        if let Ok(entries) = std::fs::read_dir(dir.join(".bzr/branches")) {
            branches.extend(entries.flatten().map(|e| e.path()));
        }
        for branch in branches {
            if read_regular(&branch.join("bound"))?.is_some() {
                return refuse("branch uses the legacy bound-branch format");
            }
            let mut locations = Vec::new();
            if let Some(location) = read_regular(&branch.join("location"))? {
                locations.push(String::from_utf8_lossy(&location).into_owned());
            }
            let conf = read_regular(&branch.join("branch.conf"))?.unwrap_or_default();
            let Some(conf) = std::str::from_utf8(&conf).ok().and_then(plain_conf) else {
                return refuse(format!(
                    "{} has unsupported syntax",
                    branch.join("branch.conf").display()
                ));
            };
            // Unbinding keeps bound_location and sets bound = False.
            let unbound = conf.get("bound").is_some_and(|b| {
                matches!(
                    b.to_ascii_lowercase().as_str(),
                    "false" | "0" | "no" | "n" | "off"
                )
            });
            if !unbound {
                locations.extend(conf.get("bound_location").map(|l| l.to_string()));
            }
            locations.extend(
                conf.get("stacked_on_location")
                    .filter(|l| !l.is_empty())
                    .map(|l| l.to_string()),
            );
            for location in locations {
                match local(&location) {
                    Some(path) => pending.push(path),
                    None => return refuse(format!("branch refers to {location}")),
                }
            }
        }
    }
    Ok(())
}

fn git_state(status: &str) -> String {
    if status.is_empty() {
        return "Clean".into();
    }
    let (mut staged, mut modified, mut untracked, mut conflicts) = (0, 0, 0, 0);
    for line in status.lines() {
        let code = line.get(..2).unwrap_or("");
        if code == "??" {
            untracked += 1;
        } else if matches!(code, "DD" | "AU" | "UD" | "UA" | "DU" | "AA" | "UU") {
            conflicts += 1;
        } else {
            if code.as_bytes().first().is_some_and(|b| *b != b' ') {
                staged += 1;
            }
            if code.as_bytes().get(1).is_some_and(|b| *b != b' ') {
                modified += 1;
            }
        }
    }
    [
        (staged, "staged"),
        (modified, "unstaged"),
        (untracked, "untracked"),
        (conflicts, "conflicts"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, label)| format!("{n} {label}"))
    .collect::<Vec<_>>()
    .join(" · ")
}

pub fn inspect(path: &Path, enabled: [bool; 4]) -> Option<Repository> {
    let (root, system) = discover(path, enabled)?;
    let mut repo = Repository {
        system: system.name().into(),
        root: root.clone(),
        branch: String::new(),
        state: String::new(),
        details: String::new(),
        selection: String::new(),
    };
    let result = (|| -> Result<(), String> {
        match system {
            System::Jj => jj_check_config(&root)?,
            System::Breezy => breezy_check_locations(&root)?,
            System::Git | System::Hg => {}
        }
        let safety = match system {
            System::Git => git_safety_args(&root)?,
            _ => Vec::new(),
        };
        let git = |args: &[&str]| {
            let args: Vec<&str> = safety
                .iter()
                .map(String::as_str)
                .chain(args.iter().copied())
                .collect();
            run(system, &root, &args)
        };
        let (branch, status) = match system {
            System::Git => {
                let output = git(&[
                    "status",
                    "--porcelain=v1",
                    "--branch",
                    "--untracked-files=normal",
                    // Inspecting submodule work trees would apply their own config;
                    // a submodule checked out at another commit is still reported.
                    "--ignore-submodules=dirty",
                ])?;
                let (branch, state) = output.split_once('\n').unwrap_or((&output, ""));
                (
                    branch.trim_start_matches("## ").to_owned(),
                    state.to_owned(),
                )
            }
            System::Jj => {
                let branch = run(
                    system,
                    &root,
                    &[
                        "--ignore-working-copy",
                        "--at-operation=@",
                        "--color",
                        "never",
                        "--no-pager",
                        "log",
                        "-r",
                        "@",
                        "--no-graph",
                        "-T",
                        "change_id.short() ++ \" \" ++ bookmarks",
                    ],
                )?;
                let status = run(
                    system,
                    &root,
                    &[
                        "--ignore-working-copy",
                        "--at-operation=@",
                        "--color",
                        "never",
                        "--no-pager",
                        "status",
                    ],
                )?;
                (branch, status)
            }
            System::Breezy => (
                run(system, &root, &["nick"])?,
                run(system, &root, &["status", "--short"])?,
            ),
            System::Hg => (
                run(
                    system,
                    &root,
                    &["identify", "--id", "--branch", "--bookmarks"],
                )?,
                run(system, &root, &["status"])?,
            ),
        };
        repo.branch = branch;
        repo.state = if system == System::Jj {
            "snapshot status".into()
        } else if system == System::Git {
            git_state(&status)
        } else if status.is_empty() {
            "Clean".into()
        } else {
            format!("{} status entries", status.lines().count())
        };
        repo.details = if system == System::Jj {
            format!("Last snapshot only; live edits are not snapshotted by Filespace.\n{status}")
        } else if status.is_empty() {
            "No pending changes or untracked files".into()
        } else {
            status
        };
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_owned());
        if canonical != root {
            let relative = canonical
                .strip_prefix(&root)
                .unwrap_or(&canonical)
                .to_string_lossy();
            let relative = format!("./{relative}");
            let status = match system {
                System::Git => git(&[
                    "--literal-pathspecs",
                    "status",
                    "--porcelain=v1",
                    "--ignored",
                    "--ignore-submodules=dirty",
                    "--",
                    &relative,
                ])?,
                System::Hg => run(system, &root, &["status", "--all", "--", &relative])?,
                System::Breezy => run(system, &root, &["status", "--short", "--", &relative])?,
                System::Jj => {
                    "See snapshot status above (live file changes are not inspected)".into()
                }
            };
            repo.selection = if status.is_empty() {
                "No reported changes for selection".into()
            } else {
                status
            };
        }
        Ok(())
    })();
    if let Err(error) = result {
        repo.state = "Status unavailable".into();
        repo.details = error;
    }
    Some(repo)
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture(PathBuf);
    impl Fixture {
        fn new(name: &str) -> Self {
            let p =
                std::env::temp_dir().join(format!("filespace-vcs-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn command(root: &Path, bin: &str, args: &[&str]) {
        let out = Command::new(bin)
            .args(args)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    #[test]
    fn git_summary_distinguishes_conflicts_staged_and_untracked() {
        assert_eq!(git_state(""), "Clean");
        assert_eq!(
            git_state("M  staged\n M unstaged\nMM both\n?? new\nUU conflict\nAA conflict2"),
            "2 staged · 2 unstaged · 1 untracked · 2 conflicts"
        );
    }
    #[test]
    fn broken_repository_is_not_reported_clean() {
        let f = Fixture::new("broken");
        std::fs::write(f.0.join(".git"), "gitdir: /nonexistent/filespace-fixture").unwrap();
        let repo = inspect(&f.0, [true, false, false, false]).unwrap();
        assert_eq!(repo.state, "Status unavailable");
        assert!(!repo.details.is_empty());
    }
    #[test]
    fn discovery_respects_opt_in_nested_and_colocated_repositories() {
        let f = Fixture::new("discovery");
        let root = &f.0;
        std::fs::create_dir_all(root.join("nested/deep")).unwrap();
        std::fs::write(root.join(".git"), "gitdir: elsewhere").unwrap();
        std::fs::create_dir(root.join(".jj")).unwrap();
        assert!(discover(root, [false; 4]).is_none());
        assert_eq!(discover(root, [true; 4]).unwrap().1, System::Jj);
        assert_eq!(
            discover(root, [true, false, false, false]).unwrap().1,
            System::Git
        );
        for (marker, system) in [(".hg", System::Hg), (".bzr", System::Breezy)] {
            std::fs::create_dir(root.join("nested").join(marker)).unwrap();
            assert_eq!(
                discover(&root.join("nested/deep"), [true; 4]),
                Some((root.join("nested"), system))
            );
            std::fs::remove_dir(root.join("nested").join(marker)).unwrap();
        }
    }
    #[test]
    fn git_reports_branch_and_scoped_changes_without_modifying_index() {
        let f = Fixture::new("git");
        let root = &f.0;
        command(root, "git", &["init", "-b", "fixture"]);
        std::fs::write(root.join("tracked.txt"), "before").unwrap();
        command(root, "git", &["add", "tracked.txt"]);
        command(
            root,
            "git",
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "initial",
            ],
        );
        let enabled = [true, false, false, false];
        let clean = inspect(root, enabled).unwrap();
        assert_eq!(clean.branch, "fixture");
        assert_eq!(clean.state, "Clean");
        std::fs::write(root.join("tracked.txt"), "after").unwrap();
        std::fs::write(root.join("untracked.txt"), "new").unwrap();
        let index = std::fs::read(root.join(".git/index")).unwrap();
        let status = inspect(&root.join("tracked.txt"), enabled).unwrap();
        assert!(status.details.contains(" M tracked.txt"));
        assert!(status.details.contains("?? untracked.txt"));
        assert!(status.selection.contains("tracked.txt"));
        assert!(!status.selection.contains("untracked.txt"));
        assert_eq!(index, std::fs::read(root.join(".git/index")).unwrap());
        let linked = root.join("linked");
        command(
            root,
            "git",
            &[
                "worktree",
                "add",
                "-b",
                "linked-branch",
                linked.to_str().unwrap(),
            ],
        );
        let repo = inspect(&linked, enabled).unwrap();
        assert_eq!(repo.root, linked);
        assert_eq!(repo.branch, "linked-branch");
        assert_eq!(repo.state, "Clean");
    }
    #[test]
    fn mercurial_reports_branch_and_file_state() {
        if Command::new("hg").arg("--version").output().is_err() {
            return;
        }
        let f = Fixture::new("hg");
        let root = &f.0;
        command(root, "hg", &["init"]);
        command(root, "hg", &["branch", "fixture"]);
        std::fs::write(root.join("new.txt"), "new").unwrap();
        let repo = inspect(&root.join("new.txt"), [false, false, false, true]).unwrap();
        assert!(repo.branch.contains("fixture"), "{}", repo.tooltip());
        assert!(repo.selection.contains("? new.txt"), "{}", repo.tooltip());
    }
    #[test]
    fn jj_inspection_does_not_snapshot_working_copy() {
        if Command::new("jj").arg("--version").output().is_err() {
            return;
        }
        let f = Fixture::new("jj");
        let root = &f.0;
        command(root, "jj", &["git", "init"]);
        let before = run(
            System::Jj,
            root,
            &[
                "--ignore-working-copy",
                "op",
                "log",
                "--no-graph",
                "--limit",
                "1",
                "-T",
                "id",
            ],
        )
        .unwrap();
        std::fs::write(root.join("new.txt"), "unsnapshotted").unwrap();
        let repo = inspect(root, [true, true, false, false]).unwrap();
        assert_eq!(repo.system, "Jujutsu");
        assert_eq!(repo.state, "snapshot status", "{}", repo.tooltip());
        assert!(!repo.branch.is_empty());
        let after = run(
            System::Jj,
            root,
            &[
                "--ignore-working-copy",
                "op",
                "log",
                "--no-graph",
                "--limit",
                "1",
                "-T",
                "id",
            ],
        )
        .unwrap();
        assert_eq!(before, after);
    }
    #[test]
    fn breezy_reports_branch_and_untracked_file() {
        if Command::new("brz").arg("--version").output().is_err() {
            return;
        }
        let f = Fixture::new("breezy");
        let root = &f.0;
        command(root, "brz", &["init"]);
        command(root, "brz", &["nick", "fixture"]);
        let enabled = [false, false, true, false];
        let clean = inspect(root, enabled).unwrap();
        assert_eq!(clean.branch, "fixture");
        assert_eq!(clean.state, "Clean");
        std::fs::write(root.join("new.txt"), "new").unwrap();
        let repo = inspect(&root.join("new.txt"), enabled).unwrap();
        assert!(repo.details.contains("new.txt"), "{}", repo.details);
        assert!(repo.selection.contains("new.txt"), "{}", repo.selection);
    }
    /// A shell script that records it ran in `marker`, then passes stdin through.
    fn tripwire(dir: &Path, name: &str, exit: &str) -> (PathBuf, PathBuf) {
        let script = dir.join(format!("{name}.sh"));
        let marker = dir.join(format!("{name}.ran"));
        std::fs::write(
            &script,
            format!("#!/bin/sh\ntouch '{}'\n{exit}\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        (script, marker)
    }
    fn make_stat_dirty(path: &Path) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000))
            .unwrap();
    }
    fn git_commit_all(root: &Path) {
        command(root, "git", &["add", "-A"]);
        command(
            root,
            "git",
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "fixture",
            ],
        );
    }
    #[test]
    fn git_status_does_not_run_repository_configured_commands() {
        let f = Fixture::new("git-hostile");
        let (root, tools) = (f.0.join("repo"), f.0.join("tools"));
        let sub = f.0.join("sub");
        for dir in [&root, &tools, &sub] {
            std::fs::create_dir_all(dir).unwrap();
        }
        command(&sub, "git", &["init", "-q", "-b", "main"]);
        std::fs::write(sub.join("s.txt"), "sub").unwrap();
        git_commit_all(&sub);
        command(&root, "git", &["init", "-q", "-b", "fixture"]);
        for name in ["a.txt", "b.md"] {
            std::fs::write(root.join(name), name).unwrap();
        }
        command(
            &root,
            "git",
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "--quiet",
                "add",
                sub.to_str().unwrap(),
                "sub",
            ],
        );
        git_commit_all(&root);
        let (fsmonitor, fsmonitor_ran) = tripwire(&tools, "fsmonitor", "exit 1");
        let (clean, clean_ran) = tripwire(&tools, "clean", "exec cat");
        let (included, included_ran) = tripwire(&tools, "included", "exec cat");
        let (sub_clean, sub_clean_ran) = tripwire(&tools, "sub-clean", "exec cat");
        let config = |dir: &Path, key: &str, value: &str| {
            command(dir, "git", &["config", key, value]);
        };
        config(&root, "core.fsmonitor", fsmonitor.to_str().unwrap());
        config(&root, "filter.evil.clean", clean.to_str().unwrap());
        config(&root, "filter.evil.required", "true");
        // `-c filter.e=vil.clean=` would set `filter.e` instead of disabling this driver.
        let include = tools.join("include.cfg");
        std::fs::write(
            &include,
            format!("[filter \"e=vil\"]\n\tprocess = {}\n", included.display()),
        )
        .unwrap();
        config(&root, "include.path", include.to_str().unwrap());
        std::fs::write(
            root.join(".git/info/attributes"),
            "*.txt filter=evil\n*.md filter=e=vil\n",
        )
        .unwrap();
        let sub_git = root.join(".git/modules/sub");
        config(
            &root.join("sub"),
            "filter.subevil.clean",
            sub_clean.to_str().unwrap(),
        );
        std::fs::write(sub_git.join("info/attributes"), "*.txt filter=subevil\n").unwrap();
        for file in ["a.txt", "b.md", "sub/s.txt"] {
            make_stat_dirty(&root.join(file));
        }
        let enabled = [true, false, false, false];
        let repo = inspect(&root.join("a.txt"), enabled).unwrap();
        assert_eq!(repo.state, "Clean", "{}", repo.tooltip());
        assert_eq!(repo.branch, "fixture");
        for marker in [&fsmonitor_ran, &clean_ran, &included_ran, &sub_clean_ran] {
            assert!(!marker.exists(), "{} ran", marker.display());
        }
        // The same repository does run them under a plain `git status`.
        let plain = Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(&root)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(plain.status.success());
        for marker in [&fsmonitor_ran, &clean_ran, &included_ran, &sub_clean_ran] {
            assert!(marker.exists(), "{} did not run", marker.display());
        }
    }
    #[test]
    fn git_status_does_not_lazily_fetch_in_partial_clones() {
        let f = Fixture::new("git-partial");
        let (source, clone) = (f.0.join("source"), f.0.join("clone"));
        std::fs::create_dir_all(source.join("dir")).unwrap();
        command(&source, "git", &["init", "-q", "-b", "main"]);
        std::fs::write(source.join("dir/file.txt"), "x").unwrap();
        git_commit_all(&source);
        command(
            &source,
            "git",
            &["config", "uploadpack.allowFilter", "true"],
        );
        let url = format!("file://{}", source.display());
        command(
            &f.0,
            "git",
            &[
                "clone",
                "-q",
                "--no-checkout",
                "--filter=tree:0",
                &url,
                clone.to_str().unwrap(),
            ],
        );
        let (fetch, fetch_ran) = tripwire(&f.0, "fetch", "exit 1");
        let remote = format!("ext::{} %S", fetch.display());
        command(&clone, "git", &["config", "remote.origin.url", &remote]);
        command(&clone, "git", &["config", "protocol.allow", "always"]);
        inspect(&clone, [true, false, false, false]).unwrap();
        assert!(!fetch_ran.exists());
    }
    #[test]
    fn mercurial_ignores_repository_hooks_and_extensions() {
        if Command::new("hg").arg("--version").output().is_err() {
            return;
        }
        let f = Fixture::new("hg-hostile");
        let root = &f.0.join("repo");
        std::fs::create_dir_all(root).unwrap();
        command(root, "hg", &["init"]);
        let (hook, hook_ran) = tripwire(&f.0, "hook", "exit 0");
        let extension_ran = f.0.join("extension.ran");
        let extension = f.0.join("extension.py");
        std::fs::write(
            &extension,
            format!("open({:?}, 'w').close()\n", extension_ran.to_str().unwrap()),
        )
        .unwrap();
        std::fs::write(
            root.join(".hg/hgrc"),
            format!(
                "[hooks]\npre-status = {0}\npre-identify = {0}\n[extensions]\nfixture = {1}\n",
                hook.display(),
                extension.display()
            ),
        )
        .unwrap();
        std::fs::write(root.join("new.txt"), "new").unwrap();
        let repo = inspect(&root.join("new.txt"), [false, false, false, true]).unwrap();
        assert!(repo.selection.contains("? new.txt"), "{}", repo.tooltip());
        assert!(!hook_ran.exists() && !extension_ran.exists());
    }
    #[test]
    fn mercurial_does_not_run_commands_in_git_subrepositories() {
        if Command::new("hg").arg("--version").output().is_err() {
            return;
        }
        let f = Fixture::new("hg-git-subrepo");
        let root = f.0.join("repo");
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        command(&root, "hg", &["init"]);
        command(&sub, "git", &["init", "-q", "-b", "main"]);
        std::fs::write(sub.join("tracked.txt"), "fixture").unwrap();
        git_commit_all(&sub);
        let revision = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&sub)
            .output()
            .unwrap();
        assert!(revision.status.success());
        std::fs::write(root.join(".hgsub"), "sub = [git]sub\n").unwrap();
        std::fs::write(
            root.join(".hgsubstate"),
            format!(
                "{} sub\n",
                String::from_utf8(revision.stdout).unwrap().trim()
            ),
        )
        .unwrap();
        command(&root, "hg", &["add", ".hgsub", ".hgsubstate"]);
        command(
            &root,
            "hg",
            &[
                "--config",
                "subrepos.git:allowed=True",
                "commit",
                "-u",
                "Fixture <fixture@example.invalid>",
                "-m",
                "fixture",
            ],
        );
        let (fsmonitor, marker) = tripwire(&f.0, "subrepo-fsmonitor", "exit 1");
        command(
            &sub,
            "git",
            &["config", "core.fsmonitor", fsmonitor.to_str().unwrap()],
        );
        // Equivalent to a trusted user enabling Git subrepos in their Mercurial config.
        let args = [
            "--config",
            "subrepos.git:allowed=True",
            "identify",
            "--id",
            "--branch",
            "--bookmarks",
        ];
        let result = run(System::Hg, &root, &args);
        assert!(
            !marker.exists(),
            "Mercurial executed the subrepo's fsmonitor"
        );
        assert!(result.is_err_and(|error| error.contains("subrepo")));
        let plain = Command::new("hg")
            .args(args)
            .current_dir(&root)
            .env("HGRCSKIPREPO", "1")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            plain.status.success(),
            "{}",
            String::from_utf8_lossy(&plain.stderr)
        );
        assert!(
            marker.exists(),
            "The unprotected command did not exercise fsmonitor"
        );
    }
    #[test]
    fn git_filter_names_that_are_not_utf8_are_refused() {
        let f = Fixture::new("git-non-utf8");
        let root = &f.0;
        command(root, "git", &["init", "-q", "-b", "fixture"]);
        let mut config = std::fs::OpenOptions::new()
            .append(true)
            .open(root.join(".git/config"))
            .unwrap();
        std::io::Write::write_all(&mut config, b"[filter \"\xff\"]\n\tclean = false\n").unwrap();
        let repo = inspect(root, [true, false, false, false]).unwrap();
        assert_eq!(repo.state, "Status unavailable");
        assert!(repo.details.contains("UTF-8"), "{}", repo.details);
    }
    #[test]
    fn jj_config_inside_the_repository_is_refused() {
        let f = Fixture::new("jj-config");
        let root = &f.0;
        std::fs::create_dir_all(root.join(".jj/repo")).unwrap();
        assert!(jj_check_config(root).is_ok());
        let legacy = root.join(".jj/repo/config.toml");
        std::fs::write(&legacy, "").unwrap();
        assert!(jj_check_config(root).is_err());
        std::fs::remove_file(&legacy).unwrap();
        std::os::unix::fs::symlink("../../evil.toml", &legacy).unwrap();
        assert!(jj_check_config(root).is_err());
        std::fs::remove_file(&legacy).unwrap();
        let workspace = root.join(".jj/workspace-config.toml");
        std::fs::write(&workspace, "").unwrap();
        assert!(jj_check_config(root).is_err());
        std::fs::remove_file(&workspace).unwrap();
        // A secondary workspace's repository is found through `.jj/repo`.
        let other = root.join("main/.jj/repo");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("config.toml"), "").unwrap();
        let ws = root.join("ws/.jj");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("repo"), "../../main/.jj/repo").unwrap();
        let repo = inspect(&root.join("ws"), [false, true, false, false]).unwrap();
        assert_eq!(repo.state, "Status unavailable");
        assert!(repo.details.contains("config.toml"), "{}", repo.details);
        std::fs::remove_file(ws.join("repo")).unwrap();
        std::os::unix::fs::symlink("/proc/self/cwd/main/.jj/repo", ws.join("repo")).unwrap();
        assert!(jj_check_config(&root.join("ws")).is_err());
        // A FIFO is refused instead of blocking the check.
        std::fs::remove_file(ws.join("repo")).unwrap();
        let fifo = std::ffi::CString::new(ws.join("repo").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(jj_check_config(&root.join("ws")).is_err());
    }
    #[test]
    fn breezy_remote_branch_references_are_refused() {
        let f = Fixture::new("brz-remote");
        let root = &f.0.join("co");
        let branch = root.join(".bzr/branch");
        std::fs::create_dir_all(&branch).unwrap();
        let check = |location: &str| {
            std::fs::write(branch.join("location"), location).unwrap();
            breezy_check_locations(root)
        };
        assert!(breezy_check_locations(root).is_ok());
        assert!(check("bzr+ssh://attacker.invalid/x").is_err());
        // Local references are followed, including colocated branches and escapes.
        let target = f.0.join("my trunk");
        std::fs::create_dir_all(target.join(".bzr/branches/feature")).unwrap();
        let url = format!("file://{}/", f.0.join("my%20trunk").display());
        assert!(check(&url).is_ok());
        let conf = target.join(".bzr/branches/feature/branch.conf");
        let remote = "http://attacker.invalid/";
        for (text, ok) in [
            (format!("bound_location = {remote}\nbound = True\n"), false),
            (format!("bound_location = {remote}\nbound = False\n"), true),
            (format!("stacked_on_location = {remote}\n"), false),
            ("stacked_on_location =\nnickname = feature\n".into(), true),
            // ConfigObj syntax this check doesn't model is refused.
            (
                format!("x = '''\nbound = False\n'''\nbound_location = {remote}\n"),
                false,
            ),
            (format!("bound_location = {url} # comment\n"), false),
            (format!("bound_location = {url}\rbound = True\n"), false),
            (format!("# note\rstacked_on_location = {remote}\n"), false),
            (
                format!("# note\u{2028}stacked_on_location = {remote}\n"),
                false,
            ),
        ] {
            std::fs::write(&conf, &text).unwrap();
            assert_eq!(breezy_check_locations(root).is_ok(), ok, "{text:?}");
        }
        // Breezy runs in the checkout; /proc/self/cwd would resolve differently here.
        std::fs::remove_file(&conf).unwrap();
        std::os::unix::fs::symlink("/proc/self/cwd/remote.conf", &conf).unwrap();
        assert!(breezy_check_locations(root).is_err());
        std::fs::remove_file(&conf).unwrap();
        // Forms Breezy would resolve differently are refused.
        for location in [
            "relative/path".to_owned(),
            target.display().to_string(),
            format!("file://{}/,branch=feature", target.display()),
            format!("file://{},branch=x/", target.display()),
            format!("file://{}/../co", target.display()),
            format!("{url}\n"),
            format!("{url}x%FF/"),
            "file:///proc/self/cwd/".to_owned(),
        ] {
            assert!(check(&location).is_err(), "{location}");
        }
        let repo = inspect(root, [false, false, true, false]).unwrap();
        assert_eq!(repo.state, "Status unavailable");
    }
}
