//! Opt-in, read-only local source-control inspection. Never fetches or changes revisions.
use std::os::unix::process::CommandExt;
use std::{
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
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
        .env("HGPLAIN", "1")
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
        let (branch, status) = match system {
            System::Git => {
                let output = run(
                    system,
                    &root,
                    &[
                        "status",
                        "--porcelain=v1",
                        "--branch",
                        "--untracked-files=normal",
                    ],
                )?;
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
                System::Git => run(
                    system,
                    &root,
                    &[
                        "--literal-pathspecs",
                        "status",
                        "--porcelain=v1",
                        "--ignored",
                        "--",
                        &relative,
                    ],
                )?,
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
}
