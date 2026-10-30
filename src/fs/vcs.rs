//! Opt-in, read-only local source-control inspection. Never fetches or changes revisions.
use std::os::unix::{
    ffi::{OsStrExt, OsStringExt},
    process::CommandExt,
};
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

const GIT_EMPTY: &str = "COCKPIT_GIT_EMPTY";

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
/// System and global config belong to the user and stay in effect.
fn git_safety_args(root: &Path) -> Result<Vec<String>, String> {
    let config = run(
        System::Git,
        root,
        &["config", "--list", "--show-scope", "-z"],
    )?;
    let mut filters = std::collections::BTreeSet::new();
    let mut promisor = false;
    let mut fields = config.split('\0');
    while let (Some(scope), Some(entry)) = (fields.next(), fields.next()) {
        let key = entry.split_once('\n').map_or(entry, |(key, _)| key);
        promisor |= key == "extensions.partialclone"
            || (key.starts_with("remote.") && key.ends_with(".promisor"));
        if !matches!(scope, "system" | "global")
            && let Some(name) = key.strip_prefix("filter.").and_then(|k| {
                k.strip_suffix(".clean")
                    .or_else(|| k.strip_suffix(".process"))
            })
        {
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

/// jj loads, and migrates into the user's config, a legacy repo or workspace config
/// file found inside `.jj`. Files jj migrated itself are symlinks into that directory.
fn jj_repository_config(root: &Path) -> Option<PathBuf> {
    let dot_jj = root.join(".jj");
    // A secondary workspace names its repository in `.jj/repo`, read verbatim by jj.
    let repo = match std::fs::read(dot_jj.join("repo")) {
        Ok(target) => dot_jj.join(std::ffi::OsStr::from_bytes(&target)),
        Err(_) => dot_jj.join("repo"),
    };
    let trusted = dirs::config_dir().and_then(|dir| dir.join("jj").canonicalize().ok());
    [
        repo.join("config.toml"),
        dot_jj.join("workspace-config.toml"),
    ]
    .into_iter()
    .find(|file| {
        file.symlink_metadata().is_ok()
            && !file
                .canonicalize()
                .ok()
                .zip(trusted.as_ref())
                .is_some_and(|(target, dir)| target.starts_with(dir))
    })
}

/// Breezy opens the branch a checkout refers to, and the master of a bound branch,
/// even for `status`; remote ones mean ssh or network access to a host named by the
/// repository. Returns the first non-local location reachable from `root`.
fn breezy_remote_branch(root: &Path) -> Option<String> {
    fn local(location: &str) -> Option<PathBuf> {
        let path = location.strip_prefix("file://").unwrap_or(location);
        if !path.starts_with('/') {
            return None;
        }
        // Drop segment parameters such as `,branch=name`; colocated branches are all checked.
        let path = match path.rsplit_once('/') {
            Some((dir, last)) => &path[..dir.len() + 1 + last.find(',').unwrap_or(last.len())],
            None => path,
        };
        let (mut bytes, mut rest) = (Vec::new(), path.as_bytes());
        while let Some((&b, tail)) = rest.split_first() {
            let hex = tail
                .get(..2)
                .and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
            match (b, hex) {
                (b'%', Some(byte)) => {
                    bytes.push(byte);
                    rest = &tail[2..];
                }
                _ => {
                    bytes.push(b);
                    rest = tail;
                }
            }
        }
        Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
    }
    let mut pending = vec![root.to_owned()];
    let mut seen = std::collections::HashSet::new();
    while let Some(dir) = pending.pop() {
        if !seen.insert(dir.clone()) {
            continue;
        }
        if seen.len() > 32 {
            return Some("too many branch references".into());
        }
        let mut branches = vec![dir.join(".bzr/branch")];
        if let Ok(entries) = std::fs::read_dir(dir.join(".bzr/branches")) {
            branches.extend(entries.flatten().map(|e| e.path()));
        }
        for branch in branches {
            let mut locations = Vec::new();
            for file in ["location", "bound"] {
                if let Ok(text) = std::fs::read_to_string(branch.join(file)) {
                    locations.push(text.trim().to_owned());
                }
            }
            let conf = std::fs::read_to_string(branch.join("branch.conf")).unwrap_or_default();
            let value = |name: &str| {
                conf.lines().find_map(|line| {
                    let (key, value) = line.split_once('=')?;
                    (key.trim() == name).then(|| value.trim().trim_matches('"').to_owned())
                })
            };
            // Unbinding keeps bound_location and sets bound = False.
            let unbound = value("bound").is_some_and(|b| {
                matches!(
                    b.to_ascii_lowercase().as_str(),
                    "false" | "0" | "no" | "n" | "off"
                )
            });
            if !unbound {
                locations.extend(value("bound_location"));
            }
            for location in locations {
                match local(&location) {
                    Some(path) => pending.push(path),
                    None => return Some(location),
                }
            }
        }
    }
    None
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
        let safety = match system {
            System::Git => git_safety_args(&root)?,
            System::Jj => match jj_repository_config(&root) {
                Some(file) => {
                    return Err(format!(
                        "Not checked: jj would load config stored in the repository ({})",
                        file.display()
                    ));
                }
                None => Vec::new(),
            },
            System::Breezy => match breezy_remote_branch(&root) {
                Some(location) => {
                    return Err(format!(
                        "Not checked: the branch refers to a non-local location ({location})"
                    ));
                }
                None => Vec::new(),
            },
            System::Hg => Vec::new(),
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
            format!("Last snapshot only; live edits are not snapshotted by Cockpit.\n{status}")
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
            let p = std::env::temp_dir().join(format!("cockpit-vcs-{name}-{}", std::process::id()));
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
        std::fs::write(f.0.join(".git"), "gitdir: /nonexistent/cockpit-fixture").unwrap();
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
    fn jj_config_inside_the_repository_is_refused() {
        let f = Fixture::new("jj-config");
        let root = &f.0;
        std::fs::create_dir_all(root.join(".jj/repo")).unwrap();
        assert_eq!(jj_repository_config(root), None);
        let legacy = root.join(".jj/repo/config.toml");
        std::fs::write(&legacy, "").unwrap();
        assert_eq!(jj_repository_config(root), Some(legacy.clone()));
        std::fs::remove_file(&legacy).unwrap();
        std::os::unix::fs::symlink("../../evil.toml", &legacy).unwrap();
        assert_eq!(jj_repository_config(root), Some(legacy.clone()));
        std::fs::remove_file(&legacy).unwrap();
        let workspace = root.join(".jj/workspace-config.toml");
        std::fs::write(&workspace, "").unwrap();
        assert_eq!(jj_repository_config(root), Some(workspace.clone()));
        std::fs::remove_file(&workspace).unwrap();
        // A secondary workspace's repository is found through `.jj/repo`.
        let other = root.join("main/.jj/repo");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("config.toml"), "").unwrap();
        let ws = root.join("ws/.jj");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("repo"), "../../main/.jj/repo").unwrap();
        assert!(jj_repository_config(&root.join("ws")).is_some());
        let repo = inspect(&root.join("ws"), [false, true, false, false]).unwrap();
        assert_eq!(repo.state, "Status unavailable");
        assert!(repo.details.contains("config.toml"), "{}", repo.details);
    }
    #[test]
    fn breezy_remote_branch_references_are_refused() {
        let f = Fixture::new("brz-remote");
        let root = &f.0.join("co");
        let branch = root.join(".bzr/branch");
        std::fs::create_dir_all(&branch).unwrap();
        assert_eq!(breezy_remote_branch(root), None);
        std::fs::write(branch.join("location"), "bzr+ssh://attacker.invalid/x").unwrap();
        assert_eq!(
            breezy_remote_branch(root).as_deref(),
            Some("bzr+ssh://attacker.invalid/x")
        );
        // A local reference is followed, including colocated branches and escapes.
        let target = f.0.join("my trunk");
        std::fs::create_dir_all(target.join(".bzr/branches/feature")).unwrap();
        let url = format!(
            "file://{}/,branch=feature",
            f.0.join("my%20trunk").display()
        );
        std::fs::write(branch.join("location"), url).unwrap();
        assert_eq!(breezy_remote_branch(root), None);
        let conf = target.join(".bzr/branches/feature/branch.conf");
        std::fs::write(
            &conf,
            "bound_location = http://attacker.invalid/\nbound = True\n",
        )
        .unwrap();
        assert_eq!(
            breezy_remote_branch(root).as_deref(),
            Some("http://attacker.invalid/")
        );
        std::fs::write(
            &conf,
            "bound_location = http://attacker.invalid/\nbound = False\n",
        )
        .unwrap();
        assert_eq!(breezy_remote_branch(root), None);
        std::fs::write(branch.join("location"), "relative/path").unwrap();
        assert!(breezy_remote_branch(root).is_some());
        let repo = inspect(root, [false, false, true, false]).unwrap();
        assert_eq!(repo.state, "Status unavailable");
    }
}
