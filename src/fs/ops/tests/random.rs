//! Random file operations on real drives: whatever happens, no content may get lost.
//!
//! `scripts/file-safety-test.sh` starts this with throwaway drives in a private mount namespace:
//! one that is nearly full, one without a Trash, a read-only one, and one mounted inside a folder.
//! Every file holds a numbered text that can be recognized again, so after each operation the test
//! can tell whether a content disappeared, was cut off, or changed somewhere it shouldn't have.
//! Only a confirmed permanent deletion or replacement may remove one.
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;

/// Marks the folder the drives are in; nothing is touched without it.
const MARKER: &str = ".filespace-file-safety-test";

#[derive(Clone)]
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

/// The content with number `n`: a header and bytes that follow from the number.
fn content(n: u64) -> Vec<u8> {
    let mut rng = Rng(n);
    let len = match n % 12 {
        0 => 100_000 + rng.below(300_000),
        1 => 0,
        _ => rng.below(3000),
    };
    let mut v = format!("filespace test content {n}\n").into_bytes();
    while v.len() < len {
        v.extend(rng.next().to_le_bytes());
    }
    v
}

#[derive(Clone, Debug, PartialEq)]
enum Item {
    Folder,
    /// A complete content.
    File(u64),
    /// Not a complete content (with the number it starts with, if any).
    Other(Option<u64>),
    /// Where it leads: nowhere if the drive doesn't tell, as sshfs does for links out of it.
    Link(PathBuf),
}

type Tree = BTreeMap<PathBuf, Item>;

fn read_item(p: &Path) -> Option<Item> {
    let m = fs::symlink_metadata(p).ok()?;
    if m.is_dir() {
        return Some(Item::Folder);
    }
    if m.is_symlink() {
        return Some(Item::Link(fs::read_link(p).unwrap_or_default()));
    }
    if !m.is_file() {
        return Some(Item::Other(None));
    }
    let bytes = fs::read(p).ok()?;
    let number = bytes
        .split(|b| *b == b'\n')
        .next()
        .and_then(|l| std::str::from_utf8(l).ok())
        .and_then(|l| l.strip_prefix("filespace test content "))
        .and_then(|n| n.parse().ok());
    Some(match number {
        Some(n) if bytes == content(n) => Item::File(n),
        n => Item::Other(n),
    })
}

fn scan(roots: &[PathBuf]) -> Tree {
    let mut out = Tree::new();
    let mut stack = roots.to_vec();
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let p = e.path();
            let Some(item) = read_item(&p) else { continue };
            if item == Item::Folder {
                stack.push(p.clone());
            }
            out.insert(p, item);
        }
    }
    out
}

fn numbers<'a>(items: impl IntoIterator<Item = &'a Item>) -> BTreeSet<u64> {
    items
        .into_iter()
        .filter_map(|i| match i {
            Item::File(n) => Some(*n),
            _ => None,
        })
        .collect()
}

fn below<'a>(tree: &'a Tree, root: &'a Path) -> impl Iterator<Item = (&'a PathBuf, &'a Item)> {
    tree.range(root.to_path_buf()..)
        .take_while(move |(p, _)| {
            p.as_os_str()
                .as_bytes()
                .starts_with(root.as_os_str().as_bytes())
        })
        .filter(move |(p, _)| p.starts_with(root))
}

fn in_trash(p: &Path) -> bool {
    p.components().any(|c| {
        let c = c.as_os_str().as_bytes();
        c == b"Trash" || c.starts_with(b".Trash")
    })
}

/// Everything but the Trash folders.
fn outside_trash(tree: &Tree) -> Tree {
    tree.iter()
        .filter(|(p, _)| !in_trash(p))
        .map(|(p, i)| (p.clone(), i.clone()))
        .collect()
}

fn wipe(dir: &Path) {
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            wipe(&p);
            let _ = fs::remove_dir(&p); // (stays if a drive is mounted there)
        } else {
            // (Windows doesn't remove read-only files)
            if fs::remove_file(&p).is_err() && e.file_type().is_ok_and(|t| t.is_file()) {
                let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o644));
                let _ = fs::remove_file(&p);
            }
        }
    }
}

/// A Trash record another program left unfinished.
const DAMAGED: &str = "damaged.trashinfo";

struct World {
    root: PathBuf,
    /// Drives and folders to look through.
    roots: Vec<PathBuf>,
    /// Folders to work in, one per drive.
    areas: Vec<PathBuf>,
    /// Where another drive is mounted inside an area.
    mount: PathBuf,
    rng: Rng,
    next: u64,
}

impl World {
    fn open(root: PathBuf, seed: u64) -> World {
        assert!(root.join(MARKER).is_file(), "not a test folder");
        let areas: Vec<PathBuf> = ["home/work", "usb", "locked/work", "small", "readonly/work"]
            .iter()
            .map(|a| root.join(a))
            .collect();
        for a in &areas {
            assert!(a.is_dir(), "{} is missing", a.display());
        }
        let roots = ["home", "usb", "locked", "small", "readonly"]
            .map(|a| root.join(a))
            .to_vec();
        World {
            mount: root.join("home/work/mounted"),
            root,
            roots,
            areas,
            rng: Rng(seed),
            next: seed * 1_000_000,
        }
    }

    fn name(&mut self) -> OsString {
        let long = "long".repeat(62);
        let names: [&[u8]; 14] = [
            b"a",
            b"b",
            b"a.txt",
            b"b.txt",
            b"c.tar.gz",
            b"photo (2).jpg",
            b"with space",
            "\u{fc}n\u{ef}".as_bytes(),
            b"not\xffutf8",
            b".hidden",
            b"-rf",
            b"line\nbreak",
            b"d",
            long.as_bytes(),
        ];
        OsString::from_vec(self.rng.pick(&names).to_vec())
    }

    fn number(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    fn fill(&mut self, dir: &Path, depth: usize) {
        for _ in 0..1 + self.rng.below(5) {
            let p = dir.join(self.name());
            if exists_nofollow(&p) {
                continue;
            }
            match self.rng.below(12) {
                0..=3 if depth < 3 => {
                    if fs::create_dir(&p).is_ok() {
                        self.fill(&p, depth + 1);
                        if self.rng.chance(10) {
                            let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o555));
                        }
                    }
                }
                4 => {
                    let target = self.name();
                    let _ = symlink(target, &p);
                }
                5 => {
                    let n = self.number();
                    // (a second name for the same file)
                    if fs::write(&p, content(n)).is_ok() {
                        let _ = fs::hard_link(&p, dir.join("second name"));
                    }
                }
                _ => {
                    let n = self.number();
                    let complete = fs::write(&p, content(n)).is_ok();
                    if !complete {
                        let _ = fs::remove_file(&p); // (the small drive is full)
                    } else if self.rng.chance(10) {
                        let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o444));
                    }
                }
            }
        }
    }

    fn reset(&mut self) {
        // (A network drive can keep a file that a killed program was writing for a little longer.)
        let mut dirs = self.areas[..4].to_vec();
        dirs.push(self.root.join("home/.local"));
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            dirs.iter().for_each(|dir| wipe(dir));
            let mut left = scan(&dirs);
            left.retain(|_, i| *i != Item::Folder);
            if left.is_empty() {
                break;
            }
            assert!(Instant::now() < end, "still there: {left:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
        let info = self.root.join("home/.local/share/Trash/info");
        fs::create_dir_all(&info).unwrap();
        fs::write(info.join(DAMAGED), "[Trash Info]\nPath").unwrap();
        if !self.mount.is_dir() {
            fs::create_dir(&self.mount).unwrap();
        }
        for i in 0..4 {
            let area = self.areas[i].clone();
            self.fill(&area, 0);
        }
        let mount = self.mount.clone();
        self.fill(&mount, 2);
    }

    fn folder(&mut self, tree: &Tree) -> PathBuf {
        let mut dirs: Vec<PathBuf> = self.areas.clone();
        dirs.extend(
            outside_trash(tree)
                .into_iter()
                .filter(|(p, i)| *i == Item::Folder && self.areas.iter().any(|a| p.starts_with(a)))
                .map(|(p, _)| p),
        );
        if self.rng.chance(40) {
            let areas = self.areas.clone();
            return self.rng.pick(&areas).clone();
        }
        self.rng.pick(&dirs).clone()
    }

    /// A few items of one folder, as a user selects them (rarely from several folders).
    fn selection(&mut self, tree: &Tree) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = vec![];
        for _ in 0..if self.rng.chance(10) { 3 } else { 1 } {
            let dir = self.folder(tree);
            let mut items: Vec<PathBuf> = below(tree, &dir)
                .filter(|(p, _)| p.parent() == Some(&dir) && !in_trash(p))
                .map(|(p, _)| p.clone())
                .collect();
            for _ in 0..1 + self.rng.below(4) {
                if items.is_empty() {
                    break;
                }
                let p = items.swap_remove(self.rng.below(items.len()));
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
        // An item and the folder around it can both be selected in a flat list or a tree.
        if self.rng.chance(15)
            && let Some(around) = out.first().and_then(|p| p.parent())
            && self
                .areas
                .iter()
                .any(|a| around != a && around.starts_with(a))
        {
            let around = around.to_path_buf();
            if !out.contains(&around) {
                out.push(around);
            }
        }
        out
    }

    fn request(&mut self, tree: &Tree) -> Option<OpRequest> {
        let sources = self.selection(tree);
        if sources.is_empty() {
            return None;
        }
        let dest_dir = self.folder(tree);
        Some(match self.rng.below(100) {
            0..=24 => OpRequest::Copy { sources, dest_dir },
            25..=59 => OpRequest::Move { sources, dest_dir },
            60..=69 => OpRequest::Trash { paths: sources },
            70..=75 => OpRequest::Delete { paths: sources },
            76..=86 => {
                let dir = sources[0].parent()?.to_path_buf();
                let mut items: Vec<PathBuf> = sources;
                items.retain(|p| p.parent() == Some(&dir));
                let mut names: Vec<String> = items
                    .iter()
                    .filter_map(|p| p.file_name()?.to_str().map(str::to_owned))
                    .collect();
                if names.len() == items.len() && names.len() > 1 && self.rng.chance(50) {
                    names.rotate_left(1); // (exchanges the names)
                } else {
                    names = items
                        .iter()
                        .map(|_| self.name().to_string_lossy().into_owned())
                        .collect();
                }
                OpRequest::Rename {
                    items: items.into_iter().zip(names).collect(),
                }
            }
            87..=89 => OpRequest::Duplicate { sources },
            90..=92 => OpRequest::Link { sources, dest_dir },
            93..=95 => OpRequest::Compress {
                dest: dest_dir.join("a.tar"),
                sources,
                format: ArchiveFormat::Tar,
            },
            96..=98 => {
                let archives: Vec<PathBuf> = tree
                    .keys()
                    .filter(|p| !in_trash(p) && p.extension() == Some(OsStr::new("tar")))
                    .take(2)
                    .cloned()
                    .collect();
                if archives.is_empty() {
                    return None;
                }
                OpRequest::Extract { archives, dest_dir }
            }
            _ => OpRequest::CreateFile {
                path: dest_dir.join(self.name()),
            },
        })
    }
}

fn sources_of(req: &OpRequest) -> Vec<PathBuf> {
    match req {
        OpRequest::Copy { sources, .. }
        | OpRequest::Move { sources, .. }
        | OpRequest::Link { sources, .. }
        | OpRequest::Duplicate { sources }
        | OpRequest::Compress { sources, .. } => sources.clone(),
        OpRequest::Trash { paths } | OpRequest::Delete { paths } => paths.clone(),
        OpRequest::Rename { items } => items.iter().map(|(p, _)| p.clone()).collect(),
        _ => vec![],
    }
}

/// Items an operation may replace after asking.
fn targets_of(req: &OpRequest) -> Vec<PathBuf> {
    match req {
        OpRequest::Copy { sources, dest_dir }
        | OpRequest::Move { sources, dest_dir }
        | OpRequest::Link { sources, dest_dir } => sources
            .iter()
            .filter_map(|s| Some(dest_dir.join(s.file_name()?)))
            .collect(),
        _ => vec![],
    }
}

/// What another program does meanwhile: it creates files and renames those it has made, also
/// earlier ones (unless `only_new`). Returns the numbers of the ones it handled and where they are.
fn disturb(
    mut rng: Rng,
    dirs: Vec<PathBuf>,
    first: u64,
    only_new: bool,
    stop: Arc<AtomicBool>,
) -> BTreeMap<u64, PathBuf> {
    let mut written = BTreeMap::new();
    let mut n = first;
    while !stop.load(Ordering::Relaxed) && n < first + 200 {
        let dir = rng.pick(&dirs).clone();
        n += 1;
        let p = dir.join(format!("other program {}", rng.below(5)));
        let made = File::options()
            .write(true)
            .create_new(true)
            .open(&p)
            .map(|mut f| f.write_all(&content(n)).is_ok());
        if made.unwrap_or(false) {
            written.insert(n, p.clone());
        }
        if rng.chance(50) {
            let to = rng.pick(&dirs).join(format!("moved {}", rng.below(5)));
            // (the newest one: an earlier one with that name may have been deleted with its folder)
            let mut there = written.iter().rev().filter(|(_, at)| **at == p);
            let new = there.next().map(|(n, _)| *n);
            let number = new.or_else(|| match read_item(&p) {
                Some(Item::File(n)) if !only_new => Some(n),
                _ => None,
            });
            if let Some(n) = number
                && rename_noreplace(&p, &to).is_ok()
            {
                written.insert(n, to);
            }
        }
        std::thread::sleep(Duration::from_micros(rng.next() % 800));
    }
    written
}

/// The contents that must exist, for the next start after this process was killed.
fn save_expected(root: &Path, expected: &BTreeSet<u64>) {
    let text: String = expected.iter().map(|n| format!("{n}\n")).collect();
    let tmp = root.join("expected.new");
    fs::write(&tmp, text).unwrap();
    fs::rename(tmp, root.join("expected")).unwrap();
}

#[derive(Default)]
struct Counts {
    operations: usize,
    undone: usize,
    exactly_undone: usize,
    canceled: usize,
    questions: usize,
    disturbed: usize,
    failed: usize,
}

#[test]
#[ignore = "needs scripts/file-safety-test.sh"]
fn random_operations_lose_nothing() {
    let env = |k: &str| std::env::var(k).ok();
    let root = PathBuf::from(env("FILESPACE_FILE_TEST").expect("FILESPACE_FILE_TEST"));
    let number = |k: &str, or: u64| env(k).and_then(|v| v.parse().ok()).unwrap_or(or);
    let first_seed = number("FILESPACE_FILE_TEST_SEED", 1);
    let end = Instant::now() + Duration::from_secs(number("FILESPACE_FILE_TEST_SECONDS", 20));
    let killed = env("FILESPACE_FILE_TEST_KILL").is_some();
    assert_eq!(
        dirs::data_dir(),
        Some(root.join("home/.local/share")),
        "the Trash must be the test's own"
    );
    test_trash::REAL.store(true, Ordering::SeqCst);

    let mut count = Counts::default();
    let mut seed = first_seed;
    // the last run was killed in the middle of something
    if killed && let Ok(text) = fs::read_to_string(root.join("expected")) {
        let w = World::open(root.clone(), seed);
        let expected: BTreeSet<u64> = text.lines().filter_map(|l| l.parse().ok()).collect();
        let tree = scan(&w.roots);
        let found = numbers(tree.values());
        let lost: Vec<_> = expected.difference(&found).collect();
        assert!(lost.is_empty(), "seed {seed}: lost when killed: {lost:?}");
        let temporary = |p: &Path| p.to_string_lossy().contains(".filespace-");
        let visible = numbers(tree.iter().filter(|(p, _)| !temporary(p)).map(|(_, i)| i));
        let hidden: Vec<_> = tree
            .iter()
            .filter(|(p, i)| {
                temporary(p)
                    && matches!(i, Item::File(n) if expected.contains(n) && !visible.contains(n))
            })
            .map(|(p, _)| p)
            .collect();
        if !hidden.is_empty() {
            println!("only under a temporary name after being killed: {hidden:?}");
        }
        // (What the other program was writing when it was killed too, or had no room for, is its own.)
        for (p, i) in &tree {
            assert!(
                !matches!(i, Item::Other(Some(n)) if expected.contains(n)) || temporary(p),
                "seed {seed}: incomplete file under its final name after being killed: {p:?}"
            );
        }
    }
    while Instant::now() < end {
        let mut w = World::open(root.clone(), seed);
        let _ = fs::remove_file(root.join("expected"));
        w.reset();
        let mut s = svc();
        for step in 0..60 {
            if Instant::now() >= end {
                break;
            }
            one_operation(
                &mut w,
                &mut s,
                &format!("seed {seed} step {step}"),
                killed,
                &mut count,
            );
        }
        seed += 1;
    }
    let _ = fs::remove_file(root.join("expected"));
    println!(
        "seeds {first_seed}..{seed}: {} operations ({} canceled, {} not completed, {} questions, {} with another \
         program at work), {} undone, {} of them compared exactly",
        count.operations,
        count.canceled,
        count.failed,
        count.questions,
        count.disturbed,
        count.undone,
        count.exactly_undone
    );
}

fn is_archive(p: &Path) -> bool {
    p.extension() == Some(OsStr::new("tar"))
}

fn one_operation(w: &mut World, s: &mut OpService, at: &str, killed: bool, count: &mut Counts) {
    let before = scan(&w.roots);
    let Some(req) = w.request(&before) else {
        return;
    };
    let mut log = format!("{at}: {req:?}");
    let sources = sources_of(&req);
    let targets = targets_of(&req);
    let had = numbers(before.values());
    // contents and folders the user agreed to lose
    let mut may_go = BTreeSet::new();
    let mut gone: Vec<PathBuf> = vec![];
    let subtree = |p: &PathBuf| numbers(below(&before, p).map(|(_, i)| i));
    if let OpRequest::Delete { paths } = &req {
        for p in paths {
            // a folder with a drive mounted in it must be left alone
            if !w.mount.starts_with(p) {
                may_go.extend(subtree(p));
                gone.push(p.clone());
            }
        }
    }
    let expect = |may_go: &BTreeSet<u64>| {
        if killed {
            save_expected(&w.root, &had.difference(may_go).copied().collect());
        }
    };
    expect(&may_go);

    let disturbed = w.rng.chance(20);
    let stop = Arc::new(AtomicBool::new(false));
    let other = disturbed.then(|| {
        let mut dirs: Vec<PathBuf> = sources
            .iter()
            .chain(&targets)
            .flat_map(|p| below(&before, p))
            .filter(|(_, i)| **i == Item::Folder)
            .map(|(p, _)| p.clone())
            .collect();
        dirs.extend(
            sources
                .iter()
                .filter_map(|p| p.parent().map(Path::to_path_buf)),
        );
        if dirs.is_empty() {
            dirs.push(w.areas[0].clone());
        }
        w.next += 1000;
        let (rng, first, stop) = (Rng(w.rng.next()), w.next, stop.clone());
        w.next += 1000;
        // (what is expected after a kill can't tell where an earlier file went)
        std::thread::spawn(move || disturb(rng, dirs, first, killed, stop))
    });

    let cancel_after = w
        .rng
        .chance(20)
        .then(|| Duration::from_micros(w.rng.next() % 6000));
    let id = s.submit(req.clone());
    let started = Instant::now();
    let mut asked: Option<Conflict> = None;
    let mut questions = 0;
    let mut to_trash = matches!(req, OpRequest::Trash { .. });
    let done = loop {
        // (an SMB server waits 35 s before it gives up on a client that doesn't answer it)
        assert!(started.elapsed() < Duration::from_secs(120), "{log}: hangs");
        if cancel_after.is_some_and(|t| started.elapsed() > t) {
            s.cancel(id);
        }
        let status = s.jobs().into_iter().find(|j| j.id == id).expect("job");
        if let JobState::AwaitingDecision(c) = &status.state {
            if asked.as_ref() != Some(c) {
                asked = Some(c.clone());
                questions += 1;
                let mut choices = vec![
                    ConflictChoice::Overwrite,
                    ConflictChoice::Overwrite,
                    ConflictChoice::Skip,
                    ConflictChoice::KeepBoth,
                    ConflictChoice::Cancel,
                ];
                if c.source_is_dir && c.dest_is_dir {
                    choices.extend([ConflictChoice::Merge; 3]);
                }
                let choice = *w.rng.pick(&choices);
                let all = w.rng.chance(30);
                to_trash |= choice == ConflictChoice::Overwrite && !c.permanent;
                if c.permanent && choice == ConflictChoice::Overwrite {
                    may_go.extend(subtree(&c.dest));
                    gone.push(c.dest.clone());
                    if all {
                        may_go.extend(targets.iter().flat_map(&subtree));
                        gone.extend(targets.clone());
                    }
                    expect(&may_go);
                }
                log += &format!("\n  asked {c:?} -> {choice:?}, for all: {all}");
                s.resolve(id, choice, all);
            }
        } else {
            asked = None;
        }
        if status.state.is_finished() {
            let finished = s.poll().into_iter().find_map(|ev| {
                let OpEvent::Finished { id: eid, undo, .. } = ev;
                (eid == id).then_some(undo)
            });
            if let Some(undo) = finished {
                break (status, undo);
            }
        }
        std::thread::sleep(Duration::from_micros(300));
    };
    stop.store(true, Ordering::Relaxed);
    let written = other.map(|t| t.join().unwrap()).unwrap_or_default();
    let (status, undo) = done;
    log += &format!(
        "\n  {:?} errors {:?} skipped {:?}",
        status.state, status.errors, status.skipped
    );
    count.operations += 1;
    count.questions += questions;
    count.disturbed += usize::from(disturbed);
    count.canceled += usize::from(status.state == JobState::Canceled);
    count.failed += usize::from(status.state != JobState::Completed);

    let after = scan(&w.roots);
    let check = |after: &Tree, log: &str, may_go: &BTreeSet<u64>, must: &BTreeSet<u64>| {
        let found = numbers(after.values());
        let lost: Vec<_> = must
            .difference(&found)
            .filter(|n| !may_go.contains(n))
            .map(|n| {
                (
                    n,
                    before
                        .iter()
                        .find(|(_, i)| **i == Item::File(*n))
                        .map(|(p, _)| p),
                )
            })
            .collect();
        assert!(lost.is_empty(), "{log}\n  LOST {lost:?}");
        for (p, i) in after {
            if before.get(p) == Some(i) {
                continue;
            }
            if p.extension() == Some(OsStr::new("trashinfo")) && !p.ends_with(DAMAGED) {
                let text = fs::read_to_string(p).unwrap();
                let complete = text.lines().count() == 3 && text.ends_with('\n');
                assert!(complete, "{log}\n  DAMAGED RECORD {p:?} {text:?}");
            }
            // (what an earlier run left when it was killed is an item like any other)
            let (name, own) = (p.to_string_lossy(), format!("-{}-", std::process::id()));
            let temporary = name.contains(".filespace-") && name.contains(&own);
            // (On sshfs, the other program's renames take several steps as well. If the folder gets
            // another name in between, a second name of its file stays there, or the folder in which links
            // were tried. That can be moved along or copied later, also as "… (copy)".)
            let name_of = |p: &Path| {
                p.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            };
            let was_there = || {
                before
                    .keys()
                    .any(|old| name_of(p).starts_with(&name_of(old)))
            };
            let names = [
                "/.other program ",
                "/.links.filespace-",
                "/first of .links.filespace-",
            ];
            let others = names.iter().any(|own| name.contains(own)) && (disturbed || was_there());
            assert!(!temporary || others, "{log}\n  LEFT BEHIND {p:?}");
            if is_archive(p) {
                continue;
            }
            // (A file another program was still writing may be copied unfinished. Later, that copy can go to another
            // folder.)
            let was_whole = matches!(i, Item::Other(Some(n)) if had.contains(n))
                && !before.values().any(|old| old == i);
            assert!(!was_whole, "{log}\n  INCOMPLETE {p:?} {i:?}");
        }
    };
    let mut must = had.clone();
    if disturbed {
        // (what the other program put into a folder that is being deleted for good goes too)
        let goes = |at: &PathBuf| gone.iter().any(|g| at.starts_with(g));
        may_go.extend(written.iter().filter(|(_, at)| goes(at)).map(|(n, _)| *n));
        must.extend(written.keys());
        log += &format!("\n  written meanwhile: {written:?}");
    }
    check(&after, &log, &may_go, &must);

    if !disturbed {
        // items the operation has nothing to do with stay as they are
        for (p, i) in &before {
            let involved = in_trash(p)
                || (!matches!(req, OpRequest::Copy { .. } | OpRequest::Link { .. })
                    && sources.iter().any(|s| p.starts_with(s)))
                || targets.iter().any(|t| p.starts_with(t));
            assert!(
                involved || after.get(p) == Some(i),
                "{log}\n  CHANGED {p:?}: {i:?} -> {:?}",
                after.get(p)
            );
        }
        // a copy or move that reports success is complete
        if status.state == JobState::Completed
            && questions == 0
            && let OpRequest::Copy { sources, dest_dir } | OpRequest::Move { sources, dest_dir } =
                &req
        {
            for src in sources {
                let namesakes = sources.iter().filter(|s| s.file_name() == src.file_name());
                if src.parent() == Some(dest_dir) || namesakes.count() > 1 {
                    continue; // (gets another name)
                }
                let to = dest_dir.join(src.file_name().unwrap());
                for (p, i) in below(&before, src) {
                    let rel = p.strip_prefix(src).unwrap();
                    let there = super::super::at(&to, rel);
                    let nested = below(&before, src).any(|(q, _)| sources.contains(q) && q != src);
                    let found = after.get(&there);
                    let untold =
                        matches!(i, Item::Link(_)) && found == Some(&Item::Link(PathBuf::new()));
                    assert!(
                        nested || untold || found == Some(i),
                        "{log}\n  REPORTED DONE, but {there:?} is {found:?}, not {i:?}"
                    );
                }
            }
        }
    }

    // Undo can bring back what went to the Trash.
    let lost_there = |(_, why): &(PathBuf, String)| why.contains("could not be identified");
    assert!(
        disturbed
            || !status.errors.iter().any(lost_there)
                && (!to_trash || status.state != JobState::Completed || undo.is_some()),
        "{log}\n  NOT FOUND IN THE TRASH"
    );
    let Some(undo) = undo.filter(|_| w.rng.chance(50)) else {
        return;
    };
    if killed {
        let now: BTreeSet<u64> = numbers(after.values());
        save_expected(&w.root, &must.intersection(&now).copied().collect());
    }
    log += &format!("\n  undo {undo:?}");
    let id = s.undo(undo);
    let d = wait_with(s, id, &[]);
    log += &format!("\n  undone {:?} {:?}", d.state, d.status.errors);
    count.undone += 1;
    let undone = scan(&w.roots);
    let must: BTreeSet<u64> = must
        .intersection(&numbers(after.values()))
        .copied()
        .collect();
    check(&undone, &log, &BTreeSet::new(), &must);
    let not_kept = |(_, why): &(PathBuf, String)| why.contains("could not be preserved");
    assert!(
        disturbed || !status.errors.iter().chain(&d.status.errors).any(not_kept),
        "{log}\n  PERMISSIONS NOT KEPT"
    );
    // Undo is only done if everything is as it was before, also after an operation that was canceled or
    // failed in part. (What was replaced for good can't come back.)
    if d.state == JobState::Completed && !disturbed {
        count.exactly_undone += 1;
        let kept = |tree: &Tree| {
            let mut tree = outside_trash(tree);
            tree.retain(|p, _| !gone.iter().any(|g| p.starts_with(g)));
            tree
        };
        let (a, b) = (kept(&before), kept(&undone));
        let differs: Vec<_> = a
            .iter()
            .filter(|(p, i)| b.get(*p) != Some(i))
            .chain(b.iter().filter(|(p, _)| !a.contains_key(*p)))
            .collect();
        assert!(differs.is_empty(), "{log}\n  UNDO DIFFERS {differs:?}");
    }
}
